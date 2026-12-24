//! UI 统一外壳（v1.0 设计系统归一 + 无刷新站点路由）。
//!
//! 布局：本目录集中全部前端资产——页面片段 `home/setup.{en,zh}.html`、
//! `logs.{en,zh}.html`、`docs.html`（只写正文，不再各自内嵌设计系统），
//! 共享设计系统 `assets/tailwind_head.html`（Tailwind CDN + 三字体 +
//! tailwind.config 色板 + 通用页型样式）。
//!
//! **一套外壳，页页同源**：五个页面（/ /setup /logs /docs + 片段页）全部经
//! [`render_shell`] 装配——同一份 `<head>` 设计系统、同一个 [`nav_html`]
//! 页头（含移动端入口行 / 语言切换 / 状态胶囊）、同一个 [`footer_html`]
//! 页脚（版本徽标 + 更新提示占位符，由 [`render_page`] 异步填充）。
//! home/setup 不再自带导航与设计系统（消灭三份拷贝的漂移）。
//!
//! **无刷新路由（SPA-lite）**：外壳脚本拦截站内页面链接（/ /setup /logs
//! /docs），fetch 目标页 → 淡出换 `<main>`/导航 → 淡入 + `history.pushState`；
//! 片段脚本随内容挂载（script 节点重建执行），`window.SFA_cleanup` 约定
//! 清理片段的定时器/监听器。直连、首载、popstate 仍是服务端完整渲染——
//! 渐进增强，无 JS 也不坏。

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

/// 共享 Material 3 设计系统（Tailwind CDN + 字体 + tailwind.config + 通用
/// 页型样式）——全部页面由此获得同源设计令牌。
const TAILWIND_HEAD: &str = include_str!("assets/tailwind_head.html");

/// SPA-lite 路由覆盖的站内页面路径（/agents.md、/openapi.json、/docs 的
/// Redoc 外链等保持整页导航）。
const SHELL_PAGES: &[&str] = &["/", "/setup", "/logs", "/docs"];

/// active key → 页面路径（语言切换链接落点）。
fn page_path(active: &str) -> &'static str {
    match active {
        "home" => "/",
        "console" => "/setup",
        "docs" => "/docs",
        "agents" => "/agents.md",
        _ => "/logs",
    }
}

