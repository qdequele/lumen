//! Shared chat helpers.
//!
//! * [`single_shot_stream`] adapts a complete [`ChatResponse`] into a one-frame
//!   [`ChatChunk`] stream (fallback used by providers without native streaming).
//! * [`SseTranslator`] + [`translate_sse_stream`] are the shared plumbing for
//!   providers whose streaming wire format is NOT OpenAI (Anthropic, Google):
//!   upstream bytes → incremental SSE parse → provider-specific event
//!   translation → OpenAI chunks. Translation state is bounded - the full
//!   response text is never accumulated.
//! * [`items_to_sse_bytes`] / [`items_to_chunks`] adapt the translated item
//!   stream to the two `ChatProvider` streaming signatures. The terminal
//!   `data: [DONE]` is emitted only when the translator saw a genuine upstream
//!   terminal event, so a mid-stream upstream death is detectable downstream
//!   (LM-3010 - the server appends the error frame).

use bytes::Bytes;
use futures::stream::{self, BoxStream, StreamExt};
use lumen_core::attempt::Spent;
use lumen_core::{
    ChatChunk, ChatChunkChoice, ChatDelta, ChatRequest, ChatResponse, ProviderError, Usage,
};

use crate::sse::{SseEvent, SseParser};

/// One item of a translated stream: an OpenAI chunk, or the upstream's genuine
/// terminal event (which becomes `data: [DONE]` on the byte path).
#[derive(Debug, Clone, PartialEq)]
pub enum StreamItem {
    /// A translated OpenAI `chat.completion.chunk`.
    Chunk(ChatChunk),
    /// The upstream signalled a clean end of stream.
    Done,
}

/// Provider-specific translation of upstream SSE events into OpenAI chunks.
///
/// Implementations must keep their state bounded: never accumulate the full
/// response content.
pub trait SseTranslator: Send + 'static {
    /// Translate one upstream event into zero or more stream items.
    ///
    /// # Errors
    ///
    /// Returns a [`ProviderError`] if the event is malformed or the upstream
    /// signalled an in-stream error.
    fn translate(&mut self, event: &SseEvent) -> Result<Vec<StreamItem>, ProviderError>;

    /// A chunk with the token counts of the event [`translate`] just failed
    /// on, when it carried any: a generation the upstream reports as failed
    /// is still counted, and the stream settles on that count.
    ///
    /// [`translate`]: SseTranslator::translate
    fn failed_usage(&self) -> Option<ChatChunk>;
}

/// Pipe an upstream byte stream through the incremental SSE parser and a
/// provider translator, yielding translated [`StreamItem`]s. A failure is
/// preceded by its usage ([`SseTranslator::failed_usage`]), unless it is the
/// first thing the stream yields: the request can then be served elsewhere,
/// and the usage is noted on the attempt (ADR 030).
pub fn translate_sse_stream<T: SseTranslator>(
    bytes: BoxStream<'static, Result<Bytes, ProviderError>>,
    translator: T,
) -> BoxStream<'static, Result<StreamItem, ProviderError>> {
    bytes
        .scan(
            (SseParser::new(), translator, false),
            |(parser, translator, started), item| {
                let out: Vec<Result<StreamItem, ProviderError>> = match item {
                    Ok(chunk) => match parser.push(&chunk) {
                        Ok(events) => events
                            .iter()
                            .flat_map(|event| match translator.translate(event) {
                                Ok(items) => {
                                    *started |= !items.is_empty();
                                    items.into_iter().map(Ok).collect::<Vec<_>>()
                                }
                                Err(e) => failed_usage(translator, *started)
                                    .map(|usage| Ok(StreamItem::Chunk(usage)))
                                    .into_iter()
                                    .chain([Err(e)])
                                    .collect(),
                            })
                            .collect(),
                        Err(e) => vec![Err(e)],
                    },
                    Err(e) => vec![Err(e)],
                };
                futures::future::ready(Some(stream::iter(out)))
            },
        )
        .flatten()
        .boxed()
}

/// The usage chunk to send before the failure `translator` just returned, if
/// it counted any token. A stream that has not `started` has no one to send it
/// to: the usage is noted on the attempt instead.
fn failed_usage(translator: &impl SseTranslator, started: bool) -> Option<ChatChunk> {
    let chunk = translator.failed_usage()?;
    let usage = chunk.usage?;
    if !started {
        note_failed_usage(&usage);
        return None;
    }
    (usage.prompt_tokens > 0 || usage.completion_tokens > 0).then_some(chunk)
}

