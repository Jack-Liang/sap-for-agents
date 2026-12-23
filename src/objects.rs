//! ABAP 对象写入编排：**锁 → 写源码 → 解锁 → 激活** 在一次网关请求内完成。
//!
//! 这是 ADT 写入的正确形态（vsp / abapfs 双重实证）：ADT 的编辑锁绑定
//! ABAP 会话（`sap-contextid`），跨 HTTP 请求持锁必然失效——所以 lockHandle
//! 绝不暴露给调用方，编排端点内部串行完成全部步骤。
//!
//! 对象类型与资源（ADT URL 模式，vsp 真机校准）：
//! - 程序/报表：`programs/programs/{名}`
//! - 类：`oo/classes/{名}`
//! - 函数模块：`functions/groups/{组}/fmodules/{FM}`（组名经 RFC 搜索反解）
//!
//! 关键语义（移植自 vsp 的实测结论，含其踩过的坑）：
//! - `MODIFICATION_SUPPORT=NoModification` 不等于只读——本地/$TMP 对象就返回
//!   它且带有效锁柄；真正不可写的是「无 LOCK_HANDLE」；
//! - **先解锁再激活**，否则对象自身的 ENQUEUE 会以 403 拒绝激活；
//! - 激活失败是 **HTTP 200 + 消息清单**（E/A/X 型消息 = 失败；W/I 常见于
//!   成功激活），逻辑失败不升为传输错误；
//! - 消息的真实行号在 href 片段 `#start=行,列` 里，`line` 属性不可靠；
//! - 锁冲突（EU510「他人正在编辑」）返回 ADT 异常文档而非锁结果。

use crate::adt::{encode_path_segment, AdtEndpoint, AdtRawResponse};
use std::collections::HashMap;

use crate::api::{InvokeRequest, ScalarValue};
use crate::error::RfcError;

// ========================================================================
// 编排会话（锁→写→解锁 期间的专用 stateful 会话）
// ========================================================================

/// 有状态编排的会话：专用 CSRF token（与持有锁的 ABAP 会话同源）+ cookie jar。
/// ADT 的编辑锁存在 ABAP 会话（roll area）里，靠 `sap-contextid` 关联——
/// 每一步都要带 `X-sap-adt-sessiontype: stateful` 并回传上一步响应的
/// set-cookie，否则 PUT 报 423 InvalidLockHandle；token 与会话不同源则被
/// ICF 以「Service cannot be reached」拒绝。
struct WriteSession {
    token: String,
    pairs: Vec<(String, String)>,
}

impl WriteSession {
    /// 建立专用 stateful 会话（GET + Fetch + stateful）。
    async fn establish(adt: &AdtEndpoint, base: &str) -> Result<Self, RfcError> {
        let (token, cookies) = adt.establish_stateful(base).await?;
        Ok(Self {
            token,
            pairs: cookies,
        })
    }
    /// 吸收响应 set-cookie（同名覆盖）。
    fn absorb(&mut self, resp: &AdtRawResponse) {
        for (n, v) in &resp.cookies {
            match self.pairs.iter_mut().find(|(en, _)| en == n) {
                Some(p) => p.1 = v.clone(),
                None => self.pairs.push((n.clone(), v.clone())),
            }
        }
    }
    /// 拼 Cookie 头；为空时返回 None（回落到共享缓存会话）。
    fn cookie_header(&self) -> Option<String> {
        if self.pairs.is_empty() {
            return None;
        }
        Some(
            self.pairs
                .iter()
                .map(|(n, v)| format!("{}={}", n, v))
                .collect::<Vec<_>>()
                .join("; "),
        )
    }
}

/// 有状态请求头（stateful 会话标记）。
const STATEFUL: &[(&str, &str)] = &[("X-sap-adt-sessiontype", "stateful")];

// ========================================================================
// 对象类型与 URL
// ========================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObjectType {
    Program,
    Include,
    Class,
    Interface,
    Function,
    FunctionGroup,
    CdsView,
    /// CDS Access Control（DCLS/DL，acm/dcl/sources）：纯文本源码对象
    Dcl,
    /// RAP Behavior Definition（BDEF/BDO，bo/behaviordefinitions）：纯文本源码对象
    Bdef,
    /// RAP Service Definition（SRVD/SRV，ddic/srvd/sources）：纯文本源码对象
    Srvd,
    /// RAP Service Binding（SRVB/SVB，businessservices/bindings）：元数据对象 + publish/unpublish
    Srvb,
    /// Message Class（MSAG/N，messageclass）：结构化消息表对象
    Msag,
    /// DDIC 域（结构编辑器对象，无文本源码；仅 abapgit 引擎导入/原生 ADT 文档通道）
    Domain,
    /// DDIC 数据元素（同上）
    DataElement,
    /// DDIC 表类型（同上）
    TableType,
    /// DDIC 透明表（源码化 DDIC「blue 对象」）：无编辑锁，etag 乐观并发
    Table,
    /// DDIC 结构（同为 blue 对象，`define structure` 方言）：与表同一套契约
    Structure,
    Package,
}

impl ObjectType {
    /// 路径段里的类型别名（vsp/abapfs 的类型注册表口径）。
    /// 注意：fugr 归函数组（FUGR/F），func 才是函数模块（FUGR/FF）。
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "prog" | "program" | "report" => Some(Self::Program),
            "incl" | "include" => Some(Self::Include),
            "class" | "clas" => Some(Self::Class),
            "intf" | "interface" => Some(Self::Interface),
            "func" | "function" | "fm" => Some(Self::Function),
            "fugr" | "fgroup" | "group" => Some(Self::FunctionGroup),
            "cds" | "ddls" => Some(Self::CdsView),
            "dcl" | "dcls" => Some(Self::Dcl),
            "bdef" => Some(Self::Bdef),
            "srvd" => Some(Self::Srvd),
            "srvb" => Some(Self::Srvb),
            "msag" | "messageclass" => Some(Self::Msag),
            "doma" | "domain" => Some(Self::Domain),
            "dtel" | "dataelement" | "elem" => Some(Self::DataElement),
            "ttyp" | "tabletype" => Some(Self::TableType),
            "tabl" | "table" | "dtab" => Some(Self::Table),
            "stru" | "structure" => Some(Self::Structure),
            "package" | "pkg" | "devclass" => Some(Self::Package),
            _ => None,
        }
    }

    /// 是否源码化 DDIC「blue 对象」（表/结构）：走无锁 etag 写入通道。
    /// 其余 DDIC 类型（域/数据元素/表类型/视图）是结构编辑器对象，
    /// 无文本源码，不在此列（A4H 816 真机实证）。
    pub fn is_blue_ddic(self) -> bool {
        matches!(self, Self::Table | Self::Structure)
    }

    /// API 使用的规范类型名（响应 `type` 字段 / MCP 枚举）。
    pub fn api_name(&self) -> &'static str {
        match self {
            Self::Program => "prog",
            Self::Include => "incl",
            Self::Class => "class",
            Self::Interface => "intf",
            Self::Function => "func",
            Self::FunctionGroup => "fugr",
            Self::CdsView => "cds",
            Self::Dcl => "dcl",
            Self::Bdef => "bdef",
            Self::Srvd => "srvd",
            Self::Srvb => "srvb",
            Self::Msag => "msag",
            Self::Domain => "doma",
            Self::DataElement => "dtel",
            Self::TableType => "ttyp",
            Self::Table => "tabl",
            Self::Structure => "stru",
            Self::Package => "package",
        }
    }

    /// ADT 类型 ID（adtcore:type）。
    pub(crate) fn adt_type_id(&self) -> &'static str {
        match self {
            Self::Program => "PROG/P",
            Self::Include => "PROG/I",
            Self::Class => "CLAS/OC",
            Self::Interface => "INTF/OI",
            Self::Function => "FUGR/FF",
            Self::FunctionGroup => "FUGR/F",
            Self::CdsView => "DDLS/DF",
            Self::Dcl => "DCLS/DL",
            Self::Bdef => "BDEF/BDO",
            Self::Srvd => "SRVD/SRV",
            Self::Srvb => "SRVB/SVB",
            Self::Msag => "MSAG/N",
            Self::Domain => "DOMA/DD",
            Self::DataElement => "DTEL/DE",
            Self::TableType => "TTYP/DA",
            Self::Table => "TABL/DT",
            Self::Structure => "STRU/DT",
            Self::Package => "DEVC/K",
        }
    }

    /// 是否有文本源码资源（package/srvb/msag 为元数据或结构化对象，无 `/source/main`）。
    pub fn has_source(&self) -> bool {
        !matches!(self, Self::Package | Self::Srvb | Self::Msag)
    }

    /// 是否需要函数组（仅函数模块：URL 嵌在组下）。
    pub fn needs_group(&self) -> bool {
        matches!(self, Self::Function)
    }

    /// URL 段大小写：CDS/RAP/MSAG 家族用小写（A4H 816 真机实证），其余大写。
    pub(crate) fn url_name(&self, name: &str) -> String {
        let n = name.trim();
        let cased: String = if matches!(
            self,
            Self::CdsView | Self::Dcl | Self::Bdef | Self::Srvd | Self::Srvb | Self::Msag
        ) {
            n.to_lowercase()
        } else {
            n.to_uppercase()
        };
        encode_path_segment(&cased)
    }

    /// 对象基础资源（不含 /source/main 后缀，锁/解锁/删除用这个）。
    /// `group` 仅 Function 需要（调用方已反解）。
    pub fn base_rel(&self, name: &str, group: &str) -> String {
        match self {
            Self::Program => format!("programs/programs/{}", self.url_name(name)),
            Self::Include => format!("programs/includes/{}", self.url_name(name)),
            Self::Class => format!("oo/classes/{}", self.url_name(name)),
            Self::Interface => format!("oo/interfaces/{}", self.url_name(name)),
            Self::Function => format!(
                "functions/groups/{}/fmodules/{}",
                encode_path_segment(&group.trim().to_uppercase()),
                self.url_name(name)
            ),
            Self::FunctionGroup => format!("functions/groups/{}", self.url_name(name)),
            Self::CdsView => format!("ddic/ddl/sources/{}", self.url_name(name)),
            Self::Dcl => format!("acm/dcl/sources/{}", self.url_name(name)),
            Self::Bdef => format!("bo/behaviordefinitions/{}", self.url_name(name)),
            Self::Srvd => format!("ddic/srvd/sources/{}", self.url_name(name)),
            Self::Srvb => format!("businessservices/bindings/{}", self.url_name(name)),
            Self::Msag => format!("messageclass/{}", self.url_name(name)),
            Self::Domain => format!("ddic/domains/{}", self.url_name(name)),
            Self::DataElement => format!("ddic/dataelements/{}", self.url_name(name)),
            Self::TableType => format!("ddic/tabletypes/{}", self.url_name(name)),
            Self::Table => format!("ddic/tables/{}", self.url_name(name)),
            Self::Structure => format!("ddic/structures/{}", self.url_name(name)),
            Self::Package => format!("packages/{}", self.url_name(name)),
        }
    }

    /// 源码资源（写/读/语法检查的 artifact 地址）。
    pub fn source_rel(&self, name: &str, group: &str) -> String {
        format!("{}/source/main", self.base_rel(name, group))
    }

    /// 创建集合资源（POST 目标）+ XML 根元素与命名空间。
    /// Function 的父级是函数组（containerRef），其余是包（packageRef）。
    pub(crate) fn creation(&self, group: &str) -> (String, &'static str, &'static str) {
        match self {
            Self::Program => (
                "programs/programs".into(),
                "program:abapProgram",
                "http://www.sap.com/adt/programs/programs",
            ),
            Self::Include => (
                "programs/includes".into(),
                "include:abapInclude",
                "http://www.sap.com/adt/programs/includes",
            ),
            Self::Class => (
                "oo/classes".into(),
                "class:abapClass",
                "http://www.sap.com/adt/oo/classes",
            ),
            Self::Interface => (
                "oo/interfaces".into(),
                "intf:abapInterface",
                "http://www.sap.com/adt/oo/interfaces",
            ),
            Self::Function => (
                format!(
                    "functions/groups/{}/fmodules",
                    encode_path_segment(&group.trim().to_uppercase())
                ),
                "fmodule:abapFunctionModule",
                "http://www.sap.com/adt/functions/fmodules",
            ),
            Self::FunctionGroup => (
                "functions/groups".into(),
                "group:abapFunctionGroup",
                "http://www.sap.com/adt/functions/groups",
            ),
            Self::CdsView => (
                "ddic/ddl/sources".into(),
                "ddl:ddlSource",
                "http://www.sap.com/adt/ddic/ddlsources",
            ),
            Self::Dcl => (
                "acm/dcl/sources".into(),
                "dcl:dclSource",
                "http://www.sap.com/adt/acm/dclsources",
            ),
            Self::Bdef => (
                "bo/behaviordefinitions".into(),
                "blue:blueSource",
                "http://www.sap.com/wbobj/blue",
            ),
            Self::Srvd => (
                "ddic/srvd/sources".into(),
                "srvd:srvdSource",
                "http://www.sap.com/adt/ddic/srvdsources",
            ),
            Self::Srvb => (
                "businessservices/bindings".into(),
                "srvb:serviceBinding",
                "http://www.sap.com/adt/ddic/ServiceBindings",
            ),
            Self::Msag => (
                "messageclass".into(),
                "mc:messageClass",
                "http://www.sap.com/adt/MessageClass",
            ),
            // 表/结构是「源码化 DDIC」（blue 对象）：创建文档的根**就是**
            // blueSource 本身（adtcore 属性 + packageRef 子元素）——发 tbl:table
            // 根会被要求内嵌 blueSource 而内嵌源码又不被接受（A4H 816 真机实证）。
            // 结构的 DDL 方言是 define structure，表是 define table，其余契约一致。
            Self::Table | Self::Structure => (
                if matches!(self, Self::Table) {
                    "ddic/tables".into()
                } else {
                    "ddic/structures".into()
                },
                "blue:blueSource",
                "http://www.sap.com/wbobj/blue",
            ),
            // Package 走专用富 payload（见 create_package_body），不用通用模板
            Self::Package => (
                "packages".into(),
                "pack:package",
                "http://www.sap.com/adt/packages",
            ),
            // 结构编辑器对象（doma/dtel/ttyp）无 ADT 建壳通道（文档即对象，
            // POST 到集合资源走专用调用方）——此处不可达，兜底保持穷尽性
            Self::Domain | Self::DataElement | Self::TableType => (String::new(), "", ""),
        }
    }

    /// 创建 POST 时的 Content-Type（实机验证：仅 Srvb / Msag 需要专属 MIME，
    /// Dcl / Bdef / Srvd 与常规对象一致使用 `application/*`）。
    pub(crate) fn creation_content_type(&self) -> &'static str {
        match self {
            Self::Srvb => "application/vnd.sap.adt.businessservices.servicebinding.v2+xml",
            Self::Msag => "application/vnd.sap.adt.mc.messageclass+xml",
            _ => "application/*",
        }
    }
}

// ========================================================================
// 轻量 XML 遍历（quick-xml，按本地名匹配，无视命名空间前缀）
// ========================================================================

/// 一个元素：本地名、祖先链、属性、直接文本。
#[derive(Debug, Default)]
pub(crate) struct XmlElem {
    pub(crate) name: String,
    /// 祖先本地名（从外到内），含自身以外的全部层级
    pub(crate) parents: Vec<String>,
    pub(crate) attrs: Vec<(String, String)>,
    pub(crate) text: String,
}

impl XmlElem {
    pub(crate) fn attr(&self, key: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }
    /// 父链以 …/parent 结尾（不看更外层）
    pub(crate) fn parent_is(&self, parent: &str) -> bool {
        self.parents.last().map(String::as_str) == Some(parent)
    }
    /// 全部属性 → BTreeMap（后写覆盖先写——重复属性名取末个）
    pub(crate) fn attrs_map(&self) -> std::collections::BTreeMap<String, String> {
        self.attrs.iter().cloned().collect()
    }
}

/// 遍历 XML 文档，产出每个元素（Start 与 Empty 都产出）。
/// 文本只累积到**直接**所属元素——子元素的文本不会污染父元素。
pub(crate) fn walk_xml(xml: &str) -> Vec<XmlElem> {
    use quick_xml::events::Event;
    use quick_xml::Reader;

    let mut reader = Reader::from_str(xml);
    let mut elems: Vec<XmlElem> = Vec::new();
    // 打开中元素的索引栈（与 reader 的元素栈对齐）
    let mut open: Vec<usize> = Vec::new();

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let name = local_name(e.name().as_ref()).to_string();
                let mut attrs = Vec::new();
                for a in e.attributes().flatten() {
                    if a.key.as_ref().starts_with("xmlns") {
                        continue;
                    }
                    attrs.push((
                        crate::dumps::xml_local_name_of(a.key.as_ref()).to_string(),
                        crate::dumps::xml_decode_of(a.value.as_ref()),
                    ));
                }
                elems.push(XmlElem {
                    parents: open.iter().map(|&i| elems[i].name.clone()).collect(),
                    name,
                    attrs,
                    text: String::new(),
                });
                open.push(elems.len() - 1);
            }
            Ok(Event::Empty(e)) => {
                let name = local_name(e.name().as_ref()).to_string();
                let mut attrs = Vec::new();
                for a in e.attributes().flatten() {
                    if a.key.as_ref().starts_with("xmlns") {
                        continue;
                    }
                    attrs.push((
                        crate::dumps::xml_local_name_of(a.key.as_ref()).to_string(),
                        crate::dumps::xml_decode_of(a.value.as_ref()),
                    ));
                }
                elems.push(XmlElem {
                    parents: open.iter().map(|&i| elems[i].name.clone()).collect(),
                    name,
                    attrs,
                    text: String::new(),
                });
            }
            // quick-xml ≥0.42：文本事件不含实体（拆成 GeneralRef 独立事件），
            // 故按原始片段累积（Text 原文 + 重组的 &...;），End 时统一解码取 trim
            Ok(Event::Text(t)) => {
                if let Some(&idx) = open.last() {
                    elems[idx].text.push_str(t.as_ref());
                }
            }
            Ok(Event::GeneralRef(r)) => {
                if let Some(&idx) = open.last() {
                    let cell = &mut elems[idx];
                    cell.text.push('&');
                    cell.text.push_str(r.as_ref());
                    cell.text.push(';');
                }
            }
            Ok(Event::End(_)) => {
                if let Some(idx) = open.pop() {
                    let decoded = crate::dumps::xml_decode_of(&elems[idx].text);
                    elems[idx].text = decoded.trim().to_string();
                }
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(_) => break, // 容错：解析不了就返回已收集的部分
        }
    }
    elems
}

pub(crate) fn local_name(qname: &str) -> &str {
    crate::dumps::xml_local_name_of(qname)
}

/// URI 片段 `#start=行,列` 中取行号（0 = 无）。
/// 激活/语法检查消息的真实行号在片段里，`line` 属性不可靠（vsp 实测）。
fn uri_fragment_line(uri: &str) -> u32 {
    let Some(i) = uri.find("#start=") else {
        return 0;
    };
    let rest = &uri[i + "#start=".len()..];
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().unwrap_or(0)
}

/// URI 片段中取列号（0 = 无）。
fn uri_fragment_col(uri: &str) -> u32 {
    let Some(i) = uri.find("#start=") else {
        return 0;
    };
    let rest = &uri[i + "#start=".len()..];
    let after_line = match rest.find(',') {
        Some(c) => &rest[c + 1..],
        None => return 0,
    };
    let digits: String = after_line
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse().unwrap_or(0)
}

// ========================================================================
// 锁
// ========================================================================

#[derive(Debug, Default)]
/// 锁结果。corruser/corrtext/is_local 目前仅诊断用途（保留解析完整性）。
#[allow(dead_code)]
pub struct LockInfo {
    pub lock_handle: String,
    pub corrnr: String,
    pub corruser: String,
    pub corrtext: String,
    pub is_local: bool,
    pub modification_support: String,
}

/// 解析 ADT 异常文档（锁冲突 EU510 / 权限等），产出 SAP 自己的说法。
pub(crate) fn adt_exception_error(body: &str, action: &str) -> RfcError {
    let elems = walk_xml(body);
    let id = elems
        .iter()
        .find(|e| e.name == "type")
        .and_then(|e| e.attr("id"))
        .unwrap_or("")
        .to_string();
    let message = elems
        .iter()
        .find(|e| e.name == "message" && !e.text.is_empty())
        .map(|e| e.text.clone())
        .unwrap_or_else(|| "SAP 返回了 ADT 异常文档".into());
    // EU510 是锁冲突（他人/他 会话正在编辑）→ 409；其余按 400 系语义给 409/403
    let (status, key) = if id.contains("EU510") {
        (409u16, "OBJECT_LOCKED".to_string())
    } else if message.contains("authorization") || message.contains("Authorization") {
        (403, "ADT_AUTH".to_string())
    } else {
        (409, format!("ADT_{}", id))
    };
    RfcError {
        code: -1,
        status,
        message: format!("{}: {}{}", action, message, {
            if id.is_empty() {
                String::new()
            } else {
                format!(" ({})", id)
            }
        }),
        key,
    }
}

/// 解析锁结果（asx:abap values DATA）。
fn parse_lock_result(body: &str) -> Result<LockInfo, RfcError> {
    if body.contains("exc:exception") {
        return Err(adt_exception_error(body, "锁定对象失败"));
    }
    let elems = walk_xml(body);
    let get = |tag: &str| -> String {
        elems
            .iter()
            .find(|e| e.name == tag && e.parent_is("DATA"))
            .map(|e| e.text.trim().to_string())
            .unwrap_or_default()
    };
    Ok(LockInfo {
        lock_handle: get("LOCK_HANDLE"),
        corrnr: get("CORRNR"),
        corruser: get("CORRUSER"),
        corrtext: get("CORRTEXT"),
        is_local: get("IS_LOCAL") == "X",
        modification_support: get("MODIFICATION_SUPPORT"),
    })
}

/// 取编辑锁（专用 stateful 会话内）。无 LOCK_HANDLE 才是真正不可写——
/// NoModification 对本地对象是常态。
async fn lock_object(
    adt: &AdtEndpoint,
    base: &str,
    sess: &mut WriteSession,
) -> Result<LockInfo, RfcError> {
    // 锁参数降级链（ED1/752 include 资源实证）：标准 MODIFY+stateful 在
    // include 上报 400 accessMode 转换失败 → 依次试 EXCLUSIVE、无 accessMode
    let mut resp = None;
    for (query, hdrs) in [
        (
            &[("_action", "LOCK"), ("accessMode", "MODIFY")][..],
            STATEFUL,
        ),
        (
            &[("_action", "LOCK"), ("accessMode", "EXCLUSIVE")][..],
            STATEFUL,
        ),
        (&[("_action", "LOCK")][..], STATEFUL),
        (
            &[("_action", "LOCK"), ("accessMode", "MODIFY")][..],
            &[][..],
        ),
    ] {
        let r = adt
            .request_raw(
                axum::http::Method::POST,
                base,
                query,
                None,
                None,
                "application/vnd.sap.as+xml;charset=UTF-8;dataname=com.sap.adt.lock.result",
                hdrs,
                sess.cookie_header().as_deref(),
                Some(sess.token.as_str()),
            )
            .await?;
        sess.absorb(&r);
        if r.status == 200
            || !(r.status == 400 && String::from_utf8_lossy(&r.body).contains("accessMode"))
        {
            resp = Some(r);
            break;
        }
        tracing::warn!(status = r.status, "ADT 锁定 accessMode 组合失败，降级重试");
    }
    let resp = resp.ok_or_else(|| RfcError {
        code: -1,
        status: 502,
        message: "ADT 锁定全部参数组合失败".into(),
        key: "ADT_LOCK_FAILED".into(),
    })?;
    // 降级链内每轮已 absorb 过选中响应，这里无需重复
    if resp.status != 200 {
        let body = String::from_utf8_lossy(&resp.body).to_string();
        // 失败响应体带 SAP 的一手原因（会话限额/授权/服务状态），必须落日志——
        // 只给调用方一个 502 会把真实原因埋掉
        tracing::warn!(
            status = resp.status,
            base = %base,
            body = %truncate(&body, 1200),
            "ADT 锁定失败原始响应"
        );
        if body.contains("exc:exception") {
            return Err(adt_exception_error(&body, "锁定对象失败"));
        }
        return Err(RfcError {
            code: -1,
            status: 502,
            message: format!(
                "锁定对象失败（ADT 返回 {}）: {}",
                resp.status,
                truncate(&body, 200)
            ),
            key: "ADT_LOCK_FAILED".into(),
        });
    }
    let body = String::from_utf8_lossy(&resp.body).to_string();
    let lock = parse_lock_result(&body)?;
    if lock.lock_handle.is_empty() {
        return Err(RfcError {
            code: -1,
            status: 409,
            message: format!(
                "对象不可经 ADT 修改（锁结果无 LOCK_HANDLE，modificationSupport={}）。\
                 常见原因：只读系统、缺开发权限、对象在 BTP 客户命名空间之外",
                lock.modification_support
            ),
            key: "OBJECT_NOT_MODIFIABLE".into(),
        });
    }
    Ok(lock)
}