/// 统一顶部导航（fixed Material 条）：品牌 + 五站点入口（当前页 primary
/// 下划线高亮；桌面横排 / 移动端横向滚动行）+ 语言切换 + 状态胶囊
/// （点击进配置台；状态由外壳脚本引擎驱动，见 [`STATUS_JS`]）。
/// 不含 <script>——路由换导航时直接整节点替换，脚本不受影响。
pub fn nav_html(active: &str, lang: &str) -> String {
    let (l_home, l_console, l_logs, l_docs, l_agents) = if lang == "zh" {
        ("首页", "配置台", "日志", "文档", "AGENTS.md")
    } else {
        ("Home", "Console", "Logs", "Docs", "AGENTS.md")
    };
    let (pill_tip, checking, badge_tip) = if lang == "zh" {
        (
            "网关探活状态——点击打开配置台查看各系统连接详情",
            "检测中…",
            "/api/** 稳定契约自 v1.0.0 起（点击看网关自描述）",
        )
    } else {
        (
            "Gateway liveness — click to open the setup console for per-system details",
            "Checking…",
            "/api/** stable contract since v1.0.0 (click for gateway self-description)",
        )
    };
    let link = |href: &str, label: &str, key: &str| {
        let class = if key == active {
            "text-primary border-b-2 border-primary pb-1 font-body-md text-body-md font-bold"
        } else {
            "text-on-surface-variant font-body-md text-body-md hover:text-primary transition-colors"
        };
        format!("<a class=\"{class}\" href=\"{href}\">{label}</a>")
    };
    let path = page_path(active);
    let (l_en_cls, l_zh_cls) = if lang == "zh" {
        (
            "text-on-surface-variant hover:text-primary transition-colors",
            "text-primary font-bold",
        )
    } else {
        (
            "text-primary font-bold",
            "text-on-surface-variant hover:text-primary transition-colors",
        )
    };
    let desktop = format!(
        "{}{}{}{}{}",
        link("/", l_home, "home"),
        link("/setup", l_console, "console"),
        link("/logs", l_logs, "logs"),
        link("/docs", l_docs, "docs"),
        link("/agents.md", l_agents, "agents"),
    );
    let mobile = format!(
        "{}{}{}{}{}",
        link("/", l_home, "home"),
        link("/setup", l_console, "console"),
        link("/logs", l_logs, "logs"),
        link("/docs", l_docs, "docs"),
        link("/agents.md", l_agents, "agents"),
    );
    format!(
        "<nav class=\"fixed top-0 w-full z-50 bg-surface/80 backdrop-blur-md border-b border-outline-variant/30\">\
         <div class=\"flex justify-between items-center px-margin-mobile md:px-margin-desktop h-16 max-w-[1440px] mx-auto\">\
         <div class=\"flex items-center gap-xl\">\
         <a href=\"/\" class=\"font-bold text-[20px] text-primary tracking-tighter\" style=\"font-family:'Space Grotesk',sans-serif\">sap-for-agents</a>\
         <a href=\"/api/version\" title=\"{badge_tip}\" class=\"hidden sm:inline-flex items-center px-2 py-0.5 rounded-full font-code-sm text-[11px] font-bold tracking-wide\" style=\"background:#acedff;color:#001f26\">v{ver}</a>\
         <div class=\"hidden md:flex gap-lg\">{desktop}</div></div>\
         <div class=\"flex items-center gap-3\">\
         <div class=\"hidden sm:flex items-center gap-1 text-[12px]\" style=\"font-family:'JetBrains Mono',monospace\">\
         <a href=\"{path}?lang=en\" class=\"{l_en_cls}\">English</a>\
         <span class=\"text-on-surface-variant/50\">/</span>\
         <a href=\"{path}?lang=zh\" class=\"{l_zh_cls}\">中文</a></div>\
         <a href=\"/setup\" title=\"{pill_tip}\" class=\"flex items-center gap-1.5 px-2 py-0.5 bg-surface-container-high rounded-full\">\
         <span id=\"status-dot\" class=\"w-2 h-2 rounded-full bg-surface-container-highest animate-pulse\"></span>\
         <span id=\"status-text\" class=\"text-[12px] text-on-surface-variant\" style=\"font-family:'JetBrains Mono',monospace\">{checking}</span></a>\
         </div></div>\
         <div id=\"sfa-mobile-nav\" class=\"md:hidden flex gap-lg overflow-x-auto px-margin-mobile h-11 items-center border-t border-outline-variant/20\">{mobile}</div>\
         </nav>",
        desktop = desktop,
        mobile = mobile,
        path = path,
        l_en_cls = l_en_cls,
        l_zh_cls = l_zh_cls,
        pill_tip = pill_tip,
        checking = checking,
        badge_tip = badge_tip,
        ver = env!("CARGO_PKG_VERSION"),
    )
}

