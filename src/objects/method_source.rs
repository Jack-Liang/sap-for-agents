//! 方法级源码读写（v1.0.0 P2.6；对标 abap-adt-mcp getMethodSource /
//! setMethodSource）。
//!
//! **无后端方法端点——100% 客户端切片**（上游同结论）：读 = 拉 include 全文
//! （source/main 或 includes/{definitions|implementations|testclasses|macros}）
//! 后按行扫描 `METHOD ... ENDMETHOD.` 块；写 = 重取 include（**不缓存**）→
//! 替换块 → 走写管线。扫描器规则（上游 methodSource.ts 同款）：
//!
//! - 注释行剥离：整行 `*` 与行内 `"` 之后（ABAP 字符串用 `'`，`"` 即注释）；
//! - METHOD 头：`METHOD <名>[.]` 或 AMDP `METHOD <名> BY DATABASE ...`；
//!   名字容忍 `if~m` / `/ns/` 命名空间；大小写不敏感；
//! - `ENDMETHOD.` 容忍行内混排（`METHOD x. ENDMETHOD.` 单行空方法）；
//! - testclasses 等多类实现文件：`in_class` 限定 `CLASS <名> IMPLEMENTATION`
//!   包裹段（方法名跨测试类可重名）。
//!
//! 能力门：无需（类 include 是基础 ADT 资源，7.52 即有）。

use crate::error::RfcError;
use crate::objects::{self, ObjectType};
use crate::systems::Sap;
use serde::Deserialize;

// 路由说明：/api/objects/class/{name}/methods|includes 是参数形态路径，与
// server.rs 的 /api/objects/{*path} 通配在 matchit 里结构性冲突——本模块的
// 端点已折叠进 server_objects 的对象 dispatcher（srvb publish/messages 同款
// 处理），handler 由 dispatcher 与 MCP 直接调用。

// ========================================================================
// include 变体与 URL
// ========================================================================

/// 合法 include 变体（与写管线 write_object_source_in 的白名单一致 + 只读变体）。
const INCLUDES: [&str; 4] = ["definitions", "implementations", "testclasses", "macros"];

fn validate_include(inc: &str) -> Result<&'static str, RfcError> {
    INCLUDES
        .iter()
        .find(|i| i.eq_ignore_ascii_case(inc))
        .copied()
        .ok_or_else(|| RfcError {
            code: -1,
            status: 400,
            message: format!(
                "include 须为 {INCLUDES:?} 之一（收到 {inc:?}）；主源码不要传 include"
            ),
            key: "INCLUDE_UNSUPPORTED".into(),
        })
}

/// include 资源相对路径（主源码 = source/main；其余 = includes/{inc}）。
fn include_rel(name: &str, inc: Option<&str>) -> String {
    let base = ObjectType::Class.base_rel(&name.to_lowercase(), "");
    match inc {
        Some(inc) => format!("{base}/includes/{inc}"),
        None => format!("{base}/source/main"),
    }
}

/// 读 include 源码（LF 归一）。version 可选（active 默认/inactive）。
async fn read_include(
    adt: &crate::adt::AdtEndpoint,
    name: &str,
    inc: Option<&str>,
    version: Option<&str>,
) -> Result<String, RfcError> {
    let mut rel = include_rel(name, inc);
    if let Some(v) = version.filter(|v| !v.is_empty()) {
        rel.push_str(&format!("?version={v}"));
    }
    let (rel_path, qs) = split_q(&rel);
    let qs_refs: Vec<(&str, &str)> = qs.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let resp = adt
        .request_raw(
            axum::http::Method::GET,
            rel_path,
            &qs_refs,
            None,
            None,
            "text/plain",
            &[],
            None,
            None,
        )
        .await?;
    let text = String::from_utf8_lossy(&resp.body).to_string();
    if !(200..300).contains(&resp.status) {
        return Err(crate::explore::adt_err(
            resp.status,
            &text,
            "读取类 include 失败",
        ));
    }
    Ok(text.replace("\r\n", "\n"))
}

