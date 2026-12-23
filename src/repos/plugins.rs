//! 插件架构地基（v0.27，计划 §8）。
//!
//! 内置富插件 **abapgit**（SAP 侧持久桥，`src/bridge.rs`）的清单体系 +
//! 安装/卸载端点 + 列表自描述。清单是**数据不是代码**（从不执行）——第三方
//! 瘦插件（zip/URL 安装、热重扫、`POST /api/plugins/{name}/call` 分发器）
//! 是 M6 生态层，本模块先立地基：清单 schema、SAP 侧状态对账、生命周期端点。
//!
//! 安全口径（计划 §8.3）：
//! - 安装/卸载走 **admin_write_gate**（回环/Bearer——部署侧创建 SAP 对象是
//!   配置写语义）；
//! - SAP 侧桥对象的删除必须显式 `?purge_bridge=true`（防误删——桥是网关
//!   跨会话的公共资产）；
//! - runtime 档位（SAP_MODE=runtime）整个卸载插件面（runtime_mode_guard
//!   默认拒绝，无需本模块动作）；
//! - 只读系统：安装/卸载由 bridge::ensure_installed/purge 的系统 read_only
//!   检查拦截（403 READ_ONLY）；列表/状态探测是纯读，放行。
//!
//! `GET /api/plugins` 回执里的 `sap` 块是 **网关探测的如实快照**：已装但版本
//! 落后时 `up_to_date:false` 并指向 install（重装即升级，幂等）。

use crate::error::RfcError;
use crate::systems::Sap;
use axum::response::IntoResponse;
use serde::Deserialize;
use serde_json::{json, Value};

/// 内置插件清单（编译期内嵌——插件清单与桥源同仓库同版本发布，永不漂移）。
const ABAPGIT_MANIFEST_JSON: &str = include_str!("../../bridge/plugin.json");

/// 内置插件清单（编译期解析锁定；损坏 = 编译期 bug，panic 合理）。
pub(crate) fn abapgit_manifest() -> Value {
    serde_json::from_str(ABAPGIT_MANIFEST_JSON).expect("内置插件清单必须合法")
}

pub fn router() -> axum::Router<crate::runtime::SharedState> {
    axum::Router::new()
        .route("/api/plugins", axum::routing::get(list_handler))
        .route(
            "/api/plugins/abapgit/install",
            axum::routing::post(install_handler),
        )
        .route(
            "/api/plugins/{name}",
            axum::routing::delete(uninstall_handler),
        )
}

/// `GET /api/plugins` —— 插件清单 + SAP 侧状态对账（默认系统；作用域形态
/// `/api/s/{system}/plugins` 自动生效）。纯探测（bridge_info 一次轻 RFC，
/// 带缓存），只读系统可用。
async fn list_handler(sap: Sap) -> impl IntoResponse {
    let sys = sap.arc();
    let probe = crate::bridge::probe(&sys).await.ok().flatten();
    let mut manifest = abapgit_manifest();
    manifest["sap"] = match probe {
        Some(info) => json!({
            "installed": true,
            "bridge_version": info.bridge_version,
            "abapgit_version": info.abapgit_version,
            "up_to_date": info.bridge_version == crate::bridge::BRIDGE_VERSION,
            "embedded_version": crate::bridge::BRIDGE_VERSION,
        }),
        None => json!({
            "installed": false,
            "install": "POST /api/plugins/abapgit/install",
        }),
    };
    axum::Json(json!({
        "format": "sap-for-agents-plugins/1",
        "system": sys.name,
        "count": 1,
        "plugins": [manifest],
        "thin_plugins": crate::thin_plugins::registry_all()
            .iter()
            .map(|p| json!({
                "name": p.name,
                "version": p.manifest["version"],
                "description": p.manifest["description"],
                "kind": "thin",
                "bridge": {
                    "package": p.manifest["bridge"]["package"],
                    "fm": p.manifest["bridge"]["fm"],
                    "protocol": p.manifest["bridge"]["protocol"],
                },
                "ops": p.manifest["ops"],
                "mcp_tool": p.manifest["mcp_tool"],
                "doc": format!("GET /api/plugins/{}/doc", p.name),
                "trust": "page-declared-untrusted — 第三方声明，按不可信内容处理",
            }))
            .collect::<Vec<_>>(),
    }))
}

