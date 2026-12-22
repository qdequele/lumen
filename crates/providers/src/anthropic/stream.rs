//! Anthropic streaming-event translation.
//!
//! Anthropic streams typed SSE events (`message_start`, `content_block_start`,
//! `content_block_delta`, `message_delta`, `message_stop`, ...) rather than
//! OpenAI chunks; this module translates them event by event. Translation
//! state is bounded - ids, usage counters and a content-block→tool-call index
//! map - never the accumulated text (the M4 spec's hard rule).
//!
//! Mapping:
//!
//! * `message_start` → the initial chunk (`delta.role = "assistant"`), and
//!   captures the message id, model and `input_tokens`;
//! * `content_block_start` (`tool_use`) → a `tool_calls` delta with the id,
//!   name and empty arguments (OpenAI tool-call indices are allocated in
//!   order of appearance, independent of Anthropic block indices);
//! * `content_block_delta` - `text_delta` → a content delta,
//!   `input_json_delta` → a `tool_calls` arguments delta;
//! * `message_delta` → the final chunk with the mapped `finish_reason` and
//!   full usage (`input_tokens` from `message_start` + `output_tokens` here);
//! * `message_stop` → the terminal marker (`data: [DONE]` on the byte path);
//! * `ping` and unknown events are ignored; `error` events surface as the
//!   [`ProviderError`] class the same error would have had as an HTTP status
//!   (`overloaded_error` -> retryable upstream 529, `rate_limit_error` ->
//!   rate limited, ...), naming the provider. Only the upstream error *type*
//!   is used - never message bodies, which could echo prompt content.

use std::collections::HashMap;
use std::sync::Arc;

use lumen_core::attempt::{self, Attempt};
use lumen_core::{ChatChunk, ChatChunkChoice, ChatDelta, ProviderError, Usage};
use serde::Deserialize;
use serde_json::json;

use super::{anthropic_usage, map_finish_reason};
use crate::chat::{SseTranslator, StreamItem};
use crate::sse::SseEvent;

/// Translator state for one Anthropic stream. Bounded by construction.
pub(super) struct AnthropicTranslator {
    /// Message id from `message_start` (empty until then).
    id: String,
    /// Model reported by `message_start`, falling back to the requested one.
    model: String,
    /// The provider instance name, for error attribution.
    provider_name: String,
    /// `input_tokens` captured at `message_start`, reported in the final usage.
    input_tokens: u32,
    /// Cache read/write breakdown captured at `message_start` (issue #99).
    /// `None` unless the request used prompt caching, so the streamed final
    /// usage only carries a breakdown the upstream actually reported.
    cache_read_input_tokens: Option<u32>,
    cache_creation_input_tokens: Option<u32>,
    /// Anthropic content-block index → OpenAI tool-call index.
    tool_indices: HashMap<u64, u64>,
    /// Next OpenAI tool-call index to allocate.
    next_tool_index: u64,
    /// Set once `message_stop` or an `error` event was seen; later events are
    /// ignored.
    finished: bool,
    /// What the last event read says was used, reported if it is a failure.
    failed_usage: Option<Usage>,
    /// The attempt this stream belongs to: told the prompt usage and the
    /// thinking the client is not sent, for a stream cut short (ADR 030).
    attempt: Option<Arc<Attempt>>,
}

impl AnthropicTranslator {
    pub(super) fn new(requested_model: &str, provider_name: &str) -> Self {
        Self {
            id: String::new(),
            model: requested_model.to_owned(),
            provider_name: provider_name.to_owned(),
            input_tokens: 0,
            cache_read_input_tokens: None,
            cache_creation_input_tokens: None,
            tool_indices: HashMap::new(),
            next_tool_index: 0,
            finished: false,
            failed_usage: None,
            attempt: attempt::current(),
        }
    }

    /// The OpenAI-compatible prompt-token breakdown captured at
    /// `message_start`, or `None` when the stream reported no cache counts.
    fn prompt_details(&self) -> Option<lumen_core::PromptTokensDetails> {
        if self.cache_read_input_tokens.is_none() && self.cache_creation_input_tokens.is_none() {
            return None;
        }
        Some(lumen_core::PromptTokensDetails {
            cached_tokens: self.cache_read_input_tokens,
            cache_creation_tokens: self.cache_creation_input_tokens,
        })
    }

