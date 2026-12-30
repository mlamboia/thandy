use std::{
    collections::{HashMap, VecDeque},
    net::SocketAddr,
    sync::{Arc, Mutex, RwLock},
};

use axum::{
    Router,
    body::{Body, to_bytes},
    extract::{Path, State},
    http::{HeaderValue, Request, StatusCode, header::CONTENT_TYPE},
    response::Response,
    routing::any,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::domain::{WebhookEndpoint, WebhookHeader, WebhookRequest, now_seconds};

const MAX_REQUEST_BYTES: usize = 512 * 1024;

#[derive(Clone)]
struct ServerState {
    endpoints: Arc<RwLock<HashMap<Uuid, WebhookEndpoint>>>,
    requests: Arc<Mutex<VecDeque<WebhookRequest>>>,
    persist: Arc<dyn Fn(WebhookRequest) + Send + Sync>,
}

pub struct WebhookRuntime {
    address: SocketAddr,
    state: ServerState,
    shutdown: CancellationToken,
}

impl WebhookRuntime {
    pub fn start(
        persist: Arc<dyn Fn(WebhookRequest) + Send + Sync>,
        initial_requests: Vec<WebhookRequest>,
    ) -> Result<Self, String> {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0))
            .map_err(|error| format!("could not start local webhook listener: {error}"))?;
        listener
            .set_nonblocking(true)
            .map_err(|error| format!("could not configure webhook listener: {error}"))?;
        let address = listener
            .local_addr()
            .map_err(|error| format!("could not read webhook address: {error}"))?;
        let shutdown = CancellationToken::new();
        let thread_shutdown = shutdown.clone();
        let state = ServerState {
            endpoints: Arc::new(RwLock::new(HashMap::new())),
            requests: Arc::new(Mutex::new(VecDeque::from(initial_requests))),
            persist,
        };
        let thread_state = state.clone();
        std::thread::Builder::new()
            .name("thandy-mcp-webhook".to_owned())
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
            .map_err(|error| format!("could not start webhook thread: {error}"))?;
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
}

impl Drop for WebhookRuntime {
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
        requests.push_back(entry.clone());
        while requests.len() > 1000 {
            requests.pop_front();
        }
    }
    (state.persist)(entry);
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
