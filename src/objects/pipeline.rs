//! ABAP 对象写入编排：**锁 → 写源码 → 解锁 → 激活** 在一次网关请求内完成。
//!
//! 这是 ADT 写入的正确形态（vsp / abapfs 双重实证）：ADT 的编辑锁绑定
//! ABAP 会话（`sap-contextid`），跨 HTTP 请求持锁必然失效——所以 lockHandle
//! 绝不暴露给调用方，编排端点内部串行完成全部步骤。
//!
//! 对象类型与资源（ADT URL 模式，vsp 真机校准）：
//! - 程序/报表：`programs/programs/{名}`
//! - 类：`oo/classes/{名}`
//! - 函数模块：`functions/groups/{组}/fmodules/{FM}`（组名经 RFC 搜索反解）
//!
//! 关键语义（移植自 vsp 的实测结论，含其踩过的坑）：
//! - `MODIFICATION_SUPPORT=NoModification` 不等于只读——本地/$TMP 对象就返回
//!   它且带有效锁柄；真正不可写的是「无 LOCK_HANDLE」；
//! - **先解锁再激活**，否则对象自身的 ENQUEUE 会以 403 拒绝激活；
//! - 激活失败是 **HTTP 200 + 消息清单**（E/A/X 型消息 = 失败；W/I 常见于
//!   成功激活），逻辑失败不升为传输错误；
//! - 消息的真实行号在 href 片段 `#start=行,列` 里，`line` 属性不可靠；
//! - 锁冲突（EU510「他人正在编辑」）返回 ADT 异常文档而非锁结果。

//! # 写管线：编排会话 / 锁 / 激活 / 语法检查 / 写编排 / 删除 / FM 规范化 / replace_string
//!
//! 本文件由 objects 域拆分生成（v1.0.0 工程化整理）——内容原样搬移。

use crate::adt::{AdtEndpoint, AdtRawResponse};

use crate::error::RfcError;

use super::*;

// 编排会话（锁→写→解锁 期间的专用 stateful 会话）
// ========================================================================

/// 有状态编排的会话：专用 CSRF token（与持有锁的 ABAP 会话同源）+ cookie jar。
/// ADT 的编辑锁存在 ABAP 会话（roll area）里，靠 `sap-contextid` 关联——
/// 每一步都要带 `X-sap-adt-sessiontype: stateful` 并回传上一步响应的
/// set-cookie，否则 PUT 报 423 InvalidLockHandle；token 与会话不同源则被
/// ICF 以「Service cannot be reached」拒绝。
pub(crate) struct WriteSession {
    pub(crate) token: String,
    pub(crate) pairs: Vec<(String, String)>,
}

impl WriteSession {
    /// 建立专用 stateful 会话（GET + Fetch + stateful）。
    pub(crate) async fn establish(adt: &AdtEndpoint, base: &str) -> Result<Self, RfcError> {
        let (token, cookies) = adt.establish_stateful(base).await?;
        Ok(Self {
            token,
            pairs: cookies,
        })
    }
    /// 吸收响应 set-cookie（同名覆盖）。
    pub(crate) fn absorb(&mut self, resp: &AdtRawResponse) {
        for (n, v) in &resp.cookies {
            match self.pairs.iter_mut().find(|(en, _)| en == n) {
                Some(p) => p.1 = v.clone(),
                None => self.pairs.push((n.clone(), v.clone())),
            }
        }
    }
    /// 拼 Cookie 头；为空时返回 None（回落到共享缓存会话）。
    pub(crate) fn cookie_header(&self) -> Option<String> {
        if self.pairs.is_empty() {
            return None;
        }
        Some(
            self.pairs
                .iter()
                .map(|(n, v)| format!("{}={}", n, v))
                .collect::<Vec<_>>()
                .join("; "),
        )
    }
}

/// 有状态请求头（stateful 会话标记）。
pub(crate) const STATEFUL: &[(&str, &str)] = &[("X-sap-adt-sessiontype", "stateful")];

// ========================================================================
// 锁
// ========================================================================

#[derive(Debug, Default)]
/// 锁结果。corruser/corrtext/is_local 目前仅诊断用途（保留解析完整性）。
#[allow(dead_code)]
pub struct LockInfo {
    pub lock_handle: String,
    pub corrnr: String,
    pub corruser: String,
    pub corrtext: String,
    pub is_local: bool,
    pub modification_support: String,
}

/// 解析 ADT 异常文档（锁冲突 EU510 / 权限等），产出 SAP 自己的说法。
pub(crate) fn adt_exception_error(body: &str, action: &str) -> RfcError {
    let elems = walk_xml(body);
    let id = elems
        .iter()
        .find(|e| e.name == "type")
        .and_then(|e| e.attr("id"))
        .unwrap_or("")
        .to_string();
    let message = elems
        .iter()
        .find(|e| e.name == "message" && !e.text.is_empty())
        .map(|e| e.text.clone())
        .unwrap_or_else(|| "SAP 返回了 ADT 异常文档".into());
    // EU510 是锁冲突（他人/他 会话正在编辑）→ 409；其余按 400 系语义给 409/403
    let (status, key) = if id.contains("EU510") {
        (409u16, "OBJECT_LOCKED".to_string())
    } else if message.contains("authorization") || message.contains("Authorization") {
        (403, "ADT_AUTH".to_string())
    } else {
        (409, format!("ADT_{}", id))
    };
    RfcError {
        code: -1,
        status,
        message: format!("{}: {}{}", action, message, {
            if id.is_empty() {
                String::new()
            } else {
                format!(" ({})", id)
            }
        }),
        key,
    }
}

/// 解析锁结果（asx:abap values DATA）。
pub(crate) fn parse_lock_result(body: &str) -> Result<LockInfo, RfcError> {
    if body.contains("exc:exception") {
        return Err(adt_exception_error(body, "锁定对象失败"));
    }
    let elems = walk_xml(body);
    let get = |tag: &str| -> String {
        elems
            .iter()
            .find(|e| e.name == tag && e.parent_is("DATA"))
            .map(|e| e.text.trim().to_string())
            .unwrap_or_default()
    };
    Ok(LockInfo {
        lock_handle: get("LOCK_HANDLE"),
        corrnr: get("CORRNR"),
        corruser: get("CORRUSER"),
        corrtext: get("CORRTEXT"),
        is_local: get("IS_LOCAL") == "X",
        modification_support: get("MODIFICATION_SUPPORT"),
    })
}

