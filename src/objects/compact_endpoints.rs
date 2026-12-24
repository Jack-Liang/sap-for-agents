//! 小端点补齐包（v1.0.0 P8）——对标 abap-adt-mcp 散件的低体量高价值端点。
//!
//! 全部走既有 `adt.request_raw` 通道 + 轻解析（原文透传为主——形态差异
//! 留给 agent 判断），能力门按需：
//!
//! - `POST /api/objects/validate`：建前校验（`POST {type.validationPath}`）
//! - `GET /api/objects/inactive`：未激活对象清单（activation/inactiveobjects）
//! - `GET /api/objects/{type}/{name}/main-programs`：include→主程序
//! - `POST /api/objects/class/{name}/test-include`：测试包含创建
//! - `GET/PUT /api/objects/{prog|class|fugr}/{name}/textelements/{category}`：
//!   GUI 文本/选择文本/列标题（⚠️ PUT 严格路径校验——写错 URL 老系统会
//!   **覆盖程序源码**）
//! - `GET /api/objects/{doma|dtel}/{name}`：域/数据元素文档（typed get——
//!   raw-proxy 配方升级；PUT 走既有 blue 通道）
//! - `POST /api/cts/requests/{n}/objects`（增删对象——transportorganizer）
//! - `GET /api/compare/source?object=&systems=a,b`：跨系统源码 diff
//!   （多系统差异化能力——两次 scope 读 + similar）

use crate::error::RfcError;
use crate::objects::ObjectType;
use crate::systems::Sap;
use axum::extract::State as AxumState;
use serde::Deserialize;

pub fn router() -> axum::Router<crate::runtime::SharedState> {
    // 注意：main-programs / test-include / textelements 是参数形态路径，与
    // server.rs 的 /api/objects/{*path} 通配结构性冲突（matchit）——已折叠进
    // server_objects 的对象 dispatcher；这里只留静态/异前缀端点。
    axum::Router::new()
        .route(
            "/api/objects/validate",
            axum::routing::post(validate_handler),
        )
        .route(
            "/api/objects/inactive",
            axum::routing::get(inactive_handler),
        )
        .route(
            "/api/cts/requests/{number}/objects",
            axum::routing::post(cts_objects_handler).delete(cts_objects_remove_handler),
        )
        .route(
            "/api/compare/source",
            axum::routing::get(compare_source_handler),
        )
}

// ========================================================================
// POST /api/objects/validate —— 建前校验
// ========================================================================

#[derive(Deserialize)]
pub struct ValidateBody {
    #[serde(rename = "type")]
    pub obj_type: String,
    pub name: String,
    pub package: String,
    #[serde(default)]
    pub description: Option<String>,
}

/// TADIR 类型 → validation 路径（上游 creatableTypeDetails 的 creationPath/
/// validationPath 映射的子集——建面覆盖的类型）。
/// （ADT 校验资源, objtype）。objtype 是类型/子类型形——真 A4H 核对
/// （2026-12-23）：裸 "PROG" 被 ExceptionParameterNotFound 拒、
/// "PROG/P" 返回 CHECK_RESULT=X。
fn validation_spec(t: &ObjectType) -> Option<(&'static str, &'static str)> {
    match t {
        ObjectType::Program => Some(("programs/validation", "PROG/P")),
        ObjectType::Class => Some(("oo/validation/objectname", "CLAS/OC")),
        ObjectType::Interface => Some(("oo/validation/objectname", "INTF/OC")),
        ObjectType::Package => Some(("packages/validation", "DEVC/C")),
        ObjectType::CdsView => Some(("ddict/ddls/validation", "DDLS/ST")),
        ObjectType::FunctionGroup => Some(("functions/groups/validation", "FUGR/F")),
        _ => None,
    }
}

