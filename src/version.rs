//! 版本与能力自描述：`GET /api/version` 与 MCP 工具 `get_gateway_info` 的数据源。
//!
//! 解决的问题：Agent 每次新会话都要靠撞 401/403/503/429 才能发现部署差异
//! （要不要 token、只读模式、ADT 开没开、限流）。这里一次调用全部给出。
//!
//! 设计：
//! - **本地信息秒回、永不失败**：网关版本 / git commit / 能力开关全部读进程内
//!   静态，不碰 SAP——SAP 宕机时恰恰是最需要确认"在跟哪个网关对话"的时刻。
//! - **SAP 信息懒加载 + 永久缓存**：sysid/release 等在网关生命周期内不变，
//!   首次请求借一条连接调一次 `RFC_SYSTEM_INFO`，成功后缓存到进程退出；
//!   失败**不**缓存（`sap` 置 null + `sap_error` 带原因，下次请求可重试），
//!   端点仍返回 200。
//! - **client 从本地配置读**：登录客户端号不需要 RFC 调用。

use crate::connection::RemoteSystemInfo;
use crate::runtime::SharedState;
use crate::systems::SystemHandle;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
/// 登录客户端号（启动期由 [`init_sap_client`] 写入；**默认系统**的客户端号，
/// v0.16 多系统下保留作 `sap` 块的兼容字段）。
static SAP_CLIENT: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// 启动期写入 SAP 客户端号（main 调一次；读自默认系统配置，零 RFC 成本）。
pub fn init_sap_client(client: String) {
    let _ = SAP_CLIENT.set(client);
}

/// git 提交号（build.rs 注入；源码包等无 git 环境为 "unknown"，脏树带 -dirty）。
pub fn git_commit() -> &'static str {
    option_env!("SAP_GIT_COMMIT").unwrap_or("unknown")
}

/// SAP 系统信息获取的超时上限（独立于全局请求超时：自描述端点不该被慢 SAP 拖住）。
const SAP_INFO_TIMEOUT: Duration = Duration::from_secs(10);

/// 组装完整的自描述 JSON（`/api/version` 与 `get_gateway_info` 共用）。
///
/// v0.16 多系统：`sap` 块保持 = **默认系统**（兼容既有消费方），新增 `systems`
/// 全量块（每系统并行懒加载一次、缓存于各自 handle；失败不缓存、值为 null
/// 附 `<name>_error` 字段）。端点整体仍 200——SAP 宕机时恰恰最需要这份自描述。
pub async fn gateway_info(state: &SharedState) -> Value {
    let mut out = local_info();
    // capabilities.setup 最终值按部署形态判定（v0.20 方案 A）：SAP_SETUP=off
    // 关闭；force / 已启用鉴权 / 回环监听 → 运行期可写，否则锁定
    out["capabilities"]["setup"] = json!(crate::setup::writable_status(&state.cfg().listen_addr).0);
    // capabilities.abapgit_repo（v0.27 插件地基）：默认系统的桥探测**缓存**
    // 快照（与 /api/systems 卡片同源，零 SAP 往返；启动探针接入前未探测即
    // false——装桥走 POST /api/plugins/abapgit/install）
    out["capabilities"]["abapgit_repo"] = json!(state
        .default()
        .as_ref()
        .and_then(|sys| crate::bridge::probe_cached(&sys.name))
        .map(|o| o.is_some())
        .unwrap_or(false));
    // latest 与 SAP 块独立：任一不可用不影响另一个
    out["latest"] = latest_json().await;

    // 默认系统的 sap 块与全量 systems 块**并行**取数：目标系统"握手挂起"型
    // 不可达（VPN 半开等）会把每次取数拖满 10s 超时，串行要 20s——自描述
    // 端点必须快，join 后整体仍 ≤10s。
    let default_for_sap = state.default();
    let default_for_list = state.default();
    let sap_block = async {
        match default_for_sap {
            Some(default) => match fetch_cached_sap_info(&default).await {
                Ok(info) => (
                    sap_info_json(&info, SAP_CLIENT.get().cloned().unwrap_or_default()),
                    Value::Null,
                ),
                Err(e) => (Value::Null, json!(e.message)),
            },
            // 未配置模式：不是 SAP 故障，是还没有任何系统——指路 setup 引导
            None => (
                Value::Null,
                json!("网关未配置任何 SAP 系统（未配置模式）；引导式配置见 GET /api/setup"),
            ),
        }
    };
    let systems_block = async {
        // 全量系统块：并行取各系统信息（每系统首取 ≤10s，并行后整体 ≤10s）
        let handles = state.list();
        let infos = futures_join_all(handles).await;
        let mut systems = serde_json::Map::new();
        for (sys, info) in infos {
            let is_default = default_for_list
                .as_ref()
                .is_some_and(|d| Arc::ptr_eq(&sys, d));
            match info {
                Ok(i) => {
                    systems.insert(
                        sys.name.clone(),
                        json!({
                            "default": is_default,
                            "read_only": sys.read_only,
                            "adt": sys.adt.is_some(),
                            "quarantined": sys.is_quarantined(),
                            "sysid": i.sysid,
                            "release": i.release,
                            "host": i.host,
                            "os": i.os,
                            "destination": i.destination,
                        }),
                    );
                }
                Err(e) => {
                    systems.insert(
                        sys.name.clone(),
                        json!({
                            "default": is_default,
                            "read_only": sys.read_only,
                            "adt": sys.adt.is_some(),
                            "quarantined": sys.is_quarantined(),
                            "sysid": sys.sysid(),
                            "sap_error": e.message,
                        }),
                    );
                }
            }
        }
        Value::Object(systems)
    };
    let ((sap_value, sap_error), systems) = tokio::join!(sap_block, systems_block);
    out["sap"] = sap_value;
    if !sap_error.is_null() {
        out["sap_error"] = sap_error;
    }
    out["systems"] = systems;
    out
}

