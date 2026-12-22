//! The resilience execution layer (M6, ADR 005).
//!
//! [`execute`] runs one capability call across a resolved fallback **chain**
//! (the attempts a virtual model decided, ADR 014), applying - per
//! link - the circuit-breaker gate, a first-token timeout on each attempt, and
//! the retry loop; and - across links - fallback when a link is exhausted or
//! its breaker is open. Fallback follows each link's [`Escape`s](crate::triggers::Escape)
//! (ADR 014): the first escape whose triggers match the failure names the next
//! link to try, and a failure no escape matches is returned as is. A plain
//! chain is built with [`linear_escapes`](crate::triggers::linear_escapes),
//! which reproduces the ADR 005 behaviour. The whole call is bounded by the total timeout. It is
//! generic over a closure that performs the actual typed call for a given link
//! index, so one implementation serves chat (streaming *open* and non-streaming),
//! embeddings and reranking alike.
//!
//! Streaming reuses this unchanged: the closure *opens* the upstream byte
//! stream and then peeks its first frame (ADR 005, 2026-07-15 amendment), so a
//! retry/fallback can happen right up to - but not past - the first *content
//! frame* reaching the client (spec 6.1/6.2). A peek failure (first frame is an
//! upstream error, or the stream ends before any content frame) returns an
//! `Err` from the closure, so it is retried, failed over and charged to the
//! breaker exactly like an open failure. Once a content frame is forwarded, the
//! caller's frame guards own the rest and never retry.

use std::future::Future;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use lumen_core::{GatewayError, ProviderError};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::circuit::{Admission, CircuitBreakers, Probe};
use crate::retry::{retry, RetryPolicy};

/// One link of a fallback chain: the metadata the executor keys on. The actual
/// call is supplied by the caller's closure, indexed by position.
#[derive(Debug, Clone)]
pub struct Link {
    /// Provider instance name (breaker key + upstream-error attribution).
    pub provider_name: String,
    /// Client-facing model id (breaker key + `x-lumen-model-used`).
    pub model_id: String,
    /// Where to continue on a failure, innermost first (ADR 014). Empty for
    /// the last link: a failure there is final.
    pub escapes: Vec<crate::triggers::Escape>,
    /// The budget group whose team key pool serves this link (ADR 018), or
    /// `None` for the platform's own key. A scoped link has its own circuit
    /// breaker ([`CircuitBreakers::get_scoped`]), so team and platform
    /// failures never open each other's.
    pub breaker_scope: Option<String>,
    /// This link's provider retry policy (ADR 021), or `None` for
    /// [`ExecConfig::retry`].
    pub retry: Option<RetryPolicy>,
    /// This link's own first-token deadline (its provider's
    /// `first_token_timeout_ms`), or `None` for [`ExecConfig::first_token`].
    /// Per link, like `retry`: a fallback keeps its own provider's deadline
    /// instead of inheriting the primary's.
    pub first_token: Option<Duration>,
}

/// Resilience knobs for one execution.
#[derive(Debug, Clone, Copy)]
pub struct ExecConfig {
    /// Retry policy applied per link.
    pub retry: RetryPolicy,
    /// Whether an attempt whose outcome is unknown (a first-token or read
    /// timeout) is sent again to the same link. Only right while opening a
    /// stream: a whole call that timed out may still be running, and billed,
    /// at the provider, and a second one would take as long (ADR 030). The
    /// fallbacks are tried either way.
    pub retry_timeouts: bool,
    /// Per-attempt first-token deadline (whole call for non-streaming; time to
    /// the opened stream for streaming). A link's own
    /// [`Link::first_token`] takes precedence.
    pub first_token: Duration,
    /// Absolute cap on the whole call (all retries and fallbacks together).
    pub total: Duration,
}

/// A successful execution plus which link actually served it.
#[derive(Debug)]
pub struct Executed<T> {
    /// The successful value.
    pub value: T,
    /// Index of the link that served, so the caller can report its route.
    pub index: usize,
    /// The client-facing model id that served the request (may be a fallback).
    pub model_used: String,
    /// The provider that served it.
    pub provider_used: String,
}

