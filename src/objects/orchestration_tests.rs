// ========================================================================
// 写编排的进程内端到端测试（mock ADT：零 SAP、零 FFI，进 CI）
//
// 下面的 `tests` 模块只覆盖纯函数（XML 解析）。这里把 `write_object_source_in`
// 整条编排跑在进程内 mock（`test_support::MockAdt`）上，断言**对外可观察的
// 协议**：调用顺序、每一步的会话头 / cookie / token、锁柄与传输请求号的传递、
// 失败路径的清理（不留孤儿锁）。ADT 契约一旦被改动（步骤顺序、会话语义），
// 这里先红。
// ========================================================================

use super::*;
use crate::error::RfcError;
use crate::systems::SystemHandle;
use crate::test_support::{xml, MockAdt};
use axum::extract::{Query, State};
use axum::http::Method;
use axum::response::Response;
use axum::routing::{get, put};
use axum::Router;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// 对象容器的相对路径（ADT URI mapper 只认小写的补丁级别上，降级后的
/// 小写形态见 `*_LOWER`）
const REL: &str = "programs/programs/ZFOO";
const REL_LOWER: &str = "programs/programs/zfoo";
const SRC_REL: &str = "programs/programs/ZFOO/source/main";
const SRC_REL_LOWER: &str = "programs/programs/zfoo/source/main";
const PATH: &str = "/sap/bc/adt/programs/programs/ZFOO";
const PATH_LOWER: &str = "/sap/bc/adt/programs/programs/zfoo";
const SRC_PATH: &str = "/sap/bc/adt/programs/programs/ZFOO/source/main";
const SRC_PATH_LOWER: &str = "/sap/bc/adt/programs/programs/zfoo/source/main";
const ACT_PATH: &str = "/sap/bc/adt/activation";
const ACT_INACTIVE_PATH: &str = "/sap/bc/adt/activation/inactiveobjects";

/// 锁柄（真实形态：base64，含 `=`——顺带验证 query 的编解码往返）
const H: &str = "grishko23TD5dTRff2WJt1Q==";
const SOURCE: &str = "REPORT zfoo.\nWRITE 1.";
const ACT_QUERY: &str = "?method=activate&preauditRequested=true";
/// 编排会话的建立 / 结束（同一 URL：建立时 stateful + Fetch，结束时 stateless）
const GET_OBJ: &str = "GET programs/programs/ZFOO";
/// 首选的锁请求（MODIFY）
const LOCK: &str = "POST programs/programs/ZFOO?_action=LOCK&accessMode=MODIFY";

/// 激活成功（A4H 形态：空清单 + activationExecuted="true"）
const ACT_OK: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<chkl:checklist xmlns:chkl="http://www.sap.com/adt/checklist">
  <chkl:properties checkExecuted="true" activationExecuted="true"/>
</chkl:checklist>"#;

/// 激活被拒：**HTTP 200** + E 型消息（行号在 href 片段）
const ACT_REFUSED: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<chkl:checklist xmlns:chkl="http://www.sap.com/adt/checklist">
  <chkl:properties checkExecuted="true" activationExecuted="false"/>
  <msg type="E" line="1" href="/sap/bc/adt/programs/programs/ZFOO/source/main#start=18,18">
    <shortText><txt>Tables with headers are no longer supported in the OO context.</txt></shortText>
  </msg>
</chkl:checklist>"#;

/// 锁冲突（EU510「他人正在编辑」）——ADT 异常文档，不是锁结果
const LOCK_CONFLICT: &str = r#"<exc:exception xmlns:exc="http://www.sap.com/adt/exc">
  <type id="EU510"></type>
  <message>User OTHER is currently editing the object</message>
</exc:exception>"#;

/// 负载均衡坏节点的 URI mapper 错误（500 + 异常文档）
const URI_MAPPING_ERROR: &str = r#"<exc:exception xmlns:exc="http://www.sap.com/adt/exc">
  <type id="uriMappingError"></type>
  <message>URI mapping error for the requested resource</message>
</exc:exception>"#;

/// 大写 URI 上 LOCK 的应答形态
enum LockReply {
    Granted,
    /// 异常文档（EU510）。状态码区分两种真实形态：200（A4H）与非 200
    Conflict(u16),
    /// 非 200 且无异常文档（ICF / 网关层错误）
    Failed(u16),
    /// 200，但锁结果没有 LOCK_HANDLE
    NoHandle,
    /// 500 + uriMappingError；小写 URI 才能锁上
    MappingError,
}

