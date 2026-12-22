//! Google Gemini streaming translation (`streamGenerateContent?alt=sse`).
//!
//! Gemini streams SSE events whose `data:` payloads are partial
//! `GenerateContentResponse` objects: each carries the next slice of candidate
//! text in `candidates[0].content.parts[].text`; the final one adds a
//! `finishReason` and cumulative `usageMetadata`. There is no explicit
//! terminal event - the translator marks the stream done when it sees a
//! `finishReason`, so an upstream that dies earlier leaves no terminator
//! (LM-3010 downstream). Translation state is bounded: a first-chunk flag and
//! the ids only - content is never accumulated.

use std::sync::Arc;

use lumen_core::attempt::{self, Attempt};
use lumen_core::{ChatChunk, ChatChunkChoice, ChatDelta, ProviderError, Usage};
use serde::Deserialize;
use serde_json::json;

use super::{
    completion_id, map_finish_reason, new_tool_call_id_prefix, prompt_block_error,
    with_thought_signature, GeminiPromptFeedback, GeminiUsage,
};
use crate::chat::{SseTranslator, StreamItem};
use crate::sse::SseEvent;

/// Translator state for one Gemini stream. Bounded by construction.
pub(super) struct GoogleTranslator {
    /// The completion id every chunk carries: the first fragment's
    /// `responseId`, else a synthesized one. Empty until the initial
    /// `role: assistant` chunk is emitted.
    id: String,
    /// When the stream was opened (Gemini sends no creation timestamp).
    created: u64,
    /// The client-requested model (Gemini events do not repeat it).
    model: String,
    /// The provider instance name, for error attribution.
    provider_name: String,
    /// Set once a `finishReason` was seen; later events are ignored.
    finished: bool,
    /// Next OpenAI tool-call index to allocate (Gemini has no block indices).
    next_tool_index: u64,
    /// Prefix of the tool-call ids synthesized for this response, unique
    /// across responses (see [`new_tool_call_id_prefix`]).
    tool_call_id_prefix: String,
    /// Set once any `functionCall` part was forwarded; a trailing Gemini
    /// `STOP` then maps to OpenAI's `tool_calls` rather than `stop`.
    saw_tool_call: bool,
    /// Set once any non-empty text was forwarded.
    saw_text: bool,
    /// What the last event read says was used, reported if it is a failure.
    failed_usage: Option<Usage>,
    /// The attempt this stream belongs to: told the running usage totals, for
    /// a stream cut short (ADR 030).
    attempt: Option<Arc<Attempt>>,
}

impl GoogleTranslator {
    pub(super) fn new(requested_model: &str, provider_name: &str) -> Self {
        Self {
            id: String::new(),
            created: crate::mapping::unix_timestamp(),
            model: requested_model.to_owned(),
            provider_name: provider_name.to_owned(),
            finished: false,
            next_tool_index: 0,
            tool_call_id_prefix: new_tool_call_id_prefix(),
            saw_tool_call: false,
            saw_text: false,
            failed_usage: None,
            attempt: attempt::current(),
        }
    }

    fn chunk(
        &self,
        delta: ChatDelta,
        finish_reason: Option<String>,
        usage: Option<Usage>,
    ) -> ChatChunk {
        ChatChunk {
            id: self.id.clone(),
            object: "chat.completion.chunk".to_owned(),
            created: self.created,
            model: self.model.clone(),
            choices: vec![ChatChunkChoice {
                index: 0,
                delta,
                finish_reason,
            }],
            usage,
        }
    }

    /// The OpenAI `finish_reason` of a fragment, noting what it carries.
    /// Latches the stream when the generation failed ([`map_finish_reason`]).
    fn finish_reason(
        &mut self,
        candidate: &GeminiStreamCandidate,
    ) -> Result<Option<String>, ProviderError> {
        let parts = &candidate.content.parts;
        self.saw_text |= parts.iter().any(|p| !p.text.is_empty());
        self.saw_tool_call |= parts.iter().any(|p| p.function_call.is_some());
        let finish = map_finish_reason(
            &self.provider_name,
            candidate.finish_reason.as_deref(),
            self.saw_text || self.saw_tool_call,
        )
        .inspect_err(|_| self.finished = true)?;
        // Gemini reports `STOP` even for tool calls; OpenAI expects `tool_calls`.
        if self.saw_tool_call && finish.as_deref() == Some("stop") {
            return Ok(Some("tool_calls".to_owned()));
        }
        Ok(finish)
    }

