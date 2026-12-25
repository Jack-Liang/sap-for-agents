//! Functions API handler domain (`/api/functions/**`, `/api/ddic/**`, source
//! reads, `/api/table/read`, `/api/dumps/**`, dynamic OpenAPI operations).
//!
//! Split from `server.rs` (v0.25 optimization: server.rs had grown to 4,600 lines before the split — down to 2,065 after,
//! split by domain into `server_*.rs`, consistent with `rfc_server.rs` / `server_config.rs`).
//! Router assembly and the HTTP-level gates (read-only tiers, multi-system scope
//! rewrite) remain in `server.rs`; the blocking bridge, drain state and rate limiting
//! moved to `runtime.rs` (v0.25 layer-inversion fix). Handlers reference shared items
//! via `use crate::…`.

use crate::api::{
    direction_name, rfctype_name, DdicTypeResponse, FieldDef, FieldSemanticsResponse,
    FixedValueDto, FunctionDocResponse, FunctionInterface, FunctionParam, ParamDoc,
    SearchFunctionEntry, SearchResponse,
};
use crate::connection::get_field_infos;
use crate::error::RfcError;
use crate::runtime::run_blocking;
use crate::systems::{Sap, SystemHandle};
use axum::response::IntoResponse;
use axum::Json;
use std::sync::Arc;

// ========================================================================
// 面向 AI 的元数据查询 handler（端点 ①~⑤）
// ========================================================================

/// GET /api/openapi?functions=A,B —— 动态 OpenAPI 规范。
///
/// 静态规范（GET /openapi.json，免鉴权）只能把 /api/rfc 描述成泛型调用；
/// 本端点按 `functions` 列表拉取各函数的 DDIC 接口元数据，为每个函数生成
/// 指向 `POST /api/functions/{name}/invoke` 的**类型化 operation**（参数名/
/// 类型/长度/嵌套字段全部展开），合并进完整规范返回。单个函数接口读取失败
/// 时生成带错误说明的占位 operation（缺口可见，不吞错）。
#[derive(serde::Deserialize)]
pub(crate) struct DynamicSpecQuery {
    /// 逗号分隔的函数名列表；缺省 = 注册表目录模式（全部 published 条目）
    functions: Option<String>,
}

/// functions 列表上限：防止一次请求拖垮元数据拉取
const DYNAMIC_SPEC_MAX_FUNCTIONS: usize = 50;

pub(crate) async fn openapi_dynamic_handler(
    sap: Sap,
    axum::extract::Query(q): axum::extract::Query<DynamicSpecQuery>,
    req: axum::extract::Request,
) -> Result<Json<serde_json::Value>, RfcError> {
    // Host 提取器在 axum 0.8 被移除（移至 axum-extra）；不引新依赖，
    // 手动读 Host 头——与 index_handler/openapi_handler 同一策略
    let host = req
        .headers()
        .get(axum::http::header::HOST)
        .and_then(|h| h.to_str().ok())
        .unwrap_or("127.0.0.1:3000")
        .to_string();
    let auth_enabled = crate::auth::is_enabled();
    // 无 functions → 注册表目录模式：published 条目的平坦调用 operation
    //（契约按需派生 + 代际/TTL 缓存，见 openapi::registry_ops）
    let given = q.functions.as_deref().map(str::trim).unwrap_or("");
    if given.is_empty() {
        // 注册表目录模式按条目 system 各自取接口（openapi 模块持有启动期注入的
        // 多系统注册表；目录由后台 watcher 预热维护）
        let ops = crate::openapi::registry_ops().await;
        let mut spec = crate::openapi::build_spec(&format!("http://{host}"), auth_enabled);
        if let Some(paths) = spec["paths"].as_object_mut() {
            for (path, op) in ops.iter() {
                paths.insert(path.clone(), op.clone());
            }
        }
        spec["info"]["description"] = serde_json::json!(format!(
            "{} — This document additionally contains the API registry service catalog \
             (each published entry maps to POST /api/invokes/{{alias}}, flat JSON in/out).",
            spec["info"]["description"].as_str().unwrap_or_default()
        ));
        return Ok(Json(spec));
    }
    let names: Vec<String> = given
        .split(',')
        .map(|s| s.trim().to_uppercase())
        .filter(|s| !s.is_empty())
        .collect();
    if names.is_empty() {
        return Err(RfcError {
            code: -1,
            status: 400,
            message:
                "functions 不能为空（逗号分隔的函数名列表，如 STFC_CONNECTION,BAPI_USER_GETLIST）"
                    .into(),
            key: "SPEC_FUNCTIONS_EMPTY".into(),
        });
    }
    if names.len() > DYNAMIC_SPEC_MAX_FUNCTIONS {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: format!(
                "functions 一次最多 {} 个（收到 {}），请分批生成",
                DYNAMIC_SPEC_MAX_FUNCTIONS,
                names.len()
            ),
            key: "SPEC_TOO_MANY".into(),
        });
    }
    for n in &names {
        crate::api::validate_func_name(n)?;
    }

    // (函数名, Ok<(path, operation)> | Err(错误消息))：单函数失败不拖垮整个规范
    let spec_sys = sap.arc();
    let results: Vec<(String, (String, serde_json::Value))> =
        run_blocking(Arc::clone(&spec_sys), move |conn| {
            let ops: Vec<(String, (String, serde_json::Value))> = names
                .iter()
                .map(|n| {
                    let r = collect_function_params(&spec_sys, conn, n);
                    let op = match r {
                        Ok(view) => crate::openapi::function_operation(n, &view.params),
                        Err(e) => crate::openapi::function_operation_failed(n, &e.message),
                    };
                    (n.clone(), op)
                })
                .collect();
            Ok(ops)
        })
        .await?;

    let mut spec = crate::openapi::build_spec(&format!("http://{host}"), crate::auth::is_enabled());
    if let Some(paths) = spec["paths"].as_object_mut() {
        for (_name, (path, op)) in results {
            paths.insert(path, op);
        }
    }
    spec["info"]["description"] = serde_json::json!(format!(
        "{} — This document additionally contains typed operations generated from \
?functions= (each maps to POST /api/functions/{{name}}/invoke).",
        spec["info"]["description"].as_str().unwrap_or_default()
    ));
    Ok(Json(spec))
}

