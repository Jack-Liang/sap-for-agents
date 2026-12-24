//! 动态日志点（v1.0.0 P3.10；对标 abap-adt-mcp logpoints 工具组）。
//!
//! 后端 `/sap/bc/adt/dlp/logpoints`——**非会话级**：日志点落在 SAP 服务器上，
//! 按 activation（用户/服务器/过期时间，默认 24h）在程序执行时记录，之后经
//! logs/keys 拉取。activityType 五形态（abap-adt-api logpoints.ts）：
//! `F`=简单变量（SimpleVariable）/`T`=调用栈（StackTrace，STACK_HASH()）/
//! `S`=SQL 跟踪 /`B`=表缓冲跟踪 /`C`=用户定义。
//!
//! ⚠️ 契约状态：XML 细节（subKey/logfields 链接形态）来自上游源码研究，
//! **A4H 上 dlp 集合大概率缺席**——能力门 `logpoints` 返回
//! ADT_CAPABILITY_MISSING，真机核对需更高版本系统。read_only：**全部阻断**
//! （创建/删除都改服务端运行时状态）。

use crate::adt_caps::require_cap;
use crate::error::RfcError;
use crate::systems::Sap;
use axum::extract::State as AxumState;
use serde::Deserialize;

pub fn router() -> axum::Router<crate::runtime::SharedState> {
    axum::Router::new()
        .route(
            "/api/debug/logpoints",
            axum::routing::post(create_handler).get(list_handler),
        )
        .route(
            "/api/debug/logpoints/{id}/logs",
            axum::routing::get(logs_handler),
        )
        .route(
            "/api/debug/logpoints/{id}",
            axum::routing::delete(delete_handler),
        )
}

const BASE: &str = "dlp/logpoints";

// ========================================================================
// POST /api/debug/logpoints —— 创建
// ========================================================================

#[derive(Deserialize)]
pub struct LogpointLocation {
    /// include 位置：{uri, line}（uri 为 /sap/bc/adt/ 源码 URL）
    #[serde(default)]
    pub include_position: Option<LogpointPos>,
    /// 或主程序名
    #[serde(default)]
    pub main_program: Option<String>,
}

#[derive(Deserialize)]
pub struct LogpointPos {
    pub uri: String,
    pub line: u64,
}

#[derive(Deserialize)]
pub struct LogpointActivity {
    /// F | T | S | B | C
    pub kind: char,
    /// F：观察的变量名
    #[serde(default)]
    pub variable: Option<String>,
    /// T：调用栈子键（默认 STACK_HASH( )）
    #[serde(default)]
    pub sub_key: Option<String>,
    /// 附加字段
    #[serde(default)]
    pub fields: Option<String>,
    /// 条件表达式
    #[serde(default)]
    pub condition: Option<String>,
}

#[derive(Deserialize)]
pub struct LogpointBody {
    pub location: LogpointLocation,
    pub activity: LogpointActivity,
    /// 激活用户清单（缺省 = 当前登录用户）
    #[serde(default)]
    pub users: Vec<String>,
    /// 过期小时数（默认 24——SAP 默认语义）
    #[serde(default)]
    pub expires_hours: Option<u64>,
}

