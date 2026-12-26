use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use axum::{
    body::Bytes,
    extract::State,
    http::{header::CONTENT_TYPE, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Router,
};
use hmac::{Hmac, Mac};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use time::{macros::format_description, OffsetDateTime};
use tokio::{io::AsyncWriteExt, sync::mpsc};

const SERVICE: &str = "bedrock";

#[derive(Deserialize)]
struct KeyConfig {
    token_hash: String,
    key_alias: String,
    user_id: String,
    team_id: String,
    max_budget: f64,
    models: Vec<String>,
    blocked: bool,
}

#[derive(Deserialize)]
struct ModelConfig {
    model_name: String,
    bedrock_model_id: String,
    input_cost_per_token: f64,
    output_cost_per_token: f64,
    cache_read_input_token_cost: f64,
    cache_creation_input_token_cost: f64,
}

#[derive(Deserialize)]
struct Config {
    keys: Vec<KeyConfig>,
    models: Vec<ModelConfig>,
}

struct Settings {
    upstream: String,
    host: String,
    region: String,
    access_key: String,
    secret_key: String,
}

struct Rejection {
    status: u16,
    kind: &'static str,
    message: String,
}

#[derive(Default, Clone, Copy)]
struct Usage {
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write: u64,
}

struct App {
    config: Config,
    settings: Settings,
    spend: Mutex<HashMap<String, f64>>,
    logs: mpsc::UnboundedSender<String>,
    client: reqwest::Client,
}

fn reject(status: u16, kind: &'static str, message: impl Into<String>) -> Rejection {
    Rejection {
        status,
        kind,
        message: message.into(),
    }
}

fn json_response(status: u16, body: String) -> Response {
    (
        StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY),
        [(CONTENT_TYPE, "application/json")],
        body,
    )
        .into_response()
}

impl IntoResponse for Rejection {
    fn into_response(self) -> Response {
        let body = json!({"type": "error", "error": {"type": self.kind, "message": self.message}});
        json_response(self.status, body.to_string())
    }
}

fn sha256_hex(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

fn bearer_token(headers: &HeaderMap) -> Result<&str, Rejection> {
    if let Some(key) = headers.get("x-api-key").and_then(|v| v.to_str().ok()) {
        return Ok(key);
    }
    headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .ok_or_else(|| reject(401, "authentication_error", "missing api key"))
}

fn authorize(key: &KeyConfig, spend: f64, model: &str) -> Result<(), Rejection> {
    if key.blocked {
        return Err(reject(403, "permission_error", "key is blocked"));
    }
    if key.max_budget > 0.0 && spend >= key.max_budget {
        return Err(reject(
            400,
            "budget_exceeded",
            format!(
                "budget exceeded: spend {spend} >= max budget {}",
                key.max_budget
            ),
        ));
    }
    if !key.models.is_empty() && !key.models.iter().any(|m| m == model) {
        return Err(reject(
            403,
            "permission_error",
            format!("key not allowed to access model {model}"),
        ));
    }
    Ok(())
}

fn str_field<'a>(v: &'a Value, name: &str) -> Option<&'a str> {
    v.get(name).and_then(Value::as_str)
}

fn cache_point() -> Value {
    json!({"cachePoint": {"type": "default"}})
}