/// Execute `call` across `links` with retries, fallback, circuit breaking and
/// the total timeout.
///
/// `call(i)` must return a *fresh* future performing the call for link `i` each
/// time it is invoked (retries and fallbacks call it again). A first-token
/// timeout wraps each attempt; the total timeout wraps the whole chain.
///
/// # Errors
///
/// The last upstream error encountered (already mapped to a [`GatewayError`]
/// naming the provider), `LM-3013` if the total timeout elapsed (naming the
/// link that was in flight, whose breaker records a failure once the link has
/// been running for its own first-token timeout), `LM-3020` if
/// every remaining link's breaker was open, or the immediate error for a hard
/// client fault (which no fallback can fix).
pub async fn execute<T, F, Fut>(
    links: &[Link],
    breakers: &CircuitBreakers,
    config: &ExecConfig,
    cancel: &CancellationToken,
    mut call: F,
) -> Result<Executed<T>, GatewayError>
where
    F: FnMut(usize) -> Fut,
    Fut: Future<Output = Result<T, ProviderError>>,
{
    if links.is_empty() {
        return Err(GatewayError::Internal("empty provider chain".to_owned()));
    }

    let deadline = Instant::now() + config.total;
    // The link being called, kept outside the timeout: when it fires the
    // chain future is dropped, and with it any local record of how far it got.
    let in_flight = InFlightSlot::default();
    let chain = run_chain(
        links, breakers, config, cancel, deadline, &in_flight, &mut call,
    );
    if let Ok(result) = tokio::time::timeout_at(deadline, chain).await {
        return result;
    }
    // The whole request outran the total timeout (spec 6.4). The chain only
    // ever waits inside a link's retry loop, so the slot holds the link that
    // was being called (never one skipped on an open circuit), and the error
    // names it. It did not answer in time, which counts against its breaker
    // like any other timeout, but only once it has had its own first-token
    // timeout to answer: a fallback reached moments before the deadline was
    // cut by the links before it, not by its own slowness, so it gets a
    // neutral outcome (which hands back a half-open probe it held).
    let Some(InFlight {
        index,
        since,
        probe,
    }) = in_flight.get()
    else {
        // The deadline fired before any link was called.
        let provider = links
            .first()
            .map_or_else(String::new, |link| link.provider_name.clone());
        return Err(GatewayError::UpstreamTotalTimeout { provider });
    };
    let Some(link) = links.get(index) else {
        return Err(GatewayError::Internal(
            "in-flight link outside the provider chain".to_owned(),
        ));
    };
    let breaker = breakers.get_scoped(
        &link.provider_name,
        link.breaker_scope.as_deref(),
        &link.model_id,
    );
    let now = Instant::now();
    let first_token = link.first_token.unwrap_or(config.first_token);
    if now.saturating_duration_since(since) >= first_token {
        breaker.on_failure(now);
    } else {
        breaker.on_neutral(probe);
    }
    Err(GatewayError::UpstreamTotalTimeout {
        provider: link.provider_name.clone(),
    })
}

/// The link whose call is pending.
#[derive(Debug, Clone, Copy)]
struct InFlight {
    /// Its index in the chain.
    index: usize,
    /// When its first attempt started.
    since: Instant,
    /// The half-open probe this request holds on its breaker, if any.
    probe: Option<Probe>,
}

/// Where the chain records the link in flight for [`execute`] to read after
/// the total timeout dropped the chain future. A mutex (never held across an
/// await) rather than a `Cell`, so the execution future stays `Send`.
#[derive(Debug, Default)]
struct InFlightSlot(Mutex<Option<InFlight>>);