/// 释放编辑锁（尽力而为：失败只记警告，不阻断后续激活）。
async fn unlock_object(
    adt: &AdtEndpoint,
    base: &str,
    lock_handle: &str,
    sess: &mut WriteSession,
) -> Result<(), String> {
    let resp = adt
        .request_raw(
            axum::http::Method::POST,
            base,
            &[("_action", "UNLOCK"), ("lockHandle", lock_handle)],
            None,
            None,
            "*/*",
            STATEFUL,
            sess.cookie_header().as_deref(),
            Some(sess.token.as_str()),
        )
        .await
        .map_err(|e| e.message)?;
    sess.absorb(&resp);
    if (200..300).contains(&resp.status) {
        Ok(())
    } else {
        Err(format!("解锁失败（ADT 返回 {}）", resp.status))
    }
}

/// 结束 stateful 会话（服务器侧释放 ABAP 会话；尽力而为）。
async fn drop_session(adt: &AdtEndpoint, base: &str, sess: &WriteSession) {
    let _ = adt
        .request_raw(
            axum::http::Method::GET,
            base,
            &[],
            None,
            None,
            "*/*",
            &[("X-sap-adt-sessiontype", "stateless")],
            sess.cookie_header().as_deref(),
            None,
        )
        .await;
}

// ========================================================================
// 激活
// ========================================================================

#[derive(Debug, serde::Serialize)]
pub struct ActivationMessage {
    pub severity: String,
    pub line: u32,
    pub text: String,
}

#[derive(Debug, serde::Serialize)]
pub struct ActivationOutcome {
    pub success: bool,
    pub activation_executed: bool,
    pub messages: Vec<ActivationMessage>,
    /// 仍处于未激活状态的关联对象（URI）
    pub inactive: Vec<String>,
    /// 失败时的「问题行」摘要（"Line N: 文本" 形态，首个即主因）
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub problems: Vec<String>,
}

/// 解析激活结果。**HTTP 200 不等于激活成功**——拒绝在消息清单里：
/// E/A/X 型消息或 activationExecuted="false"。
fn parse_activation_result(body: &str) -> ActivationOutcome {
    let mut out = ActivationOutcome {
        success: true,
        activation_executed: true,
        messages: Vec::new(),
        inactive: Vec::new(),
        problems: Vec::new(),
    };
    if body.trim().is_empty() {
        return out; // 空 body = 成功
    }
    let elems = walk_xml(body);

    if let Some(props) = elems.iter().find(|e| e.name == "properties") {
        out.activation_executed = props.attr("activationExecuted") != Some("false");
    }
    // 消息：msg 元素，其 shortText 的文本可能拆成多个 <txt>。
    // 归属按文档顺序：一个 shortText 属于它之前最近的那个 msg。
    let msg_idx: Vec<usize> = elems
        .iter()
        .enumerate()
        .filter(|(_, e)| e.name == "msg")
        .map(|(i, _)| i)
        .collect();
    for (n, &mi) in msg_idx.iter().enumerate() {
        let msg = &elems[mi];
        let next = msg_idx.get(n + 1).copied().unwrap_or(usize::MAX);
        let mut text = String::new();
        for (_, e) in elems
            .iter()
            .enumerate()
            .skip(mi + 1)
            .take_while(|(i, _)| *i < next)
        {
            if e.name == "shortText" || e.name == "txt" {
                if !text.is_empty() {
                    text.push(' ');
                }
                text.push_str(&e.text);
            }
        }
        let severity = msg.attr("type").unwrap_or("").to_string();
        let href = msg.attr("href").unwrap_or("").to_string();
        // 行号：href 片段优先，line 属性兜底（生成类报表里 line 恒为 1）
        let line = {
            let frag = uri_fragment_line(&href);
            if frag > 0 {
                frag
            } else {
                msg.attr("line").and_then(|l| l.parse().ok()).unwrap_or(0)
            }
        };
        out.messages.push(ActivationMessage {
            severity,
            line,
            text: text.trim().to_string(),
        });
    }
    // 未激活对象：object > ref 的 uri
    for r in elems
        .iter()
        .filter(|e| e.name == "ref" && e.parent_is("object"))
    {
        if let Some(uri) = r.attr("uri") {
            out.inactive.push(uri.to_string());
        }
    }

    let has_error = out
        .messages
        .iter()
        .any(|m| m.severity.contains('E') || m.severity.contains('A') || m.severity.contains('X'));
    // activationExecuted="false" 有两种含义（A4H 实证）：
    // ① 空转——同源 PUT 不产生未激活版本，激活无事可做（对象本就活跃）→ 成功；
    // ② 被取消/拒绝——此时清单里必带消息（如 "Activation was cancelled"）→ 失败。
    // 判据：executed=false 且清单完全无消息 = 空转成功；有消息仍按原规则判。
    out.success = !has_error && (out.activation_executed || out.messages.is_empty());

    if !out.success {
        // 问题行：E/A/X 优先；一个都没有时连警告一起报（SAP 会用 W 说"已取消"）
        let mut msgs: Vec<&ActivationMessage> = out
            .messages
            .iter()
            .filter(|m| {
                m.severity.contains('E') || m.severity.contains('A') || m.severity.contains('X')
            })
            .collect();
        if msgs.is_empty() {
            msgs = out.messages.iter().collect();
        }
        out.problems = msgs
            .iter()
            .map(|m| {
                let text = if m.text.is_empty() {
                    "(SAP 未给出文本)"
                } else {
                    &m.text
                };
                if m.line > 0 {
                    format!("Line {}: {}", m.line, text)
                } else {
                    text.to_string()
                }
            })
            .collect();
        if out.problems.is_empty() {
            out.problems
                .push("激活被拒绝且 SAP 未说明原因；对象仍处于未激活状态".into());
        }
    }
    out
}

/// XML 属性转义。
pub(crate) fn xml_attr_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// 激活对象（先解锁后激活是 SAP 要求，见模块注释）。
/// pub(crate)：导入编排（import.rs 两阶段激活的第二阶段）复用同一通道。
pub(crate) async fn activate_object(
    adt: &AdtEndpoint,
    base: &str,
    name: &str,
) -> Result<ActivationOutcome, RfcError> {
    activate_objects_multi(adt, &[(base.to_string(), name.to_string())]).await
}

/// 一次 ADT activation 请求批量激活多个对象（`<adtcore:objectReferences>` 携带多项）。
/// 适用于交叉引用对象（如 INTF + CLAS、CDS + BDEF）先 `activate:false` 落盘再一次性激活。
pub(crate) async fn activate_objects_multi(
    adt: &AdtEndpoint,
    targets: &[(String, String)],
) -> Result<ActivationOutcome, RfcError> {
    let refs: String = targets
        .iter()
        .map(|(base, name)| {
            format!(
                "<adtcore:objectReference adtcore:uri=\"{}\" adtcore:name=\"{}\"/>",
                xml_attr_escape(&format!("/sap/bc/adt/{}", base)),
                xml_attr_escape(name)
            )
        })
        .collect();
    let body = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
<adtcore:objectReferences xmlns:adtcore=\"http://www.sap.com/adt/core\">\
{refs}\
</adtcore:objectReferences>"
    );
    let resp = adt
        .request_raw(
            axum::http::Method::POST,
            "activation",
            &[("method", "activate"), ("preauditRequested", "true")],
            Some(body.as_bytes()),
            Some("application/xml"),
            "*/*",
            &[], // 激活无会话要求（解锁后执行）
            None,
            None,
        )
        .await?;
    if !(200..300).contains(&resp.status) {
        let body_text = String::from_utf8_lossy(&resp.body).to_string();
        if body_text.contains("exc:exception") {
            return Err(adt_exception_error(&body_text, "激活请求失败"));
        }
        return Err(RfcError {
            code: -1,
            status: 502,
            message: format!(
                "激活请求失败（ADT 返回 {}）: {}",
                resp.status,
                truncate(&body_text, 300)
            ),
            key: "ADT_ACTIVATE_FAILED".into(),
        });
    }
    Ok(parse_activation_result(&String::from_utf8_lossy(
        &resp.body,
    )))
}

/// GET /sap/bc/adt/activation/inactiveobjects —— 全量未激活对象清单。
/// 与激活响应**内嵌**的 inactive 清单互补：假成功时（SAP 返回 200 无消息，
/// 对象却仍 inactive——vsp 在 append 结构上实证）内嵌清单根本不会出现，
/// 只有这份全量清单能识破。vsp 端点同款（pkg/adt/devtools.go GetInactiveObjects）。
pub(crate) async fn fetch_inactive_object_uris(adt: &AdtEndpoint) -> Result<Vec<String>, RfcError> {
    let resp = adt
        .request_raw(
            axum::http::Method::GET,
            "activation/inactiveobjects",
            &[],
            None,
            None,
            "application/vnd.sap.adt.inactivectsobjects.v1+xml, application/xml;q=0.8",
            &[],
            None,
            None,
        )
        .await?;
    if !(200..300).contains(&resp.status) {
        let body = String::from_utf8_lossy(&resp.body);
        return Err(RfcError {
            code: -1,
            status: 502,
            message: format!(
                "读取未激活清单失败（ADT 返回 {}）: {}",
                resp.status,
                truncate(&body, 200)
            ),
            key: "INACTIVE_LIST_UNAVAILABLE".into(),
        });
    }
    Ok(parse_inactive_object_uris(&String::from_utf8_lossy(
        &resp.body,
    )))
}

/// 解析 inactiveobjects 清单：`entry > object > ref@uri`。transport 槽里的
/// ref 不算——那是「对象挂在哪个传输请求下」，不是「对象未激活」。
fn parse_inactive_object_uris(body: &str) -> Vec<String> {
    walk_xml(body)
        .iter()
        .filter(|e| e.name == "ref" && e.parent_is("object"))
        .filter_map(|r| r.attr("uri").map(str::to_string))
        .collect()
}

/// inactive 清单 URI 与对象 base 的比对：两侧剥掉 /sap/bc/adt 前缀与尾斜杠
/// 后不区分大小写（vsp objectInactive 同款归一）。
pub(crate) fn inactive_uri_matches(base: &str, uri: &str) -> bool {
    fn norm(s: &str) -> String {
        let s = s.trim();
        let s = s.strip_prefix("/sap/bc/adt/").unwrap_or(s);
        s.trim_end_matches('/').to_lowercase()
    }
    !base.trim().is_empty() && !uri.trim().is_empty() && norm(uri) == norm(base)
}

/// inactive 清单富条目（sweep 用）：激活 URI + 对象类型/名 + 最后修改用户。
#[derive(Debug, Clone)]
pub(crate) struct InactiveEntry {
    pub uri: String,
    pub name: String,
    pub typ: String,
    pub user: String,
}

/// 解析 inactiveobjects 清单的富条目：`entry > object[@user] > ref@uri,name,type`。
/// 空 `<ioc:object/>`（占位条目）跳过；transport 槽不算（同 parse_inactive_object_uris）。
fn parse_inactive_entries(body: &str) -> Vec<InactiveEntry> {
    let mut out = Vec::new();
    let mut cur_user: Option<String> = None;
    for e in walk_xml(body) {
        if e.name == "object" && e.parent_is("entry") {
            cur_user = e.attr("user").map(str::to_string);
        }
        if e.name == "ref" && e.parent_is("object") {
            if let (Some(uri), Some(name)) = (e.attr("uri"), e.attr("name")) {
                if uri.trim().is_empty() || name.trim().is_empty() {
                    continue;
                }
                out.push(InactiveEntry {
                    uri: uri.to_string(),
                    name: name.to_string(),
                    typ: e.attr("type").unwrap_or("").to_string(),
                    user: cur_user.clone().unwrap_or_default(),
                });
            }
        }
    }
    out
}

/// 激活核账（M2 激活根治）：激活 POST 200 + 声称成功 ≠ 已激活——SAP 静默
/// 跳过或混合分块静默取消时内嵌消息为空而对象仍在 inactive 清单（vsp 在
/// append 结构上实证）。金标：**`activated.success=true ⟺ 不在 inactive
/// 清单`**。全类型统一：命中 → 单对象激活重试一次（不带混合块，绕开静默
/// 取消）→ 复核 → 仍在列 → 改判失败 + 问题行；重试后清单读不到 → 状态
/// 未知按失败处理（可见缺口，不撒谎）；首次清单读不到 → 警告降级保留
/// 声称值（老版本无该端点，不误伤）。
pub(crate) async fn verified_activation(
    adt: &AdtEndpoint,
    base: &str,
    name: &str,
    warnings: &mut Vec<String>,
) -> Result<ActivationOutcome, RfcError> {
    let mut out = activate_object(adt, base, name).await?;
    if !out.success {
        return Ok(out);
    }
    match fetch_inactive_object_uris(adt).await {
        Ok(uris) => {
            if uris.iter().any(|u| inactive_uri_matches(base, u)) {
                let retry = activate_object(adt, base, name).await?;
                match fetch_inactive_object_uris(adt).await {
                    Ok(uris2) => {
                        if uris2.iter().any(|u| inactive_uri_matches(base, u)) {
                            out.success = false;
                            out.messages.extend(retry.messages);
                            out.problems.push(format!(
                                "SAP 报告激活成功，但 {name} 仍在未激活清单                                 （单对象重试后复核仍未通过——静默取消实锤）"
                            ));
                        } else {
                            out.messages.push(ActivationMessage {
                                severity: "S".into(),
                                line: 0,
                                text: "激活首次静默未生效，单对象重试后 inactive 清单核账通过"
                                    .into(),
                            });
                        }
                    }
                    Err(e) => {
                        out.success = false;
                        out.messages.extend(retry.messages);
                        out.problems.push(format!(
                            "单对象重试后无法复核（未激活清单读取失败: {}）——                             激活状态未知，请用 GET /api/objects/{name}/meta 核查",
                            e.message
                        ));
                    }
                }
            }
        }
        Err(e) => {
            warnings.push(format!(
                "未激活清单核对失败（保留激活声称值）: {}",
                e.message
            ));
        }
    }
    Ok(out)
}

/// 会话尾清扫（M2 sweep 端点核心）：列 inactive 清单 → 过滤（默认只取
/// `ioc:user` 等于网关登录用户的条目——绝不动别人写了一半的对象；`all`
/// 为显式授权全量）→ 逐个 [`verified_activation`]（含静默取消单对象重试
/// 与复核）→ 逐项报告。会话结束前一条命令清干净自己的残留。
pub(crate) async fn sweep_activation(
    adt: &AdtEndpoint,
    mine_only: bool,
    sweep_all: bool,
    limit: usize,
    explicit: &[(crate::objects::ObjectType, String)],
) -> Result<serde_json::Value, RfcError> {
    let gw_user = adt.user().to_uppercase();
    // 显式点名优先（"激活我刚写的这几个"）：类型+名 → base_rel，不走清单
    let mut selected: Vec<InactiveEntry> = explicit
        .iter()
        .map(|(ot, name)| {
            let n = name.trim().to_uppercase();
            InactiveEntry {
                uri: format!("/sap/bc/adt/{}", ot.base_rel(&n, "")),
                name: n,
                typ: ot.adt_type_id().to_string(),
                user: String::new(),
            }
        })
        .collect();
    let mut selected_total = selected.len() as u32;
    if selected.is_empty() {
        let entries = fetch_inactive_entries(adt).await?;
        let matching: Vec<InactiveEntry> = entries
            .iter()
            .filter(|e| sweep_all || !mine_only || e.user.to_uppercase() == gw_user)
            .cloned()
            .collect();
        selected_total = matching.len() as u32;
        selected = matching.into_iter().take(limit).collect();
    }

    let mut warnings: Vec<String> = Vec::new();
    let mut results: Vec<serde_json::Value> = Vec::new();
    for e in &selected {
        let base = e
            .uri
            .trim()
            .strip_prefix("/sap/bc/adt/")
            .unwrap_or(&e.uri)
            .trim_end_matches('/')
            .to_string();
        let out = verified_activation(adt, &base, &e.name, &mut warnings).await;
        let (ok, problems, retried) = match out {
            Ok(o) => (
                o.success,
                o.problems,
                o.messages
                    .iter()
                    .any(|m| m.text.contains("单对象重试后 inactive 清单核账通过")),
            ),
            Err(err) => (false, vec![err.message], false),
        };
        results.push(serde_json::json!({
            "name": e.name,
            "type": e.typ,
            "user": e.user,
            "uri": e.uri,
            "activated": ok,
            "retried": retried,
            "problems": problems,
        }));
    }
    let activated = results
        .iter()
        .filter(|r| r["activated"].as_bool().unwrap_or(false))
        .count();
    let failed = results.len() - activated;
    Ok(serde_json::json!({
        "format": "sap-for-agents-activate-sweep/1",
        "scanned": selected_total,
        "selected_total": selected_total,
        "processed": results.len(),
        "activated": activated,
        "failed": failed,
        "more_pending": selected_total as usize > results.len(),
        "results": results,
        "warnings": warnings,
    }))
}

/// 富条目 GET（fetch_inactive_object_uris 的同源兄弟——同一响应两种投影）。
async fn fetch_inactive_entries(adt: &AdtEndpoint) -> Result<Vec<InactiveEntry>, RfcError> {
    let resp = adt
        .request_raw(
            axum::http::Method::GET,
            "activation/inactiveobjects",
            &[],
            None,
            None,
            "application/vnd.sap.adt.inactivectsobjects.v1+xml, application/xml;q=0.8",
            &[],
            None,
            None,
        )
        .await?;
    if !(200..300).contains(&resp.status) {
        let body_text = String::from_utf8_lossy(&resp.body).to_string();
        if body_text.contains("exc:exception") {
            return Err(adt_exception_error(&body_text, "未激活清单读取失败"));
        }
        return Err(RfcError {
            code: -1,
            status: 502,
            message: format!(
                "未激活清单读取失败（ADT 返回 {}）: {}",
                resp.status,
                truncate(&body_text, 200)
            ),
            key: "ADT_INACTIVE_LIST_FAILED".into(),
        });
    }
    Ok(parse_inactive_entries(&String::from_utf8_lossy(&resp.body)))
}

// ========================================================================
// 语法检查（不写库：源码 base64 内嵌提交）
// ========================================================================

#[derive(Debug, serde::Serialize)]
pub struct SyntaxIssue {
    pub severity: String,
    pub line: u32,
    pub offset: u32,
    pub text: String,
}

/// 对任意源码做语法检查（当前库内容不受影响）。走 ADT checkruns。
pub async fn syntax_check(
    adt: &AdtEndpoint,
    base: &str,
    source: &str,
) -> Result<Vec<SyntaxIssue>, RfcError> {
    use base64::Engine;
    let encoded = base64::engine::general_purpose::STANDARD.encode(source);
    // checkObject 用对象 URL（不带 /source/main，防超长 URI）；
    // artifact 指到源码位置（类 include 例外，本端点不涉及）
    let body = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
<chkrun:checkObjectList xmlns:chkrun=\"http://www.sap.com/adt/checkrun\" xmlns:adtcore=\"http://www.sap.com/adt/core\">\
<chkrun:checkObject adtcore:uri=\"{}\" chkrun:version=\"active\">\
<chkrun:artifacts>\
<chkrun:artifact chkrun:contentType=\"text/plain; charset=utf-8\" chkrun:uri=\"{}\">\
<chkrun:content>{}</chkrun:content>\
</chkrun:artifact>\
</chkrun:artifacts>\
</chkrun:checkObject>\
</chkrun:checkObjectList>",
        xml_attr_escape(&format!("/sap/bc/adt/{}", base)),
        xml_attr_escape(&format!("/sap/bc/adt/{}/source/main", base)),
        encoded
    );
    let resp = adt
        .request_raw(
            axum::http::Method::POST,
            "checkruns",
            &[("reporters", "abapCheckRun")],
            Some(body.as_bytes()),
            Some("application/*"),
            // vsp 实测注记：S/4 对所有厂商 content type 答 406、ERP 全部 200，
            // 唯一两边都接受的是 */*——这里不是偷懒而是可移植选择
            "*/*",
            &[], // 语法检查无状态
            None,
            None,
        )
        .await?;
    if !(200..300).contains(&resp.status) {
        return Err(RfcError {
            code: -1,
            status: 502,
            message: format!("语法检查失败（ADT 返回 {}）", resp.status),
            key: "ADT_SYNTAX_CHECK_FAILED".into(),
        });
    }
    Ok(parse_syntax_result(&String::from_utf8_lossy(&resp.body)))
}

fn parse_syntax_result(body: &str) -> Vec<SyntaxIssue> {
    let elems = walk_xml(body);
    elems
        .iter()
        .filter(|e| e.name == "checkMessage")
        .map(|m| {
            let uri = m.attr("uri").unwrap_or("");
            SyntaxIssue {
                severity: m.attr("type").unwrap_or("").to_string(),
                line: uri_fragment_line(uri),
                offset: uri_fragment_col(uri),
                text: m.attr("shortText").unwrap_or("").to_string(),
            }
        })
        .collect()
}

// ========================================================================
// 写入编排
// ========================================================================

#[derive(Debug, serde::Serialize)]
pub struct WriteOutcome {
    #[serde(rename = "type")]
    pub obj_type: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    pub source_url: String,
    pub written: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transport_used: Option<String>,
    /// 是否已把函数模块设为 remote-enabled（rfc_enabled:true 时出现）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rfc_enabled: Option<bool>,
    /// 注册表自动登记的 alias（remote-enabled 函数写入成功后出现；
    /// 登记失败不出现，只在 warnings 里说明）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub registered_alias: Option<String>,
    pub activated: Option<ActivationOutcome>,
    /// 编排过程中的非致命警告（如解锁失败——锁会随会话过期，但应可见）
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

// ========================================================================
// 对象创建（prog/class/func 的壳；源码随后走正常写入管线）
// ========================================================================

/// 创建请求的可选项。
#[derive(Default)]
pub struct CreateSpec {
    /// 对象短描述（title）——SAP 必填
    pub description: String,
    /// 开发包（默认 $TMP；生产包需配合 transport）。Package 类型时表示父包（superPackage）
    pub devclass: String,
    /// 传输请求号（可选）
    pub transport: Option<String>,
    /// 仅 Package：软件组件（缺省按 ZLOCAL→LOCAL→HOME 逐个试）
    pub software_component: Option<String>,
}

/// ADT 创建是否「已存在」类错误（唯一不回退 RFC 的 4xx：重试也无意义）。
fn is_already_exists(msg: &str) -> bool {
    msg.contains("already exist")
        || msg.contains("already exists")
        || msg.contains("does already exist")
}

/// 通用创建 body（vsp/abapfs 同款契约）：adtcore 属性 + packageRef / containerRef。
/// `group` 仅 Function 用（containerRef 指向所属函数组）。
fn create_body_simple(
    obj_type: ObjectType,
    name: &str,
    group: &str,
    spec: &CreateSpec,
    responsible: Option<&str>,
) -> String {
    let (_, root, ns) = obj_type.creation(group);
    // 根元素名带类型专属前缀（group:/class:/fmodule:…），命名空间声明必须用同一前缀
    let prefix = root.split(':').next().unwrap_or("adtcore");
    let resp = responsible
        .map(|u| format!(" adtcore:responsible=\"{}\"", xml_attr_escape(u)))
        .unwrap_or_default();
    let parent = if obj_type == ObjectType::Function {
        // containerRef 带组名 + 组 URI（vsp 实证形态；URI 里的组名为小写）
        format!(
            "<adtcore:containerRef adtcore:name=\"{}\" adtcore:type=\"FUGR/F\" \
             adtcore:uri=\"/sap/bc/adt/functions/groups/{}\"/>",
            xml_attr_escape(group.trim().to_uppercase().as_str()),
            encode_path_segment(&group.trim().to_lowercase())
        )
    } else {
        format!(
            "<adtcore:packageRef adtcore:name=\"{}\"/>",
            xml_attr_escape(devclass_or_tmp(spec).as_str())
        )
    };
    let extra_attrs = if obj_type == ObjectType::Srvd {
        " srvd:srvdSourceType=\"S\""
    } else {
        ""
    };
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
<{root} xmlns:{prefix}=\"{ns}\" xmlns:adtcore=\"http://www.sap.com/adt/core\" \
adtcore:description=\"{desc}\" adtcore:name=\"{name}\" adtcore:type=\"{tid}\"{resp}{extra_attrs}>\
{parent}\
</{root}>",
        root = root,
        prefix = prefix,
        ns = ns,
        desc = xml_attr_escape(spec.description.trim()),
        name = xml_attr_escape(name.trim()),
        tid = obj_type.adt_type_id(),
        resp = resp,
        extra_attrs = extra_attrs,
        parent = parent,
    )
}

