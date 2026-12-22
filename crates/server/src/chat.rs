//! `POST /v1/chat/completions` - non-streaming JSON and streaming SSE.
//!
//! Flow: validate → route (model → provider) → chat / chat_stream. A per-request
//! [`CancellationToken`] is cancelled when the client disconnects, aborting the
//! upstream call:
//!
//! * non-streaming: the drop guard is held across the `chat` await;
//! * streaming: the guard is moved INTO the SSE body stream, so dropping the
//!   response (client disconnect) cancels the token and aborts the upstream.
//!
//! Errors that occur before streaming starts are returned as a normal JSON error
//! envelope. The commitment point is the first *content frame*, not the open:
//! the streaming path peeks the first upstream frame (ADR 005, 2026-07-15
//! amendment), so an upstream that opens 200 then errors or closes before any
//! content frame still falls over instead of committing. Once the first content
//! frame is forwarded the request is committed and a later mid-stream error is
//! emitted as a terminal SSE error frame (never retried).
//!
//! The streaming body is wrapped in four guards (see [`to_event_stream`]):
//!
//! * **first-token timeout** - no first frame within the configured window →
//!   LM-3011 error frame (or a plain 504 when the upstream never even answered
//!   the request);
//! * **idle timeout** - a started stream gets no byte from the upstream for
//!   the configured window, keepalives and thinking the client does not see
//!   included → LM-3005 error frame;
//! * **missing terminator** - the upstream ends the stream without ever sending
//!   `data: [DONE]` → LM-3010 error frame (the terminator only ever comes from
//!   the provider byte stream: verbatim upstream for passthrough, translated
//!   terminal event otherwise - the server never fabricates it);
//! * **heartbeat** - a `: ping` SSE comment on idle streams so intermediaries
//!   don't reap a slow upstream (never in the middle of a forwarded event).

use std::convert::Infallible;

use axum::body::Body;
use axum::extract::rejection::JsonRejection;
use axum::extract::State;
use axum::http::{header, HeaderMap};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use bytes::Bytes;
use futures::stream::{BoxStream, StreamExt};
use futures::FutureExt;
use lumen_auth::state::usd_to_micro;
use std::sync::Arc;

use lumen_core::attempt::{self, Attempt};
use lumen_core::{
    tokens, Capability, ChatCompletion, ChatProvider, ChatRequest, GatewayError, ProviderError,
    Usage,
};
use tokio_util::sync::{CancellationToken, DropGuard};

use crate::accounting::{Accounting, Outcome, StreamAccounting, Target, TokenBreakdown, Units};
use crate::attempts::Called;
use crate::auth::AuthedKey;
use crate::bandwidth::UpstreamMark;
use crate::byok::{RequestKeys, Served};
use crate::error::{body_rejection, ApiError};
use crate::facts::Facts;
use crate::image_rescale::{self, RescalePlan};
use crate::pricing::DEFAULT_RESERVED_OUTPUT_TOKENS;
use crate::reserve::{dearest, Estimate};
use crate::resilience::routing_headers;
use crate::state::{AppState, StreamGuards};

/// The most completions one request may ask for (`n`), OpenAI's own limit.
/// Each is reserved at admission, so an absurd value is refused as such.
const MAX_COMPLETIONS: u32 = 128;

/// Handle a chat completion request (streaming or not, per `stream`).
///
/// Both modes run through the M6 resilience executor: the attempts decided for
/// the requested model (a virtual model's targets, ADR 014, or the foundation
/// model alone) are tried in turn with retries, circuit breaking
/// and the per-model timeouts (ADR 005). For streaming, retry/fallback happen
/// while *opening* the upstream byte stream AND while peeking its first frame
/// (ADR 005, 2026-07-15 amendment) - once the first content frame is forwarded
/// the request is committed and the M4 frame guards take over (no more retry).
pub async fn chat(
    State(state): State<AppState>,
    headers: HeaderMap,
    key: Option<Extension<AuthedKey>>,
    Extension(mark): Extension<UpstreamMark>,
    payload: Result<Json<ChatRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    // Malformed body → LM-1001 in our envelope (not axum's plain-text default).
    //
    // A body whose `Content-Length` is over the limit never reaches here:
    // `RequestBodyLimitLayer` (see `app.rs`) answers a bare 413 first, which
    // `app::map_body_limit_response` rewrites into `LM-1002`. A chunked body
    // is only found over the limit while it is read, so it surfaces here as a
    // 413 rejection, mapped to the same `LM-1002`.
    let Json(mut req) = payload.map_err(|e| body_rejection(&e, state.body_limit))?;

    let rescale = image_rescale::Choice::read(&state, &headers)?;

    if req.messages.is_empty() {
        return Err(GatewayError::InvalidRequest("`messages` must not be empty".to_owned()).into());
    }
    if req.n.is_some_and(|n| !(1..=MAX_COMPLETIONS).contains(&n)) {
        return Err(GatewayError::InvalidRequest(format!(
            "`n` must be between 1 and {MAX_COMPLETIONS}"
        ))
        .into());
    }

    // Decide the attempts (ADR 014): a virtual model's routing tree, or the
    // foundation model alone (no facts are built for it). The preset prompt
    // comes from the same routing snapshot as the decision and is applied
    // BEFORE the facts are computed: it counts toward the `input_tokens` fact
    // that `switch` conditions read (ADR 014, ADR 003). It depends only on the
    // requested id, and is applied exactly once. Facts are dropped before any
    // `.await`.
    // A deprecated bare id (`gpt-4o`) resolves to its `provider/model` id.
    // An account key also resolves its account's own virtual models (ADR 022),
    // a project key its project's (ADR 029).
    let account = key.as_deref().and_then(|k| k.0.virtual_models_scope());
    let account = account.as_deref().map(String::as_str);
    let client_model = state.resilience.canonical_model_for(account, &req.model);
    let mut decision = {
        let (headers, key, req) = (&headers, key.as_deref(), &mut req);
        state
            .resilience
            .decide_for(Capability::Chat, account, &client_model, move |preset| {
                if let Some(preset) = preset {
                    preset.apply_prompt(req);
                }
                let req: &ChatRequest = req;
                Facts::chat(headers, key, req)
            })?
    };
    let mut chain = lumen_router::resolve_chat_decision(&state.registry, &mut decision)?;
    let primary = decision.primary_model().to_owned();
    enforce_image_support(&state, &primary, &mut chain, &mut decision, &req)?;
    let mut links = lumen_router::decision_links(
        &decision,
        chain.iter().map(|l| l.route.provider_name.as_str()),
    );
    let exec = state.resilience.exec_config(&primary);
    // Each link is retried on its own provider's policy (ADR 021).
    state.resilience.apply_retry_overrides(&mut links);

    // Admission BEFORE the upstream call (M5 §5.2): reserve the pre-call
    // estimate (prompt heuristic + `max_tokens`, or a default output
    // reservation) against the key's budget; TPM counts the same estimate.
    // The reservation is settled to the real usage afterwards.
    let keys = RequestKeys::new(&state.team_pools, key.as_deref()).for_chain(
        &state.registry,
        chain.iter().map(|l| l.route.provider_name.as_str()),
    );
    // Links served from a team pool get their own breaker (ADR 018).
    keys.scope_links(&state.registry, &mut links);
    let pricing = state.pricing();
    // Rescaling (ADR 031) is planned here from the image headers alone, so
    // that the reservation covers the images that will be sent.
    let models = decision.attempts.iter().map(|a| a.model_id.as_str());
    let rescale = RescalePlan::new(&state, rescale.as_ref(), models, &req);
    let req = Arc::new(req);
    let flat_estimate = tokens::estimate_chat_prompt(&req);
    // The dearest target the platform's keys may serve (BYOK: `reserve`),
    // each at its own price and output cap, for every completion asked for.
    let reserved = dearest(&keys, &state.registry, &links, |i, model| {
        let input = rescale.reserve(i, flat_estimate);
        let output = reserved_output_tokens(&decision.attempts[i], &req);
        Estimate {
            tokens: input.saturating_add(output),
            cost: pricing.token_cost(model, input, output),
        }
    });
    let mut accounting = Accounting::begin(
        &state,
        &headers,
        key.as_deref(),
        Target {
            capability: "chat",
            model: &client_model,
            provider: &chain[0].route.provider_name,
            account_model: decision.account,
        },
        reserved.tokens,
        reserved.cost,
        pricing,
    )?;

    accounting.expect(flat_estimate, Units::None);

    // Per-request cancellation. The guard fires on drop (client disconnect).
    let cancel = CancellationToken::new();
    let guard = cancel.clone().drop_guard();

    // The primary's images, outside its timeouts; a fallback with another
    // limit does its own when its turn comes.
    rescale.run(0, &req, &cancel).await;
    rescale.expect(&mut accounting, &links, flat_estimate, None);

    let ctx = ChatExec {
        state: &state,
        chain: &chain,
        links: &links,
        decision: &decision,
        exec,
        cancel: &cancel,
        req: &req,
        rescale: &rescale,
        flat_estimate,
        mark: &mark,
        keys: &keys,
    };
    if req.stream {
        chat_streaming(&ctx, guard, accounting).await
    } else {
        chat_non_streaming(&ctx, guard, accounting).await
    }
}

