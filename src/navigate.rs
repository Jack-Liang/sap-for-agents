//! ABAP 代码导航、版本历史与格式化（adt-cli 借鉴批次 Phase 1）。
//!
//! 五个面向 Agent 的只读/无副作用 ADT 能力（全部在 A4H 816 真机实测验证）：
//! - `GET  /api/objects/{type}/{name}/where-used`      —— 全对象 Where-Used（两步 POST usageReferences）
//! - `GET  /api/objects/{type}/{name}/outline`         —— 对象结构大纲（`objectstructure` 嵌套树 + 行号范围）
//! - `GET  /api/objects/{type}/{name}/hierarchy`       —— 类/接口继承树（`abapsource/typehierarchy` superTypes/subTypes）
//! - `GET  /api/objects/{type}/{name}/versions[/{id}]` —— 源码历史版本列表与按版本号读源（跟随元数据 `relations/versions` link）
//! - `POST /api/abap/format`                           —— SAP Pretty-Printer（`abapsource/prettyprinter`）
//!
//! 设计纪律：
//! - 所有接口无写副作用，`read_only` 模式下全部放行；
//! - 由 SAP 元数据/Atom feed 返回的动态 URI 一律经 [`adt_rel_from_uri`] 严格校验
//!   必须位于 `/sap/bc/adt/` 之下且无 `..`，防止路径穿越或 SSRF。

use crate::adt::AdtEndpoint;
use crate::error::RfcError;
use crate::explore::{adt_err, first_line};
use crate::objects::{read_current_source, walk_xml, ObjectType};
use crate::systems::Sap;
use axum::response::IntoResponse;
use serde::Serialize;

// ========================================================================
// 独立路由（POST /api/abap/format）；其余 /api/objects/** 挂在 server.rs 分发器
// ========================================================================

pub fn router() -> axum::Router<crate::runtime::SharedState> {
    axum::Router::new()
        .route("/api/abap/format", axum::routing::post(abap_format_handler))
        .route(
            "/api/objects/activate",
            axum::routing::post(objects_activate_batch_handler),
        )
        .route(
            "/api/objects/activate/sweep",
            axum::routing::post(objects_activate_sweep_handler),
        )
        .route(
            "/api/objects/grep",
            axum::routing::post(objects_grep_handler),
        )
}

// ========================================================================
// 共用：ADT URI 边界校验与源码坐标解析
// ========================================================================

const ADT_PREFIX: &str = "/sap/bc/adt/";

/// 将 SAP 返回的 ADT URI（如 `/sap/bc/adt/oo/classes/...`）转为 `AdtClient::request_raw`
/// 所需的相对路径（剥离 `/sap/bc/adt/`）。拒绝非 ADT 路径、协议相对 URL、含 `..` 或控制字符的输入。
pub(crate) fn adt_rel_from_uri(uri: &str) -> Result<String, RfcError> {
    let trimmed = uri.trim();
    if trimmed != uri
        || trimmed.is_empty()
        || !trimmed.starts_with(ADT_PREFIX)
        || trimmed.starts_with("//")
        || trimmed.contains("..")
        || trimmed.contains('#')
        || trimmed.chars().any(|c| c.is_control())
    {
        return Err(RfcError {
            code: -1,
            status: 502,
            message: format!("SAP 返回的 ADT URI 超出安全边界: {uri:?}"),
            key: "ADT_URI_UNSAFE".into(),
        });
    }
    Ok(trimmed[ADT_PREFIX.len()..].to_string())
}

/// 将对象元数据里的相对/绝对 `atom:link/@href` 归一化为 `/sap/bc/adt/...` 全路径并校验。
pub(crate) fn resolve_adt_href(base_rel: &str, href: &str) -> Result<String, RfcError> {
    let h = href.trim();
    let full = if h.starts_with('/') {
        h.to_string()
    } else {
        let b = base_rel.trim_matches('/');
        let rel = h.trim_start_matches("./");
        format!("{ADT_PREFIX}{b}/{rel}")
    };
    // 复用边界校验
    let _ = adt_rel_from_uri(&full)?;
    Ok(full)
}

/// 解析 ADT 源码锚点 `#start=L1,C1;end=L2,C2` 或 `#start=L1,C1` → `(start_line, start_col, end_line)`。
fn parse_source_fragment(href: &str) -> Option<(u32, u32, Option<u32>)> {
    let (_, frag) = href.split_once('#')?;
    let mut start: Option<(u32, u32)> = None;
    let mut end_line: Option<u32> = None;
    for part in frag.split(';') {
        if let Some(val) = part.strip_prefix("start=") {
            let (l, c) = val.split_once(',')?;
            start = Some((l.parse().ok()?, c.parse().ok()?));
        } else if let Some(val) = part.strip_prefix("end=") {
            let (l, _) = val.split_once(',')?;
            end_line = l.parse().ok();
        }
    }
    let (sl, sc) = start?;
    Some((sl, sc, end_line))
}

/// 分离带 query 的相对 ADT 路径（如 `foo/bar?a=1&b=2` → `("foo/bar", vec![("a","1"),("b","2")])`）。
fn split_rel_query(rel: &str) -> (&str, Vec<(String, String)>) {
    let Some((path, qs)) = rel.split_once('?') else {
        return (rel, Vec::new());
    };
    let pairs = qs
        .split('&')
        .filter(|s| !s.is_empty())
        .map(|kv| match kv.split_once('=') {
            Some((k, v)) => (k.to_string(), v.to_string()),
            None => (kv.to_string(), String::new()),
        })
        .collect();
    (path, pairs)
}

// ========================================================================
// 1. 全对象 Where-Used：GET /api/objects/{type}/{name}/where-used
// ========================================================================

const USAGE_SCOPE_REQ_CT: &str =
    "application/vnd.sap.adt.repository.usagereferences.scope.request.v1+xml";
const USAGE_SCOPE_RES_ACCEPT: &str =
    "application/vnd.sap.adt.repository.usagereferences.scope.response.v1+xml";
const USAGE_SEARCH_REQ_CT: &str =
    "application/vnd.sap.adt.repository.usagereferences.request.v1+xml";
const USAGE_SEARCH_RES_ACCEPT: &str =
    "application/vnd.sap.adt.repository.usagereferences.result.v1+xml";
const USAGE_NS: &str = "http://www.sap.com/adt/ris/usageReferences";

const WHERE_USED_DEFAULT_MAX: usize = 200;
const WHERE_USED_MAX_CAP: usize = 2000;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ObjectUsageRef {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub typ: Option<String>,
    pub uri: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_uri: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub package: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub responsible: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub identifier: Option<String>,
}

/// 将 Step 1 返回的 `<usagereferences:usageScopeResult>` 原样重包装为 Step 2 请求体。
/// 刻意使用字符串替换而非 DOM 重建：`<usagereferences:payload>` 含不透明 base64-gzip
/// 载荷，不能被 XML 重新格式化破坏。
fn build_usage_search_xml(scope_result_xml: &str) -> String {
    let body = if let Some(after) = scope_result_xml.strip_prefix("<?xml") {
        match after.find("?>") {
            Some(pos) => after[pos + 2..].trim_start(),
            None => scope_result_xml,
        }
    } else {
        scope_result_xml
    };
    let scope_elem = body.replace("usagereferences:usageScopeResult", "usagereferences:scope");
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <usagereferences:usageReferenceRequest xmlns:usagereferences=\"{USAGE_NS}\">\n\
           <usagereferences:affectedObjects/>\n\
           {scope_elem}\n\
         </usagereferences:usageReferenceRequest>"
    )
}

fn parse_usage_references_xml(xml: &str) -> (usize, Option<String>, Vec<ObjectUsageRef>) {
    let mut total: Option<usize> = None;
    let mut description: Option<String> = None;
    let mut refs: Vec<ObjectUsageRef> = Vec::new();
    let mut current: Option<ObjectUsageRef> = None;

    for e in walk_xml(xml) {
        match e.name.as_str() {
            "usageReferenceResult" => {
                total = e.attr("numberOfResults").and_then(|v| v.parse().ok());
                description = e
                    .attr("resultDescription")
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
            }
            "referencedObject" => {
                if let Some(prev) = current.take() {
                    if !prev.name.is_empty() || !prev.uri.is_empty() {
                        refs.push(prev);
                    }
                }
                current = Some(ObjectUsageRef {
                    name: String::new(),
                    typ: None,
                    uri: e.attr("uri").unwrap_or("").to_string(),
                    parent_uri: e
                        .attr("parentUri")
                        .filter(|s| !s.is_empty())
                        .map(str::to_string),
                    package: None,
                    responsible: None,
                    usage: e
                        .attr("usageInformation")
                        .filter(|s| !s.is_empty())
                        .map(str::to_string),
                    identifier: None,
                });
            }
            "adtObject" if current.is_some() => {
                if let Some(cur) = current.as_mut() {
                    if let Some(n) = e.attr("name").filter(|s| !s.is_empty()) {
                        cur.name = n.to_string();
                    }
                    if let Some(t) = e.attr("type").filter(|s| !s.is_empty()) {
                        cur.typ = Some(t.to_string());
                    }
                    if let Some(r) = e.attr("responsible").filter(|s| !s.is_empty()) {
                        cur.responsible = Some(r.to_string());
                    }
                }
            }
            "packageRef" if current.is_some() => {
                if let Some(cur) = current.as_mut() {
                    if let Some(p) = e.attr("name").filter(|s| !s.is_empty()) {
                        cur.package = Some(p.to_string());
                    }
                }
            }
            "objectIdentifier" if current.is_some() && e.parent_is("referencedObject") => {
                if let Some(cur) = current.as_mut() {
                    if !e.text.is_empty() {
                        cur.identifier = Some(e.text);
                    }
                }
            }
            _ => {}
        }
    }
    if let Some(prev) = current.take() {
        if !prev.name.is_empty() || !prev.uri.is_empty() {
            refs.push(prev);
        }
    }
    let reported_total = total.unwrap_or(refs.len());
    (reported_total, description, refs)
}

