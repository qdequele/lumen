//! `POST /v1/audio/transcriptions` - OpenAI-format speech to text (ADR 026).
//!
//! The body is `multipart/form-data` as the OpenAI SDKs send it: one `file`
//! part (the audio) and text parts. `model`, `language`, `prompt`,
//! `response_format`, `temperature` and `stream` fill their fields; every
//! other text part goes to the extras as the string it was (upstreams take
//! text parts too, so nothing is reinterpreted). A part named `name[]`, or a
//! name repeated, is a list (`timestamp_granularities[]=word`).
//!
//! Flow: parse and validate -> route (model -> provider chain) -> admit
//! (budget/quota, memory only) -> transcribe (fallback) -> settle (ADR 003
//! tokens, audio seconds, cost) -> response. A per-request
//! [`CancellationToken`] aborts the upstream call on client disconnect.
//!
//! The audio and the transcript are request content: never logged and never
//! in `usage_log`.

use axum::extract::{FromRequest, Multipart, Request, State};
use axum::http::{header, HeaderMap};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use lumen_core::{
    tokens, AudioFile, Capability, GatewayError, MediaTypeUsage, MediaUsage, ProviderError,
    TranscriptionRequest, TranscriptionResponse, TranscriptionUsage,
};
use lumen_router::retry::RetryPolicy;
use serde_json::{Map, Value};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

use crate::accounting::{Accounting, Outcome, Target, TokenBreakdown, Units};
use crate::attempts::Called;
use crate::auth::AuthedKey;
use crate::bandwidth::UpstreamMark;
use crate::byok::{RequestKeys, Served};
use crate::error::{body_rejection, ApiError};
use crate::facts::Facts;
use crate::reserve::{dearest, Estimate};
use crate::resilience::routing_headers;
use crate::state::AppState;

/// The least time one attempt is given (ADR 026, D9): a long recording takes
/// minutes to transcribe. Kept under the 300 s at which HTTP clients and
/// proxies commonly give up on a response that has sent no header.
const MIN_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(270);

/// Handle a speech-to-text request.
pub async fn transcriptions_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    key: Option<Extension<AuthedKey>>,
    Extension(mark): Extension<UpstreamMark>,
    request: Request,
) -> Result<Response, ApiError> {
    let req = read_request(&state, request).await?;
    // Blank model, empty file, an unserved `response_format`, `stream`:
    // LM-1001 before any routing.
    req.validate()?;
    run(state, &headers, key, &mark, req).await
}

