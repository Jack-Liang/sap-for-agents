//! SAP 侧 abapGit 桥（持久桥包 `$SFA_BRIDGE` / RFC FM `Z_SFA_BRIDGE`）——ICM 根治。
//!
//! v0.26 的 classrun 引擎每请求建删临时类 + 新建 ADT 会话，DEVELOPER 会话数
//! 撞顶是根因（ICM 拒新建、复用照常）。桥包方案把 abapGit 逻辑一次性装进 SAP
//! （桥类 + 薄 RFC FM），此后 export/import 引擎与 /api/repos/** 全部走一次
//! **普通 RFC 调用**（既有连接池复用）——"一次请求一次 RFC" 替代
//! "一次请求一次 classrun"，临时对象建删与新会话建立都消失。
//!
//! **自举**（自狗粮）：桥包由网关自己的单对象导入管道安装
//! （`import_object::execute_import`——先类后组，跨引用自愈）。首次探测发现
//! 未装即安装；桥版本落后时重装（`BRIDGE_VERSION_STALE` 契约的升级路径）。
//!
//! **协议**（bridge/src/zsfa_bridge/zcl_sfa_abapgit_bridge.clas.abap 是契约）：
//! - FM 签名：`Z_SFA_BRIDGE(IV_OP STRING, IV_PAYLOAD STRING) → (EV_RESULT
//!   STRING, EV_CODE INT4)`，STRING 参数走自适应读（MB 级文件载荷无上限）；
//! - 成功：EV_CODE=0，EV_RESULT=JSON；
//! - 桥内类型化错误以 `SFAERR|<KEY>|<MESSAGE>` 前缀抛 zcx_abapgit_exception，
//!   dispatch 解析为 `{"ok":false,"error":KEY,"message":MSG}` 信封 + EV_CODE
//!   （2=401 / 3=409 / 4=404 / 5=400 / 其余=500）；
//! - 不带前缀的异常 → EV_CODE=1（500 BRIDGE_ERROR），上游文本原样透传——
//!   绝不吞。cx_root 兜底信封带异常类名（定位漂移）。
//!
//! **安全纪律**：凭据 per-call 注入（payload.auth 块 → 桥内 login_manager
//! 会话内存表，dispatch 用后即清），永不落 SAP；桥不改动 abapGit 代码
//! （前提 1），只调公共 API；purge 必须显式 opt-in（`?purge_bridge=true`）。

use crate::error::RfcError;
use crate::systems::SystemHandle;
use serde::Serialize;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// 桥包（$ 本地包，父 $TMP）。云 flavor 实证（A4H/816）：ZLOCAL SC 只允许
/// cloudDevelopment 语言版本，桥调 abapGit 全量 API 会被「not permitted」整类
/// 拒绝——standard 必须显式声明，而 regular 包不许挂 LOCAL SC，只有 $ 本地包
/// （SC LOCAL）允许 standard（abapGit 自装于 $ABAPGIT_* 即此形态）。桥本身
/// 就是系统本地工具（永不传输），本地包语义自洽。
pub const BRIDGE_PACKAGE: &str = "$SFA_BRIDGE";
/// 桥 RFC FM（薄分发器）
pub const BRIDGE_FM: &str = "Z_SFA_BRIDGE";
/// 桥类（全部逻辑）
pub const BRIDGE_CLASS: &str = "ZCL_SFA_ABAPGIT_BRIDGE";
/// 网关内嵌桥版本（与桥类 c_bridge_version 对齐；升级 = 改 bridge/ 源 + 此处递增）
pub const BRIDGE_VERSION: &str = "1.0.3";

/// 桥包文件（编译期内嵌——网关二进制自带桥，零外部文件依赖）。
const CLASS_ABAP: &str =
    include_str!("../../bridge/src/zsfa_bridge/zcl_sfa_abapgit_bridge.clas.abap");
const CLASS_XML: &str =
    include_str!("../../bridge/src/zsfa_bridge/zcl_sfa_abapgit_bridge.clas.xml");
const FUGR_XML: &str = include_str!("../../bridge/src/zsfa_bridge/zsfa_bridge.fugr.xml");
const FM_ABAP: &str =
    include_str!("../../bridge/src/zsfa_bridge/zsfa_bridge.fugr.z_sfa_bridge.abap");

