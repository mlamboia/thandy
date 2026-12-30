//! MCP JSON-RPC dispatcher shared by every transport.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use serde_json::{Map, Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    context::{CallContext, ProgressSink},
    domain::{now_millis, now_seconds},
    prompts,
    protocol::{
        DEFAULT_PROTOCOL_VERSION, INVALID_PARAMS, INVALID_REQUEST, Incoming, METHOD_NOT_FOUND,
        PARSE_ERROR, RESOURCE_NOT_FOUND, RpcError, SUPPORTED_PROTOCOL_VERSIONS, best_effort_id,
        failure, parse_message, success,
    },
    resources,
    security::Scopes,
    service::{McpService, ServiceError, ToolOutcome},
    tools,
};

pub const SERVER_NAME: &str = "thandy-mcp";
pub const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const UNAUTHORIZED: i64 = -32001;
pub const INVALID_OPERATION: i64 = -32003;
pub const RATE_LIMITED: i64 = -32000;
pub const REQUEST_CANCELLED: i64 = -32800;

const LIST_PAGE_SIZE: usize = 50;
const DEFAULT_RATE_LIMIT_PER_MINUTE: u32 = 600;

#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub rate_limit_per_minute: u32,
    pub token_ttl_ms: Option<i64>,
    pub max_frame_bytes: usize,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            rate_limit_per_minute: DEFAULT_RATE_LIMIT_PER_MINUTE,
            token_ttl_ms: Some(24 * 60 * 60 * 1000),
            max_frame_bytes: crate::protocol::MAX_FRAME_BYTES,
        }
    }
}

impl ServerConfig {
    pub fn unlimited_rate() -> Self {
        Self {
            rate_limit_per_minute: 0,
            ..Self::default()
        }
    }
}

struct SlidingWindowRateLimiter {
    limit: u32,
    window: Duration,
    events: std::collections::VecDeque<Instant>,
}

impl SlidingWindowRateLimiter {
    fn new(limit: u32) -> Self {
        Self {
            limit,
            window: Duration::from_secs(60),
            events: std::collections::VecDeque::new(),
        }
    }

    fn check(&mut self) -> Result<(), i64> {
        if self.limit == 0 {
            return Ok(());
        }
        let now = Instant::now();
        while let Some(front) = self.events.front() {
            if now.duration_since(*front) >= self.window {
                self.events.pop_front();
            } else {
                break;
            }
        }
        if self.events.len() >= self.limit as usize {
            let oldest = self.events.front().copied().unwrap_or(now);
            let remaining = self.window.saturating_sub(now.duration_since(oldest));
            return Err(remaining.as_millis().max(1) as i64);
        }
        self.events.push_back(now);
        Ok(())
    }
}

pub struct McpServer {
    pub service: Arc<McpService>,
    pub session_id: String,
    pub config: ServerConfig,
    initialized: AtomicBool,
    protocol_version: Mutex<String>,
    cancellations: Mutex<HashMap<String, CancellationToken>>,
    rate_limiter: Mutex<SlidingWindowRateLimiter>,
}

impl McpServer {
    pub fn new(
        service: Arc<McpService>,
        session_id: impl Into<String>,
        config: ServerConfig,
    ) -> Self {
        Self {
            service,
            session_id: session_id.into(),
            config: config.clone(),
            initialized: AtomicBool::new(false),
            protocol_version: Mutex::new(DEFAULT_PROTOCOL_VERSION.to_owned()),
            cancellations: Mutex::new(HashMap::new()),
            rate_limiter: Mutex::new(SlidingWindowRateLimiter::new(config.rate_limit_per_minute)),
        }
    }

    pub fn is_initialized(&self) -> bool {
        self.initialized.load(Ordering::SeqCst)
    }

    /// Process one raw JSON frame. Returns the response frame when one is due.
    pub async fn handle_bytes(
        &self,
        bytes: &[u8],
        notify: Option<mpsc::UnboundedSender<Value>>,
    ) -> Option<Value> {
        match parse_message(bytes) {
            Ok(incoming) => self.handle_incoming(incoming, notify).await,
            Err(error) => Some(failure(best_effort_id(bytes), error)),
        }
    }

    pub async fn handle_incoming(
        &self,
        incoming: Incoming,
        notify: Option<mpsc::UnboundedSender<Value>>,
    ) -> Option<Value> {
        match incoming {
            Incoming::Notification { method, params } => {
                self.handle_notification(&method, &params);
                None
            }
            Incoming::Request { id, method, params } => {
                let response = self.handle_request(&id, &method, &params, notify).await;
                Some(response)
            }
        }
    }

