//! 网关运行时核心（从 server.rs 抽出，v0.25 结构优化）：
//! SharedState、阻塞执行桥（run_blocking/run_blocking_with_timeout[_opts] +
//! finish_blocking_join + timeout_error）、RFC 调用共享执行段
//! （run_invoke_and_log + 参数脱敏 summarize_params/mask_value）、
//! 调用审计环（AuditRecord/audit_snapshot）、RFC 入口守卫
//! （ensure_rfc_available）、排空状态（begin_drain 等）、限流器
//! （init_rate_limiter/rate_limit_check）、运行档位开关
//! （init_runtime_mode/runtime_mode_active）、Prometheus 记录器。
//! 只读开关（read_only_active）在 settings.rs——它读 settings 热态，
//! 放这里会与 settings→runtime 的 init 调用构成模块级双向依赖。
//!
//! 抽出动机（层级倒置修复）：这些机制先前住在 server.rs（HTTP 层），业务域
//! 模块（invoke/registry/version/mcp…）反向依赖 HTTP 层才能拿到
//! `run_blocking`/`SharedState`——依赖方向错位。现在业务模块依赖
//! `crate::runtime`，server.rs（纯 HTTP 面）也依赖它，两边同层。

use crate::api::{InvokeRequest, InvokeResponse, ScalarValue};
use crate::connection::RfcConnection;
use crate::error::RfcError;
use crate::invoke_engine::execute_collect;
use crate::systems::{SystemHandle, SystemRegistry};
use axum::Json;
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
    match PrometheusBuilder::new()
        // RFC 调用时长（ms）显式分桶：默认桶上界只有 10，典型 RFC 调用
        // （几十 ms 到数十 s）全落 +Inf，分位数插值失效——曾出现
        // quantile 0..0.999 全部报 0 而 sum/count 正常的误导输出。
        .set_buckets(&[
            1.0, 2.0, 5.0, 10.0, 25.0, 50.0, 100.0, 250.0, 500.0, 1000.0, 2500.0, 5000.0, 10000.0,
            30000.0, 60000.0,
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

/// 限流键空间 GC（每 6 小时重建一次限流器）：governor 的 keyed store 无
/// 自动淘汰——公网部署上每个唯一 IP 永久占一条状态单元，被扫描数周后可
/// 累积数十万条目（慢性无界增长）。定期换新实例即有界（重建瞬间的突发
/// 计数丢失无碍——每秒配额本来就是短窗语义）。未启用限流时 no-op。
pub fn spawn_rate_limiter_gc() {
    tokio::spawn(async {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(6 * 3600));
        loop {
            interval.tick().await;
            let rps = *RATE_LIMIT_RPS.read().unwrap_or_else(|e| e.into_inner());
            if rps.is_some() {
                init_rate_limiter(rps);
            }
        }
    });
}

/// 限流阈值（由 [`init_rate_limiter`] 一并写入）。
static RATE_LIMIT_RPS: std::sync::RwLock<Option<u32>> = std::sync::RwLock::new(None);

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

/// abapGit 插件开关（`SAP_ABAPGIT_PLUGIN=off` → 503 `PLUGIN_DISABLED`，
/// 计划 §4.4）。静态 OnceLock——与 runtime_mode 同款（env 档位不热改）。
static ABAPGIT_PLUGIN: OnceLock<bool> = OnceLock::new();

/// 启动期设置 abapGit 插件开关。
pub fn init_abapgit_plugin(enabled: bool) {
    let _ = ABAPGIT_PLUGIN.set(enabled);
}

/// abapGit 插件是否启用（repos/插件安装面）。export/import 的
/// `engine=abapgit` 是 v0.26 既有能力，不受此开关约束。
pub(crate) fn abapgit_plugin_enabled() -> bool {
    *ABAPGIT_PLUGIN.get().unwrap_or(&true)
}

/// 构造超时错误（504 Gateway Timeout，body 走 ErrorResponse）。
pub(crate) fn timeout_error(timeout: Duration) -> RfcError {
    RfcError {
        code: -1,
        status: 504,
        message: format!("SAP 调用超时（{}s）", timeout.as_secs()),
        // 显式 key（此前空串——以 key 分支的调用方拿不到可判定的错误类型）
        key: "SAP_TIMEOUT".into(),
    }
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
    // 委托到 _opts（retry=true = 通信类错误自动换连重试的默认语义）。此前这里
    // 是一份独立实现，两处漂移：SYSID 登记钩子各写一份，且 `sap_blocking_tasks_current`
    // gauge 只在 _opts 路径计数——默认路径的全部流量在阻塞堆积指标里不可见。
    run_blocking_with_timeout_opts(sys, timeout, true, f).await
}

/// spawn_blocking JoinHandle 收尾：到时返回 504。FFI 不可取消（NWRFC 固有
/// 限制），任务会在 SAP 真正响应后自行结束并归还连接——这里只负责及时返回，
/// 不等待；记告警以便运维监控慢调用堆积。
pub(crate) async fn finish_blocking_join<R: Send + 'static>(
    join: tokio::task::JoinHandle<Result<R, RfcError>>,
    timeout: Duration,
) -> Result<R, RfcError> {
    match tokio::time::timeout(timeout, join).await {
        Ok(inner) => inner.map_err(|e| RfcError {
            code: -1,
            message: format!("阻塞任务失败: {}", e),
            key: "BLOCKING_TASK_FAILED".into(),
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
        // panic 防护：闭包 panic 时减计也要执行（池侧已纠偏连接计数；gauge
        // 若不补偿则永久虚高，正好掩盖它本来要暴露的"阻塞任务堆积"信号）。
        // panic 语义不变：resume_unwind 继续展开，由 JoinHandle 错误分支兜住。
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            pool.with_connection_opts(retry_enabled, Some(timeout), |conn| {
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
        }));
        gauge!("sap_blocking_tasks_current", "system" => hook_sys.name.clone()).decrement(1);
        match outcome {
            Ok(r) => r,
            Err(panic_payload) => std::panic::resume_unwind(panic_payload),
        }
    });
    finish_blocking_join(join, timeout).await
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

pub(crate) fn audit_ring() -> &'static std::sync::Mutex<std::collections::VecDeque<AuditRecord>> {
    AUDIT_RING.get_or_init(|| std::sync::Mutex::new(std::collections::VecDeque::new()))
}