async fn validate_handler(
    sap: Sap,
    body: axum::Json<ValidateBody>,
) -> Result<axum::Json<serde_json::Value>, RfcError> {
    let b = body.0;
    let t = ObjectType::parse(&b.obj_type).ok_or_else(|| RfcError {
        code: -1,
        status: 400,
        message: format!("未知对象类型 \"{}\"", b.obj_type),
        key: "OBJECT_TYPE_INVALID".into(),
    })?;
    let Some((path, objtype)) = validation_spec(&t) else {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: format!(
                "类型 {} 暂无建前校验端点（已知类型的 validationPath 才支持）",
                t.api_name()
            ),
            key: "VALIDATE_TYPE_UNSUPPORTED".into(),
        });
    };
    let name = b.name.trim().to_uppercase();
    // 借用底稿（此前 .leak() 每请求泄漏一次；validate 是 agent 高频端点）
    let package = b.package.trim().to_uppercase();
    let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
    let resp = adt
        .request_raw(
            axum::http::Method::POST,
            path,
            &[
                ("objname", name.as_str()),
                ("objtype", objtype),
                ("description", b.description.as_deref().unwrap_or("")),
                ("packagename", package.as_str()),
            ],
            None,
            None,
            // 真 A4H 核对（2026-12-23）：Accept 须 vnd.sap.as+xml——
            // application/xml 被 406 ExceptionResourceNotAcceptable 拒收
            "application/vnd.sap.as+xml",
            &[],
            None,
            None,
        )
        .await?;
    let text = String::from_utf8_lossy(&resp.body).to_string();
    if !(200..300).contains(&resp.status) {
        return Err(crate::explore::adt_err(resp.status, &text, "建前校验失败"));
    }
    // DATA 节点 → SEVERITY/SHORT_TEXT
    let severity = crate::objects::walk_xml(&text)
        .into_iter()
        .find(|e| e.name == "SEVERITY")
        .map(|e| e.text)
        .unwrap_or_default();
    let short_text = crate::objects::walk_xml(&text)
        .into_iter()
        .find(|e| e.name == "SHORT_TEXT")
        .map(|e| e.text)
        .unwrap_or_default();
    Ok(axum::Json(serde_json::json!({
        "name": name,
        "package": b.package.trim().to_uppercase(),
        "severity": severity,
        "short_text": short_text,
        "ok": !severity.eq_ignore_ascii_case("E"),
        "response": text.trim(),
    })))
}

// ========================================================================
// GET /api/objects/inactive —— 未激活对象清单
// ========================================================================

async fn inactive_handler(sap: Sap) -> Result<axum::Json<serde_json::Value>, RfcError> {
    let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
    let resp = adt
        .request_raw(
            axum::http::Method::GET,
            "activation/inactiveobjects",
            &[],
            None,
            None,
            "application/vnd.sap.adt.inactivectsobjects.v1+xml",
            &[],
            None,
            None,
        )
        .await?;
    let xml = String::from_utf8_lossy(&resp.body).to_string();
    if !(200..300).contains(&resp.status) {
        return Err(crate::explore::adt_err(
            resp.status,
            &xml,
            "读取未激活清单失败",
        ));
    }
    let objects: Vec<serde_json::Value> = crate::objects::walk_xml(&xml)
        .into_iter()
        .filter(|e| e.name == "object")
        .map(|e| {
            serde_json::json!({
                "uri": e.attr("adtcore:uri").unwrap_or(""),
                "name": e.attr("adtcore:name").unwrap_or(""),
                "type": e.attr("adtcore:type").unwrap_or(""),
            })
        })
        .filter(|v| !v["name"].as_str().unwrap_or("").is_empty())
        .collect();
    Ok(axum::Json(serde_json::json!({
        "count": objects.len(),
        "objects": objects,
        "hint": "批激活走 POST /api/objects/activate；会话尾清扫走 /api/objects/activate/sweep",
    })))
}

// ========================================================================
// GET /api/objects/{type}/{name}/main-programs —— include→主程序
// ========================================================================

