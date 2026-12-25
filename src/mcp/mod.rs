//! MCP（Model Context Protocol）服务器：`POST /mcp`。
//!
//! 让 Claude 等原生说 MCP 的 Agent 直接把本网关挂载为工具服务器，
//! 无需任何 HTTP 胶水。协议层为**手写的 JSON-RPC 2.0 子集**（零新依赖，
//! 与手写 OpenAPI 规范同一哲学）：
//!
//! - 传输：Streamable HTTP 的无状态模式——单条 JSON 消息一次 POST，
//!   响应即回（不做 SSE 流、不持会话；GET /mcp 按规范返回 405）
//! - 方法：`initialize` / `notifications/*` / `ping` / `tools/list` / `tools/call`
//! - 通知（无 id 的消息）按规范回 202 空体
//! - 版本协商：请求版本在白名单内则回显，否则回落本服最新支持版本
//!   （2025-06-18 起工具结果附 structuredContent，按 `MCP-Protocol-Version`
//!   请求头逐请求判定——无状态模式没有会话记忆）
//!
//! 工具面 = 网关既有能力的薄封装（读元数据 + 读源码 + 读转储 + 通用调用 +
//! 语法检查 + 写编排 write_source/edit_code/create_object），全部复用
//! server/discovery/objects 的内部入口，行为与 REST 端点完全一致（含超时、
//! 连接池重试、审计环与 rc 指标——invoke_rfc 与 /api/rfc 共用同一路径）。
//!
//! 挂在 api 路由上：与 /api/* 同一套鉴权（SAP_API_KEY）与限流。

use crate::error::RfcError;
use crate::runtime::SharedState;
use axum::response::{IntoResponse, Response};
use serde_json::{json, Value};

/// 本服支持的 MCP 协议版本（Streamable HTTP 无状态模式），协商白名单：
/// - 2025-03-26：引入 Streamable HTTP（本传输的最低版本）
/// - 2025-06-18：结构化工具输出（tools/call 结果可附 structuredContent）
const PROTOCOL_VERSIONS: &[&str] = &["2025-03-26", "2025-06-18"];
/// 协商回落版本：客户端请求的版本不受支持时的应答（客户端自行决定去留）
const PROTOCOL_LATEST: &str = "2025-06-18";
/// structuredContent 引入的协议版本（ISO 日期串，字典序即时间序）
const STRUCTURED_CONTENT_SINCE: &str = "2025-06-18";

// ========================================================================
// 工具清单（inputSchema 为 JSON Schema 子集）
// ========================================================================

fn str_param(desc: &str) -> Value {
    json!({ "type": "string", "description": desc })
}

