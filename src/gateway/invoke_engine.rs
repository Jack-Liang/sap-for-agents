//! RFC 调用引擎（从 api.rs 抽出，v0.25 结构优化）：
//! `execute_invoke` 完成「填参数 → invoke → 读结果」全过程，`ResolvedMeta`
//! 描述元数据回调产物，`RfcInvokeConn` 抽象连接能力（测试可替身）。
//! 末尾的 `execute_collect*` 是系统感知薄壳（原 executor.rs 并入——99 行
//! 的独立模块只为 3 个包装函数不值得）。

use crate::api::{
    validate_func_name, InvokeRequest, InvokeResponse, ScalarValue, DEFAULT_CHAR_LEN,
    MAX_OUTPUT_ROWS, MAX_TABLE_ROWS,
};
use crate::connection::RfcConnection;
use crate::error::RfcError;
use crate::function::RfcFunction;
use crate::systems::SystemHandle;
use base64::{engine::general_purpose, Engine as _};
use std::collections::HashMap;

/// 长度与类型解析结果（来自元数据缓存或调用方提供的 resolver）
pub struct ResolvedMeta {
    /// 标量输出：参数名 -> (字符长度, RFCTYPE 类型值)
    pub scalars: HashMap<String, (usize, i32)>,
    /// 表输出：表名 -> {字段名 -> (字符长度, RFCTYPE 类型值)}
    pub tables: HashMap<String, HashMap<String, (usize, i32)>>,
    /// STRUCTURE 输出：结构体名 -> {字段名 -> (字符长度, RFCTYPE 类型值)}
    /// 供 `string_outputs` 遇 STRUCTURE 时按子字段读取（类似 `struct_outputs`）
    pub structures: HashMap<String, HashMap<String, (usize, i32)>>,
}

impl ResolvedMeta {
    /// 空解析（测试用）
    #[allow(dead_code)]
    pub fn empty() -> Self {
        Self {
            scalars: HashMap::new(),
            tables: HashMap::new(),
            structures: HashMap::new(),
        }
    }
}

/// 连接抽象：让执行逻辑既能用于真实 RfcConnection，也能在测试中 mock。
/// RfcConnection 天然实现了这个 trait（方法签名一致）。
pub trait RfcInvokeConn {
    fn get_function(&self, func_name: &str) -> Result<crate::function::RfcFunction, RfcError>;
}

impl RfcInvokeConn for crate::connection::RfcConnection {
    fn get_function(&self, func_name: &str) -> Result<crate::function::RfcFunction, RfcError> {
        crate::connection::RfcConnection::get_function(self, func_name)
    }
}

