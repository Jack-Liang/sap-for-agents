//! 单对象导入（v0.26 混合引擎批次）。
//!
//! `POST /api/import/object/{devclass}?overwrite=true&activate=true&dry_run=false&transport=&engine=native|abapgit`
//!
//! **native（默认，永远可用）**：解析输入 → 既有写管道（create-if-missing →
//! write → activate）→ 回读验证。走外部通道（RFC remote FM + ADT），网关写
//! 钩子（registry 自动注册、SDK 描述缓存失效）完整生效。
//!
//! **abapgit（可选，需系统装有 abapGit）**：classrun 直调
//! `zcl_abapgit_objects=>deserialize`（repo 驱动：new_offline →
//! set_files_remote → deserialize_checks 透传 + 覆盖决策全 yes → deserialize）。
//! 与 GUI「New Offline → Import」同一套代码——**进程内经典 API 全放行**
//! （组 include INSERT REPORT、类继承 SEO、MSAG 经典 DDIC、18 字符结构等
//! ADT 通道拒收的场景）。A4H 实证：ADT 409 "Select a shorter name" 的
//! ZEXCEL_S_STYLE_FONT(18 字符) 经此通道创建成功。覆盖决策（checks-overwrite）
//! 自动全 yes；包上已有 abapGit repo 时拒绝（避免重写用户 repo 远程文件态）；
//! 临时 repo 随建随删。绕过写钩子的代价：FUGR/func 导入后需
//! `POST /api/admin/reload` 刷新 SDK 描述缓存（响应带提示）。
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
    /// native（默认，网关自有写管道）| abapgit（直调系统内 abapGit deserialize）
    #[serde(default)]
    engine: Option<String>,
    /// abapgit 引擎子模式：files（默认，导入给定文件集）| pull（拉在线 repo
    /// 远端全量，GUI Pull 语义；入参文件集被忽略）
    #[serde(default)]
    mode: Option<String>,
    /// abapgit 引擎：反序列化时强制的 ABAP 语言版本（如 cloudDevelopment）。
    /// 云开发 flavor 的包只允许 cloudDevelopment，上游 .abapgit.xml 普遍缺省
    /// → 不设此参的对象激活报 DD_ABAP_LANG_VERS(013)。值经 ADT
    /// abaplanguageversions 端点可查。
    #[serde(default)]
    lang_version: Option<String>,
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
    allow_empty: bool,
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
    if files.is_empty() && !allow_empty {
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
        _ if ft("doma") => ObjectType::Domain,
        _ if ft("dtel") => ObjectType::DataElement,
        _ if ft("ttyp") => ObjectType::TableType,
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
    // ④ 通用回退（abapgit 引擎扩展族）：`{name}.{token}.xml` 的 token 能被
    //    ObjectType::parse 识别即认（msag 等；doma/dtel/ttyp 是结构编辑器
    //    对象、ObjectType 不含——批量场景走 classrun 直导脚本）
    for fname in input.files.keys() {
        if let Some(stem) = fname.strip_suffix(".xml") {
            if let Some((name, token)) = stem.rsplit_once('.') {
                if let Some(ot) = ObjectType::parse(token) {
                    return Ok(Identified {
                        obj_type: ot,
                        name: denamespace(name),
                        group: String::new(),
                    });
                }
            }
        }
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
// abapgit 引擎（v0.26.x 补课）：classrun 直调 deserialize
// ========================================================================
//
// 驱动链路与 GUI「New Offline → Import」一致（新版 abapGit API，A4H 实测）：
//   repo_srv=>get_instance → get_repo_from_package（有 repo 拒绝，保护用户态）
//   → new_offline → set_files_remote → deserialize_checks
//   → 覆盖决策全 yes（GUI 确认对话框的自动版）→ deserialize → delete repo。
// 实测纪律（内核怪癖逐个踩过）：
//   - 文件路径必须 `/src/`（默认起始目录；`/` 会成为孤儿文件被静默跳过）
//   - sha1 必填（`zcl_abapgit_hash=>sha1( iv_type = 'blob' iv_data = ... )`，
//     两参——省参形式被内核以「参数名不可省略」拒收）
//   - 方法结果一律声明变量 + 语句式赋值；`DATA x = method( )` 内联对这些
//     方法（is_optional 返回值形态）会被内核以「Unable to interpret =」拒绝
//   - 源行 ≤255 字符：base64 按 200 字符分块，一行一块
//   - 激活是 deserialize 内部尾步：跨引用未全在同一批时会 "Activation
//     cancelled"——对象已创建（inactive），靠后续激活收敛（脚本/finisher）

/// 模板头：声明 + @PAYLOAD@（pull 模式留空）+ repo 定位。
const ABAPGIT_HEAD: &str = r#"DATA lo_srv TYPE REF TO zif_abapgit_repo_srv.
DATA lo_repo TYPE REF TO zif_abapgit_repo.
DATA lv_own TYPE abap_bool VALUE abap_false.
DATA lt_files TYPE zif_abapgit_git_definitions=>ty_files_tt.
DATA ls_file LIKE LINE OF lt_files.
DATA lo_log TYPE REF TO zif_abapgit_log.
DATA ls_checks TYPE zif_abapgit_definitions=>ty_deserialize_checks.
DATA lv_b64 TYPE string.
DATA lt_b64 TYPE string_table.
DATA lv_st TYPE c LENGTH 2.
@PAYLOAD@
TRY.
    lo_srv = zcl_abapgit_repo_srv=>get_instance( ).
    lo_srv->get_repo_from_package( EXPORTING iv_package = '@PKG@' iv_ign_subpkg = abap_true
                                   IMPORTING ei_repo = lo_repo ev_reason = DATA(lv_reason) ).
"#;

/// 导入体（deserialize + 日志转储 + RESULT）。files/pull 两模式各自补
/// repo 定向段；覆盖决策（GUI 确认对话框）自动全 yes。
const ABAPGIT_IMPORT_AND_DUMP: &str = r#"    ls_checks = lo_repo->deserialize_checks( ).
    LOOP AT ls_checks-overwrite ASSIGNING FIELD-SYMBOL(<ow>).
      <ow>-decision = zif_abapgit_definitions=>c_yes.
    ENDLOOP.
    lo_log = lo_repo->create_new_log( 'sfa-import' ).
    lo_repo->deserialize( is_checks = ls_checks ii_log = lo_log ).
    lo_log->get_status( RECEIVING rv_status = lv_st ).
    out->write( |STATUS={ lv_st }| ).
    lo_log->get_messages( RECEIVING rt_msg = DATA(lt_msgs) ).
    LOOP AT lt_msgs INTO DATA(ls_msg).
      DATA(lo_s) = CAST cl_abap_structdescr( cl_abap_typedescr=>describe_by_data( ls_msg ) ).
      LOOP AT lo_s->components INTO DATA(ls_c).
        ASSIGN COMPONENT ls_c-name OF STRUCTURE ls_msg TO FIELD-SYMBOL(<f>).
        " 引用/表/结构组件内插字符串模板会 STRG dump（abapGit 日志消息携带
        " exception 引用字段，实证 STRG_ILLEGAL_DATA_TYPE 把 500 吃掉导入回执）
        " ——只回显标量类组件；TRY 兜底非可转文本类型
        IF sy-subrc = 0 AND ls_c-type_kind CN 'hdqruvj'.
          TRY.
              IF <f> IS NOT INITIAL.
                out->write( |M { ls_c-name }={ <f> }| ).
              ENDIF.
            CATCH cx_root.
          ENDTRY.
        ENDIF.
      ENDLOOP.
      out->write( '---' ).
    ENDLOOP.
    out->write( 'RESULT=OK' ).
"#;

/// 模板尾：异常上抛 + 自建 repo 清理（随建随删）。
const ABAPGIT_TAIL: &str = r#"    ENDIF.
  CATCH zcx_abapgit_exception INTO DATA(lx).
    out->write( |ERR={ lx->get_text( ) }| ).
  CATCH cx_root INTO DATA(lx2).
    out->write( |ERR={ lx2->get_text( ) }| ).
ENDTRY.
IF lv_own = abap_true AND lo_repo IS BOUND.
  TRY.
      lo_srv->delete( lo_repo ).
    CATCH cx_root INTO DATA(lx3).
      out->write( |WARN={ lx3->get_text( ) }| ).
  ENDTRY.
ENDIF.
"#;

/// files 模式体：无 repo→建离线临时 repo(随建随删)；有离线 repo→复用(GUI
/// Import-zip 语义)；有在线 repo→拒绝(保 git 绑定 repo 的远端态)。
const ABAPGIT_FILES_BODY: &str = r#"    IF lo_repo IS NOT BOUND.
      lo_repo = lo_srv->new_offline( iv_name = '@PKG@' iv_package = '@PKG@' ).
      lv_own = abap_true.
      lo_repo->set_files_remote( it_files = lt_files ).
      out->write( 'REPO=CREATED' ).
    ELSEIF lo_repo->is_offline( ) = abap_true.
      lo_repo->set_files_remote( it_files = lt_files ).
      out->write( 'REPO=REUSE' ).
    ELSE.
      out->write( 'ERR=REPO_ONLINE' ).
    ENDIF.
    IF lo_repo IS BOUND AND lo_repo->is_offline( ) = abap_true.
@DOT_BLOCK@
"#;

/// pull 模式体：要求包上已有在线 repo（GUI pull 语义）——refresh 拉远端
/// 全量后 deserialize，入参文件集被忽略。
const ABAPGIT_PULL_BODY: &str = r#"    IF lo_repo IS NOT BOUND.
      out->write( 'ERR=PULL_NO_REPO' ).
    ELSEIF lo_repo->is_offline( ) = abap_true.
      out->write( 'ERR=PULL_REPO_OFFLINE' ).
    ELSE.
      lo_repo->refresh( ).
      out->write( 'REPO=PULL' ).
    ENDIF.
    IF lo_repo IS BOUND AND lo_repo->is_offline( ) = abap_false.
@DOT_BLOCK@
"#;

/// 语言版本瞬态修补（pull 模式，`lang_version` 参数注入）：deserialize 开头
/// 的 `find_remote_dot_abapgit` 会用上游 .abapgit.xml 覆盖 repo dot 并 COMMIT
/// （上游普遍不带 ABAP_LANGUAGE_VERSION → 对象按 standard 建 → 云开发 SC 激活
/// 报 DD_ABAP_LANG_VERS(013)）。此处直接改 mt_remote 里的 dot 文件内容——
/// deserialize 内部的 set_dot_abapgit 落库的就是修补后的值。
const ABAPGIT_DOT_PATCH: &str = r#"      DATA lt_remote TYPE zif_abapgit_git_definitions=>ty_files_tt.
      DATA ls_dot LIKE LINE OF lt_remote.
      DATA lv_dot TYPE string.
      lo_repo->get_files_remote( RECEIVING rt_files = lt_remote ).
      READ TABLE lt_remote INTO ls_dot WITH KEY path = '/' filename = '.abapgit.xml'.
      IF sy-subrc = 0.
        lv_dot = cl_abap_codepage=>convert_from( ls_dot-data ).
        " 上游 .abapgit.xml 是 asx 仓文件形态（</DATA> 收尾）；持久化序列化
        " 形态（</DOT_ABAPGIT>）也兜底——两种锚点任一命中即注入
        REPLACE '</DOT_ABAPGIT>' IN lv_dot
          WITH '<ABAP_LANGUAGE_VERSION>@LANGVER@</ABAP_LANGUAGE_VERSION></DOT_ABAPGIT>'.
        IF sy-subrc <> 0.
          REPLACE '</DATA>' IN lv_dot
            WITH '<ABAP_LANGUAGE_VERSION>@LANGVER@</ABAP_LANGUAGE_VERSION></DATA>'.
        ENDIF.
        IF sy-subrc = 0.
          ls_dot-data = cl_abap_codepage=>convert_to( lv_dot ).
          ls_dot-sha1 = zcl_abapgit_hash=>sha1( iv_type = 'blob' iv_data = ls_dot-data ).
          MODIFY TABLE lt_remote FROM ls_dot.
          lo_repo->set_files_remote( it_files = lt_remote ).
          out->write( 'DOT=PATCHED' ).
        ELSE.
          out->write( 'WARN=dot patch: no anchor tag (neither DATA nor DOT_ABAPGIT)' ).
        ENDIF.
      ELSE.
        out->write( 'WARN=dot patch: no .abapgit.xml in remote' ).
      ENDIF.
"#;

/// files 模式的 dot 直设块（离线 repo 无上游 dot 覆盖问题，直接落库）。
const ABAPGIT_DOT_SET: &str = r#"      DATA lo_dot TYPE REF TO zcl_abapgit_dot_abapgit.
      lo_dot = lo_repo->get_dot_abapgit( ).
      lo_dot->set_abap_language_version( '@LANGVER@' ).
      lo_repo->set_dot_abapgit( lo_dot ).
      out->write( 'DOT=SET' ).
"#;

/// 组装 classrun 源码。`lang_version` 非空时注入语言版本修补块（pull=瞬态
/// 修上游 dot 文件；files=直设离线 repo dot——两者都在 deserialize 之前生效）。
fn abapgit_import_source(mode: &str, pkg: &str, payload: &str, lang_version: &str) -> String {
    let dot_block = if lang_version.is_empty() {
        String::new()
    } else if mode == "pull" {
        ABAPGIT_DOT_PATCH.replace("@LANGVER@", lang_version)
    } else {
        ABAPGIT_DOT_SET.replace("@LANGVER@", lang_version)
    };
    let body = if mode == "pull" {
        ABAPGIT_PULL_BODY
    } else {
        ABAPGIT_FILES_BODY
    };
    (ABAPGIT_HEAD.to_string() + body + ABAPGIT_IMPORT_AND_DUMP + ABAPGIT_TAIL)
        .replace("@DOT_BLOCK@", &dot_block)
        .replace("@PAYLOAD@", payload)
        .replace("@PKG@", pkg)
}

/// XML_STASH 内容的规范文件名（`{name}.{token}.xml`；上流生态 tabl 兼容
/// INTTAB 结构与透明表两种形态）。
fn canonical_xml_name(ident: &Identified) -> Option<String> {
    let token = match ident.obj_type {
        ObjectType::Class => "clas",
        ObjectType::Interface => "intf",
        ObjectType::Program => "prog",
        ObjectType::Table | ObjectType::Structure => "tabl",
        ObjectType::CdsView => "ddls",
        ObjectType::FunctionGroup => "fugr",
        ObjectType::Msag => "msag",
        ObjectType::Domain => "doma",
        ObjectType::DataElement => "dtel",
        ObjectType::TableType => "ttyp",
        _ => return None,
    };
    let lower = crate::export::ns_token(&ident.name);
    Some(format!("{lower}.{token}.xml"))
}

/// 文件名白名单（abapGit 命名形态）：小写化后仅 [a-z0-9_#.]/ ≤100 字符。
/// 这些名字会内嵌进 ABAP 字符串字面量——白名单即转义纪律。
fn sanitize_file_name(name: &str) -> Option<String> {
    let n = name.trim().to_lowercase();
    if n.is_empty() || n.len() > 100 {
        return None;
    }
    if !n
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '.' || c == '#')
    {
        return None;
    }
    Some(n)
}

/// 逐文件展开 ABAP 载荷（base64 分块 APPEND + ls_file 组装）。返回
/// (payload 源码, 文件名清单)；Err = 文件名不合法。
fn abapgit_import_payload(
    input: &InputSet,
    ident: &Identified,
) -> Result<(String, Vec<String>), RfcError> {
    use base64::Engine as _;
    let mut payload = String::new();
    let mut names = Vec::new();
    for (key, content) in input.files.iter() {
        let filename = if key == XML_STASH {
            canonical_xml_name(ident).ok_or_else(|| RfcError {
                code: -1,
                status: 422,
                message: format!(
                    "类型 {} 的独立 XML 导入未支持（缺规范文件名）",
                    type_name(ident.obj_type)
                ),
                key: "IMPORT_ABAPGIT_XML_UNSUPPORTED".into(),
            })?
        } else {
            sanitize_file_name(key).ok_or_else(|| RfcError {
                code: -1,
                status: 400,
                message: format!("文件名 \"{key}\" 不合法（需 [a-z0-9_.#]，≤100 字符）"),
                key: "IMPORT_ABAPGIT_FILENAME_INVALID".into(),
            })?
        };
        let b64 = base64::engine::general_purpose::STANDARD.encode(content.as_bytes());
        for chunk in b64.as_bytes().chunks(200) {
            payload.push_str(&format!(
                "APPEND |{}| TO lt_b64.\n",
                String::from_utf8_lossy(chunk)
            ));
        }
        payload.push_str(&format!(
            "CLEAR ls_file.\nls_file-path = '/src/'.\nls_file-filename = '{filename}'.\n\
             lv_b64 = concat_lines_of( table = lt_b64 ).\n\
             ls_file-data = cl_web_http_utility=>decode_x_base64( lv_b64 ).\n\
             ls_file-sha1 = zcl_abapgit_hash=>sha1( iv_type = 'blob' iv_data = ls_file-data ).\n\
             APPEND ls_file TO lt_files.\nCLEAR lv_b64. CLEAR lt_b64.\n"
        ));
        names.push(filename);
    }
    if names.is_empty() {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: "输入为空：无文件可导入".into(),
            key: "IMPORT_OBJECT_EMPTY".into(),
        });
    }
    Ok((payload, names))
}

