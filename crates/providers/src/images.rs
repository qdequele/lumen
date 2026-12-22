//! OpenAI-format image generation (ADR 024), shared by every host that
//! serves `POST {base}/images/generations` in OpenAI's Images shape.
//!
//! The hosts agree on the request (`model`, `prompt`, `n`) and on the
//! response (`data[]` with `b64_json`), and differ in three small ways,
//! captured by [`ImageDialect`]:
//!
//! * the path (`/images/generations`; OpenRouter uses `/images`);
//! * how to ask for inline base64. The gateway always answers `b64_json`
//!   (ADR 024, D3), so it must get base64 from the upstream. OpenAI's GPT
//!   image models always return it and reject `response_format`; the
//!   `dall-e` models and xAI default to a URL and take `response_format = "b64_json"`; Together spells it `"base64"`;
//!   OpenRouter returns base64 by default;
//! * usage: OpenAI and OpenRouter report tokens, the others report nothing
//!   (the gateway then estimates, ADR 003).
//!
//! Every other field of the client body (`size`, `quality`, `background`,
//! `output_format`, vendor options) is forwarded as is: these upstreams speak
//! the format the client used, so the gateway does not second-guess them.
//!
//! An upstream that answers with a URL only is a translation error: the
//! gateway does not fetch generated images on the caller's behalf.
//!
//! Edits (ADR 025) go to `POST {base}/images/edits` in OpenAI's JSON shape
//! (`images: [{ image_url }]`, `mask`), except on xAI, which takes one
//! `image: { url, type: "image_url" }`. Together and OpenRouter have no edit
//! endpoint in this format: an edit sent to them is refused before any
//! upstream call.

use async_trait::async_trait;
use lumen_core::{
    ImageData, ImageEditRequest, ImageInput, ImageInputTokensDetails, ImageProvider, ImageRequest,
    ImageResponse, ImageUsage, ProviderError,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio_util::sync::CancellationToken;

use crate::http::post_json;
use crate::kind::ProviderKind;

/// Request fields the gateway owns; never forwarded from the client's extras.
const RESERVED_FIELDS: &[&str] = &[
    "model",
    "prompt",
    "n",
    "response_format",
    "stream",
    "images",
    "image",
    "mask",
];

/// How one host's Images endpoint differs from the others.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageDialect {
    /// OpenAI itself: GPT image models always return base64 and reject
    /// `response_format`; the legacy `dall-e-*` models need `b64_json`.
    OpenAi,
    /// `response_format = "b64_json"` on every call (self-hosted
    /// OpenAI-compatible servers).
    B64Json,
    /// xAI: `response_format = "b64_json"`, and an edit takes a single
    /// `image: { url, type }` instead of `images`.
    Xai,
    /// Together: `response_format = "base64"`.
    Together,
    /// OpenRouter: `POST /images`, base64 by default.
    OpenRouter,
}

impl ImageDialect {
    /// The dialect of an OpenAI-compatible kind, or `None` when the kind's
    /// upstream has no Images endpoint in this format (checked against vendor
    /// docs, 2026-12). `google` is not one of them: Gemini's compatibility
    /// layer does not serve its current image models, so it has a native
    /// module (`crate::google::image`).
    #[must_use]
    pub const fn for_kind(kind: ProviderKind) -> Option<Self> {
        match kind {
            ProviderKind::Openai => Some(Self::OpenAi),
            ProviderKind::Xai => Some(Self::Xai),
            ProviderKind::Vllm => Some(Self::B64Json),
            ProviderKind::Together => Some(Self::Together),
            ProviderKind::Openrouter => Some(Self::OpenRouter),
            _ => None,
        }
    }

    const fn path(self) -> &'static str {
        match self {
            Self::OpenRouter => "/images",
            _ => "/images/generations",
        }
    }

    /// The edit endpoint's path, or `None` when the host has none.
    const fn edit_path(self) -> Option<&'static str> {
        match self {
            Self::OpenAi | Self::B64Json | Self::Xai => Some("/images/edits"),
            Self::Together | Self::OpenRouter => None,
        }
    }

    /// The `response_format` to send for `model`, if any.
    fn response_format(self, model: &str) -> Option<&'static str> {
        match self {
            Self::OpenAi => model.starts_with("dall-e").then_some("b64_json"),
            Self::B64Json | Self::Xai => Some("b64_json"),
            Self::Together => Some("base64"),
            Self::OpenRouter => None,
        }
    }

    /// Every size `extra` names. The whole of it is forwarded, so each field
    /// counts, in OpenRouter's `image_config` too, except `size` for
    /// Together, whose models read `width` and `height` instead.
    fn requested_sizes(self, extra: &Map<String, Value>) -> Vec<String> {
        let fields: &[&str] = match self {
            Self::Together => &["image_size", "resolution"],
            _ => &["image_size", "size", "resolution"],
        };
        let set = |map: &Map<String, Value>, field: &str| match map.get(field) {
            None | Some(Value::Null) => None,
            Some(Value::String(size)) => Some(size.clone()),
            Some(other) => Some(other.to_string()),
        };
        let config = extra.get("image_config").and_then(Value::as_object);
        let mut sizes = Vec::new();
        for map in [Some(extra), config].into_iter().flatten() {
            sizes.extend(fields.iter().filter_map(|field| set(map, field)));
            let (width, height) = (set(map, "width"), set(map, "height"));
            if width.is_some() || height.is_some() {
                sizes.push(format!(
                    "{}x{}",
                    width.unwrap_or_default(),
                    height.unwrap_or_default()
                ));
            }
        }
        sizes
    }
}