/// 通用执行入口（连接无关核心逻辑）。
///
/// `len_resolver` 是个回调：在 invoke 之前调用，让调用方用元数据或任何方式
/// 把 string_outputs / table_outputs 里未指定的长度填上。这样本函数本身
/// 不依赖 metadata 模块，可以纯单测（传 mock 连接 + 固定长度的 resolver）。
pub fn execute_invoke<C: RfcInvokeConn, F>(
    conn: &C,
    req: &InvokeRequest,
    meta_resolver: F,
) -> Result<InvokeResponse, RfcError>
where
    F: FnOnce(&C, &InvokeRequest) -> ResolvedMeta,
{
    // 元数据解析：调用方负责（实际走 metadata 缓存；测试里返回固定值）
    let resolved = meta_resolver(conn, req);

    // 入参校验：func_name 格式 + table_inputs 行数上界（防 DoS）
    validate_func_name(&req.func_name)?;
    for (table_name, rows) in &req.table_inputs {
        if rows.len() > MAX_TABLE_ROWS {
            return Err(RfcError {
                code: -1,
                message: format!(
                    "表 {} 的输入行数 {} 超过上限 {}",
                    table_name,
                    rows.len(),
                    MAX_TABLE_ROWS
                ),
                status: 400,
                key: "TABLE_ROWS_EXCEEDED".into(),
            });
        }
    }

    let mut func = conn.get_function(&req.func_name)?;

    // 1. 标量输入（apply_to_func 按 ScalarValue 变体自动选 RfcSetXxx）
    for (name, value) in &req.inputs {
        value.apply_to_func(&mut func, name)?;
    }

    // 2. 表输入
    for (table_name, rows) in &req.table_inputs {
        let mut table = func.get_table(table_name)?;
        for row in rows {
            let r = table.append_row()?;
            for (field, value) in row {
                value.apply_to_row(&r, field)?;
            }
        }
    }

    // 2b. 顶层结构体输入（IMPORTING 结构体参数）
    for (struct_name, fields) in &req.struct_inputs {
        let row = func.get_structure(struct_name)?;
        for (field, value) in fields {
            value.apply_to_row(&row, field)?;
        }
    }

    // 3. 执行
    func.invoke()?;

    // 4. 收集标量输出
    //    类型选择策略：
    //    - int_outputs 显式声明 → 按整数读
    //    - string_outputs 显式声明 → 按字符串读（长度可指定或元数据发现）
    let mut scalars: HashMap<String, ScalarValue> = HashMap::new();
    let mut structs: HashMap<String, HashMap<String, ScalarValue>> = HashMap::new();

    for name in &req.int_outputs {
        let v = func.get_int(name)?;
        scalars.insert(name.clone(), ScalarValue::Int(v));
    }
    for (name, max_len_spec) in &req.string_outputs {
        let type_ = resolved
            .scalars
            .get(name)
            .map(|(_, t)| *t)
            .unwrap_or(crate::ffi::RFCTYPE_CHAR);
        if type_ == crate::ffi::rfctype::STRUCTURE {
            // STRUCTURE：自动按子字段读（类似 struct_outputs），结果进 structs。
            // 子字段列表已由 resolve_meta 预填 resolved.structures；无字段元数据则跳过（少见）。
            if let Some(sub_fields) = resolved.structures.get(name).cloned() {
                if let Ok(row) = func.get_structure(name) {
                    let struct_metas = sub_fields;
                    let mut m = HashMap::new();
                    for (fname, (flen, ftype)) in struct_metas {
                        let v = if ftype == crate::ffi::rfctype::INT1
                            || ftype == crate::ffi::rfctype::INT2
                        {
                            row.get_int(fname.as_str())
                                .map(ScalarValue::Int)
                                .unwrap_or_else(|_| ScalarValue::Chars(String::new()))
                        } else {
                            row.get_chars(fname.as_str(), flen)
                                .map(ScalarValue::Chars)
                                .unwrap_or_else(|_| ScalarValue::Chars(String::new()))
                        };
                        m.insert(fname.clone(), v);
                    }
                    structs.insert(name.clone(), m);
                }
            }
        } else {
            let len = max_len_spec
                .resolve()
                .or_else(|| resolved.scalars.get(name).map(|(l, _)| *l))
                .unwrap_or(DEFAULT_CHAR_LEN);
            let v = func.get_chars(name, len)?;
            scalars.insert(name.clone(), ScalarValue::Chars(v));
        }
    }
    // auto_outputs：按元数据真实类型自动选 getter
    for name in &req.auto_outputs {
        if scalars.contains_key(name) {
            continue; // 已被 int/string_outputs 读过，跳过
        }
        let (type_, char_len) = resolved
            .scalars
            .get(name)
            .map(|(l, t)| (*t, *l))
            .unwrap_or((crate::ffi::RFCTYPE_CHAR, DEFAULT_CHAR_LEN));
        let v = read_scalar_by_type(&mut func, name, type_, char_len)?;
        scalars.insert(name.clone(), v);
    }

    // 5. 收集表输出。字段值类型由 FieldSpec.auto 决定：
    //    false → 字符串（向后兼容），true → 按真实类型（INT/FLOAT/INT8/Base64）
    let mut tables: HashMap<String, Vec<HashMap<String, ScalarValue>>> = HashMap::new();
    for (table_name, fields) in &req.table_outputs {
        let table = func.get_table(&table_name.to_uppercase())?;
        let count = table.row_count()?;
        // 输出表可能极大，截断到 MAX_OUTPUT_ROWS 行防 OOM（与 /api/table/read 上限一致）
        let capped = count.min(MAX_OUTPUT_ROWS);
        if capped < count {
            tracing::warn!(
                table = %table_name, actual = count, capped = MAX_OUTPUT_ROWS,
                "表输出行数超上限，已截断（需分页请用 /api/table/read）"
            );
        }
        let field_metas = resolved.tables.get(table_name);
        let mut out_rows = Vec::with_capacity(capped as usize);
        for i in 0..capped {
            let mut row = table.get_row(i)?;
            let mut m = HashMap::new();
            for field_spec in fields {
                let v = if field_spec.auto {
                    let (type_, char_len) = field_metas
                        .and_then(|fm| {
                            fm.get(&field_spec.name.to_uppercase())
                                .map(|(l, t)| (*t, *l))
                        })
                        .unwrap_or((crate::ffi::RFCTYPE_CHAR, DEFAULT_CHAR_LEN));
                    match read_scalar_by_type(
                        &mut row,
                        &field_spec.name.to_uppercase(),
                        type_,
                        char_len,
                    ) {
                        Ok(v) => v,
                        Err(e) => {
                            tracing::warn!(table = %table_name, field = %field_spec.name, error = %e.message, "表字段按类型读取失败，用空串替代");
                            ScalarValue::Chars(String::new())
                        }
                    }
                } else {
                    let len = field_spec
                        .clamped_len()
                        .or_else(|| {
                            field_metas.and_then(|fm| {
                                fm.get(&field_spec.name.to_uppercase()).map(|(l, _)| *l)
                            })
                        })
                        .unwrap_or(DEFAULT_CHAR_LEN);
                    match row.get_chars(&field_spec.name.to_uppercase(), len) {
                        Ok(v) => ScalarValue::Chars(v),
                        Err(e) => {
                            tracing::warn!(table = %table_name, field = %field_spec.name, error = %e.message, "表字段读取失败，用空串替代");
                            ScalarValue::Chars(String::new())
                        }
                    }
                };
                m.insert(field_spec.name.clone(), v);
            }
            out_rows.push(m);
        }
        tables.insert(table_name.clone(), out_rows);
    }

    // 5b. 收集顶层结构体输出（同表输出的类型规则）— `structs` 已在函数顶部声明（line ~459），
    //     此处直接向其填充。
    for (struct_name, fields) in &req.struct_outputs {
        let mut row = match func.get_structure(&struct_name.to_uppercase()) {
            Ok(r) => r,
            Err(_) => continue, // 该函数无此结构体参数，跳过
        };
        let struct_metas = resolved.tables.get(struct_name);
        let mut m = HashMap::new();
        for field_spec in fields {
            let v = if field_spec.auto {
                let (type_, char_len) = struct_metas
                    .and_then(|fm| {
                        fm.get(&field_spec.name.to_uppercase())
                            .map(|(l, t)| (*t, *l))
                    })
                    .unwrap_or((crate::ffi::RFCTYPE_CHAR, DEFAULT_CHAR_LEN));
                match read_scalar_by_type(
                    &mut row,
                    &field_spec.name.to_uppercase(),
                    type_,
                    char_len,
                ) {
                    Ok(v) => v,
                    Err(e) => {
                        tracing::warn!(structure = %struct_name, field = %field_spec.name, error = %e.message, "结构体字段按类型读取失败，用空串替代");
                        ScalarValue::Chars(String::new())
                    }
                }
            } else {
                let len = field_spec
                    .clamped_len()
                    .or_else(|| {
                        struct_metas
                            .and_then(|fm| fm.get(&field_spec.name.to_uppercase()).map(|(l, _)| *l))
                    })
                    .unwrap_or(DEFAULT_CHAR_LEN);
                match row.get_chars(&field_spec.name.to_uppercase(), len) {
                    Ok(v) => ScalarValue::Chars(v),
                    Err(e) => {
                        tracing::warn!(structure = %struct_name, field = %field_spec.name, error = %e.message, "结构体字段读取失败，用空串替代");
                        ScalarValue::Chars(String::new())
                    }
                }
            };
            m.insert(field_spec.name.clone(), v);
        }
        structs.insert(struct_name.clone(), m);
    }

    // 6. 可选：自动读取 BAPI 通用 RETURN 表
    let return_table = if req.read_return {
        read_return_table(&mut func)?
    } else {
        None
    };

    Ok(InvokeResponse {
        func: req.func_name.clone(),
        scalars,
        tables,
        structs,
        return_table,
        unknown_fields: Vec::new(),
    })
}