/// Package 富 payload（vsp 实证：attributes/superPackage/transport 完整结构）。
fn create_package_body(
    name: &str,
    spec: &CreateSpec,
    swc: &str,
    responsible: Option<&str>,
) -> String {
    let resp = responsible
        .map(|u| format!(" adtcore:responsible=\"{}\"", xml_attr_escape(u)))
        .unwrap_or_default();
    let super_pkg = if spec.devclass.trim().is_empty() {
        "<pack:superPackage/>".to_string()
    } else {
        format!(
            "<pack:superPackage adtcore:name=\"{}\" adtcore:type=\"DEVC/K\"/>",
            xml_attr_escape(spec.devclass.trim())
        )
    };
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
<pack:package xmlns:pack=\"http://www.sap.com/adt/packages\" \
xmlns:adtcore=\"http://www.sap.com/adt/core\" \
adtcore:description=\"{desc}\" adtcore:name=\"{name}\" adtcore:type=\"DEVC/K\"{resp}>\
<pack:attributes pack:packageType=\"development\"/>\
{super_pkg}\
<pack:applicationComponent/>\
<pack:transport><pack:softwareComponent pack:name=\"{swc}\"/><pack:transportLayer pack:name=\"\"/></pack:transport>\
<pack:translation/><pack:useAccesses/><pack:packageInterfaces/><pack:subPackages/>\
</pack:package>",
        desc = xml_attr_escape(spec.description.trim()),
        name = xml_attr_escape(name.trim()),
        super_pkg = super_pkg,
        swc = xml_attr_escape(swc),
    )
}

// 辅助：默认开发包（$TMP）
fn devclass_or_tmp(spec: &CreateSpec) -> String {
    let d = spec.devclass.trim();
    if d.is_empty() {
        "$TMP".into()
    } else {
        d.to_uppercase()
    }
}

/// ADT 创建单次 POST。返回 Err 时 message 已含 SAP 的说法。
pub(crate) async fn create_post_adt(
    adt: &AdtEndpoint,
    rel: &str,
    body: &str,
    transport: Option<&str>,
    content_type: &str,
) -> Result<(), RfcError> {
    let mut query: Vec<(&str, &str)> = Vec::new();
    if let Some(t) = transport.filter(|t| !t.trim().is_empty()) {
        query.push(("corrNr", t));
    }
    let resp = adt
        .request_raw(
            axum::http::Method::POST,
            rel,
            &query,
            Some(body.as_bytes()),
            Some(content_type),
            "*/*",
            &[], // 无额外头；CSRF 由网关自动处理
            None,
            None,
        )
        .await?;
    if (200..300).contains(&resp.status) {
        return Ok(());
    }
    let body_text = String::from_utf8_lossy(&resp.body).to_string();
    let (status, message, key) = if body_text.contains("exc:exception") {
        let e = adt_exception_error(&body_text, "ADT 创建对象失败");
        (e.status, e.message, e.key)
    } else {
        (
            502u16,
            format!(
                "ADT 创建失败（{}）: {}",
                resp.status,
                truncate(&body_text, 300)
            ),
            "CREATE_FAILED".to_string(),
        )
    };
    Err(RfcError {
        code: -1,
        status,
        message,
        key,
    })
}

/// ADT 标准创建（Eclipse/vsp/abapfs 同款 objectcreation XML POST）。
/// 适用于所有类型；Function 在组缺失时自动经 ADT 建组后重试一次。
async fn create_object_adt(
    adt: &AdtEndpoint,
    obj_type: ObjectType,
    name: &str,
    group: &str,
    spec: &CreateSpec,
    responsible: Option<&str>,
) -> Result<(), RfcError> {
    let transport = spec.transport.as_deref();
    if obj_type == ObjectType::Package {
        // 软件组件因系统而异（A4H 认 ZLOCAL、BTP trial 认 LOCAL…）——逐个候选试，
        // 全部落败返回最后一个错误（vsp/本网关真机双实证）
        let mut candidates: Vec<String> = Vec::new();
        if let Some(swc) = spec
            .software_component
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            candidates.push(swc.trim().to_string());
        }
        for fallback in ["ZLOCAL", "LOCAL", "HOME"] {
            if !candidates.iter().any(|c| c.eq_ignore_ascii_case(fallback)) {
                candidates.push(fallback.to_string());
            }
        }
        let mut last: Option<RfcError> = None;
        for swc in &candidates {
            let body = create_package_body(name, spec, swc, responsible);
            match create_post_adt(adt, "packages", &body, transport, "application/*").await {
                Ok(()) => return Ok(()),
                Err(e) if is_already_exists(&e.message) => return Err(e),
                Err(e) => last = Some(e),
            }
        }
        return Err(last.unwrap_or_else(|| RfcError {
            code: -1,
            status: 502,
            message: "ADT 创建包失败（无可用软件组件候选）".into(),
            key: "CREATE_FAILED".into(),
        }));
    }

    // Function：组不存在 → 先经 ADT 建组再重试。组的包候选：显式 → $TMP → ZLOCAL
    // （A4H $TMP 可用；ABAP Cloud Trial 常要求 ZLOCAL。ADT 建组在该环境同样有效——
    //  这是 RFC RS_FUNCTION_POOL_INSERT「返回成功却不写 TADIR」限制的正解）
    if obj_type == ObjectType::Function {
        let (rel, _, _) = obj_type.creation(group);
        let body = create_body_simple(obj_type, name, group, spec, responsible);
        let first = create_post_adt(adt, &rel, &body, transport, "application/*").await;
        let group_missing = match &first {
            Err(e) => e.key == "ADT_ExceptionResourceNotFound" || e.message.contains("not exist"),
            Ok(()) => false,
        };
        if !group_missing {
            return first;
        }
        for dev in dedup_candidates(&devclass_or_tmp(spec), &["ZLOCAL"]) {
            let gspec = CreateSpec {
                description: format!("function group {}", group.trim().to_uppercase()),
                devclass: dev,
                transport: spec.transport.clone(),
                software_component: None,
            };
            let (grel, _, _) = ObjectType::FunctionGroup.creation("");
            let gbody =
                create_body_simple(ObjectType::FunctionGroup, group, "", &gspec, responsible);
            match create_post_adt(adt, &grel, &gbody, transport, "application/*").await {
                // 建组成（或组其实已在——并发场景）即跳出；失败换下一个包候选
                Ok(()) => break,
                Err(ref e2) if is_already_exists(&e2.message) => break,
                Err(_) => continue,
            }
        }
        // 组就位（或建组失败——FM 重试自己会给准确错误）后重试一次
        return create_post_adt(adt, &rel, &body, transport, "application/*").await;
    }

    let (rel, _, _) = obj_type.creation(group);
    // blueSource/MSAG 创建契约不含 responsible（服务端自动记创建用户），不带更稳
    let responsible =
        if obj_type.is_blue_ddic() || matches!(obj_type, ObjectType::Bdef | ObjectType::Msag) {
            None
        } else {
            responsible
        };
    let body = create_body_simple(obj_type, name, group, spec, responsible);
    create_post_adt(
        adt,
        &rel,
        &body,
        transport,
        obj_type.creation_content_type(),
    )
    .await
}

/// 去重的包候选列表（首项显式给出，后接 fallback）。
fn dedup_candidates(explicit: &str, fallbacks: &[&str]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if !explicit.trim().is_empty() {
        out.push(explicit.trim().to_uppercase());
    }
    for f in fallbacks {
        if !out.iter().any(|c| c.eq_ignore_ascii_case(f)) {
            out.push(f.to_string());
        }
    }
    out
}

/// 创建对象（对外入口）：**ADT-first**，prog/func 在 ADT 不可用/失败时回退 RFC RPY 路径。
/// prog/func 的 RFC 路径（实测可用、无 schema 猜谜）保留为兜底；其余类型只有 ADT 通道。
pub async fn create_object(
    sys: &std::sync::Arc<crate::systems::SystemHandle>,
    obj_type: ObjectType,
    name: &str,
    group: &str,
    spec: &CreateSpec,
) -> Result<(), RfcError> {
    // 策略护栏（v1.0.0 P4.12）：创建的包白名单（spec.devclass 直接可知——
    // 无需 TADIR 解析）+ 传输白名单
    crate::policy::ensure_repo_package_allowed(sys, &spec.devclass)?;
    crate::policy::ensure_transport_allowed(sys, spec.transport.as_deref())?;
    if spec.description.trim().is_empty() {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: "description 必填（SAP 对象需要 title/short text）".into(),
            key: "CREATE_DESC_REQUIRED".into(),
        });
    }
    if obj_type.needs_group() && group.trim().is_empty() {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: "func 创建需要 group（函数组），或传 group_hint 由网关反解".into(),
            key: "CREATE_GROUP_REQUIRED".into(),
        });
    }
    // ADT 端点按系统：未启用时 prog/func 直接走 RFC 回退，其余类型报 503
    let adt_result = match sys.adt.as_ref() {
        Some(adt) => create_object_adt(adt, obj_type, name, group, spec, Some(adt.user())).await,
        None => Err(crate::adt::adt_disabled()),
    };
    match adt_result {
        Ok(()) => Ok(()),
        // 已存在：重试任何路径都无意义，直接给 409
        Err(e) if is_already_exists(&e.message) => Err(RfcError {
            code: -1,
            status: 409,
            message: e.message,
            key: "OBJECT_EXISTS".into(),
        }),
        // prog/func：ADT 失败回退 RFC（老系统 ADT 服务缺失 / RPY 在该系统更宽容）
        Err(e) if matches!(obj_type, ObjectType::Program | ObjectType::Function) => {
            match create_object_rfc(sys, obj_type, name, group, spec).await {
                Ok(()) => Ok(()),
                Err(_) => Err(e), // RFC 也失败：ADT 的错误信息通常更标准，回抛 ADT 错误
            }
        }
        Err(e) => Err(e),
    }
}

/// RFC 通道创建（prog=RPY_PROGRAM_INSERT、func=RPY_FUNCTIONMODULE_INSERT + 自动建组）。
/// 仅作为 ADT 通道的回退；逻辑与历史版本一致（含 ABAP Cloud Trial 的 TADIR 自检）。
async fn create_object_rfc(
    sys: &std::sync::Arc<crate::systems::SystemHandle>,
    obj_type: ObjectType,
    name: &str,
    group: &str,
    spec: &CreateSpec,
) -> Result<(), RfcError> {
    match obj_type {
        ObjectType::Program => {
            let pname = name.to_uppercase();
            let title = spec.description.clone();
            let devclass = devclass_or_tmp(spec);
            let transport = spec.transport.clone().unwrap_or_default();
            let exec_sys = std::sync::Arc::clone(sys);
            crate::runtime::run_blocking(std::sync::Arc::clone(sys), move |conn| {
                let req = crate::api::InvokeRequest {
                    func_name: "RPY_PROGRAM_INSERT".to_string(),
                    inputs: HashMap::from([
                        (
                            "PROGRAM_NAME".to_string(),
                            ScalarValue::Chars(pname.clone()),
                        ),
                        (
                            "PROGRAM_TYPE".to_string(),
                            ScalarValue::Chars("1".to_string()),
                        ),
                        (
                            "TITLE_STRING".to_string(),
                            ScalarValue::Chars(title.clone()),
                        ),
                        (
                            "DEVELOPMENT_CLASS".to_string(),
                            ScalarValue::Chars(devclass.clone()),
                        ),
                        // 免交互 + 直接保存
                        (
                            "SUPPRESS_DIALOG".to_string(),
                            ScalarValue::Chars("X".to_string()),
                        ),
                        (
                            "SAVE_INACTIVE".to_string(),
                            ScalarValue::Chars(" ".to_string()),
                        ),
                        ("TEMPORARY".to_string(), ScalarValue::Chars(" ".to_string())),
                        ("STATUS".to_string(), ScalarValue::Chars("A".to_string())),
                        (
                            "APPLICATION".to_string(),
                            ScalarValue::Chars(" ".to_string()),
                        ),
                        (
                            "AUTHORIZATION_GROUP".to_string(),
                            ScalarValue::Chars(" ".to_string()),
                        ),
                        ("EDIT_LOCK".to_string(), ScalarValue::Chars(" ".to_string())),
                        (
                            "TRANSPORT_NUMBER".to_string(),
                            ScalarValue::Chars(transport.clone()),
                        ),
                    ]),
                    ..Default::default()
                };
                let _ = crate::invoke_engine::execute_collect(&exec_sys, conn, &req)?;
                // SOURCE 不在此写（实测 trial 上 INSERT 的 SOURCE 表不落盘）——
                // 壳建好后由调用方走 PUT source/main 写入并激活
                Ok::<(), RfcError>(())
            })
            .await
        }
        ObjectType::Function => {
            let fname = name.to_uppercase();
            let fgroup = group.trim().to_uppercase();
            let short = spec.description.clone();
            let transport = spec.transport.clone().unwrap_or_default();
            let devclass = devclass_or_tmp(spec);
            let exec_sys = std::sync::Arc::clone(sys);
            let fm_insert = |fname: String, fgroup: String, short: String, transport: String| {
                let exec_sys = std::sync::Arc::clone(&exec_sys);
                move |conn: &crate::connection::RfcConnection| -> Result<(), RfcError> {
                    let req = InvokeRequest {
                        func_name: "RPY_FUNCTIONMODULE_INSERT".to_string(),
                        inputs: HashMap::from([
                            ("FUNCNAME".to_string(), ScalarValue::Chars(fname.clone())),
                            (
                                "FUNCTION_POOL".to_string(),
                                ScalarValue::Chars(fgroup.clone()),
                            ),
                            ("SHORT_TEXT".to_string(), ScalarValue::Chars(short.clone())),
                            ("CORRNUM".to_string(), ScalarValue::Chars(transport.clone())),
                        ]),
                        ..Default::default()
                    };
                    let _ = crate::invoke_engine::execute_collect(&exec_sys, conn, &req)?;
                    Ok(())
                }
            };
            match crate::runtime::run_blocking(
                std::sync::Arc::clone(sys),
                fm_insert(
                    fname.clone(),
                    fgroup.clone(),
                    short.clone(),
                    transport.clone(),
                ),
            )
            .await
            {
                Ok(()) => Ok(()),
                // 组不存在 → 自动建组（RS_FUNCTION_POOL_INSERT）后重试一次。
                Err(e) if e.key.contains("INVALID_FUNCTION_POOL") || e.message.contains("652") => {
                    let pool_insert = |g: String, desc: String, dev: String, tr: String| {
                        let exec_sys = std::sync::Arc::clone(&exec_sys);
                        move |conn: &crate::connection::RfcConnection| -> Result<(), RfcError> {
                            let req = InvokeRequest {
                                func_name: "RS_FUNCTION_POOL_INSERT".to_string(),
                                inputs: HashMap::from([
                                    ("FUNCTION_POOL".to_string(), ScalarValue::Chars(g.clone())),
                                    ("SHORT_TEXT".to_string(), ScalarValue::Chars(desc.clone())),
                                    ("DEVCLASS".to_string(), ScalarValue::Chars(dev.clone())),
                                    ("CORRNUM".to_string(), ScalarValue::Chars(tr.clone())),
                                    (
                                        "SUPPRESS_CORR_CHECK".to_string(),
                                        ScalarValue::Chars("X".to_string()),
                                    ),
                                    (
                                        "SUPPRESS_LANGUAGE_CHECK".to_string(),
                                        ScalarValue::Chars("X".to_string()),
                                    ),
                                    (
                                        "AUTHORITY_CHECK".to_string(),
                                        ScalarValue::Chars(" ".to_string()),
                                    ),
                                    ("NAMESPACE".to_string(), ScalarValue::Chars(" ".to_string())),
                                    (
                                        "RESPONSIBLE".to_string(),
                                        ScalarValue::Chars(" ".to_string()),
                                    ),
                                    (
                                        "UNICODE_CHECKS".to_string(),
                                        ScalarValue::Chars(" ".to_string()),
                                    ),
                                ]),
                                ..Default::default()
                            };
                            let _ = crate::invoke_engine::execute_collect(&exec_sys, conn, &req)?;
                            Ok(())
                        }
                    };
                    let mut last_err: Option<RfcError> = None;
                    let mut candidates: Vec<String> = vec![devclass.clone()];
                    for fallback in ["ZLOCAL", "$TMP"] {
                        if !candidates.iter().any(|c| c.eq_ignore_ascii_case(fallback)) {
                            candidates.push(fallback.to_string());
                        }
                    }
                    for dev in candidates {
                        match crate::runtime::run_blocking(
                            std::sync::Arc::clone(sys),
                            pool_insert(fgroup.clone(), short.clone(), dev, transport.clone()),
                        )
                        .await
                        {
                            Ok(()) => {
                                last_err = None;
                                break;
                            }
                            // 组已存在的场景不算失败（并发/重复创建）
                            Err(e2) if e2.key.contains("POOL") && e2.message.contains("exist") => {
                                last_err = None;
                                break;
                            }
                            Err(e2) => last_err = Some(e2),
                        }
                    }
                    if let Some(e2) = last_err {
                        return Err(e2);
                    }
                    let resp_group = fgroup.clone();
                    let r = crate::runtime::run_blocking(
                        std::sync::Arc::clone(sys),
                        fm_insert(fname, fgroup.clone(), short, transport),
                    )
                    .await;
                    let fgroup = resp_group;
                    // ABAP Cloud Trial 自检：RS_FUNCTION_POOL_INSERT 可能返回成功
                    // 却不写 TADIR（组对象实际不存在）——后续 ADT 写入会以
                    // "FUGR cannot be created without a package" 失败。提前检出，
                    // 给出可操作的错误而不是静默假成功。
                    if r.is_ok() {
                        let g_chk = fgroup.clone();
                        let tadir_sys = std::sync::Arc::clone(sys);
                        let registered =
                            crate::runtime::run_blocking(std::sync::Arc::clone(sys), move |conn| {
                                let rows = crate::discovery::read_table(
                                    &tadir_sys.meta,
                                    conn,
                                    "TADIR",
                                    &["OBJECT".to_string(), "OBJ_NAME".to_string()],
                                    &crate::discovery::where_lines(&format!(
                                        "OBJECT = 'FUGR' AND OBJ_NAME = '{}'",
                                        g_chk
                                    )),
                                    1,
                                    '\u{1}',
                                )
                                .unwrap_or_default();
                                Ok::<bool, RfcError>(!rows.is_empty())
                            })
                            .await
                            .unwrap_or(true);
                        if !registered {
                            return Err(RfcError {
                                code: -1,
                                status: 502,
                                message: format!(
                                    "函数组 {fgroup} 创建后未在 TADIR 注册（ABAP Cloud Trial 上 RPY 建组受限）。\
请在 SE80/ADT 手工创建该组（package 如 ZLOCAL）后重试"
                                ),
                                key: "FUGR_NOT_REGISTERED".into(),
                            });
                        }
                    }
                    r
                }
                Err(e) => Err(e),
            }
        }
        _ => Err(RfcError {
            code: -1,
            status: 502,
            message: "该对象类型无 RFC 创建通道（仅 ADT）".into(),
            key: "CREATE_NO_RFC_FALLBACK".into(),
        }),
    }
}

// （CreateSpec 直接手工构造，无需 clone helper）

/// 写入（可选对象不存在时先建壳）：PUT source 语义的共享入口。
/// `create_desc` 为 Some 时启用自动创建（描述即 title）。
/// 写入选项（maybe_create 系列共用）
pub struct WriteOpts<'a> {
    pub transport: Option<&'a str>,
    pub activate: bool,
    /// Some(description) 启用「对象不存在时自动创建」
    pub create_desc: Option<&'a str>,
    /// 函数模块写入后设为 remote-enabled（processingType=rfc，元数据 PUT）
    pub rfc_enabled: bool,
    /// 随代码写入的接口文档（func 类）：存入注册表条目、流入 OpenAPI 目录正文。
    /// None = 不动条目已有文档；Some("") 视为未提供。
    pub doc: Option<&'a str>,
}

pub async fn write_object_maybe_create(
    sys: &std::sync::Arc<crate::systems::SystemHandle>,
    obj_type: ObjectType,
    name: &str,
    group: &str,
    source: &str,
    opts: &WriteOpts<'_>,
) -> Result<WriteOutcome, RfcError> {
    let WriteOpts {
        transport,
        activate,
        create_desc,
        rfc_enabled,
        doc,
    } = *opts;
    match write_object_source(
        sys,
        obj_type,
        name,
        group,
        source,
        transport,
        activate,
        rfc_enabled,
        doc,
    )
    .await
    {
        Ok(o) => {
            drain_pool_after_write(sys, obj_type);
            Ok(o)
        }
        Err(e) if create_desc.is_some() && is_object_not_exist(&e) => {
            let spec = CreateSpec {
                description: create_desc.unwrap_or_default().to_string(),
                devclass: String::new(),
                transport: transport.map(str::to_string),
                software_component: None,
            };
            create_object(sys, obj_type, name, group, &spec).await?;
            let out = write_object_source(
                sys,
                obj_type,
                name,
                group,
                source,
                transport,
                activate,
                rfc_enabled,
                doc,
            )
            .await?;
            drain_pool_after_write(sys, obj_type);
            Ok(out)
        }
        Err(e) => Err(e),
    }
}

/// 唯一匹配查找替换（可选对象不存在时先建壳）：POST replace 语义的共享入口。
/// 返回写入 outcome（外加 replaced 标记在 `replaced` 字段）。
pub async fn replace_object_maybe_create(
    sys: &std::sync::Arc<crate::systems::SystemHandle>,
    obj_type: ObjectType,
    name: &str,
    group: &str,
    old_string: &str,
    new_string: &str,
    opts: &WriteOpts<'_>,
) -> Result<serde_json::Value, RfcError> {
    let WriteOpts {
        transport,
        activate,
        create_desc,
        rfc_enabled,
        doc,
    } = *opts;
    let adt = sys.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
    let current = match read_current_source(adt, obj_type, name, group).await {
        Ok(c) => c,
        Err(e) if create_desc.is_some() && is_object_not_exist(&e) => {
            let spec = CreateSpec {
                description: create_desc.unwrap_or_default().to_string(),
                devclass: String::new(),
                transport: transport.map(str::to_string),
                software_component: None,
            };
            create_object(sys, obj_type, name, group, &spec).await?;
            String::new()
        }
        Err(e) => return Err(e),
    };
    let updated = find_and_replace(&current, old_string, new_string).map_err(|m| RfcError {
        code: -1,
        status: 400,
        message: m,
        key: "REPLACE_FAILED".into(),
    })?;
    if updated == current {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: "替换后内容与原文相同".into(),
            key: "REPLACE_NO_CHANGE".into(),
        });
    }
    let outcome = write_object_source(
        sys,
        obj_type,
        name,
        group,
        &updated,
        transport,
        activate,
        rfc_enabled,
        doc,
    )
    .await?;
    drain_pool_after_write(sys, obj_type);
    let mut v = serde_json::to_value(&outcome).unwrap_or_default();
    v["replaced"] = serde_json::json!(true);
    Ok(v)
}

/// 判断写入错误是否为「对象不存在」（可配合 create:true 自动建壳重试）。
pub fn is_object_not_exist(err: &RfcError) -> bool {
    (err.status == 409 && err.key == "ADT_ExceptionResourceNotFound")
        || err.message.contains("does not exist")
}

/// 写钩子的池侧失效：func/fugr 变更影响 SAP 按连接缓存的函数组加载——
/// 排干空闲 RFC 连接，让下一次调用必然重建连接、重新加载组。
/// （FUNC_CACHE 的清理在 write_object_source/delete_object 内部已做。）
/// 对其他类型是无害空操作。
pub fn drain_pool_after_write(
    sys: &std::sync::Arc<crate::systems::SystemHandle>,
    obj_type: ObjectType,
) {
    if matches!(obj_type, ObjectType::Function | ObjectType::FunctionGroup) {
        sys.pool.drain_idle();
    }
}

/// 编排写入：锁 → PUT 源码 →（可选）rfc 元数据 PUT → 解锁 → 激活。
///
/// - `transport`: 调用方指定的传输请求号；未指定时复用对象已绑定的
///   CORRNR（vsp issue #144：已捕获对象不传会收到假 409）；
/// - `rfc_enabled`: 仅 Function；在同一把锁下 PUT 模块元数据把
///   processingType 置为 rfc（描述先读回再带上——PUT 是整文档替换，vsp 实证）；
/// - 函数模块源码先做 SEDI 规范化（经典 `*" 注释块`签名 → FUNCTION 语句内联，
///   见 [`normalize_function_source`]），否则新版 ADT 以 400
///   "Parameter comment blocks are not allowed" 拒收；
/// - 激活是逻辑结果不是传输错误：失败时 Ok(WriteOutcome{activated:
///   Some(失败详情)})，由调用方决定如何呈现；
/// - PUT 失败会尽力解锁后返回错误，避免泄漏孤儿锁。
#[allow(clippy::too_many_arguments)]
pub async fn write_object_source(
    sys: &std::sync::Arc<crate::systems::SystemHandle>,
    obj_type: ObjectType,
    name: &str,
    group: &str,
    source: &str,
    transport: Option<&str>,
    activate: bool,
    rfc_enabled: bool,
    doc: Option<&str>,
) -> Result<WriteOutcome, RfcError> {
    write_object_source_in(
        sys,
        obj_type,
        name,
        group,
        source,
        transport,
        activate,
        rfc_enabled,
        doc,
        None,
    )
    .await
}

