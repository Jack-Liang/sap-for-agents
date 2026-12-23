use super::*;

#[test]
fn adt_uri_guard_accepts_valid_and_rejects_escape() {
    assert_eq!(
        adt_rel_from_uri("/sap/bc/adt/oo/classes/cl_foo/includes/main/versions").unwrap(),
        "oo/classes/cl_foo/includes/main/versions"
    );
    assert!(adt_rel_from_uri("https://evil.example/sap/bc/adt/x").is_err());
    assert!(adt_rel_from_uri("//evil.example/sap/bc/adt/x").is_err());
    assert!(adt_rel_from_uri("/sap/bc/adt/../other").is_err());
    assert!(adt_rel_from_uri("/sap/bc/adt/x#frag").is_err());
    assert!(adt_rel_from_uri("/other/path").is_err());
}

#[test]
fn build_usage_search_xml_preserves_payload_verbatim() {
    let scope = r#"<?xml version="1.0" encoding="utf-8"?><usagereferences:usageScopeResult localUsage="false" xmlns:usagereferences="http://www.sap.com/adt/ris/usageReferences"><usagereferences:payload>H4sIAAAAAA==</usagereferences:payload></usagereferences:usageScopeResult>"#;
    let req = build_usage_search_xml(scope);
    assert!(req.contains("<usagereferences:scope localUsage=\"false\""));
    assert!(req.contains("</usagereferences:scope>"));
    assert!(req.contains("<usagereferences:payload>H4sIAAAAAA==</usagereferences:payload>"));
    assert!(!req.contains("usageScopeResult"));
}

#[test]
fn parse_usage_references_extracts_a4h_fixture() {
    let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<usagereferences:usageReferenceResult numberOfResults="2" resultDescription="[A4H] Where-Used List: CL_RUNTIME_ERROR" xmlns:usagereferences="http://www.sap.com/adt/ris/usageReferences">
  <usagereferences:referencedObjects>
    <usagereferences:referencedObject uri="/sap/bc/adt/ddic/tabletypes/snap_entries" parentUri="/sap/bc/adt/packages/sabp_rabax" usageInformation="gradeDirect,includeProductive">
      <usagereferences:adtObject adtcore:responsible="SAP" adtcore:name="SNAP_ENTRIES" adtcore:type="TTYP/DA" xmlns:adtcore="http://www.sap.com/adt/core">
        <adtcore:packageRef adtcore:uri="/sap/bc/adt/packages/sabp_rabax" adtcore:type="DEVC/K" adtcore:name="SABP_RABAX"/>
      </usagereferences:adtObject>
      <objectIdentifier>ABAPFullName;SNAP_ENTRIES</objectIdentifier>
    </usagereferences:referencedObject>
    <usagereferences:referencedObject uri="/sap/bc/adt/oo/classes/cl_foo/source/main#type=CLAS%2FOM" parentUri="/sap/bc/adt/oo/classes/cl_foo" usageInformation="gradeDirect">
      <usagereferences:adtObject adtcore:name="MY_METHOD" xmlns:adtcore="http://www.sap.com/adt/core">
        <adtcore:packageRef adtcore:name="ZPKG"/>
      </usagereferences:adtObject>
    </usagereferences:referencedObject>
  </usagereferences:referencedObjects>
</usagereferences:usageReferenceResult>"#;
    let (total, desc, refs) = parse_usage_references_xml(xml);
    assert_eq!(total, 2);
    assert_eq!(
        desc.as_deref(),
        Some("[A4H] Where-Used List: CL_RUNTIME_ERROR")
    );
    assert_eq!(refs.len(), 2);
    assert_eq!(refs[0].name, "SNAP_ENTRIES");
    assert_eq!(refs[0].typ.as_deref(), Some("TTYP/DA"));
    assert_eq!(refs[0].package.as_deref(), Some("SABP_RABAX"));
    assert_eq!(refs[0].responsible.as_deref(), Some("SAP"));
    assert_eq!(
        refs[0].identifier.as_deref(),
        Some("ABAPFullName;SNAP_ENTRIES")
    );
    assert_eq!(refs[1].name, "MY_METHOD");
    assert_eq!(refs[1].package.as_deref(), Some("ZPKG"));
}