fn push_content_block(out: &mut Vec<Value>, block: &Value) -> Result<(), Rejection> {
    let converted = match str_field(block, "type").unwrap_or("") {
        "text" => json!({"text": str_field(block, "text").unwrap_or("")}),
        "image" => {
            let source = block
                .get("source")
                .ok_or_else(|| reject(400, "invalid_request_error", "image block needs source"))?;
            let media = str_field(source, "media_type").unwrap_or("image/png");
            let format = media.strip_prefix("image/").unwrap_or(media);
            json!({"image": {"format": format, "source": {"bytes": str_field(source, "data").unwrap_or("")}}})
        }
        "tool_use" => json!({"toolUse": {
            "toolUseId": str_field(block, "id").unwrap_or(""),
            "name": str_field(block, "name").unwrap_or(""),
            "input": block.get("input").cloned().unwrap_or_else(|| json!({})),
        }}),
        "tool_result" => {
            let content = match block.get("content") {
                Some(Value::String(text)) => vec![json!({"text": text})],
                Some(Value::Array(parts)) => parts
                    .iter()
                    .map(|p| json!({"text": str_field(p, "text").unwrap_or("")}))
                    .collect(),
                _ => Vec::new(),
            };
            let mut result = Map::new();
            result.insert(
                "toolUseId".into(),
                json!(str_field(block, "tool_use_id").unwrap_or("")),
            );
            result.insert("content".into(), Value::Array(content));
            if block
                .get("is_error")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                result.insert("status".into(), json!("error"));
            }
            json!({"toolResult": result})
        }
        other => {
            return Err(reject(
                400,
                "invalid_request_error",
                format!("unsupported content block type {other}"),
            ))
        }
    };
    out.push(converted);
    if block.get("cache_control").is_some() {
        out.push(cache_point());
    }
    Ok(())
}

fn convert_content(content: &Value) -> Result<Vec<Value>, Rejection> {
    let mut out = Vec::new();
    match content {
        Value::String(text) => out.push(json!({"text": text})),
        Value::Array(blocks) => {
            for block in blocks {
                push_content_block(&mut out, block)?;
            }
        }
        _ => {}
    }
    Ok(out)
}

fn to_converse(body: &Value) -> Result<String, Rejection> {
    let messages = body
        .get("messages")
        .and_then(Value::as_array)
        .ok_or_else(|| reject(400, "invalid_request_error", "messages is required"))?;
    let max_tokens = body
        .get("max_tokens")
        .ok_or_else(|| reject(400, "invalid_request_error", "max_tokens is required"))?;
    let mut out = Map::new();
    let mut converted = Vec::with_capacity(messages.len());
    for message in messages {
        let content = message
            .get("content")
            .ok_or_else(|| reject(400, "invalid_request_error", "message content is required"))?;
        converted.push(json!({
            "role": str_field(message, "role").unwrap_or("user"),
            "content": convert_content(content)?,
        }));
    }
    out.insert("messages".into(), Value::Array(converted));
    if let Some(system) = body.get("system") {
        out.insert("system".into(), Value::Array(convert_content(system)?));
    }
    let mut inference = Map::new();
    inference.insert("maxTokens".into(), json!(max_tokens.as_u64().unwrap_or(0)));
    if let Some(t) = body.get("temperature") {
        inference.insert("temperature".into(), json!(t.as_f64().unwrap_or(0.0)));
    }
    if let Some(p) = body.get("top_p") {
        inference.insert("topP".into(), json!(p.as_f64().unwrap_or(0.0)));
    }
    if let Some(stops) = body.get("stop_sequences") {
        inference.insert("stopSequences".into(), stops.clone());
    }
    out.insert("inferenceConfig".into(), Value::Object(inference));
    if let Some(tools) = body.get("tools").and_then(Value::as_array) {
        let mut list = Vec::with_capacity(tools.len());
        for tool in tools {
            let mut spec = Map::new();
            spec.insert("name".into(), json!(str_field(tool, "name").unwrap_or("")));
            if let Some(d) = str_field(tool, "description") {
                spec.insert("description".into(), json!(d));
            }
            spec.insert(
                "inputSchema".into(),
                json!({"json": tool.get("input_schema").cloned().unwrap_or_else(|| json!({}))}),
            );
            list.push(json!({"toolSpec": spec}));
            if tool.get("cache_control").is_some() {
                list.push(cache_point());
            }
        }
        let mut tool_config = Map::new();
        tool_config.insert("tools".into(), Value::Array(list));
        if let Some(choice) = body.get("tool_choice") {
            match str_field(choice, "type").unwrap_or("auto") {
                "none" => {}
                "tool" => {
                    tool_config.insert(
                        "toolChoice".into(),
                        json!({"tool": {"name": str_field(choice, "name").unwrap_or("")}}),
                    );
                }
                "any" => {
                    tool_config.insert("toolChoice".into(), json!({"any": {}}));
                }
                _ => {
                    tool_config.insert("toolChoice".into(), json!({"auto": {}}));
                }
            }
        }
        out.insert("toolConfig".into(), Value::Object(tool_config));
    }
    if let Some(k) = body.get("top_k") {
        out.insert(
            "additionalModelRequestFields".into(),
            json!({"top_k": k.as_u64().unwrap_or(0)}),
        );
    }
    Ok(Value::Object(out).to_string())
}

