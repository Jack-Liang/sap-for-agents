//! 传输统一 diff（v1.0.0 P1.3；对标 abap-adt-mcp 的 transportUnifiedDiff）。
//!
//! `GET /api/cts/requests/{number}/diff?max_objects=20&context=3` —— 传输评审
//! 场景：把请求里每个**可 diff 的源码对象**与「该传输之前的版本」做统一 diff，
//! 产出 go/no-go 评审材料。
//!
//! 契约与编排（abap-adt-mcp TransportHandlers.ts 逐字研究）——**纯客户端组合**：
//! 1. 传输对象清单：`GET cts/transportrequests/{n}`（复用 cts.rs 解析）；
//! 2. LIMU→主对象映射：CINC（父类名 30 字符定宽 + CCDEF/CCIMP/CCAU/CCMAC →
//!    class includes definitions/implementations/testclasses/macros）、
//!    METH/CLSD/CPUB/CPRO/CPRI/CLSI → class 主源码、REPS → include、
//!    REPO → program、FUNC → 函数模块（组名从搜索 URI 反解）；
//!    MESS/MSAD/DDIC/屏幕等不可 diff → skipped 带原因（消息和 DDIC 无源码
//!    版本通道——上游同款跳过）；
//! 3. 对象 URI：ADT quickSearch 精确名匹配（base_rel 派生的集合前缀消歧）；
//! 4. 版本基线：对象元数据 `relations/versions` 链接 → 版本 feed（含 link
//!    href）→ **title/link 含该传输号的最后一个版本为 to，其前一个为 from**
//!    （找不到 → 次新 vs 最新并标注 fallback）；
//! 5. 双侧源码 + `similar` unified diff。
//!
//! 同一 include 的多个 LIMU part 折叠为一个 diff（上游同款去重）。

use crate::error::RfcError;
use crate::objects::ObjectType;
use crate::systems::Sap;
use axum::extract::State as AxumState;
use serde::Deserialize;
use similar::TextDiff;
use std::collections::BTreeSet;

// ========================================================================
// 路由
// ========================================================================

pub fn router() -> axum::Router<crate::runtime::SharedState> {
    axum::Router::new().route(
        "/api/cts/requests/{number}/diff",
        axum::routing::get(transport_diff_handler),
    )
}

#[derive(Deserialize)]
pub struct DiffQuery {
    #[serde(default)]
    max_objects: Option<usize>,
    /// unified diff 上下文行数（默认 3）
    #[serde(default)]
    context: Option<usize>,
}

// ========================================================================
// R3TR/LIMU → diff 目标映射
// ========================================================================

/// 一个待 diff 目标（解析产物）。
#[derive(Debug, Clone)]
pub(crate) struct DiffTarget {
    pub obj_type: ObjectType,
    pub name: String,
    /// func 的组名（从搜索 URI 反解）；其余空
    pub group: String,
    /// class include 变体（CINC 映射）；其余空
    pub include: Option<&'static str>,
    /// 折叠去重键（同一 include 的多个 part 合一）
    pub dedupe_key: String,
}

