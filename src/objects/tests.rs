use super::*;

#[test]
fn inactive_list_parses_object_refs_only() {
    let body = r#"<?xml version="1.0" encoding="UTF-8"?>
<ioc:inactiveObjects xmlns:ioc="http://www.sap.com/adt/ioc" xmlns:adtcore="http://www.sap.com/adt/core">
  <ioc:entry>
    <ioc:object user="DEVELOPER" deleted="false">
      <ioc:ref adtcore:name="ZAPPEND_DEMO" adtcore:type="TABL/DA" adtcore:uri="/sap/bc/adt/ddic/structures/zappend_demo"/>
    </ioc:object>
    <ioc:transport>
      <ioc:ref adtcore:name="A4HK900123" adtcore:uri="/sap/bc/adt/cts/transportrequests/A4HK900123"/>
    </ioc:transport>
  </ioc:entry>
  <ioc:entry>
    <ioc:object user="OTHER">
      <ioc:ref adtcore:name="ZPROG" adtcore:type="PROG/P" adtcore:uri="/sap/bc/adt/programs/programs/zprog"/>
    </ioc:object>
  </ioc:entry>
</ioc:inactiveObjects>"#;
    let uris = parse_inactive_object_uris(body);
    // transport 槽的 ref 必须被排除，object 槽的两条都拿到
    assert_eq!(uris.len(), 2);
    assert!(uris.contains(&"/sap/bc/adt/ddic/structures/zappend_demo".to_string()));
    assert!(uris.contains(&"/sap/bc/adt/programs/programs/zprog".to_string()));
}

#[test]
fn inactive_uri_match_normalizes_prefix_case_slash() {
    let base = "ddic/structures/ZDEMO";
    assert!(inactive_uri_matches(
        base,
        "/sap/bc/adt/ddic/structures/zdemo"
    ));
    assert!(inactive_uri_matches(
        "/sap/bc/adt/ddic/structures/zdemo",
        "ddic/structures/ZDEMO/"
    ));
    assert!(!inactive_uri_matches(base, "/sap/bc/adt/ddic/tables/zdemo"));
    // 空串永不匹配（防止把「无清单」当「命中」）
    assert!(!inactive_uri_matches(base, ""));
    assert!(!inactive_uri_matches("", base));
}

