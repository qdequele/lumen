//! Shared helpers for mapping upstream HTTP responses to [`ProviderError`].
//!
//! Every provider maps error statuses the same way, so the policy lives here:
//! 429 → rate limited (with `Retry-After`), 5xx → retryable upstream error,
//! other non-2xx → fatal upstream error. Providers translate their own success
//! bodies but share this failure classification.

use lumen_core::{ChatMessage, ChatRequest, EmbedInput, MessageContent, ProviderError};
use std::future::Future;
use std::time::Duration;

/// Reject pre-tokenized embedding input (token-id arrays) for providers whose
/// APIs only take text. Called BEFORE any upstream call so the client gets an
/// honest 400 (`LM-1001`) instead of an empty result (Cohere/TEI would send an
/// empty texts array) or an opaque upstream error (rule 8). OpenAI-compatible
/// passthrough providers consume token arrays natively and never call this.
///
/// # Errors
///
/// Returns [`ProviderError::UnsupportedInput`] when `input` is `Tokens` or
/// `TokenBatch`; `Ok(())` for every text/multimodal shape.
pub fn reject_pretokenized_input(provider: &str, input: &EmbedInput) -> Result<(), ProviderError> {
    match input {
        EmbedInput::Tokens(_) | EmbedInput::TokenBatch(_) => Err(ProviderError::UnsupportedInput {
            provider: provider.to_owned(),
            reason: "pre-tokenized input (token id arrays)".to_owned(),
        }),
        EmbedInput::Single(_) | EmbedInput::Batch(_) | EmbedInput::Multi(_) => Ok(()),
    }
}

/// Handle OpenAI request fields a translated provider's wire schema cannot
/// express (issue #72). OpenAI-compatible providers forward `ChatRequest.extra`
/// verbatim, so these fields silently work there; a translated provider must
/// either reject or knowingly drop them, never lose them invisibly.
///
/// Called BEFORE any upstream call. In strict mode the first offending field
/// is rejected with an honest 400 (`LM-1001`, rule 8) naming the field and
/// provider; lenient mode (the default) drops each with a `debug!` trace,
/// matching the Ollama `dimensions` precedent (issue #25). A field set to
/// JSON `null` counts as absent (OpenAI treats it as unset).
///
/// # Errors
///
/// Returns [`ProviderError::UnsupportedField`] in strict mode when `extra`
/// carries any of `unsupported`; `Ok(())` otherwise.
pub fn check_unsupported_chat_fields(
    provider: &str,
    strict: bool,
    extra: &serde_json::Map<String, serde_json::Value>,
    unsupported: &[&str],
) -> Result<(), ProviderError> {
    for &field in unsupported {
        if extra.get(field).is_some_and(|v| !v.is_null()) {
            if strict {
                return Err(ProviderError::UnsupportedField {
                    provider: provider.to_owned(),
                    field: field.to_owned(),
                });
            }
            tracing::debug!(
                provider,
                field,
                "dropping chat request field this provider cannot honor"
            );
        }
    }
    Ok(())
}

/// Pre-flight of a chat request on a translated provider: everything the
/// provider's wire schema cannot express is refused in strict mode (400,
/// `LM-1001`) and dropped with a `debug!` trace otherwise, never lost
/// invisibly. Covers the `unsupported` fields
/// ([`check_unsupported_chat_fields`]), several completions (`n > 1`) and
/// content parts: any part that is neither text nor an image (`file`,
/// `input_audio`, ...), and an image in a message `carries_images` says the
/// provider sends as text only. No content is ever logged.
///
/// # Errors
///
/// In strict mode, [`ProviderError::UnsupportedField`] or
/// [`ProviderError::UnsupportedInput`] naming the first offender.
pub fn check_chat_request(
    provider: &str,
    strict: bool,
    req: &ChatRequest,
    unsupported: &[&str],
    carries_images: impl Fn(&ChatMessage) -> bool,
) -> Result<(), ProviderError> {
    check_unsupported_chat_fields(provider, strict, &req.extra, unsupported)?;
    if req.n.is_some_and(|n| n > 1) {
        if strict {
            return Err(ProviderError::UnsupportedField {
                provider: provider.to_owned(),
                field: "n".to_owned(),
            });
        }
        tracing::debug!(
            provider,
            n = req.n,
            "this provider returns one completion; `n` is dropped"
        );
    }
    for message in &req.messages {
        let Some(MessageContent::Parts(parts)) = &message.content else {
            continue;
        };
        for part in parts {
            let what = if part.image_url.is_some() {
                if carries_images(message) {
                    continue;
                }
                format!("an image in a `{}` message", shown_token(&message.role))
            } else if part.kind == "text" {
                continue;
            } else {
                format!("a `{}` content part", shown_token(&part.kind))
            };
            if strict {
                return Err(ProviderError::UnsupportedInput {
                    provider: provider.to_owned(),
                    reason: what,
                });
            }
            tracing::debug!(
                provider,
                what,
                "dropping message content this provider cannot take"
            );
        }
    }
    Ok(())
}

/// The OpenAI `finish_reason` for an upstream reason with no equivalent:
/// `stop`, with a trace naming the reason. Clients validate the field against
/// OpenAI's values, so an upstream one is never passed through.
#[must_use]
pub fn unknown_finish_reason(provider: &str, reason: &str) -> String {
    tracing::debug!(
        provider,
        reason = shown_token(reason),
        "finish reason without an OpenAI equivalent, reported as `stop`"
    );
    "stop".to_owned()
}

/// The error for a generation the upstream itself reports as failed in a 200
/// answer (Cohere's `ERROR`, a malformed Gemini function call): a retryable
/// upstream failure, so a retry or a fallback can answer instead of an empty
/// success.
#[must_use]
pub fn failed_generation(provider: &str, reason: &str) -> ProviderError {
    tracing::warn!(
        provider,
        reason = shown_token(reason),
        "the upstream reported a failed generation"
    );
    classify_status(provider, 502, None)
}

/// Whether a message is translated with its images by the providers that
/// carry them in user and plain assistant messages only: not a system
/// message, a tool result, or an assistant message with `tool_calls`.
#[must_use]
pub fn is_plain_turn(message: &ChatMessage) -> bool {
    !message.is_system_role()
        && message.role != "tool"
        && !(message.role == "assistant"
            && message
                .extra
                .get("tool_calls")
                .is_some_and(serde_json::Value::is_array))
}