fn stop_reason(reason: &str) -> &'static str {
    match reason {
        "max_tokens" => "max_tokens",
        "stop_sequence" => "stop_sequence",
        "tool_use" => "tool_use",
        "content_filtered" | "guardrail_intervened" => "refusal",
        _ => "end_turn",
    }
}

fn read_usage(response: &Value) -> Usage {
    let Some(usage) = response.get("usage") else {
        return Usage::default();
    };
    let field = |name: &str| usage.get(name).and_then(Value::as_u64).unwrap_or(0);
    Usage {
        input: field("inputTokens"),
        output: field("outputTokens"),
        cache_read: field("cacheReadInputTokens"),
        cache_write: field("cacheWriteInputTokens"),
    }
}

fn from_converse(response: &Value, model: &str, id: &str, usage: Usage) -> String {
    let mut content = Vec::new();
    let blocks = response
        .pointer("/output/message/content")
        .and_then(Value::as_array);
    for block in blocks.into_iter().flatten() {
        if let Some(text) = str_field(block, "text") {
            content.push(json!({"type": "text", "text": text}));
        } else if let Some(tool) = block.get("toolUse") {
            content.push(json!({
                "type": "tool_use",
                "id": str_field(tool, "toolUseId").unwrap_or(""),
                "name": str_field(tool, "name").unwrap_or(""),
                "input": tool.get("input").cloned().unwrap_or_else(|| json!({})),
            }));
        }
    }
    json!({
        "id": id,
        "type": "message",
        "role": "assistant",
        "model": model,
        "content": content,
        "stop_reason": stop_reason(str_field(response, "stopReason").unwrap_or("end_turn")),
        "stop_sequence": null,
        "usage": {
            "input_tokens": usage.input,
            "output_tokens": usage.output,
            "cache_read_input_tokens": usage.cache_read,
            "cache_creation_input_tokens": usage.cache_write,
        },
    })
    .to_string()
}

fn cost_of(model: &ModelConfig, usage: Usage) -> f64 {
    usage.input as f64 * model.input_cost_per_token
        + usage.output as f64 * model.output_cost_per_token
        + usage.cache_read as f64 * model.cache_read_input_token_cost
        + usage.cache_write as f64 * model.cache_creation_input_token_cost
}

fn hmac(key: &[u8], data: &str) -> Vec<u8> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("hmac accepts any key length");
    mac.update(data.as_bytes());
    mac.finalize().into_bytes().to_vec()
}

fn sigv4(settings: &Settings, path: &str, payload: &str, amz_date: &str) -> (String, String) {
    let date = &amz_date[..8];
    let payload_hash = sha256_hex(payload.as_bytes());
    let host = &settings.host;
    let canonical = format!(
        "POST\n{path}\n\ncontent-type:application/json\nhost:{host}\nx-amz-content-sha256:{payload_hash}\nx-amz-date:{amz_date}\n\ncontent-type;host;x-amz-content-sha256;x-amz-date\n{payload_hash}"
    );
    let scope = format!("{date}/{}/{SERVICE}/aws4_request", settings.region);
    let to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
        sha256_hex(canonical.as_bytes())
    );
    let k_date = hmac(format!("AWS4{}", settings.secret_key).as_bytes(), date);
    let k_region = hmac(&k_date, &settings.region);
    let k_service = hmac(&k_region, SERVICE);
    let k_signing = hmac(&k_service, "aws4_request");
    let signature = hex::encode(hmac(&k_signing, &to_sign));
    (
        format!(
            "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders=content-type;host;x-amz-content-sha256;x-amz-date, Signature={signature}",
            settings.access_key
        ),
        payload_hash,
    )
}