/// tools/list 返回的清单。纯函数，单测锁定。
pub fn tools_manifest() -> Vec<Value> {
    vec![
        json!({
            "name": "search_functions",
            "description": "Fuzzy-search SAP function modules (RFC/BAPI) by name pattern, e.g. BAPI_USER_*",
            "inputSchema": { "type": "object", "properties": {
                "pattern": str_param("Wildcard pattern, * matches anything (required)"),
                "group": { "type": "string", "description": "Optional function-group filter" },
                "max_results": { "type": "integer", "description": "Cap (default 20, max 100)" }
            }, "required": ["pattern"] }
        }),
        json!({
            "name": "get_function_interface",
            "description": "Inspect a function module's full interface: parameters with names/types/directions/nested fields. ALWAYS do this before invoke_rfc.",
            "inputSchema": { "type": "object", "properties": {
                "name": str_param("Function module name, uppercase (required)")
            }, "required": ["name"] }
        }),
        json!({
            "name": "get_function_doc",
            "description": "Read a function module's SE37 documentation (short/long text, per-parameter docs)",
            "inputSchema": { "type": "object", "properties": {
                "name": str_param("Function module name"),
                "lang": { "type": "string", "description": "Language code (default from server)" }
            }, "required": ["name"] }
        }),
        json!({
            "name": "invoke_rfc",
            "description": "Invoke any SAP function module. Body semantics identical to POST /api/rfc: inputs (IMPORT scalars), table_inputs, struct_inputs, string_outputs/int_outputs/auto_outputs (EXPORT reads), table_outputs, read_return, timeout_secs. Parameter names are UPPERCASE and case-sensitive.",
            "inputSchema": { "type": "object", "properties": {
                "func_name": str_param("Function module name (required, uppercase)"),
                "inputs": { "type": "object", "description": "IMPORT scalar params → value" },
                "table_inputs": { "type": "object", "description": "TABLES input params → array of row objects" },
                "struct_inputs": { "type": "object", "description": "Top-level IMPORT structures → {field: value}" },
                "string_outputs": { "type": "object", "description": "EXPORT string params → max length (null = auto)" },
                "auto_outputs": { "type": "array", "description": "EXPORT scalar params to read by true type", "items": { "type": "string" } },
                "table_outputs": { "type": "object", "description": "EXPORT tables to traverse → field list" },
                "read_return": { "type": "boolean", "description": "Auto-read the BAPI RETURN table" },
                "timeout_secs": { "type": "integer", "description": "Per-call timeout override (≥1)" },
                "retry": { "type": "boolean", "description": "Auto-retry communication-class errors on a fresh connection (default true). Pass false for posting-type write BAPIs to prevent double execution when the response is lost" }
            }, "required": ["func_name"] }
        }),
        json!({
            "name": "read_function_source",
            "description": "Read a function module's ABAP source (auto-falls back to ADT on RPY failures)",
            "inputSchema": { "type": "object", "properties": {
                "name": str_param("Function module name"),
                "prologue": { "type": "boolean", "description": "Also inline signatures of CALL FUNCTION dependencies (default false)" }
            }, "required": ["name"] }
        }),
        json!({
            "name": "read_program_source",
            "description": "Read an ABAP program/report source",
            "inputSchema": { "type": "object", "properties": {
                "name": str_param("Program name")
            }, "required": ["name"] }
        }),
        json!({
            "name": "get_ddic_type",
            "description": "List all fields of a DDIC structure/table type (e.g. BAPIRET2)",
            "inputSchema": { "type": "object", "properties": {
                "name": str_param("DDIC type name")
            }, "required": ["name"] }
        }),
        json!({
            "name": "get_ddic_field",
            "description": "Inspect one field's semantics: data element, domain, fixed values",
            "inputSchema": { "type": "object", "properties": {
                "table": str_param("Table/structure containing the field"),
                "field": str_param("Field name"),
                "lang": { "type": "string", "description": "Language code" }
            }, "required": ["table", "field"] }
        }),
        json!({
            "name": "read_table",
            "description": "Read rows of a transparent table (wraps RFC_READ_TABLE, no truncation)",
            "inputSchema": { "type": "object", "properties": {
                "table": str_param("Table name (required)"),
                "fields": { "type": "array", "items": { "type": "string" }, "description": "Field names to read (required)" },
                "where": { "type": "array", "items": { "type": "string" }, "description": "WHERE fragments, one per line" },
                "rowcount": { "type": "integer", "description": "Max rows (default 1000, max 10000)" }
            }, "required": ["table", "fields"] }
        }),
        json!({
            "name": "objects_search",
            "description": "Quick search across ALL ABAP object types (class/table/CDS/function group/...) via ADT. Complements search_functions (function modules only); each hit carries an ADT URI readable via the REST proxy. Term auto-gets a trailing *",
            "inputSchema": { "type": "object", "properties": {
                "q": str_param("Search term (required, e.g. BAPIRET)"),
                "max_results": { "type": "integer", "description": "Cap (default 51, max 100)" }
            }, "required": ["q"] }
        }),
        json!({
            "name": "grep_source",
            "description": "Grep ABAP source across a package (object_pattern filter) or an explicit object list — pure ADT, works on-prem and BTP",
            "inputSchema": { "type": "object", "properties": {
                "pattern": str_param("Text substring to find (required)"),
                "package": { "type": "string", "description": "Package to enumerate objects from (or use objects)" },
                "object_pattern": { "type": "string", "description": "Object name wildcard within package (default \"*\", e.g. ZCL_*)" },
                "objects": { "type": "array", "items": { "type": "object", "properties": {
                    "type": { "type": "string", "description": "prog/incl/class/intf/func/fugr/cds/..." },
                    "name": str_param("Object name (uppercase)")
                }, "required": ["type", "name"] }, "description": "Explicit object list (alternative to package)" },
                "case_sensitive": { "type": "boolean", "description": "Default false" },
                "max_objects": { "type": "integer", "description": "Max objects read (default 50, max 200)" },
                "max_matches": { "type": "integer", "description": "Max matched lines (default 200, max 1000)" },
                "context_lines": { "type": "integer", "description": "Context lines per match (default 0, max 5)" }
            }, "required": ["pattern"] }
        }),
        json!({
            "name": "read_table_osql",
            "description": "OpenSQL SELECT via ADT data preview: pooled tables and JOINs that read_table (RFC_READ_TABLE) refuses, no 512-byte row cap. SELECT/WITH only",
            "inputSchema": { "type": "object", "properties": {
                "sql": str_param("OpenSQL statement (required, e.g. 'select mandt, cccategory from t000')"),
                "rows": { "type": "integer", "description": "Max rows (default 100, max 5000)" },
                "timeout_secs": { "type": "integer", "description": "Query timeout seconds" }
            }, "required": ["sql"] }
        }),
        json!({
            "name": "list_dumps",
            "description": "List ABAP short dumps (ST22), newest first",
            "inputSchema": { "type": "object", "properties": {
                "limit": { "type": "integer", "description": "Max entries (default 50)" }
            } }
        }),
        json!({
            "name": "get_dump_detail",
            "description": "One dump's parsed detail: header, termination point, call stack (key from list_dumps)",
            "inputSchema": { "type": "object", "properties": {
                "key": str_param("Dump key from list_dumps")
            }, "required": ["key"] }
        }),
        json!({
            "name": "where_used",
            "description": "Where-used list of a function module: which programs/function groups call it. Needs the SAP usage index (on-prem OK; ABAP trial/cloud systems may return empty with a note).",
            "inputSchema": { "type": "object", "properties": {
                "name": str_param("Function module name"),
                "max": { "type": "integer", "description": "Max entries (default 200)" }
            }, "required": ["name"] }
        }),
        json!({
            "name": "write_source",
            "description": "Write FULL source of an ABAP object (prog/incl/class/intf/func/fugr/cds/dcl/bdef/srvd/tabl/stru; tabl = DDIC table DDL 'define table ...'; stru = DDIC structure DDL 'define structure ...') and activate. Destructive: overwrites everything. Pass create:true + description to create the object when missing. Description gate: tabl/stru/cds DDL must carry @EndUserText.label, class/intf public METHODS must carry ABAP Doc shorttext ('\"! <p class=\"shorttext\">...</p>'), else 400 ($TMP objects exempt). For func: FM parameter signatures are part of the source (write them inline in the FUNCTION statement: 'FUNCTION zfm IMPORTING VALUE(iv) TYPE string EXPORTING VALUE(ev) TYPE string. ... ENDFUNCTION.'); classic *\" comment blocks are converted automatically; description (no create) updates the FM short text in the same lock. rfc_enabled:true additionally marks the function module remote-enabled. For surgical edits prefer edit_code.",
            "inputSchema": { "type": "object", "properties": {
                "type": { "type": "string", "enum": ["prog", "incl", "class", "intf", "func", "fugr", "cds", "dcl", "bdef", "srvd", "tabl", "stru"], "description": "Object type" },
                "name": str_param("Object name (uppercase)"),
                "source": str_param("Full ABAP source"),
                "group": { "type": "string", "description": "Function group (func only; auto-resolved when omitted)" },
                "transport": { "type": "string", "description": "Transport request (optional)" },
                "create": { "type": "boolean", "description": "Create the object when missing (default false)" },
                "description": { "type": "string", "description": "Title for auto-creation (required with create:true); func without create: updates the FM short text; other types without create: rejected" },
                "devclass": { "type": "string", "description": "Package for auto-creation (default $TMP)" },
                "rfc_enabled": { "type": "boolean", "description": "func only: mark the function module remote-enabled (processingType=rfc)" },
                "doc": { "type": "string", "description": "func only: API documentation (Markdown) stored on the registry entry and shown in the OpenAPI catalog" }
            }, "required": ["type", "name", "source"] }
        }),
        json!({
            "name": "edit_code",
            "description": "Surgical edit of an existing ABAP object: unique find-and-replace + activate. old_string must match exactly one place; CRLF differences are normalized and a case-insensitive unique fallback applies (SAP stores original case). Empty old_string only works on an empty/new object (with create:true it initializes a new object with new_string). rfc_enabled:true (func only) marks the module remote-enabled after the edit; description (func only, without create) updates the FM short text.",
            "inputSchema": { "type": "object", "properties": {
                "type": { "type": "string", "enum": ["prog", "incl", "class", "intf", "func", "fugr", "cds", "dcl", "bdef", "srvd", "tabl", "stru"], "description": "Object type" },
                "name": str_param("Object name"),
                "old_string": str_param("Text to replace (match exactly one place; empty only for empty/new objects)"),
                "new_string": str_param("Replacement text"),
                "group": { "type": "string", "description": "Function group (func only)" },
                "transport": { "type": "string", "description": "Transport request (optional)" },
                "create": { "type": "boolean", "description": "Create the object when missing; new_string becomes the initial source (default false)" },
                "description": { "type": "string", "description": "Title for auto-creation; func without create: updates the FM short text; other types without create: rejected" },
                "rfc_enabled": { "type": "boolean", "description": "func only: mark remote-enabled after the write" },
                "doc": { "type": "string", "description": "func only: API documentation (Markdown) stored on the registry entry and shown in the OpenAPI catalog" }
            }, "required": ["type", "name", "old_string", "new_string"] }
        }),
        json!({
            "name": "create_object",
            "description": "Create an ABAP object shell (prog/incl/class/intf/func/fugr/cds/dcl/bdef/srvd/srvb/msag/tabl/stru/package) via ADT. Optional 'source' writes+activates the first version in one call. Description gate: description is mandatory outside $TMP and must not equal the object name (empty + $TMP defaults to the name; response carries description_defaulted). When source is included: tabl/stru/cds DDL must carry @EndUserText.label, class/intf public METHODS must carry ABAP Doc shorttext ('\"! <p class=\"shorttext\">...</p>'). srvb requires service_definition (optional binding_type/binding_version/binding_category). msag accepts optional initial messages array [{number, text}]. package: devclass = parent package, software_component optional (candidates ZLOCAL/LOCAL/HOME tried in order).",
            "inputSchema": { "type": "object", "properties": {
                "type": { "type": "string", "enum": ["prog", "incl", "class", "intf", "func", "fugr", "cds", "dcl", "bdef", "srvd", "srvb", "msag", "tabl", "stru", "package"], "description": "Object type" },
                "name": str_param("Object name (uppercase)"),
                "description": str_param("Object title / short text — business meaning, never the object name itself; mandatory outside $TMP (empty + $TMP defaults to the name)"),
                "devclass": { "type": "string", "description": "Package (default $TMP); for package type: parent package" },
                "group": { "type": "string", "description": "Function group (func only)" },
                "transport": { "type": "string", "description": "Transport request (optional)" },
                "software_component": { "type": "string", "description": "package only: software component" },
                "source": str_param("Optional first source (written + activated in one call)"),
                "rfc_enabled": { "type": "boolean", "description": "func only: mark remote-enabled" },
                "doc": { "type": "string", "description": "func only: API documentation (Markdown) stored on the registry entry and shown in the OpenAPI catalog" },
                "service_definition": { "type": "string", "description": "srvb only: referenced RAP Service Definition name (required)" },
                "binding_type": { "type": "string", "description": "srvb only: binding type (default ODATA)" },
                "binding_version": { "type": "string", "description": "srvb only: V2 or V4 (default V4)" },
                "binding_category": { "type": "string", "description": "srvb only: 0 = Web API (default), 1 = UI" },
                "messages": { "type": "array", "description": "msag only: optional initial message entries [{number, text}]", "items": { "type": "object", "properties": { "number": { "type": "string" }, "text": { "type": "string" } }, "required": ["number", "text"] } }
            }, "required": ["type", "name", "description"] }
        }),
        json!({
            "name": "delete_object",
            "description": "Delete an ABAP object (lock → DELETE → done). Deleting a fugr removes its function modules too. Use for cleanup of scratch objects; irreversible.",
            "inputSchema": { "type": "object", "properties": {
                "type": { "type": "string", "enum": ["prog", "incl", "class", "intf", "func", "fugr", "cds", "dcl", "bdef", "srvd", "srvb", "msag", "tabl", "stru", "package"], "description": "Object type" },
                "name": str_param("Object name"),
                "group": { "type": "string", "description": "Function group (func only)" },
                "transport": { "type": "string", "description": "Transport request (optional)" }
            }, "required": ["type", "name"] }
        }),
        json!({
            "name": "list_registry_apis",
            "description": "List APIs in the gateway's registry — the shared cross-session memory of agent-built interfaces (each entry: alias, func_name, intent, notes/pitfalls, example invoke body, status draft/published). ALWAYS call this FIRST in a new session before searching SAP functions: if a matching entry exists, invoke it via its func_name instead of re-exploring. Remote-enabled functions you create through the gateway are auto-registered as drafts — enrich them via PUT /api/registry/{alias} (REST).",
            "inputSchema": { "type": "object", "properties": {
                "q": { "type": "string", "description": "Optional substring filter (alias/func_name/intent, case-insensitive)" },
                "include_deleted": { "type": "boolean", "description": "Also include tombstoned entries (default false)" }
            } }
        }),
        json!({
            "name": "get_gateway_info",
            "description": "Gateway self-description: version, git commit, capability switches (auth/read_only/adt/rate_limit) and the SAP system info (sysid/release/host/os/client, cached from the first call). Call this first in a new session to learn whether writes are allowed and whether SAP is reachable — never fails on SAP outage (sap becomes null).",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "syntax_check",
            "description": "Syntax-check ABAP source WITHOUT storing it (object name anchors the check; use a Z name for scratch checks)",
            "inputSchema": { "type": "object", "properties": {
                "type": { "type": "string", "enum": ["prog", "incl", "class", "intf", "func", "fugr", "cds", "dcl", "bdef", "srvd", "tabl", "stru"], "description": "Object type" },
                "name": str_param("Object name (a Z name works for scratch checks)"),
                "source": str_param("Full ABAP source to check")
            }, "required": ["type", "name", "source"] }
        }),
        json!({
            "name": "run_abap",
            "description": "Run an ABAP snippet (temp classrun class, auto-deleted). Fastest verification path: statements via out->write(), output returns as text. Blocked on read_only systems (temp class creation is a write)",
            "inputSchema": { "type": "object", "properties": {
                "source": str_param("ABAP statements — a method body, no CLASS/METHOD skeleton (required)"),
                "package": { "type": "string", "description": "Temp class package (default $TMP)" },
                "prefix": { "type": "string", "description": "Temp class name prefix (default zcl_sfa_run)" },
                "timeout_secs": { "type": "integer", "description": "Execution timeout seconds" }
            }, "required": ["source"] }
        }),
        json!({
            "name": "run_aunit",
            "description": "Run ABAP Unit tests — the test step of the write→test loop after write_source/edit_code/create_object. Results always parsed JSON (junit4/raw formats are REST-only)",
            "inputSchema": { "type": "object", "properties": {
                "objects": { "type": "array", "items": { "type": "object", "properties": {
                    "type": { "type": "string", "enum": ["class", "program", "interface", "fugr", "func", "package"], "description": "Tested unit type (package can't mix with others)" },
                    "name": str_param("Object name (uppercase)")
                }, "required": ["type", "name"] }, "description": "Objects to test (required)" },
                "timeout_secs": { "type": "integer", "description": "Whole run deadline (default 120)" },
                "coverage": { "type": "boolean", "description": "Collect coverage (default false)" },
                "include_statements": { "type": "boolean", "description": "With coverage: statement-level detail (default false)" }
            }, "required": ["objects"] }
        }),
        json!({
            "name": "run_atc",
            "description": "Run ATC code checks — the quality gate after writing code. Can take ~60s even for small classes",
            "inputSchema": { "type": "object", "properties": {
                "objects": { "type": "array", "items": { "type": "object", "properties": {
                    "type": { "type": "string", "enum": ["class", "program", "interface", "fugr", "func", "package"], "description": "Checked unit type" },
                    "name": str_param("Object name (uppercase)")
                }, "required": ["type", "name"] }, "description": "Objects to check (required)" },
                "variant": { "type": "string", "description": "Check variant (default: systemCheckVariant from customizing)" },
                "max_verdicts": { "type": "integer", "description": "Max findings (default 100)" },
                "include_exempted": { "type": "boolean", "description": "Include exempted findings (default false)" }
            }, "required": ["objects"] }
        }),
        json!({
            "name": "cts_manage",
            "description": "CTS transport requests: create / list / get / update (description) / release / delete. Write actions blocked on read_only systems. Release a request after adding objects via write_source's transport field",
            "inputSchema": { "type": "object", "properties": {
                "action": { "type": "string", "enum": ["create", "list", "get", "update", "release", "delete"], "description": "Management action" },
                "number": { "type": "string", "description": "Request number (get/update/release/delete)" },
                "description": { "type": "string", "description": "Short description (required for create/update)" },
                "type": { "type": "string", "enum": ["workbench", "customizing", "transport-of-copies", "development-correction", "repair"], "description": "create: request type (default workbench)" },
                "target": { "type": "string", "description": "create: target system (workbench) or client (customizing)" },
                "owner": { "type": "string", "description": "create: request owner (default ADT login user)" },
                "user": { "type": "string", "description": "list: filter owner" },
                "status": { "type": "string", "enum": ["D", "R"], "description": "list: D(modifiable) | R(released)" },
                "max": { "type": "integer", "description": "list: cap (default 50, max 500)" },
                "recursive": { "type": "boolean", "description": "release/delete: include child tasks (default false)" }
            }, "required": ["action"] }
        }),
        json!({
            "name": "debug_manage",
            "description": "Remote ABAP debugger management: bp_set / bp_list / bp_clear / bp_delete (breakpoints; no session needed, whole-set replace) / session_start (server-side blocking listen) / session_close (detach + wipe listener AND the user's breakpoints). Workflow: bp_set → session_start → trigger same-user code via abap_run → debug_inspect.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["bp_set", "bp_list", "bp_clear", "bp_delete", "session_start", "session_close"], "description": "Management action" },
                    "targets": { "type": "array", "items": { "type": "object", "properties": {
                        "kind": { "type": "string", "enum": ["prog", "class", "fm", "uri"], "description": "Target type (names lowercased automatically — breakpoint URI-mapping is case-sensitive)" },
                        "name": { "type": "string", "description": "Object name (or full ADT URI when kind=uri)" },
                        "group": { "type": "string", "description": "Function group (required when kind=fm)" },
                        "line": { "type": "integer", "description": "Source line (1-based)" },
                        "condition": { "type": "string", "description": "Optional ABAP condition" } },
                        "required": ["line"] }, "description": "bp_set only" },
                    "id": { "type": "string", "description": "bp_delete: breakpoint id" },
                    "listen_secs": { "type": "integer", "description": "session_start: listener wait window (default 60; also the debuggee wait window)" },
                    "system_debug": { "type": "boolean", "description": "bp_set only: allow breakpoints in SAP standard code to fire (default false — accepted but never fire without it)" },
                    "sid": { "type": "string", "description": "session_close: session id" },
                    "system": { "type": "string", "description": "Target system (default = default system)" }
                },
                "required": ["action"]
            }
        }),
        json!({
            "name": "debug_inspect",
            "description": "Remote ABAP debugger inspection on a stopped session: status / stack / variables (auto-descends to locals; parent=<id> expands structures/tables) / var_write (changes real execution; blocked on read-only systems) / step (step_into/step_over/step_out/resume — resume ending ended:true is the normal finish).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["status", "stack", "variables", "var_write", "step"], "description": "Inspection action" },
                    "sid": { "type": "string", "description": "Session id (from debug_manage session_start)" },
                    "parent": { "type": "string", "description": "variables: parent variable id to expand" },
                    "frame": { "type": "integer", "description": "variables: switch to stack frame N first (read caller-frame locals)" },
                    "name": { "type": "string", "description": "var_write: variable name" },
                    "value": { "type": "string", "description": "var_write: new value" },
                    "step": { "type": "string", "enum": ["step_into", "step_over", "step_out", "resume"], "description": "step: step action" },
                    "system": { "type": "string", "description": "Target system (default = default system)" }
                },
                "required": ["action", "sid"]
            }
        }),
        json!({
            "name": "navigate_object",
            "description": "Read-only ABAP object navigation, context packing & history (ADT): where_used (all object types) / outline (objectstructure tree with line ranges) / hierarchy (class/interface superTypes & subTypes) / context (target source + stripped Public API signatures of its dependencies in one call) / versions (source version history list) / version_source (read one historical version by version_id).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["where_used", "outline", "hierarchy", "context", "versions", "version_source"], "description": "Navigation action" },
                    "type": str_param("Object type: prog/incl/class/intf/func/fugr/cds/dcl/bdef/srvd/srvb/msag/tabl/stru/package (hierarchy supports class/intf)"),
                    "name": str_param("Object name (uppercase)"),
                    "group": { "type": "string", "description": "Function group (optional for func; auto-resolved if omitted)" },
                    "max": { "type": "integer", "description": "where_used: max entries (default 200, max 2000)" },
                    "version": { "type": "string", "enum": ["active", "inactive"], "description": "outline: active (default) or inactive" },
                    "direction": { "type": "string", "enum": ["both", "supertypes", "subtypes"], "description": "hierarchy: both (default), supertypes, or subtypes" },
                    "max_deps": { "type": "integer", "description": "context: max dependencies to resolve (default 12, max 30)" },
                    "include_standard": { "type": "boolean", "description": "context: also include standard CL_/IF_/CX_/BAPI* deps (default false)" },
                    "include": { "type": "string", "description": "versions/version_source: class include (main|definitions|implementations|testclasses|macros)" },
                    "version_id": { "type": "string", "description": "version_source: version id from action=versions" },
                    "system": { "type": "string", "description": "Target system (default = default system)" }
                },
                "required": ["action", "type", "name"]
            }
        }),
        json!({
            "name": "batch_activate",
            "description": "Stateless batch activation for multiple cross-dependent ABAP objects written with activate:false (dependency-ordered multi-object ADT activation with optional individual retry). Blocked on read-only systems.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "objects": {
                        "type": "array",
                        "description": "Objects to activate: [{type, name, group?}]",
                        "items": {
                            "type": "object",
                            "properties": {
                                "type": str_param("prog/incl/class/intf/func/fugr/cds/dcl/bdef/srvd/srvb/msag/tabl/stru"),
                                "name": str_param("Object name"),
                                "group": { "type": "string", "description": "Function group (optional for func)" }
                            },
                            "required": ["type", "name"]
                        }
                    },
                    "retry_individually": { "type": "boolean", "description": "Fallback to dependency-ordered individual retries if batch fails (default true)" },
                    "system": { "type": "string", "description": "Target system (default = default system)" }
                },
                "required": ["objects"]
            }
        }),
        json!({
            "name": "format_abap",
            "description": "Format ABAP source code using SAP's ADT Pretty-Printer without modifying any object (read-only safe).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "source": str_param("ABAP source code to format"),
                    "system": { "type": "string", "description": "Target system (default = default system)" }
                },
                "required": ["source"]
            }
        }),
        json!({
            "name": "repo_manage",
            "description": "abapGit repo lifecycle over the SAP-side persistent bridge: list (all repos + metadata) / add (register an online repo {url, package} — private repos need auth{type:'basic',user,password} or {type:'bearer',token}) / status (match=false rows + counts; all=true full matrix) / delete (deregister ONLY — package objects are untouched; response reports objects_in_package). Blocked on read-only systems for add/delete.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["list", "add", "status", "delete"], "description": "Repo management action" },
                    "url": { "type": "string", "description": "add: git remote URL" },
                    "package": { "type": "string", "description": "add/status/delete: package (devclass)" },
                    "branch": { "type": "string", "description": "add: branch (default = remote default)" },
                    "folder_logic": { "type": "string", "enum": ["full", "prefix"], "description": "add: file layout (default full)" },
                    "abap_lang_vers": { "type": "string", "description": "add: ABAP language version for the repo dot (e.g. cloudDevelopment on cloud-dev systems)" },
                    "auth": { "type": "object", "description": "add/pull/push of private repos: {type:'basic',user,password} or {type:'bearer',token} — per-call, never stored", "properties": {
                        "type": { "type": "string", "enum": ["basic", "bearer"] },
                        "user": { "type": "string" }, "password": { "type": "string" }, "token": { "type": "string" }
                    } },
                    "all": { "type": "boolean", "description": "status: full matrix (default only match=false rows)" },
                    "refresh": { "type": "boolean", "description": "status: fetch remote first" },
                    "system": { "type": "string", "description": "Target system (default = default system)" }
                },
                "required": ["action"]
            }
        }),
        json!({
            "name": "repo_sync",
            "description": "abapGit repo sync over the SAP-side persistent bridge: pull (refresh + deserialize whole remote repo into the package — GUI Pull semantics) / push (stage changed local files or an explicit file list, commit and git push — never force; author defaults to GIT_AUTHOR_NAME/EMAIL env, missing author → error; push REQUIRES auth). Both blocked on read-only systems.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["pull", "push"], "description": "Sync action" },
                    "package": str_param("Package (devclass) with a registered online repo"),
                    "message": { "type": "string", "description": "push: commit message" },
                    "files": { "type": "string", "enum": ["changed"], "description": "push: stage mode, default 'changed' (stage_logic mechanical translation)" },
                    "author": { "type": "object", "description": "push: {name, email} — defaults to GIT_AUTHOR_* env", "properties": {
                        "name": { "type": "string" }, "email": { "type": "string" }
                    } },
                    "auth": { "type": "object", "description": "pull of private repos / push (required): {type:'basic',user,password} or {type:'bearer',token} — per-call, never stored", "properties": {
                        "type": { "type": "string", "enum": ["basic", "bearer"] },
                        "user": { "type": "string" }, "password": { "type": "string" }, "token": { "type": "string" }
                    } },
                    "system": { "type": "string", "description": "Target system (default = default system)" }
                },
                "required": ["action", "package"]
            }
        }),
    ]
    .into_iter()
    .chain(crate::mcp::v1_tools_manifest())
    .chain(crate::thin_plugins::mcp_tool_defs())
    .collect()
}

