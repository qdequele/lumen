//! `POST /v1/images/generations` - OpenAI-format image generation (ADR 024).
//!
//! Flow: validate -> route (model -> provider chain) -> admit (budget/quota,
//! memory only) -> generate (retry/fallback) -> settle (ADR 003 tokens, cost)
//! -> response. A per-request [`CancellationToken`] aborts the upstream call
//! on client disconnect.
//!
//! The prompt and the generated images are request content: never logged and
//! never in `usage_log`.

use axum::extract::rejection::JsonRejection;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use lumen_core::{tokens, Capability, ImageResponse, ImageUsage, ProviderError};
use lumen_router::retry::RetryPolicy;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

use crate::accounting::{Accounting, Outcome, Target, TokenBreakdown};
use crate::auth::AuthedKey;
use crate::bandwidth::UpstreamMark;
use crate::byok::{RequestKeys, Served};
use crate::error::{body_rejection, ApiError};
use crate::facts::Facts;
use crate::resilience::routing_headers;
use crate::state::AppState;

/// Output tokens reserved per image at admission when the request sets no
/// `max_output_tokens`: a detailed SVG runs to a few thousand tokens.
const DEFAULT_RESERVED_OUTPUT_TOKENS: u64 = 8_192;

/// The least time one attempt is given. The executor's "first token" deadline
/// bounds the whole call for a non-streaming request, and its 30 s default is
/// a chat value. An image takes far longer: a detailed SVG is tens of
/// thousands of output tokens, several minutes of generation. Kept under the
/// 300 s at which HTTP clients and proxies commonly give up on a response
/// that has sent no header, so the caller gets the gateway's own 504 and not
/// an opaque proxy error.
const MIN_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(270);

