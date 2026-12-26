use std::{convert::Infallible, time::Duration};

use axum::{
    body::{Body, Bytes},
    http::{header::CONTENT_TYPE, HeaderMap, Method, StatusCode},
    response::Response,
    routing::{any, post},
    Router,
};
use serde_json::{json, Value};
use tokio_stream::wrappers::ReceiverStream;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn env_u64(name: &str, fallback: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(fallback)
}

fn event(name: &str, data: Value) -> Bytes {
    Bytes::from(format!("event: {name}\ndata: {data}\n\n"))
}

fn anthropic_events(deltas: usize) -> Vec<Bytes> {
    let mut events = vec![
        event(
            "message_start",
            json!({"type": "message_start", "message": {"id": "msg_mock", "type": "message", "role": "assistant", "model": "mock", "content": [], "stop_reason": null, "usage": {"input_tokens": 120, "output_tokens": 1}}}),
        ),
        event(
            "content_block_start",
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        ),
    ];
    for i in 0..deltas {
        events.push(event(
            "content_block_delta",
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": format!(" token{i}")}}),
        ));
    }
    events.push(event(
        "content_block_stop",
        json!({"type": "content_block_stop", "index": 0}),
    ));
    events.push(event(
        "message_delta",
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": deltas}}),
    ));
    events.push(event("message_stop", json!({"type": "message_stop"})));
    events
}

fn openai_events(deltas: usize) -> Vec<Bytes> {
    let mut events = vec![event(
        "response.created",
        json!({"type": "response.created", "response": {"id": "resp_mock", "status": "in_progress"}}),
    )];
    for i in 0..deltas {
        events.push(event(
            "response.output_text.delta",
            json!({"type": "response.output_text.delta", "output_index": 0, "delta": format!(" token{i}")}),
        ));
    }
    events.push(event(
        "response.completed",
        json!({"type": "response.completed", "response": {"id": "resp_mock", "status": "completed", "usage": {"input_tokens": 120, "output_tokens": deltas}}}),
    ));
    events
}

fn echo(headers: &HeaderMap, body: &Bytes) -> Value {
    let mut seen = serde_json::Map::new();
    let mut names: Vec<&str> = headers.keys().map(|name| name.as_str()).collect();
    names.sort_unstable();
    for name in names {
        if matches!(name, "host" | "content-length" | "user-agent") {
            continue;
        }
        if let Some(value) = headers.get(name).and_then(|value| value.to_str().ok()) {
            seen.insert(name.to_owned(), Value::String(value.to_owned()));
        }
    }
    let parsed: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    json!({"headers": seen, "body": parsed})
}

fn reply(status: StatusCode, request_id: (&'static str, &'static str), body: Body, kind: &str) -> Response {
    let mut response = Response::new(body);
    *response.status_mut() = status;
    let headers = response.headers_mut();
    if let Ok(value) = kind.parse() {
        headers.insert(CONTENT_TYPE, value);
    }
    if let Ok(value) = request_id.1.parse() {
        headers.insert(request_id.0, value);
    }
    if let Ok(value) = "not-forwarded".parse() {
        headers.insert("x-upstream-private", value);
    }
    response
}

async fn llm(
    headers: HeaderMap,
    body: Bytes,
    events: &'static [Bytes],
    delay: Duration,
    gap: Duration,
    request_id: (&'static str, &'static str),
) -> Response {
    let seen = echo(&headers, &body);
    let model = seen["body"]["model"].as_str().unwrap_or_default();
    if model == "fail-529" {
        let error = json!({"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}});
        return reply(
            StatusCode::from_u16(529).unwrap_or(StatusCode::SERVICE_UNAVAILABLE),
            request_id,
            Body::from(error.to_string()),
            "application/json",
        );
    }
    tokio::time::sleep(delay).await;
    if seen["body"]["stream"].as_bool() != Some(true) {
        let mut answer = json!({"id": "msg_mock", "type": "message", "role": "assistant", "model": model, "content": [{"type": "text", "text": "hello from the mock"}], "stop_reason": "end_turn", "usage": {"input_tokens": 120, "output_tokens": 8}});
        if seen["body"]["echo"].as_bool() == Some(true) {
            answer["echo"] = seen;
        }
        return reply(
            StatusCode::OK,
            request_id,
            Body::from(answer.to_string()),
            "application/json",
        );
    }
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, Infallible>>(8);
    tokio::spawn(async move {
        for (i, frame) in events.iter().enumerate() {
            if i > 0 && !gap.is_zero() {
                tokio::time::sleep(gap).await;
            }
            if tx.send(Ok(frame.clone())).await.is_err() {
                return;
            }
        }
    });
    reply(
        StatusCode::OK,
        request_id,
        Body::from_stream(ReceiverStream::new(rx)),
        "text/event-stream; charset=utf-8",
    )
}

async fn mcp(method: Method, headers: HeaderMap, body: Bytes) -> Response {
    let mut seen = echo(&headers, &body);
    seen["method"] = Value::String(method.to_string());
    let mut response = reply(
        StatusCode::OK,
        ("mcp-session-id", "session-mock"),
        Body::from(json!({"jsonrpc": "2.0", "id": 1, "result": seen}).to_string()),
        "application/json",
    );
    if let Ok(value) = "2025-06-18".parse() {
        response.headers_mut().insert("mcp-protocol-version", value);
    }
    response
}

#[tokio::main]
async fn main() {
    let port = std::env::var("PORT").unwrap_or_else(|_| "9100".into());
    let delay = Duration::from_millis(env_u64("DELAY_MS", 0));
    let gap = Duration::from_millis(env_u64("CHUNK_GAP_MS", 0));
    let deltas = env_u64("STREAM_CHUNKS", 100) as usize;
    let anthropic: &'static [Bytes] = anthropic_events(deltas).leak();
    let openai: &'static [Bytes] = openai_events(deltas).leak();
    let app = Router::new()
        .route(
            "/v1/messages",
            post(move |headers: HeaderMap, body: Bytes| {
                llm(headers, body, anthropic, delay, gap, ("request-id", "req_mock_anthropic"))
            }),
        )
        .route(
            "/v1/responses",
            post(move |headers: HeaderMap, body: Bytes| {
                llm(headers, body, openai, delay, gap, ("x-request-id", "req_mock_openai"))
            }),
        )
        .route("/mcp", any(mcp))
        .route("/health", any(|| async { "ok" }));
    let listener = match tokio::net::TcpListener::bind(format!("127.0.0.1:{port}")).await {
        Ok(listener) => listener,
        Err(error) => {
            eprintln!("mock-provider: failed to start: {error}");
            std::process::exit(2);
        }
    };
    if let Err(error) = axum::serve(listener, app).tcp_nodelay(true).await {
        eprintln!("mock-provider: stopped: {error}");
    }
}