/// 不可 diff 的 LIMU/R3TR 类型 → 跳过原因（上游：MESS/MSAD 与 DDIC 跳过）。
fn map_transport_object(pgmid: &str, typ: &str, name: &str) -> Result<DiffTarget, String> {
    let upper_name = name.trim().to_uppercase();
    match (pgmid, typ) {
        // —— R3TR 可 diff 类型 ——
        ("R3TR", "CLAS") => Ok(direct(ObjectType::Class, upper_name)),
        ("R3TR", "PROG") => Ok(direct(ObjectType::Program, upper_name)),
        ("R3TR", "INTF") => Ok(direct(ObjectType::Interface, upper_name)),
        ("R3TR", "FUGR") => Ok(direct(ObjectType::FunctionGroup, upper_name)),
        ("R3TR", "DDLS") => Ok(direct(ObjectType::CdsView, upper_name)),
        ("R3TR", "BDEF") => Ok(direct(ObjectType::Bdef, upper_name)),
        ("R3TR", "DCLS") => Ok(direct(ObjectType::Dcl, upper_name)),
        ("R3TR", "SRVD") => Ok(direct(ObjectType::Srvd, upper_name)),
        ("R3TR", "DDLX") => Err("DDLX（元数据扩展）暂不支持源码 diff".into()),

        // —— LIMU 类部件 → 父类 ——
        ("LIMU", "CINC") => {
            // 经典命名：父类名定宽 30（'='/' ' 填充）+ 部位码
            let raw = upper_name.as_str();
            if raw.len() < 31 {
                return Err(format!("CINC 名称异常（无 30 字符定宽布局）: {raw}"));
            }
            let parent = raw[..30].trim_end_matches(['=', ' ']).to_string();
            let part = raw[30..].trim();
            let include = match part {
                "CCDEF" => "definitions",
                "CCIMP" => "implementations",
                "CCAU" => "testclasses",
                "CCMAC" => "macros",
                other => return Err(format!("未知 CINC 部位码 {other:?}")),
            };
            Ok(DiffTarget {
                obj_type: ObjectType::Class,
                dedupe_key: format!("class:{parent}:{include}"),
                name: parent,
                group: String::new(),
                include: Some(include),
            })
        }
        // 方法/方法属性 → 类主源码（版本通道挂在类上）
        ("LIMU", "METH" | "CLSD" | "CPUB" | "CPRO" | "CPRI" | "CLSI") => {
            // METH 命名 "ZCL_FOO=DO_WORK"（CPUB 等同款）——父类在 '=' 前
            let parent = upper_name
                .split('=')
                .next()
                .unwrap_or(&upper_name)
                .to_string();
            Ok(DiffTarget {
                obj_type: ObjectType::Class,
                dedupe_key: format!("class:{parent}:main"),
                name: parent,
                group: String::new(),
                include: None,
            })
        }
        // 报表/include 部件
        ("LIMU", "REPS") => Ok(DiffTarget {
            dedupe_key: format!("incl:{upper_name}"),
            obj_type: ObjectType::Include,
            name: upper_name.clone(),
            group: String::new(),
            include: None,
        }),
        ("LIMU", "REPO") => Ok(DiffTarget {
            dedupe_key: format!("prog:{upper_name}"),
            obj_type: ObjectType::Program,
            name: upper_name,
            group: String::new(),
            include: None,
        }),
        // 函数模块（组名延后从搜索 URI 反解）
        ("LIMU", "FUNC") => Ok(DiffTarget {
            dedupe_key: format!("func:{upper_name}"),
            obj_type: ObjectType::Function,
            name: upper_name,
            group: String::new(),
            include: None,
        }),
        // 不可 diff：消息/DDIC/屏幕/ GUI 状态等
        ("R3TR", t) | ("LIMU", t)
            if matches!(
                t,
                "MESS"
                    | "MSAD"
                    | "TABL"
                    | "INDX"
                    | "STRU"
                    | "TTYP"
                    | "DOMA"
                    | "DTEL"
                    | "DEVC"
                    | "CUAD"
                    | "DYNP"
                    | "SUSO"
                    | "TOBJ"
                    | "ACGR"
                    | "SPRX"
                    | "WEBI"
                    | "TRAN"
                    | "ENHO"
                    | "ENHS"
                    | "ENHC"
                    | "WDYN"
                    | "STYL"
                    | "SHLP"
                    | "PARA"
            ) =>
        {
            Err(format!("{t}（消息/DDIC/屏幕等）无源码版本通道，不可 diff"))
        }
        _ => Err(format!("pgmid={pgmid:?} type={typ:?} 未知的对象形态")),
    }
}

fn direct(obj_type: ObjectType, name: String) -> DiffTarget {
    let kind = obj_type.api_name();
    DiffTarget {
        obj_type,
        dedupe_key: format!("{kind}:{name}"),
        name,
        group: String::new(),
        include: None,
    }
}

// ========================================================================
// 搜索消歧 + 版本 feed（含 link）解析
// ========================================================================

