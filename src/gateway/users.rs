//! 命名令牌权限模型（v1.0.0 P7）——从"单把 API key"升级为
//! **多令牌 + 角色 + 系统白名单**。
//!
//! 配置（`SAP_USERS_FILE`，默认 `./sap_users.toml`，存在即加载）：
//! ```toml
//! [[tokens]]
//! name = "ci-bot"
//! token = "${SAP_CI_TOKEN}"      # 支持 ${VAR} 环境插值；明文会启动告警
//! role = "write"                 # admin | write | read
//! systems = ["a4h", "prd"]       # 可选：允许的系统名白名单
//! expires = "2027-01-01"         # 可选：过期日（yyyy-MM-dd，UTC）
//! ```
//!
//! 身份解析（auth 中间件内，优先级）：
//! 1. `SAP_API_KEY` 匹配 → **匿名 admin**（name="api-key"——完全向后兼容）
//! 2. 令牌表精确匹配（常量时间逐条比对）且未过期 → 条目身份
//! 3. 未配置任何鉴权 + 回环请求 → 匿名 admin（本地默认语义不变）
//! 4. 其余 → 401
//!
//! 角色矩阵（`authorize`）：
//! - **admin**：全部（含配置面 setup/settings/admin/users）
//! - **write**：SAP 对象面写 + 执行面 + 调试写 + repos 写；配置面拒绝
//! - **read**：GET/HEAD + `/mcp`（工具级授权是后续细化；内容级策略照常生效）
//!
//! 系统白名单：`Caller` 扩展在 `Sap` extractor 里二次校验（token 只许碰
//! `systems` 清单内的系统）。
//!
//! 管理：`GET /api/users`（token 打码）/ `POST /api/users`（文件追加+热载）/
//! `DELETE /api/users/{name}`——全部 admin 界；文件是单一事实来源。

use crate::error::RfcError;
use serde::{Deserialize, Serialize};
use std::sync::LazyLock;
use std::sync::RwLock;

// ========================================================================
// 数据形态
// ========================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenEntry {
    pub name: String,
    pub token: String,
    /// admin | write | read
    pub role: String,
    /// 可选系统白名单（空 = 不限）
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub systems: Vec<String>,
    /// 可选过期日 yyyy-MM-dd（UTC）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires: Option<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct UsersFile {
    #[serde(default, rename = "tokens")]
    entries: Vec<TokenEntry>,
}

/// 请求身份（auth 中间件解析后塞进 request extensions）。
#[derive(Debug, Clone)]
pub struct Caller {
    pub name: String,
    pub role: Role,
    pub systems: Option<Vec<String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Admin,
    Write,
    Read,
}

impl Role {
    fn parse(s: &str) -> Option<Role> {
        match s.to_ascii_lowercase().as_str() {
            "admin" => Some(Role::Admin),
            "write" => Some(Role::Write),
            "read" => Some(Role::Read),
            _ => None,
        }
    }
    pub fn as_str(&self) -> &'static str {
        match self {
            Role::Admin => "admin",
            Role::Write => "write",
            Role::Read => "read",
        }
    }
}

// ========================================================================
// 全局状态（启动加载 + 管理端点热载）
// ========================================================================

static TOKENS: LazyLock<RwLock<Vec<TokenEntry>>> = LazyLock::new(|| RwLock::new(Vec::new()));

/// 文件读改写互斥：create/delete 都是「全量解析 → 内存增删 → 全量重写」，
/// 无锁时并发调用互相丢更新（后写覆盖前写）。进程内一把锁即可（文件本身
/// 由网关独占管理）。
static USERS_FILE_LOCK: LazyLock<std::sync::Mutex<()>> =
    LazyLock::new(|| std::sync::Mutex::new(()));

/// 从磁盘读令牌文件 → 结构化条目（文件缺失 = 空表）。
fn read_entries(path: &std::path::Path) -> Result<Vec<TokenEntry>, RfcError> {
    let body = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => {
            return Err(RfcError {
                code: -1,
                status: 500,
                message: format!("令牌文件读取失败 ({}): {e}", path.display()),
                key: "USERS_FILE_UNREADABLE".into(),
            });
        }
    };
    let parsed: UsersFile = toml::from_str(&body).map_err(|e| RfcError {
        code: -1,
        status: 500,
        message: format!("令牌文件解析失败 ({}): {e}", path.display()),
        key: "USERS_FILE_CORRUPT".into(),
    })?;
    Ok(parsed.entries)
}