/// 默认语言（settings 热态，启动取自 SAP_LANG；PUT /api/settings 可热改）。
/// 端点⑤④可用 ?lang= 覆盖。
pub(crate) fn default_lang() -> String {
    crate::settings::current().lang.clone()
}

/// 把 ParamInfo 转成 FieldDef，STRUCTURE/TABLE 类型递归展开子字段（深度上限由 get_field_infos 的句柄链决定）。
pub(crate) fn param_info_to_field_def(
    p: &crate::connection::ParamInfo,
) -> Result<FieldDef, RfcError> {
    let fields = if p.type_ == crate::ffi::RFCTYPE_TABLE || p.type_ == crate::ffi::RFCTYPE_STRUCTURE
    {
        if let Some(handle) = p.type_desc_handle {
            // SAFETY: handle 来自刚拉取的有效元数据，连接仍有效
            let subs = unsafe { get_field_infos(handle) }?;
            let defs: Vec<FieldDef> = subs
                .iter()
                .map(|sf| FieldDef {
                    name: sf.name.clone(),
                    type_name: rfctype_name(sf.type_),
                    length: sf.char_length,
                    decimals: sf.decimals,
                    description: sf.parameter_text.clone(),
                    fields: None, // 深度递归由 metadata 缓存负责；此处仅展开一层供 AI 快速预览
                })
                .collect::<Vec<_>>();
            Some(defs)
        } else {
            None
        }
    } else {
        None
    };
    Ok(FieldDef {
        name: p.name.clone(),
        type_name: rfctype_name(p.type_),
        length: p.char_length,
        decimals: p.decimals,
        description: p.parameter_text.clone(),
        fields,
    })
}

/// GET /api/functions/{name}[/doc|/source] 的统一入口。
/// 命名空间函数名自带斜杠（如 /SDF/X），通配路由整段捕获后在此按尾部拆分分发；
/// 原始斜杠（/api/functions//SDF/X）与 %2F 编码两种 URL 形式均能命中。
/// 小写 /doc、/source 不会出现在合法函数名中（SAP 函数名为大写），按尾部识别是安全的。
pub(crate) async fn function_route_dispatcher(
    sap: Sap,
    axum::extract::Path(name): axum::extract::Path<String>,
    axum::extract::Query(q): axum::extract::Query<LangQuery>,
) -> axum::response::Response {
    use axum::extract::{Path, Query};
    if let Some(base) = name.strip_suffix("/doc").filter(|b| !b.is_empty()) {
        return function_doc_handler(sap, Path(base.to_string()), Query(q))
            .await
            .into_response();
    }
    if let Some(base) = name.strip_suffix("/source").filter(|b| !b.is_empty()) {
        return function_source_handler(sap, Path(base.to_string()), q.prologue.clone())
            .await
            .into_response();
    }
    if let Some(base) = name.strip_suffix("/where-used").filter(|b| !b.is_empty()) {
        return function_where_used_handler(sap, Path(base.to_string()), Query(q))
            .await
            .into_response();
    }
    function_interface_handler(sap, Path(name))
        .await
        .into_response()
}

/// ⑮ GET /api/functions/:name/where-used —— 查函数被谁使用（CROSS 使用索引）。
///
/// 主通道：经典 **CROSS 表**（TYPE='F'，SE37 where-used 的数据源之一，
/// 企业系统常年维护，对 remote 与否无要求；ADT 数据预览通道读）。ADT 不可用
/// 或读取失败时回退 REPOSITORY_ENVIRONMENT_SET_RFC 环境引擎——注意那是
/// **出向**环境（"对象用了谁"），对 FUNC 目标多数系统返回空；响应带
/// `channel` 字段标注实际通道（`cross_osql` / `rfc_environment`）。
/// 空结果附 note（真无调用方 / 索引未覆盖），不是错误。
pub(crate) async fn function_where_used_handler(
    sap: Sap,
    axum::extract::Path(name): axum::extract::Path<String>,
    axum::extract::Query(q): axum::extract::Query<LangQuery>,
) -> Result<Json<serde_json::Value>, RfcError> {
    crate::api::validate_func_name(&name)?;
    let max = q.max.unwrap_or(200).min(2000);
    let resp_name = name.clone();
    let wu_sys = sap.arc();
    let (usages, channel) = match sap.adt.as_ref() {
        Some(adt) => match crate::discovery::read_where_used_cross(adt, &resp_name, max).await {
            Ok(rows) => (rows, "cross_osql"),
            Err(_) => (rfc_where_used(&wu_sys, &name, max).await, "rfc_environment"),
        },
        None => (rfc_where_used(&wu_sys, &name, max).await, "rfc_environment"),
    };
    let mut body = serde_json::json!({
        "name": resp_name,
        "count": usages.len(),
        "usages": usages,
        "channel": channel,
    });
    if usages.is_empty() {
        body["note"] = serde_json::json!(match channel {
            "cross_osql" =>
                "No entries in the CROSS usage index for this function. Either truly unused, or the usage index has not been rebuilt to cover it. Fall back to POST /api/objects/grep (full-text search) for caller hunting.",
            _ =>
                "No usages found. Either truly unused, or the RFC environment engine does not answer inbound usage for functions on this system (it reports outbound environments). The CROSS channel was unavailable — check adt capability.",
        });
    }
    Ok(Json(body))
}

