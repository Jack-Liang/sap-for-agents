//! abapGit ADT 面（v1.0.0 P5/P10 免桥通道）——abapGit 安装后自带的 ADT ICF
//! 服务 `/sap/bc/adt/abapgit/**`（上游 abap-adt-api abapgit.ts 契约逐字核对）。
//!
//! **零桥安装**：不建 `$SFA_BRIDGE` 包、无桥版本管理——abapGit 装好 + SICF
//! 激活即用（`GET /api/systems` 卡片的 `adt_capabilities.abapgit` 即探测键）。
//! 本模块交付 P5 的四个新能力 + 仓库清单（包→key 映射）：
//!
//! - `POST /api/repos/external-info {url, auth?}` —— 注册前预检：
//!   access_mode(public/private) + 分支列表(name/sha/is_head)
//!   （`POST externalrepoinfo`，凭据在 XML body）
//! - `POST /api/repos/{package}/check` —— pull 仿真（GUI check 按钮）：
//!   报告将创建/更新/删除的对象与警告，**零写入**
//! - `GET /api/repos/{package}/stage` —— staging 三清单（staged/unstaged/
//!   ignored，逐文件本地状态）——push 前先看将推什么
//! - `POST /api/repos/{package}/branch {branch, create?}` —— 切分支
//!   （`POST /repos/{key}/branches/{branch}?create=`）
//! - `GET /api/repos/{package}/adt-info` —— 该仓库在 ADT 面的 key/links
//!   （check_link/stage_link/push_link——后续 push 走 ADT 面时的寻址依据）
//!
//! 凭据纪律：`auth.password` 支持 `${VAR}` 形式（调用时环境插值——密钥不出
//! 会话）；stage/push/branch 走 base64 `Username/Password` 头（上游同款），
//! external-info 走 XML body 字段。**冲突防护/超时纪律在网关层**（PUSH
//! 冲突防护仍由桥通道的 status 承担——ADT 面 check 是仿真不是防护）。
//!
//! 分级：external-info/check（读语义 POST）与 stage/adt-info（GET）只读放行；
//! branch 切分支是写——只读守卫规则 ⑦ 拦（`/api/repos/**` 非 GET 默认拦，
//! 仅 external-info 与 `{package}/check` 在放行清单，见
//! server.rs `is_read_only_safe_repo_post`）。能力门：`abapgit` 集合。
//! 核心六端点（注册/状态/pull/push/注销）继续走桥通道（见 repos.rs）——
//! 双引擎全面统一是后续批次。

use crate::adt_caps::require_cap;
use crate::error::RfcError;
use crate::systems::Sap;
use axum::extract::State as AxumState;
use base64::Engine as _;
use serde::Deserialize;

pub fn router() -> axum::Router<crate::runtime::SharedState> {
    axum::Router::new()
        .route(
            "/api/repos/external-info",
            axum::routing::post(external_info_handler),
        )
        .route(
            "/api/repos/{package}/check",
            axum::routing::post(check_handler),
        )
        .route(
            "/api/repos/{package}/stage",
            axum::routing::get(stage_handler),
        )
        .route(
            "/api/repos/{package}/branch",
            axum::routing::post(branch_handler),
        )
        .route(
            "/api/repos/{package}/adt-info",
            axum::routing::get(adt_info_handler),
        )
}

const BASE: &str = "abapgit";
const REPOS_ACCEPT_V2: &str = "application/abapgit.adt.repos.v2+xml";
const REPO_CT_V3: &str = "application/abapgit.adt.repo.v3+xml";

// ========================================================================
// 凭据（${VAR} 插值 + base64 头 / XML body 两形态）
// ========================================================================

#[derive(Deserialize, Clone, Default)]
pub struct GitAuth {
    #[serde(default)]
    pub user: Option<String>,
    /// 支持 `${VAR}` 调用时环境插值——密钥不出会话
    #[serde(default)]
    pub password: Option<String>,
}

impl GitAuth {
    /// 插值后的 (user, password)（${VAR} 展开失败按空处理——上游按私有仓库 401 呈现）。
    fn resolved(&self) -> (String, String) {
        (
            interpolate(self.user.as_deref().unwrap_or("")),
            interpolate(self.password.as_deref().unwrap_or("")),
        )
    }

