//! ABAP Unit / ATC 运行器（sapcli 借鉴批次 v0.21）。
//!
//! 两个「跑起来看结果」的异步编排，都是 POST 建单 → 取回 ID → 取结果的三步流：
//! - `POST /api/tests/aunit` —— ABAP Unit（`abapunit/runs` 异步 API，非旧同步协议）；
//! - `POST /api/atc/run` —— ATC 代码检查（`atc/worklists` 建单 → `atc/runs` 执行 → 取 findings）。
//!
//! 契约来源：sapcli `sap/adt/api/aunit.py` + `sap/adt/atc.py`，请求/响应 XML
//! 逐字段对齐 `test/unit/fixtures_adt_aunit.py` / `fixtures_adt_atc.py`。
//!
//! 轮询决策：**不用 `withLongPolling=true`**——长轮询由服务器挂住连接，
//! 可能撞 ADT 端点的 reqwest 客户端超时；改 1s 间隔短轮询（结果等价）。

use crate::error::RfcError;
use crate::explore::{adt_err, first_line};
use crate::objects::walk_xml;
use crate::systems::Sap;
use axum::response::IntoResponse;
use serde::Serialize;
use std::time::{Duration, Instant};

// ========================================================================
// 路由
// ========================================================================

pub fn router() -> axum::Router<crate::runtime::SharedState> {
    axum::Router::new()
        .route("/api/tests/aunit", axum::routing::post(aunit_run_handler))
        .route("/api/atc/run", axum::routing::post(atc_run_handler))
        // ATC 豁免（v1.0.0 P1.2）：提案表单（读）/ 提交申请（写——read_only 拦）
        .route(
            "/api/atc/findings/{marker}/exemption",
            axum::routing::get(exemption_proposal_handler).post(exemption_request_handler),
        )
}

// ========================================================================
// 共用：对象集描述
// ========================================================================

#[derive(Debug, Clone, serde::Deserialize)]
pub struct ObjectRef {
    /// class | program | interface | fugr | func | package
    pub r#type: String,
    pub name: String,
}

impl ObjectRef {
    pub fn upper_name(&self) -> String {
        self.name.trim().to_uppercase()
    }
}

/// aunit 的 OSL 类型码（sapcli OBJECT_TYPE_MAP）
fn osl_type(t: &str) -> Option<&'static str> {
    match t {
        "class" => Some("CLAS"),
        "program" => Some("PROG"),
        "interface" => Some("INTF"),
        "function-group" | "fugr" => Some("FUGR"),
        "function-module" | "func" => Some("FUNC"),
        _ => None,
    }
}

// ========================================================================
// POST /api/tests/aunit —— ABAP Unit
// ========================================================================

#[derive(serde::Deserialize)]
pub struct AunitBody {
    objects: Vec<ObjectRef>,
    /// json(默认，解析 ABAPUnit XML) | junit4(原样透传) | raw(原样透传)
    #[serde(default)]
    format: Option<String>,
    /// 整个 run（建单+轮询+取结果）的超时秒数，默认 120
    #[serde(default)]
    timeout_secs: Option<u64>,
    /// 是否采集语句/分支/过程覆盖率（默认 false；true 走 abapunit/testruns + coverage/measurements）
    #[serde(default)]
    coverage: bool,
    /// coverage=true 时是否进一步拉取语句级执行/未执行行号明细（默认 false）
    #[serde(default)]
    include_statements: bool,
}

const AUNIT_RUN_CONTENT_TYPE: &str = "application/vnd.sap.adt.api.abapunit.run.v2+xml";
const ACCEPT_AUNIT_RESULTS: &str = "application/vnd.sap.adt.api.abapunit.run-result.v1+xml";
const ACCEPT_JUNIT_RESULTS: &str = "application/vnd.sap.adt.api.junit.run-result.v1+xml";
const AUNIT_TESTRUNS_CONTENT_TYPE: &str = "application/vnd.sap.adt.abapunit.testruns.config.v4+xml";
const ACCEPT_AUNIT_TESTRUNS: &str =
    "application/vnd.sap.adt.abapunit.testruns.result.v2+xml, application/xml, */*";
const AUNIT_DEFAULT_TIMEOUT: u64 = 120;

pub async fn aunit_run_handler(
    sap: Sap,
    axum::Json(body): axum::Json<AunitBody>,
) -> Result<axum::response::Response, RfcError> {
    let format = body.format.as_deref().unwrap_or("json");
    if !matches!(format, "json" | "junit4" | "raw") {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: format!("format 只支持 json|junit4|raw，收到 {format:?}"),
            key: "AUNIT_FORMAT_UNKNOWN".into(),
        });
    }
    if body.objects.is_empty() {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: "objects 必填（至少一个 {type,name}；package 与普通类型不可混用）".into(),
            key: "AUNIT_OBJECTS_REQUIRED".into(),
        });
    }
    let has_package = body.objects.iter().any(|o| o.r#type == "package");
    if has_package && body.objects.iter().any(|o| o.r#type != "package") {
        // sapcli 的包语义：出现 package 就把**全部**条目当包名——容易悄悄跑错，
        // 网关直接拒绝混合，宁可响一点
        return Err(RfcError {
            code: -1,
            status: 400,
            message: "package 与普通类型不可混用：包跑一次，普通对象分开跑".into(),
            key: "AUNIT_MIXED_OBJECTS".into(),
        });
    }

    let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;

    // 覆盖率路径：走 abapunit/testruns（同步携带 <external><coverage active="true"/>）
    // + runtime/traces/coverage/measurements/{id}（A4H 816 真机实证）。
    // 默认 coverage=false 仍走原 abapunit/runs 异步通道，零回归影响。
    if body.coverage {
        if format != "json" {
            return Err(RfcError {
                code: -1,
                status: 400,
                message: "coverage=true 仅支持 format=\"json\"".into(),
                key: "AUNIT_COVERAGE_FORMAT".into(),
            });
        }
        return run_aunit_with_coverage(adt, &body.objects, body.include_statements).await;
    }

    let deadline = Instant::now()
        + Duration::from_secs(body.timeout_secs.unwrap_or(AUNIT_DEFAULT_TIMEOUT).max(1));

    // ① 建单 → Location: …/abapunit/runs/{id}
    let xml = build_aunit_run_xml(&body.objects)?;
    let resp = adt
        .request_raw(
            axum::http::Method::POST,
            "abapunit/runs",
            &[],
            Some(xml.as_bytes()),
            Some(AUNIT_RUN_CONTENT_TYPE),
            "*/*",
            &[],
            None,
            None,
        )
        .await?;
    let text = String::from_utf8_lossy(&resp.body).to_string();
    if !(200..300).contains(&resp.status) {
        return Err(adt_err(resp.status, &text, "创建 ABAP Unit run 失败"));
    }
    let run_id = resp
        .location
        .as_deref()
        .and_then(|l| l.rsplit('/').next())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| RfcError {
            code: -1,
            status: 502,
            message: format!("ABAP Unit run 响应缺 Location 头: {}", first_line(&text)),
            key: "AUNIT_RUN_ID_MISSING".into(),
        })?;

    // ② 轮询（1s 间隔短轮询，受 deadline 约束）
    loop {
        if Instant::now() >= deadline {
            return Err(RfcError {
                code: -1,
                status: 504,
                message: format!("ABAP Unit run {run_id} 超时（未在期限内跑完）"),
                key: "AUNIT_TIMEOUT".into(),
            });
        }
        let resp = adt
            .request_raw(
                axum::http::Method::GET,
                &format!("abapunit/runs/{run_id}"),
                &[],
                None,
                None,
                "*/*",
                &[],
                None,
                None,
            )
            .await?;
        let text = String::from_utf8_lossy(&resp.body).to_string();
        if !(200..300).contains(&resp.status) {
            return Err(adt_err(resp.status, &text, "轮询 ABAP Unit run 失败"));
        }
        let progress = walk_xml(&text).into_iter().find(|e| e.name == "progress");
        let status = progress
            .as_ref()
            .and_then(|e| e.attr("status"))
            .unwrap_or("");
        if status.eq_ignore_ascii_case("FINISHED") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1000)).await;
    }

    // ③ 取结果：json/解析 ABAPUnit XML；junit4/raw 原样透传
    let accept = if format == "junit4" {
        ACCEPT_JUNIT_RESULTS
    } else {
        ACCEPT_AUNIT_RESULTS
    };
    let resp = adt
        .request_raw(
            axum::http::Method::GET,
            &format!("abapunit/results/{run_id}"),
            &[],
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
        return Err(adt_err(resp.status, &text, "获取 ABAP Unit 结果失败"));
    }
    if format == "raw" {
        return xml_response(&text, ACCEPT_AUNIT_RESULTS);
    }
    if format == "junit4" {
        return xml_response(&text, ACCEPT_JUNIT_RESULTS);
    }
    let parsed = parse_aunit_results(&text)?;
    Ok(axum::Json(serde_json::json!({
        "run_id": run_id,
        "summary": parsed.summary,
        "programs": parsed.programs,
        "alerts": parsed.alerts_flat,
    }))
    .into_response())
}

/// 构造 aunit run 请求体（对齐 sapcli build_test_run 的序列化形态）。
fn build_aunit_run_xml(objects: &[ObjectRef]) -> Result<String, RfcError> {
    let mut set = String::new();
    let has_package = objects.iter().any(|o| o.r#type == "package");
    if has_package {
        set.push_str("<osl:objectSet xmlns:osl=\"http://www.sap.com/api/osl\" xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\" xsi:type=\"osl:multiPropertySet\">");
        for o in objects {
            let name = o.upper_name();
            if name.is_empty() {
                return Err(RfcError {
                    code: -1,
                    status: 400,
                    message: "objects[].name 不能为空".into(),
                    key: "AUNIT_NAME_REQUIRED".into(),
                });
            }
            set.push_str(&format!(
                "<osl:property key=\"package\" value=\"{}\"/>",
                crate::objects::xml_attr_escape(&name)
            ));
        }
    } else {
        set.push_str("<osl:objectSet xmlns:osl=\"http://www.sap.com/api/osl\" xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\" xsi:type=\"osl:flatObjectSet\">");
        for o in objects {
            let code = osl_type(&o.r#type).ok_or_else(|| RfcError {
                code: -1,
                status: 400,
                message: format!(
                    "未知对象类型 {:?}——可用 class|program|interface|fugr|func|package",
                    o.r#type
                ),
                key: "AUNIT_TYPE_UNKNOWN".into(),
            })?;
            set.push_str(&format!(
                "<osl:object name=\"{}\" type=\"{}\"/>",
                crate::objects::xml_attr_escape(&o.upper_name()),
                code
            ));
        }
    }
    set.push_str("</osl:objectSet>");

    Ok(format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<aunit:run xmlns:aunit=\"http://www.sap.com/adt/api/aunit\" title=\"Run\" context=\"ABAP Unit Test Run\">\n\
<aunit:options>\n\
<aunit:scope ownTests=\"true\" foreignTests=\"true\" addForeignTestsAsPreview=\"true\"/>\n\
<aunit:riskLevel harmless=\"true\" dangerous=\"true\" critical=\"true\"/>\n\
<aunit:duration short=\"true\" medium=\"true\" long=\"true\"/>\n\
</aunit:options>\n{set}\n</aunit:run>"
    ))
}

// ========================================================================
// ABAPUnit 结果 XML → JSON
// ========================================================================

#[derive(Debug, Serialize)]
pub struct AunitAlert {
    pub kind: String,
    pub severity: String,
    pub title: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub details: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub stack: Vec<String>,
    // 归属（扁平视图用）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub program: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub test_class: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
}

struct AunitParsed {
    summary: serde_json::Value,
    programs: serde_json::Value,
    alerts_flat: Vec<AunitAlert>,
}