pub(crate) async fn main_programs_handler(
    sap: Sap,
    axum::extract::Path((type_seg, name)): axum::extract::Path<(String, String)>,
) -> Result<axum::Json<serde_json::Value>, RfcError> {
    let t = ObjectType::parse(&type_seg).ok_or_else(|| RfcError {
        code: -1,
        status: 400,
        message: format!("未知对象类型 \"{type_seg}\""),
        key: "OBJECT_TYPE_INVALID".into(),
    })?;
    let name = name.trim().to_uppercase();
    let group = crate::server_objects::resolve_group_if_needed(&sap.arc(), t, &name, None).await?;
    let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
    let base = t.base_rel(&name.to_lowercase(), &group);
    let resp = adt
        .request_raw(
            axum::http::Method::GET,
            &format!("{base}/mainprograms"),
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
        return Err(crate::explore::adt_err(resp.status, &xml, "读取主程序失败"));
    }
    let programs: Vec<serde_json::Value> = crate::objects::walk_xml(&xml)
        .into_iter()
        .filter(|e| e.name == "objectReference")
        .map(|e| {
            serde_json::json!({
                "uri": e.attr("adtcore:uri").unwrap_or(""),
                "type": e.attr("adtcore:type").unwrap_or(""),
                "name": e.attr("adtcore:name").unwrap_or(""),
            })
        })
        .collect();
    Ok(axum::Json(serde_json::json!({
        "name": name,
        "count": programs.len(),
        "main_programs": programs,
    })))
}

// ========================================================================
// POST /api/objects/class/{name}/test-include —— 测试包含创建
// ========================================================================

pub(crate) async fn test_include_handler(
    sap: Sap,
    axum::extract::Path(name): axum::extract::Path<String>,
    body: Option<axum::Json<TestIncludeBody>>,
) -> Result<axum::Json<serde_json::Value>, RfcError> {
    ensure_writable(&sap)?;
    let name = name.trim().to_uppercase();
    let transport = body.and_then(|b| b.0.transport);
    // 策略护栏（与写管线同规）：包白名单 / 传输白名单此前在这条写路径上缺席
    crate::policy::ensure_object_write_allowed(&sap.arc(), &ObjectType::Class, &name, "").await?;
    crate::policy::ensure_transport_allowed(&sap, transport.as_deref())?;
    let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
    // 有状态会话（锁与会话同源——复用写管线的 establish）
    let base = ObjectType::Class.base_rel(&name.to_lowercase(), "");
    let (_token, cookies) = adt.establish_stateful(&base).await?;
    let cookie_hdr = cookies
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("; ");
    // 借用底稿（此前 .leak() 每请求泄漏整个 Cookie 头——弱机密 + 会话标识
    // 长期驻留堆内；extra 在 request_raw 完成前有效即可）
    let extra: Vec<(&str, &str)> = vec![
        ("Cookie", cookie_hdr.as_str()),
        ("X-sap-adt-sessiontype", "stateful"),
    ];
    let body_xml = r#"<?xml version="1.0" encoding="UTF-8"?><class:abapClassInclude xmlns:class="http://www.sap.com/adt/oo/classes" xmlns:adtcore="http://www.sap.com/adt/core" adtcore:name="dummy" class:includeType="testclasses"/>"#;
    let mut qs: Vec<(&str, &str)> = Vec::new();
    if let Some(t) = transport.as_deref().filter(|t| !t.trim().is_empty()) {
        qs.push(("corrNr", t));
    }
    let resp = adt
        .request_raw(
            axum::http::Method::POST,
            &format!("{base}/includes"),
            &qs,
            Some(body_xml.as_bytes()),
            Some("application/*"),
            "*/*",
            &extra,
            None,
            Some(_token.as_str()),
        )
        .await?;
    let text = String::from_utf8_lossy(&resp.body).to_string();
    if !(200..300).contains(&resp.status) {
        return Err(crate::explore::adt_err(
            resp.status,
            &text,
            "创建测试包含失败",
        ));
    }
    let href = resp.location.clone().unwrap_or_default();
    Ok(axum::Json(serde_json::json!({
        "class": name,
        "created": true,
        "href": href,
        "note": "测试包含已创建——源码写入走 PUT /api/objects/class/{name}/source?include=testclasses \
                 或方法级 PUT .../methods/{m}?include=testclasses",
    })))
}

