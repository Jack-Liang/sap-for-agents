//! 真实 SAP 集成测试。
//!
//! 这些测试启动真实 HTTP server（cargo run 子进程），连接真实 SAP 系统，
//! 验证端到端正确性。全部标记 #[ignore]：
//!   - 无 SAP 环境（CI）：`cargo test` 默认跳过
//!   - 有 SAP 环境：`cargo test -- --ignored` 或 `cargo test -- --ignored sap_integration`
//!
//! 用的都是安全只读 RFC（STFC_CONNECTION、RFC_FUNCTION_SEARCH、BAPI_USER_GETLIST），
//! 不会修改 SAP 数据。
//!
//! ⚠️ 运行策略（2026-11-18 实证）：在退化的 A4H trial（ICM 会话抖动）上，
//! ⚠️ 63 个测试马拉松式连跑会让 write-heavy 用例集体撞 ICM "Service cannot
//! ⚠️ be reached"（连 SIGKILL 已改 SIGTERM 排水也扛不住纯写入量）。请分批
//! ⚠️ 串行跑：`--test-threads=1` + 按前缀过滤（如先 objects 再 package 再
//! ⚠️ mcp），批间静默 1-2 分钟；失败用例单独重跑即绿即正确。
//!
//! ⚠️ 容器重启后的稳态窗口（2026-11-20 实证）：热重启后 /ready 75s 即绿、
//! ⚠️ discovery/classrun 正常，但 ADT lock 服务仍有 ~30 分钟稳态期——此窗口
//! ⚠️ 内 write 编排（LOCK 步）返回 ICM 400 "Service cannot be reached"
//! ⚠️ （ADT_LOCK_FAILED 502），而 RFC 探针全绿，极易误判为代码回归。
//! ⚠️ 等窗口过去再跑 write-heavy 用例；或先跑一个 create 探针确认。

mod common;

use common::{alloc_port, ensure_sap_env};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// 启动 server 子进程并等待就绪。
/// 返回 (Child, base_url)。子进程在 Drop 时自动 kill。
struct ServerHandle {
    child: Child,
    base_url: String,
}

impl Drop for ServerHandle {
    fn drop(&mut self) {
        // SIGTERM 优雅停机（网关有 drain 路径：在途请求跑完、ADT 会话随进程
        // 干净收尾）——SIGKILL 会把在途 stateful ADT 会话留成孤儿，trial ICM
        // 被连环孤儿会话拖进 "Service cannot be reached" 写失败抖动（2026-11-18
        // 实证：全套件连跑两次即触发）。SIGTERM 后短暂等待，仍存活才 SIGKILL。
        #[cfg(unix)]
        {
            let _ = Command::new("kill")
                .arg("-TERM")
                .arg(self.child.id().to_string())
                .output();
        }
        #[cfg(not(unix))]
        {
            let _ = self.child.kill();
        }
        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) => std::thread::sleep(Duration::from_millis(100)),
                Err(_) => break,
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start_server() -> ServerHandle {
    start_server_with_env(&[])
}

/// 启动 server 子进程并等待就绪，可注入额外环境变量（如 `SAP_API_KEY` 测认证）。
fn start_server_with_env(extra: &[(&str, &str)]) -> ServerHandle {
    ensure_sap_env();
    let port = alloc_port();
    let base_url = format!("http://127.0.0.1:{}", port);
    let listen_addr = format!("127.0.0.1:{}", port);

    // 找到项目根目录的 target/debug/sap_for_agents（或用 cargo run）
    let manifest_dir = env!("CARGO_MANIFEST_DIR");
    let bin_debug = format!("{}/target/debug/sap_for_agents", manifest_dir);
    let bin_release = format!("{}/target/release/sap_for_agents", manifest_dir);

    let (mut cmd, bin_exists) = if std::path::Path::new(&bin_debug).exists() {
        (Command::new(&bin_debug), true)
    } else if std::path::Path::new(&bin_release).exists() {
        (Command::new(&bin_release), true)
    } else {
        // fallback: cargo run
        (
            {
                let mut c = Command::new("cargo");
                c.args(["run", "--quiet"]);
                c
            },
            false,
        )
    };

    cmd.env("SAP_LISTEN_ADDR", &listen_addr)
        .env("RUST_LOG", "warn") // 减少日志噪音
        // 封闭运行态：屏蔽仓库根的真实 sap_systems.toml / sap_gateway.toml
        //（v0.20 起 toml 优先于 env——不屏蔽的话默认系统会变成 toml 里的
        // 非测试系统（如 ed1），所有 RFC/ADT 测试对不上目标）。
        // 同时生成单系统 "a4h" 的临时 toml：套件里 /api/s/a4h 作用域测试
        // 依赖这个名字；密码走 ${SAP_PASSWD} 插值（不落明文）。
        .env(
            "SAP_GATEWAY_FILE",
            format!("/tmp/sfa-it-gateway-{}.toml", port),
        )
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    {
        let systems_path = format!("/tmp/sfa-it-systems-{}.toml", port);
        let ashost = std::env::var("SAP_ASHOST").unwrap_or_else(|_| "localhost".into());
        let sysnr = std::env::var("SAP_SYSNR").unwrap_or_else(|_| "00".into());
        let client = std::env::var("SAP_CLIENT").unwrap_or_else(|_| "001".into());
        let user = std::env::var("SAP_USER").unwrap_or_else(|_| "DEVELOPER".into());
        std::fs::write(
            &systems_path,
            format!(
                "[systems.a4h]\nashost = \"{}\"\nsysnr = \"{}\"\nclient = \"{}\"\ndefault = true\n\n[systems.a4h.auth.basic]\nuser = \"{}\"\npasswd = \"${{SAP_PASSWD}}\"\n",
                ashost, sysnr, client, user
            ),
        )
        .expect("写临时 systems toml 失败");
        cmd.env("SAP_SYSTEMS_FILE", &systems_path);
    }
    for (k, v) in extra {
        cmd.env(k, v);
    }

    if !bin_exists {
        cmd.current_dir(manifest_dir);
    }

    let child = cmd.spawn().expect("启动 server 失败");
    let handle = ServerHandle { child, base_url };

    // 等待 server 就绪（轮询 /health，最多 30 秒）
    let deadline = Instant::now() + Duration::from_secs(30);
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    loop {
        if Instant::now() > deadline {
            panic!("server 启动超时（30s）");
        }
        if let Ok(resp) = client.get(format!("{}/health", handle.base_url)).send() {
            if resp.status().is_success() {
                return handle;
            }
        }
        std::thread::sleep(Duration::from_millis(300));
    }
}

/// HTTP 客户端（复用连接，超时 30s）
fn http_client() -> reqwest::blocking::Client {
    reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .unwrap()
}

// ========================================================================
// 连接与基础调用
// ========================================================================

#[test]
#[ignore]
fn health_check_works() {
    let _s = start_server();
    let resp = http_client()
        .get(format!("{}/health", _s.base_url))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().unwrap();
    assert_eq!(body["status"], "ok");
}

#[test]
#[ignore]
fn ready_returns_sap_ok() {
    // readiness 探针：借连接池调 RFC_PING，SAP 可达时应 200。
    let _s = start_server();
    let resp = http_client()
        .get(format!("{}/ready", _s.base_url))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200, "SAP 可达时 /ready 应返回 200");
    let body: serde_json::Value = resp.json().unwrap();
    assert_eq!(body["status"], "ready");
    assert_eq!(body["sap"], "ok");
}

#[test]
#[ignore]
fn version_endpoint_reports_gateway_and_sap() {
    // /api/version：本地部分秒回 + SAP 块（RFC_SYSTEM_INFO 懒加载缓存）
    let _s = start_server();
    let client = http_client();

    let resp = client
        .get(format!("{}/api/version", _s.base_url))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().unwrap();
    assert_eq!(body["name"], "sap-for-agents");
    assert_eq!(body["version"], env!("CARGO_PKG_VERSION"));
    for k in ["auth", "read_only", "adt"] {
        assert!(
            body["capabilities"][k].is_boolean(),
            "capabilities.{k} 应为布尔: {body}"
        );
    }
    // SAP 可达时应给出系统信息（sysid/release 非空，client 来自启动配置）
    assert!(body["sap"].is_object(), "SAP 可达时 sap 块应有值: {body}");
    assert!(!body["sap"]["sysid"].as_str().unwrap_or("").is_empty());
    assert!(!body["sap"]["release"].as_str().unwrap_or("").is_empty());
    let expect_client = std::env::var("SAP_CLIENT").unwrap_or_default();
    assert_eq!(body["sap"]["client"], expect_client);

    // 第二次调用走缓存，形状不变（sap_error 不应出现）
    let resp2 = client
        .get(format!("{}/api/version", _s.base_url))
        .send()
        .unwrap();
    let body2: serde_json::Value = resp2.json().unwrap();
    assert!(body2["sap"].is_object());
    assert!(body2["sap_error"].is_null());
}

#[test]
#[ignore]
fn version_stays_public_when_auth_enabled() {
    // 设了 SAP_API_KEY：/api/version 仍免鉴权（Agent 需在拿到 token 前
    // 知道 capabilities.auth），且如实上报 auth=true
    let _s = start_server_with_env(&[("SAP_API_KEY", "test-secret")]);
    let resp = http_client()
        .get(format!("{}/api/version", _s.base_url))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200, "认证开启时 /api/version 仍应公开");
    let body: serde_json::Value = resp.json().unwrap();
    assert_eq!(body["capabilities"]["auth"], true);
}

#[test]
#[ignore]
fn api_requires_token_when_key_set() {
    // 启动带 SAP_API_KEY 的 server：/api/* 应要求 Bearer token，探针免鉴权。
    let _s = start_server_with_env(&[("SAP_API_KEY", "test-secret")]);
    let client = http_client();

    // 1. /api/* 无 token → 401（认证层拦截，不触达 SAP）
    let resp = client
        .get(format!("{}/api/functions/STFC_CONNECTION", _s.base_url))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 401, "设了 key 后 /api 无 token 应 401");

    // 2. /api/* 带正确 token → 200（放行后触达 SAP 拉元数据）
    let resp = client
        .get(format!("{}/api/functions/STFC_CONNECTION", _s.base_url))
        .bearer_auth("test-secret")
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200, "正确 Bearer token 应放行");

    // 3. 探针始终免鉴权（编排系统探针不便带 token）
    let h = client
        .get(format!("{}/health", _s.base_url))
        .send()
        .unwrap();
    assert_eq!(h.status(), 200, "/health 始终免鉴权");
    let r = client.get(format!("{}/ready", _s.base_url)).send().unwrap();
    assert_eq!(r.status(), 200, "/ready 始终免鉴权");
}

#[test]
#[ignore]
fn stfc_connection_echo_roundtrip() {
    let _s = start_server();
    let payload = serde_json::json!({
        "func_name": "STFC_CONNECTION",
        "inputs": {"REQUTEXT": "hello_integration_test"},
        "string_outputs": {"ECHOTEXT": {"max_len": 255}, "RESPTEXT": {"max_len": 255}}
    });
    let resp = http_client()
        .post(format!("{}/api/rfc", _s.base_url))
        .json(&payload)
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200, "STFC_CONNECTION 应成功");
    let body: serde_json::Value = resp.json().unwrap();
    assert_eq!(body["func"], "STFC_CONNECTION");
    // ECHOTEXT 应回显 REQUTEXT
    let echo = body["scalars"]["ECHOTEXT"].as_str().unwrap_or("");
    assert!(
        echo.contains("hello_integration_test"),
        "ECHOTEXT 应回显输入文本，实际: {}",
        echo
    );
    // RESPTEXT 应非空（通常是 SAP 系统信息）
    assert!(!body["scalars"]["RESPTEXT"]
        .as_str()
        .unwrap_or("")
        .is_empty());
}

// ========================================================================
// 元数据端点
// ========================================================================

#[test]
#[ignore]
fn function_interface_returns_params() {
    let _s = start_server();
    let resp = http_client()
        .get(format!("{}/api/functions/STFC_CONNECTION", _s.base_url))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().unwrap();
    assert_eq!(body["name"], "STFC_CONNECTION");
    let params = body["params"].as_array().expect("params 应是数组");
    assert!(!params.is_empty(), "STFC_CONNECTION 应有参数");
    // 应包含 REQUTEXT（import）和 ECHOTEXT/RESPTEXT（export）
    let names: Vec<&str> = params
        .iter()
        .map(|p| p["name"].as_str().unwrap_or(""))
        .collect();
    assert!(
        names.contains(&"REQUTEXT"),
        "参数应含 REQUTEXT, 实际 {:?}",
        names
    );
}

#[test]
#[ignore]
fn function_search_finds_stfc() {
    let _s = start_server();
    let payload = serde_json::json!({
        "pattern": "STFC_*",
        "max_results": 10
    });
    let resp = http_client()
        .post(format!("{}/api/functions/search", _s.base_url))
        .json(&payload)
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().unwrap();
    let functions = body["functions"].as_array().expect("functions 应是数组");
    assert!(!functions.is_empty(), "STFC_* 应至少匹配 STFC_CONNECTION");
    let names: Vec<&str> = functions
        .iter()
        .map(|f| f["name"].as_str().unwrap_or(""))
        .collect();
    assert!(
        names.iter().any(|n| n.contains("STFC")),
        "应匹配到 STFC 开头的函数, 实际 {:?}",
        names
    );
}

#[test]
#[ignore]
fn ddic_type_bapiret2_has_fields() {
    let _s = start_server();
    let resp = http_client()
        .get(format!("{}/api/ddic/type/BAPIRET2", _s.base_url))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().unwrap();
    let fields = body["fields"].as_array().expect("fields 应是数组");
    assert!(!fields.is_empty(), "BAPIRET2 应有字段");
    let names: Vec<&str> = fields
        .iter()
        .map(|f| f["name"].as_str().unwrap_or(""))
        .collect();
    assert!(
        names.contains(&"TYPE"),
        "BAPIRET2 应含 TYPE 字段, 实际 {:?}",
        names
    );
    assert!(
        names.contains(&"MESSAGE"),
        "BAPIRET2 应含 MESSAGE 字段, 实际 {:?}",
        names
    );
}

