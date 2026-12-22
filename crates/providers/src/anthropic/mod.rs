//! Anthropic provider - chat completions with bidirectional translation.
//!
//! Anthropic's Messages API (`POST /v1/messages`) differs from OpenAI in
//! several ways this module bridges:
//!
//! * auth is `x-api-key` + `anthropic-version` headers, not a bearer token;
//! * `system` prompts are a top-level field, not a message with role `system`;
//! * `max_tokens` is REQUIRED (we default it when the client omits it);
//! * responses are `content` blocks with a `stop_reason` and
//!   `input_tokens`/`output_tokens` usage;
//! * streaming is typed SSE events, translated chunk by chunk in [`stream`]
//!   (bounded state - the response text is never accumulated).

mod stream;

use async_trait::async_trait;
use bytes::Bytes;
use futures::stream::BoxStream;
use lumen_core::{
    ChatChoice, ChatChunk, ChatMessage, ChatProvider, ChatRequest, ChatResponse, EmbeddedJson,
    ImageUrl, MessageContent, ProviderError, Usage,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::fmt;
use tokio_util::sync::CancellationToken;

use self::stream::AnthropicTranslator;
use crate::chat::{items_to_chunks, items_to_sse_bytes, translate_sse_stream, StreamItem};
use crate::http::{open_stream_with_headers, post_json_with_headers};

/// Default Anthropic API base (no version suffix; the path adds `/v1/messages`).
pub(crate) const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";

/// The Anthropic API version header value pinned by this build.
pub(crate) const ANTHROPIC_VERSION: &str = "2023-06-01";

/// Anthropic requires `max_tokens`; used when the client omits it.
const DEFAULT_MAX_TOKENS: u32 = 4096;

/// OpenAI chat fields the Messages API has no equivalent for (issues #72,
/// #91): no sampling seed, no logprobs (nor `top_logprobs`), no logit
/// biasing, no frequency/presence penalties. Rejected (strict) or dropped with
/// a trace (lenient) before any upstream call. `parallel_tool_calls` is NOT
/// here: it maps to `tool_choice.disable_parallel_tool_use` in
/// [`translate_request`]. Nor is `response_format`: its `json_schema` shape
/// maps to structured outputs (`output_config.format`), see
/// [`translate_response_format`]; only the shapes that cannot be expressed
/// are treated as unsupported, by [`check_response_format`].
const UNSUPPORTED_CHAT_FIELDS: &[&str] = &[
    "seed",
    "logprobs",
    "top_logprobs",
    "logit_bias",
    "frequency_penalty",
    "presence_penalty",
    "reasoning_effort",
];

/// An Anthropic chat provider.
pub struct AnthropicProvider {
    client: reqwest::Client,
    provider_name: String,
    base_url: String,
    /// API key sent as `x-api-key`. Redacted from `Debug`; never logged.
    api_key: Option<String>,
    /// When `true`, reject a request that sets an OpenAI field the Messages
    /// API cannot honor ([`UNSUPPORTED_CHAT_FIELDS`]) with a 400 (`LM-1001`)
    /// instead of silently dropping it (issue #72).
    strict: bool,
}

impl AnthropicProvider {
    /// Construct a provider. `base_url` defaults to the public Anthropic API.
    #[must_use]
    pub fn new(
        client: reqwest::Client,
        provider_name: impl Into<String>,
        base_url: Option<String>,
        api_key: Option<String>,
    ) -> Self {
        let base_url = base_url
            .unwrap_or_else(|| DEFAULT_BASE_URL.to_owned())
            .trim_end_matches('/')
            .to_owned();
        Self {
            client,
            provider_name: provider_name.into(),
            base_url,
            api_key,
            strict: false,
        }
    }

    /// Set strict mode: reject (400, `LM-1001`) rather than drop request
    /// fields the Messages API cannot honor (issue #72). Defaults to `false`
    /// (lenient: drop with a `debug!` trace).
    #[must_use]
    pub fn with_strict(mut self, strict: bool) -> Self {
        self.strict = strict;
        self
    }
}

/// Redacted so the API key can never reach a log line via `{:?}`.
impl fmt::Debug for AnthropicProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AnthropicProvider")
            .field("provider_name", &self.provider_name)
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .finish_non_exhaustive()
    }
}

// ---- Wire types ----------------------------------------------------------

#[derive(Serialize)]
struct AnthropicRequest {
    model: String,
    max_tokens: u32,
    messages: Vec<AnthropicMessage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    system: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    top_p: Option<f32>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    stop_sequences: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<AnthropicTool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<serde_json::Value>,
    /// Structured outputs (`{"format": {"type": "json_schema", ...}}`),
    /// translated from OpenAI `response_format: json_schema`.
    #[serde(skip_serializing_if = "Option::is_none")]
    output_config: Option<serde_json::Value>,
    /// Only serialized on the streaming path.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    stream: bool,
}

#[derive(Serialize)]
struct AnthropicMessage {
    role: String,
    /// A plain string, or an array of content blocks (`tool_use`,
    /// `tool_result`) when the OpenAI message carried tool traffic.
    content: serde_json::Value,
}

#[derive(Serialize)]
struct AnthropicTool {
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    input_schema: serde_json::Value,
}

#[derive(Deserialize)]
struct AnthropicResponse {
    #[serde(default)]
    id: String,
    #[serde(default)]
    content: Vec<AnthropicContentBlock>,
    #[serde(default)]
    model: String,
    #[serde(default)]
    stop_reason: Option<String>,
    #[serde(default)]
    usage: AnthropicUsage,
}

#[derive(Deserialize)]
struct AnthropicContentBlock {
    #[serde(rename = "type")]
    block_type: String,
    #[serde(default)]
    text: String,
    // `tool_use` block fields.
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    input: Option<serde_json::Value>,
}

// Field names mirror Anthropic's `usage` JSON keys (serde-bound), so the
// shared `_tokens` postfix is intentional, not a naming smell.
#[allow(clippy::struct_field_names)]
#[derive(Default, Deserialize)]
struct AnthropicUsage {
    #[serde(default)]
    input_tokens: u32,
    #[serde(default)]
    output_tokens: u32,
    /// Prompt tokens written to the cache on this request (cache *write*).
    /// Absent unless the request used prompt caching; `None`, never zero, so
    /// the breakdown is only surfaced when the upstream reported it (issue #99).
    #[serde(default)]
    cache_creation_input_tokens: Option<u32>,
    /// Prompt tokens served from the cache (cache *read*).
    #[serde(default)]
    cache_read_input_tokens: Option<u32>,
}

/// Build the OpenAI-compatible prompt-token breakdown from Anthropic's cache
/// counts, mapping `cache_read_input_tokens` to `cached_tokens` (same read/hit
/// semantics) and keeping `cache_creation_input_tokens` in the distinct
/// `cache_creation_tokens` slot (a write, with no OpenAI equivalent). Returns
/// `None` when neither is reported, so absence stays `None` (ADR 003).
fn anthropic_prompt_details(usage: &AnthropicUsage) -> Option<lumen_core::PromptTokensDetails> {
    if usage.cache_read_input_tokens.is_none() && usage.cache_creation_input_tokens.is_none() {
        return None;
    }
    Some(lumen_core::PromptTokensDetails {
        cached_tokens: usage.cache_read_input_tokens,
        cache_creation_tokens: usage.cache_creation_input_tokens,
    })
}

/// OpenAI-shaped usage from Anthropic's counts (shared with the streaming
/// translator).
///
/// Anthropic's `input_tokens` EXCLUDES cached tokens: "total input tokens in
/// a request is the summation of `input_tokens`,
/// `cache_creation_input_tokens`, and `cache_read_input_tokens`". In OpenAI
/// semantics `prompt_tokens` is that total and `prompt_tokens_details` breaks
/// out a subset of it, so the three are summed here. Reporting `input_tokens`
/// alone made `cached_tokens` exceed `prompt_tokens` and dropped every cached
/// token from the token counters (ADR 003).
pub(super) fn anthropic_usage(
    input_tokens: u32,
    output_tokens: u32,
    prompt_tokens_details: Option<lumen_core::PromptTokensDetails>,
) -> Usage {
    let cached = prompt_tokens_details.map_or(0, |d| {
        d.cached_tokens
            .unwrap_or_default()
            .saturating_add(d.cache_creation_tokens.unwrap_or_default())
    });
    let prompt_tokens = input_tokens.saturating_add(cached);
    Usage {
        prompt_tokens,
        completion_tokens: output_tokens,
        total_tokens: prompt_tokens.saturating_add(output_tokens),
        estimated: None,
        prompt_tokens_details,
        // Anthropic's reasoning-token split is not surfaced.
        completion_tokens_details: None,
    }
}

