use std::{
    borrow::Cow,
    collections::HashMap,
    fmt,
    marker::PhantomData,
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
use futures_util::FutureExt;
use serde::{
    de::{self, IgnoredAny, MapAccess, SeqAccess, Visitor},
    ser::SerializeMap,
    Deserialize, Deserializer, Serialize, Serializer,
};
use serde_json::{json, value::RawValue, Value};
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

fn json_response(status: u16, body: Vec<u8>) -> Response {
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
        json_response(self.status, body.to_string().into_bytes())
    }
}

fn sha256_hex(data: &[u8]) -> String {
    hex::encode(ring::digest::digest(&ring::digest::SHA256, data))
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

struct Other;

enum TextOrList<'a, T> {
    Text(Cow<'a, str>),
    List(Vec<T>),
    Other,
}

impl<'de: 'a, 'a, T: Deserialize<'de> + 'a> Deserialize<'de> for TextOrList<'a, T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Shape<'a, T>(PhantomData<&'a T>);
        impl<'de: 'a, 'a, T: Deserialize<'de> + 'a> Visitor<'de> for Shape<'a, T> {
            type Value = TextOrList<'a, T>;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a string or an array of blocks")
            }
            fn visit_borrowed_str<E: de::Error>(self, v: &'de str) -> Result<Self::Value, E> {
                Ok(TextOrList::Text(Cow::Borrowed(v)))
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(TextOrList::Text(Cow::Owned(v.to_owned())))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut items = Vec::with_capacity(seq.size_hint().unwrap_or(4));
                while let Some(item) = seq.next_element()? {
                    items.push(item);
                }
                Ok(TextOrList::List(items))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(TextOrList::Other)
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(TextOrList::Other)
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(TextOrList::Other)
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(TextOrList::Other)
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(TextOrList::Other)
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(TextOrList::Other)
            }
        }
        deserializer.deserialize_any(Shape(PhantomData))
    }
}

#[derive(Deserialize)]
struct ImageSource<'a> {
    #[serde(borrow)]
    media_type: Option<Cow<'a, str>>,
    #[serde(borrow)]
    data: Option<Cow<'a, str>>,
}

#[derive(Deserialize)]
struct TextPart<'a> {
    #[serde(borrow)]
    text: Option<Cow<'a, str>>,
}

#[derive(Deserialize)]
struct Block<'a> {
    #[serde(borrow, rename = "type")]
    kind: Option<Cow<'a, str>>,
    #[serde(borrow)]
    text: Option<Cow<'a, str>>,
    #[serde(borrow)]
    source: Option<ImageSource<'a>>,
    #[serde(borrow)]
    id: Option<Cow<'a, str>>,
    #[serde(borrow)]
    name: Option<Cow<'a, str>>,
    #[serde(borrow)]
    input: Option<&'a RawValue>,
    #[serde(borrow)]
    tool_use_id: Option<Cow<'a, str>>,
    #[serde(borrow)]
    content: Option<TextOrList<'a, TextPart<'a>>>,
    is_error: Option<bool>,
    cache_control: Option<IgnoredAny>,
}

#[derive(Deserialize)]
struct Message<'a> {
    #[serde(borrow)]
    role: Option<Cow<'a, str>>,
    #[serde(borrow)]
    content: Option<TextOrList<'a, Block<'a>>>,
}

#[derive(Deserialize)]
struct Tool<'a> {
    #[serde(borrow)]
    name: Option<Cow<'a, str>>,
    #[serde(borrow)]
    description: Option<Cow<'a, str>>,
    #[serde(borrow)]
    input_schema: Option<&'a RawValue>,
    cache_control: Option<IgnoredAny>,
}

#[derive(Deserialize)]
struct ToolChoice<'a> {
    #[serde(borrow, rename = "type")]
    kind: Option<Cow<'a, str>>,
    #[serde(borrow)]
    name: Option<Cow<'a, str>>,
}

#[derive(Deserialize)]
struct MessagesRequest<'a> {
    #[serde(borrow)]
    model: Option<Cow<'a, str>>,
    #[serde(borrow)]
    messages: Option<Vec<Message<'a>>>,
    #[serde(borrow)]
    system: Option<TextOrList<'a, Block<'a>>>,
    max_tokens: Option<Value>,
    temperature: Option<Value>,
    top_p: Option<Value>,
    top_k: Option<Value>,
    #[serde(borrow)]
    stop_sequences: Option<&'a RawValue>,
    #[serde(borrow)]
    tools: Option<Vec<Tool<'a>>>,
    #[serde(borrow)]
    tool_choice: Option<ToolChoice<'a>>,
    stream: Option<bool>,
}

