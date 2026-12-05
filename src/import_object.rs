//! 单对象导入（v0.26 混合引擎批次）。
//!
//! `POST /api/import/object/{devclass}?overwrite=true&activate=true&dry_run=false&transport=`
//!
//! **永远网关原生**：解析输入 → 既有写管道（create-if-missing → write →
//! activate）→ 回读验证。刻意不调 abapGit 的 deserialize——它会绕过网关
//! 写钩子（registry 自动注册、SDK 描述缓存失效、连接排空都会丢）。
//!
//! 三种 body 全收（导出怎么给，导入就怎么收）：
//! - `application/json`：`{type?, name?, files: {路径→内容}, xml?}`（xml 字符串
//!   自动落位——改完 XML 回传的标准姿势）；
//! - `application/zip`：单对象 abapGit 文件集（校验恰好一个对象）；
//! - XML 纯文本：仅 ddls/tabl/stru 可独立导入（全部所需内容内联；tabl 从
//!   DDIC XML 重建 `define table` DDL——「import 规范化重建」），源文件型
//!   类型返回 400 提示带 files。
//!
//! 族语义（都以 A4H 实测 fixtures 为准，tests/fixtures/abapgit/）：
//! - CLAS/INTF/PROG：建壳→写主源→激活；XML 元数据只取描述；TPOOL/SOTR
//!   /本地类部件显式 warning
//! - DDLS：`.ddls.asddls`（或 native `.cds.ddl`）直接写；`.ddls.xml` 取描述
//! - TABL：native `.tabl.ddl` 直写；abapGit XML → DD03P 重建 DDL；
//!   DD09L 技术设置（TABART/BUFALLOW）DDL 无法表达 → warning
//! - FUGR：组壳→组 includes（L*/SAPL* 前缀判定）→ FUNCTIONS 段逐 FM 建模块
//!   写源（REMOTE_CALL=R → rfc_enabled；经典注释块由写管道自动转 SEDI；
//!   rfc_enabled FM 接口冻结，签名漂移需删除重建——SAP 语义）
//! - STRU：native `.stru.ddl` 直写；abapGit XML 重建 v1 暂不支持 → 明确报错

use crate::error::RfcError;
use crate::objects::ObjectType;
use crate::systems::Sap;
use axum::response::IntoResponse;
use std::collections::BTreeMap;
use std::sync::Arc;

// ========================================================================
// 路由
// ========================================================================

pub fn router() -> axum::Router<crate::runtime::SharedState> {
    axum::Router::new()
        .route(
            "/api/import/object/{*devclass}",
            axum::routing::post(import_object_handler),
        )
        .layer(axum::extract::DefaultBodyLimit::max(32 * 1024 * 1024))
}

#[derive(serde::Deserialize, Default)]
struct ImportQuery {
    #[serde(default)]
    overwrite: Option<bool>,
    #[serde(default)]
    activate: Option<bool>,
    #[serde(default)]
    dry_run: Option<bool>,
    #[serde(default)]
    transport: Option<String>,
}

#[derive(serde::Deserialize, Default)]
struct ImportBody {
    /// 对象类型提示（缺省从 XML/文件名推断）
    #[serde(default, alias = "obj_type")]
    r#type: Option<String>,
    /// 对象名提示
    #[serde(default)]
    name: Option<String>,
    /// 文件集：zip 相对路径或裸文件名 → 内容
    #[serde(default)]
    files: Option<std::collections::HashMap<String, String>>,
    /// 单 XML 文本（自动落位；改完 XML 回传的标准姿势）
    #[serde(default)]
    xml: Option<String>,
}

/// 归一后的输入：basename → 内容；独立 XML 暂存 `@xml@` 键。
struct InputSet {
    files: BTreeMap<String, String>,
    has_xml: bool,
}

const XML_STASH: &str = "@xml@";

/// 非"对象文件"的杂项（zip/路径键过滤）。
fn is_noise(name: &str) -> bool {
    let n = name.rsplit('/').next().unwrap_or(name);
    n == ".abapgit.xml"
        || n == "export_manifest.json"
        || n == "package.devc.xml"
        || n == "fixtures.json"
        || n.ends_with('/')
}

fn normalize_input(
    raw_files: Vec<(String, String)>,
    xml_text: Option<String>,
) -> Result<InputSet, RfcError> {
    let mut files = BTreeMap::new();
    for (path, content) in raw_files {
        if is_noise(&path) {
            continue;
        }
        let base = path.rsplit('/').next().unwrap_or(&path).to_string();
        files.insert(base, content);
    }
    let has_xml = xml_text.is_some();
    if let Some(x) = xml_text {
        files.insert(XML_STASH.to_string(), x);
    }
    if files.is_empty() {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: "输入为空：files 至少要有一个文件（或 xml 字段）".into(),
            key: "IMPORT_OBJECT_EMPTY".into(),
        });
    }
    Ok(InputSet { files, has_xml })
}

// ========================================================================
// 对象识别
// ========================================================================

/// 识别结果：网关类型 + 对象名 + 函数组（fugr 系）。
struct Identified {
    obj_type: ObjectType,
    name: String,
    group: String,
}

/// fugr 系 stem → 组名：组 XML `{g}.fugr`（.xml 前缀剥掉后的形态）与成员
/// 文件 `{g}.fugr.{inc}` 两种形态都归一到 `{g}`。
fn fugr_group_from_stem(stem: &str) -> Option<String> {
    let g = if let Some(front) = stem.strip_suffix(".fugr") {
        front
    } else {
        stem.split(".fugr.").next()?
    };
    if g.is_empty() {
        None
    } else {
        Some(g.to_string())
    }
}

