//! SAT 运行时跟踪（v1.0.0 P6；对标 abap-adt-mcp traces 工具组 9 件）。
//!
//! 后端基路径 `/sap/bc/adt/runtime/traces/abaptraces`（abap-adt-api
//! traces.ts/tracetypes.ts 契约逐字核对）。语义：**测量配置即启动**——创建
//! trace request（SAT 测量请求：user/client/processType+objectType，受
//! maximalExecutions 与 expires 约束，绑定 parametersId 细节参数）后，被测
//! 用户执行代码即产生 trace 文件，随后 hitlist/dbAccesses/statements 三视角
//! 分析。无显式 start/stop 调用。
//!
//! 守卫（上游 MCP 同款）：
//! - **processType→objectType 兼容矩阵**（HTTP→URL；DIALOG→TRANSACTION,REPORT；
//!   BATCH→REPORT；RFC→FUNCTION_MODULE；ANY→全部；SHARED_OBJECTS_AREA→同）
//! - **traceUser 拒绝占位用户** SSO|SSO2|OAUTH|BROWSER（这些是网关通道名，
//!   不是可测量用户）
//! - id 归一化：不带 /sap/bc/adt 前缀的 id 补全基路径
//! - parameters 默认值（allProceduralUnits/sqlTrace/allDbEvents/aggregate/
//!   withRfcTracing=true，maxSizeForTraceFile=30720KB，maxTimeForTracing=1800s）
//! - statements 的 `@_count` 科学计数串（"1.2E5"）展开；dbAccesses 的空
//!   `tables` 元素 → []
//!
//! read_only：读类（列表/hitlist/dbAccesses/statements）放行；配置与删除阻断。
//! 能力门：`traces` 集合。

use crate::adt_caps::require_cap;
use crate::error::RfcError;
use crate::systems::Sap;
use axum::extract::State as AxumState;
use serde::Deserialize;

const BASE: &str = "runtime/traces/abaptraces";
const AGG_CALLTREE_ACCEPT: &str =
    "application/vnd.sap.adt.runtime.traces.abaptraces.aggcalltree+xml, application/xml";

pub fn router() -> axum::Router<crate::runtime::SharedState> {
    axum::Router::new()
        .route("/api/traces", axum::routing::get(list_handler))
        .route(
            "/api/traces/requests",
            axum::routing::get(requests_handler).post(create_request_handler),
        )
        .route(
            "/api/traces/parameters",
            axum::routing::post(parameters_handler),
        )
        .route(
            "/api/traces/requests/{id}",
            axum::routing::delete(delete_request_handler),
        )
        // 注意：axum 通配段 {*id} 只能做路径末段——分析面用单段 {id}
        // （SAP trace id 含空格由 %20 承载，不含斜杠；AGENTS.md 已注明编码形态）
        .route(
            "/api/traces/{id}/hitlist",
            axum::routing::get(hitlist_handler),
        )
        .route(
            "/api/traces/{id}/dbaccesses",
            axum::routing::get(dbaccesses_handler),
        )
        .route(
            "/api/traces/{id}/statements",
            axum::routing::get(statements_handler),
        )
        .route(
            "/api/traces/{id}",
            axum::routing::delete(delete_trace_handler),
        )
}

// ========================================================================
// id 归一化
// ========================================================================

/// id 不带 ADT 前缀时补基路径（requests=true → .../requests/ 分支）。
pub(crate) fn normalize_id(id: &str, requests: bool) -> String {
    if id.starts_with("/sap/bc/adt/") {
        return id.to_string();
    }
    let trimmed = id.trim_start_matches('/');
    if requests {
        format!("/sap/bc/adt/{BASE}/requests/{trimmed}")
    } else {
        format!("/sap/bc/adt/{BASE}/{trimmed}")
    }
}

// ========================================================================
// processType/objectType 守卫矩阵
// ========================================================================

const PROCESS_TYPES: [&str; 6] = [
    "ANY",
    "HTTP",
    "DIALOG",
    "BATCH",
    "RFC",
    "SHARED_OBJECTS_AREA",
];
const OBJECT_TYPES: [&str; 6] = [
    "ANY",
    "URL",
    "TRANSACTION",
    "REPORT",
    "FUNCTION_MODULE",
    "SHARED_OBJECTS_AREA",
];

fn allowed_object_types(pt: &str) -> Option<&'static [&'static str]> {
    match pt {
        "ANY" => Some(&[
            "FUNCTION_MODULE",
            "URL",
            "TRANSACTION",
            "REPORT",
            "SHARED_OBJECTS_AREA",
            "ANY",
        ]),
        "HTTP" => Some(&["URL"]),
        "DIALOG" => Some(&["TRANSACTION", "REPORT"]),
        "BATCH" => Some(&["REPORT"]),
        "RFC" => Some(&["FUNCTION_MODULE"]),
        "SHARED_OBJECTS_AREA" => Some(&["SHARED_OBJECTS_AREA"]),
        _ => None,
    }
}

