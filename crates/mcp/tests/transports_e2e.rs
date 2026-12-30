use std::{
    collections::HashMap,
    io::{BufRead, BufReader, Read, Write},
    net::SocketAddr,
    path::PathBuf,
    process::{Child, ChildStdin, Command, ExitStatus, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader as TokioBufReader},
    net::{TcpListener, TcpStream},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const BIN: &str = env!("CARGO_BIN_EXE_thandy-mcp");

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("thandy-mcp-transport-{tag}-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &PathBuf {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

struct ChildGuard {
    child: Child,
}

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self { child }
    }

    fn take_stdin(&mut self) -> ChildStdin {
        self.child.stdin.take().expect("child stdin")
    }

    fn take_stdout(&mut self) -> std::process::ChildStdout {
        self.child.stdout.take().expect("child stdout")
    }

    fn take_stderr(&mut self) -> std::process::ChildStderr {
        self.child.stderr.take().expect("child stderr")
    }

    fn wait_exit(&mut self, timeout: Duration) -> ExitStatus {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.child.try_wait().expect("try_wait") {
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "child did not exit within {timeout:?}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn collect_lines<R: Read + Send + 'static>(reader: R) -> Arc<Mutex<Vec<String>>> {
    let lines = Arc::new(Mutex::new(Vec::new()));
    let sink = lines.clone();
    std::thread::spawn(move || {
        for line in BufReader::new(reader).lines() {
            let Ok(line) = line else { break };
            if let Ok(mut guard) = sink.lock() {
                guard.push(line);
            }
        }
    });
    lines
}

fn env_var(line: &str, key: &str) -> Option<String> {
    line.strip_prefix(key)?.strip_prefix('=').map(str::to_owned)
}

async fn wait_for_var(lines: &Arc<Mutex<Vec<String>>>, key: &str, timeout: Duration) -> String {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(guard) = lines.lock() {
            for line in guard.iter() {
                if let Some(value) = env_var(line.trim(), key) {
                    return value;
                }
            }
        }
        if Instant::now() >= deadline {
            let observed = lines.lock().map(|guard| guard.clone()).unwrap_or_default();
            panic!("timed out waiting for {key}; stderr lines: {observed:?}");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn find_json_line(
    lines: &Arc<Mutex<Vec<String>>>,
    timeout: Duration,
    predicate: impl Fn(&Value) -> bool,
) -> Value {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(guard) = lines.lock() {
            for line in guard.iter() {
                if let Ok(value) = serde_json::from_str::<Value>(line)
                    && predicate(&value)
                {
                    return value;
                }
            }
        }
        if Instant::now() >= deadline {
            let observed = lines.lock().map(|guard| guard.clone()).unwrap_or_default();
            panic!("timed out waiting for JSON response; stdout lines: {observed:?}");
        }
        std::thread::sleep(Duration::from_millis(15));
    }
}

fn send_frame(stdin: &mut ChildStdin, frame: &Value) {
    writeln!(stdin, "{}", serde_json::to_string(frame).unwrap()).expect("write frame");
    stdin.flush().expect("flush frame");
}

fn send_raw(stdin: &mut ChildStdin, line: &str) {
    writeln!(stdin, "{line}").expect("write raw frame");
    stdin.flush().expect("flush raw frame");
}

fn rpc_frame(id: u64, method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
}

fn stdio_rpc(
    stdin: &mut ChildStdin,
    stdout: &Arc<Mutex<Vec<String>>>,
    id: u64,
    method: &str,
    params: Value,
) -> Value {
    send_frame(stdin, &rpc_frame(id, method, params));
    find_json_line(stdout, Duration::from_secs(5), |value| {
        value.get("id") == Some(&json!(id))
    })
}

fn run_cli(data_dir: &PathBuf, args: &[&str]) -> Value {
    let output = Command::new(BIN)
        .arg("--data-dir")
        .arg(data_dir)
        .args(args)
        .output()
        .expect("run CLI");
    assert!(
        output.status.success(),
        "CLI {:?} failed: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("CLI JSON output")
}

#[test]
fn stdio_cli_smoke_and_sessions_helpers() {
    let dir = TempDir::new("stdio");
    let created = run_cli(
        dir.path(),
        &[
            "sessions",
            "create",
            "--label",
            "Smoke",
            "--client",
            "stdio-test",
            "--scopes",
            "read,execute",
        ],
    );
    let session_id = created["session"]["id"]
        .as_str()
        .expect("session id")
        .to_owned();
    let token = created["token"].as_str().expect("token").to_owned();
    assert!(token.starts_with("thm_"));
    assert_eq!(created["session"]["label"], "Smoke");

    let listed = run_cli(dir.path(), &["sessions", "list"]);
    let sessions = listed.as_array().expect("session array");
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0]["id"], session_id);
    assert_eq!(sessions[0]["client_name"], "stdio-test");
    assert_eq!(sessions[0]["scopes"], json!(["read", "execute"]));

    let mut child = ChildGuard::new(
        Command::new(BIN)
            .arg("--data-dir")
            .arg(dir.path())
            .args([
                "--stdio",
                "--token",
                &token,
                "--session-id",
                &session_id,
                "--rate-limit",
                "0",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn stdio server"),
    );
    let stdout = collect_lines(child.take_stdout());
    let stderr = collect_lines(child.take_stderr());
    let mut stdin = child.take_stdin();

    let initialized = stdio_rpc(
        &mut stdin,
        &stdout,
        1,
        "initialize",
        json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "stdio-test", "version": "1"}
        }),
    );
    assert_eq!(initialized["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(initialized["result"]["serverInfo"]["name"], "thandy-mcp");
    send_frame(
        &mut stdin,
        &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
    );

    // The read+execute session sees only tools permitted by its scopes.
    let mut names = Vec::new();
    let mut cursor: Option<String> = None;
    let mut id = 2;
    loop {
        let params = cursor
            .as_ref()
            .map(|cursor| json!({"cursor": cursor}))
            .unwrap_or_else(|| json!({}));
        let page = stdio_rpc(&mut stdin, &stdout, id, "tools/list", params);
        id += 1;
        for tool in page["result"]["tools"].as_array().expect("tools") {
            names.push(tool["name"].as_str().unwrap().to_owned());
        }
        match page["result"].get("nextCursor").and_then(Value::as_str) {
            Some(next) => cursor = Some(next.to_owned()),
            None => break,
        }
    }
    assert!(names.contains(&"workspace.list".to_owned()));
    assert!(names.contains(&"request.send".to_owned()));
    assert!(!names.contains(&"workspace.create".to_owned()));
    assert!(!names.contains(&"secret.set".to_owned()));

    let listed_workspaces = stdio_rpc(
        &mut stdin,
        &stdout,
        id,
        "tools/call",
        json!({"name": "workspace.list", "arguments": {}}),
    );
    assert_eq!(listed_workspaces["result"]["isError"], false);
    assert_eq!(
        listed_workspaces["result"]["structuredContent"]["workspaces"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    let denied = stdio_rpc(
        &mut stdin,
        &stdout,
        id + 1,
        "tools/call",
        json!({"name": "workspace.create", "arguments": {"name": "nope"}}),
    );
    assert_eq!(denied["error"]["code"], -32001);
    assert_eq!(denied["error"]["data"]["kind"], "missing_capability");

    send_raw(&mut stdin, "{definitely not json");
    let parse_error = find_json_line(&stdout, Duration::from_secs(5), |value| {
        value["error"]["code"] == -32700
    });
    assert_eq!(parse_error["jsonrpc"], "2.0");

    drop(stdin);
    let status = child.wait_exit(Duration::from_secs(5));
    assert!(status.success(), "stdio server exited with {status}");
    let stderr_text = stderr.lock().unwrap().join("\n");
    assert!(
        !stderr_text.contains(&token),
        "token must not be echoed on stderr: {stderr_text}"
    );

    let revoked = run_cli(dir.path(), &["sessions", "revoke", &session_id]);
    assert_eq!(revoked["revoked"], true);
    let after = run_cli(dir.path(), &["sessions", "list", "--include-revoked"]);
    let after = after.as_array().unwrap();
    assert_eq!(after.len(), 1);
    assert!(after[0]["revoked_at"].is_i64());
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stdio_sessions_coexist_with_desktop_socket() {
    use std::os::unix::net::{UnixListener, UnixStream};

    let dir = TempDir::new("coexist");
    let desktop_socket = dir.path().join("thandy.sock");
    let listener = UnixListener::bind(&desktop_socket).expect("bind desktop socket");
    // Two MCP clients open independent sessions against the same data directory.
    let mut first = ChildGuard::new(
        Command::new(BIN)
            .arg("--data-dir")
            .arg(dir.path())
            .args(["--stdio", "--label", "First", "--rate-limit", "0"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn first stdio server"),
    );
    let first_stdout = collect_lines(first.take_stdout());
    let first_stderr = collect_lines(first.take_stderr());
    let mut first_stdin = first.take_stdin();
    let first_session = wait_for_var(
        &first_stderr,
        "THANDY_MCP_SESSION_ID",
        Duration::from_secs(5),
    )
    .await;
    let _first_token =
        wait_for_var(&first_stderr, "THANDY_MCP_TOKEN", Duration::from_secs(5)).await;

    let mut second = ChildGuard::new(
        Command::new(BIN)
            .arg("--data-dir")
            .arg(dir.path())
            .args(["--stdio", "--label", "Second", "--rate-limit", "0"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn second stdio server"),
    );
    let second_stdout = collect_lines(second.take_stdout());
    let second_stderr = collect_lines(second.take_stderr());
    let mut second_stdin = second.take_stdin();
    let second_session = wait_for_var(
        &second_stderr,
        "THANDY_MCP_SESSION_ID",
        Duration::from_secs(5),
    )
    .await;
    let _second_token =
        wait_for_var(&second_stderr, "THANDY_MCP_TOKEN", Duration::from_secs(5)).await;
    assert_ne!(first_session, second_session);

    for (stdin, stdout) in [
        (&mut first_stdin, &first_stdout),
        (&mut second_stdin, &second_stdout),
    ] {
        let initialized = stdio_rpc(
            stdin,
            stdout,
            1,
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "coexist-test", "version": "1"}
            }),
        );
        assert_eq!(initialized["result"]["protocolVersion"], "2025-06-18");
        send_frame(
            stdin,
            &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        );
    }

    // A mutation through the first session is visible to the second session,
    // while the desktop single-instance socket remains owned by the desktop.
    let created = stdio_rpc(
        &mut first_stdin,
        &first_stdout,
        2,
        "tools/call",
        json!({"name": "workspace.create", "arguments": {"name": "Shared"}}),
    );
    assert_eq!(created["result"]["isError"], false);
    let listed = stdio_rpc(
        &mut second_stdin,
        &second_stdout,
        2,
        "tools/call",
        json!({"name": "workspace.list", "arguments": {}}),
    );
    assert_eq!(listed["result"]["isError"], false);
    assert!(
        listed["result"]["structuredContent"]["workspaces"]
            .as_array()
            .unwrap()
            .iter()
            .any(|workspace| workspace["name"] == "Shared")
    );

    UnixStream::connect(&desktop_socket).expect("desktop socket still accepts connections");
    drop(first_stdin);
    drop(second_stdin);
    assert!(first.wait_exit(Duration::from_secs(5)).success());
    assert!(second.wait_exit(Duration::from_secs(5)).success());
    UnixStream::connect(&desktop_socket).expect("desktop socket survives MCP shutdown");
    assert!(desktop_socket.exists());
    drop(listener);
}

fn parse_http_response(raw: &[u8]) -> (u16, HashMap<String, String>, String) {
    let text = String::from_utf8_lossy(raw);
    let (head, body) = text
        .split_once("\r\n\r\n")
        .unwrap_or_else(|| panic!("malformed HTTP response: {text:?}"));
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or_else(|| panic!("malformed status line: {status_line:?}"));
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }
    (status, headers, body.to_owned())
}

async fn http_request(
    address: &str,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
) -> (u16, HashMap<String, String>, String) {
    let mut stream = TcpStream::connect(address)
        .await
        .unwrap_or_else(|error| panic!("connect to {address}: {error}"));
    let mut request =
        format!("{method} {path} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n");
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    if let Some(body) = body {
        request.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    request.push_str("\r\n");
    request.push_str(body.unwrap_or(""));
    stream
        .write_all(request.as_bytes())
        .await
        .expect("write HTTP");
    let mut response = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut response))
        .await
        .expect("HTTP response timeout")
        .expect("read HTTP");
    parse_http_response(&response)
}

async fn post_json(
    address: &str,
    token: Option<&str>,
    origin: Option<&str>,
    content_type: Option<&str>,
    body: &str,
) -> (u16, HashMap<String, String>, String) {
    let authorization = token.map(|token| format!("Bearer {token}"));
    let mut headers: Vec<(&str, &str)> = Vec::new();
    if let Some(authorization) = authorization.as_deref() {
        headers.push(("Authorization", authorization));
    }
    if let Some(origin) = origin {
        headers.push(("Origin", origin));
    }
    if let Some(content_type) = content_type {
        headers.push(("Content-Type", content_type));
    }
    http_request(address, "POST", "/mcp", &headers, Some(body)).await
}

async fn http_rpc(address: &str, token: &str, id: u64, method: &str, params: Value) -> Value {
    let frame = rpc_frame(id, method, params);
    let (status, _, body) = post_json(
        address,
        Some(token),
        Some("http://localhost:3000"),
        Some("application/json"),
        &serde_json::to_string(&frame).unwrap(),
    )
    .await;
    assert_eq!(status, 200, "unexpected HTTP status for {method}: {body}");
    serde_json::from_str(&body).unwrap_or_else(|error| panic!("invalid JSON {body}: {error}"))
}

async fn http_tool(address: &str, token: &str, id: u64, name: &str, arguments: Value) -> Value {
    http_rpc(
        address,
        token,
        id,
        "tools/call",
        json!({"name": name, "arguments": arguments}),
    )
    .await
}

fn tool_result_value(response: &Value) -> Value {
    assert!(
        response.get("error").is_none(),
        "tool call failed: {response}"
    );
    let result = &response["result"];
    assert_ne!(result["isError"], true, "tool result error: {result}");
    result["structuredContent"].clone()
}

#[derive(Debug, Clone)]
struct CapturedRequest {
    method: String,
    path: String,
    authorization: String,
    body: String,
}

struct LoopbackServer {
    addr: SocketAddr,
    captured: Arc<Mutex<Vec<CapturedRequest>>>,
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

    fn captured(&self) -> Vec<CapturedRequest> {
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
    captured: Arc<Mutex<Vec<CapturedRequest>>>,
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
    };
    let header_text = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
    let mut lines = header_text.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_owned();
    let path = parts.next().unwrap_or("/").to_owned();
    let mut authorization = String::new();
    let mut content_length = 0usize;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("authorization") {
                authorization = value.trim().to_owned();
            }
            if name.trim().eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().unwrap_or(0);
            }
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
    let body = String::from_utf8_lossy(&body[..body.len().min(content_length)]).into_owned();
    captured.lock().unwrap().push(CapturedRequest {
        method: method.clone(),
        path: path.clone(),
        authorization: authorization.clone(),
        body: body.clone(),
    });
    let response_body = json!({
        "ok": true,
        "method": method,
        "path": path,
        "authorization": authorization,
        "body": body
    })
    .to_string();
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        response_body.len(),
        response_body
    );
    stream.write_all(response.as_bytes()).await?;
    stream.flush().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn http_cli_streamable_transport_security_and_project_flow() {
    let dir = TempDir::new("http");
    let loopback = LoopbackServer::start().await;
    let mut child = Command::new(BIN)
        .arg("--data-dir")
        .arg(dir.path())
        .args([
            "--http",
            "127.0.0.1:0",
            "--label",
            "HTTP smoke",
            "--client",
            "http-test",
            "--rate-limit",
            "0",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn HTTP server");
    let stdout = collect_lines(child.stdout.take().expect("child stdout"));
    let stderr = collect_lines(child.stderr.take().expect("child stderr"));

    let url = wait_for_var(&stderr, "THANDY_MCP_HTTP_URL", Duration::from_secs(10)).await;
    let session_id = wait_for_var(&stderr, "THANDY_MCP_SESSION_ID", Duration::from_secs(5)).await;
    let token = wait_for_var(&stderr, "THANDY_MCP_TOKEN", Duration::from_secs(5)).await;
    assert!(url.starts_with("http://127.0.0.1:"), "url: {url}");
    assert!(url.ends_with("/mcp"));
    let address = url
        .strip_prefix("http://")
        .unwrap()
        .split('/')
        .next()
        .unwrap()
        .to_owned();
    assert!(session_id.starts_with("mcp-"));

    // Transport security checks.
    let ping_body = serde_json::to_string(&rpc_frame(1, "ping", json!({}))).unwrap();
    let (status, headers, _) = post_json(
        &address,
        None,
        Some("http://localhost:3000"),
        Some("application/json"),
        &ping_body,
    )
    .await;
    assert_eq!(status, 401);
    assert!(
        headers
            .get("www-authenticate")
            .is_some_and(|value| value.contains("Bearer"))
    );
    let (status, _, _) = post_json(
        &address,
        Some(&token),
        Some("https://evil.example"),
        Some("application/json"),
        &ping_body,
    )
    .await;
    assert_eq!(status, 403);
    let (status, _, _) = post_json(
        &address,
        Some(&token),
        Some("http://localhost:3000"),
        Some("text/plain"),
        &ping_body,
    )
    .await;
    assert_eq!(status, 415);
    let (status, _, _) = post_json(
        &address,
        Some(&token),
        Some("http://localhost:3000"),
        None,
        &ping_body,
    )
    .await;
    assert_eq!(status, 415);
    let (status, headers, _) = http_request(&address, "OPTIONS", "/mcp", &[], None).await;
    assert_eq!(status, 204);
    assert!(
        headers
            .get("allow")
            .is_some_and(|value| value.contains("POST"))
    );

    let (status, _, body) = post_json(
        &address,
        Some(&token),
        Some("http://localhost:3000"),
        Some("application/json"),
        "{not-json",
    )
    .await;
    assert_eq!(status, 400);
    let parse_error: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(parse_error["error"]["code"], -32700);

    // Initialize and notification acknowledgement.
    let initialized = http_rpc(
        &address,
        &token,
        2,
        "initialize",
        json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "http-test", "version": "1"}
        }),
    )
    .await;
    assert_eq!(initialized["result"]["protocolVersion"], "2025-06-18");
    let notification =
        serde_json::to_string(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .unwrap();
    let (status, _, body) = post_json(
        &address,
        Some(&token),
        Some("http://localhost:3000"),
        Some("application/json"),
        &notification,
    )
    .await;
    assert_eq!(status, 202);
    assert!(body.is_empty(), "202 body should be empty: {body:?}");

    let (status, headers, _) = http_request(
        &address,
        "GET",
        "/mcp",
        &[
            ("Authorization", &format!("Bearer {token}")),
            ("Origin", "http://localhost:3000"),
        ],
        None,
    )
    .await;
    assert_eq!(status, 405);
    assert!(
        headers
            .get("allow")
            .is_some_and(|value| value.contains("POST"))
    );

    // Project workflow over the real transport.
    let workspace = tool_result_value(
        &http_tool(
            &address,
            &token,
            3,
            "workspace.create",
            json!({"name": "Transport E2E"}),
        )
        .await,
    );
    let workspace_id = workspace["id"].as_str().unwrap().to_owned();
    let collection = tool_result_value(
        &http_tool(
            &address,
            &token,
            4,
            "collection.create",
            json!({"workspace_id": workspace_id, "name": "API"}),
        )
        .await,
    );
    let collection_id = collection["id"].as_str().unwrap().to_owned();
    let environment = tool_result_value(
        &http_tool(
            &address,
            &token,
            5,
            "environment.create",
            json!({"workspace_id": workspace_id, "name": "Local"}),
        )
        .await,
    );
    let environment_id = environment["id"].as_str().unwrap().to_owned();
    tool_result_value(
        &http_tool(
            &address,
            &token,
            6,
            "environment.select",
            json!({"workspace_id": workspace_id, "environment_id": environment_id}),
        )
        .await,
    );
    tool_result_value(
        &http_tool(
            &address,
            &token,
            7,
            "variable.set",
            json!({
                "scope": "environment",
                "workspace_id": workspace_id,
                "name": "base_url",
                "value": loopback.base_url()
            }),
        )
        .await,
    );
    tool_result_value(
        &http_tool(
            &address,
            &token,
            8,
            "secret.set",
            json!({"name": "API_TOKEN", "value": "transport-secret-123"}),
        )
        .await,
    );
    let request = tool_result_value(
        &http_tool(
            &address,
            &token,
            9,
            "request.create",
            json!({
                "collection_id": collection_id,
                "name": "Echo",
                "method": "POST",
                "url": "{{base_url}}/api/echo",
                "auth": {"type": "bearer", "token": "{{secret.API_TOKEN}}"},
                "body": {"type": "json", "raw": "{\"name\":\"{{input.text}}\"}"}
            }),
        )
        .await,
    );
    let request_id = request["id"].as_str().unwrap().to_owned();
    let sent = tool_result_value(
        &http_tool(
            &address,
            &token,
            10,
            "request.send",
            json!({"request_id": request_id, "input_text": "transport"}),
        )
        .await,
    );
    assert_eq!(sent["ok"], true);
    assert_eq!(sent["status"], 200);
    assert_eq!(sent["body"]["method"], "POST");
    assert_eq!(sent["body"]["body"], "{\"name\":\"transport\"}");
    assert!(!sent.to_string().contains("transport-secret-123"));
    let captured = loopback.captured();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].method, "POST");
    assert!(captured[0].path.starts_with("/api/echo"));
    assert_eq!(captured[0].authorization, "Bearer transport-secret-123");
    assert_eq!(captured[0].body, "{\"name\":\"transport\"}");

    let execution_id = sent["execution_id"].as_str().unwrap().to_owned();
    let history = tool_result_value(
        &http_tool(&address, &token, 11, "history.list", json!({"limit": 10})).await,
    );
    assert_eq!(history["total"], 1);
    assert_eq!(history["executions"][0]["id"], execution_id);

    let exported = tool_result_value(
        &http_tool(
            &address,
            &token,
            12,
            "export.workspace",
            json!({"workspace_id": workspace_id, "passphrase": "transport pass"}),
        )
        .await,
    );
    let package = exported["package_base64"].as_str().unwrap().to_owned();
    assert!(package.len() > 40);
    assert!(!exported.to_string().contains("transport-secret-123"));
    let imported = tool_result_value(
        &http_tool(
            &address,
            &token,
            13,
            "import.package",
            json!({"package_base64": package, "passphrase": "transport pass"}),
        )
        .await,
    );
    let imported_id = imported["workspace_id"].as_str().unwrap().to_owned();
    assert_ne!(imported_id, workspace_id);

    // Session revocation via DELETE invalidates the token immediately.
    let (status, _, body) = http_request(
        &address,
        "DELETE",
        "/mcp",
        &[
            ("Authorization", &format!("Bearer {token}")),
            ("Origin", "http://localhost:3000"),
        ],
        None,
    )
    .await;
    assert_eq!(status, 200);
    let revoked: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(revoked["revoked"], true);
    assert_eq!(revoked["session_id"], session_id);
    let (status, _, _) = post_json(
        &address,
        Some(&token),
        Some("http://localhost:3000"),
        Some("application/json"),
        &ping_body,
    )
    .await;
    assert_eq!(status, 401);

    let stdout_lines = stdout.lock().unwrap().clone();
    assert!(
        stdout_lines.is_empty(),
        "MCP HTTP server must not write messages to stdout: {stdout_lines:?}"
    );
    let stderr_text = stderr.lock().unwrap().join("\n");
    assert_eq!(
        stderr_text
            .lines()
            .filter(|line| line.starts_with("THANDY_MCP_TOKEN="))
            .count(),
        1,
        "credentials should be announced exactly once: {stderr_text}"
    );
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unix_socket_shares_session_and_secures_permissions() {
    use std::os::unix::fs::PermissionsExt;
    use tokio::net::UnixStream;

    let dir = TempDir::new("unix");
    let socket_path = dir.path().join("mcp.sock");
    let mut child = Command::new(BIN)
        .arg("--data-dir")
        .arg(dir.path())
        .args([
            "--unix-socket",
            socket_path.to_str().unwrap(),
            "--scopes",
            "read",
            "--rate-limit",
            "0",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn unix server");
    let stdout = collect_lines(child.stdout.take().expect("child stdout"));
    let stderr = collect_lines(child.stderr.take().expect("child stderr"));
    let advertised = wait_for_var(&stderr, "THANDY_MCP_UNIX_SOCKET", Duration::from_secs(10)).await;
    assert_eq!(advertised, socket_path.to_string_lossy());
    let _session_id = wait_for_var(&stderr, "THANDY_MCP_SESSION_ID", Duration::from_secs(5)).await;
    let _token = wait_for_var(&stderr, "THANDY_MCP_TOKEN", Duration::from_secs(5)).await;

    let mode = std::fs::metadata(&socket_path)
        .expect("socket metadata")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600, "unix socket should be mode 0600");

    // First connection initializes the shared session state.
    let stream = UnixStream::connect(&socket_path).await.expect("connect 1");
    let (reader, mut writer) = stream.into_split();
    let mut reader = TokioBufReader::new(reader);
    let initialize = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "unix-test", "version": "1"}
        }
    });
    writer
        .write_all(format!("{}\n", serde_json::to_string(&initialize).unwrap()).as_bytes())
        .await
        .unwrap();
    writer
        .write_all(
            format!(
                "{}\n",
                serde_json::to_string(
                    &json!({"jsonrpc": "2.0", "method": "notifications/initialized"})
                )
                .unwrap()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    writer.flush().await.unwrap();
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .expect("initialize response timeout")
        .expect("read initialize");
    let response: Value = serde_json::from_str(line.trim()).unwrap();
    assert_eq!(response["result"]["protocolVersion"], "2025-06-18");
    drop(writer);
    drop(reader);

    // A second connection reuses the initialized session.
    let stream = UnixStream::connect(&socket_path).await.expect("connect 2");
    let (reader, mut writer) = stream.into_split();
    let mut reader = TokioBufReader::new(reader);
    writer
        .write_all(
            format!(
                "{}\n",
                serde_json::to_string(&json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "tools/call",
                    "params": {"name": "workspace.list", "arguments": {}}
                }))
                .unwrap()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    writer.flush().await.unwrap();
    line.clear();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .expect("tool response timeout")
        .expect("read tool response");
    let response: Value = serde_json::from_str(line.trim()).unwrap();
    assert_eq!(response["result"]["isError"], false);
    assert!(
        !response["result"]["structuredContent"]["workspaces"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    // Read-only scope rejects mutations over the Unix transport.
    writer
        .write_all(
            format!(
                "{}\n",
                serde_json::to_string(&json!({
                    "jsonrpc": "2.0",
                    "id": 3,
                    "method": "tools/call",
                    "params": {"name": "workspace.create", "arguments": {"name": "denied"}}
                }))
                .unwrap()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    writer.flush().await.unwrap();
    line.clear();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .expect("denied response timeout")
        .expect("read denied response");
    let response: Value = serde_json::from_str(line.trim()).unwrap();
    assert_eq!(response["error"]["code"], -32001);
    assert_eq!(response["error"]["data"]["kind"], "missing_capability");

    assert!(stdout.lock().unwrap().is_empty());
    let stderr_text = stderr.lock().unwrap().join("\n");
    assert!(stderr_text.contains("THANDY_MCP_TOKEN=thm_"));
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn cli_rejects_unsafe_transport_configuration() {
    let dir = TempDir::new("invalid");
    let non_socket = dir.path().join("not-a-socket");
    std::fs::write(&non_socket, b"keep").expect("write marker file");
    let output = Command::new(BIN)
        .arg("--data-dir")
        .arg(dir.path())
        .args([
            "--unix-socket",
            non_socket.to_str().unwrap(),
            "--rate-limit",
            "0",
        ])
        .output()
        .expect("run unix refusal");
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("refusing to replace non-socket path"),
        "stderr: {stderr}"
    );
    assert_eq!(std::fs::read(&non_socket).unwrap(), b"keep");

    let output = Command::new(BIN)
        .arg("--data-dir")
        .arg(dir.path())
        .args(["--http", "0.0.0.0:0"])
        .output()
        .expect("run non-loopback refusal");
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("non-loopback"),
        "expected loopback refusal, stderr: {stderr}"
    );

    let output = Command::new(BIN)
        .args([
            "--data-dir",
            dir.path().to_str().unwrap(),
            "--scopes",
            "bogus",
        ])
        .output()
        .expect("run scopes refusal");
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("unknown MCP scope"), "stderr: {stderr}");
}