impl Serialize for Other {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_map(Some(0))?.end()
    }
}

struct Json<'a>(Option<&'a RawValue>);

impl Serialize for Json<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            Some(raw) => raw.serialize(serializer),
            None => Other.serialize(serializer),
        }
    }
}

#[derive(Serialize)]
struct OutImageSource<'a> {
    bytes: &'a str,
}

#[derive(Serialize)]
struct OutText<'a> {
    text: &'a str,
}

#[derive(Serialize)]
struct CacheKind {
    #[serde(rename = "type")]
    kind: &'static str,
}

#[derive(Serialize)]
struct NameOnly<'a> {
    name: &'a str,
}

#[derive(Serialize)]
struct InputSchema<'a> {
    json: Json<'a>,
}

#[derive(Serialize)]
enum OutBlock<'a> {
    #[serde(rename = "text")]
    Text(&'a str),
    #[serde(rename = "image")]
    Image {
        format: &'a str,
        source: OutImageSource<'a>,
    },
    #[serde(rename = "toolUse", rename_all = "camelCase")]
    ToolUse {
        tool_use_id: &'a str,
        name: &'a str,
        input: Json<'a>,
    },
    #[serde(rename = "toolResult", rename_all = "camelCase")]
    ToolResult {
        tool_use_id: &'a str,
        content: Vec<OutText<'a>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        status: Option<&'static str>,
    },
    #[serde(rename = "cachePoint")]
    CachePoint(CacheKind),
    #[serde(rename = "toolSpec", rename_all = "camelCase")]
    ToolSpec {
        name: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        description: Option<&'a str>,
        input_schema: InputSchema<'a>,
    },
}

const CACHE_POINT: OutBlock<'static> = OutBlock::CachePoint(CacheKind { kind: "default" });

#[derive(Serialize)]
struct OutMessage<'a> {
    role: &'a str,
    content: Vec<OutBlock<'a>>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct InferenceConfig<'a> {
    max_tokens: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    top_p: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stop_sequences: Option<&'a RawValue>,
}

#[derive(Serialize)]
enum OutToolChoice<'a> {
    #[serde(rename = "tool")]
    Tool(NameOnly<'a>),
    #[serde(rename = "any")]
    Any(Other),
    #[serde(rename = "auto")]
    Auto(Other),
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ToolConfig<'a> {
    tools: Vec<OutBlock<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<OutToolChoice<'a>>,
}

#[derive(Serialize)]
struct AdditionalFields {
    top_k: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ConverseRequest<'a> {
    messages: Vec<OutMessage<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    system: Option<Vec<OutBlock<'a>>>,
    inference_config: InferenceConfig<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_config: Option<ToolConfig<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    additional_model_request_fields: Option<AdditionalFields>,
}

fn text_of<'a>(value: &'a Option<Cow<'_, str>>) -> &'a str {
    value.as_deref().unwrap_or("")
}

fn push_content_block<'a>(
    out: &mut Vec<OutBlock<'a>>,
    block: &'a Block<'_>,
) -> Result<(), Rejection> {
    let converted = match text_of(&block.kind) {
        "text" => OutBlock::Text(text_of(&block.text)),
        "image" => {
            let source = block
                .source
                .as_ref()
                .ok_or_else(|| reject(400, "invalid_request_error", "image block needs source"))?;
            let media = source.media_type.as_deref().unwrap_or("image/png");
            OutBlock::Image {
                format: media.strip_prefix("image/").unwrap_or(media),
                source: OutImageSource {
                    bytes: text_of(&source.data),
                },
            }
        }
        "tool_use" => OutBlock::ToolUse {
            tool_use_id: text_of(&block.id),
            name: text_of(&block.name),
            input: Json(block.input),
        },
        "tool_result" => OutBlock::ToolResult {
            tool_use_id: text_of(&block.tool_use_id),
            content: match &block.content {
                Some(TextOrList::Text(text)) => vec![OutText { text }],
                Some(TextOrList::List(parts)) => parts
                    .iter()
                    .map(|p| OutText {
                        text: text_of(&p.text),
                    })
                    .collect(),
                _ => Vec::new(),
            },
            status: block.is_error.unwrap_or(false).then_some("error"),
        },
        other => {
            return Err(reject(
                400,
                "invalid_request_error",
                format!("unsupported content block type {other}"),
            ))
        }
    };
    out.push(converted);
    if block.cache_control.is_some() {
        out.push(CACHE_POINT);
    }
    Ok(())
}