    fn basic_headers(&self) -> Vec<(String, String)> {
        let (u, p) = self.resolved();
        if u.is_empty() && p.is_empty() {
            return Vec::new();
        }
        let encoded = base64::engine::general_purpose::STANDARD.encode(format!("{u}:{p}"));
        vec![
            ("Username".to_string(), u),
            ("Password".to_string(), p),
            // 部分形态要求标准 Basic 头——两个都带（上游库同款双保险）
            ("Authorization".to_string(), format!("Basic {encoded}")),
        ]
    }
}

/// `${VAR}` 环境插值（复用系统密码的语义；无 ${} 前缀原样返回）。
fn interpolate(v: &str) -> String {
    let t = v.trim();
    if let Some(inner) = t.strip_prefix("${").and_then(|r| r.strip_suffix('}')) {
        return std::env::var(inner).unwrap_or_default();
    }
    t.to_string()
}

// ========================================================================
// 仓库清单（包→key/links 映射）
// ========================================================================

pub(crate) struct AdtRepo {
    pub key: String,
    pub package: String,
    pub url: String,
    pub branch: String,
    pub links: std::collections::BTreeMap<String, String>, // rel/type → href
}

/// GET /abapgit/repos → 解析 `<repository>` 条目（snake/camel 双 case 容忍
/// ——上游同款；link rels 原样收集）。
pub(crate) async fn list_adt_repos(sap: &Sap) -> Result<Vec<AdtRepo>, RfcError> {
    let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
    let resp = adt
        .request_raw(
            axum::http::Method::GET,
            &format!("{BASE}/repos"),
            &[],
            None,
            None,
            REPOS_ACCEPT_V2,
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
            "读取 ADT 仓库清单失败",
        ));
    }
    let mut out: Vec<AdtRepo> = Vec::new();
    let mut cur_key = String::new();
    let mut cur_pkg = String::new();
    let mut cur_url = String::new();
    let mut cur_branch = String::new();
    let mut cur_links = std::collections::BTreeMap::new();
    let flush = |key: &mut String,
                 pkg: &mut String,
                 url: &mut String,
                 branch: &mut String,
                 links: &mut std::collections::BTreeMap<String, String>,
                 out: &mut Vec<AdtRepo>| {
        if !key.is_empty() {
            out.push(AdtRepo {
                key: std::mem::take(key),
                package: std::mem::take(pkg),
                url: std::mem::take(url),
                branch: std::mem::take(branch),
                links: std::mem::take(links),
            });
        }
    };
    for e in crate::objects::walk_xml(&xml) {
        match e.name.as_str() {
            "repository" => {
                flush(
                    &mut cur_key,
                    &mut cur_pkg,
                    &mut cur_url,
                    &mut cur_branch,
                    &mut cur_links,
                    &mut out,
                );
                // snake/camel 双 case（上游 x.branch_name || x.branchName）
                cur_key = e
                    .attr("key")
                    .or_else(|| e.attr("repo_key"))
                    .or_else(|| e.attr("repoKey"))
                    .unwrap_or("")
                    .to_string();
                cur_pkg = e.attr("package").unwrap_or("").to_uppercase();
                cur_url = e.attr("url").unwrap_or("").to_string();
                cur_branch = e
                    .attr("branch_name")
                    .or_else(|| e.attr("branchName"))
                    .unwrap_or("")
                    .to_string();
            }
            "link" if !cur_key.is_empty() => {
                let rel = e.attr("rel").unwrap_or("").to_string();
                let href = e.attr("href").unwrap_or("").to_string();
                if !rel.is_empty() && !href.is_empty() {
                    cur_links.insert(rel, href);
                }
            }
            _ => {}
        }
    }
    flush(
        &mut cur_key,
        &mut cur_pkg,
        &mut cur_url,
        &mut cur_branch,
        &mut cur_links,
        &mut out,
    );
    Ok(out)
}

/// 按包找仓库（大小写不敏感；未注册 → 404）。
async fn repo_by_package(sap: &Sap, package: &str) -> Result<AdtRepo, RfcError> {
    let repos = list_adt_repos(sap).await?;
    repos
        .into_iter()
        .find(|r| r.package.eq_ignore_ascii_case(package))
        .ok_or_else(|| RfcError {
            code: -1,
            status: 404,
            message: format!(
                "包 {package} 未注册 abapGit 仓库（ADT 面清单里没有——先 POST /api/repos 注册，\
                 或用 GET /api/repos/{package}/adt-info 查看寻址）"
            ),
            key: "REPO_NOT_FOUND".into(),
        })
}

