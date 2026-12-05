//! abapGit XML 生成（native 引擎的元数据层）。
//!
//! 字节级纪律：native 生成的 XML 与 abapGit 序列化器输出对齐（信封、缩进、
//! 字段序都以 A4H 实测 fixtures 为准，见 tests/fixtures/abapgit/）。未移植的
//! 序列化器不要在这里发明形状——缺口走 export_object 的 warnings，或直接
//! 引导 agent 用 engine=abapgit（直调已装库，永远正典）。

/// XML 文本转义（asx 值段；abapGit 转义口径 & < >）。
fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// 标注值转义（@EndUserText.label 等 DDL 注解里的字符串字面量；同 XML 口径）。
pub(crate) fn esc_label(s: &str) -> String {
    esc(s)
}

/// DDLS 元数据 XML（native ddls 兜底族；对应 fixture `*.ddls.xml`）。
/// SOURCE_TYPE/ABAP_LANGUAGE_VERSION 是版本相关字段（fixture 里 W/5 来自
/// 816 的 view entity），native 保守省略——网关导入只用 DDTEXT。
pub(crate) fn ddls_xml(name: &str, description: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n\
<abapGit version=\"v1.0.0\" serializer=\"LCL_OBJECT_DDLS\" serializer_version=\"v1.0.0\">\n\
 <asx:abap xmlns:asx=\"http://www.sap.com/abapxml\" version=\"1.0\">\n\
  <asx:values>\n\
   <DDLS>\n\
    <DDLNAME>{}</DDLNAME>\n\
    <DDLANGUAGE>E</DDLANGUAGE>\n\
    <DDTEXT>{}</DDTEXT>\n\
   </DDLS>\n\
  </asx:values>\n\
 </asx:abap>\n\
</abapGit>\n",
        esc(&name.to_uppercase()),
        esc(description.trim())
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ddls_xml_matches_fixture_shape() {
        let xml = ddls_xml("zsobj_demo_v", "sample view");
        assert!(xml.contains("<abapGit version=\"v1.0.0\" serializer=\"LCL_OBJECT_DDLS\" serializer_version=\"v1.0.0\">"));
        assert!(xml.contains("<DDLNAME>ZSOBJ_DEMO_V</DDLNAME>"));
        assert!(xml.contains("<DDTEXT>sample view</DDTEXT>"));
        assert!(xml.ends_with("</abapGit>\n"));
    }

    #[test]
    fn ddls_xml_escapes_description() {
        let xml = ddls_xml("zv", "a<b & c");
        assert!(xml.contains("<DDTEXT>a&lt;b &amp; c</DDTEXT>"));
    }
}