/// `include`：类测试包含（Some("testclasses") → PUT {base}/includes/testclasses），
/// 其余 None = source/main。
#[allow(clippy::too_many_arguments)]
pub async fn write_object_source_in(
    sys: &std::sync::Arc<crate::systems::SystemHandle>,
    obj_type: ObjectType,
    name: &str,
    group: &str,
    source: &str,
    transport: Option<&str>,
    activate: bool,
    rfc_enabled: bool,
    doc: Option<&str>,
    include: Option<&str>,
) -> Result<WriteOutcome, RfcError> {
    // 策略护栏（v1.0.0 P4.12）：传输白名单 + 写目标包白名单（共享层强制——
    // REST 与 MCP 同走此函数）
    crate::policy::ensure_transport_allowed(sys, transport)?;
    crate::policy::ensure_object_write_allowed(sys, &obj_type, name, group).await?;
    // 源码写入的 best-effort 表名扫描（denied_tables 对写源码的兜底——上游
    // 对 setObjectSource 同款文本扫描）
    for table in crate::policy::scan_abap_tables(source) {
        crate::policy::ensure_table_allowed(sys, &table)?;
    }
    let adt = sys.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
    // include 变体前置校验：仅 class 的 "testclasses" 合法。不认识就 400——
    // 静默降级会把测试类源码写进 source/main（覆盖主源码）
    match include {
        None | Some("testclasses") => {}
        Some(other) => {
            return Err(RfcError {
                code: -1,
                status: 400,
                message: format!(
                    "不支持的 include 变体 \"{}\"（仅 class 支持 \"testclasses\"）",
                    other
                ),
                key: "INCLUDE_UNSUPPORTED".into(),
            });
        }
    }
    if include.is_some() && obj_type != ObjectType::Class {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: "include 变体仅支持 class 类型".into(),
            key: "INCLUDE_UNSUPPORTED".into(),
        });
    }
    if !obj_type.has_source() {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: "该对象类型无源码资源（package 只有元数据）".into(),
            key: "NO_SOURCE_RESOURCE".into(),
        });
    }
    // 表/结构（blue 对象）不走锁编排：etag 乐观并发，单独通道。
    // 成功后清 TYPE_CACHE——结构定义变更要立即反映到字段展开
    //（/api/ddic/type 与结构/表参数的字段清单）。
    if obj_type.is_blue_ddic() {
        let outcome = write_ddic_source(adt, obj_type, name, source, transport, activate).await;
        if outcome.is_ok() {
            let cleared = sys.meta.invalidate_type(name.trim());
            if cleared {
                tracing::debug!(r#type = %name.trim(), "写后清除 TYPE_CACHE 条目");
            }
        }
        return outcome;
    }
    let type_name = obj_type.api_name();
    let base = obj_type.base_rel(name, group);
    let mut source_rel = obj_type.source_rel(name, group);
    // 类测试包含（CCAU）：源码写入 include 资源本身（ED1/752 上不存在
    // .../testclasses/source/main 子资源形态）。URI 强制小写——ED1/752 的
    // URI mapper 只认小写。首写（include 尚不存在）走 POST 创建语义，
    // ⚠️ ED1/752 实证：该路径最终被服务端 403「当前编辑中」卡住，首建
    // 需 SE24/Eclipse 手动完成；include 已存在时的更新流程未及验证。
    let is_test_incl = include == Some("testclasses") && obj_type == ObjectType::Class;
    if is_test_incl {
        source_rel = format!("{}/includes/testclasses", base).to_lowercase();
    }
    // FM 源码规范化：经典注释块签名在这台 SEDI 系统会被拒收
    let source_owned: String;
    let source = if obj_type == ObjectType::Function {
        source_owned = normalize_function_source(source);
        &source_owned
    } else {
        source
    };
    let mut warnings = Vec::new();

    // ⓪ 建立专用 stateful 会话：锁的签发、token 的签发必须同源，
    //    否则柄是死的（无状态签发）或请求被拒（跨会话 token）。
    //    会话与锁同建在对象容器（类）上——include URL 上出生的会话里
    //    锁不可用（ED1/752 实证）。
    let sess_base = base.clone();
    let mut sess = WriteSession::establish(adt, &sess_base).await?;

    // ① 锁。部分旧补丁级别（ED1/752 实证）的 ADT URI mapper 只认小写 URI：
    //    大写锁定报 uriMappingError，小写正常（GET 两种大小写都通）。
    //    命中 uriMappingError 时降级小写 base 重试一次，后续 PUT/元数据/
    //    解锁/激活沿用降级后的 base（会话与 URL 大小写无关）。
    let mut base = base;
    if is_test_incl {
        base = base.to_lowercase();
    }
    // 锁目标：一律对象容器（类）——除 testclasses：include 保存校验的正是
    // CCAU 自己的锁（持类锁保存报 403「当前编辑中」/「已在请求中锁定」，
    // 无锁保存报 423）。include 锁经 lock_object 内的参数降级链取得。
    let mut lock_base = if is_test_incl {
        source_rel.clone()
    } else {
        base.clone()
    };
    let lock = match lock_object(adt, &lock_base, &mut sess).await {
        Ok(l) => l,
        Err(e) if e.key == "ADT_uriMappingError" => {
            tracing::warn!(base = %base, "ADT 锁定 uriMappingError，降级小写 URI 重试");
            base = base.to_lowercase();
            source_rel = source_rel.to_lowercase();
            lock_base = lock_base.to_lowercase();
            lock_object(adt, &lock_base, &mut sess).await?
        }
        Err(e) => return Err(e),
    };
    let transport_used = transport
        .map(str::to_string)
        .filter(|t| !t.trim().is_empty())
        .or_else(|| {
            let c = lock.corrnr.trim();
            (!c.is_empty()).then(|| c.to_string())
        });

    // ② PUT 源码；失败先解锁再报错（不留孤儿锁）
    // testclasses 首写：POST 创建语义 + version=inactive + 不带 corrNr
    //（include 尚未进入传输请求对象清单，ED1 实证带 corrNr 时保存报 SaveFailure）
    let mut put_query: Vec<(String, String)> =
        vec![("lockHandle".into(), lock.lock_handle.clone())];
    if is_test_incl {
        put_query.push(("version".into(), "inactive".into()));
    }
    if let Some(t) = transport_used.as_ref().filter(|_| !is_test_incl) {
        put_query.push(("corrNr".into(), t.clone()));
    }
    let put_query_ref: Vec<(&str, &str)> = put_query
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    // testclasses 首写用 POST：PUT 对尚不存在的 include 报 SaveFailure
    // 「CCAU 不具有任何非活动版本」（ED1/752 实证），POST+include 锁才是创建语义
    let write_method = if is_test_incl {
        axum::http::Method::POST
    } else {
        axum::http::Method::PUT
    };
    let put_resp = match adt
        .request_raw(
            write_method,
            &source_rel,
            &put_query_ref,
            Some(source.as_bytes()),
            Some("text/plain; charset=utf-8"),
            "*/*",
            STATEFUL,
            sess.cookie_header().as_deref(),
            Some(sess.token.as_str()),
        )
        .await
    {
        Ok(r) => r,
        Err(e) => {
            // 尽力解锁；解锁失败只记警告
            if let Err(w) = unlock_object(adt, &lock_base, &lock.lock_handle, &mut sess).await {
                warnings.push(w);
            }
            drop_session(adt, &base, &sess).await;
            return Err(RfcError {
                code: -1,
                status: 502,
                message: format!("写入源码失败: {}", e.message),
                key: "ADT_WRITE_FAILED".into(),
            });
        }
    };
    sess.absorb(&put_resp);
    if !(200..300).contains(&put_resp.status) {
        if let Err(w) = unlock_object(adt, &lock_base, &lock.lock_handle, &mut sess).await {
            warnings.push(w);
        }
        drop_session(adt, &base, &sess).await;
        let body = String::from_utf8_lossy(&put_resp.body);
        let (status, key) = if put_resp.status == 409 {
            (409u16, "OBJECT_LOCKED".to_string())
        } else if put_resp.status == 412 {
            (412, "ETAG_CONFLICT".to_string())
        } else {
            (502, "ADT_WRITE_FAILED".to_string())
        };
        return Err(RfcError {
            code: -1,
            status,
            message: format!(
                "写入源码失败（ADT 返回 {}）: {}",
                put_resp.status,
                truncate(&body, 300)
            ),
            key,
        });
    }

    // ②' 同一把锁下把 FM 设为 remote-enabled（元数据 PUT；源码已落库，
    //     失败不回滚只降级为警告 + rfc_enabled:false）
    let mut rfc_result: Option<bool> = None;
    if rfc_enabled && obj_type == ObjectType::Function {
        match fm_set_rfc_enabled(
            adt,
            &base,
            &group_or_name(obj_type, name, group),
            &mut sess,
            &lock.lock_handle,
            transport_used.as_deref(),
        )
        .await
        {
            Ok(()) => rfc_result = Some(true),
            Err(w) => {
                warnings.push(format!("设置 remote-enabled 失败: {}", w));
                rfc_result = Some(false);
            }
        }
    }

    // ③ 先解锁再激活（SAP 要求：不解锁时对象自身 ENQUEUE 以 403 拒绝激活）
    if let Err(w) = unlock_object(adt, &lock_base, &lock.lock_handle, &mut sess).await {
        warnings.push(w);
    }
    drop_session(adt, &base, &sess).await;

    // ④ 激活（逻辑结果，不升为传输错误；M2 核账：全类型 inactive 清单
    //    反核 + 静默取消单对象重试——金标 success=true ⟺ 不在清单）
    let name_upper = name.trim().to_uppercase();
    let activated = if activate {
        Some(verified_activation(adt, &base, &name_upper, &mut warnings).await?)
    } else {
        None
    };

    // ⑤ 缓存失效：函数写入成功即清 FUNC_CACHE——下一次接口自省/auto_outputs
    //    必然拿到新签名（否则读到的是写入前的快照）。另外两层各有着落：SAP 侧
    //    函数组加载按连接缓存（池排干由调用方 drain_pool_after_write 处理）；
    //    SDK 描述符缓存按 SYSID 进程级持有、换连接刷不掉，必须用
    //    RfcRemoveFunctionDesc 点名移除（v0.18.1 起写后即做，删除重建的新签名
    //    立即可调，无需 reload/重启——A4H 实测闭环）。
    if obj_type == ObjectType::Function {
        let cleared = sys.meta.invalidate_function(name.trim());
        if cleared {
            tracing::debug!(func = %name.trim(), "写后清除 FUNC_CACHE 条目");
        }
        if let Some(sysid) = sys.sysid() {
            let removed = crate::connection::drop_sdk_function_desc(&sysid, name.trim());
            tracing::debug!(func = %name.trim(), removed, "写后移除 SDK 描述符缓存条目");
        }
    }

    // ⑥ 注册表自动登记：remote-enabled 函数写入成功即获得 draft 条目
    //    （幂等；保留 Agent 已写的 intent/notes）。doc 随代码更新条目文档。
    //    登记失败只降级为警告——注册表是网关本地状态，绝不让它影响 SAP 写入结果。
    let mut registered_alias = None;
    if obj_type == ObjectType::Function && rfc_result == Some(true) {
        let doc = doc.filter(|d| !d.trim().is_empty());
        // ⚠️ 参数顺序：auto_register_func(func_name, system, ...)——2026-11-05
        // A4H 实测发现 v0.15 起两个实参传反（别名成了系统名 a4h-2/a4h-3、
        // func_name 字段成了 "A4H"，交付端口对这些条目全部失效）
        match crate::registry::auto_register_func(
            &name_upper,
            &sys.name,
            (!group.trim().is_empty()).then(|| group.trim()),
            doc,
        ) {
            Ok(alias) => registered_alias = Some(alias),
            Err(e) => warnings.push(format!("注册表自动登记失败（不影响写入）: {}", e.message)),
        }
    }

    Ok(WriteOutcome {
        obj_type: type_name.to_string(),
        name: name.trim().to_uppercase(),
        group: obj_type.needs_group().then(|| group.to_uppercase()),
        source_url: source_rel,
        written: true,
        transport_used,
        rfc_enabled: rfc_result,
        registered_alias,
        activated,
        warnings,
    })
}

/// 表/结构（blue 对象）写入编排：GET etag → PUT 源码 → 激活。**全程无锁**。
///
/// DDIC 表和结构是「源码化 DDIC」，ADT 对它们不用编辑锁而用 etag 乐观并发——
/// 没有 stateful 会话、没有 lockHandle，也就没有 423 InvalidLockHandle 一族
/// 的问题（与 prog/class 的锁编排是两套并发模型）。etag 有两个真机实证的
/// 怪癖，都已在实现里吸收：
///
/// - **裸 `text/plain`**：服务端把请求的 content-type 字符串算进 etag，
///   GET（Accept）与 PUT（Content-Type）不一致就 412——charset 后缀都不行；
/// - **If-Match 不带引号**：ADT 把引号当作 etag 值的一部分（RFC 7232 反例）。
///
/// 对象不存在时 GET 的错误经 [`adt_exception_error`] 归一为
/// 409/ADT_ExceptionResourceNotFound，与锁编排路径同形态——
/// `create:true` 的建壳重试因此对表/结构同样生效。
async fn write_ddic_source(
    adt: &AdtEndpoint,
    obj_type: ObjectType,
    name: &str,
    source: &str,
    transport: Option<&str>,
    activate: bool,
) -> Result<WriteOutcome, RfcError> {
    let base = obj_type.base_rel(name, "");
    let source_rel = obj_type.source_rel(name, "");

    // ① GET 现源拿 etag（裸 text/plain，与 PUT 的 Content-Type 同串）
    let get_resp = adt
        .request_raw(
            axum::http::Method::GET,
            &source_rel,
            &[],
            None,
            None,
            "text/plain",
            &[],
            None,
            None,
        )
        .await?;
    if !(200..300).contains(&get_resp.status) {
        let body = String::from_utf8_lossy(&get_resp.body).to_string();
        if body.contains("exc:exception") {
            // 对象缺失的 ADT 说法是 "Error while importing object X from the
            // database"——归一后 is_object_not_exist 可识别
            return Err(adt_exception_error(&body, "读取 DDIC 源码失败"));
        }
        return Err(RfcError {
            code: -1,
            status: 502,
            message: format!(
                "读取 DDIC 源码失败（ADT 返回 {}）: {}",
                get_resp.status,
                truncate(&body, 300)
            ),
            key: "ADT_SOURCE_UNAVAILABLE".into(),
        });
    }
    let etag = get_resp.etag.ok_or_else(|| RfcError {
        code: -1,
        status: 502,
        message: "DDIC 源码读取成功但未返回 ETag（无法做乐观并发写入）".into(),
        key: "ETAG_MISSING".into(),
    })?;

    // ② PUT（If-Match 裸值；corrNr 仅显式给 transport 时带——无锁响应可复用）
    let transport_used = transport
        .map(str::to_string)
        .filter(|t| !t.trim().is_empty());
    let mut query: Vec<(&str, &str)> = Vec::new();
    if let Some(t) = transport_used.as_deref() {
        query.push(("corrNr", t));
    }
    let put_resp = adt
        .request_raw(
            axum::http::Method::PUT,
            &source_rel,
            &query,
            Some(source.as_bytes()),
            Some("text/plain"),
            "*/*",
            &[("If-Match", etag.as_str())],
            None,
            None,
        )
        .await?;
    if !(200..300).contains(&put_resp.status) {
        let body = String::from_utf8_lossy(&put_resp.body).to_string();
        let (status, key) = if put_resp.status == 412 {
            (412u16, "ETAG_CONFLICT".to_string())
        } else if put_resp.status == 409 {
            (409, "OBJECT_LOCKED".to_string())
        } else {
            (502, "ADT_WRITE_FAILED".to_string())
        };
        return Err(RfcError {
            code: -1,
            status,
            message: format!(
                "写入 DDIC 源码失败（ADT 返回 {}）: {}",
                put_resp.status,
                truncate(&body, 300)
            ),
            key,
        });
    }

    // ③ 激活（与锁编排同一通道；逻辑结果，不升为传输错误）
    let name_upper = name.trim().to_uppercase();
    let mut warnings: Vec<String> = Vec::new();
    // ③' 激活核账（M2 推广到全类型；此处原为 tabl/stru 专属反核，静默取消
    //     时单对象重试是新增——此前只改判不重试）
    let activated = if activate {
        Some(verified_activation(adt, &base, &name_upper, &mut warnings).await?)
    } else {
        None
    };

    Ok(WriteOutcome {
        obj_type: obj_type.api_name().to_string(),
        name: name_upper,
        group: None,
        source_url: source_rel,
        written: true,
        transport_used,
        rfc_enabled: None,
        // DDIC 写入路径不适用注册表（仅 rfc_enabled 函数会登记）
        registered_alias: None,
        activated,
        warnings,
    })
}

/// FM 元数据 PUT 需要组名：group 参数为空时（不该发生）退回对象名占位。
fn group_or_name(_obj_type: ObjectType, _name: &str, group: &str) -> String {
    group.trim().to_uppercase()
}

/// 把函数模块设为 remote-enabled（processingType=rfc）。
/// 与源码 PUT 同锁执行：GET 元数据（带出描述/组件引用）→ PUT 整文档。
/// 元数据 PUT 是**整文档替换**——不带 description 会把对象描述清空（vsp 实证坑）。
async fn fm_set_rfc_enabled(
    adt: &AdtEndpoint,
    fm_base_rel: &str,
    group: &str,
    sess: &mut WriteSession,
    lock_handle: &str,
    transport: Option<&str>,
) -> Result<(), String> {
    // 读当前元数据（stateful 会话内）。内容类型按版本协商：S/4 支持 v3，
    // 752/ERP 系统可能只认 v2 甚至默认 xml——406 时逐级降级重试。
    const META_CTS: [&str; 3] = [
        "application/vnd.sap.adt.functions.fmodules.v3+xml",
        "application/vnd.sap.adt.functions.fmodules.v2+xml",
        "application/xml",
    ];
    let mut meta_ct = META_CTS[0];
    let mut meta = String::new();
    for &ct in META_CTS.iter() {
        meta_ct = ct;
        let get_resp = adt
            .request_raw(
                axum::http::Method::GET,
                fm_base_rel,
                &[],
                None,
                None,
                ct,
                STATEFUL,
                sess.cookie_header().as_deref(),
                Some(sess.token.as_str()),
            )
            .await
            .map_err(|e| e.message)?;
        sess.absorb(&get_resp);
        if get_resp.status == 200 {
            meta = String::from_utf8_lossy(&get_resp.body).to_string();
            break;
        }
        if get_resp.status != 406 {
            return Err(format!("元数据读取返回 {}", get_resp.status));
        }
        // 406（内容类型不协商）→ 尝试下一个内容类型
    }
    if meta.is_empty() {
        return Err("元数据读取失败：fmodules v3/v2/默认 xml 均不被接受（406）".to_string());
    }
    let elems = walk_xml(&meta);
    let root = elems.iter().find(|e| e.name == "abapFunctionModule");
    let attr = |k: &str| -> String { root.and_then(|e| e.attr(k)).unwrap_or("").to_string() };
    // 已是 rfc → 幂等跳过
    if attr("processingType") == "rfc" {
        return Ok(());
    }
    let container_uri = elems
        .iter()
        .find(|e| e.name == "containerRef")
        .and_then(|e| e.attr("uri"))
        .unwrap_or("")
        .to_string();
    let release_state = attr("releaseState");
    let rfc_scope = attr("rfcScope");
    let rfc_version = attr("rfcVersion");
    let mut extra = String::new();
    if !release_state.is_empty() {
        extra.push_str(&format!(
            " fmodule:releaseState=\"{}\"",
            xml_attr_escape(&release_state)
        ));
    }
    if !rfc_scope.is_empty() {
        extra.push_str(&format!(
            " fmodule:rfcScope=\"{}\"",
            xml_attr_escape(&rfc_scope)
        ));
    }
    if !rfc_version.is_empty() {
        extra.push_str(&format!(
            " fmodule:rfcVersion=\"{}\"",
            xml_attr_escape(&rfc_version)
        ));
    }
    let fm_name = attr("name");
    let fm_name = if fm_name.is_empty() {
        fm_base_rel.rsplit('/').next().unwrap_or("").to_string()
    } else {
        fm_name
    };
    let desc = attr("description");
    let body = if meta_ct == META_CTS[0] {
        // v3 契约：合成最小文档（S/4 实证可用）
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
<fmodule:abapFunctionModule xmlns:fmodule=\"http://www.sap.com/adt/functions/fmodules\" \
xmlns:adtcore=\"http://www.sap.com/adt/core\" \
adtcore:description=\"{desc}\" adtcore:name=\"{name}\" adtcore:type=\"FUGR/FF\" \
fmodule:processingType=\"rfc\"{extra}>\
<adtcore:containerRef adtcore:name=\"{group}\" adtcore:type=\"FUGR/F\" adtcore:uri=\"{uri}\"/>\
</fmodule:abapFunctionModule>",
            desc = xml_attr_escape(&desc),
            name = xml_attr_escape(&fm_name),
            extra = extra,
            group = xml_attr_escape(group),
            uri = xml_attr_escape(&container_uri),
        )
    } else {
        // v2 等旧契约（如 ED1/752）：元数据 PUT 是整文档替换，合成最小文档会
        // 触发 ExceptionResourceSaveFailure——把 GET 回的原文档 processingType
        // 原位翻转后整篇回写，保留系统期望的全部属性。
        let flipped = meta.replace("processingType=\"normal\"", "processingType=\"rfc\"");
        if flipped == meta {
            // 没有 normal 属性可翻转（异常形态）：原样回写让系统报错说话
            meta.clone()
        } else {
            flipped
        }
    };
    let mut query: Vec<(&str, &str)> = vec![("lockHandle", lock_handle)];
    if let Some(t) = transport.filter(|t| !t.trim().is_empty()) {
        query.push(("corrNr", t));
    }
    let put_resp = adt
        .request_raw(
            axum::http::Method::PUT,
            fm_base_rel,
            &query,
            Some(body.as_bytes()),
            Some(meta_ct),
            "*/*",
            STATEFUL,
            sess.cookie_header().as_deref(),
            Some(sess.token.as_str()),
        )
        .await
        .map_err(|e| e.message)?;
    sess.absorb(&put_resp);
    if (200..300).contains(&put_resp.status) {
        Ok(())
    } else {
        Err(format!(
            "ADT 返回 {}: {}",
            put_resp.status,
            truncate(&String::from_utf8_lossy(&put_resp.body), 1200)
        ))
    }
}

// ========================================================================
// 对象删除（DELETE {base}?lockHandle；删除会消耗锁柄，无需解锁）
// ========================================================================

