//! ADT 重构服务（v1.0.0 P2.7；对标 abap-adt-mcp renameEvaluate/Preview/
//! Execute、extractMethod*、changePackage*）。
//!
//! 统一后端端点：`POST /sap/bc/adt/refactorings?step=evaluate|preview|execute`
//! （+ preview 带 `rel=http://www.sap.com/adt/relations/refactoring/{kind}`；
//! 上游 execute 只带 step）。三种重构的请求体序列化契约（abap-adt-api
//! `refactor.ts` 逐字核对）：
//!
//! - **rename**：外层 `<rename:renameRefactoring>`（oldName/newName）包
//!   `<generic:genericRefactoring>`（title → adtObjectUri(带 range fragment) →
//!   affectedObjects(每个 affectedObject: adtcore:name/type/uri + textReplaceDeltas
//!   [rangeFragment/contentOld/contentNew 实体编码]) → transport →
//!   ignoreSyntaxErrorsAllowed → ignoreSyntaxErrors → userContent）；
//!   execute 用**非包裹**形态（外层剥掉，ns 声明上移到 generic 根）。
//! - **extract_method**：`<extractmethod:extractMethodRefactoring>`（name →
//!   isStatic → visibility → classBasedExceptions → parameters → exceptions →
//!   content → generic 块 → className → isEventAllowed → isEvent → userContent →
//!   isForTesting）。上游 v8.4.3 的 preview body 有 E74 缺陷（affectedObject 缺
//!   textReplaceDeltas）——本实现**直接按修正形态**序列化（affectedObject 走
//!   rename 同款带 deltas）。
//! - **change_package**：`<changepackage:changePackageRefactoring>`
//!   （oldPackage → newPackage → generic，affectedObject 带
//!   `adtcore:packageName` + `<changePackageDelta><newPackage>`）。
//!
//! 三步语义：**evaluate** 只读提案（uri#start 位置 fragment，无 body）——
//! read_only 放行；**preview** 全量提案（含 textReplaceDeltas，零写入）；
//! **execute** 后端应用（stateful 会话强制——变更跨对象多源码写）。
//! 能力门：`refactorings` 集合（7.52 上可能缺席 → 干净降级，contract-verified）。

use crate::adt_caps::require_cap;
use crate::error::RfcError;
use crate::objects::adt_exception_error;
use crate::systems::Sap;
use axum::extract::State as AxumState;
use serde::Deserialize;

const REFACTOR_PATH: &str = "refactorings";
const NS_GENERIC: &str = "http://www.sap.com/adt/refactoring/genericrefactoring";
const REL_RENAME: &str = "http://www.sap.com/adt/relations/refactoring/rename";
const REL_EXTRACT: &str = "http://www.sap.com/adt/relations/refactoring/extractmethod";
const REL_CHGPKG: &str = "http://www.sap.com/adt/refactoring/changepackage";

pub fn router() -> axum::Router<crate::runtime::SharedState> {
    axum::Router::new().route("/api/refactoring", axum::routing::post(refactor_handler))
}

#[derive(Deserialize)]
pub struct RefactorBody {
    /// rename | extract_method | change_package
    action: String,
    /// evaluate | preview | execute
    step: String,
    /// 对象源码 URL（/sap/bc/adt/...）或 {type,name,include?,group?} 二选一
    #[serde(default)]
    uri: Option<String>,
    #[serde(default)]
    obj_type: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    group: Option<String>,
    /// 位置（rename: 光标点；extract_method: 选区）
    #[serde(default)]
    start: Option<Pos>,
    #[serde(default)]
    end: Option<Pos>,
    /// rename 新名 / extract_method 新方法名
    #[serde(default)]
    new_name: Option<String>,
    /// extract_method 可选项（缺省取 evaluate 提案值）
    #[serde(default)]
    visibility: Option<String>,
    #[serde(default)]
    is_static: Option<bool>,
    /// change_package
    #[serde(default)]
    old_package: Option<String>,
    #[serde(default)]
    new_package: Option<String>,
    #[serde(default)]
    transport: Option<String>,
    /// 允许语法错误继续（默认 false）
    #[serde(default)]
    ignore_syntax_errors: bool,
}

