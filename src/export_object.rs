//! 单对象 abapGit 导出（v0.26 混合引擎批次）。
//!
//! `GET /api/export/object/{type}/{*name}?format=json|zip|xml&engine=auto|abapgit|native`
//!
//! - **abapgit 引擎**：classrun 直调系统内已装 abapGit 的
//!   `zcl_abapgit_objects=>serialize`——返回的就是 abapGit 自己产出的序列化
//!   （字节级完美，类型覆盖 = abapGit 支持的全部 100+ 种）。临时类随建随删，
//!   SAP 端零开发零残留。运行时零依赖：未装 abapGit 的系统自动回退 native。
//! - **native 引擎**：网关自有读取（ADT 源码 + RFC 元数据），全部源码型类型
//!   可用；元数据 XML 按 src/abapgit_xml.rs 的移植进度尽力生成（v1: ddls），
//!   缺口显式 warnings，不静默。
//! - `func` 入参自动解析函数组，两引擎都产出整组文件集（abapGit 语义：FM
//!   签名内联在组 XML 的 FUNCTIONS 段）。
//! - 传输协议（实测纪律）：文件内容经 base64(xstring) 回传——classrun 输出
//!   通道对 `&` 做 XML 实体转义（A4H 实证 `&&`→`&amp;&amp;`），base64 字母表
//!   不可转义，网关侧解码即得原始字节；`BYTES=` 头逐文件校验。
//! - 引擎探测按系统缓存（命中永久，未装负缓存 10 分钟）。

use crate::error::RfcError;
use crate::objects::{tadir_key_of, ObjectType};
use crate::systems::Sap;
use axum::response::IntoResponse;
use base64::Engine as _;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

// ========================================================================
// 路由
// ========================================================================

pub fn router() -> axum::Router<crate::runtime::SharedState> {
    axum::Router::new().route(
        "/api/export/object/{otype}/{*name}",
        axum::routing::get(export_object_handler),
    )
}

#[derive(serde::Deserialize, Default)]
struct ExportObjectQuery {
    /// json（默认，agent 免解压）| zip（abapGit 布局文件集）| xml（仅主 XML 文本）
    format: Option<String>,
    /// auto（默认，探测决定）| abapgit | native
    engine: Option<String>,
}

// ========================================================================
// classrun 传输协议（与 scripts/capture_abapgit_fixtures.py 同款）
// ========================================================================

/// serialize 模板。占位符用 @XXX@ 替换而非 format!——ABAP 字符串模板里的
/// `{ }` 与 format! 冲突（采集脚本踩过同一个坑）。
const SERIALIZE_TEMPLATE: &str = "DATA ls_item TYPE zif_abapgit_definitions=>ty_item.\n\
ls_item-obj_type = '@OBJ_TYPE@'.\n\
ls_item-obj_name = '@OBJ_NAME@'.\n\
TRY.\n\
  DATA(ls_res) = zcl_abapgit_objects=>serialize( is_item = ls_item io_i18n_params = zcl_abapgit_i18n_params=>new( ) ).\n\
  LOOP AT ls_res-files INTO DATA(ls_file).\n\
    out->write( '===BEGIN_FILE===' ).\n\
    out->write( |PATH={ ls_file-path }| ).\n\
    out->write( |NAME={ ls_file-filename }| ).\n\
    out->write( |BYTES={ xstrlen( ls_file-data ) }| ).\n\
    out->write( cl_web_http_utility=>encode_x_base64( ls_file-data ) ).\n\
    out->write( '===END_FILE===' ).\n\
  ENDLOOP.\n\
CATCH zcx_abapgit_exception INTO DATA(lx).\n\
  out->write( |ERR={ lx->get_text( ) }| ).\n\
ENDTRY.";

const PROBE_TEMPLATE: &str = "TRY.\n\
  cl_abap_classdescr=>describe_by_name( 'ZCL_ABAPGIT_OBJECTS' ).\n\
  out->write( 'OK' ).\n\
CATCH cx_root.\n\
  out->write( 'NO' ).\n\
ENDTRY.";