/// `GET /api/objects/{type}/{name}/where-used[?group=&max=200]`
pub async fn object_where_used(
    adt: &AdtEndpoint,
    obj_type: ObjectType,
    name: &str,
    group: &str,
    max: Option<usize>,
) -> Result<serde_json::Value, RfcError> {
    let cap = max
        .unwrap_or(WHERE_USED_DEFAULT_MAX)
        .clamp(1, WHERE_USED_MAX_CAP);
    let object_uri = format!("{ADT_PREFIX}{}", obj_type.base_rel(name, group));

    // Step 1: 取默认检索范围与不透明 payload
    let scope_req = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <usagereferences:usageScopeRequest xmlns:usagereferences=\"{USAGE_NS}\">\n\
           <usagereferences:affectedObjects/>\n\
         </usagereferences:usageScopeRequest>"
    );
    let scope_resp = adt
        .request_raw(
            axum::http::Method::POST,
            "repository/informationsystem/usageReferences/scope",
            &[("uri", object_uri.as_str()), ("version", "active")],
            Some(scope_req.as_bytes()),
            Some(USAGE_SCOPE_REQ_CT),
            USAGE_SCOPE_RES_ACCEPT,
            &[],
            None,
            None,
        )
        .await?;
    let scope_xml = String::from_utf8_lossy(&scope_resp.body).to_string();
    if !(200..300).contains(&scope_resp.status) {
        return Err(adt_err(
            scope_resp.status,
            &scope_xml,
            "获取 Where-Used 范围失败",
        ));
    }

    // Step 2: 携带 scope + payload 执行引用查询
    let search_req = build_usage_search_xml(&scope_xml);
    let search_resp = adt
        .request_raw(
            axum::http::Method::POST,
            "repository/informationsystem/usageReferences",
            &[("uri", object_uri.as_str()), ("version", "active")],
            Some(search_req.as_bytes()),
            Some(USAGE_SEARCH_REQ_CT),
            USAGE_SEARCH_RES_ACCEPT,
            &[],
            None,
            None,
        )
        .await?;
    let search_xml = String::from_utf8_lossy(&search_resp.body).to_string();
    if !(200..300).contains(&search_resp.status) {
        return Err(adt_err(
            search_resp.status,
            &search_xml,
            "执行 Where-Used 查询失败",
        ));
    }

    let (reported_total, description, all_refs) = parse_usage_references_xml(&search_xml);
    let truncated = all_refs.len() > cap || reported_total > cap;
    let refs: Vec<ObjectUsageRef> = all_refs.into_iter().take(cap).collect();

    Ok(serde_json::json!({
        "type": obj_type.api_name(),
        "name": name.trim().to_uppercase(),
        "uri": object_uri,
        "description": description,
        "total": reported_total,
        "count": refs.len(),
        "truncated": truncated,
        "references": refs,
    }))
}

// ========================================================================
// 2. 对象大纲：GET /api/objects/{type}/{name}/outline
// ========================================================================

#[derive(Debug, Clone, Serialize, Default, PartialEq, Eq)]
pub struct OutlineNode {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub typ: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub visibility: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub level: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_final: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_abstract: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_only: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub def_line: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub def_col: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub def_end_line: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub impl_line: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub impl_end_line: Option<u32>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<OutlineNode>,
}

fn parse_bool_attr(v: &str) -> Option<bool> {
    match v {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

/// 栈式解析 `<abapsource:objectStructureElement>` 嵌套树，保留父子结构与源码行号范围。
fn parse_outline_xml(xml: &str) -> Option<OutlineNode> {
    use quick_xml::events::Event;
    use quick_xml::Reader;

    let mut reader = Reader::from_str(xml);
    let mut stack: Vec<OutlineNode> = Vec::new();
    let mut root: Option<OutlineNode> = None;

    fn build_node(e: &quick_xml::events::BytesStart<'_>) -> OutlineNode {
        let mut node = OutlineNode::default();
        for a in e.attributes().flatten() {
            if a.key.as_ref().starts_with("xmlns") {
                continue;
            }
            let k = crate::dumps::xml_local_name_of(a.key.as_ref());
            let v = crate::dumps::xml_decode_of(a.value.as_ref());
            if v.is_empty() {
                continue;
            }
            match k {
                "name" => node.name = v,
                "type" => node.typ = Some(v),
                "visibility" => node.visibility = Some(v),
                "level" => node.level = Some(v),
                "final" => node.is_final = parse_bool_attr(&v),
                "abstract" => node.is_abstract = parse_bool_attr(&v),
                "readOnly" => node.read_only = parse_bool_attr(&v),
                _ => {}
            }
        }
        node
    }

    fn apply_link(node: &mut OutlineNode, e: &quick_xml::events::BytesStart<'_>) {
        let mut rel = String::new();
        let mut href = String::new();
        for a in e.attributes().flatten() {
            let k = crate::dumps::xml_local_name_of(a.key.as_ref());
            if k == "rel" {
                rel = crate::dumps::xml_decode_of(a.value.as_ref());
            } else if k == "href" {
                href = crate::dumps::xml_decode_of(a.value.as_ref());
            }
        }
        let Some((sl, sc, el)) = parse_source_fragment(&href) else {
            return;
        };
        if rel.ends_with("/definitionIdentifier") {
            node.def_line = Some(sl);
            node.def_col = Some(sc);
        } else if rel.ends_with("/definitionBlock") {
            if node.def_line.is_none() {
                node.def_line = Some(sl);
            }
            node.def_end_line = el;
        } else if rel.ends_with("/implementationIdentifier") {
            node.impl_line = Some(sl);
        } else if rel.ends_with("/implementationBlock") {
            if node.impl_line.is_none() {
                node.impl_line = Some(sl);
            }
            node.impl_end_line = el;
        }
    }

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let qn = e.name();
                let lname = crate::dumps::xml_local_name_of(qn.as_ref());
                if lname == "objectStructureElement" {
                    stack.push(build_node(&e));
                } else if lname == "link" {
                    if let Some(cur) = stack.last_mut() {
                        apply_link(cur, &e);
                    }
                }
            }
            Ok(Event::Empty(e)) => {
                let qn = e.name();
                let lname = crate::dumps::xml_local_name_of(qn.as_ref());
                if lname == "objectStructureElement" {
                    let node = build_node(&e);
                    if let Some(parent) = stack.last_mut() {
                        parent.children.push(node);
                    } else if root.is_none() {
                        root = Some(node);
                    }
                } else if lname == "link" {
                    if let Some(cur) = stack.last_mut() {
                        apply_link(cur, &e);
                    }
                }
            }
            Ok(Event::End(e)) => {
                let qn = e.name();
                let lname = crate::dumps::xml_local_name_of(qn.as_ref());
                if lname == "objectStructureElement" {
                    if let Some(done) = stack.pop() {
                        if let Some(parent) = stack.last_mut() {
                            parent.children.push(done);
                        } else {
                            root = Some(done);
                        }
                    }
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    root
}

/// `GET /api/objects/{type}/{name}/outline[?group=&version=active|inactive]`
pub async fn object_outline(
    adt: &AdtEndpoint,
    obj_type: ObjectType,
    name: &str,
    group: &str,
    version: Option<&str>,
) -> Result<serde_json::Value, RfcError> {
    let ver = version.unwrap_or("active").trim();
    if !matches!(ver, "active" | "inactive") {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: format!("version 仅支持 active|inactive，收到: {ver:?}"),
            key: "OUTLINE_VERSION_INVALID".into(),
        });
    }
    let rel = format!("{}/objectstructure", obj_type.base_rel(name, group));
    let resp = adt
        .request_raw(
            axum::http::Method::GET,
            &rel,
            &[("version", ver)],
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
        return Err(adt_err(resp.status, &xml, "获取对象结构大纲失败"));
    }
    let outline = parse_outline_xml(&xml).ok_or_else(|| RfcError {
        code: -1,
        status: 502,
        message: format!("无法解析 objectstructure XML: {}", first_line(&xml)),
        key: "OUTLINE_PARSE_FAILED".into(),
    })?;

    Ok(serde_json::json!({
        "type": obj_type.api_name(),
        "name": name.trim().to_uppercase(),
        "version": ver,
        "outline": outline,
    }))
}

// ========================================================================
// 3. 类/接口继承树：GET /api/objects/{type}/{name}/hierarchy
// ========================================================================

const ACCEPT_TYPE_HIERARCHY: &str =
    "application/vnd.sap.adt.typehierachy.result.v1+xml, application/xml, */*";

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct HierarchyEntry {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub typ: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub package: Option<String>,
    pub uri: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_uri: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_abstract: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_final: Option<bool>,
}

/// 解析 `<hierarchy:info>` 响应（A4H 对无父类/子类的节点会回 200 空体，按空列表处理）。
fn parse_hierarchy_xml(xml: &str) -> (Option<String>, Vec<HierarchyEntry>) {
    if xml.trim().is_empty() {
        return (None, Vec::new());
    }
    let mut origin: Option<String> = None;
    let mut entries: Vec<HierarchyEntry> = Vec::new();
    let mut current: Option<HierarchyEntry> = None;

    for e in walk_xml(xml) {
        match e.name.as_str() {
            "origin" => {
                origin = e
                    .attr("typeName")
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
            }
            "entry" => {
                if let Some(prev) = current.take() {
                    if !prev.name.is_empty() {
                        entries.push(prev);
                    }
                }
                current = Some(HierarchyEntry {
                    name: e.attr("name").unwrap_or("").to_string(),
                    typ: e.attr("type").filter(|s| !s.is_empty()).map(str::to_string),
                    description: e
                        .attr("description")
                        .filter(|s| !s.is_empty())
                        .map(str::to_string),
                    package: None,
                    uri: e.attr("uri").unwrap_or("").to_string(),
                    parent_uri: e
                        .attr("parentUri")
                        .filter(|s| !s.is_empty())
                        .map(str::to_string),
                    is_abstract: e.attr("isAbstract").and_then(parse_bool_attr),
                    is_final: e.attr("isFinal").and_then(parse_bool_attr),
                });
            }
            "package_ref" | "packageRef" if current.is_some() => {
                if let Some(cur) = current.as_mut() {
                    if let Some(p) = e.attr("name").filter(|s| !s.is_empty()) {
                        cur.package = Some(p.to_string());
                    }
                }
            }
            _ => {}
        }
    }
    if let Some(prev) = current.take() {
        if !prev.name.is_empty() {
            entries.push(prev);
        }
    }
    (origin, entries)
}

/// 扫描源码定位 `CLASS <name>` / `INTERFACE <name>` 的 `(1-based line, 0-based col)`，
/// 用作 `objectstructure` 未提供 `definitionIdentifier` 时的兜底坐标。
fn find_type_decl_pos(source: &str, name: &str) -> (u32, u32) {
    let target = name.trim().to_ascii_lowercase();
    for (idx, line) in source.lines().enumerate() {
        let trimmed = line.trim_start();
        if trimmed.starts_with('*') || trimmed.starts_with('"') {
            continue;
        }
        let lower = line.to_ascii_lowercase();
        for kw in ["class ", "interface "] {
            if let Some(kpos) = lower.find(kw) {
                let after = &lower[kpos + kw.len()..];
                let ws = after.len() - after.trim_start().len();
                let ident_start = kpos + kw.len() + ws;
                if lower[ident_start..].starts_with(&target) {
                    return ((idx + 1) as u32, ident_start as u32);
                }
            }
        }
    }
    (1, 6)
}

/// `GET /api/objects/{type}/{name}/hierarchy[?direction=supertypes|subtypes|both]`
pub async fn object_hierarchy(
    adt: &AdtEndpoint,
    obj_type: ObjectType,
    name: &str,
    direction: Option<&str>,
) -> Result<serde_json::Value, RfcError> {
    if !matches!(obj_type, ObjectType::Class | ObjectType::Interface) {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: format!(
                "hierarchy 仅支持 class / intf，收到: {}",
                obj_type.api_name()
            ),
            key: "HIERARCHY_UNSUPPORTED_TYPE".into(),
        });
    }
    let dir = direction.unwrap_or("both").trim().to_ascii_lowercase();
    if !matches!(dir.as_str(), "supertypes" | "subtypes" | "both") {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: format!("direction 仅支持 supertypes|subtypes|both，收到: {dir:?}"),
            key: "HIERARCHY_DIRECTION_INVALID".into(),
        });
    }

    // 读当前主源码（typehierarchy POST 体需带源码原文）
    let source = read_current_source(adt, obj_type, name, "").await?;

    // 优先通过 objectstructure 拿到精确定义行列（避开文件头注释偏移）
    let (line, col) = match adt
        .request_raw(
            axum::http::Method::GET,
            &format!("{}/objectstructure", obj_type.base_rel(name, "")),
            &[("version", "active")],
            None,
            None,
            "*/*",
            &[],
            None,
            None,
        )
        .await
    {
        Ok(r) if (200..300).contains(&r.status) => {
            let xml = String::from_utf8_lossy(&r.body);
            parse_outline_xml(&xml)
                .and_then(|n| Some((n.def_line?, n.def_col?)))
                .unwrap_or_else(|| find_type_decl_pos(&source, name))
        }
        _ => find_type_decl_pos(&source, name),
    };

    let uri_with_pos = format!(
        "{ADT_PREFIX}{}#start={line},{col}",
        obj_type.source_rel(name, "")
    );

    let mut origin = name.trim().to_uppercase();
    let mut supertypes: Option<Vec<HierarchyEntry>> = None;
    let mut subtypes: Option<Vec<HierarchyEntry>> = None;

    if dir == "supertypes" || dir == "both" {
        let resp = adt
            .request_raw(
                axum::http::Method::POST,
                "abapsource/typehierarchy",
                &[("uri", uri_with_pos.as_str()), ("type", "superTypes")],
                Some(source.as_bytes()),
                Some("text/plain"),
                ACCEPT_TYPE_HIERARCHY,
                &[],
                None,
                None,
            )
            .await?;
        let xml = String::from_utf8_lossy(&resp.body).to_string();
        if !(200..300).contains(&resp.status) {
            return Err(adt_err(resp.status, &xml, "获取 supertypes 继承树失败"));
        }
        let (orig, list) = parse_hierarchy_xml(&xml);
        if let Some(o) = orig {
            origin = o;
        }
        supertypes = Some(list);
    }

    if dir == "subtypes" || dir == "both" {
        let resp = adt
            .request_raw(
                axum::http::Method::POST,
                "abapsource/typehierarchy",
                &[("uri", uri_with_pos.as_str()), ("type", "subTypes")],
                Some(source.as_bytes()),
                Some("text/plain"),
                ACCEPT_TYPE_HIERARCHY,
                &[],
                None,
                None,
            )
            .await?;
        let xml = String::from_utf8_lossy(&resp.body).to_string();
        if !(200..300).contains(&resp.status) {
            return Err(adt_err(resp.status, &xml, "获取 subtypes 继承树失败"));
        }
        let (orig, list) = parse_hierarchy_xml(&xml);
        if let Some(o) = orig {
            origin = o;
        }
        subtypes = Some(list);
    }

    let mut out = serde_json::json!({
        "type": obj_type.api_name(),
        "name": name.trim().to_uppercase(),
        "origin": origin,
    });
    if let Some(sup) = supertypes {
        out["supertypes"] = serde_json::to_value(sup).unwrap_or_default();
    }
    if let Some(sub) = subtypes {
        out["subtypes"] = serde_json::to_value(sub).unwrap_or_default();
    }
    Ok(out)
}