impl InFlightSlot {
    fn set(&self, in_flight: InFlight) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(in_flight);
    }

    fn get(&self) -> Option<InFlight> {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The fallback loop, run inside the total-timeout envelope.
async fn run_chain<T, F, Fut>(
    links: &[Link],
    breakers: &CircuitBreakers,
    config: &ExecConfig,
    cancel: &CancellationToken,
    deadline: Instant,
    in_flight: &InFlightSlot,
    call: &mut F,
) -> Result<Executed<T>, GatewayError>
where
    F: FnMut(usize) -> Fut,
    Fut: Future<Output = Result<T, ProviderError>>,
{
    let mut last_error: Option<GatewayError> = None;
    // The latest provider-fault failure of an earlier link: surfaced instead
    // of a later link's chain-lock refusal (ADR 018), which would hide it.
    let mut upstream_failure: Option<GatewayError> = None;
    let mut index = 0;

    while let Some(link) = links.get(index) {
        let breaker = breakers.get_scoped(
            &link.provider_name,
            link.breaker_scope.as_deref(),
            &link.model_id,
        );
        let admission = breaker.admit(Instant::now());
        // The half-open probe, when this call is the one that holds it.
        let probe = admission.probe();
        if let Admission::Rejected { retry_after } = admission {
            // Circuit open: never touches the upstream. Moves on only through
            // an escape that lists `circuit_open`.
            let error = GatewayError::CircuitOpen {
                provider: link.provider_name.clone(),
                retry_after: Some(retry_after),
            };
            match link
                .escapes
                .iter()
                .find(|e| e.on.contains(crate::triggers::Trigger::CircuitOpen))
            {
                Some(escape) if escape.next > index => {
                    last_error = Some(error);
                    upstream_failure = None;
                    index = escape.next;
                    continue;
                }
                _ => return Err(error),
            }
        }

        in_flight.set(InFlight {
            index,
            since: Instant::now(),
            probe,
        });
        let first_token = link.first_token.unwrap_or(config.first_token);
        let policy = link.retry.unwrap_or(config.retry);
        let may_retry =
            |error: &ProviderError| config.retry_timeouts || !error.is_outcome_unknown();
        let outcome = retry(&policy, cancel, Some(deadline), may_retry, || {
            // Invoke the call synchronously so the returned future is owned and
            // does not hold a borrow of `call` across the await (which an FnMut
            // closure cannot let escape).
            let attempt = call(index);
            let provider = link.provider_name.clone();
            async move {
                match tokio::time::timeout(first_token, attempt).await {
                    Ok(result) => result,
                    Err(_) => Err(ProviderError::FirstTokenTimeout { provider }),
                }
            }
        })
        .await;

        match outcome {
            Ok(value) => {
                breaker.on_success();
                return Ok(Executed {
                    value,
                    index,
                    model_used: link.model_id.clone(),
                    provider_used: link.provider_name.clone(),
                });
            }
            Err(error) => {
                let mapped = if error.is_provider_fault() {
                    breaker.on_failure(Instant::now());
                    let mapped = GatewayError::from_provider(&link.provider_name, error.clone());
                    upstream_failure = Some(mapped.clone());
                    mapped
                } else {
                    // No verdict on the provider, but a half-open probe this
                    // call took is handed back (and only by this call).
                    breaker.on_neutral(probe);
                    match (&error, &upstream_failure) {
                        // Refused by the chain lock of another provider's
                        // pool (an exhausted pool is reported under its own
                        // link's name): the earlier upstream failure is the
                        // real answer.
                        (ProviderError::TeamKeysExhausted { provider }, Some(earlier))
                            if *provider != link.provider_name =>
                        {
                            earlier.clone()
                        }
                        _ => {
                            upstream_failure = None;
                            GatewayError::from_provider(&link.provider_name, error.clone())
                        }
                    }
                };
                match link.escapes.iter().find(|e| e.on.allows(&error)) {
                    // `next > index` guarantees termination whatever the caller built.
                    Some(escape) if escape.next > index => {
                        last_error = Some(mapped);
                        index = escape.next;
                    }
                    // No escape catches it (a hard client fault, cancellation,
                    // schema mismatch, or a trigger the chain did not opt into).
                    _ => return Err(mapped),
                }
            }
        }
    }

    Err(
        last_error.unwrap_or_else(|| GatewayError::UpstreamUnavailable {
            provider: links
                .first()
                .map_or_else(|| "unknown".to_owned(), |l| l.provider_name.clone()),
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::circuit::BreakerConfig;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn links(pairs: &[(&str, &str)]) -> Vec<Link> {
        let n = pairs.len();
        pairs
            .iter()
            .enumerate()
            .map(|(i, (p, m))| Link {
                provider_name: (*p).to_owned(),
                model_id: (*m).to_owned(),
                escapes: crate::triggers::linear_escapes(i, n),
                breaker_scope: None,
                retry: None,
                first_token: None,
            })
            .collect()
    }

    /// `links` with link `i` served from the team pool of group `g`.
    fn scoped(mut chain: Vec<Link>, i: usize, group: &str) -> Vec<Link> {
        chain[i].breaker_scope = Some(group.to_owned());
        chain
    }

    fn rate_limited() -> ProviderError {
        ProviderError::RateLimited {
            provider: "openai".to_owned(),
            retry_after: None,
        }
    }

    /// Open the breaker that `chain`'s first link uses with `threshold`
    /// failed requests.
    async fn open_with(chain: &[Link], cb: &CircuitBreakers, error: fn() -> ProviderError) {
        let cancel = CancellationToken::new();
        for _ in 0..BreakerConfig::default().failure_threshold {
            let _ = execute(chain, cb, &config(1), &cancel, |_| async move {
                Err::<(), _>(error())
            })
            .await;
        }
    }

    fn config(max_attempts: u32) -> ExecConfig {
        ExecConfig {
            retry: RetryPolicy {
                max_attempts,
                base: Duration::from_millis(200),
                max: Duration::from_secs(5),
                ..RetryPolicy::default()
            },
            retry_timeouts: true,
            first_token: Duration::from_secs(30),
            total: Duration::from_secs(600),
        }
    }

    fn breakers() -> CircuitBreakers {
        CircuitBreakers::new(BreakerConfig::default(), None)
    }

    fn upstream_500() -> ProviderError {
        ProviderError::Upstream {
            provider: String::new(),
            status: 500,
            retryable: true,
            retry_after: None,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn retries_then_succeeds_on_the_primary() {
        let chain = links(&[("openai", "gpt-4o")]);
        let cb = breakers();
        let cancel = CancellationToken::new();
        let calls = AtomicUsize::new(0);
        let out = execute(&chain, &cb, &config(3), &cancel, |_i| {
            let n = calls.fetch_add(1, Ordering::SeqCst);
            async move {
                if n < 2 {
                    Err(upstream_500())
                } else {
                    Ok::<_, ProviderError>("ok")
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(out.value, "ok");
        assert_eq!(out.model_used, "gpt-4o");
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn falls_back_after_primary_exhausts_retries() {
        let chain = links(&[("openai", "gpt-4o"), ("anthropic", "claude")]);
        let cb = breakers();
        let cancel = CancellationToken::new();
        let calls = AtomicUsize::new(0);
        let out = execute(&chain, &cb, &config(2), &cancel, |i| {
            calls.fetch_add(1, Ordering::SeqCst);
            async move {
                if i == 0 {
                    Err(upstream_500()) // primary always fails
                } else {
                    Ok::<_, ProviderError>("from-fallback")
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(out.value, "from-fallback");
        assert_eq!(out.model_used, "claude");
        assert_eq!(out.provider_used, "anthropic");
        // 2 attempts on the primary + 1 on the fallback.
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    // ADR 030: a whole call that timed out may still be running at the
    // provider, so only the fallback is tried; a connect timeout never left.
    #[tokio::test(start_paused = true)]
    async fn a_timed_out_call_goes_to_the_fallback_and_never_back_to_its_target() {
        let chain = links(&[("openai", "gpt-4o"), ("anthropic", "claude")]);
        let whole_call = ExecConfig {
            retry_timeouts: false,
            ..config(3)
        };
        for (connect, stream, primary_calls) in
            [(false, false, 1), (true, false, 3), (false, true, 3)]
        {
            let cb = breakers();
            let cancel = CancellationToken::new();
            let calls = AtomicUsize::new(0);
            let exec = if stream { config(3) } else { whole_call };
            let out = execute(&chain, &cb, &exec, &cancel, |i| {
                if i == 0 {
                    calls.fetch_add(1, Ordering::SeqCst);
                }
                async move {
                    let provider = "openai".to_owned();
                    match (i, connect) {
                        (0, true) => Err(ProviderError::ConnectTimeout { provider }),
                        (0, false) => {
                            tokio::time::sleep(Duration::from_secs(40)).await;
                            Err(ProviderError::Timeout { provider })
                        }
                        _ => Ok("fallback"),
                    }
                }
            })
            .await
            .unwrap();
            assert_eq!(out.value, "fallback");
            assert_eq!(calls.load(Ordering::SeqCst), primary_calls);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn open_circuit_skips_the_link_without_calling_it() {
        let chain = links(&[("openai", "gpt-4o"), ("anthropic", "claude")]);
        let cb = breakers();
        // Force the primary's breaker open.
        let primary = cb.get("openai", "gpt-4o");
        let now = Instant::now();
        for _ in 0..BreakerConfig::default().failure_threshold {
            primary.on_failure(now);
        }
        let cancel = CancellationToken::new();
        let primary_calls = AtomicUsize::new(0);
        let out = execute(&chain, &cb, &config(3), &cancel, |i| {
            if i == 0 {
                primary_calls.fetch_add(1, Ordering::SeqCst);
            }
            async move { Ok::<_, ProviderError>(i) }
        })
        .await
        .unwrap();
        assert_eq!(out.model_used, "claude", "should skip straight to fallback");
        assert_eq!(
            primary_calls.load(Ordering::SeqCst),
            0,
            "primary never called"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn all_links_open_yields_circuit_open_fg_3020() {
        let chain = links(&[("openai", "gpt-4o")]);
        let cb = breakers();
        let primary = cb.get("openai", "gpt-4o");
        let now = Instant::now();
        for _ in 0..BreakerConfig::default().failure_threshold {
            primary.on_failure(now);
        }
        let cancel = CancellationToken::new();
        let err = execute(&chain, &cb, &config(3), &cancel, |_i| async {
            Ok::<_, ProviderError>(())
        })
        .await
        .unwrap_err();
        assert_eq!(err.code(), "LM-3020");
        assert!(err.retry_after().is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn hard_client_fault_returns_immediately_without_fallback() {
        let chain = links(&[("openai", "gpt-4o"), ("anthropic", "claude")]);
        let cb = breakers();
        let cancel = CancellationToken::new();
        let fallback_calls = AtomicUsize::new(0);
        let err = execute(&chain, &cb, &config(3), &cancel, |i| {
            if i == 1 {
                fallback_calls.fetch_add(1, Ordering::SeqCst);
            }
            async move {
                Err::<(), _>(ProviderError::Upstream {
                    provider: "openai".to_owned(),
                    status: 400,
                    retryable: false,
                    retry_after: None,
                })
            }
        })
        .await
        .unwrap_err();
        assert_eq!(err.code(), "LM-3003"); // upstream error status, 502
        assert_eq!(
            fallback_calls.load(Ordering::SeqCst),
            0,
            "4xx must not fall back"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_attempt_returns_without_falling_back() {
        // A client disconnect during the (streaming) attempt surfaces as
        // `Cancelled`: neither retryable nor a provider fault, so no fallback is
        // consulted and the breaker is not penalised (issue #7, peek path).
        let chain = links(&[("openai", "gpt-4o"), ("anthropic", "claude")]);
        let cb = breakers();
        let cancel = CancellationToken::new();
        let fallback_calls = AtomicUsize::new(0);
        let err = execute(&chain, &cb, &config(3), &cancel, |i| {
            if i == 1 {
                fallback_calls.fetch_add(1, Ordering::SeqCst);
            }
            async move { Err::<(), _>(ProviderError::Cancelled) }
        })
        .await
        .unwrap_err();
        assert_eq!(err.code(), "LM-6001"); // client cancelled (issue #11, 499)
        assert_eq!(
            fallback_calls.load(Ordering::SeqCst),
            0,
            "a cancellation must not fall back"
        );
        assert_eq!(
            cb.get("openai", "gpt-4o").state(),
            crate::circuit::CircuitState::Closed,
            "a cancellation must not penalise the breaker"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn total_timeout_yields_fg_3013() {
        let chain = links(&[("openai", "gpt-4o")]);
        let cb = breakers();
        let cancel = CancellationToken::new();
        let cfg = ExecConfig {
            retry: RetryPolicy::never(),
            retry_timeouts: true,
            first_token: Duration::from_secs(30),
            total: Duration::from_millis(100),
        };
        let err = execute(&chain, &cb, &cfg, &cancel, |_i| async {
            // Never resolves within the total window.
            tokio::time::sleep(Duration::from_secs(10)).await;
            Ok::<_, ProviderError>(())
        })
        .await
        .unwrap_err();
        assert_eq!(err.code(), "LM-3013");
    }

    /// A breaker registry that opens on the first failure.
    fn fragile_breakers() -> CircuitBreakers {
        CircuitBreakers::new(
            BreakerConfig {
                failure_threshold: 1,
                ..BreakerConfig::default()
            },
            None,
        )
    }

    /// Link 0 fails at once, link 1 never answers.
    async fn primary_fails_fallback_hangs(i: usize) -> Result<(), ProviderError> {
        if i == 0 {
            Err(upstream_500())
        } else {
            tokio::time::sleep(Duration::from_secs(3600)).await;
            Ok(())
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_total_timeout_names_and_charges_the_link_in_flight() {
        // The primary fails at once; the fallback outlives its first-token
        // timeout (40 ms, retried) until the total timeout. LM-3013 names the
        // fallback, and its breaker (threshold 1 here) records the failure.
        let chain = links(&[("openai", "gpt-4o"), ("anthropic", "claude")]);
        let cb = fragile_breakers();
        let cfg = ExecConfig {
            retry: RetryPolicy {
                max_attempts: 10,
                base: Duration::from_millis(1),
                max: Duration::from_millis(1),
                ..RetryPolicy::default()
            },
            retry_timeouts: true,
            first_token: Duration::from_millis(40),
            total: Duration::from_millis(100),
        };
        let err = execute(
            &chain,
            &cb,
            &cfg,
            &CancellationToken::new(),
            primary_fails_fallback_hangs,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(&err, GatewayError::UpstreamTotalTimeout { provider } if provider == "anthropic"),
            "{err:?}"
        );
        assert_eq!(
            cb.get("anthropic", "claude").state(),
            crate::circuit::CircuitState::Open,
            "the hanging link is charged"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_total_timeout_spares_a_link_that_barely_started() {
        // The primary eats almost the whole budget, so the fallback is cut
        // 10 ms into its call, far short of its 30 s first-token timeout:
        // LM-3013 still names it, but its breaker records no failure.
        let chain = links(&[("openai", "gpt-4o"), ("anthropic", "claude")]);
        let cb = fragile_breakers();
        let cfg = ExecConfig {
            retry: RetryPolicy::never(),
            retry_timeouts: true,
            first_token: Duration::from_secs(30),
            total: Duration::from_millis(100),
        };
        let err = execute(
            &chain,
            &cb,
            &cfg,
            &CancellationToken::new(),
            |i| async move {
                if i == 0 {
                    tokio::time::sleep(Duration::from_millis(90)).await;
                }
                primary_fails_fallback_hangs(i).await
            },
        )
        .await
        .unwrap_err();
        assert!(
            matches!(&err, GatewayError::UpstreamTotalTimeout { provider } if provider == "anthropic"),
            "{err:?}"
        );
        assert_eq!(
            cb.get("anthropic", "claude").state(),
            crate::circuit::CircuitState::Closed,
            "a link cut before its own first-token timeout is not charged"
        );
        assert_eq!(
            cb.get("openai", "gpt-4o").state(),
            crate::circuit::CircuitState::Open,
            "the primary's own failure still counts"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_total_timeout_judges_a_link_by_its_own_first_token_timeout() {
        // Same race, but the fallback's own first-token timeout is 7 ms and
        // it has been retried past it by the time the deadline fires.
        let mut chain = links(&[("openai", "gpt-4o"), ("anthropic", "claude")]);
        chain[1].first_token = Some(Duration::from_millis(7));
        chain[1].retry = Some(RetryPolicy {
            max_attempts: 10,
            base: Duration::from_millis(1),
            max: Duration::from_millis(1),
            ..RetryPolicy::default()
        });
        let cb = fragile_breakers();
        let cfg = ExecConfig {
            retry: RetryPolicy::never(),
            retry_timeouts: true,
            first_token: Duration::from_secs(30),
            total: Duration::from_millis(100),
        };
        let err = execute(
            &chain,
            &cb,
            &cfg,
            &CancellationToken::new(),
            |i| async move {
                if i == 0 {
                    tokio::time::sleep(Duration::from_millis(80)).await;
                }
                primary_fails_fallback_hangs(i).await
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err.code(), "LM-3013");
        assert_eq!(
            cb.get("anthropic", "claude").state(),
            crate::circuit::CircuitState::Open
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_total_timeout_on_a_barely_started_probe_releases_it() {
        // The fallback's breaker is half-open and this request holds its
        // probe when the total timeout cuts it short: the probe is handed
        // back (no failure), so the next request probes at once.
        let chain = links(&[("openai", "gpt-4o"), ("anthropic", "claude")]);
        let fallback = links(&[("anthropic", "claude")]);
        let cb = breakers();
        open_with(&fallback, &cb, upstream_500).await;
        tokio::time::advance(BreakerConfig::default().cooldown + Duration::from_secs(1)).await;
        let cfg = ExecConfig {
            retry: RetryPolicy::never(),
            retry_timeouts: true,
            first_token: Duration::from_secs(30),
            total: Duration::from_millis(100),
        };
        let cancel = CancellationToken::new();
        let err = execute(&chain, &cb, &cfg, &cancel, |i| async move {
            if i == 0 {
                tokio::time::sleep(Duration::from_millis(90)).await;
            }
            primary_fails_fallback_hangs(i).await
        })
        .await
        .unwrap_err();
        assert_eq!(err.code(), "LM-3013");
        assert_eq!(
            cb.get("anthropic", "claude").state(),
            crate::circuit::CircuitState::HalfOpen
        );
        execute(&fallback, &cb, &config(1), &cancel, |_| async {
            Ok::<_, ProviderError>(())
        })
        .await
        .unwrap();
        assert_eq!(
            cb.get("anthropic", "claude").state(),
            crate::circuit::CircuitState::Closed
        );
    }

    #[tokio::test(start_paused = true)]
    async fn first_token_timeout_per_attempt_surfaces_fg_3011() {
        let chain = links(&[("openai", "gpt-4o")]);
        let cb = breakers();
        let cancel = CancellationToken::new();
        let cfg = ExecConfig {
            retry: RetryPolicy::never(),
            retry_timeouts: true,
            first_token: Duration::from_millis(50),
            total: Duration::from_secs(600),
        };
        let err = execute(&chain, &cb, &cfg, &cancel, |_i| async {
            tokio::time::sleep(Duration::from_secs(5)).await;
            Ok::<_, ProviderError>(())
        })
        .await
        .unwrap_err();
        assert_eq!(err.code(), "LM-3011");
    }

    #[tokio::test(start_paused = true)]
    async fn success_after_a_failure_streak_closes_the_breaker() {
        let chain = links(&[("openai", "gpt-4o")]);
        let cb = breakers();
        let cancel = CancellationToken::new();
        // One request whose primary fails all retries records a breaker failure.
        let _ = execute(&chain, &cb, &config(2), &cancel, |_i| async {
            Err::<(), _>(upstream_500())
        })
        .await;
        // A later success closes/keeps the breaker closed.
        let out = execute(&chain, &cb, &config(2), &cancel, |_i| async {
            Ok::<_, ProviderError>("ok")
        })
        .await
        .unwrap();
        assert_eq!(out.value, "ok");
        assert_eq!(
            cb.get("openai", "gpt-4o").state(),
            crate::circuit::CircuitState::Closed
        );
    }

    #[tokio::test(start_paused = true)]
    async fn escapes_can_skip_ahead_and_report_the_serving_index() {
        use crate::triggers::{Escape, Triggers};
        // a --(any default failure)--> c, skipping b.
        let chain = vec![
            Link {
                provider_name: "pa".into(),
                model_id: "a".into(),
                breaker_scope: None,
                retry: None,
                first_token: None,
                escapes: vec![Escape {
                    on: Triggers::DEFAULT,
                    next: 2,
                }],
            },
            Link {
                provider_name: "pb".into(),
                model_id: "b".into(),
                escapes: vec![],
                breaker_scope: None,
                retry: None,
                first_token: None,
            },
            Link {
                provider_name: "pc".into(),
                model_id: "c".into(),
                escapes: vec![],
                breaker_scope: None,
                retry: None,
                first_token: None,
            },
        ];
        let out = execute(
            &chain,
            &breakers(),
            &config(1),
            &CancellationToken::new(),
            |i| async move {
                if i == 0 {
                    Err(upstream_500())
                } else {
                    Ok::<_, ProviderError>(i)
                }
            },
        )
        .await
        .unwrap();
        assert_eq!((out.value, out.index, out.model_used.as_str()), (2, 2, "c"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_failure_no_escape_allows_is_returned_immediately() {
        use crate::triggers::{Escape, Trigger, Triggers};
        let chain = vec![
            Link {
                provider_name: "pa".into(),
                model_id: "a".into(),
                breaker_scope: None,
                retry: None,
                first_token: None,
                escapes: vec![Escape {
                    on: Triggers::from_list(&[Trigger::RateLimited]),
                    next: 1,
                }],
            },
            Link {
                provider_name: "pb".into(),
                model_id: "b".into(),
                escapes: vec![],
                breaker_scope: None,
                retry: None,
                first_token: None,
            },
        ];
        let calls = AtomicUsize::new(0);
        let err = execute(
            &chain,
            &breakers(),
            &config(1),
            &CancellationToken::new(),
            |i| {
                calls.fetch_add(1, Ordering::SeqCst);
                async move {
                    if i == 0 {
                        Err::<(), _>(upstream_500())
                    } else {
                        Ok(())
                    }
                }
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err.code(), "LM-3003");
        assert_eq!(calls.load(Ordering::SeqCst), 1, "b must not be tried");
    }

    #[tokio::test(start_paused = true)]
    async fn an_escape_that_does_not_move_forward_is_refused() {
        use crate::triggers::{Escape, Triggers};
        let chain = vec![Link {
            provider_name: "pa".into(),
            model_id: "a".into(),
            breaker_scope: None,
            retry: None,
            first_token: None,
            escapes: vec![Escape {
                on: Triggers::DEFAULT,
                next: 0,
            }],
        }];
        let err = execute(
            &chain,
            &breakers(),
            &config(1),
            &CancellationToken::new(),
            |_| async { Err::<(), _>(upstream_500()) },
        )
        .await
        .unwrap_err();
        assert_eq!(err.code(), "LM-3003");
    }

    #[tokio::test(start_paused = true)]
    async fn exhausted_team_keys_move_on_without_retry_or_breaker_failure() {
        let chain = links(&[("openai", "gpt-4o"), ("anthropic", "claude")]);
        let cb = breakers();
        let cancel = CancellationToken::new();
        let primary_calls = AtomicUsize::new(0);
        for _ in 0..10 {
            let out = execute(&chain, &cb, &config(3), &cancel, |i| {
                if i == 0 {
                    primary_calls.fetch_add(1, Ordering::SeqCst);
                }
                async move {
                    if i == 0 {
                        Err(ProviderError::TeamKeysExhausted {
                            provider: "openai".into(),
                        })
                    } else {
                        Ok::<_, ProviderError>("next")
                    }
                }
            })
            .await
            .unwrap();
            assert_eq!(out.index, 1);
        }
        // Never retried, and never charged to the primary's breaker.
        assert_eq!(primary_calls.load(Ordering::SeqCst), 10);
        assert_eq!(
            cb.get("openai", "gpt-4o").state(),
            crate::circuit::CircuitState::Closed
        );

        // On the last link it is the final answer: LM-3021.
        let last = links(&[("openai", "gpt-4o")]);
        let err = execute(&last, &cb, &config(3), &cancel, |_| async {
            Err::<&str, _>(ProviderError::TeamKeysExhausted {
                provider: "openai".into(),
            })
        })
        .await
        .unwrap_err();
        assert_eq!(err.code(), "LM-3021");
    }

    #[tokio::test(start_paused = true)]
    async fn platform_rate_limits_do_not_open_a_team_scoped_breaker() {
        let cb = breakers();
        let platform = links(&[("openai", "gpt-4o")]);
        open_with(&platform, &cb, rate_limited).await;
        assert_eq!(
            cb.get("openai", "gpt-4o").state(),
            crate::circuit::CircuitState::Open
        );
        let cancel = CancellationToken::new();
        // A request without a pool is short-circuited...
        let err = execute(&platform, &cb, &config(1), &cancel, |_| async {
            Ok::<_, ProviderError>("platform")
        })
        .await
        .unwrap_err();
        assert_eq!(err.code(), "LM-3020");
        // ...but a team with its own pool for the provider is still served.
        let team = scoped(links(&[("openai", "gpt-4o")]), 0, "g1");
        let calls = AtomicUsize::new(0);
        let out = execute(&team, &cb, &config(1), &cancel, |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            async { Ok::<_, ProviderError>("team") }
        })
        .await
        .unwrap();
        assert_eq!(out.value, "team");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn team_key_failures_never_open_the_platform_breaker() {
        let cb = breakers();
        let team = scoped(links(&[("openai", "gpt-4o")]), 0, "g1");
        open_with(&team, &cb, upstream_500).await;
        assert_eq!(
            cb.get_scoped("openai", Some("g1"), "gpt-4o").state(),
            crate::circuit::CircuitState::Open
        );
        assert_eq!(
            cb.get("openai", "gpt-4o").state(),
            crate::circuit::CircuitState::Closed
        );
        // Another group's pool has its own breaker too.
        assert_eq!(
            cb.get_scoped("openai", Some("g2"), "gpt-4o").state(),
            crate::circuit::CircuitState::Closed
        );
        let platform = links(&[("openai", "gpt-4o")]);
        let out = execute(
            &platform,
            &cb,
            &config(1),
            &CancellationToken::new(),
            |_| async { Ok::<_, ProviderError>("platform") },
        )
        .await
        .unwrap();
        assert_eq!(out.value, "platform");
    }

    #[tokio::test(start_paused = true)]
    async fn a_team_key_success_does_not_close_the_platform_breaker() {
        let cb = breakers();
        let platform = links(&[("openai", "gpt-4o")]);
        open_with(&platform, &cb, rate_limited).await;
        // Past the cooldown, so a platform request would be the probe.
        tokio::time::advance(BreakerConfig::default().cooldown + Duration::from_secs(1)).await;
        let team = scoped(links(&[("openai", "gpt-4o")]), 0, "g1");
        execute(
            &team,
            &cb,
            &config(1),
            &CancellationToken::new(),
            |_| async { Ok::<_, ProviderError>(()) },
        )
        .await
        .unwrap();
        assert_eq!(
            cb.get("openai", "gpt-4o").state(),
            crate::circuit::CircuitState::Open,
            "the team success must neither close nor probe the platform breaker"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_refused_link_releases_the_half_open_probe() {
        let cb = breakers();
        let platform = links(&[("openai", "gpt-4o")]);
        open_with(&platform, &cb, upstream_500).await;
        tokio::time::advance(BreakerConfig::default().cooldown + Duration::from_secs(1)).await;
        let cancel = CancellationToken::new();
        // The half-open breaker admits this link, which the chain lock
        // refuses without calling upstream: no verdict on the provider.
        let err = execute(&platform, &cb, &config(1), &cancel, |_| async {
            Err::<(), _>(ProviderError::TeamKeysExhausted {
                provider: "anthropic".into(),
            })
        })
        .await
        .unwrap_err();
        assert_eq!(err.code(), "LM-3021");
        assert_eq!(
            cb.get("openai", "gpt-4o").state(),
            crate::circuit::CircuitState::HalfOpen
        );
        // The next platform request is admitted as the probe right away.
        let calls = AtomicUsize::new(0);
        execute(&platform, &cb, &config(1), &cancel, |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            async { Ok::<_, ProviderError>(()) }
        })
        .await
        .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            cb.get("openai", "gpt-4o").state(),
            crate::circuit::CircuitState::Closed
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_lock_refusal_surfaces_the_earlier_upstream_error() {
        // Team link a (fallback off) fails 503, platform link b is refused by
        // the lock: the client sees a's 503, not LM-3021.
        let chain = scoped(
            links(&[("openai", "gpt-4o"), ("anthropic", "claude")]),
            0,
            "g1",
        );
        let err = execute(
            &chain,
            &breakers(),
            &config(1),
            &CancellationToken::new(),
            |i| async move {
                if i == 0 {
                    Err::<(), _>(ProviderError::Upstream {
                        provider: "openai".into(),
                        status: 503,
                        retryable: true,
                        retry_after: None,
                    })
                } else {
                    Err(ProviderError::TeamKeysExhausted {
                        provider: "openai".into(),
                    })
                }
            },
        )
        .await
        .unwrap_err();
        assert!(
            matches!(&err, GatewayError::Upstream { provider, status: 503 } if provider == "openai"),
            "{err:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_exhausted_pool_then_a_lock_refusal_is_lm_3021() {
        // Platform x fails 503, team a's pool is exhausted, b is refused:
        // the exhausted pool is the latest answer, LM-3021.
        let chain = scoped(
            links(&[("x", "mx"), ("openai", "gpt-4o"), ("anthropic", "claude")]),
            1,
            "g1",
        );
        let err = execute(
            &chain,
            &breakers(),
            &config(1),
            &CancellationToken::new(),
            |i| async move {
                if i == 0 {
                    Err::<(), _>(upstream_500())
                } else {
                    Err(ProviderError::TeamKeysExhausted {
                        provider: "openai".into(),
                    })
                }
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err.code(), "LM-3021");

        let chain = scoped(
            links(&[("openai", "gpt-4o"), ("anthropic", "claude")]),
            0,
            "g1",
        );
        let err = execute(
            &chain,
            &breakers(),
            &config(1),
            &CancellationToken::new(),
            |_| async {
                Err::<(), _>(ProviderError::TeamKeysExhausted {
                    provider: "openai".into(),
                })
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err.code(), "LM-3021");
    }

    #[tokio::test(start_paused = true)]
    async fn a_link_retry_policy_overrides_the_global_one() {
        // Global: a single attempt. The primary's provider: five (ADR 021).
        let mut chain = links(&[("hf", "hf/bge-m3"), ("fb", "fb/embed")]);
        chain[0].retry = Some(RetryPolicy {
            max_attempts: 5,
            ..RetryPolicy::default()
        });
        let breakers = CircuitBreakers::new(BreakerConfig::default(), None);
        let calls = AtomicUsize::new(0);
        let cancel = CancellationToken::new();
        let result = execute(&chain, &breakers, &config(1), &cancel, |i| {
            let n = calls.fetch_add(1, Ordering::SeqCst);
            async move {
                if i == 0 && n < 3 {
                    Err(ProviderError::Upstream {
                        provider: "hf".into(),
                        status: 503,
                        retryable: true,
                        retry_after: None,
                    })
                } else {
                    Ok::<usize, ProviderError>(i)
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(result.model_used, "hf/bge-m3", "served by the primary");
        assert_eq!(calls.load(Ordering::SeqCst), 4, "503 x3 then 200");
    }

    #[tokio::test(start_paused = true)]
    async fn a_link_first_token_timeout_overrides_the_global_one() {
        // Global: 30 s. The fallback's provider (a slow local model): 60 s.
        // The fallback answers after 45 s and must not be cut at 30 s.
        let mut chain = links(&[("openai", "gpt-4o"), ("ollama", "llama")]);
        chain[1].first_token = Some(Duration::from_secs(60));
        let out = execute(
            &chain,
            &breakers(),
            &config(1),
            &CancellationToken::new(),
            |i| async move {
                if i == 0 {
                    Err(upstream_500())
                } else {
                    tokio::time::sleep(Duration::from_secs(45)).await;
                    Ok::<usize, ProviderError>(i)
                }
            },
        )
        .await
        .unwrap();
        assert_eq!(out.model_used, "llama");

        // And a shorter link deadline cuts earlier than the global one.
        let mut chain = links(&[("openai", "gpt-4o")]);
        chain[0].first_token = Some(Duration::from_secs(5));
        let err = execute(
            &chain,
            &breakers(),
            &config(1),
            &CancellationToken::new(),
            |_| async {
                tokio::time::sleep(Duration::from_secs(10)).await;
                Ok::<(), ProviderError>(())
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err.code(), "LM-3011");
    }

    #[tokio::test(start_paused = true)]
    async fn a_backoff_past_the_deadline_falls_over_to_the_next_link() {
        // Link 0 asks for a 900 s wait, past the 600 s total: no sleep, the
        // fallback serves at once instead of the request ending in LM-3013.
        let chain = links(&[("hf", "hf/bge-m3"), ("fb", "fb/embed")]);
        let breakers = CircuitBreakers::new(BreakerConfig::default(), None);
        let cancel = CancellationToken::new();
        let start = Instant::now();
        let mut cfg = config(3);
        cfg.retry.max_retry_after = Duration::from_secs(3600);
        let result = execute(&chain, &breakers, &cfg, &cancel, |i| async move {
            if i == 0 {
                Err(ProviderError::Upstream {
                    provider: "hf".into(),
                    status: 503,
                    retryable: true,
                    retry_after: Some(Duration::from_secs(900)),
                })
            } else {
                Ok::<usize, ProviderError>(i)
            }
        })
        .await
        .unwrap();
        assert_eq!(result.model_used, "fb/embed");
        assert_eq!(
            start.elapsed(),
            Duration::ZERO,
            "no sleep into the deadline"
        );
    }
}
