//! RAP 生成器 + 服务绑定详情/发布（v1.0.0 P9；对标 abap-adt-mcp rapGen* 与
//! ServiceBinding 工具）。
//!
//! 后端服务（abap-adt-api rapgenerator.ts + servicebinding 契约）：
//! - 生成器清单：`GET /sap/bc/adt/repository/generators?referencedObject=&
//!   fetchAllGenerators=true`（atom feed——MCP rapGenList 自行解析）
//! - 每生成器 base `/sap/bc/adt/businessservices/generators/{genId}`：
//!   `GET validation?referencedObject=&package=&checks=PACKAGE,REFERENCEDOBJECT,
//!   AUTHORIZATION`（初始校验）；`GET schema|content`（Accept
//!   `...repository.generator.{schema|content}.v1+json`）；`POST validation`
//!   （JSON content 校验）；`POST preview`（JSON → objectReferences XML）；
//!   `POST {base}?referencedObject=&corrNr=`（**后端生成**）
//! - **链式 run**（MCP rapGenRun 同款编排）：validate-initial → content →
//!   validate → preview（dry_run 停此）→ generate → 批激活 → 发布
//! - V4 发布：`POST /businessservices/odatav4/publishjobs`（SCGR
//!   objectReferences XML——复用 objects.rs 的 srvb publish 语义）
//! - V2 发布/下线：`POST /businessservices/odatav2/{publishjobs|unpublishjobs}?
//!   servicename=&serviceversion=`
//! - 绑定详情：binding uri（Accept v4/v2+xml）+ V4 详情
//!   `GET /businessservices/odatav4/{binding}?servicename=&serviceversion=
//!   {补零4位}` → serviceGroup/services/collections
//!
//! 能力门：`rap_generator` 集合（7.52 上缺席 → 干净降级）。read_only：
//! 全部阻断（生成/发布都是对象面写）。

use crate::adt_caps::require_cap;
use crate::error::RfcError;
use crate::systems::Sap;
use axum::extract::State as AxumState;
use serde::Deserialize;

pub fn router() -> axum::Router<crate::runtime::SharedState> {
    axum::Router::new()
        .route(
            "/api/rap/generators",
            axum::routing::get(generators_handler),
        )
        .route(
            "/api/rap/generators/{id}/validation",
            axum::routing::get(validation_handler).post(validation_post_handler),
        )
        .route(
            "/api/rap/generators/{id}/schema",
            axum::routing::get(schema_handler),
        )
        .route(
            "/api/rap/generators/{id}/content",
            axum::routing::get(content_handler),
        )
        .route(
            "/api/rap/generators/{id}/preview",
            axum::routing::post(preview_handler),
        )
        .route(
            "/api/rap/generators/{id}/generate",
            axum::routing::post(generate_handler),
        )
        .route("/api/rap/run", axum::routing::post(run_handler))
        .route(
            "/api/services/odatav2/publish",
            axum::routing::post(v2_publish_handler),
        )
        .route(
            "/api/services/odatav2/unpublish",
            axum::routing::post(v2_unpublish_handler),
        )
    // /api/objects/srvb/{name}/details 是参数形态路径，与 /api/objects/{*path}
    // 通配冲突（matchit）——已折叠进 server_objects 的对象 dispatcher
}

const GENERATORS_FEED: &str = "repository/generators";
const GEN_BASE: &str = "businessservices/generators";

fn ensure_writable(sap: &Sap) -> Result<(), RfcError> {
    if crate::settings::current().read_only || sap.read_only {
        return Err(RfcError {
            code: -1,
            status: 403,
            message: "read_only 系统不允许 RAP 生成/服务发布（对象面写）".into(),
            key: "READ_ONLY".into(),
        });
    }
    Ok(())
}

// ========================================================================
// GET /api/rap/generators?referenced_object=&all=
// ========================================================================

