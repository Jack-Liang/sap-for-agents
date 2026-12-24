//! 审计日志文件（v1.0.0 P4.13；对标 abap-adt-mcp 的 MCP_AUDIT_FILE，但落点
//! 更广——**全部 /api 调用**，且带 caller 令牌名（P7 权限模型的数据源）。
//!
//! - `SAP_AUDIT_FILE=/path/audit.jsonl` 开启；每调用一行 JSON：
//!   `{ts, method, path, query, system, status, duration_ms, ip, caller?, mcp_tool?, args?}`
//! - MCP 工具调用附 `mcp_tool` + `args`（键含 pass/secret/token/authorization/
//!   cookie → `[REDACTED]`；字符串 >200 字符截断；数组/对象 >200 字符折叠）
//! - 写失败 stderr 警告一次、永不中断调用（上游同款姿态）
//! - 无调用者身份时（未鉴权本地模式）caller 缺省——匿名 admin 语义
//!
//! 追加式写（OpenOptions append）——按路径轮转安全（rename 后下次调用
//! 新建）；进程内 Mutex 串行化避免交错。

use std::io::Write;
use std::path::PathBuf;
use std::sync::LazyLock;

/// 审计文件路径（None = 未开启）。
static AUDIT_FILE: LazyLock<Option<PathBuf>> = LazyLock::new(|| {
    std::env::var("SAP_AUDIT_FILE")
        .ok()
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
});

/// 写失败已警告（只警告一次）。
static WRITE_WARNED: LazyLock<std::sync::atomic::AtomicBool> =
    LazyLock::new(|| std::sync::atomic::AtomicBool::new(false));

static WRITE_LOCK: LazyLock<std::sync::Mutex<()>> = LazyLock::new(|| std::sync::Mutex::new(()));

/// 审计是否开启（中间件判断用）。
pub(crate) fn enabled() -> bool {
    AUDIT_FILE.is_some()
}

/// 追加一条审计记录（fields 自由 JSON——调用方决定形状）。
pub(crate) fn append(fields: serde_json::Value) {
    let Some(path) = AUDIT_FILE.as_ref() else {
        return;
    };
    let line = fields.to_string();
    let guard = WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let result = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut f| writeln!(f, "{line}"));
    drop(guard);
    if result.is_err() {
        // 只警告一次（stderr——不中断调用）
        if !WRITE_WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
            eprintln!(
                "SAP_AUDIT_FILE 写入失败（{}）——审计已停用，本次及后续写入不再尝试告警",
                path.display()
            );
        }
    }
}

/// 审计路径排除表（SAP_AUDIT_EXCLUDE，逗号分隔前缀）：部署者显式声明
/// 无审计价值的路径（如配置台轮询 /api/settings、/logs 页自身的
/// /api/audit）——审计不静默丢弃任何记录，排除必须由部署者显式开启。
static AUDIT_EXCLUDE: LazyLock<Vec<String>> = LazyLock::new(|| {
    std::env::var("SAP_AUDIT_EXCLUDE")
        .unwrap_or_default()
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
});

/// 排除前缀条数（启动自述用——审计状态可观测）。
pub(crate) fn exclude_count() -> usize {
    AUDIT_EXCLUDE.len()
}

/// 路径是否命中排除前缀（精确段语义：`/api/audit` 排除 `/api/audit` 与
/// `/api/audit/x`，但不误伤 `/api/auditory`——前缀后必须是串尾或 `/`）。
pub(crate) fn is_excluded(path: &str) -> bool {
    path_matches_exclude(path, &AUDIT_EXCLUDE)
}

/// 纯函数核心（可测）：env 的 LazyLock 每进程只求值一次，单测走这里。
fn path_matches_exclude(path: &str, exclude: &[String]) -> bool {
    exclude
        .iter()
        .any(|p| path == p || (path.starts_with(p.as_str()) && path[p.len()..].starts_with('/')))
}

/// 敏感键脱敏（MCP args 用）：键含 pass/secret/token/authorization/cookie → REDACTED。
pub(crate) fn redact_args(args: &serde_json::Value) -> serde_json::Value {
    match args {
        serde_json::Value::Object(m) => {
            let mut out = serde_json::Map::new();
            for (k, v) in m {
                let lower = k.to_lowercase();
                if [
                    "pass",
                    "secret",
                    "token",
                    "authorization",
                    "cookie",
                    "lockhandle",
                ]
                .iter()
                .any(|s| lower.contains(s))
                {
                    out.insert(k.clone(), serde_json::json!("[REDACTED]"));
                } else {
                    out.insert(k.clone(), redact_value(v));
                }
            }
            serde_json::Value::Object(out)
        }
        other => redact_value(other),
    }
}

