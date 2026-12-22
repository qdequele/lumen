//! Rescaling the images of a request before they are sent (ADR 031).
//!
//! [`ImageRescale`] holds the settings (hot-swapped by a reload). A handler
//! reads the caller's [`Choice`], then builds one [`RescalePlan`] for the
//! request: what each attempt's model gets, decided from the image headers
//! alone, so that admission can reserve the right estimate. The images are
//! rescaled after admission, once per distinct limit, and put into the copy
//! of the request each attempt already makes. With rescaling off, or no image
//! to rescale, a plan is empty and every call on it does nothing.
//!
//! Images are request content: never logged, never in an error.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::http::HeaderMap;
use lumen_core::decisions::{Input, Part};
use lumen_core::{
    tokens, ChatRequest, ContentPart, DecisionRequest, DocumentKind, EmbedInput, EmbedItem,
    EmbedRequest, GatewayError, MessageContent, OcrRequest,
};
use lumen_providers::image_rescale::{
    fit, probe, ImageInfo, ImageLocation, Outcome, Rescaled, Rescaler, MAX_MAX_SIDE, MIN_MAX_SIDE,
};
use lumen_router::executor::Link;
use lumen_telemetry::ImageRescaleMetrics;
use tokio::sync::OnceCell;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::accounting::Accounting;
use crate::config::Config;
use crate::images::ImageJob;
use crate::state::AppState;

/// The request header that sets the longest side of the images sent, or
/// `off`.
pub const MAX_SIDE_HEADER: &str = "x-lumen-image-max-side";

/// The `[image_rescale]` section and every model's `image_max_side`.
#[derive(Debug, Default)]
pub struct ImageRescale {
    enabled: bool,
    rescaler: Rescaler,
    models: HashMap<String, u32>,
}

impl ImageRescale {
    /// Whether rescaling is on.
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Build from a loaded config, with a new memory budget.
    #[must_use]
    pub fn from_config(config: &Config) -> Self {
        Self::build(config, Rescaler::new(config.image_rescale.limits()))
    }

    /// The settings of a reloaded config, keeping the memory budget that
    /// images already being decoded count against.
    #[must_use]
    pub fn updated(&self, config: &Config) -> Self {
        let limits = config.image_rescale.limits();
        Self::build(config, self.rescaler.with_limits(limits))
    }

    fn build(config: &Config, rescaler: Rescaler) -> Self {
        let models = config
            .providers
            .iter()
            .flat_map(|p| &p.models)
            .filter_map(|m| m.image_max_side.map(|side| (m.id.clone(), side)))
            .collect();
        Self {
            enabled: config.image_rescale.enabled,
            rescaler,
            models,
        }
    }
}

/// What applies to a request when rescaling is on.
#[derive(Debug)]
pub struct Choice {
    settings: Arc<ImageRescale>,
    request: RequestLimit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RequestLimit {
    /// No header: each model's own setting.
    Unset,
    Off,
    MaxSide(u32),
}

impl Choice {
    /// Read the request header against the current settings. `None`: nothing
    /// to rescale.
    ///
    /// # Errors
    /// `LM-1001` for a value that is not `off` or a number in range, and for
    /// a number while rescaling is disabled: sending the full image would
    /// hide a cost the caller asked to avoid.
    pub fn read(state: &AppState, headers: &HeaderMap) -> Result<Option<Self>, GatewayError> {
        let request = parse_header(headers)?;
        let settings = state.image_rescale.load();
        if !settings.enabled {
            return match request {
                RequestLimit::MaxSide(_) => Err(GatewayError::InvalidRequest(format!(
                    "`{MAX_SIDE_HEADER}`: image rescaling is not enabled on this gateway"
                ))),
                _ => Ok(None),
            };
        }
        if request == RequestLimit::Off {
            return Ok(None);
        }
        Ok(Some(Self {
            settings: Arc::clone(&settings),
            request,
        }))
    }