/// 探测负缓存 TTL：未装 abapGit 的系统每次导出都重探太吵，装了之后要等重启
/// 又太钝——10 分钟是两边都过得去的折中。
const PROBE_NEGATIVE_TTL: Duration = Duration::from_secs(600);

/// 探测结果缓存：key = 系统名；true 永久缓存（库不会消失），false 带 TTL。
static PROBE_CACHE: Mutex<Option<HashMap<String, (bool, Instant)>>> = Mutex::new(None);

/// abapGit 序列化产物中的一个文件。
#[derive(Debug, Clone, Serialize)]
pub struct ExportedFile {
    /// zip 相对路径（含 `src/{包目录}/` 前缀）
    pub path: String,
    pub content: String,
    pub bytes: usize,
    pub sha256: String,
}

/// 引擎探测（每系统缓存；只读系统直接 false——classrun 即写，只读语义禁用）。
pub(crate) async fn abapgit_available(sys: &std::sync::Arc<crate::systems::SystemHandle>) -> bool {
    if sys.read_only {
        return false;
    }
    {
        let cache = PROBE_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((ok, at)) = cache.as_ref().and_then(|m| m.get(&sys.name)) {
            if *ok || at.elapsed() < PROBE_NEGATIVE_TTL {
                return *ok;
            }
        }
    }
    let ok =
        match crate::run::run_classrun(sys, PROBE_TEMPLATE, "$TMP", "zcl_sfa_probe", None).await {
            Ok(o) => o.ok && o.output.as_deref().unwrap_or("").trim().ends_with("OK"),
            Err(_) => false,
        };
    let mut cache = PROBE_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let map = cache.get_or_insert_with(HashMap::new);
    map.insert(sys.name.clone(), (ok, Instant::now()));
    ok
}

/// abapGit 序列化产物（原始文件名 + 文本内容）。序列化器给的起始目录恒为
/// "/"（包文件夹由网关补全），不保留。
struct AbapGitRawFile {
    filename: String,
    content: String,
}

/// 解析 serialize 的 classrun 输出（boundary + base64 行协议）。
/// 返回 (files, err)；err = 序列化器抛出的 zcx_abapgit_exception 文本。
fn parse_serialize_output(output: &str) -> (Vec<AbapGitRawFile>, Option<String>) {
    use base64::engine::general_purpose::STANDARD as B64;
    let mut files = Vec::new();
    let mut err = None;
    let mut lines = output.lines().peekable();
    let mut err_parts = String::new();
    while let Some(line) = lines.next() {
        match line.trim_end() {
            "===BEGIN_FILE===" => {
                let path = lines
                    .next()
                    .unwrap_or("")
                    .strip_prefix("PATH=")
                    .unwrap_or("");
                let filename = lines
                    .next()
                    .unwrap_or("")
                    .strip_prefix("NAME=")
                    .unwrap_or("")
                    .to_string();
                // BYTES 头：逐文件校验（转义/截断类的通道噪声在这里现形）
                let declared: usize = lines
                    .next()
                    .unwrap_or("")
                    .strip_prefix("BYTES=")
                    .and_then(|v| v.trim().parse().ok())
                    .unwrap_or(0);
                let mut b64 = String::new();
                for inner in lines.by_ref() {
                    if inner.trim_end() == "===END_FILE===" {
                        break;
                    }
                    b64.push_str(inner.trim());
                }
                match B64.decode(b64.as_bytes()) {
                    Ok(raw) => {
                        if declared != 0 && raw.len() != declared {
                            err_parts.push_str(&format!(
                                "{path}{filename}: 字节数不符（声明 {declared}，实收 {}）——传输通道异常\n",
                                raw.len()
                            ));
                        }
                        files.push(AbapGitRawFile {
                            filename,
                            content: String::from_utf8_lossy(&raw).into_owned(),
                        });
                    }
                    Err(e) => {
                        err_parts.push_str(&format!("{path}{filename}: base64 解码失败 {e}\n"))
                    }
                }
            }
            other if other.starts_with("ERR=") => {
                err = Some(other[4..].to_string());
            }
            _ => {}
        }
    }
    if !err_parts.is_empty() {
        // 字节校验失败比序列化异常更严重：两者都上报时拼在一起
        err = Some(match err {
            Some(e) => format!("{e}\n{err_parts}"),
            None => err_parts,
        });
    }
    (files, err)
}