#[test]
#[ignore]
fn ddic_field_semantics_has_fixed_values() {
    let _s = start_server();
    let resp = http_client()
        .get(format!("{}/api/ddic/field/BAPIRET2/TYPE", _s.base_url))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().unwrap();
    assert_eq!(body["field"], "TYPE");
    // TYPE 字段应返回语义元数据（data_element / domain / description 至少其一非空）
    let has_semantics = !body["data_element"].as_str().unwrap_or("").is_empty()
        || !body["domain"].as_str().unwrap_or("").is_empty()
        || !body["description"].as_str().unwrap_or("").is_empty();
    assert!(has_semantics, "TYPE 字段应返回语义元数据, 实际: {}", body);
    // fixed_values 可能为空（固定值在域级别，非所有系统都暴露），不强制断言
}

#[test]
#[ignore]
fn function_doc_returns_text() {
    let _s = start_server();
    let resp = http_client()
        .get(format!("{}/api/functions/STFC_CONNECTION/doc", _s.base_url))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().unwrap();
    assert_eq!(body["name"], "STFC_CONNECTION");
    // parameter_docs 是数组（可能为空——取决于该函数是否有 parameterText）
    assert!(
        body["parameter_docs"].is_array(),
        "parameter_docs 应为数组, 实际: {}",
        body["parameter_docs"]
    );
    // 响应体应包含 short_text 或 long_text 或 warning 之一
    // （不同系统/函数的文档覆盖度不同，至少字段语义存在即可）
    assert!(
        body.get("short_text").is_some()
            || body.get("long_text").is_some()
            || body.get("warning").is_some(),
        "文档响应应含 short_text/long_text/warning 之一, 实际: {}",
        body
    );
}

// ========================================================================
// 错误处理与状态码
// ========================================================================

#[test]
#[ignore]
fn nonexistent_function_returns_404() {
    let _s = start_server();
    let payload = serde_json::json!({
        "func_name": "Z_NONEXISTENT_FAKE_FUNC_12345",
        "string_outputs": {"X": {"max_len": 255}}
    });
    let resp = http_client()
        .post(format!("{}/api/rfc", _s.base_url))
        .json(&payload)
        .send()
        .unwrap();
    // 不存在的函数：SAP 可能返回 NOT_FOUND(404) 或 ABAP_EXCEPTION(400)，
    // 取决于系统版本。两者都是"调用未成功"，接受任一。
    assert!(
        resp.status() == 404 || resp.status() == 400 || resp.status() == 500,
        "不存在函数应返回 4xx/5xx, 实际 {}",
        resp.status()
    );
    let body: serde_json::Value = resp.json().unwrap_or_default();
    assert!(body["error"]["message"].is_string(), "应有错误消息");
}

#[test]
#[ignore]
fn invalid_func_name_returns_400() {
    let _s = start_server();
    // func_name 含非法字符 → 输入校验拦截 → 400
    let payload = serde_json::json!({
        "func_name": "FOO;DROP TABLE",
        "string_outputs": {"X": {"max_len": 255}}
    });
    let resp = http_client()
        .post(format!("{}/api/rfc", _s.base_url))
        .json(&payload)
        .send()
        .unwrap();
    assert_eq!(resp.status(), 400, "非法 func_name 应返回 400");
    let body: serde_json::Value = resp.json().unwrap_or_default();
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("非法字符"),
        "错误信息应含'非法字符', 实际: {}",
        body
    );
}

// ========================================================================
// read_return + table_outputs
// ========================================================================

#[test]
#[ignore]
fn bapi_user_getlist_with_return() {
    let _s = start_server();
    let payload = serde_json::json!({
        "func_name": "BAPI_USER_GETLIST",
        "table_outputs": {
            "USERLIST": [
                {"name": "USERNAME", "max_len": 12}
            ]
        },
        "read_return": true
    });
    let resp = http_client()
        .post(format!("{}/api/rfc", _s.base_url))
        .json(&payload)
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200, "BAPI_USER_GETLIST 应成功");
    let body: serde_json::Value = resp.json().unwrap();
    // 应返回 USERLIST 表（可能为空数组，但键应存在）
    assert!(
        body["tables"].get("USERLIST").is_some(),
        "应返回 USERLIST 表"
    );
    // read_return=true，return_table 应存在（即使为 null 也合理——无消息）
}

#[test]
#[ignore]
fn table_outputs_auto_preserves_numeric_type() {
    let _s = start_server();
    // BAPI_USER_GETLIST 的 USERLIST 表没有明显的 INT 字段，
    // 但用 auto:true 读 USERNAME 仍应是字符串。这里验证 auto 模式不破坏正常读取。
    let payload = serde_json::json!({
        "func_name": "BAPI_USER_GETLIST",
        "table_outputs": {
            "USERLIST": [
                {"name": "USERNAME", "auto": true}
            ]
        }
    });
    let resp = http_client()
        .post(format!("{}/api/rfc", _s.base_url))
        .json(&payload)
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().unwrap();
    let userlist = body["tables"]["USERLIST"].as_array();
    if let Some(rows) = userlist {
        if !rows.is_empty() {
            // USERNAME 字段应存在且是字符串（CHAR 类型走 chars）
            let username = &rows[0]["USERNAME"];
            assert!(
                username.is_string() || username.is_null(),
                "USERNAME 应为字符串, 实际: {}",
                username
            );
        }
    }
}

// ========================================================================
// 并发
// ========================================================================

#[test]
#[ignore]
fn concurrent_calls_dont_deadlock() {
    let _s = start_server();
    let url = format!("{}/api/rfc", _s.base_url);
    let payload = serde_json::json!({
        "func_name": "STFC_CONNECTION",
        "inputs": {"REQUTEXT": "concurrent"},
        "string_outputs": {"ECHOTEXT": {"max_len": 255}}
    });

    // 8 个并发线程（= 默认连接池大小），每个发 3 次请求
    let threads: Vec<_> = (0..8)
        .map(|_| {
            let url = url.clone();
            let payload = payload.clone();
            std::thread::spawn(move || {
                let client = http_client();
                let mut ok = 0;
                for _ in 0..3 {
                    let resp = client.post(&url).json(&payload).send().unwrap();
                    if resp.status() == 200 {
                        ok += 1;
                    }
                }
                ok
            })
        })
        .collect();

    let total_ok: u32 = threads.into_iter().map(|t| t.join().unwrap()).sum();
    assert_eq!(
        total_ok, 24,
        "8 线程 × 3 请求应全部成功，实际 {} / 24",
        total_ok
    );
}

// ========================================================================
// ADT REST 代理（/api/adt/**）

#[test]
#[ignore]
fn adt_proxy_forwards_dump_list() {
    let _s = start_server();
    // ADT dump 列表是标准 GET 资源；透传成功 = 200 + Atom feed 内容
    let resp = http_client()
        .get(format!("{}/api/adt/runtime/dumps", _s.base_url))
        .header("Accept", "*/*")
        .send()
        .unwrap();
    assert_eq!(
        resp.status(),
        200,
        "ADT 代理应透传 200，实际 {}",
        resp.status()
    );
    let body = resp.text().unwrap();
    assert!(
        body.contains("atom:feed") || body.contains("atom:entry"),
        "响应应是 ADT dump Atom feed"
    );
}

#[test]
#[ignore]
fn adt_proxy_rejects_traversal() {
    let _s = start_server();
    // %2e%2e 解码后构成 .. 段 → 网关侧 400，不应转发到 ICF
    let resp = http_client()
        .get(format!("{}/api/adt/runtime/..%2F..%2Fetc", _s.base_url))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 400, "路径穿越应被网关拦截");
    let body: serde_json::Value = resp.json().unwrap_or_default();
    assert_eq!(body["error"]["key"], "ADT_PATH_INVALID");
}

#[test]
#[ignore]
fn adt_proxy_passes_through_adt_status() {
    let _s = start_server();
    // discovery 资源要求特定 Accept；带错误 Accept 调用 → ICF 的 406 应原样透传
    let resp = http_client()
        .get(format!("{}/api/adt/discovery", _s.base_url))
        .header("Accept", "application/xml")
        .send()
        .unwrap();
    assert_eq!(resp.status(), 406, "ADT 自身状态码应透传");
}

// ========================================================================
// 结构化 ST22 转储（/api/dumps**）
// ========================================================================

#[test]
#[ignore]
fn dumps_list_returns_structured_entries() {
    let _s = start_server();
    let resp = http_client()
        .get(format!("{}/api/dumps?limit=5", _s.base_url))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().unwrap();
    let dumps = body["dumps"].as_array().expect("dumps 应为数组");
    assert_eq!(body["count"].as_u64().unwrap(), dumps.len() as u64);
    // 环境可能无转储（count=0 合法）；有转储时每条必须有结构化字段
    if let Some(first) = dumps.first() {
        let key = first["key"].as_str().expect("dump 应有 key");
        assert!(!key.is_empty(), "key 非空（detail 端点依赖它）");
        assert!(first["error_type"].is_string(), "应有 error_type");
        assert!(first["at"].is_string(), "应有时间戳 at");
    }
}

#[test]
#[ignore]
fn dumps_grouped_sorts_by_count_desc() {
    let _s = start_server();
    let resp = http_client()
        .get(format!("{}/api/dumps/grouped", _s.base_url))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().unwrap();
    let groups = body["groups"].as_array().expect("groups 应为数组");
    assert_eq!(body["count"].as_u64().unwrap(), groups.len() as u64);
    // 组数 >=2 时验证按 count 降序（并列按最近时间，不测并列细节）
    let counts: Vec<u64> = groups.iter().filter_map(|g| g["count"].as_u64()).collect();
    assert_eq!(counts.len(), groups.len(), "每组都应有 count");
    let mut sorted = counts.clone();
    sorted.sort_unstable_by(|a, b| b.cmp(a));
    assert_eq!(counts, sorted, "groups 应按 count 降序");
    for g in groups {
        assert!(g["latest_key"].is_string(), "每组应有 latest_key");
    }
}

#[test]
#[ignore]
fn dumps_detail_uses_key_from_list() {
    let _s = start_server();
    let list: serde_json::Value = http_client()
        .get(format!("{}/api/dumps?limit=1", _s.base_url))
        .send()
        .unwrap()
        .json()
        .unwrap();
    let Some(first) = list["dumps"].as_array().and_then(|a| a.first()) else {
        return; // 环境无转储，跳过（结构由上面的列表测试覆盖）
    };
    let key = first["key"].as_str().unwrap();
    // key 本身含 %20 等已编码序列，原样拼进路径
    let resp = http_client()
        .get(format!("{}/api/dumps/{}/detail", _s.base_url, key))
        .send()
        .unwrap();
    // 200 = 解析出结构化详情；404 = 转储已被清或版本过老无 detail 资源（7.50）
    let status = resp.status();
    assert!(
        status == 200 || status == 404,
        "detail 应返回 200 或 404，实际 {status}"
    );
    if status == 200 {
        let body: serde_json::Value = resp.json().unwrap();
        assert!(body["error_type"].is_string(), "detail 应有 error_type");
        assert!(body["stack"].is_array(), "detail 应有 stack 数组");
    }
}

// ========================================================================
// 源码读取（/api/functions/{name}/source、/api/programs/{name}/source）
// ========================================================================

#[test]
#[ignore]
fn function_source_returns_lines_and_via() {
    let _s = start_server();
    let resp = http_client()
        .get(format!(
            "{}/api/functions/STFC_CONNECTION/source",
            _s.base_url
        ))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().unwrap();
    let lines = body["lines"].as_array().expect("lines 应为数组");
    assert!(!lines.is_empty(), "源码不应为空");
    let via = body["source_via"].as_str().expect("应有 source_via");
    assert!(
        via == "rfc" || via == "adt",
        "source_via 应标明来源渠道，实际 {via}"
    );
    let first = lines[0].as_str().unwrap().to_lowercase();
    assert!(
        first.contains("stfc_connection"),
        "首行应是函数头，实际: {first}"
    );
}

#[test]
#[ignore]
fn function_source_prologue_inlines_dependencies() {
    let _s = start_server();
    // BAPI_TRANSACTION_COMMIT 内部 CALL FUNCTION BALW_BAPIRETURN_GET2，
    // 是所有版本都稳定的经典依赖，适合验证 prologue 内联
    let resp = http_client()
        .get(format!(
            "{}/api/functions/BAPI_TRANSACTION_COMMIT/source?prologue=true",
            _s.base_url
        ))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().unwrap();
    let prologue = &body["prologue"];
    assert!(prologue.is_object(), "应返回 prologue 对象");
    let text = prologue["text"].as_str().expect("prologue 应有 text");
    assert!(
        text.contains("FUNCTION"),
        "prologue.text 应内联被调函数签名块，实际: {}",
        &text[..text.len().min(120)]
    );
}

#[test]
#[ignore]
fn program_source_returns_lines_and_via() {
    let _s = start_server();
    // SAPLSTFC = 标准函数组 STFC 的主程序，RFC 可用的系统必有
    let resp = http_client()
        .get(format!("{}/api/programs/SAPLSTFC/source", _s.base_url))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().unwrap();
    let lines = body["lines"].as_array().expect("lines 应为数组");
    assert!(!lines.is_empty(), "程序源码不应为空");
    let via = body["source_via"].as_str().expect("应有 source_via");
    assert!(via == "rfc" || via == "adt");
}

// ========================================================================
// 透明表读取（POST /api/table/read）
// ========================================================================

