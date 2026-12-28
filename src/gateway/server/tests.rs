use super::*;
use http_body_util::BodyExt;
use tower::ServiceExt;

#[test]
fn runtime_mode_allows_only_delivery_port() {
    use axum::http::Method;
    let get = Method::GET;
    let post = Method::POST;
    // 放行：注册表读 + 平坦调用
    assert!(runtime_mode_allows(&get, "/api/registry"));
    assert!(runtime_mode_allows(&get, "/api/registry/z_calc"));
    assert!(runtime_mode_allows(&post, "/api/invokes/z_calc"));
    // 拦：注册表写、审计读、开发面全部
    assert!(!runtime_mode_allows(&post, "/api/registry/z_calc"));
    assert!(!runtime_mode_allows(&get, "/api/invokes/audit"));
    assert!(!runtime_mode_allows(&post, "/api/rfc"));
    assert!(!runtime_mode_allows(&get, "/api/functions/BAPI_X"));
    assert!(!runtime_mode_allows(&post, "/api/functions/search"));
    assert!(!runtime_mode_allows(&post, "/api/table/read"));
    assert!(!runtime_mode_allows(&get, "/api/dumps"));
    assert!(!runtime_mode_allows(
        &put_method(),
        "/api/objects/prog/Z/source"
    ));
    assert!(!runtime_mode_allows(&get, "/api/adt/runtime/dumps"));
    assert!(!runtime_mode_allows(&post, "/mcp"));
    // 非业务路径（公开页）不经此守卫（挂载在 api 路由层内）
}

fn put_method() -> axum::http::Method {
    axum::http::Method::PUT
}

#[test]
fn read_only_blocks_gateway_writes_only() {
    use axum::http::Method;
    // 签名收口为 &Uri（导入 dry_run 的 query 豁免需要查询串）：
    // 测试用字符串 → Uri 的小工具
    fn uri(s: &str) -> axum::http::Uri {
        s.parse().unwrap()
    }
    // 拦：objects 全量写 + replace + create + DELETE + ADT 写方法
    assert!(is_read_only_blocked(
        &Method::PUT,
        &uri("/api/objects/prog/Z/report/source")
    ));
    assert!(is_read_only_blocked(
        &Method::POST,
        &uri("/api/objects/prog/Z/replace")
    ));
    assert!(is_read_only_blocked(
        &Method::POST,
        &uri("/api/objects/prog/Z/create")
    ));
    assert!(is_read_only_blocked(
        &Method::DELETE,
        &uri("/api/objects/prog/Z")
    ));
    assert!(is_read_only_blocked(
        &Method::DELETE,
        &uri("/api/objects/func/Z_FM?group=ZG")
    ));
    assert!(is_read_only_blocked(
        &Method::POST,
        &uri("/api/adt/oo/classes/zcl_foo/source/main")
    ));
    assert!(is_read_only_blocked(
        &Method::DELETE,
        &uri("/api/adt/oo/classes/zcl_foo")
    ));
    // 放行：syntax（不落库）、objects 读（GET source）、ADT 读、rfc、其他端点
    assert!(!is_read_only_blocked(
        &Method::POST,
        &uri("/api/objects/prog/Z/syntax")
    ));
    assert!(!is_read_only_blocked(
        &Method::GET,
        &uri("/api/objects/prog/Z/source")
    ));
    assert!(!is_read_only_blocked(
        &Method::GET,
        &uri("/api/adt/runtime/dumps")
    ));
    assert!(!is_read_only_blocked(&Method::POST, &uri("/api/rfc")));
    assert!(!is_read_only_blocked(
        &Method::POST,
        &uri("/api/functions/search")
    ));
    // —— sapcli 借鉴批次（v0.21）——
    // 拦：abap run（创建临时对象）、CTS create/release/delete
    assert!(is_read_only_blocked(&Method::POST, &uri("/api/abap/run")));
    assert!(is_read_only_blocked(
        &Method::POST,
        &uri("/api/s/prd/abap/run")
    ));
    // 放行：abap/format（Pretty-Printer 无落盘）与所有 GET 导航/版本历史/context/grep 动词
    assert!(!is_read_only_blocked(
        &Method::POST,
        &uri("/api/abap/format")
    ));
    assert!(!is_read_only_blocked(
        &Method::POST,
        &uri("/api/objects/grep")
    ));
    assert!(is_read_only_blocked(
        &Method::POST,
        &uri("/api/objects/activate")
    ));
    assert!(is_read_only_blocked(
        &Method::POST,
        &uri("/api/objects/srvb/ZUI_DEMO/publish")
    ));
    assert!(is_read_only_blocked(
        &Method::DELETE,
        &uri("/api/objects/srvb/ZUI_DEMO/publish")
    ));
    assert!(is_read_only_blocked(
        &Method::PUT,
        &uri("/api/objects/msag/ZMSG/messages")
    ));
    assert!(!is_read_only_blocked(
        &Method::GET,
        &uri("/api/objects/msag/ZMSG/messages")
    ));
    assert!(!is_read_only_blocked(
        &Method::GET,
        &uri("/api/cts/requests")
    ));
    assert!(is_read_only_blocked(
        &Method::PUT,
        &uri("/api/cts/requests/A4HK900123")
    ));
    assert!(!is_read_only_blocked(
        &Method::GET,
        &uri("/api/objects/class/ZCL_FOO/where-used")
    ));
    assert!(!is_read_only_blocked(
        &Method::GET,
        &uri("/api/objects/class/ZCL_FOO/outline")
    ));
    assert!(!is_read_only_blocked(
        &Method::GET,
        &uri("/api/objects/class/ZCL_FOO/hierarchy")
    ));
    assert!(!is_read_only_blocked(
        &Method::GET,
        &uri("/api/objects/class/ZCL_FOO/context")
    ));
    assert!(!is_read_only_blocked(
        &Method::GET,
        &uri("/api/objects/class/ZCL_FOO/versions/00000")
    ));
    assert!(is_read_only_blocked(
        &Method::POST,
        &uri("/api/cts/requests")
    ));
    assert!(is_read_only_blocked(
        &Method::POST,
        &uri("/api/cts/requests/A4HK900123/release")
    ));
    assert!(is_read_only_blocked(
        &Method::DELETE,
        &uri("/api/cts/requests/A4HK900123")
    ));
    assert!(is_read_only_blocked(
        &Method::POST,
        &uri("/api/s/prd/cts/requests")
    ));
    // 放行：aunit/atc 执行与只读端点、CTS GET
    assert!(!is_read_only_blocked(
        &Method::POST,
        &uri("/api/tests/aunit")
    ));
    assert!(!is_read_only_blocked(&Method::POST, &uri("/api/atc/run")));
    assert!(!is_read_only_blocked(
        &Method::POST,
        &uri("/api/table/osql")
    ));
    assert!(!is_read_only_blocked(
        &Method::GET,
        &uri("/api/objects/search?q=X")
    ));
    assert!(!is_read_only_blocked(
        &Method::GET,
        &uri("/api/cts/requests/A4HK900123")
    ));
    assert!(!is_read_only_blocked(
        &Method::POST,
        &uri("/api/table/read")
    ));
    // —— v1.0.x 只读分级补归类（A4H 快照对账发现的三处不一致）——
    // 放行：语义只读的 POST——建前校验 / 删除前检查（ADT 校验资源，零写入；
    // 此前被对象面默认拦，令牌 read 角色却在可写系统上放行，两套门对不上）
    assert!(!is_read_only_blocked(
        &Method::POST,
        &uri("/api/objects/validate")
    ));
    assert!(!is_read_only_blocked(
        &Method::POST,
        &uri("/api/objects/delete-check")
    ));
    // 放行：免桥 ADT 面的读语义 POST——注册前预检 / pull 仿真（零写入）
    assert!(!is_read_only_blocked(
        &Method::POST,
        &uri("/api/repos/external-info")
    ));
    assert!(!is_read_only_blocked(
        &Method::POST,
        &uri("/api/repos/ZPKG/check")
    ));
    // 包名含 /（命名空间包）也按最后一段判定
    assert!(!is_read_only_blocked(
        &Method::POST,
        &uri("/api/repos/NS/SUBPKG/check")
    ));
    assert!(!is_read_only_blocked(
        &Method::GET,
        &uri("/api/repos/ZPKG/stage")
    ));
    // 拦：桥通道写面与切分支仍是写；放行清单只认上面两个动作
    assert!(is_read_only_blocked(&Method::POST, &uri("/api/repos")));
    assert!(is_read_only_blocked(
        &Method::POST,
        &uri("/api/repos/ZPKG/pull")
    ));
    assert!(is_read_only_blocked(
        &Method::POST,
        &uri("/api/repos/ZPKG/push")
    ));
    assert!(is_read_only_blocked(
        &Method::POST,
        &uri("/api/repos/ZPKG/branch")
    ));
    assert!(is_read_only_blocked(
        &Method::POST,
        &uri("/api/repos/install-bridge")
    ));
    assert!(is_read_only_blocked(
        &Method::DELETE,
        &uri("/api/repos/ZPKG")
    ));
    // 拦：quickfix 应用走写管线（锁→写→激活）——v1.0.0 漏在守卫之外，
    // 只有 MCP 工具拦了；提案仍是读
    assert!(is_read_only_blocked(
        &Method::POST,
        &uri("/api/quickfixes/apply")
    ));
    assert!(!is_read_only_blocked(
        &Method::POST,
        &uri("/api/quickfixes/proposals")
    ));
}

