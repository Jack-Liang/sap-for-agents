use super::*;

#[test]
fn manifest_covers_core_workflow() {
    let tools = tools_manifest();
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    for expected in [
        "search_functions",
        "get_function_interface",
        "get_function_doc",
        "invoke_rfc",
        "read_function_source",
        "read_program_source",
        "get_ddic_type",
        "get_ddic_field",
        "read_table",
        "list_dumps",
        "get_dump_detail",
        "get_gateway_info",
        "list_registry_apis",
        "syntax_check",
        // 开发闭环补齐（v0.28）：执行 → 测试 → 质量门 → 传输
        "run_abap",
        "run_aunit",
        "run_atc",
        "cts_manage",
        "objects_search",
        "grep_source",
        "read_table_osql",
        // v1.0.0 功能面（P1-P9 镜像）
        "quickfix_proposals",
        "quickfix_apply",
        "atc_exempt_manage",
        "transport_diff",
        "object_diff",
        "delete_check",
        "get_method_source",
        "set_method_source",
        "refactor_manage",
        "complete_code",
        "watchpoint_manage",
        "logpoint_manage",
        "cloud_check",
        "trace_manage",
        "rap_manage",
    ] {
        assert!(names.contains(&expected), "缺少工具 {expected}");
    }
    // v1 核心工具数锁面（33 基线 + 15 v1 = 48）。thin_plugins 是热发现尾巴
    // （数量随 plugins/ 目录漂移，设计上不进锁面）；且插件注册表是全局状态，
    // 其它测试并行触发 rescan 会往 tools_manifest() 里追加插件工具——直接锁
    // 总数会随并行调度漂移（CI 实证 51 vs 48）。按名字剔除插件工具后锁核心。
    let plugin_names: std::collections::HashSet<String> = crate::thin_plugins::mcp_tool_defs()
        .iter()
        .map(|t| t["name"].as_str().unwrap_or("").to_string())
        .collect();
    let core: Vec<&Value> = tools
        .iter()
        .filter(|t| !plugin_names.contains(t["name"].as_str().unwrap_or("")))
        .collect();
    assert_eq!(
        core.len(),
        48,
        "v1 核心工具清单数量漂移——增删工具请同步本测试"
    );
    for v1 in v1_tool_names() {
        let t = tools.iter().find(|t| t["name"].as_str() == Some(v1));
        assert!(t.is_some(), "v1 工具 {v1} 缺 manifest 条目");
        assert!(t.unwrap()["inputSchema"].is_object(), "{v1} 缺 inputSchema");
    }
    // 每个工具都有 inputSchema 且 invoke_rfc 必填 func_name
    for t in &tools {
        assert!(t["inputSchema"].is_object(), "{} 缺 inputSchema", t["name"]);
    }
    let invoke = tools.iter().find(|t| t["name"] == "invoke_rfc").unwrap();
    assert_eq!(invoke["inputSchema"]["required"][0], "func_name");
    // retry 必须出现在 schema 里：写 BAPI 调用方需要显式传 false 防双执行
    // （字段本就存在于 InvokeRequest，仅 schema 曾漏声明）
    assert!(
        invoke["inputSchema"]["properties"]["retry"].is_object(),
        "invoke_rfc 缺 retry 属性"
    );
}

#[test]
fn protocol_negotiation_echoes_supported_and_falls_back() {
    // 白名单内回显（2025-03-26 = Streamable HTTP 引入版）
    assert_eq!(negotiate_version(Some("2025-03-26")), "2025-03-26");
    assert_eq!(negotiate_version(Some("2025-06-18")), "2025-06-18");
    // 未来/更老版本与缺失：回落本服最新支持版本，由客户端决定去留——
    // 绝不假装说客户端请求的版本
    assert_eq!(negotiate_version(Some("2026-07-28")), PROTOCOL_LATEST);
    assert_eq!(negotiate_version(Some("2024-11-05")), PROTOCOL_LATEST);
    assert_eq!(negotiate_version(None), PROTOCOL_LATEST);
}

#[test]
fn structured_content_gated_on_negotiated_version() {
    // ISO 日期串字典序即时间序
    assert!(supports_structured("2025-06-18"));
    assert!(!supports_structured("2025-03-26"));
}

#[test]
fn tool_ok_carries_structured_content_alongside_text() {
    let payload = json!({ "ok": true, "count": 1 });
    let s = tool_ok(payload.clone(), true);
    assert_eq!(s["isError"], false);
    assert_eq!(s["structuredContent"], payload, "结构化通道携带原载荷");
    assert!(
        s["content"][0]["text"].is_string(),
        "text 通道保留（老客户端/人类可读）"
    );
    // 老协商版本不出现 structuredContent 键（而非 null）
    let plain = tool_ok(payload, false);
    assert!(plain.get("structuredContent").is_none());
}