#[test]
fn object_type_parses_aliases_and_builds_urls() {
    assert_eq!(ObjectType::parse("prog"), Some(ObjectType::Program));
    assert_eq!(ObjectType::parse("REPORT"), Some(ObjectType::Program));
    assert_eq!(ObjectType::parse("incl"), Some(ObjectType::Include));
    assert_eq!(ObjectType::parse("Include"), Some(ObjectType::Include));
    assert_eq!(ObjectType::parse("class"), Some(ObjectType::Class));
    assert_eq!(ObjectType::parse("intf"), Some(ObjectType::Interface));
    assert_eq!(ObjectType::parse("INTERFACE"), Some(ObjectType::Interface));
    assert_eq!(ObjectType::parse("func"), Some(ObjectType::Function));
    // fugr 现在指向函数组（FUGR/F），不再是函数模块
    assert_eq!(ObjectType::parse("fugr"), Some(ObjectType::FunctionGroup));
    assert_eq!(ObjectType::parse("fm"), Some(ObjectType::Function));
    assert_eq!(ObjectType::parse("cds"), Some(ObjectType::CdsView));
    assert_eq!(ObjectType::parse("ddls"), Some(ObjectType::CdsView));
    assert_eq!(ObjectType::parse("tabl"), Some(ObjectType::Table));
    assert_eq!(ObjectType::parse("TABLE"), Some(ObjectType::Table));
    assert_eq!(ObjectType::parse("dtab"), Some(ObjectType::Table));
    assert_eq!(ObjectType::parse("stru"), Some(ObjectType::Structure));
    assert_eq!(ObjectType::parse("STRUCTURE"), Some(ObjectType::Structure));
    assert_eq!(ObjectType::parse("package"), Some(ObjectType::Package));
    assert_eq!(ObjectType::parse("pkg"), Some(ObjectType::Package));
    assert_eq!(ObjectType::parse("foobar"), None);

    assert_eq!(
        ObjectType::Program.base_rel("ztest", ""),
        "programs/programs/ZTEST"
    );
    assert_eq!(
        ObjectType::Include.base_rel("ztest_incl", ""),
        "programs/includes/ZTEST_INCL"
    );
    assert_eq!(
        ObjectType::Class.source_rel("zcl_foo", ""),
        "oo/classes/ZCL_FOO/source/main"
    );
    assert_eq!(
        ObjectType::Interface.source_rel("zif_foo", ""),
        "oo/interfaces/ZIF_FOO/source/main"
    );
    // CDS 家族 URL 用小写（vsp/abapfs 双实证）
    assert_eq!(
        ObjectType::CdsView.source_rel("ZCDS_Foo", ""),
        "ddic/ddl/sources/zcds_foo/source/main"
    );
    assert_eq!(
        ObjectType::FunctionGroup.base_rel("zgroup", ""),
        "functions/groups/ZGROUP"
    );
    // 表：ddic/tables 下，源码在 source/main
    assert_eq!(
        ObjectType::Table.base_rel("zagw_t1", ""),
        "ddic/tables/ZAGW_T1"
    );
    assert_eq!(
        ObjectType::Table.source_rel("zagw_t1", ""),
        "ddic/tables/ZAGW_T1/source/main"
    );
    assert!(ObjectType::Table.has_source());
    assert!(!ObjectType::Table.needs_group());
    // 结构：ddic/structures 下，与表同为 blue 对象
    assert_eq!(
        ObjectType::Structure.base_rel("zagw_st1", ""),
        "ddic/structures/ZAGW_ST1"
    );
    assert_eq!(
        ObjectType::Structure.source_rel("zagw_st1", ""),
        "ddic/structures/ZAGW_ST1/source/main"
    );
    assert!(ObjectType::Structure.has_source());
    assert!(ObjectType::Table.is_blue_ddic());
    assert!(ObjectType::Structure.is_blue_ddic());
    assert!(!ObjectType::CdsView.is_blue_ddic());
    // 创建契约：根元素是 blue:blueSource（blue 对象，非 tbl:table）
    let (rel, root, ns) = ObjectType::Table.creation("");
    assert_eq!(rel, "ddic/tables");
    assert_eq!(root, "blue:blueSource");
    assert_eq!(ns, "http://www.sap.com/wbobj/blue");
    let (rel, root, ns) = ObjectType::Structure.creation("");
    assert_eq!(rel, "ddic/structures");
    assert_eq!(root, "blue:blueSource");
    assert_eq!(ns, "http://www.sap.com/wbobj/blue");
    assert_eq!(ObjectType::Package.base_rel("zpkg", ""), "packages/ZPKG");
    assert!(!ObjectType::Package.has_source());
    assert!(ObjectType::CdsView.has_source());
    // 命名空间名：/ 编码为 %2F
    assert_eq!(
        ObjectType::Class.base_rel("/ui5/cl_repository_load", ""),
        "oo/classes/%2FUI5%2FCL_REPOSITORY_LOAD"
    );
    assert_eq!(
        ObjectType::Function.base_rel("z_fm", "zgroup"),
        "functions/groups/ZGROUP/fmodules/Z_FM"
    );
}

