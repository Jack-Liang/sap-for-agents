//! Clean Core 检查（v1.0.0 P4.11；对标 abap-adt-mcp apiReleaseState）。
//!
//! 双数据源合并：
//! 1. **SAP 官方 cloudification 仓库**（`raw.githubusercontent.com/SAP/
//!    abap-atc-cr-cv-s4hc`）——released/deprecated(+successors)/classicAPI/noAPI
//!    状态。**独立 reqwest client**（保留默认代理行为——ADT 通道刻意 no_proxy，
//!    这是唯一的外网依赖）；内存 + 磁盘双层缓存 24h（`SAP_CACHE_DIR`，默认
//!    `./cache`）；下载失败回退陈旧缓存；`SAP_CLOUDIFICATION_OFFLINE=1`
//!    强制离线（纯缓存模式）。
//! 2. **后端 `/sap/bc/adt/apireleases/{uri}`**（能力门）——目标系统自己的
//!    releaseState/successor 声明，与仓库数据互补。
//!
//! 输入三形态（上游同）：`names`（逗号分隔，可带类型 `TABL:MARA`）、
//! `source`（ABAP 源码——启发式标识符扫描，**显式标注 heuristic**）、
//! `object_url`（直接查后端）。prohibit 类标签 → `api_policy:"prohibited"`
//! （最高优先——上游语义：禁止级压过一切状态）。

use crate::error::RfcError;
use crate::systems::Sap;
use axum::extract::State as AxumState;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::sync::LazyLock;

pub fn router() -> axum::Router<crate::runtime::SharedState> {
    axum::Router::new().route("/api/cloud/check", axum::routing::post(check_handler))
}

const REPO_BASE: &str = "https://raw.githubusercontent.com/SAP/abap-atc-cr-cv-s4hc/main/src";
const CACHE_TTL_SECS: u64 = 24 * 3600;

/// edition → 仓库文件名（上游 apiReleases.ts 的文件表）。
fn edition_file(edition: &str) -> &'static str {
    match edition {
        "btp" => "objectReleaseInfo_BTPLatest.json",
        "pce2022" => "objectReleaseInfo_PCE2022_2.json",
        "pce2023" => "objectReleaseInfo_PCE2023_3.json",
        "pce2025" => "objectReleaseInfo_PCE2025_2.json",
        _ => "objectReleaseInfoLatest.json", // cloud（默认）
    }
}

// ========================================================================
// 请求形状
// ========================================================================

#[derive(Deserialize)]
pub struct CloudCheckBody {
    /// 逗号分隔对象名（可带类型 `TABL:MARA` / `CLAS:CL_ABAP_CHAR_UTILITIES`）
    #[serde(default)]
    pub names: Option<String>,
    /// ABAP 源码（启发式扫描——显式标注 heuristic）
    #[serde(default)]
    pub source: Option<String>,
    /// 对象 ADT URL（只查后端 apireleases）
    #[serde(default)]
    pub object_url: Option<String>,
    /// cloud(默认) | btp | pce2022 | pce2023 | pce2025
    #[serde(default)]
    pub edition: Option<String>,
}

// ========================================================================
// 仓库数据（双层缓存 + 离线兜底）
// ========================================================================

/// 内存缓存：文件名 → (抓取时刻, 解析后索引)。
static MEM_CACHE: LazyLock<tokio::sync::RwLock<BTreeMap<String, (u64, RepoIndex)>>> =
    LazyLock::new(|| tokio::sync::RwLock::new(BTreeMap::new()));

/// 仓库 JSON 索引：`{tadirObject}:{name 大写}` → 条目。
/// 上游"宽松读取"：文件是对象数组/对象嵌数组都收（每个数组成员当条目）。
#[derive(Clone, Default)]
pub struct RepoIndex {
    entries: BTreeMap<String, RepoEntry>,
    /// 纯名 → 全键辅助索引（懒构建——lookup 纯名兜底从 O(n) 扫描变 O(1)）
    by_name: std::collections::HashMap<String, String>,
}