/// v1.0.0 新功能面的 MCP 工具（P1-P9 镜像——复用 REST 内部函数，
/// 零逻辑分叉；写工具在臂内过 ensure_not_read_only）。
fn v1_tools_manifest() -> Vec<Value> {
    vec![
        json!({
            "name": "quickfix_proposals",
            "description": "ATC quickfix 提案：对对象源码指定位置请求 quickfix 评估。返回带索引提案（uri/line/column/user_content 回传 quickfix_apply）。",
            "inputSchema": {"type":"object","properties":{"type":{"type":"string"},"name":{"type":"string"},"group":{"type":"string"},"include":{"type":"string"},"line":{"type":"integer","description":"1-based"},"column":{"type":"integer","description":"0-based"},"source":{"type":"string"}},"required":["type","name","line","column"]}
        }),
        json!({
            "name": "quickfix_apply",
            "description": "应用 quickfix 提案：本地 splice deltas 后走写管线（锁→写→激活）。响应含 activated.success——false 读 write.activated.messages。",
            "inputSchema": {"type":"object","properties":{"proposal_uri":{"type":"string"},"type":{"type":"string"},"name":{"type":"string"},"line":{"type":"integer"},"column":{"type":"integer"},"user_content":{"type":"string"},"transport":{"type":"string"},"activate":{"type":"boolean"},"include":{"type":"string"}},"required":["proposal_uri","type","name","line","column"]}
        }),
        json!({
            "name": "atc_exempt_manage",
            "description": "ATC 豁免管理：action=proposal 读提案表单（supported 判定）；action=request 提交申请（approver/reason FPOS|OTHR/justification 必填）。",
            "inputSchema": {"type":"object","properties":{"action":{"type":"string","enum":["proposal","request"]},"marker":{"type":"string","description":"finding 的 quickfixInfo"},"approver":{"type":"string"},"reason":{"type":"string","enum":["FPOS","OTHR"]},"justification":{"type":"string"},"notify":{"type":"string"},"valid_until":{"type":"string"}},"required":["action","marker"]}
        }),
        json!({
            "name": "transport_diff",
            "description": "传输统一 diff：每个可 diff 对象对『传输前版本』的 unified diff（评审材料；LIMU 部件映射主对象，skipped 带原因）。",
            "inputSchema": {"type":"object","properties":{"number":{"type":"string"},"max_objects":{"type":"integer"},"context":{"type":"integer"}},"required":["number"]}
        }),
        json!({
            "name": "object_diff",
            "description": "两版本源码 unified diff（from/to：版本 id/传输号子串/索引 0=最新；缺省 to=最新 from=次新）。",
            "inputSchema": {"type":"object","properties":{"type":{"type":"string"},"name":{"type":"string"},"group":{"type":"string"},"include":{"type":"string"},"from":{"type":"string"},"to":{"type":"string"},"context":{"type":"integer"}},"required":["type","name"]}
        }),
        json!({
            "name": "delete_check",
            "description": "删除前检查（只读）：per-object deletable/locking_transport/messages。DELETE 之前先跑。",
            "inputSchema": {"type":"object","properties":{"objects":{"type":"array","items":{"type":"object","properties":{"type":{"type":"string"},"name":{"type":"string"},"group":{"type":"string"}},"required":["type","name"]}}},"required":["objects"]}
        }),
        json!({
            "name": "get_method_source",
            "description": "读方法源码块（METHOD…ENDMETHOD 切片；include 变体 + in_class 限定）。响应带 start_line/end_line。",
            "inputSchema": {"type":"object","properties":{"name":{"type":"string"},"method":{"type":"string"},"include":{"type":"string"},"in_class":{"type":"string"},"version":{"type":"string"}},"required":["name","method"]}
        }),
        json!({
            "name": "set_method_source",
            "description": "写方法源码块：source=完整块或 body=仅方法体（自动包头尾）。走写管线。",
            "inputSchema": {"type":"object","properties":{"name":{"type":"string"},"method":{"type":"string"},"source":{"type":"string"},"body":{"type":"string"},"in_class":{"type":"string"},"include":{"type":"string"},"activate":{"type":"boolean"},"transport":{"type":"string"}},"required":["name","method"]}
        }),
        json!({
            "name": "refactor_manage",
            "description": "ADT 重构：action=rename|extract_method|change_package × step=evaluate|preview|execute。execute 后端应用（之后批激活）。能力门 refactorings。",
            "inputSchema": {"type":"object","properties":{"action":{"type":"string","enum":["rename","extract_method","change_package"]},"step":{"type":"string","enum":["evaluate","preview","execute"]},"obj_type":{"type":"string"},"name":{"type":"string"},"start":{"type":"object","properties":{"line":{"type":"integer"},"column":{"type":"integer"}}},"end":{"type":"object"},"new_name":{"type":"string"},"old_package":{"type":"string"},"new_package":{"type":"string"},"transport":{"type":"string"}},"required":["action","step"]}
        }),
        json!({
            "name": "complete_code",
            "description": "ADT 代码补全：mode=proposal|insertion|elementinfo（raw source body；响应原文透传）。",
            "inputSchema": {"type":"object","properties":{"uri":{"type":"string"},"line":{"type":"integer"},"offset":{"type":"integer"},"source":{"type":"string"},"mode":{"type":"string"},"pattern_key":{"type":"string"}},"required":["uri","line","offset","source"]}
        }),
        json!({
            "name": "watchpoint_manage",
            "description": "调试会话观察点：action=set/change/delete（条件变更 SAP 返回新 id——响应 new_id）。",
            "inputSchema": {"type":"object","properties":{"action":{"type":"string","enum":["set","change","delete"]},"sid":{"type":"string"},"variable":{"type":"string"},"condition":{"type":"string"},"active":{"type":"boolean"},"id":{"type":"string"}},"required":["action","sid"]}
        }),
        json!({
            "name": "logpoint_manage",
            "description": "动态日志点（dlp 能力门）：action=create/list/logs/delete。activity.kind F|T|S|B|C。",
            "inputSchema": {"type":"object","properties":{"action":{"type":"string","enum":["create","list","logs","delete"]},"location":{"type":"object"},"activity":{"type":"object"},"users":{"type":"array","items":{"type":"string"}},"expires_hours":{"type":"integer"},"id":{"type":"string"},"user":{"type":"string"},"max_count":{"type":"integer"}},"required":["action"]}
        }),
        json!({
            "name": "cloud_check",
            "description": "Clean Core：cloudification 仓库（24h 缓存+离线兜底）+ 后端 apireleases 双源。prohibited 最高优先。",
            "inputSchema": {"type":"object","properties":{"names":{"type":"string"},"source":{"type":"string"},"object_url":{"type":"string"},"edition":{"type":"string"}}}
        }),
        json!({
            "name": "trace_manage",
            "description": "SAT 跟踪：action=list|requests|params|config|hitlist|dbaccesses|statements|delete。config 即启动（矩阵守卫）。能力门 traces。",
            "inputSchema": {"type":"object","properties":{"action":{"type":"string","enum":["list","requests","params","config","hitlist","dbaccesses","statements","delete"]},"user":{"type":"string"},"parameters":{"type":"object"},"trace_user":{"type":"string"},"trace_client":{"type":"string"},"process_type":{"type":"string"},"object_type":{"type":"string"},"expires":{"type":"string"},"maximal_executions":{"type":"integer"},"parameters_id":{"type":"string"},"id":{"type":"string"},"with_system_events":{"type":"boolean"},"with_details":{"type":"boolean"},"auto_drill_down_threshold":{"type":"integer"}},"required":["action"]}
        }),
        json!({
            "name": "rap_manage",
            "description": "RAP 生成器：action=generators|validation|schema|content|preview|generate|run（链式；dry_run 停 preview）。能力门 rap_generator。",
            "inputSchema": {"type":"object","properties":{"action":{"type":"string","enum":["generators","validation","schema","content","preview","generate","run"]},"generator":{"type":"string"},"referenced_object":{"type":"string"},"package":{"type":"string"},"transport":{"type":"string"},"content":{"type":"object"},"dry_run":{"type":"boolean"},"activate":{"type":"boolean"}},"required":["action"]}
        }),
    ]
}