/// 取编辑锁（专用 stateful 会话内）。无 LOCK_HANDLE 才是真正不可写——
/// NoModification 对本地对象是常态。
pub(crate) async fn lock_object(
    adt: &AdtEndpoint,
    base: &str,
    sess: &mut WriteSession,
) -> Result<LockInfo, RfcError> {
    // 锁参数降级链（ED1/752 include 资源实证）：标准 MODIFY+stateful 在
    // include 上报 400 accessMode 转换失败 → 依次试 EXCLUSIVE、无 accessMode
    let mut resp = None;
    for (query, hdrs) in [
        (
            &[("_action", "LOCK"), ("accessMode", "MODIFY")][..],
            STATEFUL,
        ),
        (
            &[("_action", "LOCK"), ("accessMode", "EXCLUSIVE")][..],
            STATEFUL,
        ),
        (&[("_action", "LOCK")][..], STATEFUL),
        (
            &[("_action", "LOCK"), ("accessMode", "MODIFY")][..],
            &[][..],
        ),
    ] {
        let r = adt
            .request_raw(
                axum::http::Method::POST,
                base,
                query,
                None,
                None,
                "application/vnd.sap.as+xml;charset=UTF-8;dataname=com.sap.adt.lock.result",
                hdrs,
                sess.cookie_header().as_deref(),
                Some(sess.token.as_str()),
            )
            .await?;
        sess.absorb(&r);
        if r.status == 200
            || !(r.status == 400 && String::from_utf8_lossy(&r.body).contains("accessMode"))
        {
            resp = Some(r);
            break;
        }
        tracing::warn!(status = r.status, "ADT 锁定 accessMode 组合失败，降级重试");
    }
    let resp = resp.ok_or_else(|| RfcError {
        code: -1,
        status: 502,
        message: "ADT 锁定全部参数组合失败".into(),
        key: "ADT_LOCK_FAILED".into(),
    })?;
    // 降级链内每轮已 absorb 过选中响应，这里无需重复
    if resp.status != 200 {
        let body = String::from_utf8_lossy(&resp.body).to_string();
        // 失败响应体带 SAP 的一手原因（会话限额/授权/服务状态），必须落日志——
        // 只给调用方一个 502 会把真实原因埋掉
        tracing::warn!(
            status = resp.status,
            base = %base,
            body = %truncate(&body, 1200),
            "ADT 锁定失败原始响应"
        );
        if body.contains("exc:exception") {
            return Err(adt_exception_error(&body, "锁定对象失败"));
        }
        return Err(RfcError {
            code: -1,
            status: 502,
            message: format!(
                "锁定对象失败（ADT 返回 {}）: {}",
                resp.status,
                truncate(&body, 200)
            ),
            key: "ADT_LOCK_FAILED".into(),
        });
    }
    let body = String::from_utf8_lossy(&resp.body).to_string();
    let lock = parse_lock_result(&body)?;
    if lock.lock_handle.is_empty() {
        return Err(RfcError {
            code: -1,
            status: 409,
            message: format!(
                "对象不可经 ADT 修改（锁结果无 LOCK_HANDLE，modificationSupport={}）。\
                 常见原因：只读系统、缺开发权限、对象在 BTP 客户命名空间之外",
                lock.modification_support
            ),
            key: "OBJECT_NOT_MODIFIABLE".into(),
        });
    }
    Ok(lock)
}

/// 释放编辑锁（尽力而为：失败只记警告，不阻断后续激活）。
pub(crate) async fn unlock_object(
    adt: &AdtEndpoint,
    base: &str,
    lock_handle: &str,
    sess: &mut WriteSession,
) -> Result<(), String> {
    let resp = adt
        .request_raw(
            axum::http::Method::POST,
            base,
            &[("_action", "UNLOCK"), ("lockHandle", lock_handle)],
            None,
            None,
            "*/*",
            STATEFUL,
            sess.cookie_header().as_deref(),
            Some(sess.token.as_str()),
        )
        .await
        .map_err(|e| e.message)?;
    sess.absorb(&resp);
    if (200..300).contains(&resp.status) {
        Ok(())
    } else {
        Err(format!("解锁失败（ADT 返回 {}）", resp.status))
    }
}

/// 结束 stateful 会话（服务器侧释放 ABAP 会话；尽力而为）。
pub(crate) async fn drop_session(adt: &AdtEndpoint, base: &str, sess: &WriteSession) {
    let _ = adt
        .request_raw(
            axum::http::Method::GET,
            base,
            &[],
            None,
            None,
            "*/*",
            &[("X-sap-adt-sessiontype", "stateless")],
            sess.cookie_header().as_deref(),
            None,
        )
        .await;
}

// ========================================================================
// 激活
// ========================================================================

#[derive(Debug, serde::Serialize)]
pub struct ActivationMessage {
    pub severity: String,
    pub line: u32,
    pub text: String,
}

#[derive(Debug, serde::Serialize)]
pub struct ActivationOutcome {
    pub success: bool,
    pub activation_executed: bool,
    pub messages: Vec<ActivationMessage>,
    /// 仍处于未激活状态的关联对象（URI）
    pub inactive: Vec<String>,
    /// 失败时的「问题行」摘要（"Line N: 文本" 形态，首个即主因）
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub problems: Vec<String>,
}

