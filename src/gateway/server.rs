//! axum HTTP 服务：路由、handler、共享状态。
//!
//! 共享状态是 `Arc<SystemRegistry>`（v0.16 多系统）：每系统一个
//! [`crate::systems::SystemHandle`]（连接池 + ADT 端点 + 元数据缓存）。
//! 无前缀路径路由到默认系统；`/api/s/{system}/...` 由 [`ScopeService`]
//! 改写后命中同一套路由（见 [`app`]）。
//! handler 内通过 `tokio::task::spawn_blocking` 把 FFI 执行丢到阻塞线程池，
//! 不同请求可拿到不同连接并行执行 SAP 调用；同时让非 Send 的裸指针类型
//! 只存在于阻塞闭包内，不跨 await 点，保证 future 干净 Send。

use crate::api::{InvokeRequest, InvokeResponse};
use crate::error::RfcError;
use crate::runtime::{
    begin_drain, drain_secs, is_draining, metrics_render, rate_limit_check, run_blocking,
    run_invoke_and_log, runtime_mode_active, SharedState,
};
use crate::server_functions::{
    ddic_field_handler, ddic_type_handler, dump_detail_handler, dumps_grouped_handler,
    dumps_list_handler, function_route_dispatcher, openapi_dynamic_handler, program_source_handler,
    search_functions_handler, table_read_handler,
};
use crate::server_objects::{
    object_delete_handler, object_get_handler, object_post_handler, object_write_handler,
};
use crate::systems::{Sap, Scope};
use axum::response::IntoResponse;
use axum::{routing::post, Json, Router};
use std::sync::Arc;
use std::time::Duration;

/// runtime 档位下该请求是否放行（纯函数，便于单测）。
/// 放行面：注册表读（GET，消费方发现）+ 平坦调用；其余 /api/* 与 /mcp 全拦。
fn runtime_mode_allows(method: &axum::http::Method, path: &str) -> bool {
    if path == "/api/registry" || path.starts_with("/api/registry/") {
        return *method == axum::http::Method::GET;
    }
    if path.starts_with("/api/invokes/") {
        // 审计端点（GET /api/invokes/audit）不放行：runtime 只留最小面
        return *method == axum::http::Method::POST;
    }
    false
}