/// Adapt a translated item stream to the `chat_stream_bytes` signature:
/// each chunk becomes a `data: {json}\n\n` frame; the upstream's terminal event
/// becomes `data: [DONE]\n\n`. No `[DONE]` is fabricated - if the upstream dies
/// mid-stream the byte stream simply ends, which the server turns into LM-3010.
pub fn items_to_sse_bytes(
    items: BoxStream<'static, Result<StreamItem, ProviderError>>,
) -> BoxStream<'static, Result<Bytes, ProviderError>> {
    items
        .map(|item| {
            item.map(|item| match item {
                StreamItem::Chunk(chunk) => {
                    let json = serde_json::to_string(&chunk).unwrap_or_else(|_| "{}".to_owned());
                    Bytes::from(format!("data: {json}\n\n"))
                }
                StreamItem::Done => Bytes::from_static(b"data: [DONE]\n\n"),
            })
        })
        .boxed()
}

/// Adapt a translated item stream to the typed `chat_stream` signature
/// (the terminal marker is dropped; the stream just ends).
pub fn items_to_chunks(
    items: BoxStream<'static, Result<StreamItem, ProviderError>>,
) -> BoxStream<'static, Result<ChatChunk, ProviderError>> {
    items
        .filter_map(|item| {
            futures::future::ready(match item {
                Ok(StreamItem::Chunk(chunk)) => Some(Ok(chunk)),
                Ok(StreamItem::Done) => None,
                Err(e) => Some(Err(e)),
            })
        })
        .boxed()
}

/// Prepare an OpenAI-compatible request for streaming: set `stream = true` and
/// ask the upstream to include a final usage chunk (the ADR 003
/// token-accounting hook).
///
/// `stream_options.include_usage` is always `true` upstream, whatever the
/// client sent: usage is what the gateway settles the stream on, and a client
/// opting out would downgrade it to an estimate. The client's other
/// `stream_options` keys are kept. A client that asked for no usage therefore
/// still receives the usage chunk: the passthrough forwards the upstream
/// bytes untouched (ADR 004).
pub fn enable_stream_usage(req: &mut ChatRequest) {
    req.stream = true;
    match req.extra.get_mut("stream_options") {
        Some(serde_json::Value::Object(options)) => {
            options.insert("include_usage".to_owned(), serde_json::Value::Bool(true));
        }
        // Absent, or not an object (`null`): nothing of the client's to keep.
        _ => {
            req.extra.insert(
                "stream_options".to_owned(),
                serde_json::json!({ "include_usage": true }),
            );
        }
    }
}

/// Turn a full [`ChatResponse`] into a single-frame chunk stream.
///
/// Each choice's complete message becomes one delta carrying the whole content
/// (and any `extra` fields such as `tool_calls`), preserving `finish_reason`
/// and `usage`. Valid OpenAI streaming shape, just not incremental.
pub fn single_shot_stream(
    resp: ChatResponse,
) -> BoxStream<'static, Result<ChatChunk, ProviderError>> {
    let chunk = ChatChunk {
        id: resp.id,
        object: "chat.completion.chunk".to_owned(),
        created: resp.created,
        model: resp.model,
        choices: resp
            .choices
            .into_iter()
            .map(|c| ChatChunkChoice {
                index: c.index,
                delta: ChatDelta {
                    role: Some(c.message.role),
                    // `ChatDelta.content` stays a plain string (OpenAI streaming
                    // deltas are never multipart); collapse any image parts to
                    // their text, matching the non-streaming `.text()` idiom.
                    content: c.message.content.map(|c| c.text().into_owned()),
                    extra: c.message.extra,
                },
                finish_reason: c.finish_reason,
            })
            .collect(),
        usage: resp.usage,
    };
    stream::once(async move { Ok(chunk) }).boxed()
}

/// Settle the tokens a provider reported for an answer that is served as an
/// error (ADR 030), with their breakdown: there is no response to carry them.
pub(crate) fn note_failed_usage(usage: &Usage) {
    lumen_core::attempt::note_refused(Spent {
        tokens_in: u64::from(usage.prompt_tokens),
        tokens_out: u64::from(usage.completion_tokens),
        cached_tokens: usage.cached_tokens().map(u64::from),
        cache_write_tokens: usage.cache_write_tokens().map(u64::from),
        reasoning_tokens: usage.reasoning_tokens().map(u64::from),
        ..Spent::default()
    });
}

