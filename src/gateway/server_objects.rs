//! ABAP 对象写编排 handler domain（`/api/objects/**`：create/replace/source
//! 读写/meta/delete、批量动作与函数文档）。
//!
//! Split from `server.rs`（v0.25 优化：按域拆分 server_*.rs）。完整写编排
//! 流水线（状态会话 → LOCK → PUT → UNLOCK → activate）实现在
//! [`crate::objects`]，本模块只做 HTTP 面：路径解析、请求体校验、
//! `run_blocking` 调度与响应组装。

use crate::error::RfcError;
use crate::runtime::run_blocking;
use crate::systems::{Sap, SystemHandle};
use axum::Json;
use std::sync::Arc;

// ========================================================================
// ABAP 对象写入（/api/objects/**，端点 ⑫~⑭）
// ========================================================================

/// 解析 `/api/objects/{type}/{name...}/{action}` 通配路径。
/// name 可含 `/`（命名空间对象，如 `/UI5/CL_X`）；action 取最后一段。
/// `action_optional` 为 true 时（DELETE 语义）允许无 action 段：全部视为对象名。
pub(crate) fn split_object_path_opts(
    path: &str,
    action_optional: bool,
) -> Result<(crate::objects::ObjectType, String, &'static str), RfcError> {
    let bad = |msg: &str| RfcError {
        code: -1,
        status: 400,
        message: format!("对象路径非法（{}）: {}", msg, path),
        key: "OBJECT_PATH_INVALID".into(),
    };
    let (type_seg, rest) = path.split_once('/').ok_or_else(|| bad("缺少类型段"))?;
    let obj_type = crate::objects::ObjectType::parse(type_seg)
        .ok_or_else(|| bad("类型须为 prog/incl/class/intf/func/fugr/cds/tabl/stru/package"))?;
    // action_optional（DELETE 语义）：整个 rest 都是对象名；误带的 action 尾段剥掉
    let (name, action) = if action_optional {
        let name = match rest.rsplit_once('/') {
            Some((n, "source" | "replace" | "syntax" | "create" | "delete")) => n,
            _ => rest,
        };
        (name, "")
    } else {
        let (mut n, a) = rest.rsplit_once('/').ok_or_else(|| bad("缺少动作段"))?;
        let act = match a {
            "source" => "source",
            "meta" => "meta",
            "replace" => "replace",
            "syntax" => "syntax",
            "create" => "create",
            "messages" => "messages",
            "publish" => "publish",
            // v1.0.0 折叠进通配的参数形态端点（matchit 与 {*path} 冲突）
            "test-include" => "test-include",
            "symbols" | "selections" | "headings" => {
                // PUT textelements/{category}：剥到倒数第二段 textelements
                match n.rsplit_once('/') {
                    Some((n2, "textelements")) => {
                        n = n2;
                        "textelements_cat"
                    }
                    _ => {
                        return Err(bad(
                            "textelements 动作须为 {type}/{name}/textelements/{symbols|selections|headings}",
                        ))
                    }
                }
            }
            method_name => {
                // PUT methods/{method}：剥到倒数第二段 methods
                match n.rsplit_once('/') {
                    Some((n2, "methods")) => {
                        if method_name.is_empty() {
                            return Err(bad("方法名缺失"));
                        }
                        n = n2;
                        "method_put"
                    }
                    _ => {
                        return Err(bad(
                            "动作须为 source/meta/replace/syntax/create/messages/publish/\
                             test-include/textelements/{cat}/methods/{m}",
                        ))
                    }
                }
            }
        };
        (n, act)
    };
    if name.is_empty() || name.len() > 60 {
        return Err(bad("对象名为空/超长"));
    }
    // 允许整体以 / 开头（命名空间），但不允许内部空段（/UI5//X）
    let has_empty_inner = name
        .strip_prefix('/')
        .map(|r| r.split('/').any(|s| s.is_empty()))
        .unwrap_or_else(|| name.split('/').any(|s| s.is_empty()));
    if name.is_empty() || has_empty_inner {
        return Err(bad("对象名含空段"));
    }
    if name.chars().any(|c| c.is_control()) || name.contains("..") {
        return Err(bad("对象名含控制字符或 .."));
    }
    Ok((obj_type, name.to_string(), action))
}
/// 解析带动作段的路径（GET/PUT/POST 共用）。
pub(crate) fn split_object_path(
    path: &str,
) -> Result<(crate::objects::ObjectType, String, &'static str), RfcError> {
    split_object_path_opts(path, false)
}

/// 对象名宽松校验（类/程序名长于 FM 名上限，不走 validate_func_name）。
pub(crate) fn validate_object_name(name: &str) -> Result<(), RfcError> {
    if name.is_empty() || name.len() > 60 {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: format!("对象名为空或超过 60 字符: {}", name),
            key: "OBJECT_NAME_INVALID".into(),
        });
    }
    Ok(())
}