/// mock 各步骤的应答剧本
struct Scenario {
    lock: LockReply,
    /// 锁成功时锁携带的传输请求号（空 = 本地 / $TMP 对象）
    corrnr: &'static str,
    /// 源码 PUT 的应答（状态码 + 体）
    put: (u16, &'static str),
    activation: &'static str,
    /// 首个 MODIFY 锁请求以 400「accessMode」拒绝（降级链场景）
    reject_modify_once: bool,
    /// inactiveobjects 清单里的对象 URI（M2 静默取消样本：激活 POST 声称
    /// 成功而对象仍在清单）
    inactive_uris: Vec<String>,
    /// 激活 POST 是否真的从清单移除对象（false = 静默取消恒态；true =
    /// 首次静默失败、第二次——即网关的单对象重试——生效）
    activate_clears_inactive: bool,
    /// 已收到的激活 POST 计数（clears 语义的时序依据）
    activation_posts: usize,
}

impl Scenario {
    fn granted(corrnr: &'static str) -> Self {
        Self {
            lock: LockReply::Granted,
            corrnr,
            put: (200, ""),
            activation: ACT_OK,
            reject_modify_once: false,
            inactive_uris: Vec::new(),
            activate_clears_inactive: false,
            activation_posts: 0,
        }
    }
}

type Shared = Arc<Mutex<Scenario>>;

/// 锁结果文档（asx:abap values DATA）。`handle=None` = 无锁柄。
fn lock_doc(handle: Option<&str>, corrnr: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<asx:abap xmlns:asx="http://www.sap.com/abapxml" version="1.0">
  <asx:values>
    <DATA>
      <LOCK_HANDLE>{}</LOCK_HANDLE>
      <CORRNR>{corrnr}</CORRNR>
      <CORRUSER></CORRUSER>
      <CORRTEXT></CORRTEXT>
      <IS_LOCAL>X</IS_LOCAL>
      <MODIFICATION_SUPPORT>{}</MODIFICATION_SUPPORT>
    </DATA>
  </asx:values>
</asx:abap>"#,
        handle.unwrap_or(""),
        if handle.is_some() {
            "NoModification"
        } else {
            ""
        },
    )
}

fn lock_reply(sc: &Scenario) -> Response {
    match sc.lock {
        LockReply::Granted => xml(200, lock_doc(Some(H), sc.corrnr)),
        LockReply::Conflict(status) => xml(status, LOCK_CONFLICT),
        LockReply::Failed(status) => xml(
            status,
            "<html><body>Service temporarily unavailable</body></html>",
        ),
        LockReply::NoHandle => xml(200, lock_doc(None, sc.corrnr)),
        LockReply::MappingError => xml(500, URI_MAPPING_ERROR),
    }
}

/// 对象容器的 GET：建立会话（Fetch + stateful）与结束会话（stateless）都打这里。
async fn object_get() -> Response {
    xml(
        200,
        r#"<adtcore:objectReference xmlns:adtcore="http://www.sap.com/adt/core" adtcore:name="ZFOO"/>"#,
    )
}

/// 大写 URI 上的 LOCK / UNLOCK
async fn object_post(
    State(sc): State<Shared>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let access_mode = q.get("accessMode").cloned();
    match q.get("_action").map(String::as_str) {
        Some("LOCK") => {
            let reject_modify = {
                let mut g = sc.lock().unwrap_or_else(|e| e.into_inner());
                let reject = g.reject_modify_once && access_mode.as_deref() == Some("MODIFY");
                if reject {
                    g.reject_modify_once = false;
                }
                reject
            };
            if reject_modify {
                return xml(400, "<error>accessMode MODIFY not supported</error>");
            }
            lock_reply(&sc.lock().unwrap_or_else(|e| e.into_inner()))
        }
        Some("UNLOCK") => xml(200, ""),
        other => xml(400, format!("unexpected _action {other:?}")),
    }
}

/// 小写 URI 上的 LOCK：URI mapper 只认小写的补丁级别上恒成功
async fn object_post_lower(State(sc): State<Shared>) -> Response {
    let corrnr = sc.lock().unwrap_or_else(|e| e.into_inner()).corrnr;
    xml(200, lock_doc(Some(H), corrnr))
}

async fn put_source(State(sc): State<Shared>) -> Response {
    let (status, body) = sc.lock().unwrap_or_else(|e| e.into_inner()).put;
    xml(status, body)
}

async fn activation_post(State(sc): State<Shared>) -> Response {
    let mut sc = sc.lock().unwrap_or_else(|e| e.into_inner());
    let body = sc.activation;
    sc.activation_posts += 1;
    // 静默取消模型：首次激活无效（清单不动），第二次（网关重试）才生效
    if sc.activate_clears_inactive && sc.activation_posts >= 2 {
        sc.inactive_uris.clear();
    }
    xml(200, body)
}

async fn inactive_objects_get(State(sc): State<Shared>) -> Response {
    let sc = sc.lock().unwrap_or_else(|e| e.into_inner());
    let refs: String = sc
            .inactive_uris
            .iter()
            .map(|u| {
                format!(
                    r#"<ioc:entry><ioc:object ioc:user="DEVELOPER"><ioc:ref adtcore:uri="{u}" adtcore:name="ZFOO" adtcore:type="PROG/P" xmlns:adtcore="http://www.sap.com/adt/core"/></ioc:object><ioc:transport/></ioc:entry>"#
                )
            })
            .collect();
    xml(
        200,
        format!(
            r#"<?xml version="1.0" encoding="utf-8"?><ioc:inactiveObjects xmlns:ioc="http://www.sap.com/abapxml/inactiveCtsObjects">{refs}</ioc:inactiveObjects>"#
        ),
    )
}

