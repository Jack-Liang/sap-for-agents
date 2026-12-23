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

//! # 对象类型与资源 URL + 轻量 XML 遍历
//!
//! 本文件由 objects 域拆分生成（v1.0.0 工程化整理）——内容原样搬移。

use crate::adt::encode_path_segment;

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
pub(crate) fn uri_fragment_line(uri: &str) -> u32 {
    let Some(i) = uri.find("#start=") else {
        return 0;
    };
    let rest = &uri[i + "#start=".len()..];
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().unwrap_or(0)
}

/// URI 片段中取列号（0 = 无）。
pub(crate) fn uri_fragment_col(uri: &str) -> u32 {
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
