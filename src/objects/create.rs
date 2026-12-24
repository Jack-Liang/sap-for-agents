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

//! # 对象创建编排（ADT 优先，prog/func 走 RPY 回退）
//!
//! 本文件由 objects 域拆分生成（v1.0.0 工程化整理）——内容原样搬移。

use crate::adt::{encode_path_segment, AdtEndpoint};
use std::collections::HashMap;

use crate::api::{InvokeRequest, ScalarValue};
use crate::error::RfcError;

use super::pipeline::{drop_session, lock_object, truncate, unlock_object, WriteSession, STATEFUL};
use super::*;

// 对象创建（prog/class/func 的壳；源码随后走正常写入管线）
// ========================================================================

/// 创建请求的可选项。
#[derive(Default, Clone)]
pub struct CreateSpec {
    /// 对象短描述（title）。非 $TMP 时网关强制：空或与对象名同名 → 400
    /// （`CREATE_DESC_REQUIRED` / `CREATE_DESC_NAME_ONLY`）；$TMP 空描述回落对象名
    pub description: String,
    /// 开发包（默认 $TMP；生产包需配合 transport）。Package 类型时表示父包（superPackage）
    pub devclass: String,
    /// 传输请求号（可选）
    pub transport: Option<String>,
    /// 仅 Package：软件组件（缺省按 ZLOCAL→LOCAL→HOME 逐个试）
    pub software_component: Option<String>,
}

/// 描述门禁（非 $TMP 硬拦截）：空描述、或"懒描述"（trim 后与对象名同名）
/// 直接拒绝；$TMP 豁免——空描述回落为对象名（SE80 本地对象惯例）。
/// 返回 (生效描述, 是否发生了 $TMP 默认回落)。
pub(crate) fn validate_object_description(
    description: &str,
    name: &str,
    devclass: &str,
) -> Result<(String, bool), RfcError> {
    let name_u = name.trim().to_uppercase();
    let desc = description.trim();
    // devclass 空 = ADT 创建的 $TMP 缺省；显式 "$TMP" 同义
    let is_tmp = devclass.trim().is_empty() || devclass.trim().eq_ignore_ascii_case("$TMP");
    if desc.is_empty() {
        if is_tmp {
            return Ok((name_u, true));
        }
        return Err(RfcError {
            code: -1,
            status: 400,
            message: "description 必填（SAP 对象需要 title/short text；$TMP 本地对象豁免）".into(),
            key: "CREATE_DESC_REQUIRED".into(),
        });
    }
    if !is_tmp && desc.eq_ignore_ascii_case(&name_u) {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: format!(
                "description 不能与对象名相同（{name_u}）——请写业务含义，如「客户主数据查询」"
            ),
            key: "CREATE_DESC_NAME_ONLY".into(),
        });
    }
    Ok((desc.to_string(), false))
}

/// ADT 创建是否「已存在」类错误（唯一不回退 RFC 的 4xx：重试也无意义）。
fn is_already_exists(msg: &str) -> bool {
    msg.contains("already exist")
        || msg.contains("already exists")
        || msg.contains("does already exist")
}

/// 通用创建 body（vsp/abapfs 同款契约）：adtcore 属性 + packageRef / containerRef。
/// `group` 仅 Function 用（containerRef 指向所属函数组）。
pub(crate) fn create_body_simple(
    obj_type: ObjectType,
    name: &str,
    group: &str,
    spec: &CreateSpec,
    responsible: Option<&str>,
) -> String {
    let (_, root, ns) = obj_type.creation(group);
    // 根元素名带类型专属前缀（group:/class:/fmodule:…），命名空间声明必须用同一前缀
    let prefix = root.split(':').next().unwrap_or("adtcore");
    let resp = responsible
        .map(|u| format!(" adtcore:responsible=\"{}\"", xml_attr_escape(u)))
        .unwrap_or_default();
    let parent = if obj_type == ObjectType::Function {
        // containerRef 带组名 + 组 URI（vsp 实证形态；URI 里的组名为小写）
        format!(
            "<adtcore:containerRef adtcore:name=\"{}\" adtcore:type=\"FUGR/F\" \
             adtcore:uri=\"/sap/bc/adt/functions/groups/{}\"/>",
            xml_attr_escape(group.trim().to_uppercase().as_str()),
            encode_path_segment(&group.trim().to_lowercase())
        )
    } else {
        format!(
            "<adtcore:packageRef adtcore:name=\"{}\"/>",
            xml_attr_escape(devclass_or_tmp(spec).as_str())
        )
    };
    let extra_attrs = if obj_type == ObjectType::Srvd {
        " srvd:srvdSourceType=\"S\""
    } else {
        ""
    };
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
<{root} xmlns:{prefix}=\"{ns}\" xmlns:adtcore=\"http://www.sap.com/adt/core\" \
adtcore:description=\"{desc}\" adtcore:name=\"{name}\" adtcore:type=\"{tid}\"{resp}{extra_attrs}>\
{parent}\
</{root}>",
        root = root,
        prefix = prefix,
        ns = ns,
        desc = xml_attr_escape(spec.description.trim()),
        name = xml_attr_escape(name.trim()),
        tid = obj_type.adt_type_id(),
        resp = resp,
        extra_attrs = extra_attrs,
        parent = parent,
    )
}

/// Package 富 payload（vsp 实证：attributes/superPackage/transport 完整结构）。
fn create_package_body(
    name: &str,
    spec: &CreateSpec,
    swc: &str,
    responsible: Option<&str>,
) -> String {
    let resp = responsible
        .map(|u| format!(" adtcore:responsible=\"{}\"", xml_attr_escape(u)))
        .unwrap_or_default();
    let super_pkg = if spec.devclass.trim().is_empty() {
        "<pack:superPackage/>".to_string()
    } else {
        format!(
            "<pack:superPackage adtcore:name=\"{}\" adtcore:type=\"DEVC/K\"/>",
            xml_attr_escape(spec.devclass.trim())
        )
    };
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
<pack:package xmlns:pack=\"http://www.sap.com/adt/packages\" \
xmlns:adtcore=\"http://www.sap.com/adt/core\" \
adtcore:description=\"{desc}\" adtcore:name=\"{name}\" adtcore:type=\"DEVC/K\"{resp}>\
<pack:attributes pack:packageType=\"development\"/>\
{super_pkg}\
<pack:applicationComponent/>\
<pack:transport><pack:softwareComponent pack:name=\"{swc}\"/><pack:transportLayer pack:name=\"\"/></pack:transport>\
<pack:translation/><pack:useAccesses/><pack:packageInterfaces/><pack:subPackages/>\
</pack:package>",
        desc = xml_attr_escape(spec.description.trim()),
        name = xml_attr_escape(name.trim()),
        super_pkg = super_pkg,
        swc = xml_attr_escape(swc),
    )
}

// 辅助：默认开发包（$TMP）
fn devclass_or_tmp(spec: &CreateSpec) -> String {
    let d = spec.devclass.trim();
    if d.is_empty() {
        "$TMP".into()
    } else {
        d.to_uppercase()
    }
}

/// ADT 创建单次 POST。返回 Err 时 message 已含 SAP 的说法。
pub(crate) async fn create_post_adt(
    adt: &AdtEndpoint,
    rel: &str,
    body: &str,
    transport: Option<&str>,
    content_type: &str,
) -> Result<(), RfcError> {
    let mut query: Vec<(&str, &str)> = Vec::new();
    if let Some(t) = transport.filter(|t| !t.trim().is_empty()) {
        query.push(("corrNr", t));
    }
    let resp = adt
        .request_raw(
            axum::http::Method::POST,
            rel,
            &query,
            Some(body.as_bytes()),
            Some(content_type),
            "*/*",
            &[], // 无额外头；CSRF 由网关自动处理
            None,
            None,
        )
        .await?;
    if (200..300).contains(&resp.status) {
        return Ok(());
    }
    let body_text = String::from_utf8_lossy(&resp.body).to_string();
    let (status, message, key) = if body_text.contains("exc:exception") {
        let e = adt_exception_error(&body_text, "ADT 创建对象失败");
        (e.status, e.message, e.key)
    } else {
        (
            502u16,
            format!(
                "ADT 创建失败（{}）: {}",
                resp.status,
                truncate(&body_text, 300)
            ),
            "CREATE_FAILED".to_string(),
        )
    };
    Err(RfcError {
        code: -1,
        status,
        message,
        key,
    })
}

