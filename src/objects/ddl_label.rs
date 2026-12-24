//! DDL `@EndUserText.label` 提取（描述门禁）。
//!
//! 表/结构在 SE11 里的短文本来自 DDL 头部的 `@EndUserText.label`（激活时落
//! DDIC 文本表），create 壳的 adtcore:description 只是对象元数据——两者不是
//! 一回事。此前的写入管线对 DDL 原样 PUT、零校验：AI 漏写 label 时对象静默
//! 落库为「无描述」。本模块提供纯文本扫描器，供写入管线的门禁调用
//! （`write_object_source_in` 的 Table/Structure/CdsView 分支）。
//!
//! 语法容差（CDS 与 DDL 表述一致）：注解名大小写不敏感；`:` 可有可无、
//! 前后空白任意；值是单引号字面量，`''` 转义为 `'`。

/// 提取 DDL 源码中 `@EndUserText.label` 的值。
/// 注解不存在、值为空串、或只出现在注释/字符串字面量里 → `None`。
pub fn ddl_label(source: &str) -> Option<String> {
    let bytes = source.as_bytes();
    let mut i = 0usize;
    // 逐字符状态机：正文 / 行注释 `//` / 块注释 `/* */` / 单引号字符串
    while i < bytes.len() {
        match bytes[i] {
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                // 行注释：吃到行尾
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                // 块注释：吃到 */
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(bytes.len());
            }
            b'\'' => {
                // 字符串字面量：'' 是转义引号；注解命中后才解析值，这里整段跳过
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\'' {
                        if bytes.get(i + 1) == Some(&b'\'') {
                            i += 2;
                            continue;
                        }
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            b'@' => {
                // 候选注解：大小写不敏感匹配 endusertext.label
                if source[i + 1..]
                    .get(.."endusertext.label".len())
                    .is_some_and(|s| s.eq_ignore_ascii_case("endusertext.label"))
                {
                    let after = i + 1 + "endusertext.label".len();
                    // 注解名边界：后面必须是空白 / ':' / 文件尾，排除
                    // @EndUserText.labelXX 之类更长的注解名
                    let boundary = bytes
                        .get(after)
                        .is_none_or(|b| matches!(b, b' ' | b'\t' | b'\r' | b'\n' | b':'));
                    if boundary {
                        return label_value(&source[after..]);
                    }
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    None
}

/// 解析注解名之后的值：空白 → `:`（可选）→ 空白 → 单引号字面量（'' 转义）。
/// 无字面量、或字面量 trim 后为空 → `None`（视为缺失）。
fn label_value(s: &str) -> Option<String> {
    let s = s.trim_start_matches([' ', '\t', '\r', '\n']);
    let s = match s.strip_prefix(':') {
        Some(after_colon) => after_colon.trim_start(),
        None => s, // ':' 可有可无（ADT 模板带冒号，CDS 常见无空格紧贴）
    };
    let s = s.strip_prefix('\'')?;
    let mut out = String::new();
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\'' {
            // 闭合引号（'' 转义则继续收集）
            if chars.next() == Some('\'') {
                out.push('\'');
            } else {
                let trimmed = out.trim().to_string();
                return (!trimmed.is_empty()).then_some(trimmed);
            }
        } else {
            out.push(c);
        }
    }
    // 未闭合的字面量：按已收集内容处理
    let trimmed = out.trim().to_string();
    (!trimmed.is_empty()).then_some(trimmed)
}

// ========================================================================
// 测试（纯函数矩阵）
// ========================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_label_with_colon() {
        assert_eq!(
            ddl_label("@EndUserText.label : 'Material Description'"),
            Some("Material Description".into())
        );
    }

    #[test]
    fn finds_label_without_colon() {
        assert_eq!(
            ddl_label("@EndUserText.label '库存抬头'"),
            Some("库存抬头".into())
        );
    }

    #[test]
    fn case_insensitive_annotation() {
        assert_eq!(ddl_label("@endusertext.LABEL: 'x'"), Some("x".into()));
    }

    #[test]
    fn escaped_quote_in_value() {
        assert_eq!(
            ddl_label("@EndUserText.label : 'It''s fine'"),
            Some("It's fine".into())
        );
    }

    #[test]
    fn realistic_define_table() {
        let src = "@EndUserText.label : '销售订单头'\n@AbapCatalog.tableCategory : #TRANSPARENT\n@AbapCatalog.deliveryClass : #A\n@AbapCatalog.dataMaintenance : #LIMITED\ndefine table zsales_order {\n  key client : abap.clnt not null;\n  key order_id : abap.char(10) not null;\n}";
        assert_eq!(ddl_label(src), Some("销售订单头".into()));
    }

    #[test]
    fn missing_annotation_is_none() {
        assert_eq!(ddl_label("define table zfoo { x : abap.char(1); }"), None);
    }

    #[test]
    fn empty_value_is_none() {
        assert_eq!(ddl_label("@EndUserText.label : ''"), None);
        assert_eq!(ddl_label("@EndUserText.label : '   '"), None);
    }

    #[test]
    fn annotation_in_line_comment_is_none() {
        assert_eq!(
            ddl_label("// @EndUserText.label : 'fake'\ndefine table zfoo { x : abap.char(1); }"),
            None
        );
    }

    #[test]
    fn annotation_in_block_comment_is_none() {
        assert_eq!(
            ddl_label("/* @EndUserText.label : 'fake' */\n@EndUserText.label : 'real'"),
            Some("real".into())
        );
    }

    #[test]
    fn annotation_inside_string_literal_is_none() {
        // 字符串里的注解样子不是注解；且该字符串不是 label 值
        assert_eq!(ddl_label("a = '@EndUserText.label : fake'"), None);
    }

    #[test]
    fn longer_annotation_name_not_matched() {
        assert_eq!(ddl_label("@EndUserText.labelExtra : 'x'"), None);
    }

    #[test]
    fn value_missing_is_none() {
        assert_eq!(ddl_label("@EndUserText.label"), None);
        assert_eq!(ddl_label("@EndUserText.label define table"), None);
    }
}