/// runtime 档位守卫：拦截开发面（403 RUNTIME_MODE），与 read_only 守卫同层。
async fn runtime_mode_guard(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Result<axum::response::Response, RfcError> {
    let path = req.uri().path().to_string();
    let method = req.method().clone();
    if runtime_mode_active() && !runtime_mode_allows(&method, &path) {
        return Err(RfcError {
            code: -1,
            status: 403,
            message: format!(
                "运行档位已启用（SAP_MODE=runtime），仅保留注册表读与 /api/invokes 调用: {} {}",
                method, path
            ),
            key: "RUNTIME_MODE".into(),
        });
    }
    Ok(next.run(req).await)
}

/// 只读模式下该请求是否应被拦截（纯函数，便于单测）。
///
/// 语义是 **SAP 对象面默认拒绝**：对象面（下列前缀）上一切非 GET/HEAD 请求
/// 默认拦截，只有显式归入"只读安全"的才放行。此前是 deny-list（枚举写端点），
/// 缺陷是新增写端点/动作忘了归类时**静默绕过**守卫；现在漏归类 = 被拦
/// （fail-closed），加路由必须对照本函数 consciously 归类。
///
/// 对象面（默认拒绝域）：
/// - `/api/adt/**` 通用代理——写方法全拦（GET/HEAD 放行）；
/// - `/api/objects/**`——PUT/DELETE 全拦；POST 按动作放行清单（`syntax`/
///   `grep` 不落库；`validate` / `delete-check` 是建前校验 / 删除前检查，
///   打 ADT 校验资源、零写入），**未知动作默认拦**；
/// - `/api/import/**`——整批写；唯一例外 `dry_run=true`（零写入预检）；
/// - `/api/cts/**`——传输域写；GET 放行；
/// - `*/abap/run`——创建临时对象（创建即写）；
/// - `/api/debug/**`——观察面放行（断点集/清、listen、栈、变量读、步进、
///   会话清理、观察点，v0.22 文档语义），仅变量写拦；
/// - `/api/repos/**`——abapGit 桥通道写面（注册/pull/push/注销/装桥/切分支）
///   非 GET 全拦，GET 放行；免桥 ADT 面的 `external-info`（注册前预检）与
///   `{package}/check`（pull 仿真，零写入）是读语义 POST，放行；
/// - `POST /api/quickfixes/apply`——本地 splice 后走写管线（锁→写→激活）。
///
/// 对象面之外由 handler 内联 `ensure_writable` 把守（不在本函数的路径规则里）：
/// `/api/refactoring`（evaluate 以外的 step）、`/api/debug/logpoints` 写、
/// `/api/traces` 配置与删除、`/api/rap/**` 生成与 `/api/services/**` 发布。
///
/// 刻意**不在**本守卫范围（与 SAP_READ_ONLY 的文档语义一致）：
/// - **配置面**（/api/setup、/api/settings、/api/registry、/api/admin/**）：
///   网关自身状态由 admin_write_gate（回环/鉴权）单独把守——且 PUT /api/settings
///   正是运行期只读开关本身，不能被它锁死；
/// - **执行面**（/api/rfc、/api/invokes、/mcp、/api/tests/aunit、/api/atc/run、
///   /api/table/*、/api/functions/search、/api/abap/format）：SAP 侧授权是
///   执行边界（AGENTS.md「read_only 部署」节）。
///
/// 路径匹配对作用域形态宽容（`/api/s/{sys}/cts/...` 等旧前缀也会命中）——
/// 正常请求到本守卫时已被 [`ScopeService`] 改写为无前缀形态，这里只是防御。
fn is_read_only_blocked(method: &axum::http::Method, uri: &axum::http::Uri) -> bool {
    use axum::http::Method as M;
    if matches!(*method, M::GET | M::HEAD) {
        return false; // 对象面读端点只挂 GET/HEAD，一律放行
    }
    let path = uri.path();
    // ① ADT 通用代理：任何方法透传——写方法一律拦
    if path.starts_with("/api/adt/") {
        return crate::adt::is_write_method(method);
    }
    // ② ABAP 对象写编排
    if path.starts_with("/api/objects/") {
        if matches!(*method, M::PUT | M::DELETE) {
            return true; // 全量写 source / 删除对象 / unpublish
        }
        if *method == M::POST {
            let last = path.rsplit('/').next().unwrap_or("");
            // 只读安全动作显式放行；replace/create/activate/publish 与
            // 一切未知动作默认拦（fail-closed）。syntax/grep 不落库；
            // validate/delete-check 是 ADT 校验资源上的零写入查询——令牌
            // read 角色本就放行，守卫这层此前漏归类把只读部署也拦了
            return !matches!(last, "syntax" | "grep" | "validate" | "delete-check");
        }
        return false;
    }
    // ③ 包导入：整批写；dry_run 预检零写入放行（handler 内有二次校验兜底）
    if path.starts_with("/api/import/") {
        return !uri.query().map(is_dry_run_query).unwrap_or(false);
    }
    // ④ CTS 传输域写
    if path.contains("/cts/") {
        return true;
    }
    // ⑤ 临时 ABAP 执行（classrun 类的创建本身就是写）
    if path.ends_with("/abap/run") {
        return true;
    }
    // ⑥ 调试面分级：观察类放行，仅变量写拦
    if path.contains("/debug/") {
        return *method == M::PUT && path.contains("/variables/");
    }
    // ⑦ abapGit repos：桥通道（注册/pull/push/注销/装桥/切分支）都是 SAP 侧写
    //    （repo 持久表或反序列化开发对象）——非 GET 一律拦；GET（list/status/
    //    stage/adt-info）放行，桥未装时由 repos.rs 自身答 503（自装是写，不在
    //    只读系统补装）。免桥 ADT 面的两个读语义 POST 显式放行（见下）
    if path == "/api/repos" || path.starts_with("/api/repos/") {
        return !(*method == M::POST && is_read_only_safe_repo_post(path));
    }
    // ⑧ ATC 豁免提交（v1.0.0 P1.2）：POST 在 ATC 服务端创建豁免申请
    //    （状态变更）；提案表单 GET 放行
    if path.contains("/atc/findings/") && *method == M::POST {
        return true;
    }
    // ⑨ ATC quickfix 应用：本地 splice 后走写管线（锁→写→激活），是对象面写；
    //    路径不在 /api/objects/ 下，v1.0.0 漏在守卫之外（handler 内另有
    //    ensure_writable 兜底）
    if *method == M::POST && path == "/api/quickfixes/apply" {
        return true;
    }
    false // 对象面之外（配置面/执行面）不属本守卫
}

/// `/api/repos/**` 上的 POST 是否属只读安全——免桥 ADT 面（repos_adt.rs）的
/// 两个读语义端点：`external-info`（注册前预检：公开/私有 + 分支列表）与
/// `{package}/check`（pull 仿真，零写入）。包名可含 `/`（命名空间包），
/// 按最后一段判定动作；桥通道的 pull/push/branch/install-bridge 不在列。
fn is_read_only_safe_repo_post(path: &str) -> bool {
    let rest = path.strip_prefix("/api/repos").unwrap_or("");
    if rest == "/external-info" {
        return true;
    }
    matches!(rest.rsplit_once('/'), Some((pkg, "check")) if pkg.len() > 1)
}

/// query 串里是否带 `dry_run=true`（导入预检的唯一放行形态）。
fn is_dry_run_query(q: &str) -> bool {
    q.split('&').any(|kv| kv == "dry_run=true")
}

/// 只读守卫中间件：拦截写端点（403 READ_ONLY），其余照常放行。
/// 挂在鉴权层之内——未授权的写请求先拿到 401，语义正确。
/// 只读开关**按系统**解析：作用域请求（/api/s/{sys}）用该系统的配置，
/// 无前缀请求用默认系统（两者都在 build_registry 时融合了全局 SAP_READ_ONLY）。
async fn read_only_guard(
    axum::extract::State(state): axum::extract::State<SharedState>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Result<axum::response::Response, RfcError> {
    let read_only = (req
        .extensions()
        .get::<Scope>()
        .map(|s| s.0.read_only)
        // 未配置模式无默认系统：按非只读处理（写端点随后在 Sap 提取器处
        // 503 SYSTEM_NOT_CONFIGURED；setup 端点不属 SAP 写，不应被此守卫拦）
        .or_else(|| state.default().map(|d| d.read_only))
        .unwrap_or(false))
        // v0.20：全局只读热开关（PUT /api/settings）——与系统级取 OR，
        // 系统级 read_only 不能被全局放开
        || crate::settings::current().read_only;
    if read_only && is_read_only_blocked(req.method(), req.uri()) {
        return Err(RfcError {
            code: -1,
            status: 403,
            message: format!(
                "只读模式已启用（该系统 read_only），写端点被禁用: {} {}",
                req.method(),
                req.uri().path()
            ),
            key: "READ_ONLY".into(),
        });
    }
    Ok(next.run(req).await)
}

/// 仅静态路由（不依赖 SAP 连接池）：首页 / Agent 文档 / 健康检查。
/// 供集成测试用，无需构造 pool 即可验证这几个端点。
pub fn static_app<S: Clone + Send + Sync + 'static>() -> Router<S> {
    Router::new()
        .route("/", axum::routing::get(index_handler))
        .route("/agents.md", axum::routing::get(agents_handler))
        // OpenAPI 规范导出：机器可读接口契约（免鉴权公开页，规范内不含敏感信息）
        .route(
            "/openapi.json",
            axum::routing::get(crate::openapi::openapi_handler),
        )
        // /docs：Redoc 交互式文档（渲染 /openapi.json；离线时降级为提示页）
        .route("/docs", axum::routing::get(docs_handler))
        .route("/health", axum::routing::get(health_handler))
        // /setup：首次启动引导页（v0.17，公开）。未配置模式下双击运行的
        // 网关会自动在浏览器打开它；页面给用户一段可复制的「交接文字」，
        // 粘给 AI 助手即可接手 /api/setup 引导流程。状态由页面 JS 实时拉取。
        .route("/setup", axum::routing::get(setup_page_handler))
}

/// 构建带多系统状态的 Router：静态路由 + SAP 业务路由 + 作用域改写层。
///
/// 内层（`inner`）是 v0.15 的完整路由面（含鉴权/限流/只读/runtime 守卫），
/// 状态为 [`SharedState`]；外层是空 Router + [`ScopeService`] 兜底——
/// `/api/s/{system}/rest` 在此被改写为 `/api/{rest}`（`ready` 特判映射到
/// `/ready`）并塞入 [`Scope`]，随后由内层按无前缀路径正常匹配。
/// 这样守卫/鉴权/限流对两种形态零重复，新路由也自动获得作用域形态。
pub fn app(state: SharedState) -> Router {
    // 受认证保护的 /api 业务路由：设置 SAP_API_KEY 后要求 Bearer token
    let api = Router::new()
        .route("/api/rfc", post(invoke_handler))
        .route("/api/functions/search", post(search_functions_handler))
        // 动态 OpenAPI 规范：?functions=A,B 按接口元数据生成类型化 operation
        .route("/api/openapi", axum::routing::get(openapi_dynamic_handler))
        // MCP 服务器（JSON-RPC over Streamable HTTP，无状态模式）：
        // 与 /api/* 同一套鉴权/限流；工具面含写编排（见 mcp.rs 模块注释）
        .route("/mcp", axum::routing::post(crate::mcp::mcp_handler))
        // 函数名可能带 /NS/ 命名空间前缀（如 /SDF/X），路径参数无法匹配多段路径，
        // 统一用通配路由捕获后按尾部 /doc、/source 分发（见 function_route_dispatcher）。
        // axum 0.8 语法：{*name}（0.7 的 *name 已废弃，旧语法启动即 panic）
        .route(
            "/api/functions/{*name}",
            axum::routing::get(function_route_dispatcher).post(function_invoke_handler),
        )
        .route(
            "/api/programs/{name}/source",
            axum::routing::get(program_source_handler),
        )
        .route("/api/table/read", post(table_read_handler))
        .route(
            "/api/ddic/type/{name}",
            axum::routing::get(ddic_type_handler),
        )
        .route(
            "/api/ddic/field/{table}/{field}",
            axum::routing::get(ddic_field_handler),
        )
        // ABAP 短转储结构化读取（解析自 ADT，免拉 45KB–1MB 原始文本）
        .route("/api/dumps", axum::routing::get(dumps_list_handler))
        .route(
            "/api/dumps/grouped",
            axum::routing::get(dumps_grouped_handler),
        )
        .route("/api/dumps/{*key}", axum::routing::get(dump_detail_handler))
        // API 注册表（v0.12：Agent 跨会话记忆；本地 JSON 存储，不依赖 SAP，
        // 子路由自带 handler——挂这里只为共享鉴权/限流层）
        .merge(crate::registry::router())
        // 交付端口（v0.13：注册表条目的平坦化调用，消费方免学 SAP 方言）
        .merge(crate::invoke::router())
        // 包级导出（abapGit 风格文件树 zip）：GET /api/export/package/{devclass}
        .merge(crate::export::router())
        .merge(crate::export_object::router())
        // 包级导入（abapGit 反序列化模型移植）：POST /api/import/package/{devclass}
        .merge(crate::import::router())
        .merge(crate::import_object::router())
        // 插件架构地基（v0.27）：内置 abapgit 桥插件的清单/安装/卸载
        .merge(crate::plugins::router())
        // abapGit repos 插件面（M3）：注册/列表/状态/pull/push/注销六端点
        .merge(crate::repos::router())
        // abapGit ADT 面（v1.0.0 P5/P10）：免桥通道——external-info/check/
        // stage/branch + adt-info（核心六端点仍走桥，双引擎统一后续批次）
        .merge(crate::repos_adt::router())
        // 瘦插件生态层（M6）：分发器 / zip·URL 安装 / doc / 桥兜底
        .merge(crate::thin_plugins::router())
        // sapcli 借鉴批次（v0.21）：agent 运行面
        .merge(crate::explore::router())
        .merge(crate::cts::router())
        .merge(crate::run::router())
        .merge(crate::checks::router())
        // adt-cli 借鉴批次 Phase 1：代码导航/版本历史/Pretty-Printer（POST /api/abap/format）
        .merge(crate::navigate::router())
        // 远程 ABAP 调试面（v0.22）：断点/listen/栈/变量读写/步进。
        // read_only 分级：观察类放行，仅变量写被只读守卫拦（见 is_read_only_blocked）
        .merge(crate::debug::router())
        // ADT 能力探测（v1.0.0 P0）：discovery 集合清单 → 命名能力表 + 能力门
        .merge(crate::adt_caps::router())
        // ATC quickfix（v1.0.0 P1.1）：提案评估 + 本地 splice 应用
        .merge(crate::quickfix::router())
        // 传输统一 diff（v1.0.0 P1.3）：GET /api/cts/requests/{n}/diff
        .merge(crate::transport_diff::router())
        // 方法级源码（v1.0.0 P2.6）：METHOD…ENDMETHOD 切片读写
        // （参数形态路径与 {*path} 通配冲突——折叠进 server_objects dispatcher）
        // 重构（v1.0.0 P2.7）：rename/extract_method/change_package
        .merge(crate::refactor::router())
        // 代码补全（v1.0.0 P2.8）：proposal/insertion/elementinfo
        .merge(crate::complete::router())
        // 动态日志点（v1.0.0 P3.10）：dlp 面（watchpoints 在 debug::router）
        .merge(crate::logpoints::router())
        // Clean Core 检查（v1.0.0 P4.11）：云化清单双源合并
        .merge(crate::cloud_readiness::router())
        // RAP 生成器 + 服务发布（v1.0.0 P9）：generators→…→generate + V2 发布
        .merge(crate::rapgen::router())
        // SAT 运行时追踪（v1.0.0 P6）：parameters→requests→hitlist/statements
        .merge(crate::traces::router())
        // 命名令牌管理（v1.0.0 P7a）：GET/POST/DELETE /api/users
        .merge(crate::users::router())
        // UI 外壳 + 日志查看页 + 审计查询（v1.0.0 P7b）：GET /logs、GET /api/audit
        .merge(crate::ui::router())
        // 小端点补齐包（v1.0.0 P8）：validate/inactive/main-programs/
        // test-include/textelements/CTS 对象增删/跨系统 diff
        .merge(crate::compact_endpoints::router())
        // 删除前检查（v1.0.0 P1.5）：POST /api/objects/delete-check（静态路由
        // 优先于下方的 /api/objects/{*path} 通配——matchit 语义）
        // ABAP 对象写入编排（锁→写→解锁→激活一体；replace/syntax 见 dispatcher）
        .route(
            "/api/objects/delete-check",
            axum::routing::post(crate::delete_check::delete_check_handler),
        )
        .route(
            "/api/objects/{*path}",
            axum::routing::put(object_write_handler)
                .post(object_post_handler)
                .get(object_get_handler)
                .delete(object_delete_handler),
        )
        // ADT REST 通用代理（dump 正文、类/程序源码等，任何方法透传）
        .route("/api/adt/{*path}", axum::routing::any(adt_proxy_handler))
        // 引导式配置写入（v0.17：Agent 引导用户采集连接信息，试连通过即
        // 落盘 sap_systems.toml 并热加载；与业务面同守卫栈——鉴权/限流/
        // runtime/只读。GET /api/setup 挂公开侧）
        .route("/api/setup/system", post(crate::setup::add_handler))
        // 运行期配置管理（v0.20 方案 A）：读单系统（编辑预填，密码不回显）、
        // 编辑（半更新 + 热替换句柄）、删除（热卸载 + toml 同步）。
        // 同一道安全门（未鉴权时仅回环可写，见 setup.rs admin_write_gate）。
        .route(
            "/api/setup/system/{name}",
            axum::routing::get(crate::setup::get_system_handler)
                .put(crate::setup::update_handler)
                .delete(crate::setup::delete_handler),
        )
        // OAuth 浏览器授权（v0.23）：authorization_code 流的起流/手工补完。
        // 配置写语义——与 setup 写同一道门（admin_write_gate）。
        .route(
            "/api/setup/system/{name}/authorize",
            post(crate::setup::authorize_handler),
        )
        // 切默认系统（热切换：无前缀路径的新目标）
        .route(
            "/api/setup/default",
            axum::routing::put(crate::setup::set_default_handler),
        )
        // 网关设置（v0.20 第二期）：热设置读改——GET 带来源标注；PUT 逐项校验
        // 即改即生效并落盘 sap_gateway.toml（写路径与系统配置同一道安全门）
        .route(
            "/api/settings",
            axum::routing::get(crate::settings::get_handler).put(crate::settings::update_handler),
        )
        // 运行时重载（v0.18）：让目标系统"像刚重启过"——连接池换代 + 清元数据。
        // 前端在 SAP 端改完 RFC 参数后调一次即可让新签名生效，无需重启进程。
        // 作用域形态 /api/s/{system}/admin/reload 由 ScopeService 自动映射。
        .route("/api/admin/reload", post(admin_reload_handler))
        // 进程级重启（与系统无关，但同样映射作用域形态，方便调用方统一前缀）。
        .route("/api/admin/restart", post(admin_restart_handler))
        .layer(axum::middleware::from_fn(runtime_mode_guard))
        // 审计日志文件（v1.0.0 P4.13）：最内层（包住路由执行——拿得到状态码
        // 与耗时；SAP_AUDIT_FILE 未设时零开销直通）
        .layer(axum::middleware::from_fn(audit_middleware))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            read_only_guard,
        ))
        .layer(axum::middleware::from_fn(crate::auth::require_api_key))
        .layer(axum::middleware::from_fn(rate_limit_middleware));

    // 探针、公开页、系统清单与版本自描述免鉴权
    let inner: Router = static_app()
        .route("/ready", axum::routing::get(ready_handler))
        // /api/version 同样公开：Agent 拿不到 token 前也需要知道"要不要 token"
        // （capabilities.auth）。挂在公开侧使其不受 require_api_key 拦截。
        .route("/api/version", axum::routing::get(version_handler))
        // 多系统清单（v0.16）：Agent 会话第一步——有哪些系统、谁是默认、健康度
        .route("/api/systems", axum::routing::get(systems_handler))
        // 引导式配置状态（v0.17）：公开免鉴权——未配置模式下 Agent 还没有
        // token/上下文，第一步就得能发现"需要引导配置"与字段清单
        .route(
            "/api/setup",
            axum::routing::get(crate::setup::status_handler),
        )
        // OAuth 浏览器授权回调（v0.23）：公开免鉴权——浏览器重定向带不了
        // Bearer；安全靠单次 state（10min TTL 用后即焚）+ 未鉴权部署的
        // Host 回环检查（handler 内实现，同 admin 门防线）。
        .route(
            "/oauth/callback",
            axum::routing::get(crate::setup::oauth_callback_handler),
        )
        .route("/metrics", axum::routing::get(metrics_handler))
        .merge(api)
        .fallback(fallback_handler)
        .layer(axum::middleware::from_fn(unify_method_not_allowed))
        .with_state(state.clone());

    // 外层空 Router：所有请求进 ScopeService（作用域前缀改写/未知系统 404）
    Router::new().fallback_service(ScopeService {
        inner,
        registry: state,
    })
}