/// 启动 mock ADT，并给出指向它的系统句柄（lazy RFC 池，不触 FFI）。
async fn start(sc: Scenario) -> (MockAdt, Arc<SystemHandle>) {
    let routes = Router::new()
        .route(PATH, get(object_get).post(object_post))
        .route(PATH_LOWER, get(object_get).post(object_post_lower))
        .route(SRC_PATH, put(put_source))
        .route(SRC_PATH_LOWER, put(put_source))
        .route(
            ACT_PATH,
            get(|| async { xml(200, "") }).post(activation_post),
        )
        // inactiveobjects 全量清单（M2 激活核账用）——按场景供给
        .route(ACT_INACTIVE_PATH, get(inactive_objects_get))
        .with_state(Arc::new(Mutex::new(sc)));
    let mock = MockAdt::start(routes).await;
    let sys = Arc::new(SystemHandle::for_test(
        "mock",
        "mock-host",
        Some(Arc::new(mock.endpoint())),
    ));
    (mock, sys)
}

// ========================================================================
// 描述门禁夹具：类路由（method PUT 管线：读小写 URI、会话/写/激活走大写 URI）
// ========================================================================

const CLS_BASE_UPPER: &str = "/sap/bc/adt/oo/classes/ZCL_FOO";
const CLS_BASE_LOWER: &str = "/sap/bc/adt/oo/classes/zcl_foo";
const CLS_MAIN_UPPER: &str = "/sap/bc/adt/oo/classes/ZCL_FOO/source/main";
const CLS_MAIN_LOWER: &str = "/sap/bc/adt/oo/classes/zcl_foo/source/main";

/// 类主源码（定义+实现）：get_data 无 ABAP Doc 短文本
const CLASS_SOURCE: &str = "CLASS zcl_foo DEFINITION.\n  PUBLIC SECTION.\n    METHODS get_data.\nENDCLASS.\nCLASS zcl_foo IMPLEMENTATION.\n  METHOD get_data.\n  ENDMETHOD.\nENDCLASS.";

const TABL_DDL_NO_LABEL: &str = "@AbapCatalog.tableCategory : #TRANSPARENT\n@AbapCatalog.deliveryClass : #A\n@AbapCatalog.dataMaintenance : #LIMITED\ndefine table ztab {\n  key client : abap.clnt not null;\n  key order_id : abap.char(10) not null;\n}";
const TABL_DDL_LABELED: &str = "@EndUserText.label : '销售订单表'\n@AbapCatalog.tableCategory : #TRANSPARENT\n@AbapCatalog.deliveryClass : #A\n@AbapCatalog.dataMaintenance : #LIMITED\ndefine table ztab {\n  key client : abap.clnt not null;\n  key order_id : abap.char(10) not null;\n}";
const CLASS_NO_DOCS: &str = "CLASS zcl_demo DEFINITION PUBLIC FINAL CREATE OPTIONAL.\n  PUBLIC SECTION.\n    METHODS get_data.\n  PROTECTED SECTION.\n    METHODS do_internal.\nENDCLASS.\nCLASS zcl_demo IMPLEMENTATION.\n  METHOD get_data.\n  ENDMETHOD.\n  METHOD do_internal.\n  ENDMETHOD.\nENDCLASS.";
const CLASS_DOCS: &str = "CLASS zcl_demo DEFINITION.\n  PUBLIC SECTION.\n    \"! <p class=\"shorttext\">读取数据</p>\n    METHODS get_data.\n  PROTECTED SECTION.\n    METHODS do_internal.\nENDCLASS.\nCLASS zcl_demo IMPLEMENTATION.\n  METHOD get_data.\n  ENDMETHOD.\nENDCLASS.";
const INTF_NO_DOCS: &str =
    "INTERFACE zif_demo PUBLIC.\n  METHODS alpha.\n  METHODS beta REDEFINITION.\nENDINTERFACE.";

/// 带类路由的 mock 启动（复用同一套剧本处理器）。
async fn start_with_class(sc: Scenario) -> (MockAdt, Arc<SystemHandle>) {
    let routes = Router::new()
        .route(PATH, get(object_get).post(object_post))
        .route(PATH_LOWER, get(object_get).post(object_post_lower))
        .route(SRC_PATH, put(put_source))
        .route(SRC_PATH_LOWER, put(put_source))
        .route(CLS_BASE_UPPER, get(object_get).post(object_post))
        .route(CLS_BASE_LOWER, get(object_get).post(object_post_lower))
        .route(CLS_MAIN_UPPER, put(put_source))
        .route(CLS_MAIN_LOWER, get(|| async { xml(200, CLASS_SOURCE) }))
        .route(
            ACT_PATH,
            get(|| async { xml(200, "") }).post(activation_post),
        )
        .route(ACT_INACTIVE_PATH, get(inactive_objects_get))
        .with_state(Arc::new(Mutex::new(sc)));
    let mock = MockAdt::start(routes).await;
    let sys = Arc::new(SystemHandle::for_test(
        "mock",
        "mock-host",
        Some(Arc::new(mock.endpoint())),
    ));
    (mock, sys)
}