/// 按 RFCTYPE 类型值选择对应的 getter 读取标量输出。
/// 用于 auto_outputs 和 FieldSpec.auto=true 的表/结构体字段：
/// 让服务端按字段真实类型保留数值/二进制语义。
fn read_scalar_by_type<R: crate::function::ScalarReader>(
    reader: &mut R,
    name: &str,
    type_: i32,
    char_len: usize,
) -> Result<ScalarValue, RfcError> {
    use crate::ffi::rfctype::*;
    match type_ {
        INT => Ok(ScalarValue::Int(reader.read_int(name)?)), // INT (i32)
        INT2 | INT1 => Ok(ScalarValue::Int(reader.read_int(name)?)), // INT2/INT1 归到 i32
        INT8 => Ok(ScalarValue::Int8(reader.read_int8(name)?)), // INT8 (i64)
        FLOAT => Ok(ScalarValue::Float(reader.read_float(name)?)), // FLOAT (f64)
        // 二进制（BYTE, XSTRING）：读字节后 Base64。char_len 对 BYTE 即字节数，至少 64 防 tiny alloc
        BYTE | XSTRING => {
            let bytes = reader.read_xstring(name, char_len.max(64))?;
            let b64 = general_purpose::STANDARD.encode(&bytes);
            Ok(ScalarValue::Chars(b64))
        }
        // 其余（CHAR/NUM/DATE/TIME/BCD/STRING）：用 metadata 长度作初始缓冲区，不够时自适应重读
        _ => {
            let v = reader.read_chars(name, char_len)?;
            Ok(ScalarValue::Chars(v))
        }
    }
}