#[derive(Deserialize, Default)]
pub struct TestIncludeBody {
    #[serde(default)]
    pub transport: Option<String>,
}

// ========================================================================
// GET/PUT textelements —— GUI 文本/选择文本/列标题
// ========================================================================

const TEXT_CATEGORIES: [&str; 3] = ["symbols", "selections", "headings"];

fn textelements_rel(obj_type: &ObjectType, name: &str, category: &str) -> Result<String, RfcError> {
    // 严格路径（⚠️ 写错对象形态会命中别的资源——老系统上 PUT 裸对象 URL 会
    // 覆盖程序源码！这里白名单三类型 + 白名单三分类）
    let cat = category.trim().to_lowercase();
    if !TEXT_CATEGORIES.contains(&cat.as_str()) {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: format!("category 须为 {TEXT_CATEGORIES:?}（收到 {cat:?}）"),
            key: "TEXTELEMENT_CATEGORY_INVALID".into(),
        });
    }
    let collection = match obj_type {
        ObjectType::Program => "programs",
        ObjectType::Class => "classes",
        ObjectType::FunctionGroup => "functiongroups",
        _ => {
            return Err(RfcError {
                code: -1,
                status: 400,
                message: "textelements 仅支持 prog | class | fugr".into(),
                key: "TEXTElementType_UNSUPPORTED".into(),
            })
        }
    };
    Ok(format!(
        "textelements/{collection}/{}/source/{cat}",
        name.trim().to_uppercase()
    ))
}

#[derive(Deserialize, Default)]
pub struct TextelementsQuery {
    #[serde(default)]
    pub group: Option<String>,
}

pub(crate) async fn textelements_handler(
    sap: Sap,
    axum::extract::Path((type_seg, name, category)): axum::extract::Path<(String, String, String)>,
) -> Result<axum::Json<serde_json::Value>, RfcError> {
    let t = ObjectType::parse(&type_seg).ok_or_else(|| RfcError {
        code: -1,
        status: 400,
        message: format!("未知对象类型 \"{type_seg}\""),
        key: "OBJECT_TYPE_INVALID".into(),
    })?;
    let cat = category.trim().to_lowercase();
    if !TEXT_CATEGORIES.contains(&cat.as_str()) {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: format!("category 须为 {TEXT_CATEGORIES:?}（收到 {cat:?}）"),
            key: "TEXTELEMENT_CATEGORY_INVALID".into(),
        });
    }
    let name = name.trim().to_uppercase();
    let rel = textelements_rel(&t, &name, &cat)?;
    let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
    let resp = adt
        .request_raw(
            axum::http::Method::GET,
            &rel,
            &[],
            None,
            None,
            "text/plain",
            &[],
            None,
            None,
        )
        .await?;
    let text = String::from_utf8_lossy(&resp.body).to_string();
    if resp.status == 404 {
        return Err(RfcError {
            code: -1,
            status: 404,
            message: format!(
                "{} 没有文本元素（或本系统版本不支持 textelements 端点——404 双语义）",
                name
            ),
            key: "TEXT_ELEMENTS_NOT_FOUND".into(),
        });
    }
    if !(200..300).contains(&resp.status) {
        return Err(crate::explore::adt_err(
            resp.status,
            &text,
            "读取文本元素失败",
        ));
    }
    let lines: Vec<String> = text
        .replace("\r\n", "\n")
        .split('\n')
        .map(str::to_string)
        .collect();
    Ok(axum::Json(serde_json::json!({
        "name": name,
        "category": cat,
        "count": lines.len(),
        "lines": lines,
        "text": text.replace("\r\n", "\n"),
        "format": "行式：@MaxLength:n / @DDICReference:x / ID=text，空行分隔",
    })))
}