/// 结构化条目 → toml 文本 → 回读校验 → tmp 私有写（unix 0600）→ 原子 rename。
/// 序列化产物先解析回来再落盘：杜绝脏写（写坏了 reload 失败、令牌面静默清空）。
fn write_entries(path: &std::path::Path, entries: &[TokenEntry]) -> Result<(), RfcError> {
    let body = toml::to_string(&UsersFile {
        entries: entries.to_vec(),
    })
    .map_err(|e| RfcError {
        code: -1,
        status: 500,
        message: format!("令牌文件序列化失败: {e}"),
        key: "USERS_FILE_UNWRITABLE".into(),
    })?;
    let _: UsersFile = toml::from_str(&body).map_err(|e| RfcError {
        code: -1,
        status: 500,
        message: format!("令牌文件序列化产物自检失败（拒绝脏写）: {e}"),
        key: "USERS_FILE_UNWRITABLE".into(),
    })?;
    let tmp = path.with_extension("toml.tmp");
    crate::config::write_private_file(&tmp, &body).map_err(|e| RfcError {
        code: -1,
        status: 500,
        message: format!("令牌文件写入失败: {e}"),
        key: "USERS_FILE_UNWRITABLE".into(),
    })?;
    std::fs::rename(&tmp, path).map_err(|e| RfcError {
        code: -1,
        status: 500,
        message: format!("令牌文件替换失败: {e}"),
        key: "USERS_FILE_UNWRITABLE".into(),
    })?;
    Ok(())
}

/// 令牌文件路径。`SAP_USERS_FILE` 显式优先；未设时缺省 `./sap_users.toml`
/// ——**存在即加载**（AGENTS.md 约定，真机核对 2026-12-23：原实现只认
/// 环境变量，部署者建了文件网关却视而不见）。文件不存在 = 令牌面关闭。
fn users_path() -> Option<std::path::PathBuf> {
    if let Ok(s) = std::env::var("SAP_USERS_FILE") {
        if !s.trim().is_empty() {
            return Some(std::path::PathBuf::from(s));
        }
    }
    let default = std::path::PathBuf::from("sap_users.toml");
    default.exists().then_some(default)
}

/// 写入路径（POST/DELETE /api/users 持久化）：显式 env 或缺省
/// `./sap_users.toml`——文件尚不存在时也能创建（否则令牌面永远无法启用）。
fn users_path_for_write() -> std::path::PathBuf {
    users_path().unwrap_or_else(|| std::path::PathBuf::from("sap_users.toml"))
}

/// 启动期加载（bootstrap 调用；解析失败不致命——告警后按空表）。
pub fn init() {
    // 启动期加载失败只告警（令牌面空表——单 key/匿名语义照常工作）
    if let Err(e) = reload() {
        eprintln!("SAP_USERS_FILE 加载失败（{}）", e.message);
    }
}

/// （重）读令牌文件。${VAR} 插值在加载时完成（值不出网关内存）。
pub fn reload() -> Result<usize, RfcError> {
    let Some(path) = users_path() else {
        *TOKENS.write().unwrap_or_else(|e| e.into_inner()) = Vec::new();
        return Ok(0);
    };
    let body = std::fs::read_to_string(&path).map_err(|e| RfcError {
        code: -1,
        status: 500,
        message: format!("令牌文件读取失败（{}）: {e}", path.display()),
        key: "USERS_FILE_UNREADABLE".into(),
    })?;
    let file: UsersFile = toml::from_str(&body).map_err(|e| RfcError {
        code: -1,
        status: 500,
        message: format!("令牌文件解析失败（{}）: {e}", path.display()),
        key: "USERS_FILE_MALFORMED".into(),
    })?;
    let mut resolved: Vec<TokenEntry> = Vec::with_capacity(file.entries.len());
    for mut e in file.entries {
        e.token = interpolate(&e.token);
        resolved.push(e);
    }
    let n = resolved.len();
    *TOKENS.write().unwrap_or_else(|e| e.into_inner()) = resolved;
    Ok(n)
}