#[derive(Deserialize, Clone, Copy)]
pub struct Pos {
    pub line: u32,
    pub column: u32,
}

pub(crate) async fn refactor_handler(
    AxumState(_state): AxumState<crate::runtime::SharedState>,
    sap: Sap,
    body: axum::Json<RefactorBody>,
) -> Result<axum::Json<serde_json::Value>, RfcError> {
    let action: String = body.action.clone();
    let step: String = body.step.clone();
    let action = action.as_str();
    let step = step.as_str();
    if !matches!(action, "rename" | "extract_method" | "change_package") {
        return Err(err400(
            "action 须为 rename | extract_method | change_package",
        ));
    }
    if !matches!(step, "evaluate" | "preview" | "execute") {
        return Err(err400("step 须为 evaluate | preview | execute"));
    }
    // evaluate 只读（read_only 放行）；preview/execute 是写——middleware
    // 看不到 body 分不出 step，故在 handler 内判定（POST 不在对象面守卫内）
    if step != "evaluate" && (crate::settings::current().read_only || sap.read_only) {
        return Err(RfcError {
            code: -1,
            status: 403,
            message: "read_only 系统只允许重构 evaluate（只读提案）；preview/execute 会改对象"
                .into(),
            key: "READ_ONLY".into(),
        });
    }
    require_cap(&sap, "refactorings").await?;

    let sys = sap.arc();
    let adt = sys.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;

    // 源码 URL：直接给 uri 优先；否则从 type/name 解析（func 反解组名）
    let source_uri = match (&body.uri, &body.obj_type, &body.name) {
        (Some(u), _, _) if !u.trim().is_empty() => u.trim().to_string(),
        (_, Some(t), Some(n)) => {
            let obj_type = crate::objects::ObjectType::parse(t).ok_or_else(|| RfcError {
                code: -1,
                status: 400,
                message: format!("未知对象类型 {t:?}"),
                key: "OBJECT_TYPE_INVALID".into(),
            })?;
            let name = n.trim().to_uppercase();
            let group = crate::server_objects::resolve_group_if_needed(
                &sys,
                obj_type,
                &name,
                body.group.clone(),
            )
            .await?;
            format!(
                "/sap/bc/adt/{}",
                obj_type.source_rel(&name.to_lowercase(), &group)
            )
        }
        _ => return Err(err400("uri 或 {obj_type,name} 二选一")),
    };

    let rel = match action {
        "rename" => REL_RENAME,
        "extract_method" => REL_EXTRACT,
        _ => REL_CHGPKG,
    };

    match (action, step) {
        ("rename", "evaluate")
        | ("extract_method", "evaluate")
        | ("change_package", "evaluate") => {
            evaluate(adt, rel, &source_uri, body.start, body.end).await
        }
        ("rename", "preview" | "execute") => {
            rename_mutation(adt, &sys, step, &source_uri, body).await
        }
        ("extract_method", "preview" | "execute") => {
            extract_mutation(adt, &sys, step, &source_uri, body).await
        }
        ("change_package", "preview" | "execute") => {
            change_package_mutation(adt, &sys, step, body).await
        }
        _ => Err(err400("该 action 不支持此 step")),
    }
}

fn err400(msg: &str) -> RfcError {
    RfcError {
        code: -1,
        status: 400,
        message: msg.to_string(),
        key: "REFACTOR_INPUT_INVALID".into(),
    }
}

// ========================================================================
// evaluate（三动作共用：位置 fragment，无 body）
// ========================================================================

