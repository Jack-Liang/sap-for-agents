use super::*;

// --- FII 行解析（v0.15） ---

fn fii_resp() -> crate::api::InvokeResponse {
    let row = |pairs: &[(&str, &str)]| {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), ScalarValue::Chars(v.to_string())))
            .collect::<HashMap<_, _>>()
    };
    crate::api::InvokeResponse {
        func: "FUNCTION_IMPORT_INTERFACE".into(),
        scalars: Default::default(),
        structs: Default::default(),
        return_table: None,
        unknown_fields: Vec::new(),
        tables: HashMap::from([
            (
                "IMPORT_PARAMETER".to_string(),
                vec![
                    row(&[
                        ("PARAMETER", "IV_A"),
                        ("DBFIELD", ""),
                        ("DEFAULT", "1"),
                        ("OPTIONAL", "X"),
                        ("TYP", "I"),
                    ]),
                    row(&[
                        ("PARAMETER", "USERNAME"),
                        ("DBFIELD", "BAPIBNAME-BAPIBNAME"),
                        ("OPTIONAL", ""),
                    ]),
                    // 空名行防御性跳过
                    row(&[("PARAMETER", " "), ("TYP", "I")]),
                ],
            ),
            (
                "TABLES_PARAMETER".to_string(),
                vec![row(&[
                    ("PARAMETER", "T_ROWS"),
                    ("DBSTRUCT", "ZAGW_ROW"),
                    ("OPTIONAL", "X"),
                ])],
            ),
            (
                "P_DOCU".to_string(),
                vec![
                    row(&[("PARAMETER", "IV_A"), ("KIND", "P"), ("STEXT", "左操作数")]),
                    row(&[
                        ("PARAMETER", "E_BOOM"),
                        ("KIND", "E"),
                        ("STEXT", "异常不算参数文本"),
                    ]),
                ],
            ),
        ]),
    }
}

#[test]
fn fii_rows_parse_directions_and_refs() {
    let resp = fii_resp();
    let rows = raw_rows(&resp, "IMPORT_PARAMETER", "DBFIELD", "IMPORT");
    assert_eq!(rows.len(), 2, "空 PARAMETER 行应跳过");
    assert_eq!(rows[0].name, "IV_A");
    assert_eq!(rows[0].direction, "IMPORT");
    assert!(rows[0].optional);
    assert_eq!(rows[0].default, "1");
    assert_eq!(rows[0].typ, "I");
    // LIKE 表-字段引用走 DBFIELD 列
    assert_eq!(rows[1].dbfield, "BAPIBNAME-BAPIBNAME");

    let tables = raw_rows(&resp, "TABLES_PARAMETER", "DBSTRUCT", "TABLES");
    assert_eq!(
        tables[0].dbfield, "ZAGW_ROW",
        "TABLES 行的类型引用在 DBSTRUCT 列"
    );
    assert_eq!(tables[0].direction, "TABLES");
    assert!(tables[0].optional);
}

#[test]
fn fii_param_docs_only_kind_p() {
    let docs = raw_param_docs(&fii_resp());
    assert_eq!(docs.get("IV_A").map(String::as_str), Some("左操作数"));
    assert!(!docs.contains_key("E_BOOM"));
}

#[test]
fn fallback_decision_preserves_not_found_semantics() {
    // NOT_FOUND 类（key 或 404 状态）不降级
    assert!(!should_fallback_to_adt(&RfcError {
        code: 5,
        status: 404,
        key: "FU_NOT_FOUND".into(),
        message: String::new(),
    }));
    assert!(!should_fallback_to_adt(&RfcError {
        code: 17,
        status: 404,
        key: "RFC_NOT_FOUND".into(),
        message: String::new(),
    }));
    // 404 状态即使 key 不含 NOT_FOUND 也不降级
    assert!(!should_fallback_to_adt(&RfcError {
        code: 4,
        status: 404,
        key: "ERROR_MESSAGE".into(),
        message: String::new(),
    }));
    // FL 180 等业务错误（key=ERROR_MESSAGE, 400）→ 降级
    assert!(should_fallback_to_adt(&RfcError {
        code: 4,
        status: 400,
        key: "ERROR_MESSAGE".into(),
        message: "ID:FL Type:E Number:180 Source wider than 72 char".into(),
    }));
    // 5xx 也降级（SAP 端 RPY 异常等）
    assert!(should_fallback_to_adt(&RfcError {
        code: 3,
        status: 500,
        key: "RFC_ABAP_RUNTIME_FAILURE".into(),
        message: String::new(),
    }));
}