fn convert_content<'a>(
    content: &'a TextOrList<'_, Block<'_>>,
) -> Result<Vec<OutBlock<'a>>, Rejection> {
    match content {
        TextOrList::Text(text) => Ok(vec![OutBlock::Text(text)]),
        TextOrList::List(blocks) => {
            let mut out = Vec::with_capacity(blocks.len() + 1);
            for block in blocks {
                push_content_block(&mut out, block)?;
            }
            Ok(out)
        }
        TextOrList::Other => Ok(Vec::new()),
    }
}

fn to_converse(body: &MessagesRequest<'_>) -> Result<Vec<u8>, Rejection> {
    let messages = body
        .messages
        .as_ref()
        .ok_or_else(|| reject(400, "invalid_request_error", "messages is required"))?;
    let max_tokens = body
        .max_tokens
        .as_ref()
        .ok_or_else(|| reject(400, "invalid_request_error", "max_tokens is required"))?;
    let mut converted = Vec::with_capacity(messages.len());
    for message in messages {
        let content = message
            .content
            .as_ref()
            .ok_or_else(|| reject(400, "invalid_request_error", "message content is required"))?;
        converted.push(OutMessage {
            role: message.role.as_deref().unwrap_or("user"),
            content: convert_content(content)?,
        });
    }
    let tool_config = body.tools.as_ref().map(|tools| {
        let mut list = Vec::with_capacity(tools.len() + 1);
        for tool in tools {
            list.push(OutBlock::ToolSpec {
                name: text_of(&tool.name),
                description: tool.description.as_deref(),
                input_schema: InputSchema {
                    json: Json(tool.input_schema),
                },
            });
            if tool.cache_control.is_some() {
                list.push(CACHE_POINT);
            }
        }
        let tool_choice = body.tool_choice.as_ref().and_then(|choice| {
            match choice.kind.as_deref().unwrap_or("auto") {
                "none" => None,
                "tool" => Some(OutToolChoice::Tool(NameOnly {
                    name: text_of(&choice.name),
                })),
                "any" => Some(OutToolChoice::Any(Other)),
                _ => Some(OutToolChoice::Auto(Other)),
            }
        });
        ToolConfig {
            tools: list,
            tool_choice,
        }
    });
    let request = ConverseRequest {
        messages: converted,
        system: body.system.as_ref().map(convert_content).transpose()?,
        inference_config: InferenceConfig {
            max_tokens: max_tokens.as_u64().unwrap_or(0),
            temperature: body.temperature.as_ref().map(|t| t.as_f64().unwrap_or(0.0)),
            top_p: body.top_p.as_ref().map(|p| p.as_f64().unwrap_or(0.0)),
            stop_sequences: body.stop_sequences,
        },
        tool_config,
        additional_model_request_fields: body.top_k.as_ref().map(|k| AdditionalFields {
            top_k: k.as_u64().unwrap_or(0),
        }),
    };
    Ok(serde_json::to_vec(&request).expect("converse request serializes"))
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

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReplyToolUse<'a> {
    #[serde(borrow)]
    tool_use_id: Option<Cow<'a, str>>,
    #[serde(borrow)]
    name: Option<Cow<'a, str>>,
    #[serde(borrow)]
    input: Option<&'a RawValue>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReplyBlock<'a> {
    #[serde(borrow)]
    text: Option<Cow<'a, str>>,
    #[serde(borrow)]
    tool_use: Option<ReplyToolUse<'a>>,
}

#[derive(Deserialize)]
struct ReplyMessage<'a> {
    #[serde(borrow)]
    content: Option<Vec<ReplyBlock<'a>>>,
}

#[derive(Deserialize)]
struct ReplyOutput<'a> {
    #[serde(borrow)]
    message: Option<ReplyMessage<'a>>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct ReplyUsage {
    input_tokens: u64,
    output_tokens: u64,
    cache_read_input_tokens: u64,
    cache_write_input_tokens: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConverseReply<'a> {
    #[serde(borrow)]
    output: Option<ReplyOutput<'a>>,
    #[serde(borrow)]
    stop_reason: Option<Cow<'a, str>>,
    usage: Option<ReplyUsage>,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum AnthropicBlock<'a> {
    Text {
        text: &'a str,
    },
    ToolUse {
        id: &'a str,
        name: &'a str,
        input: Json<'a>,
    },
}

#[derive(Serialize)]
struct AnthropicUsage {
    input_tokens: u64,
    output_tokens: u64,
    cache_read_input_tokens: u64,
    cache_creation_input_tokens: u64,
}

#[derive(Serialize)]
struct AnthropicMessage<'a> {
    id: &'a str,
    #[serde(rename = "type")]
    kind: &'static str,
    role: &'static str,
    model: &'a str,
    content: Vec<AnthropicBlock<'a>>,
    stop_reason: &'static str,
    stop_sequence: Option<&'static str>,
    usage: AnthropicUsage,
}