/// Translate an Anthropic `stop_reason` to an OpenAI `finish_reason`.
///
/// # Errors
/// A retryable upstream error for `schema_enforcement_failed`: the answer
/// does not match the requested schema and must be discarded.
fn map_finish_reason(
    provider: &str,
    stop_reason: Option<&str>,
) -> Result<Option<String>, ProviderError> {
    let Some(reason) = stop_reason else {
        return Ok(None);
    };
    Ok(Some(match reason {
        "end_turn" | "stop_sequence" => "stop".to_owned(),
        "max_tokens" | "model_context_window_exceeded" => "length".to_owned(),
        "tool_use" => "tool_calls".to_owned(),
        "refusal" => "content_filter".to_owned(),
        "schema_enforcement_failed" => {
            return Err(crate::mapping::failed_generation(provider, reason));
        }
        other => crate::mapping::unknown_finish_reason(provider, other),
    }))
}

/// Build the Anthropic request body from an OpenAI-shaped [`ChatRequest`].
/// `stream` is set explicitly by the calling path, never taken from the
/// client's request (the gateway decides which upstream mode it needs).
///
/// # Errors
/// [`EmbeddedJson::arguments`]'s, for the arguments of earlier tool calls:
/// `input` is the object OpenAI's `arguments` holds as a string.
fn translate_request(
    req: &ChatRequest,
    provider: &str,
    stream: bool,
) -> Result<AnthropicRequest, ProviderError> {
    // System messages (and OpenAI `developer` ones, which Anthropic has no
    // role for) are hoisted into the top-level `system` field, in order,
    // joined by blank lines; every other message keeps its role. Tool traffic maps to
    // content blocks: assistant `tool_calls` → `tool_use`, role `tool` →
    // `tool_result` (consecutive tool results merge into one user message,
    // matching Anthropic's role-alternation expectations).
    let mut system_parts: Vec<String> = Vec::new();
    let mut messages: Vec<AnthropicMessage> = Vec::new();
    let mut embedded = EmbeddedJson::new(req, provider);
    for m in &req.messages {
        let text = m
            .content
            .as_ref()
            .map(|c| c.text().into_owned())
            .unwrap_or_default();
        if m.is_system_role() {
            if !text.is_empty() {
                system_parts.push(text);
            }
            continue;
        }
        match m.role.as_str() {
            "tool" => {
                let block = json!({
                    "type": "tool_result",
                    "tool_use_id": m.extra.get("tool_call_id").cloned().unwrap_or_default(),
                    "content": text,
                });
                match messages.last_mut() {
                    // Merge into the previous tool-result user message.
                    Some(prev) if prev.role == "user" && prev.content.is_array() => {
                        if let Some(blocks) = prev.content.as_array_mut() {
                            blocks.push(block);
                        }
                    }
                    _ => messages.push(AnthropicMessage {
                        role: "user".to_owned(),
                        content: serde_json::Value::Array(vec![block]),
                    }),
                }
            }
            "assistant"
                if m.extra
                    .get("tool_calls")
                    .is_some_and(serde_json::Value::is_array) =>
            {
                let mut blocks = Vec::new();
                if !text.is_empty() {
                    blocks.push(json!({ "type": "text", "text": text }));
                }
                if let Some(calls) = m.extra.get("tool_calls").and_then(|v| v.as_array()) {
                    for call in calls {
                        let mut block = json!({
                            "type": "tool_use",
                            "id": call.get("id").cloned().unwrap_or_default(),
                            "name": call.pointer("/function/name").cloned().unwrap_or_default(),
                        });
                        // Moved in: `json!` would copy it.
                        block["input"] = embedded.arguments(call.pointer("/function/arguments"))?;
                        blocks.push(block);
                    }
                }
                messages.push(AnthropicMessage {
                    role: "assistant".to_owned(),
                    content: serde_json::Value::Array(blocks),
                });
            }
            role => messages.push(AnthropicMessage {
                role: role.to_owned(),
                content: anthropic_content(m.content.as_ref(), &text),
            }),
        }
    }

    let stop_sequences = req
        .stop
        .as_ref()
        .map(collect_stop_sequences)
        .unwrap_or_default();

    let tools = translate_tools(req);
    let tool_choice = request_tool_choice(req, !tools.is_empty());

    Ok(AnthropicRequest {
        model: req.model.clone(),
        max_tokens: req.effective_max_tokens().unwrap_or(DEFAULT_MAX_TOKENS),
        messages,
        system: if system_parts.is_empty() {
            None
        } else {
            Some(system_parts.join("\n\n"))
        },
        temperature: effective_temperature(req),
        top_p: effective_top_p(req),
        stop_sequences,
        tools,
        tool_choice,
        output_config: req
            .extra
            .get("response_format")
            .and_then(translate_response_format),
        stream,
    })
}

/// The `temperature` to send: none for a model that takes no sampling
/// parameter ([`refuses_sampling`]), else at most 1 (OpenAI's range goes to
/// 2, the Messages API answers 400 above 1).
fn effective_temperature(req: &ChatRequest) -> Option<f32> {
    let temperature = req.temperature?;
    if refuses_sampling(&req.model) {
        tracing::debug!("anthropic chat: this model takes no `temperature`; dropped");
        return None;
    }
    if temperature > 1.0 {
        tracing::debug!("anthropic chat: `temperature` above 1 sent as 1");
        return Some(1.0);
    }
    Some(temperature)
}

/// Whether a Claude model refuses sampling parameters: every model from
/// version 4.7 on answers 400 to a `temperature` or `top_p` other than the
/// default. The version is read from the id (`claude-<family>-<major>` with
/// an optional `-<minor>` and date); an id of another shape, such as a proxy's
/// alias or `claude-3-5-sonnet-20241022`, does not match.
fn refuses_sampling(model: &str) -> bool {
    let Some((_, rest)) = model.rsplit_once("claude-") else {
        return false;
    };
    let mut parts = rest.split(['-', '@', ':']);
    let is_family = parts
        .next()
        .is_some_and(|f| !f.is_empty() && f.bytes().all(|b| b.is_ascii_lowercase()));
    // Longer numbers are release dates.
    let mut version = parts.map_while(|p| p.parse::<u32>().ok().filter(|_| p.len() <= 2));
    let Some(major) = version.next().filter(|_| is_family) else {
        return false;
    };
    (major, version.next().unwrap_or(0)) >= (4, 7)
}

/// Pre-flight for sampling parameters the model cannot honour, following the
/// same strict rule as any unsupported field. The lenient drop happens in
/// [`effective_temperature`] and [`effective_top_p`].
fn check_sampling(provider: &str, strict: bool, req: &ChatRequest) -> Result<(), ProviderError> {
    if !strict {
        return Ok(());
    }
    // 1 is the default of both.
    let set = |value: Option<f32>| value.is_some_and(|v| (v - 1.0).abs() > f32::EPSILON);
    let refused = refuses_sampling(&req.model);
    let field = if refused && set(req.temperature) {
        "temperature"
    } else if refused && set(req.top_p) {
        "top_p"
    } else if req.temperature.is_some_and(|t| t > 1.0) {
        return Err(ProviderError::UnsupportedInput {
            provider: provider.to_owned(),
            reason: "a `temperature` above 1".to_owned(),
        });
    } else {
        return Ok(());
    };
    Err(ProviderError::UnsupportedField {
        provider: provider.to_owned(),
        field: field.to_owned(),
    })
}