/// 统一页脚：GitHub 源码 / 问题反馈 + 版本徽标（v{VERSION} · {COMMIT}，
/// 点击进 /api/version）+ 更新提示（占位符，由 [`render_page`] 异步填充）。
pub fn footer_html(lang: &str) -> String {
    let (l_source, l_feedback, l_docs_note) = if lang == "zh" {
        (
            "项目源码",
            "问题反馈",
            "完整文档见 <code class=\"font-code-sm\">README.md</code> / <code class=\"font-code-sm\">AGENTS.md</code>",
        )
    } else {
        (
            "Source",
            "Feedback",
            "Full docs in <code class=\"font-code-sm\">README.md</code> / <code class=\"font-code-sm\">AGENTS.md</code>",
        )
    };
    let (l_update_tip, l_update) = if lang == "zh" {
        ("GitHub 上有新版本", "可更新 v{{LATEST_VERSION}} ↗")
    } else {
        (
            "A newer release is available on GitHub",
            "update: v{{LATEST_VERSION}} ↗",
        )
    };
    let (l_ver_tip, l_openapi) = if lang == "zh" {
        ("网关自描述（版本 / 能力开关 / SAP 系统）", "OpenAPI")
    } else {
        (
            "Gateway self-description (version / capabilities / SAP system)",
            "OpenAPI",
        )
    };
    format!(
        "<footer class=\"w-full py-xl px-margin-mobile md:px-margin-desktop flex flex-col md:flex-row justify-between items-center gap-md bg-surface-bright/60 backdrop-blur-md border-t border-outline-variant/30 mt-auto\">\
         <div class=\"flex flex-wrap gap-lg items-center\">\
         <a class=\"font-code-sm text-code-sm text-on-surface hover:text-primary transition-colors flex items-center gap-xs\" href=\"https://github.com/Jack-Liang/sap-for-agents\" target=\"_blank\" rel=\"noopener\">\
         <svg viewBox=\"0 0 24 24\" width=\"16\" height=\"16\" fill=\"currentColor\" aria-hidden=\"true\">\
         <path d=\"M12 .297c-6.63 0-12 5.373-12 12 0 5.303 3.438 9.8 8.205 11.385.6.113.82-.258.82-.577 0-.285-.01-1.04-.015-2.04-3.338.724-4.042-1.61-4.042-1.61C4.422 18.07 3.633 17.7 3.633 17.7c-1.087-.744.084-.729.084-.729 1.205.084 1.838 1.236 1.838 1.236 1.07 1.835 2.809 1.305 3.495.998.108-.776.417-1.305.76-1.605-2.665-.3-5.466-1.332-5.466-5.93 0-1.31.465-2.38 1.235-3.22-.135-.303-.54-1.523.105-3.176 0 0 1.005-.322 3.3 1.23.96-.267 1.98-.399 3-.405 1.02.006 2.04.138 3 .405 2.28-1.552 3.285-1.23 3.285-1.23.645 1.653.24 2.873.12 3.176.765.84 1.23 1.91 1.23 3.22 0 4.61-2.805 5.625-5.475 5.92.42.36.81 1.096.81 2.22 0 1.606-.015 2.896-.015 3.286 0 .315.21.69.825.57C20.565 22.092 24 17.592 24 12.297c0-6.627-5.373-12-12-12\"/>\
         </svg>\
         {l_source}</a>\
         <a class=\"font-code-sm text-code-sm text-on-surface-variant hover:text-primary transition-colors\" href=\"https://github.com/Jack-Liang/sap-for-agents/issues\" target=\"_blank\" rel=\"noopener\">{l_feedback}</a>\
         <a href=\"/openapi.json\" class=\"font-code-sm text-code-sm text-on-surface-variant hover:text-primary transition-colors\">{l_openapi}</a>\
         <a href=\"/api/version\" title=\"{l_ver_tip}\" class=\"font-code-sm text-code-sm text-on-surface-variant hover:text-primary transition-colors bg-surface-container-high px-sm py-xs rounded border border-outline-variant/40\">v{{{{VERSION}}}} · {{{{COMMIT}}}}</a>\
         <a href=\"{{{{LATEST_URL}}}}\" style=\"display:{{{{UPDATE_HINT_VISIBILITY}}}}\" title=\"{l_update_tip}\" class=\"font-code-sm text-code-sm text-primary hover:text-on-surface transition-colors bg-surface-container-high px-sm py-xs rounded border border-outline-variant/40\">{l_update}</a>\
         </div>\
         <div class=\"font-code-sm text-code-sm text-on-surface-variant\">{l_docs_note}</div>\
         </footer>",
        l_source = l_source,
        l_feedback = l_feedback,
        l_openapi = l_openapi,
        l_ver_tip = l_ver_tip,
        l_update_tip = l_update_tip,
        l_update = l_update,
        l_docs_note = l_docs_note,
    )
}