/// ADT 标准创建（Eclipse/vsp/abapfs 同款 objectcreation XML POST）。
/// 适用于所有类型；Function 在组缺失时自动经 ADT 建组后重试一次。
async fn create_object_adt(
    adt: &AdtEndpoint,
    obj_type: ObjectType,
    name: &str,
    group: &str,
    spec: &CreateSpec,
    responsible: Option<&str>,
) -> Result<(), RfcError> {
    let transport = spec.transport.as_deref();
    if obj_type == ObjectType::Package {
        // 软件组件因系统而异（A4H 认 ZLOCAL、BTP trial 认 LOCAL…）——逐个候选试，
        // 全部落败返回最后一个错误（vsp/本网关真机双实证）
        let mut candidates: Vec<String> = Vec::new();
        if let Some(swc) = spec
            .software_component
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            candidates.push(swc.trim().to_string());
        }
        for fallback in ["ZLOCAL", "LOCAL", "HOME"] {
            if !candidates.iter().any(|c| c.eq_ignore_ascii_case(fallback)) {
                candidates.push(fallback.to_string());
            }
        }
        let mut last: Option<RfcError> = None;
        for swc in &candidates {
            let body = create_package_body(name, spec, swc, responsible);
            match create_post_adt(adt, "packages", &body, transport, "application/*").await {
                Ok(()) => return Ok(()),
                Err(e) if is_already_exists(&e.message) => return Err(e),
                Err(e) => last = Some(e),
            }
        }
        return Err(last.unwrap_or_else(|| RfcError {
            code: -1,
            status: 502,
            message: "ADT 创建包失败（无可用软件组件候选）".into(),
            key: "CREATE_FAILED".into(),
        }));
    }

    // Function：组不存在 → 先经 ADT 建组再重试。组的包候选：显式 → $TMP → ZLOCAL
    // （A4H $TMP 可用；ABAP Cloud Trial 常要求 ZLOCAL。ADT 建组在该环境同样有效——
    //  这是 RFC RS_FUNCTION_POOL_INSERT「返回成功却不写 TADIR」限制的正解）
    if obj_type == ObjectType::Function {
        let (rel, _, _) = obj_type.creation(group);
        let body = create_body_simple(obj_type, name, group, spec, responsible);
        let first = create_post_adt(adt, &rel, &body, transport, "application/*").await;
        let group_missing = match &first {
            Err(e) => e.key == "ADT_ExceptionResourceNotFound" || e.message.contains("not exist"),
            Ok(()) => false,
        };
        if !group_missing {
            return first;
        }
        for dev in dedup_candidates(&devclass_or_tmp(spec), &["ZLOCAL"]) {
            let gspec = CreateSpec {
                description: format!("function group {}", group.trim().to_uppercase()),
                devclass: dev,
                transport: spec.transport.clone(),
                software_component: None,
            };
            let (grel, _, _) = ObjectType::FunctionGroup.creation("");
            let gbody =
                create_body_simple(ObjectType::FunctionGroup, group, "", &gspec, responsible);
            match create_post_adt(adt, &grel, &gbody, transport, "application/*").await {
                // 建组成（或组其实已在——并发场景）即跳出；失败换下一个包候选
                Ok(()) => break,
                Err(ref e2) if is_already_exists(&e2.message) => break,
                Err(_) => continue,
            }
        }
        // 组就位（或建组失败——FM 重试自己会给准确错误）后重试一次
        return create_post_adt(adt, &rel, &body, transport, "application/*").await;
    }

    let (rel, _, _) = obj_type.creation(group);
    // blueSource/MSAG 创建契约不含 responsible（服务端自动记创建用户），不带更稳
    let responsible =
        if obj_type.is_blue_ddic() || matches!(obj_type, ObjectType::Bdef | ObjectType::Msag) {
            None
        } else {
            responsible
        };
    let body = create_body_simple(obj_type, name, group, spec, responsible);
    create_post_adt(
        adt,
        &rel,
        &body,
        transport,
        obj_type.creation_content_type(),
    )
    .await
}

/// 去重的包候选列表（首项显式给出，后接 fallback）。
fn dedup_candidates(explicit: &str, fallbacks: &[&str]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if !explicit.trim().is_empty() {
        out.push(explicit.trim().to_uppercase());
    }
    for f in fallbacks {
        if !out.iter().any(|c| c.eq_ignore_ascii_case(f)) {
            out.push(f.to_string());
        }
    }
    out
}

/// 创建对象（对外入口）：**ADT-first**，prog/func 在 ADT 不可用/失败时回退 RFC RPY 路径。
/// prog/func 的 RFC 路径（实测可用、无 schema 猜谜）保留为兜底；其余类型只有 ADT 通道。
/// 返回 `description_defaulted`：$TMP 空描述是否被回落为对象名（调用方透传给响应）。
pub async fn create_object(
    sys: &std::sync::Arc<crate::systems::SystemHandle>,
    obj_type: ObjectType,
    name: &str,
    group: &str,
    spec: &CreateSpec,
) -> Result<bool, RfcError> {
    create_object_in(sys, obj_type, name, group, spec, true).await
}

/// 恢复语义的创建入口（import/export 回灌专用）：跳过描述门禁——restore
/// 不该被作者规则挡住（manifest 可能携带空描述或名字兜底的描述）。
pub async fn create_object_restore(
    sys: &std::sync::Arc<crate::systems::SystemHandle>,
    obj_type: ObjectType,
    name: &str,
    group: &str,
    spec: &CreateSpec,
) -> Result<(), RfcError> {
    create_object_in(sys, obj_type, name, group, spec, false)
        .await
        .map(|_| ())
}

async fn create_object_in(
    sys: &std::sync::Arc<crate::systems::SystemHandle>,
    obj_type: ObjectType,
    name: &str,
    group: &str,
    spec: &CreateSpec,
    enforce_desc: bool,
) -> Result<bool, RfcError> {
    // 策略护栏（v1.0.0 P4.12）：创建的包白名单（spec.devclass 直接可知——
    // 无需 TADIR 解析）+ 传输白名单
    crate::policy::ensure_repo_package_allowed(sys, &spec.devclass)?;
    crate::policy::ensure_transport_allowed(sys, spec.transport.as_deref())?;
    // 描述门禁：生效描述替换进 spec（$TMP 空描述回落对象名——回落值要真正
    // 送到 ADT/RPY 创建文档里，不是只在门禁里算一遍）
    let defaulted;
    let spec_owned;
    let spec = if enforce_desc {
        let (effective, d) = validate_object_description(&spec.description, name, &spec.devclass)?;
        defaulted = d;
        if effective == spec.description {
            spec
        } else {
            spec_owned = CreateSpec {
                description: effective,
                ..spec.clone()
            };
            &spec_owned
        }
    } else {
        defaulted = false;
        spec
    };
    if obj_type.needs_group() && group.trim().is_empty() {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: "func 创建需要 group（函数组），或传 group_hint 由网关反解".into(),
            key: "CREATE_GROUP_REQUIRED".into(),
        });
    }
    // ADT 端点按系统：未启用时 prog/func 直接走 RFC 回退，其余类型报 503
    let adt_result = match sys.adt.as_ref() {
        Some(adt) => create_object_adt(adt, obj_type, name, group, spec, Some(adt.user())).await,
        None => Err(crate::adt::adt_disabled()),
    };
    match adt_result {
        Ok(()) => Ok(defaulted),
        // 已存在：重试任何路径都无意义，直接给 409
        Err(e) if is_already_exists(&e.message) => Err(RfcError {
            code: -1,
            status: 409,
            message: e.message,
            key: "OBJECT_EXISTS".into(),
        }),
        // prog/func：ADT 失败回退 RFC（老系统 ADT 服务缺失 / RPY 在该系统更宽容）
        Err(e) if matches!(obj_type, ObjectType::Program | ObjectType::Function) => {
            match create_object_rfc(sys, obj_type, name, group, spec).await {
                Ok(()) => Ok(defaulted),
                Err(_) => Err(e), // RFC 也失败：ADT 的错误信息通常更标准，回抛 ADT 错误
            }
        }
        Err(e) => Err(e),
    }
}

