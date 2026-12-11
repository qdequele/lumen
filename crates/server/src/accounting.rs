//! Per-request accounting: budget admission, token counting (ADR 003), cost
//! derivation (M5 §5.4b), metadata sinks (ADR 002) and the usage log.
//!
//! One [`Accounting`] is opened per request after routing and closed exactly
//! once with the observed outcome. Everything it does is hot-path-safe:
//! admission is an in-memory CAS, counting is arithmetic, metadata was
//! bounded at parse time, and the usage log is a non-blocking `try_send`.
//! Dropping it without finishing (upstream failure, client disconnect before
//! completion) refunds the budget reservation via [`Reservation`]'s drop.

use crate::auth::{now_unix, AuthedKey};
use crate::metadata::{MetadataOutcome, RequestMetadata};
use crate::pricing::CostTable;
use crate::state::AppState;
use axum::http::HeaderMap;
use lumen_auth::state::{usd_to_micro, Reservation, SettledUsage};
use lumen_auth::store::UsageRecord;
use lumen_auth::usage::UsageLogger;
use lumen_core::GatewayError;
use lumen_telemetry::tokens::{
    BreakdownKind, BreakdownSample, Direction, TokenMetrics, TokenSample,
};
use lumen_telemetry::LatencyMetrics;
use serde::de::value::MapAccessDeserializer;
use serde::de::{IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The measured result of one finished request.
#[derive(Debug, Clone)]
pub struct Outcome {
    /// Input/prompt tokens.
    pub tokens_in: u64,
    /// Output/completion tokens.
    pub tokens_out: u64,
    /// Whether the counts were locally estimated (ADR 003).
    pub estimated: bool,
    /// Rerank search units, when applicable.
    pub search_units: Option<u64>,
    /// Upstream-reported token breakdown (cached / reasoning / cache-write),
    /// when present (issue #99). Every field is `None` when the upstream
    /// reported no breakdown; never fabricated (ADR 003).
    pub breakdown: TokenBreakdown,
    /// Media accounting (count + decoded bytes, by type) - M9. Empty for
    /// text-only requests.
    pub media: lumen_core::MediaUsage,
    /// Cost in USD (from the config price table).
    pub cost: f64,
    /// HTTP status returned to the client.
    pub status: u16,
    /// `false` when a team (BYOK) key served the request: its tokens are then
    /// counted as BYOK units and its cost is not platform spend.
    pub billable: bool,
}

/// Upstream-reported token breakdown for one request (issue #99). Each field
/// is `Some` only when the upstream actually reported that count; an absent
/// breakdown stays `None` on every surface (response body, Prometheus,
/// `usage_log`), never a fabricated zero (ADR 003).
// The shared `_tokens` postfix mirrors the OpenAI/usage_log column names.
#[allow(clippy::struct_field_names)]
#[derive(Debug, Clone, Copy, Default)]
pub struct TokenBreakdown {
    /// Prompt tokens served from cache (cache read).
    pub cached_tokens: Option<u64>,
    /// Reasoning tokens billed within the completion.
    pub reasoning_tokens: Option<u64>,
    /// Prompt tokens written to cache (Anthropic cache-creation).
    pub cache_write_tokens: Option<u64>,
}

impl TokenBreakdown {
    /// Extract the breakdown from an upstream-reported [`Usage`]. Only the
    /// counts the upstream actually reported become `Some`.
    #[must_use]
    pub fn from_usage(usage: &lumen_core::Usage) -> Self {
        Self {
            cached_tokens: usage.cached_tokens().map(u64::from),
            reasoning_tokens: usage.reasoning_tokens().map(u64::from),
            cache_write_tokens: usage.cache_write_tokens().map(u64::from),
        }
    }

    /// The breakdown as `usage_log` column values (`i64`, saturating).
    fn to_i64(value: Option<u64>) -> Option<i64> {
        value.map(|v| i64::try_from(v).unwrap_or(i64::MAX))
    }
}

/// What is being called: capability, client-facing model id, provider name.
#[derive(Debug, Clone, Copy)]
pub struct Target<'a> {
    /// `chat` | `embed` | `rerank` | `decisions` | `image_generation` |
    /// `speech_to_text` | `ocr`.
    pub capability: &'static str,
    /// Client-facing model id (the aliased id, not the upstream one).
    pub model: &'a str,
    /// Provider instance name.
    pub provider: &'a str,
    /// The requested model is a virtual model owned by one account (ADR
    /// 022): its id is never a Prometheus label value, on failure included.
    pub account_model: bool,
}

/// Open accounting for one admitted request.
pub struct Accounting {
    capability: &'static str,
    /// Client-facing model id the client requested (the aliased id).
    model: String,
    /// Model that actually served the request (a fallback may differ). Set via
    /// [`served_by`](Accounting::served_by) after the executor resolves it;
    /// defaults to the requested model.
    model_used: String,
    /// The route of a virtual-model request (ADR 014), set by the handler
    /// after execution; `None` for a foundation model called directly.
    route: Option<String>,
    /// The requested virtual model belongs to one account (ADR 022). Known
    /// from admission on, so a failure before anything is served never
    /// labels a metric with the team-defined id.
    account_model: bool,
    provider: String,
    key_id: Option<String>,
    /// The key's budget group at admission (ADR 009), for usage attribution.
    group_id: Option<String>,
    reservation: Option<Reservation>,
    metadata: Option<RequestMetadata>,
    tokens: TokenMetrics,
    latency: LatencyMetrics,
    usage: Option<UsageLogger>,
    pricing: Arc<CostTable>,
    started: Instant,
    /// End-to-end latency frozen at response time (see
    /// [`mark_completed`](Accounting::mark_completed)); `None` = measure at
    /// [`finish`](Accounting::finish).
    completed: Option<Duration>,
}