    /// A delta carrying only a `tool_calls` array.
    fn tool_calls_delta(entry: serde_json::Value) -> ChatDelta {
        let mut extra = serde_json::Map::new();
        extra.insert(
            "tool_calls".to_owned(),
            serde_json::Value::Array(vec![entry]),
        );
        ChatDelta {
            role: None,
            content: None,
            extra,
        }
    }
}

impl SseTranslator for GoogleTranslator {
    fn translate(&mut self, event: &SseEvent) -> Result<Vec<StreamItem>, ProviderError> {
        if self.finished || event.data.is_empty() {
            return Ok(Vec::new());
        }
        let parsed: GeminiStreamChunk = serde_json::from_str(&event.data)
            .map_err(|e| ProviderError::Translation(format!("gemini stream event: {e}")))?;

        let usage = parsed.usage_metadata.map(GeminiUsage::into_usage);
        self.failed_usage = usage;
        if let (Some(attempt), Some(usage)) = (&self.attempt, usage) {
            attempt.note_stream_usage(usage);
        }

        // A failure after the 200 is an event holding only `error`. Classified
        // before any chunk, so a stream that opens on it can still be retried.
        if let Some(error) = parsed.error {
            self.finished = true;
            return Err(stream_error(&self.provider_name, &error));
        }

        // A prompt-level block arrives as a candidate-less fragment carrying
        // `promptFeedback.blockReason`; no `finishReason` ever follows. Surface
        // the refusal (LM-2013) and latch, rather than ending without a
        // terminator (which would read as LM-3010 stream interrupted).
        if let Some(err) = prompt_block_error(
            parsed.prompt_feedback.as_ref(),
            !parsed.candidates.is_empty(),
            &self.provider_name,
        ) {
            self.finished = true;
            return Err(err);
        }

        // A failed generation is an error too, also decided before any chunk.
        let candidate = parsed.candidates.into_iter().next();
        let finish = match &candidate {
            Some(candidate) => self.finish_reason(candidate)?,
            None => None,
        };

        let mut items = Vec::new();
        if self.id.is_empty() {
            self.id = completion_id(parsed.response_id);
            items.push(StreamItem::Chunk(self.chunk(
                ChatDelta {
                    role: Some("assistant".to_owned()),
                    content: Some(String::new()),
                    extra: serde_json::Map::new(),
                },
                None,
                None,
            )));
        }

        let Some(candidate) = candidate else {
            // Usage-only / safety-only fragments carry nothing to forward.
            return Ok(items);
        };

        // Separate text from tool calls: Gemini interleaves them as parts, but
        // OpenAI models text as a `content` delta and tool calls as a
        // `tool_calls` delta. Gemini streams each `functionCall` complete (args
        // and all), so one delta per call suffices (no incremental arg deltas).
        let mut text = String::new();
        let mut tool_deltas: Vec<serde_json::Value> = Vec::new();
        for part in candidate.content.parts {
            if let Some(call) = part.function_call {
                let index = self.next_tool_index;
                self.next_tool_index += 1;
                let args = if call.args.is_null() {
                    json!({})
                } else {
                    call.args
                };
                tool_deltas.push(with_thought_signature(
                    json!({
                        "index": index,
                        "id": format!("{}_{index}", self.tool_call_id_prefix),
                        "type": "function",
                        "function": { "name": call.name, "arguments": args.to_string() },
                    }),
                    part.thought_signature,
                ));
            } else {
                text.push_str(&part.text);
            }
        }

        if !text.is_empty() {
            items.push(StreamItem::Chunk(self.chunk(
                ChatDelta {
                    role: None,
                    content: Some(text),
                    extra: serde_json::Map::new(),
                },
                None,
                None,
            )));
        }

        for entry in tool_deltas {
            items.push(StreamItem::Chunk(self.chunk(
                Self::tool_calls_delta(entry),
                None,
                None,
            )));
        }

        if finish.is_some() {
            // The final fragment: emit the finish/usage chunk, then terminate.
            items.push(StreamItem::Chunk(self.chunk(
                ChatDelta::default(),
                finish,
                usage,
            )));
            self.finished = true;
            items.push(StreamItem::Done);
        }
        Ok(items)
    }