#[test]
#[ignore]
fn table_read_t000_clients() {
    let _s = start_server();
    // T000（集团表）任何系统都有、行数个位数，是最安全的探针表
    let resp = http_client()
        .post(format!("{}/api/table/read", _s.base_url))
        .json(&serde_json::json!({
            "table": "T000",
            "fields": ["MANDT", "MTEXT"],
            "rowcount": 3
        }))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().unwrap();
    assert_eq!(body["table"], "T000");
    let rows = body["rows"].as_array().expect("rows 应为数组");
    assert!(!rows.is_empty(), "T000 至少一行");
    assert_eq!(body["count"].as_u64().unwrap(), rows.len() as u64);
    for row in rows {
        assert!(row["MANDT"].is_string(), "字段值应为字符串");
        assert!(row["MTEXT"].is_string());
    }
}

#[test]
#[ignore]
fn table_read_rejects_empty_fields() {
    let _s = start_server();
    let resp = http_client()
        .post(format!("{}/api/table/read", _s.base_url))
        .json(&serde_json::json!({"table": "T000", "fields": []}))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 400);
    let body: serde_json::Value = resp.json().unwrap();
    assert_eq!(body["error"]["key"], "FIELDS_EMPTY");
}

// ========================================================================
// 语法检查（POST /api/objects/{type}/{name}/syntax，不落库）
// ========================================================================

#[test]
#[ignore]
fn objects_syntax_reports_error_lines() {
    let _s = start_server();
    // 锚在不存在的 Z 名上：ADT 按虚拟对象检查，干扰告警最少（不落库）
    let resp = http_client()
        .post(format!(
            "{}/api/objects/prog/ZSYNTAX_PROBE/syntax",
            _s.base_url
        ))
        .json(&serde_json::json!({"source": "REPORT zsyntax_probe.\nWRIT 1."}))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().unwrap();
    let issues = body["issues"].as_array().expect("issues 应为数组");
    let has_error = issues
        .iter()
        .any(|i| i["severity"] == "E" && i["line"].as_u64().unwrap_or(0) >= 1);
    assert!(has_error, "WRIT 拼写错应报 E 级问题，实际: {issues:?}");
}

#[test]
#[ignore]
fn objects_syntax_clean_source_has_no_errors() {
    let _s = start_server();
    // 注意锚点选可执行程序语义：F 类型主程序（如 SAPLSTFC）顶层 WRITE 会报
    // 「Statement is not accessible」E，与源码本身无关；Z 名 = type 1 语义
    let resp = http_client()
        .post(format!(
            "{}/api/objects/prog/ZSYNTAX_PROBE/syntax",
            _s.base_url
        ))
        .json(&serde_json::json!({"source": "REPORT zsyntax_probe.\nWRITE 1."}))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().unwrap();
    let issues = body["issues"].as_array().expect("issues 应为数组");
    assert!(
        issues.iter().all(|i| i["severity"] != "E"),
        "合法源码不应有 E 级问题（W 允许），实际: {issues:?}"
    );
}

// ========================================================================
// 只读模式（SAP_READ_ONLY=1）
// ========================================================================

#[test]
#[ignore]
fn read_only_blocks_object_writes_but_allows_syntax() {
    let _s = start_server_with_env(&[("SAP_READ_ONLY", "1")]);
    // PUT 全量写 → 403 READ_ONLY
    let resp = http_client()
        .put(format!("{}/api/objects/prog/ZRO_TEST/source", _s.base_url))
        .json(&serde_json::json!({"source": "REPORT zro_test.\nWRITE 1."}))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 403, "只读模式应拦 PUT source");
    let body: serde_json::Value = resp.json().unwrap();
    assert_eq!(body["error"]["key"], "READ_ONLY");
    // POST replace → 403
    let resp = http_client()
        .post(format!("{}/api/objects/prog/ZRO_TEST/replace", _s.base_url))
        .json(&serde_json::json!({"old_string": "A", "new_string": "B"}))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 403, "只读模式应拦 replace");
    // POST syntax（不落库）→ 照常工作
    let resp = http_client()
        .post(format!("{}/api/objects/prog/ZRO_TEST/syntax", _s.base_url))
        .json(&serde_json::json!({"source": "REPORT zro_test.\nWRITE 1."}))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200, "syntax 不落库，只读模式应放行");
}

#[test]
#[ignore]
fn read_only_blocks_adt_writes_but_passes_reads() {
    let _s = start_server_with_env(&[("SAP_READ_ONLY", "1")]);
    // ADT 写方法 → 403 READ_ONLY（网关侧拦截，不转发到 ICF）
    let resp = http_client()
        .post(format!(
            "{}/api/adt/oo/classes/zcl_ro_test/source/main",
            _s.base_url
        ))
        .header("Content-Type", "text/plain")
        .body("class")
        .send()
        .unwrap();
    assert_eq!(resp.status(), 403, "只读模式应拦 ADT POST");
    let body: serde_json::Value = resp.json().unwrap();
    assert_eq!(body["error"]["key"], "READ_ONLY");
    // ADT 读方法照常透传
    let resp = http_client()
        .get(format!("{}/api/adt/runtime/dumps", _s.base_url))
        .header("Accept", "*/*")
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200, "只读模式不应影响 ADT 读");
}

#[test]
#[ignore]
fn read_only_keeps_rfc_and_reads_working() {
    let _s = start_server_with_env(&[("SAP_READ_ONLY", "1")]);
    // /api/rfc 明确不在拦截范围（RFC 无法可靠区分读写），读取类端点照常
    let resp = http_client()
        .post(format!("{}/api/rfc", _s.base_url))
        .json(&serde_json::json!({"func_name": "RFC_PING"}))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200, "只读模式不应拦 /api/rfc");
    let resp = http_client()
        .get(format!("{}/api/functions/STFC_CONNECTION", _s.base_url))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200, "只读模式不应拦接口查看");
}

#[test]
#[ignore]
fn idle_connection_validated_on_checkout() {
    // 阈值压到 1s：睡 2s 后借出必然走 ping 校验路径，校验通过则调用照常成功
    let _s = start_server_with_env(&[("SAP_POOL_IDLE_VALIDATE_SECS", "1")]);
    let r1: serde_json::Value = http_client()
        .post(format!("{}/api/rfc", _s.base_url))
        .json(&serde_json::json!({"func_name": "RFC_PING"}))
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(r1["func"], "RFC_PING");
    std::thread::sleep(std::time::Duration::from_secs(2));
    let r2 = http_client()
        .post(format!("{}/api/rfc", _s.base_url))
        .json(&serde_json::json!({
            "func_name": "STFC_CONNECTION",
            "inputs": {"REQUTEXT": "after idle validate"}
        }))
        .send()
        .unwrap();
    assert_eq!(
        r2.status(),
        200,
        "空闲超阈值后借出（先 ping 校验）应照常成功"
    );
}

// ========================================================================
// OpenAPI 规范与类型化调用（/openapi.json、/api/openapi、{name}/invoke）
// ========================================================================

#[test]
#[ignore]
fn openapi_json_returns_valid_spec() {
    let _s = start_server();
    let resp = http_client()
        .get(format!("{}/openapi.json", _s.base_url))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200, "公开规范应免鉴权可访问");
    let body: serde_json::Value = resp.json().unwrap();
    assert_eq!(body["openapi"], "3.0.3");
    assert!(body["paths"]["/api/rfc"].is_object(), "应含通用调用端点");
    assert!(
        body["paths"]["/api/functions/{name}/source"].is_object(),
        "应含源码端点"
    );
}

#[test]
#[ignore]
fn openapi_dynamic_generates_typed_operations() {
    let _s = start_server();
    let resp = http_client()
        .get(format!(
            "{}/api/openapi?functions=STFC_CONNECTION,BAPI_USER_GETLIST",
            _s.base_url
        ))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200);
    let spec: serde_json::Value = resp.json().unwrap();
    // STFC_CONNECTION 的类型化 operation 存在，REQUTEXT 已展开
    let op = &spec["paths"]["/api/functions/STFC_CONNECTION/invoke"]["post"];
    assert!(op.is_object(), "应生成类型化 operation");
    let inputs =
        &op["requestBody"]["content"]["application/json"]["schema"]["properties"]["inputs"];
    assert_eq!(inputs["properties"]["REQUTEXT"]["type"], "string");
    // BAPI 的输出表进 table_outputs 提示
    let bapi = &spec["paths"]["/api/functions/BAPI_USER_GETLIST/invoke"]["post"];
    assert!(
        bapi["requestBody"]["content"]["application/json"]["schema"]["properties"]["table_outputs"]
            ["example"]["USERLIST"]
            .is_array(),
        "USERLIST 输出表应有示例"
    );
}

#[test]
#[ignore]
fn openapi_dynamic_rejects_bad_requests() {
    let _s = start_server();
    // 空列表 → 400
    let resp = http_client()
        .get(format!("{}/api/openapi?functions=,,", _s.base_url))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 400);
    // 超过 50 个 → 400
    let many = (0..51).map(|_| "RFC_PING").collect::<Vec<_>>().join(",");
    let resp = http_client()
        .get(format!("{}/api/openapi?functions={}", _s.base_url, many))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 400);
}

#[test]
#[ignore]
fn function_invoke_endpoint_roundtrip() {
    let _s = start_server();
    // 函数名来自路径，body 免填 func_name
    let resp = http_client()
        .post(format!(
            "{}/api/functions/STFC_CONNECTION/invoke",
            _s.base_url
        ))
        .json(&serde_json::json!({
            "inputs": {"REQUTEXT": "typed invoke"},
            "string_outputs": {"ECHOTEXT": 135}
        }))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().unwrap();
    assert_eq!(body["func"], "STFC_CONNECTION");
    assert_eq!(body["scalars"]["ECHOTEXT"], "typed invoke");
}

#[test]
#[ignore]
fn function_invoke_path_overrides_body_func_name() {
    let _s = start_server();
    // body 里塞了错误的 func_name 也应被路径覆盖
    let resp = http_client()
        .post(format!("{}/api/functions/RFC_PING/invoke", _s.base_url))
        .json(&serde_json::json!({"func_name": "WRONG_FUNC", "inputs": {}}))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200, "路径注入应优先于 body");
    let body: serde_json::Value = resp.json().unwrap();
    assert_eq!(body["func"], "RFC_PING");
}

// ========================================================================
// MCP 服务器（POST /mcp，JSON-RPC over Streamable HTTP 无状态模式）
// ========================================================================

#[test]
#[ignore]
fn mcp_initialize_negotiates_protocol() {
    let _s = start_server();
    let resp = http_client()
        .post(format!("{}/mcp", _s.base_url))
        .json(&serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": { "protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": {"name": "test"} }
        }))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().unwrap();
    assert_eq!(body["jsonrpc"], "2.0");
    assert_eq!(body["id"], 1);
    assert_eq!(body["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(body["result"]["serverInfo"]["name"], "sap-for-agents");
    assert!(body["result"]["capabilities"]["tools"].is_object());
}

#[test]
#[ignore]
fn mcp_tools_list_returns_manifest() {
    let _s = start_server();
    let resp = http_client()
        .post(format!("{}/mcp", _s.base_url))
        .json(&serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().unwrap();
    let tools = body["result"]["tools"].as_array().expect("tools 数组");
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    for must in [
        "search_functions",
        "get_function_interface",
        "invoke_rfc",
        "syntax_check",
    ] {
        assert!(names.contains(&must), "缺工具 {must}");
    }
}

#[test]
#[ignore]
fn mcp_tools_call_invoke_roundtrip() {
    let _s = start_server();
    // initialize → initialized（通知 202）→ tools/call invoke_rfc 回显
    let _ = http_client()
        .post(format!("{}/mcp", _s.base_url))
        .json(&serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {"protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": {"name": "t"}}
        }))
        .send()
        .unwrap();
    let resp = http_client()
        .post(format!("{}/mcp", _s.base_url))
        .json(&serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 202, "通知应回 202");

    let resp = http_client()
        .post(format!("{}/mcp", _s.base_url))
        .json(&serde_json::json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": { "name": "invoke_rfc", "arguments": {
                "func_name": "STFC_CONNECTION",
                "inputs": {"REQUTEXT": "via mcp"},
                "string_outputs": {"ECHOTEXT": 135}
            }}
        }))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().unwrap();
    assert_eq!(body["result"]["isError"], false);
    let text = body["result"]["content"][0]["text"].as_str().unwrap();
    let payload: serde_json::Value = serde_json::from_str(text).unwrap();
    assert_eq!(payload["scalars"]["ECHOTEXT"], "via mcp");
}

#[test]
#[ignore]
fn mcp_tools_call_metadata_and_errors() {
    let _s = start_server();
    // 元数据工具
    let resp = http_client()
        .post(format!("{}/mcp", _s.base_url))
        .json(&serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": "search_functions", "arguments": {"pattern": "STFC_*", "max_results": 3} }
        }))
        .send()
        .unwrap();
    let body: serde_json::Value = resp.json().unwrap();
    let text = body["result"]["content"][0]["text"].as_str().unwrap();
    let payload: serde_json::Value = serde_json::from_str(text).unwrap();
    assert!(payload["count"].as_u64().unwrap() >= 1);
    // 工具级失败：isError=true 而非 JSON-RPC error
    let resp = http_client()
        .post(format!("{}/mcp", _s.base_url))
        .json(&serde_json::json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": { "name": "get_function_interface", "arguments": {"name": "Z_NOT_EXIST_999"} }
        }))
        .send()
        .unwrap();
    let body: serde_json::Value = resp.json().unwrap();
    assert_eq!(body["result"]["isError"], true, "工具失败应为 isError");
    assert!(body.get("error").is_none(), "工具失败不是协议错误");
    // 未知方法 → JSON-RPC -32601
    let resp = http_client()
        .post(format!("{}/mcp", _s.base_url))
        .json(&serde_json::json!({"jsonrpc": "2.0", "id": 3, "method": "bogus/method"}))
        .send()
        .unwrap();
    let body: serde_json::Value = resp.json().unwrap();
    assert_eq!(body["error"]["code"], -32601);
}

