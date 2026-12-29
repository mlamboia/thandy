//! Stdio, loopback Streamable HTTP and Unix-socket transports.

use std::{
    collections::HashMap,
    io::BufRead,
    net::{IpAddr, SocketAddr},
    path::PathBuf,
    sync::Arc,
};

use axum::{
    Router,
    body::{Body, to_bytes},
    extract::State,
    http::{
        HeaderMap, Method, Request, StatusCode,
        header::{ALLOW, AUTHORIZATION, CONTENT_TYPE, ORIGIN, WWW_AUTHENTICATE},
    },
    response::{IntoResponse, Response},
    routing::any,
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::mpsc,
};
use tokio_util::sync::CancellationToken;

use crate::{
    protocol::{
        Incoming, MAX_FRAME_BYTES, RpcError, encode_message, failure, parse_content_length,
        parse_message,
    },
    server::{McpServer, ServerConfig, map_service_error},
    service::McpService,
};

const MAX_HEADER_LINES: usize = 64;
const HTTP_SESSION_HEADER: &str = "mcp-session-id";

#[derive(Debug)]
pub enum FrameRead {
    Eof,
    Frame(Vec<u8>),
    Error(Option<Vec<u8>>, RpcError),
}

/// Reads one JSON-RPC frame using either newline-delimited JSON or an optional
/// `Content-Length` header (LSP-style framing).
pub fn read_frame<R: BufRead>(reader: &mut R, max_bytes: usize) -> FrameRead {
    let mut line = String::new();
    let first = true;
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => {
                return if first { FrameRead::Eof } else { FrameRead::Frame(Vec::new()) };
            }
            Ok(_) => {}
            Err(error) => {
                return FrameRead::Error(
                    None,
                    RpcError::new(-32700, format!("failed to read transport: {error}")),
                );
            }
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if first {
                continue;
            }
            return FrameRead::Error(None, RpcError::new(-32700, "empty frame"));
        }
        if first {
            if let Some(result) = parse_content_length(trimmed) {
                match result {
                    Ok(length) => {
                        if length > max_bytes {
                            return FrameRead::Error(
                                None,
                                RpcError::new(
                                    -32600,
                                    format!("message exceeds {max_bytes} bytes"),
                                ),
                            );
                        }
                        for _ in 0..MAX_HEADER_LINES {
                            line.clear();
                            match reader.read_line(&mut line) {
                                Ok(0) => {
                                    return FrameRead::Error(
                                        None,
                                        RpcError::new(-32700, "unexpected end of headers"),
                                    );
                                }
                                Ok(_) => {}
                                Err(error) => {
                                    return FrameRead::Error(
                                        None,
                                        RpcError::new(-32700, format!("failed to read header: {error}")),
                                    );
                                }
                            }
                            if line.trim().is_empty() {
                                let mut buffer = vec![0_u8; length];
                                if let Err(error) = reader.read_exact(&mut buffer) {
                                    return FrameRead::Error(
                                        None,
                                        RpcError::new(-32700, format!("truncated frame: {error}")),
                                    );
                                }
                                return FrameRead::Frame(buffer);
                            }
                            if line.len() > 4096 {
                                return FrameRead::Error(
                                    None,
                                    RpcError::new(-32700, "header line too long"),
                                );
                            }
                        }
                        return FrameRead::Error(
                            None,
                            RpcError::new(-32700, "too many header lines"),
                        );
                    }
                    Err(error) => return FrameRead::Error(None, error),
                }
            }
        }
        if line.len() > max_bytes + 1 {
            return FrameRead::Error(
                None,
                RpcError::new(-32600, format!("message exceeds {max_bytes} bytes")),
            );
        }
        return FrameRead::Frame(line.trim_end_matches(['\r', '\n']).as_bytes().to_vec());
    }
}