/// 文件名后缀 → 网关类型。
fn classify_suffix(filename: &str) -> Option<ObjectType> {
    let f = filename.to_lowercase();
    let ft = |token: &str| f.contains(&format!(".{token}."));
    Some(match () {
        _ if ft("clas") => ObjectType::Class,
        _ if ft("intf") => ObjectType::Interface,
        _ if ft("prog") => ObjectType::Program,
        _ if ft("tabl") => ObjectType::Table,
        _ if ft("stru") => ObjectType::Structure,
        _ if ft("ddls") || ft("cds") => ObjectType::CdsView,
        _ if ft("fugr") => ObjectType::FunctionGroup,
        _ if ft("incl") => ObjectType::Include,
        _ => return None,
    })
}

/// 从文件集 + 可选提示识别对象。Err = 无法识别（带见到的文件名）。
fn identify(input: &InputSet, hint: Option<(ObjectType, String)>) -> Result<Identified, RfcError> {
    // ① 提示优先
    if let Some((obj_type, name)) = hint {
        return Ok(Identified {
            obj_type,
            name,
            group: String::new(),
        });
    }
    // ② XML 优先（serializer 标记 + 名字段；组名从文件名取）
    let xml_key: Option<&str> = if input.has_xml {
        Some(XML_STASH)
    } else {
        input
            .files
            .keys()
            .find(|k| k.ends_with(".xml"))
            .map(|x| x.as_str())
    };
    if let Some(key) = xml_key {
        if let Some(xml) = input.files.get(key) {
            if let Some(ident) = identify_from_xml(xml, key) {
                return Ok(ident);
            }
        }
    }
    // ③ 文件名推断：fugr 系文件 `{g}.fugr.*` → 组名取 `.fugr.` 前段；
    //    其余 `{name}.{token}.{ext}` → stem 即对象名（`#ns#name` 转回 /NS/NAME）
    let mut fugr: Option<String> = None;
    for fname in input.files.keys() {
        let Some(obj_type) = classify_suffix(fname) else {
            continue;
        };
        let stem = fname.rsplit_once('.').map(|(s, _)| s).unwrap_or(fname);
        if matches!(obj_type, ObjectType::FunctionGroup) {
            if let Some(g) = fugr_group_from_stem(stem) {
                fugr = Some(denamespace(&g));
            }
            continue;
        }
        return Ok(Identified {
            obj_type,
            name: denamespace(stem),
            group: String::new(),
        });
    }
    if let Some(g) = fugr {
        return Ok(Identified {
            obj_type: ObjectType::FunctionGroup,
            name: g.clone(),
            group: g,
        });
    }
    let seen: Vec<&str> = input.files.keys().map(String::as_str).collect();
    Err(RfcError {
        code: -1,
        status: 422,
        message: format!(
            "无法识别对象类型/名称（见到的文件: {seen:?}）——可在 body 里显式给 type/name 提示"
        ),
        key: "IMPORT_OBJECT_UNIDENTIFIED".into(),
    })
}

/// `#ns#name` → `/NS/NAME`（其余小写段转大写）。
fn denamespace(stem: &str) -> String {
    match stem.split_once('#') {
        Some(("", rest)) => match rest.split_once('#') {
            Some((ns, n)) => format!("/{}/{}", ns.to_uppercase(), n.to_uppercase()),
            None => rest.to_uppercase(),
        },
        _ => stem.to_uppercase(),
    }
}

/// abapGit serializer 标记 → 识别（名字段按族取）。
fn identify_from_xml(xml: &str, filename: &str) -> Option<Identified> {
    let elems = crate::objects::walk_xml(xml);
    let serializer = elems
        .first()
        .and_then(|root| root.attr("serializer"))?
        .to_string();
    let text_of = |name: &str| {
        elems
            .iter()
            .find(|e| e.name == name)
            .map(|e| e.text.trim().to_string())
            .filter(|t| !t.is_empty())
    };
    let (obj_type, name) = match serializer.as_str() {
        "LCL_OBJECT_CLAS" => (ObjectType::Class, text_of("CLSNAME")?),
        "LCL_OBJECT_INTF" => (
            ObjectType::Interface,
            text_of("CLSNAME").or_else(|| text_of("INTF_NAME"))?,
        ),
        "LCL_OBJECT_PROG" => (
            ObjectType::Program,
            text_of("NAME").or_else(|| text_of("PROGNAME"))?,
        ),
        "LCL_OBJECT_TABL" => (ObjectType::Table, text_of("TABNAME")?),
        "LCL_OBJECT_DDLS" => (ObjectType::CdsView, text_of("DDLNAME")?),
        "LCL_OBJECT_FUGR" => {
            // 组 XML 内无组名字段——从文件名 `{g}.fugr.xml` 取
            let stem = filename.strip_suffix(".xml")?;
            let g = fugr_group_from_stem(stem)?;
            (ObjectType::FunctionGroup, denamespace(&g))
        }
        _ => return None,
    };
    let group = if matches!(obj_type, ObjectType::FunctionGroup) {
        name.clone()
    } else {
        String::new()
    };
    Some(Identified {
        obj_type,
        name,
        group,
    })
}

// ========================================================================
// DDIC XML → `define table` DDL 重建（「import 规范化重建」）
// ========================================================================

