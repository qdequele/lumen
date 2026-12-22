//! `POST /v1/embeddings` - the first complete request path.
//!
//! Flow: validate → route (model → provider) → admit (budget/quota, memory
//! only) → embed (with automatic batching) → account (tokens, cost, usage
//! log) → OpenAI-format response. A per-request [`CancellationToken`] is
//! cancelled if the client disconnects (via the drop guard), aborting the
//! upstream call.

use axum::body::Body;
use axum::extract::rejection::JsonRejection;
use axum::extract::State;
use axum::http::{header, HeaderMap};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use lumen_core::{
    tokens, Capability, EmbedCompletion, EmbedRequest, EmbeddingProvider, GatewayError,
    ProviderError,
};
use lumen_providers::batch;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

use crate::accounting::{Accounting, Outcome, Target, TokenBreakdown, Units};
use crate::attempts::Called;
use crate::auth::AuthedKey;
use crate::bandwidth::UpstreamMark;
use crate::byok::{RequestKeys, Served};
use crate::error::{body_rejection, ApiError};
use crate::facts::Facts;
use crate::image_rescale::{self, RescalePlan};
use crate::reserve::{dearest, Estimate};
use crate::resilience::routing_headers;
use crate::state::AppState;

/// Longest `user` of an embeddings request.
const MAX_USER_BYTES: usize = 4096;

/// Validate a Cohere `input_type` override (issue #22) up front, regardless of
/// which provider ultimately serves the request, so an unknown value fails fast
/// with LM-1001 rather than surfacing as an opaque upstream 400 (or, for a
/// non-Cohere provider, being silently ignored while the caller believes it
/// took effect).
fn validate_input_type(req: &lumen_core::EmbedRequest) -> Result<(), GatewayError> {
    if let Some(value) = req.extra.get("input_type") {
        let is_allowed = value
            .as_str()
            .is_some_and(|s| lumen_providers::cohere::ALLOWED_INPUT_TYPES.contains(&s));
        if !is_allowed {
            return Err(GatewayError::InvalidRequest(format!(
                "invalid `input_type` {value}: expected one of {:?}",
                lumen_providers::cohere::ALLOWED_INPUT_TYPES
            )));
        }
    }
    Ok(())
}

/// M9 enforcement (fail fast): image input requires EVERY model in the
/// resolved attempts (primary + fallbacks) to declare the "image" modality,
/// otherwise a fallback hop could route image content to a text-only model.
/// Rejected before any upstream call with a clear LM-2003 naming the
/// offending model. Shares `ImageInputNotSupported` with chat vision (M8).
fn enforce_image_support(
    state: &AppState,
    decision: &lumen_router::virtual_models::Decision,
    req: &lumen_core::EmbedRequest,
) -> Result<(), GatewayError> {
    if !req.input.has_image() {
        return Ok(());
    }
    if let Some(bad) = decision.attempts.iter().map(|a| &a.model_id).find(|id| {
        !state
            .registry
            .modalities(id)
            .is_some_and(|mods| mods.iter().any(|m| m == "image"))
    }) {
        return Err(GatewayError::ImageInputNotSupported { model: bad.clone() });
    }
    Ok(())
}