fn redact_value(v: &serde_json::Value) -> serde_json::Value {
    match v {
        serde_json::Value::String(s) => {
            if s.len() > 200 {
                serde_json::json!(format!("[string {} chars]", s.len()))
            } else {
                v.clone()
            }
        }
        serde_json::Value::Object(_) => redact_args(v),
        // 数组逐元素递归脱敏——此前整段序列化后按长度截断，数组内的
        // 嵌套对象（如 {"rows":[{"password":…}]}）不经过敏感键过滤，
        // 明文密钥会直接落审计文件
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.iter().map(redact_value).collect())
        }
        other => {
            let raw = other.to_string();
            if raw.len() > 200 {
                serde_json::json!(format!("[{} chars]", raw.len()))
            } else {
                v.clone()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_sensitive_keys_and_truncates() {
        let args = serde_json::json!({
            "objectSourceUrl": "/sap/bc/adt/oo/classes/zx/source/main",
            "password": "hunter2",
            "replacements": "x".repeat(500),
            "nested": {"token": "abc", "plain": "ok"},
            "rows": [{"password": "leak", "plain": "ok"}, "short"]
        });
        let red = redact_args(&args);
        assert_eq!(red["password"], "[REDACTED]");
        assert_eq!(red["nested"]["token"], "[REDACTED]");
        assert_eq!(red["nested"]["plain"], "ok");
        // 数组内的敏感键同样脱敏（递归）
        assert_eq!(red["rows"][0]["password"], "[REDACTED]");
        assert_eq!(red["rows"][0]["plain"], "ok");
        assert_eq!(red["rows"][1], "short");
        assert_eq!(
            red["objectSourceUrl"],
            "/sap/bc/adt/oo/classes/zx/source/main"
        );
        assert!(red["replacements"]
            .as_str()
            .unwrap()
            .starts_with("[string 500 chars]"));
    }

    #[test]
    fn disabled_by_default() {
        // 测试进程没设 SAP_AUDIT_FILE——append 是 no-op（不炸即可）
        assert!(!enabled() || std::env::var("SAP_AUDIT_FILE").is_ok());
    }

    #[test]
    fn dotenv_loads_audit_config() {
        // 复盘「.env 开审计失效」之谜：.env 曾有一行反斜杠 Windows 路径
        // （SAP_SDK_HOST_PATH=C:\Users\...）令 dotenvy fail-fast，其后的
        // 审计配置静默失效。本测试锁死两个层面：
        // ① 项目根 .env（本地存在时）必须可整体解析（CI 无 .env → 跳过）；
        // ② 自包含临时文件：反斜杠路径行 + 普通审计行同文件逐条解析，
        //    当前正斜杠形态必须可解析且值完整往返。
        let local = std::path::Path::new(".env");
        if local.exists() {
            let iter = dotenvy::from_path_iter(local);
            assert!(
                iter.is_ok(),
                "dotenvy 无法解析项目 .env: {:?}",
                iter.err().map(|e| e.to_string())
            );
        }
        let dir = std::env::temp_dir().join("sfa_dotenv_regression");
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join(".env");
        std::fs::write(
            &f,
            "SAP_SDK_HOST_PATH=C:/Users/demo/nwrfcsdk/lib/linux-x86_64\n\
             SAP_AUDIT_FILE=audit.jsonl\n\
             SAP_AUDIT_EXCLUDE=/api/settings,/api/audit\n",
        )
        .unwrap();
        let iter = dotenvy::from_path_iter(&f);
        assert!(
            iter.is_ok(),
            "dotenvy 解析定版形态失败: {:?}",
            iter.err().map(|e| e.to_string())
        );
        let mut got = std::collections::HashMap::new();
        for kv in iter.unwrap().flatten() {
            got.insert(kv.0, kv.1);
        }
        assert_eq!(
            got.get("SAP_AUDIT_FILE").map(String::as_str),
            Some("audit.jsonl")
        );
        assert_eq!(
            got.get("SAP_AUDIT_EXCLUDE").map(String::as_str),
            Some("/api/settings,/api/audit")
        );
        assert!(got.contains_key("SAP_SDK_HOST_PATH"), "路径行丢失");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn exclude_prefixes_match_by_segment() {
        let list: Vec<String> = ["/api/settings", "/api/audit", "/api/setup/system"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        // 精确命中与前缀段命中
        assert!(path_matches_exclude("/api/settings", &list));
        assert!(path_matches_exclude("/api/audit", &list));
        assert!(path_matches_exclude("/api/setup/system/a4h", &list));
        // 段边界：不误伤同前缀异名路径
        assert!(!path_matches_exclude("/api/auditory", &list));
        assert!(!path_matches_exclude("/api/settingsx", &list));
        assert!(!path_matches_exclude("/api/setup/systemx/a4h", &list));
        // 未列入的路径放行；空表全放行
        assert!(!path_matches_exclude("/api/rfc", &list));
        assert!(!path_matches_exclude("/api/rfc", &[]));
    }
}