/// 桥自报（op=bridge_info）。
#[derive(Debug, Clone, Serialize)]
pub struct BridgeInfo {
    pub bridge_version: String,
    pub abapgit_version: String,
}

/// 探测缓存条目：系统名 → (桥自报, 采样时刻)；None = 探明未装。
type ProbeEntry = (Option<BridgeInfo>, Instant);
/// 探测缓存全表。
type ProbeTable = HashMap<String, ProbeEntry>;

/// 探测结果缓存：key = 系统名。已装缓存版本（TTL 10 分钟——桥可能被 purge），
/// 未装同样带 TTL（装完立即生效靠 install 后主动刷新缓存）。
static PROBE_CACHE: Mutex<Option<ProbeTable>> = Mutex::new(None);
const PROBE_TTL: Duration = Duration::from_secs(600);

fn cache_get(system: &str) -> Option<Option<BridgeInfo>> {
    let cache = PROBE_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    cache
        .as_ref()
        .and_then(|m| m.get(system))
        .and_then(|(info, at)| {
            if at.elapsed() < PROBE_TTL {
                Some(info.clone())
            } else {
                None
            }
        })
}

fn cache_put(system: &str, info: Option<BridgeInfo>) {
    let mut cache = PROBE_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    cache
        .get_or_insert_with(HashMap::new)
        .insert(system.to_string(), (info, Instant::now()));
}

pub(crate) fn probe_cached(system: &str) -> Option<Option<BridgeInfo>> {
    cache_get(system)
}

fn not_installed_error(op: &str) -> RfcError {
    RfcError {
        code: -1,
        status: 503,
        message: format!(
            "abapGit 桥未安装（op {op} 需要桥包 {BRIDGE_PACKAGE}/{BRIDGE_FM}）\
             ——调 POST /api/plugins/abapgit/install 自装，或检查系统内 abapGit"
        ),
        key: "BRIDGE_NOT_INSTALLED".into(),
    }
}

/// 探测：桥 FM 存在且 bridge_info 可答 → Some(info)；FM 不存在（RFC_NOT_FOUND）
/// → None；连接类错误原样上抛（不可达 ≠ 未安装）。
async fn probe_uncached(sys: &Arc<SystemHandle>) -> Result<Option<BridgeInfo>, RfcError> {
    let res = crate::runtime::run_blocking_with_timeout(
        sys.clone(),
        Duration::from_secs(30),
        |conn| -> Result<Option<(i32, String)>, RfcError> {
            let mut f = match conn.get_function(BRIDGE_FM) {
                // FM 不在 → 描述符不可得。错误形态随系统而异：SDK 本地查无
                // （RFC_NOT_FOUND）或 ABAP 侧 FL 046「函数模块不存在」（实测
                // A4H 走后者，key 是消息 ID 不是 RFC 代码）。连接类失败在
                // 进闭包前就被池拦截，能到这里 = 描述符层失败 = 未安装。
                Err(e) => {
                    tracing::debug!(system = "bridge", error = %e.message,
                        "桥 FM 描述不可得，按未安装处理");
                    return Ok(None);
                }
                Ok(f) => f,
            };
            f.set_chars("IV_OP", "bridge_info")?;
            f.set_chars("IV_PAYLOAD", "{}")?;
            f.invoke()?;
            let code = f.get_int("EV_CODE")?;
            let result = f.get_chars("EV_RESULT", 1024)?;
            Ok(Some((code, result)))
        },
    )
    .await;
    match res {
        // FM 缺席
        Ok(None) => Ok(None),
        Ok(Some((0, result))) => {
            let v: Value = serde_json::from_str(&result).map_err(|e| RfcError {
                code: -1,
                status: 502,
                message: format!(
                    "桥 bridge_info 返回非 JSON（{e}）：{}",
                    truncate(&result, 200)
                ),
                key: "BRIDGE_PROTOCOL".into(),
            })?;
            Ok(Some(BridgeInfo {
                bridge_version: v
                    .get("bridge_version")
                    .and_then(Value::as_str)
                    .unwrap_or("?")
                    .to_string(),
                abapgit_version: v
                    .get("abapgit_version")
                    .and_then(Value::as_str)
                    .unwrap_or("?")
                    .to_string(),
            }))
        }
        // FM 在但 bridge_info 自身失败：如实上抛（桥残缺 ≠ 未安装）
        Ok(Some((code, result))) => Err(envelope_error("bridge_info", code, &result)),
        Err(e) => Err(e),
    }
}