/// 解析激活结果。**HTTP 200 不等于激活成功**——拒绝在消息清单里：
/// E/A/X 型消息或 activationExecuted="false"。
pub(crate) fn parse_activation_result(body: &str) -> ActivationOutcome {
    let mut out = ActivationOutcome {
        success: true,
        activation_executed: true,
        messages: Vec::new(),
        inactive: Vec::new(),
        problems: Vec::new(),
    };
    if body.trim().is_empty() {
        return out; // 空 body = 成功
    }
    let elems = walk_xml(body);

    if let Some(props) = elems.iter().find(|e| e.name == "properties") {
        out.activation_executed = props.attr("activationExecuted") != Some("false");
    }
    // 消息：msg 元素，其 shortText 的文本可能拆成多个 <txt>。
    // 归属按文档顺序：一个 shortText 属于它之前最近的那个 msg。
    let msg_idx: Vec<usize> = elems
        .iter()
        .enumerate()
        .filter(|(_, e)| e.name == "msg")
        .map(|(i, _)| i)
        .collect();
    for (n, &mi) in msg_idx.iter().enumerate() {
        let msg = &elems[mi];
        let next = msg_idx.get(n + 1).copied().unwrap_or(usize::MAX);
        let mut text = String::new();
        for (_, e) in elems
            .iter()
            .enumerate()
            .skip(mi + 1)
            .take_while(|(i, _)| *i < next)
        {
            if e.name == "shortText" || e.name == "txt" {
                if !text.is_empty() {
                    text.push(' ');
                }
                text.push_str(&e.text);
            }
        }
        let severity = msg.attr("type").unwrap_or("").to_string();
        let href = msg.attr("href").unwrap_or("").to_string();
        // 行号：href 片段优先，line 属性兜底（生成类报表里 line 恒为 1）
        let line = {
            let frag = uri_fragment_line(&href);
            if frag > 0 {
                frag
            } else {
                msg.attr("line").and_then(|l| l.parse().ok()).unwrap_or(0)
            }
        };
        out.messages.push(ActivationMessage {
            severity,
            line,
            text: text.trim().to_string(),
        });
    }
    // 未激活对象：object > ref 的 uri
    for r in elems
        .iter()
        .filter(|e| e.name == "ref" && e.parent_is("object"))
    {
        if let Some(uri) = r.attr("uri") {
            out.inactive.push(uri.to_string());
        }
    }

    let has_error = out
        .messages
        .iter()
        .any(|m| m.severity.contains('E') || m.severity.contains('A') || m.severity.contains('X'));
    // activationExecuted="false" 有两种含义（A4H 实证）：
    // ① 空转——同源 PUT 不产生未激活版本，激活无事可做（对象本就活跃）→ 成功；
    // ② 被取消/拒绝——此时清单里必带消息（如 "Activation was cancelled"）→ 失败。
    // 判据：executed=false 且清单完全无消息 = 空转成功；有消息仍按原规则判。
    out.success = !has_error && (out.activation_executed || out.messages.is_empty());

    if !out.success {
        // 问题行：E/A/X 优先；一个都没有时连警告一起报（SAP 会用 W 说"已取消"）
        let mut msgs: Vec<&ActivationMessage> = out
            .messages
            .iter()
            .filter(|m| {
                m.severity.contains('E') || m.severity.contains('A') || m.severity.contains('X')
            })
            .collect();
        if msgs.is_empty() {
            msgs = out.messages.iter().collect();
        }
        out.problems = msgs
            .iter()
            .map(|m| {
                let text = if m.text.is_empty() {
                    "(SAP 未给出文本)"
                } else {
                    &m.text
                };
                if m.line > 0 {
                    format!("Line {}: {}", m.line, text)
                } else {
                    text.to_string()
                }
            })
            .collect();
        if out.problems.is_empty() {
            out.problems
                .push("激活被拒绝且 SAP 未说明原因；对象仍处于未激活状态".into());
        }
    }
    out
}

/// XML 属性转义。
pub(crate) fn xml_attr_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// 激活对象（先解锁后激活是 SAP 要求，见模块注释）。
/// pub(crate)：导入编排（import.rs 两阶段激活的第二阶段）复用同一通道。
pub(crate) async fn activate_object(
    adt: &AdtEndpoint,
    base: &str,
    name: &str,
) -> Result<ActivationOutcome, RfcError> {
    activate_objects_multi(adt, &[(base.to_string(), name.to_string())]).await
}

/// 一次 ADT activation 请求批量激活多个对象（`<adtcore:objectReferences>` 携带多项）。
/// 适用于交叉引用对象（如 INTF + CLAS、CDS + BDEF）先 `activate:false` 落盘再一次性激活。
pub(crate) async fn activate_objects_multi(
    adt: &AdtEndpoint,
    targets: &[(String, String)],
) -> Result<ActivationOutcome, RfcError> {
    let refs: String = targets
        .iter()
        .map(|(base, name)| {
            format!(
                "<adtcore:objectReference adtcore:uri=\"{}\" adtcore:name=\"{}\"/>",
                xml_attr_escape(&format!("/sap/bc/adt/{}", base)),
                xml_attr_escape(name)
            )
        })
        .collect();
    let body = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
<adtcore:objectReferences xmlns:adtcore=\"http://www.sap.com/adt/core\">\
{refs}\
</adtcore:objectReferences>"
    );
    let resp = adt
        .request_raw(
            axum::http::Method::POST,
            "activation",
            &[("method", "activate"), ("preauditRequested", "true")],
            Some(body.as_bytes()),
            Some("application/xml"),
            "*/*",
            &[], // 激活无会话要求（解锁后执行）
            None,
            None,
        )
        .await?;
    if !(200..300).contains(&resp.status) {
        let body_text = String::from_utf8_lossy(&resp.body).to_string();
        if body_text.contains("exc:exception") {
            return Err(adt_exception_error(&body_text, "激活请求失败"));
        }
        return Err(RfcError {
            code: -1,
            status: 502,
            message: format!(
                "激活请求失败（ADT 返回 {}）: {}",
                resp.status,
                truncate(&body_text, 300)
            ),
            key: "ADT_ACTIVATE_FAILED".into(),
        });
    }
    Ok(parse_activation_result(&String::from_utf8_lossy(
        &resp.body,
    )))
}

/// GET /sap/bc/adt/activation/inactiveobjects —— 全量未激活对象清单。
/// 与激活响应**内嵌**的 inactive 清单互补：假成功时（SAP 返回 200 无消息，
/// 对象却仍 inactive——vsp 在 append 结构上实证）内嵌清单根本不会出现，
/// 只有这份全量清单能识破。vsp 端点同款（pkg/adt/devtools.go GetInactiveObjects）。
pub(crate) async fn fetch_inactive_object_uris(adt: &AdtEndpoint) -> Result<Vec<String>, RfcError> {
    let resp = adt
        .request_raw(
            axum::http::Method::GET,
            "activation/inactiveobjects",
            &[],
            None,
            None,
            "application/vnd.sap.adt.inactivectsobjects.v1+xml, application/xml;q=0.8",
            &[],
            None,
            None,
        )
        .await?;
    if !(200..300).contains(&resp.status) {
        let body = String::from_utf8_lossy(&resp.body);
        return Err(RfcError {
            code: -1,
            status: 502,
            message: format!(
                "读取未激活清单失败（ADT 返回 {}）: {}",
                resp.status,
                truncate(&body, 200)
            ),
            key: "INACTIVE_LIST_UNAVAILABLE".into(),
        });
    }
    Ok(parse_inactive_object_uris(&String::from_utf8_lossy(
        &resp.body,
    )))
}

/// 解析 inactiveobjects 清单：`entry > object > ref@uri`。transport 槽里的
/// ref 不算——那是「对象挂在哪个传输请求下」，不是「对象未激活」。
pub(crate) fn parse_inactive_object_uris(body: &str) -> Vec<String> {
    walk_xml(body)
        .iter()
        .filter(|e| e.name == "ref" && e.parent_is("object"))
        .filter_map(|r| r.attr("uri").map(str::to_string))
        .collect()
}