#[derive(Deserialize, Default)]
pub struct GeneratorsQuery {
    /// 引用对象 URL（CDS 视图等——过滤适用的生成器）
    #[serde(default)]
    pub referenced_object: Option<String>,
    #[serde(default)]
    pub all: Option<bool>,
}

pub(crate) async fn generators_handler(
    sap: Sap,
    axum::extract::Query(q): axum::extract::Query<GeneratorsQuery>,
) -> Result<axum::Json<serde_json::Value>, RfcError> {
    Ok(axum::Json(generators_list_for(&sap, q).await?))
}

async fn generators_list_for(sap: &Sap, q: GeneratorsQuery) -> Result<serde_json::Value, RfcError> {
    require_cap(sap, "rap_generator").await?;
    let mut qs: Vec<(&str, &str)> = Vec::new();
    let all = q.all.unwrap_or(q.referenced_object.is_none());
    if all {
        qs.push(("fetchAllGenerators", "true"));
    }
    let ref_up = q
        .referenced_object
        .as_deref()
        .map(str::trim)
        .map(str::to_string);
    if let Some(r) = &ref_up {
        qs.push(("referencedObject", r));
    }
    let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
    let resp = adt
        .request_raw(
            axum::http::Method::GET,
            GENERATORS_FEED,
            &qs,
            None,
            None,
            "application/atom+xml;type=feed",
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
            "读取生成器清单失败",
        ));
    }
    // feed 解析：entry 的 id/title + link hrefs（content/validation/preview/generator）
    let mut generators: Vec<serde_json::Value> = Vec::new();
    let mut cur: Option<serde_json::Map<String, serde_json::Value>> = None;
    for e in crate::objects::walk_xml(&xml) {
        match e.name.as_str() {
            "entry" => {
                if let Some(c) = cur.take() {
                    generators.push(serde_json::Value::Object(c));
                }
                cur = Some(serde_json::Map::new());
            }
            "id" if cur.is_some() && e.parent_is("entry") => {
                if let Some(c) = cur.as_mut() {
                    c.insert("id".into(), serde_json::json!(e.text));
                }
            }
            "title" if cur.is_some() && e.parent_is("entry") => {
                if let Some(c) = cur.as_mut() {
                    c.insert("title".into(), serde_json::json!(e.text));
                }
            }
            "link" if cur.is_some() && e.parent_is("entry") => {
                let rel = e.attr("rel").unwrap_or("").to_string();
                let href = e.attr("href").unwrap_or("").to_string();
                if let (Some(c), false) = (cur.as_mut(), href.is_empty()) {
                    // rel 长串取末段为短键（.../relations/generators/content → content）
                    let short = rel.rsplit('/').next().unwrap_or(&rel).to_string();
                    c.insert(format!("link_{short}"), serde_json::json!(href));
                }
            }
            _ => {}
        }
    }
    if let Some(c) = cur.take() {
        generators.push(serde_json::Value::Object(c));
    }
    Ok(serde_json::json!({
        "count": generators.len(),
        "generators": generators,
        "note": "取生成器 id（URL 末段）调 /api/rap/generators/{id}/... 系列端点；\
                 链式编排走 POST /api/rap/run",
    }))
}

// ========================================================================
// 生成器子操作公共件
// ========================================================================

#[derive(Deserialize, Default)]
pub struct GenOpQuery {
    #[serde(default)]
    pub referenced_object: Option<String>,
    #[serde(default)]
    pub package: Option<String>,
}

fn gen_id_from_path(id: &str) -> String {
    // id 可能是完整 URL（feed link）或末段——统一剥出末段
    id.trim().rsplit('/').next().unwrap_or(id).to_string()
}

