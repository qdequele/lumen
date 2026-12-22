//! `POST /v1/decisions` (ADR 017).
//!
//! Flow: detect the format (OpenAI or TypeSafe) → parse and validate → route
//! (model → provider chain, incompatible targets skipped before any call) →
//! admit (budget/quota, memory only) → execute (retry/fallback) → settle
//! (ADR 003 tokens, cost) → render in the client's format. A per-request
//! [`CancellationToken`] aborts the upstream call on client disconnect.
//!
//! Input, images, questions, answers and `safety_identifier` are request
//! content: never logged and never in `usage_log`.

use axum::body::Bytes;
use axum::extract::rejection::BytesRejection;
use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderValue};
use axum::response::{IntoResponse, Response};
use axum::Extension;
use lumen_core::decisions::format;
use lumen_core::{tokens, Answer, Capability, DecisionUsage};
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

/// `POST /v1/decisions`: either format, answered in the format received.
pub async fn decisions_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    key: Option<Extension<AuthedKey>>,
    Extension(mark): Extension<UpstreamMark>,
    body: Result<Bytes, BytesRejection>,
) -> Result<Response, ApiError> {
    // A body that could not be read → LM-1001; one over the limit → LM-1002.
    let body = body.map_err(|e| body_rejection(&e, state.body_limit))?;
    handle(state, &headers, key.as_deref(), &mark, &body).await
}