/// method_source 的 read_include 私有——测试里直接打同一 ADT 资源。
async fn read_include_for_test(sys: &Arc<SystemHandle>, name_lower: &str) -> String {
    let adt = sys.adt.as_ref().expect("test 系统应有 ADT");
    let (_, _, body) = adt
        .get_raw(
            &format!("oo/classes/{name_lower}/source/main"),
            "text/plain",
        )
        .await
        .expect("读取类主源码应成功");
    String::from_utf8_lossy(&body).into_owned()
}

/// 写一个程序（prog）——编排的最小完整形态
async fn write(
    sys: &Arc<SystemHandle>,
    transport: Option<&str>,
    activate: bool,
) -> Result<WriteOutcome, RfcError> {
    write_object_source_in(
        sys,
        ObjectType::Program,
        // 小写传入：URL 构造负责规范化为大写
        "zfoo",
        "",
        SOURCE,
        transport,
        activate,
        false,
        None,
        None,
        false,
        None,
    )
    .await
}

/// 激活步骤的调用（取 token 的 GET + 真正的 POST + M2 核账清单 GET）
fn activation_sequence() -> [String; 3] {
    [
        format!("GET activation{ACT_QUERY}"),
        format!("POST activation{ACT_QUERY}"),
        "GET activation/inactiveobjects".to_string(),
    ]
}

#[tokio::test]
async fn happy_path_runs_lock_write_unlock_activate_in_one_session() {
    let (mock, sys) = start(Scenario::granted("A4HK900123")).await;

    let out = write(&sys, None, true).await.expect("写入应成功");

    assert!(out.written);
    assert_eq!(out.name, "ZFOO");
    assert_eq!(out.source_url, SRC_REL);
    assert_eq!(out.transport_used.as_deref(), Some("A4HK900123"));
    assert!(out.warnings.is_empty(), "{:?}", out.warnings);
    let activated = out.activated.expect("activate=true 应带回激活结果");
    assert!(activated.success);

    // 对外协议：建立会话 → 锁 → 写 → 解锁 → 结束会话 → 激活（取 token + POST）
    assert_eq!(
        mock.sequence(),
        vec![
            GET_OBJ.to_string(),
            LOCK.to_string(),
            format!("PUT {SRC_REL}?lockHandle={H}&corrNr=A4HK900123"),
            format!("POST {REL}?_action=UNLOCK&lockHandle={H}"),
            GET_OBJ.to_string(),
            activation_sequence()[0].clone(),
            activation_sequence()[1].clone(),
            activation_sequence()[2].clone(),
        ]
    );

    let calls = mock.calls();
    // 锁 / 写 / 解锁三步在**同一个**编排会话里：stateful 头 + 会话 cookie
    // + 建立会话时签发的 token，三者缺一都会在真实 ICF 上得到 423
    for c in &calls[1..4] {
        assert_eq!(
            c.header("x-sap-adt-sessiontype"),
            Some("stateful"),
            "{}",
            c.method
        );
        assert_eq!(
            c.header("x-csrf-token"),
            Some("mock-token-1"),
            "{}",
            c.method
        );
        let cookie = c.header("cookie").expect("会话步骤必须回传 cookie");
        assert!(
            cookie.contains("sap-contextid=mock-ctx-1"),
            "cookie: {cookie}"
        );
    }
    // 写：源码原文即请求体；锁柄与传输请求号随 query
    let put = &calls[2];
    assert_eq!(put.body_text(), SOURCE);
    assert_eq!(
        put.header("content-type"),
        Some("text/plain; charset=utf-8")
    );
    assert_eq!(put.query_value("lockHandle"), Some(H));
    assert_eq!(put.query_value("corrNr"), Some("A4HK900123"));
    // 解锁：同一把锁柄
    assert_eq!(calls[3].query_value("lockHandle"), Some(H));
    // 结束会话：stateless GET，带会话 cookie，不带 token
    let end = &calls[4];
    assert_eq!(end.header("x-sap-adt-sessiontype"), Some("stateless"));
    assert_eq!(end.header("x-csrf-token"), None);
    assert!(end
        .header("cookie")
        .unwrap()
        .contains("sap-contextid=mock-ctx-1"));
    // 激活：无会话要求——用的是共享缓存的新 token（mock-token-2），不是
    // 已结束的编排会话的那一套；对象引用指向对象容器（不是 source 子资源）
    let act = &calls[6];
    assert_eq!(act.header("x-sap-adt-sessiontype"), None);
    assert_eq!(act.header("x-csrf-token"), Some("mock-token-2"));
    assert!(!act.header("cookie").unwrap().contains("mock-ctx-1"));
    assert_eq!(
        act.body_text(),
        r#"<?xml version="1.0" encoding="UTF-8"?><adtcore:objectReferences xmlns:adtcore="http://www.sap.com/adt/core"><adtcore:objectReference adtcore:uri="/sap/bc/adt/programs/programs/ZFOO" adtcore:name="ZFOO"/></adtcore:objectReferences>"#
    );
}

