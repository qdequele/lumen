//! Google Gemini provider - chat completions and embeddings.
//!
//! Embeddings are served through `batchEmbedContents` (see [`embed`], issue
//! #62). Gemini's `generateContent` API differs from OpenAI in several ways
//! this module bridges:
//!
//! * auth is an `x-goog-api-key` header (the key is never put in the URL);
//! * the model is part of the URL path (`/models/{model}:generateContent`,
//!   or `:streamGenerateContent?alt=sse` when streaming);
//! * messages are `contents` with roles `user`/`model` (assistant → `model`);
//!   system prompts go in a top-level `systemInstruction`;
//! * generation params live under `generationConfig`;
//! * responses are `candidates` with a `finishReason` and `usageMetadata`;
//! * streaming events are partial responses, translated fragment by fragment
//!   in [`stream`] (bounded state - the text is never accumulated).
//!
//! # Provider-native image sources (issue #12)
//!
//! An `image_url.url` recognised by `ImageUrl::gemini_file_uri` (a Gemini
//! Files API URI, or a `gs://` GCS URI) is translated to a
//! `fileData.fileUri` part and forwarded verbatim - never fetched.
//!
//! **`gs://` caveat**: the Gemini **Developer API**
//! (`generativelanguage.googleapis.com`, this provider's default base URL)
//! documents `fileData.fileUri` for its own Files API URIs; `gs://` Cloud
//! Storage URIs are a **Vertex AI** capability. A `gs://` reference is still
//! parsed and forwarded (the form is Gemini-native, so mismatch routing
//! stays an honest LM-2008, and `base_url` may point at a Vertex-compatible
//! gateway), but against the default endpoint the upstream will reject it -
//! that upstream error, naming this provider, is the honest outcome. See
//! `docs/providers.md`.

mod embed;
mod image;
mod schema;
mod stream;
pub mod vertex;

use async_trait::async_trait;
use bytes::Bytes;
use futures::stream::BoxStream;
use lumen_core::{
    ChatChoice, ChatChunk, ChatMessage, ChatProvider, ChatRequest, ChatResponse,
    CompletionTokensDetails, EmbeddedJson, MessageContent, PromptTokensDetails, ProviderError,
    Usage,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio_util::sync::CancellationToken;

use self::schema::{gemini_schema, SchemaBudget};
use self::stream::GoogleTranslator;
use crate::chat::{items_to_chunks, items_to_sse_bytes, translate_sse_stream, StreamItem};
use crate::http::{open_stream_with_headers, post_json_with_headers};

/// Default Gemini API base (the path adds `/v1beta/models/...`).
pub(crate) const DEFAULT_BASE_URL: &str = "https://generativelanguage.googleapis.com";

/// OpenAI chat fields `generateContent` has no equivalent for (issue #72):
/// no OpenAI-shaped logprobs (nor `top_logprobs`), no logit biasing, no
/// parallel-tool-call control. Rejected (strict) or dropped with a trace
/// (lenient) before any upstream call, by both the Gemini Developer API
/// provider and Vertex AI. `response_format`, `seed`, `frequency_penalty` and
/// `presence_penalty` are NOT here: they map natively onto `generationConfig`
/// in [`translate_request`].
pub(crate) const UNSUPPORTED_CHAT_FIELDS: &[&str] = &[
    "logprobs",
    "top_logprobs",
    "logit_bias",
    "parallel_tool_calls",
    "reasoning_effort",
];

/// A Google Gemini chat provider.
pub struct GoogleProvider {
    client: reqwest::Client,
    provider_name: String,
    base_url: String,
    /// API key sent as `x-goog-api-key`. Redacted from `Debug`; never logged,
    /// and never placed in the URL.
    api_key: Option<String>,
    /// When `true`, reject a request that sets an OpenAI field Gemini cannot
    /// honor ([`UNSUPPORTED_CHAT_FIELDS`]) with a 400 (`LM-1001`) instead of
    /// silently dropping it (issue #72).
    strict: bool,
}

impl GoogleProvider {
    /// Construct a provider. `base_url` defaults to the public Gemini API.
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
    /// fields Gemini cannot honor (issue #72). Defaults to `false` (lenient:
    /// drop with a `debug!` trace).
    #[must_use]
    pub fn with_strict(mut self, strict: bool) -> Self {
        self.strict = strict;
        self
    }
}

/// Redacted so the API key can never reach a log line via `{:?}`.
impl fmt::Debug for GoogleProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GoogleProvider")
            .field("provider_name", &self.provider_name)
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .finish_non_exhaustive()
    }
}

// ---- Wire types ----------------------------------------------------------

#[derive(Serialize)]
struct GeminiRequest {
    contents: Vec<GeminiContent>,
    #[serde(rename = "systemInstruction", skip_serializing_if = "Option::is_none")]
    system_instruction: Option<GeminiSystem>,
    #[serde(rename = "generationConfig", skip_serializing_if = "Option::is_none")]
    generation_config: Option<GeminiGenerationConfig>,
    /// OpenAI `tools` become one `tools[]` entry holding all
    /// `functionDeclarations`; omitted when the request carries no tools.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<GeminiTool>,
    /// OpenAI `tool_choice` becomes `toolConfig.functionCallingConfig`;
    /// omitted (upstream default `AUTO` applies) when absent or unrecognised.
    #[serde(rename = "toolConfig", skip_serializing_if = "Option::is_none")]
    tool_config: Option<serde_json::Value>,
}

/// A Gemini `tools[]` entry. Gemini nests every function under one entry's
/// `functionDeclarations` array (unlike OpenAI's flat `tools` list).
#[derive(Serialize)]
struct GeminiTool {
    #[serde(rename = "functionDeclarations")]
    function_declarations: Vec<GeminiFunctionDeclaration>,
}

/// One Gemini function declaration: `{name, description?, parameters?}`, where
/// `parameters` is an OpenAPI-subset JSON schema (OpenAI's `parameters` maps
/// across directly).
#[derive(Serialize)]
struct GeminiFunctionDeclaration {
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parameters: Option<serde_json::Value>,
}

#[derive(Serialize)]
struct GeminiContent {
    role: String,
    parts: Vec<GeminiPart>,
}

#[derive(Serialize)]
struct GeminiSystem {
    parts: Vec<GeminiPart>,
}

#[derive(Serialize)]
struct GeminiPart {
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    #[serde(rename = "inline_data", skip_serializing_if = "Option::is_none")]
    inline_data: Option<GeminiInlineData>,
    #[serde(rename = "file_data", skip_serializing_if = "Option::is_none")]
    file_data: Option<GeminiFileData>,
    /// An assistant tool call: `{ "name": ..., "args": {...} }`. Mutually
    /// exclusive with the other fields.
    #[serde(rename = "functionCall", skip_serializing_if = "Option::is_none")]
    function_call: Option<serde_json::Value>,
    /// A tool result fed back to the model: `{ "name": ..., "response": {...} }`.
    #[serde(rename = "functionResponse", skip_serializing_if = "Option::is_none")]
    function_response: Option<serde_json::Value>,
    /// The opaque thought signature Gemini attached to this part when it
    /// produced it (a sibling of `functionCall`), replayed verbatim. Gemini 3
    /// models answer 400 when a `functionCall` part comes back without it.
    #[serde(rename = "thoughtSignature", skip_serializing_if = "Option::is_none")]
    thought_signature: Option<String>,
}

#[derive(Serialize)]
struct GeminiInlineData {
    mime_type: String,
    data: String,
}

/// A provider-native file reference (issue #12): a Gemini Files API URI or a
/// GCS URI (`gs://...`). `mime_type` is included only when it could be
/// confidently inferred from the URI's file extension; otherwise it is
/// omitted rather than guessed. For a Files API URI that is always safe:
/// Gemini recorded the mime type at upload time and falls back to it. A
/// `gs://` object with an unrecognised extension has no such record on the
/// Developer API - but `gs://` is a Vertex AI capability there anyway (see
/// the module doc), so the upstream's own error is the honest outcome.
#[derive(Serialize)]
struct GeminiFileData {
    #[serde(rename = "mime_type", skip_serializing_if = "Option::is_none")]
    mime_type: Option<String>,
    #[serde(rename = "file_uri")]
    file_uri: String,
}

impl GeminiPart {
    /// A plain text part.
    fn text(s: String) -> Self {
        Self {
            text: Some(s),
            inline_data: None,
            file_data: None,
            function_call: None,
            function_response: None,
            thought_signature: None,
        }
    }

    /// An inline base64 image part (Gemini's only supported image input).
    fn image(mime_type: String, data: String) -> Self {
        Self {
            text: None,
            inline_data: Some(GeminiInlineData { mime_type, data }),
            file_data: None,
            function_call: None,
            function_response: None,
            thought_signature: None,
        }
    }

    /// An assistant tool-call part (`functionCall`), with the thought
    /// signature the call was originally returned with, if the history
    /// carries one.
    fn function_call(name: &str, args: serde_json::Value, thought_signature: Option<&str>) -> Self {
        let mut call = json!({ "name": name });
        // Moved in: `json!` would copy it.
        call["args"] = args;
        Self {
            text: None,
            inline_data: None,
            file_data: None,
            function_call: Some(call),
            function_response: None,
            thought_signature: thought_signature.map(str::to_owned),
        }
    }

    /// A tool-result part (`functionResponse`). `response` must be a JSON object.
    fn function_response(name: &str, response: serde_json::Value) -> Self {
        let mut result = json!({ "name": name });
        // Moved in: `json!` would copy it.
        result["response"] = response;
        Self {
            text: None,
            inline_data: None,
            file_data: None,
            function_call: None,
            function_response: Some(result),
            thought_signature: None,
        }
    }