/// quickSearch 精确名解析 → 对象基础 URL（命中 base_rel 派生前缀的那条）。
/// objectType 过滤交由前缀比对（quickSearch 的 objectType 参数取值跨版本
/// 不稳定，集合前缀是我们的单一事实来源）。FUNC 的组名在此反解写回 `t`。
async fn resolve_object_uri(
    adt: &crate::adt::AdtEndpoint,
    t: &mut DiffTarget,
) -> Result<String, RfcError> {
    let term = format!("{}*", t.name);
    let resp = adt
        .request_raw(
            axum::http::Method::GET,
            "repository/informationsystem/search",
            &[
                ("operation", "quickSearch"),
                ("maxResults", "20"),
                ("query", term.as_str()),
            ],
            None,
            None,
            "*/*",
            &[],
            None,
            None,
        )
        .await?;
    let body = String::from_utf8_lossy(&resp.body).to_string();
    if !(200..300).contains(&resp.status) {
        return Err(crate::explore::adt_err(
            resp.status,
            &body,
            "quickSearch 失败",
        ));
    }
    let expected = format!(
        "/sap/bc/adt/{}",
        t.obj_type.base_rel(&t.name.to_lowercase(), &t.group)
    );
    // func 的组名还不知道：先按名字+/fmodules/ 前缀找到 URI 再反解组名
    let fallback_prefix = format!("/fmodules/{}/", t.name.to_lowercase());
    let mut func_group_hit: Option<(String, String)> = None; // (uri, group)
    for e in crate::objects::walk_xml(&body) {
        if e.name != "objectReference" {
            continue;
        }
        let name_ok = e
            .attr("name")
            .map(|n| n.eq_ignore_ascii_case(&t.name))
            .unwrap_or(false);
        if !name_ok {
            continue;
        }
        let uri = e.attr("uri").unwrap_or("").to_string();
        if uri.is_empty() {
            continue;
        }
        if uri.eq_ignore_ascii_case(&expected) {
            return Ok(uri);
        }
        if t.obj_type == ObjectType::Function && uri.to_lowercase().contains(&fallback_prefix) {
            // /sap/bc/adt/functions/groups/{G}/fmodules/{FM} → 反解 G
            let group = uri
                .split("/functions/groups/")
                .nth(1)
                .and_then(|r| r.split('/').next())
                .unwrap_or("")
                .to_uppercase();
            func_group_hit = Some((uri, group));
        }
    }
    if let Some((_uri, group)) = func_group_hit {
        t.group = group;
        return Ok(format!(
            "/sap/bc/adt/{}",
            t.obj_type.base_rel(&t.name.to_lowercase(), &t.group)
        ));
    }
    Err(RfcError {
        code: -1,
        status: 404,
        message: format!(
            "quickSearch 未找到对象 {}（{}）——可能已被删除或重命名",
            t.name,
            t.obj_type.api_name()
        ),
        key: "DIFF_TARGET_NOT_FOUND".into(),
    })
}

/// 版本 feed 里的一个条目（含 link hrefs——transport 号藏在 title/link 里）。
#[derive(Debug, Clone)]
pub(crate) struct VersionEntryFull {
    pub id: String,
    pub title: String,
    pub updated: String,
    pub content_uri: String,
    pub link_hrefs: Vec<String>,
}

impl VersionEntryFull {
    /// 该版本是否关联某传输号（title 或任一 link href 含号码，大小写不敏感）。
    fn mentions_transport(&self, tr: &str) -> bool {
        let tr = tr.to_ascii_uppercase();
        self.title.to_ascii_uppercase().contains(&tr)
            || self
                .link_hrefs
                .iter()
                .any(|h| h.to_ascii_uppercase().contains(&tr))
    }
}