/// RFC 通道创建（prog=RPY_PROGRAM_INSERT、func=RPY_FUNCTIONMODULE_INSERT + 自动建组）。
/// 仅作为 ADT 通道的回退；逻辑与历史版本一致（含 ABAP Cloud Trial 的 TADIR 自检）。
async fn create_object_rfc(
    sys: &std::sync::Arc<crate::systems::SystemHandle>,
    obj_type: ObjectType,
    name: &str,
    group: &str,
    spec: &CreateSpec,
) -> Result<(), RfcError> {
    match obj_type {
        ObjectType::Program => {
            let pname = name.to_uppercase();
            let title = spec.description.clone();
            let devclass = devclass_or_tmp(spec);
            let transport = spec.transport.clone().unwrap_or_default();
            let exec_sys = std::sync::Arc::clone(sys);
            crate::runtime::run_blocking(std::sync::Arc::clone(sys), move |conn| {
                let req = crate::api::InvokeRequest {
                    func_name: "RPY_PROGRAM_INSERT".to_string(),
                    inputs: HashMap::from([
                        (
                            "PROGRAM_NAME".to_string(),
                            ScalarValue::Chars(pname.clone()),
                        ),
                        (
                            "PROGRAM_TYPE".to_string(),
                            ScalarValue::Chars("1".to_string()),
                        ),
                        (
                            "TITLE_STRING".to_string(),
                            ScalarValue::Chars(title.clone()),
                        ),
                        (
                            "DEVELOPMENT_CLASS".to_string(),
                            ScalarValue::Chars(devclass.clone()),
                        ),
                        // 免交互 + 直接保存
                        (
                            "SUPPRESS_DIALOG".to_string(),
                            ScalarValue::Chars("X".to_string()),
                        ),
                        (
                            "SAVE_INACTIVE".to_string(),
                            ScalarValue::Chars(" ".to_string()),
                        ),
                        ("TEMPORARY".to_string(), ScalarValue::Chars(" ".to_string())),
                        ("STATUS".to_string(), ScalarValue::Chars("A".to_string())),
                        (
                            "APPLICATION".to_string(),
                            ScalarValue::Chars(" ".to_string()),
                        ),
                        (
                            "AUTHORIZATION_GROUP".to_string(),
                            ScalarValue::Chars(" ".to_string()),
                        ),
                        ("EDIT_LOCK".to_string(), ScalarValue::Chars(" ".to_string())),
                        (
                            "TRANSPORT_NUMBER".to_string(),
                            ScalarValue::Chars(transport.clone()),
                        ),
                    ]),
                    ..Default::default()
                };
                let _ = crate::invoke_engine::execute_collect(&exec_sys, conn, &req)?;
                // SOURCE 不在此写（实测 trial 上 INSERT 的 SOURCE 表不落盘）——
                // 壳建好后由调用方走 PUT source/main 写入并激活
                Ok::<(), RfcError>(())
            })
            .await
        }
        ObjectType::Function => {
            let fname = name.to_uppercase();
            let fgroup = group.trim().to_uppercase();
            let short = spec.description.clone();
            let transport = spec.transport.clone().unwrap_or_default();
            let devclass = devclass_or_tmp(spec);
            let exec_sys = std::sync::Arc::clone(sys);
            let fm_insert = |fname: String, fgroup: String, short: String, transport: String| {
                let exec_sys = std::sync::Arc::clone(&exec_sys);
                move |conn: &crate::connection::RfcConnection| -> Result<(), RfcError> {
                    let req = InvokeRequest {
                        func_name: "RPY_FUNCTIONMODULE_INSERT".to_string(),
                        inputs: HashMap::from([
                            ("FUNCNAME".to_string(), ScalarValue::Chars(fname.clone())),
                            (
                                "FUNCTION_POOL".to_string(),
                                ScalarValue::Chars(fgroup.clone()),
                            ),
                            ("SHORT_TEXT".to_string(), ScalarValue::Chars(short.clone())),
                            ("CORRNUM".to_string(), ScalarValue::Chars(transport.clone())),
                        ]),
                        ..Default::default()
                    };
                    let _ = crate::invoke_engine::execute_collect(&exec_sys, conn, &req)?;
                    Ok(())
                }
            };
            match crate::runtime::run_blocking(
                std::sync::Arc::clone(sys),
                fm_insert(
                    fname.clone(),
                    fgroup.clone(),
                    short.clone(),
                    transport.clone(),
                ),
            )
            .await
            {
                Ok(()) => Ok(()),
                // 组不存在 → 自动建组（RS_FUNCTION_POOL_INSERT）后重试一次。
                Err(e) if e.key.contains("INVALID_FUNCTION_POOL") || e.message.contains("652") => {
                    let pool_insert = |g: String, desc: String, dev: String, tr: String| {
                        let exec_sys = std::sync::Arc::clone(&exec_sys);
                        move |conn: &crate::connection::RfcConnection| -> Result<(), RfcError> {
                            let req = InvokeRequest {
                                func_name: "RS_FUNCTION_POOL_INSERT".to_string(),
                                inputs: HashMap::from([
                                    ("FUNCTION_POOL".to_string(), ScalarValue::Chars(g.clone())),
                                    ("SHORT_TEXT".to_string(), ScalarValue::Chars(desc.clone())),
                                    ("DEVCLASS".to_string(), ScalarValue::Chars(dev.clone())),
                                    ("CORRNUM".to_string(), ScalarValue::Chars(tr.clone())),
                                    (
                                        "SUPPRESS_CORR_CHECK".to_string(),
                                        ScalarValue::Chars("X".to_string()),
                                    ),
                                    (
                                        "SUPPRESS_LANGUAGE_CHECK".to_string(),
                                        ScalarValue::Chars("X".to_string()),
                                    ),
                                    (
                                        "AUTHORITY_CHECK".to_string(),
                                        ScalarValue::Chars(" ".to_string()),
                                    ),
                                    ("NAMESPACE".to_string(), ScalarValue::Chars(" ".to_string())),
                                    (
                                        "RESPONSIBLE".to_string(),
                                        ScalarValue::Chars(" ".to_string()),
                                    ),
                                    (
                                        "UNICODE_CHECKS".to_string(),
                                        ScalarValue::Chars(" ".to_string()),
                                    ),
                                ]),
                                ..Default::default()
                            };
                            let _ = crate::invoke_engine::execute_collect(&exec_sys, conn, &req)?;
                            Ok(())
                        }
                    };
                    let mut last_err: Option<RfcError> = None;
                    let mut candidates: Vec<String> = vec![devclass.clone()];
                    for fallback in ["ZLOCAL", "$TMP"] {
                        if !candidates.iter().any(|c| c.eq_ignore_ascii_case(fallback)) {
                            candidates.push(fallback.to_string());
                        }
                    }
                    for dev in candidates {
                        match crate::runtime::run_blocking(
                            std::sync::Arc::clone(sys),
                            pool_insert(fgroup.clone(), short.clone(), dev, transport.clone()),
                        )
                        .await
                        {
                            Ok(()) => {
                                last_err = None;
                                break;
                            }
                            // 组已存在的场景不算失败（并发/重复创建）
                            Err(e2) if e2.key.contains("POOL") && e2.message.contains("exist") => {
                                last_err = None;
                                break;
                            }
                            Err(e2) => last_err = Some(e2),
                        }
                    }
                    if let Some(e2) = last_err {
                        return Err(e2);
                    }
                    let resp_group = fgroup.clone();
                    let r = crate::runtime::run_blocking(
                        std::sync::Arc::clone(sys),
                        fm_insert(fname, fgroup.clone(), short, transport),
                    )
                    .await;
                    let fgroup = resp_group;
                    // ABAP Cloud Trial 自检：RS_FUNCTION_POOL_INSERT 可能返回成功
                    // 却不写 TADIR（组对象实际不存在）——后续 ADT 写入会以
                    // "FUGR cannot be created without a package" 失败。提前检出，
                    // 给出可操作的错误而不是静默假成功。
                    if r.is_ok() {
                        let g_chk = fgroup.clone();
                        let tadir_sys = std::sync::Arc::clone(sys);
                        let registered =
                            crate::runtime::run_blocking(std::sync::Arc::clone(sys), move |conn| {
                                let rows = crate::discovery::read_table(
                                    &tadir_sys.meta,
                                    conn,
                                    "TADIR",
                                    &["OBJECT".to_string(), "OBJ_NAME".to_string()],
                                    // g_chk 来自请求——先白名单校验再拼接
                                    //（组名只能是字母数字与 / 命名空间前缀）
                                    &crate::discovery::where_lines(&format!(
                                        "OBJECT = 'FUGR' AND OBJ_NAME = '{}'",
                                        g_chk
                                            .chars()
                                            .filter(|c| c.is_ascii_alphanumeric() || *c == '/')
                                            .collect::<String>()
                                    )),
                                    1,
                                    '\u{1}',
                                )
                                .unwrap_or_default();
                                Ok::<bool, RfcError>(!rows.is_empty())
                            })
                            .await
                            .unwrap_or(true);
                        if !registered {
                            return Err(RfcError {
                                code: -1,
                                status: 502,
                                message: format!(
                                    "函数组 {fgroup} 创建后未在 TADIR 注册（ABAP Cloud Trial 上 RPY 建组受限）。\
请在 SE80/ADT 手工创建该组（package 如 ZLOCAL）后重试"
                                ),
                                key: "FUGR_NOT_REGISTERED".into(),
                            });
                        }
                    }
                    r
                }
                Err(e) => Err(e),
            }
        }
        _ => Err(RfcError {
            code: -1,
            status: 502,
            message: "该对象类型无 RFC 创建通道（仅 ADT）".into(),
            key: "CREATE_NO_RFC_FALLBACK".into(),
        }),
    }
}

