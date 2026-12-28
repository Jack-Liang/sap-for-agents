//! ATC quickfix 评估与应用（v1.0.0 P1.1；对标 abap-adt-mcp 的
//! atcQuickfixProposals / atcApplyQuickfix）。
//!
//! 契约（abap-adt-api `refactor.ts`，逐字核对）：
//!
//! **提案**：`POST /sap/bc/adt/quickfixes/evaluation?uri={对象源码URL}#start={line},{column}`，
//! Content-Type/Accept `application/*`，请求体即源码原文；响应
//! `qf:evaluationResults > evaluationResult`（adtcore:objectReference 属性 +
//! `adtcore:name`/`adtcore:description` + `userContent` 文本）。
//!
//! **编辑**：`POST {proposal 自身的 uri}`（必须是 /quickfixes/ 资源），body
//! `<quickfixes:proposalRequest>`：`<input>` 内 `<content>`（转义源码）+
//! `<adtcore:objectReference adtcore:uri="{proposal.uri}#start={line},{col}"/>`，
//! 外层 `<userContent>`。响应 `qf:proposalResult > deltas > unit`，每个 unit 带
//! `adtcore:objectReference@uri`（`#start=L,C;end=L,C` fragment）与 `<content>`。
//!
//! **应用是纯客户端编排**（上游同样如此，没有后端 apply 端点）：按 range 换算
//! 绝对偏移 → 自底向上 splice → 走本网关的写管线（锁→写→解锁→激活）回写。
//! 行 1-based、列 0-based（ADT fragment 约定，与上游一致）。定位到其他对象的
//! delta 跳过并计数（`edits_skipped`）——上游同款语义：我们只持有目标对象的
//! 锁与源码，跨对象编辑静默吞掉会丢一致性。
//!
//! 能力门：入口过 `require_cap("quickfixes")`（7.52 等老版本缺集合时干净拒绝）。
//!
//! read_only 分级：提案是读（放行）；应用走写管线，只读系统 403 `READ_ONLY`
//! （只读守卫 ⑨ 按路径拦 + handler 内 `ensure_writable` 兜底——v1.0.0 时
//! REST 这条路径漏在守卫之外，只有 MCP `quickfix_apply` 工具拦了）。

use crate::adt_caps::require_cap;
use crate::error::RfcError;
use crate::objects::{self, ObjectType};
use crate::systems::{Sap, SystemHandle};
use axum::extract::State as AxumState;
use serde::Deserialize;
use std::sync::Arc;

// ========================================================================
// 路由
// ========================================================================

pub fn router() -> axum::Router<crate::runtime::SharedState> {
    axum::Router::new()
        .route(
            "/api/quickfixes/proposals",
            axum::routing::post(proposals_handler),
        )
        .route("/api/quickfixes/apply", axum::routing::post(apply_handler))
}

/// read_only 系统不允许应用 quickfix（对象面写）。与 rapgen / logpoints /
/// traces 的同纪律：守卫按路径拦一道，handler 再兜一道。
fn ensure_writable(sap: &Sap) -> Result<(), RfcError> {
    if crate::settings::current().read_only || sap.read_only {
        return Err(RfcError {
            code: -1,
            status: 403,
            message: "read_only 系统不允许应用 quickfix（对象面写）".into(),
            key: "READ_ONLY".into(),
        });
    }
    Ok(())
}

// ========================================================================
// 共用请求形状
// ========================================================================

#[derive(Deserialize)]
pub struct QuickfixTarget {
    /// 对象类型（prog/class/intf/fugr/func/…；与 /api/objects 一致的别名表）
    #[serde(rename = "type")]
    obj_type: String,
    name: String,
    /// 函数对象必填（或可反解时省略——沿用 resolve_group_if_needed）
    #[serde(default)]
    group: Option<String>,
    /// class 测试包含（仅 class 支持；缺省 = 主源码）
    #[serde(default)]
    include: Option<String>,
}

/// 提案请求：`{type,name,group?,include?,line,column,source?}`。
/// line 1-based、column 0-based（ADT fragment 约定）。
#[derive(Deserialize)]
pub struct ProposalsBody {
    #[serde(flatten)]
    target: QuickfixTarget,
    line: u32,
    column: u32,
    /// 可选：调用方已持有源码时免一次读（服务端仍以此为准做提案）
    #[serde(default)]
    source: Option<String>,
}

/// 应用请求：提案字段回传（uri/line/column/user_content 来自 proposals 响应）。
#[derive(Deserialize)]
pub struct ApplyBody {
    #[serde(flatten)]
    target: QuickfixTarget,
    /// quickfix 提案 URI（/sap/bc/adt/quickfixes/... 资源）
    proposal_uri: String,
    line: u32,
    column: u32,
    #[serde(default)]
    user_content: Option<String>,
    #[serde(default = "default_true")]
    activate: bool,
    #[serde(default)]
    transport: Option<String>,
}

fn default_true() -> bool {
    true
}

// ========================================================================
// POST /api/quickfixes/proposals
// ========================================================================

