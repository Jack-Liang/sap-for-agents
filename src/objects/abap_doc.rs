//! ABAP Doc 短文本（方法描述）扫描与 upsert。
//!
//! ADT 世界里类/接口方法的「描述」（SE24 短文本、SEOCOMPOTX）由源码里的
//! ABAP Doc 短文本段落承载：声明上方连续 `"!` 注释块中的
//! `<p class="shorttext">…</p>`。成员短文本没有独立的 REST 元数据写通道
//! （abapGit issue #6442：ADT 与 SE80 产物在 SEOCOMPOTX 的差异即源于此）。
//!
//! 门禁语义：新建类/接口方法的唯一通道是全源码写入（method PUT 只替换已
//! 存在的 IMPLEMENTATION 块，永远不新增声明）——所以在全源码写入处 lint
//! 即覆盖所有方法的诞生点。默认仅 public section 强制（intf 无分区、全部
//! 强制）；`REDEFINITION` 的短文本继承自父声明，豁免。
//!
//! 两个入口：
//! - [`missing_public_method_docs`]：写入管线的门禁（缺失 → 400 列清单）；
//! - [`upsert_shorttext_doc`]：method PUT 的 `description` 字段落地。

// ========================================================================
// 行级扫描原语
// ========================================================================

/// 剥离一行里的 `"` 行内注释（单引号字面量里的 `"` 不算注释起点）。
fn strip_line_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut in_string = false;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\'' => in_string = !in_string,
            b'"' if !in_string => return &line[..i],
            _ => {}
        }
        i += 1;
    }
    line
}

/// 是否 ABAP Doc 整行注释（首个非空白 token 是 `"!`）；返回注释正文。
/// 注意不能用 strip_line_comment 识别——`"!` 本身就是注释起点，剥完只剩缩进。
fn doc_content(line: &str) -> Option<&str> {
    line.trim_start().strip_prefix("\"!")
}

/// 声明关键词 → 其后的文本（小写视图）。空白或 `:` 开头才算名字边界，
/// 排除 METHODSXX 之类假关键词。
fn method_decl_rest(clean_lower: &str) -> Option<&str> {
    for kw in ["class-methods", "methods"] {
        if let Some(rest) = clean_lower.strip_prefix(kw) {
            if rest.is_empty()
                || rest.starts_with(' ')
                || rest.starts_with('\t')
                || rest.starts_with(':')
            {
                return Some(rest);
            }
        }
    }
    None
}

/// 声明行解析：`METHODS`/`CLASS-METHODS` 关键词行 → (声明的名字清单, 是否 REDEFINITION)。
/// 支持同行逗号列表（`METHODS: a, b.`）；跨行续体只取首行能见到的名字。
fn parse_method_decls(clean: &str) -> Option<Vec<(String, bool)>> {
    let lower = clean.to_ascii_lowercase();
    let rest_lower = method_decl_rest(&lower)?;
    // to_ascii_lowercase 保持字节长度不变，可安全回切原文
    let rest = &clean[(clean.len() - rest_lower.len())..];
    let rest = rest.trim_start();
    let mut out = Vec::new();
    if let Some(list) = rest.strip_prefix(':') {
        for part in list.split(',') {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            out.push(single_decl(part));
        }
    } else {
        out.push(single_decl(rest));
    }
    Some(out)
}

/// 单个声明片段 → (方法名, 是否 REDEFINITION)。
fn single_decl(part: &str) -> (String, bool) {
    let lower = part.to_ascii_lowercase();
    let redef = lower
        .split_whitespace()
        .any(|t| t.trim_end_matches(['.', ',']) == "redefinition");
    let name = part
        .split(|c: char| c.is_whitespace() || c == '(')
        .find(|t| !t.is_empty())
        .unwrap_or("")
        .trim_end_matches(['.', ','])
        .to_string();
    (name, redef)
}

/// 声明行上方的连续 ABAP Doc 块（`"!` 整行注释；返回各行的注释正文，自上而下）。
fn doc_block_above<'a>(lines: &[&'a str], decl_idx: usize) -> Vec<&'a str> {
    let mut out = Vec::new();
    let mut i = decl_idx;
    while i > 0 {
        i -= 1;
        match doc_content(lines[i]) {
            Some(doc) => out.push(doc.trim()),
            None => break,
        }
    }
    out.reverse();
    out
}

/// Doc 块里是否已有非空 `<p class="shorttext">…</p>` 段。
fn has_shorttext(doc_lines: &[&str]) -> bool {
    const TAG: &str = "<p class=\"shorttext\">";
    doc_lines.iter().any(|l| {
        let lower = l.to_ascii_lowercase();
        lower.find(TAG).is_some_and(|start| {
            let after = &lower[start + TAG.len()..];
            after
                .find("</p>")
                .is_some_and(|end| !after[..end].trim().is_empty())
        })
    })
}

// ========================================================================
// 门禁：public 区缺短文本的方法清单
// ========================================================================