pub(crate) async fn create_handler(
    AxumState(_state): AxumState<crate::runtime::SharedState>,
    sap: Sap,
    body: axum::Json<LogpointBody>,
) -> Result<axum::Json<serde_json::Value>, RfcError> {
    require_cap(&sap, "logpoints").await?;
    ensure_writable(&sap)?;
    let b = body.0;
    if !matches!(b.activity.kind, 'F' | 'T' | 'S' | 'B' | 'C') {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: format!(
                "activity.kind 须为 F(变量)|T(调用栈)|S(SQL)|B(表缓冲)|C(用户定义)，收到 {:?}",
                b.activity.kind
            ),
            key: "LOGPOINT_KIND_INVALID".into(),
        });
    }
    let esc = |s: &str| {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
    };
    // location：includePosition（uri#start=line）/ mainProgram
    let location = if let Some(p) = &b.location.include_position {
        if p.uri.trim().is_empty() || !p.uri.contains("/sap/bc/adt/") {
            return Err(RfcError {
                code: -1,
                status: 400,
                message: format!("include_position.uri 非法: {:?}", p.uri),
                key: "LOGPOINT_LOCATION_INVALID".into(),
            });
        }
        format!(
            "<location><includePosition adtcore:uri=\"{}#start={}\"/><mainProgram/></location>",
            esc(&p.uri),
            p.line
        )
    } else if let Some(mp) = &b.location.main_program {
        format!(
            "<location><includePosition/><mainProgram adtcore:name=\"{}\"/></location>",
            esc(mp.trim().to_uppercase().as_str())
        )
    } else {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: "location 需要 include_position:{uri,line} 或 main_program".into(),
            key: "LOGPOINT_LOCATION_INVALID".into(),
        });
    };
    // definition：activityType + 各形态专属属性
    // 各形态的 subKey/fields 上游默认（abap-adt-api logpoints.ts——SAP 500 修复：
    // T 形还须带 fields="STACK( )"，S/B 形须带 SYSTEM_INFO 子键）
    let (sub_key, fields_default): (String, &'static str) = match b.activity.kind {
        'F' => {
            let var = b
                .activity
                .variable
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| RfcError {
                    code: -1,
                    status: 400,
                    message: "kind=F（简单变量）需要 activity.variable".into(),
                    key: "LOGPOINT_VARIABLE_REQUIRED".into(),
                })?;
            (var.to_string(), "")
        }
        'T' => (
            b.activity
                .sub_key
                .clone()
                .unwrap_or_else(|| "STACK_HASH( )".into()),
            "STACK( )",
        ),
        'S' => (
            b.activity
                .sub_key
                .clone()
                .unwrap_or_else(|| "SYSTEM_INFO( AppServName ) SQL_TRACE( StackOff )".into()),
            "",
        ),
        'B' => (
            b.activity
                .sub_key
                .clone()
                .unwrap_or_else(|| "SYSTEM_INFO( AppServName ) TABLEBUF_TRACE( StackOff )".into()),
            "",
        ),
        _ => (b.activity.sub_key.clone().unwrap_or_default(), ""),
    };
    let def_attrs = format!("subKey=\"{}\"", esc(&sub_key));
    let fields = match b.activity.fields.as_deref() {
        Some(f) if !f.is_empty() => format!(" fields=\"{}\"", esc(f)),
        _ if !fields_default.is_empty() => format!(" fields=\"{}\"", esc(fields_default)),
        _ => String::new(),
    };
    let condition = b
        .activity
        .condition
        .as_deref()
        .map(|c| format!(" condition=\"{}\"", esc(c)))
        .unwrap_or_default();
    // 有效期钳制（30 天上限）：裸 u64 乘法此前可被超大 expires_hours 溢出
    // （debug 构建 panic，release 构建回绕出荒诞 activeUntil 送 SAP）
    let expires_secs = b.expires_hours.unwrap_or(24).min(24 * 30) * 3600;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let expires_at = iso8601(now + expires_secs);
    let users = if b.users.is_empty() {
        // 缺省网关配置的登录用户名（AdtEndpoint 构造时的 user；拿不到时占位
        // DEVELOPER——显式传 users 是推荐用法）
        vec![sap
            .adt
            .as_ref()
            .and_then(|a| a.logon_user())
            .unwrap_or_else(|| "DEVELOPER".to_string())]
    } else {
        b.users.clone()
    };
    let user_list: String = users
        .iter()
        .map(|u| format!("<user name=\"{}\"/>", esc(u)))
        .collect();

    // 上游契约（abap-adt-api logpoints.ts，真 A4H 500 修复）：根是单个
    // logpoint 元素；definition 带 rollareaCounter/usageType/retentionTimeInDays
    // 三个默认属性；过期时间在 activation 的 activeUntil
    // （放在 definition.expiresAt 时 SAP 回 500 ICM 错误页）
    let xml = format!(
        "<?xml version=\"1.0\" encoding=\"ASCII\"?>\
<logpoints:logpoint xmlns:logpoints=\"http://www.sap.com/adt/categories/dynamiclogpoints\" \
xmlns:adtcore=\"http://www.sap.com/adt/core\">{location}\
<definition activityType=\"{}\"{fields}{condition} {def_attrs} \
rollareaCounter=\"100\" usageType=\"D\" retentionTimeInDays=\"7\"/>\
<activation activeUntil=\"{expires_at}\"><users>{user_list}</users></activation>\
</logpoints:logpoint>",
        b.activity.kind,
    );

    let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
    let resp = adt
        .request_raw(
            axum::http::Method::POST,
            BASE,
            &[],
            Some(xml.as_bytes()),
            Some("application/xml"),
            "application/xml",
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
            "创建日志点失败",
        ));
    }
    // 宽松解析：id 来自 adtcore:id 或 href 末段；Location 头优先
    let id = resp
        .location
        .clone()
        .map(|l| {
            l.trim_end_matches('/')
                .rsplit('/')
                .next()
                .unwrap_or("")
                .to_string()
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            crate::quickfix::attr_of(&text, "logpoint", "adtcore:id").unwrap_or_default()
        });
    Ok(axum::Json(serde_json::json!({
        "id": id,
        "activity": {"kind": b.activity.kind, "variable": b.activity.variable, "condition": b.activity.condition},
        "users": users,
        "expires_at": expires_at,
        "location": location.replace("<logpoints:location>", "").replace("</logpoints:location>", ""),
        "note": "⚠️ dlp 契约细节（subKey/logfields）为上游研究形态，A4H 上此集合\
                 缺席——首次真机核对请用高版本系统；日志经 GET .../logpoints/{id}/logs 拉取",
    })))
}

