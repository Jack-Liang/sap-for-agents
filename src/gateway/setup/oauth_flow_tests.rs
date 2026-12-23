use super::*;

// ---------------- OAuth authorization_code 流（v0.23） ----------------

#[test]
fn jwt_sub_decodes_payload_without_verification() {
    use base64::Engine as _;
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(br#"{"sub":"user@example.com","zid":"z"}"#);
    let token = format!("fakeheader.{payload}.fakesig");
    assert_eq!(jwt_sub(&token).as_deref(), Some("user@example.com"));
    // 非 JWT / 坏 payload → None（展示字段不炸）
    assert_eq!(jwt_sub("not-a-jwt"), None);
    assert_eq!(jwt_sub("a.b.c"), None);
}

#[test]
fn state_token_is_hex_and_unique() {
    let a = generate_state_token();
    let b = generate_state_token();
    assert_eq!(a.len(), 32, "128-bit → 32 hex chars");
    assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
    assert_ne!(a, b, "连续两枚 state 不得相同");
}

#[test]
fn pending_flow_single_use_and_ttl_prune() {
    let fresh = generate_state_token();
    let expired = generate_state_token();
    let unknown = generate_state_token();
    {
        let now = std::time::Instant::now();
        let mut p = PENDING.lock().unwrap_or_else(|e| e.into_inner());
        p.insert(
            fresh.clone(),
            PendingFlow {
                system: "s1".into(),
                redirect_uri: "http://localhost:1/oauth/callback".into(),
                created: now,
            },
        );
        p.insert(
            expired.clone(),
            PendingFlow {
                system: "s2".into(),
                redirect_uri: "http://localhost:1/oauth/callback".into(),
                created: now - PENDING_TTL,
            },
        );
    }
    prune_pending();
    {
        let p = PENDING.lock().unwrap_or_else(|e| e.into_inner());
        assert!(p.contains_key(&fresh), "未过期保留");
        assert!(!p.contains_key(&expired), "过期清除");
    }
    // 单次使用：取出即焚，重放拒
    let taken = PENDING
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&fresh);
    assert!(taken.is_some());
    assert!(PENDING
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&fresh)
        .is_none());
    // unknown state 取不到（防猜防重放）
    assert!(PENDING
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&unknown)
        .is_none());
}

#[tokio::test]
async fn exchange_code_parses_token_response() {
    // mock IdP：校验请求形态，回标准 token 响应
    let app = axum::Router::new().route(
        "/oauth/token",
        axum::routing::post(
            |axum::extract::RawQuery(q): axum::extract::RawQuery| async move {
                // form 编码在 body 里；这里只断言能收到——参数校验走真实 XSUAA
                let _ = q;
                axum::Json(serde_json::json!({
                    "access_token": "fakeheader.eyJzdWIiOiJ1QGV4YW1wbGUuY29tIn0.sig",
                    "refresh_token": "rt-1",
                    "expires_in": 43199,
                    "token_type": "bearer",
                }))
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let data = exchange_authorization_code(
        &format!("http://{addr}"),
        "cid",
        "sec",
        "the-code",
        "http://localhost:3000/oauth/callback",
    )
    .await
    .expect("exchange ok");
    assert_eq!(data["refresh_token"], "rt-1");
    assert_eq!(data["expires_in"], 43199);
}

#[tokio::test]
async fn exchange_code_surfaces_xsuaa_error_as_401() {
    let app = axum::Router::new().route(
        "/oauth/token",
        axum::routing::post(|| async {
            (
                axum::http::StatusCode::BAD_REQUEST,
                r#"{"error":"invalid_grant","error_description":"code expired"}"#,
            )
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let e = exchange_authorization_code(
        &format!("http://{addr}"),
        "cid",
        "sec",
        "expired-code",
        "http://localhost:3000/oauth/callback",
    )
    .await
    .unwrap_err();
    assert_eq!(e.key, "ADT_OAUTH_EXCHANGE");
    assert_eq!(e.status, 401);
    assert!(e.message.contains("code expired"), "got: {}", e.message);
}