    fn side_for(&self, model: &str, use_model_setting: bool) -> Option<u32> {
        match self.request {
            RequestLimit::MaxSide(side) => Some(side),
            RequestLimit::Unset if use_model_setting => self.settings.models.get(model).copied(),
            _ => None,
        }
    }
}

fn parse_header(headers: &HeaderMap) -> Result<RequestLimit, GatewayError> {
    let Some(value) = headers.get(MAX_SIDE_HEADER) else {
        return Ok(RequestLimit::Unset);
    };
    let value = value.to_str().unwrap_or_default().trim();
    if value.eq_ignore_ascii_case("off") {
        return Ok(RequestLimit::Off);
    }
    value
        .parse()
        .ok()
        .filter(|side| (MIN_MAX_SIDE..=MAX_MAX_SIDE).contains(side))
        .map(RequestLimit::MaxSide)
        .ok_or_else(|| {
            GatewayError::InvalidRequest(format!(
                "`{MAX_SIDE_HEADER}` must be `off` or a number of pixels from {MIN_MAX_SIDE} to \
                 {MAX_MAX_SIDE}"
            ))
        })
}

/// One image of a request.
#[derive(Debug, Clone, Copy)]
pub struct ImageRef<'a> {
    at: ImageLocation,
    url: &'a str,
    /// Whether the caller asked for `"detail": "low"`.
    low_detail: bool,
}

/// A request whose images can be rescaled.
pub trait RequestImages: Send + Sync + 'static {
    /// Whether a model's own `image_max_side` applies.
    const USES_MODEL_SETTING: bool = true;
    /// Whether the gateway downloads the images given by URL, after admission.
    const DOWNLOADS_IMAGES: bool = false;

    /// The images that may be rescaled.
    fn images(&self) -> Vec<ImageRef<'_>>;

    /// The URL of the image at `at`.
    fn image_at(&self, at: ImageLocation) -> Option<&str>;

    /// Put `url` in place of the image at `at`.
    fn replace_image(&mut self, at: ImageLocation, url: &str);
}

/// The images among the content `parts` of message or item `outer`.
fn part_images(outer: usize, parts: &[ContentPart]) -> impl Iterator<Item = ImageRef<'_>> {
    parts.iter().enumerate().filter_map(move |(i, part)| {
        part.image().map(|image| ImageRef {
            at: (outer, i),
            url: &image.url,
            low_detail: image.detail.as_deref() == Some("low"),
        })
    })
}

impl RequestImages for ChatRequest {
    fn images(&self) -> Vec<ImageRef<'_>> {
        self.messages
            .iter()
            .enumerate()
            .filter_map(|(i, message)| match message.content.as_ref()? {
                MessageContent::Parts(parts) => Some(part_images(i, parts)),
                MessageContent::Text(_) => None,
            })
            .flatten()
            .collect()
    }

    fn image_at(&self, (message, part): ImageLocation) -> Option<&str> {
        match self.messages.get(message)?.content.as_ref()? {
            MessageContent::Parts(parts) => parts.get(part)?.image().map(|i| i.url.as_str()),
            MessageContent::Text(_) => None,
        }
    }

    fn replace_image(&mut self, (message, part): ImageLocation, url: &str) {
        let content = self.messages.get_mut(message).map(|m| &mut m.content);
        if let Some(Some(MessageContent::Parts(parts))) = content {
            if let Some(image) = parts.get_mut(part).and_then(ContentPart::image_mut) {
                url.clone_into(&mut image.url);
            }
        }
    }
}

impl RequestImages for EmbedRequest {
    /// Under `[image_fetch]`; without it such a request is refused.
    const DOWNLOADS_IMAGES: bool = true;

    fn images(&self) -> Vec<ImageRef<'_>> {
        let EmbedInput::Multi(items) = &self.input else {
            return Vec::new();
        };
        items
            .iter()
            .enumerate()
            .filter_map(|(i, item)| match item {
                EmbedItem::Parts(parts) => Some(part_images(i, parts)),
                EmbedItem::Text(_) => None,
            })
            .flatten()
            .collect()
    }

    fn image_at(&self, (item, part): ImageLocation) -> Option<&str> {
        match &self.input {
            EmbedInput::Multi(items) => match items.get(item)? {
                EmbedItem::Parts(parts) => parts.get(part)?.image().map(|i| i.url.as_str()),
                EmbedItem::Text(_) => None,
            },
            _ => None,
        }
    }

    fn replace_image(&mut self, (item, part): ImageLocation, url: &str) {
        if let EmbedInput::Multi(items) = &mut self.input {
            if let Some(EmbedItem::Parts(parts)) = items.get_mut(item) {
                if let Some(image) = parts.get_mut(part).and_then(ContentPart::image_mut) {
                    url.clone_into(&mut image.url);
                }
            }
        }
    }
}