/// `/api/s/{system}/**` 作用域改写服务（外层兜底，pre-routing）。
///
/// - `/api/s/{sys}/ready` → `/ready`（每系统 readiness）；
/// - `/api/s/{sys}/{rest}` → `/api/{rest}`（业务面作用域形态）；
/// - 未知系统名 → 404 `SYSTEM_UNKNOWN`（附可用清单）短路返回；
/// - 其余路径原样放行（存量无前缀形态）。
///
/// 手写 tower Service 而非 `MapRequestLayer`：未知系统需要**短路响应**，
/// MapRequest 只能变换请求。克隆 Router 进闭包是 axum 官方推荐的包装模式
/// （路由表内部全是 Arc，克隆廉价）。
#[derive(Clone)]
pub struct ScopeService {
    inner: Router,
    registry: SharedState,
}

/// 解析作用域前缀：返回 (系统名, 重写后的目标路径)。
/// `/api/s/` 后必须有 `系统名/目标` 两段；单独 `/api/s/{sys}` 不视为作用域。
fn scoped_target(path: &str) -> Option<(String, String)> {
    let rest = path.strip_prefix("/api/s/")?;
    let (sys, tail) = rest.split_once('/')?;
    if sys.is_empty() || tail.is_empty() {
        return None;
    }
    // ready 是唯一挂在公开侧的作用域目标（探针免鉴权）
    let target = if tail == "ready" {
        "/ready".to_string()
    } else {
        format!("/api/{tail}")
    };
    Some((sys.to_string(), target))
}

