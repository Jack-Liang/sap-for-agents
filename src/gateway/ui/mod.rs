//! UI 体系化（v1.0.0 P7b + UI 目录统一）——四页同壳 + 审计 API。
//!
//! 布局：本目录集中全部前端资产——页面片段 `home/setup/logs/docs.{en,zh}.html`、
//! 共用皮肤 `assets/common.css`（由 [`nav_html`] 以 <style> 内联注入，零外部
//! 请求，离线可用）。四页（/、/setup、/logs、/docs）共享同一导航条与亮色
//! 三色板（#f7f9fb/#191c1e/#2563eb，与 home/setup 的 Tailwind colors 同源）：
//!
//! - [`nav_html`]：统一顶部导航（Home / Console / Logs / Docs / AGENTS.md）。
//!   既有大页走 `inject_nav`（`<body>` 后插入）；新页走 [`render_shell`]；
//! - **新页面一律 render_shell + 片段**，不再复制外壳；
//! - `GET /api/audit?limit=&tool=&path=&status=`：审计文件尾读（P4.13 的
//!   文件落地的消费端；也并入 MCP 工具调用行）。
//!
//! 语言：沿用既有 Accept-Language 协商（en/zh 两份片段——双语文本直接
//! 写死在片段里，无需 i18n 框架）。

use crate::error::RfcError;
use axum::response::IntoResponse;
use serde::Deserialize;

pub fn router() -> axum::Router<crate::runtime::SharedState> {
    axum::Router::new()
        .route("/logs", axum::routing::get(logs_handler))
        .route("/api/audit", axum::routing::get(audit_handler))
}

// ========================================================================
// 导航与外壳
// ========================================================================

/// 共用皮肤（assets/common.css）——nav 以 <style> 内联注入（零外部请求）。
const COMMON_CSS: &str = include_str!("assets/common.css");

/// 统一顶部导航（亮色——与 home/setup 三色板同源；active 高亮当前页）。
pub fn nav_html(active: &str, lang: &str) -> String {
    let (label_home, label_console, label_logs, label_docs, label_agents) = if lang == "zh" {
        ("首页", "配置台", "日志", "文档", "AGENTS.md")
    } else {
        ("Home", "Console", "Logs", "Docs", "AGENTS.md")
    };
    let link = |href: &str, label: &str, key: &str| {
        let class = if key == active { "active" } else { "" };
        format!("<a href=\"{href}\" class=\"{class}\">{label}</a>")
    };
    format!(
        "<style>{COMMON_CSS}</style>\
         <div class=\"sfa-nav\">\
         <span class=\"brand\">sap-for-agents</span>{}{}{}{}{}\
         </div>",
        link("/", label_home, "home"),
        link("/setup", label_console, "console"),
        link("/logs", label_logs, "logs"),
        link("/docs", label_docs, "docs"),
        link("/agents.md", label_agents, "agents"),
    )
}

/// 既有大页注入导航（`<body` 标签后插入——不改动文件内容本身）。
/// 幂等：已含导航（sap-for-agents 品牌标记）的页面原样返回。
pub fn inject_nav(page_html: &str, active: &str, lang: &str) -> String {
    // 幂等守卫：sfa-nav 只由 nav_html 产出（页面自身文案里的品牌 span
    // （home/docs 的 <span>sap-for-agents</span>）不会误触发）
    if page_html.contains("sfa-nav") {
        return page_html.to_string();
    }
    let nav = nav_html(active, lang);
    match page_html.find("<body") {
        Some(pos) => {
            let after = &page_html[pos..];
            match after.find('>') {
                Some(gt) => format!(
                    "{}{}{}",
                    &page_html[..pos + gt + 1],
                    nav,
                    &page_html[pos + gt + 1..]
                ),
                None => format!("{nav}{page_html}"),
            }
        }
        None => format!("{nav}{page_html}"),
    }
}

/// 新页完整外壳（亮色，与 home/setup 同板；片段只写正文）。
pub fn render_shell(lang: &str, active: &str, title: &str, body_html: &str) -> String {
    let t = "sap-for-agents";
    format!(
        "<!DOCTYPE html><html lang=\"{lang}\"><head><meta charset=\"utf-8\">\
<meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
<title>{t} · {title}</title>\
<script src=\"https://cdn.tailwindcss.com\"></script></head>\
<body class=\"min-h-screen\">{}\
<main style=\"max-width:1200px;margin:0 auto;padding:20px;\">\
<h1 style=\"font-size:20px;font-weight:700;margin-bottom:16px;\">{title}</h1>\
{body_html}</main></body></html>",
        nav_html(active, lang),
    )
}

// ========================================================================
// GET /logs —— 日志查看页（双语片段）
// ========================================================================

