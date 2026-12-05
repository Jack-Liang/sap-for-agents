//! 进程内测试夹具（仅 `cfg(test)`）。
//!
//! [`MockAdt`] 是绑定到回环随机端口的 mock SAP ADT 服务。测试用普通 axum
//! Router 声明各资源的应答，夹具负责两件事：
//! - **记录**每个到达的请求（方法 / 路径 / query / 头 / 体），供断言调用顺序；
//! - **签发 CSRF token**：请求带 `X-CSRF-Token: Fetch` 时在响应上回一个 token
//!   与 `sap-contextid` cookie（真实 ICF 的行为）。
//!
//! `AdtEndpoint` 本就是 HTTP 客户端，指向本夹具的基地址即可——生产代码不需要
//! 为了可测性做任何改动。

use crate::adt::AdtEndpoint;
use axum::extract::Request;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Router;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// ADT 根路径（夹具记录的路径与真实服务一致，都带这个前缀）。
const ADT_PREFIX: &str = "/sap/bc/adt/";

/// 请求体读取上限（测试用，防失控）。
const MAX_BODY: usize = 16 << 20;

/// 一次到达 mock 的 ADT 请求（按到达顺序记录）。
#[derive(Debug, Clone)]
pub(crate) struct RecordedCall {
    pub method: Method,
    /// 原始路径（含 `/sap/bc/adt/` 前缀；百分号编码保持到达时的样子）
    pub path: String,
    /// query 键值对（保持到达顺序，值已百分号解码）
    pub query: Vec<(String, String)>,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
}

impl RecordedCall {
    /// `/sap/bc/adt/` 之后的路径。
    pub(crate) fn rel_path(&self) -> &str {
        self.path.strip_prefix(ADT_PREFIX).unwrap_or(&self.path)
    }

    /// 指定 query 参数的值（首个匹配）。
    pub(crate) fn query_value(&self, key: &str) -> Option<&str> {
        self.query
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    /// 指定请求头的值（首个匹配）。
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|v| v.to_str().ok())
    }

    /// 请求体（有损 UTF-8）。
    pub(crate) fn body_text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

/// 调用日志：记录中间件与测试两侧共享。
#[derive(Clone, Default)]
struct CallLog {
    calls: Arc<Mutex<Vec<RecordedCall>>>,
    tokens_issued: Arc<AtomicUsize>,
}

/// mock SAP ADT 服务。
pub(crate) struct MockAdt {
    base_url: String,
    log: CallLog,
}

impl MockAdt {
    /// 启动 mock 服务。`routes` 是测试声明的 ADT 应答表（路径带 `/sap/bc/adt/`
    /// 前缀，与真实服务一致）；未声明的路径返回 404，但**照样被记录**。
    pub(crate) async fn start(routes: Router) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("绑定 mock ADT 端口");
        let addr = listener.local_addr().expect("mock ADT 端口");
        let log = CallLog::default();
        let app = routes.layer(axum::middleware::from_fn_with_state(
            log.clone(),
            record_and_issue_csrf,
        ));
        tokio::spawn(async move {
            if let Err(e) = axum::serve(listener, app).await {
                tracing::error!(error = %e, "mock ADT 服务退出");
            }
        });
        Self {
            base_url: format!("http://{addr}"),
            log,
        }
    }

    /// 指向本 mock 的 ADT 端点（Basic 形态）。
    pub(crate) fn endpoint(&self) -> AdtEndpoint {
        AdtEndpoint::new(
            &self.base_url,
            "TESTER",
            "secret",
            Duration::from_secs(5),
        )
    }

    /// 到目前为止的全部请求（按到达顺序）。
    pub(crate) fn calls(&self) -> Vec<RecordedCall> {
        self.log
            .calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// 其中某种方法的全部请求（保持到达顺序）。
    pub(crate) fn calls_of(&self, method: Method) -> Vec<RecordedCall> {
        self.calls()
            .into_iter()
            .filter(|c| c.method == method)
            .collect()
    }

    /// 调用序列摘要，每项形如 `PUT programs/programs/ZFOO/source/main?lockHandle=L`
    /// （方法 + 相对路径；query 已解码）。用于整体断言调用顺序。
    pub(crate) fn sequence(&self) -> Vec<String> {
        self.calls()
            .iter()
            .map(|c| {
                let mut line = format!("{} {}", c.method.as_str(), c.rel_path());
                if !c.query.is_empty() {
                    line.push('?');
                    line.push_str(
                        &c.query
                            .iter()
                            .map(|(k, v)| format!("{k}={v}"))
                            .collect::<Vec<_>>()
                            .join("&"),
                    );
                }
                line
            })
            .collect()
    }
}