/// A client-sent identifier fit to name in an error or a trace: a short
/// token of letters, digits, `_` and `-`, else `unknown`.
pub(crate) fn shown_token(token: &str) -> &str {
    let fits = !token.is_empty()
        && token.len() <= 40
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'));
    if fits {
        token
    } else {
        "unknown"
    }
}

/// Classify a non-success upstream status into a [`ProviderError`].
///
/// `retry_after` is kept for a 429 and a 503 only (RFC 9110 defines
/// `Retry-After` on those two); on any other status it is ignored.
#[must_use]
pub fn classify_status(
    provider: &str,
    status: u16,
    retry_after: Option<Duration>,
) -> ProviderError {
    match status {
        429 => ProviderError::RateLimited {
            provider: provider.to_owned(),
            retry_after,
        },
        // Server-side failures are worth retrying (possibly on a fallback).
        // A 503 may say when to come back (a scale-to-zero endpoint waking
        // up, ADR 021): the retry loop floors its backoff at that hint.
        500..=599 => ProviderError::Upstream {
            provider: provider.to_owned(),
            status,
            retryable: true,
            retry_after: if status == 503 { retry_after } else { None },
        },
        // Other 4xx (401/403/404/422/...) are the caller's fault: not retryable.
        _ => ProviderError::Upstream {
            provider: provider.to_owned(),
            status,
            retryable: false,
            retry_after: None,
        },
    }
}

/// Structured error codes of an input longer than the model's context window,
/// lowercase (OpenAI and compatibles). Matched only as the exact string value
/// of a code-like key (see [`has_error_code`]), never as a substring.
const CONTEXT_LENGTH_CODES: &[&str] = &["context_length_exceeded"];

/// Error-message phrases of an input longer than the model's context window,
/// lowercase, per vendor (Anthropic, Google/Vertex, Bedrock, Mistral, Cohere,
/// OpenAI). Multi-word sentences from rejection messages, never a bare
/// identifier that a parameter name could also spell.
const CONTEXT_LENGTH_PHRASES: &[&str] = &[
    "maximum context length",
    "prompt is too long",
    "input is too long",
    "too many tokens",
    "exceeds the maximum number of tokens",
    "context window",
    "too large for model",
];

/// Structured error codes of a content-policy refusal, lowercase (Azure
/// OpenAI `content_filter` and its inner `ResponsibleAIPolicyViolation`,
/// OpenAI `content_policy_violation`).
const CONTENT_FILTER_CODES: &[&str] = &[
    "content_filter",
    "content_policy_violation",
    "responsibleaipolicyviolation",
];

/// Error-message phrases of a content-policy refusal, lowercase.
const CONTENT_FILTER_PHRASES: &[&str] = &["content management policy", "blocked by safety"];

/// Structured error code of a rejected API key on a 400, lowercase: Gemini
/// answers an invalid `x-goog-api-key` with HTTP 400 and an `ErrorInfo`
/// whose `reason` is `API_KEY_INVALID`, where every other vendor answers
/// 401/403.
const INVALID_KEY_CODES: &[&str] = &["api_key_invalid"];

/// JSON keys whose string value is an error code worth matching.
const CODE_KEYS: &[&str] = &["code", "type", "reason", "status"];

/// Statuses whose body is worth classifying (client errors that may be a
/// context-length or content-policy refusal).
#[must_use]
pub const fn needs_error_body(status: u16) -> bool {
    matches!(status, 400 | 403 | 413 | 422)
}

/// Statuses whose (bounded) error body is read at all: every client error but
/// 429, so the upstream's own explanation of a 400/401/404/422 reaches the
/// log, and 503, whose body may carry a loading `estimated_time` (ADR 021).
/// 429 carries `Retry-After` instead, and other 5xx bodies are skipped so a
/// stalled body never delays a retry or failover (a 503 body is read under
/// the same 500 ms deadline as a 4xx one). Only [`needs_error_body`]
/// statuses are classified from it.
#[must_use]
pub const fn reads_error_body(status: u16) -> bool {
    (status >= 400 && status < 500 && status != 429) || status == 503
}

/// Longest loading estimate honoured from a body, in seconds. Anything larger
/// is clamped here; the retry loop's `retry_after_max_ms` cap then decides
/// whether the wait is worth it at all.
const MAX_LOADING_ESTIMATE_SECS: f64 = 86_400.0;

/// The wait a 503 body asks for: Hugging Face's loading response
/// (`{"error": "... is currently loading", "estimated_time": 20.0}`) carries
/// the seconds until the model is up as a top-level `estimated_time`. Rounded
/// up to whole milliseconds. `None` when the body is not JSON, has no such
/// number, or the number is not a finite positive value.
#[must_use]
pub fn loading_estimate(body: &[u8]) -> Option<Duration> {
    if body.is_empty() {
        return None;
    }
    let value: serde_json::Value = serde_json::from_slice(body).ok()?;
    let secs = value.get("estimated_time")?.as_f64()?;
    if !secs.is_finite() || secs <= 0.0 {
        return None;
    }
    let millis = (secs.min(MAX_LOADING_ESTIMATE_SECS) * 1000.0).ceil();
    // Bounded to [1, 86_400_000] above: exact in f64, fits u64, non-negative.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    Some(Duration::from_millis(millis as u64))
}

/// Longest upstream error message written to the log, in characters.
const MAX_ERROR_DETAIL_CHARS: usize = 512;

/// Shortest letters-and-digits segment redacted as a probable credential
/// (see [`redact_secrets`]).
const MIN_SECRET_SEGMENT: usize = 20;

/// Prefixes of provider credentials an upstream may echo, masked or not
/// (OpenAI `sk-`/`sk-proj-`, Anthropic `sk-ant-`, Google `AIza` and OAuth
/// `ya29.`, AWS access key ids `AKIA`/`ASIA`, Groq `gsk_`, xAI `xai-`,
/// Hugging Face `hf_`, Pinecone `pcsk_`).
const SECRET_PREFIXES: &[&str] = &[
    "sk-", "sk_", "pk-", "rk-", "AIza", "ya29.", "AKIA", "ASIA", "gsk_", "xai-", "hf_", "pcsk_",
];