#[derive(Debug, serde::Serialize)]
pub struct DeleteOutcome {
    #[serde(rename = "type")]
    pub obj_type: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    pub deleted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transport_used: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// 删除对象：锁 → DELETE → 弃会话。删除成功即消耗锁柄（vsp 实证：不再 UNLOCK）；
/// DELETE 失败则尽力解锁，避免孤儿锁。
pub async fn delete_object(
    sys: &std::sync::Arc<crate::systems::SystemHandle>,
    obj_type: ObjectType,
    name: &str,
    group: &str,
    transport: Option<&str>,
) -> Result<DeleteOutcome, RfcError> {
    // 策略护栏（v1.0.0 P4.12）：删除也要过包/传输白名单
    crate::policy::ensure_transport_allowed(sys, transport)?;
    crate::policy::ensure_object_write_allowed(sys, &obj_type, name, group).await?;
    let adt = sys.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
    let base = obj_type.base_rel(name, group);
    let mut warnings = Vec::new();
    // 表/结构（blue 对象）与 MSAG 删除不需要编辑锁：无状态 DELETE 即可（A4H 816 真机实证 200）
    if obj_type.is_blue_ddic() || matches!(obj_type, ObjectType::Msag) {
        let transport_used = transport
            .map(str::to_string)
            .filter(|t| !t.trim().is_empty());
        let query: Vec<(&str, &str)> = match transport_used.as_deref() {
            Some(t) => vec![("corrNr", t)],
            None => vec![],
        };
        let resp = adt
            .request_raw(
                axum::http::Method::DELETE,
                &base,
                &query,
                None,
                None,
                "*/*",
                &[],
                None,
                None,
            )
            .await
            .map_err(|e| RfcError {
                code: -1,
                status: 502,
                message: format!("删除失败: {}", e.message),
                key: "ADT_DELETE_FAILED".into(),
            })?;
        if !(200..300).contains(&resp.status) {
            let body = String::from_utf8_lossy(&resp.body).to_string();
            if body.contains("exc:exception") {
                return Err(adt_exception_error(&body, "删除对象失败"));
            }
            return Err(RfcError {
                code: -1,
                status: 502,
                message: format!(
                    "删除对象失败（ADT 返回 {}）: {}",
                    resp.status,
                    truncate(&body, 300)
                ),
                key: "ADT_DELETE_FAILED".into(),
            });
        }
        // 删除成功后清 TYPE_CACHE（结构定义没了，字段缓存不能留幽灵条目）
        let cleared = sys.meta.invalidate_type(name.trim());
        if cleared {
            tracing::debug!(r#type = %name.trim(), "删除后清除 TYPE_CACHE 条目");
        }
        return Ok(DeleteOutcome {
            obj_type: obj_type.api_name().to_string(),
            name: name.trim().to_uppercase(),
            group: None,
            deleted: true,
            transport_used,
            warnings,
        });
    }
    let mut sess = WriteSession::establish(adt, &base).await?;
    let lock = lock_object(adt, &base, &mut sess).await?;
    let transport_used = transport
        .map(str::to_string)
        .filter(|t| !t.trim().is_empty())
        .or_else(|| {
            let c = lock.corrnr.trim();
            (!c.is_empty()).then(|| c.to_string())
        });

    let mut query: Vec<(&str, &str)> = vec![("lockHandle", lock.lock_handle.as_str())];
    if let Some(t) = transport_used.as_deref() {
        query.push(("corrNr", t));
    }
    let resp = match adt
        .request_raw(
            axum::http::Method::DELETE,
            &base,
            &query,
            None,
            None,
            "*/*",
            STATEFUL,
            sess.cookie_header().as_deref(),
            Some(sess.token.as_str()),
        )
        .await
    {
        Ok(r) => r,
        Err(e) => {
            if let Err(w) = unlock_object(adt, &base, &lock.lock_handle, &mut sess).await {
                warnings.push(w);
            }
            drop_session(adt, &base, &sess).await;
            return Err(RfcError {
                code: -1,
                status: 502,
                message: format!("删除失败: {}", e.message),
                key: "ADT_DELETE_FAILED".into(),
            });
        }
    };
    sess.absorb(&resp);
    if !(200..300).contains(&resp.status) {
        // 删除失败：释放锁（对象还在，锁不该留）
        if let Err(w) = unlock_object(adt, &base, &lock.lock_handle, &mut sess).await {
            warnings.push(w);
        }
        drop_session(adt, &base, &sess).await;
        let body = String::from_utf8_lossy(&resp.body);
        if body.contains("exc:exception") {
            return Err(adt_exception_error(&body, "删除对象失败"));
        }
        return Err(RfcError {
            code: -1,
            status: 502,
            message: format!(
                "删除对象失败（ADT 返回 {}）: {}",
                resp.status,
                truncate(&body, 300)
            ),
            key: "ADT_DELETE_FAILED".into(),
        });
    }
    // 成功：DELETE 已消耗锁柄，直接结束会话
    drop_session(adt, &base, &sess).await;
    // 写后失效：函数删除即清 FUNC_CACHE（防幽灵元数据）+ 点名移除 SDK 描述符
    // 缓存条目（随后的同名重建的新签名才不会撞上旧编组视图）
    if obj_type == ObjectType::Function {
        let cleared = sys.meta.invalidate_function(name.trim());
        if cleared {
            tracing::debug!(func = %name.trim(), "删除后清除 FUNC_CACHE 条目");
        }
        if let Some(sysid) = sys.sysid() {
            let removed = crate::connection::drop_sdk_function_desc(&sysid, name.trim());
            tracing::debug!(func = %name.trim(), removed, "删除后移除 SDK 描述符缓存条目");
        }
    }
    // 注册表钩子：函数删除成功 → 墓碑化（保留条目留档；失败只记警告）
    if obj_type == ObjectType::Function {
        if let Err(e) = crate::registry::tombstone_func(name.trim(), &sys.name) {
            warnings.push(format!("注册表墓碑化失败（不影响删除）: {}", e.message));
        }
    }
    Ok(DeleteOutcome {
        obj_type: obj_type.api_name().to_string(),
        name: name.trim().to_uppercase(),
        group: obj_type.needs_group().then(|| group.to_uppercase()),
        deleted: true,
        transport_used,
        warnings,
    })
}

fn truncate(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s.to_string(),
    }
}

// ========================================================================
// FM 源码 SEDI 规范化（经典注释块签名 → FUNCTION 语句内联）
// ========================================================================

/// 函数模块签名段关键字（SEDI 认可的顺序）。
const FM_SIG_SECTIONS: [&str; 6] = [
    "IMPORTING",
    "EXPORTING",
    "CHANGING",
    "TABLES",
    "RAISING",
    "EXCEPTIONS",
];

/// 把函数模块源码规范化为 SEDI（源码编辑器）形态。
///
/// 背景（A4H 7.5x 真机实证）：新版 ADT 写路径**拒绝**经典参数注释块
/// （400 "Parameter comment blocks are not allowed"），签名必须内联在
/// FUNCTION 语句里：`FUNCTION f IMPORTING VALUE(x) TYPE t EXPORTING ... .`。
/// 而 RFC 读路径（RPY_FUNCTIONMODULE_READ）返回的恰是经典形态——Agent
/// 读回再写就必然炸。本函数把两种历史形态转换为内联形态：
///
/// 1. `FUNCTION f.` + `*" IMPORTING ...` 注释块（RFC 读回形态）；
/// 2. `FUNCTION f.` + 独立 `IMPORTING ... .` 语句（手写疏漏形态）；
/// 3. 已内联 → 原样返回。
pub fn normalize_function_source(source: &str) -> String {
    let lines: Vec<&str> = source
        .split('\n')
        .map(|l| l.trim_end_matches('\r'))
        .collect();
    // 找 FUNCTION 语句起始行
    let Some(func_idx) = lines.iter().position(|l| {
        let t = l.trim_start();
        // 字节比较而非 &t[..9] 切片：对每一行求值，`* ` + 中文注释行的
        // 第 9 字节会落在多字节字符中间（`*`1+空格1+3N 布局）——切片 panic。
        // ASCII 前缀判定用字节比较语义等价（`FUNCTION ` 全 ASCII）且无 panic 面。
        t.as_bytes()
            .get(..9)
            .is_some_and(|b| b.eq_ignore_ascii_case(b"FUNCTION "))
    }) else {
        return source.to_string();
    };

    // 判定 FUNCTION 语句是否已带内联签名：语句内的段关键字出现在句点终结符之前
    let mut stmt_end: Option<usize> = None; // 终结行索引（含句点）
    let mut inline_sig = false;
    let mut depth = 0usize; // 括号深度（VALUE(x) 里的内容不算终结）
    'scan: for (i, line) in lines.iter().enumerate().skip(func_idx) {
        let bytes = line.as_bytes();
        let mut j = 0;
        while j < bytes.len() {
            match bytes[j] {
                b'(' => depth += 1,
                b')' => depth = depth.saturating_sub(1),
                b'.' if depth == 0
                    && (j + 1 >= bytes.len() || bytes[j + 1].is_ascii_whitespace()) =>
                {
                    stmt_end = Some(i);
                    break 'scan;
                }
                _ => {}
            }
            j += 1;
        }
        // 行内是否含段关键字（同一语句延续中）
        let mut word = String::new();
        for &b in bytes {
            if b.is_ascii_alphabetic() {
                word.push(b.to_ascii_uppercase() as char);
            } else {
                if FM_SIG_SECTIONS.contains(&word.as_str()) {
                    inline_sig = true;
                }
                word.clear();
            }
        }
        if FM_SIG_SECTIONS.contains(&word.as_str()) {
            inline_sig = true;
        }
    }
    let Some(end) = stmt_end else {
        return source.to_string(); // 找不到 FUNCTION 语句终结，无法安全处理
    };
    if inline_sig {
        return source.to_string(); // 已内联
    }

    // `FUNCTION f.` 之后收集参数定义：注释块（*" 前缀）或独立签名语句
    let mut sections: Vec<(String, Vec<String>)> = Vec::new();
    let consume_until: usize; // body 起始行（两个分支都会赋值）
    let after: Vec<&str> = lines[end + 1..].to_vec();
    let is_sig_kw = |w: &str| FM_SIG_SECTIONS.iter().any(|k| w.eq_ignore_ascii_case(k));

    // 形态 1：*" 注释块
    let comment_lines: Vec<&str> = after
        .iter()
        .take_while(|l| {
            let t = l.trim_start();
            t.starts_with("*\"") || t.is_empty()
        })
        .cloned()
        .collect();
    if comment_lines.iter().any(|l| {
        let t = l.trim_start().trim_start_matches("*\"").trim();
        // 块里出现段关键字才视为参数注释块（排除纯分隔线/标题）
        t.split_whitespace().next().map(is_sig_kw).unwrap_or(false)
    }) {
        for l in &comment_lines {
            let t = l.trim_start().trim_start_matches("*\"").trim();
            if t.is_empty() {
                continue;
            }
            let first = t.split_whitespace().next().unwrap_or("");
            if is_sig_kw(first) {
                sections.push((first.to_ascii_uppercase(), Vec::new()));
            } else if !sections.is_empty() {
                // 段内条目；跳过 "----- 分隔线与 "*"*"Local Interface: 标题
                if t.starts_with('"') || t.starts_with('-') || t.starts_with('*') {
                    continue;
                }
                sections.last_mut().unwrap().1.push(t.to_string());
            }
        }
        consume_until = end + 1 + comment_lines.len();
    } else {
        // 形态 2：独立签名语句（IMPORTING/... 行起始，句点行终止）
        let mut sig_end: Option<usize> = None;
        let mut started = false;
        for (i, l) in after.iter().enumerate() {
            let t = l.trim();
            if t.is_empty() {
                continue;
            }
            let first = t.split_whitespace().next().unwrap_or("");
            if !started {
                if is_sig_kw(first) {
                    started = true;
                } else {
                    break; // FUNCTION 行后直接是 body：无签名，无需转换
                }
            }
            if is_sig_kw(first) {
                // 段关键字行；同行剩余 token 是首个条目（IMPORTING VALUE(x) TYPE t 形态）
                let rest = t
                    .trim_end_matches('.')
                    .split_whitespace()
                    .skip(1)
                    .collect::<Vec<_>>()
                    .join(" ");
                sections.push((first.to_ascii_uppercase(), Vec::new()));
                if !rest.is_empty() {
                    sections.last_mut().unwrap().1.push(rest);
                }
            } else if let Some(sec) = sections.last_mut() {
                sec.1.push(t.trim_end_matches('.').to_string());
            }
            if t.ends_with('.') {
                sig_end = Some(i);
                break;
            }
        }
        if let Some(se) = sig_end {
            consume_until = end + 1 + se + 1;
        } else {
            return source.to_string(); // 形态不完整：原样返回，让 SAP 的报错说话
        }
    }

    if sections.is_empty() {
        return source.to_string();
    }

    // 重建：FUNCTION 语句（无句点结尾的名字行）+ 段缩进块，末段以句点收尾
    let func_line = lines[func_idx]
        .trim()
        .trim_end_matches('.')
        .trim_end()
        .to_string();
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    out.extend(lines[..func_idx].iter().map(|s| s.to_string()));
    out.push(func_line);
    for (kw, entries) in &sections {
        out.push(format!("  {}", kw));
        for e in entries {
            out.push(format!("    {}", e));
        }
    }
    // 末段句点：追加到最后一个条目行尾（或段关键字行尾——空段）
    if let Some(last) = out.last_mut() {
        last.push('.');
    } else {
        return source.to_string();
    }
    // body：空一行后接剩余行
    let rest = &lines[consume_until.min(lines.len())..];
    if rest.iter().any(|l| !l.trim().is_empty()) {
        out.push(String::new());
        out.extend(rest.iter().map(|s| s.to_string()));
    }
    let mut result = out.join("\n");
    // 去掉 body 前导多余空行（保留一个分隔）
    while result.contains("\n\n\n\n") {
        result = result.replace("\n\n\n\n", "\n\n\n");
    }
    result
}

// ========================================================================
// replace_string（AI 编辑形态，算法照 abapfs mcpReplaceStringTool）
// ========================================================================

/// 在源码中做**唯一匹配**的查找替换。
/// 规则（abapfs 验证过的 AI 编辑契约）：
/// - `old` 为空：仅当当前源码完全为空时允许（新建对象的首写）；
/// - `old == new`：拒绝（无变化）；
/// - 0 处匹配：先做 EOL 归一化（\r\n→\n）重试，仍无 → 报错并提示先读源码；
/// - 多处匹配：报错并要求附带更多上下文行；
/// - 恰好 1 处：替换。
pub fn find_and_replace(content: &str, old: &str, new: &str) -> Result<String, String> {
    if old.is_empty() {
        if content.is_empty() {
            return Ok(new.to_string());
        }
        return Err(
            "old_string 仅允许在当前源码完全为空时为空；对象已有内容，必须给出要替换的精确文本"
                .into(),
        );
    }
    if old == new {
        return Err("old_string 与 new_string 相同，不会有任何变化".into());
    }
    let count = content.matches(old).count();
    if count == 1 {
        return Ok(content.replacen(old, new, 1));
    }
    if count > 1 {
        return Err(format!(
            "old_string 命中 {} 处，必须恰好 1 处；请附带更多上下文行使其唯一",
            count
        ));
    }
    // ===== 精确匹配 0 命中的兜底阶梯（每级都保持「恰好 1 处」约束）=====
    // 统一到 LF 空间做（源码 LF、调用方 CRLF 是最常见失配原因；写回按原文风格还原）
    let crlf = content.contains("\r\n");
    let norm_content = content.replace("\r\n", "\n");
    let norm_old_full = old.replace("\r\n", "\n");
    let norm_new = new.replace("\r\n", "\n");
    let apply = |hit_old: &str| -> Option<String> {
        // 命中数在归一化内容上复核，唯一才替换
        let n = norm_content.matches(hit_old).count();
        if n == 1 {
            Some(norm_content.replacen(hit_old, &norm_new, 1))
        } else {
            None
        }
    };
    // 阶梯 1：EOL 归一化后的精确匹配
    if let Some(updated) = apply(&norm_old_full) {
        return Ok(if crlf {
            restored_crlf(&updated)
        } else {
            updated
        });
    }
    // 阶梯 2：末尾 \n 修剪（锚点是最后一行时，调用方常多带一个换行）
    let old_trim = norm_old_full.trim_end_matches('\n');
    if !old_trim.is_empty() && old_trim != norm_old_full {
        if let Some(updated) = apply(old_trim) {
            return Ok(if crlf {
                restored_crlf(&updated)
            } else {
                updated
            });
        }
    }
    // 阶梯 3：大小写不敏感唯一匹配——Agent 按大写化视图做锚点、SAP 存的却是
    // 原文（或反之）的漂移陷阱（实测：RPY 读回会大写化、ADT 写路径读原文）。
    // 仅当 lower 后字节长度不变（ASCII 系源码）才启用，避免 Unicode 变长错位。
    let lc_content = norm_content.to_lowercase();
    if lc_content.len() == norm_content.len() {
        for cand in [old_trim, norm_old_full.as_str()] {
            if cand.is_empty() {
                continue;
            }
            let lc_old = cand.to_lowercase();
            if lc_old.len() != cand.len() {
                continue; // 变长字符防御：无法按字节定位，跳过
            }
            let n = lc_content.matches(&lc_old).count();
            if n == 1 {
                let idx = lc_content.find(&lc_old).unwrap();
                let mut updated = String::with_capacity(norm_content.len());
                updated.push_str(&norm_content[..idx]);
                updated.push_str(&norm_new);
                updated.push_str(&norm_content[idx + lc_old.len()..]);
                return Ok(if crlf {
                    restored_crlf(&updated)
                } else {
                    updated
                });
            }
            if n > 1 {
                return Err(format!(
                    "old_string（大小写不敏感）命中 {} 处，必须恰好 1 处；请附带更多上下文行使其唯一",
                    n
                ));
            }
        }
    }

    Err("找不到 old_string；已尝试精确/CRLF 归一/末行换行修剪/大小写不敏感唯一匹配。请先 GET 当前源码，按原文精确匹配（含缩进与空格）".into())
}

/// 把归一化后的纯 LF 文本还原为 CRLF 风格（原文是 CRLF 时）。
/// 输入已经不含 \r\n 对，每个 \n 都是裸换行。
fn restored_crlf(s: &str) -> String {
    s.replace('\n', "\r\n")
}

/// 读对象当前源码（ADT 通道，写路径的权威状态）。
pub async fn read_current_source(
    adt: &AdtEndpoint,
    obj_type: ObjectType,
    name: &str,
    group: &str,
) -> Result<String, RfcError> {
    let rel = obj_type.source_rel(name, group);
    let lines = adt.get_text_lines(&rel).await?;
    Ok(lines.join("\n"))
}

/// 比较两份源码在忽略换行符（`\r\n` vs `\n`）与末尾多余空行后是否等价。
pub fn sources_equivalent(a: &str, b: &str) -> bool {
    let norm = |s: &str| s.replace("\r\n", "\n").trim_end_matches('\n').to_string();
    norm(a) == norm(b)
}

/// 为 `force_regen: true` 注入（或更新）一行无语义注释标记，迫使 SAP 重新生成 load。
pub fn inject_regen_marker(source: &str, obj_type: ObjectType) -> String {
    let prefix = match obj_type {
        ObjectType::CdsView
        | ObjectType::Dcl
        | ObjectType::Bdef
        | ObjectType::Srvd
        | ObjectType::Table
        | ObjectType::Structure => "// regenerated by sap-for-agents ",
        _ => "*& regenerated by sap-for-agents ",
    };
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut lines: Vec<&str> = source.lines().collect();
    if lines.last().is_some_and(|l| l.starts_with(prefix)) {
        lines.pop();
    }
    let marker = format!("{prefix}{ts}");
    if lines.is_empty() {
        marker
    } else {
        format!("{}\n{}", lines.join("\n"), marker)
    }
}

/// 写后回读 `?version=active` 源码，验证活动版本是否与刚写入的源码一致（P0-2）。
pub async fn verify_active_source(
    adt: &AdtEndpoint,
    obj_type: ObjectType,
    name: &str,
    group: &str,
    expected_source: &str,
) -> serde_json::Value {
    let rel = format!("{}?version=active", obj_type.source_rel(name, group));
    match adt.get_text_lines(&rel).await {
        Ok(lines) => {
            let active = lines.join("\n");
            let matches = sources_equivalent(&active, expected_source);
            serde_json::json!({
                "checked": true,
                "active_source_matches": matches,
            })
        }
        Err(e) => serde_json::json!({
            "checked": false,
            "active_source_matches": false,
            "error": e.message,
        }),
    }
}

// ========================================================================
// 对象元数据动词（GET /api/objects/{type}/{name}/meta 的探测件）
// ========================================================================
// 写前探测三件套：存在性（base GET 状态码）、锁状态（LOCK→UNLOCK 探测环）、
// 目录/REPOSRC 元数据（RFC 读，编排见 export.rs 的 read_meta_rfc）。
// 探测环复用写编排的会话机制：锁随 stateful 会话丢弃而释放，不留残留。

/// ADT base 资源自带的元数据属性（一次 GET 全拿到——存在性 + 作者 + 版本态）。
pub struct AdtObjectState {
    pub exists: bool,
    /// 对象描述（adtcore:description；空 = 未设或资源不携带）
    pub description: String,
    /// 最后修改者（adtcore:changedBy）
    pub changed_by: String,
    /// 最后修改时间（adtcore:changedAt，ISO 8601）
    pub changed_at: String,
    /// 版本状态（adtcore:version："active"=无未激活版本 / "inactive"=有待激活
    /// ——A4H 真机实证：写后不激活 → "inactive"）
    pub version: String,
}

/// 对象的 ADT 元数据探测（base 资源 GET；2xx=存在并解析属性，404=不存在，
/// 其余上抛）。存在性与属性同一次往返——meta 动词与写前探测共用。
pub async fn read_adt_object_state(
    adt: &AdtEndpoint,
    obj_type: ObjectType,
    name: &str,
    group: &str,
) -> Result<AdtObjectState, RfcError> {
    let rel = obj_type.base_rel(name, group);
    let (status, _, body) = adt.get_raw(&rel, "*/*").await?;
    match status {
        200..=299 => {
            let xml = String::from_utf8_lossy(&body);
            // 根元素携带 adtcore:* 属性（walk_xml 保文档序，首个即根）
            let (description, changed_by, changed_at, version) = walk_xml(&xml)
                .first()
                .map(|root| {
                    (
                        root.attr("description").unwrap_or_default().to_string(),
                        root.attr("changedBy").unwrap_or_default().to_string(),
                        root.attr("changedAt").unwrap_or_default().to_string(),
                        root.attr("version").unwrap_or_default().to_string(),
                    )
                })
                .unwrap_or_default();
            Ok(AdtObjectState {
                exists: true,
                description,
                changed_by,
                changed_at,
                version,
            })
        }
        404 => Ok(AdtObjectState {
            exists: false,
            description: String::new(),
            changed_by: String::new(),
            changed_at: String::new(),
            version: String::new(),
        }),
        _ => Err(RfcError {
            code: -1,
            status: 502,
            message: format!(
                "ADT 存在性探测返回 {}：{}",
                status,
                truncate(&String::from_utf8_lossy(&body), 200)
            ),
            key: "ADT_META_UNAVAILABLE".into(),
        }),
    }
}

