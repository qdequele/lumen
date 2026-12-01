//! QuiverAI provider - SVG generation (Arrow models, ADR 024).
//!
//! Quiver's text-to-SVG endpoint is `POST /v1/svgs/generations` with bearer
//! auth. The request carries `model`, `prompt` and an optional count `n`; the
//! response carries one `data` entry per image, each holding the raw SVG
//! markup in `svg`, plus token `usage` for token-priced models. Fixed-credit
//! models report zero usage: those zeros are dropped so the gateway derives an
//! estimate flagged `estimated` (ADR 003) instead of recording a silent zero.
//!
//! The gateway answers in OpenAI's Images format, so each SVG is returned as
//! base64 in `b64_json` with `output_format = "svg"`.
//!
//! Quiver-specific request fields are forwarded when the client sends them
//! (see [`FORWARDED_FIELDS`]); every other unknown field is dropped. Arrow
//! Telos rejects the sampling fields with a 400, which reaches the client as
//! the upstream error it is.

use async_trait::async_trait;
use base64::Engine;
use lumen_core::{
    ImageData, ImageProvider, ImageRequest, ImageResponse, ImageUsage, ProviderError,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio_util::sync::CancellationToken;

use crate::http::post_json;

/// Default QuiverAI API base (includes the `/v1` prefix).
pub const DEFAULT_BASE_URL: &str = "https://api.quiver.ai/v1";

/// The one image encoding Quiver produces.
const OUTPUT_FORMAT: &str = "svg";

/// Quiver request fields forwarded verbatim from the client body.
const FORWARDED_FIELDS: &[&str] = &[
    "instructions",
    "references",
    "temperature",
    "top_p",
    "presence_penalty",
    "max_output_tokens",
    "reasoning_effort",
    "attributes",
];

/// A QuiverAI provider serving image generation.
pub struct QuiverProvider {
    client: reqwest::Client,
    provider_name: String,
    base_url: String,
    /// Bearer token. Redacted from `Debug`; never logged.
    api_key: Option<String>,
}

impl QuiverProvider {
    /// Construct a provider. `base_url` defaults to the public QuiverAI API.
    #[must_use]
    pub fn new(
        client: reqwest::Client,
        provider_name: impl Into<String>,
        base_url: Option<String>,
        api_key: Option<String>,
    ) -> Self {
        let base_url = base_url
            .unwrap_or_else(|| DEFAULT_BASE_URL.to_owned())
            .trim_end_matches('/')
            .to_owned();
        Self {
            client,
            provider_name: provider_name.into(),
            base_url,
            api_key,
        }
    }
}

/// Redacted so the API key can never reach a log line via `{:?}`.
impl fmt::Debug for QuiverProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QuiverProvider")
            .field("provider_name", &self.provider_name)
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .finish_non_exhaustive()
    }
}

#[derive(Serialize)]
struct QuiverRequest<'a> {
    model: &'a str,
    prompt: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    n: Option<u32>,
    /// Always `false`: the gateway does not stream images (ADR 024, D5).
    stream: bool,
    #[serde(flatten)]
    forwarded: Map<String, Value>,
}

#[derive(Deserialize)]
struct QuiverResponse {
    #[serde(default)]
    created: Option<u64>,
    #[serde(default)]
    data: Vec<QuiverSvg>,
    #[serde(default)]
    usage: Option<QuiverUsage>,
}

#[derive(Deserialize)]
struct QuiverSvg {
    svg: String,
}

// Field names are Quiver's wire names.
#[allow(clippy::struct_field_names)]
#[derive(Deserialize)]
struct QuiverUsage {
    #[serde(default)]
    input_tokens: u64,
    #[serde(default)]
    output_tokens: u64,
    #[serde(default)]
    total_tokens: u64,
}

#[async_trait]
impl ImageProvider for QuiverProvider {
    async fn generate_image(
        &self,
        mut req: ImageRequest,
        cancel: CancellationToken,
    ) -> Result<ImageResponse, ProviderError> {
        // Quiver only draws SVG: asking it for a raster format is a client
        // fault, refused before any upstream call (ADR 024, D4).
        if let Some(format) = req.output_format.as_deref() {
            if !format.eq_ignore_ascii_case(OUTPUT_FORMAT) {
                return Err(ProviderError::UnsupportedInput {
                    provider: self.provider_name.clone(),
                    reason: format!("the '{format}' output format (it returns svg)"),
                });
            }
        }

        let forwarded: Map<String, Value> = FORWARDED_FIELDS
            .iter()
            .filter_map(|name| req.extra.remove(*name).map(|v| ((*name).to_owned(), v)))
            .collect();
        let body = QuiverRequest {
            model: &req.model,
            prompt: &req.prompt,
            n: req.n,
            stream: false,
            forwarded,
        };

        let url = format!("{}/svgs/generations", self.base_url);
        let bytes = post_json(
            &self.client,
            &url,
            &body,
            self.api_key.as_deref(),
            &self.provider_name,
            &cancel,
        )
        .await?;

        let parsed: QuiverResponse = serde_json::from_slice(&bytes)
            .map_err(|e| ProviderError::Translation(format!("quiver svg response: {e}")))?;
        if parsed.data.is_empty() {
            return Err(ProviderError::Translation(
                "quiver svg response: no image in `data`".to_owned(),
            ));
        }

        let encoder = base64::engine::general_purpose::STANDARD;
        Ok(ImageResponse {
            created: parsed.created.unwrap_or_else(unix_now),
            data: parsed
                .data
                .into_iter()
                .map(|d| ImageData {
                    b64_json: encoder.encode(d.svg.as_bytes()),
                    revised_prompt: None,
                })
                .collect(),
            output_format: Some(OUTPUT_FORMAT.to_owned()),
            // Fixed-credit models report zeros "for compatibility": not a
            // usage report, so the gateway estimates instead (ADR 003).
            usage: parsed
                .usage
                .filter(|u| u.input_tokens > 0 || u.output_tokens > 0)
                .map(|u| ImageUsage {
                    input_tokens: u.input_tokens,
                    output_tokens: u.output_tokens,
                    total_tokens: u
                        .total_tokens
                        .max(u.input_tokens.saturating_add(u.output_tokens)),
                    estimated: None,
                }),
        })
    }
}

/// Seconds since the Unix epoch (0 if the clock is before it).
fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_never_leaks_the_api_key() {
        let provider = QuiverProvider::new(
            reqwest::Client::new(),
            "quiver",
            None,
            Some("sk-test-super-secret".to_owned()),
        );
        let debug = format!("{provider:?}");
        assert!(!debug.contains("sk-test-super-secret"));
        assert!(debug.contains("<redacted>"));
    }
}