#[test]
fn read_only_safe_repo_post_only_two_read_actions() {
    // 纯函数的边界：只认 external-info 与 {package}/check（包名非空），
    // 其余（pull/push/branch/install-bridge/注册/退化路径）一律 false
    assert!(is_read_only_safe_repo_post("/api/repos/external-info"));
    assert!(is_read_only_safe_repo_post("/api/repos/ZPKG/check"));
    assert!(is_read_only_safe_repo_post("/api/repos/NS/SUBPKG/check"));
    assert!(!is_read_only_safe_repo_post("/api/repos"));
    assert!(!is_read_only_safe_repo_post("/api/repos/"));
    assert!(!is_read_only_safe_repo_post("/api/repos//check"));
    assert!(!is_read_only_safe_repo_post("/api/repos/check"));
    assert!(!is_read_only_safe_repo_post("/api/repos/ZPKG/pull"));
    assert!(!is_read_only_safe_repo_post("/api/repos/ZPKG/branch"));
    assert!(!is_read_only_safe_repo_post("/api/repos/external-info/x"));
    assert!(!is_read_only_safe_repo_post("/api/plugins/ZPKG/check"));
}

/// 默认拒绝语义的**全量路由清单**测试：对象面每条非 GET 路由 × 方法 ×
/// 期望结果。新端点接入时把新行加进这里——漏归类会先在这里暴露期望值，
/// 再决定是放行清单加项还是接受默认拦截（fail-closed 的 conscious 时刻）。
#[test]
fn read_only_default_deny_inventory() {
    use axum::http::Method;
    fn uri(s: &str) -> axum::http::Uri {
        s.parse().unwrap()
    }
    // (期望拦截, 方法, 路径, 说明)
    let cases: &[(bool, Method, &str, &str)] = &[
        // —— /api/adt/**（代理：写方法全拦，读放行）——
        (
            true,
            Method::POST,
            "/api/adt/oo/classes/zcl_x/source/main",
            "adt POST 写",
        ),
        (true, Method::PUT, "/api/adt/oo/classes/zcl_x", "adt PUT"),
        (
            true,
            Method::DELETE,
            "/api/adt/oo/classes/zcl_x",
            "adt DELETE",
        ),
        (
            true,
            Method::PATCH,
            "/api/adt/ddic/domains/zdom",
            "adt PATCH",
        ),
        (
            true,
            Method::POST,
            "/api/adt/activation",
            "adt POST 无例外（编排走内部通道不经此路由）",
        ),
        // —— /api/objects/**（PUT/DELETE 全拦；POST 白名单外默认拦）——
        (
            true,
            Method::PUT,
            "/api/objects/prog/Z/source",
            "objects 全量写",
        ),
        (
            true,
            Method::DELETE,
            "/api/objects/func/Z_FM?group=ZG",
            "objects 删除",
        ),
        (
            true,
            Method::POST,
            "/api/objects/prog/Z/replace",
            "objects replace",
        ),
        (
            true,
            Method::POST,
            "/api/objects/prog/Z/create",
            "objects create",
        ),
        (
            true,
            Method::POST,
            "/api/objects/activate",
            "objects 批量激活",
        ),
        (
            true,
            Method::POST,
            "/api/objects/srvb/ZUI/publish",
            "srvb publish",
        ),
        (
            true,
            Method::POST,
            "/api/objects/prog/Z/rename",
            "未知动作默认拦（fail-closed）",
        ),
        (
            false,
            Method::POST,
            "/api/objects/prog/Z/syntax",
            "syntax 不落库",
        ),
        (false, Method::POST, "/api/objects/grep", "grep 只读"),
        (
            false,
            Method::GET,
            "/api/objects/class/Z/meta",
            "objects 读",
        ),
        // —— /api/import/**（POST 全拦；dry_run 预检放行）——
        (true, Method::POST, "/api/import/package/ZP", "导入整批写"),
        (
            false,
            Method::POST,
            "/api/import/package/ZP?dry_run=true",
            "导入预检零写入",
        ),
        (
            true,
            Method::POST,
            "/api/import/package/ZP?activate=false",
            "非 dry_run 仍拦",
        ),
        // —— /api/cts/**（非 GET 全拦）——
        (true, Method::POST, "/api/cts/requests", "CTS 建"),
        (true, Method::PUT, "/api/cts/requests/A4HK900123", "CTS 改"),
        (
            true,
            Method::DELETE,
            "/api/cts/requests/A4HK900123",
            "CTS 删",
        ),
        (
            true,
            Method::POST,
            "/api/cts/requests/A4HK900123/release",
            "CTS release",
        ),
        (
            true,
            Method::POST,
            "/api/s/prd/cts/requests",
            "作用域形态同拦",
        ),
        (false, Method::GET, "/api/cts/requests", "CTS 读放行"),
        // —— */abap/run（创建即写）——
        (true, Method::POST, "/api/abap/run", "临时执行创建对象"),
        (true, Method::POST, "/api/s/prd/abap/run", "作用域形态同拦"),
        (
            false,
            Method::POST,
            "/api/abap/format",
            "Pretty-Printer 无落盘",
        ),
        // —— /api/debug/**（观察放行，变量写拦）——
        (
            true,
            Method::PUT,
            "/api/debug/sessions/dbg-1/variables/LV_X",
            "调试变量写",
        ),
        (
            true,
            Method::PUT,
            "/api/s/a4h/debug/sessions/dbg-1/variables/LV_X",
            "作用域变量写",
        ),
        (false, Method::POST, "/api/debug/sessions", "listen 观察"),
        (
            false,
            Method::POST,
            "/api/debug/sessions/dbg-1/control",
            "步进观察",
        ),
        (
            false,
            Method::POST,
            "/api/debug/breakpoints",
            "断点集（观察面）",
        ),
        (
            false,
            Method::DELETE,
            "/api/debug/breakpoints?all=true",
            "断点清（清理）",
        ),
        (
            false,
            Method::DELETE,
            "/api/debug/sessions/dbg-1",
            "会话清理",
        ),
        (
            false,
            Method::GET,
            "/api/debug/sessions/dbg-1/stack",
            "栈读",
        ),
        // —— v1 对象面的语义只读 POST（显式放行；v1.0.0 漏归类）——
        (
            false,
            Method::POST,
            "/api/objects/validate",
            "建前校验（ADT 校验资源，零写入）",
        ),
        (
            false,
            Method::POST,
            "/api/objects/delete-check",
            "删除前检查（只读）",
        ),
        // —— /api/quickfixes/**（提案读；应用走写管线，守卫 ⑨ + handler 兜底）——
        (
            false,
            Method::POST,
            "/api/quickfixes/proposals",
            "quickfix 提案（读）",
        ),
        (
            true,
            Method::POST,
            "/api/quickfixes/apply",
            "quickfix 应用（锁→写→激活）",
        ),
        // —— /api/repos/**（桥通道写面全拦；免桥 ADT 面读语义 POST 放行）——
        (true, Method::POST, "/api/repos", "注册 repo（持久表写）"),
        (true, Method::POST, "/api/repos/ZPKG/pull", "pull 反序列化"),
        (true, Method::POST, "/api/repos/ZPKG/push", "push"),
        (true, Method::POST, "/api/repos/ZPKG/branch", "切分支（写）"),
        (
            true,
            Method::POST,
            "/api/repos/install-bridge",
            "桥自装（写）",
        ),
        (
            true,
            Method::DELETE,
            "/api/repos/ZPKG",
            "注销 repo（持久表写）",
        ),
        (
            false,
            Method::POST,
            "/api/repos/external-info",
            "免桥面注册前预检（读语义 POST）",
        ),
        (
            false,
            Method::POST,
            "/api/repos/ZPKG/check",
            "免桥面 pull 仿真（零写入）",
        ),
        (
            false,
            Method::GET,
            "/api/repos/ZPKG/stage",
            "staging 清单读",
        ),
        // —— v1 其余写端点：路径不在守卫规则里，handler 内联 ensure_writable ——
        (
            false,
            Method::POST,
            "/api/rap/generators/srvb/preview",
            "守卫外：preview 零写入放行；generate/run 由 handler 拦",
        ),
        (
            false,
            Method::POST,
            "/api/debug/logpoints",
            "守卫外：logpoint 创建由 handler 拦",
        ),
        (
            true,
            Method::POST,
            "/api/atc/findings/atc:X,1,/exemption",
            "ATC 豁免提交（服务端状态变更）",
        ),
        // —— 执行面：不受 read_only 守卫（SAP 授权是边界）——
        (false, Method::POST, "/api/rfc", "RFC 调用"),
        (false, Method::POST, "/api/invokes/z_calc", "交付端口"),
        (false, Method::POST, "/mcp", "MCP 工具面"),
        (false, Method::POST, "/api/tests/aunit", "ABAP Unit"),
        (false, Method::POST, "/api/atc/run", "ATC"),
        (false, Method::POST, "/api/table/osql", "OpenSQL 预览"),
        (false, Method::POST, "/api/table/read", "RFC 读表"),
        (false, Method::POST, "/api/functions/search", "函数搜索"),
        // —— 配置面：不受 read_only 守卫（admin 门把守；settings 是开关本身）——
        (false, Method::PUT, "/api/settings", "热设置（含只读开关）"),
        (false, Method::POST, "/api/setup/system", "引导配置"),
        (false, Method::PUT, "/api/setup/system/a4h", "系统编辑"),
        (false, Method::PUT, "/api/setup/default", "切默认系统"),
        (
            false,
            Method::POST,
            "/api/setup/system/btp/authorize",
            "OAuth 授权",
        ),
        (false, Method::POST, "/api/admin/reload", "运行时重载"),
        (false, Method::PUT, "/api/registry/z_calc", "注册表记忆"),
        (false, Method::DELETE, "/api/registry/z_calc", "注册表删除"),
        (false, Method::POST, "/api/admin/restart", "进程重启"),
        // —— 无关路径不拦 ——
        (false, Method::POST, "/health", "探针"),
    ];
    for (blocked, method, path, why) in cases {
        assert_eq!(
            is_read_only_blocked(method, &uri(path)),
            *blocked,
            "{} {} —— {}",
            method,
            path,
            if why.is_empty() { "期望不符" } else { why }
        );
    }
}