#[tokio::test]
async fn transport_number_lock_default_then_caller_override() {
    // ① 本地 / $TMP 对象：锁不带传输请求号，调用方也没给 → 不带 corrNr
    let (mock, sys) = start(Scenario::granted("")).await;
    let out = write(&sys, None, true).await.expect("写入应成功");
    assert_eq!(out.transport_used, None);
    assert_eq!(mock.calls_of(Method::PUT)[0].query_value("corrNr"), None);
    assert_eq!(mock.sequence()[2], format!("PUT {SRC_REL}?lockHandle={H}"));

    // ② 对象已在某传输请求下：沿用锁携带的请求号
    let (mock, sys) = start(Scenario::granted("A4HK900123")).await;
    let out = write(&sys, None, true).await.expect("写入应成功");
    assert_eq!(out.transport_used.as_deref(), Some("A4HK900123"));
    assert_eq!(
        mock.calls_of(Method::PUT)[0].query_value("corrNr"),
        Some("A4HK900123")
    );

    // ③ 调用方显式指定：覆盖锁携带的请求号
    let (mock, sys) = start(Scenario::granted("A4HK900123")).await;
    let out = write(&sys, Some("A4HK900999"), true)
        .await
        .expect("写入应成功");
    assert_eq!(out.transport_used.as_deref(), Some("A4HK900999"));
    assert_eq!(
        mock.calls_of(Method::PUT)[0].query_value("corrNr"),
        Some("A4HK900999")
    );
}

#[tokio::test]
async fn lock_conflict_aborts_before_any_write() {
    // A4H 形态：HTTP 200 + 异常文档
    let (mock, sys) = start(Scenario {
        lock: LockReply::Conflict(200),
        ..Scenario::granted("")
    })
    .await;
    let err = write(&sys, None, true).await.unwrap_err();
    assert_eq!((err.status, err.key.as_str()), (409, "OBJECT_LOCKED"));
    assert!(err.message.contains("OTHER"), "{}", err.message);
    assert_eq!(mock.sequence(), vec![GET_OBJ.to_string(), LOCK.to_string()]);

    // 旧补丁级别：非 200 + 同一异常文档 → 同一归一结果
    let (mock, sys) = start(Scenario {
        lock: LockReply::Conflict(423),
        ..Scenario::granted("")
    })
    .await;
    let err = write(&sys, None, true).await.unwrap_err();
    assert_eq!((err.status, err.key.as_str()), (409, "OBJECT_LOCKED"));
    assert_eq!(mock.sequence(), vec![GET_OBJ.to_string(), LOCK.to_string()]);
}

#[tokio::test]
async fn lock_failure_without_exception_is_502() {
    let (mock, sys) = start(Scenario {
        lock: LockReply::Failed(503),
        ..Scenario::granted("")
    })
    .await;
    let err = write(&sys, None, true).await.unwrap_err();
    assert_eq!((err.status, err.key.as_str()), (502, "ADT_LOCK_FAILED"));
    // SAP 的一手状态码留在消息里（调用方排障用）
    assert!(err.message.contains("503"), "{}", err.message);
    assert_eq!(mock.sequence(), vec![GET_OBJ.to_string(), LOCK.to_string()]);
}

#[tokio::test]
async fn lock_without_handle_is_not_modifiable() {
    // MODIFICATION_SUPPORT=NoModification 不等于只读（本地对象就是它且带
    // 锁柄）；真正不可写的是「无 LOCK_HANDLE」
    let (mock, sys) = start(Scenario {
        lock: LockReply::NoHandle,
        ..Scenario::granted("")
    })
    .await;
    let err = write(&sys, None, true).await.unwrap_err();
    assert_eq!(
        (err.status, err.key.as_str()),
        (409, "OBJECT_NOT_MODIFIABLE")
    );
    assert_eq!(mock.sequence(), vec![GET_OBJ.to_string(), LOCK.to_string()]);
}

#[tokio::test]
async fn put_failure_unlocks_and_skips_activation() {
    // 写失败的三种形态走同一条清理路径：解锁 → 结束会话 → 不激活
    for (status, expect_status, expect_key) in [
        (500u16, 502u16, "ADT_WRITE_FAILED"),
        (409, 409, "OBJECT_LOCKED"),
        (412, 412, "ETAG_CONFLICT"),
    ] {
        let mut sc = Scenario::granted("A4HK900123");
        sc.put = (status, "save failed");
        let (mock, sys) = start(sc).await;

        let err = write(&sys, None, true).await.unwrap_err();
        assert_eq!(
            (err.status, err.key.as_str()),
            (expect_status, expect_key),
            "PUT {status}"
        );

        // 锁 → 写 → 解锁 → 结束会话；激活一步都不发（不留孤儿锁）
        assert_eq!(
            mock.sequence(),
            vec![
                GET_OBJ.to_string(),
                LOCK.to_string(),
                format!("PUT {SRC_REL}?lockHandle={H}&corrNr=A4HK900123"),
                format!("POST {REL}?_action=UNLOCK&lockHandle={H}"),
                GET_OBJ.to_string(),
            ],
            "PUT {status}"
        );
    }
}