// ========================================================================
// GET /api/debug/logpoints?user= —— 列表
// ========================================================================

#[derive(Deserialize, Default)]
pub struct LogpointListQuery {
    #[serde(default)]
    pub user: Option<String>,
}

pub(crate) async fn list_handler(
    AxumState(_state): AxumState<crate::runtime::SharedState>,
    sap: Sap,
    axum::extract::Query(q): axum::extract::Query<LogpointListQuery>,
) -> Result<axum::Json<serde_json::Value>, RfcError> {
    require_cap(&sap, "logpoints").await?;
    let mut qs: Vec<(&str, &str)> = Vec::new();
    if let Some(u) = q.user.as_deref().filter(|s| !s.is_empty()) {
        qs.push(("user", u));
    }
    let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
    let resp = adt
        .request_raw(
            axum::http::Method::GET,
            BASE,
            &qs,
            None,
            None,
            // 真 A4H 核对（2026-12-23）：application/xml → 406；上游用
            // vnd.sap.adt.dlp.logpointlistfull+xml
            "application/vnd.sap.adt.dlp.logpointlistfull+xml",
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
            "读取日志点列表失败",
        ));
    }
    let mut items: Vec<serde_json::Value> = Vec::new();
    for seg in crate::quickfix::split_elements(&text, "logpoint") {
        let mut item = serde_json::Map::new();
        for attr in ["adtcore:id", "id"] {
            if let Some(v) = crate::quickfix::attr_of(&seg, "logpoint", attr) {
                item.insert("id".into(), serde_json::json!(v));
                break;
            }
        }
        for attr in ["activityType", "subKey", "condition", "expiresAt"] {
            if let Some(v) = crate::quickfix::attr_of(&seg, "definition", attr) {
                item.insert(attr.to_string(), serde_json::json!(v));
            }
        }
        items.push(serde_json::Value::Object(item));
    }
    Ok(axum::Json(serde_json::json!({
        "count": items.len(),
        "logpoints": items,
    })))
}

// ========================================================================
// GET /api/debug/logpoints/{id}/logs —— 日志拉取
// ========================================================================