fn encode_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn wall_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

#[allow(clippy::too_many_arguments)]
fn log_line(
    key: &KeyConfig,
    model: &ModelConfig,
    request_id: &str,
    usage: Usage,
    cost: f64,
    start: f64,
    end: f64,
    status: &str,
) -> String {
    let prompt = usage.input + usage.cache_read + usage.cache_write;
    let mut line = json!({
        "id": request_id,
        "call_type": "anthropic_messages",
        "status": status,
        "model": model.model_name,
        "custom_llm_provider": "bedrock",
        "api_base_model": model.bedrock_model_id,
        "startTime": start,
        "endTime": end,
        "prompt_tokens": prompt,
        "completion_tokens": usage.output,
        "total_tokens": prompt + usage.output,
        "cache_read_input_tokens": usage.cache_read,
        "cache_creation_input_tokens": usage.cache_write,
        "response_cost": cost,
        "metadata": {
            "user_api_key_hash": key.token_hash,
            "user_api_key_alias": key.key_alias,
            "user_api_key_user_id": key.user_id,
            "user_api_key_team_id": key.team_id,
        },
    })
    .to_string();
    line.push('\n');
    line
}

async fn serve_messages(app: &App, headers: &HeaderMap, raw: &[u8]) -> Result<Response, Rejection> {
    let start = wall_seconds();
    let hash = sha256_hex(bearer_token(headers)?.as_bytes());
    let key = app
        .config
        .keys
        .iter()
        .find(|k| k.token_hash == hash)
        .ok_or_else(|| reject(401, "authentication_error", "invalid api key"))?;
    let body: Value = serde_json::from_slice(raw)
        .map_err(|_| reject(400, "invalid_request_error", "body is not valid JSON"))?;
    let model_name = str_field(&body, "model")
        .ok_or_else(|| reject(400, "invalid_request_error", "model is required"))?;
    let spent = app
        .spend
        .lock()
        .expect("spend lock")
        .get(&hash)
        .copied()
        .unwrap_or(0.0);
    authorize(key, spent, model_name)?;
    let model = app
        .config
        .models
        .iter()
        .find(|m| m.model_name == model_name)
        .ok_or_else(|| {
            reject(
                404,
                "not_found_error",
                format!("unknown model {model_name}"),
            )
        })?;
    if body.get("stream").and_then(Value::as_bool).unwrap_or(false) {
        return Err(reject(
            400,
            "invalid_request_error",
            "stream=true is not implemented in this POC",
        ));
    }
    let payload = to_converse(&body)?;
    let segment = encode_segment(&model.bedrock_model_id);
    let amz_date = OffsetDateTime::now_utc()
        .format(format_description!(
            "[year][month][day]T[hour][minute][second]Z"
        ))
        .expect("static format");
    let signed_path = format!("/model/{}/converse", encode_segment(&segment));
    let (authorization, payload_hash) = sigv4(&app.settings, &signed_path, &payload, &amz_date);
    let answer = app
        .client
        .post(format!(
            "{}/model/{segment}/converse",
            app.settings.upstream
        ))
        .header("content-type", "application/json")
        .header("authorization", authorization)
        .header("x-amz-date", amz_date)
        .header("x-amz-content-sha256", payload_hash)
        .body(payload)
        .send()
        .await
        .map_err(|_| reject(502, "api_error", "upstream request failed"))?;
    let status = answer.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(reject(
            status,
            "api_error",
            format!("bedrock returned {status}"),
        ));
    }
    let bytes = answer
        .bytes()
        .await
        .map_err(|_| reject(502, "api_error", "upstream request failed"))?;
    let parsed: Value = serde_json::from_slice(&bytes)
        .map_err(|_| reject(502, "api_error", "bedrock returned invalid JSON"))?;
    let usage = read_usage(&parsed);
    let request_id = format!("msg_{}", hex::encode(rand::random::<[u8; 12]>()));
    let out = from_converse(&parsed, model_name, &request_id, usage);
    let cost = cost_of(model, usage);
    *app.spend
        .lock()
        .expect("spend lock")
        .entry(hash)
        .or_insert(0.0) += cost;
    let _ = app.logs.send(log_line(
        key,
        model,
        &request_id,
        usage,
        cost,
        start,
        wall_seconds(),
        "success",
    ));
    let mut response = json_response(200, out);
    let h = response.headers_mut();
    h.insert(
        "x-litellm-response-cost",
        cost.to_string().parse().expect("ascii"),
    );
    h.insert(
        "x-litellm-key-spend",
        (spent + cost).to_string().parse().expect("ascii"),
    );
    Ok(response)
}

