//! Opt-in rescaling of inline images before they are sent to a model
//! (ADR 031).
//!
//! [`probe`] reads an image's size from its header for next to nothing;
//! [`Rescaler`] does the work off the async runtime, within a memory budget
//! shared by the whole process. Neither ever fails a request: an image that
//! cannot be handled is reported as such and the caller sends the original.
//!
//! Image bytes are request content: never logged, never in an error.

mod budget;
mod decode;
mod probe;

use std::cell::Cell;
use std::sync::Arc;

use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use budget::Budget;
pub use decode::fit;
pub use probe::{probe, Format, ImageInfo};

/// Smallest accepted limit for the longest side, in pixels.
pub const MIN_MAX_SIDE: u32 = 64;
/// Largest accepted limit for the longest side, in pixels.
pub const MAX_MAX_SIDE: u32 = 16_384;

/// The bounds of the decoding work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RescaleLimits {
    /// Most pixels of one image.
    pub max_pixels: u64,
    /// Most pixels decoded for one request.
    pub max_total_pixels: u64,
    /// Most bytes held by all the images being decoded at one time.
    pub max_memory_bytes: u64,
}

impl Default for RescaleLimits {
    fn default() -> Self {
        Self {
            max_pixels: 50_000_000,
            max_total_pixels: 200_000_000,
            max_memory_bytes: 256 * 1024 * 1024,
        }
    }
}

/// What happened to one image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Rescaled: the model gets a smaller image.
    Rescaled,
    /// Already within the limit: sent as it is.
    WithinLimit,
    /// Not an inline JPEG, PNG or still WebP image: sent as it is.
    Unsupported,
    /// Too large to decode within the limits: sent as it is.
    OverLimit,
    /// Could not be decoded: sent as it is.
    Failed,
    /// The new file would be too much larger: sent as it is.
    Larger,
    /// Not done in time: sent as it is.
    Busy,
    /// The client went away.
    Cancelled,
}

impl Outcome {
    /// The metric label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Rescaled => "rescaled",
            Self::WithinLimit => "within_limit",
            Self::Unsupported => "unsupported",
            Self::OverLimit => "over_limit",
            Self::Failed => "failed",
            Self::Larger => "larger",
            Self::Busy => "busy",
            Self::Cancelled => "cancelled",
        }
    }
}

/// A rescaled image.
#[derive(Clone, PartialEq, Eq)]
pub struct Rescaled {
    /// The new image as a `data:` URI.
    pub url: String,
    /// Size of the original file, in bytes.
    pub bytes_in: u64,
    /// Size of the new file, in bytes.
    pub bytes_out: u64,
}

/// Sizes only: the URI is request content.
impl std::fmt::Debug for Rescaled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Rescaled")
            .field("bytes_in", &self.bytes_in)
            .field("bytes_out", &self.bytes_out)
            .finish_non_exhaustive()
    }
}

/// Where an image sits in a request: the message or item, then the part.
pub type ImageLocation = (usize, usize);

/// Reads the URL of an image out of a request. The request itself is shared
/// with the blocking pool, so that nothing is copied to get there.
pub type ReadImage<S> = fn(&S, ImageLocation) -> Option<&str>;

/// Rescales images within a memory budget. Cheap to clone; clones share the
/// budget.
#[derive(Debug, Clone)]
pub struct Rescaler {
    limits: RescaleLimits,
    memory: Arc<Budget>,
}

impl Default for Rescaler {
    fn default() -> Self {
        Self::new(RescaleLimits::default())
    }
}

impl Rescaler {
    /// A rescaler with its own memory budget.
    #[must_use]
    pub fn new(limits: RescaleLimits) -> Self {
        Self {
            limits,
            memory: Arc::new(Budget::new(limits.max_memory_bytes)),
        }
    }

    /// The same budget under other `limits`, for a config reload. Its size
    /// changes for every clone, and images being decoded keep counting: after
    /// a cut, no other image starts until there is room under the new size.
    #[must_use]
    pub fn with_limits(&self, limits: RescaleLimits) -> Self {
        self.memory.resize(limits.max_memory_bytes);
        Self {
            limits,
            memory: Arc::clone(&self.memory),
        }
    }