// ========================================================================
// 4. 源码版本历史：GET /api/objects/{type}/{name}/versions[/{id}]
// ========================================================================

const REL_VERSIONS: &str = "http://www.sap.com/adt/relations/versions";

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SourceVersionEntry {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub content_uri: String,
}

/// 从对象元数据 XML 提取 `relations/versions` 链接。
/// Class 同时带多个 include 的版本链（`includes/main/versions`、`includes/definitions/versions`…），
/// Program 为 `source/main/versions`；遵循 SAP 下发的链接，绝不硬编码猜测。
pub(crate) fn pick_versions_href(meta_xml: &str, include: Option<&str>) -> Option<String> {
    let links: Vec<String> = walk_xml(meta_xml)
        .into_iter()
        .filter(|e| e.name == "link" && e.attr("rel") == Some(REL_VERSIONS))
        .filter_map(|e| e.attr("href").filter(|s| !s.is_empty()).map(str::to_string))
        .collect();
    if links.is_empty() {
        return None;
    }
    if let Some(inc) = include.map(str::trim).filter(|s| !s.is_empty()) {
        let needle = format!("includes/{}/versions", inc.to_ascii_lowercase());
        if let Some(found) = links
            .iter()
            .find(|h| h.to_ascii_lowercase().contains(&needle))
        {
            return Some(found.clone());
        }
    }
    // 默认优先选主源版本链
    for preferred in ["source/main/versions", "includes/main/versions"] {
        if let Some(found) = links
            .iter()
            .find(|h| h.to_ascii_lowercase().ends_with(preferred))
        {
            return Some(found.clone());
        }
    }
    links.into_iter().next()
}

/// 解析版本历史 Atom feed。
fn parse_versions_feed_xml(xml: &str) -> Vec<SourceVersionEntry> {
    let mut entries: Vec<SourceVersionEntry> = Vec::new();
    let mut cur: Option<SourceVersionEntry> = None;

    for e in walk_xml(xml) {
        match e.name.as_str() {
            "entry" => {
                if let Some(prev) = cur.take() {
                    if !prev.id.is_empty() && !prev.content_uri.is_empty() {
                        entries.push(prev);
                    }
                }
                cur = Some(SourceVersionEntry {
                    id: String::new(),
                    updated: None,
                    author: None,
                    title: None,
                    content_uri: String::new(),
                });
            }
            "id" if cur.is_some() && e.parent_is("entry") => {
                if let Some(c) = cur.as_mut() {
                    c.id = e.text;
                }
            }
            "updated" if cur.is_some() && e.parent_is("entry") => {
                if let Some(c) = cur.as_mut() {
                    if !e.text.is_empty() {
                        c.updated = Some(e.text);
                    }
                }
            }
            "title" if cur.is_some() && e.parent_is("entry") => {
                if let Some(c) = cur.as_mut() {
                    if !e.text.is_empty() {
                        c.title = Some(e.text);
                    }
                }
            }
            "name" if cur.is_some() && e.parent_is("author") => {
                if let Some(c) = cur.as_mut() {
                    if !e.text.is_empty() {
                        c.author = Some(e.text);
                    }
                }
            }
            "content" if cur.is_some() && e.parent_is("entry") => {
                if let Some(c) = cur.as_mut() {
                    if let Some(src) = e.attr("src").filter(|s| !s.is_empty()) {
                        c.content_uri = src.to_string();
                    }
                }
            }
            _ => {}
        }
    }
    if let Some(prev) = cur.take() {
        if !prev.id.is_empty() && !prev.content_uri.is_empty() {
            entries.push(prev);
        }
    }
    entries
}

/// 内部共用：先查对象元数据发现 versions URI，再拉取 Atom feed。
async fn fetch_object_versions(
    adt: &AdtEndpoint,
    obj_type: ObjectType,
    name: &str,
    group: &str,
    include: Option<&str>,
) -> Result<(String, Vec<SourceVersionEntry>), RfcError> {
    if !obj_type.has_source() {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: "该对象类型无源码版本历史（package 无源码）".into(),
            key: "NO_SOURCE_RESOURCE".into(),
        });
    }
    let base_rel = obj_type.base_rel(name, group);
    let meta_resp = adt
        .request_raw(
            axum::http::Method::GET,
            &base_rel,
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
        return Err(adt_err(meta_resp.status, &meta_xml, "读取对象元数据失败"));
    }
    let href = pick_versions_href(&meta_xml, include).ok_or_else(|| RfcError {
        code: -1,
        status: 404,
        message: format!(
            "对象 {} ({}) 未暴露源码版本历史链接（relations/versions）",
            name.trim().to_uppercase(),
            obj_type.api_name()
        ),
        key: "VERSIONS_NOT_SUPPORTED".into(),
    })?;
    let versions_uri = resolve_adt_href(&base_rel, &href)?;
    let rel_with_qs = adt_rel_from_uri(&versions_uri)?;
    let (rel_path, qs_owned) = split_rel_query(&rel_with_qs);
    let qs_refs: Vec<(&str, &str)> = qs_owned
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();

    let feed_resp = adt
        .request_raw(
            axum::http::Method::GET,
            rel_path,
            &qs_refs,
            None,
            None,
            "application/atom+xml;type=feed, */*",
            &[],
            None,
            None,
        )
        .await?;
    let feed_xml = String::from_utf8_lossy(&feed_resp.body).to_string();
    if !(200..300).contains(&feed_resp.status) {
        return Err(adt_err(
            feed_resp.status,
            &feed_xml,
            "获取对象源码版本列表失败",
        ));
    }
    let versions = parse_versions_feed_xml(&feed_xml);
    Ok((versions_uri, versions))
}

/// `GET /api/objects/{type}/{name}/versions[?group=&include=]`
pub async fn object_versions_list(
    adt: &AdtEndpoint,
    obj_type: ObjectType,
    name: &str,
    group: &str,
    include: Option<&str>,
) -> Result<serde_json::Value, RfcError> {
    let (versions_uri, versions) =
        fetch_object_versions(adt, obj_type, name, group, include).await?;
    Ok(serde_json::json!({
        "type": obj_type.api_name(),
        "name": name.trim().to_uppercase(),
        "versions_uri": versions_uri,
        "count": versions.len(),
        "versions": versions,
    }))
}

/// `GET /api/objects/{type}/{name}/versions/{id}[?group=&include=]`
pub async fn object_version_source(
    adt: &AdtEndpoint,
    obj_type: ObjectType,
    name: &str,
    group: &str,
    version_id: &str,
    include: Option<&str>,
) -> Result<serde_json::Value, RfcError> {
    let (_, versions) = fetch_object_versions(adt, obj_type, name, group, include).await?;
    let entry = versions
        .into_iter()
        .find(|v| v.id == version_id)
        .ok_or_else(|| RfcError {
            code: -1,
            status: 404,
            message: format!(
                "版本 {:?} 不存在（先调用 /versions 查看可用版本号）",
                version_id
            ),
            key: "VERSION_NOT_FOUND".into(),
        })?;
    let rel_with_qs = adt_rel_from_uri(&entry.content_uri)?;
    let (rel_path, qs_owned) = split_rel_query(&rel_with_qs);
    let qs_refs: Vec<(&str, &str)> = qs_owned
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();

    let resp = adt
        .request_raw(
            axum::http::Method::GET,
            rel_path,
            &qs_refs,
            None,
            None,
            "text/plain",
            &[],
            None,
            None,
        )
        .await?;
    let text = String::from_utf8_lossy(&resp.body).to_string();
    if !(200..300).contains(&resp.status) {
        return Err(adt_err(resp.status, &text, "读取历史版本源码失败"));
    }
    let normalized = text.replace("\r\n", "\n");
    let lines: Vec<String> = normalized.split('\n').map(str::to_string).collect();
    Ok(serde_json::json!({
        "type": obj_type.api_name(),
        "name": name.trim().to_uppercase(),
        "version_id": entry.id,
        "updated": entry.updated,
        "author": entry.author,
        "title": entry.title,
        "content_uri": entry.content_uri,
        "count": lines.len(),
        "lines": lines,
        "source": normalized,
    }))
}