/// Runs the newline/Content-Length stdio loop until stdin closes.
pub async fn run_stdio(
    service: Arc<McpService>,
    session_id: String,
    config: ServerConfig,
) -> Result<(), String> {
    let server = Arc::new(McpServer::new(service, session_id, config.clone()));
    let stdin = std::io::stdin();
    let (tx, mut rx) = mpsc::unbounded_channel::<Value>();
    let writer = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(message) = rx.recv().await {
            let bytes = encode_message(&message);
            if stdout.write_all(&bytes).await.is_err() {
                break;
            }
            if stdout.flush().await.is_err() {
                break;
            }
        }
    });
    let mut reader = std::io::BufReader::new(stdin.lock());
    let mut tasks = tokio::task::JoinSet::new();
    let max_bytes = config.max_frame_bytes;
    loop {
        let frame = read_frame(&mut reader, max_bytes);
        match frame {
            FrameRead::Eof => break,
            FrameRead::Frame(bytes) if bytes.is_empty() => continue,
            FrameRead::Frame(bytes) => {
                let server = server.clone();
                let tx = tx.clone();
                tasks.spawn(async move {
                    if let Some(response) = server.handle_bytes(&bytes, Some(tx.clone())).await {
                        let _ = tx.send(response);
                    }
                });
            }
            FrameRead::Error(id_hint, error) => {
                let id = id_hint.map(|bytes| crate::protocol::best_effort_id(&bytes));
                let _ = tx.send(failure(id.unwrap_or(Value::Null), error));
            }
        }
    }
    while tasks.join_next().await.is_some() {}
    drop(tx);
    let _ = writer.await;
    Ok(())
}

/// Runs the loopback Streamable HTTP transport until shutdown is cancelled.
pub async fn run_http(
    service: Arc<McpService>,
    address: SocketAddr,
    config: ServerConfig,
    shutdown: CancellationToken,
) -> Result<(), String> {
    if !is_loopback(address.ip()) {
        return Err(format!(
            "refusing to bind MCP HTTP to non-loopback address {address}"
        ));
    }
    let listener = tokio::net::TcpListener::bind(address)
        .await
        .map_err(|error| format!("could not bind MCP HTTP on {address}: {error}"))?;
    let bound = listener
        .local_addr()
        .map_err(|error| format!("could not read MCP HTTP address: {error}"))?;
    eprintln!("THANDY_MCP_HTTP_URL=http://{bound}/mcp");
    let state = Arc::new(HttpState {
        service,
        sessions: std::sync::Mutex::new(HashMap::new()),
        config,
    });
    let app = Router::new()
        .route("/mcp", any(http_handler))
        .with_state(state);
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown.cancelled_owned())
        .await
        .map_err(|error| format!("MCP HTTP server failed: {error}"))
}

struct HttpState {
    service: Arc<McpService>,
    sessions: std::sync::Mutex<HashMap<String, Arc<McpServer>>>,
    config: ServerConfig,
}

fn is_loopback(ip: IpAddr) -> bool {
    ip.is_loopback()
}

fn unauthorized(message: &str) -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [(WWW_AUTHENTICATE, "Bearer realm=\"thandy-mcp\"")],
        message.to_owned(),
    )
        .into_response()
}