    fn failed_usage(&self) -> Option<ChatChunk> {
        self.failed_usage.map(|usage| ChatChunk {
            choices: Vec::new(),
            ..self.chunk(ChatDelta::default(), None, Some(usage))
        })
    }
}

/// Classify an in-stream error by the HTTP status in its `code` (a missing or
/// unusable one is a generic 500). Its message is never logged nor returned.
fn stream_error(provider: &str, error: &serde_json::Value) -> ProviderError {
    let status = error
        .get("code")
        .and_then(serde_json::Value::as_u64)
        .and_then(|code| u16::try_from(code).ok())
        .filter(|code| (400..=599).contains(code))
        .unwrap_or(500);
    tracing::warn!(provider, status, "gemini stream carried an error event");
    crate::mapping::classify_status(provider, status, None)
}

// ---- Wire types (streaming fragments) --------------------------------------

#[derive(Deserialize)]
struct GeminiStreamChunk {
    #[serde(rename = "responseId", default)]
    response_id: Option<String>,
    #[serde(default)]
    error: Option<serde_json::Value>,
    #[serde(default)]
    candidates: Vec<GeminiStreamCandidate>,
    #[serde(rename = "usageMetadata", default)]
    usage_metadata: Option<GeminiUsage>,
    #[serde(rename = "promptFeedback", default)]
    prompt_feedback: Option<GeminiPromptFeedback>,
}

#[derive(Deserialize)]
struct GeminiStreamCandidate {
    #[serde(default)]
    content: GeminiStreamContent,
    #[serde(rename = "finishReason", default)]
    finish_reason: Option<String>,
}

#[derive(Default, Deserialize)]
struct GeminiStreamContent {
    #[serde(default)]
    parts: Vec<GeminiStreamPart>,
}

#[derive(Deserialize)]
struct GeminiStreamPart {
    #[serde(default)]
    text: String,
    #[serde(rename = "functionCall", default)]
    function_call: Option<GeminiStreamFunctionCall>,
    /// Opaque signature to replay with the call (see
    /// [`with_thought_signature`]).
    #[serde(rename = "thoughtSignature", default)]
    thought_signature: Option<String>,
}

/// A streamed tool call. Gemini sends the whole call (name and complete args)
/// in one part rather than incremental argument deltas.
#[derive(Deserialize)]
struct GeminiStreamFunctionCall {
    #[serde(default)]
    name: String,
    #[serde(default)]
    args: serde_json::Value,
}

#[cfg(test)]
mod tests {
    use super::*;

    // `json!` literals read better passed by value in test fixtures.
    #[allow(clippy::needless_pass_by_value)]
    fn event(data: serde_json::Value) -> SseEvent {
        SseEvent {
            event: None,
            data: data.to_string(),
        }
    }

    #[test]
    fn stream_fragments_translate_to_role_text_finish_and_done() {
        let mut t = GoogleTranslator::new("gemini-2.0", "google-test");
        let first = t
            .translate(&event(serde_json::json!({
                "candidates": [
                    { "content": { "parts": [{ "text": "Hello" }], "role": "model" } }
                ]
            })))
            .expect("translates");
        // First fragment: role chunk + text delta.
        assert_eq!(first.len(), 2);
        let StreamItem::Chunk(role) = &first[0] else {
            panic!("expected chunk")
        };
        assert_eq!(role.choices[0].delta.role.as_deref(), Some("assistant"));
        assert_eq!(role.model, "gemini-2.0");
        let StreamItem::Chunk(text) = &first[1] else {
            panic!("expected chunk")
        };
        assert_eq!(text.choices[0].delta.content.as_deref(), Some("Hello"));

        let last = t
            .translate(&event(serde_json::json!({
                "candidates": [{
                    "content": { "parts": [{ "text": " world" }], "role": "model" },
                    "finishReason": "STOP"
                }],
                "usageMetadata": {
                    "promptTokenCount": 6, "candidatesTokenCount": 2, "totalTokenCount": 8
                }
            })))
            .expect("translates");
        // Final fragment: text delta + finish chunk (with usage) + Done.
        assert_eq!(last.len(), 3);
        let StreamItem::Chunk(text) = &last[0] else {
            panic!("expected chunk")
        };
        assert_eq!(text.choices[0].delta.content.as_deref(), Some(" world"));
        let StreamItem::Chunk(finish) = &last[1] else {
            panic!("expected chunk")
        };
        assert_eq!(finish.choices[0].finish_reason.as_deref(), Some("stop"));
        let usage = finish.usage.expect("usage");
        assert_eq!(usage.prompt_tokens, 6);
        assert_eq!(usage.completion_tokens, 2);
        assert_eq!(usage.total_tokens, 8);
        assert_eq!(last[2], StreamItem::Done);
    }