/// 记一条审计（环形容量裁剪；锁毒化时丢弃该条——审计绝不能拖垮调用）。
pub(crate) fn record_audit(rec: AuditRecord) {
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

/// 审计用：把请求参数压缩成可读摘要（敏感值脱敏、长值截断、键排序稳定）。
pub(crate) fn summarize_params(req: &InvokeRequest) -> String {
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
pub(crate) fn mask_value(key: &str, value: &ScalarValue) -> String {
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

/// ADT-only 系统（BTP/ABAP Cloud，无 RFC）的 RFC 入口守卫：在入口干净拒绝，
/// 而不是去连一个不存在的 RFC 端口再报 SYSTEM_UNREACHABLE（连接超时噪音）。
pub(crate) fn ensure_rfc_available(sys: &SystemHandle) -> Result<(), RfcError> {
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

/// 渲染当前 Prometheus 指标文本（server.rs 的 /metrics handler 调用；
/// 未初始化返回空串）。
pub(crate) fn metrics_render() -> String {
    METRICS_HANDLE.get().map(|h| h.render()).unwrap_or_default()
}

/// 限流判定（server.rs 的限流中间件调用）：`None` = 未启用限流；
/// `Some(true/false)` = 放行/超限。读锁内完成即返（锁卫队非 Send，
/// 不能跨 await——调用方不得在持有期间 await）。
pub(crate) fn rate_limit_check(ip: IpAddr) -> Option<bool> {
    let guard = RATE_LIMITER.read().unwrap_or_else(|e| e.into_inner());
    guard.as_ref().map(|limiter| limiter.check_key(&ip).is_ok())
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