// ========================================================================
// GET /api/traces?user= —— trace 文件列表
// ========================================================================

#[derive(Deserialize, Default)]
pub struct TraceListQuery {
    #[serde(default)]
    pub user: Option<String>,
}

pub(crate) async fn list_handler(
    sap: Sap,
    axum::extract::Query(q): axum::extract::Query<TraceListQuery>,
) -> Result<axum::Json<serde_json::Value>, RfcError> {
    require_cap(&sap, "traces").await?;
    let mut qs: Vec<(&str, &str)> = Vec::new();
    let user_up = q
        .user
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(str::to_uppercase);
    if let Some(uu) = &user_up {
        qs.push(("user", uu));
    }
    let entries = fetch_feed_entries(&sap, BASE, &qs, "trace 文件列表").await?;
    let traces: Vec<serde_json::Value> = entries
        .iter()
        .map(|e| {
            let mut v = entry_json(e);
            if let Some(xd) = &e.extended {
                for k in [
                    "host",
                    "size",
                    "runtime",
                    "runtimeABAP",
                    "runtimeSystem",
                    "runtimeDatabase",
                    "expiration",
                    "system",
                    "client",
                    "isAggregated",
                    "aggregationKind",
                    "objectName",
                ] {
                    if let Some(val) = xd.attrs.get(k) {
                        v[k] = serde_json::json!(val);
                    }
                }
                if let Some(st) = &xd.state {
                    v["state"] = serde_json::json!({"value": st.0, "text": st.1});
                }
            }
            v
        })
        .collect();
    Ok(axum::Json(serde_json::json!({
        "count": traces.len(),
        "traces": traces,
        "state_legend": {"A": "Active", "R": "ReadOnly", "E": "Error", "S": "SizeLim", "T": "TimeLim", "C": "CloseError"},
        "note": "取 traceId（id 字段末段）调 /api/traces/{id}/hitlist|dbaccesses|statements",
    })))
}

// ========================================================================
// GET /api/traces/requests?user= —— 测量配置列表
// ========================================================================

pub(crate) async fn requests_handler(
    sap: Sap,
    axum::extract::Query(q): axum::extract::Query<TraceListQuery>,
) -> Result<axum::Json<serde_json::Value>, RfcError> {
    require_cap(&sap, "traces").await?;
    let mut qs: Vec<(&str, &str)> = Vec::new();
    let user_up = q
        .user
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(str::to_uppercase);
    if let Some(uu) = &user_up {
        qs.push(("user", uu));
    }
    let entries =
        fetch_feed_entries(&sap, &format!("{BASE}/requests"), &qs, "测量配置列表").await?;
    let requests: Vec<serde_json::Value> = entries
        .iter()
        .map(|e| {
            let mut v = entry_json(e);
            if let Some(xd) = &e.extended {
                for k in ["requestIndex", "description", "expires", "isAggregated"] {
                    if let Some(val) = xd.attrs.get(k) {
                        v[k] = serde_json::json!(val);
                    }
                }
                v["process_type"] =
                    serde_json::json!(xd.child_attr("processType", "processTypeId"));
                v["object_type"] = serde_json::json!(xd.child_attr("object", "objectTypeId"));
                v["executions_max"] = serde_json::json!(xd.child_attr("executions", "maximal"));
                v["executions_done"] = serde_json::json!(xd.child_attr("executions", "completed"));
            }
            v
        })
        .collect();
    Ok(axum::Json(serde_json::json!({
        "count": requests.len(),
        "requests": requests,
        "note": "配置即启动：创建后被测用户执行即产生 trace 文件；删除用 DELETE .../requests/{id}",
    })))
}

// ========================================================================
// POST /api/traces/parameters —— 测量细节参数（→ parametersId）
// ========================================================================

#[derive(Deserialize, serde::Serialize)]
pub struct TraceParameters {
    #[serde(default)]
    pub all_misc_abap_statements: Option<bool>,
    #[serde(default = "default_true")]
    pub all_procedural_units: bool,
    #[serde(default)]
    pub all_internal_table_events: Option<bool>,
    #[serde(default)]
    pub all_dynpro_events: Option<bool>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default = "default_true")]
    pub aggregate: bool,
    #[serde(default)]
    pub explicit_on_off: bool,
    #[serde(default = "default_true")]
    pub with_rfc_tracing: bool,
    #[serde(default)]
    pub all_system_kernel_events: Option<bool>,
    #[serde(default = "default_true")]
    pub sql_trace: bool,
    #[serde(default = "default_true")]
    pub all_db_events: bool,
    /// KB（默认 30720 = 30MB）
    #[serde(default = "default_max_size")]
    pub max_size_for_trace_file: u64,
    /// 秒（默认 1800 = 30min）
    #[serde(default = "default_max_time")]
    pub max_time_for_tracing: u64,
}