/// Handle an embeddings request.
// One straight-line request pipeline; the upstream-mark extractor tipped it
// one line over the limit.
#[allow(clippy::too_many_lines)]
pub async fn embeddings(
    State(state): State<AppState>,
    headers: HeaderMap,
    key: Option<Extension<AuthedKey>>,
    Extension(mark): Extension<UpstreamMark>,
    payload: Result<Json<lumen_core::EmbedRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    // Malformed request body → LM-1001 in our standard envelope (not axum's
    // default plain-text rejection); a body over the limit → LM-1002.
    let Json(mut req) = payload.map_err(|e| body_rejection(&e, state.body_limit))?;

    let rescale = image_rescale::Choice::read(&state, &headers)?;

    if req.input.is_empty() {
        return Err(GatewayError::InvalidRequest("`input` must not be empty".to_owned()).into());
    }

    if req.input.len() > state.max_embedding_inputs {
        return Err(GatewayError::InvalidRequest(format!(
            "`input` holds {} entries; the limit is {}",
            req.input.len(),
            state.max_embedding_inputs
        ))
        .into());
    }

    // Copied into every sub-batch, so bounded like the inputs are.
    if req.user.as_ref().is_some_and(|u| u.len() > MAX_USER_BYTES) {
        return Err(GatewayError::InvalidRequest(format!(
            "`user` must be at most {MAX_USER_BYTES} bytes"
        ))
        .into());
    }

    validate_input_type(&req)?;
    // `input_type` is the only extra field a provider reads. The others are
    // never sent upstream, so they are dropped here instead of being copied
    // with every attempt and sub-batch.
    req.extra.retain(|field, _| field == "input_type");

    // A deprecated bare id (`gpt-4o`) resolves to its `provider/model` id.
    // An account key also resolves its account's own virtual models (ADR 022),
    // a project key its project's (ADR 029).
    let account = key.as_deref().and_then(|k| k.0.virtual_models_scope());
    let account = account.as_deref().map(String::as_str);
    let client_model = state.resilience.canonical_model_for(account, &req.model);
    // Facts are only built for a virtual model (ADR 014).
    let mut decision =
        state
            .resilience
            .decide_for(Capability::Embed, account, &client_model, |_| {
                Facts::embed(&headers, key.as_deref(), &req)
            })?;
    let chain = lumen_router::resolve_embedding_decision(&state.registry, &mut decision)?;
    let primary = decision.primary_model().to_owned();
    let mut links = lumen_router::decision_links(
        &decision,
        chain.iter().map(|l| l.route.provider_name.as_str()),
    );
    let exec = state.resilience.exec_config(&primary);
    // Each link is retried on its own provider's policy (ADR 021).
    state.resilience.apply_retry_overrides(&mut links);
    enforce_image_support(&state, &decision, &req)?;

    // Admission BEFORE the upstream call: the pre-call estimate is reserved
    // atomically against the key's budget and quotas (M5 §5.2). The provider
    // label is corrected to the one that actually serves (M6) after execution.
    // One consistent price snapshot for the whole request (a mid-request hot
    // reload can't shift prices between estimate and settlement).
    let keys = RequestKeys::new(&state.team_pools, key.as_deref()).for_chain(
        &state.registry,
        chain.iter().map(|l| l.route.provider_name.as_str()),
    );
    // Links served from a team pool get their own breaker (ADR 018).
    keys.scope_links(&state.registry, &mut links);
    let pricing = state.pricing();
    // Rescaling (ADR 031): what the headers of the inline images say. Remote
    // ones are not fetched yet: the most an image can count is reserved.
    let models = || decision.attempts.iter().map(|a| a.model_id.as_str());
    let plan = RescalePlan::new(&state, rescale.as_ref(), models(), &req);
    let flat_estimate = tokens::estimate_embed_input(&req);
    // The dearest target the platform's keys may serve (BYOK: `reserve`).
    let reserved = dearest(&keys, &state.registry, &links, |i, model| {
        let input = plan.reserve(i, flat_estimate);
        Estimate {
            tokens: input,
            cost: pricing.token_cost(model, input, 0),
        }
    });
    let mut accounting = Accounting::begin(
        &state,
        &headers,
        key.as_deref(),
        Target {
            capability: "embed",
            model: &client_model,
            provider: &chain[0].route.provider_name,
            account_model: decision.account,
        },
        reserved.tokens,
        reserved.cost,
        pricing.clone(),
    )?;

    accounting.expect(flat_estimate, Units::None);

    // Per-request cancellation. The guard fires on handler drop (client
    // disconnect), cancelling the token and aborting the in-flight upstream
    // call so the provider stops work.
    let cancel = CancellationToken::new();
    let _guard = cancel.clone().drop_guard();

    // M9: resolve any remote image URLs to inline `data:` URIs under the
    // guarded-fetch policy, BEFORE batching/translation, so providers only ever
    // see inline bytes. A no-op for text and for `data:` URIs; honors
    // cancellation. Runs after admission so a rejected key never triggers a
    // fetch.
    lumen_providers::image_fetch::resolve_image_parts(
        &mut req.input,
        &state.image_fetch(),
        &cancel,
    )
    .await
    .map_err(|error| accounting.fail(error))?;

    // Fetched images are inline by now, and rescaled like the others.
    let plan = RescalePlan::new(&state, rescale.as_ref(), models(), &req);
    let req = Arc::new(req);
    plan.run(0, &req, &cancel).await;
    plan.expect(&mut accounting, &links, flat_estimate, None);

    // Execute across the chain with retries, fallback, circuit breaking and the
    // per-model timeouts. The client's request is shared by reference across
    // attempts, retries and key rotations: the one copy an upstream call needs
    // (providers take their request by value) is made when a provider is about
    // to be called, carrying that attempt's overrides and upstream id.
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
            let attempt = &decision.attempts[i];
            let (keys, registry, mark, req, plan, cancel) =
                (&keys, &*state.registry, &mark, &req, &plan, &cancel);
            // A split request retries a failed sub-batch within this link's
            // retry policy: off when the policy allows no retry (ADR 005).
            let sub_batch_retry =
                batch::SubBatchRetry::capped_at(links[i].retry.unwrap_or(exec.retry).max_attempts);
            async move {
                // Marked only when an upstream call is actually sent.
                let call = |provider: Option<Arc<dyn EmbeddingProvider>>| async move {
                    let provider = provider.ok_or_else(|| ProviderError::Unavailable {
                        provider: provider_name.to_owned(),
                    })?;
                    plan.run(i, req, cancel).await;
                    mark.mark();
                    let mut attempt_req = EmbedRequest::clone(req);
                    plan.apply(i, &mut attempt_req);
                    attempt.apply(&mut attempt_req);
                    link.upstream_id.clone_into(&mut attempt_req.model);
                    embed_upstream(provider.as_ref(), attempt_req, cancel, sub_batch_retry).await
                };
                keys.attempt(
                    registry,
                    i,
                    called,
                    || call(Some(platform)),
                    |set| call(set.embed.clone()),
                )
                .await
            }
        })
        .await
        // Every attempt failed: still leave a status-only usage row.
        .map_err(|e| accounting.fail(e))?;

    let (completion, served) = executed.value;
    accounting.served_by(&executed.model_used, &executed.provider_used);
    let route = decision.route_of(executed.index);
    accounting.set_route(route, decision.account);
    let billable = matches!(served, Served::Platform);

    // What was sent, for the accounting: the rescaled images when there are.
    let sent = Sent {
        req: &req,
        media: plan.sent(executed.index, &*req).map_or_else(
            || lumen_core::measure_media(&req.input),
            lumen_core::measure_media_urls,
        ),
        non_text: plan.estimate(executed.index, tokens::estimate_embed_non_text(&req)),
    };

    let mut response = match completion {
        // The upstream body already is the client's answer: usage reported,
        // every vector in the requested encoding. It is forwarded as the
        // bytes received (ADR 004, 2026-11-12 amendment).
        EmbedCompletion::Passthrough(upstream) => {
            let tokens_in = u64::from(upstream.usage().prompt_tokens);
            finish_embed(
                &state,
                accounting,
                &pricing,
                &executed.model_used,
                sent,
                (tokens_in, false),
                billable,
            );
            return Ok((
                routing_headers(&executed.model_used, route),
                [(header::CONTENT_TYPE, "application/json")],
                Body::from(upstream.into_body()),
            )
                .into_response());
        }
        EmbedCompletion::Typed(response) => response,
    };

    // ADR 003: upstream usage when reported, else the local estimate - never
    // a silent zero (e.g. TEI reports nothing). The response envelope always
    // carries the inline heuristic (never a BPE pass, never a wait).
    let (tokens_in, estimated) = if response.usage.prompt_tokens > 0 {
        (u64::from(response.usage.prompt_tokens), false)
    } else {
        (plan.estimate(executed.index, flat_estimate), true)
    };
    if estimated {
        // Surface the estimate in the response too (flagged, per ADR 003).
        response.usage.prompt_tokens = u32::try_from(tokens_in).unwrap_or(u32::MAX);
        response.usage.total_tokens = response.usage.prompt_tokens;
        response.usage.estimated = Some(true);
    }
    finish_embed(
        &state,
        accounting,
        &pricing,
        &executed.model_used,
        sent,
        (tokens_in, estimated),
        billable,
    );

    // Honor the requested output encoding (OpenAI `encoding_format`), as the
    // serving attempt's overrides left it (ADR 014). Providers always decode to
    // `Vec<f32>` internally; re-encode to base64 on the way out when asked, so
    // the choice works for EVERY provider (Ollama and TEI have no upstream
    // encoding_format). Any other value serializes as the default float array.
    let encoding = decision.attempts[executed.index].field(
        "encoding_format",
        req.encoding_format.clone().map(serde_json::Value::from),
    );
    if encoding.as_ref().and_then(serde_json::Value::as_str) == Some("base64") {
        for item in &mut response.data {
            item.encoding = lumen_core::EmbeddingEncoding::Base64;
        }
    }

    Ok((routing_headers(&executed.model_used, route), Json(response)).into_response())
}