    /// A provider-native file/GCS reference (issue #12).
    fn file(file_uri: String, mime_type: Option<String>) -> Self {
        Self {
            text: None,
            inline_data: None,
            file_data: Some(GeminiFileData {
                mime_type,
                file_uri,
            }),
            function_call: None,
            function_response: None,
            thought_signature: None,
        }
    }
}

/// Best-effort image mime type from a file URI's extension (issue #12). Only
/// a handful of well-known image extensions are recognised; anything else
/// (including a Gemini Files API URI, which never carries an extension)
/// yields `None` so the `mime_type` field is simply omitted rather than
/// guessed.
fn infer_image_mime_type(uri: &str) -> Option<&'static str> {
    let path = uri.split(['?', '#']).next().unwrap_or(uri);
    let (_, ext) = path.rsplit_once('.')?;
    match ext.to_ascii_lowercase().as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        "heic" => Some("image/heic"),
        "heif" => Some("image/heif"),
        _ => None,
    }
}

#[derive(Serialize)]
struct GeminiGenerationConfig {
    #[serde(rename = "maxOutputTokens", skip_serializing_if = "Option::is_none")]
    max_output_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
    #[serde(rename = "topP", skip_serializing_if = "Option::is_none")]
    top_p: Option<f32>,
    #[serde(rename = "stopSequences", skip_serializing_if = "Vec::is_empty")]
    stop_sequences: Vec<String>,
    /// OpenAI `response_format` JSON mode -> `"application/json"` (issue #72).
    #[serde(rename = "responseMimeType", skip_serializing_if = "Option::is_none")]
    response_mime_type: Option<String>,
    /// OpenAI `response_format.json_schema.schema` -> Gemini's OpenAPI-subset
    /// schema (converted by [`gemini_schema`]).
    #[serde(rename = "responseSchema", skip_serializing_if = "Option::is_none")]
    response_schema: Option<serde_json::Value>,
    /// OpenAI `seed` passes through natively (issue #72).
    #[serde(skip_serializing_if = "Option::is_none")]
    seed: Option<i64>,
    /// OpenAI `frequency_penalty` -> Gemini's native field (issue #91).
    #[serde(rename = "frequencyPenalty", skip_serializing_if = "Option::is_none")]
    frequency_penalty: Option<f64>,
    /// OpenAI `presence_penalty` -> Gemini's native field (issue #91).
    #[serde(rename = "presencePenalty", skip_serializing_if = "Option::is_none")]
    presence_penalty: Option<f64>,
}

#[derive(Deserialize)]
struct GeminiResponse {
    #[serde(rename = "responseId", default)]
    response_id: Option<String>,
    #[serde(default)]
    candidates: Vec<GeminiCandidate>,
    #[serde(rename = "usageMetadata", default)]
    usage_metadata: GeminiUsage,
    #[serde(rename = "promptFeedback", default)]
    prompt_feedback: Option<GeminiPromptFeedback>,
}

/// Gemini `promptFeedback`: when `blockReason` is set "the prompt was blocked
/// and no candidates are returned" (HTTP 200 all the same).
#[derive(Default, Deserialize)]
pub(super) struct GeminiPromptFeedback {
    #[serde(rename = "blockReason", default)]
    block_reason: Option<String>,
}

/// A prompt-level block (`promptFeedback.blockReason` set, no candidates) as
/// the content-filter refusal it is (LM-2013), rather than an empty success
/// or, when streaming, a stream without a terminator (LM-3010). Gemini
/// answers 200, so the carried status is a synthetic 400: the client's input
/// was refused. Only the block reason enum is logged, never the prompt.
pub(super) fn prompt_block_error(
    feedback: Option<&GeminiPromptFeedback>,
    has_candidates: bool,
    provider_name: &str,
) -> Option<ProviderError> {
    if has_candidates {
        return None;
    }
    let reason = feedback?.block_reason.as_deref()?;
    if reason.is_empty() || reason == "BLOCK_REASON_UNSPECIFIED" {
        return None;
    }
    tracing::debug!(
        provider = provider_name,
        block_reason = reason,
        "gemini blocked the prompt (promptFeedback.blockReason)"
    );
    Some(ProviderError::ContentFiltered {
        provider: provider_name.to_owned(),
        status: 400,
    })
}

#[derive(Deserialize)]
struct GeminiCandidate {
    #[serde(default)]
    content: GeminiResponseContent,
    #[serde(rename = "finishReason", default)]
    finish_reason: Option<String>,
}

#[derive(Default, Deserialize)]
struct GeminiResponseContent {
    #[serde(default)]
    parts: Vec<GeminiResponsePart>,
}

#[derive(Deserialize)]
struct GeminiResponsePart {
    #[serde(default)]
    text: String,
    #[serde(rename = "functionCall", default)]
    function_call: Option<GeminiFunctionCall>,
    #[serde(rename = "thoughtSignature", default)]
    thought_signature: Option<String>,
}

/// A model-emitted tool call: Gemini returns the arguments as a JSON object
/// (OpenAI carries them as a JSON string, so [`translate_response`] re-encodes).
#[derive(Deserialize)]
struct GeminiFunctionCall {
    #[serde(default)]
    name: String,
    #[serde(default)]
    args: serde_json::Value,
}

/// Gemini `usageMetadata` (shared by the streaming and non-streaming paths).
#[derive(Default, Deserialize)]
pub(super) struct GeminiUsage {
    #[serde(rename = "promptTokenCount", default)]
    prompt: u32,
    /// Tokens of the tool-use prompt(s): what a built-in tool (code
    /// execution, search) fed back to the model. Reported SEPARATELY from
    /// `promptTokenCount` and billed as input.
    #[serde(rename = "toolUsePromptTokenCount", default)]
    tool_use_prompt: u32,
    #[serde(rename = "candidatesTokenCount", default)]
    candidates: u32,
    /// Thinking tokens (thinking models only). Reported SEPARATELY from
    /// `candidatesTokenCount`: `totalTokenCount` is documented as
    /// `prompt + tool-use prompt + thoughts + response candidates`.
    #[serde(rename = "thoughtsTokenCount", default)]
    thoughts: Option<u32>,
    /// Prompt tokens read from Gemini's cache (implicit or explicit), a part
    /// of `promptTokenCount`. `None` when the upstream reported none.
    #[serde(rename = "cachedContentTokenCount", default)]
    cached_content: Option<u32>,
    /// `None` when the upstream sent no total (never read as a real 0).
    #[serde(rename = "totalTokenCount", default)]
    total: Option<u32>,
}

impl GeminiUsage {
    /// OpenAI-shaped usage, self-consistent: `total_tokens` is never below
    /// `prompt_tokens + completion_tokens`.
    ///
    /// Thinking tokens are billed as output, so they are folded into
    /// `completion_tokens` (OpenAI semantics: reasoning tokens are a subset
    /// of completion tokens) and exposed as
    /// `completion_tokens_details.reasoning_tokens`. Absent thoughts stay
    /// absent, never a fabricated zero (ADR 003). Tool-use prompt tokens are
    /// billed as input, so they are folded into `prompt_tokens`. The total is
    /// the upstream `totalTokenCount`, raised to the sum of the parts when it
    /// is absent or lower; a higher upstream total is kept, so a token
    /// category this struct does not model is not under-reported.
    pub(super) fn into_usage(self) -> Usage {
        let prompt_tokens = self.prompt.saturating_add(self.tool_use_prompt);
        let completion_tokens = self
            .candidates
            .saturating_add(self.thoughts.unwrap_or_default());
        let parts = prompt_tokens.saturating_add(completion_tokens);
        Usage {
            prompt_tokens,
            completion_tokens,
            total_tokens: self.total.unwrap_or_default().max(parts),
            estimated: None,
            // Already part of `promptTokenCount`, as in OpenAI's breakdown.
            prompt_tokens_details: self.cached_content.map(|cached| PromptTokensDetails {
                cached_tokens: Some(cached),
                cache_creation_tokens: None,
            }),
            completion_tokens_details: self.thoughts.map(|t| CompletionTokensDetails {
                reasoning_tokens: Some(t),
            }),
        }
    }
}

/// JSON pointer to a tool call's Gemini thought signature in the OpenAI
/// shape. This is where Google's own OpenAI-compatible endpoint carries it
/// (`tool_calls[i].extra_content.google.thought_signature`), so a client that
/// already round-trips it for that endpoint works unchanged.
const THOUGHT_SIGNATURE_POINTER: &str = "/extra_content/google/thought_signature";

/// Attach a part's `thoughtSignature` to the OpenAI tool call built from it
/// (see [`THOUGHT_SIGNATURE_POINTER`]). The signature is opaque and must be
/// replayed verbatim with the call: Gemini 3 models reject (400) a
/// `functionCall` part sent back without the signature it was issued with.
/// Absent signatures add nothing.
pub(super) fn with_thought_signature(
    mut tool_call: serde_json::Value,
    signature: Option<String>,
) -> serde_json::Value {
    if let (Some(signature), Some(map)) = (signature, tool_call.as_object_mut()) {
        map.insert(
            "extra_content".to_owned(),
            json!({ "google": { "thought_signature": signature } }),
        );
    }
    tool_call
}

/// A fresh prefix for the tool-call ids synthesized for ONE response (Gemini
/// returns none). The ids are `{prefix}_{index}`: unique within the response
/// by index, and across responses by the prefix (wall-clock nanoseconds plus
/// a process-wide counter), so a multi-turn history never holds two calls
/// with the same id (which breaks clients and providers that pair a tool
/// result with its call by id). Replay does not depend on the format:
/// [`translate_request`] maps whatever id the history carries to its name.
pub(super) fn new_tool_call_id_prefix() -> String {
    format!("call_{}", unique_suffix())
}

