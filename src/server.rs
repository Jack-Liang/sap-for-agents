//! axum HTTP 服务：路由、handler、共享状态。
//!
//! 共享状态是 `Arc<SystemRegistry>`（v0.16 多系统）：每系统一个
//! [`crate::systems::SystemHandle`]（连接池 + ADT 端点 + 元数据缓存）。
//! 无前缀路径路由到默认系统；`/api/s/{system}/...` 由 [`ScopeService`]
//! 改写后命中同一套路由（见 [`app`]）。
//! handler 内通过 `tokio::task::spawn_blocking` 把 FFI 执行丢到阻塞线程池，
//! 不同请求可拿到不同连接并行执行 SAP 调用；同时让非 Send 的裸指针类型
//! 只存在于阻塞闭包内，不跨 await 点，保证 future 干净 Send。

use crate::api::{
    direction_name, rfctype_name, DdicTypeResponse, FieldDef, FieldSemanticsResponse,
    FixedValueDto, FunctionDocResponse, FunctionInterface, FunctionParam, InvokeRequest,
    InvokeResponse, ParamDoc, ScalarValue, SearchFunctionEntry, SearchResponse,
};
use crate::connection::{get_field_infos, RfcConnection};
use crate::error::RfcError;
use crate::executor::execute_collect;
use crate::systems::{Sap, Scope, SystemHandle, SystemRegistry};
use axum::response::IntoResponse;
use axum::{routing::post, Json, Router};
use governor::{clock::DefaultClock, state::keyed::DefaultKeyedStateStore, Quota, RateLimiter};
use metrics::{counter, gauge, histogram};
use metrics_exporter_prometheus::{PrometheusBuilder, PrometheusHandle};
use std::net::IpAddr;
use std::num::NonZeroU32;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

/// 停机排空标志：置位后 `/ready` 一律 503 + `Retry-After`。
///
/// 为什么需要它：`with_graceful_shutdown` 一收到信号就**立即停止 accept**，
/// 调用方看到的是 `ECONNREFUSED`——比 503 难处理得多（多数 HTTP 客户端
/// 不走重试逻辑）。所以先置位本标志、监听继续服务一个窗口期，让上游负载
/// 均衡器/前端有时间摘流量并退避，窗口结束后才真正关监听。
static DRAINING: AtomicBool = AtomicBool::new(false);

/// 排空窗口秒数（`SAP_DRAIN_SECS`，默认 5；0 = 关闭排空，收到信号立刻停机）。
/// 用原子量而非 `AppConfig` 字段，是因为信号处理路径与 restart handler 都不持有配置。
static DRAIN_SECS: AtomicU64 = AtomicU64::new(5);

/// 标记进入排空态（`/ready` 转 503）。返回 `true` 表示本次是**首个**置位者。
///
/// 返回布尔值是为了在 `SAP_ROLE=both` 这类多处监听同一信号的场景下做 CAS，
/// 避免两处都走进排空窗口（第二个监听者看到 `false` 应直接返回）。
pub fn begin_drain() -> bool {
    !DRAINING.swap(true, Ordering::SeqCst)
}

/// 当前是否处于排空态。
pub fn is_draining() -> bool {
    DRAINING.load(Ordering::SeqCst)
}

/// 排空窗口秒数；0 表示禁用排空。
pub fn drain_secs() -> u64 {
    DRAIN_SECS.load(Ordering::SeqCst)
}

/// 由启动期配置写入排空窗口（`SAP_DRAIN_SECS`）。
pub fn set_drain_secs(secs: u64) {
    DRAIN_SECS.store(secs, Ordering::SeqCst);
}

/// 全局共享状态：多系统注册表（每系统含连接池 + ADT 端点 + 元数据缓存）
pub type SharedState = Arc<SystemRegistry>;

/// Prometheus 指标记录器句柄（启动期由 [`init_metrics`] 写入）。
static METRICS_HANDLE: OnceLock<PrometheusHandle> = OnceLock::new();

/// 启动期初始化 Prometheus 指标记录器（main 调一次）。之后 `counter!`/`gauge!`/`histogram!` 才生效。
pub fn init_metrics() {
    // 降级：指标安装失败不拖垮主服务（log warn + /metrics 返回空，不影响业务）
    match PrometheusBuilder::new().install_recorder() {
        Ok(handle) => {
            let _ = METRICS_HANDLE.set(handle);
        }
        Err(e) => tracing::warn!(
            error = %e,
            "Prometheus 指标记录器安装失败，/metrics 将返回空（不影响主功能）"
        ),
    }
}

/// 按 IP 限流器（由 [`init_rate_limiter`] 写入；`None` = 不限流）。
/// v0.20 起运行期可热改（PUT /api/settings）——RwLock 而非 OnceLock。
/// 中间件在读锁内完成 check 后立刻释放（锁内不 await）。
type IpLimiter = RateLimiter<IpAddr, DefaultKeyedStateStore<IpAddr>, DefaultClock>;
static RATE_LIMITER: std::sync::RwLock<Option<IpLimiter>> = std::sync::RwLock::new(None);

/// 设置限流：`rps=None` 或 0 → 不限流；≥1 → 按 IP 每秒 rps 个请求。
/// 启动期与运行期热改（settings）共用。
pub fn init_rate_limiter(rps: Option<u32>) {
    // NonZeroU32::new(r) 对 r=0 返 None（= 不启用），不会 panic
    let limiter =
        rps.and_then(|r| NonZeroU32::new(r).map(|n| RateLimiter::keyed(Quota::per_second(n))));
    *RATE_LIMITER.write().unwrap_or_else(|e| e.into_inner()) = limiter;
    // 限流阈值本身也存一份（/api/version 能力自描述用；None = 不限流）
    *RATE_LIMIT_RPS.write().unwrap_or_else(|e| e.into_inner()) = rps;
}

/// 已配置的限流阈值（未初始化 = None = 不限流）。供 /api/version 自描述。
pub(crate) fn rate_limit_rps() -> Option<u32> {
    *RATE_LIMIT_RPS.read().unwrap_or_else(|e| e.into_inner())
}

/// 限流阈值（由 [`init_rate_limiter`] 一并写入）。
static RATE_LIMIT_RPS: std::sync::RwLock<Option<u32>> = std::sync::RwLock::new(None);

/// 全局只读开关的**生效值**在 settings 热态（`PUT /api/settings` 即改即生效）。
///
/// 语义：拦截**网关自身编排的写端点**（`/api/objects` 的 PUT source / POST replace、
/// `/api/adt` 的非读方法），防误改。`syntax` 不落库、照常放行；`POST /api/rfc`
/// **不在拦截范围**——RFC 无法按函数名可靠区分读写，SAP 端授权才是真正的边界。
fn read_only_enabled() -> bool {
    crate::settings::current().read_only
}

/// 只读模式是否启用。pub(crate) 供 /api/version 能力自描述。
pub(crate) fn read_only_active() -> bool {
    read_only_enabled()
}

/// 运行档位（`SAP_MODE=runtime`）：消费方运行模式（v0.14）。
///
/// 语义：网关收缩为纯运行桥——只保留注册表读（消费方发现）、平坦调用
/// （`/api/invokes/**`）与公开页/探针；开发面全部 403 `RUNTIME_MODE`
/// （元数据探索、对象读写、ADT 代理、/api/rfc、MCP）。与 `read_only`
/// 的区别：read_only 是"不许改 SAP"（调用照常），runtime 是"只做交付
/// 端口的运行时"（Agent 的开发工具面整个收起来）。
static RUNTIME_MODE: OnceLock<bool> = OnceLock::new();

/// 启动期设置运行档位。
pub fn init_runtime_mode(enabled: bool) {
    let _ = RUNTIME_MODE.set(enabled);
}