/// The output tokens to reserve at admission for `attempt`: the output cap it
/// sends upstream once its overrides apply (ADR 014), so a target that raises
/// the cap cannot run past the key's budget on a small client value, times the
/// completions asked for (`n`). The cap is the larger of `max_tokens` and
/// `max_completion_tokens` (OpenAI-compatible providers forward the latter
/// verbatim); an attempt that ends with neither reserves the default. The two
/// spellings are resolved together, as the overrides treat them as one field:
/// a `default` on one never adds to a client value under the other.
fn reserved_output_tokens(
    attempt: &lumen_router::virtual_models::Attempt,
    req: &ChatRequest,
) -> u64 {
    let cap = |v: Option<serde_json::Value>| {
        v.and_then(|v| v.as_u64())
            .filter(|v| u32::try_from(*v).is_ok())
    };
    let (tokens, completion) = attempt.output_caps(
        req.max_tokens.map(serde_json::Value::from),
        req.extra.get("max_completion_tokens").cloned(),
    );
    cap(tokens)
        .max(cap(completion))
        .unwrap_or(DEFAULT_RESERVED_OUTPUT_TOKENS)
        .saturating_mul(u64::from(req.n.unwrap_or(1).max(1)))
}

/// Reject image inputs the resolved route cannot serve, before any upstream
/// call: `LM-2003` if the model is not declared vision-capable, `LM-2004` if a
/// remote image URL is bound for a provider that only takes inline base64,
/// `LM-2008` if a provider-native image source (Anthropic `file_id`, Gemini
/// `fileUri`) is bound for a provider that cannot resolve it (issue #12).
///
/// The three rejections judge the primary. Fallback targets that cannot take
/// the request's images (no `image` modality, or a provider that cannot fetch
/// its remote URLs or resolve its provider-native sources) are then removed
/// from `chain` and `decision` (see [`drop_incompatible_fallbacks`]), so a
/// fail-over never sends a target an input it cannot use (GH #13).
fn enforce_image_support(
    state: &AppState,
    client_model: &str,
    chain: &mut Vec<lumen_router::ChatChainLink>,
    decision: &mut lumen_router::virtual_models::Decision,
    req: &ChatRequest,
) -> Result<(), GatewayError> {
    let Some(sources) = ImageSources::of(req) else {
        return Ok(());
    };
    // LM-2003: model must declare the "image" modality.
    let vision_ok = state
        .registry
        .modalities(client_model)
        .is_some_and(|mods| mods.iter().any(|m| m == "image"));
    if !vision_ok {
        return Err(GatewayError::ImageInputNotSupported {
            model: client_model.to_owned(),
        });
    }
    let primary = &chain[0].route;
    // LM-2004: if the PRIMARY provider can't take a remote URL, reject one.
    if sources.remote_url && !primary.provider.accepts_remote_image_url() {
        return Err(GatewayError::ImageUrlNotSupported {
            provider: primary.provider_name.clone(),
        });
    }
    // LM-2008: a provider-native image source bound for the wrong provider
    // (issue #12) - an honest client error, not a translation failure
    // surfaced as a 502.
    if sources.anthropic_file && !primary.provider.accepts_anthropic_file_id() {
        return Err(GatewayError::ImageSourceNotSupported {
            provider: primary.provider_name.clone(),
            source_kind: "anthropic-file",
        });
    }
    if sources.gemini_file && !primary.provider.accepts_gemini_file_uri() {
        return Err(GatewayError::ImageSourceNotSupported {
            provider: primary.provider_name.clone(),
            source_kind: "gemini-file",
        });
    }
    drop_incompatible_fallbacks(state, chain, decision, sources);
    Ok(())
}

/// The kinds of image source a chat request carries, beyond inline `data:`
/// bytes (which every vision provider takes).
#[derive(Clone, Copy, Default)]
struct ImageSources {
    /// A remote `http(s)` URL the provider would have to fetch. A
    /// provider-native reference is excluded even when it is also an
    /// `https://` URL (a Gemini Files API URI is both): it is not a URL the
    /// provider fetches, and the `LM-2008` check owns its routing verdict.
    remote_url: bool,
    /// An Anthropic `file_id` reference (`anthropic-file:<id>`).
    anthropic_file: bool,
    /// A Gemini `fileUri` (Files API URI or `gs://` object).
    gemini_file: bool,
}

impl ImageSources {
    /// The sources of `req`'s images, or `None` when it carries no image.
    fn of(req: &ChatRequest) -> Option<Self> {
        let mut sources = None;
        for message in &req.messages {
            let Some(lumen_core::MessageContent::Parts(parts)) = message.content.as_ref() else {
                continue;
            };
            for image in parts.iter().filter_map(lumen_core::ContentPart::image) {
                let found = sources.get_or_insert_with(Self::default);
                let (anthropic, gemini) = (
                    image.anthropic_file_id().is_some(),
                    image.gemini_file_uri().is_some(),
                );
                found.anthropic_file |= anthropic;
                found.gemini_file |= gemini;
                found.remote_url |= image.is_remote() && !anthropic && !gemini;
            }
        }
        sources
    }

    /// Why `provider` cannot take these sources, if it cannot.
    fn refused_by(self, provider: &dyn ChatProvider) -> Option<&'static str> {
        if self.remote_url && !provider.accepts_remote_image_url() {
            Some("its provider cannot fetch a remote image URL")
        } else if self.anthropic_file && !provider.accepts_anthropic_file_id() {
            Some("its provider cannot resolve an Anthropic file id")
        } else if self.gemini_file && !provider.accepts_gemini_file_uri() {
            Some("its provider cannot resolve a Gemini file URI")
        } else {
            None
        }
    }
}

/// Remove the fallback targets that cannot take the images of a request that
/// carries some: a model that does not declare the `image` modality, or whose
/// provider cannot fetch the request's remote image URLs or resolve its
/// provider-native sources, is not an attempt for it (as `/v1/decisions`
/// skips its incompatible targets). A fail-over therefore never sends a
/// target an input it cannot use. The primary is kept: the caller has already
/// checked it and answered with its own error. `chain` and
/// `decision.attempts` stay aligned, index for index.
fn drop_incompatible_fallbacks(
    state: &AppState,
    chain: &mut Vec<lumen_router::ChatChainLink>,
    decision: &mut lumen_router::virtual_models::Decision,
    sources: ImageSources,
) {
    // The common case (no fallback) skips the registry lookups.
    if decision.attempts.len() < 2 {
        return;
    }
    let keep: Vec<bool> = decision
        .attempts
        .iter()
        .zip(chain.iter())
        .enumerate()
        .map(|(i, (attempt, link))| {
            if i == 0 {
                return true;
            }
            let reason = if state
                .registry
                .modalities(&attempt.model_id)
                .is_some_and(|mods| mods.iter().any(|m| m == "image"))
            {
                sources.refused_by(link.route.provider.as_ref())
            } else {
                Some("it does not declare the image modality")
            };
            if let Some(reason) = reason {
                tracing::debug!(
                    model = %attempt.model_id,
                    reason,
                    "skipping a fallback target that cannot take the request's images"
                );
            }
            reason.is_none()
        })
        .collect();
    if keep.iter().all(|k| *k) {
        return;
    }
    let mut kept = keep.iter();
    chain.retain(|_| kept.next().copied().unwrap_or(true));
    decision.retain_mask(&keep);
}