/// `sap` 块的组装（默认系统视角）。
fn sap_info_json(info: &RemoteSystemInfo, client: String) -> Value {
    json!({
        "sysid": info.sysid,
        "release": info.release,
        "host": info.host,
        "os": info.os,
        "destination": info.destination,
        // 客户端号来自本地配置（RFC 层免费），失败场景也照常给出
        "client": client,
    })
}

/// 并行取一批系统的信息（每系统一个懒加载缓存任务）。
async fn futures_join_all(
    handles: Vec<Arc<SystemHandle>>,
) -> Vec<(
    Arc<SystemHandle>,
    Result<Arc<RemoteSystemInfo>, crate::error::RfcError>,
)> {
    let futs: Vec<_> = handles
        .into_iter()
        .map(|sys| async move {
            let info = fetch_cached_sap_info(&sys).await;
            (sys, info)
        })
        .collect();
    futures_join(futs).await
}

/// 真·并行 join（不引 futures crate）：每个 future 一个 tokio 任务同时跑，
/// 全部完成后按原顺序输出结果。⚠️ 不能写成 `for f in futs { f.await }`——
/// 那是顺序轮询，N 个"握手挂起"型不可达系统会把总耗时拖成 N×超时
/// （2026-11-05 审计发现，此前注释声称并行是错的）。
async fn futures_join<F>(futs: Vec<F>) -> Vec<F::Output>
where
    F: std::future::Future + Send + 'static,
    F::Output: Send + 'static,
{
    let joins: Vec<_> = futs.into_iter().map(tokio::spawn).collect();
    let mut results = Vec::with_capacity(joins.len());
    for j in joins {
        results.push(j.await.expect("探测任务不应 panic（内部已捕获错误）"));
    }
    results
}

/// 纯本地部分：版本 / commit / 能力开关。零 SAP 依赖、纯函数，单测锁定形状。
pub fn local_info() -> Value {
    json!({
        "name": "sap-for-agents",
        "version": env!("CARGO_PKG_VERSION"),
        "commit": git_commit(),
        "capabilities": {
            // 运行档位：full = 开发工作台（默认）；runtime = 消费方运行桥
            // （只留注册表读 + /api/invokes，其余 /api/* 返回 403 RUNTIME_MODE）
            "mode": if crate::runtime::runtime_mode_active() { "runtime" } else { "full" },
            // true = 已设 SAP_API_KEY **或** 命名令牌表非空（sap_users.toml），
            // /api/* 需 Bearer token（本端点除外）。真机核对 2026-12-23：
            // 原先只看 SAP_API_KEY，令牌部署下报 auth:false 误导 agent 免鉴权
            "auth": crate::auth::is_enabled() || crate::users::token_count() > 0,
            // true = 默认系统只读（写端点返回 403；每系统可独立配置）
            "read_only": crate::settings::read_only_active(),
            // true = 默认系统 ADT 代理可用（ADT 代理与 dumps 端点按系统启用）
            "adt": crate::adt::capabilities_adt_enabled(),
            // true = 默认系统可调试（/api/debug/**——断点/栈/变量/步进，按系统继承 ADT）
            "debug": crate::debug::capabilities_debug_enabled(),
            // true = API 注册表已启用（GET /api/registry；Agent 跨会话记忆）
            "registry": crate::registry::is_enabled(),
            // 基础开关（SAP_SETUP=off → false）；「已配置后锁定」的最终值由
            // gateway_info 按真实系统集合覆写（见下）
            "setup": crate::setup::is_enabled(),
            // 按 IP 每秒请求上限；null = 不限流
            "rate_limit_rps": crate::runtime::rate_limit_rps(),
        },
    })
}