fn default_true() -> bool {
    true
}
fn default_max_size() -> u64 {
    30720
}
fn default_max_time() -> u64 {
    1800
}

/// trc:parameters 请求体（纯函数——单测锁定 13 子元素顺序）。
fn parameters_xml(b: &TraceParameters) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
<trc:parameters xmlns:trc=\"http://www.sap.com/adt/runtime/traces/abaptraces\">\
<trc:allMiscAbapStatements value=\"{}\"/>\
<trc:allProceduralUnits value=\"{}\"/>\
<trc:allInternalTableEvents value=\"{}\"/>\
<trc:allDynproEvents value=\"{}\"/>\
<trc:description value=\"{}\"/>\
<trc:aggregate value=\"{}\"/>\
<trc:explicitOnOff value=\"{}\"/>\
<trc:withRfcTracing value=\"{}\"/>\
<trc:allSystemKernelEvents value=\"{}\"/>\
<trc:sqlTrace value=\"{}\"/>\
<trc:allDbEvents value=\"{}\"/>\
<trc:maxSizeForTraceFile value=\"{}\"/>\
<trc:maxTimeForTracing value=\"{}\"/>\
</trc:parameters>",
        b.all_misc_abap_statements.unwrap_or(false),
        b.all_procedural_units,
        b.all_internal_table_events.unwrap_or(false),
        b.all_dynpro_events.unwrap_or(false),
        xml_attr_escape(b.description.as_deref().unwrap_or("")),
        b.aggregate,
        b.explicit_on_off,
        b.with_rfc_tracing,
        b.all_system_kernel_events.unwrap_or(false),
        b.sql_trace,
        b.all_db_events,
        b.max_size_for_trace_file,
        b.max_time_for_tracing,
    )
}

pub(crate) async fn parameters_handler(
    AxumState(_state): AxumState<crate::runtime::SharedState>,
    sap: Sap,
    body: axum::Json<TraceParameters>,
) -> Result<axum::Json<serde_json::Value>, RfcError> {
    require_cap(&sap, "traces").await?;
    ensure_writable(&sap)?;
    let b = body.0;
    // 13 个子元素按序（上游 trc:parameters 模板逐字）
    let xml = parameters_xml(&b);
    let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
    let resp = adt
        .request_raw(
            axum::http::Method::POST,
            &format!("{BASE}/parameters"),
            &[],
            Some(xml.as_bytes()),
            Some("application/xml"),
            "application/xml",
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
            "设置测量参数失败",
        ));
    }
    // Location 头 = parametersId（缺失 → 上游抛 "trace configuration not set"）
    let parameters_id = resp.location.as_ref().ok_or_else(|| RfcError {
        code: -1,
        status: 502,
        message: "ADT 未返回 parametersId（Location 头缺失）——trace 配置未生效".into(),
        key: "TRACE_PARAMETERS_NOT_SET".into(),
    })?;
    Ok(axum::Json(serde_json::json!({
        "parameters_id": parameters_id,
        "params": serde_json::to_value(&b).unwrap_or_default(),
        "hint": "parameters_id 传给 POST /api/traces/requests 的 parameters_id",
    })))
}

// ========================================================================
// POST /api/traces/requests —— 创建测量配置（qs-only，无 body）
// ========================================================================

#[derive(Deserialize)]
pub struct TraceRequestBody {
    /// 服务器（默认 * 全部）
    #[serde(default)]
    pub server: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    /// 被测用户（拒绝 SSO|SSO2|OAUTH|BROWSER 占位名）
    pub trace_user: String,
    /// 被测 client（缺省当前）
    #[serde(default)]
    pub trace_client: Option<String>,
    /// ANY|HTTP|DIALOG|BATCH|RFC|SHARED_OBJECTS_AREA
    pub process_type: String,
    /// 见守卫矩阵
    pub object_type: String,
    /// 过期时刻 ISO 8601（缺省 +1h）
    #[serde(default)]
    pub expires: Option<String>,
    /// 最大执行次数（默认 1）
    #[serde(default)]
    pub maximal_executions: Option<u64>,
    /// POST /api/traces/parameters 的返回值（必填）
    pub parameters_id: String,
}

