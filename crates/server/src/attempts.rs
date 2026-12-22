//! The upstream attempts of one request, and what each still owes (ADR 030).
//!
//! Every handler reaches a provider through
//! [`RequestKeys::attempt`](crate::byok::RequestKeys::attempt), which runs
//! each call inside a [`Called`]. A call made on a platform key that ends
//! without an answer (an error, a gateway timeout that drops it, a client that
//! leaves) leaves a [`Record`] in the request's [`AttemptLog`] when it owes
//! something. [`Accounting`](crate::accounting::Accounting) owns the log and
//! settles the records when it closes. An answered call leaves none: the
//! request's own outcome settles it.

use lumen_core::attempt::{self, Attempt, Unfinished};
use lumen_core::{GatewayError, ProviderError};
use std::future::Future;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

/// The attempts of one request that ended without an answer and owe
/// something. Empty (and without any allocation) for a request whose calls
/// were all answered, refused or never sent.
#[derive(Debug, Default)]
pub struct AttemptLog {
    records: Mutex<Vec<Record>>,
    /// Attempts started on a platform key.
    started: AtomicU32,
}

/// One attempt that ended without an answer and owes something.
#[derive(Debug)]
pub(crate) struct Record {
    /// Gateway id of the model called, whose prices apply.
    pub(crate) model: String,
    /// The provider called.
    pub(crate) provider: String,
    /// What it owes; never [`Unfinished::Nothing`].
    pub(crate) owed: Unfinished,
    /// The status of the error it ended on; `None` when the attempt was
    /// dropped (a gateway timeout, or the client left).
    pub(crate) status: Option<u16>,
    /// When it ended.
    pub(crate) at: Instant,
    /// Whether no other attempt was started after it.
    pub(crate) last: bool,
    order: u32,
}

impl AttemptLog {
    /// An empty log.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            records: Mutex::new(Vec::new()),
            started: AtomicU32::new(0),
        }
    }

    /// Take the records, in the order the attempts ended.
    pub(crate) fn take(&self) -> Vec<Record> {
        // Plain records: a poisoned lock still holds usable ones.
        let mut records =
            std::mem::take(&mut *self.records.lock().unwrap_or_else(PoisonError::into_inner));
        let started = self.started.load(Ordering::Relaxed);
        for record in &mut records {
            record.last = record.order == started;
        }
        records
    }
}

/// The target of an upstream call, and the log its unfinished calls go to.
#[derive(Debug, Clone, Copy)]
pub struct Called<'a> {
    /// Provider instance name.
    pub provider: &'a str,
    /// Gateway id of the model called.
    pub model: &'a str,
    /// The request's log.
    pub log: &'a AttemptLog,
}

impl Called<'_> {
    /// Run a call made on a platform key, and log what it owes if it does not
    /// end in an answer. Dropping the returned future counts as such an end.
    pub(crate) async fn on_platform_key<T, F>(&self, call: F) -> Result<T, ProviderError>
    where
        F: Future<Output = Result<T, ProviderError>>,
    {
        let order = self.log.started.fetch_add(1, Ordering::Relaxed) + 1;
        let mut open = OpenAttempt {
            called: *self,
            attempt: Arc::new(Attempt::default()),
            order,
            closed: false,
        };
        let result = attempt::scope(Arc::clone(&open.attempt), call).await;
        open.closed = true;
        if let Err(error) = &result {
            open.log(Some(error));
        }
        result
    }

    /// Run a call made on a team's own key. It owes nothing whatever happens;
    /// the attempt is still there for what a stream reports about itself.
    pub(crate) async fn on_team_key<T, F>(&self, call: F) -> Result<T, ProviderError>
    where
        F: Future<Output = Result<T, ProviderError>>,
    {
        attempt::scope(Arc::new(Attempt::default()), call).await
    }
}

/// A running platform-key call. Dropped before it is `closed`, it was
/// abandoned: the drop logs it.
struct OpenAttempt<'a> {
    called: Called<'a>,
    attempt: Arc<Attempt>,
    order: u32,
    closed: bool,
}

impl OpenAttempt<'_> {
    fn log(&self, error: Option<&ProviderError>) {
        let owed = self.attempt.unfinished(error);
        if owed == Unfinished::Nothing {
            return;
        }
        let status = error.map(|error| {
            GatewayError::from_provider(self.called.provider, error.clone()).http_status()
        });
        let record = Record {
            model: self.called.model.to_owned(),
            provider: self.called.provider.to_owned(),
            owed,
            status,
            at: Instant::now(),
            last: false,
            order: self.order,
        };
        self.called
            .log
            .records
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(record);
    }
}

impl Drop for OpenAttempt<'_> {
    fn drop(&mut self) {
        if !self.closed {
            self.log(None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn called(log: &AttemptLog) -> Called<'_> {
        Called {
            provider: "p",
            model: "p/m",
            log,
        }
    }

    async fn sent_then_silent() -> Result<(), ProviderError> {
        attempt::mark_sent();
        std::future::pending().await
    }

    fn sent_then(error: ProviderError) -> impl Future<Output = Result<(), ProviderError>> {
        std::future::poll_fn(move |_| {
            attempt::mark_sent();
            std::task::Poll::Ready(Err(error.clone()))
        })
    }

    #[tokio::test]
    async fn an_abandoned_call_is_logged_only_once_it_was_sent() {
        let log = AttemptLog::new();
        let target = called(&log);
        let never_sent = target.on_platform_key(std::future::pending::<Result<(), _>>());
        let _ = tokio::time::timeout(Duration::from_millis(5), never_sent).await;
        assert!(log.take().is_empty());

        let target = called(&log);
        let sent = target.on_platform_key(sent_then_silent());
        let _ = tokio::time::timeout(Duration::from_millis(5), sent).await;
        let records = log.take();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].owed, Unfinished::Whole);
        assert_eq!((records[0].status, records[0].last), (None, true));
    }

    #[tokio::test]
    async fn an_answered_call_owes_nothing_and_a_timed_out_one_keeps_its_status() {
        let log = AttemptLog::new();
        let refused = ProviderError::Upstream {
            provider: "p".to_owned(),
            status: 503,
            retryable: true,
            retry_after: None,
        };
        let timeout = ProviderError::Timeout {
            provider: "p".to_owned(),
        };
        let _ = called(&log).on_platform_key(sent_then(timeout)).await;
        let _ = called(&log).on_platform_key(sent_then(refused)).await;
        let records = log.take();
        assert_eq!(records.len(), 1);
        assert_eq!((records[0].status, records[0].last), (Some(504), false));
    }

    #[tokio::test]
    async fn a_team_key_call_is_never_logged() {
        let log = AttemptLog::new();
        let target = called(&log);
        let sent = target.on_team_key(sent_then_silent());
        let _ = tokio::time::timeout(Duration::from_millis(5), sent).await;
        assert!(log.take().is_empty());
    }
}
