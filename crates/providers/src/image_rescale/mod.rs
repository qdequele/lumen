//! Opt-in rescaling of inline images before they are sent to a model
//! (ADR 031).
//!
//! [`probe`] reads an image's size from its header for next to nothing;
//! [`Rescaler`] does the work off the async runtime, within a memory budget
//! shared by the whole process. Neither ever fails a request: an image that
//! cannot be handled is reported as such and the caller sends the original.
//!
//! Image bytes are request content: never logged, never in an error.

mod decode;
mod probe;

use std::cell::Cell;
use std::sync::Arc;

use tokio::sync::Semaphore;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

pub use decode::fit;
pub use probe::{probe, Format, ImageInfo};

/// Smallest accepted limit for the longest side, in pixels.
pub const MIN_MAX_SIDE: u32 = 64;
/// Largest accepted limit for the longest side, in pixels.
pub const MAX_MAX_SIDE: u32 = 16_384;

/// Bytes per permit of the memory budget.
const PERMIT_BYTES: u64 = 1024;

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
    memory: Arc<Semaphore>,
    total_permits: u32,
    /// Least an image reserves, so that small images cannot take every core.
    min_permits: u32,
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
        let cores = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
        let at_once = u32::try_from(cores / 2).unwrap_or(u32::MAX).max(1);
        let total_permits =
            u32::try_from(limits.max_memory_bytes / PERMIT_BYTES).unwrap_or(u32::MAX);
        Self {
            limits,
            memory: Arc::new(Semaphore::new(
                usize::try_from(total_permits).unwrap_or(Semaphore::MAX_PERMITS),
            )),
            total_permits,
            min_permits: (total_permits / at_once).max(1),
        }
    }

    /// The same budget with other `limits`. Images being decoded keep
    /// counting against it, unless its size itself changed: a new budget then
    /// starts empty.
    #[must_use]
    pub fn with_limits(&self, limits: RescaleLimits) -> Self {
        if limits.max_memory_bytes == self.limits.max_memory_bytes {
            Self {
                limits,
                ..self.clone()
            }
        } else {
            Self::new(limits)
        }
    }

    /// The bounds in force.
    #[must_use]
    pub fn limits(&self) -> RescaleLimits {
        self.limits
    }

    /// The memory permits `info` needs, or `None` when it cannot be decoded
    /// within the limits.
    fn permits(&self, info: &ImageInfo, encoded: u64, max_side: u32) -> Option<(u32, u64)> {
        if info.pixels() > self.limits.max_pixels {
            return None;
        }
        let bytes = decode::memory_needed(info, encoded, max_side);
        let permits = u32::try_from(bytes.div_ceil(PERMIT_BYTES)).ok()?;
        (permits <= self.total_permits).then(|| (permits.max(self.min_permits), bytes))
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
            .permits(info, url.len() as u64 / 4 * 3, max_side)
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
        let (permits, max_alloc) = self
            .permits(info, url.len() as u64 / 4 * 3, max_side)
            .ok_or(Outcome::OverLimit)?;
        // Stops the work when this future ends early, whatever the reason.
        let stop = cancel.child_token();
        let _stop_on_drop = stop.clone().drop_guard();
        let (source, info) = (Arc::clone(source), *info);
        let work = async move {
            let permit = Arc::clone(&self.memory)
                .acquire_many_owned(permits)
                .await
                .map_err(|_| Outcome::Failed)?;
            tokio::task::spawn_blocking(move || {
                // Held until the work ends, whether or not anyone still waits.
                let _permit = permit;
                let url = read(&source, at).ok_or(Outcome::Failed)?;
                contained(|| decode::rescale(url, &info, max_side, max_alloc, &stop))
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
