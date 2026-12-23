//! abapGit repos 插件面（计划 §4，M3）：SAP 侧 abapGit 仓库管理经持久桥
//! 暴露为 REST——注册/列表/状态/pull/push/注销六个端点，全部"一次请求
//! 一次 RFC"（§4.3 纪律；桥内可自并批）。
//!
//! 契约（计划 §4.1–4.2）：
//! - `GET /api/repos` → 桥 `repo_list`；`POST /api/repos` → `repo_add`；
//!   `GET /api/repos/{package}` → `repo_status`（`?all=true` 全矩阵）；
//!   `POST /api/repos/{package}/pull` → `pull`（import `mode=pull` 薄别名）；
//!   `POST /api/repos/{package}/push` → `push`（永不 force）；`DELETE
//!   /api/repos/{package}` → `repo_delete`（**仅注销**——上游 `repo_srv->delete`
//!   只删持久三表 + 收藏 + 内存清单，包内对象不动；`?purge=` 明确不做，
//!   计划 §4.1）。回执里的 `objects_in_package` 让残留一目了然。
//! - 错误：`BRIDGE_NOT_INSTALLED` 503（自装被拒时）/ `BRIDGE_VERSION_STALE`
//!   503（自动升级失败才见）/ `BRIDGE_ERROR` 500（上游原文，绝不吞）；
//!   桥侧类型化键（PACKAGE_OCCUPIED 409 / REPO_NOT_FOUND 404 / AUTH_REQUIRED
//!   401 / PUSH_CONFLICT 409 / BRIDGE_BAD_REQUEST 400）经 envelope_error 直通。
//! - push 纪律：author 缺省读 env（GIT_AUTHOR_*，缺一 400 `PUSH_NO_AUTHOR`）；
//!   push 必带凭据（缺 → 401 `REPO_AUTH_MISSING`——git push 永远要求认证，
//!   公开仓库也不行）；git 网络操作超时默认放宽 120s。
//! - 分级：read_only 系统读端点可用（桥已装时；未装则 503——自装是写），
//!   写端点全部 403（桥自装/反序列化都是对象面写，fail-closed）；runtime
//!   档位整个面不挂载（runtime_mode_guard 默认拒绝）。
//! - 作用域：`/api/s/{system}/repos/**` 经 Sap extractor 自动生效。
//!
//! 安全：凭据 per-call 注入（body `auth` 块 → 桥内会话内存表，用后即清，
//! 永不落 SAP/网关日志）；清单是数据不是代码（本模块从不执行桥外的任何
//! manifest 内容——那是 M6 生态层的分发器，且同样数据化）。

use crate::error::RfcError;
use crate::systems::Sap;
use axum::response::IntoResponse;
use serde::Deserialize;
use serde_json::{json, Value};

/// git 网络操作（repo_add 首连分支解析 / pull / push）默认超时——比普通
/// RFC 调用放宽（计划 §4.3）；单请求可用 body `timeout_secs` 覆盖。
const GIT_TIMEOUT_SECS: u64 = 120;

/// 插件开关门 + 读语义桥可用性（GET 端点）。已装即放行；未装不能自装
/// （自装是写，read_only 系统会被 ensure_installed 403）→ 503 如实报。
async fn gate_read(sys: &std::sync::Arc<crate::systems::SystemHandle>) -> Result<(), RfcError> {
    if !crate::runtime::abapgit_plugin_enabled() {
        return Err(plugin_disabled());
    }
    if crate::bridge::probe(sys).await?.is_none() {
        return Err(bridge_not_installed());
    }
    Ok(())
}

/// 插件开关门 + 写语义自装（POST/DELETE 端点）。ensure_installed 幂等：
/// 未装即装、版本落后即升级（BRIDGE_VERSION_STALE 契约的升级路径——升级
/// 失败才见 503）；read_only 系统 403 READ_ONLY（对象面写，fail-closed）。
async fn gate_write(sys: &std::sync::Arc<crate::systems::SystemHandle>) -> Result<(), RfcError> {
    if !crate::runtime::abapgit_plugin_enabled() {
        return Err(plugin_disabled());
    }
    crate::bridge::ensure_installed(sys).await?;
    Ok(())
}

fn plugin_disabled() -> RfcError {
    RfcError {
        code: -1,
        status: 503,
        message: "abapGit 插件已禁用（SAP_ABAPGIT_PLUGIN=off）。恢复：移除该环境变量重启".into(),
        key: "PLUGIN_DISABLED".into(),
    }
}

