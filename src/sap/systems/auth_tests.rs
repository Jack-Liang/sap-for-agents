use super::*;

fn mk_raw(auth: AuthRaw) -> RawSystem {
    RawSystem {
        ashost: Some("h".into()),
        sysnr: Some("00".into()),
        client: Some("001".into()),
        lang: None,
        auth: Some(auth),
        adt: None,
        default: false,
        pool_size: None,
        idle_validate_secs: None,
        request_timeout_secs: None,
        read_only: None,
        policy: None,
        conn: Default::default(),
    }
}

#[test]
fn mode_classifies_primary_and_snc() {
    let basic = AuthConfig {
        primary: AuthPrimary::Basic {
            user: "u".into(),
            passwd: "p".into(),
        },
        snc: None,
    };
    assert_eq!(basic.mode(), "basic");
    let sso2_snc = AuthConfig {
        primary: AuthPrimary::Sso2 { ticket: "t".into() },
        snc: Some(SncConfig {
            partnername: Some("p:CN=x".into()),
            ..Default::default()
        }),
    };
    assert_eq!(sso2_snc.mode(), "sso2+snc");
    let plugin = AuthConfig {
        primary: AuthPrimary::Plugin(crate::adt::AuthPluginSpec::default()),
        snc: None,
    };
    assert_eq!(plugin.mode(), "plugin");
}

#[test]
fn from_raw_basic_yields_conn_params() {
    let raw = AuthRaw {
        basic: Some(BasicRaw {
            user: "dev".into(),
            passwd: "${SAP_T}".into(),
        }),
        sso2: None,
        plugin: None,
        oauth: None,
        snc: None,
    };
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    unsafe { std::env::set_var("SAP_T", "s3cret") };
    let cfg = AuthConfig::from_raw(&raw, "systems.x.auth").unwrap();
    assert_eq!(cfg.mode(), "basic");
    let params = cfg.primary_conn_params();
    assert!(params.iter().any(|(k, v)| *k == "USER" && v == "dev"));
    assert!(params.iter().any(|(k, v)| *k == "PASSWD" && v == "s3cret"));
    assert_eq!(cfg.display_user(), "DEV");
    unsafe { std::env::remove_var("SAP_T") };
}

#[test]
fn from_raw_enforces_exactly_one_primary() {
    let both = AuthRaw {
        basic: Some(BasicRaw {
            user: "u".into(),
            passwd: "p".into(),
        }),
        sso2: Some(Sso2Raw { ticket: "t".into() }),
        plugin: None,
        oauth: None,
        snc: None,
    };
    let err = AuthConfig::from_raw(&both, "auth").unwrap_err();
    assert!(err.contains("互斥"), "got: {err}");

    let none = AuthRaw {
        basic: None,
        sso2: None,
        plugin: None,
        oauth: None,
        snc: Some(SncRaw {
            qop: Some("8".into()),
            myname: None,
            partnername: None,
            lib: None,
        }),
    };
    let err = AuthConfig::from_raw(&none, "auth").unwrap_err();
    assert!(err.contains("缺主通道"), "got: {err}");
}

#[test]
fn from_raw_sso2_with_snc_overlay() {
    let raw = AuthRaw {
        basic: None,
        sso2: Some(Sso2Raw {
            ticket: "${SAP_T}".into(),
        }),
        plugin: None,
        oauth: None,
        snc: Some(SncRaw {
            qop: Some("8".into()),
            myname: None,
            partnername: Some("p:CN=A4H".into()),
            lib: Some("gsskrb5".into()),
        }),
    };
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    unsafe { std::env::set_var("SAP_T", "ticket-value") };
    let cfg = AuthConfig::from_raw(&raw, "auth").unwrap();
    assert_eq!(cfg.mode(), "sso2+snc");
    let mut params = cfg.primary_conn_params();
    params.extend(cfg.snc.as_ref().unwrap().to_conn_params());
    assert!(params
        .iter()
        .any(|(k, v)| *k == "MYSAPSSO2" && v == "ticket-value"));
    assert!(params.iter().any(|(k, _)| *k == "SNC_QOP"));
    assert!(params
        .iter()
        .any(|(k, v)| *k == "SNC_PARTNERNAME" && v == "p:CN=A4H"));
    unsafe { std::env::remove_var("SAP_T") };
}

#[test]
fn from_raw_plugin_requires_absolute_command() {
    let raw = AuthRaw {
        basic: None,
        sso2: None,
        plugin: Some(PluginRaw {
            command: "relative-helper".into(),
            params: Default::default(),
            cache_secs: None,
        }),
        oauth: None,
        snc: None,
    };
    let err = AuthConfig::from_raw(&raw, "auth").unwrap_err();
    assert!(err.contains("绝对路径"), "got: {err}");
}