/// inactive 清单 URI 与对象 base 的比对：两侧剥掉 /sap/bc/adt 前缀与尾斜杠
/// 后不区分大小写（vsp objectInactive 同款归一）。
pub(crate) fn inactive_uri_matches(base: &str, uri: &str) -> bool {
    fn norm(s: &str) -> String {
        let s = s.trim();
        let s = s.strip_prefix("/sap/bc/adt/").unwrap_or(s);
        s.trim_end_matches('/').to_lowercase()
    }
    !base.trim().is_empty() && !uri.trim().is_empty() && norm(uri) == norm(base)
}

/// inactive 清单富条目（sweep 用）：激活 URI + 对象类型/名 + 最后修改用户。
#[derive(Debug, Clone)]
pub(crate) struct InactiveEntry {
    pub uri: String,
    pub name: String,
    pub typ: String,
    pub user: String,
}

/// 解析 inactiveobjects 清单的富条目：`entry > object[@user] > ref@uri,name,type`。
/// 空 `<ioc:object/>`（占位条目）跳过；transport 槽不算（同 parse_inactive_object_uris）。
fn parse_inactive_entries(body: &str) -> Vec<InactiveEntry> {
    let mut out = Vec::new();
    let mut cur_user: Option<String> = None;
    for e in walk_xml(body) {
        if e.name == "object" && e.parent_is("entry") {
            cur_user = e.attr("user").map(str::to_string);
        }
        if e.name == "ref" && e.parent_is("object") {
            if let (Some(uri), Some(name)) = (e.attr("uri"), e.attr("name")) {
                if uri.trim().is_empty() || name.trim().is_empty() {
                    continue;
                }
                out.push(InactiveEntry {
                    uri: uri.to_string(),
                    name: name.to_string(),
                    typ: e.attr("type").unwrap_or("").to_string(),
                    user: cur_user.clone().unwrap_or_default(),
                });
            }
        }
    }
    out
}

/// 激活核账（M2 激活根治）：激活 POST 200 + 声称成功 ≠ 已激活——SAP 静默
/// 跳过或混合分块静默取消时内嵌消息为空而对象仍在 inactive 清单（vsp 在
/// append 结构上实证）。金标：**`activated.success=true ⟺ 不在 inactive
/// 清单`**。全类型统一：命中 → 单对象激活重试一次（不带混合块，绕开静默
/// 取消）→ 复核 → 仍在列 → 改判失败 + 问题行；重试后清单读不到 → 状态
/// 未知按失败处理（可见缺口，不撒谎）；首次清单读不到 → 警告降级保留
/// 声称值（老版本无该端点，不误伤）。
pub(crate) async fn verified_activation(
    adt: &AdtEndpoint,
    base: &str,
    name: &str,
    warnings: &mut Vec<String>,
) -> Result<ActivationOutcome, RfcError> {
    let mut out = activate_object(adt, base, name).await?;
    if !out.success {
        return Ok(out);
    }
    match fetch_inactive_object_uris(adt).await {
        Ok(uris) => {
            if uris.iter().any(|u| inactive_uri_matches(base, u)) {
                let retry = activate_object(adt, base, name).await?;
                match fetch_inactive_object_uris(adt).await {
                    Ok(uris2) => {
                        if uris2.iter().any(|u| inactive_uri_matches(base, u)) {
                            out.success = false;
                            out.messages.extend(retry.messages);
                            out.problems.push(format!(
                                "SAP 报告激活成功，但 {name} 仍在未激活清单                                 （单对象重试后复核仍未通过——静默取消实锤）"
                            ));
                        } else {
                            out.messages.push(ActivationMessage {
                                severity: "S".into(),
                                line: 0,
                                text: "激活首次静默未生效，单对象重试后 inactive 清单核账通过"
                                    .into(),
                            });
                        }
                    }
                    Err(e) => {
                        out.success = false;
                        out.messages.extend(retry.messages);
                        out.problems.push(format!(
                            "单对象重试后无法复核（未激活清单读取失败: {}）——                             激活状态未知，请用 GET /api/objects/{name}/meta 核查",
                            e.message
                        ));
                    }
                }
            }
        }
        Err(e) => {
            warnings.push(format!(
                "未激活清单核对失败（保留激活声称值）: {}",
                e.message
            ));
        }
    }
    Ok(out)
}

/// 会话尾清扫（M2 sweep 端点核心）：列 inactive 清单 → 过滤（默认只取
/// `ioc:user` 等于网关登录用户的条目——绝不动别人写了一半的对象；`all`
/// 为显式授权全量）→ 逐个 [`verified_activation`]（含静默取消单对象重试
/// 与复核）→ 逐项报告。会话结束前一条命令清干净自己的残留。
pub(crate) async fn sweep_activation(
    adt: &AdtEndpoint,
    mine_only: bool,
    sweep_all: bool,
    limit: usize,
    explicit: &[(crate::objects::ObjectType, String)],
) -> Result<serde_json::Value, RfcError> {
    let gw_user = adt.user().to_uppercase();
    // 显式点名优先（"激活我刚写的这几个"）：类型+名 → base_rel，不走清单
    let mut selected: Vec<InactiveEntry> = explicit
        .iter()
        .map(|(ot, name)| {
            let n = name.trim().to_uppercase();
            InactiveEntry {
                uri: format!("/sap/bc/adt/{}", ot.base_rel(&n, "")),
                name: n,
                typ: ot.adt_type_id().to_string(),
                user: String::new(),
            }
        })
        .collect();
    let mut selected_total = selected.len() as u32;
    if selected.is_empty() {
        let entries = fetch_inactive_entries(adt).await?;
        let matching: Vec<InactiveEntry> = entries
            .iter()
            .filter(|e| sweep_all || !mine_only || e.user.to_uppercase() == gw_user)
            .cloned()
            .collect();
        selected_total = matching.len() as u32;
        selected = matching.into_iter().take(limit).collect();
    }

    let mut warnings: Vec<String> = Vec::new();
    let mut results: Vec<serde_json::Value> = Vec::new();
    for e in &selected {
        let base = e
            .uri
            .trim()
            .strip_prefix("/sap/bc/adt/")
            .unwrap_or(&e.uri)
            .trim_end_matches('/')
            .to_string();
        let out = verified_activation(adt, &base, &e.name, &mut warnings).await;
        let (ok, problems, retried) = match out {
            Ok(o) => (
                o.success,
                o.problems,
                o.messages
                    .iter()
                    .any(|m| m.text.contains("单对象重试后 inactive 清单核账通过")),
            ),
            Err(err) => (false, vec![err.message], false),
        };
        results.push(serde_json::json!({
            "name": e.name,
            "type": e.typ,
            "user": e.user,
            "uri": e.uri,
            "activated": ok,
            "retried": retried,
            "problems": problems,
        }));
    }
    let activated = results
        .iter()
        .filter(|r| r["activated"].as_bool().unwrap_or(false))
        .count();
    let failed = results.len() - activated;
    Ok(serde_json::json!({
        "format": "sap-for-agents-activate-sweep/1",
        "scanned": selected_total,
        "selected_total": selected_total,
        "processed": results.len(),
        "activated": activated,
        "failed": failed,
        "more_pending": selected_total as usize > results.len(),
        "results": results,
        "warnings": warnings,
    }))
}