/// An image provider for an OpenAI-format Images endpoint.
pub struct OpenAiImageProvider {
    client: reqwest::Client,
    provider_name: String,
    base_url: String,
    /// Bearer token. Redacted from `Debug`; never logged.
    api_key: Option<String>,
    dialect: ImageDialect,
}

impl OpenAiImageProvider {
    /// Construct a provider for the Images endpoint under `base_url` (which
    /// carries the version prefix, e.g. `https://api.openai.com/v1`).
    #[must_use]
    pub fn new(
        client: reqwest::Client,
        provider_name: impl Into<String>,
        base_url: &str,
        api_key: Option<String>,
        dialect: ImageDialect,
    ) -> Self {
        Self {
            client,
            provider_name: provider_name.into(),
            base_url: base_url.trim_end_matches('/').to_owned(),
            api_key,
            dialect,
        }
    }
}

/// Redacted so the API key can never reach a log line via `{:?}`.
impl fmt::Debug for OpenAiImageProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenAiImageProvider")
            .field("provider_name", &self.provider_name)
            .field("base_url", &self.base_url)
            .field("dialect", &self.dialect)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .finish_non_exhaustive()
    }
}

#[derive(Serialize)]
struct UpstreamRequest<'a> {
    model: &'a str,
    prompt: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    n: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    response_format: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_format: Option<&'a str>,
    #[serde(flatten)]
    forwarded: Map<String, Value>,
}

#[derive(Serialize)]
struct UpstreamEditRequest<'a> {
    model: &'a str,
    prompt: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    images: Option<&'a [ImageInput]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    image: Option<XaiImage<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mask: Option<&'a ImageInput>,
    #[serde(skip_serializing_if = "Option::is_none")]
    n: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    response_format: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_format: Option<&'a str>,
    #[serde(flatten)]
    forwarded: Map<String, Value>,
}

/// xAI's input image: a URL or a data URI.
#[derive(Serialize)]
struct XaiImage<'a> {
    url: &'a str,
    #[serde(rename = "type")]
    kind: &'static str,
}

impl<'a> From<&'a ImageInput> for XaiImage<'a> {
    fn from(image: &'a ImageInput) -> Self {
        Self {
            url: &image.image_url,
            kind: "image_url",
        }
    }
}

#[derive(Deserialize)]
struct UpstreamResponse {
    #[serde(default)]
    created: Option<u64>,
    #[serde(default)]
    data: Vec<UpstreamImage>,
    #[serde(default)]
    output_format: Option<String>,
    #[serde(default)]
    usage: Option<UpstreamUsage>,
}

#[derive(Deserialize)]
struct UpstreamImage {
    #[serde(default)]
    b64_json: Option<String>,
    #[serde(default)]
    revised_prompt: Option<String>,
    /// OpenRouter: the image's MIME type (`image/png`).
    #[serde(default)]
    media_type: Option<String>,
}

/// OpenAI names the counts `input_tokens` / `output_tokens`; OpenRouter uses
/// the chat names.
#[derive(Deserialize)]
struct UpstreamUsage {
    #[serde(default, alias = "prompt_tokens")]
    input_tokens: u64,
    #[serde(default, alias = "completion_tokens")]
    output_tokens: u64,
    /// OpenAI: the text and image parts of `input_tokens`. Taken as it is:
    /// a malformed breakdown must not lose the images it comes with.
    #[serde(default)]
    input_tokens_details: Option<Value>,
}