/// 状态胶囊引擎（外壳脚本，只挂载一次——路由换 main/导航不触碰它）：
/// 并行探 /ready + /api/systems，驱动导航胶囊三态（就绪绿 / 降级琥珀 /
/// 探针失败红），并广播 `sfa:status` 事件（detail: {ok, count, systems}）
/// 供页面片段订阅（home 的连接横幅、setup 的面板）。最近一次结果存
/// `window.__sfaStatus`——路由换页后片段挂载时可立即补渲染。
const STATUS_JS: &str = r#"(function () {
    var TXT = __STATUS_TEXT__;
    // 胶囊节点每次现查——SPA 路由会整节点替换导航，闭包里缓存初次加载的
    // 元素会写到已分离的旧节点上（换页后胶囊永不更新）
    function setPill(cls, label) {
        var dot = document.getElementById('status-dot');
        var txt = document.getElementById('status-text');
        if (dot) dot.className = 'w-2 h-2 rounded-full ' + cls;
        if (txt) txt.textContent = label;
    }
    // fetch 带 8s 中断兜底：探针是页面装饰，不该因单个挂起的请求把
    // 整轮 refresh 卡死（fetch 本身无超时语义）
    function fetchOK(url, wantJson) {
        var c = new AbortController();
        var t = setTimeout(function () { c.abort(); }, 8000);
        return fetch(url, { signal: c.signal })
            .then(function (x) { return wantJson ? x.json() : x.ok; })
            .catch(function () { return wantJson ? null : false; })
            .finally(function () { clearTimeout(t); });
    }
    function probeErrText(msg) {
        if (!msg) return '';
        if (msg.indexOf('连接超时') === 0) return 'Connection timed out (5s probe)';
        if (msg.indexOf('探测任务失败') === 0) return 'Probe task failed: ' + msg.slice(7);
        var um = msg.match(/^目标系统当前不可达.*（(.*)）$/);
        if (um) return 'Target system currently unreachable, please retry later ('
            + um[1].replace(/^连接失败:\s*/, 'connection failed: ') + ')';
        return msg; // RFC errors are English already
    }
    // 由 detail 渲染胶囊（refresh 与换页重绘共用同一条状态链）
    function renderPill(d) {
        var systems = d.systems || [];
        var bad = systems.filter(function (s) { return !s.connected; });
        if (!d.hasSystems) { setPill('bg-red-500', TXT.down); }
        else if (d.count === 0) { setPill('bg-amber-500 animate-pulse', TXT.none); }
        else if (bad.length) { setPill('bg-amber-500', TXT.bad.replace('{n}', String(bad.length))); }
        else if (d.ok) { setPill('bg-green-500', TXT.ready.replace('{n}', String(d.count))); }
        else { setPill('bg-amber-500', TXT.stale); }
    }
    async function refresh() {
        try {
            var results = await Promise.all([
                fetchOK('/ready', false),
                fetchOK('/api/systems', true),
            ]);
            var ready = results[0];
            var sys = results[1];
            var detail = {
                ok: ready,
                count: sys ? sys.count : 0,
                systems: (sys && sys.systems) || [],
                hasSystems: !!sys,
                probeErrText: probeErrText,
            };
            window.__sfaStatus = detail;
            renderPill(detail);
            document.dispatchEvent(new CustomEvent('sfa:status', { detail: detail }));
        } catch (_) {
            setPill('bg-red-500', TXT.down);
        }
    }
    refresh();
    setInterval(refresh, 30000);
    // SPA 换页挂载：导航（含胶囊）被整节点替换——立即用最近一轮状态重绘
    // 新胶囊，并广播给新挂载的页面片段（等下一轮 30s 探活会空白太久）
    document.addEventListener('sfa:remount', function () {
        var s = window.__sfaStatus;
        if (s) {
            renderPill(s);
            document.dispatchEvent(new CustomEvent('sfa:status', { detail: s }));
        }
    });
})();
"#;

