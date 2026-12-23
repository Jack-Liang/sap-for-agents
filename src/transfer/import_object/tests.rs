use super::*;

const CLAS_XML: &str = include_str!("../../../tests/fixtures/abapgit/zcl_sobj_demo.clas.xml");
const TABL_XML: &str = include_str!("../../../tests/fixtures/abapgit/zsobj_demo.tabl.xml");
const DDLS_XML: &str = include_str!("../../../tests/fixtures/abapgit/zsobj_demo_v.ddls.xml");
const FUGR_XML: &str = include_str!("../../../tests/fixtures/abapgit/zsobj_fugr_demo.fugr.xml");
const PROG_XML: &str = include_str!("../../../tests/fixtures/abapgit/zsobj_demo_prog_tmp.prog.xml");

#[test]
fn identify_clas_from_serializer_marker() {
    let ident = identify_from_xml(CLAS_XML, "zcl_sobj_demo.clas.xml").expect("应识别");
    assert!(matches!(ident.obj_type, ObjectType::Class));
    assert_eq!(ident.name, "ZCL_SOBJ_DEMO");
}

#[test]
fn identify_tabl_and_ddls() {
    let t = identify_from_xml(TABL_XML, "zsobj_demo.tabl.xml").expect("应识别");
    assert!(matches!(t.obj_type, ObjectType::Table));
    assert_eq!(t.name, "ZSOBJ_DEMO");
    let d = identify_from_xml(DDLS_XML, "zsobj_demo_v.ddls.xml").expect("应识别");
    assert!(matches!(d.obj_type, ObjectType::CdsView));
}

#[test]
fn identify_fugr_takes_group_from_filename() {
    let ident = identify_from_xml(FUGR_XML, "zsobj_fugr_demo.fugr.xml").expect("应识别");
    assert!(matches!(ident.obj_type, ObjectType::FunctionGroup));
    assert_eq!(ident.name, "ZSOBJ_FUGR_DEMO");
    assert_eq!(ident.group, "ZSOBJ_FUGR_DEMO");
}

#[test]
fn identify_prog_from_progdir_name() {
    let ident = identify_from_xml(PROG_XML, "zsobj_demo_prog_tmp.prog.xml").expect("应识别");
    assert!(matches!(ident.obj_type, ObjectType::Program));
    assert_eq!(ident.name, "ZSOBJ_DEMO_PROG_TMP");
}

#[test]
fn classify_suffix_families() {
    assert!(matches!(
        classify_suffix("zcl_x.clas.abap"),
        Some(ObjectType::Class)
    ));
    assert!(matches!(
        classify_suffix("zg.fugr.xml"),
        Some(ObjectType::FunctionGroup)
    ));
    assert!(matches!(
        classify_suffix("zso.ddls.asddls"),
        Some(ObjectType::CdsView)
    ));
    // native 形态（v0.21 包级导出 token）
    assert!(matches!(
        classify_suffix("zs.tabl.ddl"),
        Some(ObjectType::Table)
    ));
    assert!(classify_suffix("readme.md").is_none());
}

#[test]
fn denamespace_forms() {
    assert_eq!(denamespace("zfoo"), "ZFOO");
    assert_eq!(denamespace("#ns#zfoo"), "/NS/ZFOO");
    // SAP 命名空间只有一层（/NS/NAME）；多层输入不是合法形态，不断言
}

/// TABL XML → DDL 重建：字段序/键/not null/内建类型映射逐项对拍
/// （fixture 是 A4H 816 真机序列化）。
#[test]
fn tabl_ddl_reconstruction_matches_live_shape() {
    let t = tabl_ddl_from_xml(TABL_XML, "ZSOBJ_DEMO").expect("应重建成功");
    let (ddl, warnings) = (t.ddl, t.warnings);
    assert!(
        ddl.contains("@EndUserText.label : 'sample table for export fixtures'"),
        "{ddl}"
    );
    assert!(
        ddl.contains("@AbapCatalog.enhancement.category : #NOT_EXTENSIBLE"),
        "{ddl}"
    );
    assert!(
        ddl.contains("@AbapCatalog.tableCategory : #TRANSPARENT"),
        "{ddl}"
    );
    assert!(ddl.contains("@AbapCatalog.deliveryClass : #A"), "{ddl}");
    assert!(ddl.contains("define table zsobj_demo {"), "{ddl}");
    assert!(ddl.contains("key client : abap.clnt not null;"), "{ddl}");
    assert!(ddl.contains("key id : abap.char(10) not null;"), "{ddl}");
    assert!(ddl.contains("value : abap.char(50);"), "{ddl}");
    // DD09L 技术设置缺口显式可见
    assert!(warnings.iter().any(|w| w.contains("DD09L")), "{warnings:?}");
}