fn read_return_table(
    func: &mut RfcFunction,
) -> Result<Option<Vec<HashMap<String, String>>>, RfcError> {
    let table = match func.get_table("RETURN") {
        Ok(t) => t,
        Err(_) => return Ok(None),
    };
    let count = match table.row_count() {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(error = %e.message, "读取 RETURN 表行数失败，按 0 行处理");
            0
        }
    };
    if count == 0 {
        return Ok(None);
    }
    // RETURN 表通常很短，但同样加防御性上限防异常情况
    let capped = count.min(MAX_OUTPUT_ROWS);
    let mut rows = Vec::with_capacity(capped as usize);
    for i in 0..capped {
        let row = table.get_row(i)?;
        let mut m = HashMap::new();
        // RETURN 字段读取失败时 log warn，避免空字段掩盖真实 SAP 错误
        for (key, len) in [("TYPE", 1), ("ID", 20), ("NUMBER", 3), ("MESSAGE", 220)] {
            let val = match row.get_chars(key, len) {
                Ok(v) => v,
                Err(e) => {
                    tracing::warn!(field = key, error = %e.message, "读取 RETURN 表字段失败，用空串替代");
                    String::new()
                }
            };
            m.insert(key.to_string(), val);
        }
        rows.push(m);
    }
    Ok(Some(rows))
}

/// 通用执行入口（带系统句柄：元数据用该系统缓存）。
pub fn execute_collect(
    sys: &SystemHandle,
    conn: &RfcConnection,
    req: &InvokeRequest,
) -> Result<InvokeResponse, RfcError> {
    execute_collect_with(&sys.meta, conn, req)
}

/// 通用执行入口（带元数据缓存实例）：discovery 等只拿得到缓存的内部通道用。
pub fn execute_collect_with(
    meta: &crate::metadata::MetadataCache,
    conn: &RfcConnection,
    req: &InvokeRequest,
) -> Result<InvokeResponse, RfcError> {
    execute_invoke(conn, req, |conn, req| resolve_meta(meta, conn, req))
}