#[test]
#[ignore]
fn where_used_returns_structure_even_without_index() {
    let _s = start_server();
    let resp = http_client()
        .get(format!(
            "{}/api/functions/BAPI_TRANSACTION_COMMIT/where-used",
            _s.base_url
        ))
        .send()
        .unwrap();
    // 有索引的系统返回真实使用者；无索引的 trial 返回空 + note——都是 200
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().unwrap();
    assert_eq!(body["name"], "BAPI_TRANSACTION_COMMIT");
    let usages = body["usages"].as_array().expect("usages 数组");
    assert_eq!(body["count"].as_u64().unwrap(), usages.len() as u64);
    if usages.is_empty() {
        assert!(
            body["note"].as_str().unwrap_or("").contains("index"),
            "空结果应附索引说明 note"
        );
    } else {
        // 有真实结果时每条有 type/object 字段
        assert!(usages[0]["type"].is_string());
        assert!(usages[0]["object"].is_string());
    }
}

#[test]
#[ignore]
fn mcp_where_used_tool_available() {
    let _s = start_server();
    let resp = http_client()
        .post(format!("{}/mcp", _s.base_url))
        .json(&serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": "where_used", "arguments": {"name": "BAPI_TRANSACTION_COMMIT", "max": 50} }
        }))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().unwrap();
    assert_eq!(body["result"]["isError"], false);
    let text = body["result"]["content"][0]["text"].as_str().unwrap();
    let payload: serde_json::Value = serde_json::from_str(text).unwrap();
    assert!(payload["count"].is_u64());
}

// ========================================================================
// 写入丝滑度（创建 + 增删改 + 大小写漂移 + MCP 编辑）
// ========================================================================

#[test]
#[ignore]
fn smooth_write_lifecycle_on_program() {
    let _s = start_server();
    let name = format!("ZSMOOTH_T{}", std::process::id() % 10000);

    // ① PUT + create:true 从零创建并写入（历史痛点：不存在 → 409）
    let resp = http_client()
        .put(format!("{}/api/objects/prog/{}/source", _s.base_url, name))
        .json(&serde_json::json!({
            "source": "REPORT zsmooth.\nDATA lv_n TYPE i.\nWRITE 'born'.",
            "create": true, "description": "smooth lifecycle test"
        }))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200, "create:true 应从零创建");
    let body: serde_json::Value = resp.json().unwrap();
    assert_eq!(body["activated"]["success"], true);

    // ② 读回保留原文大小写（口径修复：RPY 读回不再大写化）
    let src: serde_json::Value = http_client()
        .get(format!("{}/api/programs/{}/source", _s.base_url, name))
        .send()
        .unwrap()
        .json()
        .unwrap();
    let text = src["lines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l.as_str().unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("lv_n"), "读回应保留小写原文: {text}");

    // ③ 大写锚点改小写原文（大小写漂移兜底）
    let resp = http_client()
        .post(format!("{}/api/objects/prog/{}/replace", _s.base_url, name))
        .json(&serde_json::json!({"old_string": "LV_N TYPE I.", "new_string": "lv_n TYPE i VALUE 7."}))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200, "大写锚点应经大小写不敏感兜底命中");
    let body: serde_json::Value = resp.json().unwrap();
    assert_eq!(body["activated"]["success"], true);

    // ④ 末行 \n 锚点
    let resp = http_client()
        .post(format!("{}/api/objects/prog/{}/replace", _s.base_url, name))
        .json(&serde_json::json!({"old_string": "WRITE 'born'.\n", "new_string": "WRITE / |n={ lv_n }|."}))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200, "末行 \\n 锚点应命中");

    // ⑤ 删行 + create 动作端点
    let resp = http_client()
        .post(format!("{}/api/objects/prog/{}/replace", _s.base_url, name))
        .json(&serde_json::json!({"old_string": "DATA lv_n TYPE i VALUE 7.\n", "new_string": ""}))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200);
}

#[test]
#[ignore]
fn mcp_edit_code_and_write_source_tools() {
    let _s = start_server();
    let name = format!("ZMCPW{}", std::process::id() % 10000);

    // MCP write_source 从零创建（create:true）
    let resp = http_client()
        .post(format!("{}/mcp", _s.base_url))
        .json(&serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "write_source", "arguments": {
                "type": "prog", "name": name,
                "source": "REPORT zmcpw.\nWRITE 'mcp born'.",
                "create": true, "description": "mcp write test"
            }}
        }))
        .send()
        .unwrap();
    let body: serde_json::Value = resp.json().unwrap();
    assert_eq!(
        body["result"]["isError"], false,
        "MCP write_source 创建应成功"
    );

    // MCP edit_code 用大写漂移锚点丝滑修改
    let resp = http_client()
        .post(format!("{}/mcp", _s.base_url))
        .json(&serde_json::json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {"name": "edit_code", "arguments": {
                "type": "prog", "name": name,
                "old_string": "WRITE 'MCP BORN'.",
                "new_string": "WRITE / 'mcp edited smoothly'."
            }}
        }))
        .send()
        .unwrap();
    let body: serde_json::Value = resp.json().unwrap();
    assert_eq!(
        body["result"]["isError"], false,
        "MCP edit_code 大写锚点应兜底命中"
    );
    let text = body["result"]["content"][0]["text"].as_str().unwrap();
    let payload: serde_json::Value = serde_json::from_str(text).unwrap();
    assert_eq!(payload["activated"]["success"], true);
}

// ========================================================================
// API 注册表（v0.12）：纯网关本地状态，不写 SAP
// ========================================================================

/// 注册表集成测试用的临时文件路径（每次唯一）。
fn temp_registry_path(tag: &str) -> String {
    let dir = std::env::temp_dir().join(format!(
        "sfa-itest-registry-{}-{}",
        tag,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("registry.json").to_str().unwrap().to_string()
}

#[test]
#[ignore]
fn registry_crud_and_persistence_across_restart() {
    let reg_path = temp_registry_path("crud");
    let _s = start_server_with_env(&[("SAP_REGISTRY_FILE", reg_path.as_str())]);

    // 空表
    let resp = http_client()
        .get(format!("{}/api/registry", _s.base_url))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().unwrap();
    assert_eq!(body["count"], 0, "新注册表应为空: {body}");

    // capabilities.registry = true
    let resp = http_client()
        .get(format!("{}/api/version", _s.base_url))
        .send()
        .unwrap();
    let body: serde_json::Value = resp.json().unwrap();
    assert_eq!(body["capabilities"]["registry"], true);

    // 创建（带齐三件套：intent/notes/example）
    let entry = serde_json::json!({
        "func_name": "Z_ITEST_CALC",
        "group": "ZITEST",
        "intent": "integration test calculator",
        "notes": "must pass IV_A as integer",
        "example": {"inputs": {"IV_A": 20, "IV_B": 22}},
        "status": "published"
    });
    let resp = http_client()
        .put(format!("{}/api/registry/z-itest/calc", _s.base_url))
        .json(&entry)
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().unwrap();
    assert_eq!(body["created"], true);
    assert_eq!(body["entry"]["func_name"], "Z_ITEST_CALC");
    assert_eq!(body["entry"]["status"], "published");

    // 单条 + 过滤
    let resp = http_client()
        .get(format!("{}/api/registry/z-itest/calc", _s.base_url))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().unwrap();
    assert_eq!(body["notes"], "must pass IV_A as integer");

    let resp = http_client()
        .get(format!("{}/api/registry?q=CALCULATOR", _s.base_url))
        .send()
        .unwrap();
    let body: serde_json::Value = resp.json().unwrap();
    assert_eq!(body["count"], 1, "q 命中 intent（大小写不敏感）");

    let resp = http_client()
        .get(format!("{}/api/registry?q=nomatchxyz", _s.base_url))
        .send()
        .unwrap();
    let body: serde_json::Value = resp.json().unwrap();
    assert_eq!(body["count"], 0);

    // MCP 工具面：list_registry_apis 能看到
    let resp = http_client()
        .post(format!("{}/mcp", _s.base_url))
        .json(&serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "list_registry_apis", "arguments": {"q": "calc"}}
        }))
        .send()
        .unwrap();
    let body: serde_json::Value = resp.json().unwrap();
    assert_eq!(body["result"]["isError"], false);
    let text = body["result"]["content"][0]["text"].as_str().unwrap();
    let payload: serde_json::Value = serde_json::from_str(text).unwrap();
    assert_eq!(payload["count"], 1, "MCP 列表应含条目: {payload}");
    assert_eq!(payload["entries"][0]["alias"], "z-itest/calc");

    // 非法 alias / 非法 status → 400
    let resp = http_client()
        .put(format!("{}/api/registry/BAD_ALIAS", _s.base_url))
        .json(&serde_json::json!({"func_name": "Z_X"}))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 400);
    let resp = http_client()
        .put(format!("{}/api/registry/z-ok", _s.base_url))
        .json(&serde_json::json!({"func_name": "Z_X", "status": "deleted"}))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 400);

    // 墓碑删除：默认列表不可见，include_deleted 可见
    let resp = http_client()
        .delete(format!("{}/api/registry/z-itest/calc", _s.base_url))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200);
    let resp = http_client()
        .get(format!("{}/api/registry", _s.base_url))
        .send()
        .unwrap();
    let body: serde_json::Value = resp.json().unwrap();
    assert_eq!(body["count"], 0, "墓碑默认不可见");
    let resp = http_client()
        .get(format!("{}/api/registry?include_deleted=true", _s.base_url))
        .send()
        .unwrap();
    let body: serde_json::Value = resp.json().unwrap();
    assert_eq!(body["count"], 1);
    assert_eq!(body["entries"][0]["status"], "deleted");

    // 文件落盘校验（schema version + 墓碑条目）
    let text = std::fs::read_to_string(&reg_path).unwrap();
    assert!(text.contains("\"version\": 1"), "{text}");
    assert!(text.contains("Z_ITEST_CALC"));

    // 跨重启持久化：同一文件，第二个 server 实例仍能读到（ revived 场景：
    // PUT 同 alias 复活墓碑）
    drop(_s);
    let _s2 = start_server_with_env(&[("SAP_REGISTRY_FILE", reg_path.as_str())]);
    let resp = http_client()
        .put(format!("{}/api/registry/z-itest/calc", _s2.base_url))
        .json(&entry)
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().unwrap();
    assert_eq!(body["created"], false, "重启后条目仍在（墓碑复活而非新建）");
    let resp = http_client()
        .get(format!("{}/api/registry", _s2.base_url))
        .send()
        .unwrap();
    let body: serde_json::Value = resp.json().unwrap();
    assert_eq!(body["count"], 1, "复活后默认列表可见");
}

#[test]
#[ignore]
fn registry_corrupt_file_recovers() {
    // 预置坏文件：网关应备份后以空表启动（而不是崩溃）
    let reg_path = temp_registry_path("corrupt");
    std::fs::write(&reg_path, "{ broken json").unwrap();
    let _s = start_server_with_env(&[("SAP_REGISTRY_FILE", reg_path.as_str())]);
    let resp = http_client()
        .get(format!("{}/api/registry", _s.base_url))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200, "坏文件不应拖垮网关");
    let body: serde_json::Value = resp.json().unwrap();
    assert_eq!(body["count"], 0, "坏文件 → 空表启动");
    // 备份文件存在
    let dir = std::path::Path::new(&reg_path).parent().unwrap();
    let has_backup = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .any(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("registry.json.corrupt-")
        });
    assert!(has_backup, "坏文件应被备份而非覆盖丢失");
}

// ========================================================================
// 交付端口（v0.13）：/api/invokes/{alias} 平坦调用 + 注册表驱动的 OpenAPI
// 全程只读 SAP（用标准函数手工注册，不建 Z 对象）
// ========================================================================