// ========================================================================
// 4b. 版本 diff（v1.0.0 P1.4）：GET /api/objects/{type}/{name}/diff
// ========================================================================

/// 两个版本间的源码统一 diff（对标 abap-adt-mcp objectDiff——纯客户端组合）。
/// from/to 选择器：版本 id 精确 / 传输号子串 / 数字索引（0=最新）；
/// 缺省 to=最新、from=次新。单版本对象 400。
/// 版本 diff 参数（8 参超 clippy 阈值——打包）。
pub struct VersionDiffSpec<'a> {
    pub adt: &'a AdtEndpoint,
    pub obj_type: ObjectType,
    pub name: &'a str,
    pub group: &'a str,
    pub include: Option<&'a str>,
    pub from_sel: Option<&'a str>,
    pub to_sel: Option<&'a str>,
    pub context: usize,
}

pub async fn object_version_diff(spec: VersionDiffSpec<'_>) -> Result<serde_json::Value, RfcError> {
    let VersionDiffSpec {
        adt,
        obj_type,
        name,
        group,
        include,
        from_sel,
        to_sel,
        context,
    } = spec;
    let entries =
        crate::transport_diff::version_entries_for(adt, obj_type, name, group, include).await?;
    if entries.len() < 2 {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: format!(
                "对象 {} 只有 {} 条版本记录——diff 至少需要两条",
                name.trim().to_uppercase(),
                entries.len()
            ),
            key: "DIFF_NEEDS_TWO_VERSIONS".into(),
        });
    }
    let to = match to_sel {
        Some(sel) if !sel.trim().is_empty() => {
            crate::transport_diff::resolve_version_selector(&entries, sel.trim())?
        }
        _ => entries[0].clone(),
    };
    let from = match from_sel {
        Some(sel) if !sel.trim().is_empty() => {
            crate::transport_diff::resolve_version_selector(&entries, sel.trim())?
        }
        _ => entries[1].clone(),
    };
    if from.content_uri == to.content_uri {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: "from 与 to 解析到同一条版本——diff 无意义".into(),
            key: "DIFF_SAME_VERSION".into(),
        });
    }
    let from_src = crate::transport_diff::read_version_source(adt, &from.content_uri).await?;
    let to_src = crate::transport_diff::read_version_source(adt, &to.content_uri).await?;
    let diff = similar::TextDiff::from_lines(&from_src, &to_src);
    let mut added = 0usize;
    let mut removed = 0usize;
    for c in diff.iter_all_changes() {
        match c.tag() {
            similar::ChangeTag::Insert => added += 1,
            similar::ChangeTag::Delete => removed += 1,
            _ => {}
        }
    }
    let patch = diff
        .unified_diff()
        .context_radius(context.clamp(0, 20))
        .header(
            &format!("a/{}", obj_type.url_name(name)),
            &format!("b/{}", obj_type.url_name(name)),
        )
        .to_string();
    Ok(serde_json::json!({
        "type": obj_type.api_name(),
        "name": name.trim().to_uppercase(),
        "include": include,
        "from": {"id": from.id, "title": from.title, "updated": from.updated, "links": from.link_hrefs},
        "to": {"id": to.id, "title": to.title, "updated": to.updated, "links": to.link_hrefs},
        "added": added,
        "removed": removed,
        "context": context.clamp(0, 20),
        "patch": patch,
    }))
}

// ========================================================================
// 5. ABAP Pretty-Printer：POST /api/abap/format
// ========================================================================

#[derive(serde::Deserialize)]
struct FormatBody {
    source: String,
}

/// 格式化 ABAP 源码（REST 与 MCP 共用）。
pub async fn format_abap_source(
    adt: &AdtEndpoint,
    source: &str,
) -> Result<serde_json::Value, RfcError> {
    if source.trim().is_empty() {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: "source 必填（待格式化的 ABAP 源码）".into(),
            key: "FORMAT_SOURCE_REQUIRED".into(),
        });
    }
    let resp = adt
        .request_raw(
            axum::http::Method::POST,
            "abapsource/prettyprinter",
            &[],
            Some(source.as_bytes()),
            Some("text/plain"),
            "text/plain",
            &[],
            None,
            None,
        )
        .await?;
    let formatted = String::from_utf8_lossy(&resp.body).to_string();
    if !(200..300).contains(&resp.status) {
        return Err(adt_err(resp.status, &formatted, "ABAP Pretty-Printer 失败"));
    }
    let normalized_in = source.replace("\r\n", "\n");
    let normalized_out = formatted.replace("\r\n", "\n");
    Ok(serde_json::json!({
        "source": normalized_out,
        "changed": normalized_out != normalized_in,
    }))
}

async fn abap_format_handler(
    sap: Sap,
    axum::Json(body): axum::Json<FormatBody>,
) -> Result<axum::response::Response, RfcError> {
    let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
    let out = format_abap_source(adt, &body.source).await?;
    Ok(axum::Json(out).into_response())
}

// ========================================================================
// 6. 无状态批量激活：POST /api/objects/activate（Phase 2.1）
// ========================================================================

const BATCH_ACTIVATE_MAX: usize = 100;

#[derive(Debug, Clone, serde::Deserialize)]
pub struct BatchObjectItem {
    pub r#type: String,
    pub name: String,
    #[serde(default)]
    pub group: Option<String>,
}

#[derive(serde::Deserialize)]
struct BatchActivateBody {
    objects: Vec<BatchObjectItem>,
    /// 整批激活出现错误时，是否按依赖序逐个单独重试（默认 true）
    #[serde(default = "default_true_bool")]
    retry_individually: bool,
}

fn default_true_bool() -> bool {
    true
}

/// 依赖激活优先级（数值越小越先激活：DDIC → CDS → DCL → BDEF → 接口 → 类 → SRVD → SRVB → 程序/Include → 函数组/函数）。
fn activation_order(t: ObjectType) -> u8 {
    match t {
        ObjectType::Table | ObjectType::Structure => 1,
        ObjectType::CdsView => 2,
        ObjectType::Dcl => 3,
        ObjectType::Bdef => 4,
        ObjectType::Interface => 5,
        ObjectType::Class => 6,
        ObjectType::Srvd => 7,
        ObjectType::Srvb => 8,
        ObjectType::Program | ObjectType::Include => 9,
        ObjectType::FunctionGroup => 10,
        ObjectType::Function => 11,
        ObjectType::Msag => 12,
        ObjectType::Domain | ObjectType::DataElement | ObjectType::TableType => 1,
        ObjectType::Package => 99,
    }
}

/// 无状态批量激活核心逻辑（REST 与 MCP 共用）。
pub async fn activate_objects_batch(
    sys: &std::sync::Arc<crate::systems::SystemHandle>,
    items: &[BatchObjectItem],
    retry_individually: bool,
) -> Result<serde_json::Value, RfcError> {
    if items.is_empty() {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: "objects 必填（至少一个 {type, name}）".into(),
            key: "ACTIVATE_OBJECTS_REQUIRED".into(),
        });
    }
    if items.len() > BATCH_ACTIVATE_MAX {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: format!(
                "单次批量激活上限为 {BATCH_ACTIVATE_MAX} 个对象，收到 {}",
                items.len()
            ),
            key: "ACTIVATE_TOO_MANY_OBJECTS".into(),
        });
    }
    let adt = sys.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;

    struct ResolvedTarget {
        obj_type: ObjectType,
        name: String,
        base: String,
        order: u8,
    }

    let mut targets: Vec<ResolvedTarget> = Vec::with_capacity(items.len());
    let mut seen = std::collections::HashSet::new();
    for item in items {
        let obj_type = ObjectType::parse(&item.r#type).ok_or_else(|| RfcError {
            code: -1,
            status: 400,
            message: format!(
                "不支持的对象类型 {:?}（可用 prog/incl/class/intf/func/fugr/cds/tabl/stru）",
                item.r#type
            ),
            key: "OBJECT_TYPE_INVALID".into(),
        })?;
        if obj_type == ObjectType::Package {
            return Err(RfcError {
                code: -1,
                status: 400,
                message: "package 对象无需激活，请从 objects 列表中移除".into(),
                key: "PACKAGE_NOT_ACTIVATABLE".into(),
            });
        }
        let name = item.name.trim().to_uppercase();
        crate::server_objects::validate_object_name(&name)?;
        let group = crate::server_objects::resolve_group_if_needed(
            sys,
            obj_type,
            &name,
            item.group.clone(),
        )
        .await?;
        let base = obj_type.base_rel(&name, &group);
        if seen.insert(base.clone()) {
            targets.push(ResolvedTarget {
                obj_type,
                name,
                base,
                order: activation_order(obj_type),
            });
        }
    }
    targets.sort_by_key(|t| t.order);

    let pairs: Vec<(String, String)> = targets
        .iter()
        .map(|t| (t.base.clone(), t.name.clone()))
        .collect();
    let batch_outcome = crate::objects::activate_objects_multi(adt, &pairs).await?;

    // 若触发了 func/tabl/stru 激活，同步排空对应缓存与连接池
    for t in &targets {
        if matches!(
            t.obj_type,
            ObjectType::Function | ObjectType::Table | ObjectType::Structure
        ) {
            crate::objects::drain_pool_after_write(sys, t.obj_type);
        }
    }

    if batch_outcome.success || !retry_individually || targets.len() <= 1 {
        // M2 激活核账（金标：activated=true ⟺ 不在 inactive 清单）：批量声称
        // 成功也要对全量清单逐个核对——混合分块静默取消时 POST 200 无消息而
        // 对象未激活。漏网者单对象激活重试 + 复核；清单读不到 → 警告降级
        // 保留声称值（老版本无该端点，不误伤）。
        let mut warnings: Vec<String> = Vec::new();
        let mut stragglers: Vec<usize> = Vec::new();
        match crate::objects::fetch_inactive_object_uris(adt).await {
            Ok(uris) => {
                for (i, t) in targets.iter().enumerate() {
                    if uris
                        .iter()
                        .any(|u| crate::objects::inactive_uri_matches(&t.base, u))
                    {
                        stragglers.push(i);
                    }
                }
            }
            Err(e) => {
                warnings.push(format!(
                    "未激活清单核对失败（保留激活声称值）: {}",
                    e.message
                ));
            }
        }
        let mut verified: Vec<bool> = vec![batch_outcome.success; targets.len()];
        for i in stragglers {
            let t = &targets[i];
            match crate::objects::verified_activation(adt, &t.base, &t.name, &mut warnings).await {
                Ok(out) => verified[i] = out.success,
                Err(e) => {
                    verified[i] = false;
                    warnings.push(format!("{} 单对象重试失败: {}", t.name, e.message));
                }
            }
        }
        let objs: Vec<serde_json::Value> = targets
            .iter()
            .zip(&verified)
            .map(|(t, v)| {
                serde_json::json!({
                    "type": t.obj_type.api_name(),
                    "name": t.name,
                    "uri": format!("{ADT_PREFIX}{}", t.base),
                    "activated": v,
                })
            })
            .collect();
        return Ok(serde_json::json!({
            "activated": verified.iter().all(|v| *v),
            "mode": "batch",
            "count": targets.len(),
            "outcome": batch_outcome,
            "objects": objs,
            "warnings": warnings,
        }));
    }

    // 整批失败：按依赖序逐个激活，并对首轮失败项再重试一轮（自愈前向引用）
    let mut results: Vec<serde_json::Value> = Vec::with_capacity(targets.len());
    let mut failed_idx: Vec<usize> = Vec::new();
    for (i, t) in targets.iter().enumerate() {
        let out = crate::objects::activate_object(adt, &t.base, &t.name).await?;
        if !out.success {
            failed_idx.push(i);
        }
        results.push(serde_json::json!({
            "type": t.obj_type.api_name(),
            "name": t.name,
            "success": out.success,
            "retried": false,
            "problems": out.problems,
            "messages": out.messages,
        }));
    }
    if !failed_idx.is_empty() && failed_idx.len() < targets.len() {
        for i in failed_idx {
            let t = &targets[i];
            let out = crate::objects::activate_object(adt, &t.base, &t.name).await?;
            results[i] = serde_json::json!({
                "type": t.obj_type.api_name(),
                "name": t.name,
                "success": out.success,
                "retried": true,
                "problems": out.problems,
                "messages": out.messages,
            });
        }
    }
    // M2 激活核账（同批量分支）：逐个激活路径的声称成功同样反核
    let mut warnings: Vec<String> = Vec::new();
    if let Ok(uris) = crate::objects::fetch_inactive_object_uris(adt).await {
        for (i, r) in results.iter_mut().enumerate() {
            if !r["success"].as_bool().unwrap_or(false) {
                continue;
            }
            let t = &targets[i];
            if uris
                .iter()
                .any(|u| crate::objects::inactive_uri_matches(&t.base, u))
            {
                crate::objects::activate_object(adt, &t.base, &t.name).await?;
                let still = crate::objects::fetch_inactive_object_uris(adt)
                    .await
                    .map(|us| {
                        us.iter()
                            .any(|u| crate::objects::inactive_uri_matches(&t.base, u))
                    });
                match still {
                    Ok(false) => {
                        r["retried"] = serde_json::Value::Bool(true);
                        r["verified"] = serde_json::Value::Bool(true);
                    }
                    Ok(true) => {
                        r["success"] = serde_json::Value::Bool(false);
                        r["verified"] = serde_json::Value::Bool(false);
                        if let Some(a) = r["problems"].as_array_mut() {
                            a.push(serde_json::Value::String(format!(
                                "重试后 {} 仍在未激活清单（静默取消）",
                                t.name
                            )));
                        }
                    }
                    Err(e) => {
                        r["success"] = serde_json::Value::Bool(false);
                        r["verified"] = serde_json::Value::Bool(false);
                        warnings.push(format!(
                            "{} 重试后无法复核（清单读取失败）——激活状态未知: {}",
                            t.name, e.message
                        ));
                    }
                }
            }
        }
    } else {
        warnings.push("未激活清单核对失败（保留激活声称值）——老版本系统无该端点".into());
    }
    let all_ok = results
        .iter()
        .all(|r| r["success"].as_bool().unwrap_or(false));
    Ok(serde_json::json!({
        "activated": all_ok,
        "mode": "batch_then_individual",
        "count": targets.len(),
        "batch_outcome": batch_outcome,
        "results": results,
        "warnings": warnings,
    }))
}