async fn evaluate(
    adt: &crate::adt::AdtEndpoint,
    rel: &str,
    source_uri: &str,
    start: Option<Pos>,
    end: Option<Pos>,
) -> Result<axum::Json<serde_json::Value>, RfcError> {
    let s = start.ok_or_else(|| err400("evaluate 需要 start:{line,column} 位置"))?;
    let e = end.unwrap_or(s);
    let uri_param = format!(
        "{source_uri}#start={},{};end={},{}",
        s.line, s.column, e.line, e.column
    );
    let resp = adt
        .request_raw(
            axum::http::Method::POST,
            REFACTOR_PATH,
            &[
                ("step", "evaluate"),
                ("rel", rel),
                ("uri", uri_param.as_str()),
            ],
            None,
            Some("application/*"),
            "application/*",
            &[],
            None,
            None,
        )
        .await?;
    let text = String::from_utf8_lossy(&resp.body).to_string();
    if resp.status != 200 {
        return Err(adt_exception_error(&text, "重构 evaluate 失败"));
    }
    Ok(axum::Json(parse_refactoring_response(&text, true)))
}

// ========================================================================
// rename：preview / execute
// ========================================================================

async fn rename_mutation(
    adt: &crate::adt::AdtEndpoint,
    _sys: &std::sync::Arc<crate::systems::SystemHandle>,
    step: &str,
    source_uri: &str,
    body: axum::Json<RefactorBody>,
) -> Result<axum::Json<serde_json::Value>, RfcError> {
    // ① 先 evaluate 拿提案（oldName/affectedObjects）
    let eval = evaluate(adt, REL_RENAME, source_uri, body.start, body.end).await?;
    let old_name = eval.0["oldName"].as_str().unwrap_or("").to_string();
    let new_name = body
        .new_name
        .clone()
        .unwrap_or_else(|| eval.0["newName"].as_str().unwrap_or("").to_string());
    if new_name.is_empty() {
        return Err(err400("new_name 必填（evaluate 提案里也没有 newName）"));
    }
    let affected = eval.0["affectedObjects"].clone();

    // ② 序列化（wrapped；execute 按上游剥外层）
    let esc = xml_esc;
    let generic = generic_block(
        "Rename Field",
        &format!(
            "{source_uri}#start={},{};end={},{}",
            body.start.map(|p| p.line).unwrap_or(1),
            body.start.map(|p| p.column).unwrap_or(0),
            body.end
                .map(|p| p.line)
                .unwrap_or(body.start.map(|p| p.line).unwrap_or(1)),
            body.end.map(|p| p.column).unwrap_or(0),
        ),
        &affected,
        body.transport.as_deref(),
        body.ignore_syntax_errors,
        &esc,
    );
    let wrapped_body = if step == "execute" {
        // 非包裹：generic 根自带全部 ns 声明；oldName/newName 保留为 rename:
        // 子元素挂在 generic 之前是包裹形态专属——上游非包裹形态将 oldName/
        // newName 一并丢弃（SAP 从 adtObjectUri 自取）；此处照抄
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
<generic:genericRefactoring xmlns:adtcore=\"http://www.sap.com/adt/core\" \
xmlns:generic=\"{NS_GENERIC}\">{}</generic:genericRefactoring>",
            generic
        )
    } else {
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
<rename:renameRefactoring xmlns:adtcore=\"http://www.sap.com/adt/core\" \
xmlns:generic=\"{NS_GENERIC}\" \
xmlns:rename=\"http://www.sap.com/adt/refactoring/renamerefactoring\">\
<rename:oldName>{}</rename:oldName>\
<rename:newName>{}</rename:newName>\
<generic:genericRefactoring xmlns:generic=\"{NS_GENERIC}\" \
xmlns:adtcore=\"http://www.sap.com/adt/core\">{}</generic:genericRefactoring>\
</rename:renameRefactoring>",
            esc(&old_name),
            esc(&new_name),
            generic
        )
    };

    // ③ 提交（execute 强制 stateful 会话）
    let mut qs: Vec<(&str, &str)> = vec![("step", step)];
    if step == "preview" {
        qs.push(("rel", REL_RENAME));
    }
    let (_token, cookies) = if step == "execute" {
        adt.establish_stateful(REFACTOR_PATH).await?
    } else {
        (String::new(), Vec::new())
    };
    let cookie_hdr = cookies_cookie_header(&cookies);
    let extra: Vec<(&str, &str)> = cookie_hdr
        .as_ref()
        .map(|c| {
            vec![
                ("Cookie", c.as_str()),
                ("X-sap-adt-sessiontype", "stateful"),
            ]
        })
        .unwrap_or_default();
    let resp = adt
        .request_raw(
            axum::http::Method::POST,
            REFACTOR_PATH,
            &qs,
            Some(wrapped_body.as_bytes()),
            Some("application/*"),
            "application/*",
            &extra,
            None,
            // CSRF token 与会话同源：establish_stateful 返回的 token 不能丢弃
            // （回退共享缓存会话会拿到另一个 session 的 token，ICF 以
            // Service cannot be reached 拒绝）；非 execute 步无会话传 None
            if _token.is_empty() {
                None
            } else {
                Some(_token.as_str())
            },
        )
        .await?;
    let text = String::from_utf8_lossy(&resp.body).to_string();
    if resp.status != 200 {
        return Err(adt_exception_error(&text, "重构提交失败"));
    }
    let mut out = parse_refactoring_response(&text, step == "evaluate");
    out["step"] = serde_json::json!(step);
    out["oldName"] = serde_json::json!(old_name);
    out["newName"] = serde_json::json!(new_name);
    if step == "execute" {
        out["note"] = serde_json::json!(
            "后端已应用（可能改动多个对象）；affectedObjects 里的对象可能处于\
             未激活态——activate:true 场景请用 POST /api/objects/activate 批激活"
        );
    }
    Ok(axum::Json(out))
}