/// 解析 `<aunit:runResult>` 嵌套：program → testClasses → testClass →
/// testMethods → testMethod → alerts → alert{title, details, stack}。
fn parse_aunit_results(xml: &str) -> Result<AunitParsed, RfcError> {
    let programs: Vec<serde_json::Value> = Vec::new();
    let mut flat: Vec<AunitAlert> = Vec::new();
    let mut tests = 0usize;
    let mut alert_count = 0usize;
    let mut duration = 0f64;

    // 当前归属游标（文档顺序遍历）
    let mut cur_program: Option<String> = None;
    let mut cur_class: Option<String> = None;
    let mut cur_method: Option<(String, Option<f64>)> = None;
    let mut cur_alert: Option<AunitAlert> = None;
    let mut in_alerts = false;

    let mut program_nodes: Vec<serde_json::Value> = Vec::new();
    let mut class_nodes: Vec<serde_json::Value> = Vec::new();
    let mut method_nodes: Vec<serde_json::Value> = Vec::new();

    for e in walk_xml(xml) {
        match e.name.as_str() {
            "program" => {
                flush_alert(&mut cur_alert, &mut method_nodes, &mut flat);
                // 新 program：把攒下的类挂进去，重置游标
                if !class_nodes.is_empty() || cur_program.is_some() {
                    program_nodes.push(serde_json::json!({
                        "name": cur_program.clone().unwrap_or_default(),
                        "test_classes": std::mem::take(&mut class_nodes),
                    }));
                }
                cur_program = Some(e.attr("name").unwrap_or("").to_string());
                cur_class = None;
                cur_method = None;
                in_alerts = false;
            }
            "testClass" => {
                flush_alert(&mut cur_alert, &mut method_nodes, &mut flat);
                if let Some(cls) = cur_class.take() {
                    class_nodes.push(flush_class(cls, &mut method_nodes));
                }
                cur_class = Some(e.attr("name").unwrap_or("").to_string());
                cur_method = None;
                in_alerts = false;
            }
            "testMethod" => {
                flush_alert(&mut cur_alert, &mut method_nodes, &mut flat);
                tests += 1;
                let secs = e.attr("executionTime").and_then(|v| v.parse::<f64>().ok());
                if let Some(s) = secs {
                    duration += s;
                }
                cur_method = Some((e.attr("name").unwrap_or("").to_string(), secs));
                method_nodes.push(serde_json::json!({
                    "name": cur_method.as_ref().unwrap().0,
                    "execution_time": secs,
                    "alerts": [],
                }));
                in_alerts = false;
            }
            "alerts" => in_alerts = true,
            "alert" if in_alerts => {
                flush_alert(&mut cur_alert, &mut method_nodes, &mut flat);
                alert_count += 1;
                cur_alert = Some(AunitAlert {
                    kind: e.attr("kind").unwrap_or("").to_string(),
                    severity: e.attr("severity").unwrap_or("").to_string(),
                    title: String::new(),
                    details: Vec::new(),
                    stack: Vec::new(),
                    program: cur_program.clone(),
                    test_class: cur_class.clone(),
                    method: cur_method.as_ref().map(|(n, _)| n.clone()),
                });
            }
            "title" if cur_alert.is_some() => {
                if let Some(a) = cur_alert.as_mut() {
                    a.title = e.text.clone();
                }
            }
            "detail" if cur_alert.is_some() => {
                if let Some(a) = cur_alert.as_mut() {
                    if let Some(t) = e.attr("text") {
                        a.details.push(t.to_string());
                    }
                }
            }
            "stackEntry" if cur_alert.is_some() => {
                if let Some(a) = cur_alert.as_mut() {
                    if let Some(d) = e.attr("description") {
                        a.stack.push(d.to_string());
                    }
                }
            }
            _ => {}
        }
    }
    // 收尾：最后一个 alert / 类 / program 游标落位
    flush_alert(&mut cur_alert, &mut method_nodes, &mut flat);
    if let Some(cls) = cur_class.take() {
        class_nodes.push(flush_class(cls, &mut method_nodes));
    }
    if !class_nodes.is_empty() || cur_program.is_some() {
        program_nodes.push(serde_json::json!({
            "name": cur_program.clone().unwrap_or_default(),
            "test_classes": class_nodes,
        }));
    }

    let by_severity: serde_json::Map<String, serde_json::Value> = {
        let mut m = serde_json::Map::new();
        for sev in ["critical", "fatal", "nonFatal", "tolerable"] {
            let n = flat.iter().filter(|a| a.severity == sev).count();
            if n > 0 {
                m.insert(sev.to_string(), serde_json::json!(n));
            }
        }
        m
    };

    Ok(AunitParsed {
        summary: serde_json::json!({
            "programs": programs.len(),
            "test_classes": flat.iter().filter_map(|a| a.test_class.clone()).collect::<Vec<_>>().len(),
            "tests": tests,
            "alerts": alert_count,
            "duration_secs": (duration * 1000.0).round() / 1000.0,
            "alerts_by_severity": by_severity,
        }),
        programs: serde_json::Value::Array(program_nodes),
        alerts_flat: flat,
    })
}

fn flush_class(name: String, methods: &mut Vec<serde_json::Value>) -> serde_json::Value {
    serde_json::json!({
        "name": name,
        "methods": std::mem::take(methods),
    })
}

fn attach_alert(a: AunitAlert, method_nodes: &mut [serde_json::Value], flat: &mut Vec<AunitAlert>) {
    let v = serde_json::to_value(&a).unwrap_or(serde_json::Value::Null);
    // 挂到当前 method 的 alerts（无 method 的系统级 alert 只进扁平视图）
    if let (Some(last), serde_json::Value::Object(obj)) = (method_nodes.last_mut(), v) {
        if let Some(alerts) = last.get_mut("alerts") {
            if let Some(arr) = alerts.as_array_mut() {
                arr.push(serde_json::Value::Object(
                    obj.iter()
                        .filter(|(k, _)| {
                            k.as_str() != "program"
                                && k.as_str() != "test_class"
                                && k.as_str() != "method"
                        })
                        .map(|(k, val)| (k.clone(), val.clone()))
                        .collect(),
                ));
            }
        }
    }
    flat.push(a);
}

/// 把 pending alert 落到当前 method（换 method/class/program 边界必须先冲，
/// 否则上个方法的失败会挂到新方法头上）。
fn flush_alert(
    cur_alert: &mut Option<AunitAlert>,
    method_nodes: &mut [serde_json::Value],
    flat: &mut Vec<AunitAlert>,
) {
    if let Some(a) = cur_alert.take() {
        attach_alert(a, method_nodes, flat);
    }
}

fn xml_response(text: &str, content_type: &str) -> Result<axum::response::Response, RfcError> {
    let ct = axum::http::HeaderValue::from_str(content_type).map_err(|_| RfcError {
        code: -1,
        status: 500,
        message: "Content-Type 编码失败".into(),
        key: "CT_ENCODE".into(),
    })?;
    let mut resp = axum::response::Response::new(axum::body::Body::from(text.to_string()));
    resp.headers_mut()
        .insert(axum::http::header::CONTENT_TYPE, ct);
    Ok(resp)
}

// ========================================================================
// ABAP Unit 覆盖率（abapunit/testruns + runtime/traces/coverage）
// ========================================================================

const REL_COV_BULK_STATEMENTS: &str =
    "http://www.sap.com/adt/relations/runtime/traces/coverage/results/bulkstatements";
const REL_COV_STATEMENTS: &str =
    "http://www.sap.com/adt/relations/runtime/traces/coverage/results/statements";
const MAX_STATEMENT_URIS: usize = 100;

#[derive(Debug, Clone, Serialize, Default, PartialEq)]
pub struct CoverageMetric {
    pub executed: u64,
    pub total: u64,
    pub percent: f64,
}

impl CoverageMetric {
    fn from_counts(executed: u64, total: u64) -> Self {
        let percent = if total == 0 {
            0.0
        } else {
            ((executed as f64) * 1000.0 / (total as f64)).round() / 10.0
        };
        Self {
            executed,
            total,
            percent,
        }
    }
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct CoverageNode {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub typ: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uri: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub statement: Option<CoverageMetric>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<CoverageMetric>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub procedure: Option<CoverageMetric>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<CoverageNode>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CoverageStatementsBlock {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_uri: Option<String>,
    pub executed_lines: Vec<u32>,
    pub missed_lines: Vec<u32>,
}

struct ParsedMeasurements {
    bulk_result_id: Option<String>,
    statement_uris: Vec<String>,
    nodes: Vec<CoverageNode>,
}

fn aunit_object_uris(objects: &[ObjectRef]) -> Result<Vec<String>, RfcError> {
    let mut uris = Vec::with_capacity(objects.len());
    for o in objects {
        let name = o.name.trim();
        if name.is_empty() {
            return Err(RfcError {
                code: -1,
                status: 400,
                message: "objects[].name 不能为空".into(),
                key: "AUNIT_NAME_REQUIRED".into(),
            });
        }
        let lower = crate::adt::encode_path_segment(&name.to_lowercase());
        let rel = match o.r#type.as_str() {
            "class" => format!("oo/classes/{lower}"),
            "interface" => format!("oo/interfaces/{lower}"),
            "program" => format!("programs/programs/{lower}"),
            "fugr" | "function-group" => format!("functions/groups/{lower}"),
            "package" => format!("packages/{lower}"),
            other => {
                return Err(RfcError {
                    code: -1,
                    status: 400,
                    message: format!(
                        "coverage=true 暂不支持对象类型 {other:?}——可用 class|interface|program|fugr|package"
                    ),
                    key: "AUNIT_COVERAGE_TYPE_UNKNOWN".into(),
                });
            }
        };
        uris.push(format!("/sap/bc/adt/{rel}"));
    }
    Ok(uris)
}

fn build_aunit_coverage_run_xml(uris: &[String]) -> String {
    let refs: String = uris
        .iter()
        .map(|u| {
            format!(
                "<adtcore:objectReference adtcore:uri=\"{}\"/>",
                crate::objects::xml_attr_escape(u)
            )
        })
        .collect();
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<aunit:runConfiguration xmlns:aunit=\"http://www.sap.com/adt/aunit\">\n\
  <external><coverage active=\"true\"/></external>\n\
  <options>\n\
    <uriType value=\"semantic\"/>\n\
    <testDeterminationStrategy sameProgram=\"true\" assignedTests=\"false\"/>\n\
    <users testUser=\"\"/>\n\
  </options>\n\
  <adtcore:objectSets xmlns:adtcore=\"http://www.sap.com/adt/core\">\n\
    <objectSet kind=\"inclusive\">\n\
      <adtcore:objectReferences>{refs}</adtcore:objectReferences>\n\
    </objectSet>\n\
  </adtcore:objectSets>\n\
</aunit:runConfiguration>"
    )
}

fn build_coverage_query_xml(uris: &[String]) -> String {
    let refs: String = uris
        .iter()
        .map(|u| {
            format!(
                "<adtcore:objectReference adtcore:uri=\"{}\"/>",
                crate::objects::xml_attr_escape(u)
            )
        })
        .collect();
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<cov:query xmlns:cov=\"http://www.sap.com/adt/cov\">\n\
  <adtcore:objectSets xmlns:adtcore=\"http://www.sap.com/adt/core\">\n\
    <objectSet kind=\"inclusive\">\n\
      <adtcore:objectReferences>{refs}</adtcore:objectReferences>\n\
    </objectSet>\n\
  </adtcore:objectSets>\n\
</cov:query>"
    )
}

fn extract_measurement_id_from_href(val: &str) -> Option<String> {
    let marker = "/runtime/traces/coverage/measurements/";
    let idx = val.find(marker)?;
    let tail = &val[idx + marker.len()..];
    let id: String = tail
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .collect();
    if id.is_empty() {
        None
    } else {
        Some(id)
    }
}

fn extract_coverage_measurement_id(xml: &str) -> Option<String> {
    for e in walk_xml(xml) {
        if let Some(uri) = e.attr("uri").and_then(extract_measurement_id_from_href) {
            return Some(uri);
        }
        if let Some(href) = e.attr("href").and_then(extract_measurement_id_from_href) {
            return Some(href);
        }
    }
    None
}

fn extract_bulk_result_id_from_href(href: &str) -> Option<String> {
    let marker = "/runtime/traces/coverage/results/";
    let idx = href.find(marker)?;
    let rest = &href[idx + marker.len()..];
    let (id, suffix) = rest.split_once('/')?;
    if suffix == "statements" && !id.is_empty() {
        Some(id.to_string())
    } else {
        None
    }
}