/// 读取 axum 响应 body 为 String
async fn body_string(body: axum::body::Body) -> String {
    let bytes = body.collect().await.unwrap().to_bytes();
    String::from_utf8_lossy(&bytes).to_string()
}

/// POST /mcp 一次 JSON-RPC 往返（helper：MCP e2e 测试用）
async fn mcp_roundtrip(state: &SharedState, body: &str) -> serde_json::Value {
    let resp = app(state.clone())
        .oneshot(
            axum::http::Request::builder()
                .method(axum::http::Method::POST)
                .uri("/mcp")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), axum::http::StatusCode::OK);
    let body = body_string(resp.into_body()).await;
    serde_json::from_str(&body).expect("MCP 响应应为合法 JSON")
}

#[tokio::test]
async fn mcp_negotiates_protocol_and_lists_dev_loop_tools() {
    // ① 客户端请求未来版本 → 回落本服最新支持版本（不假装说客户端的版本）
    let v = mcp_roundtrip(
            &test_state(),
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2026-07-28"}}"#,
        )
        .await;
    assert_eq!(v["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(v["result"]["serverInfo"]["name"], "sap-for-agents");

    // ② 白名单内回显（2025-03-26 = Streamable HTTP 引入版，老客户端继续可用）
    let v = mcp_roundtrip(
            &test_state(),
            r#"{"jsonrpc":"2.0","id":2,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}"#,
        )
        .await;
    assert_eq!(v["result"]["protocolVersion"], "2025-03-26");

    // ③ tools/list 带上开发闭环工具（写→测→质量门→传输）
    let v = mcp_roundtrip(
        &test_state(),
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/list"}"#,
    )
    .await;
    let names: Vec<&str> = v["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    for expected in [
        "run_abap",
        "run_aunit",
        "run_atc",
        "cts_manage",
        "objects_search",
        "grep_source",
        "read_table_osql",
    ] {
        assert!(names.contains(&expected), "tools/list 缺少 {expected}");
    }
}

#[tokio::test]
async fn health_returns_ok() {
    let resp = static_app()
        .oneshot(
            axum::http::Request::builder()
                .uri("/health")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), axum::http::StatusCode::OK);
    let body = body_string(resp.into_body()).await;
    assert!(body.contains("\"status\":\"ok\""));
    // 版本随 liveness 免费带出（additive 字段）
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["version"], env!("CARGO_PKG_VERSION"));
}