/// 函数对象的组名解析：显式给出优先，否则经 RFC_FUNCTION_SEARCH 反解；
/// 搜索不命中时以 ENLFDIR 兜底（v1.0.x）。
///
/// RFC_FUNCTION_SEARCH **只列 remote-callable FM**（语义边界，实证：标准非
/// remote 的 REUSE_ALV_GRID_DISPLAY 也搜不到）——普通业务 FM / 未 RFC 化的
/// 壳函数不在结果里，组解析误答 FUNCTION_GROUP_NOT_FOUND，meta 随之对存在
/// 的函数误报 `exists:false`。ENLFDIR 的 FM→AREA 映射对所有 FM 可见（池化
/// 表，RFC_READ_TABLE 拒读，走 ADT 数据预览通道）。
pub(crate) async fn resolve_group_if_needed(
    sys: &Arc<SystemHandle>,
    obj_type: crate::objects::ObjectType,
    name: &str,
    group_hint: Option<String>,
) -> Result<String, RfcError> {
    use crate::objects::ObjectType;
    if obj_type != ObjectType::Function {
        return Ok(String::new());
    }
    if let Some(g) = group_hint.filter(|g| !g.trim().is_empty()) {
        return Ok(g.trim().to_uppercase());
    }
    let lookup = name.to_string();
    let rg_sys = Arc::clone(sys);
    match run_blocking(Arc::clone(sys), move |conn| {
        crate::discovery::resolve_function_group(&rg_sys.meta, conn, &lookup)
    })
    .await
    {
        Ok(g) => Ok(g),
        Err(rfc_err) => {
            // 兜底失败时回原错误（两层失败都如实可见，不吞第一层语义）
            enlfdir_group_fallback(sys, name).await.map_err(|_| rfc_err)
        }
    }
}

/// ENLFDIR 兜底：`select area from enlfdir where funcname = '<FM>'` → 组名。
async fn enlfdir_group_fallback(sys: &Arc<SystemHandle>, name: &str) -> Result<String, RfcError> {
    let adt = sys.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
    let upper = name.trim().to_uppercase();
    let sql = format!(
        "select area from enlfdir where funcname = '{}'",
        crate::explore::sql_quote_lit(&upper)
    );
    let rows = crate::explore::internal_osql_rows(adt, &sql, 2).await?;
    rows.first()
        .and_then(|m| m.get("AREA"))
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_uppercase())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| RfcError {
            code: -1,
            status: 404,
            message: format!("ENLFDIR 中无函数 {name} 的组登记（对象不存在）"),
            key: "FUNCTION_GROUP_NOT_FOUND".into(),
        })
}

/// PUT /api/objects/{type}/{name}/source 的请求体。
#[derive(serde::Deserialize)]
pub(crate) struct ObjectWriteBody {
    /// 全量源码（必填）
    source: String,
    /// 传输请求号（可选；未给时复用对象已绑定的请求）
    #[serde(default)]
    transport: Option<String>,
    /// 写后是否激活（默认 true）
    #[serde(default = "default_true")]
    activate: bool,
    /// 函数对象的组名（可选，缺省自动反解）
    #[serde(default)]
    group: Option<String>,
    /// 对象不存在时自动创建壳再写（默认 false）。丝滑写入的推荐方式：
    /// 新对象首次写入带上 create:true + description。
    #[serde(default)]
    create: Option<bool>,
    /// 自动创建时的对象描述（title；create:true 时必填）。
    /// func 普通写入（无 create）时另作描述后补用：同锁元数据 PUT 更新
    /// adtcore:description；其他类型普通写入带 description → 400
    /// （该类型描述仅创建时写入）
    #[serde(default)]
    description: Option<String>,
    /// 自动创建时的开发包（默认 $TMP；package 类型时为父包）
    #[serde(default)]
    devclass: Option<String>,
    /// 函数模块写后设为 remote-enabled（processingType=rfc；仅 func）
    #[serde(default)]
    rfc_enabled: Option<bool>,
    /// 接口文档（Markdown，仅 func）：随代码存入注册表条目、流入 OpenAPI 目录
    #[serde(default)]
    doc: Option<String>,
    /// 源码资源变体（仅 class）：`"testclasses"` = 本地测试类包含
    /// （PUT oo/classes/{名}/includes/testclasses），缺省 = source/main
    #[serde(default)]
    include: Option<String>,
    /// 当源码与当前版本完全一致时，强制追加注释标记并写入以触发 SAP 重新生成 load（默认 false）
    #[serde(default)]
    force_regen: bool,
    /// 写后回读 `?version=active` 源码核对活动版是否与写入内容一致（默认 false）
    #[serde(default)]
    verify: bool,
}

pub(crate) fn default_true() -> bool {
    true
}

