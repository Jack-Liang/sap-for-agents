//! 引导式配置（setup）：首次启动零配置时，Agent 通过 HTTP 引导用户完成配置。
//!
//! 解决的问题：新部署（docker run / cargo run）在写好 `sap_systems.toml` 或
//! `.env` 之前，网关旧版直接启动失败——用户面对的是终端报错而非可交互的服务。
//! 现在无配置也能启动（未配置模式，见 systems.rs），Agent 的会话流程变成：
//!
//! ```text
//! GET  /api/setup            → 未配置？需要问用户哪些字段（字段清单内置）
//! （Agent 向用户提问：主机/系统号/客户端/账号/密码/系统名）
//! POST /api/setup/system     → 校验 → 试连（真实打开一条 RFC 连接取系统信息）
//!                              → SYSID 登记 → 写 sap_systems.toml → 热加载
//! GET  /api/systems          → 确认系统已上线（无需重启网关）
//! ```
//!
//! 设计要点：
//! - **写前试连**：连接打不开就不落盘——错误配置永远不会进入 toml；
//!   `test:false` 例外（离线预配置场景），风险自担并显式回显 `tested:false`。
//! - **两条路径一套校验**：请求体转成与 toml 同构的 [`RawSystem`] 走
//!   `build_spec`（插值/命名/连接形态校验与启动期解析完全一致）。
//! - **落盘保守**：已有 toml 解析成 `toml::Value` 原地合并（未知字段保留），
//!   新文件带注释头；写入期间进程内互斥防并发读改写竞争。
//! - **环境变量合成的存量系统**：首写 toml 时把 env 合成的 `default` 系统
//!   一并写入（否则重启后它悄无声息消失——toml 存在时 env 被忽略）。
//! - **开关**：`SAP_SETUP=off` 禁用写入（GET 仍可看状态）；GET 公开免鉴权，
//!   POST 与其余 /api 同栈（鉴权/限流/runtime 守卫）。
//! - 密码只进文件不进日志；`GET /api/setup` 永不回显任何已存系统的凭据。
//! - **人类入口 `/setup`**（server.rs 的双语引导页）：双击运行/零配置启动时
//!   自动在浏览器打开，页面提供「复制给 AI 助手」的交接文字（地址自动
//!   填入），agent 收到即可按上面的流程接手。

use crate::error::RfcError;
use crate::runtime::SharedState;
use crate::systems::{RawSystem, SystemSpec};
use axum::Json;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// setup 写入开关（main 启动期从 `SAP_SETUP` 写入；默认开）。
/// AtomicBool 而非 OnceLock：路由级测试需要按用例翻转（OnceLock 一次即定）。
static SETUP_ENABLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// `SAP_SETUP=force`：跳过"配置完成后锁定"，任何时刻都允许引导写入。
static SETUP_FORCE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 未配置模式下是否自动在浏览器打开引导页 `/setup`（main 启动期写入：
/// 未配置 && `SAP_OPEN_BROWSER` 未关；server::run 监听成功后触发一次）。
static AUTO_OPEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 启动期写入开关（main 调一次）。
pub fn init(enabled: bool, force: bool) {
    SETUP_ENABLED.store(enabled, std::sync::atomic::Ordering::SeqCst);
    SETUP_FORCE.store(force, std::sync::atomic::Ordering::SeqCst);
}

/// setup 写入当前是否允许（`/api/version` capabilities.setup 同源）。
pub fn is_enabled() -> bool {
    SETUP_ENABLED.load(std::sync::atomic::Ordering::SeqCst)
}

/// `SAP_SETUP=force` 是否生效（跳过配置后锁定）。
pub fn is_forced() -> bool {
    SETUP_FORCE.load(std::sync::atomic::Ordering::SeqCst)
}

/// setup 写入对**当前部署形态**是否可用 + 不可写原因（GET /api/setup 的
/// `writable` 与 `/api/version` 的 `capabilities.setup` 同源）。
///
/// v0.20 方案 A：取代旧"配置后锁定"——运行期改配置是核心诉求，锁不再按
/// "是否已配置"判定，而按**部署形态**判定（见 [`admin_write_gate`] 的门规则）。
pub fn writable_status(listen_addr: &str) -> (bool, Option<String>) {
    if !is_enabled() {
        (false, Some("SAP_SETUP=off".into()))
    } else if is_forced() || crate::auth::is_enabled() || listen_is_loopback(listen_addr) {
        (true, None)
    } else {
        (
            false,
            Some(format!(
                "网关监听在非回环地址 {listen_addr} 且未启用鉴权（SAP_API_KEY 未设）——\
                 配置写入已锁定；远程访问设 SAP_API_KEY 走 Bearer，本机调试可设 SAP_SETUP=force"
            )),
        )
    }
}

/// 不可写原因的机器键（`GET /api/setup` 的 `disabled_reason_key`；前端
/// 按语言渲染用，人读文本仍在 `disabled_reason`）：`setup_off` /
/// `no_loopback_unauth`；可写时 None。
pub fn writable_reason_key(listen_addr: &str) -> Option<&'static str> {
    if !is_enabled() {
        Some("setup_off")
    } else if is_forced() || crate::auth::is_enabled() || listen_is_loopback(listen_addr) {
        None
    } else {
        Some("no_loopback_unauth")
    }
}

/// 监听/Host 地址的主机部分是否回环（127.0.0.0/8、::1、localhost）。
/// 支持 `host:port` 与 `[v6]:port`；裸 IPv6（无端口）不作为监听/Host 出现。
fn addr_host_is_loopback(addr: &str) -> bool {
    let addr = addr.trim();
    let host = if let Some(rest) = addr.strip_prefix('[') {
        rest.split(']').next().unwrap_or(rest)
    } else {
        addr.rsplit_once(':').map(|(h, _)| h).unwrap_or(addr)
    };
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    host.parse::<std::net::IpAddr>()
        .map(|ip| ip.is_loopback())
        .unwrap_or(false)
}

/// 监听地址是否只绑在回环上（本机专用部署的判定）。
fn listen_is_loopback(listen_addr: &str) -> bool {
    addr_host_is_loopback(listen_addr)
}