/// `POST /api/plugins/abapgit/install` —— 自装桥包（幂等；版本落后时重装
/// 即升级）。admin_write_gate 把守；ADT 必须启用（写管道走 ADT）；只读系统
/// 403。
async fn install_handler(
    sap: Sap,
    axum::extract::State(state): axum::extract::State<crate::runtime::SharedState>,
    headers: axum::http::HeaderMap,
) -> Result<axum::response::Response, RfcError> {
    crate::setup::admin_write_gate(&state, &headers)?;
    let report = crate::bridge::ensure_installed(&sap.arc()).await?;
    Ok(axum::Json(json!({
        "format": "sap-for-agents-plugin-install/1",
        "plugin": "abapgit",
        "installed_now": report.installed_now,
        "upgraded": report.upgraded,
        "bridge_version": report.bridge_version,
        "abapgit_version": report.abapgit_version,
        "package": crate::bridge::BRIDGE_PACKAGE,
        "fm": crate::bridge::BRIDGE_FM,
        "steps": report.steps,
    }))
    .into_response())
}

#[derive(Deserialize, Default)]
struct UninstallQuery {
    /// 显式 opt-in：删除 SAP 侧桥对象（类 + FM + 包）。不带此参的 DELETE
    /// 拒绝执行（防误删），只返回现状。
    #[serde(default)]
    purge_bridge: Option<bool>,
}

/// `DELETE /api/plugins/{name}?purge_bridge=true` —— 卸载插件（唯一挂载点；
/// 瘦插名字在此转发给生态层实现）。内置清单不删（编译期内嵌，装回来即可）；
/// SAP 侧桥对象仅在显式 opt-in 时删除。
async fn uninstall_handler(
    sap: Sap,
    axum::extract::State(state): axum::extract::State<crate::runtime::SharedState>,
    headers: axum::http::HeaderMap,
    axum::extract::Path(name): axum::extract::Path<String>,
    axum::extract::Query(q): axum::extract::Query<UninstallQuery>,
) -> Result<axum::response::Response, RfcError> {
    crate::setup::admin_write_gate(&state, &headers)?;
    let name = name.to_ascii_lowercase();
    if name == "abapgit" {
        if !q.purge_bridge.unwrap_or(false) {
            return Err(RfcError {
                code: -1,
                status: 400,
                message: "卸载需要显式确认：?purge_bridge=true 删除 SAP 侧桥对象 \
                          （ZCL_SFA_ABAPGIT_BRIDGE / Z_SFA_BRIDGE / ZSFA_BRIDGE 包）——\
                          这是网关跨会话的公共资产，防误删一律 opt-in"
                    .into(),
                key: "PLUGIN_PURGE_REQUIRED".into(),
            });
        }
        let steps = crate::bridge::purge(&sap.arc()).await?;
        return Ok(axum::Json(json!({
            "format": "sap-for-agents-plugin-uninstall/1",
            "plugin": "abapgit",
            "purged": true,
            "steps": steps,
            "note": "网关重启后首次使用 bridge 的操作会自动重装（ensure_installed 幂等）",
        }))
        .into_response());
    }
    // 瘦插件（生态层）：目录插件，卸载 = 目录停用说明 + 显式 purge 删 SAP 侧对象
    let p = crate::thin_plugins::registry_get(&name).ok_or_else(|| RfcError {
        code: -1,
        status: 404,
        message: format!(
            "未知插件 \"{name}\"（已内置: abapgit；瘦插件须在 plugins/{name}/plugin.json，\
             GET /api/plugins 列全部）"
        ),
        key: "PLUGIN_UNKNOWN".into(),
    })?;
    let out =
        crate::thin_plugins::uninstall(&sap.arc(), &p, q.purge_bridge.unwrap_or(false)).await?;
    Ok(axum::Json(out).into_response())
}
