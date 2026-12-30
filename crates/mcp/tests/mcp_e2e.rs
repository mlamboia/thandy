use std::{
    collections::BTreeSet,
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use thandy_mcp::{
    context::CallContext,
    protocol::{MAX_FRAME_BYTES, parse_message},
    security::Scopes,
    server::{McpServer, RATE_LIMITED, REQUEST_CANCELLED, ServerConfig},
    service::McpService,
    tools,
    transports::{FrameRead, read_frame},
};
use thandy_storage::ExecutionRecord;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::mpsc,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

struct Sandbox {
    dir: PathBuf,
    service: Arc<McpService>,
}

impl Sandbox {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("thandy-mcp-test-{}", Uuid::new_v4()));
        let service = McpService::open(&dir).expect("open service");
        Self { dir, service }
    }

    async fn server(&self, scopes: Scopes) -> (Arc<McpServer>, String, String) {
        let (session, token) = self
            .service
            .create_session("test", "integration-test", "stdio", &scopes)
            .expect("create session");
        let server = Arc::new(McpServer::new(
            self.service.clone(),
            session.id.clone(),
            ServerConfig::unlimited_rate(),
        ));
        let response = rpc(
            &server,
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "integration-test", "version": "1"}
            }),
        )
        .await;
        assert!(
            response.get("result").is_some(),
            "initialize failed: {response}"
        );
        assert!(
            server
                .handle_bytes(
                    br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
                    None
                )
                .await
                .is_none()
        );
        (server, session.id, token)
    }

    async fn all_server(&self) -> Arc<McpServer> {
        self.server(Scopes::all()).await.0
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

async fn rpc(server: &McpServer, method: &str, params: Value) -> Value {
    let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let frame = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
    server
        .handle_bytes(&serde_json::to_vec(&frame).unwrap(), None)
        .await
        .expect("request produces a response")
}

async fn call_raw(server: &McpServer, name: &str, arguments: Value) -> Value {
    rpc(
        server,
        "tools/call",
        json!({"name": name, "arguments": arguments}),
    )
    .await
}

async fn call_tool(server: &McpServer, name: &str, arguments: Value) -> Result<Value, Value> {
    let response = call_raw(server, name, arguments).await;
    if let Some(error) = response.get("error") {
        return Err(error.clone());
    }
    let result = response.get("result").expect("result");
    if result.get("isError").and_then(Value::as_bool) == Some(true) {
        return Err(result.clone());
    }
    Ok(result
        .get("structuredContent")
        .cloned()
        .unwrap_or_else(|| result.clone()))
}

async fn ok(server: &McpServer, name: &str, arguments: Value) -> Value {
    match call_tool(server, name, arguments).await {
        Ok(value) => value,
        Err(error) => panic!("tool {name} failed: {error}"),
    }
}

async fn err(server: &McpServer, name: &str, arguments: Value) -> Value {
    match call_tool(server, name, arguments).await {
        Ok(value) => panic!("tool {name} unexpectedly succeeded: {value}"),
        Err(error) => error,
    }
}

fn error_code(error: &Value) -> i64 {
    error["code"].as_i64().unwrap_or_default()
}

fn error_message(error: &Value) -> String {
    error["message"].as_str().unwrap_or_default().to_owned()
}

async fn read_resource(server: &McpServer, uri: &str) -> Result<Value, Value> {
    let response = rpc(server, "resources/read", json!({"uri": uri})).await;
    if let Some(error) = response.get("error") {
        return Err(error.clone());
    }
    Ok(response["result"]["contents"][0].clone())
}

#[derive(Debug, Clone)]
struct Captured {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: String,
}

impl Captured {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

struct LoopbackServer {
    addr: SocketAddr,
    captured: Arc<Mutex<Vec<Captured>>>,
    shutdown: CancellationToken,
}

impl LoopbackServer {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let captured = Arc::new(Mutex::new(Vec::new()));
        let shutdown = CancellationToken::new();
        let task_captured = captured.clone();
        let task_shutdown = shutdown.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    () = task_shutdown.cancelled() => break,
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { continue };
                        let captured = task_captured.clone();
                        tokio::spawn(async move {
                            let _ = handle_loopback(stream, captured).await;
                        });
                    }
                }
            }
        });
        Self {
            addr,
            captured,
            shutdown,
        }
    }

    fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn requests(&self) -> Vec<Captured> {
        self.captured.lock().unwrap().clone()
    }
}

impl Drop for LoopbackServer {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

async fn handle_loopback(
    mut stream: TcpStream,
    captured: Arc<Mutex<Vec<Captured>>>,
) -> std::io::Result<()> {
    let mut buffer = Vec::new();
    let mut chunk = [0_u8; 4096];
    let header_end = loop {
        if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break position + 4;
        }
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            return Ok(());
        }
        buffer.extend_from_slice(&chunk[..read]);
        if buffer.len() > 256 * 1024 {
            return Ok(());
        }
    };
    let header_text = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
    let mut lines = header_text.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_owned();
    let path = parts.next().unwrap_or("/").to_owned();
    let mut headers = Vec::new();
    let mut content_length = 0usize;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            let name = name.trim().to_owned();
            let value = value.trim().to_owned();
            if name.eq_ignore_ascii_case("content-length") {
                content_length = value.parse().unwrap_or(0);
            }
            headers.push((name, value));
        }
    }
    let mut body = buffer[header_end..].to_vec();
    while body.len() < content_length {
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..read]);
    }
    let body = String::from_utf8_lossy(&body[..body.len().min(content_length.max(body.len()))])
        .into_owned();
    let record = Captured {
        method: method.clone(),
        path: path.clone(),
        headers: headers.clone(),
        body: body.clone(),
    };
    captured.lock().unwrap().push(record);

    let authorization = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("authorization"))
        .map(|(_, value)| value.clone())
        .unwrap_or_default();
    let (status, body) = if path.starts_with("/api/slow") {
        tokio::time::sleep(Duration::from_millis(700)).await;
        (200, json!({"slow": true}).to_string())
    } else if path.starts_with("/api/status") {
        (503, json!({"error": "down"}).to_string())
    } else if path.starts_with("/api/echo") {
        (
            200,
            json!({
                "ok": true,
                "method": method,
                "path": path,
                "authorization": authorization,
                "body": body
            })
            .to_string(),
        )
    } else {
        (404, json!({"error": "not found"}).to_string())
    };
    let response = format!(
        "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await?;
    stream.flush().await
}