#[test]
fn create_body_simple_uses_package_and_container_ref() {
    let spec = CreateSpec {
        description: "hello & <world>".into(),
        devclass: "ZPKG".into(),
        ..Default::default()
    };
    let body = create_body_simple(ObjectType::Class, "ZCL_A", "", &spec, Some("DEVELOPER"));
    assert!(body.contains("adtcore:type=\"CLAS/OC\""));
    assert!(body.contains("adtcore:name=\"ZCL_A\""));
    assert!(body.contains("adtcore:description=\"hello &amp; &lt;world&gt;\""));
    assert!(body.contains("adtcore:responsible=\"DEVELOPER\""));
    assert!(body.contains("<adtcore:packageRef adtcore:name=\"ZPKG\"/>"));

    // Function 走 containerRef（组名大写属性 + 小写 URI）
    let fbody = create_body_simple(ObjectType::Function, "Z_FM", "Zgrp", &spec, None);
    assert!(fbody.contains("adtcore:type=\"FUGR/FF\""));
    assert!(fbody.contains("adtcore:containerRef adtcore:name=\"ZGRP\""));
    assert!(fbody.contains("adtcore:uri=\"/sap/bc/adt/functions/groups/zgrp\""));

    // 表：根是 blue:blueSource，packageRef 为子元素（真机实证契约）
    let tbody = create_body_simple(ObjectType::Table, "ZAGW_T1", "", &spec, None);
    assert!(tbody.contains("<blue:blueSource "));
    assert!(tbody.contains("xmlns:blue=\"http://www.sap.com/wbobj/blue\""));
    assert!(tbody.contains("adtcore:type=\"TABL/DT\""));
    assert!(tbody.contains("adtcore:name=\"ZAGW_T1\""));
    assert!(tbody.contains("<adtcore:packageRef adtcore:name=\"ZPKG\"/>"));
    assert!(!tbody.contains("<tbl:table"));

    // 结构：同一 blueSource 契约，仅类型 ID 与集合不同
    let sbody = create_body_simple(ObjectType::Structure, "ZAGW_ST1", "", &spec, None);
    assert!(sbody.contains("<blue:blueSource "));
    assert!(sbody.contains("adtcore:type=\"STRU/DT\""));
    assert!(sbody.contains("<adtcore:packageRef adtcore:name=\"ZPKG\"/>"));
}

#[test]
fn normalize_fm_source_converts_comment_block() {
    // RFC 读回的经典形态：FUNCTION x. + *" 注释块
    let classic = "FUNCTION zfoo.\n*\"----------------------------------------------------------------------\n*\"*\"Local Interface:\n*\"  IMPORTING\n*\"     VALUE(IV_IN) TYPE  STRING\n*\"     VALUE(IV_N) TYPE  I OPTIONAL\n*\"  EXPORTING\n*\"     VALUE(EV_OUT) TYPE  STRING\n*\"----------------------------------------------------------------------\n\n  ev_out = iv_in.\nENDFUNCTION.";
    let out = normalize_function_source(classic);
    assert!(
        out.starts_with("FUNCTION zfoo\n"),
        "开头应是无句点的 FUNCTION 行: {out}"
    );
    assert!(out.contains("  IMPORTING\n    VALUE(IV_IN) TYPE  STRING\n    VALUE(IV_N) TYPE  I OPTIONAL\n  EXPORTING\n    VALUE(EV_OUT) TYPE  STRING."));
    assert!(!out.contains("*\""), "注释块应被移除: {out}");
    // body 原样保留
    assert!(out.contains("ev_out = iv_in."));
    assert!(out.ends_with("ENDFUNCTION."));
}

#[test]
fn normalize_fm_source_converts_bare_statement_form() {
    // 独立 IMPORTING 语句形态（写入疏漏/手写）
    let bare = "FUNCTION zfoo.\nIMPORTING\n  VALUE(iv) TYPE string\nEXPORTING\n  VALUE(ev) TYPE string.\n\n  ev = iv.\nENDFUNCTION.";
    let out = normalize_function_source(bare);
    assert!(out.contains("FUNCTION zfoo\n  IMPORTING\n    VALUE(iv) TYPE string\n  EXPORTING\n    VALUE(ev) TYPE string."), "{out}");
    assert!(out.contains("ev = iv."));
}

#[test]
fn normalize_fm_source_keeps_inline_and_plain_forms() {
    // 已内联：原样
    let inline = "FUNCTION zfoo IMPORTING VALUE(iv) TYPE string EXPORTING VALUE(ev) TYPE string.\n  ev = iv.\nENDFUNCTION.";
    assert_eq!(normalize_function_source(inline), inline);
    // 无签名：原样
    let plain = "FUNCTION zfoo.\n  WRITE 'x'.\nENDFUNCTION.";
    assert_eq!(normalize_function_source(plain), plain);
    // 非 FM 源码：原样
    assert_eq!(
        normalize_function_source("REPORT zprog.\n"),
        "REPORT zprog.\n"
    );
}

