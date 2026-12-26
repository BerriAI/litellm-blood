use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard},
    time::{SystemTime, UNIX_EPOCH},
};

use axum::{
    body::{Body, Bytes},
    extract::{Path, Query, State},
    http::{
        header::{AUTHORIZATION, CONTENT_TYPE},
        HeaderMap, HeaderName, HeaderValue, Method, StatusCode,
    },
    response::{IntoResponse, Response},
    routing::{delete, get, post},
    Json, Router,
};
use base64::Engine;
use futures_util::FutureExt;
use serde::Deserialize;
use serde_json::{json, Value};

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[derive(Debug)]
enum GatewayError {
    InvalidConfig(String),
    InvalidJson(String),
    MissingModel,
    UnknownModel(String),
    MissingMcpServer,
    UnknownMcpServer(String),
    Unauthorized,
    Upstream(String),
}

impl GatewayError {
    fn status(&self) -> StatusCode {
        match self {
            Self::InvalidConfig(_) => StatusCode::INTERNAL_SERVER_ERROR,
            Self::InvalidJson(_) | Self::MissingModel | Self::MissingMcpServer => {
                StatusCode::BAD_REQUEST
            }
            Self::UnknownModel(_) | Self::UnknownMcpServer(_) => StatusCode::NOT_FOUND,
            Self::Unauthorized => StatusCode::UNAUTHORIZED,
            Self::Upstream(_) => StatusCode::BAD_GATEWAY,
        }
    }

    fn message(&self) -> String {
        match self {
            Self::InvalidConfig(detail) => format!("invalid config: {detail}"),
            Self::InvalidJson(detail) => format!("invalid request json: {detail}"),
            Self::MissingModel => "missing model".to_owned(),
            Self::UnknownModel(model) => format!("unknown model: {model}"),
            Self::MissingMcpServer => "mcp server selection is required".to_owned(),
            Self::UnknownMcpServer(server) => format!("unknown mcp server: {server}"),
            Self::Unauthorized => "unauthorized".to_owned(),
            Self::Upstream(detail) => format!("upstream request failed: {detail}"),
        }
    }
}

impl IntoResponse for GatewayError {
    fn into_response(self) -> Response {
        let body = Json(json!({"error": {"type": "gateway_error", "message": self.message()}}));
        (self.status(), body).into_response()
    }
}