fn read_usage(reply: &ConverseReply<'_>) -> Usage {
    reply.usage.as_ref().map_or_else(Usage::default, |u| Usage {
        input: u.input_tokens,
        output: u.output_tokens,
        cache_read: u.cache_read_input_tokens,
        cache_write: u.cache_write_input_tokens,
    })
}

fn from_converse(reply: &ConverseReply<'_>, model: &str, id: &str, usage: Usage) -> Vec<u8> {
    let blocks = reply
        .output
        .as_ref()
        .and_then(|o| o.message.as_ref())
        .and_then(|m| m.content.as_deref())
        .unwrap_or_default();
    let content = blocks
        .iter()
        .filter_map(|block| match (&block.text, &block.tool_use) {
            (Some(text), _) => Some(AnthropicBlock::Text { text }),
            (None, Some(tool)) => Some(AnthropicBlock::ToolUse {
                id: text_of(&tool.tool_use_id),
                name: text_of(&tool.name),
                input: Json(tool.input),
            }),
            (None, None) => None,
        })
        .collect();
    let message = AnthropicMessage {
        id,
        kind: "message",
        role: "assistant",
        model,
        content,
        stop_reason: stop_reason(reply.stop_reason.as_deref().unwrap_or("end_turn")),
        stop_sequence: None,
        usage: AnthropicUsage {
            input_tokens: usage.input,
            output_tokens: usage.output,
            cache_read_input_tokens: usage.cache_read,
            cache_creation_input_tokens: usage.cache_write,
        },
    };
    serde_json::to_vec(&message).expect("anthropic message serializes")
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StreamStart<'a> {
    #[serde(borrow)]
    tool_use: Option<ReplyToolUse<'a>>,
}

#[derive(Deserialize)]
struct StreamToolDelta<'a> {
    #[serde(borrow)]
    input: Option<Cow<'a, str>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StreamDelta<'a> {
    #[serde(borrow)]
    text: Option<Cow<'a, str>>,
    #[serde(borrow)]
    tool_use: Option<StreamToolDelta<'a>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StreamEvent<'a> {
    #[serde(default)]
    content_block_index: u64,
    #[serde(borrow)]
    start: Option<StreamStart<'a>>,
    #[serde(borrow)]
    delta: Option<StreamDelta<'a>>,
    #[serde(borrow)]
    stop_reason: Option<Cow<'a, str>>,
    usage: Option<ReplyUsage>,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum SseBlock<'a> {
    Text {
        text: &'a str,
    },
    ToolUse {
        id: &'a str,
        name: &'a str,
        input: Other,
    },
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum SseDelta<'a> {
    TextDelta { text: &'a str },
    InputJsonDelta { partial_json: &'a str },
}

#[derive(Serialize)]
struct SseStop {
    stop_reason: &'static str,
    stop_sequence: Option<&'static str>,
}

#[derive(Serialize)]
struct SseMessage<'a> {
    id: &'a str,
    #[serde(rename = "type")]
    kind: &'static str,
    role: &'static str,
    model: &'a str,
    content: [u8; 0],
    stop_reason: Option<&'static str>,
    stop_sequence: Option<&'static str>,
    usage: AnthropicUsage,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum SseEvent<'a> {
    MessageStart {
        message: SseMessage<'a>,
    },
    ContentBlockStart {
        index: u64,
        content_block: SseBlock<'a>,
    },
    ContentBlockDelta {
        index: u64,
        delta: SseDelta<'a>,
    },
    ContentBlockStop {
        index: u64,
    },
    MessageDelta {
        delta: SseStop,
        usage: AnthropicUsage,
    },
    MessageStop {},
}

impl SseEvent<'_> {
    fn name(&self) -> &'static str {
        match self {
            SseEvent::MessageStart { .. } => "message_start",
            SseEvent::ContentBlockStart { .. } => "content_block_start",
            SseEvent::ContentBlockDelta { .. } => "content_block_delta",
            SseEvent::ContentBlockStop { .. } => "content_block_stop",
            SseEvent::MessageDelta { .. } => "message_delta",
            SseEvent::MessageStop {} => "message_stop",
        }
    }

    fn write(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(b"event: ");
        out.extend_from_slice(self.name().as_bytes());
        out.extend_from_slice(b"\ndata: ");
        serde_json::to_writer(&mut *out, self).expect("event types serialize");
        out.extend_from_slice(b"\n\n");
    }
}

struct BadFrame;

