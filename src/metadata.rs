//! 函数与 DDIC 类型元数据缓存：首次查询时拉取描述，后续复用。
//!
//! 目的：
//! 1. 让 REST 调用方不必手填 string_outputs 的 max_len——服务端用 SAP 真实字段长度填充。
//! 2. 输出读取时按字段真实类型（INT/FLOAT/BCD/CHAR...）自动选择对应 RfcGetXxx，
//!    保留数值/二进制语义。
//! 3. 面向 AI 的元数据端点复用本缓存的函数接口/DDIC 字段查询。
//!
//! 缓存设计：只存 Rust 化的纯数据（不含 SAP 句柄），保证可跨线程共享。
//! 表/结构体参数的字段信息在拉取时一次性递归解析好。
//!
//! v0.16 起缓存**按系统实例化**（挂在 [`crate::systems::SystemHandle`] 上）：
//! 不同系统的同名函数/类型签名的元数据互不相同，进程级共享会互相污染
//! （跨系统对象对比场景恰好高频踩中）。键仍是函数名/类型名，隔离靠实例。

use crate::connection::{get_field_infos, RfcConnection};
use crate::error::RfcError;
use crate::ffi::{RFCTYPE_STRUCTURE, RFCTYPE_TABLE};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Mutex, RwLock};

/// 嵌套结构体递归深度上限，防止 ABAP 深层自引用导致栈溢出。
const MAX_RECURSION_DEPTH: usize = 5;

/// 单个字段的元数据（精简版，用于执行期类型派发）
#[derive(Debug, Clone, Copy)]
pub struct FieldMeta {
    /// 字符长度（ucLength/2，对 CHAR/NUM/DATE/TIME 有意义）
    pub char_length: usize,
    /// RFCTYPE_* 常量值（见 ffi.rs）
    pub type_: i32,
}

/// DDIC 类型单个字段的元数据（完整版，含描述，面向 AI 端点）
#[derive(Debug, Clone)]
pub struct TypeFieldMeta {
    pub name: String,
    /// RFCTYPE_* 常量值
    pub type_: i32,
    /// 字符长度
    pub char_length: usize,
    /// 小数位（BCD/FLOAT）
    pub decimals: u32,
    /// 参数/字段描述文本（parameterText，可能为空）
    pub description: String,
    /// 若为结构体/表，递归解析的子字段（None 表示标量或达深度上限）
    pub sub_fields: Option<Vec<TypeFieldMeta>>,
}

/// 单个函数的元数据（纯数据，无裸指针，可跨线程共享）
#[derive(Debug, Clone, Default)]
pub struct FuncMetadata {
    /// 标量参数：参数名 -> 字段元数据
    pub scalars: HashMap<String, FieldMeta>,
    /// 表参数：表名 -> {字段名 -> 字段元数据}
    pub tables: HashMap<String, HashMap<String, FieldMeta>>,
}

/// 单系统的元数据缓存（函数接口 + DDIC 类型字段）。
///
/// 并发模型：读走 `RwLock` 读锁（快路径），未命中拉取后再拿写锁回填。
/// 锁毒化按错误上抛（与旧全局缓存版一致）。
pub struct MetadataCache {
    /// 函数元数据：函数名 -> 元数据
    func: RwLock<HashMap<String, FuncMetadata>>,
    /// DDIC 类型字段缓存：类型名 -> 字段列表
    types: RwLock<HashMap<String, Vec<TypeFieldMeta>>>,
    /// FII 实时接口读的短 TTL 缓存：函数名 -> (记录时刻, 参数视图)。
    /// v0.15 语义是"每次调用实时读"——但交付端口（`/api/invokes/**`）每请求
    /// 都多一次 SAP 全往返，突发流量下是纯放大。TTL 吸收突发：经本网关的
    /// 签名写入走 [`Self::invalidate_function`] 即时失效（语义不变）；
    /// SE37 外部改动最多延迟一个 TTL——本就有 `409 SIGNATURE_STALE` 守卫 +
    /// `POST /api/admin/reload`（clear_all 一并清这里）兜底，实际风险可控。
    fii: Mutex<HashMap<String, (std::time::Instant, Vec<crate::api::FunctionParam>)>>,
    /// `RFC_READ_TABLE` 是否支持 `USE_ET_DATA_4_RETURN`/`ET_DATA`（0=未知, 1=支持, 2=不支持）。
    /// 按系统缓存，避免 Basis 752 等老系统每次 `read_table` 都先打一次失败再回退。
    et_data_support: AtomicU8,
}