/// 找出缺 ABAP Doc 短文本的方法声明名。
/// `is_intf=true`：接口源码无分区概念，全部方法强制；类源码仅 public section
/// 强制（protected/private 不查）。`REDEFINITION` 豁免。
pub fn missing_public_method_docs(source: &str, is_intf: bool) -> Vec<String> {
    let lines: Vec<&str> = source.split('\n').collect();
    let mut section = Section::None;
    let mut missing = Vec::new();
    for (idx, raw) in lines.iter().enumerate() {
        let clean = strip_line_comment(raw).trim();
        let lower = clean.to_ascii_lowercase();
        // 分区标记（类）；新 CLASS DEFINITION 重置（intf 无分区，标记无效也无害）
        if lower.starts_with("public section") {
            section = Section::Public;
        } else if lower.starts_with("protected section") {
            section = Section::Protected;
        } else if lower.starts_with("private section") {
            section = Section::Private;
        } else if lower.starts_with("class ") && lower.contains("definition") {
            section = Section::None;
        }
        if method_decl_rest(&lower).is_none() {
            continue;
        }
        let enforce = is_intf || section == Section::Public;
        if !enforce {
            continue;
        }
        let Some(decls) = parse_method_decls(clean) else {
            continue;
        };
        let doc_ok = has_shorttext(&doc_block_above(&lines, idx));
        for (name, redef) in decls {
            if redef || doc_ok || name.is_empty() || missing.contains(&name) {
                continue;
            }
            missing.push(name);
        }
    }
    missing
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Section {
    None,
    Public,
    Protected,
    Private,
}

// ========================================================================
// upsert：方法短文本落地（method PUT 的 description 字段）
// ========================================================================

/// XML 转义短文本内容（Doc 段落是文本节点，& < > 三个必转）。
fn escape_doc_text(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// 在 `method` 的声明（`METHODS`/`CLASS-METHODS` 独立声明）上方 upsert 短文本：
/// Doc 块里已有 `<p class="shorttext">` → 原位替换其内容；没有 → 作为块首行
/// 插入（无 Doc 块 → 直接插在声明上方，沿用声明行缩进）。
/// 声明未找到（含逗号列表形态——短文本无处安放）→ `None`。
pub fn upsert_shorttext_doc(source: &str, method: &str, desc: &str) -> Option<String> {
    const TAG: &str = "<p class=\"shorttext\">";
    let lines: Vec<&str> = source.split('\n').collect();
    let desc_single = desc.split_whitespace().collect::<Vec<_>>().join(" ");
    let desc_esc = escape_doc_text(&desc_single);
    for (idx, raw) in lines.iter().enumerate() {
        let clean = strip_line_comment(raw).trim();
        let lower = clean.to_ascii_lowercase();
        if method_decl_rest(&lower).is_none() {
            continue;
        }
        let Some(decls) = parse_method_decls(clean) else {
            continue;
        };
        // 逗号列表（多个名字）无法定位单一短文本落点——交给调用方明确报错
        if decls.len() > 1 {
            continue;
        }
        if !decls.iter().any(|(n, _)| n.eq_ignore_ascii_case(method)) {
            continue;
        }
        // 找到声明行：定位上方连续 Doc 块
        let indent_len = raw.len() - raw.trim_start().len();
        let indent = &raw[..indent_len];
        let doc_line = format!("{indent}\"! {TAG}{}</p>", desc_esc);
        let mut block_start = idx;
        while block_start > 0 && doc_content(lines[block_start - 1]).is_some() {
            block_start -= 1;
        }
        let mut updated: Vec<String> = lines.iter().map(|s| s.to_string()).collect();
        if block_start < idx {
            // 已有 Doc 块：块内已有短文本行 → 原位替换内容；否则插入块首
            for j in block_start..idx {
                let lower_line = updated[j].to_ascii_lowercase();
                let Some(pos) = lower_line.find(TAG) else {
                    continue;
                };
                let content_start = pos + TAG.len();
                let close = updated[j][content_start..]
                    .find("</p>")
                    .map(|e| content_start + e);
                updated[j] = match close {
                    Some(close) => format!(
                        "{}<p class=\"shorttext\">{}</p>{}",
                        &updated[j][..content_start],
                        desc_esc,
                        &updated[j][close..]
                    ),
                    // 无闭合标签的异常形态：整行替换为标准短文本行
                    None => doc_line.clone(),
                };
                return Some(updated.join("\n"));
            }
            updated.insert(block_start, doc_line);
        } else {
            updated.insert(idx, doc_line);
        }
        return Some(updated.join("\n"));
    }
    None
}

// ========================================================================
// 测试（纯函数矩阵）
// ========================================================================

#[cfg(test)]
mod tests {
    use super::*;

    const CLASS_SRC: &str = "\
CLASS zcl_demo DEFINITION PUBLIC FINAL CREATE OPTIONAL.
  PUBLIC SECTION.
    INTERFACES if_oo_adt_classrun.
    METHODS get_data
      IMPORTING iv_id TYPE i
      EXPORTING ev_ok TYPE abap_bool.
    METHODS refresh REDEFINITION.
    METHODS: helper_a, helper_b.
  PROTECTED SECTION.
    METHODS do_internal.
  PRIVATE SECTION.
    METHODS log_write.
ENDCLASS.
CLASS zcl_demo IMPLEMENTATION.
  METHOD get_data.
  ENDMETHOD.
  METHOD do_internal.
  ENDMETHOD.
ENDCLASS.";

    #[test]
    fn public_methods_without_docs_are_listed() {
        let missing = missing_public_method_docs(CLASS_SRC, false);
        // refresh REDEFINITION 豁免；protected/private（do_internal/log_write）不查；
        // IMPLEMENTATION 里的 METHOD 行不是声明
        assert_eq!(missing, vec!["get_data", "helper_a", "helper_b"]);
    }

    #[test]
    fn documented_public_method_passes() {
        let src = "\
CLASS zcl_d DEFINITION.
  PUBLIC SECTION.
    \"! <p class=\"shorttext\">读取数据</p>
    \"! 详细说明。
    METHODS get_data.
ENDCLASS.";
        assert!(missing_public_method_docs(src, false).is_empty());
    }

    #[test]
    fn plain_doc_comment_without_shorttext_tag_does_not_count() {
        let src = "\
CLASS zcl_d DEFINITION.
  PUBLIC SECTION.
    \"! 只有一段普通说明，没有 shorttext 段。
    METHODS get_data.
ENDCLASS.";
        assert_eq!(missing_public_method_docs(src, false), vec!["get_data"]);
    }

    #[test]
    fn interface_enforces_all_methods() {
        let src = "\
INTERFACE zif_demo PUBLIC.
  METHODS alpha.
  METHODS beta REDEFINITION.
ENDINTERFACE.";
        let missing = missing_public_method_docs(src, true);
        assert_eq!(missing, vec!["alpha"]);
    }

    #[test]
    fn class_protected_section_not_enforced() {
        let src = "\
CLASS zcl_d DEFINITION.
  PROTECTED SECTION.
    METHODS hidden_helper.
ENDCLASS.";
        assert!(missing_public_method_docs(src, false).is_empty());
    }

    #[test]
    fn class_methods_keyword_enforced_too() {
        let src = "\
CLASS zcl_d DEFINITION.
  PUBLIC SECTION.
    CLASS-METHODS create_instance.
ENDCLASS.";
        assert_eq!(
            missing_public_method_docs(src, false),
            vec!["create_instance"]
        );
    }

    #[test]
    fn inline_comment_code_not_confused() {
        let src = "\
CLASS zcl_d DEFINITION.
  PUBLIC SECTION.
    METHODS get_data. \" 后面的注释里提到 METHODS fake
ENDCLASS.";
        assert_eq!(missing_public_method_docs(src, false), vec!["get_data"]);
    }

    // ---- upsert ----

    #[test]
    fn upsert_inserts_above_undocumented_declaration() {
        let out = upsert_shorttext_doc(CLASS_SRC, "get_data", "读取业务数据").unwrap();
        assert!(out.contains("\"! <p class=\"shorttext\">读取业务数据</p>\n    METHODS get_data"));
    }

    #[test]
    fn upsert_replaces_existing_shorttext() {
        let src = "\
CLASS zcl_d DEFINITION.
  PUBLIC SECTION.
    \"! <p class=\"shorttext\">旧描述</p>
    METHODS get_data.
ENDCLASS.";
        let out = upsert_shorttext_doc(src, "get_data", "新描述").unwrap();
        assert!(out.contains("新描述"));
        assert!(!out.contains("旧描述"));
    }

    #[test]
    fn upsert_prepends_into_existing_doc_block() {
        let src = "\
CLASS zcl_d DEFINITION.
  PUBLIC SECTION.
    \"! 详细说明。
    METHODS get_data.
ENDCLASS.";
        let out = upsert_shorttext_doc(src, "get_data", "短文本").unwrap();
        let lines: Vec<&str> = out.split('\n').collect();
        // 短文本插到 Doc 块首行：[2]=短文本、[3]=原有详细说明
        assert!(lines[2].contains("<p class=\"shorttext\">短文本</p>"));
        assert!(lines[3].contains("详细说明"));
    }

    #[test]
    fn upsert_escapes_xml_entities() {
        let out = upsert_shorttext_doc("METHODS m.", "m", "a<b & c>d").unwrap();
        assert!(out.contains("a&lt;b &amp; c&gt;d"));
    }

    #[test]
    fn upsert_unknown_method_is_none() {
        assert!(upsert_shorttext_doc(CLASS_SRC, "nope", "x").is_none());
    }

    #[test]
    fn upsert_skips_comma_list_declaration() {
        // helper_a 声明在逗号列表里 → None（无法安放单一短文本）
        assert!(upsert_shorttext_doc(CLASS_SRC, "helper_a", "x").is_none());
    }

    #[test]
    fn upsert_multiline_desc_flattened() {
        let out = upsert_shorttext_doc("METHODS m.", "m", "第一行\n第二行").unwrap();
        assert!(out.contains("第一行 第二行"));
    }
}
