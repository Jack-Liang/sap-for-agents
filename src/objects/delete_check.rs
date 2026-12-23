//! 删除前检查（v1.0.0 P1.5；对标 abap-adt-mcp deletionCheck）。
//!
//! `POST /api/objects/delete-check` —— Eclipse 删除对话框背后的同一个 ADT
//! 调用（`POST /sap/bc/adt/deletion/check`）：**只读**地回答「这个对象能不能
//! 删、为什么不能」——非空包、传输锁、引用关系。`DELETE /api/objects/...`
//! 之前的预检步骤。
//!
//! 契约（abap-adt-mcp `deletionCheck.ts` 逐字核对）：
//! - 请求：`<del:checkRequest xmlns:del="http://www.sap.com/adt/deletion"
//!   xmlns:adtcore="http://www.sap.com/adt/core">` + 每对象一个
//!   `<del:object adtcore:uri="{uri}"/>`；Content-Type
//!   `application/vnd.sap.adt.deletion.check.request.v1+xml`，Accept `*/*`。
//! - 响应：宽松解析 `<del:object ...>`（自闭合或带 body）→ 属性全收 +
//!   `<del:trkorr>` → locking_transport + shortText/text/message/longText
//!   文本去重 → messages（上游注明"只见过文档化的样例"，解析需宽容）。
//!
//! 能力门：`deletion_check` 集合（老版本可能缺席 → P0 干净降级）。

use crate::adt_caps::require_cap;
use crate::error::RfcError;
use crate::objects::ObjectType;
use crate::systems::Sap;
use axum::extract::State as AxumState;
use serde::Deserialize;

pub fn router() -> axum::Router<crate::runtime::SharedState> {
    axum::Router::new().route(
        "/api/objects/delete-check",
        axum::routing::post(delete_check_handler),
    )
}

#[derive(Deserialize)]
pub struct DeleteCheckBody {
    /// 待检查对象（≤50——批量检查一次往 SAP 塞太多没有意义）
    pub objects: Vec<DeleteCheckObject>,
}

#[derive(Deserialize)]
pub struct DeleteCheckObject {
    #[serde(rename = "type")]
    obj_type: String,
    name: String,
    /// func 的组名提示
    #[serde(default)]
    group: Option<String>,
}

pub(crate) async fn delete_check_handler(
    AxumState(_state): AxumState<crate::runtime::SharedState>,
    sap: Sap,
    body: axum::Json<DeleteCheckBody>,
) -> Result<axum::Json<serde_json::Value>, RfcError> {
    require_cap(&sap, "deletion_check").await?;
    if body.objects.is_empty() {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: "objects 为空——至少给一个 {type,name}".into(),
            key: "DELETE_CHECK_EMPTY".into(),
        });
    }
    if body.objects.len() > 50 {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: format!("objects 超过上限 50（收到 {}）", body.objects.len()),
            key: "DELETE_CHECK_TOO_MANY".into(),
        });
    }

    // 逐对象解析类型 + 拼 ADT URI（func 反解组名）
    let mut uris: Vec<String> = Vec::with_capacity(body.objects.len());
    let mut labels: Vec<serde_json::Value> = Vec::with_capacity(body.objects.len());
    for o in &body.objects {
        let obj_type = ObjectType::parse(&o.obj_type).ok_or_else(|| RfcError {
            code: -1,
            status: 400,
            message: format!("未知对象类型 \"{}\"", o.obj_type),
            key: "OBJECT_TYPE_INVALID".into(),
        })?;
        let name = o.name.trim().to_uppercase();
        if name.is_empty() || name.len() > 60 {
            return Err(RfcError {
                code: -1,
                status: 400,
                message: format!("对象名为空/超长: {:?}", o.name),
                key: "OBJECT_NAME_INVALID".into(),
            });
        }
        let group = crate::server_objects::resolve_group_if_needed(
            &sap.arc(),
            obj_type,
            &name,
            o.group.clone(),
        )
        .await?;
        uris.push(format!(
            "/sap/bc/adt/{}",
            obj_type.base_rel(&name.to_lowercase(), &group)
        ));
        labels.push(serde_json::json!({
            "type": obj_type.api_name(),
            "name": name,
            "group": (!group.is_empty()).then(|| group.to_uppercase()),
            "uri": uris.last().unwrap(),
        }));
    }

    // 构造 del:checkRequest（URI 属性转义）
    let esc = |s: &str| {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
            .replace('\'', "&apos;")
    };
    let mut xml = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