#[test]
fn parse_lock_result_extracts_fields() {
    let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<asx:abap xmlns:asx="http://www.sap.com/abapxml" version="1.0">
  <asx:values>
    <DATA>
      <LOCK_HANDLE>grishko23TD5dTRff2WJt1Q==</LOCK_HANDLE>
      <CORRNR></CORRNR>
      <CORRUSER></CORRUSER>
      <CORRTEXT></CORRTEXT>
      <IS_LOCAL>X</IS_LOCAL>
      <MODIFICATION_SUPPORT>NoModification</MODIFICATION_SUPPORT>
    </DATA>
  </asx:values>
</asx:abap>"#;
    let lock = parse_lock_result(xml).unwrap();
    assert_eq!(lock.lock_handle, "grishko23TD5dTRff2WJt1Q==");
    assert!(lock.is_local);
    assert_eq!(lock.modification_support, "NoModification");
    assert!(lock.corrnr.is_empty());
}

#[test]
fn parse_lock_result_reports_conflict_exception() {
    let xml = r#"<exc:exception xmlns:exc="http://www.sap.com/adt/exc">
  <type id="EU510"></type>
  <message>User DEVELOPER is currently editing the object</message>
</exc:exception>"#;
    let err = parse_lock_result(xml).unwrap_err();
    assert_eq!(err.status, 409);
    assert_eq!(err.key, "OBJECT_LOCKED");
    assert!(err.message.contains("DEVELOPER"));
    assert!(err.message.contains("EU510"));
}

#[test]
fn parse_activation_empty_body_is_success() {
    let out = parse_activation_result("  \n");
    assert!(out.success);
    assert!(out.messages.is_empty());
}

#[test]
fn parse_activation_refusal_with_line_from_href() {
    // HTTP 200 + 清单拒绝：E 型消息，行号在 href 片段（line 属性恒为 1）
    let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<chkl:checklist xmlns:chkl="http://www.sap.com/adt/checklist">
  <chkl:properties checkExecuted="true" activationExecuted="false"/>
  <msg type="W" line="1">
    <shortText><txt>Activation was cancelled.</txt><txt>"Editing canceled" (EU 202)</txt></shortText>
  </msg>
  <msg type="E" line="1" href="/sap/bc/adt/programs/programs/ZT/source/main#start=18,18">
    <shortText><txt>Tables with headers are no longer supported in the OO context.</txt></shortText>
  </msg>
</chkl:checklist>"#;
    let out = parse_activation_result(xml);
    assert!(!out.success);
    assert!(!out.activation_executed);
    assert_eq!(out.messages.len(), 2);
    // 拆成多个 <txt> 的 shortText 拼接完整
    assert!(out.messages[0].text.contains("Activation was cancelled."));
    assert!(out.messages[0].text.contains("EU 202"));
    // 行号取 href 片段而非 line 属性
    assert_eq!(out.messages[1].line, 18);
    // 问题行：E 优先，"Line 18: …" 形态
    assert_eq!(out.problems.len(), 1);
    assert!(out.problems[0].starts_with("Line 18: "));
    assert!(out.problems[0].contains("headers"));
}

#[test]
fn parse_activation_noop_is_success() {
    // activationExecuted="false" 且清单无消息 = 空转成功（同源 PUT 不产生
    // 未激活版本，激活无事可做——对象本就活跃；A4H 实证）
    let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<chkl:checklist xmlns:chkl="http://www.sap.com/adt/checklist">
  <chkl:properties checkExecuted="false" activationExecuted="false"/>
</chkl:checklist>"#;
    let out = parse_activation_result(xml);
    assert!(out.success, "空转应判成功而非失败");
    assert!(!out.activation_executed);
    assert!(out.messages.is_empty());
    assert!(out.problems.is_empty());
}

