//! per-system 策略护栏（v1.0.0 P4.12；对标 abap-adt-mcp 的 per-destination
//! policy 块——服务端强制，不依赖调用方自律）。
//!
//! 配置（sap_systems.toml）：
//! ```toml
//! [systems.prd.policy]
//! read_only = true                    # 正交于系统级 read_only（此处集中式声明）
//! allowed_packages = ["Z*", "$*"]     # 写目标包白名单（closed list——设了就只许这些）
//! denied_tables = ["PA*", "USR02"]    # 表黑名单（table/read + osql FROM/JOIN + 源码扫描）
//! allowed_tables = ["SFLIGHT*"]       # 表白名单（设了则不在名单内的一律拒）
//! allowed_transports = ["A4HK*"]      # 传输号白名单（写端点的 transport 参数）
//! allow_free_sql = true               # false 拒 /api/table/osql（默认 false！）
//! ```
//! MCP 侧另有 `denied_tools`（工具名/glob，call_tool 分发处检查——见 mcp.rs）。
//!
//! **强制点在共享层**（mcp.rs 的工具直接调内部函数、绕过 axum 中间件——
//! 与 read_only 的 `ensure_not_read_only` 同款教训）：写管线入口/table 读/
//! osql/abap run/repos 注册在这里的 ensure_* 函数统一过门；违规 →
//! 403 `POLICY_DENIED`（message 带命中的 gate 名）。
//!
//! 包解析：allowed_packages 需要知道对象的包——走 meta 端点同款 TADIR 通道
//! （RFC），进程内 memo（TADIR 稳定；delete/rename 少见，TTL 10 分钟足够）。

use crate::error::RfcError;
use crate::systems::SystemHandle;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::LazyLock;

/// 策略配置（toml `[systems.x.policy]` 形态）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Policy {
    #[serde(default)]
    pub read_only: Option<bool>,
    /// 写目标包白名单（closed list；设了就只许这些，未解析出包的写一律拒）
    #[serde(default)]
    pub allowed_packages: Vec<String>,
    /// 表黑名单（读与源码扫描）
    #[serde(default)]
    pub denied_tables: Vec<String>,
    /// 表白名单（设了则黑名单逻辑前变成：不在名单内一律拒）
    #[serde(default)]
    pub allowed_tables: Vec<String>,
    /// 传输号白名单（写端点 transport 参数）
    #[serde(default)]
    pub allowed_transports: Vec<String>,
    /// 自由 SQL（/api/table/osql）开关——**默认 false**（上游同款安全缺省）
    #[serde(default)]
    pub allow_free_sql: bool,
}

impl Policy {
    pub fn is_empty(&self) -> bool {
        self.allowed_packages.is_empty()
            && self.denied_tables.is_empty()
            && self.allowed_tables.is_empty()
            && self.allowed_transports.is_empty()
            && self.read_only.is_none()
            && !self.allow_free_sql
    }
}

/// 通配匹配：`*` 任意串、`?` 单字符（大小写不敏感——SAP 对象名惯例）。
///
/// 迭代 DP（`dp[j]` = pattern 前 i 个字符能否匹配 value 前 j 个字符），
/// O(n·m) 时间 / O(m) 空间：朴素递归实现深度随值长度增长（值来自请求，
/// 2MB body 里的超长表名/传输号可在 tokio worker 的 2MB 栈上直接栈溢出
/// 打死整个进程），多 `*` 模式的失败匹配还是指数回溯——2026-12 审查 P1
/// 修复，语义与原实现完全一致。
pub(crate) fn glob_match(pattern: &str, value: &str) -> bool {
    let p = pattern.to_uppercase();
    let v = value.to_uppercase();
    let (p, v) = (p.as_bytes(), v.as_bytes());
    let mut dp = vec![false; v.len() + 1];
    dp[0] = true; // 空 pattern 匹配空 value
    for &pc in p.iter() {
        if pc == b'*' {
            // * 可吃 0..=n 个字符：dp_new[j] = dp_new[j-1] || dp_old[j]
            for j in 1..=v.len() {
                dp[j] = dp[j] || dp[j - 1];
            }
        } else {
            // 普通字符 / ?：新行整行由上一行推导（next[0] 恒 false——
            // 非星前缀不可能匹配空 value）
            let mut next = vec![false; v.len() + 1];
            for j in 0..v.len() {
                let ok = (pc == b'?') || (pc == v[j]);
                next[j + 1] = dp[j] && ok;
            }
            dp = next;
        }
    }
    dp[v.len()]
}

fn policy_denied(gate: &str, mut message: String) -> RfcError {
    // gate 名进 message（RfcError 无独立 hint 字段——gate 是诊断关键字）
    message.push_str(&format!(" [gate={gate}]"));
    RfcError {
        code: -1,
        status: 403,
        message,
        key: "POLICY_DENIED".into(),
    }
}