async fn messages(State(app): State<Arc<App>>, headers: HeaderMap, raw: Bytes) -> Response {
    match serve_messages(&app, &headers, &raw).await {
        Ok(response) => response,
        Err(rejection) => rejection.into_response(),
    }
}

async fn write_logs(mut logs: mpsc::UnboundedReceiver<String>, path: String) {
    let Ok(mut file) = tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .await
    else {
        return;
    };
    let mut pending = Vec::new();
    while logs.recv_many(&mut pending, 1024).await > 0 {
        let batch = pending.concat();
        pending.clear();
        let _ = file.write_all(batch.as_bytes()).await;
    }
}

fn env_or(name: &str, fallback: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| fallback.to_string())
}

fn main() {
    let workers: usize = env_or("WORKERS", "0").parse().expect("WORKERS");
    let mut runtime = tokio::runtime::Builder::new_multi_thread();
    runtime.enable_all();
    if workers > 0 {
        runtime.worker_threads(workers);
    }
    runtime.build().expect("runtime").block_on(run());
}

async fn run() {
    let config: Config = serde_json::from_str(
        &std::fs::read_to_string(env_or("GATEWAY_CONFIG", "config.json")).expect("read config"),
    )
    .expect("parse config");
    let upstream = env_or("BEDROCK_BASE_URL", "http://127.0.0.1:9000");
    let host = upstream
        .split("://")
        .nth(1)
        .unwrap_or(&upstream)
        .trim_end_matches('/')
        .to_string();
    let settings = Settings {
        upstream: upstream.trim_end_matches('/').to_string(),
        host,
        region: env_or("AWS_REGION", "us-east-1"),
        access_key: env_or("AWS_ACCESS_KEY_ID", ""),
        secret_key: env_or("AWS_SECRET_ACCESS_KEY", ""),
    };
    let (logs, receiver) = mpsc::unbounded_channel();
    tokio::spawn(write_logs(receiver, env_or("LOG_FILE", "requests.jsonl")));
    let app = Arc::new(App {
        config,
        settings,
        spend: Mutex::new(HashMap::new()),
        logs,
        client: reqwest::Client::builder()
            .pool_max_idle_per_host(1024)
            .build()
            .expect("client"),
    });
    let router = Router::new()
        .route("/v1/messages", post(messages))
        .route("/healthz", get(|| async { "ok" }))
        .with_state(app);
    let port = env_or("PORT", "8080");
    let listener = tokio::net::TcpListener::bind(format!("127.0.0.1:{port}"))
        .await
        .expect("bind");
    eprintln!("gateway: listening on 127.0.0.1:{port}");
    axum::serve(listener, router).await.expect("serve");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(max_budget: f64, models: &[&str], blocked: bool) -> KeyConfig {
        KeyConfig {
            token_hash: "h".into(),
            key_alias: "a".into(),
            user_id: "u".into(),
            team_id: "t".into(),
            max_budget,
            models: models.iter().map(|m| m.to_string()).collect(),
            blocked,
        }
    }

    #[test]
    fn to_converse_maps_system_sampling_tools_and_cache_points() {
        let body = json!({"model": "m", "max_tokens": 64, "temperature": 0.5, "top_k": 5,
            "system": [{"type": "text", "text": "sys", "cache_control": {"type": "ephemeral"}}],
            "tools": [{"name": "t", "input_schema": {"type": "object"}}],
            "tool_choice": {"type": "any"},
            "messages": [
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": [{"type": "tool_use", "id": "a", "name": "t", "input": {"x": 1}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "a", "content": "done", "is_error": true}]}]});
        let out: Value =
            serde_json::from_str(&to_converse(&body).ok().expect("converts")).expect("json");
        let expected = json!({
            "messages": [
                {"role": "user", "content": [{"text": "hi"}]},
                {"role": "assistant", "content": [{"toolUse": {"toolUseId": "a", "name": "t", "input": {"x": 1}}}]},
                {"role": "user", "content": [{"toolResult": {"toolUseId": "a", "content": [{"text": "done"}], "status": "error"}}]}],
            "system": [{"text": "sys"}, {"cachePoint": {"type": "default"}}],
            "inferenceConfig": {"maxTokens": 64, "temperature": 0.5},
            "toolConfig": {"tools": [{"toolSpec": {"name": "t", "inputSchema": {"json": {"type": "object"}}}}], "toolChoice": {"any": {}}},
            "additionalModelRequestFields": {"top_k": 5}});
        assert_eq!(out, expected);
        assert!(to_converse(&json!({"messages": []})).is_err());
    }

    #[test]
    fn from_converse_maps_tool_use_stop_reason_and_usage() {
        let reply = json!({"output": {"message": {"content": [{"text": "ok"}, {"toolUse": {"toolUseId": "a", "name": "t", "input": {"x": 1}}}]}},
            "stopReason": "tool_use",
            "usage": {"inputTokens": 10, "outputTokens": 2, "cacheReadInputTokens": 7, "cacheWriteInputTokens": 3}});
        let out: Value =
            serde_json::from_str(&from_converse(&reply, "m", "msg_1", read_usage(&reply)))
                .expect("json");
        let expected = json!({"id": "msg_1", "type": "message", "role": "assistant", "model": "m",
            "content": [{"type": "text", "text": "ok"}, {"type": "tool_use", "id": "a", "name": "t", "input": {"x": 1}}],
            "stop_reason": "tool_use", "stop_sequence": null,
            "usage": {"input_tokens": 10, "output_tokens": 2, "cache_read_input_tokens": 7, "cache_creation_input_tokens": 3}});
        assert_eq!(out, expected);
    }

    #[test]
    fn cost_of_prices_each_token_class_at_its_own_rate() {
        let model = ModelConfig {
            model_name: "m".into(),
            bedrock_model_id: "b".into(),
            input_cost_per_token: 3e-6,
            output_cost_per_token: 15e-6,
            cache_read_input_token_cost: 3e-7,
            cache_creation_input_token_cost: 3.75e-6,
        };
        let cost = cost_of(
            &model,
            Usage {
                input: 1000,
                output: 100,
                cache_read: 2000,
                cache_write: 400,
            },
        );
        assert!(
            (cost - (1000.0 * 3e-6 + 100.0 * 15e-6 + 2000.0 * 3e-7 + 400.0 * 3.75e-6)).abs()
                < 1e-12
        );
    }

    #[test]
    fn authorize_enforces_blocked_keys_budgets_and_model_allowlists() {
        let limited = key(1.0, &["claude-sonnet"], false);
        assert!(authorize(&limited, 0.5, "claude-sonnet").is_ok());
        assert!(authorize(&limited, 1.0, "claude-sonnet").is_err());
        assert!(authorize(&limited, 0.0, "claude-haiku").is_err());
        assert!(authorize(&key(0.0, &[], true), 0.0, "claude-sonnet").is_err());
    }
}