#[test]
#[ignore]
fn flat_invoke_and_registry_catalog() {
    let reg_path = temp_registry_path("flat");
    let _s = start_server_with_env(&[("SAP_REGISTRY_FILE", reg_path.as_str())]);

    // 注册 STFC_CONNECTION（标准 RFC 测试函数：REQUTEXT → ECHOTEXT/RESPTEXT）
    let resp = http_client()
        .put(format!("{}/api/registry/stfc-echo", _s.base_url))
        .json(&serde_json::json!({
            "func_name": "STFC_CONNECTION",
            "system": "a4h",
            "intent": "connectivity check echo",
            "status": "published"
        }))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200);

    // 平坦调用：小写键也能命中（大小写不敏感）
    let resp = http_client()
        .post(format!("{}/api/invokes/stfc-echo", _s.base_url))
        .json(&serde_json::json!({"requtext": "hello flat"}))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().unwrap();
    assert_eq!(body["ECHOTEXT"], "hello flat", "扁平响应: {body}");
    assert!(
        body["RESPTEXT"]
            .as_str()
            .map(|s| !s.is_empty())
            .unwrap_or(false),
        "RESPTEXT 应非空: {body}"
    );
    // 响应就是扁平对象：没有 /api/rfc 的 scalars/tables 包装
    assert!(body.get("scalars").is_none(), "不应有泛型包装: {body}");

    // 未知参数 → 400（带合法参数清单）
    let resp = http_client()
        .post(format!("{}/api/invokes/stfc-echo", _s.base_url))
        .json(&serde_json::json!({"typo": 1}))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 400);
    let body: serde_json::Value = resp.json().unwrap();
    assert_eq!(body["error"]["key"], "INVOKE_PARAM_UNKNOWN");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("REQUTEXT"),
        "错误应列出合法参数: {body}"
    );

    // 未知别名 → 404
    let resp = http_client()
        .post(format!("{}/api/invokes/no_such", _s.base_url))
        .json(&serde_json::json!({}))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 404);

    // 表封顶：BAPI_USER_GETLIST 注册时给 max_rows=5（默认表封顶可被条目覆盖）
    let resp = http_client()
        .put(format!("{}/api/registry/bapi-users", _s.base_url))
        .json(&serde_json::json!({
            "func_name": "BAPI_USER_GETLIST", "system": "a4h", "status": "published", "max_rows": 5
        }))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200);
    let resp = http_client()
        .post(format!("{}/api/invokes/bapi-users", _s.base_url))
        .json(&serde_json::json!({}))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().unwrap();
    let n = body["USERLIST"].as_array().map(|a| a.len()).unwrap_or(0);
    assert!(n <= 5, "条目 max_rows=5 应生效，实得 {n} 行: {body}");
    // ?limit=2 覆盖条目值
    let resp = http_client()
        .post(format!("{}/api/invokes/bapi-users?limit=2", _s.base_url))
        .json(&serde_json::json!({}))
        .send()
        .unwrap();
    let body: serde_json::Value = resp.json().unwrap();
    let n = body["USERLIST"].as_array().map(|a| a.len()).unwrap_or(0);
    assert!(n <= 2, "?limit=2 应生效，实得 {n} 行");

    // 公开 /openapi.json：watcher 预热后应含两个 published 条目的类型化 operation
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let body: serde_json::Value = http_client()
            .get(format!("{}/openapi.json", _s.base_url))
            .send()
            .unwrap()
            .json()
            .unwrap();
        if body["paths"]["/api/invokes/stfc-echo"].is_object()
            && body["paths"]["/api/invokes/bapi-users"].is_object()
        {
            // intent 流入 summary；请求体 schema 已按接口展开
            assert_eq!(
                body["paths"]["/api/invokes/stfc-echo"]["post"]["summary"],
                "connectivity check echo"
            );
            let schema = &body["paths"]["/api/invokes/stfc-echo"]["post"]["requestBody"]["content"]
                ["application/json"]["schema"];
            assert_eq!(schema["properties"]["REQUTEXT"]["type"], "string");
            break;
        }
        assert!(
            Instant::now() < deadline,
            "openapi 目录未在 15s 内出现: {body}"
        );
        std::thread::sleep(Duration::from_millis(500));
    }

    // /api/openapi 无参模式 = 注册表目录（新鲜构建，立即含条目）
    let body: serde_json::Value = http_client()
        .get(format!("{}/api/openapi", _s.base_url))
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert!(body["paths"]["/api/invokes/stfc-echo"].is_object());

    // 墓碑后不可调用
    let resp = http_client()
        .delete(format!("{}/api/registry/stfc-echo", _s.base_url))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200);
    let resp = http_client()
        .post(format!("{}/api/invokes/stfc-echo", _s.base_url))
        .json(&serde_json::json!({"requtext": "x"}))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 404, "墓碑条目应 404");
}

// ========================================================================
// v0.14：runtime 档位 / doc 文档流 / 调用审计
// ========================================================================

/// 预置一个 published 条目的注册表文件（schema v1，格式见 registry.rs）。
fn registry_file_with_stfc(path: &str) {
    std::fs::write(
        path,
        serde_json::to_string_pretty(&serde_json::json!({
            "version": 1,
            "entries": [{
                "alias": "stfc-echo",
                "func_name": "STFC_CONNECTION",
                // 对齐 start_server_with_env 的临时单系统名（[systems.a4h]）——
                // 条目缺省 system="default" 在新夹具下 resolve 不到 → 409
                "system": "a4h",
                "intent": "echo check",
                "status": "published",
                "origin": "manual",
                "created_at": "2026-09-25T00:00:00Z",
                "updated_at": "2026-09-25T00:00:00Z"
            }]
        }))
        .unwrap(),
    )
    .unwrap();
}

#[test]
#[ignore]
fn runtime_mode_locks_down_to_delivery_port() {
    let reg_path = temp_registry_path("runtime");
    registry_file_with_stfc(&reg_path);
    let _s = start_server_with_env(&[
        ("SAP_REGISTRY_FILE", reg_path.as_str()),
        ("SAP_MODE", "runtime"),
    ]);

    // 自描述：mode = runtime
    let body: serde_json::Value = http_client()
        .get(format!("{}/api/version", _s.base_url))
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(body["capabilities"]["mode"], "runtime");

    // 放行：注册表读
    let resp = http_client()
        .get(format!("{}/api/registry", _s.base_url))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200);
    // 放行：平坦调用（真实走 SAP）
    let resp = http_client()
        .post(format!("{}/api/invokes/stfc-echo", _s.base_url))
        .json(&serde_json::json!({"requtext": "hi"}))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200, "runtime 下平坦调用应照常工作");
    // 公开页照常
    let resp = http_client()
        .get(format!("{}/openapi.json", _s.base_url))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200);

    // 拦截：开发面全部 403 RUNTIME_MODE
    for (method, url) in [
        ("POST", format!("{}/api/rfc", _s.base_url)),
        (
            "GET",
            format!("{}/api/functions/STFC_CONNECTION", _s.base_url),
        ),
        ("POST", format!("{}/api/functions/search", _s.base_url)),
        ("POST", format!("{}/api/table/read", _s.base_url)),
        ("GET", format!("{}/api/dumps", _s.base_url)),
        ("PUT", format!("{}/api/registry/whatever", _s.base_url)),
        ("GET", format!("{}/api/invokes/audit", _s.base_url)),
        ("POST", format!("{}/mcp", _s.base_url)),
    ] {
        let resp = match method {
            "POST" => http_client()
                .post(url)
                .json(&serde_json::json!({}))
                .send()
                .unwrap(),
            "PUT" => http_client()
                .put(url)
                .json(&serde_json::json!({"func_name": "Z_X"}))
                .send()
                .unwrap(),
            _ => http_client().get(url).send().unwrap(),
        };
        assert_eq!(resp.status(), 403, "{method} 应被 runtime 档位拦截");
        let body: serde_json::Value = resp.json().unwrap();
        assert_eq!(body["error"]["key"], "RUNTIME_MODE");
    }
}

#[test]
#[ignore]
fn doc_field_flows_into_catalog_and_audits_invoke() {
    let reg_path = temp_registry_path("doc");
    let _s = start_server_with_env(&[("SAP_REGISTRY_FILE", reg_path.as_str())]);
    // 注册条目带 doc → OpenAPI 目录正文应含 Markdown 文档
    let resp = http_client()
        .put(format!("{}/api/registry/stfc-echo", _s.base_url))
        .json(&serde_json::json!({
            "func_name": "STFC_CONNECTION",
            "system": "a4h",
            "intent": "echo check",
            "doc": "## Usage\n\nPass `requtext`; the same text comes back as `ECHOTEXT`.",
            "status": "published"
        }))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200);
    // 等 watcher 预热
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let body: serde_json::Value = http_client()
            .get(format!("{}/openapi.json", _s.base_url))
            .send()
            .unwrap()
            .json()
            .unwrap();
        let desc = body["paths"]["/api/invokes/stfc-echo"]["post"]["description"]
            .as_str()
            .unwrap_or("");
        if desc.contains("## Usage") {
            assert!(desc.contains("ECHOTEXT"), "doc 正文完整流入: {desc}");
            break;
        }
        assert!(Instant::now() < deadline, "doc 未在 15s 内进入目录");
        std::thread::sleep(Duration::from_millis(500));
    }
    // 条目读回含 doc
    let body: serde_json::Value = http_client()
        .get(format!("{}/api/registry/stfc-echo", _s.base_url))
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert!(body["doc"].as_str().unwrap_or("").contains("Usage"));

    // 平坦调用一次 → 审计缓冲可见（含 alias 与 via）
    let resp = http_client()
        .post(format!("{}/api/invokes/stfc-echo", _s.base_url))
        .json(&serde_json::json!({"requtext": "audit me"}))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = http_client()
        .get(format!("{}/api/invokes/audit", _s.base_url))
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert!(body["count"].as_u64().unwrap() >= 1, "审计应有记录: {body}");
    let first = &body["records"][0];
    assert_eq!(first["alias"], "stfc-echo");
    assert_eq!(first["via"], "invokes-alias");
    assert_eq!(first["func"], "STFC_CONNECTION");
    assert_eq!(first["ok"], true);
    assert!(first["ms"].is_u64());
}

// ========================================================================
// v0.15：FII 实时契约 + 签名漂移守卫
// ========================================================================

/// 接口端点走 FII 实时通道：宽源码 BAPI（RPY 路径会 FL 180）也能读接口，
/// 且响应标明 interface_via=fii；SDK 认识的参数保留精确类型。
#[test]
#[ignore]
fn function_interface_fresh_via_fii() {
    let _s = start_server();
    let body: serde_json::Value = http_client()
        .get(format!(
            "{}/api/functions/BAPI_USER_GET_DETAIL",
            _s.base_url
        ))
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(body["interface_via"], "fii", "应走 FII 实时通道: {body}");
    let params = body["params"].as_array().unwrap();
    let find = |n: &str| {
        params
            .iter()
            .find(|p| p["name"] == n)
            .unwrap_or_else(|| panic!("缺参数 {n}: {body}"))
    };
    // 标量（LIKE 表-字段引用）/ 结构体 / 表参数各一
    let username = find("USERNAME");
    assert_eq!(username["direction"], "IMPORT");
    assert_ne!(
        username["type"].as_str().unwrap_or("ELEMENT"),
        "ELEMENT",
        "SDK 认识的参数应有精确类型"
    );
    let address = find("ADDRESS");
    assert_eq!(address["type"], "STRUCTURE");
    assert!(
        address["fields"]
            .as_array()
            .map(|a| !a.is_empty())
            .unwrap_or(false),
        "结构体应带字段清单"
    );
    let ret = find("RETURN");
    assert_eq!(ret["type"], "TABLE");
    // 普通函数也走 FII
    let body2: serde_json::Value = http_client()
        .get(format!("{}/api/functions/STFC_CONNECTION", _s.base_url))
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(body2["interface_via"], "fii");
    assert!(body2["params"]
        .as_array()
        .unwrap()
        .iter()
        .any(|p| p["name"] == "REQUTEXT"));
}

/// 签名漂移的端到端闭环（v0.18.1 自愈版）：创建 rfc FM → 调用（SDK 描述符
/// 定格 v1）→ 删库重建改签名 → 接口端点**立即**显示新参数（FII 实时）→
/// 平坦调用与 /api/rfc 带**新参数直接成功**——写后钩子已用 RfcRemoveFunctionDesc
/// 点名移除 SDK 旧缓存条目（按 SYSID 进程级、换连接刷不掉的那层），
/// 无需 reload、无需重启。v0.15 的「改完签名要瞎猜/重启」体验就此消灭。
#[test]
#[ignore]
fn signature_change_write_hook_self_heals() {
    let _s = start_server();
    let name = format!("ZAGWSTLE{}", std::process::id() % 10000);
    let group = "ZAGW_STALE_GRP";
    let alias = name.to_lowercase();

    // ① 创建 rfc FM v1：IV_A → EV_SUM = IV_A * 2
    let v1 = format!(
        "FUNCTION {n} IMPORTING VALUE(iv_a) TYPE i EXPORTING VALUE(ev_sum) TYPE i.\n  ev_sum = iv_a * 2.\nENDFUNCTION.",
        n = name.to_lowercase()
    );
    let resp = http_client()
        .post(format!("{}/api/objects/func/{}/create", _s.base_url, name))
        .json(&serde_json::json!({
            "description": "stale sig test v1", "group": group,
            "rfc_enabled": true, "source": v1
        }))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200, "创建 v1 应成功");
    let body: serde_json::Value = resp.json().unwrap();
    assert_eq!(
        body["write"]["activated"]["success"], true,
        "v1 激活应成功: {body}"
    );

    // ② 调用一次（SDK 描述符从此定格 v1）
    let resp = http_client()
        .post(format!("{}/api/rfc", _s.base_url))
        .json(&serde_json::json!({
            "func_name": name, "inputs": {"IV_A": 20}, "auto_outputs": ["EV_SUM"]
        }))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().unwrap();
    assert_eq!(body["scalars"]["EV_SUM"], 40, "v1 逻辑 iv_a*2: {body}");

    // ③ 删库重建为 v2：+IV_B，EV_SUM = IV_A + IV_B
    let resp = http_client()
        .delete(format!(
            "{}/api/objects/func/{}?group={}",
            _s.base_url, name, group
        ))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200, "删除 v1 应成功");
    let v2 = format!(
        "FUNCTION {n} IMPORTING VALUE(iv_a) TYPE i VALUE(iv_b) TYPE i EXPORTING VALUE(ev_sum) TYPE i.\n  ev_sum = iv_a + iv_b.\nENDFUNCTION.",
        n = name.to_lowercase()
    );
    let resp = http_client()
        .post(format!("{}/api/objects/func/{}/create", _s.base_url, name))
        .json(&serde_json::json!({
            "description": "stale sig test v2", "group": group,
            "rfc_enabled": true, "source": v2
        }))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200, "重建 v2 应成功");
    let body: serde_json::Value = resp.json().unwrap();
    assert_eq!(
        body["write"]["activated"]["success"], true,
        "v2 激活应成功: {body}"
    );

    // ④ 接口端点立即显示新参数 IV_B（FII 实时；SDK 描述符仍持 v1）
    let body: serde_json::Value = http_client()
        .get(format!("{}/api/functions/{}", _s.base_url, name))
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(body["interface_via"], "fii");
    let params = body["params"].as_array().unwrap();
    assert!(
        params.iter().any(|p| p["name"] == "IV_B"),
        "FII 应立即看到 IV_B: {body}"
    );
    // 新参数尽力映射：TYP=I → INT
    let iv_b = params.iter().find(|p| p["name"] == "IV_B").unwrap();
    assert_eq!(iv_b["type"], "INT");
    // 老参数走 SDK 精确块
    let iv_a = params.iter().find(|p| p["name"] == "IV_A").unwrap();
    assert_eq!(iv_a["type"], "INT");

    // ⑤ 平坦调用带新参数 → 直接成功（写后钩子已移除 SDK 旧描述符条目）
    let resp = http_client()
        .post(format!("{}/api/invokes/{}", _s.base_url, alias))
        .json(&serde_json::json!({"iv_a": 1, "iv_b": 2}))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200, "新签名应立即可调: {} {resp:?}", alias);
    let body: serde_json::Value = resp.json().unwrap();
    assert_eq!(body["EV_SUM"], 3, "v2 逻辑 iv_a+iv_b: {body}");

    // ⑥ /api/rfc 带新参数 → 同样直接成功
    let resp = http_client()
        .post(format!("{}/api/rfc", _s.base_url))
        .json(&serde_json::json!({
            "func_name": name, "inputs": {"IV_A": 10, "IV_B": 5}, "auto_outputs": ["EV_SUM"]
        }))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200, "/api/rfc 新签名应立即可调: {resp:?}");
    let body: serde_json::Value = resp.json().unwrap();
    assert_eq!(body["scalars"]["EV_SUM"], 15, "v2 逻辑 iv_a+iv_b: {body}");

    // ⑦ reload 响应带 SDK 描述符移除计数字段（结构断言；函数已不在缓存，移除数为 0）
    let resp = http_client()
        .post(format!("{}/api/admin/reload", _s.base_url))
        .json(&serde_json::json!({"func_names": [name]}))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().unwrap();
    assert!(
        body.get("sdk_desc_removed").is_some(),
        "reload 响应应带 sdk_desc_removed: {body}"
    );

    // ⑦ 清理：删 FM + 清注册表条目
    let resp = http_client()
        .delete(format!(
            "{}/api/objects/func/{}?group={}",
            _s.base_url, name, group
        ))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200, "清理删除应成功");
    let resp = http_client()
        .delete(format!("{}/api/registry/{}?purge=true", _s.base_url, alias))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200, "清理注册表应成功");
}