/// 富条目 GET（fetch_inactive_object_uris 的同源兄弟——同一响应两种投影）。
async fn fetch_inactive_entries(adt: &AdtEndpoint) -> Result<Vec<InactiveEntry>, RfcError> {
    let resp = adt
        .request_raw(
            axum::http::Method::GET,
            "activation/inactiveobjects",
            &[],
            None,
            None,
            "application/vnd.sap.adt.inactivectsobjects.v1+xml, application/xml;q=0.8",
            &[],
            None,
            None,
        )
        .await?;
    if !(200..300).contains(&resp.status) {
        let body_text = String::from_utf8_lossy(&resp.body).to_string();
        if body_text.contains("exc:exception") {
            return Err(adt_exception_error(&body_text, "未激活清单读取失败"));
        }
        return Err(RfcError {
            code: -1,
            status: 502,
            message: format!(
                "未激活清单读取失败（ADT 返回 {}）: {}",
                resp.status,
                truncate(&body_text, 200)
            ),
            key: "ADT_INACTIVE_LIST_FAILED".into(),
        });
    }
    Ok(parse_inactive_entries(&String::from_utf8_lossy(&resp.body)))
}

// ========================================================================
// 语法检查（不写库：源码 base64 内嵌提交）
// ========================================================================

#[derive(Debug, serde::Serialize)]
pub struct SyntaxIssue {
    pub severity: String,
    pub line: u32,
    pub offset: u32,
    pub text: String,
}

/// 对任意源码做语法检查（当前库内容不受影响）。走 ADT checkruns。
pub async fn syntax_check(
    adt: &AdtEndpoint,
    base: &str,
    source: &str,
) -> Result<Vec<SyntaxIssue>, RfcError> {
    use base64::Engine;
    let encoded = base64::engine::general_purpose::STANDARD.encode(source);
    // checkObject 用对象 URL（不带 /source/main，防超长 URI）；
    // artifact 指到源码位置（类 include 例外，本端点不涉及）
    let body = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
<chkrun:checkObjectList xmlns:chkrun=\"http://www.sap.com/adt/checkrun\" xmlns:adtcore=\"http://www.sap.com/adt/core\">\
<chkrun:checkObject adtcore:uri=\"{}\" chkrun:version=\"active\">\
<chkrun:artifacts>\
<chkrun:artifact chkrun:contentType=\"text/plain; charset=utf-8\" chkrun:uri=\"{}\">\
<chkrun:content>{}</chkrun:content>\
</chkrun:artifact>\
</chkrun:artifacts>\
</chkrun:checkObject>\
</chkrun:checkObjectList>",
        xml_attr_escape(&format!("/sap/bc/adt/{}", base)),
        xml_attr_escape(&format!("/sap/bc/adt/{}/source/main", base)),
        encoded
    );
    let resp = adt
        .request_raw(
            axum::http::Method::POST,
            "checkruns",
            &[("reporters", "abapCheckRun")],
            Some(body.as_bytes()),
            Some("application/*"),
            // vsp 实测注记：S/4 对所有厂商 content type 答 406、ERP 全部 200，
            // 唯一两边都接受的是 */*——这里不是偷懒而是可移植选择
            "*/*",
            &[], // 语法检查无状态
            None,
            None,
        )
        .await?;
    if !(200..300).contains(&resp.status) {
        return Err(RfcError {
            code: -1,
            status: 502,
            message: format!("语法检查失败（ADT 返回 {}）", resp.status),
            key: "ADT_SYNTAX_CHECK_FAILED".into(),
        });
    }
    Ok(parse_syntax_result(&String::from_utf8_lossy(&resp.body)))
}

pub(crate) fn parse_syntax_result(body: &str) -> Vec<SyntaxIssue> {
    let elems = walk_xml(body);
    elems
        .iter()
        .filter(|e| e.name == "checkMessage")
        .map(|m| {
            let uri = m.attr("uri").unwrap_or("");
            SyntaxIssue {
                severity: m.attr("type").unwrap_or("").to_string(),
                line: uri_fragment_line(uri),
                offset: uri_fragment_col(uri),
                text: m.attr("shortText").unwrap_or("").to_string(),
            }
        })
        .collect()
}

// ========================================================================
// 写入编排
// ========================================================================