/// 从 generators feed 解析该生成器的真实 ADT 基路径（link_generator）。
/// 真 A4H 核对（2026-12-23）：webapi-service 等生成器不在
/// businessservices/generators 下（其 feed link 指向 /sap/bc/adt/csn/...
/// 等）——硬编码 GEN_BASE 对它们一律 404。feed 拉不到/未命中时回退 GEN_BASE。
async fn resolve_generator_base(sap: &Sap, gen_id: &str) -> String {
    let gen = gen_id_from_path(gen_id);
    let q = GeneratorsQuery {
        referenced_object: None,
        all: Some(true),
    };
    if let Ok(v) = generators_list_for(sap, q).await {
        for g in v["generators"].as_array().unwrap_or(&Vec::new()) {
            if g["id"].as_str() == Some(gen.as_str()) {
                if let Some(href) = g["link_generator"].as_str() {
                    if let Ok(rel) = crate::navigate::adt_rel_from_uri(href) {
                        return rel;
                    }
                }
            }
        }
    }
    format!("{GEN_BASE}/{gen}")
}

async fn gen_get(
    sap: &Sap,
    gen_id: &str,
    sub: &str,
    qs: &[(&str, &str)],
    accept: &str,
    action: &str,
) -> Result<(u16, String), RfcError> {
    let base = resolve_generator_base(sap, gen_id).await;
    let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
    let resp = adt
        .request_raw(
            axum::http::Method::GET,
            &format!("{base}/{sub}"),
            qs,
            None,
            None,
            accept,
            &[],
            None,
            None,
        )
        .await?;
    let text = String::from_utf8_lossy(&resp.body).to_string();
    // 406 协商兜底（真 A4H 2026-12-23）：schema/content 的 Accept 是
    // 生成器特定的（webapi-service 要 serverd* 形而非通用 generator 形）——
    // 后端 406 报文点名它接受的类型，取来重试一次
    if resp.status == 406 {
        if let Some(alt) = accepted_content_type(&text) {
            let resp2 = adt
                .request_raw(
                    axum::http::Method::GET,
                    &format!("{base}/{sub}"),
                    qs,
                    None,
                    None,
                    &alt,
                    &[],
                    None,
                    None,
                )
                .await?;
            let text2 = String::from_utf8_lossy(&resp2.body).to_string();
            if (200..300).contains(&resp2.status) {
                return Ok((resp2.status, text2));
            }
            return Err(crate::explore::adt_err(resp2.status, &text2, action));
        }
    }
    if !(200..300).contains(&resp.status) {
        return Err(crate::explore::adt_err(resp.status, &text, action));
    }
    Ok((resp.status, text))
}

/// 从 ADT 406 报文提取 "Accepted content types: X" 的首个类型。
fn accepted_content_type(error_xml: &str) -> Option<String> {
    let marker = "Accepted content types:";
    let i = error_xml.find(marker)? + marker.len();
    let rest = &error_xml[i..];
    let end = rest.find('<').unwrap_or(rest.len());
    rest[..end].split(',').next()?.trim().to_string().into()
}

#[cfg(test)]
mod negotiate_tests {
    use super::*;
    #[test]
    fn accepted_content_type_parses_backend_hint() {
        let xml = r#"<message>not acceptable. Accepted content types: application/vnd.sap.adt.serverdschema.v1+xml</message>"#;
        assert_eq!(
            accepted_content_type(xml).as_deref(),
            Some("application/vnd.sap.adt.serverdschema.v1+xml")
        );
        assert_eq!(accepted_content_type("no hint"), None);
    }
}

async fn gen_post(
    sap: &Sap,
    gen_id: &str,
    sub: &str,
    qs: &[(&str, &str)],
    body: &str,
    accept: &str,
    action: &str,
) -> Result<String, RfcError> {
    let base = resolve_generator_base(sap, gen_id).await;
    let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
    let resp = adt
        .request_raw(
            axum::http::Method::POST,
            &format!("{base}/{sub}"),
            qs,
            Some(body.as_bytes()),
            // 上游 CT_CONTENT（真 A4H：application/json 被
            // ExceptionUnsupportedMediaType 拒，后端点名 serverdriven.content 形）
            Some("application/vnd.sap.adt.serverdriven.content.v1+json"),
            accept,
            &[],
            None,
            None,
        )
        .await?;
    let text = String::from_utf8_lossy(&resp.body).to_string();
    if !(200..300).contains(&resp.status) {
        return Err(crate::explore::adt_err(resp.status, &text, action));
    }
    Ok(text)
}