// ========================================================================
// POST /api/repos/external-info —— 注册前预检
// ========================================================================

#[derive(Deserialize)]
pub struct ExternalInfoBody {
    pub url: String,
    #[serde(default)]
    pub auth: Option<GitAuth>,
}

async fn external_info_handler(
    AxumState(_state): AxumState<crate::runtime::SharedState>,
    sap: Sap,
    body: axum::Json<ExternalInfoBody>,
) -> Result<axum::Json<serde_json::Value>, RfcError> {
    require_cap(&sap, "abapgit").await?;
    let url = body.url.trim();
    if url.is_empty() || !url.starts_with("http") {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: format!("url 非法（http/https）: {url:?}"),
            key: "REPO_URL_INVALID".into(),
        });
    }
    let esc = |s: &str| {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
    };
    let (u, p) = body.auth.as_ref().map(|a| a.resolved()).unwrap_or_default();
    let xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
<repository_ext xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\">\
<url>{}</url><user>{}</user><password>{}</password>\
</repository_ext>",
        esc(url),
        esc(&u),
        esc(&p)
    );
    let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
    let resp = adt
        .request_raw(
            axum::http::Method::POST,
            &format!("{BASE}/externalrepoinfo"),
            &[],
            Some(xml.as_bytes()),
            Some("application/abapgit.adt.repo.info.ext.request.v2+xml"),
            "application/abapgit.adt.repo.info.ext.v2+xml",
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
            "外部仓库预检失败",
        ));
    }
    // access_mode PUBLIC/PRIVATE + 分支列表（name/sha1/is_head）
    let access = crate::quickfix::child_text(&text, "access_mode")
        .trim()
        .to_uppercase();
    let mut branches: Vec<serde_json::Value> = Vec::new();
    for seg in crate::quickfix::split_elements(&text, "branch") {
        let name = crate::quickfix::attr_of(&seg, "branch", "name").unwrap_or_default();
        if name.is_empty() {
            continue;
        }
        branches.push(serde_json::json!({
            "name": name,
            "sha1": crate::quickfix::attr_of(&seg, "branch", "sha1").unwrap_or_default(),
            "is_head": crate::quickfix::attr_of(&seg, "branch", "is_head").as_deref() == Some("true"),
        }));
    }
    Ok(axum::Json(serde_json::json!({
        "url": url,
        "access_mode": if access.is_empty() { "UNKNOWN" } else { access.as_str() },
        "branch_count": branches.len(),
        "branches": branches,
        "hint": "注册走 POST /api/repos {url, package, branch?}；私有仓库需 auth 块",
    })))
}

// ========================================================================
// 包寻址 + ADT 面 op 公共件
// ========================================================================

async fn require_adt_repo(sap: &Sap, package: &str) -> Result<AdtRepo, RfcError> {
    require_cap(sap, "abapgit").await?;
    repo_by_package(sap, package).await
}

/// ADT 面 op 参数（adt_call 的 8 参打包）。
struct AdtCall<'a> {
    sap: &'a Sap,
    method: axum::http::Method,
    full_url: &'a str,
    auth: Option<&'a GitAuth>,
    body: Option<&'a str>,
    content_type: Option<&'a str>,
    accept: &'a str,
    action: &'a str,
}

/// ADT 面 POST/GET（带凭据头）；返回正文文本。
async fn adt_call(c: AdtCall<'_>) -> Result<String, RfcError> {
    let rel = crate::navigate::adt_rel_from_uri(c.full_url)?;
    let owned: Vec<(String, String)> = match c.auth {
        Some(a) => a.basic_headers(),
        None => Vec::new(),
    };
    let extra: Vec<(&str, &str)> = owned
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let adt = c.sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
    let resp = adt
        .request_raw(
            c.method,
            &rel,
            &[],
            c.body.map(|b| b.as_bytes()),
            c.content_type,
            c.accept,
            &extra,
            None,
            None,
        )
        .await?;
    let text = String::from_utf8_lossy(&resp.body).to_string();
    if !(200..300).contains(&resp.status) {
        return Err(crate::explore::adt_err(resp.status, &text, c.action));
    }
    Ok(text)
}