/// 探测缓存的只读快照（/api/systems 卡片用；None = 尚未探测过）。
/// 刻意不在卡片请求里现场探测——classrun 每系统 2-4s，卡片必须保持瞬时。
pub(crate) fn probe_cached(system: &str) -> Option<bool> {
    let cache = PROBE_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    cache
        .as_ref()
        .and_then(|m| m.get(system))
        .filter(|(ok, at)| *ok || at.elapsed() < PROBE_NEGATIVE_TTL)
        .map(|(ok, _)| *ok)
}

/// classrun 直调 `zcl_abapgit_objects=>serialize`。
async fn serialize_via_abapgit(
    sys: &std::sync::Arc<crate::systems::SystemHandle>,
    r3tr_type: &str,
    obj_name: &str,
) -> Result<Vec<AbapGitRawFile>, RfcError> {
    let source = SERIALIZE_TEMPLATE
        .replace("@OBJ_TYPE@", r3tr_type)
        .replace("@OBJ_NAME@", obj_name);
    let outcome = crate::run::run_classrun(sys, &source, "$TMP", "zcl_sfa_exp", Some(120)).await?;
    if !outcome.ok {
        let detail = outcome
            .problems
            .first()
            .cloned()
            .unwrap_or_else(|| outcome.step.clone().unwrap_or_default());
        return Err(RfcError {
            code: -1,
            status: 502,
            message: format!("abapGit 序列化临时类编排失败（{detail}）"),
            key: "ABAPGIT_ENGINE_FAILED".into(),
        });
    }
    let output = outcome.output.unwrap_or_default();
    let (files, err) = parse_serialize_output(&output);
    if let Some(e) = err {
        // 序列化器业务异常（类型不支持/对象不存在/读取失败）——原样透传
        return Err(RfcError {
            code: -1,
            status: 422,
            message: format!("abapGit 序列化失败: {e}"),
            key: "ABAPGIT_SERIALIZE_FAILED".into(),
        });
    }
    if files.is_empty() {
        return Err(RfcError {
            code: -1,
            status: 502,
            message: "abapGit 序列化返回空文件集（输出解析失败或序列化器无产出）".into(),
            key: "ABAPGIT_SERIALIZE_EMPTY".into(),
        });
    }
    Ok(files)
}

// ========================================================================
// native 引擎（网关自有读取；abapGit 文件命名，尽力形状 + 显式缺口）
// ========================================================================

/// native 文件命名（abapGit 正典）：None = 该类型 native 不支持。
fn native_file_stem(obj_type: ObjectType, name: &str, group: &str) -> Option<String> {
    let lower = crate::export::ns_token(name);
    let lower_group = crate::export::ns_token(group);
    Some(match obj_type {
        ObjectType::Program => format!("{lower}.prog.abap"),
        ObjectType::Include if group.trim().is_empty() => format!("{lower}.incl.abap"),
        ObjectType::Include => format!("{lower_group}.fugr.{lower}.abap"),
        ObjectType::Class => format!("{lower}.clas.abap"),
        ObjectType::Interface => format!("{lower}.intf.abap"),
        ObjectType::CdsView => format!("{lower}.ddls.asddls"),
        ObjectType::Table => format!("{lower}.tabl.ddl"),
        ObjectType::Structure => format!("{lower}.stru.ddl"),
        _ => return None,
    })
}