#[test]
fn parse_outline_preserves_nesting_and_lines() {
    let xml = r#"<abapsource:objectStructureElement adtcore:name="CL_RUNTIME_ERROR" visibility="public" final="true" adtcore:type="CLAS/OC" xmlns:adtcore="http://www.sap.com/adt/core" xmlns:abapsource="http://www.sap.com/adt/abapsource" xmlns:atom="http://www.w3.org/2005/Atom">
  <atom:link rel="http://www.sap.com/adt/relations/source/definitionIdentifier" href="./source/main#start=1,6;end=1,22"/>
  <atom:link rel="http://www.sap.com/adt/relations/source/definitionBlock" href="./source/main#start=1,0;end=1370,8"/>
  <atom:link rel="http://www.sap.com/adt/relations/source/implementationBlock" href="./source/main#start=1374,0;end=7175,8"/>
  <abapsource:objectStructureElement adtcore:type="CLAS/OM" adtcore:name="GET_TEXT" visibility="public">
    <atom:link rel="http://www.sap.com/adt/relations/source/definitionIdentifier" href="./source/main#start=50,12;end=50,20"/>
    <atom:link rel="http://www.sap.com/adt/relations/source/implementationIdentifier" href="./source/main#start=1400,9;end=1400,17"/>
  </abapsource:objectStructureElement>
</abapsource:objectStructureElement>"#;
    let root = parse_outline_xml(xml).unwrap();
    assert_eq!(root.name, "CL_RUNTIME_ERROR");
    assert_eq!(root.is_final, Some(true));
    assert_eq!(root.def_line, Some(1));
    assert_eq!(root.def_col, Some(6));
    assert_eq!(root.def_end_line, Some(1370));
    assert_eq!(root.impl_line, Some(1374));
    assert_eq!(root.impl_end_line, Some(7175));
    assert_eq!(root.children.len(), 1);
    assert_eq!(root.children[0].name, "GET_TEXT");
    assert_eq!(root.children[0].def_line, Some(50));
    assert_eq!(root.children[0].impl_line, Some(1400));
}

#[test]
fn parse_hierarchy_handles_entries_and_empty_body() {
    let (o0, l0) = parse_hierarchy_xml("");
    assert!(o0.is_none() && l0.is_empty());

    let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<hierarchy:info xmlns:hierarchy="http://www.sap.com/adt/core/hierarchy">
  <origin typeName="CX_SY_ZERODIVIDE" methodName=""/>
  <entries>
    <entry adtcore:uri="/sap/bc/adt/oo/classes/cx_sy_zerodivide/source/main#start=1,6" adtcore:type="CLAS/OC" adtcore:name="CX_SY_ZERODIVIDE" adtcore:description="Division by Zero" isFinal="true" xmlns:adtcore="http://www.sap.com/adt/core">
      <package_ref adtcore:name="S_ABAP_EXCEPTIONS"/>
    </entry>
    <entry adtcore:uri="/sap/bc/adt/oo/classes/cx_sy_arithmetic_error/source/main#start=1,6" adtcore:type="CLAS/OC" adtcore:name="CX_SY_ARITHMETIC_ERROR" adtcore:parentUri="/sap/bc/adt/oo/classes/cx_sy_zerodivide/source/main#start=1,6" isAbstract="true" xmlns:adtcore="http://www.sap.com/adt/core">
      <package_ref adtcore:name="S_ABAP_EXCEPTIONS"/>
    </entry>
  </entries>
</hierarchy:info>"#;
    let (orig, list) = parse_hierarchy_xml(xml);
    assert_eq!(orig.as_deref(), Some("CX_SY_ZERODIVIDE"));
    assert_eq!(list.len(), 2);
    assert_eq!(list[0].is_final, Some(true));
    assert_eq!(list[0].package.as_deref(), Some("S_ABAP_EXCEPTIONS"));
    assert_eq!(list[1].name, "CX_SY_ARITHMETIC_ERROR");
    assert_eq!(list[1].is_abstract, Some(true));
}

#[test]
fn pick_versions_href_prefers_main_or_requested_include() {
    let meta = r#"<class:abapClass xmlns:class="http://www.sap.com/adt/oo/classes" xmlns:atom="http://www.w3.org/2005/Atom">
  <atom:link href="includes/definitions/versions" rel="http://www.sap.com/adt/relations/versions"/>
  <atom:link href="includes/testclasses/versions" rel="http://www.sap.com/adt/relations/versions"/>
  <atom:link href="includes/main/versions" rel="http://www.sap.com/adt/relations/versions"/>
</class:abapClass>"#;
    assert_eq!(
        pick_versions_href(meta, None).as_deref(),
        Some("includes/main/versions")
    );
    assert_eq!(
        pick_versions_href(meta, Some("testclasses")).as_deref(),
        Some("includes/testclasses/versions")
    );
}

#[test]
fn parse_versions_feed_extracts_entries() {
    let feed = r#"<?xml version="1.0" encoding="utf-8"?>
<atom:feed xmlns:atom="http://www.w3.org/2005/Atom">
  <atom:entry>
    <atom:author><atom:name>SAP</atom:name></atom:author>
    <atom:content type="text/plain" src="/sap/bc/adt/oo/classes/cl_runtime_error/includes/main/versions/19700101101123/00000/content"/>
    <atom:id>00000</atom:id>
    <atom:updated>2024-08-01T13:44:51Z</atom:updated>
  </atom:entry>
</atom:feed>"#;
    let list = parse_versions_feed_xml(feed);
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].id, "00000");
    assert_eq!(list[0].author.as_deref(), Some("SAP"));
    assert_eq!(list[0].updated.as_deref(), Some("2024-08-01T13:44:51Z"));
    assert!(list[0].content_uri.ends_with("/00000/content"));
}

