//! Retry with exponential backoff and jitter (M6 §6.1).
//!
//! Only *retryable* [`ProviderError`]s are retried (5xx, timeouts, unreachable,
//! 429 - never a 4xx client fault; see [`ProviderError::is_retryable`]). Backoff
//! is exponential (`base·2ⁿ`, capped at `max`) with **equal jitter**, and an
//! upstream `Retry-After` acts as a floor. The delay maths live in a pure,
//! unit-tested [`backoff_delay`]; production feeds it a lock-free pseudo-random
//! fraction so there is no dependency, no blocking and no clock read on the hot
//! path.
//!
//! The overall request deadline (the total timeout, M6 §6.4) is enforced by the
//! caller wrapping the whole chain in `timeout_at`; this loop only decides
//! *whether* and *how long* to wait between attempts. Two rules keep a wait
//! honest (ADR 021): an upstream hint longer than
//! [`RetryPolicy::max_retry_after`] is not waited for, and a wait that would
//! end past the caller's deadline is not started; in both cases the upstream
//! error is returned so a fallback or the client can act on it.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use lumen_core::ProviderError;
use std::future::Future;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// Default [`RetryPolicy::max_retry_after`]: the longest upstream wait hint
/// honoured (ADR 021).
pub const DEFAULT_MAX_RETRY_AFTER: Duration = Duration::from_secs(60);

/// Retry parameters. Defaults (M6 spec): 3 attempts, 200 ms base, 5 s cap,
/// upstream wait hints honoured up to 60 s (ADR 021).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Total attempts, including the first (so `1` disables retrying).
    pub max_attempts: u32,
    /// Base backoff delay (the wait after the first failure, pre-jitter).
    pub base: Duration,
    /// Ceiling on the exponential term, before jitter and `Retry-After`.
    pub max: Duration,
    /// Longest upstream wait hint (`Retry-After`, a loading `estimated_time`)
    /// worth waiting for. A failure asking for more is not retried.
    pub max_retry_after: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 3,
            base: Duration::from_millis(200),
            max: Duration::from_secs(5),
            max_retry_after: DEFAULT_MAX_RETRY_AFTER,
        }
    }
}

impl RetryPolicy {
    /// A policy that never retries (a single attempt).
    #[must_use]
    pub const fn never() -> Self {
        Self {
            max_attempts: 1,
            base: Duration::from_millis(200),
            max: Duration::from_secs(5),
            max_retry_after: DEFAULT_MAX_RETRY_AFTER,
        }
    }
}

/// The delay before the retry that follows `failed_attempt` (0-based: `0` is the
/// wait after the very first failure).
///
/// `exp = min(base·2^failed_attempt, max)`, then **equal jitter**
/// `d = exp/2 + (exp/2)·rand01` so `d ∈ [exp/2, exp]`, then floored at
/// `retry_after` when the upstream asked for a longer wait. `rand01` is expected
/// in `[0, 1)`; it is clamped defensively.
#[must_use]
pub fn backoff_delay(
    failed_attempt: u32,
    policy: &RetryPolicy,
    retry_after: Option<Duration>,
    rand01: f64,
) -> Duration {
    let base_ms = u64::try_from(policy.base.as_millis()).unwrap_or(u64::MAX);
    let max_ms = u64::try_from(policy.max.as_millis()).unwrap_or(u64::MAX);
    let factor = 1u64.checked_shl(failed_attempt).unwrap_or(u64::MAX);
    let exp_ms = base_ms.saturating_mul(factor).min(max_ms);

    let half = exp_ms / 2;
    let r = rand01.clamp(0.0, 1.0);
    // `half` is at most `max_ms` (a few thousand), well within f64's exact
    // integer range; truncating the product toward zero is the intended floor.
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )]
    let jitter = (half as f64 * r) as u64;
    let mut delay_ms = half + jitter;

    if let Some(after) = retry_after {
        delay_ms = delay_ms.max(u64::try_from(after.as_millis()).unwrap_or(u64::MAX));
    }
    Duration::from_millis(delay_ms)
}