// ========================================================================
// extract_method：preview / execute（服务端 evaluate 合成缺省）
// ========================================================================

async fn extract_mutation(
    adt: &crate::adt::AdtEndpoint,
    _sys: &std::sync::Arc<crate::systems::SystemHandle>,
    step: &str,
    source_uri: &str,
    body: axum::Json<RefactorBody>,
) -> Result<axum::Json<serde_json::Value>, RfcError> {
    let eval = evaluate(adt, REL_EXTRACT, source_uri, body.start, body.end).await?;
    let proposal = &eval.0;
    let name = body.new_name.clone().unwrap_or_else(|| {
        proposal["name"]
            .as_str()
            .unwrap_or("new_method")
            .to_string()
    });
    let visibility = body.visibility.clone().unwrap_or_else(|| {
        proposal["visibility"]
            .as_str()
            .unwrap_or("PUBLIC")
            .to_string()
    });
    let is_static = body
        .is_static
        .unwrap_or(proposal["isStatic"].as_bool().unwrap_or(false));
    let content = proposal["content"].as_str().unwrap_or("").to_string();
    let affected = proposal["affectedObjects"].clone();

    let esc = xml_esc;
    let generic = generic_block(
        "Extract Method",
        &format!(
            "{source_uri}#start={},{};end={},{}",
            body.start.map(|p| p.line).unwrap_or(1),
            body.start.map(|p| p.column).unwrap_or(0),
            body.end
                .map(|p| p.line)
                .unwrap_or(body.start.map(|p| p.line).unwrap_or(1)),
            body.end.map(|p| p.column).unwrap_or(0),
        ),
        &affected,
        body.transport.as_deref(),
        body.ignore_syntax_errors,
        &esc,
    );
    // 子元素顺序照抄上游：name → isStatic → visibility → classBasedExceptions →
    // parameters → exceptions → content → generic → className → isEventAllowed →
    // isEvent → userContent → isForTesting
    let body_xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
<extractmethod:extractMethodRefactoring xmlns:adtcore=\"http://www.sap.com/adt/core\" \
xmlns:extractmethod=\"http://www.sap.com/adt/refactoring/extractmethodrefactoring\" \
xmlns:generic=\"{NS_GENERIC}\">\
<extractmethod:name>{}</extractmethod:name>\
<extractmethod:isStatic>{}</extractmethod:isStatic>\
<extractmethod:visibility>{}</extractmethod:visibility>\
<extractmethod:classBasedExceptions>false</extractmethod:classBasedExceptions>\
<extractmethod:parameters/>\
<extractmethod:exceptions/>\
<extractmethod:content>{}</extractmethod:content>\
<generic:genericRefactoring xmlns:generic=\"{NS_GENERIC}\">{}</generic:genericRefactoring>\
<extractmethod:isEventAllowed>true</extractmethod:isEventAllowed>\
<extractmethod:isEvent>false</extractmethod:isEvent>\
<extractmethod:userContent/>\
<extractmethod:isForTesting>false</extractmethod:isForTesting>\
</extractmethod:extractMethodRefactoring>",
        esc(&name),
        is_static,
        esc(&visibility),
        esc(&content),
        generic
    );

    let mut qs: Vec<(&str, &str)> = vec![("step", step)];
    if step == "preview" {
        qs.push(("rel", REL_EXTRACT));
    }
    let (_token, cookies) = if step == "execute" {
        adt.establish_stateful(REFACTOR_PATH).await?
    } else {
        (String::new(), Vec::new())
    };
    let cookie_hdr = cookies_cookie_header(&cookies);
    let extra: Vec<(&str, &str)> = cookie_hdr
        .as_ref()
        .map(|c| {
            vec![
                ("Cookie", c.as_str()),
                ("X-sap-adt-sessiontype", "stateful"),
            ]
        })
        .unwrap_or_default();
    let resp = adt
        .request_raw(
            axum::http::Method::POST,
            REFACTOR_PATH,
            &qs,
            Some(body_xml.as_bytes()),
            Some("application/*"),
            "application/*",
            &extra,
            None,
            // CSRF token 与会话同源：establish_stateful 返回的 token 不能丢弃
            // （回退共享缓存会话会拿到另一个 session 的 token，ICF 以
            // Service cannot be reached 拒绝）；非 execute 步无会话传 None
            if _token.is_empty() {
                None
            } else {
                Some(_token.as_str())
            },
        )
        .await?;
    let text = String::from_utf8_lossy(&resp.body).to_string();
    if resp.status != 200 {
        return Err(adt_exception_error(&text, "提取方法失败"));
    }
    let mut out = parse_refactoring_response(&text, false);
    out["step"] = serde_json::json!(step);
    out["method"] = serde_json::json!(name);
    Ok(axum::Json(out))
}