#[derive(Clone)]
pub struct RepoEntry {
    pub state: String,
    pub successors: Vec<String>,
    pub labels: Vec<String>,
}

impl RepoIndex {
    /// 条目数（空仓库 = 缓存不可用信号）。
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// 查一个对象（name 大写化；类型可选——名字全局唯一优先纯名匹配）。
    fn lookup(&self, tadir_object: Option<&str>, name: &str) -> Option<&RepoEntry> {
        let upper = name.trim().to_uppercase();
        if let Some(t) = tadir_object {
            if let Some(e) = self.entries.get(&format!("{t}:{upper}")) {
                return Some(e);
            }
        }
        // 纯名兜底：解析期构建的辅助索引 O(1)（此前每次线性扫描 entries——
        // source 扫描数百标识符 × 数万条目 = 每请求秒级 CPU）
        self.by_name
            .get(&upper)
            .and_then(|k| self.entries.get(k.as_str()))
    }
}

/// 仓库 JSON → 索引（宽松：顶层对象/数组的每个"像条目的东西"都收）。
pub(crate) fn parse_repo_index(body: &str) -> RepoIndex {
    let mut entries = BTreeMap::new();
    let v: serde_json::Value = serde_json::from_str(body).unwrap_or(serde_json::Value::Null);
    let arrays: Vec<&serde_json::Value> = match &v {
        serde_json::Value::Array(a) => a.iter().collect(),
        serde_json::Value::Object(m) => m
            .values()
            .filter(|x| x.is_array())
            .collect::<Vec<_>>()
            .into_iter()
            .flat_map(|a| a.as_array().unwrap().iter().collect::<Vec<_>>())
            .collect(),
        _ => Vec::new(),
    };
    for item in arrays {
        let obj = match item.as_object() {
            Some(o) => o,
            None => continue,
        };
        let tadir = obj
            .get("tadirObject")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_uppercase();
        let name = obj
            .get("tadirObjName")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_uppercase();
        if name.is_empty() {
            continue;
        }
        let state = obj
            .get("state")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        let successors: Vec<String> = obj
            .get("successors")
            .and_then(|x| x.as_array())
            .map(|a| {
                a.iter()
                    .map(|s| {
                        s.as_str().map(str::to_string).unwrap_or_else(|| {
                            s.get("tadirObjName")
                                .and_then(|n| n.as_str())
                                .unwrap_or("")
                                .to_string()
                        })
                    })
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        let labels: Vec<String> = obj
            .get("labels")
            .and_then(|x| x.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|l| l.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        entries.insert(
            format!("{tadir}:{name}"),
            RepoEntry {
                state,
                successors,
                labels,
            },
        );
    }
    // 纯名 → 首个全键索引（同名单类型罕见，第一个命中即收——与原线性
    // 扫描的「第一个命中即收」语义一致）
    let mut by_name = std::collections::HashMap::new();
    for k in entries.keys() {
        if let Some((_, name)) = k.rsplit_once(':') {
            by_name.entry(name.to_string()).or_insert_with(|| k.clone());
        }
    }
    RepoIndex { entries, by_name }
}

/// 取仓库索引（内存 → 磁盘 → 下载；失败回退陈旧缓存；离线模式纯缓存）。
async fn fetch_repo_index(edition: &str) -> Result<RepoIndex, RfcError> {
    let file = edition_file(edition);
    let now = unix_now();
    // ① 内存
    {
        let mem = MEM_CACHE.read().await;
        if let Some((at, idx)) = mem.get(file) {
            if now.saturating_sub(*at) < CACHE_TTL_SECS {
                return Ok(idx.clone());
            }
        }
    }
    // ② 磁盘
    let cache_path = cache_dir().join(file);
    if let Ok(body) = std::fs::read_to_string(&cache_path) {
        if let Ok(meta) = std::fs::metadata(&cache_path) {
            let age = now.saturating_sub(
                meta.modified()
                    .ok()
                    .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_secs())
                    .unwrap_or(0),
            );
            if age < CACHE_TTL_SECS {
                let idx = parse_repo_index(&body);
                if !idx.is_empty() {
                    MEM_CACHE
                        .write()
                        .await
                        .insert(file.to_string(), (now, idx.clone()));
                    return Ok(idx);
                }
            }
        }
    }
    // ③ 下载（SAP_CLOUDIFICATION_OFFLINE=1 → 跳过，直接用陈旧缓存）
    let offline = std::env::var("SAP_CLOUDIFICATION_OFFLINE")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    let url = format!("{REPO_BASE}/{file}");
    if !offline {
        static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(reqwest::Client::new);
        let fetch = async {
            let resp = CLIENT
                .get(&url)
                .timeout(std::time::Duration::from_secs(15))
                .send()
                .await
                .ok()?;
            if !resp.status().is_success() {
                return None;
            }
            let bytes = resp.bytes().await.ok()?;
            Some(String::from_utf8_lossy(&bytes).to_string())
        };
        if let Some(body) = fetch.await {
            let idx = parse_repo_index(&body);
            if !idx.is_empty() {
                // 写磁盘缓存（失败不致命——下次再试）
                let _ = std::fs::create_dir_all(cache_dir());
                let _ = std::fs::write(&cache_path, &body);
                MEM_CACHE
                    .write()
                    .await
                    .insert(file.to_string(), (now, idx.clone()));
                return Ok(idx);
            }
        }
    }
    // ④ 陈旧缓存兜底（磁盘有啥用啥，标注 stale）
    if let Ok(body) = std::fs::read_to_string(&cache_path) {
        let idx = parse_repo_index(&body);
        if !idx.is_empty() {
            return Ok(idx);
        }
    }
    Err(RfcError {
        code: -1,
        status: 503,
        message: format!(
            "cloudification 仓库数据不可用（edition={edition}）——下载失败且无缓存。\
             离线环境：预置 {url} 到 {} 后用 SAP_CLOUDIFICATION_OFFLINE=1",
            cache_dir().display()
        ),
        key: "CLOUD_REPO_UNAVAILABLE".into(),
    })
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn cache_dir() -> std::path::PathBuf {
    std::env::var("SAP_CACHE_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::path::PathBuf::from("./cache"))
}

// ========================================================================
// 源码启发式扫描
// ========================================================================

/// 从 ABAP 源码提取候选标识符（SELECT/JOIN/TYPE/CL_/IF_/CX_/CALL FUNCTION）。
/// 启发式——会漏动态拼 SQL、会带误报（减本地声明也减不掉全部），显式标注。
pub(crate) fn scan_source_identifiers(source: &str) -> Vec<(String, String)> {
    // (tadir_type, name)
    let mut out: Vec<(String, String)> = Vec::new();
    let mut push = |t: &str, n: &str| {
        let name = n.trim().trim_matches('\'').to_uppercase();
        if !name.is_empty() && !out.iter().any(|(_, x)| x == &name) {
            out.push((t.to_string(), name));
        }
    };
    let upper = source.to_uppercase();
    // SELECT ... FROM <table> / JOIN <table>
    for kw in ["FROM", "JOIN", "OF"] {
        let mut from = 0;
        while let Some(p) = upper[from..].find(kw) {
            let rest = &upper[from + p + kw.len()..];
            let token: String = rest
                .chars()
                .skip_while(|c| c.is_whitespace())
                .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '/' || *c == '~')
                .collect();
            // OF/FROM/JOIN 后的对象名；排除语句关键词与类型限定词
            if !token.is_empty()
                && !matches!(
                    token.as_str(),
                    "SELECT"
                        | "WHERE"
                        | "INTO"
                        | "TABLE"
                        | "STANDARD"
                        | "SORTED"
                        | "HASHED"
                        | "ANY"
                        | "INDEX"
                        | "ME"
                        | "SPACE"
                        | "SCREEN"
                )
            {
                push("TABL", &token);
            }
            from = from + p + kw.len();
        }
    }
    // 类/接口/异常引用
    for prefix in ["CL_", "IF_", "CX_"] {
        let mut from = 0;
        while let Some(p) = upper[from..].find(prefix) {
            let rest = &upper[from + p..];
            let token: String = rest
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect();
            let t = if prefix == "CL_" {
                "CLAS"
            } else if prefix == "IF_" {
                "INTF"
            } else {
                "CLAS"
            };
            if token.len() > prefix.len() {
                push(t, &token);
            }
            from = from + p + prefix.len();
        }
    }
    // CALL FUNCTION 'X'（切 upper 而非 source——to_uppercase 会变长
    // （ß→SS 等），upper 的坐标切原始串会错位甚至越界 panic）
    let mut from = 0;
    while let Some(p) = upper[from..].find("CALL FUNCTION") {
        let rest = &upper[from + p + 13..];
        let token = rest
            .trim_start()
            .trim_start_matches('\'')
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '/')
            .collect::<String>();
        if !token.is_empty() {
            push("FUNC", &token);
        }
        from += p + 13;
    }
    out
}

/// prohibit 类标签判定（上游：/prohibit|forbid|unpermitted|.../）。
fn is_prohibited(labels: &[String]) -> bool {
    labels.iter().any(|l| {
        let l = l.to_lowercase();
        l.contains("prohibit")
            || l.contains("forbid")
            || l.contains("unpermitted")
            || l.contains("not permitted")
            || l.contains("forbidden")
    })
}

// ========================================================================
// POST /api/cloud/check
// ========================================================================

pub(crate) async fn check_handler(
    AxumState(_state): AxumState<crate::runtime::SharedState>,
    sap: Sap,
    body: axum::Json<CloudCheckBody>,
) -> Result<axum::Json<serde_json::Value>, RfcError> {
    let edition = body.edition.as_deref().unwrap_or("cloud");
    let repo = fetch_repo_index(edition).await?;

    // 输入解析
    let mut targets: Vec<(String, String)> = Vec::new(); // (tadir|空, name)
    let mut heuristic = false;
    if let Some(names) = &body.names {
        for item in names.split(',') {
            let item = item.trim();
            if item.is_empty() {
                continue;
            }
            match item.split_once(':') {
                Some((t, n)) => targets.push((t.trim().to_uppercase(), n.trim().to_uppercase())),
                None => targets.push((String::new(), item.to_uppercase())),
            }
        }
    }
    if let Some(source) = &body.source {
        heuristic = true;
        targets.extend(scan_source_identifiers(source));
    }
    if targets.is_empty() && body.object_url.is_none() {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: "names | source | object_url 至少给一个输入".into(),
            key: "CLOUD_CHECK_INPUT_REQUIRED".into(),
        });
    }

    // 仓库查询
    let mut results: Vec<serde_json::Value> = Vec::new();
    for (tadir, name) in &targets {
        let entry = repo.lookup(Some(tadir), name);
        let (state, successors, labels, api_policy, source_flag) = match entry {
            Some(e) => {
                let policy = if is_prohibited(&e.labels) {
                    "prohibited"
                } else {
                    ""
                };
                (
                    e.state.clone(),
                    e.successors.clone(),
                    e.labels.clone(),
                    policy,
                    "repo",
                )
            }
            None => (String::new(), Vec::new(), Vec::new(), "", "not_in_repo"),
        };
        results.push(serde_json::json!({
            "tadir_object": tadir,
            "name": name,
            "state": state,
            "successors": successors,
            "labels": labels,
            "api_policy": api_policy,
            "data_source": source_flag,
        }));
    }

    // 后端 apireleases（能力门；object_url 优先，否则首个有名字的目标）
    let mut backend: serde_json::Value = serde_json::Value::Null;
    if let Some(url) = body.object_url.as_deref().filter(|u| !u.trim().is_empty()) {
        backend = query_backend_releases(&sap, url.trim()).await?;
    } else if let Some((_, _name)) = targets.first() {
        // 从 targets 拼对象 URL 需要知道类型→集合映射——只对显式给了类型的做
        if let Some((tadir, n)) = targets
            .iter()
            .find(|(t, _)| !t.is_empty())
            .map(|(t, n)| (t.as_str(), n))
        {
            if let Some(base) = tadir_base_rel(tadir, n) {
                backend = query_backend_releases(&sap, &base).await?;
            }
        }
    }

    Ok(axum::Json(serde_json::json!({
        "edition": edition,
        "repo_entries": repo.len(),
        "count": results.len(),
        "results": results,
        "backend": backend,
        "heuristic_scan": heuristic,
        "state_legend": ["released", "deprecated", "notToBeReleased", "notToBeReleasedStable", "classicAPI", "noAPI"],
        "note": if heuristic {
            "source 输入为启发式扫描（动态 SQL/宏不可见，可能有误报）——结果仅供 Clean Core 初筛"
        } else {
            "数据源：SAP 官方 cloudification 仓库（24h 缓存）+ 后端 apireleases 合并"
        },
    })))
}