impl Default for MetadataCache {
    fn default() -> Self {
        Self::new()
    }
}

/// [`MetadataCache::clear_all`] 的返回：被清掉的条目名清单（供 reload 层
/// 继续清除 SDK 进程级描述符缓存里的同名条目）。
#[derive(Debug, Default)]
pub struct ClearedMetadata {
    /// 被清掉的函数元数据条目名
    pub func_names: Vec<String>,
    /// 被清掉的 DDIC 类型字段缓存条目名
    pub type_names: Vec<String>,
}

fn poisoned(which: &str, e: impl std::fmt::Display) -> RfcError {
    RfcError {
        code: -1,
        message: format!("元数据缓存锁被毒化（{}）: {}", which, e),
        key: String::new(),
        ..Default::default()
    }
}

/// 元数据缓存基数上限（函数/类型各一份预算）。远大于真实系统的 RFC 函数
/// 量（标准系统全量也就几千），正常部署永远触不到；触线即全量清空重建
/// （元数据未命中可随时重拉，代价是一次 miss 波）。防长跑进程无上限增长
/// （审计 2026-11-05 P2：原实现是裸 HashMap，多系统部署按 SYSID 翻倍）。
const META_CACHE_MAX: usize = 2048;

/// 写入前的基数熔断：达到上限先清空。顺序淘汰需要额外的访问序结构，
/// 而这里的正确目标是「有界」而非「保留最热」——全清是最简单可靠的界。
fn evict_if_full<V>(map: &mut HashMap<String, V>, which: &str) {
    if map.len() >= META_CACHE_MAX {
        tracing::debug!(
            which,
            cap = META_CACHE_MAX,
            "元数据缓存触顶，全量清空重建（未命中的条目下次自动重拉）"
        );
        map.clear();
    }
}

impl MetadataCache {
    /// 空缓存（每系统一份，随 [`crate::systems::SystemHandle`] 创建）。
    pub fn new() -> Self {
        Self {
            func: RwLock::new(HashMap::new()),
            types: RwLock::new(HashMap::new()),
            fii: Mutex::new(HashMap::new()),
            et_data_support: AtomicU8::new(0),
        }
    }

    /// FII 契约 TTL（见 [`Self::fii`] 字段文档）。秒级即可：吸收同一函数的
    /// 突发调用，又不让 SE37 改动的可见性退化到不可接受。
    const FII_TTL: std::time::Duration = std::time::Duration::from_secs(15);

    /// 取 FII 契约缓存（[`Self::FII_TTL`] 内命中）。
    pub fn fii_params(&self, func_name: &str) -> Option<Vec<crate::api::FunctionParam>> {
        let map = self.fii.lock().ok()?;
        let (at, params) = map.get(&func_name.to_uppercase())?;
        (at.elapsed() <= Self::FII_TTL).then(|| params.clone())
    }

    /// 回填 FII 契约缓存（调用方从 SAP 实时读之后顺手写入）。
    pub fn fill_fii(&self, func_name: &str, params: Vec<crate::api::FunctionParam>) {
        if let Ok(mut map) = self.fii.lock() {
            evict_if_full(&mut map, "FII 契约");
            map.insert(
                func_name.to_uppercase(),
                (std::time::Instant::now(), params),
            );
        }
    }