fn parse_coverage_measurements_xml(xml: &str) -> ParsedMeasurements {
    use quick_xml::events::Event;
    use quick_xml::Reader;

    let mut reader = Reader::from_str(xml);
    let mut stack: Vec<CoverageNode> = Vec::new();
    let mut roots: Vec<CoverageNode> = Vec::new();
    let mut bulk_result_id: Option<String> = None;
    let mut statement_uris: Vec<String> = Vec::new();
    let mut seen_stmt = std::collections::HashSet::new();

    let handle_elem = |e: &quick_xml::events::BytesStart<'_>,
                       stack: &mut Vec<CoverageNode>,
                       bulk_result_id: &mut Option<String>,
                       statement_uris: &mut Vec<String>,
                       seen_stmt: &mut std::collections::HashSet<String>| {
        let qn = e.name();
        let lname = crate::dumps::xml_local_name_of(qn.as_ref());
        match lname {
            "objectReference" => {
                if let Some(cur) = stack.last_mut() {
                    for a in e.attributes().flatten() {
                        let k = crate::dumps::xml_local_name_of(a.key.as_ref());
                        let v = crate::dumps::xml_decode_of(a.value.as_ref());
                        if v.is_empty() {
                            continue;
                        }
                        match k {
                            "name" => cur.name = v,
                            "type" => cur.typ = Some(v),
                            "uri" => cur.uri = Some(v),
                            _ => {}
                        }
                    }
                }
            }
            "coverage" => {
                if let Some(cur) = stack.last_mut() {
                    let mut ctype = String::new();
                    let mut total: u64 = 0;
                    let mut executed: u64 = 0;
                    for a in e.attributes().flatten() {
                        let k = crate::dumps::xml_local_name_of(a.key.as_ref());
                        let v = crate::dumps::xml_decode_of(a.value.as_ref());
                        match k {
                            "type" => ctype = v,
                            "total" => total = v.parse().unwrap_or(0),
                            "executed" => executed = v.parse().unwrap_or(0),
                            _ => {}
                        }
                    }
                    let metric = CoverageMetric::from_counts(executed, total);
                    match ctype.as_str() {
                        "statement" => cur.statement = Some(metric),
                        "branch" => cur.branch = Some(metric),
                        "procedure" => cur.procedure = Some(metric),
                        _ => {}
                    }
                }
            }
            "link" => {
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
                if rel == REL_COV_BULK_STATEMENTS {
                    if let Some(id) = extract_bulk_result_id_from_href(&href) {
                        *bulk_result_id = Some(id);
                    }
                } else if rel == REL_COV_STATEMENTS
                    && href.starts_with("/sap/bc/adt/")
                    && seen_stmt.insert(href.clone())
                {
                    statement_uris.push(href);
                }
            }
            _ => {}
        }
    };

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let qn = e.name();
                let lname = crate::dumps::xml_local_name_of(qn.as_ref());
                if lname == "node" {
                    stack.push(CoverageNode::default());
                } else {
                    handle_elem(
                        &e,
                        &mut stack,
                        &mut bulk_result_id,
                        &mut statement_uris,
                        &mut seen_stmt,
                    );
                }
            }
            Ok(Event::Empty(e)) => {
                let qn = e.name();
                let lname = crate::dumps::xml_local_name_of(qn.as_ref());
                if lname != "node" {
                    handle_elem(
                        &e,
                        &mut stack,
                        &mut bulk_result_id,
                        &mut statement_uris,
                        &mut seen_stmt,
                    );
                }
            }
            Ok(Event::End(e)) => {
                let qn = e.name();
                let lname = crate::dumps::xml_local_name_of(qn.as_ref());
                if lname == "node" {
                    if let Some(done) = stack.pop() {
                        if let Some(parent) = stack.last_mut() {
                            parent.children.push(done);
                        } else {
                            roots.push(done);
                        }
                    }
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }

    ParsedMeasurements {
        bulk_result_id,
        statement_uris,
        nodes: roots,
    }
}

fn summarize_coverage_nodes(nodes: &[CoverageNode]) -> serde_json::Value {
    let (mut st_e, mut st_t) = (0u64, 0u64);
    let (mut br_e, mut br_t) = (0u64, 0u64);
    let (mut pr_e, mut pr_t) = (0u64, 0u64);
    for n in nodes {
        if let Some(m) = &n.statement {
            st_e += m.executed;
            st_t += m.total;
        }
        if let Some(m) = &n.branch {
            br_e += m.executed;
            br_t += m.total;
        }
        if let Some(m) = &n.procedure {
            pr_e += m.executed;
            pr_t += m.total;
        }
    }
    serde_json::json!({
        "statement": CoverageMetric::from_counts(st_e, st_t),
        "branch": CoverageMetric::from_counts(br_e, br_t),
        "procedure": CoverageMetric::from_counts(pr_e, pr_t),
    })
}

fn parse_start_line(uri: &str) -> Option<u32> {
    let (_, frag) = uri.split_once("#start=")?;
    let (line, _) = frag.split_once(',')?;
    line.parse().ok()
}

fn parse_coverage_statements_xml(xml: &str) -> Vec<CoverageStatementsBlock> {
    let mut blocks: Vec<CoverageStatementsBlock> = Vec::new();
    let mut cur_name: Option<String> = None;
    let mut cur_src: Option<String> = None;
    let mut cur_exec: std::collections::BTreeSet<u32> = Default::default();
    let mut cur_miss: std::collections::BTreeSet<u32> = Default::default();
    let mut cur_stmt_executed: Option<bool> = None;

    let flush = |blocks: &mut Vec<CoverageStatementsBlock>,
                 cur_name: &mut Option<String>,
                 cur_src: &mut Option<String>,
                 cur_exec: &mut std::collections::BTreeSet<u32>,
                 cur_miss: &mut std::collections::BTreeSet<u32>| {
        if let Some(name) = cur_name.take() {
            blocks.push(CoverageStatementsBlock {
                name,
                source_uri: cur_src.take(),
                executed_lines: std::mem::take(cur_exec).into_iter().collect(),
                missed_lines: std::mem::take(cur_miss).into_iter().collect(),
            });
        }
    };

    for e in walk_xml(xml) {
        match e.name.as_str() {
            "statementsResponse" => {
                flush(
                    &mut blocks,
                    &mut cur_name,
                    &mut cur_src,
                    &mut cur_exec,
                    &mut cur_miss,
                );
                cur_name = Some(e.attr("name").unwrap_or("").to_string());
                cur_stmt_executed = None;
            }
            "link" if cur_name.is_some() && e.parent_is("statementsResponse") => {
                if e.attr("rel") == Some("http://www.sap.com/adt/relations/source") {
                    if let Some(href) = e.attr("href") {
                        cur_src = Some(href.to_string());
                    }
                }
            }
            "statement" if cur_name.is_some() => {
                let exec = e
                    .attr("executed")
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(0)
                    > 0;
                cur_stmt_executed = Some(exec);
            }
            "objectReference" if cur_name.is_some() && e.parent_is("statement") => {
                if let (Some(exec), Some(line)) =
                    (cur_stmt_executed, e.attr("uri").and_then(parse_start_line))
                {
                    if exec {
                        cur_exec.insert(line);
                    } else {
                        cur_miss.insert(line);
                    }
                }
            }
            _ => {}
        }
    }
    flush(
        &mut blocks,
        &mut cur_name,
        &mut cur_src,
        &mut cur_exec,
        &mut cur_miss,
    );
    blocks
}

async fn run_aunit_with_coverage(
    adt: &crate::adt::AdtEndpoint,
    objects: &[ObjectRef],
    include_statements: bool,
) -> Result<axum::response::Response, RfcError> {
    let uris = aunit_object_uris(objects)?;
    let run_xml = build_aunit_coverage_run_xml(&uris);

    let resp = adt
        .request_raw(
            axum::http::Method::POST,
            "abapunit/testruns",
            &[],
            Some(run_xml.as_bytes()),
            Some(AUNIT_TESTRUNS_CONTENT_TYPE),
            ACCEPT_AUNIT_TESTRUNS,
            &[],
            None,
            None,
        )
        .await?;
    let text = String::from_utf8_lossy(&resp.body).to_string();
    if !(200..300).contains(&resp.status) {
        return Err(adt_err(
            resp.status,
            &text,
            "执行 ABAP Unit (coverage) 失败",
        ));
    }

    let parsed = parse_aunit_results(&text)?;
    let measurement_id = extract_coverage_measurement_id(&text);

    let coverage_json = if let Some(mid) = measurement_id {
        let query_xml = build_coverage_query_xml(&uris);
        let m_resp = adt
            .request_raw(
                axum::http::Method::POST,
                &format!("runtime/traces/coverage/measurements/{mid}"),
                &[("withAdditionalTypeInfo", "true")],
                Some(query_xml.as_bytes()),
                Some("application/xml"),
                "application/xml",
                &[],
                None,
                None,
            )
            .await?;
        let m_xml = String::from_utf8_lossy(&m_resp.body).to_string();
        if !(200..300).contains(&m_resp.status) {
            return Err(adt_err(m_resp.status, &m_xml, "获取覆盖率度量失败"));
        }
        let meas = parse_coverage_measurements_xml(&m_xml);
        let summary = summarize_coverage_nodes(&meas.nodes);

        let statements = if include_statements {
            if let (Some(rid), false) = (&meas.bulk_result_id, meas.statement_uris.is_empty()) {
                let req_items: String = meas
                    .statement_uris
                    .iter()
                    .take(MAX_STATEMENT_URIS)
                    .map(|u| {
                        format!(
                            "<statementsRequest get=\"{}\"/>",
                            crate::objects::xml_attr_escape(u)
                        )
                    })
                    .collect();
                let bulk_xml = format!(
                    "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
                     <cov:statementsBulkRequest xmlns:cov=\"http://www.sap.com/adt/cov\">\n\
                     {req_items}\n\
                     </cov:statementsBulkRequest>"
                );
                let s_resp = adt
                    .request_raw(
                        axum::http::Method::POST,
                        &format!("runtime/traces/coverage/results/{rid}/statements"),
                        &[],
                        Some(bulk_xml.as_bytes()),
                        Some("application/xml"),
                        "application/xml",
                        &[],
                        None,
                        None,
                    )
                    .await?;
                let s_xml = String::from_utf8_lossy(&s_resp.body).to_string();
                if (200..300).contains(&s_resp.status) {
                    Some(parse_coverage_statements_xml(&s_xml))
                } else {
                    None
                }
            } else {
                Some(Vec::new())
            }
        } else {
            None
        };

        let mut cov = serde_json::json!({
            "measurement_id": mid,
            "summary": summary,
            "objects": meas.nodes,
        });
        if let Some(stmts) = statements {
            cov["statements"] = serde_json::to_value(stmts).unwrap_or_default();
        }
        Some(cov)
    } else {
        None
    };

    Ok(axum::Json(serde_json::json!({
        "summary": parsed.summary,
        "programs": parsed.programs,
        "alerts": parsed.alerts_flat,
        "coverage": coverage_json,
    }))
    .into_response())
}

// ========================================================================
// POST /api/atc/run —— ATC 代码检查
// ========================================================================

#[derive(serde::Deserialize)]
pub struct AtcBody {
    objects: Vec<ObjectRef>,
    /// 检查变体（缺省 → 读 atc/customizing 的 systemCheckVariant）
    #[serde(default)]
    variant: Option<String>,
    /// maximumVerdicts（默认 100）
    #[serde(default)]
    max_verdicts: Option<u32>,
    /// 结果是否包含已豁免 findings（默认不含）
    #[serde(default)]
    include_exempted: Option<bool>,
}