/// The `:event-type` header of an AWS event stream frame's header block.
fn event_type(mut headers: &[u8]) -> Result<&[u8], BadFrame> {
    while let [name_len, rest @ ..] = headers {
        let name_len = *name_len as usize;
        let (name, rest) = rest.split_at_checked(name_len).ok_or(BadFrame)?;
        let (&kind, rest) = rest.split_first().ok_or(BadFrame)?;
        let value_len = match kind {
            0 | 1 => 0,
            2 => 1,
            3 => 2,
            4 => 4,
            5 | 8 => 8,
            9 => 16,
            6 | 7 => {
                let (len, _) = rest.split_at_checked(2).ok_or(BadFrame)?;
                2 + u16::from_be_bytes([len[0], len[1]]) as usize
            }
            _ => return Err(BadFrame),
        };
        let (value, rest) = rest.split_at_checked(value_len).ok_or(BadFrame)?;
        if name == b":event-type" && kind == 7 {
            return Ok(&value[2..]);
        }
        headers = rest;
    }
    Err(BadFrame)
}

fn be_u32(bytes: &[u8]) -> u32 {
    u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

/// Turns Bedrock ConverseStream event frames into Anthropic Messages server-sent events.
struct StreamTranslator {
    id: String,
    model: String,
    pending: Vec<u8>,
    open_block: Option<u64>,
    stop_reason: &'static str,
    usage: Usage,
    finished: bool,
}

impl StreamTranslator {
    fn new(id: String, model: String) -> Self {
        Self {
            id,
            model,
            pending: Vec::new(),
            open_block: None,
            stop_reason: "end_turn",
            usage: Usage::default(),
            finished: false,
        }
    }

    fn message_start(&self, out: &mut Vec<u8>) {
        SseEvent::MessageStart {
            message: SseMessage {
                id: &self.id,
                kind: "message",
                role: "assistant",
                model: &self.model,
                content: [],
                stop_reason: None,
                stop_sequence: None,
                usage: AnthropicUsage {
                    input_tokens: 0,
                    output_tokens: 0,
                    cache_read_input_tokens: 0,
                    cache_creation_input_tokens: 0,
                },
            },
        }
        .write(out);
    }

    fn feed(&mut self, chunk: &[u8], out: &mut Vec<u8>) -> Result<(), BadFrame> {
        if self.pending.is_empty() {
            let used = self.frames(chunk, out)?;
            self.pending.extend_from_slice(&chunk[used..]);
        } else {
            self.pending.extend_from_slice(chunk);
            let pending = std::mem::take(&mut self.pending);
            let used = self.frames(&pending, out)?;
            self.pending = pending;
            self.pending.drain(..used);
        }
        Ok(())
    }

    fn frames(&mut self, data: &[u8], out: &mut Vec<u8>) -> Result<usize, BadFrame> {
        let mut at = 0;
        while data.len() - at >= 12 {
            let frame = &data[at..];
            let total = be_u32(frame) as usize;
            let headers_len = be_u32(&frame[4..]) as usize;
            if total < 16 + headers_len || be_u32(&frame[8..]) != crc32fast::hash(&frame[..8]) {
                return Err(BadFrame);
            }
            if frame.len() < total {
                break;
            }
            if be_u32(&frame[total - 4..]) != crc32fast::hash(&frame[..total - 4]) {
                return Err(BadFrame);
            }
            let kind = event_type(&frame[12..12 + headers_len])?;
            self.event(kind, &frame[12 + headers_len..total - 4], out)?;
            at += total;
        }
        Ok(at)
    }

    fn event(&mut self, kind: &[u8], payload: &[u8], out: &mut Vec<u8>) -> Result<(), BadFrame> {
        let event: StreamEvent = serde_json::from_slice(payload).map_err(|_| BadFrame)?;
        let index = event.content_block_index;
        match kind {
            b"messageStart" => self.message_start(out),
            b"contentBlockStart" => {
                let tool = event.start.and_then(|s| s.tool_use).ok_or(BadFrame)?;
                self.open_block = Some(index);
                SseEvent::ContentBlockStart {
                    index,
                    content_block: SseBlock::ToolUse {
                        id: text_of(&tool.tool_use_id),
                        name: text_of(&tool.name),
                        input: Other,
                    },
                }
                .write(out);
            }
            b"contentBlockDelta" => {
                let delta = event.delta.ok_or(BadFrame)?;
                if let Some(tool) = delta.tool_use {
                    let delta = SseDelta::InputJsonDelta {
                        partial_json: text_of(&tool.input),
                    };
                    SseEvent::ContentBlockDelta { index, delta }.write(out);
                } else if let Some(text) = delta.text {
                    if self.open_block != Some(index) {
                        self.open_block = Some(index);
                        SseEvent::ContentBlockStart {
                            index,
                            content_block: SseBlock::Text { text: "" },
                        }
                        .write(out);
                    }
                    SseEvent::ContentBlockDelta {
                        index,
                        delta: SseDelta::TextDelta { text: &text },
                    }
                    .write(out);
                }
            }
            b"contentBlockStop" => {
                self.open_block = None;
                SseEvent::ContentBlockStop { index }.write(out);
            }
            b"messageStop" => {
                self.stop_reason = stop_reason(event.stop_reason.as_deref().unwrap_or(""))
            }
            b"metadata" => {
                if let Some(u) = event.usage {
                    self.usage = Usage {
                        input: u.input_tokens,
                        output: u.output_tokens,
                        cache_read: u.cache_read_input_tokens,
                        cache_write: u.cache_write_input_tokens,
                    };
                }
                SseEvent::MessageDelta {
                    delta: SseStop {
                        stop_reason: self.stop_reason,
                        stop_sequence: None,
                    },
                    usage: AnthropicUsage {
                        input_tokens: self.usage.input,
                        output_tokens: self.usage.output,
                        cache_read_input_tokens: self.usage.cache_read,
                        cache_creation_input_tokens: self.usage.cache_write,
                    },
                }
                .write(out);
                SseEvent::MessageStop {}.write(out);
                self.finished = true;
            }
            _ => {}
        }
        Ok(())
    }
}

struct Flight {
    app: Arc<App>,
    key: usize,
    model: usize,
    hash: String,
    request_id: String,
    start: f64,
}

impl Flight {
    fn settle(self, usage: Usage, status: &str) -> f64 {
        let (key, model) = (
            &self.app.config.keys[self.key],
            &self.app.config.models[self.model],
        );
        let cost = cost_of(model, usage);
        let _ = self.app.logs.send(log_line(
            key,
            model,
            &self.request_id,
            usage,
            cost,
            self.start,
            wall_seconds(),
            status,
        ));
        *self
            .app
            .spend
            .lock()
            .expect("spend lock")
            .entry(self.hash)
            .or_insert(0.0) += cost;
        cost
    }
}

/// Settles a stream as failed when it is dropped before Bedrock finished it, as on a client disconnect.
struct OpenStream {
    upstream: reqwest::Response,
    translator: StreamTranslator,
    flight: Option<Flight>,
    ahead: Option<reqwest::Result<Option<Bytes>>>,
}

const COALESCE_BYTES: usize = 16 * 1024;
/// A frame that hyper has already read from the socket shows up on the third poll.
const READY_POLLS: usize = 4;

impl OpenStream {
    async fn next(&mut self) -> reqwest::Result<Option<Bytes>> {
        match self.ahead.take() {
            Some(read) => read,
            None => self.upstream.chunk().await,
        }
    }

    /// hyper's client hands over one upstream frame at a time and decodes the next only after the last was taken,
    /// so without this every event costs its own write to the client even when many arrived in one read.
    async fn feed_ready(&mut self, out: &mut Vec<u8>) {
        while out.len() < COALESCE_BYTES && !self.translator.finished {
            let mut read = None;
            for _ in 0..READY_POLLS {
                read = self.upstream.chunk().now_or_never();
                if read.is_some() {
                    break;
                }
                tokio::task::yield_now().await;
            }
            match read {
                Some(Ok(Some(chunk))) => {
                    if self.translator.feed(&chunk, out).is_err() {
                        self.ahead = Some(Ok(None));
                        return;
                    }
                }
                Some(read) => {
                    self.ahead = Some(read);
                    return;
                }
                None => return,
            }
        }
    }

    fn settle(&mut self, status: &str) {
        if let Some(flight) = self.flight.take() {
            flight.settle(self.translator.usage, status);
        }
    }
}

impl Drop for OpenStream {
    fn drop(&mut self) {
        self.settle("failure");
    }
}

fn stream_response(flight: Flight, upstream: reqwest::Response) -> Response {
    let model_name = flight.app.config.models[flight.model].model_name.clone();
    let translator = StreamTranslator::new(flight.request_id.clone(), model_name);
    let open = OpenStream {
        upstream,
        translator,
        flight: Some(flight),
        ahead: None,
    };
    let body = futures_util::stream::unfold(Some(open), |state| async move {
        let mut open = state?;
        let mut out = Vec::with_capacity(1024);
        loop {
            match open.next().await {
                Ok(Some(chunk)) => {
                    if open.translator.feed(&chunk, &mut out).is_err() {
                        break;
                    }
                    if !out.is_empty() {
                        open.feed_ready(&mut out).await;
                        return Some((Ok(Bytes::from(out)), Some(open)));
                    }
                }
                Ok(None) if open.translator.finished => {
                    open.settle("success");
                    return None;
                }
                _ => break,
            }
        }
        drop(open);
        Some((
            Err(std::io::Error::other("bedrock stream ended early")),
            None,
        ))
    });
    Response::builder()
        .header(CONTENT_TYPE, "text/event-stream")
        .header("cache-control", "no-cache")
        .body(axum::body::Body::from_stream(body))
        .expect("static headers")
}

fn cost_of(model: &ModelConfig, usage: Usage) -> f64 {
    usage.input as f64 * model.input_cost_per_token
        + usage.output as f64 * model.output_cost_per_token
        + usage.cache_read as f64 * model.cache_read_input_token_cost
        + usage.cache_write as f64 * model.cache_creation_input_token_cost
}

fn hmac(key: &[u8], data: &str) -> Vec<u8> {
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, key);
    ring::hmac::sign(&key, data.as_bytes()).as_ref().to_vec()
}

