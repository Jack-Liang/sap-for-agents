//! ADT 能力探测（v1.0.0 P0 地基）。
//!
//! `GET /sap/bc/adt/discovery`（atomsvc）返回本系统暴露的 ADT 集合清单——
//! 这是 SAP 下发的**能力自述**：quickfixes/refactorings/traces/dlp 这类
//! 服务端集合在老版本（如 7.52）上可能整体缺席，盲调只会得到裸 404/405。
//! 本模块把 discovery 解析成**命名能力表**并按系统缓存（TTL 10 分钟），
//! 提供两样东西：
//!
//! - **自描述**：`GET /api/caps`（+ 作用域形态）与 `/api/systems` 卡片的
//!   `adt_capabilities`/`platform` 字段——agent 会话第一步就能知道哪些
//!   功能面可用；
//! - **能力门**：`require_cap()`——v1.0 新功能端点（quickfix/traces/重构/
//!   豁免/logpoints/RAP…）入口统一先过此门，缺集合 → 503
//!   `ADT_CAPABILITY_MISSING`（带缺失集合名与原因），而非让调用方去猜
//!   一个裸 404。
//!
//! 缓存语义对齐 `export_object::probe_cached` 的先例：`/api/systems` 只读
//! 缓存（未探测前为 null），卡片渲染时发现缺失/过期则后台补探（不阻塞）。
//! 平台识别（cloud/on-prem）走主机名后缀（SAP 云租户域名的稳定形态），
//! 不发额外请求。

use crate::error::RfcError;
use crate::systems::Sap;
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

// ========================================================================
// 能力表：命名能力 → discovery 集合 href 匹配标记
// ========================================================================

/// 命名能力与匹配标记。标记是集合 href 里**稳定存在的子串**
/// （如 `/sap/bc/adt/quickfixes/evaluation` 命中 `quickfixes`）。
/// 一能力可挂多个标记（任一命中即算可用）——RAP 生成器的集合在
/// 不同版本落在 `/repository/generators` 或 `/businessservices/generators`。
const FEATURE_COLLECTIONS: &[(&str, &[&str])] = &[
    ("quickfixes", &["/quickfixes"]),
    ("refactorings", &["/refactorings"]),
    ("deletion_check", &["/deletion/check"]),
    ("atc", &["/atc"]),
    ("logpoints", &["/dlp/logpoints"]),
    ("traces", &["/runtime/traces"]),
    ("apireleases", &["/apireleases"]),
    ("datapreview", &["/datapreview"]),
    ("abapgit", &["/abapgit"]),
    (
        "rap_generator",
        &["/repository/generators", "/businessservices/generators"],
    ),
    ("debugger", &["/debugger"]),
    ("textelements", &["/textelements"]),
    ("feeds", &["/feeds"]),
    ("service_bindings", &["/businessservices/bindings"]),
];

/// 单系统探测结果快照（可序列化——`/api/caps` 与 `/api/systems` 卡片共用）。
#[derive(Debug, Clone, Serialize)]
pub struct AdtCaps {
    /// 探测时刻（Unix 秒）
    pub fetched_at: u64,
    /// cloud | onprem（主机名后缀判定；未识别 → onprem）
    pub platform: &'static str,
    /// ADT 集合 href 总数（discovery 原始清单规模，调试用）
    pub collections: usize,
    /// 命名能力表（全量输出——false 的项就是「本系统没有」的显式说明）
    pub caps: BTreeMap<String, bool>,
}

impl AdtCaps {
    /// 某命名能力是否可用（未登记的能力按 false 处理——fail-closed）。
    pub fn has(&self, cap: &str) -> bool {
        self.caps.get(cap).copied().unwrap_or(false)
    }
}

/// 缓存 TTL。discovery 是轻 GET，但没必要每次能力判定都打一遍；
/// 10 分钟内签名集合的变化（SICF 激活/停用）由 `POST /api/admin/reload`
/// 或下次 TTL 过期自然吸收。
const CAPS_TTL: Duration = Duration::from_secs(600);