/// ⑫ `PUT /api/objects/{type}/{name}/source` 或 `PUT /api/objects/msag/{name}/messages`。
/// 网关内编排「锁 → PUT → 解锁 → 激活」，lockHandle 不出请求；
/// 激活失败是逻辑结果（HTTP 200 + activation.messages），不是传输错误。
pub(crate) async fn object_write_handler(
    sap: Sap,
    axum::extract::Path(path): axum::extract::Path<String>,
    req: Result<Json<serde_json::Value>, axum::extract::rejection::JsonRejection>,
) -> Result<Json<serde_json::Value>, RfcError> {
    let (obj_type, name, action) = split_object_path(&path)?;
    validate_object_name(&name)?;
    let Json(raw) = req.map_err(|r| RfcError {
        code: -1,
        status: r.status().as_u16(),
        message: r.body_text(),
        key: "JSON_INVALID".into(),
    })?;
    if action == "messages" {
        if obj_type != crate::objects::ObjectType::Msag {
            return Err(RfcError {
                code: -1,
                status: 400,
                message: "/messages 仅支持 msag（消息类）".into(),
                key: "METHOD_ACTION_MISMATCH".into(),
            });
        }
        #[derive(serde::Deserialize)]
        struct MsagWriteBody {
            messages: Vec<crate::objects::MessageEntry>,
            #[serde(default)]
            description: Option<String>,
            #[serde(default)]
            transport: Option<String>,
        }
        let body: MsagWriteBody = serde_json::from_value(raw).map_err(|e| RfcError {
            code: -1,
            status: 400,
            message: format!(
                "messages 字段非法（需为 [{{number, text, self_explanatory?}}]）: {e}"
            ),
            key: "JSON_INVALID".into(),
        })?;
        let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
        let out = crate::objects::write_message_class(
            adt,
            &name,
            &body.messages,
            body.description.as_deref(),
            body.transport.as_deref(),
        )
        .await?;
        return Ok(Json(out));
    }
    // ---- v1.0.0 折叠进通配的参数形态端点（matchit 与 {*path} 冲突）----
    // PUT class/{name}/methods/{method} —— 方法块替换（body-only 自动包尾）
    if action == "method_put" {
        let method = path
            .rsplit_once('/')
            .map(|(_, m)| m.to_string())
            .unwrap_or_default();
        let body: crate::method_source::MethodPutBody =
            serde_json::from_value(raw).map_err(|e| RfcError {
                code: -1,
                status: 400,
                message: format!("请求体字段非法（source|body 二选一必填）: {e}"),
                key: "JSON_INVALID".into(),
            })?;
        return crate::method_source::put_method_handler(
            sap,
            axum::extract::Path((name, method)),
            Json(body),
        )
        .await;
    }
    // PUT {type}/{name}/textelements/{category} —— GUI text 覆盖写
    if action == "textelements_cat" {
        let category = path
            .rsplit_once('/')
            .map(|(_, c)| c.to_string())
            .unwrap_or_default();
        let body: crate::compact_endpoints::TextelementsPutBody = serde_json::from_value(raw)
            .map_err(|e| RfcError {
                code: -1,
                status: 400,
                message: format!("请求体字段非法: {e}"),
                key: "JSON_INVALID".into(),
            })?;
        return crate::compact_endpoints::textelements_put_handler(
            sap,
            axum::extract::Path((obj_type.api_name().to_string(), name, category)),
            Json(body),
        )
        .await;
    }
    if action != "source" {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: format!(
                "PUT 仅支持 /source 与 msag 的 /messages；/{} 请用 POST",
                action
            ),
            key: "METHOD_ACTION_MISMATCH".into(),
        });
    }
    let body: ObjectWriteBody = serde_json::from_value(raw).map_err(|e| RfcError {
        code: -1,
        status: 400,
        message: format!("请求体字段非法（source 必填）: {e}"),
        key: "JSON_INVALID".into(),
    })?;
    if body.source.trim().is_empty() {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: "source 不能为空".into(),
            key: "SOURCE_EMPTY".into(),
        });
    }
    let sys = sap.arc();
    let group = resolve_group_if_needed(&sys, obj_type, &name, body.group.clone()).await?;
    let rfc = body.rfc_enabled.unwrap_or(false);
    let desc_given = body
        .description
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    // 描述后补通道：仅 func（同锁元数据 PUT）。create:true 时描述由建壳消费，
    // 不再重复更新；其他类型普通写入带 description = 字段误用，明确拒绝
    let fm_desc =
        if obj_type == crate::objects::ObjectType::Function && !body.create.unwrap_or(false) {
            desc_given
        } else {
            None
        };
    if desc_given.is_some() && !body.create.unwrap_or(false) && fm_desc.is_none() {
        return Err(RfcError {
            code: -1,
            status: 400,
            message: format!(
                "description 仅在 create:true（自动建壳）或 func 写入（描述后补）时可用——{} 的描述只在创建时写入",
                obj_type.api_name()
            ),
            key: "DESCRIPTION_UPDATE_UNSUPPORTED".into(),
        });
    }
    let mut source_to_write = body.source.clone();

    // P0-3：no-op PUT 检测（仅常规主源码写入且非 rfc_enabled 切换时检查）
    if body.include.is_none() && !rfc {
        if let Some(adt) = sys.adt.as_ref() {
            if let Ok(current) =
                crate::objects::read_current_source(adt, obj_type, &name, &group).await
            {
                if crate::objects::sources_equivalent(&current, &source_to_write) {
                    if !body.force_regen {
                        return Ok(Json(serde_json::json!({
                            "type": obj_type.api_name(),
                            "name": name.trim().to_uppercase(),
                            "written": false,
                            "noop": true,
                            "hint": "源码与当前版本完全一致，已跳过无意义 PUT（SAP 对相同源码不会重新生成 load）；若需强制重新生成，请传 force_regen: true"
                        })));
                    }
                    source_to_write =
                        crate::objects::inject_regen_marker(&source_to_write, obj_type);
                }
            }
        }
    }

    let outcome = match crate::objects::write_object_source_in(
        &sys,
        obj_type,
        &name,
        &group,
        &source_to_write,
        body.transport.as_deref(),
        body.activate,
        rfc,
        body.doc.as_deref(),
        body.include.as_deref(),
        true,
        fm_desc,
    )
    .await
    {
        Ok(o) => o,
        Err(e) if body.create.unwrap_or(false) && crate::objects::is_object_not_exist(&e) => {
            // 对象不存在且允许创建：建壳后重试一次写入
            let spec = crate::objects::CreateSpec {
                description: body.description.clone().unwrap_or_default(),
                devclass: body.devclass.clone().unwrap_or_default(),
                transport: body.transport.clone(),
                software_component: None,
            };
            crate::objects::create_object(&sys, obj_type, &name, &group, &spec).await?;
            crate::objects::write_object_source_in(
                &sys,
                obj_type,
                &name,
                &group,
                &source_to_write,
                body.transport.as_deref(),
                body.activate,
                rfc,
                body.doc.as_deref(),
                body.include.as_deref(),
                true,
                fm_desc,
            )
            .await?
        }
        Err(e) => return Err(e),
    };
    crate::objects::drain_pool_after_write(&sys, obj_type);
    let mut val = serde_json::to_value(outcome).unwrap_or_default();
    if body.verify && body.include.is_none() {
        if let Some(adt) = sys.adt.as_ref() {
            let v = crate::objects::verify_active_source(
                adt,
                obj_type,
                &name,
                &group,
                &source_to_write,
            )
            .await;
            if let Some(obj) = val.as_object_mut() {
                obj.insert("verified".to_string(), v);
            }
        }
    }
    Ok(Json(val))
}

