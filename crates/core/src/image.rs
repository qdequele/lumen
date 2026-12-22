//! Image generation and edit types (ADR 024, ADR 025).
//!
//! The public shape is OpenAI's Images API: a request carries a `prompt` and
//! an optional count `n`; the response carries one `data` entry per image,
//! each holding the image bytes as base64 in `b64_json`, plus an
//! `output_format` naming what those bytes are (`svg`, `png`, ...) and a
//! token `usage` (ADR 003).
//!
//! The prompt and the generated images are request content: never logged and
//! never written to `usage_log`.

use crate::error::GatewayError;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// The most images one request may ask for. Providers may allow fewer.
pub const MAX_IMAGES_PER_REQUEST: u32 = 16;

/// The only `response_format` the gateway serves (ADR 024, D3).
pub const RESPONSE_FORMAT_B64: &str = "b64_json";

/// An image generation request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImageRequest {
    /// Client-facing model id.
    pub model: String,
    /// What to draw.
    pub prompt: String,
    /// How many images to generate (default 1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub n: Option<u32>,
    /// `b64_json` (the default and the only value served). `url` is refused:
    /// the gateway hosts no files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_format: Option<String>,
    /// The image encoding the client wants (`svg`, `png`, ...). Omitted: the
    /// model's own format. A format the model cannot produce is refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_format: Option<String>,
    /// Streaming is not served yet; `true` is refused.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stream: bool,
    /// Every other field of the body (`size`, `quality`, vendor options).
    /// A provider forwards the ones its upstream understands and drops the
    /// rest.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl ImageRequest {
    /// The number of images asked for (1 when `n` is omitted).
    #[must_use]
    pub fn count(&self) -> u32 {
        self.n.unwrap_or(1)
    }

    /// Check the request contract before any routing or upstream call.
    ///
    /// # Errors
    /// `LM-1001` naming the offending field: a blank `prompt`, an `n` outside
    /// `1..=`[`MAX_IMAGES_PER_REQUEST`], a `response_format` other than
    /// `b64_json`, or `stream = true`.
    pub fn validate(&self) -> Result<(), GatewayError> {
        if self.prompt.trim().is_empty() {
            return Err(GatewayError::InvalidRequest(
                "`prompt` must not be empty".to_owned(),
            ));
        }
        if !(1..=MAX_IMAGES_PER_REQUEST).contains(&self.count()) {
            return Err(GatewayError::InvalidRequest(format!(
                "`n` must be between 1 and {MAX_IMAGES_PER_REQUEST}"
            )));
        }
        if self
            .response_format
            .as_deref()
            .is_some_and(|f| f != RESPONSE_FORMAT_B64)
        {
            return Err(GatewayError::InvalidRequest(format!(
                "`response_format` must be \"{RESPONSE_FORMAT_B64}\": images are returned inline"
            )));
        }
        if self.stream {
            return Err(GatewayError::InvalidRequest(
                "`stream` is not supported for image generation".to_owned(),
            ));
        }
        Ok(())
    }
}

/// The most input images one edit request may carry (OpenAI's limit).
pub const MAX_INPUT_IMAGES: usize = 16;

/// One input image of an edit request: a remote `http(s)` URL or a
/// `data:<media_type>;base64,<payload>` URI. The gateway never fetches a
/// remote URL: it is forwarded to upstreams that take URLs and refused by
/// the others.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageInput {
    /// The image, as a URL or a base64 data URI.
    pub image_url: String,
}

impl ImageInput {
    /// The media type and base64 payload of a `data:` URI, or `None` for a
    /// remote URL.
    #[must_use]
    pub fn as_data_uri(&self) -> Option<(&str, &str)> {
        let rest = self.image_url.strip_prefix("data:")?;
        let (media_type, payload) = rest.split_once(";base64,")?;
        (!media_type.is_empty() && !payload.is_empty()).then_some((media_type, payload))
    }

    /// Whether this is a remote `http(s)` URL.
    #[must_use]
    pub fn is_remote(&self) -> bool {
        self.image_url.starts_with("https://") || self.image_url.starts_with("http://")
    }
}