pub(crate) async fn proposals_handler(
    AxumState(_state): AxumState<crate::runtime::SharedState>,
    sap: Sap,
    body: axum::Json<ProposalsBody>,
) -> Result<axum::Json<serde_json::Value>, RfcError> {
    require_cap(&sap, "quickfixes").await?;
    let sys = sap.arc();
    let (obj_type, group, source_url, source) = resolve_target(&sys, &body.target).await?;
    let source = match &body.source {
        Some(s) if !s.trim().is_empty() => s.clone(),
        _ => source,
    };

    let adt = sys.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
    let uri_param = format!("{source_url}#start={},{}", body.line, body.column);
    let resp = adt
        .request_raw(
            axum::http::Method::POST,
            "quickfixes/evaluation",
            &[("uri", uri_param.as_str())],
            Some(source.as_bytes()),
            Some("application/*"),
            "application/*",
            &[],
            None,
            None,
        )
        .await?;
    let text = String::from_utf8_lossy(&resp.body).to_string();
    if resp.status != 200 {
        return Err(crate::explore::adt_err(
            resp.status,
            &text,
            "评估 quickfix 提案失败",
        ));
    }
    let proposals = parse_proposals(&text);
    Ok(axum::Json(serde_json::json!({
        "type": obj_type.api_name(),
        "name": body.target.name,
        "group": if group.is_empty() { None } else { Some(group) },
        "position": {"line": body.line, "column": body.column},
        "count": proposals.len(),
        "proposals": proposals,
        "hint": "取任一 proposal 的 uri/line/column/user_content 回传 \
                 POST /api/quickfixes/apply；应用是本地编排（锁→写→激活）",
    })))
}

// ========================================================================
// POST /api/quickfixes/apply
// ========================================================================

pub(crate) async fn apply_handler(
    AxumState(_state): AxumState<crate::runtime::SharedState>,
    sap: Sap,
    body: axum::Json<ApplyBody>,
) -> Result<axum::Json<serde_json::Value>, RfcError> {
    require_cap(&sap, "quickfixes").await?;
    ensure_writable(&sap)?;
    if !body.proposal_uri.contains("/sap/bc/adt/quickfixes/") {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: format!(
                "proposal_uri 不是 quickfix 提案资源（须含 /sap/bc/adt/quickfixes/）: {}",
                body.proposal_uri
            ),
            key: "QUICKFIX_PROPOSAL_INVALID".into(),
        });
    }
    let sys = sap.arc();
    let (obj_type, group, source_url, source) = resolve_target(&sys, &body.target).await?;

    let adt = sys.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
    // ① POST 提案资源取编辑集
    // 注意：objectReference 里放源码资源 uri（上游 proposal.uri 语义），
    // proposal_uri（provider 资源）只作 POST 目标——放错处后端报 No URI-Mapping
    let req_xml = proposal_request_xml(
        &source,
        &source_url,
        body.line,
        body.column,
        body.user_content.as_deref(),
    );
    let proposal_path = adt_rel(&body.proposal_uri)?;
    let resp = adt
        .request_raw(
            axum::http::Method::POST,
            &proposal_path,
            &[],
            Some(req_xml.as_bytes()),
            Some("application/*"),
            "application/*",
            &[],
            None,
            None,
        )
        .await?;
    let text = String::from_utf8_lossy(&resp.body).to_string();
    if resp.status != 200 {
        return Err(crate::explore::adt_err(
            resp.status,
            &text,
            "获取 quickfix 编辑集失败",
        ));
    }
    let deltas = parse_deltas(&text);
    if deltas.is_empty() {
        return Err(RfcError {
            code: -1,
            status: 422,
            message: "提案未返回任何编辑（deltas 为空）——该位置可能没有可应用的 quickfix".into(),
            key: "QUICKFIX_NO_DELTAS".into(),
        });
    }

    // ② 本地 splice（自底向上；跨对象跳过）
    let edited_uri = edited_source_url(&source_url, body.target.include.as_deref());
    let (new_source, applied, skipped) = apply_deltas(&source, &deltas, &edited_uri)?;
    if applied == 0 {
        return Err(RfcError {
            code: -1,
            status: 422,
            message: format!(
                "提案的 {} 条编辑全部定位到其他对象（本对象 {} 无编辑）——\
                 quickfix 跨对象修改需人工处理",
                deltas.len(),
                edited_uri
            ),
            key: "QUICKFIX_NO_LOCAL_EDITS".into(),
        });
    }

    // ③ 写管线回写（锁→写→解锁→激活 + 激活结果校验）
    let outcome = objects::write_object_source_in(
        &sys,
        obj_type,
        &body.target.name,
        &group,
        &new_source,
        body.transport.as_deref(),
        body.activate,
        false,
        None,
        body.target.include.as_deref(),
        true,
        None,
    )
    .await?;
    let outcome_json = serde_json::to_value(&outcome).unwrap_or(serde_json::json!({}));

    Ok(axum::Json(serde_json::json!({
        "applied": applied,
        "edits_skipped": skipped,
        "deltas_total": deltas.len(),
        "proposal_uri": body.proposal_uri,
        "write": outcome_json,
        "note": "quickfix 应用后源码已重写；activated.success=false 时读 \
                 write.activated.messages 修复后重试",
    })))
}

// ========================================================================
// 目标解析（读源码 + 拼对象源码 URL）
// ========================================================================