async fn objects_activate_batch_handler(
    sap: Sap,
    axum::Json(body): axum::Json<BatchActivateBody>,
) -> Result<axum::response::Response, RfcError> {
    let sys = sap.arc();
    let out = activate_objects_batch(&sys, &body.objects, body.retry_individually).await?;
    Ok(axum::Json(out).into_response())
}

/// POST /api/objects/activate/sweep —— 会话尾清扫：列 inactive 清单，默认只
/// 取网关登录用户（`ioc:user`）的残留，逐个激活核账（含静默取消单对象重试）。
/// `{"all": true}` 显式授权全量；read_only 拒绝。绝不动别人写了一半的对象
/// （AGENTS.md「不批量激活自己没碰过的对象」纪律的端点化）。
#[derive(serde::Deserialize, Default)]
struct SweepBody {
    /// 只清扫网关用户的对象（默认 true）
    #[serde(default)]
    mine: Option<bool>,
    /// 显式授权全量清扫（越过 mine 过滤）
    #[serde(default)]
    all: bool,
    /// 本批最多激活几个（默认 25；大残留历史重复调用即可——级联激活会让
    /// 实际清空速度快于线性）
    #[serde(default)]
    limit: Option<usize>,
    /// 显式点名（{"type":"class","name":"Z_FOO"}）——跳过清单，直接逐个激活核账
    #[serde(default)]
    objects: Vec<SweepObject>,
}

#[derive(serde::Deserialize)]
struct SweepObject {
    #[serde(rename = "type")]
    type_: String,
    name: String,
}

async fn objects_activate_sweep_handler(
    sap: Sap,
    body: Option<axum::Json<SweepBody>>,
) -> Result<axum::response::Response, RfcError> {
    let sys = sap.arc();
    if sys.read_only {
        return Err(RfcError {
            code: -1,
            status: 403,
            message: "只读系统：激活清扫是写操作".into(),
            key: "READ_ONLY".into(),
        });
    }
    let adt = sys.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
    let (mine, all, limit, explicit) = body
        .map(|axum::Json(b)| {
            let explicit = b
                .objects
                .iter()
                .filter_map(|o| {
                    crate::objects::ObjectType::parse(&o.type_).map(|ot| (ot, o.name.clone()))
                })
                .collect::<Vec<_>>();
            (
                b.mine.unwrap_or(true),
                b.all,
                b.limit.unwrap_or(25).clamp(1, 200),
                explicit,
            )
        })
        .unwrap_or((true, false, 25, Vec::new()));
    let out = crate::objects::sweep_activation(adt, mine, all, limit, &explicit).await?;
    Ok(axum::Json(out).into_response())
}

// ========================================================================
// 7. 对象级上下文打包器：GET /api/objects/{type}/{name}/context（Phase 2.2）
// ========================================================================

const CONTEXT_DEFAULT_MAX_DEPS: usize = 12;
const CONTEXT_MAX_DEPS_CAP: usize = 30;
const CONTEXT_DEP_MAX_LINES: usize = 120;

/// 将 ABAP Class 源码裁剪为 Public API 骨架：保留 `CLASS ... DEFINITION` 到
/// `PROTECTED SECTION.` / `PRIVATE SECTION.` / `ENDCLASS.` 之前，剔除私有成员与实现体。
/// 对不含 `CLASS ... DEFINITION` 的源码原样截取前 `max_lines` 行。
pub(crate) fn strip_class_to_public_api(source: &str, max_lines: usize) -> (String, bool) {
    let lines: Vec<&str> = source.lines().collect();
    let mut out: Vec<&str> = Vec::new();
    let mut in_def = false;
    let mut truncated = false;

    for line in &lines {
        let upper = line.trim().to_ascii_uppercase();
        if !in_def {
            if upper.starts_with("CLASS ")
                && upper.contains("DEFINITION")
                && !upper.contains("DEFERRED")
            {
                in_def = true;
            } else if upper.starts_with("CLASS ") && upper.contains("IMPLEMENTATION") {
                truncated = true;
                break;
            }
            if !in_def {
                continue;
            }
        }
        // 进入受保护/私有段或结束定义：立刻停止
        if upper.starts_with("PROTECTED SECTION")
            || upper.starts_with("PRIVATE SECTION")
            || upper.starts_with("CLASS ") && upper.contains("IMPLEMENTATION")
        {
            out.push("  \" ... (protected/private section & implementation omitted)");
            out.push("ENDCLASS.");
            truncated = true;
            break;
        }
        out.push(line);
        if upper == "ENDCLASS." || upper.starts_with("ENDCLASS.") {
            // 定义结束，后面是实现体
            if lines.len() > out.len() {
                truncated = true;
            }
            break;
        }
        if out.len() >= max_lines {
            out.push("  \" ... (public section truncated)");
            truncated = true;
            break;
        }
    }

    if !in_def {
        // 非标准类定义，按行数截断兜底
        let take = lines.len().min(max_lines);
        return (lines[..take].join("\n"), lines.len() > max_lines);
    }
    (out.join("\n"), truncated)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DepHintKind {
    Function,
    TypeOrObject,
}

/// 扫描 ABAP 源码提取外部引用符号（去重、保持首次出现顺序、排除自身）。
/// - `CALL FUNCTION 'X'` → Function
/// - `TYPE [REF TO | ... TABLE OF] X`、`LIKE X`、`INTERFACES X`、`INHERITING FROM X`、
///   `NEW X(`、`CREATE OBJECT ... TYPE X`、`X=>` → TypeOrObject
///
/// 默认聚焦自定义对象（`Z*`/`Y*`/`/NS/*`）；`include_standard=true` 时同步收集
/// `CL_*`/`IF_*`/`CX_*`/`BAPI*` 标准对象。
fn scan_abap_dependencies(
    source: &str,
    self_name: &str,
    include_standard: bool,
    cap: usize,
) -> Vec<(String, DepHintKind)> {
    let self_upper = self_name.trim().to_uppercase();
    let mut out: Vec<(String, DepHintKind)> = Vec::new();
    let mut seen = std::collections::HashSet::new();

    let is_candidate = |sym: &str| -> bool {
        if sym.len() < 3 || sym == self_upper {
            return false;
        }
        if sym.starts_with('Z') || sym.starts_with('Y') || sym.starts_with('/') {
            return true;
        }
        if include_standard
            && (sym.starts_with("CL_")
                || sym.starts_with("IF_")
                || sym.starts_with("CX_")
                || sym.starts_with("BAPI"))
        {
            return true;
        }
        false
    };

    let push_sym = |sym: String,
                    kind: DepHintKind,
                    out: &mut Vec<(String, DepHintKind)>,
                    seen: &mut std::collections::HashSet<String>| {
        if out.len() >= cap {
            return;
        }
        let clean = sym.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '/');
        let upper = clean.to_uppercase();
        if is_candidate(&upper) && seen.insert(upper.clone()) {
            out.push((upper, kind));
        }
    };

    for raw_line in source.lines() {
        let trimmed = raw_line.trim_start();
        if trimmed.starts_with('*') || trimmed.is_empty() {
            continue;
        }
        // 剥离行内注释（简化处理：忽略引号外的 "，保留 CALL FUNCTION '...'）
        let code = match trimmed.find('"') {
            Some(pos) => &trimmed[..pos],
            None => trimmed,
        };
        let upper = code.to_uppercase();

        // ① CALL FUNCTION 'NAME'
        if let Some(pos) = upper.find("CALL FUNCTION") {
            let after = &upper[pos + "CALL FUNCTION".len()..];
            if let Some(q1) = after.find('\'') {
                if let Some(q2) = after[q1 + 1..].find('\'') {
                    let fm = after[q1 + 1..q1 + 1 + q2].trim();
                    if !fm.is_empty() && fm.to_uppercase() != self_upper {
                        let u = fm.to_uppercase();
                        if (include_standard
                            || u.starts_with('Z')
                            || u.starts_with('Y')
                            || u.starts_with('/')
                            || u.starts_with("BAPI"))
                            && out.len() < cap
                            && seen.insert(u.clone())
                        {
                            out.push((u, DepHintKind::Function));
                        }
                    }
                }
            }
        }

        // ② 静态调用 `SYM=>`
        let mut rest = upper.as_str();
        while let Some(arrow) = rest.find("=>") {
            let before = &rest[..arrow];
            let sym: String = before
                .chars()
                .rev()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '/')
                .collect::<String>()
                .chars()
                .rev()
                .collect();
            if !sym.is_empty() {
                push_sym(sym, DepHintKind::TypeOrObject, &mut out, &mut seen);
            }
            rest = &rest[arrow + 2..];
        }

        // ③ 关键字后的符号：INTERFACES / INHERITING FROM / NEW / TYPE [REF TO | ... TABLE OF] / LIKE
        let tokens: Vec<&str> = upper
            .split(|c: char| c.is_whitespace() || matches!(c, ',' | '.' | '(' | ')' | ':'))
            .filter(|t| !t.is_empty())
            .collect();
        let mut i = 0;
        while i < tokens.len() {
            match tokens[i] {
                "INTERFACES" | "NEW" => {
                    if let Some(&sym) = tokens.get(i + 1) {
                        push_sym(
                            sym.to_string(),
                            DepHintKind::TypeOrObject,
                            &mut out,
                            &mut seen,
                        );
                    }
                }
                "INHERITING" if tokens.get(i + 1) == Some(&"FROM") => {
                    if let Some(&sym) = tokens.get(i + 2) {
                        push_sym(
                            sym.to_string(),
                            DepHintKind::TypeOrObject,
                            &mut out,
                            &mut seen,
                        );
                    }
                }
                "TYPE" | "LIKE" => {
                    let mut j = i + 1;
                    while let Some(&tok) = tokens.get(j) {
                        if matches!(
                            tok,
                            "REF"
                                | "TO"
                                | "STANDARD"
                                | "SORTED"
                                | "HASHED"
                                | "ANY"
                                | "INDEX"
                                | "TABLE"
                                | "OF"
                                | "LINE"
                                | "RANGE"
                        ) {
                            j += 1;
                        } else {
                            // 拆掉 `TYPE zif_foo=>ty_bar` 中的 `=>` 后半截，只留外部对象名
                            let base = tok.split("=>").next().unwrap_or(tok);
                            let base = base.split('-').next().unwrap_or(base);
                            push_sym(
                                base.to_string(),
                                DepHintKind::TypeOrObject,
                                &mut out,
                                &mut seen,
                            );
                            break;
                        }
                    }
                }
                _ => {}
            }
            i += 1;
        }
    }
    out
}