/// `${VAR}` 环境插值（无 ${} 原样返回）。
fn interpolate(v: &str) -> String {
    let t = v.trim();
    if let Some(inner) = t.strip_prefix("${").and_then(|r| r.strip_suffix('}')) {
        return std::env::var(inner).unwrap_or_default();
    }
    t.to_string()
}

fn expired(e: &TokenEntry) -> bool {
    match &e.expires {
        None => false,
        Some(d) => {
            let today = unix_days();
            match parse_yyyymmdd(d) {
                Some(expires_days) => today > expires_days,
                None => false, // 非法日期不误杀——告警留给启动期
            }
        }
    }
}

fn unix_days() -> i64 {
    (std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() / 86400)
        .unwrap_or(0)) as i64
}

fn parse_yyyymmdd(s: &str) -> Option<i64> {
    // 宽松：yyyy-MM-dd → 天数（仅用于比较——civil 算法复用 logpoints 思路）
    let parts: Vec<&str> = s.split('-').collect();
    if parts.len() != 3 {
        return None;
    }
    let y: i64 = parts[0].parse().ok()?;
    let m: i64 = parts[1].parse().ok()?;
    let d: i64 = parts[2].parse().ok()?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    // days_from_civil（Howard Hinnant）
    let y_adj = if m <= 2 { y - 1 } else { y };
    let era = y_adj.div_euclid(400);
    let yoe = y_adj - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe - 719_468)
}

/// 已加载令牌数（auth 中间件判断"是否存在令牌面"）。
pub(crate) fn token_count() -> usize {
    TOKENS.read().unwrap_or_else(|e| e.into_inner()).len()
}

/// 常量时间比较（auth.rs 同款——这里独立实现避免循环依赖）。
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff: u8 = 0;
    let max = a.len().max(b.len());
    for i in 0..max {
        diff |= a.get(i).copied().unwrap_or(0) ^ b.get(i).copied().unwrap_or(0);
    }
    diff |= (a.len() != b.len()) as u8;
    diff == 0
}

/// Bearer token → 身份（None = 不匹配任何令牌）。
pub(crate) fn resolve_token(provided: Option<&str>) -> Option<Caller> {
    let provided = provided?;
    let table = TOKENS.read().unwrap_or_else(|e| e.into_inner());
    for e in table.iter() {
        if expired(e) {
            continue;
        }
        if ct_eq(provided.as_bytes(), e.token.as_bytes()) {
            return Some(Caller {
                name: e.name.clone(),
                role: Role::parse(&e.role).unwrap_or(Role::Read),
                systems: (!e.systems.is_empty()).then(|| e.systems.clone()),
            });
        }
    }
    None
}

// ========================================================================
// 角色矩阵
// ========================================================================

/// 配置面路径（admin 界——write/read 一律拒）。
fn is_config_plane(path: &str) -> bool {
    path.starts_with("/api/setup")
        || path.starts_with("/api/settings")
        || path.starts_with("/api/admin/")
        || path == "/api/admin"
        || path.starts_with("/api/users")
}

/// 角色 × 方法 × 路径矩阵。调用点在 auth 中间件（身份解析之后）。
pub(crate) fn authorize(role: Role, method: &str, path: &str) -> Result<(), RfcError> {
    if role == Role::Admin {
        return Ok(());
    }
    if is_config_plane(path) {
        return Err(forbidden(role, "admin"));
    }
    // 只读探测的 POST 端点（真 A4H 核对 2026-12-23：deletion-check 是 Eclipse
    // 删除对话框的只读调用，validate 是建前校验——语义是读，read 角色放行）
    if path == "/api/objects/delete-check" || path == "/api/objects/validate" {
        return Ok(());
    }
    if method == "GET" || method == "HEAD" {
        return Ok(());
    }
    // MCP 工具面：任何已认证角色可进（读工具给 read 用；写工具的内部函数
    // 仍会过 ensure_not_read_only / policy 门——角色细化是 1.1 项）
    if path == "/mcp" {
        return Ok(());
    }
    if role == Role::Write {
        return Ok(());
    }
    Err(forbidden(role, "write"))
}

fn forbidden(role: Role, required: &str) -> RfcError {
    RfcError {
        code: -1,
        status: 403,
        message: format!(
            "令牌角色 {} 不足以执行此操作（需要 {required}）",
            role.as_str()
        ),
        key: "PERMISSION_DENIED".into(),
    }
}