impl Accounting {
    /// Parse the request metadata, admit the request against the key's
    /// budget/quotas (when auth is on), and open the accounting record.
    ///
    /// # Errors
    ///
    /// Budget/quota rejections from admission - decided in memory, BEFORE
    /// any upstream call. Metadata problems never error (ADR 002): they are
    /// dropped with a warn + counter.
    pub fn begin(
        state: &AppState,
        headers: &HeaderMap,
        key: Option<&AuthedKey>,
        target: Target<'_>,
        estimated_tokens: u64,
        estimated_cost: f64,
        pricing: Arc<CostTable>,
    ) -> Result<Self, GatewayError> {
        let metadata = match RequestMetadata::extract(headers) {
            MetadataOutcome::Absent => None,
            MetadataOutcome::Valid(meta) => Some(meta),
            MetadataOutcome::Rejected(reason) => {
                // The request itself proceeds normally (ADR 002 rule 4).
                tracing::warn!(reason, "request metadata dropped");
                state.tokens.inc_metadata_rejected();
                None
            }
        };

        let (key_id, group_id, reservation) = match key {
            Some(AuthedKey(entry)) => {
                // Snapshot the group BEFORE admission for the refusal row
                // (no reservation exists to ask on that path); a successful
                // admission re-derives it from the reservation itself, the
                // pool that actually admitted the request (ADR 009).
                let group_id = entry.group_id();
                match entry.admit(
                    now_unix(),
                    i64::try_from(estimated_tokens).unwrap_or(i64::MAX),
                    usd_to_micro(estimated_cost),
                ) {
                    Ok(reservation) => (
                        Some(entry.id().to_owned()),
                        reservation.group_id(),
                        Some(reservation),
                    ),
                    Err(error) => {
                        // The request is refused (402/429) before any upstream
                        // call. Still record a status-only usage-log row so
                        // per-key rejection analytics work, via the same
                        // non-blocking channel as successful requests (never a
                        // synchronous DB write on the request path).
                        Self::log_rejection(
                            state,
                            target,
                            entry.id(),
                            group_id,
                            metadata.as_ref(),
                            error.http_status(),
                        );
                        return Err(error);
                    }
                }
            }
            None => (None, None, None),
        };

        Ok(Self {
            capability: target.capability,
            model: target.model.to_owned(),
            model_used: target.model.to_owned(),
            route: None,
            account_model: target.account_model,
            provider: target.provider.to_owned(),
            key_id,
            group_id,
            reservation,
            metadata,
            tokens: state.tokens.clone(),
            latency: state.latency.clone(),
            usage: state.usage.clone(),
            pricing,
            started: Instant::now(),
            completed: None,
        })
    }