/// SPA-lite 路由（外壳脚本）：拦截站内页面链接 → fetch → 淡出换
/// `<main>`+导航 → 淡入 + pushState。片段脚本按 `window.SFA_cleanup`
/// 约定自清理（定时器/监听器），换页前调用；script 节点重建以触发执行。
const ROUTER_JS: &str = r#"(function () {
    var PAGES = __SHELL_PAGES__;
    function pageUrl(a) {
        if (a.target || a.hasAttribute('download')) return null;
        var h = a.getAttribute('href');
        if (!h || h.charAt(0) === '#') return null;
        var u;
        try { u = new URL(a.href, location.href); } catch (e) { return null; }
        if (u.origin !== location.origin || PAGES.indexOf(u.pathname) < 0) return null;
        return u.pathname + u.search;
    }
    function reviveScripts(root) {
        root.querySelectorAll('script').forEach(function (old) {
            var s = document.createElement('script');
            for (var i = 0; i < old.attributes.length; i++) {
                var a = old.attributes[i];
                s.setAttribute(a.name, a.value);
            }
            s.textContent = old.textContent;
            old.parentNode.replaceChild(s, old);
        });
    }
    function cleanup() {
        if (typeof window.SFA_cleanup === 'function') {
            try { window.SFA_cleanup(); } catch (e) {}
            window.SFA_cleanup = null;
        }
    }
    var navigating = false;
    async function go(url, push) {
        if (navigating) return;
        navigating = true;
        var cur = document.querySelector('main');
        // fetch 带 8s 中断兜底：挂起的请求会让 navigating 永远为 true，
        // 此后所有换页全部失效（回退整页导航由 catch 负责，语义不丢）
        var abort = new AbortController();
        var abortTimer = setTimeout(function () { abort.abort(); }, 8000);
        try {
            var res = await fetch(url, {
                headers: { 'Accept': 'text/html' },
                signal: abort.signal,
            });
            if (!res.ok) throw new Error(String(res.status));
            var doc = new DOMParser().parseFromString(await res.text(), 'text/html');
            var main = doc.querySelector('main');
            var nav = doc.querySelector('nav');
            if (!main || !nav) throw new Error('shell missing');
            cleanup();
            if (cur) cur.style.opacity = '0';
            await new Promise(function (r) { setTimeout(r, 140); });
            document.querySelector('main').replaceWith(document.importNode(main, true));
            document.querySelector('nav').replaceWith(document.importNode(nav, true));
            document.title = doc.title;
            document.documentElement.lang = doc.documentElement.lang;
            reviveScripts(document.querySelector('main'));
            if (push) history.pushState({}, '', url);
            window.scrollTo(0, 0);
            document.dispatchEvent(new CustomEvent('sfa:remount'));
            requestAnimationFrame(function () {
                var m = document.querySelector('main');
                if (m) m.style.opacity = '1';
            });
        } catch (e) {
            clearTimeout(abortTimer);
            if (cur) cur.style.opacity = '1';
            location.href = url; // fetch 失败（离线/网络错/超时）→ 整页导航兜底
        } finally {
            clearTimeout(abortTimer);
            navigating = false;
        }
    }
    document.addEventListener('click', function (e) {
        if (e.defaultPrevented || e.button !== 0 || e.metaKey || e.ctrlKey || e.shiftKey || e.altKey) return;
        var a = e.target.closest('a');
        if (!a) return;
        var url = pageUrl(a);
        if (!url || url === location.pathname + location.search) return;
        e.preventDefault();
        go(url, true);
    });
    window.addEventListener('popstate', function () { go(location.pathname + location.search, false); });
})();
"#;

/// 本地化状态文案（注入 [`STATUS_JS`] 的 `__STATUS_TEXT__`）。
fn status_text_json(lang: &str) -> String {
    if lang == "zh" {
        serde_json::json!({
            "ready": "就绪 · {n} 个系统",
            "bad": "{n} 个不可达",
            "none": "未配置 SAP 系统",
            "stale": "SAP 连接异常",
            "down": "探针失败",
        })
        .to_string()
    } else {
        serde_json::json!({
            "ready": "ready · {n} system(s)",
            "bad": "{n} unreachable",
            "none": "no SAP system",
            "stale": "SAP connection issue(s)",
            "down": "probe failed",
        })
        .to_string()
    }
}