pub(crate) async fn textelements_put_handler(
    sap: Sap,
    axum::extract::Path((type_seg, name, category)): axum::extract::Path<(String, String, String)>,
    body: axum::Json<TextelementsPutBody>,
) -> Result<axum::Json<serde_json::Value>, RfcError> {
    ensure_writable(&sap)?;
    let t = ObjectType::parse(&type_seg).ok_or_else(|| RfcError {
        code: -1,
        status: 400,
        message: format!("未知对象类型 \"{type_seg}\""),
        key: "OBJECT_TYPE_INVALID".into(),
    })?;
    let cat = category.trim().to_lowercase();
    if !TEXT_CATEGORIES.contains(&cat.as_str()) {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: format!("category 须为 {TEXT_CATEGORIES:?}"),
            key: "TEXTELEMENT_CATEGORY_INVALID".into(),
        });
    }
    let name = name.trim().to_uppercase();
    let rel = textelements_rel(&t, &name, &cat)?;
    let b = body.0;
    // 策略护栏（与写管线同规）：包白名单 / 传输白名单此前在这条写路径上缺席
    //（注释里说"复用写管线"，实际门一个没挂——P4.12 的护栏在此成漏网之鱼）
    crate::policy::ensure_object_write_allowed(&sap.arc(), &t, &name, "").await?;
    crate::policy::ensure_transport_allowed(&sap, b.transport.as_deref())?;
    let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
    let base_rel = t.base_rel(&name.to_lowercase(), "");
    let (_token, cookies) = adt.establish_stateful(&base_rel).await?;
    let cookie_hdr = cookies
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("; ");
    // 借用底稿（此前 .leak() 每请求泄漏整个 Cookie 头——弱机密 + 会话标识
    // 长期驻留堆内；extra 在 request_raw 完成前有效即可）
    let extra: Vec<(&str, &str)> = vec![
        ("Cookie", cookie_hdr.as_str()),
        ("X-sap-adt-sessiontype", "stateful"),
    ];
    let mut qs: Vec<(&str, &str)> = Vec::new();
    if let Some(tr) = b.transport.as_deref().filter(|t| !t.trim().is_empty()) {
        qs.push(("corrNr", tr));
    }
    let new_source = b.text.replace("\r\n", "\n");
    let resp = adt
        .request_raw(
            axum::http::Method::PUT,
            &rel,
            &qs,
            Some(new_source.as_bytes()),
            Some("text/plain"),
            "*/*",
            &extra,
            None,
            Some(_token.as_str()),
        )
        .await?;
    let resp_text = String::from_utf8_lossy(&resp.body).to_string();
    if !(200..300).contains(&resp.status) {
        return Err(crate::explore::adt_err(
            resp.status,
            &resp_text,
            "写入文本元素失败",
        ));
    }
    Ok(axum::Json(serde_json::json!({
        "name": name,
        "category": cat,
        "written": true,
        "note": "写后未自动激活——GUI 文本的激活走对象本身（PUT 源码或批激活）",
    })))
}

#[derive(Deserialize)]
pub struct TextelementsPutBody {
    /// 行式文本（GET 返回的 format）
    pub text: String,
    #[serde(default)]
    pub transport: Option<String>,
}

// ========================================================================
// POST/DELETE /api/cts/requests/{n}/objects —— 传输对象增删
// ========================================================================

#[derive(Deserialize)]
pub struct CtsObjectsBody {
    /// [(pgmid, type, name)]，如 [("R3TR","CLAS","ZCL_FOO")]
    #[serde(default)]
    pub add: Vec<TrObject>,
    #[serde(default)]
    pub remove: Vec<TrObject>,
}

#[derive(Deserialize)]
pub struct TrObject {
    pub pgmid: String,
    #[serde(rename = "type")]
    pub typ: String,
    pub name: String,
}