    /// Close the record of an admitted request that failed before anything
    /// was served (every upstream attempt failed or timed out, the chain was
    /// exhausted, or a provider refused the request before any call, e.g. a
    /// `strict` provider's unsupported field): refund the reservation, observe
    /// the end-to-end latency under the error status, and enqueue a
    /// status-only usage row (zero tokens, zero cost, the client-facing
    /// `status`), the same shape as an admission refusal, so `usage_log`
    /// counts these failures too.
    /// Returns `error` so a handler can write
    /// `.await.map_err(|e| accounting.fail(e))?`. Never blocks; idempotent
    /// with respect to the budget (the reservation is taken once).
    pub fn fail(&mut self, error: GatewayError) -> GatewayError {
        // Dropping the reservation refunds it: nothing was consumed.
        drop(self.reservation.take());
        let elapsed = self.completed.unwrap_or_else(|| self.started.elapsed());
        let status = error.http_status();
        // Nothing served the request, so `model_used` is still the requested
        // id. For an account model that id is team-defined and never a label
        // value (ADR 022): the fixed label stands in for it.
        let model_label = if self.account_model {
            crate::account_models::METRIC_LABEL
        } else {
            &self.model_used
        };
        self.latency.observe_request(
            self.capability,
            model_label,
            &self.provider,
            status,
            elapsed.as_secs_f64(),
        );
        let Some(logger) = &self.usage else {
            return error;
        };
        let record = UsageRecord {
            key_id: self.key_id.clone(),
            group_id: self.group_id.clone(),
            model: self.model.clone(),
            model_used: self.model_used.clone(),
            route: self.route.clone(),
            provider: self.provider.clone(),
            capability: self.capability.to_owned(),
            tokens_in: 0,
            tokens_out: 0,
            search_units: None,
            cached_tokens: None,
            reasoning_tokens: None,
            cache_write_tokens: None,
            media_count: 0,
            media_bytes: 0,
            estimated: false,
            cost: 0.0,
            latency_ms: i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX),
            status,
            metadata: self.metadata.as_ref().map(RequestMetadata::to_json),
            ts: now_unix(),
        };
        if !logger.log(record) {
            self.tokens.inc_usage_dropped();
        }
        error
    }

    /// Enqueue a status-only usage-log row for a request refused at admission
    /// (budget/quota). Zero tokens and zero cost - nothing was consumed - the
    /// `status` column (402/429) carries the rejection. Non-blocking: a full
    /// channel drops the row and counts it, exactly like the success path.
    fn log_rejection(
        state: &AppState,
        target: Target<'_>,
        key_id: &str,
        group_id: Option<String>,
        metadata: Option<&RequestMetadata>,
        status: u16,
    ) {
        let Some(logger) = &state.usage else {
            return;
        };
        let record = UsageRecord {
            key_id: Some(key_id.to_owned()),
            group_id,
            model: target.model.to_owned(),
            model_used: target.model.to_owned(),
            route: None,
            provider: target.provider.to_owned(),
            capability: target.capability.to_owned(),
            tokens_in: 0,
            tokens_out: 0,
            search_units: None,
            // Nothing was served, so there is no breakdown to record.
            cached_tokens: None,
            reasoning_tokens: None,
            cache_write_tokens: None,
            media_count: 0,
            media_bytes: 0,
            estimated: false,
            cost: 0.0,
            latency_ms: 0,
            status,
            metadata: metadata.map(RequestMetadata::to_json),
            ts: now_unix(),
        };
        if !logger.log(record) {
            state.tokens.inc_usage_dropped();
        }
    }

    /// Freeze the request's end-to-end latency NOW. Called by a handler that
    /// defers [`finish`](Accounting::finish) to a background task (opt-in
    /// accurate token refinement, ADR 003), so the latency histogram and
    /// `usage_log.latency_ms` measure the request the client saw, not the
    /// deferred refinement.
    pub fn mark_completed(&mut self) {
        self.completed = Some(self.started.elapsed());
    }

    /// The shared price table (for computing the outcome's cost).
    #[must_use]
    pub fn pricing(&self) -> &CostTable {
        &self.pricing
    }

    /// Record which provider/model actually served the request (M6): a fallback
    /// may differ from the primary. Drives the token-metric `model`/`provider`
    /// labels, the cost model and `usage_log.model_used`.
    pub fn served_by(&mut self, model_used: &str, provider: &str) {
        model_used.clone_into(&mut self.model_used);
        provider.clone_into(&mut self.provider);
    }

    /// Record the route the request took through a virtual model (ADR 014).
    /// `None` for a foundation model called directly. `account_model` marks a
    /// virtual model owned by one account (ADR 022): its id is never a
    /// Prometheus label value.
    pub fn set_route(&mut self, route: Option<&str>, account_model: bool) {
        self.route = route.map(str::to_owned);
        self.account_model = account_model;
    }

    /// The model that served the request (for the caller's cost calculation).
    #[must_use]
    pub fn model_used(&self) -> &str {
        &self.model_used
    }

    /// Emit the upstream-reported token breakdown to Prometheus, one sample per
    /// reported kind (issue #99). A `None` (absent) kind adds nothing and a
    /// zero count is a no-op inside `add_token_breakdown` - never a fabricated
    /// series (ADR 003).
    fn record_token_breakdown(&self, breakdown: &TokenBreakdown, values: &[&str]) {
        for (kind, count) in [
            (BreakdownKind::Cached, breakdown.cached_tokens),
            (BreakdownKind::Reasoning, breakdown.reasoning_tokens),
            (BreakdownKind::CacheWrite, breakdown.cache_write_tokens),
        ] {
            if let Some(count) = count {
                self.tokens.add_token_breakdown(
                    &BreakdownSample {
                        capability: self.capability,
                        model: &self.model_used,
                        provider: &self.provider,
                        kind,
                    },
                    values,
                    count,
                );
            }
        }
    }

    /// Close the record: settle the budget reservation at the real cost,
    /// bump the Prometheus counters and enqueue the usage-log entry. Never
    /// fails and never blocks (ADR 003 hot-path rule).
    pub fn finish(mut self, outcome: &Outcome) {
        if let Some(reservation) = self.reservation.take() {
            // Settle both dimensions to the real usage: the budget to the real
            // cost, the TPM window to the real token count, and the billing
            // units to the in/out split with the estimate flag (contract v2).
            reservation.settle_usage(SettledUsage {
                cost_micro: usd_to_micro(outcome.cost),
                tokens_in: i64::try_from(outcome.tokens_in).unwrap_or(i64::MAX),
                tokens_out: i64::try_from(outcome.tokens_out).unwrap_or(i64::MAX),
                estimated: outcome.estimated,
                billable: outcome.billable,
            });
        }

        // One clock read closes the record: the log event, the histogram and
        // `usage_log.latency_ms` all report the same measurement. Streaming
        // finishes when the stream ends, so this covers the full stream. A
        // handler that deferred this close to a background refinement task
        // froze the latency at response time via `mark_completed`.
        let elapsed = self.completed.unwrap_or_else(|| self.started.elapsed());
        let metadata_json = self.metadata.as_ref().map(RequestMetadata::to_json);
        // A team (BYOK) key paid the provider: no platform cost is recorded
        // (usage log line, usage_log row); the tokens still are.
        let cost = if outcome.billable { outcome.cost } else { 0.0 };

        // ADR 002 sink 1, log half: the full metadata rides the structured
        // usage event (labels only - never prompt or response content).
        tracing::debug!(
            target: "lumen::usage",
            capability = self.capability,
            model = %self.model,
            model_used = %self.model_used,
            route = self.route.as_deref().unwrap_or("-"),
            provider = %self.provider,
            key_id = self.key_id.as_deref().unwrap_or("-"),
            tokens_in = outcome.tokens_in,
            tokens_out = outcome.tokens_out,
            media_count = outcome.media.count,
            media_bytes = outcome.media.bytes,
            estimated = outcome.estimated,
            cost,
            latency_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
            status = outcome.status,
            metadata = metadata_json.as_deref().unwrap_or("{}"),
            "request usage"
        );

        // End-to-end latency attributed to the model/provider that actually
        // served the request - the analytics counterpart of the HTTP-level
        // histogram, which for streams only sees time-to-headers.
        self.latency.observe_request(
            self.capability,
            &self.model_used,
            &self.provider,
            outcome.status,
            elapsed.as_secs_f64(),
        );

        let allowlist = self.tokens.metadata_labels();
        let owned_values = match &self.metadata {
            Some(meta) => meta.label_values(allowlist),
            None => crate::metadata::empty_label_values(allowlist),
        };
        let values: Vec<&str> = owned_values
            .iter()
            .map(std::convert::AsRef::as_ref)
            .collect();

        // Metrics attribute tokens to the model/provider that actually served
        // the request (== requested unless a fallback fired).
        self.tokens.add_tokens(
            &TokenSample {
                capability: self.capability,
                model: &self.model_used,
                provider: &self.provider,
                direction: Direction::Input,
                estimated: outcome.estimated,
            },
            &values,
            outcome.tokens_in,
        );
        self.tokens.add_tokens(
            &TokenSample {
                capability: self.capability,
                model: &self.model_used,
                provider: &self.provider,
                direction: Direction::Output,
                estimated: outcome.estimated,
            },
            &values,
            outcome.tokens_out,
        );
        if let Some(units) = outcome.search_units {
            self.tokens
                .add_search_units(&self.model_used, &self.provider, &values, units);
        }
        self.record_token_breakdown(&outcome.breakdown, &values);
        // M9: media count + decoded bytes, one Prometheus sample per top-level
        // media type, attributed to the served model/provider.
        for ty in &outcome.media.by_type {
            self.tokens.add_media(
                &lumen_telemetry::tokens::MediaSample {
                    capability: self.capability,
                    model: &self.model_used,
                    provider: &self.provider,
                    media_type: &ty.media_type,
                },
                &values,
                ty.count,
                ty.bytes,
            );
        }

        if self.route.is_some() {
            let label = if self.account_model {
                crate::account_models::METRIC_LABEL
            } else {
                &self.model
            };
            self.tokens.inc_virtual_request(label, &self.model_used);
        }
        self.enqueue_usage(outcome, cost, elapsed, metadata_json);
    }

    /// Build and enqueue the usage-log row for a finished request. Non-blocking
    /// `try_send`; a full channel drops the row and counts it (§5.3).
    fn enqueue_usage(
        &self,
        outcome: &Outcome,
        cost: f64,
        elapsed: std::time::Duration,
        metadata_json: Option<String>,
    ) {
        let Some(logger) = &self.usage else {
            return;
        };
        let record = UsageRecord {
            key_id: self.key_id.clone(),
            group_id: self.group_id.clone(),
            model: self.model.clone(),
            model_used: self.model_used.clone(),
            route: self.route.clone(),
            provider: self.provider.clone(),
            capability: self.capability.to_owned(),
            tokens_in: i64::try_from(outcome.tokens_in).unwrap_or(i64::MAX),
            tokens_out: i64::try_from(outcome.tokens_out).unwrap_or(i64::MAX),
            search_units: outcome
                .search_units
                .map(|u| i64::try_from(u).unwrap_or(i64::MAX)),
            cached_tokens: TokenBreakdown::to_i64(outcome.breakdown.cached_tokens),
            reasoning_tokens: TokenBreakdown::to_i64(outcome.breakdown.reasoning_tokens),
            cache_write_tokens: TokenBreakdown::to_i64(outcome.breakdown.cache_write_tokens),
            media_count: i64::try_from(outcome.media.count).unwrap_or(i64::MAX),
            media_bytes: i64::try_from(outcome.media.bytes).unwrap_or(i64::MAX),
            estimated: outcome.estimated,
            cost,
            latency_ms: i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX),
            status: outcome.status,
            metadata: metadata_json,
            ts: now_unix(),
        };
        if !logger.log(record) {
            self.tokens.inc_usage_dropped();
        }
    }
}