/// 请求 Host 头的主机部分是否回环——DNS rebinding 防御：恶意页把自己的
/// 域名解析到 127.0.0.1 后，浏览器视角下对其网关的请求是"同源"，可携带
/// 任意头与 JSON 体，但 Host 头仍暴露真实访问名，非回环即拒。
fn host_header_is_loopback(headers: &axum::http::HeaderMap) -> bool {
    headers
        .get(axum::http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(addr_host_is_loopback)
        .unwrap_or(false)
}

/// setup 管理写入（增/删/改系统、切默认）的安全门。
///
/// - `SAP_SETUP=off`：一切写入禁用（403 `SETUP_DISABLED`）；
/// - `SAP_SETUP=force`：全放行（部署者明确自担风险）；
/// - 启用鉴权（SAP_API_KEY）：`require_api_key` 中间件已验过 Bearer，放行；
/// - 未鉴权：仅当**监听地址**为回环且请求 Host 也是回环时放行。
///
/// 为什么不需要 CSRF token：写端点全部要求 `Content-Type: application/json`
/// （axum Json 提取器强制）或非简单方法（PUT/DELETE）——浏览器跨站表单发不
/// 出 JSON，无预检 fetch 发不出非简单方法，而预检请求网关不回 CORS 头即被
/// 拦截。唯一剩下的浏览器向量为 DNS rebinding，由 Host 回环校验挡住。
pub(crate) fn admin_write_gate(
    state: &SharedState,
    headers: &axum::http::HeaderMap,
) -> Result<(), RfcError> {
    if !is_enabled() {
        return Err(RfcError {
            code: -1,
            status: 403,
            message: format!(
                "引导式配置已禁用（SAP_SETUP=off）：请手工编辑 {} 后重启",
                state.cfg().systems_file_abs().display()
            ),
            key: "SETUP_DISABLED".into(),
        });
    }
    if is_forced() || crate::auth::is_enabled() {
        return Ok(());
    }
    let locked = |detail: String| RfcError {
        code: -1,
        status: 403,
        message: format!(
            "配置写入已锁定：{}（无鉴权部署的安全门：仅本机回环访问可写；\
             远程访问设 SAP_API_KEY 走 Bearer，本机调试可设 SAP_SETUP=force）",
            detail
        ),
        key: "SETUP_LOCKED".into(),
    };
    if !listen_is_loopback(&state.cfg().listen_addr) {
        return Err(locked(format!(
            "网关监听在非回环地址 {} 且未启用鉴权",
            state.cfg().listen_addr
        )));
    }
    if !host_header_is_loopback(headers) {
        return Err(locked(
            "请求 Host 不是本机回环地址（疑似 DNS rebinding / 跨主机访问）".into(),
        ));
    }
    Ok(())
}

/// 启动期写入「自动打开引导页」开关（main 调一次）。
pub fn init_auto_open(enabled: bool) {
    AUTO_OPEN.store(enabled, std::sync::atomic::Ordering::SeqCst);
}

/// 是否应自动打开引导页（server::run 在监听成功后查询）。
pub fn should_auto_open() -> bool {
    AUTO_OPEN.load(std::sync::atomic::Ordering::SeqCst)
}

/// 连接测试超时：试连打不开通常秒级失败，这里只兜底网络黑洞。
const TEST_TIMEOUT: Duration = Duration::from_secs(15);

/// sap_systems.toml 读改写的进程内互斥（防两个并发 setup 丢更新）。
static FILE_LOCK: Mutex<()> = Mutex::new(());

// ========================================================================
// GET /api/setup —— 引导状态 + 字段清单（公开免鉴权）
// ========================================================================

/// `GET /api/setup`：Agent 会话第一步的引导自描述——是否已配置、配置文件
/// 在哪、写入是否允许、需要向用户采集哪些字段（含示例值与连接形态说明）。
pub async fn status_handler(
    axum::extract::State(state): axum::extract::State<SharedState>,
) -> Json<serde_json::Value> {
    let names = state.names();
    let cfg = state.cfg();
    let (writable, disabled_reason) = writable_status(&cfg.listen_addr);
    Json(serde_json::json!({
        "configured": !names.is_empty(),
        "default": state.default().map(|d| d.name.clone()),
        "systems_count": names.len(),
        "systems": names,
        "config_file": cfg.systems_file_abs().display().to_string(),
        "config_file_exists": cfg.systems_file_abs().exists(),
        // 环境变量合成路径提示：toml 首写时 env 系统会一并写入（见模块注释）
        "env_synth_will_be_persisted": crate::systems::synth_env_spec(cfg).is_some(),
        "writable": writable,
        "disabled_reason": disabled_reason,
        "disabled_reason_key": writable_reason_key(&cfg.listen_addr),
        "fields": field_schema(),
        "connection_forms": {
            "direct": "ashost + sysnr（+ client）——直连单个应用服务器",
            "load_balanced": "conn.MSHOST（+ conn.R3NAME / conn.GROUP）——消息服务器负载均衡，此形态不需要 ashost/sysnr",
            "auth_basic": "auth.basic={user,passwd}——经典账密",
            "auth_sso2": "auth.sso2={ticket}——SAP 登录票据，不需要账密",
            "auth_snc": "auth.basic/sso2 + auth.snc={qop,partnername,lib?,myname?}——Kerberos/Secure Login Client",
            "auth_oauth_adt": "adt.auth.oauth={token_url,client_id,client_secret,grant?}——BTP/ABAP Cloud 的 ADT 通道；grant=\"authorization_code\"（v0.23）时 POST /api/setup/system/{n}/authorize 走浏览器授权（BTP trial 只认这种）",
        },
        "example": {
            "name": "a4h",
            "ashost": "vhcala4h",
            "sysnr": "00",
            "client": "001",
            "auth": {"basic": {"user": "DEVELOPER", "passwd": "${SAP_A4H_PASSWD}"}},
            "lang": "EN",
            "default": true,
        },
        "note": "未配置时 Agent 引导用户：按 fields 清单向用户采集 → POST /api/setup/system \
                 （先试连后落盘，成功即热加载，无需重启）。运行期增删改系统/切默认：\
                 PUT|DELETE /api/setup/system/{name}、PUT /api/setup/default（可写时同样免重启）。\
                 密码建议让用户提供环境变量引用（${VAR} 形式，插值规则同 toml），避免明文出现在对话里。\
                 人类配置台（含可复制的 agent 交接文字）：/setup",
    }))
}

/// Agent 采访用户的字段清单（GET /api/setup 的 `fields` 块数据源）。
fn field_schema() -> serde_json::Value {
    serde_json::json!([
        {"name": "name", "required": true,
         "description": "系统名：URL 段 /api/s/{name}/... 的标识，1-32 位小写字母/数字/-/_（如 a4h、prd）",
         "example": "a4h"},
        {"name": "ashost", "required": "直连形态必填（或改用 conn.MSHOST 负载均衡形态）",
         "description": "SAP 应用服务器主机名/IP（直连形态）", "example": "vhcala4h"},
        {"name": "sysnr", "required": "直连形态必填",
         "description": "系统号（两位数字，SAP 管理员提供，常为 00）", "example": "00"},
        {"name": "client", "required": false,
         "description": "登录客户端号（三位数字，如开发 001 / 生产 100）", "example": "001"},
        {"name": "auth", "required": true,
         "description": "鉴权块（主通道互斥四选一 + 可选 snc 叠加）：auth.basic={user,passwd} 经典账密 | auth.sso2={ticket} 登录票据 | \
    auth.oauth={token_url,client_id,client_secret,grant?}（仅 ADT 通道；grant=\"authorization_code\" 时配置后还要 POST /api/setup/system/{n}/authorize 完成浏览器授权——BTP trial 适用） | \
    auth.plugin={command,params?,cache_secs?} 外部插件；auth.snc={qop?,myname?,partnername?,lib?} 叠加。\n密码/票据一律支持 ${VAR} 引用（推荐）",
         "example": {"basic": {"user": "DEVELOPER", "passwd": "${SAP_A4H_PASSWD}"}},
         "variants": ["basic", "sso2", "oauth(adt-only)", "plugin(adt-only)", "snc(overlay)"]},
        {"name": "lang", "required": false,
         "description": "登录语言（默认 EN）", "example": "EN"},
        {"name": "default", "required": false,
         "description": "是否设为默认系统（无前缀路径的目标）。首个系统无论如何都会成为默认",
         "example": true},
        {"name": "conn", "required": false,
         "description": "自由连接参数表（键大写化直通 SDK）：负载均衡形态在此给 MSHOST/R3NAME/GROUP",
         "example": {"MSHOST": "msg.example.com", "GROUP": "SPACE"}},
        {"name": "adt", "required": false,
         "description": "ADT 通道块: base_url 缺省按 ashost:50000 推导(空串=禁用), auth 缺省继承系统级 auth(可覆盖为 basic/sso2/oauth/plugin), tls={cert,key?,ca?} mTLS 素材",
         "example": {"base_url": "https://sap.example.com:44300",
                     "auth": {"oauth": {"token_url": "https://…/oauth/token",
                                        "client_id": "sb-…",
                                        "client_secret": "${SAP_BTP_SECRET}"}},
                     "tls": {"cert": "/etc/sap/client.pem"}},
         "notes": "adt.tls.key 缺省 = cert 单文件含私钥；加密私钥拒收；oauth 即 BTP/ABAP Cloud"},
        {"name": "read_only", "required": false,
         "description": "该系统只读（写端点 403），默认跟随全局 SAP_READ_ONLY", "example": false},
        {"name": "test", "required": false,
         "description": "写入前是否真实试连（默认 true；false = 离线预配置，落盘但不验证可达性）",
         "example": true},
    ])
}

// ========================================================================
// POST /api/setup/system —— 采集 → 校验 → 试连 → 落盘 → 热加载
// ========================================================================

/// setup 写入请求体。字段与 `sap_systems.toml` 的 `[systems.{name}]` 同构
/// （`deny_unknown_fields` 拦拼写错误——和 /api/invokes 同哲学）。
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetupSystemRequest {
    name: String,
    ashost: Option<String>,
    sysnr: Option<String>,
    client: Option<String>,
    lang: Option<String>,
    /// 鉴权块（basic/sso2/plugin 主通道 + 可选 snc；结构同 toml 的 auth 表）
    auth: Option<crate::systems::AuthRaw>,
    /// ADT 通道块（base_url / tls / auth 覆盖）
    adt: Option<crate::systems::AdtRaw>,
    /// 是否设为默认系统（首个系统无视此值、必然默认）
    default: Option<bool>,
    /// 写入前是否真实试连（默认 true）
    test: Option<bool>,
    pool_size: Option<usize>,
    idle_validate_secs: Option<u64>,
    request_timeout_secs: Option<u64>,
    read_only: Option<bool>,
    conn: Option<BTreeMap<String, String>>,
}

impl SetupSystemRequest {
    /// 转成与 toml 同构的原始形态（保留原值——`${VAR}` 不展开落盘）。
    fn to_raw(&self) -> RawSystem {
        RawSystem {
            ashost: self.ashost.clone(),
            sysnr: self.sysnr.clone(),
            client: self.client.clone(),
            lang: self.lang.clone(),
            auth: self.auth.clone(),
            adt: self.adt.clone(),
            default: self.default.unwrap_or(false),
            policy: None,
            pool_size: self.pool_size,
            idle_validate_secs: self.idle_validate_secs,
            request_timeout_secs: self.request_timeout_secs,
            read_only: self.read_only,
            conn: self.conn.clone().unwrap_or_default(),
        }
    }
}

/// 试连一个候选系统句柄并登记 SYSID：真实打开一条 RFC 连接读系统信息
/// （账号/密码/网络一次验真）；与其他**后端**撞 SYSID（克隆系统）直接拒绝——
/// 存进去也会被隔离（SDK 描述符缓存按 SYSID 分区，见 systems.rs）。
/// 新增（`add_handler`）与改配置（`update_handler`）共用；调用点都在落盘前，
/// 报错文案里的"未写入"对两条路径同样成立。
async fn test_and_register(
    handle: &Arc<crate::systems::SystemHandle>,
) -> Result<crate::connection::RemoteSystemInfo, RfcError> {
    // ADT-only 系统（BTP/ABAP Cloud，无 RFC）：连接测试改打轻量 ADT 请求，
    // 不登记 SYSID（没有 RFC 连接属性可读，也不参与 SYSID 查重）
    if handle.adt_only {
        let Some(adt) = handle.adt.clone() else {
            return Err(RfcError {
                code: -1,
                status: 500,
                message: "ADT-only 系统缺少 ADT 端点（内部不一致）".into(),
                key: "SETUP_INTERNAL".into(),
            });
        };
        let joined = tokio::time::timeout(TEST_TIMEOUT, adt.ping()).await;
        match joined {
            Err(_) => {
                return Err(RfcError {
                    code: -1,
                    status: 502,
                    message: format!(
                        "ADT 连接测试超时（{}s，未写入）。检查 adt.base_url/网络/防火墙后重试",
                        TEST_TIMEOUT.as_secs()
                    ),
                    key: "SETUP_CONNECT_TIMEOUT".into(),
                })
            }
            Ok(Err(e)) => {
                return Err(RfcError {
                    code: e.code,
                    status: 502,
                    message: format!(
                        "ADT 连接测试失败（未写入）: {} [{}]。检查 adt.base_url 与鉴权配置",
                        e.message, e.key
                    ),
                    key: "SETUP_CONNECT_FAILED".into(),
                })
            }
            Ok(Ok(())) => {}
        }
        tracing::info!(system = %handle.name, "setup 连接测试成功（ADT-only）");
        return Ok(crate::connection::RemoteSystemInfo {
            sysid: "ADT-ONLY".into(),
            release: "cloud".into(),
            host: handle.name.clone(),
            os: "-".into(),
            destination: format!("adt:{}", handle.name),
        });
    }
    let pool = Arc::clone(&handle.pool);
    let joined = tokio::time::timeout(
        TEST_TIMEOUT,
        tokio::task::spawn_blocking(move || pool.with_connection(|conn| conn.system_info())),
    )
    .await;
    let info = match joined {
        Err(_) => {
            return Err(RfcError {
                code: -1,
                status: 502,
                message: format!(
                    "连接测试超时（{}s，未写入）。检查 ashost/网络/防火墙后重试",
                    TEST_TIMEOUT.as_secs()
                ),
                key: "SETUP_CONNECT_TIMEOUT".into(),
            })
        }
        Ok(Err(join)) => {
            return Err(RfcError {
                code: -1,
                status: 502,
                message: format!("连接测试任务异常（未写入）: {}", join),
                key: "SETUP_CONNECT_FAILED".into(),
            })
        }
        Ok(Ok(Err(e))) => {
            return Err(RfcError {
                code: e.code,
                status: 502,
                message: format!(
                    "连接测试失败（未写入）: {} [{}]。检查地址/系统号/账号/密码",
                    e.message, e.key
                ),
                key: "SETUP_CONNECT_FAILED".into(),
            })
        }
        Ok(Ok(Ok(info))) => info,
    };
    if let Err(owner) = handle.record_sysid(&info.sysid) {
        return Err(RfcError {
            code: -1,
            status: 409,
            message: format!(
                "系统 '{}' 的 SYSID {} 与系统 '{}' 冲突（SDK 描述符缓存按 SYSID 分区，\
                 跨后端同 SYSID 会静默共享错误签名；未写入）",
                handle.name, info.sysid, owner
            ),
            key: "SYSTEM_SYSID_CONFLICT".into(),
        });
    }
    tracing::info!(
        system = %handle.name,
        sysid = %info.sysid,
        release = %info.release,
        "setup 连接测试成功"
    );
    Ok(info)
}

/// `POST /api/setup/system`：引导写入一个 SAP 系统并热加载。
pub async fn add_handler(
    axum::extract::State(state): axum::extract::State<SharedState>,
    headers: axum::http::HeaderMap,
    Json(body): Json<SetupSystemRequest>,
) -> Result<Json<serde_json::Value>, RfcError> {
    admin_write_gate(&state, &headers)?;

    // 1. 校验（与启动期 toml 解析同一套 build_spec：命名/插值/连接形态）
    let raw = body.to_raw();
    let spec = crate::systems::build_spec(&body.name, &raw).map_err(|e| RfcError {
        code: -1,
        status: 400,
        message: format!("系统定义不合法（未写入）: {}", e),
        key: "SETUP_PARAM_INVALID".into(),
    })?;

    // 2. 同名冲突（运行态与配置文件都查）
    if state.resolve(&spec.name).is_some() {
        return Err(RfcError {
            code: -1,
            status: 409,
            message: format!(
                "系统名 '{}' 已存在（可用: {}）。换一个名字，或手工编辑 {} 后重启",
                spec.name,
                state.names().join(", "),
                state.cfg().systems_file_abs().display()
            ),
            key: "SETUP_NAME_EXISTS".into(),
        });
    }

    // 3. 组装运行句柄（lazy 池，不触 FFI，构造不可失败）+ 决定默认归属
    let handle = crate::systems::make_handle(&spec, state.cfg());
    // 与 add_system 的提升规则保持一致：显式 default 或当前无默认
    let will_be_default = body.default.unwrap_or(false) || state.default().is_none();
    let had_default = state.default().is_some();

    // 4. 试连（真实打开一条 RFC 连接读系统信息——账号/密码/网络一次验真）
    let mut tested_info: Option<crate::connection::RemoteSystemInfo> = None;
    if body.test.unwrap_or(true) {
        tested_info = Some(test_and_register(&handle).await?);
    } else {
        tracing::warn!(system = %spec.name, "setup 跳过连接测试（test:false，配置未验证可达性）");
    }

    // 5. 落盘（读改写合并，互斥防并发；失败则不动运行态）
    let cfg = state.cfg();
    let file_existed = cfg.systems_file.exists();
    let persisted_env =
        write_system_to_toml(cfg, &spec, &raw, will_be_default).map_err(|e| RfcError {
            code: -1,
            status: 500,
            message: format!(
                "写入 {} 失败（运行态未变）: {}",
                cfg.systems_file.display(),
                e
            ),
            key: "SETUP_WRITE_FAILED".into(),
        })?;

    // 6. 热加载（首个系统补进程级静态：能力自描述/客户端号）
    state.add_system(Arc::clone(&handle), will_be_default);
    if !had_default {
        let client = spec
            .conn_params
            .iter()
            .find(|(k, _)| *k == "CLIENT")
            .map(|(_, v)| v.clone())
            .unwrap_or_default();
        crate::version::init_sap_client(client);
        crate::adt::init_capability_adt(handle.adt.is_some());
    }

    tracing::info!(
        system = %spec.name,
        file = %cfg.systems_file.display(),
        created_file = !file_existed,
        persisted_env_default = persisted_env,
        "setup：系统已写入配置并热加载"
    );

    Ok(Json(serde_json::json!({
        "saved": true,
        "name": spec.name,
        "default": will_be_default,
        "file": cfg.systems_file.display().to_string(),
        "file_created": !file_existed,
        // 环境变量合成的存量 default 系统一并落盘（否则重启即丢）
        "env_default_persisted": persisted_env,
        "connection": match tested_info {
            Some(info) => serde_json::json!({
                "tested": true, "sysid": info.sysid, "release": info.release,
                "host": info.host, "destination": info.destination,
            }),
            None => serde_json::json!({"tested": false,
                "note": "test:false 跳过试连——配置未验证可达性，调用期首次建连才见真章"}),
        },
        "systems_count": state.names().len(),
        "note": "已热加载，无需重启网关。GET /api/systems 查看；再添系统重复 POST 即可",
    })))
}

// ========================================================================
// 运行期配置管理（v0.20 方案 A）：读取 / 编辑 / 删除系统 + 切默认
// ========================================================================

/// `GET /api/setup/system/{name}`：读取一个系统的原始配置（编辑预填用）。
/// **密码永不回显**——只给引用形态（`${VAR}`）或"已设置"标志。
pub async fn get_system_handler(
    axum::extract::State(state): axum::extract::State<SharedState>,
    axum::extract::Path(name): axum::extract::Path<String>,
    headers: axum::http::HeaderMap,
) -> Result<Json<serde_json::Value>, RfcError> {
    // 读取与写入同门：配置面（含掩码后的结构信息）不对非本机/未鉴权方暴露
    admin_write_gate(&state, &headers)?;
    let raw = read_system_raw(state.cfg(), &name).map_err(|e| RfcError {
        code: -1,
        status: 500,
        message: format!("读取系统 '{}' 配置失败: {}", name, e),
        key: "SETUP_READ_FAILED".into(),
    })?;
    let Some(raw) = raw else {
        return Err(system_unknown(&state, &name));
    };
    let from_toml = state.cfg().systems_file.exists();
    Ok(Json(system_raw_json(&name, &raw, &state, from_toml)))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateSystemRequest {
    /// 半更新语义：未提供的块/字段保持原值。
    ashost: Option<String>,
    sysnr: Option<String>,
    client: Option<String>,
    lang: Option<String>,
    /// 鉴权块：**给出即整体替换**（块内结构完整，校验同创建路径）
    auth: Option<crate::systems::AuthRaw>,
    /// ADT 通道块：**给出即整体替换**
    adt: Option<crate::systems::AdtRaw>,
    default: Option<bool>,
    /// 改后是否真实试连（默认 true）
    test: Option<bool>,
    pool_size: Option<usize>,
    idle_validate_secs: Option<u64>,
    request_timeout_secs: Option<u64>,
    read_only: Option<bool>,
    /// 连接参数透传表（提供即整体替换原 conn）
    conn: Option<BTreeMap<String, String>>,
}

/// 半更新合并：body 里 Some 的字段覆盖原条目，其余原样保留。
fn merge_update_raw(mut base: RawSystem, body: &UpdateSystemRequest) -> RawSystem {
    if body.ashost.is_some() {
        base.ashost = body.ashost.clone();
    }
    if body.sysnr.is_some() {
        base.sysnr = body.sysnr.clone();
    }
    if body.client.is_some() {
        base.client = body.client.clone();
    }
    if body.lang.is_some() {
        base.lang = body.lang.clone();
    }
    // auth / adt 块级替换：给出即整体生效（半更新语义保留在块外字段上；
    // 块内的完整性由 build_spec 校验兜底——不完整的 basic 会在试连前报错）
    if body.auth.is_some() {
        base.auth = body.auth.clone();
    }
    if body.adt.is_some() {
        base.adt = body.adt.clone();
    }
    if let Some(d) = body.default {
        base.default = d;
    }
    if body.pool_size.is_some() {
        base.pool_size = body.pool_size;
    }
    if body.idle_validate_secs.is_some() {
        base.idle_validate_secs = body.idle_validate_secs;
    }
    if body.request_timeout_secs.is_some() {
        base.request_timeout_secs = body.request_timeout_secs;
    }
    if body.read_only.is_some() {
        base.read_only = body.read_only;
    }
    if body.conn.is_some() {
        base.conn = body.conn.clone().unwrap_or_default();
    }
    base
}

/// `PUT /api/setup/system/{name}`：修改一个系统的连接配置并热替换。
///
/// - **不支持改名**（名字是 URL 段 + toml 键 + 审计字段的三重标识，改名等于
///   删除重建）；其余字段半更新：未提供的保持原值（改密码只传 `passwd`）。
/// - 流程与新增同链路：合并 → build_spec 校验 → 试连（可 `test:false` 跳过）
///   → 落盘（toml 条目原地替换）→ 热替换句柄（旧池由在途请求自然排空）。
pub async fn update_handler(
    axum::extract::State(state): axum::extract::State<SharedState>,
    axum::extract::Path(name): axum::extract::Path<String>,
    headers: axum::http::HeaderMap,
    Json(body): Json<UpdateSystemRequest>,
) -> Result<Json<serde_json::Value>, RfcError> {
    admin_write_gate(&state, &headers)?;
    if state.resolve(&name).is_none() {
        return Err(system_unknown(&state, &name));
    }
    if body
        .auth
        .as_ref()
        .and_then(|a| a.basic.as_ref())
        .is_some_and(|b| b.passwd.trim().is_empty())
    {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: "auth.basic.passwd 不能为空串——不传 auth 块即保持原鉴权（改回环境变量引用则直接传 \"${VAR}\"）".into(),
            key: "SETUP_PARAM_INVALID".into(),
        });
    }
    let Some(existing) = read_system_raw(state.cfg(), &name).map_err(|e| RfcError {
        code: -1,
        status: 500,
        message: format!("读取系统 '{}' 原配置失败（未写入）: {}", name, e),
        key: "SETUP_READ_FAILED".into(),
    })?
    else {
        // 运行态有、配置源没有：状态不一致（toml 被外部删了?）——拒绝盲改
        return Err(RfcError {
            code: -1,
            status: 409,
            message: format!(
                "系统 '{}' 在运行态存在但配置源缺失（sap_systems.toml 被外部改动?），\
                 拒绝半更新合并；请删除后重建该系统",
                name
            ),
            key: "SETUP_STATE_INCONSISTENT".into(),
        });
    };
    let will_be_default = body.default.unwrap_or(existing.default);
    let raw = merge_update_raw(existing, &body);

    // 1. 校验（与新增同一套 build_spec）
    let spec = crate::systems::build_spec(&name, &raw).map_err(|e| RfcError {
        code: -1,
        status: 400,
        message: format!("系统定义不合法（未写入）: {}", e),
        key: "SETUP_PARAM_INVALID".into(),
    })?;

    // 2. 组装新句柄（lazy 池不触 FFI）+ 试连
    let handle = crate::systems::make_handle(&spec, state.cfg());
    let mut tested_info: Option<crate::connection::RemoteSystemInfo> = None;
    if body.test.unwrap_or(true) {
        tested_info = Some(test_and_register(&handle).await?);
    } else {
        tracing::warn!(system = %name, "setup 编辑跳过连接测试（test:false，配置未验证可达性）");
    }

    // 3. 落盘（toml 条目原地替换，互斥防并发；失败则不动运行态）
    let cfg = state.cfg();
    write_system_to_toml(cfg, &spec, &raw, will_be_default).map_err(|e| RfcError {
        code: -1,
        status: 500,
        message: format!(
            "写入 {} 失败（运行态未变）: {}",
            cfg.systems_file.display(),
            e
        ),
        key: "SETUP_WRITE_FAILED".into(),
    })?;

    // 4. 热替换句柄（旧池由在途请求的 Arc 引用维持到归还）
    if !state.replace_system(&name, Arc::clone(&handle), will_be_default) {
        return Err(RfcError {
            code: -1,
            status: 500,
            message: format!(
                "系统 '{}' 的配置已落盘但运行态替换失败（并发变更?）。\
                 GET /api/systems 核对现状，必要时重启网关对齐",
                name
            ),
            key: "SETUP_RACE".into(),
        });
    }

    tracing::info!(
        system = %name,
        file = %cfg.systems_file.display(),
        default = will_be_default,
        tested = tested_info.is_some(),
        "setup：系统配置已修改并热替换"
    );

    Ok(Json(serde_json::json!({
        "saved": true,
        "updated": true,
        "name": name,
        "default": will_be_default,
        "file": cfg.systems_file.display().to_string(),
        "connection": match tested_info {
            Some(info) => serde_json::json!({
                "tested": true, "sysid": info.sysid, "release": info.release,
                "host": info.host, "destination": info.destination,
            }),
            None => serde_json::json!({"tested": false,
                "note": "test:false 跳过试连——配置未验证可达性，调用期首次建连才见真章"}),
        },
        "note": "已热替换，无需重启网关；旧连接由在途请求自然排空",
    })))
}