/// 解析 body 里的对象定位 → (类型, 组, 源码 URL, 当前源码)。
/// include 变体的读走 includes/{inc} 资源；主源码走既有 read_current_source。
async fn resolve_target(
    sys: &Arc<SystemHandle>,
    t: &QuickfixTarget,
) -> Result<(ObjectType, String, String, String), RfcError> {
    let obj_type = resolve_obj_type(&t.obj_type)?;
    let name = t.name.trim().to_uppercase();
    let group =
        crate::server_objects::resolve_group_if_needed(sys, obj_type, &name, t.group.clone())
            .await?;
    let adt = sys.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
    let rel = match t.include.as_deref() {
        Some(inc) => format!("{}/includes/{inc}", obj_type.base_rel(&name, &group)),
        None => obj_type.source_rel(&name, &group),
    };
    let source_url = format!("/sap/bc/adt/{rel}");
    let lines = adt.get_text_lines(&rel).await?;
    Ok((obj_type, group, source_url, lines.join("\n")))
}

fn resolve_obj_type(type_str: &str) -> Result<ObjectType, RfcError> {
    ObjectType::parse(type_str).ok_or_else(|| RfcError {
        code: -1,
        status: 400,
        message: format!("未知对象类型 \"{type_str}\"（见 GET /api/version 或 AGENTS.md 类型表）"),
        key: "OBJECT_TYPE_INVALID".into(),
    })
}

/// 提案资源 URI（绝对形态 /sap/bc/adt/...）→ 相对路径（get_raw 语义）。
fn adt_rel(absolute: &str) -> Result<String, RfcError> {
    absolute
        .split('#')
        .next()
        .unwrap_or(absolute)
        .strip_prefix("/sap/bc/adt/")
        .map(str::to_owned)
        .ok_or_else(|| RfcError {
            code: -1,
            status: 400,
            message: format!("proposal_uri 不是 /sap/bc/adt/ 资源: {absolute}"),
            key: "QUICKFIX_PROPOSAL_INVALID".into(),
        })
}

/// 被编辑资源 URL：include 变体时 deltas 的 uri 指向 includes/{inc}。
fn edited_source_url(source_url: &str, include: Option<&str>) -> String {
    match include {
        Some(inc) => format!(
            "{}/includes/{inc}",
            source_url
                .strip_suffix("/source/main")
                .unwrap_or(source_url)
        ),
        None => source_url.to_string(),
    }
}

/// `<quickfixes:proposalRequest>` 请求体（子元素顺序照抄上游 refactor.ts）。
fn proposal_request_xml(
    source: &str,
    proposal_uri: &str,
    line: u32,
    column: u32,
    user_content: Option<&str>,
) -> String {
    let esc = |s: &str| {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    };
    let uc = user_content.unwrap_or("");
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
<quickfixes:proposalRequest xmlns:quickfixes=\"http://www.sap.com/adt/quickfixes\" \
xmlns:adtcore=\"http://www.sap.com/adt/core\">\
<input><content>{}</content>\
<adtcore:objectReference adtcore:uri=\"{}#start={},{}\"/></input>\
<userContent>{}</userContent>\
</quickfixes:proposalRequest>",
        esc(source),
        proposal_uri,
        line,
        column,
        esc(uc)
    )
}

// ========================================================================
// 响应解析（字符串扫描——与 checks.rs 的 worklist 解析同款姿态）
// ========================================================================

/// 解析 evaluationResults → 提案清单（index 供 agent 引用）。
pub(crate) fn parse_proposals(xml: &str) -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    for seg in split_elements(xml, "evaluationResult") {
        let obj_uri = attr_of(&seg, "adtcore:objectReference", "adtcore:uri")
            .or_else(|| attr_of(&seg, "adtcore:uri", "adtcore:uri"));
        let name = child_text(&seg, "adtcore:name");
        let desc = child_text(&seg, "adtcore:description");
        let user_content = decode_entities(&child_text(&seg, "userContent"));
        let (line, column) = obj_uri.as_deref().and_then(fragment_pos).unwrap_or((0, 0));
        let uri = obj_uri.unwrap_or_default();
        if uri.is_empty() {
            continue;
        }
        out.push(serde_json::json!({
            "uri": uri,
            "name": name,
            "description": desc,
            "user_content": user_content,
            "line": line,
            "column": column,
        }));
    }
    for (i, p) in out.iter_mut().enumerate() {
        p["index"] = serde_json::json!(i);
    }
    out
}

/// 一个 delta 编辑（unit 解析产物）。
#[derive(Debug, Clone)]
pub(crate) struct QuickfixDelta {
    /// 被编辑资源的 ADT URL（不含 fragment）
    pub uri: String,
    /// (start_line, start_col, end_line, end_col)：行 1-based、列 0-based
    pub range: (u32, u32, u32, u32),
    pub content: String,
}

/// 解析 proposalResult → delta 清单。
pub(crate) fn parse_deltas(xml: &str) -> Vec<QuickfixDelta> {
    let mut out = Vec::new();
    for seg in split_elements(xml, "unit") {
        let full_uri = match attr_of(&seg, "adtcore:objectReference", "adtcore:uri") {
            Some(u) => u,
            None => continue,
        };
        let (uri, range) = split_uri_fragment(&full_uri);
        let Some(range) = range else { continue };
        out.push(QuickfixDelta {
            uri,
            range,
            content: decode_entities(&child_text(&seg, "content")),
        });
    }
    out
}