/// Handle an image generation request.
// One straight-line request pipeline, like the other capability handlers.
#[allow(clippy::too_many_lines)]
pub async fn images_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    key: Option<Extension<AuthedKey>>,
    Extension(mark): Extension<UpstreamMark>,
    payload: Result<Json<lumen_core::ImageRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    // Malformed body -> LM-1001 in our envelope; over the limit -> LM-1002.
    let Json(req) = payload.map_err(|e| body_rejection(&e, state.body_limit))?;
    // Blank prompt, `n` out of range, `response_format = "url"`, `stream`:
    // LM-1001 before any routing.
    req.validate()?;

    // A deprecated bare id resolves to its `provider/model` id. An account
    // key also resolves its account's own virtual models (ADR 022).
    let account = key.as_deref().and_then(|k| k.0.account_ref());
    let account = account.as_deref().map(String::as_str);
    let client_model = state.resilience.canonical_model_for(account, &req.model);
    // Facts are only built for a virtual model (ADR 014).
    let mut decision =
        state
            .resilience
            .decide_for(Capability::ImageGeneration, account, &client_model, |_| {
                Facts::image(&headers, key.as_deref(), &req)
            })?;
    let chain = lumen_router::resolve_image_decision(&state.registry, &mut decision)?;
    let Some(first) = chain.first() else {
        return Err(lumen_core::GatewayError::Internal("empty image chain".to_owned()).into());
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
        // One attempt per target, never a retry on the same one: an image
        // that timed out is usually still being generated (and billed)
        // upstream, and asking again only starts a second one that takes as
        // long. A fallback target, if the virtual model has one, still runs.
        link.retry = Some(RetryPolicy {
            max_attempts: 1,
            ..link.retry.unwrap_or(exec.retry)
        });
    }
    // Admission BEFORE the upstream call (M5 5.2). Image cost is mostly
    // output, so the reservation covers it: the request's own cap per image,
    // or a default, times `n`. Settled to the real count below.
    let pricing = state.pricing();
    let estimated_input = tokens::estimate_image_prompt(&req);
    let reserved_output = reserved_output_tokens(&req);
    // A primary served by the group's own keys (BYOK) reserves no cost.
    let keys = RequestKeys::new(&state.team_pools, key.as_deref()).for_chain(
        &state.registry,
        chain.iter().map(|l| l.route.provider_name.as_str()),
    );
    // Links served from a team pool get their own breaker (ADR 018).
    keys.scope_links(&state.registry, &mut links);
    let estimated_cost = if keys.has_usable_pool(&first.route.provider_name) {
        0.0
    } else {
        pricing.token_cost(&primary, estimated_input, reserved_output)
            + pricing.image_cost(&primary, u64::from(req.count()))
    };
    let mut accounting = Accounting::begin(
        &state,
        &headers,
        key.as_deref(),
        Target {
            capability: "image_generation",
            model: &client_model,
            provider: &first.route.provider_name,
            account_model: decision.account,
        },
        estimated_input.saturating_add(reserved_output),
        estimated_cost,
        pricing.clone(),
    )?;

    // Per-request cancellation. The guard fires on handler drop (client
    // disconnect), aborting the in-flight upstream call.
    let cancel = CancellationToken::new();
    let _guard = cancel.clone().drop_guard();

    // The client's request is shared by reference across attempts; the one
    // copy an upstream call needs is made when a provider is about to be
    // called, carrying that attempt's upstream id.
    let executed =
        lumen_router::executor::execute(&links, &state.resilience.breakers, &exec, &cancel, |i| {
            let link = &chain[i].route;
            let platform = link.provider.clone();
            let provider_name = link.provider_name.as_str();
            let (keys, registry, mark, req, cancel) =
                (&keys, &*state.registry, &mark, &req, &cancel);
            async move {
                // Marked only when an upstream call is actually sent.
                let call = |provider: Option<Arc<dyn lumen_core::ImageProvider>>| async move {
                    let provider = provider.ok_or_else(|| ProviderError::Unavailable {
                        provider: provider_name.to_owned(),
                    })?;
                    mark.mark();
                    let mut attempt_req = req.clone();
                    link.upstream_id.clone_into(&mut attempt_req.model);
                    provider.generate_image(attempt_req, cancel.clone()).await
                };
                keys.attempt(
                    registry,
                    i,
                    provider_name,
                    || call(Some(platform)),
                    |set| call(set.image.clone()),
                )
                .await
            }
        })
        .await
        // Every attempt failed: still leave a status-only usage row.
        .map_err(|e| accounting.fail(e))?;
    // (an early return above drops `accounting`, refunding the reservation)

    let (mut response, served) = executed.value;
    accounting.served_by(&executed.model_used, &executed.provider_used);
    let route = decision.route_of(executed.index);
    accounting.set_route(route, decision.account);

    let usage = settle_usage(&response, estimated_input);
    response.usage = Some(usage);
    // Tokens at the token prices, plus the per-image price for vendors that
    // bill by image (a model sets whichever its vendor uses).
    let images = u64::try_from(response.data.len()).unwrap_or(u64::MAX);
    let cost = pricing.token_cost(
        &executed.model_used,
        usage.input_tokens,
        usage.output_tokens,
    ) + pricing.image_cost(&executed.model_used, images);
    accounting.finish(&Outcome {
        tokens_in: usage.input_tokens,
        tokens_out: usage.output_tokens,
        estimated: usage.estimated == Some(true),
        search_units: None,
        breakdown: TokenBreakdown::default(),
        media: lumen_core::MediaUsage::default(),
        cost,
        status: 200,
        billable: matches!(served, Served::Platform),
    });

    Ok((routing_headers(&executed.model_used, route), Json(response)).into_response())
}

/// The output tokens to reserve before the call: the request's
/// `max_output_tokens` per image when it sets one, else
/// [`DEFAULT_RESERVED_OUTPUT_TOKENS`], times the image count.
fn reserved_output_tokens(req: &lumen_core::ImageRequest) -> u64 {
    req.extra
        .get("max_output_tokens")
        .and_then(serde_json::Value::as_u64)
        .filter(|v| u32::try_from(*v).is_ok())
        .unwrap_or(DEFAULT_RESERVED_OUTPUT_TOKENS)
        .saturating_mul(u64::from(req.count()))
}