fn bridge_not_installed() -> RfcError {
    RfcError {
        code: -1,
        status: 503,
        message: "SAP 侧 abapGit 桥未安装（或安装被拒）。手动恢复：POST \
                  /api/plugins/abapgit/install（需写权限），或放开系统写权限后首次调用自动自装"
            .into(),
        key: "BRIDGE_NOT_INSTALLED".into(),
    }
}

/// 桥 op 调用 + 回执整形：桥 JSON 顶层平铺 + `system` 标注（作用域归属）。
async fn call_op(
    sys: &std::sync::Arc<crate::systems::SystemHandle>,
    op: &str,
    payload: Value,
    timeout_secs: u64,
    retry: bool,
) -> Result<Value, RfcError> {
    let mut out = crate::bridge::call(sys, op, payload, timeout_secs, retry).await?;
    out["system"] = json!(sys.name);
    Ok(out)
}

pub fn router() -> axum::Router<crate::runtime::SharedState> {
    axum::Router::new()
        .route(
            "/api/repos",
            axum::routing::get(list_handler).post(add_handler),
        )
        .route(
            "/api/repos/install-bridge",
            axum::routing::post(install_bridge_handler),
        )
        .route(
            "/api/repos/{package}",
            axum::routing::get(status_handler).delete(delete_handler),
        )
        .route(
            "/api/repos/{package}/pull",
            axum::routing::post(pull_handler),
        )
        .route(
            "/api/repos/{package}/push",
            axum::routing::post(push_handler),
        )
}

// ========================================================================
// GET /api/repos —— 列全部 repo + 元数据（repo_list，读）
// ========================================================================

pub(crate) async fn list_handler(sap: Sap) -> Result<axum::response::Response, RfcError> {
    let sys = sap.arc();
    gate_read(&sys).await?;
    let mut out = call_op(&sys, "repo_list", json!({}), 60, true).await?;
    let repos = out
        .get("repos")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    out["format"] = json!("sap-for-agents-repos/1");
    out["count"] = json!(repos.len());
    Ok(axum::Json(out).into_response())
}

// ========================================================================
// POST /api/repos —— 注册在线 repo（repo_add，写：SAP 侧持久表 + 首连 refresh）
// ========================================================================

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub(crate) struct AddBody {
    url: String,
    /// 空缺省 = 远端默认分支（桥内 new_online 自行解析）
    #[serde(default)]
    branch: Option<String>,
    package: String,
    /// 展示名（缺省 = 包名）
    #[serde(default)]
    name: Option<String>,
    /// full | prefix（缺省 full）
    #[serde(default)]
    folder_logic: Option<String>,
    /// 忽略子包里的 repo（嵌套仓库标记）
    #[serde(default)]
    ign_subpkg: bool,
    /// 只取主语言文件
    #[serde(default)]
    main_lang_only: bool,
    /// A4H 云 flavor 注意：包是 $ 本地包时通常要显式 `cloudDevelopment`
    /// （M4 实测口径——仓库 dot 与包语言版本不一致时反序列化被拒）
    #[serde(default)]
    abap_lang_vers: Option<String>,
    /// per-call 凭据 {type:"basic",user,password} | {type:"bearer",token}；
    /// 私有仓库注册必带（首连分支解析要认证）
    #[serde(default)]
    auth: Option<Value>,
    /// git 网络操作超时（秒；默认 120）
    #[serde(default)]
    timeout_secs: Option<u64>,
}

pub(crate) async fn add_handler(
    sap: Sap,
    axum::extract::Json(body): axum::extract::Json<AddBody>,
) -> Result<axum::response::Response, RfcError> {
    let sys = sap.arc();
    gate_write(&sys).await?;
    // 策略护栏（v1.0.0 P4.12）：注册包白名单
    crate::policy::ensure_repo_package_allowed(&sap, body.package.as_str())?;
    let mut payload = json!({
        "url": body.url,
        "branch": body.branch.unwrap_or_default(),
        "package": body.package,
        "name": body.name.unwrap_or_default(),
        "folder_logic": body.folder_logic.unwrap_or_default(),
        "ign_subpkg": body.ign_subpkg,
        "main_lang_only": body.main_lang_only,
        "abap_lang_vers": body.abap_lang_vers.unwrap_or_default(),
        "auth": body.auth,
    });
    // auth: None → 键彻底移除（JSON null 会被桥按"键存在但空"处理——1.0.1
    // 起桥对空 type 也容忍，但删键是最干净的零凭据形态）
    if body.auth.is_none() {
        payload.as_object_mut().unwrap().remove("auth");
    }
    let timeout = body.timeout_secs.unwrap_or(GIT_TIMEOUT_SECS);
    let mut out = call_op(&sys, "repo_add", payload, timeout, false).await?;
    out["format"] = json!("sap-for-agents-repos/1");
    Ok(axum::Json(out).into_response())
}