/// 探测（带缓存）。None = 未安装。
pub(crate) async fn probe(sys: &Arc<SystemHandle>) -> Result<Option<BridgeInfo>, RfcError> {
    if let Some(hit) = cache_get(&sys.name) {
        return Ok(hit);
    }
    let info = probe_uncached(sys).await?;
    cache_put(&sys.name, info.clone());
    Ok(info)
}

fn truncate(s: &str, n: usize) -> String {
    crate::string_utils::truncate_at_boundary(s, n)
}

/// EV_CODE 信封 → HTTP 错误（契约：§4.2 映射表；message 保留上游原文）。
fn envelope_error(op: &str, code: i32, result: &str) -> RfcError {
    let (err_key, message, class) = match serde_json::from_str::<Value>(result) {
        Ok(v) => (
            v.get("error")
                .and_then(Value::as_str)
                .unwrap_or("BRIDGE_ERROR")
                .to_string(),
            v.get("message")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            v.get("class").and_then(Value::as_str).map(str::to_string),
        ),
        Err(_) => ("BRIDGE_ERROR".to_string(), truncate(result, 500), None),
    };
    let (status, key) = match code {
        2 => (401u16, "AUTH_REQUIRED".to_string()),
        3 => (409, err_key.clone()),
        4 => (404, err_key.clone()),
        5 => (400, "BRIDGE_BAD_REQUEST".to_string()),
        _ => (500, "BRIDGE_ERROR".to_string()),
    };
    let mut message = if message.is_empty() {
        format!("桥 op {op} 失败（EV_CODE={code}）")
    } else {
        message
    };
    if let Some(c) = class {
        message = format!("{message} [{c}]");
    }
    RfcError {
        code: -1,
        status,
        message,
        key,
    }
}

/// 调用桥。payload = JSON 对象；成功返回桥结果 JSON。
///
/// `retry`: 通信类错误是否自动换连重试——**写操作必须 false**（响应丢失后
/// 双执行：deserialize/push 都是幂等性不可假设的操作），读操作可 true。
pub(crate) async fn call(
    sys: &Arc<SystemHandle>,
    op: &str,
    payload: Value,
    timeout_secs: u64,
    retry: bool,
) -> Result<Value, RfcError> {
    call_fm(sys, BRIDGE_FM, op, payload, timeout_secs, retry).await
}

/// 通用桥 FM 调用（瘦插件分发器复用——同一 IV_OP/IV_PAYLOAD/EV_RESULT/
/// EV_CODE 线协议，`not_found_key` 用于把 FM 缺席映射成插件自己的
/// BRIDGE_NOT_INSTALLED 形态错误）。
pub(crate) async fn call_fm(
    sys: &Arc<SystemHandle>,
    fm: &str,
    op: &str,
    payload: Value,
    timeout_secs: u64,
    retry: bool,
) -> Result<Value, RfcError> {
    let payload_str = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".into());
    let op_owned = op.to_string();
    let fm_owned = fm.to_string();
    let res = crate::runtime::run_blocking_with_timeout_opts(
        sys.clone(),
        Duration::from_secs(timeout_secs.max(1)),
        retry,
        move |conn| {
            let mut f = conn.get_function(&fm_owned)?;
            f.set_chars("IV_OP", &op_owned)?;
            f.set_chars("IV_PAYLOAD", &payload_str)?;
            f.invoke()?;
            let code = f.get_int("EV_CODE")?;
            // 自适应读：序列化/导入载荷可达 MB 级，1024 只是首读预估
            let result = f.get_chars("EV_RESULT", 1024)?;
            Ok((code, result))
        },
    )
    .await
    .map_err(|e| {
        // 连接层拿不到 EV_CODE：FM 缺席按未装报（503），其余原样。
        // （SDK 把 FUNCTION_NOT_FOUND(046) 报成 FU_NOT_FOUND——A4H 实测形态；
        //   RFC_NOT_FOUND 是早期键名，两个都收。）
        if e.key.contains("RFC_NOT_FOUND") || e.key.contains("FU_NOT_FOUND") {
            not_installed_error(op)
        } else {
            e
        }
    })?;
    let (code, result) = res;
    if code == 0 {
        return serde_json::from_str(&result).map_err(|e| RfcError {
            code: -1,
            status: 502,
            message: format!("桥 op {op} 返回非 JSON（{e}）：{}", truncate(&result, 200)),
            key: "BRIDGE_PROTOCOL".into(),
        });
    }
    Err(envelope_error(op, code, &result))
}