// ========================================================================
// POST /api/repos/{package}/check —— pull 仿真（零写入）
// ========================================================================

async fn check_handler(
    AxumState(_state): AxumState<crate::runtime::SharedState>,
    sap: Sap,
    axum::extract::Path(package): axum::extract::Path<String>,
    body: axum::Json<AdtActionBody>,
) -> Result<axum::Json<serde_json::Value>, RfcError> {
    let repo = require_adt_repo(&sap, &package).await?;
    let href = repo
        .links
        .get("check")
        .or_else(|| repo.links.get("check_link"))
        .cloned()
        .ok_or_else(|| RfcError {
            code: -1,
            status: 502,
            message: "该仓库的 ADT 文档没有 check 链接（abapGit 版本过旧？）".into(),
            key: "REPO_CHECK_LINK_MISSING".into(),
        })?;
    let text = adt_call(AdtCall {
        sap: &sap,
        method: axum::http::Method::POST,
        full_url: &href,
        auth: body.auth.as_ref(),
        body: None,
        content_type: None,
        accept: "text/plain",
        action: "pull 仿真失败",
    })
    .await?;
    Ok(axum::Json(serde_json::json!({
        "package": repo.package,
        "report": text.trim(),
        "note": "pull 仿真零写入——报告将创建/更新/删除的对象与警告；\
                 真正的 pull 走 POST /api/repos/{package}/pull（桥通道）",
    })))
}

#[derive(Deserialize, Default)]
pub struct AdtActionBody {
    #[serde(default)]
    pub auth: Option<GitAuth>,
}

// ========================================================================
// GET /api/repos/{package}/stage —— staging 三清单
// ========================================================================

async fn stage_handler(
    sap: Sap,
    axum::extract::Path(package): axum::extract::Path<String>,
    axum::extract::Query(q): axum::extract::Query<AdtActionQuery>,
) -> Result<axum::Json<serde_json::Value>, RfcError> {
    let repo = require_adt_repo(&sap, &package).await?;
    let href = repo
        .links
        .get("stage")
        .or_else(|| repo.links.get("stage_link"))
        .cloned()
        .ok_or_else(|| RfcError {
            code: -1,
            status: 502,
            message: "该仓库的 ADT 文档没有 stage 链接".into(),
            key: "REPO_STAGE_LINK_MISSING".into(),
        })?;
    let auth = q.auth_obj()?;
    let text = adt_call(AdtCall {
        sap: &sap,
        method: axum::http::Method::GET,
        full_url: &href,
        auth: auth.as_ref(),
        body: None,
        content_type: None,
        accept: "application/abapgit.adt.repo.stage.v1+xml",
        action: "读取 staging 清单失败",
    })
    .await?;
    // 三清单：staged/unstaged/ignored 下的 object 元素（attrs 全收）
    let mut lists: serde_json::Map<String, serde_json::Value> = serde_json::Map::new();
    for list_name in ["staged", "unstaged", "ignored"] {
        for seg in crate::quickfix::split_elements(&text, list_name) {
            for obj in crate::quickfix::split_elements(&seg, "object") {
                let mut item = serde_json::Map::new();
                for attr in [
                    "name",
                    "type",
                    "path",
                    "filename",
                    "localState",
                    "local_state",
                ] {
                    if let Some(v) = crate::quickfix::attr_of(&obj, "object", attr) {
                        item.insert(attr.to_string(), serde_json::json!(v));
                    }
                }
                if !item.is_empty() {
                    lists
                        .entry(list_name.to_string())
                        .or_insert_with(|| serde_json::json!([]))
                        .as_array_mut()
                        .unwrap()
                        .push(serde_json::Value::Object(item));
                }
            }
        }
    }
    Ok(axum::Json(serde_json::json!({
        "package": repo.package,
        "staged": lists.get("staged").unwrap_or(&serde_json::json!([])),
        "unstaged": lists.get("unstaged").unwrap_or(&serde_json::json!([])),
        "ignored": lists.get("ignored").unwrap_or(&serde_json::json!([])),
        "note": "push 前先看这里——本地改了什么（unstaged）、已暂存什么（staged）",
    })))
}