impl RequestImages for ImageJob {
    /// None for an edit with a `mask`: the mask and the image must keep the
    /// same size (ADR 031, section 5).
    fn images(&self) -> Vec<ImageRef<'_>> {
        match self {
            Self::Edit(req) if req.mask.is_none() => req
                .images
                .iter()
                .enumerate()
                .map(|(i, image)| ImageRef {
                    at: (i, 0),
                    url: &image.image_url,
                    low_detail: false,
                })
                .collect(),
            _ => Vec::new(),
        }
    }

    fn image_at(&self, (image, _): ImageLocation) -> Option<&str> {
        match self {
            Self::Edit(req) => req.images.get(image).map(|i| i.image_url.as_str()),
            Self::Generate(_) => None,
        }
    }

    fn replace_image(&mut self, (image, _): ImageLocation, url: &str) {
        if let Self::Edit(req) = self {
            if let Some(image) = req.images.get_mut(image) {
                url.clone_into(&mut image.image_url);
            }
        }
    }
}

impl RequestImages for DecisionRequest {
    fn images(&self) -> Vec<ImageRef<'_>> {
        let Input::Messages(parts) = self.input() else {
            return Vec::new();
        };
        parts
            .iter()
            .enumerate()
            .filter_map(|(i, part)| match part {
                Part::Image(image) => Some(ImageRef {
                    at: (i, 0),
                    url: &image.data_url,
                    low_detail: image.detail.as_deref() == Some("low"),
                }),
                Part::Text(_) => None,
            })
            .collect()
    }

    fn image_at(&self, (part, _): ImageLocation) -> Option<&str> {
        match self.input() {
            Input::Messages(parts) => match parts.get(part)? {
                Part::Image(image) => Some(&image.data_url),
                Part::Text(_) => None,
            },
            _ => None,
        }
    }

    fn replace_image(&mut self, (part, _): ImageLocation, url: &str) {
        if let Some(image) = self.image_mut(part) {
            url.clone_into(&mut image.data_url);
        }
    }
}

impl RequestImages for OcrRequest {
    /// Only the request header rescales for OCR (ADR 031, section 3).
    const USES_MODEL_SETTING: bool = false;

    fn images(&self) -> Vec<ImageRef<'_>> {
        self.source()
            .filter(|source| source.kind == DocumentKind::Image)
            .map(|source| ImageRef {
                at: (0, 0),
                url: source.url,
                low_detail: false,
            })
            .into_iter()
            .collect()
    }

    fn image_at(&self, _: ImageLocation) -> Option<&str> {
        self.source().map(|source| source.url)
    }

    fn replace_image(&mut self, _: ImageLocation, url: &str) {
        self.document = self.document.with_url(url.to_owned());
    }
}

/// What each attempt of one request does with the images.
#[derive(Debug, Default)]
pub struct RescalePlan(Option<Box<Active>>);

#[derive(Debug)]
struct Active {
    rescaler: Rescaler,
    metrics: ImageRescaleMetrics,
    images: Vec<Known>,
    /// For each attempt, its entry in `targets`.
    attempts: Vec<Option<usize>>,
    /// One entry per distinct limit, so that two attempts with the same one
    /// share the work.
    targets: Vec<RescaleTarget>,
}

/// An image, without its bytes.
#[derive(Debug, Clone, Copy)]
struct Known {
    at: ImageLocation,
    low_detail: bool,
    info: Option<ImageInfo>,
    /// Still to be downloaded, so of any size.
    to_download: bool,
}

impl Known {
    fn detail(&self) -> Option<&'static str> {
        self.low_detail.then_some("low")
    }

    /// The estimate for this image at another size.
    fn tokens(&self, (width, height): (u32, u32)) -> u64 {
        tokens::estimate_sized_image_tokens(self.detail(), width, height)
    }
}

fn is_inline(url: &str) -> bool {
    url.get(..5)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("data:"))
}

/// Longest rescaling the images of one attempt may take, waiting included.
const MAX_TIME: Duration = Duration::from_secs(10);
/// A size with the highest estimate there is: larger images are fitted into
/// it before they are counted.
const MOST_TOKENS_SIZE: (u32, u32) = (2048, 768);
/// Largest file accepted from an image that was smaller: under every
/// provider's limit, the lowest being 5 MB of base64.
const MAX_GROWN_FILE: u64 = 3 * 1024 * 1024;
/// Most bytes the images of one attempt may grow by, together.
const MAX_GROWTH: u64 = 4 * 1024 * 1024;