/// native 导出：源码文件（+ ddls 的最小元数据 XML；其余缺口显式 warning）。
async fn native_export(
    sys: &std::sync::Arc<crate::systems::SystemHandle>,
    obj_type: ObjectType,
    name: &str,
    group: &str,
) -> Result<(Vec<AbapGitRawFile>, Vec<String>), RfcError> {
    let adt = sys.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
    let mut warnings = Vec::new();
    let mut files = Vec::new();
    match obj_type {
        ObjectType::FunctionGroup => {
            // 组成员枚举走 REPOSITORY_ENVIRONMENT_SET_RFC（ENLFDIR 表池表拒读）
            let sys2 = Arc::clone(sys);
            let includes = crate::runtime::run_blocking(Arc::clone(sys), {
                let name = name.to_string();
                move |conn| crate::discovery::read_group_includes(&sys2.meta, conn, &name)
            })
            .await?;
            for inc in includes {
                let content =
                    crate::objects::read_current_source(adt, ObjectType::Include, &inc, name).await;
                match content {
                    Ok(c) => files.push(AbapGitRawFile {
                        filename: format!(
                            "{}.fugr.{}",
                            crate::export::ns_token(name),
                            crate::export::ns_token(&inc)
                        ),
                        content: crate::export::normalize_text(&c),
                    }),
                    Err(e) => {
                        warnings.push(format!("组 include {inc} 源码读取失败: {}", e.message))
                    }
                }
            }
            warnings.push(
                "native 引擎不含 FM 签名（组 XML 的 FUNCTIONS 段）——FM↔include 映射经 RFC 不可得；完整组请用 engine=abapgit".into(),
            );
        }
        _ => {
            let content = crate::objects::read_current_source(adt, obj_type, name, group).await?;
            let stem = native_file_stem(obj_type, name, group).ok_or_else(|| RfcError {
                code: -1,
                status: 422,
                message: "native 引擎不支持该类型（请用 engine=abapgit）".into(),
                key: "EXPORT_NATIVE_UNSUPPORTED".into(),
            })?;
            files.push(AbapGitRawFile {
                filename: stem,
                content: crate::export::normalize_text(&content),
            });
            // 元数据 XML（v1: 仅 ddls——唯一能在网关侧完整重建的族）
            match obj_type {
                ObjectType::CdsView => {
                    let desc = crate::objects::read_adt_object_state(adt, obj_type, name, group)
                        .await
                        .map(|s| s.description)
                        .unwrap_or_default();
                    files.push(AbapGitRawFile {
                        filename: format!("{}.ddls.xml", crate::export::ns_token(name)),
                        content: crate::abapgit_xml::ddls_xml(
                            name,
                            desc.as_str(),
                        ),
                    });
                }
                ObjectType::Table => warnings.push(
                    "native 形态为 ADT DDL 源（.tabl.ddl）；abapGit 生态的 DDIC XML 需 engine=abapgit".into(),
                ),
                ObjectType::Structure => warnings.push(
                    "native 形态为 ADT DDL 源（.stru.ddl）；abapGit 生态的 DDIC XML 需 engine=abapgit".into(),
                ),
                ObjectType::Class | ObjectType::Interface | ObjectType::Program => warnings.push(
                    "native 仅主源码（本地类/测试类/文本元素 TPOOL 未含）；完整序列化请用 engine=abapgit".into(),
                ),
                _ => {}
            }
        }
    }
    Ok((files, warnings))
}

// ========================================================================
// 处理器
// ========================================================================

#[derive(Serialize)]
struct ExportObjectResponse {
    format: &'static str,
    engine: &'static str,
    r#type: String,
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    group: Option<String>,
    /// 对象实际所在包（TADIR）
    package: String,
    /// zip 相对路径的目录前缀
    folder: String,
    files: Vec<ExportedFile>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    warnings: Vec<String>,
    /// 复用 /api/objects/{type}/{name}/meta 的响应体（存在/作者/活跃态…）
    meta: serde_json::Value,
}