/// 系统白名单校验（Sap extractor 调用——token 只许碰清单内系统）。
pub(crate) fn ensure_system_allowed(
    caller: Option<&Caller>,
    system_name: &str,
) -> Result<(), RfcError> {
    let Some(c) = caller else {
        return Ok(());
    };
    let Some(list) = &c.systems else {
        return Ok(());
    };
    if list.iter().any(|s| s.eq_ignore_ascii_case(system_name)) {
        Ok(())
    } else {
        Err(RfcError {
            code: -1,
            status: 403,
            message: format!(
                "令牌 {} 的系统白名单不含 {system_name:?}（允许: {list:?}）",
                c.name
            ),
            key: "TOKEN_SYSTEM_FORBIDDEN".into(),
        })
    }
}

// ========================================================================
// 管理端点（admin 界——文件是单一事实来源）
// ========================================================================

pub fn router() -> axum::Router<crate::runtime::SharedState> {
    axum::Router::new()
        .route(
            "/api/users",
            axum::routing::get(list_tokens_handler).post(create_token_handler),
        )
        .route(
            "/api/users/{name}",
            axum::routing::delete(delete_token_handler),
        )
}

#[derive(Deserialize)]
pub struct TokenCreateBody {
    pub name: String,
    /// 支持 ${VAR} 引用（推荐——文件里不落明文）
    pub token: String,
    /// admin | write | read
    pub role: String,
    #[serde(default)]
    pub systems: Vec<String>,
    #[serde(default)]
    pub expires: Option<String>,
}

/// token 打码（只留前 4 位 + 长度）。
fn mask(token: &str) -> String {
    let head: String = token.chars().take(4).collect();
    format!("{head}…({})", token.len())
}

pub(crate) async fn list_tokens_handler(
    axum::extract::Extension(caller): axum::extract::Extension<Caller>,
) -> Result<axum::Json<serde_json::Value>, RfcError> {
    require_admin(&caller)?;
    let table = TOKENS.read().unwrap_or_else(|e| e.into_inner());
    let tokens: Vec<serde_json::Value> = table
        .iter()
        .map(|e| {
            serde_json::json!({
                "name": e.name,
                "role": e.role,
                "token_masked": mask(&e.token),
                "systems": e.systems,
                "expires": e.expires,
            })
        })
        .collect();
    Ok(axum::Json(serde_json::json!({
        "count": tokens.len(),
        "tokens": tokens,
        "file": users_path().map(|p| p.display().to_string()),
    })))
}

pub(crate) async fn create_token_handler(
    axum::extract::Extension(caller): axum::extract::Extension<Caller>,
    body: axum::Json<TokenCreateBody>,
) -> Result<axum::Json<serde_json::Value>, RfcError> {
    require_admin(&caller)?;
    let b = body.0;
    let name = b.name.trim().to_string();
    if name.is_empty() || name.len() > 64 {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: format!("name 为空/超长（≤64）: {name:?}"),
            key: "TOKEN_NAME_INVALID".into(),
        });
    }
    if Role::parse(&b.role).is_none() {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: format!("role 须为 admin | write | read（收到 {:?}）", b.role),
            key: "TOKEN_ROLE_INVALID".into(),
        });
    }
    if b.token.trim().is_empty() {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: "token 必填（推荐 ${VAR} 引用形态——文件不落明文）".into(),
            key: "TOKEN_VALUE_REQUIRED".into(),
        });
    }
    {
        // 结构化读改写（锁内基于磁盘快照查重——内存表是磁盘的超集，
        // 但写入基于同一份快照才能避免并发窗口内的 check-then-act 竞态）
        let _g = USERS_FILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let path = users_path_for_write();
        let mut entries = read_entries(&path)?;
        if entries.iter().any(|e| e.name == name) {
            return Err(RfcError {
                code: -1,
                status: 409,
                message: format!("令牌名 {name:?} 已存在"),
                key: "TOKEN_NAME_EXISTS".into(),
            });
        }
        entries.push(TokenEntry {
            name: name.clone(),
            token: b.token.clone(),
            role: b.role.clone(),
            systems: b.systems.clone(),
            expires: b.expires.clone(),
        });
        write_entries(&path, &entries)?;
    }
    let count = reload()?;
    Ok(axum::Json(serde_json::json!({
        "created": name,
        "role": b.role,
        "tokens_loaded": count,
        "note": "文件已写入（原子替换）并热载；token 原值不再回传（列表里只看打码形态）",
    })))
}