// ========================================================================
// 包导出与对象元数据动词（abapGit 吸收 MVP）
// ========================================================================

/// 对象 meta 动词：存在性 / 锁 / active / changed_by 一次往返。
#[test]
#[ignore]
fn object_meta_reports_exists_lock_and_author() {
    let _s = start_server();
    // 作用域形式：套件默认系统是远程 ED1（可能不可达），固定打到本机 a4h
    let sbase = format!("{}/api/s/a4h", _s.base_url);
    let name = format!("ZMETA_T{}", std::process::id() % 10000);

    // 前置：创建并激活一个临时程序（写编排会激活 → REPOSRC A 行）
    let resp = http_client()
        .put(format!("{}/objects/prog/{}/source", sbase, name))
        .json(&serde_json::json!({
            "source": "REPORT zmeta.\nWRITE 'meta test'.",
            "create": true, "description": "meta verb test"
        }))
        .send()
        .unwrap();
    assert_eq!(
        resp.status(),
        200,
        "临时程序应创建成功: {}",
        resp.text().unwrap()
    );
    let body: serde_json::Value = resp.json().unwrap();
    assert_eq!(body["activated"]["success"], true);

    // meta：刚激活的应 exists / 未锁 / active / 有作者（REPOSRC）
    let meta: serde_json::Value = http_client()
        .get(format!("{}/objects/prog/{}/meta", sbase, name))
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(meta["exists"], true, "meta.exists: {meta}");
    assert_eq!(meta["locked"], false, "刚创建的临时对象不应被锁: {meta}");
    assert_eq!(meta["lock_mode"], "adt_lock");
    assert_eq!(meta["active"], true, "激活后应无未激活版本: {meta}");
    assert_eq!(meta["active_check"], "adt");
    assert!(
        meta["changed_by"].as_str().is_some_and(|s| !s.is_empty()),
        "REPOSRC 应给出最后修改者: {meta}"
    );
    assert_eq!(meta["changed_by_via"], "adt");
    assert_eq!(meta["name"], name.to_uppercase());

    // 不存在的对象：exists=false 短路（不报错）
    let meta: serde_json::Value = http_client()
        .get(format!(
            "{}/objects/prog/ZNO_SUCH_PROG_META_999/meta",
            sbase
        ))
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(meta["exists"], false);
    assert_eq!(meta["changed_by"], serde_json::Value::Null);

    // 清理
    let resp = http_client()
        .delete(format!("{}/objects/prog/{}", sbase, name))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200, "清理删除应成功");
}

/// 包导出：建临时包 + 临时程序 → manifest 与 zip 的文件树/内容断言 → 清理。
#[test]
#[ignore]
fn package_export_zip_roundtrip() {
    let _s = start_server();
    // 作用域形式：套件默认系统是远程 ED1（可能不可达），固定打到本机 a4h
    let sbase = format!("{}/api/s/a4h", _s.base_url);
    let pkg = format!("ZEXP_T{}", std::process::id() % 10000);
    let cls = format!("{}CLS", pkg);
    // 预清理：此前失败运行可能留下同名额包（创建会 409 OBJECT_EXISTS）
    let _ = http_client()
        .delete(format!("{}/objects/package/{}", sbase, pkg))
        .send()
        .unwrap();

    // ① 建临时包（$TMP 下；显式 LOCAL——默认软件组件候选 ZLOCAL 是 J 型，
    // 本系统禁 PROG：实测 "Objects of type PROG are not permitted in
    // software components of type J"）
    let resp = http_client()
        .post(format!("{}/objects/package/{}/create", sbase, pkg))
        .json(&serde_json::json!(
            {"description": "export zip test", "software_component": "LOCAL"}
        ))
        .send()
        .unwrap();
    assert_eq!(
        resp.status(),
        200,
        "临时包应创建成功: {}",
        resp.text().unwrap()
    );

    // ② 包内建类（ZLOCAL J 型组件禁 PROG，class 可用——错误信息实证）。
    // 源码类名必须与对象名一致（ADT 保存扫描拒绝名不副实）。
    let cls_low = cls.to_lowercase();
    let resp = http_client()
        .put(format!("{}/objects/class/{}/source", sbase, cls))
        .json(&serde_json::json!({
            "source": format!(
                "CLASS {c} DEFINITION PUBLIC FINAL CREATE PUBLIC.\n  PUBLIC SECTION.\n    METHODS say RETURNING VALUE(rv) TYPE string.\nENDCLASS.\nCLASS {c} IMPLEMENTATION.\n  METHOD say.\n    rv = 'export me'.\n  ENDMETHOD.\nENDCLASS.",
                c = cls_low
            ),
            "create": true, "description": "export zip test",
            "devclass": pkg
        }))
        .send()
        .unwrap();
    assert_eq!(
        resp.status(),
        200,
        "包内类应创建成功: {}",
        resp.text().unwrap()
    );

    // ③ manifest 模式：JSON 清单有该程序条目（不读源码）
    let manifest: serde_json::Value = http_client()
        .get(format!("{}/export/package/{}?manifest=true", sbase, pkg))
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(manifest["format"], "sap-for-agents-export/1");
    assert_eq!(manifest["folder_logic"], "full");
    let objs = manifest["objects"].as_array().unwrap();
    let cls_entry = objs
        .iter()
        .find(|o| o["name"] == cls.to_uppercase() && o["type"] == "class")
        .expect("清单应含临时类条目");
    assert_eq!(cls_entry["status"], "exported");
    assert_eq!(cls_entry["package"], pkg.to_uppercase());
    assert!(
        objs.iter().any(|o| o["type"] == "package"
            || o["name"].as_str().is_some_and(|n| n.starts_with("ZEXP_T"))),
        "清单应含包节点（DEVC/DEVC.xml 记录在 packages 数组）"
    );
    assert!(
        manifest["packages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["devclass"] == pkg.to_uppercase()),
        "packages 数组应有临时包"
    );

    // ④ zip：文件树结构 + 源码内容与 /source 读一致
    use std::io::Read as _;
    let resp = http_client()
        .get(format!("{}/export/package/{}", sbase, pkg))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers()["content-type"].to_str().unwrap(),
        "application/zip"
    );
    let bytes = resp.bytes().unwrap();
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes)).expect("zip 应可解析");
    let names: Vec<String> = (0..archive.len())
        .map(|i| archive.by_index(i).unwrap().name().unwrap().to_string())
        .collect();
    let pkg_folder = pkg.to_lowercase();
    assert!(
        names.iter().any(|n| n == ".abapgit.xml"),
        "zip 应含 .abapgit.xml: {names:?}"
    );
    assert!(
        names.iter().any(|n| n == "export_manifest.json"),
        "zip 应含 export_manifest.json: {names:?}"
    );
    assert!(
        names
            .iter()
            .any(|n| *n == format!("src/{}/package.devc.xml", pkg_folder)),
        "zip 应含 package.devc.xml: {names:?}"
    );
    let cls_file = format!("src/{}/{}.clas.abap", pkg_folder, cls.to_lowercase());
    assert!(
        names.iter().any(|n| n == &cls_file),
        "zip 应含类源码: {names:?}"
    );
    // 内容一致性：zip 内源码 == /api/objects/.../source
    let expected: serde_json::Value = http_client()
        .get(format!("{}/objects/class/{}/source", sbase, cls))
        .send()
        .unwrap()
        .json()
        .unwrap();
    let expected_src = expected["source"].as_str().unwrap();
    let mut content = String::new();
    archive
        .by_name(&cls_file)
        .unwrap()
        .read_to_string(&mut content)
        .unwrap();
    assert_eq!(
        content.trim_end(),
        expected_src.trim_end(),
        "zip 内源码应与 /source 读一致"
    );

    // ⑤ 不存在的包 → 404 PACKAGE_NOT_FOUND
    let resp = http_client()
        .get(format!("{}/export/package/ZNO_SUCH_PKG_EXPORT_999", sbase))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 404);
    let body: serde_json::Value = resp.json().unwrap();
    assert_eq!(body["error"]["key"], "PACKAGE_NOT_FOUND");

    // ⑥ 清理：删类 → 删包
    let resp = http_client()
        .delete(format!("{}/objects/class/{}", sbase, cls))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200, "清理类应成功: {}", resp.text().unwrap());
    let resp = http_client()
        .delete(format!("{}/objects/package/{}", sbase, pkg))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200, "清理包应成功: {}", resp.text().unwrap());
}

