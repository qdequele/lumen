//! `POST /v1/images/generations` - OpenAI-format image generation (ADR 024)
//! and `POST /v1/images/edits` - image in, image out (ADR 025).
//!
//! Both run the same pipeline; only the request and the provider method
//! differ (see [`ImageJob`]). An edit body is JSON in OpenAI's shape
//! (`images: [{ image_url }]`) or `multipart/form-data` as the OpenAI SDKs
//! send it (see [`crate::image_multipart`]).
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
use lumen_core::{
    tokens, Capability, ImageEditRequest, ImageProvider, ImageRequest, ImageResponse, ImageUsage,
    ProviderError,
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
use crate::image_rescale::{self, RescalePlan};
use crate::reserve::{dearest, Estimate};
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

/// What an image request asks a provider to do.
#[derive(Debug, Clone)]
pub enum ImageJob {
    /// Text to image (`/v1/images/generations`).
    Generate(ImageRequest),
    /// Image(s) to image (`/v1/images/edits`).
    Edit(ImageEditRequest),
}

impl ImageJob {
    fn model(&self) -> &str {
        match self {
            Self::Generate(r) => &r.model,
            Self::Edit(r) => &r.model,
        }
    }

    fn count(&self) -> u32 {
        match self {
            Self::Generate(r) => r.count(),
            Self::Edit(r) => r.count(),
        }
    }

    fn extra(&self) -> &Map<String, Value> {
        match self {
            Self::Generate(r) => &r.extra,
            Self::Edit(r) => &r.extra,
        }
    }

    fn estimated_input(&self) -> u64 {
        match self {
            Self::Generate(r) => tokens::estimate_image_prompt(r),
            Self::Edit(r) => tokens::estimate_image_edit_prompt(r),
        }
    }

    /// The part of [`estimated_input`](Self::estimated_input) that is images.
    fn estimated_image_input(&self) -> u64 {
        match self {
            Self::Generate(_) => 0,
            Self::Edit(r) => tokens::estimate_image_edit_images(r),
        }
    }

    fn facts<'a>(&'a self, headers: &'a HeaderMap, key: Option<&AuthedKey>) -> Facts<'a> {
        match self {
            Self::Generate(r) => Facts::image(headers, key, r),
            Self::Edit(r) => Facts::image_edit(headers, key, r),
        }
    }

    /// Call `provider` with this copy of the request, carrying `upstream_id`.
    async fn call(
        self,
        provider: &dyn ImageProvider,
        upstream_id: &str,
        cancel: CancellationToken,
    ) -> Result<ImageResponse, ProviderError> {
        match self {
            Self::Generate(mut r) => {
                upstream_id.clone_into(&mut r.model);
                provider.generate_image(r, cancel).await
            }
            Self::Edit(mut r) => {
                upstream_id.clone_into(&mut r.model);
                provider.edit_image(r, cancel).await
            }
        }
    }
}

/// Handle an image generation request.
pub async fn images_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    key: Option<Extension<AuthedKey>>,
    Extension(mark): Extension<UpstreamMark>,
    payload: Result<Json<ImageRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    // Malformed body -> LM-1001 in our envelope; over the limit -> LM-1002.
    let Json(req) = payload.map_err(|e| body_rejection(&e, state.body_limit))?;
    // Blank prompt, `n` out of range, `response_format = "url"`, `stream`:
    // LM-1001 before any routing.
    req.validate()?;
    run(state, &headers, key, &mark, ImageJob::Generate(req)).await
}

/// Handle an image edit request (JSON or multipart body).
pub async fn image_edits_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    key: Option<Extension<AuthedKey>>,
    Extension(mark): Extension<UpstreamMark>,
    request: axum::extract::Request,
) -> Result<Response, ApiError> {
    let req = crate::image_multipart::edit_request(&state, request).await?;
    // No images, a bad image URL, `n` out of range, `response_format =
    // "url"`, `stream`: LM-1001 before any routing.
    req.validate()?;
    run(state, &headers, key, &mark, ImageJob::Edit(req)).await
}