#[test]
fn parse_activation_success_with_warnings() {
    let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<chkl:checklist xmlns:chkl="http://www.sap.com/adt/checklist">
  <chkl:properties checkExecuted="true" activationExecuted="true"/>
  <msg type="W" line="3"><shortText><txt>Enhancement spot empty.</txt></shortText></msg>
</chkl:checklist>"#;
    let out = parse_activation_result(xml);
    assert!(out.success);
    assert_eq!(out.messages.len(), 1);
    assert!(out.problems.is_empty());
}

#[test]
fn parse_syntax_result_extracts_line_offset() {
    let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<chkrun:checkRunReports xmlns:chkrun="http://www.sap.com/adt/checkrun">
  <chkrun:checkReport chkrun:uri="/sap/bc/adt/programs/programs/ZT#start=1,1">
    <chkrun:checkMessageList>
      <chkrun:checkMessage chkrun:uri="/sap/bc/adt/programs/programs/ZT/source/main#start=5,9"
        chkrun:type="E" chkrun:shortText='The type "ZFOO" is unknown.'/>
      <chkrun:checkMessage chkrun:uri="/sap/bc/adt/programs/programs/ZT/source/main#start=12,1"
        chkrun:type="W" chkrun:shortText="Unused variable LV_X."/>
    </chkrun:checkMessageList>
  </chkrun:checkReport>
</chkrun:checkRunReports>"#;
    let issues = parse_syntax_result(xml);
    assert_eq!(issues.len(), 2);
    assert_eq!(issues[0].severity, "E");
    assert_eq!(issues[0].line, 5);
    assert_eq!(issues[0].offset, 9);
    assert!(issues[0].text.contains("ZFOO"));
    assert_eq!(issues[1].severity, "W");
    assert_eq!(issues[1].line, 12);
}

#[test]
fn find_and_replace_unique_match() {
    let content = "REPORT ztest.\nDATA lv_x TYPE i.\nlv_x = 1.\n";
    let out = find_and_replace(content, "lv_x = 1.", "lv_x = 2.").unwrap();
    assert!(out.contains("lv_x = 2."));
    assert!(!out.contains("lv_x = 1."));
}

#[test]
fn find_and_replace_rejects_ambiguous_and_missing() {
    let content = "a = 1.\nb = 1.\n";
    assert!(find_and_replace(content, "= 1.", "= 2.").is_err()); // 2 处
    assert!(find_and_replace(content, "no such line", "x").is_err()); // 0 处
    assert!(find_and_replace(content, "same", "same").is_err()); // 无变化
}

#[test]
fn find_and_replace_eol_normalization() {
    // 内容 LF、old_string CRLF → 归一化后命中
    let content = "REPORT zt.\nWRITE 'x'.\n";
    let out = find_and_replace(content, "WRITE 'x'.\r\n", "WRITE 'y'.\r\n").unwrap();
    assert!(out.contains("WRITE 'y'."));
}
#[test]
fn find_and_replace_case_insensitive_fallback() {
    // 大小写漂移：源码小写原文、锚点按大写化视图给（实测痛点）
    let content = "REPORT zprog.\nDATA lv_x TYPE i.\nlv_x = 1.";
    // 唯一命中（大小写不敏感）→ 兜底成功，new_string 原样写入
    let out = find_and_replace(content, "LV_X = 1.", "lv_x = 42.").unwrap();
    assert!(out.contains("lv_x = 42."), "{out}");
    assert!(out.contains("DATA lv_x"), "其余行保持原文: {out}");
    // 大小写不敏感多命中 → 明确报错
    let err = find_and_replace(content, "LV_X", "X").unwrap_err();
    assert!(err.contains("2 处"), "{err}");
}

#[test]
fn find_and_replace_trailing_newline_fallback() {
    // 末行锚点多带 \n（历史必失败形态）
    let content = "REPORT zprog.\nWRITE 'end'.";
    let out = find_and_replace(content, "WRITE 'end'.\n", "WRITE 'new end'.").unwrap();
    assert_eq!(out, "REPORT zprog.\nWRITE 'new end'.");
}