pub async fn atc_run_handler(
    sap: Sap,
    axum::Json(body): axum::Json<AtcBody>,
) -> Result<axum::response::Response, RfcError> {
    if body.objects.is_empty() {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: "objects 必填（至少一个 {type,name}）".into(),
            key: "ATC_OBJECTS_REQUIRED".into(),
        });
    }
    let max_verdicts = body.max_verdicts.unwrap_or(100).clamp(1, 10_000);
    let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;

    // ① 变体：显式 > customizing
    let variant = match body
        .variant
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(v) => v.to_string(),
        None => {
            let resp = adt
                .request_raw(
                    axum::http::Method::GET,
                    "atc/customizing",
                    &[],
                    None,
                    None,
                    "application/xml, application/vnd.sap.atc.customizing-v1+xml",
                    &[],
                    None,
                    None,
                )
                .await?;
            let text = String::from_utf8_lossy(&resp.body).to_string();
            if !(200..300).contains(&resp.status) {
                return Err(adt_err(resp.status, &text, "读取 ATC customizing 失败"));
            }
            walk_xml(&text)
                .into_iter()
                .find(|e| e.name == "property" && e.attr("name") == Some("systemCheckVariant"))
                .and_then(|e| e.attr("value").map(str::to_string))
                .filter(|s| !s.is_empty())
                .ok_or_else(|| RfcError {
                    code: -1,
                    status: 400,
                    message: "系统未配置默认检查变体——请显式传 variant（如 \"DEFAULT\"）".into(),
                    key: "ATC_VARIANT_REQUIRED".into(),
                })?
        }
    };

    // ② 建单：POST atc/worklists?checkVariant={v}（响应体就是 worklist id）
    let resp = adt
        .request_raw(
            axum::http::Method::POST,
            "atc/worklists",
            &[("checkVariant", &variant)],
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
        return Err(adt_err(resp.status, &text, "创建 ATC worklist 失败"));
    }
    let worklist_id = text.trim().to_string();
    if worklist_id.is_empty() {
        return Err(RfcError {
            code: -1,
            status: 502,
            message: "ATC worklist 创建响应为空".into(),
            key: "ATC_WORKLIST_ID_MISSING".into(),
        });
    }

    // ③ 执行：POST atc/runs?worklistId={id}
    let run_xml = build_atc_run_xml(&body.objects, max_verdicts)?;
    let resp = adt
        .request_raw(
            axum::http::Method::POST,
            "atc/runs",
            &[("worklistId", &worklist_id)],
            Some(run_xml.as_bytes()),
            Some("application/xml"),
            "application/xml",
            &[],
            None,
            None,
        )
        .await?;
    let text = String::from_utf8_lossy(&resp.body).to_string();
    if !(200..300).contains(&resp.status) {
        return Err(adt_err(resp.status, &text, "执行 ATC 检查失败"));
    }
    // worklistRun 里的 infos（NO_OBJS / TOOL_FAILURE 等）保留透出
    let run_infos = parse_run_infos(&text);

    // ④ 取结果
    let include_exempted = body.include_exempted.unwrap_or(false).to_string();
    let resp = adt
        .request_raw(
            axum::http::Method::GET,
            &format!("atc/worklists/{worklist_id}"),
            &[("includeExemptedFindings", &include_exempted)],
            None,
            None,
            "application/atc.worklist.v1+xml",
            &[],
            None,
            None,
        )
        .await?;
    let text = String::from_utf8_lossy(&resp.body).to_string();
    if !(200..300).contains(&resp.status) {
        return Err(adt_err(resp.status, &text, "读取 ATC worklist 失败"));
    }
    let (objects, total, by_priority) = parse_atc_worklist(&text);

    Ok(axum::Json(serde_json::json!({
        "variant": variant,
        "worklist_id": worklist_id,
        "objects": objects,
        "total_findings": total,
        "by_priority": by_priority,
        "infos": run_infos,
    }))
    .into_response())
}

/// 构造 atc:run 请求（对齐 fixtures_adt_atc.py 的 ADT_XML_ATC_RUN_REQUEST_*）。
fn build_atc_run_xml(objects: &[ObjectRef], max_verdicts: u32) -> Result<String, RfcError> {
    let mut refs = String::new();
    for o in objects {
        let name = o.name.trim();
        if name.is_empty() {
            return Err(RfcError {
                code: -1,
                status: 400,
                message: "objects[].name 不能为空".into(),
                key: "ATC_NAME_REQUIRED".into(),
            });
        }
        let lower = name.to_lowercase();
        let uri = match o.r#type.as_str() {
            "class" => format!("oo/classes/{lower}"),
            "interface" => format!("oo/interfaces/{lower}"),
            "program" => format!("programs/programs/{lower}"),
            "fugr" | "function-group" => format!("functions/groups/{lower}"),
            "package" => format!("packages/{}", crate::adt::encode_path_segment(&lower)),
            other => {
                return Err(RfcError {
                    code: -1,
                    status: 400,
                    message: format!(
                        "ATC 暂不支持对象类型 {other:?}——可用 class|interface|program|fugr|package"
                    ),
                    key: "ATC_TYPE_UNKNOWN".into(),
                })
            }
        };
        refs.push_str(&format!(
            "<adtcore:objectReference adtcore:uri=\"/sap/bc/adt/{uri}\" adtcore:name=\"{}\"/>",
            crate::objects::xml_attr_escape(&name.to_uppercase())
        ));
    }

    Ok(format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<atc:run xmlns:atc=\"http://www.sap.com/adt/atc\" maximumVerdicts=\"{max_verdicts}\">\n\
<objectSets xmlns:adtcore=\"http://www.sap.com/adt/core\">\n\
<objectSet kind=\"inclusive\">\n\
<adtcore:objectReferences>{refs}</adtcore:objectReferences>\n\
</objectSet>\n\
</objectSets>\n\
</atc:run>"
    ))
}

/// worklistRun 响应里的 infos（`<atcinfo:info><atcinfo:type>…` 子元素取文本）。
fn parse_run_infos(xml: &str) -> Vec<serde_json::Value> {
    let mut infos: Vec<serde_json::Value> = Vec::new();
    for e in walk_xml(xml) {
        match e.name.as_str() {
            "info" => infos.push(serde_json::json!({"type": "", "description": ""})),
            "type" if e.parent_is("info") => {
                if let Some(last) = infos.last_mut() {
                    last["type"] = serde_json::Value::String(e.text.clone());
                }
            }
            "description" if e.parent_is("info") => {
                if let Some(last) = infos.last_mut() {
                    last["description"] = serde_json::Value::String(e.text.clone());
                }
            }
            _ => {}
        }
    }
    infos.retain(|i| {
        i["type"] != serde_json::json!("") || i["description"] != serde_json::json!("")
    });
    infos
}

/// 解析 worklist：objects → findings；返回 (objects, total, by_priority)。
fn parse_atc_worklist(xml: &str) -> (Vec<serde_json::Value>, usize, serde_json::Value) {
    let elems = walk_xml(xml);
    let mut objects: Vec<serde_json::Value> = Vec::new();
    let mut cur_object: Option<serde_json::Map<String, serde_json::Value>> = None;
    let mut cur_findings: Vec<serde_json::Value> = Vec::new();
    let mut total = 0usize;
    let mut prios: std::collections::BTreeMap<String, usize> = Default::default();

    for e in &elems {
        match e.name.as_str() {
            "object" => {
                if let Some(mut o) = cur_object.take() {
                    o.insert(
                        "findings".into(),
                        serde_json::Value::Array(std::mem::take(&mut cur_findings)),
                    );
                    objects.push(serde_json::Value::Object(o));
                }
                let mut o = serde_json::Map::new();
                for k in ["uri", "type", "name", "packageName", "author"] {
                    if let Some(v) = e.attr(k) {
                        o.insert(k.to_string(), serde_json::Value::String(v.to_string()));
                    }
                }
                cur_object = Some(o);
            }
            "finding" => {
                total += 1;
                let prio = e.attr("priority").unwrap_or("").to_string();
                if !prio.is_empty() {
                    *prios.entry(prio.clone()).or_default() += 1;
                }
                let mut f = serde_json::Map::new();
                for k in [
                    "uri",
                    // quickfixInfo = 豁免申请的 markerId（abap-adt-api 契约：
                    // exemptions/apply 的 markerId 即 findings 的 quickfixInfo）
                    "quickfixInfo",
                    "location",
                    "priority",
                    "checkId",
                    "checkTitle",
                    "messageId",
                    "messageTitle",
                    "exemptionApproval",
                    "exemptionKind",
                ] {
                    if let Some(v) = e.attr(k) {
                        f.insert(k.to_string(), serde_json::Value::String(v.to_string()));
                    }
                }
                cur_findings.push(serde_json::Value::Object(f));
            }
            _ => {}
        }
    }
    if let Some(mut o) = cur_object.take() {
        o.insert("findings".into(), serde_json::Value::Array(cur_findings));
        objects.push(serde_json::Value::Object(o));
    }

    let by_priority: serde_json::Map<String, serde_json::Value> = prios
        .into_iter()
        .map(|(k, v)| (k, serde_json::json!(v)))
        .collect();
    (objects, total, serde_json::Value::Object(by_priority))
}

// ========================================================================
// ATC 豁免（v1.0.0 P1.2）——对标 abap-adt-mcp 的 atcExemptProposal /
// atcRequestExemption。契约（abap-adt-api atc.ts 逐字核对）：
// - 提案：GET /sap/bc/adt/atc/exemptions/apply?markerId={finding.quickfixInfo}
//   （Accept atc.xmpt.v1+xml + atc.xmptapp.v1+xml）→ exemptionApply/
//   exemptionProposal（finding 属性 + 文本子元素 + restriction）；
//   若返回 status{message,type} 则是消息文档（type=E → 业务错误）。
// - 提交：POST 同路径（Content-Type atc.xmptprop.v1+xml），body
//   <atcexmpt:exemptionProposal> 子元素按序：finding(string=marker)/package/
//   subObject/subObjectType/subObjectTypeDescr/objectTypeDescr/restriction/
//   approver/reason(FPOS|OTHR)/justification/notify/apprIsArea/checkClass/
//   validUntil；响应 status{message,type}，E → 失败。
// - **豁免不是所有 finding 都支持**：exemptionKind ""（none）→ supported:false。
// - 网关侧增强：POST 时服务端自己先拉提案并合并缺省字段（approver 等），
//   agent 只需给 approver/reason/justification 三件；approver 缺省且提案
//   也没有 → 503 ATC_EXEMPTION_NOT_CONFIGURED（ATC customizing 未配审批人）。
// ========================================================================

const EXEMPTION_PATH: &str = "atc/exemptions/apply";
const EXEMPTION_ACCEPT: &str = "application/atc.xmpt.v1+xml, application/atc.xmptapp.v1+xml";
const EXEMPTION_PROP_CT: &str = "application/atc.xmptprop.v1+xml";

/// 提案表单条目（finding 描述 + 可填字段 + 限制范围）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct ExemptionProposal {
    /// 该 finding 是否支持豁免（exemptionKind A=ATC 豁免 / I=内联豁免 / ""=不支持）
    pub supported: bool,
    pub exemption_kind: String,
    pub finding: serde_json::Value,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub package: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub sub_object: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub sub_object_type: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub object_type_descr: String,
    /// 默认审批人（空 = ATC customizing 未配置）
    pub approver: String,
    /// FPOS（误报）| OTHR（其他）| 空
    pub reason: String,
    pub justification: String,
    /// never | on_rejection | always
    pub notify: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub valid_until: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub check_class: String,
    pub restriction: serde_json::Value,
    /// 提案文档自带的提示消息（type 非 E 时）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proposal_message: Option<String>,
}

/// GET /api/atc/findings/{marker}/exemption —— 提案表单。
/// marker = worklist finding 的 `quickfixInfo`（/api/atc/run 结果里带）。
pub(crate) async fn exemption_proposal_handler(
    sap: Sap,
    axum::extract::Path(marker): axum::extract::Path<String>,
) -> Result<axum::Json<serde_json::Value>, RfcError> {
    crate::adt_caps::require_cap(&sap, "atc").await?;
    let proposal = fetch_exemption_proposal(&sap, &marker).await?;
    Ok(axum::Json(
        serde_json::to_value(&proposal).unwrap_or_default(),
    ))
}

#[derive(serde::Deserialize)]
pub struct ExemptionRequestBody {
    /// 审批人（缺省用提案默认；两者都空 → ATC_EXEMPTION_NOT_CONFIGURED）
    #[serde(default)]
    pub approver: Option<String>,
    /// FPOS = 误报 / OTHR = 其他（缺省用提案的 reason，再缺省 FPOS）
    #[serde(default)]
    pub reason: Option<String>,
    /// 豁免理由（提交给审批人的说明——必填语义，空串拒绝）
    pub justification: String,
    /// never | on_rejection | always（缺省用提案值，再缺省 never）
    #[serde(default)]
    pub notify: Option<String>,
    /// 豁免有效期（缺省透传提案的 validUntil）
    #[serde(default)]
    pub valid_until: Option<String>,
}