/// sap_info 负缓存 TTL：失败后 60s 内直接返回缓存错误，不再真连。
/// "握手挂起"型不可达（VPN 半开等）单次取数拖满 10s 超时，无负缓存时
/// 每次 /api/version 都要付一遍（agent 会话开头就调它）。
const SAP_INFO_NEG_TTL: Duration = Duration::from_secs(60);

/// 取某系统缓存的 SAP 信息；未缓存时借连接调一次 `RFC_SYSTEM_INFO`。
/// 成功 → 写缓存永久复用并清负缓存；失败 → 写 60s 负缓存（期间快速失败）。
async fn fetch_cached_sap_info(
    sys: &Arc<SystemHandle>,
) -> Result<Arc<RemoteSystemInfo>, crate::error::RfcError> {
    if let Some(cached) = sys.sap_info.read().await.clone() {
        return Ok(cached);
    }
    // 负缓存新鲜 → 快速失败（不占池、不占阻塞线程）
    if let Some((at, msg)) = sys.sap_info_negative().await {
        if at.elapsed() < SAP_INFO_NEG_TTL {
            return Err(crate::error::RfcError {
                code: -1,
                status: 503,
                message: msg,
                key: "SYSTEM_UNREACHABLE".into(),
            });
        }
    }
    // 未缓存：取一次（并发首批请求可能重复取，无害——池有多条连接，结果幂等）
    let fetched =
        match crate::runtime::run_blocking_with_timeout(Arc::clone(sys), SAP_INFO_TIMEOUT, |conn| {
            conn.system_info()
        })
        .await
        {
            Ok(info) => info,
            Err(e) => {
                sys.set_sap_info_negative(Some(e.message.clone())).await;
                return Err(e);
            }
        };
    sys.set_sap_info_negative(None).await;
    let info = Arc::new(fetched);
    *sys.sap_info.write().await = Some(Arc::clone(&info));
    tracing::info!(
        system = %sys.name,
        sysid = %info.sysid,
        release = %info.release,
        "SAP 系统信息已缓存（/api/version）"
    );
    Ok(info)
}

// ========================================================================
// 新版本检查（GitHub Releases；默认开启，SAP_UPDATE_CHECK=off 关闭）
// ========================================================================

/// 已知的最新发布信息（后台任务写入；None = 尚未取到/禁用/网络不可达）。
#[derive(Debug, Clone)]
pub struct LatestRelease {
    /// 最新 tag 去掉 `v` 前缀（如 "0.11.0"）
    pub version: String,
    /// Release 页面链接
    pub url: String,
}

static LATEST: tokio::sync::RwLock<Option<Arc<LatestRelease>>> =
    tokio::sync::RwLock::const_new(None);

/// 检查周期：启动即查一次，之后每 24h 复查（GitHub 匿名限额 60 次/时，绰绰有余）。
const UPDATE_CHECK_INTERVAL: Duration = Duration::from_secs(24 * 3600);

/// 后台版本检查循环（main 里 spawn）。失败静默降级（debug 级日志）——
/// 更新检查绝不能拖慢请求或刷屏；离线/隔离环境是常态而非异常。
pub async fn update_checker_loop() {
    loop {
        // 每轮读热设置：运行期关掉（PUT /api/settings）后本循环空转，不再发请求
        if !crate::settings::current().update_check {
            tokio::time::sleep(UPDATE_CHECK_INTERVAL).await;
            continue;
        }
        match fetch_latest_release().await {
            Ok(rel) => {
                if is_newer(&rel.version, env!("CARGO_PKG_VERSION")) {
                    tracing::info!(
                        current = env!("CARGO_PKG_VERSION"),
                        latest = %rel.version,
                        url = %rel.url,
                        "发现新版本（/api/version latest 块与首页页脚可见）"
                    );
                }
                *LATEST.write().await = Some(Arc::new(rel));
            }
            Err(e) => tracing::debug!(error = %e, "新版本检查失败（不影响服务）"),
        }
        tokio::time::sleep(UPDATE_CHECK_INTERVAL).await;
    }
}