#[derive(Debug)]
struct RescaleTarget {
    max_side: u32,
    /// Longest all the images may take, waiting included.
    time: Duration,
    /// What the headers say will happen to each image.
    planned: Vec<Outcome>,
    /// What did happen, once done: `None` for an image sent as received.
    done: OnceCell<Vec<Option<Rescaled>>>,
}

impl RescaleTarget {
    fn is_rescaled(&self, image: usize) -> bool {
        match self.done.get() {
            Some(done) => done.get(image).is_some_and(Option::is_some),
            None => self.planned.get(image) == Some(&Outcome::Rescaled),
        }
    }
}

impl RescalePlan {
    /// Plan for `req`, whose attempts go to `models` in this order. Reads
    /// image headers only.
    pub fn new<'a, R: RequestImages>(
        state: &AppState,
        choice: Option<&Choice>,
        models: impl Iterator<Item = &'a str>,
        req: &R,
    ) -> Self {
        let Some(choice) = choice else {
            return Self::default();
        };
        let sides: Vec<(&str, Option<u32>)> = models
            .map(|model| (model, choice.side_for(model, R::USES_MODEL_SETTING)))
            .collect();
        if sides.iter().all(|(_, side)| side.is_none()) {
            return Self::default();
        }
        let refs = req.images();
        if refs.is_empty() {
            return Self::default();
        }
        let rescaler = &choice.settings.rescaler;
        let images: Vec<Known> = refs
            .iter()
            .map(|image| Known {
                at: image.at,
                low_detail: image.low_detail,
                info: probe(image.url),
                to_download: R::DOWNLOADS_IMAGES && !is_inline(image.url),
            })
            .collect();
        // Shared by all the limits: a fallback with another one decodes the
        // same images again.
        let mut pixels_left = rescaler.limits().max_total_pixels;
        let mut targets: Vec<RescaleTarget> = Vec::new();
        let mut attempts = Vec::with_capacity(sides.len());
        for (attempt, (model, side)) in sides.into_iter().enumerate() {
            let Some(max_side) = side else {
                attempts.push(None);
                continue;
            };
            if let Some(known) = targets.iter().position(|t| t.max_side == max_side) {
                attempts.push(Some(known));
                continue;
            }
            let planned = refs
                .iter()
                .zip(&images)
                .map(|(image, known)| {
                    let outcome = rescaler.plan(image.url, known.info.as_ref(), max_side);
                    if outcome != Outcome::Rescaled {
                        return outcome;
                    }
                    let pixels = known.info.map_or(0, |info| info.pixels());
                    match pixels_left.checked_sub(pixels) {
                        Some(left) => {
                            pixels_left = left;
                            outcome
                        }
                        None => Outcome::OverLimit,
                    }
                })
                .collect();
            attempts.push(Some(targets.len()));
            // The primary's images are done before its timeouts start. A
            // fallback's count in its own: they must leave time for the call,
            // or it could never succeed.
            let time = if attempt == 0 {
                MAX_TIME
            } else {
                let exec = state.resilience.exec_config(model);
                MAX_TIME.min(exec.first_token.min(exec.total) / 2)
            };
            targets.push(RescaleTarget {
                max_side,
                time,
                planned,
                done: OnceCell::new(),
            });
        }
        Self(Some(Box::new(Active {
            rescaler: rescaler.clone(),
            metrics: state.image_rescale_metrics.clone(),
            images,
            attempts,
            targets,
        })))
    }

    fn target(&self, attempt: usize) -> Option<(&Active, &RescaleTarget)> {
        let active = self.0.as_deref()?;
        let target = (*active.attempts.get(attempt)?)?;
        Some((active, active.targets.get(target)?))
    }

    /// The input estimate of `attempt`, given the one that counts every
    /// image at the flat rate: images whose size is known are counted at the
    /// size sent (ADR 031, section 9).
    #[must_use]
    pub fn estimate(&self, attempt: usize, flat: u64) -> u64 {
        self.count(attempt, flat, |image, max_side| {
            let info = image.info?;
            Some(match max_side {
                Some(max_side) => image.tokens(fit(info.width, info.height, max_side)),
                None => image.tokens((info.width, info.height)),
            })
        })
    }

    /// Replace the flat count of each image in `flat` by what `tokens` says,
    /// given the image and, when `attempt` rescales it, the limit.
    fn count(
        &self,
        attempt: usize,
        flat: u64,
        tokens: impl Fn(&Known, Option<u32>) -> Option<u64>,
    ) -> u64 {
        let Some((active, target)) = self.target(attempt) else {
            return flat;
        };
        let images = active.images.iter().enumerate();
        images.fold(flat, |total, (i, image)| {
            let max_side = target.is_rescaled(i).then_some(target.max_side);
            tokens(image, max_side).map_or(total, |sized| {
                total
                    .saturating_sub(tokens::estimate_image_tokens(image.detail()))
                    .saturating_add(sized)
            })
        })
    }

    /// The input estimate to reserve for `attempt`, which what it sends
    /// cannot exceed: each image counts at its original size when that is
    /// more, since rescaling it may fail.
    #[must_use]
    pub fn reserve(&self, attempt: usize, flat: u64) -> u64 {
        self.count(attempt, flat, |image, max_side| {
            if image.to_download {
                return Some(image.tokens(MOST_TOKENS_SIZE));
            }
            let info = image.info?;
            let original = image.tokens((info.width, info.height));
            let rescaled =
                max_side.map_or(0, |side| image.tokens(fit(info.width, info.height, side)));
            Some(original.max(rescaled))
        })
    }

    /// Tell `accounting` what a call to each target is expected to use, for
    /// one whose outcome stays unknown (ADR 030), from the `flat` estimates of
    /// the input and, on an image call, of its image part. Call it once the
    /// first attempt's images are done; the others count as planned.
    pub fn expect(
        &self,
        accounting: &mut Accounting,
        links: &[Link],
        flat: u64,
        flat_images: Option<u64>,
    ) {
        for (i, link) in links.iter().enumerate() {
            if self.target(i).is_some() {
                let images = flat_images.map_or(0, |flat| self.estimate(i, flat));
                accounting.expect_tokens_on(&link.model_id, self.estimate(i, flat), images);
            }
        }
    }

    /// Rescale the images of `attempt`, unless an attempt with the same
    /// limit already did. Never fails: an image that cannot be rescaled is
    /// sent as received.
    pub async fn run<R: RequestImages>(
        &self,
        attempt: usize,
        req: &Arc<R>,
        cancel: &CancellationToken,
    ) {
        let Some((active, target)) = self.target(attempt) else {
            return;
        };
        target
            .done
            .get_or_init(|| active.rescale_all(target, req, Instant::now() + target.time, cancel))
            .await;
    }

    /// Put the rescaled images of `attempt` into `copy`, its own copy of the
    /// request. Call [`run`](Self::run) first.
    pub fn apply<R: RequestImages>(&self, attempt: usize, copy: &mut R) {
        let Some((active, target)) = self.target(attempt) else {
            return;
        };
        for (image, done) in active
            .images
            .iter()
            .zip(target.done.get().into_iter().flatten())
        {
            if let Some(rescaled) = done {
                copy.replace_image(image.at, &rescaled.url);
            }
        }
    }

    /// The images `attempt` sent, `None` when it sent them as received.
    pub fn sent<'a, R: RequestImages>(
        &'a self,
        attempt: usize,
        req: &'a R,
    ) -> Option<impl Iterator<Item = &'a str>> {
        let (active, target) = self.target(attempt)?;
        let done = target.done.get()?;
        Some(
            active
                .images
                .iter()
                .zip(done)
                .filter_map(|(image, done)| match done {
                    Some(rescaled) => Some(rescaled.url.as_str()),
                    None => req.image_at(image.at),
                }),
        )
    }
}

