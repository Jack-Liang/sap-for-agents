use super::*;

/// 真 A4H 816 核对 fixture（2026-12-23，原始前缀形态）：全元素带
/// atcexmpt:/atcfinding: 前缀；exemptionKind/approver 为空串。
/// 回归两点：① strip_ns 后解析器能出完整表单；② supported=true
/// （有表单即可提交——exemptionKind 为空只是"尚未豁免"状态）。
const EXEMPT_PROPOSAL_LIVE_XML: &str = r#"<?xml version="1.0" encoding="utf-8"?><atcexmpt:exemptionApply xmlns:atcexmpt="http://www.sap.com/adt/atc/exemption"><atcexmpt:exemptionProposal><atcfinding:finding adtcore:uri="/sap/bc/adt/atc/findings/itemid/46B832DFBC531FE1BFD1C69AC7128069/index/20" adtcore:type="CLAS" adtcore:name="ZCL_SFA_QFIX_TEST" atcfinding:location="/sap/bc/adt/oo/classes/zcl_sfa_qfix_test/source/main#type=CLAS%2FOM;name=RUN_IT;start=8" atcfinding:processor="DEVELOPER" atcfinding:lastChangedBy="DEVELOPER" atcfinding:priority="2" atcfinding:checkId="F8607CD40A0F8B30BDF8590205B306E8" atcfinding:checkTitle="Extended Program Check (SLIN)" atcfinding:messageId="0245" atcfinding:messageTitle="Exception handling for CX_.. is empty" atcfinding:exemptionApproval="-" atcfinding:exemptionKind="" atcfinding:checksum="1950166503" atcfinding:remarkText="" atcfinding:remarkLink="" atcfinding:quickfixInfo="atc:46B832DFBC531FE1BFD1C69AC7128069,20," xmlns:atcfinding="http://www.sap.com/adt/atc/finding" xmlns:adtcore="http://www.sap.com/adt/core"><atcfinding:quickfixes atcfinding:manual="false" atcfinding:automatic="false" atcfinding:pseudo="false" atcfinding:aiBasedQF="false" atcfinding:ai_enabled="false"/></atcfinding:finding><atcexmpt:package>$TMP</atcexmpt:package><atcexmpt:subObject>RUN_IT</atcexmpt:subObject><atcexmpt:subObjectType>METH</atcexmpt:subObjectType><atcexmpt:subObjectTypeDescr>Method</atcexmpt:subObjectTypeDescr><atcexmpt:objectTypeDescr>Class (ABAP Objects)</atcexmpt:objectTypeDescr><atcexmpt:restriction><atcexmpt:thisFinding enabled="true">true</atcexmpt:thisFinding><atcexmpt:rangeOfFindings enabled="true"><atcexmpt:restrictByObject subobject="false" object="true" package="true">object</atcexmpt:restrictByObject><atcexmpt:restrictByCheck message="true" check="true">message</atcexmpt:restrictByCheck><atcexmpt:restrictByValidity unrestricted="true" date="true" component_release="true" support_package="true">unrestricted</atcexmpt:restrictByValidity></atcexmpt:rangeOfFindings></atcexmpt:restriction><atcexmpt:approver/><atcexmpt:apprIsArea/><atcexmpt:reason/><atcexmpt:validity>U</atcexmpt:validity><atcexmpt:release>DEV</atcexmpt:release><atcexmpt:softwareComponent>LOCAL</atcexmpt:softwareComponent><atcexmpt:softwareComponentDescription>System Local Development (Standard)</atcexmpt:softwareComponentDescription><atcexmpt:justification/><atcexmpt:notify>on_rejection</atcexmpt:notify><atcexmpt:checkClass>CL_CI_TEST_EXTENDED_CHECK</atcexmpt:checkClass><atcexmpt:validUntil>9999-12-31</atcexmpt:validUntil><atcexmpt:supportPackage>0000</atcexmpt:supportPackage></atcexmpt:exemptionProposal></atcexmpt:exemptionApply>"#;