fn split_q(rel: &str) -> (&str, Vec<(String, String)>) {
    match rel.split_once('?') {
        None => (rel, Vec::new()),
        Some((p, q)) => (
            p,
            q.split('&')
                .filter(|kv| !kv.is_empty())
                .map(|kv| match kv.split_once('=') {
                    Some((k, v)) => (k.to_string(), v.to_string()),
                    None => (kv.to_string(), String::new()),
                })
                .collect(),
        ),
    }
}

// ========================================================================
// GET /api/objects/class/{name}/includes
// ========================================================================

pub(crate) async fn includes_handler(
    sap: Sap,
    axum::extract::Path(name): axum::extract::Path<String>,
) -> Result<axum::Json<serde_json::Value>, RfcError> {
    let name = name.trim().to_uppercase();
    let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
    let base = ObjectType::Class.base_rel(&name.to_lowercase(), "");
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
        return Err(crate::explore::adt_err(
            resp.status,
            &xml,
            "读取类元数据失败",
        ));
    }

    // includes[] entry：includeType 属性 + link href（type text/plain 优先）
    let mut includes: Vec<serde_json::Value> = Vec::new();
    let mut cur_type: Option<String> = None;
    for e in crate::objects::walk_xml(&xml) {
        match e.name.as_str() {
            "include" => {
                cur_type = e.attr("includeType").map(str::to_string);
                // 自闭合 include（无 link 子元素）也要产出
                if let Some(t) = &cur_type {
                    if e.text.is_empty() {
                        includes.push(serde_json::json!({
                            "include_type": t,
                            "href": format!("/sap/bc/adt/oo/classes/{}/includes/{t}", name.to_lowercase()),
                        }));
                    }
                }
            }
            "link" if cur_type.is_some() && e.parent_is("include") => {
                let href = e.attr("href").unwrap_or("").to_string();
                if !href.is_empty() {
                    includes.push(serde_json::json!({
                        "include_type": cur_type.clone().unwrap_or_default(),
                        "href": href,
                    }));
                }
                cur_type = None;
            }
            _ => {}
        }
    }

    Ok(axum::Json(serde_json::json!({
        "class": name,
        "count": includes.len(),
        "includes": includes,
        "note": "include_type ∈ definitions|implementations|testclasses|macros；\
                 主源码走 /source/main 不在此列",
    })))
}

// ========================================================================
// METHOD…ENDMETHOD 行扫描器（纯函数——单测矩阵全覆盖）
// ========================================================================

/// 剥离行内注释（`"` 之后；ABAP 字符串用单引号，双引号即注释起点）。
pub(crate) fn strip_line_comment(line: &str) -> &str {
    if let Some(pos) = line.find('"') {
        &line[..pos]
    } else {
        line
    }
}

/// 一行是否为 METHOD 头（返回方法名与是否 AMDP 变体）。
pub(crate) fn method_header(line: &str) -> Option<(String, bool)> {
    let code = strip_line_comment(line).trim();
    // ASCII 前缀匹配必须走字节切片安全形态（get(..6)）：`code[..6]` 在多字节
    // 字符行上会 panic（"byte index 6 is not a char boundary"——中文 ABAP
    // 注释/非 ASCII 代码行让方法读写整条 500）。pipeline.rs
    // normalize_function_source 已修过同类问题，拆分后此处漂移回了旧写法。
    if !code
        .as_bytes()
        .get(..6)
        .is_some_and(|b| b.eq_ignore_ascii_case(b"METHOD"))
    {
        return None;
    }
    let rest = code[6..].trim_start();
    if rest.is_empty() {
        return None;
    }
    // 名字 token：到 '.' 或空白为止（容忍 if~m / /ns/name / ZCL=>M?——方法名无 =>）
    let name_end = rest
        .find(|c: char| c == '.' || c.is_whitespace())
        .unwrap_or(rest.len());
    let name = rest[..name_end].trim_end_matches('.').to_string();
    if name.is_empty() {
        return None;
    }
    // AMDP：METHOD x BY DATABASE ...（或 BY KERNEL）
    let after = rest[name_end..].trim_start();
    let amd = after
        .get(..3)
        .map(|w| w.eq_ignore_ascii_case("BY "))
        .unwrap_or(false)
        && {
            let w = after[3..].trim_start();
            let word: String = w.chars().take_while(|c| !c.is_whitespace()).collect();
            word.eq_ignore_ascii_case("DATABASE") || word.eq_ignore_ascii_case("KERNEL")
        };
    Some((name, amd))
}