#[derive(Debug, serde::Serialize)]
pub struct WriteOutcome {
    #[serde(rename = "type")]
    pub obj_type: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    pub source_url: String,
    pub written: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transport_used: Option<String>,
    /// 是否已把函数模块设为 remote-enabled（rfc_enabled:true 时出现）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rfc_enabled: Option<bool>,
    /// 函数描述后补结果（func 写入传 description 时出现：true = 元数据 PUT
    /// 成功；false = 失败，warnings 里带原因）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description_set: Option<bool>,
    /// 注册表自动登记的 alias（remote-enabled 函数写入成功后出现；
    /// 登记失败不出现，只在 warnings 里说明）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub registered_alias: Option<String>,
    pub activated: Option<ActivationOutcome>,
    /// 编排过程中的非致命警告（如解锁失败——锁会随会话过期，但应可见）
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

// ========================================================================
// 对象删除（DELETE {base}?lockHandle；删除会消耗锁柄，无需解锁）
// ========================================================================

#[derive(Debug, serde::Serialize)]
pub struct DeleteOutcome {
    #[serde(rename = "type")]
    pub obj_type: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    pub deleted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transport_used: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// 删除对象：锁 → DELETE → 弃会话。删除成功即消耗锁柄（vsp 实证：不再 UNLOCK）；
/// DELETE 失败则尽力解锁，避免孤儿锁。
pub async fn delete_object(
    sys: &std::sync::Arc<crate::systems::SystemHandle>,
    obj_type: ObjectType,
    name: &str,
    group: &str,
    transport: Option<&str>,
) -> Result<DeleteOutcome, RfcError> {
    // 策略护栏（v1.0.0 P4.12）：删除也要过包/传输白名单
    crate::policy::ensure_transport_allowed(sys, transport)?;
    crate::policy::ensure_object_write_allowed(sys, &obj_type, name, group).await?;
    let adt = sys.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
    let base = obj_type.base_rel(name, group);
    let mut warnings = Vec::new();
    // 表/结构（blue 对象）与 MSAG 删除不需要编辑锁：无状态 DELETE 即可（A4H 816 真机实证 200）
    if obj_type.is_blue_ddic() || matches!(obj_type, ObjectType::Msag) {
        let transport_used = transport
            .map(str::to_string)
            .filter(|t| !t.trim().is_empty());
        let query: Vec<(&str, &str)> = match transport_used.as_deref() {
            Some(t) => vec![("corrNr", t)],
            None => vec![],
        };
        let resp = adt
            .request_raw(
                axum::http::Method::DELETE,
                &base,
                &query,
                None,
                None,
                "*/*",
                &[],
                None,
                None,
            )
            .await
            .map_err(|e| RfcError {
                code: -1,
                status: 502,
                message: format!("删除失败: {}", e.message),
                key: "ADT_DELETE_FAILED".into(),
            })?;
        if !(200..300).contains(&resp.status) {
            let body = String::from_utf8_lossy(&resp.body).to_string();
            if body.contains("exc:exception") {
                return Err(adt_exception_error(&body, "删除对象失败"));
            }
            return Err(RfcError {
                code: -1,
                status: 502,
                message: format!(
                    "删除对象失败（ADT 返回 {}）: {}",
                    resp.status,
                    truncate(&body, 300)
                ),
                key: "ADT_DELETE_FAILED".into(),
            });
        }
        // 删除成功后清 TYPE_CACHE（结构定义没了，字段缓存不能留幽灵条目）
        let cleared = sys.meta.invalidate_type(name.trim());
        if cleared {
            tracing::debug!(r#type = %name.trim(), "删除后清除 TYPE_CACHE 条目");
        }
        return Ok(DeleteOutcome {
            obj_type: obj_type.api_name().to_string(),
            name: name.trim().to_uppercase(),
            group: None,
            deleted: true,
            transport_used,
            warnings,
        });
    }
    let mut sess = WriteSession::establish(adt, &base).await?;
    let lock = lock_object(adt, &base, &mut sess).await?;
    let transport_used = transport
        .map(str::to_string)
        .filter(|t| !t.trim().is_empty())
        .or_else(|| {
            let c = lock.corrnr.trim();
            (!c.is_empty()).then(|| c.to_string())
        });

    let mut query: Vec<(&str, &str)> = vec![("lockHandle", lock.lock_handle.as_str())];
    if let Some(t) = transport_used.as_deref() {
        query.push(("corrNr", t));
    }
    let resp = match adt
        .request_raw(
            axum::http::Method::DELETE,
            &base,
            &query,
            None,
            None,
            "*/*",
            STATEFUL,
            sess.cookie_header().as_deref(),
            Some(sess.token.as_str()),
        )
        .await
    {
        Ok(r) => r,
        Err(e) => {
            if let Err(w) = unlock_object(adt, &base, &lock.lock_handle, &mut sess).await {
                warnings.push(w);
            }
            drop_session(adt, &base, &sess).await;
            return Err(RfcError {
                code: -1,
                status: 502,
                message: format!("删除失败: {}", e.message),
                key: "ADT_DELETE_FAILED".into(),
            });
        }
    };
    sess.absorb(&resp);
    if !(200..300).contains(&resp.status) {
        // 删除失败：释放锁（对象还在，锁不该留）
        if let Err(w) = unlock_object(adt, &base, &lock.lock_handle, &mut sess).await {
            warnings.push(w);
        }
        drop_session(adt, &base, &sess).await;
        let body = String::from_utf8_lossy(&resp.body);
        if body.contains("exc:exception") {
            return Err(adt_exception_error(&body, "删除对象失败"));
        }
        return Err(RfcError {
            code: -1,
            status: 502,
            message: format!(
                "删除对象失败（ADT 返回 {}）: {}",
                resp.status,
                truncate(&body, 300)
            ),
            key: "ADT_DELETE_FAILED".into(),
        });
    }
    // 成功：DELETE 已消耗锁柄，直接结束会话
    drop_session(adt, &base, &sess).await;
    // 写后失效：函数删除即清 FUNC_CACHE（防幽灵元数据）+ 点名移除 SDK 描述符
    // 缓存条目（随后的同名重建的新签名才不会撞上旧编组视图）
    if obj_type == ObjectType::Function {
        let cleared = sys.meta.invalidate_function(name.trim());
        if cleared {
            tracing::debug!(func = %name.trim(), "删除后清除 FUNC_CACHE 条目");
        }
        if let Some(sysid) = sys.sysid() {
            let removed = crate::connection::drop_sdk_function_desc(&sysid, name.trim());
            tracing::debug!(func = %name.trim(), removed, "删除后移除 SDK 描述符缓存条目");
        }
    }
    // 注册表钩子：函数删除成功 → 墓碑化（保留条目留档；失败只记警告）
    if obj_type == ObjectType::Function {
        if let Err(e) = crate::registry::tombstone_func(name.trim(), &sys.name) {
            warnings.push(format!("注册表墓碑化失败（不影响删除）: {}", e.message));
        }
    }
    Ok(DeleteOutcome {
        obj_type: obj_type.api_name().to_string(),
        name: name.trim().to_uppercase(),
        group: obj_type.needs_group().then(|| group.to_uppercase()),
        deleted: true,
        transport_used,
        warnings,
    })
}

pub(crate) fn truncate(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s.to_string(),
    }
}

// ========================================================================
// FM 源码 SEDI 规范化（经典注释块签名 → FUNCTION 语句内联）
// ========================================================================

/// 函数模块签名段关键字（SEDI 认可的顺序）。
const FM_SIG_SECTIONS: [&str; 6] = [
    "IMPORTING",
    "EXPORTING",
    "CHANGING",
    "TABLES",
    "RAISING",
    "EXCEPTIONS",
];

/// 把函数模块源码规范化为 SEDI（源码编辑器）形态。
///
/// 背景（A4H 7.5x 真机实证）：新版 ADT 写路径**拒绝**经典参数注释块
/// （400 "Parameter comment blocks are not allowed"），签名必须内联在
/// FUNCTION 语句里：`FUNCTION f IMPORTING VALUE(x) TYPE t EXPORTING ... .`。
/// 而 RFC 读路径（RPY_FUNCTIONMODULE_READ）返回的恰是经典形态——Agent
/// 读回再写就必然炸。本函数把两种历史形态转换为内联形态：
///
/// 1. `FUNCTION f.` + `*" IMPORTING ...` 注释块（RFC 读回形态）；
/// 2. `FUNCTION f.` + 独立 `IMPORTING ... .` 语句（手写疏漏形态）；
/// 3. 已内联 → 原样返回。
pub fn normalize_function_source(source: &str) -> String {
    let lines: Vec<&str> = source
        .split('\n')
        .map(|l| l.trim_end_matches('\r'))
        .collect();
    // 找 FUNCTION 语句起始行
    let Some(func_idx) = lines.iter().position(|l| {
        let t = l.trim_start();
        // 字节比较而非 &t[..9] 切片：对每一行求值，`* ` + 中文注释行的
        // 第 9 字节会落在多字节字符中间（`*`1+空格1+3N 布局）——切片 panic。
        // ASCII 前缀判定用字节比较语义等价（`FUNCTION ` 全 ASCII）且无 panic 面。
        t.as_bytes()
            .get(..9)
            .is_some_and(|b| b.eq_ignore_ascii_case(b"FUNCTION "))
    }) else {
        return source.to_string();
    };

    // 判定 FUNCTION 语句是否已带内联签名：语句内的段关键字出现在句点终结符之前
    let mut stmt_end: Option<usize> = None; // 终结行索引（含句点）
    let mut inline_sig = false;
    let mut depth = 0usize; // 括号深度（VALUE(x) 里的内容不算终结）
    'scan: for (i, line) in lines.iter().enumerate().skip(func_idx) {
        let bytes = line.as_bytes();
        let mut j = 0;
        while j < bytes.len() {
            match bytes[j] {
                b'(' => depth += 1,
                b')' => depth = depth.saturating_sub(1),
                b'.' if depth == 0
                    && (j + 1 >= bytes.len() || bytes[j + 1].is_ascii_whitespace()) =>
                {
                    stmt_end = Some(i);
                    break 'scan;
                }
                _ => {}
            }
            j += 1;
        }
        // 行内是否含段关键字（同一语句延续中）
        let mut word = String::new();
        for &b in bytes {
            if b.is_ascii_alphabetic() {
                word.push(b.to_ascii_uppercase() as char);
            } else {
                if FM_SIG_SECTIONS.contains(&word.as_str()) {
                    inline_sig = true;
                }
                word.clear();
            }
        }
        if FM_SIG_SECTIONS.contains(&word.as_str()) {
            inline_sig = true;
        }
    }
    let Some(end) = stmt_end else {
        return source.to_string(); // 找不到 FUNCTION 语句终结，无法安全处理
    };
    if inline_sig {
        return source.to_string(); // 已内联
    }