// （CreateSpec 直接手工构造，无需 clone helper）

/// 写入（可选对象不存在时先建壳）：PUT source 语义的共享入口。
/// `create_desc` 为 Some 时启用自动创建（描述即 title）。
/// 写入选项（maybe_create 系列共用）
pub struct WriteOpts<'a> {
    pub transport: Option<&'a str>,
    pub activate: bool,
    /// Some(description) 启用「对象不存在时自动创建」
    pub create_desc: Option<&'a str>,
    /// 函数模块写入后设为 remote-enabled（processingType=rfc，元数据 PUT）
    pub rfc_enabled: bool,
    /// 随代码写入的接口文档（func 类）：存入注册表条目、流入 OpenAPI 目录正文。
    /// None = 不动条目已有文档；Some("") 视为未提供。
    pub doc: Option<&'a str>,
    /// 函数描述后补（仅 func 生效）：同锁元数据 PUT 更新 adtcore:description
    pub fm_desc: Option<&'a str>,
}

pub async fn write_object_maybe_create(
    sys: &std::sync::Arc<crate::systems::SystemHandle>,
    obj_type: ObjectType,
    name: &str,
    group: &str,
    source: &str,
    opts: &WriteOpts<'_>,
) -> Result<WriteOutcome, RfcError> {
    let WriteOpts {
        transport,
        activate,
        create_desc,
        rfc_enabled,
        doc,
        fm_desc,
    } = *opts;
    match write_object_source(
        sys,
        obj_type,
        name,
        group,
        source,
        transport,
        activate,
        rfc_enabled,
        doc,
        true,
        fm_desc,
    )
    .await
    {
        Ok(o) => {
            drain_pool_after_write(sys, obj_type);
            Ok(o)
        }
        Err(e) if create_desc.is_some() && is_object_not_exist(&e) => {
            let spec = CreateSpec {
                description: create_desc.unwrap_or_default().to_string(),
                devclass: String::new(),
                transport: transport.map(str::to_string),
                software_component: None,
            };
            create_object(sys, obj_type, name, group, &spec).await?;
            let out = write_object_source(
                sys,
                obj_type,
                name,
                group,
                source,
                transport,
                activate,
                rfc_enabled,
                doc,
                true,
                // create:true 时描述由建壳消费，不再重复更新
                None,
            )
            .await?;
            drain_pool_after_write(sys, obj_type);
            Ok(out)
        }
        Err(e) => Err(e),
    }
}

/// 唯一匹配查找替换（可选对象不存在时先建壳）：POST replace 语义的共享入口。
/// 返回写入 outcome（外加 replaced 标记在 `replaced` 字段）。
pub async fn replace_object_maybe_create(
    sys: &std::sync::Arc<crate::systems::SystemHandle>,
    obj_type: ObjectType,
    name: &str,
    group: &str,
    old_string: &str,
    new_string: &str,
    opts: &WriteOpts<'_>,
) -> Result<serde_json::Value, RfcError> {
    let WriteOpts {
        transport,
        activate,
        create_desc,
        rfc_enabled,
        doc,
        fm_desc,
    } = *opts;
    let adt = sys.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
    let current = match read_current_source(adt, obj_type, name, group).await {
        Ok(c) => c,
        Err(e) if create_desc.is_some() && is_object_not_exist(&e) => {
            let spec = CreateSpec {
                description: create_desc.unwrap_or_default().to_string(),
                devclass: String::new(),
                transport: transport.map(str::to_string),
                software_component: None,
            };
            create_object(sys, obj_type, name, group, &spec).await?;
            String::new()
        }
        Err(e) => return Err(e),
    };
    let updated = find_and_replace(&current, old_string, new_string).map_err(|m| RfcError {
        code: -1,
        status: 400,
        message: m,
        key: "REPLACE_FAILED".into(),
    })?;
    if updated == current {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: "替换后内容与原文相同".into(),
            key: "REPLACE_NO_CHANGE".into(),
        });
    }
    let outcome = write_object_source(
        sys,
        obj_type,
        name,
        group,
        &updated,
        transport,
        activate,
        rfc_enabled,
        doc,
        true,
        fm_desc,
    )
    .await?;
    drain_pool_after_write(sys, obj_type);
    let mut v = serde_json::to_value(&outcome).unwrap_or_default();
    v["replaced"] = serde_json::json!(true);
    Ok(v)
}

/// 判断写入错误是否为「对象不存在」（可配合 create:true 自动建壳重试）。
pub fn is_object_not_exist(err: &RfcError) -> bool {
    (err.status == 409 && err.key == "ADT_ExceptionResourceNotFound")
        || err.message.contains("does not exist")
}

/// 写钩子的池侧失效：func/fugr 变更影响 SAP 按连接缓存的函数组加载——
/// 排干空闲 RFC 连接，让下一次调用必然重建连接、重新加载组。
/// （FUNC_CACHE 的清理在 write_object_source/delete_object 内部已做。）
/// 对其他类型是无害空操作。
pub fn drain_pool_after_write(
    sys: &std::sync::Arc<crate::systems::SystemHandle>,
    obj_type: ObjectType,
) {
    if matches!(obj_type, ObjectType::Function | ObjectType::FunctionGroup) {
        sys.pool.drain_idle();
    }
}