// ========================================================================
// 自装（自举）：桥包经网关自己的单对象导入管道写入
// ========================================================================

/// 自装报告。
#[derive(Debug, Serialize)]
pub struct InstallReport {
    /// 本次实际执行了安装（false = 已装且版本一致，幂等短路）
    pub installed_now: bool,
    /// 桥版本落后触发重装
    pub upgraded: bool,
    pub bridge_version: String,
    pub abapgit_version: String,
    pub steps: Vec<String>,
}

fn bridge_input(files: Vec<(&str, String)>) -> crate::import_object::InputSet {
    let mut map = std::collections::BTreeMap::new();
    for (name, content) in files {
        map.insert(name.to_string(), content);
    }
    crate::import_object::InputSet {
        files: map,
        has_xml: false,
    }
}

/// 桥是否已装且版本一致；不一致时返回现装版本供升级判断。
async fn bridge_matches(sys: &Arc<SystemHandle>) -> Result<Option<BridgeInfo>, RfcError> {
    match probe_uncached(sys).await? {
        Some(info) if info.bridge_version == BRIDGE_VERSION => Ok(Some(info)),
        Some(info) => {
            tracing::info!(
                system = %sys.name,
                installed = %info.bridge_version,
                embedded = BRIDGE_VERSION,
                "桥版本落后，重装桥包"
            );
            Ok(Some(info))
        }
        None => Ok(None),
    }
}