#[tokio::test]
async fn openapi_json_serves_spec_with_host_derived_server() {
    let resp = static_app()
        .oneshot(
            axum::http::Request::builder()
                .uri("/openapi.json")
                .header("host", "192.168.1.5:9999")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), axum::http::StatusCode::OK);
    let ct = resp
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .unwrap()
        .to_str()
        .unwrap();
    assert!(
        ct.contains("application/json"),
        "Content-Type 应为 JSON: {ct}"
    );
    let body = body_string(resp.into_body()).await;
    let spec: serde_json::Value = serde_json::from_str(&body).expect("body 应为合法 JSON");
    assert_eq!(spec["openapi"], "3.0.3");
    // servers 按请求 Host 头推导
    assert_eq!(spec["servers"][0]["url"], "http://192.168.1.5:9999");
    // 核心端点在规范里
    assert!(spec["paths"]["/api/rfc"].is_object());
    assert!(spec["paths"]["/api/functions/search"].is_object());
}

#[tokio::test]
async fn agents_md_returns_markdown() {
    let resp = static_app()
        .oneshot(
            axum::http::Request::builder()
                .uri("/agents.md")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), axum::http::StatusCode::OK);
    let ct = resp
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .unwrap();
    assert!(ct.to_str().unwrap().contains("text/markdown"));
    let body = body_string(resp.into_body()).await;
    assert!(!body.is_empty());
    // 内容应包含项目名（验证编译期嵌入成功）
    assert!(body.contains("sap-for-agents") || body.contains("SAP"));
}

#[tokio::test]
async fn index_html_replaces_base_url_from_host_header() {
    let resp = static_app()
        .oneshot(
            axum::http::Request::builder()
                .uri("/")
                .header("host", "192.168.1.5:9999")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), axum::http::StatusCode::OK);
    let body = body_string(resp.into_body()).await;
    // Host 头应被替换进模板（不再含占位符）
    assert!(!body.contains("{{BASE_URL}}"));
    assert!(!body.contains("{{AGENTS_URL}}"));
    assert!(body.contains("http://192.168.1.5:9999"));
    // 页脚版本徽标：版本与 commit 都已注入（不再含占位符）
    assert!(!body.contains("{{VERSION}}"));
    assert!(!body.contains("{{COMMIT}}"));
    assert!(body.contains(&format!("v{}", env!("CARGO_PKG_VERSION"))));
    assert!(body.contains(crate::version::git_commit()));
    // 更新提示占位符同样被清（单测环境无缓存 → 隐藏，但替换必须发生）
    assert!(!body.contains("{{UPDATE_HINT_VISIBILITY}}"));
    assert!(!body.contains("{{LATEST_VERSION}}"));
    assert!(!body.contains("{{LATEST_URL}}"));
}

#[tokio::test]
async fn index_html_defaults_when_no_host_header() {
    let resp = static_app()
        .oneshot(
            axum::http::Request::builder()
                .uri("/")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), axum::http::StatusCode::OK);
    let body = body_string(resp.into_body()).await;
    assert!(body.contains("http://127.0.0.1:3000"));
}

// ====================================================================
// v0.16 多系统：作用域路由（全 lazy 池，不触 FFI）
// ====================================================================

use crate::systems::{SystemRegistry, SystemSpec};

/// 双系统测试注册表：a4h（默认）+ prd，全 lazy 池（无 SAP SDK 可构造）。
fn test_state() -> SharedState {
    test_state_at("127.0.0.1:3000")
}