/// 导出→导入 round-trip：建包 A（类+程序）→ export A → 删 A 内对象（SAP 对象名
/// 全局唯一——同名还在时导入只能原地更新）→ dry_run 零写入预检 → 真导入进包 B
/// （两阶段激活）→ 断言 B 内源码一致且活跃 → overwrite=false 跳过 → 覆盖导入原地更新。
#[test]
#[ignore]
fn package_export_import_roundtrip() {
    let _s = start_server();
    // 作用域形式：套件默认系统是远程 ED1（可能不可达），固定打到本机 a4h
    let sbase = format!("{}/api/s/a4h", _s.base_url);
    let pkg_a = format!("ZRTA_{}", std::process::id() % 10000);
    let pkg_b = format!("ZRTB_{}", std::process::id() % 10000);
    let cls = format!("{}CLS", pkg_a);
    let itf = format!("{}ITF", pkg_a);
    let cls_src = format!(
        "CLASS {c} DEFINITION PUBLIC FINAL CREATE PUBLIC.\n  PUBLIC SECTION.\n    METHODS hi RETURNING VALUE(rv) TYPE string.\nENDCLASS.\nCLASS {c} IMPLEMENTATION.\n  METHOD hi.\n    rv = 'roundtrip'.\n  ENDMETHOD.\nENDCLASS.",
        c = cls.to_lowercase()
    );
    let itf_src = format!(
        "INTERFACE {i} PUBLIC.\n  METHODS hi RETURNING VALUE(rv) TYPE string.\nENDINTERFACE.",
        i = itf.to_lowercase()
    );
    // ① 建包 A、B + A 内类与程序（显式 LOCAL：ZLOCAL J 型禁 PROG）
    for pkg in [&pkg_a, &pkg_b] {
        let resp = http_client()
            .post(format!("{}/objects/package/{}/create", sbase, pkg))
            .json(&serde_json::json!(
                {"description": "roundtrip", "software_component": "LOCAL"}
            ))
            .send()
            .unwrap();
        assert_eq!(
            resp.status(),
            200,
            "建包 {} 应成功: {}",
            pkg,
            resp.text().unwrap()
        );
    }
    for (t, n, src) in [
        ("class", cls.clone(), cls_src.clone()),
        ("intf", itf.clone(), itf_src.clone()),
    ] {
        let resp = http_client()
            .put(format!("{}/objects/{}/{}/source", sbase, t, n))
            .json(&serde_json::json!({
                "source": src, "create": true, "description": "roundtrip",
                "devclass": pkg_a
            }))
            .send()
            .unwrap();
        assert_eq!(
            resp.status(),
            200,
            "建 {} {} 应成功: {}",
            t,
            n,
            resp.text().unwrap()
        );
    }

    // ② 导出包 A → zip
    let resp = http_client()
        .get(format!("{}/export/package/{}", sbase, pkg_a))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200);
    let zip = resp.bytes().unwrap();

    // ③ 删 A 内对象腾出名字（导入的真实前提：SAP 名字全局唯一）
    for (t, n) in [("class", &cls), ("intf", &itf)] {
        let resp = http_client()
            .delete(format!("{}/objects/{}/{}", sbase, t, n))
            .send()
            .unwrap();
        assert_eq!(resp.status(), 200, "腾名删除 {} {} 应成功", t, n);
    }

    // ④ dry_run 导入进包 B：零写入（名字已腾空 → 计划 created）
    let resp = http_client()
        .post(format!("{}/import/package/{}?dry_run=true", sbase, pkg_b))
        .header("Content-Type", "application/zip")
        .body(zip.clone())
        .send()
        .unwrap();
    assert_eq!(
        resp.status(),
        200,
        "dry_run 应成功: {}",
        resp.text().unwrap()
    );
    let plan: serde_json::Value = resp.json().unwrap();
    assert_eq!(plan["dry_run"], true);
    assert_eq!(plan["target"], pkg_b.to_uppercase());
    let objs = plan["objects"].as_array().unwrap();
    assert_eq!(objs.len(), 2, "dry_run 计划应含类与程序: {}", plan);
    assert!(objs
        .iter()
        .all(|o| o["action"] == "created" && o["exists"] == false));

    // 零写入断言：dry_run 后 B 内仍无对象
    let meta: serde_json::Value = http_client()
        .get(format!("{}/objects/class/{}/meta", sbase, cls))
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(meta["exists"], false, "dry_run 不得写入: {meta}");

    // ⑤ 真导入进包 B（两阶段激活）
    let resp = http_client()
        .post(format!("{}/import/package/{}", sbase, pkg_b))
        .header("Content-Type", "application/zip")
        .body(zip.clone())
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200, "导入应成功: {}", resp.text().unwrap());
    let result: serde_json::Value = resp.json().unwrap();
    assert_eq!(result["dry_run"], false);
    let objs = result["objects"].as_array().unwrap();
    assert_eq!(objs.len(), 2);
    assert!(
        objs.iter().all(|o| o["action"] == "created"),
        "应全部新建: {}",
        result
    );
    assert!(
        objs.iter().all(|o| o["activated"] == "activated"),
        "两阶段激活应全绿: {}",
        result
    );
    assert_eq!(result["summary"]["failed"], 0);
    // 包重映射：对象落在包 B
    assert!(
        objs.iter().all(|o| o["package"] == pkg_b.to_uppercase()),
        "包应重映射到 B: {}",
        result
    );

    // ⑥ 内容一致 + 活跃：B 内类源码与原文一致，meta active=true
    let imported: serde_json::Value = http_client()
        .get(format!("{}/objects/class/{}/source", sbase, cls))
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(
        imported["source"].as_str().unwrap().trim_end(),
        cls_src.trim_end(),
        "导入后源码应与原文一致"
    );
    let meta: serde_json::Value = http_client()
        .get(format!("{}/objects/class/{}/meta", sbase, cls))
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(meta["exists"], true);
    assert_eq!(meta["active"], true, "导入+激活后应为活跃版本: {meta}");

    // ⑦ overwrite=false：第二次导入 → skipped_exists
    let resp = http_client()
        .post(format!(
            "{}/import/package/{}?overwrite=false",
            sbase, pkg_b
        ))
        .header("Content-Type", "application/zip")
        .body(zip.clone())
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200);
    let again: serde_json::Value = resp.json().unwrap();
    let objs = again["objects"].as_array().unwrap();
    assert!(
        objs.iter().all(|o| o["action"] == "skipped_exists"),
        "overwrite=false 应跳过已存在对象: {}",
        again
    );

    // ⑧ 覆盖导入（默认 overwrite）：对象已存在 → 原地更新（real_package 透明化）
    let resp = http_client()
        .post(format!("{}/import/package/{}", sbase, pkg_b))
        .header("Content-Type", "application/zip")
        .body(zip)
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200);
    let again: serde_json::Value = resp.json().unwrap();
    let objs = again["objects"].as_array().unwrap();
    assert!(
        objs.iter().all(|o| o["action"] == "updated"),
        "覆盖导入应原地更新: {}",
        again
    );
    assert!(
        objs.iter()
            .all(|o| o["real_package"] == pkg_b.to_uppercase()),
        "real_package 应如实回显实际所在包: {}",
        again
    );

    // ⑨ 清理：删 B 内对象 → 删两包
    for (t, n) in [("class", &cls), ("intf", &itf)] {
        let _ = http_client()
            .delete(format!("{}/objects/{}/{}", sbase, t, n))
            .send()
            .unwrap();
    }
    for pkg in [&pkg_a, &pkg_b] {
        let resp = http_client()
            .delete(format!("{}/objects/package/{}", sbase, pkg))
            .send()
            .unwrap();
        assert_eq!(
            resp.status(),
            200,
            "清理包 {} 应成功: {}",
            pkg,
            resp.text().unwrap()
        );
    }
}

// ========================================================================
// sapcli 借鉴批次（v0.21）：agent 运行面 —— abap run / aunit / atc /
// cts / objects search / table osql。全部 ADT 通道。
// ========================================================================

/// GET /api/objects/search?q=BAPIRET —— 跨类型快搜命中结构/DDIC
#[test]
#[ignore]
fn objects_search_finds_bapiret() {
    let _s = start_server();
    let resp = http_client()
        .get(format!("{}/api/objects/search?q=BAPIRET", _s.base_url))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200);
    let v: serde_json::Value = resp.json().unwrap();
    assert_eq!(v["query"], "BAPIRET*");
    assert!(v["count"].as_u64().unwrap_or(0) > 0, "至少命中一个: {v}");
    let hits = v["objects"].as_array().unwrap();
    assert!(
        hits.iter()
            .any(|h| h["name"].as_str().unwrap_or("").starts_with("BAPIRET")),
        "首条命中应以 BAPIRET 开头: {hits:?}"
    );
    // 每条带 type + uri（供 /api/adt 直读）
    for h in hits.iter().take(3) {
        assert!(
            h["typ"].as_str().is_some_and(|s| !s.is_empty()),
            "typ 缺失: {h}"
        );
        assert!(
            h["uri"].as_str().is_some_and(|s| !s.is_empty()),
            "uri 缺失: {h}"
        );
    }
    // 缺参 → 400
    let resp = http_client()
        .get(format!("{}/api/objects/search", _s.base_url))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 400);
}

/// POST /api/table/osql —— OpenSQL 直查 T000（池表 RFC_READ_TABLE 拒读的对照面）
#[test]
#[ignore]
fn table_osql_reads_t000() {
    let _s = start_server();
    let resp = http_client()
        .post(format!("{}/api/table/osql", _s.base_url))
        .json(&serde_json::json!({"sql": "select mandt, cccategory from t000", "rows": 10}))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200, "{}", resp.text().unwrap());
    let v: serde_json::Value = resp.json().unwrap();
    assert_eq!(v["columns"][0]["name"], "MANDT");
    assert_eq!(v["columns"][1]["name"], "CCCATEGORY");
    assert!(
        v["row_count"].as_u64().unwrap_or(0) >= 1,
        "T000 至少一个 client: {v}"
    );
    // 非 SELECT 拒收
    let resp = http_client()
        .post(format!("{}/api/table/osql", _s.base_url))
        .json(&serde_json::json!({"sql": "update t000 set cccategory='X'"}))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 400);
}

/// POST /api/abap/run —— 临时类执行回显 + finally 删除验证
#[test]
#[ignore]
fn abap_run_executes_and_cleans_up() {
    let _s = start_server();
    let resp = http_client()
        .post(format!("{}/api/abap/run", _s.base_url))
        .json(&serde_json::json!({
            "source": "out->write( |HELLO_FROM_ABAPRUN { sy-uname } | )."
        }))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200, "{}", resp.text().unwrap());
    let v: serde_json::Value = resp.json().unwrap();
    assert_eq!(v["ok"], true, "执行应成功: {v}");
    assert!(
        v["output"]
            .as_str()
            .unwrap_or("")
            .contains("HELLO_FROM_ABAPRUN"),
        "输出应含回显: {v}"
    );
    let class = v["class"].as_str().unwrap().to_string();
    assert_eq!(v["deleted"], true, "临时类应被删除: {v}");
    // meta 验证：exists:false
    let meta: serde_json::Value = http_client()
        .get(format!("{}/api/objects/class/{}/meta", _s.base_url, class))
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(meta["exists"], false, "删除后应不存在: {meta}");

    // 语法错 → ok:false + step=syntax_check + issues
    let resp = http_client()
        .post(format!("{}/api/abap/run", _s.base_url))
        .json(&serde_json::json!({"source": "this is not abap at all !!!"}))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200);
    let v: serde_json::Value = resp.json().unwrap();
    assert_eq!(v["ok"], false);
    assert_eq!(v["step"], "syntax_check");
    assert!(
        !v["issues"].as_array().unwrap().is_empty(),
        "应有 issues: {v}"
    );
    assert_eq!(v["deleted"], true, "失败同样要清理");
}

/// POST /api/tests/aunit —— 对带单测的标准类跑一轮（格式契约验证）
#[test]
#[ignore]
fn aunit_run_on_standard_class() {
    let _s = start_server();
    // json 格式：summary + programs 结构
    let resp = http_client()
        .post(format!("{}/api/tests/aunit", _s.base_url))
        .json(&serde_json::json!({
            "objects": [{"type": "class", "name": "CL_ABAP_TYPEDESCR"}]
        }))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200, "{}", resp.text().unwrap());
    let v: serde_json::Value = resp.json().unwrap();
    assert!(
        v["run_id"].as_str().is_some_and(|s| !s.is_empty()),
        "run_id 缺失: {v}"
    );
    assert!(v["summary"]["tests"].is_u64(), "tests 应为数字: {v}");
    assert!(v["programs"].is_array(), "programs 应为数组: {v}");

    // junit4：原样 XML
    let resp = http_client()
        .post(format!("{}/api/tests/aunit", _s.base_url))
        .json(&serde_json::json!({
            "objects": [{"type": "class", "name": "CL_ABAP_TYPEDESCR"}],
            "format": "junit4"
        }))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200);
    let ct = resp
        .headers()
        .get("content-type")
        .unwrap()
        .to_str()
        .unwrap();
    assert!(ct.contains("junit"), "content-type 应为 junit: {ct}");
    let body = resp.text().unwrap();
    assert!(body.contains("<testsuites"), "junit 根元素: {body}");

    // package+普通对象混用 → 400
    let resp = http_client()
        .post(format!("{}/api/tests/aunit", _s.base_url))
        .json(&serde_json::json!({
            "objects": [
                {"type": "package", "name": "$TMP"},
                {"type": "class", "name": "CL_ABAP_TYPEDESCR"}
            ]
        }))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 400);
}

/// POST /api/atc/run —— 系统变体跑一个小对象（findings 数不锚定，验证 schema）。
/// A4H 实测小类 ~60s（variant=ZABAP_CLOUD_DEVELOPMENT）——用专属 240s 客户端。
#[test]
#[ignore]
fn atc_run_schema_holds() {
    let _s = start_server();
    let slow = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(240))
        .build()
        .unwrap();
    let resp = slow
        .post(format!("{}/api/atc/run", _s.base_url))
        .json(&serde_json::json!({
            "objects": [{"type": "class", "name": "ZCL_ABAPGIT_AFF_REGISTRY"}],
            "max_verdicts": 50
        }))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200, "{}", resp.text().unwrap());
    let v: serde_json::Value = resp.json().unwrap();
    assert!(
        v["variant"].as_str().is_some_and(|s| !s.is_empty()),
        "variant 缺失: {v}"
    );
    assert!(v["worklist_id"].as_str().is_some_and(|s| !s.is_empty()));
    assert!(v["objects"].is_array());
    assert!(v["total_findings"].as_u64().unwrap_or(9999) < 9999);
    // by_priority 是对象
    assert!(v["by_priority"].is_object());
}

/// CTS create → get → release → delete 闭环。
/// 已释放的请求 SAP 拒绝删除（ADT_TM_COMMON_EXCEPTION）——所以顺序是：
/// ① 请求 A：create → get → delete（未释放，验证 CRUD 与清理）；
/// ② 请求 B：create → release（验证释放；已释放请求**留在 trial 系统**，
///    每次跑残留一个——trial 无传输域风险，文档注明）。
#[test]
#[ignore]
fn cts_request_lifecycle() {
    let _s = start_server();
    let create = |desc: &str| {
        http_client()
            .post(format!("{}/api/cts/requests", _s.base_url))
            .json(&serde_json::json!({"type": "workbench", "description": desc}))
            .send()
            .unwrap()
    };
    // —— ① CRUD（不含 release）——
    let resp = create("sap-for-agents integration test");
    let status = resp.status();
    if status == 502 || status == 503 {
        // 无传输域配置的系统（trial 常见）：创建被 SAP 拒绝——契约仍应可读
        let text = resp.text().unwrap();
        assert!(
            text.contains("error") || text.contains("message"),
            "错误契约: {text}"
        );
        return;
    }
    assert_eq!(status, 200, "{}", resp.text().unwrap());
    let created: serde_json::Value = resp.json().unwrap();
    let number = created["number"].as_str().unwrap().to_string();
    assert!(!number.is_empty());

    let got: serde_json::Value = http_client()
        .get(format!("{}/api/cts/requests/{}", _s.base_url, number))
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(got["number"], number.as_str());
    assert_eq!(got["description"], "sap-for-agents integration test");
    assert_eq!(got["status"], "D");
    assert_eq!(got["released"], false);

    let del: serde_json::Value = http_client()
        .delete(format!("{}/api/cts/requests/{}", _s.base_url, number))
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(del["deleted"], true, "删除应成功: {del}");
    let resp = http_client()
        .get(format!("{}/api/cts/requests/{}", _s.base_url, number))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 404);

    // —— ② release（残留一个已释放请求，见函数注释）——
    let resp = create("sap-for-agents integration test (release check)");
    assert_eq!(resp.status(), 200);
    let created2: serde_json::Value = resp.json().unwrap();
    let number2 = created2["number"].as_str().unwrap().to_string();
    let rel: serde_json::Value = http_client()
        .post(format!(
            "{}/api/cts/requests/{}/release",
            _s.base_url, number2
        ))
        .send()
        .unwrap()
        .json()
        .unwrap();
    // 契约验证：业务失败也是 200 + released:false + status_text（A4H trial 实测
    // 偶发 abortrelapifail——STMS 侧问题，网关如实透出而非报错）；成功则
    // released:true。两种形态都算通过。
    assert!(rel["released"].is_boolean(), "released 应为布尔: {rel}");
    if rel["released"] == serde_json::json!(true) {
        let got2: serde_json::Value = http_client()
            .get(format!("{}/api/cts/requests/{}", _s.base_url, number2))
            .send()
            .unwrap()
            .json()
            .unwrap();
        assert_eq!(got2["status"], "R");
        assert_eq!(got2["released"], true);
    }
}