/// 一行是否为 ENDMETHOD（行内注释剥离后以 ENDMETHOD. 开头）。
pub(crate) fn is_end_method(line: &str) -> bool {
    let code = strip_line_comment(line).trim_start();
    // 字节切片安全形态（同 method_header——多字节行上 code[..9] 会 panic）
    code.len() > 9
        && code
            .as_bytes()
            .get(..9)
            .is_some_and(|b| b.eq_ignore_ascii_case(b"ENDMETHOD"))
}

/// 一行是否为 `CLASS <名> IMPLEMENTATION.`（局部/测试类实现块头）。
pub(crate) fn class_impl_header(line: &str) -> Option<String> {
    let code = strip_line_comment(line).trim();
    if !code.to_ascii_uppercase().starts_with("CLASS ") {
        return None;
    }
    let rest = code[6..].trim_start();
    let name_end = rest.find(|c: char| c.is_whitespace()).unwrap_or(rest.len());
    let name = rest[..name_end].trim().to_string();
    if rest[name_end..]
        .trim_start()
        .to_ascii_uppercase()
        .starts_with("IMPLEMENTATION")
    {
        Some(name)
    } else {
        None
    }
}

/// 在 include 全文里定位方法块（行索引闭区间 [start, end]，0-based）。
/// `in_class`：多类实现文件（testclasses）里限定外层 `CLASS … IMPLEMENTATION`。
pub(crate) fn find_method_block(
    lines: &[&str],
    method: &str,
    in_class: Option<&str>,
) -> Result<(usize, usize), RfcError> {
    let mut found: Option<(usize, usize)> = None;
    let mut cur_class: Option<String> = None;
    let class_wanted = in_class.map(|c| c.trim().to_uppercase());
    for (i, line) in lines.iter().enumerate() {
        if let Some(cls) = class_impl_header(line) {
            cur_class = Some(cls);
            continue;
        }
        if let Some((name, _amd)) = method_header(line) {
            if !name.eq_ignore_ascii_case(method) {
                continue;
            }
            if let Some(want) = &class_wanted {
                match &cur_class {
                    Some(c) if c.eq_ignore_ascii_case(want) => {}
                    _ => continue, // 类限定不匹配——继续找
                }
            }
            // 找配对 ENDMETHOD；单行内联（METHOD x. ENDMETHOD.）先查本行
            let inline_end = {
                let code = strip_line_comment(line);
                match code.find('.') {
                    Some(dot) => {
                        let tail = code[dot..].trim_start_matches('.').trim_start();
                        // 字节切片安全形态（同上）
                        tail.len() > 9
                            && tail
                                .as_bytes()
                                .get(..9)
                                .is_some_and(|b| b.eq_ignore_ascii_case(b"ENDMETHOD"))
                    }
                    None => false,
                }
            };
            let end = if inline_end {
                i
            } else {
                lines[i + 1..]
                    .iter()
                    .position(|l| is_end_method(l))
                    .map(|off| i + 1 + off)
                    .ok_or_else(|| unterminated(method))?
            };
            found = Some((i, end));
            break;
        }
    }
    found.ok_or_else(|| RfcError {
        code: -1,
        status: 404,
        message: format!(
            "方法 {method:?} 未找到{}（include 里没有 METHOD {method} 块——检查名字与 include 选择）",
            in_class
                .map(|c| format!("（限定 {c} 的实现块内）"))
                .unwrap_or_default()
        ),
        key: "METHOD_NOT_FOUND".into(),
    })
}

fn unterminated(method: &str) -> RfcError {
    RfcError {
        code: -1,
        status: 422,
        message: format!("方法 {method:?} 的 METHOD 块缺 ENDMETHOD.——include 源码不完整"),
        key: "METHOD_UNTERMINATED".into(),
    }
}

// ========================================================================
// GET /api/objects/class/{name}/methods/{method}
// ========================================================================

#[derive(Deserialize, Default)]
pub struct MethodQuery {
    #[serde(default)]
    pub(crate) include: Option<String>,
    #[serde(default)]
    pub(crate) version: Option<String>,
    /// testclasses 里限定外层类
    #[serde(default)]
    pub(crate) in_class: Option<String>,
}

