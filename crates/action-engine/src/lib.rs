mod output;
mod preprocess;
mod request;
mod response;

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use reqwest::Client;
use serde_json::Value;
use thandy_action_core::{ActionDefinition, ExecutionState};
use thiserror::Error;
use tokio::sync::{Semaphore, broadcast};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub use output::{OutputAction, OutputError, plan_outputs};
pub use preprocess::PreprocessError;
pub use request::{HttpHeader, HttpParameter, MultipartField, MultipartValueKind, RequestBody};
pub use response::ResponseBody;

const DEFAULT_MAX_RESPONSE_BYTES: usize = 10 * 1024 * 1024;

/// Shared HTTP execution service. One Reqwest client and a bounded semaphore are
/// reused by every action instead of creating a client or runtime per request.
#[derive(Clone)]
pub struct ActionEngine {
    client: Client,
    slots: Arc<Semaphore>,
    events: broadcast::Sender<ExecutionEvent>,
    max_response_bytes: usize,
}

impl ActionEngine {
    pub fn new(max_concurrent: usize, max_response_bytes: usize) -> Result<Self, EngineError> {
        let client = Client::builder()
            .pool_max_idle_per_host(4)
            .pool_idle_timeout(Duration::from_secs(90))
            .user_agent(concat!("Thandy/", env!("CARGO_PKG_VERSION")))
            .build()?;
        let (events, _) = broadcast::channel(128);

        Ok(Self {
            client,
            slots: Arc::new(Semaphore::new(max_concurrent.max(1))),
            events,
            max_response_bytes: if max_response_bytes == 0 {
                DEFAULT_MAX_RESPONSE_BYTES
            } else {
                max_response_bytes
            },
        })
    }

    pub fn subscribe(&self) -> broadcast::Receiver<ExecutionEvent> {
        self.events.subscribe()
    }

    pub async fn execute(
        &self,
        action: &ActionDefinition,
        input: ExecutionInput,
        cancellation: CancellationToken,
    ) -> Result<ExecutionResult, EngineError> {
        action.validate()?;
        let execution_id = Uuid::new_v4();
        let action_id = action.id;
        let mut input = input;
        input.values.insert(
            "execution.id".to_owned(),
            Value::String(execution_id.to_string()),
        );

        let permit = tokio::select! {
            _ = cancellation.cancelled() => {
                self.emit(execution_id, action_id, ExecutionState::Cancelled);
                return Err(EngineError::Cancelled);
            }
            permit = Arc::clone(&self.slots).acquire_owned() => {
                permit.map_err(|_| EngineError::ConcurrencyClosed)?
            }
        };

        self.emit(execution_id, action_id, ExecutionState::Preprocessing);
        if let Err(error) = preprocess::apply(&action.preprocessing, &mut input) {
            self.emit(execution_id, action_id, ExecutionState::Failed);
            return Err(error.into());
        }
        self.emit(execution_id, action_id, ExecutionState::Executing);
        let result = tokio::select! {
            _ = cancellation.cancelled() => Err(EngineError::Cancelled),
            result = self.execute_http(action, input, execution_id) => result,
        };
        drop(permit);

        match result {
            Ok((status, headers, content_type, bytes)) => {
                self.emit(execution_id, action_id, ExecutionState::ProcessingResponse);
                let handled = match response::handle(
                    &action.response.kind,
                    &action.response.config,
                    &content_type,
                    bytes,
                ) {
                    Ok(handled) => handled,
                    Err(error) => {
                        self.emit(execution_id, action_id, ExecutionState::Failed);
                        return Err(error.into());
                    }
                };
                self.emit(execution_id, action_id, ExecutionState::PresentingResult);
                self.emit(execution_id, action_id, ExecutionState::Completed);
                Ok(ExecutionResult {
                    execution_id,
                    action_id,
                    status,
                    headers,
                    content_type,
                    body: handled.body,
                    raw_body: handled.raw_body,
                })
            }
            Err(EngineError::Cancelled) => {
                self.emit(execution_id, action_id, ExecutionState::Cancelled);
                Err(EngineError::Cancelled)
            }
            Err(error) => {
                self.emit(execution_id, action_id, ExecutionState::Failed);
                Err(error)
            }
        }
    }