// ========================================================================
// JSON-RPC 帧与分发
// ========================================================================

fn rpc_result(id: Value, result: Value) -> Response {
    (
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        axum::Json(json!({
            "jsonrpc": "2.0", "id": id, "result": result
        })),
    )
        .into_response()
}

fn rpc_error(id: Value, code: i32, message: &str) -> Response {
    (
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        axum::Json(json!({
            "jsonrpc": "2.0", "id": id,
            "error": { "code": code, "message": message }
        })),
    )
        .into_response()
}

/// 通知（无 id）：按 MCP Streamable HTTP 规范回 202 空体
fn accepted() -> Response {
    axum::http::StatusCode::ACCEPTED.into_response()
}

/// tools/call 的成功载荷：结果 JSON 装进 text content（MCP 惯例）
/// 调试面 handler 复用：axum Response → JSON Value（这些 handler 恒回 JSON）。
async fn debug_resp_json(resp: axum::response::Response) -> Result<Value, RfcError> {
    let (_parts, body) = resp.into_parts();
    let bytes = axum::body::to_bytes(body, 8 * 1024 * 1024)
        .await
        .map_err(|e| RfcError {
            code: -1,
            status: 502,
            message: format!("调试响应读取失败: {e}"),
            key: "ADT_INTERNAL".into(),
        })?;
    serde_json::from_slice(&bytes).map_err(|e| RfcError {
        code: -1,
        status: 502,
        message: format!("调试响应非 JSON: {e}"),
        key: "ADT_INTERNAL".into(),
    })
}

fn tool_ok(payload: Value, structured: bool) -> Value {
    // 总大小上限（512KB）：read_table 10000 行 / grep 1000 匹配 / 大 diff
    // 都能直灌工具结果——text + structuredContent 双通道还会翻倍，一次
    // 超大结果就能把 MCP 响应顶到几十 MB。超限结果降级为截断预览 + 标记
    let serialized = payload.to_string();
    const MAX_TOOL_OUTPUT: usize = 512 * 1024;
    let payload = if serialized.len() > MAX_TOOL_OUTPUT {
        json!({
            "truncated": true,
            "note": format!(
                "工具结果 {}KB 超过 {}KB 上限——请缩小查询范围（limit/max/分页）后重试",
                serialized.len() / 1024,
                MAX_TOOL_OUTPUT / 1024
            ),
            "preview": &serialized[..serialized
                .char_indices()
                .map(|(i, _)| i)
                .take_while(|i| *i <= MAX_TOOL_OUTPUT / 8)
                .last()
                .unwrap_or(0)],
        })
    } else {
        payload
    };
    let mut out = json!({
        "content": [{ "type": "text", "text": payload.to_string() }],
        "isError": false
    });
    // 2025-06-18 结构化工具输出：text 通道保留（老客户端/人类可读），
    // structuredContent 让支持它的客户端免一次"文本里抠 JSON"
    if structured {
        out["structuredContent"] = payload;
    }
    out
}

/// 工具执行失败的 MCP 错误载荷（协议层仍 200，isError: true——MCP 语义：
/// 工具级失败不是传输失败）
fn tool_err(e: &RfcError) -> Value {
    json!({
        "content": [{ "type": "text", "text": json!({
            "error": { "status": e.status, "code": e.code, "key": e.key, "message": e.message }
        }).to_string() }],
        "isError": true
    })
}

/// 版本协商（规范语义）：请求版本受支持则回显，否则回落到本服最新支持版本。
/// 客户端收到不认识的回落版本应自行断开——绝不假装说客户端请求的版本。
fn negotiate_version(requested: Option<&str>) -> &'static str {
    requested
        .and_then(|v| PROTOCOL_VERSIONS.iter().find(|p| **p == v))
        .copied()
        .unwrap_or(PROTOCOL_LATEST)
}

/// 该协商版本是否附带 structuredContent（ISO 日期串字典序比较）
fn supports_structured(version: &str) -> bool {
    version >= STRUCTURED_CONTENT_SINCE
}

/// `POST /mcp` 入口：解析单条 JSON-RPC 消息并分发。
pub async fn mcp_handler(
    axum::extract::State(state): axum::extract::State<SharedState>,
    headers: axum::http::HeaderMap,
    // Caller 扩展由 auth 中间件在令牌认证成功时塞入（免鉴权部署为 None）——
    // 传给工具层做令牌系统白名单校验
    caller: Option<axum::extract::Extension<crate::users::Caller>>,
    body: Result<axum::Json<Value>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let caller = caller.map(|axum::extract::Extension(c)| c);
    let Ok(axum::Json(msg)) = body else {
        return rpc_error(Value::Null, -32700, "Parse error: body is not valid JSON");
    };
    // Streamable HTTP 无状态模式：一次一条消息，不接受批量
    if msg.is_array() {
        return rpc_error(
            Value::Null,
            -32600,
            "Batch requests not supported (stateless mode)",
        );
    }
    let id = msg.get("id").cloned().unwrap_or(Value::Null);
    let method = msg.get("method").and_then(|m| m.as_str()).unwrap_or("");
    let params = msg.get("params").cloned().unwrap_or(json!({}));

    // 无 id = 通知：接受即可（initialized / cancelled 等都无需动作）
    if msg.get("id").is_none() {
        return accepted();
    }

    match method {
        "initialize" => rpc_result(
            id,
            json!({
                "protocolVersion": negotiate_version(params.get("protocolVersion").and_then(|v| v.as_str())),
                "capabilities": { "tools": { "listChanged": false } },
                "serverInfo": {
                    "name": "sap-for-agents",
                    "version": env!("CARGO_PKG_VERSION"),
                },
                "instructions": "SAP NWRFC→REST gateway as tools. New session? Start with list_registry_apis (cross-session memory of agent-built APIs), then get_gateway_info. Workflow for new work: search_functions → get_function_interface → get_function_doc → invoke_rfc. Dev loop after writing code: syntax_check → run_aunit → run_atc (quality gate) → cts_manage (transport). Parameter names are UPPERCASE. Package-level export/import: use the REST API (see /agents.md)."
            }),
        ),
        "ping" => rpc_result(id, json!({})),
        "tools/list" => rpc_result(id, json!({ "tools": tools_manifest() })),
        // MCP prompts（v1.0.0 P11）：六个内置工作流（引用我们自己的 REST 序列）
        "prompts/list" => rpc_result(id, crate::mcp_prompts::prompts_list()),
        "prompts/get" => {
            // params.name 是字符串本身（真机核对：双重 get 得到空名 → Unknown prompt）
            let name = params
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let args = params.get("arguments").cloned().unwrap_or(json!({}));
            match crate::mcp_prompts::prompts_get(&name, &args) {
                Ok(v) => rpc_result(id, v),
                Err(m) => rpc_error(id, -32602, &m),
            }
        }
        "tools/call" => {
            let name = params.get("name").and_then(|n| n.as_str()).unwrap_or("");
            let args = params.get("arguments").cloned().unwrap_or(json!({}));
            // 无状态模式没有会话记忆：按请求头重新协商（2025-06-18 规范；
            // 头缺失按回落版本处理，宽松向前）
            let header_ver = headers
                .get("mcp-protocol-version")
                .and_then(|v| v.to_str().ok());
            let structured = supports_structured(negotiate_version(header_ver));
            // 审计（v1.0.0 P4.13）：MCP 工具调用记 tool + 脱敏 args。
            // 与中间件同规：SAP_AUDIT_EXCLUDE 命中 /mcp 时全免（部署者
            // 排除语义 = 该路径零审计行，中间件与直写两个入口一致）
            if crate::audit::enabled() && !crate::audit::is_excluded("/mcp") {
                crate::audit::append(serde_json::json!({
                    "ts": std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_millis() as u64)
                        .unwrap_or(0),
                    "method": "MCP",
                    "path": "/mcp",
                    "mcp_tool": name,
                    "args": crate::audit::redact_args(&args),
                    // caller 字段为 P7 令牌身份预留
                }));
            }
            match call_tool(state, name, args, caller.clone()).await {
                Ok(payload) => rpc_result(id, tool_ok(payload, structured)),
                Err(e) => rpc_result(id, tool_err(&e)),
            }
        }
        other => rpc_error(id, -32601, &format!("Method not found: {other}")),
    }
}

// ========================================================================
// 工具执行：复用 server/discovery/executor 既有入口
// ========================================================================

/// 便捷：阻塞线程内跑一个元数据查询（走 run_blocking = 池 + 重试 + 超时）。
/// `caller` 来自 /mcp 入口的 Caller 扩展——令牌系统白名单在 MCP 侧与 REST
/// 侧同规（token 只许碰 systems 清单内的系统；此前工具的 `system` 参数
/// 完全绕过白名单，systems=["dev"] 的令牌可指定 "prd" 打到任意系统）。
fn tool_system(
    state: &SharedState,
    args: &Value,
    caller: Option<&crate::users::Caller>,
) -> Result<std::sync::Arc<crate::systems::SystemHandle>, RfcError> {
    let handle = match args.get("system").and_then(|v| v.as_str()) {
        Some(s) => state.resolve(s).ok_or_else(|| RfcError {
            code: -1,
            status: 404,
            message: format!(
                "未知系统 '{}'（可用: {}；系统清单见 GET /api/systems）",
                s,
                state.names().join(", ")
            ),
            key: "SYSTEM_UNKNOWN".into(),
        })?,
        None => state.default().ok_or_else(|| RfcError {
            code: -1,
            status: 503,
            message: "网关尚未配置任何 SAP 系统（未配置模式）。引导式配置见 GET /api/setup".into(),
            key: "SYSTEM_NOT_CONFIGURED".into(),
        })?,
    };
    crate::users::ensure_system_allowed(caller, &handle.name)?;
    Ok(handle)
}

/// where_used 回退通道：REPOSITORY_ENVIRONMENT_SET_RFC 环境引擎（出向语义，
/// 多数系统对 FUNC 目标返回空）——与 HTTP 端点的回退完全同源。
async fn rfc_where_used_blocking(
    sys: &std::sync::Arc<crate::systems::SystemHandle>,
    name: &str,
    max: usize,
) -> Vec<crate::discovery::WhereUsedEntry> {
    let wu_sys = std::sync::Arc::clone(sys);
    let lookup = name.to_string();
    crate::runtime::run_blocking(std::sync::Arc::clone(&wu_sys), move |conn| {
        crate::discovery::read_where_used(&wu_sys.meta, conn, &lookup, max)
    })
    .await
    .unwrap_or_default()
}