    /// 查询缓存的 `RFC_READ_TABLE` ET_DATA 能力：`None` = 尚未探测。
    pub fn et_data_support(&self) -> Option<bool> {
        match self.et_data_support.load(Ordering::Relaxed) {
            1 => Some(true),
            2 => Some(false),
            _ => None,
        }
    }

    /// 记录当前系统 `RFC_READ_TABLE` 是否支持 `ET_DATA`。
    pub fn set_et_data_support(&self, supported: bool) {
        self.et_data_support
            .store(if supported { 1 } else { 2 }, Ordering::Relaxed);
    }

    /// 写钩子调用：函数对象写入/删除成功后清除其元数据缓存，
    /// 让下一次接口自省/auto_outputs 拿到新签名（否则读到的是写入前的快照）。
    /// 返回是否确有条目被清除（供日志判断）。
    pub fn invalidate_function(&self, func_name: &str) -> bool {
        let upper = func_name.to_uppercase();
        // FII 契约缓存同步失效（签名变了，TTL 内的旧契约不能再回给消费者）
        if let Ok(mut fii) = self.fii.lock() {
            fii.remove(&upper);
        }
        match self.func.write() {
            Ok(mut map) => map.remove(&upper).is_some(),
            Err(_) => false,
        }
    }

    /// 写钩子调用：DDIC 表/结构（tabl/stru）写入或删除成功后清除其字段缓存，
    /// 让下一次 `/api/ddic/type/{name}` 及结构/表参数的字段展开拿到新定义。
    /// 返回是否确有条目被清除（供日志判断）。
    pub fn invalidate_type(&self, type_name: &str) -> bool {
        match self.types.write() {
            Ok(mut map) => map.remove(&type_name.to_uppercase()).is_some(),
            Err(_) => false,
        }
    }

    /// 全量清空缓存（`POST /api/admin/reload` 调用）。返回 (函数条数, 类型条数)。
    ///
    /// 场景：SAP 端改了某 RFC 的参数（增删改）后，网关既有的函数元数据与
    /// 描述符全部过期。清空后下一次调用会重新向 SAP 拉取签名。
    /// 返回被清掉的函数/类型名清单——调用方（`SystemHandle::reload`）据此把
    /// **SDK 进程级描述符缓存**里的对应条目一并移除（`RfcRemoveFunctionDesc`
    /// 按 SYSID 分区，换连接刷不掉，必须点名）。
    pub fn clear_all(&self) -> ClearedMetadata {
        let func_names = match self.func.write() {
            Ok(mut map) => map.drain().map(|(k, _)| k).collect(),
            Err(_) => Vec::new(),
        };
        let type_names = match self.types.write() {
            Ok(mut map) => map.drain().map(|(k, _)| k).collect(),
            Err(_) => Vec::new(),
        };
        // FII 契约缓存一并清（reload 后全部重新实时读；其键空间是 func 的
        // 子集——只有被 invoke 过的函数才有条目，不改变 SDK 点名清单）
        if let Ok(mut fii) = self.fii.lock() {
            fii.clear();
        }
        self.et_data_support.store(0, Ordering::Relaxed);
        ClearedMetadata {
            func_names,
            type_names,
        }
    }

    /// 获取某函数的元数据。命中缓存直接返回；未命中则从 SAP 拉取并缓存。
    pub fn get_metadata(
        &self,
        conn: &RfcConnection,
        func_name: &str,
    ) -> Result<FuncMetadata, RfcError> {
        // 先查缓存（快路径，读锁）
        {
            let map = self.func.read().map_err(|e| poisoned("函数", e))?;
            if let Some(meta) = map.get(func_name) {
                return Ok(meta.clone());
            }
        }

        // 未命中：从 SAP 拉取
        let meta = fetch_metadata(conn, func_name)?;
        let mut map = self.func.write().map_err(|e| poisoned("函数", e))?;
        evict_if_full(&mut map, "函数");
        map.insert(func_name.to_string(), meta.clone());
        tracing::debug!(
            func = func_name,
            scalars = meta.scalars.len(),
            tables = meta.tables.len(),
            "元数据已缓存"
        );
        Ok(meta)
    }