/// 解析 classrun 输出（STATUS/M/ERR/WARN/RESULT 协议）。
/// 返回 (ok, log_status, log_lines, problems, warnings)。
fn parse_abapgit_import_output(
    output: &str,
) -> (bool, String, Vec<String>, Vec<String>, Vec<String>) {
    let mut ok = false;
    let mut status = String::new();
    let mut log_lines = Vec::new();
    let mut problems = Vec::new();
    let mut warnings = Vec::new();
    for line in output.lines() {
        let line = line.trim_end();
        if line == "RESULT=OK" {
            ok = true;
        } else if let Some(s) = line.strip_prefix("STATUS=") {
            status = s.to_string();
        } else if let Some(e) = line.strip_prefix("ERR=") {
            if !e.is_empty() {
                problems.push(e.to_string());
            }
        } else if let Some(w) = line.strip_prefix("WARN=") {
            if !w.is_empty() {
                warnings.push(format!(
                    "abapGit 临时 repo 清理失败（GUI 可见，可手删）: {w}"
                ));
            }
        } else if line == "REPO=REUSE" {
            warnings.push(
                "复用包上已有离线 abapGit repo（GUI 语义）：其远程文件集已替换为本次导入集".into(),
            );
        } else if let Some(m) = line.strip_prefix("M ") {
            if !m.trim().is_empty() && log_lines.len() < 200 {
                log_lines.push(m.to_string());
            }
        }
    }
    (ok, status, log_lines, problems, warnings)
}