/// The tokens an attempt owes once `answer` turned out to be an error.
#[cfg(test)]
pub(crate) async fn settled_on_error<T>(
    answer: impl FnOnce() -> Result<T, ProviderError>,
) -> (u64, u64) {
    use lumen_core::attempt::{scope, Attempt, Unfinished};
    let attempt = std::sync::Arc::new(Attempt::default());
    let result = scope(std::sync::Arc::clone(&attempt), async { answer() }).await;
    match attempt.unfinished(result.err().as_ref()) {
        Unfinished::Calls(spent) => (spent.tokens_in, spent.tokens_out),
        _ => (0, 0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::FutureExt;
    use lumen_core::{ChatChoice, ChatMessage, MessageContent};

    fn response() -> ChatResponse {
        ChatResponse {
            id: "cmpl-1".to_owned(),
            object: "chat.completion".to_owned(),
            created: 0,
            model: "m".to_owned(),
            choices: vec![ChatChoice {
                index: 0,
                message: ChatMessage {
                    role: "assistant".to_owned(),
                    content: Some(MessageContent::Text("hello".to_owned())),
                    name: None,
                    extra: serde_json::Map::new(),
                },
                finish_reason: Some("stop".to_owned()),
            }],
            usage: Some(Usage {
                prompt_tokens: 3,
                completion_tokens: 1,
                total_tokens: 4,
                estimated: None,
                prompt_tokens_details: None,
                completion_tokens_details: None,
            }),
            extra: serde_json::Map::new(),
        }
    }

    fn empty_request() -> ChatRequest {
        ChatRequest {
            model: "m".to_owned(),
            messages: Vec::new(),
            temperature: None,
            top_p: None,
            max_tokens: None,
            n: None,
            stop: None,
            stream: false,
            extra: serde_json::Map::new(),
        }
    }

    #[test]
    fn enable_stream_usage_sets_stream_and_default_usage_option() {
        let mut req = empty_request();
        enable_stream_usage(&mut req);
        assert!(req.stream);
        assert_eq!(req.extra["stream_options"]["include_usage"], true);
    }

    #[test]
    fn enable_stream_usage_overrides_a_client_opt_out() {
        // Usage is the gateway's accounting input (ADR 003): a client cannot
        // turn it off upstream.
        let mut req = empty_request();
        req.extra.insert(
            "stream_options".to_owned(),
            serde_json::json!({ "include_usage": false }),
        );
        enable_stream_usage(&mut req);
        assert_eq!(req.extra["stream_options"]["include_usage"], true);
    }

    #[test]
    fn enable_stream_usage_keeps_the_other_client_stream_options() {
        let mut req = empty_request();
        req.extra.insert(
            "stream_options".to_owned(),
            serde_json::json!({ "include_obfuscation": false }),
        );
        enable_stream_usage(&mut req);
        assert_eq!(
            req.extra["stream_options"],
            serde_json::json!({ "include_obfuscation": false, "include_usage": true })
        );
    }

    #[test]
    fn enable_stream_usage_replaces_a_non_object_stream_options() {
        let mut req = empty_request();
        req.extra
            .insert("stream_options".to_owned(), serde_json::Value::Null);
        enable_stream_usage(&mut req);
        assert_eq!(
            req.extra["stream_options"],
            serde_json::json!({ "include_usage": true })
        );
    }

    #[tokio::test]
    async fn emits_one_chunk_carrying_content_finish_and_usage() {
        let chunks: Vec<_> = single_shot_stream(response()).collect().await;
        assert_eq!(chunks.len(), 1);
        let chunk = chunks.into_iter().next().unwrap().unwrap();
        assert_eq!(chunk.object, "chat.completion.chunk");
        assert_eq!(chunk.choices[0].delta.content.as_deref(), Some("hello"));
        assert_eq!(chunk.choices[0].finish_reason.as_deref(), Some("stop"));
        assert_eq!(chunk.usage.unwrap().total_tokens, 4);
    }

    /// Opens on an event that failed and reports its usage.
    struct Failing;

    impl SseTranslator for Failing {
        fn translate(&mut self, _: &SseEvent) -> Result<Vec<StreamItem>, ProviderError> {
            Err(crate::mapping::failed_generation("p", "ERROR"))
        }

        fn failed_usage(&self) -> Option<ChatChunk> {
            Some(ChatChunk {
                id: String::new(),
                object: String::new(),
                created: 0,
                model: String::new(),
                choices: Vec::new(),
                usage: Some(Usage {
                    prompt_tokens: 25,
                    completion_tokens: 5,
                    total_tokens: 30,
                    ..Usage::default()
                }),
            })
        }
    }

    /// ADR 030: before the stream begins there is nobody to send the usage
    /// to, so it is noted on the attempt.
    #[tokio::test]
    async fn a_stream_that_opens_on_a_failure_notes_its_usage() {
        let settled = settled_on_error(|| {
            let bytes = stream::iter([Ok(Bytes::from_static(b"data: {}\n\n"))]).boxed();
            translate_sse_stream(bytes, Failing)
                .next()
                .now_or_never()
                .flatten()
                .expect("an item")
        })
        .await;
        assert_eq!(settled, (25, 5));
    }
}
