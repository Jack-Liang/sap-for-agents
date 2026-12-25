//! 面向 AI 的 SAP 元数据发现：封装对 ABAP 标准 RFC 的语义化调用。
//!
//! 与 `metadata.rs`（走 C API）不同，本模块的功能靠调用 ABAP 端的标准 RFC 实现：
//! - 搜索函数：`RFC_FUNCTION_SEARCH`
//! - DDIC 字段语义：`DDIF_FIELDINFO_GET`
//! - 函数长文档：`RFC_READ_TEXT`
//!
//! 这些都是普通 RFC，复用 `api::execute_collect` 即可，无需新 FFI。
//! 每个封装函数把原始表/标量结果映射成语义化的 Rust 结构体。

use crate::api::{FieldSpec, InvokeRequest, ScalarValue};
use crate::connection::RfcConnection;
use crate::error::RfcError;
use crate::invoke_engine::execute_collect_with;
use serde::Serialize;
use std::collections::HashMap;

/// 搜索结果条目：一个可远程调用的函数模块
#[derive(Debug, Clone, Serialize)]
pub struct FunctionEntry {
    pub name: String,
    /// 函数组（可能为空）
    pub group: String,
    /// 短文本描述
    pub description: String,
}

/// 搜索可远程调用的函数模块。
/// 内部调用 ABAP RFC `RFC_FUNCTION_SEARCH`。
///
/// - `pattern`: 函数名通配符，如 `BAPI_USER_*`（空表示 `*`）
/// - `group`: 函数组过滤（空表示不限制）
/// - `max_results`: 最多返回条数（防巨型结果集，默认 50）
pub fn search_functions(
    meta: &crate::metadata::MetadataCache,
    conn: &RfcConnection,
    pattern: &str,
    group: &str,
    max_results: usize,
) -> Result<Vec<FunctionEntry>, RfcError> {
    let req = InvokeRequest {
        func_name: "RFC_FUNCTION_SEARCH".to_string(),
        inputs: HashMap::from([
            (
                "FUNCNAME".to_string(),
                ScalarValue::Chars(if pattern.is_empty() {
                    "*".to_string()
                } else {
                    pattern.to_uppercase()
                }),
            ),
            (
                "GROUPNAME".to_string(),
                ScalarValue::Chars(group.to_uppercase()),
            ),
        ]),
        table_outputs: HashMap::from([("FUNCTIONS".to_string(), function_table_spec())]),
        ..Default::default()
    };

    // 无匹配时 SAP 抛 ABAP_EXCEPTION(NO_FUNCTION_FOUND)——按搜索 API 惯例视为"空结果"而非错误。
    // （且避免 error_info.message 残留上次失败调用信息，误导调用方 / 串扰多用户）
    let resp = match execute_collect_with(meta, conn, &req) {
        Ok(r) => r,
        Err(e) if e.key == "NO_FUNCTION_FOUND" => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let table = resp.tables.get("FUNCTIONS").cloned().unwrap_or_default();

    let mut out = Vec::new();
    for row in table.into_iter().take(max_results) {
        out.push(FunctionEntry {
            name: row
                .get("FUNCNAME")
                .map(|v| v.clone().into_chars())
                .unwrap_or_default(),
            group: row
                .get("GROUPNAME")
                .map(|v| v.clone().into_chars())
                .unwrap_or_default(),
            description: row
                .get("STEXT")
                .map(|v| v.clone().into_chars())
                .unwrap_or_default(),
        });
    }
    Ok(out)
}

/// RFC_FUNCTION_SEARCH 结果表的字段规格。
/// SAP 不同版本字段可能略有差异，对缺失字段容错（unwrap_or_default）。
fn function_table_spec() -> Vec<FieldSpec> {
    vec![
        FieldSpec {
            name: "FUNCNAME".to_string(),
            max_len: Some(30),
            auto: false,
        },
        FieldSpec {
            name: "GROUPNAME".to_string(),
            max_len: Some(18),
            auto: false,
        },
        FieldSpec {
            name: "STEXT".to_string(),
            max_len: Some(79),
            auto: false,
        },
    ]
}

/// DDIC 字段的固定值（域的值范围，如状态码 → 描述）
#[derive(Debug, Clone, Serialize)]
pub struct FixedValue {
    pub value: String,
    pub text: String,
}

/// 单个 DDIC 字段的语义元数据（来自 DDIF_FIELDINFO_GET 的 DFIES 结构）
#[derive(Debug, Clone, Default, Serialize)]
pub struct FieldSemantics {
    pub field: String,
    /// 数据元素（Roll Name）
    pub data_element: String,
    /// 域（Domain）
    pub domain: String,
    /// 检查表（Check Table）
    pub check_table: String,
    /// 字段描述（短文本）
    pub description: String,
    /// 字段文本（中等长度标签）
    pub medium_label: String,
    /// 固定值列表（域的固定值范围）
    pub fixed_values: Vec<FixedValue>,
}

/// 查询单个 DDIC 字段的语义元数据。
/// 内部调用 ABAP RFC `DDIF_FIELDINFO_GET`，返回 DFIES 结构 + 固定值表。
///
/// - `table`: 表/结构/视图名（如 MARA）
/// - `field`: 字段名（如 MATNR）
/// - `lang`: 语言（如 ZH/EN，影响文本标签语言）
pub fn read_ddic_field_info(
    meta: &crate::metadata::MetadataCache,
    conn: &RfcConnection,
    table: &str,
    field: &str,
    lang: &str,
) -> Result<FieldSemantics, RfcError> {
    let req = InvokeRequest {
        func_name: "DDIF_FIELDINFO_GET".to_string(),
        inputs: HashMap::from([
            (
                "TABNAME".to_string(),
                ScalarValue::Chars(table.to_uppercase()),
            ),
            // 注意：查结构单字段必须用 LFIELDNAME 而非 FIELDNAME（后者对结构无效）
            (
                "LFIELDNAME".to_string(),
                ScalarValue::Chars(field.to_uppercase()),
            ),
            ("LANGU".to_string(), ScalarValue::Chars(lang.to_string())),
            ("ALL_TYPES".to_string(), ScalarValue::Chars("X".to_string())),
        ]),
        // DFIES_WA 是 EXPORT 结构体（单字段语义），FIXED_VALUES 是 TABLES（固定值列表）
        struct_outputs: HashMap::from([("DFIES_WA".to_string(), dfies_field_spec())]),
        table_outputs: HashMap::from([("FIXED_VALUES".to_string(), fixed_values_spec())]),
        ..Default::default()
    };

    let resp = execute_collect_with(meta, conn, &req)?;
    let dfies = resp.structs.get("DFIES_WA").cloned().unwrap_or_default();

    let fixed_values = resp
        .tables
        .get("FIXED_VALUES")
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .map(|row| FixedValue {
            value: row
                .get("LOW")
                .map(|v| v.clone().into_chars())
                .unwrap_or_default(),
            text: row
                .get("DDTEXT")
                .map(|v| v.clone().into_chars())
                .unwrap_or_default(),
        })
        .collect();

    Ok(FieldSemantics {
        field: field.to_uppercase(),
        data_element: dfies
            .get("ROLLNAME")
            .map(|v| v.clone().into_chars())
            .unwrap_or_default(),
        domain: dfies
            .get("DOMNAME")
            .map(|v| v.clone().into_chars())
            .unwrap_or_default(),
        check_table: dfies
            .get("CHECKTABLE")
            .map(|v| v.clone().into_chars())
            .unwrap_or_default(),
        description: dfies
            .get("FIELDTEXT")
            .map(|v| v.clone().into_chars())
            .unwrap_or_default(),
        medium_label: dfies
            .get("SCRTEXT_M")
            .map(|v| v.clone().into_chars())
            .unwrap_or_default(),
        fixed_values,
    })
}

/// DFIES 结构体输出的字段规格（DDIF_FIELDINFO_GET 的 FIELDINFO 参数）。
/// 字段名取自 SAP DFIES 结构定义；对可能缺失的字段容错。
fn dfies_field_spec() -> Vec<FieldSpec> {
    [
        "ROLLNAME",   // 数据元素
        "DOMNAME",    // 域
        "CHECKTABLE", // 检查表
        "FIELDTEXT",  // 字段描述
        "SCRTEXT_M",  // 中等标签
        "SCRTEXT_L",  // 长标签
        "SCRTEXT_S",  // 短标签
    ]
    .into_iter()
    .map(|name| FieldSpec {
        name: name.to_string(),
        max_len: Some(79),
        auto: false,
    })
    .collect()
}

/// 固定值表（DD07V）的字段规格
fn fixed_values_spec() -> Vec<FieldSpec> {
    vec![
        FieldSpec {
            name: "LOW".to_string(),
            max_len: Some(10),
            auto: false,
        },
        FieldSpec {
            name: "DDTEXT".to_string(),
            max_len: Some(60),
            auto: false,
        },
    ]
}

/// 函数模块的文档（短文本 + SE37 长文本）
#[derive(Debug, Clone, Default, Serialize)]
pub struct FunctionDoc {
    #[allow(dead_code)]
    pub name: String,
    /// 短文本（函数模块的 STEXT，来自 FUNCTION_SEARCH 或元数据）
    pub short_text: String,
    /// SE37 长文档（来自 RFC_READ_TEXT，文本对象 FUNC，ID u）
    pub long_text: String,
    /// 读取过程中是否遇到警告（如文档对象不存在）
    pub warning: Option<String>,
}

/// 读取函数模块的 SE37 长文档。
/// 内部调用 ABAP 函数 `DOCU_GET`（SAP 标准文档读取，组 SDOC）。
/// 文档对象约定：
///   - OBJECT = 函数名
///   - ID = "FU"（Function Module 文档类）
///   - LANGU = lang
///
/// 并非所有函数都有文档；无文档时返回空 long_text（不报错）。
pub fn read_function_doc(
    meta: &crate::metadata::MetadataCache,
    conn: &RfcConnection,
    func_name: &str,
    lang: &str,
    short_text: &str,
) -> Result<FunctionDoc, RfcError> {
    let req = InvokeRequest {
        func_name: "DOCU_GET".to_string(),
        inputs: HashMap::from([
            (
                "OBJECT".to_string(),
                ScalarValue::Chars(func_name.to_uppercase()),
            ),
            ("ID".to_string(), ScalarValue::Chars("FU".to_string())),
            ("LANGU".to_string(), ScalarValue::Chars(lang.to_string())),
        ]),
        table_outputs: HashMap::from([("LINE".to_string(), text_lines_spec())]),
        ..Default::default()
    };

    match execute_collect_with(meta, conn, &req) {
        Ok(resp) => {
            let lines = resp.tables.get("LINE").cloned().unwrap_or_default();
            // TLINE 结构：TDFORMAT(2) + TDLINE(132)，拼接所有 TDLINE 成完整文档
            let long_text = lines
                .iter()
                .map(|row| {
                    row.get("TDLINE")
                        .map(|v| v.clone().into_chars())
                        .unwrap_or_default()
                })
                .collect::<Vec<_>>()
                .join("\n");
            Ok(FunctionDoc {
                name: func_name.to_string(),
                short_text: short_text.to_string(),
                long_text,
                warning: None,
            })
        }
        Err(e) => {
            // 文档读取失败不阻断——返回空文档 + 警告
            Ok(FunctionDoc {
                name: func_name.to_string(),
                short_text: short_text.to_string(),
                long_text: String::new(),
                warning: Some(format!(
                    "读取长文档失败（可能无文档或 DOCU_GET 不可用）: {}",
                    e.message
                )),
            })
        }
    }
}

/// DOCU_GET 输出 LINE 表（TLINE 结构）的字段规格
fn text_lines_spec() -> Vec<FieldSpec> {
    vec![
        FieldSpec {
            name: "TDFORMAT".to_string(),
            max_len: Some(2),
            auto: false,
        },
        FieldSpec {
            name: "TDLINE".to_string(),
            max_len: Some(132),
            auto: false,
        },
    ]
}

/// 读函数模块的 ABAP 源代码（内部调 `RPY_FUNCTIONMODULE_READ`，源码在 `SOURCE` 表）。
///
/// 注意：该 FM **只有窄表 SOURCE（CHAR72），没有 SOURCE_EXTENDED**——那是
/// `RPY_PROGRAM_READ` 的参数（实测接口：向本 FM 传 SOURCE_EXTENDED 会得到
/// RFC_INVALID_PARAMETER「field not found」）。因此源码行宽超 72 时 SAP 直接
/// 报 FL 180「Source wider than 72 char」，本函数原样返回错误，由调用方
/// （server 层）走 ADT 降级通道兜底——宽表方案对这个 FM 不存在。
/// 返回源码行列表（每行一个字符串）。
pub fn read_function_source(
    meta: &crate::metadata::MetadataCache,
    conn: &RfcConnection,
    func_name: &str,
) -> Result<Vec<String>, RfcError> {
    let req = InvokeRequest {
        func_name: "RPY_FUNCTIONMODULE_READ".to_string(),
        inputs: HashMap::from([(
            "FUNCTIONNAME".to_string(),
            ScalarValue::Chars(func_name.to_uppercase()),
        )]),
        table_outputs: HashMap::from([("SOURCE".to_string(), source_line_spec())]),
        ..Default::default()
    };
    let resp = execute_collect_with(meta, conn, &req)?;
    Ok(resp
        .tables
        .get("SOURCE")
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .map(|row| {
            row.get("LINE")
                .map(|v| v.clone().into_chars())
                .unwrap_or_default()
        })
        .collect())
}

// ========================================================================
// 函数接口实时读取（v0.15 契约新鲜通道）
// ========================================================================

/// FII（`FUNCTION_IMPORT_INTERFACE`）参数表的一行，Rust 化。
///
/// `direction` 由行所在表决定（IMPORT/EXPORT/CHANGING/TABLES）。
/// 与 SDK 描述符（`RfcGetFunctionDesc`，进程级缓存）不同，FII 在 SAP 端
/// 实时读函数接口——签名变更后立即反映，是契约面（接口端点 / 平坦调用 /
/// OpenAPI / MCP）的新鲜度来源。
#[derive(Debug, Clone)]
pub struct RawInterfaceParam {
    pub name: String,
    pub direction: &'static str,
    /// LIKE/结构引用：IMPORT/EXPORT/CHANGING 行是 `DBFIELD` 列，TABLES 行是
    /// `DBSTRUCT` 列（行类型不同，列名也不同——实测如此）。
    pub dbfield: String,
    /// `TYP` 列：TYPE 引用名（数据元素/结构/表类型）或 ABAP 内建字面量
    /// （I/F/D/T/STRING/...）。
    pub typ: String,
    pub optional: bool,
    pub default: String,
}

/// 参数短文本（FII `P_DOCU` 表：参数名 → STEXT，多为空——SE37 里没维护就空）。
pub type ParamDocs = HashMap<String, String>;

/// FII 输出表行字段规格。各表行类型不同，读不存在的字段每行会打 WARN 并得
/// 空串，因此每个表的字段清单必须与真实行类型精确对齐（实测接口）：
/// - IMPORT/CHANGING（含 ENHA_）：PARAMETER/DBFIELD/DEFAULT/OPTIONAL/TYP
/// - EXPORT（含 ENHA_）：PARAMETER/DBFIELD/TYP（无 OPTIONAL 列）
/// - TABLES（含 ENHA_）：PARAMETER/DBSTRUCT/OPTIONAL/TYP
/// - P_DOCU：PARAMETER/KIND/STEXT
fn fii_field_spec(shape: &'static str) -> Vec<FieldSpec> {
    let f = |name: &str| FieldSpec {
        name: name.to_string(),
        max_len: None,
        auto: false,
    };
    match shape {
        "import" => vec![
            f("PARAMETER"),
            f("DBFIELD"),
            f("DEFAULT"),
            f("OPTIONAL"),
            f("TYP"),
        ],
        "export" => vec![f("PARAMETER"), f("DBFIELD"), f("TYP")],
        "tables" => vec![f("PARAMETER"), f("DBSTRUCT"), f("OPTIONAL"), f("TYP")],
        _ => vec![f("PARAMETER"), f("KIND"), f("STEXT")], // docu
    }
}

/// 把 FII 响应里的一张表转成 RawInterfaceParam 列表（纯函数，单测锁定）。
/// `field_col`：DBFIELD（I/E/C 行）或 DBSTRUCT（TABLES 行）。
fn raw_rows(
    resp: &crate::api::InvokeResponse,
    table: &str,
    field_col: &str,
    direction: &'static str,
) -> Vec<RawInterfaceParam> {
    resp.tables
        .get(table)
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|row| {
            let s = |k: &str| {
                row.get(k)
                    .map(|v| v.clone().into_chars())
                    .unwrap_or_default()
                    .trim()
                    .to_string()
            };
            let name = s("PARAMETER");
            if name.is_empty() {
                return None;
            }
            Some(RawInterfaceParam {
                name,
                direction,
                dbfield: s(field_col),
                typ: s("TYP"),
                optional: s("OPTIONAL") == "X",
                default: s("DEFAULT"),
            })
        })
        .collect()
}