/// INTTAB（结构）形态：abap2xlsx 真机 XML——`define structure` + 仅两条
/// 标注 + ROLLNAME 引用字段（含具名嵌套结构 COMPTYPE=S），无 key/not-null。
#[test]
fn tabl_ddl_inttab_rebuilds_as_structure() {
    const INTTAB_XML: &str =
        include_str!("../../../tests/fixtures/abapgit/zexcel_drawing_position.tabl.xml");
    let t = tabl_ddl_from_xml(INTTAB_XML, "ZEXCEL_DRAWING_POSITION").expect("应重建成功");
    assert!(t.is_structure);
    assert!(
        t.ddl.contains("define structure zexcel_drawing_position {"),
        "{}",
        t.ddl
    );
    assert!(
        !t.ddl.contains("tableCategory"),
        "结构不得带表级标注: {}",
        t.ddl
    );
    assert!(!t.ddl.contains("key "), "结构字段无键语义: {}", t.ddl);
    assert!(
        t.ddl.contains("from : zexcel_drawing_location;"),
        "嵌套结构字段: {}",
        t.ddl
    );
    assert!(
        t.warnings.iter().all(|w| !w.contains("DD09L")),
        "结构无 DD09L 警告"
    );
}

#[test]
fn ddic_builtin_mappings() {
    assert_eq!(ddic_builtin("CLNT", "3", ""), Some("abap.clnt".into()));
    assert_eq!(ddic_builtin("CHAR", "10", ""), Some("abap.char(10)".into()));
    assert_eq!(ddic_builtin("NUMC", "8", ""), Some("abap.numc(8)".into()));
    assert_eq!(ddic_builtin("DATS", "8", ""), Some("abap.dats".into()));
    assert_eq!(
        ddic_builtin("DEC", "11", "2"),
        Some("abap.dec(11, 2)".into())
    );
    assert_eq!(
        ddic_builtin("CURR", "13", "2"),
        Some("abap.curr(13, 2)".into())
    );
    assert_eq!(ddic_builtin("INT8", "16", ""), Some("abap.int8".into()));
    assert_eq!(ddic_builtin("STRG", "0", ""), Some("abap.string".into()));
    assert_eq!(ddic_builtin("ACCP", "6", ""), None, "未映射类型显式 None");
}

#[test]
fn is_noise_filters_repo_chaff() {
    assert!(is_noise(".abapgit.xml"));
    assert!(is_noise("export_manifest.json"));
    assert!(is_noise("src/zagt/package.devc.xml"));
    assert!(!is_noise("src/zagt/zcl_x.clas.abap"));
}

/// FM 段解析：FUNCTIONS/item 的 FUNCNAME/REMOTE_CALL/SHORT_TEXT 三元组。
#[test]
fn fugr_functions_parse_via_walk_xml() {
    let elems = crate::objects::walk_xml(FUGR_XML);
    let mut fms = Vec::new();
    let mut current: Option<(String, String, String)> = None;
    for e in &elems {
        if e.name == "item" && e.parents.last().map(String::as_str) == Some("FUNCTIONS") {
            if let Some(c) = current.take() {
                fms.push(c);
            }
            current = Some((String::new(), String::new(), String::new()));
        } else if e.parent_is("item")
            && e.parents.len() >= 2
            && e.parents[e.parents.len() - 2] == "FUNCTIONS"
        {
            if let Some(c) = current.as_mut() {
                match e.name.as_str() {
                    "FUNCNAME" => c.0 = e.text.trim().to_string(),
                    "REMOTE_CALL" => c.1 = e.text.trim().to_string(),
                    "SHORT_TEXT" => c.2 = e.text.trim().to_string(),
                    _ => {}
                }
            }
        }
    }
    if let Some(c) = current.take() {
        fms.push(c);
    }
    assert_eq!(fms.len(), 1);
    assert_eq!(fms[0].0, "ZSOBJ_CALC");
    assert_eq!(fms[0].1, "R"); // RFC-enabled → 导入侧映射 rfc_enabled
    assert_eq!(fms[0].2, "sample calculator");
}