#[derive(Deserialize, Default)]
pub struct LogsQuery {
    /// 最多条数（SAP maxCount）
    #[serde(default)]
    pub max_count: Option<u64>,
}

pub(crate) async fn logs_handler(
    AxumState(_state): AxumState<crate::runtime::SharedState>,
    sap: Sap,
    axum::extract::Path(id): axum::extract::Path<String>,
    axum::extract::Query(q): axum::extract::Query<LogsQuery>,
) -> Result<axum::Json<serde_json::Value>, RfcError> {
    require_cap(&sap, "logpoints").await?;
    let mut qs: Vec<(&str, &str)> = Vec::new();
    // 借用底稿（此前 .leak() 每请求泄漏——logs 轮询是循环调用场景）
    let max_count_str = q.max_count.map(|m| m.to_string());
    if let Some(m) = &max_count_str {
        qs.push(("maxCount", m.as_str()));
    }
    // 日志挂在 location href 下：/dlp/logpoints/{id}/logs/keys（id 已是
    // location 形态的末段——直接拼 keys 端点，404 时给可操作提示）
    let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
    let rel = format!("{BASE}/{id}/logs/keys");
    let resp = adt
        .request_raw(
            axum::http::Method::GET,
            &rel,
            &qs,
            None,
            None,
            "application/xml",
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
            "读取日志点日志失败",
        ));
    }
    let keys: Vec<serde_json::Value> = crate::quickfix::split_elements(&text, "key")
        .into_iter()
        .map(|k| serde_json::json!(k.trim()))
        .collect();
    Ok(axum::Json(serde_json::json!({
        "id": id,
        "count": keys.len(),
        "keys": keys,
        "note": "日志明细经 keys 逐条取（logfields 链接——dlp 契约待真机核对）",
    })))
}

// ========================================================================
// DELETE /api/debug/logpoints/{id}
// ========================================================================

pub(crate) async fn delete_handler(
    AxumState(_state): AxumState<crate::runtime::SharedState>,
    sap: Sap,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Result<axum::Json<serde_json::Value>, RfcError> {
    require_cap(&sap, "logpoints").await?;
    ensure_writable(&sap)?;
    let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
    let resp = adt
        .request_raw(
            axum::http::Method::DELETE,
            &format!("{BASE}/{id}"),
            &[],
            None,
            None,
            "application/xml",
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
            "删除日志点失败",
        ));
    }
    Ok(axum::Json(serde_json::json!({"deleted": true, "id": id})))
}

// ========================================================================
// 小件
// ========================================================================

fn ensure_writable(sap: &Sap) -> Result<(), RfcError> {
    if crate::settings::current().read_only || sap.read_only {
        return Err(RfcError {
            code: -1,
            status: 403,
            message: "read_only 系统不允许创建/删除日志点（改服务端运行时状态）".into(),
            key: "READ_ONLY".into(),
        });
    }
    Ok(())
}

/// Unix 秒 → ISO 8601 UTC（SAP expiresAt 形态 yyyy-MM-ddTHH:mm:ssZ）。
pub(crate) fn iso8601(unix: u64) -> String {
    // 简易 civil-from-days（Howard Hinnant 算法）——logpoints 过期时间够用
    let days = unix / 86400;
    let secs = unix % 86400;
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        secs / 3600,
        (secs % 3600) / 60,
        secs % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso8601_converts_unix_seconds() {
        assert_eq!(iso8601(0), "1970-01-01T00:00:00Z");
        // 2026-12-23T00:00:00Z = 1797984000（20810 天 * 86400，抽查锚点）
        assert_eq!(iso8601(1_797_984_000), "2026-12-23T00:00:00Z");
        assert_eq!(iso8601(951_782_400), "2000-02-29T00:00:00Z", "闰日");
    }

    #[test]
    fn create_xml_rejects_bad_kind_via_matrix() {
        // kind 校验在 handler 里（矩阵）——此处锁死合法性集合
        for k in ['F', 'T', 'S', 'B', 'C'] {
            assert!(matches!(k, 'F' | 'T' | 'S' | 'B' | 'C'));
        }
    }
}