/// 对象版本 feed 原文抓取（元数据 → relations/versions 链接 → feed XML）。
/// navigate.rs 的版本 diff（P1.4）复用同一通道。
pub(crate) async fn fetch_version_feed(
    adt: &crate::adt::AdtEndpoint,
    t: &DiffTarget,
) -> Result<Vec<VersionEntryFull>, RfcError> {
    let base_rel = t.obj_type.base_rel(&t.name.to_lowercase(), &t.group);
    let meta_resp = adt
        .request_raw(
            axum::http::Method::GET,
            &base_rel,
            &[],
            None,
            None,
            "*/*",
            &[],
            None,
            None,
        )
        .await?;
    let meta_xml = String::from_utf8_lossy(&meta_resp.body).to_string();
    if !(200..300).contains(&meta_resp.status) {
        return Err(crate::explore::adt_err(
            meta_resp.status,
            &meta_xml,
            "读取对象元数据失败",
        ));
    }
    let versions_href =
        crate::navigate::pick_versions_href(&meta_xml, t.include).ok_or_else(|| RfcError {
            code: -1,
            status: 404,
            message: format!(
                "对象 {} 未暴露源码版本历史链接（relations/versions）",
                t.name
            ),
            key: "VERSIONS_NOT_AVAILABLE".into(),
        })?;
    // meta 里的 versions 链接是相对形态（真 A4H：includes/main/versions）——
    // 先对 base_rel 归一化为 /sap/bc/adt/ 全路径再过安全校验（/versions 端点同款）
    let versions_full = crate::navigate::resolve_adt_href(&base_rel, &versions_href)?;
    let rel_with_qs = crate::navigate::adt_rel_from_uri(&versions_full)?;
    let (rel_path, qs) = split_query(&rel_with_qs);
    let qs_refs: Vec<(&str, &str)> = qs.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let feed_resp = adt
        .request_raw(
            axum::http::Method::GET,
            rel_path,
            &qs_refs,
            None,
            None,
            "application/atom+xml;type=feed",
            &[],
            None,
            None,
        )
        .await?;
    let feed = String::from_utf8_lossy(&feed_resp.body).to_string();
    if !(200..300).contains(&feed_resp.status) {
        return Err(crate::explore::adt_err(
            feed_resp.status,
            &feed,
            "获取版本 feed 失败",
        ));
    }
    Ok(parse_versions_with_links(&feed))
}

/// 解析版本 feed（entry: id/title/updated/content@src + link@href）。
pub(crate) fn parse_versions_with_links(xml: &str) -> Vec<VersionEntryFull> {
    let mut out: Vec<VersionEntryFull> = Vec::new();
    let mut cur: Option<VersionEntryFull> = None;
    for e in crate::objects::walk_xml(xml) {
        match e.name.as_str() {
            "entry" => {
                if let Some(prev) = cur.take() {
                    if !prev.id.is_empty() && !prev.content_uri.is_empty() {
                        out.push(prev);
                    }
                }
                cur = Some(VersionEntryFull {
                    id: String::new(),
                    title: String::new(),
                    updated: String::new(),
                    content_uri: String::new(),
                    link_hrefs: Vec::new(),
                });
            }
            "id" if cur.is_some() && e.parent_is("entry") => {
                if let Some(c) = cur.as_mut() {
                    c.id = e.text.clone();
                }
            }
            "title" if cur.is_some() && e.parent_is("entry") => {
                if let Some(c) = cur.as_mut() {
                    c.title = e.text.clone();
                }
            }
            "updated" if cur.is_some() && e.parent_is("entry") => {
                if let Some(c) = cur.as_mut() {
                    c.updated = e.text.clone();
                }
            }
            "content" if cur.is_some() && e.parent_is("entry") => {
                if let Some(c) = cur.as_mut() {
                    c.content_uri = e.attr("src").unwrap_or("").to_string();
                }
            }
            "link" if cur.is_some() && e.parent_is("entry") => {
                if let Some(c) = cur.as_mut() {
                    c.link_hrefs.push(e.attr("href").unwrap_or("").to_string());
                }
            }
            _ => {}
        }
    }
    if let Some(prev) = cur.take() {
        if !prev.id.is_empty() && !prev.content_uri.is_empty() {
            out.push(prev);
        }
    }
    // feed 顺序即最新在前（SAP 契约），updated 兜底排序（缺失按空串沉底）
    out.sort_by(|a, b| b.updated.cmp(&a.updated));
    out
}

// ========================================================================
// 版本条目共用通道（P1.4 版本 diff 复用）
// ========================================================================