/// 固定应答：状态码 + XML 体（空体亦可用）。
pub(crate) fn xml(status: u16, body: impl Into<String>) -> Response {
    (
        StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        [("content-type", "application/xml")],
        body.into(),
    )
        .into_response()
}

/// 记录每个请求，并为 `X-CSRF-Token: Fetch` 的请求签发 token。
async fn record_and_issue_csrf(
    axum::extract::State(log): axum::extract::State<CallLog>,
    req: Request,
    next: Next,
) -> Response {
    let (parts, body) = req.into_parts();
    let bytes = axum::body::to_bytes(body, MAX_BODY)
        .await
        .map(|b| b.to_vec())
        .unwrap_or_default();
    let wants_csrf = parts
        .headers
        .get("x-csrf-token")
        .and_then(|v| v.to_str().ok())
        == Some("Fetch");
    let call = RecordedCall {
        method: parts.method.clone(),
        path: parts.uri.path().to_string(),
        query: parts.uri.query().map(parse_query).unwrap_or_default(),
        headers: parts.headers.clone(),
        body: bytes.clone(),
    };
    log.calls
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(call);

    let req = Request::from_parts(parts, axum::body::Body::from(bytes));
    let mut resp = next.run(req).await;

    if wants_csrf && resp.headers().get("x-csrf-token").is_none() {
        let n = log.tokens_issued.fetch_add(1, Ordering::SeqCst) + 1;
        let token = HeaderValue::from_str(&format!("mock-token-{n}")).expect("token 头值合法");
        let cookie =
            HeaderValue::from_str(&format!("sap-contextid=mock-ctx-{n}; path=/")).expect("cookie 头值合法");
        resp.headers_mut().insert("x-csrf-token", token);
        resp.headers_mut().append("set-cookie", cookie);
    }
    resp
}

/// 解析 query 串（保持顺序；键值做百分号解码与 `+` 还原）。
fn parse_query(q: &str) -> Vec<(String, String)> {
    q.split('&')
        .filter(|kv| !kv.is_empty())
        .map(|kv| match kv.split_once('=') {
            Some((k, v)) => (percent_decode(k), percent_decode(v)),
            None => (percent_decode(kv), String::new()),
        })
        .collect()
}

/// 百分号解码（有损 UTF-8）。
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let decoded = std::str::from_utf8(&bytes[i + 1..i + 3])
                .ok()
                .and_then(|h| u8::from_str_radix(h, 16).ok());
            if let Some(v) = decoded {
                out.push(v);
                i += 3;
                continue;
            }
        }
        // URL 表单编码里 `+` 表示空格；ADT 的 query 值（lockHandle 等）里出现
        // 裸 `+` 时 reqwest 不做转义，这里保持原样以免误还原
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_decode_handles_hex_and_passthrough() {
        assert_eq!(percent_decode("a%3D%3Db"), "a==b");
        assert_eq!(percent_decode("plain"), "plain");
        assert_eq!(percent_decode("a+b"), "a+b");
        // 截断的转义原样保留，不 panic
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("%zz"), "%zz");
    }

    #[test]
    fn parse_query_keeps_order_and_decodes() {
        let q = parse_query("_action=UNLOCK&lockHandle=abc%3D%3D&flag");
        assert_eq!(
            q,
            vec![
                ("_action".to_string(), "UNLOCK".to_string()),
                ("lockHandle".to_string(), "abc==".to_string()),
                ("flag".to_string(), String::new()),
            ]
        );
        assert!(parse_query("").is_empty());
    }

    #[tokio::test]
    async fn mock_records_calls_and_issues_csrf_tokens() {
        let mock = MockAdt::start(Router::new().route(
            "/sap/bc/adt/programs/programs/ZFOO",
            axum::routing::get(|| async { xml(200, "<ok/>") }),
        ))
        .await;
        let ep = mock.endpoint();

        // 带 Fetch 的请求拿回 token 与会话 cookie
        let (token, cookies) = ep.establish_stateful("programs/programs/ZFOO").await.unwrap();
        assert!(token.starts_with("mock-token-"), "got: {token}");
        assert_eq!(
            cookies,
            vec![("sap-contextid".to_string(), "mock-ctx-1".to_string())]
        );

        // 不带 Fetch 的普通读取：照常记录，但不应多发 token
        let (status, _, body) = ep.get_raw("programs/programs/ZFOO", "*/*").await.unwrap();
        assert_eq!(status, 200);
        assert_eq!(&body[..], b"<ok/>");

        // 未声明的路径：404 但仍被记录（测试写错路由时能从序列里看出来）
        let (status, _, _) = ep.get_raw("nope/nope", "*/*").await.unwrap();
        assert_eq!(status, 404);

        assert_eq!(
            mock.sequence(),
            vec![
                "GET programs/programs/ZFOO",
                "GET programs/programs/ZFOO",
                "GET nope/nope",
            ]
        );
    }
}