/// 编排写入：锁 → PUT 源码 →（可选）rfc 元数据 PUT → 解锁 → 激活。
///
/// - `transport`: 调用方指定的传输请求号；未指定时复用对象已绑定的
///   CORRNR（vsp issue #144：已捕获对象不传会收到假 409）；
/// - `rfc_enabled`: 仅 Function；在同一把锁下 PUT 模块元数据把
///   processingType 置为 rfc（描述先读回再带上——PUT 是整文档替换，vsp 实证）；
/// - 函数模块源码先做 SEDI 规范化（经典 `*" 注释块`签名 → FUNCTION 语句内联，
///   见 [`normalize_function_source`]），否则新版 ADT 以 400
///   "Parameter comment blocks are not allowed" 拒收；
/// - 激活是逻辑结果不是传输错误：失败时 Ok(WriteOutcome{activated:
///   Some(失败详情)})，由调用方决定如何呈现；
/// - PUT 失败会尽力解锁后返回错误，避免泄漏孤儿锁。
#[allow(clippy::too_many_arguments)]
pub async fn write_object_source(
    sys: &std::sync::Arc<crate::systems::SystemHandle>,
    obj_type: ObjectType,
    name: &str,
    group: &str,
    source: &str,
    transport: Option<&str>,
    activate: bool,
    rfc_enabled: bool,
    doc: Option<&str>,
    // 描述门禁开关：作者路径 true；import/restore 调用点传 false
    desc_lint: bool,
    // 函数描述后补（仅 func 生效）：同锁元数据 PUT 更新 adtcore:description
    fm_desc: Option<&str>,
) -> Result<WriteOutcome, RfcError> {
    write_object_source_in(
        sys,
        obj_type,
        name,
        group,
        source,
        transport,
        activate,
        rfc_enabled,
        doc,
        None,
        desc_lint,
        fm_desc,
    )
    .await
}