    async fn execute_http(
        &self,
        action: &ActionDefinition,
        input: ExecutionInput,
        execution_id: Uuid,
    ) -> Result<(u16, BTreeMap<String, String>, String, Vec<u8>), EngineError> {
        if action.execution.kind != "http_request" {
            return Err(EngineError::UnsupportedExecution(
                action.execution.kind.clone(),
            ));
        }

        let config: request::HttpRequestConfig =
            serde_json::from_value(action.execution.config.clone())?;
        let limit = config
            .max_response_bytes
            .unwrap_or(self.max_response_bytes)
            .min(self.max_response_bytes);
        let request = request::build(&self.client, config, &input, execution_id).await?;
        let mut response = request.send().await?;
        let status = response.status().as_u16();
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        let headers = response
            .headers()
            .iter()
            .filter_map(|(name, value)| {
                value
                    .to_str()
                    .ok()
                    .map(|value| (name.as_str().to_owned(), value.to_owned()))
            })
            .collect();
        let mut bytes =
            Vec::with_capacity(response.content_length().unwrap_or(0).min(limit as u64) as usize);

        while let Some(chunk) = response.chunk().await? {
            if bytes.len().saturating_add(chunk.len()) > limit {
                return Err(EngineError::ResponseTooLarge { limit });
            }
            bytes.extend_from_slice(&chunk);
        }

        Ok((status, headers, content_type, bytes))
    }

    fn emit(&self, execution_id: Uuid, action_id: Uuid, state: ExecutionState) {
        let _ = self.events.send(ExecutionEvent {
            execution_id,
            action_id,
            state,
        });
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionEvent {
    pub execution_id: Uuid,
    pub action_id: Uuid,
    pub state: ExecutionState,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ExecutionResult {
    pub execution_id: Uuid,
    pub action_id: Uuid,
    pub status: u16,
    pub headers: BTreeMap<String, String>,
    pub content_type: String,
    pub body: ResponseBody,
    /// Full JSON body when the action configured a response pointer filter.
    pub raw_body: Option<ResponseBody>,
}

#[derive(Debug, Error)]
pub enum EngineError {
    #[error(transparent)]
    Http(#[from] reqwest::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Validation(#[from] thandy_action_core::ValidationError),
    #[error(transparent)]
    Request(#[from] request::RequestError),
    #[error(transparent)]
    Response(#[from] response::ResponseError),
    #[error(transparent)]
    Preprocess(#[from] PreprocessError),
    #[error("execution was cancelled")]
    Cancelled,
    #[error("execution concurrency controller was closed")]
    ConcurrencyClosed,
    #[error("unsupported execution provider '{0}'")]
    UnsupportedExecution(String),
    #[error("HTTP response exceeded the configured {limit} byte limit")]
    ResponseTooLarge { limit: usize },
}

/// Values provided by input providers to the shared request builder.
#[derive(Debug, Clone, Default)]
pub struct ExecutionInput {
    pub values: BTreeMap<String, Value>,
    pub files: BTreeMap<String, std::path::PathBuf>,
}

impl ExecutionInput {
    pub fn with_text(mut self, text: impl Into<String>) -> Self {
        self.values
            .insert("input.text".to_owned(), Value::String(text.into()));
        self
    }

    pub fn with_file(
        mut self,
        name: impl Into<String>,
        path: impl Into<std::path::PathBuf>,
    ) -> Self {
        let name = name.into();
        let path = path.into();
        self.values.insert(
            name.clone(),
            Value::String(path.to_string_lossy().into_owned()),
        );
        self.files.insert(name, path);
        self
    }
}

#[cfg(test)]
mod tests {
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };
    use tokio_util::sync::CancellationToken;

    use super::*;
    use thandy_action_core::{ActionDefinition, ProviderConfig};

    #[tokio::test]
    async fn executes_request_and_decodes_json_from_local_server() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test listener");
        let address = listener.local_addr().expect("get local address");
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept request");
            let mut header_bytes = Vec::new();
            let mut byte = [0_u8; 1];
            while !header_bytes.ends_with(b"\r\n\r\n") {
                stream.read_exact(&mut byte).await.expect("read request");
                header_bytes.push(byte[0]);
            }
            let headers = String::from_utf8(header_bytes).expect("decode request headers");
            let content_length = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())
                        .flatten()
                })
                .expect("request body content length");
            let mut body = vec![0; content_length];
            stream
                .read_exact(&mut body)
                .await
                .expect("read request body");
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 15\r\nConnection: close\r\n\r\n{\"result\":\"ok\"}",
                )
                .await
                .expect("write response");
            serde_json::from_slice::<Value>(&body).expect("decode request JSON")
        });

        let mut action = ActionDefinition::new("Local test");
        action.execution.config = serde_json::json!({
            "method": "POST",
            "url": format!("http://{address}/test"),
            "timeout_ms": 2000,
            "body": {
                "type": "json",
                "value": {
                    "text": "{{input.text}}",
                    "execution_id": "{{execution.id}}"
                }
            }
        });
        action.response = ProviderConfig {
            kind: "auto".to_owned(),
            config: serde_json::json!({"json_pointer": "/result"}),
        };

        let engine = ActionEngine::new(2, 1024).expect("create engine");
        let result = engine
            .execute(
                &action,
                ExecutionInput::default().with_text("quoted \"text\""),
                CancellationToken::new(),
            )
            .await
            .expect("execute local request");

        assert_eq!(result.status, 200);
        assert_eq!(result.body, ResponseBody::Json(serde_json::json!("ok")));
        let request_body = server.await.expect("join test server");
        assert_eq!(request_body["text"], "quoted \"text\"");
        assert!(request_body["execution_id"].as_str().is_some());
    }