pub(crate) async fn validation_handler(
    sap: Sap,
    axum::extract::Path(id): axum::extract::Path<String>,
    axum::extract::Query(q): axum::extract::Query<GenOpQuery>,
) -> Result<axum::Json<serde_json::Value>, RfcError> {
    require_cap(&sap, "rap_generator").await?;
    let mut qs: Vec<(&str, &str)> = Vec::new();
    let ref_up = q.referenced_object.clone().unwrap_or_default();
    qs.push(("referencedObject", ref_up.as_str()));
    qs.push(("package", q.package.as_deref().unwrap_or("")));
    qs.push(("checks", "PACKAGE,REFERENCEDOBJECT,AUTHORIZATION"));
    let (_st, text) = gen_get(
        &sap,
        &id,
        "validation",
        &qs,
        // 真 A4H 核对（2026-12-23）：application/xml 被 406 拒——
        // 后端明确要求 validationMessages 形
        "application/vnd.sap.adt.validationMessages.v1+xml",
        "初始校验失败",
    )
    .await?;
    Ok(axum::Json(serde_json::json!({
        "generator": gen_id_from_path(&id),
        "validation": text.trim(),
    })))
}

pub(crate) async fn schema_handler(
    sap: Sap,
    axum::extract::Path(id): axum::extract::Path<String>,
    axum::extract::Query(q): axum::extract::Query<GenOpQuery>,
) -> Result<axum::Json<serde_json::Value>, RfcError> {
    require_cap(&sap, "rap_generator").await?;
    let ref_up = q.referenced_object.clone().unwrap_or_default();
    let qs = [
        ("referencedObject", ref_up.as_str()),
        ("package", q.package.as_deref().unwrap_or("")),
    ];
    let (_st, text) = gen_get(
        &sap,
        &id,
        "schema",
        &qs,
        "application/vnd.sap.adt.repository.generator.schema.v1+json",
        "读取生成器 schema 失败",
    )
    .await?;
    Ok(axum::Json(serde_json::json!({
        "generator": gen_id_from_path(&id),
        // schema 本身是 JSON——原样透传为结构化（解析失败给原文）
        "schema": serde_json::from_str::<serde_json::Value>(&text).unwrap_or(serde_json::json!(text)),
    })))
}

pub(crate) async fn content_handler(
    sap: Sap,
    axum::extract::Path(id): axum::extract::Path<String>,
    axum::extract::Query(q): axum::extract::Query<GenOpQuery>,
) -> Result<axum::Json<serde_json::Value>, RfcError> {
    require_cap(&sap, "rap_generator").await?;
    let ref_up = q.referenced_object.clone().unwrap_or_default();
    let qs = [
        ("referencedObject", ref_up.as_str()),
        ("package", q.package.as_deref().unwrap_or("")),
    ];
    let (_st, text) = gen_get(
        &sap,
        &id,
        "content",
        &qs,
        "application/vnd.sap.adt.repository.generator.content.v1+json",
        "读取生成器 content 失败",
    )
    .await?;
    Ok(axum::Json(serde_json::json!({
        "generator": gen_id_from_path(&id),
        "content": serde_json::from_str::<serde_json::Value>(&text).unwrap_or(serde_json::json!(text)),
        "hint": "改 content 后走 POST .../validation → preview → generate；\
                 链式一键走 POST /api/rap/run",
    })))
}

#[derive(Deserialize)]
pub struct GenContentBody {
    pub referenced_object: String,
    #[serde(default)]
    pub package: Option<String>,
    /// 生成器 content（JSON——get content 后修改的产物）
    #[serde(default)]
    pub content: Option<serde_json::Value>,
}

