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

//! # 结构化对象：RAP Service Binding (SRVB) + Message Class (MSAG)
//!
//! 本文件由 objects 域拆分生成（v1.0.0 工程化整理）——内容原样搬移。

use crate::adt::{encode_path_segment, AdtEndpoint};

use crate::error::RfcError;

use super::*;

// RAP Service Binding (SRVB)：创建 + 发布/取消发布（Phase 3）
// ========================================================================

const CT_SRVB: &str = "application/vnd.sap.adt.businessservices.servicebinding.v2+xml";
const CT_MSAG: &str = "application/vnd.sap.adt.mc.messageclass+xml";

/// SRVB 创建参数（元数据型对象，无文本源码，必须指定关联的 SRVD）。
#[derive(Clone)]
pub struct SrvbCreateSpec {
    pub description: String,
    pub devclass: String,
    pub transport: Option<String>,
    /// 关联的 Service Definition（SRVD）名称（必填）
    pub service_definition: String,
    /// 绑定类型（默认 "ODATA"）
    pub binding_type: String,
    /// 绑定版本（默认 "V4"，可选 "V2"）
    pub binding_version: String,
    /// 绑定分类（默认 "0" = Web API，"1" = UI）
    pub binding_category: String,
}

pub(crate) fn build_srvb_create_xml(name: &str, spec: &SrvbCreateSpec) -> String {
    let upper = name.trim().to_uppercase();
    let srvd_upper = spec.service_definition.trim().to_uppercase();
    let srvd_lower = encode_path_segment(&srvd_upper.to_lowercase());
    let dev = if spec.devclass.trim().is_empty() {
        "$TMP".to_string()
    } else {
        spec.devclass.trim().to_uppercase()
    };
    let btype = if spec.binding_type.trim().is_empty() {
        "ODATA"
    } else {
        spec.binding_type.trim()
    };
    let bver = if spec.binding_version.trim().is_empty() {
        "V4"
    } else {
        spec.binding_version.trim()
    };
    let bcat = if spec.binding_category.trim().is_empty() {
        "0"
    } else {
        spec.binding_category.trim()
    };
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
<srvb:serviceBinding xmlns:srvb=\"http://www.sap.com/adt/ddic/ServiceBindings\" \
xmlns:adtcore=\"http://www.sap.com/adt/core\" \
adtcore:description=\"{desc}\" adtcore:name=\"{name}\" adtcore:type=\"SRVB/SVB\">\
<adtcore:packageRef adtcore:name=\"{dev}\"/>\
<srvb:services srvb:name=\"{name}\">\
<srvb:content srvb:version=\"0001\">\
<srvb:serviceDefinition adtcore:uri=\"/sap/bc/adt/ddic/srvd/sources/{srvd_lower}\" \
adtcore:type=\"SRVD/SRV\" adtcore:name=\"{srvd_upper}\"/>\
</srvb:content>\
</srvb:services>\
<srvb:binding srvb:type=\"{btype}\" srvb:version=\"{bver}\" srvb:category=\"{bcat}\">\
<srvb:implementation adtcore:name=\"{name}\"/>\
</srvb:binding>\
</srvb:serviceBinding>",
        desc = xml_attr_escape(spec.description.trim()),
        name = xml_attr_escape(&upper),
        dev = xml_attr_escape(&dev),
        srvd_lower = srvd_lower,
        srvd_upper = xml_attr_escape(&srvd_upper),
        btype = xml_attr_escape(&btype.to_uppercase()),
        bver = xml_attr_escape(&bver.to_uppercase()),
        bcat = xml_attr_escape(bcat),
    )
}