/// 通用识别回退：`.msag.xml` 等扩展族按 token 识别（abapgit 引擎扩展族）。
#[test]
fn identify_generic_token_fallback() {
    let mut files = BTreeMap::new();
    files.insert("zabap2xlsx.msag.xml".to_string(), "<MSAG/>".to_string());
    let input = InputSet {
        files,
        has_xml: false,
    };
    let ident = identify(&input, None).expect("msag 应经通用回退识别");
    assert!(matches!(ident.obj_type, ObjectType::Msag));
    assert_eq!(ident.name, "ZABAP2XLSX");
}

/// 文件名白名单：合法形态通过，特殊字符/超长拒绝（ABAP 字面量安全边界）。
#[test]
fn sanitize_file_name_rules() {
    assert_eq!(
        sanitize_file_name("ZCL_EXCEL.CLAS.ABAP"),
        Some("zcl_excel.clas.abap".into())
    );
    assert_eq!(
        sanitize_file_name("zexcel_d_font.tabl.xml"),
        Some("zexcel_d_font.tabl.xml".into())
    );
    assert!(sanitize_file_name("has space.xml").is_none());
    assert!(sanitize_file_name("pipe|.xml").is_none());
    assert!(sanitize_file_name("").is_none());
}

/// abapgit 载荷展开（桥协议）：路径 /src/、base64 内容、可逆解码。
#[test]
fn abapgit_payload_expansion() {
    use base64::Engine as _;
    let mut files = BTreeMap::new();
    let content = "CLASS zfoo DEFINITION.\nENDCLASS.";
    files.insert("zfoo.clas.abap".to_string(), content.to_string());
    let input = InputSet {
        files,
        has_xml: false,
    };
    let ident = Identified {
        obj_type: ObjectType::Class,
        name: "ZFOO".into(),
        group: String::new(),
    };
    let payload = abapgit_import_payload(&input, &ident).expect("应展开");
    let arr = payload.as_array().expect("载荷应为 JSON 数组");
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["path"], "/src/");
    assert_eq!(arr[0]["filename"], "zfoo.clas.abap");
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(arr[0]["data_b64"].as_str().expect("data_b64 必为字符串"))
        .expect("应为合法 base64");
    assert_eq!(String::from_utf8(decoded).unwrap(), content);
}

/// XML_STASH → 规范文件名（{name}.{token}.xml；msag 族在内）。
#[test]
fn canonical_xml_name_families() {
    let mk = |t| Identified {
        obj_type: t,
        name: "ZFOO".into(),
        group: String::new(),
    };
    assert_eq!(
        canonical_xml_name(&mk(ObjectType::Structure)).as_deref(),
        Some("zfoo.tabl.xml")
    );
    assert_eq!(
        canonical_xml_name(&mk(ObjectType::Msag)).as_deref(),
        Some("zfoo.msag.xml")
    );
}

/// 桥 log 数组 → 行清单（只取 text，上限 200）。
#[test]
fn bridge_log_lines_extraction() {
    let out = serde_json::json!({
        "ok": true,
        "log_status": "S",
        "log": [
            {"type": "S", "text": "Object ZFOO imported", "obj_type": "CLAS"},
            {"type": "", "text": ""},
            {"type": "W", "text": "inactive object"},
        ],
    });
    let lines = bridge_log_lines(&out);
    assert_eq!(
        lines,
        vec![
            "Object ZFOO imported".to_string(),
            "inactive object".to_string()
        ]
    );
}