pub(crate) async fn get_method_handler(
    sap: Sap,
    axum::extract::Path((name, method)): axum::extract::Path<(String, String)>,
    axum::extract::Query(q): axum::extract::Query<MethodQuery>,
) -> Result<axum::Json<serde_json::Value>, RfcError> {
    let name = name.trim().to_uppercase();
    let method = method.trim().trim_end_matches('.').to_string();
    let inc = match q.include.as_deref() {
        Some(i) if !i.is_empty() => Some(validate_include(i)?),
        _ => None,
    };
    let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
    let source = read_include(adt, &name, inc, q.version.as_deref()).await?;
    let lines: Vec<&str> = source.split('\n').collect();
    let (start, end) = find_method_block(&lines, &method, q.in_class.as_deref())?;
    let block = lines[start..=end].join("\n");

    Ok(axum::Json(serde_json::json!({
        "class": name,
        "method": method,
        "include": inc,
        "in_class": q.in_class,
        "start_line": start + 1,
        "end_line": end + 1,
        "lines": end - start + 1,
        "source": block,
        "hint": "PUT 同路径：{source|body, transport?, activate?}——body 传方法体\
                 （自动包 METHOD 头尾），source 传完整块",
    })))
}

// ========================================================================
// PUT /api/objects/class/{name}/methods/{method}
// ========================================================================

#[derive(Deserialize)]
pub struct MethodPutBody {
    /// 完整 METHOD…ENDMETHOD 块
    #[serde(default)]
    source: Option<String>,
    /// 仅方法体（自动包原 METHOD 头与 ENDMETHOD. 脚注）
    #[serde(default)]
    body: Option<String>,
    /// testclasses 里限定外层类
    #[serde(default)]
    in_class: Option<String>,
    #[serde(default)]
    include: Option<String>,
    /// 方法短文本：upsert 到定义区声明上方的 ABAP Doc
    /// `<p class="shorttext">` 段（ADT 成员描述的唯一载体）。仅主源码路径
    /// （include 缺省）支持——短文本属于 DEFINITION 区。
    #[serde(default)]
    description: Option<String>,
    #[serde(default = "default_true")]
    activate: bool,
    #[serde(default)]
    transport: Option<String>,
}

fn default_true() -> bool {
    true
}

