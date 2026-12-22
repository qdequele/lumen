//! `POST /v1/ocr` - Mistral-format OCR (ADR 027).
//!
//! The body is Mistral's `ocr.process` JSON: `model`, one `document`
//! (`document_url` or `image_url`, a `data:` URI or a remote `http(s)` URL),
//! the optional `pages`, `include_image_base64`, `image_limit`,
//! `image_min_size`, and any other field, forwarded as sent to a native
//! upstream (D5). The answer is Markdown per page plus the gateway's `usage`
//! with the pages counted (D4).
//!
//! Flow: parse and validate -> route (model -> provider chain; the primary
//! must take the document, a fallback that cannot is skipped, D3 and D12) ->
//! admit (budget/quota, memory only: the expected pages' price, image tokens
//! and an output allowance, D10) -> OCR (fallback, one attempt per target,
//! D11) -> settle (ADR 003 tokens, pages, cost, D9) -> response. A
//! per-request [`CancellationToken`] aborts the upstream call on client
//! disconnect.
//!
//! The gateway never fetches the document (D3). The document, its URL and
//! the returned text are request content: never logged and never in
//! `usage_log` (D13).

use axum::extract::rejection::JsonRejection;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use lumen_core::{
    tokens, Capability, DocumentKind, GatewayError, MediaTypeUsage, MediaUsage, OcrRequest,
    OcrResponse, OcrUsage, ProviderError,
};
use lumen_router::retry::RetryPolicy;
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

/// The least time one attempt is given (ADR 027, D11): a long PDF takes
/// minutes to OCR. Kept under the 300 s at which HTTP clients and proxies
/// commonly give up on a response that has sent no header.
const MIN_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(270);