/// 解析 GET /api/objects/{type}/{name}/{action}[/{sub}]：
/// 支持 `source` / `meta` / `where-used` / `outline` / `hierarchy` / `versions` / `diff`
/// 以及两段式 `versions/{id}`（兼容带 `/NS/` 命名空间的对象名）。
pub(crate) fn split_object_get_path(
    path: &str,
) -> Result<
    (
        crate::objects::ObjectType,
        String,
        &'static str,
        Option<String>,
    ),
    RfcError,
> {
    let bad = |msg: &str| RfcError {
        code: -1,
        status: 400,
        message: format!("对象路径格式错误（期望 {{type}}/{{name}}/{{action}}）: {msg}"),
        key: "OBJECT_PATH_INVALID".into(),
    };
    let (type_seg, rest) = path.split_once('/').ok_or_else(|| bad("缺少类型段"))?;
    let obj_type = crate::objects::ObjectType::parse(type_seg)
        .ok_or_else(|| bad("类型须为 prog/incl/class/intf/func/fugr/cds/tabl/stru/package"))?;

    let (name, action, sub) = if let Some((prefix, last)) = rest.rsplit_once('/') {
        match last {
            "source" => (prefix, "source", None),
            "meta" => (prefix, "meta", None),
            "where-used" => (prefix, "where-used", None),
            "outline" => (prefix, "outline", None),
            "hierarchy" => (prefix, "hierarchy", None),
            "context" => (prefix, "context", None),
            "messages" => (prefix, "messages", None),
            "versions" => (prefix, "versions", None),
            "diff" => (prefix, "diff", None),
            // v1.0.0 折叠进通配的参数形态端点（matchit 与 {*path} 冲突）
            "main-programs" => (prefix, "main-programs", None),
            "includes" => (prefix, "includes", None),
            "details" => (prefix, "srvb-details", None),
            ver_id => {
                // 两段式 versions/{id}：剥离倒数第二段 "versions"
                if let Some((obj_name, "versions")) = prefix.rsplit_once('/') {
                    if ver_id.is_empty()
                        || ver_id.contains("..")
                        || ver_id.chars().any(|c| c.is_control())
                    {
                        return Err(bad("版本号非法"));
                    }
                    (obj_name, "version_source", Some(ver_id.to_string()))
                } else if let Some((obj_name, "textelements")) = prefix.rsplit_once('/') {
                    // textelements/{category}：symbols | selections | headings
                    (obj_name, "textelements", Some(ver_id.to_string()))
                } else if let Some((obj_name, "methods")) = prefix.rsplit_once('/') {
                    // methods/{method}：METHOD…ENDMETHOD 切片
                    (obj_name, "method_get", Some(ver_id.to_string()))
                } else {
                    return Err(bad(
                        "GET 动作须为 source/meta/where-used/outline/hierarchy/versions[/id]/\
                         main-programs/includes/textelements/{cat}/methods/{m}/details",
                    ));
                }
            }
        }
    } else {
        return Err(bad("缺少动作段"));
    };

    if name.is_empty() || name.len() > 60 {
        return Err(bad("对象名为空/超长"));
    }
    let has_empty_inner = name
        .strip_prefix('/')
        .map(|r| r.split('/').any(|s| s.is_empty()))
        .unwrap_or_else(|| name.split('/').any(|s| s.is_empty()));
    if name.is_empty() || has_empty_inner {
        return Err(bad("对象名含空段"));
    }
    if name.chars().any(|c| c.is_control()) || name.contains("..") {
        return Err(bad("对象名含控制字符或 .."));
    }
    Ok((obj_type, name.to_string(), action, sub))
}