/// abapgit 引擎导入。返回 (activated, log_lines)。
async fn import_via_abapgit(
    sys: &Arc<crate::systems::SystemHandle>,
    ident: &Identified,
    input: &InputSet,
    target: &str,
    lang_version: &str,
    warnings: &mut Vec<String>,
    problems: &mut Vec<String>,
) -> (String, Vec<String>) {
    let mut activated = "activation_failed".to_string();
    let (payload, _names) = match abapgit_import_payload(input, ident) {
        Ok(p) => p,
        Err(e) => {
            problems.push(e.message);
            return (activated, Vec::new());
        }
    };
    let source = abapgit_import_source("files", target, &payload, lang_version);
    let outcome =
        match crate::run::run_classrun(sys, &source, "$TMP", "zcl_sfa_imp", Some(600)).await {
            Ok(o) => o,
            Err(e) => {
                problems.push(format!("abapGit 临时类编排失败: {}", e.message));
                return (activated, Vec::new());
            }
        };
    if !outcome.ok {
        let detail = outcome
            .problems
            .first()
            .cloned()
            .unwrap_or_else(|| outcome.step.clone().unwrap_or_default());
        problems.push(format!("abapGit 临时类执行失败（{detail}）"));
        return (activated, Vec::new());
    }
    let output = outcome.output.unwrap_or_default();
    let (ok, _status, log_lines, mut probs, mut warns) = parse_abapgit_import_output(&output);
    problems.append(&mut probs);
    warnings.append(&mut warns);
    if ok {
        activated = "activated".into();
    } else if problems.iter().any(|p| p.contains("REPO_ONLINE")) {
        // 特殊形态：包上已有在线 repo（绑定 git）——保护用户态，不写入
        problems.retain(|p| !p.contains("REPO_ONLINE"));
        problems.push(
            "包上已有在线 abapGit repo（绑定 git 远端）：files 模式拒绝以保护 repo 态——拉取远端全量请用 mode=pull，写单对象请用 engine=native".into(),
        );
        activated = "failed".into();
    }
    if matches!(
        ident.obj_type,
        ObjectType::FunctionGroup | ObjectType::Function
    ) {
        warnings.push(
            "engine=abapgit 绕过网关写钩子：FM 签名若变更，请 POST /api/admin/reload 刷新 SDK 缓存"
                .into(),
        );
    }
    (activated, log_lines)
}