pub(crate) async fn create_request_handler(
    AxumState(_state): AxumState<crate::runtime::SharedState>,
    sap: Sap,
    body: axum::Json<TraceRequestBody>,
) -> Result<axum::Json<serde_json::Value>, RfcError> {
    require_cap(&sap, "traces").await?;
    ensure_writable(&sap)?;
    let b = body.0;
    let pt = b.process_type.trim().to_uppercase();
    let ot = b.object_type.trim().to_uppercase();
    if !PROCESS_TYPES.contains(&pt.as_str()) {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: format!("process_type 须为 {PROCESS_TYPES:?}，收到 {pt:?}"),
            key: "TRACE_PROCESS_TYPE_INVALID".into(),
        });
    }
    if !OBJECT_TYPES.contains(&ot.as_str()) {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: format!("object_type 须为 {OBJECT_TYPES:?}，收到 {ot:?}"),
            key: "TRACE_OBJECT_TYPE_INVALID".into(),
        });
    }
    // 守卫矩阵
    let allowed = allowed_object_types(&pt).unwrap_or(&[]);
    if !allowed.contains(&ot.as_str()) {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: format!("processType={pt} 不允许 objectType={ot}（允许: {allowed:?}）"),
            key: "TRACE_TYPE_MATRIX_MISMATCH".into(),
        });
    }
    // 占位用户守卫
    let trace_user = b.trace_user.trim().to_uppercase();
    if matches!(trace_user.as_str(), "SSO" | "SSO2" | "OAUTH" | "BROWSER") {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: format!(
                "trace_user {trace_user:?} 是网关认证通道占位名，不是可测量的 SAP 用户"
            ),
            key: "TRACE_USER_PLACEHOLDER".into(),
        });
    }
    if b.parameters_id.trim().is_empty() {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: "parameters_id 必填——先 POST /api/traces/parameters".into(),
            key: "TRACE_PARAMETERS_ID_REQUIRED".into(),
        });
    }
    let expires = b.expires.clone().unwrap_or_else(|| {
        crate::logpoints::iso8601(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0)
                + 3600,
        )
    });
    let executions = b.maximal_executions.unwrap_or(1);
    let process_uri = format!("http://www.sap.com/adt/runtime/traces/processtypes/{pt}");
    let object_uri = format!("http://www.sap.com/adt/runtime/traces/objecttypes/{ot}");
    // parametersId 归一化（不带前缀补全）
    let pid = normalize_parameters_id(&b.parameters_id);
    // 借用底稿 String（此前 .leak() 每请求泄漏一次；qs 在 send 完成前有效即可）
    let executions_str = executions.to_string();

    let qs: Vec<(&str, &str)> = vec![
        ("server", b.server.as_deref().unwrap_or("*")),
        ("description", b.description.as_deref().unwrap_or("")),
        ("traceUser", &trace_user),
        ("traceClient", b.trace_client.as_deref().unwrap_or("")),
        ("processType", process_uri.as_str()),
        ("objectType", object_uri.as_str()),
        ("expires", &expires),
        ("maximalExecutions", executions_str.as_str()),
        ("parametersId", pid.as_str()),
    ];

    let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
    let resp = adt
        .request_raw(
            axum::http::Method::POST,
            &format!("{BASE}/requests"),
            &qs,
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
        return Err(crate::explore::adt_err(
            resp.status,
            &text,
            "创建测量配置失败",
        ));
    }
    Ok(axum::Json(serde_json::json!({
        "armed": true,
        "trace_user": trace_user,
        "process_type": pt,
        "object_type": ot,
        "expires": expires,
        "maximal_executions": executions,
        "parameters_id": pid,
        "note": "测量已武装：被测用户执行匹配 processType/objectType 的代码即产生 \
                 trace 文件（GET /api/traces?user= 查看）；maximalExecutions 用尽或 \
                 expires 到期自动失效",
    })))
}

fn normalize_parameters_id(id: &str) -> String {
    if id.starts_with("/sap/bc/adt/") {
        id.to_string()
    } else {
        format!(
            "/sap/bc/adt/{BASE}/parameters/{}",
            id.trim_start_matches('/')
        )
    }
}

// ========================================================================
// DELETE：配置 / trace 文件
// ========================================================================