/// 回退通道：REPOSITORY_ENVIRONMENT_SET_RFC 环境引擎（阻塞 RFC 调用壳）。
async fn rfc_where_used(
    sys: &Arc<SystemHandle>,
    name: &str,
    max: usize,
) -> Vec<crate::discovery::WhereUsedEntry> {
    let wu_sys = Arc::clone(sys);
    let lookup = name.to_string();
    run_blocking(Arc::clone(&wu_sys), move |conn| {
        crate::discovery::read_where_used(&wu_sys.meta, conn, &lookup, max)
    })
    .await
    .unwrap_or_default()
}

/// ① GET /api/functions/:name —— 查函数完整接口（参数/类型/方向/嵌套字段）
pub(crate) async fn function_interface_handler(
    sap: Sap,
    axum::extract::Path(name): axum::extract::Path<String>,
) -> Result<Json<FunctionInterface>, RfcError> {
    crate::api::validate_func_name(&name)?;
    let req_name = name.clone();
    let iface_sys = sap.arc();
    let result = run_blocking(Arc::clone(&iface_sys), move |conn| {
        collect_function_params(&iface_sys, conn, &name)
    })
    .await?;
    Ok(Json(FunctionInterface {
        name: req_name,
        params: result.params,
        interface_via: Some(result.via),
    }))
}

/// 接口视图：参数列表 + 服务通道。
///
/// - `via = "fii"`：`FUNCTION_IMPORT_INTERFACE` 服务器端实时读（v0.15 起），
///   签名变更（含 SE37 手改、删库重建）即时可见；
/// - `via = "sdk"`：SDK 描述符（进程级缓存）——FII 不可用时的降级通道。
#[derive(Debug)]
pub(crate) struct InterfaceView {
    pub params: Vec<FunctionParam>,
    pub via: &'static str,
}

/// 拉取函数参数元数据（契约面：接口端点 / 平坦调用 / OpenAPI / MCP 共用）。
///
/// 优先 FII 实时读，再与 SDK 描述符视图**合并**：SDK 认识（同名同方向）的
/// 参数保留其精确类型/长度/嵌套字段，SDK 不认识的（签名刚变更、描述符缓存
/// 未跟上）做尽力映射。FII 失败（除「函数不存在」外）降级为纯 SDK 通道，
/// 即 v0.14 及之前的行为。DDIC 解析用 `sys` 自己的元数据缓存（按系统隔离）。
pub(crate) fn collect_function_params(
    sys: &SystemHandle,
    conn: &crate::connection::RfcConnection,
    name: &str,
) -> Result<InterfaceView, RfcError> {
    match crate::discovery::read_function_interface_rfc(&sys.meta, conn, name) {
        Ok((raw, docu)) => {
            // SDK 视图拿不到（如非远程函数的描述符、通讯故障）就全走尽力映射
            let sdk = conn.get_param_infos(name).ok();
            let params = merge_interface(sdk.as_deref(), &raw, &docu, &|t| {
                sys.meta.get_type_fields(conn, t).ok()
            });
            Ok(InterfaceView { params, via: "fii" })
        }
        Err(e) if e.key == "FU_NOT_FOUND" => Err(e),
        Err(e) => {
            tracing::warn!(
                func = %name,
                key = %e.key,
                error = %e.message,
                "FII 接口读取失败，降级 SDK 描述符通道"
            );
            Ok(InterfaceView {
                params: collect_function_params_sdk(conn, name)?,
                via: "sdk",
            })
        }
    }
}

/// 纯 SDK 描述符通道（v0.14 行为，FII 不可用时的降级路径）。
pub(crate) fn collect_function_params_sdk(
    conn: &crate::connection::RfcConnection,
    name: &str,
) -> Result<Vec<FunctionParam>, RfcError> {
    let param_infos = conn.get_param_infos(name)?;
    Ok(param_infos
        .iter()
        .map(param_info_to_function_param)
        .collect())
}

/// SDK ParamInfo → FunctionParam（类型/长度/嵌套字段精确，一层展开）。
pub(crate) fn param_info_to_function_param(p: &crate::connection::ParamInfo) -> FunctionParam {
    FunctionParam {
        name: p.name.clone(),
        type_name: rfctype_name(p.type_),
        direction: direction_name(p.direction),
        length: p.char_length,
        decimals: p.decimals,
        optional: p.optional,
        default: p.default_value.clone(),
        description: p.parameter_text.clone(),
        fields: param_info_to_field_def(p).ok().and_then(|f| f.fields),
    }
}

/// FII 实时视图与 SDK 描述符视图的合并（纯函数，单测锁定）。
///
/// - 同名**同方向**的参数：用 SDK 块——marshaling 走 SDK，它的类型信息精确；
/// - FII 独有的参数（SDK 缓存未跟上）：`fresh_param` 尽力映射。
///
/// `ddic`：DDIC 类型名 → 字段列表解析器（结构/表返回非空，数据元素返回空，
/// 未知类型 None）——传入闭包以便单测注入，生产路径走 metadata::get_type_fields。
pub(crate) fn merge_interface(
    sdk: Option<&[crate::connection::ParamInfo]>,
    raw: &[crate::discovery::RawInterfaceParam],
    docu: &std::collections::HashMap<String, String>,
    ddic: &dyn Fn(&str) -> Option<Vec<crate::metadata::TypeFieldMeta>>,
) -> Vec<FunctionParam> {
    raw.iter()
        .map(|r| {
            let precise = sdk.and_then(|infos| {
                infos
                    .iter()
                    .find(|p| p.name == r.name && direction_name(p.direction) == r.direction)
            });
            match precise {
                Some(p) => param_info_to_function_param(p),
                None => fresh_param(r, docu, ddic),
            }
        })
        .collect()
}