/// Streaming accounting: sniffs the forwarded SSE bytes for the final usage
/// chunk and closes the [`Accounting`] when the stream ends - including on
/// client disconnect (via `Drop`, settled as 499 / client-cancelled), where
/// whatever was observed so far is settled instead of refunding tokens the
/// upstream already produced.
pub struct StreamAccounting {
    accounting: Option<Accounting>,
    sniffer: UsageSniffer,
    estimated_input: u64,
    billable: bool,
}

impl StreamAccounting {
    /// Wrap an open accounting record around a streaming response.
    /// `billable` is `false` when a team (BYOK) key serves the stream.
    #[must_use]
    pub fn new(accounting: Accounting, estimated_input: u64, billable: bool) -> Self {
        Self {
            accounting: Some(accounting),
            sniffer: UsageSniffer::default(),
            estimated_input,
            billable,
        }
    }

    /// Feed one forwarded frame.
    pub fn scan(&mut self, frame: &[u8]) {
        self.sniffer.scan(frame);
    }

    /// Close the record with the terminal outcome of the stream: 200 for a
    /// clean end, the gateway error's status (502/504/…) when the stream was
    /// cut short by an in-band error frame, 499 when the client disconnected
    /// mid-stream (via `Drop`) - so `usage_log.status` reflects what actually
    /// happened, not the initial response headers. Idempotent.
    pub fn finalize_with_status(&mut self, status: u16) {
        let Some(accounting) = self.accounting.take() else {
            return;
        };
        let (tokens_in, tokens_out, estimated) = self.sniffer.result(self.estimated_input);
        let breakdown = self.sniffer.breakdown();
        // Bill at the model that actually served the stream (a fallback may
        // differ from the requested model) - consistent with the non-streaming,
        // embed and rerank paths.
        let cost = accounting.pricing().token_cost_with_cache(
            accounting.model_used(),
            tokens_in,
            tokens_out,
            breakdown.cached_tokens,
            breakdown.cache_write_tokens,
        );
        accounting.finish(&Outcome {
            tokens_in,
            tokens_out,
            estimated,
            search_units: None,
            breakdown,
            media: lumen_core::MediaUsage::default(),
            cost,
            status,
            billable: self.billable,
        });
    }
}

impl Drop for StreamAccounting {
    /// The safety net for streams dropped before their terminal event. Every
    /// clean end and in-band error settles explicitly first (idempotent), so
    /// reaching here with an open record means the body was dropped
    /// mid-stream - a client disconnect (or, rarely, server shutdown).
    /// Settled as 499 / client-cancelled (issue #11): never a fake 200
    /// success, never an internal 500.
    fn drop(&mut self) {
        self.finalize_with_status(GatewayError::ClientCancelled.http_status());
    }
}

/// Maximum retained line length; SSE data lines beyond this are skipped (the
/// stream itself is untouched - we only lose the ability to read its usage).
const MAX_SNIFFED_LINE: usize = 256 * 1024;

/// Scans forwarded SSE bytes, line by line, retaining ONLY the latest valid
/// top-level usage object plus a frame count - bounded state, no response
/// accumulation (ADR 004), and serde only on the rare candidate lines (those
/// with a usage object), through a probe that builds nothing but the counts.
#[derive(Debug, Default)]
struct UsageSniffer {
    partial: Vec<u8>,
    discarding: bool,
    /// `(prompt_tokens, completion_tokens)` from the last frame carrying a
    /// genuine top-level `usage` object.
    upstream_usage: Option<(u64, u64)>,
    /// The token breakdown (cached / reasoning / cache-write) from that same
    /// frame (issue #99). Absent until a usage chunk carries it.
    upstream_breakdown: TokenBreakdown,
    data_frames: u64,
}