/// The `top_p` to send. Current Claude models accept `temperature` or `top_p`
/// but not both, and answer 400 to a request carrying the pair, which OpenAI
/// clients send routinely. When both are set `temperature` wins and `top_p`
/// is dropped (traced), rather than turning a working OpenAI request into an
/// upstream error.
///
/// Dropped too for a model that takes no sampling parameter
/// ([`refuses_sampling`]).
fn effective_top_p(req: &ChatRequest) -> Option<f32> {
    if req.top_p.is_some() && refuses_sampling(&req.model) {
        tracing::debug!("anthropic chat: this model takes no `top_p`; dropped");
        return None;
    }
    if req.temperature.is_some() && req.top_p.is_some() {
        tracing::debug!(
            "anthropic chat: `temperature` and `top_p` are both set; dropping `top_p` \
             (the Messages API accepts only one of them)"
        );
        return None;
    }
    req.top_p
}

/// Build an Anthropic message `content`: a plain string when there are no
/// images, else an array of `text`/`image` blocks (order preserved).
fn anthropic_content(content: Option<&MessageContent>, text: &str) -> serde_json::Value {
    match content {
        Some(MessageContent::Parts(parts)) if parts.iter().any(|p| p.image_url.is_some()) => {
            let mut blocks = Vec::with_capacity(parts.len());
            for p in parts {
                if let Some(img) = &p.image_url {
                    blocks.push(anthropic_image_block(img));
                } else if p.kind == "text" {
                    if let Some(t) = &p.text {
                        blocks.push(json!({ "type": "text", "text": t }));
                    }
                }
            }
            serde_json::Value::Array(blocks)
        }
        // No images (string, text-only parts, or none): a plain string.
        _ => serde_json::Value::String(text.to_owned()),
    }
}

/// Translate one OpenAI `image_url` into an Anthropic image source block.
/// An `anthropic-file:<file_id>` reference (issue #12) becomes a `file`
/// source pointing at a pre-uploaded Files API object; `data:` URIs become a
/// `base64` source; remote URLs a `url` source (Anthropic fetches it). The
/// gateway never fetches the URL itself. A mismatched provider-native
/// reference (e.g. a Gemini `gs://` URI reaching this path via a fallback
/// chain) falls through to the `url` source, same as any other opaque
/// string - the resolved primary's pre-flight (`LM-2008`) is what makes the
/// common case an honest 400 rather than a confusing upstream error.
fn anthropic_image_block(image: &ImageUrl) -> serde_json::Value {
    if let Some(file_id) = image.anthropic_file_id() {
        json!({
            "type": "image",
            "source": { "type": "file", "file_id": file_id },
        })
    } else if let Some(data) = image.as_data_uri() {
        json!({
            "type": "image",
            "source": { "type": "base64", "media_type": data.media_type, "data": data.base64_data },
        })
    } else {
        json!({
            "type": "image",
            "source": { "type": "url", "url": image.url },
        })
    }
}

/// The Anthropic `tool_choice` for a request: the translated OpenAI
/// `tool_choice`, plus `parallel_tool_calls: false` mapped to
/// `disable_parallel_tool_use: true` (issue #72). `true` is the upstream
/// default on both sides, so it needs no wire field. Only meaningful
/// alongside tools, and never on `{"type": "none"}` (no tool may be called
/// at all there).
fn request_tool_choice(req: &ChatRequest, has_tools: bool) -> Option<serde_json::Value> {
    let mut tool_choice = req.extra.get("tool_choice").and_then(translate_tool_choice);
    if req
        .extra
        .get("parallel_tool_calls")
        .and_then(serde_json::Value::as_bool)
        == Some(false)
        && has_tools
    {
        let choice = tool_choice.get_or_insert_with(|| json!({ "type": "auto" }));
        if choice.get("type").and_then(|v| v.as_str()) != Some("none") {
            if let Some(obj) = choice.as_object_mut() {
                obj.insert("disable_parallel_tool_use".to_owned(), json!(true));
            }
        }
    }
    tool_choice
}

/// OpenAI `response_format` -> Anthropic `output_config` (structured outputs).
///
/// Only `{"type": "json_schema", "json_schema": {"schema": ...}}` has a
/// Messages API equivalent: `{"format": {"type": "json_schema", "schema":
/// ...}}`, with the schema adapted by [`anthropic_schema`]. `text` is the
/// default (nothing to send); `json_object` (schema-less JSON mode), a
/// `json_schema` without a schema or with a schema [`anthropic_schema`]
/// cannot express, and unknown shapes map to nothing, and
/// [`check_response_format`] reports them as unsupported.
fn translate_response_format(format: &serde_json::Value) -> Option<serde_json::Value> {
    if format.get("type").and_then(serde_json::Value::as_str) != Some("json_schema") {
        return None;
    }
    let schema = format.pointer("/json_schema/schema")?;
    if !schema.is_object() {
        return None;
    }
    Some(json!({
        "format": { "type": "json_schema", "schema": anthropic_schema(schema)? }
    }))
}

/// Pre-flight for `response_format`: a shape [`translate_response_format`]
/// cannot express is handled like every other unsupported field (strict:
/// 400 `LM-1001` before any upstream call; lenient: dropped with a trace).
/// `null`, `text` and a `json_schema` carrying a schema pass.
fn check_response_format(
    provider: &str,
    strict: bool,
    extra: &serde_json::Map<String, serde_json::Value>,
) -> Result<(), ProviderError> {
    let Some(format) = extra.get("response_format").filter(|v| !v.is_null()) else {
        return Ok(());
    };
    let is_text = format.get("type").and_then(serde_json::Value::as_str) == Some("text");
    if is_text || translate_response_format(format).is_some() {
        return Ok(());
    }
    crate::mapping::check_unsupported_chat_fields(provider, strict, extra, &["response_format"])
}

/// Schema keywords structured outputs rejects with a 400 (numeric and string
/// length constraints, and upper bounds on arrays). OpenAI's non-strict
/// `json_schema` mode accepts them, so the gateway drops them rather than
/// turn a working OpenAI request into an upstream error; the output still
/// follows every structural constraint.
const UNSUPPORTED_SCHEMA_KEYWORDS: &[&str] = &[
    "minimum",
    "maximum",
    "exclusiveMinimum",
    "exclusiveMaximum",
    "multipleOf",
    "minLength",
    "maxLength",
    "maxItems",
];

/// Adapt an OpenAI JSON schema to what Anthropic structured outputs accept:
/// every object schema gets `additionalProperties: false` (the only value
/// allowed there, and what OpenAI's strict mode already requires),
/// [`UNSUPPORTED_SCHEMA_KEYWORDS`] are dropped, `minItems` is kept only at 0
/// or 1, and `oneOf` (not accepted) becomes `anyOf`. Applied recursively to
/// subschemas (`properties`, `items`, `prefixItems`, `anyOf`/`allOf`/`oneOf`,
/// `$defs`/`definitions`, `not`, `if`/`then`/`else`, ...); property *names*
/// are never touched.
///
/// `None` when the schema has a shape structured outputs cannot express
/// without changing its meaning: a free-form object or map (an object schema
/// with no `properties` whose `additionalProperties` is not `false`, which
/// closing would turn into "only `{}`"), or `oneOf` next to `anyOf`. The
/// caller then treats `response_format` as unsupported.
fn anthropic_schema(schema: &serde_json::Value) -> Option<serde_json::Value> {
    let Some(obj) = schema.as_object() else {
        return Some(schema.clone());
    };
    let is_object = obj.get("type").is_some_and(|t| match t {
        serde_json::Value::String(s) => s == "object",
        serde_json::Value::Array(types) => types.iter().any(|t| t == "object"),
        _ => false,
    }) || obj.contains_key("properties");
    let closed = obj.get("additionalProperties") == Some(&json!(false));
    if is_object && !obj.contains_key("properties") && !closed {
        return None;
    }
    if obj.contains_key("oneOf") && obj.contains_key("anyOf") {
        return None;
    }
    let mut out = serde_json::Map::with_capacity(obj.len() + 1);
    for (key, value) in obj {
        let key = key.as_str();
        if UNSUPPORTED_SCHEMA_KEYWORDS.contains(&key)
            || (key == "minItems" && value.as_u64().is_some_and(|n| n > 1))
        {
            continue;
        }
        let adapted = match key {
            "properties" | "$defs" | "definitions" | "patternProperties" | "dependentSchemas" => {
                adapt_schema_map(value)?
            }
            "items" | "not" | "additionalItems" | "if" | "then" | "else" | "prefixItems"
            | "anyOf" | "allOf" | "oneOf" => match value {
                serde_json::Value::Array(list) => serde_json::Value::Array(
                    list.iter().map(anthropic_schema).collect::<Option<_>>()?,
                ),
                single => anthropic_schema(single)?,
            },
            _ => value.clone(),
        };
        let key = if key == "oneOf" { "anyOf" } else { key };
        out.insert(key.to_owned(), adapted);
    }
    if is_object {
        out.insert("additionalProperties".to_owned(), json!(false));
    }
    Some(serde_json::Value::Object(out))
}