async fn export_object_handler(
    sap: Sap,
    axum::extract::Path((otype, name)): axum::extract::Path<(String, String)>,
    axum::extract::Query(q): axum::extract::Query<ExportObjectQuery>,
) -> Result<axum::response::Response, RfcError> {
    let name = name.trim_start_matches('/').trim().to_uppercase();
    if name.is_empty() {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: "对象名必填（URL 段 {name}）".into(),
            key: "EXPORT_OBJECT_NAME_REQUIRED".into(),
        });
    }
    let obj_type = ObjectType::parse(&otype).ok_or_else(|| RfcError {
        code: -1,
        status: 400,
        message: format!(
            "未知对象类型 \"{otype}\"（支持 prog/incl/class/intf/func/fugr/cds/ddls/tabl/stru 等）"
        ),
        key: "EXPORT_OBJECT_TYPE_INVALID".into(),
    })?;
    if matches!(obj_type, ObjectType::Package) {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: "包导出走 GET /api/export/package/{devclass}（整包语义）".into(),
            key: "EXPORT_OBJECT_PACKAGE_HINT".into(),
        });
    }

    let sys = sap.arc();

    // func → 解析组，按 FUGR 语义操作（abapGit：FM 签名内联于组 XML）。
    // work_name = TADIR/序列化/meta 的工作对象名（func→组名）；响应 name 保留入参。
    let mut group = String::new();
    let mut work_name = name.clone();
    let work_type = match obj_type {
        ObjectType::Function => {
            // resolve_function_group 返回 Result<String>，组不可得自带 404 错误
            let sys_fg = Arc::clone(&sys);
            let g = crate::runtime::run_blocking(Arc::clone(&sys), {
                let name = name.clone();
                move |conn| crate::discovery::resolve_function_group(&sys_fg.meta, conn, &name)
            })
            .await?;
            group = g.clone();
            work_name = g;
            ObjectType::FunctionGroup
        }
        other => other,
    };

    // 引擎决策（显式请求如实执行；auto 依探测/只读语义回退）
    let engine_req = q.engine.as_deref().unwrap_or("auto").to_ascii_lowercase();
    if !matches!(engine_req.as_str(), "auto" | "abapgit" | "native") {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: format!("未知 engine \"{engine_req}\"（auto | abapgit | native）"),
            key: "EXPORT_ENGINE_INVALID".into(),
        });
    }
    let mut warnings: Vec<String> = Vec::new();
    let engine = if engine_req == "abapgit" && sys.read_only {
        return Err(RfcError {
            code: -1,
            status: 409,
            message: "只读系统 classrun 不可用（临时类创建即写）——engine=abapgit 需可写系统；engine=native 永远可用".into(),
            key: "EXPORT_ENGINE_READONLY".into(),
        });
    } else if engine_req == "auto" && sys.read_only {
        warnings.push("只读系统：abapgit 引擎（classrun）不可用，已回退 native".into());
        "native"
    } else if engine_req == "abapgit" || (engine_req == "auto" && abapgit_available(&sys).await) {
        "abapgit"
    } else {
        if engine_req == "auto" {
            warnings.push("系统未检测到 abapGit（或探测失败）：已回退 native 引擎".into());
        }
        "native"
    };

    // TADIR：实际包 + 作者（abapGit 文件夹逻辑需要包名）
    let (r3tr, tadir_name) = tadir_key_of(work_type, &work_name, &group);
    let sys_tadir = Arc::clone(&sys);
    let tadir = crate::runtime::run_blocking(Arc::clone(&sys), {
        let r3tr = r3tr.to_string();
        let tadir_name = tadir_name.clone();
        move |conn| crate::discovery::read_tadir_one(&sys_tadir.meta, conn, &r3tr, &tadir_name)
    })
    .await?
    .ok_or(RfcError {
        code: -1,
        status: 404,
        message: format!("对象不存在（TADIR 无 R3TR {r3tr} 行）: {tadir_name}"),
        key: "OBJECT_NOT_FOUND".into(),
    })?;
    let package = tadir.devclass.clone();

    let raw_files: Vec<AbapGitRawFile>;
    if engine == "abapgit" {
        raw_files = serialize_via_abapgit(&sys, r3tr, &tadir_name).await?;
    } else {
        let (files, ws) = native_export(&sys, work_type, &work_name, &group).await?;
        raw_files = files;
        warnings.extend(ws);
    }

    // abapGit 路径补全：序列化器给起始目录（"/"），网关补包文件夹
    let folder = format!("src/{}/", crate::export::package_folder(&package));
    let mut files = Vec::with_capacity(raw_files.len());
    for f in raw_files {
        let bytes_len = f.content.len();
        let mut hasher = Sha256::new();
        hasher.update(f.content.as_bytes());
        let sha = format!("{:x}", hasher.finalize());
        files.push(ExportedFile {
            path: format!("{folder}{}", f.filename),
            content: f.content,
            bytes: bytes_len,
            sha256: sha,
        });
    }

    let format_req = q.format.as_deref().unwrap_or("json").to_ascii_lowercase();
    let meta = crate::export::read_object_meta(
        Arc::clone(&sys),
        work_type,
        &work_name,
        if group.is_empty() {
            None
        } else {
            Some(group.clone())
        },
    )
    .await?;
    let resp = ExportObjectResponse {
        format: "sap-for-agents-object-export/1",
        engine,
        r#type: work_type_manifest_name(work_type),
        // func 入口保留 FM 名（group 字段带组名）；其余即工作对象名
        name: if matches!(obj_type, ObjectType::Function) {
            name.clone()
        } else {
            work_name.clone()
        },
        group: if group.is_empty() {
            None
        } else {
            Some(group.clone())
        },
        package: package.clone(),
        folder: folder.clone(),
        files,
        warnings,
        meta,
    };
    match format_req.as_str() {
        "json" => Ok(axum::Json(resp).into_response()),
        "zip" => {
            let mut out = Vec::new();
            {
                let mut w = zip::ZipWriter::new(std::io::Cursor::new(&mut out));
                let opts = zip::write::SimpleFileOptions::default()
                    .compression_method(zip::CompressionMethod::Deflated);
                for f in &resp.files {
                    w.start_file(f.path.clone(), opts).map_err(|e| RfcError {
                        code: -1,
                        status: 500,
                        message: format!("zip 组装失败: {e}"),
                        key: "EXPORT_ZIP_FAILED".into(),
                    })?;
                    std::io::Write::write_all(&mut w, f.content.as_bytes()).map_err(|e| {
                        RfcError {
                            code: -1,
                            status: 500,
                            message: format!("zip 写入失败: {e}"),
                            key: "EXPORT_ZIP_FAILED".into(),
                        }
                    })?;
                }
                w.finish().map_err(|e| RfcError {
                    code: -1,
                    status: 500,
                    message: format!("zip 收尾失败: {e}"),
                    key: "EXPORT_ZIP_FAILED".into(),
                })?;
            }
            let disposition = format!(
                "attachment; filename=\"{}.zip\"",
                crate::export::ns_token(&tadir_name)
            );
            Ok((
                [
                    ("Content-Type", "application/zip"),
                    ("Content-Disposition", disposition.as_str()),
                ],
                out,
            )
                .into_response())
        }
        "xml" => {
            // 主 XML：{name}.{token}.xml（fugr = {group}.fugr.xml）
            let lower = crate::export::ns_token(&tadir_name);
            let want = match work_type {
                ObjectType::FunctionGroup => format!("{lower}.fugr.xml"),
                ObjectType::CdsView => format!("{lower}.ddls.xml"),
                ObjectType::Table => format!("{lower}.tabl.xml"),
                other => {
                    let token = r3tr_token(other);
                    format!("{lower}.{token}.xml")
                }
            };
            resp.files
                .iter()
                .find(|f| f.path.ends_with(&want))
                .map(|f| {
                    (
                        [("Content-Type", "text/plain; charset=utf-8")],
                        f.content.clone(),
                    )
                        .into_response()
                })
                .ok_or(RfcError {
                    code: -1,
                    status: 422,
                    message: format!(
                        "engine={engine} 未产出主 XML（{want}）——native 仅 ddls 生成元数据 XML；需要完整 XML 请用 engine=abapgit"
                    ),
                    key: "EXPORT_XML_UNAVAILABLE".into(),
                })
        }
        other => Err(RfcError {
            code: -1,
            status: 400,
            message: format!("未知 format \"{other}\"（json | zip | xml）"),
            key: "EXPORT_FORMAT_INVALID".into(),
        }),
    }
}