    fn handle_notification(&self, method: &str, params: &Value) {
        if method == "notifications/cancelled" {
            let Some(request_id) = params.get("requestId").or_else(|| params.get("request_id"))
            else {
                return;
            };
            let key = id_key(request_id);
            if let Ok(mut map) = self.cancellations.lock()
                && let Some(token) = map.remove(&key)
            {
                token.cancel();
            }
        }
        // `notifications/initialized` and unknown notifications are accepted
        // silently; JSON-RPC notifications never receive a response.
    }

    fn active_session(&self) -> Result<thandy_storage::McpSessionRecord, RpcError> {
        let session = self
            .service
            .with_storage(|storage| Ok(storage.get_mcp_session(&self.session_id)?))
            .map_err(map_service_error)?
            .ok_or_else(|| {
                RpcError::new(UNAUTHORIZED, "MCP session no longer exists")
                    .with_data(json!({"kind": "session_missing", "session_id": self.session_id}))
            })?;
        if !session.is_active() {
            return Err(
                RpcError::new(UNAUTHORIZED, "MCP session has been revoked").with_data(json!({
                    "kind": "session_revoked",
                    "session_id": session.id,
                })),
            );
        }
        if let Some(ttl) = self.config.token_ttl_ms
            && now_millis().saturating_sub(session.created_at) > ttl
        {
            return Err(
                RpcError::new(UNAUTHORIZED, "MCP session token has expired").with_data(json!({
                    "kind": "token_expired",
                    "session_id": session.id,
                })),
            );
        }
        Ok(session)
    }

    fn check_rate_limit(&self) -> Result<(), RpcError> {
        let mut limiter = self
            .rate_limiter
            .lock()
            .map_err(|_| RpcError::new(-32603, "rate limiter lock poisoned"))?;
        limiter.check().map_err(|retry_after_ms| {
            RpcError::new(RATE_LIMITED, "rate limit exceeded; retry shortly").with_data(json!({
                "kind": "rate_limited",
                "retryAfterMs": retry_after_ms,
                "limitPerMinute": self.config.rate_limit_per_minute,
            }))
        })
    }

    async fn handle_request(
        &self,
        id: &Value,
        method: &str,
        params: &Value,
        notify: Option<mpsc::UnboundedSender<Value>>,
    ) -> Value {
        // Session validity is checked before every request, so revoking a
        // session in the desktop panel takes effect on the very next call.
        let session = match self.active_session() {
            Ok(session) => session,
            Err(error) => return failure(id.clone(), error),
        };
        if let Err(error) = self.check_rate_limit() {
            return failure(id.clone(), error);
        }
        if method != "ping" {
            let _ = self.service.touch_session(&self.session_id);
        }
        let scopes = Scopes(session.scopes.clone());

        match method {
            "initialize" => match self.handle_initialize(params) {
                Ok(result) => success(id.clone(), result),
                Err(error) => failure(id.clone(), error),
            },
            "ping" => success(id.clone(), json!({})),
            "tools/list" => self
                .with_initialized(|| self.handle_tools_list(params, &scopes))
                .map_or_else(
                    |error| failure(id.clone(), error),
                    |result| success(id.clone(), result),
                ),
            "tools/call" => match self.handle_tools_call(id, params, &scopes, notify).await {
                Ok(result) => success(id.clone(), result),
                Err(error) => failure(id.clone(), error),
            },
            "resources/list" => self
                .with_initialized(|| self.handle_resources_list(params, &scopes))
                .map_or_else(
                    |error| failure(id.clone(), error),
                    |result| success(id.clone(), result),
                ),
            "resources/templates/list" => self
                .with_initialized(|| self.handle_resource_templates_list(params, &scopes))
                .map_or_else(
                    |error| failure(id.clone(), error),
                    |result| success(id.clone(), result),
                ),
            "resources/read" => {
                match self.with_initialized(|| self.handle_resources_read(params, &scopes)) {
                    Ok(result) => success(id.clone(), result),
                    Err(error) => failure(id.clone(), error),
                }
            }
            "prompts/list" => self
                .with_initialized(|| self.handle_prompts_list(params, &scopes))
                .map_or_else(
                    |error| failure(id.clone(), error),
                    |result| success(id.clone(), result),
                ),
            "prompts/get" => {
                match self.with_initialized(|| self.handle_prompts_get(params, &scopes)) {
                    Ok(result) => success(id.clone(), result),
                    Err(error) => failure(id.clone(), error),
                }
            }
            "logging/setLevel" => {
                if let Err(error) = self.with_initialized(|| handle_logging_level(params)) {
                    failure(id.clone(), error)
                } else {
                    success(id.clone(), json!({}))
                }
            }
            other => failure(
                id.clone(),
                RpcError::new(
                    METHOD_NOT_FOUND,
                    format!("method '{other}' is not supported"),
                )
                .with_data(json!({"kind": "method_not_found", "method": other})),
            ),
        }
    }