#[tokio::test]
async fn activation_refusal_is_logical_failure_not_transport_error() {
    let mut sc = Scenario::granted("");
    sc.activation = ACT_REFUSED;
    let (mock, sys) = start(sc).await;

    // HTTP 200 + E 型消息：写入结果照常返回，拒绝体现在 activated 里
    let out = write(&sys, None, true).await.expect("激活被拒不是传输错误");
    let act = out.activated.expect("activate=true 应带回激活结果");
    assert!(!act.success);
    assert!(!act.activation_executed);
    assert_eq!(act.problems.len(), 1);
    // 行号取 href 片段（line 属性恒为 1）
    assert!(
        act.problems[0].starts_with("Line 18: "),
        "{:?}",
        act.problems
    );
    // 激活之前锁已释放、会话已结束
    assert_eq!(
        mock.sequence().last(),
        Some(&format!("POST activation{ACT_QUERY}"))
    );
    assert!(mock
        .sequence()
        .contains(&format!("POST {REL}?_action=UNLOCK&lockHandle={H}")));
}

#[tokio::test]
async fn activate_false_skips_activation_entirely() {
    let (mock, sys) = start(Scenario::granted("")).await;

    let out = write(&sys, None, false).await.expect("写入应成功");

    assert!(out.activated.is_none());
    assert_eq!(
        mock.sequence(),
        vec![
            GET_OBJ.to_string(),
            LOCK.to_string(),
            format!("PUT {SRC_REL}?lockHandle={H}"),
            format!("POST {REL}?_action=UNLOCK&lockHandle={H}"),
            GET_OBJ.to_string(),
        ]
    );
}

#[tokio::test]
async fn lock_access_mode_degrades_to_exclusive() {
    // 旧补丁级别（ED1/752）：MODIFY 报 400「accessMode」→ 同一会话内改 EXCLUSIVE
    let mut sc = Scenario::granted("");
    sc.reject_modify_once = true;
    let (mock, sys) = start(sc).await;

    write(&sys, None, true).await.expect("降级后应照常写入");

    let seq = mock.sequence();
    assert_eq!(seq[0], GET_OBJ);
    assert_eq!(
        seq[1],
        "POST programs/programs/ZFOO?_action=LOCK&accessMode=MODIFY"
    );
    assert_eq!(
        seq[2],
        "POST programs/programs/ZFOO?_action=LOCK&accessMode=EXCLUSIVE"
    );
    assert_eq!(seq.len(), 9, "{seq:#?}"); // +1 = M2 激活核账清单 GET
                                          // 两次锁请求仍在同一编排会话里（token / cookie 不变）
    let calls = mock.calls();
    for c in &calls[1..3] {
        assert_eq!(c.header("x-sap-adt-sessiontype"), Some("stateful"));
        assert_eq!(c.header("x-csrf-token"), Some("mock-token-1"));
        assert!(c
            .header("cookie")
            .unwrap()
            .contains("sap-contextid=mock-ctx-1"));
    }
}

#[tokio::test]
async fn uri_mapping_error_degrades_to_lowercase_uri() {
    // 负载均衡坏节点：大写 URI 的锁请求 500 + uriMappingError（传输层先原样
    // 重发一次）→ 编排降级小写重锁，后续写 / 解锁 / 激活全部沿用小写 URI
    let mut sc = Scenario::granted("A4HK900123");
    sc.lock = LockReply::MappingError;
    let (mock, sys) = start(sc).await;

    let out = write(&sys, None, true).await.expect("降级后应照常写入");

    assert_eq!(out.source_url, SRC_REL_LOWER);
    let act = activation_sequence();
    assert_eq!(
        mock.sequence(),
        vec![
            // 会话建立在原始（大写）URI 上；URL 大小写与会话无关
            GET_OBJ.to_string(),
            LOCK.to_string(),
            LOCK.to_string(),
            format!("POST {REL_LOWER}?_action=LOCK&accessMode=MODIFY"),
            format!("PUT {SRC_REL_LOWER}?lockHandle={H}&corrNr=A4HK900123"),
            format!("POST {REL_LOWER}?_action=UNLOCK&lockHandle={H}"),
            format!("GET {REL_LOWER}"),
            act[0].clone(),
            act[1].clone(),
            act[2].clone(),
        ]
    );
    let posts = mock.calls_of(Method::POST);
    let activation = posts.last().expect("应有激活调用");
    assert!(activation
        .body_text()
        .contains("adtcore:uri=\"/sap/bc/adt/programs/programs/zfoo\""));
}