/// The request pipeline.
// One straight-line request pipeline, like the other capability handlers.
#[allow(clippy::too_many_lines)]
async fn run(
    state: AppState,
    headers: &HeaderMap,
    key: Option<Extension<AuthedKey>>,
    mark: &UpstreamMark,
    req: TranscriptionRequest,
) -> Result<Response, ApiError> {
    // A deprecated bare id resolves to its `provider/model` id. An account
    // key also resolves its account's own virtual models (ADR 022), a
    // project key its project's (ADR 029).
    let account = key.as_deref().and_then(|k| k.0.virtual_models_scope());
    let account = account.as_deref().map(String::as_str);
    let client_model = state.resilience.canonical_model_for(account, &req.model);
    // Facts are only built for a virtual model (ADR 014).
    let mut decision =
        state
            .resilience
            .decide_for(Capability::SpeechToText, account, &client_model, |_| {
                Facts::transcription(headers, key.as_deref(), &req)
            })?;
    let chain = lumen_router::resolve_transcription_decision(&state.registry, &mut decision)?;
    let Some(first) = chain.first() else {
        return Err(GatewayError::Internal("empty transcription chain".to_owned()).into());
    };
    let primary = decision.primary_model().to_owned();
    let mut links = lumen_router::decision_links(
        &decision,
        chain.iter().map(|l| l.route.provider_name.as_str()),
    );
    let exec = state.resilience.exec_config(&primary);
    // Each link is retried on its own provider's policy (ADR 021).
    state.resilience.apply_retry_overrides(&mut links);
    for link in &mut links {
        let configured = link.first_token.unwrap_or(exec.first_token);
        link.first_token = Some(configured.max(MIN_ATTEMPT_TIMEOUT));
        // One attempt per target (ADR 026, D9): a transcription that timed
        // out may still be running, and billed, upstream. A fallback target
        // still runs.
        link.retry = Some(RetryPolicy {
            max_attempts: 1,
            ..link.retry.unwrap_or(exec.retry)
        });
    }

    // Admission BEFORE the upstream call (M5 5.2): the audio's estimated
    // tokens and minutes, plus a transcript allowance. Settled below.
    let pricing = state.pricing();
    let estimated_seconds = req.file.estimated_seconds();
    let estimated_input = tokens::estimate_transcription_input(&req);
    let reserved_output = tokens::reserve_transcript_tokens(estimated_seconds);
    let keys = RequestKeys::new(&state.team_pools, key.as_deref()).for_chain(
        &state.registry,
        chain.iter().map(|l| l.route.provider_name.as_str()),
    );
    // Links served from a team pool get their own breaker (ADR 018).
    keys.scope_links(&state.registry, &mut links);
    // The dearest target the platform's keys may serve (BYOK: `reserve`).
    let reserved = dearest(&keys, &state.registry, &links, |_, model| Estimate {
        tokens: estimated_input.saturating_add(reserved_output),
        cost: pricing.token_cost(model, estimated_input, reserved_output)
            + pricing.audio_cost(model, estimated_seconds),
    });
    let mut accounting = Accounting::begin(
        &state,
        headers,
        key.as_deref(),
        Target {
            capability: "speech_to_text",
            model: &client_model,
            provider: &first.route.provider_name,
            account_model: decision.account,
        },
        reserved.tokens,
        reserved.cost,
        pricing.clone(),
    )?;

    accounting.expect(estimated_input, Units::AudioSeconds(estimated_seconds));

    // Per-request cancellation. The guard fires on handler drop (client
    // disconnect), aborting the in-flight upstream call.
    let cancel = CancellationToken::new();
    let _guard = cancel.clone().drop_guard();

    let verbose = req.verbose();
    let audio_bytes = u64::try_from(req.file.bytes.len()).unwrap_or(u64::MAX);
    let executed =
        lumen_router::executor::execute(&links, &state.resilience.breakers, &exec, &cancel, |i| {
            let link = &chain[i].route;
            let platform = link.provider.clone();
            let provider_name = link.provider_name.as_str();
            let called = Called {
                provider: provider_name,
                model: &links[i].model_id,
                log: accounting.attempts(),
            };
            let (keys, registry, req, cancel) = (&keys, &*state.registry, &req, &cancel);
            async move {
                // Marked only when an upstream call is actually sent. The
                // request copy is cheap: the audio is a shared buffer.
                let call =
                    |provider: Option<Arc<dyn lumen_core::TranscriptionProvider>>| async move {
                        let provider = provider.ok_or_else(|| ProviderError::Unavailable {
                            provider: provider_name.to_owned(),
                        })?;
                        mark.mark();
                        let mut upstream = req.clone();
                        link.upstream_id.clone_into(&mut upstream.model);
                        provider.transcribe(upstream, cancel.clone()).await
                    };
                keys.attempt(
                    registry,
                    i,
                    called,
                    || call(Some(platform)),
                    |set| call(set.transcribe.clone()),
                )
                .await
            }
        })
        .await
        // Every attempt failed: still leave a status-only usage row.
        .map_err(|e| accounting.fail(e))?;

    let (mut response, served) = executed.value;
    accounting.served_by(&executed.model_used, &executed.provider_used);
    let route = decision.route_of(executed.index);
    accounting.set_route(route, decision.account);

    let usage = settle_usage(&response, &req, estimated_seconds);
    let seconds = usage.seconds.unwrap_or(estimated_seconds);
    if verbose && response.duration.is_none() {
        response.duration = response.upstream_seconds;
    }
    response.shape_for(verbose);
    response.usage = Some(usage);
    let cost = pricing.token_cost(
        &executed.model_used,
        usage.input_tokens,
        usage.output_tokens,
    ) + pricing.audio_cost(&executed.model_used, seconds);
    accounting.finish(&Outcome {
        tokens_in: usage.input_tokens,
        tokens_out: usage.output_tokens,
        estimated: usage.estimated == Some(true),
        search_units: None,
        breakdown: TokenBreakdown::default(),
        media: audio_media(audio_bytes),
        cost,
        status: 200,
        billable: matches!(served, Served::Platform),
    });

    Ok((routing_headers(&executed.model_used, route), Json(response)).into_response())
}

/// ADR 003 and 026: the upstream's counts win; a missing duration is the
/// file's estimate, a missing input count is the duration's token estimate
/// (plus the prompt), a missing output count is the transcript's. Any count
/// the gateway derived flags the usage - never a silent zero.
fn settle_usage(
    response: &TranscriptionResponse,
    req: &TranscriptionRequest,
    estimated_seconds: f64,
) -> TranscriptionUsage {
    let upstream = response.usage.unwrap_or_default();
    let (seconds, seconds_estimated) = match response.upstream_seconds {
        Some(s) => (s, false),
        None => (estimated_seconds, true),
    };
    let (input_tokens, input_estimated) = match upstream.input_tokens {
        0 => (
            tokens::estimate_audio_tokens(seconds)
                .saturating_add(req.prompt.as_deref().map_or(0, tokens::estimate_text)),
            true,
        ),
        n => (n, false),
    };
    let (output_tokens, output_estimated) = match upstream.output_tokens {
        0 => {
            let estimate = tokens::estimate_text(&response.text);
            (estimate, estimate > 0)
        }
        n => (n, false),
    };
    TranscriptionUsage {
        input_tokens,
        output_tokens,
        total_tokens: input_tokens.saturating_add(output_tokens),
        seconds: Some(seconds),
        estimated: (seconds_estimated || input_estimated || output_estimated).then_some(true),
    }
}