/// Refuse a result whose file grew too much. Fewer pixels can take more
/// bytes, such as a black and white scan that becomes grey; that is fine
/// while small, as providers count pixels, but must not take the file over a
/// provider's size limit, nor keep much more in memory than was received.
fn accept(rescaled: Rescaled, growth_left: &mut u64) -> Result<Rescaled, Outcome> {
    let growth = rescaled.bytes_out.saturating_sub(rescaled.bytes_in);
    if growth == 0 {
        return Ok(rescaled);
    }
    match growth_left.checked_sub(growth) {
        Some(left) if rescaled.bytes_out <= MAX_GROWN_FILE => {
            *growth_left = left;
            Ok(rescaled)
        }
        _ => Err(Outcome::Larger),
    }
}

impl Active {
    /// One image at a time, so that one request cannot fill the queue. Past
    /// `deadline` the images left are sent as received.
    async fn rescale_all<R: RequestImages>(
        &self,
        target: &RescaleTarget,
        req: &Arc<R>,
        deadline: Instant,
        cancel: &CancellationToken,
    ) -> Vec<Option<Rescaled>> {
        let mut growth_left = MAX_GROWTH;
        let mut all = Vec::with_capacity(self.images.len());
        for (image, planned) in self.images.iter().zip(&target.planned) {
            let result = match (planned, &image.info) {
                (Outcome::Rescaled, Some(info)) => {
                    let at = (image.at, R::image_at as _);
                    self.rescaler
                        .rescale(req, at, info, target.max_side, deadline, cancel)
                        .await
                        .and_then(|rescaled| accept(rescaled, &mut growth_left))
                }
                (other, _) => Err(*other),
            };
            match &result {
                Ok(rescaled) => {
                    self.metrics.add_image(Outcome::Rescaled.as_str());
                    self.metrics
                        .add_bytes(rescaled.bytes_in, rescaled.bytes_out);
                }
                Err(outcome) => {
                    self.metrics.add_image(outcome.as_str());
                }
            }
            all.push(result.ok());
        }
        all
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn header(value: &str) -> Result<RequestLimit, GatewayError> {
        let mut headers = HeaderMap::new();
        headers.insert(MAX_SIDE_HEADER, HeaderValue::from_str(value).unwrap());
        parse_header(&headers)
    }

    #[test]
    fn the_header_is_off_or_a_number_in_range() {
        assert_eq!(
            parse_header(&HeaderMap::new()).unwrap(),
            RequestLimit::Unset
        );
        assert_eq!(header("off").unwrap(), RequestLimit::Off);
        assert_eq!(header(" OFF ").unwrap(), RequestLimit::Off);
        assert_eq!(header("64").unwrap(), RequestLimit::MaxSide(64));
        assert_eq!(header("16384").unwrap(), RequestLimit::MaxSide(16_384));
        for bad in [
            "",
            "63",
            "16385",
            "-1",
            "1568px",
            "1e3",
            "on",
            "99999999999",
        ] {
            assert_eq!(header(bad).unwrap_err().code(), "LM-1001", "{bad:?}");
        }
    }

    #[test]
    fn a_file_may_grow_a_little_and_a_request_not_much() {
        let result = |bytes_in, bytes_out| Rescaled {
            url: String::new(),
            bytes_in,
            bytes_out,
        };
        let mut left = 1000;
        assert!(accept(result(5_000_000, 4_000_000), &mut left).is_ok());
        assert!(accept(result(100, 900), &mut left).is_ok());
        assert_eq!(left, 200);
        assert_eq!(accept(result(100, 900), &mut left), Err(Outcome::Larger));
        let mut left = MAX_GROWTH;
        let grown = result(MAX_GROWN_FILE, MAX_GROWN_FILE + 1);
        assert_eq!(accept(grown, &mut left), Err(Outcome::Larger));
    }

    #[test]
    fn an_edit_with_a_mask_has_no_image_to_rescale() {
        let job = |mask: &str| {
            let json = format!(
                r#"{{"model":"m","prompt":"p","images":[{{"image_url":"data:,"}}]{mask}}}"#
            );
            ImageJob::Edit(serde_json::from_str(&json).unwrap())
        };
        assert_eq!(job("").images().len(), 1);
        let masked = job(r#","mask":{"image_url":"data:,"}"#);
        assert!(masked.images().is_empty());
    }

    #[test]
    fn ocr_replaces_the_url_in_both_shapes_and_keeps_the_rest() {
        for (document, expected) in [
            (
                serde_json::json!({"image_url": "data:image/png;base64,AAAA", "document_name": "n"}),
                serde_json::json!({"image_url": "data:new", "document_name": "n"}),
            ),
            (
                serde_json::json!({"type": "image_url",
                    "image_url": {"url": "data:image/png;base64,AAAA", "detail": "high"}}),
                serde_json::json!({"type": "image_url",
                    "image_url": {"url": "data:new", "detail": "high"}}),
            ),
        ] {
            let mut req =
                OcrRequest::from_json(serde_json::json!({"model": "m", "document": document}))
                    .unwrap();
            assert_eq!(req.images().len(), 1);
            req.replace_image((0, 0), "data:new");
            assert_eq!(req.document.as_value(), &expected);
        }
    }
}