#[test]
fn find_and_replace_case_insensitive_with_crlf_restore() {
    // CRLF 原文 + 大小写兜底：写回时还原 CRLF 风格
    let content = "REPORT zprog.\r\nwrite 'x'.";
    let out = find_and_replace(content, "WRITE 'X'.", "WRITE 'y'.").unwrap();
    assert_eq!(out, "REPORT zprog.\r\nWRITE 'y'.");
}

#[test]
fn find_and_replace_empty_old_only_on_empty_content() {
    assert_eq!(
        find_and_replace("", "", "REPORT znew.").unwrap(),
        "REPORT znew."
    );
    assert!(find_and_replace("existing", "", "x").is_err());
}

#[test]
fn uri_fragment_parsing() {
    assert_eq!(uri_fragment_line("/x/source/main#start=18,7"), 18);
    assert_eq!(uri_fragment_col("/x/source/main#start=18,7"), 7);
    assert_eq!(uri_fragment_line("/x/source/main"), 0);
}

#[test]
fn sources_equivalent_ignores_crlf_and_trailing_newlines() {
    assert!(sources_equivalent(
        "REPORT z.\r\nWRITE 1.\r\n",
        "REPORT z.\nWRITE 1."
    ));
    assert!(!sources_equivalent(
        "REPORT z.\nWRITE 1.",
        "REPORT z.\nWRITE 2."
    ));
}

#[test]
fn inject_regen_marker_appends_and_replaces_in_place() {
    let s1 = inject_regen_marker("REPORT z.\nWRITE 1.", ObjectType::Program);
    assert!(s1.contains("*& regenerated by sap-for-agents "));
    let s2 = inject_regen_marker(&s1, ObjectType::Program);
    assert_eq!(s2.matches("*& regenerated by sap-for-agents ").count(), 1);

    let ddl = inject_regen_marker(
        "define view entity ZV as select from t000 { key mandt }",
        ObjectType::CdsView,
    );
    assert!(ddl.contains("// regenerated by sap-for-agents "));
}