#[test]
fn scan_finds_quoted_call_function_targets() {
    let lines: Vec<String> = vec![
        "  CALL FUNCTION 'BAPI_TRANSACTION_COMMIT'".into(),
        "    call function 'z_foo'".into(),
        "  CALL FUNCTION '/SDF/EWA_GET_ABAP_DUMPS' DESTINATION 'NONE'.".into(),
        "  PERFORM do_something.".into(),
    ];
    assert_eq!(
        scan_called_functions(&lines, "", 30),
        vec![
            "BAPI_TRANSACTION_COMMIT",
            "Z_FOO",
            "/SDF/EWA_GET_ABAP_DUMPS"
        ]
    );
}

#[test]
fn scan_skips_comments_dynamics_duplicates_and_self() {
    let lines: Vec<String> = vec![
        "* CALL FUNCTION 'COMMENTED_OUT'".into(),
        "  X = 1. \" CALL FUNCTION 'INLINE_COMMENT'".into(),
        "  CALL FUNCTION lv_dynamic.".into(),
        "  CALL FUNCTION 'DUP'.".into(),
        "  CALL FUNCTION 'dup'.".into(),
        "  CALL FUNCTION 'SELF'.".into(),
        "  CALL FUNCTION 'KEPT'.".into(),
    ];
    assert_eq!(
        scan_called_functions(&lines, "SELF", 30),
        vec!["DUP", "KEPT"]
    );
}

#[test]
fn scan_respects_cap_in_first_seen_order() {
    let lines: Vec<String> = (1..=5)
        .map(|i| format!("  CALL FUNCTION 'FM_{}'.", i))
        .collect();
    assert_eq!(
        scan_called_functions(&lines, "", 3),
        vec!["FM_1", "FM_2", "FM_3"]
    );
}

#[test]
fn prologue_formats_scalars_structs_and_optionals() {
    let params = vec![
        (
            "IMPORT".into(),
            "WAIT".into(),
            "CHAR(1)".into(),
            1,
            true,
            "等待更新结束".into(),
        ),
        (
            "EXPORT".into(),
            "RETURN".into(),
            "STRUCT(TYPE,ID,NUMBER,MESSAGE)".into(),
            0,
            false,
            String::new(),
        ),
    ];
    let out = format_prologue_dep("BAPI_TRANSACTION_COMMIT", &params);
    assert_eq!(out[0], "FUNCTION BAPI_TRANSACTION_COMMIT.");
    assert!(out[1].starts_with("  IMPORT  WAIT"), "got: {}", out[1]);
    assert!(
        out[1].ends_with("CHAR(1) 可选 -- 等待更新结束"),
        "got: {}",
        out[1]
    );
    assert!(out[2].starts_with("  EXPORT  RETURN"), "got: {}", out[2]);
    assert!(
        out[2].ends_with("STRUCT(TYPE,ID,NUMBER,MESSAGE)"),
        "got: {}",
        out[2]
    );
    // 列对齐：方向列 8 字符、名字列 31 字符，两行的类型表达从同一列开始
    let type_col = |l: &str| l.find("CHAR(1)").or_else(|| l.find("STRUCT("));
    assert_eq!(type_col(&out[1]), type_col(&out[2]));
}

#[test]
fn missing_et_data_param_detection() {
    let mk = |key: &str, msg: &str| RfcError {
        code: 20,
        status: 400,
        key: key.into(),
        message: msg.into(),
    };
    assert!(is_missing_et_data_param(&mk(
        "RFC_INVALID_PARAMETER",
        "field 'USE_ET_DATA_4_RETURN' not found"
    )));
    assert!(is_missing_et_data_param(&mk(
        "RFC_INVALID_PARAMETER",
        "field 'ET_DATA' not found"
    )));
    assert!(!is_missing_et_data_param(&mk(
        "RFC_INVALID_PARAMETER",
        "field 'QUERY_TABLE' not found"
    )));
    assert!(!is_missing_et_data_param(&mk(
        "DATA_BUFFER_EXCEEDED",
        "USE_ET_DATA_4_RETURN"
    )));
}