// ========================================================================
// 表名门
// ========================================================================

/// 表名门：denied_tables / allowed_tables（白名单优先语义：设了白名单，
/// 不在名单内的一律拒；否则黑名单内拒）。
pub(crate) fn ensure_table_allowed(sys: &SystemHandle, table: &str) -> Result<(), RfcError> {
    let Some(policy) = &sys.policy else {
        return Ok(());
    };
    let name = table.trim().trim_matches('/').to_uppercase();
    // 入参限长（防御纵深）：SAP 表名最长 16，DDIC 对象名 ≤ 30——超长名
    // 只可能来自恶意/异常请求，早早拒绝而不是送进匹配器
    if name.len() > 64 {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: format!("表名长度超限（{} > 64 字符）", name.len()),
            key: "TABLE_NAME_INVALID".into(),
        });
    }
    let allowed_empty = policy.allowed_tables.is_empty();
    if !allowed_empty {
        if policy.allowed_tables.iter().any(|p| glob_match(p, &name)) {
            return Ok(());
        }
        return Err(policy_denied(
            "allowed_tables",
            format!(
                "表 {name} 不在 allowed_tables 白名单内（本系统策略只允许 {:?}）",
                policy.allowed_tables
            ),
        ));
    }
    if policy.denied_tables.iter().any(|p| glob_match(p, &name)) {
        return Err(policy_denied(
            "denied_tables",
            format!(
                "表 {name} 被 denied_tables 拒绝（命中 {:?}）",
                policy.denied_tables
            ),
        ));
    }
    Ok(())
}

/// SQL 里的 FROM/JOIN 目标表批量过门（table/read WHERE 预检之后、执行之前）。
pub(crate) fn ensure_sql_tables_allowed(sys: &SystemHandle, sql: &str) -> Result<(), RfcError> {
    if sys.policy.is_none() {
        return Ok(());
    }
    for table in scan_sql_tables(sql) {
        ensure_table_allowed(sys, &table)?;
    }
    Ok(())
}

/// 自由 SQL 门（allow_free_sql 默认 false——设了 policy 却没开 free sql
/// 的系统拒绝 osql）。
pub(crate) fn ensure_free_sql_allowed(sys: &SystemHandle) -> Result<(), RfcError> {
    let Some(policy) = &sys.policy else {
        return Ok(());
    };
    if policy.allow_free_sql {
        Ok(())
    } else {
        Err(policy_denied(
            "allow_free_sql",
            "本系统策略未开启 allow_free_sql——自由 SQL 被拒；\
                 用 /api/table/read（带 WHERE 预检）或联系部署者放开"
                .to_string(),
        ))
    }
}

/// SQL 文本里的 FROM/JOIN 目标（启发式——子查询/CTE 尽力，"不明确即拒"
/// 语义由 denied_tables 匹配兜底）。
pub(crate) fn scan_sql_tables(sql: &str) -> Vec<String> {
    let upper = sql.to_uppercase();
    let mut out = Vec::new();
    for kw in ["FROM", "JOIN"] {
        let mut from = 0;
        while let Some(p) = upper[from..].find(kw) {
            let rest = &upper[from + p + kw.len()..];
            let token: String = rest
                .chars()
                .skip_while(|c| c.is_whitespace() || *c == '(')
                .take_while(|c| {
                    c.is_alphanumeric() || *c == '_' || *c == '/' || *c == '~' || *c == '"'
                })
                .filter(|c| *c != '"')
                .collect();
            if !token.is_empty()
                && !matches!(
                    token.as_str(),
                    "SELECT" | "WHERE" | "INTO" | "TABLE" | "UPPER" | "ON" | "AS"
                )
            {
                out.push(token);
            }
            from += p + kw.len();
        }
    }
    out
}

/// ABAP 源码扫描（abap/run、写源码的 best-effort 表名提取——上游对
/// runSnippet/setObjectSource 用同款文本扫描；动态 SQL 不可见是已知边界）。
pub(crate) fn scan_abap_tables(source: &str) -> Vec<String> {
    scan_sql_tables(source)
}

// ========================================================================
// 传输号门
// ========================================================================

/// transport 参数门（allowed_transports；create 传输的场景不放行——
/// 白名单语义下新建等于绕过名单）。
pub(crate) fn ensure_transport_allowed(
    sys: &SystemHandle,
    transport: Option<&str>,
) -> Result<(), RfcError> {
    let Some(policy) = &sys.policy else {
        return Ok(());
    };
    if policy.allowed_transports.is_empty() {
        return Ok(());
    }
    let Some(tr) = transport.map(str::trim).filter(|t| !t.is_empty()) else {
        return Ok(()); // 不带 transport 的本地写不走此门
    };
    // 传输号固定 10 位（A4HK900123）——超长入参早早拒绝
    if tr.len() > 20 {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: format!("传输号长度超限（{} > 20 字符）", tr.len()),
            key: "TRANSPORT_INVALID".into(),
        });
    }
    if policy.allowed_transports.iter().any(|p| glob_match(p, tr)) {
        Ok(())
    } else {
        Err(policy_denied(
            "allowed_transports",
            format!(
                "传输号 {tr} 不在 allowed_transports 白名单内（{:?}）",
                policy.allowed_transports
            ),
        ))
    }
}

