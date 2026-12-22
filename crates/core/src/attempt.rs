//! What one upstream attempt sent, and what came back of it (ADR 030).
//!
//! The server opens an [`Attempt`] around each provider call with [`scope`].
//! The provider layer then reports on it, with no change to the provider
//! traits: the HTTP client marks the moment a request is sent
//! ([`mark_sent`]) and a provider it could not reach ([`mark_unreachable`]), a
//! request split over several upstream calls reports each
//! of them ([`sub_call`]), and usage the provider reported next to an error,
//! or before the end of a stream, is noted ([`note_refused_usage`],
//! [`Attempt::note_stream_usage`]). When the attempt does not end in an
//! answer, [`Attempt::unfinished`] says what there is to settle.
//!
//! Outside a [`scope`] every function here does nothing, so a provider called
//! on its own needs no setup. A successful unsplit call touches one atomic;
//! the lock is only taken by split calls and by the rare reports above.

use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::chat::Usage;
use crate::error::ProviderError;

tokio::task_local! {
    static CURRENT: Arc<Attempt>;
}

/// Usage to settle for upstream calls of one attempt.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Spent {
    /// Input tokens.
    pub tokens_in: u64,
    /// The part of `tokens_in` that is images, for the models that price it
    /// apart; 0 for a call that has none.
    pub image_tokens_in: u64,
    /// Output tokens.
    pub tokens_out: u64,
    /// The part of `tokens_in` read from the provider's prompt cache; `None`
    /// when the provider reported none.
    pub cached_tokens: Option<u64>,
    /// The part of `tokens_in` written to that cache; `None` as above.
    pub cache_write_tokens: Option<u64>,
    /// The part of `tokens_out` that is reasoning; `None` as above.
    pub reasoning_tokens: Option<u64>,
    /// Units the model may be priced by (images); 0 for a call that has none.
    pub units: u64,
    /// Whether any of it is a local estimate (ADR 003).
    pub estimated: bool,
}

impl Spent {
    fn plus(self, other: Self) -> Self {
        Self {
            tokens_in: self.tokens_in.saturating_add(other.tokens_in),
            image_tokens_in: self.image_tokens_in.saturating_add(other.image_tokens_in),
            tokens_out: self.tokens_out.saturating_add(other.tokens_out),
            cached_tokens: sum(self.cached_tokens, other.cached_tokens),
            cache_write_tokens: sum(self.cache_write_tokens, other.cache_write_tokens),
            reasoning_tokens: sum(self.reasoning_tokens, other.reasoning_tokens),
            units: self.units.saturating_add(other.units),
            estimated: self.estimated || other.estimated,
        }
    }

    /// Take the estimate `other` back out: an estimate has no breakdown.
    fn minus(self, other: Self) -> Self {
        Self {
            tokens_in: self.tokens_in.saturating_sub(other.tokens_in),
            image_tokens_in: self.image_tokens_in.saturating_sub(other.image_tokens_in),
            tokens_out: self.tokens_out.saturating_sub(other.tokens_out),
            units: self.units.saturating_sub(other.units),
            ..self
        }
    }
}

/// The sum of two counts, absent only when neither was reported.
fn sum(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.saturating_add(b)),
        (one, None) | (None, one) => one,
    }
}

/// What an attempt that ended without an answer owes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unfinished {
    /// Nothing was sent, or the provider refused it: no cost.
    Nothing,
    /// The whole request was sent and its outcome is unknown: the caller's
    /// own estimate of the request.
    Whole,
    /// These upstream calls, out of a split request or a refusal that
    /// reported its usage.
    Calls(Spent),
}

/// The record of one upstream attempt.
#[derive(Debug, Default)]
pub struct Attempt {
    sent: AtomicBool,
    /// A connection to the provider could not be made.
    unreachable: AtomicBool,
    /// Bytes read from the provider's response stream.
    received: AtomicU64,
    /// Bytes of output read from a stream but not forwarded to the client.
    hidden_output: AtomicU64,
    calls: Mutex<Calls>,
}