    // `FUNCTION f.` 之后收集参数定义：注释块（*" 前缀）或独立签名语句
    let mut sections: Vec<(String, Vec<String>)> = Vec::new();
    let consume_until: usize; // body 起始行（两个分支都会赋值）
    let after: Vec<&str> = lines[end + 1..].to_vec();
    let is_sig_kw = |w: &str| FM_SIG_SECTIONS.iter().any(|k| w.eq_ignore_ascii_case(k));

    // 形态 1：*" 注释块
    let comment_lines: Vec<&str> = after
        .iter()
        .take_while(|l| {
            let t = l.trim_start();
            t.starts_with("*\"") || t.is_empty()
        })
        .cloned()
        .collect();
    if comment_lines.iter().any(|l| {
        let t = l.trim_start().trim_start_matches("*\"").trim();
        // 块里出现段关键字才视为参数注释块（排除纯分隔线/标题）
        t.split_whitespace().next().map(is_sig_kw).unwrap_or(false)
    }) {
        for l in &comment_lines {
            let t = l.trim_start().trim_start_matches("*\"").trim();
            if t.is_empty() {
                continue;
            }
            let first = t.split_whitespace().next().unwrap_or("");
            if is_sig_kw(first) {
                sections.push((first.to_ascii_uppercase(), Vec::new()));
            } else if !sections.is_empty() {
                // 段内条目；跳过 "----- 分隔线与 "*"*"Local Interface: 标题
                if t.starts_with('"') || t.starts_with('-') || t.starts_with('*') {
                    continue;
                }
                sections.last_mut().unwrap().1.push(t.to_string());
            }
        }
        consume_until = end + 1 + comment_lines.len();
    } else {
        // 形态 2：独立签名语句（IMPORTING/... 行起始，句点行终止）
        let mut sig_end: Option<usize> = None;
        let mut started = false;
        for (i, l) in after.iter().enumerate() {
            let t = l.trim();
            if t.is_empty() {
                continue;
            }
            let first = t.split_whitespace().next().unwrap_or("");
            if !started {
                if is_sig_kw(first) {
                    started = true;
                } else {
                    break; // FUNCTION 行后直接是 body：无签名，无需转换
                }
            }
            if is_sig_kw(first) {
                // 段关键字行；同行剩余 token 是首个条目（IMPORTING VALUE(x) TYPE t 形态）
                let rest = t
                    .trim_end_matches('.')
                    .split_whitespace()
                    .skip(1)
                    .collect::<Vec<_>>()
                    .join(" ");
                sections.push((first.to_ascii_uppercase(), Vec::new()));
                if !rest.is_empty() {
                    sections.last_mut().unwrap().1.push(rest);
                }
            } else if let Some(sec) = sections.last_mut() {
                sec.1.push(t.trim_end_matches('.').to_string());
            }
            if t.ends_with('.') {
                sig_end = Some(i);
                break;
            }
        }
        if let Some(se) = sig_end {
            consume_until = end + 1 + se + 1;
        } else {
            return source.to_string(); // 形态不完整：原样返回，让 SAP 的报错说话
        }
    }

    if sections.is_empty() {
        return source.to_string();
    }