/// Send one attempt's request upstream.
///
/// A request that fits one upstream call goes through
/// [`EmbeddingProvider::embed_completion`], so a same-schema body can come
/// back as bytes (ADR 004, 2026-11-12 amendment); one that has to be split
/// goes through [`batch::embed_batched_with`], whose reassembled answer is
/// always typed and which retries a failed sub-batch within `sub_batch_retry`
/// (derived from the link's retry policy, ADR 005). Either way the number of vectors returned must equal the number of
/// inputs sent: a short upstream response is a `LM-3002`, never a silent
/// short result (issue #89, the same check as `batch.rs`).
async fn embed_upstream(
    provider: &dyn EmbeddingProvider,
    req: EmbedRequest,
    cancel: &CancellationToken,
    sub_batch_retry: batch::SubBatchRetry,
) -> Result<EmbedCompletion, ProviderError> {
    let expected = req.input.len();
    if expected > provider.max_batch_size().max(1) {
        return batch::embed_batched_with(
            provider,
            req,
            cancel,
            batch::DEFAULT_CONCURRENCY,
            sub_batch_retry,
        )
        .await
        .map(EmbedCompletion::Typed);
    }
    let completion = provider.embed_completion(req, cancel.clone()).await?;
    let returned = completion.vector_count();
    if returned != expected {
        // The provider billed the call: what it reported is settled (ADR 030).
        let usage = match &completion {
            EmbedCompletion::Passthrough(upstream) => upstream.usage(),
            EmbedCompletion::Typed(response) => &response.usage,
        };
        lumen_core::attempt::note_refused_usage(u64::from(usage.prompt_tokens), 0);
        return Err(ProviderError::Translation(format!(
            "embedding count {returned} != input count {expected}"
        )));
    }
    Ok(completion)
}