/// P_DOCU 表 → 参数短文本映射（仅取 KIND='P' 的参数行）。
fn raw_param_docs(resp: &crate::api::InvokeResponse) -> ParamDocs {
    resp.tables
        .get("P_DOCU")
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|row| {
            let s = |k: &str| {
                row.get(k)
                    .map(|v| v.clone().into_chars())
                    .unwrap_or_default()
                    .trim()
                    .to_string()
            };
            (s("KIND") == "P" && !s("PARAMETER").is_empty()).then(|| (s("PARAMETER"), s("STEXT")))
        })
        .collect()
}

/// 读函数模块的**实时接口**（参数名/方向/类型引用/可选/默认值/参数短文本）。
///
/// 内部调 `FUNCTION_IMPORT_INTERFACE`（SE37 接口读取器同款，remote-enabled）。
/// 选它而不是 `RPY_FUNCTIONMODULE_READ` 的原因：后者必读 SOURCE 表，源码行
/// 宽超 72 时整个调用被 FL 180 拒绝（宽源码在现代 ABAP 很常见），FII 不碰
/// 源码没有这个坑。增强参数（ENHA_*）一并读回，与 SDK 描述符视图对齐。
///
/// 函数不存在时返回 404 `FU_NOT_FOUND`（与 SDK 通道同语义）。
pub fn read_function_interface_rfc(
    meta: &crate::metadata::MetadataCache,
    conn: &RfcConnection,
    func_name: &str,
) -> Result<(Vec<RawInterfaceParam>, ParamDocs), RfcError> {
    let req = InvokeRequest {
        func_name: "FUNCTION_IMPORT_INTERFACE".to_string(),
        inputs: HashMap::from([
            (
                "FUNCNAME".to_string(),
                ScalarValue::Chars(func_name.to_uppercase()),
            ),
            // INACTIVE_VERSION 是非可选 CHAR1，传空格 = 读激活版本
            (
                "INACTIVE_VERSION".to_string(),
                ScalarValue::Chars(" ".to_string()),
            ),
            // 把增强参数并入 ENHA_* 表（不传时增强参数可能缺席）
            (
                "WITH_ENHANCEMENTS".to_string(),
                ScalarValue::Chars("X".to_string()),
            ),
        ]),
        table_outputs: HashMap::from([
            ("IMPORT_PARAMETER".to_string(), fii_field_spec("import")),
            ("EXPORT_PARAMETER".to_string(), fii_field_spec("export")),
            ("CHANGING_PARAMETER".to_string(), fii_field_spec("import")),
            ("TABLES_PARAMETER".to_string(), fii_field_spec("tables")),
            ("ENHA_IMP_PARAMETER".to_string(), fii_field_spec("import")),
            ("ENHA_EXP_PARAMETER".to_string(), fii_field_spec("export")),
            ("ENHA_CHA_PARAMETER".to_string(), fii_field_spec("import")),
            ("ENHA_TBL_PARAMETER".to_string(), fii_field_spec("tables")),
            ("P_DOCU".to_string(), fii_field_spec("docu")),
        ]),
        ..Default::default()
    };
    let resp = match execute_collect_with(meta, conn, &req) {
        Ok(r) => r,
        // FL 046 在 FII 的错误键是 FUNCTION_NOT_FOUND——归一成 SDK 通道的
        // FU_NOT_FOUND，让上游（降级逻辑/HTTP 层）只认一种「函数不存在」。
        Err(e) if e.key == "FUNCTION_NOT_FOUND" => {
            return Err(RfcError {
                key: "FU_NOT_FOUND".into(),
                status: 404,
                ..e
            });
        }
        Err(e) => return Err(e),
    };
    let mut out = Vec::new();
    out.extend(raw_rows(&resp, "IMPORT_PARAMETER", "DBFIELD", "IMPORT"));
    out.extend(raw_rows(&resp, "ENHA_IMP_PARAMETER", "DBFIELD", "IMPORT"));
    out.extend(raw_rows(&resp, "EXPORT_PARAMETER", "DBFIELD", "EXPORT"));
    out.extend(raw_rows(&resp, "ENHA_EXP_PARAMETER", "DBFIELD", "EXPORT"));
    out.extend(raw_rows(&resp, "CHANGING_PARAMETER", "DBFIELD", "CHANGING"));
    out.extend(raw_rows(&resp, "ENHA_CHA_PARAMETER", "DBFIELD", "CHANGING"));
    out.extend(raw_rows(&resp, "TABLES_PARAMETER", "DBSTRUCT", "TABLES"));
    out.extend(raw_rows(&resp, "ENHA_TBL_PARAMETER", "DBSTRUCT", "TABLES"));
    Ok((out, raw_param_docs(&resp)))
}