fn json_response(status: StatusCode, value: &Value) -> Response {
    let body = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn origin_allowed(origin: &str) -> bool {
    let Ok(url) = origin.parse::<axum::http::Uri>() else {
        return false;
    };
    let Some(authority) = url.authority() else {
        return false;
    };
    let host = authority.host();
    host == "localhost" || host == "127.0.0.1" || host == "::1" || host == "[::1]"
}

fn bearer_token(headers: &HeaderMap) -> Option<String> {
    let value = headers.get(AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = value.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = token.trim();
    (!token.is_empty()).then(|| token.to_owned())
}

fn header_text(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

async fn http_handler(State(state): State<Arc<HttpState>>, request: Request<Body>) -> Response {
    let method = request.method().clone();
    let headers = request.headers().clone();
    if method == Method::OPTIONS {
        return (StatusCode::NO_CONTENT, [(ALLOW, "POST, GET, DELETE, OPTIONS")]).into_response();
    }
    if let Some(origin) = header_text(&headers, ORIGIN.as_str()) {
        if !origin_allowed(&origin) {
            return (
                StatusCode::FORBIDDEN,
                "origin is not a loopback origin".to_owned(),
            )
                .into_response();
        }
    }
    let Some(token) = bearer_token(&headers) else {
        return unauthorized("missing MCP bearer token");
    };
    let session_header = header_text(&headers, HTTP_SESSION_HEADER);
    let session = match state
        .service
        .authenticate(&token, session_header.as_deref())
    {
        Ok(session) => session,
        Err(error) => return unauthorized(&error.to_string()),
    };
    match method {
        Method::GET => (
            StatusCode::METHOD_NOT_ALLOWED,
            [(ALLOW, "POST, DELETE")],
            "GET streaming is not enabled; use POST /mcp",
        )
            .into_response(),
        Method::DELETE => {
            match state.service.revoke_session(&session.id) {
                Ok(revoked) => {
                    if let Ok(mut sessions) = state.sessions.lock() {
                        sessions.remove(&session.id);
                    }
                    json_response(StatusCode::OK, &json!({ "revoked": revoked, "session_id": session.id }))
                }
                Err(error) => json_response(StatusCode::INTERNAL_SERVER_ERROR, &json!({
                    "error": map_service_error(error)
                })),
            }
        }
        Method::POST => {
            let content_type = header_text(&headers, CONTENT_TYPE.as_str());
            let valid_content_type = content_type.as_deref().is_some_and(|content_type| {
                content_type
                    .split(';')
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .eq_ignore_ascii_case("application/json")
            });
            if !valid_content_type {
                return (
                    StatusCode::UNSUPPORTED_MEDIA_TYPE,
                    "Content-Type must be application/json",
                )
                    .into_response();
            }
            let max_bytes = state.config.max_frame_bytes;
            let body = match to_bytes(request.into_body(), max_bytes.saturating_add(1)).await {
                Ok(body) if body.len() <= max_bytes => body,
                Ok(_) => {
                    return (
                        StatusCode::PAYLOAD_TOO_LARGE,
                        format!("MCP message exceeds {max_bytes} bytes"),
                    )
                        .into_response();
                }
                Err(error) => {
                    return (StatusCode::BAD_REQUEST, format!("could not read body: {error}"))
                        .into_response();
                }
            };
            let incoming = match parse_message(&body) {
                Ok(incoming) => incoming,
                Err(error) => {
                    return json_response(
                        StatusCode::BAD_REQUEST,
                        &failure(crate::protocol::best_effort_id(&body), error),
                    );
                }
            };
            let server = match server_for_session(&state, &session.id) {
                Ok(server) => server,
                Err(error) => {
                    return json_response(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        &failure(Value::Null, error),
                    );
                }
            };
            match incoming {
                Incoming::Notification { method, params } => {
                    server
                        .handle_incoming(
                            Incoming::Notification { method, params },
                            None,
                        )
                        .await;
                    StatusCode::ACCEPTED.into_response()
                }
                Incoming::Request { id, method, params } => {
                    let Some(response) = server
                        .handle_incoming(Incoming::Request { id, method, params }, None)
                        .await
                    else {
                        return StatusCode::ACCEPTED.into_response();
                    };
                    json_response(StatusCode::OK, &response)
                }
            }
        }
        _ => (
            StatusCode::METHOD_NOT_ALLOWED,
            [(ALLOW, "POST, GET, DELETE, OPTIONS")],
        )
            .into_response(),
    }
}

fn server_for_session(
    state: &HttpState,
    session_id: &str,
) -> Result<Arc<McpServer>, RpcError> {
    let mut sessions = state
        .sessions
        .lock()
        .map_err(|_| RpcError::new(-32603, "MCP session map lock poisoned"))?;
    if let Some(server) = sessions.get(session_id) {
        return Ok(server.clone());
    }
    let server = Arc::new(McpServer::new(
        state.service.clone(),
        session_id.to_owned(),
        state.config.clone(),
    ));
    sessions.insert(session_id.to_owned(), server.clone());
    Ok(server)
}

/// Serves newline-delimited JSON-RPC over a Unix socket. The socket is created
/// with mode 0600 and connections share the configured session.
pub async fn run_unix(
    service: Arc<McpService>,
    session_id: String,
    path: PathBuf,
    config: ServerConfig,
    shutdown: CancellationToken,
) -> Result<(), String> {
    if let Ok(metadata) = std::fs::symlink_metadata(&path) {
        use std::os::unix::fs::FileTypeExt;
        if !metadata.file_type().is_socket() {
            return Err(format!(
                "refusing to replace non-socket path {}", path.display()
            ));
        }
        std::fs::remove_file(&path)
            .map_err(|error| format!("could not remove stale socket {}: {error}", path.display()))?;
    }
    let listener = tokio::net::UnixListener::bind(&path)
        .map_err(|error| format!("could not bind Unix socket {}: {error}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .map_err(|error| format!("could not secure Unix socket {}: {error}", path.display()))?;
    }
    eprintln!("THANDY_MCP_UNIX_SOCKET={}", path.display());
    let server = Arc::new(McpServer::new(service, session_id, config));
    loop {
        tokio::select! {
            () = shutdown.cancelled() => break,
            accepted = listener.accept() => {
                let (stream, _) = match accepted {
                    Ok(pair) => pair,
                    Err(error) => {
                        if shutdown.is_cancelled() { break; }
                        return Err(format!("Unix socket accept failed: {error}"));
                    }
                };
                let server = server.clone();
                tokio::spawn(async move {
                    let _ = serve_unix_connection(stream, server).await;
                });
            }
        }
    }
    let _ = std::fs::remove_file(&path);
    Ok(())
}

async fn serve_unix_connection(
    stream: tokio::net::UnixStream,
    server: Arc<McpServer>,
) -> Result<(), String> {
    let (mut reader, mut writer) = stream.into_split();
    let (tx, mut rx) = mpsc::unbounded_channel::<Value>();
    let writer_task = tokio::spawn(async move {
        while let Some(message) = rx.recv().await {
            let bytes = encode_message(&message);
            if writer.write_all(&bytes).await.is_err() {
                break;
            }
        }
    });
    let mut buffer = Vec::new();
    let mut chunk = [0_u8; 8192];
    loop {
        let read = reader
            .read(&mut chunk)
            .await
            .map_err(|error| format!("Unix socket read failed: {error}"))?;
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if buffer.len() > MAX_FRAME_BYTES.saturating_mul(2) {
            return Err("Unix socket client sent an oversized frame".to_owned());
        }
        while let Some(position) = buffer.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = buffer.drain(..=position).collect();
            let line = line[..line.len() - 1].to_vec();
            if line.iter().all(|byte| byte.is_ascii_whitespace()) {
                continue;
            }
            let server = server.clone();
            let tx = tx.clone();
            tokio::spawn(async move {
                if let Some(response) = server.handle_bytes(&line, Some(tx.clone())).await {
                    let _ = tx.send(response);
                }
            });
        }
    }
    drop(tx);
    let _ = writer_task.await;
    Ok(())
}

/// Formats a token for a URL-safe opaque bearer credential (helper used by
/// tests and CLI output).
pub fn redact_token(token: &str) -> String {
    let digest = crate::security::hash_token(token);
    let short = URL_SAFE_NO_PAD.encode(digest.as_bytes().get(..6).unwrap_or_default());
    format!("thm_…{short}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn read_all(input: &[u8]) -> Vec<FrameRead> {
        let mut cursor = Cursor::new(input);
        let mut frames = Vec::new();
        loop {
            match read_frame(&mut cursor, 1024) {
                FrameRead::Eof => break,
                other => frames.push(other),
            }
        }
        frames
    }

    #[test]
    fn parses_newline_and_content_length_framing() {
        let frames = read_all(
            b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\nContent-Length: 2\r\n\r\n{}",
        );
        assert_eq!(frames.len(), 2);
        assert!(matches!(&frames[0], FrameRead::Frame(bytes) if bytes == br#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#));
        assert!(matches!(&frames[1], FrameRead::Frame(bytes) if bytes == b"{}"));
    }

    #[test]
    fn rejects_oversized_and_invalid_framing_without_panicking() {
        let huge = vec![b'x'; 2048];
        let frames = read_all(&huge);
        assert!(matches!(frames[0], FrameRead::Error(_, _)));

        let frames = read_all(b"Content-Length: nope\r\n\r\n");
        assert!(matches!(frames[0], FrameRead::Error(_, _)));

        let frames = read_all(b"Content-Length: 99999\r\n\r\n");
        assert!(matches!(frames[0], FrameRead::Error(_, _)));
    }

    #[test]
    fn origin_check_allows_only_loopback_and_bearer_parsing_is_strict() {
        assert!(origin_allowed("http://localhost:3000"));
        assert!(origin_allowed("http://127.0.0.1"));
        assert!(origin_allowed("http://[::1]:8080"));
        assert!(!origin_allowed("https://evil.example"));
        assert!(!origin_allowed("null"));

        let mut headers = HeaderMap::new();
        assert!(bearer_token(&headers).is_none());
        headers.insert(AUTHORIZATION, "Basic abc".parse().unwrap());
        assert!(bearer_token(&headers).is_none());
        headers.insert(AUTHORIZATION, "Bearer   secret-token ".parse().unwrap());
        assert_eq!(bearer_token(&headers).as_deref(), Some("secret-token"));
    }

    #[test]
    fn redacted_token_never_contains_the_raw_secret() {
        let token = "thm_abcdef123456";
        let redacted = redact_token(token);
        assert!(!redacted.contains(token));
        assert!(redacted.starts_with("thm_"));
    }

    #[test]
    fn oversized_line_is_rejected() {
        let mut input = vec![b'a'; 4096];
        input.push(b'\n');
        let frames = read_all(&input);
        assert!(matches!(frames[0], FrameRead::Error(_, _)));
    }
}