fn content_body_string(b: &GenContentBody) -> String {
    b.content
        .clone()
        .map(|v| v.to_string())
        .unwrap_or_else(|| "{}".to_string())
}

pub(crate) async fn validation_post_handler(
    AxumState(_state): AxumState<crate::runtime::SharedState>,
    sap: Sap,
    axum::extract::Path(id): axum::extract::Path<String>,
    body: axum::Json<GenContentBody>,
) -> Result<axum::Json<serde_json::Value>, RfcError> {
    require_cap(&sap, "rap_generator").await?;
    let body = body.0;
    let ref_up = body.referenced_object.clone();
    let qs = [
        ("referencedObject", ref_up.as_str()),
        ("package", body.package.as_deref().unwrap_or("")),
    ];
    let text = gen_post(
        &sap,
        &id,
        "validation",
        &qs,
        &content_body_string(&body),
        "application/vnd.sap.adt.repository.generator.validation.v1+xml",
        "content 校验失败",
    )
    .await?;
    Ok(axum::Json(serde_json::json!({
        "generator": gen_id_from_path(&id),
        "validation": text.trim(),
    })))
}

pub(crate) async fn preview_handler(
    AxumState(_state): AxumState<crate::runtime::SharedState>,
    sap: Sap,
    axum::extract::Path(id): axum::extract::Path<String>,
    body: axum::Json<GenContentBody>,
) -> Result<axum::Json<serde_json::Value>, RfcError> {
    require_cap(&sap, "rap_generator").await?;
    let body = body.0;
    let ref_up = body.referenced_object.clone();
    let qs = [
        ("referencedObject", ref_up.as_str()),
        ("package", body.package.as_deref().unwrap_or("")),
    ];
    let text = gen_post(
        &sap,
        &id,
        "preview",
        &qs,
        &content_body_string(&body),
        "application/vnd.sap.adt.repository.generator.preview.v1+xml",
        "生成预览失败",
    )
    .await?;
    Ok(axum::Json(serde_json::json!({
        "generator": gen_id_from_path(&id),
        "preview": text.trim(),
        "note": "preview 返回将生成的 objectReferences 清单——generate 前的最后一眼",
    })))
}

// ========================================================================
// POST /api/rap/generators/{id}/generate —— 后端生成
// ========================================================================

#[derive(Deserialize)]
pub struct GenerateBody {
    pub referenced_object: String,
    pub package: String,
    /// 传输请求（云租户必填）
    #[serde(default)]
    pub transport: Option<String>,
    #[serde(default)]
    pub content: Option<serde_json::Value>,
    /// 生成后批激活（默认 true——生成对象间有交叉引用，建议立即激活）
    #[serde(default = "default_true")]
    pub activate: bool,
}

fn default_true() -> bool {
    true
}

pub(crate) async fn generate_handler(
    sap: Sap,
    axum::extract::Path(id): axum::extract::Path<String>,
    body: axum::Json<GenerateBody>,
) -> Result<axum::Json<serde_json::Value>, RfcError> {
    Ok(axum::Json(
        generate_for(&sap, &gen_id_from_path(&id), body.0).await?,
    ))
}