/// 未知传输请求号 → 400（客户端侧白名单校验先行）
#[test]
#[ignore]
fn cts_invalid_number_rejected() {
    let _s = start_server();
    let resp = http_client()
        .get(format!("{}/api/cts/requests/bad%20name!", _s.base_url))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 400);
}

// ========================================================================
// 远程 ABAP 调试面（v0.22）：全闭环——断点→触发→命中→栈→变量读写→步进→放行
// ========================================================================

/// 端到端调试闭环（P2 验收）：
/// 建测试类 → 设断点（临时通道，会话前） → 建会话（listen） → abap/run 触发
/// → 轮询至 stopped → 栈 → 读 LV_X=1 → 写 99 → 步过 → 读 100 → resume
/// → 触发方完成 → 关会话 → 断点被摘 listener 连带清空。
#[test]
#[ignore]
fn debug_session_full_loop() {
    let s = start_server();
    let c = http_client();
    let base = s.base_url.clone();
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let cls = format!("ZDBGIT{}", &stamp.to_string()[10..16]); // ≤30 字符
    let cls_lower = cls.to_lowercase();

    // 1) 建测试类（行号固定：run 方法里 lv_x = lv_x + 1 在第 12 行）
    let src = format!(
        "CLASS {cls_lower} DEFINITION PUBLIC FINAL CREATE PUBLIC.\n  PUBLIC SECTION.\n    INTERFACES if_oo_adt_classrun.\n    CLASS-METHODS run.\nENDCLASS.\nCLASS {cls_lower} IMPLEMENTATION.\n  METHOD if_oo_adt_classrun~main.\n    out->write( 'main' ).\n  ENDMETHOD.\n  METHOD run.\n    DATA(lv_x) = 1.\n    lv_x = lv_x + 1.\n  ENDMETHOD.\nENDCLASS."
    );
    let r = c
        .post(format!("{base}/api/objects/class/{cls}/create"))
        .json(&serde_json::json!({"description": "v0.22 debug integration probe", "source": src}))
        .send()
        .unwrap();
    assert_eq!(r.status(), 200, "建类失败: {}", r.text().unwrap());
    let created: serde_json::Value = serde_json::from_str(&{
        // 重新取响应体（上面 text 已消费）——改发一次 meta 确认激活
        let m = c
            .get(format!("{base}/api/objects/class/{cls}/meta"))
            .send()
            .unwrap();
        m.text().unwrap()
    })
    .unwrap();
    assert_eq!(created["active"], true, "测试类应已激活");

    // 2) 设断点（会话不存在也能设——断点是用户态身份，P0 实证）
    let r = c
        .post(format!("{base}/api/debug/breakpoints"))
        .json(&serde_json::json!({
            "targets": [{"kind": "class", "name": cls, "line": 12}]
        }))
        .send()
        .unwrap();
    assert_eq!(r.status(), 200, "设断点失败: {}", r.text().unwrap());
    let bp: serde_json::Value = r.json().unwrap();
    assert_eq!(bp["count"], 1, "断点应落位: {bp}");
    assert!(
        !bp["breakpoints"][0]["id"].as_str().unwrap_or("").is_empty(),
        "断点应有 id"
    );

    // 3) 建会话（listen 30s；也是 debuggee 的等待窗）
    let r = c
        .post(format!("{base}/api/debug/sessions"))
        .json(&serde_json::json!({"listen_secs": 30}))
        .send()
        .unwrap();
    assert_eq!(r.status(), 202, "建会话失败: {}", r.text().unwrap());
    let sess: serde_json::Value = r.json().unwrap();
    let sid = sess["sid"].as_str().unwrap().to_string();

    // 4) 后台触发（阻塞至 debug 结束）。留 2s 让 listener 完成服务端登记——
    //    202 返回时 listen POST 尚在途中，登记前撞断点的 debuggee 会被直接
    //    跳过（无 listener = 断点不生效），listener 便等满超时。
    std::thread::sleep(Duration::from_secs(2));
    let trig_base = base.clone();
    let trigger = std::thread::spawn(move || {
        let long = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(90))
            .build()
            .unwrap();
        long.post(format!("{trig_base}/api/abap/run"))
            .json(&serde_json::json!({"source": format!("{cls_lower}=>run( ).")}))
            .send()
            .unwrap()
            .json::<serde_json::Value>()
            .unwrap()
    });

    // 5) 轮询状态至 stopped（最长 25s）
    let deadline = Instant::now() + Duration::from_secs(25);
    let mut status = serde_json::Value::Null;
    loop {
        assert!(
            Instant::now() < deadline,
            "25s 内未命中断点（state={status}）"
        );
        status = c
            .get(format!("{base}/api/debug/sessions/{sid}"))
            .send()
            .unwrap()
            .json()
            .unwrap();
        if status["state"] == "stopped" {
            break;
        }
        assert_eq!(status["state"], "listening", "意外状态: {status}");
        std::thread::sleep(Duration::from_millis(400));
    }
    assert_eq!(
        status["position"]["line"], 12,
        "命中位置应为断点行: {status}"
    );

    // 6) 栈：帧 0 = 测试类 run 方法
    let r = c
        .get(format!("{base}/api/debug/sessions/{sid}/stack"))
        .send()
        .unwrap();
    assert_eq!(r.status(), 200);
    let stack: serde_json::Value = r.json().unwrap();
    assert_eq!(stack["frames"][0]["line"], 12);

    // 7) 变量：LV_X == "1"
    let r = c
        .get(format!("{base}/api/debug/sessions/{sid}/variables"))
        .send()
        .unwrap();
    assert_eq!(r.status(), 200);
    let vars: serde_json::Value = r.json().unwrap();
    let lvx = vars["variables"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["name"] == "LV_X")
        .expect("本地变量应含 LV_X")
        .clone();
    assert_eq!(
        lvx["value"].as_str().unwrap().trim(),
        "1",
        "步进前 LV_X 应为 1"
    );

    // 8) 写变量 99（写后回读确认）
    let r = c
        .put(format!("{base}/api/debug/sessions/{sid}/variables/LV_X"))
        .json(&serde_json::json!({"value": "99"}))
        .send()
        .unwrap();
    assert_eq!(r.status(), 200, "写变量失败: {}", r.text().unwrap());
    let w: serde_json::Value = r.json().unwrap();
    assert_eq!(w["confirmed"].as_str().unwrap().trim(), "99");

    // 9) 步过（lv_x = lv_x + 1 → 100）
    let r = c
        .post(format!("{base}/api/debug/sessions/{sid}/control"))
        .json(&serde_json::json!({"action": "step_over"}))
        .send()
        .unwrap();
    assert_eq!(r.status(), 200);
    let st: serde_json::Value = r.json().unwrap();
    assert_eq!(st["state"], "stopped");
    assert_eq!(st["position"]["line"], 13, "步过后应到第 13 行");

    // 10) 验证步进 + 写值的联合效果
    let r = c
        .get(format!("{base}/api/debug/sessions/{sid}/variables"))
        .send()
        .unwrap();
    let vars: serde_json::Value = r.json().unwrap();
    let lvx = vars["variables"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["name"] == "LV_X")
        .expect("LV_X 仍在");
    assert_eq!(
        lvx["value"].as_str().unwrap().trim(),
        "100",
        "99 + 1 = 100（写入真实生效）"
    );

    // 11) 放行（debuggee 结束）
    let r = c
        .post(format!("{base}/api/debug/sessions/{sid}/control"))
        .json(&serde_json::json!({"action": "resume"}))
        .send()
        .unwrap();
    assert_eq!(r.status(), 200);
    let fin: serde_json::Value = r.json().unwrap();
    assert_eq!(fin["ended"], true, "resume 应结束 debuggee: {fin}");

    // 12) 触发方正常返回
    let out = trigger.join().unwrap();
    assert_eq!(out["ok"], true, "触发方应完成: {out}");

    // 13) 关会话（detach + 摘 listener——连带清该用户全部外部断点）
    let r = c
        .delete(format!("{base}/api/debug/sessions/{sid}"))
        .send()
        .unwrap();
    assert_eq!(r.status(), 200);
    let closed: serde_json::Value = r.json().unwrap();
    assert_eq!(closed["closed"], true);

    // 14) 断点台账已被连带清空（SAP 语义实证）
    let r = c
        .get(format!("{base}/api/debug/breakpoints"))
        .send()
        .unwrap();
    let bps: serde_json::Value = r.json().unwrap();
    assert_eq!(bps["count"], 0, "摘 listener 后断点应为空: {bps}");

    // 15) 清理测试类
    let _ = c.delete(format!("{base}/api/objects/class/{cls}")).send();
}

/// 单对象导出→导入 round-trip（v0.26 混合引擎）：建包+类 → export/object
/// （abapgit 引擎直调已装库；文件集 = 源 + 元数据 XML）→ 原地导入回写 →
/// 断言 action/activated/readback.matches_input=true → 清理。
/// zip 与 xml 格式顺带覆盖（同一文件集换壳）。
#[test]
#[ignore]
fn single_object_export_import_roundtrip() {
    let _s = start_server();
    let sbase = format!("{}/api/s/a4h", _s.base_url);
    let pkg = format!("ZEXP_T{}", std::process::id() % 10000);
    let cls = format!("{}OBJ", pkg);
    let cls_low = cls.to_lowercase();
    let _ = http_client()
        .delete(format!("{}/objects/class/{}", sbase, cls))
        .send()
        .unwrap();
    let _ = http_client()
        .delete(format!("{}/objects/package/{}", sbase, pkg))
        .send()
        .unwrap();

    // ① 临时包（LOCAL 软件组件——ZLOCAL 的 J 型禁 PROG，class 也一并避开）
    let resp = http_client()
        .post(format!("{}/objects/package/{}/create", sbase, pkg))
        .json(&serde_json::json!(
            {"description": "single-object roundtrip", "software_component": "LOCAL"}
        ))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200, "包应创建: {}", resp.text().unwrap());
    let resp = http_client()
        .put(format!("{}/objects/class/{}/source", sbase, cls))
        .json(&serde_json::json!({
            "source": format!(
                "CLASS {c} DEFINITION PUBLIC FINAL CREATE PUBLIC.\n  PUBLIC SECTION.\n    METHODS say RETURNING VALUE(rv) TYPE string.\nENDCLASS.\nCLASS {c} IMPLEMENTATION.\n  METHOD say.\n    rv = 'roundtrip me'.\n  ENDMETHOD.\nENDCLASS.",
                c = cls_low
            ),
            "create": true, "description": "single-object roundtrip",
            "devclass": pkg
        }))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200, "类应创建: {}", resp.text().unwrap());

    // ② 导出（auto 引擎）：文件集含源 + 元数据 XML，包/目录字段正确
    let exp: serde_json::Value = http_client()
        .get(format!("{}/export/object/class/{}", sbase, cls))
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(exp["format"], "sap-for-agents-object-export/1");
    assert_eq!(exp["type"], "clas");
    assert_eq!(exp["package"], pkg.to_uppercase());
    assert_eq!(
        exp["engine"], "abapgit",
        "a4h 已装 abapGit——auto 应命中 abapgit 引擎"
    );
    let files = exp["files"].as_array().unwrap();
    assert!(
        files
            .iter()
            .any(|f| f["path"].as_str().unwrap().ends_with(".clas.abap")),
        "文件集应含主源: {:?}",
        files.iter().map(|f| &f["path"]).collect::<Vec<_>>()
    );
    assert!(
        files
            .iter()
            .any(|f| f["path"].as_str().unwrap().ends_with(".clas.xml")),
        "文件集应含元数据 XML"
    );
    let files_map: serde_json::Map<String, serde_json::Value> = files
        .iter()
        .map(|f| {
            (
                f["path"].as_str().unwrap().to_string(),
                f["content"].clone(),
            )
        })
        .collect();

    // ③ 导入回写（JSON files 形态）：原地更新 + 激活 + 回读一致
    let imp: serde_json::Value = http_client()
        .post(format!(
            "{}/import/object/{}?overwrite=true&activate=true",
            sbase,
            pkg.to_uppercase()
        ))
        .json(&serde_json::json!({"type": "clas", "name": cls, "files": files_map}))
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(imp["action"], "updated", "resp={}", imp);
    assert_eq!(imp["activated"], "activated", "resp={}", imp);
    assert_eq!(
        imp["readback"]["matches_input"], true,
        "回读应与输入逐字一致: {}",
        imp
    );

    // ④ dry_run 零写入预检
    let dry: serde_json::Value = http_client()
        .post(format!(
            "{}/import/object/{}?dry_run=true",
            sbase,
            pkg.to_uppercase()
        ))
        .json(&serde_json::json!({"type": "clas", "name": cls, "files": files_map}))
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(dry["dry_run"], true);
    assert_eq!(dry["action"], "planned");

    // ⑤ 清理
    let resp = http_client()
        .delete(format!("{}/objects/class/{}", sbase, cls))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200, "清理类: {}", resp.text().unwrap());
    let resp = http_client()
        .delete(format!("{}/objects/package/{}", sbase, pkg))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200, "清理包: {}", resp.text().unwrap());
}