impl tower::Service<axum::extract::Request> for ScopeService {
    type Response = axum::response::Response;
    type Error = std::convert::Infallible;
    type Future = std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Self::Response, Self::Error>> + Send>,
    >;

    fn poll_ready(
        &mut self,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        // Router 内部无背压力语义（clone 进闭包后自行消费）
        std::task::Poll::Ready(Ok(()))
    }

    fn call(&mut self, mut req: axum::extract::Request) -> Self::Future {
        if let Some((sys_name, target)) = scoped_target(req.uri().path()) {
            match self.registry.resolve(&sys_name) {
                None => {
                    let names = self.registry.names().join(", ");
                    let err = RfcError {
                        code: -1,
                        status: 404,
                        message: format!(
                            "未知系统 '{}'（可用系统: {}）。作用域前缀形态: /api/s/{{系统名}}/...",
                            sys_name, names
                        ),
                        key: "SYSTEM_UNKNOWN".into(),
                    };
                    return Box::pin(std::future::ready(Ok(err.into_response())));
                }
                Some(sys) => {
                    req.extensions_mut().insert(Scope(sys));
                    // 重写 URI（保留 query）
                    let mut parts = req.uri().clone().into_parts();
                    let pq = parts.path_and_query.take();
                    let new_pq = match pq.as_ref().and_then(|p| p.query()) {
                        Some(q) => format!("{target}?{q}"),
                        None => target,
                    };
                    match new_pq.parse::<axum::http::uri::PathAndQuery>() {
                        Ok(pq) => {
                            parts.path_and_query = Some(pq);
                            if let Ok(uri) = axum::http::Uri::from_parts(parts) {
                                *req.uri_mut() = uri;
                            }
                        }
                        Err(e) => {
                            let err = RfcError {
                                code: -1,
                                status: 400,
                                message: format!("作用域路径非法: {}", e),
                                key: "SCOPE_PATH_INVALID".into(),
                            };
                            return Box::pin(std::future::ready(Ok(err.into_response())));
                        }
                    }
                }
            }
        }
        let mut inner = self.inner.clone();
        Box::pin(async move { inner.call(req).await })
    }
}

/// `GET /api/systems` —— 多系统清单（公开免鉴权）：Agent 会话第一步。
/// name / 是否默认 / read_only / ADT 启用 / 已登记的 SYSID / 隔离状态。
/// 未配置模式：count=0、default=null，指向 setup 引导。
/// `POST /api/admin/reload`（作用域形态 `/api/s/{system}/admin/reload`）。
///
/// 让目标系统"像刚重启过"：**连接池换代**（空闲连接立刻关闭，借出中的归还
/// 即弃）+ **清空函数/DDIC 元数据缓存** + **点名移除 SDK 描述符缓存条目**
/// （`RfcRemoveFunctionDesc`，按 SYSID 进程级缓存——换连接刷不掉的那层）。
/// 用于 SAP 端改了 RFC 参数后让新签名生效，而不必重启网关进程——监听不断、
/// 在途请求不受影响。
///
/// 请求体可选：`{"func_names": ["Z_FOO", ...]}`——显式点名要从 SDK 缓存移除的
/// 函数（覆盖"调用过但从未自省过、不在元数据缓存里"的长尾；SE37 直改签名后
/// 推荐带上）。缺省时移除元数据缓存清出的全部名字。
///
/// 语义边界（写清楚免得误用）：
/// - ✅ 改 RFC 参数/表结构 → 调本端点即可
/// - ❌ 改 `.env`（监听地址、API key、池大小）或 `sap_systems.toml`（连接参数、
///   新系统）→ 仍须重启进程；多系统新增可用 `POST /api/setup/system` 热加载
/// - 与 `read_only` 无关：不改 SAP 数据，只重置本端缓存（只读系统同样可用）
#[derive(serde::Deserialize, Default)]
struct AdminReloadBody {
    #[serde(default)]
    func_names: Vec<String>,
}

