//! The shared HTTP client used by every provider.
//!
//! One [`reqwest::Client`] is created for the whole process and cloned into
//! each provider (a clone is a cheap `Arc` bump), so connections are pooled
//! across providers. `reqwest::Client` uses rustls, never OpenSSL.

use bytes::Bytes;
use futures::stream::{BoxStream, StreamExt};
use lumen_core::ProviderError;
use serde::Serialize;
use std::future::Future;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

use crate::mapping::{classify_error, parse_retry_after};

/// Most bytes of an upstream error body read for classification (ADR 014).
const MAX_ERROR_BODY: usize = 16 * 1024;

/// Longest wait for an upstream error body. An upstream that sends a 4xx or
/// 503 header and then stalls the body must not hold the request until the
/// first-token timeout (and turn a client error into a retryable timeout, or
/// delay a cold-start retry).
const ERROR_BODY_DEADLINE: Duration = Duration::from_millis(500);

/// Read at most [`MAX_ERROR_BODY`] bytes of an error response, only for the
/// statuses [`crate::mapping::reads_error_body`] selects (client errors but
/// 429, and 503 for its loading estimate, ADR 021), for at most
/// [`ERROR_BODY_DEADLINE`]; on the deadline the bytes read so far are used
/// (plain status classification applies when they carry no marker).
/// Cancellation is the caller's: every call site runs inside [`with_cancel`].
/// Never returned to a client; only its bounded, redacted message is logged
/// (see [`crate::mapping::upstream_error_detail`]).
pub(crate) async fn error_body_prefix(response: reqwest::Response) -> Vec<u8> {
    if !crate::mapping::reads_error_body(response.status().as_u16()) {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut stream = response.bytes_stream();
    let read = async {
        while let Some(Ok(chunk)) = stream.next().await {
            let room = MAX_ERROR_BODY.saturating_sub(out.len());
            out.extend_from_slice(&chunk[..chunk.len().min(room)]);
            if out.len() >= MAX_ERROR_BODY {
                break;
            }
        }
    };
    // A timeout only means the body stalled; what arrived is still usable.
    let _ = tokio::time::timeout(ERROR_BODY_DEADLINE, read).await;
    out
}

/// Build the process-wide HTTP client with default timeouts (10 s connect,
/// 300 s overall). Prefer [`build_client_with`] to honour the operator's
/// resilience config (M6).
#[must_use]
pub fn build_client() -> reqwest::Client {
    build_client_with(Duration::from_secs(10), Duration::from_secs(300))
}

/// Build an HTTP client with an explicit connect timeout (LM-3012 - M6 §6.4)
/// and an overall backstop.
///
/// The `overall` cap is a safety net so a wedged upstream cannot pin a
/// connection forever; the executor's total timeout (and cancellation on client
/// disconnect) normally fire first. Normally one pooled client is shared across
/// all providers, so `connect` is the process-wide default; a provider that
/// sets `connect_timeout_ms` is given a dedicated client built here with its own
/// connect timeout (ADR 005, 2026-07-15 amendment).
///
/// This client never follows redirects. reqwest strips `Authorization` on a
/// cross-host hop, but not the custom auth headers several providers use
/// (`x-api-key`, `api-key`, `x-goog-api-key`, `Api-Key`), so following a 3xx
/// from an upstream, a stale `base_url` or a hostile proxy would hand the
/// provider key to whatever host it names. Provider APIs never legitimately
/// redirect: a 3xx surfaces as a fatal upstream error through
/// `classify_status` instead. Traffic that carries no provider credential
/// uses [`build_credential_free_client_with`].
#[must_use]
pub fn build_client_with(connect: Duration, overall: Duration) -> reqwest::Client {
    base_builder(connect, overall)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        // Falls back to the default client if the builder somehow fails; the
        // default is always constructible, so this cannot panic in practice.
        .unwrap_or_default()
}

/// Build an HTTP client with the same timeouts and keepalives as
/// [`build_client_with`], but reqwest's default redirect policy (up to 10
/// hops). For requests that carry NO provider credential: the background
/// health probe (a liveness endpoint behind a `301` stays up) and outbound
/// webhook deliveries (a redirecting receiver still gets its events). Never
/// hand this client to a provider.
#[must_use]
pub fn build_credential_free_client_with(connect: Duration, overall: Duration) -> reqwest::Client {
    base_builder(connect, overall)
        .redirect(reqwest::redirect::Policy::default())
        .build()
        // Same always-constructible fallback as `build_client_with`.
        .unwrap_or_default()
}

/// Timeouts, user agent and keepalives shared by every gateway client.
fn base_builder(connect: Duration, overall: Duration) -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .connect_timeout(connect)
        .timeout(overall)
        .user_agent(concat!("lumen/", env!("CARGO_PKG_VERSION")))
        // HTTP/2 is negotiated via ALPN where the upstream offers it (the
        // hosted providers all do), multiplexing concurrent requests over a
        // few connections instead of one TCP+TLS handshake per in-flight
        // request; h1-only upstreams (Ollama, TEI) are untouched by ALPN
        // fallback. The h2 keepalive pings detect a silently dead connection
        // (NAT reap, upstream restart) in seconds instead of stalling a
        // request on it until the OS gives up; `while_idle` keeps pooled
        // connections warm so the next request doesn't pay a new handshake.
        .http2_keep_alive_interval(Duration::from_secs(30))
        .http2_keep_alive_timeout(Duration::from_secs(10))
        .http2_keep_alive_while_idle(true)
        // Same protection for pooled h1 connections, at the TCP layer.
        .tcp_keepalive(Duration::from_secs(60))
}