#[test]
fn exemption_proposal_parses_live_prefixed_doc() {
    let p = parse_exemption_proposal(EXEMPT_PROPOSAL_LIVE_XML).expect("应解析为完整提案");
    assert!(
        p.supported,
        "有表单即 supported（exemptionKind 空串是未豁免态）"
    );
    assert_eq!(p.package, "$TMP");
    assert_eq!(p.sub_object, "RUN_IT");
    assert_eq!(p.sub_object_type, "METH");
    assert_eq!(p.check_class, "CL_CI_TEST_EXTENDED_CHECK");
    assert_eq!(p.valid_until, "9999-12-31");
    assert_eq!(p.notify, "on_rejection");
    assert!(p.approver.is_empty(), "A4H 未配审批人");
    let f = &p.finding;
    assert_eq!(f["name"], "ZCL_SFA_QFIX_TEST");
    assert_eq!(f["type"], "CLAS");
    assert_eq!(f["priority"], "2");
    assert_eq!(f["checkTitle"], "Extended Program Check (SLIN)");
    assert_eq!(
        f["quickfixInfo"],
        "atc:46B832DFBC531FE1BFD1C69AC7128069,20,"
    );
    assert_eq!(f["quickfixes"]["automatic"], false);
    let r = &p.restriction;
    assert_eq!(r["this_finding"]["enabled"], true);
    assert_eq!(r["range_of_findings"]["by_object"]["object"], "true");
    assert_eq!(r["range_of_findings"]["by_check"]["message"], "true");
    assert_eq!(
        r["range_of_findings"]["by_validity"]["unrestricted"],
        "true"
    );
    assert_eq!(
        r["range_of_findings"]["by_validity"]["text"],
        "unrestricted"
    );
}