    // 重建：FUNCTION 语句（无句点结尾的名字行）+ 段缩进块，末段以句点收尾
    let func_line = lines[func_idx]
        .trim()
        .trim_end_matches('.')
        .trim_end()
        .to_string();
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    out.extend(lines[..func_idx].iter().map(|s| s.to_string()));
    out.push(func_line);
    for (kw, entries) in &sections {
        out.push(format!("  {}", kw));
        for e in entries {
            out.push(format!("    {}", e));
        }
    }
    // 末段句点：追加到最后一个条目行尾（或段关键字行尾——空段）
    if let Some(last) = out.last_mut() {
        last.push('.');
    } else {
        return source.to_string();
    }
    // body：空一行后接剩余行
    let rest = &lines[consume_until.min(lines.len())..];
    if rest.iter().any(|l| !l.trim().is_empty()) {
        out.push(String::new());
        out.extend(rest.iter().map(|s| s.to_string()));
    }
    let mut result = out.join("\n");
    // 去掉 body 前导多余空行（保留一个分隔）
    while result.contains("\n\n\n\n") {
        result = result.replace("\n\n\n\n", "\n\n\n");
    }
    result
}

// ========================================================================
// replace_string（AI 编辑形态，算法照 abapfs mcpReplaceStringTool）
// ========================================================================

/// 在源码中做**唯一匹配**的查找替换。
/// 规则（abapfs 验证过的 AI 编辑契约）：
/// - `old` 为空：仅当当前源码完全为空时允许（新建对象的首写）；
/// - `old == new`：拒绝（无变化）；
/// - 0 处匹配：先做 EOL 归一化（\r\n→\n）重试，仍无 → 报错并提示先读源码；
/// - 多处匹配：报错并要求附带更多上下文行；
/// - 恰好 1 处：替换。
pub fn find_and_replace(content: &str, old: &str, new: &str) -> Result<String, String> {
    if old.is_empty() {
        if content.is_empty() {
            return Ok(new.to_string());
        }
        return Err(
            "old_string 仅允许在当前源码完全为空时为空；对象已有内容，必须给出要替换的精确文本"
                .into(),
        );
    }
    if old == new {
        return Err("old_string 与 new_string 相同，不会有任何变化".into());
    }
    let count = content.matches(old).count();
    if count == 1 {
        return Ok(content.replacen(old, new, 1));
    }
    if count > 1 {
        return Err(format!(
            "old_string 命中 {} 处，必须恰好 1 处；请附带更多上下文行使其唯一",
            count
        ));
    }
    // ===== 精确匹配 0 命中的兜底阶梯（每级都保持「恰好 1 处」约束）=====
    // 统一到 LF 空间做（源码 LF、调用方 CRLF 是最常见失配原因；写回按原文风格还原）
    let crlf = content.contains("\r\n");
    let norm_content = content.replace("\r\n", "\n");
    let norm_old_full = old.replace("\r\n", "\n");
    let norm_new = new.replace("\r\n", "\n");
    let apply = |hit_old: &str| -> Option<String> {
        // 命中数在归一化内容上复核，唯一才替换
        let n = norm_content.matches(hit_old).count();
        if n == 1 {
            Some(norm_content.replacen(hit_old, &norm_new, 1))
        } else {
            None
        }
    };
    // 阶梯 1：EOL 归一化后的精确匹配
    if let Some(updated) = apply(&norm_old_full) {
        return Ok(if crlf {
            restored_crlf(&updated)
        } else {
            updated
        });
    }
    // 阶梯 2：末尾 \n 修剪（锚点是最后一行时，调用方常多带一个换行）
    let old_trim = norm_old_full.trim_end_matches('\n');
    if !old_trim.is_empty() && old_trim != norm_old_full {
        if let Some(updated) = apply(old_trim) {
            return Ok(if crlf {
                restored_crlf(&updated)
            } else {
                updated
            });
        }
    }
    // 阶梯 3：大小写不敏感唯一匹配——Agent 按大写化视图做锚点、SAP 存的却是
    // 原文（或反之）的漂移陷阱（实测：RPY 读回会大写化、ADT 写路径读原文）。
    // 仅当 lower 后字节长度不变（ASCII 系源码）才启用，避免 Unicode 变长错位。
    let lc_content = norm_content.to_lowercase();
    if lc_content.len() == norm_content.len() {
        for cand in [old_trim, norm_old_full.as_str()] {
            if cand.is_empty() {
                continue;
            }
            let lc_old = cand.to_lowercase();
            if lc_old.len() != cand.len() {
                continue; // 变长字符防御：无法按字节定位，跳过
            }
            let n = lc_content.matches(&lc_old).count();
            if n == 1 {
                let idx = lc_content.find(&lc_old).unwrap();
                let mut updated = String::with_capacity(norm_content.len());
                updated.push_str(&norm_content[..idx]);
                updated.push_str(&norm_new);
                updated.push_str(&norm_content[idx + lc_old.len()..]);
                return Ok(if crlf {
                    restored_crlf(&updated)
                } else {
                    updated
                });
            }
            if n > 1 {
                return Err(format!(
                    "old_string（大小写不敏感）命中 {} 处，必须恰好 1 处；请附带更多上下文行使其唯一",
                    n
                ));
            }
        }
    }

    Err("找不到 old_string；已尝试精确/CRLF 归一/末行换行修剪/大小写不敏感唯一匹配。请先 GET 当前源码，按原文精确匹配（含缩进与空格）".into())
}

/// 把归一化后的纯 LF 文本还原为 CRLF 风格（原文是 CRLF 时）。
/// 输入已经不含 \r\n 对，每个 \n 都是裸换行。
fn restored_crlf(s: &str) -> String {
    s.replace('\n', "\r\n")
}

/// 读对象当前源码（ADT 通道，写路径的权威状态）。
pub async fn read_current_source(
    adt: &AdtEndpoint,
    obj_type: ObjectType,
    name: &str,
    group: &str,
) -> Result<String, RfcError> {
    let rel = obj_type.source_rel(name, group);
    let lines = adt.get_text_lines(&rel).await?;
    Ok(lines.join("\n"))
}

/// 比较两份源码在忽略换行符（`\r\n` vs `\n`）与末尾多余空行后是否等价。
pub fn sources_equivalent(a: &str, b: &str) -> bool {
    let norm = |s: &str| s.replace("\r\n", "\n").trim_end_matches('\n').to_string();
    norm(a) == norm(b)
}

/// 为 `force_regen: true` 注入（或更新）一行无语义注释标记，迫使 SAP 重新生成 load。
pub fn inject_regen_marker(source: &str, obj_type: ObjectType) -> String {
    let prefix = match obj_type {
        ObjectType::CdsView
        | ObjectType::Dcl
        | ObjectType::Bdef
        | ObjectType::Srvd
        | ObjectType::Table
        | ObjectType::Structure => "// regenerated by sap-for-agents ",
        _ => "*& regenerated by sap-for-agents ",
    };
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut lines: Vec<&str> = source.lines().collect();
    if lines.last().is_some_and(|l| l.starts_with(prefix)) {
        lines.pop();
    }
    let marker = format!("{prefix}{ts}");
    if lines.is_empty() {
        marker
    } else {
        format!("{}\n{}", lines.join("\n"), marker)
    }
}

/// 写后回读 `?version=active` 源码，验证活动版本是否与刚写入的源码一致（P0-2）。
pub async fn verify_active_source(
    adt: &AdtEndpoint,
    obj_type: ObjectType,
    name: &str,
    group: &str,
    expected_source: &str,
) -> serde_json::Value {
    let rel = format!("{}?version=active", obj_type.source_rel(name, group));
    match adt.get_text_lines(&rel).await {
        Ok(lines) => {
            let active = lines.join("\n");
            let matches = sources_equivalent(&active, expected_source);
            serde_json::json!({
                "checked": true,
                "active_source_matches": matches,
            })
        }
        Err(e) => serde_json::json!({
            "checked": false,
            "active_source_matches": false,
            "error": e.message,
        }),
    }
}