/// 组件式入口：取一个对象的版本条目（含 link）。
pub(crate) async fn version_entries_for(
    adt: &crate::adt::AdtEndpoint,
    obj_type: ObjectType,
    name: &str,
    group: &str,
    include: Option<&str>,
) -> Result<Vec<VersionEntryFull>, RfcError> {
    let t = DiffTarget {
        dedupe_key: String::new(),
        obj_type,
        name: name.to_string(),
        group: group.to_string(),
        include: include.and_then(|s| match s {
            "definitions" => Some("definitions"),
            "implementations" => Some("implementations"),
            "testclasses" => Some("testclasses"),
            "macros" => Some("macros"),
            _ => None,
        }),
    };
    fetch_version_feed(adt, &t).await
}

/// 选择器解析：版本 id 精确 → 传输号子串（title/link）→ 数字索引。
pub(crate) fn resolve_version_selector(
    entries: &[VersionEntryFull],
    sel: &str,
) -> Result<VersionEntryFull, RfcError> {
    if let Some(e) = entries.iter().find(|e| e.id == sel) {
        return Ok(e.clone());
    }
    let upper = sel.to_ascii_uppercase();
    if let Some(e) = entries.iter().find(|e| e.mentions_transport(&upper)) {
        return Ok(e.clone());
    }
    if let Ok(i) = sel.parse::<usize>() {
        if i < entries.len() {
            return Ok(entries[i].clone());
        }
    }
    Err(RfcError {
        code: -1,
        status: 404,
        message: format!(
            "版本选择器 {sel:?} 未命中（id/传输号子串/索引皆不匹配；共 {} 条版本）",
            entries.len()
        ),
        key: "VERSION_NOT_FOUND".into(),
    })
}

/// 读一个版本的源码全文（content uri）——pub(crate) 供 navigate 复用。
pub(crate) async fn read_version_source(
    adt: &crate::adt::AdtEndpoint,
    content_uri: &str,
) -> Result<String, RfcError> {
    let rel_with_qs = crate::navigate::adt_rel_from_uri(content_uri)?;
    let (rel_path, qs) = split_query(&rel_with_qs);
    let qs_refs: Vec<(&str, &str)> = qs.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let resp = adt
        .request_raw(
            axum::http::Method::GET,
            rel_path,
            &qs_refs,
            None,
            None,
            "text/plain",
            &[],
            None,
            None,
        )
        .await?;
    let text = String::from_utf8_lossy(&resp.body).to_string();
    if !(200..300).contains(&resp.status) {
        return Err(crate::explore::adt_err(
            resp.status,
            &text,
            "读取版本源码失败",
        ));
    }
    Ok(text.replace("\r\n", "\n"))
}

fn split_query(rel: &str) -> (&str, Vec<(String, String)>) {
    match rel.split_once('?') {
        None => (rel, Vec::new()),
        Some((path, q)) => (
            path,
            q.split('&')
                .filter(|kv| !kv.is_empty())
                .map(|kv| match kv.split_once('=') {
                    Some((k, v)) => (k.to_string(), v.to_string()),
                    None => (kv.to_string(), String::new()),
                })
                .collect(),
        ),
    }
}

// ========================================================================
// GET /api/cts/requests/{number}/diff
// ========================================================================