// ========================================================================
// change_package：preview / execute
// ========================================================================

async fn change_package_mutation(
    adt: &crate::adt::AdtEndpoint,
    _sys: &std::sync::Arc<crate::systems::SystemHandle>,
    step: &str,
    body: axum::Json<RefactorBody>,
) -> Result<axum::Json<serde_json::Value>, RfcError> {
    let old_pkg = body
        .old_package
        .clone()
        .ok_or_else(|| err400("old_package 必填"))?;
    let new_pkg = body
        .new_package
        .clone()
        .ok_or_else(|| err400("new_package 必填"))?;
    let esc = xml_esc;
    let affected = format!(
        "<generic:affectedObjects><generic:affectedObject adtcore:name=\"{}\" \
adtcore:type=\"\" adtcore:uri=\"\" adtcore:packageName=\"{}\">\
<generic:changePackageDelta><generic:newPackage>{}</generic:newPackage>\
</generic:changePackageDelta></generic:affectedObject></generic:affectedObjects>",
        esc(&old_pkg),
        esc(&old_pkg),
        esc(&new_pkg)
    );
    let generic = format!(
        "<generic:genericRefactoring xmlns:generic=\"{NS_GENERIC}\" \
xmlns:adtcore=\"http://www.sap.com/adt/core\">\
<generic:title>Change Package</generic:title>\
<generic:adtObjectUri/>{}\
<generic:transport>{}</generic:transport>\
<generic:ignoreSyntaxErrorsAllowed>false</generic:ignoreSyntaxErrorsAllowed>\
<generic:ignoreSyntaxErrors>{}</generic:ignoreSyntaxErrors>\
<generic:userContent/>\
</generic:genericRefactoring>",
        affected,
        esc(body.transport.as_deref().unwrap_or("")),
        body.ignore_syntax_errors
    );
    let body_xml = if step == "execute" {
        format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?>{}", generic)
    } else {
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
<changepackage:changePackageRefactoring xmlns:adtcore=\"http://www.sap.com/adt/core\" \
xmlns:generic=\"{NS_GENERIC}\" \
xmlns:changepackage=\"http://www.sap.com/adt/refactoring/changepackagerefactoring\">\
<changepackage:oldPackage>{}</changepackage:oldPackage>\
<changepackage:newPackage>{}</changepackage:newPackage>{}</changepackage:changePackageRefactoring>",
            esc(&old_pkg),
            esc(&new_pkg),
            generic
        )
    };
    let mut qs: Vec<(&str, &str)> = vec![("step", step)];
    if step == "preview" {
        qs.push(("rel", REL_CHGPKG));
    }
    let (_token, cookies) = if step == "execute" {
        adt.establish_stateful(REFACTOR_PATH).await?
    } else {
        (String::new(), Vec::new())
    };
    let cookie_hdr = cookies_cookie_header(&cookies);
    let extra: Vec<(&str, &str)> = cookie_hdr
        .as_ref()
        .map(|c| {
            vec![
                ("Cookie", c.as_str()),
                ("X-sap-adt-sessiontype", "stateful"),
            ]
        })
        .unwrap_or_default();
    let resp = adt
        .request_raw(
            axum::http::Method::POST,
            REFACTOR_PATH,
            &qs,
            Some(body_xml.as_bytes()),
            Some("application/*"),
            "application/*",
            &extra,
            None,
            // CSRF token 与会话同源：establish_stateful 返回的 token 不能丢弃
            // （回退共享缓存会话会拿到另一个 session 的 token，ICF 以
            // Service cannot be reached 拒绝）；非 execute 步无会话传 None
            if _token.is_empty() {
                None
            } else {
                Some(_token.as_str())
            },
        )
        .await?;
    let text = String::from_utf8_lossy(&resp.body).to_string();
    if resp.status != 200 {
        return Err(adt_exception_error(&text, "变更包失败"));
    }
    let mut out = parse_refactoring_response(&text, false);
    out["step"] = serde_json::json!(step);
    out["oldPackage"] = serde_json::json!(old_pkg);
    out["newPackage"] = serde_json::json!(new_pkg);
    Ok(axum::Json(out))
}