async fn admin_reload_handler(
    axum::extract::State(state): axum::extract::State<SharedState>,
    headers: axum::http::HeaderMap,
    sap: Sap,
    body: Option<Json<AdminReloadBody>>,
) -> Result<Json<serde_json::Value>, RfcError> {
    // v0.20：与配置写同一道安全门——reload 会清连接池/缓存，无鉴权部署上
    // 不该让任意来源触发（未鉴权 → 仅本机回环可调）
    crate::setup::admin_write_gate(&state, &headers)?;
    // 被隔离（SYSID 冲突）的系统不提供服务，也不允许借 reload 绕过检查
    sap.check_available()?;
    let extra = body.map(|Json(b)| b.func_names).unwrap_or_default();
    let report = sap.reload(&extra);
    // reload 后立刻做一次全量探测：调用方语义就是"我刚修好了，马上见分晓"，
    // 同时顺带复位探测退避（周期探测的退避期内页面要等最长 10 分钟才翻绿，
    // 手动 reload 是当时就确认的通道）。
    crate::systems::probe_system(sap.0.clone()).await;
    // 瘦插件热重扫（免编译目录发现——reload 的调用方语义就是"重新见分晓"）
    let plugins_rescanned = crate::thin_plugins::rescan();
    Ok(Json(serde_json::json!({
        "status": "reloaded",
        "system": report.system,
        "connections_closed": report.connections_closed,
        "func_metadata_cleared": report.func_metadata_cleared,
        "type_metadata_cleared": report.type_metadata_cleared,
        "sdk_desc_removed": report.sdk_desc_removed,
        "sdk_type_removed": report.sdk_type_removed,
        "plugins_rescanned": plugins_rescanned,
        "note": "连接池已换代 + SDK 描述符缓存已按名移除：新请求会重新拉取 RFC 签名；在途请求用旧连接跑完后丢弃。配置文件未重读；plugins/ 目录已重扫。",
    })))
}

/// `POST /api/admin/restart`（作用域形态 `/api/s/{system}/admin/restart`）。
///
/// 真·进程重启：先置排空态（`/ready` 立刻 503 + `Retry-After`），等
/// `SAP_DRAIN_SECS` 窗口让上游摘流量、在途请求跑完，然后 `exit(0)`。
///
/// 与 `/api/admin/reload` 的分工：
/// - reload：只换连接池 + 清元数据缓存，**监听不断**，够用于「SAP 端改 RFC 参数」
/// - restart：连进程一起换，用于「改 `.env` / 换二进制」。代价是必须有 supervisor
///   兜底拉起，否则进程退出后不再回来
///
/// 返回 202 是刻意的：重启是异步发生的，调用方不该等——拿到 202 就该转去轮询
/// `/ready`，等它先 503 再 200。
async fn admin_restart_handler(
    axum::extract::State(state): axum::extract::State<SharedState>,
    headers: axum::http::HeaderMap,
) -> Result<(axum::http::StatusCode, Json<serde_json::Value>), RfcError> {
    // v0.20：重启是配置面最重的动作，同门把守（未鉴权 → 仅本机回环）
    crate::setup::admin_write_gate(&state, &headers)?;
    let secs = drain_secs();
    tokio::spawn(async move {
        // 先让 202 回到调用方，再置位——否则调用方可能拿到连接中断而非正常响应
        tokio::time::sleep(Duration::from_millis(200)).await;
        begin_drain();
        tracing::info!(
            drain_secs = secs,
            "restart 请求：进入排空态，/ready 已转 503（在途请求继续完成）"
        );
        if secs > 0 {
            tokio::time::sleep(Duration::from_secs(secs)).await;
        }
        tracing::info!("restart 请求：排空结束，进程退出（等待 supervisor 拉起）");
        std::process::exit(0);
    });

    Ok((
        axum::http::StatusCode::ACCEPTED,
        Json(serde_json::json!({
            "status": "restarting",
            "drain_secs": secs,
            "note": "已进入排空态：/ready 立刻返回 503 + Retry-After，在途请求继续完成；窗口结束后进程退出。",
            "warning": "进程须由 supervisor 拉起才会自动恢复（start.sh 守护循环 / launchd KeepAlive / systemd Restart=always）。",
        })),
    ))
}

async fn systems_handler(
    axum::extract::State(state): axum::extract::State<SharedState>,
) -> Json<serde_json::Value> {
    let default = state.default();
    let systems: Vec<serde_json::Value> = state
        .list()
        .iter()
        .map(|s| {
            // ADT 能力探测（v1.0.0 P0）：只读缓存快照；缺失/过期则顺手
            // spawn 后台补探（不阻塞本响应——卡片先出 null，下轮刷新即绿）
            let caps = crate::adt_caps::probe_cached(&s.name);
            crate::adt_caps::spawn_refresh(s);
            let caps = &caps;
            serde_json::json!({
                "name": s.name,
                "default": default.as_ref().is_some_and(|d| Arc::ptr_eq(s, d)),
                "read_only": s.read_only,
                // 连接鉴权形态（basic | sso2 | snc | sso2+snc）——agent 据此
                // 判断该系统是密码/票据/SNC 登录（sapcli 借鉴 B1）
                "auth": s.auth,
                "adt": s.adt.is_some(),
                "sysid": s.sysid(),
                "quarantined": s.is_quarantined(),
                // OAuth refresh token 已失效（ADT-only 系统，v0.25 优化）：
                // true = 探测已静默，走 authorize 流程恢复
                "needs_reauth": s.needs_reauth(),
                // RFC 认证熔断（v0.28）：连续建连被拒（RFC_LOGON_FAILURE）后
                // 探测转金丝雀（每 10 个周期复测，成功自动解除）——防反复失败
                // 登录触发 SAP 端锁号；业务调用不受影响
                "auth_failed": s.auth_failed(),
                // 连接状态（探测任务维护，60s 刷新）：connected=false 时看
                // connect_error——所有系统惰性连接，这里就是「异常说明」的出处
                "connected": s.connected(),
                "connect_error": s.connect_error(),
                // abapGit 在装与否（单对象导出 abapgit 引擎的可用性，v0.26）：
                // true/false = 探测缓存命中；null = 尚未探测（首次导出时探）。
                // v0.26 升级为三字段一次探测缓存：版本用于 BRIDGE_VERSION_STALE
                // 判断与 install 升级提示（abapgit=仓库版本，bridge=桥版本）
                "abapgit": crate::export_object::probe_cached(&s.name),
                "abapgit_version": crate::bridge::probe_cached(&s.name)
                    .flatten()
                    .map(|b| b.abapgit_version),
                "bridge": crate::bridge::probe_cached(&s.name)
                    .flatten()
                    .map(|b| b.bridge_version),
                // ADT 能力自述（v1.0.0 P0）：discovery 集合清单 → 命名能力表。
                // null = 尚未探测（后台补探已触发，下轮刷新即有）；false 的
                // 项 = 该系统 ADT 版本没有对应集合，相关端点会干净拒绝
                "adt_capabilities": caps.as_ref().map(|c| &c.caps),
                "platform": caps.as_ref().map(|c| c.platform),
            })
        })
        .collect();
    Json(serde_json::json!({
        "count": systems.len(),
        "default": default.as_ref().map(|d| d.name.clone()),
        "systems": systems,
        "note": if systems.is_empty() {
            "网关未配置任何 SAP 系统（未配置模式）。引导式配置：GET /api/setup"
        } else {
            "作用域前缀形态：/api/s/{系统名}/...（如 /api/s/prd/rfc）；无前缀 = 默认系统；connected/connect_error 为最近一轮探测（60s 周期）的连接状态"
        },
    }))
}