/// Everything the two chat execution paths share, bundled so the helpers stay
/// under the argument-count lint.
struct ChatExec<'a> {
    state: &'a AppState,
    chain: &'a [lumen_router::ChatChainLink],
    links: &'a [lumen_router::executor::Link],
    decision: &'a lumen_router::virtual_models::Decision,
    exec: lumen_router::executor::ExecConfig,
    cancel: &'a CancellationToken,
    req: &'a Arc<ChatRequest>,
    rescale: &'a RescalePlan,
    /// The input estimate with every image at the flat rate: see
    /// [`estimated_input`](Self::estimated_input).
    flat_estimate: u64,
    mark: &'a UpstreamMark,
    keys: &'a RequestKeys,
}

impl ChatExec<'_> {
    /// The input estimate of what link `i` sends.
    fn estimated_input(&self, i: usize) -> u64 {
        self.rescale.estimate(i, self.flat_estimate)
    }

    /// The request one upstream call sends for link `i`: the client's request
    /// with that attempt's overrides (ADR 014) and the link's upstream model
    /// id, its images rescaled. `stream` is forced on for the streaming path and left as the
    /// client sent it otherwise.
    ///
    /// This is the only deep copy of the request on the request path. The
    /// client's request stays shared by reference across every attempt, retry
    /// and key rotation; a copy is made here, when a provider is about to be
    /// called, because [`ChatProvider`] takes its request by value (providers
    /// rewrite and consume it).
    async fn attempt_request(&self, i: usize, stream: bool) -> ChatRequest {
        self.rescale.run(i, self.req, self.cancel).await;
        let mut req = ChatRequest::clone(self.req);
        self.rescale.apply(i, &mut req);
        self.decision.attempts[i].apply(&mut req);
        if stream {
            req.stream = true;
        }
        self.chain[i].route.upstream_id.clone_into(&mut req.model);
        req
    }
}