#[test]
fn build_spec_sso2_has_no_user_key() {
    let raw = mk_raw(AuthRaw {
        basic: None,
        sso2: Some(Sso2Raw {
            ticket: "${SAP_T}".into(),
        }),
        plugin: None,
        oauth: None,
        snc: None,
    });
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    unsafe { std::env::set_var("SAP_T", "ticket-value") };
    let spec = build_spec("sso", &raw).expect("sso2 spec");
    assert!(spec
        .conn_params
        .iter()
        .any(|(k, v)| *k == "MYSAPSSO2" && v == "ticket-value"));
    assert!(!spec.conn_params.iter().any(|(k, _)| *k == "USER"));
    assert_eq!(spec.auth.mode(), "sso2");
    unsafe { std::env::remove_var("SAP_T") };
}

#[test]
fn build_spec_requires_auth_block() {
    let raw = mk_raw(AuthRaw {
        basic: None,
        sso2: None,
        plugin: None,
        oauth: None,
        snc: None,
    });
    // 无主通道 → 报缺主通道（auth 块存在但空）
    let err = build_spec("noauth", &raw).unwrap_err();
    assert!(err.contains("缺主通道"), "got: {err}");
    // 整块缺失 → 报缺 auth 配置
    let mut raw2 = raw;
    raw2.auth = None;
    let err = build_spec("noauth2", &raw2).unwrap_err();
    assert!(err.contains("缺少 auth 配置"), "got: {err}");
}

// ---------------- OAuth grant / user-passwd 配置（v0.23） ----------------

/// oauth 块在 `[systems.x.adt.auth.oauth]`（系统级 oauth 被 build_spec 刻意
/// 拒绝——RFC 无 OAuth）。oauth 凭据断言走 `spec.adt.auth.primary`。
fn mk_oauth_sys(grant: Option<&str>, user: Option<&str>, passwd: Option<&str>) -> RawSystem {
    let mut raw = mk_raw(AuthRaw {
        basic: Some(BasicRaw {
            user: "u".into(),
            passwd: "p".into(),
        }),
        sso2: None,
        plugin: None,
        oauth: None,
        snc: None,
    });
    raw.adt = Some(AdtRaw {
        base_url: None,
        auth: Some(AuthRaw {
            basic: None,
            sso2: None,
            plugin: None,
            oauth: Some(OAuthRaw {
                token_url: "https://uaa.example.com".into(),
                client_id: "cid".into(),
                client_secret: "sec".into(),
                grant: grant.map(str::to_string),
                user: user.map(str::to_string),
                passwd: passwd.map(str::to_string),
            }),
            snc: None,
        }),
        tls: None,
    });
    raw
}

fn adt_oauth_primary(spec: &SystemSpec) -> &AuthPrimary {
    &spec.adt.as_ref().unwrap().auth.as_ref().unwrap().primary
}

#[test]
fn build_spec_oauth_default_grant_is_client_credentials() {
    let raw = mk_oauth_sys(None, None, None);
    let spec = build_spec("btp", &raw).expect("oauth spec");
    match adt_oauth_primary(&spec) {
        AuthPrimary::OAuth {
            grant,
            user,
            passwd,
            ..
        } => {
            assert_eq!(*grant, crate::adt::OAuthGrant::ClientCredentials);
            assert!(user.is_none() && passwd.is_none());
        }
        other => panic!("expected oauth primary, got {other:?}"),
    }
}

#[test]
fn build_spec_oauth_authcode_grant_parses() {
    let raw = mk_oauth_sys(Some("authorization_code"), None, None);
    let spec = build_spec("btp", &raw).expect("oauth spec");
    match adt_oauth_primary(&spec) {
        AuthPrimary::OAuth { grant, .. } => {
            assert_eq!(*grant, crate::adt::OAuthGrant::AuthorizationCode);
        }
        other => panic!("expected oauth primary, got {other:?}"),
    }
}

#[test]
fn build_spec_oauth_bad_grant_rejected_with_allowed_list() {
    let raw = mk_oauth_sys(Some("browser"), None, None);
    let err = build_spec("btp", &raw).unwrap_err();
    assert!(
        err.contains("client_credentials, authorization_code"),
        "got: {err}"
    );
}

#[test]
fn build_spec_oauth_user_passwd_must_pair() {
    // 只配 user → 拒（防静默退化成 client_credentials）
    let raw = mk_oauth_sys(None, Some("me@example.com"), None);
    let err = build_spec("btp", &raw).unwrap_err();
    assert!(err.contains("成对"), "got: {err}");
    // 只配 passwd → 拒
    let raw = mk_oauth_sys(None, None, Some("pw"));
    let err = build_spec("btp", &raw).unwrap_err();
    assert!(err.contains("成对"), "got: {err}");
    // 成对 → 进 primary（password grant 形态）
    let raw = mk_oauth_sys(None, Some("me@example.com"), Some("pw"));
    let spec = build_spec("btp", &raw).expect("paired oauth spec");
    match adt_oauth_primary(&spec) {
        AuthPrimary::OAuth { user, passwd, .. } => {
            assert_eq!(user.as_deref(), Some("me@example.com"));
            assert_eq!(passwd.as_deref(), Some("pw"));
        }
        other => panic!("expected oauth primary, got {other:?}"),
    }
}