#[test]
fn find_type_decl_pos_skips_header_comments() {
    let src = "* comment class foo\n\" inline\nCLASS zcl_demo DEFINITION PUBLIC.\nENDCLASS.\n";
    assert_eq!(find_type_decl_pos(src, "ZCL_DEMO"), (3, 6));
}

#[test]
fn strip_class_to_public_api_drops_private_and_impl() {
    let src = "CLASS zcl_demo DEFINITION PUBLIC FINAL CREATE PUBLIC.\n\
  PUBLIC SECTION.\n\
    INTERFACES zif_demo.\n\
    METHODS run RETURNING VALUE(rv_ok) TYPE abap_bool.\n\
  PROTECTED SECTION.\n\
    DATA mv_prot TYPE i.\n\
  PRIVATE SECTION.\n\
    DATA mv_secret TYPE string.\n\
ENDCLASS.\n\
CLASS zcl_demo IMPLEMENTATION.\n\
  METHOD run.\n\
    rv_ok = abap_true.\n\
  ENDMETHOD.\n\
ENDCLASS.\n";
    let (stripped, trunc) = strip_class_to_public_api(src, 100);
    assert!(trunc);
    assert!(stripped.contains("METHODS run"));
    assert!(!stripped.contains("mv_secret"));
    assert!(!stripped.contains("METHOD run."));
    assert!(stripped.ends_with("ENDCLASS."));
}

#[test]
fn scan_abap_dependencies_finds_custom_and_optional_standard() {
    let src = "* ignore zcl_comment\n\
CLASS zcl_mine DEFINITION INHERITING FROM zcl_base.\n\
  PUBLIC SECTION.\n\
    INTERFACES zif_api.\n\
    DATA mo_reg TYPE REF TO cl_abap_regex.\n\
    DATA ms_row TYPE zstr_item.\n\
ENDCLASS.\n\
CLASS zcl_mine IMPLEMENTATION.\n\
  METHOD foo.\n\
    zcl_util=>help( ).\n\
    DATA(lo) = NEW zcl_worker( ).\n\
    CALL FUNCTION 'Z_CALC_SUM'.\n\
  ENDMETHOD.\n\
ENDCLASS.";
    let custom = scan_abap_dependencies(src, "ZCL_MINE", false, 20);
    let names: Vec<&str> = custom.iter().map(|(n, _)| n.as_str()).collect();
    assert!(names.contains(&"ZCL_BASE"));
    assert!(names.contains(&"ZIF_API"));
    assert!(names.contains(&"ZSTR_ITEM"));
    assert!(names.contains(&"ZCL_UTIL"));
    assert!(names.contains(&"ZCL_WORKER"));
    assert!(names.contains(&"Z_CALC_SUM"));
    assert!(!names.contains(&"ZCL_MINE"));
    assert!(!names.contains(&"ZCL_COMMENT"));
    assert!(!names.contains(&"CL_ABAP_REGEX"));

    let with_std = scan_abap_dependencies(src, "ZCL_MINE", true, 20);
    assert!(with_std.iter().any(|(n, _)| n == "CL_ABAP_REGEX"));
}

#[test]
fn grep_source_lines_matches_with_context_and_case_folding() {
    let src = "line 1\nCALL FUNCTION 'Z_FOO'.\nline 3\nwrite 'call function'.\nline 5";
    let target = GrepTarget {
        typ: "prog".into(),
        name: "ZTEST".into(),
        uri: "/u".into(),
        rel_source: String::new(),
    };
    let hits = grep_source_lines(src, "call function", false, 1, &target, 10);
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0].line, 2);
    assert_eq!(hits[0].before, vec!["line 1"]);
    assert_eq!(hits[0].after, vec!["line 3"]);
    assert_eq!(hits[1].line, 4);

    let cs = grep_source_lines(src, "CALL FUNCTION", true, 0, &target, 10);
    assert_eq!(cs.len(), 1);
    assert_eq!(cs[0].line, 2);
}

#[test]
fn activation_order_puts_ddic_and_intf_before_class_and_prog() {
    assert!(activation_order(ObjectType::Table) < activation_order(ObjectType::CdsView));
    assert!(activation_order(ObjectType::CdsView) < activation_order(ObjectType::Interface));
    assert!(activation_order(ObjectType::Interface) < activation_order(ObjectType::Class));
    assert!(activation_order(ObjectType::Class) < activation_order(ObjectType::Program));
}