pub(crate) async fn transport_diff_handler(
    AxumState(_state): AxumState<crate::runtime::SharedState>,
    sap: Sap,
    axum::extract::Path(number): axum::extract::Path<String>,
    axum::extract::Query(q): axum::extract::Query<DiffQuery>,
) -> Result<axum::Json<serde_json::Value>, RfcError> {
    let max_objects = q.max_objects.unwrap_or(20).clamp(1, 100);
    let context = q.context.unwrap_or(3).clamp(0, 20);
    let transport = crate::cts::fetch_transport_for(&sap.arc(), &number).await?;

    let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
    let mut objects: Vec<serde_json::Value> = Vec::new();
    let mut skipped: Vec<serde_json::Value> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut capped = false;

    'entries: for task in &transport.tasks {
        for obj in &task.objects {
            let pgmid = obj["pgmid"].as_str().unwrap_or("").to_string();
            let typ = obj["type"].as_str().unwrap_or("").to_string();
            let name = obj["name"].as_str().unwrap_or("").to_string();
            if name.is_empty() {
                continue;
            }
            let mut target = match map_transport_object(&pgmid, &typ, &name) {
                Ok(t) => t,
                Err(reason) => {
                    skipped.push(serde_json::json!({
                        "pgmid": pgmid, "type": typ, "name": name, "reason": reason,
                    }));
                    continue;
                }
            };
            if !seen.insert(target.dedupe_key.clone()) {
                continue; // 同一 include 的多个 LIMU part 折叠
            }
            if objects.len() >= max_objects {
                capped = true;
                break 'entries;
            }

            // ① 解析对象 URI（FUNC 顺带反解组名）
            if let Err(e) = resolve_object_uri(adt, &mut target).await {
                skipped.push(serde_json::json!({
                    "pgmid": pgmid, "type": typ, "name": name,
                    "reason": format!("对象定位失败: {}", e.message),
                }));
                continue;
            }

            // ② 版本 feed + 基线挑选
            let entries = match fetch_version_feed(adt, &target).await {
                Ok(v) => v,
                Err(e) => {
                    skipped.push(serde_json::json!({
                        "pgmid": pgmid, "type": typ, "name": name,
                        "reason": format!("版本历史不可用: {}", e.message),
                    }));
                    continue;
                }
            };
            let (to, from, fallback) = pick_baseline(&entries, &transport.number);
            let (Some(to), Some(from)) = (to, from) else {
                skipped.push(serde_json::json!({
                    "pgmid": pgmid, "type": typ, "name": name,
                    "reason": "版本历史不足两条，无法构造 diff 基线",
                }));
                continue;
            };

            // ③ 双侧源码 + unified diff（单侧版本读失败 → 记 skipped 继续，
            // 与同文件其余步骤「单对象失败不中断整个 diff」的口径一致——
            // 此前 `?` 会让一个坏版本打断整个传输的审查）
            let (from_src, to_src) = match tokio::join!(
                read_version_source(adt, &from.content_uri),
                read_version_source(adt, &to.content_uri)
            ) {
                (Ok(f), Ok(t)) => (f, t),
                (Err(e), _) | (_, Err(e)) => {
                    skipped.push(serde_json::json!({
                        "pgmid": pgmid, "type": typ, "name": name,
                        "reason": format!("版本源码读取失败: {}", e.message),
                    }));
                    continue;
                }
            };
            let diff = TextDiff::from_lines(&from_src, &to_src);
            let mut added = 0usize;
            let mut removed = 0usize;
            for change in diff.iter_all_changes() {
                match change.tag() {
                    similar::ChangeTag::Insert => added += 1,
                    similar::ChangeTag::Delete => removed += 1,
                    _ => {}
                }
            }
            let patch = diff
                .unified_diff()
                .context_radius(context)
                .header(
                    &format!("a/{}", target.dedupe_key),
                    &format!("b/{}", target.dedupe_key),
                )
                .to_string();

            objects.push(serde_json::json!({
                "pgmid": pgmid,
                "type": typ,
                "name": name,
                "target": {
                    "type": target.obj_type.api_name(),
                    "name": target.name,
                    "include": target.include,
                    "group": if target.group.is_empty() { None } else { Some(target.group.clone()) },
                },
                "from": {"id": from.id, "title": from.title, "updated": from.updated},
                "to": {"id": to.id, "title": to.title, "updated": to.updated},
                "baseline_fallback": fallback,
                "added": added,
                "removed": removed,
                "patch": patch,
            }));
        }
    }

    Ok(axum::Json(serde_json::json!({
        "transport": transport.number,
        "description": transport.description,
        "status": transport.status,
        "released": transport.released,
        "count": objects.len(),
        "objects": objects,
        "skipped": skipped,
        "capped": capped,
        "max_objects": max_objects,
        "note": "diff 为「该传输前的版本 → 传输引入的版本」的评审视图；\
                 baseline_fallback=true 表示版本条目上没有该传输号标记，\
                 退化为「次新 → 最新」。released 传输之后的新改动会叠加显示（上游同语义）。",
    })))
}