    fn with_initialized<T>(
        &self,
        handler: impl FnOnce() -> Result<T, RpcError>,
    ) -> Result<T, RpcError> {
        if !self.initialized.load(Ordering::SeqCst) {
            return Err(RpcError::new(
                INVALID_REQUEST,
                "server is not initialized; call initialize first",
            )
            .with_data(json!({"kind": "not_initialized"})));
        }
        handler()
    }

    fn handle_initialize(&self, params: &Value) -> Result<Value, RpcError> {
        if !params.is_object() {
            return Err(RpcError::new(
                INVALID_PARAMS,
                "initialize params must be an object",
            ));
        }
        if let Some(version) = params.get("protocolVersion")
            && !version.is_string()
        {
            return Err(RpcError::new(
                INVALID_PARAMS,
                "protocolVersion must be a string",
            ));
        }
        if let Some(client_info) = params.get("clientInfo")
            && !client_info.is_object()
        {
            return Err(RpcError::new(
                INVALID_PARAMS,
                "clientInfo must be an object",
            ));
        }
        let requested = params
            .get("protocolVersion")
            .and_then(Value::as_str)
            .unwrap_or(DEFAULT_PROTOCOL_VERSION);
        let negotiated = if SUPPORTED_PROTOCOL_VERSIONS.contains(&requested) {
            requested.to_owned()
        } else {
            DEFAULT_PROTOCOL_VERSION.to_owned()
        };
        if let Ok(mut version) = self.protocol_version.lock() {
            *version = negotiated.clone();
        }
        self.initialized.store(true, Ordering::SeqCst);
        Ok(json!({
            "protocolVersion": negotiated,
            "capabilities": {
                "tools": {"listChanged": false},
                "resources": {"subscribe": false, "listChanged": false},
                "prompts": {"listChanged": false},
                "logging": {}
            },
            "serverInfo": {
                "name": SERVER_NAME,
                "version": SERVER_VERSION
            },
            "instructions": "Thandy API workbench MCP server. Use tools for workspace/request CRUD, execution and history; resources for redacted documents; prompts for documentation and debugging. Secret values are write-only and redacted from every response."
        }))
    }

    fn handle_tools_list(&self, params: &Value, scopes: &Scopes) -> Result<Value, RpcError> {
        let offset = cursor_offset(params)?;
        let all = tools::list_tools();
        let available: Vec<Value> = all
            .into_iter()
            .filter(|tool| {
                tools::required_scopes(tool)
                    .iter()
                    .all(|scope| scopes.has(scope))
            })
            .collect();
        let total = available.len();
        let page: Vec<Value> = available
            .into_iter()
            .skip(offset)
            .take(LIST_PAGE_SIZE)
            .collect();
        let mut response = json!({ "tools": page });
        if offset + page_len(&response["tools"]) < total {
            response["nextCursor"] =
                json!(tools::encode_cursor(offset + page_len(&response["tools"])));
        }
        Ok(response)
    }

    async fn handle_tools_call(
        &self,
        id: &Value,
        params: &Value,
        scopes: &Scopes,
        notify: Option<mpsc::UnboundedSender<Value>>,
    ) -> Result<Value, RpcError> {
        let object = params
            .as_object()
            .ok_or_else(|| RpcError::new(INVALID_PARAMS, "tools/call params must be an object"))?;
        let name = object
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::new(INVALID_PARAMS, "tools/call requires a string 'name'"))?;
        let tool = tools::find_tool(name)
            .ok_or_else(|| RpcError::new(INVALID_PARAMS, format!("unknown tool '{name}'")))?;
        let required = tools::required_scopes(&tool);
        for scope in &required {
            if !scopes.has(scope) {
                return Err(RpcError::new(
                    UNAUTHORIZED,
                    format!("missing MCP capability '{scope}'"),
                )
                .with_data(json!({
                    "kind": "missing_capability",
                    "tool": name,
                    "requiredScopes": required,
                    "sessionScopes": scopes.0,
                })));
            }
        }
        let arguments = match object.get("arguments") {
            None | Some(Value::Null) => Value::Object(Map::new()),
            Some(value) if value.is_object() => value.clone(),
            Some(_) => {
                return Err(RpcError::new(
                    INVALID_PARAMS,
                    "tools/call arguments must be an object",
                ));
            }
        };
        tools::validate_arguments(name, &arguments).map_err(|message| {
            RpcError::new(INVALID_PARAMS, message)
                .with_data(json!({"kind": "invalid_arguments", "tool": name}))
        })?;