#[test]
fn strip_ns_removes_element_prefixes_only() {
    let xml = r#"<a:x xmlns:a="urn:a" a:attr="v"><a:b>t</a:b></a:x>"#;
    let s = strip_ns(xml);
    assert!(s.contains(r#"<x xmlns:a="urn:a" a:attr="v">"#));
    assert!(s.contains("<b>"));
    assert!(s.contains("</b>"));
    assert!(s.contains("</x>"));
    assert_eq!(
        strip_ns("<?xml version=\"1.0\"?><p:root/>"),
        "<?xml version=\"1.0\"?><root/>"
    );
}

/// sapcli fixtures_adt_aunit.py 的 AUNIT_RESULTS_XML（截取结构完整的骨架）。
/// 一个 program、两个 testClass、三个 method（fail/warn/pass）、
/// 失败方法带 alert{title, details, stack}。
const AUNIT_RESULTS_XML: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<aunit:runResult xmlns:aunit="http://www.sap.com/adt/aunit">
  <program adtcore:uri="/sap/bc/adt/oo/classes/zcl_hardcore" adtcore:type="CLAS/OC" adtcore:name="ZCL_HARDCORE" uriType="semantic" xmlns:adtcore="http://www.sap.com/adt/core">
    <testClasses>
      <testClass adtcore:name="LTCL_TEST" durationCategory="short" riskLevel="harmless" xmlns:adtcore="http://www.sap.com/adt/core">
        <testMethods>
          <testMethod adtcore:name="DO_THE_FAIL" executionTime="0.033" unit="s" xmlns:adtcore="http://www.sap.com/adt/core">
            <alerts>
              <alert kind="failedAssertion" severity="critical">
                <title>Critical Assertion Error: 'I am supposed to fail'</title>
                <details>
                  <detail text="True expected"/>
                </details>
                <stack>
                  <stackEntry adtcore:description="Include: ZCL_HARDCORE===CCAU Line: 19" xmlns:adtcore="http://www.sap.com/adt/core"/>
                </stack>
              </alert>
            </alerts>
          </testMethod>
          <testMethod adtcore:name="DO_THE_WARN" executionTime="0.033" unit="s" xmlns:adtcore="http://www.sap.com/adt/core">
            <alerts>
              <alert kind="failedAssertion" severity="tolerable">
                <title>Warning: 'I am supposed to warn'</title>
              </alert>
            </alerts>
          </testMethod>
          <testMethod adtcore:name="DO_THE_TEST" executionTime="0" unit="s" xmlns:adtcore="http://www.sap.com/adt/core"/>
        </testMethods>
      </testClass>
    </testClasses>
  </program>
</aunit:runResult>"#;

#[test]
fn aunit_results_parse_counts_and_alerts() {
    let parsed = parse_aunit_results(AUNIT_RESULTS_XML).expect("parse");
    let s = &parsed.summary;
    assert_eq!(s["tests"], serde_json::json!(3));
    assert_eq!(s["alerts"], serde_json::json!(2));
    assert_eq!(s["duration_secs"], serde_json::json!(0.066));
    // 扁平视图：归属字段齐全
    assert_eq!(parsed.alerts_flat.len(), 2);
    let fail = &parsed.alerts_flat[0];
    assert_eq!(fail.severity, "critical");
    assert_eq!(fail.program.as_deref(), Some("ZCL_HARDCORE"));
    assert_eq!(fail.test_class.as_deref(), Some("LTCL_TEST"));
    assert_eq!(fail.method.as_deref(), Some("DO_THE_FAIL"));
    assert_eq!(fail.details, vec!["True expected".to_string()]);
    assert_eq!(fail.stack.len(), 1);
    // 嵌套视图：program → class → method → alerts
    let programs = parsed.programs.as_array().expect("programs array");
    assert_eq!(programs.len(), 1);
    assert_eq!(programs[0]["name"], "ZCL_HARDCORE");
    let classes = programs[0]["test_classes"].as_array().unwrap();
    assert_eq!(classes.len(), 1);
    let methods = classes[0]["methods"].as_array().unwrap();
    assert_eq!(methods.len(), 3);
    // 失败挂在它自己的方法上（跨方法边界不泄漏）——warn 在 method[1]
    assert_eq!(methods[0]["alerts"].as_array().unwrap().len(), 1);
    assert_eq!(methods[0]["alerts"][0]["severity"], "critical");
    assert_eq!(methods[1]["alerts"][0]["severity"], "tolerable");
    assert_eq!(methods[2]["alerts"].as_array().unwrap().len(), 0);
}

#[test]
fn aunit_xml_builder_matches_sapcli_shape() {
    let objs = vec![
        ObjectRef {
            r#type: "class".into(),
            name: "cl_foo".into(),
        },
        ObjectRef {
            r#type: "program".into(),
            name: "zprog".into(),
        },
    ];
    let xml = build_aunit_run_xml(&objs).unwrap();
    assert!(xml.contains(r#"<aunit:run xmlns:aunit="http://www.sap.com/adt/api/aunit" title="Run" context="ABAP Unit Test Run">"#));
    assert!(xml.contains(
        r#"<aunit:scope ownTests="true" foreignTests="true" addForeignTestsAsPreview="true"/>"#
    ));
    assert!(xml.contains(r#"<aunit:riskLevel harmless="true" dangerous="true" critical="true"/>"#));
    assert!(xml.contains(r#"xsi:type="osl:flatObjectSet">"#));
    assert!(xml.contains(r#"<osl:object name="CL_FOO" type="CLAS"/>"#));
    assert!(xml.contains(r#"<osl:object name="ZPROG" type="PROG"/>"#));
    // 包形态 → multiPropertySet
    let pkgs = vec![ObjectRef {
        r#type: "package".into(),
        name: "zpkg".into(),
    }];
    let xml = build_aunit_run_xml(&pkgs).unwrap();
    assert!(xml.contains(r#"xsi:type="osl:multiPropertySet">"#));
    assert!(xml.contains(r#"<osl:property key="package" value="ZPKG"/>"#));
}

/// sapcli fixtures_adt_atc.py 的 worklist fixture（2 对象、3 findings、1 空）。
const ATC_WORKLIST_XML: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<atcworklist:worklist xmlns:atcworklist="http://www.sap.com/adt/atc/worklist" atcworklist:id="CB76" atcworklist:timestamp="2023-03-27T05:32:22Z" atcworklist:usedObjectSet="00" atcworklist:objectSetIsComplete="false">
    <atcworklist:objects>
        <atcobject:object xmlns:atcobject="http://www.sap.com/adt/atc/object" xmlns:adtcore="http://www.sap.com/adt/core" adtcore:uri="/sap/bc/adt/atc/objects/R3TR/APIS/OBJ1" adtcore:type="APIS" adtcore:name="OBJ1" adtcore:packageName="$TMP" atcobject:author="DEVELOPER">
            <atcobject:findings>
                <atcfinding:finding xmlns:atcfinding="http://www.sap.com/adt/atc/finding" adtcore:uri="/sap/bc/adt/atc/findings/itemid/A32/index/9" atcfinding:priority="1" atcfinding:checkId="005056AB" atcfinding:checkTitle="Test Environment (CHK_ZDM)" atcfinding:messageId="0898" atcfinding:messageTitle="Exception occurred" atcfinding:exemptionApproval="" atcfinding:exemptionKind="" xmlns:adtcore="http://www.sap.com/adt/core"/>
                <atcfinding:finding xmlns:atcfinding="http://www.sap.com/adt/atc/finding" adtcore:uri="/sap/bc/adt/atc/findings/itemid/A32/index/10" atcfinding:priority="2" atcfinding:checkId="005056AB" atcfinding:checkTitle="Test Environment (CHK_ZDM)" atcfinding:messageId="0899" atcfinding:messageTitle="Second message" atcfinding:exemptionApproval="" atcfinding:exemptionKind="" xmlns:adtcore="http://www.sap.com/adt/core"/>
                <atcfinding:finding xmlns:atcfinding="http://www.sap.com/adt/atc/finding" adtcore:uri="/x" atcfinding:priority="3" atcfinding:checkId="C2" atcfinding:checkTitle="Prio3" atcfinding:messageId="M" atcfinding:messageTitle="Prio three" atcfinding:exemptionApproval="" atcfinding:exemptionKind="" xmlns:adtcore="http://www.sap.com/adt/core"/>
            </atcobject:findings>
        </atcobject:object>
        <atcobject:object xmlns:atcobject="http://www.sap.com/adt/atc/object" xmlns:adtcore="http://www.sap.com/adt/core" adtcore:uri="/sap/bc/adt/atc/objects/R3TR/TABL/TBL1" adtcore:type="TABL" adtcore:name="TBL1" adtcore:packageName="$TMP" atcobject:author="DEVELOPER">
            <atcobject:findings/>
        </atcobject:object>
    </atcworklist:objects>
</atcworklist:worklist>"#;

#[test]
fn atc_worklist_parse_objects_and_priorities() {
    let (objects, total, by_priority) = parse_atc_worklist(ATC_WORKLIST_XML);
    assert_eq!(total, 3);
    assert_eq!(objects.len(), 2);
    assert_eq!(objects[0]["name"], "OBJ1");
    assert_eq!(objects[0]["packageName"], "$TMP");
    let findings = objects[0]["findings"].as_array().unwrap();
    assert_eq!(findings.len(), 3);
    assert_eq!(findings[0]["checkId"], "005056AB");
    assert_eq!(findings[0]["messageTitle"], "Exception occurred");
    assert_eq!(objects[1]["name"], "TBL1");
    assert_eq!(objects[1]["findings"].as_array().unwrap().len(), 0);
    assert_eq!(by_priority["1"], serde_json::json!(1));
    assert_eq!(by_priority["2"], serde_json::json!(1));
    assert_eq!(by_priority["3"], serde_json::json!(1));
}

#[test]
fn atc_run_xml_matches_sapcli_fixture() {
    let objs = vec![ObjectRef {
        r#type: "class".into(),
        name: "zcl_z001_dpc".into(),
    }];
    let xml = build_atc_run_xml(&objs, 100).unwrap();
    // 对齐 fixtures_adt_atc.py 的 ADT_XML_ATC_RUN_REQUEST_CLASS（adtcore:name 大写）
    assert!(
        xml.contains(r#"<atc:run xmlns:atc="http://www.sap.com/adt/atc" maximumVerdicts="100">"#)
    );
    assert!(xml.contains(r#"<objectSet kind="inclusive">"#));
    assert!(xml.contains(
        r#"adtcore:uri="/sap/bc/adt/oo/classes/zcl_z001_dpc" adtcore:name="ZCL_Z001_DPC""#
    ));
    // package URI 走 packages/ + percent 编码（$ → %24）
    let pkgs = vec![ObjectRef {
        r#type: "package".into(),
        name: "$iamtheking".into(),
    }];
    let xml = build_atc_run_xml(&pkgs, 69).unwrap();
    assert!(xml.contains(
        r#"adtcore:uri="/sap/bc/adt/packages/%24iamtheking" adtcore:name="$IAMTHEKING""#
    ));
    assert!(xml.contains(r#"maximumVerdicts="69""#));
}

#[test]
fn atc_run_infos_parse() {
    let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<atcworklist:worklistRun xmlns:atcworklist="http://www.sap.com/adt/atc/worklist">
    <atcworklist:worklistId>ID1</atcworklist:worklistId>
    <atcworklist:infos>
        <atcinfo:info xmlns:atcinfo="http://www.sap.com/adt/atc/info">
            <atcinfo:type>NO_OBJS</atcinfo:type>
            <atcinfo:description>Selection does not contain objects</atcinfo:description>
        </atcinfo:info>
    </atcworklist:infos>
</atcworklist:worklistRun>"#;
    let infos = parse_run_infos(xml);
    assert_eq!(infos.len(), 1);
    assert_eq!(infos[0]["type"], "NO_OBJS");
    assert_eq!(
        infos[0]["description"],
        "Selection does not contain objects"
    );
}

#[test]
fn coverage_extract_and_parse_a4h_fixtures() {
    let run_result = r#"<?xml version="1.0" encoding="utf-8"?>
<aunit:runResult xmlns:aunit="http://www.sap.com/adt/aunit">
  <external>
    <coverage adtcore:uri="/sap/bc/adt/runtime/traces/coverage/measurements/3279F0991F831FE1BBD7784888FB8069" xmlns:adtcore="http://www.sap.com/adt/core"/>
  </external>
</aunit:runResult>"#;
    assert_eq!(
        extract_coverage_measurement_id(run_result).as_deref(),
        Some("3279F0991F831FE1BBD7784888FB8069")
    );

    let meas_xml = r#"<?xml version="1.0" encoding="utf-8"?>
<cov:result name="ADT_ROOT_NODE" xmlns:cov="http://www.sap.com/adt/cov">
  <atom:link href="/sap/bc/adt/runtime/traces/coverage/results/RES123/statements" rel="http://www.sap.com/adt/relations/runtime/traces/coverage/results/bulkstatements" xmlns:atom="http://www.w3.org/2005/Atom"/>
  <nodes>
    <node>
      <adtcore:objectReference adtcore:uri="/sap/bc/adt/oo/classes/zcl_demo" adtcore:type="CLAS/OCP" adtcore:name="ZCL_DEMO" xmlns:adtcore="http://www.sap.com/adt/core"/>
      <coverages>
        <coverage type="branch" total="4" executed="2"/>
        <coverage type="procedure" total="2" executed="2"/>
        <coverage type="statement" total="10" executed="8"/>
      </coverages>
      <nodes>
        <node>
          <adtcore:objectReference adtcore:name="DO_WORK" adtcore:type="CLAS/OM" xmlns:adtcore="http://www.sap.com/adt/core"/>
          <coverages>
            <coverage type="statement" total="10" executed="8"/>
          </coverages>
          <atom:link href="/sap/bc/adt/runtime/traces/coverage/results/RES123/statements/ADT_ROOT_NODE/ZCL_DEMO/DO_WORK" rel="http://www.sap.com/adt/relations/runtime/traces/coverage/results/statements" xmlns:atom="http://www.w3.org/2005/Atom"/>
        </node>
      </nodes>
    </node>
  </nodes>
</cov:result>"#;
    let parsed = parse_coverage_measurements_xml(meas_xml);
    assert_eq!(parsed.bulk_result_id.as_deref(), Some("RES123"));
    assert_eq!(parsed.statement_uris.len(), 1);
    assert_eq!(parsed.nodes.len(), 1);
    assert_eq!(parsed.nodes[0].name, "ZCL_DEMO");
    assert_eq!(parsed.nodes[0].statement.as_ref().unwrap().percent, 80.0);
    assert_eq!(parsed.nodes[0].children.len(), 1);
    assert_eq!(parsed.nodes[0].children[0].name, "DO_WORK");
    let summary = summarize_coverage_nodes(&parsed.nodes);
    assert_eq!(summary["statement"]["percent"], 80.0);
    assert_eq!(summary["branch"]["percent"], 50.0);
    assert_eq!(summary["procedure"]["percent"], 100.0);

    let bulk_xml = r#"<?xml version="1.0" encoding="utf-8"?>
<cov:statementsBulkResponse xmlns:cov="http://www.sap.com/adt/cov">
  <cov:statementsResponse name="ZCL_DEMO.DO_WORK">
    <atom:link href="/sap/bc/adt/oo/classes/zcl_demo/source/main#start=32,7" rel="http://www.sap.com/adt/relations/source" xmlns:atom="http://www.w3.org/2005/Atom"/>
    <statement executed="1"><adtcore:objectReference adtcore:uri="/sap/bc/adt/oo/classes/zcl_demo/source/main#start=33,1;end=33,10" xmlns:adtcore="http://www.sap.com/adt/core"/></statement>
    <statement executed="0"><adtcore:objectReference adtcore:uri="/sap/bc/adt/oo/classes/zcl_demo/source/main#start=39,1;end=39,22" xmlns:adtcore="http://www.sap.com/adt/core"/></statement>
  </cov:statementsResponse>
</cov:statementsBulkResponse>"#;
    let stmts = parse_coverage_statements_xml(bulk_xml);
    assert_eq!(stmts.len(), 1);
    assert_eq!(stmts[0].name, "ZCL_DEMO.DO_WORK");
    assert_eq!(stmts[0].executed_lines, vec![33]);
    assert_eq!(stmts[0].missed_lines, vec![39]);
}