/// 创建 RAP Service Binding（并可选立即激活）。
pub async fn create_srvb_object(
    adt: &AdtEndpoint,
    name: &str,
    spec: &SrvbCreateSpec,
    activate: bool,
) -> Result<serde_json::Value, RfcError> {
    if spec.service_definition.trim().is_empty() {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: "创建 srvb 必须提供 service_definition（关联的 SRVD 名称）".into(),
            key: "SRVB_DEFINITION_REQUIRED".into(),
        });
    }
    // 描述门禁：SRVB 走专用元数据创建契约，不经 create_object 的通用门——
    // 在这里补上同一套校验（空/懒描述拒绝；$TMP 空描述回落对象名）
    let defaulted;
    let spec_owned;
    let spec = {
        let (effective, d) = validate_object_description(&spec.description, name, &spec.devclass)?;
        defaulted = d;
        if effective == spec.description {
            spec
        } else {
            spec_owned = SrvbCreateSpec {
                description: effective,
                ..spec.clone()
            };
            &spec_owned
        }
    };
    let body = build_srvb_create_xml(name, spec);
    create_post_adt(
        adt,
        "businessservices/bindings",
        &body,
        spec.transport.as_deref(),
        CT_SRVB,
    )
    .await?;

    let upper = name.trim().to_uppercase();
    let base = ObjectType::Srvb.base_rel(&upper, "");
    let mut srvb_warnings: Vec<String> = Vec::new();
    let activated = if activate {
        Some(verified_activation(adt, &base, &upper, &mut srvb_warnings).await?)
    } else {
        None
    };

    let mut out = serde_json::json!({
        "type": "srvb",
        "name": upper,
        "service_definition": spec.service_definition.trim().to_uppercase(),
        "binding_type": if spec.binding_type.trim().is_empty() { "ODATA".to_string() } else { spec.binding_type.trim().to_uppercase() },
        "binding_version": if spec.binding_version.trim().is_empty() { "V4".to_string() } else { spec.binding_version.trim().to_uppercase() },
        "created": true,
        "activated": activated,
        "warnings": srvb_warnings,
    });
    if defaulted {
        out["description_defaulted"] = serde_json::json!(true);
    }
    Ok(out)
}