<del:checkRequest xmlns:del=\"http://www.sap.com/adt/deletion\" \
xmlns:adtcore=\"http://www.sap.com/adt/core\">",
    );
    for u in &uris {
        xml.push_str(&format!("<del:object adtcore:uri=\"{}\"/>", esc(u)));
    }
    xml.push_str("</del:checkRequest>");

    let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
    let resp = adt
        .request_raw(
            axum::http::Method::POST,
            "deletion/check",
            &[],
            Some(xml.as_bytes()),
            Some("application/vnd.sap.adt.deletion.check.request.v1+xml"),
            "*/*",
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
            "删除前检查失败",
        ));
    }

    // 宽松解析（上游"只见过文档化样例"——属性全收 + 已知字段点名）
    let results = parse_deletion_check(&text, &uris, &labels);
    let deletable = results
        .iter()
        .all(|r| r.get("deletable").and_then(|v| v.as_bool()).unwrap_or(true));
    Ok(axum::Json(serde_json::json!({
        "count": results.len(),
        "all_deletable": deletable,
        "results": results,
        "note": "deletable=false 时看 locking_transport（传输锁）与 messages（引用/非空包等）;\
                 本端点只读，真正的删除走 DELETE /api/objects/{type}/{name}",
    })))
}

/// 解析 del:object 条目（属性 + trkorr + 消息文本去重）。
/// 原始扫描而非内段切分——属性在开标签上（`<del:object adtcore:uri=...>`），
/// 且自闭合形态（`<del:object .../>`）无内段。
pub(crate) fn parse_deletion_check(
    xml: &str,
    uris: &[String],
    labels: &[serde_json::Value],
) -> Vec<serde_json::Value> {
    let decode = crate::quickfix::decode_entities;
    let mut out = Vec::new();
    let mut rest = xml;
    loop {
        // 找下一个 del:object / object 开标签
        let pos = ["<del:object", "<object"]
            .iter()
            .filter_map(|m| rest.find(m))
            .min();
        let Some(pos) = pos else { break };
        let after = &rest[pos..];
        let Some(gt_rel) = after.find('>') else { break };
        let open_tag = &after[..=gt_rel];
        let self_closing = open_tag.trim_end().ends_with("/>");
        let (inner, consumed) = if self_closing {
            (String::new(), gt_rel + 1)
        } else {
            let close = ["</del:object>", "</object>"]
                .iter()
                .filter_map(|m| after[gt_rel + 1..].find(m).map(|b| (m, b)))
                .min_by_key(|(_, b)| *b);
            match close {
                Some((m, b)) => (
                    after[gt_rel + 1..gt_rel + 1 + b].to_string(),
                    gt_rel + 1 + b + m.len(),
                ),
                None => break,
            }
        };
        rest = &after[consumed..];

        let idx = out.len();
        let mut entry = serde_json::Map::new();
        if let Some(label) = labels.get(idx) {
            entry.insert("object".into(), label.clone());
        }
        // 开标签属性全收（跳过 xmlns 声明）
        for (k, v) in extract_attrs(open_tag) {
            if k.starts_with("xmlns") {
                continue;
            }
            entry.insert(k, serde_json::Value::String(decode(&v)));
        }
        entry.insert(
            "uri".into(),
            serde_json::Value::String(uris.get(idx).cloned().unwrap_or_default()),
        );
        // 锁定传输（del:trkorr 优先，兼容无前缀）
        let trkorr = ["del:trkorr", "trkorr"]
            .iter()
            .find_map(|t| split_first_inner(&inner, t));
        let trkorr_decoded = trkorr.map(|s| decode(s.trim()));
        entry.insert(
            "locking_transport".into(),
            serde_json::Value::String(trkorr_decoded.clone().unwrap_or_default()),
        );
        entry.insert(
            "deletable".into(),
            serde_json::Value::Bool(trkorr_decoded.as_deref().unwrap_or("").is_empty()),
        );
        // 消息文本（shortText/text/message/longText，去重保序）
        let mut messages: Vec<String> = Vec::new();
        for tag in [
            "del:shortText",
            "del:text",
            "del:message",
            "del:longText",
            "shortText",
            "text",
            "message",
            "longText",
        ] {
            for raw in crate::quickfix::split_elements(&inner, tag) {
                let t = decode(raw.trim());
                if !t.is_empty() && !messages.contains(&t) {
                    messages.push(t);
                }
            }
        }
        entry.insert("messages".into(), serde_json::json!(messages));
        out.push(serde_json::Value::Object(entry));
    }
    out
}