/// 描述追加类型引用备注（"TYPE X" / "LIKE T-F"），非空时以 " · " 连接。
pub(crate) fn append_note(description: &mut String, note: &str) {
    if description.is_empty() {
        *description = note.to_string();
    } else {
        description.push_str(" · ");
        description.push_str(note);
    }
}

/// ABAP 内建类型字面量（FII 的 TYP/DBFIELD 列）→ 展示用的 (类型名, 字符长度)。
/// 仅覆盖 RFC 接口里能出现的具体内建类型；数据元素名（FLAG、BAPI*...）不在此列。
pub(crate) fn abap_builtin_type(lit: &str) -> Option<(&'static str, usize)> {
    let lit = lit.trim().to_ascii_uppercase();
    Some(match lit.as_str() {
        "I" | "INT4" | "B" | "S" | "INT1" | "INT2" => ("INT", 0),
        "INT8" => ("INT8", 0),
        "F" => ("FLOAT", 0),
        "P" => ("BCD", 0),
        "D" => ("DATE", 8),
        "T" => ("TIME", 6),
        "N" => ("NUMC", 0),
        "X" | "XSTRING" => ("BYTE", 0),
        "C" => ("CHAR", 0),
        "STRING" => ("STRING", 0),
        _ => return None,
    })
}

/// FII 独有参数的尽力映射。类型推断优先级：
/// 1. LIKE 表-字段（`BAPIBNAME-BAPIBNAME`）：拆开查表字段，类型/长度精确；
/// 2. ABAP 内建字面量（I/STRING/D/...）；
/// 3. DDIC 对象解析：≥1 字段 → STRUCTURE/TABLE（附字段清单），
///    0 字段或解析失败 → 数据元素标量，type 显示 `ELEMENT`、引用名进描述
///    （精确类型待 SDK 视图跟上（网关重启）后自然出现）。
pub(crate) fn fresh_param(
    r: &crate::discovery::RawInterfaceParam,
    docu: &std::collections::HashMap<String, String>,
    ddic: &dyn Fn(&str) -> Option<Vec<crate::metadata::TypeFieldMeta>>,
) -> FunctionParam {
    let mut param = FunctionParam {
        name: r.name.clone(),
        type_name: "ELEMENT",
        direction: r.direction,
        length: 0,
        decimals: 0,
        optional: r.optional,
        default: r.default.clone(),
        description: docu.get(&r.name).cloned().unwrap_or_default(),
        fields: None,
    };
    // 引用名：LIKE/结构引用（DBFIELD/DBSTRUCT）优先，其次 TYPE 引用（TYP）
    let like = r.dbfield.trim();
    let typ = r.typ.trim();
    let ref_name = if like.is_empty() { typ } else { like };
    if ref_name.is_empty() {
        return param;
    }
    // LIKE 表-字段
    if let Some((tab, fld)) = ref_name.split_once('-') {
        if let Some(fs) = ddic(tab) {
            if let Some(f) = fs.iter().find(|f| f.name.eq_ignore_ascii_case(fld)) {
                param.type_name = rfctype_name(f.type_);
                param.length = f.char_length;
                param.decimals = f.decimals;
                append_note(&mut param.description, &format!("LIKE {ref_name}"));
                return param;
            }
        }
    }
    // 内建字面量
    if let Some((tn, len)) = abap_builtin_type(ref_name) {
        param.type_name = tn;
        param.length = len;
        return param;
    }
    // DDIC 对象：结构/表类型（≥1 字段）或数据元素（0 字段）
    let is_table = r.direction == "TABLES";
    match ddic(ref_name) {
        Some(fs) if !fs.is_empty() => {
            param.type_name = if is_table { "TABLE" } else { "STRUCTURE" };
            param.fields = Some(fs.iter().map(FieldDef::from_type_field).collect());
            append_note(
                &mut param.description,
                &format!("{} {ref_name}", if is_table { "TABLE OF" } else { "TYPE" }),
            );
        }
        _ => {
            append_note(&mut param.description, &format!("TYPE {ref_name}"));
        }
    }
    param
}

/// ② POST /api/functions/search —— 搜索函数模块
#[derive(serde::Deserialize)]
pub(crate) struct SearchRequest {
    /// 函数名通配符，如 "BAPI_USER_*"
    #[serde(default)]
    pattern: String,
    /// 函数组过滤（可选）
    #[serde(default)]
    group: String,
    /// 最多返回条数，默认 50
    #[serde(default)]
    max_results: Option<usize>,
}
/// ② POST /api/functions/search —— 搜索函数模块
pub(crate) async fn search_functions_handler(
    sap: Sap,
    req: Result<Json<SearchRequest>, axum::extract::rejection::JsonRejection>,
) -> Result<Json<SearchResponse>, RfcError> {
    let Json(req) = req.map_err(|r| RfcError {
        code: -1,
        status: r.status().as_u16(),
        message: r.body_text(),
        key: "JSON_INVALID".into(),
    })?;
    // 空 pattern 校验：pattern + group 都空 → 拒绝（防无意义枚举全库）
    if req.pattern.trim().is_empty() && req.group.trim().is_empty() {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: "pattern 和 group 不能同时为空（至少提供一个过滤条件）".into(),
            key: "PATTERN_EMPTY".into(),
        });
    }
    let max = req.max_results.unwrap_or(50).min(500);
    let pattern = req.pattern.clone();
    let src_sys = sap.arc();
    let functions = run_blocking(Arc::clone(&src_sys), move |conn| {
        crate::discovery::search_functions(&src_sys.meta, conn, &req.pattern, &req.group, max)
    })
    .await?;
    let count = functions.len();
    let functions = functions
        .into_iter()
        .map(|f| SearchFunctionEntry {
            name: f.name,
            group: f.group,
            description: f.description,
        })
        .collect();
    Ok(Json(SearchResponse {
        pattern,
        count,
        functions,
    }))
}