/// Words that name a credential (matched case-insensitively, whole token):
/// the value an upstream prints after one is redacted even without a known
/// prefix (see [`redact_secrets`]).
const CREDENTIAL_WORDS: &[&str] = &[
    "key",
    "apikey",
    "api_key",
    "api-key",
    "x-api-key",
    "token",
    "access_token",
    "bearer",
    "secret",
    "password",
    "passwd",
    "authorization",
    "credential",
    "credentials",
];

/// Words that may sit between a credential word and its value
/// (`API key provided: ...`, `password is ...`).
const CREDENTIAL_CONNECTIVES: &[&str] = &["provided", "is", "was", "value"];

/// Where a validation error starts echoing the request back (pydantic-based
/// hosts such as vLLM, FastAPI servers and Mistral quote the offending
/// `input`). The message is cut there, so request content never reaches the
/// log.
const REQUEST_ECHO_MARKERS: &[&str] = &["'input'", "\"input\"", "input_value", "input="];

/// Where an upstream message starts quoting a document by its address: a
/// remote URL (a signed URL is a secret) or a `data:` URI. Matched without
/// regard to case: a scheme ending in `://` anywhere in the message (a URL
/// glued to the text before it, `u003dhttps://`, is still a URL), `data:`
/// only where it starts a word and is followed by a character that is not
/// whitespace (so `Invalid data: ...` or `...base64.data: The image ...` is
/// prose, not a URI). Every logged upstream message is cut there: chat and
/// embedding calls carry client image URLs, and OCR calls documents (ADR 016,
/// ADR 027 D13 and D15).
pub const DOCUMENT_URL_MARKERS: &[&str] = &["http://", "https://", "data:"];

tokio::task_local! {
    /// The cut markers for the upstream error details logged while a
    /// [`with_error_detail_cuts`] future runs.
    static EXTRA_DETAIL_CUTS: &'static [&'static str];
}

/// Run `fut` with the upstream error details it logs (through
/// [`classify_error`], whatever the provider and transport) also cut at the
/// first of `markers` (lowercase; matched without regard to case, by the
/// rule of [`DOCUMENT_URL_MARKERS`]). Used by every OCR call with [`DOCUMENT_URL_MARKERS`],
/// so a native OCR upstream and a chat provider serving OCR share it. The
/// markers hold for every await inside `fut` on the same task.
pub async fn with_error_detail_cuts<F: Future>(
    markers: &'static [&'static str],
    fut: F,
) -> F::Output {
    EXTRA_DETAIL_CUTS.scope(markers, fut).await
}

/// The cut markers of the running [`with_error_detail_cuts`] scope,
/// [`DOCUMENT_URL_MARKERS`] outside one.
fn ambient_detail_cuts() -> &'static [&'static str] {
    EXTRA_DETAIL_CUTS
        .try_with(|m| *m)
        .unwrap_or(DOCUMENT_URL_MARKERS)
}

/// The upstream's own error message, made safe for the log: the vendor's
/// message string (`error.message`, `message`, `error_description`, a string
/// `error`, `detail`, or the same inside the first element of a JSON array,
/// as Gemini sends), cut before any echo of the request
/// ([`REQUEST_ECHO_MARKERS`]), whitespace collapsed, probable credentials
/// redacted, then cut to [`MAX_ERROR_DETAIL_CHARS`]. `None` when the body is
/// not JSON or carries no message string: the body itself is never logged,
/// because a raw or structured error body can quote the request. Never
/// returned to a client.
#[must_use]
pub fn upstream_error_detail(body: &[u8]) -> Option<String> {
    upstream_error_detail_cut(body, &[])
}

/// [`upstream_error_detail`], also cut at the first of `extra` (lowercase
/// markers such as [`DOCUMENT_URL_MARKERS`], matched without regard to case
/// by [`first_marker`]'s rule, so `metadata:` is not a `data:` URI).
#[must_use]
pub fn upstream_error_detail_cut(body: &[u8], extra: &[&str]) -> Option<String> {
    let value = serde_json::from_slice::<serde_json::Value>(body).ok()?;
    let message = json_error_message(&value)?;
    let message = REQUEST_ECHO_MARKERS
        .iter()
        .filter_map(|m| message.find(m))
        .min()
        .map_or(message, |at| &message[..at]);
    let message = match first_marker(message, extra) {
        Some(at) => &message[..at],
        None => message,
    };
    let collapsed = message.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    // Redact before cutting, so a key crossing the cut is still recognised.
    let redacted = redact_secrets(&collapsed);
    Some(match redacted.char_indices().nth(MAX_ERROR_DETAIL_CHARS) {
        Some((at, _)) => format!("{}...", &redacted[..at]),
        None => redacted,
    })
}

/// Byte offset of the first of `markers` (lowercase) in `text`, matched
/// without regard to ASCII case. A marker ending in `://` (a URL scheme)
/// matches anywhere, glued to a word or not. Any other marker (`data:`)
/// matches only where it starts a word (at the start of the text or after
/// a character that is not a letter or a digit) and is followed by a
/// character that is not whitespace, as the body of a URI is.
fn first_marker(text: &str, markers: &[&str]) -> Option<usize> {
    if markers.is_empty() {
        return None;
    }
    // ASCII lowercasing keeps every byte offset.
    let lower = text.to_ascii_lowercase();
    markers
        .iter()
        .filter_map(|marker| {
            lower.match_indices(marker).map(|(at, _)| at).find(|&at| {
                if marker.ends_with("://") {
                    return true;
                }
                let starts_word = lower[..at]
                    .chars()
                    .next_back()
                    .is_none_or(|c| !c.is_alphanumeric());
                let followed = lower[at + marker.len()..]
                    .chars()
                    .next()
                    .is_some_and(|c| !c.is_whitespace());
                starts_word && followed
            })
        })
        .min()
}

/// The human-readable message string of a vendor error body, if it has one.
/// Only a JSON string counts: an object or array (a structured validation
/// report) can carry the request and is never used.
fn json_error_message(value: &serde_json::Value) -> Option<&str> {
    let value = match value {
        serde_json::Value::Array(items) => items.first()?,
        other => other,
    };
    [
        "/error/message",
        "/message",
        "/error_description",
        "/error",
        "/detail",
    ]
    .iter()
    .find_map(|ptr| value.pointer(ptr).and_then(serde_json::Value::as_str))
}