/// 开标签上的全部属性（attr="value"）。
fn extract_attrs(open_tag: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut rest = open_tag;
    while let Some(eq) = rest.find("=\"") {
        // 属性名 = eq 之前最近的空白分隔 token
        let before = &rest[..eq];
        let name = before
            .rsplit(|c: char| c.is_whitespace())
            .next()
            .unwrap_or("")
            .trim_start_matches('<')
            .to_string();
        let after_quote = &rest[eq + 3..];
        match after_quote.find('"') {
            Some(end) => {
                if !name.is_empty() {
                    out.push((name, after_quote[..end].to_string()));
                }
                rest = &after_quote[end..];
            }
            None => break,
        }
    }
    out
}

/// 首个 `<tag...>text</tag>` 的文本（内段扫描）。
fn split_first_inner(seg: &str, tag: &str) -> Option<String> {
    crate::quickfix::split_elements(seg, tag).into_iter().next()
}

// ========================================================================
// 测试
// ========================================================================

#[cfg(test)]
mod tests {
    use super::*;

    /// 属性全收需要开标签——split_elements 只回内段，所以解析走「整个文档 +
    /// 手工对齐开标签」的路径；这里验证完整的解析行为。
    const RESP_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<del:checkResults xmlns:del="http://www.sap.com/adt/deletion" xmlns:adtcore="http://www.sap.com/adt/core">
  <del:object adtcore:uri="/sap/bc/adt/packages/zdemo" adtcore:type="DEVC/K" adtcore:name="ZDEMO" del:deletable="false">
    <del:trkorr>A4HK900123</del:trkorr>
    <del:message>Package is not empty</del:message>
  </del:object>
  <del:object adtcore:uri="/sap/bc/adt/oo/classes/zcl_dead" adtcore:type="CLAS/OC" adtcore:name="ZCL_DEAD" del:deletable="true"/>
</del:checkResults>"#;

    #[test]
    fn parses_objects_with_lock_and_messages() {
        let uris = vec![
            "/sap/bc/adt/packages/zdemo".to_string(),
            "/sap/bc/adt/oo/classes/zcl_dead".to_string(),
        ];
        let labels = vec![
            serde_json::json!({"type": "package", "name": "ZDEMO"}),
            serde_json::json!({"type": "class", "name": "ZCL_DEAD"}),
        ];
        let results = parse_deletion_check(RESP_XML, &uris, &labels);
        assert_eq!(results.len(), 2);
        // 条目 1：锁定传输 → deletable=false
        assert_eq!(results[0]["object"]["name"], "ZDEMO");
        assert_eq!(results[0]["locking_transport"], "A4HK900123");
        assert_eq!(results[0]["deletable"], false);
        assert_eq!(results[0]["messages"][0], "Package is not empty");
        // 条目 2：自闭合、无锁 → deletable=true
        assert_eq!(results[1]["deletable"], true);
        assert_eq!(results[1]["messages"], serde_json::json!([]));
    }
}