/// ③ GET /api/ddic/type/:name —— 查 DDIC 结构/表的字段定义
pub(crate) async fn ddic_type_handler(
    sap: Sap,
    axum::extract::Path(name): axum::extract::Path<String>,
) -> Result<Json<DdicTypeResponse>, RfcError> {
    let req_name = name.clone();
    let meta_sys = sap.arc();
    let result = run_blocking(Arc::clone(&meta_sys), move |conn| {
        meta_sys.meta.get_type_fields(conn, &name)
    })
    .await?;
    let fields = result.iter().map(FieldDef::from_type_field).collect();
    Ok(Json(DdicTypeResponse {
        name: req_name,
        fields,
    }))
}

/// ④ GET /api/ddic/field/:table/:field —— 查字段的语义元数据（数据元素/域/固定值）
#[derive(serde::Deserialize)]
pub(crate) struct LangQuery {
    #[serde(default)]
    lang: Option<String>,
    /// /source 端点专用：是否附依赖签名前言（"true"/"1"）
    #[serde(default)]
    prologue: Option<String>,
    /// /where-used 端点专用：最多返回条数（默认 200，上限 2000）
    #[serde(default)]
    max: Option<usize>,
}
/// ④ GET /api/ddic/field/:table/:field —— 查字段的语义元数据（数据元素/域/固定值）
pub(crate) async fn ddic_field_handler(
    sap: Sap,
    axum::extract::Path((table, field)): axum::extract::Path<(String, String)>,
    axum::extract::Query(q): axum::extract::Query<LangQuery>,
) -> Result<Json<FieldSemanticsResponse>, RfcError> {
    let lang = q.lang.unwrap_or_else(default_lang);
    let req_table = table.clone();
    let df_sys = sap.arc();
    let sem = run_blocking(Arc::clone(&df_sys), move |conn| {
        crate::discovery::read_ddic_field_info(&df_sys.meta, conn, &table, &field, &lang)
    })
    .await?;
    Ok(Json(FieldSemanticsResponse {
        table: req_table,
        field: sem.field,
        data_element: sem.data_element,
        domain: sem.domain,
        check_table: sem.check_table,
        description: sem.description,
        medium_label: sem.medium_label,
        fixed_values: sem
            .fixed_values
            .into_iter()
            .map(|fv| FixedValueDto {
                value: fv.value,
                text: fv.text,
            })
            .collect(),
    }))
}

/// ⑥ `GET /api/functions/:name/source` —— 读函数 ABAP 源代码（调 `RPY_FUNCTIONMODULE_READ`）
/// `?prologue=true` 时附带依赖签名前言：扫描源码里的 `CALL FUNCTION 'X'`，
/// 逐个取其接口，内联成紧凑签名块（ABAP 注释风格，可直接粘贴到源码上方），
/// 让调用方一次拿到「源码 + 依赖契约」，省去 N 次接口往返。
///
/// RFC 读取失败（非 NOT_FOUND，典型如 FL 180「Source wider than 72 char」）
/// 自动降级 ADT 通道：`RFC_FUNCTION_SEARCH` 反解组名 →
/// `/sap/bc/adt/functions/groups/{组}/fmodules/{名}/source/main`。
/// 响应的 `source_via` 字段标明来源（`rfc` / `adt`）。
pub(crate) async fn function_source_handler(
    sap: Sap,
    axum::extract::Path(name): axum::extract::Path<String>,
    prologue: Option<String>,
) -> Result<Json<serde_json::Value>, RfcError> {
    crate::api::validate_func_name(&name)?;
    let want_prologue = matches!(prologue.as_deref(), Some("true") | Some("1"));

    let lookup = name.clone();
    let fs_sys = sap.arc();
    let (lines, via) = match run_blocking(Arc::clone(&fs_sys), move |conn| {
        crate::discovery::read_function_source(&fs_sys.meta, conn, &lookup)
    })
    .await
    {
        Ok(lines) => (lines, "rfc"),
        Err(rfc_err) => {
            if !crate::discovery::should_fallback_to_adt(&rfc_err) {
                return Err(rfc_err);
            }
            // 组名反解失败或 ADT 也读不到 → 保留原 RFC 错误（信息量更大）
            let group = {
                let lookup = name.clone();
                let grp_sys = sap.arc();
                match run_blocking(Arc::clone(&grp_sys), move |conn| {
                    crate::discovery::resolve_function_group(&grp_sys.meta, conn, &lookup)
                })
                .await
                {
                    Ok(g) => g,
                    Err(e) => {
                        tracing::warn!(key = %e.key, "ADT 降级：函数组反解失败，返回原 RFC 错误");
                        return Err(rfc_err);
                    }
                }
            };
            tracing::info!(
                key = %rfc_err.key,
                status = rfc_err.status,
                msg = %rfc_err.message,
                group = %group,
                "RPY 读函数源码失败，降级 ADT 通道"
            );
            let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
            match adt.read_fm_source(&group, &name).await {
                Ok(lines) => (lines, "adt"),
                Err(e) => {
                    tracing::warn!(key = %e.key, "ADT 降级读也失败，返回原 RFC 错误");
                    return Err(rfc_err);
                }
            }
        }
    };

    // prologue 扫描是纯函数；接口读取走 C API（get_param_infos），不受 RPY 限制
    let prologue_json = if want_prologue {
        let deps = crate::discovery::scan_called_functions(&lines, &name, 30);
        let deps_found = deps.len();
        let p = run_blocking(sap.arc(), move |conn| {
            Ok(crate::discovery::build_function_prologue(conn, &deps))
        })
        .await?;
        Some(serde_json::json!({
            "deps_found": deps_found,
            "resolved": p.resolved,
            "failed": p.failed,
            "text": p.text,
        }))
    } else {
        None
    };

    let count = lines.len();
    let mut body = serde_json::json!({
        "name": name,
        "count": count,
        "source_via": via,
        "lines": lines,
    });
    if let Some(p) = prologue_json {
        body["prologue"] = p;
    }
    Ok(Json(body))
}