    #[test]
    fn stream_function_call_becomes_tool_calls_delta_and_tool_calls_finish() {
        let mut t = GoogleTranslator::new("gemini-2.0", "google-test");
        let items = t
            .translate(&event(serde_json::json!({
                "candidates": [{
                    "content": {
                        "role": "model",
                        "parts": [{
                            "functionCall": { "name": "get_weather", "args": { "city": "Paris" } }
                        }]
                    },
                    "finishReason": "STOP"
                }],
                "usageMetadata": {
                    "promptTokenCount": 5, "candidatesTokenCount": 3, "totalTokenCount": 8
                }
            })))
            .expect("translates");

        // role chunk, tool-call delta, finish chunk, Done.
        assert_eq!(items.len(), 4);
        let StreamItem::Chunk(role) = &items[0] else {
            panic!("expected chunk")
        };
        assert_eq!(role.choices[0].delta.role.as_deref(), Some("assistant"));

        let StreamItem::Chunk(tool) = &items[1] else {
            panic!("expected chunk")
        };
        let calls = &tool.choices[0].delta.extra["tool_calls"];
        assert_eq!(calls[0]["index"], 0);
        assert_eq!(calls[0]["type"], "function");
        assert_eq!(calls[0]["function"]["name"], "get_weather");
        assert_eq!(
            calls[0]["function"]["arguments"],
            serde_json::json!({ "city": "Paris" }).to_string()
        );

        let StreamItem::Chunk(finish) = &items[2] else {
            panic!("expected chunk")
        };
        // A trailing Gemini `STOP` with a function call maps to `tool_calls`.
        assert_eq!(
            finish.choices[0].finish_reason.as_deref(),
            Some("tool_calls")
        );
        assert_eq!(finish.usage.expect("usage").total_tokens, 8);
        assert_eq!(items[3], StreamItem::Done);
    }

    #[test]
    fn max_tokens_finish_maps_to_length() {
        let mut t = GoogleTranslator::new("g", "google-test");
        let items = t
            .translate(&event(serde_json::json!({
                "candidates": [{
                    "content": { "parts": [] },
                    "finishReason": "MAX_TOKENS"
                }]
            })))
            .expect("translates");
        // role + finish + Done (no text).
        let StreamItem::Chunk(finish) = &items[1] else {
            panic!("expected chunk")
        };
        assert_eq!(finish.choices[0].finish_reason.as_deref(), Some("length"));
    }

    #[test]
    fn stream_usage_folds_thoughts_into_completion_tokens() {
        let mut t = GoogleTranslator::new("g", "google-test");
        let items = t
            .translate(&event(serde_json::json!({
                "candidates": [{ "content": { "parts": [{ "text": "x" }] }, "finishReason": "STOP" }],
                "usageMetadata": {
                    "promptTokenCount": 10,
                    "candidatesTokenCount": 4,
                    "thoughtsTokenCount": 30,
                    "totalTokenCount": 44
                }
            })))
            .expect("ok");
        let usage = items
            .iter()
            .find_map(|i| match i {
                StreamItem::Chunk(c) => c.usage,
                StreamItem::Done => None,
            })
            .expect("usage");
        assert_eq!(usage.completion_tokens, 34);
        assert_eq!(usage.total_tokens, 44);
        assert_eq!(usage.reasoning_tokens(), Some(30));
    }