/// 从 FM 的 SEDI 源码提取 `FUNCTION ... .` 头部声明（用于无法走 RFC 的纯 ADT/BTP 系统）。
fn extract_fm_header_signature(source: &str) -> String {
    let mut out = Vec::new();
    let mut started = false;
    for line in source.lines() {
        let t = line.trim();
        if !started {
            if t.to_ascii_uppercase().starts_with("FUNCTION ") {
                started = true;
            } else {
                continue;
            }
        }
        out.push(line);
        if t.ends_with('.') || out.len() >= 30 {
            break;
        }
    }
    if out.is_empty() {
        source.lines().take(20).collect::<Vec<_>>().join("\n")
    } else {
        out.join("\n")
    }
}

/// `GET /api/objects/{type}/{name}/context[?group=&max_deps=12&include_standard=false]`
pub async fn object_context(
    adt: &AdtEndpoint,
    obj_type: ObjectType,
    name: &str,
    group: &str,
    max_deps: Option<usize>,
    include_standard: bool,
) -> Result<serde_json::Value, RfcError> {
    if !obj_type.has_source() {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: "该对象类型无源码，无法构建 context".into(),
            key: "NO_SOURCE_RESOURCE".into(),
        });
    }
    let cap = max_deps
        .unwrap_or(CONTEXT_DEFAULT_MAX_DEPS)
        .clamp(0, CONTEXT_MAX_DEPS_CAP);
    let source = read_current_source(adt, obj_type, name, group).await?;
    let candidates = scan_abap_dependencies(&source, name, include_standard, cap);

    let mut deps_json: Vec<serde_json::Value> = Vec::new();
    let mut header_blocks: Vec<String> = Vec::new();

    for (dep_name, hint) in candidates {
        // 用 ADT quickSearch 定位精确对象类型与 URI（纯 ADT，BTP/on-prem 通吃）
        let search_resp = adt
            .request_raw(
                axum::http::Method::GET,
                "repository/informationsystem/search",
                &[
                    ("operation", "quickSearch"),
                    ("maxResults", "10"),
                    ("query", dep_name.as_str()),
                ],
                None,
                None,
                "*/*",
                &[],
                None,
                None,
            )
            .await;
        let Ok(resp) = search_resp else {
            continue;
        };
        if !(200..300).contains(&resp.status) {
            continue;
        }
        let xml = String::from_utf8_lossy(&resp.body);
        let hit = walk_xml(&xml).into_iter().find(|e| {
            if e.name != "objectReference" {
                return false;
            }
            let n = e.attr("name").unwrap_or("");
            if !n.eq_ignore_ascii_case(&dep_name) {
                return false;
            }
            if hint == DepHintKind::Function {
                e.attr("type").unwrap_or("").starts_with("FUGR/FF")
            } else {
                true
            }
        });
        let Some(h) = hit else {
            continue;
        };
        let uri = h.attr("uri").unwrap_or("").to_string();
        let typ = h.attr("type").unwrap_or("").to_string();
        let desc = h.attr("description").map(str::to_string);
        let Ok(rel) = adt_rel_from_uri(&uri) else {
            continue;
        };

        // 读依赖源码并按对象类型做最小化裁剪
        let src_rel = format!("{}/source/main", rel.trim_end_matches('/'));
        let (api_text, truncated) = match adt
            .request_raw(
                axum::http::Method::GET,
                &src_rel,
                &[],
                None,
                None,
                "text/plain, */*",
                &[],
                None,
                None,
            )
            .await
        {
            Ok(sr) if (200..300).contains(&sr.status) => {
                let raw = String::from_utf8_lossy(&sr.body).replace("\r\n", "\n");
                if typ.starts_with("CLAS") {
                    strip_class_to_public_api(&raw, CONTEXT_DEP_MAX_LINES)
                } else if typ.starts_with("FUGR/FF") {
                    (extract_fm_header_signature(&raw), true)
                } else {
                    let lines: Vec<&str> = raw.lines().collect();
                    let take = lines.len().min(CONTEXT_DEP_MAX_LINES);
                    (
                        lines[..take].join("\n"),
                        lines.len() > CONTEXT_DEP_MAX_LINES,
                    )
                }
            }
            _ => (
                format!(
                    "* {} ({}){}",
                    dep_name,
                    typ,
                    desc.as_deref()
                        .map(|d| format!(" — {d}"))
                        .unwrap_or_default()
                ),
                false,
            ),
        };

        header_blocks.push(format!(
            "* === DEPENDENCY: {dep_name} ({typ}) ===\n{api_text}"
        ));
        deps_json.push(serde_json::json!({
            "name": dep_name,
            "typ": typ,
            "uri": uri,
            "description": desc,
            "truncated": truncated,
            "api": api_text,
        }));
    }

    let context_text = if header_blocks.is_empty() {
        source.clone()
    } else {
        format!(
            "{}\n\n* === TARGET: {} ({}) ===\n{}",
            header_blocks.join("\n\n"),
            name.trim().to_uppercase(),
            obj_type.api_name(),
            source
        )
    };

    Ok(serde_json::json!({
        "type": obj_type.api_name(),
        "name": name.trim().to_uppercase(),
        "dependencies_count": deps_json.len(),
        "dependencies": deps_json,
        "source": source,
        "context_text": context_text,
    }))
}

// ========================================================================
// 8. 跨对象 / 包源码搜索：POST /api/objects/grep（Phase 2.4）
// ========================================================================

const GREP_DEFAULT_MAX_OBJECTS: usize = 50;
const GREP_MAX_OBJECTS_CAP: usize = 200;
const GREP_DEFAULT_MAX_MATCHES: usize = 200;
const GREP_MAX_MATCHES_CAP: usize = 1000;
const GREP_CONCURRENCY: usize = 6;

#[derive(serde::Deserialize)]
pub struct GrepBody {
    /// 要搜索的文本片段（子串匹配）
    pattern: String,
    /// 是否区分大小写（默认 false）
    #[serde(default)]
    case_sensitive: bool,
    /// 按包枚举对象（纯 ADT quickSearch，支持 BTP 与 on-prem）
    #[serde(default)]
    package: Option<String>,
    /// 包内对象名过滤通配符（默认 "*"，如 "ZCL_*"）
    #[serde(default)]
    object_pattern: Option<String>,
    /// 显式指定的对象列表（可与 package 单独或联合使用）
    #[serde(default)]
    objects: Vec<BatchObjectItem>,
    /// 最多读取源码的对象数（默认 50，上限 200）
    #[serde(default)]
    max_objects: Option<usize>,
    /// 最多返回的匹配行数（默认 200，上限 1000）
    #[serde(default)]
    max_matches: Option<usize>,
    /// 每条匹配附带的上下文行数（默认 0，最大 5）
    #[serde(default)]
    context_lines: Option<usize>,
}

#[derive(Debug, Clone, Serialize)]
struct GrepMatch {
    typ: String,
    name: String,
    uri: String,
    line: usize,
    text: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    before: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    after: Vec<String>,
}

/// 哪些 ADT 对象类型拥有可读的 `/source/main` 文本源码。
fn adt_type_has_main_source(typ: &str) -> bool {
    matches!(
        typ,
        "CLAS/OC"
            | "INTF/OI"
            | "PROG/P"
            | "PROG/I"
            | "FUGR/FF"
            | "FUGR/F"
            | "DDLS/DF"
            | "TABL/DT"
            | "TABL/DS"
            | "STRU/DT"
            | "BDEF/BDO"
            | "SRVD/SRV"
            | "DCLS/DL"
    )
}

struct GrepTarget {
    typ: String,
    name: String,
    uri: String,
    rel_source: String,
}

fn grep_source_lines(
    source: &str,
    pattern: &str,
    case_sensitive: bool,
    context_lines: usize,
    target: &GrepTarget,
    limit: usize,
) -> Vec<GrepMatch> {
    let lines: Vec<&str> = source.lines().collect();
    let needle_lower = pattern.to_lowercase();
    let mut hits = Vec::new();
    for (idx, &line) in lines.iter().enumerate() {
        let matched = if case_sensitive {
            line.contains(pattern)
        } else {
            line.to_lowercase().contains(&needle_lower)
        };
        if matched {
            let before = if context_lines > 0 {
                let start = idx.saturating_sub(context_lines);
                lines[start..idx].iter().map(|s| (*s).to_string()).collect()
            } else {
                Vec::new()
            };
            let after = if context_lines > 0 {
                let end = (idx + 1 + context_lines).min(lines.len());
                lines[idx + 1..end]
                    .iter()
                    .map(|s| (*s).to_string())
                    .collect()
            } else {
                Vec::new()
            };
            hits.push(GrepMatch {
                typ: target.typ.clone(),
                name: target.name.clone(),
                uri: target.uri.clone(),
                line: idx + 1,
                text: line.to_string(),
                before,
                after,
            });
            if hits.len() >= limit {
                break;
            }
        }
    }
    hits
}