/// ADR 003: upstream-reported usage wins; a count the upstream left at zero
/// is estimated (prompt bytes in, decoded image bytes out) and the usage is
/// then flagged - never a silent zero.
fn settle_usage(response: &ImageResponse, estimated_input: u64) -> ImageUsage {
    let upstream = response.usage.unwrap_or_default();
    let estimated_output = tokens::estimate_image_output(
        response.output_format.as_deref(),
        u64::try_from(response.data.len()).unwrap_or(u64::MAX),
        response.decoded_bytes(),
    );
    let (input_tokens, input_estimated) = match upstream.input_tokens {
        0 => (estimated_input, true),
        n => (n, false),
    };
    let (output_tokens, output_estimated) = match upstream.output_tokens {
        0 => (estimated_output, estimated_output > 0),
        n => (n, false),
    };
    ImageUsage {
        input_tokens,
        output_tokens,
        total_tokens: input_tokens.saturating_add(output_tokens),
        estimated: (input_estimated || output_estimated).then_some(true),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lumen_core::ImageData;

    fn response(usage: Option<ImageUsage>) -> ImageResponse {
        ImageResponse {
            created: 0,
            // 8 base64 chars, no padding: 6 decoded bytes -> 2 tokens.
            data: vec![ImageData {
                b64_json: "PHN2Zy8+".to_owned(),
                revised_prompt: None,
            }],
            output_format: Some("svg".to_owned()),
            usage,
        }
    }

    #[test]
    fn upstream_usage_wins_and_is_not_flagged() {
        let usage = settle_usage(
            &response(Some(ImageUsage {
                input_tokens: 10,
                output_tokens: 90,
                total_tokens: 0,
                estimated: None,
            })),
            3,
        );
        assert_eq!(
            (usage.input_tokens, usage.output_tokens, usage.total_tokens),
            (10, 90, 100)
        );
        assert_eq!(usage.estimated, None);
    }

    #[test]
    fn a_partial_upstream_usage_has_its_missing_side_estimated_and_flagged() {
        let usage = settle_usage(
            &response(Some(ImageUsage {
                input_tokens: 10,
                ..ImageUsage::default()
            })),
            3,
        );
        assert_eq!(
            (usage.input_tokens, usage.output_tokens, usage.total_tokens),
            (10, 2, 12)
        );
        assert_eq!(usage.estimated, Some(true));
    }

    #[test]
    fn huge_upstream_counts_saturate() {
        let usage = settle_usage(
            &response(Some(ImageUsage {
                input_tokens: u64::MAX,
                output_tokens: 5,
                ..ImageUsage::default()
            })),
            3,
        );
        assert_eq!(usage.total_tokens, u64::MAX);
    }

    #[test]
    fn the_reservation_covers_every_image() {
        let req = |json: &str| serde_json::from_str::<lumen_core::ImageRequest>(json).unwrap();
        assert_eq!(
            reserved_output_tokens(&req(r#"{"model":"m","prompt":"p"}"#)),
            DEFAULT_RESERVED_OUTPUT_TOKENS
        );
        assert_eq!(
            reserved_output_tokens(&req(r#"{"model":"m","prompt":"p","n":4}"#)),
            4 * DEFAULT_RESERVED_OUTPUT_TOKENS
        );
        assert_eq!(
            reserved_output_tokens(&req(
                r#"{"model":"m","prompt":"p","n":2,"max_output_tokens":1000}"#
            )),
            2000
        );
    }

    #[test]
    fn a_raster_image_without_usage_gets_a_flat_per_image_estimate() {
        let mut png = response(None);
        png.output_format = Some("png".to_owned());
        png.data.push(png.data[0].clone());
        let usage = settle_usage(&png, 3);
        // Two images, 1290 tokens each, whatever their size in bytes.
        assert_eq!(usage.output_tokens, 2580);
        assert_eq!(usage.estimated, Some(true));
    }

    #[test]
    fn missing_or_zero_usage_is_estimated_and_flagged() {
        for upstream in [None, Some(ImageUsage::default())] {
            let usage = settle_usage(&response(upstream), 3);
            assert_eq!(
                (usage.input_tokens, usage.output_tokens, usage.total_tokens),
                (3, 2, 5)
            );
            assert_eq!(usage.estimated, Some(true));
        }
    }
}