// ========================================================================
// POST /api/repos/install-bridge —— 桥自装兜底（ensure_installed 直通）
// ========================================================================

async fn install_bridge_handler(
    sap: Sap,
    axum::extract::State(state): axum::extract::State<crate::runtime::SharedState>,
    headers: axum::http::HeaderMap,
) -> Result<axum::response::Response, RfcError> {
    // 自装 = 创建 SAP 对象 = 配置写语义（与插件安装面同一道门）
    crate::setup::admin_write_gate(&state, &headers)?;
    if !crate::runtime::abapgit_plugin_enabled() {
        return Err(plugin_disabled());
    }
    let report = crate::bridge::ensure_installed(&sap.arc()).await?;
    Ok(axum::Json(json!({
        "format": "sap-for-agents-repos/1",
        "installed_now": report.installed_now,
        "upgraded": report.upgraded,
        "bridge_version": report.bridge_version,
        "abapgit_version": report.abapgit_version,
        "package": crate::bridge::BRIDGE_PACKAGE,
        "steps": report.steps,
    }))
    .into_response())
}

// ========================================================================
// GET /api/repos/{package} —— 详情 + 状态矩阵（repo_status，读）
// ========================================================================

#[derive(Deserialize, Default)]
pub(crate) struct StatusQuery {
    /// true = 先 refresh（拉远端对齐；git 网络调用）
    #[serde(default)]
    pub(crate) refresh: bool,
    /// true = 全矩阵（默认只回 match=false 行 + 计数；桥内 2000 行封顶）
    #[serde(default)]
    pub(crate) all: bool,
}

pub(crate) async fn status_handler(
    sap: Sap,
    axum::extract::Path(package): axum::extract::Path<String>,
    axum::extract::Query(q): axum::extract::Query<StatusQuery>,
) -> Result<axum::response::Response, RfcError> {
    let sys = sap.arc();
    gate_read(&sys).await?;
    let mut out = call_op(
        &sys,
        "repo_status",
        json!({ "package": package, "refresh": q.refresh, "all": q.all }),
        60,
        true,
    )
    .await?;
    out["format"] = json!("sap-for-agents-repos/1");
    Ok(axum::Json(out).into_response())
}

// ========================================================================
// POST /api/repos/{package}/pull —— 拉远端全量并反序列化（pull，写）
// import `mode=pull` 的薄别名（同一桥 op，双入口契约）
// ========================================================================

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub(crate) struct PullBody {
    /// 覆盖仓库 dot 的 ABAP_LANGUAGE_VERSION（云 flavor 实测口径）
    #[serde(default)]
    lang_version: Option<String>,
    #[serde(default)]
    auth: Option<Value>,
    #[serde(default)]
    timeout_secs: Option<u64>,
}

pub(crate) async fn pull_handler(
    sap: Sap,
    axum::extract::Path(package): axum::extract::Path<String>,
    body: Option<axum::extract::Json<PullBody>>,
) -> Result<axum::response::Response, RfcError> {
    let sys = sap.arc();
    gate_write(&sys).await?;
    let body = body.map(|axum::extract::Json(b)| b).unwrap_or_default();
    let mut payload = json!({
        "package": package,
        "lang_version": body.lang_version.unwrap_or_default(),
        "auth": body.auth,
    });
    if body.auth.is_none() {
        payload.as_object_mut().unwrap().remove("auth");
    }
    let timeout = body.timeout_secs.unwrap_or(GIT_TIMEOUT_SECS);
    let mut out = call_op(&sys, "pull", payload, timeout, false).await?;
    out["format"] = json!("sap-for-agents-repos/1");
    Ok(axum::Json(out).into_response())
}

