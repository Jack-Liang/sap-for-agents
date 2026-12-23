//! Bearer Token 认证（可选）。
//!
//! 设置环境变量 `SAP_API_KEY` 后，所有 `/api/*` 业务端点要求请求携带
//! `Authorization: Bearer <token>`；未设置则免鉴权（本机默认，向后兼容）。
//! 探针与文档端点（`/health` `/ready` `/` `/agents.md`）始终免鉴权。
//!
//! token 在启动期由 [`init`] 写入全局 `OnceLock`，运行期只读。
//! 比对用常量时间算法（[`ct_eq`]），避免按字符提前返回造成时序侧信道。

use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use std::sync::RwLock;

/// 当前生效的 API key（`None` = 未配置 = 免鉴权）。
/// v0.20 起运行期可热改（PUT /api/settings）——RwLock 而非 OnceLock；
/// 每请求读一把锁（无争用路径），换 key 原子生效，无需重启。
static CONFIGURED_KEY: RwLock<Option<String>> = RwLock::new(None);

/// 写入 API key（启动期 settings::init 与运行期 PUT /api/settings 共用；
/// `None` = 关闭鉴权）。
pub fn set_key(key: Option<String>) {
    *CONFIGURED_KEY.write().unwrap_or_else(|e| e.into_inner()) = key;
}

/// 是否启用了 API 认证（设置了 `SAP_API_KEY`）。供首页等处展示认证状态。
pub fn is_enabled() -> bool {
    CONFIGURED_KEY
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .is_some()
}

/// 从 `Authorization` 头值中提取 Bearer token。
/// scheme `Bearer` 大小写不敏感（RFC 7235）；token 前导空白被裁掉。
/// 返回 `None` 表示格式不符合 Bearer 方案（包括空 token）。
fn extract_bearer(header: &str) -> Option<&str> {
    let (scheme, rest) = header.split_once(' ')?;
    if scheme.eq_ignore_ascii_case("Bearer") {
        let token = rest.trim_start();
        (!token.is_empty()).then_some(token)
    } else {
        None
    }
}

/// 常量时间字节比较：遍历到较长一方结尾，避免按字符提前返回造成时序泄露。
/// 长度差异通过额外置位捕获（即使内容前缀相同，长度不同也判定不等）。
fn ct_eq(provided: &[u8], expected: &[u8]) -> bool {
    let mut diff: u8 = 0;
    let max_len = provided.len().max(expected.len());
    for i in 0..max_len {
        let p = provided.get(i).copied().unwrap_or(0);
        let e = expected.get(i).copied().unwrap_or(0);
        diff |= p ^ e;
    }
    diff |= (provided.len() != expected.len()) as u8;
    diff == 0
}

/// 校验请求提供的 token 是否匹配配置的 key。
fn token_matches(provided: Option<&str>, expected: &str) -> bool {
    match provided {
        Some(p) => ct_eq(p.as_bytes(), expected.as_bytes()),
        None => false,
    }
}

/// axum 中间件：身份解析 + 角色矩阵（v1.0.0 P7）。
/// 优先级：SAP_API_KEY（匿名 admin，向后兼容）→ 令牌表（users.rs）→
/// 未配置任何鉴权（匿名 admin——本地默认语义）→ 其余 401。
/// 身份以 [`crate::users::Caller`] 扩展塞进请求（audit/Sap extractor/
/// 管理端点共用），随后过角色矩阵。
pub async fn require_api_key(
    mut req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let provided = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(extract_bearer);

    // ① 旧单 key 通道（向后兼容）：匹配 = 匿名 admin
    let legacy_matched = CONFIGURED_KEY
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map(|expected| token_matches(provided, expected))
        .unwrap_or(false);

    let caller = if legacy_matched {
        crate::users::Caller {
            name: "api-key".into(),
            role: crate::users::Role::Admin,
            systems: None,
        }
    } else if let Some(c) = crate::users::resolve_token(provided) {
        // ② 命名令牌
        c
    } else if !is_enabled() && crate::users::token_count() == 0 {
        // ③ 未配置任何鉴权 → 匿名 admin（本地默认）
        crate::users::Caller {
            name: "anonymous".into(),
            role: crate::users::Role::Admin,
            systems: None,
        }
    } else {
        return unauthorized();
    };

    // ④ 角色矩阵（admin 直通；write/read 按路径+方法判）
    if let Err(e) = crate::users::authorize(caller.role, req.method().as_str(), req.uri().path()) {
        return e.into_response();
    }

    req.extensions_mut().insert(caller);
    next.run(req).await
}

/// 构造 401 响应：带 `WWW-Authenticate: Bearer`，body 格式与 `RfcError` 对齐。
fn unauthorized() -> Response {
    let body = axum::Json(serde_json::json!({
        "error": {
            "code": 401,
            "message": "Missing or invalid Authorization header (expected 'Bearer <token>')",
            "key": "AUTH_INVALID"
        }
    }));
    let mut resp = (StatusCode::UNAUTHORIZED, body).into_response();
    resp.headers_mut()
        .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_key_flips_is_enabled() {
        // 热改鉴权（PUT /api/settings）的存储层：set 后 is_enabled 翻转
        set_key(Some("t0ken".into()));
        assert!(is_enabled());
        set_key(None);
        assert!(!is_enabled());
    }

    #[test]
    fn extract_bearer_valid() {
        assert_eq!(extract_bearer("Bearer abc123"), Some("abc123"));
        // scheme 大小写不敏感（RFC 7235）
        assert_eq!(extract_bearer("bearer abc"), Some("abc"));
        assert_eq!(extract_bearer("BEARER  xyz"), Some("xyz")); // 多空格
    }

    #[test]
    fn extract_bearer_invalid() {
        assert_eq!(extract_bearer("Basic abc"), None, "非 Bearer 方案");
        assert_eq!(extract_bearer("Bearer"), None, "无空格分隔");
        assert_eq!(extract_bearer("Bearer "), None, "空 token");
        assert_eq!(extract_bearer(""), None, "空头");
        assert_eq!(extract_bearer("abc123"), None, "无 scheme");
    }

    #[test]
    fn token_matches_correct() {
        assert!(token_matches(Some("s3cret"), "s3cret"));
    }

    #[test]
    fn token_matches_wrong() {
        assert!(!token_matches(Some("wrong"), "s3cret"));
        assert!(!token_matches(Some(""), "s3cret"));
        assert!(!token_matches(None, "s3cret"), "缺 Authorization 应失配");
    }

    #[test]
    fn token_matches_length_difference() {
        // 长度不同必失配（即使一方是另一方前缀）
        assert!(!token_matches(Some("s3cret"), "s3cret-extra"));
        assert!(!token_matches(Some("s3cret-extra"), "s3cret"));
    }

    #[test]
    fn ct_eq_handles_equal_and_not() {
        assert!(ct_eq(b"abc", b"abc"));
        assert!(!ct_eq(b"abc", b"abd"), "末位不同");
        assert!(!ct_eq(b"abc", b"ab"), "较短");
        assert!(!ct_eq(b"ab", b"abc"), "较长");
        assert!(!ct_eq(b"", b"abc"), "空 vs 非空");
        assert!(ct_eq(b"", b""), "双空相等");
    }
}