/// pull 模式：包上已有在线 repo → refresh 拉远端全量 → deserialize。
/// 这是 GUI「Pull」按钮的同款代码；入参文件集被忽略。
async fn import_via_abapgit_pull(
    sys: &Arc<crate::systems::SystemHandle>,
    target: &str,
    lang_version: &str,
    warnings: &mut Vec<String>,
    problems: &mut Vec<String>,
) -> (String, Vec<String>) {
    let mut activated = "failed".to_string();
    let source = abapgit_import_source("pull", target, "", lang_version);
    let outcome =
        match crate::run::run_classrun(sys, &source, "$TMP", "zcl_sfa_pul", Some(600)).await {
            Ok(o) => o,
            Err(e) => {
                problems.push(format!("abapGit 临时类编排失败: {}", e.message));
                return (activated, Vec::new());
            }
        };
    if !outcome.ok {
        let detail = outcome
            .problems
            .first()
            .cloned()
            .unwrap_or_else(|| outcome.step.clone().unwrap_or_default());
        problems.push(format!("abapGit 临时类执行失败（{detail}）"));
        return (activated, Vec::new());
    }
    let output = outcome.output.unwrap_or_default();
    let (ok, _status, log_lines, mut probs, mut warns) = parse_abapgit_import_output(&output);
    problems.append(&mut probs);
    warnings.append(&mut warns);
    if ok {
        activated = "activated".into();
    } else if problems.iter().any(|p| p.contains("PULL_NO_REPO")) {
        problems.retain(|p| !p.contains("PULL_NO_REPO"));
        problems.push(
            "包上没有在线 abapGit repo——pull 模式要求先存在绑定 git 远端的 repo（GUI New Online 或先建 repo）".into(),
        );
    } else if problems.iter().any(|p| p.contains("PULL_REPO_OFFLINE")) {
        problems.retain(|p| !p.contains("PULL_REPO_OFFLINE"));
        problems.push(
            "包上是离线 abapGit repo——pull 模式只适用于在线 repo；离线 repo 用默认 files 模式"
                .into(),
        );
    }
    (activated, log_lines)
}