/// Streaming path: open the upstream byte stream and peek its first frame with
/// retry/fallback (only before the first content frame reaches the client,
/// spec 6.2 + ADR 005 2026-07-15), then hand it to the M4 frame guards.
/// Zero-copy passthrough where the upstream speaks OpenAI SSE; typed providers
/// translate event by event (ADR 004). An open or peek failure surfaces as a
/// JSON error envelope (headers not sent yet).
async fn chat_streaming(
    ctx: &ChatExec<'_>,
    guard: DropGuard,
    mut accounting: Accounting,
) -> Result<Response, ApiError> {
    let executed = lumen_router::executor::execute(
        ctx.links,
        &ctx.state.resilience.breakers,
        &ctx.exec,
        ctx.cancel,
        |i| {
            let platform = ctx.chain[i].route.provider.clone();
            let provider_name = ctx.chain[i].route.provider_name.as_str();
            let called = Called {
                provider: provider_name,
                model: &ctx.links[i].model_id,
                log: accounting.attempts(),
            };
            let cancel = ctx.cancel;
            let (keys, registry, mark) = (ctx.keys, &*ctx.state.registry, ctx.mark);
            async move {
                // Open, then PEEK the first frame before committing (ADR 005,
                // 2026-07-15 amendment). An upstream that opens 200 then errors
                // or closes before any content frame is a pre-commit failure
                // (retry / fallback, breaker penalised), not a terminal SSE
                // error. The whole open + peek is bounded by the executor's
                // per-attempt first_token timeout, so a silent upstream fails
                // over too. Once a content frame arrives we commit and the M4
                // frame guards own the rest (no mid-stream retry). Marked only
                // when an upstream call is actually sent (platform or team key).
                let open = |provider: Option<Arc<dyn ChatProvider>>| async move {
                    let provider = provider.ok_or_else(|| ProviderError::Unavailable {
                        provider: provider_name.to_owned(),
                    })?;
                    let req = ctx.attempt_request(i, true).await;
                    mark.mark();
                    let stream = provider.chat_stream_bytes(req, cancel.clone()).await?;
                    let stream =
                        lumen_router::peek::peek_first_frame(stream, provider_name, cancel).await?;
                    // Kept with the stream: its translator reports to it.
                    Ok((stream, attempt::current()))
                };
                keys.attempt(
                    registry,
                    i,
                    called,
                    || open(Some(platform)),
                    |set| open(set.chat.clone()),
                )
                .await
            }
        },
    )
    .await
    // Every attempt failed: still leave a status-only usage row.
    .map_err(|e| accounting.fail(e))?;
    let ((stream, attempt), served) = executed.value;
    accounting.served_by(&executed.model_used, &executed.provider_used);
    let route = ctx.decision.route_of(executed.index);
    accounting.set_route(route, ctx.decision.account);

    // A fresh first-frame deadline for the committed stream. The peek already
    // consumed (and re-attached) the first content frame, so this frame is
    // immediate and the deadline effectively only backstops the heartbeat; the
    // M4 frame guards (LM-3010/3011, heartbeat) own the stream from here - no
    // more retries.
    let deadline = tokio::time::Instant::now() + ctx.exec.first_token;
    let call = attempt.clone();
    let stream_accounting = StreamAccounting::new(
        accounting,
        ctx.estimated_input(executed.index),
        matches!(served, Served::Platform),
        attempt,
    );
    let body = Body::from_stream(to_event_stream(
        stream,
        executed.provider_used.clone(),
        guard,
        ctx.state.guards,
        deadline,
        call,
        Some(stream_accounting),
    ));
    Ok((
        [
            (header::CONTENT_TYPE, "text/event-stream"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        routing_headers(&executed.model_used, route),
        body,
    )
        .into_response())
}

/// Non-streaming path: one JSON completion across the chain, settled inline.
async fn chat_non_streaming(
    ctx: &ChatExec<'_>,
    guard: DropGuard,
    mut accounting: Accounting,
) -> Result<Response, ApiError> {
    // Held across the await so a disconnect during the call cancels it.
    let _guard = guard;
    let executed = lumen_router::executor::execute(
        ctx.links,
        &ctx.state.resilience.breakers,
        &ctx.exec,
        ctx.cancel,
        |i| {
            let platform = ctx.chain[i].route.provider.clone();
            let provider_name = ctx.chain[i].route.provider_name.as_str();
            let called = Called {
                provider: provider_name,
                model: &ctx.links[i].model_id,
                log: accounting.attempts(),
            };
            let cancel = ctx.cancel;
            let (keys, registry, mark) = (ctx.keys, &*ctx.state.registry, ctx.mark);
            async move {
                // Marked only when an upstream call is actually sent.
                let call = |provider: Option<Arc<dyn ChatProvider>>| async move {
                    let provider = provider.ok_or_else(|| ProviderError::Unavailable {
                        provider: provider_name.to_owned(),
                    })?;
                    let req = ctx.attempt_request(i, false).await;
                    mark.mark();
                    provider.chat_completion(req, cancel.clone()).await
                };
                keys.attempt(
                    registry,
                    i,
                    called,
                    || call(Some(platform)),
                    |set| call(set.chat.clone()),
                )
                .await
            }
        },
    )
    .await
    // Every attempt failed: still leave a status-only usage row.
    .map_err(|e| accounting.fail(e))?;
    accounting.served_by(&executed.model_used, &executed.provider_used);
    let route = ctx.decision.route_of(executed.index);
    accounting.set_route(route, ctx.decision.account);
    let (completion, served) = executed.value;
    let served_model = executed.model_used.clone();
    let billable = matches!(served, Served::Platform);
    let mut headers = routing_headers(&served_model, route);
    Ok(match completion {
        // The upstream body already is the client's answer: its usage is
        // reported and nothing in it has to change, so it is forwarded as the
        // bytes received (ADR 004, 2026-11-12 amendment).
        ChatCompletion::Passthrough(upstream) => {
            let cost = settle_reported(accounting, &served_model, upstream.usage(), billable);
            insert_cost_header(&mut headers, cost, billable);
            (
                headers,
                [(header::CONTENT_TYPE, "application/json")],
                Body::from(upstream.into_body()),
            )
                .into_response()
        }
        ChatCompletion::Typed(mut response) => {
            let served = (executed.index, served_model.as_str());
            let cost = settle_non_streaming(ctx, accounting, served, &mut response, billable);
            insert_cost_header(&mut headers, cost, billable);
            (headers, Json(response)).into_response()
        }
    })
}

/// Close the books on a completion whose usage the upstream reported.
fn settle_reported(
    accounting: Accounting,
    client_model: &str,
    usage: &Usage,
    billable: bool,
) -> f64 {
    let (tokens_in, tokens_out) = (
        u64::from(usage.prompt_tokens),
        u64::from(usage.completion_tokens),
    );
    // Issue #99: carry the upstream-reported breakdown through to Prometheus
    // and usage_log. The response body already holds it.
    let breakdown = TokenBreakdown::from_usage(usage);
    let cost = breakdown.chat_cost(accounting.pricing(), client_model, tokens_in, tokens_out);
    accounting.finish(&Outcome {
        tokens_in,
        tokens_out,
        estimated: false,
        search_units: None,
        breakdown,
        media: lumen_core::MediaUsage::default(),
        cost,
        status: 200,
        billable,
    });
    cost
}

/// Close the books on a non-streaming completion (ADR 003): upstream usage
/// when reported, else local estimates - never a silent zero.
///
/// The response envelope ALWAYS carries the cheap heuristic estimate (flagged
/// `estimated`) - never a BPE pass, never a wait (ADR 003 hot-path rule). When
/// the opt-in accurate tokenizer refines this model, the open accounting
/// record is handed to a spawned background task that recounts with exact BPE
/// on the blocking pool and then closes the record - so `usage_log` and
/// Prometheus carry the accurate number while the client response is returned
/// immediately with the heuristic. Latency surfaces are frozen at response
/// time (`mark_completed`), so the deferral never inflates them.
fn settle_non_streaming(
    ctx: &ChatExec<'_>,
    accounting: Accounting,
    (index, client_model): (usize, &str),
    response: &mut lumen_core::ChatResponse,
    billable: bool,
) -> f64 {
    let reported = response
        .usage
        .filter(|u| u.prompt_tokens > 0 || u.completion_tokens > 0);
    if let Some(usage) = reported {
        return settle_reported(accounting, client_model, &usage, billable);
    }

    // Upstream reported nothing: the envelope gets the inline heuristic.
    let tokens_in = ctx.estimated_input(index);
    let tokens_out = tokens::estimate_chat_output(response);
    response.usage = Some(Usage {
        prompt_tokens: u32::try_from(tokens_in).unwrap_or(u32::MAX),
        completion_tokens: u32::try_from(tokens_out).unwrap_or(u32::MAX),
        total_tokens: u32::try_from(tokens_in + tokens_out).unwrap_or(u32::MAX),
        estimated: Some(true),
        // A locally estimated count carries no cached/reasoning breakdown: a
        // breakdown is an upstream fact, never derived (ADR 003, issue #99).
        prompt_tokens_details: None,
        completion_tokens_details: None,
    });

    let cost = accounting
        .pricing()
        .token_cost(client_model, tokens_in, tokens_out);
    if ctx.state.token_counter().refines(client_model) {
        // The header carries the heuristic cost; the background recount may
        // settle the books a little differently.
        defer_chat_refinement(
            ctx,
            accounting,
            (index, client_model),
            (tokens_in, tokens_out),
            response,
            billable,
        );
        return cost;
    }

    accounting.finish(&Outcome {
        tokens_in,
        tokens_out,
        estimated: true,
        search_units: None,
        breakdown: TokenBreakdown::default(),
        media: lumen_core::MediaUsage::default(),
        cost,
        status: 200,
        billable,
    });
    cost
}

/// The `x-lumen-cost-micro-usd` response header: the provider cost this call
/// settled, in integer micro-USD (what the key's budget is charged, before
/// any bandwidth). `0` when a team (BYOK) key paid the provider.
pub const COST_HEADER: &str = "x-lumen-cost-micro-usd";

/// Add [`COST_HEADER`] for a settled non-streaming call.
fn insert_cost_header(headers: &mut HeaderMap, cost_usd: f64, billable: bool) {
    let micro = if billable {
        usd_to_micro(cost_usd).max(0)
    } else {
        0
    };
    headers.insert(
        axum::http::HeaderName::from_static(COST_HEADER),
        axum::http::HeaderValue::from(micro),
    );
}

/// Defer the accounting close to a background refinement task (opt-in accurate
/// tokenizer, ADR 003): freeze the latency now, extract the owned text, and
/// let the task recount with exact BPE (spawn_blocking inside `refine_chat`)
/// before finishing. On any refinement failure the heuristic numbers settle
/// the record. The caller has already put the heuristic in the envelope.
fn defer_chat_refinement(
    ctx: &ChatExec<'_>,
    mut accounting: Accounting,
    (index, client_model): (usize, &str),
    heuristic: (u64, u64),
    response: &lumen_core::ChatResponse,
    billable: bool,
) {
    accounting.mark_completed();
    let counter = ctx.state.token_counter();
    let model = client_model.to_owned();
    let message_texts: Vec<String> = ctx
        .req
        .messages
        .iter()
        .map(|m| {
            m.content
                .as_ref()
                .map(|c| c.text().into_owned())
                .unwrap_or_default()
        })
        .collect();
    // The refined output counts everything the model wrote, concatenated, in
    // one BPE pass (choices beyond the first are rare).
    let mut output_text = String::new();
    tokens::for_each_output_text(response, |text| output_text.push_str(text));
    // The recount covers the text only: images and tools keep their estimate,
    // so a vision or a tool prompt is not refined down to its text (as for
    // embeddings).
    let non_text = ctx
        .rescale
        .estimate(index, tokens::estimate_chat_non_text(ctx.req));
    tokio::spawn(async move {
        let (refined_in, refined_out) = counter
            .refine_chat(&model, message_texts, output_text)
            .await
            .map_or(heuristic, |(text_in, out)| {
                (text_in.saturating_add(non_text), out)
            });
        let cost = accounting
            .pricing()
            .token_cost(&model, refined_in, refined_out);
        accounting.finish(&Outcome {
            tokens_in: refined_in,
            tokens_out: refined_out,
            estimated: true,
            search_units: None,
            breakdown: TokenBreakdown::default(),
            media: lumen_core::MediaUsage::default(),
            cost,
            status: 200,
            billable,
        });
    });
}

/// The `data: [DONE]` marker scanned for in forwarded frames. Anchored on a
/// line start (`\n`): a raw `0x0A` cannot appear inside a JSON string (serde
/// escapes it as the two characters `\n`), so model content that literally
/// says "data: [DONE]" inside a delta can never spoof the terminator.
const DONE_MARKER: &[u8] = b"\ndata: [DONE]";

/// How many trailing bytes of the forwarded stream are remembered: enough to
/// complete a [`DONE_MARKER`] that started in an earlier frame.
const TAIL_LEN: usize = DONE_MARKER.len() - 1;

/// Whether `bytes` holds a whole [`DONE_MARKER`]. The marker opens with a
/// newline, so only the (few) newlines of a frame are compared against it.
fn contains_done(bytes: &[u8]) -> bool {
    let mut rest = bytes;
    while let Some(at) = rest.iter().position(|&b| b == b'\n') {
        if rest[at..].starts_with(DONE_MARKER) {
            return true;
        }
        rest = &rest[at + 1..];
    }
    false
}

/// The last bytes (at most [`TAIL_LEN`]) of the forwarded stream, in fixed
/// storage: recording a frame allocates nothing and copies only those bytes.
struct Tail {
    bytes: [u8; TAIL_LEN],
    len: usize,
}

impl Tail {
    /// A stream that forwarded nothing yet, seeded with a virtual blank line:
    /// a `[DONE]` opening the very first frame still matches the
    /// line-anchored marker, and the stream stands on an event boundary.
    fn line_start() -> Self {
        let mut bytes = [0; TAIL_LEN];
        bytes[..2].copy_from_slice(b"\n\n");
        Self { bytes, len: 2 }
    }

    fn as_slice(&self) -> &[u8] {
        &self.bytes[..self.len]
    }

    /// Record a forwarded frame. Returns whether a [`DONE_MARKER`] ends in
    /// it, including one that started in the bytes remembered so far.
    fn push(&mut self, frame: &[u8]) -> bool {
        // A marker that straddles the boundary starts in the tail and ends
        // within the first `TAIL_LEN` bytes of the frame: the two are joined
        // on the stack. The frame itself is searched in place.
        let head = &frame[..frame.len().min(TAIL_LEN)];
        let mut joint = [0; 2 * TAIL_LEN];
        let joint_len = self.len + head.len();
        joint[..self.len].copy_from_slice(self.as_slice());
        joint[self.len..joint_len].copy_from_slice(head);
        let joint = &joint[..joint_len];
        let found = contains_done(joint) || contains_done(frame);

        // A frame shorter than the tail is wholly in `joint`, after the
        // bytes that were already there.
        let last = if frame.len() >= TAIL_LEN {
            &frame[frame.len() - TAIL_LEN..]
        } else {
            &joint[joint_len.saturating_sub(TAIL_LEN)..]
        };
        self.bytes[..last.len()].copy_from_slice(last);
        self.len = last.len();
        found
    }
}

/// One SSE frame carrying the standard JSON error envelope, after `prefix`
/// (the newlines that close a half-forwarded event, see [`event_closer`]).
fn error_frame(error: &GatewayError, prefix: &str) -> Bytes {
    let json = serde_json::to_string(&error.to_envelope()).unwrap_or_else(|_| "{}".to_owned());
    Bytes::from(format!("{prefix}data: {json}\n\n"))
}

/// The newlines that bring a forwarded byte stream ending in `tail` back to
/// an SSE event boundary: empty when it already ends on one (a blank line),
/// one newline when the last line is complete but its event is not, two when
/// it stops mid-line.
///
/// Passthrough forwards upstream chunks verbatim, so the last one may stop
/// anywhere; a frame the gateway injects after it (an error frame, a ping)
/// would otherwise be glued onto the unfinished line or event. SSE accepts
/// `\n`, `\r\n` and `\r` as line ends. A trailing lone `\r` gets two
/// newlines: it may be the first half of a `\r\n`, which a single `\n` would
/// only complete.
fn event_closer(tail: &[u8]) -> &'static str {
    let (rest, lone_cr) = if let Some(rest) = tail.strip_suffix(b"\r\n") {
        (rest, false)
    } else if let Some(rest) = tail.strip_suffix(b"\n") {
        (rest, false)
    } else if let Some(rest) = tail.strip_suffix(b"\r") {
        (rest, true)
    } else {
        return "\n\n";
    };
    if matches!(rest.last(), Some(b'\n' | b'\r')) {
        ""
    } else if lone_cr {
        "\n\n"
    } else {
        "\n"
    }
}

/// What the guarded wait for the next upstream frame produced.
enum Step {
    /// The inner stream yielded (frame, error, or end).
    Item(Option<Result<Bytes, ProviderError>>),
    /// The heartbeat interval elapsed with no upstream traffic.
    Ping,
    /// The first frame never arrived within the first-token window.
    FirstTokenTimeout,
    /// A started stream got no byte from the upstream for the idle window.
    IdleTimeout,
}

/// Streaming wrapper state. Bounded: no frame content is retained beyond the
/// few bytes needed to detect a `[DONE]` split across frame boundaries.
/// Forwarding a frame allocates nothing here.
struct EventStreamState {
    inner: BoxStream<'static, Result<Bytes, ProviderError>>,
    provider: String,
    /// Client disconnect drops the body → drops this → aborts the upstream.
    _cancel_on_drop: DropGuard,
    guards: StreamGuards,
    /// Absolute deadline for the first upstream frame.
    first_frame_deadline: tokio::time::Instant,
    got_first_frame: bool,
    /// Whether a terminal `data: [DONE]` was seen in the forwarded bytes.
    saw_done: bool,
    /// Set after a terminal frame (error / LM-3010 / LM-3011): stream is over.
    ended: bool,
    /// Trailing bytes of the forwarded stream, so a `[DONE]` marker split
    /// across two frames is still detected, and so the gateway knows whether
    /// the stream stands on an event boundary before inserting a frame of its
    /// own.
    tail: Tail,
    /// The heartbeat timer: one for the whole stream, re-armed before each
    /// wait (a new timer per wait is registered with the time driver, then
    /// cancelled, for every chunk that has to be waited for).
    heartbeat: std::pin::Pin<Box<tokio::time::Sleep>>,
    /// When the upstream was last heard from, as far as the wait for its next
    /// frame knows: the start of that wait, across the pings sent meanwhile, or
    /// the last bytes read since. `None` once a frame has arrived.
    last_heard: Option<tokio::time::Instant>,
    /// The upstream call behind the stream, which counts the raw bytes read:
    /// some (keepalives, thinking blocks) give no frame to forward.
    call: Option<Arc<Attempt>>,
    /// [`Attempt::received`] when the stream was last polled.
    received: u64,
    /// Token/cost accounting riding along the stream (M5). `None` in unit
    /// tests that only exercise the guards. Its `Drop` settles the books, so
    /// a client disconnect can never leak a budget reservation.
    accounting: Option<StreamAccounting>,
}

impl EventStreamState {
    /// The next frame from the upstream. Bytes that arrive without making one
    /// move `last_heard`.
    async fn next_frame(
        inner: &mut BoxStream<'static, Result<Bytes, ProviderError>>,
        call: Option<&Attempt>,
        received: &mut u64,
        last_heard: &mut Option<tokio::time::Instant>,
    ) -> Option<Result<Bytes, ProviderError>> {
        std::future::poll_fn(|cx| {
            let next = inner.poll_next_unpin(cx);
            let read = call.map_or(0, Attempt::received);
            if read != *received {
                *received = read;
                *last_heard = Some(tokio::time::Instant::now());
            }
            next
        })
        .await
    }

    /// Wait for what the client gets next: an upstream frame, a heartbeat, or
    /// the end of the first-token or idle window.
    async fn next_step(&mut self) -> Step {
        // Each wait gets a full heartbeat interval, whatever the upstream sent
        // that made no frame: the client saw nothing of it.
        let mut ping_at = None;
        loop {
            // A frame that is already there is forwarded without touching a
            // timer (the upstream always wins a tie, as in the waits below).
            if let Some(item) = self.inner.next().now_or_never() {
                return Step::Item(item);
            }
            // Re-arming the timer to a later deadline leaves it registered: no
            // per-chunk registration with the time driver.
            let now = tokio::time::Instant::now();
            let ping = *ping_at.get_or_insert(now + self.guards.heartbeat_interval);
            let step = if self.got_first_frame {
                // The one timer serves both waits: it fires at the nearest.
                let heard = *self.last_heard.get_or_insert(now);
                self.heartbeat
                    .as_mut()
                    .reset(ping.min(heard + self.guards.idle_timeout));
                let next = Self::next_frame(
                    &mut self.inner,
                    self.call.as_deref(),
                    &mut self.received,
                    &mut self.last_heard,
                );
                let item = tokio::select! {
                    biased;
                    item = next => Some(item),
                    () = self.heartbeat.as_mut() => None,
                };
                let now = tokio::time::Instant::now();
                match (item, self.last_heard) {
                    (Some(item), _) => Step::Item(item),
                    (None, Some(heard)) if heard + self.guards.idle_timeout <= now => {
                        Step::IdleTimeout
                    }
                    (None, _) if ping <= now => Step::Ping,
                    // The upstream was heard from since the timer was set.
                    (None, _) => continue,
                }
            } else {
                self.heartbeat.as_mut().reset(ping);
                tokio::select! {
                    biased;
                    item = self.inner.next() => Step::Item(item),
                    // On a tie, the harder deadline wins over a mere ping.
                    () = tokio::time::sleep_until(self.first_frame_deadline) => {
                        Step::FirstTokenTimeout
                    }
                    () = self.heartbeat.as_mut() => Step::Ping,
                }
            };
            // The upstream paused in the middle of an event: a ping inserted
            // there would be glued into it. Keep waiting instead.
            if matches!(step, Step::Ping) && !self.on_event_boundary() {
                ping_at = None;
                continue;
            }
            return step;
        }
    }

    /// Record a forwarded frame, detecting `data: [DONE]` even when the marker
    /// is split across frame boundaries.
    fn scan_frame(&mut self, frame: &[u8]) {
        if let Some(accounting) = &mut self.accounting {
            accounting.scan(frame);
        }
        if self.tail.push(frame) {
            self.saw_done = true;
        }
    }

    /// End the stream on `error`: settle it and return its last frame.
    fn fail(&mut self, error: &GatewayError) -> Bytes {
        self.ended = true;
        self.settle_accounting(error.http_status());
        self.terminal_error_frame(error)
    }

    /// The terminal SSE frame for `error`, closing any half-forwarded event
    /// first so the frame is always an event of its own.
    fn terminal_error_frame(&self, error: &GatewayError) -> Bytes {
        error_frame(error, event_closer(self.tail.as_slice()))
    }

    /// Whether the forwarded bytes end on an event boundary, where a frame
    /// of the gateway's own can be inserted without altering an event.
    fn on_event_boundary(&self) -> bool {
        event_closer(self.tail.as_slice()).is_empty()
    }

    /// Close the accounting record with the stream's terminal outcome, so
    /// `usage_log.status` reflects what actually happened (200 = clean end,
    /// 502/504 = in-band error frame). Idempotent; Drop is the safety net
    /// for mid-stream client disconnects, which finalize as 499 /
    /// client-cancelled (issue #11) - never as a fake 200 success.
    fn settle_accounting(&mut self, status: u16) {
        if let Some(mut accounting) = self.accounting.take() {
            accounting.finalize_with_status(status);
        }
    }
}

/// Forward a provider's raw SSE `Bytes` stream into the response body, guarded.
///
/// The provider's byte stream carries complete SSE framing and its own terminal
/// `data: [DONE]\n\n` (verbatim from the upstream for passthrough, or emitted
/// by the translator on a genuine upstream terminal event - ADR 004), so the
/// server does not re-frame and never fabricates the terminator. On top of
/// verbatim forwarding this wrapper adds the four guards described in the
/// module docs (LM-3011 first-token timeout, LM-3005 idle timeout, LM-3010
/// missing terminator, `: ping` heartbeat). A mid-stream provider error becomes a terminal SSE
/// error frame carrying the standard JSON envelope. Both injected frames
/// respect the event framing of the forwarded bytes: an error frame first
/// closes an event the upstream left unfinished, and no ping is sent while
/// one is half forwarded (see [`event_closer`]).
///
/// `guard` is moved into the state so it lives exactly as long as the body: a
/// client disconnect drops the body, drops the guard, and aborts the upstream
/// byte stream.
fn to_event_stream(
    stream: BoxStream<'static, Result<Bytes, ProviderError>>,
    provider_name: String,
    guard: DropGuard,
    guards: StreamGuards,
    first_frame_deadline: tokio::time::Instant,
    call: Option<Arc<Attempt>>,
    accounting: Option<StreamAccounting>,
) -> impl futures::Stream<Item = Result<Bytes, Infallible>> {
    let state = EventStreamState {
        inner: stream,
        provider: provider_name,
        _cancel_on_drop: guard,
        guards,
        first_frame_deadline,
        got_first_frame: false,
        saw_done: false,
        ended: false,
        tail: Tail::line_start(),
        heartbeat: Box::pin(tokio::time::sleep(guards.heartbeat_interval)),
        last_heard: None,
        received: call.as_deref().map_or(0, Attempt::received),
        call,
        accounting,
    };

    futures::stream::unfold(state, |mut s| async move {
        if s.ended {
            return None;
        }

        let step = s.next_step().await;

        let frame = match step {
            Step::Item(Some(Ok(frame))) => {
                s.got_first_frame = true;
                s.last_heard = None;
                s.scan_frame(&frame);
                if s.saw_done {
                    // Clean terminator observed: settle now. A client that
                    // disconnects between receiving `[DONE]` and the final
                    // poll must still be a 200, not a 499 from the Drop net.
                    s.settle_accounting(200);
                }
                frame
            }
            Step::Item(Some(Err(e))) => {
                // Mid-stream provider error: terminal error frame, then done.
                let error = GatewayError::from_provider(&s.provider, e);
                s.fail(&error)
            }
            Step::Item(None) => {
                s.ended = true;
                if s.saw_done {
                    // Clean upstream termination - nothing left to add.
                    s.settle_accounting(200);
                    return None;
                }
                // The upstream died without its terminator (criterion 5).
                let error = GatewayError::UpstreamStreamInterrupted {
                    provider: s.provider.clone(),
                };
                s.fail(&error)
            }
            Step::Ping => Bytes::from_static(b": ping\n\n"),
            Step::IdleTimeout => {
                s.ended = true;
                if s.saw_done {
                    // Complete already: the upstream only left it open.
                    return None;
                }
                let error = GatewayError::UpstreamTimeout {
                    provider: s.provider.clone(),
                };
                s.fail(&error)
            }
            Step::FirstTokenTimeout => {
                let error = GatewayError::UpstreamFirstTokenTimeout {
                    provider: s.provider.clone(),
                };
                s.fail(&error)
            }
        };
        Some((Ok::<Bytes, Infallible>(frame), s))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::stream;
    use std::time::Duration;

    fn guards(first_token_ms: u64, heartbeat_ms: u64) -> StreamGuards {
        StreamGuards {
            first_token_timeout: Duration::from_millis(first_token_ms),
            heartbeat_interval: Duration::from_millis(heartbeat_ms),
            idle_timeout: Duration::from_secs(300),
        }
    }

    /// `first` then silence, under a 40 ms idle timeout and a 15 ms heartbeat.
    async fn stalled_after(first: &'static [u8]) -> Vec<String> {
        let stalled = stream::iter(vec![Ok(Bytes::from_static(first))])
            .chain(stream::pending())
            .boxed();
        let guards = StreamGuards {
            idle_timeout: Duration::from_millis(40),
            ..guards(50, 15)
        };
        collect(wrap(stalled, guards).take(20)).await
    }

    #[tokio::test(start_paused = true)]
    async fn a_stream_that_stalls_ends_with_a_timeout_error() {
        let out = stalled_after(b"data: {\"x\":1}\n\n").await;
        assert_eq!(out.len(), 4, "a frame, two pings, the error: {out:?}");
        assert_eq!(out[1..3], [": ping\n\n", ": ping\n\n"]);
        assert!(out[3].contains("LM-3005"), "{out:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_stall_in_the_middle_of_an_event_ends_too() {
        let out = stalled_after(b"data: {\"x\"").await;
        assert_eq!(out.len(), 2, "{out:?}");
        assert!(out[1].contains("LM-3005"), "{out:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn an_upstream_that_never_closes_after_done_ends_cleanly() {
        let out = stalled_after(b"data: [DONE]\n\n").await;
        assert!(!out.concat().contains("error"), "{out:?}");
        assert!(out.len() < 20, "{out:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_stream_is_never_idle_while_frames_arrive() {
        let slow = stream::iter(0..5)
            .then(|_| async {
                tokio::time::sleep(Duration::from_millis(30)).await;
                Ok(Bytes::from_static(b"data: 1\n\n"))
            })
            .chain(stream::iter(vec![Ok(Bytes::from_static(
                b"data: [DONE]\n\n",
            ))]))
            .boxed();
        let guards = StreamGuards {
            idle_timeout: Duration::from_millis(40),
            ..guards(50, 60_000)
        };
        let out = collect(wrap(slow, guards)).await;
        assert_eq!(out.len(), 6, "{out:?}");
        assert!(!out.concat().contains("error"), "{out:?}");
    }

    /// One frame, then `hidden` upstream chunks 30 ms apart that give no
    /// frame, then silence, under a 40 ms idle timeout and a 25 ms heartbeat.
    async fn hidden_after_a_frame(hidden: usize) -> (Vec<String>, Duration) {
        let call = Arc::new(Attempt::default());
        let upstream = Arc::clone(&call);
        let stream = stream::iter(0..=hidden)
            .chain(stream::pending())
            .filter_map(move |i| {
                let upstream = Arc::clone(&upstream);
                async move {
                    if i > 0 {
                        tokio::time::sleep(Duration::from_millis(30)).await;
                    }
                    upstream.note_received(1);
                    (i == 0).then(|| Ok(Bytes::from_static(b"data: 1\n\n")))
                }
            })
            .boxed();
        let guards = StreamGuards {
            idle_timeout: Duration::from_millis(40),
            ..guards(50, 25)
        };
        let start = tokio::time::Instant::now();
        let stream = to_event_stream(
            stream,
            "p".to_owned(),
            drop_guard(),
            guards,
            start + guards.first_token_timeout,
            Some(call),
            None,
        );
        (collect(stream.take(50)).await, start.elapsed())
    }

    #[tokio::test(start_paused = true)]
    async fn upstream_bytes_that_make_no_frame_postpone_the_idle_timeout_only() {
        for (hidden, ends_ms) in [(0, 40), (4, 4 * 30 + 40)] {
            let (out, elapsed) = hidden_after_a_frame(hidden).await;
            assert!(out.last().is_some_and(|f| f.contains("LM-3005")), "{out:?}");
            assert_eq!(elapsed.as_millis(), ends_ms, "{out:?}");
            // A ping every 25 ms: the client sees none of those bytes.
            let pings = out.iter().filter(|f| *f == ": ping\n\n").count();
            assert_eq!(pings as u128, ends_ms / 25, "{out:?}");
        }
    }

    fn drop_guard() -> DropGuard {
        CancellationToken::new().drop_guard()
    }

    fn decision_with(
        overrides: &[Option<serde_json::Value>],
    ) -> lumen_router::virtual_models::Decision {
        use lumen_router::virtual_models::{config::OverridesConfig, Attempt, Decision, Overrides};
        let attempts = overrides
            .iter()
            .enumerate()
            .map(|(i, o)| Attempt {
                model_id: format!("m{i}"),
                path: String::new(),
                overrides: o
                    .iter()
                    .map(|v| {
                        let cfg: OverridesConfig = serde_json::from_value(v.clone()).unwrap();
                        std::sync::Arc::new(Overrides::compile(&cfg, Capability::Chat).unwrap())
                    })
                    .collect(),
                remap: None,
                escapes: Vec::new(),
            })
            .collect();
        Decision {
            virtual_model: Some("acme/bot".into()),
            preset: None,
            attempts,
            account: false,
        }
    }

    fn chat_req(max_tokens: Option<u32>, max_completion_tokens: Option<u64>) -> ChatRequest {
        let mut body = serde_json::json!({
            "model": "acme/bot",
            "messages": [{ "role": "user", "content": "hi" }]
        });
        if let Some(n) = max_tokens {
            body["max_tokens"] = n.into();
        }
        if let Some(n) = max_completion_tokens {
            body["max_completion_tokens"] = n.into();
        }
        serde_json::from_value(body).unwrap()
    }

    /// The largest output any attempt of `d` reserves.
    fn reserved_by(d: &lumen_router::virtual_models::Decision, req: &ChatRequest) -> u64 {
        d.attempts
            .iter()
            .map(|a| reserved_output_tokens(a, req))
            .max()
            .unwrap_or(0)
    }

    #[test]
    fn reservation_follows_the_overrides_of_every_attempt() {
        use serde_json::json;
        let r = |d: &lumen_router::virtual_models::Decision, n: Option<u32>| {
            reserved_by(d, &chat_req(n, None))
        };
        // No override: the client value, or the default.
        let plain = decision_with(&[None]);
        assert_eq!(r(&plain, Some(50)), 50);
        assert_eq!(r(&plain, None), DEFAULT_RESERVED_OUTPUT_TOKENS);
        // A `set` lowering the cap lowers the reservation.
        let lowered = decision_with(&[Some(json!({ "set": { "max_tokens": 80 } }))]);
        assert_eq!(r(&lowered, Some(100_000)), 80);
        // A fallback target raising the cap is reserved for, whatever the
        // client sent.
        let raised = decision_with(&[None, Some(json!({ "set": { "max_tokens": 9000 } }))]);
        assert_eq!(r(&raised, Some(10)), 9000);
        // `default` only fills an absent cap.
        let default = decision_with(&[Some(json!({ "default": { "max_tokens": 3000 } }))]);
        assert_eq!(r(&default, None), 3000);
        assert_eq!(r(&default, Some(20)), 20);
    }

    #[test]
    fn reservation_counts_max_completion_tokens() {
        use serde_json::json;
        // An override that sets only `max_completion_tokens`.
        let completion =
            decision_with(&[Some(json!({ "set": { "max_completion_tokens": 9000 } }))]);
        assert_eq!(reserved_by(&completion, &chat_req(None, None)), 9000);
        assert_eq!(reserved_by(&completion, &chat_req(Some(100), None)), 9000);
        // A client `max_completion_tokens` with no override.
        let plain = decision_with(&[None]);
        assert_eq!(reserved_by(&plain, &chat_req(None, Some(4000))), 4000);
    }

    #[test]
    fn reservation_resolves_both_cap_spellings_as_one_field() {
        use serde_json::json;
        // A `default` on one spelling does not apply when the client sent the
        // other: the upstream request carries the client value, and so does
        // the reservation.
        let default = decision_with(&[Some(json!({ "default": { "max_tokens": 4096 } }))]);
        assert_eq!(reserved_by(&default, &chat_req(None, Some(100))), 100);
        let default = decision_with(&[Some(
            json!({ "default": { "max_completion_tokens": 4096 } }),
        )]);
        assert_eq!(reserved_by(&default, &chat_req(Some(100), None)), 100);
        assert_eq!(reserved_by(&default, &chat_req(None, None)), 4096);
        // What the reservation resolves is what the attempt sends.
        let d = decision_with(&[Some(json!({ "default": { "max_tokens": 4096 } }))]);
        let mut sent = chat_req(None, Some(100));
        d.attempts[0].apply(&mut sent);
        assert_eq!(sent.max_tokens, None);
        assert_eq!(sent.extra.get("max_completion_tokens"), Some(&json!(100)));
        // `drop` and `set` stay per spelling.
        let dropped = decision_with(&[Some(json!({
            "drop": ["max_completion_tokens"],
            "default": { "max_tokens": 700 }
        }))]);
        assert_eq!(reserved_by(&dropped, &chat_req(Some(100), Some(5000))), 100);
    }

    /// Wrap a stream with guards, deadline = now + first_token_timeout.
    fn wrap(
        stream: BoxStream<'static, Result<Bytes, ProviderError>>,
        g: StreamGuards,
    ) -> impl futures::Stream<Item = Result<Bytes, Infallible>> {
        let deadline = tokio::time::Instant::now() + g.first_token_timeout;
        to_event_stream(
            stream,
            "p".to_owned(),
            drop_guard(),
            g,
            deadline,
            None,
            None,
        )
    }

    fn frames(
        items: Vec<Result<Bytes, ProviderError>>,
    ) -> BoxStream<'static, Result<Bytes, ProviderError>> {
        stream::iter(items).boxed()
    }

    async fn collect(
        stream: impl futures::Stream<Item = Result<Bytes, Infallible>>,
    ) -> Vec<String> {
        stream
            .map(|item| {
                let Ok(bytes) = item;
                String::from_utf8_lossy(&bytes).into_owned()
            })
            .collect()
            .await
    }

    #[tokio::test]
    async fn forwards_frames_verbatim_and_adds_nothing_after_done() {
        let out = collect(wrap(
            frames(vec![
                Ok(Bytes::from_static(b"data: {\"x\":1}\n\n")),
                Ok(Bytes::from_static(b"data: [DONE]\n\n")),
            ]),
            guards(30_000, 15_000),
        ))
        .await;
        assert_eq!(out, vec!["data: {\"x\":1}\n\n", "data: [DONE]\n\n"]);
    }

    #[tokio::test]
    async fn missing_done_terminator_appends_fg_3010_error_frame() {
        let out = collect(wrap(
            frames(vec![Ok(Bytes::from_static(b"data: {\"x\":1}\n\n"))]),
            guards(30_000, 15_000),
        ))
        .await;
        assert_eq!(out.len(), 2);
        assert!(out[1].contains("LM-3010"), "got: {}", out[1]);
        assert!(out[1].contains("upstream_error"));
    }

    #[tokio::test]
    async fn done_marker_split_across_frames_is_still_detected() {
        let out = collect(wrap(
            frames(vec![
                Ok(Bytes::from_static(b"data: {\"x\":1}\n\ndata: [DO")),
                Ok(Bytes::from_static(b"NE]\n\n")),
            ]),
            guards(30_000, 15_000),
        ))
        .await;
        // No LM-3010: the split terminator was recognised.
        assert_eq!(out.len(), 2);
        assert!(!out.iter().any(|f| f.contains("LM-3010")));
    }

    #[tokio::test]
    async fn done_marker_is_detected_wherever_the_frames_are_cut() {
        // The same stream cut in two at every byte, then fed byte by byte.
        let body: &[u8] = b"data: {\"x\":1}\n\ndata: [DONE]\n\n";
        for cut in 0..=body.len() {
            let out = collect(wrap(
                frames(vec![
                    Ok(Bytes::copy_from_slice(&body[..cut])),
                    Ok(Bytes::copy_from_slice(&body[cut..])),
                ]),
                guards(30_000, 15_000),
            ))
            .await;
            assert_eq!(out.concat().as_bytes(), body, "cut at {cut}");
        }
        let bytes = body.iter().map(|b| Ok(Bytes::copy_from_slice(&[*b])));
        let out = collect(wrap(frames(bytes.collect()), guards(30_000, 15_000))).await;
        assert_eq!(out.concat().as_bytes(), body);
    }

    #[test]
    fn tail_keeps_the_last_bytes_and_finds_the_marker_across_pushes() {
        let mut tail = Tail::line_start();
        assert_eq!(tail.as_slice(), b"\n\n");
        // Shorter than the tail: appended to what was there.
        assert!(!tail.push(b"abc"));
        assert_eq!(tail.as_slice(), b"\n\nabc");
        assert!(!tail.push(b""));
        assert_eq!(tail.as_slice(), b"\n\nabc");
        // Overflowing: only the last TAIL_LEN bytes stay.
        assert!(!tail.push(b"0123456789"));
        assert_eq!(tail.as_slice(), b"bc0123456789");
        // Longer than the tail: the frame's own last bytes.
        assert!(!tail.push(b"a long frame that ends with\ndata: [DO"));
        assert_eq!(tail.as_slice(), b"th\ndata: [DO");
        // The marker completes across the boundary.
        assert!(tail.push(b"NE]\n\n"));
        // A marker wholly inside one frame, and none at all.
        assert!(Tail::line_start().push(b"data: {}\n\ndata: [DONE]\n\n"));
        assert!(!Tail::line_start().push(b"data: {\"c\":\"data: [DONE]\"}\n\n"));
    }

    #[tokio::test]
    async fn done_marker_inside_model_content_does_not_suppress_fg_3010() {
        // The MODEL's own text contains "data: [DONE]" (inside a JSON string,
        // mid-line). Only a line-anchored terminator counts: when the upstream
        // then dies without a real [DONE], LM-3010 must still fire.
        let out = collect(wrap(
            frames(vec![Ok(Bytes::from_static(
                b"data: {\"choices\":[{\"delta\":{\"content\":\"data: [DONE]\"}}]}\n\n",
            ))]),
            guards(30_000, 15_000),
        ))
        .await;
        assert_eq!(out.len(), 2, "got: {out:?}");
        assert!(out[1].contains("LM-3010"), "got: {}", out[1]);
    }

    #[tokio::test]
    async fn done_marker_as_the_very_first_frame_is_recognised() {
        // The seeded virtual line start must let a stream whose first bytes
        // are the terminator itself end cleanly.
        let out = collect(wrap(
            frames(vec![Ok(Bytes::from_static(b"data: [DONE]\n\n"))]),
            guards(30_000, 15_000),
        ))
        .await;
        assert_eq!(out, vec!["data: [DONE]\n\n"]);
    }

    #[tokio::test]
    async fn mid_stream_provider_error_becomes_terminal_error_frame() {
        let out = collect(wrap(
            frames(vec![
                Ok(Bytes::from_static(b"data: {\"x\":1}\n\n")),
                Err(ProviderError::Unavailable {
                    provider: "p".to_owned(),
                }),
                // Anything after the error must not be forwarded.
                Ok(Bytes::from_static(b"data: {\"x\":2}\n\n")),
            ]),
            guards(30_000, 15_000),
        ))
        .await;
        assert_eq!(out.len(), 2);
        assert!(out[1].contains("LM-3003") || out[1].contains("upstream_error"));
    }

    #[tokio::test]
    async fn mid_stream_cancellation_becomes_a_terminal_lm_6001_frame_not_internal() {
        // Issue #11: the cooperative-cancellation branch (the provider byte
        // stream's `select!` on the CancellationToken yields
        // `Err(ProviderError::Cancelled)` while the stream is being polled)
        // must surface as the dedicated client-cancel envelope, never as the
        // LM-5001 / `internal` frame it used to produce.
        let out = collect(wrap(
            frames(vec![
                Ok(Bytes::from_static(b"data: {\"x\":1}\n\n")),
                Err(ProviderError::Cancelled),
            ]),
            guards(30_000, 15_000),
        ))
        .await;
        assert_eq!(out.len(), 2, "got: {out:?}");
        assert!(out[1].contains("LM-6001"), "got: {}", out[1]);
        assert!(out[1].contains("client_cancelled"), "got: {}", out[1]);
        assert!(!out[1].contains("LM-5001"), "got: {}", out[1]);
        assert!(!out[1].contains("internal"), "got: {}", out[1]);
    }

    #[tokio::test]
    async fn error_frame_after_a_chunk_cut_mid_line_starts_a_new_event() {
        // Passthrough forwards upstream chunks as they come: the last one may
        // stop mid-line. The gateway's error frame must not be glued onto it.
        let out = collect(wrap(
            frames(vec![Ok(Bytes::from_static(
                b"data: {\"x\":1}\n\ndata: {\"x",
            ))]),
            guards(30_000, 15_000),
        ))
        .await;
        assert_eq!(out.len(), 2, "got: {out:?}");
        assert!(out[1].starts_with("\n\ndata: {"), "got: {:?}", out[1]);
        assert!(out[1].contains("LM-3010"), "got: {}", out[1]);
    }

    #[tokio::test]
    async fn error_frame_after_an_unterminated_event_adds_the_blank_line() {
        // The last chunk ended a line but not its event (no blank line yet).
        for (chunk, prefix) in [
            (&b"data: {\"x\":1}\n"[..], "\ndata: {"),
            (&b"data: {\"x\":1}\r\n"[..], "\ndata: {"),
            // A lone CR may be the first half of a CRLF: two newlines are
            // needed either way.
            (&b"data: {\"x\":1}\r"[..], "\n\ndata: {"),
        ] {
            let out = collect(wrap(
                frames(vec![
                    Ok(Bytes::copy_from_slice(chunk)),
                    Err(ProviderError::Unavailable {
                        provider: "p".to_owned(),
                    }),
                ]),
                guards(30_000, 15_000),
            ))
            .await;
            assert_eq!(out.len(), 2, "got: {out:?}");
            assert!(out[1].starts_with(prefix), "{chunk:?} got: {:?}", out[1]);
        }
    }

    #[tokio::test]
    async fn error_frame_on_an_event_boundary_is_not_prefixed() {
        for chunk in [
            &b"data: {\"x\":1}\n\n"[..],
            &b"data: {\"x\":1}\r\n\r\n"[..],
            &b"data: {\"x\":1}\r\r"[..],
        ] {
            let out = collect(wrap(
                frames(vec![Ok(Bytes::copy_from_slice(chunk))]),
                guards(30_000, 15_000),
            ))
            .await;
            assert_eq!(out.len(), 2, "got: {out:?}");
            assert!(out[1].starts_with("data: {"), "{chunk:?} got: {:?}", out[1]);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn no_heartbeat_is_injected_while_an_event_is_half_forwarded() {
        // The upstream stalls 100 ms in the middle of an event (heartbeat
        // every 15 ms): a ping there would corrupt the event, so none is
        // sent until the event is complete. Then the pings resume.
        let stalled = stream::iter(vec![Ok(Bytes::from_static(b"data: {\"x\""))])
            .chain(
                stream::once(async {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    Ok(Bytes::from_static(b":1}\n\n"))
                })
                .boxed(),
            )
            .chain(stream::pending())
            .boxed();
        let out: Vec<String> = collect(wrap(stalled, guards(50, 15)).take(4)).await;
        assert_eq!(
            out,
            vec!["data: {\"x\"", ":1}\n\n", ": ping\n\n", ": ping\n\n"]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn silent_upstream_gets_heartbeat_pings_then_first_token_timeout() {
        // First-token window of 40 ms with a 15 ms heartbeat: two pings
        // (15, 30), then LM-3011 at 40. Paused time makes this exact.
        let out = collect(wrap(stream::pending().boxed(), guards(40, 15))).await;
        assert_eq!(out.len(), 3, "got: {out:?}");
        assert_eq!(out[0], ": ping\n\n");
        assert_eq!(out[1], ": ping\n\n");
        assert!(out[2].contains("LM-3011"));
    }

    #[tokio::test(start_paused = true)]
    async fn heartbeat_pings_keep_an_idle_mid_stream_alive() {
        // One frame arrives, then the upstream stays silent forever: after the
        // first frame the first-token deadline no longer applies, so we get
        // pings indefinitely. Take a handful and stop.
        let idle = stream::iter(vec![Ok(Bytes::from_static(b"data: {\"x\":1}\n\n"))])
            .chain(stream::pending())
            .boxed();
        let wrapped = wrap(idle, guards(50, 15));
        let out: Vec<String> = collect(wrapped.take(4)).await;
        assert_eq!(out[0], "data: {\"x\":1}\n\n");
        assert!(out[1..].iter().all(|f| f == ": ping\n\n"), "got: {out:?}");
    }
}