    #[test]
    fn template_resolution_rejects_missing_values() {
        let input = ExecutionInput::default().with_text("hello");
        assert_eq!(
            request::resolve_template("Say {{input.text}}", &input).expect("resolve template"),
            "Say hello"
        );
        assert!(request::resolve_template("{{missing.value}}", &input).is_err());
    }

    #[test]
    fn template_resolution_expands_dynamic_values() {
        let input = ExecutionInput::default();
        let timestamp = request::resolve_template("{{timestamp}}", &input).expect("timestamp");
        assert!(timestamp.parse::<i64>().is_ok());
        let iso = request::resolve_template("{{timestamp.iso}}", &input).expect("iso timestamp");
        assert!(chrono::DateTime::parse_from_rfc3339(&iso).is_ok());
        let uuid = request::resolve_template("{{uuid}}", &input).expect("uuid");
        assert!(Uuid::parse_str(&uuid).is_ok());
        assert_eq!(
            request::resolve_template("{{os}}/{{arch}}", &input).expect("platform"),
            format!("{}/{}", std::env::consts::OS, std::env::consts::ARCH)
        );
        let name = "THANDY_DYNAMIC_TEST_VALUE";
        // SAFETY: this test is the only user of this uniquely named variable.
        unsafe { std::env::set_var(name, "present") };
        assert_eq!(
            request::resolve_template("{{env.THANDY_DYNAMIC_TEST_VALUE}}", &input)
                .expect("environment"),
            "present"
        );
        assert!(request::resolve_template("{{env.THANDY_MISSING_TEST_VALUE}}", &input).is_err());
    }

    #[test]
    fn preprocessing_is_applied_before_http_execution() {
        use thandy_action_core::ProviderConfig;

        let mut action = ActionDefinition::new("Preprocessed");
        action.execution.config = serde_json::json!({
            "method": "POST",
            "url": "http://127.0.0.1:9/never",
            "body": {"type": "json", "value": {"text": "{{input.text}}"}}
        });
        action.preprocessing = vec![
            ProviderConfig::new("trim"),
            ProviderConfig::new("uppercase"),
        ];
        let mut input = ExecutionInput::default().with_text("  hello  ");
        preprocess::apply(&action.preprocessing, &mut input).expect("preprocess");
        assert_eq!(input.values["input.text"], "HELLO");
    }
}
