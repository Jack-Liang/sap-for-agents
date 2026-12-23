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
///   `grep` 不落库），**未知动作默认拦**；
/// - `/api/import/**`——整批写；唯一例外 `dry_run=true`（零写入预检）；
/// - `/api/cts/**`——传输域写；GET 放行；
/// - `*/abap/run`——创建临时对象（创建即写）；
/// - `/api/debug/**`——观察面放行（断点集/清、listen、栈、变量读、步进、
///   会话清理，v0.22 文档语义），仅变量写拦。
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
            // 一切未知动作默认拦（fail-closed）
            return !matches!(last, "syntax" | "grep");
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
    // ⑦ abapGit repos 插件面：注册/pull/push/注销都是 SAP 侧写（repo 持久表
    //    或反序列化开发对象）——非 GET 一律拦；GET（list/status）放行，
    //    桥未装时由 repos.rs 自身答 503（自装是写，不在只读系统补装）
    if path == "/api/repos" || path.starts_with("/api/repos/") {
        return true;
    }
    // ⑧ ATC 豁免提交（v1.0.0 P1.2）：POST 在 ATC 服务端创建豁免申请
    //    （状态变更）；提案表单 GET 放行
    if path.contains("/atc/findings/") && *method == M::POST {
        return true;
    }
    false // 对象面之外（配置面/执行面）不属本守卫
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
async fn docs_handler() -> impl axum::response::IntoResponse {
    (
        [(axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8")],
        include_str!("docs.html"),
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
    let query = req.uri().query().unwrap_or("").to_string();
    let system = req
        .extensions()
        .get::<crate::systems::Scope>()
        .map(|s| s.0.name.clone());
    let started = std::time::Instant::now();
    let resp = next.run(req).await;
    let duration_ms = started.elapsed().as_millis() as u64;
    // IP：X-Forwarded-For 优先（反代场景），否则直连地址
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
        // caller 字段为 P7 令牌身份预留（权限模型落地后填 token name）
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
        include_str!("../AGENTS.md"),
    )
        .into_response()
}

/// GET / —— 浏览器欢迎页（含 Agent 文档入口 + 接口速览）
/// HTML 模板见 src/index.html（编译期 include_str! 嵌入，不依赖磁盘文件）。
/// 从请求 Host 头动态推导访问地址，链接自动匹配用户实际访问的 host:port。
async fn index_handler(req: axum::http::Request<axum::body::Body>) -> axum::response::Html<String> {
    // 从 Host 头取访问地址（如 127.0.0.1:3000 或 192.168.1.5:3000）
    let host = req
        .headers()
        .get(axum::http::header::HOST)
        .and_then(|h| h.to_str().ok())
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
    let template = if prefer_zh {
        crate::ui::inject_nav(include_str!("index.zh.html"), "home", "zh")
    } else {
        crate::ui::inject_nav(include_str!("index.html"), "home", "en")
    };
    // 页脚更新提示：仅当 GitHub 上确有更新时显示（version 模块缓存）
    let (hint_vis, latest_ver, latest_url) = match crate::version::update_hint().await {
        Some((v, u)) => ("inline-block", v, u),
        None => ("none", String::new(), "#".to_string()),
    };
    let html = template
        .replace("{{BASE_URL}}", &base)
        .replace("{{AGENTS_URL}}", &agents_url)
        .replace("{{AUTH_BANNER_VISIBILITY}}", auth_visibility)
        // 页脚版本徽标：版本 + 构建提交号（点击进 /api/version 自描述）
        .replace("{{VERSION}}", env!("CARGO_PKG_VERSION"))
        .replace("{{COMMIT}}", crate::version::git_commit())
        // 页脚新版本提示（无更新时隐藏）
        .replace("{{UPDATE_HINT_VISIBILITY}}", hint_vis)
        .replace("{{LATEST_VERSION}}", &latest_ver)
        .replace("{{LATEST_URL}}", &latest_url);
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

/// `GET /setup` —— 首次启动引导页（公开，双语）。页面自包含：JS 实时拉
/// `/api/setup` 状态、自动填入本机访问地址、提供「复制给 AI 助手」的交接
/// 文字；未配置模式下双击运行会自动打开本页（见 [`open_in_browser`]）。
async fn setup_page_handler(
    req: axum::http::Request<axum::body::Body>,
) -> impl axum::response::IntoResponse {
    let template = if lang_prefers_zh(&req) {
        crate::ui::inject_nav(include_str!("setup.zh.html"), "console", "zh")
    } else {
        crate::ui::inject_nav(include_str!("setup.html"), "console", "en")
    };
    (
        [(axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8")],
        template,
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
    // 函数名以路径为准（body 里的 func_name 被覆盖）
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
mod tests {
    use super::*;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    #[test]
    fn runtime_mode_allows_only_delivery_port() {
        use axum::http::Method;
        let get = Method::GET;
        let post = Method::POST;
        // 放行：注册表读 + 平坦调用
        assert!(runtime_mode_allows(&get, "/api/registry"));
        assert!(runtime_mode_allows(&get, "/api/registry/z_calc"));
        assert!(runtime_mode_allows(&post, "/api/invokes/z_calc"));
        // 拦：注册表写、审计读、开发面全部
        assert!(!runtime_mode_allows(&post, "/api/registry/z_calc"));
        assert!(!runtime_mode_allows(&get, "/api/invokes/audit"));
        assert!(!runtime_mode_allows(&post, "/api/rfc"));
        assert!(!runtime_mode_allows(&get, "/api/functions/BAPI_X"));
        assert!(!runtime_mode_allows(&post, "/api/functions/search"));
        assert!(!runtime_mode_allows(&post, "/api/table/read"));
        assert!(!runtime_mode_allows(&get, "/api/dumps"));
        assert!(!runtime_mode_allows(
            &put_method(),
            "/api/objects/prog/Z/source"
        ));
        assert!(!runtime_mode_allows(&get, "/api/adt/runtime/dumps"));
        assert!(!runtime_mode_allows(&post, "/mcp"));
        // 非业务路径（公开页）不经此守卫（挂载在 api 路由层内）
    }

    fn put_method() -> axum::http::Method {
        axum::http::Method::PUT
    }

    #[test]
    fn read_only_blocks_gateway_writes_only() {
        use axum::http::Method;
        // 签名收口为 &Uri（导入 dry_run 的 query 豁免需要查询串）：
        // 测试用字符串 → Uri 的小工具
        fn uri(s: &str) -> axum::http::Uri {
            s.parse().unwrap()
        }
        // 拦：objects 全量写 + replace + create + DELETE + ADT 写方法
        assert!(is_read_only_blocked(
            &Method::PUT,
            &uri("/api/objects/prog/Z/report/source")
        ));
        assert!(is_read_only_blocked(
            &Method::POST,
            &uri("/api/objects/prog/Z/replace")
        ));
        assert!(is_read_only_blocked(
            &Method::POST,
            &uri("/api/objects/prog/Z/create")
        ));
        assert!(is_read_only_blocked(
            &Method::DELETE,
            &uri("/api/objects/prog/Z")
        ));
        assert!(is_read_only_blocked(
            &Method::DELETE,
            &uri("/api/objects/func/Z_FM?group=ZG")
        ));
        assert!(is_read_only_blocked(
            &Method::POST,
            &uri("/api/adt/oo/classes/zcl_foo/source/main")
        ));
        assert!(is_read_only_blocked(
            &Method::DELETE,
            &uri("/api/adt/oo/classes/zcl_foo")
        ));
        // 放行：syntax（不落库）、objects 读（GET source）、ADT 读、rfc、其他端点
        assert!(!is_read_only_blocked(
            &Method::POST,
            &uri("/api/objects/prog/Z/syntax")
        ));
        assert!(!is_read_only_blocked(
            &Method::GET,
            &uri("/api/objects/prog/Z/source")
        ));
        assert!(!is_read_only_blocked(
            &Method::GET,
            &uri("/api/adt/runtime/dumps")
        ));
        assert!(!is_read_only_blocked(&Method::POST, &uri("/api/rfc")));
        assert!(!is_read_only_blocked(
            &Method::POST,
            &uri("/api/functions/search")
        ));
        // —— sapcli 借鉴批次（v0.21）——
        // 拦：abap run（创建临时对象）、CTS create/release/delete
        assert!(is_read_only_blocked(&Method::POST, &uri("/api/abap/run")));
        assert!(is_read_only_blocked(
            &Method::POST,
            &uri("/api/s/prd/abap/run")
        ));
        // 放行：abap/format（Pretty-Printer 无落盘）与所有 GET 导航/版本历史/context/grep 动词
        assert!(!is_read_only_blocked(
            &Method::POST,
            &uri("/api/abap/format")
        ));
        assert!(!is_read_only_blocked(
            &Method::POST,
            &uri("/api/objects/grep")
        ));
        assert!(is_read_only_blocked(
            &Method::POST,
            &uri("/api/objects/activate")
        ));
        assert!(is_read_only_blocked(
            &Method::POST,
            &uri("/api/objects/srvb/ZUI_DEMO/publish")
        ));
        assert!(is_read_only_blocked(
            &Method::DELETE,
            &uri("/api/objects/srvb/ZUI_DEMO/publish")
        ));
        assert!(is_read_only_blocked(
            &Method::PUT,
            &uri("/api/objects/msag/ZMSG/messages")
        ));
        assert!(!is_read_only_blocked(
            &Method::GET,
            &uri("/api/objects/msag/ZMSG/messages")
        ));
        assert!(!is_read_only_blocked(
            &Method::GET,
            &uri("/api/cts/requests")
        ));
        assert!(is_read_only_blocked(
            &Method::PUT,
            &uri("/api/cts/requests/A4HK900123")
        ));
        assert!(!is_read_only_blocked(
            &Method::GET,
            &uri("/api/objects/class/ZCL_FOO/where-used")
        ));
        assert!(!is_read_only_blocked(
            &Method::GET,
            &uri("/api/objects/class/ZCL_FOO/outline")
        ));
        assert!(!is_read_only_blocked(
            &Method::GET,
            &uri("/api/objects/class/ZCL_FOO/hierarchy")
        ));
        assert!(!is_read_only_blocked(
            &Method::GET,
            &uri("/api/objects/class/ZCL_FOO/context")
        ));
        assert!(!is_read_only_blocked(
            &Method::GET,
            &uri("/api/objects/class/ZCL_FOO/versions/00000")
        ));
        assert!(is_read_only_blocked(
            &Method::POST,
            &uri("/api/cts/requests")
        ));
        assert!(is_read_only_blocked(
            &Method::POST,
            &uri("/api/cts/requests/A4HK900123/release")
        ));
        assert!(is_read_only_blocked(
            &Method::DELETE,
            &uri("/api/cts/requests/A4HK900123")
        ));
        assert!(is_read_only_blocked(
            &Method::POST,
            &uri("/api/s/prd/cts/requests")
        ));
        // 放行：aunit/atc 执行与只读端点、CTS GET
        assert!(!is_read_only_blocked(
            &Method::POST,
            &uri("/api/tests/aunit")
        ));
        assert!(!is_read_only_blocked(&Method::POST, &uri("/api/atc/run")));
        assert!(!is_read_only_blocked(
            &Method::POST,
            &uri("/api/table/osql")
        ));
        assert!(!is_read_only_blocked(
            &Method::GET,
            &uri("/api/objects/search?q=X")
        ));
        assert!(!is_read_only_blocked(
            &Method::GET,
            &uri("/api/cts/requests/A4HK900123")
        ));
        assert!(!is_read_only_blocked(
            &Method::POST,
            &uri("/api/table/read")
        ));
    }

    /// 默认拒绝语义的**全量路由清单**测试：对象面每条非 GET 路由 × 方法 ×
    /// 期望结果。新端点接入时把新行加进这里——漏归类会先在这里暴露期望值，
    /// 再决定是放行清单加项还是接受默认拦截（fail-closed 的 conscious 时刻）。
    #[test]
    fn read_only_default_deny_inventory() {
        use axum::http::Method;
        fn uri(s: &str) -> axum::http::Uri {
            s.parse().unwrap()
        }
        // (期望拦截, 方法, 路径, 说明)
        let cases: &[(bool, Method, &str, &str)] = &[
            // —— /api/adt/**（代理：写方法全拦，读放行）——
            (
                true,
                Method::POST,
                "/api/adt/oo/classes/zcl_x/source/main",
                "adt POST 写",
            ),
            (true, Method::PUT, "/api/adt/oo/classes/zcl_x", "adt PUT"),
            (
                true,
                Method::DELETE,
                "/api/adt/oo/classes/zcl_x",
                "adt DELETE",
            ),
            (
                true,
                Method::PATCH,
                "/api/adt/ddic/domains/zdom",
                "adt PATCH",
            ),
            (
                true,
                Method::POST,
                "/api/adt/activation",
                "adt POST 无例外（编排走内部通道不经此路由）",
            ),
            // —— /api/objects/**（PUT/DELETE 全拦；POST 白名单外默认拦）——
            (
                true,
                Method::PUT,
                "/api/objects/prog/Z/source",
                "objects 全量写",
            ),
            (
                true,
                Method::DELETE,
                "/api/objects/func/Z_FM?group=ZG",
                "objects 删除",
            ),
            (
                true,
                Method::POST,
                "/api/objects/prog/Z/replace",
                "objects replace",
            ),
            (
                true,
                Method::POST,
                "/api/objects/prog/Z/create",
                "objects create",
            ),
            (
                true,
                Method::POST,
                "/api/objects/activate",
                "objects 批量激活",
            ),
            (
                true,
                Method::POST,
                "/api/objects/srvb/ZUI/publish",
                "srvb publish",
            ),
            (
                true,
                Method::POST,
                "/api/objects/prog/Z/rename",
                "未知动作默认拦（fail-closed）",
            ),
            (
                false,
                Method::POST,
                "/api/objects/prog/Z/syntax",
                "syntax 不落库",
            ),
            (false, Method::POST, "/api/objects/grep", "grep 只读"),
            (
                false,
                Method::GET,
                "/api/objects/class/Z/meta",
                "objects 读",
            ),
            // —— /api/import/**（POST 全拦；dry_run 预检放行）——
            (true, Method::POST, "/api/import/package/ZP", "导入整批写"),
            (
                false,
                Method::POST,
                "/api/import/package/ZP?dry_run=true",
                "导入预检零写入",
            ),
            (
                true,
                Method::POST,
                "/api/import/package/ZP?activate=false",
                "非 dry_run 仍拦",
            ),
            // —— /api/cts/**（非 GET 全拦）——
            (true, Method::POST, "/api/cts/requests", "CTS 建"),
            (true, Method::PUT, "/api/cts/requests/A4HK900123", "CTS 改"),
            (
                true,
                Method::DELETE,
                "/api/cts/requests/A4HK900123",
                "CTS 删",
            ),
            (
                true,
                Method::POST,
                "/api/cts/requests/A4HK900123/release",
                "CTS release",
            ),
            (
                true,
                Method::POST,
                "/api/s/prd/cts/requests",
                "作用域形态同拦",
            ),
            (false, Method::GET, "/api/cts/requests", "CTS 读放行"),
            // —— */abap/run（创建即写）——
            (true, Method::POST, "/api/abap/run", "临时执行创建对象"),
            (true, Method::POST, "/api/s/prd/abap/run", "作用域形态同拦"),
            (
                false,
                Method::POST,
                "/api/abap/format",
                "Pretty-Printer 无落盘",
            ),
            // —— /api/debug/**（观察放行，变量写拦）——
            (
                true,
                Method::PUT,
                "/api/debug/sessions/dbg-1/variables/LV_X",
                "调试变量写",
            ),
            (
                true,
                Method::PUT,
                "/api/s/a4h/debug/sessions/dbg-1/variables/LV_X",
                "作用域变量写",
            ),
            (false, Method::POST, "/api/debug/sessions", "listen 观察"),
            (
                false,
                Method::POST,
                "/api/debug/sessions/dbg-1/control",
                "步进观察",
            ),
            (
                false,
                Method::POST,
                "/api/debug/breakpoints",
                "断点集（观察面）",
            ),
            (
                false,
                Method::DELETE,
                "/api/debug/breakpoints?all=true",
                "断点清（清理）",
            ),
            (
                false,
                Method::DELETE,
                "/api/debug/sessions/dbg-1",
                "会话清理",
            ),
            (
                false,
                Method::GET,
                "/api/debug/sessions/dbg-1/stack",
                "栈读",
            ),
            // —— 执行面：不受 read_only 守卫（SAP 授权是边界）——
            (false, Method::POST, "/api/rfc", "RFC 调用"),
            (false, Method::POST, "/api/invokes/z_calc", "交付端口"),
            (false, Method::POST, "/mcp", "MCP 工具面"),
            (false, Method::POST, "/api/tests/aunit", "ABAP Unit"),
            (false, Method::POST, "/api/atc/run", "ATC"),
            (false, Method::POST, "/api/table/osql", "OpenSQL 预览"),
            (false, Method::POST, "/api/table/read", "RFC 读表"),
            (false, Method::POST, "/api/functions/search", "函数搜索"),
            // —— 配置面：不受 read_only 守卫（admin 门把守；settings 是开关本身）——
            (false, Method::PUT, "/api/settings", "热设置（含只读开关）"),
            (false, Method::POST, "/api/setup/system", "引导配置"),
            (false, Method::PUT, "/api/setup/system/a4h", "系统编辑"),
            (false, Method::PUT, "/api/setup/default", "切默认系统"),
            (
                false,
                Method::POST,
                "/api/setup/system/btp/authorize",
                "OAuth 授权",
            ),
            (false, Method::POST, "/api/admin/reload", "运行时重载"),
            (false, Method::PUT, "/api/registry/z_calc", "注册表记忆"),
            (false, Method::DELETE, "/api/registry/z_calc", "注册表删除"),
            (false, Method::POST, "/api/admin/restart", "进程重启"),
            // —— 无关路径不拦 ——
            (false, Method::POST, "/health", "探针"),
        ];
        for (blocked, method, path, why) in cases {
            assert_eq!(
                is_read_only_blocked(method, &uri(path)),
                *blocked,
                "{} {} —— {}",
                method,
                path,
                if why.is_empty() { "期望不符" } else { why }
            );
        }
    }

    /// 读取 axum 响应 body 为 String
    async fn body_string(body: axum::body::Body) -> String {
        let bytes = body.collect().await.unwrap().to_bytes();
        String::from_utf8_lossy(&bytes).to_string()
    }

    /// POST /mcp 一次 JSON-RPC 往返（helper：MCP e2e 测试用）
    async fn mcp_roundtrip(state: &SharedState, body: &str) -> serde_json::Value {
        let resp = app(state.clone())
            .oneshot(
                axum::http::Request::builder()
                    .method(axum::http::Method::POST)
                    .uri("/mcp")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        let body = body_string(resp.into_body()).await;
        serde_json::from_str(&body).expect("MCP 响应应为合法 JSON")
    }

    #[tokio::test]
    async fn mcp_negotiates_protocol_and_lists_dev_loop_tools() {
        // ① 客户端请求未来版本 → 回落本服最新支持版本（不假装说客户端的版本）
        let v = mcp_roundtrip(
            &test_state(),
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2026-07-28"}}"#,
        )
        .await;
        assert_eq!(v["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(v["result"]["serverInfo"]["name"], "sap-for-agents");

        // ② 白名单内回显（2025-03-26 = Streamable HTTP 引入版，老客户端继续可用）
        let v = mcp_roundtrip(
            &test_state(),
            r#"{"jsonrpc":"2.0","id":2,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}"#,
        )
        .await;
        assert_eq!(v["result"]["protocolVersion"], "2025-03-26");

        // ③ tools/list 带上开发闭环工具（写→测→质量门→传输）
        let v = mcp_roundtrip(
            &test_state(),
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/list"}"#,
        )
        .await;
        let names: Vec<&str> = v["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        for expected in [
            "run_abap",
            "run_aunit",
            "run_atc",
            "cts_manage",
            "objects_search",
            "grep_source",
            "read_table_osql",
        ] {
            assert!(names.contains(&expected), "tools/list 缺少 {expected}");
        }
    }

    #[tokio::test]
    async fn health_returns_ok() {
        let resp = static_app()
            .oneshot(
                axum::http::Request::builder()
                    .uri("/health")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        let body = body_string(resp.into_body()).await;
        assert!(body.contains("\"status\":\"ok\""));
        // 版本随 liveness 免费带出（additive 字段）
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["version"], env!("CARGO_PKG_VERSION"));
    }

    #[tokio::test]
    async fn openapi_json_serves_spec_with_host_derived_server() {
        let resp = static_app()
            .oneshot(
                axum::http::Request::builder()
                    .uri("/openapi.json")
                    .header("host", "192.168.1.5:9999")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        let ct = resp
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(
            ct.contains("application/json"),
            "Content-Type 应为 JSON: {ct}"
        );
        let body = body_string(resp.into_body()).await;
        let spec: serde_json::Value = serde_json::from_str(&body).expect("body 应为合法 JSON");
        assert_eq!(spec["openapi"], "3.0.3");
        // servers 按请求 Host 头推导
        assert_eq!(spec["servers"][0]["url"], "http://192.168.1.5:9999");
        // 核心端点在规范里
        assert!(spec["paths"]["/api/rfc"].is_object());
        assert!(spec["paths"]["/api/functions/search"].is_object());
    }

    #[tokio::test]
    async fn agents_md_returns_markdown() {
        let resp = static_app()
            .oneshot(
                axum::http::Request::builder()
                    .uri("/agents.md")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        let ct = resp
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .unwrap();
        assert!(ct.to_str().unwrap().contains("text/markdown"));
        let body = body_string(resp.into_body()).await;
        assert!(!body.is_empty());
        // 内容应包含项目名（验证编译期嵌入成功）
        assert!(body.contains("sap-for-agents") || body.contains("SAP"));
    }

    #[tokio::test]
    async fn index_html_replaces_base_url_from_host_header() {
        let resp = static_app()
            .oneshot(
                axum::http::Request::builder()
                    .uri("/")
                    .header("host", "192.168.1.5:9999")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        let body = body_string(resp.into_body()).await;
        // Host 头应被替换进模板（不再含占位符）
        assert!(!body.contains("{{BASE_URL}}"));
        assert!(!body.contains("{{AGENTS_URL}}"));
        assert!(body.contains("http://192.168.1.5:9999"));
        // 页脚版本徽标：版本与 commit 都已注入（不再含占位符）
        assert!(!body.contains("{{VERSION}}"));
        assert!(!body.contains("{{COMMIT}}"));
        assert!(body.contains(&format!("v{}", env!("CARGO_PKG_VERSION"))));
        assert!(body.contains(crate::version::git_commit()));
        // 更新提示占位符同样被清（单测环境无缓存 → 隐藏，但替换必须发生）
        assert!(!body.contains("{{UPDATE_HINT_VISIBILITY}}"));
        assert!(!body.contains("{{LATEST_VERSION}}"));
        assert!(!body.contains("{{LATEST_URL}}"));
    }

    #[tokio::test]
    async fn index_html_defaults_when_no_host_header() {
        let resp = static_app()
            .oneshot(
                axum::http::Request::builder()
                    .uri("/")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        let body = body_string(resp.into_body()).await;
        assert!(body.contains("http://127.0.0.1:3000"));
    }

    // ====================================================================
    // v0.16 多系统：作用域路由（全 lazy 池，不触 FFI）
    // ====================================================================

    use crate::systems::{SystemRegistry, SystemSpec};

    /// 双系统测试注册表：a4h（默认）+ prd，全 lazy 池（无 SAP SDK 可构造）。
    fn test_state() -> SharedState {
        test_state_at("127.0.0.1:3000")
    }

    /// 同 [`test_state`]，监听地址可指定（安全门测试用远程/通配形态）。
    fn test_state_at(listen_addr: &str) -> SharedState {
        let cfg = crate::config::AppConfig {
            conn_params: vec![],
            listen_addr: listen_addr.into(),
            pool_size: 1,
            pool_idle_validate: Duration::from_secs(30),
            api_key: None,
            request_timeout: Duration::from_secs(5),
            drain_secs: 5,
            rate_limit_rps: None,
            adt_base_url: None,
            adt_user: String::new(),
            adt_passwd: String::new(),
            read_only: false,
            registry_file: "test-registry.json".into(),
            oauth_state_file: std::env::temp_dir().join("sap-oauth-test-state.json"),
            runtime_mode: false,
            abapgit_plugin: true,
            update_check: false,
            // 临时目录：setup POST（test:false）会把系统落盘到这里，
            // 不能指向仓库相对路径污染工作区（曾把 no-such.toml 扫进过 git）
            systems_file: std::env::temp_dir().join("sap-for-agents-test-systems.toml"),
            gateway_file: std::env::temp_dir().join("sap-for-agents-test-gateway.toml"),
            setup_enabled: true,
            setup_force: false,
            open_browser: false,
            lang: "EN".into(),
        };
        let direct = || {
            vec![
                ("ASHOST", "h".to_string()),
                ("SYSNR", "00".to_string()),
                ("CLIENT", "001".to_string()),
                ("USER", "u".to_string()),
                ("PASSWD", "p".to_string()),
            ]
        };
        let specs = vec![
            SystemSpec {
                name: "a4h".into(),
                is_default: true,
                conn_params: direct(),
                auth: crate::systems::AuthConfig {
                    primary: crate::systems::AuthPrimary::Basic {
                        user: "u".into(),
                        passwd: "p".into(),
                    },
                    snc: None,
                },
                adt: None,
                adt_only: false,
                pool_size: None,
                idle_validate: None,
                request_timeout: None,
                read_only: None,
                policy: None,
                passwd_ref: None,
            },
            SystemSpec {
                name: "prd".into(),
                is_default: false,
                adt_only: false,
                conn_params: direct(),
                auth: crate::systems::AuthConfig {
                    primary: crate::systems::AuthPrimary::Basic {
                        user: "u".into(),
                        passwd: "p".into(),
                    },
                    snc: None,
                },
                adt: Some(crate::systems::AdtConfig {
                    base_url: Some(String::new()),
                    auth: None,
                    tls: None,
                }),
                pool_size: None,
                idle_validate: None,
                request_timeout: None,
                read_only: Some(true),
                policy: None,
                passwd_ref: None,
            },
        ];
        let reg: SystemRegistry = crate::systems::build_registry(specs, &cfg);
        Arc::new(reg)
    }

    #[tokio::test]
    async fn setup_gate_allows_loopback_and_blocks_remote_or_rebinding() {
        // v0.20 方案 A：旧"配置后锁定"改为按部署形态判定——本机回环访问可写
        //（运行期改配置的核心诉求），远程未鉴权锁定，DNS rebinding Host 拦截
        crate::setup::init(true, false); // 开关开、未 force

        // 1) 回环监听 + 回环 Host：已配置部署也可写（test:false 免真实连接）
        let resp = app(test_state())
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/api/setup/system")
                    .header("content-type", "application/json")
                    .header("host", "127.0.0.1:3000")
                    .body(axum::body::Body::from(
                        r#"{"name":"x1","ashost":"h","sysnr":"00","client":"001","auth":{"basic":{"user":"u","passwd":"p"}},"test":false}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(
            resp.status().is_success(),
            "本机回环写入应放行: {}",
            resp.status()
        );

        // 2) rebinding Host（恶意域名解析到 127.0.0.1，浏览器视角同源）：拦截
        let resp = app(test_state())
            .oneshot(
                axum::http::Request::builder()
                    .method("PUT")
                    .uri("/api/setup/system/a4h")
                    .header("content-type", "application/json")
                    .header("host", "evil.example.com:3000")
                    .body(axum::body::Body::from(
                        r#"{"auth":{"basic":{"user":"attacker","passwd":"x"}}}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            axum::http::StatusCode::FORBIDDEN,
            "rebinding Host 应拦截"
        );
        let body = body_string(resp.into_body()).await;
        assert!(
            body.contains("SETUP_LOCKED"),
            "错误键应为 SETUP_LOCKED: {body}"
        );

        // 3) 非回环监听 + 未鉴权：锁定（本机 Host 也一样——监听形态先判）
        let resp = app(test_state_at("0.0.0.0:3000"))
            .oneshot(
                axum::http::Request::builder()
                    .method("PUT")
                    .uri("/api/setup/default")
                    .header("content-type", "application/json")
                    .header("host", "192.168.1.5:3000")
                    .body(axum::body::Body::from(r#"{"name":"a4h"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            axum::http::StatusCode::FORBIDDEN,
            "远程未鉴权应锁定"
        );
        let body = body_string(resp.into_body()).await;
        assert!(
            body.contains("SETUP_LOCKED"),
            "错误键应为 SETUP_LOCKED: {body}"
        );

        // 4) force 豁免一切形态
        crate::setup::init(true, true);
        let resp = app(test_state_at("0.0.0.0:3000"))
            .oneshot(
                axum::http::Request::builder()
                    .method("PUT")
                    .uri("/api/setup/default")
                    .header("content-type", "application/json")
                    .header("host", "192.168.1.5:3000")
                    .body(axum::body::Body::from(r#"{"name":"a4h"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(
            resp.status().is_success(),
            "force 后应放行: {}",
            resp.status()
        );
        crate::setup::init(true, false); // 还原默认，避免污染并行测试
    }

    #[tokio::test]
    async fn settings_get_put_roundtrip_hot_values() {
        // v0.20 第二期：GET 三层清单；PUT 热改即生效并落盘 gateway 文件。
        // HotSettings 是进程全局——测试末尾必须还原，避免污染并行测试。
        let app = app(test_state());
        let gateway_file = std::env::temp_dir().join("sap-for-agents-test-gateway.toml");
        let _ = std::fs::remove_file(&gateway_file);

        // 1) GET：三层结构齐备
        let resp = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri("/api/settings")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        let v: serde_json::Value =
            serde_json::from_str(&body_string(resp.into_body()).await).unwrap();
        assert!(v["hot"]["request_timeout_secs"].is_object());
        assert!(v["apply_on_system_rebuild"]["pool_size"].is_object());
        assert!(v["apply_on_restart"]["listen_addr"].is_object());

        // 2) PUT：改限流/排空 → 200；GET 反映新值，来源 file
        let resp = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method("PUT")
                    .uri("/api/settings")
                    .header("content-type", "application/json")
                    .header("host", "127.0.0.1:3000") // 安全门：回环 Host
                    .body(axum::body::Body::from(
                        r#"{"rate_limit_rps":5,"drain_secs":9}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        let resp = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri("/api/settings")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let v: serde_json::Value =
            serde_json::from_str(&body_string(resp.into_body()).await).unwrap();
        assert_eq!(v["hot"]["rate_limit_rps"]["value"], 5);
        assert_eq!(v["hot"]["rate_limit_rps"]["source"], "file");
        assert_eq!(v["hot"]["drain_secs"]["value"], 9);

        // 3) 非法值 → 400 SETTING_PARAM_INVALID；重启档键 → 422（deny_unknown_fields）
        let resp = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method("PUT")
                    .uri("/api/settings")
                    .header("content-type", "application/json")
                    .header("host", "127.0.0.1:3000")
                    .body(axum::body::Body::from(r#"{"request_timeout_secs":0}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::BAD_REQUEST);
        let body = body_string(resp.into_body()).await;
        assert!(body.contains("SETTING_PARAM_INVALID"), "{body}");
        let resp = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method("PUT")
                    .uri("/api/settings")
                    .header("content-type", "application/json")
                    .header("host", "127.0.0.1:3000")
                    .body(axum::body::Body::from(r#"{"listen_addr":"1.2.3.4:3000"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::UNPROCESSABLE_ENTITY);

        // 4) 还原（清全局态与落盘文件，避免污染并行测试）
        let resp = app
            .oneshot(
                axum::http::Request::builder()
                    .method("PUT")
                    .uri("/api/settings")
                    .header("content-type", "application/json")
                    .header("host", "127.0.0.1:3000")
                    .body(axum::body::Body::from(
                        r#"{"rate_limit_rps":0,"drain_secs":5}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        let _ = std::fs::remove_file(&gateway_file);
    }

    #[tokio::test]
    async fn admin_restart_and_reload_gated_like_config_writes() {
        // v0.20：restart/reload 是配置面动作，与配置写同一道门。
        // 只测 403 与回环放行——restart 的 202 路径会真的 process::exit(0)，不能进测试。
        crate::setup::init(true, false);

        // 远程未鉴权 → 403（restart）
        let resp = app(test_state_at("0.0.0.0:3000"))
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/api/admin/restart")
                    .header("host", "192.168.1.5:3000")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::FORBIDDEN);
        let body = body_string(resp.into_body()).await;
        assert!(body.contains("SETUP_LOCKED"), "{body}");

        // 远程未鉴权 → 403（reload 作用域形态）
        let resp = app(test_state_at("0.0.0.0:3000"))
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/api/s/a4h/admin/reload")
                    .header("host", "192.168.1.5:3000")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::FORBIDDEN);

        // 本机回环 → reload 放行（池换代在 lazy 池上无 FFI，安全）
        let resp = app(test_state())
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/api/s/a4h/admin/reload")
                    .header("host", "127.0.0.1:3000")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(
            resp.status().is_success(),
            "回环 reload 应放行: {}",
            resp.status()
        );
    }

    #[tokio::test]
    async fn systems_endpoint_lists_all_systems() {
        let resp = app(test_state())
            .oneshot(
                axum::http::Request::builder()
                    .uri("/api/systems")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        let body = body_string(resp.into_body()).await;
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["count"], 2);
        assert_eq!(v["default"], "a4h");
        let prd = &v["systems"].as_array().unwrap()[1];
        assert_eq!(prd["name"], "prd");
        assert_eq!(prd["default"], false);
        assert_eq!(prd["read_only"], true);
        assert_eq!(prd["adt"], false, "adt_base_url 显式空串 = 禁用");
    }

    #[tokio::test]
    async fn scope_unknown_system_returns_404_with_key() {
        let resp = app(test_state())
            .oneshot(
                axum::http::Request::builder()
                    .uri("/api/s/nope/rfc")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::NOT_FOUND);
        let body = body_string(resp.into_body()).await;
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["error"]["key"], "SYSTEM_UNKNOWN");
        // 错误信息附可用系统清单（出路可见）
        assert!(v["error"]["message"].as_str().unwrap().contains("a4h"));
        assert!(v["error"]["message"].as_str().unwrap().contains("prd"));
    }

    #[tokio::test]
    async fn scope_prefix_rewrites_to_unprefixed_route() {
        // /api/s/{sys}/version → /api/version（公开、纯本地、零 SAP 依赖）
        let resp = app(test_state())
            .oneshot(
                axum::http::Request::builder()
                    .uri("/api/s/prd/version")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            axum::http::StatusCode::OK,
            "作用域前缀应改写命中 /api/version"
        );
        let body = body_string(resp.into_body()).await;
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["name"], "sap-for-agents");
        // 多系统全景块
        assert!(v["systems"]["prd"].is_object(), "systems 块含 prd");
        assert_eq!(v["systems"]["prd"]["read_only"], true);
    }

    #[tokio::test]
    async fn scope_ready_maps_to_public_ready_route() {
        // POST /ready 未注册（只挂 GET）→ 405。证明 /api/s/{sys}/ready 被改写到
        // /ready（若未改写会是 404 fallback），且不触发 SAP ping（快而确定）。
        let resp = app(test_state())
            .oneshot(
                axum::http::Request::builder()
                    .method(axum::http::Method::POST)
                    .uri("/api/s/a4h/ready")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::METHOD_NOT_ALLOWED);
    }

    #[tokio::test]
    async fn scope_query_string_survives_rewrite() {
        // query 应原样保留：/api/s/a4h/agents-demo?q=x → /agents-demo?q=x
        // 用一个不存在的端点验证改写后路径带 query（404 fallback 而非 panic）
        let resp = app(test_state())
            .oneshot(
                axum::http::Request::builder()
                    .uri("/api/s/a4h/nonexistent?flag=1")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        // 改写为 /api/nonexistent?flag=1 → 鉴权层放行（无 key）→ fallback 404 JSON
        assert_eq!(resp.status(), axum::http::StatusCode::NOT_FOUND);
        let body = body_string(resp.into_body()).await;
        assert!(body.contains("error"), "fallback 应返回 JSON 404: {body}");
    }

    #[tokio::test]
    async fn unprefixed_health_still_works() {
        // 兼容承诺：无前缀路径不经作用域逻辑，行为与 v0.15 一致
        let resp = app(test_state())
            .oneshot(
                axum::http::Request::builder()
                    .uri("/health")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        let body = body_string(resp.into_body()).await;
        assert!(body.contains("\"status\":\"ok\""));
    }

    // ====================================================================
    // v0.17 未配置模式 + setup 引导（全 lazy / test:false，不触 FFI）
    // ====================================================================

    /// 未配置状态：空注册表 + systems_file 指向不存在的临时文件。
    fn unconfigured_state(toml_path: &std::path::Path) -> SharedState {
        let cfg = crate::config::AppConfig {
            conn_params: vec![],
            listen_addr: "127.0.0.1:3000".into(),
            pool_size: 1,
            pool_idle_validate: Duration::from_secs(30),
            api_key: None,
            request_timeout: Duration::from_secs(5),
            drain_secs: 5,
            rate_limit_rps: None,
            adt_base_url: None,
            adt_user: String::new(),
            adt_passwd: String::new(),
            read_only: false,
            registry_file: "test-registry.json".into(),
            oauth_state_file: std::env::temp_dir().join("sap-oauth-test-state.json"),
            runtime_mode: false,
            abapgit_plugin: true,
            update_check: false,
            systems_file: toml_path.to_path_buf(),
            gateway_file: std::env::temp_dir().join("sap-gw-unconf-gateway.toml"),
            setup_enabled: true,
            setup_force: false,
            open_browser: false,
            lang: "EN".into(),
        };
        Arc::new(crate::systems::build_registry(vec![], &cfg))
    }

    #[tokio::test]
    async fn unconfigured_setup_flow_end_to_end() {
        let dir = std::env::temp_dir().join(format!("sap-gw-setup-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let toml_path = dir.join("systems.toml");
        let _ = std::fs::remove_file(&toml_path);
        let app = app(unconfigured_state(&toml_path));

        // 1) 引导状态：未配置 + 可写 + 字段清单（Agent 采访用户的依据）
        let resp = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri("/api/setup")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        let v: serde_json::Value =
            serde_json::from_str(&body_string(resp.into_body()).await).unwrap();
        assert_eq!(v["configured"], false);
        assert_eq!(v["writable"], true);
        assert!(!v["fields"].as_array().unwrap().is_empty());

        // 2) 业务端点统一 503 SYSTEM_NOT_CONFIGURED（Sap 提取器拒绝，指向引导）
        let resp = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri("/ready")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::SERVICE_UNAVAILABLE);
        let body = body_string(resp.into_body()).await;
        assert!(
            body.contains("SYSTEM_NOT_CONFIGURED"),
            "应指向未配置引导: {body}"
        );

        // 3) 引导写入（test:false 跳过试连——CI 无 SAP SDK）→ 落盘 + 热加载
        let req_body = serde_json::json!({
            "name": "a4h", "ashost": "vhcala4h", "sysnr": "00",
            "client": "001", "auth": {"basic": {"user": "dev", "passwd": "pw"}},
            "test": false,
        });
        let resp = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method(axum::http::Method::POST)
                    .uri("/api/setup/system")
                    .header("content-type", "application/json")
                    .header("host", "127.0.0.1:3000") // v0.20 安全门：无鉴权写入要求回环 Host
                    .body(axum::body::Body::from(req_body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        let v: serde_json::Value =
            serde_json::from_str(&body_string(resp.into_body()).await).unwrap();
        assert_eq!(v["saved"], true);
        assert_eq!(v["default"], true, "首个系统无条件成为默认");
        assert_eq!(v["connection"]["tested"], false);
        let written = std::fs::read_to_string(&toml_path).unwrap();
        assert!(written.contains("[systems.a4h]"), "配置应落盘: {written}");

        // 4) 系统清单确认热加载生效（无需重启）
        let resp = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/api/systems")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let v: serde_json::Value =
            serde_json::from_str(&body_string(resp.into_body()).await).unwrap();
        assert_eq!(v["count"], 1);
        assert_eq!(v["default"], "a4h");
        let _ = std::fs::remove_file(&toml_path);
    }

    #[tokio::test]
    async fn setup_rejects_bad_input_without_writing() {
        let dir = std::env::temp_dir().join(format!("sap-gw-setup-bad-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let toml_path = dir.join("systems.toml");
        let _ = std::fs::remove_file(&toml_path);
        let app = app(unconfigured_state(&toml_path));

        // 拼写错误的字段 → 422（deny_unknown_fields 拦截），不落盘
        let resp = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method(axum::http::Method::POST)
                    .uri("/api/setup/system")
                    .header("content-type", "application/json")
                    .header("host", "127.0.0.1:3000") // v0.20 安全门：无鉴权写入要求回环 Host
                    .body(axum::body::Body::from(
                        serde_json::json!({"name": "x", "ashost": "h", "sysnr": "00",
                                           "auth": {"basic": {"user": "u", "passwd": "p"}},
                                           "hostname_typo": "oops", "test": false})
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::UNPROCESSABLE_ENTITY);
        assert!(!toml_path.exists(), "非法输入不应写文件");

        // 缺连接目标 → 400 SETUP_PARAM_INVALID
        let resp = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method(axum::http::Method::POST)
                    .uri("/api/setup/system")
                    .header("content-type", "application/json")
                    .header("host", "127.0.0.1:3000") // v0.20 安全门：无鉴权写入要求回环 Host
                    .body(axum::body::Body::from(
                        serde_json::json!({"name": "x",
                                           "auth": {"basic": {"user": "u", "passwd": "p"}},
                                           "test": false})
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::BAD_REQUEST);
        let body = body_string(resp.into_body()).await;
        assert!(body.contains("SETUP_PARAM_INVALID"), "应报参数错误: {body}");
        assert!(!toml_path.exists(), "校验失败不应写文件");
    }

    #[tokio::test]
    async fn setup_page_serves_both_languages() {
        // /setup 引导页：公开、双语（?lang 切换），含交接文字模板与状态 JS。
        // 用 test_state（已配置）也不影响——页面是静态模板，状态由前端拉取。
        let app = app(test_state());
        for (uri, marker) in [
            ("/setup", "Configuration Console"),         // 默认英文
            ("/setup?lang=en", "Configuration Console"), // 显式英文
            ("/setup?lang=zh", "配置台"),                // 中文
        ] {
            let resp = app
                .clone()
                .oneshot(
                    axum::http::Request::builder()
                        .uri(uri)
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), axum::http::StatusCode::OK, "GET {uri}");
            let body = body_string(resp.into_body()).await;
            assert!(body.contains(marker), "{uri} 应含「{marker}」");
            // 交接文字模板：{{ORIGIN}} 占位由前端 JS 替换为实际地址
            assert!(
                body.contains("handoff-tpl") && body.contains("{{ORIGIN}}"),
                "{uri} 应含交接文字模板"
            );
        }
        // Accept-Language: zh → 中文
        let resp = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/setup")
                    .header("accept-language", "zh-CN,zh;q=0.9,en;q=0.8")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = body_string(resp.into_body()).await;
        assert!(body.contains("配置台"), "Accept-Language: zh 应出中文页");
    }

    // ====================================================================
    // v1.0.0 路由集成锁。真机核对教训（2026-12-23）：handler 单测全绿但
    // server.rs 漏 merge——9 个 v1 模块（compact_endpoints/complete/
    // cloud_readiness/refactor/logpoints/rapgen/users/traces/ui）全部
    // 404。本测试把 v1 全量路径过一遍真 app：任何请求命中 fallback
    // （body 含 ROUTE_NOT_FOUND）即失败。断言的是"路由已挂"而非业务
    // 结果——无 SAP/无网络下各 handler 的 4xx/5xx 都算通过。
    // ====================================================================
    #[tokio::test]
    async fn v1_routes_are_all_wired() {
        // cloud/check 走离线兜底（避免测试内出网；cloud 单测均为 fixture，不受影响）
        std::env::set_var("SAP_CLOUDIFICATION_OFFLINE", "1");
        let app = app(test_state());
        let cases: Vec<(axum::http::Method, &str)> = vec![
            // P0 能力探测
            (axum::http::Method::GET, "/api/caps"),
            // P1 quickfix / 豁免 / diff / 删除检查
            (axum::http::Method::POST, "/api/quickfixes/proposals"),
            (axum::http::Method::POST, "/api/quickfixes/apply"),
            (
                axum::http::Method::GET,
                "/api/atc/findings/atc:X,1,/exemption",
            ),
            (axum::http::Method::GET, "/api/cts/requests/A4HK900000/diff"),
            (
                axum::http::Method::GET,
                "/api/objects/prog/ZX/diff?from=0&to=1",
            ),
            (axum::http::Method::POST, "/api/objects/delete-check"),
            // P2 方法级 / 重构 / 补全
            (
                axum::http::Method::GET,
                "/api/objects/class/ZCL_X/methods/MAIN",
            ),
            (axum::http::Method::GET, "/api/objects/class/ZCL_X/includes"),
            (axum::http::Method::POST, "/api/refactoring"),
            (axum::http::Method::POST, "/api/abap/complete"),
            // P3 观察点 / 日志点
            (
                axum::http::Method::POST,
                "/api/debug/sessions/dbg-x/watchpoints",
            ),
            (axum::http::Method::GET, "/api/debug/logpoints"),
            // P4 Clean Core
            (axum::http::Method::POST, "/api/cloud/check"),
            // P6 SAT 追踪
            (axum::http::Method::GET, "/api/traces"),
            (axum::http::Method::GET, "/api/traces/requests"),
            (axum::http::Method::POST, "/api/traces/parameters"),
            // P7 权限 / UI / 审计
            (axum::http::Method::GET, "/api/users"),
            (axum::http::Method::GET, "/api/audit"),
            (axum::http::Method::GET, "/logs"),
            // P9 RAP 生成器 + 服务发布
            (axum::http::Method::GET, "/api/rap/generators"),
            (axum::http::Method::POST, "/api/rap/run"),
            (
                axum::http::Method::GET,
                "/api/objects/srvb/ZB_DETAILS/details",
            ),
            (axum::http::Method::POST, "/api/services/odatav2/publish"),
            (axum::http::Method::POST, "/api/services/odatav2/unpublish"),
            // P8 小端点补齐包
            (axum::http::Method::POST, "/api/objects/validate"),
            (axum::http::Method::GET, "/api/objects/inactive"),
            (
                axum::http::Method::GET,
                "/api/objects/prog/ZX/main-programs",
            ),
            (
                axum::http::Method::POST,
                "/api/objects/class/ZX/test-include",
            ),
            (
                axum::http::Method::GET,
                "/api/objects/prog/ZX/textelements/symbols",
            ),
            (
                axum::http::Method::POST,
                "/api/cts/requests/A4HK900000/objects",
            ),
            (
                axum::http::Method::GET,
                "/api/compare/source?object=prog:ZX&systems=a4h,a4h",
            ),
            // P5+P10 abapGit ADT 面
            (axum::http::Method::POST, "/api/repos/external-info"),
        ];
        for (method, path) in cases {
            let req = axum::http::Request::builder()
                .method(method.clone())
                .uri(path)
                .header("content-type", "application/json")
                .body(axum::body::Body::from("{}"))
                .unwrap();
            let resp =
                tokio::time::timeout(std::time::Duration::from_secs(10), app.clone().oneshot(req))
                    .await
                    .unwrap_or_else(|_| panic!("响应超时: {method} {path}"))
                    .unwrap();
            let status = resp.status();
            let body = body_string(resp.into_body()).await;
            assert!(
                !body.contains("ROUTE_NOT_FOUND"),
                "v1 路由漏挂: {method} {path} → {status} {body}"
            );
        }
    }
}