impl UsageSniffer {
    fn scan(&mut self, mut chunk: &[u8]) {
        while let Some(newline) = chunk.iter().position(|&b| b == b'\n') {
            if self.discarding {
                // An oversized line just ended: resume normal scanning.
                self.discarding = false;
                self.partial.clear();
            } else {
                self.push_bytes(&chunk[..newline]);
                self.finish_line();
            }
            chunk = &chunk[newline + 1..];
        }
        if !self.discarding {
            self.push_bytes(chunk);
        }
    }

    fn push_bytes(&mut self, bytes: &[u8]) {
        if self.partial.len().saturating_add(bytes.len()) > MAX_SNIFFED_LINE {
            self.partial.clear();
            self.discarding = true;
        } else {
            self.partial.extend_from_slice(bytes);
        }
    }

    fn finish_line(&mut self) {
        let line: &[u8] = if self.partial.last() == Some(&b'\r') {
            &self.partial[..self.partial.len() - 1]
        } else {
            &self.partial
        };
        if let Some(payload) = line.strip_prefix(b"data:") {
            let payload = if payload.first() == Some(&b' ') {
                &payload[1..]
            } else {
                payload
            };
            if payload != b"[DONE]" && !payload.is_empty() {
                self.data_frames += 1;
                // serde runs only on candidate lines (usually exactly one
                // per stream): a byte check first rules out every line with
                // no usage object, `"usage":null` included (ADR 004).
                if has_usage_object(payload) {
                    if let Some(parsed) = parse_usage(payload) {
                        self.upstream_usage = Some((parsed.prompt, parsed.completion));
                        self.upstream_breakdown = parsed.breakdown;
                    }
                }
            }
        }
        self.partial.clear();
    }

    /// `(tokens_in, tokens_out, estimated)`. Upstream usage from the last
    /// usage-bearing chunk wins; otherwise the pre-computed input estimate
    /// and the data-frame count (streaming deltas are roughly one token
    /// each) - honestly flagged estimated, never a silent zero.
    fn result(&self, estimated_input: u64) -> (u64, u64, bool) {
        match self.upstream_usage {
            Some((prompt, completion)) => (prompt, completion, false),
            None => (estimated_input, self.data_frames, true),
        }
    }

    /// The upstream-reported token breakdown from the last usage chunk (issue
    /// #99). Empty (all `None`) when no chunk carried one, or when usage was
    /// estimated (no upstream chunk seen) - a breakdown is only ever an
    /// upstream fact, never derived.
    fn breakdown(&self) -> TokenBreakdown {
        if self.upstream_usage.is_some() {
            self.upstream_breakdown
        } else {
            TokenBreakdown::default()
        }
    }
}

/// A top-level `usage` object parsed from one SSE payload (issue #99).
struct ParsedUsage {
    prompt: u64,
    completion: u64,
    breakdown: TokenBreakdown,
}

/// Extract prompt/completion counts and the OpenAI-shaped token breakdown from
/// one SSE payload iff it carries a genuine top-level `usage` object with at
/// least one non-zero count (an all-zero object is an upstream that reported
/// nothing, never measured usage). The breakdown reads the nested
/// `prompt_tokens_details` (`cached_tokens`, `cache_creation_tokens`) and
/// `completion_tokens_details` (`reasoning_tokens`); absent keys stay `None`,
/// never a fabricated zero.
///
/// The payload is read through [`UsageProbe`], which keeps the usage counts
/// and skips everything else (choices, deltas, content) without building it.
fn parse_usage(payload: &[u8]) -> Option<ParsedUsage> {
    // Read through `Lenient`: a derived struct also deserializes from a JSON
    // array (fields by position), and a chunk that is not an object carries
    // no usage.
    let Lenient(UsageProbe {
        usage: Lenient(usage),
    }) = serde_json::from_slice::<Lenient<UsageProbe>>(payload).ok()?;
    let (prompt, completion) = (usage.prompt_tokens.0, usage.completion_tokens.0);
    // No count at all, or nothing but zeros: the upstream reported nothing
    // (ADR 003). The caller then settles on the flagged estimate, exactly as
    // the non-streaming path does.
    if prompt.unwrap_or(0) == 0 && completion.unwrap_or(0) == 0 {
        return None;
    }
    let breakdown = TokenBreakdown {
        cached_tokens: usage.prompt_tokens_details.0.cached_tokens.0,
        cache_write_tokens: usage.prompt_tokens_details.0.cache_creation_tokens.0,
        reasoning_tokens: usage.completion_tokens_details.0.reasoning_tokens.0,
    };
    Some(ParsedUsage {
        prompt: prompt.unwrap_or(0),
        completion: completion.unwrap_or(0),
        breakdown,
    })
}

/// The part of a streamed chunk the sniffer reads: its top-level `usage`.
/// Every other field is skipped by serde without being built.
#[derive(Deserialize, Default)]
struct UsageProbe {
    #[serde(default)]
    usage: Lenient<UsageCounts>,
}

/// The counts of a `usage` object.
#[derive(Deserialize, Default)]
#[serde(default)]
struct UsageCounts {
    prompt_tokens: Count,
    completion_tokens: Count,
    prompt_tokens_details: Lenient<PromptDetails>,
    completion_tokens_details: Lenient<CompletionDetails>,
}

/// The counts read from `usage.prompt_tokens_details`.
#[derive(Deserialize, Default)]
#[serde(default)]
struct PromptDetails {
    cached_tokens: Count,
    cache_creation_tokens: Count,
}

/// The counts read from `usage.completion_tokens_details`.
#[derive(Deserialize, Default)]
#[serde(default)]
struct CompletionDetails {
    reasoning_tokens: Count,
}

/// A token count: `Some` for a non-negative JSON integer, `None` for any
/// other value (`null`, a float, a string, ...). An odd field never fails
/// the probe, so it never costs the stream its upstream usage.
#[derive(Default)]
struct Count(Option<u64>);