// ========================================================================
// 处理器
// ========================================================================

#[derive(serde::Serialize)]
struct ImportObjectResponse {
    format: &'static str,
    /// native | abapgit
    engine: &'static str,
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
    /// activated | activation_failed | inactive | skipped | planned | not_needed | failed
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

    // ① 解析输入（三格式；JSON 同时给出 type/name 提示）。engine=abapgit
    //    的 pull 模式允许空 body（拉远端全量，文件集不读）
    let abapgit_pull = q.engine.as_deref() == Some("abapgit")
        && q.mode
            .as_deref()
            .unwrap_or("files")
            .eq_ignore_ascii_case("pull");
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
        normalize_input(raw, None, abapgit_pull)?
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
        normalize_input(raw, parsed.xml, abapgit_pull)?
    } else {
        // XML 纯文本（或未声明类型的 XML）
        normalize_input(Vec::new(), Some(body_text), abapgit_pull)?
    };

    // ② 识别（func → 解析组）
    let mut ident = if abapgit_pull {
        // pull 模式拉远端全量，单对象身份不参与逻辑（仅回显）
        match hint {
            Some((t, n)) => Identified {
                obj_type: t,
                name: n,
                group: String::new(),
            },
            None => Identified {
                obj_type: ObjectType::Package,
                name: "PULL".into(),
                group: String::new(),
            },
        }
    } else {
        identify(&input, hint)?
    };
    if matches!(ident.obj_type, ObjectType::Function) {
        ident.obj_type = ObjectType::FunctionGroup;
        ident.group = ident.name.clone();
    }
    if matches!(ident.obj_type, ObjectType::FunctionGroup) && ident.group.is_empty() {
        ident.group = ident.name.clone();
    }

    let sys = sap.arc();

    // 引擎分派：abapgit = 可选引擎（进程内经典 API）；native/auto = 网关自有
    let engine_req = q.engine.as_deref().unwrap_or("native").to_ascii_lowercase();
    match engine_req.as_str() {
        "native" | "auto" | "abapgit" => {}
        other => {
            return Err(RfcError {
                code: -1,
                status: 400,
                message: format!("未知 engine \"{other}\"（native | abapgit）"),
                key: "IMPORT_ENGINE_INVALID".into(),
            });
        }
    }
    if engine_req == "abapgit" {
        let mode = q.mode.as_deref().unwrap_or("files").to_ascii_lowercase();
        if !matches!(mode.as_str(), "files" | "pull") {
            return Err(RfcError {
                code: -1,
                status: 400,
                message: format!("未知 mode \"{mode}\"（files | pull）"),
                key: "IMPORT_MODE_INVALID".into(),
            });
        }
        return abapgit_engine_handler(
            sys,
            ident,
            input,
            &target,
            overwrite,
            dry_run,
            activate_flag,
            &mode,
            q.lang_version.as_deref().unwrap_or("").trim(),
        )
        .await;
    }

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
            engine: "native",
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
            engine: "native",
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
        engine: "native",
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