/// 缓存条目：(抓取时刻, 快照)。
type CapsEntry = (Instant, Arc<AdtCaps>);

/// per-system 缓存：系统名 → 条目。
static CAPS_CACHE: LazyLock<Mutex<HashMap<String, CapsEntry>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// 正在后台补探的系统名集合（卡片触发用，防同刻重复 spawn）。
static IN_FLIGHT: LazyLock<Mutex<HashMap<String, Instant>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

// ========================================================================
// 解析与平台识别
// ========================================================================

/// 从 atomsvc 文档提取全部集合 href（容忍 `<app:collection` / `<collection`
/// 两种前缀与任意属性顺序——ICF 机器生成，属性顺序跨版本稳定但前缀因
/// namespace 声明而异）。
fn parse_collections(body: &str) -> Vec<String> {
    let mut out = Vec::new();
    for segment in body
        .split("<app:collection")
        .chain(body.split("<collection "))
    {
        // 段内取开标签（到第一个 '>'），再从里面捞 href="..."
        let tag = match segment.find('>') {
            Some(pos) => &segment[..pos],
            None => continue,
        };
        let mut rest = tag;
        while let Some(pos) = rest.find("href=\"") {
            let after = &rest[pos + 6..];
            match after.find('"') {
                Some(end) => {
                    out.push(after[..end].to_string());
                    rest = &after[end..];
                }
                None => break,
            }
        }
    }
    out
}

/// href 是否命中某能力（匹配对 `/sap/bc/adt/` 前缀之后的路径做——
/// discovery 的 href 可能是相对路径或绝对 URL，两种都能命中子串标记）。
fn matches_any(href: &str, markers: &[&str]) -> bool {
    markers.iter().any(|m| href.contains(m))
}

/// 主机名 → cloud | onprem。SAP 云租户域名的稳定后缀；识别不了按 onprem
/// （本地容器/内网主机是主要部署形态，误报 cloud 的代价更高）。
pub(crate) fn platform_of(base_url: &str) -> &'static str {
    let host = base_url
        .split("://")
        .nth(1)
        .unwrap_or(base_url)
        .split('/')
        .next()
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    let cloud_suffixes = [
        ".s4hana.cloud.sap",
        ".s4hana.ondemand.com",
        ".hana.ondemand.com",
        ".abap-web.",
    ];
    if cloud_suffixes
        .iter()
        .any(|s| host.ends_with(s) || host.contains(s))
    {
        "cloud"
    } else {
        "onprem"
    }
}

/// 抓取 + 解析 + 缓存（TTL 内直接命中）。缓存键是系统名。
pub(crate) async fn caps(sap: &Sap) -> Result<Arc<AdtCaps>, RfcError> {
    let name = sap.name.clone();
    if let Some((at, caps)) = CAPS_CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&name)
    {
        if at.elapsed() < CAPS_TTL {
            return Ok(caps.clone());
        }
    }

    let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
    let (status, _ct, body) = adt.get_raw("discovery", "application/atomsvc+xml").await?;
    if status != 200 {
        return Err(RfcError {
            code: -1,
            status: 502,
            message: format!("ADT discovery 读取失败（HTTP {status}）——能力探测不可用"),
            key: "ADT_DISCOVERY_FAILED".into(),
        });
    }
    let text = String::from_utf8_lossy(&body).into_owned();
    let caps = Arc::new(build_caps(&text, adt.base_url()));

    CAPS_CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(name, (Instant::now(), caps.clone()));
    Ok(caps)
}

/// 组装快照（纯函数——单测直接喂 fixture）。
fn build_caps(discovery_body: &str, base_url: &str) -> AdtCaps {
    let hrefs = parse_collections(discovery_body);
    let mut caps_map = BTreeMap::new();
    for (cap, markers) in FEATURE_COLLECTIONS {
        let hit = hrefs.iter().any(|h| matches_any(h, markers));
        caps_map.insert((*cap).to_string(), hit);
    }
    AdtCaps {
        fetched_at: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
        platform: platform_of(base_url),
        collections: hrefs.len(),
        caps: caps_map,
    }
}