#[derive(Debug, Clone, Deserialize)]
struct GatewayConfig {
    #[serde(default)]
    model_list: Vec<ModelEntry>,
    #[serde(default)]
    mcp_servers: serde_yaml::Mapping,
    #[serde(default)]
    general_settings: GeneralSettings,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct GeneralSettings {
    master_key: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct ModelEntry {
    model_name: String,
    litellm_params: LiteLlmParams,
}

#[derive(Debug, Clone, Deserialize)]
struct LiteLlmParams {
    model: String,
    api_key: Option<String>,
    api_base: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct McpServerEntry {
    url: String,
    #[serde(default = "default_transport")]
    transport: String,
    #[serde(default = "default_auth_type")]
    auth_type: String,
    #[serde(default, alias = "authentication_token")]
    auth_value: Option<String>,
    #[serde(default)]
    static_headers: serde_yaml::Mapping,
    #[serde(default)]
    extra_headers: Vec<String>,
}

fn default_transport() -> String {
    "http".to_owned()
}

fn default_auth_type() -> String {
    "none".to_owned()
}

fn expand_env_value(value: &str) -> Result<String, GatewayError> {
    let Some(name) = value.strip_prefix("os.environ/") else {
        return Ok(value.to_owned());
    };
    std::env::var(name).map_err(|_| {
        GatewayError::InvalidConfig(format!("environment variable {name} is required"))
    })
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Provider {
    Anthropic,
    OpenAi,
}

impl Provider {
    fn from_id(id: &str) -> Option<(Self, &'static str)> {
        match id {
            "anthropic" => Some((Self::Anthropic, "https://api.anthropic.com")),
            "openai" | "codex" => Some((Self::OpenAi, "https://api.openai.com")),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
struct Deployment {
    provider: Provider,
    provider_id: String,
    upstream_model: String,
    api_base: String,
    api_key: String,
}

struct ModelRouter {
    routes: HashMap<String, Deployment>,
    wildcard: Option<Deployment>,
}

impl ModelRouter {
    fn from_config(entries: &[ModelEntry]) -> Result<Self, GatewayError> {
        let mut routes = HashMap::with_capacity(entries.len());
        let mut wildcard = None;
        for entry in entries {
            if entry.model_name.trim().is_empty() {
                return Err(GatewayError::InvalidConfig(
                    "model_name cannot be empty".to_owned(),
                ));
            }
            let model = &entry.litellm_params.model;
            let Some((provider_id, upstream_model)) = model.split_once('/') else {
                return Err(GatewayError::InvalidConfig(format!(
                    "model must include provider prefix (e.g. anthropic/...), got {model}"
                )));
            };
            let api_key = entry.litellm_params.api_key.clone().unwrap_or_default();
            if api_key.is_empty() {
                return Err(GatewayError::InvalidConfig(format!(
                    "{} is missing litellm_params.api_key",
                    entry.model_name
                )));
            }
            if upstream_model.trim().is_empty() {
                return Err(GatewayError::InvalidConfig(format!(
                    "model missing name after provider prefix, got {model}"
                )));
            }
            let (provider, default_base) = Provider::from_id(provider_id).ok_or_else(|| {
                GatewayError::InvalidConfig(format!("unsupported provider: {provider_id}"))
            })?;
            let deployment = Deployment {
                provider,
                provider_id: provider_id.to_owned(),
                upstream_model: upstream_model.to_owned(),
                api_base: entry
                    .litellm_params
                    .api_base
                    .clone()
                    .unwrap_or_else(|| default_base.to_owned())
                    .trim_end_matches('/')
                    .to_owned(),
                api_key,
            };
            if entry.model_name.ends_with("/*") && upstream_model == "*" {
                if wildcard.is_some() {
                    return Err(GatewayError::InvalidConfig(
                        "only one wildcard model route is supported".to_owned(),
                    ));
                }
                wildcard = Some(deployment);
            } else {
                routes.insert(entry.model_name.clone(), deployment);
            }
        }
        Ok(Self { routes, wildcard })
    }

    fn resolve(&self, model: &str) -> Result<Deployment, GatewayError> {
        if let Some(deployment) = self.routes.get(model) {
            return Ok(deployment.clone());
        }
        let Some(wildcard) = &self.wildcard else {
            return Err(GatewayError::UnknownModel(model.to_owned()));
        };
        let mut deployment = wildcard.clone();
        deployment.upstream_model = model
            .strip_prefix(&format!("{}/", deployment.provider_id))
            .unwrap_or(model)
            .to_owned();
        Ok(deployment)
    }
}

struct McpServer {
    url: String,
    auth_header: Option<(HeaderName, HeaderValue)>,
    static_headers: Vec<(String, String)>,
    extra_headers: Vec<String>,
}

fn build_mcp_server(name: &str, entry: McpServerEntry) -> Result<McpServer, GatewayError> {
    if name.trim().is_empty() {
        return Err(GatewayError::InvalidConfig(
            "mcp server name cannot be empty".to_owned(),
        ));
    }
    let url = expand_env_value(&entry.url)?;
    if url.trim().is_empty() {
        return Err(GatewayError::InvalidConfig(format!(
            "{name} is missing mcp_servers.url"
        )));
    }
    if entry.transport != "http" {
        return Err(GatewayError::InvalidConfig(format!(
            "{name}: only 'http' transport is supported"
        )));
    }
    let auth_type = entry.auth_type.as_str();
    let value = match &entry.auth_value {
        Some(value) => expand_env_value(value)?,
        None => String::new(),
    };
    let header = match auth_type {
        "none" => None,
        "bearer_token" => Some(("authorization", format!("Bearer {value}"))),
        "api_key" => Some(("x-api-key", value.clone())),
        "basic" => Some((
            "authorization",
            format!(
                "Basic {}",
                base64::engine::general_purpose::STANDARD.encode(&value)
            ),
        )),
        "authorization" => Some(("authorization", value.clone())),
        "token" => Some(("authorization", format!("token {value}"))),
        "oauth2" | "oauth2_token_exchange" | "aws_sigv4" => {
            return Err(GatewayError::InvalidConfig(format!(
                "{name}: auth_type '{auth_type}' not yet supported"
            )))
        }
        other => {
            return Err(GatewayError::InvalidConfig(format!(
                "{name}: unknown auth_type '{other}'"
            )))
        }
    };
    if header.is_some() && value.is_empty() {
        return Err(GatewayError::InvalidConfig(format!(
            "{name}: auth_type '{auth_type}' requires auth_value"
        )));
    }
    let auth_header = match header {
        Some((header_name, header_value)) => Some((
            HeaderName::from_static(header_name),
            HeaderValue::from_str(&header_value).map_err(|error| {
                GatewayError::InvalidConfig(format!(
                    "{name}: invalid auth_value for header: {error}"
                ))
            })?,
        )),
        None => None,
    };
    let mut static_headers = Vec::with_capacity(entry.static_headers.len());
    for (key, value) in &entry.static_headers {
        let (Some(key), Some(value)) = (key.as_str(), value.as_str()) else {
            return Err(GatewayError::InvalidConfig(format!(
                "{name}: static_headers must map strings to strings"
            )));
        };
        static_headers.push((key.to_owned(), expand_env_value(value)?));
    }
    Ok(McpServer {
        url,
        auth_header,
        static_headers,
        extra_headers: entry
            .extra_headers
            .iter()
            .map(|header| header.to_ascii_lowercase())
            .collect(),
    })
}

struct ApiKeyRecord {
    id: String,
    label: Option<String>,
    created_at: u64,
    last_used_at: Option<u64>,
    key: String,
}

impl ApiKeyRecord {
    fn metadata(&self) -> Value {
        json!({"id": self.id, "label": self.label, "created_at": self.created_at, "last_used_at": self.last_used_at})
    }
}

fn unix_timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or_default()
}

struct AppState {
    master_key: Option<String>,
    model_names: Vec<String>,
    provider_ids: Vec<String>,
    router: ModelRouter,
    mcp_names: Vec<String>,
    mcp_servers: HashMap<String, McpServer>,
    api_keys: Mutex<Vec<ApiKeyRecord>>,
    http: reqwest::Client,
}

impl AppState {
    fn keys(&self) -> MutexGuard<'_, Vec<ApiKeyRecord>> {
        self.api_keys
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

fn load_state(raw: &str) -> Result<AppState, GatewayError> {
    let mut config: GatewayConfig = serde_yaml::from_str(raw)
        .map_err(|error| GatewayError::InvalidConfig(format!("config parse failed: {error}")))?;
    if config.model_list.is_empty() && config.mcp_servers.is_empty() {
        return Err(GatewayError::InvalidConfig(
            "model_list or mcp_servers must contain at least one entry".to_owned(),
        ));
    }
    let master_key = match &config.general_settings.master_key {
        Some(value) => Some(expand_env_value(value)?),
        None => None,
    };
    for entry in &mut config.model_list {
        if let Some(api_key) = &entry.litellm_params.api_key {
            entry.litellm_params.api_key = Some(expand_env_value(api_key)?);
        }
        if let Some(api_base) = &entry.litellm_params.api_base {
            entry.litellm_params.api_base = Some(expand_env_value(api_base)?);
        }
    }
    let router = ModelRouter::from_config(&config.model_list)?;
    let mut mcp_names = Vec::new();
    let mut mcp_servers = HashMap::new();
    for (name, entry) in config.mcp_servers {
        let name = name.as_str().unwrap_or_default().to_owned();
        let entry: McpServerEntry = serde_yaml::from_value(entry).map_err(|error| {
            GatewayError::InvalidConfig(format!("config parse failed: {error}"))
        })?;
        mcp_servers.insert(name.clone(), build_mcp_server(&name, entry)?);
        mcp_names.push(name);
    }
    let http = reqwest::Client::builder()
        .pool_max_idle_per_host(usize::MAX)
        .tcp_nodelay(true)
        .build()
        .map_err(|error| GatewayError::InvalidConfig(format!("http client init failed: {error}")))?;
    Ok(AppState {
        master_key,
        model_names: config
            .model_list
            .iter()
            .map(|entry| entry.model_name.clone())
            .collect(),
        provider_ids: config
            .model_list
            .iter()
            .filter_map(|entry| entry.litellm_params.model.split_once('/'))
            .map(|(provider, _)| provider.to_owned())
            .collect(),
        router,
        mcp_names,
        mcp_servers,
        api_keys: Mutex::new(Vec::new()),
        http,
    })
}

fn presented_key(headers: &HeaderMap) -> Option<&str> {
    if let Some(bearer) = headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
    {
        return Some(bearer);
    }
    headers
        .get("x-api-key")
        .and_then(|value| value.to_str().ok())
}

fn require_master_key(headers: &HeaderMap, state: &AppState) -> Result<(), GatewayError> {
    let Some(master_key) = state.master_key.as_deref() else {
        return Ok(());
    };
    if presented_key(headers) == Some(master_key) {
        Ok(())
    } else {
        Err(GatewayError::Unauthorized)
    }
}

fn require_any_gateway_key(headers: &HeaderMap, state: &AppState) -> Result<(), GatewayError> {
    let Some(master_key) = state.master_key.as_deref() else {
        return Ok(());
    };
    let Some(presented) = presented_key(headers) else {
        return Err(GatewayError::Unauthorized);
    };
    if presented == master_key {
        return Ok(());
    }
    let mut keys = state.keys();
    match keys.iter_mut().find(|record| record.key == presented) {
        Some(record) => {
            record.last_used_at = Some(unix_timestamp());
            Ok(())
        }
        None => Err(GatewayError::Unauthorized),
    }
}

const CODEX_FORWARDED_HEADERS: [&str; 8] = [
    "accept",
    "originator",
    "session-id",
    "thread-id",
    "x-client-request-id",
    "x-codex-beta-features",
    "x-codex-turn-metadata",
    "x-codex-window-id",
];

async fn forward_llm(
    state: &AppState,
    inbound: &HeaderMap,
    body: Bytes,
    path: &str,
) -> Result<Response, GatewayError> {
    let mut body: Value = serde_json::from_slice(&body)
        .map_err(|error| GatewayError::InvalidJson(error.to_string()))?;
    let model = body
        .get("model")
        .and_then(Value::as_str)
        .ok_or(GatewayError::MissingModel)?;
    let deployment = state.router.resolve(model)?;
    if model != deployment.upstream_model {
        body["model"] = Value::String(deployment.upstream_model.clone());
    }
    let stream = body.get("stream").and_then(Value::as_bool).unwrap_or(false);
    let payload = serde_json::to_vec(&body)
        .map_err(|error| GatewayError::InvalidJson(error.to_string()))?;

    let mut request = state
        .http
        .post(format!("{}{path}", deployment.api_base))
        .header(CONTENT_TYPE, "application/json")
        .body(payload);
    let request_id_header = match deployment.provider {
        Provider::Anthropic => {
            request = request.header("x-api-key", &deployment.api_key).header(
                "anthropic-version",
                inbound
                    .get("anthropic-version")
                    .cloned()
                    .unwrap_or_else(|| HeaderValue::from_static("2023-06-01")),
            );
            if let Some(beta) = inbound.get("anthropic-beta") {
                request = request.header("anthropic-beta", beta);
            }
            "request-id"
        }
        Provider::OpenAi => {
            request = request.header(AUTHORIZATION, format!("Bearer {}", deployment.api_key));
            for name in CODEX_FORWARDED_HEADERS {
                if let Some(value) = inbound.get(name) {
                    request = request.header(name, value);
                }
            }
            "x-request-id"
        }
    };

    let upstream = request
        .send()
        .await
        .map_err(|error| GatewayError::Upstream(error.to_string()))?;
    let mut headers = HeaderMap::new();
    let content_type = if stream {
        HeaderValue::from_static("text/event-stream")
    } else {
        upstream
            .headers()
            .get(CONTENT_TYPE)
            .cloned()
            .unwrap_or_else(|| HeaderValue::from_static("application/json"))
    };
    headers.insert(CONTENT_TYPE, content_type);
    if let Some(request_id) = upstream.headers().get(request_id_header).cloned() {
        headers.insert(request_id_header, request_id);
    }
    Ok(relay(upstream, headers))
}

const COALESCE_BYTES: usize = 16 * 1024;
/// A frame that hyper has already read from the socket shows up within a few polls.
const READY_POLLS: usize = 4;

/// hyper's client hands over one upstream frame at a time and decodes the next only after the last was taken,
/// so without this every event costs its own write to the client even when many arrived in one read.
fn coalesced(
    upstream: reqwest::Response,
) -> impl futures_util::Stream<Item = std::io::Result<Bytes>> {
    futures_util::stream::try_unfold(
        (upstream, None::<reqwest::Result<Option<Bytes>>>),
        |(mut upstream, ahead)| async move {
            let first = match ahead {
                Some(read) => read,
                None => upstream.chunk().await,
            };
            let Some(first) = first.map_err(std::io::Error::other)? else {
                return Ok(None);
            };
            let mut ahead = None;
            let mut out: Option<Vec<u8>> = None;
            'fill: while out.as_ref().map_or(first.len(), Vec::len) < COALESCE_BYTES {
                let mut read = None;
                for _ in 0..READY_POLLS {
                    read = upstream.chunk().now_or_never();
                    if read.is_some() {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
                match read {
                    Some(Ok(Some(chunk))) => out
                        .get_or_insert_with(|| first.to_vec())
                        .extend_from_slice(&chunk),
                    Some(read) => {
                        ahead = Some(read);
                        break 'fill;
                    }
                    None => break 'fill,
                }
            }
            Ok(Some((out.map_or(first, Bytes::from), (upstream, ahead))))
        },
    )
}

fn relay(upstream: reqwest::Response, headers: HeaderMap) -> Response {
    let status = upstream.status();
    let mut response = Response::new(Body::from_stream(coalesced(upstream)));
    *response.status_mut() = status;
    *response.headers_mut() = headers;
    response
}

async fn messages(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, GatewayError> {
    require_any_gateway_key(&headers, &state)?;
    forward_llm(&state, &headers, body, "/v1/messages").await
}

async fn responses(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, GatewayError> {
    require_master_key(&headers, &state)?;
    forward_llm(&state, &headers, body, "/v1/responses").await
}

async fn models(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<Value>, GatewayError> {
    require_any_gateway_key(&headers, &state)?;
    let data: Vec<Value> = state
        .model_names
        .iter()
        .map(|name| json!({"id": name, "object": "model", "owned_by": "litellm"}))
        .collect();
    Ok(Json(json!({"object": "list", "data": data})))
}

async fn health() -> Json<Value> {
    Json(json!({"status": "ok"}))
}

async fn capabilities(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<Value>, GatewayError> {
    require_any_gateway_key(&headers, &state)?;
    Ok(Json(json!({
        "gateway": "litellm-rust",
        "providers": state.provider_ids,
        "models": state.model_names,
        "endpoints": ["/v1/messages", "/v1/responses", "/v1/models", "/mcp", "/mcp/{server_id}", "/api/keys", "/api/capabilities"],
        "mcp_servers": state.mcp_names,
    })))
}

async fn list_keys(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<Value>, GatewayError> {
    require_any_gateway_key(&headers, &state)?;
    let keys = state.keys();
    let mut order: Vec<&ApiKeyRecord> = keys.iter().collect();
    order.sort_by(|a, b| {
        b.created_at
            .cmp(&a.created_at)
            .then_with(|| a.id.cmp(&b.id))
    });
    let listed: Vec<Value> = order.iter().map(|record| record.metadata()).collect();
    Ok(Json(json!({"keys": listed})))
}

async fn create_key(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, GatewayError> {
    require_any_gateway_key(&headers, &state)?;
    let request: Value = serde_json::from_slice(&body)
        .map_err(|error| GatewayError::InvalidJson(error.to_string()))?;
    let label = request
        .get("label")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|label| !label.is_empty())
        .map(str::to_owned);
    let record = ApiKeyRecord {
        id: format!("key_{}", uuid::Uuid::new_v4().simple()),
        label,
        created_at: unix_timestamp(),
        last_used_at: None,
        key: format!(
            "sk-{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        ),
    };
    let mut created = record.metadata();
    created["key"] = Value::String(record.key.clone());
    state.keys().push(record);
    Ok((StatusCode::CREATED, Json(created)).into_response())
}

async fn delete_key(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<StatusCode, GatewayError> {
    require_any_gateway_key(&headers, &state)?;
    let mut keys = state.keys();
    let before = keys.len();
    keys.retain(|record| record.id != id);
    if keys.len() < before {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Ok(StatusCode::NOT_FOUND)
    }
}

const MCP_PASSTHROUGH_HEADERS: [&str; 4] = [
    "accept",
    "content-type",
    "mcp-session-id",
    "mcp-protocol-version",
];

fn is_credential_header(name: &str) -> bool {
    name == "authorization" || name == "x-api-key" || name.starts_with("x-litellm-")
}

async fn forward_mcp(
    state: &AppState,
    server_id: &str,
    method: Method,
    inbound: &HeaderMap,
    body: Bytes,
) -> Result<Response, GatewayError> {
    let server = state
        .mcp_servers
        .get(server_id)
        .ok_or_else(|| GatewayError::UnknownMcpServer(server_id.to_owned()))?;
    let mut request = state.http.request(method, &server.url);
    for name in MCP_PASSTHROUGH_HEADERS {
        if let Some(value) = inbound.get(name) {
            request = request.header(name, value);
        }
    }
    for name in &server.extra_headers {
        if is_credential_header(name) || MCP_PASSTHROUGH_HEADERS.contains(&name.as_str()) {
            continue;
        }
        if let Some(value) = inbound.get(name.as_str()) {
            request = request.header(name.as_str(), value);
        }
    }
    if let Some((name, value)) = &server.auth_header {
        request = request.header(name, value);
    }
    for (name, value) in &server.static_headers {
        request = request.header(name.as_str(), value.as_str());
    }
    if !body.is_empty() {
        request = request.body(body);
    }
    let upstream = request
        .send()
        .await
        .map_err(|error| GatewayError::Upstream(error.to_string()))?;
    let mut headers = HeaderMap::new();
    for name in [
        CONTENT_TYPE,
        HeaderName::from_static("mcp-session-id"),
        HeaderName::from_static("mcp-protocol-version"),
    ] {
        if let Some(value) = upstream.headers().get(&name).cloned() {
            headers.insert(name, value);
        }
    }
    if !headers.contains_key(CONTENT_TYPE) {
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    }
    Ok(relay(upstream, headers))
}

async fn mcp(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
    method: Method,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, GatewayError> {
    require_any_gateway_key(&headers, &state)?;
    let from_header = headers
        .get("x-litellm-mcp-server")
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.trim().is_empty());
    let server_id = match (query.get("server"), from_header) {
        (Some(server), _) => server.as_str(),
        (None, Some(server)) => server,
        (None, None) if state.mcp_names.len() == 1 => state.mcp_names[0].as_str(),
        (None, None) => return Err(GatewayError::MissingMcpServer),
    };
    forward_mcp(&state, server_id, method, &headers, body).await
}

async fn mcp_server(
    State(state): State<Arc<AppState>>,
    Path(server_id): Path<String>,
    method: Method,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, GatewayError> {
    require_any_gateway_key(&headers, &state)?;
    forward_mcp(&state, &server_id, method, &headers, body).await
}

fn mcp_methods() -> axum::routing::MethodRouter<Arc<AppState>> {
    get(mcp).post(mcp).delete(mcp)
}

fn app(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/api/capabilities", get(capabilities))
        .route("/api/keys", get(list_keys).post(create_key))
        .route("/api/keys/:id", delete(delete_key))
        .route("/v1/messages", post(messages))
        .route("/v1/responses", post(responses))
        .route("/v1/models", get(models))
        .route("/mcp", mcp_methods())
        .route(
            "/mcp/:server_id",
            get(mcp_server).post(mcp_server).delete(mcp_server),
        )
        .with_state(state)
}

#[tokio::main]
async fn main() {
    let path = std::env::var("GATEWAY_CONFIG").unwrap_or_else(|_| "config.yaml".to_owned());
    let port = std::env::var("PORT").unwrap_or_else(|_| "4000".to_owned());
    let state = match std::fs::read_to_string(&path)
        .map_err(|error| GatewayError::InvalidConfig(format!("config read failed: {error}")))
        .and_then(|raw| load_state(&raw))
    {
        Ok(state) => Arc::new(state),
        Err(error) => {
            eprintln!("gateway: failed to start: {}", error.message());
            std::process::exit(2);
        }
    };
    let listener = match tokio::net::TcpListener::bind(format!("127.0.0.1:{port}")).await {
        Ok(listener) => listener,
        Err(error) => {
            eprintln!("gateway: failed to start: {error}");
            std::process::exit(2);
        }
    };
    eprintln!("gateway: listening on 127.0.0.1:{port}");
    if let Err(error) = axum::serve(listener, app(state)).tcp_nodelay(true).await {
        eprintln!("gateway: stopped: {error}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONFIG: &str = "model_list:\n  - model_name: sonnet\n    litellm_params:\n      model: anthropic/claude-sonnet-4-5\n      api_key: k1\n      api_base: http://up/\n  - model_name: gpt\n    litellm_params:\n      model: codex/gpt-5\n      api_key: k2\n  - model_name: anthropic/*\n    litellm_params:\n      model: anthropic/*\n      api_key: k3\nmcp_servers:\n  tools:\n    url: http://mcp/x\n    auth_type: basic\n    auth_value: user:pass\n    static_headers:\n      x-static: fixed\n    extra_headers:\n      - X-Trace-Id\ngeneral_settings:\n  master_key: sk-master\n";

    #[test]
    fn load_state_reads_models_wildcard_mcp_and_master_key() -> Result<(), GatewayError> {
        let state = load_state(CONFIG)?;
        assert_eq!(state.master_key.as_deref(), Some("sk-master"));
        assert_eq!(state.model_names.len(), 3);
        assert_eq!(state.router.routes.len(), 2);
        assert!(state.router.wildcard.is_some());
        let sonnet = state.router.resolve("sonnet")?;
        assert_eq!(sonnet.api_base, "http://up");
        assert_eq!(sonnet.upstream_model, "claude-sonnet-4-5");
        let gpt = state.router.resolve("gpt")?;
        assert_eq!(gpt.provider, Provider::OpenAi);
        assert_eq!(gpt.api_base, "https://api.openai.com");
        let tools = state.mcp_servers.get("tools").ok_or(GatewayError::MissingMcpServer)?;
        let (name, value) = tools.auth_header.clone().ok_or(GatewayError::Unauthorized)?;
        assert_eq!(name.as_str(), "authorization");
        let expected = format!("Basic {}", base64::engine::general_purpose::STANDARD.encode("user:pass"));
        assert_eq!(value.to_str().unwrap_or_default(), expected);
        assert_eq!(tools.static_headers[0].0, "x-static");
        assert_eq!(tools.extra_headers[0], "x-trace-id");
        Ok(())
    }

    #[test]
    fn resolve_prefers_exact_routes_and_falls_back_to_the_wildcard() -> Result<(), GatewayError> {
        let state = load_state(CONFIG)?;
        assert_eq!(state.router.resolve("anthropic/claude-opus-4")?.upstream_model, "claude-opus-4");
        assert_eq!(state.router.resolve("other")?.upstream_model, "other");
        Ok(())
    }

    #[test]
    fn load_state_rejects_bad_model_definitions() {
        for raw in [
            "model_list:\n  - model_name: a\n    litellm_params:\n      model: claude\n      api_key: k\n",
            "model_list:\n  - model_name: a\n    litellm_params:\n      model: bedrock/claude\n      api_key: k\n",
            "model_list:\n  - model_name: a\n    litellm_params:\n      model: openai/gpt\n",
            "model_list:\n  - model_name: a\n    litellm_params:\n      model: openai/gpt\n      api_key: os.environ/LITE_TEST_NOPE\n",
            "general_settings:\n  master_key: x\n",
        ] {
            assert!(load_state(raw).is_err(), "{raw}");
        }
    }

    #[test]
    fn mcp_credential_headers_are_never_forwarded() {
        assert!(is_credential_header("authorization"));
        assert!(is_credential_header("x-api-key"));
        assert!(is_credential_header("x-litellm-mcp-server"));
        assert!(!is_credential_header("x-trace-id"));
    }
}