/// 读 ABAP 程序源代码（内部调 `RPY_PROGRAM_READ`，源码在 `SOURCE_EXTENDED` 表）。
/// 程序不存在时 SAP 返回错误（透传 → 404）；存在但无源码 → 空 Vec。
pub fn read_program_source(
    meta: &crate::metadata::MetadataCache,
    conn: &RfcConnection,
    prog_name: &str,
) -> Result<Vec<String>, RfcError> {
    let req = InvokeRequest {
        func_name: "RPY_PROGRAM_READ".to_string(),
        inputs: HashMap::from([
            (
                "PROGRAM_NAME".to_string(),
                ScalarValue::Chars(prog_name.to_uppercase()),
            ),
            // 保留源码原文大小写：默认读取会把源码大写化（pretty 视图），
            // 而 ADT 写路径读的是原文——两个视图不一致会让 replace 的
            // old_string 锚点永远匹配不上（实测踩坑）。口径必须与写路径一致。
            (
                "WITH_LOWERCASE".to_string(),
                ScalarValue::Chars("X".to_string()),
            ),
        ]),
        table_outputs: HashMap::from([("SOURCE_EXTENDED".to_string(), source_line_spec())]),
        ..Default::default()
    };
    let resp = execute_collect_with(meta, conn, &req)?;
    Ok(resp
        .tables
        .get("SOURCE_EXTENDED")
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .map(|row| {
            row.get("LINE")
                .map(|v| v.clone().into_chars())
                .unwrap_or_default()
        })
        .collect())
}

/// 源码行表字段规格（`LINE`: CHAR，源码一行）。
fn source_line_spec() -> Vec<FieldSpec> {
    vec![FieldSpec {
        name: "LINE".to_string(),
        max_len: Some(255),
        auto: false,
    }]
}

/// 判断 `RFC_READ_TABLE` 错误是否为老版本 SAP（如 Basis 752）缺少 `USE_ET_DATA_4_RETURN` / `ET_DATA` 参数。
fn is_missing_et_data_param(err: &RfcError) -> bool {
    err.key == "RFC_INVALID_PARAMETER"
        && (err.message.contains("USE_ET_DATA_4_RETURN") || err.message.contains("ET_DATA"))
}

/// 将 `RFC_READ_TABLE` 的单列输出（`ET_DATA.LINE` 或 `DATA.WA`）按分隔符拆成 `{字段名: 值}`。
///
/// `trim_trailing_spaces` 用于 `DATA.WA`（定长 CHAR(512) 会用 ASCII 空格右填充到 512 字符）；
/// 若分隔符本身是空格，则不做裁剪以免吃掉尾部空列。
fn parse_delimited_rows(
    resp: &crate::api::InvokeResponse,
    table_name: &str,
    field_name: &str,
    fields: &[String],
    delimiter: char,
    trim_trailing_spaces: bool,
) -> Vec<HashMap<String, String>> {
    resp.tables
        .get(table_name)
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .map(|row| {
            let line = row
                .get(field_name)
                .map(|v| v.clone().into_chars())
                .unwrap_or_default();
            let line = if trim_trailing_spaces && delimiter != ' ' {
                line.trim_end_matches(' ')
            } else {
                line.as_str()
            };
            let values: Vec<&str> = line.split(delimiter).collect();
            let mut m = HashMap::new();
            for (i, f) in fields.iter().enumerate() {
                m.insert(
                    f.clone(),
                    values.get(i).map(|s| s.to_string()).unwrap_or_default(),
                );
            }
            m
        })
        .collect()
}