/// 确保桥已装且版本一致（幂等；读操作无需调用）。
///
/// 步骤：探测 → （未装/版本落后时）建包（已存在容忍）→ 经导入管道先类后组
/// （组 FM 引用类，顺序即依赖序；每步内部自带激活与跨引用重试）→ 复探确认 →
/// 刷新缓存。
pub(crate) async fn ensure_installed(sys: &Arc<SystemHandle>) -> Result<InstallReport, RfcError> {
    if sys.read_only {
        return Err(RfcError {
            code: -1,
            status: 403,
            message: "只读系统：桥自装是写操作（创建桥包对象）——桥也不提供读语义".into(),
            key: "READ_ONLY".into(),
        });
    }
    let adt = sys.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;

    let mut steps = Vec::new();
    let existing = bridge_matches(sys).await?;
    match &existing {
        Some(info) if info.bridge_version == BRIDGE_VERSION => {
            return Ok(InstallReport {
                installed_now: false,
                upgraded: false,
                bridge_version: info.bridge_version.clone(),
                abapgit_version: info.abapgit_version.clone(),
                steps: vec!["already installed (version match)".into()],
            });
        }
        Some(_) => steps.push("bridge version mismatch → reinstalling".into()),
        None => steps.push("bridge not found → installing".into()),
    }

    // ① 建包（$ 本地包，父 $TMP、SC LOCAL；generic 通道支持——SC 候选首项
    //    即 LOCAL。已存在容忍——create_object 的 409 OBJECT_EXISTS）
    match crate::objects::create_object(
        sys,
        crate::objects::ObjectType::Package,
        BRIDGE_PACKAGE,
        "",
        &crate::objects::CreateSpec {
            description: "sap-for-agents abapGit bridge package".into(),
            devclass: "$TMP".into(),
            transport: None,
            software_component: Some("LOCAL".into()),
        },
    )
    .await
    {
        Ok(()) => steps.push(format!("package {BRIDGE_PACKAGE} created (LOCAL/$TMP)")),
        Err(e) if e.key == "OBJECT_EXISTS" || e.message.contains("already exist") => {
            steps.push(format!("package {BRIDGE_PACKAGE} already exists"))
        }
        Err(e) => return Err(e),
    }

    // ② 壳预创建（类 + 组，显式 abapLanguageVersion="standard"）——generic
    //    创建 XML 不带语言版本属性，云 flavor 下会继承包默认（cloudDevelopment）
    //    而被整类拒；壳就位后导入管道只写源码 + 激活。FM 继承组的语言版本。
    ensure_bridge_shell(
        adt,
        crate::objects::ObjectType::Class,
        BRIDGE_CLASS,
        "",
        "sap-for-agents abapGit bridge (all ops, JSON protocol)",
        BRIDGE_PACKAGE,
        &mut steps,
    )
    .await?;
    ensure_bridge_shell(
        adt,
        crate::objects::ObjectType::FunctionGroup,
        "ZSFA_BRIDGE",
        "",
        "sap-for-agents bridge dispatch group",
        BRIDGE_PACKAGE,
        &mut steps,
    )
    .await?;

    // ③ 先类后组（execute_import 内部自带激活；跨引用由导入管道的重试自愈）
    let mut warnings: Vec<String> = Vec::new();
    let mut problems: Vec<String> = Vec::new();

    let class_set = bridge_input(vec![
        ("zcl_sfa_abapgit_bridge.clas.abap", CLASS_ABAP.to_string()),
        ("zcl_sfa_abapgit_bridge.clas.xml", CLASS_XML.to_string()),
    ]);
    let class_ident = crate::import_object::identify(
        &class_set,
        Some((crate::objects::ObjectType::Class, BRIDGE_CLASS.into())),
    )?;
    crate::import_object::execute_import(
        sys,
        adt,
        &class_ident,
        &class_set,
        BRIDGE_PACKAGE,
        None,
        true,
        &mut warnings,
        &mut problems,
        &mut String::new(),
        &mut None,
    )
    .await
    .map_err(|errs| class_import_error(&errs, &problems))?;
    steps.push(format!(
        "class {BRIDGE_CLASS} imported{}",
        if warnings.is_empty() {
            String::new()
        } else {
            format!("（{} 条 warning）", warnings.len())
        }
    ));

    let fugr_set = bridge_input(vec![
        ("zsfa_bridge.fugr.xml", FUGR_XML.to_string()),
        ("zsfa_bridge.fugr.z_sfa_bridge.abap", FM_ABAP.to_string()),
    ]);
    let fugr_ident = crate::import_object::identify(
        &fugr_set,
        Some((
            crate::objects::ObjectType::FunctionGroup,
            "ZSFA_BRIDGE".into(),
        )),
    )?;
    crate::import_object::execute_import(
        sys,
        adt,
        &fugr_ident,
        &fugr_set,
        BRIDGE_PACKAGE,
        None,
        true,
        &mut warnings,
        &mut problems,
        &mut String::new(),
        &mut None,
    )
    .await
    .map_err(|errs| fugr_import_error(&errs, &problems))?;
    steps.push(format!(
        "function group ZSFA_BRIDGE + FM {BRIDGE_FM} imported (rfc_enabled)"
    ));

    // 池排干：池连接是长命 ABAP 会话，会话内已加载的旧桥类池/FM 组不会因
    // 激活自动卸载（2026-12-08 实证：升级后复探仍读 1.0.1，classrun 与
    // 直调 FM 都见 1.0.2——排干后立即正确）。排干只影响空闲连接，在途
    // 请求不受影响。
    sys.pool.drain_idle();
    steps.push("idle RFC connections drained (session-cached old class pool evicted)".into());

    // ④ 复探确认（新 FM 首次 get_function 走活取，SDK 缓存 miss → 命中）
    let info = probe_uncached(sys).await?.ok_or_else(|| RfcError {
        code: -1,
        status: 502,
        message: "桥安装完成但复探未命中（FM 建立后仍不可达——检查激活状态/传输层）".into(),
        key: "BRIDGE_INSTALL_VERIFY_FAILED".into(),
    })?;
    if info.bridge_version != BRIDGE_VERSION {
        return Err(RfcError {
            code: -1,
            status: 502,
            message: format!(
                "桥安装完成但版本不匹配（装得 {} ≠ 内嵌 {BRIDGE_VERSION}）——\
                 检查系统内是否有同名旧桥类未被覆盖",
                info.bridge_version
            ),
            key: "BRIDGE_INSTALL_VERIFY_FAILED".into(),
        });
    }
    cache_put(&sys.name, Some(info.clone()));
    steps.push("probe OK".into());

    Ok(InstallReport {
        installed_now: true,
        upgraded: existing.is_some(),
        bridge_version: info.bridge_version,
        abapgit_version: info.abapgit_version,
        steps,
    })
}

fn import_error(prefix: &str, errs: &[String], problems: &[String]) -> RfcError {
    let mut message = format!("{prefix}:\n{}", errs.join("\n"));
    if !problems.is_empty() {
        message.push_str("\nproblems:\n");
        message.push_str(&problems.join("\n"));
    }
    RfcError {
        code: -1,
        status: 502,
        message: crate::string_utils::truncate_at_boundary(&message, 2000),
        key: "BRIDGE_INSTALL_FAILED".into(),
    }
}