#[test]
fn phase3_rap_and_msag_types_urls_and_xml() {
    assert_eq!(ObjectType::parse("dcl"), Some(ObjectType::Dcl));
    assert_eq!(ObjectType::parse("bdef"), Some(ObjectType::Bdef));
    assert_eq!(ObjectType::parse("srvd"), Some(ObjectType::Srvd));
    assert_eq!(ObjectType::parse("srvb"), Some(ObjectType::Srvb));
    assert_eq!(ObjectType::parse("msag"), Some(ObjectType::Msag));

    assert_eq!(
        ObjectType::Dcl.base_rel("ZDCL_DEMO", ""),
        "acm/dcl/sources/zdcl_demo"
    );
    assert_eq!(
        ObjectType::Bdef.base_rel("ZBDEF_DEMO", ""),
        "bo/behaviordefinitions/zbdef_demo"
    );
    assert_eq!(
        ObjectType::Srvd.base_rel("ZSRVD_DEMO", ""),
        "ddic/srvd/sources/zsrvd_demo"
    );
    assert_eq!(
        ObjectType::Srvb.base_rel("ZSRVB_DEMO", ""),
        "businessservices/bindings/zsrvb_demo"
    );
    assert_eq!(
        ObjectType::Msag.base_rel("ZMSG_DEMO", ""),
        "messageclass/zmsg_demo"
    );

    assert!(ObjectType::Dcl.has_source());
    assert!(ObjectType::Bdef.has_source());
    assert!(ObjectType::Srvd.has_source());
    assert!(!ObjectType::Srvb.has_source());
    assert!(!ObjectType::Msag.has_source());

    let srvb_xml = build_srvb_create_xml(
        "ZUI_DEMO_V4",
        &SrvbCreateSpec {
            description: "Demo V4".into(),
            devclass: "$TMP".into(),
            transport: None,
            service_definition: "ZUI_DEMO_SD".into(),
            binding_type: "ODATA".into(),
            binding_version: "V4".into(),
            binding_category: "0".into(),
        },
    );
    assert!(srvb_xml.contains(r#"adtcore:type="SRVB/SVB""#));
    assert!(srvb_xml.contains(r#"adtcore:uri="/sap/bc/adt/ddic/srvd/sources/zui_demo_sd""#));
    assert!(srvb_xml.contains(r#"srvb:type="ODATA" srvb:version="V4" srvb:category="0""#));

    let msag_fixture = r#"<?xml version="1.0" encoding="utf-8"?>
<mc:messageClass adtcore:name="ZTEST" adtcore:description="Demo msgs" xmlns:mc="http://www.sap.com/adt/MessageClass" xmlns:adtcore="http://www.sap.com/adt/core">
  <adtcore:packageRef adtcore:name="$TMP"/>
  <mc:messages mc:msgno="001" mc:msgtext="Hello &amp;1" mc:selfexplainatory="true"/>
  <mc:messages mc:msgno="002" mc:msgtext="Invalid value" mc:selfexplainatory="false"/>
</mc:messageClass>"#;
    let parsed = parse_message_class_xml(msag_fixture);
    assert_eq!(parsed.name, "ZTEST");
    assert_eq!(parsed.package.as_deref(), Some("$TMP"));
    assert_eq!(parsed.messages.len(), 2);
    assert_eq!(parsed.messages[0].number, "001");
    assert_eq!(parsed.messages[0].text, "Hello &1");
    assert!(!parsed.messages[1].self_explanatory);

    let built = build_message_class_xml(
        "ZTEST",
        "Demo",
        "$TMP",
        &[MessageEntry {
            number: "7".into(),
            text: "Not found: &1".into(),
            self_explanatory: true,
        }],
    )
    .unwrap();
    assert!(built.contains(r#"mc:msgno="007""#));
    assert!(built.contains(r#"mc:msgtext="Not found: &amp;1""#));
}
#[test]
fn normalize_function_source_chinese_comment_lines_safe() {
    // 回归：每行都做 "FUNCTION " 前缀判定，`* ` + 中文注释的第 9 字节
    // 落在多字节字符中间（`*`1+空格1+3N 布局）——修复前 &t[..9] 切片 panic
    let src =
        "* 中文注释验证：这一行的第 9 字节在字符内\nFUNCTION z_test.\n  RETURN.\nENDFUNCTION.";
    let out = normalize_function_source(src); // 修复前此处 panic
    assert!(out.contains("FUNCTION z_test."));
}

// ========================================================================
// 描述门禁：create 入口的纯函数矩阵（validate_object_description）
// ========================================================================

#[test]
fn desc_gate_rejects_empty_for_non_tmp() {
    let err = validate_object_description("  ", "zfoo", "ZPKG").unwrap_err();
    assert_eq!(
        (err.status, err.key.as_str()),
        (400, "CREATE_DESC_REQUIRED")
    );
}

#[test]
fn desc_gate_rejects_name_copy_for_non_tmp() {
    // 懒描述：照抄对象名（大小写不敏感）
    for desc in ["zfoo", "ZFOO", " Zfoo "] {
        let err = validate_object_description(desc, "ZFOO", "ZPKG").unwrap_err();
        assert_eq!(
            (err.status, err.key.as_str()),
            (400, "CREATE_DESC_NAME_ONLY")
        );
    }
}

#[test]
fn desc_gate_defaults_empty_to_name_for_tmp() {
    // devclass 空串 = ADT 的 $TMP 缺省；显式 "$TMP" 同义（大小写不敏感）
    for devclass in ["", "$TMP", "$tmp"] {
        let (desc, defaulted) = validate_object_description("", "zfoo", devclass).unwrap();
        assert_eq!((desc, defaulted), ("ZFOO".to_string(), true));
    }
}

#[test]
fn desc_gate_allows_name_copy_for_tmp() {
    let (desc, defaulted) = validate_object_description("zfoo", "ZFOO", "$TMP").unwrap();
    assert_eq!((desc, defaulted), ("zfoo".to_string(), false));
}

#[test]
fn desc_gate_passes_real_description_through_trimmed() {
    let (desc, defaulted) =
        validate_object_description("  客户主数据查询  ", "ZFOO", "ZPKG").unwrap();
    assert_eq!((desc, defaulted), ("客户主数据查询".to_string(), false));
}