/// 后端 apireleases 查询（能力门 apireleases；≥400 → available:false）。
async fn query_backend_releases(
    sap: &Sap,
    object_uri: &str,
) -> Result<serde_json::Value, RfcError> {
    if !crate::adt_caps::probe_cached(&sap.name)
        .map(|c| c.has("apireleases"))
        .unwrap_or(false)
    {
        // 未探测过时先探一次
        crate::adt_caps::require_cap(sap, "apireleases").await?;
    }
    let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
    // object_uri 可能是绝对形态（/sap/bc/adt/...，tadir_base_rel/user 给的）——
    // 剥前缀后拼 apireleases 集合（真 A4H：直接拼接产生 apireleases//sap/... 越界）
    let rel_part = object_uri
        .trim()
        .trim_start_matches("/sap/bc/adt/")
        .trim_start_matches('/');
    // adt_rel_from_uri 要求绝对形态——重建绝对路径再转相对
    let rel = crate::navigate::adt_rel_from_uri(&format!(
        "/sap/bc/adt/apireleases/{}",
        crate::objects::xml_attr_escape(rel_part)
    ))?;
    let resp = adt
        .request_raw(
            axum::http::Method::GET,
            &rel,
            &[],
            None,
            None,
            "application/xml, */*;q=0.5",
            &[],
            None,
            None,
        )
        .await?;
    let text = String::from_utf8_lossy(&resp.body).to_string();
    if resp.status >= 400 {
        return Ok(serde_json::json!({
            "available": false,
            "http_status": resp.status,
        }));
    }
    // 属性正则式提取（releaseState|state|apiState|contract|successor|compatibilityContract）
    let mut m = serde_json::Map::new();
    m.insert("available".into(), serde_json::json!(true));
    for attr in [
        "releaseState",
        "state",
        "apiState",
        "contract",
        "compatibilityContract",
    ] {
        if let Some(v) = crate::quickfix::attr_of(&text, "apirelease", attr)
            .or_else(|| crate::quickfix::attr_of(&text, "apiRelease", attr))
        {
            m.insert(attr.to_string(), serde_json::json!(v));
        }
    }
    Ok(serde_json::Value::Object(m))
}