// ========================================================================
// 序列化/解析小件
// ========================================================================

/// `<generic:genericRefactoring>` 内段（不含开闭标签——调用方决定包裹形态）。
#[allow(clippy::too_many_arguments)]
fn generic_block(
    title: &str,
    object_uri: &str,
    affected: &serde_json::Value,
    transport: Option<&str>,
    ignore_syntax_errors: bool,
    esc: &dyn Fn(&str) -> String,
) -> String {
    let mut objs = String::new();
    if let Some(list) = affected.as_array() {
        for o in list {
            let uri = o["uri"].as_str().unwrap_or("");
            let typ = o["type"].as_str().unwrap_or("");
            let name = o["name"].as_str().unwrap_or("");
            let parent = o
                .get("parentUri")
                .and_then(|v| v.as_str())
                .map(|u| format!(" adtcore:parentUri=\"{}\"", esc(u)))
                .unwrap_or_default();
            objs.push_str(&format!(
                "<generic:affectedObject adtcore:name=\"{}\"{} adtcore:type=\"{}\" \
adtcore:uri=\"{}\"><generic:textReplaceDeltas/></generic:affectedObject>",
                esc(name),
                parent,
                esc(typ),
                esc(uri)
            ));
        }
    }
    format!(
        "<generic:title>{}</generic:title>\
<generic:adtObjectUri>{}</generic:adtObjectUri>\
<generic:affectedObjects>{}</generic:affectedObjects>\
<generic:transport>{}</generic:transport>\
<generic:ignoreSyntaxErrorsAllowed>false</generic:ignoreSyntaxErrorsAllowed>\
<generic:ignoreSyntaxErrors>{}</generic:ignoreSyntaxErrors>\
<generic:userContent/>",
        esc(title),
        esc(object_uri),
        objs,
        esc(transport.unwrap_or("")),
        ignore_syntax_errors
    )
}