// ========================================================================
// POST /api/repos/{package}/push —— stage 构建 + 在线 push（写；永不 force）
// ========================================================================

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub(crate) struct PushBody {
    /// commit 消息（必填；空 → 400 BRIDGE_BAD_REQUEST）
    #[serde(default)]
    message: String,
    /// "changed"（缺省，stage_logic 机械翻译）或显式清单
    /// [{path, filename, action:"add"|"rm"|"reset"|"ignore", data_b64?}]
    #[serde(default)]
    files: Option<Value>,
    /// author {name, email}；缺省回落 committer → env（GIT_AUTHOR_* / SAP_GIT_*），
    /// 全缺 → 400 PUSH_NO_AUTHOR
    #[serde(default)]
    author: Option<Value>,
    /// committer {name, email}；缺省回落 author
    #[serde(default)]
    committer: Option<Value>,
    /// push 必带凭据（git push 永远要求认证）——缺 → 401 REPO_AUTH_MISSING
    #[serde(default)]
    auth: Option<Value>,
    #[serde(default)]
    timeout_secs: Option<u64>,
}

/// author/committer 解析：body 块 → env 缺省。返回 (name, email)。
fn resolve_person(
    block: Option<&Value>,
    env_name: &[&str],
    env_email: &[&str],
    env_lookup: &dyn Fn(&str) -> Option<String>,
) -> (String, String) {
    let get = |v: &Value, k: &str| -> String {
        v.get(k).and_then(Value::as_str).unwrap_or("").to_string()
    };
    if let Some(v) = block {
        let (n, e) = (get(v, "name"), get(v, "email"));
        if !n.is_empty() && !e.is_empty() {
            return (n, e);
        }
    }
    let name = env_name
        .iter()
        .find_map(|k| env_lookup(k).filter(|v| !v.trim().is_empty()))
        .unwrap_or_default();
    let email = env_email
        .iter()
        .find_map(|k| env_lookup(k).filter(|v| !v.trim().is_empty()))
        .unwrap_or_default();
    (name, email)
}

/// 生产 env 查找（std::env::var；测试用桩注入，绝不碰进程环境——env 读写
/// 与 config 测试组的 ENV_LOCK 纪律互斥，并行下会竞态污染 SAP_* 变量）。
fn env_var(k: &str) -> Option<String> {
    std::env::var(k).ok()
}

pub(crate) async fn push_handler(
    sap: Sap,
    axum::extract::Path(package): axum::extract::Path<String>,
    axum::extract::Json(body): axum::extract::Json<PushBody>,
) -> Result<axum::response::Response, RfcError> {
    let sys = sap.arc();
    gate_write(&sys).await?;

    // 凭据门：push 必带（计划 §4.3）——git push 对公开仓库也要认证
    let auth = match &body.auth {
        Some(a) if !a.is_null() => a.clone(),
        _ => {
            return Err(RfcError {
                code: -1,
                status: 401,
                message: "push 必带凭据（auth 块：{type:\"basic\",user,password} 或 \
                          {type:\"bearer\",token}）——git push 永远要求认证，公开仓库也不例外"
                    .into(),
                key: "REPO_AUTH_MISSING".into(),
            })
        }
    };

    // author 解析：body.author → body.committer → env；缺一即拒（PUSH_NO_AUTHOR）
    let (a_name, a_email) = resolve_person(
        body.author.as_ref(),
        &["GIT_AUTHOR_NAME", "SAP_GIT_AUTHOR_NAME"],
        &["GIT_AUTHOR_EMAIL", "SAP_GIT_AUTHOR_EMAIL"],
        &env_var,
    );
    let (c_name, c_email) = resolve_person(
        body.committer.as_ref(),
        &[
            "GIT_COMMITTER_NAME",
            "GIT_AUTHOR_NAME",
            "SAP_GIT_AUTHOR_NAME",
        ],
        &[
            "GIT_COMMITTER_EMAIL",
            "GIT_AUTHOR_EMAIL",
            "SAP_GIT_AUTHOR_EMAIL",
        ],
        &env_var,
    );
    let author_fallback_from_committer = a_name.is_empty() || a_email.is_empty();
    let (name, email) = if !author_fallback_from_committer {
        (a_name, a_email)
    } else if !c_name.is_empty() && !c_email.is_empty() {
        (c_name.clone(), c_email.clone())
    } else {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: "push 缺 author：body 传 author{name,email}，或部署侧设置 \
                      GIT_AUTHOR_NAME + GIT_AUTHOR_EMAIL（缺一不可）"
                .into(),
            key: "PUSH_NO_AUTHOR".into(),
        });
    };
    let committer = if !c_name.is_empty() && !c_email.is_empty() {
        json!({ "name": c_name, "email": c_email })
    } else {
        json!({ "name": name, "email": email })
    };

    // files: "changed"（缺省，stage_logic 机械翻译）或显式清单。字符串列表
    // （"src/foo.clas.abap" 形态）在此翻译成桥 ABI 的对象条目——path 取仓库
    // 相对目录部分（abapGit FULL 逻辑下本地文件在 /src/），filename 取文件名，
    // 动作缺省 add。对象清单原样透传，桥内校验动作。
    let files = match &body.files {
        None | Some(Value::Null) => json!("changed"),
        Some(Value::Array(items)) => {
            let mut translated = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    Value::String(s) => {
                        let s = s.trim_start_matches('/');
                        let (dir, filename) = match s.rsplit_once('/') {
                            Some((d, f)) => (format!("/{d}/"), f.to_string()),
                            None => ("/".to_string(), s.to_string()),
                        };
                        translated.push(json!({
                            "path": dir,
                            "filename": filename,
                            "action": "add",
                        }));
                    }
                    other => translated.push(other.clone()),
                }
            }
            Value::Array(translated)
        }
        Some(v) => v.clone(),
    };

    let payload = json!({
        "package": package,
        "message": body.message,
        "files": files,
        "author": { "name": name, "email": email },
        "committer": committer,
        "auth": auth,
    });
    let timeout = body.timeout_secs.unwrap_or(GIT_TIMEOUT_SECS);
    let mut out = call_op(&sys, "push", payload, timeout, false).await?;
    out["format"] = json!("sap-for-agents-repos/1");
    Ok(axum::Json(out).into_response())
}