/// 基线挑选：title/link 含传输号的**最后一个**版本为 to，其前一个为 from。
/// 找不到 → (entries[0], entries[1], fallback=true)。
fn pick_baseline(
    entries: &[VersionEntryFull],
    transport: &str,
) -> (Option<VersionEntryFull>, Option<VersionEntryFull>, bool) {
    if entries.len() < 2 {
        return (None, None, false);
    }
    if let Some(idx) = entries
        .iter()
        .rposition(|e| !transport.is_empty() && e.mentions_transport(transport))
    {
        if idx + 1 < entries.len() {
            return (
                Some(entries[idx].clone()),
                Some(entries[idx + 1].clone()),
                false,
            );
        }
    }
    (Some(entries[0].clone()), Some(entries[1].clone()), true)
}

// ========================================================================
// 测试
// ========================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_r3tr_diffable_and_skips_undiffable() {
        let t = map_transport_object("R3TR", "CLAS", "ZCL_FOO").unwrap();
        assert_eq!(t.obj_type, ObjectType::Class);
        assert_eq!(t.name, "ZCL_FOO");
        assert!(t.include.is_none());

        assert!(map_transport_object("R3TR", "MESS", "ZMSG").is_err());
        assert!(map_transport_object("R3TR", "TABL", "ZTAB").is_err());
        assert!(map_transport_object("R3TR", "DDLX", "ZX").is_err());
    }

    #[test]
    fn maps_cinc_padded_layout_to_class_includes() {
        // 经典 30 字符定宽：父类 + 空格填充 + 部位码
        let padded = format!("{:<30}CCIMP", "ZCL_LONGER_NAME_X");
        let t = map_transport_object("LIMU", "CINC", &padded).unwrap();
        assert_eq!(t.obj_type, ObjectType::Class);
        assert_eq!(t.name, "ZCL_LONGER_NAME_X");
        assert_eq!(t.include, Some("implementations"));

        let def = map_transport_object("LIMU", "CINC", &format!("{:<30}CCDEF", "ZCL_A")).unwrap();
        assert_eq!(def.include, Some("definitions"));
        let mac = map_transport_object("LIMU", "CINC", &format!("{:<30}CCMAC", "ZCL_A")).unwrap();
        assert_eq!(mac.include, Some("macros"));

        // 同一 part 的重复条目折叠到同一 key（不同 part 不折叠）
        let imp = map_transport_object("LIMU", "CINC", &format!("{:<30}CCIMP", "ZCL_A")).unwrap();
        let def2 = map_transport_object("LIMU", "CINC", &format!("{:<30}CCDEF", "ZCL_A")).unwrap();
        assert_eq!(def.dedupe_key, def2.dedupe_key, "同部位重复条目应折叠");
        assert_ne!(def.dedupe_key, imp.dedupe_key, "不同部位不应折叠");
    }

    #[test]
    fn maps_limu_method_reps_repo_func() {
        let m = map_transport_object("LIMU", "METH", "ZCL_FOO=DO_WORK").unwrap();
        assert_eq!(m.obj_type, ObjectType::Class);
        assert_eq!(m.name, "ZCL_FOO");
        assert_eq!(m.include, None);

        let reps = map_transport_object("LIMU", "REPS", "ZFOO_TOP").unwrap();
        assert_eq!(reps.obj_type, ObjectType::Include);

        let repo = map_transport_object("LIMU", "REPO", "ZFOO").unwrap();
        assert_eq!(repo.obj_type, ObjectType::Program);

        let func = map_transport_object("LIMU", "FUNC", "Z_CALC").unwrap();
        assert_eq!(func.obj_type, ObjectType::Function);
    }

    pub(crate) const FEED_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <entry>
    <id>urn:uuid:v3</id><title>v3 latest</title><updated>2026-12-03T10:00:00Z</updated>
    <content type="text/plain" src="/sap/bc/adt/oo/classes/zcl_demo/source/main?v=3"/>
    <link href="/sap/bc/adt/cts/transportrequests/A4HK900200" type="transportrequests"/>
  </entry>
  <entry>
    <id>urn:uuid:v2</id><title>v2 in transport</title><updated>2026-12-02T10:00:00Z</updated>
    <content type="text/plain" src="/sap/bc/adt/oo/classes/zcl_demo/source/main?v=2"/>
    <link href="/sap/bc/adt/cts/transportrequests/A4HK900100" type="transportrequests"/>
  </entry>
  <entry>
    <id>urn:uuid:v1</id><title>v1 base</title><updated>2026-12-01T10:00:00Z</updated>
    <content type="text/plain" src="/sap/bc/adt/oo/classes/zcl_demo/source/main?v=1"/>
  </entry>