async fn simple_http_request(addr: SocketAddr, raw_request: &str) -> String {
    let mut stream = TcpStream::connect(addr).await.expect("connect");
    stream
        .write_all(raw_request.as_bytes())
        .await
        .expect("write");
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await.expect("read");
    String::from_utf8_lossy(&response).into_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn protocol_negotiation_pagination_prompts_and_resources() {
    let sandbox = Sandbox::new();
    let (session, _token) = sandbox
        .service
        .create_session("proto", "test", "stdio", &Scopes::all())
        .unwrap();
    let server = Arc::new(McpServer::new(
        sandbox.service.clone(),
        session.id.clone(),
        ServerConfig::unlimited_rate(),
    ));

    // Before initialize: ping works, everything else is rejected.
    let pong = rpc(&server, "ping", json!({})).await;
    assert_eq!(pong["result"], json!({}));
    let not_ready = rpc(&server, "tools/list", json!({})).await;
    assert_eq!(error_code(&not_ready["error"]), -32600);
    assert_eq!(not_ready["error"]["data"]["kind"], "not_initialized");

    // Unsupported protocol versions negotiate down to the default.
    let old = rpc(
        &server,
        "initialize",
        json!({"protocolVersion": "2020-01-01", "capabilities": {}}),
    )
    .await;
    assert_eq!(old["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(old["result"]["serverInfo"]["name"], "thandy-mcp");
    for capability in ["tools", "resources", "prompts", "logging"] {
        assert!(old["result"]["capabilities"].get(capability).is_some());
    }
    // Supported older version is negotiated verbatim.
    let older = rpc(
        &server,
        "initialize",
        json!({"protocolVersion": "2024-11-05", "capabilities": {}}),
    )
    .await;
    assert_eq!(older["result"]["protocolVersion"], "2024-11-05");
    assert!(server.is_initialized());
    assert!(
        server
            .handle_bytes(
                br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
                None
            )
            .await
            .is_none()
    );
    assert!(
        server
            .handle_bytes(
                br#"{"jsonrpc":"2.0","method":"notifications/unknown"}"#,
                None
            )
            .await
            .is_none()
    );

    // tools/list pagination yields the complete catalog exactly once.
    let expected: BTreeSet<String> = tools::list_tools()
        .into_iter()
        .map(|tool| tool["name"].as_str().unwrap().to_owned())
        .collect();
    let mut seen = BTreeSet::new();
    let mut cursor: Option<String> = None;
    let mut pages = 0;
    loop {
        let params = cursor
            .as_ref()
            .map(|cursor| json!({"cursor": cursor}))
            .unwrap_or_else(|| json!({}));
        let page = rpc(&server, "tools/list", params).await;
        let tools_page = page["result"]["tools"].as_array().expect("tools array");
        assert!(!tools_page.is_empty());
        pages += 1;
        for tool in tools_page {
            let name = tool["name"].as_str().unwrap().to_owned();
            assert!(seen.insert(name), "duplicate tool across pages");
            assert!(tool["inputSchema"].is_object());
            assert!(tool["outputSchema"].is_object());
            assert!(tool["annotations"]["readOnlyHint"].is_boolean());
        }
        match page["result"].get("nextCursor").and_then(Value::as_str) {
            Some(next) => cursor = Some(next.to_owned()),
            None => break,
        }
    }
    assert!(pages >= 2, "expected paginated tool catalog");
    assert_eq!(seen, expected);

    let bad_cursor = rpc(&server, "tools/list", json!({"cursor": "garbage!"})).await;
    assert_eq!(error_code(&bad_cursor["error"]), -32602);

    // resources/list, templates and docs.
    let resources = rpc(&server, "resources/list", json!({})).await;
    let docs = resources["result"]["resources"].as_array().unwrap();
    assert_eq!(docs.len(), 3);
    assert!(docs.iter().all(|doc| doc["mimeType"] == "text/markdown"));
    let templates = rpc(&server, "resources/templates/list", json!({})).await;
    let template_uris: Vec<String> = templates["result"]["resourceTemplates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|template| template["uriTemplate"].as_str().unwrap().to_owned())
        .collect();
    for expected in [
        "thandy://workspace/{id}",
        "thandy://collection/{id}",
        "thandy://folder/{id}",
        "thandy://request/{id}",
        "thandy://request/{id}/schema",
        "thandy://history/{id}",
        "thandy://execution/{id}",
    ] {
        assert!(
            template_uris.contains(&expected.to_owned()),
            "missing {expected}"
        );
    }
    let doc = read_resource(&server, "thandy://docs/request-dsl")
        .await
        .unwrap();
    assert_eq!(doc["mimeType"], "text/markdown");
    assert!(doc["text"].as_str().unwrap().contains("request DSL"));
    let doc = read_resource(&server, "thandy://docs/variable-precedence")
        .await
        .unwrap();
    assert!(doc["text"].as_str().unwrap().contains("Workspace"));
    let doc = read_resource(&server, "thandy://docs/import-format")
        .await
        .unwrap();
    assert!(doc["text"].as_str().unwrap().contains("THANDY-API-EXPORT"));
    let missing = read_resource(&server, "thandy://docs/unknown")
        .await
        .unwrap_err();
    assert_eq!(error_code(&missing), -32002);
    let bad_uri = read_resource(&server, "https://example.test/x")
        .await
        .unwrap_err();
    assert_eq!(error_code(&bad_uri), -32602);

    // Active workspace resource is JSON and default workspace created lazily.
    let workspace = read_resource(&server, "thandy://workspace/active")
        .await
        .unwrap();
    assert_eq!(workspace["mimeType"], "application/json");
    let parsed: Value = serde_json::from_str(workspace["text"].as_str().unwrap()).unwrap();
    assert_eq!(parsed["name"], "Default workspace");
    let workspace_id = parsed["id"].as_str().unwrap().to_owned();
    let workspace_by_id = read_resource(&server, &format!("thandy://workspace/{workspace_id}"))
        .await
        .unwrap();
    assert_eq!(workspace_by_id["text"], workspace["text"]);
    let package = read_resource(
        &server,
        &format!("thandy://workspace/{workspace_id}/package"),
    )
    .await
    .unwrap();
    assert_eq!(package["mimeType"], "application/vnd.thandy.package+json");

    // Prompts list/get and required args validation.
    let prompts = rpc(&server, "prompts/list", json!({})).await;
    let names: Vec<String> = prompts["result"]["prompts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|prompt| prompt["name"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(names.len(), 5);
    for expected in [
        "debug-failed-request",
        "document-endpoint",
        "generate-tests",
        "migrate-collection",
        "review-secrets",
    ] {
        assert!(names.contains(&expected.to_owned()));
    }
    let missing_arg = rpc(
        &server,
        "prompts/get",
        json!({"name": "document-endpoint", "arguments": {}}),
    )
    .await;
    assert_eq!(error_code(&missing_arg["error"]), -32602);
    let unknown_prompt = rpc(
        &server,
        "prompts/get",
        json!({"name": "does-not-exist", "arguments": {}}),
    )
    .await;
    assert_eq!(error_code(&unknown_prompt["error"]), -32002);
    let review = rpc(
        &server,
        "prompts/get",
        json!({"name": "review-secrets", "arguments": {}}),
    )
    .await;
    assert!(
        review["result"]["messages"][0]["content"]["text"]
            .as_str()
            .unwrap()
            .contains("missing_secret_names")
    );

    // Logging, unknown methods and malformed frames.
    let level = rpc(&server, "logging/setLevel", json!({"level": "debug"})).await;
    assert_eq!(level["result"], json!({}));
    let bad_level = rpc(&server, "logging/setLevel", json!({"level": "loud"})).await;
    assert_eq!(error_code(&bad_level["error"]), -32602);
    let unknown_method = rpc(&server, "does/notExist", json!({})).await;
    assert_eq!(error_code(&unknown_method["error"]), -32601);
    let malformed = server
        .handle_bytes(b"{not json", None)
        .await
        .expect("parse error response");
    assert_eq!(error_code(&malformed["error"]), -32700);
    let oversized = vec![b'x'; MAX_FRAME_BYTES + 1];
    let oversized = server.handle_bytes(&oversized, None).await.unwrap();
    assert_eq!(error_code(&oversized["error"]), -32600);

    // Rate limit produces a structured retryable error.
    let limited_session = sandbox
        .service
        .create_session("limited", "test", "stdio", &Scopes::all())
        .unwrap();
    let limited = Arc::new(McpServer::new(
        sandbox.service.clone(),
        limited_session.0.id,
        ServerConfig {
            rate_limit_per_minute: 2,
            ..ServerConfig::default()
        },
    ));
    rpc(&limited, "initialize", json!({})).await;
    rpc(&limited, "ping", json!({})).await;
    let third = rpc(&limited, "ping", json!({})).await;
    assert_eq!(error_code(&third["error"]), RATE_LIMITED);
    assert_eq!(third["error"]["data"]["kind"], "rate_limited");
    assert!(third["error"]["data"]["retryAfterMs"].as_i64().unwrap() >= 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_schema_tool_has_a_service_dispatch() {
    let sandbox = Sandbox::new();
    let server = sandbox.all_server().await;
    let ctx = CallContext::new("dispatch-check", Scopes::all());
    for tool in tools::list_tools() {
        let name = tool["name"].as_str().unwrap();
        let result = sandbox.service.call_tool(&ctx, name, &json!({})).await;
        match result {
            Ok(_) => {}
            Err(error) => {
                let message = error.to_string();
                assert!(
                    !message.contains("unknown tool"),
                    "schema tool {name} has no service dispatch: {message}"
                );
            }
        }
        // Every listed tool is callable through the protocol with valid params
        // shape (empty object either succeeds or fails validation semantically,
        // never with METHOD_NOT_FOUND).
        let response = call_raw(&server, name, json!({})).await;
        if let Some(error) = response.get("error") {
            assert_ne!(error_code(error), -32601, "tool {name} missing");
            assert_ne!(error_code(error), -32001, "all scopes should allow {name}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn permission_matrix_separates_capabilities() {
    let sandbox = Sandbox::new();
    let read_only = sandbox.server(Scopes::read_only()).await.0;
    let read_tools = [
        "workspace.list",
        "workspace.get",
        "collection.list",
        "folder.list",
        "request.list",
        "request.get",
        "variable.list",
        "variable.resolve",
        "history.list",
        "history.get",
        "execution.list",
        "execution.get",
        "shortcut.list",
        "webhook.list",
        "settings.get",
        "response.inspect",
        "secret.list",
    ];
    for tool in read_tools {
        let arguments = match tool {
            "workspace.get" => json!({}),
            "collection.list" => json!({}),
            "folder.list" => json!({"collection_id": Uuid::new_v4().to_string()}),
            "request.list" | "variable.list" | "variable.resolve" => json!({}),
            "request.get" => json!({"request_id": Uuid::new_v4().to_string()}),
            "history.get" | "execution.get" => json!({"execution_id": Uuid::new_v4().to_string()}),
            "settings.get" => json!({"key": "clipboard.limit"}),
            "response.inspect" => json!({"status": 200, "body": "{\"ok\":true}"}),
            _ => json!({}),
        };
        let response = call_raw(&read_only, tool, arguments).await;
        if let Some(error) = response.get("error") {
            assert_ne!(
                error_code(error),
                -32001,
                "read-only token should pass scope check for {tool}: {error}"
            );
            assert_eq!(
                error["data"]["kind"], "not_found",
                "unexpected error for {tool}: {error}"
            );
        }
    }

    let denied = [
        ("workspace.create", json!({"name": "x"})),
        (
            "collection.create",
            json!({"collection_id": Uuid::new_v4().to_string(), "name": "x"}),
        ),
        (
            "request.create",
            json!({"collection_id": Uuid::new_v4().to_string(), "name": "x"}),
        ),
        (
            "request.delete",
            json!({"request_id": Uuid::new_v4().to_string()}),
        ),
        (
            "variable.set",
            json!({"scope": "workspace", "name": "x", "value": "y"}),
        ),
        (
            "variable.delete",
            json!({"scope": "workspace", "name": "x"}),
        ),
        ("environment.select", json!({})),
        ("history.clear", json!({})),
        ("history.replay", json!({"execution_id": "x"})),
        ("shortcut.create", json!({"name": "x"})),
        (
            "shortcut.update",
            json!({"shortcut_id": Uuid::new_v4().to_string()}),
        ),
        (
            "shortcut.delete",
            json!({"shortcut_id": Uuid::new_v4().to_string()}),
        ),
        (
            "shortcut.run",
            json!({"shortcut_id": Uuid::new_v4().to_string()}),
        ),
        ("webhook.create", json!({"name": "x"})),
        (
            "webhook.update",
            json!({"webhook_id": Uuid::new_v4().to_string()}),
        ),
        (
            "webhook.delete",
            json!({"webhook_id": Uuid::new_v4().to_string()}),
        ),
        (
            "webhook.start",
            json!({"webhook_id": Uuid::new_v4().to_string()}),
        ),
        (
            "webhook.stop",
            json!({"webhook_id": Uuid::new_v4().to_string()}),
        ),
        ("export.workspace", json!({"passphrase": "x"})),
        (
            "export.collection",
            json!({"collection_id": Uuid::new_v4().to_string(), "passphrase": "x"}),
        ),
        ("export.shortcuts", json!({"passphrase": "x"})),
        (
            "import.package",
            json!({"passphrase": "x", "package_base64": "e30="}),
        ),
        (
            "request.prepare",
            json!({"request_id": Uuid::new_v4().to_string()}),
        ),
        (
            "request.send",
            json!({"request_id": Uuid::new_v4().to_string()}),
        ),
        ("secret.set", json!({"name": "X", "value": "secret"})),
        ("secret.delete", json!({"name": "X"})),
    ];
    for (tool, arguments) in denied {
        let response = call_raw(&read_only, tool, arguments).await;
        let error = response
            .get("error")
            .unwrap_or_else(|| panic!("{tool} should be denied"));
        assert_eq!(
            error_code(error),
            -32001,
            "{tool} should be denied: {error}"
        );
        assert_eq!(error["data"]["kind"], "missing_capability", "{tool}");
    }
    // Read-only tools/list is filtered to capability-compatible tools.
    let listed = rpc(&read_only, "tools/list", json!({})).await;
    let names: Vec<String> = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap().to_owned())
        .collect();
    assert!(names.contains(&"workspace.list".to_owned()));
    assert!(!names.contains(&"workspace.create".to_owned()));
    assert!(!names.contains(&"request.send".to_owned()));
    assert!(!names.contains(&"secret.set".to_owned()));
    assert!(!names.contains(&"export.workspace".to_owned()));

    // Export-only token can export but cannot mutate or import.
    let export_only = sandbox.server(Scopes(vec!["export".to_owned()])).await.0;
    ok(
        &export_only,
        "export.workspace",
        json!({"passphrase": "pw"}),
    )
    .await;
    let denied_import = err(
        &export_only,
        "import.package",
        json!({"passphrase": "pw", "package_base64": "e30="}),
    )
    .await;
    assert_eq!(denied_import["data"]["kind"], "missing_capability");
    let denied_create = err(&export_only, "workspace.create", json!({"name": "x"})).await;
    assert_eq!(denied_create["data"]["kind"], "missing_capability");

    // Write-only token cannot send or read workspace data.
    let write_only = sandbox.server(Scopes(vec!["write".to_owned()])).await.0;
    let denied_send = err(
        &write_only,
        "request.send",
        json!({"request_id": Uuid::new_v4().to_string()}),
    )
    .await;
    assert_eq!(denied_send["data"]["kind"], "missing_capability");
    let denied_read = err(&write_only, "workspace.list", json!({})).await;
    assert_eq!(denied_read["data"]["kind"], "missing_capability");
    let denied_secret = err(
        &write_only,
        "secret.set",
        json!({"name": "X", "value": "secret"}),
    )
    .await;
    assert_eq!(denied_secret["data"]["kind"], "missing_capability");

    // Write scope alone cannot mark variables secret: service enforces secrets:write.
    ok(
        &write_only,
        "variable.set",
        json!({"scope": "workspace", "name": "plain", "value": "visible"}),
    )
    .await;
    let forbidden = err(
        &write_only,
        "variable.set",
        json!({"scope": "workspace", "name": "wse", "value": "secret", "secret": true}),
    )
    .await;
    assert_eq!(error_code(&forbidden), -32001);
    assert_eq!(forbidden["data"]["kind"], "forbidden");
    let denied_resources = rpc(
        &write_only,
        "resources/read",
        json!({"uri": "thandy://docs/request-dsl"}),
    )
    .await;
    assert_eq!(error_code(&denied_resources["error"]), -32001);

    // Execute token can prepare/send but not mutate collections or clear history.
    let execute_only = sandbox.server(Scopes(vec!["execute".to_owned()])).await.0;
    let denied = err(&execute_only, "collection.create", json!({"name": "x"})).await;
    assert_eq!(denied["data"]["kind"], "missing_capability");
    let denied = err(&execute_only, "history.clear", json!({})).await;
    assert_eq!(denied["data"]["kind"], "missing_capability");

    // Revoked session fails on the very next call.
    let (revoked_server, session_id, _) = sandbox.server(Scopes::all()).await;
    assert!(sandbox.service.revoke_session(&session_id).unwrap());
    let response = call_raw(&revoked_server, "workspace.list", json!({})).await;
    assert_eq!(error_code(&response["error"]), -32001);
    assert_eq!(response["error"]["data"]["kind"], "session_revoked");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn crud_resources_secrets_and_settings() {
    let sandbox = Sandbox::new();
    let server = sandbox.all_server().await;
    let loopback = LoopbackServer::start().await;
    let base_url = loopback.base_url();

    let list = ok(&server, "workspace.list", json!({})).await;
    let default_workspace = list["active_workspace_id"].as_str().unwrap().to_owned();
    let last_delete = err(
        &server,
        "workspace.delete",
        json!({"workspace_id": default_workspace}),
    )
    .await;
    assert_eq!(error_code(&last_delete), -32003);
    assert!(error_message(&last_delete).contains("last workspace"));

    // Workspace CRUD.
    let created = ok(&server, "workspace.create", json!({"name": "Orders API"})).await;
    let workspace_id = created["id"].as_str().unwrap().to_owned();
    let duplicate = ok(
        &server,
        "workspace.duplicate",
        json!({"workspace_id": workspace_id, "name": "Orders API"}),
    )
    .await;
    let duplicate_id = duplicate["id"].as_str().unwrap().to_owned();
    assert_ne!(duplicate_id, workspace_id);
    ok(
        &server,
        "workspace.rename",
        json!({"workspace_id": workspace_id, "name": "Orders"}),
    )
    .await;
    let fetched = ok(
        &server,
        "workspace.get",
        json!({"workspace_id": workspace_id}),
    )
    .await;
    assert_eq!(fetched["name"], "Orders");
    ok(
        &server,
        "workspace.delete",
        json!({"workspace_id": duplicate_id}),
    )
    .await;

    // Collection CRUD, move, reorder.
    let collections = ok(
        &server,
        "collection.list",
        json!({"workspace_id": workspace_id}),
    )
    .await;
    assert_eq!(collections["collections"].as_array().unwrap().len(), 1);
    let collection = ok(
        &server,
        "collection.create",
        json!({"workspace_id": workspace_id, "name": "Customers"}),
    )
    .await;
    let collection_id = collection["id"].as_str().unwrap().to_owned();
    ok(
        &server,
        "collection.rename",
        json!({"collection_id": collection_id, "name": "Customers v2"}),
    )
    .await;
    let duplicate = ok(
        &server,
        "collection.duplicate",
        json!({"collection_id": collection_id}),
    )
    .await;
    let duplicate_collection = duplicate["id"].as_str().unwrap().to_owned();
    ok(
        &server,
        "collection.move",
        json!({"collection_id": duplicate_collection, "workspace_id": default_workspace}),
    )
    .await;
    ok(
        &server,
        "collection.reorder",
        json!({"collection_id": duplicate_collection, "index": 0}),
    )
    .await;
    ok(
        &server,
        "collection.delete",
        json!({"collection_id": duplicate_collection}),
    )
    .await;
    let listed = ok(
        &server,
        "collection.list",
        json!({"workspace_id": workspace_id, "limit": 1}),
    )
    .await;
    assert_eq!(listed["total"], 2);
    assert_eq!(listed["collections"].as_array().unwrap().len(), 1);
    assert!(listed["next_cursor"].is_string());

    // Environment + variables.
    let environment = ok(
        &server,
        "environment.create",
        json!({"workspace_id": workspace_id, "name": "Staging"}),
    )
    .await;
    let environment_id = environment["id"].as_str().unwrap().to_owned();
    ok(
        &server,
        "environment.rename",
        json!({"environment_id": environment_id, "name": "Prod"}),
    )
    .await;
    let selected = ok(
        &server,
        "environment.select",
        json!({"workspace_id": workspace_id, "environment_id": environment_id}),
    )
    .await;
    assert_eq!(selected["active_environment"], environment_id);

    ok(
        &server,
        "variable.set",
        json!({"scope": "environment", "environment_id": environment_id, "name": "base_url", "value": base_url}),
    )
    .await;
    ok(
        &server,
        "variable.set",
        json!({"scope": "workspace", "workspace_id": workspace_id, "name": "api_prefix", "value": "/api"}),
    )
    .await;
    ok(
        &server,
        "variable.set",
        json!({"scope": "collection", "collection_id": collection_id, "name": "version", "value": "v1"}),
    )
    .await;
    ok(
        &server,
        "variable.set",
        json!({"scope": "workspace", "workspace_id": workspace_id, "name": "ws_secret", "value": "workspace-secret-value", "secret": true}),
    )
    .await;
    let all_variables = ok(
        &server,
        "variable.list",
        json!({"workspace_id": workspace_id}),
    )
    .await;
    let variables_text = all_variables.to_string();
    assert!(!variables_text.contains("workspace-secret-value"));
    assert!(variables_text.contains("[REDACTED]"));
    let workspace_json = ok(
        &server,
        "workspace.get",
        json!({"workspace_id": workspace_id}),
    )
    .await;
    assert!(
        !workspace_json
            .to_string()
            .contains("workspace-secret-value")
    );

    // Vault secrets are write-only.
    ok(
        &server,
        "secret.set",
        json!({"name": "API_TOKEN", "value": "super-secret-token-123"}),
    )
    .await;
    ok(
        &server,
        "secret.set",
        json!({"name": "UNUSED_KEY", "value": "unused-secret-value"}),
    )
    .await;
    let bad_secret = err(
        &server,
        "secret.set",
        json!({"name": "bad name", "value": "x"}),
    )
    .await;
    assert_eq!(error_code(&bad_secret), -32602);
    let secrets = ok(&server, "secret.list", json!({})).await;
    assert_eq!(secrets["secrets"], json!(["API_TOKEN", "UNUSED_KEY"]));
    assert!(!secrets.to_string().contains("super-secret-token-123"));

    // Folders.
    let folder = ok(
        &server,
        "folder.create",
        json!({"collection_id": collection_id, "name": "Admin"}),
    )
    .await;
    let folder_id = folder["id"].as_str().unwrap().to_owned();
    let nested = ok(
        &server,
        "folder.create",
        json!({"collection_id": collection_id, "parent_folder_id": folder_id, "name": "Nested"}),
    )
    .await;
    let nested_id = nested["id"].as_str().unwrap().to_owned();
    ok(
        &server,
        "folder.rename",
        json!({"folder_id": folder_id, "name": "Admin v2"}),
    )
    .await;
    let folder_list = ok(
        &server,
        "folder.list",
        json!({"collection_id": collection_id, "parent_folder_id": folder_id, "recursive": true}),
    )
    .await;
    assert_eq!(folder_list["folders"].as_array().unwrap().len(), 1);
    assert_eq!(folder_list["folders"][0]["id"], nested_id);
    ok(
        &server,
        "folder.move",
        json!({"folder_id": nested_id, "collection_id": collection_id}),
    )
    .await;
    ok(
        &server,
        "folder.reorder",
        json!({"folder_id": nested_id, "index": 0}),
    )
    .await;
    let duplicate_folder = ok(
        &server,
        "folder.duplicate",
        json!({"folder_id": folder_id, "name": "Admin copy"}),
    )
    .await;
    let duplicate_folder_id = duplicate_folder["id"].as_str().unwrap().to_owned();
    ok(
        &server,
        "folder.delete",
        json!({"folder_id": duplicate_folder_id}),
    )
    .await;

    // Request CRUD.
    let request = ok(
        &server,
        "request.create",
        json!({
            "collection_id": collection_id,
            "folder_id": folder_id,
            "name": "Echo",
            "description": "Echo endpoint",
            "method": "POST",
            "url": "{{base_url}}{{api_prefix}}/echo",
            "headers": [{"name": "X-Test", "value": "{{version}}"}],
            "body": {"type": "json", "raw": "{\"name\":\"{{input.text}}\"}"},
            "auth": {"type": "bearer", "token": "{{secret.API_TOKEN}}"},
            "timeout_ms": 5000,
            "response_kind": "json",
            "follow_redirects": false
        }),
    )
    .await;
    let request_id = request["id"].as_str().unwrap().to_owned();
    ok(
        &server,
        "request.update",
        json!({"request_id": request_id, "description": "Updated description"}),
    )
    .await;
    let request_get = ok(&server, "request.get", json!({"request_id": request_id})).await;
    assert_eq!(request_get["request"]["description"], "Updated description");
    assert_eq!(request_get["request"]["method"], "POST");
    assert!(!request_get.to_string().contains("super-secret-token-123"));

    ok(
        &server,
        "variable.set",
        json!({"scope": "request", "request_id": request_id, "name": "version", "value": "v2"}),
    )
    .await;
    let resolved = ok(
        &server,
        "variable.resolve",
        json!({
            "workspace_id": workspace_id,
            "collection_id": collection_id,
            "folder_path": [folder_id],
            "request_id": request_id,
            "variables": {"extra": 7, "flag": true}
        }),
    )
    .await;
    assert_eq!(resolved["variables"]["version"], "v2");
    assert_eq!(resolved["variables"]["base_url"], base_url);
    assert_eq!(resolved["variables"]["ws_secret"], "[REDACTED]");
    assert_eq!(resolved["variables"]["extra"], "7");
    assert!(
        resolved["secret_names"]
            .as_array()
            .unwrap()
            .contains(&json!("ws_secret"))
    );
    assert!(!resolved.to_string().contains("workspace-secret-value"));

    let request_list = ok(
        &server,
        "request.list",
        json!({"workspace_id": workspace_id, "query": "echo", "method": "post"}),
    )
    .await;
    assert_eq!(request_list["total"], 1);
    assert_eq!(request_list["requests"][0]["id"], request_id);
    ok(
        &server,
        "variable.delete",
        json!({"scope": "request", "request_id": request_id, "name": "version"}),
    )
    .await;
    let resolved = ok(
        &server,
        "variable.resolve",
        json!({"workspace_id": workspace_id, "collection_id": collection_id, "folder_path": [folder_id], "request_id": request_id}),
    )
    .await;
    assert_eq!(resolved["variables"]["version"], "v1");

    let duplicate_request = ok(
        &server,
        "request.duplicate",
        json!({"request_id": request_id, "name": "Echo copy"}),
    )
    .await;
    let duplicate_request_id = duplicate_request["id"].as_str().unwrap().to_owned();
    ok(
        &server,
        "request.move",
        json!({"request_id": duplicate_request_id, "collection_id": collection_id}),
    )
    .await;
    ok(
        &server,
        "request.reorder",
        json!({"request_id": duplicate_request_id, "index": 0}),
    )
    .await;
    ok(
        &server,
        "request.delete",
        json!({"request_id": duplicate_request_id}),
    )
    .await;

    // Response inspection redacts headers and projects JSON pointers.
    let inspected = ok(
        &server,
        "response.inspect",
        json!({
            "status": 200,
            "headers": {"Content-Type": "application/json", "Authorization": "Bearer top-secret"},
            "content_type": "application/json",
            "body": {"value": {"token": "abc"}, "items": [1,2,3]},
            "json_pointer": "/value/token"
        }),
    )
    .await;
    assert_eq!(inspected["projection"], "[REDACTED]");
    assert!(!inspected.to_string().contains("top-secret"));
    assert!(!inspected.to_string().contains("abc"));

    // Settings whitelist.
    let setting = ok(&server, "settings.get", json!({"key": "clipboard.limit"})).await;
    assert_eq!(setting["settings"]["clipboard.limit"], 100);
    let denied = err(&server, "settings.get", json!({"key": "desktop.private"})).await;
    assert_eq!(error_code(&denied), -32602);

    // Resources for entities.
    let workspace_resource = read_resource(&server, &format!("thandy://workspace/{workspace_id}"))
        .await
        .unwrap();
    assert!(
        !workspace_resource["text"]
            .as_str()
            .unwrap()
            .contains("workspace-secret-value")
    );
    let collection_resource =
        read_resource(&server, &format!("thandy://collection/{collection_id}"))
            .await
            .unwrap();
    let collection_value: Value =
        serde_json::from_str(collection_resource["text"].as_str().unwrap()).unwrap();
    assert_eq!(collection_value["collection"]["name"], "Customers v2");
    let folder_resource = read_resource(&server, &format!("thandy://folder/{folder_id}"))
        .await
        .unwrap();
    let folder_value: Value =
        serde_json::from_str(folder_resource["text"].as_str().unwrap()).unwrap();
    assert_eq!(folder_value["folder"]["name"], "Admin v2");
    let request_resource = read_resource(&server, &format!("thandy://request/{request_id}"))
        .await
        .unwrap();
    let request_value: Value =
        serde_json::from_str(request_resource["text"].as_str().unwrap()).unwrap();
    assert_eq!(request_value["request"]["name"], "Echo");
    let schema = read_resource(&server, &format!("thandy://request/{request_id}/schema"))
        .await
        .unwrap();
    assert_eq!(schema["mimeType"], "application/json");
    let schema_value: Value = serde_json::from_str(schema["text"].as_str().unwrap()).unwrap();
    assert_eq!(schema_value["method"], "POST");
    assert_eq!(schema_value["example_body"]["name"], "{{input.text}}");

    // Prompts can read redacted project data.
    let prompt = rpc(
        &server,
        "prompts/get",
        json!({"name": "document-endpoint", "arguments": {"request_id": request_id}}),
    )
    .await;
    let text = prompt["result"]["messages"][0]["content"]["text"]
        .as_str()
        .unwrap();
    assert!(text.contains("Echo"));
    assert!(!text.contains("super-secret-token-123"));
    let prompt = rpc(
        &server,
        "prompts/get",
        json!({"name": "generate-tests", "arguments": {"request_id": request_id}}),
    )
    .await;
    assert!(
        prompt["result"]["messages"][0]["content"]["text"]
            .as_str()
            .unwrap()
            .contains("error-path")
    );
    let prompt = rpc(
        &server,
        "prompts/get",
        json!({"name": "migrate-collection", "arguments": {"collection_id": collection_id}}),
    )
    .await;
    assert!(
        prompt["result"]["messages"][0]["content"]["text"]
            .as_str()
            .unwrap()
            .contains("migration")
    );
    let prompt = rpc(
        &server,
        "prompts/get",
        json!({"name": "review-secrets", "arguments": {"workspace_id": workspace_id}}),
    )
    .await;
    let review_text = prompt["result"]["messages"][0]["content"]["text"]
        .as_str()
        .unwrap();
    assert!(review_text.contains("API_TOKEN"));
    assert!(review_text.contains("ws_secret"));
    assert!(!review_text.contains("super-secret-token-123"));
    assert!(!review_text.contains("workspace-secret-value"));

    // Nested entity errors.
    let missing = err(
        &server,
        "request.get",
        json!({"request_id": Uuid::new_v4().to_string()}),
    )
    .await;
    assert_eq!(error_code(&missing), -32002);
    let malformed_uuid = err(&server, "request.get", json!({"request_id": "not-a-uuid"})).await;
    assert_eq!(error_code(&malformed_uuid), -32602);
    let invalid_body = err(
        &server,
        "request.update",
        json!({"request_id": request_id, "body": {"type": "unknown"}}),
    )
    .await;
    assert_eq!(error_code(&invalid_body), -32602);

    // Environment cleanup path (delete clears active selection).
    ok(
        &server,
        "environment.delete",
        json!({"environment_id": environment_id}),
    )
    .await;
    let after = ok(
        &server,
        "workspace.get",
        json!({"workspace_id": workspace_id}),
    )
    .await;
    assert!(after["active_environment"].is_null());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn execution_history_shortcuts_webhooks_and_export_import_e2e() {
    let sandbox = Sandbox::new();
    let server = sandbox.all_server().await;
    let loopback = LoopbackServer::start().await;
    let base_url = loopback.base_url();

    let created = ok(&server, "workspace.create", json!({"name": "Integration"})).await;
    let workspace_id = created["id"].as_str().unwrap().to_owned();
    let collection = ok(
        &server,
        "collection.create",
        json!({"workspace_id": workspace_id, "name": "API"}),
    )
    .await;
    let collection_id = collection["id"].as_str().unwrap().to_owned();
    let environment = ok(
        &server,
        "environment.create",
        json!({"workspace_id": workspace_id, "name": "Local"}),
    )
    .await;
    ok(
        &server,
        "environment.select",
        json!({"workspace_id": workspace_id, "environment_id": environment["id"]}),
    )
    .await;
    ok(
        &server,
        "variable.set",
        json!({"scope": "environment", "workspace_id": workspace_id, "name": "base_url", "value": base_url}),
    )
    .await;
    ok(
        &server,
        "secret.set",
        json!({"name": "API_TOKEN", "value": "super-secret-token-123"}),
    )
    .await;

    let request = ok(
        &server,
        "request.create",
        json!({
            "collection_id": collection_id,
            "name": "Echo",
            "method": "POST",
            "url": "{{base_url}}/api/echo",
            "headers": [{"name": "X-Trace", "value": "trace-1"}],
            "query": [{"name": "q", "value": "{{input.text}}"}],
            "auth": {"type": "bearer", "token": "{{secret.API_TOKEN}}"},
            "body": {"type": "json", "raw": "{\"name\":\"{{input.text}}\"}"}
        }),
    )
    .await;
    let request_id = request["id"].as_str().unwrap().to_owned();

    let prepared = ok(
        &server,
        "request.prepare",
        json!({"request_id": request_id, "input_text": "alice"}),
    )
    .await;
    assert_eq!(prepared["action"]["execution"]["type"], "http_request");
    assert!(!prepared.to_string().contains("super-secret-token-123"));

    let sent = ok(
        &server,
        "request.send",
        json!({"request_id": request_id, "input_text": "alice"}),
    )
    .await;
    assert_eq!(sent["ok"], true);
    assert_eq!(sent["status"], 200);
    assert_eq!(sent["body"]["ok"], true);
    assert_eq!(sent["body"]["body"], "{\"name\":\"alice\"}");
    assert_eq!(sent["body"]["authorization"], "[REDACTED]");
    assert!(!sent.to_string().contains("super-secret-token-123"));
    let execution_id = sent["execution_id"].as_str().unwrap().to_owned();
    let captured = loopback.requests();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].method, "POST");
    assert!(captured[0].path.starts_with("/api/echo?q=alice"));
    assert_eq!(
        captured[0].header("authorization"),
        Some("Bearer super-secret-token-123")
    );
    assert_eq!(captured[0].header("x-trace"), Some("trace-1"));
    assert_eq!(captured[0].body, "{\"name\":\"alice\"}");

    // History list/get and redaction.
    let history = ok(&server, "history.list", json!({"limit": 10})).await;
    assert_eq!(history["total"], 1);
    assert_eq!(history["executions"][0]["id"], execution_id);
    assert_eq!(history["executions"][0]["state"], "COMPLETED");
    assert_eq!(history["executions"][0]["status"], 200);
    let detail = ok(
        &server,
        "history.get",
        json!({"execution_id": execution_id}),
    )
    .await;
    assert_eq!(detail["action_id"], request_id);
    let alias = ok(
        &server,
        "execution.get",
        json!({"execution_id": execution_id}),
    )
    .await;
    assert_eq!(alias["id"], execution_id);
    let history_resource = read_resource(&server, &format!("thandy://history/{execution_id}"))
        .await
        .unwrap();
    assert!(
        history_resource["text"]
            .as_str()
            .unwrap()
            .contains("COMPLETED")
    );
    let execution_resource = read_resource(&server, &format!("thandy://execution/{execution_id}"))
        .await
        .unwrap();
    assert_eq!(execution_resource["mimeType"], "application/json");

    // Replay of an HTTP request execution.
    let replayed = ok(
        &server,
        "history.replay",
        json!({"execution_id": execution_id}),
    )
    .await;
    assert_eq!(replayed["ok"], true);
    let replayed_id = replayed["execution_id"].as_str().unwrap().to_owned();
    assert_ne!(replayed_id, execution_id);
    assert_eq!(loopback.requests().len(), 2);

    // Non-2xx responses return structured results rather than failing the transport.
    let failing = ok(
        &server,
        "request.create",
        json!({
            "collection_id": collection_id,
            "name": "Status",
            "method": "GET",
            "url": "{{base_url}}/api/status"
        }),
    )
    .await;
    let failing_id = failing["id"].as_str().unwrap().to_owned();
    let status_result = ok(&server, "request.send", json!({"request_id": failing_id})).await;
    assert_eq!(status_result["ok"], true);
    assert_eq!(status_result["status"], 503);
    assert_eq!(status_result["body"]["error"], "down");

    // Network failures return ok:false with a persisted FAILED execution id.
    let broken = ok(
        &server,
        "request.create",
        json!({
            "collection_id": collection_id,
            "name": "Broken",
            "method": "GET",
            "url": "http://127.0.0.1:1/nope",
            "timeout_ms": 300
        }),
    )
    .await;
    let broken_id = broken["id"].as_str().unwrap().to_owned();
    let failed = ok(&server, "request.send", json!({"request_id": broken_id})).await;
    assert_eq!(failed["ok"], false);
    assert_eq!(failed["state"], "FAILED");
    let failed_execution = failed["execution_id"].as_str().unwrap().to_owned();
    let failed_detail = ok(
        &server,
        "history.get",
        json!({"execution_id": failed_execution}),
    )
    .await;
    assert_eq!(failed_detail["state"], "FAILED");
    assert_eq!(failed_detail["action_id"], broken_id);
    let prompt = rpc(
        &server,
        "prompts/get",
        json!({"name": "debug-failed-request", "arguments": {"execution_id": failed_execution}}),
    )
    .await;
    assert!(
        prompt["result"]["messages"][0]["content"]["text"]
            .as_str()
            .unwrap()
            .contains("Broken")
    );

    // Per-call timeout override stops a slow request.
    let slow = ok(
        &server,
        "request.create",
        json!({
            "collection_id": collection_id,
            "name": "Slow",
            "method": "GET",
            "url": "{{base_url}}/api/slow",
            "timeout_ms": 5000
        }),
    )
    .await;
    let slow_id = slow["id"].as_str().unwrap().to_owned();
    let started = Instant::now();
    let timed_out = ok(
        &server,
        "request.send",
        json!({"request_id": slow_id, "timeout_ms": 100}),
    )
    .await;
    assert!(started.elapsed() < Duration::from_millis(600));
    assert_eq!(timed_out["ok"], false);
    assert!(
        timed_out["error"]
            .as_str()
            .unwrap()
            .to_lowercase()
            .contains("timed out")
            || timed_out["error"]
                .as_str()
                .unwrap()
                .to_lowercase()
                .contains("timeout")
    );

    // Shortcuts linked to requests.
    let shortcut = ok(
        &server,
        "shortcut.create",
        json!({"name": "Run Echo", "request_id": request_id}),
    )
    .await;
    let shortcut_id = shortcut["id"].as_str().unwrap().to_owned();
    let listed = ok(&server, "shortcut.list", json!({})).await;
    assert_eq!(listed["shortcuts"].as_array().unwrap().len(), 1);
    let run = ok(
        &server,
        "shortcut.run",
        json!({"shortcut_id": shortcut_id, "input_text": "bob"}),
    )
    .await;
    assert_eq!(run["ok"], true);
    assert_eq!(run["body"]["body"], "{\"name\":\"bob\"}");
    let run_execution = run["execution_id"].as_str().unwrap().to_owned();
    let run_detail = ok(
        &server,
        "history.get",
        json!({"execution_id": run_execution}),
    )
    .await;
    assert_eq!(run_detail["action_id"], shortcut_id);
    let updated = ok(
        &server,
        "shortcut.update",
        json!({"shortcut_id": shortcut_id, "name": "Run Echo v2"}),
    )
    .await;
    assert_eq!(updated["shortcut"]["name"], "Run Echo v2");

    // Webhooks: create, update, start, receive, list, stop, delete.
    let webhook = ok(
        &server,
        "webhook.create",
        json!({"name": "Receiver", "response_status": 201, "response_content_type": "text/plain", "response_body": "created", "duration_hours": 2}),
    )
    .await;
    let webhook_id = webhook["webhook"]["id"].as_str().unwrap().to_owned();
    ok(
        &server,
        "webhook.update",
        json!({"webhook_id": webhook_id, "response_status": 202, "response_body": "updated"}),
    )
    .await;
    let hook_list = ok(&server, "webhook.list", json!({})).await;
    assert_eq!(hook_list["webhooks"].as_array().unwrap().len(), 1);
    let started = ok(
        &server,
        "webhook.start",
        json!({"webhook_id": webhook_id, "duration_hours": 1}),
    )
    .await;
    let local_url = started["local_url"].as_str().unwrap().to_owned();
    let address = local_url
        .strip_prefix("http://")
        .unwrap()
        .split('/')
        .next()
        .unwrap()
        .parse::<SocketAddr>()
        .unwrap();
    let request_text = "POST /hooks/test HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer hook-secret\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello";
    // Use the actual hook path from local_url.
    let hook_path = local_url
        .split("http://")
        .nth(1)
        .unwrap()
        .split_once('/')
        .map(|(_, path)| format!("/{path}"))
        .unwrap();
    let raw = format!(
        "POST {hook_path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer hook-secret\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello"
    );
    let _ = request_text;
    let response = simple_http_request(address, &raw).await;
    assert!(response.starts_with("HTTP/1.1 202"), "response: {response}");
    assert!(response.ends_with("updated"));
    let received = ok(&server, "webhook.list", json!({"include_requests": true})).await;
    let requests = received["requests"].as_array().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["body"], "hello");
    assert!(!received.to_string().contains("hook-secret"));
    assert_eq!(
        requests[0]["headers"][0]["value"],
        "Host: localhost".split(": ").nth(1).unwrap_or("")
    );
    assert!(received.to_string().contains("[REDACTED]"));
    ok(&server, "webhook.stop", json!({"webhook_id": webhook_id})).await;
    ok(&server, "webhook.delete", json!({"webhook_id": webhook_id})).await;
    let empty = ok(&server, "webhook.list", json!({})).await;
    assert!(empty["webhooks"].as_array().unwrap().is_empty());

    // Export and import packages.
    let exported = ok(
        &server,
        "export.workspace",
        json!({"workspace_id": workspace_id, "passphrase": "correct horse"}),
    )
    .await;
    assert_eq!(exported["format"], "thandy.thandy");
    assert!(!exported.to_string().contains("super-secret-token-123"));
    assert!(exported["package_base64"].as_str().unwrap().len() > 40);
    let imported = ok(
        &server,
        "import.package",
        json!({"package_base64": exported["package_base64"], "passphrase": "correct horse"}),
    )
    .await;
    let imported_id = imported["workspace_id"].as_str().unwrap().to_owned();
    assert_ne!(imported_id, workspace_id);
    let imported_workspace = ok(
        &server,
        "workspace.get",
        json!({"workspace_id": imported_id}),
    )
    .await;
    assert!(
        !imported_workspace
            .to_string()
            .contains("workspace-secret-value")
    );

    let exported_collection = ok(
        &server,
        "export.collection",
        json!({"collection_id": collection_id, "passphrase": "collection pass"}),
    )
    .await;
    let imported_collection = ok(
        &server,
        "import.package",
        json!({
            "package_base64": exported_collection["package_base64"],
            "passphrase": "collection pass",
            "workspace_id": workspace_id
        }),
    )
    .await;
    assert!(imported_collection["collection_id"].is_string());

    let exported_shortcuts = ok(
        &server,
        "export.shortcuts",
        json!({"passphrase": "shortcut pass"}),
    )
    .await;
    let imported_shortcuts = ok(
        &server,
        "import.package",
        json!({"package_base64": exported_shortcuts["package_base64"], "passphrase": "shortcut pass"}),
    )
    .await;
    assert!(
        !imported_shortcuts["shortcut_ids"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let wrong_pass = err(
        &server,
        "import.package",
        json!({"package_base64": exported_shortcuts["package_base64"], "passphrase": "wrong"}),
    )
    .await;
    assert_eq!(error_code(&wrong_pass), -32003);

    ok(
        &server,
        "shortcut.delete",
        json!({"shortcut_id": shortcut_id}),
    )
    .await;
    let history_count = ok(&server, "history.list", json!({})).await["total"]
        .as_u64()
        .unwrap();
    assert!(history_count >= 5);
    let cleared = ok(&server, "history.clear", json!({})).await;
    assert_eq!(cleared["removed"].as_u64().unwrap(), history_count);
    let after = ok(&server, "history.list", json!({})).await;
    assert_eq!(after["total"], 0);

    // API tokens do not decrypt packages or leak through error text.
    let missing_workspace = err(
        &server,
        "workspace.get",
        json!({"workspace_id": Uuid::new_v4().to_string()}),
    )
    .await;
    assert_eq!(error_code(&missing_workspace), -32002);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn concurrent_sessions_share_storage_without_corruption() {
    let sandbox = Sandbox::new();
    let mut tasks = tokio::task::JoinSet::new();
    for index in 0..8 {
        let service = sandbox.service.clone();
        tasks.spawn(async move {
            let (session, _) = service
                .create_session(
                    &format!("worker-{index}"),
                    "concurrency-test",
                    "stdio",
                    &Scopes::all(),
                )
                .unwrap();
            let ctx = CallContext::new(session.id, Scopes::all());
            let created = service
                .call_tool(
                    &ctx,
                    "workspace.create",
                    &json!({"name": format!("Workspace {index}")}),
                )
                .await
                .unwrap();
            let workspace_id = created.value["id"].as_str().unwrap().to_owned();
            let collection = service
                .call_tool(
                    &ctx,
                    "collection.create",
                    &json!({"workspace_id": workspace_id, "name": format!("Collection {index}")}),
                )
                .await
                .unwrap();
            let collection_id = collection.value["id"].as_str().unwrap().to_owned();
            let request = service
                .call_tool(
                    &ctx,
                    "request.create",
                    &json!({
                        "collection_id": collection_id,
                        "name": format!("Request {index}"),
                        "url": "http://127.0.0.1:1/never"
                    }),
                )
                .await
                .unwrap();
            let listed = service
                .call_tool(&ctx, "workspace.list", &json!({}))
                .await
                .unwrap();
            assert!(listed.value["workspaces"].as_array().unwrap().len() > index);
            (
                workspace_id,
                collection_id,
                request.value["id"].as_str().unwrap().to_owned(),
            )
        });
    }
    let mut workspaces = BTreeSet::new();
    while let Some(result) = tasks.join_next().await {
        let (workspace_id, collection_id, request_id) = result.unwrap();
        assert!(workspaces.insert(workspace_id));
        assert!(!collection_id.is_empty());
        assert!(!request_id.is_empty());
    }
    assert_eq!(workspaces.len(), 8);
    let listed = sandbox
        .service
        .call_tool(
            &CallContext::new("check", Scopes::all()),
            "workspace.list",
            &json!({}),
        )
        .await
        .unwrap();
    assert_eq!(listed.value["workspaces"].as_array().unwrap().len(), 9);

    // Two sessions using separate McpServer instances concurrently.
    let left = sandbox.all_server().await;
    let right = sandbox.all_server().await;
    let (left_result, right_result) = tokio::join!(
        ok(&left, "workspace.list", json!({})),
        ok(&right, "workspace.list", json!({})),
    );
    assert_eq!(left_result["workspaces"].as_array().unwrap().len(), 9);
    assert_eq!(right_result["workspaces"].as_array().unwrap().len(), 9);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn progress_notifications_and_cancellation_are_structured() {
    let sandbox = Sandbox::new();
    let server = sandbox.all_server().await;
    let loopback = LoopbackServer::start().await;
    let created = ok(&server, "workspace.create", json!({"name": "Cancel"})).await;
    let workspace_id = created["id"].as_str().unwrap().to_owned();
    let environment = ok(
        &server,
        "environment.create",
        json!({"workspace_id": workspace_id, "name": "Local"}),
    )
    .await;
    ok(
        &server,
        "environment.select",
        json!({"workspace_id": workspace_id, "environment_id": environment["id"]}),
    )
    .await;
    ok(
        &server,
        "variable.set",
        json!({"scope": "environment", "workspace_id": workspace_id, "name": "base_url", "value": loopback.base_url()}),
    )
    .await;
    let collections = ok(
        &server,
        "collection.list",
        json!({"workspace_id": workspace_id}),
    )
    .await;
    let collection_id = collections["collections"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let request = ok(
        &server,
        "request.create",
        json!({
            "collection_id": collection_id,
            "name": "Slow",
            "method": "GET",
            "url": "{{base_url}}/api/slow",
            "timeout_ms": 5000
        }),
    )
    .await;
    let request_id = request["id"].as_str().unwrap().to_owned();

    let (tx, mut rx) = mpsc::unbounded_channel::<Value>();
    let cancel_server = server.clone();
    let cancel_handle = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(120)).await;
        let cancel = json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": {"requestId": 4242, "reason": "user cancelled"}
        });
        cancel_server
            .handle_bytes(&serde_json::to_vec(&cancel).unwrap(), None)
            .await;
    });
    let request_frame = json!({
        "jsonrpc": "2.0",
        "id": 4242,
        "method": "tools/call",
        "params": {
            "name": "request.send",
            "arguments": {"request_id": request_id},
            "_meta": {"progressToken": "progress-1"}
        }
    });
    let started = Instant::now();
    let response = server
        .handle_bytes(&serde_json::to_vec(&request_frame).unwrap(), Some(tx))
        .await
        .expect("response frame");
    cancel_handle.await.unwrap();
    assert!(started.elapsed() < Duration::from_millis(600));
    assert_eq!(error_code(&response["error"]), REQUEST_CANCELLED);
    assert_eq!(response["error"]["data"]["kind"], "cancelled");

    let mut notifications = Vec::new();
    while let Ok(message) = rx.try_recv() {
        notifications.push(message);
    }
    assert!(
        notifications.iter().any(|message| {
            message["method"] == "notifications/progress"
                && message["params"]["progressToken"] == "progress-1"
                && message["params"]["progress"].as_f64().is_some()
        }),
        "expected progress notifications, got {notifications:?}"
    );
    let history = ok(&server, "history.list", json!({})).await;
    let cancelled = history["executions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|record| record["state"] == "CANCELLED")
        .expect("cancelled execution recorded");
    assert_eq!(cancelled["action_id"], request_id);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audit_log_records_mutations_without_secret_values() {
    let sandbox = Sandbox::new();
    let server = sandbox.all_server().await;
    let read_before = sandbox
        .service
        .with_storage(|storage| Ok(storage.list_mcp_audit(100)?))
        .unwrap()
        .len();
    ok(&server, "workspace.create", json!({"name": "Audited"})).await;
    let after_create = sandbox
        .service
        .with_storage(|storage| Ok(storage.list_mcp_audit(100)?))
        .unwrap();
    assert_eq!(after_create.len(), read_before + 1);
    assert_eq!(after_create[0].tool, "workspace.create");

    ok(&server, "workspace.list", json!({})).await;
    let after_read = sandbox
        .service
        .with_storage(|storage| Ok(storage.list_mcp_audit(100)?))
        .unwrap();
    assert_eq!(
        after_read.len(),
        after_create.len(),
        "read calls are not audited"
    );

    ok(
        &server,
        "secret.set",
        json!({"name": "AUDIT_SECRET", "value": "must-never-hit-audit"}),
    )
    .await;
    let audit = sandbox
        .service
        .with_storage(|storage| Ok(storage.list_mcp_audit(100)?))
        .unwrap();
    let latest = &audit[0];
    assert_eq!(latest.tool, "secret.set");
    assert_eq!(latest.target, "AUDIT_SECRET");
    let serialized = serde_json::to_string(&audit).unwrap();
    assert!(!serialized.contains("must-never-hit-audit"));
    assert!(audit.iter().all(|record| !record.session_id.is_empty()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fuzz_framing_and_tool_schema_validation_never_panics() {
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    for _ in 0..2000 {
        let length = (next() % 512) as usize;
        let mut bytes = Vec::with_capacity(length);
        for _ in 0..length {
            bytes.push((next() & 0xff) as u8);
        }
        let _ = parse_message(&bytes);
        let mut cursor = std::io::Cursor::new(bytes);
        for _ in 0..8 {
            if let FrameRead::Eof = read_frame(&mut cursor, 1024) {
                break;
            }
        }
    }
    let names: Vec<String> = tools::list_tools()
        .into_iter()
        .map(|tool| tool["name"].as_str().unwrap().to_owned())
        .collect();
    let sandbox = Sandbox::new();
    let server = sandbox.all_server().await;
    for _ in 0..800 {
        let name = &names[(next() as usize) % names.len()];
        let value = match next() % 8 {
            0 => Value::Null,
            1 => json!(next() as i64),
            2 => json!((next() % 1000) as f64 / 7.0),
            3 => json!(next() % 2 == 0),
            4 => json!(format!("string-{}", next() % 100)),
            5 => json!([next() as i64, "x", null]),
            6 => {
                json!({"request_id": "bad", "name": "", "limit": (next() % 1000) as i64, "extra": null})
            }
            _ => json!({"workspace_id": format!("{}", Uuid::new_v4()), "index": next()}),
        };
        let arguments = if value.is_object() {
            value
        } else {
            json!({"value": value})
        };
        let _ = tools::validate_arguments(name, &arguments);
        if next() % 16 == 0 {
            let frame = json!({
                "jsonrpc": "2.0",
                "id": next(),
                "method": "tools/call",
                "params": {"name": name, "arguments": arguments}
            });
            let _ = server
                .handle_bytes(&serde_json::to_vec(&frame).unwrap(), None)
                .await;
        }
    }
    // Rapid malformed frames always produce structured errors, never panic.
    for frame in [
        b"".as_slice(),
        b"null",
        b"[]",
        b"{}",
        br#"{"jsonrpc":"2.0","id":true,"method":"ping"}"#,
        br#"{"jsonrpc":"2.0","id":1,"method":42}"#,
        br#"{"jsonrpc":"2.0","id":1,"method":"ping","params":7}"#,
    ] {
        let response = server.handle_bytes(frame, None).await;
        if !frame.is_empty() {
            let value = response.expect("error response");
            assert_eq!(value["jsonrpc"], "2.0");
            assert!(
                value.get("error").is_some(),
                "expected error for {frame:?}: {value}"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn performance_budget_tool_overhead_and_history_listing() {
    let sandbox = Sandbox::new();
    let ctx = CallContext::new("perf", Scopes::all());
    // Warm up storage and settings cache paths.
    sandbox
        .service
        .call_tool(&ctx, "workspace.list", &json!({}))
        .await
        .unwrap();
    let iterations = 100;
    let started = Instant::now();
    for _ in 0..iterations {
        sandbox
            .service
            .call_tool(&ctx, "workspace.list", &json!({}))
            .await
            .unwrap();
    }
    let average_ms = started.elapsed().as_secs_f64() * 1000.0 / f64::from(iterations);
    assert!(
        average_ms < 5.0,
        "workspace.list overhead {average_ms:.3}ms exceeded 5ms budget"
    );

    sandbox
        .service
        .with_storage_mut(|storage| {
            for index in 0..500 {
                storage.record_execution(&ExecutionRecord {
                    id: Uuid::new_v4().to_string(),
                    action_id: Uuid::new_v4().to_string(),
                    action_name: format!("Action {index}"),
                    request_summary: format!("POST http://127.0.0.1/items/{index}"),
                    state: "COMPLETED".to_owned(),
                    status: Some(200),
                    started_at: 1_700_000_000_000 + i64::from(index),
                    duration_ms: 12,
                    response_bytes: 128,
                    error: None,
                })?;
            }
            Ok(())
        })
        .unwrap();
    // Warm the history serialization/redaction path once, then take the median
    // of five samples so a transient scheduler stall in the parallel test
    // binary does not masquerade as a latency regression.
    let listed = sandbox
        .service
        .call_tool(&ctx, "history.list", &json!({"limit": 500}))
        .await
        .unwrap();
    assert_eq!(listed.value["executions"].as_array().unwrap().len(), 500);
    let mut samples = Vec::with_capacity(5);
    for _ in 0..5 {
        let started = Instant::now();
        let listed = sandbox
            .service
            .call_tool(&ctx, "history.list", &json!({"limit": 500}))
            .await
            .unwrap();
        samples.push(started.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(listed.value["executions"].as_array().unwrap().len(), 500);
    }
    samples.sort_by(|a, b| a.total_cmp(b));
    let median_ms = samples[samples.len() / 2];
    assert!(
        median_ms < 50.0,
        "history.list for 500 records median {median_ms:.2}ms, budget is 50ms"
    );
}
