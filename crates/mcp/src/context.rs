use std::sync::Arc;

use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::{
    protocol::notification,
    security::Scopes,
};

#[derive(Clone)]
pub struct ProgressSink {
    pub token: Value,
    pub sender: mpsc::UnboundedSender<Value>,
}

impl ProgressSink {
    pub fn report(&self, progress: f64, total: Option<f64>, message: Option<&str>) {
        let mut params = serde_json::Map::new();
        params.insert("progressToken".to_owned(), self.token.clone());
        params.insert("progress".to_owned(), json!(progress));
        if let Some(total) = total {
            params.insert("total".to_owned(), json!(total));
        }
        if let Some(message) = message {
            params.insert("message".to_owned(), json!(message));
        }
        let _ = self
            .sender
            .send(notification("notifications/progress", Value::Object(params)));
    }
}

#[derive(Clone)]
pub struct CallContext {
    pub session_id: String,
    pub scopes: Scopes,
    pub cancellation: CancellationToken,
    pub progress: Option<ProgressSink>,
    pub notifier: Option<Arc<dyn Fn(Value) + Send + Sync>>,
}

impl CallContext {
    pub fn new(session_id: impl Into<String>, scopes: Scopes) -> Self {
        Self {
            session_id: session_id.into(),
            scopes,
            cancellation: CancellationToken::new(),
            progress: None,
            notifier: None,
        }
    }

    pub fn report_progress(&self, progress: f64, total: Option<f64>, message: Option<&str>) {
        if let Some(sink) = &self.progress {
            sink.report(progress, total, message);
        }
    }

    pub fn notify(&self, message: Value) {
        if let Some(notifier) = &self.notifier {
            notifier(message);
        }
    }
}