/// The uploaded audio as a media measurement (Prometheus media counters).
fn audio_media(bytes: u64) -> MediaUsage {
    MediaUsage {
        count: 1,
        bytes,
        by_type: vec![MediaTypeUsage {
            media_type: "audio".to_owned(),
            count: 1,
            bytes,
        }],
    }
}

/// Read a speech-to-text request from a multipart body.
///
/// # Errors
/// `LM-1001` for a body that is not multipart, a malformed body, a missing
/// `file` or a field of the wrong type; `LM-1002` past the body limit.
pub async fn read_request(
    state: &AppState,
    request: Request,
) -> Result<TranscriptionRequest, ApiError> {
    let is_multipart = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim_start().starts_with("multipart/form-data"));
    if !is_multipart {
        return Err(GatewayError::InvalidRequest(
            "the body must be multipart/form-data with a `file` part holding the audio".to_owned(),
        )
        .into());
    }
    let limit = state.body_limit;
    let mut multipart = Multipart::from_request(request, state)
        .await
        .map_err(|e| body_rejection(&e, limit))?;

    let mut file = None;
    let mut fields: Map<String, Value> = Map::new();
    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|e| body_rejection(&e, limit))?
    {
        let name = field.name().unwrap_or_default().to_owned();
        if name == "file" {
            let filename = field.file_name().unwrap_or_default().to_owned();
            let media_type = field.content_type().map(str::to_owned);
            let bytes = field.bytes().await.map_err(|e| body_rejection(&e, limit))?;
            file = Some(AudioFile {
                bytes,
                filename,
                media_type,
            });
            continue;
        }
        let text = field.text().await.map_err(|e| body_rejection(&e, limit))?;
        push_field(&mut fields, &name, &text);
    }
    let file = file.ok_or_else(|| {
        GatewayError::InvalidRequest("`file` is required: the audio to transcribe".to_owned())
    })?;
    build_request(fields, file).map_err(Into::into)
}

/// Add one text part: `name[]` or a repeated name makes a list.
fn push_field(fields: &mut Map<String, Value>, name: &str, text: &str) {
    let (name, is_list) = match name.strip_suffix("[]") {
        Some(base) => (base, true),
        None => (name, false),
    };
    let value = Value::String(text.to_owned());
    match fields.get_mut(name) {
        Some(Value::Array(items)) => items.push(value),
        Some(existing) => {
            let first = existing.take();
            *existing = Value::Array(vec![first, value]);
        }
        None => {
            let value = if is_list {
                Value::Array(vec![value])
            } else {
                value
            };
            fields.insert(name.to_owned(), value);
        }
    }
}