/// 同 [`test_state`]，监听地址可指定（安全门测试用远程/通配形态）。
fn test_state_at(listen_addr: &str) -> SharedState {
    let cfg = crate::config::AppConfig {
        conn_params: vec![],
        listen_addr: listen_addr.into(),
        pool_size: 1,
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
        // 临时目录：setup POST（test:false）会把系统落盘到这里，
        // 不能指向仓库相对路径污染工作区（曾把 no-such.toml 扫进过 git）
        systems_file: std::env::temp_dir().join("sap-for-agents-test-systems.toml"),
        gateway_file: std::env::temp_dir().join("sap-for-agents-test-gateway.toml"),
        setup_enabled: true,
        setup_force: false,
        open_browser: false,
        lang: "EN".into(),
    };
    let direct = || {
        vec![
            ("ASHOST", "h".to_string()),
            ("SYSNR", "00".to_string()),
            ("CLIENT", "001".to_string()),
            ("USER", "u".to_string()),
            ("PASSWD", "p".to_string()),
        ]
    };
    let specs = vec![
        SystemSpec {
            name: "a4h".into(),
            is_default: true,
            conn_params: direct(),
            auth: crate::systems::AuthConfig {
                primary: crate::systems::AuthPrimary::Basic {
                    user: "u".into(),
                    passwd: "p".into(),
                },
                snc: None,
            },
            adt: None,
            adt_only: false,
            pool_size: None,
            idle_validate: None,
            request_timeout: None,
            read_only: None,
            policy: None,
            passwd_ref: None,
            adt_passwd_ref: None,
        },
        SystemSpec {
            name: "prd".into(),
            is_default: false,
            adt_only: false,
            conn_params: direct(),
            auth: crate::systems::AuthConfig {
                primary: crate::systems::AuthPrimary::Basic {
                    user: "u".into(),
                    passwd: "p".into(),
                },
                snc: None,
            },
            adt: Some(crate::systems::AdtConfig {
                base_url: Some(String::new()),
                auth: None,
                tls: None,
            }),
            pool_size: None,
            idle_validate: None,
            request_timeout: None,
            read_only: Some(true),
            policy: None,
            passwd_ref: None,
            adt_passwd_ref: None,
        },
    ];
    let reg: SystemRegistry = crate::systems::build_registry(specs, &cfg);
    Arc::new(reg)
}