/// GET /api/objects/{type}/{name}/{action}[/{id}] —— 只读动词统一分发：
/// - `/source`      —— 读对象源码（ADT 通道，原文大小写）
/// - `/meta`        —— 存在性/锁/active/changed_by 一次往返
/// - `/where-used`  —— 全对象 Where-Used（ADT usageReferences 两步 POST）
/// - `/outline`     —— 对象结构大纲（objectstructure 嵌套树 + 行号）
/// - `/hierarchy`   —— 类/接口继承树（supertypes/subtypes）
/// - `/versions`    —— 源码版本历史列表
/// - `/versions/{id}` —— 读取指定历史版本源码
/// - `/diff`        —— 两版本间统一 diff（?from=&to=&context=）
pub(crate) async fn object_get_handler(
    sap: Sap,
    axum::extract::Path(path): axum::extract::Path<String>,
    axum::extract::Query(q): axum::extract::Query<ObjectMetaQuery>,
) -> Result<Json<serde_json::Value>, RfcError> {
    let (obj_type, name, action, sub) = split_object_get_path(&path)?;
    validate_object_name(&name)?;
    match action {
        // 元数据动词：存在性/锁/active/changed_by 一次往返（package 也开放）
        "meta" => {
            let v = crate::export::read_object_meta(sap.arc(), obj_type, &name, q.group).await?;
            Ok(Json(v))
        }
        // ---- v1.0.0 折叠进通配的参数形态端点（matchit 与 {*path} 冲突）----
        // GET {type}/{name}/main-programs —— 程序的 main programs
        "main-programs" => {
            crate::compact_endpoints::main_programs_handler(
                sap,
                axum::extract::Path((obj_type.api_name().to_string(), name)),
            )
            .await
        }
        // GET class/{name}/includes —— 类 include 变体清单
        "includes" => crate::method_source::includes_handler(sap, axum::extract::Path(name)).await,
        // GET class/{name}/methods/{method} —— METHOD…ENDMETHOD 切片
        "method_get" => {
            let mq = crate::method_source::MethodQuery {
                include: q.include.clone(),
                version: q.version.clone(),
                in_class: q.group.clone(),
            };
            crate::method_source::get_method_handler(
                sap,
                axum::extract::Path((name, sub.unwrap_or_default())),
                axum::extract::Query(mq),
            )
            .await
        }
        // GET {type}/{name}/textelements/{category} —— GUI text 清单
        "textelements" => {
            crate::compact_endpoints::textelements_handler(
                sap,
                axum::extract::Path((
                    obj_type.api_name().to_string(),
                    name,
                    sub.unwrap_or_default(),
                )),
            )
            .await
        }
        // GET srvb/{name}/details —— 绑定详情 + V4 serviceGroup
        "srvb-details" => {
            crate::rapgen::binding_details_handler(sap, axum::extract::Path(name)).await
        }
        "source" => {
            if !obj_type.has_source() {
                return Err(RfcError {
                    code: -1,
                    status: 400,
                    message: "该对象类型无源码资源（package 只有元数据）".into(),
                    key: "NO_SOURCE_RESOURCE".into(),
                });
            }
            let sys = sap.arc();
            let group = resolve_group_if_needed(&sys, obj_type, &name, q.group).await?;
            let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
            let source = crate::objects::read_current_source(adt, obj_type, &name, &group).await?;
            Ok(Json(serde_json::json!({
                "type": obj_type.api_name(),
                "name": name.trim().to_uppercase(),
                "group": (obj_type.needs_group() && !group.is_empty()).then(|| group.to_uppercase()),
                "count": source.split('\n').count(),
                "lines": source.split('\n').map(str::to_string).collect::<Vec<_>>(),
                "source": source,
                "source_via": "adt",
            })))
        }
        "where-used" => {
            let sys = sap.arc();
            let group = resolve_group_if_needed(&sys, obj_type, &name, q.group).await?;
            let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
            let v = crate::navigate::object_where_used(adt, obj_type, &name, &group, q.max).await?;
            Ok(Json(v))
        }
        "outline" => {
            let sys = sap.arc();
            let group = resolve_group_if_needed(&sys, obj_type, &name, q.group).await?;
            let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
            let v =
                crate::navigate::object_outline(adt, obj_type, &name, &group, q.version.as_deref())
                    .await?;
            Ok(Json(v))
        }
        "hierarchy" => {
            let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
            let v = crate::navigate::object_hierarchy(adt, obj_type, &name, q.direction.as_deref())
                .await?;
            Ok(Json(v))
        }
        "context" => {
            let sys = sap.arc();
            let group = resolve_group_if_needed(&sys, obj_type, &name, q.group).await?;
            let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
            let v = crate::navigate::object_context(
                adt,
                obj_type,
                &name,
                &group,
                q.max_deps,
                q.include_standard.unwrap_or(false),
            )
            .await?;
            Ok(Json(v))
        }
        "messages" => {
            if obj_type != crate::objects::ObjectType::Msag {
                return Err(RfcError {
                    code: -1,
                    status: 400,
                    message: "/messages 仅支持 msag（消息类）".into(),
                    key: "METHOD_ACTION_MISMATCH".into(),
                });
            }
            let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
            let v = crate::objects::read_message_class(adt, &name).await?;
            Ok(Json(v))
        }
        "versions" => {
            let sys = sap.arc();
            let group = resolve_group_if_needed(&sys, obj_type, &name, q.group).await?;
            let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
            let v = crate::navigate::object_versions_list(
                adt,
                obj_type,
                &name,
                &group,
                q.include.as_deref(),
            )
            .await?;
            Ok(Json(v))
        }
        "version_source" => {
            let ver_id = sub.as_deref().unwrap_or("");
            let sys = sap.arc();
            let group = resolve_group_if_needed(&sys, obj_type, &name, q.group).await?;
            let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
            let v = crate::navigate::object_version_source(
                adt,
                obj_type,
                &name,
                &group,
                ver_id,
                q.include.as_deref(),
            )
            .await?;
            Ok(Json(v))
        }
        "diff" => {
            let sys = sap.arc();
            let group = resolve_group_if_needed(&sys, obj_type, &name, q.group).await?;
            let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
            let v = crate::navigate::object_version_diff(crate::navigate::VersionDiffSpec {
                adt,
                obj_type,
                name: &name,
                group: &group,
                include: q.include.as_deref(),
                from_sel: q.from.as_deref(),
                to_sel: q.to.as_deref(),
                context: q.context.unwrap_or(3),
            })
            .await?;
            Ok(Json(v))
        }
        _ => Err(RfcError {
            code: -1,
            status: 400,
            message:
                "GET 仅支持 /source /meta /where-used /outline /hierarchy /versions[/{id}] /diff"
                    .into(),
            key: "METHOD_ACTION_MISMATCH".into(),
        }),
    }
}

/// GET /api/objects/{type}/{name}/... 的查询参数。
#[derive(serde::Deserialize, Default)]
pub(crate) struct ObjectMetaQuery {
    /// func 的组名提示（缺省自动反解）
    #[serde(default)]
    group: Option<String>,
    /// /where-used 条数上限（默认 200，上限 2000）
    #[serde(default)]
    max: Option<usize>,
    /// /outline 版本：active(默认) | inactive
    #[serde(default)]
    version: Option<String>,
    /// /hierarchy 方向：both(默认) | supertypes | subtypes
    #[serde(default)]
    direction: Option<String>,
    /// /versions 类的 include 选择：main(默认) | definitions | implementations | testclasses | macros
    #[serde(default)]
    include: Option<String>,
    /// /context 最多拉取依赖数（默认 12，上限 30）
    #[serde(default)]
    max_deps: Option<usize>,
    /// /context 是否包含标准对象（CL_/IF_/CX_/BAPI*，默认 false 只聚焦 Z*/Y*）
    #[serde(default)]
    include_standard: Option<bool>,
    /// /diff 的 from 选择器（版本 id/传输号子串/索引；缺省 = 次新）
    #[serde(default)]
    from: Option<String>,
    /// /diff 的 to 选择器（缺省 = 最新）
    #[serde(default)]
    to: Option<String>,
    /// /diff 上下文行数（默认 3，0–20）
    #[serde(default)]
    context: Option<usize>,
}