/// An image edit request (image in, image out), in OpenAI's JSON shape for
/// `POST /v1/images/edits`: the input `images`, an optional `mask`, and a
/// `prompt` saying what to do. The prompt is optional because some models
/// need none (QuiverAI vectorizes a raster image into SVG); a model that
/// needs one refuses the request without it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImageEditRequest {
    /// Client-facing model id.
    pub model: String,
    /// What to do with the images.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    /// The input images, in order (1 to [`MAX_INPUT_IMAGES`]).
    #[serde(default)]
    pub images: Vec<ImageInput>,
    /// The area to edit (transparent pixels), for models that take a mask.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mask: Option<ImageInput>,
    /// How many images to produce (default 1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub n: Option<u32>,
    /// `b64_json` only, as for generation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_format: Option<String>,
    /// The image encoding the client wants (`svg`, `png`, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_format: Option<String>,
    /// Streaming is not served; `true` is refused.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stream: bool,
    /// Every other field of the body, forwarded by providers that know it.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl ImageEditRequest {
    /// The number of images asked for (1 when `n` is omitted).
    #[must_use]
    pub fn count(&self) -> u32 {
        self.n.unwrap_or(1)
    }

    /// The prompt, when the request has a non-blank one.
    #[must_use]
    pub fn prompt(&self) -> Option<&str> {
        self.prompt.as_deref().filter(|p| !p.trim().is_empty())
    }

    /// Check the request contract before any routing or upstream call.
    ///
    /// # Errors
    /// `LM-1001` naming the offending field: no `images` or too many, an
    /// image that is neither an `http(s)` URL nor a base64 data URI, a blank
    /// `prompt` (omit it instead), an `n` out of range, a `response_format`
    /// other than `b64_json`, or `stream = true`.
    pub fn validate(&self) -> Result<(), GatewayError> {
        let invalid = |msg: String| Err(GatewayError::InvalidRequest(msg));
        if self.images.is_empty() || self.images.len() > MAX_INPUT_IMAGES {
            return invalid(format!(
                "`images` must hold between 1 and {MAX_INPUT_IMAGES} images"
            ));
        }
        for (i, image) in self.images.iter().chain(&self.mask).enumerate() {
            if !image.is_remote() && image.as_data_uri().is_none() {
                let field = if i < self.images.len() {
                    format!("`images[{i}].image_url`")
                } else {
                    "`mask.image_url`".to_owned()
                };
                return invalid(format!(
                    "{field} must be an http(s) URL or a base64 data URI"
                ));
            }
        }
        if self.prompt.is_some() && self.prompt().is_none() {
            return invalid("`prompt` must not be blank (omit it instead)".to_owned());
        }
        if !(1..=MAX_IMAGES_PER_REQUEST).contains(&self.count()) {
            return invalid(format!(
                "`n` must be between 1 and {MAX_IMAGES_PER_REQUEST}"
            ));
        }
        if self
            .response_format
            .as_deref()
            .is_some_and(|f| f != RESPONSE_FORMAT_B64)
        {
            return invalid(format!(
                "`response_format` must be \"{RESPONSE_FORMAT_B64}\": images are returned inline"
            ));
        }
        if self.stream {
            return invalid("`stream` is not supported for image edits".to_owned());
        }
        Ok(())
    }
}

/// One generated image.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageData {
    /// The image bytes, base64-encoded (standard alphabet, padded). For an
    /// `svg` response this is the base64 of the SVG markup.
    pub b64_json: String,
    /// The prompt the model actually used, when the upstream rewrote it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revised_prompt: Option<String>,
}

/// How an image call's input tokens split between text and images, when the
/// upstream says (OpenAI prices the two apart).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ImageInputTokensDetails {
    /// Input tokens of text.
    #[serde(default)]
    pub text_tokens: u64,
    /// Input tokens of images.
    #[serde(default)]
    pub image_tokens: u64,
}

/// Token accounting for an image generation call (ADR 003).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ImageUsage {
    /// Prompt (and reference) tokens.
    #[serde(default)]
    pub input_tokens: u64,
    /// Tokens of the generated images.
    #[serde(default)]
    pub output_tokens: u64,
    /// The text and image parts of `input_tokens`; omitted when the upstream
    /// reported no split.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens_details: Option<ImageInputTokensDetails>,
    /// `input_tokens + output_tokens`.
    #[serde(default)]
    pub total_tokens: u64,
    /// `Some(true)` when the gateway derived the counts itself because the
    /// upstream reported none; omitted for upstream-reported usage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated: Option<bool>,
}

/// An image generation response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageResponse {
    /// Unix timestamp (seconds) of the generation.
    pub created: u64,
    /// The generated images, in upstream order.
    pub data: Vec<ImageData>,
    /// What the bytes in `b64_json` are: `svg`, `png`, `jpeg` or `webp`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_format: Option<String>,
    /// Token usage. `None` from a provider whose upstream reported nothing;
    /// the gateway then fills an estimate before answering.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<ImageUsage>,
}