/// `include`：类测试包含（Some("testclasses") → PUT {base}/includes/testclasses），
/// 其余 None = source/main。
#[allow(clippy::too_many_arguments)]
pub async fn write_object_source_in(
    sys: &std::sync::Arc<crate::systems::SystemHandle>,
    obj_type: ObjectType,
    name: &str,
    group: &str,
    source: &str,
    transport: Option<&str>,
    activate: bool,
    rfc_enabled: bool,
    doc: Option<&str>,
    include: Option<&str>,
    // 描述门禁开关：作者路径 true；import/restore 调用点传 false（恢复语义不挡）
    desc_lint: bool,
    // 函数描述后补（仅 func 生效）：同锁元数据 PUT 更新 adtcore:description
    fm_desc: Option<&str>,
) -> Result<WriteOutcome, RfcError> {
    // 策略护栏（v1.0.0 P4.12）：传输白名单 + 写目标包白名单（共享层强制——
    // REST 与 MCP 同走此函数）
    crate::policy::ensure_transport_allowed(sys, transport)?;
    crate::policy::ensure_object_write_allowed(sys, &obj_type, name, group).await?;
    // 源码写入的 best-effort 表名扫描（denied_tables 对写源码的兜底——上游
    // 对 setObjectSource 同款文本扫描）
    for table in crate::policy::scan_abap_tables(source) {
        crate::policy::ensure_table_allowed(sys, &table)?;
    }
    // 描述门禁（作者路径启用；import/restore 显式豁免）：
    // - 表/结构/CDS：SE11 短文本来自 DDL 的 @EndUserText.label，缺失即无描述
    //   对象。非 $TMP 硬拦截（惰性 TADIR 查包——只在要拒绝时才花这一跳）；
    //   $TMP 放行但保留可见警告（缺口可见不静默）。
    // - 类/接口主源码：方法短文本 = ABAP Doc shorttext 段（无独立元数据写
    //   通道），public 区方法声明必须带，否则 400 列出缺失清单。
    let mut desc_warnings: Vec<String> = Vec::new();
    if desc_lint
        && matches!(
            obj_type,
            ObjectType::Table | ObjectType::Structure | ObjectType::CdsView
        )
        && crate::objects::ddl_label::ddl_label(source).is_none()
    {
        let devclass = read_object_devclass(sys, obj_type, name).await;
        let is_tmp = devclass
            .as_deref()
            .map(|d| d.trim().eq_ignore_ascii_case("$TMP"))
            .unwrap_or(false);
        if is_tmp {
            desc_warnings.push(format!(
                "{} 的 DDL 缺少 @EndUserText.label——$TMP 豁免放行，对象将没有业务描述",
                name.trim().to_uppercase()
            ));
        } else {
            return Err(RfcError {
                code: -1,
                status: 400,
                message: format!(
                    "{} 的 DDL 源码缺少 @EndUserText.label（SE11 短文本的来源）——请在 define table/structure 或 CDS 头部补上",
                    name.trim().to_uppercase()
                ),
                key: "DDL_LABEL_REQUIRED".into(),
            });
        }
    }
    if desc_lint
        && include.is_none()
        && matches!(obj_type, ObjectType::Class | ObjectType::Interface)
    {
        let missing = crate::objects::abap_doc::missing_public_method_docs(
            source,
            obj_type == ObjectType::Interface,
        );
        if !missing.is_empty() {
            let listed: Vec<String> = missing.iter().take(10).cloned().collect();
            let more_suffix = if missing.len() > listed.len() {
                format!(" …共 {} 个", missing.len())
            } else {
                String::new()
            };
            return Err(RfcError {
                code: -1,
                status: 400,
                message: format!(
                    "public 方法缺少 ABAP Doc 短文本：{}{more_suffix}",
                    listed.join(", ")
                ),
                key: "METHOD_DOC_REQUIRED".into(),
            });
        }
    }
    let adt = sys.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
    // include 变体前置校验：仅 class 的 "testclasses" 合法。不认识就 400——
    // 静默降级会把测试类源码写进 source/main（覆盖主源码）
    match include {
        None | Some("testclasses") => {}
        Some(other) => {
            return Err(RfcError {
                code: -1,
                status: 400,
                message: format!(
                    "不支持的 include 变体 \"{}\"（仅 class 支持 \"testclasses\"）",
                    other
                ),
                key: "INCLUDE_UNSUPPORTED".into(),
            });
        }
    }
    if include.is_some() && obj_type != ObjectType::Class {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: "include 变体仅支持 class 类型".into(),
            key: "INCLUDE_UNSUPPORTED".into(),
        });
    }
    if !obj_type.has_source() {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: "该对象类型无源码资源（package 只有元数据）".into(),
            key: "NO_SOURCE_RESOURCE".into(),
        });
    }
    // 表/结构（blue 对象）不走锁编排：etag 乐观并发，单独通道。
    // 成功后清 TYPE_CACHE——结构定义变更要立即反映到字段展开
    //（/api/ddic/type 与结构/表参数的字段清单）。
    if obj_type.is_blue_ddic() {
        let outcome = write_ddic_source(adt, obj_type, name, source, transport, activate).await;
        if outcome.is_ok() {
            let cleared = sys.meta.invalidate_type(name.trim());
            if cleared {
                tracing::debug!(r#type = %name.trim(), "写后清除 TYPE_CACHE 条目");
            }
        }
        let mut outcome = outcome?;
        outcome.warnings.extend(desc_warnings);
        return Ok(outcome);
    }
    let type_name = obj_type.api_name();
    let base = obj_type.base_rel(name, group);
    let mut source_rel = obj_type.source_rel(name, group);
    // 类测试包含（CCAU）：源码写入 include 资源本身（ED1/752 上不存在
    // .../testclasses/source/main 子资源形态）。URI 强制小写——ED1/752 的
    // URI mapper 只认小写。首写（include 尚不存在）走 POST 创建语义，
    // ⚠️ ED1/752 实证：该路径最终被服务端 403「当前编辑中」卡住，首建
    // 需 SE24/Eclipse 手动完成；include 已存在时的更新流程未及验证。
    let is_test_incl = include == Some("testclasses") && obj_type == ObjectType::Class;
    if is_test_incl {
        source_rel = format!("{}/includes/testclasses", base).to_lowercase();
    }
    // FM 源码规范化：经典注释块签名在这台 SEDI 系统会被拒收
    let source_owned: String;
    let source = if obj_type == ObjectType::Function {
        source_owned = normalize_function_source(source);
        &source_owned
    } else {
        source
    };
    let mut warnings = Vec::new();

    // ⓪ 建立专用 stateful 会话：锁的签发、token 的签发必须同源，
    //    否则柄是死的（无状态签发）或请求被拒（跨会话 token）。
    //    会话与锁同建在对象容器（类）上——include URL 上出生的会话里
    //    锁不可用（ED1/752 实证）。
    let sess_base = base.clone();
    let mut sess = WriteSession::establish(adt, &sess_base).await?;

    // ① 锁。部分旧补丁级别（ED1/752 实证）的 ADT URI mapper 只认小写 URI：
    //    大写锁定报 uriMappingError，小写正常（GET 两种大小写都通）。
    //    命中 uriMappingError 时降级小写 base 重试一次，后续 PUT/元数据/
    //    解锁/激活沿用降级后的 base（会话与 URL 大小写无关）。
    let mut base = base;
    if is_test_incl {
        base = base.to_lowercase();
    }
    // 锁目标：一律对象容器（类）——除 testclasses：include 保存校验的正是
    // CCAU 自己的锁（持类锁保存报 403「当前编辑中」/「已在请求中锁定」，
    // 无锁保存报 423）。include 锁经 lock_object 内的参数降级链取得。
    let mut lock_base = if is_test_incl {
        source_rel.clone()
    } else {
        base.clone()
    };
    let lock = match lock_object(adt, &lock_base, &mut sess).await {
        Ok(l) => l,
        Err(e) if e.key == "ADT_uriMappingError" => {
            tracing::warn!(base = %base, "ADT 锁定 uriMappingError，降级小写 URI 重试");
            base = base.to_lowercase();
            source_rel = source_rel.to_lowercase();
            lock_base = lock_base.to_lowercase();
            lock_object(adt, &lock_base, &mut sess).await?
        }
        Err(e) => return Err(e),
    };
    let transport_used = transport
        .map(str::to_string)
        .filter(|t| !t.trim().is_empty())
        .or_else(|| {
            let c = lock.corrnr.trim();
            (!c.is_empty()).then(|| c.to_string())
        });

    // ② PUT 源码；失败先解锁再报错（不留孤儿锁）
    // testclasses 首写：POST 创建语义 + version=inactive + 不带 corrNr
    //（include 尚未进入传输请求对象清单，ED1 实证带 corrNr 时保存报 SaveFailure）
    let mut put_query: Vec<(String, String)> =
        vec![("lockHandle".into(), lock.lock_handle.clone())];
    if is_test_incl {
        put_query.push(("version".into(), "inactive".into()));
    }
    if let Some(t) = transport_used.as_ref().filter(|_| !is_test_incl) {
        put_query.push(("corrNr".into(), t.clone()));
    }
    let put_query_ref: Vec<(&str, &str)> = put_query
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    // testclasses 首写用 POST：PUT 对尚不存在的 include 报 SaveFailure
    // 「CCAU 不具有任何非活动版本」（ED1/752 实证），POST+include 锁才是创建语义
    let write_method = if is_test_incl {
        axum::http::Method::POST
    } else {
        axum::http::Method::PUT
    };
    let put_resp = match adt
        .request_raw(
            write_method,
            &source_rel,
            &put_query_ref,
            Some(source.as_bytes()),
            Some("text/plain; charset=utf-8"),
            "*/*",
            STATEFUL,
            sess.cookie_header().as_deref(),
            Some(sess.token.as_str()),
        )
        .await
    {
        Ok(r) => r,
        Err(e) => {
            // 尽力解锁；解锁失败只记警告
            if let Err(w) = unlock_object(adt, &lock_base, &lock.lock_handle, &mut sess).await {
                warnings.push(w);
            }
            drop_session(adt, &base, &sess).await;
            return Err(RfcError {
                code: -1,
                status: 502,
                message: format!("写入源码失败: {}", e.message),
                key: "ADT_WRITE_FAILED".into(),
            });
        }
    };
    sess.absorb(&put_resp);
    if !(200..300).contains(&put_resp.status) {
        if let Err(w) = unlock_object(adt, &lock_base, &lock.lock_handle, &mut sess).await {
            warnings.push(w);
        }
        drop_session(adt, &base, &sess).await;
        let body = String::from_utf8_lossy(&put_resp.body);
        let (status, key) = if put_resp.status == 409 {
            (409u16, "OBJECT_LOCKED".to_string())
        } else if put_resp.status == 412 {
            (412, "ETAG_CONFLICT".to_string())
        } else {
            (502, "ADT_WRITE_FAILED".to_string())
        };
        return Err(RfcError {
            code: -1,
            status,
            message: format!(
                "写入源码失败（ADT 返回 {}）: {}",
                put_resp.status,
                truncate(&body, 300)
            ),
            key,
        });
    }

    // ②' 同一把锁下的 FM 元数据 PUT：设 remote-enabled 和/或更新描述（源码
    //     已落库，失败不回滚只降级为警告——rfc_enabled:false / description_set:false）
    let mut rfc_result: Option<bool> = None;
    let mut desc_result: Option<bool> = None;
    if (rfc_enabled || fm_desc.is_some()) && obj_type == ObjectType::Function {
        match fm_update_metadata(
            adt,
            &base,
            &group_or_name(obj_type, name, group),
            &mut sess,
            &lock.lock_handle,
            transport_used.as_deref(),
            fm_desc,
            rfc_enabled,
        )
        .await
        {
            Ok(()) => {
                if rfc_enabled {
                    rfc_result = Some(true);
                }
                if fm_desc.is_some() {
                    desc_result = Some(true);
                }
            }
            Err(w) => {
                if rfc_enabled {
                    warnings.push(format!("设置 remote-enabled 失败: {}", w));
                    rfc_result = Some(false);
                }
                if fm_desc.is_some() {
                    warnings.push(format!("更新函数描述失败: {}", w));
                    desc_result = Some(false);
                }
            }
        }
    }

    // ③ 先解锁再激活（SAP 要求：不解锁时对象自身 ENQUEUE 以 403 拒绝激活）
    if let Err(w) = unlock_object(adt, &lock_base, &lock.lock_handle, &mut sess).await {
        warnings.push(w);
    }
    drop_session(adt, &base, &sess).await;

    // ④ 激活（逻辑结果，不升为传输错误；M2 核账：全类型 inactive 清单
    //    反核 + 静默取消单对象重试——金标 success=true ⟺ 不在清单）
    let name_upper = name.trim().to_uppercase();
    let activated = if activate {
        Some(verified_activation(adt, &base, &name_upper, &mut warnings).await?)
    } else {
        None
    };

    // ⑤ 缓存失效：函数写入成功即清 FUNC_CACHE——下一次接口自省/auto_outputs
    //    必然拿到新签名（否则读到的是写入前的快照）。另外两层各有着落：SAP 侧
    //    函数组加载按连接缓存（池排干由调用方 drain_pool_after_write 处理）；
    //    SDK 描述符缓存按 SYSID 进程级持有、换连接刷不掉，必须用
    //    RfcRemoveFunctionDesc 点名移除（v0.18.1 起写后即做，删除重建的新签名
    //    立即可调，无需 reload/重启——A4H 实测闭环）。
    if obj_type == ObjectType::Function {
        let cleared = sys.meta.invalidate_function(name.trim());
        if cleared {
            tracing::debug!(func = %name.trim(), "写后清除 FUNC_CACHE 条目");
        }
        if let Some(sysid) = sys.sysid() {
            let removed = crate::connection::drop_sdk_function_desc(&sysid, name.trim());
            tracing::debug!(func = %name.trim(), removed, "写后移除 SDK 描述符缓存条目");
        }
    }

    // ⑥ 注册表自动登记：remote-enabled 函数写入成功即获得 draft 条目
    //    （幂等；保留 Agent 已写的 intent/notes）。doc 随代码更新条目文档。
    //    登记失败只降级为警告——注册表是网关本地状态，绝不让它影响 SAP 写入结果。
    let mut registered_alias = None;
    if obj_type == ObjectType::Function && rfc_result == Some(true) {
        let doc = doc.filter(|d| !d.trim().is_empty());
        // ⚠️ 参数顺序：auto_register_func(func_name, system, ...)——2026-11-05
        // A4H 实测发现 v0.15 起两个实参传反（别名成了系统名 a4h-2/a4h-3、
        // func_name 字段成了 "A4H"，交付端口对这些条目全部失效）
        match crate::registry::auto_register_func(
            &name_upper,
            &sys.name,
            (!group.trim().is_empty()).then(|| group.trim()),
            doc,
        ) {
            Ok(alias) => registered_alias = Some(alias),
            Err(e) => warnings.push(format!("注册表自动登记失败（不影响写入）: {}", e.message)),
        }
    }

    Ok(WriteOutcome {
        obj_type: type_name.to_string(),
        name: name.trim().to_uppercase(),
        group: obj_type.needs_group().then(|| group.to_uppercase()),
        source_url: source_rel,
        written: true,
        transport_used,
        rfc_enabled: rfc_result,
        description_set: desc_result,
        registered_alias,
        activated,
        warnings,
    })
}