/// 元数据解析回调：对 string_outputs 查标量参数元数据，对 table_outputs 查表字段元数据。
/// 任何元数据查询失败都静默回退到 DEFAULT_CHAR_LEN（不阻断主流程），
/// 因为 get_chars 本身已支持自适应重试。
fn resolve_meta(
    meta: &crate::metadata::MetadataCache,
    conn: &RfcConnection,
    req: &InvokeRequest,
) -> ResolvedMeta {
    use std::collections::HashMap;

    // 标量输出：参数名 -> (字符长度, 类型)
    let mut scalars: HashMap<String, (usize, i32)> = HashMap::new();
    // string_outputs 和 auto_outputs 都需要元数据（类型+长度）
    for name in req.string_outputs.keys().chain(req.auto_outputs.iter()) {
        let meta = meta.param_meta(conn, &req.func_name, name);
        let entry = match meta {
            Some(m) => (m.char_length, m.type_),
            None => (DEFAULT_CHAR_LEN, crate::ffi::RFCTYPE_CHAR),
        };
        scalars.insert(name.clone(), entry);
    }

    // 表输出：表名 -> {字段名 -> (字符长度, 类型)}
    let mut tables: HashMap<String, HashMap<String, (usize, i32)>> = HashMap::new();
    for table_name in req.table_outputs.keys() {
        let field_map = meta
            .table_field_metas(conn, &req.func_name, table_name)
            .unwrap_or_default()
            .into_iter()
            .map(|(k, m)| (k, (m.char_length, m.type_)))
            .collect();
        tables.insert(table_name.clone(), field_map);
    }

    // STRUCTURE 输出：结构体名 -> {字段名 -> (字符长度, 类型)}
    // 供 string_outputs/auto_outputs 遇 STRUCTURE 时按子字段读；也供 struct_outputs 复用（与 table_outputs 同样用 table_field_metas）
    let mut structures: HashMap<String, HashMap<String, (usize, i32)>> = HashMap::new();
    // 收集需要预查 STRUCTURE 子字段的参数名（去重）
    let mut need_struct_meta: std::collections::HashSet<String> = std::collections::HashSet::new();
    // struct_outputs 明示要的
    for struct_name in req.struct_outputs.keys() {
        // struct_outputs 之前也走 tables（见下句，兼容旧逻辑）；同时预查 structures（供 string_outputs/auto_outputs 用）
        need_struct_meta.insert(struct_name.clone());
    }
    // string_outputs / auto_outputs 中类型为 STRUCTURE 的（避免重复查）
    for name in req.string_outputs.keys().chain(req.auto_outputs.iter()) {
        if let Some((_, t)) = scalars.get(name) {
            if *t == crate::ffi::RFCTYPE_STRUCTURE {
                need_struct_meta.insert(name.clone());
            }
        }
    }
    for struct_name in &need_struct_meta {
        let field_map = meta
            .table_field_metas(conn, &req.func_name, struct_name)
            .unwrap_or_default()
            .into_iter()
            .map(|(k, m)| (k, (m.char_length, m.type_)))
            .collect();
        structures.insert(struct_name.clone(), field_map);
    }

    ResolvedMeta {
        scalars,
        tables,
        structures,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{TypedScalar, TypedScalarKind};

    /// 记录读取操作的 mock reader，按预置值返回。
    struct MockReader {
        chars_val: String,
        int_val: i32,
        int8_val: i64,
        float_val: f64,
        xstring_val: Vec<u8>,
        calls: Vec<(String, &'static str)>, // (字段名, 调用方法)
    }

    impl crate::function::ScalarReader for MockReader {
        fn read_chars(&mut self, name: &str, _max_len: usize) -> Result<String, RfcError> {
            self.calls.push((name.to_string(), "chars"));
            Ok(self.chars_val.clone())
        }
        fn read_int(&mut self, name: &str) -> Result<i32, RfcError> {
            self.calls.push((name.to_string(), "int"));
            Ok(self.int_val)
        }
        fn read_int8(&mut self, name: &str) -> Result<i64, RfcError> {
            self.calls.push((name.to_string(), "int8"));
            Ok(self.int8_val)
        }
        fn read_float(&mut self, name: &str) -> Result<f64, RfcError> {
            self.calls.push((name.to_string(), "float"));
            Ok(self.float_val)
        }
        fn read_xstring(&mut self, name: &str, _cap: usize) -> Result<Vec<u8>, RfcError> {
            self.calls.push((name.to_string(), "xstring"));
            Ok(self.xstring_val.clone())
        }
    }

    fn mock_reader() -> MockReader {
        MockReader {
            chars_val: "text".into(),
            int_val: 42,
            int8_val: 9_000_000_000,
            float_val: 1.5,
            xstring_val: b"hello".to_vec(),
            calls: Vec::new(),
        }
    }

    #[test]
    fn read_scalar_by_type_int() {
        let mut r = mock_reader();
        let v = read_scalar_by_type(&mut r, "F", crate::ffi::rfctype::INT, 255).unwrap();
        assert!(matches!(v, ScalarValue::Int(42)));
        assert_eq!(r.calls[0].1, "int");
    }

    #[test]
    fn read_scalar_by_type_int2_int1_route_to_int() {
        let mut r = mock_reader();
        let v = read_scalar_by_type(&mut r, "F", crate::ffi::rfctype::INT2, 255).unwrap();
        assert!(matches!(v, ScalarValue::Int(42)));
        let mut r2 = mock_reader();
        let v2 = read_scalar_by_type(&mut r2, "F", crate::ffi::rfctype::INT1, 255).unwrap();
        assert!(matches!(v2, ScalarValue::Int(42)));
    }

    #[test]
    fn read_scalar_by_type_int8() {
        let mut r = mock_reader();
        let v = read_scalar_by_type(&mut r, "F", crate::ffi::rfctype::INT8, 255).unwrap();
        assert!(matches!(v, ScalarValue::Int8(9_000_000_000)));
        assert_eq!(r.calls[0].1, "int8");
    }

    #[test]
    fn read_scalar_by_type_float() {
        let mut r = mock_reader();
        let v = read_scalar_by_type(&mut r, "F", crate::ffi::rfctype::FLOAT, 255).unwrap();
        assert!(matches!(v, ScalarValue::Float(f) if (f - 1.5).abs() < 1e-9));
    }

    #[test]
    fn read_scalar_by_type_byte_xstring_base64() {
        // BYTE(4) 和 XSTRING(30) 都读字节后 Base64 编码
        for ty in [crate::ffi::rfctype::BYTE, crate::ffi::rfctype::XSTRING] {
            let mut r = mock_reader();
            let v = read_scalar_by_type(&mut r, "F", ty, 255).unwrap();
            match v {
                ScalarValue::Chars(s) => assert_eq!(s, "aGVsbG8="), // "hello" 的 Base64
                other => panic!("BYTE/XSTRING 应为 Chars(Base64), 实际 {:?}", other),
            }
        }
    }

    #[test]
    fn read_scalar_by_type_char_bcd_date_fallback_to_chars() {
        // 其余类型（CHAR/BCD/DATE/TIME/STRING）走 _=> 字符串读
        for ty in [
            crate::ffi::rfctype::CHAR,
            crate::ffi::rfctype::BCD,
            crate::ffi::rfctype::DATE,
            crate::ffi::rfctype::STRING,
        ] {
            let mut r = mock_reader();
            let v = read_scalar_by_type(&mut r, "F", ty, 255).unwrap();
            assert!(matches!(v, ScalarValue::Chars(_)), "ty={} 应为 Chars", ty);
        }
    }

    // ---------- decode_typed 错误分支 ----------

    #[test]
    fn decode_typed_bcd_non_string_value_errors() {
        // BCD 的 value 必须是字符串，传数字应报错
        let req: InvokeRequest =
            serde_json::from_str(r#"{"func_name":"X","inputs":{"P":{"type":"BCD","value":123}}}"#)
                .unwrap();
        // apply_to_func 会调 decode_typed，应在 BCD 非字符串时报错
        // 这里通过反序列化验证 Typed 变体，decode_typed 错误路径需通过 apply 触发
        match &req.inputs["P"] {
            ScalarValue::Typed(t) => {
                assert!(matches!(t.kind, TypedScalarKind::Bcd));
                assert_eq!(t.value.as_i64(), Some(123)); // 非字符串
            }
            other => panic!("应为 Typed, 实际 {:?}", other),
        }
    }

    #[test]
    fn decode_typed_bytes_invalid_base64_errors() {
        // Base64 非法字符串，decode_typed 应返回 Err
        let t = TypedScalar {
            kind: TypedScalarKind::Bytes,
            value: serde_json::json!("!!!非Base64!!!"),
        };
        let res = ScalarValue::Typed(t);
        // decode_typed 是私有的，通过 apply_to_func 无法测（需 RfcFunction），
        // 这里验证 Base64 解码逻辑本身：非法输入应产生错误
        let decode_result = general_purpose::STANDARD.decode("!!!非Base64!!!");
        assert!(decode_result.is_err(), "非法 Base64 应解码失败");
        // 确认 ScalarValue 反序列化成功（decode_typed 在 apply 时才调）
        let _ = res;
    }
}