#[test]
fn parse_delimited_rows_handles_et_data_and_legacy_wa() {
    let fields = vec!["MANDT".to_string(), "CCCATEGORY".to_string()];
    let mk_resp = |table: &str, col: &str, val: &str| crate::api::InvokeResponse {
        func: "RFC_READ_TABLE".into(),
        scalars: Default::default(),
        structs: Default::default(),
        return_table: None,
        unknown_fields: Vec::new(),
        tables: HashMap::from([(
            table.to_string(),
            vec![HashMap::from([(
                col.to_string(),
                ScalarValue::Chars(val.to_string()),
            )])],
        )]),
    };

    // ET_DATA.LINE（不裁剪尾部空格）
    let et = mk_resp("ET_DATA", "LINE", "001\u{1}C");
    let rows = parse_delimited_rows(&et, "ET_DATA", "LINE", &fields, '\u{1}', false);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["MANDT"], "001");
    assert_eq!(rows[0]["CCCATEGORY"], "C");

    // DATA.WA（定长 CHAR(512) 尾部空格填充会被裁剪）
    let wa = mk_resp("DATA", "WA", "001\u{1}C     ");
    let rows = parse_delimited_rows(&wa, "DATA", "WA", &fields, '\u{1}', true);
    assert_eq!(rows[0]["MANDT"], "001");
    assert_eq!(rows[0]["CCCATEGORY"], "C");

    // 分隔符为空格时不裁剪，避免吃掉空尾列
    let wa_space = mk_resp("DATA", "WA", "001 ");
    let rows = parse_delimited_rows(&wa_space, "DATA", "WA", &fields, ' ', true);
    assert_eq!(rows[0]["MANDT"], "001");
    assert_eq!(rows[0]["CCCATEGORY"], "");
}

// ================= WHERE 预检（validate_where_for_rfc） =================

use super::validate_where_for_rfc;
use std::collections::HashMap;

fn fields(map: &[(&str, i32)]) -> Option<HashMap<String, i32>> {
    Some(
        map.iter()
            .map(|(n, t)| ((*n).to_string(), *t))
            .collect::<HashMap<_, _>>(),
    )
}

/// 888q 实证的 dump 形态：shell 吃掉引号 → 裸字面量
#[test]
fn where_precheck_catches_quote_stripped_literal() {
    let f = fields(&[("UNAME", 0), ("DATUM", 1)]);
    // 字母类裸 token 不是字段 → 拒
    let e = validate_where_for_rfc("SNAP", f.as_ref(), &["UNAME = LYTST".into()]).unwrap_err();
    assert_eq!(e.key, "WHERE_STRICT_MODE");
    assert_eq!(e.status, 400);
    assert!(
        e.message.contains("LYTST"),
        "报错要点名裸 token: {}",
        e.message
    );
    // 日期列裸数字 → 拒（DATUM = '20261210' 才对）
    let e = validate_where_for_rfc("SNAP", f.as_ref(), &["DATUM = 20261210".into()]).unwrap_err();
    assert!(e.message.contains("20261210"), "{}", e.message);
}

#[test]
fn where_precheck_passes_legal_forms() {
    let f = fields(&[("UNAME", 0), ("DATUM", 1), ("PRICE", 8), ("ERNAM", 0)]);
    for w in [
        vec!["UNAME = 'LYTST'"],
        vec!["DATUM = '20261210'"],
        vec!["PRICE > 100"],           // INT 列裸数字合法
        vec!["PRICE BETWEEN 1 AND 5"], // BETWEEN 首操作数合法
        vec!["UNAME = ERNAM"],         // 列对列（都在字段清单）
        vec!["UNAME LIKE 'A%'"],
        vec!["UNAME IN ('A', 'B')"],
        vec!["UNAME EQ 'X' AND DATUM <> '20260101'"], // ABAP 词形运算符
        vec![],                                       // 无条件
        vec!["   "],                                  // 全空白片段
    ] {
        let clauses: Vec<String> = w.iter().map(|s| s.to_string()).collect();
        assert!(
            validate_where_for_rfc("T", f.as_ref(), &clauses).is_ok(),
            "合法形态被误杀: {clauses:?}"
        );
    }
}