pub(crate) async fn put_method_handler(
    sap: Sap,
    axum::extract::Path((name, method)): axum::extract::Path<(String, String)>,
    body: axum::Json<MethodPutBody>,
) -> Result<axum::Json<serde_json::Value>, RfcError> {
    let name = name.trim().to_uppercase();
    let method = method.trim().trim_end_matches('.').to_string();
    let inc = match body.include.as_deref() {
        Some(i) if !i.is_empty() => Some(validate_include(i)?),
        _ => None,
    };
    let (source_given, body_given) = (body.source.is_some(), body.body.is_some());
    if source_given == body_given {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: "source 与 body 二选一：source=完整 METHOD 块；body=仅方法体（自动包头尾）"
                .into(),
            key: "METHOD_INPUT_AMBIGUOUS".into(),
        });
    }
    let desc = body
        .description
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    // 短文本写在 DEFINITION 区声明上方——implementations/testclasses include
    // 里没有声明行，无处安放
    if desc.is_some() && inc.is_some() {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: "description 仅支持主源码路径（include 缺省）——方法短文本写在定义区声明上方"
                .into(),
            key: "METHOD_DESC_SCOPE_UNSUPPORTED".into(),
        });
    }

    let sys = sap.arc();
    let adt = sys.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
    // 重取 include（绝不缓存——切片基于写前的权威状态）
    let current = read_include(adt, &name, inc, None).await?;
    let lines: Vec<&str> = current.split('\n').collect();
    let (start, end) = find_method_block(&lines, &method, body.in_class.as_deref())?;

    let (new_block, body_wrapped) = match (&body.source, &body.body) {
        (Some(src), _) => {
            let trimmed = src.replace("\r\n", "\n").trim().to_string();
            let src_lines: Vec<&str> = trimmed.split('\n').collect();
            // 完整块校验：首行是同名 METHOD 头，末行是 ENDMETHOD
            let head_ok = method_header(src_lines.first().copied().unwrap_or(""))
                .map(|(n, _)| n.eq_ignore_ascii_case(&method))
                .unwrap_or(false);
            let tail_ok = src_lines
                .last()
                .copied()
                .map(is_end_method)
                .unwrap_or(false);
            if !head_ok || !tail_ok {
                return Err(RfcError {
                    code: -1,
                    status: 400,
                    message: "source 必须是完整块：首行 METHOD <名>[.]，末行 ENDMETHOD.\
                              （只改方法体请用 body 字段）"
                        .into(),
                    key: "METHOD_BLOCK_MALFORMED".into(),
                });
            }
            (trimmed, false)
        }
        (_, Some(b)) => {
            let wrapped = format!(
                "{}\n{}\n{}",
                lines[start].trim_end(),
                b.replace("\r\n", "\n").trim(),
                lines[end].trim_end()
            );
            (wrapped, true)
        }
        _ => unreachable!("前面已互斥校验"),
    };

    // 替换块 → 全文回写
    let mut updated: Vec<String> = lines.iter().map(|s| s.to_string()).collect();
    updated.splice(start..=end, new_block.split('\n').map(str::to_string));
    let mut new_source = updated.join("\n");
    // description：声明上方 upsert ABAP Doc 短文本（同一份全文一次写入）
    let mut description_set = false;
    if let Some(d) = desc {
        new_source = crate::objects::abap_doc::upsert_shorttext_doc(&new_source, &method, d)
            .ok_or_else(|| RfcError {
                code: -1,
                status: 400,
                message: format!(
                    "定义区未找到方法 {method} 的 METHODS/CLASS-METHODS 独立声明\
                     ——description 不支持逗号列表形态的声明（请拆成独立 METHODS 行）"
                ),
                key: "METHOD_DECLARATION_NOT_FOUND".into(),
            })?;
        description_set = true;
    }

    let outcome = objects::write_object_source_in(
        &sys,
        ObjectType::Class,
        &name,
        "",
        &new_source,
        body.transport.as_deref(),
        body.activate,
        false,
        None,
        inc,
        true,
        None,
    )
    .await?;
    let outcome_json = serde_json::to_value(&outcome).unwrap_or_default();
    let mut resp = serde_json::json!({
        "class": name,
        "method": method,
        "include": inc,
        "replaced_lines": end - start + 1,
        "body_wrapped": body_wrapped,
        "write": outcome_json,
    });
    if description_set {
        resp["description_set"] = serde_json::json!(true);
    }
    Ok(axum::Json(resp))
}

// ========================================================================
// 测试（扫描器单测矩阵）
// ========================================================================

#[cfg(test)]
mod tests {
    use super::*;

    const IMPL_SRC: &str = r#"CLASS zcl_demo IMPLEMENTATION.

  METHOD do_work.
    DATA lv_x TYPE i.
    lv_x = 1. " trailing comment
    WRITE lv_x.
  ENDMETHOD.

  METHOD if~ops~handle.
    RETURN.
  ENDMETHOD.

  METHOD /ns/reader.
    RETURN.
  ENDMETHOD.

  METHOD amd_proc BY DATABASE PROCEDURE FOR HDB LANGUAGE SQLSCRIPT.
    SELECT * FROM dummy;
  ENDMETHOD.

  METHOD empty_inline. ENDMETHOD.
ENDCLASS."#;

    /// 多字节字符行（中文注释紧邻关键字字节边界）——回归锁：字节切片
    /// 不安全形态在此类行上 panic（"byte index 6 is not a char boundary"）
    const MULTIBYTE_SRC: &str = r#"CLASS zcl_cn IMPLEMENTATION.
  * 这是一段中文注释，第二与第三个汉字恰好跨越第 6 与第 9 字节边界
  METHOD 中文场景.
    RETURN. " 行内中文注释 不炸
  ENDMETHOD.
ENDCLASS."#;