#[derive(Debug, Default)]
struct Calls {
    /// The request is made of several upstream calls.
    split: bool,
    /// Calls with a known usage.
    done: Option<Spent>,
    /// Calls sent and not answered: how many, and their estimates.
    in_flight: u32,
    open: Spent,
    /// The provider answered at least one call.
    answered: bool,
    /// The latest usage a stream reported before its end.
    stream_usage: Option<Usage>,
}

impl Calls {
    /// Take a call that is no longer in flight out of the open ones.
    fn close(&mut self, estimate: Spent) {
        self.in_flight = self.in_flight.saturating_sub(1);
        self.open = self.open.minus(estimate);
    }
}

impl Attempt {
    fn calls(&self) -> MutexGuard<'_, Calls> {
        // Plain counters: a poisoned lock still holds usable values.
        self.calls.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// What to settle for this attempt. `error` is the error it ended on,
    /// `None` when it was abandoned (a gateway timeout, a client that left).
    ///
    /// A split request owes its completed calls and the ones still in flight,
    /// whatever ended it: the error says how one call ended, not the others.
    /// The exception is a provider that could not be reached and answered
    /// none of the calls.
    #[must_use]
    pub fn unfinished(&self, error: Option<&ProviderError>) -> Unfinished {
        let calls = self.calls();
        if calls.split {
            let unreachable = !calls.answered
                && self.unreachable.load(Ordering::Acquire)
                && matches!(
                    error,
                    Some(ProviderError::Unavailable { .. } | ProviderError::ConnectTimeout { .. })
                );
            let open = (calls.in_flight > 0 && !unreachable).then_some(calls.open);
            return match (calls.done, open) {
                (Some(done), Some(open)) => Unfinished::Calls(done.plus(open)),
                (Some(spent), None) | (None, Some(spent)) => Unfinished::Calls(spent),
                (None, None) => Unfinished::Nothing,
            };
        }
        if error.is_some_and(|e| !e.is_outcome_unknown()) {
            return calls.done.map_or(Unfinished::Nothing, Unfinished::Calls);
        }
        if self.sent.load(Ordering::Acquire) {
            Unfinished::Whole
        } else {
            Unfinished::Nothing
        }
    }

    /// Note the usage a stream reported before its end: the prompt counts a
    /// provider opens with, or running totals. The latest report wins.
    pub fn note_stream_usage(&self, usage: Usage) {
        self.calls().stream_usage = Some(usage);
    }

    /// The latest usage the stream reported before its end.
    #[must_use]
    pub fn stream_usage(&self) -> Option<Usage> {
        self.calls().stream_usage
    }

    /// Note `bytes` read from the provider's response stream, whatever a
    /// translator makes of them: some (keepalives, thinking blocks) produce no
    /// frame for the client.
    pub fn note_received(&self, bytes: usize) {
        self.received.fetch_add(bytes as u64, Ordering::Relaxed);
    }

    /// Bytes noted with [`note_received`](Self::note_received).
    #[must_use]
    pub fn received(&self) -> u64 {
        self.received.load(Ordering::Relaxed)
    }

    /// Note `bytes` of output text the translator read and does not forward
    /// (a thinking block).
    pub fn note_hidden_output(&self, bytes: usize) {
        self.hidden_output
            .fetch_add(bytes as u64, Ordering::Relaxed);
    }

    /// Output bytes noted with [`note_hidden_output`](Self::note_hidden_output).
    #[must_use]
    pub fn hidden_output(&self) -> u64 {
        self.hidden_output.load(Ordering::Relaxed)
    }
}

/// Run `call` with `attempt` as the record the provider layer reports to.
pub async fn scope<F: Future>(attempt: Arc<Attempt>, call: F) -> F::Output {
    CURRENT.scope(attempt, call).await
}

