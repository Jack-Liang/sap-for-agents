use super::*;

#[test]
fn parses_stack_document() {
    let s = r#"<?xml version="1.0" encoding="utf-8"?><dbg:stack debugCursorStackIndex="0" xmlns:dbg="http://www.sap.com/adt/debugger">
<stackEntry stackPosition="0" stackType="MAIN_PROGRAM" stackUri="/sap/bc/adt/debugger/stack/type/ABAP/position/0" programName="ZTMP_DEBUG_SFA_CL=============CP" includeName="ZTMP_DEBUG_SFA_CL=============CM002" line="12" eventType="METHOD" eventName="RUN" sourceType="ABAP" systemProgram="false" isVit="false" uri="/sap/bc/adt/oo/classes/ztmp_debug_sfa_cl/source/main#start=12"/>
<stackEntry stackPosition="1" programName="ZCL_SFA_RUN_X" includeName="ZCL_SFA_RUN_X===CM001" line="3" eventType="METHOD" eventName="MAIN" sourceType="ABAP" uri="/x#start=3"/>
</dbg:stack>"#;
    let frames = parse_stack(s);
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0].index, 0);
    assert_eq!(frames[0].line, 12);
    assert_eq!(frames[0].include, "ZTMP_DEBUG_SFA_CL=============CM002");
    assert_eq!(frames[1].index, 1);
    assert_eq!(frames[1].event_name, "MAIN");
}

#[test]
fn parses_variables_and_hierarchy() {
    let s = r#"<?xml version="1.0" encoding="utf-8"?><asx:abap version="1.0" xmlns:asx="http://www.sap.com/abapxml"><asx:values><DATA><VARIABLES>
<STPDA_ADT_VARIABLE><ID>LV_X</ID><NAME>LV_X</NAME><DECLARED_TYPE_NAME>I</DECLARED_TYPE_NAME><ACTUAL_TYPE_NAME>I</ACTUAL_TYPE_NAME><KIND>variable</KIND><VALUE>1 </VALUE><HEX_VALUE>01000000</HEX_VALUE><LENGTH>4</LENGTH><TABLE_LINES>0</TABLE_LINES><IS_VALUE_INCOMPLETE>false</IS_VALUE_INCOMPLETE></STPDA_ADT_VARIABLE>
</VARIABLES><HIERARCHIES><STPDA_ADT_VARIABLE_HIERARCHY><PARENT_ID>@ROOT</PARENT_ID><CHILD_ID>@LOCALS</CHILD_ID><CHILD_NAME>Locals</CHILD_NAME></STPDA_ADT_VARIABLE_HIERARCHY></HIERARCHIES></DATA></asx:values></asx:abap>"#;
    let vars = parse_variables(s);
    assert_eq!(vars.len(), 1);
    assert_eq!(vars[0].id, "LV_X");
    assert_eq!(vars[0].value, "1 ");
    assert_eq!(vars[0].declared_type, "I");
    assert!(!vars[0].incomplete);
}

#[test]
fn extracts_error_subtype() {
    let s = r#"<exc:exception xmlns:exc="http://www.sap.com/abapxml/types/communicationframework"><properties><entry key="com.sap.adt.communicationFramework.subType">noSessionAttached</entry></properties></exc:exception>"#;
    assert_eq!(
        adt_error_subtype(s.as_bytes()).as_deref(),
        Some("noSessionAttached")
    );
    assert_eq!(adt_error_subtype(b""), None);
}

#[test]
fn xml_text_and_blocks() {
    let s = "<r><STPDA_DEBUGGEE><DEBUGGEE_ID>AB1</DEBUGGEE_ID><LINE_CURR>3</LINE_CURR></STPDA_DEBUGGEE><STPDA_DEBUGGEE><DEBUGGEE_ID>CD2</DEBUGGEE_ID><LINE_CURR>9</LINE_CURR></STPDA_DEBUGGEE></r>";
    assert_eq!(xml_text(s, "DEBUGGEE_ID").as_deref(), Some("AB1"));
    let blocks = xml_all_blocks(s, "STPDA_DEBUGGEE");
    assert_eq!(blocks.len(), 2);
    assert_eq!(xml_text(&blocks[1], "LINE_CURR").as_deref(), Some("9"));
}

#[test]
fn bp_uri_builder() {
    let t = |kind: &str, name: &str, group: Option<&str>| BpTarget {
        kind: Some(kind.into()),
        name: Some(name.into()),
        group: group.map(Into::into),
        line: 1,
        condition: None,
    };
    assert_eq!(
        bp_uri(&t("prog", "zfoo", None)).unwrap(),
        "/sap/bc/adt/programs/programs/zfoo/source/main"
    );
    assert_eq!(
        bp_uri(&t("class", "zcl_x", None)).unwrap(),
        "/sap/bc/adt/oo/classes/zcl_x/source/main"
    );
    assert_eq!(
        bp_uri(&t("fm", "z_fm", Some("zgrp"))).unwrap(),
        "/sap/bc/adt/functions/groups/zgrp/fmodules/z_fm/source/main"
    );
    assert!(
        bp_uri(&t("fm", "z_fm", None)).is_err(),
        "fm 缺 group 必须报错"
    );
    // uri 形态：全路径原样、缺前缀自动补
    assert_eq!(
        bp_uri(&t(
            "uri",
            "/sap/bc/adt/programs/programs/X/source/main",
            None
        ))
        .unwrap(),
        "/sap/bc/adt/programs/programs/X/source/main"
    );
    assert_eq!(
        bp_uri(&t("uri", "programs/programs/X/source/main", None)).unwrap(),
        "/sap/bc/adt/programs/programs/X/source/main"
    );
}
