use std::{
    collections::{HashMap, VecDeque},
    net::SocketAddr,
    sync::{Arc, Mutex, RwLock},
    thread,
    time::{SystemTime, UNIX_EPOCH},
};

use axum::{
    Router,
    body::{Body, to_bytes},
    extract::{Path, State},
    http::{HeaderValue, Request, StatusCode, header::CONTENT_TYPE},
    response::Response,
    routing::any,
};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const MAX_REQUEST_BYTES: usize = 512 * 1024;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WebhookEndpoint {
    pub id: Uuid,
    pub name: String,
    pub duration_hours: u16,
    pub response_status: u16,
    pub response_content_type: String,
    pub response_body: String,
    #[serde(default)]
    pub active_until: Option<u64>,
}

impl WebhookEndpoint {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            id: Uuid::new_v4(),
            name: name.into(),
            duration_hours: 4,
            response_status: 200,
            response_content_type: "application/json".to_owned(),
            response_body: "{\n  \"ok\": true\n}".to_owned(),
            active_until: None,
        }
    }

    pub fn is_active(&self, now: u64) -> bool {
        self.active_until
            .is_some_and(|active_until| active_until > now)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WebhookRequest {
    pub id: Uuid,
    #[serde(default)]
    pub webhook_id: Uuid,
    pub received_at: u64,
    pub method: String,
    pub path: String,
    pub headers: Vec<WebhookHeader>,
    pub body: String,
    pub response_status: u16,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WebhookHeader {
    pub name: String,
    pub value: String,
}

#[derive(Clone)]
struct ServerState {
    endpoints: Arc<RwLock<HashMap<Uuid, WebhookEndpoint>>>,
    requests: Arc<Mutex<VecDeque<WebhookRequest>>>,
    request_limit: Arc<RwLock<usize>>,
}

pub struct WebhookService {
    address: SocketAddr,
    state: ServerState,
    shutdown: CancellationToken,
}

impl WebhookService {
    pub fn start(
        request_limit: usize,
        initial_requests: Vec<WebhookRequest>,
    ) -> Result<Self, String> {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0))
            .map_err(|error| format!("Could not start the local webhook server: {error}"))?;
        listener
            .set_nonblocking(true)
            .map_err(|error| format!("Could not configure the webhook server: {error}"))?;
        let address = listener
            .local_addr()
            .map_err(|error| format!("Could not read the webhook server address: {error}"))?;
        let shutdown = CancellationToken::new();
        let thread_shutdown = shutdown.clone();
        let request_limit = request_limit.clamp(1, 1_000);
        let mut requests = VecDeque::from(initial_requests);
        while requests.len() > request_limit {
            requests.pop_front();
        }
        let state = ServerState {
            endpoints: Arc::new(RwLock::new(HashMap::new())),
            requests: Arc::new(Mutex::new(requests)),
            request_limit: Arc::new(RwLock::new(request_limit)),
        };
        let thread_state = state.clone();

        thread::Builder::new()
            .name("thandy-webhook-server".to_owned())
            .spawn(move || {
                let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    return;
                };
                runtime.block_on(async move {
                    let Ok(listener) = tokio::net::TcpListener::from_std(listener) else {
                        return;
                    };
                    let application = Router::new()
                        .route("/hooks/{id}", any(receive_request))
                        .with_state(thread_state);
                    let server = axum::serve(listener, application)
                        .with_graceful_shutdown(thread_shutdown.cancelled_owned());
                    let _ = server.await;
                });
            })
            .map_err(|error| format!("Could not start the webhook server thread: {error}"))?;

        Ok(Self {
            address,
            state,
            shutdown,
        })
    }

    pub fn address(&self) -> SocketAddr {
        self.address
    }

    pub fn update_endpoints(&self, endpoints: &[WebhookEndpoint]) {
        let now = now_seconds();
        if let Ok(mut active) = self.state.endpoints.write() {
            *active = endpoints
                .iter()
                .filter(|endpoint| endpoint.is_active(now))
                .cloned()
                .map(|endpoint| (endpoint.id, endpoint))
                .collect();
        }
    }

    pub fn set_request_limit(&self, limit: usize) {
        let limit = limit.clamp(1, 1_000);
        if let Ok(mut current) = self.state.request_limit.write() {
            *current = limit;
        }
        self.trim_requests();
    }

    pub fn requests(&self) -> Vec<WebhookRequest> {
        self.state
            .requests
            .lock()
            .map(|requests| requests.iter().cloned().collect())
            .unwrap_or_default()
    }

    fn trim_requests(&self) {
        let limit = self
            .state
            .request_limit
            .read()
            .map(|limit| *limit)
            .unwrap_or(20);
        if let Ok(mut requests) = self.state.requests.lock() {
            while requests.len() > limit {
                requests.pop_front();
            }
        }
    }
}

impl Drop for WebhookService {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

async fn receive_request(
    State(state): State<ServerState>,
    Path(id): Path<Uuid>,
    request: Request<Body>,
) -> Response<Body> {
    let endpoint = state
        .endpoints
        .read()
        .ok()
        .and_then(|endpoints| endpoints.get(&id).cloned());
    let Some(endpoint) = endpoint else {
        return response(
            StatusCode::NOT_FOUND,
            "text/plain; charset=utf-8",
            "Webhook not found",
        );
    };
    if !endpoint.is_active(now_seconds()) {
        return response(
            StatusCode::GONE,
            "text/plain; charset=utf-8",
            "Webhook expired",
        );
    }

    let (parts, body) = request.into_parts();
    let body = match to_bytes(body, MAX_REQUEST_BYTES).await {
        Ok(body) => body,
        Err(_) => {
            return response(
                StatusCode::PAYLOAD_TOO_LARGE,
                "text/plain; charset=utf-8",
                "Webhook request body exceeds 512 KiB",
            );
        }
    };
    let headers = parts
        .headers
        .iter()
        .map(|(name, value)| WebhookHeader {
            name: name.as_str().to_owned(),
            value: value
                .to_str()
                .map(str::to_owned)
                .unwrap_or_else(|_| "<binary header value>".to_owned()),
        })
        .collect();
    let status =
        StatusCode::from_u16(endpoint.response_status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let entry = WebhookRequest {
        id: Uuid::new_v4(),
        webhook_id: id,
        received_at: now_seconds(),
        method: parts.method.to_string(),
        path: parts
            .uri
            .path_and_query()
            .map_or_else(|| parts.uri.path().to_owned(), |uri| uri.to_string()),
        headers,
        body: String::from_utf8_lossy(&body).into_owned(),
        response_status: status.as_u16(),
    };
    if let Ok(mut requests) = state.requests.lock() {
        let limit = state.request_limit.read().map(|limit| *limit).unwrap_or(20);
        requests.push_back(entry);
        while requests.len() > limit {
            requests.pop_front();
        }
    }

    response(
        status,
        &endpoint.response_content_type,
        &endpoint.response_body,
    )
}

fn response(status: StatusCode, content_type: &str, body: &str) -> Response<Body> {
    let content_type = HeaderValue::from_str(content_type)
        .unwrap_or_else(|_| HeaderValue::from_static("text/plain; charset=utf-8"));
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, content_type)
        .header("access-control-allow-origin", "*")
        .header(
            "access-control-allow-methods",
            "GET, POST, PUT, PATCH, DELETE, OPTIONS, HEAD",
        )
        .header("access-control-allow-headers", "*")
        .body(Body::from(body.to_owned()))
        .unwrap_or_else(|_| Response::new(Body::from("Webhook response error")))
}

fn now_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