pub async fn objects_grep_handler(
    sap: Sap,
    axum::Json(body): axum::Json<GrepBody>,
) -> Result<axum::response::Response, RfcError> {
    let pattern = body.pattern.as_str();
    if pattern.is_empty() {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: "pattern 必填（不能为空字符串）".into(),
            key: "GREP_PATTERN_REQUIRED".into(),
        });
    }
    let pkg = body
        .package
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_uppercase);
    if pkg.is_none() && body.objects.is_empty() {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: "至少提供 package 或 objects 之一作为搜索范围".into(),
            key: "GREP_SCOPE_REQUIRED".into(),
        });
    }

    let max_objects = body
        .max_objects
        .unwrap_or(GREP_DEFAULT_MAX_OBJECTS)
        .clamp(1, GREP_MAX_OBJECTS_CAP);
    let max_matches = body
        .max_matches
        .unwrap_or(GREP_DEFAULT_MAX_MATCHES)
        .clamp(1, GREP_MAX_MATCHES_CAP);
    let ctx_lines = body.context_lines.unwrap_or(0).min(5);

    let sys = sap.arc();
    let adt = sys.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;

    let mut targets: Vec<GrepTarget> = Vec::new();
    let mut seen_uri = std::collections::HashSet::new();

    // ① 显式对象列表
    for item in &body.objects {
        if targets.len() >= max_objects {
            break;
        }
        let obj_type = ObjectType::parse(&item.r#type).ok_or_else(|| RfcError {
            code: -1,
            status: 400,
            message: format!("未知对象类型 {:?}", item.r#type),
            key: "OBJECT_TYPE_INVALID".into(),
        })?;
        if !obj_type.has_source() {
            continue;
        }
        let name = item.name.trim().to_uppercase();
        crate::server_objects::validate_object_name(&name)?;
        let group = crate::server_objects::resolve_group_if_needed(
            &sys,
            obj_type,
            &name,
            item.group.clone(),
        )
        .await?;
        let base = obj_type.base_rel(&name, &group);
        let uri = format!("{ADT_PREFIX}{base}");
        if seen_uri.insert(uri.clone()) {
            targets.push(GrepTarget {
                typ: obj_type.api_name().to_string(),
                name,
                uri,
                rel_source: format!("{base}/source/main"),
            });
        }
    }

    // ② 按包枚举（纯 ADT quickSearch，支持 packageName 参数，A4H 816 实证）
    let mut package_total_found = 0usize;
    if let Some(pkg_name) = &pkg {
        let obj_pat = body
            .object_pattern
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("*");
        let resp = adt
            .request_raw(
                axum::http::Method::GET,
                "repository/informationsystem/search",
                &[
                    ("operation", "quickSearch"),
                    ("query", obj_pat),
                    ("packageName", pkg_name.as_str()),
                    ("maxResults", &max_objects.to_string()),
                ],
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
            return Err(adt_err(resp.status, &xml, "枚举包内对象失败"));
        }
        for e in walk_xml(&xml)
            .into_iter()
            .filter(|e| e.name == "objectReference")
        {
            let typ = e.attr("type").unwrap_or("");
            let name = e.attr("name").unwrap_or("");
            let uri = e.attr("uri").unwrap_or("");
            if name.is_empty() || uri.is_empty() || !adt_type_has_main_source(typ) {
                continue;
            }
            package_total_found += 1;
            if targets.len() >= max_objects {
                break;
            }
            if let Ok(rel) = adt_rel_from_uri(uri) {
                if seen_uri.insert(uri.to_string()) {
                    targets.push(GrepTarget {
                        typ: typ.to_string(),
                        name: name.to_string(),
                        uri: uri.to_string(),
                        rel_source: format!("{}/source/main", rel.trim_end_matches('/')),
                    });
                }
            }
        }
    }

    // ③ 限并发拉源并检索（分批并发，避免压垮 SAP ICM）
    let mut all_matches: Vec<GrepMatch> = Vec::new();
    let mut matched_objects = 0usize;
    let mut searched_objects = 0usize;
    let mut errors: Vec<serde_json::Value> = Vec::new();
    let mut truncated = false;

    for chunk in targets.chunks(GREP_CONCURRENCY) {
        if all_matches.len() >= max_matches {
            truncated = true;
            break;
        }
        let mut futs = Vec::with_capacity(chunk.len());
        for t in chunk {
            let rel = t.rel_source.clone();
            futs.push(async move {
                adt.request_raw(
                    axum::http::Method::GET,
                    &rel,
                    &[],
                    None,
                    None,
                    "text/plain, */*",
                    &[],
                    None,
                    None,
                )
                .await
            });
        }
        let results = futures_join_all(futs).await;
        for (t, res) in chunk.iter().zip(results) {
            match res {
                Ok(r) if (200..300).contains(&r.status) => {
                    searched_objects += 1;
                    let src = String::from_utf8_lossy(&r.body).replace("\r\n", "\n");
                    let remain = max_matches.saturating_sub(all_matches.len());
                    if remain == 0 {
                        truncated = true;
                        break;
                    }
                    let hits = grep_source_lines(
                        &src,
                        pattern,
                        body.case_sensitive,
                        ctx_lines,
                        t,
                        remain + 1,
                    );
                    if !hits.is_empty() {
                        matched_objects += 1;
                    }
                    for h in hits {
                        if all_matches.len() >= max_matches {
                            truncated = true;
                            break;
                        }
                        all_matches.push(h);
                    }
                }
                Ok(r) => {
                    errors.push(serde_json::json!({
                        "name": t.name,
                        "typ": t.typ,
                        "status": r.status,
                    }));
                }
                Err(e) => {
                    errors.push(serde_json::json!({
                        "name": t.name,
                        "typ": t.typ,
                        "error": e.message,
                    }));
                }
            }
        }
    }

    let mut out = serde_json::json!({
        "pattern": pattern,
        "case_sensitive": body.case_sensitive,
        "package": pkg,
        "searched_objects": searched_objects,
        "matched_objects": matched_objects,
        "total_matches": all_matches.len(),
        "truncated": truncated || (package_total_found > max_objects),
        "matches": all_matches,
    });
    if !errors.is_empty() {
        out["errors"] = serde_json::Value::Array(errors);
    }
    Ok(axum::Json(out).into_response())
}

/// 零依赖小型并发 join（不引入 futures crate；按原顺序收集结果）。
async fn futures_join_all<F, T>(futs: Vec<F>) -> Vec<T>
where
    F: std::future::Future<Output = T>,
{
    // 使用 tokio::task::JoinSet 或简单顺序/并发？由于借用了 &AdtEndpoint（非 'static），
    // 用 tokio::pin! + 手动 poll 数组或固定小批 tokio::join! 均可；这里按 6 槽并发 poll，零新依赖。
    use std::pin::Pin;
    use std::task::{Context, Poll};

    struct JoinVec<F, T> {
        futs: Vec<Option<Pin<Box<F>>>>,
        out: Vec<Option<T>>,
    }
    impl<F, T> Unpin for JoinVec<F, T> {}
    impl<F, T> std::future::Future for JoinVec<F, T>
    where
        F: std::future::Future<Output = T>,
    {
        type Output = Vec<T>;
        fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
            let this = self.get_mut();
            let mut all_done = true;
            for (slot, res) in this.futs.iter_mut().zip(this.out.iter_mut()) {
                if let Some(f) = slot.as_mut() {
                    match f.as_mut().poll(cx) {
                        Poll::Ready(val) => {
                            *res = Some(val);
                            *slot = None;
                        }
                        Poll::Pending => {
                            all_done = false;
                        }
                    }
                }
            }
            if all_done {
                Poll::Ready(this.out.iter_mut().map(|o| o.take().unwrap()).collect())
            } else {
                Poll::Pending
            }
        }
    }

    let n = futs.len();
    JoinVec {
        futs: futs.into_iter().map(|f| Some(Box::pin(f))).collect(),
        out: (0..n).map(|_| None).collect(),
    }
    .await
}