/// POST `body` as JSON to `url`, with optional bearer auth, honouring `cancel`.
///
/// The whole request/response is subject to cancellation (see [`with_cancel`]),
/// so a client disconnect aborts the in-flight upstream call. On a success
/// status the raw response body is returned for the provider to translate; on a
/// non-success status the shared [`classify_error`] policy applies (429 → rate
/// limited, 5xx → retryable upstream, other → fatal upstream). Transport
/// failures map to [`ProviderError::Timeout`] or [`ProviderError::Unavailable`].
///
/// Every provider shares this path so transport handling and error
/// classification are identical across them; only body translation differs.
pub async fn post_json<B>(
    client: &reqwest::Client,
    url: &str,
    body: &B,
    api_key: Option<&str>,
    provider: &str,
    cancel: &CancellationToken,
) -> Result<Bytes, ProviderError>
where
    B: Serialize + ?Sized,
{
    let mut builder = client.post(url).json(body);
    if let Some(key) = api_key {
        builder = builder.bearer_auth(key);
    }
    send(builder, provider, cancel).await
}

/// Like [`post_json`], for a body the caller already serialized (the
/// decisions codecs write their JSON by hand to keep key order and raw
/// values).
pub async fn post_json_bytes(
    client: &reqwest::Client,
    url: &str,
    body: Vec<u8>,
    api_key: Option<&str>,
    provider: &str,
    cancel: &CancellationToken,
) -> Result<Bytes, ProviderError> {
    let mut builder = client
        .post(url)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(body);
    if let Some(key) = api_key {
        builder = builder.bearer_auth(key);
    }
    send(builder, provider, cancel).await
}

/// Like [`post_json_bytes`], with arbitrary request headers instead of
/// bearer auth (Google's `x-goog-api-key`) and the caller's error
/// classification (which normally wraps [`classify_error`]). Header values
/// must never be logged.
pub async fn post_json_with_raw_headers(
    client: &reqwest::Client,
    url: &str,
    body: Vec<u8>,
    headers: &[(&str, &str)],
    provider: &str,
    cancel: &CancellationToken,
    classify: fn(&str, u16, Option<Duration>, &[u8]) -> ProviderError,
) -> Result<Bytes, ProviderError> {
    let mut builder = client
        .post(url)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(body);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    send_classified(builder, provider, cancel, classify).await
}

/// Like [`post_json`], but applies arbitrary request headers instead of bearer
/// auth. Used by providers whose auth is not a bearer token (e.g. Anthropic's
/// `x-api-key` + `anthropic-version`). Header values must never be logged.
pub async fn post_json_with_headers<B>(
    client: &reqwest::Client,
    url: &str,
    body: &B,
    headers: &[(&str, &str)],
    provider: &str,
    cancel: &CancellationToken,
) -> Result<Bytes, ProviderError>
where
    B: Serialize + ?Sized,
{
    let mut builder = client.post(url).json(body);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    send(builder, provider, cancel).await
}

/// POST a `multipart/form-data` body to `url` with the given request headers
/// (bearer auth is one of them, or a vendor key header), honouring `cancel`.
/// Used by speech to text (ADR 026), whose upstreams take an audio upload.
/// Same transport handling and error classification as [`post_json`].
/// Header values must never be logged.
pub async fn post_multipart(
    client: &reqwest::Client,
    url: &str,
    form: reqwest::multipart::Form,
    headers: &[(&str, &str)],
    provider: &str,
    cancel: &CancellationToken,
) -> Result<Bytes, ProviderError> {
    let mut builder = client.post(url).multipart(form);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    send(builder, provider, cancel).await
}

/// Open a streaming POST: send `body` as JSON (optional bearer auth), and on a
/// success status return the response body as a `Bytes` stream, mapping
/// transport errors to [`ProviderError`]. The initial send honours `cancel`; the
/// returned stream is aborted by being dropped (the server holds the cancel drop
/// guard inside the response body - see ADR 004). A non-success status is
/// classified and returned as `Err` before any streaming begins.
pub async fn open_stream<B>(
    client: &reqwest::Client,
    url: &str,
    body: &B,
    api_key: Option<&str>,
    provider: &str,
    cancel: &CancellationToken,
) -> Result<BoxStream<'static, Result<Bytes, ProviderError>>, ProviderError>
where
    B: Serialize + ?Sized,
{
    let mut builder = client.post(url).json(body);
    if let Some(key) = api_key {
        builder = builder.bearer_auth(key);
    }
    open(builder, provider, cancel).await
}