// ========================================================================
// abapgit 引擎编排（可选引擎；进程内经典 API 全放行）
// ========================================================================

/// 源码型主文件回读（clas/intf/prog 有对应 .abap 输入时）。
async fn abapgit_readback(
    sys: &Arc<crate::systems::SystemHandle>,
    ident: &Identified,
    input: &InputSet,
) -> Option<serde_json::Value> {
    let adt = sys.adt.as_ref()?;
    let main_suffix = match ident.obj_type {
        ObjectType::Class => ".clas.abap",
        ObjectType::Interface => ".intf.abap",
        ObjectType::Program => ".prog.abap",
        _ => return None,
    };
    let (_, want) = input
        .files
        .iter()
        .find(|(k, _)| k != &XML_STASH && k.to_lowercase().ends_with(main_suffix))?;
    let current = crate::objects::read_current_source(adt, ident.obj_type, &ident.name, "")
        .await
        .ok()?;
    let norm = crate::export::normalize_text;
    let matches = norm(&current) == norm(want);
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(current.as_bytes());
    Some(serde_json::json!({
        "matches_input": matches,
        "source_sha256": format!("{:x}", h.finalize()),
    }))
}

#[allow(clippy::too_many_arguments)]
async fn abapgit_engine_handler(
    sys: Arc<crate::systems::SystemHandle>,
    ident: Identified,
    input: InputSet,
    target: &str,
    overwrite: bool,
    dry_run: bool,
    activate_flag: bool,
    mode: &str,
    lang_version: &str,
) -> Result<axum::response::Response, RfcError> {
    let mut warnings: Vec<String> = Vec::new();
    let mut problems: Vec<String> = Vec::new();

    if sys.read_only {
        return Err(RfcError {
            code: -1,
            status: 409,
            message: "只读系统 classrun 不可用（临时类创建即写）——engine=abapgit 需可写系统；engine=native 永远可用".into(),
            key: "IMPORT_ENGINE_READONLY".into(),
        });
    }
    if !crate::export_object::abapgit_available(&sys).await {
        return Err(RfcError {
            code: -1,
            status: 409,
            message: "系统未检测到 abapGit（探测失败或未安装）——engine=abapgit 不可用；engine=native 永远可用".into(),
            key: "IMPORT_ENGINE_UNAVAILABLE".into(),
        });
    }
    if !activate_flag {
        warnings.push(
            "engine=abapgit 的激活是 deserialize 内部尾步（abapGit 语义），activate=false 不生效；跨引用未齐时会以 activation_failed 报出，对象已创建（inactive）".into(),
        );
    }

    // pull 模式：在线 repo 拉远端全量（GUI Pull 语义）——不探测单对象
    if mode == "pull" {
        warnings.push(
            "pull 模式：拉取在线 repo 的远端全量并反序列化（GUI Pull 语义），本次请求的文件集被忽略".into(),
        );
        if !lang_version.is_empty() {
            warnings.push(format!(
                "反序列化语言版本强制为 {lang_version}（瞬态修补上游 .abapgit.xml）"
            ));
        }
        let (activated, log_lines) =
            import_via_abapgit_pull(&sys, target, lang_version, &mut warnings, &mut problems).await;
        if !log_lines.is_empty() {
            warnings.push(format!("abapGit 日志: {}", log_lines.join(" | ")));
        }
        return Ok(axum::Json(ImportObjectResponse {
            format: "sap-for-agents-import-object/1",
            engine: "abapgit",
            dry_run,
            devclass: target.to_string(),
            overwrite,
            activate_flag,
            r#type: type_name(ident.obj_type),
            name: ident.name,
            group: none_if_empty(&ident.group),
            action: "pull".into(),
            activated,
            problems,
            warnings,
            readback: None,
        })
        .into_response());
    }

    // 存在性探测（容错：msag 等 ADT 读资源缺失时按不存在处理）
    let (probe_type, probe_name) = if matches!(ident.obj_type, ObjectType::FunctionGroup) {
        (ObjectType::FunctionGroup, ident.name.clone())
    } else {
        (ident.obj_type, ident.name.clone())
    };
    let mut exists = false;
    if let Some(adt) = sys.adt.as_ref() {
        match crate::objects::read_adt_object_state(adt, probe_type, &probe_name, &ident.group)
            .await
        {
            Ok(s) => exists = s.exists,
            Err(e) => warnings.push(format!("存在性探测失败（按不存在继续）: {}", e.message)),
        }
    }
    let action = if exists {
        if overwrite {
            "updated"
        } else {
            return Ok(axum::Json(ImportObjectResponse {
                format: "sap-for-agents-import-object/1",
                engine: "abapgit",
                dry_run,
                devclass: target.to_string(),
                overwrite,
                activate_flag,
                r#type: type_name(probe_type),
                name: ident.name.clone(),
                group: none_if_empty(&ident.group),
                action: "skipped_exists".into(),
                activated: "skipped".into(),
                problems: Vec::new(),
                warnings: vec!["overwrite=false 且对象已存在：跳过".into()],
                readback: None,
            })
            .into_response());
        }
    } else {
        "created"
    };
    if dry_run {
        return Ok(axum::Json(ImportObjectResponse {
            format: "sap-for-agents-import-object/1",
            engine: "abapgit",
            dry_run: true,
            devclass: target.to_string(),
            overwrite,
            activate_flag,
            r#type: type_name(probe_type),
            name: ident.name.clone(),
            group: none_if_empty(&ident.group),
            action: "planned".into(),
            activated: "planned".into(),
            problems: Vec::new(),
            warnings,
            readback: None,
        })
        .into_response());
    }

    let (activated, log_lines) = import_via_abapgit(
        &sys,
        &ident,
        &input,
        target,
        lang_version,
        &mut warnings,
        &mut problems,
    )
    .await;
    let readback = abapgit_readback(&sys, &ident, &input).await;
    if !log_lines.is_empty() {
        warnings.push(format!("abapGit 日志: {}", log_lines.join(" | ")));
    }
    warnings.push(format!(
        "abapGit 离线 repo 驱动（新建临时 repo 随建随删 / 复用包上已有离线 repo）；本次导入覆盖决策=全部 yes（{}）",
        type_name(probe_type)
    ));

    Ok(axum::Json(ImportObjectResponse {
        format: "sap-for-agents-import-object/1",
        engine: "abapgit",
        dry_run,
        devclass: target.to_string(),
        overwrite,
        activate_flag,
        r#type: type_name(probe_type),
        name: ident.name,
        group: none_if_empty(&ident.group),
        action: action.into(),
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

    /// abapgit 载荷展开：分块行 ≤255、路径 /src/、sha1 两参调用齐全。
    #[test]
    fn abapgit_payload_expansion() {
        let mut files = BTreeMap::new();
        let content = "x".repeat(1000); // > 200*4：保证多块 + 尾块
        files.insert("zfoo.clas.abap".to_string(), content.clone());
        let input = InputSet {
            files,
            has_xml: false,
        };
        let ident = Identified {
            obj_type: ObjectType::Class,
            name: "ZFOO".into(),
            group: String::new(),
        };
        let (payload, names) = abapgit_import_payload(&input, &ident).expect("应展开");
        assert_eq!(names, vec!["zfoo.clas.abap"]);
        assert!(payload.contains("ls_file-path = '/src/'."), "{payload}");
        assert!(
            payload.contains("zcl_abapgit_hash=>sha1( iv_type = 'blob' iv_data = ls_file-data )"),
            "{payload}"
        );
        for line in payload.lines() {
            assert!(line.chars().count() <= 255, "行超 255: {}", line.len());
        }
        // 1000B → base64 1336 字符 → 7 块
        assert_eq!(payload.matches("APPEND |").count(), 7);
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

    /// classrun 输出协议解析：RESULT/STATUS/ERR/WARN/M 行各归其位。
    #[test]
    fn parse_abapgit_import_output_protocol() {
        let output =
            "STATUS=S\nM TEXT=Object ZFOO imported\n---\nERR=\nWARN=repo cleanup\nRESULT=OK\n";
        let (ok, status, log_lines, problems, warnings) = parse_abapgit_import_output(output);
        assert!(ok);
        assert_eq!(status, "S");
        assert_eq!(log_lines, vec!["TEXT=Object ZFOO imported".to_string()]);
        assert!(problems.is_empty(), "空 ERR= 行不算 problem: {problems:?}");
        assert_eq!(
            warnings,
            vec!["abapGit 临时 repo 清理失败（GUI 可见，可手删）: repo cleanup".to_string()]
        );
    }

    /// 模板组装：files/pull 两模式都无残留占位符，花括号字符串原样保留。
    #[test]
    fn abapgit_template_placeholders() {
        let files_src = abapgit_import_source("files", "ZPKG", "APPEND |a| TO lt_b64.", "");
        assert!(!files_src.contains("@PAYLOAD@"));
        assert!(!files_src.contains("@PKG@"));
        assert!(files_src.contains("'ZPKG'"));
        assert!(files_src.contains("zif_abapgit_git_definitions=>ty_files_tt"));
        assert!(files_src.contains("REPO=CREATED"));
        assert!(files_src.contains("ERR=REPO_ONLINE"));
        // format! 会炸的花括号必须原样保留（与导出同款纪律）
        assert!(files_src.contains("|M { ls_c-name }={ <f> }|"));
        let pull_src = abapgit_import_source("pull", "ZPKG", "", "");
        let patched = abapgit_import_source("pull", "ZPKG", "", "cloudDevelopment");
        assert!(patched.contains("DOT=PATCHED"), "{patched}");
        assert!(patched.contains("<ABAP_LANGUAGE_VERSION>cloudDevelopment</ABAP_LANGUAGE_VERSION>"));
        assert!(
            !files_src.contains("DOT=SET"),
            "files 无 lang_version 不注入"
        );
        let files_patched = abapgit_import_source("files", "ZPKG", "", "cloudDevelopment");
        assert!(files_patched.contains("DOT=SET"));
        assert!(pull_src.contains("lo_repo->refresh( )"));
        assert!(pull_src.contains("ERR=PULL_NO_REPO"));
        assert!(!pull_src.contains("set_files_remote"));
        // 两模式共享尾巴：异常上抛 + 自建 repo 清理
        assert!(files_src.contains("lo_srv->delete( lo_repo )"));
        assert!(pull_src.contains("lo_srv->delete( lo_repo )"));
    }
}