    /// The bounds in force.
    #[must_use]
    pub fn limits(&self) -> RescaleLimits {
        self.limits
    }

    /// The bytes `info` needs, or `None` when it cannot be decoded within the
    /// limits.
    fn bytes_needed(&self, info: &ImageInfo, encoded: u64, max_side: u32) -> Option<u64> {
        if info.pixels() > self.limits.max_pixels {
            return None;
        }
        let bytes = decode::memory_needed(info, encoded, max_side);
        (bytes <= self.limits.max_memory_bytes).then_some(bytes)
    }

    /// Most bytes that rescaling `url` holds at one time.
    #[must_use]
    pub fn memory_needed(url: &str, info: &ImageInfo, max_side: u32) -> u64 {
        decode::memory_needed(info, url.len() as u64 / 4 * 3, max_side)
    }

    /// What [`rescale`](Self::rescale) would do with `url`, from its header
    /// `info` alone: [`Outcome::Rescaled`] when there is work to do.
    #[must_use]
    pub fn plan(&self, url: &str, info: Option<&ImageInfo>, max_side: u32) -> Outcome {
        let Some(info) = info else {
            return Outcome::Unsupported;
        };
        if info.longest_side() <= max_side {
            Outcome::WithinLimit
        } else if self
            .bytes_needed(info, url.len() as u64 / 4 * 3, max_side)
            .is_none()
        {
            Outcome::OverLimit
        } else {
            Outcome::Rescaled
        }
    }

    /// Rescale the image that `read` finds at `at` in `source`, whose header is `info`, so
    /// that its longest side is `max_side`, by `deadline`. Dropping the
    /// future stops the work at its next step.
    ///
    /// # Errors
    /// The [`Outcome`] that says why there is no new image. The caller sends
    /// the original.
    pub async fn rescale<S: Send + Sync + 'static>(
        &self,
        source: &Arc<S>,
        (at, read): (ImageLocation, ReadImage<S>),
        info: &ImageInfo,
        max_side: u32,
        deadline: Instant,
        cancel: &CancellationToken,
    ) -> Result<Rescaled, Outcome> {
        let url = read(source, at).ok_or(Outcome::Failed)?;
        match self.plan(url, Some(info), max_side) {
            Outcome::Rescaled => {}
            other => return Err(other),
        }
        let bytes = self
            .bytes_needed(info, url.len() as u64 / 4 * 3, max_side)
            .ok_or(Outcome::OverLimit)?;
        // Stops the work when this future ends early, whatever the reason.
        let stop = cancel.child_token();
        let _stop_on_drop = stop.clone().drop_guard();
        let (source, info) = (Arc::clone(source), *info);
        let work = async move {
            let reserved = self.memory.reserve(bytes).await.ok_or(Outcome::OverLimit)?;
            tokio::task::spawn_blocking(move || {
                // Held until the work ends, whether or not anyone still waits.
                let _reserved = reserved;
                let url = read(&source, at).ok_or(Outcome::Failed)?;
                contained(|| decode::rescale(url, &info, max_side, bytes, &stop))
                    .unwrap_or(Err(Outcome::Failed))
            })
            .await
            .unwrap_or(Err(Outcome::Failed))
        };
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(Outcome::Cancelled),
            result = tokio::time::timeout_at(deadline, work) => result.unwrap_or(Err(Outcome::Busy)),
        }
    }
}

thread_local! {
    static DECODING: Cell<bool> = const { Cell::new(false) };
}

/// Whether the current thread is running an image decoder, whose panics are
/// contained. The process panic hook asks before it aborts (ADR 031,
/// section 8).
#[must_use]
pub fn is_decoding() -> bool {
    DECODING.get()
}

/// Run `work`, turning a panic into `None`.
fn contained<T>(work: impl FnOnce() -> T) -> Option<T> {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            DECODING.set(false);
        }
    }
    DECODING.set(true);
    let _reset = Reset;
    // Nothing `work` borrows is used after a panic.
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)).ok()
}

/// For tests outside this module: panic the way a decoder bug would.
#[doc(hidden)]
pub fn panic_contained() -> bool {
    contained(|| panic!("simulated decoder bug")).is_none()
}

#[cfg(test)]
mod tests;