async fn generate_for(
    sap: &Sap,
    gen: &str,
    b: GenerateBody,
) -> Result<serde_json::Value, RfcError> {
    require_cap(sap, "rap_generator").await?;
    ensure_writable(sap)?;
    let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
    let mut qs: Vec<(&str, &str)> = vec![
        ("referencedObject", b.referenced_object.as_str()),
        ("package", b.package.as_str()),
        ("corrNr", b.transport.as_deref().unwrap_or("")),
    ];
    qs.retain(|(_, v)| !v.is_empty());
    let base = resolve_generator_base(sap, gen).await;
    let resp = adt
        .request_raw(
            axum::http::Method::POST,
            &base,
            &qs,
            Some(
                b.content
                    .clone()
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "{}".to_string())
                    .as_bytes(),
            ),
            Some("application/json"),
            "application/xml",
            &[],
            None,
            None,
        )
        .await?;
    let text = String::from_utf8_lossy(&resp.body).to_string();
    if !(200..300).contains(&resp.status) {
        return Err(crate::explore::adt_err(resp.status, &text, "RAP 生成失败"));
    }
    // 响应 objectReferences → 生成对象清单；activate:true 时批激活
    let mut generated: Vec<serde_json::Value> = Vec::new();
    let mut refs: Vec<(String, String)> = Vec::new();
    for seg in crate::quickfix::split_elements(&text, "objectReference") {
        let uri = crate::quickfix::attr_of(
            &format!("<objectReference {seg}"),
            "objectReference",
            "adtcore:uri",
        )
        .unwrap_or_default();
        let name = crate::quickfix::attr_of(
            &format!("<objectReference {seg}"),
            "objectReference",
            "adtcore:name",
        )
        .unwrap_or_default();
        if !uri.is_empty() {
            refs.push((uri.clone(), name.clone()));
            generated.push(serde_json::json!({"uri": uri, "name": name}));
        }
    }
    let activation = if b.activate && !refs.is_empty() {
        let ref_list: Vec<(String, String)> =
            refs.iter().map(|(u, n)| (u.clone(), n.clone())).collect();
        match crate::objects::activate_objects_multi(adt, &ref_list).await {
            Ok(outcome) => serde_json::to_value(&outcome).unwrap_or(serde_json::json!({})),
            Err(e) => serde_json::json!({"error": e.message, "hint": "生成成功但激活失败——\
                     人工排查后走 POST /api/objects/activate"}),
        }
    } else {
        serde_json::Value::Null
    };
    Ok(serde_json::json!({
        "generator": gen,
        "package": b.package,
        "transport": b.transport,
        "generated_count": generated.len(),
        "generated": generated,
        "activation": activation,
        "next": "发布服务绑定：POST /api/objects/srvb/{name}/publish（V4）或 \
                 /api/services/odatav2/publish（V2）",
    }))
}

// ========================================================================
// POST /api/rap/run —— 链式编排（validate→content→validate→preview→generate）
// ========================================================================

#[derive(Deserialize)]
pub struct RapRunBody {
    pub referenced_object: String,
    pub package: String,
    #[serde(default)]
    pub transport: Option<String>,
    /// 生成器 id（缺省从 feed 取第一个适用的）
    #[serde(default)]
    pub generator: Option<String>,
    /// 已有 content（缺省取生成器默认 content）
    #[serde(default)]
    pub content: Option<serde_json::Value>,
    /// true = 到 preview 为止（零写入）
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default = "default_true")]
    pub activate: bool,
}