// ========================================================================
// 写目标包门（allowed_packages）
// ========================================================================

/// TADIR 包解析 memo：(system, TYPE:NAME) → (解析时刻, Option<包名>)。
/// memo 条目：(解析时刻, Option<包名>)。
type PkgMemoEntry = (std::time::Instant, Option<String>);

static PKG_MEMO: LazyLock<std::sync::Mutex<HashMap<String, PkgMemoEntry>>> =
    LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));
const PKG_MEMO_TTL: std::time::Duration = std::time::Duration::from_secs(600);

/// 解析对象的开发包（TADIR 通道——meta 端点同款；解析失败返回 None）。
pub(crate) async fn resolve_package(
    sys: &std::sync::Arc<SystemHandle>,
    obj_type: &crate::objects::ObjectType,
    name: &str,
    group: &str,
) -> Option<String> {
    let key = format!(
        "{}:{}:{}",
        sys.name,
        obj_type.api_name(),
        name.to_uppercase()
    );
    if let Ok(memo) = PKG_MEMO.lock() {
        if let Some((at, pkg)) = memo.get(&key) {
            if at.elapsed() < PKG_MEMO_TTL {
                return pkg.clone();
            }
        }
    }
    // TADIR 直查（RFC——run_blocking 借池；失败不致命）
    let (tobj, tname) = crate::objects::tadir_key_of(*obj_type, name, group);
    let sys_handle = std::sync::Arc::clone(sys);
    let pkg = crate::runtime::run_blocking(sys_handle.clone(), move |conn| {
        Ok(
            crate::discovery::read_tadir_one(&sys_handle.meta, conn, tobj, tname.as_str())?
                .map(|t| t.devclass),
        )
    })
    .await
    .unwrap_or(None);
    if let Ok(mut memo) = PKG_MEMO.lock() {
        // 回填时摊销清扫过期条目（此前过期项永不删除——长期运行的
        // 对象面部署下无界累积）
        memo.retain(|_, (at, _)| at.elapsed() < PKG_MEMO_TTL);
        memo.insert(key, (std::time::Instant::now(), pkg.clone()));
    }
    pkg
}

/// 对象写门：allowed_packages（closed list——解析不出包的写也拒）。
pub(crate) async fn ensure_object_write_allowed(
    sys: &std::sync::Arc<SystemHandle>,
    obj_type: &crate::objects::ObjectType,
    name: &str,
    group: &str,
) -> Result<(), RfcError> {
    let Some(policy) = &sys.policy else {
        return Ok(());
    };
    if policy.allowed_packages.is_empty() {
        return Ok(());
    }
    let pkg = resolve_package(sys, obj_type, name, group).await;
    let Some(pkg) = pkg else {
        return Err(policy_denied(
            "allowed_packages",
            format!(
                "对象 {} ({}) 所在包解析失败——本系统启用了 allowed_packages \
                     （closed list），未解析包的写一律拒绝",
                name.to_uppercase(),
                obj_type.api_name()
            ),
        ));
    };
    if policy.allowed_packages.iter().any(|p| glob_match(p, &pkg)) {
        Ok(())
    } else {
        Err(policy_denied(
            "allowed_packages",
            format!(
                "对象 {} 在包 {pkg}——不在 allowed_packages 白名单内（{:?}）",
                name.to_uppercase(),
                policy.allowed_packages
            ),
        ))
    }
}

/// repos 注册/拉取的包门（目标包直接可知，无需 TADIR 解析）。
pub(crate) fn ensure_repo_package_allowed(
    sys: &SystemHandle,
    package: &str,
) -> Result<(), RfcError> {
    let Some(policy) = &sys.policy else {
        return Ok(());
    };
    if policy.allowed_packages.is_empty() {
        return Ok(());
    }
    if policy
        .allowed_packages
        .iter()
        .any(|p| glob_match(p, package))
    {
        Ok(())
    } else {
        Err(policy_denied(
            "allowed_packages",
            format!("包 {package} 不在 allowed_packages 白名单内"),
        ))
    }
}