impl<'de> Deserialize<'de> for Count {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct CountVisitor;
        impl<'de> Visitor<'de> for CountVisitor {
            type Value = Count;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_u64<E>(self, v: u64) -> Result<Count, E> {
                Ok(Count(Some(v)))
            }
            fn visit_i64<E>(self, v: i64) -> Result<Count, E> {
                Ok(Count(u64::try_from(v).ok()))
            }
            fn visit_f64<E>(self, _: f64) -> Result<Count, E> {
                Ok(Count(None))
            }
            fn visit_bool<E>(self, _: bool) -> Result<Count, E> {
                Ok(Count(None))
            }
            fn visit_str<E>(self, _: &str) -> Result<Count, E> {
                Ok(Count(None))
            }
            fn visit_unit<E>(self) -> Result<Count, E> {
                Ok(Count(None))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Count, A::Error> {
                skip_seq(seq).map(|()| Count(None))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Count, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(Count(None))
            }
        }
        deserializer.deserialize_any(CountVisitor)
    }
}

/// `T` read from a JSON object; any other value (`null`, a string, an
/// array, ...) reads as `T::default()` instead of failing the probe.
#[derive(Default)]
struct Lenient<T>(T);

impl<'de, T: Deserialize<'de> + Default> Deserialize<'de> for Lenient<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct LenientVisitor<T>(std::marker::PhantomData<T>);
        impl<'de, T: Deserialize<'de> + Default> Visitor<'de> for LenientVisitor<T> {
            type Value = Lenient<T>;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Lenient<T>, A::Error> {
                T::deserialize(MapAccessDeserializer::new(map)).map(Lenient)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Lenient<T>, A::Error> {
                skip_seq(seq).map(|()| Lenient(T::default()))
            }
            fn visit_u64<E>(self, _: u64) -> Result<Lenient<T>, E> {
                Ok(Lenient(T::default()))
            }
            fn visit_i64<E>(self, _: i64) -> Result<Lenient<T>, E> {
                Ok(Lenient(T::default()))
            }
            fn visit_f64<E>(self, _: f64) -> Result<Lenient<T>, E> {
                Ok(Lenient(T::default()))
            }
            fn visit_bool<E>(self, _: bool) -> Result<Lenient<T>, E> {
                Ok(Lenient(T::default()))
            }
            fn visit_str<E>(self, _: &str) -> Result<Lenient<T>, E> {
                Ok(Lenient(T::default()))
            }
            fn visit_unit<E>(self) -> Result<Lenient<T>, E> {
                Ok(Lenient(T::default()))
            }
        }
        deserializer.deserialize_any(LenientVisitor(std::marker::PhantomData))
    }
}

/// Consume the rest of a JSON array without building it.
fn skip_seq<'de, A: SeqAccess<'de>>(mut seq: A) -> Result<(), A::Error> {
    while seq.next_element::<IgnoredAny>()?.is_some() {}
    Ok(())
}

