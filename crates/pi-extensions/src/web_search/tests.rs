//! web_search 扩展测试：本地 mock HTTP 服务，验证请求体、输出格式、
//! details 结构、错误映射（401 / 非 2xx / 连接失败 / 超时）与后端选择
//! （DeepSeek / Ollama）。
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;

use super::*;
use pi_extension_api::{
    create_builtin_source_info, ExtensionContext, ExtensionUIContext, RuntimeHandle, ToolInvocation,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

// ============================================================================
// Mock Ollama HTTP 服务
// ============================================================================

/// 一个路径对应的响应规格（状态码 + body + Content-Type + 可选响应延迟）。
#[derive(Clone)]
struct MockResponse {
    status: u16,
    body: String,
    content_type: String,
    delay: Option<Duration>,
}

/// 本地 mock 服务（Ollama / DeepSeek 共用）：按路径返回配置的响应，
/// 记录收到的请求体与 `Authorization` 头。
struct MockOllama {
    responses: Arc<Mutex<HashMap<String, MockResponse>>>,
    requests: Arc<Mutex<Vec<(String, String)>>>,
    authorizations: Arc<Mutex<Vec<Option<String>>>>,
}

impl MockOllama {
    fn new() -> Self {
        Self {
            responses: Arc::new(Mutex::new(HashMap::new())),
            requests: Arc::new(Mutex::new(Vec::new())),
            authorizations: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// 配置某路径的响应（status + body，Content-Type 固定 JSON）。
    fn respond(&self, path: &str, status: u16, body: &str) {
        self.respond_typed(path, status, "application/json", body, None);
    }

    /// 配置某路径的 HTML 响应（SearXNG 的 403 / 非 JSON 响应就是 HTML）。
    fn respond_html(&self, path: &str, status: u16, body: &str) {
        self.respond_typed(path, status, "text/html; charset=utf-8", body, None);
    }

    /// 配置某路径的延迟响应（用于超时测试）。
    fn respond_with_delay(&self, path: &str, status: u16, body: &str, delay: Duration) {
        self.respond_typed(path, status, "application/json", body, Some(delay));
    }

    fn respond_typed(
        &self,
        path: &str,
        status: u16,
        content_type: &str,
        body: &str,
        delay: Option<Duration>,
    ) {
        self.responses.lock().unwrap().insert(
            path.to_string(),
            MockResponse {
                status,
                body: body.to_string(),
                content_type: content_type.to_string(),
                delay,
            },
        );
    }

    /// 启动监听，返回可用于扩展的 host（`http://127.0.0.1:{port}`）。
    async fn serve(&self) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local addr");
        let responses = Arc::clone(&self.responses);
        let requests = Arc::clone(&self.requests);
        let authorizations = Arc::clone(&self.authorizations);
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let responses = Arc::clone(&responses);
                let requests = Arc::clone(&requests);
                let authorizations = Arc::clone(&authorizations);
                tokio::spawn(async move {
                    let Some((target, headers, body)) = read_http_request(&mut socket).await else {
                        return;
                    };
                    requests
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .push((target.clone(), body));
                    authorizations
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .push(header_value(&headers, "authorization"));
                    // 先按完整目标匹配，再回落到去掉查询串的路径（SearXNG 的
                    // `/search?…` 用后者配置响应）
                    let path = target
                        .split('?')
                        .next()
                        .unwrap_or(target.as_str())
                        .to_string();
                    let matched = {
                        let guard = responses.lock().unwrap_or_else(|p| p.into_inner());
                        guard
                            .get(&target)
                            .cloned()
                            .or_else(|| guard.get(&path).cloned())
                    };
                    let spec = matched.unwrap_or_else(|| MockResponse {
                        status: 404,
                        body: "{\"error\":\"Not Found\"}".into(),
                        content_type: "application/json".into(),
                        delay: None,
                    });
                    if let Some(delay) = spec.delay {
                        tokio::time::sleep(delay).await;
                    }
                    let reason = match spec.status {
                        200 => "OK",
                        401 => "Unauthorized",
                        404 => "Not Found",
                        500 => "Internal Server Error",
                        _ => "Mock",
                    };
                    let header = format!(
                        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        spec.status,
                        reason,
                        spec.content_type,
                        spec.body.len()
                    );
                    let _ = socket.write_all(header.as_bytes()).await;
                    let _ = socket.write_all(spec.body.as_bytes()).await;
                    let _ = socket.flush().await;
                });
            }
        });
        format!("http://{addr}")
    }

    /// 取第 `i` 个请求的请求目标（path + 查询串）与 body。
    fn request(&self, i: usize) -> (String, String) {
        self.requests.lock().unwrap_or_else(|p| p.into_inner())[i].clone()
    }

    fn request_count(&self) -> usize {
        self.requests
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .len()
    }

    /// 取第 `i` 个请求的 `Authorization` 头（缺失时为 `None`）。
    fn authorization(&self, i: usize) -> Option<String> {
        self.authorizations
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(i)
            .cloned()
            .flatten()
    }
}

/// 取请求头中的某个字段（大小写不敏感）。
fn header_value(headers: &str, name: &str) -> Option<String> {
    headers.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim()
            .eq_ignore_ascii_case(name)
            .then(|| value.trim().to_string())
    })
}

/// 读一个完整 HTTP/1.1 请求（headers 到 `\r\n\r\n`，body 按 Content-Length），
/// 返回 (path, headers, body)。
async fn read_http_request(socket: &mut tokio::net::TcpStream) -> Option<(String, String, String)> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 2048];
    let header_end = loop {
        let n = socket.read(&mut tmp).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() > 64 * 1024 {
            return None;
        }
    };
    let headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let path = headers
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .unwrap_or("")
        .to_string();
    let content_length = headers
        .lines()
        .find_map(|l| {
            l.to_ascii_lowercase()
                .strip_prefix("content-length:")
                .and_then(|v| v.trim().parse::<usize>().ok())
        })
        .unwrap_or(0);
    while buf.len() < header_end + content_length {
        let n = socket.read(&mut tmp).await.ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    let body = String::from_utf8_lossy(&buf[header_end..header_end + content_length]).to_string();
    Some((path, headers, body))
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

// ============================================================================
// 测试辅助
// ============================================================================

/// 构造测试 ExtensionContext（handle_tool_call 需要）。
fn test_ctx() -> ExtensionContext {
    ExtensionContext::new(
        "test-session".into(),
        false,
        ExtensionUIContext::noop(),
        RuntimeHandle::noop(),
    )
}

/// 构造指向 mock 服务的扩展。
async fn mock_ext(mock: &MockOllama) -> WebSearchExtension {
    let host = mock.serve().await;
    WebSearchExtension::new().with_host(&host)
}

/// 调用 handle_tool_call 并取回输出。
async fn call(ext: &WebSearchExtension, tool: &str, params: Value) -> ToolCallOutput {
    ext.handle_tool_call(tool, params, &test_ctx(), &ToolInvocation::noop())
        .await
        .expect("tool handled")
}

// ============================================================================
// 工具注册
// ============================================================================

#[test]
fn test_register_tools_schemas() {
    let ext = WebSearchExtension::new();
    let mut reg = ToolRegistry::new(create_builtin_source_info("web_search"));
    ext.register_tools(&mut reg);
    let tools = reg.into_vec();
    assert_eq!(tools.len(), 2);

    let search = tools
        .iter()
        .find(|t| t.name == "web_search")
        .expect("web_search");
    assert_eq!(search.definition.label.as_deref(), Some("Web Search"));
    let params = search.definition.parameters.as_ref().expect("parameters");
    assert_eq!(params["type"], "object");
    assert_eq!(params["properties"]["query"]["type"], "string");
    assert_eq!(params["required"], json!(["query"]));
    assert_eq!(params["properties"]["max_results"]["default"], 5);
    assert!(params["properties"]["max_results"]
        .get("description")
        .is_some());

    let fetch = tools
        .iter()
        .find(|t| t.name == "web_fetch")
        .expect("web_fetch");
    assert_eq!(fetch.definition.label.as_deref(), Some("Web Fetch"));
    let params = fetch.definition.parameters.as_ref().expect("parameters");
    assert_eq!(params["required"], json!(["url"]));
    assert!(!params["properties"]["url"]["description"].is_null());
}

// ============================================================================
// web_search
// ============================================================================

#[tokio::test]
async fn test_web_search_formats_results() {
    let mock = MockOllama::new();
    mock.respond(
        "/api/experimental/web_search",
        200,
        r#"{"results":[
            {"title":"Rust","url":"https://rust-lang.org","content":"Systems language"},
            {"title":"Pi","url":"https://pi.dev","content":"Agent"}
        ]}"#,
    );
    let ext = mock_ext(&mock).await;

    let output = call(
        &ext,
        "web_search",
        json!({"query": "rust", "max_results": 2}),
    )
    .await;
    assert!(!output.is_error);
    let text = output.content[0]["text"].as_str().expect("text");
    assert_eq!(
        text,
        "1. Rust\n   URL: https://rust-lang.org\n   Systems language\n\n2. Pi\n   URL: https://pi.dev\n   Agent"
    );
    // details 携带原始 results（对齐 TS details: { results }）
    let results = output.details.as_ref().expect("details")["results"]
        .as_array()
        .expect("results array");
    assert_eq!(results.len(), 2);
    assert_eq!(results[0]["title"], "Rust");

    // 请求体：query + max_results 透传
    assert_eq!(mock.request_count(), 1);
    let (path, body) = mock.request(0);
    assert_eq!(path, "/api/experimental/web_search");
    let req: Value = serde_json::from_str(&body).expect("json body");
    assert_eq!(req["query"], "rust");
    assert_eq!(req["max_results"], 2);
}