/// 外壳脚本：状态引擎 + SPA-lite 路由（页面片段之外，路由换页不触碰）。
fn shell_scripts(lang: &str) -> String {
    STATUS_JS.replace("__STATUS_TEXT__", &status_text_json(lang))
        + &ROUTER_JS.replace(
            "__SHELL_PAGES__",
            &serde_json::to_string(SHELL_PAGES).unwrap_or_default(),
        )
}

/// 片段页完整外壳：与所有页面同源的 Material 3（共享 head + 统一导航 +
/// 统一页脚）。片段只写正文；`heading` 为 true 时外壳渲染 h1（logs/docs
/// 这类没有自带标题的片段），home/setup 自带 hero 标题则传 false。
pub fn render_shell(
    lang: &str,
    active: &str,
    title: &str,
    heading: bool,
    body_html: &str,
) -> String {
    let t = "sap-for-agents";
    let html_lang = if lang == "zh" { "zh-CN" } else { "en" };
    let h1 = if heading {
        format!(
            "<h1 class=\"font-headline-md text-headline-md text-on-surface mb-md\">{title}</h1>"
        )
    } else {
        String::new()
    };
    format!(
        "<!DOCTYPE html><html lang=\"{html_lang}\" class=\"light\"><head>\
<meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
<title>{t} · {title}</title>\
{TAILWIND_HEAD}</head>\
<body class=\"font-body-md min-h-screen flex flex-col bg-background text-on-surface blueprint-bg mesh-gradient\">{}\
<main class=\"sfa-main flex-grow pt-24 pb-xl px-margin-mobile md:px-margin-desktop max-w-[1440px] mx-auto w-full\">{h1}\
{body_html}</main>\
{}\
<script>{scripts}</script></body></html>",
        nav_html(active, lang),
        footer_html(lang),
        h1 = h1,
        body_html = body_html,
        scripts = shell_scripts(lang),
    )
}

/// 页脚占位符填充（同步、可测）：版本徽标 + 更新提示。
/// `hint` = None 时更新提示隐藏；Some((版本, 链接)) 时显示。
fn fill_page_placeholders(html: String, hint: Option<(&str, &str)>) -> String {
    let (hint_vis, latest_ver, latest_url) = match hint {
        Some((v, u)) => ("inline-block", v, u),
        None => ("none", "", "#"),
    };
    html.replace("{{VERSION}}", env!("CARGO_PKG_VERSION"))
        .replace("{{COMMIT}}", crate::version::git_commit())
        .replace("{{UPDATE_HINT_VISIBILITY}}", hint_vis)
        .replace("{{LATEST_VERSION}}", latest_ver)
        .replace("{{LATEST_URL}}", latest_url)
}