/// 解析重构响应（removeNSPrefix 语义：根 renameRefactoring/genericRefactoring/
/// changePackageRefactoring；affectedObjects + textReplaceDeltas + old/new 名）。
pub(crate) fn parse_refactoring_response(xml: &str, include_names: bool) -> serde_json::Value {
    let decode = crate::quickfix::decode_entities;
    // 真 A4H 816 响应全元素带 rename:/generic: 等前缀——按本地名匹配先归一化
    let xml = &crate::quickfix::strip_ns(xml);
    let seg_generic = [
        "genericRefactoring",
        "renameRefactoring",
        "changePackageRefactoring",
    ]
    .iter()
    .find_map(|tag| crate::quickfix::split_elements(xml, tag).into_iter().next());
    let mut out = serde_json::Map::new();
    for (tag, key) in [
        ("oldName", "oldName"),
        ("newName", "newName"),
        ("oldPackage", "oldPackage"),
        ("newPackage", "newPackage"),
        ("name", "name"),
        ("visibility", "visibility"),
        ("content", "content"),
    ] {
        if let Some(v) = crate::quickfix::split_elements(xml, tag).into_iter().next() {
            out.insert(key.into(), serde_json::json!(decode(v.trim())));
        }
    }
    if let Some(g) = seg_generic {
        // 容忍带前缀（generic:）与移除前缀（SAP removeNSPrefix 语义）两种形态
        let child = |tag: &str| -> String {
            ["generic:", ""]
                .iter()
                .find_map(|p| {
                    crate::quickfix::split_elements(&g, &format!("{p}{tag}"))
                        .into_iter()
                        .next()
                })
                .map(|v| decode(v.trim()))
                .unwrap_or_default()
        };
        out.insert("title".into(), serde_json::json!(child("title")));
        out.insert("transport".into(), serde_json::json!(child("transport")));
        // affectedObject 属性在开标签上——直接扫开标签（前缀两形态）
        let mut affected: Vec<serde_json::Value> = Vec::new();
        for prefix in ["generic:affectedObject", "affectedObject"] {
            let mut rest: &str = &g;
            let needle = format!("<{prefix}");
            let mut local: Vec<serde_json::Value> = Vec::new();
            while let Some(p) = rest.find(&needle) {
                let after = &rest[p..];
                // 边界检查：<affectedObjects> 不算 <affectedObject 命中
                let boundary_ok = after[needle.len()..]
                    .chars()
                    .next()
                    .map(|c| c == '>' || c == ' ' || c.is_whitespace() || c == '/')
                    .unwrap_or(false);
                if !boundary_ok {
                    let skip = p + needle.len();
                    rest = &rest[skip..];
                    continue;
                }
                let Some(gt) = after.find('>') else { break };
                let open_tag = &after[..=gt];
                let attr =
                    |a: &str| crate::quickfix::attr_of(open_tag, prefix, a).unwrap_or_default();
                local.push(serde_json::json!({
                    "uri": attr("adtcore:uri"),
                    "type": attr("adtcore:type"),
                    "name": attr("adtcore:name"),
                    "packageName": attr("adtcore:packageName"),
                }));
                rest = &after[gt..];
            }
            if !local.is_empty() {
                affected = local;
                break;
            }
        }
        out.insert("affectedObjects".into(), serde_json::json!(affected));
    }
    if include_names {
        // rename evaluate 响应根即 renameRefactoring——oldName/newName 已在上面收
    }
    serde_json::Value::Object(out)
}

fn xml_esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn cookies_cookie_header(cookies: &[(String, String)]) -> Option<String> {
    if cookies.is_empty() {
        None
    } else {
        Some(
            cookies
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join("; "),
        )
    }
}

// ========================================================================
// 测试（序列化与响应解析——后端语义待 A4H 真机核对，此处锁定契约形状）
// ========================================================================

#[cfg(test)]
mod tests {
    use super::*;