/// DD03P DATATYPE → DDL 内建类型（含长度/小数）。None = DDL 无法表达。
fn ddic_builtin(datatype: &str, leng: &str, decimals: &str) -> Option<String> {
    let l: u32 = leng.trim().parse().ok()?;
    let d: u32 = decimals.trim().parse().unwrap_or(0);
    Some(match datatype {
        "CLNT" => "abap.clnt".into(),
        "CHAR" | "NCHAR" => format!("abap.char({l})"),
        "NUMC" => format!("abap.numc({l})"),
        "DATS" => "abap.dats".into(),
        "TIMS" => "abap.tims".into(),
        "INT1" => "abap.int1".into(),
        "INT2" => "abap.int2".into(),
        "INT4" => "abap.int4".into(),
        "INT8" => "abap.int8".into(),
        "FLTP" => format!("abap.fltp({l}, {d})"),
        "DEC" => format!("abap.dec({l}, {d})"),
        "CURR" => format!("abap.curr({l}, {d})"),
        "CUKY" => "abap.cuky".into(),
        "UNIT" => format!("abap.unit({l})"),
        "RAW" => format!("abap.raw({l})"),
        "STRG" | "SSTR" | "STRING" => "abap.string".into(),
        "RSTR" | "RAWSTRING" => "abap.rawstring".into(),
        "LANG" => "abap.lang".into(),
        _ => return None,
    })
}

/// DD02V EXCLASS → DDL enhancement category annotation。
fn exclass_annotation(exclass: &str) -> &'static str {
    match exclass {
        "1" => "#NOT_EXTENSIBLE",
        "2" => "#EXTENSIBLE_CHARACTER_NUMERIC",
        "3" => "#EXTENSIBLE_CHARACTER",
        "4" => "#EXTENSIBLE_FULL",
        _ => "#NOT_CLASSIFIED",
    }
}

/// TABL XML 重建产物：DDL + 警告 + 是否结构（INTTAB → `define structure`，
/// 走 Structure 写管道；TRANSP → `define table`，走 Table 管道）。
pub(crate) struct TablDdl {
    pub ddl: String,
    pub warnings: Vec<String>,
    pub is_structure: bool,
}

/// abapGit TABL XML → DDL（TRANSP=`define table` / INTTAB=`define structure`）。
/// 结构形态：仅 label + enhancement.category 两条标注（表级的
/// tableCategory/deliveryClass/dataMaintenance 对结构非法），字段忽略
/// keyflag/notnull（结构的键/非空语义不适用）。Err = 重建失败（消息）。
pub(crate) fn tabl_ddl_from_xml(xml: &str, name: &str) -> Result<TablDdl, String> {
    let elems = crate::objects::walk_xml(xml);
    let text_of = |elem: &str| {
        elems
            .iter()
            .find(|e| e.name == elem)
            .map(|e| e.text.trim().to_string())
    };
    let ddtext = text_of("DDTEXT").unwrap_or_default();
    let contflag = text_of("CONTFLAG").unwrap_or_else(|| "A".into());
    let exclass = text_of("EXCLASS").unwrap_or_else(|| "1".into());
    let is_structure = text_of("TABCLASS").as_deref() == Some("INTTAB");
    let mut warnings = Vec::new();

    // DD03P 分组：扁平元素流里 parent==DD03P 的子段按序归入最近的 DD03P
    let mut fields: Vec<Vec<(String, String)>> = Vec::new();
    for e in &elems {
        if e.name == "DD03P" {
            fields.push(Vec::new());
        } else if e.parent_is("DD03P") && !e.text.trim().is_empty() {
            if let Some(last) = fields.last_mut() {
                last.push((e.name.clone(), e.text.trim().to_string()));
            }
        }
    }
    if fields.is_empty() {
        return Err("TABL XML 无 DD03P 字段段".into());
    }
    // 闭包带两个输入引用需要一个返回生命周期——用嵌套 fn 而非闭包
    fn get<'a>(f: &'a [(String, String)], k: &str) -> &'a str {
        f.iter()
            .find(|(n, _)| n == k)
            .map(|(_, v)| v.as_str())
            .unwrap_or("")
    }
    let mut lines = Vec::new();
    for f in &fields {
        let field = get(f, "FIELDNAME");
        if field.is_empty() {
            continue;
        }
        let rollname = get(f, "ROLLNAME");
        let keyflag = get(f, "KEYFLAG") == "X";
        let notnull = get(f, "NOTNULL") == "X";
        let ty = if !rollname.is_empty() {
            rollname.to_lowercase()
        } else {
            match ddic_builtin(get(f, "DATATYPE"), get(f, "LENG"), get(f, "DECIMALS")) {
                Some(t) => t,
                None => {
                    warnings.push(format!(
                        "字段 {field}（{}）无法映射为 DDL 内建类型，已跳过",
                        get(f, "DATATYPE")
                    ));
                    continue;
                }
            }
        };
        // 结构形态忽略 key/not-null（INTTAB 无键与非空语义）
        let (kw, nn) = if is_structure {
            ("", "")
        } else {
            (
                if keyflag { "key " } else { "" },
                if notnull { " not null" } else { "" },
            )
        };
        lines.push(format!("  {}{} : {}{};", kw, field.to_lowercase(), ty, nn));
    }
    if lines.is_empty() {
        return Err("TABL XML 无可映射字段".into());
    }
    let ddl = if is_structure {
        format!(
            "@EndUserText.label : '{}'\n\
@AbapCatalog.enhancement.category : {}\ndefine structure {} {{\n{}\n}}\n",
            crate::abapgit_xml::esc_label(&ddtext),
            exclass_annotation(&exclass),
            name.to_lowercase(),
            lines.join("\n")
        )
    } else {
        format!(
            "@EndUserText.label : '{}'\n\
@AbapCatalog.enhancement.category : {}\n\
@AbapCatalog.tableCategory : #TRANSPARENT\n\
@AbapCatalog.deliveryClass : #{}\n\
@AbapCatalog.dataMaintenance : #LIMITED\ndefine table {} {{\n{}\n}}\n",
            crate::abapgit_xml::esc_label(&ddtext),
            exclass_annotation(&exclass),
            crate::abapgit_xml::esc_label(&contflag),
            name.to_lowercase(),
            lines.join("\n")
        )
    };
    if !is_structure {
        warnings.push(
            "TABL 由 abapGit XML 重建 DDL：DD09L 技术设置（TABART/BUFALLOW/TABKAT）DDL 无法表达，未迁移".into(),
        );
    }
    Ok(TablDdl {
        ddl,
        warnings,
        is_structure,
    })
}