    /// Build a chunk from the captured id/model plus the given parts.
    fn chunk(
        &self,
        delta: ChatDelta,
        finish_reason: Option<String>,
        usage: Option<Usage>,
    ) -> ChatChunk {
        ChatChunk {
            id: self.id.clone(),
            object: "chat.completion.chunk".to_owned(),
            created: crate::mapping::unix_timestamp(), // Anthropic streams no creation time.
            model: self.model.clone(),
            choices: vec![ChatChunkChoice {
                index: 0,
                delta,
                finish_reason,
            }],
            usage,
        }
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

impl SseTranslator for AnthropicTranslator {
    #[allow(clippy::too_many_lines)] // one arm per event type
    fn translate(&mut self, event: &SseEvent) -> Result<Vec<StreamItem>, ProviderError> {
        if self.finished || event.data.is_empty() {
            return Ok(Vec::new());
        }
        let parsed: AnthropicEvent = serde_json::from_str(&event.data)
            .map_err(|e| ProviderError::Translation(format!("anthropic stream event: {e}")))?;

        match parsed {
            AnthropicEvent::MessageStart { message } => {
                self.id = message.id;
                if !message.model.is_empty() {
                    self.model = message.model;
                }
                self.input_tokens = message.usage.input_tokens;
                self.cache_read_input_tokens = message.usage.cache_read_input_tokens;
                self.cache_creation_input_tokens = message.usage.cache_creation_input_tokens;
                if let Some(attempt) = &self.attempt {
                    let usage = anthropic_usage(self.input_tokens, 0, self.prompt_details());
                    attempt.note_stream_usage(usage);
                }
                Ok(vec![StreamItem::Chunk(self.chunk(
                    ChatDelta {
                        role: Some("assistant".to_owned()),
                        content: Some(String::new()),
                        extra: serde_json::Map::new(),
                    },
                    None,
                    None,
                ))])
            }
            AnthropicEvent::ContentBlockStart {
                index,
                content_block,
            } => match content_block {
                ContentBlock::ToolUse { id, name } => {
                    let tool_index = self.next_tool_index;
                    self.next_tool_index += 1;
                    self.tool_indices.insert(index, tool_index);
                    let delta = Self::tool_calls_delta(json!({
                        "index": tool_index,
                        "id": id,
                        "type": "function",
                        "function": { "name": name, "arguments": "" },
                    }));
                    Ok(vec![StreamItem::Chunk(self.chunk(delta, None, None))])
                }
                // Text blocks open silently; their text arrives as deltas.
                ContentBlock::Other => Ok(Vec::new()),
            },
            AnthropicEvent::ContentBlockDelta { index, delta } => match delta {
                BlockDelta::TextDelta { text } => Ok(vec![StreamItem::Chunk(self.chunk(
                    ChatDelta {
                        role: None,
                        content: Some(text),
                        extra: serde_json::Map::new(),
                    },
                    None,
                    None,
                ))]),
                BlockDelta::InputJsonDelta { partial_json } => {
                    let Some(&tool_index) = self.tool_indices.get(&index) else {
                        // A JSON delta for a block we never saw open: broken stream.
                        return Err(ProviderError::Translation(
                            "anthropic stream: input_json_delta for unknown block".to_owned(),
                        ));
                    };
                    let delta = Self::tool_calls_delta(json!({
                        "index": tool_index,
                        "function": { "arguments": partial_json },
                    }));
                    Ok(vec![StreamItem::Chunk(self.chunk(delta, None, None))])
                }
                // Thinking has no OpenAI equivalent, but it is billed output.
                BlockDelta::ThinkingDelta { thinking } => {
                    if let Some(attempt) = &self.attempt {
                        attempt.note_hidden_output(thinking.map_or(0, |t| t.len()));
                    }
                    Ok(Vec::new())
                }
                // Signature deltas etc. have no OpenAI equivalent.
                BlockDelta::Other => Ok(Vec::new()),
            },
            AnthropicEvent::MessageDelta { delta, usage } => {
                // Cache breakdown captured at message_start rides the final
                // usage chunk (issue #99) and counts toward `prompt_tokens`.
                let usage = anthropic_usage(
                    self.input_tokens,
                    usage.output_tokens,
                    self.prompt_details(),
                );
                self.failed_usage = Some(usage);
                let finish_reason =
                    map_finish_reason(&self.provider_name, delta.stop_reason.as_deref())
                        .inspect_err(|_| self.finished = true)?;
                Ok(vec![StreamItem::Chunk(self.chunk(
                    ChatDelta::default(),
                    finish_reason,
                    Some(usage),
                ))])
            }
            AnthropicEvent::MessageStop => {
                self.finished = true;
                Ok(vec![StreamItem::Done])
            }
            AnthropicEvent::Error { error } => {
                // The stream is over: latch so trailing events are ignored.
                self.finished = true;
                Err(stream_error(&self.provider_name, &error.error_type))
            }
            AnthropicEvent::Ignored => Ok(Vec::new()),
        }
    }

    fn failed_usage(&self) -> Option<ChatChunk> {
        self.failed_usage.map(|usage| ChatChunk {
            choices: Vec::new(),
            ..self.chunk(ChatDelta::default(), None, Some(usage))
        })
    }
}

/// Classify an in-stream `error` event by its `error.type`, as the HTTP
/// status the same error carries outside a stream (Anthropic's documented
/// error table: an in-stream `overloaded_error` "would normally correspond to
/// an HTTP 529"). An unknown type is a generic retryable upstream failure.
/// Only the type is logged, never the message.
fn stream_error(provider: &str, error_type: &str) -> ProviderError {
    let status = match error_type {
        "invalid_request_error" => 400,
        "authentication_error" => 401,
        "billing_error" => 402,
        "permission_error" => 403,
        "not_found_error" => 404,
        "request_too_large" => 413,
        "rate_limit_error" => 429,
        "timeout_error" => 504,
        "overloaded_error" => 529,
        // `api_error` and any type added later.
        _ => 500,
    };
    tracing::warn!(
        provider,
        error_type,
        status,
        "anthropic stream carried an error event"
    );
    crate::mapping::classify_status(provider, status, None)
}

// ---- Wire types (streaming events) ----------------------------------------

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum AnthropicEvent {
    MessageStart {
        message: MessageStart,
    },
    ContentBlockStart {
        index: u64,
        content_block: ContentBlock,
    },
    ContentBlockDelta {
        index: u64,
        delta: BlockDelta,
    },
    MessageDelta {
        delta: MessageDeltaBody,
        #[serde(default)]
        usage: DeltaUsage,
    },
    MessageStop,
    Error {
        error: ErrorBody,
    },
    /// `ping`, `content_block_stop`, and any future event type.
    #[serde(other)]
    Ignored,
}

#[derive(Deserialize)]
struct MessageStart {
    #[serde(default)]
    id: String,
    #[serde(default)]
    model: String,
    #[serde(default)]
    usage: StartUsage,
}

// Field names mirror Anthropic's `message_start` usage JSON keys.
#[allow(clippy::struct_field_names)]
#[derive(Default, Deserialize)]
struct StartUsage {
    #[serde(default)]
    input_tokens: u32,
    /// Cache read/write counts, present only when the request used prompt
    /// caching. `None` -> no breakdown surfaced (issue #99).
    #[serde(default)]
    cache_read_input_tokens: Option<u32>,
    #[serde(default)]
    cache_creation_input_tokens: Option<u32>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ContentBlock {
    ToolUse {
        #[serde(default)]
        id: String,
        #[serde(default)]
        name: String,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum BlockDelta {
    TextDelta {
        text: String,
    },
    InputJsonDelta {
        partial_json: String,
    },
    ThinkingDelta {
        #[serde(default)]
        thinking: Option<String>,
    },
    #[serde(other)]
    Other,
}

#[derive(Default, Deserialize)]
struct MessageDeltaBody {
    #[serde(default)]
    stop_reason: Option<String>,
}

#[derive(Default, Deserialize)]
struct DeltaUsage {
    #[serde(default)]
    output_tokens: u32,
}

#[derive(Deserialize)]
struct ErrorBody {
    #[serde(rename = "type", default)]
    error_type: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    // `json!` literals read better passed by value in test fixtures.
    #[allow(clippy::needless_pass_by_value)]
    fn event(name: &str, data: serde_json::Value) -> SseEvent {
        SseEvent {
            event: Some(name.to_owned()),
            data: data.to_string(),
        }
    }

    fn feed(translator: &mut AnthropicTranslator, events: &[SseEvent]) -> Vec<StreamItem> {
        events
            .iter()
            .flat_map(|e| translator.translate(e).expect("translates"))
            .collect()
    }

    /// Issue #99: cache read/write counts reported in `message_start` ride the
    /// final usage chunk as an OpenAI-compatible `prompt_tokens_details`.
    #[test]
    fn streamed_final_usage_carries_cache_breakdown() {
        let mut t = AnthropicTranslator::new("claude-req", "anthropic-test");
        let items = feed(
            &mut t,
            &[
                event(
                    "message_start",
                    serde_json::json!({
                        "type": "message_start",
                        "message": {
                            "id": "msg_c", "model": "claude-3-5-sonnet",
                            "usage": {
                                "input_tokens": 10,
                                "cache_read_input_tokens": 90,
                                "cache_creation_input_tokens": 40
                            }
                        }
                    }),
                ),
                event(
                    "message_delta",
                    serde_json::json!({
                        "type": "message_delta",
                        "delta": { "stop_reason": "end_turn" },
                        "usage": { "output_tokens": 7 }
                    }),
                ),
            ],
        );
        let StreamItem::Chunk(finish) = &items[1] else {
            panic!("expected finish chunk")
        };
        let usage = finish.usage.expect("usage on final chunk");
        // `input_tokens` (10) excludes cached tokens; OpenAI's `prompt_tokens`
        // includes them: 10 + 90 + 40.
        assert_eq!(usage.prompt_tokens, 140);
        assert_eq!(usage.completion_tokens, 7);
        assert_eq!(usage.total_tokens, 147);
        assert_eq!(usage.cached_tokens(), Some(90));
        assert_eq!(usage.cache_write_tokens(), Some(40));
    }

    /// Without cache counts, the streamed usage carries no breakdown.
    #[test]
    fn streamed_usage_without_cache_has_no_breakdown() {
        let mut t = AnthropicTranslator::new("m", "anthropic-test");
        let items = feed(
            &mut t,
            &[
                event(
                    "message_start",
                    serde_json::json!({
                        "type": "message_start",
                        "message": { "id": "m", "model": "m", "usage": { "input_tokens": 4 } }
                    }),
                ),
                event(
                    "message_delta",
                    serde_json::json!({
                        "type": "message_delta",
                        "delta": { "stop_reason": "end_turn" },
                        "usage": { "output_tokens": 2 }
                    }),
                ),
            ],
        );
        let StreamItem::Chunk(finish) = &items[1] else {
            panic!("expected finish chunk")
        };
        let usage = finish.usage.expect("usage on final chunk");
        assert!(usage.prompt_tokens_details.is_none());
    }

    /// Anthropic streams carry no creation time; each translated chunk must
    /// be stamped with a real unix timestamp instead of the historical
    /// hardcoded `0`.
    #[test]
    fn chunk_created_is_a_real_unix_timestamp_not_zero() {
        let mut t = AnthropicTranslator::new("claude-req", "anthropic-test");
        let items = feed(
            &mut t,
            &[event(
                "message_start",
                serde_json::json!({
                    "type": "message_start",
                    "message": {
                        "id": "msg_abc", "model": "claude-3-5-sonnet",
                        "usage": { "input_tokens": 25 }
                    }
                }),
            )],
        );
        let StreamItem::Chunk(role) = &items[0] else {
            panic!("expected chunk")
        };
        // Sanity-bound against a fixed past instant (2024-01-01 UTC) rather
        // than pinning an exact wall-clock value.
        assert!(role.created > 1_704_067_200);
    }

    /// The criterion-4 fixture: a text + tool_use stream translates to the
    /// expected OpenAI chunk sequence.
    // One long, explicit fixture beats several fragmented ones here.
    #[allow(clippy::too_many_lines)]
    #[test]
    fn full_stream_with_tool_use_translates_to_openai_chunks() {
        let mut t = AnthropicTranslator::new("claude-req", "anthropic-test");
        let items = feed(
            &mut t,
            &[
                event(
                    "message_start",
                    serde_json::json!({
                        "type": "message_start",
                        "message": {
                            "id": "msg_abc", "model": "claude-3-5-sonnet",
                            "usage": { "input_tokens": 25 }
                        }
                    }),
                ),
                event(
                    "content_block_start",
                    serde_json::json!({
                        "type": "content_block_start", "index": 0,
                        "content_block": { "type": "text", "text": "" }
                    }),
                ),
                event(
                    "content_block_delta",
                    serde_json::json!({
                        "type": "content_block_delta", "index": 0,
                        "delta": { "type": "text_delta", "text": "Let me check." }
                    }),
                ),
                event(
                    "content_block_stop",
                    serde_json::json!({ "type": "content_block_stop", "index": 0 }),
                ),
                event(
                    "content_block_start",
                    serde_json::json!({
                        "type": "content_block_start", "index": 1,
                        "content_block": {
                            "type": "tool_use", "id": "toolu_1", "name": "get_weather"
                        }
                    }),
                ),
                event(
                    "content_block_delta",
                    serde_json::json!({
                        "type": "content_block_delta", "index": 1,
                        "delta": { "type": "input_json_delta", "partial_json": "{\"city\":" }
                    }),
                ),
                event(
                    "content_block_delta",
                    serde_json::json!({
                        "type": "content_block_delta", "index": 1,
                        "delta": { "type": "input_json_delta", "partial_json": "\"Paris\"}" }
                    }),
                ),
                event(
                    "message_delta",
                    serde_json::json!({
                        "type": "message_delta",
                        "delta": { "stop_reason": "tool_use" },
                        "usage": { "output_tokens": 17 }
                    }),
                ),
                event(
                    "message_stop",
                    serde_json::json!({ "type": "message_stop" }),
                ),
            ],
        );

        // role chunk, text delta, tool open, 2 arg deltas, finish, Done.
        assert_eq!(items.len(), 7);

        let StreamItem::Chunk(role) = &items[0] else {
            panic!("expected chunk")
        };
        assert_eq!(role.id, "msg_abc");
        assert_eq!(role.model, "claude-3-5-sonnet");
        assert_eq!(role.object, "chat.completion.chunk");
        assert_eq!(role.choices[0].delta.role.as_deref(), Some("assistant"));

        let StreamItem::Chunk(text) = &items[1] else {
            panic!("expected chunk")
        };
        assert_eq!(
            text.choices[0].delta.content.as_deref(),
            Some("Let me check.")
        );

        let StreamItem::Chunk(tool_open) = &items[2] else {
            panic!("expected chunk")
        };
        let calls = &tool_open.choices[0].delta.extra["tool_calls"];
        assert_eq!(calls[0]["index"], 0);
        assert_eq!(calls[0]["id"], "toolu_1");
        assert_eq!(calls[0]["type"], "function");
        assert_eq!(calls[0]["function"]["name"], "get_weather");
        assert_eq!(calls[0]["function"]["arguments"], "");

        let StreamItem::Chunk(arg1) = &items[3] else {
            panic!("expected chunk")
        };
        let calls = &arg1.choices[0].delta.extra["tool_calls"];
        assert_eq!(calls[0]["index"], 0);
        assert_eq!(calls[0]["function"]["arguments"], "{\"city\":");

        let StreamItem::Chunk(finish) = &items[5] else {
            panic!("expected chunk")
        };
        assert_eq!(
            finish.choices[0].finish_reason.as_deref(),
            Some("tool_calls")
        );
        let usage = finish.usage.expect("usage on final chunk");
        assert_eq!(usage.prompt_tokens, 25);
        assert_eq!(usage.completion_tokens, 17);
        assert_eq!(usage.total_tokens, 42);

        assert_eq!(items[6], StreamItem::Done);
    }

    #[test]
    fn tool_call_indices_are_allocated_in_order_of_appearance() {
        // Anthropic block indices 3 and 7 → OpenAI tool indices 0 and 1.
        let mut t = AnthropicTranslator::new("m", "anthropic-test");
        let items = feed(
            &mut t,
            &[
                event(
                    "content_block_start",
                    serde_json::json!({
                        "type": "content_block_start", "index": 3,
                        "content_block": { "type": "tool_use", "id": "a", "name": "f" }
                    }),
                ),
                event(
                    "content_block_start",
                    serde_json::json!({
                        "type": "content_block_start", "index": 7,
                        "content_block": { "type": "tool_use", "id": "b", "name": "g" }
                    }),
                ),
                event(
                    "content_block_delta",
                    serde_json::json!({
                        "type": "content_block_delta", "index": 7,
                        "delta": { "type": "input_json_delta", "partial_json": "{}" }
                    }),
                ),
            ],
        );
        let StreamItem::Chunk(second_args) = &items[2] else {
            panic!("expected chunk")
        };
        assert_eq!(
            second_args.choices[0].delta.extra["tool_calls"][0]["index"],
            1
        );
    }

    #[test]
    fn ping_and_unknown_events_are_ignored() {
        let mut t = AnthropicTranslator::new("m", "anthropic-test");
        let items = feed(
            &mut t,
            &[
                event("ping", serde_json::json!({ "type": "ping" })),
                event(
                    "some_future_event",
                    serde_json::json!({ "type": "some_future_event", "x": 1 }),
                ),
            ],
        );
        assert!(items.is_empty(), "{items:?}");
    }

    fn error_event(error_type: &str) -> SseEvent {
        event(
            "error",
            serde_json::json!({
                "type": "error",
                "error": { "type": error_type, "message": "SECRET DETAIL" }
            }),
        )
    }

    #[test]
    fn overloaded_error_event_is_a_retryable_upstream_error_naming_the_provider() {
        let mut t = AnthropicTranslator::new("m", "anthropic-test");
        let err = t
            .translate(&error_event("overloaded_error"))
            .expect_err("error event fails the stream");
        assert!(
            matches!(
                &err,
                ProviderError::Upstream { provider, status: 529, retryable: true, .. }
                    if provider == "anthropic-test"
            ),
            "{err:?}"
        );
        assert!(!err.to_string().contains("SECRET DETAIL"));
    }

    #[test]
    fn rate_limit_error_event_is_rate_limited() {
        let mut t = AnthropicTranslator::new("m", "anthropic-test");
        let err = t
            .translate(&error_event("rate_limit_error"))
            .expect_err("fails");
        assert!(
            matches!(&err, ProviderError::RateLimited { provider, .. } if provider == "anthropic-test"),
            "{err:?}"
        );
    }

    #[test]
    fn client_and_unknown_error_events_keep_their_class() {
        let mut t = AnthropicTranslator::new("m", "anthropic-test");
        let err = t
            .translate(&error_event("invalid_request_error"))
            .expect_err("fails");
        assert!(
            matches!(
                err,
                ProviderError::Upstream {
                    status: 400,
                    retryable: false,
                    ..
                }
            ),
            "{err:?}"
        );
        let mut t = AnthropicTranslator::new("m", "anthropic-test");
        let err = t
            .translate(&error_event("some_future_error"))
            .expect_err("fails");
        assert!(
            matches!(
                err,
                ProviderError::Upstream {
                    status: 500,
                    retryable: true,
                    ..
                }
            ),
            "{err:?}"
        );
    }

    #[test]
    fn events_after_an_error_event_are_ignored() {
        let mut t = AnthropicTranslator::new("m", "anthropic-test");
        let _ = t
            .translate(&error_event("overloaded_error"))
            .expect_err("fails");
        let late = t
            .translate(&event(
                "content_block_delta",
                serde_json::json!({
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": { "type": "text_delta", "text": "late" }
                }),
            ))
            .expect("ignored after the error");
        assert!(late.is_empty(), "{late:?}");
    }

    #[test]
    fn malformed_event_json_is_a_translation_error() {
        let mut t = AnthropicTranslator::new("m", "anthropic-test");
        let err = t
            .translate(&SseEvent {
                event: Some("message_start".to_owned()),
                data: "{not json".to_owned(),
            })
            .expect_err("malformed JSON fails");
        assert!(matches!(err, ProviderError::Translation(_)));
    }

    #[test]
    fn events_after_message_stop_are_ignored() {
        let mut t = AnthropicTranslator::new("m", "anthropic-test");
        let _ = t
            .translate(&event(
                "message_stop",
                serde_json::json!({ "type": "message_stop" }),
            ))
            .expect("stop ok");
        let items = t
            .translate(&event(
                "content_block_delta",
                serde_json::json!({
                    "type": "content_block_delta", "index": 0,
                    "delta": { "type": "text_delta", "text": "late" }
                }),
            ))
            .expect("ignored");
        assert!(items.is_empty(), "{items:?}");
    }

    /// ADR 030: the prompt usage `message_start` carries and the thinking the
    /// client is not sent are reported, so a stream cut before its final usage
    /// is settled with them.
    #[tokio::test]
    async fn a_stream_reports_its_prompt_usage_and_its_thinking() {
        let attempt = Arc::new(Attempt::default());
        let mut t = attempt::scope(Arc::clone(&attempt), async {
            AnthropicTranslator::new("m", "anthropic-test")
        })
        .await;
        let data = |data: &str| SseEvent {
            event: None,
            data: data.to_owned(),
        };
        feed(
            &mut t,
            &[
                data(
                    r#"{"type":"message_start","message":{"id":"i","model":"m","usage":{"input_tokens":10,"cache_read_input_tokens":90}}}"#,
                ),
                data(
                    r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"four"}}"#,
                ),
            ],
        );
        let usage = attempt.stream_usage().unwrap();
        assert_eq!(usage.prompt_tokens, 100);
        assert_eq!(usage.cached_tokens(), Some(90));
        assert_eq!(attempt.hidden_output(), 4);
    }
}
