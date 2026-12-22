//! Guard on the byte streams forwarded as the upstream sent them (ADR 004).
//!
//! An OpenAI-compatible upstream may answer 200 and still have nothing to
//! say: comments while the request waits in its queue, then an `error` event
//! or the end of the stream. [`guard_errors`] sits between the upstream and
//! the first-frame peek (ADR 005) and gives it what a translating provider
//! gives:
//!
//! * nothing is released before the first complete event with data, so the
//!   request can still be retried or served by a fallback until then;
//! * an event with a top-level `error` ends the stream with the
//!   [`ProviderError`] the same answer would be outside a stream. The
//!   upstream's message is logged like any other one and never forwarded.
//!   Once the stream has begun, the token counts of that event are sent
//!   first, in a chunk of their own: the stream settles on them. Before that
//!   they are noted on the attempt (ADR 030).
//!
//! Every other byte is forwarded unchanged, in the upstream's own chunks. Only
//! an event still missing its end is held back (a client could not use it
//! either), up to [`MAX_HELD_BYTES`].

use std::collections::VecDeque;

use bytes::Bytes;
use futures::stream::{self, BoxStream, StreamExt};
use lumen_core::{ChatChunk, ProviderError, Usage};
use serde::Deserialize;
use serde_json::Value;

use crate::mapping::classify_error;

/// Most bytes held back while an event is incomplete. Past it they are
/// forwarded unchecked: an event this large is an answer, not an error.
const MAX_HELD_BYTES: usize = 256 * 1024;

/// Most bytes of comments held back while the upstream has sent nothing else.
/// Past it they are dropped: they only keep the connection alive.
const MAX_HELD_COMMENTS: usize = 8 * 1024;

type ByteStream = BoxStream<'static, Result<Bytes, ProviderError>>;

/// Forward `inner`, turning an in-stream error event into an error (see the
/// module docs).
pub(crate) fn guard_errors(inner: ByteStream, provider: &str) -> ByteStream {
    let guard = Guard {
        inner,
        provider: provider.to_owned(),
        started: false,
        held: Vec::new(),
        held_bytes: 0,
        ready: VecDeque::new(),
        ended: false,
    };
    stream::unfold(guard, |mut guard| async move {
        let item = guard.next().await?;
        Some((item, guard))
    })
    .boxed()
}

struct Guard {
    inner: ByteStream,
    provider: String,
    /// Whether an event with data was seen: the stream has begun.
    started: bool,
    /// Chunks (or ends of chunks) not released yet, in order.
    held: Vec<Bytes>,
    held_bytes: usize,
    /// What can be forwarded.
    ready: VecDeque<Result<Bytes, ProviderError>>,
    ended: bool,
}

impl Guard {
    async fn next(&mut self) -> Option<Result<Bytes, ProviderError>> {
        loop {
            if let Some(item) = self.ready.pop_front() {
                return Some(item);
            }
            if self.ended {
                return None;
            }
            match self.inner.next().await {
                Some(Ok(chunk)) => self.push(chunk),
                Some(Err(error)) => {
                    self.ended = true;
                    // What the client has begun to receive stays complete.
                    if self.started {
                        self.release();
                    }
                    self.ready.push_back(Err(error));
                }
                None => {
                    self.ended = true;
                    self.finish();
                }
            }
        }
    }

    /// Take one upstream chunk: check and release the events it completes.
    fn push(&mut self, chunk: Bytes) {
        // The end of the last complete event, also when its blank line is
        // split between the held bytes and this chunk.
        let Some(end) = self.last_event_end(&chunk) else {
            self.hold(chunk);
            if self.held_bytes > MAX_HELD_BYTES {
                self.started = true;
                self.release();
            }
            return;
        };
        let mut head = chunk;
        let tail = head.split_off(end);
        self.hold(head);
        self.check_and_release();
        if !self.ended && !tail.is_empty() {
            self.hold(tail);
        }
    }

    /// The upstream closed: what is held is its last, unterminated event.
    fn finish(&mut self) {
        // Comments alone are an empty stream, which the peek reports.
        self.check_and_release();
    }