#[test]
fn oauth_grant_parse_lists_allowed_values() {
    assert_eq!(
        crate::adt::OAuthGrant::parse("client_credentials", "t").unwrap(),
        crate::adt::OAuthGrant::ClientCredentials
    );
    assert_eq!(
        crate::adt::OAuthGrant::parse("authorization_code", "t").unwrap(),
        crate::adt::OAuthGrant::AuthorizationCode
    );
    let err = crate::adt::OAuthGrant::parse("browser", "t").unwrap_err();
    assert!(
        err.contains("client_credentials, authorization_code"),
        "got: {err}"
    );
}

// ---------------- ADT-only 系统（v0.23：BTP/ABAP Cloud） ----------------

fn mk_adt_only(adt: Option<AdtRaw>) -> RawSystem {
    RawSystem {
        ashost: None,
        sysnr: None,
        client: None,
        lang: None,
        auth: None,
        adt,
        default: false,
        pool_size: None,
        idle_validate_secs: None,
        request_timeout_secs: None,
        read_only: None,
        policy: None,
        conn: Default::default(),
    }
}

fn mk_adt_raw(base: &str, with_auth: bool) -> AdtRaw {
    AdtRaw {
        base_url: Some(base.into()),
        auth: with_auth.then(|| AuthRaw {
            basic: Some(BasicRaw {
                user: "u".into(),
                passwd: "p".into(),
            }),
            sso2: None,
            plugin: None,
            oauth: None,
            snc: None,
        }),
        tls: None,
    }
}

#[test]
fn build_spec_adt_only_ok() {
    let raw = mk_adt_only(Some(mk_adt_raw("https://trial.example.com", true)));
    let spec = build_spec("btp", &raw).expect("adt-only spec");
    assert!(spec.adt_only);
    // 合成占位 auth 不进连接参数（没有 RFC 连接可言）
    assert!(spec.conn_params.is_empty());
    assert!(spec.adt.is_some());
}

#[test]
fn build_spec_adt_only_requires_adt_block() {
    let raw = mk_adt_only(None);
    let err = build_spec("btp", &raw).unwrap_err();
    assert!(err.contains("两种合法形态"), "got: {err}");
}

#[test]
fn build_spec_adt_only_requires_base_url() {
    let mut a = mk_adt_raw("", true);
    a.base_url = Some(String::new());
    let raw = mk_adt_only(Some(a));
    let err = build_spec("btp", &raw).unwrap_err();
    assert!(err.contains("base_url"), "got: {err}");
}

#[test]
fn build_spec_adt_only_requires_adt_auth() {
    let raw = mk_adt_only(Some(mk_adt_raw("https://trial.example.com", false)));
    let err = build_spec("btp", &raw).unwrap_err();
    assert!(err.contains("adt.auth"), "got: {err}");
}

#[test]
fn build_spec_classic_still_requires_auth() {
    // 回归：有 ashost 时 auth 仍必填（ADT-only 豁免不外溢到经典形态）
    // ① auth 整块缺失 → "缺少 auth 配置"
    let mut raw = mk_raw(AuthRaw {
        basic: None,
        sso2: None,
        plugin: None,
        oauth: None,
        snc: None,
    });
    raw.auth = None;
    let err = build_spec("classic", &raw).unwrap_err();
    assert!(err.contains("缺少 auth 配置"), "got: {err}");
    // ② auth 块存在但空 → "缺主通道"
    let err2 = build_spec(
        "classic2",
        &mk_raw(AuthRaw {
            basic: None,
            sso2: None,
            plugin: None,
            oauth: None,
            snc: None,
        }),
    );
    assert!(err2.unwrap_err().contains("缺主通道"));
}

#[test]
fn build_spec_conn_auth_key_conflict_rejected() {
    let raw = mk_raw(AuthRaw {
        basic: Some(BasicRaw {
            user: "u".into(),
            passwd: "p".into(),
        }),
        sso2: None,
        plugin: None,
        oauth: None,
        snc: None,
    });
    let mut with_conn = raw.clone();
    with_conn.conn.insert("MYSAPSSO2".into(), "other".into());
    let err = build_spec("conflict", &with_conn).unwrap_err();
    assert!(err.contains("鉴权键"), "got: {err}");
}

#[test]
fn adt_auth_override_beats_inheritance() {
    let mut raw = mk_raw(AuthRaw {
        basic: Some(BasicRaw {
            user: "u".into(),
            passwd: "p".into(),
        }),
        sso2: None,
        plugin: None,
        oauth: None,
        snc: None,
    });
    raw.ashost = Some("h".into());
    raw.adt = Some(AdtRaw {
        base_url: None,
        auth: Some(AuthRaw {
            basic: None,
            sso2: Some(Sso2Raw {
                ticket: "adt-ticket".into(),
            }),
            plugin: None,
            oauth: None,
            snc: None,
        }),
        tls: None,
    });
    let spec = build_spec("ovr", &raw).unwrap();
    let adt = spec.adt.as_ref().unwrap();
    assert!(adt.auth.is_some());
    assert!(adt.auth.as_ref().unwrap().primary.basic_ref().is_none());
    // 继承路径：无 adt.auth 时 build_adt 应可用（basic）
    let inherit = build_spec("inherit", &raw).unwrap();
    assert!(build_adt(&inherit, Duration::from_secs(5)).is_some());
}