/// A lock-free pseudo-random fraction in `[0, 1)` (splitmix64). Good enough for
/// jitter; needs no dependency, never blocks, and reads no clock - so it is
/// safe on the request hot path. Not for cryptographic use.
fn jitter01() -> f64 {
    const GAMMA: u64 = 0x9E37_79B9_7F4A_7C15;
    static STATE: AtomicU64 = AtomicU64::new(GAMMA);
    let seed = STATE
        .fetch_add(GAMMA, Ordering::Relaxed)
        .wrapping_add(GAMMA);
    let mut z = seed;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;
    // Top 53 bits scaled into [0, 1): exact, no precision loss for this range.
    #[allow(clippy::cast_precision_loss)]
    {
        (z >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// Run `attempt_fn`, retrying retryable failures with backoff + jitter until it
/// succeeds, a non-retryable error occurs, or `max_attempts` is reached.
///
/// `attempt_fn` is expected to already bound each individual attempt (e.g. with
/// a first-token `timeout`); the caller bounds the *whole* call with the total
/// timeout and passes that `deadline` here, so a backoff that would end past it
/// is never started (the upstream error is returned instead of a certain total
/// timeout). A failure whose wait hint exceeds [`RetryPolicy::max_retry_after`]
/// is returned at once, and so is a retryable one `may_retry` turns down (a
/// timeout whose call may still be running, ADR 030). Cancellation (client
/// disconnect) aborts immediately, mid-attempt or mid-backoff.
pub async fn retry<F, Fut, T>(
    policy: &RetryPolicy,
    cancel: &CancellationToken,
    deadline: Option<Instant>,
    may_retry: impl Fn(&ProviderError) -> bool,
    mut attempt_fn: F,
) -> Result<T, ProviderError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, ProviderError>>,
{
    let mut failed = 0u32;
    loop {
        if cancel.is_cancelled() {
            return Err(ProviderError::Cancelled);
        }
        match attempt_fn().await {
            Ok(value) => return Ok(value),
            Err(error) => {
                let next_attempt = failed + 1;
                if !error.is_retryable()
                    || next_attempt >= policy.max_attempts
                    || !may_retry(&error)
                {
                    return Err(error);
                }
                let hint = error.retry_after();
                if hint.is_some_and(|h| h > policy.max_retry_after) {
                    tracing::debug!(%error, ?hint, "upstream wait hint above the cap; not retrying");
                    return Err(error);
                }
                let delay = backoff_delay(failed, policy, hint, jitter01());
                // `saturating_duration_since` instead of `now + delay`: an
                // absurd configured cap must never overflow `Instant`.
                if deadline.is_some_and(|d| d.saturating_duration_since(Instant::now()) <= delay) {
                    tracing::debug!(%error, ?delay, "next retry would end past the deadline; not retrying");
                    return Err(error);
                }
                tracing::debug!(%error, ?delay, attempt = next_attempt + 1, "retrying upstream");
                failed = next_attempt;
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => return Err(ProviderError::Cancelled),
                    () = tokio::time::sleep(delay) => {}
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;

    fn policy() -> RetryPolicy {
        RetryPolicy {
            max_attempts: 3,
            base: Duration::from_millis(200),
            max: Duration::from_secs(5),
            max_retry_after: DEFAULT_MAX_RETRY_AFTER,
        }
    }

    fn unavailable_503(retry_after: Option<Duration>) -> ProviderError {
        ProviderError::Upstream {
            provider: "hf".to_owned(),
            status: 503,
            retryable: true,
            retry_after,
        }
    }

    #[test]
    fn backoff_is_exponential_within_equal_jitter_bounds() {
        let p = policy();
        // rand01 = 0 → the lower bound exp/2; rand01 → 1 → the upper bound exp.
        assert_eq!(backoff_delay(0, &p, None, 0.0), Duration::from_millis(100));
        assert_eq!(backoff_delay(0, &p, None, 1.0), Duration::from_millis(200));
        assert_eq!(backoff_delay(1, &p, None, 0.0), Duration::from_millis(200));
        assert_eq!(backoff_delay(1, &p, None, 1.0), Duration::from_millis(400));
        assert_eq!(backoff_delay(2, &p, None, 0.0), Duration::from_millis(400));
    }

    #[test]
    fn backoff_is_capped_at_max() {
        let p = policy();
        // 200·2^20 would be huge; the cap (5 s) applies before jitter.
        assert_eq!(backoff_delay(20, &p, None, 1.0), Duration::from_secs(5));
        assert_eq!(
            backoff_delay(20, &p, None, 0.0),
            Duration::from_millis(2500)
        );
    }

    #[test]
    fn retry_after_acts_as_a_floor() {
        let p = policy();
        // A 3 s Retry-After dominates the ~100–200 ms first backoff.
        let d = backoff_delay(0, &p, Some(Duration::from_secs(3)), 0.0);
        assert_eq!(d, Duration::from_secs(3));
        // But a tiny Retry-After does not shrink a larger computed backoff.
        let d = backoff_delay(2, &p, Some(Duration::from_millis(1)), 1.0);
        assert_eq!(d, Duration::from_millis(800));
    }

    #[test]
    fn jitter_stays_in_unit_interval() {
        for _ in 0..1000 {
            let r = jitter01();
            assert!((0.0..1.0).contains(&r), "jitter out of range: {r}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn retries_until_success_then_stops() {
        let calls = AtomicU32::new(0);
        let cancel = CancellationToken::new();
        let result = retry(
            &policy(),
            &cancel,
            None,
            |_| true,
            || {
                let n = calls.fetch_add(1, Ordering::SeqCst);
                async move {
                    if n < 2 {
                        Err(ProviderError::Upstream {
                            provider: "p".to_owned(),
                            status: 500,
                            retryable: true,
                            retry_after: None,
                        })
                    } else {
                        Ok::<u32, ProviderError>(n)
                    }
                }
            },
        )
        .await;
        assert_eq!(result.unwrap(), 2);
        assert_eq!(calls.load(Ordering::SeqCst), 3, "500,500,200 → three calls");
    }

    #[tokio::test(start_paused = true)]
    async fn backoff_delays_are_actually_waited() {
        let start = Instant::now();
        let cancel = CancellationToken::new();
        let _ = retry(
            &policy(),
            &cancel,
            None,
            |_| true,
            || async {
                Err::<(), _>(ProviderError::Timeout {
                    provider: "p".to_owned(),
                })
            },
        )
        .await;
        // Two backoffs (after attempts 1 and 2), each ≥ exp/2 = 100 ms, 200 ms.
        assert!(
            start.elapsed() >= Duration::from_millis(300),
            "elapsed {:?} < 300 ms floor",
            start.elapsed()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn retry_loop_waits_at_least_the_retry_after() {
        // A 429 with Retry-After: 3 s must delay the retry by ≥ 3 s (simulated).
        let start = Instant::now();
        let cancel = CancellationToken::new();
        let calls = AtomicU32::new(0);
        let result = retry(
            &policy(),
            &cancel,
            None,
            |_| true,
            || {
                let n = calls.fetch_add(1, Ordering::SeqCst);
                async move {
                    if n == 0 {
                        Err(ProviderError::RateLimited {
                            provider: "p".to_owned(),
                            retry_after: Some(Duration::from_secs(3)),
                        })
                    } else {
                        Ok::<u32, ProviderError>(n)
                    }
                }
            },
        )
        .await;
        assert_eq!(result.unwrap(), 1);
        assert!(
            start.elapsed() >= Duration::from_secs(3),
            "Retry-After floor not honoured: {:?}",
            start.elapsed()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn client_4xx_is_never_retried() {
        let calls = AtomicU32::new(0);
        let cancel = CancellationToken::new();
        let result: Result<(), _> = retry(
            &policy(),
            &cancel,
            None,
            |_| true,
            || {
                calls.fetch_add(1, Ordering::SeqCst);
                async {
                    Err(ProviderError::Upstream {
                        provider: "p".to_owned(),
                        status: 400,
                        retryable: false,
                        retry_after: None,
                    })
                }
            },
        )
        .await;
        assert!(result.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 1, "4xx must not retry");
    }

    #[tokio::test(start_paused = true)]
    async fn cancellation_during_backoff_aborts() {
        let cancel = CancellationToken::new();
        let child = cancel.clone();
        // Cancel shortly; the retry must surface Cancelled, not keep looping.
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            child.cancel();
        });
        let result: Result<(), _> = retry(
            &policy(),
            &cancel,
            None,
            |_| true,
            || async {
                Err(ProviderError::Unavailable {
                    provider: "p".to_owned(),
                })
            },
        )
        .await;
        assert!(matches!(result, Err(ProviderError::Cancelled)));
    }

    #[tokio::test(start_paused = true)]
    async fn a_503_wait_hint_floors_the_backoff() {
        // A cold-start 503 asking for 20 s is waited out, then the retry wins.
        let start = Instant::now();
        let cancel = CancellationToken::new();
        let calls = AtomicU32::new(0);
        let result = retry(
            &policy(),
            &cancel,
            None,
            |_| true,
            || {
                let n = calls.fetch_add(1, Ordering::SeqCst);
                async move {
                    if n == 0 {
                        Err(unavailable_503(Some(Duration::from_secs(20))))
                    } else {
                        Ok::<u32, ProviderError>(n)
                    }
                }
            },
        )
        .await;
        assert_eq!(result.unwrap(), 1);
        assert!(start.elapsed() >= Duration::from_secs(20));
    }

    #[tokio::test(start_paused = true)]
    async fn a_wait_hint_above_the_cap_is_not_retried() {
        let start = Instant::now();
        let cancel = CancellationToken::new();
        let calls = AtomicU32::new(0);
        let p = RetryPolicy {
            max_retry_after: Duration::from_secs(30),
            ..policy()
        };
        let result: Result<(), _> = retry(
            &p,
            &cancel,
            None,
            |_| true,
            || {
                calls.fetch_add(1, Ordering::SeqCst);
                async { Err(unavailable_503(Some(Duration::from_secs(120)))) }
            },
        )
        .await;
        assert!(matches!(
            result,
            Err(ProviderError::Upstream { status: 503, .. })
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 1, "no retry above the cap");
        assert_eq!(start.elapsed(), Duration::ZERO, "and no wait");
        // Exactly at the cap is still waited for.
        let calls = AtomicU32::new(0);
        let _: Result<(), _> = retry(
            &p,
            &cancel,
            None,
            |_| true,
            || {
                calls.fetch_add(1, Ordering::SeqCst);
                async { Err(unavailable_503(Some(Duration::from_secs(30)))) }
            },
        )
        .await;
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn a_backoff_past_the_deadline_is_not_started() {
        let start = Instant::now();
        let cancel = CancellationToken::new();
        let calls = AtomicU32::new(0);
        let deadline = Some(start + Duration::from_secs(5));
        let result: Result<(), _> = retry(
            &policy(),
            &cancel,
            deadline,
            |_| true,
            || {
                calls.fetch_add(1, Ordering::SeqCst);
                async { Err(unavailable_503(Some(Duration::from_secs(10)))) }
            },
        )
        .await;
        // The real cause comes back at once, not a sleep into the deadline.
        assert!(matches!(
            result,
            Err(ProviderError::Upstream { status: 503, .. })
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(start.elapsed(), Duration::ZERO);

        // A short backoff that fits before the deadline still runs.
        let calls = AtomicU32::new(0);
        let _: Result<(), _> = retry(
            &policy(),
            &cancel,
            deadline,
            |_| true,
            || {
                calls.fetch_add(1, Ordering::SeqCst);
                async { Err(unavailable_503(None)) }
            },
        )
        .await;
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }
}