    #[test]
    fn stream_usage_counts_tool_use_prompt_and_computes_an_absent_total() {
        let mut t = GoogleTranslator::new("g", "google-test");
        let items = t
            .translate(&event(serde_json::json!({
                "candidates": [{ "content": { "parts": [{ "text": "x" }] }, "finishReason": "STOP" }],
                "usageMetadata": {
                    "promptTokenCount": 10,
                    "toolUsePromptTokenCount": 25,
                    "candidatesTokenCount": 4
                }
            })))
            .expect("ok");
        let usage = items
            .iter()
            .find_map(|i| match i {
                StreamItem::Chunk(c) => c.usage,
                StreamItem::Done => None,
            })
            .expect("usage");
        assert_eq!(usage.prompt_tokens, 35);
        assert_eq!(usage.completion_tokens, 4);
        assert_eq!(usage.total_tokens, 39);
    }

    /// A prompt-level block is a content-filter refusal (and latches), not a
    /// silently unterminated stream.
    #[test]
    fn prompt_level_block_is_content_filtered_and_latches() {
        let mut t = GoogleTranslator::new("g", "google-test");
        let err = t
            .translate(&event(serde_json::json!({
                "promptFeedback": { "blockReason": "PROHIBITED_CONTENT" },
                "usageMetadata": { "promptTokenCount": 3, "totalTokenCount": 3 }
            })))
            .expect_err("blocked");
        assert!(
            matches!(&err, ProviderError::ContentFiltered { provider, status: 400 } if provider == "google-test"),
            "{err:?}"
        );
        let late = t
            .translate(&event(serde_json::json!({
                "candidates": [{ "content": { "parts": [{ "text": "late" }] } }]
            })))
            .expect("ok");
        assert!(late.is_empty(), "{late:?}");
    }

    /// Two streams never synthesize the same tool-call id, and two calls in
    /// one stream differ by index.
    #[test]
    fn stream_tool_call_ids_are_unique_across_streams() {
        let fragment = serde_json::json!({
            "candidates": [{
                "content": { "parts": [
                    { "functionCall": { "name": "a", "args": {} } },
                    { "functionCall": { "name": "b", "args": {} } }
                ] },
                "finishReason": "STOP"
            }]
        });
        let mut ids = Vec::new();
        for _ in 0..2 {
            let mut t = GoogleTranslator::new("g", "google-test");
            for item in t.translate(&event(fragment.clone())).expect("ok") {
                if let StreamItem::Chunk(c) = item {
                    if let Some(calls) = c.choices[0].delta.extra.get("tool_calls") {
                        ids.push(calls[0]["id"].as_str().expect("id").to_owned());
                    }
                }
            }
        }
        assert_eq!(ids.len(), 4);
        let unique: std::collections::HashSet<&String> = ids.iter().collect();
        assert_eq!(unique.len(), 4, "{ids:?}");
    }

    /// A streamed `functionCall` part's `thoughtSignature` rides the tool-call
    /// delta, so the client can send it back with the call.
    #[test]
    fn stream_function_call_carries_its_thought_signature() {
        let mut t = GoogleTranslator::new("g", "google-test");
        let items = t
            .translate(&event(serde_json::json!({
                "candidates": [{
                    "content": { "parts": [{
                        "functionCall": { "name": "a", "args": {} },
                        "thoughtSignature": "SIG_A"
                    }] },
                    "finishReason": "STOP"
                }]
            })))
            .expect("ok");
        let StreamItem::Chunk(tool) = &items[1] else {
            panic!("expected chunk")
        };
        assert_eq!(
            tool.choices[0].delta.extra["tool_calls"][0]["extra_content"]["google"]
                ["thought_signature"],
            "SIG_A"
        );
    }

    #[test]
    fn fragments_after_finish_are_ignored() {
        let mut t = GoogleTranslator::new("g", "google-test");
        let _ = t
            .translate(&event(serde_json::json!({
                "candidates": [{ "content": { "parts": [] }, "finishReason": "STOP" }]
            })))
            .expect("ok");
        let late = t
            .translate(&event(serde_json::json!({
                "candidates": [{ "content": { "parts": [{ "text": "late" }] } }]
            })))
            .expect("ok");
        assert!(late.is_empty(), "{late:?}");
    }

    #[test]
    fn malformed_fragment_is_a_translation_error() {
        let mut t = GoogleTranslator::new("g", "google-test");
        let err = t
            .translate(&SseEvent {
                event: None,
                data: "not json".to_owned(),
            })
            .expect_err("fails");
        assert!(matches!(err, ProviderError::Translation(_)));
    }