/// What the serving attempt sent, for the accounting.
struct Sent<'a> {
    /// The client's request.
    req: &'a EmbedRequest,
    /// M9: the images sent. They are all `data:` URIs by then (resolved
    /// before execution), so they were measured with no I/O.
    media: lumen_core::MediaUsage,
    /// The part of the input estimate that is not text.
    non_text: u64,
}

/// Close the embed accounting record: inline for upstream-reported or
/// heuristic counts; deferred to a background refinement task when the opt-in
/// accurate tokenizer refines this model (ADR 003). The deferred task recounts
/// the batch with exact BPE on the blocking pool, so usage_log and Prometheus
/// get the accurate number while the response (heuristic, flagged) has already
/// been returned. Latency is frozen first so the deferral never inflates it.
fn finish_embed(
    state: &AppState,
    mut accounting: Accounting,
    pricing: &std::sync::Arc<crate::pricing::CostTable>,
    model_used: &str,
    sent: Sent<'_>,
    (tokens_in, estimated): (u64, bool),
    billable: bool,
) {
    let Sent {
        req,
        media,
        non_text,
    } = sent;

    if estimated && state.token_counter().refines(model_used) {
        accounting.mark_completed();
        let counter = state.token_counter();
        let model = model_used.to_owned();
        let texts: Vec<String> = req.input.iter().map(str::to_owned).collect();
        // The recount covers the text only: images and pre-tokenized ids keep
        // their estimate, so an image-only item is not refined down to zero.
        let pricing_task = pricing.clone();
        tokio::spawn(async move {
            let refined = counter
                .refine_embed(&model, texts)
                .await
                .map_or(tokens_in, |text| text.saturating_add(non_text));
            let cost = pricing_task.token_cost(&model, refined, 0);
            accounting.finish(&Outcome {
                tokens_in: refined,
                tokens_out: 0,
                estimated: true,
                search_units: None,
                breakdown: TokenBreakdown::default(),
                media,
                cost,
                status: 200,
                billable,
            });
        });
    } else {
        let cost = pricing.token_cost(model_used, tokens_in, 0);
        accounting.finish(&Outcome {
            tokens_in,
            tokens_out: 0,
            estimated,
            search_units: None,
            breakdown: TokenBreakdown::default(),
            media,
            cost,
            status: 200,
            billable,
        });
    }
}