/// POST /api/atc/findings/{marker}/exemption —— 提交豁免申请（写：ATC 服务端
/// 状态变更；read_only 由中间件拦）。
pub(crate) async fn exemption_request_handler(
    sap: Sap,
    axum::extract::Path(marker): axum::extract::Path<String>,
    body: Option<axum::Json<ExemptionRequestBody>>,
) -> Result<axum::Json<serde_json::Value>, RfcError> {
    crate::adt_caps::require_cap(&sap, "atc").await?;
    let body = body.map(|axum::Json(b)| b).unwrap_or(ExemptionRequestBody {
        approver: None,
        reason: None,
        justification: String::new(),
        notify: None,
        valid_until: None,
    });
    if body.justification.trim().is_empty() {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: "justification 必填——豁免要给审批人一个理由（Clean Core 纪律）".into(),
            key: "EXEMPTION_JUSTIFICATION_REQUIRED".into(),
        });
    }
    let proposal = fetch_exemption_proposal(&sap, &marker).await?;
    if !proposal.supported {
        return Err(RfcError {
            code: -1,
            status: 422,
            message: "该 finding 不支持豁免（后端只返回状态消息，无可提交的豁免表单）".into(),
            key: "EXEMPTION_NOT_SUPPORTED".into(),
        });
    }

    let approver = body
        .approver
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| proposal.approver.clone());
    if approver.trim().is_empty() {
        return Err(RfcError {
            code: -1,
            status: 503,
            message: "审批人未配置：请求体没给 approver，提案默认审批人也为空——\
                      需先在 ATC customizing 里配置豁免审批人（事务 ATC）"
                .into(),
            key: "ATC_EXEMPTION_NOT_CONFIGURED".into(),
        });
    }
    let reason = body
        .reason
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| {
            if proposal.reason.is_empty() {
                "FPOS".to_string()
            } else {
                proposal.reason.clone()
            }
        });
    if !matches!(reason.as_str(), "FPOS" | "OTHR") {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: format!("reason 须为 FPOS（误报）或 OTHR（其他），收到 \"{reason}\""),
            key: "EXEMPTION_REASON_INVALID".into(),
        });
    }
    let notify = body
        .notify
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| {
            if proposal.notify.is_empty() {
                "never".to_string()
            } else {
                proposal.notify.clone()
            }
        });
    let valid_until = body
        .valid_until
        .clone()
        .unwrap_or_else(|| proposal.valid_until.clone());

    let xml = exemption_request_xml(
        &marker,
        &proposal,
        &approver,
        &reason,
        &body.justification,
        &notify,
        &valid_until,
    );
    let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
    let resp = adt
        .request_raw(
            axum::http::Method::POST,
            EXEMPTION_PATH,
            &[("markerId", marker.as_str())],
            Some(xml.as_bytes()),
            Some(EXEMPTION_PROP_CT),
            EXEMPTION_ACCEPT,
            &[],
            None,
            None,
        )
        .await?;
    let raw = String::from_utf8_lossy(&resp.body).to_string();
    if !(200..300).contains(&resp.status) {
        return Err(crate::explore::adt_err(
            resp.status,
            &raw,
            "提交豁免申请失败",
        ));
    }
    match parse_exemption_status(&strip_ns(&raw)) {
        (Some(message), Some(t)) if t.eq_ignore_ascii_case("E") => Err(RfcError {
            code: -1,
            status: 422,
            message: format!("SAP 拒绝豁免申请: {message}"),
            key: "EXEMPTION_REJECTED".into(),
        }),
        (message, status_type) => Ok(axum::Json(serde_json::json!({
            "submitted": true,
            "marker": marker,
            "approver": approver,
            "reason": reason,
            "notify": notify,
            "valid_until": valid_until,
            "message": message.unwrap_or_default(),
            "status": status_type.unwrap_or_default(),
            "hint": "申请已提交到审批人队列；审批结果在事务 ATC 的豁免收件箱，\
                     已豁免 finding 从 /api/atc/run 默认结果中消失（includeExemptedFindings 可见）",
        }))),
    }
}

/// 拉取并解析提案文档（GET/POST 两侧共用）。
async fn fetch_exemption_proposal(sap: &Sap, marker: &str) -> Result<ExemptionProposal, RfcError> {
    let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
    let resp = adt
        .request_raw(
            axum::http::Method::GET,
            EXEMPTION_PATH,
            &[("markerId", marker)],
            None,
            None,
            EXEMPTION_ACCEPT,
            &[],
            None,
            None,
        )
        .await?;
    let raw = String::from_utf8_lossy(&resp.body).to_string();
    if resp.status != 200 {
        return Err(crate::explore::adt_err(
            resp.status,
            &raw,
            "读取豁免提案失败",
        ));
    }
    let text = strip_ns(&raw);
    parse_exemption_proposal(&text)
}

/// 解析 exemptionApply 文档 → 提案表单（字符串扫描，与 quickfix.rs 同款姿态）。
/// 入口先剥命名空间前缀（真 A4H 文档全元素带 atcexmpt:/atcfinding:）。
pub(crate) fn parse_exemption_proposal(xml: &str) -> Result<ExemptionProposal, RfcError> {
    let xml = &strip_ns(xml);
    let decode = crate::quickfix::decode_entities;
    // status 消息分支：type=E → 业务错误原样上抛；其余 = 提案自带提示
    let status_seg = split_first_element(xml, "status");
    let mut proposal_message: Option<String> = None;
    if let Some(seg) = &status_seg {
        let msg = decode(&child_text(seg, "message"));
        let t = child_text(seg, "type");
        if t.eq_ignore_ascii_case("E") {
            return Err(RfcError {
                code: -1,
                status: 422,
                message: format!("SAP 返回豁免状态消息: {msg}"),
                key: "EXEMPTION_STATUS_ERROR".into(),
            });
        }
        proposal_message = Some(msg);
    }

    // 纯消息文档（有 status 非 E、无 exemptionProposal）：返回带消息的最小
    // 提案（supported=false——没有表单就没有可提交的东西），而非 502
    let seg = match split_first_element(xml, "exemptionProposal") {
        Some(seg) => seg,
        None => {
            return Ok(ExemptionProposal {
                supported: false,
                exemption_kind: String::new(),
                finding: serde_json::Value::Null,
                package: String::new(),
                sub_object: String::new(),
                sub_object_type: String::new(),
                object_type_descr: String::new(),
                approver: String::new(),
                reason: String::new(),
                justification: String::new(),
                notify: String::new(),
                valid_until: String::new(),
                check_class: String::new(),
                restriction: serde_json::Value::Null,
                proposal_message,
            });
        }
    };

    // finding 元素带属性开标签（<finding uri=... exemptionKind=...>），
    // 属性直接从 proposal 段提取；其子元素 quickfixes 同段提取
    let mut finding = serde_json::Map::new();
    for k in [
        "uri",
        "type",
        "name",
        "location",
        "processor",
        "lastChangedBy",
        "priority",
        "checkId",
        "checkTitle",
        "messageId",
        "messageTitle",
        "exemptionApproval",
        "exemptionKind",
        "checksum",
        "quickfixInfo",
    ] {
        if let Some(v) = quickfix_attr(&seg, "finding", k) {
            finding.insert(k.to_string(), serde_json::Value::String(decode(&v)));
        }
    }
    let qf = quickfix_attr(&seg, "quickfixes", "automatic")
        .map(|_| {
            serde_json::json!({
                "automatic": quickfix_attr(&seg, "quickfixes", "automatic").as_deref() == Some("true"),
                "manual": quickfix_attr(&seg, "quickfixes", "manual").as_deref() == Some("true"),
                "pseudo": quickfix_attr(&seg, "quickfixes", "pseudo").as_deref() == Some("true"),
            })
        })
        .unwrap_or(serde_json::Value::Null);
    finding.insert("quickfixes".into(), qf);

    let kind = quickfix_attr(&seg, "finding", "exemptionKind").unwrap_or_default();
    let seg_ref = &seg;
    let text = |tag: &str| decode(&child_text(seg_ref, tag));
    let restriction = serde_json::json!({
        "this_finding": {
            "enabled": quickfix_attr(seg_ref, "thisFinding", "enabled").as_deref() == Some("true"),
            "text": text("thisFinding"),
        },
        "range_of_findings": {
            "enabled": quickfix_attr(seg_ref, "rangeOfFindings", "enabled").as_deref() == Some("true"),
            "by_object": {
                "object": quickfix_attr(seg_ref, "restrictByObject", "object").unwrap_or_default(),
                "package": quickfix_attr(seg_ref, "restrictByObject", "package").unwrap_or_default(),
                "subobject": quickfix_attr(seg_ref, "restrictByObject", "subobject").unwrap_or_default(),
            },
            "by_check": {
                "check": quickfix_attr(seg_ref, "restrictByCheck", "check").unwrap_or_default(),
                "message": quickfix_attr(seg_ref, "restrictByCheck", "message").unwrap_or_default(),
            },
            // 816 核对（2026-12-23）：rangeOfFindings 还有第三个子元素
            // restrictByValidity——提交体缺它后端报 "System expected the element
            // restrictByValidity"（上游旧版 body 没有，不能照抄）
            "by_validity": {
                "unrestricted": quickfix_attr(seg_ref, "restrictByValidity", "unrestricted")
                    .unwrap_or_else(|| "true".into()),
                "date": quickfix_attr(seg_ref, "restrictByValidity", "date")
                    .unwrap_or_else(|| "true".into()),
                "component_release": quickfix_attr(seg_ref, "restrictByValidity", "component_release")
                    .unwrap_or_else(|| "true".into()),
                "support_package": quickfix_attr(seg_ref, "restrictByValidity", "support_package")
                    .unwrap_or_else(|| "true".into()),
                "text": text("restrictByValidity"),
            },
        },
    });

    Ok(ExemptionProposal {
        // 真 A4H 核对（2026-12-23）：未豁免 finding 的 exemptionKind 恰为空串，
        // 不能当 supported 门槛——有 exemptionProposal 表单（finding 在）即可提交
        supported: !finding.is_empty(),
        exemption_kind: kind,
        finding: serde_json::Value::Object(finding),
        package: text("package"),
        sub_object: text("subObject"),
        sub_object_type: text("subObjectType"),
        object_type_descr: text("objectTypeDescr"),
        approver: text("approver"),
        reason: text("reason"),
        justification: text("justification"),
        notify: text("notify"),
        valid_until: text("validUntil"),
        check_class: text("checkClass"),
        restriction,
        proposal_message,
    })
}

/// 解析提交响应的 status{message,type}。
pub(crate) fn parse_exemption_status(xml: &str) -> (Option<String>, Option<String>) {
    let xml = &strip_ns(xml);
    match split_first_element(xml, "status") {
        None => (None, None),
        Some(seg) => (
            Some(crate::quickfix::decode_entities(&child_text(
                &seg, "message",
            ))),
            Some(child_text(&seg, "type")),
        ),
    }
}