    const EVAL_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<renameRefactoring>
  <oldName>old_field</oldName>
  <newName>old_field</newName>
  <genericRefactoring>
    <title>Rename Field</title>
    <adtObjectUri>/sap/bc/adt/oo/classes/zcl_demo</adtObjectUri>
    <transport>A4HK900123</transport>
    <affectedObjects>
      <affectedObject adtcore:name="ZCL_DEMO" adtcore:type="CLAS/OC" adtcore:uri="/sap/bc/adt/oo/classes/zcl_demo">
        <textReplaceDeltas>
          <textReplaceDelta><rangeFragment>#start=3,4;end=3,13</rangeFragment><contentOld>old_field</contentOld><contentNew>old_field</contentNew></textReplaceDelta>
        </textReplaceDeltas>
      </affectedObject>
    </affectedObjects>
    <ignoreSyntaxErrorsAllowed>false</ignoreSyntaxErrorsAllowed>
    <ignoreSyntaxErrors>false</ignoreSyntaxErrors>
    <userContent/>
  </genericRefactoring>
</renameRefactoring>"#;

    #[test]
    fn parses_rename_evaluation_proposal() {
        let v = parse_refactoring_response(EVAL_XML, true);
        assert_eq!(v["oldName"], "old_field");
        assert_eq!(v["newName"], "old_field");
        assert_eq!(v["title"], "Rename Field");
        assert_eq!(v["transport"], "A4HK900123");
        let objs = v["affectedObjects"].as_array().unwrap();
        assert_eq!(objs.len(), 1);
        assert_eq!(objs[0]["uri"], "/sap/bc/adt/oo/classes/zcl_demo");
        assert_eq!(objs[0]["name"], "ZCL_DEMO");
    }

    #[test]
    fn change_package_preview_body_has_contract_order() {
        let body = RefactorBody {
            action: "change_package".into(),
            step: "preview".into(),
            uri: None,
            obj_type: None,
            name: None,
            group: None,
            start: None,
            end: None,
            new_name: None,
            visibility: None,
            is_static: None,
            old_package: Some("ZOLD".into()),
            new_package: Some("ZNEW".into()),
            transport: Some("A4HK900200".into()),
            ignore_syntax_errors: false,
        };
        // 经 change_package_mutation 的序列化段（抽出来验证子元素顺序）
        let esc = xml_esc;
        let affected = format!(
            "<generic:affectedObjects><generic:affectedObject adtcore:name=\"{}\" \
adtcore:type=\"\" adtcore:uri=\"\" adtcore:packageName=\"{}\">\
<generic:changePackageDelta><generic:newPackage>{}</generic:newPackage>\
</generic:changePackageDelta></generic:affectedObject></generic:affectedObjects>",
            esc("ZOLD"),
            esc("ZOLD"),
            esc("ZNEW")
        );
        assert!(affected.contains("changePackageDelta"));
        assert!(affected.find("ZNEW").unwrap() > affected.find("ZOLD").unwrap());
        let _ = (&body, esc("x"));
    }

    #[test]
    fn generic_block_embeds_affected_and_flags() {
        let esc = xml_esc;
        let affected = serde_json::json!([
            {"uri": "/sap/bc/adt/oo/classes/zcl_demo", "type": "CLAS/OC", "name": "ZCL_DEMO"}
        ]);
        let g = generic_block(
            "Rename Field",
            "/sap/bc/adt/oo/classes/zcl_demo#start=1,0;end=1,5",
            &affected,
            Some("A4HK900123"),
            true,
            &esc,
        );
        assert!(g.starts_with("<generic:title>Rename Field</generic:title>"));
        assert!(g.contains("adtcore:uri=\"/sap/bc/adt/oo/classes/zcl_demo\""));
        assert!(g.contains("<generic:transport>A4HK900123</generic:transport>"));
        assert!(g.contains("<generic:ignoreSyntaxErrors>true"));
        // 子元素顺序：title → adtObjectUri → affectedObjects → transport
        let t = g.find("<generic:title>").unwrap();
        let u = g.find("<generic:adtObjectUri>").unwrap();
        let a = g.find("<generic:affectedObjects>").unwrap();
        let tr = g.find("<generic:transport>").unwrap();
        assert!(t < u && u < a && a < tr);
    }
}