/// The id of a completion: Gemini's `responseId`, or one made up for this
/// response (OpenAI clients expect it non-empty and unique).
pub(super) fn completion_id(response_id: Option<String>) -> String {
    response_id
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| format!("chatcmpl-{}", unique_suffix()))
}

/// Wall-clock nanoseconds plus a process-wide counter.
fn unique_suffix() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{nanos:x}{n:x}")
}

/// Translate a Gemini `finishReason` to an OpenAI `finish_reason`.
/// `answered` says whether the response held any text or tool call.
///
/// # Errors
/// A retryable upstream error when the model failed to write a usable answer
/// (a malformed or unexpected function call) and there is nothing else to
/// return.
fn map_finish_reason(
    provider: &str,
    reason: Option<&str>,
    answered: bool,
) -> Result<Option<String>, ProviderError> {
    let Some(reason) = reason else {
        return Ok(None);
    };
    Ok(Some(match reason {
        "STOP" => "stop".to_owned(),
        "MAX_TOKENS" => "length".to_owned(),
        "SAFETY"
        | "RECITATION"
        | "BLOCKLIST"
        | "PROHIBITED_CONTENT"
        | "SPII"
        | "LANGUAGE"
        | "IMAGE_SAFETY"
        | "IMAGE_PROHIBITED_CONTENT"
        | "IMAGE_RECITATION" => "content_filter".to_owned(),
        "MALFORMED_FUNCTION_CALL" | "UNEXPECTED_TOOL_CALL" | "MALFORMED_RESPONSE" if !answered => {
            return Err(crate::mapping::failed_generation(provider, reason));
        }
        other => crate::mapping::unknown_finish_reason(provider, other),
    }))
}

/// Build the Gemini request body from an OpenAI-shaped [`ChatRequest`].
///
/// # Errors
/// Returns [`ProviderError::ImageUrlNotSupported`] if a message carries a
/// remote (`http`/`https`) image URL - Gemini accepts only inline base64
/// image bytes, and the gateway never fetches a URL on the caller's behalf.
/// `provider_name` names the attempted link (which may be a fallback, not the
/// route the LM-2004 pre-flight checked - GH #13) so the error is attributed
/// correctly.
fn translate_request(
    req: &ChatRequest,
    provider_name: &str,
) -> Result<GeminiRequest, ProviderError> {
    // Tool traffic maps to parts: assistant `tool_calls` -> `functionCall`
    // (role `model`), role `tool` -> `functionResponse` (role `user`,
    // consecutive results merge into one content, matching Gemini's
    // user/model alternation). A `tool_call_id` -> function-name map lets a
    // `functionResponse` recover the name Gemini requires (OpenAI carries it
    // only on the originating `tool_call`).
    let mut tool_names: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    let mut system_parts: Vec<GeminiPart> = Vec::new();
    let mut contents: Vec<GeminiContent> = Vec::new();
    let mut embedded = EmbeddedJson::new(req, provider_name);
    for m in &req.messages {
        let text = m
            .content
            .as_ref()
            .map(|c| c.text().into_owned())
            .unwrap_or_default();
        // `developer` is OpenAI's newer name for `system`; both become
        // `systemInstruction` parts, in order.
        if m.is_system_role() {
            if !text.is_empty() {
                system_parts.push(GeminiPart::text(text));
            }
            continue;
        }
        match m.role.as_str() {
            "tool" => push_tool_result(&mut contents, &tool_names, m, &text, &mut embedded)?,
            "assistant"
                if m.extra
                    .get("tool_calls")
                    .is_some_and(serde_json::Value::is_array) =>
            {
                push_assistant_tool_calls(&mut contents, &mut tool_names, m, &text, &mut embedded)?;
            }
            // OpenAI's `assistant` is Gemini's `model`; everything else → user.
            role => contents.push(GeminiContent {
                role: if role == "assistant" {
                    "model".to_owned()
                } else {
                    "user".to_owned()
                },
                parts: gemini_parts(m.content.as_ref(), &text, provider_name)?,
            }),
        }
    }

    let stop_sequences = req
        .stop
        .as_ref()
        .map(collect_stop_sequences)
        .unwrap_or_default();
    // One amount of schema conversion for the whole request.
    let mut budget = SchemaBudget::default();
    let (response_mime_type, response_schema) = req
        .extra
        .get("response_format")
        .map(|format| translate_response_format(format, provider_name, &mut budget))
        .transpose()?
        .unwrap_or_default();
    let generation_config = GeminiGenerationConfig {
        max_output_tokens: req.effective_max_tokens(),
        temperature: req.temperature,
        top_p: req.top_p,
        stop_sequences,
        response_mime_type,
        response_schema,
        // A non-integer seed is invalid OpenAI input anyway; dropped, not guessed.
        seed: req.extra.get("seed").and_then(serde_json::Value::as_i64),
        // A non-numeric penalty is invalid OpenAI input; dropped, not guessed.
        frequency_penalty: req
            .extra
            .get("frequency_penalty")
            .and_then(serde_json::Value::as_f64),
        presence_penalty: req
            .extra
            .get("presence_penalty")
            .and_then(serde_json::Value::as_f64),
    };

    Ok(GeminiRequest {
        contents,
        system_instruction: if system_parts.is_empty() {
            None
        } else {
            Some(GeminiSystem {
                parts: system_parts,
            })
        },
        generation_config: Some(generation_config),
        tools: translate_tools(req, provider_name, &mut budget)?,
        tool_config: req.extra.get("tool_choice").and_then(translate_tool_choice),
    })
}

/// Append a role-`tool` message as a Gemini `functionResponse` part, merging
/// into the previous user content when it already holds tool results (Gemini
/// expects strict user/model alternation).
///
/// # Errors
/// [`EmbeddedJson::parse`]'s.
fn push_tool_result(
    contents: &mut Vec<GeminiContent>,
    tool_names: &std::collections::HashMap<String, String>,
    m: &ChatMessage,
    text: &str,
    embedded: &mut EmbeddedJson<'_>,
) -> Result<(), ProviderError> {
    let call_id = m
        .extra
        .get("tool_call_id")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    // Prefer the name recorded from the assistant call, then an explicit
    // `name`, then the id itself as a last resort.
    let name = tool_names
        .get(call_id)
        .cloned()
        .or_else(|| m.name.clone())
        .unwrap_or_else(|| call_id.to_owned());
    let part = GeminiPart::function_response(&name, tool_response_value(text, embedded)?);
    match contents.last_mut() {
        Some(prev)
            if prev.role == "user" && prev.parts.iter().any(|p| p.function_response.is_some()) =>
        {
            prev.parts.push(part);
        }
        _ => contents.push(GeminiContent {
            role: "user".to_owned(),
            parts: vec![part],
        }),
    }
    Ok(())
}

/// Append an assistant message carrying `tool_calls` as a Gemini `model`
/// content with `functionCall` parts (preceded by a text part when present),
/// recording each call id -> name so a later `functionResponse` can name it.
/// Gemini's `args` is the object OpenAI's `arguments` holds as a string.
///
/// # Errors
/// [`EmbeddedJson::arguments`]'s.
fn push_assistant_tool_calls(
    contents: &mut Vec<GeminiContent>,
    tool_names: &mut std::collections::HashMap<String, String>,
    m: &ChatMessage,
    text: &str,
    embedded: &mut EmbeddedJson<'_>,
) -> Result<(), ProviderError> {
    let mut parts = Vec::new();
    if !text.is_empty() {
        parts.push(GeminiPart::text(text.to_owned()));
    }
    if let Some(calls) = m.extra.get("tool_calls").and_then(|v| v.as_array()) {
        for call in calls {
            let name = call
                .pointer("/function/name")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            if let Some(id) = call.get("id").and_then(|v| v.as_str()) {
                tool_names.insert(id.to_owned(), name.to_owned());
            }
            parts.push(GeminiPart::function_call(
                name,
                embedded.arguments(call.pointer("/function/arguments"))?,
                call.pointer(THOUGHT_SIGNATURE_POINTER)
                    .and_then(|v| v.as_str()),
            ));
        }
    }
    contents.push(GeminiContent {
        role: "model".to_owned(),
        parts,
    });
    Ok(())
}

/// A tool result is an opaque string to OpenAI, but Gemini's `functionResponse`
/// `response` must be a JSON *object*. A result that already is a JSON object
/// passes through; anything else is wrapped as `{ "result": <text> }`.
///
/// # Errors
/// [`EmbeddedJson::parse`]'s.
fn tool_response_value(
    text: &str,
    embedded: &mut EmbeddedJson<'_>,
) -> Result<serde_json::Value, ProviderError> {
    let object = if text.trim_start().starts_with('{') {
        embedded.parse(text)?
    } else {
        None
    };
    Ok(object.unwrap_or_else(|| json!({ "result": text })))
}

/// OpenAI `tools` (`{type: "function", function: {name, description,
/// parameters}}`) → one Gemini `tools[]` entry whose `functionDeclarations`
/// hold every function. Non-function entries are skipped. `parameters` is the
/// same OpenAPI-subset `Schema` type as `responseSchema`, so it goes through
/// the same [`gemini_schema`] conversion.
///
/// # Errors
/// [`gemini_schema`]'s.
fn translate_tools(
    req: &ChatRequest,
    provider: &str,
    budget: &mut SchemaBudget,
) -> Result<Vec<GeminiTool>, ProviderError> {
    let mut declarations = Vec::new();
    for tool in req
        .extra
        .get("tools")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
    {
        let Some(function) = tool.get("function") else {
            continue;
        };
        let Some(name) = function.get("name").and_then(|v| v.as_str()) else {
            continue;
        };
        declarations.push(GeminiFunctionDeclaration {
            name: name.to_owned(),
            description: function
                .get("description")
                .and_then(|v| v.as_str())
                .map(str::to_owned),
            parameters: function
                .get("parameters")
                .filter(|schema| !schema.is_null())
                .map(|schema| gemini_schema(schema, provider, budget))
                .transpose()?,
        });
    }
    Ok(if declarations.is_empty() {
        Vec::new()
    } else {
        vec![GeminiTool {
            function_declarations: declarations,
        }]
    })
}

