use crate::ffi::SAP_UC;

/// Rust UTF-8 字符串 → SAP UTF-16 宽字符数组（自动补末尾 0 终止符）
/// 对应 C SDK 中的 cU("xxx") 宏
pub fn str_to_sap_uc(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// SAP UTF-16 指针 → Rust UTF-8 String
/// # Safety
/// 调用方需保证指针有效，且 max_len 不越界
pub unsafe fn sap_uc_to_string(ptr: *const SAP_UC, max_len: usize) -> String {
    if ptr.is_null() {
        return String::new();
    }
    // 统计字符串实际长度（遇到 0 终止符结束）
    let mut len = 0;
    while len < max_len && *ptr.add(len) != 0 {
        len += 1;
    }
    let slice = std::slice::from_raw_parts(ptr, len);
    String::from_utf16_lossy(slice)
}

/// 按字符边界截断到 ≤ max_bytes 字节 + `…` 后缀（多字节安全版截断）。
///
/// SAP 错误体/消息常含中文（3 字节/字），`String::truncate` 或 `&s[..N]`
/// 按字节直切会切进字符中间 panic——曾各炸过一版：`set_connect_error`
/// （gw3000.log 实证 316 次）与 `explore::truncate_body`。全部收口到这里。
/// 字节数 ≤ max_bytes 时原样返回；截断点回退到最近字符边界。
pub fn truncate_at_boundary(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut cut = max_bytes;
    while !s.is_char_boundary(cut) {
        cut -= 1;
    }
    let mut out = s[..cut].to_string();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_ascii() {
        let s = "Hello SAP";
        let uc = str_to_sap_uc(s);
        // 应以 0 结尾
        assert_eq!(*uc.last().unwrap(), 0);
        // 往返回来
        let back = unsafe { sap_uc_to_string(uc.as_ptr(), uc.len()) };
        assert_eq!(back, s);
    }

    #[test]
    fn roundtrip_unicode() {
        // 中文、emoji：验证 UTF-8↔UTF-16 桥接不损坏
        let s = "你好 RFC 🚀";
        let uc = str_to_sap_uc(s);
        let back = unsafe { sap_uc_to_string(uc.as_ptr(), uc.len()) };
        assert_eq!(back, s);
    }

    #[test]
    fn null_pointer_returns_empty() {
        let s = unsafe { sap_uc_to_string(std::ptr::null(), 10) };
        assert_eq!(s, "");
    }

    #[test]
    fn respects_max_len_and_terminator() {
        // uc = ['A','B','C', 0]
        let uc = str_to_sap_uc("ABC");
        // max_len=2 应只读前两个字符
        let s = unsafe { sap_uc_to_string(uc.as_ptr(), 2) };
        assert_eq!(s, "AB");
        // max_len 大于实际，遇到 0 终止符停止
        let s2 = unsafe { sap_uc_to_string(uc.as_ptr(), 100) };
        assert_eq!(s2, "ABC");
    }

    #[test]
    fn str_to_sap_uc_appends_nul() {
        let uc = str_to_sap_uc("X");
        assert_eq!(uc, vec![b'X' as u16, 0]);
    }

    #[test]
    fn empty_string_produces_just_nul() {
        // 空字符串 → 只有终止符 [0]
        let uc = str_to_sap_uc("");
        assert_eq!(uc, vec![0u16]);
        // 往返应仍是空
        let back = unsafe { sap_uc_to_string(uc.as_ptr(), uc.len()) };
        assert_eq!(back, "");
    }

    #[test]
    fn max_len_zero_reads_nothing() {
        // max_len=0 时，循环体不执行，返回空字符串（不 panic）
        let uc = str_to_sap_uc("ABC");
        let s = unsafe { sap_uc_to_string(uc.as_ptr(), 0) };
        assert_eq!(s, "");
    }
    #[test]
    fn truncate_at_boundary_multibyte_safe() {
        // 中文 3 字节/字：字节 300 落在字符中间 → 回退到边界再截
        let s = format!("连接失败：{}", "错".repeat(200)); // 15 + 600 字节
        let t = truncate_at_boundary(&s, 300);
        assert!(t.len() <= 303, "≤300 字节 + 3 字节省略号: {}", t.len());
        assert!(t.ends_with('…'));
        assert!(t.starts_with("连接失败"));
        assert!(s.starts_with(t.trim_end_matches('…')), "截断应是原串前缀");
        // 短串原样返回（不带省略号）
        assert_eq!(truncate_at_boundary("abc", 300), "abc");
        // 长度恰等于上限：原样返回不加省略号（两个历史调用点都是 `> 上限` 才截）
        let s3 = "你".repeat(100); // 恰 300 字节
        assert_eq!(truncate_at_boundary(&s3, 300), s3);
        // 恰好对齐但超上限：不回退、全量保留前 max_bytes 字节
        let s4 = "你".repeat(101); // 303 字节
        assert_eq!(
            truncate_at_boundary(&s4, 300),
            format!("{}…", "你".repeat(100))
        );
        // 全 ASCII 回归
        assert_eq!(truncate_at_boundary(&"x".repeat(400), 300).len(), 303); // 300 + 3 字节省略号
    }
}