/// Replace probable credentials in `text` with `<redacted>`. A token (a run
/// of `[A-Za-z0-9_.+/*-]`, `*` so a partly masked key stays one token,
/// without its sentence-ending periods) is redacted when it starts with a
/// known key prefix, or when one of its segments (split on `-`, `_`, `.`,
/// `/`, `+`, `*`) is at least [`MIN_SECRET_SEGMENT`] long and mixes letters
/// and digits. Model ids (`anthropic.claude-3-5-sonnet-20240620-v1`,
/// `meta-llama/Llama-3.1-8B-Instruct`), vendor request ids (`req_...`) and
/// docs URLs stay readable; an API key, even partly masked, does not.
///
/// A token right after a [`CREDENTIAL_WORDS`] word (past any
/// [`CREDENTIAL_CONNECTIVES`]) is a credential value whatever its shape when
/// a `:`, `=`, quote or `Bearer` introduces it, or when it is not a plain
/// lowercase word: `API key provided: local-secret` and `password is
/// hunter2` are redacted, `token count` and `API key format` are not.
#[must_use]
pub fn redact_secrets(text: &str) -> String {
    let is_token_char =
        |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '+' | '/' | '*');
    let opaque_segment = |s: &str| {
        s.len() >= MIN_SECRET_SEGMENT
            && s.bytes().any(|b| b.is_ascii_digit())
            && s.bytes().any(|b| b.is_ascii_alphabetic())
    };
    let looks_secret = |t: &str| {
        // Vendor request ids (`req_011C...`, `req-...`) are what vendor
        // support asks for, and grant nothing: keep them.
        if t.starts_with("req_") || t.starts_with("req-") {
            return false;
        }
        SECRET_PREFIXES.iter().any(|p| t.starts_with(p))
            || t.split(|c: char| !c.is_ascii_alphanumeric())
                .any(opaque_segment)
    };
    let is_one_of = |words: &[&str], t: &str| words.iter().any(|w| w.eq_ignore_ascii_case(t));
    // `armed`: the last word named a credential; `introduced`: a `:`, `=`,
    // quote or `Bearer` has since announced its value.
    let (mut armed, mut introduced) = (false, false);
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while !rest.is_empty() {
        let run = rest.find(|c| !is_token_char(c)).unwrap_or(rest.len());
        // A trailing `.` ends the sentence, not the token.
        let end = rest[..run].trim_end_matches('.').len();
        if end == 0 {
            // One separator character (may be multi-byte).
            let c = rest.chars().next().unwrap_or(' ');
            match c {
                ':' | '=' | '\'' | '"' if armed => introduced = true,
                c if c.is_whitespace() => {}
                _ => (armed, introduced) = (false, false),
            }
            let len = c.len_utf8();
            out.push_str(&rest[..len]);
            rest = &rest[len..];
            continue;
        }
        let token = &rest[..end];
        let redact = if is_one_of(CREDENTIAL_WORDS, token) {
            armed = true;
            introduced = token.eq_ignore_ascii_case("bearer");
            false
        } else if armed && is_one_of(CREDENTIAL_CONNECTIVES, token) {
            false
        } else {
            let value = armed && (introduced || !token.bytes().all(|b| b.is_ascii_lowercase()));
            (armed, introduced) = (false, false);
            value || looks_secret(token)
        };
        out.push_str(if redact { "<redacted>" } else { token });
        rest = &rest[end..];
    }
    out
}

/// Whether the (lowercase) body carries `code` as the exact string value of a
/// [`CODE_KEYS`] key, as in `"code": "context_length_exceeded"`. A scan rather
/// than a JSON parse, so a body cut at the read bound still classifies; the
/// quotes rule out a longer identifier containing the code, and the key check
/// rules out the same word used as a parameter name or inside a message.
fn has_error_code(text: &str, code: &str) -> bool {
    let quoted = format!("\"{code}\"");
    text.match_indices(&quoted)
        .any(|(at, _)| preceding_key(&text[..at]).is_some_and(|k| CODE_KEYS.contains(&k)))
}

/// The JSON key right before a string value that starts at the end of
/// `before` (`"key" :` then optional whitespace), if any.
fn preceding_key(before: &str) -> Option<&str> {
    let rest = before.trim_end().strip_suffix(':')?.trim_end();
    let rest = rest.strip_suffix('"')?;
    let open = rest.rfind('"')?;
    Some(&rest[open + 1..])
}

/// [`classify_status`], refined by the (bounded) error body: a client error
/// whose body carries a known context-length or content-policy error code (as
/// a structured field) or rejection phrase maps to
/// [`ProviderError::ContextLengthExceeded`] / [`ProviderError::ContentFiltered`]
/// (ADR 014). The body is never returned to a client; its message, bounded
/// and with credentials redacted ([`upstream_error_detail`]), is logged at
/// `warn` under the request span so an upstream 4xx can be diagnosed, cut at
/// the first URL or `data:` URI ([`DOCUMENT_URL_MARKERS`], or the markers of a
/// running [`with_error_detail_cuts`] scope).
#[must_use]
pub fn classify_error(
    provider: &str,
    status: u16,
    retry_after: Option<Duration>,
    body: &[u8],
) -> ProviderError {
    classify_error_cut(provider, status, retry_after, body, ambient_detail_cuts())
}

/// [`classify_error`] with the logged detail also cut at the first of
/// `extra_cuts` (see [`upstream_error_detail_cut`]); the classification
/// itself is the same.
#[must_use]
pub fn classify_error_cut(
    provider: &str,
    status: u16,
    retry_after: Option<Duration>,
    body: &[u8],
    extra_cuts: &[&str],
) -> ProviderError {
    if let Some(detail) = upstream_error_detail_cut(body, extra_cuts) {
        tracing::warn!(
            provider,
            status,
            upstream_error = %detail,
            "upstream returned an error"
        );
    }
    classify_error_unlogged(provider, status, retry_after, body)
}