/// 发布或取消发布 RAP Service Binding。
///
/// 先读取 SRVB 元数据判断协议版本（OData V2 / V4）及服务名/版本号：
/// - **OData V2**（A4H 816 实证）：`POST businessservices/odatav2/{publishjobs|unpublishjobs}?servicename=...&serviceversion=...`
/// - **OData V4 / 其他**：先尝试 `POST|DELETE businessservices/bindings/{name}/publishedstates`，
///   404 时回退 `POST businessservices/odatav4/{publishjobs|unpublishjobs}`。
pub async fn publish_service_binding(
    adt: &AdtEndpoint,
    name: &str,
    publish: bool,
) -> Result<serde_json::Value, RfcError> {
    let upper = name.trim().to_uppercase();
    let base = ObjectType::Srvb.base_rel(&upper, "");

    // ① 读当前 SRVB 元数据提取 binding version、service name 与 service version
    let meta_resp = adt
        .request_raw(
            axum::http::Method::GET,
            &base,
            &[],
            None,
            None,
            "*/*",
            &[],
            None,
            None,
        )
        .await?;
    let meta_xml = String::from_utf8_lossy(&meta_resp.body).to_string();
    if !(200..300).contains(&meta_resp.status) {
        if meta_xml.contains("exc:exception") {
            return Err(adt_exception_error(&meta_xml, "读取 Service Binding 失败"));
        }
        return Err(RfcError {
            code: -1,
            status: meta_resp.status,
            message: format!(
                "Service Binding {upper} 读取失败（HTTP {}）",
                meta_resp.status
            ),
            key: "SRVB_READ_FAILED".into(),
        });
    }

    let mut binding_version = String::from("V2");
    let mut service_name = upper.clone();
    let mut service_version = String::from("0001");
    for e in walk_xml(&meta_xml) {
        match e.name.as_str() {
            "binding" => {
                if let Some(v) = e.attr("version").filter(|s| !s.is_empty()) {
                    binding_version = v.to_uppercase();
                }
            }
            "services" => {
                if let Some(n) = e.attr("name").filter(|s| !s.is_empty()) {
                    service_name = n.to_string();
                }
            }
            "content" if e.parent_is("services") => {
                if let Some(v) = e.attr("version").filter(|s| !s.is_empty()) {
                    service_version = v.to_string();
                }
            }
            _ => {}
        }
    }

    let job_body = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
<adtcore:objectReferences xmlns:adtcore=\"http://www.sap.com/adt/core\">\
<adtcore:objectReference adtcore:name=\"{}\"/>\
</adtcore:objectReferences>",
        xml_attr_escape(&upper)
    );
    let job_action = if publish {
        "publishjobs"
    } else {
        "unpublishjobs"
    };

    // ② 按绑定版本选择发布通道
    let (resp, via) = if binding_version == "V2" {
        let rel = format!("businessservices/odatav2/{job_action}");
        let r = adt
            .request_raw(
                axum::http::Method::POST,
                &rel,
                &[
                    ("servicename", service_name.as_str()),
                    ("serviceversion", service_version.as_str()),
                ],
                Some(job_body.as_bytes()),
                Some("application/xml"),
                "*/*",
                &[],
                None,
                None,
            )
            .await?;
        (r, format!("odatav2/{job_action}"))
    } else {
        // V4 / 其他：先试 publishedstates，404 则回退 odatav4/{publishjobs|unpublishjobs}
        let rel_ps = format!("{base}/publishedstates");
        let method = if publish {
            axum::http::Method::POST
        } else {
            axum::http::Method::DELETE
        };
        let r = adt
            .request_raw(
                method,
                &rel_ps,
                &[],
                None,
                if publish {
                    Some("application/json")
                } else {
                    None
                },
                "application/json, application/xml, */*",
                &[],
                None,
                None,
            )
            .await?;
        if r.status == 404 {
            let rel = format!("businessservices/odatav4/{job_action}");
            let r2 = adt
                .request_raw(
                    axum::http::Method::POST,
                    &rel,
                    &[
                        ("servicename", service_name.as_str()),
                        ("serviceversion", service_version.as_str()),
                    ],
                    Some(job_body.as_bytes()),
                    Some("application/xml"),
                    "*/*",
                    &[],
                    None,
                    None,
                )
                .await?;
            (r2, format!("odatav4/{job_action}"))
        } else {
            (r, "publishedstates".to_string())
        }
    };

    let text = String::from_utf8_lossy(&resp.body).to_string();
    if !(200..300).contains(&resp.status) {
        let action = if publish {
            "发布 Service Binding 失败"
        } else {
            "取消发布 Service Binding 失败"
        };
        if text.contains("exc:exception") {
            return Err(adt_exception_error(&text, action));
        }
        return Err(RfcError {
            code: -1,
            status: if resp.status >= 400 { resp.status } else { 502 },
            message: format!(
                "{action}（ADT 返回 {}）: {}",
                resp.status,
                truncate(&text, 400)
            ),
            key: "SRVB_PUBLISH_FAILED".into(),
        });
    }
    let mut severity: Option<String> = None;
    let mut message: Option<String> = None;
    for e in walk_xml(&text) {
        match e.name.as_str() {
            "SEVERITY" if !e.text.is_empty() => severity = Some(e.text),
            "SHORT_TEXT" if !e.text.is_empty() => message = Some(e.text),
            _ => {}
        }
    }
    let ok = severity
        .as_deref()
        .map(|s| s.eq_ignore_ascii_case("OK") || s.eq_ignore_ascii_case("W"))
        .unwrap_or(true);
    let detail: serde_json::Value = serde_json::from_str(&text)
        .unwrap_or_else(|_| serde_json::Value::String(text.trim().to_string()));
    Ok(serde_json::json!({
        "type": "srvb",
        "name": upper,
        "binding_version": binding_version,
        "service_name": service_name,
        "service_version": service_version,
        "published": publish && ok,
        "severity": severity,
        "message": message,
        "via": via,
        "status": resp.status,
        "detail": detail,
    }))
}

// ========================================================================
// Message Class (MSAG)：结构化消息表读写（Phase 3）
// ========================================================================

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct MessageEntry {
    /// 3 位消息号（如 "001"；传入 "1" 会自动左补零为 "001"）
    pub number: String,
    /// 短文本（最多 73 字符）
    pub text: String,
    /// 是否自解释（默认 true）
    #[serde(default = "default_true_msg")]
    pub self_explanatory: bool,
}

fn default_true_msg() -> bool {
    true
}