/// 能力门：新功能端点入口统一调用。缺集合 → 503 `ADT_CAPABILITY_MISSING`
/// （带能力名与成因提示——老版本系统上这是**预期降级**，不是故障）。
pub(crate) async fn require_cap(sap: &Sap, cap: &str) -> Result<Arc<AdtCaps>, RfcError> {
    let caps = caps(sap).await?;
    if caps.has(cap) {
        Ok(caps)
    } else {
        Err(RfcError {
            code: -1,
            status: 503,
            message: format!(
                "本系统的 ADT 不提供「{cap}」能力（discovery 未列出对应集合）——\
                 该功能依赖更高的 ADT 服务端版本，本系统上不可用"
            ),
            key: "ADT_CAPABILITY_MISSING".into(),
        })
    }
}

// ========================================================================
// 卡片快照 + 后台补探
// ========================================================================

/// `/api/systems` 卡片只读快照（None = 尚未探测或已过期——卡片渲染时
/// 顺手 spawn 后台补探，不阻塞响应）。
pub(crate) fn probe_cached(system: &str) -> Option<AdtCaps> {
    let map = CAPS_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    map.get(system)
        .filter(|(at, _)| at.elapsed() < CAPS_TTL)
        .map(|(_, c)| (**c).clone())
}

/// 卡片触发的后台补探（缺缓存/过期且在飞表中时 spawn 一次）。
/// 失败静默——下一轮卡片渲染再试（与 abapgit 探测的容错姿态一致）。
pub(crate) fn spawn_refresh(sap: &Arc<crate::systems::SystemHandle>) {
    if sap.adt.is_none() {
        return;
    }
    let name = sap.name.clone();
    {
        let map = CAPS_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, _)) = map.get(&name) {
            if at.elapsed() < CAPS_TTL {
                return;
            }
        }
    }
    {
        let mut in_flight = IN_FLIGHT.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(at) = in_flight.get(&name) {
            if at.elapsed() < Duration::from_secs(30) {
                return; // 30s 内已在探，别堆
            }
        }
        in_flight.insert(name.clone(), Instant::now());
    }
    let handle = sap.clone();
    let name = name.clone();
    tokio::spawn(async move {
        let sap = Sap(handle);
        let _ = caps(&sap).await;
        IN_FLIGHT
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&name);
    });
}

/// 测试清缓存（能力表是进程全局态，测试用独立系统名隔离，收尾清场）。
#[cfg(test)]
pub(crate) fn clear_cache_for_test() {
    CAPS_CACHE.lock().unwrap_or_else(|e| e.into_inner()).clear();
    IN_FLIGHT.lock().unwrap_or_else(|e| e.into_inner()).clear();
}

// ========================================================================
// GET /api/caps —— 能力自描述（作用域形态 /api/s/{system}/caps 自动获得）
// ========================================================================

async fn caps_handler(sap: Sap) -> Result<axum::Json<serde_json::Value>, RfcError> {
    let caps = caps(&sap).await?;
    Ok(axum::Json(serde_json::json!({
        "system": sap.name,
        "platform": caps.platform,
        "fetched_at": caps.fetched_at,
        "collections": caps.collections,
        "capabilities": caps.caps,
        "note": "capabilities 的 false 项 = discovery 未列出对应 ADT 集合；\
                 依赖这些集合的端点会以 503 ADT_CAPABILITY_MISSING 拒绝",
    })))
}

pub fn router() -> axum::Router<crate::runtime::SharedState> {
    axum::Router::new().route("/api/caps", axum::routing::get(caps_handler))
}

