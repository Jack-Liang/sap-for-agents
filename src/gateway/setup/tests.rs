use super::*;

/// 环境变量是进程全局态，插值测试需要互斥串行（同 systems.rs 的模式）。
static ENV_LOCK: Mutex<()> = Mutex::new(());

/// 测试用密码：${VAR} 形式（写文件测试同时验证原样落盘不展开）。
const TEST_PW_VAR: &str = "SAP_SETUP_TEST_PW";

/// 最小 AppConfig（systems_file 指向临时目录，测试内各自覆盖）。
fn test_cfg(systems_file: &str) -> crate::config::AppConfig {
    crate::config::AppConfig {
        conn_params: vec![],
        listen_addr: "127.0.0.1:3000".into(),
        pool_size: 2,
        pool_idle_validate: Duration::from_secs(30),
        api_key: None,
        request_timeout: Duration::from_secs(5),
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
        systems_file: systems_file.into(),
        gateway_file: std::env::temp_dir().join("sap-setup-test-gateway.toml"),
        setup_enabled: true,
        setup_force: false,
        open_browser: false,
        lang: "EN".into(),
    }
}

fn sample_raw() -> RawSystem {
    RawSystem {
        ashost: Some("vhcala4h".into()),
        sysnr: Some("00".into()),
        client: Some("001".into()),
        lang: None,
        policy: None,
        auth: Some(crate::systems::AuthRaw {
            basic: Some(crate::systems::BasicRaw {
                user: "dev".into(),
                passwd: format!("${{{}}}", TEST_PW_VAR),
            }),
            sso2: None,
            plugin: None,
            oauth: None,
            snc: None,
        }),
        adt: None,
        default: false,
        pool_size: None,
        idle_validate_secs: None,
        request_timeout_secs: None,
        read_only: None,
        conn: BTreeMap::new(),
    }
}

/// 设插值环境变量并拿互斥锁（build_spec 校验期会真实插值）。
fn lock_and_set_pw() -> std::sync::MutexGuard<'static, ()> {
    let g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    unsafe {
        std::env::set_var(TEST_PW_VAR, "s3cret");
    }
    g
}