/// 单对象响应里的 type 字段（与包级清单同词汇）。
fn work_type_manifest_name(t: ObjectType) -> String {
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

/// abapGit 文件名 token（xml 模式匹配用）。
fn r3tr_token(t: ObjectType) -> &'static str {
    match t {
        ObjectType::Program => "prog",
        ObjectType::Include => "incl",
        ObjectType::Class => "clas",
        ObjectType::Interface => "intf",
        ObjectType::CdsView => "ddls",
        ObjectType::Table => "tabl",
        ObjectType::Structure => "stru",
        _ => "obj",
    }
}

// ========================================================================
// 单测（纯函数可单测；FFI-free）
// ========================================================================

#[cfg(test)]
mod tests {
    use super::*;

    /// 三文件 happy path：base64 解码 + BYTES 校验 + PATH/NAME 提取。
    /// 样例输出取自 A4H 真机 classrun（ZCL_SOBJ_DEMO 探针）。
    #[test]
    fn parse_happy_path_three_files() {
        use base64::engine::general_purpose::STANDARD as B64;
        let content = "CLASS zcl_x DEFINITION.\nENDCLASS.";
        let b64 = B64.encode(content);
        let bytes = content.len();
        let xml_content = "<?xml?>";
        let xml_b64 = B64.encode(xml_content);
        let output = format!(
            "===BEGIN_FILE===\nPATH=/\nNAME=zcl_x.clas.abap\nBYTES={bytes}\n{b64}\n===END_FILE===\n\
===BEGIN_FILE===\nPATH=/\nNAME=zcl_x.clas.xml\nBYTES={}\n{xml_b64}\n===END_FILE===\n",
            xml_content.len()
        );
        let (files, err) = parse_serialize_output(&output);
        assert!(err.is_none(), "{err:?}");
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].filename, "zcl_x.clas.abap");
        assert_eq!(files[0].content, content);
        assert_eq!(files[1].filename, "zcl_x.clas.xml");
    }

    /// BYTES 与实收不符 → 记入 err（通道噪声现形）。
    #[test]
    fn parse_byte_count_mismatch_surfaces() {
        use base64::engine::general_purpose::STANDARD as B64;
        let b64 = B64.encode("abc");
        let output =
            format!("===BEGIN_FILE===\nPATH=/\nNAME=x.abap\nBYTES=99\n{b64}\n===END_FILE===\n");
        let (files, err) = parse_serialize_output(&output);
        assert_eq!(files.len(), 1);
        let err = err.expect("字节不符必须上抛");
        assert!(err.contains("字节数不符"), "{err}");
        assert!(err.contains("99"), "{err}");
    }

    /// zcx_abapgit_exception → ERR= 行（类型不支持/对象不存在）。
    #[test]
    fn parse_err_line() {
        let output = "ERR=Object ZCL_MISSING does not exist\n";
        let (files, err) = parse_serialize_output(output);
        assert!(files.is_empty());
        assert_eq!(err.as_deref(), Some("Object ZCL_MISSING does not exist"));
    }

    /// 空输出 → 无文件无错误（上层判空兜底）。
    #[test]
    fn parse_empty_output() {
        let (files, err) = parse_serialize_output("");
        assert!(files.is_empty());
        assert!(err.is_none());
    }

    /// 序列化模板占位符替换（@OBJ_TYPE@/@OBJ_NAME@）。
    #[test]
    fn serialize_template_placeholders() {
        let source = SERIALIZE_TEMPLATE
            .replace("@OBJ_TYPE@", "CLAS")
            .replace("@OBJ_NAME@", "ZCL_X");
        assert!(source.contains("'CLAS'"), "{source}");
        assert!(source.contains("'ZCL_X'"), "{source}");
        assert!(!source.contains("@OBJ_TYPE@"));
        // ABAP 字符串模板的花括号必须原样保留（format! 会炸的坑）
        assert!(source.contains("|PATH={ ls_file-path }|"));
    }
}