/// [`anthropic_schema`] over every value of a name -> subschema map.
fn adapt_schema_map(value: &serde_json::Value) -> Option<serde_json::Value> {
    match value {
        serde_json::Value::Object(map) => map
            .iter()
            .map(|(name, sub)| Some((name.clone(), anthropic_schema(sub)?)))
            .collect::<Option<serde_json::Map<_, _>>>()
            .map(serde_json::Value::Object),
        other => Some(other.clone()),
    }
}

/// OpenAI `tools` (`{type: "function", function: {name, description,
/// parameters}}`) → Anthropic `tools` (`{name, description, input_schema}`).
/// Non-function entries are skipped.
fn translate_tools(req: &ChatRequest) -> Vec<AnthropicTool> {
    let Some(tools) = req.extra.get("tools").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    tools
        .iter()
        .filter_map(|tool| {
            let function = tool.get("function")?;
            Some(AnthropicTool {
                name: function.get("name")?.as_str()?.to_owned(),
                description: function
                    .get("description")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned),
                input_schema: function
                    .get("parameters")
                    .cloned()
                    .unwrap_or_else(|| json!({ "type": "object" })),
            })
        })
        .collect()
}

/// OpenAI `tool_choice` → Anthropic `tool_choice`. Unknown shapes are dropped
/// (the upstream default, `auto`, applies) rather than guessed.
fn translate_tool_choice(choice: &serde_json::Value) -> Option<serde_json::Value> {
    match choice {
        serde_json::Value::String(s) => match s.as_str() {
            "auto" => Some(json!({ "type": "auto" })),
            "required" => Some(json!({ "type": "any" })),
            "none" => Some(json!({ "type": "none" })),
            _ => None,
        },
        serde_json::Value::Object(_) => choice
            .pointer("/function/name")
            .and_then(|v| v.as_str())
            .map(|name| json!({ "type": "tool", "name": name })),
        _ => None,
    }
}

/// OpenAI `stop` is a string or array of strings; normalise to a list.
fn collect_stop_sequences(stop: &serde_json::Value) -> Vec<String> {
    match stop {
        serde_json::Value::String(s) => vec![s.clone()],
        serde_json::Value::Array(items) => items
            .iter()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect(),
        _ => Vec::new(),
    }
}

/// Build an OpenAI-shaped [`ChatResponse`] from an Anthropic response.
///
/// # Errors
/// [`map_finish_reason`]'s.
fn translate_response(
    resp: AnthropicResponse,
    requested_model: &str,
    provider_name: &str,
) -> Result<ChatResponse, ProviderError> {
    let usage = anthropic_usage(
        resp.usage.input_tokens,
        resp.usage.output_tokens,
        anthropic_prompt_details(&resp.usage),
    );
    let finish_reason = map_finish_reason(provider_name, resp.stop_reason.as_deref())
        .inspect_err(|_| crate::chat::note_failed_usage(&usage))?;
    let mut content = String::new();
    let mut tool_calls: Vec<serde_json::Value> = Vec::new();
    for block in resp.content {
        match block.block_type.as_str() {
            "text" => content.push_str(&block.text),
            "tool_use" => tool_calls.push(json!({
                "id": block.id,
                "type": "function",
                "function": {
                    "name": block.name,
                    // OpenAI carries arguments as a JSON string.
                    "arguments": block.input.unwrap_or_else(|| json!({})).to_string(),
                },
            })),
            _ => {}
        }
    }

    let mut extra = serde_json::Map::new();
    if !tool_calls.is_empty() {
        extra.insert(
            "tool_calls".to_owned(),
            serde_json::Value::Array(tool_calls),
        );
    }
    // OpenAI uses `content: null` for pure tool-call messages.
    let content = if content.is_empty() && !extra.is_empty() {
        None
    } else {
        Some(MessageContent::Text(content))
    };

    let model = if resp.model.is_empty() {
        requested_model.to_owned()
    } else {
        resp.model
    };

    Ok(ChatResponse {
        id: resp.id,
        object: "chat.completion".to_owned(),
        created: crate::mapping::unix_timestamp(), // Anthropic returns no creation time.
        model,
        choices: vec![ChatChoice {
            index: 0,
            message: ChatMessage {
                role: "assistant".to_owned(),
                content,
                name: None,
                extra,
            },
            finish_reason,
        }],
        usage: Some(usage),
        extra: serde_json::Map::new(),
    })
}

/// Fuzz-only shims over the private translation functions above.
///
/// `cargo fuzz` builds the whole dependency graph (including this crate)
/// with `--cfg fuzzing` set, so these functions compile only under
/// `cargo +nightly fuzz run ...` and add nothing to normal builds (`cargo
/// build`/`clippy`/`test` never set this cfg). This is the least invasive
/// way to reach `translate_request`/`translate_response`: no visibility
/// changes to the wire types (`AnthropicRequest`/`AnthropicResponse` stay
/// private), no new public API surface outside fuzzing builds.
#[cfg(fuzzing)]
pub mod fuzzing {
    use super::{translate_request, translate_response, AnthropicResponse};
    use lumen_core::ChatRequest;

    /// Translate an arbitrary `ChatRequest` and serialize the result; must
    /// never panic regardless of message shape, tool traffic, or `extra`.
    pub fn fuzz_translate_request(req: &ChatRequest, stream: bool) {
        if let Ok(translated) = translate_request(req, "fuzz", stream) {
            let _ = serde_json::to_vec(&translated);
        }
    }

    /// Deserialize arbitrary bytes as an Anthropic response and translate
    /// whatever parses; must never panic on malformed or adversarial input.
    pub fn fuzz_translate_response(data: &[u8], requested_model: &str) {
        if let Ok(resp) = serde_json::from_slice::<AnthropicResponse>(data) {
            let _ = translate_response(resp, requested_model, "fuzz");
        }
    }
}

impl AnthropicProvider {
    /// Open the upstream stream and translate its events (shared by both
    /// streaming trait methods).
    async fn open_translated_stream(
        &self,
        req: ChatRequest,
        cancel: CancellationToken,
    ) -> Result<BoxStream<'static, Result<StreamItem, ProviderError>>, ProviderError> {
        crate::mapping::check_chat_request(
            &self.provider_name,
            self.strict,
            &req,
            UNSUPPORTED_CHAT_FIELDS,
            crate::mapping::is_plain_turn,
        )?;
        check_response_format(&self.provider_name, self.strict, &req.extra)?;
        check_sampling(&self.provider_name, self.strict, &req)?;
        let url = format!("{}/v1/messages", self.base_url);
        let body = translate_request(&req, &self.provider_name, true)?;
        let headers = [
            ("x-api-key", self.api_key.as_deref().unwrap_or("")),
            ("anthropic-version", ANTHROPIC_VERSION),
        ];

        let bytes = open_stream_with_headers(
            &self.client,
            &url,
            &body,
            &headers,
            &self.provider_name,
            &cancel,
        )
        .await?;
        Ok(translate_sse_stream(
            bytes,
            AnthropicTranslator::new(&req.model, &self.provider_name),
        ))
    }
}