// ========================================================================
// 处理器
// ========================================================================

#[derive(serde::Serialize)]
struct ImportObjectResponse {
    format: &'static str,
    dry_run: bool,
    devclass: String,
    overwrite: bool,
    activate_flag: bool,
    r#type: String,
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    group: Option<String>,
    /// created | updated | skipped_exists | planned
    action: String,
    /// activated | activation_failed | inactive | skipped | planned | not_needed
    activated: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    problems: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    warnings: Vec<String>,
    /// 回读验证（源码对象才有）：{matches_input, source_sha256}
    #[serde(skip_serializing_if = "Option::is_none")]
    readback: Option<serde_json::Value>,
}

async fn import_object_handler(
    sap: Sap,
    axum::extract::Path(devclass): axum::extract::Path<String>,
    axum::extract::Query(q): axum::extract::Query<ImportQuery>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> Result<axum::response::Response, RfcError> {
    let target = crate::export::validate_devclass(&devclass)?;
    let overwrite = q.overwrite.unwrap_or(true);
    let activate_flag = q.activate.unwrap_or(true);
    let dry_run = q.dry_run.unwrap_or(false);
    let transport = q.transport.clone();

    // ① 解析输入（三格式；JSON 同时给出 type/name 提示）
    let ct = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let body_text = String::from_utf8_lossy(&body).into_owned();
    let mut hint: Option<(ObjectType, String)> = None;
    let input = if body.as_ref().starts_with(b"PK") || ct.contains("zip") {
        let mut raw = Vec::new();
        let cursor = std::io::Cursor::new(body.as_ref());
        let mut archive = zip::ZipArchive::new(cursor).map_err(|e| RfcError {
            code: -1,
            status: 400,
            message: format!("zip 解析失败: {e}"),
            key: "IMPORT_ZIP_INVALID".into(),
        })?;
        for i in 0..archive.len() {
            let mut f = archive.by_index(i).map_err(|e| RfcError {
                code: -1,
                status: 400,
                message: format!("zip 条目读取失败: {e}"),
                key: "IMPORT_ZIP_INVALID".into(),
            })?;
            if f.is_dir() {
                continue;
            }
            let mut content = Vec::new();
            std::io::Read::read_to_end(&mut f, &mut content).map_err(|e| RfcError {
                code: -1,
                status: 400,
                message: format!("zip 条目读取失败: {e}"),
                key: "IMPORT_ZIP_INVALID".into(),
            })?;
            let text = String::from_utf8(content).map_err(|_| RfcError {
                code: -1,
                status: 400,
                message: "zip 内存在非 UTF-8 条目".into(),
                key: "IMPORT_ZIP_INVALID".into(),
            })?;
            // zip 9：name() 返回 Result<Cow<str>>（本地头可能与中央目录不一致）
            let entry_name = f.name().map(|n| n.to_string()).map_err(|e| RfcError {
                code: -1,
                status: 400,
                message: format!("zip 条目名解码失败: {e}"),
                key: "IMPORT_ZIP_INVALID".into(),
            })?;
            raw.push((entry_name, text));
        }
        normalize_input(raw, None)?
    } else if ct.contains("json") {
        let parsed: ImportBody = serde_json::from_str(&body_text).map_err(|e| RfcError {
            code: -1,
            status: 400,
            message: format!("JSON body 解析失败: {e}"),
            key: "IMPORT_OBJECT_BODY_INVALID".into(),
        })?;
        hint = match (&parsed.r#type, &parsed.name) {
            (Some(t), Some(n)) => ObjectType::parse(t).map(|ot| (ot, n.to_uppercase())),
            _ => None,
        };
        let raw = parsed.files.unwrap_or_default().into_iter().collect();
        normalize_input(raw, parsed.xml)?
    } else {
        // XML 纯文本（或未声明类型的 XML）
        normalize_input(Vec::new(), Some(body_text))?
    };

    // ② 识别（func → 解析组）
    let mut ident = identify(&input, hint)?;
    if matches!(ident.obj_type, ObjectType::Function) {
        ident.obj_type = ObjectType::FunctionGroup;
        ident.group = ident.name.clone();
    }
    if matches!(ident.obj_type, ObjectType::FunctionGroup) && ident.group.is_empty() {
        ident.group = ident.name.clone();
    }

    let sys = sap.arc();
    let adt = sys.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;

    // ③ 存在性探测 + 动作分类（探测对象：fugr 系看组，其余看本体）
    let (probe_type, probe_name) = if matches!(ident.obj_type, ObjectType::FunctionGroup) {
        (ObjectType::FunctionGroup, ident.name.clone())
    } else {
        (ident.obj_type, ident.name.clone())
    };
    let state =
        crate::objects::read_adt_object_state(adt, probe_type, &probe_name, &ident.group).await?;
    let action = match (state.exists, overwrite, dry_run) {
        (true, false, _) => "skipped_exists",
        (true, true, _) => {
            if dry_run {
                "planned"
            } else {
                "updated"
            }
        }
        (false, _, true) => "planned",
        (false, _, false) => "created",
    }
    .to_string();
    if action == "skipped_exists" {
        return Ok(axum::Json(ImportObjectResponse {
            format: "sap-for-agents-import-object/1",
            dry_run,
            devclass: target,
            overwrite,
            activate_flag,
            r#type: type_name(probe_type),
            name: ident.name.clone(),
            group: none_if_empty(&ident.group),
            action,
            activated: "skipped".into(),
            problems: Vec::new(),
            warnings: vec!["overwrite=false 且对象已存在：跳过".into()],
            readback: None,
        })
        .into_response());
    }
    if dry_run {
        return Ok(axum::Json(ImportObjectResponse {
            format: "sap-for-agents-import-object/1",
            dry_run: true,
            devclass: target,
            overwrite,
            activate_flag,
            r#type: type_name(probe_type),
            name: ident.name.clone(),
            group: none_if_empty(&ident.group),
            action,
            activated: "planned".into(),
            problems: Vec::new(),
            warnings: vec![],
            readback: None,
        })
        .into_response());
    }

    // ④ 执行（按族分派）
    let mut warnings: Vec<String> = Vec::new();
    let mut problems: Vec<String> = Vec::new();
    let mut activated = "not_needed".to_string();
    let mut readback: Option<serde_json::Value> = None;
    if let Err(errs) = execute_import(
        &sys,
        adt,
        &ident,
        &input,
        &target,
        transport.as_deref(),
        activate_flag,
        &mut warnings,
        &mut problems,
        &mut activated,
        &mut readback,
    )
    .await
    {
        problems.extend(errs);
    }

    Ok(axum::Json(ImportObjectResponse {
        format: "sap-for-agents-import-object/1",
        dry_run,
        devclass: target,
        overwrite,
        activate_flag,
        r#type: type_name(probe_type),
        name: ident.name,
        group: none_if_empty(&ident.group),
        action,
        activated,
        problems,
        warnings,
        readback,
    })
    .into_response())
}

fn none_if_empty(s: &str) -> Option<String> {
    if s.is_empty() {
        None
    } else {
        Some(s.to_string())
    }
}

fn type_name(t: ObjectType) -> String {
    match t {
        ObjectType::Program => "prog",
        ObjectType::Include => "incl",
        ObjectType::Class => "clas",
        ObjectType::Interface => "intf",
        ObjectType::Function => "func",
        ObjectType::FunctionGroup => "fugr",
        ObjectType::CdsView => "cds",
        ObjectType::Table => "tabl",
        ObjectType::Structure => "stru",
        other => return format!("{other:?}").to_lowercase(),
    }
    .to_string()
}

// ========================================================================
// 执行（按族分派；Err(Vec<String>) = 汇入 problems 的编排问题清单）
// ========================================================================

#[allow(clippy::too_many_arguments)]
async fn execute_import(
    sys: &Arc<crate::systems::SystemHandle>,
    adt: &Arc<crate::adt::AdtEndpoint>,
    ident: &Identified,
    input: &InputSet,
    target: &str,
    transport: Option<&str>,
    activate_flag: bool,
    warnings: &mut Vec<String>,
    problems: &mut Vec<String>,
    activated: &mut String,
    readback: &mut Option<serde_json::Value>,
) -> Result<(), Vec<String>> {
    // 按后缀找文件（basename 键；xml 暂存键除外）。纯 XML 文本输入（内容在
    // XML_STASH 下）可充当任意 .xml 后缀查询的命中——tabl 重建路径靠它。
    let file = |suffix: &str| -> Option<&String> {
        input
            .files
            .iter()
            .find(|(k, _v)| k != &XML_STASH && k.to_lowercase().ends_with(suffix))
            .map(|(_, v)| v)
            .or_else(|| {
                if suffix.ends_with(".xml") {
                    input.files.get(XML_STASH)
                } else {
                    None
                }
            })
    };
    match ident.obj_type {
        ObjectType::FunctionGroup => {
            import_fugr(
                sys,
                adt,
                ident,
                input,
                target,
                transport,
                activate_flag,
                warnings,
                problems,
                activated,
                readback,
            )
            .await
        }
        ObjectType::Table => {
            // native `.tabl.ddl` 直写；abapGit XML → DDL 重建（INTTAB→结构、
            // TRANSP→透明表，按 DD02V.TABCLASS 分流）
            let ddl = if let Some(d) = file(".tabl.ddl") {
                (d.clone(), false)
            } else if let Some(x) = file(".tabl.xml") {
                match tabl_ddl_from_xml(x, &ident.name) {
                    Ok(mut t) => {
                        warnings.append(&mut t.warnings);
                        (t.ddl, t.is_structure)
                    }
                    Err(e) => return Err(vec![format!("TABL XML 重建失败: {e}")]),
                }
            } else {
                return Err(vec!["输入缺 .tabl.ddl 或 .tabl.xml".into()]);
            };
            let (ddl, is_structure) = ddl;
            let ot = if is_structure {
                ObjectType::Structure
            } else {
                ObjectType::Table
            };
            import_source_object_inner(
                sys,
                adt,
                ot,
                &ident.name,
                "",
                &ddl,
                None,
                target,
                transport,
                activate_flag,
                true,
                warnings,
                problems,
                activated,
                readback,
            )
            .await
        }
        ObjectType::Structure => {
            let Some(d) = file(".stru.ddl") else {
                return Err(vec![
                    "首期 STRU 仅支持 native .stru.ddl（abapGit XML 重建未移植；网关导出用 native 引擎即得该文件）".into(),
                ]);
            };
            import_source_object(
                sys,
                adt,
                ObjectType::Structure,
                &ident.name,
                "",
                d,
                None,
                target,
                transport,
                activate_flag,
                warnings,
                problems,
                activated,
                readback,
            )
            .await
        }
        ObjectType::CdsView => {
            let Some(src) = file(".ddls.asddls").or_else(|| file(".cds.ddl")) else {
                return Err(vec![
                    "输入缺 .ddls.asddls（或 native .cds.ddl）——纯 .ddls.xml 无源码不可导入".into(),
                ]);
            };
            let desc = file(".ddls.xml").and_then(|x| {
                crate::objects::walk_xml(x)
                    .iter()
                    .find(|e| e.name == "DDTEXT")
                    .map(|e| e.text.trim().to_string())
                    .filter(|t| !t.is_empty())
            });
            import_source_object(
                sys,
                adt,
                ObjectType::CdsView,
                &ident.name,
                "",
                src,
                desc.as_deref(),
                target,
                transport,
                activate_flag,
                warnings,
                problems,
                activated,
                readback,
            )
            .await
        }
        ObjectType::Class | ObjectType::Interface => {
            let (suffix, token) = if matches!(ident.obj_type, ObjectType::Class) {
                (".clas.abap", "clas")
            } else {
                (".intf.abap", "intf")
            };
            let Some(src) = file(suffix) else {
                return Err(vec![format!("输入缺 {suffix}")]);
            };
            let desc = file(&format!(".{token}.xml")).and_then(|x| {
                crate::objects::walk_xml(x)
                    .iter()
                    .find(|e| e.name == "DESCRIPT")
                    .map(|e| e.text.trim().to_string())
                    .filter(|t| !t.is_empty())
            });
            if file(&format!(".{token}.xml")).is_some() {
                warnings
                    .push("XML 元数据仅取描述（属性/方法由源码承载；SOTR/方法描述未迁移）".into());
            }
            for part in ["locals_def.abap", "locals_imp.abap", "macros.abap"] {
                if file(&format!(".clas.{part}")).is_some() {
                    warnings.push(format!(
                        "本地类部件 {part} 首期未写（完整部件请用包级导入或后续扩展）"
                    ));
                }
            }
            if file(".clas.testclasses.abap").is_some() {
                warnings.push("测试类部件首期未写（主源码已导入）".into());
            }
            import_source_object(
                sys,
                adt,
                ident.obj_type,
                &ident.name,
                "",
                src,
                desc.as_deref(),
                target,
                transport,
                activate_flag,
                warnings,
                problems,
                activated,
                readback,
            )
            .await
        }
        ObjectType::Program => {
            let Some(src) = file(".prog.abap") else {
                return Err(vec!["输入缺 .prog.abap".into()]);
            };
            // TPOOL 首个 item 的 ENTRY = 程序标题（ID=R）
            let desc = file(".prog.xml").and_then(|x| {
                crate::objects::walk_xml(x)
                    .iter()
                    .find(|e| e.name == "ENTRY" && e.parent_is("item"))
                    .map(|e| e.text.trim().to_string())
                    .filter(|t| !t.is_empty())
            });
            if file(".prog.xml").is_some() {
                warnings.push("文本元素（TPOOL）经网关不可写，未迁移（程序标题已用作描述）".into());
            }
            import_source_object(
                sys,
                adt,
                ObjectType::Program,
                &ident.name,
                "",
                src,
                desc.as_deref(),
                target,
                transport,
                activate_flag,
                warnings,
                problems,
                activated,
                readback,
            )
            .await
        }
        ObjectType::Include => {
            let Some(src) = file(".incl.abap") else {
                return Err(vec!["输入缺 .incl.abap".into()]);
            };
            import_source_object(
                sys,
                adt,
                ObjectType::Include,
                &ident.name,
                "",
                src,
                None,
                target,
                transport,
                activate_flag,
                warnings,
                problems,
                activated,
                readback,
            )
            .await
        }
        _ => Err(vec![format!(
            "类型 {} 的导入未支持（模块头注释见族语义清单）",
            type_name(ident.obj_type)
        )]),
    }
}

/// 通用源码对象导入：建壳（带描述）→ 写源 →（可选）激活 → 回读验证。
/// Err(Vec<String>) = 汇入 problems 的失败清单。
#[allow(clippy::too_many_arguments)]
async fn import_source_object(
    sys: &Arc<crate::systems::SystemHandle>,
    adt: &Arc<crate::adt::AdtEndpoint>,
    obj_type: ObjectType,
    name: &str,
    group: &str,
    source: &str,
    description: Option<&str>,
    target: &str,
    transport: Option<&str>,
    activate_flag: bool,
    warnings: &mut Vec<String>,
    problems: &mut Vec<String>,
    activated: &mut String,
    readback: &mut Option<serde_json::Value>,
) -> Result<(), Vec<String>> {
    import_source_object_inner(
        sys,
        adt,
        obj_type,
        name,
        group,
        source,
        description,
        target,
        transport,
        activate_flag,
        false,
        warnings,
        problems,
        activated,
        readback,
    )
    .await
}

/// `reconstructed=true`（TABL XML→DDL 重建路径）：SAP 规范化（如
/// dataMaintenance LIMITED→RESTRICTED、空白形态）使回读与输入必然有差异——
/// 标注 `reconstructed` 而非报 problem；真相以回读为准。
#[allow(clippy::too_many_arguments)]
async fn import_source_object_inner(
    sys: &Arc<crate::systems::SystemHandle>,
    adt: &Arc<crate::adt::AdtEndpoint>,
    obj_type: ObjectType,
    name: &str,
    group: &str,
    source: &str,
    description: Option<&str>,
    target: &str,
    transport: Option<&str>,
    activate_flag: bool,
    reconstructed: bool,
    warnings: &mut Vec<String>,
    problems: &mut Vec<String>,
    activated: &mut String,
    readback: &mut Option<serde_json::Value>,
) -> Result<(), Vec<String>> {
    let state = crate::objects::read_adt_object_state(adt, obj_type, name, group)
        .await
        .map_err(|e| vec![format!("存在性探测失败: {}", e.message)])?;
    if !state.exists {
        let spec = crate::objects::CreateSpec {
            description: description
                .unwrap_or("imported via sap-for-agents /api/import/object")
                .to_string(),
            devclass: target.to_string(),
            transport: transport.map(|s| s.to_string()),
            software_component: None,
        };
        if let Err(e) = crate::objects::create_object(sys, obj_type, name, group, &spec).await {
            return Err(vec![format!("建壳失败: {}", e.message)]);
        }
    } else if description.is_some() {
        // 描述走 ADT 建壳通道——更新通道（SOTR/SEOC 元数据）首期未含
        warnings.push("对象已存在：XML 描述未更新（描述仅在新建时写入）".into());
    }
    let written = crate::objects::write_object_source(
        sys,
        obj_type,
        name,
        group,
        source,
        transport,
        activate_flag,
        false,
        None,
    )
    .await;
    let w = match written {
        Ok(w) => w,
        Err(e) => return Err(vec![format!("写源失败: {}", e.message)]),
    };
    if let Some(act) = &w.activated {
        if !act.success {
            *activated = if activate_flag {
                "activation_failed".into()
            } else {
                "inactive".into()
            };
            return Err(act.problems.clone());
        }
        *activated = "activated".into();
    } else {
        *activated = "not_needed".into();
    }
    problems.extend(w.warnings.clone());

    // 回读验证（「SAP 回读即真相」）：回读与输入归一后比对
    if let Ok(current) = crate::objects::read_current_source(adt, obj_type, name, group).await {
        let norm = crate::export::normalize_text;
        let matches = norm(&current) == norm(source);
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(current.as_bytes());
        *readback = Some(serde_json::json!({
            "matches_input": matches,
            "reconstructed": reconstructed,
            "source_sha256": format!("{:x}", h.finalize()),
        }));
        if !matches && !reconstructed {
            return Err(vec![
                "SAP 回读与输入不一致（SAP 规范化了源码——以回读为准）".into()
            ]);
        }
        if !matches && reconstructed {
            warnings.push("DDL 重建与 SAP 规范化形态有差异（回读已附上，以回读为准）".into());
        }
    } else {
        return Err(vec!["回读失败（源码读取异常）".into()]);
    }
    Ok(())
}

/// FUGR 导入：组壳 → 组 includes（L*/SAPL* 前缀判定）→ FUNCTIONS 逐 FM。
#[allow(clippy::too_many_arguments)]
async fn import_fugr(
    sys: &Arc<crate::systems::SystemHandle>,
    adt: &Arc<crate::adt::AdtEndpoint>,
    ident: &Identified,
    input: &InputSet,
    target: &str,
    transport: Option<&str>,
    activate_flag: bool,
    warnings: &mut Vec<String>,
    _problems: &mut Vec<String>,
    activated: &mut String,
    _readback: &mut Option<serde_json::Value>,
) -> Result<(), Vec<String>> {
    let group = &ident.name;
    // ① 组壳
    let state = crate::objects::read_adt_object_state(adt, ObjectType::FunctionGroup, group, "")
        .await
        .map_err(|e| vec![format!("存在性探测失败: {}", e.message)])?;
    if !state.exists {
        let spec = crate::objects::CreateSpec {
            description: "imported via sap-for-agents /api/import/object".to_string(),
            devclass: target.to_string(),
            transport: transport.map(|s| s.to_string()),
            software_component: None,
        };
        if let Err(e) =
            crate::objects::create_object(sys, ObjectType::FunctionGroup, group, "", &spec).await
        {
            return Err(vec![format!("函数组建壳失败: {}", e.message)]);
        }
    }
    // ② 组 includes：文件名 `{g}.fugr.{inc}.abap`，inc 以 L/SAPL 开头的是组
    //    include；其余是 FM 源（随 FUNCTIONS 段走）
    let prefix = format!("{}.fugr.", crate::export::ns_token(group));
    for (fname, content) in &input.files {
        if !fname.starts_with(&prefix) || !fname.ends_with(".abap") {
            continue;
        }
        let inc = fname
            .strip_prefix(&prefix)
            .and_then(|s| s.strip_suffix(".abap"))
            .unwrap_or("")
            .to_uppercase();
        if inc.is_empty() || !(inc.starts_with('L') || inc.starts_with("SAPL")) {
            continue; // FM 源——③ 步走
        }
        let written = crate::objects::write_object_source(
            sys,
            ObjectType::Include,
            &inc,
            group,
            content,
            transport,
            false, // includes 随最终 FM 一起激活（两相纪律）
            false,
            None,
        )
        .await;
        match written {
            Ok(_) => {}
            Err(e) => {
                // ADT 对组 include 无独立锁/写资源（本版本实证）；abapGit 靠
                // SAP 端 INSERT REPORT（非 remote）——降级为 warning 不阻塞
                // FM/组元数据导入。新组壳创建时 TOP/SAPL 已自动生成，实际损失
                // 仅自定义 include 的内容。
                warnings.push(format!(
                    "组 include {inc} 内容未写入（{}）——本版本 ADT 无组 include 写通道；组脚手架已随组壳生成，FM 已导入",
                    e.message
                ));
            }
        }
    }
    // ③ 组 XML：FUNCTIONS 段逐 FM（FUNCNAME/REMOTE_CALL/SHORT_TEXT）
    let Some(group_xml) = input
        .files
        .iter()
        .find(|(k, _)| k.starts_with(&prefix) && k.ends_with(".fugr.xml"))
        .map(|(_, v)| v)
    else {
        return Err(vec![format!(
            "输入缺组 XML（{prefix}*.fugr.xml）——FM 签名无从恢复"
        )]);
    };
    let elems = crate::objects::walk_xml(group_xml);
    let mut fms: Vec<(String, String, String)> = Vec::new();
    let mut current: Option<(String, String, String)> = None;
    for e in &elems {
        if e.name == "item" && e.parents.last().map(String::as_str) == Some("FUNCTIONS") {
            if let Some(c) = current.take() {
                fms.push(c);
            }
            current = Some((String::new(), String::new(), String::new()));
        } else if e.name == "item" && e.parents.len() >= 2 {
            // item 结束由下一个 item/文档末尾处理——字段只在 FUNCTIONS/item 下收
        }
        if e.parent_is("item")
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
    let mut fm_problems = Vec::new();
    if fms.is_empty() {
        warnings.push("组 XML 无 FUNCTIONS 段（纯 include 组）——FM 步骤跳过".into());
    }
    for (fm, remote, short_text) in fms {
        let fm_file = format!("{prefix}{}.abap", crate::export::ns_token(&fm));
        let Some(src) = input.files.get(&fm_file) else {
            warnings.push(format!("FM {fm} 缺源文件 {fm_file}，跳过"));
            continue;
        };
        let rfc = remote == "R";
        let state = crate::objects::read_adt_object_state(adt, ObjectType::Function, &fm, group)
            .await
            .map_err(|e| vec![format!("FM {fm} 存在性探测失败: {}", e.message)])?;
        if !state.exists {
            let spec = crate::objects::CreateSpec {
                description: if short_text.is_empty() {
                    "imported via sap-for-agents /api/import/object".to_string()
                } else {
                    short_text.clone()
                },
                devclass: target.to_string(),
                transport: transport.map(|s| s.to_string()),
                software_component: None,
            };
            if let Err(e) =
                crate::objects::create_object(sys, ObjectType::Function, &fm, group, &spec).await
            {
                fm_problems.push(format!("FM {fm} 建壳失败: {}", e.message));
                continue;
            }
        }
        let written = crate::objects::write_object_source(
            sys,
            ObjectType::Function,
            &fm,
            group,
            src,
            transport,
            activate_flag,
            rfc,
            None,
        )
        .await;
        match written {
            Ok(w) => {
                if let Some(act) = &w.activated {
                    if !act.success {
                        fm_problems.push(format!("FM {fm} 激活失败: {}", act.problems.join("; ")));
                    }
                }
            }
            Err(e) => fm_problems.push(format!("FM {fm} 写源失败: {}", e.message)),
        }
    }
    *activated = "activated".into();
    if !fm_problems.is_empty() {
        return Err(fm_problems);
    }
    Ok(())
}

// ========================================================================
// 单测（fixtures 即真机规范：tests/fixtures/abapgit/ 是 A4H abapGit 序列化实测）
// ========================================================================

#[cfg(test)]
mod tests {
    use super::*;

    const CLAS_XML: &str = include_str!("../tests/fixtures/abapgit/zcl_sobj_demo.clas.xml");
    const TABL_XML: &str = include_str!("../tests/fixtures/abapgit/zsobj_demo.tabl.xml");
    const DDLS_XML: &str = include_str!("../tests/fixtures/abapgit/zsobj_demo_v.ddls.xml");
    const FUGR_XML: &str = include_str!("../tests/fixtures/abapgit/zsobj_fugr_demo.fugr.xml");
    const PROG_XML: &str = include_str!("../tests/fixtures/abapgit/zsobj_demo_prog_tmp.prog.xml");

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
            include_str!("../tests/fixtures/abapgit/zexcel_drawing_position.tabl.xml");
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
}
