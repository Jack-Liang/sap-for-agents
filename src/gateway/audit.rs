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
}
