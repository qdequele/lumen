//! The memory shared by all the images being decoded.

use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::sync::Arc;

use tokio::sync::{Mutex, Notify};

/// A count of bytes in use under a limit that can change while they are.
#[derive(Debug)]
pub(super) struct Budget {
    /// Held by the image next to start, so that images start in the order
    /// they came and a large one is not overtaken for ever.
    turn: Mutex<()>,
    /// Something was given back, or the limit changed.
    changed: Notify,
    used: AtomicU64,
    total: AtomicU64,
    running: AtomicU64,
    /// Most images at a time, so that small ones cannot take every core.
    at_once: u64,
}

/// Bytes in use, given back when dropped.
#[derive(Debug)]
pub(super) struct Reserved {
    budget: Arc<Budget>,
    bytes: u64,
}

impl Drop for Reserved {
    fn drop(&mut self) {
        self.budget.used.fetch_sub(self.bytes, SeqCst);
        self.budget.running.fetch_sub(1, SeqCst);
        self.budget.changed.notify_one();
    }
}

impl Budget {
    pub(super) fn new(total: u64) -> Self {
        let cores = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
        Self::with_at_once(total, (cores as u64 / 2).max(1))
    }

    pub(super) fn with_at_once(total: u64, at_once: u64) -> Self {
        Self {
            turn: Mutex::new(()),
            changed: Notify::new(),
            used: AtomicU64::new(0),
            total: AtomicU64::new(total),
            running: AtomicU64::new(0),
            at_once,
        }
    }

    /// Change the limit. What is in use stays counted.
    pub(super) fn resize(&self, total: u64) {
        self.total.store(total, SeqCst);
        self.changed.notify_one();
    }

    /// Wait for `bytes` and for one of the places. `None` when the limit is below `bytes`.
    pub(super) async fn reserve(self: &Arc<Self>, bytes: u64) -> Option<Reserved> {
        let _turn = self.turn.lock().await;
        loop {
            let total = self.total.load(SeqCst);
            if bytes > total {
                return None;
            }
            // Only the holder of the turn adds, so neither can go over.
            let room = self.used.load(SeqCst).saturating_add(bytes) <= total
                && self.running.load(SeqCst) < self.at_once;
            if room {
                self.used.fetch_add(bytes, SeqCst);
                self.running.fetch_add(1, SeqCst);
                return Some(Reserved {
                    budget: Arc::clone(self),
                    bytes,
                });
            }
            // A change since the load above is kept, and ends this at once.
            self.changed.notified().await;
        }
    }

    #[cfg(test)]
    pub(super) fn used(&self) -> u64 {
        self.used.load(SeqCst)
    }
}