// ========================================================================
// 测试（FFI-free：MockAdt 喂 discovery fixture）
// ========================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::MockAdt;

    /// 最小 atomsvc fixture：quickfixes/atc 在、refactorings/traces 缺。
    const FIXTURE: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<app:service xmlns:app="http://www.w3.org/2007/app" xmlns:atom="http://www.w3.org/2005/Atom">
  <app:workspace>
    <atom:title>ADT</atom:title>
    <app:collection href="/sap/bc/adt/quickfixes/evaluation"><atom:title>QF</atom:title></app:collection>
    <app:collection href="http://host:50000/sap/bc/adt/atc/worklists"><atom:title>ATC</atom:title></app:collection>
    <app:collection href="/sap/bc/adt/oo/classes"><atom:title>Classes</atom:title></app:collection>
    <app:collection href="/sap/bc/adt/vfs/notsure"><atom:title>X</atom:title></app:collection>
  </app:workspace>
</app:service>"#;

    #[test]
    fn parse_collections_handles_prefixes_and_absolute_hrefs() {
        let hrefs = parse_collections(FIXTURE);
        assert_eq!(hrefs.len(), 4, "两个 app: 前缀 + 两个绝对/相对 href");
        assert!(hrefs.iter().any(|h| h.ends_with("/quickfixes/evaluation")));
        assert!(hrefs
            .iter()
            .any(|h| h.starts_with("http://host:50000/sap/bc/adt/atc")));
    }

    #[test]
    fn build_caps_matches_markers_fail_closed() {
        let caps = build_caps(FIXTURE, "https://my123.abap-web.ap21.hana.ondemand.com");
        assert_eq!(caps.platform, "cloud");
        assert!(caps.has("quickfixes"));
        assert!(caps.has("atc"));
        assert!(!caps.has("refactorings"), "fixture 未列出 → false");
        assert!(!caps.has("traces"));
        // 未登记的能力名 → false（fail-closed）
        assert!(!caps.has("no_such_cap"));
    }

    #[test]
    fn platform_of_classifies_hosts() {
        assert_eq!(
            platform_of("https://my123.abap-web.ap21.hana.ondemand.com"),
            "cloud"
        );
        assert_eq!(platform_of("https://my123.s4hana.cloud.sap:443"), "cloud");
        assert_eq!(platform_of("http://vhcala4hci:50000"), "onprem");
        assert_eq!(platform_of("https://sap.corp.local:44300"), "onprem");
    }

    /// 全链路：MockAdt 提供 discovery → require_cap 放行/拒绝两分支。
    #[tokio::test]
    async fn require_cap_gates_on_discovery_collections() {
        clear_cache_for_test();
        let mock = MockAdt::start(axum::Router::new().route(
            "/sap/bc/adt/discovery",
            axum::routing::get(|| async { crate::test_support::xml(200, FIXTURE) }),
        ))
        .await;
        let handle = crate::systems::SystemHandle::for_test(
            "caps_a",
            "nowhere",
            Some(Arc::new(mock.endpoint())),
        );
        let sap = Sap(Arc::new(handle));

        // quickfixes 在 fixture 里 → 放行
        require_cap(&sap, "quickfixes").await.expect("应放行");
        // refactorings 不在 → 503 ADT_CAPABILITY_MISSING
        let err = require_cap(&sap, "refactorings").await.unwrap_err();
        assert_eq!(err.status, 503);
        assert_eq!(err.key, "ADT_CAPABILITY_MISSING");
        assert!(err.message.contains("refactorings"));

        // 缓存命中路径：第二次调用不再打 discovery（调用数不变）
        let before = mock.calls().len();
        require_cap(&sap, "quickfixes").await.unwrap();
        assert_eq!(mock.calls().len(), before, "TTL 内应走缓存");

        clear_cache_for_test();
    }

    #[tokio::test]
    async fn caps_without_adt_answers_adt_disabled() {
        clear_cache_for_test();
        let handle = crate::systems::SystemHandle::for_test("caps_b", "nowhere", None);
        let sap = Sap(Arc::new(handle));
        let err = caps(&sap).await.unwrap_err();
        assert_eq!(err.status, 503);
        assert_eq!(err.key, "ADT_DISABLED");
        clear_cache_for_test();
    }
}