/// `<atcexmpt:exemptionProposal>` 请求体（子元素顺序照抄上游 atc.ts）。
/// restriction 回填提案值（缺省单 finding 限制）；非 ASCII 文本转数字实体
/// （上游 body 用 ASCII 编码——中文 justification 不转义会被 ICF 拒收）。
pub(crate) fn exemption_request_xml(
    marker: &str,
    proposal: &ExemptionProposal,
    approver: &str,
    reason: &str,
    justification: &str,
    notify: &str,
    valid_until: &str,
) -> String {
    let esc = xml_ascii_escape;
    let r = &proposal.restriction;
    let tf = &r["this_finding"];
    let rof = &r["range_of_findings"];
    let by_obj = &rof["by_object"];
    let by_chk = &rof["by_check"];
    let by_val = &rof["by_validity"];
    let attr_or = |v: &serde_json::Value, key: &str, dflt: &str| -> String {
        v.get(key)
            .and_then(|x| x.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(dflt)
            .to_string()
    };
    let enabled = |v: &serde_json::Value| {
        if v.as_bool().unwrap_or(false) {
            "true"
        } else {
            "false"
        }
    };
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
<atcexmpt:exemptionProposal xmlns:atcexmpt=\"http://www.sap.com/adt/atc/exemption\" \
xmlns:atcfinding=\"http://www.sap.com/adt/atc/finding\" \
xmlns:adtcore=\"http://www.sap.com/adt/core\">\
<atcexmpt:finding>{}</atcexmpt:finding>\
<atcexmpt:package>{}</atcexmpt:package>\
<atcexmpt:subObject>{}</atcexmpt:subObject>\
<atcexmpt:subObjectType>{}</atcexmpt:subObjectType>\
<atcexmpt:subObjectTypeDescr>{}</atcexmpt:subObjectTypeDescr>\
<atcexmpt:objectTypeDescr>{}</atcexmpt:objectTypeDescr>\
<atcexmpt:restriction><atcexmpt:thisFinding enabled=\"{}\">{}</atcexmpt:thisFinding>\
<atcexmpt:rangeOfFindings enabled=\"{}\">\
<atcexmpt:restrictByObject object=\"{}\" package=\"{}\" subobject=\"{}\"></atcexmpt:restrictByObject>\
<atcexmpt:restrictByCheck check=\"{}\" message=\"{}\"></atcexmpt:restrictByCheck>\
<atcexmpt:restrictByValidity unrestricted=\"{}\" date=\"{}\" component_release=\"{}\" support_package=\"{}\">{}</atcexmpt:restrictByValidity>\
</atcexmpt:rangeOfFindings></atcexmpt:restriction>\
<atcexmpt:approver>{}</atcexmpt:approver>\
<atcexmpt:reason>{}</atcexmpt:reason>\
<atcexmpt:justification>{}</atcexmpt:justification>\
<atcexmpt:notify>{}</atcexmpt:notify>\
<atcexmpt:apprIsArea></atcexmpt:apprIsArea>\
<atcexmpt:checkClass>{}</atcexmpt:checkClass>\
<atcexmpt:validUntil>{}</atcexmpt:validUntil>\
</atcexmpt:exemptionProposal>",
        esc(marker),
        esc(&proposal.package),
        esc(&proposal.sub_object),
        esc(&proposal.sub_object_type),
        esc(&proposal.sub_object_type),
        esc(&proposal.object_type_descr),
        enabled(tf.get("enabled").unwrap_or(&serde_json::Value::Bool(false))),
        esc(tf.get("text").and_then(|v| v.as_str()).unwrap_or("singlefinding")),
        enabled(rof.get("enabled").unwrap_or(&serde_json::Value::Bool(false))),
        esc(by_obj["object"].as_str().unwrap_or("")),
        esc(by_obj["package"].as_str().unwrap_or("")),
        esc(by_obj["subobject"].as_str().unwrap_or("")),
        esc(by_chk["check"].as_str().unwrap_or("")),
        esc(by_chk["message"].as_str().unwrap_or("")),
        esc(&attr_or(by_val, "unrestricted", "true")),
        esc(&attr_or(by_val, "date", "true")),
        esc(&attr_or(by_val, "component_release", "true")),
        esc(&attr_or(by_val, "support_package", "true")),
        esc(by_val["text"].as_str().filter(|s| !s.is_empty()).unwrap_or("unrestricted")),
        esc(approver),
        esc(reason),
        esc(justification),
        esc(notify),
        esc(&proposal.check_class),
        esc(valid_until),
    )
}

/// 内容级转义 + 非 ASCII → 数字实体（豁免 body 的 ASCII 安全形态）。
pub(crate) fn xml_ascii_escape(s: &str) -> String {
    let base = s
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    let mut out = String::with_capacity(base.len());
    for ch in base.chars() {
        if ch.is_ascii() {
            out.push(ch);
        } else {
            out.push_str(&format!("&#{};", ch as u32));
        }
    }
    out
}

// —— XML 小工具：复用 quickfix.rs 的字符串扫描（本文件薄封装）——

fn split_first_element(xml: &str, element: &str) -> Option<String> {
    crate::quickfix::split_elements(xml, element)
        .into_iter()
        .next()
}

