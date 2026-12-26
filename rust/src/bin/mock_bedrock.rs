use std::time::Duration;

use axum::{http::header::CONTENT_TYPE, routing::post, Router};

const BODY: &str = r#"{"output":{"message":{"role":"assistant","content":[{"text":"Hello from mock Bedrock."}]}},"stopReason":"end_turn","usage":{"inputTokens":120,"outputTokens":40,"totalTokens":160,"cacheReadInputTokens":0,"cacheWriteInputTokens":0},"metrics":{"latencyMs":1}}"#;

#[tokio::main]
async fn main() {
    let port = std::env::var("PORT").unwrap_or_else(|_| "9000".into());
    let delay_ms: u64 = std::env::var("DELAY_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let app = Router::new().route(
        "/model/:model/converse",
        post(move |_body: axum::body::Bytes| async move {
            if delay_ms > 0 {
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            }
            ([(CONTENT_TYPE, "application/json")], BODY)
        }),
    );
    let listener = tokio::net::TcpListener::bind(format!("127.0.0.1:{port}"))
        .await
        .expect("bind");
    axum::serve(listener, app).await.expect("serve");
}