pub(crate) struct ParsedMessageClass {
    pub(crate) name: String,
    description: Option<String>,
    pub(crate) package: Option<String>,
    pub(crate) messages: Vec<MessageEntry>,
}

pub(crate) fn parse_message_class_xml(xml: &str) -> ParsedMessageClass {
    let mut name = String::new();
    let mut description = None;
    let mut package = None;
    let mut messages = Vec::new();
    for e in walk_xml(xml) {
        match e.name.as_str() {
            "messageClass" => {
                if let Some(n) = e.attr("name") {
                    name = n.to_string();
                }
                description = e.attr("description").map(str::to_string);
            }
            "packageRef" if package.is_none() => {
                package = e.attr("name").filter(|s| !s.is_empty()).map(str::to_string);
            }
            "messages" => {
                if let Some(no) = e.attr("msgno").filter(|s| !s.is_empty()) {
                    messages.push(MessageEntry {
                        number: no.to_string(),
                        text: e.attr("msgtext").unwrap_or("").to_string(),
                        self_explanatory: e.attr("selfexplainatory") != Some("false"),
                    });
                }
            }
            _ => {}
        }
    }
    ParsedMessageClass {
        name,
        description,
        package,
        messages,
    }
}

fn normalize_msgno(raw: &str) -> Result<String, RfcError> {
    let s = raw.trim();
    if s.is_empty() || s.len() > 3 || !s.chars().all(|c| c.is_ascii_digit()) {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: format!("消息号须为 1~3 位数字（000~999），收到: {raw:?}"),
            key: "MSAG_MSGNO_INVALID".into(),
        });
    }
    Ok(format!("{:0>3}", s))
}

pub(crate) fn build_message_class_xml(
    name: &str,
    description: &str,
    package: &str,
    messages: &[MessageEntry],
) -> Result<String, RfcError> {
    let upper = name.trim().to_uppercase();
    let mut items = String::new();
    for m in messages {
        let no = normalize_msgno(&m.number)?;
        let self_exp = if m.self_explanatory { "true" } else { "false" };
        items.push_str(&format!(
            "<mc:messages mc:msgno=\"{no}\" mc:msgtext=\"{}\" mc:selfexplainatory=\"{self_exp}\"/>",
            xml_attr_escape(&m.text)
        ));
    }
    Ok(format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
<mc:messageClass xmlns:mc=\"http://www.sap.com/adt/MessageClass\" \
xmlns:adtcore=\"http://www.sap.com/adt/core\" \
adtcore:description=\"{}\" adtcore:name=\"{}\" adtcore:type=\"MSAG/N\">\
<adtcore:packageRef adtcore:name=\"{}\"/>\
{items}\
</mc:messageClass>",
        xml_attr_escape(description),
        xml_attr_escape(&upper),
        xml_attr_escape(package),
    ))
}

/// `GET /api/objects/msag/{name}/messages` —— 读取消息类短文本列表。
pub async fn read_message_class(
    adt: &AdtEndpoint,
    name: &str,
) -> Result<serde_json::Value, RfcError> {
    let base = ObjectType::Msag.base_rel(name, "");
    let resp = adt
        .request_raw(
            axum::http::Method::GET,
            &base,
            &[],
            None,
            None,
            "*/*",
            &[],
            None,
            None,
        )
        .await?;
    let xml = String::from_utf8_lossy(&resp.body).to_string();
    if !(200..300).contains(&resp.status) {
        if xml.contains("exc:exception") {
            return Err(adt_exception_error(&xml, "读取消息类失败"));
        }
        return Err(RfcError {
            code: -1,
            status: resp.status,
            message: format!(
                "读取消息类失败（HTTP {}）: {}",
                resp.status,
                truncate(&xml, 300)
            ),
            key: "MSAG_READ_FAILED".into(),
        });
    }
    let parsed = parse_message_class_xml(&xml);
    Ok(serde_json::json!({
        "type": "msag",
        "name": if parsed.name.is_empty() { name.trim().to_uppercase() } else { parsed.name },
        "description": parsed.description,
        "package": parsed.package,
        "count": parsed.messages.len(),
        "messages": parsed.messages,
    }))
}