/// Handle an OCR request.
pub async fn ocr_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    key: Option<Extension<AuthedKey>>,
    Extension(mark): Extension<UpstreamMark>,
    payload: Result<Json<serde_json::Value>, JsonRejection>,
) -> Result<Response, ApiError> {
    // Malformed body -> LM-1001 in our envelope; over the limit -> LM-1002.
    let Json(body) = payload.map_err(|e| body_rejection(&e, state.body_limit))?;
    // Field types (a malformed `pages`), then the contract (blank model, an
    // unusable document, `stream`): LM-1001 before any routing.
    let req = OcrRequest::from_json(body)?;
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
    req: OcrRequest,
) -> Result<Response, ApiError> {
    let rescale = image_rescale::Choice::read(&state, headers)?;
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
            .decide_for(Capability::Ocr, account, &client_model, |_| {
                Facts::ocr(headers, key.as_deref(), &req)
            })?;
    let chain = lumen_router::resolve_ocr_decision(&state.registry, &mut decision, &req)?;
    let Some(first) = chain.first() else {
        return Err(GatewayError::Internal("empty OCR chain".to_owned()).into());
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
        // One attempt per target (D11): an OCR call that timed out may still
        // be running, and billed, upstream. A fallback target still runs.
        link.retry = Some(RetryPolicy {
            max_attempts: 1,
            ..link.retry.unwrap_or(exec.retry)
        });
    }

    // Admission BEFORE the upstream call (M5 5.2, D10): per expected page,
    // the page price, the image token estimate and an output allowance (a
    // chat-backed primary's own token cap when it asks for more).
    let pricing = state.pricing();
    let expected_pages = first.route.provider.ocr_input().expected_pages(&req);
    // Rescaling (ADR 031): an image document, when the request asks for it.
    let models = decision.attempts.iter().map(|a| a.model_id.as_str());
    let plan = RescalePlan::new(&state, rescale.as_ref(), models, &req);
    let req = Arc::new(req);
    let flat_estimate = tokens::estimate_ocr_pages(expected_pages);
    let keys = RequestKeys::new(&state.team_pools, key.as_deref()).for_chain(
        &state.registry,
        chain.iter().map(|l| l.route.provider_name.as_str()),
    );
    // Links served from a team pool get their own breaker (ADR 018).
    keys.scope_links(&state.registry, &mut links);
    // The dearest target the platform's keys may serve (BYOK: `reserve`),
    // each for the pages it can process and bill in one call (a Textract
    // target reads one page whatever `pages` asks for).
    let reserved = dearest(&keys, &state.registry, &links, |i, model| {
        let route = &chain[i].route;
        let input = route.provider.ocr_input();
        let cap = route.chat_ocr.as_deref().map(|config| config.max_tokens);
        let tokens = |pages| {
            (
                plan.reserve(i, tokens::estimate_ocr_pages(pages)),
                tokens::reserve_ocr_output_capped(pages, cap),
            )
        };
        // The TPM quota is a rate limit, corrected at settlement: it counts
        // the pages known of, not the guess made for the budget.
        let (known_in, known_out) = tokens(input.expected_pages(&req));
        let pages = input.reserved_pages(&req, u64::from(state.ocr_remote_document_pages));
        let (tokens_in, tokens_out) = tokens(pages);
        Estimate {
            tokens: known_in.saturating_add(known_out),
            cost: pricing.token_cost(model, tokens_in, tokens_out)
                + pricing.page_cost(model, pages),
        }
    });
    let mut accounting = Accounting::begin(
        &state,
        headers,
        key.as_deref(),
        Target {
            capability: "ocr",
            model: &client_model,
            provider: &first.route.provider_name,
            account_model: decision.account,
        },
        reserved.tokens,
        reserved.cost,
        pricing.clone(),
    )?;

    // A call that never answers is settled at the pages known of: a customer
    // does not pay for the length assumed at admission.
    accounting.expect(flat_estimate, Units::Pages(expected_pages));

    // Per-request cancellation. The guard fires on handler drop (client
    // disconnect), aborting the in-flight upstream call.
    let cancel = CancellationToken::new();
    let _guard = cancel.clone().drop_guard();

    plan.run(0, &req, &cancel).await;
    plan.expect(&mut accounting, &links, flat_estimate, None);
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
            let (keys, registry, req, plan, cancel) =
                (&keys, &*state.registry, &req, &plan, &cancel);
            async move {
                // Marked only when an upstream call is actually sent.
                let call = |provider: Option<Arc<dyn lumen_core::OcrProvider>>| async move {
                    let provider = provider.ok_or_else(|| ProviderError::Unavailable {
                        provider: provider_name.to_owned(),
                    })?;
                    plan.run(i, req, cancel).await;
                    mark.mark();
                    // The request copy is cheap: the document and the extra
                    // fields are shared (`Arc`), so a copy per attempt and
                    // per pool key only allocates the model id.
                    let mut upstream = OcrRequest::clone(req);
                    plan.apply(i, &mut upstream);
                    link.upstream_id.clone_into(&mut upstream.model);
                    provider.ocr(upstream, cancel.clone()).await
                };
                keys.attempt(
                    registry,
                    i,
                    called,
                    || call(Some(platform)),
                    // A chat-backed model's adapter is rebuilt over the
                    // set's chat provider with the route's prompt (D6).
                    |set| call(link.provider_in(&set)),
                )
                .await
            }
        })
        .await
        // Every attempt failed: still leave a status-only usage row.
        .map_err(|e| accounting.fail(e))?;

    let (mut response, served) = executed.value;
    // The document services (Azure, Textract, Document AI) name no model:
    // the answer names the gateway id of the model that served. Mistral and
    // chat-backed models keep the upstream's own.
    if response.model.is_empty() {
        response.model.clone_from(&executed.model_used);
    }
    accounting.served_by(&executed.model_used, &executed.provider_used);
    let route = decision.route_of(executed.index);
    accounting.set_route(route, decision.account);

    // The document as sent: a cheap copy, its content is shared.
    let mut sent = OcrRequest::clone(&req);
    plan.apply(executed.index, &mut sent);
    let media = document_media(&sent);

    let mut usage = settle_usage(&response);
    if response.usage.is_none_or(|u| u.prompt_tokens == 0) {
        usage.prompt_tokens = plan.estimate(executed.index, usage.prompt_tokens);
        usage.total_tokens = usage.prompt_tokens.saturating_add(usage.completion_tokens);
    }
    response.usage = Some(usage);
    let cost = pricing.token_cost(
        &executed.model_used,
        usage.prompt_tokens,
        usage.completion_tokens,
    ) + pricing.page_cost(&executed.model_used, usage.pages);
    accounting.finish(&Outcome {
        tokens_in: usage.prompt_tokens,
        tokens_out: usage.completion_tokens,
        estimated: usage.estimated == Some(true),
        search_units: None,
        breakdown: TokenBreakdown::default(),
        media,
        cost,
        status: 200,
        billable: matches!(served, Served::Platform),
    });

    Ok((routing_headers(&executed.model_used, route), Json(response)).into_response())
}