/// ⑦ `GET /api/programs/:name/source` —— 读 ABAP 程序源代码（调 `RPY_PROGRAM_READ`，含 include/报表）。
/// 与函数源码同理：RFC 失败（非 NOT_FOUND）自动降级 ADT
/// `/sap/bc/adt/programs/programs/{名}/source/main`，`source_via` 标明来源。
pub(crate) async fn program_source_handler(
    sap: Sap,
    axum::extract::Path(name): axum::extract::Path<String>,
) -> Result<Json<serde_json::Value>, RfcError> {
    crate::api::validate_func_name(&name)?;
    let lookup = name.clone();
    let ps_sys = sap.arc();
    let (lines, via) = match run_blocking(Arc::clone(&ps_sys), move |conn| {
        crate::discovery::read_program_source(&ps_sys.meta, conn, &lookup)
    })
    .await
    {
        Ok(lines) => (lines, "rfc"),
        Err(rfc_err) => {
            if !crate::discovery::should_fallback_to_adt(&rfc_err) {
                return Err(rfc_err);
            }
            tracing::info!(
                key = %rfc_err.key,
                status = rfc_err.status,
                msg = %rfc_err.message,
                "RPY 读程序源码失败，降级 ADT 通道"
            );
            let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
            match adt.read_program_source(&name).await {
                Ok(lines) => (lines, "adt"),
                Err(e) => {
                    tracing::warn!(key = %e.key, "ADT 降级读也失败，返回原 RFC 错误");
                    return Err(rfc_err);
                }
            }
        }
    };
    let count = lines.len();
    Ok(Json(serde_json::json!({
        "name": name,
        "count": count,
        "source_via": via,
        "lines": lines,
    })))
}

/// 读 SAP 透明表数据的请求体。
#[derive(serde::Deserialize)]
pub(crate) struct TableReadRequest {
    /// 表名（如 T000、USR01）
    table: String,
    /// 要查的字段名（必填，决定列顺序 + 字段名映射）
    fields: Vec<String>,
    /// WHERE 条件（ABAP Open SQL 片段，每段一行；空 = 无过滤）
    #[serde(default, rename = "where")]
    where_clauses: Vec<String>,
    /// 最多返回行数（默认 1000，上限 10000，防全表）
    #[serde(default)]
    rowcount: Option<u32>,
    /// 字段分隔符（解析用，建议罕见字符；默认 \u0001 避免值冲突）
    #[serde(default)]
    delimiter: Option<String>,
}

/// ⑧ `POST /api/table/read` —— 读 SAP 透明表数据（封装 RFC_READ_TABLE，用 ET_DATA 避免截断）
pub(crate) async fn table_read_handler(
    sap: Sap,
    req: Result<Json<TableReadRequest>, axum::extract::rejection::JsonRejection>,
) -> Result<Json<serde_json::Value>, RfcError> {
    let Json(req) = req.map_err(|r| RfcError {
        code: -1,
        status: r.status().as_u16(),
        message: r.body_text(),
        key: "JSON_INVALID".into(),
    })?;
    if req.table.trim().is_empty() {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: "table 不能为空".into(),
            key: "TABLE_EMPTY".into(),
        });
    }
    // 策略护栏（v1.0.0 P4.12）：表黑/白名单
    crate::policy::ensure_table_allowed(&sap, &req.table)?;
    if req.fields.is_empty() {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: "fields 不能为空（必须指定要查的字段）".into(),
            key: "FIELDS_EMPTY".into(),
        });
    }
    let rowcount = req.rowcount.unwrap_or(1000).min(10000);
    let delimiter = req
        .delimiter
        .as_deref()
        .and_then(|s| s.chars().next())
        .unwrap_or('\u{1}');
    let (table, fields) = (req.table.clone(), req.fields.clone());
    let tr_sys = sap.arc();
    let rows = run_blocking(Arc::clone(&tr_sys), move |conn| {
        crate::discovery::read_table(
            &tr_sys.meta,
            conn,
            &req.table,
            &req.fields,
            &req.where_clauses,
            rowcount,
            delimiter,
        )
    })
    .await?;
    Ok(Json(
        serde_json::json!({"table": table, "fields": fields, "count": rows.len(), "rows": rows}),
    ))
}

// ========================================================================
// ABAP 短转储（ST22）结构化 handler（端点 ⑨~⑪）
// ========================================================================

/// `/api/dumps` 系列查询参数。
#[derive(serde::Deserialize)]
pub(crate) struct DumpsQuery {
    /// 起始时间（UTC `yyyyMMddHHmmss`，透传给 ADT 让其服务端翻页）
    #[serde(default)]
    from: Option<String>,
    /// 结束时间（同上）
    #[serde(default)]
    to: Option<String>,
    /// 最多处理条数（默认 100，上限 1000；grouped 在截断后聚合）
    #[serde(default)]
    limit: Option<usize>,
}

/// 校验 `yyyyMMddHHmmss`（14 位数字）。
pub(crate) fn validate_dump_stamp(s: &str) -> Result<(), RfcError> {
    if s.len() == 14 && s.bytes().all(|b| b.is_ascii_digit()) {
        Ok(())
    } else {
        Err(RfcError {
            code: -1,
            status: 400,
            message: format!(
                "from/to 须为 14 位数字时间戳 yyyyMMddHHmmss（UTC），收到: {}",
                s
            ),
            key: "DUMP_QUERY_INVALID".into(),
        })
    }
}