/// OpenAI `tool_choice` → Gemini `toolConfig.functionCallingConfig`. Unknown
/// shapes are dropped (the upstream default, `AUTO`, applies) rather than
/// guessed.
fn translate_tool_choice(choice: &serde_json::Value) -> Option<serde_json::Value> {
    match choice {
        serde_json::Value::String(s) => match s.as_str() {
            "auto" => Some(json!({ "functionCallingConfig": { "mode": "AUTO" } })),
            "required" => Some(json!({ "functionCallingConfig": { "mode": "ANY" } })),
            "none" => Some(json!({ "functionCallingConfig": { "mode": "NONE" } })),
            _ => None,
        },
        serde_json::Value::Object(_) => choice
            .pointer("/function/name")
            .and_then(|v| v.as_str())
            .map(|name| {
                json!({
                    "functionCallingConfig": {
                        "mode": "ANY",
                        "allowedFunctionNames": [name],
                    }
                })
            }),
        _ => None,
    }
}

/// Build Gemini `parts` from a message: data-URI images become `inline_data`;
/// a remote image URL is a client-input error (LM-2004 - Gemini takes only
/// inline bytes, and the gateway never fetches the URL). Text-only content is
/// one text part.
fn gemini_parts(
    content: Option<&MessageContent>,
    text: &str,
    provider_name: &str,
) -> Result<Vec<GeminiPart>, ProviderError> {
    match content {
        Some(MessageContent::Parts(parts)) if parts.iter().any(|p| p.image_url.is_some()) => {
            let mut out = Vec::with_capacity(parts.len());
            for p in parts {
                if let Some(img) = &p.image_url {
                    if let Some(uri) = img.gemini_file_uri() {
                        // Provider-native GCS / Files API reference (issue #12).
                        let mime_type = infer_image_mime_type(uri).map(str::to_owned);
                        out.push(GeminiPart::file(uri.to_owned(), mime_type));
                        continue;
                    }
                    let data =
                        img.as_data_uri()
                            .ok_or_else(|| ProviderError::ImageUrlNotSupported {
                                provider: provider_name.to_owned(),
                            })?;
                    out.push(GeminiPart::image(data.media_type, data.base64_data));
                } else if p.kind == "text" {
                    if let Some(t) = &p.text {
                        out.push(GeminiPart::text(t.clone()));
                    }
                }
            }
            Ok(out)
        }
        _ => Ok(vec![GeminiPart::text(text.to_owned())]),
    }
}