/// ADR 003 and 027 (D9): pages are the upstream's `pages_processed`, else
/// the pages returned. Token counts are the upstream's when it reported
/// them; otherwise the input is the flat image estimate per page (at least
/// one page, so a call is never counted as zero tokens) and the output is
/// the returned text's estimate. Any count the gateway derived flags the
/// usage.
fn settle_usage(response: &OcrResponse) -> OcrUsage {
    let pages = response.pages_counted();
    let upstream = response.usage.unwrap_or_default();
    let (prompt_tokens, input_estimated) = match upstream.prompt_tokens {
        0 => (tokens::estimate_ocr_pages(pages.max(1)), true),
        n => (n, false),
    };
    let (completion_tokens, output_estimated) = match upstream.completion_tokens {
        0 => {
            let estimate = response
                .pages
                .iter()
                .map(|p| tokens::estimate_text(&p.markdown))
                .fold(0u64, u64::saturating_add);
            (estimate, estimate > 0)
        }
        n => (n, false),
    };
    OcrUsage {
        prompt_tokens,
        completion_tokens,
        total_tokens: prompt_tokens.saturating_add(completion_tokens),
        pages,
        estimated: (input_estimated || output_estimated).then_some(true),
    }
}

/// The document as a media measurement (Prometheus media counters): an
/// inline document by its decoded size and top-level media type, a remote
/// one with 0 bytes (the gateway never fetches it) and its kind's type.
fn document_media(req: &OcrRequest) -> MediaUsage {
    let Some(source) = req.source() else {
        return MediaUsage::default();
    };
    let (media_type, bytes) = match source.inline() {
        Some(inline) => {
            let top = inline.media_type.split('/').next().unwrap_or_default();
            let top = if top.eq_ignore_ascii_case("image") {
                "image"
            } else {
                "application"
            };
            (top, inline.decoded_len())
        }
        None => match source.kind {
            DocumentKind::Image => ("image", 0),
            DocumentKind::Document => ("application", 0),
        },
    };
    MediaUsage {
        count: 1,
        bytes,
        by_type: vec![MediaTypeUsage {
            media_type: media_type.to_owned(),
            count: 1,
            bytes,
        }],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lumen_core::{OcrPage, OcrUsageInfo};
    use serde_json::{json, Map};

    fn response(pages: &[&str], processed: u64, usage: Option<OcrUsage>) -> OcrResponse {
        OcrResponse {
            model: "m".to_owned(),
            pages: pages
                .iter()
                .zip(0u32..)
                .map(|(text, i)| OcrPage::new(i, *text))
                .collect(),
            usage_info: OcrUsageInfo {
                pages_processed: processed,
                ..OcrUsageInfo::default()
            },
            usage,
            extra: Map::new(),
        }
    }

    #[test]
    fn missing_tokens_are_estimated_from_the_pages_and_the_text() {
        let usage = settle_usage(&response(&["abcdefgh", "abcd"], 2, None));
        assert_eq!(usage.pages, 2);
        assert_eq!(usage.prompt_tokens, 2 * tokens::estimate_image_tokens(None));
        assert_eq!(usage.completion_tokens, 3);
        assert_eq!(usage.total_tokens, usage.prompt_tokens + 3);
        assert_eq!(usage.estimated, Some(true));
    }

    #[test]
    fn pages_fall_back_to_the_pages_returned_and_tokens_are_never_zero() {
        let usage = settle_usage(&response(&["a", "b", "c"], 0, None));
        assert_eq!(usage.pages, 3);
        let empty = settle_usage(&response(&[], 0, None));
        assert_eq!(empty.pages, 0);
        assert!(empty.prompt_tokens > 0);
        assert_eq!(empty.estimated, Some(true));
    }

    #[test]
    fn upstream_tokens_win_and_are_not_flagged() {
        let usage = settle_usage(&response(
            &["text"],
            1,
            Some(OcrUsage {
                prompt_tokens: 900,
                completion_tokens: 40,
                ..OcrUsage::default()
            }),
        ));
        assert_eq!((usage.prompt_tokens, usage.completion_tokens), (900, 40));
        assert_eq!(usage.total_tokens, 940);
        assert_eq!(usage.pages, 1);
        assert_eq!(usage.estimated, None);
    }

    #[test]
    fn the_document_is_measured_without_its_content() {
        let inline = OcrRequest::from_json(json!({
            "model": "m",
            "document": { "document_url": "data:application/pdf;base64,QUJD" }
        }))
        .unwrap();
        let media = document_media(&inline);
        assert_eq!((media.count, media.bytes), (1, 3));
        assert_eq!(media.by_type[0].media_type, "application");
        let remote = OcrRequest::from_json(json!({
            "model": "m",
            "document": { "image_url": "https://example.com/a.png" }
        }))
        .unwrap();
        let media = document_media(&remote);
        assert_eq!((media.count, media.bytes), (1, 0));
        assert_eq!(media.by_type[0].media_type, "image");
    }
}