/// TADIR 类型 → ADT 对象 URL 前缀（已知映射；未知返回 None）。
fn tadir_base_rel(tadir: &str, name: &str) -> Option<String> {
    let t = crate::objects::ObjectType::parse(match tadir {
        "CLAS" => "class",
        "PROG" => "prog",
        "INTF" => "intf",
        "FUGR" => "fugr",
        "DDLS" => "cds",
        "TABL" => "tabl",
        "STRU" => "stru",
        "DOMA" => "doma",
        "DTEL" => "dtel",
        _ => return None,
    })?;
    Some(format!(
        "/sap/bc/adt/{}",
        t.base_rel(&name.to_lowercase(), "")
    ))
}

// ========================================================================
// 测试
// ========================================================================

#[cfg(test)]
mod tests {
    use super::*;

    const REPO_JSON: &str = r#"{
  "releasedList": [
    {"tadirObject": "CLAS", "tadirObjName": "CL_GOOD_API", "state": "released", "successors": [], "labels": []},
    {"tadirObject": "TABL", "tadirObjName": "MARA", "state": "released", "successors": [], "labels": []}
  ],
  "deprecatedList": [
    {"tadirObject": "CLAS", "tadirObjName": "CL_OLD_API", "state": "deprecated",
     "successors": [{"tadirObjName": "CL_GOOD_API"}], "labels": ["use-is-forbidden-for-new-development"]}
  ],
  "classicList": [
    {"tadirObject": "FUNC", "tadirObjName": "BAPI_USER_GETLIST", "state": "classicAPI", "successors": [], "labels": []}
  ]
}"#;

    #[test]
    fn parses_repo_json_leniently_across_arrays() {
        let idx = parse_repo_index(REPO_JSON);
        assert_eq!(
            idx.len(),
            4,
            "顶层对象的每个数组成员都收（released 2 + deprecated 1 + classic 1）"
        );
        assert!(idx.lookup(Some("CLAS"), "CL_GOOD_API").is_some());
        assert!(idx.lookup(Some("TABL"), "MARA").is_some());
        assert!(
            idx.lookup(None, "bapi_user_getlist").is_some(),
            "大小写不敏感"
        );
        let dep = idx.lookup(Some("CLAS"), "CL_OLD_API").unwrap();
        assert_eq!(dep.state, "deprecated");
        assert_eq!(dep.successors, vec!["CL_GOOD_API"]);
    }

    #[test]
    fn prohibit_labels_rank_over_state() {
        assert!(is_prohibited(&[
            "use-is-forbidden-for-new-development".to_string()
        ]));
        assert!(is_prohibited(&["not permitted in cloud".to_string()]));
        assert!(!is_prohibited(&["recommended-replacement".to_string()]));
    }

    #[test]
    fn scans_selects_joins_and_classes() {
        let src = r#"
        SELECT carrid FROM sflight WHERE carrid = 'LH'.
        DATA itab TYPE STANDARD TABLE OF zmy_table.
        cl_demo_output=>display( ).
        IF cx_static_check IS BOUND.
        ENDIF.
        CALL FUNCTION 'BAPI_USER_GETLIST'
        "#;
        let ids = scan_source_identifiers(src);
        assert!(ids.iter().any(|(_, n)| n == "SFLIGHT"));
        assert!(ids.iter().any(|(_, n)| n == "ZMY_TABLE"));
        assert!(ids.iter().any(|(_, n)| n == "CL_DEMO_OUTPUT"));
        assert!(ids.iter().any(|(_, n)| n == "CX_STATIC_CHECK"));
        assert!(ids.iter().any(|(_, n)| n == "BAPI_USER_GETLIST"));
    }

    #[test]
    fn edition_files_match_upstream_table() {
        assert_eq!(edition_file("cloud"), "objectReleaseInfoLatest.json");
        assert_eq!(edition_file("btp"), "objectReleaseInfo_BTPLatest.json");
        assert_eq!(edition_file("pce2023"), "objectReleaseInfo_PCE2023_3.json");
        assert_eq!(
            edition_file("unknown"),
            "objectReleaseInfoLatest.json",
            "未知 edition 落默认"
        );
    }
}
