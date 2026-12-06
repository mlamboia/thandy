use std::time::{Duration, Instant};

use serde_json::json;
use thandy_action_core::{ActionDefinition, ProviderConfig};
use thandy_action_engine::{ActionEngine, ExecutionInput};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};
use tokio_util::sync::CancellationToken;

/// Local loopback smoke test for the shared HTTP engine. It intentionally uses
/// a tiny hand-written server so the test has no network dependency and can be
/// run on every review cycle. The generous ceiling catches pathological
/// regressions without making slow CI machines flaky.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn executes_sequential_loopback_requests_within_budget() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind server");
    let address = listener.local_addr().expect("server address");
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buffer = [0_u8; 4096];
                let _ = socket.read(&mut buffer).await;
                let body = br#"{"ok":true,"items":[1,2,3]}"#;
                let headers = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(headers.as_bytes()).await;
                let _ = socket.write_all(body).await;
            });
        }
    });

    let engine = ActionEngine::new(4, 1024 * 1024).expect("engine");
    let mut action = ActionDefinition::new("Loopback performance");
    action.execution = ProviderConfig {
        kind: "http_request".to_owned(),
        config: json!({
            "method": "GET",
            "url": format!("http://{address}/health"),
            "timeout_ms": 10_000,
            "max_response_bytes": 1024 * 1024,
            "follow_redirects": true
        }),
    };

    let started = Instant::now();
    for _ in 0..50 {
        let result = engine
            .execute(&action, ExecutionInput::default(), CancellationToken::new())
            .await
            .expect("request succeeds");
        assert_eq!(result.status, 200);
    }
    let elapsed = started.elapsed();
    server.abort();

    assert!(
        elapsed < Duration::from_secs(15),
        "50 loopback requests took {elapsed:?}, expected less than 15s"
    );
}