</feed>"#;

    #[test]
    fn parses_versions_with_links_and_sorts_newest_first() {
        let v = parse_versions_with_links(FEED_XML);
        assert_eq!(v.len(), 3);
        assert_eq!(v[0].id, "urn:uuid:v3");
        assert!(v[1].link_hrefs[0].contains("A4HK900100"));
        assert!(v[2].link_hrefs.is_empty());
    }

    #[test]
    fn baseline_prefers_transport_tagged_revision() {
        let v = parse_versions_with_links(FEED_XML);
        let (to, from, fallback) = pick_baseline(&v, "A4HK900100");
        assert!(!fallback);
        assert_eq!(to.unwrap().id, "urn:uuid:v2", "to = 含传输号的版本");
        assert_eq!(from.unwrap().id, "urn:uuid:v1", "from = 它的前一个");
    }

    #[test]
    fn baseline_falls_back_to_two_newest_without_tag() {
        let v = parse_versions_with_links(FEED_XML);
        let (to, from, fallback) = pick_baseline(&v, "A4HK999999");
        assert!(fallback);
        assert_eq!(to.unwrap().id, "urn:uuid:v3");
        assert_eq!(from.unwrap().id, "urn:uuid:v2");
        // 不足两条
        assert!(pick_baseline(&v[..1], "X").0.is_none());
    }

    #[test]
    fn unified_diff_counts_lines() {
        let from = "REPORT zfoo.\nDATA lv_a TYPE i.\nWRITE lv_a.\n";
        let to = "REPORT zfoo.\nDATA lv_a TYPE i.\nDATA lv_b TYPE i.\nWRITE lv_a.\nWRITE lv_b.\n";
        let diff = TextDiff::from_lines(from, to);
        let mut added = 0;
        let mut removed = 0;
        for c in diff.iter_all_changes() {
            match c.tag() {
                similar::ChangeTag::Insert => added += 1,
                similar::ChangeTag::Delete => removed += 1,
                _ => {}
            }
        }
        assert_eq!(added, 2);
        assert_eq!(removed, 0);
        let patch = diff
            .unified_diff()
            .context_radius(3)
            .header("a/zfoo", "b/zfoo")
            .to_string();
        assert!(patch.starts_with("--- a/zfoo"));
        assert!(patch.contains("+++ b/zfoo"));
    }
}

#[cfg(test)]
mod selector_tests {
    use super::tests::FEED_XML;
    use super::*;

    #[test]
    fn selector_resolves_id_transport_and_index() {
        let v = parse_versions_with_links(FEED_XML);
        // id 精确
        assert_eq!(
            resolve_version_selector(&v, "urn:uuid:v2").unwrap().id,
            "urn:uuid:v2"
        );
        // 传输号子串（link href）
        assert_eq!(
            resolve_version_selector(&v, "A4HK900200").unwrap().id,
            "urn:uuid:v3"
        );
        // 数字索引（0=最新）
        assert_eq!(resolve_version_selector(&v, "0").unwrap().id, "urn:uuid:v3");
        // 未命中 → 404
        let err = resolve_version_selector(&v, "NOPE").unwrap_err();
        assert_eq!(err.status, 404);
        assert_eq!(err.key, "VERSION_NOT_FOUND");
    }
}