/// 工具执行：复用 server/discovery/executor 既有入口；SAP 类工具可选
/// `system` 参数选择目标系统（缺省 = 默认系统）。
async fn call_tool(
    state: SharedState,
    name: &str,
    args: Value,
    caller: Option<crate::users::Caller>,
) -> Result<Value, RfcError> {
    // v1.0.0 新功能面（P1-P9 镜像）——命中即走，不进旧 match
    if v1_tool_names().contains(&name) {
        return call_v1_tool(state, name, args, caller).await;
    }
    match name {
        "search_functions" => {
            let sys = tool_system(&state, &args, caller.as_ref())?;
            let pattern = req_str(&args, "pattern")?;
            let group = args
                .get("group")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let max = args
                .get("max_results")
                .and_then(|v| v.as_u64())
                .unwrap_or(20)
                .min(100) as usize;
            let d_sys = std::sync::Arc::clone(&sys);
            let out = crate::runtime::run_blocking(sys, move |conn| {
                crate::discovery::search_functions(&d_sys.meta, conn, &pattern, &group, max)
            })
            .await?;
            Ok(json!({ "count": out.len(), "functions": out }))
        }
        "get_function_interface" => {
            let sys = tool_system(&state, &args, caller.as_ref())?;
            let fname = req_str(&args, "name")?.to_uppercase();
            crate::api::validate_func_name(&fname)?;
            let resp_name = fname.clone();
            let iface_sys = std::sync::Arc::clone(&sys);
            let view = crate::runtime::run_blocking(sys, move |conn| {
                crate::server_functions::collect_function_params(&iface_sys, conn, &fname)
            })
            .await?;
            Ok(json!({ "name": resp_name, "params": view.params }))
        }
        "get_function_doc" => {
            let sys = tool_system(&state, &args, caller.as_ref())?;
            let fname = req_str(&args, "name")?.to_uppercase();
            crate::api::validate_func_name(&fname)?;
            let lang = args
                .get("lang")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let d_sys = std::sync::Arc::clone(&sys);
            let out = crate::runtime::run_blocking(sys, move |conn| {
                crate::discovery::read_function_doc(&d_sys.meta, conn, &fname, &lang, "")
            })
            .await?;
            Ok(serde_json::to_value(out).unwrap_or(json!({})))
        }
        "invoke_rfc" => {
            let sys = tool_system(&state, &args, caller.as_ref())?;
            // args 本身就是 InvokeRequest（多带的工具字段被忽略）
            let mut req: crate::api::InvokeRequest =
                serde_json::from_value(args).map_err(|e| RfcError {
                    code: -1,
                    status: 400,
                    message: format!("invalid invoke_rfc arguments: {e}"),
                    key: "JSON_INVALID".into(),
                })?;
            req.func_name = req.func_name.to_uppercase();
            crate::api::validate_func_name(&req.func_name)?;
            // 与 /api/rfc 共用「执行 + 审计环 + rc 指标 + 签名漂移提示」路径
            // （此前绕过审计与指标、自带一份 timeout clamp 复制品，2026-11-05
            // 审计 P1）。MCP 无 per-IP 语义，审计 caller 记为 "mcp"。
            let out = crate::runtime::run_invoke_and_log(sys, "mcp".to_string(), req, "mcp", None)
                .await?;
            serde_json::to_value(out.0).map_err(|e| RfcError {
                code: -1,
                status: 500,
                message: format!("serialize invoke result: {e}"),
                ..Default::default()
            })
        }
        "read_function_source" => {
            let sys = tool_system(&state, &args, caller.as_ref())?;
            let fname = req_str(&args, "name")?.to_uppercase();
            crate::api::validate_func_name(&fname)?;
            let prologue = args
                .get("prologue")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let d_sys = std::sync::Arc::clone(&sys);
            let out = crate::runtime::run_blocking(sys, move |conn| {
                let lines = crate::discovery::read_function_source(&d_sys.meta, conn, &fname)?;
                let prologue_text = if prologue {
                    let deps = crate::discovery::scan_called_functions(&lines, &fname, 50);
                    let p = crate::discovery::build_function_prologue(conn, &deps);
                    serde_json::to_value(&p).ok()
                } else {
                    None
                };
                Ok::<_, RfcError>(json!({
                    "name": fname, "count": lines.len(), "lines": lines,
                    "prologue": prologue_text,
                }))
            })
            .await?;
            Ok(out)
        }
        "read_program_source" => {
            let sys = tool_system(&state, &args, caller.as_ref())?;
            let pname = req_str(&args, "name")?.to_uppercase();
            let resp_name = pname.clone();
            let d_sys = std::sync::Arc::clone(&sys);
            let out = crate::runtime::run_blocking(sys, move |conn| {
                crate::discovery::read_program_source(&d_sys.meta, conn, &pname)
            })
            .await?;
            Ok(json!({ "name": resp_name, "count": out.len(), "lines": out }))
        }
        "get_ddic_type" => {
            let sys = tool_system(&state, &args, caller.as_ref())?;
            let tname = req_str(&args, "name")?.to_uppercase();
            let resp_name = tname.clone();
            let meta_sys = std::sync::Arc::clone(&sys);
            let out = crate::runtime::run_blocking(sys, move |conn| {
                meta_sys.meta.get_type_fields(conn, &tname)
            })
            .await?;
            let fields: Vec<_> = out
                .iter()
                .map(crate::api::FieldDef::from_type_field)
                .collect();
            Ok(json!({ "name": resp_name, "fields": fields }))
        }
        "get_ddic_field" => {
            let sys = tool_system(&state, &args, caller.as_ref())?;
            let table = req_str(&args, "table")?.to_uppercase();
            let field = req_str(&args, "field")?.to_uppercase();
            let lang = args
                .get("lang")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let d_sys = std::sync::Arc::clone(&sys);
            let out = crate::runtime::run_blocking(sys, move |conn| {
                crate::discovery::read_ddic_field_info(&d_sys.meta, conn, &table, &field, &lang)
            })
            .await?;
            Ok(serde_json::to_value(out).unwrap_or(json!({})))
        }
        "read_table" => {
            let sys = tool_system(&state, &args, caller.as_ref())?;
            let table = req_str(&args, "table")?.to_uppercase();
            let fields: Vec<String> = args
                .get("fields")
                .and_then(|f| f.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            if fields.is_empty() {
                return Err(RfcError {
                    code: -1,
                    status: 400,
                    message: "fields is required (non-empty array)".into(),
                    key: "FIELDS_EMPTY".into(),
                });
            }
            let where_clauses: Vec<String> = args
                .get("where")
                .and_then(|w| w.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            let rowcount = args
                .get("rowcount")
                .and_then(|v| v.as_u64())
                .unwrap_or(1000)
                .min(10000) as u32;
            let resp_table = table.clone();
            let d_sys = std::sync::Arc::clone(&sys);
            let rows = crate::runtime::run_blocking(sys, move |conn| {
                crate::discovery::read_table(
                    &d_sys.meta,
                    conn,
                    &table,
                    &fields,
                    &where_clauses,
                    rowcount,
                    '\u{1}',
                )
            })
            .await?;
            Ok(json!({ "table": resp_table, "count": rows.len(), "rows": rows }))
        }
        "objects_search" => {
            let sys = tool_system(&state, &args, caller.as_ref())?;
            let q: crate::explore::SearchQuery =
                parse_args("objects_search", strip_protocol_keys(&args))?;
            let resp = crate::explore::objects_search_handler(
                crate::systems::Sap(std::sync::Arc::clone(&sys)),
                axum::extract::Query(q),
            )
            .await?;
            debug_resp_json(resp).await
        }
        "grep_source" => {
            let sys = tool_system(&state, &args, caller.as_ref())?;
            let body: crate::navigate::GrepBody =
                parse_args("grep_source", strip_protocol_keys(&args))?;
            let resp = crate::navigate::objects_grep_handler(
                crate::systems::Sap(std::sync::Arc::clone(&sys)),
                axum::Json(body),
            )
            .await?;
            debug_resp_json(resp).await
        }
        "read_table_osql" => {
            let sys = tool_system(&state, &args, caller.as_ref())?;
            let body: crate::explore::OsqlBody =
                parse_args("read_table_osql", strip_protocol_keys(&args))?;
            let resp = crate::explore::table_osql_handler(
                crate::systems::Sap(std::sync::Arc::clone(&sys)),
                axum::Json(body),
            )
            .await?;
            debug_resp_json(resp).await
        }
        "list_dumps" => {
            let sys = tool_system(&state, &args, caller.as_ref())?;
            let adt = sys.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
            let limit = args
                .get("limit")
                .and_then(|v| v.as_u64())
                .unwrap_or(50)
                .min(1000);
            let entries = crate::dumps::fetch_feed(adt, None, None).await?;
            let out: Vec<_> = entries.into_iter().take(limit as usize).collect();
            Ok(json!({ "count": out.len(), "dumps": out }))
        }
        "get_dump_detail" => {
            let sys = tool_system(&state, &args, caller.as_ref())?;
            let adt = sys.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
            let key = req_str(&args, "key")?;
            let detail = crate::dumps::fetch_detail(adt, &key).await?;
            Ok(serde_json::to_value(detail).unwrap_or(json!({})))
        }
        "write_source" | "edit_code" | "create_object" => {
            use crate::objects::ObjectType;
            let sys = tool_system(&state, &args, caller.as_ref())?;
            // 只读分级（与 run_abap/cts/refactor 等写工具同规）：这四个最重的
            // 写工具此前漏了内联拦——read_only 系统经 MCP 仍可改源码/建对象，
            // 与工具描述「Blocked on read-only systems」直接矛盾（P1 修复）
            ensure_not_read_only(&sys, "write_source / edit_code / create_object")?;
            let tool = name; // 工具名（下方 name 会被对象名遮蔽）
            let otype = req_str(&args, "type")?;
            let name = req_str(&args, "name")?.to_uppercase();
            let group_hint = args.get("group").and_then(|v| v.as_str()).map(String::from);
            let transport = args
                .get("transport")
                .and_then(|v| v.as_str())
                .map(String::from);
            let create = args
                .get("create")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let description = args
                .get("description")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let devclass = args
                .get("devclass")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let rfc_enabled = args
                .get("rfc_enabled")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let doc = args.get("doc").and_then(|v| v.as_str()).map(String::from);
            let obj_type = ObjectType::parse(&otype).ok_or_else(|| RfcError {
                code: -1,
                status: 400,
                message: format!(
                    "type 必须是 prog/incl/class/intf/func/fugr/cds/dcl/bdef/srvd/srvb/msag/tabl/stru/package，收到: {otype}"
                ),
                key: "OBJECT_TYPE_INVALID".into(),
            })?;
            crate::server_objects::validate_object_name(&name)?;
            let group =
                crate::server_objects::resolve_group_if_needed(&sys, obj_type, &name, group_hint)
                    .await?;

            if tool == "create_object" {
                // SRVB 专用创建路径（元数据型对象，需 service_definition）
                if obj_type == ObjectType::Srvb {
                    let adt = sys.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
                    let srvb_spec = crate::objects::SrvbCreateSpec {
                        description: description.clone(),
                        devclass,
                        transport: transport.clone(),
                        service_definition: args
                            .get("service_definition")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                        binding_type: args
                            .get("binding_type")
                            .and_then(|v| v.as_str())
                            .unwrap_or("ODATA")
                            .to_string(),
                        binding_version: args
                            .get("binding_version")
                            .and_then(|v| v.as_str())
                            .unwrap_or("V4")
                            .to_string(),
                        binding_category: args
                            .get("binding_category")
                            .and_then(|v| v.as_str())
                            .unwrap_or("0")
                            .to_string(),
                    };
                    let activate = args
                        .get("activate")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(true);
                    return crate::objects::create_srvb_object(adt, &name, &srvb_spec, activate)
                        .await;
                }
                // 显式创建壳（可选首版源码一并写入激活）
                let spec = crate::objects::CreateSpec {
                    description: description.clone(),
                    devclass,
                    transport: transport.clone(),
                    software_component: args
                        .get("software_component")
                        .and_then(|v| v.as_str())
                        .map(String::from),
                };
                let desc_defaulted =
                    crate::objects::create_object(&sys, obj_type, &name, &group, &spec).await?;
                let mut out = json!({ "created": true, "type": obj_type.api_name(), "name": name });
                if desc_defaulted {
                    out["description_defaulted"] = json!(true);
                }
                if obj_type == ObjectType::Msag {
                    if let Some(msgs_val) = args.get("messages") {
                        let msgs: Vec<crate::objects::MessageEntry> =
                            serde_json::from_value(msgs_val.clone()).map_err(|e| RfcError {
                                code: -1,
                                status: 400,
                                message: format!("messages 字段非法: {e}"),
                                key: "JSON_INVALID".into(),
                            })?;
                        let adt = sys.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
                        let w = crate::objects::write_message_class(
                            adt,
                            &name,
                            &msgs,
                            Some(&description),
                            transport.as_deref(),
                        )
                        .await?;
                        out["write"] = w;
                    }
                    return Ok(out);
                }
                if let Some(src) = args
                    .get("source")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                {
                    if obj_type.has_source() {
                        let outcome = crate::objects::write_object_source(
                            &sys,
                            obj_type,
                            &name,
                            &group,
                            src,
                            transport.as_deref(),
                            true,
                            rfc_enabled,
                            doc.as_deref(),
                            true,
                            None,
                        )
                        .await?;
                        crate::objects::drain_pool_after_write(&sys, obj_type);
                        out["write"] = serde_json::to_value(outcome).unwrap_or_default();
                    }
                }
                return Ok(out);
            }

            // 函数描述后补（仅 func；create:true 时描述由建壳消费）。
            // 与 REST 同契约：非 func 的普通写入带 description = 字段误用，明确拒绝
            let desc_given = args
                .get("description")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let fm_desc = desc_given.filter(|_| obj_type == ObjectType::Function && !create);
            if desc_given.is_some() && !create && fm_desc.is_none() {
                return Err(RfcError {
                    code: -1,
                    status: 400,
                    message: format!(
                        "description 仅在 create:true（自动建壳）或 func 写入（描述后补）时可用——{} 的描述只在创建时写入",
                        obj_type.api_name()
                    ),
                    key: "DESCRIPTION_UPDATE_UNSUPPORTED".into(),
                });
            }
            let opts = crate::objects::WriteOpts {
                transport: transport.as_deref(),
                activate: true,
                create_desc: create.then_some(description.as_str()),
                rfc_enabled,
                doc: doc.as_deref(),
                fm_desc,
            };
            let outcome: serde_json::Value = if tool == "write_source" {
                let source = req_str(&args, "source")?;
                let o = crate::objects::write_object_maybe_create(
                    &sys, obj_type, &name, &group, &source, &opts,
                )
                .await?;
                serde_json::to_value(&o).unwrap_or_default()
            } else {
                let old_string = args
                    .get("old_string")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let new_string = args
                    .get("new_string")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                crate::objects::replace_object_maybe_create(
                    &sys,
                    obj_type,
                    &name,
                    &group,
                    &old_string,
                    &new_string,
                    &opts,
                )
                .await?
            };
            Ok(outcome)
        }
        "delete_object" => {
            use crate::objects::ObjectType;
            let sys = tool_system(&state, &args, caller.as_ref())?;
            // 只读分级（同 write_source 分支）：删对象在 read_only 系统上必须拒绝
            ensure_not_read_only(&sys, "delete_object")?;
            let otype = req_str(&args, "type")?;
            let name = req_str(&args, "name")?.to_uppercase();
            let group_hint = args.get("group").and_then(|v| v.as_str()).map(String::from);
            let transport = args
                .get("transport")
                .and_then(|v| v.as_str())
                .map(String::from);
            let obj_type = ObjectType::parse(&otype).ok_or_else(|| RfcError {
                code: -1,
                status: 400,
                message: format!(
                    "type 必须是 prog/incl/class/intf/func/fugr/cds/dcl/bdef/srvd/srvb/msag/tabl/stru/package，收到: {otype}"
                ),
                key: "OBJECT_TYPE_INVALID".into(),
            })?;
            crate::server_objects::validate_object_name(&name)?;
            let group =
                crate::server_objects::resolve_group_if_needed(&sys, obj_type, &name, group_hint)
                    .await?;
            let outcome =
                crate::objects::delete_object(&sys, obj_type, &name, &group, transport.as_deref())
                    .await?;
            crate::objects::drain_pool_after_write(&sys, obj_type);
            Ok(serde_json::to_value(outcome).unwrap_or_default())
        }
        "list_registry_apis" => {
            let q = args.get("q").and_then(|v| v.as_str()).map(String::from);
            let include_deleted = args
                .get("include_deleted")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let system = args
                .get("system")
                .and_then(|v| v.as_str())
                .map(String::from);
            let entries =
                crate::registry::list_entries(q.as_deref(), system.as_deref(), include_deleted)?;
            let count = entries.len();
            Ok(json!({ "count": count, "entries": entries }))
        }
        "get_gateway_info" => {
            // 与 GET /api/version 同源（version 模块内含懒加载缓存）
            Ok(crate::version::gateway_info(&state).await)
        }
        "where_used" => {
            let sys = tool_system(&state, &args, caller.as_ref())?;
            let fname = req_str(&args, "name")?.to_uppercase();
            crate::api::validate_func_name(&fname)?;
            let max = args
                .get("max")
                .and_then(|v| v.as_u64())
                .unwrap_or(200)
                .min(2000) as usize;
            let resp_name = fname.clone();
            // 与 HTTP 端点同款双通道：CROSS 索引主通道（对全部 FM 可见，
            // 企业系统常年维护），ADT 不可用/失败回退 RFC 环境引擎。
            let wu_sys = std::sync::Arc::clone(&sys);
            let (usages, channel) = match sys.adt.as_ref() {
                Some(adt) => {
                    match crate::discovery::read_where_used_cross(adt, &resp_name, max).await {
                        Ok(rows) => (rows, "cross_osql"),
                        Err(_) => (
                            rfc_where_used_blocking(&wu_sys, &fname, max).await,
                            "rfc_environment",
                        ),
                    }
                }
                None => (
                    rfc_where_used_blocking(&wu_sys, &fname, max).await,
                    "rfc_environment",
                ),
            };
            Ok(json!({
                "name": resp_name,
                "count": usages.len(),
                "usages": usages,
                "channel": channel,
            }))
        }
        "syntax_check" => {
            use crate::objects::ObjectType;
            let sys = tool_system(&state, &args, caller.as_ref())?;
            let adt = sys.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
            let otype = req_str(&args, "type")?;
            let name = req_str(&args, "name")?.to_uppercase();
            let source = req_str(&args, "source")?;
            let group_hint = args.get("group").and_then(|v| v.as_str()).map(String::from);
            let obj_type = ObjectType::parse(&otype).ok_or_else(|| RfcError {
                code: -1,
                status: 400,
                message: format!(
                    "type 必须是 prog/incl/class/intf/func/fugr/cds/dcl/bdef/srvd/tabl/stru，收到: {otype}"
                ),
                key: "OBJECT_TYPE_INVALID".into(),
            })?;
            crate::server_objects::validate_object_name(&name)?;
            let group =
                crate::server_objects::resolve_group_if_needed(&sys, obj_type, &name, group_hint)
                    .await?;
            let base = obj_type.base_rel(&name, &group);
            // FM 语法检查同样按 SEDI 形态（与写入口径一致）
            let source = if obj_type == ObjectType::Function {
                crate::objects::normalize_function_source(&source)
            } else {
                source
            };
            let issues = crate::objects::syntax_check(adt, &base, &source).await?;
            Ok(json!({ "type": otype, "name": name, "count": issues.len(), "issues": issues }))
        }
        "run_abap" => {
            let sys = tool_system(&state, &args, caller.as_ref())?;
            // REST 侧由路径守卫拦（*/abap/run 创建即写），MCP 同规内联拦
            ensure_not_read_only(&sys, "abap run（临时 classrun 类创建即写）")?;
            let body: crate::run::RunBody = parse_args("run_abap", strip_protocol_keys(&args))?;
            let resp = crate::run::abap_run_handler(
                crate::systems::Sap(std::sync::Arc::clone(&sys)),
                axum::Json(body),
            )
            .await?;
            debug_resp_json(resp).await
        }
        "run_aunit" => {
            let sys = tool_system(&state, &args, caller.as_ref())?;
            // junit4/raw 是 CI 透传格式（非 JSON 响应），MCP 恒用解析后的 JSON；
            // 剥掉 format 让其回落默认 json
            let mut a = strip_protocol_keys(&args);
            if let Some(m) = a.as_object_mut() {
                m.remove("format");
            }
            let body: crate::checks::AunitBody = parse_args("run_aunit", a)?;
            let resp = crate::checks::aunit_run_handler(
                crate::systems::Sap(std::sync::Arc::clone(&sys)),
                axum::Json(body),
            )
            .await?;
            debug_resp_json(resp).await
        }
        "run_atc" => {
            let sys = tool_system(&state, &args, caller.as_ref())?;
            let body: crate::checks::AtcBody = parse_args("run_atc", strip_protocol_keys(&args))?;
            let resp = crate::checks::atc_run_handler(
                crate::systems::Sap(std::sync::Arc::clone(&sys)),
                axum::Json(body),
            )
            .await?;
            debug_resp_json(resp).await
        }
        "cts_manage" => {
            let sys = tool_system(&state, &args, caller.as_ref())?;
            let sap = crate::systems::Sap(std::sync::Arc::clone(&sys));
            let action = req_str(&args, "action")?;
            let resp = match action.as_str() {
                // 读动作放行；建/改/放行/删与 REST 路径守卫同规（/cts/ 写域全拦）
                "list" => {
                    let q: crate::cts::ListQuery =
                        parse_args("cts_manage", strip_protocol_keys(&args))?;
                    crate::cts::list_requests_handler(sap, axum::extract::Query(q)).await?
                }
                "get" => {
                    let number = req_str(&args, "number")?;
                    crate::cts::get_request_handler(sap, axum::extract::Path(number)).await?
                }
                "create" => {
                    ensure_not_read_only(&sys, "CTS 建传输请求")?;
                    let body: crate::cts::CreateBody =
                        parse_args("cts_manage", strip_protocol_keys(&args))?;
                    crate::cts::create_request_handler(sap, axum::Json(body)).await?
                }
                "update" => {
                    ensure_not_read_only(&sys, "CTS 改传输请求描述")?;
                    let number = req_str(&args, "number")?;
                    let body: crate::cts::UpdateBody =
                        parse_args("cts_manage", strip_protocol_keys(&args))?;
                    crate::cts::update_request_handler(
                        sap,
                        axum::extract::Path(number),
                        axum::Json(body),
                    )
                    .await?
                }
                "release" | "delete" => {
                    ensure_not_read_only(&sys, "CTS 放行/删除传输请求")?;
                    let number = req_str(&args, "number")?;
                    let q: crate::cts::ReleaseQuery =
                        parse_args("cts_manage", strip_protocol_keys(&args))?;
                    if action == "release" {
                        crate::cts::release_request_handler(
                            sap,
                            axum::extract::Path(number),
                            axum::extract::Query(q),
                        )
                        .await?
                    } else {
                        crate::cts::delete_request_handler(
                            sap,
                            axum::extract::Path(number),
                            axum::extract::Query(q),
                        )
                        .await?
                    }
                }
                other => {
                    return Err(RfcError {
                        code: -1,
                        status: 400,
                        message: format!(
                        "未知 cts_manage action: {other}（create/list/get/update/release/delete）"
                    ),
                        key: "MCP_ARG_INVALID".into(),
                    })
                }
            };
            debug_resp_json(resp).await
        }
        "debug_manage" => {
            let sys = tool_system(&state, &args, caller.as_ref())?;
            let action = req_str(&args, "action")?;
            let resp = match action.as_str() {
                "bp_set" => {
                    // args 里带协议级 `action`（和 `system`），BpSetBody 是 deny_unknown_fields——剥掉再反序列化
                    let mut a = args.clone();
                    if let Some(m) = a.as_object_mut() {
                        m.remove("action");
                        m.remove("system");
                    }
                    let body: crate::debug::BpSetBody = serde_json::from_value(a).map_err(|e| {
                        RfcError { code: -1, status: 400, message: format!("bp_set arguments: {e}"), key: "JSON_INVALID".into() }
                    })?;
                    crate::debug::bp_set_handler(crate::systems::Sap(std::sync::Arc::clone(&sys)), axum::Json(body)).await?
                }
                "bp_list" => crate::debug::bp_list_handler(crate::systems::Sap(std::sync::Arc::clone(&sys))).await?,
                "bp_clear" => crate::debug::bp_clear_handler(crate::systems::Sap(std::sync::Arc::clone(&sys))).await?,
                "bp_delete" => {
                    let id = req_str(&args, "id")?;
                    crate::debug::bp_delete_handler(crate::systems::Sap(std::sync::Arc::clone(&sys)), axum::extract::Path(id)).await?
                }
                "session_start" => {
                    let body = crate::debug::SessionCreateBody {
                        listen_secs: args.get("listen_secs").and_then(|v| v.as_u64()).unwrap_or(60),
                    };
                    crate::debug::session_create_handler(crate::systems::Sap(std::sync::Arc::clone(&sys)), Some(axum::Json(body))).await?
                }
                "session_close" => {
                    let sid = req_str(&args, "sid")?;
                    crate::debug::session_close_handler(crate::systems::Sap(std::sync::Arc::clone(&sys)), axum::extract::Path(sid)).await?
                }
                other => return Err(RfcError {
                    code: -1,
                    status: 400,
                    message: format!("未知 debug_manage action: {other}（bp_set/bp_list/bp_clear/bp_delete/session_start/session_close）"),
                    key: "MCP_ARG_INVALID".into(),
                }),
            };
            debug_resp_json(resp).await
        }
        "debug_inspect" => {
            let sys = tool_system(&state, &args, caller.as_ref())?;
            let action = req_str(&args, "action")?;
            let sid = req_str(&args, "sid")?;
            // 只读分级与 HTTP 中间件同规：变量写被 read_only 系统拦
            if action == "var_write" && sys.read_only {
                return Err(RfcError {
                    code: -1,
                    status: 403,
                    message: "该系统为只读（read_only）：调试观察可用，变量写被禁".into(),
                    key: "READ_ONLY".into(),
                });
            }
            let resp = match action.as_str() {
                "status" => crate::debug::session_status_handler(crate::systems::Sap(std::sync::Arc::clone(&sys)), axum::extract::Path(sid)).await?,
                "stack" => crate::debug::session_stack_handler(crate::systems::Sap(std::sync::Arc::clone(&sys)), axum::extract::Path(sid)).await?,
                "variables" => {
                    let parent = args.get("parent").and_then(|v| v.as_str()).map(String::from);
                    let frame = args.get("frame").and_then(|v| v.as_u64());
                    crate::debug::session_variables_handler(
                        crate::systems::Sap(std::sync::Arc::clone(&sys)),
                        axum::extract::Path(sid),
                        axum::extract::Query(crate::debug::VarQuery { parent, frame }),
                    ).await?
                }
                "var_write" => {
                    let name = req_str(&args, "name")?;
                    let value = req_str(&args, "value")?;
                    crate::debug::variable_write_handler(
                        crate::systems::Sap(std::sync::Arc::clone(&sys)),
                        axum::extract::Path((sid, name)),
                        axum::Json(crate::debug::VarWriteBody { value }),
                    ).await?
                }
                "step" => {
                    let step = req_str(&args, "step")?;
                    crate::debug::session_control_handler(
                        crate::systems::Sap(std::sync::Arc::clone(&sys)),
                        axum::extract::Path(sid),
                        axum::Json(crate::debug::ControlBody { action: step }),
                    ).await?
                }
                other => return Err(RfcError {
                    code: -1,
                    status: 400,
                    message: format!("未知 debug_inspect action: {other}（status/stack/variables/var_write/step）"),
                    key: "MCP_ARG_INVALID".into(),
                }),
            };
            debug_resp_json(resp).await
        }
        "navigate_object" => {
            use crate::objects::ObjectType;
            let sys = tool_system(&state, &args, caller.as_ref())?;
            let adt = sys.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
            let action = req_str(&args, "action")?;
            let otype = req_str(&args, "type")?;
            let obj_name = req_str(&args, "name")?.to_uppercase();
            let group_hint = args.get("group").and_then(|v| v.as_str()).map(String::from);
            let obj_type = ObjectType::parse(&otype).ok_or_else(|| RfcError {
                code: -1,
                status: 400,
                message: format!(
                    "type 必须是 prog/incl/class/intf/func/fugr/cds/dcl/bdef/srvd/srvb/msag/tabl/stru/package，收到: {otype}"
                ),
                key: "OBJECT_TYPE_INVALID".into(),
            })?;
            crate::server_objects::validate_object_name(&obj_name)?;
            match action.as_str() {
                "where_used" => {
                    let group =
                        crate::server_objects::resolve_group_if_needed(&sys, obj_type, &obj_name, group_hint)
                            .await?;
                    let max = args.get("max").and_then(|v| v.as_u64()).map(|n| n as usize);
                    crate::navigate::object_where_used(adt, obj_type, &obj_name, &group, max).await
                }
                "outline" => {
                    let group =
                        crate::server_objects::resolve_group_if_needed(&sys, obj_type, &obj_name, group_hint)
                            .await?;
                    let version = args.get("version").and_then(|v| v.as_str());
                    crate::navigate::object_outline(adt, obj_type, &obj_name, &group, version).await
                }
                "hierarchy" => {
                    let direction = args.get("direction").and_then(|v| v.as_str());
                    crate::navigate::object_hierarchy(adt, obj_type, &obj_name, direction).await
                }
                "context" => {
                    let group =
                        crate::server_objects::resolve_group_if_needed(&sys, obj_type, &obj_name, group_hint)
                            .await?;
                    let max_deps = args
                        .get("max_deps")
                        .and_then(|v| v.as_u64())
                        .map(|n| n as usize);
                    let include_std = args
                        .get("include_standard")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    crate::navigate::object_context(
                        adt,
                        obj_type,
                        &obj_name,
                        &group,
                        max_deps,
                        include_std,
                    )
                    .await
                }
                "versions" => {
                    let group =
                        crate::server_objects::resolve_group_if_needed(&sys, obj_type, &obj_name, group_hint)
                            .await?;
                    let include = args.get("include").and_then(|v| v.as_str());
                    crate::navigate::object_versions_list(adt, obj_type, &obj_name, &group, include)
                        .await
                }
                "version_source" => {
                    let group =
                        crate::server_objects::resolve_group_if_needed(&sys, obj_type, &obj_name, group_hint)
                            .await?;
                    let ver_id = req_str(&args, "version_id")?;
                    let include = args.get("include").and_then(|v| v.as_str());
                    crate::navigate::object_version_source(
                        adt, obj_type, &obj_name, &group, &ver_id, include,
                    )
                    .await
                }
                other => Err(RfcError {
                    code: -1,
                    status: 400,
                    message: format!(
                        "未知 navigate_object action: {other}（where_used/outline/hierarchy/versions/version_source）"
                    ),
                    key: "MCP_ARG_INVALID".into(),
                }),
            }
        }
        "batch_activate" => {
            let sys = tool_system(&state, &args, caller.as_ref())?;
            if sys.read_only || crate::settings::current().read_only {
                return Err(RfcError {
                    code: -1,
                    status: 403,
                    message: "只读模式已启用（read_only），批量激活被禁用".into(),
                    key: "READ_ONLY".into(),
                });
            }
            let items: Vec<crate::navigate::BatchObjectItem> = args
                .get("objects")
                .cloned()
                .ok_or_else(|| RfcError {
                    code: -1,
                    status: 400,
                    message: "missing required array argument: objects".into(),
                    key: "ARG_MISSING".into(),
                })
                .and_then(|v| {
                    serde_json::from_value(v).map_err(|e| RfcError {
                        code: -1,
                        status: 400,
                        message: format!("invalid objects array: {e}"),
                        key: "JSON_INVALID".into(),
                    })
                })?;
            let retry = args
                .get("retry_individually")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            crate::navigate::activate_objects_batch(&sys, &items, retry).await
        }
        "format_abap" => {
            let sys = tool_system(&state, &args, caller.as_ref())?;
            let adt = sys.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
            let source = req_str(&args, "source")?;
            crate::navigate::format_abap_source(adt, &source).await
        }
        "repo_manage" => {
            let sys = tool_system(&state, &args, caller.as_ref())?;
            let sap = crate::systems::Sap(std::sync::Arc::clone(&sys));
            let action = req_str(&args, "action")?;
            // strip 协议级键后按 body 形状透传（handler 自带 deny_unknown_fields）
            let mut a = args.clone();
            if let Some(m) = a.as_object_mut() {
                m.remove("action");
                m.remove("system");
            }
            let resp = match action.as_str() {
                "list" => crate::repos::list_handler(sap).await?,
                "add" => {
                    let body: crate::repos::AddBody =
                        serde_json::from_value(a).map_err(|e| RfcError {
                            code: -1,
                            status: 400,
                            message: format!("repo add arguments: {e}"),
                            key: "MCP_ARG_INVALID".into(),
                        })?;
                    crate::repos::add_handler(sap, axum::Json(body)).await?
                }
                "status" => {
                    let package = req_str(&args, "package")?;
                    let q = crate::repos::StatusQuery {
                        refresh: args
                            .get("refresh")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false),
                        all: args.get("all").and_then(|v| v.as_bool()).unwrap_or(false),
                    };
                    crate::repos::status_handler(
                        sap,
                        axum::extract::Path(package),
                        axum::extract::Query(q),
                    )
                    .await?
                }
                "delete" => {
                    let package = req_str(&args, "package")?;
                    crate::repos::delete_handler(sap, axum::extract::Path(package)).await?
                }
                other => {
                    return Err(RfcError {
                        code: -1,
                        status: 400,
                        message: format!(
                            "未知 repo_manage action: {other}（list/add/status/delete）"
                        ),
                        key: "MCP_ARG_INVALID".into(),
                    })
                }
            };
            debug_resp_json(resp).await
        }
        "repo_sync" => {
            let sys = tool_system(&state, &args, caller.as_ref())?;
            let sap = crate::systems::Sap(std::sync::Arc::clone(&sys));
            let action = req_str(&args, "action")?;
            let package = req_str(&args, "package")?;
            let mut a = args.clone();
            if let Some(m) = a.as_object_mut() {
                m.remove("action");
                m.remove("system");
                m.remove("package");
            }
            let resp = match action.as_str() {
                "pull" => {
                    let body: crate::repos::PullBody =
                        serde_json::from_value(a).map_err(|e| RfcError {
                            code: -1,
                            status: 400,
                            message: format!("repo pull arguments: {e}"),
                            key: "MCP_ARG_INVALID".into(),
                        })?;
                    crate::repos::pull_handler(
                        sap,
                        axum::extract::Path(package),
                        Some(axum::Json(body)),
                    )
                    .await?
                }
                "push" => {
                    let body: crate::repos::PushBody =
                        serde_json::from_value(a).map_err(|e| RfcError {
                            code: -1,
                            status: 400,
                            message: format!("repo push arguments: {e}"),
                            key: "MCP_ARG_INVALID".into(),
                        })?;
                    crate::repos::push_handler(sap, axum::extract::Path(package), axum::Json(body))
                        .await?
                }
                other => {
                    return Err(RfcError {
                        code: -1,
                        status: 400,
                        message: format!("未知 repo_sync action: {other}（pull/push）"),
                        key: "MCP_ARG_INVALID".into(),
                    })
                }
            };
            debug_resp_json(resp).await
        }
        _ => {
            // 瘦插件 MCP 镜像（热发现的插件每 op 一个工具）
            let sys = tool_system(&state, &args, caller.as_ref())?;
            match crate::thin_plugins::mcp_dispatch(sys, name, &args).await {
                Some(result) => result,
                None => Err(RfcError {
                    code: -1,
                    status: 404,
                    message: format!("unknown tool: {name}"),
                    key: "TOOL_NOT_FOUND".into(),
                }),
            }
        }
    }
}

fn req_str(args: &Value, key: &str) -> Result<String, RfcError> {
    args.get(key)
        .and_then(|v| v.as_str())
        .map(String::from)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| RfcError {
            code: -1,
            status: 400,
            message: format!("missing required string argument: {key}"),
            key: "ARG_MISSING".into(),
        })
}