fn sigv4(settings: &Settings, path: &str, payload: &[u8], amz_date: &str) -> (String, String) {
    let date = &amz_date[..8];
    let payload_hash = sha256_hex(payload);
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

async fn serve_messages(
    app: &Arc<App>,
    headers: &HeaderMap,
    raw: &[u8],
) -> Result<Response, Rejection> {
    let start = wall_seconds();
    let hash = sha256_hex(bearer_token(headers)?.as_bytes());
    let key = app
        .config
        .keys
        .iter()
        .find(|k| k.token_hash == hash)
        .ok_or_else(|| reject(401, "authentication_error", "invalid api key"))?;
    let body: MessagesRequest = serde_json::from_slice(raw)
        .map_err(|_| reject(400, "invalid_request_error", "body is not valid JSON"))?;
    let model_name = body
        .model
        .as_deref()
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
    let streaming = body.stream.unwrap_or(false);
    let action = if streaming {
        "converse-stream"
    } else {
        "converse"
    };
    let payload = to_converse(&body)?;
    let segment = encode_segment(&model.bedrock_model_id);
    let amz_date = OffsetDateTime::now_utc()
        .format(format_description!(
            "[year][month][day]T[hour][minute][second]Z"
        ))
        .expect("static format");
    let signed_path = format!("/model/{}/{action}", encode_segment(&segment));
    let (authorization, payload_hash) = sigv4(&app.settings, &signed_path, &payload, &amz_date);
    let answer = app
        .client
        .post(format!(
            "{}/model/{segment}/{action}",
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
    let request_id = format!("msg_{}", hex::encode(rand::random::<[u8; 12]>()));
    let flight = Flight {
        app: app.clone(),
        key: app
            .config
            .keys
            .iter()
            .position(|k| std::ptr::eq(k, key))
            .expect("key is in config"),
        model: app
            .config
            .models
            .iter()
            .position(|m| std::ptr::eq(m, model))
            .expect("model is in config"),
        hash,
        request_id,
        start,
    };
    if streaming {
        return Ok(stream_response(flight, answer));
    }
    let bytes = answer
        .bytes()
        .await
        .map_err(|_| reject(502, "api_error", "upstream request failed"))?;
    let parsed: ConverseReply = serde_json::from_slice(&bytes)
        .map_err(|_| reject(502, "api_error", "bedrock returned invalid JSON"))?;
    let usage = read_usage(&parsed);
    let out = from_converse(&parsed, model_name, &flight.request_id, usage);
    let cost = flight.settle(usage, "success");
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

#[global_allocator]
static ALLOC: mimalloc::MiMalloc = mimalloc::MiMalloc;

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
    axum::serve(listener, router)
        .tcp_nodelay(true)
        .await
        .expect("serve");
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
        let text = body.to_string();
        let request: MessagesRequest = serde_json::from_str(&text).expect("request parses");
        let out: Value =
            serde_json::from_slice(&to_converse(&request).ok().expect("converts")).expect("json");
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
        let no_max_tokens: MessagesRequest =
            serde_json::from_str(r#"{"messages": []}"#).expect("request parses");
        assert!(to_converse(&no_max_tokens).is_err());
    }

    #[test]
    fn from_converse_maps_tool_use_stop_reason_and_usage() {
        let reply = json!({"output": {"message": {"content": [{"text": "ok"}, {"toolUse": {"toolUseId": "a", "name": "t", "input": {"x": 1}}}]}},
            "stopReason": "tool_use",
            "usage": {"inputTokens": 10, "outputTokens": 2, "cacheReadInputTokens": 7, "cacheWriteInputTokens": 3}});
        let text = reply.to_string();
        let reply: ConverseReply = serde_json::from_str(&text).expect("reply parses");
        let out: Value =
            serde_json::from_slice(&from_converse(&reply, "m", "msg_1", read_usage(&reply)))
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

    fn event_frame(out: &mut Vec<u8>, kind: &str, payload: &str) {
        let mut headers = vec![11];
        headers.extend_from_slice(b":event-type");
        headers.extend_from_slice(&[7, 0, kind.len() as u8]);
        headers.extend_from_slice(kind.as_bytes());
        let mut frame = Vec::new();
        frame.extend_from_slice(&((16 + headers.len() + payload.len()) as u32).to_be_bytes());
        frame.extend_from_slice(&(headers.len() as u32).to_be_bytes());
        frame.extend_from_slice(&crc32fast::hash(&frame).to_be_bytes());
        frame.extend_from_slice(&headers);
        frame.extend_from_slice(payload.as_bytes());
        frame.extend_from_slice(&crc32fast::hash(&frame).to_be_bytes());
        out.extend_from_slice(&frame);
    }

    fn sample_stream() -> Vec<u8> {
        let mut wire = Vec::new();
        for (kind, payload) in [
            ("messageStart", r#"{"role":"assistant"}"#),
            (
                "contentBlockDelta",
                r#"{"contentBlockIndex":0,"delta":{"text":"hi"}}"#,
            ),
            ("contentBlockStop", r#"{"contentBlockIndex":0}"#),
            (
                "contentBlockStart",
                r#"{"contentBlockIndex":1,"start":{"toolUse":{"toolUseId":"a","name":"t"}}}"#,
            ),
            (
                "contentBlockDelta",
                r#"{"contentBlockIndex":1,"delta":{"toolUse":{"input":"{\"x\":1}"}}}"#,
            ),
            ("contentBlockStop", r#"{"contentBlockIndex":1}"#),
            ("messageStop", r#"{"stopReason":"tool_use"}"#),
            (
                "metadata",
                r#"{"usage":{"inputTokens":10,"outputTokens":2,"cacheReadInputTokens":7,"cacheWriteInputTokens":3}}"#,
            ),
        ] {
            event_frame(&mut wire, kind, payload);
        }
        wire
    }

    #[test]
    fn stream_translator_turns_frames_split_at_any_byte_into_anthropic_events() {
        let mut translator = StreamTranslator::new("msg_1".into(), "m".into());
        let mut out = Vec::new();
        for piece in sample_stream().chunks(5) {
            assert!(translator.feed(piece, &mut out).is_ok());
        }
        let events: Vec<(String, Value)> = String::from_utf8(out)
            .expect("utf8")
            .split_terminator("\n\n")
            .map(|block| {
                let (name, data) = block.split_once("\ndata: ").expect("event has data");
                (
                    name.trim_start_matches("event: ").to_string(),
                    serde_json::from_str(data).expect("json"),
                )
            })
            .collect();
        let names: Vec<&str> = events.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(
            names,
            [
                "message_start",
                "content_block_start",
                "content_block_delta",
                "content_block_stop",
                "content_block_start",
                "content_block_delta",
                "content_block_stop",
                "message_delta",
                "message_stop"
            ]
        );
        assert!(events
            .iter()
            .all(|(name, data)| data["type"] == name.as_str()));
        assert_eq!(
            events[0].1["message"],
            json!({"id": "msg_1", "type": "message", "role": "assistant", "model": "m", "content": [], "stop_reason": null, "stop_sequence": null, "usage": {"input_tokens": 0, "output_tokens": 0, "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0}})
        );
        assert_eq!(
            events[1].1["content_block"],
            json!({"type": "text", "text": ""})
        );
        assert_eq!(
            events[2].1["delta"],
            json!({"type": "text_delta", "text": "hi"})
        );
        assert_eq!(
            events[4].1,
            json!({"type": "content_block_start", "index": 1, "content_block": {"type": "tool_use", "id": "a", "name": "t", "input": {}}})
        );
        assert_eq!(
            events[5].1["delta"],
            json!({"type": "input_json_delta", "partial_json": "{\"x\":1}"})
        );
        assert_eq!(
            events[7].1,
            json!({"type": "message_delta", "delta": {"stop_reason": "tool_use", "stop_sequence": null}, "usage": {"input_tokens": 10, "output_tokens": 2, "cache_read_input_tokens": 7, "cache_creation_input_tokens": 3}})
        );
        assert!(translator.finished);
        assert_eq!(translator.usage.output, 2);
    }

    #[test]
    fn stream_translator_rejects_a_frame_whose_checksum_does_not_match() {
        let mut wire = sample_stream();
        wire[40] ^= 1;
        let mut translator = StreamTranslator::new("msg_1".into(), "m".into());
        assert!(translator.feed(&wire, &mut Vec::new()).is_err());
        assert!(!translator.finished);
    }
}