/// Whether `payload` may hold a `usage` object: a `"usage"` key whose value
/// opens with `{`. A byte scan, no parsing.
///
/// This is what keeps serde off the content chunks (ADR 004): with
/// `include_usage` on, OpenAI sends `"usage":null` on every one of them. A
/// `"usage"` written by the model sits inside a JSON string, where its
/// quotes are escaped, so it never reads as a key here.
fn has_usage_object(payload: &[u8]) -> bool {
    const KEY: &[u8] = b"\"usage\"";
    let mut rest = payload;
    while let Some(at) = rest.windows(KEY.len()).position(|w| w == KEY) {
        rest = &rest[at + KEY.len()..];
        if let Some(value) = rest.trim_ascii_start().strip_prefix(b":") {
            if value.trim_ascii_start().first() == Some(&b'{') {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use lumen_telemetry::Metrics;

    /// A minimal open accounting record wired to a fresh registry, so tests
    /// can observe exactly what closing it records.
    fn open_accounting(metrics: &Metrics) -> Accounting {
        let tokens = TokenMetrics::register(metrics, &[]).expect("register token metrics");
        let latency = LatencyMetrics::register(metrics).expect("register latency metrics");
        Accounting {
            capability: "chat",
            model: "gpt".to_owned(),
            model_used: "gpt".to_owned(),
            route: None,
            account_model: false,
            provider: "openai".to_owned(),
            key_id: None,
            group_id: None,
            reservation: None,
            metadata: None,
            tokens,
            latency,
            usage: None,
            pricing: Arc::new(CostTable::default()),
            started: Instant::now(),
            completed: None,
        }
    }

    // Issue #11: the Drop safety net fires exactly when the body stream was
    // dropped BEFORE its terminal event (clean ends and in-band errors all
    // settle explicitly first) - i.e. a mid-stream client disconnect. That
    // must be recorded as 499 / client-cancelled, never as a fake 200
    // success and never as an internal 500.
    #[test]
    fn dropping_an_unfinished_stream_settles_as_a_499_client_cancel() {
        let metrics = Metrics::new();
        let mut stream = StreamAccounting::new(open_accounting(&metrics), 7, true);
        stream.scan(b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n");
        drop(stream);

        let out = metrics.encode_text();
        let line = out
            .lines()
            .find(|l| l.starts_with("lumen_request_duration_seconds_count"))
            .unwrap_or_else(|| panic!("no request duration sample:\n{out}"));
        assert!(line.contains(r#"status="499""#), "{line}");
        assert!(!out.contains(r#"status="200""#), "{out}");
        assert!(!out.contains(r#"status="500""#), "{out}");
    }

    // An explicitly settled stream (clean end or in-band error) must be
    // untouched by the Drop safety net: finalize_with_status is idempotent.
    #[test]
    fn explicit_settlement_wins_over_the_drop_safety_net() {
        let metrics = Metrics::new();
        let mut stream = StreamAccounting::new(open_accounting(&metrics), 7, true);
        stream.finalize_with_status(200);
        drop(stream);

        let out = metrics.encode_text();
        assert!(out.contains(r#"status="200""#), "{out}");
        assert!(!out.contains(r#"status="499""#), "{out}");
    }

    // ADR 022: a request to an account virtual model that fails before any
    // target served it has only the team-chosen id to name its model. That
    // id must not become a label value.
    #[test]
    fn a_failed_account_model_request_is_labelled_account() {
        let metrics = Metrics::new();
        let mut accounting = open_accounting(&metrics);
        accounting.model = "team/secret-bot".to_owned();
        accounting.model_used = "team/secret-bot".to_owned();
        accounting.account_model = true;
        let _ = accounting.fail(GatewayError::UpstreamUnavailable {
            provider: "openai".to_owned(),
        });

        let out = metrics.encode_text();
        assert!(!out.contains("team/secret-bot"), "{out}");
        let line = out
            .lines()
            .find(|l| l.starts_with("lumen_request_duration_seconds_count"))
            .unwrap_or_else(|| panic!("no request duration sample:\n{out}"));
        assert!(line.contains(r#"model="account""#), "{line}");
    }

    // A platform model (or a foundation model) keeps its own id on failure.
    #[test]
    fn a_failed_platform_model_request_keeps_its_id() {
        let metrics = Metrics::new();
        let mut accounting = open_accounting(&metrics);
        let _ = accounting.fail(GatewayError::UpstreamUnavailable {
            provider: "openai".to_owned(),
        });
        let out = metrics.encode_text();
        assert!(out.contains(r#"model="gpt""#), "{out}");
    }

    #[test]
    fn sniffer_reads_usage_from_the_final_chunk() {
        let mut s = UsageSniffer::default();
        s.scan(b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n");
        s.scan(
            b"data: {\"choices\":[],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":34}}\n\n",
        );
        s.scan(b"data: [DONE]\n\n");
        assert_eq!(s.result(99), (12, 34, false));
        // No breakdown reported: it stays absent (issue #99).
        let b = s.breakdown();
        assert_eq!(b.cached_tokens, None);
        assert_eq!(b.reasoning_tokens, None);
        assert_eq!(b.cache_write_tokens, None);
    }

    #[test]
    fn sniffer_extracts_the_token_breakdown_from_the_final_chunk() {
        let mut s = UsageSniffer::default();
        s.scan(
            b"data: {\"choices\":[],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":40,\
              \"prompt_tokens_details\":{\"cached_tokens\":64,\"cache_creation_tokens\":8},\
              \"completion_tokens_details\":{\"reasoning_tokens\":30}}}\n\n",
        );
        s.scan(b"data: [DONE]\n\n");
        assert_eq!(s.result(99), (100, 40, false));
        let b = s.breakdown();
        assert_eq!(b.cached_tokens, Some(64));
        assert_eq!(b.cache_write_tokens, Some(8));
        assert_eq!(b.reasoning_tokens, Some(30));
    }

    #[test]
    fn estimated_stream_reports_no_breakdown() {
        // No upstream usage chunk: usage is estimated, and a breakdown (an
        // upstream fact) is never derived.
        let mut s = UsageSniffer::default();
        s.scan(b"data: {\"choices\":[{\"delta\":{\"content\":\"a\"}}]}\n\n");
        assert_eq!(s.result(10), (10, 1, true));
        assert_eq!(s.breakdown().cached_tokens, None);
    }

    #[test]
    fn finishing_with_a_breakdown_emits_prometheus_kind_series() {
        let metrics = Metrics::new();
        let accounting = open_accounting(&metrics);
        accounting.finish(&Outcome {
            tokens_in: 100,
            tokens_out: 40,
            estimated: false,
            search_units: None,
            breakdown: TokenBreakdown {
                cached_tokens: Some(64),
                reasoning_tokens: Some(30),
                cache_write_tokens: None,
            },
            media: lumen_core::MediaUsage::default(),
            cost: 0.0,
            status: 200,
            billable: true,
        });
        let out = metrics.encode_text();
        assert!(out.contains("lumen_token_breakdown_total"), "{out}");
        assert!(out.contains(r#"kind="cached""#), "{out}");
        assert!(out.contains(r#"kind="reasoning""#), "{out}");
        // An absent kind never creates a series (ADR 003).
        assert!(!out.contains(r#"kind="cache_write""#), "{out}");
    }

    #[test]
    fn sniffer_survives_frames_split_mid_line() {
        let mut s = UsageSniffer::default();
        s.scan(b"data: {\"usage\":{\"prompt_tok");
        s.scan(b"ens\":7,\"completion_tokens\":3}}\n\ndata: [DONE]\n\n");
        assert_eq!(s.result(99), (7, 3, false));
    }

    #[test]
    fn missing_usage_falls_back_to_estimates() {
        let mut s = UsageSniffer::default();
        s.scan(b"data: {\"choices\":[{\"delta\":{\"content\":\"a\"}}]}\n\n");
        s.scan(b"data: {\"choices\":[{\"delta\":{\"content\":\"b\"}}]}\n\n");
        s.scan(b"data: [DONE]\n\n");
        // 2 data frames ≈ 2 output tokens; input from the request estimate.
        assert_eq!(s.result(42), (42, 2, true));
    }

    #[test]
    fn spoofed_usage_in_content_is_overridden_by_the_real_final_chunk() {
        let mut s = UsageSniffer::default();
        // Model content mentions "usage" - retained, but the real final
        // usage chunk arrives later and wins (last occurrence).
        s.scan(b"data: {\"choices\":[{\"delta\":{\"content\":\"\\\"usage\\\" is fun\"}}]}\n\n");
        s.scan(b"data: {\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":6}}\n\n");
        assert_eq!(s.result(99), (5, 6, false));
    }

    #[test]
    fn content_frame_mentioning_usage_after_the_real_chunk_does_not_degrade_it() {
        // Translated providers may emit the usage chunk before message_stop;
        // a later content-ish frame containing the text "usage" must not
        // shadow the real counts back into an estimate.
        let mut s = UsageSniffer::default();
        s.scan(b"data: {\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":6}}\n\n");
        s.scan(b"data: {\"choices\":[{\"delta\":{\"content\":\"my \\\"usage\\\" story\"}}]}\n\n");
        s.scan(b"data: [DONE]\n\n");
        assert_eq!(s.result(99), (5, 6, false));
    }

    #[test]
    fn usage_null_is_not_upstream_usage() {
        let mut s = UsageSniffer::default();
        s.scan(b"data: {\"choices\":[],\"usage\":null}\n\n");
        assert_eq!(s.result(10), (10, 1, true));
    }

    // ADR 003: an upstream that sends a usage object full of zeros reported
    // nothing. The stream settles on the flagged estimate, like the
    // non-streaming path, never on an unflagged zero.
    #[test]
    fn all_zero_usage_is_not_upstream_usage() {
        let mut s = UsageSniffer::default();
        s.scan(b"data: {\"choices\":[{\"delta\":{\"content\":\"a\"}}]}\n\n");
        s.scan(
            b"data: {\"choices\":[],\"usage\":{\"prompt_tokens\":0,\"completion_tokens\":0,\
              \"total_tokens\":0}}\n\n",
        );
        s.scan(b"data: [DONE]\n\n");
        assert_eq!(s.result(10), (10, 2, true));
        assert_eq!(s.breakdown().cached_tokens, None);
    }

    #[test]
    fn all_zero_usage_does_not_erase_real_usage_seen_earlier() {
        let mut s = UsageSniffer::default();
        s.scan(b"data: {\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":6}}\n\n");
        s.scan(b"data: {\"usage\":{\"prompt_tokens\":0,\"completion_tokens\":0}}\n\n");
        assert_eq!(s.result(99), (5, 6, false));
    }

    // ADR 004: with `include_usage` on, OpenAI puts `"usage":null` on every
    // content chunk. Those lines are ruled out on bytes alone, before serde.
    #[test]
    fn only_a_usage_object_makes_a_line_a_candidate() {
        assert!(!has_usage_object(br#"{"choices":[],"usage":null}"#));
        assert!(!has_usage_object(br#"{"choices":[], "usage" : null }"#));
        assert!(!has_usage_object(
            br#"{"choices":[{"delta":{"content":"hi"}}]}"#
        ));
        // The model writing about "usage": escaped inside a JSON string.
        assert!(!has_usage_object(
            br#"{"choices":[{"delta":{"content":"\"usage\":{"}}],"usage":null}"#
        ));
        // A string value that reads "usage" is not the key.
        assert!(!has_usage_object(br#"{"kind":"usage","usage":null}"#));
        assert!(has_usage_object(br#"{"usage":{"prompt_tokens":1}}"#));
        assert!(has_usage_object(b"{\"usage\" :\t{ \"prompt_tokens\":1}}"));
        assert!(has_usage_object(
            br#"{"kind":"usage","usage":{"prompt_tokens":1}}"#
        ));
    }

    #[test]
    fn a_null_usage_chunk_still_counts_as_a_frame() {
        let mut s = UsageSniffer::default();
        s.scan(b"data: {\"choices\":[{\"delta\":{\"content\":\"a\"}}],\"usage\":null}\n\n");
        assert_eq!(s.result(10), (10, 1, true));
    }

    #[test]
    fn usage_is_read_from_a_chunk_that_also_carries_content() {
        // Some upstreams report running usage on every chunk.
        let mut s = UsageSniffer::default();
        s.scan(
            b"data: {\"id\":\"c\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\",\
              \"tool_calls\":[{\"function\":{\"arguments\":\"{}\"}}]}}],\
              \"usage\":{\"prompt_tokens\":9,\"completion_tokens\":2,\"total_tokens\":11}}\n\n",
        );
        assert_eq!(s.result(99), (9, 2, false));
    }

    #[test]
    fn odd_usage_fields_read_as_absent_without_losing_the_counts() {
        let mut s = UsageSniffer::default();
        s.scan(
            b"data: {\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":6,\
              \"total_tokens\":\"eleven\",\"prompt_tokens_details\":null,\
              \"completion_tokens_details\":[1,2],\"extra\":{\"a\":[{}]}}}\n\n",
        );
        assert_eq!(s.result(99), (5, 6, false));
        let b = s.breakdown();
        assert_eq!(b.cached_tokens, None);
        assert_eq!(b.reasoning_tokens, None);

        // A count that is not a non-negative integer is absent, not an error.
        let mut s = UsageSniffer::default();
        s.scan(
            b"data: {\"usage\":{\"prompt_tokens\":7.5,\"completion_tokens\":3,\
              \"prompt_tokens_details\":{\"cached_tokens\":-1,\"audio_tokens\":0},\
              \"completion_tokens_details\":{\"reasoning_tokens\":2}}}\n\n",
        );
        assert_eq!(s.result(99), (0, 3, false));
        let b = s.breakdown();
        assert_eq!(b.cached_tokens, None);
        assert_eq!(b.reasoning_tokens, Some(2));
    }

    #[test]
    fn a_usage_that_is_not_an_object_is_not_upstream_usage() {
        let mut s = UsageSniffer::default();
        s.scan(b"data: {\"usage\":\"{\"}\n\n");
        s.scan(b"data: {\"usage\":[{\"prompt_tokens\":5}]}\n\n");
        assert_eq!(s.result(10), (10, 2, true));
    }

    #[test]
    fn a_chunk_that_is_not_an_object_is_not_upstream_usage() {
        // serde reads a derived struct from an array too (fields by
        // position): the first item must not be taken for the usage.
        let mut s = UsageSniffer::default();
        s.scan(b"data: [{\"prompt_tokens\":5,\"completion_tokens\":3,\"usage\":{}}]\n\n");
        assert_eq!(s.result(10), (10, 1, true));
    }

    #[test]
    fn oversized_lines_are_skipped_without_breaking_later_lines() {
        let mut s = UsageSniffer::default();
        let huge = vec![b'x'; MAX_SNIFFED_LINE + 10];
        s.scan(b"data: ");
        s.scan(&huge);
        s.scan(b"\n");
        s.scan(b"data: {\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":2}}\n");
        assert_eq!(s.result(9), (1, 2, false));
    }

    #[test]
    fn done_and_comment_lines_do_not_count_as_frames() {
        let mut s = UsageSniffer::default();
        s.scan(b": ping\n\ndata: [DONE]\n\n");
        assert_eq!(s.result(4), (4, 0, true));
    }
}