/// 剥掉协议级键（action/system）后交反序列化——这些键属于工具面，
/// 不属于目标 REST body 的形状
fn strip_protocol_keys(args: &Value) -> Value {
    let mut a = args.clone();
    if let Some(m) = a.as_object_mut() {
        m.remove("action");
        m.remove("system");
    }
    a
}

/// 工具参数 → REST body 反序列化（错误统一 400 MCP_ARG_INVALID，可自纠错）
fn parse_args<T: serde::de::DeserializeOwned>(tool: &str, args: Value) -> Result<T, RfcError> {
    serde_json::from_value(args).map_err(|e| RfcError {
        code: -1,
        status: 400,
        message: format!("{tool} arguments: {e}"),
        key: "MCP_ARG_INVALID".into(),
    })
}

/// 只读分级：REST 侧由路径守卫拦（*/abap/run、/cts/ 写域、批量激活），
/// MCP 逐工具同规内联拦——/mcp 路由本身刻意不在只读守卫范围（执行面）
fn ensure_not_read_only(
    sys: &std::sync::Arc<crate::systems::SystemHandle>,
    what: &str,
) -> Result<(), RfcError> {
    if sys.read_only || crate::settings::current().read_only {
        return Err(RfcError {
            code: -1,
            status: 403,
            message: format!("只读模式已启用（read_only），{what} 被禁用"),
            key: "READ_ONLY".into(),
        });
    }
    Ok(())
}