/// Like [`open_stream`], but applies arbitrary request headers instead of
/// bearer auth (Anthropic's `x-api-key`, Google's `x-goog-api-key`). Header
/// values must never be logged.
pub async fn open_stream_with_headers<B>(
    client: &reqwest::Client,
    url: &str,
    body: &B,
    headers: &[(&str, &str)],
    provider: &str,
    cancel: &CancellationToken,
) -> Result<BoxStream<'static, Result<Bytes, ProviderError>>, ProviderError>
where
    B: Serialize + ?Sized,
{
    let mut builder = client.post(url).json(body);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    open(builder, provider, cancel).await
}

/// Send a prepared streaming request and return the response body as a `Bytes`
/// stream (shared core of the two `open_stream*` variants).
async fn open(
    builder: reqwest::RequestBuilder,
    provider: &str,
    cancel: &CancellationToken,
) -> Result<BoxStream<'static, Result<Bytes, ProviderError>>, ProviderError> {
    let call = async {
        lumen_core::attempt::mark_sent();
        let response = builder
            .send()
            .await
            .map_err(|e| map_transport(provider, &e))?;
        let status = response.status();
        if status.is_success() {
            Ok(response)
        } else {
            let retry_after = parse_retry_after(response.headers());
            let code = status.as_u16();
            let body = error_body_prefix(response).await;
            Err(classify_error(provider, code, retry_after, &body))
        }
    };

    let response = with_cancel(cancel, call).await?;
    Ok(body_stream(response, provider.to_owned()))
}

/// The body of `response` as a stream, every chunk of which is noted on the
/// running attempt: it is how the server knows a stream is alive while its
/// translator has nothing to forward.
pub(crate) fn body_stream(
    response: reqwest::Response,
    provider: String,
) -> BoxStream<'static, Result<Bytes, ProviderError>> {
    let attempt = lumen_core::attempt::current();
    response
        .bytes_stream()
        .map(move |item| {
            if let (Some(attempt), Ok(chunk)) = (&attempt, &item) {
                attempt.note_received(chunk.len());
            }
            item.map_err(|e| map_transport(&provider, &e))
        })
        .boxed()
}

/// Send a prepared request, honouring `cancel`, and classify the outcome. On a
/// success status the raw body is returned; otherwise the shared
/// [`classify_error`] policy applies.
async fn send(
    builder: reqwest::RequestBuilder,
    provider: &str,
    cancel: &CancellationToken,
) -> Result<Bytes, ProviderError> {
    send_classified(builder, provider, cancel, classify_error).await
}

/// [`send`] with the caller's classification of an error status.
async fn send_classified(
    builder: reqwest::RequestBuilder,
    provider: &str,
    cancel: &CancellationToken,
    classify: fn(&str, u16, Option<Duration>, &[u8]) -> ProviderError,
) -> Result<Bytes, ProviderError> {
    let call = async {
        lumen_core::attempt::mark_sent();
        let response = builder
            .send()
            .await
            .map_err(|e| map_transport(provider, &e))?;
        let status = response.status();

        if status.is_success() {
            response
                .bytes()
                .await
                .map_err(|e| map_transport(provider, &e))
        } else {
            let retry_after = parse_retry_after(response.headers());
            let code = status.as_u16();
            let body = error_body_prefix(response).await;
            Err(classify(provider, code, retry_after, &body))
        }
    };

    with_cancel(cancel, call).await
}

/// Map a reqwest transport error to a provider error, distinguishing a timeout
/// from an unreachable upstream. Never embeds the URL or any request detail.
pub(crate) fn map_transport(provider: &str, err: &reqwest::Error) -> ProviderError {
    if err.is_connect() {
        lumen_core::attempt::mark_unreachable();
    }
    if err.is_timeout() {
        // A timeout during connection establishment is distinct from a read
        // timeout (LM-3012 vs LM-3005) so operators can tell a dead host from
        // a slow one (M6 §6.4).
        if err.is_connect() {
            ProviderError::ConnectTimeout {
                provider: provider.to_owned(),
            }
        } else {
            ProviderError::Timeout {
                provider: provider.to_owned(),
            }
        }
    } else {
        ProviderError::Unavailable {
            provider: provider.to_owned(),
        }
    }
}

/// Run an upstream call, aborting it if `cancel` fires first.
///
/// When the downstream client disconnects the token fires, `fut` is dropped,
/// and the underlying reqwest future is cancelled - closing the connection so
/// the upstream stops working. `biased` makes cancellation win a tie.
pub async fn with_cancel<F, T>(cancel: &CancellationToken, fut: F) -> Result<T, ProviderError>
where
    F: Future<Output = Result<T, ProviderError>>,
{
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(ProviderError::Cancelled),
        result = fut => result,
    }
}