/// 锁探测结果。
#[derive(Debug, serde::Serialize)]
pub struct LockProbe {
    /// Some(false)=当前无锁（可写）；Some(true)=被他人锁定；None=该类型无编辑锁
    pub locked: Option<bool>,
    /// 锁模式：`etag`=blue DDIC 乐观并发；`none`=package；`adt_lock`=ADT 编辑锁
    pub mode: &'static str,
    /// SAP 的一手信息（锁冲突原因 / 不可修改原因）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// 锁状态探测（非破坏性：LOCK 成功立刻 UNLOCK，会话随后丢弃）。
/// - blue DDIC（tabl/stru）无编辑锁 → locked:None + mode:"etag"；
/// - package 无锁概念 → locked:None + mode:"none"；
/// - 其余走完整探测环：锁成功=未锁；EU510（他人锁定）=已锁（带 SAP 原因）；
///   无锁柄（只读对象）=未锁但带不可修改原因。
pub async fn probe_lock_state(
    adt: &AdtEndpoint,
    obj_type: ObjectType,
    name: &str,
    group: &str,
) -> Result<LockProbe, RfcError> {
    if obj_type.is_blue_ddic() {
        return Ok(LockProbe {
            locked: None,
            mode: "etag",
            message: None,
        });
    }
    if matches!(obj_type, ObjectType::Package | ObjectType::Msag) {
        return Ok(LockProbe {
            locked: None,
            mode: "none",
            message: None,
        });
    }
    let base = obj_type.base_rel(name, group);
    let mut sess = WriteSession::establish(adt, &base).await?;
    let probe = match lock_object(adt, &base, &mut sess).await {
        Ok(lock) => {
            let _ = unlock_object(adt, &base, &lock.lock_handle, &mut sess).await;
            Ok(LockProbe {
                locked: Some(false),
                mode: "adt_lock",
                message: None,
            })
        }
        Err(e) if e.key == "OBJECT_LOCKED" => Ok(LockProbe {
            locked: Some(true),
            mode: "adt_lock",
            message: Some(e.message),
        }),
        Err(e) if e.key == "OBJECT_NOT_MODIFIABLE" => Ok(LockProbe {
            locked: Some(false),
            mode: "adt_lock",
            message: Some(e.message),
        }),
        // 该资源类型不支持编辑锁（fugr 基础资源等，ADT 400/405/其他 409 异常）：
        // meta 不因此整体失败——降级为「锁态未知」
        Err(e)
            if e.status == 400
                || e.status == 405
                || (e.status == 409 && e.key.starts_with("ADT_")) =>
        {
            Ok(LockProbe {
                locked: None,
                mode: "adt_lock",
                message: Some(format!("该资源不支持编辑锁探测: {}", e.message)),
            })
        }
        Err(e) => Err(e),
    };
    drop_session(adt, &base, &sess).await;
    probe
}

/// 对象的 TADIR 目录键（PGMID='R3TR'）。func 无自己的 R3TR 行（成员挂在
/// FUGR 下），目录层面用组代表——author 兜底取组的。
pub fn tadir_key_of(obj_type: ObjectType, name: &str, group: &str) -> (&'static str, String) {
    match obj_type {
        ObjectType::Program | ObjectType::Include => ("PROG", name.trim().to_uppercase()),
        ObjectType::Class => ("CLAS", name.trim().to_uppercase()),
        ObjectType::Interface => ("INTF", name.trim().to_uppercase()),
        ObjectType::Function => ("FUGR", group.trim().to_uppercase()),
        ObjectType::FunctionGroup => ("FUGR", name.trim().to_uppercase()),
        ObjectType::CdsView => ("DDLS", name.trim().to_uppercase()),
        ObjectType::Dcl => ("DCLS", name.trim().to_uppercase()),
        ObjectType::Bdef => ("BDEF", name.trim().to_uppercase()),
        ObjectType::Srvd => ("SRVD", name.trim().to_uppercase()),
        ObjectType::Srvb => ("SRVB", name.trim().to_uppercase()),
        ObjectType::Msag => ("MSAG", name.trim().to_uppercase()),
        ObjectType::Table | ObjectType::Structure => ("TABL", name.trim().to_uppercase()),
        ObjectType::Domain => ("DOMA", name.trim().to_uppercase()),
        ObjectType::DataElement => ("DTEL", name.trim().to_uppercase()),
        ObjectType::TableType => ("TTYP", name.trim().to_uppercase()),
        ObjectType::Package => ("DEVC", name.trim().to_uppercase()),
    }
}

/// 对象的 REPOSRC 程序名（meta 判据的 REPOSRC 兜底通道）。
/// func 返回 None——FM 的 REPOSRC 行在其 include 报表上，而 include 名映射在
/// ENLFDIR 里（表池表，RFC_READ_TABLE 拒读）；meta 的主通道是 ADT 对象节点
/// 属性（objects::read_adt_object_state），REPOSRC 仅在其属性缺失时兜底。
pub fn reposrc_name_of(obj_type: ObjectType, name: &str, group: &str) -> Option<String> {
    match obj_type {
        ObjectType::Program | ObjectType::Include => Some(name.trim().to_uppercase()),
        // 函数组主程序 SAPL{组}（SUBC='F'，生成物常驻 REPOSRC）
        ObjectType::FunctionGroup => Some(format!("SAPL{}", group.trim().to_uppercase())),
        _ => None,
    }
}

/// `active` 判据是否可用（REPOSRC 未激活版本存在性检查）。
pub fn active_check_supported(obj_type: ObjectType) -> bool {
    matches!(
        obj_type,
        ObjectType::Program
            | ObjectType::Include
            | ObjectType::Function
            | ObjectType::FunctionGroup
    )
}

// ========================================================================
// RAP Service Binding (SRVB)：创建 + 发布/取消发布（Phase 3）
// ========================================================================

const CT_SRVB: &str = "application/vnd.sap.adt.businessservices.servicebinding.v2+xml";
const CT_MSAG: &str = "application/vnd.sap.adt.mc.messageclass+xml";

/// SRVB 创建参数（元数据型对象，无文本源码，必须指定关联的 SRVD）。
pub struct SrvbCreateSpec {
    pub description: String,
    pub devclass: String,
    pub transport: Option<String>,
    /// 关联的 Service Definition（SRVD）名称（必填）
    pub service_definition: String,
    /// 绑定类型（默认 "ODATA"）
    pub binding_type: String,
    /// 绑定版本（默认 "V4"，可选 "V2"）
    pub binding_version: String,
    /// 绑定分类（默认 "0" = Web API，"1" = UI）
    pub binding_category: String,
}

fn build_srvb_create_xml(name: &str, spec: &SrvbCreateSpec) -> String {
    let upper = name.trim().to_uppercase();
    let srvd_upper = spec.service_definition.trim().to_uppercase();
    let srvd_lower = encode_path_segment(&srvd_upper.to_lowercase());
    let dev = if spec.devclass.trim().is_empty() {
        "$TMP".to_string()
    } else {
        spec.devclass.trim().to_uppercase()
    };
    let btype = if spec.binding_type.trim().is_empty() {
        "ODATA"
    } else {
        spec.binding_type.trim()
    };
    let bver = if spec.binding_version.trim().is_empty() {
        "V4"
    } else {
        spec.binding_version.trim()
    };
    let bcat = if spec.binding_category.trim().is_empty() {
        "0"
    } else {
        spec.binding_category.trim()
    };
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
<srvb:serviceBinding xmlns:srvb=\"http://www.sap.com/adt/ddic/ServiceBindings\" \
xmlns:adtcore=\"http://www.sap.com/adt/core\" \
adtcore:description=\"{desc}\" adtcore:name=\"{name}\" adtcore:type=\"SRVB/SVB\">\
<adtcore:packageRef adtcore:name=\"{dev}\"/>\
<srvb:services srvb:name=\"{name}\">\
<srvb:content srvb:version=\"0001\">\
<srvb:serviceDefinition adtcore:uri=\"/sap/bc/adt/ddic/srvd/sources/{srvd_lower}\" \
adtcore:type=\"SRVD/SRV\" adtcore:name=\"{srvd_upper}\"/>\
</srvb:content>\
</srvb:services>\
<srvb:binding srvb:type=\"{btype}\" srvb:version=\"{bver}\" srvb:category=\"{bcat}\">\
<srvb:implementation adtcore:name=\"{name}\"/>\
</srvb:binding>\
</srvb:serviceBinding>",
        desc = xml_attr_escape(spec.description.trim()),
        name = xml_attr_escape(&upper),
        dev = xml_attr_escape(&dev),
        srvd_lower = srvd_lower,
        srvd_upper = xml_attr_escape(&srvd_upper),
        btype = xml_attr_escape(&btype.to_uppercase()),
        bver = xml_attr_escape(&bver.to_uppercase()),
        bcat = xml_attr_escape(bcat),
    )
}

/// 创建 RAP Service Binding（并可选立即激活）。
pub async fn create_srvb_object(
    adt: &AdtEndpoint,
    name: &str,
    spec: &SrvbCreateSpec,
    activate: bool,
) -> Result<serde_json::Value, RfcError> {
    if spec.service_definition.trim().is_empty() {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: "创建 srvb 必须提供 service_definition（关联的 SRVD 名称）".into(),
            key: "SRVB_DEFINITION_REQUIRED".into(),
        });
    }
    let body = build_srvb_create_xml(name, spec);
    create_post_adt(
        adt,
        "businessservices/bindings",
        &body,
        spec.transport.as_deref(),
        CT_SRVB,
    )
    .await?;

    let upper = name.trim().to_uppercase();
    let base = ObjectType::Srvb.base_rel(&upper, "");
    let mut srvb_warnings: Vec<String> = Vec::new();
    let activated = if activate {
        Some(verified_activation(adt, &base, &upper, &mut srvb_warnings).await?)
    } else {
        None
    };

    Ok(serde_json::json!({
        "type": "srvb",
        "name": upper,
        "service_definition": spec.service_definition.trim().to_uppercase(),
        "binding_type": if spec.binding_type.trim().is_empty() { "ODATA".to_string() } else { spec.binding_type.trim().to_uppercase() },
        "binding_version": if spec.binding_version.trim().is_empty() { "V4".to_string() } else { spec.binding_version.trim().to_uppercase() },
        "created": true,
        "activated": activated,
        "warnings": srvb_warnings,
    }))
}

/// 发布或取消发布 RAP Service Binding。
///
/// 先读取 SRVB 元数据判断协议版本（OData V2 / V4）及服务名/版本号：
/// - **OData V2**（A4H 816 实证）：`POST businessservices/odatav2/{publishjobs|unpublishjobs}?servicename=...&serviceversion=...`
/// - **OData V4 / 其他**：先尝试 `POST|DELETE businessservices/bindings/{name}/publishedstates`，
///   404 时回退 `POST businessservices/odatav4/{publishjobs|unpublishjobs}`。
pub async fn publish_service_binding(
    adt: &AdtEndpoint,
    name: &str,
    publish: bool,
) -> Result<serde_json::Value, RfcError> {
    let upper = name.trim().to_uppercase();
    let base = ObjectType::Srvb.base_rel(&upper, "");

    // ① 读当前 SRVB 元数据提取 binding version、service name 与 service version
    let meta_resp = adt
        .request_raw(
            axum::http::Method::GET,
            &base,
            &[],
            None,
            None,
            "*/*",
            &[],
            None,
            None,
        )
        .await?;
    let meta_xml = String::from_utf8_lossy(&meta_resp.body).to_string();
    if !(200..300).contains(&meta_resp.status) {
        if meta_xml.contains("exc:exception") {
            return Err(adt_exception_error(&meta_xml, "读取 Service Binding 失败"));
        }
        return Err(RfcError {
            code: -1,
            status: meta_resp.status,
            message: format!(
                "Service Binding {upper} 读取失败（HTTP {}）",
                meta_resp.status
            ),
            key: "SRVB_READ_FAILED".into(),
        });
    }

    let mut binding_version = String::from("V2");
    let mut service_name = upper.clone();
    let mut service_version = String::from("0001");
    for e in walk_xml(&meta_xml) {
        match e.name.as_str() {
            "binding" => {
                if let Some(v) = e.attr("version").filter(|s| !s.is_empty()) {
                    binding_version = v.to_uppercase();
                }
            }
            "services" => {
                if let Some(n) = e.attr("name").filter(|s| !s.is_empty()) {
                    service_name = n.to_string();
                }
            }
            "content" if e.parent_is("services") => {
                if let Some(v) = e.attr("version").filter(|s| !s.is_empty()) {
                    service_version = v.to_string();
                }
            }
            _ => {}
        }
    }

    let job_body = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
<adtcore:objectReferences xmlns:adtcore=\"http://www.sap.com/adt/core\">\
<adtcore:objectReference adtcore:name=\"{}\"/>\
</adtcore:objectReferences>",
        xml_attr_escape(&upper)
    );
    let job_action = if publish {
        "publishjobs"
    } else {
        "unpublishjobs"
    };

    // ② 按绑定版本选择发布通道
    let (resp, via) = if binding_version == "V2" {
        let rel = format!("businessservices/odatav2/{job_action}");
        let r = adt
            .request_raw(
                axum::http::Method::POST,
                &rel,
                &[
                    ("servicename", service_name.as_str()),
                    ("serviceversion", service_version.as_str()),
                ],
                Some(job_body.as_bytes()),
                Some("application/xml"),
                "*/*",
                &[],
                None,
                None,
            )
            .await?;
        (r, format!("odatav2/{job_action}"))
    } else {
        // V4 / 其他：先试 publishedstates，404 则回退 odatav4/{publishjobs|unpublishjobs}
        let rel_ps = format!("{base}/publishedstates");
        let method = if publish {
            axum::http::Method::POST
        } else {
            axum::http::Method::DELETE
        };
        let r = adt
            .request_raw(
                method,
                &rel_ps,
                &[],
                None,
                if publish {
                    Some("application/json")
                } else {
                    None
                },
                "application/json, application/xml, */*",
                &[],
                None,
                None,
            )
            .await?;
        if r.status == 404 {
            let rel = format!("businessservices/odatav4/{job_action}");
            let r2 = adt
                .request_raw(
                    axum::http::Method::POST,
                    &rel,
                    &[
                        ("servicename", service_name.as_str()),
                        ("serviceversion", service_version.as_str()),
                    ],
                    Some(job_body.as_bytes()),
                    Some("application/xml"),
                    "*/*",
                    &[],
                    None,
                    None,
                )
                .await?;
            (r2, format!("odatav4/{job_action}"))
        } else {
            (r, "publishedstates".to_string())
        }
    };

    let text = String::from_utf8_lossy(&resp.body).to_string();
    if !(200..300).contains(&resp.status) {
        let action = if publish {
            "发布 Service Binding 失败"
        } else {
            "取消发布 Service Binding 失败"
        };
        if text.contains("exc:exception") {
            return Err(adt_exception_error(&text, action));
        }
        return Err(RfcError {
            code: -1,
            status: if resp.status >= 400 { resp.status } else { 502 },
            message: format!(
                "{action}（ADT 返回 {}）: {}",
                resp.status,
                truncate(&text, 400)
            ),
            key: "SRVB_PUBLISH_FAILED".into(),
        });
    }
    let mut severity: Option<String> = None;
    let mut message: Option<String> = None;
    for e in walk_xml(&text) {
        match e.name.as_str() {
            "SEVERITY" if !e.text.is_empty() => severity = Some(e.text),
            "SHORT_TEXT" if !e.text.is_empty() => message = Some(e.text),
            _ => {}
        }
    }
    let ok = severity
        .as_deref()
        .map(|s| s.eq_ignore_ascii_case("OK") || s.eq_ignore_ascii_case("W"))
        .unwrap_or(true);
    let detail: serde_json::Value = serde_json::from_str(&text)
        .unwrap_or_else(|_| serde_json::Value::String(text.trim().to_string()));
    Ok(serde_json::json!({
        "type": "srvb",
        "name": upper,
        "binding_version": binding_version,
        "service_name": service_name,
        "service_version": service_version,
        "published": publish && ok,
        "severity": severity,
        "message": message,
        "via": via,
        "status": resp.status,
        "detail": detail,
    }))
}

// ========================================================================
// Message Class (MSAG)：结构化消息表读写（Phase 3）
// ========================================================================

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct MessageEntry {
    /// 3 位消息号（如 "001"；传入 "1" 会自动左补零为 "001"）
    pub number: String,
    /// 短文本（最多 73 字符）
    pub text: String,
    /// 是否自解释（默认 true）
    #[serde(default = "default_true_msg")]
    pub self_explanatory: bool,
}

fn default_true_msg() -> bool {
    true
}

struct ParsedMessageClass {
    name: String,
    description: Option<String>,
    package: Option<String>,
    messages: Vec<MessageEntry>,
}

fn parse_message_class_xml(xml: &str) -> ParsedMessageClass {
    let mut name = String::new();
    let mut description = None;
    let mut package = None;
    let mut messages = Vec::new();
    for e in walk_xml(xml) {
        match e.name.as_str() {
            "messageClass" => {
                if let Some(n) = e.attr("name") {
                    name = n.to_string();
                }
                description = e.attr("description").map(str::to_string);
            }
            "packageRef" if package.is_none() => {
                package = e.attr("name").filter(|s| !s.is_empty()).map(str::to_string);
            }
            "messages" => {
                if let Some(no) = e.attr("msgno").filter(|s| !s.is_empty()) {
                    messages.push(MessageEntry {
                        number: no.to_string(),
                        text: e.attr("msgtext").unwrap_or("").to_string(),
                        self_explanatory: e.attr("selfexplainatory") != Some("false"),
                    });
                }
            }
            _ => {}
        }
    }
    ParsedMessageClass {
        name,
        description,
        package,
        messages,
    }
}

fn normalize_msgno(raw: &str) -> Result<String, RfcError> {
    let s = raw.trim();
    if s.is_empty() || s.len() > 3 || !s.chars().all(|c| c.is_ascii_digit()) {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: format!("消息号须为 1~3 位数字（000~999），收到: {raw:?}"),
            key: "MSAG_MSGNO_INVALID".into(),
        });
    }
    Ok(format!("{:0>3}", s))
}

fn build_message_class_xml(
    name: &str,
    description: &str,
    package: &str,
    messages: &[MessageEntry],
) -> Result<String, RfcError> {
    let upper = name.trim().to_uppercase();
    let mut items = String::new();
    for m in messages {
        let no = normalize_msgno(&m.number)?;
        let self_exp = if m.self_explanatory { "true" } else { "false" };
        items.push_str(&format!(
            "<mc:messages mc:msgno=\"{no}\" mc:msgtext=\"{}\" mc:selfexplainatory=\"{self_exp}\"/>",
            xml_attr_escape(&m.text)
        ));
    }
    Ok(format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
<mc:messageClass xmlns:mc=\"http://www.sap.com/adt/MessageClass\" \
xmlns:adtcore=\"http://www.sap.com/adt/core\" \
adtcore:description=\"{}\" adtcore:name=\"{}\" adtcore:type=\"MSAG/N\">\
<adtcore:packageRef adtcore:name=\"{}\"/>\
{items}\
</mc:messageClass>",
        xml_attr_escape(description),
        xml_attr_escape(&upper),
        xml_attr_escape(package),
    ))
}

/// `GET /api/objects/msag/{name}/messages` —— 读取消息类短文本列表。
pub async fn read_message_class(
    adt: &AdtEndpoint,
    name: &str,
) -> Result<serde_json::Value, RfcError> {
    let base = ObjectType::Msag.base_rel(name, "");
    let resp = adt
        .request_raw(
            axum::http::Method::GET,
            &base,
            &[],
            None,
            None,
            "*/*",
            &[],
            None,
            None,
        )
        .await?;
    let xml = String::from_utf8_lossy(&resp.body).to_string();
    if !(200..300).contains(&resp.status) {
        if xml.contains("exc:exception") {
            return Err(adt_exception_error(&xml, "读取消息类失败"));
        }
        return Err(RfcError {
            code: -1,
            status: resp.status,
            message: format!(
                "读取消息类失败（HTTP {}）: {}",
                resp.status,
                truncate(&xml, 300)
            ),
            key: "MSAG_READ_FAILED".into(),
        });
    }
    let parsed = parse_message_class_xml(&xml);
    Ok(serde_json::json!({
        "type": "msag",
        "name": if parsed.name.is_empty() { name.trim().to_uppercase() } else { parsed.name },
        "description": parsed.description,
        "package": parsed.package,
        "count": parsed.messages.len(),
        "messages": parsed.messages,
    }))
}

/// `PUT /api/objects/msag/{name}/messages` —— 全量更新消息类条目（先读元信息与锁，再 PUT，解锁）。
pub async fn write_message_class(
    adt: &AdtEndpoint,
    name: &str,
    messages: &[MessageEntry],
    description: Option<&str>,
    transport: Option<&str>,
) -> Result<serde_json::Value, RfcError> {
    let upper = name.trim().to_uppercase();
    let base = ObjectType::Msag.base_rel(&upper, "");

    // ① 读当前文档拿现有 description / package / etag
    let get_resp = adt
        .request_raw(
            axum::http::Method::GET,
            &base,
            &[],
            None,
            None,
            "*/*",
            &[],
            None,
            None,
        )
        .await?;
    let cur_xml = String::from_utf8_lossy(&get_resp.body).to_string();
    if !(200..300).contains(&get_resp.status) {
        if cur_xml.contains("exc:exception") {
            return Err(adt_exception_error(&cur_xml, "读取消息类失败"));
        }
        return Err(RfcError {
            code: -1,
            status: get_resp.status,
            message: format!("消息类 {upper} 不存在或不可读（HTTP {}）", get_resp.status),
            key: "MSAG_READ_FAILED".into(),
        });
    }
    let parsed = parse_message_class_xml(&cur_xml);
    let desc = description
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(parsed.description.as_deref())
        .unwrap_or(&upper);
    let pkg = parsed.package.as_deref().unwrap_or("$TMP");
    let xml = build_message_class_xml(&upper, desc, pkg, messages)?;

    // ② 建立 stateful 会话并尝试 LOCK；若 SAP 对 MSAG 不走编辑锁则退回无锁 PUT
    let mut sess = WriteSession::establish(adt, &base).await?;
    let lock_res = lock_object(adt, &base, &mut sess).await;
    let put_result = match lock_res {
        Ok(lock) => {
            let mut query: Vec<(&str, &str)> = vec![("lockHandle", lock.lock_handle.as_str())];
            let tr_used = transport
                .filter(|t| !t.trim().is_empty())
                .or_else(|| (!lock.corrnr.trim().is_empty()).then_some(lock.corrnr.as_str()));
            if let Some(tr) = tr_used {
                query.push(("corrNr", tr));
            }
            let r = adt
                .request_raw(
                    axum::http::Method::PUT,
                    &base,
                    &query,
                    Some(xml.as_bytes()),
                    Some(CT_MSAG),
                    "*/*",
                    STATEFUL,
                    sess.cookie_header().as_deref(),
                    Some(sess.token.as_str()),
                )
                .await;
            let _ = unlock_object(adt, &base, &lock.lock_handle, &mut sess).await;
            r
        }
        Err(e) if e.key == "OBJECT_LOCKED" => {
            drop_session(adt, &base, &sess).await;
            return Err(e);
        }
        Err(_) => {
            let mut query: Vec<(&str, &str)> = Vec::new();
            if let Some(tr) = transport.filter(|t| !t.trim().is_empty()) {
                query.push(("corrNr", tr));
            }
            adt.request_raw(
                axum::http::Method::PUT,
                &base,
                &query,
                Some(xml.as_bytes()),
                Some(CT_MSAG),
                "*/*",
                &[],
                None,
                None,
            )
            .await
        }
    };
    drop_session(adt, &base, &sess).await;

    let resp = put_result?;
    let body_text = String::from_utf8_lossy(&resp.body).to_string();
    if !(200..300).contains(&resp.status) {
        if body_text.contains("exc:exception") {
            return Err(adt_exception_error(&body_text, "写入消息类失败"));
        }
        return Err(RfcError {
            code: -1,
            status: if resp.status >= 400 { resp.status } else { 502 },
            message: format!(
                "写入消息类失败（ADT 返回 {}）: {}",
                resp.status,
                truncate(&body_text, 400)
            ),
            key: "MSAG_WRITE_FAILED".into(),
        });
    }

    Ok(serde_json::json!({
        "type": "msag",
        "name": upper,
        "description": desc,
        "package": pkg,
        "written": true,
        "count": messages.len(),
    }))
}

// ========================================================================
// 测试
// ========================================================================

// ========================================================================
// 写编排的进程内端到端测试（mock ADT：零 SAP、零 FFI，进 CI）
//
// 下面的 `tests` 模块只覆盖纯函数（XML 解析）。这里把 `write_object_source_in`
// 整条编排跑在进程内 mock（`test_support::MockAdt`）上，断言**对外可观察的
// 协议**：调用顺序、每一步的会话头 / cookie / token、锁柄与传输请求号的传递、
// 失败路径的清理（不留孤儿锁）。ADT 契约一旦被改动（步骤顺序、会话语义），
// 这里先红。
// ========================================================================

#[cfg(test)]
mod orchestration_tests {
    use super::*;
    use crate::systems::SystemHandle;
    use crate::test_support::{xml, MockAdt};
    use axum::extract::{Query, State};
    use axum::http::Method;
    use axum::response::Response;
    use axum::routing::{get, put};
    use axum::Router;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    /// 对象容器的相对路径（ADT URI mapper 只认小写的补丁级别上，降级后的
    /// 小写形态见 `*_LOWER`）
    const REL: &str = "programs/programs/ZFOO";
    const REL_LOWER: &str = "programs/programs/zfoo";
    const SRC_REL: &str = "programs/programs/ZFOO/source/main";
    const SRC_REL_LOWER: &str = "programs/programs/zfoo/source/main";
    const PATH: &str = "/sap/bc/adt/programs/programs/ZFOO";
    const PATH_LOWER: &str = "/sap/bc/adt/programs/programs/zfoo";
    const SRC_PATH: &str = "/sap/bc/adt/programs/programs/ZFOO/source/main";
    const SRC_PATH_LOWER: &str = "/sap/bc/adt/programs/programs/zfoo/source/main";
    const ACT_PATH: &str = "/sap/bc/adt/activation";
    const ACT_INACTIVE_PATH: &str = "/sap/bc/adt/activation/inactiveobjects";

    /// 锁柄（真实形态：base64，含 `=`——顺带验证 query 的编解码往返）
    const H: &str = "grishko23TD5dTRff2WJt1Q==";
    const SOURCE: &str = "REPORT zfoo.\nWRITE 1.";
    const ACT_QUERY: &str = "?method=activate&preauditRequested=true";
    /// 编排会话的建立 / 结束（同一 URL：建立时 stateful + Fetch，结束时 stateless）
    const GET_OBJ: &str = "GET programs/programs/ZFOO";
    /// 首选的锁请求（MODIFY）
    const LOCK: &str = "POST programs/programs/ZFOO?_action=LOCK&accessMode=MODIFY";

    /// 激活成功（A4H 形态：空清单 + activationExecuted="true"）
    const ACT_OK: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<chkl:checklist xmlns:chkl="http://www.sap.com/adt/checklist">
  <chkl:properties checkExecuted="true" activationExecuted="true"/>
</chkl:checklist>"#;

    /// 激活被拒：**HTTP 200** + E 型消息（行号在 href 片段）
    const ACT_REFUSED: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<chkl:checklist xmlns:chkl="http://www.sap.com/adt/checklist">
  <chkl:properties checkExecuted="true" activationExecuted="false"/>
  <msg type="E" line="1" href="/sap/bc/adt/programs/programs/ZFOO/source/main#start=18,18">
    <shortText><txt>Tables with headers are no longer supported in the OO context.</txt></shortText>
  </msg>
</chkl:checklist>"#;

    /// 锁冲突（EU510「他人正在编辑」）——ADT 异常文档，不是锁结果
    const LOCK_CONFLICT: &str = r#"<exc:exception xmlns:exc="http://www.sap.com/adt/exc">
  <type id="EU510"></type>
  <message>User OTHER is currently editing the object</message>
</exc:exception>"#;

    /// 负载均衡坏节点的 URI mapper 错误（500 + 异常文档）
    const URI_MAPPING_ERROR: &str = r#"<exc:exception xmlns:exc="http://www.sap.com/adt/exc">
  <type id="uriMappingError"></type>
  <message>URI mapping error for the requested resource</message>
</exc:exception>"#;

    /// 大写 URI 上 LOCK 的应答形态
    enum LockReply {
        Granted,
        /// 异常文档（EU510）。状态码区分两种真实形态：200（A4H）与非 200
        Conflict(u16),
        /// 非 200 且无异常文档（ICF / 网关层错误）
        Failed(u16),
        /// 200，但锁结果没有 LOCK_HANDLE
        NoHandle,
        /// 500 + uriMappingError；小写 URI 才能锁上
        MappingError,
    }