pub(crate) async fn delete_token_handler(
    axum::extract::Extension(caller): axum::extract::Extension<Caller>,
    axum::extract::Path(name): axum::extract::Path<String>,
) -> Result<axum::Json<serde_json::Value>, RfcError> {
    require_admin(&caller)?;
    let removed_name;
    {
        // 结构化读改写（与 create 同一把锁、同一份磁盘快照）；name 精确匹配
        // ——与 create 查重同一大小写语义（此前 delete 大小写不敏感而
        // create 精确，先建 Bot 再删 bot 会误删 Bot 的块）
        let _g = USERS_FILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let path = users_path_for_write();
        let mut entries = read_entries(&path)?;
        let Some(idx) = entries.iter().position(|e| e.name == name) else {
            let known: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
            return Err(RfcError {
                code: -1,
                status: 404,
                message: format!("令牌 {name:?} 不存在（现有: {known:?}）"),
                key: "TOKEN_NOT_FOUND".into(),
            });
        };
        removed_name = entries.remove(idx).name;
        write_entries(&path, &entries)?;
    }
    let count = reload()?;
    Ok(axum::Json(serde_json::json!({
        "deleted": removed_name,
        "tokens_loaded": count,
    })))
}

/// admin 界校验（管理端点共用；匿名 admin 本地模式照常放行）。
fn require_admin(caller: &Caller) -> Result<(), RfcError> {
    if caller.role == Role::Admin {
        Ok(())
    } else {
        Err(forbidden(caller.role, "admin"))
    }
}

// ========================================================================
// 测试
// ========================================================================

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(role: &str, expires: Option<&str>) -> TokenEntry {
        TokenEntry {
            name: "t".into(),
            token: "abc".into(),
            role: role.into(),
            systems: vec![],
            expires: expires.map(str::to_string),
        }
    }

    #[test]
    fn role_matrix_gates_config_plane() {
        assert!(authorize(Role::Admin, "PUT", "/api/settings").is_ok());
        assert!(authorize(Role::Write, "PUT", "/api/objects/prog/ZF/source").is_ok());
        assert!(authorize(Role::Write, "PUT", "/api/settings").is_err());
        assert!(authorize(Role::Read, "GET", "/api/objects/prog/ZF/source").is_ok());
        assert!(authorize(Role::Read, "POST", "/api/rfc").is_err());
        // MCP 任意角色放行（工具内另有门）
        assert!(authorize(Role::Read, "POST", "/mcp").is_ok());
        // 配置面对 write 拒但对 admin 放
        assert!(authorize(Role::Admin, "DELETE", "/api/admin/reload").is_ok());
        assert!(authorize(Role::Write, "DELETE", "/api/admin/reload").is_err());
    }

    #[test]
    fn expiry_respects_yyyy_mm_dd() {
        assert!(!expired(&entry("read", None)));
        assert!(!expired(&entry("read", Some("2999-12-31"))));
        assert!(expired(&entry("read", Some("2000-01-01"))));
        // 非法日期不误杀
        assert!(!expired(&entry("read", Some("garbage"))));
    }

    #[test]
    fn system_allowlist_semantics() {
        let c = Caller {
            name: "t".into(),
            role: Role::Write,
            systems: Some(vec!["a4h".into()]),
        };
        assert!(ensure_system_allowed(Some(&c), "a4h").is_ok());
        assert!(ensure_system_allowed(Some(&c), "prd").is_err());
        // 无白名单不限
        let open = Caller {
            name: "t".into(),
            role: Role::Write,
            systems: None,
        };
        assert!(ensure_system_allowed(Some(&open), "prd").is_ok());
        assert!(ensure_system_allowed(None, "prd").is_ok());
    }

    #[test]
    fn parses_expiry_dates() {
        assert_eq!(parse_yyyymmdd("2027-01-01"), Some(20819)); // 2026-12-23=20810 + 9
        assert_eq!(parse_yyyymmdd("bad"), None);
        assert_eq!(parse_yyyymmdd("2027-13-40"), None);
    }
}