#[derive(Debug, Deserialize)]
pub struct DeleteQuery {
    /// 删除最后一个系统时必须显式 ?force=true（回到未配置模式：业务端点 503）
    force: Option<bool>,
}

/// `DELETE /api/setup/system/{name}`：删除一个系统并热卸载。
///
/// - 默认系统被删且还有剩余系统 → 自动提升声明序第一个为新默认（toml 同步）；
/// - 删除**最后一个**系统要求 `?force=true`（显式确认回到未配置模式）；
/// - toml 条目同步删除；删空整个文件移除（重启后回到未配置/`.env` 合成模式）；
/// - 系统来自 `.env` 合成（无 toml）时只卸载运行态——重启网关它会重新出现。
pub async fn delete_handler(
    axum::extract::State(state): axum::extract::State<SharedState>,
    axum::extract::Path(name): axum::extract::Path<String>,
    headers: axum::http::HeaderMap,
    axum::extract::Query(q): axum::extract::Query<DeleteQuery>,
) -> Result<Json<serde_json::Value>, RfcError> {
    admin_write_gate(&state, &headers)?;
    if state.resolve(&name).is_none() {
        return Err(system_unknown(&state, &name));
    }
    let is_last = state.names().len() == 1;
    if is_last && !q.force.unwrap_or(false) {
        return Err(RfcError {
            code: -1,
            status: 409,
            message: format!(
                "'{}' 是最后一个系统——删除后网关回到未配置模式（业务端点 503 \
                 SYSTEM_NOT_CONFIGURED）。确认请加 ?force=true",
                name
            ),
            key: "SETUP_LAST_SYSTEM".into(),
        });
    }

    let Some((_handle, was_default)) = state.remove_system(&name) else {
        return Err(system_unknown(&state, &name));
    };
    // OAuth 授权状态同步清理（v0.23；残留条目无害但会误导授权状态展示）
    crate::oauth_state::drop_system(&name);

    // toml 同步：条目删除；删空整个文件移除
    let file_outcome = remove_system_from_toml(state.cfg(), &name).map_err(|e| RfcError {
        code: -1,
        status: 500,
        message: format!(
            "运行态已卸载但更新 {} 失败: {}",
            state.cfg().systems_file.display(),
            e
        ),
        key: "SETUP_WRITE_FAILED".into(),
    })?;

    // 默认系统被删且还有剩余 → 提升声明序第一个（toml 标志同步）
    let mut default_now: Option<String> = state.default().map(|d| d.name.clone());
    if was_default && default_now.is_none() {
        if let Some(first) = state.names().first().cloned() {
            state.set_default(&first).map_err(|e| RfcError {
                code: -1,
                status: 500,
                message: format!("提升默认系统失败: {}", e),
                key: "SETUP_INTERNAL".into(),
            })?;
            set_default_in_toml(state.cfg(), &first).map_err(|e| RfcError {
                code: -1,
                status: 500,
                message: format!("更新默认标志失败: {}", e),
                key: "SETUP_WRITE_FAILED".into(),
            })?;
            default_now = Some(first);
        }
    }

    let from_env = !state.cfg().systems_file.exists();
    tracing::info!(
        system = %name,
        was_default,
        default_now = default_now.as_deref().unwrap_or("<none>"),
        file_removed = file_outcome.1,
        "setup：系统已删除"
    );

    Ok(Json(serde_json::json!({
        "deleted": true,
        "name": name,
        "was_default": was_default,
        "default": default_now,
        "file": {
            "path": state.cfg().systems_file.display().to_string(),
            "entry_removed": file_outcome.0,
            "file_removed": file_outcome.1,
        },
        "note": if from_env {
            "该系统来自 .env 合成（无 sap_systems.toml）——运行态已卸载，重启网关后会重新出现"
        } else if file_outcome.1 {
            "配置文件已删空并移除——重启网关后回到未配置模式（.env 有连接变量则重新合成）"
        } else {
            "已热卸载，无需重启网关。注册表（registry.json）中该系统的条目保留——重新添加同名系统即可复用"
        },
    })))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetDefaultRequest {
    name: String,
}

/// `PUT /api/setup/default`：切换默认系统（无前缀路径的新目标），热生效。
pub async fn set_default_handler(
    axum::extract::State(state): axum::extract::State<SharedState>,
    headers: axum::http::HeaderMap,
    Json(body): Json<SetDefaultRequest>,
) -> Result<Json<serde_json::Value>, RfcError> {
    admin_write_gate(&state, &headers)?;
    if state.resolve(&body.name).is_none() {
        return Err(system_unknown(&state, &body.name));
    }
    state.set_default(&body.name).map_err(|e| RfcError {
        code: -1,
        status: 500,
        message: format!("切换默认系统失败: {}", e),
        key: "SETUP_INTERNAL".into(),
    })?;
    let file_updated = set_default_in_toml(state.cfg(), &body.name).map_err(|e| RfcError {
        code: -1,
        status: 500,
        message: format!("更新默认标志失败: {}", e),
        key: "SETUP_WRITE_FAILED".into(),
    })?;
    tracing::info!(system = %body.name, "setup：默认系统已切换");
    Ok(Json(serde_json::json!({
        "saved": true,
        "default": body.name,
        "file_updated": file_updated,
        "note": "已热切换，无需重启网关。无前缀路径（/api/rfc 等）此后打到该系统",
    })))
}

// ========================================================================
// OAuth authorization_code 流（v0.23）：浏览器授权 → refresh token 种子
// ========================================================================
//
// 为什么需要：BTP XSUAA 的 `binding-secret` credential 只放 client_credentials
// grant，而 trial 的 ABAP 系统拒收这种无用户身份的 token（实测 401）。ADT
// 工具（Eclipse / vscode-abap-remote-fs）靠**浏览器授权**（authorization_code）
// 拿到带用户身份的 token——本节把这条路搬进网关：
//
//   POST /api/setup/system/{n}/authorize      起流 → authorize_url
//   （浏览器打开 XSUAA 登录页）                ← 用户完成登录
//   GET  /oauth/callback?code&state           回调 → code 换 token →
//                                             refresh token 落盘 + 热注入
//
// 之后运行态自动走 adt.rs 的 refresh_token 换新（改动量为零的复用）。
// 回调不可达的兜底：浏览器地址栏仍有 ?code=…，手工 POST authorize 端点
// 带 {"code":"…"} 补完。XSUAA security descriptor 未配 redirect-uris 时
// 默认只放行 `http://localhost:*`——redirect_uri 用 localhost 字面量。

/// pending 授权流：state → 目标系统 + redirect_uri（单次使用，10min TTL）
struct PendingFlow {
    system: String,
    redirect_uri: String,
    created: std::time::Instant,
}

static PENDING: Mutex<BTreeMap<String, PendingFlow>> = Mutex::new(BTreeMap::new());
const PENDING_TTL: Duration = Duration::from_secs(600);

/// 清掉过期 pending（起流前调用；独立成函数供 TTL 测试直打）。
fn prune_pending() {
    let now = std::time::Instant::now();
    PENDING
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|_, f| now.duration_since(f.created) < PENDING_TTL);
}