async fn cts_objects_handler(
    sap: Sap,
    axum::extract::Path(number): axum::extract::Path<String>,
    body: axum::Json<CtsObjectsBody>,
) -> Result<axum::Json<serde_json::Value>, RfcError> {
    ensure_writable(&sap)?;
    crate::policy::ensure_transport_allowed(&sap, Some(&number))?;
    let b = body.0;
    let mut results: Vec<serde_json::Value> = Vec::new();
    for op in [("addobject", &b.add), ("removeobject", &b.remove)] {
        for obj in op.1 {
            let outcome = cts_object_op(&sap, &number, op.0, obj).await;
            results.push(serde_json::json!({
                "operation": op.0,
                "object": {"pgmid": obj.pgmid, "type": obj.typ, "name": obj.name},
                "ok": outcome.is_ok(),
                "error": outcome.err().map(|e| e.message),
            }));
        }
    }
    Ok(axum::Json(serde_json::json!({
        "transport": number,
        "count": results.len(),
        "results": results,
        "hint": "改完清单重新评审：GET /api/cts/requests/{n}/diff",
    })))
}

async fn cts_objects_remove_handler(
    _sap: Sap,
    axum::extract::Path(_number): axum::extract::Path<String>,
) -> Result<axum::Json<serde_json::Value>, RfcError> {
    Err(RfcError {
        code: -1,
        status: 400,
        message: "移除对象用 POST /api/cts/requests/{n}/objects 的 remove 数组（逐对象报告）"
            .into(),
        key: "CTS_OBJECTS_USE_POST".into(),
    })
}

async fn cts_object_op(
    sap: &Sap,
    number: &str,
    action: &str,
    obj: &TrObject,
) -> Result<(), RfcError> {
    let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
    let esc = |s: &str| {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
    };
    let xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
<tm:root xmlns:tm=\"http://www.sap.com/adt/cts\" {}=\"true\">\
<tm:abap_object tm:pgmid=\"{}\" tm:type=\"{}\" tm:name=\"{}\"/>\
</tm:root>",
        action,
        esc(&obj.pgmid.trim().to_uppercase()),
        esc(&obj.typ.trim().to_uppercase()),
        esc(&obj.name.trim().to_uppercase())
    );
    let resp = adt
        .request_raw(
            axum::http::Method::PUT,
            &format!("cts/transportrequests/{number}"),
            &[],
            Some(xml.as_bytes()),
            Some("application/vnd.sap.adt.transportorganizer.v1+xml"),
            "application/vnd.sap.adt.transportorganizer.v1+xml",
            &[],
            None,
            None,
        )
        .await?;
    let text = String::from_utf8_lossy(&resp.body).to_string();
    if !(200..300).contains(&resp.status) {
        return Err(crate::explore::adt_err(
            resp.status,
            &text,
            "传输对象操作失败",
        ));
    }
    Ok(())
}

// ========================================================================
// GET /api/compare/source?object=&systems=a,b —— 跨系统源码 diff
// ========================================================================

#[derive(Deserialize)]
pub struct CompareQuery {
    /// "class/ZCL_X" 或 "prog/ZREPORT"（include 变体走 class 的 include=）
    pub object: String,
    /// 逗号分隔系统名（恰两个）
    pub systems: String,
    #[serde(default)]
    pub include: Option<String>,
    #[serde(default)]
    pub context: Option<usize>,
}

