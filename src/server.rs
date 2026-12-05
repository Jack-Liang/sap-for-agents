//! axum HTTP 服务：路由、handler、共享状态。
//!
//! 共享状态是 `Arc<SystemRegistry>`（v0.16 多系统）：每系统一个
//! [`crate::systems::SystemHandle`]（连接池 + ADT 端点 + 元数据缓存）。
//! 无前缀路径路由到默认系统；`/api/s/{system}/...` 由 [`ScopeService`]
//! 改写后命中同一套路由（见 [`app`]）。
//! handler 内通过 `tokio::task::spawn_blocking` 把 FFI 执行丢到阻塞线程池，
//! 不同请求可拿到不同连接并行执行 SAP 调用；同时让非 Send 的裸指针类型
//! 只存在于阻塞闭包内，不跨 await 点，保证 future 干净 Send。

use crate::api::{InvokeRequest, InvokeResponse, ScalarValue};
use crate::connection::RfcConnection;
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
use crate::server_objects::{
    object_delete_handler, object_get_handler, object_post_handler, object_write_handler,
};
use crate::server_functions::{
    ddic_field_handler, ddic_type_handler, dump_detail_handler, dumps_grouped_handler,
    dumps_list_handler, function_route_dispatcher, openapi_dynamic_handler,
    program_source_handler, search_functions_handler, table_read_handler,
};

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
    match PrometheusBuilder::new()
        // RFC 调用时长（ms）显式分桶：默认桶上界只有 10，典型 RFC 调用
        // （几十 ms 到数十 s）全落 +Inf，分位数插值失效——曾出现
        // quantile 0..0.999 全部报 0 而 sum/count 正常的误导输出。
        .set_buckets(&[
            1.0, 2.0, 5.0, 10.0, 25.0, 50.0, 100.0, 250.0, 500.0, 1000.0, 2500.0, 5000.0,
            10000.0, 30000.0, 60000.0,
        ])
        .and_then(|b| b.install_recorder())
    {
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
    // reload 后立刻做一次全量探测：调用方语义就是"我刚修好了，马上见分晓"，
    // 同时顺带复位探测退避（周期探测的退避期内页面要等最长 10 分钟才翻绿，
    // 手动 reload 是当时就确认的通道）。
    crate::systems::probe_system(sap.0.clone()).await;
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
                // OAuth refresh token 已失效（ADT-only 系统，v0.24 优化）：
                // true = 探测已静默，走 authorize 流程恢复
                "needs_reauth": s.needs_reauth(),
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