#[cfg(test)]
// v1.0.0 的分发函数追加在文件尾（call_v1_tool/v1_tools_manifest）——
// 模块文件超 2000 行后重组收益低，先压告警
#[allow(clippy::items_after_test_module)]
mod tests;

// ========================================================================
// v1.0.0 新功能面 MCP 分发（P1-P9 镜像——复用 REST handler，零逻辑分叉）
// ========================================================================

fn v1_tool_names() -> &'static [&'static str] {
    &[
        "quickfix_proposals",
        "quickfix_apply",
        "atc_exempt_manage",
        "transport_diff",
        "object_diff",
        "delete_check",
        "get_method_source",
        "set_method_source",
        "refactor_manage",
        "complete_code",
        "watchpoint_manage",
        "logpoint_manage",
        "cloud_check",
        "trace_manage",
        "rap_manage",
    ]
}

/// None = 工具名不在 v1 面（调用方回退旧 match）。
async fn call_v1_tool(
    state: SharedState,
    name: &str,
    args: Value,
    caller: Option<crate::users::Caller>,
) -> Result<Value, RfcError> {
    if !v1_tool_names().contains(&name) {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: format!("工具 {name} 不在 v1 面"),
            key: "TOOL_UNKNOWN".into(),
        });
    }
    let sys = match tool_system(&state, &args, caller.as_ref()) {
        Ok(s) => s,
        Err(e) => return Err(e),
    };
    let sap = crate::systems::Sap(std::sync::Arc::clone(&sys));
    let args_owned = strip_protocol_keys(&args);
    let args = &args_owned;
    let st = axum::extract::State(state);
    let result = match name {
        "quickfix_proposals" => {
            let body: crate::quickfix::ProposalsBody = parse_args(name, args.clone())?;
            crate::quickfix::proposals_handler(st, sap, axum::Json(body))
                .await
                .map(|j| j.0)
        }
        "quickfix_apply" => {
            ensure_not_read_only(&sys, "quickfix apply")?;
            let body: crate::quickfix::ApplyBody = parse_args(name, args.clone())?;
            crate::quickfix::apply_handler(st, sap, axum::Json(body))
                .await
                .map(|j| j.0)
        }
        "atc_exempt_manage" => {
            let action = args.get("action").and_then(|v| v.as_str()).unwrap_or("");
            let marker = req_str(args, "marker")?;
            match action {
                "proposal" => {
                    crate::checks::exemption_proposal_handler(sap, axum::extract::Path(marker))
                        .await
                        .map(|j| j.0)
                }
                "request" => {
                    ensure_not_read_only(&sys, "exemption request")?;
                    let body: crate::checks::ExemptionRequestBody = parse_args(name, args.clone())?;
                    crate::checks::exemption_request_handler(
                        sap,
                        axum::extract::Path(marker),
                        Some(axum::Json(body)),
                    )
                    .await
                    .map(|j| j.0)
                }
                other => Err(RfcError {
                    code: -1,
                    status: 400,
                    message: format!("action 须为 proposal | request（收到 {other:?}）"),
                    key: "TOOL_ARGS_INVALID".into(),
                }),
            }
        }
        "transport_diff" => {
            let number = req_str(args, "number")?;
            let q: crate::transport_diff::DiffQuery = parse_args(name, args.clone())?;
            crate::transport_diff::transport_diff_handler(
                st,
                sap,
                axum::extract::Path(number),
                axum::extract::Query(q),
            )
            .await
            .map(|j| j.0)
        }
        "object_diff" => {
            let obj_type = match crate::objects::ObjectType::parse(&req_str(args, "type")?) {
                Some(t) => t,
                None => {
                    return Err(RfcError {
                        code: -1,
                        status: 400,
                        message: "未知对象类型".into(),
                        key: "OBJECT_TYPE_INVALID".into(),
                    });
                }
            };
            let name_o = req_str(args, "name")?;
            let group = match crate::server_objects::resolve_group_if_needed(
                &sys,
                obj_type,
                &name_o,
                args.get("group").and_then(|v| v.as_str()).map(String::from),
            )
            .await
            {
                Ok(g) => g,
                Err(e) => return Err(e),
            };
            let adt_ep = match sys.adt.as_ref() {
                Some(a) => a,
                None => return Err(crate::adt::adt_disabled()),
            };
            let spec = crate::navigate::VersionDiffSpec {
                adt: adt_ep,
                obj_type,
                name: &name_o,
                group: &group,
                include: args.get("include").and_then(|v| v.as_str()),
                from_sel: args.get("from").and_then(|v| v.as_str()),
                to_sel: args.get("to").and_then(|v| v.as_str()),
                context: args.get("context").and_then(|v| v.as_u64()).unwrap_or(3) as usize,
            };
            crate::navigate::object_version_diff(spec).await
        }
        "delete_check" => {
            let body: crate::delete_check::DeleteCheckBody = parse_args(name, args.clone())?;
            crate::delete_check::delete_check_handler(st, sap, axum::Json(body))
                .await
                .map(|j| j.0)
        }
        "get_method_source" => {
            let method = req_str(args, "method")?;
            let name_c = req_str(args, "name")?;
            let q: crate::method_source::MethodQuery = parse_args(name, args.clone())?;
            crate::method_source::get_method_handler(
                sap,
                axum::extract::Path((name_c, method)),
                axum::extract::Query(q),
            )
            .await
            .map(|j| j.0)
        }
        "set_method_source" => {
            ensure_not_read_only(&sys, "set_method_source")?;
            let method = req_str(args, "method")?;
            let name_c = req_str(args, "name")?;
            let body: crate::method_source::MethodPutBody = parse_args(name, args.clone())?;
            crate::method_source::put_method_handler(
                sap,
                axum::extract::Path((name_c, method)),
                axum::Json(body),
            )
            .await
            .map(|j| j.0)
        }
        "refactor_manage" => {
            let step = args.get("step").and_then(|v| v.as_str()).unwrap_or("");
            if step != "evaluate" {
                ensure_not_read_only(&sys, "refactor preview/execute")?;
            }
            let body: crate::refactor::RefactorBody = parse_args(name, args.clone())?;
            crate::refactor::refactor_handler(st, sap, axum::Json(body))
                .await
                .map(|j| j.0)
        }
        "complete_code" => {
            let body: crate::complete::CompleteBody = parse_args(name, args.clone())?;
            crate::complete::complete_handler(st, sap, axum::Json(body))
                .await
                .map(|j| j.0)
        }
        "watchpoint_manage" => {
            let action = args.get("action").and_then(|v| v.as_str()).unwrap_or("");
            let sid = req_str(args, "sid")?;
            match action {
                "set" => {
                    ensure_not_read_only(&sys, "watchpoint set")?;
                    let body: crate::debug::WatchpointCreate = parse_args(name, args.clone())?;
                    crate::debug::watchpoint_create_handler(
                        sap,
                        axum::extract::Path(sid),
                        axum::Json(body),
                    )
                    .await
                    .map(|j| j.0)
                }
                "change" => {
                    ensure_not_read_only(&sys, "watchpoint change")?;
                    let id = req_str(args, "id")?;
                    let q: crate::debug::WatchpointUpdate = parse_args(name, args.clone())?;
                    crate::debug::watchpoint_update_handler(
                        sap,
                        axum::extract::Path((sid, id)),
                        axum::extract::Query(q),
                    )
                    .await
                    .map(|j| j.0)
                }
                "delete" => {
                    ensure_not_read_only(&sys, "watchpoint delete")?;
                    let id = req_str(args, "id")?;
                    crate::debug::watchpoint_delete_handler(sap, axum::extract::Path((sid, id)))
                        .await
                        .map(|j| j.0)
                }
                other => Err(RfcError {
                    code: -1,
                    status: 400,
                    message: format!("action 须为 set | change | delete（收到 {other:?}）"),
                    key: "TOOL_ARGS_INVALID".into(),
                }),
            }
        }
        "logpoint_manage" => {
            let action = args.get("action").and_then(|v| v.as_str()).unwrap_or("");
            match action {
                "create" => {
                    ensure_not_read_only(&sys, "logpoint create")?;
                    let body: crate::logpoints::LogpointBody = parse_args(name, args.clone())?;
                    crate::logpoints::create_handler(st, sap, axum::Json(body))
                        .await
                        .map(|j| j.0)
                }
                "list" => {
                    let q: crate::logpoints::LogpointListQuery = parse_args(name, args.clone())?;
                    crate::logpoints::list_handler(st, sap, axum::extract::Query(q))
                        .await
                        .map(|j| j.0)
                }
                "logs" => {
                    let id = req_str(args, "id")?;
                    let q: crate::logpoints::LogsQuery = parse_args(name, args.clone())?;
                    crate::logpoints::logs_handler(
                        st,
                        sap,
                        axum::extract::Path(id),
                        axum::extract::Query(q),
                    )
                    .await
                    .map(|j| j.0)
                }
                "delete" => {
                    ensure_not_read_only(&sys, "logpoint delete")?;
                    let id = req_str(args, "id")?;
                    crate::logpoints::delete_handler(st, sap, axum::extract::Path(id))
                        .await
                        .map(|j| j.0)
                }
                other => Err(RfcError {
                    code: -1,
                    status: 400,
                    message: format!("action 须为 create | list | logs | delete（收到 {other:?}）"),
                    key: "TOOL_ARGS_INVALID".into(),
                }),
            }
        }
        "cloud_check" => {
            let body: crate::cloud_readiness::CloudCheckBody = parse_args(name, args.clone())?;
            crate::cloud_readiness::check_handler(st, sap, axum::Json(body))
                .await
                .map(|j| j.0)
        }
        "trace_manage" => {
            let action = args.get("action").and_then(|v| v.as_str()).unwrap_or("");
            match action {
                "list" | "requests" => {
                    let q: crate::traces::TraceListQuery = parse_args(name, args.clone())?;
                    if action == "list" {
                        crate::traces::list_handler(sap, axum::extract::Query(q))
                            .await
                            .map(|j| j.0)
                    } else {
                        crate::traces::requests_handler(sap, axum::extract::Query(q))
                            .await
                            .map(|j| j.0)
                    }
                }
                "params" => {
                    ensure_not_read_only(&sys, "trace parameters")?;
                    let body: crate::traces::TraceParameters = parse_args(name, args.clone())?;
                    crate::traces::parameters_handler(st, sap, axum::Json(body))
                        .await
                        .map(|j| j.0)
                }
                "config" => {
                    ensure_not_read_only(&sys, "trace config")?;
                    let body: crate::traces::TraceRequestBody = parse_args(name, args.clone())?;
                    crate::traces::create_request_handler(st, sap, axum::Json(body))
                        .await
                        .map(|j| j.0)
                }
                "hitlist" | "dbaccesses" | "statements" => {
                    let id = req_str(args, "id")?;
                    let q: crate::traces::AnalysisQuery = parse_args(name, args.clone())?;
                    match action {
                        "hitlist" => crate::traces::hitlist_handler(
                            sap,
                            axum::extract::Path(id),
                            axum::extract::Query(q),
                        )
                        .await
                        .map(|j| j.0),
                        "dbaccesses" => crate::traces::dbaccesses_handler(
                            sap,
                            axum::extract::Path(id),
                            axum::extract::Query(q),
                        )
                        .await
                        .map(|j| j.0),
                        _ => crate::traces::statements_handler(
                            sap,
                            axum::extract::Path(id),
                            axum::extract::Query(q),
                        )
                        .await
                        .map(|j| j.0),
                    }
                }
                "delete" => {
                    ensure_not_read_only(&sys, "trace delete")?;
                    let id = req_str(args, "id")?;
                    // requests/{id} 前缀归 delete_request；其余归 delete_trace
                    if args.get("kind").and_then(|v| v.as_str()) == Some("request") {
                        crate::traces::delete_request_handler(sap, axum::extract::Path(id))
                            .await
                            .map(|j| j.0)
                    } else {
                        crate::traces::delete_trace_handler(sap, axum::extract::Path(id))
                            .await
                            .map(|j| j.0)
                    }
                }
                other => Err(RfcError {
                    code: -1,
                    status: 400,
                    message: format!("action 不支持: {other:?}"),
                    key: "TOOL_ARGS_INVALID".into(),
                }),
            }
        }
        "rap_manage" => {
            let action = args.get("action").and_then(|v| v.as_str()).unwrap_or("");
            match action {
                "generators" => {
                    let q: crate::rapgen::GeneratorsQuery = parse_args(name, args.clone())?;
                    crate::rapgen::generators_handler(sap, axum::extract::Query(q))
                        .await
                        .map(|j| j.0)
                }
                "validation" | "schema" | "content" | "preview" => {
                    let body: crate::rapgen::GenContentBody = parse_args(name, args.clone())?;
                    match action {
                        "validation" => crate::rapgen::validation_post_handler(
                            st,
                            sap,
                            axum::extract::Path(req_str(args, "generator")?),
                            axum::Json(body),
                        )
                        .await
                        .map(|j| j.0),
                        "schema" | "content" => {
                            let q = crate::rapgen::GenOpQuery {
                                referenced_object: Some(body.referenced_object.clone()),
                                package: body.package.clone(),
                            };
                            if action == "schema" {
                                crate::rapgen::schema_handler(
                                    sap,
                                    axum::extract::Path(req_str(args, "generator")?),
                                    axum::extract::Query(q),
                                )
                                .await
                                .map(|j| j.0)
                            } else {
                                crate::rapgen::content_handler(
                                    sap,
                                    axum::extract::Path(req_str(args, "generator")?),
                                    axum::extract::Query(q),
                                )
                                .await
                                .map(|j| j.0)
                            }
                        }
                        _ => crate::rapgen::preview_handler(
                            st,
                            sap,
                            axum::extract::Path(req_str(args, "generator")?),
                            axum::Json(body),
                        )
                        .await
                        .map(|j| j.0),
                    }
                }
                "generate" | "run" => {
                    ensure_not_read_only(&sys, "RAP generate")?;
                    if action == "run" {
                        let body: crate::rapgen::RapRunBody = parse_args(name, args.clone())?;
                        crate::rapgen::run_handler(st, sap, axum::Json(body))
                            .await
                            .map(|j| j.0)
                    } else {
                        let body: crate::rapgen::GenerateBody = parse_args(name, args.clone())?;
                        crate::rapgen::generate_handler(
                            sap,
                            axum::extract::Path(req_str(args, "generator")?),
                            axum::Json(body),
                        )
                        .await
                        .map(|j| j.0)
                    }
                }
                other => Err(RfcError {
                    code: -1,
                    status: 400,
                    message: format!("action 不支持: {other:?}"),
                    key: "TOOL_ARGS_INVALID".into(),
                }),
            }
        }
        _ => Err(RfcError {
            code: -1,
            status: 400,
            message: format!("工具 {name} 不在 v1 面"),
            key: "TOOL_UNKNOWN".into(),
        }),
    };
    result
}

pub mod prompts;