// ========================================================================
// DELETE /api/repos/{package} —— 仅注销 repo（repo_delete，写：持久表删除）
// ========================================================================

pub(crate) async fn delete_handler(
    sap: Sap,
    axum::extract::Path(package): axum::extract::Path<String>,
) -> Result<axum::response::Response, RfcError> {
    let sys = sap.arc();
    gate_write(&sys).await?;
    let mut out = call_op(
        &sys,
        "repo_delete",
        json!({ "package": package }),
        60,
        false,
    )
    .await?;
    // 语义实测定论（§6 M1 验收，2026-12-08）：上游 repo_srv~delete 只删持久
    // 三表 + 收藏 + 内存清单——包内对象不动。objects_in_package 让残留显形。
    out["format"] = json!("sap-for-agents-repos/1");
    out["semantics"] = json!("repo deregistered only; objects in the package are untouched");
    if out
        .get("objects_in_package")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        > 0
    {
        out["note"] = json!(
            "包内仍有对象（objects_in_package>0）。要一并删除对象请自行清理包对象\
             （abapGit GUI 的 purge 语义网关刻意不暴露——计划 §4.1 明确不做）"
        );
    }
    Ok(axum::Json(out).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_person_body_block_wins() {
        let block = json!({"name": "Ada", "email": "ada@example.com"});
        let (n, e) = resolve_person(Some(&block), &["X_N"], &["X_E"], &|_| None);
        assert_eq!((n.as_str(), e.as_str()), ("Ada", "ada@example.com"));
    }

    #[test]
    fn resolve_person_env_fallback_and_missing_email() {
        // env 兜底（桩注入，不碰进程环境——见 resolve_person 注释）
        let lookup = |k: &str| match k {
            "X_N" => Some("Env N".into()),
            "X_E" => Some("env@example.com".into()),
            _ => None,
        };
        let (n, e) = resolve_person(None, &["X_N"], &["X_E"], &lookup);
        assert_eq!((n.as_str(), e.as_str()), ("Env N", "env@example.com"));
        // 缺 email → 两者都空（缺一即拒的 PUSH_NO_AUTHOR 语义在 handler 层）
        let partial = |k: &str| (k == "X_N").then(|| "Only Name".to_string());
        let (n, e) = resolve_person(None, &["X_N"], &["X_E"], &partial);
        assert_eq!(n.as_str(), "Only Name");
        assert!(e.is_empty());
    }
}

// ---- 域内子模块（v1.0.0 工程化整理）----
pub mod abapgit_xml;
pub mod bridge;
pub mod plugins;
pub mod repos_adt;
pub mod thin_plugins;