pub(crate) async fn run_handler(
    AxumState(_state): AxumState<crate::runtime::SharedState>,
    sap: Sap,
    body: axum::Json<RapRunBody>,
) -> Result<axum::Json<serde_json::Value>, RfcError> {
    require_cap(&sap, "rap_generator").await?;
    let b = body.0;
    let gen = match &b.generator {
        Some(g) => gen_id_from_path(g),
        None => {
            // feed 第一个条目的 id 末段
            let q = GeneratorsQuery {
                referenced_object: Some(b.referenced_object.clone()),
                all: None,
            };
            let handlers_resp = generators_list_for(&sap, q).await?;
            let first = handlers_resp["generators"]
                .as_array()
                .and_then(|a| a.first())
                .and_then(|g| g["id"].as_str())
                .map(gen_id_from_path)
                .ok_or_else(|| RfcError {
                    code: -1,
                    status: 404,
                    message: format!(
                        "对象 {} 没有可用的 RAP 生成器（feed 为空）",
                        b.referenced_object
                    ),
                    key: "RAP_GENERATOR_NOT_FOUND".into(),
                })?;
            first
        }
    };

    // ① content（没给就取默认）
    let content = match &b.content {
        Some(c) => c.clone(),
        None => {
            let ref_up = b.referenced_object.clone();
            let (_st, text) = gen_get(
                &sap,
                &gen,
                "content",
                &[
                    ("referencedObject", ref_up.as_str()),
                    ("package", b.package.as_str()),
                ],
                "application/vnd.sap.adt.repository.generator.content.v1+json",
                "读取默认 content 失败",
            )
            .await?;
            serde_json::from_str(&text).unwrap_or(serde_json::json!({}))
        }
    };
    let content_str = content.to_string();
    let ref_up = b.referenced_object.clone();
    let qs2 = [
        ("referencedObject", ref_up.as_str()),
        ("package", b.package.as_str()),
    ];

    // ② content 校验
    let validation = gen_post(
        &sap,
        &gen,
        "validation",
        &qs2,
        &content_str,
        "application/vnd.sap.adt.repository.generator.validation.v1+xml",
        "content 校验失败",
    )
    .await?;
    let has_error = validation.contains("severity=\"E\"") || validation.contains("ERROR");
    if has_error {
        return Ok(axum::Json(serde_json::json!({
            "generator": gen,
            "stage": "validation",
            "ok": false,
            "validation": validation.trim(),
            "note": "content 校验有错误——修 content 后重跑（或直接走分步端点排查）",
        })));
    }

    // ③ preview
    let preview = gen_post(
        &sap,
        &gen,
        "preview",
        &qs2,
        &content_str,
        "application/vnd.sap.adt.repository.generator.preview.v1+xml",
        "生成预览失败",
    )
    .await?;
    if b.dry_run {
        return Ok(axum::Json(serde_json::json!({
            "generator": gen,
            "stage": "preview",
            "dry_run": true,
            "validation": validation.trim(),
            "preview": preview.trim(),
        })));
    }

    // ④ generate（含激活）
    let gen_body = GenerateBody {
        referenced_object: b.referenced_object.clone(),
        package: b.package.clone(),
        transport: b.transport.clone(),
        content: Some(content),
        activate: b.activate,
    };
    let generated = generate_for(&sap, &gen, gen_body).await?;
    Ok(axum::Json(serde_json::json!({
        "generator": gen,
        "stage": "generated",
        "ok": true,
        "validation": validation.trim(),
        "generated": generated,
    })))
}

// generators_list_for / generate_for 即内部形态（run 编排直接复用）

// ========================================================================
// V2 发布/下线 + 绑定详情
// ========================================================================

#[derive(Deserialize)]
pub struct V2PublishBody {
    pub service_name: String,
    /// 4 位版本（0001）
    #[serde(default = "default_version")]
    pub service_version: String,
}

fn default_version() -> String {
    "0001".to_string()
}

fn pad_version(v: &str) -> String {
    format!("{:0>4}", v.trim())
}

pub(crate) async fn v2_publish_handler(
    AxumState(_state): AxumState<crate::runtime::SharedState>,
    sap: Sap,
    body: axum::Json<V2PublishBody>,
) -> Result<axum::Json<serde_json::Value>, RfcError> {
    require_cap(&sap, "rap_generator").await?;
    ensure_writable(&sap)?;
    let b = body.0;
    let name = b.service_name.trim().to_uppercase();
    if name.is_empty() {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: "service_name 必填".into(),
            key: "SERVICE_NAME_REQUIRED".into(),
        });
    }
    let version = pad_version(&b.service_version);
    let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
    let resp = adt
        .request_raw(
            axum::http::Method::POST,
            "businessservices/odatav2/publishjobs",
            &[
                ("servicename", name.as_str()),
                ("serviceversion", version.as_str()),
            ],
            None,
            None,
            "application/xml",
            &[],
            None,
            None,
        )
        .await?;
    let text = String::from_utf8_lossy(&resp.body).to_string();
    if !(200..300).contains(&resp.status) {
        return Err(crate::explore::adt_err(resp.status, &text, "V2 发布失败"));
    }
    Ok(axum::Json(serde_json::json!({
        "published": true,
        "service_name": name,
        "service_version": version,
        "response": text.trim(),
    })))
}