// One straight-line request pipeline; the team-key routing of each attempt
// (BYOK) tipped it over the limit.
#[allow(clippy::too_many_lines)]
async fn handle(
    state: AppState,
    headers: &HeaderMap,
    key: Option<&AuthedKey>,
    mark: &UpstreamMark,
    body: &[u8],
) -> Result<Response, ApiError> {
    // This route reads its body whatever the content type says, so the check
    // the middleware skips for a multipart one is made here.
    crate::json_shape::check(body)?;
    let rescale = image_rescale::Choice::read(&state, headers)?;
    // Malformed JSON, an undetectable format or a contract violation →
    // LM-1001; empty questions → LM-2011; all before any routing.
    let (format, req) = format::parse(body)?;
    // A deprecated bare id (`gpt-4o`) resolves to its `provider/model` id.
    // An account key also resolves its account's own virtual models (ADR 022),
    // a project key its project's (ADR 029).
    let account = key.and_then(|k| k.0.virtual_models_scope());
    let account = account.as_deref().map(String::as_str);
    let client_model = state.resilience.canonical_model_for(account, &req.model);
    // Facts are only built for a virtual model (ADR 014).
    let mut decision =
        state
            .resilience
            .decide_for(Capability::Decisions, account, &client_model, |_| {
                Facts::decisions(headers, key)
            })?;
    // Incompatible targets leave the decision here, before admission: they
    // are not attempts (spec 7.3).
    let chain = lumen_router::resolve_decisions(&state.registry, &mut decision, &req)?;
    let Some(first) = chain.first() else {
        return Err(lumen_core::GatewayError::Internal("empty decisions chain".to_owned()).into());
    };
    let primary = decision.primary_model().to_owned();
    let mut links = lumen_router::decision_links(
        &decision,
        chain.iter().map(|l| l.route.provider_name.as_str()),
    );
    let exec = state.resilience.exec_config(&primary);
    // Each link is retried on its own provider's policy (ADR 021).
    state.resilience.apply_retry_overrides(&mut links);
    // Admission BEFORE the upstream call (M5 §5.2): reserve the input
    // estimate, and an output estimate where the model prices it (decision
    // output is free otherwise).
    let pricing = state.pricing();
    // Rescaling (ADR 031), planned from the image headers alone.
    let models = decision.attempts.iter().map(|a| a.model_id.as_str());
    let plan = RescalePlan::new(&state, rescale.as_ref(), models, &req);
    let req = Arc::new(req);
    let flat_estimate = tokens::estimate_decisions(&req);
    let estimated_output = tokens::estimate_decision_output(&req);
    let keys = RequestKeys::new(&state.team_pools, key).for_chain(
        &state.registry,
        chain.iter().map(|l| l.route.provider_name.as_str()),
    );
    // Links served from a team pool get their own breaker (ADR 018).
    keys.scope_links(&state.registry, &mut links);
    // The dearest target the platform's keys may serve (BYOK: `reserve`).
    let reserved = dearest(&keys, &state.registry, &links, |i, model| {
        let input = plan.reserve(i, flat_estimate);
        Estimate {
            tokens: input,
            cost: pricing.decision_cost(model, input, estimated_output),
        }
    });
    let mut accounting = Accounting::begin(
        &state,
        headers,
        key,
        Target {
            capability: "decisions",
            model: &client_model,
            provider: &first.route.provider_name,
            account_model: decision.account,
        },
        reserved.tokens,
        reserved.cost,
        pricing.clone(),
    )?;

    accounting.expect(flat_estimate, Units::None);

    // Per-request cancellation. The guard fires on handler drop (client
    // disconnect), aborting the in-flight upstream call.
    let cancel = CancellationToken::new();
    let _guard = cancel.clone().drop_guard();
    plan.run(0, &req, &cancel).await;
    plan.expect(&mut accounting, &links, flat_estimate, None);

    let executed =
        lumen_router::executor::execute(&links, &state.resilience.breakers, &exec, &cancel, |i| {
            let platform = chain[i].route.provider.clone();
            let provider_name = chain[i].route.provider_name.clone();
            let cancel = cancel.clone();
            let upstream_id = &chain[i].route.upstream_id;
            let (keys, registry, req, plan) = (&keys, &*state.registry, &req, &plan);
            let called = Called {
                provider: chain[i].route.provider_name.as_str(),
                model: &links[i].model_id,
                log: accounting.attempts(),
            };
            async move {
                plan.run(i, req, &cancel).await;
                // A refcount bump, the request body being shared, unless
                // this attempt sends rescaled images.
                let mut attempt = lumen_core::DecisionRequest::clone(req);
                upstream_id.clone_into(&mut attempt.model);
                plan.apply(i, &mut attempt);
                // Marked only when an upstream call is actually sent.
                let call = |provider: Option<Arc<dyn lumen_core::DecisionProvider>>| {
                    let (req, cancel, name) =
                        (attempt.clone(), cancel.clone(), provider_name.clone());
                    async move {
                        let provider = provider
                            .ok_or(lumen_core::ProviderError::Unavailable { provider: name })?;
                        mark.mark();
                        provider.decide(req, cancel).await
                    }
                };
                keys.attempt(
                    registry,
                    i,
                    called,
                    || call(Some(platform)),
                    |set| call(set.decide.clone()),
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

    // ADR 003: upstream-reported usage wins; otherwise the gateway's input
    // estimate, flagged - never a silent zero.
    let usage = settle_usage(response.usage, plan.estimate(executed.index, flat_estimate));
    response.usage = Some(usage);
    let refusals = response
        .answers
        .iter()
        .filter(|a| matches!(a, Answer::Refusal))
        .count();
    state.decision_metrics.add_refusals(
        &executed.model_used,
        u64::try_from(refusals).unwrap_or(u64::MAX),
    );
    let tokens_in = u64::from(usage.input_tokens);
    let tokens_out = u64::from(usage.output_tokens);
    let cost = pricing.decision_cost(&executed.model_used, tokens_in, tokens_out);
    // Render before settling: a render failure returns a 500 and drops
    // `accounting` (refunding the reservation), never billing an error.
    let bytes = format::render(format, &response, &req)?;
    accounting.finish(&Outcome {
        tokens_in,
        tokens_out,
        estimated: usage.estimated == Some(true),
        search_units: None,
        breakdown: TokenBreakdown::default(),
        media: lumen_core::MediaUsage::default(),
        cost,
        status: 200,
        billable: matches!(served, Served::Platform),
    });

    let mut out_headers = routing_headers(&executed.model_used, route);
    out_headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    Ok((out_headers, bytes).into_response())
}

/// The usage to report and account: upstream counts when the upstream
/// reported a non-zero input count, else the gateway estimate flagged
/// `estimated` (ADR 003). An upstream output count is kept even when its
/// input count is missing; cached and reasoning counts pass through.
fn settle_usage(upstream: Option<DecisionUsage>, estimated_input: u64) -> DecisionUsage {
    match upstream {
        Some(usage) if usage.input_tokens > 0 => DecisionUsage {
            estimated: None,
            ..usage
        },
        other => DecisionUsage {
            input_tokens: u32::try_from(estimated_input.max(1)).unwrap_or(u32::MAX),
            output_tokens: other.map_or(0, |u| u.output_tokens),
            estimated: Some(true),
            ..DecisionUsage::default()
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upstream_usage_wins_unflagged() {
        let usage = settle_usage(
            Some(DecisionUsage {
                input_tokens: 300,
                output_tokens: 20,
                cached_tokens: 4,
                reasoning_tokens: 2,
                estimated: None,
            }),
            99,
        );
        assert_eq!((usage.input_tokens, usage.output_tokens), (300, 20));
        assert_eq!((usage.cached_tokens, usage.reasoning_tokens), (4, 2));
        assert_eq!(usage.estimated, None);
    }

    #[test]
    fn missing_or_zero_usage_falls_back_to_the_flagged_estimate() {
        let missing = settle_usage(None, 42);
        assert_eq!((missing.input_tokens, missing.output_tokens), (42, 0));
        assert_eq!(missing.estimated, Some(true));

        let zero_input = settle_usage(
            Some(DecisionUsage {
                input_tokens: 0,
                output_tokens: 7,
                ..DecisionUsage::default()
            }),
            42,
        );
        assert_eq!((zero_input.input_tokens, zero_input.output_tokens), (42, 7));
        assert_eq!(zero_input.estimated, Some(true));
    }

    #[test]
    fn the_estimate_is_never_zero() {
        assert_eq!(settle_usage(None, 0).input_tokens, 1);
    }
}