/// 运行档位是否启用。pub(crate) 供 /api/version 能力自描述。
pub(crate) fn runtime_mode_active() -> bool {
    *RUNTIME_MODE.get().unwrap_or(&false)
}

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
fn is_read_only_blocked(method: &axum::http::Method, uri: &axum::http::Uri) -> bool {
    let path = uri.path();
    if path.starts_with("/api/adt/") {
        return crate::adt::is_write_method(method);
    }
    if path.starts_with("/api/objects/") {
        if *method == axum::http::Method::PUT || *method == axum::http::Method::DELETE {
            return true; // 全量写 source / 删除对象
        }
        // POST 分发 replace/syntax/create/activate/grep/publish：
        // replace、create、publish 与批量 activate 落库/改活动态要拦；
        // syntax 与 grep 只读不落库，放行
        if *method == axum::http::Method::POST {
            let last = path.rsplit('/').next();
            return matches!(
                last,
                Some("replace") | Some("create") | Some("activate") | Some("publish")
            );
        }
    }
    // 导入是整批写操作；唯一例外 dry_run=true（零写入预检，handler 内有
    // 二次校验兜底：dry_run 时绝不触碰写管线）
    if path.starts_with("/api/import/") && *method == axum::http::Method::POST {
        return !uri
            .query()
            .map(|q| {
                q.split('&')
                    .any(|kv| kv == "dry_run=true" || kv.starts_with("dry_run=true&"))
            })
            .unwrap_or(false);
    }
    // sapcli 借鉴批次（v0.21）：abap run 创建临时对象（随后删掉——但创建
    // 本身就是写，只读系统一个对象都不该生出来）；CTS create/release/delete
    // 是传输域写操作。aunit/atc/osql/search 是执行或只读，不拦（同 /api/rfc 哲学）。
    // 注：path 可能带作用域前缀（/api/s/{sys}/…），用后缀匹配两种形态。
    if *method == axum::http::Method::POST && path.ends_with("/abap/run") {
        return true;
    }
    if path.contains("/cts/") && *method != axum::http::Method::GET {
        return true;
    }
    // 调试面（v0.22）read_only 分级：观察类（listen/栈/变量读/步进）放行——只读
    // 系统也能排障；仅变量写拦（改值会改变真实执行走向）
    if *method == axum::http::Method::PUT
        && path.contains("/debug/sessions/")
        && path.contains("/variables/")
    {
        return true;
    }
    false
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

/// 构造超时错误（504 Gateway Timeout，body 走 ErrorResponse）。
fn timeout_error(timeout: Duration) -> RfcError {
    RfcError {
        code: -1,
        status: 504,
        message: format!("SAP 调用超时（{}s）", timeout.as_secs()),
        ..Default::default()
    }
}

/// ADT-only 系统（BTP/ABAP Cloud，无 RFC）的 RFC 入口守卫：在入口干净拒绝，
/// 而不是去连一个不存在的 RFC 端口再报 SYSTEM_UNREACHABLE（连接超时噪音）。
fn ensure_rfc_available(sys: &SystemHandle) -> Result<(), RfcError> {
    if sys.adt_only {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: format!(
                "系统 '{}' 是 ADT-only（BTP/ABAP Cloud，无 RFC）——RFC/BAPI/函数/表读取 \
                 不可用；该系统的 ADT 面用 /api/s/{}/adt/**（与 /api/adt/** 作用域形态同构）",
                sys.name, sys.name
            ),
            key: "RFC_NOT_AVAILABLE".into(),
        });
    }
    Ok(())
}

/// 用指定超时在阻塞线程池内执行 SAP 调用（目标系统由 `sys` 给出）。
///
/// `spawn_blocking` + `with_connection`（含自动重连）+ `tokio::time::timeout` 收敛到一处。
/// 超时返回 504。注意：超时后 `spawn_blocking` 线程无法取消，FFI 会跑到 SAP 响应才归还
/// 连接（NWRFC 固有限制，靠协议层超时兜底）。FFI 与连接池内部状态都被限制在阻塞闭包中，
/// 绝不跨 await 点，保证 future 干净 Send。
///
/// 附带 SYSID 登记：调用成功且该系统尚未登记过 SYSID 时，从连接属性读取并登记
/// （本地调用无 RFC 往返）。与其他系统冲突 → 隔离该系统（SDK 描述符缓存按 SYSID
/// 分区，同 SYSID 静默共享错误签名是硬伤，必须挡住）。
pub(crate) async fn run_blocking_with_timeout<F, R>(
    sys: Arc<SystemHandle>,
    timeout: Duration,
    f: F,
) -> Result<R, RfcError>
where
    F: FnMut(&RfcConnection) -> Result<R, RfcError> + Send + 'static,
    R: Send + 'static,
{
    sys.check_available()?;
    ensure_rfc_available(&sys)?;
    let pool = Arc::clone(&sys.pool);
    let hook_sys = Arc::clone(&sys);
    let mut f = f;
    let join = tokio::task::spawn_blocking(move || {
        pool.with_connection_opts(true, Some(timeout), |conn| {
            let r = f(conn);
            if r.is_ok() && hook_sys.sysid().is_none() {
                match conn.system_info() {
                    Ok(info) => {
                        if let Err(owner) = hook_sys.record_sysid(&info.sysid) {
                            tracing::error!(
                                system = %hook_sys.name,
                                conflict_with = %owner,
                                sysid = %info.sysid,
                                "SYSID 冲突，系统已隔离（SDK 描述符缓存按 SYSID 分区）"
                            );
                        }
                    }
                    Err(e) => {
                        tracing::debug!(
                            system = %hook_sys.name,
                            msg = %e.message,
                            "连接属性读取失败，SYSID 登记推迟到下次调用"
                        );
                    }
                }
            }
            r
        })
    });
    finish_blocking_join(join, timeout).await
}

/// spawn_blocking JoinHandle 收尾：到时返回 504。FFI 不可取消（NWRFC 固有
/// 限制），任务会在 SAP 真正响应后自行结束并归还连接——这里只负责及时返回，
/// 不等待；记告警以便运维监控慢调用堆积。
async fn finish_blocking_join<R: Send + 'static>(
    join: tokio::task::JoinHandle<Result<R, RfcError>>,
    timeout: Duration,
) -> Result<R, RfcError> {
    match tokio::time::timeout(timeout, join).await {
        Ok(inner) => inner.map_err(|e| RfcError {
            code: -1,
            message: format!("阻塞任务失败: {}", e),
            key: String::new(),
            ..Default::default()
        })?,
        Err(_elapsed) => {
            tracing::warn!(
                ?timeout,
                "SAP 调用超时，阻塞任务将在 SAP 响应后自行归还连接"
            );
            Err(timeout_error(timeout))
        }
    }
}

/// 用该系统默认超时执行（元数据查询等无需 per-request 超时的端点用这个）。
pub(crate) async fn run_blocking<F, R>(sys: Arc<SystemHandle>, f: F) -> Result<R, RfcError>
where
    F: FnMut(&RfcConnection) -> Result<R, RfcError> + Send + 'static,
    R: Send + 'static,
{
    let timeout = sys.effective_timeout();
    run_blocking_with_timeout(sys, timeout, f).await
}