/// 读 SAP 透明表数据（内部调 `RFC_READ_TABLE`，优先用 `ET_DATA` 避免 512 截断；
/// 若目标系统为老版本（如 Basis 752，缺少 `USE_ET_DATA_4_RETURN`），自动回退到传统 `DATA.WA`）。
///
/// - `table`: 表名（如 `T000`、`USR01`）
/// - `fields`: 要查的字段名（**必须非空**，决定返回列顺序 + 字段名映射）
/// - `where_clauses`: WHERE 条件（ABAP Open SQL 片段，每段一行；空 = 无过滤）
/// - `rowcount`: 最多返回行数（防全表）
/// - `delimiter`: 字段分隔符（解析 `ET_DATA.LINE` / `DATA.WA` 用；建议罕见字符如 `\u0001` 避免值冲突）
///
/// 返回行列表，每行是 `{字段名: 值}`（按 `fields` 顺序对齐）。
///
/// > 安全：`where_clauses` 是 ABAP SQL 片段，调用方可传任意 WHERE——
/// > 读权限边界靠 SAP 侧（账号 `S_TABU_DIS` 表权限，见 `docs/SAP_PERMISSIONS.md`）。
pub fn read_table(
    meta: &crate::metadata::MetadataCache,
    conn: &RfcConnection,
    table: &str,
    fields: &[String],
    where_clauses: &[String],
    rowcount: u32,
    delimiter: char,
) -> Result<Vec<HashMap<String, String>>, RfcError> {
    // 调用前预检（SAP Note 382318：新版 RFC_READ_TABLE 走 Open SQL strict mode，
    // 字面量类型错误/子查询在对端直接 dump——SAPSQL_PARSE_ERROR @ SAPLSDTX，
    // 888q 实证）。字段清单走元数据缓存（每表首次 DDIC 拉取后常驻），拉不到
    // 就退化为结构检查（引号配平 + 子查询），不因预检堵死读取。
    let field_types: Option<std::collections::HashMap<String, i32>> =
        meta.get_type_fields(conn, table).ok().map(|fs| {
            fs.into_iter()
                .map(|f| (f.name.to_uppercase(), f.type_))
                .collect()
        });
    if let Err(e) = validate_where_for_rfc(table, field_types.as_ref(), where_clauses) {
        tracing::warn!(
            table = %table,
            where_clauses = ?where_clauses,
            err = %e.message,
            "WHERE 预检拦截，SAP 侧 dump 已避免"
        );
        return Err(e);
    }
    // 参数留档：RFC_READ_TABLE 的动态 WHERE（OPTIONS）非法时对端直接 dump
    // （SAPSQL_PARSE_ERROR @ SAPLSDTX「parsing a dynamic entry」，888q 实证），
    // 失败时把完整参数写进日志，才能跟 ST22 对时定位是哪次调用炸的
    match read_table_inner(
        meta,
        conn,
        table,
        fields,
        where_clauses,
        rowcount,
        delimiter,
    ) {
        Ok(v) => Ok(v),
        Err(e) => {
            tracing::warn!(
                table = %table,
                fields = ?fields,
                where_clauses = ?where_clauses,
                rowcount = rowcount,
                err_key = %e.key,
                err = %e.message,
                "RFC_READ_TABLE 失败，查表参数留档（与 ST22 dump 对时用）"
            );
            Err(e)
        }
    }
}

fn read_table_inner(
    meta: &crate::metadata::MetadataCache,
    conn: &RfcConnection,
    table: &str,
    fields: &[String],
    where_clauses: &[String],
    rowcount: u32,
    delimiter: char,
) -> Result<Vec<HashMap<String, String>>, RfcError> {
    let base_inputs = HashMap::from([
        (
            "QUERY_TABLE".to_string(),
            ScalarValue::Chars(table.to_uppercase()),
        ),
        (
            "DELIMITER".to_string(),
            ScalarValue::Chars(delimiter.to_string()),
        ),
        ("ROWCOUNT".to_string(), ScalarValue::Int(rowcount as i32)),
    ]);
    let mut table_inputs = HashMap::new();
    // FIELDS：字段过滤（每行 FIELDNAME）
    table_inputs.insert(
        "FIELDS".to_string(),
        fields
            .iter()
            .map(|f| {
                HashMap::from([(
                    "FIELDNAME".to_string(),
                    ScalarValue::Chars(f.to_uppercase()),
                )])
            })
            .collect::<Vec<_>>(),
    );
    // OPTIONS：WHERE 条件（每行 TEXT）
    if !where_clauses.is_empty() {
        table_inputs.insert(
            "OPTIONS".to_string(),
            where_clauses
                .iter()
                .map(|w| HashMap::from([("TEXT".to_string(), ScalarValue::Chars(w.clone()))]))
                .collect::<Vec<_>>(),
        );
    }

    let call_legacy = |inputs: HashMap<String, ScalarValue>,
                       table_inputs: HashMap<String, Vec<HashMap<String, ScalarValue>>>|
     -> Result<Vec<HashMap<String, String>>, RfcError> {
        let legacy_req = InvokeRequest {
            func_name: "RFC_READ_TABLE".to_string(),
            inputs,
            table_inputs,
            table_outputs: HashMap::from([(
                "DATA".to_string(),
                vec![FieldSpec {
                    name: "WA".to_string(),
                    max_len: Some(512),
                    auto: false,
                }],
            )]),
            ..Default::default()
        };
        let resp = execute_collect_with(meta, conn, &legacy_req)?;
        Ok(parse_delimited_rows(
            &resp, "DATA", "WA", fields, delimiter, true,
        ))
    };

    // 已知该系统不支持 ET_DATA 时直接走传统 DATA.WA，省去一次无效校验
    if meta.et_data_support() == Some(false) {
        return call_legacy(base_inputs, table_inputs);
    }

    // 优先用 ET_DATA（STRING，无 512 截断）
    let mut et_inputs = base_inputs.clone();
    et_inputs.insert(
        "USE_ET_DATA_4_RETURN".to_string(),
        ScalarValue::Chars("X".to_string()),
    );
    let et_req = InvokeRequest {
        func_name: "RFC_READ_TABLE".to_string(),
        inputs: et_inputs,
        table_inputs: table_inputs.clone(),
        table_outputs: HashMap::from([(
            "ET_DATA".to_string(),
            vec![FieldSpec {
                name: "LINE".to_string(),
                max_len: Some(1000),
                auto: false,
            }],
        )]),
        ..Default::default()
    };
    match execute_collect_with(meta, conn, &et_req) {
        Ok(resp) => {
            meta.set_et_data_support(true);
            Ok(parse_delimited_rows(
                &resp, "ET_DATA", "LINE", fields, delimiter, false,
            ))
        }
        Err(ref e) if is_missing_et_data_param(e) => {
            meta.set_et_data_support(false);
            tracing::debug!(
                table = %table,
                "RFC_READ_TABLE 缺少 USE_ET_DATA_4_RETURN/ET_DATA，已缓存并回退到传统 DATA.WA"
            );
            call_legacy(base_inputs, table_inputs)
        }
        Err(e) => Err(e),
    }
}

// ========================================================================
// WHERE 预检：RFC_READ_TABLE 专属（调用前拦截 strict-mode 必炸片段）
// ========================================================================

/// RFC_READ_TABLE 数值类 RFCTYPE（字面量可不带引号的列类型）：
/// BCD/FLOAT/INT/INT2/INT1/INT8（值见 ffi::rfctype）
const RFC_TYPES_NUMERIC: &[i32] = &[2, 7, 8, 9, 10, 31];

/// WHERE 分词：单引号字面量整体成词（`''` 是字面量内的转义单引号），
/// 括号独立成词，空白分隔。返回 None = 存在未闭合的单引号。
fn tokenize_where(fragment: &str) -> Option<Vec<String>> {
    let mut toks: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut chars = fragment.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                if !cur.is_empty() {
                    toks.push(std::mem::take(&mut cur));
                }
                let mut lit = String::from("'");
                loop {
                    match chars.next() {
                        Some('\'') => {
                            if chars.peek() == Some(&'\'') {
                                lit.push('\'');
                                chars.next();
                                lit.push('\'');
                            } else {
                                lit.push('\'');
                                break;
                            }
                        }
                        Some(ch) => lit.push(ch),
                        None => return None, // 未闭合
                    }
                }
                toks.push(lit);
            }
            '(' | ')' => {
                if !cur.is_empty() {
                    toks.push(std::mem::take(&mut cur));
                }
                toks.push(c.to_string());
            }
            c if c.is_whitespace() => {
                if !cur.is_empty() {
                    toks.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        toks.push(cur);
    }
    Some(toks)
}

fn where_precheck_err(detail: String) -> RfcError {
    RfcError {
        code: -1,
        status: 400,
        message: format!(
            "WHERE 预检未过，调用未发出（RFC_READ_TABLE 走 Open SQL strict mode，\
             这类片段对端必 dump：SAPSQL_PARSE_ERROR，见 SAP Note 382318）：{detail}"
        ),
        key: "WHERE_STRICT_MODE".into(),
    }
}

fn is_quoted(tok: &str) -> bool {
    tok.starts_with('\'')
}

/// 裸标识符（可能是列名）：字母/下划线/斜杠开头（SAP 命名空间带 `/`）
fn is_identifier(tok: &str) -> bool {
    !is_quoted(tok)
        && tok
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_' || c == '/')
}

/// 裸数字字面量（可带符号/小数点）
fn is_numeric_literal(tok: &str) -> bool {
    !is_quoted(tok)
        && !tok.is_empty()
        && tok
            .strip_prefix(['-', '+'])
            .unwrap_or(tok)
            .chars()
            .all(|c| c.is_ascii_digit())
}

/// 比较运算符（符号与 ABAP 词形都认；IN 的操作数是括号列表）
fn is_cmp_op(tok: &str) -> bool {
    matches!(
        tok.to_ascii_uppercase().as_str(),
        "=" | "EQ"
            | "<>"
            | "NE"
            | "!="
            | ">"
            | "GT"
            | "<"
            | "LT"
            | ">="
            | "GE"
            | "<="
            | "LE"
            | "LIKE"
            | "IN"
    )
}

