//! ABAP 对象写入编排：**锁 → 写源码 → 解锁 → 激活** 在一次网关请求内完成。
//!
//! 这是 ADT 写入的正确形态（vsp / abapfs 双重实证）：ADT 的编辑锁绑定
//! ABAP 会话（`sap-contextid`），跨 HTTP 请求持锁必然失效——所以 lockHandle
//! 绝不暴露给调用方，编排端点内部串行完成全部步骤。
//!
//! 对象类型与资源（ADT URL 模式，vsp 真机校准）：
//! - 程序/报表：`programs/programs/{名}`
//! - 类：`oo/classes/{名}`
//! - 函数模块：`functions/groups/{组}/fmodules/{FM}`（组名经 RFC 搜索反解）
//!
//! 关键语义（移植自 vsp 的实测结论，含其踩过的坑）：
//! - `MODIFICATION_SUPPORT=NoModification` 不等于只读——本地/$TMP 对象就返回
//!   它且带有效锁柄；真正不可写的是「无 LOCK_HANDLE」；
//! - **先解锁再激活**，否则对象自身的 ENQUEUE 会以 403 拒绝激活；
//! - 激活失败是 **HTTP 200 + 消息清单**（E/A/X 型消息 = 失败；W/I 常见于
//!   成功激活），逻辑失败不升为传输错误；
//! - 消息的真实行号在 href 片段 `#start=行,列` 里，`line` 属性不可靠；
//! - 锁冲突（EU510「他人正在编辑」）返回 ADT 异常文档而非锁结果。

//! # 对象元数据动词（/meta 探测件：存在性/锁/active/changed_by）
//!
//! 本文件由 objects 域拆分生成（v1.0.0 工程化整理）——内容原样搬移。

use crate::adt::AdtEndpoint;

use crate::error::RfcError;

use super::pipeline::{lock_object, unlock_object, WriteSession};
use super::*;

// ========================================================================
// 对象元数据动词（GET /api/objects/{type}/{name}/meta 的探测件）
// ========================================================================
// 写前探测三件套：存在性（base GET 状态码）、锁状态（LOCK→UNLOCK 探测环）、
// 目录/REPOSRC 元数据（RFC 读，编排见 export.rs 的 read_meta_rfc）。
// 探测环复用写编排的会话机制：锁随 stateful 会话丢弃而释放，不留残留。

/// ADT base 资源自带的元数据属性（一次 GET 全拿到——存在性 + 作者 + 版本态）。
pub struct AdtObjectState {
    pub exists: bool,
    /// 对象描述（adtcore:description；空 = 未设或资源不携带）
    pub description: String,
    /// 最后修改者（adtcore:changedBy）
    pub changed_by: String,
    /// 最后修改时间（adtcore:changedAt，ISO 8601）
    pub changed_at: String,
    /// 版本状态（adtcore:version："active"=无未激活版本 / "inactive"=有待激活
    /// ——A4H 真机实证：写后不激活 → "inactive"）
    pub version: String,
}

/// 对象的 ADT 元数据探测（base 资源 GET；2xx=存在并解析属性，404=不存在，
/// 其余上抛）。存在性与属性同一次往返——meta 动词与写前探测共用。
pub async fn read_adt_object_state(
    adt: &AdtEndpoint,
    obj_type: ObjectType,
    name: &str,
    group: &str,
) -> Result<AdtObjectState, RfcError> {
    let rel = obj_type.base_rel(name, group);
    let (status, _, body) = adt.get_raw(&rel, "*/*").await?;
    match status {
        200..=299 => {
            let xml = String::from_utf8_lossy(&body);
            // 根元素携带 adtcore:* 属性（walk_xml 保文档序，首个即根）
            let (description, changed_by, changed_at, version) = walk_xml(&xml)
                .first()
                .map(|root| {
                    (
                        root.attr("description").unwrap_or_default().to_string(),
                        root.attr("changedBy").unwrap_or_default().to_string(),
                        root.attr("changedAt").unwrap_or_default().to_string(),
                        root.attr("version").unwrap_or_default().to_string(),
                    )
                })
                .unwrap_or_default();
            Ok(AdtObjectState {
                exists: true,
                description,
                changed_by,
                changed_at,
                version,
            })
        }
        404 => Ok(AdtObjectState {
            exists: false,
            description: String::new(),
            changed_by: String::new(),
            changed_at: String::new(),
            version: String::new(),
        }),
        _ => Err(RfcError {
            code: -1,
            status: 502,
            message: format!(
                "ADT 存在性探测返回 {}：{}",
                status,
                truncate(&String::from_utf8_lossy(&body), 200)
            ),
            key: "ADT_META_UNAVAILABLE".into(),
        }),
    }
}