    #[test]
    fn multibyte_lines_do_not_panic() {
        // 逐行扫描全文（与 find_method_block 同路径）：修复前这里必 panic
        let lines: Vec<&str> = MULTIBYTE_SRC.split('\n').collect();
        for l in &lines {
            let _ = method_header(l);
            let _ = is_end_method(l);
        }
        let (s, e) = find_method_block(&lines, "中文场景", None).unwrap();
        assert_eq!(lines[e].trim(), "ENDMETHOD.");
        assert!(lines[s].contains("中文场景"));
        // 非方法行一律不误判
        assert!(
            method_header("* 这是一段中文注释，第二与第三个汉字恰好跨越第 6 与第 9 字节边界")
                .is_none()
        );
        assert!(!is_end_method("  RETURN. 行内中文注释"));
    }

    #[test]
    fn finds_plain_namespaced_and_amdp_blocks() {
        let lines: Vec<&str> = IMPL_SRC.split('\n').collect();
        let (s, e) = find_method_block(&lines, "DO_WORK", None).unwrap();
        assert_eq!(lines[s].trim(), "METHOD do_work.");
        assert_eq!(lines[e].trim(), "ENDMETHOD.");

        let (s2, _) = find_method_block(&lines, "if~ops~handle", None).unwrap();
        assert!(lines[s2].contains("if~ops~handle"));

        let (s3, _) = find_method_block(&lines, "/ns/reader", None).unwrap();
        assert!(lines[s3].contains("/ns/reader"));

        // AMDP（BY DATABASE）也算 METHOD 头
        let (s4, e4) = find_method_block(&lines, "AMD_PROC", None).unwrap();
        assert!(lines[s4].to_uppercase().contains("BY DATABASE"));
        assert_eq!(lines[e4].trim(), "ENDMETHOD.");
    }

    #[test]
    fn inline_empty_method_is_one_line_block() {
        let lines: Vec<&str> = IMPL_SRC.split('\n').collect();
        let (s, e) = find_method_block(&lines, "empty_inline", None).unwrap();
        assert_eq!(s, e, "单行 METHOD x. ENDMETHOD. 应折叠为同一行");
        assert!(lines[s].contains("empty_inline"));
    }

    #[test]
    fn comment_lines_do_not_create_headers() {
        let lines = vec![
            "* METHOD fake_in_comment.",
            "  WRITE 'x'. \" METHOD also_in_comment.",
            "  METHOD real_one.",
            "  ENDMETHOD.",
        ];
        assert!(
            find_method_block(&lines, "fake_in_comment", None).is_err(),
            "整行注释不应命中"
        );
        assert!(
            find_method_block(&lines, "also_in_comment", None).is_err(),
            "行内注释不应命中"
        );
        assert!(find_method_block(&lines, "real_one", None).is_ok());
    }

    #[test]
    fn in_class_qualifier_selects_block_in_testclasses() {
        // 两个测试类同名方法 → in_class 限定
        let lines: Vec<&str> = vec![
            "CLASS lcl_a IMPLEMENTATION.",
            "  METHOD run.",
            "    a.",
            "  ENDMETHOD.",
            "ENDCLASS.",
            "CLASS lcl_b IMPLEMENTATION.",
            "  METHOD run.",
            "    b.",
            "  ENDMETHOD.",
            "ENDCLASS.",
        ];
        let (s, e) = find_method_block(&lines, "run", Some("lcl_b")).unwrap();
        assert_eq!(lines[s + 1].trim(), "b.");
        assert_eq!(e, 8);
        // 限定不存在的类 → 未找到
        assert!(find_method_block(&lines, "run", Some("lcl_c")).is_err());
    }

    #[test]
    fn unterminated_method_block_is_rejected() {
        let lines = vec!["METHOD broken.", "  x = 1."];
        let err = find_method_block(&lines, "broken", None).unwrap_err();
        assert_eq!(err.key, "METHOD_UNTERMINATED");
    }

    #[test]
    fn strip_comment_keeps_quoted_text_intact() {
        assert_eq!(strip_line_comment("x = 1. \" note"), "x = 1. ");
        assert_eq!(strip_line_comment("x = 'it''s ok'."), "x = 'it''s ok'.");
    }

    #[test]
    fn include_rel_matches_write_pipeline() {
        assert_eq!(
            include_rel("zcl_demo", None),
            "oo/classes/ZCL_DEMO/source/main",
            "base_rel 大写化（与写管线一致）"
        );
        assert_eq!(
            include_rel("zcl_demo", Some("testclasses")),
            "oo/classes/ZCL_DEMO/includes/testclasses"
        );
    }
}