#[tokio::test]
async fn setup_gate_allows_loopback_and_blocks_remote_or_rebinding() {
    // v0.20 方案 A：旧"配置后锁定"改为按部署形态判定——本机回环访问可写
    //（运行期改配置的核心诉求），远程未鉴权锁定，DNS rebinding Host 拦截
    crate::setup::init(true, false); // 开关开、未 force

    // 1) 回环监听 + 回环 Host：已配置部署也可写（test:false 免真实连接）
    let resp = app(test_state())
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/api/setup/system")
                    .header("content-type", "application/json")
                    .header("host", "127.0.0.1:3000")
                    .body(axum::body::Body::from(
                        r#"{"name":"x1","ashost":"h","sysnr":"00","client":"001","auth":{"basic":{"user":"u","passwd":"p"}},"test":false}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
    assert!(
        resp.status().is_success(),
        "本机回环写入应放行: {}",
        resp.status()
    );

    // 2) rebinding Host（恶意域名解析到 127.0.0.1，浏览器视角同源）：拦截
    let resp = app(test_state())
        .oneshot(
            axum::http::Request::builder()
                .method("PUT")
                .uri("/api/setup/system/a4h")
                .header("content-type", "application/json")
                .header("host", "evil.example.com:3000")
                .body(axum::body::Body::from(
                    r#"{"auth":{"basic":{"user":"attacker","passwd":"x"}}}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        axum::http::StatusCode::FORBIDDEN,
        "rebinding Host 应拦截"
    );
    let body = body_string(resp.into_body()).await;
    assert!(
        body.contains("SETUP_LOCKED"),
        "错误键应为 SETUP_LOCKED: {body}"
    );

    // 3) 非回环监听 + 未鉴权：锁定（本机 Host 也一样——监听形态先判）
    let resp = app(test_state_at("0.0.0.0:3000"))
        .oneshot(
            axum::http::Request::builder()
                .method("PUT")
                .uri("/api/setup/default")
                .header("content-type", "application/json")
                .header("host", "192.168.1.5:3000")
                .body(axum::body::Body::from(r#"{"name":"a4h"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        axum::http::StatusCode::FORBIDDEN,
        "远程未鉴权应锁定"
    );
    let body = body_string(resp.into_body()).await;
    assert!(
        body.contains("SETUP_LOCKED"),
        "错误键应为 SETUP_LOCKED: {body}"
    );

    // 4) force 豁免一切形态
    crate::setup::init(true, true);
    let resp = app(test_state_at("0.0.0.0:3000"))
        .oneshot(
            axum::http::Request::builder()
                .method("PUT")
                .uri("/api/setup/default")
                .header("content-type", "application/json")
                .header("host", "192.168.1.5:3000")
                .body(axum::body::Body::from(r#"{"name":"a4h"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(
        resp.status().is_success(),
        "force 后应放行: {}",
        resp.status()
    );
    crate::setup::init(true, false); // 还原默认，避免污染并行测试
}

#[tokio::test]
async fn settings_get_put_roundtrip_hot_values() {
    // v0.20 第二期：GET 三层清单；PUT 热改即生效并落盘 gateway 文件。
    // HotSettings 是进程全局——测试末尾必须还原，避免污染并行测试。
    let app = app(test_state());
    let gateway_file = std::env::temp_dir().join("sap-for-agents-test-gateway.toml");
    let _ = std::fs::remove_file(&gateway_file);

    // 1) GET：三层结构齐备
    let resp = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .uri("/api/settings")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), axum::http::StatusCode::OK);
    let v: serde_json::Value = serde_json::from_str(&body_string(resp.into_body()).await).unwrap();
    assert!(v["hot"]["request_timeout_secs"].is_object());
    assert!(v["apply_on_system_rebuild"]["pool_size"].is_object());
    assert!(v["apply_on_restart"]["listen_addr"].is_object());

    // 2) PUT：改限流/排空 → 200；GET 反映新值，来源 file
    let resp = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method("PUT")
                .uri("/api/settings")
                .header("content-type", "application/json")
                .header("host", "127.0.0.1:3000") // 安全门：回环 Host
                .body(axum::body::Body::from(
                    r#"{"rate_limit_rps":5,"drain_secs":9}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), axum::http::StatusCode::OK);
    let resp = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .uri("/api/settings")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_str(&body_string(resp.into_body()).await).unwrap();
    assert_eq!(v["hot"]["rate_limit_rps"]["value"], 5);
    assert_eq!(v["hot"]["rate_limit_rps"]["source"], "file");
    assert_eq!(v["hot"]["drain_secs"]["value"], 9);

    // 3) 非法值 → 400 SETTING_PARAM_INVALID；重启档键 → 422（deny_unknown_fields）
    let resp = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method("PUT")
                .uri("/api/settings")
                .header("content-type", "application/json")
                .header("host", "127.0.0.1:3000")
                .body(axum::body::Body::from(r#"{"request_timeout_secs":0}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), axum::http::StatusCode::BAD_REQUEST);
    let body = body_string(resp.into_body()).await;
    assert!(body.contains("SETTING_PARAM_INVALID"), "{body}");
    let resp = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method("PUT")
                .uri("/api/settings")
                .header("content-type", "application/json")
                .header("host", "127.0.0.1:3000")
                .body(axum::body::Body::from(r#"{"listen_addr":"1.2.3.4:3000"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), axum::http::StatusCode::UNPROCESSABLE_ENTITY);

    // 4) 还原（清全局态与落盘文件，避免污染并行测试）
    let resp = app
        .oneshot(
            axum::http::Request::builder()
                .method("PUT")
                .uri("/api/settings")
                .header("content-type", "application/json")
                .header("host", "127.0.0.1:3000")
                .body(axum::body::Body::from(
                    r#"{"rate_limit_rps":0,"drain_secs":5}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), axum::http::StatusCode::OK);
    let _ = std::fs::remove_file(&gateway_file);
}

#[tokio::test]
async fn admin_restart_and_reload_gated_like_config_writes() {
    // v0.20：restart/reload 是配置面动作，与配置写同一道门。
    // 只测 403 与回环放行——restart 的 202 路径会真的 process::exit(0)，不能进测试。
    crate::setup::init(true, false);

    // 远程未鉴权 → 403（restart）
    let resp = app(test_state_at("0.0.0.0:3000"))
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/api/admin/restart")
                .header("host", "192.168.1.5:3000")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), axum::http::StatusCode::FORBIDDEN);
    let body = body_string(resp.into_body()).await;
    assert!(body.contains("SETUP_LOCKED"), "{body}");

    // 远程未鉴权 → 403（reload 作用域形态）
    let resp = app(test_state_at("0.0.0.0:3000"))
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/api/s/a4h/admin/reload")
                .header("host", "192.168.1.5:3000")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), axum::http::StatusCode::FORBIDDEN);

    // 本机回环 → reload 放行（池换代在 lazy 池上无 FFI，安全）
    let resp = app(test_state())
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/api/s/a4h/admin/reload")
                .header("host", "127.0.0.1:3000")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(
        resp.status().is_success(),
        "回环 reload 应放行: {}",
        resp.status()
    );
}

#[tokio::test]
async fn systems_endpoint_lists_all_systems() {
    let resp = app(test_state())
        .oneshot(
            axum::http::Request::builder()
                .uri("/api/systems")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), axum::http::StatusCode::OK);
    let body = body_string(resp.into_body()).await;
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["count"], 2);
    assert_eq!(v["default"], "a4h");
    let prd = &v["systems"].as_array().unwrap()[1];
    assert_eq!(prd["name"], "prd");
    assert_eq!(prd["default"], false);
    assert_eq!(prd["read_only"], true);
    assert_eq!(prd["adt"], false, "adt_base_url 显式空串 = 禁用");
}

#[tokio::test]
async fn scope_unknown_system_returns_404_with_key() {
    let resp = app(test_state())
        .oneshot(
            axum::http::Request::builder()
                .uri("/api/s/nope/rfc")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), axum::http::StatusCode::NOT_FOUND);
    let body = body_string(resp.into_body()).await;
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["error"]["key"], "SYSTEM_UNKNOWN");
    // 错误信息附可用系统清单（出路可见）
    assert!(v["error"]["message"].as_str().unwrap().contains("a4h"));
    assert!(v["error"]["message"].as_str().unwrap().contains("prd"));
}

#[tokio::test]
async fn scope_prefix_rewrites_to_unprefixed_route() {
    // /api/s/{sys}/version → /api/version（公开、纯本地、零 SAP 依赖）
    let resp = app(test_state())
        .oneshot(
            axum::http::Request::builder()
                .uri("/api/s/prd/version")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        axum::http::StatusCode::OK,
        "作用域前缀应改写命中 /api/version"
    );
    let body = body_string(resp.into_body()).await;
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["name"], "sap-for-agents");
    // 多系统全景块
    assert!(v["systems"]["prd"].is_object(), "systems 块含 prd");
    assert_eq!(v["systems"]["prd"]["read_only"], true);
}

#[tokio::test]
async fn scope_ready_maps_to_public_ready_route() {
    // POST /ready 未注册（只挂 GET）→ 405。证明 /api/s/{sys}/ready 被改写到
    // /ready（若未改写会是 404 fallback），且不触发 SAP ping（快而确定）。
    let resp = app(test_state())
        .oneshot(
            axum::http::Request::builder()
                .method(axum::http::Method::POST)
                .uri("/api/s/a4h/ready")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), axum::http::StatusCode::METHOD_NOT_ALLOWED);
}

#[tokio::test]
async fn scope_query_string_survives_rewrite() {
    // query 应原样保留：/api/s/a4h/agents-demo?q=x → /agents-demo?q=x
    // 用一个不存在的端点验证改写后路径带 query（404 fallback 而非 panic）
    let resp = app(test_state())
        .oneshot(
            axum::http::Request::builder()
                .uri("/api/s/a4h/nonexistent?flag=1")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    // 改写为 /api/nonexistent?flag=1 → 鉴权层放行（无 key）→ fallback 404 JSON
    assert_eq!(resp.status(), axum::http::StatusCode::NOT_FOUND);
    let body = body_string(resp.into_body()).await;
    assert!(body.contains("error"), "fallback 应返回 JSON 404: {body}");
}

#[tokio::test]
async fn unprefixed_health_still_works() {
    // 兼容承诺：无前缀路径不经作用域逻辑，行为与 v0.15 一致
    let resp = app(test_state())
        .oneshot(
            axum::http::Request::builder()
                .uri("/health")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), axum::http::StatusCode::OK);
    let body = body_string(resp.into_body()).await;
    assert!(body.contains("\"status\":\"ok\""));
}

// ====================================================================
// v0.17 未配置模式 + setup 引导（全 lazy / test:false，不触 FFI）
// ====================================================================

/// 未配置状态：空注册表 + systems_file 指向不存在的临时文件。
fn unconfigured_state(toml_path: &std::path::Path) -> SharedState {
    let cfg = crate::config::AppConfig {
        conn_params: vec![],
        listen_addr: "127.0.0.1:3000".into(),
        pool_size: 1,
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
        systems_file: toml_path.to_path_buf(),
        gateway_file: std::env::temp_dir().join("sap-gw-unconf-gateway.toml"),
        setup_enabled: true,
        setup_force: false,
        open_browser: false,
        lang: "EN".into(),
    };
    Arc::new(crate::systems::build_registry(vec![], &cfg))
}

#[tokio::test]
async fn unconfigured_setup_flow_end_to_end() {
    let dir = std::env::temp_dir().join(format!("sap-gw-setup-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let toml_path = dir.join("systems.toml");
    let _ = std::fs::remove_file(&toml_path);
    let app = app(unconfigured_state(&toml_path));

    // 1) 引导状态：未配置 + 可写 + 字段清单（Agent 采访用户的依据）
    let resp = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .uri("/api/setup")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), axum::http::StatusCode::OK);
    let v: serde_json::Value = serde_json::from_str(&body_string(resp.into_body()).await).unwrap();
    assert_eq!(v["configured"], false);
    assert_eq!(v["writable"], true);
    assert!(!v["fields"].as_array().unwrap().is_empty());

    // 2) 业务端点统一 503 SYSTEM_NOT_CONFIGURED（Sap 提取器拒绝，指向引导）
    let resp = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .uri("/ready")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), axum::http::StatusCode::SERVICE_UNAVAILABLE);
    let body = body_string(resp.into_body()).await;
    assert!(
        body.contains("SYSTEM_NOT_CONFIGURED"),
        "应指向未配置引导: {body}"
    );

    // 3) 引导写入（test:false 跳过试连——CI 无 SAP SDK）→ 落盘 + 热加载
    let req_body = serde_json::json!({
        "name": "a4h", "ashost": "vhcala4h", "sysnr": "00",
        "client": "001", "auth": {"basic": {"user": "dev", "passwd": "pw"}},
        "test": false,
    });
    let resp = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method(axum::http::Method::POST)
                .uri("/api/setup/system")
                .header("content-type", "application/json")
                .header("host", "127.0.0.1:3000") // v0.20 安全门：无鉴权写入要求回环 Host
                .body(axum::body::Body::from(req_body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), axum::http::StatusCode::OK);
    let v: serde_json::Value = serde_json::from_str(&body_string(resp.into_body()).await).unwrap();
    assert_eq!(v["saved"], true);
    assert_eq!(v["default"], true, "首个系统无条件成为默认");
    assert_eq!(v["connection"]["tested"], false);
    let written = std::fs::read_to_string(&toml_path).unwrap();
    assert!(written.contains("[systems.a4h]"), "配置应落盘: {written}");

    // 4) 系统清单确认热加载生效（无需重启）
    let resp = app
        .oneshot(
            axum::http::Request::builder()
                .uri("/api/systems")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_str(&body_string(resp.into_body()).await).unwrap();
    assert_eq!(v["count"], 1);
    assert_eq!(v["default"], "a4h");
    let _ = std::fs::remove_file(&toml_path);
}

#[tokio::test]
async fn setup_rejects_bad_input_without_writing() {
    let dir = std::env::temp_dir().join(format!("sap-gw-setup-bad-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let toml_path = dir.join("systems.toml");
    let _ = std::fs::remove_file(&toml_path);
    let app = app(unconfigured_state(&toml_path));

    // 拼写错误的字段 → 422（deny_unknown_fields 拦截），不落盘
    let resp = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method(axum::http::Method::POST)
                .uri("/api/setup/system")
                .header("content-type", "application/json")
                .header("host", "127.0.0.1:3000") // v0.20 安全门：无鉴权写入要求回环 Host
                .body(axum::body::Body::from(
                    serde_json::json!({"name": "x", "ashost": "h", "sysnr": "00",
                                           "auth": {"basic": {"user": "u", "passwd": "p"}},
                                           "hostname_typo": "oops", "test": false})
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), axum::http::StatusCode::UNPROCESSABLE_ENTITY);
    assert!(!toml_path.exists(), "非法输入不应写文件");

    // 缺连接目标 → 400 SETUP_PARAM_INVALID
    let resp = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method(axum::http::Method::POST)
                .uri("/api/setup/system")
                .header("content-type", "application/json")
                .header("host", "127.0.0.1:3000") // v0.20 安全门：无鉴权写入要求回环 Host
                .body(axum::body::Body::from(
                    serde_json::json!({"name": "x",
                                           "auth": {"basic": {"user": "u", "passwd": "p"}},
                                           "test": false})
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), axum::http::StatusCode::BAD_REQUEST);
    let body = body_string(resp.into_body()).await;
    assert!(body.contains("SETUP_PARAM_INVALID"), "应报参数错误: {body}");
    assert!(!toml_path.exists(), "校验失败不应写文件");
}

#[tokio::test]
async fn setup_page_serves_both_languages() {
    // /setup 引导页：公开、双语（?lang 切换），含交接文字模板与状态 JS。
    // 用 test_state（已配置）也不影响——页面是静态模板，状态由前端拉取。
    let app = app(test_state());
    for (uri, marker) in [
        ("/setup", "Configuration Console"),         // 默认英文
        ("/setup?lang=en", "Configuration Console"), // 显式英文
        ("/setup?lang=zh", "配置台"),                // 中文
    ] {
        let resp = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri(uri)
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::OK, "GET {uri}");
        let body = body_string(resp.into_body()).await;
        assert!(body.contains(marker), "{uri} 应含「{marker}」");
        // 交接文字模板：{{ORIGIN}} 占位由前端 JS 替换为实际地址
        assert!(
            body.contains("handoff-tpl") && body.contains("{{ORIGIN}}"),
            "{uri} 应含交接文字模板"
        );
    }
    // Accept-Language: zh → 中文
    let resp = app
        .oneshot(
            axum::http::Request::builder()
                .uri("/setup")
                .header("accept-language", "zh-CN,zh;q=0.9,en;q=0.8")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let body = body_string(resp.into_body()).await;
    assert!(body.contains("配置台"), "Accept-Language: zh 应出中文页");
}

// ====================================================================
// v1.0.0 路由集成锁。真机核对教训（2026-12-23）：handler 单测全绿但
// server.rs 漏 merge——9 个 v1 模块（compact_endpoints/complete/
// cloud_readiness/refactor/logpoints/rapgen/users/traces/ui）全部
// 404。本测试把 v1 全量路径过一遍真 app：任何请求命中 fallback
// （body 含 ROUTE_NOT_FOUND）即失败。断言的是"路由已挂"而非业务
// 结果——无 SAP/无网络下各 handler 的 4xx/5xx 都算通过。
// ====================================================================
#[tokio::test]
async fn v1_routes_are_all_wired() {
    // cloud/check 走离线兜底（避免测试内出网；cloud 单测均为 fixture，不受影响）
    std::env::set_var("SAP_CLOUDIFICATION_OFFLINE", "1");
    let app = app(test_state());
    let cases: Vec<(axum::http::Method, &str)> = vec![
        // P0 能力探测
        (axum::http::Method::GET, "/api/caps"),
        // P1 quickfix / 豁免 / diff / 删除检查
        (axum::http::Method::POST, "/api/quickfixes/proposals"),
        (axum::http::Method::POST, "/api/quickfixes/apply"),
        (
            axum::http::Method::GET,
            "/api/atc/findings/atc:X,1,/exemption",
        ),
        (axum::http::Method::GET, "/api/cts/requests/A4HK900000/diff"),
        (
            axum::http::Method::GET,
            "/api/objects/prog/ZX/diff?from=0&to=1",
        ),
        (axum::http::Method::POST, "/api/objects/delete-check"),
        // P2 方法级 / 重构 / 补全
        (
            axum::http::Method::GET,
            "/api/objects/class/ZCL_X/methods/MAIN",
        ),
        (axum::http::Method::GET, "/api/objects/class/ZCL_X/includes"),
        (axum::http::Method::POST, "/api/refactoring"),
        (axum::http::Method::POST, "/api/abap/complete"),
        // P3 观察点 / 日志点
        (
            axum::http::Method::POST,
            "/api/debug/sessions/dbg-x/watchpoints",
        ),
        (axum::http::Method::GET, "/api/debug/logpoints"),
        // P4 Clean Core
        (axum::http::Method::POST, "/api/cloud/check"),
        // P6 SAT 追踪
        (axum::http::Method::GET, "/api/traces"),
        (axum::http::Method::GET, "/api/traces/requests"),
        (axum::http::Method::POST, "/api/traces/parameters"),
        // P7 权限 / UI / 审计
        (axum::http::Method::GET, "/api/users"),
        (axum::http::Method::GET, "/api/audit"),
        (axum::http::Method::GET, "/logs"),
        // P9 RAP 生成器 + 服务发布
        (axum::http::Method::GET, "/api/rap/generators"),
        (axum::http::Method::POST, "/api/rap/run"),
        (
            axum::http::Method::GET,
            "/api/objects/srvb/ZB_DETAILS/details",
        ),
        (axum::http::Method::POST, "/api/services/odatav2/publish"),
        (axum::http::Method::POST, "/api/services/odatav2/unpublish"),
        // P8 小端点补齐包
        (axum::http::Method::POST, "/api/objects/validate"),
        (axum::http::Method::GET, "/api/objects/inactive"),
        (
            axum::http::Method::GET,
            "/api/objects/prog/ZX/main-programs",
        ),
        (
            axum::http::Method::POST,
            "/api/objects/class/ZX/test-include",
        ),
        (
            axum::http::Method::GET,
            "/api/objects/prog/ZX/textelements/symbols",
        ),
        (
            axum::http::Method::POST,
            "/api/cts/requests/A4HK900000/objects",
        ),
        (
            axum::http::Method::GET,
            "/api/compare/source?object=prog:ZX&systems=a4h,a4h",
        ),
        // P5+P10 abapGit ADT 面
        (axum::http::Method::POST, "/api/repos/external-info"),
    ];
    for (method, path) in cases {
        let req = axum::http::Request::builder()
            .method(method.clone())
            .uri(path)
            .header("content-type", "application/json")
            .body(axum::body::Body::from("{}"))
            .unwrap();
        let resp =
            tokio::time::timeout(std::time::Duration::from_secs(10), app.clone().oneshot(req))
                .await
                .unwrap_or_else(|_| panic!("响应超时: {method} {path}"))
                .unwrap();
        let status = resp.status();
        let body = body_string(resp.into_body()).await;
        assert!(
            !body.contains("ROUTE_NOT_FOUND"),
            "v1 路由漏挂: {method} {path} → {status} {body}"
        );
    }
}

/// v1.0.x 只读分级的端到端锁（技能快照对账发现的三处不一致）：经真 app
/// 打只读系统（`prd`，见 test_state_at；ADT 显式禁用，零网络），把守卫
/// 中间件真的走一遍。此前 REST `quickfixes/apply` 在只读系统无任何检查，
/// 而 `validate` / `delete-check` 与免桥面 `external-info` / `check` 这些
/// 读语义 POST 反被默认拦（令牌 read 角色放行、守卫拦，两套门对不上）。
#[tokio::test]
async fn read_only_grading_of_v1_endpoints_through_real_app() {
    let app = app(test_state());
    async fn post(app: &Router, path: &str) -> (axum::http::StatusCode, String) {
        let req = axum::http::Request::builder()
            .method(axum::http::Method::POST)
            .uri(path)
            .header("content-type", "application/json")
            .body(axum::body::Body::from("{}"))
            .unwrap();
        let resp =
            tokio::time::timeout(std::time::Duration::from_secs(10), app.clone().oneshot(req))
                .await
                .unwrap_or_else(|_| panic!("响应超时: {path}"))
                .unwrap();
        let status = resp.status();
        (status, body_string(resp.into_body()).await)
    }
    let is_read_only = |status: axum::http::StatusCode, body: &str| {
        status == axum::http::StatusCode::FORBIDDEN && body.contains("READ_ONLY")
    };
    // 拦：quickfix 应用（走写管线）与免桥面切分支
    for path in [
        "/api/s/prd/quickfixes/apply",
        "/api/s/prd/repos/ZPKG/branch",
    ] {
        let (status, body) = post(&app, path).await;
        assert!(
            is_read_only(status, &body),
            "{path} 在只读系统应 403 READ_ONLY，得到 {status} {body}"
        );
    }
    // 放行：语义只读的 POST 不再被守卫拦——能力门 / ADT 未启用的 5xx 属正常
    for path in [
        "/api/s/prd/quickfixes/proposals",
        "/api/s/prd/objects/validate",
        "/api/s/prd/objects/delete-check",
        "/api/s/prd/repos/external-info",
        "/api/s/prd/repos/ZPKG/check",
    ] {
        let (status, body) = post(&app, path).await;
        assert!(
            !is_read_only(status, &body),
            "{path} 是读语义，不应 403 READ_ONLY：{status} {body}"
        );
    }
}