/// M2 激活根治验收（金标样本）：激活 POST 200 + 声称成功，但对象仍在
/// inactive 清单且重试后仍在（静默取消恒态）→ 改判失败 + 问题行。
#[tokio::test]
async fn silent_activation_cancel_downgrades_to_failure() {
    let mut sc = Scenario::granted("A4HK900123");
    sc.inactive_uris = vec!["/sap/bc/adt/programs/programs/ZFOO".into()];
    sc.activate_clears_inactive = false;
    let (_mock, sys) = start(sc).await;

    let out = write(&sys, None, true).await.expect("写入本身应成功");
    let activated = out.activated.expect("activate=true 应带回激活结果");
    assert!(!activated.success, "静默取消必须改判失败: {activated:?}");
    assert!(
        activated
            .problems
            .iter()
            .any(|p| p.contains("仍在未激活清单") && p.contains("静默取消实锤")),
        "{:?}",
        activated.problems
    );
    // 两次激活 POST（首击 + 单对象重试）+ 两次清单 GET（两次核账）
    let seq = _mock.sequence();
    let posts = seq
        .iter()
        .filter(|r| r.starts_with("POST activation"))
        .count();
    let gets = seq.iter().filter(|r| r.contains("inactiveobjects")).count();
    assert_eq!(posts, 2, "{seq:#?}");
    assert_eq!(gets, 2, "{seq:#?}");
}

/// M2 验收（静默取消被单对象重试治愈）：首次核账命中清单 → 重试后清单
/// 已清 → 保持 success=true + 核账通过消息。
#[tokio::test]
async fn silent_activation_recovered_by_single_object_retry() {
    let mut sc = Scenario::granted("A4HK900123");
    sc.inactive_uris = vec!["/sap/bc/adt/programs/programs/ZFOO".into()];
    sc.activate_clears_inactive = true;
    let (_mock, sys) = start(sc).await;

    let out = write(&sys, None, true).await.expect("写入本身应成功");
    let activated = out.activated.expect("activate=true 应带回激活结果");
    assert!(activated.success, "{activated:?}");
    assert!(
        activated
            .messages
            .iter()
            .any(|m| m.text.contains("单对象重试后 inactive 清单核账通过")),
        "{:?}",
        activated.messages
    );
    let seq = _mock.sequence();
    let posts = seq
        .iter()
        .filter(|r| r.starts_with("POST activation"))
        .count();
    assert_eq!(posts, 2, "{seq:#?}");
}

#[tokio::test]
async fn precheck_failures_issue_no_adt_requests() {
    let (mock, sys) = start(Scenario::granted("")).await;

    // package 没有源码资源
    let err = write_object_source_in(
        &sys,
        ObjectType::Package,
        "ZPKG",
        "",
        "",
        None,
        true,
        false,
        None,
        None,
        false,
        None,
    )
    .await
    .unwrap_err();
    assert_eq!((err.status, err.key.as_str()), (400, "NO_SOURCE_RESOURCE"));

    // include 变体：仅 class 的 "testclasses" 合法——其余一律 400，绝不静默
    // 降级成写 source/main（那会覆盖主源码）
    for (obj_type, include) in [
        (ObjectType::Program, Some("testclasses")),
        (ObjectType::Class, Some("other")),
    ] {
        let err = write_object_source_in(
            &sys, obj_type, "zfoo", "", SOURCE, None, true, false, None, include, false, None,
        )
        .await
        .unwrap_err();
        assert_eq!((err.status, err.key.as_str()), (400, "INCLUDE_UNSUPPORTED"));
    }

    // ---- 描述门禁的前置校验（与上面同一类：在任何 ADT 流量之前拒绝）----

    // DDL 无 @EndUserText.label：表/结构/CDS 一律 400（$TMP 豁免在此不可测——
    // 判定需要 TADIR 的 RFC 查询，本夹具只到 ADT 层）
    for obj_type in [
        ObjectType::Table,
        ObjectType::Structure,
        ObjectType::CdsView,
    ] {
        let err = write_object_source_in(
            &sys,
            obj_type,
            "ztab",
            "",
            TABL_DDL_NO_LABEL,
            None,
            true,
            false,
            None,
            None,
            true,
            None,
        )
        .await
        .unwrap_err();
        assert_eq!((err.status, err.key.as_str()), (400, "DDL_LABEL_REQUIRED"));
    }

    // 类主源码 public 方法缺 ABAP Doc 短文本 → 400 列出方法名（protected 不列）
    let err = write_object_source_in(
        &sys,
        ObjectType::Class,
        "zcl_demo",
        "",
        CLASS_NO_DOCS,
        None,
        true,
        false,
        None,
        None,
        true,
        None,
    )
    .await
    .unwrap_err();
    assert_eq!((err.status, err.key.as_str()), (400, "METHOD_DOC_REQUIRED"));
    assert!(err.message.contains("get_data"), "{}", err.message);
    assert!(!err.message.contains("do_internal"), "{}", err.message);

    // intf 全部方法强制
    let err = write_object_source_in(
        &sys,
        ObjectType::Interface,
        "zif_demo",
        "",
        INTF_NO_DOCS,
        None,
        true,
        false,
        None,
        None,
        true,
        None,
    )
    .await
    .unwrap_err();
    assert_eq!((err.status, err.key.as_str()), (400, "METHOD_DOC_REQUIRED"));

    assert!(mock.calls().is_empty(), "{:?}", mock.sequence());
}