/// [`classify_error`]'s classification, logging nothing: for a caller that
/// must not log the upstream's message at all (an upstream that receives
/// the document as a bare payload, whose error can quote it in a form no
/// cut marker recognises) and logs what it can itself.
#[must_use]
pub fn classify_error_unlogged(
    provider: &str,
    status: u16,
    retry_after: Option<Duration>,
    body: &[u8],
) -> ProviderError {
    if needs_error_body(status) && !body.is_empty() {
        let text = String::from_utf8_lossy(body).to_ascii_lowercase();
        let matches = |codes: &[&str], phrases: &[&str]| {
            codes.iter().any(|c| has_error_code(&text, c))
                || phrases.iter().any(|p| text.contains(p))
        };
        if matches(CONTEXT_LENGTH_CODES, CONTEXT_LENGTH_PHRASES) {
            return ProviderError::ContextLengthExceeded {
                provider: provider.to_owned(),
                status,
            };
        }
        if matches(CONTENT_FILTER_CODES, CONTENT_FILTER_PHRASES) {
            return ProviderError::ContentFiltered {
                provider: provider.to_owned(),
                status,
            };
        }
        // A key the vendor rejected is reported as a 401 whatever status the
        // vendor chose, so a key pool benches it and tries the next key
        // (ADR 018) instead of answering the client with a 400 of its own.
        if status == 400 && matches(INVALID_KEY_CODES, &[]) {
            return classify_status(provider, 401, None);
        }
    }
    // A 503 without a useful `Retry-After` may still say when it will be up
    // in its body (Hugging Face loading response). A non-zero header wins;
    // `Retry-After: 0` says nothing, so a body estimate replaces it.
    let retry_after = match retry_after {
        None | Some(Duration::ZERO) if status == 503 => loading_estimate(body).or(retry_after),
        hint => hint,
    };
    classify_status(provider, status, retry_after)
}

/// Parse a `Retry-After` header expressed in delta-seconds. HTTP-date form is
/// intentionally not handled in v1 (returns `None`).
#[must_use]
pub fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map(Duration::from_secs)
}