/// 校验一个裸操作数（IN 列表项或普通操作数）：
/// - 字母类裸 token：不在字段清单里 → 疑似被 shell 吃掉引号的字面量（有清单才判，
///   无清单不敢误杀列对列比较）
/// - 数字类裸 token：按左近列的 RFCTYPE 判——非数值列的数字必须带引号
///   （`DATUM = 20261210` 即 888q 实证的 dump 形态）
fn check_bare_operand(
    operand: &str,
    column: Option<&str>,
    field_types: Option<&std::collections::HashMap<String, i32>>,
    fragment_for_msg: &str,
) -> Result<(), RfcError> {
    if is_quoted(operand) {
        return Ok(());
    }
    if is_numeric_literal(operand) {
        if let (Some(fields), Some(col)) = (field_types, column) {
            let quoted_needed = fields
                .get(col)
                .map(|t| !RFC_TYPES_NUMERIC.contains(t))
                .unwrap_or(false);
            if quoted_needed {
                return Err(where_precheck_err(format!(
                    "`{fragment_for_msg}` 里 `{operand}`：列 {col} 不是数值列，\
                     字面量必须带单引号（如 {col} = '{operand}'）"
                )));
            }
        }
        return Ok(());
    }
    // 字母类裸 token：只判“长得像标识符/字面量”的（跳过逗号等标点——
    // 列表分隔符不是操作数）
    if is_identifier(operand) {
        if let Some(fields) = field_types {
            let up = operand.to_uppercase();
            if !fields.contains_key(&up) {
                return Err(where_precheck_err(format!(
                    "`{fragment_for_msg}` 里裸 token `{operand}` 不是目标表的字段——\
                     像是被 shell 吃掉引号的字面量。修复：{operand} → '{operand}'\
                     （curl -d 外层用双引号包 JSON，或按 shell 规则转义单引号）"
                )));
            }
        }
    }
    Ok(())
}

/// [`read_table`] 的调用前 WHERE 预检。纯函数，单测锁定。
///
/// 拦截 strict mode 下必炸（对端 dump）的形态：
/// - 未闭合的单引号（跨行拼接后整体判定——长条件被 [`where_lines`] 切块，
///   引号可能跨块，逐片段判会误杀）
/// - 子查询（Note 382318 注入检查：不允许，激活访问规则后强制）
/// - 运算符后缺操作数
/// - 裸字面量（按字段类型精确判定；无字段清单时退化为只做结构检查）
pub fn validate_where_for_rfc(
    _table: &str,
    field_types: Option<&std::collections::HashMap<String, i32>>,
    where_clauses: &[String],
) -> Result<(), RfcError> {
    let joined = where_clauses
        .iter()
        .filter(|w| !w.trim().is_empty())
        .cloned()
        .collect::<Vec<_>>()
        .join(" ");
    if joined.is_empty() {
        return Ok(());
    }
    let Some(toks) = tokenize_where(&joined) else {
        return Err(where_precheck_err(
            "WHERE 存在未闭合的单引号（字面量被截断）".into(),
        ));
    };
    if toks.iter().any(|t| t.eq_ignore_ascii_case("SELECT")) {
        return Err(where_precheck_err(
            "WHERE 里不允许子查询（RFC_READ_TABLE 注入检查，SAP Note 382318）".into(),
        ));
    }
    let mut i = 0;
    while i < toks.len() {
        if !is_cmp_op(&toks[i]) {
            i += 1;
            continue;
        }
        // 列名 = 运算符左侧最近的标识符（跳过 NOT 等关键字）
        let column = toks[..i]
            .iter()
            .rev()
            .find(|t| is_identifier(t))
            .map(|s| s.to_uppercase());
        let frag = joined.as_str();
        // IN (...)：括号内逐项检查
        if toks.get(i + 1).map(|t| t == "(").unwrap_or(false) {
            let mut j = i + 2;
            while j < toks.len() && toks[j] != ")" {
                check_bare_operand(&toks[j], column.as_deref(), field_types, frag)?;
                j += 1;
            }
            i = j + 1;
            continue;
        }
        let Some(operand) = toks.get(i + 1) else {
            return Err(where_precheck_err(format!(
                "`{frag}`：运算符 `{}` 后缺少操作数",
                toks[i]
            )));
        };
        check_bare_operand(operand, column.as_deref(), field_types, frag)?;
        i += 2;
    }
    Ok(())
}

// ========================================================================
// 包导出/对象元数据的底层读取（TADIR/TDEVC/ENLFDIR/REPOSRC/DD02L）
// ========================================================================
// 全部为 [`read_table`] 的薄封装：WHERE 统一过 [`where_lines`]（RFC_READ_TABLE
// 的 OPTIONS.TEXT 每行上限 72 字符，超长自动切块——长对象名实测补上这条纪律）、
// 固定字段清单、结构化返回。供 export.rs（包导出）与 server.rs（对象 meta 动词）共用。

/// SQL 字面量转义：单引号翻倍（ABAP 字面量）。调用方值只允许出现在引号内。
fn quote_sql(v: &str) -> String {
    v.replace('\'', "''")
}

/// WHERE 单句 → OPTIONS 行序列。RFC_READ_TABLE 的 TEXT 每行上限 72 字符，
/// 超长句被 SAP 拒（OPTION_NOT_VALID「The input text for…」——长对象名实测，
/// CLAS 21 字符名 + 标准前缀即 74 字符爆线）。SDK 会把每行右填充到 72、SAP
/// 端按行**原样拼接**，因此除末行外每片必须恰好 72 字符（中途切块实测命中；
/// 末行的尾填充落在整个条件末尾，无害）。
pub(crate) fn where_lines(clause: &str) -> Vec<String> {
    let bytes = clause.as_bytes();
    let mut out = Vec::new();
    let mut at = 0usize;
    while bytes.len() - at > 72 {
        // 对象名/字段名均为 ASCII；按字节切，遇多字节边界则回退到字符边界
        let mut end = at + 72;
        while end > at && !clause.is_char_boundary(end) {
            end -= 1;
        }
        out.push(clause[at..end].to_string());
        at = end;
    }
    out.push(clause[at..].to_string());
    out
}

/// R3TR 对象目录行（TADIR）。
#[derive(Debug, Clone, Default)]
pub struct TadirEntry {
    /// R3TR 对象类型（PROG/CLAS/FUGR/TABL/...）
    pub object: String,
    pub obj_name: String,
    /// 实际所在包（导入"原地更新"的 real_package 透明化用）
    pub devclass: String,
    /// 创建者（TADIR 无"最后修改者"——那在 REPOSRC 等 per-type 表里）
    pub author: String,
    /// 创建日期（yyyyMMdd 原样）
    pub created_on: String,
}