    /// 查询某标量参数的元数据。
    pub fn param_meta(
        &self,
        conn: &RfcConnection,
        func_name: &str,
        param_name: &str,
    ) -> Option<FieldMeta> {
        let meta = self.get_metadata(conn, func_name).ok()?;
        meta.scalars.get(&param_name.to_uppercase()).copied()
    }

    /// 查询某表参数的字段元数据映射（field_name -> FieldMeta）。
    pub fn table_field_metas(
        &self,
        conn: &RfcConnection,
        func_name: &str,
        table_param: &str,
    ) -> Option<HashMap<String, FieldMeta>> {
        let meta = self.get_metadata(conn, func_name).ok()?;
        meta.tables.get(&table_param.to_uppercase()).cloned()
    }

    /// 获取某 DDIC 类型（结构/表，如 MARA、BAPIRETURN）的字段元数据。
    /// 命中缓存直接返回；未命中则用 RfcGetTypeDesc 拉取并递归解析后缓存。
    /// 与函数元数据不同，这里返回完整的 TypeFieldMeta（含描述/小数位/嵌套子字段）。
    pub fn get_type_fields(
        &self,
        conn: &RfcConnection,
        type_name: &str,
    ) -> Result<Vec<TypeFieldMeta>, RfcError> {
        let upper = type_name.to_uppercase();
        // 先查缓存（快路径，读锁）
        {
            let map = self.types.read().map_err(|e| poisoned("类型", e))?;
            if let Some(fields) = map.get(&upper) {
                return Ok(fields.clone());
            }
        }

        // 未命中：用 RfcGetTypeDesc 取类型描述符，递归解析字段
        let type_handle = conn.get_type_desc(&upper)?;
        // SAFETY: type_handle 来自刚获取的有效类型描述符，连接仍有效
        let fields = unsafe { resolve_fields_recursive(type_handle, 0) }?;

        let mut map = self.types.write().map_err(|e| poisoned("类型", e))?;
        evict_if_full(&mut map, "类型");
        map.insert(upper.clone(), fields.clone());
        tracing::debug!(r#type = %upper, fields = fields.len(), "DDIC 类型字段已缓存");
        Ok(fields)
    }
}

/// 把 type_desc_handle 递归解析成 TypeFieldMeta 列表。
/// SAFETY: type_handle 必须是有效的 DDIC 类型描述符句柄。
unsafe fn resolve_fields_recursive(
    type_handle: crate::ffi::RFC_TYPE_DESC_HANDLE,
    depth: usize,
) -> Result<Vec<TypeFieldMeta>, RfcError> {
    let fields = get_field_infos(type_handle)?;
    let mut out = Vec::with_capacity(fields.len());
    for f in fields {
        // 仅 STRUCTURE/TABLE 类型且未达深度上限时递归下钻
        let sub_fields = if depth < MAX_RECURSION_DEPTH
            && (f.type_ == RFCTYPE_TABLE || f.type_ == RFCTYPE_STRUCTURE)
        {
            if let Some(sub_handle) = f.type_desc_handle {
                // SAFETY: sub_handle 来自刚解析的有效字段元数据
                match unsafe { resolve_fields_recursive(sub_handle, depth + 1) } {
                    Ok(sub) if !sub.is_empty() => Some(sub),
                    _ => None,
                }
            } else {
                None
            }
        } else {
            None
        };
        out.push(TypeFieldMeta {
            name: f.name.clone(),
            type_: f.type_,
            char_length: f.char_length,
            decimals: f.decimals,
            description: f.parameter_text.clone(),
            sub_fields,
        });
    }
    Ok(out)
}

/// 拉取并组装某函数的完整元数据（含表字段类型递归解析）。
fn fetch_metadata(conn: &RfcConnection, func_name: &str) -> Result<FuncMetadata, RfcError> {
    let param_infos = conn.get_param_infos(func_name)?;
    let mut meta = FuncMetadata::default();

    for p in &param_infos {
        let fm = FieldMeta {
            char_length: p.char_length,
            type_: p.type_,
        };
        // 表参数和结构体参数：递归读其字段元数据
        // （表和结构体的行类型都用 type_desc_handle 描述，处理方式相同）
        if p.type_ == RFCTYPE_TABLE || p.type_ == RFCTYPE_STRUCTURE {
            if let Some(type_handle) = p.type_desc_handle {
                // SAFETY: type_handle 来自刚拉取的有效元数据，连接仍有效
                let fields = unsafe { get_field_infos(type_handle) }?;
                let field_map: HashMap<String, FieldMeta> = fields
                    .iter()
                    .map(|f| {
                        (
                            f.name.to_uppercase(),
                            FieldMeta {
                                char_length: f.char_length,
                                type_: f.type_,
                            },
                        )
                    })
                    .collect();
                meta.tables.insert(p.name.to_uppercase(), field_map);
            }
        }
        meta.scalars.insert(p.name.to_uppercase(), fm);
    }

    Ok(meta)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evict_if_full_bounds_cardinality() {
        // 基数熔断：达到上限先清空再写入，长度永不越过上限
        let mut map: HashMap<String, u8> = HashMap::new();
        for i in 0..META_CACHE_MAX {
            map.insert(format!("K{i}"), 0);
        }
        evict_if_full(&mut map, "测试");
        assert!(map.is_empty(), "触顶应全量清空");
        map.insert("NEW".into(), 1);
        assert_eq!(map.len(), 1);
        // 未触顶不动原内容
        evict_if_full(&mut map, "测试");
        assert_eq!(map.len(), 1, "未触顶不应清空");
    }

    #[test]
    fn fii_cache_hits_and_invalidates() {
        fn param(name: &str) -> crate::api::FunctionParam {
            crate::api::FunctionParam {
                name: name.into(),
                type_name: "CHAR",
                direction: "IMPORT",
                length: 10,
                decimals: 0,
                optional: false,
                default: String::new(),
                description: String::new(),
                fields: None,
            }
        }
        let cache = MetadataCache::new();
        cache.fill_fii("z_a", vec![param("IV_A")]);
        // TTL 内命中；键大小写不敏感（统一大写存储）
        assert_eq!(cache.fii_params("Z_A").unwrap().len(), 1);
        // 写钩子失效：签名变更后 TTL 内的旧契约不能再回给消费者
        cache.invalidate_function("z_a");
        assert!(
            cache.fii_params("z_a").is_none(),
            "invalidate 应清 FII 条目"
        );
        // reload 全清
        cache.fill_fii("z_b", vec![param("IV_B")]);
        let _ = cache.clear_all();
        assert!(cache.fii_params("z_b").is_none(), "clear_all 应清 FII 条目");
    }

    #[test]
    fn clear_all_returns_cleared_names_for_sdk_desc_removal() {
        let cache = MetadataCache::new();
        cache
            .func
            .write()
            .unwrap()
            .insert("Z_A".into(), FuncMetadata::default());
        cache
            .func
            .write()
            .unwrap()
            .insert("Z_B".into(), FuncMetadata::default());
        cache
            .types
            .write()
            .unwrap()
            .insert("Z_T".into(), Vec::new());

        let cleared = cache.clear_all();
        let mut funcs = cleared.func_names.clone();
        funcs.sort();
        assert_eq!(
            funcs,
            vec!["Z_A", "Z_B"],
            "函数名清单供 reload 点名移除 SDK 缓存"
        );
        assert_eq!(cleared.type_names, vec!["Z_T"]);

        // 清空后再 clear 为空（不重复上报）
        let again = cache.clear_all();
        assert!(again.func_names.is_empty() && again.type_names.is_empty());
    }
}