/// `ANY /api/adt/{*path}` 的 handler 包装：解析系统 → 委托该系统 ADT 端点透传。
async fn adt_proxy_handler(
    sap: Sap,
    method: axum::http::Method,
    uri: axum::http::Uri,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> Result<axum::response::Response, RfcError> {
    let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
    adt.proxy(method, uri, headers, body).await
}

/// GET /docs —— Redoc 交互式文档（公开页，渲染 /openapi.json）。
async fn docs_handler(
    req: axum::http::Request<axum::body::Body>,
) -> impl axum::response::IntoResponse {
    // 五页同壳（v1.0 UI 归一）：docs 页走共享 Material 外壳（同款导航/页脚 +
    // 设计系统），占位符由 render_page 统一填充
    let lang = if lang_prefers_zh(&req) { "zh" } else { "en" };
    let title = if lang == "zh" {
        "API 参考"
    } else {
        "API Reference"
    };
    let html =
        crate::ui::render_page(lang, "docs", title, true, include_str!("ui/docs.html")).await;
    (
        [(axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8")],
        html,
    )
}

/// 兜底 404：路由不存在时统一返回 JSON 错误体（而非 axum 默认的空 body）。
async fn fallback_handler() -> (axum::http::StatusCode, Json<serde_json::Value>) {
    (
        axum::http::StatusCode::NOT_FOUND,
        Json(
            serde_json::json!({"error":{"code":404,"message":"Not found","key":"ROUTE_NOT_FOUND"}}),
        ),
    )
}

/// `GET /metrics` —— Prometheus 指标（连接池 + RFC 调用计数/耗时）。免鉴权（运维探针）。
async fn metrics_handler() -> impl axum::response::IntoResponse {
    let body = metrics_render();
    (
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        body,
    )
}

/// 限流中间件：按 IP 限制每秒请求数；超限返回 429（统一 JSON）。未配置则放行。
/// 审计中间件（v1.0.0 P4.13）：SAP_AUDIT_FILE 开启时每 /api 调用一行 JSON。
async fn audit_middleware(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    if !crate::audit::enabled() {
        return next.run(req).await;
    }
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    // 部署者显式排除的路径（SAP_AUDIT_EXCLUDE，前缀段匹配）——观察者轮询
    // （配置台 /api/settings、/logs 自身的 /api/audit 等）不产生审计噪音
    if crate::audit::is_excluded(&path) {
        return next.run(req).await;
    }
    let query = req.uri().query().unwrap_or("").to_string();
    let system = req
        .extensions()
        .get::<crate::systems::Scope>()
        .map(|s| s.0.name.clone());
    // 调用者身份（P7 令牌模型：auth 中间件塞入的 Caller）与直连地址
    // （ConnectInfo——不读 X-Forwarded-For：可伪造，审计以 TCP 对端为准；
    // 反代场景如实记录代理地址，来源真实性交给反代自身的访问日志）
    let caller = req.extensions().get::<crate::users::Caller>();
    let (caller_name, caller_role) = caller
        .map(|c| (Some(c.name.clone()), Some(c.role.as_str())))
        .unwrap_or((None, None));
    let ip = req
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|c| c.0.ip().to_string());
    let started = std::time::Instant::now();
    let resp = next.run(req).await;
    let duration_ms = started.elapsed().as_millis() as u64;
    crate::audit::append(serde_json::json!({
        "ts": std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0),
        "method": method.as_str(),
        "path": path,
        "query": query,
        "system": system,
        "status": resp.status().as_u16(),
        "duration_ms": duration_ms,
        "caller": caller_name,
        "role": caller_role,
        "ip": ip,
    }));
    resp
}

async fn rate_limit_middleware(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let ip = req
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|ci| ci.0.ip());
    let Some(ip) = ip else {
        // 拿不到 ConnectInfo 不该发生（server 经 into_make_service_with_connect_info 启动）。
        // 容错过放行而非误伤全部请求，但记告警以便发现中间件剥离 ConnectInfo 的情况。
        tracing::warn!("限流中间件取不到客户端 IP（ConnectInfo 缺失），本次放行");
        return next.run(req).await;
    };
    // 读锁内完成 check 后立刻释放（RwLockReadGuard 非 Send，不能跨 await）
    let allowed = rate_limit_check(ip);
    match allowed {
        None => next.run(req).await, // 未启用限流
        Some(true) => next.run(req).await,
        Some(false) => (
            axum::http::StatusCode::TOO_MANY_REQUESTS,
            Json(serde_json::json!({"error":{"code":429,"message":"Rate limit exceeded (too many requests from this IP)","key":"RATE_LIMITED"}})),
        )
            .into_response(),
    }
}

/// 统一框架级错误：axum 对"方法不匹配"默认返回空 body 的 405，这里改写成统一 JSON 契约。
async fn unify_method_not_allowed(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let resp = next.run(req).await;
    if resp.status() == axum::http::StatusCode::METHOD_NOT_ALLOWED {
        return (
            axum::http::StatusCode::METHOD_NOT_ALLOWED,
            Json(serde_json::json!({"error":{"code":405,"message":"Method not allowed","key":"METHOD_NOT_ALLOWED"}})),
        )
            .into_response();
    }
    resp
}

/// 启动 HTTP 服务（阻塞当前异步任务直到服务器结束）。
/// `shutdown` 是一个 future，完成时触发优雅停机。
pub async fn run(
    state: SharedState,
    listen_addr: &str,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> Result<(), std::io::Error> {
    let listener = tokio::net::TcpListener::bind(listen_addr).await?;
    tracing::info!(addr = listen_addr, "HTTP 服务监听");
    // listen_addr 可能是 0.0.0.0:3000，给用户提示时用 127.0.0.1 更友好（本机访问）
    let display_host = if listen_addr.starts_with("0.0.0.0") {
        listen_addr.replacen("0.0.0.0", "127.0.0.1", 1)
    } else if listen_addr.starts_with("::") {
        listen_addr.replacen("::", "[::1]", 1)
    } else {
        listen_addr.to_string()
    };
    tracing::info!("✅ 服务就绪！");
    // 未配置模式（双击运行/全新部署）：自动在默认浏览器打开引导页——
    // 页面给用户一段「复制给 AI 助手」的交接文字，agent 接手 /api/setup 流程。
    // 已配置部署不打扰（与既有行为一致）；SAP_OPEN_BROWSER=off 可关。
    if crate::setup::should_auto_open() {
        let url = format!("http://{}/setup", display_host);
        tracing::info!("   👉 首次配置引导页（正在尝试打开浏览器）: {}", url);
        std::thread::spawn(move || {
            if let Err(e) = open_in_browser(&url) {
                // 无头/容器环境常态（docker 里没有浏览器）——debug 级即可，
                // 引导页 URL 已在上方日志里，用户手动打开同样有效
                tracing::debug!("自动打开浏览器失败（可手动访问上方 URL）: {}", e);
            }
        });
    }
    tracing::info!("   👉 浏览器打开:         http://{}", display_host);
    tracing::info!(
        "   👉 给 AI/Agent 的文档: http://{}/agents.md",
        display_host
    );
    tracing::info!(
        "   👉 OpenAPI 规范:       http://{}/openapi.json",
        display_host
    );
    tracing::info!("   👉 交互式文档:         http://{}/docs", display_host);
    tracing::info!(
        "   端点速览: POST /api/rfc | GET /api/functions/:name | POST /api/functions/search"
    );
    tracing::info!("           GET /api/functions/:name/doc | GET /api/ddic/type/:name | GET /api/ddic/field/:t/:f");
    // 限流键空间 GC（governor keyed store 无自动淘汰——见 runtime 注释）
    crate::runtime::spawn_rate_limiter_gc();
    axum::serve(
        listener,
        app(state).into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown)
    .await
}

/// 用系统默认浏览器打开 URL（零依赖：按平台调系统命令）。
/// 独立线程调用（命令可能阻塞几百毫秒）；失败由调用方降级处理。
fn open_in_browser(url: &str) -> Result<(), String> {
    #[cfg(windows)]
    {
        // `cmd /c start "" <url>`：空串是 start 的窗口标题占位。
        // CREATE_NO_WINDOW (0x0800_0000) 防止闪一个黑色 cmd 窗。
        use std::os::windows::process::CommandExt;
        std::process::Command::new("cmd")
            .args(["/c", "start", "", url])
            .creation_flags(0x0800_0000)
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("cmd start 失败: {}", e))
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(url)
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("open 失败: {}", e))
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        std::process::Command::new("xdg-open")
            .arg(url)
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("xdg-open 失败: {}", e))
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = url;
        Err("该平台不支持自动打开浏览器，请手动访问日志中的 URL".into())
    }
}