/// The request from the parsed text parts and the file.
fn build_request(
    mut fields: Map<String, Value>,
    file: AudioFile,
) -> Result<TranscriptionRequest, GatewayError> {
    let mut string = |name: &str| -> Result<Option<String>, GatewayError> {
        match fields.remove(name) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) => Ok(Some(s)),
            Some(_) => Err(GatewayError::InvalidRequest(format!(
                "`{name}` must be a single text value"
            ))),
        }
    };
    let model = string("model")?.unwrap_or_default();
    let language = string("language")?.filter(|l| !l.trim().is_empty());
    let prompt = string("prompt")?.filter(|p| !p.trim().is_empty());
    let response_format = string("response_format")?;
    let temperature = match string("temperature")? {
        None => None,
        Some(t) => Some(t.trim().parse::<f64>().map_err(|_| {
            GatewayError::InvalidRequest("`temperature` must be a number".to_owned())
        })?),
    };
    let stream = match string("stream")?.as_deref().map(str::trim) {
        None | Some("false") => false,
        Some("true") => true,
        Some(_) => {
            return Err(GatewayError::InvalidRequest(
                "`stream` must be true or false".to_owned(),
            ))
        }
    };
    Ok(TranscriptionRequest {
        model,
        file,
        language,
        prompt,
        response_format,
        temperature,
        stream,
        extra: fields,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;

    fn audio() -> AudioFile {
        AudioFile {
            // 32 000 bytes of an MP3-looking file: 2 s at the size estimate.
            bytes: Bytes::from({
                let mut v = b"ID3".to_vec();
                v.resize(32_000, 0);
                v
            }),
            filename: "a.mp3".to_owned(),
            media_type: None,
        }
    }

    fn request(prompt: Option<&str>) -> TranscriptionRequest {
        TranscriptionRequest {
            model: "m".to_owned(),
            file: audio(),
            language: None,
            prompt: prompt.map(str::to_owned),
            response_format: None,
            temperature: None,
            stream: false,
            extra: Map::new(),
        }
    }

    fn response(usage: Option<TranscriptionUsage>, seconds: Option<f64>) -> TranscriptionResponse {
        TranscriptionResponse {
            text: "hello world".to_owned(),
            language: None,
            duration: None,
            segments: None,
            words: None,
            usage,
            upstream_seconds: seconds,
        }
    }

    #[test]
    fn upstream_counts_and_seconds_win_and_are_not_flagged() {
        let usage = settle_usage(
            &response(
                Some(TranscriptionUsage {
                    input_tokens: 40,
                    output_tokens: 3,
                    ..TranscriptionUsage::default()
                }),
                Some(2.5),
            ),
            &request(None),
            9.0,
        );
        assert_eq!(
            (usage.input_tokens, usage.output_tokens, usage.total_tokens),
            (40, 3, 43)
        );
        assert_eq!(usage.seconds, Some(2.5));
        assert_eq!(usage.estimated, None);
    }

    #[test]
    fn missing_usage_is_estimated_from_the_duration_and_the_text() {
        // 60 s reported by the upstream, no tokens: 1000 audio tokens plus
        // the prompt, and the 11-byte transcript as 3 output tokens.
        let usage = settle_usage(&response(None, Some(60.0)), &request(Some("abcd")), 2.0);
        assert_eq!((usage.input_tokens, usage.output_tokens), (1_001, 3));
        assert_eq!(usage.seconds, Some(60.0));
        assert_eq!(usage.estimated, Some(true));
    }

    #[test]
    fn a_missing_duration_falls_back_to_the_file_estimate_and_is_flagged() {
        let usage = settle_usage(
            &response(
                Some(TranscriptionUsage {
                    input_tokens: 10,
                    output_tokens: 3,
                    ..TranscriptionUsage::default()
                }),
                None,
            ),
            &request(None),
            2.0,
        );
        assert_eq!(usage.seconds, Some(2.0));
        assert_eq!(usage.estimated, Some(true));
    }

    #[test]
    fn list_parts_and_repeats_become_arrays() {
        let mut fields = Map::new();
        push_field(&mut fields, "timestamp_granularities[]", "word");
        push_field(&mut fields, "timestamp_granularities[]", "segment");
        push_field(&mut fields, "keyterms", "alpha");
        push_field(&mut fields, "keyterms", "beta");
        push_field(&mut fields, "diarize", "true");
        push_field(&mut fields, "num_speakers", "2");
        assert_eq!(
            fields["timestamp_granularities"],
            serde_json::json!(["word", "segment"])
        );
        assert_eq!(fields["keyterms"], serde_json::json!(["alpha", "beta"]));
        // Kept as the text sent: upstreams take text parts.
        assert_eq!(fields["diarize"], Value::from("true"));
        assert_eq!(fields["num_speakers"], Value::from("2"));
    }

    #[test]
    fn a_prompt_or_language_that_looks_like_json_stays_text() {
        for prompt in ["true", "[\"Lumen\",\"Meilisearch\"]", "{\"a\":1}", "3.10"] {
            let mut fields = Map::new();
            push_field(&mut fields, "model", "m");
            push_field(&mut fields, "prompt", prompt);
            push_field(&mut fields, "language", "1");
            let req = build_request(fields, audio()).unwrap();
            assert_eq!(req.prompt.as_deref(), Some(prompt));
            assert_eq!(req.language.as_deref(), Some("1"));
        }
    }

    #[test]
    fn the_known_fields_are_typed_and_the_rest_kept() {
        let mut fields = Map::new();
        for (k, v) in [
            ("model", "groq/whisper"),
            ("language", "fr"),
            ("temperature", "0.2"),
            ("response_format", "verbose_json"),
            ("diarize", "true"),
        ] {
            push_field(&mut fields, k, v);
        }
        let req = build_request(fields, audio()).unwrap();
        assert_eq!(req.model, "groq/whisper");
        assert_eq!(req.language.as_deref(), Some("fr"));
        assert_eq!(req.temperature, Some(0.2));
        assert!(req.verbose());
        assert_eq!(req.extra.len(), 1);
        assert_eq!(req.extra["diarize"], Value::from("true"));
    }

    #[test]
    fn mistyped_fields_are_lm_1001() {
        for (k, v) in [("temperature", "warm"), ("stream", "yes")] {
            let mut fields = Map::new();
            push_field(&mut fields, "model", "m");
            push_field(&mut fields, k, v);
            let err = build_request(fields, audio()).unwrap_err();
            assert_eq!(err.code(), "LM-1001", "{k}");
            assert!(err.to_string().contains(k), "{k}: {err}");
        }
    }
}