/// The shared pipeline of both image routes.
// One straight-line request pipeline, like the other capability handlers.
#[allow(clippy::too_many_lines)]
async fn run(
    state: AppState,
    headers: &HeaderMap,
    key: Option<Extension<AuthedKey>>,
    mark: &UpstreamMark,
    job: ImageJob,
) -> Result<Response, ApiError> {
    // Generation takes no image, so the header means nothing there.
    let rescale = match job {
        ImageJob::Edit(_) => image_rescale::Choice::read(&state, headers)?,
        ImageJob::Generate(_) => None,
    };
    // A deprecated bare id resolves to its `provider/model` id. An account
    // key also resolves its account's own virtual models (ADR 022), a
    // project key its project's (ADR 029).
    let account = key.as_deref().and_then(|k| k.0.virtual_models_scope());
    let account = account.as_deref().map(String::as_str);
    let client_model = state.resilience.canonical_model_for(account, job.model());
    // Facts are only built for a virtual model (ADR 014).
    let mut decision =
        state
            .resilience
            .decide_for(Capability::ImageGeneration, account, &client_model, |_| {
                job.facts(headers, key.as_deref())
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
    // A target that prices images by size refuses a size it does not price,
    // before any upstream call: the vendor would bill it at an unknown price.
    let image_prices = chain
        .iter()
        .map(|link| {
            let model = &link.model_id;
            pricing
                .image_unit_price(model, &link.route.provider.requested_sizes(job.extra()))
                .map_err(|sizes| {
                    lumen_core::GatewayError::InvalidRequest(format!(
                        "the requested image size is not available on model '{model}' \
                     (available: {sizes})"
                    ))
                })
        })
        .collect::<Result<Vec<f64>, _>>()?;
    // Rescaling (ADR 031), planned from the image headers alone.
    let models = decision.attempts.iter().map(|a| a.model_id.as_str());
    let plan = RescalePlan::new(&state, rescale.as_ref(), models, &job);
    let job = Arc::new(job);
    let flat_estimate = job.estimated_input();
    let flat_images = job.estimated_image_input();
    // The input tokens of the whole request on link `i`, given those of one
    // call: a provider that makes several is billed the input in each.
    let in_all_calls = |i: usize, input: u64| {
        let calls = chain[i].route.provider.upstream_calls(job.count());
        input.saturating_mul(u64::from(calls))
    };
    let keys = RequestKeys::new(&state.team_pools, key.as_deref()).for_chain(
        &state.registry,
        chain.iter().map(|l| l.route.provider_name.as_str()),
    );
    // Links served from a team pool get their own breaker (ADR 018).
    keys.scope_links(&state.registry, &mut links);
    // The dearest target the platform's keys may serve (BYOK: `reserve`).
    let reserved = dearest(&keys, &state.registry, &links, |i, model| {
        let honoured = chain[i].route.provider.honours_max_output_tokens();
        let output = reserved_output_tokens(job.extra(), job.count(), honoured);
        let images = image_prices[i] * f64::from(job.count());
        let input = in_all_calls(i, plan.reserve(i, flat_estimate));
        let image_input = in_all_calls(i, plan.reserve(i, flat_images));
        Estimate {
            tokens: input.saturating_add(output),
            cost: images + pricing.image_token_cost(model, input, image_input, output),
        }
    });
    let mut accounting = Accounting::begin(
        &state,
        headers,
        key.as_deref(),
        Target {
            capability: "image_generation",
            model: &client_model,
            provider: &first.route.provider_name,
            account_model: decision.account,
        },
        reserved.tokens,
        reserved.cost,
        pricing.clone(),
    )?;

    accounting.expect(flat_estimate, Units::Images(u64::from(job.count())));
    accounting.expect_images(
        flat_images,
        links
            .iter()
            .zip(&image_prices)
            .map(|(link, price)| (link.model_id.as_str(), *price)),
    );

    // Per-request cancellation. The guard fires on handler drop (client
    // disconnect), aborting the in-flight upstream call.
    let cancel = CancellationToken::new();
    let _guard = cancel.clone().drop_guard();
    plan.run(0, &job, &cancel).await;
    plan.expect(&mut accounting, &links, flat_estimate, Some(flat_images));

    // The client's request is shared by reference across attempts; the one
    // copy an upstream call needs is made when a provider is about to be
    // called, carrying that attempt's upstream id.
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
            let (keys, registry, job, plan, cancel) =
                (&keys, &*state.registry, &job, &plan, &cancel);
            async move {
                // Marked only when an upstream call is actually sent.
                let call = |provider: Option<Arc<dyn lumen_core::ImageProvider>>| async move {
                    let provider = provider.ok_or_else(|| ProviderError::Unavailable {
                        provider: provider_name.to_owned(),
                    })?;
                    plan.run(i, job, cancel).await;
                    mark.mark();
                    let mut copy = ImageJob::clone(job);
                    plan.apply(i, &mut copy);
                    copy.call(provider.as_ref(), &link.upstream_id, cancel.clone())
                        .await
                };
                keys.attempt(
                    registry,
                    i,
                    called,
                    || call(Some(platform)),
                    |set| call(set.image.clone()),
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

    // The whole input, and the image part of it.
    let sent = |flat| in_all_calls(executed.index, plan.estimate(executed.index, flat));
    let expected_image_input = sent(flat_images);
    let usage = settle_usage(&response, sent(flat_estimate));
    response.usage = Some(usage);
    // Tokens at the token prices, plus the per-image price for vendors that
    // bill by image (a model sets whichever its vendor uses). Without the
    // upstream's own split, the image part of the input is the estimate.
    let images = u32::try_from(response.data.len()).unwrap_or(u32::MAX);
    let image_input = usage
        .input_tokens_details
        .map_or(expected_image_input, |d| d.image_tokens);
    let image_price = image_prices
        .get(executed.index)
        .copied()
        .unwrap_or_default();
    let cost = pricing.image_token_cost(
        &executed.model_used,
        usage.input_tokens,
        image_input,
        usage.output_tokens,
    ) + image_price * f64::from(images);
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

/// The output tokens to reserve before the call, times the image count: the
/// request's `max_output_tokens` per image on a provider that stops there
/// (`honoured`), else at least [`DEFAULT_RESERVED_OUTPUT_TOKENS`]. A cap of 0
/// is no cap.
fn reserved_output_tokens(extra: &Map<String, Value>, count: u32, honoured: bool) -> u64 {
    let cap = extra
        .get("max_output_tokens")
        .and_then(Value::as_u64)
        .filter(|v| *v > 0 && u32::try_from(*v).is_ok());
    let per_image = match cap {
        Some(cap) if honoured => cap,
        Some(cap) => cap.max(DEFAULT_RESERVED_OUTPUT_TOKENS),
        None => DEFAULT_RESERVED_OUTPUT_TOKENS,
    };
    per_image.saturating_mul(u64::from(count))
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
        input_tokens_details: upstream.input_tokens_details.filter(|_| !input_estimated),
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
                ..ImageUsage::default()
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
        let reserved = |json: &str| {
            let r = serde_json::from_str::<ImageRequest>(json).unwrap();
            let of = |honoured| reserved_output_tokens(&r.extra, r.count(), honoured);
            (of(true), of(false))
        };
        let default = DEFAULT_RESERVED_OUTPUT_TOKENS;
        assert_eq!(
            reserved(r#"{"model":"m","prompt":"p"}"#),
            (default, default)
        );
        assert_eq!(
            reserved(r#"{"model":"m","prompt":"p","n":4}"#),
            (4 * default, 4 * default)
        );
        assert_eq!(
            reserved(r#"{"model":"m","prompt":"p","max_output_tokens":0}"#),
            (default, default)
        );
        assert_eq!(
            reserved(r#"{"model":"m","prompt":"p","max_output_tokens":20000}"#),
            (20_000, 20_000)
        );
        assert_eq!(
            reserved(r#"{"model":"m","prompt":"p","n":2,"max_output_tokens":1000}"#),
            (2000, 2 * default),
            "a small cap counts only where the upstream stops at it"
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