#[test]
fn write_creates_file_with_comment_header_and_raw_fields() {
    let _g = lock_and_set_pw();
    let dir = std::env::temp_dir().join(format!("sap-setup-t-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("systems.toml");
    let _ = std::fs::remove_file(&path);
    let cfg = test_cfg(path.to_str().unwrap());

    let raw = sample_raw();
    let spec = crate::systems::build_spec("a4h", &raw).unwrap();
    let persisted_env = write_system_to_toml(&cfg, &spec, &raw, true).unwrap();
    assert!(!persisted_env, "空 conn_params 无 env 合成系统可落盘");

    let content = std::fs::read_to_string(&path).unwrap();
    assert!(
        content.starts_with("# sap_systems.toml"),
        "新文件应带注释头"
    );
    assert!(content.contains("[systems.a4h]"));
    // ${VAR} 原样落盘（插值只发生在连接时，不固化明文）
    assert!(content.contains(&format!("${{{}}}", TEST_PW_VAR)));
    assert!(content.contains("default = true"));
    // 回读可解析（与启动期解析器同一格式）
    let file: crate::systems::SystemsFile = toml::from_str(&content).unwrap();
    assert!(file.systems.contains_key("a4h"));
    let _ = std::fs::remove_file(&path);
}

#[test]
fn write_merges_into_existing_and_demotes_old_default() {
    let _g = lock_and_set_pw();
    let dir = std::env::temp_dir().join(format!("sap-setup-m-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("systems.toml");
    std::fs::write(
        &path,
        "[systems.old]\nashost=\"h1\"\nsysnr=\"00\"\nuser=\"u\"\npasswd=\"p\"\ndefault=true\n",
    )
    .unwrap();
    let cfg = test_cfg(path.to_str().unwrap());

    let raw = sample_raw();
    let spec = crate::systems::build_spec("new", &raw).unwrap();
    write_system_to_toml(&cfg, &spec, &raw, true).unwrap();

    let content = std::fs::read_to_string(&path).unwrap();
    let file: crate::systems::SystemsFile = toml::from_str(&content).unwrap();
    let old = file.systems.get("old").unwrap();
    assert!(!old.default, "旧默认应被降级");
    assert!(file.systems.get("new").unwrap().default);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn write_persists_env_synth_default_on_first_write() {
    // env 合成运行态（有 conn_params、无 toml）首写 → default 系统一并落盘
    let _g = lock_and_set_pw();
    let dir = std::env::temp_dir().join(format!("sap-setup-e-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("systems.toml");
    let _ = std::fs::remove_file(&path);
    let mut cfg = test_cfg(path.to_str().unwrap());
    cfg.conn_params = vec![
        ("ASHOST", "envhost".into()),
        ("SYSNR", "00".into()),
        ("CLIENT", "100".into()),
        ("USER", "u".into()),
        ("PASSWD", "p".into()),
        ("LANG", "EN".into()),
    ];

    let raw = sample_raw();
    let spec = crate::systems::build_spec("a4h", &raw).unwrap();
    let persisted_env = write_system_to_toml(&cfg, &spec, &raw, true).unwrap();
    assert!(persisted_env);

    let content = std::fs::read_to_string(&path).unwrap();
    let file: crate::systems::SystemsFile = toml::from_str(&content).unwrap();
    assert!(
        file.systems.contains_key("default"),
        "env 系统应落盘为 default"
    );
    // 新系统成为默认 → env 系统降级
    assert!(!file.systems.get("default").unwrap().default);
    assert!(file.systems.get("a4h").unwrap().default);
    let d = file.systems.get("default").unwrap();
    assert_eq!(d.ashost.as_deref(), Some("envhost"));
    let _ = std::fs::remove_file(&path);
}

#[test]
fn name_conflicts_and_bad_names_rejected_by_build_spec() {
    let _g = lock_and_set_pw();
    // 同一套校验：非法名（大写）与缺连接目标都过不了 build_spec
    assert!(crate::systems::build_spec("Bad", &sample_raw()).is_err());
    let mut raw = sample_raw();
    raw.ashost = None; // 直连形态缺 ashost → 报错
    assert!(crate::systems::build_spec("ok", &raw).is_err());
    // 负载均衡形态（conn.MSHOST）无需 ashost
    let mut lb = sample_raw();
    lb.ashost = None;
    lb.sysnr = None;
    lb.conn.insert("MSHOST".into(), "msg.example.com".into());
    assert!(crate::systems::build_spec("lb", &lb).is_ok());
}

#[test]
fn toml_remove_keeps_file_until_empty_then_removes_it() {
    let dir = std::env::temp_dir().join(format!("sap-setup-rm-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("systems.toml");
    std::fs::write(
        &path,
        "[systems.a]\nashost=\"h\"\nsysnr=\"00\"\nuser=\"u\"\npasswd=\"p\"\n\
             [systems.b]\nashost=\"h2\"\nsysnr=\"01\"\nuser=\"u\"\npasswd=\"p\"\n",
    )
    .unwrap();
    let cfg = test_cfg(path.to_str().unwrap());

    // 删一个：文件保留、其余条目原样
    let out = remove_system_from_toml(&cfg, "a").unwrap();
    assert_eq!(out, (true, false));
    let content = std::fs::read_to_string(&path).unwrap();
    let file: crate::systems::SystemsFile = toml::from_str(&content).unwrap();
    assert!(file.systems.contains_key("b") && !file.systems.contains_key("a"));

    // 删最后一个：整个文件移除（重启后回到未配置/.env 合成模式）
    let out = remove_system_from_toml(&cfg, "b").unwrap();
    assert_eq!(out, (true, true));
    assert!(!path.exists(), "删空后配置文件应被移除");

    // 文件不存在 / 条目不存在 → (false, false)
    assert_eq!(remove_system_from_toml(&cfg, "b").unwrap(), (false, false));
    std::fs::write(
        &path,
        "[systems.a]\nashost=\"h\"\nsysnr=\"00\"\nuser=\"u\"\npasswd=\"p\"\n",
    )
    .unwrap();
    assert_eq!(
        remove_system_from_toml(&cfg, "ghost").unwrap(),
        (false, false)
    );
    let _ = std::fs::remove_file(&path);
}

#[test]
fn toml_set_default_rewrites_flags_exactly_one() {
    let dir = std::env::temp_dir().join(format!("sap-setup-def-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("systems.toml");
    std::fs::write(
        &path,
        "[systems.a]\nashost=\"h\"\nsysnr=\"00\"\nuser=\"u\"\npasswd=\"p\"\n\
             [systems.b]\nashost=\"h2\"\nsysnr=\"01\"\nuser=\"u\"\npasswd=\"p\"\ndefault=true\n",
    )
    .unwrap();
    let cfg = test_cfg(path.to_str().unwrap());

    // b(default) → a：标志互换
    let changed = set_default_in_toml(&cfg, "a").unwrap();
    assert!(changed);
    let file: crate::systems::SystemsFile =
        toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert!(file.systems["a"].default && !file.systems["b"].default);

    // 已是默认：幂等，文件不动
    assert!(!set_default_in_toml(&cfg, "a").unwrap());

    // 隐式默认（无标志）的单系统：补标志
    let path2 = dir.join("single.toml");
    std::fs::write(
        &path2,
        "[systems.only]\nashost=\"h\"\nsysnr=\"00\"\nuser=\"u\"\npasswd=\"p\"\n",
    )
    .unwrap();
    let cfg2 = test_cfg(path2.to_str().unwrap());
    assert!(set_default_in_toml(&cfg2, "only").unwrap());
    let file: crate::systems::SystemsFile =
        toml::from_str(&std::fs::read_to_string(&path2).unwrap()).unwrap();
    assert!(file.systems["only"].default);

    // 文件不存在 → 无操作
    let cfg3 = test_cfg(dir.join("nope.toml").to_str().unwrap());
    assert!(!set_default_in_toml(&cfg3, "x").unwrap());
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(&path2);
}

#[test]
fn addr_host_loopback_parsing() {
    assert!(super::addr_host_is_loopback("127.0.0.1:3000"));
    assert!(super::addr_host_is_loopback("localhost:3000"));
    assert!(super::addr_host_is_loopback("LOCALHOST:3000"));
    assert!(super::addr_host_is_loopback("[::1]:3000"));
    assert!(super::addr_host_is_loopback("127.8.8.8:9999"));
    // 非回环
    assert!(!super::addr_host_is_loopback("0.0.0.0:3000"));
    assert!(!super::addr_host_is_loopback("10.0.0.5:3000"));
    assert!(!super::addr_host_is_loopback("evil.example.com:3000"));
    assert!(!super::addr_host_is_loopback("192.168.1.2:3000"));
}

#[test]
fn merge_update_keeps_unspecified_fields() {
    let _g = lock_and_set_pw();
    let existing = sample_raw(); // auth.basic 形态：user/passwd(${VAR})
    let body_json = serde_json::json!({
        "auth": {"basic": {"user": "newuser", "passwd": "newpass"}}
    });
    let body: UpdateSystemRequest = serde_json::from_value(body_json).unwrap();
    let merged = merge_update_raw(existing, &body);
    assert_eq!(
        merged.auth.as_ref().unwrap().basic.as_ref().unwrap().user,
        "newuser"
    );
    assert_eq!(
        merged.ashost.as_deref(),
        Some("vhcala4h"),
        "未提供的字段保持原值"
    );
    assert_eq!(
        merged.auth.as_ref().unwrap().basic.as_ref().unwrap().passwd,
        "newpass",
        "auth 块整体替换"
    );

    // conn 整体替换 + default 翻转
    let body2: UpdateSystemRequest = serde_json::from_value(serde_json::json!({
        "conn": {"MSHOST": "m"},
        "default": true,
    }))
    .unwrap();
    let merged2 = merge_update_raw(sample_raw(), &body2);
    assert_eq!(merged2.conn.get("MSHOST").map(String::as_str), Some("m"));
    assert!(merged2.default);
    assert_eq!(merged2.ashost.as_deref(), Some("vhcala4h"));
}