/// The attempt of the running [`scope`], if any. A stream translator keeps it,
/// since the stream outlives the call that opened it.
#[must_use]
pub fn current() -> Option<Arc<Attempt>> {
    CURRENT.try_with(Arc::clone).ok()
}

/// Mark the running attempt as sent. Called right before a request is handed
/// to the HTTP client, which does not say when the connection is ready or how
/// much of the request left. An attempt abandoned while its connection is
/// being set up therefore counts as sent; one whose connection fails ends on
/// an error that says so, and owes nothing.
pub fn mark_sent() {
    let _ = CURRENT.try_with(|attempt| attempt.sent.store(true, Ordering::Release));
}

/// Note that a connection to the provider could not be made: refused, not
/// resolved, or timed out while connecting.
pub fn mark_unreachable() {
    let _ = CURRENT.try_with(|attempt| attempt.unreachable.store(true, Ordering::Release));
}

/// Note the tokens a provider reported for an answer that is not served, such
/// as a refusal, so they are settled although the client gets an error.
pub fn note_refused_usage(tokens_in: u64, tokens_out: u64) {
    note_refused(Spent {
        tokens_in,
        tokens_out,
        ..Spent::default()
    });
}

/// [`note_refused_usage`] for a call whose input holds images, or whose
/// provider reported a breakdown of its tokens.
pub fn note_refused(refused: Spent) {
    if refused.tokens_in == 0 && refused.tokens_out == 0 {
        return;
    }
    let _ = CURRENT.try_with(|attempt| {
        let mut calls = attempt.calls();
        calls.done = Some(calls.done.unwrap_or_default().plus(refused));
    });
}

/// Report that one upstream call of a split request is being sent, expected
/// to use `estimate`. Close it with [`SubCall::completed`] or
/// [`SubCall::failed`]; dropped unclosed, it counts as sent and unanswered.
#[must_use = "close the call with `completed` or `failed`"]
pub fn sub_call(estimate: Spent) -> SubCall {
    let estimate = Spent {
        estimated: true,
        ..estimate
    };
    let attempt = current();
    if let Some(attempt) = &attempt {
        let mut calls = attempt.calls();
        calls.split = true;
        calls.in_flight = calls.in_flight.saturating_add(1);
        calls.open = calls.open.plus(estimate);
    }
    SubCall { attempt, estimate }
}

/// One upstream call of a split request (see [`sub_call`]).
#[derive(Debug)]
pub struct SubCall {
    attempt: Option<Arc<Attempt>>,
    estimate: Spent,
}

impl SubCall {
    /// The call was answered, with `(input, output)` tokens when the provider
    /// reported any; its estimate stands in for a missing report, and says how
    /// much of the input is images.
    pub fn completed(self, reported: Option<(u64, u64)>) {
        let Some(attempt) = &self.attempt else {
            return;
        };
        let spent = match reported {
            Some((tokens_in, tokens_out)) if tokens_in > 0 || tokens_out > 0 => Spent {
                tokens_in,
                image_tokens_in: self.estimate.image_tokens_in.min(tokens_in),
                tokens_out,
                units: self.estimate.units,
                ..Spent::default()
            },
            _ => self.estimate,
        };
        let mut calls = attempt.calls();
        calls.answered = true;
        calls.close(self.estimate);
        calls.done = Some(calls.done.unwrap_or_default().plus(spent));
    }