/// 页面装配全流程（异步：更新提示需要查 GitHub）：render_shell + 页脚占位符。
/// 全部 HTML 页面处理器（/ /setup /logs /docs）都走这里。
pub async fn render_page(
    lang: &str,
    active: &str,
    title: &str,
    heading: bool,
    body_html: &str,
) -> String {
    let shell = render_shell(lang, active, title, heading, body_html);
    let hint = crate::version::update_hint().await;
    fill_page_placeholders(shell, hint.as_ref().map(|(v, u)| (v.as_str(), u.as_str())))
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
    let html = crate::ui::render_page(&lang, "logs", title, true, fragment).await;
    (
        [(axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8")],
        html,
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
    fn nav_has_all_five_entries_and_active_highlight() {
        let en = nav_html("logs", "en");
        for href in ["/", "/setup", "/logs", "/docs", "/agents.md"] {
            assert!(en.contains(&format!("href=\"{href}\"")), "缺入口 {href}");
        }
        assert!(en.contains(">Logs</a>"));
        assert!(en.contains("border-b-2 border-primary"), "active 高亮缺失");
        // 当前页（logs）的链接带 active 样式；其他页不带
        let logs_active = "<a class=\"text-primary border-b-2 border-primary pb-1 font-body-md text-body-md font-bold\" href=\"/logs\">";
        assert!(en.contains(logs_active), "logs 未高亮");
        assert!(!en.contains("href=\"/setup\" class=\"text-primary border-b-2"));
        // 状态胶囊与语言切换、移动端入口行、正式版徽章
        assert!(en.contains("status-dot") && en.contains("lang=en") && en.contains("lang=zh"));
        assert!(en.contains("sfa-mobile-nav"), "移动端导航行缺失");
        assert!(
            en.contains(&format!(">v{}</a>", env!("CARGO_PKG_VERSION"))),
            "正式版徽章缺失（nav 品牌旁的版本药丸）"
        );
        // 导航不含脚本（路由整节点替换安全）
        assert!(!en.contains("<script"));
    }

    #[test]
    fn nav_labels_switch_by_language() {
        let zh = nav_html("logs", "zh");
        assert!(zh.contains(">日志</a>") && zh.contains("配置台"));
        assert!(!zh.contains(">Logs</a>"));
    }

    #[test]
    fn render_shell_is_full_material_document() {
        let shell = render_shell("en", "logs", "Audit Log", true, "<div id=f></div>");
        assert!(shell.starts_with("<!DOCTYPE html>"));
        // 与全部页面同源的设计系统：tailwind.config + 三字体
        assert!(shell.contains("tailwind.config"));
        assert!(shell.contains("Space Grotesk"));
        assert!(shell.contains("JetBrains Mono"));
        // 同款固定导航 + 片段 + 标题 + 统一页脚 + 外壳脚本
        assert!(shell.contains("fixed top-0 w-full z-50"));
        assert!(shell.contains("id=f"));
        assert!(shell.contains("Audit Log"));
        assert!(shell.contains("v{{VERSION}}"), "页脚版本占位符缺失");
        assert!(shell.contains("sfa:status"), "状态引擎缺失");
        assert!(shell.contains("sfa-mobile-nav"));
        assert!(shell.contains("</html>"));
    }

    #[test]
    fn shell_omits_h1_when_fragment_has_own_heading() {
        let with = render_shell("en", "home", "Home", true, "<p>x</p>");
        let without = render_shell("en", "home", "Home", false, "<h1>hero</h1>");
        assert!(with.contains("<h1 class=\"font-headline-md"));
        assert!(!without.contains("<h1 class=\"font-headline-md"));
        assert!(without.contains("<h1>hero</h1>"));
    }

    #[test]
    fn footer_placeholders_fill_and_update_hint_toggles() {
        let shell = render_shell("en", "logs", "Audit Log", true, "<p>x</p>");
        let no_hint = fill_page_placeholders(shell.clone(), None);
        assert!(no_hint.contains(&format!("v{}", env!("CARGO_PKG_VERSION"))));
        assert!(no_hint.contains("display:none"), "无更新时提示应隐藏");
        assert!(!no_hint.contains("{{VERSION}}"));
        let with_hint = fill_page_placeholders(shell, Some(("9.9.9", "https://example.com")));
        assert!(with_hint.contains("display:inline-block"));
        assert!(with_hint.contains("9.9.9"));
        assert!(with_hint.contains("https://example.com"));
    }

    #[test]
    fn status_engine_is_localized_and_router_lists_pages() {
        let zh_scripts = shell_scripts("zh");
        assert!(zh_scripts.contains("就绪"));
        assert!(zh_scripts.contains("sfa:status"));
        assert!(zh_scripts.contains("sfa:remount"));
        let en_scripts = shell_scripts("en");
        assert!(en_scripts.contains("ready · {n} system(s)"));
        assert!(en_scripts.contains("\"/setup\""));
        assert!(en_scripts.contains("SFA_cleanup"), "路由清理约定缺失");
    }
}