/// 锁探测结果。
#[derive(Debug, serde::Serialize)]
pub struct LockProbe {
    /// Some(false)=当前无锁（可写）；Some(true)=被他人锁定；None=该类型无编辑锁
    pub locked: Option<bool>,
    /// 锁模式：`etag`=blue DDIC 乐观并发；`none`=package；`adt_lock`=ADT 编辑锁
    pub mode: &'static str,
    /// SAP 的一手信息（锁冲突原因 / 不可修改原因）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// 锁状态探测（非破坏性：LOCK 成功立刻 UNLOCK，会话随后丢弃）。
/// - blue DDIC（tabl/stru）无编辑锁 → locked:None + mode:"etag"；
/// - package 无锁概念 → locked:None + mode:"none"；
/// - 其余走完整探测环：锁成功=未锁；EU510（他人锁定）=已锁（带 SAP 原因）；
///   无锁柄（只读对象）=未锁但带不可修改原因。
pub async fn probe_lock_state(
    adt: &AdtEndpoint,
    obj_type: ObjectType,
    name: &str,
    group: &str,
) -> Result<LockProbe, RfcError> {
    if obj_type.is_blue_ddic() {
        return Ok(LockProbe {
            locked: None,
            mode: "etag",
            message: None,
        });
    }
    if matches!(obj_type, ObjectType::Package | ObjectType::Msag) {
        return Ok(LockProbe {
            locked: None,
            mode: "none",
            message: None,
        });
    }
    let base = obj_type.base_rel(name, group);
    let mut sess = WriteSession::establish(adt, &base).await?;
    let probe = match lock_object(adt, &base, &mut sess).await {
        Ok(lock) => {
            let _ = unlock_object(adt, &base, &lock.lock_handle, &mut sess).await;
            Ok(LockProbe {
                locked: Some(false),
                mode: "adt_lock",
                message: None,
            })
        }
        Err(e) if e.key == "OBJECT_LOCKED" => Ok(LockProbe {
            locked: Some(true),
            mode: "adt_lock",
            message: Some(e.message),
        }),
        Err(e) if e.key == "OBJECT_NOT_MODIFIABLE" => Ok(LockProbe {
            locked: Some(false),
            mode: "adt_lock",
            message: Some(e.message),
        }),
        // 该资源类型不支持编辑锁（fugr 基础资源等，ADT 400/405/其他 409 异常）：
        // meta 不因此整体失败——降级为「锁态未知」
        Err(e)
            if e.status == 400
                || e.status == 405
                || (e.status == 409 && e.key.starts_with("ADT_")) =>
        {
            Ok(LockProbe {
                locked: None,
                mode: "adt_lock",
                message: Some(format!("该资源不支持编辑锁探测: {}", e.message)),
            })
        }
        Err(e) => Err(e),
    };
    drop_session(adt, &base, &sess).await;
    probe
}

/// 对象的 TADIR 目录键（PGMID='R3TR'）。func 无自己的 R3TR 行（成员挂在
/// FUGR 下），目录层面用组代表——author 兜底取组的。
pub fn tadir_key_of(obj_type: ObjectType, name: &str, group: &str) -> (&'static str, String) {
    match obj_type {
        ObjectType::Program | ObjectType::Include => ("PROG", name.trim().to_uppercase()),
        ObjectType::Class => ("CLAS", name.trim().to_uppercase()),
        ObjectType::Interface => ("INTF", name.trim().to_uppercase()),
        ObjectType::Function => ("FUGR", group.trim().to_uppercase()),
        ObjectType::FunctionGroup => ("FUGR", name.trim().to_uppercase()),
        ObjectType::CdsView => ("DDLS", name.trim().to_uppercase()),
        ObjectType::Dcl => ("DCLS", name.trim().to_uppercase()),
        ObjectType::Bdef => ("BDEF", name.trim().to_uppercase()),
        ObjectType::Srvd => ("SRVD", name.trim().to_uppercase()),
        ObjectType::Srvb => ("SRVB", name.trim().to_uppercase()),
        ObjectType::Msag => ("MSAG", name.trim().to_uppercase()),
        ObjectType::Table | ObjectType::Structure => ("TABL", name.trim().to_uppercase()),
        ObjectType::Domain => ("DOMA", name.trim().to_uppercase()),
        ObjectType::DataElement => ("DTEL", name.trim().to_uppercase()),
        ObjectType::TableType => ("TTYP", name.trim().to_uppercase()),
        ObjectType::Package => ("DEVC", name.trim().to_uppercase()),
    }
}

/// 对象的 REPOSRC 程序名（meta 判据的 REPOSRC 兜底通道）。
/// func 返回 None——FM 的 REPOSRC 行在其 include 报表上，而 include 名映射在
/// ENLFDIR 里（表池表，RFC_READ_TABLE 拒读）；meta 的主通道是 ADT 对象节点
/// 属性（objects::read_adt_object_state），REPOSRC 仅在其属性缺失时兜底。
pub fn reposrc_name_of(obj_type: ObjectType, name: &str, group: &str) -> Option<String> {
    match obj_type {
        ObjectType::Program | ObjectType::Include => Some(name.trim().to_uppercase()),
        // 函数组主程序 SAPL{组}（SUBC='F'，生成物常驻 REPOSRC）
        ObjectType::FunctionGroup => Some(format!("SAPL{}", group.trim().to_uppercase())),
        _ => None,
    }
}

/// `active` 判据是否可用（REPOSRC 未激活版本存在性检查）。
pub fn active_check_supported(obj_type: ObjectType) -> bool {
    matches!(
        obj_type,
        ObjectType::Program
            | ObjectType::Include
            | ObjectType::Function
            | ObjectType::FunctionGroup
    )
}

// ========================================================================
