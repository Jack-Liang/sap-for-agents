use super::*;

/// 构造最小 AppConfig（环境变量合成路径的测试底座）。
fn test_cfg(conn_params: Vec<(&'static str, String)>) -> AppConfig {
    AppConfig {
        conn_params,
        listen_addr: "127.0.0.1:3000".into(),
        pool_size: 8,
        pool_idle_validate: Duration::from_secs(30),
        api_key: None,
        request_timeout: Duration::from_secs(60),
        drain_secs: 5,
        rate_limit_rps: None,
        adt_base_url: Some("http://h:50000".into()),
        adt_user: "U".into(),
        adt_passwd: "P".into(),
        read_only: false,
        registry_file: "registry.json".into(),
        oauth_state_file: std::env::temp_dir().join("sap-oauth-test-state.json"),
        runtime_mode: false,
        abapgit_plugin: true,
        update_check: false,
        systems_file: "no-such-file.toml".into(),
        gateway_file: "no-such-gateway.toml".into(),
        setup_enabled: true,
        setup_force: false,
        open_browser: false,
        lang: "EN".into(),
    }
}

fn direct_params() -> Vec<(&'static str, String)> {
    vec![
        ("ASHOST", "h".into()),
        ("SYSNR", "00".into()),
        ("CLIENT", "100".into()),
        ("USER", "U".into()),
        ("PASSWD", "P".into()),
        ("LANG", "EN".into()),
    ]
}

#[test]
fn unconfigured_mode_builds_empty_registry_and_hot_adds() {
    // 未配置模式：无 toml + 无环境变量 → 空注册表；首个热加载系统无条件成为默认
    let cfg = test_cfg(vec![]);
    let specs = load_specs(&cfg).unwrap();
    assert!(specs.is_empty(), "未配置模式应得到空系统集合");
    let reg = build_registry(specs, &cfg);
    assert!(reg.default().is_none(), "空注册表无默认系统");
    assert!(reg.names().is_empty());

    let toml = "[systems]\n[systems.a4h]\nashost=\"h\"\nsysnr=\"00\"\n[systems.a4h.auth.basic]\nuser=\"u\"\npasswd=\"p\"";
    let file: SystemsFile = toml::from_str(toml).unwrap();
    let (name, raw) = file.systems.iter().next().unwrap();
    let spec = build_spec(name, raw).unwrap();
    let handle = make_handle(&spec, &cfg);
    reg.add_system(handle, false); // 即便 make_default=false，无默认时也提升
    assert_eq!(reg.default().unwrap().name, "a4h");
    assert!(reg.resolve("a4h").is_some());
    assert_eq!(reg.names(), vec!["a4h".to_string()]);

    // 第二个系统 make_default=true → 取代默认
    let toml2 = "[systems]\n[systems.prd]\nashost=\"h2\"\nsysnr=\"01\"\n[systems.prd.auth.basic]\nuser=\"u\"\npasswd=\"p\"";
    let file2: SystemsFile = toml::from_str(toml2).unwrap();
    let (name2, raw2) = file2.systems.iter().next().unwrap();
    let spec2 = build_spec(name2, raw2).unwrap();
    reg.add_system(make_handle(&spec2, &cfg), true);
    assert_eq!(reg.default().unwrap().name, "prd");
    assert_eq!(reg.names().len(), 2);
}

#[tokio::test]
async fn unreachable_system_starts_and_reports_connect_error() {
    // 全惰性（v0.19）：连不上的系统照常组装注册表，探测失败写入
    // connect_error（/api/systems 与首页状态区取数）——v0.16-0.18 的
    // 「默认系统连不上 → 启动即退出」行为就此终结。
    let cfg = test_cfg(vec![
        ("ASHOST", "127.0.0.1".into()),
        ("SYSNR", "00".into()),
        ("CLIENT", "001".into()),
        ("USER", "u".into()),
        ("PASSWD", "p".into()),
    ]);
    let spec = synth_from_env(&cfg);
    assert!(spec.is_default);
    let reg = Arc::new(build_registry(vec![spec], &cfg));
    let d = reg.default().unwrap().clone();
    assert!(!d.connected(), "从未连上 → connected=false");

    // 探测走真实 FFI 连接：127.0.0.1:3300 无监听 → 立即拒绝，不挂起
    probe_all(Arc::clone(&reg), Duration::from_secs(60)).await;
    assert!(!d.connected());
    let err = d.connect_error();
    assert!(err.is_some(), "探测失败应留下 connect_error 供状态面展示");
    assert!(
        !err.unwrap().is_empty(),
        "connect_error 应携带可读的失败原因"
    );
}

#[test]
fn synth_from_env_yields_default_system() {
    let cfg = test_cfg(direct_params());
    let specs = load_specs(&cfg).unwrap();
    assert_eq!(specs.len(), 1);
    assert_eq!(specs[0].name, "default");
    assert!(specs[0].is_default);
    assert_eq!(specs[0].conn_params, cfg.conn_params);
}

#[test]
fn synth_preserves_adt_disabled() {
    let mut cfg = test_cfg(direct_params());
    cfg.adt_base_url = None; // SAP_ADT_BASE_URL="" 的语义
    let spec = synth_from_env(&cfg);
    // 无显式 ADT 配置 + 凭据一致 → adt 块整体缺省（URL 推导 + auth 继承）
    assert!(spec.adt.is_none());
    // 显式空串 = 禁用 → adt.base_url = Some("")（auth 仍继承）
    cfg.adt_base_url = Some(String::new());
    let spec2 = synth_from_env(&cfg);
    let adt2 = spec2.adt.as_ref().expect("禁用标记必须保留");
    assert_eq!(adt2.base_url.as_deref(), Some(""));
    assert!(adt2.auth.is_none());
    // ADT 凭据覆盖（SAP_ADT_USER 不同）→ adt.auth.basic 覆盖
    cfg.adt_user = "adtu".into();
    let spec3 = synth_from_env(&cfg);
    let adt3 = spec3.adt.as_ref().unwrap();
    assert!(adt3
        .auth
        .as_ref()
        .unwrap()
        .primary
        .basic_ref()
        .is_some_and(|(u, _)| u == "adtu"));
}

#[test]
fn parse_single_system_implicit_default() {
    let toml = r#"
[systems.a4h]
ashost = "vhcala4h"
sysnr = "00"
client = "001"
[systems.a4h.auth.basic]
user = "dev"
passwd = "pw"
"#;
    let file: SystemsFile = toml::from_str(toml).unwrap();
    let mut specs: Vec<_> = file
        .systems
        .iter()
        .map(|(n, r)| build_spec(n, r).unwrap())
        .collect();
    assert_eq!(specs.len(), 1);
    assert!(!specs[0].is_default);
    // 单系统未标记 → 隐式默认（load_specs 的规则，这里模拟同一分支）
    specs[0].is_default = true;
    assert!(specs[0]
        .conn_params
        .iter()
        .any(|(k, v)| *k == "ASHOST" && v == "vhcala4h"));
    assert!(specs[0]
        .conn_params
        .iter()
        .any(|(k, v)| *k == "USER" && v == "dev"));
    assert_eq!(specs[0].auth.mode(), "basic");
}

#[test]
fn parse_multi_system_with_overrides() {
    let toml = r#"
[systems.a4h]
ashost = "h1"
sysnr = "00"
client = "001"
default = true
[systems.a4h.auth.basic]
user = "u1"
passwd = "p1"

[systems.prd]
ashost = "h2"
sysnr = "10"
client = "100"
pool_size = 4
read_only = true
[systems.prd.auth.basic]
user = "u2"
passwd = "p2"
[systems.prd.adt]
base_url = ""
"#;
    let file: SystemsFile = toml::from_str(toml).unwrap();
    let specs: Vec<_> = file
        .systems
        .iter()
        .map(|(n, r)| build_spec(n, r).unwrap())
        .collect();
    let prd = specs.iter().find(|s| s.name == "prd").unwrap();
    assert_eq!(prd.pool_size, Some(4));
    assert_eq!(prd.read_only, Some(true));
    assert_eq!(
        prd.adt.as_ref().and_then(|a| a.base_url.as_deref()),
        Some("")
    );
    // adt.auth 缺省 → 继承系统级 basic（凭据 u2/p2）
    assert!(prd.adt.as_ref().unwrap().auth.is_none());
    assert!(prd.auth.primary.basic_ref().is_some_and(|(u, _)| u == "u2"));
    assert!(!prd.is_default);
    assert!(specs.iter().find(|s| s.name == "a4h").unwrap().is_default);
}

#[test]
fn conn_passthrough_and_conflicts() {
    let toml = r#"
[systems.lb]
[systems.lb.auth.basic]
user = "u"
passwd = "p"
[systems.lb.conn]
MSHOST = "lb.example.com"
GROUP = "SPACE"
"#;
    let file: SystemsFile = toml::from_str(toml).unwrap();
    let (name, raw) = file.systems.iter().next().unwrap();
    let spec = build_spec(name, raw).unwrap();
    assert!(spec
        .conn_params
        .iter()
        .any(|(k, v)| *k == "MSHOST" && v == "lb.example.com"));

    // 与快捷字段同名 → 报错
    let bad = r#"
[systems.x]
[systems.x.auth.basic]
user = "u"
passwd = "p"
[systems.x.conn]
ashost = "h"
"#;
    let file: SystemsFile = toml::from_str(bad).unwrap();
    let (name, raw) = file.systems.iter().next().unwrap();
    assert!(build_spec(name, raw).is_err());
}

#[test]
fn reject_incomplete_or_bad_names() {
    let mk = |toml: &str| {
        let file: SystemsFile = toml::from_str(toml).unwrap();
        let (name, raw) = file.systems.iter().next().unwrap();
        build_spec(name, raw)
    };
    const BASIC: &str = "[systems.ok.auth.basic]\nuser=\"u\"\npasswd=\"p\"\n";
    // 名字非法（大写）
    assert!(mk(
        "[systems.Bad]\n[BAD.auth.basic]\nuser=\"u\"\npasswd=\"p\"\nashost=\"h\"\nsysnr=\"00\""
    )
    .is_err());
    // 缺 auth 块
    assert!(mk("[systems.ok]\nashost=\"h\"\nsysnr=\"00\"").is_err());
    // auth 块缺 basic
    assert!(mk("[systems.ok]\nashost=\"h\"\nsysnr=\"00\"\n[systems.ok.auth]\nsnc = {}").is_err());
    // ASHOST 无 SYSNR
    assert!(mk(format!("[systems.ok]\nashost=\"h\"\n{BASIC}").as_str()).is_err());
    // 无连接目标
    assert!(mk(format!("[systems.ok]\n{BASIC}").as_str()).is_err());
    // MSHOST 形态合法（无 ashost/sysnr）
    assert!(mk(format!("[systems.ok]\n{BASIC}[systems.ok.conn]\nMSHOST=\"m\"").as_str()).is_ok());
}

#[test]
fn interpolation_expands_and_errors() {
    let _g = ENV_LOCK.lock().unwrap();
    unsafe {
        std::env::set_var("SAP_TEST_PW", "s3cret");
    }
    assert_eq!(
        interpolate("pass${SAP_TEST_PW}!", "ctx").unwrap(),
        "passs3cret!"
    );
    unsafe {
        std::env::remove_var("SAP_TEST_MISSING_VAR_XYZ");
    }
    assert!(interpolate("${SAP_TEST_MISSING_VAR_XYZ}", "ctx").is_err());
    assert!(interpolate("${UNCLOSED", "ctx").is_err());
    // 无插值的值原样返回
    assert_eq!(interpolate("plain", "ctx").unwrap(), "plain");
}

/// 构造测试句柄（lazy 池不触 FFI）。host 决定后端标识。
fn mk_handle(name: &str, host: &str) -> SystemHandle {
    SystemHandle::for_test(name, host, None)
}

#[test]
fn set_connect_error_truncates_on_char_boundary() {
    // 多字节（中文 3 字节/字）长消息按字节截断会切进字符中间——
    // String::truncate 直接 panic（gw3000.log 实证 316 次）。回归护栏。
    let sys = mk_handle("t", "host-t");
    let long = format!("连接失败：{}", "错".repeat(200)); // 200×3=600 字节 > 300
    sys.set_connect_error(Some(long.clone())); // 修复前此处 panic
    let got = sys.connect_error().unwrap();
    assert!(got.len() >= 297, "应保留接近 300 字节的内容: {}", got.len());
    assert!(got.len() <= 303, "300 字节 + 3 字节省略号: {}", got.len());
    assert!(got.ends_with('…'));
}

#[test]
fn probe_due_backoff_schedule() {
    let interval = Duration::from_secs(60);
    let sys = mk_handle("t", "host-t");
    // 健康系统（含前 3 次失败）：每轮都探
    for fails in 0..=PROBE_BACKOFF_AFTER {
        sys.probe_fails.store(fails, Ordering::SeqCst);
        assert!(probe_due(&sys, interval), "fails={fails} 应到期");
    }
    // 失败第 4 次 → 退避 ×2 个周期：刚失败完不到 2 个周期 → 跳过；满 2 个周期 → 到期
    sys.probe_fails
        .store(PROBE_BACKOFF_AFTER + 1, Ordering::SeqCst);
    *sys.probe_last_at.write().unwrap() = Some(std::time::Instant::now());
    assert!(!probe_due(&sys, interval), "×2 退避期内应跳过");
    *sys.probe_last_at.write().unwrap() =
        Some(std::time::Instant::now() - Duration::from_secs(121));
    assert!(probe_due(&sys, interval), "退避期满应到期");
    // 指数增长：第 6 次失败 → ×8；第 7 次起封顶 ×10
    sys.probe_fails
        .store(PROBE_BACKOFF_AFTER + 3, Ordering::SeqCst);
    *sys.probe_last_at.write().unwrap() =
        Some(std::time::Instant::now() - Duration::from_secs(60 * 7));
    assert!(!probe_due(&sys, interval), "×8 退避期内应跳过");
    sys.probe_fails
        .store(PROBE_BACKOFF_AFTER + 4, Ordering::SeqCst);
    *sys.probe_last_at.write().unwrap() =
        Some(std::time::Instant::now() - Duration::from_secs(599));
    assert!(!probe_due(&sys, interval), "封顶 ×10 = 600s 未满应跳过");
    *sys.probe_last_at.write().unwrap() =
        Some(std::time::Instant::now() - Duration::from_secs(601));
    assert!(probe_due(&sys, interval), "封顶期满应到期");
    // 成功复位：fails 归零后立即恢复每轮探测
    sys.probe_fails.store(0, Ordering::SeqCst);
    *sys.probe_last_at.write().unwrap() = Some(std::time::Instant::now());
    assert!(probe_due(&sys, interval), "复位后应到期");
}

#[test]
fn auth_breaker_canary_schedule() {
    let interval = Duration::from_secs(60);
    let sys = mk_handle("t-auth", "host-auth");
    // 第 1 轮被拒：只计数，不熔断，探测走常规节奏
    sys.probe_record_auth_failure();
    assert!(!sys.auth_failed(), "单轮被拒不应熔断");
    assert!(probe_due(&sys, interval), "未熔断时仍按常规节奏到期");
    // 第 2 轮 → 熔断打开
    sys.probe_record_auth_failure();
    assert!(sys.auth_failed(), "连续 2 轮应熔断");
    // 熔断中：金丝雀周期（×10）内跳过，期满复测——退避表被金丝雀覆盖
    *sys.probe_last_at.write().unwrap() = Some(std::time::Instant::now());
    assert!(!probe_due(&sys, interval), "金丝雀周期内应跳过");
    *sys.probe_last_at.write().unwrap() =
        Some(std::time::Instant::now() - Duration::from_secs(60 * AUTH_CANARY_MULT + 1));
    assert!(probe_due(&sys, interval), "金丝雀期满应复测");
    // 金丝雀成功 → 自动解除：计数清零、恢复正常节奏
    sys.probe_record_auth_success();
    assert!(!sys.auth_failed());
    assert_eq!(sys.auth_fails.load(Ordering::SeqCst), 0);
    *sys.probe_last_at.write().unwrap() = Some(std::time::Instant::now());
    assert!(probe_due(&sys, interval), "解除后恢复每轮探测");
    // 管理员通道：reload 立即清除熔断（「我改好了凭据，确认一下」）
    sys.probe_record_auth_failure();
    sys.probe_record_auth_failure();
    assert!(sys.auth_failed());
    sys.reload(&[]);
    assert!(!sys.auth_failed(), "reload 应清除认证熔断");
    assert_eq!(sys.auth_fails.load(Ordering::SeqCst), 0);
}

#[test]
fn record_sysid_same_backend_different_clients_allowed() {
    // 同一物理系统的不同 client 条目（同 ASHOST/SYSNR，CLIENT 不同）读出
    // 同一个 SYSID——仓库对象跨 client、签名必然一致，共享 SDK 描述符
    // 缓存恰好正确，必须放行（登记表是进程级全局，各测试用独立 SYSID
    // 值避免串扰）
    let a = mk_handle("dev001", "vhcala4h");
    let b = mk_handle("dev200", "vhcala4h");
    assert!(a.record_sysid("TS1").is_ok());
    // 同后端同 SYSID → 豁免，不隔离
    assert!(b.record_sysid("TS1").is_ok());
    assert!(!b.is_quarantined());
    assert!(b.check_available().is_ok());
    // 幂等：同句柄重复登记同值直接通过
    assert!(a.record_sysid("TS1").is_ok());
    assert!(b.record_sysid("TS1").is_ok());
}

#[test]
fn record_sysid_cross_backend_conflict_quarantines() {
    // 不同后端共用 SYSID（克隆的开发容器）→ 真冲突：隔离并给出冲突方
    let a = mk_handle("a", "host-a");
    let b = mk_handle("b", "host-b");
    assert!(a.record_sysid("TS2").is_ok());
    let err = b.record_sysid("TS2").unwrap_err();
    assert_eq!(err, "a");
    assert!(b.is_quarantined());
    assert!(b.check_available().is_err());
    assert!(a.check_available().is_ok());
    // 不同 SYSID 正常登记
    let c = mk_handle("c", "host-c");
    assert!(c.record_sysid("TS3").is_ok());
    assert!(!c.is_quarantined());
}

#[test]
fn backend_key_matches_and_differs_correctly() {
    let mk_params = |host: &str, sysnr: &str, client: &str| {
        vec![
            ("ASHOST", host.to_string()),
            ("SYSNR", sysnr.to_string()),
            ("CLIENT", client.to_string()),
            ("USER", "u".to_string()),
            ("PASSWD", "p".to_string()),
        ]
    };
    // 同系统不同 client：同键
    assert_eq!(
        backend_key(&mk_params("vhcala4h", "00", "001")),
        backend_key(&mk_params("vhcala4h", "00", "002"))
    );
    // 大小写/空白不影响
    assert_eq!(
        backend_key(&mk_params("  VHCALA4H ", "00", "001")),
        backend_key(&mk_params("vhcala4h", "00", "001"))
    );
    // 不同系统号/主机：不同键
    assert_ne!(
        backend_key(&mk_params("vhcala4h", "00", "001")),
        backend_key(&mk_params("vhcala4h", "01", "001"))
    );
    assert_ne!(
        backend_key(&mk_params("host-a", "00", "001")),
        backend_key(&mk_params("host-b", "00", "001"))
    );
    // 负载均衡形态：MSHOST+R3NAME
    let lb = vec![
        ("MSHOST", "msg.example.com".to_string()),
        ("R3NAME", "PRD".to_string()),
        ("USER", "u".to_string()),
        ("PASSWD", "p".to_string()),
    ];
    assert_eq!(backend_key(&lb), "lb://msg.example.com/prd");
}

fn mk_spec(name: &str, conn_params: Vec<(&'static str, String)>) -> SystemSpec {
    SystemSpec {
        name: name.into(),
        is_default: false,
        adt_only: false,
        policy: None,
        conn_params,
        auth: AuthConfig {
            primary: AuthPrimary::Basic {
                user: "u".into(),
                passwd: "p".into(),
            },
            snc: None,
        },
        adt: None,
        pool_size: None,
        idle_validate: None,
        request_timeout: None,
        read_only: None,
        passwd_ref: None,
        adt_passwd_ref: None,
    }
}

#[test]
fn adt_derivation_rules() {
    // 无 adt 配置 + 有 ashost → 按 ashost 推导（启用）
    let direct = mk_spec("a", direct_params());
    assert!(build_adt(&direct, Duration::from_secs(5)).is_some());
    // 显式空串 → 禁用
    let mut disabled = direct.clone();
    disabled.adt = Some(AdtConfig {
        base_url: Some(String::new()),
        auth: None,
        tls: None,
    });
    assert!(build_adt(&disabled, Duration::from_secs(5)).is_none());
    // MSHOST 形态（无 ashost）且未配置 adt → 无法推导 → 禁用
    let lb = mk_spec(
        "b",
        vec![
            ("MSHOST", "m".into()),
            ("USER", "u".into()),
            ("PASSWD", "p".into()),
        ],
    );
    assert!(build_adt(&lb, Duration::from_secs(5)).is_none());
    // adt.auth 覆盖（SSO2）生效：base 推导 + 鉴权走票据
    let mut sso2 = mk_spec("c", direct_params());
    sso2.adt = Some(AdtConfig {
        base_url: None,
        auth: Some(AuthConfig {
            primary: AuthPrimary::Sso2 { ticket: "t".into() },
            snc: None,
        }),
        tls: None,
    });
    assert!(build_adt(&sso2, Duration::from_secs(5)).is_some());
}
#[test]
fn replace_remove_and_set_default_mutate_registry() {
    let cfg = test_cfg(vec![]);
    let reg = build_registry(vec![], &cfg);
    let a = mk_handle("a", "h-a");
    let b = mk_handle("b", "h-b");
    reg.add_system(Arc::new(a), false);
    reg.add_system(Arc::new(b), true);
    assert_eq!(reg.default().unwrap().name, "b");

    // 替换默认系统：make_default=false 也必须保持默认指向新句柄
    let a2 = mk_handle("a", "h-a2");
    assert!(reg.replace_system("a", Arc::new(a2), false));
    assert_eq!(reg.default().unwrap().name, "b", "替换 b 无关默认");
    let b2 = mk_handle("b", "h-b2");
    assert!(reg.replace_system("b", Arc::new(b2), false));
    assert_eq!(
        reg.default().unwrap().name,
        "b",
        "默认位系统被替换后默认仍指向新句柄"
    );
    // 同名不存在 → false
    assert!(!reg.replace_system("ghost", Arc::new(mk_handle("ghost", "h-g")), true));

    // 切默认
    reg.set_default("a").unwrap();
    assert_eq!(reg.default().unwrap().name, "a");
    assert!(reg.set_default("ghost").is_err());

    // 移除非默认系统：默认不受影响、order 收缩
    let (removed, was_default) = reg.remove_system("b").unwrap();
    assert_eq!(removed.name, "b");
    assert!(!was_default);
    assert_eq!(reg.names(), vec!["a".to_string()]);
    assert_eq!(reg.default().unwrap().name, "a");
    assert!(reg.remove_system("b").is_none(), "重复移除 → None");

    // 移除默认系统：default 置空（调用方决定提升谁或接受未配置模式）
    let (removed, was_default) = reg.remove_system("a").unwrap();
    assert_eq!(removed.name, "a");
    assert!(was_default);
    assert!(reg.default().is_none());
    assert!(reg.names().is_empty());
}