/// [`run_blocking_with_timeout`] 的可配重试版：`retry_enabled` 透传给连接池——
/// 业务调用方（写 BAPI）传 false 防"响应丢失后双执行"（见 api.rs InvokeRequest.retry）。
pub(crate) async fn run_blocking_with_timeout_opts<F, R>(
    sys: Arc<SystemHandle>,
    timeout: Duration,
    retry_enabled: bool,
    f: F,
) -> Result<R, RfcError>
where
    F: FnMut(&RfcConnection) -> Result<R, RfcError> + Send + 'static,
    R: Send + 'static,
{
    sys.check_available()?;
    ensure_rfc_available(&sys)?;
    let pool = Arc::clone(&sys.pool);
    let hook_sys = Arc::clone(&sys);
    let mut f = f;
    let join = tokio::task::spawn_blocking(move || {
        // 阻塞任务在途数：SDK 无连接超时参数（头文件证实），"握手挂起"型调用
        // 无法从外面取消——堆积只能靠这个 gauge 暴露（tokio 阻塞池 512 线程
        // 耗尽 = 全部 RFC 工作冻结，含 /ready 与探测）
        gauge!("sap_blocking_tasks_current", "system" => hook_sys.name.clone()).increment(1);
        let r = pool.with_connection_opts(retry_enabled, Some(timeout), |conn| {
            let r = f(conn);
            if r.is_ok() && hook_sys.sysid().is_none() {
                match conn.system_info() {
                    Ok(info) => {
                        if let Err(owner) = hook_sys.record_sysid(&info.sysid) {
                            tracing::error!(
                                system = %hook_sys.name,
                                conflict_with = %owner,
                                sysid = %info.sysid,
                                "SYSID 冲突，系统已隔离（SDK 描述符缓存按 SYSID 分区）"
                            );
                        }
                    }
                    Err(e) => {
                        tracing::debug!(
                            system = %hook_sys.name,
                            msg = %e.message,
                            "连接属性读取失败，SYSID 登记推迟到下次调用"
                        );
                    }
                }
            }
            r
        });
        gauge!("sap_blocking_tasks_current", "system" => hook_sys.name.clone()).decrement(1);
        r
    });
    finish_blocking_join(join, timeout).await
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
        // 包级导入（abapGit 反序列化模型移植）：POST /api/import/package/{devclass}
        .merge(crate::import::router())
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
        // ABAP 对象写入编排（锁→写→解锁→激活一体；replace/syntax 见 dispatcher）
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
    Ok(Json(serde_json::json!({
        "status": "reloaded",
        "system": report.system,
        "connections_closed": report.connections_closed,
        "func_metadata_cleared": report.func_metadata_cleared,
        "type_metadata_cleared": report.type_metadata_cleared,
        "sdk_desc_removed": report.sdk_desc_removed,
        "sdk_type_removed": report.sdk_type_removed,
        "note": "连接池已换代 + SDK 描述符缓存已按名移除：新请求会重新拉取 RFC 签名；在途请求用旧连接跑完后丢弃。配置文件未重读。",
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
                // 连接状态（探测任务维护，60s 刷新）：connected=false 时看
                // connect_error——所有系统惰性连接，这里就是「异常说明」的出处
                "connected": s.connected(),
                "connect_error": s.connect_error(),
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
    let body = METRICS_HANDLE.get().map(|h| h.render()).unwrap_or_default();
    (
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        body,
    )
}

/// 限流中间件：按 IP 限制每秒请求数；超限返回 429（统一 JSON）。未配置则放行。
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
    let allowed = {
        let guard = RATE_LIMITER.read().unwrap_or_else(|e| e.into_inner());
        guard.as_ref().map(|limiter| limiter.check_key(&ip).is_ok())
    };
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
        return match sap.arc().adt.as_ref() {
            None => (
                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({
                    "status": "unavailable",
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
                        "code": e.code,
                        "message": e.message,
                    })),
                )
                    .into_response(),
                Err(_elapsed) => (
                    axum::http::StatusCode::SERVICE_UNAVAILABLE,
                    Json(serde_json::json!({
                        "status": "timeout",
                        "timeout_ms": READY_TIMEOUT.as_millis() as u64,
                    })),
                )
                    .into_response(),
            },
        };
    }

    let ping =
        tokio::time::timeout(READY_TIMEOUT, run_blocking(sap.arc(), |conn| conn.ping())).await;

    match ping {
        Ok(Ok(())) => (
            axum::http::StatusCode::OK,
            Json(serde_json::json!({ "status": "ready", "sap": "ok" })),
        ),
        Ok(Err(e)) => (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({
                "status": "unavailable",
                "code": e.code,
                "message": e.message,
            })),
        ),
        Err(_elapsed) => (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({
                "status": "timeout",
                "timeout_ms": READY_TIMEOUT.as_millis() as u64,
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
        include_str!("index.zh.html")
    } else {
        include_str!("index.html")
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
        include_str!("setup.zh.html")
    } else {
        include_str!("setup.html")
    };
    (
        [(axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8")],
        template,
    )
}
/// 审计用：把请求参数压缩成可读摘要（敏感值脱敏、长值截断、键排序稳定）。
fn summarize_params(req: &InvokeRequest) -> String {
    let mut parts: Vec<String> = Vec::new();
    if !req.inputs.is_empty() {
        let mut keys: Vec<&String> = req.inputs.keys().collect();
        keys.sort();
        let kvs: Vec<String> = keys
            .iter()
            .map(|k| format!("{}={}", k, mask_value(k, &req.inputs[*k])))
            .collect();
        parts.push(format!("inputs{{{}}}", kvs.join(", ")));
    }
    if !req.table_inputs.is_empty() {
        let mut keys: Vec<&String> = req.table_inputs.keys().collect();
        keys.sort();
        let tabs: Vec<String> = keys
            .iter()
            .map(|k| format!("{}[{}行]", k, req.table_inputs[*k].len()))
            .collect();
        parts.push(format!("tables{{{}}}", tabs.join(", ")));
    }
    if !req.struct_inputs.is_empty() {
        let mut keys: Vec<&String> = req.struct_inputs.keys().collect();
        keys.sort();
        let sts: Vec<String> = keys
            .iter()
            .map(|k| format!("{}{{{}}}", k, req.struct_inputs[*k].len()))
            .collect();
        parts.push(format!("structs{{{}}}", sts.join(", ")));
    }
    if parts.is_empty() {
        "(无参数)".into()
    } else {
        parts.join(" ")
    }
}

/// 脱敏 + 截断单个标量值（用于审计摘要）。敏感 key（密码/token 等）→ `***`，长值截断 80 字符。
///
/// 匹配规则是「大写后包含任一片段」，因此 SAP 常见的各种命名都能覆盖：
/// `IV_PASSWD` / `IV_PASSWORD` / `BAPIPWD`（BAPI_USER_* 的密码字段）/ `IV_PW` /
/// `API_TOKEN` / `CLIENT_SECRET` / `API_KEY`。新增片段时注意别误伤业务字段
/// （例如 `KEY` 已会命中 `KEYDATE`，属于可接受的宁可多遮）。
fn mask_value(key: &str, value: &ScalarValue) -> String {
    const SENSITIVE: &[&str] = &[
        "PASSWD",
        "PASSWORD",
        "PASSWORT",
        "PASS", // 各种密码写法（含德语）
        "PWD",
        "PW", // SAP BAPI 系（BAPIPWD）与简写（IV_PW）
        "SECRET",
        "TOKEN",
        "CREDENTIAL",
        "KEY",
    ];
    let upper = key.to_uppercase();
    if SENSITIVE.iter().any(|s| upper.contains(s)) {
        return "***".into();
    }
    let s = value.clone().into_chars();
    const MAX: usize = 80;
    if s.chars().count() > MAX {
        format!("{}…", s.chars().take(MAX).collect::<String>())
    } else {
        s
    }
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

// ========================================================================
// 调用审计环形缓冲（v0.14）：最近 N 次调用的可查询记录
// ========================================================================

/// 环形缓冲容量（覆盖排障场景足够；更久的历史走 tracing 日志/采集系统）。
const AUDIT_RING_CAPACITY: usize = 500;

/// 一条审计记录。
#[derive(Debug, Clone, serde::Serialize)]
pub struct AuditRecord {
    /// RFC3339 UTC
    pub at: String,
    /// 调用来源端点（rfc / functions-invoke / mcp / invokes-alias）
    pub via: &'static str,
    /// 注册表别名（仅平坦调用携带；其余 null）
    pub alias: Option<String>,
    /// SAP 函数名
    pub func: String,
    /// 成功与否（HTTP 层面）
    pub ok: bool,
    /// 失败时的 HTTP 状态码（成功为 200）
    pub status: u16,
    /// 耗时毫秒
    pub ms: u64,
    /// 调用方 IP
    pub ip: String,
}

static AUDIT_RING: OnceLock<std::sync::Mutex<std::collections::VecDeque<AuditRecord>>> =
    OnceLock::new();

fn audit_ring() -> &'static std::sync::Mutex<std::collections::VecDeque<AuditRecord>> {
    AUDIT_RING.get_or_init(|| std::sync::Mutex::new(std::collections::VecDeque::new()))
}

/// 记一条审计（环形容量裁剪；锁毒化时丢弃该条——审计绝不能拖垮调用）。
fn record_audit(rec: AuditRecord) {
    if let Ok(mut ring) = audit_ring().lock() {
        if ring.len() >= AUDIT_RING_CAPACITY {
            ring.pop_front();
        }
        ring.push_back(rec);
    }
}

/// 读审计快照（最新在前）。
pub(crate) fn audit_snapshot() -> Vec<AuditRecord> {
    match audit_ring().lock() {
        Ok(ring) => ring.iter().rev().cloned().collect(),
        Err(_) => Vec::new(),
    }
}

/// /api/rfc 与 /api/functions/{name}/invoke 的共享执行段：
/// 超时控制 → 连接池执行 → 指标采样 → 审计日志 + 审计环形缓冲。
/// 目标系统由 `sys` 给出（作用域或默认系统）。
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_invoke_and_log(
    sys: Arc<SystemHandle>,
    caller_ip: String,
    req: InvokeRequest,
    via: &'static str,
    alias: Option<String>,
) -> Result<Json<InvokeResponse>, RfcError> {
    let started = std::time::Instant::now();
    let func_name = req.func_name.clone();
    let params = summarize_params(&req);
    let system_name = sys.name.clone();
    let pool_stats = sys.pool.stats(); // 采样当前池状态（pool 即将 move 进闭包）

    // per-request 超时：调用方可对慢接口自主放宽；不传/传 0 → 用该系统默认。
    // clamp 到 [1, MAX_TIMEOUT_SECS]，防止恶意传天文数字超时长期占用连接/阻塞线程。
    const MAX_TIMEOUT_SECS: u64 = 1800; // 30 分钟上限
    let timeout = req
        .timeout_secs
        .filter(|&s| s >= 1)
        .map(|s| Duration::from_secs(s.min(MAX_TIMEOUT_SECS)))
        .unwrap_or_else(|| sys.effective_timeout());
    // 通过 with_connection 执行：遇通信类错误自动丢弃并新建连接重试；
    // 调用方可传 retry:false 关闭（写 BAPI 防响应丢失双执行）。
    // 元数据解析（resolve_meta）用该系统自己的缓存实例。
    let retry_enabled = req.retry.unwrap_or(true);
    let exec_sys = Arc::clone(&sys);
    let result = run_blocking_with_timeout_opts(sys, timeout, retry_enabled, move |conn| {
        execute_collect(&exec_sys, conn, &req)
    })
    .await;
    let elapsed_ms = started.elapsed().as_millis() as u64;

    // 指标：池状态 gauge（每次调用采样，按系统分维）+ 调用计数/耗时（按 函数×结果 分维）
    gauge!("pool_idle", "system" => system_name.clone()).set(pool_stats.idle as f64);
    gauge!("pool_total", "system" => system_name.clone()).set(pool_stats.total as f64);
    gauge!("pool_max", "system" => system_name.clone()).set(pool_stats.max as f64);

    // 审计日志 + 指标：成功 info / 失败 warn（失败 = 告警信号）
    let audit_via = via;
    let audit_alias = alias;
    match result {
        Ok(resp) => {
            record_audit(AuditRecord {
                at: crate::registry::now_iso8601_public(),
                via: audit_via,
                alias: audit_alias,
                func: func_name.clone(),
                ok: true,
                status: 200,
                ms: elapsed_ms,
                ip: caller_ip.clone(),
            });
            counter!("rfc_calls_total", "func" => func_name.clone(), "result" => "ok").increment(1);
            histogram!("rfc_call_duration_ms", "func" => func_name.clone())
                .record(elapsed_ms as f64);
            tracing::info!(
                func = %func_name,
                caller_ip = %caller_ip,
                elapsed_ms,
                params = %params,
                "RFC 调用成功"
            );
            Ok(Json(resp))
        }
        Err(mut e) => {
            // 「字段不存在」类错误附加签名漂移提示：SDK 描述符缓存按 SYSID
            // 进程级持有（与连接无关），签名在 SAP 端变过（SE37 直改；经本
            // 网关的写入已自动移除缓存条目，一般走不到这里）时，设/读新参数
            // 都会报这个错——给出路标而不是让调用方对着裸 SDK 错误猜。
            if e.key == "RFC_INVALID_PARAMETER" && e.message.contains("not found") {
                e.message.push_str(&format!(
                    "（若 {} 的签名近期在 SAP 端变更过：POST /api/admin/reload 重读签名即可，\
                     无需重启进程——多系统用 /api/s/{{system}}/admin/reload；为确定性起见可带 \
                     {{\"func_names\":[\"{}\"]}} 点名移除旧缓存；实时接口见 GET /api/functions/{}）",
                    func_name, func_name, func_name
                ));
            }
            record_audit(AuditRecord {
                at: crate::registry::now_iso8601_public(),
                via: audit_via,
                alias: audit_alias,
                func: func_name.clone(),
                ok: false,
                status: e.status,
                ms: elapsed_ms,
                ip: caller_ip.clone(),
            });
            counter!("rfc_calls_total", "func" => func_name.clone(), "result" => "err")
                .increment(1);
            histogram!("rfc_call_duration_ms", "func" => func_name.clone())
                .record(elapsed_ms as f64);
            tracing::warn!(
                func = %func_name,
                caller_ip = %caller_ip,
                elapsed_ms,
                params = %params,
                status = e.status,
                code = e.code,
                key = %e.key,
                message = %e.message,
                "RFC 调用失败"
            );
            Err(e)
        }
    }
}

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

async fn openapi_dynamic_handler(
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
fn default_lang() -> String {
    crate::settings::current().lang.clone()
}

/// 把 ParamInfo 转成 FieldDef，STRUCTURE/TABLE 类型递归展开子字段（深度上限由 get_field_infos 的句柄链决定）。
fn param_info_to_field_def(p: &crate::connection::ParamInfo) -> Result<FieldDef, RfcError> {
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
async fn function_route_dispatcher(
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

/// ⑮ GET /api/functions/:name/where-used —— 查函数被谁使用（环境/使用索引）。
///
/// 基于 REPOSITORY_ENVIRONMENT_SET_RFC；结果依赖 SAP 端使用索引（WBCROSSGT）。
/// 索引未建立的系统（ABAP Cloud Trial 等）返回空列表并附 note 说明——不是错误。
async fn function_where_used_handler(
    sap: Sap,
    axum::extract::Path(name): axum::extract::Path<String>,
    axum::extract::Query(q): axum::extract::Query<LangQuery>,
) -> Result<Json<serde_json::Value>, RfcError> {
    crate::api::validate_func_name(&name)?;
    let max = q.max.unwrap_or(200).min(2000);
    let resp_name = name.clone();
    let wu_sys = sap.arc();
    let usages = run_blocking(Arc::clone(&wu_sys), move |conn| {
        crate::discovery::read_where_used(&wu_sys.meta, conn, &name, max)
    })
    .await?;
    let mut body = serde_json::json!({
        "name": resp_name,
        "count": usages.len(),
        "usages": usages,
    });
    if usages.is_empty() {
        body["note"] = serde_json::json!(
            "No usages found. Either truly unused, or the SAP usage index (WBCROSSGT) is not built on this system — common on ABAP trial/cloud systems; on-prem systems with SE80/SE37 where-used working will return real rows."
        );
    }
    Ok(Json(body))
}

/// ① GET /api/functions/:name —— 查函数完整接口（参数/类型/方向/嵌套字段）
async fn function_interface_handler(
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
fn collect_function_params_sdk(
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
fn param_info_to_function_param(p: &crate::connection::ParamInfo) -> FunctionParam {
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
fn merge_interface(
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
fn append_note(description: &mut String, note: &str) {
    if description.is_empty() {
        *description = note.to_string();
    } else {
        description.push_str(" · ");
        description.push_str(note);
    }
}

/// ABAP 内建类型字面量（FII 的 TYP/DBFIELD 列）→ 展示用的 (类型名, 字符长度)。
/// 仅覆盖 RFC 接口里能出现的具体内建类型；数据元素名（FLAG、BAPI*...）不在此列。
fn abap_builtin_type(lit: &str) -> Option<(&'static str, usize)> {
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
fn fresh_param(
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
async fn search_functions_handler(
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
async fn ddic_type_handler(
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
struct LangQuery {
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
async fn ddic_field_handler(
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
async fn function_source_handler(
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
async fn program_source_handler(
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
struct TableReadRequest {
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
async fn table_read_handler(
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
struct DumpsQuery {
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
fn validate_dump_stamp(s: &str) -> Result<(), RfcError> {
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
async fn dumps_list_handler(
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
async fn dumps_grouped_handler(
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
async fn dump_detail_handler(
    sap: Sap,
    axum::extract::Path(key): axum::extract::Path<String>,
) -> Result<Json<crate::dumps::DumpDetail>, RfcError> {
    let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
    let key = key.strip_suffix("/detail").unwrap_or(&key);
    let detail = crate::dumps::fetch_detail(adt, key).await?;
    Ok(Json(detail))
}

// ========================================================================
// ABAP 对象写入（/api/objects/**，端点 ⑫~⑭）
// ========================================================================

/// 解析 `/api/objects/{type}/{name...}/{action}` 通配路径。
/// name 可含 `/`（命名空间对象，如 `/UI5/CL_X`）；action 取最后一段。
/// `action_optional` 为 true 时（DELETE 语义）允许无 action 段：全部视为对象名。
fn split_object_path_opts(
    path: &str,
    action_optional: bool,
) -> Result<(crate::objects::ObjectType, String, &'static str), RfcError> {
    let bad = |msg: &str| RfcError {
        code: -1,
        status: 400,
        message: format!("对象路径非法（{}）: {}", msg, path),
        key: "OBJECT_PATH_INVALID".into(),
    };
    let (type_seg, rest) = path.split_once('/').ok_or_else(|| bad("缺少类型段"))?;
    let obj_type = crate::objects::ObjectType::parse(type_seg)
        .ok_or_else(|| bad("类型须为 prog/incl/class/intf/func/fugr/cds/tabl/stru/package"))?;
    // action_optional（DELETE 语义）：整个 rest 都是对象名；误带的 action 尾段剥掉
    let (name, action) = if action_optional {
        let name = match rest.rsplit_once('/') {
            Some((n, "source" | "replace" | "syntax" | "create" | "delete")) => n,
            _ => rest,
        };
        (name, "")
    } else {
        let (n, a) = rest.rsplit_once('/').ok_or_else(|| bad("缺少动作段"))?;
        let act = match a {
            "source" => "source",
            "meta" => "meta",
            "replace" => "replace",
            "syntax" => "syntax",
            "create" => "create",
            "messages" => "messages",
            "publish" => "publish",
            _ => return Err(bad("动作须为 source/meta/replace/syntax/create/messages/publish")),
        };
        (n, act)
    };
    if name.is_empty() || name.len() > 60 {
        return Err(bad("对象名为空/超长"));
    }
    // 允许整体以 / 开头（命名空间），但不允许内部空段（/UI5//X）
    let has_empty_inner = name
        .strip_prefix('/')
        .map(|r| r.split('/').any(|s| s.is_empty()))
        .unwrap_or_else(|| name.split('/').any(|s| s.is_empty()));
    if name.is_empty() || has_empty_inner {
        return Err(bad("对象名含空段"));
    }
    if name.chars().any(|c| c.is_control()) || name.contains("..") {
        return Err(bad("对象名含控制字符或 .."));
    }
    Ok((obj_type, name.to_string(), action))
}
/// 解析带动作段的路径（GET/PUT/POST 共用）。
fn split_object_path(
    path: &str,
) -> Result<(crate::objects::ObjectType, String, &'static str), RfcError> {
    split_object_path_opts(path, false)
}

/// 对象名宽松校验（类/程序名长于 FM 名上限，不走 validate_func_name）。
pub(crate) fn validate_object_name(name: &str) -> Result<(), RfcError> {
    if name.is_empty() || name.len() > 60 {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: format!("对象名为空或超过 60 字符: {}", name),
            key: "OBJECT_NAME_INVALID".into(),
        });
    }
    Ok(())
}

/// 函数对象的组名解析：显式给出优先，否则经 RFC_FUNCTION_SEARCH 反解。
pub(crate) async fn resolve_group_if_needed(
    sys: &Arc<SystemHandle>,
    obj_type: crate::objects::ObjectType,
    name: &str,
    group_hint: Option<String>,
) -> Result<String, RfcError> {
    use crate::objects::ObjectType;
    if obj_type != ObjectType::Function {
        return Ok(String::new());
    }
    if let Some(g) = group_hint.filter(|g| !g.trim().is_empty()) {
        return Ok(g.trim().to_uppercase());
    }
    let lookup = name.to_string();
    let rg_sys = Arc::clone(sys);
    run_blocking(Arc::clone(sys), move |conn| {
        crate::discovery::resolve_function_group(&rg_sys.meta, conn, &lookup)
    })
    .await
}

/// PUT /api/objects/{type}/{name}/source 的请求体。
#[derive(serde::Deserialize)]
struct ObjectWriteBody {
    /// 全量源码（必填）
    source: String,
    /// 传输请求号（可选；未给时复用对象已绑定的请求）
    #[serde(default)]
    transport: Option<String>,
    /// 写后是否激活（默认 true）
    #[serde(default = "default_true")]
    activate: bool,
    /// 函数对象的组名（可选，缺省自动反解）
    #[serde(default)]
    group: Option<String>,
    /// 对象不存在时自动创建壳再写（默认 false）。丝滑写入的推荐方式：
    /// 新对象首次写入带上 create:true + description。
    #[serde(default)]
    create: Option<bool>,
    /// 自动创建时的对象描述（title；create:true 时必填）
    #[serde(default)]
    description: Option<String>,
    /// 自动创建时的开发包（默认 $TMP；package 类型时为父包）
    #[serde(default)]
    devclass: Option<String>,
    /// 函数模块写后设为 remote-enabled（processingType=rfc；仅 func）
    #[serde(default)]
    rfc_enabled: Option<bool>,
    /// 接口文档（Markdown，仅 func）：随代码存入注册表条目、流入 OpenAPI 目录
    #[serde(default)]
    doc: Option<String>,
    /// 源码资源变体（仅 class）：`"testclasses"` = 本地测试类包含
    /// （PUT oo/classes/{名}/includes/testclasses），缺省 = source/main
    #[serde(default)]
    include: Option<String>,
    /// 当源码与当前版本完全一致时，强制追加注释标记并写入以触发 SAP 重新生成 load（默认 false）
    #[serde(default)]
    force_regen: bool,
    /// 写后回读 `?version=active` 源码核对活动版是否与写入内容一致（默认 false）
    #[serde(default)]
    verify: bool,
}

fn default_true() -> bool {
    true
}

/// ⑫ `PUT /api/objects/{type}/{name}/source` 或 `PUT /api/objects/msag/{name}/messages`。
/// 网关内编排「锁 → PUT → 解锁 → 激活」，lockHandle 不出请求；
/// 激活失败是逻辑结果（HTTP 200 + activation.messages），不是传输错误。
async fn object_write_handler(
    sap: Sap,
    axum::extract::Path(path): axum::extract::Path<String>,
    req: Result<Json<serde_json::Value>, axum::extract::rejection::JsonRejection>,
) -> Result<Json<serde_json::Value>, RfcError> {
    let (obj_type, name, action) = split_object_path(&path)?;
    validate_object_name(&name)?;
    let Json(raw) = req.map_err(|r| RfcError {
        code: -1,
        status: r.status().as_u16(),
        message: r.body_text(),
        key: "JSON_INVALID".into(),
    })?;
    if action == "messages" {
        if obj_type != crate::objects::ObjectType::Msag {
            return Err(RfcError {
                code: -1,
                status: 400,
                message: "/messages 仅支持 msag（消息类）".into(),
                key: "METHOD_ACTION_MISMATCH".into(),
            });
        }
        #[derive(serde::Deserialize)]
        struct MsagWriteBody {
            messages: Vec<crate::objects::MessageEntry>,
            #[serde(default)]
            description: Option<String>,
            #[serde(default)]
            transport: Option<String>,
        }
        let body: MsagWriteBody = serde_json::from_value(raw).map_err(|e| RfcError {
            code: -1,
            status: 400,
            message: format!("messages 字段非法（需为 [{{number, text, self_explanatory?}}]）: {e}"),
            key: "JSON_INVALID".into(),
        })?;
        let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
        let out = crate::objects::write_message_class(
            adt,
            &name,
            &body.messages,
            body.description.as_deref(),
            body.transport.as_deref(),
        )
        .await?;
        return Ok(Json(out));
    }
    if action != "source" {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: format!("PUT 仅支持 /source 与 msag 的 /messages；/{} 请用 POST", action),
            key: "METHOD_ACTION_MISMATCH".into(),
        });
    }
    let body: ObjectWriteBody = serde_json::from_value(raw).map_err(|e| RfcError {
        code: -1,
        status: 400,
        message: format!("请求体字段非法（source 必填）: {e}"),
        key: "JSON_INVALID".into(),
    })?;
    if body.source.trim().is_empty() {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: "source 不能为空".into(),
            key: "SOURCE_EMPTY".into(),
        });
    }
    let sys = sap.arc();
    let group = resolve_group_if_needed(&sys, obj_type, &name, body.group.clone()).await?;
    let rfc = body.rfc_enabled.unwrap_or(false);
    let mut source_to_write = body.source.clone();

    // P0-3：no-op PUT 检测（仅常规主源码写入且非 rfc_enabled 切换时检查）
    if body.include.is_none() && !rfc {
        if let Some(adt) = sys.adt.as_ref() {
            if let Ok(current) =
                crate::objects::read_current_source(adt, obj_type, &name, &group).await
            {
                if crate::objects::sources_equivalent(&current, &source_to_write) {
                    if !body.force_regen {
                        return Ok(Json(serde_json::json!({
                            "type": obj_type.api_name(),
                            "name": name.trim().to_uppercase(),
                            "written": false,
                            "noop": true,
                            "hint": "源码与当前版本完全一致，已跳过无意义 PUT（SAP 对相同源码不会重新生成 load）；若需强制重新生成，请传 force_regen: true"
                        })));
                    }
                    source_to_write =
                        crate::objects::inject_regen_marker(&source_to_write, obj_type);
                }
            }
        }
    }

    let outcome = match crate::objects::write_object_source_in(
        &sys,
        obj_type,
        &name,
        &group,
        &source_to_write,
        body.transport.as_deref(),
        body.activate,
        rfc,
        body.doc.as_deref(),
        body.include.as_deref(),
    )
    .await
    {
        Ok(o) => o,
        Err(e) if body.create.unwrap_or(false) && crate::objects::is_object_not_exist(&e) => {
            // 对象不存在且允许创建：建壳后重试一次写入
            let spec = crate::objects::CreateSpec {
                description: body.description.clone().unwrap_or_default(),
                devclass: body.devclass.clone().unwrap_or_default(),
                transport: body.transport.clone(),
                software_component: None,
            };
            crate::objects::create_object(&sys, obj_type, &name, &group, &spec).await?;
            crate::objects::write_object_source_in(
                &sys,
                obj_type,
                &name,
                &group,
                &source_to_write,
                body.transport.as_deref(),
                body.activate,
                rfc,
                body.doc.as_deref(),
                body.include.as_deref(),
            )
            .await?
        }
        Err(e) => return Err(e),
    };
    crate::objects::drain_pool_after_write(&sys, obj_type);
    let mut val = serde_json::to_value(outcome).unwrap_or_default();
    if body.verify && body.include.is_none() {
        if let Some(adt) = sys.adt.as_ref() {
            let v = crate::objects::verify_active_source(
                adt,
                obj_type,
                &name,
                &group,
                &source_to_write,
            )
            .await;
            if let Some(obj) = val.as_object_mut() {
                obj.insert("verified".to_string(), v);
            }
        }
    }
    Ok(Json(val))
}

/// 解析 GET /api/objects/{type}/{name}/{action}[/{sub}]：
/// 支持 `source` / `meta` / `where-used` / `outline` / `hierarchy` / `versions`
/// 以及两段式 `versions/{id}`（兼容带 `/NS/` 命名空间的对象名）。
fn split_object_get_path(
    path: &str,
) -> Result<(crate::objects::ObjectType, String, &'static str, Option<String>), RfcError> {
    let bad = |msg: &str| RfcError {
        code: -1,
        status: 400,
        message: format!("对象路径格式错误（期望 {{type}}/{{name}}/{{action}}）: {msg}"),
        key: "OBJECT_PATH_INVALID".into(),
    };
    let (type_seg, rest) = path.split_once('/').ok_or_else(|| bad("缺少类型段"))?;
    let obj_type = crate::objects::ObjectType::parse(type_seg)
        .ok_or_else(|| bad("类型须为 prog/incl/class/intf/func/fugr/cds/tabl/stru/package"))?;

    let (name, action, sub) = if let Some((prefix, last)) = rest.rsplit_once('/') {
        match last {
            "source" => (prefix, "source", None),
            "meta" => (prefix, "meta", None),
            "where-used" => (prefix, "where-used", None),
            "outline" => (prefix, "outline", None),
            "hierarchy" => (prefix, "hierarchy", None),
            "context" => (prefix, "context", None),
            "messages" => (prefix, "messages", None),
            "versions" => (prefix, "versions", None),
            ver_id => {
                // 两段式 versions/{id}：剥离倒数第二段 "versions"
                if let Some((obj_name, "versions")) = prefix.rsplit_once('/') {
                    if ver_id.is_empty() || ver_id.contains("..") || ver_id.chars().any(|c| c.is_control()) {
                        return Err(bad("版本号非法"));
                    }
                    (obj_name, "version_source", Some(ver_id.to_string()))
                } else {
                    return Err(bad(
                        "GET 动作须为 source/meta/where-used/outline/hierarchy/versions[/id]",
                    ));
                }
            }
        }
    } else {
        return Err(bad("缺少动作段"));
    };

    if name.is_empty() || name.len() > 60 {
        return Err(bad("对象名为空/超长"));
    }
    let has_empty_inner = name
        .strip_prefix('/')
        .map(|r| r.split('/').any(|s| s.is_empty()))
        .unwrap_or_else(|| name.split('/').any(|s| s.is_empty()));
    if name.is_empty() || has_empty_inner {
        return Err(bad("对象名含空段"));
    }
    if name.chars().any(|c| c.is_control()) || name.contains("..") {
        return Err(bad("对象名含控制字符或 .."));
    }
    Ok((obj_type, name.to_string(), action, sub))
}

/// GET /api/objects/{type}/{name}/{action}[/{id}] —— 只读动词统一分发：
/// - `/source`      —— 读对象源码（ADT 通道，原文大小写）
/// - `/meta`        —— 存在性/锁/active/changed_by 一次往返
/// - `/where-used`  —— 全对象 Where-Used（ADT usageReferences 两步 POST）
/// - `/outline`     —— 对象结构大纲（objectstructure 嵌套树 + 行号）
/// - `/hierarchy`   —— 类/接口继承树（supertypes/subtypes）
/// - `/versions`    —— 源码版本历史列表
/// - `/versions/{id}` —— 读取指定历史版本源码
async fn object_get_handler(
    sap: Sap,
    axum::extract::Path(path): axum::extract::Path<String>,
    axum::extract::Query(q): axum::extract::Query<ObjectMetaQuery>,
) -> Result<Json<serde_json::Value>, RfcError> {
    let (obj_type, name, action, sub) = split_object_get_path(&path)?;
    validate_object_name(&name)?;
    match action {
        // 元数据动词：存在性/锁/active/changed_by 一次往返（package 也开放）
        "meta" => {
            let v = crate::export::read_object_meta(sap.arc(), obj_type, &name, q.group).await?;
            Ok(Json(v))
        }
        "source" => {
            if !obj_type.has_source() {
                return Err(RfcError {
                    code: -1,
                    status: 400,
                    message: "该对象类型无源码资源（package 只有元数据）".into(),
                    key: "NO_SOURCE_RESOURCE".into(),
                });
            }
            let sys = sap.arc();
            let group = resolve_group_if_needed(&sys, obj_type, &name, q.group).await?;
            let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
            let source = crate::objects::read_current_source(adt, obj_type, &name, &group).await?;
            Ok(Json(serde_json::json!({
                "type": obj_type.api_name(),
                "name": name.trim().to_uppercase(),
                "group": (obj_type.needs_group() && !group.is_empty()).then(|| group.to_uppercase()),
                "count": source.split('\n').count(),
                "lines": source.split('\n').map(str::to_string).collect::<Vec<_>>(),
                "source": source,
                "source_via": "adt",
            })))
        }
        "where-used" => {
            let sys = sap.arc();
            let group = resolve_group_if_needed(&sys, obj_type, &name, q.group).await?;
            let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
            let v = crate::navigate::object_where_used(adt, obj_type, &name, &group, q.max).await?;
            Ok(Json(v))
        }
        "outline" => {
            let sys = sap.arc();
            let group = resolve_group_if_needed(&sys, obj_type, &name, q.group).await?;
            let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
            let v = crate::navigate::object_outline(
                adt,
                obj_type,
                &name,
                &group,
                q.version.as_deref(),
            )
            .await?;
            Ok(Json(v))
        }
        "hierarchy" => {
            let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
            let v = crate::navigate::object_hierarchy(
                adt,
                obj_type,
                &name,
                q.direction.as_deref(),
            )
            .await?;
            Ok(Json(v))
        }
        "context" => {
            let sys = sap.arc();
            let group = resolve_group_if_needed(&sys, obj_type, &name, q.group).await?;
            let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
            let v = crate::navigate::object_context(
                adt,
                obj_type,
                &name,
                &group,
                q.max_deps,
                q.include_standard.unwrap_or(false),
            )
            .await?;
            Ok(Json(v))
        }
        "messages" => {
            if obj_type != crate::objects::ObjectType::Msag {
                return Err(RfcError {
                    code: -1,
                    status: 400,
                    message: "/messages 仅支持 msag（消息类）".into(),
                    key: "METHOD_ACTION_MISMATCH".into(),
                });
            }
            let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
            let v = crate::objects::read_message_class(adt, &name).await?;
            Ok(Json(v))
        }
        "versions" => {
            let sys = sap.arc();
            let group = resolve_group_if_needed(&sys, obj_type, &name, q.group).await?;
            let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
            let v = crate::navigate::object_versions_list(
                adt,
                obj_type,
                &name,
                &group,
                q.include.as_deref(),
            )
            .await?;
            Ok(Json(v))
        }
        "version_source" => {
            let ver_id = sub.as_deref().unwrap_or("");
            let sys = sap.arc();
            let group = resolve_group_if_needed(&sys, obj_type, &name, q.group).await?;
            let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
            let v = crate::navigate::object_version_source(
                adt,
                obj_type,
                &name,
                &group,
                ver_id,
                q.include.as_deref(),
            )
            .await?;
            Ok(Json(v))
        }
        _ => Err(RfcError {
            code: -1,
            status: 400,
            message: "GET 仅支持 /source /meta /where-used /outline /hierarchy /versions[/{id}]"
                .into(),
            key: "METHOD_ACTION_MISMATCH".into(),
        }),
    }
}

/// GET /api/objects/{type}/{name}/... 的查询参数。
#[derive(serde::Deserialize, Default)]
struct ObjectMetaQuery {
    /// func 的组名提示（缺省自动反解）
    #[serde(default)]
    group: Option<String>,
    /// /where-used 条数上限（默认 200，上限 2000）
    #[serde(default)]
    max: Option<usize>,
    /// /outline 版本：active(默认) | inactive
    #[serde(default)]
    version: Option<String>,
    /// /hierarchy 方向：both(默认) | supertypes | subtypes
    #[serde(default)]
    direction: Option<String>,
    /// /versions 类的 include 选择：main(默认) | definitions | implementations | testclasses | macros
    #[serde(default)]
    include: Option<String>,
    /// /context 最多拉取依赖数（默认 12，上限 30）
    #[serde(default)]
    max_deps: Option<usize>,
    /// /context 是否包含标准对象（CL_/IF_/CX_/BAPI*，默认 false 只聚焦 Z*/Y*）
    #[serde(default)]
    include_standard: Option<bool>,
}

/// DELETE /api/objects/{type}/{name}[?group=&transport=] —— 删除对象。
/// 锁 → DELETE → 弃会话（删除消耗锁柄）；函数组删除连带其函数模块。
async fn object_delete_handler(
    sap: Sap,
    axum::extract::Path(path): axum::extract::Path<String>,
    axum::extract::Query(q): axum::extract::Query<ObjectDeleteQuery>,
) -> Result<Json<serde_json::Value>, RfcError> {
    // 特判 DELETE /api/objects/srvb/{name}/publish —— 取消发布 Service Binding（不删除对象本身）
    if let Ok((crate::objects::ObjectType::Srvb, srvb_name, "publish")) = split_object_path(&path) {
        validate_object_name(&srvb_name)?;
        let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
        let out = crate::objects::publish_service_binding(adt, &srvb_name, false).await?;
        return Ok(Json(out));
    }
    let (obj_type, name, _action) = split_object_path_opts(&path, true)?;
    validate_object_name(&name)?;
    let sys = sap.arc();
    let group = resolve_group_if_needed(&sys, obj_type, &name, q.group).await?;
    let outcome =
        crate::objects::delete_object(&sys, obj_type, &name, &group, q.transport.as_deref())
            .await?;
    crate::objects::drain_pool_after_write(&sys, obj_type);
    Ok(Json(serde_json::to_value(outcome).unwrap_or_default()))
}

/// DELETE /api/objects/** 的查询参数。
#[derive(serde::Deserialize)]
struct ObjectDeleteQuery {
    #[serde(default)]
    group: Option<String>,
    #[serde(default)]
    transport: Option<String>,
}

/// POST /api/objects/{type}/{name}/replace、/syntax、/create、/publish 的分发。
async fn object_post_handler(
    sap: Sap,
    axum::extract::Path(path): axum::extract::Path<String>,
    body_bytes: axum::body::Bytes,
) -> Result<Json<serde_json::Value>, RfcError> {
    let (obj_type, name, action) = split_object_path(&path)?;
    validate_object_name(&name)?;
    if action == "publish" {
        if obj_type != crate::objects::ObjectType::Srvb {
            return Err(RfcError {
                code: -1,
                status: 400,
                message: "/publish 仅支持 srvb（RAP Service Binding）".into(),
                key: "METHOD_ACTION_MISMATCH".into(),
            });
        }
        let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
        let out = crate::objects::publish_service_binding(adt, &name, true).await?;
        return Ok(Json(out));
    }
    let raw: serde_json::Value = serde_json::from_slice(&body_bytes).map_err(|e| RfcError {
        code: -1,
        status: 400,
        message: format!("请求体不是合法 JSON: {e}"),
        key: "JSON_INVALID".into(),
    })?;
    let group_hint = raw
        .get("group")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let sys = sap.arc();
    let group = resolve_group_if_needed(&sys, obj_type, &name, group_hint).await?;

    match action {
        // ⑬ AI 编辑形态：唯一匹配查找替换后走写入编排
        "replace" => {
            let body: ObjectReplaceBody = serde_json::from_value(raw).map_err(|e| RfcError {
                code: -1,
                status: 400,
                message: format!("请求体字段非法（old_string/new_string 必填）: {}", e),
                key: "JSON_INVALID".into(),
            })?;
            let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
            let current = match crate::objects::read_current_source(adt, obj_type, &name, &group)
                .await
            {
                Ok(c) => c,
                Err(e)
                    if body.create.unwrap_or(false) && crate::objects::is_object_not_exist(&e) =>
                {
                    // 对象不存在且允许创建：建壳，从空源码开始（new_string 即初始内容）
                    let spec = crate::objects::CreateSpec {
                        description: body.description.clone().unwrap_or_default(),
                        devclass: body.devclass.clone().unwrap_or_default(),
                        transport: body.transport.clone(),
                        software_component: None,
                    };
                    crate::objects::create_object(&sys, obj_type, &name, &group, &spec).await?;
                    String::new()
                }
                Err(e) => return Err(e),
            };
            let updated =
                crate::objects::find_and_replace(&current, &body.old_string, &body.new_string)
                    .map_err(|m| RfcError {
                        code: -1,
                        status: 400,
                        message: m,
                        key: "REPLACE_FAILED".into(),
                    })?;
            if updated == current {
                return Err(RfcError {
                    code: -1,
                    status: 400,
                    message: "替换后内容与原文相同".into(),
                    key: "REPLACE_NO_CHANGE".into(),
                });
            }
            let outcome = crate::objects::write_object_source(
                &sys,
                obj_type,
                &name,
                &group,
                &updated,
                body.transport.as_deref(),
                body.activate,
                body.rfc_enabled.unwrap_or(false),
                body.doc.as_deref(),
            )
            .await?;
            crate::objects::drain_pool_after_write(&sys, obj_type);
            let mut v = serde_json::to_value(&outcome).unwrap_or_default();
            v["replaced"] = serde_json::json!(true);
            Ok(Json(v))
        }
        // ⑭ 语法检查（不写库：源码内嵌提交）
        "create" => {
            // ⓯ 创建对象壳（ADT-first，prog/func 带 RFC 回退），可选顺带首版源码写入+激活
            let description = raw
                .get("description")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let devclass = raw
                .get("devclass")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let transport = raw
                .get("transport")
                .and_then(|v| v.as_str())
                .map(String::from);
            let software_component = raw
                .get("software_component")
                .and_then(|v| v.as_str())
                .map(String::from);
            let activate = raw
                .get("activate")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            // SRVB（RAP Service Binding）走专用元数据创建契约（必填 service_definition）
            if obj_type == crate::objects::ObjectType::Srvb {
                let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
                let srvb_spec = crate::objects::SrvbCreateSpec {
                    description,
                    devclass,
                    transport,
                    service_definition: raw
                        .get("service_definition")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    binding_type: raw
                        .get("binding_type")
                        .and_then(|v| v.as_str())
                        .unwrap_or("ODATA")
                        .to_string(),
                    binding_version: raw
                        .get("binding_version")
                        .and_then(|v| v.as_str())
                        .unwrap_or("V4")
                        .to_string(),
                    binding_category: raw
                        .get("binding_category")
                        .and_then(|v| v.as_str())
                        .unwrap_or("0")
                        .to_string(),
                };
                let out = crate::objects::create_srvb_object(adt, &name, &srvb_spec, activate).await?;
                return Ok(Json(out));
            }
            let spec = crate::objects::CreateSpec {
                description: description.clone(),
                devclass,
                transport: transport.clone(),
                software_component,
            };
            crate::objects::create_object(&sys, obj_type, &name, &group, &spec).await?;
            // MSAG：若同时传入 messages 数组，一步到位写入初始消息条目
            if obj_type == crate::objects::ObjectType::Msag {
                let mut v = serde_json::json!({
                    "created": true,
                    "type": "msag",
                    "name": name.trim().to_uppercase(),
                });
                if let Some(msgs_val) = raw.get("messages") {
                    let msgs: Vec<crate::objects::MessageEntry> =
                        serde_json::from_value(msgs_val.clone()).map_err(|e| RfcError {
                            code: -1,
                            status: 400,
                            message: format!("messages 字段非法: {e}"),
                            key: "JSON_INVALID".into(),
                        })?;
                    let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
                    let w = crate::objects::write_message_class(
                        adt,
                        &name,
                        &msgs,
                        Some(&description),
                        transport.as_deref(),
                    )
                    .await?;
                    v["write"] = w;
                }
                return Ok(Json(v));
            }
            // 可选首版源码：有则直接走写入编排（一步到位）
            let first_source = raw.get("source").and_then(|v| v.as_str());
            let rfc = raw
                .get("rfc_enabled")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let doc = raw.get("doc").and_then(|v| v.as_str()).map(String::from);
            let mut v = serde_json::json!({
                "created": true,
                "type": obj_type.api_name(),
                "name": name.trim().to_uppercase(),
            });
            if let Some(src) = first_source.filter(|s| !s.trim().is_empty()) {
                let outcome = crate::objects::write_object_source(
                    &sys,
                    obj_type,
                    &name,
                    &group,
                    src,
                    transport.as_deref(),
                    activate,
                    rfc,
                    doc.as_deref(),
                )
                .await?;
                crate::objects::drain_pool_after_write(&sys, obj_type);
                v["write"] = serde_json::to_value(outcome).unwrap_or_default();
            }
            Ok(Json(v))
        }
        "syntax" => {
            let source = raw
                .get("source")
                .and_then(|v| v.as_str())
                .ok_or_else(|| RfcError {
                    code: -1,
                    status: 400,
                    message: "source 必填（要检查的源码全文）".into(),
                    key: "SOURCE_MISSING".into(),
                })?;
            if !obj_type.has_source() {
                return Err(RfcError {
                    code: -1,
                    status: 400,
                    message: "该对象类型无源码资源（package 只有元数据）".into(),
                    key: "NO_SOURCE_RESOURCE".into(),
                });
            }
            // FM 语法检查同样要求 SEDI 形态（规范化与写入同口径）
            let normalized: String;
            let source = if obj_type == crate::objects::ObjectType::Function {
                normalized = crate::objects::normalize_function_source(source);
                normalized.as_str()
            } else {
                source
            };
            let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
            let base = obj_type.base_rel(&name, &group);
            let issues = crate::objects::syntax_check(adt, &base, source).await?;
            Ok(Json(serde_json::json!({
                "type": "syntax",
                "name": name,
                "count": issues.len(),
                "issues": issues,
            })))
        }
        _ => Err(RfcError {
            code: -1,
            status: 400,
            message: "POST 仅支持 /replace、/syntax 与 /create；全量写用 PUT /source".into(),
            key: "METHOD_ACTION_MISMATCH".into(),
        }),
    }
}

/// POST /api/objects/{type}/{name}/replace 的请求体。
/// （group 若给出，已在反序列化前从原始 JSON 提取，此处不再建模）
#[derive(serde::Deserialize)]
struct ObjectReplaceBody {
    old_string: String,
    new_string: String,
    #[serde(default)]
    transport: Option<String>,
    #[serde(default = "default_true")]
    activate: bool,
    /// 对象不存在时自动创建（空对象 + new_string 作为初始内容）
    #[serde(default)]
    create: Option<bool>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    devclass: Option<String>,
    /// 函数模块写后设为 remote-enabled（仅 func）
    #[serde(default)]
    rfc_enabled: Option<bool>,
    /// 接口文档（Markdown，仅 func）：随编辑存入注册表条目
    #[serde(default)]
    doc: Option<String>,
}

/// ⑤ GET /api/functions/:name/doc —— 查函数文档（短文本 + SE37 长文本 + 参数说明）
async fn function_doc_handler(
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
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    #[test]
    fn timeout_error_is_504() {
        let e = timeout_error(Duration::from_secs(60));
        assert_eq!(e.status, 504, "超时错误应为 504");
        assert!(e.message.contains("60"), "消息应含超时秒数: {}", e.message);
    }

    #[test]
    fn mask_value_redacts_sensitive_keys() {
        let secret = ScalarValue::Chars("s3cr3t".into());
        assert_eq!(mask_value("PASSWORD", &secret), "***");
        assert_eq!(mask_value("USER_PASSWD", &secret), "***");
        assert_eq!(mask_value("API_KEY", &secret), "***");
        assert_eq!(mask_value("TOKEN", &secret), "***");
        // SAP 原生密码字段（BAPI_USER_* 的密码参数就叫 BAPIPWD，此前漏网）
        assert_eq!(mask_value("BAPIPWD", &secret), "***");
        assert_eq!(mask_value("IV_PW", &secret), "***");
        assert_eq!(mask_value("CLIENT_SECRET", &secret), "***");
        // 非敏感 key 保留值
        assert_eq!(
            mask_value("REQUTEXT", &ScalarValue::Chars("hi".into())),
            "hi"
        );
        assert_eq!(mask_value("MAX_ROWS", &ScalarValue::Int(100)), "100");
    }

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

    // ====================================================================
    // v0.15：FII + SDK 接口合并（merge_interface / fresh_param / 内建映射）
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

    #[test]
    fn object_path_parses_delete_and_actions() {
        // 常规动作段
        let (t, n, a) = split_object_path("prog/ZREPORT/source").unwrap();
        assert_eq!(t, crate::objects::ObjectType::Program);
        assert_eq!(n, "ZREPORT");
        assert_eq!(a, "source");
        // DELETE 语义：无动作段，全部视作对象名
        let (t, n, a) = split_object_path_opts("class/ZCL_FOO", true).unwrap();
        assert_eq!(t, crate::objects::ObjectType::Class);
        assert_eq!(n, "ZCL_FOO");
        assert_eq!(a, "");
        // DELETE 误带动作尾段：剥掉
        let (_, n, _) = split_object_path_opts("class/ZCL_FOO/source", true).unwrap();
        assert_eq!(n, "ZCL_FOO");
        // 命名空间对象名（原始斜杠形态）
        let (_, n, _) = split_object_path_opts("class//UI5/CL_X", true).unwrap();
        assert_eq!(n, "/UI5/CL_X");
        // 新类型别名
        let (t, _, _) = split_object_path_opts("cds/ZCDS_V/source", false).unwrap();
        assert_eq!(t, crate::objects::ObjectType::CdsView);
        let (t, _, _) = split_object_path_opts("package/ZPKG", true).unwrap();
        assert_eq!(t, crate::objects::ObjectType::Package);
        // 表类型别名（tabl/table/dtab）
        let (t, _, _) = split_object_path_opts("tabl/ZAGW_T1/source", false).unwrap();
        assert_eq!(t, crate::objects::ObjectType::Table);
        let (t, _, _) = split_object_path_opts("table/ZT", true).unwrap();
        assert_eq!(t, crate::objects::ObjectType::Table);
        // 结构别名（stru/structure）
        let (t, _, _) = split_object_path_opts("stru/ZAGW_S1/source", false).unwrap();
        assert_eq!(t, crate::objects::ObjectType::Structure);
        // 非法类型
        assert!(split_object_path("foobar/ZT/source").is_err());
    }

    #[test]
    fn mask_value_truncates_long() {
        let long = ScalarValue::Chars("x".repeat(100));
        let m = mask_value("REQUTEXT", &long);
        assert!(m.ends_with('…'), "长值应以省略号结尾: {}", m);
        assert_eq!(m.chars().count(), 81); // 80 个 x + …
    }

    #[test]
    fn summarize_params_redacts_and_structures() {
        let mut req = InvokeRequest {
            func_name: "STFC_CONNECTION".into(),
            ..Default::default()
        };
        req.inputs
            .insert("REQUTEXT".into(), ScalarValue::Chars("hi".into()));
        req.inputs
            .insert("PASSWORD".into(), ScalarValue::Chars("secret".into()));
        let s = summarize_params(&req);
        assert!(s.contains("inputs{"), "应含 inputs 块: {}", s);
        assert!(s.contains("REQUTEXT=hi"), "应含明文值: {}", s);
        assert!(s.contains("PASSWORD=***"), "密码应脱敏: {}", s);
        assert!(!s.contains("secret"), "不应泄露明文密码: {}", s);
    }

    #[test]
    fn summarize_params_empty() {
        let req = InvokeRequest::default();
        assert_eq!(summarize_params(&req), "(无参数)");
    }

    /// 读取 axum 响应 body 为 String
    async fn body_string(body: axum::body::Body) -> String {
        let bytes = body.collect().await.unwrap().to_bytes();
        String::from_utf8_lossy(&bytes).to_string()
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

    #[test]
    fn split_object_get_path_handles_nav_actions_and_namespaces() {
        use crate::objects::ObjectType;
        let (t, n, a, sub) = split_object_get_path("class/CL_RUNTIME_ERROR/where-used").unwrap();
        assert_eq!((t, n.as_str(), a, sub), (ObjectType::Class, "CL_RUNTIME_ERROR", "where-used", None));

        let (t, n, a, sub) = split_object_get_path("class/CL_RUNTIME_ERROR/outline").unwrap();
        assert_eq!((t, n.as_str(), a, sub), (ObjectType::Class, "CL_RUNTIME_ERROR", "outline", None));

        let (t, n, a, sub) = split_object_get_path("class/CL_RUNTIME_ERROR/hierarchy").unwrap();
        assert_eq!((t, n.as_str(), a, sub), (ObjectType::Class, "CL_RUNTIME_ERROR", "hierarchy", None));

        let (t, n, a, sub) = split_object_get_path("class/CL_RUNTIME_ERROR/versions").unwrap();
        assert_eq!((t, n.as_str(), a, sub), (ObjectType::Class, "CL_RUNTIME_ERROR", "versions", None));

        let (t, n, a, sub) = split_object_get_path("class/CL_RUNTIME_ERROR/versions/00000").unwrap();
        assert_eq!(
            (t, n.as_str(), a, sub.as_deref()),
            (ObjectType::Class, "CL_RUNTIME_ERROR", "version_source", Some("00000"))
        );

        // 命名空间对象 + 两段式 versions/{id}
        let (t, n, a, sub) = split_object_get_path("class//NS/CL_DEMO/versions/00001").unwrap();
        assert_eq!(
            (t, n.as_str(), a, sub.as_deref()),
            (ObjectType::Class, "/NS/CL_DEMO", "version_source", Some("00001"))
        );

        assert!(split_object_get_path("class/CL_FOO/unknown").is_err());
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
}