    fn hold(&mut self, bytes: Bytes) {
        if !bytes.is_empty() {
            self.held_bytes += bytes.len();
            self.held.push(bytes);
        }
    }

    fn release(&mut self) {
        self.held_bytes = 0;
        self.ready.extend(self.held.drain(..).map(Ok));
    }

    /// Check the held events, then release them if the stream has begun.
    fn check_and_release(&mut self) {
        // One contiguous view: a copy only when an event spans chunks.
        let joined;
        let bytes: &[u8] = match self.held.as_slice() {
            [] => return,
            [one] => one,
            many => {
                joined = many.concat();
                &joined
            }
        };
        if !self.started || mentions_error(bytes) {
            let checked = check_events(bytes, &self.provider);
            self.started |= checked.has_data;
            if let Some((at, error, usage)) = checked.error {
                // The events before the error were the client's.
                let before = Bytes::copy_from_slice(&bytes[..at]);
                self.held.clear();
                self.ended = true;
                if self.started && !before.is_empty() {
                    self.ready.push_back(Ok(before));
                }
                match usage {
                    Some(usage) if self.started => {
                        self.ready.push_back(Ok(usage_event(usage)));
                    }
                    Some(usage) => crate::chat::note_failed_usage(&usage),
                    None => {}
                }
                self.ready.push_back(Err(error));
                return;
            }
        }
        if self.started {
            self.release();
        } else if self.held_bytes > MAX_HELD_COMMENTS {
            self.held.clear();
            self.held_bytes = 0;
        }
    }

    /// Offset in `chunk` right after the last event it completes.
    ///
    /// A line feed ends an event when the line it closes is empty. `[DONE]`,
    /// the last event, ends as soon as it is there: some servers leave its
    /// blank line or even its line feed out and keep the connection open.
    fn last_event_end(&self, chunk: &[u8]) -> Option<usize> {
        if self.ends_with_done(chunk) {
            return Some(chunk.len());
        }
        (0..chunk.len()).rev().find_map(|i| {
            let ends = chunk[i] == b'\n' && {
                let line = &chunk[..i];
                let line = line.strip_suffix(b"\r").unwrap_or(line);
                match line.last() {
                    Some(b'\n') => true,
                    Some(_) => line.ends_with(b"[DONE]") || self.ends_with_done(line),
                    // The line began in an earlier chunk.
                    None => self.held_ends_with(b""),
                }
            };
            ends.then_some(i + 1)
        })
    }

    /// Whether the held bytes and then `bytes` end with a line that is
    /// exactly the `[DONE]` event.
    fn ends_with_done(&self, bytes: &[u8]) -> bool {
        if bytes.last() != Some(&b']') {
            return false;
        }
        let line_start = bytes.iter().rposition(|b| *b == b'\n');
        [b"data: [DONE]".as_slice(), b"data:[DONE]"]
            .iter()
            .any(|done| match line_start {
                Some(at) => bytes[at + 1..] == **done,
                None => done
                    .strip_suffix(bytes)
                    .is_some_and(|begun| self.held_ends_with(begun)),
            })
    }

    /// Whether the held bytes end with a line that is exactly `line`, not
    /// terminated yet (a final `\r` is part of the terminator). Nothing held
    /// is the start of a line.
    fn held_ends_with(&self, line: &[u8]) -> bool {
        let mut last = self.held.iter().rev().flat_map(|b| b.iter().rev());
        if !line.iter().rev().all(|b| last.next() == Some(b)) {
            return false;
        }
        match last.next() {
            None | Some(b'\n') => true,
            Some(b'\r') if line.is_empty() => last.next().is_none_or(|b| *b == b'\n'),
            Some(_) => false,
        }
    }
}

/// The token counts of a failed generation, as the usage chunk an
/// OpenAI-compatible stream ends with. Only the counts are the upstream's.
fn usage_event(usage: Usage) -> Bytes {
    let chunk = ChatChunk {
        id: String::new(),
        object: "chat.completion.chunk".to_owned(),
        created: crate::mapping::unix_timestamp(),
        model: String::new(),
        choices: Vec::new(),
        usage: Some(usage),
    };
    let json = serde_json::to_string(&chunk).unwrap_or_else(|_| "{}".to_owned());
    Bytes::from(format!("data: {json}\n\n"))
}