#[async_trait]
impl ChatProvider for AnthropicProvider {
    async fn chat(
        &self,
        req: ChatRequest,
        cancel: CancellationToken,
    ) -> Result<ChatResponse, ProviderError> {
        crate::mapping::check_chat_request(
            &self.provider_name,
            self.strict,
            &req,
            UNSUPPORTED_CHAT_FIELDS,
            crate::mapping::is_plain_turn,
        )?;
        check_response_format(&self.provider_name, self.strict, &req.extra)?;
        check_sampling(&self.provider_name, self.strict, &req)?;
        let url = format!("{}/v1/messages", self.base_url);
        let body = translate_request(&req, &self.provider_name, false)?;
        let headers = [
            ("x-api-key", self.api_key.as_deref().unwrap_or("")),
            ("anthropic-version", ANTHROPIC_VERSION),
        ];

        let bytes = post_json_with_headers(
            &self.client,
            &url,
            &body,
            &headers,
            &self.provider_name,
            &cancel,
        )
        .await?;

        let parsed: AnthropicResponse = serde_json::from_slice(&bytes)
            .map_err(|e| ProviderError::Translation(format!("anthropic response: {e}")))?;
        translate_response(parsed, &req.model, &self.provider_name)
    }

    async fn chat_stream(
        &self,
        req: ChatRequest,
        cancel: CancellationToken,
    ) -> Result<BoxStream<'static, Result<ChatChunk, ProviderError>>, ProviderError> {
        let items = self.open_translated_stream(req, cancel).await?;
        Ok(items_to_chunks(items))
    }

    /// Event-by-event translation to OpenAI SSE frames. `data: [DONE]` is
    /// emitted only on a genuine upstream `message_stop`, so a mid-stream
    /// upstream death surfaces as a missing terminator (LM-3010 downstream).
    async fn chat_stream_bytes(
        &self,
        req: ChatRequest,
        cancel: CancellationToken,
    ) -> Result<BoxStream<'static, Result<Bytes, ProviderError>>, ProviderError> {
        let items = self.open_translated_stream(req, cancel).await?;
        Ok(items_to_sse_bytes(items))
    }

    /// Anthropic is the only provider that can resolve its own Files API
    /// `file_id` references (issue #12); a mismatch is caught pre-flight
    /// with `LM-2008`.
    fn accepts_anthropic_file_id(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn msg(role: &str, content: &str) -> ChatMessage {
        ChatMessage {
            role: role.to_owned(),
            content: Some(MessageContent::Text(content.to_owned())),
            name: None,
            extra: serde_json::Map::new(),
        }
    }

    fn text_block(text: &str) -> AnthropicContentBlock {
        AnthropicContentBlock {
            block_type: "text".to_owned(),
            text: text.to_owned(),
            id: String::new(),
            name: String::new(),
            input: None,
        }
    }

    #[test]
    fn request_hoists_system_and_defaults_max_tokens() {
        let req = ChatRequest {
            model: "claude-x".to_owned(),
            messages: vec![
                msg("system", "be brief"),
                msg("user", "hi"),
                msg("system", "also polite"),
            ],
            temperature: Some(0.5),
            top_p: None,
            max_tokens: None,
            n: None,
            stop: Some(json!(["STOP"])),
            stream: false,
            extra: serde_json::Map::new(),
        };
        let out = translate_request(&req, "p", false).unwrap();
        assert_eq!(out.max_tokens, DEFAULT_MAX_TOKENS);
        assert!(!out.stream);
        assert_eq!(out.system.as_deref(), Some("be brief\n\nalso polite"));
        // Only the non-system message survives in `messages`.
        assert_eq!(out.messages.len(), 1);
        assert_eq!(out.messages[0].role, "user");
        assert_eq!(out.stop_sequences, vec!["STOP".to_owned()]);
        assert_eq!(out.temperature, Some(0.5));
    }

    /// OpenAI's `developer` role (sent by Meilisearch chat for non-legacy
    /// models) is instructions: it must reach Anthropic's top-level `system`,
    /// never `messages`, where Anthropic rejects it with a 400.
    #[test]
    fn developer_message_is_hoisted_into_system() {
        let req = ChatRequest {
            model: "claude-x".to_owned(),
            messages: vec![msg("developer", "answer in French"), msg("user", "hi")],
            temperature: None,
            top_p: None,
            max_tokens: None,
            n: None,
            stop: None,
            stream: false,
            extra: serde_json::Map::new(),
        };
        let out = translate_request(&req, "p", false).unwrap();
        assert_eq!(out.system.as_deref(), Some("answer in French"));
        assert_eq!(out.messages.len(), 1);
        assert_eq!(out.messages[0].role, "user");
    }

    #[test]
    fn mixed_system_and_developer_messages_join_in_order() {
        let req = ChatRequest {
            model: "claude-x".to_owned(),
            messages: vec![
                msg("system", "one"),
                msg("developer", "two"),
                msg("user", "hi"),
                msg("developer", "three"),
                msg("system", "four"),
            ],
            temperature: None,
            top_p: None,
            max_tokens: None,
            n: None,
            stop: None,
            stream: false,
            extra: serde_json::Map::new(),
        };
        let out = translate_request(&req, "p", false).unwrap();
        assert_eq!(out.system.as_deref(), Some("one\n\ntwo\n\nthree\n\nfour"));
        let roles: Vec<&str> = out.messages.iter().map(|m| m.role.as_str()).collect();
        assert_eq!(roles, ["user"]);
    }

    #[test]
    fn response_concatenates_text_blocks_and_maps_stop_reason() {
        let resp = AnthropicResponse {
            id: "msg_1".to_owned(),
            content: vec![text_block("Hello "), text_block("world")],
            model: "claude-x".to_owned(),
            stop_reason: Some("max_tokens".to_owned()),
            usage: AnthropicUsage {
                input_tokens: 10,
                output_tokens: 5,
                ..Default::default()
            },
        };
        let out = translate_response(resp, "claude-x", "anthropic").unwrap();
        assert_eq!(out.object, "chat.completion");
        assert_eq!(
            out.choices[0]
                .message
                .content
                .as_ref()
                .map(|c| c.text().into_owned()),
            Some("Hello world".to_owned())
        );
        assert_eq!(out.choices[0].finish_reason.as_deref(), Some("length"));
        let usage = out.usage.unwrap();
        assert_eq!(usage.prompt_tokens, 10);
        assert_eq!(usage.completion_tokens, 5);
        assert_eq!(usage.total_tokens, 15);
        // No cache fields upstream: the breakdown stays absent (issue #99).
        assert!(usage.prompt_tokens_details.is_none());
        assert_eq!(usage.cached_tokens(), None);
        assert_eq!(usage.cache_write_tokens(), None);
    }

    /// Issue #99: Anthropic's `cache_read_input_tokens` maps to the
    /// OpenAI-compatible `cached_tokens`, and `cache_creation_input_tokens`
    /// stays in the distinct `cache_creation_tokens` (write) slot.
    #[test]
    fn response_surfaces_anthropic_cache_token_breakdown() {
        let resp = AnthropicResponse {
            id: "msg_c".to_owned(),
            content: vec![text_block("hi")],
            model: "claude-x".to_owned(),
            stop_reason: Some("end_turn".to_owned()),
            usage: AnthropicUsage {
                input_tokens: 12,
                output_tokens: 3,
                cache_creation_input_tokens: Some(20),
                cache_read_input_tokens: Some(80),
            },
        };
        let out = translate_response(resp, "claude-x", "anthropic").unwrap();
        let usage = out.usage.unwrap();
        assert_eq!(usage.cached_tokens(), Some(80));
        assert_eq!(usage.cache_write_tokens(), Some(20));
        // OpenAI semantics: cached tokens are a SUBSET of prompt tokens, while
        // Anthropic's `input_tokens` (12) excludes them: 12 + 80 + 20.
        assert_eq!(usage.prompt_tokens, 112);
        assert_eq!(usage.completion_tokens, 3);
        assert_eq!(usage.total_tokens, 115);
        // Serializes in the OpenAI-compatible nested shape.
        let body = serde_json::to_value(usage).unwrap();
        assert_eq!(body["prompt_tokens_details"]["cached_tokens"], 80);
        assert_eq!(body["prompt_tokens_details"]["cache_creation_tokens"], 20);
    }

    /// A response reporting only a cache *read* (no write) surfaces just
    /// `cached_tokens`, leaving the write slot absent.
    #[test]
    fn response_with_only_cache_read_omits_the_write_slot() {
        let resp = AnthropicResponse {
            id: "msg_r".to_owned(),
            content: vec![text_block("hi")],
            model: "claude-x".to_owned(),
            stop_reason: Some("end_turn".to_owned()),
            usage: AnthropicUsage {
                input_tokens: 5,
                output_tokens: 1,
                cache_creation_input_tokens: None,
                cache_read_input_tokens: Some(64),
            },
        };
        let out = translate_response(resp, "claude-x", "anthropic").unwrap();
        let usage = out.usage.unwrap();
        assert_eq!(usage.cached_tokens(), Some(64));
        assert_eq!(usage.cache_write_tokens(), None);
        assert_eq!(usage.prompt_tokens, 69);
        assert_eq!(usage.total_tokens, 70);
        let body = serde_json::to_value(usage).unwrap();
        assert_eq!(body["prompt_tokens_details"]["cached_tokens"], 64);
        assert!(body["prompt_tokens_details"]
            .get("cache_creation_tokens")
            .is_none());
    }

    /// Anthropic responses carry no creation time; the gateway must stamp a
    /// real unix timestamp instead of the historical hardcoded `0`.
    #[test]
    fn response_created_is_a_real_unix_timestamp_not_zero() {
        let resp = AnthropicResponse {
            id: "msg_1".to_owned(),
            content: vec![text_block("hi")],
            model: "claude-x".to_owned(),
            stop_reason: Some("end_turn".to_owned()),
            usage: AnthropicUsage {
                input_tokens: 1,
                output_tokens: 1,
                ..Default::default()
            },
        };
        let out = translate_response(resp, "claude-x", "anthropic").unwrap();
        // Sanity-bound against a fixed past instant (2024-01-01 UTC) rather
        // than pinning an exact wall-clock value.
        assert!(out.created > 1_704_067_200);
    }

    /// Criterion 3: an OpenAI request WITH tools translates to the exact
    /// expected Anthropic JSON (request side).
    #[test]
    fn request_with_tools_matches_expected_anthropic_json_exactly() {
        let mut assistant_extra = serde_json::Map::new();
        assistant_extra.insert(
            "tool_calls".to_owned(),
            json!([{
                "id": "call_1",
                "type": "function",
                "function": { "name": "get_weather", "arguments": "{\"city\":\"Paris\"}" }
            }]),
        );
        let mut tool_extra = serde_json::Map::new();
        tool_extra.insert("tool_call_id".to_owned(), json!("call_1"));

        let mut extra = serde_json::Map::new();
        extra.insert(
            "tools".to_owned(),
            json!([{
                "type": "function",
                "function": {
                    "name": "get_weather",
                    "description": "Weather lookup",
                    "parameters": {
                        "type": "object",
                        "properties": { "city": { "type": "string" } },
                        "required": ["city"]
                    }
                }
            }]),
        );
        extra.insert("tool_choice".to_owned(), json!("auto"));

        let req = ChatRequest {
            model: "claude-x".to_owned(),
            messages: vec![
                msg("system", "be brief"),
                msg("user", "weather in Paris?"),
                ChatMessage {
                    role: "assistant".to_owned(),
                    content: None,
                    name: None,
                    extra: assistant_extra,
                },
                ChatMessage {
                    role: "tool".to_owned(),
                    content: Some(MessageContent::Text("18°C, sunny".to_owned())),
                    name: None,
                    extra: tool_extra,
                },
            ],
            temperature: None,
            top_p: None,
            max_tokens: Some(1024),
            n: None,
            stop: None,
            stream: false,
            extra,
        };

        let out = serde_json::to_value(translate_request(&req, "p", false).unwrap()).unwrap();
        assert_eq!(
            out,
            json!({
                "model": "claude-x",
                "max_tokens": 1024,
                "system": "be brief",
                "messages": [
                    { "role": "user", "content": "weather in Paris?" },
                    { "role": "assistant", "content": [{
                        "type": "tool_use",
                        "id": "call_1",
                        "name": "get_weather",
                        "input": { "city": "Paris" }
                    }] },
                    { "role": "user", "content": [{
                        "type": "tool_result",
                        "tool_use_id": "call_1",
                        "content": "18°C, sunny"
                    }] }
                ],
                "tools": [{
                    "name": "get_weather",
                    "description": "Weather lookup",
                    "input_schema": {
                        "type": "object",
                        "properties": { "city": { "type": "string" } },
                        "required": ["city"]
                    }
                }],
                "tool_choice": { "type": "auto" }
            })
        );
    }

    #[test]
    fn consecutive_tool_results_merge_into_one_user_message() {
        let tool_msg = |id: &str, text: &str| {
            let mut extra = serde_json::Map::new();
            extra.insert("tool_call_id".to_owned(), json!(id));
            ChatMessage {
                role: "tool".to_owned(),
                content: Some(MessageContent::Text(text.to_owned())),
                name: None,
                extra,
            }
        };
        let req = ChatRequest {
            model: "claude-x".to_owned(),
            messages: vec![
                msg("user", "two lookups please"),
                tool_msg("call_1", "a"),
                tool_msg("call_2", "b"),
            ],
            temperature: None,
            top_p: None,
            max_tokens: Some(64),
            n: None,
            stop: None,
            stream: false,
            extra: serde_json::Map::new(),
        };
        let out = translate_request(&req, "p", false).unwrap();
        // user text + ONE merged tool-result user message with two blocks.
        assert_eq!(out.messages.len(), 2);
        let blocks = out.messages[1].content.as_array().unwrap();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0]["tool_use_id"], "call_1");
        assert_eq!(blocks[1]["tool_use_id"], "call_2");
    }

    #[test]
    fn tool_choice_variants_map_to_anthropic_shapes() {
        assert_eq!(
            translate_tool_choice(&json!("required")),
            Some(json!({ "type": "any" }))
        );
        assert_eq!(
            translate_tool_choice(&json!("none")),
            Some(json!({ "type": "none" }))
        );
        assert_eq!(
            translate_tool_choice(&json!({
                "type": "function", "function": { "name": "f" }
            })),
            Some(json!({ "type": "tool", "name": "f" }))
        );
        // Unknown shapes are dropped, not guessed.
        assert_eq!(translate_tool_choice(&json!(42)), None);
    }

    /// Criterion 3 (response side): `tool_use` blocks come back as OpenAI
    /// `tool_calls`, with `arguments` re-encoded as a JSON string.
    #[test]
    fn response_tool_use_blocks_become_openai_tool_calls() {
        let resp = AnthropicResponse {
            id: "msg_2".to_owned(),
            content: vec![AnthropicContentBlock {
                block_type: "tool_use".to_owned(),
                text: String::new(),
                id: "toolu_7".to_owned(),
                name: "get_weather".to_owned(),
                input: Some(json!({ "city": "Paris" })),
            }],
            model: "claude-x".to_owned(),
            stop_reason: Some("tool_use".to_owned()),
            usage: AnthropicUsage {
                input_tokens: 4,
                output_tokens: 2,
                ..Default::default()
            },
        };
        let out = translate_response(resp, "claude-x", "anthropic").unwrap();
        let message = &out.choices[0].message;
        // Pure tool-call message: content is null, tool_calls carry the call.
        assert_eq!(message.content, None);
        let calls = message.extra["tool_calls"].as_array().unwrap();
        assert_eq!(calls[0]["id"], "toolu_7");
        assert_eq!(calls[0]["function"]["name"], "get_weather");
        assert_eq!(
            calls[0]["function"]["arguments"],
            json!({ "city": "Paris" }).to_string()
        );
        assert_eq!(out.choices[0].finish_reason.as_deref(), Some("tool_calls"));
    }

    #[test]
    fn finish_reason_mapping_covers_known_values() {
        let map = |r| map_finish_reason("anthropic", Some(r));
        for (reason, expected) in [
            ("end_turn", "stop"),
            ("stop_sequence", "stop"),
            ("tool_use", "tool_calls"),
            ("max_tokens", "length"),
            ("model_context_window_exceeded", "length"),
            ("refusal", "content_filter"),
            ("pause_turn", "stop"),
        ] {
            assert_eq!(map(reason).unwrap().as_deref(), Some(expected), "{reason}");
        }
        assert!(map("schema_enforcement_failed").is_err());
        assert_eq!(map_finish_reason("anthropic", None).unwrap(), None);
    }

    #[test]
    fn data_uri_image_becomes_a_base64_source_block() {
        use lumen_core::{ChatMessage, ChatRequest, ContentPart, ImageUrl, MessageContent};
        let req = ChatRequest {
            model: "claude".to_owned(),
            messages: vec![ChatMessage {
                role: "user".to_owned(),
                content: Some(MessageContent::Parts(vec![
                    ContentPart {
                        kind: "text".to_owned(),
                        text: Some("describe".to_owned()),
                        image_url: None,
                        extra: serde_json::Map::new(),
                    },
                    ContentPart {
                        kind: "image_url".to_owned(),
                        text: None,
                        image_url: Some(ImageUrl {
                            url: "data:image/png;base64,AAAA".to_owned(),
                            detail: None,
                        }),
                        extra: serde_json::Map::new(),
                    },
                ])),
                name: None,
                extra: serde_json::Map::new(),
            }],
            temperature: None,
            top_p: None,
            max_tokens: None,
            n: None,
            stop: None,
            stream: false,
            extra: serde_json::Map::new(),
        };
        let body = serde_json::to_value(translate_request(&req, "p", false).unwrap()).unwrap();
        let blocks = &body["messages"][0]["content"];
        assert_eq!(blocks[0]["type"], "text");
        assert_eq!(blocks[0]["text"], "describe");
        assert_eq!(blocks[1]["type"], "image");
        assert_eq!(blocks[1]["source"]["type"], "base64");
        assert_eq!(blocks[1]["source"]["media_type"], "image/png");
        assert_eq!(blocks[1]["source"]["data"], "AAAA");
    }

    #[test]
    fn remote_url_image_becomes_a_url_source_block() {
        use lumen_core::{ChatMessage, ChatRequest, ContentPart, ImageUrl, MessageContent};
        let req = ChatRequest {
            model: "claude".to_owned(),
            messages: vec![ChatMessage {
                role: "user".to_owned(),
                content: Some(MessageContent::Parts(vec![ContentPart {
                    kind: "image_url".to_owned(),
                    text: None,
                    image_url: Some(ImageUrl {
                        url: "https://ex.com/c.png".to_owned(),
                        detail: None,
                    }),
                    extra: serde_json::Map::new(),
                }])),
                name: None,
                extra: serde_json::Map::new(),
            }],
            temperature: None,
            top_p: None,
            max_tokens: None,
            n: None,
            stop: None,
            stream: false,
            extra: serde_json::Map::new(),
        };
        let body = serde_json::to_value(translate_request(&req, "p", false).unwrap()).unwrap();
        let block = &body["messages"][0]["content"][0];
        assert_eq!(block["type"], "image");
        assert_eq!(block["source"]["type"], "url");
        assert_eq!(block["source"]["url"], "https://ex.com/c.png");
    }

    /// Issue #12: an `anthropic-file:<file_id>` reference becomes a `file`
    /// source block pointing at the pre-uploaded Files API object, not a
    /// `url`/`base64` source.
    #[test]
    fn anthropic_file_id_becomes_a_file_source_block() {
        use lumen_core::{ChatMessage, ChatRequest, ContentPart, ImageUrl, MessageContent};
        let req = ChatRequest {
            model: "claude".to_owned(),
            messages: vec![ChatMessage {
                role: "user".to_owned(),
                content: Some(MessageContent::Parts(vec![ContentPart {
                    kind: "image_url".to_owned(),
                    text: None,
                    image_url: Some(ImageUrl {
                        url: "anthropic-file:file_011CNvxvfvyGnGnDtjPtzY9J".to_owned(),
                        detail: None,
                    }),
                    extra: serde_json::Map::new(),
                }])),
                name: None,
                extra: serde_json::Map::new(),
            }],
            temperature: None,
            top_p: None,
            max_tokens: None,
            n: None,
            stop: None,
            stream: false,
            extra: serde_json::Map::new(),
        };
        let body = serde_json::to_value(translate_request(&req, "p", false).unwrap()).unwrap();
        let block = &body["messages"][0]["content"][0];
        assert_eq!(block["type"], "image");
        assert_eq!(block["source"]["type"], "file");
        assert_eq!(block["source"]["file_id"], "file_011CNvxvfvyGnGnDtjPtzY9J");
        assert!(block["source"].get("data").is_none());
        assert!(block["source"].get("url").is_none());
    }

    fn tools_extra() -> serde_json::Map<String, serde_json::Value> {
        let mut extra = serde_json::Map::new();
        extra.insert(
            "tools".to_owned(),
            json!([{
                "type": "function",
                "function": { "name": "get_weather", "parameters": { "type": "object" } }
            }]),
        );
        extra
    }

    /// Issue #72: OpenAI `parallel_tool_calls: false` maps to Anthropic's
    /// `tool_choice.disable_parallel_tool_use: true`, defaulting the choice to
    /// `auto` when the client sent none.
    #[test]
    fn parallel_tool_calls_false_maps_to_disable_parallel_tool_use() {
        let mut extra = tools_extra();
        extra.insert("parallel_tool_calls".to_owned(), json!(false));
        let mut req = ChatRequest {
            model: "claude-x".to_owned(),
            messages: vec![msg("user", "hi")],
            temperature: None,
            top_p: None,
            max_tokens: Some(64),
            n: None,
            stop: None,
            stream: false,
            extra,
        };
        let out = translate_request(&req, "p", false).unwrap();
        assert_eq!(
            out.tool_choice,
            Some(json!({ "type": "auto", "disable_parallel_tool_use": true }))
        );

        // With an explicit tool_choice, the flag merges into it.
        req.extra
            .insert("tool_choice".to_owned(), json!("required"));
        let out = translate_request(&req, "p", false).unwrap();
        assert_eq!(
            out.tool_choice,
            Some(json!({ "type": "any", "disable_parallel_tool_use": true }))
        );
    }

    /// `parallel_tool_calls: true` is the default on both sides; without
    /// tools the flag is meaningless. Neither emits a `tool_choice`.
    #[test]
    fn parallel_tool_calls_true_or_toolless_emits_no_tool_choice() {
        let mut extra = tools_extra();
        extra.insert("parallel_tool_calls".to_owned(), json!(true));
        let mut req = ChatRequest {
            model: "claude-x".to_owned(),
            messages: vec![msg("user", "hi")],
            temperature: None,
            top_p: None,
            max_tokens: Some(64),
            n: None,
            stop: None,
            stream: false,
            extra,
        };
        assert_eq!(
            translate_request(&req, "p", false).unwrap().tool_choice,
            None
        );

        req.extra = serde_json::Map::new();
        req.extra
            .insert("parallel_tool_calls".to_owned(), json!(false));
        assert_eq!(
            translate_request(&req, "p", false).unwrap().tool_choice,
            None
        );
    }

    /// Issue #72: in strict mode, a field the Messages API cannot honor is an
    /// honest client rejection (`UnsupportedField` -> 400, LM-1001) BEFORE any
    /// upstream call - the base URL below is unroutable on purpose.
    #[tokio::test]
    async fn strict_mode_rejects_response_format_seed_and_logprobs() {
        use tokio_util::sync::CancellationToken;
        let provider = AnthropicProvider::new(
            reqwest::Client::new(),
            "anthropic-test",
            Some("http://127.0.0.1:1".to_owned()),
            Some("sk-ant-test".to_owned()),
        )
        .with_strict(true);

        for (field, value) in [
            ("response_format", json!({ "type": "json_object" })),
            ("seed", json!(42)),
            ("logprobs", json!(true)),
            ("top_logprobs", json!(5)),
            ("logit_bias", json!({ "50256": -100 })),
            ("frequency_penalty", json!(0.5)),
            ("presence_penalty", json!(0.25)),
        ] {
            let mut extra = serde_json::Map::new();
            extra.insert(field.to_owned(), value);
            let req = ChatRequest {
                model: "claude-x".to_owned(),
                messages: vec![msg("user", "hi")],
                temperature: None,
                top_p: None,
                max_tokens: Some(16),
                n: None,
                stop: None,
                stream: false,
                extra,
            };
            let err = provider
                .chat(req.clone(), CancellationToken::new())
                .await
                .unwrap_err();
            assert!(
                matches!(
                    &err,
                    ProviderError::UnsupportedField { provider, field: f }
                        if provider == "anthropic-test" && f == field
                ),
                "expected UnsupportedField for {field}, got {err:?}"
            );
            // The streaming path enforces the same pre-flight.
            let err = provider
                .chat_stream(req, CancellationToken::new())
                .await
                .err()
                .expect("stream must be rejected too");
            assert!(matches!(err, ProviderError::UnsupportedField { .. }));
        }
    }

    /// Lenient (default) mode drops the fields: the wire body simply never
    /// carries them (compile-time: the struct has no such fields) and the
    /// request is not rejected up front.
    #[test]
    fn lenient_translation_emits_no_unsupported_fields_on_the_wire() {
        let mut extra = serde_json::Map::new();
        extra.insert(
            "response_format".to_owned(),
            json!({ "type": "json_object" }),
        );
        extra.insert("seed".to_owned(), json!(42));
        extra.insert("logprobs".to_owned(), json!(true));
        let req = ChatRequest {
            model: "claude-x".to_owned(),
            messages: vec![msg("user", "hi")],
            temperature: None,
            top_p: None,
            max_tokens: Some(16),
            n: None,
            stop: None,
            stream: false,
            extra,
        };
        let body = serde_json::to_value(translate_request(&req, "p", false).unwrap()).unwrap();
        for field in ["response_format", "seed", "logprobs"] {
            assert!(body.get(field).is_none(), "{field} must not reach the wire");
        }
    }

    /// An OpenAI schema is adapted to what structured outputs accept:
    /// objects closed (`additionalProperties: false`) at every depth,
    /// numeric/length constraints dropped, `oneOf` -> `anyOf`, and property
    /// names (even ones spelled like keywords) left alone.
    #[test]
    fn schema_is_adapted_for_structured_outputs() {
        let schema = json!({
            "type": "object",
            "properties": {
                "minimum": { "type": "integer", "minimum": 0, "maximum": 9 },
                "name": { "type": "string", "minLength": 1, "maxLength": 5 },
                "tags": {
                    "type": "array",
                    "minItems": 2,
                    "maxItems": 4,
                    "items": {
                        "type": "object",
                        "properties": { "k": { "type": "string" } },
                        "additionalProperties": true
                    }
                },
                "either": { "oneOf": [{ "type": "string" }, { "type": "null" }] },
                "opt": { "type": "array", "minItems": 1, "items": { "type": "string" } }
            },
            "$defs": { "Inner": { "type": ["object", "null"], "properties": {} } },
            "required": ["name"]
        });
        assert_eq!(
            anthropic_schema(&schema).unwrap(),
            json!({
                "type": "object",
                "properties": {
                    "minimum": { "type": "integer" },
                    "name": { "type": "string" },
                    "tags": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": { "k": { "type": "string" } },
                            "additionalProperties": false
                        }
                    },
                    "either": { "anyOf": [{ "type": "string" }, { "type": "null" }] },
                    "opt": { "type": "array", "minItems": 1, "items": { "type": "string" } }
                },
                "$defs": {
                    "Inner": {
                        "type": ["object", "null"],
                        "properties": {},
                        "additionalProperties": false
                    }
                },
                "required": ["name"],
                "additionalProperties": false
            })
        );
    }

    /// A free-form object or a map cannot be expressed: closing it would
    /// only allow `{}`, so the whole `response_format` is unsupported
    /// (dropped in lenient mode, 400 in strict mode) rather than narrowed.
    #[test]
    fn free_form_objects_and_maps_are_not_expressible() {
        for schema in [
            json!({ "type": "object" }),
            json!({ "type": "object", "additionalProperties": true }),
            json!({ "type": "object", "additionalProperties": { "type": "string" } }),
            json!({ "type": "object", "properties": {
                "meta": { "type": "object", "additionalProperties": { "type": "number" } }
            } }),
            json!({ "type": "array", "items": { "type": "object" } }),
            json!({ "anyOf": [{ "type": "string" }], "oneOf": [{ "type": "null" }] }),
        ] {
            assert_eq!(anthropic_schema(&schema), None, "{schema}");
            let format = json!({ "type": "json_schema", "json_schema": { "schema": schema } });
            assert_eq!(translate_response_format(&format), None);
        }
        // An explicitly closed empty object is fine.
        let closed = json!({ "type": "object", "additionalProperties": false });
        assert_eq!(anthropic_schema(&closed), Some(closed.clone()));
        // The draft-4 tuple form of `items` is recursed into too.
        assert_eq!(
            anthropic_schema(
                &json!({ "type": "array", "items": [{ "type": "string", "maxLength": 3 }] })
            ),
            Some(json!({ "type": "array", "items": [{ "type": "string" }] }))
        );
    }

    #[test]
    fn response_format_translation() {
        let schema = json!({ "type": "object", "properties": {} });
        assert_eq!(
            translate_response_format(&json!({
                "type": "json_schema",
                "json_schema": { "name": "x", "schema": schema }
            })),
            Some(json!({ "format": { "type": "json_schema", "schema": {
                "type": "object", "properties": {}, "additionalProperties": false
            } } }))
        );
        for unsupported in [
            json!({ "type": "json_object" }),
            json!({ "type": "text" }),
            json!({ "type": "json_schema", "json_schema": { "name": "x" } }),
            json!({ "type": "json_schema", "json_schema": { "schema": true } }),
            json!("json"),
        ] {
            assert_eq!(
                translate_response_format(&unsupported),
                None,
                "{unsupported}"
            );
        }
    }

    #[test]
    fn anthropic_provider_accepts_its_own_file_id() {
        let provider = AnthropicProvider::new(
            reqwest::Client::new(),
            "anthropic".to_owned(),
            None,
            Some("sk-ant-test".to_owned()),
        );
        assert!(provider.accepts_anthropic_file_id());
        assert!(!provider.accepts_gemini_file_uri());
    }

    #[test]
    fn text_only_message_stays_a_plain_string() {
        use lumen_core::{ChatMessage, ChatRequest, MessageContent};
        let req = ChatRequest {
            model: "claude".to_owned(),
            messages: vec![ChatMessage {
                role: "user".to_owned(),
                content: Some(MessageContent::Text("hello".to_owned())),
                name: None,
                extra: serde_json::Map::new(),
            }],
            temperature: None,
            top_p: None,
            max_tokens: None,
            n: None,
            stop: None,
            stream: false,
            extra: serde_json::Map::new(),
        };
        let body = serde_json::to_value(translate_request(&req, "p", false).unwrap()).unwrap();
        assert_eq!(body["messages"][0]["content"], "hello");
    }

    #[test]
    fn anthropic_maps_max_completion_tokens() {
        let mut req = ChatRequest {
            model: "claude-x".to_owned(),
            messages: vec![msg("user", "hi")],
            temperature: None,
            top_p: None,
            max_tokens: None,
            n: None,
            stop: None,
            stream: false,
            extra: serde_json::Map::new(),
        };
        req.extra.insert("max_completion_tokens".into(), json!(500));
        assert_eq!(translate_request(&req, "p", false).unwrap().max_tokens, 500);
        assert_eq!(translate_request(&req, "p", true).unwrap().max_tokens, 500);
        // `max_tokens` wins when both are set.
        req.max_tokens = Some(100);
        assert_eq!(translate_request(&req, "p", false).unwrap().max_tokens, 100);
    }
}