async fn logs_handler(
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    let lang = accept_lang(&headers, q.get("lang").map(String::as_str));
    let fragment = if lang == "zh" {
        include_str!("logs.zh.html")
    } else {
        include_str!("logs.en.html")
    };
    let title = if lang == "zh" {
        "审计日志"
    } else {
        "Audit Log"
    };
    (
        [(axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8")],
        render_shell(&lang, "logs", title, fragment),
    )
        .into_response()
}

fn accept_lang(headers: &axum::http::HeaderMap, override_q: Option<&str>) -> String {
    if let Some(l) = override_q {
        return l.to_string();
    }
    headers
        .get(axum::http::header::ACCEPT_LANGUAGE)
        .and_then(|v| v.to_str().ok())
        .map(|v| if v.starts_with("zh") { "zh" } else { "en" })
        .unwrap_or("en")
        .to_string()
}

// ========================================================================
// GET /api/audit —— 审计尾部读取（JSONL 过滤分页）
// ========================================================================

#[derive(Deserialize, Default)]
pub struct AuditQuery {
    /// 返回条数（默认 100，上限 1000）
    #[serde(default)]
    pub limit: Option<usize>,
    /// mcp_tool 子串过滤
    #[serde(default)]
    pub tool: Option<String>,
    /// path 子串过滤
    #[serde(default)]
    pub path: Option<String>,
    /// 状态码精确过滤
    #[serde(default)]
    pub status: Option<u16>,
}

async fn audit_handler(
    axum::extract::Query(q): axum::extract::Query<AuditQuery>,
) -> Result<axum::Json<serde_json::Value>, RfcError> {
    let Some(path) = audit_file_path() else {
        return Err(RfcError {
            code: -1,
            status: 503,
            message: "审计未开启（SAP_AUDIT_FILE 未设置）——设置后重启/调用即生效".into(),
            key: "AUDIT_NOT_ENABLED".into(),
        });
    };
    // 尾读：从文件末尾取 ~512KB（避免整读大文件），按行倒序过滤
    let bytes = tail_bytes(&path, 512 * 1024)?;
    let text = String::from_utf8_lossy(&bytes);
    let limit = q.limit.unwrap_or(100).min(1000);
    let mut records: Vec<serde_json::Value> = Vec::new();
    for line in text.lines().rev() {
        if records.len() >= limit {
            break;
        }
        let Ok(mut v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if let Some(tool) = &q.tool {
            if !v
                .get("mcp_tool")
                .and_then(|t| t.as_str())
                .map(|t| t.contains(tool.as_str()))
                .unwrap_or(false)
            {
                continue;
            }
        }
        if let Some(p) = &q.path {
            if !v
                .get("path")
                .and_then(|t| t.as_str())
                .map(|t| t.contains(p.as_str()))
                .unwrap_or(false)
            {
                continue;
            }
        }
        if let Some(st) = q.status {
            if v.get("status").and_then(|s| s.as_u64()) != Some(st as u64) {
                continue;
            }
        }
        records.push(std::mem::take(&mut v));
    }
    Ok(axum::Json(serde_json::json!({
        "file": path.display().to_string(),
        "count": records.len(),
        "records": records,
        "note": "尾读最近 512KB（新→旧）；过滤参数 limit/tool/path/status",
    })))
}

fn audit_file_path() -> Option<std::path::PathBuf> {
    std::env::var("SAP_AUDIT_FILE")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(std::path::PathBuf::from)
}

/// 文件尾读（最多 `max` 字节——seek 到 max_from_end）。
fn tail_bytes(path: &std::path::Path, max: usize) -> Result<Vec<u8>, RfcError> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path).map_err(|e| RfcError {
        code: -1,
        status: 404,
        message: format!("审计文件打开失败（{}）: {e}", path.display()),
        key: "AUDIT_FILE_UNREADABLE".into(),
    })?;
    let size = f
        .metadata()
        .map_err(|e| RfcError {
            code: -1,
            status: 500,
            message: format!("审计文件元数据失败: {e}"),
            key: "AUDIT_FILE_UNREADABLE".into(),
        })?
        .len() as usize;
    let start = size.saturating_sub(max);
    f.seek(SeekFrom::Start(start as u64))
        .map_err(|e| RfcError {
            code: -1,
            status: 500,
            message: format!("审计文件 seek 失败: {e}"),
            key: "AUDIT_FILE_UNREADABLE".into(),
        })?;
    let mut buf = Vec::with_capacity(size - start);
    f.read_to_end(&mut buf).map_err(|e| RfcError {
        code: -1,
        status: 500,
        message: format!("审计文件读取失败: {e}"),
        key: "AUDIT_FILE_UNREADABLE".into(),
    })?;
    Ok(buf)
}

// ========================================================================
// 测试
// ========================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inject_nav_after_body_and_no_double_insert() {
        let page = "<html><body class=\"x\"><h1>Hi</h1></body></html>";
        let out = inject_nav(page, "home", "en");
        assert!(out.contains("sap-for-agents"));
        assert!(out.contains("<h1>Hi</h1>"), "原内容保留");
        // 幂等：再注入原样返回（守卫命中）
        let twice = inject_nav(&out, "home", "en");
        assert_eq!(twice, out);
    }

    #[test]
    fn inject_nav_tolerates_bodyless_pages() {
        let out = inject_nav("<p>no body tag</p>", "logs", "zh");
        // 导航 = <style>（共用皮肤）+ <div class="sfa-nav">
        assert!(out.starts_with("<style>"));
        assert!(out.contains("sfa-nav"));
        assert!(out.contains("no body tag"));
    }

    #[test]
    fn nav_labels_switch_by_language() {
        let en = nav_html("logs", "en");
        assert!(en.contains(">Logs</a>"));
        assert!(!en.contains(">日志</a>"));
        let zh = nav_html("logs", "zh");
        assert!(zh.contains(">日志</a>"));
        assert!(zh.contains("配置台"));
    }

    #[test]
    fn render_shell_wraps_fragment_with_nav_and_title() {
        let shell = render_shell("en", "logs", "Audit Log", "<div id=f></div>");
        assert!(shell.starts_with("<!DOCTYPE html>"));
        assert!(shell.contains("id=f"));
        assert!(shell.contains("Audit Log"));
        assert!(shell.contains("</html>"));
    }
}