pub(crate) async fn v2_unpublish_handler(
    AxumState(_state): AxumState<crate::runtime::SharedState>,
    sap: Sap,
    body: axum::Json<V2PublishBody>,
) -> Result<axum::Json<serde_json::Value>, RfcError> {
    require_cap(&sap, "rap_generator").await?;
    ensure_writable(&sap)?;
    let b = body.0;
    let name = b.service_name.trim().to_uppercase();
    let version = pad_version(&b.service_version);
    let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
    let resp = adt
        .request_raw(
            axum::http::Method::POST,
            "businessservices/odatav2/unpublishjobs",
            &[
                ("servicename", name.as_str()),
                ("serviceversion", version.as_str()),
            ],
            None,
            None,
            "application/xml",
            &[],
            None,
            None,
        )
        .await?;
    let text = String::from_utf8_lossy(&resp.body).to_string();
    if !(200..300).contains(&resp.status) {
        return Err(crate::explore::adt_err(resp.status, &text, "V2 下线失败"));
    }
    Ok(axum::Json(serde_json::json!({
        "unpublished": true,
        "service_name": name,
        "service_version": version,
    })))
}

pub(crate) async fn binding_details_handler(
    sap: Sap,
    axum::extract::Path(name): axum::extract::Path<String>,
) -> Result<axum::Json<serde_json::Value>, RfcError> {
    require_cap(&sap, "rap_generator").await?;
    let name = name.trim().to_uppercase();
    let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
    let base = crate::objects::ObjectType::Srvb.base_rel(&name.to_lowercase(), "");
    // binding 主文档（Accept v4 优先 v2）
    let resp = adt
        .request_raw(
            axum::http::Method::GET,
            &base,
            &[],
            None,
            None,
            "application/vnd.sap.adt.businessservices.servicebinding.v4+xml,application/vnd.sap.adt.businessservices.servicebinding.v2+xml",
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
            "读取服务绑定失败",
        ));
    }
    // V4 详情（有 service name/version 时）：serviceGroup/services/collections
    let mut v4: serde_json::Value = serde_json::Value::Null;
    let svc_name = crate::quickfix::attr_of(&xml, "servicebinding", "servicename")
        .or_else(|| crate::quickfix::child_text(&xml, "serviceName").into())
        .unwrap_or_default();
    if !svc_name.is_empty() {
        let version = pad_version(
            &crate::quickfix::attr_of(&xml, "servicebinding", "serviceversion")
                .or_else(|| crate::quickfix::child_text(&xml, "serviceVersion").into())
                .unwrap_or_else(|| "0001".to_string()),
        );
        let detail_rel = format!(
            "businessservices/odatav4/{}/~?servicename={}&serviceversion={}",
            name, svc_name, version
        );
        if let Ok(resp) = adt
            .request_raw(
                axum::http::Method::GET,
                &detail_rel,
                &[],
                None,
                None,
                "application/vnd.sap.adt.businessservices.odatav4.v2+xml",
                &[],
                None,
                None,
            )
            .await
        {
            if (200..300).contains(&resp.status) {
                v4 = serde_json::json!(String::from_utf8_lossy(&resp.body).trim());
            }
        }
    }
    Ok(axum::Json(serde_json::json!({
        "name": name,
        "binding": xml.trim(),
        "v4_detail": v4,
        "note": "binding 原文透传（V4/V2 形态跨版本差异大）；publish 走 \
                 POST /api/objects/srvb/{name}/publish（V4）或 \
                 /api/services/odatav2/publish（V2）",
    })))
}