// ========================================================================
// 单元测试（全部基于 A4H 816 真机抓包 fixture）
// ========================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adt_uri_guard_accepts_valid_and_rejects_escape() {
        assert_eq!(
            adt_rel_from_uri("/sap/bc/adt/oo/classes/cl_foo/includes/main/versions").unwrap(),
            "oo/classes/cl_foo/includes/main/versions"
        );
        assert!(adt_rel_from_uri("https://evil.example/sap/bc/adt/x").is_err());
        assert!(adt_rel_from_uri("//evil.example/sap/bc/adt/x").is_err());
        assert!(adt_rel_from_uri("/sap/bc/adt/../other").is_err());
        assert!(adt_rel_from_uri("/sap/bc/adt/x#frag").is_err());
        assert!(adt_rel_from_uri("/other/path").is_err());
    }

    #[test]
    fn build_usage_search_xml_preserves_payload_verbatim() {
        let scope = r#"<?xml version="1.0" encoding="utf-8"?><usagereferences:usageScopeResult localUsage="false" xmlns:usagereferences="http://www.sap.com/adt/ris/usageReferences"><usagereferences:payload>H4sIAAAAAA==</usagereferences:payload></usagereferences:usageScopeResult>"#;
        let req = build_usage_search_xml(scope);
        assert!(req.contains("<usagereferences:scope localUsage=\"false\""));
        assert!(req.contains("</usagereferences:scope>"));
        assert!(req.contains("<usagereferences:payload>H4sIAAAAAA==</usagereferences:payload>"));
        assert!(!req.contains("usageScopeResult"));
    }

    #[test]
    fn parse_usage_references_extracts_a4h_fixture() {
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<usagereferences:usageReferenceResult numberOfResults="2" resultDescription="[A4H] Where-Used List: CL_RUNTIME_ERROR" xmlns:usagereferences="http://www.sap.com/adt/ris/usageReferences">
  <usagereferences:referencedObjects>
    <usagereferences:referencedObject uri="/sap/bc/adt/ddic/tabletypes/snap_entries" parentUri="/sap/bc/adt/packages/sabp_rabax" usageInformation="gradeDirect,includeProductive">
      <usagereferences:adtObject adtcore:responsible="SAP" adtcore:name="SNAP_ENTRIES" adtcore:type="TTYP/DA" xmlns:adtcore="http://www.sap.com/adt/core">
        <adtcore:packageRef adtcore:uri="/sap/bc/adt/packages/sabp_rabax" adtcore:type="DEVC/K" adtcore:name="SABP_RABAX"/>
      </usagereferences:adtObject>
      <objectIdentifier>ABAPFullName;SNAP_ENTRIES</objectIdentifier>
    </usagereferences:referencedObject>
    <usagereferences:referencedObject uri="/sap/bc/adt/oo/classes/cl_foo/source/main#type=CLAS%2FOM" parentUri="/sap/bc/adt/oo/classes/cl_foo" usageInformation="gradeDirect">
      <usagereferences:adtObject adtcore:name="MY_METHOD" xmlns:adtcore="http://www.sap.com/adt/core">
        <adtcore:packageRef adtcore:name="ZPKG"/>
      </usagereferences:adtObject>
    </usagereferences:referencedObject>
  </usagereferences:referencedObjects>
</usagereferences:usageReferenceResult>"#;
        let (total, desc, refs) = parse_usage_references_xml(xml);
        assert_eq!(total, 2);
        assert_eq!(
            desc.as_deref(),
            Some("[A4H] Where-Used List: CL_RUNTIME_ERROR")
        );
        assert_eq!(refs.len(), 2);
        assert_eq!(refs[0].name, "SNAP_ENTRIES");
        assert_eq!(refs[0].typ.as_deref(), Some("TTYP/DA"));
        assert_eq!(refs[0].package.as_deref(), Some("SABP_RABAX"));
        assert_eq!(refs[0].responsible.as_deref(), Some("SAP"));
        assert_eq!(
            refs[0].identifier.as_deref(),
            Some("ABAPFullName;SNAP_ENTRIES")
        );
        assert_eq!(refs[1].name, "MY_METHOD");
        assert_eq!(refs[1].package.as_deref(), Some("ZPKG"));
    }

    #[test]
    fn parse_outline_preserves_nesting_and_lines() {
        let xml = r#"<abapsource:objectStructureElement adtcore:name="CL_RUNTIME_ERROR" visibility="public" final="true" adtcore:type="CLAS/OC" xmlns:adtcore="http://www.sap.com/adt/core" xmlns:abapsource="http://www.sap.com/adt/abapsource" xmlns:atom="http://www.w3.org/2005/Atom">
  <atom:link rel="http://www.sap.com/adt/relations/source/definitionIdentifier" href="./source/main#start=1,6;end=1,22"/>
  <atom:link rel="http://www.sap.com/adt/relations/source/definitionBlock" href="./source/main#start=1,0;end=1370,8"/>
  <atom:link rel="http://www.sap.com/adt/relations/source/implementationBlock" href="./source/main#start=1374,0;end=7175,8"/>
  <abapsource:objectStructureElement adtcore:type="CLAS/OM" adtcore:name="GET_TEXT" visibility="public">
    <atom:link rel="http://www.sap.com/adt/relations/source/definitionIdentifier" href="./source/main#start=50,12;end=50,20"/>
    <atom:link rel="http://www.sap.com/adt/relations/source/implementationIdentifier" href="./source/main#start=1400,9;end=1400,17"/>
  </abapsource:objectStructureElement>
</abapsource:objectStructureElement>"#;
        let root = parse_outline_xml(xml).unwrap();
        assert_eq!(root.name, "CL_RUNTIME_ERROR");
        assert_eq!(root.is_final, Some(true));
        assert_eq!(root.def_line, Some(1));
        assert_eq!(root.def_col, Some(6));
        assert_eq!(root.def_end_line, Some(1370));
        assert_eq!(root.impl_line, Some(1374));
        assert_eq!(root.impl_end_line, Some(7175));
        assert_eq!(root.children.len(), 1);
        assert_eq!(root.children[0].name, "GET_TEXT");
        assert_eq!(root.children[0].def_line, Some(50));
        assert_eq!(root.children[0].impl_line, Some(1400));
    }

    #[test]
    fn parse_hierarchy_handles_entries_and_empty_body() {
        let (o0, l0) = parse_hierarchy_xml("");
        assert!(o0.is_none() && l0.is_empty());

        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<hierarchy:info xmlns:hierarchy="http://www.sap.com/adt/core/hierarchy">
  <origin typeName="CX_SY_ZERODIVIDE" methodName=""/>
  <entries>
    <entry adtcore:uri="/sap/bc/adt/oo/classes/cx_sy_zerodivide/source/main#start=1,6" adtcore:type="CLAS/OC" adtcore:name="CX_SY_ZERODIVIDE" adtcore:description="Division by Zero" isFinal="true" xmlns:adtcore="http://www.sap.com/adt/core">
      <package_ref adtcore:name="S_ABAP_EXCEPTIONS"/>
    </entry>
    <entry adtcore:uri="/sap/bc/adt/oo/classes/cx_sy_arithmetic_error/source/main#start=1,6" adtcore:type="CLAS/OC" adtcore:name="CX_SY_ARITHMETIC_ERROR" adtcore:parentUri="/sap/bc/adt/oo/classes/cx_sy_zerodivide/source/main#start=1,6" isAbstract="true" xmlns:adtcore="http://www.sap.com/adt/core">
      <package_ref adtcore:name="S_ABAP_EXCEPTIONS"/>
    </entry>
  </entries>
</hierarchy:info>"#;
        let (orig, list) = parse_hierarchy_xml(xml);
        assert_eq!(orig.as_deref(), Some("CX_SY_ZERODIVIDE"));
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].is_final, Some(true));
        assert_eq!(list[0].package.as_deref(), Some("S_ABAP_EXCEPTIONS"));
        assert_eq!(list[1].name, "CX_SY_ARITHMETIC_ERROR");
        assert_eq!(list[1].is_abstract, Some(true));
    }

    #[test]
    fn pick_versions_href_prefers_main_or_requested_include() {
        let meta = r#"<class:abapClass xmlns:class="http://www.sap.com/adt/oo/classes" xmlns:atom="http://www.w3.org/2005/Atom">
  <atom:link href="includes/definitions/versions" rel="http://www.sap.com/adt/relations/versions"/>
  <atom:link href="includes/testclasses/versions" rel="http://www.sap.com/adt/relations/versions"/>
  <atom:link href="includes/main/versions" rel="http://www.sap.com/adt/relations/versions"/>
</class:abapClass>"#;
        assert_eq!(
            pick_versions_href(meta, None).as_deref(),
            Some("includes/main/versions")
        );
        assert_eq!(
            pick_versions_href(meta, Some("testclasses")).as_deref(),
            Some("includes/testclasses/versions")
        );
    }

    #[test]
    fn parse_versions_feed_extracts_entries() {
        let feed = r#"<?xml version="1.0" encoding="utf-8"?>
<atom:feed xmlns:atom="http://www.w3.org/2005/Atom">
  <atom:entry>
    <atom:author><atom:name>SAP</atom:name></atom:author>
    <atom:content type="text/plain" src="/sap/bc/adt/oo/classes/cl_runtime_error/includes/main/versions/19700101101123/00000/content"/>
    <atom:id>00000</atom:id>
    <atom:updated>2024-08-01T13:44:51Z</atom:updated>
  </atom:entry>
</atom:feed>"#;
        let list = parse_versions_feed_xml(feed);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, "00000");
        assert_eq!(list[0].author.as_deref(), Some("SAP"));
        assert_eq!(list[0].updated.as_deref(), Some("2024-08-01T13:44:51Z"));
        assert!(list[0].content_uri.ends_with("/00000/content"));
    }

    #[test]
    fn find_type_decl_pos_skips_header_comments() {
        let src = "* comment class foo\n\" inline\nCLASS zcl_demo DEFINITION PUBLIC.\nENDCLASS.\n";
        assert_eq!(find_type_decl_pos(src, "ZCL_DEMO"), (3, 6));
    }

    #[test]
    fn strip_class_to_public_api_drops_private_and_impl() {
        let src = "CLASS zcl_demo DEFINITION PUBLIC FINAL CREATE PUBLIC.\n\
  PUBLIC SECTION.\n\
    INTERFACES zif_demo.\n\
    METHODS run RETURNING VALUE(rv_ok) TYPE abap_bool.\n\
  PROTECTED SECTION.\n\
    DATA mv_prot TYPE i.\n\
  PRIVATE SECTION.\n\
    DATA mv_secret TYPE string.\n\
ENDCLASS.\n\
CLASS zcl_demo IMPLEMENTATION.\n\
  METHOD run.\n\
    rv_ok = abap_true.\n\
  ENDMETHOD.\n\
ENDCLASS.\n";
        let (stripped, trunc) = strip_class_to_public_api(src, 100);
        assert!(trunc);
        assert!(stripped.contains("METHODS run"));
        assert!(!stripped.contains("mv_secret"));
        assert!(!stripped.contains("METHOD run."));
        assert!(stripped.ends_with("ENDCLASS."));
    }

    #[test]
    fn scan_abap_dependencies_finds_custom_and_optional_standard() {
        let src = "* ignore zcl_comment\n\
CLASS zcl_mine DEFINITION INHERITING FROM zcl_base.\n\
  PUBLIC SECTION.\n\
    INTERFACES zif_api.\n\
    DATA mo_reg TYPE REF TO cl_abap_regex.\n\
    DATA ms_row TYPE zstr_item.\n\
ENDCLASS.\n\
CLASS zcl_mine IMPLEMENTATION.\n\
  METHOD foo.\n\
    zcl_util=>help( ).\n\
    DATA(lo) = NEW zcl_worker( ).\n\
    CALL FUNCTION 'Z_CALC_SUM'.\n\
  ENDMETHOD.\n\
ENDCLASS.";
        let custom = scan_abap_dependencies(src, "ZCL_MINE", false, 20);
        let names: Vec<&str> = custom.iter().map(|(n, _)| n.as_str()).collect();
        assert!(names.contains(&"ZCL_BASE"));
        assert!(names.contains(&"ZIF_API"));
        assert!(names.contains(&"ZSTR_ITEM"));
        assert!(names.contains(&"ZCL_UTIL"));
        assert!(names.contains(&"ZCL_WORKER"));
        assert!(names.contains(&"Z_CALC_SUM"));
        assert!(!names.contains(&"ZCL_MINE"));
        assert!(!names.contains(&"ZCL_COMMENT"));
        assert!(!names.contains(&"CL_ABAP_REGEX"));

        let with_std = scan_abap_dependencies(src, "ZCL_MINE", true, 20);
        assert!(with_std.iter().any(|(n, _)| n == "CL_ABAP_REGEX"));
    }

    #[test]
    fn grep_source_lines_matches_with_context_and_case_folding() {
        let src = "line 1\nCALL FUNCTION 'Z_FOO'.\nline 3\nwrite 'call function'.\nline 5";
        let target = GrepTarget {
            typ: "prog".into(),
            name: "ZTEST".into(),
            uri: "/u".into(),
            rel_source: String::new(),
        };
        let hits = grep_source_lines(src, "call function", false, 1, &target, 10);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].line, 2);
        assert_eq!(hits[0].before, vec!["line 1"]);
        assert_eq!(hits[0].after, vec!["line 3"]);
        assert_eq!(hits[1].line, 4);

        let cs = grep_source_lines(src, "CALL FUNCTION", true, 0, &target, 10);
        assert_eq!(cs.len(), 1);
        assert_eq!(cs[0].line, 2);
    }

    #[test]
    fn activation_order_puts_ddic_and_intf_before_class_and_prog() {
        assert!(activation_order(ObjectType::Table) < activation_order(ObjectType::CdsView));
        assert!(activation_order(ObjectType::CdsView) < activation_order(ObjectType::Interface));
        assert!(activation_order(ObjectType::Interface) < activation_order(ObjectType::Class));
        assert!(activation_order(ObjectType::Class) < activation_order(ObjectType::Program));
    }
}