/// ⑨ `GET /api/dumps` —— 短转储列表（ADT Atom feed 解析为结构化条目，newest-first）。
/// 每条含 error_type / program / user / at / message / key，key 可接 `/api/dumps/{key}/detail`。
pub(crate) async fn dumps_list_handler(
    sap: Sap,
    axum::extract::Query(q): axum::extract::Query<DumpsQuery>,
) -> Result<Json<serde_json::Value>, RfcError> {
    let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
    let limit = q.limit.unwrap_or(100).clamp(1, 1000);
    if let Some(v) = q.from.as_deref() {
        validate_dump_stamp(v)?;
    }
    if let Some(v) = q.to.as_deref() {
        validate_dump_stamp(v)?;
    }
    let mut dumps = crate::dumps::fetch_feed(adt, q.from.as_deref(), q.to.as_deref()).await?;
    dumps.truncate(limit);
    Ok(Json(
        serde_json::json!({"count": dumps.len(), "dumps": dumps}),
    ))
}

/// ⑩ `GET /api/dumps/grouped` —— 按 (错误类型, 终止程序) 聚合，
/// 回答「什么在反复失败」。组按条数降序，`latest_key` 可直接接详情端点。
pub(crate) async fn dumps_grouped_handler(
    sap: Sap,
    axum::extract::Query(q): axum::extract::Query<DumpsQuery>,
) -> Result<Json<serde_json::Value>, RfcError> {
    let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
    let limit = q.limit.unwrap_or(100).clamp(1, 1000);
    if let Some(v) = q.from.as_deref() {
        validate_dump_stamp(v)?;
    }
    if let Some(v) = q.to.as_deref() {
        validate_dump_stamp(v)?;
    }
    let mut dumps = crate::dumps::fetch_feed(adt, q.from.as_deref(), q.to.as_deref()).await?;
    dumps.truncate(limit);
    let groups = crate::dumps::group_dumps(&dumps);
    Ok(Json(
        serde_json::json!({"count": groups.len(), "groups": groups}),
    ))
}

/// ⑪ `GET /api/dumps/{key}/detail` —— 单个转储的结构化详情（头表/终止点/调用栈）。
/// key 取列表返回的 `key` 字段；原始 `%20` 编码或解码形态均可。
/// 路由是通配捕获（key 本身可含 `/`），此处剥掉文档形态的尾部 `/detail`。
pub(crate) async fn dump_detail_handler(
    sap: Sap,
    axum::extract::Path(key): axum::extract::Path<String>,
) -> Result<Json<crate::dumps::DumpDetail>, RfcError> {
    let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
    let key = key.strip_suffix("/detail").unwrap_or(&key);
    let detail = crate::dumps::fetch_detail(adt, key).await?;
    Ok(Json(detail))
}

/// ⑤ GET /api/functions/:name/doc —— 查函数文档（短文本 + SE37 长文本 + 参数说明）
pub(crate) async fn function_doc_handler(
    sap: Sap,
    axum::extract::Path(name): axum::extract::Path<String>,
    axum::extract::Query(q): axum::extract::Query<LangQuery>,
) -> Result<Json<FunctionDocResponse>, RfcError> {
    crate::api::validate_func_name(&name)?;
    let lang = q.lang.unwrap_or_else(default_lang);
    let doc_sys = sap.arc();
    let result = run_blocking(Arc::clone(&doc_sys), move |conn| {
        // 先取参数描述（parameterText 作为参数文档），同时取短文本
        let param_infos = conn.get_param_infos(&name)?;
        let parameter_docs: Vec<ParamDoc> = param_infos
            .iter()
            .filter(|p| !p.parameter_text.is_empty())
            .map(|p| ParamDoc {
                name: p.name.clone(),
                text: p.parameter_text.clone(),
            })
            .collect();
        // 函数级 short_text 无可靠来源（SAP 元数据里只有参数级 parameterText），
        // 不用首个参数描述冒充函数说明；留空，由 long_text / parameter_docs 提供信息。
        let short_text = String::new();
        // 读 SE37 长文档（失败降级为空 + warning）
        let doc =
            crate::discovery::read_function_doc(&doc_sys.meta, conn, &name, &lang, &short_text)?;
        Ok(FunctionDocResponse {
            name: name.clone(),
            short_text: doc.short_text,
            long_text: doc.long_text,
            warning: doc.warning,
            parameter_docs,
        })
    })
    .await?;
    Ok(Json(result))
}

#[cfg(test)]
mod tests {
    use super::*;
    // ====================================================================

    use crate::connection::ParamInfo;
    use crate::discovery::RawInterfaceParam;
    use crate::metadata::TypeFieldMeta;

    fn sdk_param(name: &str, type_: i32, direction: i32) -> ParamInfo {
        ParamInfo {
            name: name.into(),
            type_,
            char_length: 0,
            direction,
            decimals: 0,
            optional: true,
            parameter_text: format!("sdk text {name}"),
            default_value: String::new(),
            type_desc_handle: None,
        }
    }

    fn raw(name: &str, direction: &'static str, dbfield: &str, typ: &str) -> RawInterfaceParam {
        RawInterfaceParam {
            name: name.into(),
            direction,
            dbfield: dbfield.into(),
            typ: typ.into(),
            optional: true,
            default: String::new(),
        }
    }