/// 桥壳预创建（raw ADT POST，显式 `adtcore:abapLanguageVersion="standard"`）。
///
/// generic create_object 的创建 XML 不带语言版本属性（继承包默认），云 flavor
/// 下桥壳会落成 cloudDevelopment 而被「use of … is not permitted」整类拒。
/// 已存在即幂等跳过；"already exist" 文案同样容忍（并发安装场景）。
/// `pkg` 参数化——内置桥与瘦插件桥共用（thin_plugins 复用）。
pub(crate) async fn ensure_bridge_shell(
    adt: &crate::adt::AdtEndpoint,
    obj_type: crate::objects::ObjectType,
    name: &str,
    group: &str,
    description: &str,
    pkg: &str,
    steps: &mut Vec<String>,
) -> Result<(), RfcError> {
    let state = crate::objects::read_adt_object_state(adt, obj_type, name, group).await?;
    if state.exists {
        steps.push(format!("shell {name} already exists"));
        return Ok(());
    }
    let (rel, root, ns) = obj_type.creation(group);
    let prefix = root.split(':').next().unwrap_or("adtcore").to_string();
    let body = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<{root} xmlns:{prefix}="{ns}" xmlns:adtcore="http://www.sap.com/adt/core"
 adtcore:description="{desc}" adtcore:name="{name}" adtcore:type="{tid}"
 adtcore:abapLanguageVersion="standard" adtcore:responsible="DEVELOPER">
 <adtcore:packageRef adtcore:name="{pkg}"/>
</{root}>"#,
        root = root,
        prefix = prefix,
        ns = ns,
        desc = crate::objects::xml_attr_escape(description),
        name = crate::objects::xml_attr_escape(name),
        tid = obj_type.adt_type_id(),
        pkg = crate::objects::xml_attr_escape(pkg),
    );
    match crate::objects::create_post_adt(adt, &rel, &body, None, obj_type.creation_content_type())
        .await
    {
        Ok(()) => {
            steps.push(format!(
                "shell {name} created (abapLanguageVersion=standard)"
            ));
            Ok(())
        }
        Err(e)
            if e.message.contains("already exist")
                || e.key == "OBJECT_EXISTS"
                || e.status == 409 =>
        {
            steps.push(format!("shell {name} already exists (race)"));
            Ok(())
        }
        Err(e) => Err(e),
    }
}

fn class_import_error(errs: &[String], problems: &[String]) -> RfcError {
    import_error("桥类 ZCL_SFA_ABAPGIT_BRIDGE 导入失败", errs, problems)
}

fn fugr_import_error(errs: &[String], problems: &[String]) -> RfcError {
    import_error("桥函数组 ZSFA_BRIDGE 导入失败", errs, problems)
}

// ========================================================================
// purge（显式 opt-in；plugins 卸载路径用）
// ========================================================================

/// 删除桥（类 + 组/FM + 包）。包删除仅在包空时成功——对象还在就如实报。
/// 404 一律容忍（残缺桥的清理不该被"本来就没有"挡住）。
pub(crate) async fn purge(sys: &Arc<SystemHandle>) -> Result<Vec<String>, RfcError> {
    let mut steps = Vec::new();
    for (obj_type, name, group, label) in [
        (
            crate::objects::ObjectType::FunctionGroup,
            "ZSFA_BRIDGE",
            "ZSFA_BRIDGE",
            "function group ZSFA_BRIDGE (FM included)",
        ),
        (
            crate::objects::ObjectType::Class,
            BRIDGE_CLASS,
            "",
            "class ZCL_SFA_ABAPGIT_BRIDGE",
        ),
        (
            crate::objects::ObjectType::Package,
            BRIDGE_PACKAGE,
            "",
            "package $SFA_BRIDGE",
        ),
    ] {
        match crate::objects::delete_object(sys, obj_type, name, group, None).await {
            Ok(_) => steps.push(format!("{label} deleted")),
            Err(e) if e.status == 404 || e.message.contains("not exist") => {
                steps.push(format!("{label} not found (skipped)"))
            }
            Err(e) => return Err(e),
        }
    }
    cache_put(&sys.name, None);
    Ok(steps)
}
