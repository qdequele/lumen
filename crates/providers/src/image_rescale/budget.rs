//! The memory shared by all the images being decoded.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use tokio::sync::Notify;

/// A count of bytes in use under a limit that can change while they are.
#[derive(Debug)]
pub(super) struct Budget {
    /// Held by the image next to start, so that images start in the order
    /// they came and a large one is not overtaken for ever.
    turn: tokio::sync::Mutex<()>,
    /// Something was given back, or the limit changed.
    changed: Notify,
    /// Locked for a few instructions, never across an await.
    state: Mutex<State>,
    /// Most images at a time, so that small ones cannot take every core.
    at_once: u64,
}

#[derive(Debug)]
struct State {
    total: u64,
    used: u64,
    running: u64,
}

/// Bytes in use, given back when dropped.
#[derive(Debug)]
pub(super) struct Reserved {
    budget: Arc<Budget>,
    bytes: u64,
}

impl Drop for Reserved {
    fn drop(&mut self) {
        {
            let mut state = self.budget.state();
            state.used -= self.bytes;
            state.running -= 1;
        }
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
            turn: tokio::sync::Mutex::new(()),
            changed: Notify::new(),
            state: Mutex::new(State {
                total,
                used: 0,
                running: 0,
            }),
            at_once,
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        // Nothing panics while it is held.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Change the limit. What is in use stays counted.
    pub(super) fn resize(&self, total: u64) {
        self.state().total = total;
        self.changed.notify_one();
    }

    /// Wait for `bytes` and for one of the places. `None` when the limit is
    /// below `bytes`.
    pub(super) async fn reserve(self: &Arc<Self>, bytes: u64) -> Option<Reserved> {
        let _turn = self.turn.lock().await;
        loop {
            {
                let mut state = self.state();
                if bytes > state.total {
                    return None;
                }
                if state.used.saturating_add(bytes) <= state.total && state.running < self.at_once {
                    state.used += bytes;
                    state.running += 1;
                    return Some(Reserved {
                        budget: Arc::clone(self),
                        bytes,
                    });
                }
            }
            // A change since the check above is kept, and ends this at once.
            self.changed.notified().await;
        }
    }

    #[cfg(test)]
    pub(super) fn used(&self) -> u64 {
        self.state().used
    }
}