/// DELETE /api/objects/{type}/{name}[?group=&transport=] —— 删除对象。
/// 锁 → DELETE → 弃会话（删除消耗锁柄）；函数组删除连带其函数模块。
pub(crate) async fn object_delete_handler(
    sap: Sap,
    axum::extract::Path(path): axum::extract::Path<String>,
    axum::extract::Query(q): axum::extract::Query<ObjectDeleteQuery>,
) -> Result<Json<serde_json::Value>, RfcError> {
    // 特判 DELETE /api/objects/srvb/{name}/publish —— 取消发布 Service Binding（不删除对象本身）
    if let Ok((crate::objects::ObjectType::Srvb, srvb_name, "publish")) = split_object_path(&path) {
        validate_object_name(&srvb_name)?;
        let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
        let out = crate::objects::publish_service_binding(adt, &srvb_name, false).await?;
        return Ok(Json(out));
    }
    let (obj_type, name, _action) = split_object_path_opts(&path, true)?;
    validate_object_name(&name)?;
    let sys = sap.arc();
    let group = resolve_group_if_needed(&sys, obj_type, &name, q.group).await?;
    let outcome =
        crate::objects::delete_object(&sys, obj_type, &name, &group, q.transport.as_deref())
            .await?;
    crate::objects::drain_pool_after_write(&sys, obj_type);
    Ok(Json(serde_json::to_value(outcome).unwrap_or_default()))
}

/// DELETE /api/objects/** 的查询参数。
#[derive(serde::Deserialize)]
pub(crate) struct ObjectDeleteQuery {
    #[serde(default)]
    group: Option<String>,
    #[serde(default)]
    transport: Option<String>,
}