#[tokio::test]
async fn test_web_search_empty_results() {
    let mock = MockOllama::new();
    mock.respond("/api/experimental/web_search", 200, r#"{"results":[]}"#);
    let ext = mock_ext(&mock).await;

    let output = call(&ext, "web_search", json!({"query": "nothing"})).await;
    assert!(!output.is_error);
    let text = output.content[0]["text"].as_str().expect("text");
    assert_eq!(text, "No results found.");
    let details = output.details.as_ref().expect("details");
    assert_eq!(details["results"], json!([]));
}

#[tokio::test]
async fn test_web_search_default_max_results_is_5() {
    let mock = MockOllama::new();
    mock.respond("/api/experimental/web_search", 200, r#"{"results":[]}"#);
    let ext = mock_ext(&mock).await;

    let _ = call(&ext, "web_search", json!({"query": "x"})).await;
    let (_path, body) = mock.request(0);
    let req: Value = serde_json::from_str(&body).expect("json body");
    // 原版 `params.max_results ?? 5`：缺省发送 5
    assert_eq!(req["max_results"], 5);
}

#[tokio::test]
async fn test_web_search_missing_query() {
    let ext = WebSearchExtension::new();
    let output = call(&ext, "web_search", json!({})).await;
    assert!(output.is_error);
    assert_eq!(
        output.content[0]["text"].as_str().unwrap(),
        "web_search requires a 'query' string parameter."
    );
}

// ============================================================================
// web_fetch
// ============================================================================

#[tokio::test]
async fn test_web_fetch_formats_content_and_truncates_links() {
    let links: Vec<String> = (1..=12)
        .map(|i| format!("https://example.com/{i}"))
        .collect();
    let mock = MockOllama::new();
    mock.respond(
        "/api/experimental/web_fetch",
        200,
        &serde_json::to_string(&json!({
            "title": "Example Page",
            "content": "Body text here.",
            "links": links,
        }))
        .expect("json"),
    );
    let ext = mock_ext(&mock).await;

    let output = call(&ext, "web_fetch", json!({"url": "https://example.com"})).await;
    assert!(!output.is_error);
    let text = output.content[0]["text"].as_str().expect("text");
    assert!(
        text.starts_with(
            "Title: Example Page\n\nContent:\nBody text here.\n\nLinks found: 12\n  - https://example.com/1"
        ),
        "unexpected text: {text}"
    );
    // 链接只列出前 10 条
    assert!(text.contains("  - https://example.com/10"));
    assert!(!text.contains("  - https://example.com/11"));

    // details 携带完整 links（未截断，对齐 TS）
    let details = output.details.as_ref().expect("details");
    assert_eq!(details["title"], "Example Page");
    assert_eq!(details["content"], "Body text here.");
    assert_eq!(details["links"].as_array().unwrap().len(), 12);

    let (_path, body) = mock.request(0);
    let req: Value = serde_json::from_str(&body).expect("json body");
    assert_eq!(req["url"], "https://example.com");
}

#[tokio::test]
async fn test_web_fetch_missing_url() {
    let ext = WebSearchExtension::new();
    let output = call(&ext, "web_fetch", json!({})).await;
    assert!(output.is_error);
    assert_eq!(
        output.content[0]["text"].as_str().unwrap(),
        "web_fetch requires a 'url' string parameter."
    );
}

// ============================================================================
// 错误映射（对齐原版 index.ts）
// ============================================================================

#[tokio::test]
async fn test_web_search_unauthorized() {
    let mock = MockOllama::new();
    mock.respond("/api/experimental/web_search", 401, r#"{"error":"auth"}"#);
    let ext = mock_ext(&mock).await;

    let output = call(&ext, "web_search", json!({"query": "x"})).await;
    assert!(output.is_error);
    assert_eq!(
        output.content[0]["text"].as_str().unwrap(),
        "Unauthorized. Run `ollama signin` to authenticate."
    );
}

#[tokio::test]
async fn test_web_search_api_error_with_body() {
    let mock = MockOllama::new();
    mock.respond("/api/experimental/web_search", 500, r#"{"error":"boom"}"#);
    let ext = mock_ext(&mock).await;

    let output = call(&ext, "web_search", json!({"query": "x"})).await;
    assert!(output.is_error);
    assert_eq!(
        output.content[0]["text"].as_str().unwrap(),
        "web_search API error (status 500): {\"error\":\"boom\"}"
    );
}

#[tokio::test]
async fn test_web_fetch_api_error_falls_back_to_status_text() {
    let mock = MockOllama::new();
    // 无 body 时回退 statusText（对齐 TS `errorText || response.statusText`）
    mock.respond("/api/experimental/web_fetch", 500, "");
    let ext = mock_ext(&mock).await;

    let output = call(&ext, "web_fetch", json!({"url": "https://x.dev"})).await;
    assert!(output.is_error);
    assert_eq!(
        output.content[0]["text"].as_str().unwrap(),
        "web_fetch API error (status 500): Internal Server Error"
    );
}

#[tokio::test]
async fn test_unknown_path_404_passthrough() {
    let mock = MockOllama::new();
    // 未配置的路径 mock 返回 404（覆盖 post() 对非 2xx 的通用处理）
    let ext = mock_ext(&mock).await;
    let output = call(&ext, "web_search", json!({"query": "x"})).await;
    assert!(output.is_error);
    assert_eq!(
        output.content[0]["text"].as_str().unwrap(),
        "web_search API error (status 404): {\"error\":\"Not Found\"}"
    );
}

#[tokio::test]
async fn test_connection_refused_message() {
    // 指向一个没有监听的端口
    let ext = WebSearchExtension::new().with_host("http://127.0.0.1:1");
    let output = call(&ext, "web_search", json!({"query": "x"})).await;
    assert!(output.is_error);
    assert_eq!(
        output.content[0]["text"].as_str().unwrap(),
        "Could not connect to Ollama at http://127.0.0.1:1. Make sure Ollama is running and web_search is enabled."
    );
}

#[tokio::test]
async fn test_connection_refused_message_fetch() {
    let ext = WebSearchExtension::new().with_host("http://127.0.0.1:1");
    let output = call(&ext, "web_fetch", json!({"url": "https://x.dev"})).await;
    assert!(output.is_error);
    assert_eq!(
        output.content[0]["text"].as_str().unwrap(),
        "Could not connect to Ollama at http://127.0.0.1:1. Make sure Ollama is running and web_fetch is enabled."
    );
}

#[tokio::test]
async fn test_request_timeout() {
    let mock = MockOllama::new();
    mock.respond_with_delay(
        "/api/experimental/web_search",
        200,
        r#"{"results":[]}"#,
        Duration::from_millis(500),
    );
    let host = mock.serve().await;
    let ext = WebSearchExtension::new()
        .with_host(&host)
        .with_timeout(Duration::from_millis(50));

    let output = call(&ext, "web_search", json!({"query": "x"})).await;
    assert!(output.is_error);
    let text = output.content[0]["text"].as_str().unwrap();
    assert!(
        text.contains("timed out after 50ms"),
        "unexpected timeout text: {text}"
    );
}

#[tokio::test]
async fn test_unhandled_tool_returns_none() {
    let ext = WebSearchExtension::new();
    let result = ext
        .handle_tool_call(
            "read",
            json!({"path": "/x"}),
            &test_ctx(),
            &ToolInvocation::noop(),
        )
        .await;
    assert!(result.is_none());
}

// ============================================================================
// 后端选择（纯逻辑，显式构造来源，不读进程环境）
// ============================================================================

/// 显式构造后端来源（避免测试受进程环境变量影响）。
fn sources(
    provider: Option<&str>,
    deepseek_api_key: Option<&str>,
    deepseek_base_url: Option<&str>,
    ollama_host: Option<&str>,
) -> BackendSources {
    BackendSources {
        provider: provider.map(str::to_string),
        deepseek_api_key: deepseek_api_key.map(str::to_string),
        deepseek_base_url: deepseek_base_url.map(str::to_string),
        ollama_host: ollama_host.map(str::to_string),
        ..Default::default()
    }
}

#[test]
fn test_backend_auto_prefers_deepseek_when_key_present() {
    let backend = sources(None, Some("sk-key"), None, Some("http://ollama:11434")).resolve();
    match &backend {
        Backend::DeepSeek { base_url, api_key } => {
            assert_eq!(base_url, "https://api.deepseek.com");
            assert_eq!(api_key, "sk-key");
        }
        other => panic!("expected DeepSeek, got {other:?}"),
    }
    assert_eq!(
        backend.endpoint("web_search").unwrap(),
        "https://api.deepseek.com/v1/tools/search"
    );
    assert_eq!(
        backend.endpoint("web_fetch").unwrap(),
        "https://api.deepseek.com/v1/tools/fetch"
    );
}

#[test]
fn test_backend_auto_falls_back_to_ollama_without_key() {
    let backend = sources(Some("auto"), None, None, None).resolve();
    assert!(matches!(backend, Backend::Ollama { .. }));
    assert_eq!(
        backend.endpoint("web_search").unwrap(),
        "http://localhost:11434/api/experimental/web_search"
    );
}

#[test]
fn test_backend_explicit_deepseek_requires_key() {
    // 显式指定 DeepSeek 但缺凭据：不回落到 Ollama，而是保留可执行的错误。
    let backend = sources(Some("deepseek"), Some("   "), None, None).resolve();
    assert!(matches!(backend, Backend::Invalid { .. }));
    let err = backend.endpoint("web_search").unwrap_err();
    assert!(
        err.contains("webSearch.deepseek.apiKey") && err.contains("DEEPSEEK_API_KEY"),
        "unexpected: {err}"
    );
}

#[test]
fn test_backend_unknown_provider_is_invalid() {
    let backend = sources(Some("Bing"), Some("sk"), None, None).resolve();
    let err = backend.endpoint("web_search").unwrap_err();
    assert!(
        err.contains("Unknown web search provider") && err.contains("'bing'"),
        "unexpected: {err}"
    );
}

#[test]
fn test_backend_explicit_ollama_ignores_deepseek_key() {
    let backend = sources(Some("ollama"), Some("sk-key"), None, Some("http://h:1/")).resolve();
    assert!(matches!(backend, Backend::Ollama { .. }));
    assert_eq!(
        backend.endpoint("web_fetch").unwrap(),
        "http://h:1/api/experimental/web_fetch"
    );
}

#[test]
fn test_backend_deepseek_base_url_accepts_v1_suffix() {
    for base in [
        "https://api.deepseek.com",
        "https://api.deepseek.com/",
        "https://api.deepseek.com/v1",
        "https://api.deepseek.com/v1/",
    ] {
        let backend = sources(Some("deepseek"), Some("sk"), Some(base), None).resolve();
        assert_eq!(
            backend.endpoint("web_search").unwrap(),
            "https://api.deepseek.com/v1/tools/search",
            "base_url {base} must normalize"
        );
    }
}

#[test]
fn test_unsupported_tool_has_no_endpoint() {
    let backend = sources(Some("deepseek"), Some("sk"), None, None).resolve();
    assert!(backend.endpoint("read").is_err());
    let ollama = sources(Some("ollama"), None, None, None).resolve();
    assert!(
        ollama.endpoint("read").is_ok(),
        "Ollama path accepts any tool"
    );
}

// ============================================================================
// DeepSeek Search API
// ============================================================================

/// 构造指向 mock 服务的 DeepSeek 扩展。
async fn deepseek_ext(mock: &MockOllama) -> WebSearchExtension {
    let host = mock.serve().await;
    WebSearchExtension::new().with_deepseek("sk-test", &host)
}

#[tokio::test]
async fn test_deepseek_search_sends_query_and_count_with_bearer_auth() {
    let mock = MockOllama::new();
    mock.respond(
        "/v1/tools/search",
        200,
        r#"{"results":[
            {"rerank_score":2.4,"title":"DeepSeek V4","url":"https://example.com/v4",
             "snippet":"short","summary":"long summary for the model","content":"",
             "site_name":"Example News","date":"2026-06-01T00:00:00+00:00","authority":3}
        ]}"#,
    );
    let ext = deepseek_ext(&mock).await;

    let output = call(
        &ext,
        "web_search",
        json!({"query": "  DeepSeek V4  ", "max_results": 3}),
    )
    .await;
    assert!(!output.is_error, "{output:?}");
    // 优先使用面向模型的长摘要，且 query 已 trim
    assert_eq!(
        output.content[0]["text"].as_str().unwrap(),
        "1. DeepSeek V4\n   URL: https://example.com/v4\n   long summary for the model"
    );

    let (path, body) = mock.request(0);
    assert_eq!(path, "/v1/tools/search");
    let req: Value = serde_json::from_str(&body).expect("json body");
    assert_eq!(req["query"], "DeepSeek V4");
    assert_eq!(req["count"], 3);
    // DeepSeek 用 `count`，不透传 Ollama 的 `max_results`
    assert!(req.get("max_results").is_none(), "{req}");
    assert_eq!(mock.authorization(0).as_deref(), Some("Bearer sk-test"));

    // details 保留 API 原始结果（含 rerank_score / site_name / date 等）
    let results = output.details.as_ref().expect("details")["results"]
        .as_array()
        .expect("results array");
    assert_eq!(results[0]["rerank_score"], 2.4);
    assert_eq!(results[0]["authority"], 3);
}

#[tokio::test]
async fn test_deepseek_search_falls_back_to_snippet() {
    let mock = MockOllama::new();
    mock.respond(
        "/v1/tools/search",
        200,
        r#"{"results":[{"title":"T","url":"https://x.dev","snippet":"100-200 chars","summary":"  "}]}"#,
    );
    let ext = deepseek_ext(&mock).await;

    let output = call(&ext, "web_search", json!({"query": "x"})).await;
    assert_eq!(
        output.content[0]["text"].as_str().unwrap(),
        "1. T\n   URL: https://x.dev\n   100-200 chars"
    );
    // 缺省 max_results=5 → count=5
    let (_path, body) = mock.request(0);
    let req: Value = serde_json::from_str(&body).expect("json body");
    assert_eq!(req["count"], 5);
}

#[tokio::test]
async fn test_deepseek_search_count_clamped_to_50() {
    let mock = MockOllama::new();
    mock.respond("/v1/tools/search", 200, r#"{"results":[]}"#);
    let ext = deepseek_ext(&mock).await;

    let output = call(
        &ext,
        "web_search",
        json!({"query": "x", "max_results": 999}),
    )
    .await;
    assert_eq!(
        output.content[0]["text"].as_str().unwrap(),
        "No results found."
    );
    let (_path, body) = mock.request(0);
    let req: Value = serde_json::from_str(&body).expect("json body");
    assert_eq!(req["count"], 50);
}

#[tokio::test]
async fn test_deepseek_search_rejects_too_long_or_blank_query() {
    let mock = MockOllama::new();
    mock.respond("/v1/tools/search", 200, r#"{"results":[]}"#);
    let ext = deepseek_ext(&mock).await;

    let too_long = "长".repeat(129);
    let output = call(&ext, "web_search", json!({"query": too_long})).await;
    assert!(output.is_error);
    assert!(
        output.content[0]["text"]
            .as_str()
            .unwrap()
            .contains("at most 128 characters"),
        "{output:?}"
    );

    // 128 字符仍在范围内
    let ok = "a".repeat(128);
    let output = call(&ext, "web_search", json!({"query": ok})).await;
    assert!(!output.is_error, "{output:?}");
    assert_eq!(mock.request_count(), 1);
}

#[tokio::test]
async fn test_deepseek_unauthorized_message() {
    let mock = MockOllama::new();
    mock.respond(
        "/v1/tools/search",
        401,
        r#"{"error":{"message":"bad key"}}"#,
    );
    let ext = deepseek_ext(&mock).await;

    let output = call(&ext, "web_search", json!({"query": "x"})).await;
    assert!(output.is_error);
    let text = output.content[0]["text"].as_str().unwrap();
    assert!(
        text.starts_with("Unauthorized.") && text.contains("DEEPSEEK_API_KEY"),
        "unexpected: {text}"
    );
}

#[tokio::test]
async fn test_deepseek_error_status_hints() {
    let cases = [
        (402, "insufficient balance"),
        (403, "safety policy"),
        (404, "could not retrieve usable page content"),
        (408, "timed out reading the request body"),
        (413, "size limit"),
        (429, "rate limit"),
        (500, "server error"),
        (504, "server error"),
    ];
    for (status, expected) in cases {
        let mock = MockOllama::new();
        mock.respond("/v1/tools/search", status, r#"{"error":{"message":"x"}}"#);
        let ext = deepseek_ext(&mock).await;
        let output = call(&ext, "web_search", json!({"query": "x"})).await;
        assert!(output.is_error, "status {status} must be an error");
        let text = output.content[0]["text"].as_str().unwrap();
        assert!(
            text.contains(expected),
            "status {status}: expected '{expected}' in '{text}'"
        );
    }
}

#[tokio::test]
async fn test_deepseek_bad_request_surfaces_api_message() {
    let mock = MockOllama::new();
    mock.respond(
        "/v1/tools/search",
        400,
        r#"{"error":{"message":"'count' must be between 1 and 50","type":"invalid_request_error","param":null}}"#,
    );
    let ext = deepseek_ext(&mock).await;

    let output = call(&ext, "web_search", json!({"query": "x"})).await;
    assert_eq!(
        output.content[0]["text"].as_str().unwrap(),
        "web_search API error (status 400): 'count' must be between 1 and 50"
    );
}

#[tokio::test]
async fn test_deepseek_connection_refused_message() {
    let ext = WebSearchExtension::new().with_deepseek("sk-test", "http://127.0.0.1:1");
    let output = call(&ext, "web_search", json!({"query": "x"})).await;
    assert_eq!(
        output.content[0]["text"].as_str().unwrap(),
        "Could not connect to DeepSeek at http://127.0.0.1:1. Check your network connection or DEEPSEEK_BASE_URL."
    );
}

#[tokio::test]
async fn test_deepseek_timeout_message_names_deepseek() {
    let mock = MockOllama::new();
    mock.respond_with_delay(
        "/v1/tools/search",
        200,
        r#"{"results":[]}"#,
        Duration::from_millis(500),
    );
    let host = mock.serve().await;
    let ext = WebSearchExtension::new()
        .with_deepseek("sk-test", &host)
        .with_timeout(Duration::from_millis(50));

    let output = call(&ext, "web_search", json!({"query": "x"})).await;
    assert!(output.is_error);
    let text = output.content[0]["text"].as_str().unwrap();
    assert!(
        text.contains("timed out after 50ms") && text.contains("DeepSeek"),
        "unexpected: {text}"
    );
}

// ============================================================================
// DeepSeek Fetch API
// ============================================================================

#[tokio::test]
async fn test_deepseek_fetch_returns_markdown_content() {
    let mock = MockOllama::new();
    mock.respond(
        "/v1/tools/fetch",
        200,
        r##"{"title":"Example article","content":"# Example article\n\nArticle content."}"##,
    );
    let ext = deepseek_ext(&mock).await;

    let output = call(&ext, "web_fetch", json!({"url": "https://example.com/a"})).await;
    assert!(!output.is_error, "{output:?}");
    let text = output.content[0]["text"].as_str().unwrap();
    assert!(text
        .starts_with("Title: Example article\n\nContent:\n# Example article\n\nArticle content."));
    // DeepSeek Fetch 不返回 links → 0（details 为空数组，不丢字段）
    assert!(text.ends_with("Links found: 0"), "unexpected: {text}");

    let details = output.details.as_ref().expect("details");
    assert_eq!(details["links"], json!([]));
    assert_eq!(details["title"], "Example article");

    let (path, body) = mock.request(0);
    assert_eq!(path, "/v1/tools/fetch");
    let req: Value = serde_json::from_str(&body).expect("json body");
    assert_eq!(req["url"], "https://example.com/a");
}

#[tokio::test]
async fn test_deepseek_fetch_404_message() {
    let mock = MockOllama::new();
    mock.respond(
        "/v1/tools/fetch",
        404,
        r#"{"error":{"message":"no content","type":"invalid_request_error"}}"#,
    );
    let ext = deepseek_ext(&mock).await;

    let output = call(&ext, "web_fetch", json!({"url": "https://example.com/a"})).await;
    assert!(output.is_error);
    assert!(
        output.content[0]["text"]
            .as_str()
            .unwrap()
            .contains("could not retrieve usable page content"),
        "{output:?}"
    );
}

// ============================================================================
// settings.json `webSearch` 配置 → 后端
// ============================================================================

#[test]
fn test_config_section_parses_camel_case_and_drives_backend() {
    let config: WebSearchConfig = serde_json::from_value(json!({
        "provider": "deepseek",
        "deepseek": { "baseUrl": "https://gw.example.com/v1", "apiKey": "sk-gw" },
        "ollama": { "host": "http://ollama.lan:11434" }
    }))
    .expect("config parses");

    let backend = BackendSources::from_config(&config).resolve();
    match &backend {
        Backend::DeepSeek { base_url, api_key } => {
            assert_eq!(base_url, "https://gw.example.com");
            assert_eq!(api_key, "sk-gw");
        }
        other => panic!("expected DeepSeek, got {other:?}"),
    }
    assert_eq!(
        backend.endpoint("web_search").unwrap(),
        "https://gw.example.com/v1/tools/search"
    );
}

#[test]
fn test_config_provider_ollama_uses_configured_host() {
    let config = WebSearchConfig {
        provider: Some("ollama".into()),
        deepseek: Some(DeepSeekConfig {
            api_key: Some("sk-unused".into()),
            base_url: None,
        }),
        ollama: Some(OllamaConfig {
            host: Some("http://ollama.lan:11434/".into()),
        }),
        searxng: None,
    };
    let backend = BackendSources::from_config(&config).resolve();
    assert_eq!(
        backend.endpoint("web_fetch").unwrap(),
        "http://ollama.lan:11434/api/experimental/web_fetch"
    );
}

#[test]
fn test_config_unknown_provider_reports_config_key() {
    let config = WebSearchConfig {
        provider: Some("bing".into()),
        ..Default::default()
    };
    let err = BackendSources::from_config(&config)
        .resolve()
        .endpoint("web_search")
        .unwrap_err();
    // 提示里带上配置项名，用户才知道改哪里
    assert!(err.contains("'bing'"), "unexpected: {err}");
    assert!(err.contains("webSearch.provider"), "unexpected: {err}");
}

#[test]
fn test_default_config_serializes_to_empty_object() {
    assert_eq!(
        serde_json::to_value(WebSearchConfig::default()).unwrap(),
        json!({})
    );
    let parsed: WebSearchConfig = serde_json::from_value(json!({})).expect("default parses");
    assert_eq!(parsed, WebSearchConfig::default());
}

#[tokio::test]
async fn test_from_config_routes_requests_to_configured_ollama() {
    let mock = MockOllama::new();
    mock.respond("/api/experimental/web_search", 200, r#"{"results":[]}"#);
    let host = mock.serve().await;
    let ext = WebSearchExtension::from_config(&WebSearchConfig {
        provider: Some("ollama".into()),
        deepseek: None,
        ollama: Some(OllamaConfig {
            host: Some(host.clone()),
        }),
        searxng: None,
    });

    let output = call(&ext, "web_search", json!({"query": "x"})).await;
    assert!(!output.is_error, "{output:?}");
    let (path, body) = mock.request(0);
    assert_eq!(path, "/api/experimental/web_search");
    let req: Value = serde_json::from_str(&body).expect("json body");
    // 配置化不影响 Ollama 的参数契约（仍是 max_results）
    assert_eq!(req["max_results"], 5);
}

#[tokio::test]
async fn test_from_config_routes_requests_to_configured_deepseek() {
    let mock = MockOllama::new();
    mock.respond("/v1/tools/search", 200, r#"{"results":[]}"#);
    let host = mock.serve().await;
    let ext = WebSearchExtension::from_config(&WebSearchConfig {
        provider: Some("deepseek".into()),
        deepseek: Some(DeepSeekConfig {
            base_url: Some(host.clone()),
            api_key: Some("sk-config".into()),
        }),
        ollama: None,
        searxng: None,
    });

    let output = call(&ext, "web_search", json!({"query": "x"})).await;
    assert!(!output.is_error, "{output:?}");
    assert_eq!(mock.request(0).0, "/v1/tools/search");
    assert_eq!(mock.authorization(0).as_deref(), Some("Bearer sk-config"));
}

// ============================================================================
// SearXNG 后端
// ============================================================================

/// 构造指向 mock 服务的 SearXNG 扩展（无 apiKey）。
async fn searxng_ext(mock: &MockOllama) -> WebSearchExtension {
    let host = mock.serve().await;
    WebSearchExtension::new().with_searxng(&host)
}

/// 显式构造只带 SearXNG 配置的后端来源。
fn searxng_sources(provider: Option<&str>, sources: SearxngSources) -> BackendSources {
    BackendSources {
        provider: provider.map(str::to_string),
        searxng: sources,
        ..Default::default()
    }
}

/// 从 mock 记录的请求目标里解析查询参数（够用的 percent-decode）。
fn query_params(target: &str) -> HashMap<String, String> {
    target
        .split_once('?')
        .map(|(_, query)| query)
        .unwrap_or("")
        .split('&')
        .filter(|pair| !pair.is_empty())
        .filter_map(|pair| pair.split_once('='))
        .map(|(key, value)| (key.to_string(), percent_decode(value)))
        .collect()
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                match u8::from_str_radix(hex, 16) {
                    Ok(byte) => {
                        out.push(byte);
                        i += 2;
                    }
                    Err(_) => out.push(b'%'),
                }
            }
            byte => out.push(byte),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

#[test]
fn test_backend_auto_prefers_configured_searxng_over_deepseek_key() {
    // 实例地址是显式配置，比"碰巧存在"的 DeepSeek 凭据更能表达意图
    let backend = BackendSources {
        deepseek_api_key: Some("sk-key".into()),
        searxng: SearxngSources {
            base_url: Some(" http://searx.lan:8080/ ".into()),
            ..Default::default()
        },
        ..Default::default()
    }
    .resolve();
    assert_eq!(backend.label(), "SearXNG");
    assert_eq!(backend.location(), "http://searx.lan:8080");
    assert_eq!(
        backend.endpoint("web_search").unwrap(),
        "http://searx.lan:8080/search"
    );
    // SearXNG 只有搜索 API：抓取端点必须解析失败
    assert!(backend.endpoint("web_fetch").is_err());
}

#[test]
fn test_backend_explicit_searxng_requires_instance_url() {
    let backend = searxng_sources(Some("searxng"), SearxngSources::default()).resolve();
    let err = backend.endpoint("web_search").unwrap_err();
    assert!(
        err.contains("webSearch.searxng.baseUrl"),
        "unexpected: {err}"
    );
    assert!(err.contains("SEARXNG_BASE_URL"), "unexpected: {err}");
}

#[test]
fn test_backend_searxng_base_url_normalization() {
    for base in [
        "http://localhost:8080",
        "http://localhost:8080/",
        "http://localhost:8080/search",
        "http://localhost:8080/search/",
    ] {
        let backend = searxng_sources(
            None,
            SearxngSources {
                base_url: Some(base.to_string()),
                ..Default::default()
            },
        )
        .resolve();
        assert_eq!(
            backend.endpoint("web_search").unwrap(),
            "http://localhost:8080/search",
            "base_url {base} must normalize"
        );
    }

    // 缺 scheme 时不猜协议，直接给出可执行错误
    let backend = searxng_sources(
        Some("searxng"),
        SearxngSources {
            base_url: Some("localhost:8080".into()),
            ..Default::default()
        },
    )
    .resolve();
    let err = backend.endpoint("web_search").unwrap_err();
    assert!(
        err.contains("must be an http(s) URL") && err.contains("localhost:8080"),
        "unexpected: {err}"
    );
}

#[test]
fn test_backend_searxng_rejects_invalid_safe_search() {
    let backend = searxng_sources(
        Some("searxng"),
        SearxngSources {
            base_url: Some("http://searx:8080".into()),
            safe_search: Some(3),
            ..Default::default()
        },
    )
    .resolve();
    let err = backend.endpoint("web_search").unwrap_err();
    assert!(
        err.contains("safeSearch must be 0, 1, or 2"),
        "unexpected: {err}"
    );
}

#[tokio::test]
async fn test_searxng_search_sends_format_json_and_search_options() {
    let mock = MockOllama::new();
    mock.respond(
        "/search",
        200,
        r#"{"query":"rust","results":[
            {"title":"Rust","url":"https://rust-lang.org","content":"Systems language",
             "engine":"google","score":1.5},
            {"title":"Pi","url":"https://pi.dev","content":"Agent","category":"general"}
        ]}"#,
    );
    let host = mock.serve().await;
    let ext = WebSearchExtension::from_config(&WebSearchConfig {
        provider: Some("searxng".into()),
        searxng: Some(SearxngConfig {
            base_url: Some(host),
            api_key: None,
            language: Some("zh-CN".into()),
            categories: Some("general,it".into()),
            safe_search: Some(1),
        }),
        deepseek: None,
        ollama: None,
    });

    let output = call(
        &ext,
        "web_search",
        json!({"query": "  搜索 rust  ", "max_results": 2}),
    )
    .await;
    assert!(!output.is_error, "{output:?}");
    // 输出契约与另外两个后端一致
    assert_eq!(
        output.content[0]["text"].as_str().unwrap(),
        "1. Rust\n   URL: https://rust-lang.org\n   Systems language\n\n2. Pi\n   URL: https://pi.dev\n   Agent"
    );

    let (target, _body) = mock.request(0);
    let params = query_params(&target);
    assert_eq!(params.get("q").map(String::as_str), Some("搜索 rust"));
    assert_eq!(params.get("format").map(String::as_str), Some("json"));
    assert_eq!(params.get("pageno").map(String::as_str), Some("1"));
    assert_eq!(params.get("language").map(String::as_str), Some("zh-CN"));
    assert_eq!(
        params.get("categories").map(String::as_str),
        Some("general,it")
    );
    assert_eq!(params.get("safesearch").map(String::as_str), Some("1"));
    // 没配 apiKey 就不发鉴权头
    assert_eq!(mock.authorization(0), None);

    // details 保留 SearXNG 原始字段
    let results = output.details.as_ref().expect("details")["results"]
        .as_array()
        .expect("results array");
    assert_eq!(results[0]["engine"], "google");
    assert_eq!(results[0]["score"], 1.5);
}

#[tokio::test]
async fn test_searxng_search_omits_unset_options() {
    let mock = MockOllama::new();
    mock.respond("/search", 200, r#"{"results":[]}"#);
    let ext = searxng_ext(&mock).await;

    let output = call(&ext, "web_search", json!({"query": "x"})).await;
    assert_eq!(
        output.content[0]["text"].as_str().unwrap(),
        "No results found."
    );

    // 未配置 language/categories/safeSearch 时用实例默认值
    let params = query_params(&mock.request(0).0);
    assert!(!params.contains_key("language"));
    assert!(!params.contains_key("categories"));
    assert!(!params.contains_key("safesearch"));
}

#[tokio::test]
async fn test_searxng_search_truncates_to_max_results() {
    // SearXNG 没有条数参数：max_results 只能由客户端截断
    let mock = MockOllama::new();
    mock.respond(
        "/search",
        200,
        r#"{"results":[
            {"title":"A","url":"https://a.test","content":"a"},
            {"title":"B","url":"https://b.test","content":"b"},
            {"title":"C","url":"https://c.test","content":"c"}
        ]}"#,
    );
    let ext = searxng_ext(&mock).await;

    let output = call(&ext, "web_search", json!({"query": "x", "max_results": 2})).await;
    assert!(!output.is_error, "{output:?}");
    let text = output.content[0]["text"].as_str().unwrap();
    assert!(text.contains("2. B"), "unexpected: {text}");
    assert!(!text.contains("3. C"), "unexpected: {text}");
    let results = output.details.as_ref().expect("details")["results"]
        .as_array()
        .expect("results array");
    assert_eq!(results.len(), 2);
}

#[tokio::test]
async fn test_searxng_search_caps_result_count_at_50() {
    let mock = MockOllama::new();
    let results: Vec<Value> = (0..60)
        .map(|i| json!({"title": format!("R{i}"), "url": format!("https://x.test/{i}")}))
        .collect();
    mock.respond("/search", 200, &json!({"results": results}).to_string());
    let ext = searxng_ext(&mock).await;

    let output = call(
        &ext,
        "web_search",
        json!({"query": "x", "max_results": 999}),
    )
    .await;
    let results = output.details.as_ref().expect("details")["results"]
        .as_array()
        .expect("results array");
    assert_eq!(results.len(), 50);
}

#[tokio::test]
async fn test_searxng_search_sends_bearer_token_when_api_key_configured() {
    let mock = MockOllama::new();
    mock.respond("/search", 200, r#"{"results":[]}"#);
    let host = mock.serve().await;
    let ext = WebSearchExtension::from_config(&WebSearchConfig {
        provider: Some("searxng".into()),
        searxng: Some(SearxngConfig {
            base_url: Some(host),
            api_key: Some("proxy-token".into()),
            ..Default::default()
        }),
        deepseek: None,
        ollama: None,
    });

    let _ = call(&ext, "web_search", json!({"query": "x"})).await;
    assert_eq!(mock.authorization(0).as_deref(), Some("Bearer proxy-token"));
}

#[tokio::test]
async fn test_searxng_blank_query_is_rejected_without_request() {
    let mock = MockOllama::new();
    mock.respond("/search", 200, r#"{"results":[]}"#);
    let ext = searxng_ext(&mock).await;

    let output = call(&ext, "web_search", json!({"query": "   "})).await;
    assert!(output.is_error);
    assert!(
        output.content[0]["text"]
            .as_str()
            .unwrap()
            .contains("must not be blank"),
        "{output:?}"
    );
    assert_eq!(mock.request_count(), 0);
}

#[tokio::test]
async fn test_searxng_403_hint_points_at_search_formats() {
    // 默认配置的实例没开 json 格式，这是最常见的 403 来源
    let mock = MockOllama::new();
    mock.respond_html("/search", 403, "<html><body>Forbidden</body></html>");
    let ext = searxng_ext(&mock).await;

    let output = call(&ext, "web_search", json!({"query": "x"})).await;
    assert!(output.is_error);
    let text = output.content[0]["text"].as_str().unwrap();
    assert!(
        text.contains("search.formats") && text.contains("json"),
        "unexpected: {text}"
    );
}

#[tokio::test]
async fn test_searxng_status_hints() {
    let cases = [
        (404, "instance root"),
        (429, "limiter"),
        (500, "server error"),
        (503, "server error"),
    ];
    for (status, expected) in cases {
        let mock = MockOllama::new();
        mock.respond("/search", status, "");
        let ext = searxng_ext(&mock).await;
        let output = call(&ext, "web_search", json!({"query": "x"})).await;
        assert!(output.is_error, "status {status} must be an error");
        let text = output.content[0]["text"].as_str().unwrap();
        assert!(
            text.contains(expected),
            "status {status}: expected '{expected}' in '{text}'"
        );
    }
}

#[tokio::test]
async fn test_searxng_non_json_200_response_reports_format_hint() {
    // 200 但不是 JSON：通常是被代理/登陆页接了，提示仍指向 search.formats
    let mock = MockOllama::new();
    mock.respond_html("/search", 200, "<html><body>Search</body></html>");
    let ext = searxng_ext(&mock).await;

    let output = call(&ext, "web_search", json!({"query": "x"})).await;
    assert!(output.is_error);
    let text = output.content[0]["text"].as_str().unwrap();
    assert!(
        text.contains("Failed to parse web_search response") && text.contains("search.formats"),
        "unexpected: {text}"
    );
}

#[tokio::test]
async fn test_searxng_unauthorized_message() {
    let mock = MockOllama::new();
    mock.respond("/search", 401, "");
    let ext = searxng_ext(&mock).await;

    let output = call(&ext, "web_search", json!({"query": "x"})).await;
    assert!(output.is_error);
    let text = output.content[0]["text"].as_str().unwrap();
    assert!(
        text.starts_with("Unauthorized.") && text.contains("webSearch.searxng.apiKey"),
        "unexpected: {text}"
    );
}

#[tokio::test]
async fn test_searxng_connection_refused_message() {
    let ext = WebSearchExtension::new().with_searxng("http://127.0.0.1:1");
    let output = call(&ext, "web_search", json!({"query": "x"})).await;
    assert!(output.is_error);
    assert_eq!(
        output.content[0]["text"].as_str().unwrap(),
        "Could not connect to SearXNG at http://127.0.0.1:1. Make sure the instance is running and reachable (check webSearch.searxng.baseUrl / SEARXNG_BASE_URL)."
    );
}

// ============================================================================
// web_fetch：Crawl4AI 实例（POST {baseUrl}/md）
// ============================================================================

/// 构造只配了 Crawl4AI 抓取后端的扩展（搜索用默认 `webSearch`）。
fn crawl4ai_ext(base_url: &str, config: Crawl4aiConfig) -> WebSearchExtension {
    WebSearchExtension::from_configs(
        &WebSearchConfig::default(),
        &WebFetchConfig {
            provider: Some("crawl4ai".into()),
            crawl4ai: Some(Crawl4aiConfig {
                base_url: Some(base_url.to_string()),
                ..config
            }),
        },
    )
}

/// 只解析抓取后端的配置（不建扩展，方便断言非法配置的报错）。
fn resolve_fetch(search: &WebSearchConfig, fetch: &WebFetchConfig) -> FetchTarget {
    let sources = BackendSources::from_config(search);
    let backend = sources.resolve();
    sources.resolve_fetch(&FetchSources::from_config(fetch), &backend)
}

#[tokio::test]
async fn test_crawl4ai_fetch_posts_url_and_filter_with_bearer_token() {
    let mock = MockOllama::new();
    mock.respond(
        "/md",
        200,
        r##"{"url":"https://example.com/a","filter":"fit","query":null,"cache":"0",
            "markdown":"# Example\n\nBody text.","success":true}"##,
    );
    let host = mock.serve().await;
    let ext = crawl4ai_ext(
        &host,
        Crawl4aiConfig {
            api_key: Some("crawl-token".into()),
            ..Default::default()
        },
    );

    let output = call(&ext, "web_fetch", json!({"url": "https://example.com/a"})).await;
    assert!(!output.is_error, "{output:?}");
    // 标题取自正文第一行 H1；Crawl4AI 不返回链接列表
    assert_eq!(
        output.content[0]["text"].as_str().unwrap(),
        "Title: Example\n\nContent:\n# Example\n\nBody text.\n\nLinks found: 0"
    );
    let details = output.details.as_ref().expect("details");
    assert_eq!(details["title"], "Example");
    assert_eq!(details["content"], "# Example\n\nBody text.");
    assert_eq!(details["links"], json!([]));

    assert_eq!(mock.request(0).0, "/md");
    let req: Value = serde_json::from_str(&mock.request(0).1).expect("json body");
    assert_eq!(req["url"], "https://example.com/a");
    assert_eq!(req["f"], "fit");
    // 非 bm25 档不带 q
    assert!(req.get("q").is_none(), "{req}");
    assert_eq!(mock.authorization(0).as_deref(), Some("Bearer crawl-token"));
}

#[tokio::test]
async fn test_crawl4ai_fetch_bm25_sends_query_and_prefers_response_title() {
    let mock = MockOllama::new();
    mock.respond(
        "/md",
        200,
        r#"{"title":"商品页","markdown":"价格 1999 元\n参数 ...","success":true}"#,
    );
    let host = mock.serve().await;
    let ext = crawl4ai_ext(
        &host,
        Crawl4aiConfig {
            filter: Some("BM25".into()),
            query: Some("价格 参数".into()),
            ..Default::default()
        },
    );

    let output = call(
        &ext,
        "web_fetch",
        json!({"url": "https://shop.example/item"}),
    )
    .await;
    assert!(!output.is_error, "{output:?}");
    assert_eq!(
        output.content[0]["text"].as_str().unwrap(),
        "Title: 商品页\n\nContent:\n价格 1999 元\n参数 ...\n\nLinks found: 0"
    );

    let req: Value = serde_json::from_str(&mock.request(0).1).expect("json body");
    assert_eq!(req["f"], "bm25");
    assert_eq!(req["q"], "价格 参数");
}

#[test]
fn test_crawl4ai_config_rejects_bm25_without_query() {
    // bm25 靠关键词截取：缺 query 时直接报错，不发一个注定无意义的请求
    let target = resolve_fetch(
        &WebSearchConfig::default(),
        &WebFetchConfig {
            provider: Some("crawl4ai".into()),
            crawl4ai: Some(Crawl4aiConfig {
                base_url: Some("http://crawl.local:11235".into()),
                filter: Some("bm25".into()),
                ..Default::default()
            }),
        },
    );
    let FetchTarget::Invalid { message } = target else {
        panic!("expected invalid crawl4ai config");
    };
    assert!(
        message.contains("webFetch.crawl4ai.query"),
        "unexpected: {message}"
    );
}

#[test]
fn test_crawl4ai_config_rejects_unknown_filter() {
    let target = resolve_fetch(
        &WebSearchConfig::default(),
        &WebFetchConfig {
            provider: Some("crawl4ai".into()),
            crawl4ai: Some(Crawl4aiConfig {
                base_url: Some("http://crawl.local:11235".into()),
                filter: Some("smart".into()),
                ..Default::default()
            }),
        },
    );
    let FetchTarget::Invalid { message } = target else {
        panic!("expected invalid crawl4ai config");
    };
    assert!(
        message.contains("'fit', 'raw', 'bm25', 'llm'") && message.contains("'smart'"),
        "unexpected: {message}"
    );
}

#[test]
fn test_crawl4ai_config_requires_http_base_url() {
    let target = resolve_fetch(
        &WebSearchConfig::default(),
        &WebFetchConfig {
            crawl4ai: Some(Crawl4aiConfig {
                base_url: Some("crawl.local:11235".into()),
                ..Default::default()
            }),
            provider: None,
        },
    );
    let FetchTarget::Invalid { message } = target else {
        panic!("expected invalid crawl4ai config");
    };
    assert!(
        message.contains("must be an http(s) URL"),
        "unexpected: {message}"
    );
}

#[test]
fn test_fetch_provider_selects_backend_independently() {
    // 显式构造来源，避免进程环境里的 DEEPSEEK_API_KEY 影响判定
    let sources = BackendSources {
        provider: Some("searxng".into()),
        searxng: SearxngSources {
            base_url: Some("http://searx:8080".into()),
            ..Default::default()
        },
        ..Default::default()
    };
    let search = sources.resolve();
    let resolve =
        |fetch: &WebFetchConfig| sources.resolve_fetch(&FetchSources::from_config(fetch), &search);

    // 搜索走 SearXNG + 抓取走 Crawl4AI：两边互不影响
    let target = resolve(&WebFetchConfig {
        provider: Some("crawl4ai".into()),
        crawl4ai: Some(Crawl4aiConfig {
            base_url: Some("http://crawl:11235".into()),
            ..Default::default()
        }),
    });
    let FetchTarget::Crawl4ai(service) = target else {
        panic!("expected crawl4ai target");
    };
    assert_eq!(service.url(), "http://crawl:11235/md");
    assert_eq!(service.filter, Crawl4aiFilter::Fit);

    // 显式指定 ollama 时，即使搜索后端是 SearXNG 也能抓取
    let target = resolve(&WebFetchConfig {
        provider: Some("ollama".into()),
        crawl4ai: None,
    });
    let FetchTarget::Api(backend) = target else {
        panic!("expected ollama api target");
    };
    assert_eq!(backend.label(), "Ollama");
    assert_eq!(
        backend.endpoint("web_fetch").unwrap(),
        "http://localhost:11434/api/experimental/web_fetch"
    );

    // `auto` + SearXNG + 什么都没配 → 明确的"没有抓取后端"
    let target = resolve(&WebFetchConfig::default());
    let FetchTarget::Invalid { message } = target else {
        panic!("expected invalid fetch target");
    };
    assert!(
        message.contains("no backend available")
            && message.contains("webFetch.provider")
            && message.contains("DeepSeek credentials"),
        "unexpected: {message}"
    );
}

#[test]
fn test_fetch_auto_falls_back_to_deepseek_credentials() {
    // 搜索走 SearXNG、没写 webFetch，但有 DeepSeek 凭据 → web_fetch 自动用它
    let sources = BackendSources {
        provider: Some("searxng".into()),
        searxng: SearxngSources {
            base_url: Some("http://searx:8080".into()),
            ..Default::default()
        },
        deepseek_api_key: Some("sk-key".into()),
        deepseek_base_url: Some("https://gw.example.com".into()),
        ..Default::default()
    };
    let search = sources.resolve();
    assert_eq!(search.label(), "SearXNG", "搜索仍走 SearXNG");

    let target = sources.resolve_fetch(
        &FetchSources::from_config(&WebFetchConfig::default()),
        &search,
    );
    let FetchTarget::Api(backend) = target else {
        panic!("expected deepseek api target");
    };
    assert_eq!(backend.label(), "DeepSeek");
    assert_eq!(
        backend.endpoint("web_fetch").unwrap(),
        "https://gw.example.com/v1/tools/fetch"
    );
}

#[test]
fn test_fetch_provider_unknown_value_lists_valid_options() {
    let target = resolve_fetch(
        &WebSearchConfig::default(),
        &WebFetchConfig {
            provider: Some("firecrawl".into()),
            crawl4ai: None,
        },
    );
    let FetchTarget::Invalid { message } = target else {
        panic!("expected invalid fetch target");
    };
    assert!(
        message.contains("Unknown web fetch provider 'firecrawl'")
            && message.contains("'crawl4ai'"),
        "unexpected: {message}"
    );
}

#[test]
fn test_fetch_provider_crawl4ai_requires_instance_url() {
    let target = resolve_fetch(
        &WebSearchConfig::default(),
        &WebFetchConfig {
            provider: Some("crawl4ai".into()),
            crawl4ai: None,
        },
    );
    let FetchTarget::Invalid { message } = target else {
        panic!("expected invalid fetch target");
    };
    assert!(
        message.contains("webFetch.crawl4ai.baseUrl") && message.contains("CRAWL4AI_BASE_URL"),
        "unexpected: {message}"
    );
}

#[tokio::test]
async fn test_crawl4ai_base_url_accepts_endpoint_suffix() {
    let mock = MockOllama::new();
    mock.respond("/md", 200, r#"{"markdown":"ok","success":true}"#);
    let host = mock.serve().await;
    // 直接粘贴 `.../md` 端点也要能识别
    let ext = crawl4ai_ext(
        &format!("{host}/md/"),
        Crawl4aiConfig {
            filter: Some("raw".into()),
            ..Default::default()
        },
    );
    let output = call(&ext, "web_fetch", json!({"url": "https://example.com"})).await;
    assert!(!output.is_error, "{output:?}");
    assert_eq!(mock.request(0).0, "/md");
}

#[tokio::test]
async fn test_crawl4ai_fetch_accepts_plain_markdown_response() {
    let mock = MockOllama::new();
    mock.respond_typed("/md", 200, "text/markdown", "# 标题\n\n正文", None);
    let host = mock.serve().await;
    let ext = crawl4ai_ext(&host, Crawl4aiConfig::default());

    let output = call(&ext, "web_fetch", json!({"url": "https://example.com"})).await;
    assert!(!output.is_error, "{output:?}");
    assert_eq!(
        output.content[0]["text"].as_str().unwrap(),
        "Title: 标题\n\nContent:\n# 标题\n\n正文\n\nLinks found: 0"
    );
}

#[test]
fn test_markdown_title_skips_navigation_and_cleans_anchor_links() {
    // Crawl4AI 的 fit 输出常在 H1 前先给一段导航文本，标题要能往后找到
    let content =
        "Contents Menu Expand Light mode\n\n# Search API[¶](https://x.test#search-api)\n\nBody.";
    assert_eq!(
        markdown_title(content).as_deref(),
        Some("Search API"),
        "H1 前的导航文本不该被当成标题"
    );
    assert_eq!(markdown_title("no heading here"), None);
}

#[tokio::test]
async fn test_crawl4ai_fetch_reports_service_failure() {
    // `success: false` 时转发实例给的错误信息，而不是返回一段空正文
    let mock = MockOllama::new();
    mock.respond(
        "/md",
        200,
        r#"{"success":false,"error":"unsupported content type","markdown":""}"#,
    );
    let host = mock.serve().await;
    let ext = crawl4ai_ext(&host, Crawl4aiConfig::default());

    let output = call(
        &ext,
        "web_fetch",
        json!({"url": "https://example.com/x.pdf"}),
    )
    .await;
    assert!(output.is_error);
    let text = output.content[0]["text"].as_str().unwrap();
    assert!(
        text.contains("failed") && text.contains("unsupported content type"),
        "unexpected: {text}"
    );
}

#[tokio::test]
async fn test_crawl4ai_fetch_401_points_at_token_config() {
    let mock = MockOllama::new();
    mock.respond("/md", 401, r#"{"detail":"Authentication required"}"#);
    let host = mock.serve().await;
    let ext = crawl4ai_ext(&host, Crawl4aiConfig::default());

    let output = call(&ext, "web_fetch", json!({"url": "https://example.com"})).await;
    assert!(output.is_error);
    let text = output.content[0]["text"].as_str().unwrap();
    assert!(
        text.contains("webFetch.crawl4ai.apiKey") && text.contains("CRAWL4AI_TOKEN"),
        "unexpected: {text}"
    );
}

#[tokio::test]
async fn test_crawl4ai_fetch_422_points_at_filter_config() {
    let mock = MockOllama::new();
    mock.respond(
        "/md",
        422,
        r#"{"detail":[{"type":"enum","loc":["body","f"],"msg":"Input should be 'raw', 'fit', 'bm25' or 'llm'"}]}"#,
    );
    let host = mock.serve().await;
    let ext = crawl4ai_ext(&host, Crawl4aiConfig::default());

    let output = call(&ext, "web_fetch", json!({"url": "https://example.com"})).await;
    assert!(output.is_error);
    let text = output.content[0]["text"].as_str().unwrap();
    assert!(
        text.contains("webFetch.crawl4ai.filter") && text.contains("HTTP 422"),
        "unexpected: {text}"
    );
}

#[tokio::test]
async fn test_crawl4ai_fetch_connection_refused_message() {
    let ext = crawl4ai_ext("http://127.0.0.1:1", Crawl4aiConfig::default());
    let output = call(&ext, "web_fetch", json!({"url": "https://example.com"})).await;
    assert!(output.is_error);
    let text = output.content[0]["text"].as_str().unwrap();
    assert!(
        text.contains("Could not connect to the Crawl4AI instance at http://127.0.0.1:1/md"),
        "unexpected: {text}"
    );
}

#[tokio::test]
async fn test_crawl4ai_crawl_endpoint_returns_title_and_links() {
    // `/crawl` 的 JSON 里带 metadata.title 与 links：title/links 不再是空值
    let mock = MockOllama::new();
    mock.respond(
        "/crawl",
        200,
        r##"{"success":true,"results":[{
            "success":true,"error_message":"",
            "markdown":{"fit_markdown":"","raw_markdown":"# Example\n\nBody text."},
            "metadata":{"title":"Example Domain"},
            "links":{
                "internal":[{"href":"https://example.com/a"},{"href":"https://example.com/a"}],
                "external":[{"href":"https://iana.org/help"},{"href":"/relative"}]
            }
        }]}"##,
    );
    let host = mock.serve().await;
    let ext = crawl4ai_ext(
        &host,
        Crawl4aiConfig {
            endpoint: Some("crawl".into()),
            ..Default::default()
        },
    );

    let output = call(&ext, "web_fetch", json!({"url": "https://example.com"})).await;
    assert!(!output.is_error, "{output:?}");
    let text = output.content[0]["text"].as_str().unwrap();
    assert!(
        text.starts_with("Title: Example Domain\n\nContent:\n# Example\n\nBody text."),
        "unexpected: {text}"
    );
    // 只保留 http(s)、去重；相对链接与重复项丢弃
    assert!(
        text.ends_with("Links found: 2\n  - https://example.com/a\n  - https://iana.org/help"),
        "unexpected: {text}"
    );
    let details = output.details.as_ref().expect("details");
    assert_eq!(details["title"], "Example Domain");
    assert_eq!(
        details["links"],
        json!(["https://example.com/a", "https://iana.org/help"])
    );

    // 请求体是 Crawl4AI 的 `{urls: [...]}` 形状
    assert_eq!(mock.request(0).0, "/crawl");
    let req: Value = serde_json::from_str(&mock.request(0).1).expect("json body");
    assert_eq!(req["urls"], json!(["https://example.com"]));
}

#[tokio::test]
async fn test_crawl4ai_crawl_endpoint_prefers_fit_markdown() {
    let mock = MockOllama::new();
    mock.respond(
        "/crawl",
        200,
        r##"{"success":true,"results":[{
            "success":true,
            "markdown":{"fit_markdown":"# Fit\n\nOnly the article.","raw_markdown":"# Raw\n\nNav + article."},
            "metadata":{"title":"T"},
            "links":{"internal":[],"external":[]}
        }]}"##,
    );
    let host = mock.serve().await;
    let ext = crawl4ai_ext(
        &host,
        Crawl4aiConfig {
            endpoint: Some("crawl".into()),
            ..Default::default()
        },
    );

    let output = call(&ext, "web_fetch", json!({"url": "https://example.com"})).await;
    assert!(!output.is_error, "{output:?}");
    let details = output.details.as_ref().expect("details");
    // 实例启用 fit 生成时优先用 fit_markdown
    assert_eq!(details["content"], "# Fit\n\nOnly the article.");
}

#[tokio::test]
async fn test_crawl4ai_crawl_endpoint_reports_result_error() {
    let mock = MockOllama::new();
    mock.respond(
        "/crawl",
        200,
        r#"{"success":true,"results":[{"success":false,"error_message":"blocked by robots.txt"}]}"#,
    );
    let host = mock.serve().await;
    let ext = crawl4ai_ext(
        &host,
        Crawl4aiConfig {
            endpoint: Some("crawl".into()),
            ..Default::default()
        },
    );

    let output = call(&ext, "web_fetch", json!({"url": "https://example.com"})).await;
    assert!(output.is_error);
    let text = output.content[0]["text"].as_str().unwrap();
    assert!(text.contains("blocked by robots.txt"), "unexpected: {text}");
}

#[test]
fn test_crawl4ai_config_rejects_unknown_endpoint() {
    let target = resolve_fetch(
        &WebSearchConfig::default(),
        &WebFetchConfig {
            provider: Some("crawl4ai".into()),
            crawl4ai: Some(Crawl4aiConfig {
                base_url: Some("http://crawl.local:11235".into()),
                endpoint: Some("html".into()),
                ..Default::default()
            }),
        },
    );
    let FetchTarget::Invalid { message } = target else {
        panic!("expected invalid crawl4ai config");
    };
    assert!(
        message.contains("'md' or 'crawl'") && message.contains("'html'"),
        "unexpected: {message}"
    );
}

#[tokio::test]
async fn test_searxng_search_plus_crawl4ai_fetch() {
    // 目标组合：搜索走 SearXNG、抓取走 Crawl4AI（两个后端分开配置）
    let mock = MockOllama::new();
    mock.respond(
        "/search",
        200,
        r#"{"results":[
        {"title":"Rust","url":"https://rust-lang.org","content":"Systems language"}
    ]}"#,
    );
    mock.respond(
        "/md",
        200,
        r##"{"markdown":"# Rust\n\nFast.","success":true}"##,
    );
    let host = mock.serve().await;
    let ext = WebSearchExtension::from_configs(
        &WebSearchConfig {
            provider: Some("searxng".into()),
            searxng: Some(SearxngConfig {
                base_url: Some(host.clone()),
                ..Default::default()
            }),
            ..Default::default()
        },
        &WebFetchConfig {
            provider: Some("crawl4ai".into()),
            crawl4ai: Some(Crawl4aiConfig {
                base_url: Some(host),
                ..Default::default()
            }),
        },
    );

    let search = call(&ext, "web_search", json!({"query": "rust"})).await;
    assert!(!search.is_error, "{search:?}");
    let fetch = call(&ext, "web_fetch", json!({"url": "https://rust-lang.org"})).await;
    assert!(!fetch.is_error, "{fetch:?}");
    assert_eq!(
        fetch.content[0]["text"].as_str().unwrap(),
        "Title: Rust\n\nContent:\n# Rust\n\nFast.\n\nLinks found: 0"
    );

    let targets: Vec<String> = (0..mock.request_count())
        .map(|i| mock.request(i).0)
        .collect();
    assert_eq!(targets[0], "/search?q=rust&format=json&pageno=1");
    assert_eq!(targets[1], "/md");
}

// ============================================================================
// SearXNG 后端的 web_fetch
// ============================================================================

#[tokio::test]
async fn test_searxng_fetch_reports_missing_fetch_backend() {
    // SearXNG 只有搜索 API：写清楚该配哪个段，而不是发一个注定 404 的请求
    let mock = MockOllama::new();
    let ext = WebSearchExtension::new().with_searxng(&mock.serve().await);

    let output = call(&ext, "web_fetch", json!({"url": "https://example.com"})).await;
    assert!(output.is_error);
    let text = output.content[0]["text"].as_str().unwrap();
    assert!(
        text.contains("no backend available")
            && text.contains("webFetch.provider")
            && text.contains("'crawl4ai'"),
        "unexpected: {text}"
    );
    // 不产生任何网络请求
    assert_eq!(mock.request_count(), 0);
}