pub(crate) async fn delete_request_handler(
    sap: Sap,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Result<axum::Json<serde_json::Value>, RfcError> {
    require_cap(&sap, "traces").await?;
    ensure_writable(&sap)?;
    delete_common(&sap, &normalize_id(&id, true)).await
}

pub(crate) async fn delete_trace_handler(
    sap: Sap,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Result<axum::Json<serde_json::Value>, RfcError> {
    require_cap(&sap, "traces").await?;
    ensure_writable(&sap)?;
    delete_common(&sap, &normalize_id(&id, false)).await
}

async fn delete_common(
    sap: &Sap,
    full_id: &str,
) -> Result<axum::Json<serde_json::Value>, RfcError> {
    let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
    let rel = crate::navigate::adt_rel_from_uri(full_id)?;
    let resp = adt
        .request_raw(
            axum::http::Method::DELETE,
            &rel,
            &[],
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
        return Err(crate::explore::adt_err(resp.status, &text, "删除失败"));
    }
    Ok(axum::Json(
        serde_json::json!({"deleted": true, "id": full_id}),
    ))
}

// ========================================================================
// 三视角分析：hitlist / dbaccesses / statements
// ========================================================================

#[derive(Deserialize, Default)]
pub struct AnalysisQuery {
    #[serde(default)]
    pub with_system_events: Option<bool>,
    /// statements 钻取：statement id
    #[serde(default)]
    pub id: Option<u64>,
    #[serde(default)]
    pub with_details: Option<bool>,
    /// 自动下钻阈值
    #[serde(default)]
    pub auto_drill_down_threshold: Option<u64>,
}

fn trace_rel(id: &str, suffix: &str) -> Result<String, RfcError> {
    let full = normalize_id(id, false);
    crate::navigate::adt_rel_from_uri(&format!("{full}/{suffix}"))
}

pub(crate) async fn hitlist_handler(
    sap: Sap,
    axum::extract::Path(id): axum::extract::Path<String>,
    axum::extract::Query(q): axum::extract::Query<AnalysisQuery>,
) -> Result<axum::Json<serde_json::Value>, RfcError> {
    require_cap(&sap, "traces").await?;
    let rel = trace_rel(&id, "hitlist")?;
    let mut qs: Vec<(&str, &str)> = Vec::new();
    if let Some(true) = q.with_system_events {
        qs.push(("withSystemEvents", "true"));
    }
    let xml = fetch_text(&sap, &rel, &qs, "*/*", "读取 hitlist 失败").await?;
    // 真 A4H 文档全元素带 trc: 前缀——解析按本地名，先归一化
    let xml = crate::quickfix::strip_ns(&xml);
    let entries = parse_tagged_entries(
        &xml,
        "entry",
        &[
            "calledProgram",
            "callingProgram",
            "grossTime",
            "traceEventNetTime",
            "proceduralNetTime",
        ],
    );
    Ok(axum::Json(serde_json::json!({
        "id": normalize_id(&id, false),
        "count": entries.len(),
        "entries": entries,
        "note": "entry attrs: index/hitCount/recursionDepth/description + grossTime(time,percentage)",
    })))
}

pub(crate) async fn dbaccesses_handler(
    sap: Sap,
    axum::extract::Path(id): axum::extract::Path<String>,
    axum::extract::Query(q): axum::extract::Query<AnalysisQuery>,
) -> Result<axum::Json<serde_json::Value>, RfcError> {
    require_cap(&sap, "traces").await?;
    let rel = trace_rel(&id, "dbAccesses")?;
    let mut qs: Vec<(&str, &str)> = Vec::new();
    if let Some(true) = q.with_system_events {
        qs.push(("withSystemEvents", "true"));
    }
    let xml = fetch_text(&sap, &rel, &qs, "*/*", "读取 DB 访问失败").await?;
    let xml = crate::quickfix::strip_ns(&xml);
    let accesses = parse_tagged_entries(&xml, "dbAccess", &["accessTime", "callingProgram"]);
    // tables 可能为空元素 → []（上游契约注释）
    let tables = parse_tagged_entries(&xml, "table", &[]);
    let total_db_time =
        crate::quickfix::attr_of(&xml, "dbAccesses", "totalDbTime").unwrap_or_default();
    Ok(axum::Json(serde_json::json!({
        "id": normalize_id(&id, false),
        "total_db_time": total_db_time,
        "access_count": accesses.len(),
        "dbAccesses": accesses,
        "tables": tables,
        "table_count": tables.len(),
    })))
}

pub(crate) async fn statements_handler(
    sap: Sap,
    axum::extract::Path(id): axum::extract::Path<String>,
    axum::extract::Query(q): axum::extract::Query<AnalysisQuery>,
) -> Result<axum::Json<serde_json::Value>, RfcError> {
    require_cap(&sap, "traces").await?;
    let rel = trace_rel(&id, "statements")?;
    let mut qs: Vec<(&str, &str)> = Vec::new();
    // 借用底稿（此前 .leak() 每请求泄漏——钻取是循环调用场景，线性增长）
    let id_str = q.id.map(|i| i.to_string());
    let thr_str = q.auto_drill_down_threshold.map(|t| t.to_string());
    if let Some(i) = &id_str {
        qs.push(("id", i.as_str()));
    }
    if let Some(true) = q.with_details {
        qs.push(("withDetails", "true"));
    }
    if let Some(t) = &thr_str {
        qs.push(("autoDrillDownThreshold", t.as_str()));
    }
    let xml = fetch_text(&sap, &rel, &qs, AGG_CALLTREE_ACCEPT, "读取语句聚合树失败").await?;
    let xml = crate::quickfix::strip_ns(&xml);
    let mut statements = parse_tagged_entries(&xml, "statement", &["callingProgram"]);
    // @_count 科学计数串展开（hitCount/count 等）
    for v in statements.iter_mut() {
        for k in ["hitCount", "count", "subnodeCount", "directSubnodeCount"] {
            if let Some(raw) = v.get(k).and_then(|x| x.as_str()).map(str::to_string) {
                if let Some(n) = expand_count(&raw) {
                    v[k] = serde_json::json!(n);
                }
            }
        }
    }
    let total = crate::quickfix::attr_of(&xml, "statements", "count")
        .and_then(|c| expand_count(&c))
        .map(serde_json::Value::from)
        .unwrap_or(serde_json::json!(statements.len()));
    Ok(axum::Json(serde_json::json!({
        "id": normalize_id(&id, false),
        "total": total,
        "returned": statements.len(),
        "statements": statements,
        "note": "聚合调用树（aggcalltree）：statement id + ?with_details=true 逐层钻取",
    })))
}

// ========================================================================
// 解析小件
// ========================================================================

/// feed 条目的中性结构（attrs + 扩展数据）。
pub(crate) struct FeedEntry {
    pub id: String,
    pub title: String,
    pub updated: String,
    pub content_uri: String,
    pub extended: Option<ExtendedData>,
}

pub(crate) struct ExtendedData {
    pub attrs: std::collections::BTreeMap<String, String>,
    /// state 子元素 (value, text)
    pub state: Option<(String, String)>,
    /// 任意子元素 attrs（processType/object/executions 等）
    children: std::collections::BTreeMap<String, std::collections::BTreeMap<String, String>>,
}

impl ExtendedData {
    fn child_attr(&self, child: &str, attr: &str) -> String {
        self.children
            .get(child)
            .and_then(|m| m.get(attr))
            .cloned()
            .unwrap_or_default()
    }
}

async fn fetch_feed_entries(
    sap: &Sap,
    rel_base: &str,
    qs: &[(&str, &str)],
    action: &str,
) -> Result<Vec<FeedEntry>, RfcError> {
    let xml = fetch_text(sap, rel_base, qs, "application/atom+xml;type=feed", action).await?;
    Ok(parse_feed_entries(&xml))
}

pub(crate) fn parse_feed_entries(xml: &str) -> Vec<FeedEntry> {
    let mut out: Vec<FeedEntry> = Vec::new();
    let mut cur: Option<FeedEntry> = None;
    let mut cur_ext: Option<ExtendedData> = None;
    // flush：extended 缺失的条目照常产出（trace-002 形态——不 zip 免丢条目）
    let flush =
        |cur: &mut Option<FeedEntry>, ext: &mut Option<ExtendedData>, out: &mut Vec<FeedEntry>| {
            if let Some(prev) = cur.take() {
                let ext = ext.take();
                out.push(FeedEntry {
                    extended: ext,
                    ..prev
                });
            }
        };
    for e in crate::objects::walk_xml(xml) {
        match e.name.as_str() {
            "entry" => {
                flush(&mut cur, &mut cur_ext, &mut out);
                cur = Some(FeedEntry {
                    id: String::new(),
                    title: String::new(),
                    updated: String::new(),
                    content_uri: String::new(),
                    extended: None,
                });
            }
            "id" if cur.is_some() && e.parent_is("entry") => {
                if let Some(c) = cur.as_mut() {
                    c.id = e.text.clone();
                }
            }
            "title" if cur.is_some() && e.parent_is("entry") => {
                if let Some(c) = cur.as_mut() {
                    c.title = e.text.clone();
                }
            }
            "updated" if cur.is_some() && e.parent_is("entry") => {
                if let Some(c) = cur.as_mut() {
                    c.updated = e.text.clone();
                }
            }
            "content" if cur.is_some() && e.parent_is("entry") => {
                if let Some(c) = cur.as_mut() {
                    c.content_uri = e.attr("src").unwrap_or("").to_string();
                }
            }
            "extendedData" if cur.is_some() => {
                cur_ext = Some(ExtendedData {
                    attrs: e.attrs_map(),
                    state: None,
                    children: Default::default(),
                });
            }
            "state" if cur_ext.is_some() => {
                if let Some(x) = cur_ext.as_mut() {
                    x.state = Some((
                        e.attr("value").unwrap_or("").to_string(),
                        e.attr("text").unwrap_or("").to_string(),
                    ));
                }
            }
            "processType" | "object" | "executions" | "client" if cur_ext.is_some() => {
                if let Some(x) = cur_ext.as_mut() {
                    x.children.insert(e.name.clone(), e.attrs_map());
                }
            }
            _ => {}
        }
    }
    flush(&mut cur, &mut cur_ext, &mut out);
    out
}

fn entry_json(e: &FeedEntry) -> serde_json::Value {
    serde_json::json!({
        "id": e.id,
        "title": e.title,
        "updated": e.updated,
        "content_uri": e.content_uri,
    })
}

/// 通用带属性条目解析：扫开标签（`<tag attrs>`）拿属性 + 内段子元素属性。
/// hitlist/dbAccess/statements 的 entry/dbAccess/statement 属性都在开标签上
/// ——split_elements 的内段切分拿不到，这里直接扫原文（自闭合形态兼容）。
fn parse_tagged_entries(xml: &str, tag: &str, children: &[&str]) -> Vec<serde_json::Value> {
    let mut out: Vec<serde_json::Value> = Vec::new();
    let mut rest = xml;
    let needle = format!("<{tag}");
    while let Some(p) = rest.find(&needle) {
        let after = &rest[p..];
        // 边界：<entries> 不算 <entry 命中
        let boundary_ok = after[needle.len()..]
            .chars()
            .next()
            .map(|c| c == '>' || c == ' ' || c.is_whitespace() || c == '/')
            .unwrap_or(false);
        if !boundary_ok {
            rest = &rest[p + needle.len()..];
            continue;
        }
        let Some(gt) = after.find('>') else { break };
        let open_tag = &after[..=gt];
        let mut v: serde_json::Map<String, serde_json::Value> = opening_attrs(open_tag);
        let self_closing = open_tag.trim_end().ends_with("/>");
        let inner = if self_closing {
            rest = &after[gt + 1..];
            String::new()
        } else {
            let after_gt = &after[gt + 1..];
            let close = format!("</{tag}>");
            let Some(cb) = after_gt.find(&close) else {
                break;
            };
            rest = &after_gt[cb + close.len()..];
            after_gt[..cb].to_string()
        };
        for child in children {
            let needle_c = format!("<{child}");
            if let Some(cp) = inner.find(&needle_c) {
                let cafter = &inner[cp..];
                if let Some(cgt) = cafter.find('>') {
                    let copen = &cafter[..=cgt];
                    let m = opening_attrs(copen);
                    if !m.is_empty() {
                        v.insert(child.to_string(), serde_json::Value::Object(m));
                    }
                }
            }
        }
        out.push(serde_json::Value::Object(v));
    }
    out
}

/// 开标签属性 → Map（跳过 xmlns 声明）。
fn opening_attrs(open_tag: &str) -> serde_json::Map<String, serde_json::Value> {
    let mut m = serde_json::Map::new();
    let mut rest = open_tag;
    while let Some(eq) = rest.find("=\"") {
        let before = &rest[..eq];
        let Some(ws) = before.rfind(|c: char| c.is_whitespace()) else {
            break;
        };
        let name = before[ws + 1..].to_string();
        let after = &rest[eq + 2..];
        match after.find('"') {
            Some(end) => {
                if !name.is_empty() && !name.starts_with('<') && !name.starts_with("xmlns") {
                    m.insert(name, serde_json::Value::String(after[..end].to_string()));
                }
                rest = &after[end..];
            }
            None => break,
        }
    }
    m
}

/// 科学计数串 → 整数（"1.2E5" → 120000；普通串直接 parse）。
pub(crate) fn expand_count(s: &str) -> Option<u64> {
    let s = s.trim();
    if let Ok(n) = s.parse::<u64>() {
        return Some(n);
    }
    let upper = s.to_ascii_uppercase();
    let (mantissa, exp) = upper.split_once('E')?;
    let m: f64 = mantissa.parse().ok()?;
    let e: i32 = exp.parse().ok()?;
    let v = m * 10f64.powi(e);
    if v < 0.0 || !v.is_finite() {
        return None;
    }
    Some(v as u64)
}

async fn fetch_text(
    sap: &Sap,
    rel: &str,
    qs: &[(&str, &str)],
    accept: &str,
    action: &str,
) -> Result<String, RfcError> {
    let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
    let resp = adt
        .request_raw(
            axum::http::Method::GET,
            rel,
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
    if !(200..300).contains(&resp.status) {
        return Err(crate::explore::adt_err(resp.status, &text, action));
    }
    Ok(text)
}

fn ensure_writable(sap: &Sap) -> Result<(), RfcError> {
    if crate::settings::current().read_only || sap.read_only {
        return Err(RfcError {
            code: -1,
            status: 403,
            message: "read_only 系统不允许创建/删除测量配置与 trace 文件".into(),
            key: "READ_ONLY".into(),
        });
    }
    Ok(())
}

fn xml_attr_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

// ========================================================================
// 测试
// ========================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_id_prefixes_partial_ids() {
        assert_eq!(
            normalize_id("abc", false),
            "/sap/bc/adt/runtime/traces/abaptraces/abc"
        );
        assert_eq!(
            normalize_id("abc", true),
            "/sap/bc/adt/runtime/traces/abaptraces/requests/abc"
        );
        assert_eq!(
            normalize_id("/sap/bc/adt/runtime/traces/abaptraces/abc", false),
            "/sap/bc/adt/runtime/traces/abaptraces/abc",
            "已带前缀不重复补"
        );
    }

    #[test]
    fn matrix_enforces_process_object_combos() {
        assert!(allowed_object_types("RFC")
            .unwrap()
            .contains(&"FUNCTION_MODULE"));
        assert!(!allowed_object_types("RFC").unwrap().contains(&"REPORT"));
        assert!(!allowed_object_types("HTTP")
            .unwrap()
            .contains(&"TRANSACTION"));
        assert!(allowed_object_types("DIALOG")
            .unwrap()
            .contains(&"TRANSACTION"));
        assert!(allowed_object_types("BATCH").unwrap().contains(&"REPORT"));
        assert_eq!(allowed_object_types("NOPE"), None);
    }

    const FEED_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <entry>
    <id>trace-001</id><title>SAT trace ZFOO</title><updated>2026-12-20T10:00:00Z</updated>
    <content type="text/plain" src="/sap/bc/adt/runtime/traces/abaptraces/trace-001"/>
    <extendedData host="vhcala4hci" size="1024" runtime="12" runtimeABAP="8" runtimeDatabase="3" expiration="2026-12-27" system="A4H" client="001" isAggregated="false" objectName="ZFOO">
      <state value="A" text="Active"/>
    </extendedData>
  </entry>
  <entry>
    <id>trace-002</id><title>partial</title><updated>2026-12-19T10:00:00Z</updated>
  </entry>
</feed>"#;

    #[test]
    fn parses_trace_feed_with_extended_data() {
        let entries = parse_feed_entries(FEED_XML);
        assert_eq!(entries.len(), 2);
        let e0 = &entries[0];
        assert_eq!(e0.id, "trace-001");
        let xd = e0.extended.as_ref().unwrap();
        assert_eq!(xd.attrs.get("host").map(String::as_str), Some("vhcala4hci"));
        assert_eq!(xd.state.as_ref().map(|s| s.0.as_str()), Some("A"));
        assert_eq!(xd.attrs.get("objectName").map(String::as_str), Some("ZFOO"));
        // 无 extendedData 的条目不炸
        assert!(entries[1].extended.is_none());
    }

    #[test]
    fn expands_scientific_counts() {
        assert_eq!(expand_count("1.2E5"), Some(120_000));
        assert_eq!(expand_count("42"), Some(42));
        assert_eq!(expand_count("1.5E2"), Some(150));
        assert_eq!(expand_count("abc"), None);
        assert_eq!(expand_count("-1E2"), None);
    }

    const HITLIST_XML: &str = r#"<hitlist>
  <entry topDownIndex="0" index="0" hitCount="1200" recursionDepth="1" description="ZFOO.DO_WORK">
    <calledProgram context="ZFOO"/>
    <grossTime time="1200" percentage="45.5"/>
    <traceEventNetTime time="300"/>
    <proceduralNetTime time="290"/>
  </entry>
</hitlist>"#;

    #[test]
    fn parses_hitlist_entries_with_children() {
        let entries = parse_tagged_entries(
            HITLIST_XML,
            "entry",
            &[
                "calledProgram",
                "callingProgram",
                "grossTime",
                "traceEventNetTime",
                "proceduralNetTime",
            ],
        );
        assert_eq!(entries.len(), 1);
        let e = &entries[0];
        assert_eq!(e["description"], "ZFOO.DO_WORK");
        assert_eq!(e["grossTime"]["percentage"], "45.5");
        assert_eq!(e["calledProgram"]["context"], "ZFOO");
    }

    #[test]
    fn parameters_xml_keeps_13_children_in_order() {
        let b = TraceParameters {
            all_misc_abap_statements: None,
            all_procedural_units: true,
            all_internal_table_events: None,
            all_dynpro_events: None,
            description: Some("sfa trace".into()),
            aggregate: true,
            explicit_on_off: false,
            with_rfc_tracing: true,
            all_system_kernel_events: None,
            sql_trace: true,
            all_db_events: true,
            max_size_for_trace_file: 30720,
            max_time_for_tracing: 1800,
        };
        let xml = parameters_xml(&b);
        let order = [
            "allMiscAbapStatements",
            "allProceduralUnits",
            "allInternalTableEvents",
            "allDynproEvents",
            "description",
            "aggregate",
            "explicitOnOff",
            "withRfcTracing",
            "allSystemKernelEvents",
            "sqlTrace",
            "allDbEvents",
            "maxSizeForTraceFile",
            "maxTimeForTracing",
        ];
        let mut last = 0usize;
        for tag in order {
            let pos = xml
                .find(&format!("<trc:{tag} "))
                .unwrap_or_else(|| panic!("缺少子元素 trc:{tag}"));
            assert!(pos > last, "子元素顺序错乱: {tag}");
            last = pos;
        }
        assert!(xml.contains("<trc:maxSizeForTraceFile value=\"30720\"/>"));
        assert!(xml.contains("<trc:maxTimeForTracing value=\"1800\"/>"));
    }
}