/// OpenAI `response_format` -> Gemini `generationConfig` JSON-mode fields
/// (issue #72): `{"type": "json_object"}` becomes
/// `responseMimeType: "application/json"`; `{"type": "json_schema"}`
/// additionally carries `json_schema.schema` as `responseSchema` (converted to
/// Gemini's OpenAPI subset by [`gemini_schema`]). `{"type": "text"}` is the default and unknown
/// shapes are dropped with a `debug` trace, not guessed (matching the
/// `tool_choice` precedent).
///
/// # Errors
/// [`gemini_schema`]'s.
fn translate_response_format(
    format: &serde_json::Value,
    provider: &str,
    budget: &mut SchemaBudget,
) -> Result<(Option<String>, Option<serde_json::Value>), ProviderError> {
    const JSON_MIME: &str = "application/json";
    Ok(match format.get("type").and_then(|v| v.as_str()) {
        Some("json_object") => (Some(JSON_MIME.to_owned()), None),
        Some("json_schema") => {
            let schema = format
                .pointer("/json_schema/schema")
                .filter(|schema| !schema.is_null())
                .map(|schema| gemini_schema(schema, provider, budget))
                .transpose()?;
            if schema.is_none() {
                tracing::debug!(
                    "gemini chat: response_format type json_schema without a \
                     json_schema.schema object; JSON mode applied without a schema"
                );
            }
            (Some(JSON_MIME.to_owned()), schema)
        }
        Some("text") => (None, None),
        None => {
            tracing::debug!("gemini chat: response_format without a type string dropped");
            (None, None)
        }
        Some(other) => {
            tracing::debug!(
                response_format_type = crate::mapping::shown_token(other),
                "gemini chat: unrecognised response_format type dropped"
            );
            (None, None)
        }
    })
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

/// Build an OpenAI-shaped [`ChatResponse`] from a Gemini response.
///
/// # Errors
/// Returns [`ProviderError::ContentFiltered`] when Gemini blocked the prompt
/// (`promptFeedback.blockReason` with no candidates), or [`map_finish_reason`]'s.
fn translate_response(
    resp: GeminiResponse,
    requested_model: &str,
    provider_name: &str,
) -> Result<ChatResponse, ProviderError> {
    let usage = resp.usage_metadata.into_usage();
    if let Some(err) = prompt_block_error(
        resp.prompt_feedback.as_ref(),
        !resp.candidates.is_empty(),
        provider_name,
    ) {
        crate::chat::note_failed_usage(&usage);
        return Err(err);
    }
    let mut text = String::new();
    let mut tool_calls: Vec<serde_json::Value> = Vec::new();
    let mut finish_reason = None;
    let id_prefix = new_tool_call_id_prefix();
    if let Some(candidate) = resp.candidates.into_iter().next() {
        let reason = candidate.finish_reason;
        for part in candidate.content.parts {
            if let Some(call) = part.function_call {
                // Gemini omits a call id; synthesize one unique to this
                // response (see `new_tool_call_id_prefix`).
                let index = tool_calls.len();
                let args = if call.args.is_null() {
                    json!({})
                } else {
                    call.args
                };
                tool_calls.push(with_thought_signature(
                    json!({
                        "id": format!("{id_prefix}_{index}"),
                        "type": "function",
                        "function": {
                            "name": call.name,
                            // OpenAI carries arguments as a JSON string.
                            "arguments": args.to_string(),
                        },
                    }),
                    part.thought_signature,
                ));
            } else {
                text.push_str(&part.text);
            }
        }
        let answered = !text.is_empty() || !tool_calls.is_empty();
        finish_reason = map_finish_reason(provider_name, reason.as_deref(), answered)
            .inspect_err(|_| crate::chat::note_failed_usage(&usage))?;
    }

    let mut extra = serde_json::Map::new();
    if !tool_calls.is_empty() {
        // Gemini reports `STOP` even for tool calls; OpenAI expects `tool_calls`.
        // Any other reason stands: a call cut by `MAX_TOKENS` is not complete.
        if finish_reason.as_deref().is_none_or(|r| r == "stop") {
            finish_reason = Some("tool_calls".to_owned());
        }
        extra.insert(
            "tool_calls".to_owned(),
            serde_json::Value::Array(tool_calls),
        );
    }
    // OpenAI uses `content: null` for pure tool-call messages.
    let content = if text.is_empty() && !extra.is_empty() {
        None
    } else {
        Some(MessageContent::Text(text))
    };

    Ok(ChatResponse {
        id: completion_id(resp.response_id),
        object: "chat.completion".to_owned(),
        // Gemini does not return a creation timestamp.
        created: crate::mapping::unix_timestamp(),
        model: requested_model.to_owned(),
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

#[async_trait]
impl ChatProvider for GoogleProvider {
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
        // The model is part of the path; the key is a header, never the URL.
        let url = format!(
            "{}/v1beta/models/{}:generateContent",
            self.base_url, req.model
        );
        let body = translate_request(&req, &self.provider_name)?;
        let headers = [("x-goog-api-key", self.api_key.as_deref().unwrap_or(""))];

        let bytes = post_json_with_headers(
            &self.client,
            &url,
            &body,
            &headers,
            &self.provider_name,
            &cancel,
        )
        .await?;

        let parsed: GeminiResponse = serde_json::from_slice(&bytes)
            .map_err(|e| ProviderError::Translation(format!("google gemini response: {e}")))?;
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

    /// Fragment-by-fragment translation to OpenAI SSE frames. `data: [DONE]`
    /// is emitted only after a genuine upstream `finishReason`, so a mid-stream
    /// upstream death surfaces as a missing terminator (LM-3010 downstream).
    async fn chat_stream_bytes(
        &self,
        req: ChatRequest,
        cancel: CancellationToken,
    ) -> Result<BoxStream<'static, Result<Bytes, ProviderError>>, ProviderError> {
        let items = self.open_translated_stream(req, cancel).await?;
        Ok(items_to_sse_bytes(items))
    }

    /// Gemini accepts only inline base64 image bytes, never a fetchable URL -
    /// the gateway must not fetch on the caller's behalf (LM-2004 pre-flight
    /// in the handler; [`translate_request`] is the defensive fallback path).
    fn accepts_remote_image_url(&self) -> bool {
        false
    }

    /// Gemini is the only provider that can resolve its own GCS / Files API
    /// `fileUri` references (issue #12); a mismatch is caught pre-flight
    /// with `LM-2008`.
    fn accepts_gemini_file_uri(&self) -> bool {
        true
    }
}

/// Fuzz-only shims over the private translation functions above.
///
/// `cargo fuzz` builds the whole dependency graph (including this crate)
/// with `--cfg fuzzing` set, so these functions compile only under
/// `cargo +nightly fuzz run ...` and add nothing to normal builds (`cargo
/// build`/`clippy`/`test` never set this cfg). This is the least invasive
/// way to reach `translate_request`/`translate_response`: no visibility
/// changes to the wire types (`GeminiRequest`/`GeminiResponse` stay
/// private), no new public API surface outside fuzzing builds.
#[cfg(fuzzing)]
pub mod fuzzing {
    use super::{translate_request, translate_response, GeminiResponse};
    use lumen_core::ChatRequest;

    /// Translate an arbitrary `ChatRequest` and serialize the result on
    /// success; must never panic regardless of message/image shape.
    pub fn fuzz_translate_request(req: &ChatRequest) {
        if let Ok(translated) = translate_request(req, "fuzz") {
            let _ = serde_json::to_vec(&translated);
        }
    }

    /// Deserialize arbitrary bytes as a Gemini response and translate
    /// whatever parses; must never panic on malformed or adversarial input.
    pub fn fuzz_translate_response(data: &[u8], requested_model: &str) {
        if let Ok(resp) = serde_json::from_slice::<GeminiResponse>(data) {
            let _ = translate_response(resp, requested_model, "fuzz");
        }
    }
}

impl GoogleProvider {
    /// Open the upstream SSE stream and translate its fragments (shared by
    /// both streaming trait methods).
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
        // `alt=sse` selects SSE framing; the key stays in a header, never the URL.
        let url = format!(
            "{}/v1beta/models/{}:streamGenerateContent?alt=sse",
            self.base_url, req.model
        );
        let body = translate_request(&req, &self.provider_name)?;
        let headers = [("x-goog-api-key", self.api_key.as_deref().unwrap_or(""))];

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
            GoogleTranslator::new(&req.model, &self.provider_name),
        ))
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

    fn request(messages: Vec<ChatMessage>) -> ChatRequest {
        ChatRequest {
            model: "gemini-2.0".to_owned(),
            messages,
            temperature: Some(0.3),
            top_p: None,
            max_tokens: Some(256),
            n: None,
            stop: Some(json!("END")),
            stream: false,
            extra: serde_json::Map::new(),
        }
    }

    #[test]
    fn developer_messages_join_system_instruction_in_order() {
        let out = translate_request(
            &request(vec![
                msg("system", "one"),
                msg("developer", "two"),
                msg("user", "hi"),
            ]),
            "google",
        )
        .unwrap();
        let parts: Vec<Option<&str>> = out
            .system_instruction
            .as_ref()
            .unwrap()
            .parts
            .iter()
            .map(|p| p.text.as_deref())
            .collect();
        assert_eq!(parts, [Some("one"), Some("two")]);
        assert_eq!(out.contents.len(), 1);
        assert_eq!(out.contents[0].role, "user");
    }

    #[test]
    fn request_maps_roles_and_hoists_system() {
        let out = translate_request(
            &request(vec![
                msg("system", "be brief"),
                msg("user", "hi"),
                msg("assistant", "hello"),
                msg("user", "more"),
            ]),
            "google",
        )
        .unwrap();
        assert_eq!(
            out.system_instruction.as_ref().unwrap().parts[0]
                .text
                .as_deref(),
            Some("be brief")
        );
        assert_eq!(out.contents.len(), 3);
        assert_eq!(out.contents[0].role, "user");
        // OpenAI assistant → Gemini model.
        assert_eq!(out.contents[1].role, "model");
        assert_eq!(out.contents[2].role, "user");
        let cfg = out.generation_config.unwrap();
        assert_eq!(cfg.max_output_tokens, Some(256));
        assert_eq!(cfg.stop_sequences, vec!["END".to_owned()]);
    }

    /// Thinking tokens are reported apart from `candidatesTokenCount` but are
    /// part of `totalTokenCount`: they must land in `completion_tokens` and
    /// `completion_tokens_details.reasoning_tokens`.
    #[test]
    fn thoughts_tokens_count_as_completion_and_reasoning_tokens() {
        let resp: GeminiResponse = serde_json::from_value(json!({
            "candidates": [{
                "content": { "parts": [{ "text": "ok" }] },
                "finishReason": "STOP"
            }],
            "usageMetadata": {
                "promptTokenCount": 10,
                "candidatesTokenCount": 4,
                "thoughtsTokenCount": 30,
                "totalTokenCount": 44
            }
        }))
        .unwrap();
        let usage = translate_response(resp, "gemini-2.5-pro", "google")
            .unwrap()
            .usage
            .unwrap();
        assert_eq!(usage.prompt_tokens, 10);
        assert_eq!(usage.completion_tokens, 34);
        assert_eq!(usage.total_tokens, 44);
        assert_eq!(usage.reasoning_tokens(), Some(30));
    }

    /// `toolUsePromptTokenCount` is billed input that `promptTokenCount` does
    /// not include (the documented total is `prompt + tool-use prompt +
    /// thoughts + candidates`): it belongs in `prompt_tokens`, so the parts
    /// add up to the total.
    #[test]
    fn tool_use_prompt_tokens_count_as_prompt_tokens() {
        let resp: GeminiResponse = serde_json::from_value(json!({
            "candidates": [{ "content": { "parts": [{ "text": "ok" }] }, "finishReason": "STOP" }],
            "usageMetadata": {
                "promptTokenCount": 10,
                "toolUsePromptTokenCount": 25,
                "candidatesTokenCount": 4,
                "thoughtsTokenCount": 6,
                "totalTokenCount": 45
            }
        }))
        .unwrap();
        let usage = translate_response(resp, "gemini-2.5-pro", "google")
            .unwrap()
            .usage
            .unwrap();
        assert_eq!(usage.prompt_tokens, 35);
        assert_eq!(usage.completion_tokens, 10);
        assert_eq!(usage.total_tokens, 45);
        assert_eq!(
            usage.total_tokens,
            usage.prompt_tokens + usage.completion_tokens
        );
    }

    /// An absent `totalTokenCount` is computed from the parts, never
    /// reported as 0 next to non-zero parts.
    #[test]
    fn absent_total_token_count_is_computed_from_the_parts() {
        let resp: GeminiResponse = serde_json::from_value(json!({
            "candidates": [{ "content": { "parts": [{ "text": "ok" }] }, "finishReason": "STOP" }],
            "usageMetadata": { "promptTokenCount": 10, "candidatesTokenCount": 4 }
        }))
        .unwrap();
        let usage = translate_response(resp, "gemini-2.0", "google")
            .unwrap()
            .usage
            .unwrap();
        assert_eq!(usage.prompt_tokens, 10);
        assert_eq!(usage.completion_tokens, 4);
        assert_eq!(usage.total_tokens, 14);
    }

    /// An upstream total above the sum of the reported parts is kept (a
    /// category this gateway does not model must not be under-reported); one
    /// below it is raised to the sum.
    #[test]
    fn upstream_total_is_never_below_the_sum_of_the_parts() {
        let usage = |total: u32| {
            let resp: GeminiResponse = serde_json::from_value(json!({
                "candidates": [{ "content": { "parts": [{ "text": "ok" }] }, "finishReason": "STOP" }],
                "usageMetadata": {
                    "promptTokenCount": 10, "candidatesTokenCount": 4, "totalTokenCount": total
                }
            }))
            .unwrap();
            translate_response(resp, "gemini-2.0", "google")
                .unwrap()
                .usage
                .unwrap()
        };
        assert_eq!(usage(20).total_tokens, 20);
        assert_eq!(usage(3).total_tokens, 14);
    }

    /// Without `thoughtsTokenCount` no reasoning breakdown is fabricated.
    #[test]
    fn absent_thoughts_tokens_leave_no_reasoning_breakdown() {
        let resp: GeminiResponse = serde_json::from_value(json!({
            "candidates": [{ "content": { "parts": [{ "text": "ok" }] }, "finishReason": "STOP" }],
            "usageMetadata": {
                "promptTokenCount": 10, "candidatesTokenCount": 4, "totalTokenCount": 14
            }
        }))
        .unwrap();
        let usage = translate_response(resp, "gemini-2.0", "google")
            .unwrap()
            .usage
            .unwrap();
        assert_eq!(usage.completion_tokens, 4);
        assert_eq!(usage.completion_tokens_details, None);
    }

    /// A 200 with `promptFeedback.blockReason` and no candidates is a
    /// content-policy refusal naming the provider, not an empty success.
    #[test]
    fn prompt_level_block_is_content_filtered() {
        let resp: GeminiResponse = serde_json::from_value(json!({
            "promptFeedback": { "blockReason": "SAFETY" },
            "usageMetadata": { "promptTokenCount": 9, "totalTokenCount": 9 }
        }))
        .unwrap();
        let err = translate_response(resp, "gemini-2.0", "google-main").unwrap_err();
        assert!(
            matches!(&err, ProviderError::ContentFiltered { provider, status: 400 } if provider == "google-main"),
            "{err:?}"
        );
    }

    /// Prompt feedback without a block reason, or alongside candidates, is
    /// not a refusal.
    #[test]
    fn prompt_feedback_without_block_reason_is_not_an_error() {
        let resp: GeminiResponse = serde_json::from_value(json!({
            "candidates": [{ "content": { "parts": [{ "text": "ok" }] }, "finishReason": "STOP" }],
            "promptFeedback": { "safetyRatings": [] }
        }))
        .unwrap();
        assert!(translate_response(resp, "gemini-2.0", "google").is_ok());
    }

    /// Tool `parameters` are the same `Schema` type as `responseSchema`: the
    /// keywords Gemini rejects are stripped at every schema level, while a
    /// property that merely happens to be NAMED `additionalProperties` stays.
    #[test]
    fn tool_parameters_are_sanitized_like_response_schema() {
        let mut req = request(vec![msg("user", "hi")]);
        req.extra.insert(
            "tools".to_owned(),
            json!([{
                "type": "function",
                "function": {
                    "name": "lookup",
                    "description": "d",
                    "parameters": {
                        "$schema": "http://json-schema.org/draft-07/schema#",
                        "type": "object",
                        "additionalProperties": false,
                        "properties": {
                            "filter": {
                                "type": "object",
                                "additionalProperties": false,
                                "properties": { "additionalProperties": { "type": "string" } }
                            },
                            "tags": {
                                "type": "array",
                                "items": { "type": "object", "additionalProperties": false }
                            }
                        },
                        "required": ["filter"]
                    }
                }
            }]),
        );
        let out = serde_json::to_value(translate_request(&req, "google").unwrap()).unwrap();
        let params = &out["tools"][0]["functionDeclarations"][0]["parameters"];
        assert!(params.get("$schema").is_none(), "{params}");
        assert!(params.get("additionalProperties").is_none(), "{params}");
        let filter = &params["properties"]["filter"];
        assert!(filter.get("additionalProperties").is_none(), "{filter}");
        assert_eq!(
            filter["properties"]["additionalProperties"]["type"],
            "string"
        );
        assert!(params["properties"]["tags"]["items"]
            .get("additionalProperties")
            .is_none());
        assert_eq!(params["required"], json!(["filter"]));
    }

    fn two_call_response() -> GeminiResponse {
        serde_json::from_value(json!({
            "candidates": [{
                "content": { "parts": [
                    { "functionCall": { "name": "a", "args": {} } },
                    { "functionCall": { "name": "b", "args": {} } }
                ] },
                "finishReason": "STOP"
            }]
        }))
        .unwrap()
    }

    fn call_ids(resp: &ChatResponse) -> Vec<String> {
        resp.choices[0].message.extra["tool_calls"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["id"].as_str().unwrap().to_owned())
            .collect()
    }

    /// Synthesized tool-call ids are unique within a response AND across
    /// responses, so a multi-turn history never repeats one.
    #[test]
    fn synthesized_tool_call_ids_are_unique_across_responses() {
        let first = translate_response(two_call_response(), "g", "google").unwrap();
        let second = translate_response(two_call_response(), "g", "google").unwrap();
        let mut ids = call_ids(&first);
        ids.extend(call_ids(&second));
        assert_eq!(ids.len(), 4);
        let unique: std::collections::HashSet<&String> = ids.iter().collect();
        assert_eq!(unique.len(), 4, "{ids:?}");
        assert!(ids.iter().all(|id| id.starts_with("call_")), "{ids:?}");
    }

    /// The ids produced by two turns replay to the right function names.
    #[test]
    fn synthesized_ids_from_two_turns_replay_to_their_own_names() {
        let mut history = vec![msg("user", "go")];
        let mut expected = Vec::new();
        for names in [["a", "b"], ["c", "d"]] {
            let resp: GeminiResponse = serde_json::from_value(json!({
                "candidates": [{
                    "content": { "parts": [
                        { "functionCall": { "name": names[0], "args": {} } },
                        { "functionCall": { "name": names[1], "args": {} } }
                    ] },
                    "finishReason": "STOP"
                }]
            }))
            .unwrap();
            let out = translate_response(resp, "g", "google").unwrap();
            let ids = call_ids(&out);
            history.push(out.choices[0].message.clone());
            // Answer in reverse order to prove the lookup is by id.
            for (id, name) in ids.iter().zip(names).rev() {
                let mut extra = serde_json::Map::new();
                extra.insert("tool_call_id".to_owned(), json!(id));
                history.push(ChatMessage {
                    role: "tool".to_owned(),
                    content: Some(MessageContent::Text("{}".to_owned())),
                    name: None,
                    extra,
                });
                expected.push(name);
            }
        }
        let body =
            serde_json::to_value(translate_request(&request(history), "google").unwrap()).unwrap();
        let replayed: Vec<String> = body["contents"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|c| c["parts"].as_array().unwrap().iter())
            .filter_map(|p| p.get("functionResponse"))
            .map(|r| r["name"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(replayed, expected);
    }

    /// A `thoughtSignature` on a `functionCall` part survives the round trip:
    /// out on the tool call (where Google's OpenAI-compatible endpoint puts
    /// it), back in as a sibling of the replayed `functionCall`. A call
    /// without one (parallel calls carry it on the first only) gets none.
    #[test]
    fn thought_signature_round_trips_through_the_openai_tool_call() {
        let resp: GeminiResponse = serde_json::from_value(json!({
            "candidates": [{
                "content": { "parts": [
                    { "functionCall": { "name": "a", "args": { "x": 1 } }, "thoughtSignature": "SIG_A" },
                    { "functionCall": { "name": "b", "args": {} } }
                ] },
                "finishReason": "STOP"
            }]
        }))
        .unwrap();
        let out = translate_response(resp, "gemini-3", "google").unwrap();
        let assistant = out.choices[0].message.clone();
        let calls = assistant.extra["tool_calls"].as_array().unwrap();
        assert_eq!(
            calls[0]["extra_content"]["google"]["thought_signature"],
            "SIG_A"
        );
        assert!(calls[1].get("extra_content").is_none(), "{}", calls[1]);

        let body = serde_json::to_value(
            translate_request(&request(vec![msg("user", "go"), assistant]), "google").unwrap(),
        )
        .unwrap();
        let parts = body["contents"][1]["parts"].as_array().unwrap();
        assert_eq!(parts[0]["functionCall"]["name"], "a");
        assert_eq!(parts[0]["thoughtSignature"], "SIG_A");
        assert_eq!(parts[1]["functionCall"]["name"], "b");
        assert!(parts[1].get("thoughtSignature").is_none(), "{}", parts[1]);
    }

    #[test]
    fn response_concatenates_parts_and_maps_usage() {
        let resp = GeminiResponse {
            response_id: None,
            candidates: vec![GeminiCandidate {
                content: GeminiResponseContent {
                    parts: vec![
                        GeminiResponsePart {
                            text: "Hello ".to_owned(),
                            function_call: None,
                            thought_signature: None,
                        },
                        GeminiResponsePart {
                            text: "there".to_owned(),
                            function_call: None,
                            thought_signature: None,
                        },
                    ],
                },
                finish_reason: Some("MAX_TOKENS".to_owned()),
            }],
            prompt_feedback: None,
            usage_metadata: GeminiUsage {
                cached_content: None,
                prompt: 7,
                candidates: 4,
                tool_use_prompt: 0,
                thoughts: None,
                total: Some(11),
            },
        };
        let out = translate_response(resp, "gemini-2.0", "google").unwrap();
        assert_eq!(
            out.choices[0]
                .message
                .content
                .as_ref()
                .map(|c| c.text().into_owned()),
            Some("Hello there".to_owned())
        );
        assert_eq!(out.choices[0].finish_reason.as_deref(), Some("length"));
        assert_eq!(out.usage.unwrap().total_tokens, 11);
        assert_eq!(out.model, "gemini-2.0");
    }

    #[test]
    fn finish_reason_mapping() {
        let map = |r, answered| map_finish_reason("google", Some(r), answered);
        for (reason, expected) in [
            ("STOP", "stop"),
            ("MAX_TOKENS", "length"),
            ("SAFETY", "content_filter"),
            ("SPII", "content_filter"),
            ("LANGUAGE", "content_filter"),
            ("IMAGE_SAFETY", "content_filter"),
            ("OTHER", "stop"),
            ("MALFORMED_FUNCTION_CALL", "stop"),
        ] {
            assert_eq!(
                map(reason, true).unwrap().as_deref(),
                Some(expected),
                "{reason}"
            );
        }
        assert_eq!(map_finish_reason("google", None, false).unwrap(), None);
        for failed in ["MALFORMED_FUNCTION_CALL", "UNEXPECTED_TOOL_CALL"] {
            assert!(matches!(
                map(failed, false),
                Err(ProviderError::Upstream {
                    retryable: true,
                    ..
                })
            ));
        }
    }

    #[test]
    fn a_tool_call_cut_by_the_token_limit_is_reported_as_length() {
        let resp: GeminiResponse = serde_json::from_value(json!({
            "candidates": [{
                "content": { "parts": [{ "functionCall": { "name": "f", "args": {} } }] },
                "finishReason": "MAX_TOKENS"
            }]
        }))
        .unwrap();
        let out = translate_response(resp, "g", "google").unwrap();
        assert_eq!(out.choices[0].finish_reason.as_deref(), Some("length"));
    }

    #[test]
    fn a_response_carries_an_id_a_time_and_the_cached_tokens() {
        let body = json!({
            "responseId": "resp-1",
            "candidates": [{ "content": { "parts": [{ "text": "a" }] }, "finishReason": "STOP" }],
            "usageMetadata": {
                "promptTokenCount": 10_000,
                "cachedContentTokenCount": 9_000,
                "candidatesTokenCount": 5,
                "totalTokenCount": 10_005
            }
        });
        let translate = |body: serde_json::Value| {
            translate_response(serde_json::from_value(body).unwrap(), "g", "google").unwrap()
        };
        let out = translate(body.clone());
        assert_eq!(out.id, "resp-1");
        assert!(out.created > 1_704_067_200);
        let usage = out.usage.unwrap();
        assert_eq!(usage.prompt_tokens, 10_000);
        assert_eq!(usage.total_tokens, 10_005);
        let details = usage.prompt_tokens_details.unwrap();
        assert_eq!(details.cached_tokens, Some(9_000));

        let mut anonymous = body;
        anonymous.as_object_mut().unwrap().remove("responseId");
        let (a, b) = (translate(anonymous.clone()), translate(anonymous));
        assert!(a.id.starts_with("chatcmpl-"));
        assert_ne!(a.id, b.id);
    }

    #[test]
    fn data_uri_image_becomes_inline_data() {
        use lumen_core::{ChatMessage, ChatRequest, ContentPart, ImageUrl, MessageContent};
        let req = ChatRequest {
            model: "gemini".to_owned(),
            messages: vec![ChatMessage {
                role: "user".to_owned(),
                content: Some(MessageContent::Parts(vec![
                    ContentPart {
                        kind: "text".to_owned(),
                        text: Some("what?".to_owned()),
                        image_url: None,
                        extra: serde_json::Map::new(),
                    },
                    ContentPart {
                        kind: "image_url".to_owned(),
                        text: None,
                        image_url: Some(ImageUrl {
                            url: "data:image/jpeg;base64, /9j/".to_owned().replace(' ', ""),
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
        let body = serde_json::to_value(translate_request(&req, "google").unwrap()).unwrap();
        let parts = &body["contents"][0]["parts"];
        assert_eq!(parts[0]["text"], "what?");
        assert_eq!(parts[1]["inline_data"]["mime_type"], "image/jpeg");
        assert_eq!(parts[1]["inline_data"]["data"], "/9j/");
    }

    /// An OpenAI request WITH tools translates to the exact expected Gemini
    /// JSON: `tools[].functionDeclarations`, `toolConfig`, an assistant
    /// `functionCall` part, and a `functionResponse` part (request side).
    #[test]
    fn request_with_tools_matches_expected_gemini_json_exactly() {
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
            model: "gemini-2.0".to_owned(),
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
                    content: Some(MessageContent::Text("18C, sunny".to_owned())),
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

        let out = serde_json::to_value(translate_request(&req, "google").unwrap()).unwrap();
        assert_eq!(
            out,
            json!({
                "contents": [
                    { "role": "user", "parts": [{ "text": "weather in Paris?" }] },
                    { "role": "model", "parts": [{
                        "functionCall": { "name": "get_weather", "args": { "city": "Paris" } }
                    }] },
                    { "role": "user", "parts": [{
                        "functionResponse": {
                            "name": "get_weather",
                            "response": { "result": "18C, sunny" }
                        }
                    }] }
                ],
                "systemInstruction": { "parts": [{ "text": "be brief" }] },
                "generationConfig": { "maxOutputTokens": 1024 },
                "tools": [{
                    "functionDeclarations": [{
                        "name": "get_weather",
                        "description": "Weather lookup",
                        "parameters": {
                            "type": "object",
                            "properties": { "city": { "type": "string" } },
                            "required": ["city"]
                        }
                    }]
                }],
                "toolConfig": { "functionCallingConfig": { "mode": "AUTO" } }
            })
        );
    }

    #[test]
    fn tool_choice_variants_map_to_function_calling_config() {
        assert_eq!(
            translate_tool_choice(&json!("auto")),
            Some(json!({ "functionCallingConfig": { "mode": "AUTO" } }))
        );
        assert_eq!(
            translate_tool_choice(&json!("required")),
            Some(json!({ "functionCallingConfig": { "mode": "ANY" } }))
        );
        assert_eq!(
            translate_tool_choice(&json!("none")),
            Some(json!({ "functionCallingConfig": { "mode": "NONE" } }))
        );
        assert_eq!(
            translate_tool_choice(&json!({
                "type": "function", "function": { "name": "f" }
            })),
            Some(json!({
                "functionCallingConfig": { "mode": "ANY", "allowedFunctionNames": ["f"] }
            }))
        );
        // Unknown shapes are dropped, not guessed.
        assert_eq!(translate_tool_choice(&json!(42)), None);
    }

    #[test]
    fn response_function_call_becomes_openai_tool_calls() {
        let resp = GeminiResponse {
            response_id: None,
            candidates: vec![GeminiCandidate {
                content: GeminiResponseContent {
                    parts: vec![GeminiResponsePart {
                        text: String::new(),
                        function_call: Some(GeminiFunctionCall {
                            name: "get_weather".to_owned(),
                            args: json!({ "city": "Paris" }),
                        }),
                        thought_signature: None,
                    }],
                },
                finish_reason: Some("STOP".to_owned()),
            }],
            prompt_feedback: None,
            usage_metadata: GeminiUsage {
                cached_content: None,
                prompt: 4,
                candidates: 2,
                tool_use_prompt: 0,
                thoughts: None,
                total: Some(6),
            },
        };
        let out = translate_response(resp, "gemini-2.0", "google").unwrap();
        let message = &out.choices[0].message;
        // Pure tool-call message: content is null, tool_calls carry the call.
        assert_eq!(message.content, None);
        let calls = message.extra["tool_calls"].as_array().unwrap();
        assert_eq!(calls[0]["type"], "function");
        assert_eq!(calls[0]["function"]["name"], "get_weather");
        assert_eq!(
            calls[0]["function"]["arguments"],
            json!({ "city": "Paris" }).to_string()
        );
        // A Gemini `STOP` alongside a function call maps to OpenAI `tool_calls`.
        assert_eq!(out.choices[0].finish_reason.as_deref(), Some("tool_calls"));
    }

    #[test]
    fn remote_url_image_is_image_url_not_supported_naming_the_attempted_link() {
        use lumen_core::{ChatMessage, ChatRequest, ContentPart, ImageUrl, MessageContent};
        let req = ChatRequest {
            model: "gemini".to_owned(),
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
        // The provider name passed in is the link actually attempted (which
        // may be a fallback, not the route the LM-2004 pre-flight checked -
        // GH #13), so it must come through in the error unchanged.
        match translate_request(&req, "gemini-fallback") {
            Ok(_) => panic!("expected the remote URL to be rejected"),
            Err(lumen_core::ProviderError::ImageUrlNotSupported { provider }) => {
                assert_eq!(provider, "gemini-fallback");
            }
            Err(other) => panic!("expected ImageUrlNotSupported, got {other:?}"),
        }
    }

    /// Issue #12: a `gs://` GCS URI becomes a `file_data` part carrying the
    /// URI verbatim, with a mime type inferred from the extension.
    #[test]
    fn gcs_uri_becomes_a_file_data_part_with_inferred_mime_type() {
        use lumen_core::{ChatMessage, ChatRequest, ContentPart, ImageUrl, MessageContent};
        let req = ChatRequest {
            model: "gemini".to_owned(),
            messages: vec![ChatMessage {
                role: "user".to_owned(),
                content: Some(MessageContent::Parts(vec![
                    ContentPart {
                        kind: "text".to_owned(),
                        text: Some("what?".to_owned()),
                        image_url: None,
                        extra: serde_json::Map::new(),
                    },
                    ContentPart {
                        kind: "image_url".to_owned(),
                        text: None,
                        image_url: Some(ImageUrl {
                            url: "gs://my-bucket/cat.png".to_owned(),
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
        let body = serde_json::to_value(translate_request(&req, "google").unwrap()).unwrap();
        let parts = &body["contents"][0]["parts"];
        assert_eq!(parts[0]["text"], "what?");
        assert_eq!(parts[1]["file_data"]["file_uri"], "gs://my-bucket/cat.png");
        assert_eq!(parts[1]["file_data"]["mime_type"], "image/png");
        assert!(parts[1].get("inline_data").is_none());
    }

    /// A Gemini Files API URI never carries a file extension; the gateway
    /// omits `mime_type` rather than guessing (Gemini already knows it from
    /// the upload).
    #[test]
    fn gemini_files_api_uri_omits_mime_type_when_extension_is_unknown() {
        use lumen_core::{ChatMessage, ChatRequest, ContentPart, ImageUrl, MessageContent};
        let req = ChatRequest {
            model: "gemini".to_owned(),
            messages: vec![ChatMessage {
                role: "user".to_owned(),
                content: Some(MessageContent::Parts(vec![ContentPart {
                    kind: "image_url".to_owned(),
                    text: None,
                    image_url: Some(ImageUrl {
                        url: "https://generativelanguage.googleapis.com/v1beta/files/abc-123"
                            .to_owned(),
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
        let body = serde_json::to_value(translate_request(&req, "google").unwrap()).unwrap();
        let part = &body["contents"][0]["parts"][0];
        assert_eq!(
            part["file_data"]["file_uri"],
            "https://generativelanguage.googleapis.com/v1beta/files/abc-123"
        );
        assert!(part["file_data"].get("mime_type").is_none());
    }

    /// Issue #72: `response_format: {"type": "json_object"}` maps to Gemini's
    /// native JSON mode instead of being silently dropped.
    #[test]
    fn response_format_json_object_maps_to_response_mime_type() {
        let mut req = request(vec![msg("user", "hi")]);
        req.extra.insert(
            "response_format".to_owned(),
            json!({ "type": "json_object" }),
        );
        let body = serde_json::to_value(translate_request(&req, "google").unwrap()).unwrap();
        assert_eq!(
            body["generationConfig"]["responseMimeType"],
            "application/json"
        );
        assert!(body["generationConfig"].get("responseSchema").is_none());
    }

    /// Issue #72: `json_schema` carries the schema through as `responseSchema`,
    /// with JSON Schema keys Gemini rejects stripped (`additionalProperties`,
    /// `$schema`) - but a *property* named `additionalProperties` survives.
    #[test]
    fn response_format_json_schema_maps_to_sanitized_response_schema() {
        let mut req = request(vec![msg("user", "hi")]);
        req.extra.insert(
            "response_format".to_owned(),
            json!({
                "type": "json_schema",
                "json_schema": {
                    "name": "city",
                    "strict": true,
                    "schema": {
                        "$schema": "https://json-schema.org/draft/2020-12/schema",
                        "type": "object",
                        "additionalProperties": false,
                        "properties": {
                            "name": { "type": "string" },
                            "additionalProperties": { "type": "boolean" },
                            "tags": {
                                "type": "array",
                                "items": { "type": "object", "additionalProperties": false }
                            }
                        },
                        "required": ["name"]
                    }
                }
            }),
        );
        let body = serde_json::to_value(translate_request(&req, "google").unwrap()).unwrap();
        let cfg = &body["generationConfig"];
        assert_eq!(cfg["responseMimeType"], "application/json");
        let schema = &cfg["responseSchema"];
        assert_eq!(schema["type"], "object");
        assert!(schema.get("additionalProperties").is_none());
        assert!(schema.get("$schema").is_none());
        // The property literally named `additionalProperties` is data, not a
        // schema keyword: it must survive.
        assert_eq!(
            schema["properties"]["additionalProperties"]["type"],
            "boolean"
        );
        assert!(schema["properties"]["tags"]["items"]
            .get("additionalProperties")
            .is_none());
    }

    /// Issue #72: `seed` maps to `generationConfig.seed`; `type: "text"` and
    /// unknown response_format shapes emit no JSON-mode fields.
    #[test]
    fn seed_maps_natively_and_text_or_unknown_formats_are_dropped() {
        let mut req = request(vec![msg("user", "hi")]);
        req.extra.insert("seed".to_owned(), json!(42));
        req.extra
            .insert("response_format".to_owned(), json!({ "type": "text" }));
        let body = serde_json::to_value(translate_request(&req, "google").unwrap()).unwrap();
        assert_eq!(body["generationConfig"]["seed"], 42);
        assert!(body["generationConfig"].get("responseMimeType").is_none());

        req.extra
            .insert("response_format".to_owned(), json!({ "type": "surprise" }));
        let body = serde_json::to_value(translate_request(&req, "google").unwrap()).unwrap();
        assert!(body["generationConfig"].get("responseMimeType").is_none());
    }

    /// Issue #91: `frequency_penalty` / `presence_penalty` map to Gemini's
    /// native `generationConfig.frequencyPenalty` / `presencePenalty` instead
    /// of being silently dropped; a non-numeric value is dropped, not guessed.
    #[test]
    fn frequency_and_presence_penalty_map_to_generation_config() {
        let mut req = request(vec![msg("user", "hi")]);
        req.extra.insert("frequency_penalty".to_owned(), json!(0.5));
        req.extra
            .insert("presence_penalty".to_owned(), json!(-0.25));
        let body = serde_json::to_value(translate_request(&req, "google").unwrap()).unwrap();
        assert_eq!(body["generationConfig"]["frequencyPenalty"], 0.5);
        assert_eq!(body["generationConfig"]["presencePenalty"], -0.25);

        // A non-numeric penalty is invalid OpenAI input: dropped, not guessed.
        let mut req = request(vec![msg("user", "hi")]);
        req.extra
            .insert("frequency_penalty".to_owned(), json!("nope"));
        let body = serde_json::to_value(translate_request(&req, "google").unwrap()).unwrap();
        assert!(body["generationConfig"].get("frequencyPenalty").is_none());
        assert!(body["generationConfig"].get("presencePenalty").is_none());
    }

    /// Issue #72: strict mode rejects fields Gemini cannot honor with an
    /// honest 400 (`UnsupportedField` -> LM-1001) BEFORE any upstream call
    /// (the base URL is unroutable on purpose); lenient mode proceeds.
    #[tokio::test]
    async fn strict_mode_rejects_logprobs_and_parallel_tool_calls() {
        use lumen_core::ChatProvider as _;
        use tokio_util::sync::CancellationToken;
        let provider = GoogleProvider::new(
            reqwest::Client::new(),
            "google-test",
            Some("http://127.0.0.1:1".to_owned()),
            Some("goog-test".to_owned()),
        )
        .with_strict(true);

        for (field, value) in [
            ("logprobs", json!(true)),
            ("top_logprobs", json!(5)),
            ("logit_bias", json!({ "50256": -100 })),
            ("parallel_tool_calls", json!(false)),
        ] {
            let mut req = request(vec![msg("user", "hi")]);
            req.extra.insert(field.to_owned(), value);
            let err = provider
                .chat(req.clone(), CancellationToken::new())
                .await
                .unwrap_err();
            assert!(
                matches!(
                    &err,
                    ProviderError::UnsupportedField { provider, field: f }
                        if provider == "google-test" && f == field
                ),
                "expected UnsupportedField for {field}, got {err:?}"
            );
            let err = provider
                .chat_stream(req, CancellationToken::new())
                .await
                .err()
                .expect("stream must be rejected too");
            assert!(matches!(err, ProviderError::UnsupportedField { .. }));
        }
    }

    #[test]
    fn google_provider_accepts_its_own_file_uri() {
        let provider = GoogleProvider::new(
            reqwest::Client::new(),
            "google".to_owned(),
            None,
            Some("goog-test".to_owned()),
        );
        assert!(provider.accepts_gemini_file_uri());
        assert!(!provider.accepts_anthropic_file_id());
        assert!(!provider.accepts_remote_image_url());
    }

    #[test]
    fn google_maps_max_completion_tokens() {
        let mut req = request(vec![msg("user", "hi")]);
        req.max_tokens = None;
        req.extra.insert("max_completion_tokens".into(), json!(500));
        let out = translate_request(&req, "google").unwrap();
        let cfg = out.generation_config.unwrap();
        assert_eq!(cfg.max_output_tokens, Some(500));
    }

    /// `depth` definitions, each using the next one twice.
    fn doubling_schema(depth: usize) -> serde_json::Value {
        let mut defs = serde_json::Map::new();
        for i in 0..depth {
            let next = json!({ "$ref": format!("#/$defs/d{}", i + 1) });
            defs.insert(
                format!("d{i}"),
                json!({ "type": "object", "properties": { "a": next, "b": next } }),
            );
        }
        defs.insert(format!("d{depth}"), json!({ "type": "string" }));
        json!({ "$defs": defs, "$ref": "#/$defs/d0" })
    }

    fn with_schemas(
        tools: usize,
        tool: &serde_json::Value,
        format: Option<serde_json::Value>,
    ) -> ChatRequest {
        let tools: Vec<_> = (0..tools)
            .map(|i| {
                json!({ "type": "function",
                    "function": { "name": format!("f{i}"), "parameters": tool } })
            })
            .collect();
        let mut req = request(vec![msg("user", "hi")]);
        req.extra.insert("tools".to_owned(), json!(tools));
        if let Some(schema) = format {
            req.extra.insert(
                "response_format".to_owned(),
                json!({ "type": "json_schema", "json_schema": { "schema": schema } }),
            );
        }
        req
    }

    #[test]
    fn the_schemas_of_a_request_share_one_budget() {
        // Each of these is far under the limit alone.
        let small = doubling_schema(6);
        assert!(translate_request(&with_schemas(4, &small, None), "google").is_ok());
        let err = translate_request(&with_schemas(400, &small, None), "google")
            .err()
            .expect("refused");
        assert!(matches!(err, ProviderError::UnsupportedInput { .. }));
        let err = lumen_core::GatewayError::from_provider("google", err);
        assert_eq!((err.code(), err.http_status()), ("LM-1001", 400));

        // The response format counts with the tools.
        let half = doubling_schema(10);
        let format = Some(half.clone());
        assert!(translate_request(&with_schemas(1, &half, None), "google").is_ok());
        assert!(translate_request(&with_schemas(0, &half, format.clone()), "google").is_ok());
        assert!(translate_request(&with_schemas(1, &half, format), "google").is_err());
    }

    /// Without references nothing is repeated, so the request's own limits
    /// are enough.
    #[test]
    fn a_large_set_of_ordinary_tools_is_accepted() {
        let properties: serde_json::Map<_, _> = (0..40)
            .map(|i| {
                let text = "What this argument means, in one ordinary sentence of text.";
                let kind = if i % 2 == 0 {
                    json!("string")
                } else {
                    json!(["string", "integer", "null"])
                };
                (
                    format!("argument_{i}"),
                    json!({ "type": kind, "description": text }),
                )
            })
            .collect();
        let required: Vec<_> = properties.keys().collect();
        let tool = json!({ "type": "object", "properties": properties, "required": required,
            "additionalProperties": false });
        for tools in [128, 1_000] {
            assert!(translate_request(&with_schemas(tools, &tool, None), "google").is_ok());
        }
    }

    /// ADR 030: a blocked prompt and a failed generation settle the tokens
    /// they reported.
    #[tokio::test]
    async fn an_answer_that_is_an_error_notes_its_usage() {
        for body in [
            json!({ "promptFeedback": { "blockReason": "SAFETY" } }),
            json!({ "candidates": [{ "finishReason": "MALFORMED_FUNCTION_CALL" }] }),
        ] {
            let mut body = body;
            body["usageMetadata"] = json!({ "promptTokenCount": 25, "candidatesTokenCount": 5 });
            let resp: GeminiResponse = serde_json::from_value(body).unwrap();
            let settled =
                crate::chat::settled_on_error(|| translate_response(resp, "g", "google")).await;
            assert_eq!(settled, (25, 5));
        }
    }

    #[test]
    fn a_tool_result_that_is_no_object_is_sent_as_text_whatever_it_holds() {
        let list = format!("[{}]", vec!["{}"; 150_000].join(","));
        for text in [list.as_str(), "[1]", "{ not json", " {\"a\":1}"] {
            let mut tool = msg("tool", text);
            tool.extra.insert("tool_call_id".into(), json!("c"));
            let body = translate_request(&request(vec![tool]), "google").unwrap();
            let body = serde_json::to_value(body).unwrap();
            let sent = &body["contents"][0]["parts"][0]["functionResponse"]["response"];
            let expected = if text == " {\"a\":1}" {
                json!({ "a": 1 })
            } else {
                json!({ "result": text })
            };
            assert_eq!(*sent, expected);
        }
    }
}