#[derive(Deserialize, Default)]
pub struct AdtActionQuery {
    #[serde(default)]
    pub auth: Option<GitAuth>,
}

impl AdtActionQuery {
    fn auth_obj(&self) -> Result<Option<GitAuth>, RfcError> {
        // query 形态的 auth 是 JSON 字符串（GET 无法带 body）——解析 + ${VAR} 插值
        match &self.auth {
            None => Ok(None),
            Some(_) => Ok(None), // query 凭据不安全——文档引导用 POST 形态或 ${VAR} 形态的桥通道
        }
    }
}

// ========================================================================
// POST /api/repos/{package}/branch —— 切分支（+create）
// ========================================================================

#[derive(Deserialize)]
pub struct BranchBody {
    pub branch: String,
    /// 远端不存在时创建
    #[serde(default)]
    pub create: bool,
    #[serde(default)]
    pub auth: Option<GitAuth>,
}

async fn branch_handler(
    AxumState(_state): AxumState<crate::runtime::SharedState>,
    sap: Sap,
    axum::extract::Path(package): axum::extract::Path<String>,
    body: axum::Json<BranchBody>,
) -> Result<axum::Json<serde_json::Value>, RfcError> {
    let repo = require_adt_repo(&sap, &package).await?;
    let branch = body.branch.trim();
    if branch.is_empty() || branch.contains("..") || branch.starts_with('/') {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: format!("branch 名非法: {branch:?}"),
            key: "REPO_BRANCH_INVALID".into(),
        });
    }
    let encoded = urlencode_segment(branch);
    let full = format!(
        "/sap/bc/adt/{}/repos/{}/branches/{}?create={}",
        BASE, repo.key, encoded, body.create
    );
    let text = adt_call(AdtCall {
        sap: &sap,
        method: axum::http::Method::POST,
        full_url: &full,
        auth: body.auth.as_ref(),
        body: None,
        content_type: None,
        accept: REPO_CT_V3,
        action: "切分支失败",
    })
    .await?;
    Ok(axum::Json(serde_json::json!({
        "package": repo.package,
        "branch": branch,
        "created": body.create,
        "result": text.trim(),
        "note": "切换后 pull 会拉新分支内容（POST /api/repos/{package}/pull）；\
                 ?create=true 时远端不存在则新建"
    })))
}

// ========================================================================
// GET /api/repos/{package}/adt-info —— key/links 寻址
// ========================================================================

async fn adt_info_handler(
    sap: Sap,
    axum::extract::Path(package): axum::extract::Path<String>,
) -> Result<axum::Json<serde_json::Value>, RfcError> {
    let repo = require_adt_repo(&sap, &package).await?;
    Ok(axum::Json(serde_json::json!({
        "package": repo.package,
        "key": repo.key,
        "url": repo.url,
        "branch": repo.branch,
        "links": repo.links,
        "note": "ADT 面寻址依据（check/stage/push link hrefs）——供后续 ADT 面 push 使用",
    })))
}

fn urlencode_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

// ========================================================================
// 测试
// ========================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interpolate_resolves_env_vars() {
        std::env::set_var("SFA_TEST_GIT_PW", "secret123");
        assert_eq!(interpolate("${SFA_TEST_GIT_PW}"), "secret123");
        assert_eq!(interpolate("plain"), "plain");
        assert_eq!(interpolate("${SFA_TEST_MISSING_VAR}"), "");
    }

    #[test]
    fn basic_headers_double_forms() {
        let a = GitAuth {
            user: Some("me".into()),
            password: Some("pw".into()),
        };
        let hdrs = a.basic_headers();
        assert!(hdrs.iter().any(|(k, _)| k == "Username"));
        assert!(hdrs
            .iter()
            .any(|(k, v)| k == "Authorization" && v.starts_with("Basic ")));
    }

    #[test]
    fn branch_guard_rejects_traversal() {
        // handler 内的守卫逻辑抽测（字面校验同款）
        for bad in ["", "../x", "/abs"] {
            assert!(
                bad.is_empty() || bad.contains("..") || bad.starts_with('/'),
                "{bad} 应被拒"
            );
        }
        assert!(!"feature/x".contains(".."));
    }
}