/// `uri#start=L,C;end=L,C` → (uri, Some(range))；无 fragment → (uri, None)。
pub(crate) fn split_uri_fragment(full: &str) -> (String, Option<(u32, u32, u32, u32)>) {
    match full.split_once("#start=") {
        None => (full.to_string(), None),
        Some((uri, frag)) => {
            let mut nums: Vec<u32> = Vec::new();
            for part in frag.split([';', ',']) {
                let token = part.split('=').next_back().unwrap_or("").trim();
                if let Ok(n) = token.parse::<u32>() {
                    nums.push(n);
                }
            }
            let range = if nums.len() >= 4 {
                (nums[0], nums[1], nums[2], nums[3])
            } else if nums.len() >= 2 {
                (nums[0], nums[1], nums[0], nums[1])
            } else {
                return (uri.to_string(), None);
            };
            (uri.to_string(), Some(range))
        }
    }
}

/// 从 proposal 的 uri fragment 抖出行列（evaluationResult 也带 #start 位置）。
fn fragment_pos(full: &str) -> Option<(u32, u32)> {
    match split_uri_fragment(full) {
        (_, Some((l, c, _, _))) => Some((l, c)),
        _ => None,
    }
}

/// 把 delta 应用到源码：自底向上 splice（前面的偏移不受后面的替换影响）。
/// 返回 (新源码, 应用数, 跳过数)。uri 不匹配目标资源的 delta 记跳过。
pub(crate) fn apply_deltas(
    source: &str,
    deltas: &[QuickfixDelta],
    edited_uri: &str,
) -> Result<(String, usize, usize), RfcError> {
    // 统一到 LF 计算（写管线自会处理 CRLF 语义；偏移按 LF 行模型）
    let norm = source.replace("\r\n", "\n");
    let mut edits: Vec<(usize, usize, &str)> = Vec::new(); // (start, end, content)
    let mut skipped = 0usize;
    for d in deltas {
        if !uri_matches(&d.uri, edited_uri) {
            skipped += 1;
            continue;
        }
        let start = offset_of(&norm, d.range.0, d.range.1)?;
        let end = offset_of(&norm, d.range.2, d.range.3)?;
        if end < start {
            return Err(RfcError {
                code: -1,
                status: 422,
                message: format!(
                    "delta range 非法（end 在 start 之前）: {}#start={},{};end={},{}",
                    d.uri, d.range.0, d.range.1, d.range.2, d.range.3
                ),
                key: "QUICKFIX_RANGE_INVALID".into(),
            });
        }
        edits.push((start, end, d.content.as_str()));
    }
    // 起点降序（同起点时长者优先替换，避免嵌套时错位——上游按绝对偏移排序同理）
    edits.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
    // 区间两两相交检测（排序后相邻比较即可）：部分重叠的 delta 自底向上
    // splice 会乱序应用——先替换大区间后字符串变短，后应用的 replace_range
    // 超出新长度直接 panic，或切进已替换内容静默拼坏源码。delta 来自 SAP
    // 返回的外部数据，相交即整批拒绝（让人工处理），好过 panic 或写坏。
    for w in edits.windows(2) {
        let (hi, lo) = (&w[0], &w[1]);
        if lo.1 > hi.0 {
            return Err(RfcError {
                code: -1,
                status: 422,
                message: format!(
                    "quickfix delta 区间相交（{}..{} 与 {}..{}）——不支持的嵌套/重叠编辑，请人工处理",
                    lo.0, lo.1, hi.0, hi.1
                ),
                key: "QUICKFIX_RANGE_INVALID".into(),
            });
        }
    }
    let mut out = norm;
    for (start, end, content) in edits {
        out.replace_range(start..end, content);
    }
    Ok((out, deltas.len() - skipped, skipped))
}

/// delta 的 uri 与被编辑资源匹配（忽略大小写与 query 后缀——SAP 有时带 ?version=）。
fn uri_matches(delta_uri: &str, edited_uri: &str) -> bool {
    let strip = |u: &str| -> String {
        u.split('?')
            .next()
            .unwrap_or(u)
            .trim_end_matches('/')
            .to_ascii_lowercase()
    };
    strip(delta_uri) == strip(edited_uri)
}

/// (line 1-based, col 0-based) → LF 文本里的绝对偏移（越界即错——错位 splice
/// 会静默破坏源码，宁可失败让调用方重读）。
///
/// 列按 **字符** 计数（ADT fragment 的列语义是字符偏移）：按字节算在含
/// umlaut/中文的行上会把合法列越界拒绝（误报 422），或拼在错误字节位置
/// 静默破坏源码。
fn offset_of(text: &str, line: u32, col: u32) -> Result<usize, RfcError> {
    if line == 0 {
        return Err(bad_range("行号从 1 开始（收到 0）"));
    }
    let mut offset = 0usize;
    let mut cur_line = 1u32;
    for l in text.split('\n') {
        if cur_line == line {
            let target = col as usize;
            let mut char_count = 0usize;
            let mut byte_off = 0usize;
            for c in l.chars() {
                if char_count == target {
                    break;
                }
                byte_off += c.len_utf8();
                char_count += 1;
            }
            if target > char_count {
                return Err(bad_range(format!(
                    "列 {col} 超出行 {line} 的长度 {char_count}（字符数）"
                )));
            }
            return Ok(offset + byte_off);
        }
        offset += l.len() + 1; // +1 = 换行符
        cur_line += 1;
    }
    Err(bad_range(format!(
        "行 {line} 超出源码总行数 {}",
        cur_line - 1
    )))
}

