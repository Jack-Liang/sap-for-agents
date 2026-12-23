//! ADT 代码补全（v1.0.0 P2.8；对标 abap-adt-mcp codeCompletion/Full/Element）。
//!
//! 三个端点共用同一形状：`POST /sap/bc/adt/abapsource/codecompletion/{op}`
//! ——`uri={源码URL}#start={line},{offset}` fragment 携带位置，**raw source
//! 直接作请求体**（非 XML——abap-adt-api syntax.ts 逐字核对）：
//! - `proposal`：补全提案（+ `signalCompleteness=true`）
//! - `insertion`：指定提案的完整插入（+ `patternKey`）
//! - `elementinfo`：悬停元素信息（Content-Type text/plain）
//!
//! 响应原样透传（正文 + content-type）——提案 XML 的形态跨版本有差异，
//! 不做有损解析，agent 自行读取。

use crate::error::RfcError;
use crate::systems::Sap;
use axum::extract::State as AxumState;
#[allow(unused_imports)]
use axum::response::IntoResponse;
use serde::Deserialize;

pub fn router() -> axum::Router<crate::runtime::SharedState> {
    axum::Router::new().route("/api/abap/complete", axum::routing::post(complete_handler))
}

#[derive(Deserialize)]
pub struct CompleteBody {
    /// 源码 URL（/sap/bc/adt/...；如 /sap/bc/adt/oo/classes/zcl_x/source/main）
    pub uri: String,
    /// 行（1-based）
    pub line: u32,
    /// 列偏移（0-based）
    pub offset: u32,
    /// 源码全文（光标所在状态）
    pub source: String,
    /// proposal(默认) | insertion | elementinfo
    #[serde(default)]
    pub mode: Option<String>,
    /// insertion 模式：提案的 patternKey
    #[serde(default)]
    pub pattern_key: Option<String>,
}

pub(crate) async fn complete_handler(
    AxumState(_state): AxumState<crate::runtime::SharedState>,
    sap: Sap,
    body: axum::Json<CompleteBody>,
) -> Result<axum::Json<serde_json::Value>, RfcError> {
    let mode = body.mode.as_deref().unwrap_or("proposal");
    let op = match mode {
        "proposal" => "proposal",
        "insertion" => "insertion",
        "elementinfo" => "elementinfo",
        other => {
            return Err(RfcError {
                code: -1,
                status: 400,
                message: format!("mode 须为 proposal | insertion | elementinfo（收到 {other:?}）"),
                key: "COMPLETE_MODE_INVALID".into(),
            })
        }
    };
    if body.uri.trim().is_empty() || !body.uri.contains("/sap/bc/adt/") {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: format!("uri 非法（须为 /sap/bc/adt/ 源码 URL）: {:?}", body.uri),
            key: "COMPLETE_URI_INVALID".into(),
        });
    }
    let mut qs = vec![(
        "uri",
        format!("{}#start={},{}", body.uri.trim(), body.line, body.offset),
    )];
    if mode == "proposal" {
        qs.push(("signalCompleteness", "true".to_string()));
    }
    if mode == "insertion" {
        let pk = body.pattern_key.clone().ok_or_else(|| RfcError {
            code: -1,
            status: 400,
            message: "insertion 模式需要 pattern_key（来自 proposal 响应）".into(),
            key: "COMPLETE_PATTERN_KEY_REQUIRED".into(),
        })?;
        qs.push(("patternKey", pk));
    }
    let qs_refs: Vec<(&str, &str)> = qs.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let ct = if mode == "elementinfo" {
        "text/plain"
    } else {
        "application/*"
    };

    let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
    let rel = format!("abapsource/codecompletion/{op}");
    let resp = adt
        .request_raw(
            axum::http::Method::POST,
            &rel,
            &qs_refs,
            Some(body.source.as_bytes()),
            Some(ct),
            "*/*",
            &[],
            None,
            None,
        )
        .await?;
    let text = String::from_utf8_lossy(&resp.body).to_string();
    if !(200..300).contains(&resp.status) {
        return Err(crate::explore::adt_err(resp.status, &text, "代码补全失败"));
    }
    Ok(axum::Json(serde_json::json!({
        "mode": mode,
        "uri": body.uri.trim(),
        "position": {"line": body.line, "offset": body.offset},
        "count": text.lines().count(),
        // 原样透传（提案 XML 形态跨版本有差异，不做有损解析）
        "response": text,
    })))
}