/// Cheap filter: whether the bytes hold the JSON string `"error"`, as a key
/// (`{"error": ...}`) or a value (`{"object": "error"}`). Inside a JSON
/// string its quotes would be escaped, so an answer about errors is not
/// parsed.
fn mentions_error(bytes: &[u8]) -> bool {
    const NEEDLE: &[u8] = b"\"error\"";
    bytes.windows(NEEDLE.len()).any(|w| w == NEEDLE)
}

#[derive(Default)]
struct Checked {
    /// Whether an event with data came before any error.
    has_data: bool,
    /// The offset of the first error event, the error, and the token counts
    /// that came with it.
    error: Option<(usize, ProviderError, Option<Usage>)>,
}

/// Read the events of `bytes` up to the first error.
fn check_events(bytes: &[u8], provider: &str) -> Checked {
    let mut checked = Checked::default();
    let mut event_start = 0;
    let mut offset = 0;
    for line in bytes.split_inclusive(|b| *b == b'\n') {
        let start = offset;
        offset += line.len();
        let text = line.trim_ascii_end();
        if text.is_empty() {
            event_start = offset;
            continue;
        }
        // LLM upstreams send one `data` line per event (a JSON object).
        let Some(data) = text.strip_prefix(b"data:") else {
            continue;
        };
        let data = data.trim_ascii();
        if data.is_empty() {
            continue;
        }
        if let Some((error, usage)) = error_of(data, provider) {
            checked.error = Some((event_start.min(start), error, usage));
            return checked;
        }
        checked.has_data = true;
    }
    checked
}

/// The error a `data` payload carries, if it is one: a top-level `error`, or
/// Mistral's `{"object": "error"}`. A server may fill `error` on every chunk:
/// `null`, `false`, `""` and `{}` are no error. The token counts it reports
/// come with it.
fn error_of(data: &[u8], provider: &str) -> Option<(ProviderError, Option<Usage>)> {
    if !mentions_error(data) {
        return None;
    }
    let payload: Value = serde_json::from_slice(data).ok()?;
    let error = match payload.get("error") {
        Some(error) if !is_empty(error) => error,
        _ if payload.get("object").and_then(Value::as_str) == Some("error") => &payload,
        _ => return None,
    };
    let usage = payload
        .get("usage")
        .and_then(|usage| Usage::deserialize(usage).ok())
        .filter(|usage| usage.prompt_tokens > 0 || usage.completion_tokens > 0);
    let error = classify_error(provider, status_of(error), None, data);
    Some((error, usage))
}

fn is_empty(value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(false) => true,
        Value::String(s) => s.is_empty(),
        Value::Object(fields) => fields.is_empty(),
        _ => false,
    }
}

