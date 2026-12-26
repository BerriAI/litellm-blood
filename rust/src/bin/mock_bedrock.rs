use std::{convert::Infallible, time::Duration};

use axum::{
    body::{Body, Bytes},
    http::header::CONTENT_TYPE,
    response::Response,
    routing::post,
    Router,
};
use tokio_stream::wrappers::ReceiverStream;

const BODY: &str = r#"{"output":{"message":{"role":"assistant","content":[{"text":"Hello from mock Bedrock."}]}},"stopReason":"end_turn","usage":{"inputTokens":120,"outputTokens":40,"totalTokens":160,"cacheReadInputTokens":0,"cacheWriteInputTokens":0},"metrics":{"latencyMs":1}}"#;

fn header(out: &mut Vec<u8>, name: &str, value: &str) {
    out.push(name.len() as u8);
    out.extend_from_slice(name.as_bytes());
    out.push(7);
    out.extend_from_slice(&(value.len() as u16).to_be_bytes());
    out.extend_from_slice(value.as_bytes());
}

fn frame(event_type: &str, payload: &str) -> Bytes {
    let mut headers = Vec::new();
    header(&mut headers, ":event-type", event_type);
    header(&mut headers, ":content-type", "application/json");
    header(&mut headers, ":message-type", "event");
    let total = 12 + headers.len() + payload.len() + 4;
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&(total as u32).to_be_bytes());
    out.extend_from_slice(&(headers.len() as u32).to_be_bytes());
    out.extend_from_slice(&crc32fast::hash(&out).to_be_bytes());
    out.extend_from_slice(&headers);
    out.extend_from_slice(payload.as_bytes());
    out.extend_from_slice(&crc32fast::hash(&out).to_be_bytes());
    out.into()
}

fn stream_frames(text_chunks: usize) -> Vec<Bytes> {
    let mut frames = vec![frame("messageStart", r#"{"role":"assistant"}"#)];
    for i in 0..text_chunks {
        frames.push(frame(
            "contentBlockDelta",
            &format!(r#"{{"contentBlockIndex":0,"delta":{{"text":"token {i} of the \"mock\" reply, "}}}}"#),
        ));
    }
    frames.push(frame("contentBlockStop", r#"{"contentBlockIndex":0}"#));
    frames.push(frame(
        "contentBlockStart",
        r#"{"contentBlockIndex":1,"start":{"toolUse":{"toolUseId":"tooluse_mock1","name":"get_weather"}}}"#,
    ));
    for part in [r#"{\"city\": "#, r#"\"Paris\"}"#] {
        frames.push(frame(
            "contentBlockDelta",
            &format!(r#"{{"contentBlockIndex":1,"delta":{{"toolUse":{{"input":"{part}"}}}}}}"#),
        ));
    }
    frames.push(frame("contentBlockStop", r#"{"contentBlockIndex":1}"#));
    frames.push(frame("messageStop", r#"{"stopReason":"tool_use"}"#));
    frames.push(frame(
        "metadata",
        &format!(
            r#"{{"usage":{{"inputTokens":120,"outputTokens":{},"totalTokens":{},"cacheReadInputTokens":30,"cacheWriteInputTokens":10}},"metrics":{{"latencyMs":1}}}}"#,
            text_chunks + 8,
            text_chunks + 128
        ),
    ));
    frames
}

fn env_u64(name: &str, fallback: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(fallback)
}

#[tokio::main]
async fn main() {
    let port = std::env::var("PORT").unwrap_or_else(|_| "9000".into());
    let delay = Duration::from_millis(env_u64("DELAY_MS", 0));
    let gap = Duration::from_millis(env_u64("CHUNK_GAP_MS", 0));
    let frames: &'static [Bytes] = stream_frames(env_u64("STREAM_CHUNKS", 40) as usize).leak();
    let app = Router::new()
        .route(
            "/model/:model/converse",
            post(move |_body: Bytes| async move {
                tokio::time::sleep(delay).await;
                ([(CONTENT_TYPE, "application/json")], BODY)
            }),
        )
        .route(
            "/model/:model/converse-stream",
            post(move |_body: Bytes| async move {
                tokio::time::sleep(delay).await;
                let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, Infallible>>(8);
                tokio::spawn(async move {
                    for (i, frame) in frames.iter().enumerate() {
                        if i > 0 && !gap.is_zero() {
                            tokio::time::sleep(gap).await;
                        }
                        if tx.send(Ok(frame.clone())).await.is_err() {
                            return;
                        }
                    }
                });
                Response::builder()
                    .header(CONTENT_TYPE, "application/vnd.amazon.eventstream")
                    .body(Body::from_stream(ReceiverStream::new(rx)))
                    .expect("static response")
            }),
        );
    let listener = tokio::net::TcpListener::bind(format!("127.0.0.1:{port}"))
        .await
        .expect("bind");
    axum::serve(listener, app)
        .tcp_nodelay(true)
        .await
        .expect("serve");
}