    /// mock 各步骤的应答剧本
    struct Scenario {
        lock: LockReply,
        /// 锁成功时锁携带的传输请求号（空 = 本地 / $TMP 对象）
        corrnr: &'static str,
        /// 源码 PUT 的应答（状态码 + 体）
        put: (u16, &'static str),
        activation: &'static str,
        /// 首个 MODIFY 锁请求以 400「accessMode」拒绝（降级链场景）
        reject_modify_once: bool,
        /// inactiveobjects 清单里的对象 URI（M2 静默取消样本：激活 POST 声称
        /// 成功而对象仍在清单）
        inactive_uris: Vec<String>,
        /// 激活 POST 是否真的从清单移除对象（false = 静默取消恒态；true =
        /// 首次静默失败、第二次——即网关的单对象重试——生效）
        activate_clears_inactive: bool,
        /// 已收到的激活 POST 计数（clears 语义的时序依据）
        activation_posts: usize,
    }

    impl Scenario {
        fn granted(corrnr: &'static str) -> Self {
            Self {
                lock: LockReply::Granted,
                corrnr,
                put: (200, ""),
                activation: ACT_OK,
                reject_modify_once: false,
                inactive_uris: Vec::new(),
                activate_clears_inactive: false,
                activation_posts: 0,
            }
        }
    }

    type Shared = Arc<Mutex<Scenario>>;

    /// 锁结果文档（asx:abap values DATA）。`handle=None` = 无锁柄。
    fn lock_doc(handle: Option<&str>, corrnr: &str) -> String {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<asx:abap xmlns:asx="http://www.sap.com/abapxml" version="1.0">
  <asx:values>
    <DATA>
      <LOCK_HANDLE>{}</LOCK_HANDLE>
      <CORRNR>{corrnr}</CORRNR>
      <CORRUSER></CORRUSER>
      <CORRTEXT></CORRTEXT>
      <IS_LOCAL>X</IS_LOCAL>
      <MODIFICATION_SUPPORT>{}</MODIFICATION_SUPPORT>
    </DATA>
  </asx:values>
</asx:abap>"#,
            handle.unwrap_or(""),
            if handle.is_some() {
                "NoModification"
            } else {
                ""
            },
        )
    }

    fn lock_reply(sc: &Scenario) -> Response {
        match sc.lock {
            LockReply::Granted => xml(200, lock_doc(Some(H), sc.corrnr)),
            LockReply::Conflict(status) => xml(status, LOCK_CONFLICT),
            LockReply::Failed(status) => xml(
                status,
                "<html><body>Service temporarily unavailable</body></html>",
            ),
            LockReply::NoHandle => xml(200, lock_doc(None, sc.corrnr)),
            LockReply::MappingError => xml(500, URI_MAPPING_ERROR),
        }
    }

    /// 对象容器的 GET：建立会话（Fetch + stateful）与结束会话（stateless）都打这里。
    async fn object_get() -> Response {
        xml(
            200,
            r#"<adtcore:objectReference xmlns:adtcore="http://www.sap.com/adt/core" adtcore:name="ZFOO"/>"#,
        )
    }

    /// 大写 URI 上的 LOCK / UNLOCK
    async fn object_post(
        State(sc): State<Shared>,
        Query(q): Query<HashMap<String, String>>,
    ) -> Response {
        let access_mode = q.get("accessMode").cloned();
        match q.get("_action").map(String::as_str) {
            Some("LOCK") => {
                let reject_modify = {
                    let mut g = sc.lock().unwrap_or_else(|e| e.into_inner());
                    let reject = g.reject_modify_once && access_mode.as_deref() == Some("MODIFY");
                    if reject {
                        g.reject_modify_once = false;
                    }
                    reject
                };
                if reject_modify {
                    return xml(400, "<error>accessMode MODIFY not supported</error>");
                }
                lock_reply(&sc.lock().unwrap_or_else(|e| e.into_inner()))
            }
            Some("UNLOCK") => xml(200, ""),
            other => xml(400, format!("unexpected _action {other:?}")),
        }
    }

    /// 小写 URI 上的 LOCK：URI mapper 只认小写的补丁级别上恒成功
    async fn object_post_lower(State(sc): State<Shared>) -> Response {
        let corrnr = sc.lock().unwrap_or_else(|e| e.into_inner()).corrnr;
        xml(200, lock_doc(Some(H), corrnr))
    }

    async fn put_source(State(sc): State<Shared>) -> Response {
        let (status, body) = sc.lock().unwrap_or_else(|e| e.into_inner()).put;
        xml(status, body)
    }

    async fn activation_post(State(sc): State<Shared>) -> Response {
        let mut sc = sc.lock().unwrap_or_else(|e| e.into_inner());
        let body = sc.activation;
        sc.activation_posts += 1;
        // 静默取消模型：首次激活无效（清单不动），第二次（网关重试）才生效
        if sc.activate_clears_inactive && sc.activation_posts >= 2 {
            sc.inactive_uris.clear();
        }
        xml(200, body)
    }

    async fn inactive_objects_get(State(sc): State<Shared>) -> Response {
        let sc = sc.lock().unwrap_or_else(|e| e.into_inner());
        let refs: String = sc
            .inactive_uris
            .iter()
            .map(|u| {
                format!(
                    r#"<ioc:entry><ioc:object ioc:user="DEVELOPER"><ioc:ref adtcore:uri="{u}" adtcore:name="ZFOO" adtcore:type="PROG/P" xmlns:adtcore="http://www.sap.com/adt/core"/></ioc:object><ioc:transport/></ioc:entry>"#
                )
            })
            .collect();
        xml(
            200,
            format!(
                r#"<?xml version="1.0" encoding="utf-8"?><ioc:inactiveObjects xmlns:ioc="http://www.sap.com/abapxml/inactiveCtsObjects">{refs}</ioc:inactiveObjects>"#
            ),
        )
    }

    /// 启动 mock ADT，并给出指向它的系统句柄（lazy RFC 池，不触 FFI）。
    async fn start(sc: Scenario) -> (MockAdt, Arc<SystemHandle>) {
        let routes = Router::new()
            .route(PATH, get(object_get).post(object_post))
            .route(PATH_LOWER, get(object_get).post(object_post_lower))
            .route(SRC_PATH, put(put_source))
            .route(SRC_PATH_LOWER, put(put_source))
            .route(
                ACT_PATH,
                get(|| async { xml(200, "") }).post(activation_post),
            )
            // inactiveobjects 全量清单（M2 激活核账用）——按场景供给
            .route(ACT_INACTIVE_PATH, get(inactive_objects_get))
            .with_state(Arc::new(Mutex::new(sc)));
        let mock = MockAdt::start(routes).await;
        let sys = Arc::new(SystemHandle::for_test(
            "mock",
            "mock-host",
            Some(Arc::new(mock.endpoint())),
        ));
        (mock, sys)
    }

    /// 写一个程序（prog）——编排的最小完整形态
    async fn write(
        sys: &Arc<SystemHandle>,
        transport: Option<&str>,
        activate: bool,
    ) -> Result<WriteOutcome, RfcError> {
        write_object_source_in(
            sys,
            ObjectType::Program,
            // 小写传入：URL 构造负责规范化为大写
            "zfoo",
            "",
            SOURCE,
            transport,
            activate,
            false,
            None,
            None,
        )
        .await
    }

    /// 激活步骤的调用（取 token 的 GET + 真正的 POST + M2 核账清单 GET）
    fn activation_sequence() -> [String; 3] {
        [
            format!("GET activation{ACT_QUERY}"),
            format!("POST activation{ACT_QUERY}"),
            "GET activation/inactiveobjects".to_string(),
        ]
    }

    #[tokio::test]
    async fn happy_path_runs_lock_write_unlock_activate_in_one_session() {
        let (mock, sys) = start(Scenario::granted("A4HK900123")).await;

        let out = write(&sys, None, true).await.expect("写入应成功");

        assert!(out.written);
        assert_eq!(out.name, "ZFOO");
        assert_eq!(out.source_url, SRC_REL);
        assert_eq!(out.transport_used.as_deref(), Some("A4HK900123"));
        assert!(out.warnings.is_empty(), "{:?}", out.warnings);
        let activated = out.activated.expect("activate=true 应带回激活结果");
        assert!(activated.success);

        // 对外协议：建立会话 → 锁 → 写 → 解锁 → 结束会话 → 激活（取 token + POST）
        assert_eq!(
            mock.sequence(),
            vec![
                GET_OBJ.to_string(),
                LOCK.to_string(),
                format!("PUT {SRC_REL}?lockHandle={H}&corrNr=A4HK900123"),
                format!("POST {REL}?_action=UNLOCK&lockHandle={H}"),
                GET_OBJ.to_string(),
                activation_sequence()[0].clone(),
                activation_sequence()[1].clone(),
                activation_sequence()[2].clone(),
            ]
        );

        let calls = mock.calls();
        // 锁 / 写 / 解锁三步在**同一个**编排会话里：stateful 头 + 会话 cookie
        // + 建立会话时签发的 token，三者缺一都会在真实 ICF 上得到 423
        for c in &calls[1..4] {
            assert_eq!(
                c.header("x-sap-adt-sessiontype"),
                Some("stateful"),
                "{}",
                c.method
            );
            assert_eq!(
                c.header("x-csrf-token"),
                Some("mock-token-1"),
                "{}",
                c.method
            );
            let cookie = c.header("cookie").expect("会话步骤必须回传 cookie");
            assert!(
                cookie.contains("sap-contextid=mock-ctx-1"),
                "cookie: {cookie}"
            );
        }
        // 写：源码原文即请求体；锁柄与传输请求号随 query
        let put = &calls[2];
        assert_eq!(put.body_text(), SOURCE);
        assert_eq!(
            put.header("content-type"),
            Some("text/plain; charset=utf-8")
        );
        assert_eq!(put.query_value("lockHandle"), Some(H));
        assert_eq!(put.query_value("corrNr"), Some("A4HK900123"));
        // 解锁：同一把锁柄
        assert_eq!(calls[3].query_value("lockHandle"), Some(H));
        // 结束会话：stateless GET，带会话 cookie，不带 token
        let end = &calls[4];
        assert_eq!(end.header("x-sap-adt-sessiontype"), Some("stateless"));
        assert_eq!(end.header("x-csrf-token"), None);
        assert!(end
            .header("cookie")
            .unwrap()
            .contains("sap-contextid=mock-ctx-1"));
        // 激活：无会话要求——用的是共享缓存的新 token（mock-token-2），不是
        // 已结束的编排会话的那一套；对象引用指向对象容器（不是 source 子资源）
        let act = &calls[6];
        assert_eq!(act.header("x-sap-adt-sessiontype"), None);
        assert_eq!(act.header("x-csrf-token"), Some("mock-token-2"));
        assert!(!act.header("cookie").unwrap().contains("mock-ctx-1"));
        assert_eq!(
            act.body_text(),
            r#"<?xml version="1.0" encoding="UTF-8"?><adtcore:objectReferences xmlns:adtcore="http://www.sap.com/adt/core"><adtcore:objectReference adtcore:uri="/sap/bc/adt/programs/programs/ZFOO" adtcore:name="ZFOO"/></adtcore:objectReferences>"#
        );
    }

    #[tokio::test]
    async fn transport_number_lock_default_then_caller_override() {
        // ① 本地 / $TMP 对象：锁不带传输请求号，调用方也没给 → 不带 corrNr
        let (mock, sys) = start(Scenario::granted("")).await;
        let out = write(&sys, None, true).await.expect("写入应成功");
        assert_eq!(out.transport_used, None);
        assert_eq!(mock.calls_of(Method::PUT)[0].query_value("corrNr"), None);
        assert_eq!(mock.sequence()[2], format!("PUT {SRC_REL}?lockHandle={H}"));

        // ② 对象已在某传输请求下：沿用锁携带的请求号
        let (mock, sys) = start(Scenario::granted("A4HK900123")).await;
        let out = write(&sys, None, true).await.expect("写入应成功");
        assert_eq!(out.transport_used.as_deref(), Some("A4HK900123"));
        assert_eq!(
            mock.calls_of(Method::PUT)[0].query_value("corrNr"),
            Some("A4HK900123")
        );

        // ③ 调用方显式指定：覆盖锁携带的请求号
        let (mock, sys) = start(Scenario::granted("A4HK900123")).await;
        let out = write(&sys, Some("A4HK900999"), true)
            .await
            .expect("写入应成功");
        assert_eq!(out.transport_used.as_deref(), Some("A4HK900999"));
        assert_eq!(
            mock.calls_of(Method::PUT)[0].query_value("corrNr"),
            Some("A4HK900999")
        );
    }

    #[tokio::test]
    async fn lock_conflict_aborts_before_any_write() {
        // A4H 形态：HTTP 200 + 异常文档
        let (mock, sys) = start(Scenario {
            lock: LockReply::Conflict(200),
            ..Scenario::granted("")
        })
        .await;
        let err = write(&sys, None, true).await.unwrap_err();
        assert_eq!((err.status, err.key.as_str()), (409, "OBJECT_LOCKED"));
        assert!(err.message.contains("OTHER"), "{}", err.message);
        assert_eq!(mock.sequence(), vec![GET_OBJ.to_string(), LOCK.to_string()]);

        // 旧补丁级别：非 200 + 同一异常文档 → 同一归一结果
        let (mock, sys) = start(Scenario {
            lock: LockReply::Conflict(423),
            ..Scenario::granted("")
        })
        .await;
        let err = write(&sys, None, true).await.unwrap_err();
        assert_eq!((err.status, err.key.as_str()), (409, "OBJECT_LOCKED"));
        assert_eq!(mock.sequence(), vec![GET_OBJ.to_string(), LOCK.to_string()]);
    }

    #[tokio::test]
    async fn lock_failure_without_exception_is_502() {
        let (mock, sys) = start(Scenario {
            lock: LockReply::Failed(503),
            ..Scenario::granted("")
        })
        .await;
        let err = write(&sys, None, true).await.unwrap_err();
        assert_eq!((err.status, err.key.as_str()), (502, "ADT_LOCK_FAILED"));
        // SAP 的一手状态码留在消息里（调用方排障用）
        assert!(err.message.contains("503"), "{}", err.message);
        assert_eq!(mock.sequence(), vec![GET_OBJ.to_string(), LOCK.to_string()]);
    }

    #[tokio::test]
    async fn lock_without_handle_is_not_modifiable() {
        // MODIFICATION_SUPPORT=NoModification 不等于只读（本地对象就是它且带
        // 锁柄）；真正不可写的是「无 LOCK_HANDLE」
        let (mock, sys) = start(Scenario {
            lock: LockReply::NoHandle,
            ..Scenario::granted("")
        })
        .await;
        let err = write(&sys, None, true).await.unwrap_err();
        assert_eq!(
            (err.status, err.key.as_str()),
            (409, "OBJECT_NOT_MODIFIABLE")
        );
        assert_eq!(mock.sequence(), vec![GET_OBJ.to_string(), LOCK.to_string()]);
    }

    #[tokio::test]
    async fn put_failure_unlocks_and_skips_activation() {
        // 写失败的三种形态走同一条清理路径：解锁 → 结束会话 → 不激活
        for (status, expect_status, expect_key) in [
            (500u16, 502u16, "ADT_WRITE_FAILED"),
            (409, 409, "OBJECT_LOCKED"),
            (412, 412, "ETAG_CONFLICT"),
        ] {
            let mut sc = Scenario::granted("A4HK900123");
            sc.put = (status, "save failed");
            let (mock, sys) = start(sc).await;

            let err = write(&sys, None, true).await.unwrap_err();
            assert_eq!(
                (err.status, err.key.as_str()),
                (expect_status, expect_key),
                "PUT {status}"
            );

            // 锁 → 写 → 解锁 → 结束会话；激活一步都不发（不留孤儿锁）
            assert_eq!(
                mock.sequence(),
                vec![
                    GET_OBJ.to_string(),
                    LOCK.to_string(),
                    format!("PUT {SRC_REL}?lockHandle={H}&corrNr=A4HK900123"),
                    format!("POST {REL}?_action=UNLOCK&lockHandle={H}"),
                    GET_OBJ.to_string(),
                ],
                "PUT {status}"
            );
        }
    }

    #[tokio::test]
    async fn activation_refusal_is_logical_failure_not_transport_error() {
        let mut sc = Scenario::granted("");
        sc.activation = ACT_REFUSED;
        let (mock, sys) = start(sc).await;

        // HTTP 200 + E 型消息：写入结果照常返回，拒绝体现在 activated 里
        let out = write(&sys, None, true).await.expect("激活被拒不是传输错误");
        let act = out.activated.expect("activate=true 应带回激活结果");
        assert!(!act.success);
        assert!(!act.activation_executed);
        assert_eq!(act.problems.len(), 1);
        // 行号取 href 片段（line 属性恒为 1）
        assert!(
            act.problems[0].starts_with("Line 18: "),
            "{:?}",
            act.problems
        );
        // 激活之前锁已释放、会话已结束
        assert_eq!(
            mock.sequence().last(),
            Some(&format!("POST activation{ACT_QUERY}"))
        );
        assert!(mock
            .sequence()
            .contains(&format!("POST {REL}?_action=UNLOCK&lockHandle={H}")));
    }