impl ImageResponse {
    /// The decoded size of every image, in bytes, computed from the base64
    /// lengths (no decoding). Feeds the output-token estimate.
    #[must_use]
    pub fn decoded_bytes(&self) -> u64 {
        self.data
            .iter()
            .map(|d| {
                let len = d.b64_json.len() as u64;
                let padding = d.b64_json.bytes().rev().take_while(|b| *b == b'=').count() as u64;
                (len / 4 * 3).saturating_sub(padding)
            })
            .sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(json: &str) -> ImageRequest {
        serde_json::from_str(json).expect("valid request")
    }

    #[test]
    fn parses_the_openai_shape_and_keeps_unknown_fields() {
        let r = req(r#"{"model":"m","prompt":"a fox","n":2,"size":"1024x1024"}"#);
        assert_eq!(r.count(), 2);
        assert_eq!(r.extra["size"], "1024x1024");
        assert!(r.validate().is_ok());
    }

    #[test]
    fn n_defaults_to_one() {
        assert_eq!(req(r#"{"model":"m","prompt":"p"}"#).count(), 1);
    }

    #[test]
    fn contract_violations_are_lm_1001_naming_the_field() {
        for (body, field) in [
            (r#"{"model":"m","prompt":"  "}"#, "prompt"),
            (r#"{"model":"m","prompt":"p","n":0}"#, "`n`"),
            (r#"{"model":"m","prompt":"p","n":17}"#, "`n`"),
            (
                r#"{"model":"m","prompt":"p","response_format":"url"}"#,
                "response_format",
            ),
            (r#"{"model":"m","prompt":"p","stream":true}"#, "stream"),
        ] {
            let err = req(body).validate().unwrap_err();
            assert_eq!(err.code(), "LM-1001", "{body}");
            assert!(err.to_string().contains(field), "{body}: {err}");
        }
    }

    #[test]
    fn b64_json_response_format_is_accepted() {
        assert!(
            req(r#"{"model":"m","prompt":"p","response_format":"b64_json"}"#)
                .validate()
                .is_ok()
        );
    }

    #[test]
    fn decoded_bytes_follow_base64_padding() {
        use base64::Engine;
        let encode = |s: &str| base64::engine::general_purpose::STANDARD.encode(s);
        let resp = ImageResponse {
            created: 0,
            data: ["<svg/>", "<svg></svg>", "abc"]
                .iter()
                .map(|s| ImageData {
                    b64_json: encode(s),
                    revised_prompt: None,
                })
                .collect(),
            output_format: Some("svg".to_owned()),
            usage: None,
        };
        assert_eq!(resp.decoded_bytes(), 6 + 11 + 3);
    }

    fn edit(json: &str) -> ImageEditRequest {
        serde_json::from_str(json).expect("valid edit request")
    }

    #[test]
    fn an_edit_request_parses_the_openai_json_shape() {
        let r = edit(
            r#"{"model":"m","prompt":"make it blue","images":[{"image_url":"https://x/a.png"},{"image_url":"data:image/png;base64,iVBO"}],"size":"1024x1024"}"#,
        );
        assert_eq!(r.images.len(), 2);
        assert!(r.images[0].is_remote());
        assert_eq!(r.images[1].as_data_uri(), Some(("image/png", "iVBO")));
        assert_eq!(r.extra["size"], "1024x1024");
        assert!(r.validate().is_ok());
    }

    #[test]
    fn an_edit_without_prompt_is_valid() {
        let r = edit(r#"{"model":"m","images":[{"image_url":"data:image/png;base64,AAAA"}]}"#);
        assert_eq!(r.prompt(), None);
        assert!(r.validate().is_ok());
    }

    #[test]
    fn edit_contract_violations_are_lm_1001_naming_the_field() {
        let img = r#"[{"image_url":"https://x/a.png"}]"#;
        let many = format!(
            "[{}]",
            vec![r#"{"image_url":"https://x/a.png"}"#; MAX_INPUT_IMAGES + 1].join(",")
        );
        for (body, field) in [
            (r#"{"model":"m","prompt":"p"}"#.to_owned(), "`images`"),
            (format!(r#"{{"model":"m","images":{many}}}"#), "`images`"),
            (
                r#"{"model":"m","images":[{"image_url":"ftp://x"}]}"#.to_owned(),
                "images[0]",
            ),
            (
                format!(r#"{{"model":"m","images":{img},"mask":{{"image_url":"x"}}}}"#),
                "mask",
            ),
            (
                format!(r#"{{"model":"m","prompt":" ","images":{img}}}"#),
                "prompt",
            ),
            (format!(r#"{{"model":"m","n":0,"images":{img}}}"#), "`n`"),
            (
                format!(r#"{{"model":"m","response_format":"url","images":{img}}}"#),
                "response_format",
            ),
            (
                format!(r#"{{"model":"m","stream":true,"images":{img}}}"#),
                "stream",
            ),
        ] {
            let err = edit(&body).validate().unwrap_err();
            assert_eq!(err.code(), "LM-1001", "{body}");
            assert!(err.to_string().contains(field), "{body}: {err}");
        }
    }

    #[test]
    fn response_omits_absent_optionals() {
        let resp = ImageResponse {
            created: 1,
            data: vec![],
            output_format: None,
            usage: None,
        };
        assert_eq!(
            serde_json::to_string(&resp).unwrap(),
            r#"{"created":1,"data":[]}"#
        );
    }
}