/// Current unix time in whole seconds, for response `created` timestamps.
///
/// Providers whose upstream API does not return a creation time (Anthropic,
/// ...) stamp the translated response with this instead of a hardcoded `0`.
/// Falls back to `0` on a pre-epoch system clock rather than panicking - a
/// nonsensical local clock must never take request handling down.
#[must_use]
pub fn unix_timestamp() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn error_detail_extracts_the_vendor_message() {
        // Anthropic.
        let anthropic = br#"{"type":"error","error":{"type":"invalid_request_error","message":"messages.0.role: Input should be 'user' or 'assistant'"}}"#;
        assert_eq!(
            upstream_error_detail(anthropic).as_deref(),
            Some("messages.0.role: Input should be 'user' or 'assistant'")
        );
        // Gemini wraps its error in an array.
        let gemini = br#"[{"error":{"code":400,"message":"Invalid value at 'contents'","status":"INVALID_ARGUMENT"}}]"#;
        assert_eq!(
            upstream_error_detail(gemini).as_deref(),
            Some("Invalid value at 'contents'")
        );
        // Google OAuth: the description beats the bare error code.
        let oauth = br#"{"error":"invalid_grant","error_description":"Invalid JWT Signature."}"#;
        assert_eq!(
            upstream_error_detail(oauth).as_deref(),
            Some("Invalid JWT Signature.")
        );
        // Bare `message`, string `error`, string `detail`; whitespace collapsed.
        assert_eq!(
            upstream_error_detail(br#"{"message":"bad\n  model "}"#).as_deref(),
            Some("bad model")
        );
        assert_eq!(
            upstream_error_detail(br#"{"error":"e"}"#).as_deref(),
            Some("e")
        );
        assert_eq!(
            upstream_error_detail(br#"{"detail":"d"}"#).as_deref(),
            Some("d")
        );
    }

    /// The body itself is never logged: without a vendor message string
    /// there is no detail, since raw text or a structured validation report
    /// can quote the request.
    #[test]
    fn error_detail_never_falls_back_to_the_body() {
        for body in [
            &b""[..],
            b"  \n",
            b"Bad Request: a private prompt",
            br#"{"code":7,"prompt":"a private prompt"}"#,
            // FastAPI / pydantic: `detail` is a list echoing the input.
            br#"{"detail":[{"loc":["body","messages",0],"msg":"bad","input":{"content":"a private prompt"}}]}"#,
            // Mistral-style: `message` is an object.
            br#"{"message":{"detail":[{"input":"a private prompt"}]}}"#,
            // Truncated JSON (cut at the read bound).
            br#"{"error":{"message":"a private pro"#,
        ] {
            assert_eq!(upstream_error_detail(body), None, "{body:?}");
        }
    }

    /// vLLM-style hosts put `str(errors)` inside the message string itself:
    /// the message is cut where the request echo starts.
    #[test]
    fn error_detail_cuts_request_echoes_out_of_the_message() {
        let vllm = br#"{"object":"error","message":"1 validation error: messages.0.role: Input tag 'developer' found, {'type': 'union_tag_invalid', 'input': {'role': 'developer', 'content': 'a private prompt'}}","code":400}"#;
        let detail = upstream_error_detail(vllm).unwrap();
        assert!(!detail.contains("a private prompt"), "{detail}");
        assert!(
            detail.starts_with("1 validation error: messages.0.role: Input tag 'developer' found"),
            "{detail}"
        );
        let pydantic_v1 =
            br#"{"message":"value is not a valid enum; input_value='a private prompt'"}"#;
        let detail = upstream_error_detail(pydantic_v1).unwrap();
        assert_eq!(detail, "value is not a valid enum;");
    }

    #[test]
    fn document_markers_cut_urls_and_data_uris_only_where_asked() {
        let signed = br#"{"message":"Could not fetch document_url HTTPS://docs.example.com/a.pdf?sig=SECRET"}"#;
        assert_eq!(
            upstream_error_detail_cut(signed, DOCUMENT_URL_MARKERS).as_deref(),
            Some("Could not fetch document_url")
        );
        // Without the markers the URL stays readable (nothing logs this form).
        assert!(upstream_error_detail(signed)
            .unwrap()
            .contains("docs.example.com"));
        let inline = br#"{"message":"Invalid image: 'data:image/png;base64,iVBORw0KGgo' is not a valid image"}"#;
        assert_eq!(
            upstream_error_detail_cut(inline, DOCUMENT_URL_MARKERS).as_deref(),
            Some("Invalid image: '")
        );
        // A word that merely ends in a marker is not one.
        let metadata = br#"{"message":"bad metadata: field 'x'"}"#;
        assert_eq!(
            upstream_error_detail_cut(metadata, DOCUMENT_URL_MARKERS).as_deref(),
            Some("bad metadata: field 'x'")
        );
        // A message that starts with the URL leaves nothing to log.
        let bare = br#"{"message":"http://x/a.pdf: not found"}"#;
        assert_eq!(upstream_error_detail_cut(bare, DOCUMENT_URL_MARKERS), None);
    }

    #[test]
    fn a_url_is_cut_wherever_it_starts() {
        let cut = |message: &str| {
            let body = serde_json::to_vec(&serde_json::json!({ "message": message })).unwrap();
            upstream_error_detail_cut(&body, DOCUMENT_URL_MARKERS)
        };
        // After a newline, glued to an escaped `=`, glued to a word.
        assert_eq!(
            cut("could not fetch\nhttps://x.example/a.pdf?sig=S").as_deref(),
            Some("could not fetch")
        );
        assert_eq!(
            cut("bad url=u003dhttps://x.example/a.pdf?sig=S").as_deref(),
            Some("bad url=u003d")
        );
        assert_eq!(cut("fetchhttp://x.example/a.pdf").as_deref(), Some("fetch"));
    }

    #[test]
    fn data_is_cut_only_where_a_uri_follows() {
        let cut = |message: &str| {
            let body = serde_json::to_vec(&serde_json::json!({ "message": message })).unwrap();
            upstream_error_detail_cut(&body, DOCUMENT_URL_MARKERS)
        };
        // Prose: a word followed by a space, or nothing.
        let prose = "messages.0.content.0.image.source.base64.data: The image was specified \
                     using the image/png media type";
        assert_eq!(cut(prose).as_deref(), Some(prose));
        assert_eq!(
            cut("Invalid data: expected an image").as_deref(),
            Some("Invalid data: expected an image")
        );
        assert_eq!(cut("missing data:").as_deref(), Some("missing data:"));
        // A URI: the next character is its body.
        assert_eq!(
            cut("bad image data:image/png;base64,iVBORw0KGgo").as_deref(),
            Some("bad image")
        );
        // Still only at the start of a word.
        assert_eq!(
            cut("metadata:image/png is unknown").as_deref(),
            Some("metadata:image/png is unknown")
        );
    }

    #[tokio::test]
    async fn the_document_markers_hold_for_classify_error_inside_their_scope() {
        let body = br#"{"message":"bad url https://x/a.pdf?sig=SECRET"}"#;
        let inside = with_error_detail_cuts(&["marker"], async { ambient_detail_cuts() }).await;
        assert_eq!(inside, ["marker"]);
        // Every call outside a scope cuts at URLs too.
        assert_eq!(ambient_detail_cuts(), DOCUMENT_URL_MARKERS);
        // Same classification either way.
        let err = with_error_detail_cuts(DOCUMENT_URL_MARKERS, async {
            classify_error("p", 422, None, body)
        })
        .await;
        assert!(matches!(
            err,
            ProviderError::Upstream {
                status: 422,
                retryable: false,
                ..
            }
        ));
    }

    #[test]
    fn error_detail_is_bounded_on_a_char_boundary() {
        let body = json!({ "message": "é".repeat(MAX_ERROR_DETAIL_CHARS + 100) }).to_string();
        let detail = upstream_error_detail(body.as_bytes()).unwrap();
        assert_eq!(detail.chars().count(), MAX_ERROR_DETAIL_CHARS + 3);
        assert!(detail.ends_with("..."));
    }

    /// A bare key crossing the cut is still redacted (redaction runs first).
    #[test]
    fn error_detail_redacts_a_key_crossing_the_cut() {
        let key = "a1b2c3d4e5f6g7h8i9j0k1l2m3n4o5p6";
        let message = format!("{} {key}", "x".repeat(MAX_ERROR_DETAIL_CHARS - 10));
        let body = json!({ "message": message }).to_string();
        let detail = upstream_error_detail(body.as_bytes()).unwrap();
        assert!(!detail.contains("a1b2c3d4"), "{detail}");
    }

    #[test]
    fn error_detail_redacts_echoed_credentials() {
        let body = br#"{"error":{"message":"Incorrect API key provided: sk-proj-****abcd. You can find your API key at https://platform.openai.com/account/api-keys."}}"#;
        let detail = upstream_error_detail(body).unwrap();
        assert!(!detail.contains("sk-proj"), "{detail}");
        assert!(
            detail.contains("Incorrect API key provided: <redacted>."),
            "{detail}"
        );
        // A docs URL and model ids stay readable.
        assert!(
            detail.contains("https://platform.openai.com/account/api-keys"),
            "{detail}"
        );
        for kept in [
            "model claude-sonnet-5-5-20260101 not found",
            "model anthropic.claude-3-5-sonnet-20240620-v1:0 is not enabled",
            "unknown model meta-llama/Llama-3.1-8B-Instruct",
            "unknown model accounts/fireworks/models/llama-v3p1-70b-instruct",
            "a key-value pair",
            "request 3f2c1a9e-8b7d-4c6e-9f0a-1b2c3d4e5f60 failed",
            "request_id req_011CVRHzAoXKMgZ6yW7Qm2Ab",
            "id req-9f8e7d6c5b4a39281706f5e4d3c2b1a0",
        ] {
            assert_eq!(redact_secrets(kept), kept);
        }
        // Prefixed keys and opaque tokens are masked.
        assert_eq!(
            redact_secrets("key=AIzaSyA1b2C3 token sk-ant-api03-xyz id AKIAIOSFODNN7EXAMPLE"),
            "key=<redacted> token <redacted> id <redacted>"
        );
        assert_eq!(
            redact_secrets("bearer 9f8e7d6c5b4a39281706f5e4d3c2b1a0ffee"),
            "bearer <redacted>"
        );
    }

    /// A credential an upstream echoes after naming it is redacted even
    /// without a known prefix (an operator-chosen `local-secret`), while the
    /// same words in ordinary prose (`token count`, `API key format`) stay.
    #[test]
    fn values_after_a_credential_word_are_redacted() {
        for (input, expected) in [
            (
                "Incorrect API key provided: local-secret",
                "Incorrect API key provided: <redacted>",
            ),
            ("invalid api_key=hunter", "invalid api_key=<redacted>"),
            (
                "API key 'plain' is invalid",
                "API key '<redacted>' is invalid",
            ),
            (
                "Authorization: Bearer opaque",
                "Authorization: Bearer <redacted>",
            ),
            ("password is hunter2", "password is <redacted>"),
            ("token=abc, model=gpt-5", "token=<redacted>, model=gpt-5"),
            ("Secret LocalValue rejected", "Secret <redacted> rejected"),
        ] {
            assert_eq!(redact_secrets(input), expected, "{input}");
        }
        for kept in [
            "The input token count (1200000) exceeds the limit",
            "Invalid API key format",
            "x-api-key header is missing",
            "max_tokens: 4096 is too large",
            "key-value pairs only",
        ] {
            assert_eq!(redact_secrets(kept), kept);
        }
        // Through the full detail path, as in the review example.
        let body = br#"{"message":"Incorrect API key provided: local-secret"}"#;
        assert_eq!(
            upstream_error_detail(body).as_deref(),
            Some("Incorrect API key provided: <redacted>")
        );
    }

    #[test]
    fn every_client_error_but_429_has_its_body_read() {
        for status in [400, 401, 403, 404, 413, 422, 451] {
            assert!(reads_error_body(status), "{status}");
        }
        for status in [200, 302, 429, 500, 502, 504, 529] {
            assert!(!reads_error_body(status), "{status}");
        }
        // A 503 body may carry a loading estimate (ADR 021).
        assert!(reads_error_body(503));
    }

    #[test]
    fn a_503_keeps_its_retry_after_and_other_5xx_drop_it() {
        let hint = Some(Duration::from_secs(7));
        assert_eq!(classify_status("p", 503, hint).retry_after(), hint);
        for status in [500, 502, 504] {
            let err = classify_status("p", status, hint);
            assert!(err.is_retryable(), "{status}");
            assert_eq!(err.retry_after(), None, "{status}");
        }
        assert_eq!(classify_status("p", 401, hint).retry_after(), None);
    }

    #[test]
    fn hf_loading_estimate_is_read_from_a_503_body() {
        let body = br#"{"error":"Model BAAI/bge-m3 is currently loading","estimated_time":20.5}"#;
        let err = classify_error("hf", 503, None, body);
        assert!(err.is_retryable());
        assert_eq!(err.retry_after(), Some(Duration::from_millis(20_500)));
        // Rounded up to the millisecond.
        assert_eq!(
            loading_estimate(br#"{"estimated_time":0.0001}"#),
            Some(Duration::from_millis(1))
        );
    }

    #[test]
    fn retry_after_header_wins_over_the_body_estimate() {
        let body = br#"{"estimated_time":20.0}"#;
        let err = classify_error("hf", 503, Some(Duration::from_secs(2)), body);
        assert_eq!(err.retry_after(), Some(Duration::from_secs(2)));
        // `Retry-After: 0` says nothing: the body estimate is used instead.
        let err = classify_error("hf", 503, Some(Duration::ZERO), body);
        assert_eq!(err.retry_after(), Some(Duration::from_secs(20)));
        // And with no estimate, the zero header is kept as is.
        let err = classify_error("hf", 503, Some(Duration::ZERO), b"");
        assert_eq!(err.retry_after(), Some(Duration::ZERO));
    }

    #[test]
    fn loading_estimate_ignores_junk_and_other_statuses() {
        for body in [
            &b""[..],
            b"not json",
            br#"{"estimated_time":"soon"}"#,
            br#"{"estimated_time":-3}"#,
            br#"{"estimated_time":0}"#,
            br#"{"error":{"estimated_time":5}}"#,
            br"[1,2]",
        ] {
            assert_eq!(loading_estimate(body), None, "{body:?}");
        }
        // Huge estimates are clamped, never overflow.
        assert_eq!(
            loading_estimate(br#"{"estimated_time":1e300}"#),
            Some(Duration::from_secs(86_400))
        );
        // Only a 503 reads the body estimate.
        let body = br#"{"estimated_time":5}"#;
        assert_eq!(classify_error("p", 500, None, body).retry_after(), None);
    }

    #[test]
    fn status_429_is_rate_limited_with_retry_after() {
        let err = classify_status("openai", 429, Some(Duration::from_secs(2)));
        match err {
            ProviderError::RateLimited {
                provider,
                retry_after,
            } => {
                assert_eq!(provider, "openai");
                assert_eq!(retry_after, Some(Duration::from_secs(2)));
            }
            other => panic!("expected RateLimited, got {other:?}"),
        }
    }

    #[test]
    fn status_500_is_retryable_upstream() {
        match classify_status("openai", 503, None) {
            ProviderError::Upstream {
                status, retryable, ..
            } => {
                assert_eq!(status, 503);
                assert!(retryable);
            }
            other => panic!("expected Upstream, got {other:?}"),
        }
    }

    #[test]
    fn status_401_is_fatal_upstream() {
        match classify_status("openai", 401, None) {
            ProviderError::Upstream {
                status, retryable, ..
            } => {
                assert_eq!(status, 401);
                assert!(!retryable);
            }
            other => panic!("expected Upstream, got {other:?}"),
        }
    }

    #[test]
    fn retry_after_parses_only_delta_seconds() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(reqwest::header::RETRY_AFTER, "5".parse().unwrap());
        assert_eq!(parse_retry_after(&headers), Some(Duration::from_secs(5)));

        headers.insert(
            reqwest::header::RETRY_AFTER,
            "Wed, 21 Oct 2025 07:28:00 GMT".parse().unwrap(),
        );
        assert_eq!(parse_retry_after(&headers), None);
    }

    #[test]
    fn unix_timestamp_is_a_plausible_recent_value() {
        // Sanity-bounds the result against a fixed past instant (2024-01-01
        // UTC) without pinning it to an exact wall-clock value.
        assert!(unix_timestamp() > 1_704_067_200);
    }

    #[test]
    fn strict_mode_rejects_the_first_unsupported_chat_field_naming_it() {
        let mut extra = serde_json::Map::new();
        extra.insert(
            "response_format".to_owned(),
            serde_json::json!({ "type": "json_object" }),
        );
        let err = check_unsupported_chat_fields("anthropic", true, &extra, &["response_format"])
            .unwrap_err();
        match err {
            ProviderError::UnsupportedField { provider, field } => {
                assert_eq!(provider, "anthropic");
                assert_eq!(field, "response_format");
            }
            other => panic!("expected UnsupportedField, got {other:?}"),
        }
    }

    #[test]
    fn lenient_mode_accepts_unsupported_chat_fields() {
        let mut extra = serde_json::Map::new();
        extra.insert("seed".to_owned(), serde_json::json!(42));
        extra.insert("logprobs".to_owned(), serde_json::json!(true));
        assert!(check_unsupported_chat_fields("p", false, &extra, &["seed", "logprobs"]).is_ok());
    }

    #[test]
    fn null_valued_and_absent_fields_pass_even_in_strict_mode() {
        let mut extra = serde_json::Map::new();
        extra.insert("seed".to_owned(), serde_json::Value::Null);
        assert!(check_unsupported_chat_fields("p", true, &extra, &["seed", "logprobs"]).is_ok());
    }

    #[test]
    fn context_length_bodies_are_classified_per_vendor() {
        let cases: &[&[u8]] = &[
            br#"{"error":{"code":"context_length_exceeded","message":"..."}}"#,
            br#"{"type":"error","error":{"type":"invalid_request_error","message":"prompt is too long: 250000 tokens > 200000 maximum"}}"#,
            br#"{"error":{"message":"The input token count (1200000) exceeds the maximum number of tokens allowed (1048576)."}}"#,
            br#"{"message":"Input is too long for requested model."}"#,
            br#"{"message":"too many tokens: total number of tokens in the prompt cannot exceed 128000"}"#,
        ];
        for body in cases {
            match classify_error("p", 400, None, body) {
                ProviderError::ContextLengthExceeded { provider, status } => {
                    assert_eq!((provider.as_str(), status), ("p", 400));
                }
                other => panic!(
                    "expected context length for {:?}, got {other:?}",
                    String::from_utf8_lossy(body)
                ),
            }
        }
    }

    #[test]
    fn a_rejected_gemini_key_is_an_upstream_401() {
        let body = br#"{"error":{"code":400,"message":"API key not valid. Please pass a valid API key.","status":"INVALID_ARGUMENT","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"API_KEY_INVALID","domain":"googleapis.com"}]}}"#;
        assert!(matches!(
            classify_error("google-main", 400, None, body),
            ProviderError::Upstream {
                status: 401,
                retryable: false,
                ..
            }
        ));
        // The same word in a message, or any other 400, stays a 400.
        let prose = br#"{"error":{"code":400,"message":"field API_KEY_INVALID is unknown","status":"INVALID_ARGUMENT"}}"#;
        assert!(matches!(
            classify_error("google-main", 400, None, prose),
            ProviderError::Upstream { status: 400, .. }
        ));
    }

    #[test]
    fn content_filter_bodies_are_classified() {
        let body = br#"{"error":{"code":"content_filter","message":"The response was filtered"}}"#;
        assert!(matches!(
            classify_error("azure", 400, None, body),
            ProviderError::ContentFiltered { status: 400, .. }
        ));
        let body = br#"{"error":{"code":"content_policy_violation"}}"#;
        assert!(matches!(
            classify_error("openai", 400, None, body),
            ProviderError::ContentFiltered { .. }
        ));
    }

    #[test]
    fn a_code_word_outside_a_code_field_is_not_a_refusal() {
        let cases: &[&[u8]] = &[
            // The marker as a parameter name, in the message and in `param`.
            br#"{"error":{"code":"invalid_parameter","message":"Unsupported parameter: content_filter"}}"#,
            br#"{"error":{"code":"invalid_parameter","param":"content_filter"}}"#,
            // A longer identifier that contains a marker.
            br#"{"error":{"code":"context_length_exceeded_for_tools_schema"}}"#,
            br#"{"error":{"code":"not_a_content_filter"}}"#,
        ];
        for body in cases {
            assert!(
                matches!(
                    classify_error("p", 400, None, body),
                    ProviderError::Upstream { status: 400, .. }
                ),
                "{:?}",
                String::from_utf8_lossy(body)
            );
        }
    }

    #[test]
    fn a_code_is_matched_with_spacing_and_in_a_truncated_body() {
        assert!(matches!(
            classify_error(
                "p",
                400,
                None,
                br#"{"error": {"code" : "Context_Length_Exceeded", "mess"#
            ),
            ProviderError::ContextLengthExceeded { .. }
        ));
        assert!(matches!(
            classify_error(
                "azure",
                400,
                None,
                br#"{"error":{"code":"x","innererror":{"code":"ResponsibleAIPolicyViolation"}}}"#
            ),
            ProviderError::ContentFiltered { .. }
        ));
    }

    #[test]
    fn unrecognised_bodies_and_other_statuses_fall_back_to_classify_status() {
        assert!(matches!(
            classify_error("p", 400, None, br#"{"error":"bad field"}"#),
            ProviderError::Upstream {
                status: 400,
                retryable: false,
                ..
            }
        ));
        // A 5xx is never reclassified, whatever its body says.
        assert!(matches!(
            classify_error("p", 503, None, br"context_length_exceeded"),
            ProviderError::Upstream {
                status: 503,
                retryable: true,
                ..
            }
        ));
        assert!(matches!(
            classify_error("p", 429, None, b""),
            ProviderError::RateLimited { .. }
        ));
    }

    #[test]
    fn the_new_variants_are_client_errors_not_provider_faults() {
        let e = ProviderError::ContextLengthExceeded {
            provider: "p".into(),
            status: 400,
        };
        assert!(!e.is_retryable());
        assert!(!e.is_provider_fault());
        let g = lumen_core::GatewayError::from_provider("p", e);
        assert_eq!((g.code(), g.http_status()), ("LM-2012", 400));
    }
}