/// 128-bit 授权 state：优先 /dev/urandom（macOS/Linux 部署形态），
/// 回退 RandomState（进程级 OS 熵种子）+ 时间纳秒的 xorshift 混合。
/// 单次使用 + 短 TTL + 回调门禁下，不可猜测性要求已满足。
fn generate_state_token() -> String {
    let mut bytes = [0u8; 16];
    let urandom_ok = std::fs::File::open("/dev/urandom")
        .and_then(|mut f| {
            use std::io::Read;
            f.read_exact(&mut bytes)
        })
        .is_ok();
    if !urandom_ok {
        // Windows 等无 /dev/urandom 平台的回退：多源熵混合
        use std::hash::{BuildHasher, Hasher};
        let mut acc = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9E3779B97F4A7C15);
        for chunk in bytes.chunks_mut(8) {
            acc ^= std::collections::hash_map::RandomState::new()
                .build_hasher()
                .finish();
            acc ^= acc << 13;
            acc ^= acc >> 7;
            acc ^= acc << 17;
            chunk.copy_from_slice(&acc.to_le_bytes()[..chunk.len()]);
        }
    }
    bytes.iter().map(|b| format!("{b:02X}")).collect()
}

/// 取该系统的 oauth 配置块（adt.auth 覆盖 > auth 继承，未插值原样）。
fn oauth_block_of(raw: &crate::systems::RawSystem) -> Option<&crate::systems::OAuthRaw> {
    raw.adt
        .as_ref()
        .and_then(|a| a.auth.as_ref())
        .and_then(|a| a.oauth.as_ref())
        .or_else(|| raw.auth.as_ref().and_then(|a| a.oauth.as_ref()))
}

/// 起流/补完请求体。省略整个 body = 起流；带 `code` = 手工补完
/// （回调不可达时从浏览器地址栏复制 code）。
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthorizeRequest {
    /// 回调 URL 里的 `code` 参数（手工补完路径）
    code: Option<String>,
    /// redirect_uri 覆盖（默认 `http://localhost:{端口}/oauth/callback`；
    /// XSUAA 未配 redirect-uris 时只放行 localhost 字面量）
    redirect_uri: Option<String>,
}

/// `POST /api/setup/system/{name}/authorize`（v0.23）。
///
/// 不带 body：生成 state、返回 authorize_url（浏览器打开完成登录）。
/// 带 `{"code": "…"}`：手工补完——直接换 token、落盘、热注入。
pub async fn authorize_handler(
    axum::extract::State(state): axum::extract::State<SharedState>,
    axum::extract::Path(name): axum::extract::Path<String>,
    headers: axum::http::HeaderMap,
    body: Option<Json<AuthorizeRequest>>,
) -> Result<(axum::http::StatusCode, Json<serde_json::Value>), RfcError> {
    admin_write_gate(&state, &headers)?;
    if state.resolve(&name).is_none() {
        return Err(system_unknown(&state, &name));
    }
    let raw = read_system_raw(state.cfg(), &name).map_err(|e| RfcError {
        code: -1,
        status: 500,
        message: format!("读取系统 '{name}' 配置失败: {e}"),
        key: "SETUP_READ_FAILED".into(),
    })?;
    let Some(raw) = raw else {
        return Err(system_unknown(&state, &name));
    };
    let Some(o) = oauth_block_of(&raw) else {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: format!(
                "系统 '{name}' 没有配置 oauth 鉴权块——BTP/ABAP Cloud 用 \
                 [systems.{name}.adt.auth.oauth] = {{token_url, client_id, client_secret, grant}}"
            ),
            key: "SETUP_OAUTH_NO_BLOCK".into(),
        });
    };
    if o.grant.as_deref().unwrap_or("client_credentials").trim() != "authorization_code" {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: format!(
                "系统 '{name}' 的 oauth 块未启用 authorization_code——在 oauth 块里加 \
                 grant = \"authorization_code\"（client_credentials 形态走 BTP trial 会 401，\
                 见 AGENTS.md §13）"
            ),
            key: "SETUP_OAUTH_NOT_AUTHCODE".into(),
        });
    }
    let interp = |v: &str, field: &str| -> Result<String, RfcError> {
        crate::systems::interpolate(v, &format!("systems.{name}")).map_err(|e| RfcError {
            code: -1,
            status: 500,
            message: format!("oauth.{field} 插值失败: {e}"),
            key: "SETUP_INTERNAL".into(),
        })
    };
    let token_url = interp(&o.token_url, "token_url")?;
    let client_id = interp(&o.client_id, "client_id")?;
    let client_secret = interp(&o.client_secret, "client_secret")?;

    // 手工补完路径：body 里带 code
    if let Some(Json(req)) = body {
        if let Some(code) = req.code.as_deref().map(str::trim).filter(|c| !c.is_empty()) {
            let redirect = req
                .redirect_uri
                .clone()
                .unwrap_or_else(|| default_redirect_uri(&state));
            let result = complete_authorization(
                &state,
                &name,
                &token_url,
                &client_id,
                &client_secret,
                code,
                &redirect,
            )
            .await?;
            return Ok((axum::http::StatusCode::OK, Json(result)));
        }
    }

    // 起流：state 登记 pending → authorize_url 返回给 agent / 控制台
    let redirect = default_redirect_uri(&state);
    let st = generate_state_token();
    prune_pending();
    let now = std::time::Instant::now();
    PENDING.lock().unwrap_or_else(|e| e.into_inner()).insert(
        st.clone(),
        PendingFlow {
            system: name.clone(),
            redirect_uri: redirect.clone(),
            created: now,
        },
    );
    let authorize_url = reqwest::Url::parse_with_params(
        &format!(
            "{}/oauth/authorize",
            crate::adt::oauth_token_base(&token_url)
        ),
        &[
            ("response_type", "code"),
            ("client_id", client_id.as_str()),
            ("redirect_uri", redirect.as_str()),
            ("state", st.as_str()),
        ],
    )
    .map_err(|e| RfcError {
        code: -1,
        status: 500,
        message: format!("构造 authorize_url 失败: {e}"),
        key: "SETUP_INTERNAL".into(),
    })?
    .to_string();
    tracing::info!(system = %name, "OAuth 授权流已起（等待浏览器完成登录）");
    Ok((
        axum::http::StatusCode::ACCEPTED,
        Json(serde_json::json!({
            "system": name,
            "authorize_url": authorize_url,
            "redirect_uri": redirect,
            "state": st,
            "expires_in_secs": PENDING_TTL.as_secs(),
            "next": "① 浏览器打开 authorize_url 完成 XSUAA 登录（自动回调本机网关）；\
                     ② 回调不可达（网关在远程主机）时，从浏览器地址栏复制 ?code= 的值，\
                     再 POST 本端点带 {\"code\":\"…\"} 补完",
        })),
    ))
}

/// 默认 redirect_uri：`http://localhost:{监听端口}/oauth/callback`。
/// 用 `localhost` 字面量（XSUAA 默认规则不匹配 `127.0.0.1`）；浏览器对
/// localhost 的连接会回退到 127.0.0.1 绑定，无需网关监听 0.0.0.0。
fn default_redirect_uri(state: &SharedState) -> String {
    let port = state
        .cfg()
        .listen_addr
        .rsplit_once(':')
        .and_then(|(_, p)| p.parse::<u16>().ok())
        .unwrap_or(3000);
    format!("http://localhost:{port}/oauth/callback")
}

/// authorization_code → token 的纯 HTTP 交换（不含落盘/注入——独立可测，
/// mock IdP 集成测试直打这里）。
async fn exchange_authorization_code(
    token_url: &str,
    client_id: &str,
    client_secret: &str,
    code: &str,
    redirect_uri: &str,
) -> Result<serde_json::Value, RfcError> {
    let client = reqwest::Client::builder()
        .timeout(TEST_TIMEOUT)
        .build()
        .map_err(|e| RfcError {
            code: -1,
            status: 500,
            message: format!("HTTP 客户端构建失败: {e}"),
            key: "SETUP_INTERNAL".into(),
        })?;
    let resp = client
        .post(crate::adt::oauth_token_endpoint(token_url))
        .basic_auth(client_id, Some(client_secret))
        .header("Accept", "application/json")
        .form(&[
            ("grant_type", "authorization_code".to_string()),
            ("code", code.to_string()),
            ("redirect_uri", redirect_uri.to_string()),
        ])
        .send()
        .await
        .map_err(|e| RfcError {
            code: -1,
            status: 502,
            message: format!("token 端点不可达: {e}"),
            key: "ADT_OAUTH_EXCHANGE".into(),
        })?;
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(RfcError {
            code: -1,
            status: if status.as_u16() == 400 || status.as_u16() == 401 {
                401
            } else {
                502
            },
            message: format!(
                "authorization_code 换 token 失败（HTTP {}）——code 一次性且 10 分钟内有效，\
                 重新起流再授权。XSUAA 响应: {}",
                status.as_u16(),
                crate::explore::first_line(&body)
            ),
            key: "ADT_OAUTH_EXCHANGE".into(),
        });
    }
    serde_json::from_str(&body).map_err(|e| RfcError {
        code: -1,
        status: 502,
        message: format!("token 响应不是 JSON: {e}"),
        key: "ADT_OAUTH_EXCHANGE".into(),
    })
}

/// code → token 换取 + 落盘 + 热注入（起流回调与手工补完共用）。
async fn complete_authorization(
    state: &SharedState,
    name: &str,
    token_url: &str,
    client_id: &str,
    client_secret: &str,
    code: &str,
    redirect_uri: &str,
) -> Result<serde_json::Value, RfcError> {
    let data = exchange_authorization_code(token_url, client_id, client_secret, code, redirect_uri)
        .await?;
    let access = data
        .get("access_token")
        .and_then(|v| v.as_str())
        .ok_or_else(|| RfcError {
            code: -1,
            status: 502,
            message: "token 响应缺少 access_token".into(),
            key: "ADT_OAUTH_EXCHANGE".into(),
        })?
        .to_string();
    let refresh = data
        .get("refresh_token")
        .and_then(|v| v.as_str())
        .ok_or_else(|| RfcError {
            code: -1,
            status: 502,
            message: "token 响应缺少 refresh_token——authorization_code 流必须能拿到 \
                      refresh token 才能静默续期（检查 credential-type 配置）"
                .into(),
            key: "ADT_OAUTH_EXCHANGE".into(),
        })?
        .to_string();
    // 授权用户：JWT payload 的 sub（仅展示用，不验签——验签是 XSUAA 的事）
    let user = jwt_sub(&access);
    crate::oauth_state::record_authorization(name, &refresh, user.as_deref()).map_err(|e| {
        RfcError {
            code: -1,
            status: 500,
            message: format!("refresh token 落盘失败: {e}"),
            key: "SETUP_WRITE_FAILED".into(),
        }
    })?;
    // 热注入运行中的端点（无需重启/重载——种子直接进内存缓存）
    let seeded = state
        .resolve(name)
        .and_then(|h| h.adt.clone())
        .map(|ep| ep.seed_oauth_refresh(Some(refresh)))
        .unwrap_or(false);
    // 授权完成即复位探测静默标记（needs_reauth）——下一轮周期探测自动
    // 恢复打 ADT；若 token 仍被拒会再次置位并告警一次。
    if let Some(h) = state.resolve(name) {
        h.set_needs_reauth(false);
    }
    tracing::info!(
        system = %name,
        user = user.as_deref().unwrap_or("?"),
        seeded,
        "OAuth authorization_code 授权完成（refresh token 已落盘并注入）"
    );
    Ok(serde_json::json!({
        "authorized": true,
        "system": name,
        "user": user,
        "seeded": seeded,
        "note": if seeded {
            "refresh token 已热注入运行端点并落盘——后续 ADT 调用自动用它换新 access token"
        } else {
            "refresh token 已落盘；该系统 ADT 端点未启用或非 authcode 形态——下次系统重建时自动水合"
        },
    }))
}