/// 命名空间前缀剥离（豁免文档全元素带 `atcexmpt:`/`atcfinding:` 前缀——
/// 解析器按本地名匹配；上游 fast-xml-parser 同款 removeNSPrefix 语义）。
/// 只重写标签名（`<p:tag>`/`</p:tag>` → `<tag>`/`</tag>`），属性原样保留
/// （attr 查找 needle 是后缀子串，`adtcore:uri=` 含 `uri=` 照常命中）。
/// XML 文本中裸 `<` 非法（必为 &lt;），按字符扫描安全。
fn strip_ns(xml: &str) -> String {
    let b = xml.as_bytes();
    let is_name = |c: u8| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.' | b':');
    let mut out = String::with_capacity(xml.len());
    let mut i = 0usize;
    while i < b.len() {
        if b[i] == b'<' && b.get(i + 1) == Some(&b'/') {
            // 闭标签 </prefix:name
            let mut j = i + 2;
            while j < b.len() && is_name(b[j]) {
                j += 1;
            }
            let name = &xml[i + 2..j];
            let local = name.rsplit(':').next().unwrap_or(name);
            out.push_str("</");
            out.push_str(local);
            i = j;
        } else if b[i] == b'<' && b.get(i + 1).is_some_and(|c| is_name(*c)) {
            // 开标签 <prefix:name
            let mut j = i + 1;
            while j < b.len() && is_name(b[j]) {
                j += 1;
            }
            let name = &xml[i + 1..j];
            let local = name.rsplit(':').next().unwrap_or(name);
            out.push('<');
            out.push_str(local);
            i = j;
        } else {
            // 普通字符（含 <?xml 声明、属性区、文本）——逐字符拷贝
            let ch = xml[i..].chars().next().unwrap_or('<');
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn child_text(seg: &str, tag: &str) -> String {
    crate::quickfix::child_text(seg, tag)
}

fn quickfix_attr(seg: &str, tag: &str, attr: &str) -> Option<String> {
    crate::quickfix::attr_of(seg, tag, attr)
}

// ========================================================================
// 单测：解析器 + XML 构造（fixture 对齐 sapcli test/unit/fixtures_adt_*.py）
// ========================================================================

#[cfg(test)]
mod tests {
    use super::*;

    /// 真 A4H 816 核对 fixture（2026-12-23，原始前缀形态）：全元素带
    /// atcexmpt:/atcfinding: 前缀；exemptionKind/approver 为空串。
    /// 回归两点：① strip_ns 后解析器能出完整表单；② supported=true
    /// （有表单即可提交——exemptionKind 为空只是"尚未豁免"状态）。
    const EXEMPT_PROPOSAL_LIVE_XML: &str = r#"<?xml version="1.0" encoding="utf-8"?><atcexmpt:exemptionApply xmlns:atcexmpt="http://www.sap.com/adt/atc/exemption"><atcexmpt:exemptionProposal><atcfinding:finding adtcore:uri="/sap/bc/adt/atc/findings/itemid/46B832DFBC531FE1BFD1C69AC7128069/index/20" adtcore:type="CLAS" adtcore:name="ZCL_SFA_QFIX_TEST" atcfinding:location="/sap/bc/adt/oo/classes/zcl_sfa_qfix_test/source/main#type=CLAS%2FOM;name=RUN_IT;start=8" atcfinding:processor="DEVELOPER" atcfinding:lastChangedBy="DEVELOPER" atcfinding:priority="2" atcfinding:checkId="F8607CD40A0F8B30BDF8590205B306E8" atcfinding:checkTitle="Extended Program Check (SLIN)" atcfinding:messageId="0245" atcfinding:messageTitle="Exception handling for CX_.. is empty" atcfinding:exemptionApproval="-" atcfinding:exemptionKind="" atcfinding:checksum="1950166503" atcfinding:remarkText="" atcfinding:remarkLink="" atcfinding:quickfixInfo="atc:46B832DFBC531FE1BFD1C69AC7128069,20," xmlns:atcfinding="http://www.sap.com/adt/atc/finding" xmlns:adtcore="http://www.sap.com/adt/core"><atcfinding:quickfixes atcfinding:manual="false" atcfinding:automatic="false" atcfinding:pseudo="false" atcfinding:aiBasedQF="false" atcfinding:ai_enabled="false"/></atcfinding:finding><atcexmpt:package>$TMP</atcexmpt:package><atcexmpt:subObject>RUN_IT</atcexmpt:subObject><atcexmpt:subObjectType>METH</atcexmpt:subObjectType><atcexmpt:subObjectTypeDescr>Method</atcexmpt:subObjectTypeDescr><atcexmpt:objectTypeDescr>Class (ABAP Objects)</atcexmpt:objectTypeDescr><atcexmpt:restriction><atcexmpt:thisFinding enabled="true">true</atcexmpt:thisFinding><atcexmpt:rangeOfFindings enabled="true"><atcexmpt:restrictByObject subobject="false" object="true" package="true">object</atcexmpt:restrictByObject><atcexmpt:restrictByCheck message="true" check="true">message</atcexmpt:restrictByCheck><atcexmpt:restrictByValidity unrestricted="true" date="true" component_release="true" support_package="true">unrestricted</atcexmpt:restrictByValidity></atcexmpt:rangeOfFindings></atcexmpt:restriction><atcexmpt:approver/><atcexmpt:apprIsArea/><atcexmpt:reason/><atcexmpt:validity>U</atcexmpt:validity><atcexmpt:release>DEV</atcexmpt:release><atcexmpt:softwareComponent>LOCAL</atcexmpt:softwareComponent><atcexmpt:softwareComponentDescription>System Local Development (Standard)</atcexmpt:softwareComponentDescription><atcexmpt:justification/><atcexmpt:notify>on_rejection</atcexmpt:notify><atcexmpt:checkClass>CL_CI_TEST_EXTENDED_CHECK</atcexmpt:checkClass><atcexmpt:validUntil>9999-12-31</atcexmpt:validUntil><atcexmpt:supportPackage>0000</atcexmpt:supportPackage></atcexmpt:exemptionProposal></atcexmpt:exemptionApply>"#;

    #[test]
    fn exemption_proposal_parses_live_prefixed_doc() {
        let p = parse_exemption_proposal(EXEMPT_PROPOSAL_LIVE_XML).expect("应解析为完整提案");
        assert!(
            p.supported,
            "有表单即 supported（exemptionKind 空串是未豁免态）"
        );
        assert_eq!(p.package, "$TMP");
        assert_eq!(p.sub_object, "RUN_IT");
        assert_eq!(p.sub_object_type, "METH");
        assert_eq!(p.check_class, "CL_CI_TEST_EXTENDED_CHECK");
        assert_eq!(p.valid_until, "9999-12-31");
        assert_eq!(p.notify, "on_rejection");
        assert!(p.approver.is_empty(), "A4H 未配审批人");
        let f = &p.finding;
        assert_eq!(f["name"], "ZCL_SFA_QFIX_TEST");
        assert_eq!(f["type"], "CLAS");
        assert_eq!(f["priority"], "2");
        assert_eq!(f["checkTitle"], "Extended Program Check (SLIN)");
        assert_eq!(
            f["quickfixInfo"],
            "atc:46B832DFBC531FE1BFD1C69AC7128069,20,"
        );
        assert_eq!(f["quickfixes"]["automatic"], false);
        let r = &p.restriction;
        assert_eq!(r["this_finding"]["enabled"], true);
        assert_eq!(r["range_of_findings"]["by_object"]["object"], "true");
        assert_eq!(r["range_of_findings"]["by_check"]["message"], "true");
        assert_eq!(
            r["range_of_findings"]["by_validity"]["unrestricted"],
            "true"
        );
        assert_eq!(
            r["range_of_findings"]["by_validity"]["text"],
            "unrestricted"
        );
    }

    #[test]
    fn strip_ns_removes_element_prefixes_only() {
        let xml = r#"<a:x xmlns:a="urn:a" a:attr="v"><a:b>t</a:b></a:x>"#;
        let s = strip_ns(xml);
        assert!(s.contains(r#"<x xmlns:a="urn:a" a:attr="v">"#));
        assert!(s.contains("<b>"));
        assert!(s.contains("</b>"));
        assert!(s.contains("</x>"));
        assert_eq!(
            strip_ns("<?xml version=\"1.0\"?><p:root/>"),
            "<?xml version=\"1.0\"?><root/>"
        );
    }

    /// sapcli fixtures_adt_aunit.py 的 AUNIT_RESULTS_XML（截取结构完整的骨架）。
    /// 一个 program、两个 testClass、三个 method（fail/warn/pass）、
    /// 失败方法带 alert{title, details, stack}。
    const AUNIT_RESULTS_XML: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<aunit:runResult xmlns:aunit="http://www.sap.com/adt/aunit">
  <program adtcore:uri="/sap/bc/adt/oo/classes/zcl_hardcore" adtcore:type="CLAS/OC" adtcore:name="ZCL_HARDCORE" uriType="semantic" xmlns:adtcore="http://www.sap.com/adt/core">
    <testClasses>
      <testClass adtcore:name="LTCL_TEST" durationCategory="short" riskLevel="harmless" xmlns:adtcore="http://www.sap.com/adt/core">
        <testMethods>
          <testMethod adtcore:name="DO_THE_FAIL" executionTime="0.033" unit="s" xmlns:adtcore="http://www.sap.com/adt/core">
            <alerts>
              <alert kind="failedAssertion" severity="critical">
                <title>Critical Assertion Error: 'I am supposed to fail'</title>
                <details>
                  <detail text="True expected"/>
                </details>
                <stack>
                  <stackEntry adtcore:description="Include: ZCL_HARDCORE===CCAU Line: 19" xmlns:adtcore="http://www.sap.com/adt/core"/>
                </stack>
              </alert>
            </alerts>
          </testMethod>
          <testMethod adtcore:name="DO_THE_WARN" executionTime="0.033" unit="s" xmlns:adtcore="http://www.sap.com/adt/core">
            <alerts>
              <alert kind="failedAssertion" severity="tolerable">
                <title>Warning: 'I am supposed to warn'</title>
              </alert>
            </alerts>
          </testMethod>
          <testMethod adtcore:name="DO_THE_TEST" executionTime="0" unit="s" xmlns:adtcore="http://www.sap.com/adt/core"/>
        </testMethods>
      </testClass>
    </testClasses>
  </program>
</aunit:runResult>"#;

    #[test]
    fn aunit_results_parse_counts_and_alerts() {
        let parsed = parse_aunit_results(AUNIT_RESULTS_XML).expect("parse");
        let s = &parsed.summary;
        assert_eq!(s["tests"], serde_json::json!(3));
        assert_eq!(s["alerts"], serde_json::json!(2));
        assert_eq!(s["duration_secs"], serde_json::json!(0.066));
        // 扁平视图：归属字段齐全
        assert_eq!(parsed.alerts_flat.len(), 2);
        let fail = &parsed.alerts_flat[0];
        assert_eq!(fail.severity, "critical");
        assert_eq!(fail.program.as_deref(), Some("ZCL_HARDCORE"));
        assert_eq!(fail.test_class.as_deref(), Some("LTCL_TEST"));
        assert_eq!(fail.method.as_deref(), Some("DO_THE_FAIL"));
        assert_eq!(fail.details, vec!["True expected".to_string()]);
        assert_eq!(fail.stack.len(), 1);
        // 嵌套视图：program → class → method → alerts
        let programs = parsed.programs.as_array().expect("programs array");
        assert_eq!(programs.len(), 1);
        assert_eq!(programs[0]["name"], "ZCL_HARDCORE");
        let classes = programs[0]["test_classes"].as_array().unwrap();
        assert_eq!(classes.len(), 1);
        let methods = classes[0]["methods"].as_array().unwrap();
        assert_eq!(methods.len(), 3);
        // 失败挂在它自己的方法上（跨方法边界不泄漏）——warn 在 method[1]
        assert_eq!(methods[0]["alerts"].as_array().unwrap().len(), 1);
        assert_eq!(methods[0]["alerts"][0]["severity"], "critical");
        assert_eq!(methods[1]["alerts"][0]["severity"], "tolerable");
        assert_eq!(methods[2]["alerts"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn aunit_xml_builder_matches_sapcli_shape() {
        let objs = vec![
            ObjectRef {
                r#type: "class".into(),
                name: "cl_foo".into(),
            },
            ObjectRef {
                r#type: "program".into(),
                name: "zprog".into(),
            },
        ];
        let xml = build_aunit_run_xml(&objs).unwrap();
        assert!(xml.contains(r#"<aunit:run xmlns:aunit="http://www.sap.com/adt/api/aunit" title="Run" context="ABAP Unit Test Run">"#));
        assert!(xml.contains(
            r#"<aunit:scope ownTests="true" foreignTests="true" addForeignTestsAsPreview="true"/>"#
        ));
        assert!(
            xml.contains(r#"<aunit:riskLevel harmless="true" dangerous="true" critical="true"/>"#)
        );
        assert!(xml.contains(r#"xsi:type="osl:flatObjectSet">"#));
        assert!(xml.contains(r#"<osl:object name="CL_FOO" type="CLAS"/>"#));
        assert!(xml.contains(r#"<osl:object name="ZPROG" type="PROG"/>"#));
        // 包形态 → multiPropertySet
        let pkgs = vec![ObjectRef {
            r#type: "package".into(),
            name: "zpkg".into(),
        }];
        let xml = build_aunit_run_xml(&pkgs).unwrap();
        assert!(xml.contains(r#"xsi:type="osl:multiPropertySet">"#));
        assert!(xml.contains(r#"<osl:property key="package" value="ZPKG"/>"#));
    }

    /// sapcli fixtures_adt_atc.py 的 worklist fixture（2 对象、3 findings、1 空）。
    const ATC_WORKLIST_XML: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<atcworklist:worklist xmlns:atcworklist="http://www.sap.com/adt/atc/worklist" atcworklist:id="CB76" atcworklist:timestamp="2023-03-27T05:32:22Z" atcworklist:usedObjectSet="00" atcworklist:objectSetIsComplete="false">
    <atcworklist:objects>
        <atcobject:object xmlns:atcobject="http://www.sap.com/adt/atc/object" xmlns:adtcore="http://www.sap.com/adt/core" adtcore:uri="/sap/bc/adt/atc/objects/R3TR/APIS/OBJ1" adtcore:type="APIS" adtcore:name="OBJ1" adtcore:packageName="$TMP" atcobject:author="DEVELOPER">
            <atcobject:findings>
                <atcfinding:finding xmlns:atcfinding="http://www.sap.com/adt/atc/finding" adtcore:uri="/sap/bc/adt/atc/findings/itemid/A32/index/9" atcfinding:priority="1" atcfinding:checkId="005056AB" atcfinding:checkTitle="Test Environment (CHK_ZDM)" atcfinding:messageId="0898" atcfinding:messageTitle="Exception occurred" atcfinding:exemptionApproval="" atcfinding:exemptionKind="" xmlns:adtcore="http://www.sap.com/adt/core"/>
                <atcfinding:finding xmlns:atcfinding="http://www.sap.com/adt/atc/finding" adtcore:uri="/sap/bc/adt/atc/findings/itemid/A32/index/10" atcfinding:priority="2" atcfinding:checkId="005056AB" atcfinding:checkTitle="Test Environment (CHK_ZDM)" atcfinding:messageId="0899" atcfinding:messageTitle="Second message" atcfinding:exemptionApproval="" atcfinding:exemptionKind="" xmlns:adtcore="http://www.sap.com/adt/core"/>
                <atcfinding:finding xmlns:atcfinding="http://www.sap.com/adt/atc/finding" adtcore:uri="/x" atcfinding:priority="3" atcfinding:checkId="C2" atcfinding:checkTitle="Prio3" atcfinding:messageId="M" atcfinding:messageTitle="Prio three" atcfinding:exemptionApproval="" atcfinding:exemptionKind="" xmlns:adtcore="http://www.sap.com/adt/core"/>
            </atcobject:findings>
        </atcobject:object>
        <atcobject:object xmlns:atcobject="http://www.sap.com/adt/atc/object" xmlns:adtcore="http://www.sap.com/adt/core" adtcore:uri="/sap/bc/adt/atc/objects/R3TR/TABL/TBL1" adtcore:type="TABL" adtcore:name="TBL1" adtcore:packageName="$TMP" atcobject:author="DEVELOPER">
            <atcobject:findings/>
        </atcobject:object>
    </atcworklist:objects>
</atcworklist:worklist>"#;

    #[test]
    fn atc_worklist_parse_objects_and_priorities() {
        let (objects, total, by_priority) = parse_atc_worklist(ATC_WORKLIST_XML);
        assert_eq!(total, 3);
        assert_eq!(objects.len(), 2);
        assert_eq!(objects[0]["name"], "OBJ1");
        assert_eq!(objects[0]["packageName"], "$TMP");
        let findings = objects[0]["findings"].as_array().unwrap();
        assert_eq!(findings.len(), 3);
        assert_eq!(findings[0]["checkId"], "005056AB");
        assert_eq!(findings[0]["messageTitle"], "Exception occurred");
        assert_eq!(objects[1]["name"], "TBL1");
        assert_eq!(objects[1]["findings"].as_array().unwrap().len(), 0);
        assert_eq!(by_priority["1"], serde_json::json!(1));
        assert_eq!(by_priority["2"], serde_json::json!(1));
        assert_eq!(by_priority["3"], serde_json::json!(1));
    }

    #[test]
    fn atc_run_xml_matches_sapcli_fixture() {
        let objs = vec![ObjectRef {
            r#type: "class".into(),
            name: "zcl_z001_dpc".into(),
        }];
        let xml = build_atc_run_xml(&objs, 100).unwrap();
        // 对齐 fixtures_adt_atc.py 的 ADT_XML_ATC_RUN_REQUEST_CLASS（adtcore:name 大写）
        assert!(xml
            .contains(r#"<atc:run xmlns:atc="http://www.sap.com/adt/atc" maximumVerdicts="100">"#));
        assert!(xml.contains(r#"<objectSet kind="inclusive">"#));
        assert!(xml.contains(
            r#"adtcore:uri="/sap/bc/adt/oo/classes/zcl_z001_dpc" adtcore:name="ZCL_Z001_DPC""#
        ));
        // package URI 走 packages/ + percent 编码（$ → %24）
        let pkgs = vec![ObjectRef {
            r#type: "package".into(),
            name: "$iamtheking".into(),
        }];
        let xml = build_atc_run_xml(&pkgs, 69).unwrap();
        assert!(xml.contains(
            r#"adtcore:uri="/sap/bc/adt/packages/%24iamtheking" adtcore:name="$IAMTHEKING""#
        ));
        assert!(xml.contains(r#"maximumVerdicts="69""#));
    }

    #[test]
    fn atc_run_infos_parse() {
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<atcworklist:worklistRun xmlns:atcworklist="http://www.sap.com/adt/atc/worklist">
    <atcworklist:worklistId>ID1</atcworklist:worklistId>
    <atcworklist:infos>
        <atcinfo:info xmlns:atcinfo="http://www.sap.com/adt/atc/info">
            <atcinfo:type>NO_OBJS</atcinfo:type>
            <atcinfo:description>Selection does not contain objects</atcinfo:description>
        </atcinfo:info>
    </atcworklist:infos>
</atcworklist:worklistRun>"#;
        let infos = parse_run_infos(xml);
        assert_eq!(infos.len(), 1);
        assert_eq!(infos[0]["type"], "NO_OBJS");
        assert_eq!(
            infos[0]["description"],
            "Selection does not contain objects"
        );
    }

    #[test]
    fn coverage_extract_and_parse_a4h_fixtures() {
        let run_result = r#"<?xml version="1.0" encoding="utf-8"?>
<aunit:runResult xmlns:aunit="http://www.sap.com/adt/aunit">
  <external>
    <coverage adtcore:uri="/sap/bc/adt/runtime/traces/coverage/measurements/3279F0991F831FE1BBD7784888FB8069" xmlns:adtcore="http://www.sap.com/adt/core"/>
  </external>
</aunit:runResult>"#;
        assert_eq!(
            extract_coverage_measurement_id(run_result).as_deref(),
            Some("3279F0991F831FE1BBD7784888FB8069")
        );

        let meas_xml = r#"<?xml version="1.0" encoding="utf-8"?>
<cov:result name="ADT_ROOT_NODE" xmlns:cov="http://www.sap.com/adt/cov">
  <atom:link href="/sap/bc/adt/runtime/traces/coverage/results/RES123/statements" rel="http://www.sap.com/adt/relations/runtime/traces/coverage/results/bulkstatements" xmlns:atom="http://www.w3.org/2005/Atom"/>
  <nodes>
    <node>
      <adtcore:objectReference adtcore:uri="/sap/bc/adt/oo/classes/zcl_demo" adtcore:type="CLAS/OCP" adtcore:name="ZCL_DEMO" xmlns:adtcore="http://www.sap.com/adt/core"/>
      <coverages>
        <coverage type="branch" total="4" executed="2"/>
        <coverage type="procedure" total="2" executed="2"/>
        <coverage type="statement" total="10" executed="8"/>
      </coverages>
      <nodes>
        <node>
          <adtcore:objectReference adtcore:name="DO_WORK" adtcore:type="CLAS/OM" xmlns:adtcore="http://www.sap.com/adt/core"/>
          <coverages>
            <coverage type="statement" total="10" executed="8"/>
          </coverages>
          <atom:link href="/sap/bc/adt/runtime/traces/coverage/results/RES123/statements/ADT_ROOT_NODE/ZCL_DEMO/DO_WORK" rel="http://www.sap.com/adt/relations/runtime/traces/coverage/results/statements" xmlns:atom="http://www.w3.org/2005/Atom"/>
        </node>
      </nodes>
    </node>
  </nodes>
</cov:result>"#;
        let parsed = parse_coverage_measurements_xml(meas_xml);
        assert_eq!(parsed.bulk_result_id.as_deref(), Some("RES123"));
        assert_eq!(parsed.statement_uris.len(), 1);
        assert_eq!(parsed.nodes.len(), 1);
        assert_eq!(parsed.nodes[0].name, "ZCL_DEMO");
        assert_eq!(parsed.nodes[0].statement.as_ref().unwrap().percent, 80.0);
        assert_eq!(parsed.nodes[0].children.len(), 1);
        assert_eq!(parsed.nodes[0].children[0].name, "DO_WORK");
        let summary = summarize_coverage_nodes(&parsed.nodes);
        assert_eq!(summary["statement"]["percent"], 80.0);
        assert_eq!(summary["branch"]["percent"], 50.0);
        assert_eq!(summary["procedure"]["percent"], 100.0);

        let bulk_xml = r#"<?xml version="1.0" encoding="utf-8"?>
<cov:statementsBulkResponse xmlns:cov="http://www.sap.com/adt/cov">
  <cov:statementsResponse name="ZCL_DEMO.DO_WORK">
    <atom:link href="/sap/bc/adt/oo/classes/zcl_demo/source/main#start=32,7" rel="http://www.sap.com/adt/relations/source" xmlns:atom="http://www.w3.org/2005/Atom"/>
    <statement executed="1"><adtcore:objectReference adtcore:uri="/sap/bc/adt/oo/classes/zcl_demo/source/main#start=33,1;end=33,10" xmlns:adtcore="http://www.sap.com/adt/core"/></statement>
    <statement executed="0"><adtcore:objectReference adtcore:uri="/sap/bc/adt/oo/classes/zcl_demo/source/main#start=39,1;end=39,22" xmlns:adtcore="http://www.sap.com/adt/core"/></statement>
  </cov:statementsResponse>
</cov:statementsBulkResponse>"#;
        let stmts = parse_coverage_statements_xml(bulk_xml);
        assert_eq!(stmts.len(), 1);
        assert_eq!(stmts[0].name, "ZCL_DEMO.DO_WORK");
        assert_eq!(stmts[0].executed_lines, vec![33]);
        assert_eq!(stmts[0].missed_lines, vec![39]);
    }
}

// ========================================================================
// 豁免单测（P1.2）：提案解析（含 status 消息分支）+ 请求体构造（子元素
// 顺序照抄上游 atc.ts；中文 justification 转数字实体）
// ========================================================================

#[cfg(test)]
mod exemption_tests {
    use super::*;

    /// 完整提案 fixture（属性 + 文本子元素 + restriction）。
    const PROPOSAL_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<exemptionApply>
  <exemptionProposal>
    <finding xmlns:atcfinding="http://www.sap.com/adt/atc/finding" xmlns:adtcore="http://www.sap.com/adt/core"
      adtcore:uri="/sap/bc/adt/atc/findings/itemid/A32/index/9" adtcore:type="CLAS/OC" adtcore:name="ZCL_DEMO"
      atcfinding:location="ZCL_DEMO.CL_DO_WORK"
      atcfinding:processor="DEVUSER" atcfinding:lastChangedBy="DEVUSER" atcfinding:priority="1"
      atcfinding:checkId="005056AB" atcfinding:checkTitle="Test Env" atcfinding:messageId="0898"
      atcfinding:messageTitle="Exception occurred" atcfinding:exemptionApproval=""
      atcfinding:exemptionKind="A" atcfinding:checksum="AB12" atcfinding:quickfixInfo="QFIX-77">
      <quickfixes automatic="true" manual="false" pseudo="false"/>
    </finding>
    <package>ZDEMO_PKG</package>
    <subObject>CL_DO_WORK</subObject>
    <subObjectType>METH</subObjectType>
    <objectTypeDescr>Class</objectTypeDescr>
    <approver>APPROVER1</approver>
    <reason>FPOS</reason>
    <justification></justification>
    <notify>on_rejection</notify>
    <validUntil>2026-12-31</validUntil>
    <restriction>
      <thisFinding enabled="true">singlefinding</thisFinding>
      <rangeOfFindings enabled="false">
        <restrictByObject object="" package="" subobject=""></restrictByObject>
        <restrictByCheck check="" message=""></restrictByCheck>
      </rangeOfFindings>
    </restriction>
  </exemptionProposal>
</exemptionApply>"#;

    #[test]
    fn parses_proposal_with_finding_attrs_and_texts() {
        let p = parse_exemption_proposal(PROPOSAL_XML).unwrap();
        assert!(p.supported);
        assert_eq!(p.exemption_kind, "A");
        assert_eq!(p.finding["quickfixInfo"], "QFIX-77");
        assert_eq!(p.finding["checkTitle"], "Test Env");
        assert_eq!(p.finding["quickfixes"]["automatic"], true);
        assert_eq!(p.package, "ZDEMO_PKG");
        assert_eq!(p.sub_object, "CL_DO_WORK");
        assert_eq!(p.approver, "APPROVER1");
        assert_eq!(p.reason, "FPOS");
        assert_eq!(p.notify, "on_rejection");
        assert_eq!(p.valid_until, "2026-12-31");
        assert_eq!(p.restriction["this_finding"]["enabled"], true);
        assert_eq!(p.restriction["range_of_findings"]["enabled"], false);
        assert!(p.proposal_message.is_none());
    }

    #[test]
    fn empty_exemption_kind_means_unsupported() {
        // 语义修正（真 A4H 核对 2026-12-23）：exemptionKind 空串 = "尚未豁免"
        // 的正常态，表单照常可用——supported 只看有没有 exemptionProposal 表单
        let xml = PROPOSAL_XML.replace(
            "atcfinding:exemptionKind=\"A\"",
            "atcfinding:exemptionKind=\"\"",
        );
        let p = parse_exemption_proposal(&xml).unwrap();
        assert!(p.supported);
        assert_eq!(p.exemption_kind, "");
    }

    #[test]
    fn status_error_branch_raises_and_info_branch_passes() {
        let err_xml = r#"<exemptionApply><status><message>Exemption processing not active</message><type>E</type></status></exemptionApply>"#;
        let err = parse_exemption_proposal(err_xml).unwrap_err();
        assert_eq!(err.key, "EXEMPTION_STATUS_ERROR");
        assert!(err.message.contains("Exemption processing not active"));

        let info_xml = r#"<exemptionApply><status><message>already exempted</message><type>S</type></status></exemptionApply>"#;
        let p = parse_exemption_proposal(info_xml).unwrap();
        assert_eq!(p.proposal_message.as_deref(), Some("already exempted"));
    }

    #[test]
    fn request_xml_keeps_child_order_and_escapes_non_ascii() {
        let p = parse_exemption_proposal(PROPOSAL_XML).unwrap();
        let xml = exemption_request_xml(
            "QFIX-77",
            &p,
            "APPROVER1",
            "OTHR",
            "误报：遗留兼容代码",
            "always",
            "2027-06-30",
        );
        // 子元素顺序（finding → package → subObject → … → validUntil）
        let order = [
            "<atcexmpt:finding>QFIX-77</atcexmpt:finding>",
            "<atcexmpt:package>ZDEMO_PKG</atcexmpt:package>",
            "<atcexmpt:subObject>CL_DO_WORK</atcexmpt:subObject>",
            "<atcexmpt:approver>APPROVER1</atcexmpt:approver>",
            "<atcexmpt:reason>OTHR</atcexmpt:reason>",
            "<atcexmpt:notify>always</atcexmpt:notify>",
            "<atcexmpt:validUntil>2027-06-30</atcexmpt:validUntil>",
        ];
        let mut last = 0;
        for token in order {
            let pos = xml.find(token).unwrap_or_else(|| panic!("缺少 {token}"));
            assert!(pos > last, "子元素顺序错乱: {token}");
            last = pos;
        }
        // restriction 回填提案值
        assert!(xml.contains(
            "<atcexmpt:thisFinding enabled=\"true\">singlefinding</atcexmpt:thisFinding>"
        ));
        // 816 核对（2026-12-23）：restrictByValidity 是 rangeOfFindings 的
        // 第三子元素，缺了后端报 "System expected the element restrictByValidity"
        let rbv = xml
            .find("<atcexmpt:restrictByValidity")
            .unwrap_or_else(|| panic!("缺少 restrictByValidity"));
        let rbc = xml.find("<atcexmpt:restrictByCheck").unwrap();
        let rbo = xml.find("<atcexmpt:restrictByObject").unwrap();
        assert!(
            rbo < rbc && rbc < rbv,
            "rangeOfFindings 子元素顺序：object→check→validity"
        );
        assert!(xml.contains("unrestricted=\"true\""));
        assert!(xml.contains(">unrestricted</atcexmpt:restrictByValidity>"));
        // 中文 → 数字实体（ASCII 安全），& 不再裸出现于 justification 段
        assert!(
            xml.contains("&#35823;&#25253;"),
            "中文 justification 应转数字实体"
        );
    }

    #[test]
    fn parses_submit_status() {
        assert_eq!(
            parse_exemption_status(r#"<status><message>ok</message><type>S</type></status>"#),
            (Some("ok".into()), Some("S".into()))
        );
        assert_eq!(parse_exemption_status("<other/>"), (None, None));
    }

    #[test]
    fn worklist_finding_now_carries_uri_and_quickfix_info() {
        // parse_atc_worklist 的 fixture finding 带 adtcore:uri + quickfixInfo
        let xml = r#"<atcobject:findings xmlns:atcfinding="http://www.sap.com/adt/atc/finding" xmlns:adtcore="http://www.sap.com/adt/core">
<atcfinding:finding adtcore:uri="/sap/bc/adt/atc/findings/itemid/A32/index/9" atcfinding:priority="1" atcfinding:checkId="005" atcfinding:checkTitle="T" atcfinding:messageId="0898" atcfinding:messageTitle="E" atcfinding:exemptionApproval="" atcfinding:exemptionKind="A" atcfinding:quickfixInfo="QFIX-77"/>
</atcobject:findings>"#;
        let (objects, total, _) = parse_atc_worklist(&format!(
            r#"<worklist><object uri="/sap/bc/adt/oo/classes/zcl_demo" type="CLAS/OC" name="ZCL_DEMO" packageName="ZPKG">{xml}</object></worklist>"#
        ));
        assert_eq!(total, 1);
        let f = &objects[0]["findings"][0];
        assert_eq!(f["quickfixInfo"], "QFIX-77", "豁免 markerId 的来源");
        assert_eq!(f["uri"], "/sap/bc/adt/atc/findings/itemid/A32/index/9");
    }
}