    #[test]
    fn candidate_less_keepalive_fragments_forward_nothing() {
        let mut t = GoogleTranslator::new("g", "google-test");
        let first = t.translate(&event(serde_json::json!({}))).expect("ok");
        // Only the initial role chunk, no content.
        assert_eq!(first.len(), 1);
        let again = t.translate(&event(serde_json::json!({}))).expect("ok");
        assert!(again.is_empty(), "{again:?}");
    }

    #[test]
    fn an_error_event_is_classified_before_any_chunk() {
        for (code, rate_limited) in [(429, true), (503, false)] {
            let mut t = GoogleTranslator::new("g", "google-test");
            let err = t
                .translate(&event(json!({
                    "error": { "code": code, "message": "SECRET", "status": "X" }
                })))
                .expect_err("an error, not a role chunk");
            assert_eq!(
                matches!(err, ProviderError::RateLimited { .. }),
                rate_limited,
                "{err:?}"
            );
            assert!(!format!("{err} {err:?}").contains("SECRET"));
            // The stream is over.
            let after = t
                .translate(&event(
                    json!({ "candidates": [{ "content": { "parts": [{ "text": "x" }] } }] }),
                ))
                .unwrap();
            assert_eq!(after.len(), 0);
        }
    }

    #[test]
    fn a_failed_function_call_is_an_error_unless_something_was_sent() {
        let failed = json!({ "candidates": [{ "finishReason": "MALFORMED_FUNCTION_CALL" }] });
        let mut t = GoogleTranslator::new("g", "google-test");
        assert!(t.translate(&event(failed.clone())).is_err());

        let mut t = GoogleTranslator::new("g", "google-test");
        t.translate(&event(
            json!({ "candidates": [{ "content": { "parts": [{ "text": "x" }] } }] }),
        ))
        .unwrap();
        let items = t.translate(&event(failed)).unwrap();
        assert!(matches!(items.last(), Some(StreamItem::Done)));
    }

    #[test]
    fn every_chunk_of_a_stream_has_the_same_id_and_time() {
        for (id, expected) in [(Some("resp-1"), "resp-1"), (None, "chatcmpl-")] {
            let mut t = GoogleTranslator::new("g", "google-test");
            let mut fragment = json!({
                "candidates": [{ "content": { "parts": [{ "text": "x" }] } }],
            });
            if let Some(id) = id {
                fragment["responseId"] = json!(id);
            }
            let mut items = t.translate(&event(fragment)).unwrap();
            items.extend(
                t.translate(&event(json!({
                    "candidates": [{ "finishReason": "STOP" }],
                    "usageMetadata": { "promptTokenCount": 9, "cachedContentTokenCount": 8 }
                })))
                .unwrap(),
            );
            let chunks: Vec<&ChatChunk> = items
                .iter()
                .filter_map(|i| match i {
                    StreamItem::Chunk(c) => Some(c),
                    StreamItem::Done => None,
                })
                .collect();
            assert!(chunks.len() >= 3);
            for c in &chunks {
                assert!(c.id.starts_with(expected), "{}", c.id);
                assert_eq!(c.id, chunks[0].id);
                assert_eq!(c.created, chunks[0].created);
                assert!(c.created > 1_704_067_200);
            }
            let usage = chunks[chunks.len() - 1].usage.unwrap();
            assert_eq!(usage.prompt_tokens_details.unwrap().cached_tokens, Some(8));
        }
    }

    /// ADR 030: the running usage totals are reported with every fragment, so
    /// a stream cut before its last one is settled with them.
    #[tokio::test]
    async fn a_stream_reports_its_running_usage() {
        let attempt = Arc::new(Attempt::default());
        let mut t = attempt::scope(Arc::clone(&attempt), async {
            GoogleTranslator::new("g", "google-test")
        })
        .await;
        t.translate(&event(serde_json::json!({
            "candidates": [{ "content": { "parts": [{ "text": "Hel" }], "role": "model" } }],
            "usageMetadata": { "promptTokenCount": 50, "candidatesTokenCount": 2, "totalTokenCount": 52 }
        })))
        .expect("translates");
        let usage = attempt.stream_usage().expect("reported");
        assert_eq!((usage.prompt_tokens, usage.completion_tokens), (50, 2));
    }
}