/// 表/结构（blue 对象）写入编排：GET etag → PUT 源码 → 激活。**全程无锁**。
///
/// DDIC 表和结构是「源码化 DDIC」，ADT 对它们不用编辑锁而用 etag 乐观并发——
/// 没有 stateful 会话、没有 lockHandle，也就没有 423 InvalidLockHandle 一族
/// 的问题（与 prog/class 的锁编排是两套并发模型）。etag 有两个真机实证的
/// 怪癖，都已在实现里吸收：
///
/// - **裸 `text/plain`**：服务端把请求的 content-type 字符串算进 etag，
///   GET（Accept）与 PUT（Content-Type）不一致就 412——charset 后缀都不行；
/// - **If-Match 不带引号**：ADT 把引号当作 etag 值的一部分（RFC 7232 反例）。
///
/// 对象不存在时 GET 的错误经 [`adt_exception_error`] 归一为
/// 409/ADT_ExceptionResourceNotFound，与锁编排路径同形态——
/// `create:true` 的建壳重试因此对表/结构同样生效。
async fn write_ddic_source(
    adt: &AdtEndpoint,
    obj_type: ObjectType,
    name: &str,
    source: &str,
    transport: Option<&str>,
    activate: bool,
) -> Result<WriteOutcome, RfcError> {
    let base = obj_type.base_rel(name, "");
    let source_rel = obj_type.source_rel(name, "");

    // ① GET 现源拿 etag（裸 text/plain，与 PUT 的 Content-Type 同串）
    let get_resp = adt
        .request_raw(
            axum::http::Method::GET,
            &source_rel,
            &[],
            None,
            None,
            "text/plain",
            &[],
            None,
            None,
        )
        .await?;
    if !(200..300).contains(&get_resp.status) {
        let body = String::from_utf8_lossy(&get_resp.body).to_string();
        if body.contains("exc:exception") {
            // 对象缺失的 ADT 说法是 "Error while importing object X from the
            // database"——归一后 is_object_not_exist 可识别
            return Err(adt_exception_error(&body, "读取 DDIC 源码失败"));
        }
        return Err(RfcError {
            code: -1,
            status: 502,
            message: format!(
                "读取 DDIC 源码失败（ADT 返回 {}）: {}",
                get_resp.status,
                truncate(&body, 300)
            ),
            key: "ADT_SOURCE_UNAVAILABLE".into(),
        });
    }
    let etag = get_resp.etag.ok_or_else(|| RfcError {
        code: -1,
        status: 502,
        message: "DDIC 源码读取成功但未返回 ETag（无法做乐观并发写入）".into(),
        key: "ETAG_MISSING".into(),
    })?;

    // ② PUT（If-Match 裸值；corrNr 仅显式给 transport 时带——无锁响应可复用）
    let transport_used = transport
        .map(str::to_string)
        .filter(|t| !t.trim().is_empty());
    let mut query: Vec<(&str, &str)> = Vec::new();
    if let Some(t) = transport_used.as_deref() {
        query.push(("corrNr", t));
    }
    let put_resp = adt
        .request_raw(
            axum::http::Method::PUT,
            &source_rel,
            &query,
            Some(source.as_bytes()),
            Some("text/plain"),
            "*/*",
            &[("If-Match", etag.as_str())],
            None,
            None,
        )
        .await?;
    if !(200..300).contains(&put_resp.status) {
        let body = String::from_utf8_lossy(&put_resp.body).to_string();
        let (status, key) = if put_resp.status == 412 {
            (412u16, "ETAG_CONFLICT".to_string())
        } else if put_resp.status == 409 {
            (409, "OBJECT_LOCKED".to_string())
        } else {
            (502, "ADT_WRITE_FAILED".to_string())
        };
        return Err(RfcError {
            code: -1,
            status,
            message: format!(
                "写入 DDIC 源码失败（ADT 返回 {}）: {}",
                put_resp.status,
                truncate(&body, 300)
            ),
            key,
        });
    }

    // ③ 激活（与锁编排同一通道；逻辑结果，不升为传输错误）
    let name_upper = name.trim().to_uppercase();
    let mut warnings: Vec<String> = Vec::new();
    // ③' 激活核账（M2 推广到全类型；此处原为 tabl/stru 专属反核，静默取消
    //     时单对象重试是新增——此前只改判不重试）
    let activated = if activate {
        Some(verified_activation(adt, &base, &name_upper, &mut warnings).await?)
    } else {
        None
    };

    Ok(WriteOutcome {
        obj_type: obj_type.api_name().to_string(),
        name: name_upper,
        group: None,
        source_url: source_rel,
        written: true,
        transport_used,
        rfc_enabled: None,
        // DDIC 写入路径不适用注册表（仅 rfc_enabled 函数会登记）
        registered_alias: None,
        description_set: None,
        activated,
        warnings,
    })
}

/// FM 元数据 PUT 需要组名：group 参数为空时（不该发生）退回对象名占位。
fn group_or_name(_obj_type: ObjectType, _name: &str, group: &str) -> String {
    group.trim().to_uppercase()
}

/// 描述门禁的 TADIR 对象类型键（表/结构/CDS）。
fn tadir_object_key(obj_type: ObjectType) -> Option<&'static str> {
    match obj_type {
        ObjectType::Table => Some("TABL"),
        ObjectType::Structure => Some("STRU"),
        ObjectType::CdsView => Some("DDLS"),
        _ => None,
    }
}

/// 惰性查对象开发包（描述门禁的 $TMP 豁免判定）。查不到（无 TADIR 行/
/// RFC 失败）→ None，门禁按非 $TMP 处理（宁可错拦不可漏放）。
async fn read_object_devclass(
    sys: &std::sync::Arc<crate::systems::SystemHandle>,
    obj_type: ObjectType,
    name: &str,
) -> Option<String> {
    let object = tadir_object_key(obj_type)?;
    let name_upper = name.trim().to_uppercase();
    let sys_for_conn = std::sync::Arc::clone(sys);
    crate::runtime::run_blocking(sys_for_conn, {
        let sys = std::sync::Arc::clone(sys);
        move |conn| crate::discovery::read_tadir_one(&sys.meta, conn, object, &name_upper)
    })
    .await
    .ok()
    .flatten()
    .map(|t| t.devclass)
}