impl UpstreamUsage {
    /// The reported split of `input_tokens`. A missing part is what the other
    /// one leaves. Without a count above zero there is no split.
    fn details(&self) -> Option<ImageInputTokensDetails> {
        let details = self.input_tokens_details.as_ref()?;
        let count = |part: &str| details.get(part).and_then(Value::as_u64);
        let rest = |part: u64| self.input_tokens.saturating_sub(part);
        let (text_tokens, image_tokens) = match (count("text_tokens"), count("image_tokens")) {
            (Some(text), None) if text > 0 => (text, rest(text)),
            (None, Some(image)) if image > 0 => (rest(image), image),
            (Some(text), Some(image)) if text > 0 || image > 0 => (text, image),
            _ => return None,
        };
        Some(ImageInputTokensDetails {
            text_tokens,
            image_tokens,
        })
    }
}

#[async_trait]
impl ImageProvider for OpenAiImageProvider {
    async fn generate_image(
        &self,
        mut req: ImageRequest,
        cancel: CancellationToken,
    ) -> Result<ImageResponse, ProviderError> {
        for reserved in RESERVED_FIELDS {
            req.extra.remove(*reserved);
        }
        let body = UpstreamRequest {
            model: &req.model,
            prompt: &req.prompt,
            n: req.n,
            response_format: self.dialect.response_format(&req.model),
            output_format: req.output_format.as_deref(),
            forwarded: std::mem::take(&mut req.extra),
        };

        let url = format!("{}{}", self.base_url, self.dialect.path());
        self.send(&url, &body, req.output_format.as_deref(), &cancel)
            .await
    }

    async fn edit_image(
        &self,
        mut req: ImageEditRequest,
        cancel: CancellationToken,
    ) -> Result<ImageResponse, ProviderError> {
        let Some(edit_path) = self.dialect.edit_path() else {
            return Err(self.unsupported("image edits"));
        };
        let Some(prompt) = req.prompt().map(str::to_owned) else {
            return Err(self.unsupported("an image edit without a `prompt`"));
        };
        for reserved in RESERVED_FIELDS {
            req.extra.remove(*reserved);
        }
        let (images, image) = if self.dialect == ImageDialect::Xai {
            if req.images.len() > 1 || req.mask.is_some() {
                return Err(self.unsupported("more than one input image, or a mask"));
            }
            (None, req.images.first().map(XaiImage::from))
        } else {
            (Some(req.images.as_slice()), None)
        };
        let body = UpstreamEditRequest {
            model: &req.model,
            prompt: &prompt,
            images,
            image,
            mask: req.mask.as_ref(),
            n: req.n,
            response_format: self.dialect.response_format(&req.model),
            output_format: req.output_format.as_deref(),
            forwarded: std::mem::take(&mut req.extra),
        };
        let url = format!("{}{edit_path}", self.base_url);
        self.send(&url, &body, req.output_format.as_deref(), &cancel)
            .await
    }

    fn requested_sizes(&self, extra: &Map<String, Value>) -> Vec<String> {
        self.dialect.requested_sizes(extra)
    }

    fn image_provider_name(&self) -> &str {
        &self.provider_name
    }
}

impl OpenAiImageProvider {
    fn unsupported(&self, reason: &str) -> ProviderError {
        ProviderError::UnsupportedInput {
            provider: self.provider_name.clone(),
            reason: reason.to_owned(),
        }
    }