/// POST /api/objects/{type}/{name}/replace、/syntax、/create、/publish 的分发。
pub(crate) async fn object_post_handler(
    sap: Sap,
    axum::extract::Path(path): axum::extract::Path<String>,
    body_bytes: axum::body::Bytes,
) -> Result<Json<serde_json::Value>, RfcError> {
    let (obj_type, name, action) = split_object_path(&path)?;
    validate_object_name(&name)?;
    if action == "publish" {
        if obj_type != crate::objects::ObjectType::Srvb {
            return Err(RfcError {
                code: -1,
                status: 400,
                message: "/publish 仅支持 srvb（RAP Service Binding）".into(),
                key: "METHOD_ACTION_MISMATCH".into(),
            });
        }
        let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
        let out = crate::objects::publish_service_binding(adt, &name, true).await?;
        return Ok(Json(out));
    }
    // v1.0.0 折叠进通配：POST class/{name}/test-include —— 测试类 include 创建
    if action == "test-include" {
        let body: Option<axum::Json<crate::compact_endpoints::TestIncludeBody>> = if body_bytes
            .is_empty()
        {
            None
        } else {
            match serde_json::from_slice::<crate::compact_endpoints::TestIncludeBody>(&body_bytes) {
                Ok(b) => Some(axum::Json(b)),
                Err(e) => {
                    return Err(RfcError {
                        code: -1,
                        status: 400,
                        message: format!("请求体不是合法 JSON: {e}"),
                        key: "JSON_INVALID".into(),
                    });
                }
            }
        };
        return crate::compact_endpoints::test_include_handler(
            sap,
            axum::extract::Path(name),
            body,
        )
        .await;
    }
    let raw: serde_json::Value = serde_json::from_slice(&body_bytes).map_err(|e| RfcError {
        code: -1,
        status: 400,
        message: format!("请求体不是合法 JSON: {e}"),
        key: "JSON_INVALID".into(),
    })?;
    let group_hint = raw
        .get("group")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let sys = sap.arc();
    let group = resolve_group_if_needed(&sys, obj_type, &name, group_hint).await?;

    match action {
        // ⑬ AI 编辑形态：唯一匹配查找替换后走写入编排
        "replace" => {
            let body: ObjectReplaceBody = serde_json::from_value(raw).map_err(|e| RfcError {
                code: -1,
                status: 400,
                message: format!("请求体字段非法（old_string/new_string 必填）: {}", e),
                key: "JSON_INVALID".into(),
            })?;
            let desc_given = body
                .description
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            // 描述后补通道（同 PUT source）：仅 func；create:true 时描述由建壳消费
            let fm_desc = if obj_type == crate::objects::ObjectType::Function
                && !body.create.unwrap_or(false)
            {
                desc_given
            } else {
                None
            };
            if desc_given.is_some() && !body.create.unwrap_or(false) && fm_desc.is_none() {
                return Err(RfcError {
                    code: -1,
                    status: 400,
                    message: format!(
                        "description 仅在 create:true（自动建壳）或 func 写入（描述后补）时可用——{} 的描述只在创建时写入",
                        obj_type.api_name()
                    ),
                    key: "DESCRIPTION_UPDATE_UNSUPPORTED".into(),
                });
            }
            let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
            let current = match crate::objects::read_current_source(adt, obj_type, &name, &group)
                .await
            {
                Ok(c) => c,
                Err(e)
                    if body.create.unwrap_or(false) && crate::objects::is_object_not_exist(&e) =>
                {
                    // 对象不存在且允许创建：建壳，从空源码开始（new_string 即初始内容）
                    let spec = crate::objects::CreateSpec {
                        description: body.description.clone().unwrap_or_default(),
                        devclass: body.devclass.clone().unwrap_or_default(),
                        transport: body.transport.clone(),
                        software_component: None,
                    };
                    crate::objects::create_object(&sys, obj_type, &name, &group, &spec).await?;
                    String::new()
                }
                Err(e) => return Err(e),
            };
            let updated =
                crate::objects::find_and_replace(&current, &body.old_string, &body.new_string)
                    .map_err(|m| RfcError {
                        code: -1,
                        status: 400,
                        message: m,
                        key: "REPLACE_FAILED".into(),
                    })?;
            if updated == current {
                return Err(RfcError {
                    code: -1,
                    status: 400,
                    message: "替换后内容与原文相同".into(),
                    key: "REPLACE_NO_CHANGE".into(),
                });
            }
            let outcome = crate::objects::write_object_source(
                &sys,
                obj_type,
                &name,
                &group,
                &updated,
                body.transport.as_deref(),
                body.activate,
                body.rfc_enabled.unwrap_or(false),
                body.doc.as_deref(),
                true,
                fm_desc,
            )
            .await?;
            crate::objects::drain_pool_after_write(&sys, obj_type);
            let mut v = serde_json::to_value(&outcome).unwrap_or_default();
            v["replaced"] = serde_json::json!(true);
            Ok(Json(v))
        }
        // ⑭ 语法检查（不写库：源码内嵌提交）
        "create" => {
            // ⓯ 创建对象壳（ADT-first，prog/func 带 RFC 回退），可选顺带首版源码写入+激活
            let description = raw
                .get("description")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let devclass = raw
                .get("devclass")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let transport = raw
                .get("transport")
                .and_then(|v| v.as_str())
                .map(String::from);
            let software_component = raw
                .get("software_component")
                .and_then(|v| v.as_str())
                .map(String::from);
            let activate = raw
                .get("activate")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            // SRVB（RAP Service Binding）走专用元数据创建契约（必填 service_definition）
            if obj_type == crate::objects::ObjectType::Srvb {
                let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
                let srvb_spec = crate::objects::SrvbCreateSpec {
                    description,
                    devclass,
                    transport,
                    service_definition: raw
                        .get("service_definition")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    binding_type: raw
                        .get("binding_type")
                        .and_then(|v| v.as_str())
                        .unwrap_or("ODATA")
                        .to_string(),
                    binding_version: raw
                        .get("binding_version")
                        .and_then(|v| v.as_str())
                        .unwrap_or("V4")
                        .to_string(),
                    binding_category: raw
                        .get("binding_category")
                        .and_then(|v| v.as_str())
                        .unwrap_or("0")
                        .to_string(),
                };
                let out =
                    crate::objects::create_srvb_object(adt, &name, &srvb_spec, activate).await?;
                return Ok(Json(out));
            }
            let spec = crate::objects::CreateSpec {
                description: description.clone(),
                devclass,
                transport: transport.clone(),
                software_component,
            };
            // 返回 true = $TMP 空描述被回落为对象名（透传给响应，AI 可自查）
            let desc_defaulted =
                crate::objects::create_object(&sys, obj_type, &name, &group, &spec).await?;
            // MSAG：若同时传入 messages 数组，一步到位写入初始消息条目
            if obj_type == crate::objects::ObjectType::Msag {
                let mut v = serde_json::json!({
                    "created": true,
                    "type": "msag",
                    "name": name.trim().to_uppercase(),
                });
                if let Some(msgs_val) = raw.get("messages") {
                    let msgs: Vec<crate::objects::MessageEntry> =
                        serde_json::from_value(msgs_val.clone()).map_err(|e| RfcError {
                            code: -1,
                            status: 400,
                            message: format!("messages 字段非法: {e}"),
                            key: "JSON_INVALID".into(),
                        })?;
                    let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
                    let w = crate::objects::write_message_class(
                        adt,
                        &name,
                        &msgs,
                        Some(&description),
                        transport.as_deref(),
                    )
                    .await?;
                    v["write"] = w;
                }
                return Ok(Json(v));
            }
            // 可选首版源码：有则直接走写入编排（一步到位）
            let first_source = raw.get("source").and_then(|v| v.as_str());
            let rfc = raw
                .get("rfc_enabled")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let doc = raw.get("doc").and_then(|v| v.as_str()).map(String::from);
            let mut v = serde_json::json!({
                "created": true,
                "type": obj_type.api_name(),
                "name": name.trim().to_uppercase(),
            });
            if desc_defaulted {
                v["description_defaulted"] = serde_json::json!(true);
            }
            if let Some(src) = first_source.filter(|s| !s.trim().is_empty()) {
                let outcome = crate::objects::write_object_source(
                    &sys,
                    obj_type,
                    &name,
                    &group,
                    src,
                    transport.as_deref(),
                    activate,
                    rfc,
                    doc.as_deref(),
                    true,
                    None,
                )
                .await?;
                crate::objects::drain_pool_after_write(&sys, obj_type);
                v["write"] = serde_json::to_value(outcome).unwrap_or_default();
            }
            Ok(Json(v))
        }
        "syntax" => {
            let source = raw
                .get("source")
                .and_then(|v| v.as_str())
                .ok_or_else(|| RfcError {
                    code: -1,
                    status: 400,
                    message: "source 必填（要检查的源码全文）".into(),
                    key: "SOURCE_MISSING".into(),
                })?;
            if !obj_type.has_source() {
                return Err(RfcError {
                    code: -1,
                    status: 400,
                    message: "该对象类型无源码资源（package 只有元数据）".into(),
                    key: "NO_SOURCE_RESOURCE".into(),
                });
            }
            // FM 语法检查同样要求 SEDI 形态（规范化与写入同口径）
            let normalized: String;
            let source = if obj_type == crate::objects::ObjectType::Function {
                normalized = crate::objects::normalize_function_source(source);
                normalized.as_str()
            } else {
                source
            };
            let adt = sap.adt.as_ref().ok_or_else(crate::adt::adt_disabled)?;
            let base = obj_type.base_rel(&name, &group);
            let issues = crate::objects::syntax_check(adt, &base, source).await?;
            Ok(Json(serde_json::json!({
                "type": "syntax",
                "name": name,
                "count": issues.len(),
                "issues": issues,
            })))
        }
        _ => Err(RfcError {
            code: -1,
            status: 400,
            message: "POST 仅支持 /replace、/syntax 与 /create；全量写用 PUT /source".into(),
            key: "METHOD_ACTION_MISMATCH".into(),
        }),
    }
}