    /// The call failed. It stays open when `error` leaves its outcome
    /// unknown, and costs nothing otherwise.
    pub fn failed(self, error: &ProviderError) {
        if error.is_outcome_unknown() {
            return;
        }
        if let Some(attempt) = &self.attempt {
            let mut calls = attempt.calls();
            calls.answered |= !matches!(
                error,
                ProviderError::Unavailable { .. } | ProviderError::ConnectTimeout { .. }
            );
            calls.close(self.estimate);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused() -> ProviderError {
        ProviderError::Upstream {
            provider: "p".to_owned(),
            status: 500,
            retryable: true,
            retry_after: None,
        }
    }

    fn timeout() -> ProviderError {
        ProviderError::Timeout {
            provider: "p".to_owned(),
        }
    }

    fn tokens(tokens_in: u64) -> Spent {
        Spent {
            tokens_in,
            ..Spent::default()
        }
    }

    #[tokio::test]
    async fn an_attempt_owes_its_estimate_only_once_sent_and_unanswered() {
        let attempt = Arc::new(Attempt::default());
        assert_eq!(attempt.unfinished(None), Unfinished::Nothing);
        scope(Arc::clone(&attempt), async { mark_sent() }).await;
        assert_eq!(attempt.unfinished(None), Unfinished::Whole);
        assert_eq!(attempt.unfinished(Some(&timeout())), Unfinished::Whole);
        assert_eq!(attempt.unfinished(Some(&refused())), Unfinished::Nothing);
    }

    #[tokio::test]
    async fn a_split_attempt_owes_its_completed_calls_and_the_open_ones() {
        let attempt = Arc::new(Attempt::default());
        scope(Arc::clone(&attempt), async {
            sub_call(tokens(10)).completed(Some((12, 0)));
            sub_call(tokens(20)).completed(None);
            sub_call(tokens(40)).failed(&refused());
            drop(sub_call(tokens(80)));
        })
        .await;
        let owed = Unfinished::Calls(Spent {
            tokens_in: 112,
            estimated: true,
            ..Spent::default()
        });
        // However the attempt ended: a refused part says nothing of the call
        // that was still in flight.
        for error in [None, Some(&timeout()), Some(&refused())] {
            assert_eq!(attempt.unfinished(error), owed);
        }
    }

    #[tokio::test]
    async fn a_split_attempt_with_no_open_call_owes_what_was_reported() {
        let attempt = Arc::new(Attempt::default());
        scope(Arc::clone(&attempt), async {
            sub_call(tokens(40)).failed(&refused());
        })
        .await;
        assert_eq!(attempt.unfinished(Some(&refused())), Unfinished::Nothing);
        scope(Arc::clone(&attempt), async {
            sub_call(tokens(10)).completed(Some((12, 0)));
        })
        .await;
        assert_eq!(
            attempt.unfinished(Some(&refused())),
            Unfinished::Calls(tokens(12))
        );
    }

    #[tokio::test]
    async fn a_provider_out_of_reach_costs_nothing_unless_it_answered_a_call() {
        let unreachable = ProviderError::Unavailable {
            provider: "p".to_owned(),
        };
        let attempt = Arc::new(Attempt::default());
        scope(Arc::clone(&attempt), async {
            drop(sub_call(tokens(80)));
            let call = sub_call(tokens(10));
            mark_unreachable();
            call.failed(&unreachable);
        })
        .await;
        assert_eq!(attempt.unfinished(Some(&unreachable)), Unfinished::Nothing);
        // Another call ran into its timeout, so that one was sent.
        assert_ne!(attempt.unfinished(Some(&timeout())), Unfinished::Nothing);
        scope(Arc::clone(&attempt), async {
            sub_call(tokens(1)).failed(&refused());
        })
        .await;
        assert_ne!(attempt.unfinished(Some(&unreachable)), Unfinished::Nothing);
    }

    #[tokio::test]
    async fn a_refusal_owes_the_usage_it_reported() {
        let attempt = Arc::new(Attempt::default());
        scope(Arc::clone(&attempt), async {
            mark_sent();
            note_refused_usage(25, 3);
        })
        .await;
        assert_eq!(
            attempt.unfinished(Some(&refused())),
            Unfinished::Calls(Spent {
                tokens_in: 25,
                tokens_out: 3,
                ..Spent::default()
            })
        );
    }

    #[test]
    fn reports_outside_a_scope_do_nothing() {
        mark_sent();
        note_refused_usage(1, 1);
        sub_call(tokens(1)).completed(None);
        assert!(current().is_none());
    }
}