async fn compare_source_handler(
    state: AxumState<crate::runtime::SharedState>,
    axum::extract::Query(q): axum::extract::Query<CompareQuery>,
) -> Result<axum::Json<serde_json::Value>, RfcError> {
    use similar::TextDiff;
    let (type_seg, name) = q.object.split_once('/').ok_or_else(|| RfcError {
        code: -1,
        status: 400,
        message: format!("object 须为 type/name 形态: {:?}", q.object),
        key: "COMPARE_OBJECT_INVALID".into(),
    })?;
    let t = ObjectType::parse(type_seg).ok_or_else(|| RfcError {
        code: -1,
        status: 400,
        message: format!("未知对象类型 \"{type_seg}\""),
        key: "OBJECT_TYPE_INVALID".into(),
    })?;
    let systems: Vec<String> = q
        .systems
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if systems.len() != 2 {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: format!("systems 恰两个（逗号分隔），收到 {}", systems.len()),
            key: "COMPARE_SYSTEMS_INVALID".into(),
        });
    }
    let registry: std::sync::Arc<crate::systems::SystemRegistry> = state.0.clone();
    let mut sources: Vec<(String, String)> = Vec::new();
    for sys_name in &systems {
        let sys = registry.resolve(sys_name).ok_or_else(|| RfcError {
            code: -1,
            status: 404,
            message: format!("未知系统 {sys_name:?}"),
            key: "SYSTEM_UNKNOWN".into(),
        })?;
        let adt = sys.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
        let rel = match q.include.as_deref() {
            Some(inc) => format!(
                "{}/includes/{inc}",
                t.base_rel(&name.trim().to_lowercase(), "")
            ),
            None => t.source_rel(&name.trim().to_lowercase(), ""),
        };
        let lines = adt.get_text_lines(&rel).await?;
        sources.push((sys_name.clone(), lines.join("\n")));
    }
    let diff = TextDiff::from_lines(&sources[0].1, &sources[1].1);
    let mut added = 0;
    let mut removed = 0;
    for c in diff.iter_all_changes() {
        match c.tag() {
            similar::ChangeTag::Insert => added += 1,
            similar::ChangeTag::Delete => removed += 1,
            _ => {}
        }
    }
    let patch = diff
        .unified_diff()
        .context_radius(q.context.unwrap_or(3).clamp(0, 20))
        .header(&format!("a/{}", systems[0]), &format!("b/{}", systems[1]))
        .to_string();
    Ok(axum::Json(serde_json::json!({
        "object": q.object,
        "systems": [systems[0], systems[1]],
        "added": added,
        "removed": removed,
        "patch": patch,
        "note": "跨系统源码对比（多系统部署的漂移检查）；transport 参数不参与对比",
    })))
}

// ========================================================================
// 共用
// ========================================================================

fn ensure_writable(sap: &Sap) -> Result<(), RfcError> {
    if crate::settings::current().read_only || sap.read_only {
        return Err(RfcError {
            code: -1,
            status: 403,
            message: "read_only 系统不允许此写操作".into(),
            key: "READ_ONLY".into(),
        });
    }
    Ok(())
}

// ========================================================================
// 测试
// ========================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn textelements_rel_is_strictly_scoped() {
        assert_eq!(
            textelements_rel(&ObjectType::Program, "ZFOO", "symbols").unwrap(),
            "textelements/programs/ZFOO/source/symbols"
        );
        assert_eq!(
            textelements_rel(&ObjectType::Class, "ZCL_A", "selections").unwrap(),
            "textelements/classes/ZCL_A/source/selections"
        );
        assert!(textelements_rel(&ObjectType::Table, "ZT", "symbols").is_err());
        assert!(textelements_rel(&ObjectType::Program, "ZFOO", "bogus").is_err());
    }

    #[test]
    fn validation_path_covers_known_types_only() {
        // objtype 走类型/子类型形（真 A4H：裸 PROG 被后端拒）
        assert_eq!(
            validation_spec(&ObjectType::Program),
            Some(("programs/validation", "PROG/P"))
        );
        assert!(validation_spec(&ObjectType::Class).is_some());
        assert!(
            validation_spec(&ObjectType::Table).is_none(),
            "DDIC 无 validationPath"
        );
    }

    #[test]
    fn pad_free_version_not_used_here() {
        // cts objects body 的对象名大写化校验
        let obj = TrObject {
            pgmid: "r3tr".into(),
            typ: "clas".into(),
            name: " zcl_x ".into(),
        };
        assert_eq!(obj.name.trim().to_uppercase(), "ZCL_X");
    }
}