/// 解 JWT payload 的 `sub`（无验签；解析失败返回 None——仅展示字段）。
fn jwt_sub(token: &str) -> Option<String> {
    use base64::Engine as _;
    let payload = token.split('.').nth(1)?;
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('='))
        .ok()?;
    let v: serde_json::Value = serde_json::from_slice(&decoded).ok()?;
    v.get("sub").and_then(|s| s.as_str()).map(str::to_string)
}

#[derive(Debug, Deserialize, Default)]
pub struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
    error_description: Option<String>,
}

/// OAuth 回调落地页（双语并列：回调由 XSUAA 重定向发起，Accept-Language
/// 不可控——中文主行 + 英文副行对所有访客都可读）。视觉与首页/配置台同一
/// 设计语言：蓝图网格 + 渐变光晕 + 毛玻璃卡片 + Space Grotesk。
/// `detail`/`user` 是外部输入（XSUAA 回传/令牌元数据），一律转义后再进 HTML。
fn esc_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn callback_page_shell(
    icon_cls: &str,
    icon_svg: &str,
    title_zh: &str,
    sub: &str,
    body: &str,
) -> String {
    let title_all = if icon_cls == "ok" {
        "授权完成 · Authorized"
    } else {
        "授权失败 · Failed"
    };
    format!(
        r#"<!DOCTYPE html>
<html lang="zh-CN">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>{title_all}</title>
<link href="https://fonts.googleapis.com/css2?family=Space+Grotesk:wght@600;700&family=JetBrains+Mono:wght@500;700&display=swap" rel="stylesheet"/>
<style>
*{{box-sizing:border-box;margin:0}}
body{{min-height:100vh;display:flex;align-items:center;justify-content:center;padding:24px;
  background-color:#f7f9fb;
  background-image:
    radial-gradient(circle at 15% 10%, rgba(6,182,212,.10) 0%, transparent 40%),
    radial-gradient(circle at 85% 90%, rgba(156,72,234,.10) 0%, transparent 40%),
    linear-gradient(to bottom, rgba(109,121,125,.06) 1px, transparent 1px),
    linear-gradient(to right, rgba(109,121,125,.06) 1px, transparent 1px);
  background-size:auto,auto,24px 24px,24px 24px;
  font-family:'Space Grotesk',-apple-system,'Segoe UI',sans-serif;color:#191c1e}}
.card{{width:100%;max-width:430px;background:rgba(255,255,255,.85);backdrop-filter:blur(16px);
  border:1px solid rgba(226,232,240,.6);border-radius:10px;padding:36px 32px;text-align:center;
  box-shadow:0 8px 30px rgba(25,28,30,.06)}}
.icon{{width:60px;height:60px;border-radius:50%;display:flex;align-items:center;justify-content:center;margin:0 auto 16px}}
.icon.ok{{background:#e6f4ea}}.icon.err{{background:#fdecea}}
h1{{font-size:21px;font-weight:700;letter-spacing:-.01em}}
.sub{{font-size:13px;color:#6d797d;margin-top:6px}}
.meta{{margin-top:20px;background:#f2f4f6;border-radius:8px;padding:12px 14px;text-align:left;
  font-family:'JetBrains Mono',monospace;font-size:12px;line-height:1.5;color:#3d494c}}
.row{{display:flex;justify-content:space-between;gap:12px;padding:3px 0}}
.row span{{color:#6d797d;white-space:nowrap}}
.row b{{font-weight:700;color:#191c1e;word-break:break-all;text-align:right}}
.detail{{margin-top:20px;background:#fdecea;border:1px solid #f3b4b4;border-radius:8px;padding:12px 14px;text-align:left;
  font-family:'JetBrains Mono',monospace;font-size:12px;line-height:1.6;color:#8a1a1a;word-break:break-all}}
.hint{{margin-top:12px;background:#f2f4f6;border-radius:8px;padding:12px 14px;text-align:left;
  font-family:'JetBrains Mono',monospace;font-size:11px;line-height:1.6;color:#6d797d;word-break:break-all}}
.btns{{margin-top:22px;display:flex;gap:10px;justify-content:center;flex-wrap:wrap}}
.btn{{display:inline-block;padding:8px 18px;border-radius:6px;font-size:13px;font-weight:700;cursor:pointer;text-decoration:none;
  font-family:'JetBrains Mono',monospace;transition:opacity .15s,background .15s;border:1px solid transparent}}
.btn-primary{{background:#00687a;color:#fff;border-color:#00687a}}.btn-primary:hover{{opacity:.9}}
.btn-ghost{{background:#fff;color:#00687a;border-color:rgba(188,201,205,.8)}}.btn-ghost:hover{{background:#eceef0}}
</style>
</head>
<body>
<div class="card">
  <div class="icon {icon_cls}">{icon_svg}</div>
  <h1>{title_zh}</h1>
  <div class="sub">{sub}</div>
  {body}
</div>
</body>
</html>"#
    )
}

/// 授权成功页：展示系统名与用户（来自令牌元数据），提供关窗与配置台入口。
fn callback_ok_html(system: &str, user: Option<&str>) -> String {
    let icon = r##"<svg viewBox="0 0 24 24" width="30" height="30"><path d="M5 12.5l4.2 4.2L19 7" fill="none" stroke="#2e7d32" stroke-width="2.6" stroke-linecap="round" stroke-linejoin="round"/></svg>"##;
    let user_row = user
        .map(|u| {
            format!(
                r#"<div class="row"><span>用户 User</span><b>{}</b></div>"#,
                esc_html(u)
            )
        })
        .unwrap_or_default();
    let body = format!(
        r#"<div class="meta">
  <div class="row"><span>系统 System</span><b>{sys}</b></div>
  {user_row}
  <div class="row"><span>refresh token</span><b>已保存 · stored</b></div>
</div>
<div class="btns">
  <button class="btn btn-primary" onclick="window.close()">关闭窗口 Close</button>
  <a class="btn btn-ghost" href="/setup">打开配置台 Console →</a>
</div>"#,
        sys = esc_html(system),
        user_row = user_row
    );
    callback_page_shell(
        "ok",
        icon,
        "授权完成，可以关闭此窗口",
        "Authorization complete — the gateway renews the token automatically, no further login needed",
        &body,
    )
}

/// 授权失败页：详情与兜底路径（外部输入转义，见 esc_html 注释）。
fn callback_error_html(detail: &str, hint: &str) -> String {
    let icon = r##"<svg viewBox="0 0 24 24" width="30" height="30"><path d="M7 7l10 10M17 7L7 17" fill="none" stroke="#ba1a1a" stroke-width="2.6" stroke-linecap="round"/></svg>"##;
    let body = format!(
        r#"<div class="detail">{detail}</div>
<div class="hint">{hint}</div>
<div class="btns">
  <a class="btn btn-ghost" href="/setup">打开配置台 Open console →</a>
</div>"#,
        detail = esc_html(detail),
        hint = esc_html(hint)
    );
    callback_page_shell(
        "err",
        icon,
        "授权失败",
        "Authorization failed — check the details below and retry",
        &body,
    )
}

/// `GET /oauth/callback`（公开路由；浏览器重定向带不了 Bearer——安全靠
/// 单次 state：10min TTL、用后即焚、unknown 即拒）。
///
/// 未鉴权部署追加 Host 回环检查（同 admin 门姿态）；鉴权部署放行
/// （state 已是比 Host 更强的防护）。授权失败页给出手工补完路径。
pub async fn oauth_callback_handler(
    axum::extract::State(state): axum::extract::State<SharedState>,
    axum::extract::Query(q): axum::extract::Query<CallbackQuery>,
    headers: axum::http::HeaderMap,
) -> axum::response::Html<String> {
    const MANUAL_HINT: &str = "兜底路径：重新 POST /api/setup/system/{name}/authorize 起流，\
         浏览器登录后从地址栏复制 ?code= 的值，再 POST 同端点带 {\"code\":\"…\"}";
    let fail = |detail: &str| axum::response::Html(callback_error_html(detail, MANUAL_HINT));

    // 未鉴权部署：Host 必须回环（与 config/admin 写门同一防线）
    if !crate::auth::is_enabled() && !is_forced() && !host_header_is_loopback(&headers) {
        return fail("请求 Host 不是本机回环地址——回调只接受本机浏览器");
    }
    if let Some(err) = q.error.as_deref() {
        return fail(&format!(
            "XSUAA 返回错误 {err}: {}",
            q.error_description.as_deref().unwrap_or("")
        ));
    }
    let (Some(code), Some(st)) = (
        q.code.as_deref().map(str::trim),
        q.state.as_deref().map(str::trim),
    ) else {
        return fail("缺少 code/state 参数");
    };
    // 单次取出：unknown/过期即拒（重放与猜测都无意义）
    let Some(flow) = PENDING.lock().unwrap_or_else(|e| e.into_inner()).remove(st) else {
        return fail("state 无效或已过期（10 分钟有效期，单次使用）");
    };
    // 凭据从 toml 重新解析（pending 只存系统名与 redirect_uri，不存密钥——
    // state 的泄露面不扩大到密钥生命周期）。中途被删/改 → 干净报错。
    let creds = match oauth_creds_of(&state, &flow.system) {
        Ok(c) => c,
        Err(e) => return fail(&e),
    };
    match complete_authorization(
        &state,
        &flow.system,
        &creds.0,
        &creds.1,
        &creds.2,
        code,
        &flow.redirect_uri,
    )
    .await
    {
        Ok(_) => {
            tracing::info!(system = %flow.system, "OAuth 回调授权成功");
            let user = crate::oauth_state::entry_info(&flow.system).and_then(|(u, _)| u);
            axum::response::Html(callback_ok_html(&flow.system, user.as_deref()))
        }
        Err(e) => fail(&format!("{}（{}）", e.message, e.key)),
    }
}

/// 回调完成时从 toml 重新解析该系统的 oauth 凭据（起流后配置被删/改的
/// 中途失效也要有干净的失败面）。返回 (token_url, client_id, client_secret)。
fn oauth_creds_of(state: &SharedState, system: &str) -> Result<(String, String, String), String> {
    let ctx = format!("systems.{system}");
    read_system_raw(state.cfg(), system)
        .map_err(|e| format!("读取系统 '{system}' 配置失败: {e}"))?
        .and_then(|r| oauth_block_of(&r).cloned())
        .ok_or_else(|| format!("系统 '{system}' 的 oauth 配置块已消失（授权流起后配置被删/改）"))
        .and_then(|o| {
            Ok((
                crate::systems::interpolate(&o.token_url, &ctx)
                    .map_err(|e| format!("token_url 插值失败: {e}"))?,
                crate::systems::interpolate(&o.client_id, &ctx)
                    .map_err(|e| format!("client_id 插值失败: {e}"))?,
                crate::systems::interpolate(&o.client_secret, &ctx)
                    .map_err(|e| format!("client_secret 插值失败: {e}"))?,
            ))
        })
}

/// 404 SYSTEM_UNKNOWN（与 ScopeService 的未知系统错误同键同形）。
fn system_unknown(state: &SharedState, name: &str) -> RfcError {
    RfcError {
        code: -1,
        status: 404,
        message: format!(
            "系统 '{}' 不存在（可用: {}）",
            name,
            state.names().join(", ")
        ),
        key: "SYSTEM_UNKNOWN".into(),
    }
}

/// 原始系统条目的响应 JSON（编辑预填）。**密码永不回显**：引用形态给
/// `passwd.ref`，其余给 `passwd.set`。`default` 取运行态（隐式默认对 toml
/// 不可见）。
fn system_raw_json(
    name: &str,
    raw: &RawSystem,
    state: &SharedState,
    from_toml: bool,
) -> serde_json::Value {
    let runtime_default = state.default().map(|d| d.name == name).unwrap_or(false);
    // auth 块：密码/票据永不回显——值含 ${VAR} 给 ref，否则只给"已设置"
    let mask_str = |v: &Option<String>| match v {
        Some(p) if p.contains("${") => serde_json::json!({"ref": p}),
        Some(_) => serde_json::json!({"set": true}),
        None => serde_json::json!({"set": false}),
    };
    let auth = raw.auth.as_ref().map(|a| {
        serde_json::json!({
            "basic": a.basic.as_ref().map(|b| serde_json::json!({
                "user": b.user, "passwd": mask_str(&Some(b.passwd.clone())),
            })),
            "sso2": a.sso2.as_ref().map(|t| serde_json::json!({
                "ticket": mask_str(&Some(t.ticket.clone())),
            })),
            "oauth": a.oauth.as_ref().map(|o| oauth_json(o, &mask_str)),
            "plugin": a.plugin.as_ref().map(|p| serde_json::json!({
                "command": p.command, "params": p.params,
                "cache_secs": p.cache_secs,
            })),
            "snc": a.snc,
        })
    });
    let adt = raw.adt.as_ref().map(|a| {
        serde_json::json!({
            "base_url": a.base_url,
            "auth": a.auth.as_ref().map(|aa| serde_json::json!({
                "basic": aa.basic.as_ref().map(|b| serde_json::json!({
                    "user": b.user, "passwd": mask_str(&Some(b.passwd.clone())),
                })),
                "sso2": aa.sso2.as_ref().map(|t| serde_json::json!({
                    "ticket": mask_str(&Some(t.ticket.clone())),
                })),
                "oauth": aa.oauth.as_ref().map(|o| oauth_json(o, &mask_str)),
                "plugin": aa.plugin.as_ref().map(|p| serde_json::json!({
                    "command": p.command, "params": p.params,
                    "cache_secs": p.cache_secs,
                })),
                "snc": aa.snc,
            })),
            "tls": a.tls,
        })
    });
    // OAuth 授权状态（authcode 形态才有授权概念；client_credentials 只报 grant）
    let oauth_status = oauth_block_of(raw).map(|o| {
        let grant = o.grant.as_deref().unwrap_or("client_credentials").trim();
        if grant == "authorization_code" {
            let (user, at) = crate::oauth_state::entry_info(name).unwrap_or((None, None));
            // 运行态静默标记（refresh token 被 XSUAA 拒收后置位）——页面据此
            // 区分「已授权」与「已授权但 token 失效需重授权」，轮询以此判定完成
            let needs_reauth = state
                .resolve(name)
                .map(|h| h.needs_reauth())
                .unwrap_or(false);
            serde_json::json!({
                "grant": "authorization_code",
                "authorized": crate::oauth_state::entry_info(name).is_some(),
                "needs_reauth": needs_reauth,
                "user": user,
                "authorized_at": at,
                "authorize_hint": "POST /api/setup/system/{name}/authorize",
            })
        } else {
            serde_json::json!({"grant": "client_credentials"})
        }
    });
    serde_json::json!({
        "name": name,
        "default": runtime_default,
        "ashost": raw.ashost,
        "sysnr": raw.sysnr,
        "client": raw.client,
        "lang": raw.lang,
        "auth": auth,
        "adt": adt,
        "oauth": oauth_status,
        "pool_size": raw.pool_size,
        "idle_validate_secs": raw.idle_validate_secs,
        "request_timeout_secs": raw.request_timeout_secs,
        "read_only": raw.read_only,
        "conn": raw.conn,
        "source": if from_toml { "toml" } else { "env_synthetic" },
    })
}

/// oauth 块的回显渲染（secret 掩码；oauth 之前没进 GET 响应——编辑预填会
/// 丢块，v0.23 补上）。
fn oauth_json(
    o: &crate::systems::OAuthRaw,
    mask: &dyn Fn(&Option<String>) -> serde_json::Value,
) -> serde_json::Value {
    serde_json::json!({
        "token_url": o.token_url,
        "client_id": o.client_id,
        "client_secret": mask(&Some(o.client_secret.clone())),
        "grant": o.grant,
    })
}

// ========================================================================
// toml 落盘
// ========================================================================

/// 把系统写入 `sap_systems.toml`（读改写合并）。
///
/// - 文件已存在 → 解析为 `toml::Value` 原地插入（其他系统的未知字段保留）；
/// - 新建 → 带注释头；若当前是"环境变量合成单系统"运行态，把该系统一并
///   写入（返回 true）——否则首写 toml 后重启，env 系统会静默消失。
/// - `new_is_default` → 其他系统的 `default` 标志清掉（文件与运行态一致）。
fn write_system_to_toml(
    cfg: &crate::config::AppConfig,
    spec: &SystemSpec,
    raw: &RawSystem,
    new_is_default: bool,
) -> Result<bool, String> {
    let _guard = FILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let path = &cfg.systems_file;

    let (mut root, file_existed) = if path.exists() {
        let content = std::fs::read_to_string(path).map_err(|e| format!("读取失败: {}", e))?;
        let root: toml::Value =
            toml::from_str(&content).map_err(|e| format!("解析失败（文件被改坏?）: {}", e))?;
        (root, true)
    } else {
        (toml::Value::Table(Default::default()), false)
    };

    let root_table = root
        .as_table_mut()
        .ok_or_else(|| "文件根不是 toml 表".to_string())?;
    let systems = root_table
        .entry("systems".to_string())
        .or_insert_with(|| toml::Value::Table(Default::default()));
    let systems = systems
        .as_table_mut()
        .ok_or_else(|| "[systems] 不是 toml 表".to_string())?;

    // 环境变量合成的存量系统首写时一并落盘（保持重启前后系统集合一致）
    let mut persisted_env = false;
    if !file_existed {
        if let Some(env_spec) = crate::systems::synth_env_spec(cfg) {
            systems.insert(
                env_spec.name.clone(),
                spec_to_table(&env_spec, !new_is_default),
            );
            persisted_env = true;
        }
    }

    // 新系统成为默认 → 清掉文件里其他系统的 default 标志
    if new_is_default {
        for (_, v) in systems.iter_mut() {
            if let Some(t) = v.as_table_mut() {
                t.remove("default");
            }
        }
    }
    systems.insert(spec.name.clone(), raw_to_table(raw, new_is_default));

    let mut out = String::new();
    if !file_existed {
        out.push_str("# sap_systems.toml —— sap-for-agents 多系统配置\n");
        out.push_str(
            "# 由 setup API 生成（POST /api/setup/system）；手工编辑本文件后重启网关生效。\n",
        );
        out.push_str("# 字段说明见 sap_systems.toml.example 或 README。\n\n");
    }
    let body = toml::to_string_pretty(&root).map_err(|e| format!("序列化失败: {}", e))?;
    out.push_str(&body);
    crate::config::write_private_file(path, &out)?;
    Ok(persisted_env)
}

/// 读取一个系统的原始 toml 条目（编辑预填/半更新合并用；**不解析密码**）。
/// toml 不存在时回退 `.env` 合成系统的等价 RawSystem（同名才命中）。
fn read_system_raw(
    cfg: &crate::config::AppConfig,
    name: &str,
) -> Result<Option<RawSystem>, String> {
    let _guard = FILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if !cfg.systems_file.exists() {
        return Ok(crate::systems::synth_env_spec(cfg)
            .filter(|s| s.name == name)
            .map(|s| spec_to_raw(&s)));
    }
    let content =
        std::fs::read_to_string(&cfg.systems_file).map_err(|e| format!("读取失败: {}", e))?;
    let file: crate::systems::SystemsFile =
        toml::from_str(&content).map_err(|e| format!("解析失败（文件被改坏?）: {}", e))?;
    Ok(file.systems.get(name).cloned())
}

/// resolved [`SystemSpec`] 反解为原始形态（`.env` 合成系统的读取/合并场景；
/// conn 透传键的原始大小写在解析期已丢失——以大写键写回，语义等价）。
fn spec_to_raw(spec: &SystemSpec) -> RawSystem {
    let get = |k: &str| {
        spec.conn_params
            .iter()
            .find(|(pk, _)| *pk == k)
            .map(|(_, v)| v.clone())
    };
    let mut conn = BTreeMap::new();
    for (k, v) in &spec.conn_params {
        if !matches!(
            *k,
            "ASHOST" | "SYSNR" | "CLIENT" | "USER" | "PASSWD" | "LANG"
        ) {
            conn.insert(k.to_string(), v.clone());
        }
    }
    // auth 反解：basic 的 passwd 优先用引用形态（`${VAR}` 不落明文）；
    // snc 各字段原样。sso2/plugin 形态的 spec 里已是插值后的明文——
    // 环境合成系统只有 basic，这里走不到；toml 来源的 spec 反解从不发生
    //（toml 系统读回走 read_system_raw 的原始文件）。
    let (basic_user, basic_passwd) = spec
        .auth
        .primary
        .basic_ref()
        .map(|(u, p)| (Some(u.to_string()), Some(p.to_string())))
        .unwrap_or((get("USER"), get("PASSWD")));
    let auth = crate::systems::AuthRaw {
        basic: Some(crate::systems::BasicRaw {
            user: basic_user.unwrap_or_default(),
            passwd: spec.passwd_ref.clone().or(basic_passwd).unwrap_or_default(),
        }),
        sso2: None,
        plugin: None,
        oauth: None,
        snc: spec.auth.snc.as_ref().map(|sn| crate::systems::SncRaw {
            qop: sn.qop.clone(),
            myname: sn.myname.clone(),
            partnername: sn.partnername.clone(),
            lib: sn.lib.clone(),
        }),
    };
    // adt 反解：仅 env 合成系统走这里（toml 系统读回走原始文件）
    let adt = spec.adt.as_ref().map(|a| crate::systems::AdtRaw {
        base_url: a.base_url.clone(),
        auth: a.auth.as_ref().map(|aa| crate::systems::AuthRaw {
            basic: aa
                .primary
                .basic_ref()
                .map(|(u, p)| crate::systems::BasicRaw {
                    user: u.to_string(),
                    passwd: p.to_string(),
                }),
            sso2: None,
            plugin: None,
            oauth: None,
            snc: aa.snc.as_ref().map(|sn| crate::systems::SncRaw {
                qop: sn.qop.clone(),
                myname: sn.myname.clone(),
                partnername: sn.partnername.clone(),
                lib: sn.lib.clone(),
            }),
        }),
        tls: a.tls.as_ref().map(|t| crate::systems::TlsRaw {
            cert: t.cert.clone(),
            key: t.key.clone(),
            ca: t.ca.clone(),
        }),
    });
    RawSystem {
        ashost: get("ASHOST"),
        sysnr: get("SYSNR"),
        client: get("CLIENT"),
        lang: get("LANG"),
        auth: Some(auth),
        adt,
        default: spec.is_default,
        pool_size: spec.pool_size,
        idle_validate_secs: spec.idle_validate.map(|d| d.as_secs()),
        request_timeout_secs: spec.request_timeout.map(|d| d.as_secs()),
        read_only: spec.read_only,
        policy: spec.policy.clone(),
        conn,
    }
}

/// 从 `sap_systems.toml` 删除一个系统条目；删空则整个文件移除（重启后回到
/// 未配置/`.env` 合成模式）。返回 (条目是否删除, 文件是否被整体移除)；
/// 文件不存在或条目不在 → (false, false)。进程内互斥（同 [`FILE_LOCK`]）。
fn remove_system_from_toml(
    cfg: &crate::config::AppConfig,
    name: &str,
) -> Result<(bool, bool), String> {
    let _guard = FILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let path = &cfg.systems_file;
    if !path.exists() {
        return Ok((false, false));
    }
    let content = std::fs::read_to_string(path).map_err(|e| format!("读取失败: {}", e))?;
    let mut root: toml::Value =
        toml::from_str(&content).map_err(|e| format!("解析失败（文件被改坏?）: {}", e))?;
    let Some(systems) = root.get_mut("systems").and_then(|v| v.as_table_mut()) else {
        return Err("文件没有 [systems] 表".into());
    };
    if systems.remove(name).is_none() {
        return Ok((false, false));
    }
    if systems.is_empty() {
        std::fs::remove_file(path).map_err(|e| format!("移除空配置文件失败: {}", e))?;
        return Ok((true, true));
    }
    let body = toml::to_string_pretty(&root).map_err(|e| format!("序列化失败: {}", e))?;
    crate::config::write_private_file(path, &body)?;
    Ok((true, false))
}

/// 重写 toml 的 `default` 标志：只保留 `name` 的 `default = true`，其余清除。
/// 文件不存在（`.env` 合成运行态恒单系统默认）→ 返回 false 无操作。
/// 返回文件是否被实际改写。
fn set_default_in_toml(cfg: &crate::config::AppConfig, name: &str) -> Result<bool, String> {
    let _guard = FILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let path = &cfg.systems_file;
    if !path.exists() {
        return Ok(false);
    }
    let content = std::fs::read_to_string(path).map_err(|e| format!("读取失败: {}", e))?;
    let mut root: toml::Value =
        toml::from_str(&content).map_err(|e| format!("解析失败（文件被改坏?）: {}", e))?;
    let Some(systems) = root.get_mut("systems").and_then(|v| v.as_table_mut()) else {
        return Err("文件没有 [systems] 表".into());
    };
    let mut changed = false;
    for (k, v) in systems.iter_mut() {
        let Some(t) = v.as_table_mut() else {
            continue;
        };
        let is_target = k == name;
        let marked = t.get("default").and_then(|d| d.as_bool()).unwrap_or(false);
        if is_target && !marked {
            t.insert("default".into(), toml::Value::Boolean(true));
            changed = true;
        } else if !is_target && marked {
            t.remove("default");
            changed = true;
        }
    }
    if changed {
        let body = toml::to_string_pretty(&root).map_err(|e| format!("序列化失败: {}", e))?;
        crate::config::write_private_file(path, &body)?;
    }
    Ok(changed)
}

/// 请求体的原始字段 → toml 表（保留 `${VAR}` 原样；只写显式提供的键）。
/// oauth 块的 toml 序列化（`raw_to_table` 之前漏了 oauth——API 写入会把
/// oauth 块静默丢弃，手工 toml 才能配 BTP；v0.23 补上）。
fn oauth_table(o: &crate::systems::OAuthRaw) -> toml::Value {
    let mut ot = toml::map::Map::new();
    ot.insert("token_url".into(), toml::Value::from(o.token_url.clone()));
    ot.insert("client_id".into(), toml::Value::from(o.client_id.clone()));
    ot.insert(
        "client_secret".into(),
        toml::Value::from(o.client_secret.clone()),
    );
    if let Some(g) = &o.grant {
        ot.insert("grant".into(), toml::Value::from(g.clone()));
    }
    if let Some(u) = &o.user {
        ot.insert("user".into(), toml::Value::from(u.clone()));
    }
    if let Some(p) = &o.passwd {
        ot.insert("passwd".into(), toml::Value::from(p.clone()));
    }
    toml::Value::Table(ot)
}

fn raw_to_table(raw: &RawSystem, is_default: bool) -> toml::Value {
    fn put_str(t: &mut toml::map::Map<String, toml::Value>, k: &str, v: &Option<String>) {
        if let Some(v) = v {
            t.insert(k.to_string(), toml::Value::from(v.clone()));
        }
    }
    let mut t = toml::map::Map::new();
    put_str(&mut t, "ashost", &raw.ashost);
    put_str(&mut t, "sysnr", &raw.sysnr);
    put_str(&mut t, "client", &raw.client);
    put_str(&mut t, "lang", &raw.lang);
    if let Some(n) = raw.pool_size {
        t.insert("pool_size".into(), toml::Value::Integer(n as i64));
    }
    if let Some(n) = raw.idle_validate_secs {
        t.insert("idle_validate_secs".into(), toml::Value::Integer(n as i64));
    }
    if let Some(n) = raw.request_timeout_secs {
        t.insert(
            "request_timeout_secs".into(),
            toml::Value::Integer(n as i64),
        );
    }
    // auth 块：嵌套表原样落盘（${VAR} 引用形态保持原样）
    if let Some(auth) = &raw.auth {
        let mut a = toml::map::Map::new();
        if let Some(b) = &auth.basic {
            let mut bt = toml::map::Map::new();
            bt.insert("user".into(), toml::Value::from(b.user.clone()));
            bt.insert("passwd".into(), toml::Value::from(b.passwd.clone()));
            a.insert("basic".into(), toml::Value::Table(bt));
        }
        if let Some(t) = &auth.sso2 {
            let mut tt = toml::map::Map::new();
            tt.insert("ticket".into(), toml::Value::from(t.ticket.clone()));
            a.insert("sso2".into(), toml::Value::Table(tt));
        }
        if let Some(p) = &auth.plugin {
            let mut pt = toml::map::Map::new();
            pt.insert("command".into(), toml::Value::from(p.command.clone()));
            if !p.params.is_empty() {
                let mut pp = toml::map::Map::new();
                for (k, v) in &p.params {
                    pp.insert(k.clone(), toml::Value::from(v.clone()));
                }
                pt.insert("params".into(), toml::Value::Table(pp));
            }
            if let Some(c) = p.cache_secs {
                pt.insert("cache_secs".into(), toml::Value::Integer(c as i64));
            }
            a.insert("plugin".into(), toml::Value::Table(pt));
        }
        if let Some(o) = &auth.oauth {
            a.insert("oauth".into(), oauth_table(o));
        }
        if let Some(s) = &auth.snc {
            let mut st = toml::map::Map::new();
            put_str(&mut st, "qop", &s.qop);
            put_str(&mut st, "myname", &s.myname);
            put_str(&mut st, "partnername", &s.partnername);
            put_str(&mut st, "lib", &s.lib);
            a.insert("snc".into(), toml::Value::Table(st));
        }
        t.insert("auth".into(), toml::Value::Table(a));
    }
    // adt 块
    if let Some(adt) = &raw.adt {
        let mut d = toml::map::Map::new();
        put_str(&mut d, "base_url", &adt.base_url);
        if let Some(auth) = &adt.auth {
            let mut a = toml::map::Map::new();
            if let Some(b) = &auth.basic {
                let mut bt = toml::map::Map::new();
                bt.insert("user".into(), toml::Value::from(b.user.clone()));
                bt.insert("passwd".into(), toml::Value::from(b.passwd.clone()));
                a.insert("basic".into(), toml::Value::Table(bt));
            }
            if let Some(t) = &auth.sso2 {
                let mut tt = toml::map::Map::new();
                tt.insert("ticket".into(), toml::Value::from(t.ticket.clone()));
                a.insert("sso2".into(), toml::Value::Table(tt));
            }
            if let Some(p) = &auth.plugin {
                let mut pt = toml::map::Map::new();
                pt.insert("command".into(), toml::Value::from(p.command.clone()));
                if !p.params.is_empty() {
                    let mut pp = toml::map::Map::new();
                    for (k, v) in &p.params {
                        pp.insert(k.clone(), toml::Value::from(v.clone()));
                    }
                    pt.insert("params".into(), toml::Value::Table(pp));
                }
                if let Some(c) = p.cache_secs {
                    pt.insert("cache_secs".into(), toml::Value::Integer(c as i64));
                }
                a.insert("plugin".into(), toml::Value::Table(pt));
            }
            if let Some(o) = &auth.oauth {
                a.insert("oauth".into(), oauth_table(o));
            }
            if let Some(s) = &auth.snc {
                let mut st = toml::map::Map::new();
                put_str(&mut st, "qop", &s.qop);
                put_str(&mut st, "myname", &s.myname);
                put_str(&mut st, "partnername", &s.partnername);
                put_str(&mut st, "lib", &s.lib);
                a.insert("snc".into(), toml::Value::Table(st));
            }
            d.insert("auth".into(), toml::Value::Table(a));
        }
        if let Some(tls) = &adt.tls {
            let mut tt = toml::map::Map::new();
            tt.insert("cert".into(), toml::Value::from(tls.cert.clone()));
            put_str(&mut tt, "key", &tls.key);
            put_str(&mut tt, "ca", &tls.ca);
            d.insert("tls".into(), toml::Value::Table(tt));
        }
        t.insert("adt".into(), toml::Value::Table(d));
    }
    if let Some(b) = raw.read_only {
        t.insert("read_only".into(), toml::Value::Boolean(b));
    }
    if !raw.conn.is_empty() {
        let mut conn = toml::map::Map::new();
        for (k, v) in &raw.conn {
            conn.insert(k.clone(), toml::Value::from(v.clone()));
        }
        t.insert("conn".into(), toml::Value::Table(conn));
    }
    if is_default {
        t.insert("default".into(), toml::Value::Boolean(true));
    }
    toml::Value::Table(t)
}

/// resolved 的 [`SystemSpec`] → toml 表（env 合成系统落盘用；字段从
/// conn_params 反解，ADT 覆盖按原语义写回）。
fn spec_to_table(spec: &SystemSpec, is_default: bool) -> toml::Value {
    let mut t = toml::map::Map::new();
    let get = |k: &str| {
        spec.conn_params
            .iter()
            .find(|(pk, _)| *pk == k)
            .map(|(_, v)| v.clone())
    };
    for (key, sdk_key) in [
        ("ashost", "ASHOST"),
        ("sysnr", "SYSNR"),
        ("client", "CLIENT"),
        ("user", "USER"),
        ("lang", "LANG"),
    ] {
        if let Some(v) = get(sdk_key) {
            t.insert(key.into(), toml::Value::from(v));
        }
    }
    // auth 块：basic 的密码优先用引用形态（passwd_ref = ${SAP_PASSWD}，
    // 避免 env 解析值落明文——2026-11-05 审计 P1）；snc 原样。
    {
        let mut a = toml::map::Map::new();
        let mut bt = toml::map::Map::new();
        bt.insert(
            "user".into(),
            toml::Value::from(get("USER").unwrap_or_default()),
        );
        bt.insert(
            "passwd".into(),
            toml::Value::from(
                spec.passwd_ref
                    .clone()
                    .or_else(|| get("PASSWD"))
                    .unwrap_or_default(),
            ),
        );
        a.insert("basic".into(), toml::Value::Table(bt));
        if let Some(snc) = &spec.auth.snc {
            let mut st = toml::map::Map::new();
            for (k, v) in [
                ("qop", &snc.qop),
                ("myname", &snc.myname),
                ("partnername", &snc.partnername),
                ("lib", &snc.lib),
            ] {
                if let Some(v) = v {
                    st.insert(k.into(), toml::Value::from(v.clone()));
                }
            }
            a.insert("snc".into(), toml::Value::Table(st));
        }
        t.insert("auth".into(), toml::Value::Table(a));
    }
    // adt 块：env 合成系统只在 ADT 凭据与连接凭据**不同**时带 adt.auth 覆盖；
    // base_url 语义 None=推导（不写）、Some("")=禁用（写空串）、Some(url)=显式。
    if let Some(adt) = &spec.adt {
        let mut d = toml::map::Map::new();
        if let Some(url) = &adt.base_url {
            d.insert("base_url".into(), toml::Value::from(url.clone()));
        }
        if let Some(aa) = &adt.auth {
            let mut a = toml::map::Map::new();
            if let Some((u, p)) = aa.primary.basic_ref() {
                let mut bt = toml::map::Map::new();
                bt.insert("user".into(), toml::Value::from(u.to_string()));
                bt.insert("passwd".into(), toml::Value::from(p.to_string()));
                a.insert("basic".into(), toml::Value::Table(bt));
            }
            if let Some(snc) = &aa.snc {
                let mut st = toml::map::Map::new();
                for (k, v) in [
                    ("qop", &snc.qop),
                    ("myname", &snc.myname),
                    ("partnername", &snc.partnername),
                    ("lib", &snc.lib),
                ] {
                    if let Some(v) = v {
                        st.insert(k.into(), toml::Value::from(v.clone()));
                    }
                }
                a.insert("snc".into(), toml::Value::Table(st));
            }
            d.insert("auth".into(), toml::Value::Table(a));
        }
        if let Some(tls) = &adt.tls {
            let mut tt = toml::map::Map::new();
            tt.insert("cert".into(), toml::Value::from(tls.cert.clone()));
            if let Some(k) = &tls.key {
                tt.insert("key".into(), toml::Value::from(k.clone()));
            }
            if let Some(c) = &tls.ca {
                tt.insert("ca".into(), toml::Value::from(c.clone()));
            }
            d.insert("tls".into(), toml::Value::Table(tt));
        }
        t.insert("adt".into(), toml::Value::Table(d));
    }
    if is_default {
        t.insert("default".into(), toml::Value::Boolean(true));
    }
    toml::Value::Table(t)
}

// ========================================================================
// 测试（FFI-free：全部走 lazy/纯函数路径）
// ========================================================================

#[cfg(test)]
mod tests {
    use super::*;

    /// 环境变量是进程全局态，插值测试需要互斥串行（同 systems.rs 的模式）。
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    /// 测试用密码：${VAR} 形式（写文件测试同时验证原样落盘不展开）。
    const TEST_PW_VAR: &str = "SAP_SETUP_TEST_PW";

    /// 最小 AppConfig（systems_file 指向临时目录，测试内各自覆盖）。
    fn test_cfg(systems_file: &str) -> crate::config::AppConfig {
        crate::config::AppConfig {
            conn_params: vec![],
            listen_addr: "127.0.0.1:3000".into(),
            pool_size: 2,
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
            systems_file: systems_file.into(),
            gateway_file: std::env::temp_dir().join("sap-setup-test-gateway.toml"),
            setup_enabled: true,
            setup_force: false,
            open_browser: false,
            lang: "EN".into(),
        }
    }

    fn sample_raw() -> RawSystem {
        RawSystem {
            ashost: Some("vhcala4h".into()),
            sysnr: Some("00".into()),
            client: Some("001".into()),
            lang: None,
            policy: None,
            auth: Some(crate::systems::AuthRaw {
                basic: Some(crate::systems::BasicRaw {
                    user: "dev".into(),
                    passwd: format!("${{{}}}", TEST_PW_VAR),
                }),
                sso2: None,
                plugin: None,
                oauth: None,
                snc: None,
            }),
            adt: None,
            default: false,
            pool_size: None,
            idle_validate_secs: None,
            request_timeout_secs: None,
            read_only: None,
            conn: BTreeMap::new(),
        }
    }

    /// 设插值环境变量并拿互斥锁（build_spec 校验期会真实插值）。
    fn lock_and_set_pw() -> std::sync::MutexGuard<'static, ()> {
        let g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        unsafe {
            std::env::set_var(TEST_PW_VAR, "s3cret");
        }
        g
    }

    #[test]
    fn write_creates_file_with_comment_header_and_raw_fields() {
        let _g = lock_and_set_pw();
        let dir = std::env::temp_dir().join(format!("sap-setup-t-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("systems.toml");
        let _ = std::fs::remove_file(&path);
        let cfg = test_cfg(path.to_str().unwrap());

        let raw = sample_raw();
        let spec = crate::systems::build_spec("a4h", &raw).unwrap();
        let persisted_env = write_system_to_toml(&cfg, &spec, &raw, true).unwrap();
        assert!(!persisted_env, "空 conn_params 无 env 合成系统可落盘");

        let content = std::fs::read_to_string(&path).unwrap();
        assert!(
            content.starts_with("# sap_systems.toml"),
            "新文件应带注释头"
        );
        assert!(content.contains("[systems.a4h]"));
        // ${VAR} 原样落盘（插值只发生在连接时，不固化明文）
        assert!(content.contains(&format!("${{{}}}", TEST_PW_VAR)));
        assert!(content.contains("default = true"));
        // 回读可解析（与启动期解析器同一格式）
        let file: crate::systems::SystemsFile = toml::from_str(&content).unwrap();
        assert!(file.systems.contains_key("a4h"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn write_merges_into_existing_and_demotes_old_default() {
        let _g = lock_and_set_pw();
        let dir = std::env::temp_dir().join(format!("sap-setup-m-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("systems.toml");
        std::fs::write(
            &path,
            "[systems.old]\nashost=\"h1\"\nsysnr=\"00\"\nuser=\"u\"\npasswd=\"p\"\ndefault=true\n",
        )
        .unwrap();
        let cfg = test_cfg(path.to_str().unwrap());

        let raw = sample_raw();
        let spec = crate::systems::build_spec("new", &raw).unwrap();
        write_system_to_toml(&cfg, &spec, &raw, true).unwrap();

        let content = std::fs::read_to_string(&path).unwrap();
        let file: crate::systems::SystemsFile = toml::from_str(&content).unwrap();
        let old = file.systems.get("old").unwrap();
        assert!(!old.default, "旧默认应被降级");
        assert!(file.systems.get("new").unwrap().default);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn write_persists_env_synth_default_on_first_write() {
        // env 合成运行态（有 conn_params、无 toml）首写 → default 系统一并落盘
        let _g = lock_and_set_pw();
        let dir = std::env::temp_dir().join(format!("sap-setup-e-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("systems.toml");
        let _ = std::fs::remove_file(&path);
        let mut cfg = test_cfg(path.to_str().unwrap());
        cfg.conn_params = vec![
            ("ASHOST", "envhost".into()),
            ("SYSNR", "00".into()),
            ("CLIENT", "100".into()),
            ("USER", "u".into()),
            ("PASSWD", "p".into()),
            ("LANG", "EN".into()),
        ];

        let raw = sample_raw();
        let spec = crate::systems::build_spec("a4h", &raw).unwrap();
        let persisted_env = write_system_to_toml(&cfg, &spec, &raw, true).unwrap();
        assert!(persisted_env);

        let content = std::fs::read_to_string(&path).unwrap();
        let file: crate::systems::SystemsFile = toml::from_str(&content).unwrap();
        assert!(
            file.systems.contains_key("default"),
            "env 系统应落盘为 default"
        );
        // 新系统成为默认 → env 系统降级
        assert!(!file.systems.get("default").unwrap().default);
        assert!(file.systems.get("a4h").unwrap().default);
        let d = file.systems.get("default").unwrap();
        assert_eq!(d.ashost.as_deref(), Some("envhost"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn name_conflicts_and_bad_names_rejected_by_build_spec() {
        let _g = lock_and_set_pw();
        // 同一套校验：非法名（大写）与缺连接目标都过不了 build_spec
        assert!(crate::systems::build_spec("Bad", &sample_raw()).is_err());
        let mut raw = sample_raw();
        raw.ashost = None; // 直连形态缺 ashost → 报错
        assert!(crate::systems::build_spec("ok", &raw).is_err());
        // 负载均衡形态（conn.MSHOST）无需 ashost
        let mut lb = sample_raw();
        lb.ashost = None;
        lb.sysnr = None;
        lb.conn.insert("MSHOST".into(), "msg.example.com".into());
        assert!(crate::systems::build_spec("lb", &lb).is_ok());
    }

    #[test]
    fn toml_remove_keeps_file_until_empty_then_removes_it() {
        let dir = std::env::temp_dir().join(format!("sap-setup-rm-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("systems.toml");
        std::fs::write(
            &path,
            "[systems.a]\nashost=\"h\"\nsysnr=\"00\"\nuser=\"u\"\npasswd=\"p\"\n\
             [systems.b]\nashost=\"h2\"\nsysnr=\"01\"\nuser=\"u\"\npasswd=\"p\"\n",
        )
        .unwrap();
        let cfg = test_cfg(path.to_str().unwrap());

        // 删一个：文件保留、其余条目原样
        let out = remove_system_from_toml(&cfg, "a").unwrap();
        assert_eq!(out, (true, false));
        let content = std::fs::read_to_string(&path).unwrap();
        let file: crate::systems::SystemsFile = toml::from_str(&content).unwrap();
        assert!(file.systems.contains_key("b") && !file.systems.contains_key("a"));

        // 删最后一个：整个文件移除（重启后回到未配置/.env 合成模式）
        let out = remove_system_from_toml(&cfg, "b").unwrap();
        assert_eq!(out, (true, true));
        assert!(!path.exists(), "删空后配置文件应被移除");

        // 文件不存在 / 条目不存在 → (false, false)
        assert_eq!(remove_system_from_toml(&cfg, "b").unwrap(), (false, false));
        std::fs::write(
            &path,
            "[systems.a]\nashost=\"h\"\nsysnr=\"00\"\nuser=\"u\"\npasswd=\"p\"\n",
        )
        .unwrap();
        assert_eq!(
            remove_system_from_toml(&cfg, "ghost").unwrap(),
            (false, false)
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn toml_set_default_rewrites_flags_exactly_one() {
        let dir = std::env::temp_dir().join(format!("sap-setup-def-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("systems.toml");
        std::fs::write(
            &path,
            "[systems.a]\nashost=\"h\"\nsysnr=\"00\"\nuser=\"u\"\npasswd=\"p\"\n\
             [systems.b]\nashost=\"h2\"\nsysnr=\"01\"\nuser=\"u\"\npasswd=\"p\"\ndefault=true\n",
        )
        .unwrap();
        let cfg = test_cfg(path.to_str().unwrap());

        // b(default) → a：标志互换
        let changed = set_default_in_toml(&cfg, "a").unwrap();
        assert!(changed);
        let file: crate::systems::SystemsFile =
            toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(file.systems["a"].default && !file.systems["b"].default);

        // 已是默认：幂等，文件不动
        assert!(!set_default_in_toml(&cfg, "a").unwrap());

        // 隐式默认（无标志）的单系统：补标志
        let path2 = dir.join("single.toml");
        std::fs::write(
            &path2,
            "[systems.only]\nashost=\"h\"\nsysnr=\"00\"\nuser=\"u\"\npasswd=\"p\"\n",
        )
        .unwrap();
        let cfg2 = test_cfg(path2.to_str().unwrap());
        assert!(set_default_in_toml(&cfg2, "only").unwrap());
        let file: crate::systems::SystemsFile =
            toml::from_str(&std::fs::read_to_string(&path2).unwrap()).unwrap();
        assert!(file.systems["only"].default);

        // 文件不存在 → 无操作
        let cfg3 = test_cfg(dir.join("nope.toml").to_str().unwrap());
        assert!(!set_default_in_toml(&cfg3, "x").unwrap());
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&path2);
    }

    #[test]
    fn addr_host_loopback_parsing() {
        assert!(super::addr_host_is_loopback("127.0.0.1:3000"));
        assert!(super::addr_host_is_loopback("localhost:3000"));
        assert!(super::addr_host_is_loopback("LOCALHOST:3000"));
        assert!(super::addr_host_is_loopback("[::1]:3000"));
        assert!(super::addr_host_is_loopback("127.8.8.8:9999"));
        // 非回环
        assert!(!super::addr_host_is_loopback("0.0.0.0:3000"));
        assert!(!super::addr_host_is_loopback("10.0.0.5:3000"));
        assert!(!super::addr_host_is_loopback("evil.example.com:3000"));
        assert!(!super::addr_host_is_loopback("192.168.1.2:3000"));
    }

    #[test]
    fn merge_update_keeps_unspecified_fields() {
        let _g = lock_and_set_pw();
        let existing = sample_raw(); // auth.basic 形态：user/passwd(${VAR})
        let body_json = serde_json::json!({
            "auth": {"basic": {"user": "newuser", "passwd": "newpass"}}
        });
        let body: UpdateSystemRequest = serde_json::from_value(body_json).unwrap();
        let merged = merge_update_raw(existing, &body);
        assert_eq!(
            merged.auth.as_ref().unwrap().basic.as_ref().unwrap().user,
            "newuser"
        );
        assert_eq!(
            merged.ashost.as_deref(),
            Some("vhcala4h"),
            "未提供的字段保持原值"
        );
        assert_eq!(
            merged.auth.as_ref().unwrap().basic.as_ref().unwrap().passwd,
            "newpass",
            "auth 块整体替换"
        );

        // conn 整体替换 + default 翻转
        let body2: UpdateSystemRequest = serde_json::from_value(serde_json::json!({
            "conn": {"MSHOST": "m"},
            "default": true,
        }))
        .unwrap();
        let merged2 = merge_update_raw(sample_raw(), &body2);
        assert_eq!(merged2.conn.get("MSHOST").map(String::as_str), Some("m"));
        assert!(merged2.default);
        assert_eq!(merged2.ashost.as_deref(), Some("vhcala4h"));
    }
}

#[cfg(test)]
mod oauth_flow_tests {
    use super::*;

    // ---------------- OAuth authorization_code 流（v0.23） ----------------

    #[test]
    fn jwt_sub_decodes_payload_without_verification() {
        use base64::Engine as _;
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(br#"{"sub":"user@example.com","zid":"z"}"#);
        let token = format!("fakeheader.{payload}.fakesig");
        assert_eq!(jwt_sub(&token).as_deref(), Some("user@example.com"));
        // 非 JWT / 坏 payload → None（展示字段不炸）
        assert_eq!(jwt_sub("not-a-jwt"), None);
        assert_eq!(jwt_sub("a.b.c"), None);
    }

    #[test]
    fn state_token_is_hex_and_unique() {
        let a = generate_state_token();
        let b = generate_state_token();
        assert_eq!(a.len(), 32, "128-bit → 32 hex chars");
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b, "连续两枚 state 不得相同");
    }

    #[test]
    fn pending_flow_single_use_and_ttl_prune() {
        let fresh = generate_state_token();
        let expired = generate_state_token();
        let unknown = generate_state_token();
        {
            let now = std::time::Instant::now();
            let mut p = PENDING.lock().unwrap_or_else(|e| e.into_inner());
            p.insert(
                fresh.clone(),
                PendingFlow {
                    system: "s1".into(),
                    redirect_uri: "http://localhost:1/oauth/callback".into(),
                    created: now,
                },
            );
            p.insert(
                expired.clone(),
                PendingFlow {
                    system: "s2".into(),
                    redirect_uri: "http://localhost:1/oauth/callback".into(),
                    created: now - PENDING_TTL,
                },
            );
        }
        prune_pending();
        {
            let p = PENDING.lock().unwrap_or_else(|e| e.into_inner());
            assert!(p.contains_key(&fresh), "未过期保留");
            assert!(!p.contains_key(&expired), "过期清除");
        }
        // 单次使用：取出即焚，重放拒
        let taken = PENDING
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&fresh);
        assert!(taken.is_some());
        assert!(PENDING
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&fresh)
            .is_none());
        // unknown state 取不到（防猜防重放）
        assert!(PENDING
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&unknown)
            .is_none());
    }

    #[tokio::test]
    async fn exchange_code_parses_token_response() {
        // mock IdP：校验请求形态，回标准 token 响应
        let app = axum::Router::new().route(
            "/oauth/token",
            axum::routing::post(
                |axum::extract::RawQuery(q): axum::extract::RawQuery| async move {
                    // form 编码在 body 里；这里只断言能收到——参数校验走真实 XSUAA
                    let _ = q;
                    axum::Json(serde_json::json!({
                        "access_token": "fakeheader.eyJzdWIiOiJ1QGV4YW1wbGUuY29tIn0.sig",
                        "refresh_token": "rt-1",
                        "expires_in": 43199,
                        "token_type": "bearer",
                    }))
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let data = exchange_authorization_code(
            &format!("http://{addr}"),
            "cid",
            "sec",
            "the-code",
            "http://localhost:3000/oauth/callback",
        )
        .await
        .expect("exchange ok");
        assert_eq!(data["refresh_token"], "rt-1");
        assert_eq!(data["expires_in"], 43199);
    }

    #[tokio::test]
    async fn exchange_code_surfaces_xsuaa_error_as_401() {
        let app = axum::Router::new().route(
            "/oauth/token",
            axum::routing::post(|| async {
                (
                    axum::http::StatusCode::BAD_REQUEST,
                    r#"{"error":"invalid_grant","error_description":"code expired"}"#,
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let e = exchange_authorization_code(
            &format!("http://{addr}"),
            "cid",
            "sec",
            "expired-code",
            "http://localhost:3000/oauth/callback",
        )
        .await
        .unwrap_err();
        assert_eq!(e.key, "ADT_OAUTH_EXCHANGE");
        assert_eq!(e.status, 401);
        assert!(e.message.contains("code expired"), "got: {}", e.message);
    }
}