        let progress_token = params
            .get("_meta")
            .and_then(|meta| meta.get("progressToken"))
            .filter(|token| token.is_string() || token.is_number())
            .cloned();
        let call_key = id_key(id);
        let cancellation = CancellationToken::new();
        if let Ok(mut map) = self.cancellations.lock() {
            map.insert(call_key.clone(), cancellation.clone());
        }

        let progress_sink = progress_token
            .and_then(|token| notify.clone().map(|sender| ProgressSink { token, sender }));
        let ctx = CallContext {
            session_id: self.session_id.clone(),
            scopes: scopes.clone(),
            cancellation,
            progress: progress_sink,
            notifier: None,
        };
        let result = self.service.call_tool(&ctx, name, &arguments).await;
        if let Ok(mut map) = self.cancellations.lock() {
            map.remove(&call_key);
        }
        match result {
            Ok(outcome) => Ok(tool_outcome_value(outcome)),
            Err(error) => Err(map_service_error(error)),
        }
    }

    fn handle_resources_list(&self, params: &Value, scopes: &Scopes) -> Result<Value, RpcError> {
        require_scope(scopes, "read")?;
        let offset = cursor_offset(params)?;
        let all = resources::list_resources();
        let total = all.len();
        let page: Vec<Value> = all.into_iter().skip(offset).take(LIST_PAGE_SIZE).collect();
        let mut response = json!({ "resources": page });
        if offset + page_len(&response["resources"]) < total {
            response["nextCursor"] = json!(tools::encode_cursor(
                offset + page_len(&response["resources"])
            ));
        }
        Ok(response)
    }

    fn handle_resource_templates_list(
        &self,
        params: &Value,
        scopes: &Scopes,
    ) -> Result<Value, RpcError> {
        require_scope(scopes, "read")?;
        let offset = cursor_offset(params)?;
        let all = resources::list_resource_templates();
        let total = all.len();
        let page: Vec<Value> = all.into_iter().skip(offset).take(LIST_PAGE_SIZE).collect();
        let mut response = json!({ "resourceTemplates": page });
        if offset + page_len(&response["resourceTemplates"]) < total {
            response["nextCursor"] = json!(tools::encode_cursor(
                offset + page_len(&response["resourceTemplates"])
            ));
        }
        Ok(response)
    }

    fn handle_resources_read(&self, params: &Value, scopes: &Scopes) -> Result<Value, RpcError> {
        require_scope(scopes, "read")?;
        let uri = params.get("uri").and_then(Value::as_str).ok_or_else(|| {
            RpcError::new(INVALID_PARAMS, "resources/read requires a string 'uri'")
        })?;
        if uri.len() > 2048 || !uri.starts_with("thandy://") {
            return Err(RpcError::new(
                INVALID_PARAMS,
                "uri must be a thandy:// resource URI",
            ));
        }
        let content = resources::read_resource(&self.service, uri).map_err(map_service_error)?;
        Ok(json!({
            "contents": [{
                "uri": content.uri,
                "mimeType": content.mime_type,
                "text": content.text
            }]
        }))
    }

    fn handle_prompts_list(&self, params: &Value, scopes: &Scopes) -> Result<Value, RpcError> {
        require_scope(scopes, "read")?;
        let offset = cursor_offset(params)?;
        let all = prompts::list_prompts();
        let total = all.len();
        let page: Vec<Value> = all.into_iter().skip(offset).take(LIST_PAGE_SIZE).collect();
        let mut response = json!({ "prompts": page });
        if offset + page_len(&response["prompts"]) < total {
            response["nextCursor"] = json!(tools::encode_cursor(
                offset + page_len(&response["prompts"])
            ));
        }
        Ok(response)
    }

    fn handle_prompts_get(&self, params: &Value, scopes: &Scopes) -> Result<Value, RpcError> {
        require_scope(scopes, "read")?;
        let name = params
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::new(INVALID_PARAMS, "prompts/get requires a string 'name'"))?;
        let arguments = match params.get("arguments") {
            None | Some(Value::Null) => Value::Object(Map::new()),
            Some(value) if value.is_object() => value.clone(),
            Some(_) => {
                return Err(RpcError::new(
                    INVALID_PARAMS,
                    "prompts/get arguments must be an object",
                ));
            }
        };
        let result =
            prompts::get_prompt(&self.service, name, &arguments).map_err(map_service_error)?;
        Ok(json!({
            "description": result.description,
            "messages": result.messages
        }))
    }
}