/// 读一个包的 R3TR 对象清单（LIMU 子对象不在此列——func 成员走 ENLFDIR）。
pub fn read_tadir_rows(
    meta: &crate::metadata::MetadataCache,
    conn: &RfcConnection,
    devclass: &str,
) -> Result<Vec<TadirEntry>, RfcError> {
    let fields: Vec<String> = ["OBJECT", "OBJ_NAME", "DEVCLASS", "AUTHOR", "CREATED_ON"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let where_clauses = where_lines(&format!(
        "PGMID = 'R3TR' AND DEVCLASS = '{}'",
        quote_sql(devclass)
    ));
    Ok(map_tadir_rows(read_table(
        meta,
        conn,
        "TADIR",
        &fields,
        &where_clauses,
        10000,
        '\u{1}',
    )?))
}

/// 按目录键读单条 TADIR（对象元数据动词的 author 兜底）。
pub fn read_tadir_one(
    meta: &crate::metadata::MetadataCache,
    conn: &RfcConnection,
    object: &str,
    obj_name: &str,
) -> Result<Option<TadirEntry>, RfcError> {
    let fields: Vec<String> = ["OBJECT", "OBJ_NAME", "DEVCLASS", "AUTHOR", "CREATED_ON"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let where_clauses = where_lines(&format!(
        "PGMID = 'R3TR' AND OBJECT = '{}' AND OBJ_NAME = '{}'",
        quote_sql(object),
        quote_sql(obj_name)
    ));
    let rows = read_table(meta, conn, "TADIR", &fields, &where_clauses, 1, '\u{1}')?;
    Ok(map_tadir_rows(rows).into_iter().next())
}

/// TADIR 行 map → [`TadirEntry`]。
fn map_tadir_rows(rows: Vec<HashMap<String, String>>) -> Vec<TadirEntry> {
    rows.into_iter()
        .map(|r| TadirEntry {
            object: r.get("OBJECT").cloned().unwrap_or_default(),
            obj_name: r.get("OBJ_NAME").cloned().unwrap_or_default(),
            devclass: r.get("DEVCLASS").cloned().unwrap_or_default(),
            author: r.get("AUTHOR").cloned().unwrap_or_default(),
            created_on: r.get("CREATED_ON").cloned().unwrap_or_default(),
        })
        .collect()
}

/// 子包行（TDEVC.PARENTCL 一跳；BFS 递归由调用方做）。
#[derive(Debug, Clone, Default)]
pub struct DevcChild {
    pub devclass: String,
    /// 包描述（package.devc.xml 的 CTEXT）
    pub ctext: String,
}

/// 读一跳子包清单（TDEVC WHERE PARENTCL = 'X'）。
pub fn read_tdevc_children(
    meta: &crate::metadata::MetadataCache,
    conn: &RfcConnection,
    parent: &str,
) -> Result<Vec<DevcChild>, RfcError> {
    let fields: Vec<String> = ["DEVCLASS", "CTEXT"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let where_clauses = vec![format!("PARENTCL = '{}'", quote_sql(parent))];
    Ok(map_devc_rows(read_table(
        meta,
        conn,
        "TDEVC",
        &fields,
        &where_clauses,
        10000,
        '\u{1}',
    )?))
}

/// 读包自身行（TDEVC WHERE DEVCLASS = 'X'；None = TDEVC 无此包记录）。
pub fn read_tdevc_row(
    meta: &crate::metadata::MetadataCache,
    conn: &RfcConnection,
    devclass: &str,
) -> Result<Option<DevcChild>, RfcError> {
    let fields: Vec<String> = ["DEVCLASS", "CTEXT"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let where_clauses = where_lines(&format!("DEVCLASS = '{}'", quote_sql(devclass)));
    Ok(map_devc_rows(read_table(
        meta,
        conn,
        "TDEVC",
        &fields,
        &where_clauses,
        1,
        '\u{1}',
    )?)
    .into_iter()
    .next())
}

/// TDEVC 行 map → [`DevcChild`]。
fn map_devc_rows(rows: Vec<HashMap<String, String>>) -> Vec<DevcChild> {
    rows.into_iter()
        .map(|r| DevcChild {
            devclass: r.get("DEVCLASS").cloned().unwrap_or_default(),
            ctext: r.get("CTEXT").cloned().unwrap_or_default(),
        })
        .collect()
}

/// 函数组的 include 清单（含 TOP/UXX/U00-99/自定义组 include）。
///
/// ⚠️ 本来这里该查 ENLFDIR（abapGit 直 SELECT 的同款路径），但 **ENLFDIR/
/// TFDIR 是表池表，RFC_READ_TABLE 拒读**（AD 718 TABLE_WITHOUT_DATA，A4H 816
/// 真机实证）——RFC 侧改走环境服务 `REPOSITORY_ENVIRONMENT_SET_RFC`：以
/// OBJ_TYPE=FUGR 查组，其 ENVIRONMENT 的 INCL 行就是组内全部 include
/// （真机验证：STFC → LSTFCTOP/LSTFCU01-09/LSTFCF02/LSTFCT99...）。
/// 代价：环境服务给的是 include 名而非 FM 名（FM↔include 映射同样在
/// ENLFDIR 里）——导出文件按 include 命名，见 export.rs。
pub fn read_group_includes(
    meta: &crate::metadata::MetadataCache,
    conn: &RfcConnection,
    group: &str,
) -> Result<Vec<String>, RfcError> {
    let g = group.trim().to_uppercase();
    let req = InvokeRequest {
        func_name: "REPOSITORY_ENVIRONMENT_SET_RFC".to_string(),
        inputs: HashMap::from([
            ("OBJECT_NAME".to_string(), ScalarValue::Chars(g.to_string())),
            (
                "OBJ_TYPE".to_string(),
                ScalarValue::Chars("FUGR".to_string()),
            ),
        ]),
        // 不过滤 ENVIRONMENT_TYPES（过滤键无 INCL）：全量取回客户端筛
        table_outputs: HashMap::from([(
            "ENVIRONMENT".to_string(),
            vec![
                crate::api::FieldSpec {
                    name: "TYPE".to_string(),
                    max_len: Some(15),
                    auto: false,
                },
                crate::api::FieldSpec {
                    name: "OBJECT".to_string(),
                    max_len: Some(180),
                    auto: false,
                },
            ],
        )]),
        ..Default::default()
    };
    let resp = execute_collect_with(meta, conn, &req)?;
    let prefix = format!("L{}", g);
    // 行值是 ScalarValue：取 Chars 文本（与 read_where_used 同款小工具）
    fn sv(v: Option<&crate::api::ScalarValue>) -> String {
        match v {
            Some(crate::api::ScalarValue::Chars(s)) => s.clone(),
            _ => String::new(),
        }
    }
    Ok(resp
        .tables
        .get("ENVIRONMENT")
        .map(|rows| {
            rows.iter()
                .filter(|r| sv(r.get("TYPE")) == "INCL" && sv(r.get("OBJECT")).starts_with(&prefix))
                .map(|r| sv(r.get("OBJECT")))
                .filter(|o| !o.trim().is_empty())
                .collect()
        })
        .unwrap_or_default())
}
// 注：func 的活跃判据不走 RS_FUNCTION_ACTIVE_CHECK——它虽存在但**非
// remote-enabled**（A4H 真机 CALL_FUNCTION_NOT_REMOTE 实证）；最终统一走
// ADT base 资源的 adtcore:version 属性（objects::read_adt_object_state）。

/// REPOSRC 活跃版本行（SUBC 分类 + 最后修改者 UNAM/UDAT）。
#[derive(Debug, Clone, Default)]
pub struct ReposrcInfo {
    /// 程序类型（1=可执行，I=INCLUDE，F=函数组，K=类池，...）
    pub subc: String,
    pub unam: String,
    /// yyyyMMdd 原样
    pub udat: String,
}

/// 读单个程序的活跃版本（R3STATE='A'）；无活跃版本 → None。
pub fn read_reposrc_active(
    meta: &crate::metadata::MetadataCache,
    conn: &RfcConnection,
    progname: &str,
) -> Result<Option<ReposrcInfo>, RfcError> {
    let fields: Vec<String> = ["SUBC", "UNAM", "UDAT"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let where_clauses = vec![format!(
        "PROGNAME = '{}' AND R3STATE = 'A'",
        quote_sql(progname)
    )];
    let rows = read_table(meta, conn, "REPOSRC", &fields, &where_clauses, 1, '\u{1}')?;
    Ok(rows.into_iter().next().map(|r| ReposrcInfo {
        subc: r.get("SUBC").cloned().unwrap_or_default(),
        unam: r.get("UNAM").cloned().unwrap_or_default(),
        udat: r.get("UDAT").cloned().unwrap_or_default(),
    }))
}

/// 未激活版本是否存在（R3STATE='I' 有行）——对象 meta 的 `active` 判据。
pub fn read_reposrc_inactive_exists(
    meta: &crate::metadata::MetadataCache,
    conn: &RfcConnection,
    progname: &str,
) -> Result<bool, RfcError> {
    let fields: Vec<String> = ["PROGNAME"].iter().map(|s| s.to_string()).collect();
    let where_clauses = vec![format!(
        "PROGNAME = '{}' AND R3STATE = 'I'",
        quote_sql(progname)
    )];
    let rows = read_table(meta, conn, "REPOSRC", &fields, &where_clauses, 1, '\u{1}')?;
    Ok(!rows.is_empty())
}

/// DD02L 表类别（TRANSP=透明表 / INTAB=结构 / VIEW=投影）；缺失 → None。
pub fn read_dd02l_tabclass(
    meta: &crate::metadata::MetadataCache,
    conn: &RfcConnection,
    tabname: &str,
) -> Result<Option<String>, RfcError> {
    let fields: Vec<String> = ["TABCLASS"].iter().map(|s| s.to_string()).collect();
    let where_clauses = vec![format!("TABNAME = '{}'", quote_sql(tabname))];
    let rows = read_table(meta, conn, "DD02L", &fields, &where_clauses, 1, '\u{1}')?;
    Ok(rows
        .into_iter()
        .next()
        .map(|r| r.get("TABCLASS").cloned().unwrap_or_default())
        .filter(|v| !v.is_empty()))
}

// ========================================================================
// 依赖签名前言（prologue）：扫 CALL FUNCTION → 内联被调函数的紧凑接口
// ========================================================================

/// prologue 构建结果。
#[derive(serde::Serialize)]
pub struct PrologueSummary {
    /// 成功取到接口的
    pub resolved: usize,
    /// 读取失败的（文本中保留占位行，缺口可见而非静默丢弃）
    pub failed: usize,
    /// ABAP 注释风格的签名块，可直接粘贴到源码上方
    pub text: String,
}

/// where-used 单条使用关系（CROSS 索引行 / REPOSITORY_ENVIRONMENT_SET_RFC
/// 的 ENVIRONMENT 行——两通道共型）。
#[derive(Debug, Clone, Serialize, Default)]
pub struct WhereUsedEntry {
    /// 使用者类型（PROG / FUGR / FUNC / CLAS / ...）
    #[serde(rename = "type")]
    pub usage_type: String,
    /// 使用者对象名
    pub object: String,
    /// 使用者的宿主对象（如函数组主程序 / 调用方 include）
    pub enclosing_object: String,
    /// 开发包
    pub devclass: String,
    /// 调用类型（如 PERFORM / CALL FUNCTION / 3 = 动态调用等，语义依 SAP 版本）
    pub call_type: String,
    /// CROSS 通道附加：索引刷新者（rfc_environment 通道为空，不出现键）
    #[serde(skip_serializing_if = "String::is_empty")]
    pub index_user: String,
    /// CROSS 通道附加：索引刷新日期 yyyyMMdd（rfc_environment 通道为空）
    #[serde(skip_serializing_if = "String::is_empty")]
    pub index_date: String,
}

/// 查询函数模块被谁使用（where-used list）。
///
/// 基于 `REPOSITORY_ENVIRONMENT_SET_RFC`（经典环境引擎的 RFC 化变体；
/// `RS_EU_CROSSREF` 在 ABAP Cloud Trial 等精简系统上不存在）。结果依赖
/// SAP 端使用索引（WBCROSSGT）——索引未建立的系统（如试用版）会返回空，
/// 由调用方负责向用户解释（响应附 note）。
///
/// OBJ_TYPE 的正确取值（'FUNC' vs 'FF'）在不同版本存在分歧：先按 'FUNC'
/// 查，空结果再按 'FF' 兜底一次（有索引的系统第一次即命中，代价为零）。
pub fn read_where_used(
    meta: &crate::metadata::MetadataCache,
    conn: &RfcConnection,
    func_name: &str,
    max_results: usize,
) -> Result<Vec<WhereUsedEntry>, RfcError> {
    fn query(
        meta: &crate::metadata::MetadataCache,
        conn: &RfcConnection,
        name: &str,
        obj_type: &str,
        max: usize,
    ) -> Result<Vec<WhereUsedEntry>, RfcError> {
        let req = InvokeRequest {
            func_name: "REPOSITORY_ENVIRONMENT_SET_RFC".to_string(),
            inputs: HashMap::from([
                (
                    "OBJECT_NAME".to_string(),
                    ScalarValue::Chars(name.to_uppercase()),
                ),
                (
                    "OBJ_TYPE".to_string(),
                    ScalarValue::Chars(obj_type.to_string()),
                ),
            ]),
            // 只关心「谁在用」：程序与函数组（类在环境引擎里也归 PROG）
            struct_inputs: HashMap::from([(
                "ENVIRONMENT_TYPES".to_string(),
                HashMap::from([
                    ("PROG".to_string(), ScalarValue::Chars("X".to_string())),
                    ("FUGR".to_string(), ScalarValue::Chars("X".to_string())),
                ]),
            )]),
            table_outputs: HashMap::from([(
                "ENVIRONMENT".to_string(),
                vec![
                    crate::api::FieldSpec {
                        name: "TYPE".to_string(),
                        max_len: Some(15),
                        auto: false,
                    },
                    crate::api::FieldSpec {
                        name: "OBJECT".to_string(),
                        max_len: Some(180),
                        auto: false,
                    },
                    crate::api::FieldSpec {
                        name: "ENCL_OBJ".to_string(),
                        max_len: Some(40),
                        auto: false,
                    },
                    crate::api::FieldSpec {
                        name: "DEVCLASS".to_string(),
                        max_len: Some(30),
                        auto: false,
                    },
                    crate::api::FieldSpec {
                        name: "CALL_TYPE".to_string(),
                        max_len: Some(15),
                        auto: false,
                    },
                ],
            )]),
            ..Default::default()
        };
        let resp = crate::invoke_engine::execute_collect_with(meta, conn, &req)?;
        let rows = resp.tables.get("ENVIRONMENT").cloned().unwrap_or_default();
        Ok(rows
            .into_iter()
            .take(max)
            .map(|row| {
                fn sv(v: Option<&crate::api::ScalarValue>) -> String {
                    match v {
                        Some(crate::api::ScalarValue::Chars(s)) => s.clone(),
                        _ => String::new(),
                    }
                }
                WhereUsedEntry {
                    usage_type: sv(row.get("TYPE")),
                    object: sv(row.get("OBJECT")),
                    enclosing_object: sv(row.get("ENCL_OBJ")),
                    devclass: sv(row.get("DEVCLASS")),
                    call_type: sv(row.get("CALL_TYPE")),
                    // RFC 环境引擎通道不带索引刷新者信息
                    index_user: String::new(),
                    index_date: String::new(),
                }
            })
            .collect())
    }

    let out = query(meta, conn, func_name, "FUNC", max_results)?;
    if !out.is_empty() {
        return Ok(out);
    }
    query(meta, conn, func_name, "FF", max_results)
}

/// 查询函数模块的 where-used（主通道，v1.0.x）：读经典 **CROSS 使用索引**。
///
/// 真机复盘（2026-12-25，5 系统）：`REPOSITORY_ENVIRONMENT_SET_RFC` 是**出向**
/// 环境引擎（"对象用了谁"——MARA 返回它的数据元素），回答不了入向"谁用了
/// 它"，FUNC 目标在全部 5 系统上都返回 0；ADT usageReferences 只在 ABAP
/// Platform 816 一类新系统可用（企业系统 404）；RS_EU_CROSSREF 是 SE37
/// 对话框引擎，no-dialog RFC 模式下不可靠。真正的 where-used 数据在 **CROSS
/// 表**（TYPE='F'，INCLUDE=调用方 include，UNAME/UDATE=索引刷新者）——SE37
/// where-used 的数据源之一，企业系统常年维护，对 remote 与否无要求。
/// CROSS 是池化表（RFC_READ_TABLE 拒读），走 ADT 数据预览通道读。
///
/// 失败即上抛：调用方（HTTP handler / MCP）自行决定是否回退到
/// [`read_where_used`]（rfc_environment 通道）。
pub(crate) async fn read_where_used_cross(
    adt: &crate::adt::AdtEndpoint,
    func_name: &str,
    max_results: usize,
) -> Result<Vec<WhereUsedEntry>, RfcError> {
    let upper = func_name.trim().to_uppercase();
    let sql = format!(
        "select type, name, include, uname, udate from cross where type = 'F' and name = '{}'",
        crate::explore::sql_quote_lit(&upper)
    );
    let rows = crate::explore::internal_osql_rows(adt, &sql, max_results.max(1)).await?;
    Ok(rows
        .iter()
        .map(|m| {
            let inc = str_field(m, "INCLUDE");
            let (usage_type, object) = classify_user_include(&inc);
            WhereUsedEntry {
                usage_type,
                object,
                enclosing_object: inc,
                devclass: String::new(),
                call_type: String::new(),
                index_user: str_field(m, "UNAME"),
                index_date: str_field(m, "UDATE"),
            }
        })
        .collect())
}

/// 行映射取字符串列（trim；缺失列为空串）。
fn str_field(m: &serde_json::Map<String, serde_json::Value>, key: &str) -> String {
    m.get(key)
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string()
}

/// 从调用方 include 名推断使用者（best-effort，纯函数可测）。
///
/// 实测形态（ed1/a4h 真数据）：
/// - `ZSD011` → (PROG, ZSD011)——普通报表；
/// - `CL_CMD_QLTY_OVP_PROD_DPC======CM007` → (CLAS, CL_CMD_QLTY_OVP_PROD_DPC)
///   ——类方法 include，`======` 是 SAP 类 include 分隔符；
/// - `SAPLSUSR` → (FUGR, SUSR)——函数组主程序；
/// - `LCOM_CATEGORY_APIF10` → (FUGR, COM_CATEGORY_API)——组成员 include，
///   剥掉前导 L 与 3 字符尾缀（F01..F99/U01..U99/I01..I99/D01..D99/TOP）。
pub(crate) fn classify_user_include(include: &str) -> (String, String) {
    let u = include.trim().to_uppercase();
    if u.is_empty() {
        return ("PROG".into(), String::new());
    }
    // 类 include：`=`填充 + 2 字母码尾（CL_xxx======CM007；长名截断为
    // 最短 3 个 `=`：CL_HRPIQNL...===CM001）——按 `≡≡` 切分兼容两形
    if let Some(pos) = u.find("==") {
        let base = &u[..pos];
        let kind = if base.starts_with("CL_") || base.starts_with("CX_") {
            "CLAS"
        } else {
            "PROG"
        };
        return (kind.to_string(), base.to_string());
    }
    if let Some(rest) = u.strip_prefix("SAPL") {
        if !rest.is_empty() {
            return ("FUGR".to_string(), rest.to_string());
        }
    }
    if let Some(rest) = u.strip_prefix('L') {
        if let Some(base) = strip_group_include_suffix(rest) {
            return ("FUGR".to_string(), base);
        }
    }
    ("PROG".to_string(), u)
}

/// `<grp><suffix>` → `<grp>`：识别函数组成员 include 的 3 字符尾缀
/// （F01..F99 / U01..U99 / I01..I99 / D01..D99 / TOP）。识别不了返回 None
/// （调用方保持原名，绝不乱截）。
fn strip_group_include_suffix(rest: &str) -> Option<String> {
    if rest.len() <= 3 {
        return None;
    }
    let head = &rest[..rest.len() - 3];
    let tail = &rest[rest.len() - 3..];
    let bytes = tail.as_bytes();
    let num_tail = matches!(bytes[0], b'F' | b'U' | b'I' | b'D')
        && bytes[1].is_ascii_digit()
        && bytes[2].is_ascii_digit();
    // 尾缀剥除是启发式：组名末字符不能也是字母+数字构成的同形尾
    // （如组名 GROUPF 自身以 F 结尾——只剥「字母+两位数字」的形态即可，
    // GROUPF11 这类组名末尾同样形如 F11，理论误剥；ENLFDIR 校正留给上层）
    if num_tail {
        return Some(head.to_string());
    }
    if tail == "TOP" {
        return Some(head.to_string());
    }
    None
}

/// 扫描 ABAP 源码行里的 `CALL FUNCTION 'X'` 目标（FM 依赖）。
///
/// - 跳过整行注释（行首 `*` 或 `"`）并截断 `"` 起的行内注释；
/// - 名字取单引号内内容，转大写、去重、保持首次出现顺序；
/// - `skip`（通常是函数自身）与 cap 截断防递归自引用/病态源码；
/// - 动态调用（`CALL FUNCTION lv_name`）引号缺失，自然跳过；
/// - `CALL` 与 `FUNCTION` 跨行的写法不识别（罕见，见端点文档）。
pub fn scan_called_functions(lines: &[String], skip: &str, cap: usize) -> Vec<String> {
    let mut seen: Vec<String> = Vec::with_capacity(cap.min(16));
    let skip_upper = skip.to_uppercase();
    'outer: for raw in lines {
        let trimmed = raw.trim_start();
        // 整行注释
        if trimmed.starts_with('*') || trimmed.starts_with('"') {
            continue;
        }
        // 截断行内注释
        let code = match raw.find('"') {
            Some(i) => &raw[..i],
            None => raw.as_str(),
        };
        let up = code.to_uppercase();
        let mut search_from = 0usize;
        while let Some(rel) = up[search_from..].find("CALL FUNCTION") {
            let mut rest = &code[search_from + rel + "CALL FUNCTION".len()..];
            // 关键字与引号之间只有空白
            let rest_trim = rest.trim_start();
            if !rest_trim.starts_with('\'') {
                // 动态调用（变量名）或跨行：跳过本次出现
                search_from += rel + "CALL FUNCTION".len();
                continue;
            }
            rest = rest_trim;
            let name_part = &rest[1..];
            if let Some(end) = name_part.find('\'') {
                let name = name_part[..end].trim().to_uppercase();
                if !name.is_empty()
                    && name != skip_upper
                    && crate::api::validate_func_name(&name).is_ok()
                    && !seen.contains(&name)
                {
                    if seen.len() >= cap {
                        break 'outer;
                    }
                    seen.push(name);
                }
            }
            search_from += rel + "CALL FUNCTION".len();
        }
    }
    seen
}

/// 按字符数截断（不切多字节字符）。
fn truncate_chars(s: &str, max: usize) -> &str {
    match s.char_indices().nth(max) {
        Some((i, _)) => &s[..i],
        None => s,
    }
}

/// 单个依赖的紧凑签名块（纯格式化，可测）。
///
/// 形如：
/// ```text
/// FUNCTION BAPI_TRANSACTION_COMMIT.
///   IMPORT   WAIT        CHAR(1) 可选
///   EXPORT   RETURN      STRUCT(TYPE,ID,NUMBER,MESSAGE)
/// ```
fn format_prologue_dep(
    name: &str,
    params: &[(String, String, String, usize, bool, String)], // (方向, 名, 类型表达, 长度, 可选, 描述)
) -> Vec<String> {
    let mut out = vec![format!("FUNCTION {}.", name)];
    for (dir, pname, type_repr, _len, optional, desc) in params {
        let mut line = format!("  {:<8}{:<31}{}", dir, pname, type_repr);
        if *optional {
            line.push_str(" 可选");
        }
        if !desc.is_empty() {
            line.push_str(" -- ");
            line.push_str(truncate_chars(desc, 40));
        }
        out.push(line);
    }
    out
}

/// 取一个函数参数的紧凑类型表达：
/// 标量 `CHAR(12)` / `INT`；STRUCTURE/TABLE 带一层子字段名 `STRUCT(TYPE,ID,…)`（上限 15 个）。
fn param_type_repr(p: &crate::connection::ParamInfo) -> String {
    let ty = crate::api::rfctype_name(p.type_);
    if ty != "STRUCTURE" && ty != "TABLE" {
        return if p.char_length > 0 {
            format!("{}({})", ty, p.char_length)
        } else {
            ty.to_string()
        };
    }
    let Some(handle) = p.type_desc_handle else {
        return ty.to_string();
    };
    // SAFETY: handle 来自刚拉取的接口元数据，连接仍有效
    let subs = match unsafe { crate::connection::get_field_infos(handle) } {
        Ok(s) => s,
        Err(_) => return ty.to_string(),
    };
    if subs.is_empty() {
        return ty.to_string();
    }
    let mut names: Vec<&str> = subs.iter().map(|sf| sf.name.as_str()).collect();
    let more = names.len() > 15;
    names.truncate(15);
    let mut s = format!("{}({}", ty, names.join(","));
    if more {
        s.push_str(",…");
    }
    s.push(')');
    s
}

/// 为依赖列表构建 prologue 文本：逐个读接口，失败保留占位行（缺口可见）。
pub fn build_function_prologue(conn: &RfcConnection, deps: &[String]) -> PrologueSummary {
    let mut text = String::new();
    let mut resolved = 0usize;
    let mut failed = 0usize;
    for d in deps {
        match conn.get_param_infos(d) {
            Ok(infos) => {
                resolved += 1;
                let params: Vec<(String, String, String, usize, bool, String)> = infos
                    .iter()
                    .map(|p| {
                        (
                            crate::api::direction_name(p.direction).to_string(),
                            p.name.clone(),
                            param_type_repr(p),
                            p.char_length,
                            p.optional,
                            p.parameter_text.clone(),
                        )
                    })
                    .collect();
                for line in format_prologue_dep(d, &params) {
                    text.push_str("\" ");
                    text.push_str(&line);
                    text.push('\n');
                }
            }
            Err(e) => {
                failed += 1;
                text.push_str(&format!(
                    "\" FUNCTION {} -- 接口读取失败: {}\n",
                    d, e.message
                ));
            }
        }
    }
    PrologueSummary {
        resolved,
        failed,
        text,
    }
}

// ========================================================================
// 源码读取的 ADT 降级（RPY 系 RFC 在部分系统上普遍失败，如 FL 180
// 「Source wider than 72 char」——现代 ABAP 源码行宽超 72 即中招；
// ADT 通道返回原始行，无此限制）
// ========================================================================

/// 判定 RPY 源码读取错误是否值得走 ADT 降级。
/// NOT_FOUND 类不降级——那是「对象不存在」的语义，降级只会得到另一个 404，
/// 徒增一次往返还可能盖掉更具体的错误信息。
pub fn should_fallback_to_adt(err: &RfcError) -> bool {
    !(err.key.contains("NOT_FOUND") || err.status == 404)
}

/// 反解函数所属的函数组（ADT 的 FM 源码 URL 需要两级名字）。
/// FM 名在 SAP 全局唯一，但其资源嵌在组下；这里用 `RFC_FUNCTION_SEARCH`
/// 精确名搜索拿组名（vsp 的镜像做法：它用 ADT 搜索从结果 URI 里反解组名）。
pub fn resolve_function_group(
    meta: &crate::metadata::MetadataCache,
    conn: &RfcConnection,
    func_name: &str,
) -> Result<String, RfcError> {
    let target = func_name.trim().to_uppercase();
    // 多取几条防模糊命中（如 Z_FOO 与 Z_FOO_X），本地精确匹配
    let hits = search_functions(meta, conn, &target, "", 10)?;
    for h in &hits {
        if h.name == target && !h.group.trim().is_empty() {
            return Ok(h.group.trim().to_string());
        }
    }
    Err(RfcError {
        code: -1,
        status: 404,
        message: format!(
            "无法反解函数 {} 的所属函数组（ADT 降级读需要组名）",
            func_name
        ),
        key: "FUNCTION_GROUP_NOT_FOUND".into(),
    })
}

#[cfg(test)]
mod tests;