/// GET /health —— 不触碰 SAP，便于外部探活（liveness）
async fn health_handler() -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "status": "ok",
        // 附带网关版本（additive）：轮询探活的系统免费拿到版本，
        // 无需再打一次 /api/version
        "version": env!("CARGO_PKG_VERSION"),
    }))
}

/// `GET /api/version` —— 版本与能力自描述（公开、免鉴权）。
///
/// 网关自身信息（版本/commit/能力开关）全部本地读取、秒回；SAP 系统信息
/// 首次请求懒加载一次并永久缓存（生命周期内不变），取不到时 `sap` 为
/// `null` + `sap_error` 带原因，端点仍 200——SAP 宕机时恰恰最需要这份自描述。
/// 详见 `version` 模块。
async fn version_handler(
    axum::extract::State(state): axum::extract::State<SharedState>,
) -> Json<serde_json::Value> {
    Json(crate::version::gateway_info(&state).await)
}

/// `GET /ready` —— readiness 探针：借连接池调 `RFC_PING` 验证 SAP 可达（带 5s 超时）。
///
/// 与 `/health`（liveness）分离：进程活着但连不上 SAP 时返回 503，编排系统
/// 据此摘流而非重启。失败统一用 503——语义最贴合 readiness（"暂时不可用，
/// 别给我流量"），故不走 `RfcError::IntoResponse` 的 502/504 映射。
///
/// 超时后 `spawn_blocking` 内的 ping 仍会跑完（无法取消），但 ping 本身很快；
/// 最坏占用一个连接几秒，探针频率（默认 10s）下可接受。
async fn ready_handler(sap: Sap) -> axum::response::Response {
    // 排空态优先于 SAP 探测：此刻进程还没退，但马上要退——直接给可重试信号。
    // 不探 SAP 是有意的：这一秒内的探测结果对调用方没有决策价值，只会拖慢响应。
    if is_draining() {
        let retry_after = drain_secs().max(1);
        return (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            [(axum::http::header::RETRY_AFTER, retry_after.to_string())],
            Json(serde_json::json!({
                "status": "draining",
                "retry_after_secs": retry_after,
                "message": "网关正在重启（排空窗口），请退避后重试；在途请求不受影响",
            })),
        )
            .into_response();
    }

    const READY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

    // ADT-only 系统（BTP/ABAP Cloud，无 RFC）：探针改打轻量 ADT 请求——
    // RFC_PING 对它永远失败，readiness 只能反映"没有 RFC"这个恒真事实。
    if sap.arc().adt_only {
        // 失败响应同样带 sap:"adt"——调用方（配置台「测试」按钮）能从响应
        // 本身分辨通道，不会把 ADT-only 系统误标成"RFC 不可达"
        return match sap.arc().adt.as_ref() {
            None => (
                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({
                    "status": "unavailable",
                    "sap": "adt",
                    "message": "ADT-only 系统缺少 ADT 端点（配置异常）",
                })),
            )
                .into_response(),
            Some(adt) => match tokio::time::timeout(READY_TIMEOUT, adt.ping()).await {
                Ok(Ok(())) => (
                    axum::http::StatusCode::OK,
                    Json(serde_json::json!({ "status": "ready", "sap": "adt" })),
                )
                    .into_response(),
                Ok(Err(e)) => (
                    axum::http::StatusCode::SERVICE_UNAVAILABLE,
                    Json(serde_json::json!({
                        "status": "unavailable",
                        "sap": "adt",
                        "code": e.code,
                        "message": e.message,
                    })),
                )
                    .into_response(),
                Err(_elapsed) => (
                    axum::http::StatusCode::SERVICE_UNAVAILABLE,
                    Json(serde_json::json!({
                        "status": "timeout",
                        "sap": "adt",
                        "timeout_ms": READY_TIMEOUT.as_millis() as u64,
                    })),
                )
                    .into_response(),
            },
        };
    }

    // RFC + ADT 双通道并发探测（v0.28）：「测试」按钮一次回答两条通道——
    // RFC 通而 ADT 断是常见组合态（ICF 服务未激活 / base_url 配错 / OAuth
    // 失效）。ADT 结果只附在 JSON 的 adt 字段里，不影响状态码——/ready 的
    // 负载均衡语义仍以 RFC 主通道为准。
    let adt_ep = sap.arc().adt.clone();
    let adt_ping = async move {
        match adt_ep.as_ref() {
            None => None,
            Some(adt) => Some(tokio::time::timeout(READY_TIMEOUT, adt.ping()).await),
        }
    };
    let (ping, adt_res) = tokio::join!(
        tokio::time::timeout(READY_TIMEOUT, run_blocking(sap.arc(), |conn| conn.ping())),
        adt_ping,
    );
    let adt_json = match adt_res {
        None => serde_json::Value::Null,
        Some(Ok(Ok(()))) => serde_json::json!({ "status": "ok" }),
        Some(Ok(Err(e))) => serde_json::json!({ "status": "unavailable", "message": e.message }),
        Some(Err(_)) => serde_json::json!({
            "status": "timeout",
            "timeout_ms": READY_TIMEOUT.as_millis() as u64,
        }),
    };

    match ping {
        Ok(Ok(())) => (
            axum::http::StatusCode::OK,
            Json(serde_json::json!({ "status": "ready", "sap": "ok", "adt": adt_json })),
        ),
        Ok(Err(e)) => (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({
                "status": "unavailable",
                "code": e.code,
                "message": e.message,
                "adt": adt_json,
            })),
        ),
        Err(_elapsed) => (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({
                "status": "timeout",
                "timeout_ms": READY_TIMEOUT.as_millis() as u64,
                "adt": adt_json,
            })),
        ),
    }
    .into_response()
}

/// GET /agents.md —— 返回嵌入的 AGENTS.md（供 AI/Agent 读取）
/// 编译期 include_str! 嵌入，预编译包也自带，不依赖磁盘文件。
async fn agents_handler() -> axum::response::Response {
    (
        [(
            axum::http::header::CONTENT_TYPE,
            "text/markdown; charset=utf-8",
        )],
        include_str!("../../AGENTS.md"),
    )
        .into_response()
}

