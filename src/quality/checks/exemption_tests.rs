use super::*;

/// 完整提案 fixture（属性 + 文本子元素 + restriction）。
const PROPOSAL_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<exemptionApply>
  <exemptionProposal>
    <finding xmlns:atcfinding="http://www.sap.com/adt/atc/finding" xmlns:adtcore="http://www.sap.com/adt/core"
      adtcore:uri="/sap/bc/adt/atc/findings/itemid/A32/index/9" adtcore:type="CLAS/OC" adtcore:name="ZCL_DEMO"
      atcfinding:location="ZCL_DEMO.CL_DO_WORK"
      atcfinding:processor="DEVUSER" atcfinding:lastChangedBy="DEVUSER" atcfinding:priority="1"
      atcfinding:checkId="005056AB" atcfinding:checkTitle="Test Env" atcfinding:messageId="0898"
      atcfinding:messageTitle="Exception occurred" atcfinding:exemptionApproval=""
      atcfinding:exemptionKind="A" atcfinding:checksum="AB12" atcfinding:quickfixInfo="QFIX-77">
      <quickfixes automatic="true" manual="false" pseudo="false"/>
    </finding>
    <package>ZDEMO_PKG</package>
    <subObject>CL_DO_WORK</subObject>
    <subObjectType>METH</subObjectType>
    <objectTypeDescr>Class</objectTypeDescr>
    <approver>APPROVER1</approver>
    <reason>FPOS</reason>
    <justification></justification>
    <notify>on_rejection</notify>
    <validUntil>2026-12-31</validUntil>
    <restriction>
      <thisFinding enabled="true">singlefinding</thisFinding>
      <rangeOfFindings enabled="false">
        <restrictByObject object="" package="" subobject=""></restrictByObject>
        <restrictByCheck check="" message=""></restrictByCheck>
      </rangeOfFindings>
    </restriction>
  </exemptionProposal>
</exemptionApply>"#;

#[test]
fn parses_proposal_with_finding_attrs_and_texts() {
    let p = parse_exemption_proposal(PROPOSAL_XML).unwrap();
    assert!(p.supported);
    assert_eq!(p.exemption_kind, "A");
    assert_eq!(p.finding["quickfixInfo"], "QFIX-77");
    assert_eq!(p.finding["checkTitle"], "Test Env");
    assert_eq!(p.finding["quickfixes"]["automatic"], true);
    assert_eq!(p.package, "ZDEMO_PKG");
    assert_eq!(p.sub_object, "CL_DO_WORK");
    assert_eq!(p.approver, "APPROVER1");
    assert_eq!(p.reason, "FPOS");
    assert_eq!(p.notify, "on_rejection");
    assert_eq!(p.valid_until, "2026-12-31");
    assert_eq!(p.restriction["this_finding"]["enabled"], true);
    assert_eq!(p.restriction["range_of_findings"]["enabled"], false);
    assert!(p.proposal_message.is_none());
}

#[test]
fn empty_exemption_kind_means_unsupported() {
    // 语义修正（真 A4H 核对 2026-12-23）：exemptionKind 空串 = "尚未豁免"
    // 的正常态，表单照常可用——supported 只看有没有 exemptionProposal 表单
    let xml = PROPOSAL_XML.replace(
        "atcfinding:exemptionKind=\"A\"",
        "atcfinding:exemptionKind=\"\"",
    );
    let p = parse_exemption_proposal(&xml).unwrap();
    assert!(p.supported);
    assert_eq!(p.exemption_kind, "");
}

#[test]
fn status_error_branch_raises_and_info_branch_passes() {
    let err_xml = r#"<exemptionApply><status><message>Exemption processing not active</message><type>E</type></status></exemptionApply>"#;
    let err = parse_exemption_proposal(err_xml).unwrap_err();
    assert_eq!(err.key, "EXEMPTION_STATUS_ERROR");
    assert!(err.message.contains("Exemption processing not active"));

    let info_xml = r#"<exemptionApply><status><message>already exempted</message><type>S</type></status></exemptionApply>"#;
    let p = parse_exemption_proposal(info_xml).unwrap();
    assert_eq!(p.proposal_message.as_deref(), Some("already exempted"));
}