// ========================================================================
// 测试
// ========================================================================

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(gates: &[(&str, serde_json::Value)]) -> Policy {
        let mut p = Policy::default();
        for (k, v) in gates {
            match *k {
                "ap" => p.allowed_packages = serde_json::from_value(v.clone()).unwrap(),
                "dt" => p.denied_tables = serde_json::from_value(v.clone()).unwrap(),
                "at" => p.allowed_tables = serde_json::from_value(v.clone()).unwrap(),
                "atr" => p.allowed_transports = serde_json::from_value(v.clone()).unwrap(),
                "sql" => p.allow_free_sql = v.as_bool().unwrap(),
                _ => {}
            }
        }
        p
    }

    #[test]
    fn glob_match_handles_star_and_case() {
        assert!(glob_match("Z*", "ZCL_FOO"));
        assert!(glob_match("z*", "ZCL_FOO"));
        assert!(glob_match("$*", "$TMP"));
        assert!(glob_match("A4HK900*", "a4hk900123"));
        assert!(!glob_match("Z*", "CL_LOCAL"));
        assert!(glob_match("USR?2", "USR02"));
        assert!(!glob_match("USR?2", "USR012"));
    }

    #[test]
    fn glob_match_dp_semantics() {
        // 多星 / 多问号 / 空 value 的完整语义（DP 重写后的回归锁）
        assert!(glob_match("*", ""));
        assert!(glob_match("*", "ANYTHING"));
        assert!(glob_match("", ""));
        assert!(!glob_match("", "X"));
        assert!(glob_match("A*B*C", "AxxBxxC"));
        assert!(glob_match("A*B*C", "ABC"));
        assert!(!glob_match("A*B*C", "AxxCxB"));
        assert!(glob_match("*Z*", "XXXXZXXXX"));
        assert!(glob_match("Z??*Z", "ZAB_ZZ"));
        assert!(!glob_match("Z??*Z", "ZA")); // ? 无字符可吃
                                             // 失败匹配在多星模式下也是多项式时间（原递归实现是指数回溯）
        let long_val = "A".repeat(4000);
        assert!(!glob_match("A*A*A*A*B", &long_val));
    }

    #[test]
    fn whitelist_semantics_deny_unlisted_tables() {
        let sys_policy = policy(&[("at", serde_json::json!(["SFLIGHT*"]))]);
        let mut handle = crate::systems::SystemHandle::for_test("p", "h", None);
        handle.policy = Some(sys_policy);
        assert!(ensure_table_allowed(&handle, "sflight").is_ok());
        let err = ensure_table_allowed(&handle, "USR02").unwrap_err();
        assert_eq!(err.status, 403);
        assert_eq!(err.key, "POLICY_DENIED");
        assert!(err.message.contains("allowed_tables"));
    }

    #[test]
    fn blacklist_semantics_deny_hits_only() {
        let mut handle = crate::systems::SystemHandle::for_test("p", "h", None);
        handle.policy = Some(policy(&[("dt", serde_json::json!(["PA*", "USR02"]))]));
        assert!(ensure_table_allowed(&handle, "PA0001").is_err());
        assert!(ensure_table_allowed(&handle, "USR02").is_err());
        assert!(ensure_table_allowed(&handle, "SFLIGHT").is_ok());
        // 无 policy 一律放行
        let bare = crate::systems::SystemHandle::for_test("q", "h", None);
        assert!(ensure_table_allowed(&bare, "USR02").is_ok());
    }

    #[test]
    fn free_sql_denied_by_default_under_policy() {
        let mut handle = crate::systems::SystemHandle::for_test("p", "h", None);
        handle.policy = Some(policy(&[("dt", serde_json::json!([]))]));
        let err = ensure_free_sql_allowed(&handle).unwrap_err();
        assert!(err.message.contains("allow_free_sql"));
        handle.policy = Some(policy(&[("sql", serde_json::json!(true))]));
        assert!(ensure_free_sql_allowed(&handle).is_ok());
    }

    #[test]
    fn transport_whitelist_globs() {
        let mut handle = crate::systems::SystemHandle::for_test("p", "h", None);
        handle.policy = Some(policy(&[("atr", serde_json::json!(["A4HK*"]))]));
        assert!(ensure_transport_allowed(&handle, Some("A4HK900123")).is_ok());
        assert!(ensure_transport_allowed(&handle, Some("ED1K900001")).is_err());
        // 不带 transport 不走门（本地包写）
        assert!(ensure_transport_allowed(&handle, None).is_ok());
    }

    #[test]
    fn sql_scanner_extracts_from_join_targets() {
        let tables = scan_sql_tables("SELECT * FROM sflight JOIN spfli ON x WHERE carrid = 'LH'");
        assert!(tables.contains(&"SFLIGHT".to_string()));
        assert!(tables.contains(&"SPFLI".to_string()));
        let sub = scan_sql_tables("select a from (select b from tdd)");
        assert!(sub.contains(&"TDD".to_string()));
    }
}