/// GET / —— 浏览器欢迎页（含 Agent 文档入口 + 接口速览）
/// HTML 模板见 src/ui/home.en.html（编译期 include_str! 嵌入，不依赖磁盘文件）。
/// 从请求 Host 头动态推导访问地址，链接自动匹配用户实际访问的 host:port。
async fn index_handler(req: axum::http::Request<axum::body::Body>) -> axum::response::Html<String> {
    // 从 Host 头取访问地址（如 127.0.0.1:3000 或 192.168.1.5:3000）。
    // Host 头是外部输入且原样进 HTML（href/示例文本位）——白名单校验
    // 字符集（主机名/端口/IPv6 字面量），非法即回落默认值：防反射 XSS
    // 与反代缓存投毒（与 setup.rs 的「外部输入一律转义后进 HTML」同纪律）
    let host = req
        .headers()
        .get(axum::http::header::HOST)
        .and_then(|h| h.to_str().ok())
        .filter(|h| {
            !h.is_empty()
                && h.len() <= 253
                && h.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | ':' | '-' | '[' | ']'))
        })
        .unwrap_or("127.0.0.1:3000");
    let base = format!("http://{host}");
    let agents_url = format!("{base}/agents.md");

    // 认证状态：用于首页条件显示认证提示条
    let auth_visibility = if crate::auth::is_enabled() {
        "block"
    } else {
        "none"
    };

    // 语言选择：?lang=zh → 中文，?lang=<其他> → 英文；未带 lang 时按 Accept-Language
    // （含 zh 开头 → 中文）；默认英文。与 README/AGENTS 双语策略一致（英文为主）。
    let prefer_zh = lang_prefers_zh(&req);
    // 内容片段（导航/页脚/设计系统由统一外壳 render_page 装配，页脚版本徽标
    // 与更新提示占位符也由它填充——本 handler 只替换片段自有的占位符）
    let fragment: String = if prefer_zh {
        include_str!("ui/home.zh.html").to_string()
    } else {
        include_str!("ui/home.en.html").to_string()
    };
    let body = fragment
        .replace("{{BASE_URL}}", &base)
        .replace("{{AGENTS_URL}}", &agents_url)
        .replace("{{AUTH_BANNER_VISIBILITY}}", auth_visibility);
    let (lang, title) = if prefer_zh {
        ("zh", "SAP NWRFC REST 网关")
    } else {
        ("en", "SAP NWRFC REST Gateway")
    };
    let html = crate::ui::render_page(lang, "home", title, false, &body).await;
    axum::response::Html(html)
}

/// 语言偏好（index 与 /setup 共用）：`?lang=zh` → 中文、`?lang=<其他>` → 英文；
/// 未带 lang 时按 Accept-Language（含 zh 开头 → 中文）；默认英文。
fn lang_prefers_zh(req: &axum::http::Request<axum::body::Body>) -> bool {
    let lang_param = req.uri().query().and_then(|q| {
        q.split('&').find_map(|kv| {
            let (k, v) = kv.split_once('=')?;
            (k == "lang").then_some(v)
        })
    });
    match lang_param {
        Some("zh") => true,
        Some(_) => false,
        None => req
            .headers()
            .get(axum::http::header::ACCEPT_LANGUAGE)
            .and_then(|h| h.to_str().ok())
            .map(|al| {
                al.split(',')
                    .any(|r| r.trim().to_lowercase().starts_with("zh"))
            })
            .unwrap_or(false),
    }
}

/// `GET /setup` —— 首次启动引导页（公开，双语）。片段经统一外壳装配：
/// JS 实时拉 `/api/setup` 状态、自动填入本机访问地址、提供「复制给 AI 助手」
/// 的交接文字；未配置模式下双击运行会自动打开本页（见 [`open_in_browser`]）。
async fn setup_page_handler(
    req: axum::http::Request<axum::body::Body>,
) -> impl axum::response::IntoResponse {
    let prefer_zh = lang_prefers_zh(&req);
    let fragment: &str = if prefer_zh {
        include_str!("ui/setup.zh.html")
    } else {
        include_str!("ui/setup.en.html")
    };
    let (lang, title) = if prefer_zh {
        ("zh", "配置台")
    } else {
        ("en", "Configuration Console")
    };
    let html = crate::ui::render_page(lang, "console", title, false, fragment).await;
    (
        [(axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8")],
        html,
    )
}

/// POST /api/rfc —— 通用 RFC 调用
///
/// 流程：反序列化请求 → spawn_blocking 内通过连接池执行（含自动重连）→ 返回 JSON 结果。
/// FFI 与连接池内部状态都被限制在阻塞闭包中，绝不跨 await 点。
async fn invoke_handler(
    sap: Sap,
    axum::extract::ConnectInfo(addr): axum::extract::ConnectInfo<std::net::SocketAddr>,
    req: Result<Json<serde_json::Value>, axum::extract::rejection::JsonRejection>,
) -> Result<Json<InvokeResponse>, RfcError> {
    let caller_ip = addr.ip().to_string();
    // JSON 解析失败 → 统一错误格式（status 取 axum 语义码，body_text 作 message）
    let Json(body) = req.map_err(|r| RfcError {
        code: -1,
        status: r.status().as_u16(),
        message: r.body_text(),
        key: "JSON_INVALID".into(),
    })?;
    // 未知顶层键警告回显（serde 静默忽略它们，拼写错误表现为"参数没生效"）；
    // 只警告不拒绝——硬拒绝会破坏一直在传冗余键的存量调用方
    let unknowns = crate::api::unknown_request_keys(&body);
    let req: InvokeRequest = serde_json::from_value(body).map_err(|e| RfcError {
        code: -1,
        status: 400,
        message: format!("请求体与 /api/rfc 契约不符: {e}"),
        key: "JSON_INVALID".into(),
    })?;
    let mut resp = run_invoke_and_log(sap.arc(), caller_ip, req, "rfc", None).await?;
    resp.0.unknown_fields = unknowns;
    Ok(resp)
}

/// POST /api/functions/{name}/invoke —— 类型化调用（函数名来自路径，请求体免填 func_name）。
///
/// 与 `POST /api/rfc` 完全同构：body 的字段（inputs/table_inputs/.../timeout_secs）
/// 语义一致，仅 `func_name` 由路径注入（body 里同名键被忽略）。动态 OpenAPI 规范
/// （`GET /api/openapi?functions=...`）为每个函数生成的 operation 即指向本端点。
async fn function_invoke_handler(
    sap: Sap,
    axum::extract::ConnectInfo(addr): axum::extract::ConnectInfo<std::net::SocketAddr>,
    axum::extract::Path(name): axum::extract::Path<String>,
    body: Result<Json<serde_json::Value>, axum::extract::rejection::JsonRejection>,
) -> Result<Json<InvokeResponse>, RfcError> {
    // 通配路由捕获形如 "STFC_CONNECTION/invoke"（或命名空间 "/SDF/X/invoke"）
    let Some(func) = name.strip_suffix("/invoke").filter(|b| !b.is_empty()) else {
        return Err(RfcError {
            code: -1,
            status: 404,
            message: format!("未知操作: /api/functions/{name}（POST 仅支持 /invoke）"),
            key: "ROUTE_NOT_FOUND".into(),
        });
    };
    let caller_ip = addr.ip().to_string();
    let Json(mut body) = body.map_err(|r| RfcError {
        code: -1,
        status: r.status().as_u16(),
        message: r.body_text(),
        key: "JSON_INVALID".into(),
    })?;
    // 函数名以路径为准（body 里的 func_name 被覆盖）。
    // 非 JSON 对象（数组/标量）直接 400——`Value` 的 IndexMut 只接受
    // object/null，对象体之外赋值会 panic（客户端拿到连接重置而非错误契约）
    if !body.is_object() {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: "请求体必须是 JSON 对象（func_name 由路径注入，body 只填 inputs 等字段）"
                .into(),
            key: "JSON_INVALID".into(),
        });
    }
    let unknowns = crate::api::unknown_request_keys(&body);
    body["func_name"] = serde_json::json!(func);
    let req: InvokeRequest = serde_json::from_value(body).map_err(|e| RfcError {
        code: -1,
        status: 400,
        message: format!("请求体与 /api/rfc 契约不符: {e}"),
        key: "JSON_INVALID".into(),
    })?;
    let mut resp = run_invoke_and_log(sap.arc(), caller_ip, req, "functions-invoke", None).await?;
    resp.0.unknown_fields = unknowns;
    Ok(resp)
}

#[cfg(test)]
mod tests;