#[test]
fn request_xml_keeps_child_order_and_escapes_non_ascii() {
    let p = parse_exemption_proposal(PROPOSAL_XML).unwrap();
    let xml = exemption_request_xml(
        "QFIX-77",
        &p,
        "APPROVER1",
        "OTHR",
        "误报：遗留兼容代码",
        "always",
        "2027-06-30",
    );
    // 子元素顺序（finding → package → subObject → … → validUntil）
    let order = [
        "<atcexmpt:finding>QFIX-77</atcexmpt:finding>",
        "<atcexmpt:package>ZDEMO_PKG</atcexmpt:package>",
        "<atcexmpt:subObject>CL_DO_WORK</atcexmpt:subObject>",
        "<atcexmpt:approver>APPROVER1</atcexmpt:approver>",
        "<atcexmpt:reason>OTHR</atcexmpt:reason>",
        "<atcexmpt:notify>always</atcexmpt:notify>",
        "<atcexmpt:validUntil>2027-06-30</atcexmpt:validUntil>",
    ];
    let mut last = 0;
    for token in order {
        let pos = xml.find(token).unwrap_or_else(|| panic!("缺少 {token}"));
        assert!(pos > last, "子元素顺序错乱: {token}");
        last = pos;
    }
    // restriction 回填提案值
    assert!(
        xml.contains("<atcexmpt:thisFinding enabled=\"true\">singlefinding</atcexmpt:thisFinding>")
    );
    // 816 核对（2026-12-23）：restrictByValidity 是 rangeOfFindings 的
    // 第三子元素，缺了后端报 "System expected the element restrictByValidity"
    let rbv = xml
        .find("<atcexmpt:restrictByValidity")
        .unwrap_or_else(|| panic!("缺少 restrictByValidity"));
    let rbc = xml.find("<atcexmpt:restrictByCheck").unwrap();
    let rbo = xml.find("<atcexmpt:restrictByObject").unwrap();
    assert!(
        rbo < rbc && rbc < rbv,
        "rangeOfFindings 子元素顺序：object→check→validity"
    );
    assert!(xml.contains("unrestricted=\"true\""));
    assert!(xml.contains(">unrestricted</atcexmpt:restrictByValidity>"));
    // 中文 → 数字实体（ASCII 安全），& 不再裸出现于 justification 段
    assert!(
        xml.contains("&#35823;&#25253;"),
        "中文 justification 应转数字实体"
    );
}

#[test]
fn parses_submit_status() {
    assert_eq!(
        parse_exemption_status(r#"<status><message>ok</message><type>S</type></status>"#),
        (Some("ok".into()), Some("S".into()))
    );
    assert_eq!(parse_exemption_status("<other/>"), (None, None));
}

#[test]
fn worklist_finding_now_carries_uri_and_quickfix_info() {
    // parse_atc_worklist 的 fixture finding 带 adtcore:uri + quickfixInfo
    let xml = r#"<atcobject:findings xmlns:atcfinding="http://www.sap.com/adt/atc/finding" xmlns:adtcore="http://www.sap.com/adt/core">
<atcfinding:finding adtcore:uri="/sap/bc/adt/atc/findings/itemid/A32/index/9" atcfinding:priority="1" atcfinding:checkId="005" atcfinding:checkTitle="T" atcfinding:messageId="0898" atcfinding:messageTitle="E" atcfinding:exemptionApproval="" atcfinding:exemptionKind="A" atcfinding:quickfixInfo="QFIX-77"/>
</atcobject:findings>"#;
    let (objects, total, _) = parse_atc_worklist(&format!(
        r#"<worklist><object uri="/sap/bc/adt/oo/classes/zcl_demo" type="CLAS/OC" name="ZCL_DEMO" packageName="ZPKG">{xml}</object></worklist>"#
    ));
    assert_eq!(total, 1);
    let f = &objects[0]["findings"][0];
    assert_eq!(f["quickfixInfo"], "QFIX-77", "豁免 markerId 的来源");
    assert_eq!(f["uri"], "/sap/bc/adt/atc/findings/itemid/A32/index/9");
}