fn handle_logging_level(params: &Value) -> Result<(), RpcError> {
    let level = params.get("level").and_then(Value::as_str).ok_or_else(|| {
        RpcError::new(INVALID_PARAMS, "logging/setLevel requires a string 'level'")
    })?;
    if !matches!(
        level,
        "debug" | "info" | "notice" | "warning" | "error" | "critical" | "alert" | "emergency"
    ) {
        return Err(RpcError::new(
            INVALID_PARAMS,
            format!("unknown logging level '{level}'"),
        ));
    }
    Ok(())
}

fn require_scope(scopes: &Scopes, scope: &str) -> Result<(), RpcError> {
    if scopes.has(scope) {
        Ok(())
    } else {
        Err(
            RpcError::new(UNAUTHORIZED, format!("missing MCP capability '{scope}'")).with_data(
                json!({
                    "kind": "missing_capability",
                    "requiredScopes": [scope],
                    "sessionScopes": scopes.0,
                }),
            ),
        )
    }
}

fn cursor_offset(params: &Value) -> Result<usize, RpcError> {
    match params.get("cursor") {
        None | Some(Value::Null) => Ok(0),
        Some(Value::String(cursor)) if cursor.is_empty() => Ok(0),
        Some(Value::String(cursor)) => {
            tools::decode_cursor(cursor).map_err(|message| RpcError::new(INVALID_PARAMS, message))
        }
        Some(_) => Err(RpcError::new(INVALID_PARAMS, "cursor must be a string")),
    }
}

fn page_len(value: &Value) -> usize {
    value.as_array().map_or(0, Vec::len)
}

fn id_key(id: &Value) -> String {
    match id {
        Value::String(value) => format!("s:{value}"),
        Value::Number(value) => format!("n:{value}"),
        Value::Null => "null".to_owned(),
        other => format!("j:{other}"),
    }
}

pub fn tool_outcome_value(outcome: ToolOutcome) -> Value {
    let text =
        serde_json::to_string_pretty(&outcome.value).unwrap_or_else(|_| outcome.value.to_string());
    let structured = if outcome.value.is_object() {
        outcome.value.clone()
    } else {
        json!({ "value": outcome.value })
    };
    json!({
        "content": [{
            "type": "text",
            "text": text
        }],
        "structuredContent": structured,
        "isError": outcome.is_error
    })
}

pub fn map_service_error(error: ServiceError) -> RpcError {
    match error {
        ServiceError::InvalidParams(message) => {
            RpcError::new(INVALID_PARAMS, message).with_data(json!({"kind": "invalid_params"}))
        }
        ServiceError::Forbidden(message) => {
            RpcError::new(UNAUTHORIZED, message).with_data(json!({"kind": "forbidden"}))
        }
        ServiceError::NotFound(message) => {
            RpcError::new(RESOURCE_NOT_FOUND, message).with_data(json!({"kind": "not_found"}))
        }
        ServiceError::Invalid(message) => RpcError::new(INVALID_OPERATION, message)
            .with_data(json!({"kind": "invalid_operation"})),
        ServiceError::Storage(message) | ServiceError::Internal(message) => {
            RpcError::new(-32603, message).with_data(json!({"kind": "internal"}))
        }
        ServiceError::Cancelled => RpcError::new(REQUEST_CANCELLED, "request cancelled")
            .with_data(json!({"kind": "cancelled"})),
    }
}

/// Parse a raw frame and return a response; used by transports that do not
/// have a ready `McpServer` (for example the HTTP auth layer).
pub fn parse_error_response(bytes: &[u8]) -> Option<Value> {
    match parse_message(bytes) {
        Ok(_) => None,
        Err(error) => Some(failure(best_effort_id(bytes), error)),
    }
}

pub fn protocol_parse_error() -> RpcError {
    RpcError::new(PARSE_ERROR, "invalid JSON")
}

pub fn session_id_uuid() -> String {
    Uuid::new_v4().to_string()
}

pub fn now() -> (u64, i64) {
    (now_seconds(), now_millis())
}