/// 描述门禁的放行与豁免面：带 label/短文本放行、include 写入与 restore
/// （desc_lint=false）豁免。这些用例会真实走到 ADT 层。
#[tokio::test]
async fn description_gate_passes_and_exempts_as_designed() {
    let (_mock, sys) = start(Scenario::granted("")).await;

    // 带 label：门禁放行。表/结构走 etag 通道（mock 无 ddic 路由——错误来自
    // etag GET）；CDS 走锁编排（错误来自会话/锁）——断言只看「不是门禁拒绝」
    for obj_type in [
        ObjectType::Table,
        ObjectType::Structure,
        ObjectType::CdsView,
    ] {
        let err = write_object_source_in(
            &sys,
            obj_type,
            "ztab",
            "",
            TABL_DDL_LABELED,
            None,
            true,
            false,
            None,
            None,
            true,
            None,
        )
        .await
        .unwrap_err();
        assert_ne!(err.key, "DDL_LABEL_REQUIRED", "{obj_type:?} {err:?}");
        assert_ne!(err.status, 400, "{obj_type:?} {err:?}");
    }

    // 带 shorttext：门禁放行（mock 无 oo/classes 路由——错误来自会话建立）
    let err = write_object_source_in(
        &sys,
        ObjectType::Class,
        "zcl_demo",
        "",
        CLASS_DOCS,
        None,
        true,
        false,
        None,
        None,
        true,
        None,
    )
    .await
    .unwrap_err();
    assert_ne!(err.key, "METHOD_DOC_REQUIRED", "{err:?}");

    // testclasses include 写入不做方法 lint
    let err = write_object_source_in(
        &sys,
        ObjectType::Class,
        "zcl_demo",
        "",
        "class ltcl_x definition.",
        None,
        true,
        false,
        None,
        Some("testclasses"),
        true,
        None,
    )
    .await
    .unwrap_err();
    assert_ne!(
        err.key, "METHOD_DOC_REQUIRED",
        "include 写入不 lint: {err:?}"
    );

    // 恢复语义（desc_lint=false）：同样的无描述源码放行
    let err = write_object_source_in(
        &sys,
        ObjectType::Class,
        "zcl_demo",
        "",
        CLASS_NO_DOCS,
        None,
        true,
        false,
        None,
        None,
        false,
        None,
    )
    .await
    .unwrap_err();
    assert_ne!(err.key, "METHOD_DOC_REQUIRED", "{err:?}");
}

#[tokio::test]
async fn method_write_with_upserted_shorttext_carries_abap_doc_in_put_body() {
    let (mock, sys) = start_with_class(Scenario::granted("")).await;

    // method PUT 的管线（read_include → upsert → 写编排）在库层面的等价形态：
    // upsert 后的源码应通过方法 lint，且 PUT 体携带短文本行
    let body = read_include_for_test(&sys, "zcl_foo").await;
    let updated = crate::objects::abap_doc::upsert_shorttext_doc(&body, "get_data", "读取业务数据")
        .expect("声明应存在");
    let outcome = write_object_source_in(
        &sys,
        ObjectType::Class,
        "ZCL_FOO",
        "",
        &updated,
        None,
        true,
        false,
        None,
        None,
        true,
        None,
    )
    .await
    .expect("带短文本的类源码应通过门禁并写成功");
    assert!(outcome.written);

    let puts = mock.calls_of(Method::PUT);
    let put_body = puts
        .iter()
        .find(|c| c.rel_path().contains("oo/classes/ZCL_FOO/source/main"))
        .map(|c| c.body_text())
        .expect("类主源码 PUT 应到达 mock");
    assert!(
        put_body.contains("\"! <p class=\"shorttext\">读取业务数据</p>"),
        "{put_body}"
    );
    assert!(put_body.contains("METHODS get_data"), "{put_body}");
    assert!(put_body.contains("METHOD get_data."), "{put_body}");
}

#[tokio::test]
async fn object_state_parse_reads_description() {
    let routes = Router::new().route(
        // url_name 对 DDIC 家族强制大写——路由也要大写
        "/sap/bc/adt/ddic/structures/ZSTRU",
        get(|| async {
            xml(
                200,
                r#"<adtcore:objectReference xmlns:adtcore="http://www.sap.com/adt/core" adtcore:name="ZSTRU" adtcore:description="客户主数据" adtcore:version="active"/>"#,
            )
        }),
    );
    let mock = MockAdt::start(routes).await;
    let adt = mock.endpoint();
    let st = read_adt_object_state(&adt, ObjectType::Structure, "zstru", "")
        .await
        .expect("探测应成功");
    assert!(st.exists);
    assert_eq!(st.description, "客户主数据");
    assert_eq!(st.version, "active");
}