    /// DDIC 解析桩：预置类型名 → 字段列表（None = 未知类型，空 vec = 数据元素）。
    fn stub_ddic<'a>(
        map: &'a [(&'a str, Vec<&'a str>)],
    ) -> impl Fn(&str) -> Option<Vec<TypeFieldMeta>> + 'a {
        move |t| {
            map.iter()
                .find(|(n, _)| n.eq_ignore_ascii_case(t))
                .map(|(_, fs)| {
                    fs.iter()
                        .map(|f| TypeFieldMeta {
                            name: f.to_string(),
                            type_: crate::ffi::rfctype::CHAR,
                            char_length: 10,
                            decimals: 0,
                            description: String::new(),
                            sub_fields: None,
                        })
                        .collect()
                })
        }
    }

    #[test]
    fn merge_prefers_sdk_block_for_known_params() {
        let sdk = vec![
            sdk_param(
                "IV_A",
                crate::ffi::rfctype::INT,
                crate::ffi::RFC_DIRECTION_IMPORT,
            ),
            sdk_param(
                "EV_SUM",
                crate::ffi::rfctype::INT,
                crate::ffi::RFC_DIRECTION_EXPORT,
            ),
        ];
        let rawv = vec![
            raw("IV_A", "IMPORT", "", "I"),
            raw("EV_SUM", "EXPORT", "", "I"),
            raw("IV_NEW", "IMPORT", "", "STRING"),
        ];
        let merged = merge_interface(Some(&sdk), &rawv, &Default::default(), &|_| None);
        assert_eq!(merged.len(), 3);
        // SDK 认识的：精确块（类型 + 描述文本来自 SDK）
        let iv_a = merged.iter().find(|p| p.name == "IV_A").unwrap();
        assert_eq!(iv_a.type_name, "INT");
        assert_eq!(iv_a.description, "sdk text IV_A");
        // SDK 不认识的：尽力映射（内建字面量 STRING）
        let iv_new = merged.iter().find(|p| p.name == "IV_NEW").unwrap();
        assert_eq!(iv_new.type_name, "STRING");
    }

    #[test]
    fn merge_falls_back_to_fresh_when_direction_differs() {
        // 同名但方向变了（IMPORT→EXPORT）：说明签名变过，不能信 SDK 块
        let sdk = vec![sdk_param(
            "CH_X",
            crate::ffi::rfctype::INT,
            crate::ffi::RFC_DIRECTION_IMPORT,
        )];
        let rawv = vec![raw("CH_X", "EXPORT", "", "I")];
        let merged = merge_interface(Some(&sdk), &rawv, &Default::default(), &|_| None);
        assert_eq!(merged[0].type_name, "INT");
        assert_eq!(merged[0].direction, "EXPORT");
        assert_eq!(merged[0].description, "", "SDK 文本不应跟过来");
    }

    #[test]
    fn merge_without_sdk_maps_everything_fresh() {
        let rawv = vec![raw("IV_A", "IMPORT", "", "I")];
        let merged = merge_interface(None, &rawv, &Default::default(), &|_| None);
        assert_eq!(merged[0].type_name, "INT");
    }

    #[test]
    fn fresh_param_like_table_field_resolves_precisely() {
        let r = raw("USERNAME", "IMPORT", "BAPIBNAME-BAPIBNAME", "");
        let p = fresh_param(
            &r,
            &Default::default(),
            &stub_ddic(&[("BAPIBNAME", vec!["BAPIBNAME"])]),
        );
        assert_eq!(p.type_name, "CHAR");
        assert_eq!(p.length, 10);
        assert!(p.description.contains("LIKE BAPIBNAME-BAPIBNAME"));
    }

    #[test]
    fn fresh_param_table_param_gets_row_fields() {
        let r = raw("T_ROWS", "TABLES", "ZAGW_ROW_T", "");
        let p = fresh_param(
            &r,
            &Default::default(),
            &stub_ddic(&[("ZAGW_ROW_T", vec!["F1", "F2"])]),
        );
        assert_eq!(p.type_name, "TABLE");
        let fields = p.fields.as_ref().unwrap();
        assert_eq!(
            fields.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(),
            ["F1", "F2"]
        );
        assert!(p.description.contains("TABLE OF ZAGW_ROW_T"));
    }

    #[test]
    fn fresh_param_struct_and_element_fallback() {
        // 结构（TYPE 引用走 TYP 列，DBFIELD 为空）
        let s = raw("ES_HDR", "EXPORT", "", "ZAGW_HDR");
        let p = fresh_param(
            &s,
            &Default::default(),
            &stub_ddic(&[("ZAGW_HDR", vec!["A", "B"])]),
        );
        assert_eq!(p.type_name, "STRUCTURE");
        assert_eq!(p.fields.as_ref().unwrap().len(), 2);

        // 数据元素（0 字段）→ ELEMENT 标量，引用名进描述
        let e = raw("IV_FLAG2", "IMPORT", "", "ZAGW_FLAG");
        let p = fresh_param(
            &e,
            &Default::default(),
            &stub_ddic(&[("ZAGW_FLAG", vec![])]),
        );
        assert_eq!(p.type_name, "ELEMENT");
        assert!(p.fields.is_none());
        assert!(p.description.contains("TYPE ZAGW_FLAG"));

        // P_DOCU 短文本与类型备注拼接
        let mut docu = std::collections::HashMap::new();
        docu.insert("IV_FLAG2".to_string(), "双精度标志".to_string());
        let p = fresh_param(&e, &docu, &stub_ddic(&[("ZAGW_FLAG", vec![])]));
        assert_eq!(p.description, "双精度标志 · TYPE ZAGW_FLAG");
    }

    #[test]
    fn abap_builtin_literals_map() {
        assert_eq!(abap_builtin_type("I"), Some(("INT", 0)));
        assert_eq!(abap_builtin_type("int8"), Some(("INT8", 0)));
        assert_eq!(abap_builtin_type("D"), Some(("DATE", 8)));
        assert_eq!(abap_builtin_type("T"), Some(("TIME", 6)));
        assert_eq!(abap_builtin_type("string"), Some(("STRING", 0)));
        assert_eq!(abap_builtin_type("xstring"), Some(("BYTE", 0)));
        assert_eq!(abap_builtin_type("FLAG"), None, "数据元素不算内建");
        assert_eq!(abap_builtin_type("BAPIRET2"), None);
    }
}