    /// POST `body` and translate the OpenAI-format Images response.
    async fn send<B: Serialize + Sync>(
        &self,
        url: &str,
        body: &B,
        requested_format: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<ImageResponse, ProviderError> {
        let bytes = post_json(
            &self.client,
            url,
            body,
            self.api_key.as_deref(),
            &self.provider_name,
            cancel,
        )
        .await?;

        let parsed: UpstreamResponse = serde_json::from_slice(&bytes)
            .map_err(|e| ProviderError::Translation(format!("image response: {e}")))?;
        if parsed.data.is_empty() {
            return Err(ProviderError::Translation(
                "image response: no image in `data`".to_owned(),
            ));
        }

        let media_type = parsed.data.first().and_then(|d| d.media_type.clone());
        let mut data = Vec::with_capacity(parsed.data.len());
        for image in parsed.data {
            // A URL-only entry: the gateway returns images inline and does
            // not fetch them (ADR 024, D3).
            let b64_json = image.b64_json.filter(|b| !b.is_empty()).ok_or_else(|| {
                ProviderError::Translation(
                    "image response: the upstream returned no inline image data".to_owned(),
                )
            })?;
            data.push(ImageData {
                b64_json,
                revised_prompt: image.revised_prompt,
            });
        }

        // What the bytes are: the upstream's word, else the MIME type, else
        // the image's own signature, else what the client asked for.
        let output_format = parsed
            .output_format
            .or_else(|| media_type.as_deref().and_then(format_of_media_type))
            .or_else(|| data.first().and_then(|d| sniff_format(&d.b64_json)))
            .or_else(|| requested_format.map(str::to_owned));

        Ok(ImageResponse {
            created: parsed.created.unwrap_or_else(unix_now),
            data,
            output_format,
            usage: parsed
                .usage
                .filter(|u| u.input_tokens > 0 || u.output_tokens > 0)
                .map(|u| ImageUsage {
                    input_tokens: u.input_tokens,
                    output_tokens: u.output_tokens,
                    input_tokens_details: u.details(),
                    total_tokens: u.input_tokens.saturating_add(u.output_tokens),
                    estimated: None,
                }),
        })
    }
}

/// `image/png` -> `png`, `image/svg+xml` -> `svg`.
pub(crate) fn format_of_media_type(media_type: &str) -> Option<String> {
    let subtype = media_type.strip_prefix("image/")?;
    let name = subtype.split(['+', ';']).next()?.trim();
    (!name.is_empty()).then(|| name.to_ascii_lowercase())
}

/// The image format from the first bytes of its base64 text (the encoded
/// file signature), without decoding anything.
pub(crate) fn sniff_format(b64: &str) -> Option<String> {
    const SIGNATURES: &[(&str, &str)] = &[
        ("iVBORw0KGgo", "png"),
        ("/9j/", "jpeg"),
        ("UklGR", "webp"),
        ("R0lGOD", "gif"),
        ("PHN2Zy", "svg"),
        ("PD94bWwg", "svg"),
    ];
    SIGNATURES
        .iter()
        .find(|(prefix, _)| b64.starts_with(prefix))
        .map(|(_, format)| (*format).to_owned())
}

/// Seconds since the Unix epoch (0 if the clock is before it).
pub(crate) fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_never_leaks_the_api_key() {
        let provider = OpenAiImageProvider::new(
            reqwest::Client::new(),
            "openai",
            "https://api.openai.com/v1",
            Some("sk-test-super-secret".to_owned()),
            ImageDialect::OpenAi,
        );
        let debug = format!("{provider:?}");
        assert!(!debug.contains("sk-test-super-secret"));
        assert!(debug.contains("<redacted>"));
    }

    #[test]
    fn only_kinds_with_an_images_endpoint_have_a_dialect() {
        for kind in [
            ProviderKind::Openai,
            ProviderKind::Xai,
            ProviderKind::Together,
            ProviderKind::Openrouter,
            ProviderKind::Vllm,
        ] {
            assert!(ImageDialect::for_kind(kind).is_some(), "{kind:?}");
        }
        for kind in [
            ProviderKind::Groq,
            // Gemini has its own native module (`google::image`).
            ProviderKind::Google,
            ProviderKind::Mistral,
            ProviderKind::Anthropic,
            ProviderKind::Deepseek,
            ProviderKind::Perplexity,
            ProviderKind::Huggingface,
            ProviderKind::Quiver,
        ] {
            assert!(ImageDialect::for_kind(kind).is_none(), "{kind:?}");
        }
    }

    #[test]
    fn response_format_follows_the_dialect_and_the_model() {
        let openai = ImageDialect::OpenAi;
        assert_eq!(openai.response_format("gpt-image-2"), None);
        assert_eq!(openai.response_format("dall-e-3"), Some("b64_json"));
        assert_eq!(
            ImageDialect::Xai.response_format("grok-imagine-image-2.0"),
            Some("b64_json")
        );
        assert_eq!(ImageDialect::Together.response_format("x"), Some("base64"));
        assert_eq!(ImageDialect::OpenRouter.response_format("x"), None);
    }

    #[test]
    fn only_hosts_with_an_edit_endpoint_have_an_edit_path() {
        for dialect in [
            ImageDialect::OpenAi,
            ImageDialect::B64Json,
            ImageDialect::Xai,
        ] {
            assert_eq!(dialect.edit_path(), Some("/images/edits"), "{dialect:?}");
        }
        assert_eq!(ImageDialect::Together.edit_path(), None);
        assert_eq!(ImageDialect::OpenRouter.edit_path(), None);
    }

    #[test]
    fn formats_are_read_from_mime_types_and_signatures() {
        assert_eq!(format_of_media_type("image/png").as_deref(), Some("png"));
        assert_eq!(
            format_of_media_type("image/svg+xml").as_deref(),
            Some("svg")
        );
        assert_eq!(format_of_media_type("text/plain"), None);
        assert_eq!(sniff_format("iVBORw0KGgoAAAANS").as_deref(), Some("png"));
        assert_eq!(sniff_format("/9j/4AAQSkZJRgABAQA").as_deref(), Some("jpeg"));
        assert_eq!(sniff_format("UklGRiQAAABXRUJQ").as_deref(), Some("webp"));
        assert_eq!(sniff_format("PHN2ZyB4bWxucz0i").as_deref(), Some("svg"));
        assert_eq!(sniff_format("AAAA"), None);
    }
}