/// 同锁 FM 元数据 PUT：设 remote-enabled（processingType=rfc）和/或更新描述。
/// 与源码 PUT 同锁执行：GET 元数据（带出描述/组件引用）→ PUT 整文档。
/// 元数据 PUT 是**整文档替换**——不带 description 会把对象描述清空（vsp 实证坑），
/// 所以 `desc_override` 为 None 时必须带回现有描述。
#[allow(clippy::too_many_arguments)]
async fn fm_update_metadata(
    adt: &AdtEndpoint,
    fm_base_rel: &str,
    group: &str,
    sess: &mut WriteSession,
    lock_handle: &str,
    transport: Option<&str>,
    // Some(d) = 把描述更新为 d；None = 保留现有描述（只动 rfc 时）
    desc_override: Option<&str>,
    rfc: bool,
) -> Result<(), String> {
    // 读当前元数据（stateful 会话内）。内容类型按版本协商：S/4 支持 v3，
    // 752/ERP 系统可能只认 v2 甚至默认 xml——406 时逐级降级重试。
    const META_CTS: [&str; 3] = [
        "application/vnd.sap.adt.functions.fmodules.v3+xml",
        "application/vnd.sap.adt.functions.fmodules.v2+xml",
        "application/xml",
    ];
    let mut meta_ct = META_CTS[0];
    let mut meta = String::new();
    for &ct in META_CTS.iter() {
        meta_ct = ct;
        let get_resp = adt
            .request_raw(
                axum::http::Method::GET,
                fm_base_rel,
                &[],
                None,
                None,
                ct,
                STATEFUL,
                sess.cookie_header().as_deref(),
                Some(sess.token.as_str()),
            )
            .await
            .map_err(|e| e.message)?;
        sess.absorb(&get_resp);
        if get_resp.status == 200 {
            meta = String::from_utf8_lossy(&get_resp.body).to_string();
            break;
        }
        if get_resp.status != 406 {
            return Err(format!("元数据读取返回 {}", get_resp.status));
        }
        // 406（内容类型不协商）→ 尝试下一个内容类型
    }
    if meta.is_empty() {
        return Err("元数据读取失败：fmodules v3/v2/默认 xml 均不被接受（406）".to_string());
    }
    let elems = walk_xml(&meta);
    let root = elems.iter().find(|e| e.name == "abapFunctionModule");
    let attr = |k: &str| -> String { root.and_then(|e| e.attr(k)).unwrap_or("").to_string() };
    let already_rfc = attr("processingType") == "rfc";
    // 目标 processingType：请求 rfc 或已是 rfc → rfc；纯描述更新保持原值
    // （desc-only 更新绝不能把 normal FM 悄悄翻成 rfc）
    let pt_now = attr("processingType");
    let target_pt = if already_rfc || rfc {
        "rfc".to_string()
    } else if pt_now.is_empty() {
        "normal".to_string()
    } else {
        pt_now.clone()
    };
    // 幂等：目标形态与现状一致（rfc 与描述都无变化）就不发 PUT
    let desc_now = attr("description");
    if target_pt == pt_now && !desc_override.is_some_and(|d| d != desc_now) {
        return Ok(());
    }
    let container_uri = elems
        .iter()
        .find(|e| e.name == "containerRef")
        .and_then(|e| e.attr("uri"))
        .unwrap_or("")
        .to_string();
    let release_state = attr("releaseState");
    let rfc_scope = attr("rfcScope");
    let rfc_version = attr("rfcVersion");
    let mut extra = String::new();
    if !release_state.is_empty() {
        extra.push_str(&format!(
            " fmodule:releaseState=\"{}\"",
            xml_attr_escape(&release_state)
        ));
    }
    if !rfc_scope.is_empty() {
        extra.push_str(&format!(
            " fmodule:rfcScope=\"{}\"",
            xml_attr_escape(&rfc_scope)
        ));
    }
    if !rfc_version.is_empty() {
        extra.push_str(&format!(
            " fmodule:rfcVersion=\"{}\"",
            xml_attr_escape(&rfc_version)
        ));
    }
    let fm_name = attr("name");
    let fm_name = if fm_name.is_empty() {
        fm_base_rel.rsplit('/').next().unwrap_or("").to_string()
    } else {
        fm_name
    };
    let desc = match desc_override {
        Some(d) => d.to_string(),
        None => attr("description"),
    };
    let body = if meta_ct == META_CTS[0] {
        // v3 契约：合成最小文档（S/4 实证可用）
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
<fmodule:abapFunctionModule xmlns:fmodule=\"http://www.sap.com/adt/functions/fmodules\" \
xmlns:adtcore=\"http://www.sap.com/adt/core\" \
adtcore:description=\"{desc}\" adtcore:name=\"{name}\" adtcore:type=\"FUGR/FF\" \
fmodule:processingType=\"{pt}\"{extra}>\
<adtcore:containerRef adtcore:name=\"{group}\" adtcore:type=\"FUGR/F\" adtcore:uri=\"{uri}\"/>\
</fmodule:abapFunctionModule>",
            desc = xml_attr_escape(&desc),
            name = xml_attr_escape(&fm_name),
            pt = xml_attr_escape(&target_pt),
            extra = extra,
            group = xml_attr_escape(group),
            uri = xml_attr_escape(&container_uri),
        )
    } else {
        // v2 等旧契约（如 ED1/752）：元数据 PUT 是整文档替换，合成最小文档会
        // 触发 ExceptionResourceSaveFailure——把 GET 回的原文档原位改写后整篇
        // 回写，保留系统期望的全部属性。
        let mut doc = meta.clone();
        if rfc && !already_rfc {
            let flipped = doc.replace("processingType=\"normal\"", "processingType=\"rfc\"");
            if flipped == doc {
                // 没有 normal 属性可翻转（属性单引号/顺序等异常形态）：显式报错——
                // 此前原样回写会静默「成功」，rfc_enabled 实际没生效还照常注册 alias
                return Err(format!(
                    "FM 元数据无 processingType=\"normal\" 可翻转（契约形态异常，Content-Type {meta_ct}）——remote-enabled 未设置"
                ));
            }
            doc = flipped;
        }
        if let Some(d) = desc_override {
            doc = replace_xml_attr_value(
                &doc,
                "adtcore:description",
                &xml_attr_escape(d),
            )
            .ok_or_else(|| {
                format!(
                    "FM 元数据无 adtcore:description 属性可更新（契约形态异常，Content-Type {meta_ct}）"
                )
            })?;
        }
        doc
    };
    let mut query: Vec<(&str, &str)> = vec![("lockHandle", lock_handle)];
    if let Some(t) = transport.filter(|t| !t.trim().is_empty()) {
        query.push(("corrNr", t));
    }
    let put_resp = adt
        .request_raw(
            axum::http::Method::PUT,
            fm_base_rel,
            &query,
            Some(body.as_bytes()),
            Some(meta_ct),
            "*/*",
            STATEFUL,
            sess.cookie_header().as_deref(),
            Some(sess.token.as_str()),
        )
        .await
        .map_err(|e| e.message)?;
    sess.absorb(&put_resp);
    if (200..300).contains(&put_resp.status) {
        Ok(())
    } else {
        Err(format!(
            "ADT 返回 {}: {}",
            put_resp.status,
            truncate(&String::from_utf8_lossy(&put_resp.body), 1200)
        ))
    }
}

/// 原位替换 XML 文档里某属性的第一个值（`attr="…"` 的引号内内容）。
/// 属性不存在 → None。用于 v2 元数据整文档回写通道的描述更新。
fn replace_xml_attr_value(doc: &str, attr: &str, new_value_escaped: &str) -> Option<String> {
    let needle = format!("{attr}=\"");
    let start = doc.find(&needle)? + needle.len();
    let end = doc[start..].find('"')? + start;
    Some(format!(
        "{}{}{}",
        &doc[..start],
        new_value_escaped,
        &doc[end..]
    ))
}

// ========================================================================