fn bad_range(msg: impl std::fmt::Display) -> RfcError {
    RfcError {
        code: -1,
        status: 422,
        message: format!("quickfix delta range 非法: {msg}"),
        key: "QUICKFIX_RANGE_INVALID".into(),
    }
}

// ========================================================================
// XML 小工具（evaluationResult/unit 提取——与 checks.rs 同款字符串扫描）
// ========================================================================

/// 按元素名切出各实例的内段（开标签之后、闭标签之前）。
/// 容忍带属性的开标签（`<finding uri=...>` 形态）——checks.rs 的豁免解析复用。
pub(crate) fn split_elements(xml: &str, element: &str) -> Vec<String> {
    let close = format!("</{element}>");
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(a) = find_open_tag(rest, element) {
        let after_open = &rest[a..];
        let Some(gt_rel) = after_open.find('>') else {
            break;
        };
        let after_gt = &after_open[gt_rel + 1..];
        match after_gt.find(&close) {
            Some(b) => {
                out.push(after_gt[..b].to_string());
                rest = &after_gt[b + close.len()..];
            }
            None => break,
        }
    }
    out
}

/// 找开标签位置：`<element` 直接形态或 `<prefix:element` 前缀形态
/// （前缀回扫到 `<` 锚点）；跳过更长的同名前缀（找 `unit` 不命中
/// `unitPrice`）与闭标签/属性区里的同名字样（靠 `<`/`:` 锚点 + 后边界）。
fn find_open_tag(xml: &str, element: &str) -> Option<usize> {
    let b = xml.as_bytes();
    let is_name = |c: u8| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.');
    let mut from = 0usize;
    loop {
        let rel = xml[from..].find(element)? + from;
        let cand = if rel >= 1 && b[rel - 1] == b'<' {
            Some(rel - 1)
        } else if rel >= 2 && b[rel - 1] == b':' {
            // 前缀形态：回扫 NCName 前缀直到 '<'
            let mut i = rel - 2;
            while i > 0 && is_name(b[i]) {
                i -= 1;
            }
            (b[i] == b'<').then_some(i)
        } else {
            None
        };
        if let Some(a) = cand {
            let after = b.get(rel + element.len()).copied();
            let boundary_ok = after
                .map(|c| {
                    c == b'>' || c == b'/' || c == b' ' || c == b'\t' || c == b'\r' || c == b'\n'
                })
                .unwrap_or(false);
            if boundary_ok {
                return Some(a);
            }
        }
        from = rel + 1;
    }
}

/// `seg` 内首个 `<tag ... attr="value">` 的属性值（tag 可带命名空间前缀）。
/// 属性按本地名精确比较（`adtcore:uri` 命中 `uri`）——裸子串查找会把
/// `subobject="` 误当 `object="`（真 A4H 豁免文档 restrictByObject 踩过）。
pub(crate) fn attr_of(seg: &str, tag: &str, attr: &str) -> Option<String> {
    let open_pos = find_open_tag(seg, tag)?;
    let end = seg[open_pos..].find('>').map(|p| open_pos + p)?;
    let open_tag = &seg[open_pos..=end];
    let mut rest = open_tag;
    while let Some(eq) = rest.find("=\"") {
        let before = &rest[..eq];
        // 属性名 = 末段空白之后的完整 token（可能带 ns 前缀）
        let name = before
            .rsplit(|c: char| c.is_whitespace())
            .next()
            .unwrap_or("");
        let after = &rest[eq + 2..];
        let Some(vend) = after.find('"') else { break };
        let local = name.rsplit(':').next().unwrap_or(name);
        // 全限定（name == attr，如调用方传 "adtcore:uri"）与本地名（local == attr）都命中
        if !name.starts_with('<') && !name.starts_with("xmlns") && (local == attr || name == attr) {
            return Some(after[..vend].to_string());
        }
        rest = &after[vend..];
    }
    None
}