/// 拉取 GitHub 最新 Release（匿名、带 UA、5s 超时）。仅向 api.github.com 发一个
/// 无任何用户数据的 GET——不做遥测，不携带部署环境信息。
async fn fetch_latest_release() -> Result<LatestRelease, String> {
    let client = reqwest::Client::builder()
        .user_agent(concat!("sap-for-agents/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|e| e.to_string())?;
    let resp = client
        .get("https://api.github.com/repos/Jack-Liang/sap-for-agents/releases/latest")
        .send()
        .await
        .map_err(|e| e.to_string())?
        .error_for_status()
        .map_err(|e| e.to_string())?
        .text()
        .await
        .map_err(|e| e.to_string())?;
    parse_latest_release(&resp).ok_or_else(|| "响应缺少 tag_name/html_url".into())
}

/// 解析 releases/latest 响应（独立成纯函数便于单测）。
fn parse_latest_release(body: &str) -> Option<LatestRelease> {
    let v: Value = serde_json::from_str(body).ok()?;
    let tag = v.get("tag_name")?.as_str()?;
    let url = v.get("html_url")?.as_str()?;
    if tag.is_empty() || url.is_empty() {
        return None;
    }
    Some(LatestRelease {
        version: tag.trim_start_matches('v').to_string(),
        url: url.to_string(),
    })
}

/// semver 三段比较：latest 是否**严格大于** current。
/// 解析失败一律 false——检查失败宁可漏报不可误报。
fn is_newer(latest: &str, current: &str) -> bool {
    fn parse(s: &str) -> Option<(u64, u64, u64)> {
        let mut p = s.split('.');
        let v = (
            p.next()?.parse().ok()?,
            p.next()?.parse().ok()?,
            p.next()?.parse().ok()?,
        );
        p.next().is_none().then_some(v)
    }
    match (parse(latest), parse(current)) {
        (Some(l), Some(c)) => l > c,
        _ => false,
    }
}

/// `/api/version` 的 `latest` 块；null = 尚未取到 / 已禁用 / 不可达。
pub async fn latest_json() -> Value {
    match LATEST.read().await.clone() {
        Some(rel) => json!({
            "version": rel.version,
            "url": rel.url,
            "update_available": is_newer(&rel.version, env!("CARGO_PKG_VERSION")),
        }),
        None => Value::Null,
    }
}

/// 首页页脚的更新提示：仅当确认有更新时返回 Some((version, url))。
pub async fn update_hint() -> Option<(String, String)> {
    let rel = LATEST.read().await.clone()?;
    is_newer(&rel.version, env!("CARGO_PKG_VERSION"))
        .then(|| (rel.version.clone(), rel.url.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 本地部分（版本/commit/capabilities）形状锁定：纯静态、无 SAP 依赖。
    #[test]
    fn local_info_shape() {
        let v = local_info();
        assert_eq!(v["name"], "sap-for-agents");
        assert_eq!(v["version"], env!("CARGO_PKG_VERSION"));
        assert!(!v["commit"].as_str().unwrap().is_empty(), "commit 必有值");
        // 五个能力开关字段都在，且类型正确（rate_limit_rps 可为 null）
        for key in ["auth", "read_only", "adt", "debug", "registry"] {
            assert!(
                v["capabilities"][key].is_boolean(),
                "capabilities.{key} 应为布尔"
            );
        }
        assert!(
            v["capabilities"]["rate_limit_rps"].is_null()
                || v["capabilities"]["rate_limit_rps"].is_u64()
        );
    }

    #[test]
    fn git_commit_is_populated() {
        // 本仓库构建必有注入值（CI 从源码包构建才可能是 unknown）
        assert!(!git_commit().is_empty());
    }

    #[test]
    fn semver_is_newer_compares_three_segments() {
        use is_newer as newer;
        assert!(newer("0.11.0", "0.10.0"), "次版本更高");
        assert!(newer("0.10.1", "0.10.0"), "补丁更高");
        assert!(newer("1.0.0", "0.99.99"), "主版本更高");
        assert!(!newer("0.10.0", "0.10.0"), "相等不算更新");
        assert!(!newer("0.9.9", "0.10.0"), "更低不算更新");
        // 解析失败宁可漏报不可误报
        assert!(!newer("", "0.10.0"));
        assert!(!newer("latest", "0.10.0"));
        assert!(!newer("0.11", "0.10.0"), "缺段视为非法");
        assert!(!newer("0.11.0.1", "0.10.0"), "多段视为非法");
        assert!(!newer("0.11.0-rc1", "0.10.0"), "带预发布后缀视为非法");
    }

    #[test]
    fn parse_latest_release_extracts_tag_and_url() {
        let rel = parse_latest_release(
            r#"{"tag_name":"v0.11.0","html_url":"https://github.com/Jack-Liang/sap-for-agents/releases/tag/v0.11.0","draft":false}"#,
        )
        .expect("合法响应应解析成功");
        assert_eq!(rel.version, "0.11.0", "tag 的 v 前缀应剥掉");
        assert!(rel.url.contains("/tag/v0.11.0"));
        // 缺字段 / 非法 JSON → None（调用方静默降级）
        assert!(parse_latest_release(r#"{"tag_name":"v1.0.0"}"#).is_none());
        assert!(parse_latest_release("not json").is_none());
        assert!(parse_latest_release(r#"{"tag_name":"","html_url":"u"}"#).is_none());
    }
}