/// `PUT /api/objects/msag/{name}/messages` —— 全量更新消息类条目（先读元信息与锁，再 PUT，解锁）。
pub async fn write_message_class(
    adt: &AdtEndpoint,
    name: &str,
    messages: &[MessageEntry],
    description: Option<&str>,
    transport: Option<&str>,
) -> Result<serde_json::Value, RfcError> {
    let upper = name.trim().to_uppercase();
    let base = ObjectType::Msag.base_rel(&upper, "");

    // ① 读当前文档拿现有 description / package / etag
    let get_resp = adt
        .request_raw(
            axum::http::Method::GET,
            &base,
            &[],
            None,
            None,
            "*/*",
            &[],
            None,
            None,
        )
        .await?;
    let cur_xml = String::from_utf8_lossy(&get_resp.body).to_string();
    if !(200..300).contains(&get_resp.status) {
        if cur_xml.contains("exc:exception") {
            return Err(adt_exception_error(&cur_xml, "读取消息类失败"));
        }
        return Err(RfcError {
            code: -1,
            status: get_resp.status,
            message: format!("消息类 {upper} 不存在或不可读（HTTP {}）", get_resp.status),
            key: "MSAG_READ_FAILED".into(),
        });
    }
    let parsed = parse_message_class_xml(&cur_xml);
    let desc = description
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(parsed.description.as_deref())
        .unwrap_or(&upper);
    let pkg = parsed.package.as_deref().unwrap_or("$TMP");
    let xml = build_message_class_xml(&upper, desc, pkg, messages)?;

    // ② 建立 stateful 会话并尝试 LOCK；若 SAP 对 MSAG 不走编辑锁则退回无锁 PUT
    let mut sess = WriteSession::establish(adt, &base).await?;
    let lock_res = lock_object(adt, &base, &mut sess).await;
    let put_result = match lock_res {
        Ok(lock) => {
            let mut query: Vec<(&str, &str)> = vec![("lockHandle", lock.lock_handle.as_str())];
            let tr_used = transport
                .filter(|t| !t.trim().is_empty())
                .or_else(|| (!lock.corrnr.trim().is_empty()).then_some(lock.corrnr.as_str()));
            if let Some(tr) = tr_used {
                query.push(("corrNr", tr));
            }
            let r = adt
                .request_raw(
                    axum::http::Method::PUT,
                    &base,
                    &query,
                    Some(xml.as_bytes()),
                    Some(CT_MSAG),
                    "*/*",
                    STATEFUL,
                    sess.cookie_header().as_deref(),
                    Some(sess.token.as_str()),
                )
                .await;
            let _ = unlock_object(adt, &base, &lock.lock_handle, &mut sess).await;
            r
        }
        Err(e) if e.key == "OBJECT_LOCKED" => {
            drop_session(adt, &base, &sess).await;
            return Err(e);
        }
        Err(_) => {
            let mut query: Vec<(&str, &str)> = Vec::new();
            if let Some(tr) = transport.filter(|t| !t.trim().is_empty()) {
                query.push(("corrNr", tr));
            }
            adt.request_raw(
                axum::http::Method::PUT,
                &base,
                &query,
                Some(xml.as_bytes()),
                Some(CT_MSAG),
                "*/*",
                &[],
                None,
                None,
            )
            .await
        }
    };
    drop_session(adt, &base, &sess).await;

    let resp = put_result?;
    let body_text = String::from_utf8_lossy(&resp.body).to_string();
    if !(200..300).contains(&resp.status) {
        if body_text.contains("exc:exception") {
            return Err(adt_exception_error(&body_text, "写入消息类失败"));
        }
        return Err(RfcError {
            code: -1,
            status: if resp.status >= 400 { resp.status } else { 502 },
            message: format!(
                "写入消息类失败（ADT 返回 {}）: {}",
                resp.status,
                truncate(&body_text, 400)
            ),
            key: "MSAG_WRITE_FAILED".into(),
        });
    }

    Ok(serde_json::json!({
        "type": "msag",
        "name": upper,
        "description": desc,
        "package": pkg,
        "written": true,
        "count": messages.len(),
    }))
}

// ========================================================================