/// POST /api/objects/{type}/{name}/replace 的请求体。
/// （group 若给出，已在反序列化前从原始 JSON 提取，此处不再建模）
#[derive(serde::Deserialize)]
pub(crate) struct ObjectReplaceBody {
    old_string: String,
    new_string: String,
    #[serde(default)]
    transport: Option<String>,
    #[serde(default = "default_true")]
    activate: bool,
    /// 对象不存在时自动创建（空对象 + new_string 作为初始内容）
    #[serde(default)]
    create: Option<bool>,
    /// 自动创建时的对象描述；func 普通编辑时另作描述后补用（同 PUT source）
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    devclass: Option<String>,
    /// 函数模块写后设为 remote-enabled（仅 func）
    #[serde(default)]
    rfc_enabled: Option<bool>,
    /// 接口文档（Markdown，仅 func）：随编辑存入注册表条目
    #[serde(default)]
    doc: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn object_path_parses_delete_and_actions() {
        // 常规动作段
        let (t, n, a) = split_object_path("prog/ZREPORT/source").unwrap();
        assert_eq!(t, crate::objects::ObjectType::Program);
        assert_eq!(n, "ZREPORT");
        assert_eq!(a, "source");
        // DELETE 语义：无动作段，全部视作对象名
        let (t, n, a) = split_object_path_opts("class/ZCL_FOO", true).unwrap();
        assert_eq!(t, crate::objects::ObjectType::Class);
        assert_eq!(n, "ZCL_FOO");
        assert_eq!(a, "");
        // DELETE 误带动作尾段：剥掉
        let (_, n, _) = split_object_path_opts("class/ZCL_FOO/source", true).unwrap();
        assert_eq!(n, "ZCL_FOO");
        // 命名空间对象名（原始斜杠形态）
        let (_, n, _) = split_object_path_opts("class//UI5/CL_X", true).unwrap();
        assert_eq!(n, "/UI5/CL_X");
        // 新类型别名
        let (t, _, _) = split_object_path_opts("cds/ZCDS_V/source", false).unwrap();
        assert_eq!(t, crate::objects::ObjectType::CdsView);
        let (t, _, _) = split_object_path_opts("package/ZPKG", true).unwrap();
        assert_eq!(t, crate::objects::ObjectType::Package);
        // 表类型别名（tabl/table/dtab）
        let (t, _, _) = split_object_path_opts("tabl/ZAGW_T1/source", false).unwrap();
        assert_eq!(t, crate::objects::ObjectType::Table);
        let (t, _, _) = split_object_path_opts("table/ZT", true).unwrap();
        assert_eq!(t, crate::objects::ObjectType::Table);
        // 结构别名（stru/structure）
        let (t, _, _) = split_object_path_opts("stru/ZAGW_S1/source", false).unwrap();
        assert_eq!(t, crate::objects::ObjectType::Structure);
        // 非法类型
        assert!(split_object_path("foobar/ZT/source").is_err());
    }

    #[test]
    fn split_object_get_path_handles_nav_actions_and_namespaces() {
        use crate::objects::ObjectType;
        let (t, n, a, sub) = split_object_get_path("class/CL_RUNTIME_ERROR/where-used").unwrap();
        assert_eq!(
            (t, n.as_str(), a, sub),
            (ObjectType::Class, "CL_RUNTIME_ERROR", "where-used", None)
        );

        let (t, n, a, sub) = split_object_get_path("class/CL_RUNTIME_ERROR/outline").unwrap();
        assert_eq!(
            (t, n.as_str(), a, sub),
            (ObjectType::Class, "CL_RUNTIME_ERROR", "outline", None)
        );

        let (t, n, a, sub) = split_object_get_path("class/CL_RUNTIME_ERROR/hierarchy").unwrap();
        assert_eq!(
            (t, n.as_str(), a, sub),
            (ObjectType::Class, "CL_RUNTIME_ERROR", "hierarchy", None)
        );

        let (t, n, a, sub) = split_object_get_path("class/CL_RUNTIME_ERROR/versions").unwrap();
        assert_eq!(
            (t, n.as_str(), a, sub),
            (ObjectType::Class, "CL_RUNTIME_ERROR", "versions", None)
        );

        let (t, n, a, sub) =
            split_object_get_path("class/CL_RUNTIME_ERROR/versions/00000").unwrap();
        assert_eq!(
            (t, n.as_str(), a, sub.as_deref()),
            (
                ObjectType::Class,
                "CL_RUNTIME_ERROR",
                "version_source",
                Some("00000")
            )
        );

        // 命名空间对象 + 两段式 versions/{id}
        let (t, n, a, sub) = split_object_get_path("class//NS/CL_DEMO/versions/00001").unwrap();
        assert_eq!(
            (t, n.as_str(), a, sub.as_deref()),
            (
                ObjectType::Class,
                "/NS/CL_DEMO",
                "version_source",
                Some("00001")
            )
        );

        assert!(split_object_get_path("class/CL_FOO/unknown").is_err());
    }
}