    #[tokio::test]
    async fn activate_false_skips_activation_entirely() {
        let (mock, sys) = start(Scenario::granted("")).await;

        let out = write(&sys, None, false).await.expect("写入应成功");

        assert!(out.activated.is_none());
        assert_eq!(
            mock.sequence(),
            vec![
                GET_OBJ.to_string(),
                LOCK.to_string(),
                format!("PUT {SRC_REL}?lockHandle={H}"),
                format!("POST {REL}?_action=UNLOCK&lockHandle={H}"),
                GET_OBJ.to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn lock_access_mode_degrades_to_exclusive() {
        // 旧补丁级别（ED1/752）：MODIFY 报 400「accessMode」→ 同一会话内改 EXCLUSIVE
        let mut sc = Scenario::granted("");
        sc.reject_modify_once = true;
        let (mock, sys) = start(sc).await;

        write(&sys, None, true).await.expect("降级后应照常写入");

        let seq = mock.sequence();
        assert_eq!(seq[0], GET_OBJ);
        assert_eq!(
            seq[1],
            "POST programs/programs/ZFOO?_action=LOCK&accessMode=MODIFY"
        );
        assert_eq!(
            seq[2],
            "POST programs/programs/ZFOO?_action=LOCK&accessMode=EXCLUSIVE"
        );
        assert_eq!(seq.len(), 9, "{seq:#?}"); // +1 = M2 激活核账清单 GET
                                              // 两次锁请求仍在同一编排会话里（token / cookie 不变）
        let calls = mock.calls();
        for c in &calls[1..3] {
            assert_eq!(c.header("x-sap-adt-sessiontype"), Some("stateful"));
            assert_eq!(c.header("x-csrf-token"), Some("mock-token-1"));
            assert!(c
                .header("cookie")
                .unwrap()
                .contains("sap-contextid=mock-ctx-1"));
        }
    }

    #[tokio::test]
    async fn uri_mapping_error_degrades_to_lowercase_uri() {
        // 负载均衡坏节点：大写 URI 的锁请求 500 + uriMappingError（传输层先原样
        // 重发一次）→ 编排降级小写重锁，后续写 / 解锁 / 激活全部沿用小写 URI
        let mut sc = Scenario::granted("A4HK900123");
        sc.lock = LockReply::MappingError;
        let (mock, sys) = start(sc).await;

        let out = write(&sys, None, true).await.expect("降级后应照常写入");

        assert_eq!(out.source_url, SRC_REL_LOWER);
        let act = activation_sequence();
        assert_eq!(
            mock.sequence(),
            vec![
                // 会话建立在原始（大写）URI 上；URL 大小写与会话无关
                GET_OBJ.to_string(),
                LOCK.to_string(),
                LOCK.to_string(),
                format!("POST {REL_LOWER}?_action=LOCK&accessMode=MODIFY"),
                format!("PUT {SRC_REL_LOWER}?lockHandle={H}&corrNr=A4HK900123"),
                format!("POST {REL_LOWER}?_action=UNLOCK&lockHandle={H}"),
                format!("GET {REL_LOWER}"),
                act[0].clone(),
                act[1].clone(),
                act[2].clone(),
            ]
        );
        let posts = mock.calls_of(Method::POST);
        let activation = posts.last().expect("应有激活调用");
        assert!(activation
            .body_text()
            .contains("adtcore:uri=\"/sap/bc/adt/programs/programs/zfoo\""));
    }

    /// M2 激活根治验收（金标样本）：激活 POST 200 + 声称成功，但对象仍在
    /// inactive 清单且重试后仍在（静默取消恒态）→ 改判失败 + 问题行。
    #[tokio::test]
    async fn silent_activation_cancel_downgrades_to_failure() {
        let mut sc = Scenario::granted("A4HK900123");
        sc.inactive_uris = vec!["/sap/bc/adt/programs/programs/ZFOO".into()];
        sc.activate_clears_inactive = false;
        let (_mock, sys) = start(sc).await;

        let out = write(&sys, None, true).await.expect("写入本身应成功");
        let activated = out.activated.expect("activate=true 应带回激活结果");
        assert!(!activated.success, "静默取消必须改判失败: {activated:?}");
        assert!(
            activated
                .problems
                .iter()
                .any(|p| p.contains("仍在未激活清单") && p.contains("静默取消实锤")),
            "{:?}",
            activated.problems
        );
        // 两次激活 POST（首击 + 单对象重试）+ 两次清单 GET（两次核账）
        let seq = _mock.sequence();
        let posts = seq
            .iter()
            .filter(|r| r.starts_with("POST activation"))
            .count();
        let gets = seq.iter().filter(|r| r.contains("inactiveobjects")).count();
        assert_eq!(posts, 2, "{seq:#?}");
        assert_eq!(gets, 2, "{seq:#?}");
    }

    /// M2 验收（静默取消被单对象重试治愈）：首次核账命中清单 → 重试后清单
    /// 已清 → 保持 success=true + 核账通过消息。
    #[tokio::test]
    async fn silent_activation_recovered_by_single_object_retry() {
        let mut sc = Scenario::granted("A4HK900123");
        sc.inactive_uris = vec!["/sap/bc/adt/programs/programs/ZFOO".into()];
        sc.activate_clears_inactive = true;
        let (_mock, sys) = start(sc).await;

        let out = write(&sys, None, true).await.expect("写入本身应成功");
        let activated = out.activated.expect("activate=true 应带回激活结果");
        assert!(activated.success, "{activated:?}");
        assert!(
            activated
                .messages
                .iter()
                .any(|m| m.text.contains("单对象重试后 inactive 清单核账通过")),
            "{:?}",
            activated.messages
        );
        let seq = _mock.sequence();
        let posts = seq
            .iter()
            .filter(|r| r.starts_with("POST activation"))
            .count();
        assert_eq!(posts, 2, "{seq:#?}");
    }

    #[tokio::test]
    async fn precheck_failures_issue_no_adt_requests() {
        let (mock, sys) = start(Scenario::granted("")).await;

        // package 没有源码资源
        let err = write_object_source_in(
            &sys,
            ObjectType::Package,
            "ZPKG",
            "",
            "",
            None,
            true,
            false,
            None,
            None,
        )
        .await
        .unwrap_err();
        assert_eq!((err.status, err.key.as_str()), (400, "NO_SOURCE_RESOURCE"));

        // include 变体：仅 class 的 "testclasses" 合法——其余一律 400，绝不静默
        // 降级成写 source/main（那会覆盖主源码）
        for (obj_type, include) in [
            (ObjectType::Program, Some("testclasses")),
            (ObjectType::Class, Some("other")),
        ] {
            let err = write_object_source_in(
                &sys, obj_type, "zfoo", "", SOURCE, None, true, false, None, include,
            )
            .await
            .unwrap_err();
            assert_eq!((err.status, err.key.as_str()), (400, "INCLUDE_UNSUPPORTED"));
        }

        assert!(mock.calls().is_empty(), "{:?}", mock.sequence());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inactive_list_parses_object_refs_only() {
        let body = r#"<?xml version="1.0" encoding="UTF-8"?>
<ioc:inactiveObjects xmlns:ioc="http://www.sap.com/adt/ioc" xmlns:adtcore="http://www.sap.com/adt/core">
  <ioc:entry>
    <ioc:object user="DEVELOPER" deleted="false">
      <ioc:ref adtcore:name="ZAPPEND_DEMO" adtcore:type="TABL/DA" adtcore:uri="/sap/bc/adt/ddic/structures/zappend_demo"/>
    </ioc:object>
    <ioc:transport>
      <ioc:ref adtcore:name="A4HK900123" adtcore:uri="/sap/bc/adt/cts/transportrequests/A4HK900123"/>
    </ioc:transport>
  </ioc:entry>
  <ioc:entry>
    <ioc:object user="OTHER">
      <ioc:ref adtcore:name="ZPROG" adtcore:type="PROG/P" adtcore:uri="/sap/bc/adt/programs/programs/zprog"/>
    </ioc:object>
  </ioc:entry>
</ioc:inactiveObjects>"#;
        let uris = parse_inactive_object_uris(body);
        // transport 槽的 ref 必须被排除，object 槽的两条都拿到
        assert_eq!(uris.len(), 2);
        assert!(uris.contains(&"/sap/bc/adt/ddic/structures/zappend_demo".to_string()));
        assert!(uris.contains(&"/sap/bc/adt/programs/programs/zprog".to_string()));
    }

    #[test]
    fn inactive_uri_match_normalizes_prefix_case_slash() {
        let base = "ddic/structures/ZDEMO";
        assert!(inactive_uri_matches(
            base,
            "/sap/bc/adt/ddic/structures/zdemo"
        ));
        assert!(inactive_uri_matches(
            "/sap/bc/adt/ddic/structures/zdemo",
            "ddic/structures/ZDEMO/"
        ));
        assert!(!inactive_uri_matches(base, "/sap/bc/adt/ddic/tables/zdemo"));
        // 空串永不匹配（防止把「无清单」当「命中」）
        assert!(!inactive_uri_matches(base, ""));
        assert!(!inactive_uri_matches("", base));
    }

    #[test]
    fn object_type_parses_aliases_and_builds_urls() {
        assert_eq!(ObjectType::parse("prog"), Some(ObjectType::Program));
        assert_eq!(ObjectType::parse("REPORT"), Some(ObjectType::Program));
        assert_eq!(ObjectType::parse("incl"), Some(ObjectType::Include));
        assert_eq!(ObjectType::parse("Include"), Some(ObjectType::Include));
        assert_eq!(ObjectType::parse("class"), Some(ObjectType::Class));
        assert_eq!(ObjectType::parse("intf"), Some(ObjectType::Interface));
        assert_eq!(ObjectType::parse("INTERFACE"), Some(ObjectType::Interface));
        assert_eq!(ObjectType::parse("func"), Some(ObjectType::Function));
        // fugr 现在指向函数组（FUGR/F），不再是函数模块
        assert_eq!(ObjectType::parse("fugr"), Some(ObjectType::FunctionGroup));
        assert_eq!(ObjectType::parse("fm"), Some(ObjectType::Function));
        assert_eq!(ObjectType::parse("cds"), Some(ObjectType::CdsView));
        assert_eq!(ObjectType::parse("ddls"), Some(ObjectType::CdsView));
        assert_eq!(ObjectType::parse("tabl"), Some(ObjectType::Table));
        assert_eq!(ObjectType::parse("TABLE"), Some(ObjectType::Table));
        assert_eq!(ObjectType::parse("dtab"), Some(ObjectType::Table));
        assert_eq!(ObjectType::parse("stru"), Some(ObjectType::Structure));
        assert_eq!(ObjectType::parse("STRUCTURE"), Some(ObjectType::Structure));
        assert_eq!(ObjectType::parse("package"), Some(ObjectType::Package));
        assert_eq!(ObjectType::parse("pkg"), Some(ObjectType::Package));
        assert_eq!(ObjectType::parse("foobar"), None);

        assert_eq!(
            ObjectType::Program.base_rel("ztest", ""),
            "programs/programs/ZTEST"
        );
        assert_eq!(
            ObjectType::Include.base_rel("ztest_incl", ""),
            "programs/includes/ZTEST_INCL"
        );
        assert_eq!(
            ObjectType::Class.source_rel("zcl_foo", ""),
            "oo/classes/ZCL_FOO/source/main"
        );
        assert_eq!(
            ObjectType::Interface.source_rel("zif_foo", ""),
            "oo/interfaces/ZIF_FOO/source/main"
        );
        // CDS 家族 URL 用小写（vsp/abapfs 双实证）
        assert_eq!(
            ObjectType::CdsView.source_rel("ZCDS_Foo", ""),
            "ddic/ddl/sources/zcds_foo/source/main"
        );
        assert_eq!(
            ObjectType::FunctionGroup.base_rel("zgroup", ""),
            "functions/groups/ZGROUP"
        );
        // 表：ddic/tables 下，源码在 source/main
        assert_eq!(
            ObjectType::Table.base_rel("zagw_t1", ""),
            "ddic/tables/ZAGW_T1"
        );
        assert_eq!(
            ObjectType::Table.source_rel("zagw_t1", ""),
            "ddic/tables/ZAGW_T1/source/main"
        );
        assert!(ObjectType::Table.has_source());
        assert!(!ObjectType::Table.needs_group());
        // 结构：ddic/structures 下，与表同为 blue 对象
        assert_eq!(
            ObjectType::Structure.base_rel("zagw_st1", ""),
            "ddic/structures/ZAGW_ST1"
        );
        assert_eq!(
            ObjectType::Structure.source_rel("zagw_st1", ""),
            "ddic/structures/ZAGW_ST1/source/main"
        );
        assert!(ObjectType::Structure.has_source());
        assert!(ObjectType::Table.is_blue_ddic());
        assert!(ObjectType::Structure.is_blue_ddic());
        assert!(!ObjectType::CdsView.is_blue_ddic());
        // 创建契约：根元素是 blue:blueSource（blue 对象，非 tbl:table）
        let (rel, root, ns) = ObjectType::Table.creation("");
        assert_eq!(rel, "ddic/tables");
        assert_eq!(root, "blue:blueSource");
        assert_eq!(ns, "http://www.sap.com/wbobj/blue");
        let (rel, root, ns) = ObjectType::Structure.creation("");
        assert_eq!(rel, "ddic/structures");
        assert_eq!(root, "blue:blueSource");
        assert_eq!(ns, "http://www.sap.com/wbobj/blue");
        assert_eq!(ObjectType::Package.base_rel("zpkg", ""), "packages/ZPKG");
        assert!(!ObjectType::Package.has_source());
        assert!(ObjectType::CdsView.has_source());
        // 命名空间名：/ 编码为 %2F
        assert_eq!(
            ObjectType::Class.base_rel("/ui5/cl_repository_load", ""),
            "oo/classes/%2FUI5%2FCL_REPOSITORY_LOAD"
        );
        assert_eq!(
            ObjectType::Function.base_rel("z_fm", "zgroup"),
            "functions/groups/ZGROUP/fmodules/Z_FM"
        );
    }

    #[test]
    fn create_body_simple_uses_package_and_container_ref() {
        let spec = CreateSpec {
            description: "hello & <world>".into(),
            devclass: "ZPKG".into(),
            ..Default::default()
        };
        let body = create_body_simple(ObjectType::Class, "ZCL_A", "", &spec, Some("DEVELOPER"));
        assert!(body.contains("adtcore:type=\"CLAS/OC\""));
        assert!(body.contains("adtcore:name=\"ZCL_A\""));
        assert!(body.contains("adtcore:description=\"hello &amp; &lt;world&gt;\""));
        assert!(body.contains("adtcore:responsible=\"DEVELOPER\""));
        assert!(body.contains("<adtcore:packageRef adtcore:name=\"ZPKG\"/>"));

        // Function 走 containerRef（组名大写属性 + 小写 URI）
        let fbody = create_body_simple(ObjectType::Function, "Z_FM", "Zgrp", &spec, None);
        assert!(fbody.contains("adtcore:type=\"FUGR/FF\""));
        assert!(fbody.contains("adtcore:containerRef adtcore:name=\"ZGRP\""));
        assert!(fbody.contains("adtcore:uri=\"/sap/bc/adt/functions/groups/zgrp\""));

        // 表：根是 blue:blueSource，packageRef 为子元素（真机实证契约）
        let tbody = create_body_simple(ObjectType::Table, "ZAGW_T1", "", &spec, None);
        assert!(tbody.contains("<blue:blueSource "));
        assert!(tbody.contains("xmlns:blue=\"http://www.sap.com/wbobj/blue\""));
        assert!(tbody.contains("adtcore:type=\"TABL/DT\""));
        assert!(tbody.contains("adtcore:name=\"ZAGW_T1\""));
        assert!(tbody.contains("<adtcore:packageRef adtcore:name=\"ZPKG\"/>"));
        assert!(!tbody.contains("<tbl:table"));

        // 结构：同一 blueSource 契约，仅类型 ID 与集合不同
        let sbody = create_body_simple(ObjectType::Structure, "ZAGW_ST1", "", &spec, None);
        assert!(sbody.contains("<blue:blueSource "));
        assert!(sbody.contains("adtcore:type=\"STRU/DT\""));
        assert!(sbody.contains("<adtcore:packageRef adtcore:name=\"ZPKG\"/>"));
    }

    #[test]
    fn normalize_fm_source_converts_comment_block() {
        // RFC 读回的经典形态：FUNCTION x. + *" 注释块
        let classic = "FUNCTION zfoo.\n*\"----------------------------------------------------------------------\n*\"*\"Local Interface:\n*\"  IMPORTING\n*\"     VALUE(IV_IN) TYPE  STRING\n*\"     VALUE(IV_N) TYPE  I OPTIONAL\n*\"  EXPORTING\n*\"     VALUE(EV_OUT) TYPE  STRING\n*\"----------------------------------------------------------------------\n\n  ev_out = iv_in.\nENDFUNCTION.";
        let out = normalize_function_source(classic);
        assert!(
            out.starts_with("FUNCTION zfoo\n"),
            "开头应是无句点的 FUNCTION 行: {out}"
        );
        assert!(out.contains("  IMPORTING\n    VALUE(IV_IN) TYPE  STRING\n    VALUE(IV_N) TYPE  I OPTIONAL\n  EXPORTING\n    VALUE(EV_OUT) TYPE  STRING."));
        assert!(!out.contains("*\""), "注释块应被移除: {out}");
        // body 原样保留
        assert!(out.contains("ev_out = iv_in."));
        assert!(out.ends_with("ENDFUNCTION."));
    }

    #[test]
    fn normalize_fm_source_converts_bare_statement_form() {
        // 独立 IMPORTING 语句形态（写入疏漏/手写）
        let bare = "FUNCTION zfoo.\nIMPORTING\n  VALUE(iv) TYPE string\nEXPORTING\n  VALUE(ev) TYPE string.\n\n  ev = iv.\nENDFUNCTION.";
        let out = normalize_function_source(bare);
        assert!(out.contains("FUNCTION zfoo\n  IMPORTING\n    VALUE(iv) TYPE string\n  EXPORTING\n    VALUE(ev) TYPE string."), "{out}");
        assert!(out.contains("ev = iv."));
    }

    #[test]
    fn normalize_fm_source_keeps_inline_and_plain_forms() {
        // 已内联：原样
        let inline = "FUNCTION zfoo IMPORTING VALUE(iv) TYPE string EXPORTING VALUE(ev) TYPE string.\n  ev = iv.\nENDFUNCTION.";
        assert_eq!(normalize_function_source(inline), inline);
        // 无签名：原样
        let plain = "FUNCTION zfoo.\n  WRITE 'x'.\nENDFUNCTION.";
        assert_eq!(normalize_function_source(plain), plain);
        // 非 FM 源码：原样
        assert_eq!(
            normalize_function_source("REPORT zprog.\n"),
            "REPORT zprog.\n"
        );
    }

    #[test]
    fn parse_lock_result_extracts_fields() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<asx:abap xmlns:asx="http://www.sap.com/abapxml" version="1.0">
  <asx:values>
    <DATA>
      <LOCK_HANDLE>grishko23TD5dTRff2WJt1Q==</LOCK_HANDLE>
      <CORRNR></CORRNR>
      <CORRUSER></CORRUSER>
      <CORRTEXT></CORRTEXT>
      <IS_LOCAL>X</IS_LOCAL>
      <MODIFICATION_SUPPORT>NoModification</MODIFICATION_SUPPORT>
    </DATA>
  </asx:values>
</asx:abap>"#;
        let lock = parse_lock_result(xml).unwrap();
        assert_eq!(lock.lock_handle, "grishko23TD5dTRff2WJt1Q==");
        assert!(lock.is_local);
        assert_eq!(lock.modification_support, "NoModification");
        assert!(lock.corrnr.is_empty());
    }

    #[test]
    fn parse_lock_result_reports_conflict_exception() {
        let xml = r#"<exc:exception xmlns:exc="http://www.sap.com/adt/exc">
  <type id="EU510"></type>
  <message>User DEVELOPER is currently editing the object</message>
</exc:exception>"#;
        let err = parse_lock_result(xml).unwrap_err();
        assert_eq!(err.status, 409);
        assert_eq!(err.key, "OBJECT_LOCKED");
        assert!(err.message.contains("DEVELOPER"));
        assert!(err.message.contains("EU510"));
    }

    #[test]
    fn parse_activation_empty_body_is_success() {
        let out = parse_activation_result("  \n");
        assert!(out.success);
        assert!(out.messages.is_empty());
    }

    #[test]
    fn parse_activation_refusal_with_line_from_href() {
        // HTTP 200 + 清单拒绝：E 型消息，行号在 href 片段（line 属性恒为 1）
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<chkl:checklist xmlns:chkl="http://www.sap.com/adt/checklist">
  <chkl:properties checkExecuted="true" activationExecuted="false"/>
  <msg type="W" line="1">
    <shortText><txt>Activation was cancelled.</txt><txt>"Editing canceled" (EU 202)</txt></shortText>
  </msg>
  <msg type="E" line="1" href="/sap/bc/adt/programs/programs/ZT/source/main#start=18,18">
    <shortText><txt>Tables with headers are no longer supported in the OO context.</txt></shortText>
  </msg>
</chkl:checklist>"#;
        let out = parse_activation_result(xml);
        assert!(!out.success);
        assert!(!out.activation_executed);
        assert_eq!(out.messages.len(), 2);
        // 拆成多个 <txt> 的 shortText 拼接完整
        assert!(out.messages[0].text.contains("Activation was cancelled."));
        assert!(out.messages[0].text.contains("EU 202"));
        // 行号取 href 片段而非 line 属性
        assert_eq!(out.messages[1].line, 18);
        // 问题行：E 优先，"Line 18: …" 形态
        assert_eq!(out.problems.len(), 1);
        assert!(out.problems[0].starts_with("Line 18: "));
        assert!(out.problems[0].contains("headers"));
    }

    #[test]
    fn parse_activation_noop_is_success() {
        // activationExecuted="false" 且清单无消息 = 空转成功（同源 PUT 不产生
        // 未激活版本，激活无事可做——对象本就活跃；A4H 实证）
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<chkl:checklist xmlns:chkl="http://www.sap.com/adt/checklist">
  <chkl:properties checkExecuted="false" activationExecuted="false"/>
</chkl:checklist>"#;
        let out = parse_activation_result(xml);
        assert!(out.success, "空转应判成功而非失败");
        assert!(!out.activation_executed);
        assert!(out.messages.is_empty());
        assert!(out.problems.is_empty());
    }

    #[test]
    fn parse_activation_success_with_warnings() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<chkl:checklist xmlns:chkl="http://www.sap.com/adt/checklist">
  <chkl:properties checkExecuted="true" activationExecuted="true"/>
  <msg type="W" line="3"><shortText><txt>Enhancement spot empty.</txt></shortText></msg>
</chkl:checklist>"#;
        let out = parse_activation_result(xml);
        assert!(out.success);
        assert_eq!(out.messages.len(), 1);
        assert!(out.problems.is_empty());
    }

    #[test]
    fn parse_syntax_result_extracts_line_offset() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<chkrun:checkRunReports xmlns:chkrun="http://www.sap.com/adt/checkrun">
  <chkrun:checkReport chkrun:uri="/sap/bc/adt/programs/programs/ZT#start=1,1">
    <chkrun:checkMessageList>
      <chkrun:checkMessage chkrun:uri="/sap/bc/adt/programs/programs/ZT/source/main#start=5,9"
        chkrun:type="E" chkrun:shortText='The type "ZFOO" is unknown.'/>
      <chkrun:checkMessage chkrun:uri="/sap/bc/adt/programs/programs/ZT/source/main#start=12,1"
        chkrun:type="W" chkrun:shortText="Unused variable LV_X."/>
    </chkrun:checkMessageList>
  </chkrun:checkReport>
</chkrun:checkRunReports>"#;
        let issues = parse_syntax_result(xml);
        assert_eq!(issues.len(), 2);
        assert_eq!(issues[0].severity, "E");
        assert_eq!(issues[0].line, 5);
        assert_eq!(issues[0].offset, 9);
        assert!(issues[0].text.contains("ZFOO"));
        assert_eq!(issues[1].severity, "W");
        assert_eq!(issues[1].line, 12);
    }

    #[test]
    fn find_and_replace_unique_match() {
        let content = "REPORT ztest.\nDATA lv_x TYPE i.\nlv_x = 1.\n";
        let out = find_and_replace(content, "lv_x = 1.", "lv_x = 2.").unwrap();
        assert!(out.contains("lv_x = 2."));
        assert!(!out.contains("lv_x = 1."));
    }

    #[test]
    fn find_and_replace_rejects_ambiguous_and_missing() {
        let content = "a = 1.\nb = 1.\n";
        assert!(find_and_replace(content, "= 1.", "= 2.").is_err()); // 2 处
        assert!(find_and_replace(content, "no such line", "x").is_err()); // 0 处
        assert!(find_and_replace(content, "same", "same").is_err()); // 无变化
    }

    #[test]
    fn find_and_replace_eol_normalization() {
        // 内容 LF、old_string CRLF → 归一化后命中
        let content = "REPORT zt.\nWRITE 'x'.\n";
        let out = find_and_replace(content, "WRITE 'x'.\r\n", "WRITE 'y'.\r\n").unwrap();
        assert!(out.contains("WRITE 'y'."));
    }
    #[test]
    fn find_and_replace_case_insensitive_fallback() {
        // 大小写漂移：源码小写原文、锚点按大写化视图给（实测痛点）
        let content = "REPORT zprog.\nDATA lv_x TYPE i.\nlv_x = 1.";
        // 唯一命中（大小写不敏感）→ 兜底成功，new_string 原样写入
        let out = find_and_replace(content, "LV_X = 1.", "lv_x = 42.").unwrap();
        assert!(out.contains("lv_x = 42."), "{out}");
        assert!(out.contains("DATA lv_x"), "其余行保持原文: {out}");
        // 大小写不敏感多命中 → 明确报错
        let err = find_and_replace(content, "LV_X", "X").unwrap_err();
        assert!(err.contains("2 处"), "{err}");
    }

    #[test]
    fn find_and_replace_trailing_newline_fallback() {
        // 末行锚点多带 \n（历史必失败形态）
        let content = "REPORT zprog.\nWRITE 'end'.";
        let out = find_and_replace(content, "WRITE 'end'.\n", "WRITE 'new end'.").unwrap();
        assert_eq!(out, "REPORT zprog.\nWRITE 'new end'.");
    }

    #[test]
    fn find_and_replace_case_insensitive_with_crlf_restore() {
        // CRLF 原文 + 大小写兜底：写回时还原 CRLF 风格
        let content = "REPORT zprog.\r\nwrite 'x'.";
        let out = find_and_replace(content, "WRITE 'X'.", "WRITE 'y'.").unwrap();
        assert_eq!(out, "REPORT zprog.\r\nWRITE 'y'.");
    }

    #[test]
    fn find_and_replace_empty_old_only_on_empty_content() {
        assert_eq!(
            find_and_replace("", "", "REPORT znew.").unwrap(),
            "REPORT znew."
        );
        assert!(find_and_replace("existing", "", "x").is_err());
    }

    #[test]
    fn uri_fragment_parsing() {
        assert_eq!(uri_fragment_line("/x/source/main#start=18,7"), 18);
        assert_eq!(uri_fragment_col("/x/source/main#start=18,7"), 7);
        assert_eq!(uri_fragment_line("/x/source/main"), 0);
    }

    #[test]
    fn sources_equivalent_ignores_crlf_and_trailing_newlines() {
        assert!(sources_equivalent(
            "REPORT z.\r\nWRITE 1.\r\n",
            "REPORT z.\nWRITE 1."
        ));
        assert!(!sources_equivalent(
            "REPORT z.\nWRITE 1.",
            "REPORT z.\nWRITE 2."
        ));
    }

    #[test]
    fn inject_regen_marker_appends_and_replaces_in_place() {
        let s1 = inject_regen_marker("REPORT z.\nWRITE 1.", ObjectType::Program);
        assert!(s1.contains("*& regenerated by sap-for-agents "));
        let s2 = inject_regen_marker(&s1, ObjectType::Program);
        assert_eq!(s2.matches("*& regenerated by sap-for-agents ").count(), 1);

        let ddl = inject_regen_marker(
            "define view entity ZV as select from t000 { key mandt }",
            ObjectType::CdsView,
        );
        assert!(ddl.contains("// regenerated by sap-for-agents "));
    }

    #[test]
    fn phase3_rap_and_msag_types_urls_and_xml() {
        assert_eq!(ObjectType::parse("dcl"), Some(ObjectType::Dcl));
        assert_eq!(ObjectType::parse("bdef"), Some(ObjectType::Bdef));
        assert_eq!(ObjectType::parse("srvd"), Some(ObjectType::Srvd));
        assert_eq!(ObjectType::parse("srvb"), Some(ObjectType::Srvb));
        assert_eq!(ObjectType::parse("msag"), Some(ObjectType::Msag));

        assert_eq!(
            ObjectType::Dcl.base_rel("ZDCL_DEMO", ""),
            "acm/dcl/sources/zdcl_demo"
        );
        assert_eq!(
            ObjectType::Bdef.base_rel("ZBDEF_DEMO", ""),
            "bo/behaviordefinitions/zbdef_demo"
        );
        assert_eq!(
            ObjectType::Srvd.base_rel("ZSRVD_DEMO", ""),
            "ddic/srvd/sources/zsrvd_demo"
        );
        assert_eq!(
            ObjectType::Srvb.base_rel("ZSRVB_DEMO", ""),
            "businessservices/bindings/zsrvb_demo"
        );
        assert_eq!(
            ObjectType::Msag.base_rel("ZMSG_DEMO", ""),
            "messageclass/zmsg_demo"
        );

        assert!(ObjectType::Dcl.has_source());
        assert!(ObjectType::Bdef.has_source());
        assert!(ObjectType::Srvd.has_source());
        assert!(!ObjectType::Srvb.has_source());
        assert!(!ObjectType::Msag.has_source());

        let srvb_xml = build_srvb_create_xml(
            "ZUI_DEMO_V4",
            &SrvbCreateSpec {
                description: "Demo V4".into(),
                devclass: "$TMP".into(),
                transport: None,
                service_definition: "ZUI_DEMO_SD".into(),
                binding_type: "ODATA".into(),
                binding_version: "V4".into(),
                binding_category: "0".into(),
            },
        );
        assert!(srvb_xml.contains(r#"adtcore:type="SRVB/SVB""#));
        assert!(srvb_xml.contains(r#"adtcore:uri="/sap/bc/adt/ddic/srvd/sources/zui_demo_sd""#));
        assert!(srvb_xml.contains(r#"srvb:type="ODATA" srvb:version="V4" srvb:category="0""#));

        let msag_fixture = r#"<?xml version="1.0" encoding="utf-8"?>
<mc:messageClass adtcore:name="ZTEST" adtcore:description="Demo msgs" xmlns:mc="http://www.sap.com/adt/MessageClass" xmlns:adtcore="http://www.sap.com/adt/core">
  <adtcore:packageRef adtcore:name="$TMP"/>
  <mc:messages mc:msgno="001" mc:msgtext="Hello &amp;1" mc:selfexplainatory="true"/>
  <mc:messages mc:msgno="002" mc:msgtext="Invalid value" mc:selfexplainatory="false"/>
</mc:messageClass>"#;
        let parsed = parse_message_class_xml(msag_fixture);
        assert_eq!(parsed.name, "ZTEST");
        assert_eq!(parsed.package.as_deref(), Some("$TMP"));
        assert_eq!(parsed.messages.len(), 2);
        assert_eq!(parsed.messages[0].number, "001");
        assert_eq!(parsed.messages[0].text, "Hello &1");
        assert!(!parsed.messages[1].self_explanatory);

        let built = build_message_class_xml(
            "ZTEST",
            "Demo",
            "$TMP",
            &[MessageEntry {
                number: "7".into(),
                text: "Not found: &1".into(),
                self_explanatory: true,
            }],
        )
        .unwrap();
        assert!(built.contains(r#"mc:msgno="007""#));
        assert!(built.contains(r#"mc:msgtext="Not found: &amp;1""#));
    }
    #[test]
    fn normalize_function_source_chinese_comment_lines_safe() {
        // 回归：每行都做 "FUNCTION " 前缀判定，`* ` + 中文注释的第 9 字节
        // 落在多字节字符中间（`*`1+空格1+3N 布局）——修复前 &t[..9] 切片 panic
        let src =
            "* 中文注释验证：这一行的第 9 字节在字符内\nFUNCTION z_test.\n  RETURN.\nENDFUNCTION.";
        let out = normalize_function_source(src); // 修复前此处 panic
        assert!(out.contains("FUNCTION z_test."));
    }
}