/// The HTTP status an in-stream error stands for: the one it names, else the
/// one its `code` or `type` goes with, else a generic 500.
fn status_of(error: &Value) -> u16 {
    let fields = ["code", "status", "type"].map(|key| error.get(key));
    let named = fields.iter().flatten().find_map(|v| {
        v.as_u64()
            .or_else(|| v.as_str()?.parse().ok())
            .and_then(|n| u16::try_from(n).ok())
            .filter(|n| (400..=599).contains(n))
    });
    if let Some(status) = named {
        return status;
    }
    fields
        .iter()
        .flatten()
        .filter_map(|v| v.as_str())
        .find_map(|name| match name {
            "rate_limit_exceeded" | "rate_limit_error" | "insufficient_quota" => Some(429),
            "context_length_exceeded" | "content_filter" | "invalid_request_error" => Some(400),
            "invalid_api_key" | "authentication_error" => Some(401),
            _ => None,
        })
        .unwrap_or(500)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HELLO: &str = "data: {\"id\":\"1\",\"choices\":[{\"delta\":{\"content\":\"the \\\"error\\\" key\"}}]}\n\n";
    const DONE: &str = "data: [DONE]\n\n";

    async fn run(chunks: &[&str]) -> (Vec<String>, Option<ProviderError>) {
        let chunks: Vec<_> = chunks
            .iter()
            .map(|c| Ok(Bytes::copy_from_slice(c.as_bytes())))
            .collect();
        let mut out = guard_errors(stream::iter(chunks).boxed(), "up");
        let mut sent = Vec::new();
        while let Some(item) = out.next().await {
            match item {
                Ok(b) => sent.push(String::from_utf8(b.to_vec()).unwrap()),
                Err(e) => {
                    assert!(out.next().await.is_none(), "nothing follows an error");
                    return (sent, Some(e));
                }
            }
        }
        (sent, None)
    }

    #[tokio::test]
    async fn an_answer_is_forwarded_unchanged_in_its_own_chunks() {
        let both = format!("{HELLO}{DONE}");
        let (sent, error) = run(&[HELLO, HELLO, &both]).await;
        assert!(error.is_none());
        assert_eq!(sent, [HELLO, HELLO, &both]);
    }

    #[tokio::test]
    async fn any_split_gives_the_same_bytes() {
        for eol in ["\n", "\r\n"] {
            let whole = format!(": hi\n\n{HELLO}event: x\n{HELLO}{DONE}").replace('\n', eol);
            for size in 1..40 {
                let pieces: Vec<&str> = whole
                    .as_bytes()
                    .chunks(size)
                    .map(|c| std::str::from_utf8(c).unwrap())
                    .collect();
                let (sent, error) = run(&pieces).await;
                assert!(error.is_none(), "{size}: {error:?}");
                assert_eq!(sent.concat(), whole, "{size}");
            }
        }
    }

    #[tokio::test]
    async fn comments_are_held_until_the_first_event() {
        let (sent, error) = run(&[": PROCESSING\n\n", ": PROCESSING\n\n"]).await;
        assert!(sent.is_empty() && error.is_none(), "an empty stream");

        let (sent, _) = run(&[": PROCESSING\n\n", HELLO]).await;
        assert_eq!(sent, [": PROCESSING\n\n", HELLO]);
    }

    #[tokio::test]
    async fn a_flood_of_comments_is_not_kept() {
        let mut chunks = vec![": wait\n\n"; 5_000];
        chunks.push(HELLO);
        let (sent, error) = run(&chunks).await;
        assert!(error.is_none());
        assert_eq!(sent.last().map(String::as_str), Some(HELLO));
        assert!(sent.concat().len() < MAX_HELD_COMMENTS + 2 * HELLO.len());
    }

    #[tokio::test]
    async fn an_error_event_is_the_error_and_its_text_is_not_forwarded() {
        let error = "data: {\"error\":{\"message\":\"org-SECRET\",\"type\":\"tokens\",\"code\":\"rate_limit_exceeded\"}}\n\n";
        for chunks in [
            vec![error],
            vec![": wait\n\n", error],
            // Split, and unterminated.
            vec![&error[..20], &error[20..]],
            vec![error.trim_end()],
        ] {
            let (sent, got) = run(&chunks).await;
            assert!(sent.is_empty(), "{sent:?}");
            assert!(
                matches!(got, Some(ProviderError::RateLimited { .. })),
                "{got:?}"
            );
        }
        // Later in the stream, alone or behind an answer in the same chunk.
        let both = format!("{HELLO}{error}{DONE}");
        for chunks in [vec![HELLO, error, DONE], vec![both.as_str()]] {
            let (sent, got) = run(&chunks).await;
            assert_eq!(sent.concat(), HELLO);
            assert!(!format!("{got:?}").contains("SECRET"));
            assert!(got.is_some());
        }
    }

    #[tokio::test]
    async fn the_status_comes_from_the_error() {
        for (error, status) in [
            (r#"{"error":{"code":503,"message":"x"}}"#, 503),
            (r#"{"error":{"code":"502"}}"#, 502),
            (r#"{"error":"overloaded"}"#, 500),
            (
                r#"{"object":"error","message":"x","type":"invalid_request_error"}"#,
                400,
            ),
        ] {
            let (_, got) = run(&[&format!("data: {error}\n\n")]).await;
            assert!(
                matches!(got, Some(ProviderError::Upstream { status: s, .. }) if s == status),
                "{error}: {got:?}"
            );
        }
    }

    #[tokio::test]
    async fn an_empty_error_field_is_an_answer() {
        for empty in ["null", "false", "\"\"", "{}"] {
            let ok = format!("data: {{\"error\":{empty},\"choices\":[]}}\n\n");
            assert_eq!(run(&[&ok]).await.0, [ok]);
        }
    }

    #[tokio::test]
    async fn an_unterminated_end_is_forwarded() {
        let half = "data: {\"id\":\"1\",\"cho";
        assert_eq!(run(&[HELLO, half]).await.0, [HELLO, half]);
    }

    /// What `chunks` release while the upstream keeps the connection open.
    fn run_open(chunks: &[&'static str]) -> String {
        let chunks: Vec<_> = chunks
            .iter()
            .map(|c| Ok(Bytes::from_static(c.as_bytes())))
            .collect();
        let open = stream::iter(chunks).chain(stream::pending()).boxed();
        let mut out = guard_errors(open, "up");
        let mut sent = String::new();
        while let Some(Some(Ok(b))) = futures::FutureExt::now_or_never(out.next()) {
            sent.push_str(std::str::from_utf8(&b).unwrap());
        }
        sent
    }

    #[tokio::test]
    async fn done_is_released_on_an_open_connection_however_it_is_split() {
        for chunks in [
            vec!["data: [DONE]\n"],
            vec!["data: [DONE]\r\n"],
            vec!["data: [DONE]"],
            vec!["data:[DONE]"],
            vec!["data: [DO", "NE]\n"],
            vec!["da", "ta: ", "[DONE", "]"],
            vec!["data: [DONE]", "\n"],
            vec!["data: [DONE]", "\n", "\n"],
            vec!["data: {}\n\nda", "ta: [DONE]"],
            vec!["data: {}\n\ndata: [DONE", "]\n"],
        ] {
            assert_eq!(run_open(&chunks), chunks.concat(), "{chunks:?}");
        }
        // An answer that quotes the marker is not the end.
        let quoted = ["data: {\"a\":\"data: [DONE]", "\"}"];
        assert_eq!(run_open(&quoted), "");
    }

    #[tokio::test]
    async fn the_usage_of_a_late_error_event_is_kept_without_its_text() {
        let error = "data: {\"error\":{\"code\":503,\"message\":\"SECRET\"},\
                     \"usage\":{\"prompt_tokens\":9000,\"completion_tokens\":4000,\
                     \"note\":\"SECRET\"}}\n\n";
        let both = format!("{HELLO}{error}");
        for chunks in [vec![HELLO, error], vec![both.as_str()]] {
            let (sent, got) = run(&chunks).await;
            assert!(got.is_some());
            let sent = sent.concat();
            let usage = sent.strip_prefix(HELLO).expect("the answer comes first");
            assert!(!sent.contains("SECRET"));
            let chunk: Value =
                serde_json::from_str(usage.trim().strip_prefix("data: ").unwrap()).unwrap();
            assert_eq!(chunk["usage"]["prompt_tokens"], 9000);
            assert_eq!(chunk["usage"]["completion_tokens"], 4000);
            assert_eq!(chunk["choices"], serde_json::json!([]));
        }
        // Nothing was sent yet: the request can still be served elsewhere.
        let (sent, got) = run(&[error]).await;
        assert!(sent.is_empty() && got.is_some());
    }

    #[tokio::test]
    async fn an_endless_event_is_not_held_forever() {
        let part = "x".repeat(100 * 1024);
        let chunks = ["data: ", &part, &part, &part].map(|c| Ok(Bytes::from(c.to_owned())));
        let mut out = guard_errors(stream::iter(chunks).chain(stream::pending()).boxed(), "up");
        assert!(matches!(out.next().await, Some(Ok(_))));
    }
}