/// 无字段清单（DDIC 拉不到）→ 退化为结构检查，不误杀可能的合法片段
#[test]
fn where_precheck_degrades_without_field_types() {
    assert!(validate_where_for_rfc("T", None, &["UNAME = LYTST".into()]).is_ok());
    assert!(validate_where_for_rfc("T", None, &["DATUM = 20261210".into()]).is_ok());
    // 但结构错误仍拦
    assert!(validate_where_for_rfc("T", None, &["A = 'X".into()]).is_err());
    assert!(validate_where_for_rfc("T", None, &["ID IN (SELECT ID FROM T2)".into()]).is_err());
}

#[test]
fn where_precheck_structural_errors() {
    let f = fields(&[("A", 0)]);
    // 未闭合引号（跨片段拼接后整体判定）
    assert!(
        validate_where_for_rfc("T", f.as_ref(), &["A = 'XY".into(), "AND B = 'Z'".into()]).is_err()
    );
    // 子查询
    assert!(validate_where_for_rfc("T", f.as_ref(), &["A IN (SELECT X FROM Y)".into()]).is_err());
    // 运算符悬空
    let e = validate_where_for_rfc("T", f.as_ref(), &["A =".into()]).unwrap_err();
    assert!(e.message.contains("缺少操作数"), "{}", e.message);
    // IN 列表里的裸串/裸数字同样按列类型判
    let e = validate_where_for_rfc("T", f.as_ref(), &["A IN (1000, 2000)".into()]).unwrap_err();
    assert!(e.message.contains("1000"), "{}", e.message);
}

/// 字面量内的 '' 转义不该被当成闭合
#[test]
fn where_precheck_handles_escaped_quote_in_literal() {
    let f = fields(&[("NAME", 0)]);
    assert!(validate_where_for_rfc(
        "T",
        f.as_ref(),
        &["NAME = 'O''BRIEN' AND NAME <> ''".into()]
    )
    .is_ok());
}

// --- CROSS where-used 通道（v1.0.x）---

#[test]
fn classify_user_include_real_shapes() {
    // 真机实测形态（ed1/a4h CROSS INCLUDE 列）
    let cases = [
        ("ZSD011", ("PROG", "ZSD011")), // 普通报表
        (
            "CL_CMD_QLTY_OVP_PROD_DPC======CM007",
            ("CLAS", "CL_CMD_QLTY_OVP_PROD_DPC"),
        ), // 类方法 include
        (
            "CL_HRPIQNL_CENTRALCTRLER_IN===CM001",
            ("CLAS", "CL_HRPIQNL_CENTRALCTRLER_IN"),
        ), // 长名类 include（===截断填充）同样识别
        ("SAPLSUSR", ("FUGR", "SUSR")), // 函数组主程序
        ("LCOM_CATEGORY_APIF10", ("FUGR", "COM_CATEGORY_API")), // 组成员 FM include
        ("LEHPRC_CP_IM50LU02", ("FUGR", "EHPRC_CP_IM50L")), // 名字含 L 的组
        ("LSUSRF10", ("FUGR", "SUSR")), // F10 尾缀
        ("LZSFATOP", ("FUGR", "ZSFA")), // TOP 尾缀 → 组名 ZSFA（真实形态无下划线）
        ("LBTCHDEF", ("PROG", "LBTCHDEF")), // 尾缀不认识 → 保持原名不乱截
        ("", ("PROG", "")),             // 空值不炸
    ];
    for (inc, (kind, obj)) in cases {
        let (t, o) = classify_user_include(inc);
        assert_eq!((t.as_str(), o.as_str()), (kind, obj), "include: {inc}");
    }
}

#[test]
fn group_suffix_strip_never_eats_short_names() {
    // 剥后剩空/过短一律拒绝（组名保真优先于分类）
    assert_eq!(strip_group_include_suffix("TOP"), None);
    assert_eq!(strip_group_include_suffix("F10"), None);
    assert_eq!(strip_group_include_suffix("AB"), None);
    assert_eq!(strip_group_include_suffix("XU01"), Some("X".to_string()));
}