/// 命名空间前缀剥离（豁免文档全元素带 `atcexmpt:`/`atcfinding:` 前缀——
/// 解析器按本地名匹配；上游 fast-xml-parser 同款 removeNSPrefix 语义）。
/// 只重写标签名（`<p:tag>`/`</p:tag>` → `<tag>`/`</tag>`），属性原样保留
/// （attr 查找 needle 是后缀子串，`adtcore:uri=` 含 `uri=` 照常命中）。
/// XML 文本中裸 `<` 非法（必为 &lt;），按字符扫描安全。
pub(crate) fn strip_ns(xml: &str) -> String {
    let b = xml.as_bytes();
    let is_name = |c: u8| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.' | b':');
    let mut out = String::with_capacity(xml.len());
    let mut i = 0usize;
    while i < b.len() {
        if b[i] == b'<' && b.get(i + 1) == Some(&b'/') {
            // 闭标签 </prefix:name
            let mut j = i + 2;
            while j < b.len() && is_name(b[j]) {
                j += 1;
            }
            let name = &xml[i + 2..j];
            let local = name.rsplit(':').next().unwrap_or(name);
            out.push_str("</");
            out.push_str(local);
            i = j;
        } else if b[i] == b'<' && b.get(i + 1).is_some_and(|c| is_name(*c)) {
            // 开标签 <prefix:name
            let mut j = i + 1;
            while j < b.len() && is_name(b[j]) {
                j += 1;
            }
            let name = &xml[i + 1..j];
            let local = name.rsplit(':').next().unwrap_or(name);
            out.push('<');
            out.push_str(local);
            i = j;
        } else {
            // 普通字符（含 <?xml 声明、属性区、文本）——逐字符拷贝
            let ch = xml[i..].chars().next().unwrap_or('<');
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// `seg` 内首个 `<tag ...>text</tag>` 的文本（未解码——decode_entities 负责还原）。
pub(crate) fn child_text(seg: &str, tag: &str) -> String {
    let open = format!("<{tag}");
    let Some(a) = seg.find(&open) else {
        return String::new();
    };
    let after = &seg[a..];
    let Some(gt) = after.find('>') else {
        return String::new();
    };
    let inner = &after[gt + 1..];
    let close = format!("</{tag}>");
    match inner.find(&close) {
        Some(b) => inner[..b].to_string(),
        None => String::new(),
    }
}

/// XML 实体还原（userContent/content 由 SAP 实体转义）。
pub(crate) fn decode_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&#39;", "'")
        .replace("&amp;", "&")
}

// ========================================================================
// 测试
// ========================================================================

#[cfg(test)]
mod tests {
    use super::*;

    // 回归（真机核对 2026-12-23）：objectReference 必须携带源码资源 uri
    // （上游 proposal.uri 语义）——填成 proposal provider uri 时后端报
    // "No URI-Mapping defined for URI"（ExceptionInvalidData）。
    #[test]
    fn proposal_request_references_source_uri() {
        let xml = proposal_request_xml(
            "METHOD foo.\nENDMETHOD.",
            "/sap/bc/adt/oo/classes/zcl_x/source/main",
            12,
            6,
            Some("cx_static_check"),
        );
        assert!(xml.contains("adtcore:uri=\"/sap/bc/adt/oo/classes/zcl_x/source/main#start=12,6\""));
        assert!(!xml.contains("proposal_uri"));
        assert!(xml.contains("<userContent>cx_static_check</userContent>"));
        assert!(xml.contains("METHOD foo."));
    }

    const EVAL_XML: &str = r#"<?xml version="1.0"?>
<qf:evaluationResults xmlns:qf="http://www.sap.com/adt/quickfixes" xmlns:adtcore="http://www.sap.com/adt/core">
  <evaluationResult>
    <adtcore:objectReference adtcore:uri="/sap/bc/adt/quickfixes/evaluation/results/1" adtcore:name="inline_local"/>
    <adtcore:name>inline_local</adtcore:name>
    <adtcore:description>Inline local variable</adtcore:description>
    <userContent>LV_X = 1.</userContent>
  </evaluationResult>
  <evaluationResult>
    <adtcore:objectReference adtcore:uri="/sap/bc/adt/quickfixes/evaluation/results/2"/>
    <adtcore:name>rename</adtcore:name>
    <userContent>&lt;lv_y&gt; = 2 &amp;&amp; true.</userContent>
  </evaluationResult>
</qf:evaluationResults>"#;

    const DELTA_XML: &str = r#"<?xml version="1.0"?>
<qf:proposalResult xmlns:qf="http://www.sap.com/adt/quickfixes" xmlns:adtcore="http://www.sap.com/adt/core">
  <deltas>
    <unit>
      <adtcore:objectReference adtcore:uri="/sap/bc/adt/oo/classes/zcl_demo/source/main#start=3,4;end=3,13" adtcore:name="ZCL_DEMO"/>
      <content>lv_new</content>
    </unit>
    <unit>
      <adtcore:objectReference adtcore:uri="/sap/bc/adt/oo/classes/zcl_other/source/main#start=1,0;end=1,5" adtcore:name="ZCL_OTHER"/>
      <content>elsewhere</content>
    </unit>
    <unit>
      <adtcore:objectReference adtcore:uri="/sap/bc/adt/oo/classes/zcl_demo/source/main#start=2,0;end=2,11" adtcore:name="ZCL_DEMO"/>
      <content>REPLACED-LINE2</content>
    </unit>
  </deltas>
</qf:proposalResult>"#;

    #[test]
    fn parse_proposals_extracts_indexed_entries() {
        let proposals = parse_proposals(EVAL_XML);
        assert_eq!(proposals.len(), 2);
        assert_eq!(proposals[0]["index"], 0);
        assert_eq!(
            proposals[0]["uri"],
            "/sap/bc/adt/quickfixes/evaluation/results/1"
        );
        assert_eq!(proposals[0]["user_content"], "LV_X = 1.");
        assert_eq!(
            proposals[1]["user_content"], "<lv_y> = 2 && true.",
            "实体应还原"
        );
        assert_eq!(proposals[1]["index"], 1);
    }

    #[test]
    fn parse_deltas_splits_fragment_ranges() {
        let deltas = parse_deltas(DELTA_XML);
        assert_eq!(deltas.len(), 3);
        assert_eq!(deltas[0].uri, "/sap/bc/adt/oo/classes/zcl_demo/source/main");
        assert_eq!(deltas[0].range, (3, 4, 3, 13));
        assert_eq!(deltas[0].content, "lv_new");
    }

    #[test]
    fn apply_deltas_splices_bottom_up_and_skips_foreign_uris() {
        let src = "line one\nline two xx\n  line three yy\nline four\n";
        let deltas = parse_deltas(DELTA_XML);
        let (out, applied, skipped) =
            apply_deltas(src, &deltas, "/sap/bc/adt/oo/classes/ZCL_DEMO/source/main").unwrap();
        // 行 2 先替换（原内容 "line two xx" → REPLACED-LINE2），
        // 行 3 列 4..13（"line thre" 中 "e three yy" 的 9 个字符段）→ lv_new
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines[1], "REPLACED-LINE2");
        assert!(lines[2].contains("lv_new"), "行3应含替换文本: {}", lines[2]);
        assert_eq!(applied, 2);
        assert_eq!(skipped, 1, "zcl_other 的 delta 应跳过");
    }

    #[test]
    fn apply_deltas_is_offset_safe_under_earlier_edits() {
        // 两个 delta 在同一行且起点交错：自底向上替换互不影响
        let src = "aaaa\nbbbbbbbbbb\ncccc\n";
        let deltas = vec![
            QuickfixDelta {
                uri: "/sap/bc/adt/oo/classes/zx/source/main".into(),
                range: (2, 0, 2, 4),
                content: "XX".into(),
            },
            QuickfixDelta {
                uri: "/sap/bc/adt/oo/classes/zx/source/main".into(),
                range: (2, 4, 2, 8),
                content: "YY".into(),
            },
        ];
        let (out, applied, skipped) =
            apply_deltas(src, &deltas, "/sap/bc/adt/oo/classes/zx/source/main").unwrap();
        // 降序应用：先 [4,8)→YY（"bbbbYYbb"），再 [0,4)→XX（"XXYYbb"）
        // —— 前段替换不影响后段的绝对偏移
        assert_eq!(applied, 2);
        assert_eq!(skipped, 0);
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines[1], "XXYYbb", "0..4→XX 与 4..8→YY 拼接后应无错位");
        assert_eq!(lines[0], "aaaa");
        assert_eq!(lines[2], "cccc");
    }

    #[test]
    fn overlapping_deltas_are_rejected_not_spliced() {
        // 部分重叠（0..6 与 3..8）：自底向上 splice 会乱序应用——修复前
        // 大区间替换后字符串变短，后应用的 replace_range panic 或拼坏源码；
        // 现在整批 422 拒绝
        let src = "abcdefghij\n";
        let deltas = vec![
            QuickfixDelta {
                uri: "/x".into(),
                range: (1, 0, 1, 6),
                content: "BIG".into(),
            },
            QuickfixDelta {
                uri: "/x".into(),
                range: (1, 3, 1, 8),
                content: "SMALL".into(),
            },
        ];
        let err = apply_deltas(src, &deltas, "/x").unwrap_err();
        assert_eq!(err.status, 422);
        assert_eq!(err.key, "QUICKFIX_RANGE_INVALID");
    }

    #[test]
    fn offset_of_counts_columns_in_chars_not_bytes() {
        // 含中文的行：列语义是字符偏移（ADT fragment），按字节算会错位
        let src = "中文注释\n第二行\n";
        // 行 1：列 2 = 第三个字符（'注'）——字节偏移 6，字符偏移 2
        assert_eq!(offset_of(src, 1, 2).unwrap(), 6);
        // 行 1：列 4 = 行尾（4 个字符），字节偏移 12
        assert_eq!(offset_of(src, 1, 4).unwrap(), 12);
        // 列 5 越界（按字符数判断）
        assert!(offset_of(src, 1, 5).is_err());
        // 多字节行行为不变（行 2 = "第二行"，列 3 = 行尾 = 13 + 3×3 字节）
        assert_eq!(offset_of(src, 2, 3).unwrap(), 22);
    }

    #[test]
    fn offset_of_validates_bounds() {
        let text = "ab\ncdef\n";
        assert_eq!(offset_of(text, 1, 2).unwrap(), 2);
        assert_eq!(offset_of(text, 2, 4).unwrap(), 7);
        assert!(offset_of(text, 2, 5).is_err(), "列越界应报错");
        // 末尾空行段 = EOF 位置（ADT 的 end-of-file delta 常用「行数+1、列 0」）
        assert_eq!(offset_of(text, 3, 0).unwrap(), 8);
        assert!(offset_of(text, 3, 1).is_err(), "EOF 行的列越界应报错");
        assert!(offset_of(text, 4, 0).is_err(), "行彻底越界应报错");
        assert!(offset_of(text, 0, 0).is_err(), "行号 0 非法");
    }

    #[test]
    fn split_uri_fragment_tolerates_partial_fragments() {
        let (uri, r) = split_uri_fragment("/sap/bc/adt/oo/classes/zx/source/main#start=5,2");
        assert_eq!(uri, "/sap/bc/adt/oo/classes/zx/source/main");
        assert_eq!(r, Some((5, 2, 5, 2)), "只有 start 时 end 折叠为同行同列");
        let (uri2, r2) = split_uri_fragment("/sap/bc/adt/oo/classes/zx/source/main");
        assert_eq!(r2, None);
        assert!(uri2.ends_with("/source/main"));
    }

    // 回归（真 A4H 核对 2026-12-23）：attr_of 按本地名精确比较——
    // `subobject="` 不得命中 `object`（裸子串查找返回了 subobject 的值）。
    #[test]
    fn attr_of_matches_local_name_exactly() {
        let seg = r#"<restrictByObject subobject="false" object="true" package="true">object</restrictByObject>"#;
        assert_eq!(
            attr_of(seg, "restrictByObject", "object").as_deref(),
            Some("true")
        );
        assert_eq!(
            attr_of(seg, "restrictByObject", "subobject").as_deref(),
            Some("false")
        );
        assert_eq!(
            attr_of(seg, "restrictByObject", "package").as_deref(),
            Some("true")
        );
        // 前缀属性按本地名命中；xmlns 与标签名不误报
        let seg2 = r#"<atcfinding:finding adtcore:uri="/sap/bc/adt/x" xmlns:atcfinding="urn:f" adtfinding:priority="2" xmlns:adtfinding="urn:g"/>"#;
        assert_eq!(
            attr_of(seg2, "finding", "uri").as_deref(),
            Some("/sap/bc/adt/x")
        );
        assert_eq!(attr_of(seg2, "finding", "priority").as_deref(), Some("2"));
        assert_eq!(attr_of(seg2, "finding", "xmlns"), None);
        // 带前缀的 tag 参数保持可用（evaluation 响应形态）
        let seg3 = r#"<qf:r><adtcore:objectReference adtcore:uri="/u/1"/></qf:r>"#;
        assert_eq!(
            attr_of(seg3, "adtcore:objectReference", "adtcore:uri").as_deref(),
            Some("/u/1")
        );
    }

    #[test]
    fn adt_rel_strips_fragment_and_prefix() {
        assert_eq!(
            adt_rel("/sap/bc/adt/quickfixes/evaluation/results/1").unwrap(),
            "quickfixes/evaluation/results/1"
        );
        assert!(adt_rel("/other/path").is_err());
    }

    /// handler 级 read_only 兜底：v1.0.0 时 REST 这条路径在只读
    /// 系统无任何检查（只有 MCP 工具拦了）。能力门先过（mock discovery 含
    /// quickfixes 集合），随后 ensure_writable 403——不向 ADT 发任何写请求。
    #[tokio::test]
    async fn apply_handler_rejects_read_only_system() {
        const DISCOVERY: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<app:service xmlns:app="http://www.w3.org/2007/app" xmlns:atom="http://www.w3.org/2005/Atom">
  <app:workspace>
    <atom:title>ADT</atom:title>
    <app:collection href="/sap/bc/adt/quickfixes/evaluation"><atom:title>QF</atom:title></app:collection>
  </app:workspace>
</app:service>"#;
        let mock = crate::test_support::MockAdt::start(axum::Router::new().route(
            "/sap/bc/adt/discovery",
            axum::routing::get(|| async { crate::test_support::xml(200, DISCOVERY) }),
        ))
        .await;
        let mut handle = crate::systems::SystemHandle::for_test(
            "qf_read_only",
            "nowhere",
            Some(Arc::new(mock.endpoint())),
        );
        handle.read_only = true;
        crate::adt_caps::clear_cache_for_test();
        let cfg = crate::config::AppConfig {
            conn_params: vec![],
            listen_addr: "127.0.0.1:3000".into(),
            pool_size: 1,
            pool_idle_validate: std::time::Duration::from_secs(30),
            api_key: None,
            request_timeout: std::time::Duration::from_secs(5),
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
            systems_file: std::env::temp_dir().join("sap-for-agents-test-systems.toml"),
            gateway_file: std::env::temp_dir().join("sap-for-agents-test-gateway.toml"),
            setup_enabled: true,
            setup_force: false,
            open_browser: false,
            lang: "EN".into(),
        };
        let state: crate::runtime::SharedState =
            Arc::new(crate::systems::build_registry(vec![], &cfg));
        let body = axum::Json(
            serde_json::from_value::<ApplyBody>(serde_json::json!({
                "type": "class",
                "name": "ZCL_X",
                "line": 1,
                "column": 0,
                "proposal_uri": "/sap/bc/adt/quickfixes/evaluation/results/1"
            }))
            .unwrap(),
        );

        let err = apply_handler(AxumState(state), Sap(Arc::new(handle)), body)
            .await
            .expect_err("read_only 系统应用 quickfix 必须 403");
        assert_eq!((err.status, err.key.as_str()), (403, "READ_ONLY"));
        // 只有能力探测（discovery）到过 mock——没有任何提案 / 写请求
        let sequence = mock.sequence();
        assert!(
            sequence.iter().all(|s| s.contains("discovery")),
            "只读系统不应继续往下打 ADT：{sequence:?}"
        );
        crate::adt_caps::clear_cache_for_test();
    }
}
