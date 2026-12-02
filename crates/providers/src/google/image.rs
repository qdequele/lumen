//! Gemini image generation (the "Nano Banana" models) through the Gemini
//! API's Interactions endpoint (ADR 024, 2026-12-02 amendment).
//!
//! `POST /v1beta/interactions` with the key in `x-goog-api-key`. The request
//! names the model, carries the prompt as one text input and asks for an
//! image with `response_format = { "type": "image" }`; the image comes back
//! as base64 in a `model_output` step. Gemini's OpenAI compatibility layer is
//! not used: it routes image calls to `predict`, which the current image
//! models do not serve (it answers 404 for them).
//!
//! One interaction yields one image, so a request for `n` images is `n`
//! concurrent interactions whose images and usage are added up. An attempt
//! fails as a whole if any of them fails.
//!
//! `store = false` on every call: the gateway keeps no state, and nothing the
//! caller sends should be retained upstream for a later turn.

use async_trait::async_trait;
use futures::future::try_join_all;
use lumen_core::{
    ImageData, ImageProvider, ImageRequest, ImageResponse, ImageUsage, ProviderError,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use super::GoogleProvider;
use crate::http::post_json_with_headers;
use crate::images::{format_of_media_type, sniff_format, unix_now};

/// The API revision whose response shape (`steps`) this module parses.
const API_REVISION: &str = "2026-05-20";

#[derive(Serialize)]
struct InteractionRequest<'a> {
    model: &'a str,
    input: [InteractionInput<'a>; 1],
    response_format: ResponseFormat<'a>,
    store: bool,
}

#[derive(Serialize)]
struct InteractionInput<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    text: &'a str,
}

#[derive(Serialize)]
struct ResponseFormat<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    mime_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    aspect_ratio: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    image_size: Option<&'a str>,
}

#[derive(Deserialize)]
struct InteractionResponse {
    /// The model's output, step by step (thoughts, tool calls, output).
    #[serde(default)]
    steps: Vec<Step>,
    /// The shape of older API revisions: output blocks at the top level.
    #[serde(default)]
    outputs: Vec<Block>,
    #[serde(default)]
    usage: Option<InteractionUsage>,
}

#[derive(Deserialize)]
struct Step {
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    content: Vec<Block>,
}

#[derive(Deserialize)]
struct Block {
    #[serde(rename = "type", default)]
    kind: String,
    /// Base64 image bytes, for an `image` block.
    #[serde(default)]
    data: Option<String>,
    #[serde(default)]
    mime_type: Option<String>,
}

/// Token counts of one interaction. Both spellings are read: the Interactions
/// API names them `total_*`, and a zero or absent count is "not reported".
// Field names are the Interactions API's wire names.
#[allow(clippy::struct_field_names)]
#[derive(Deserialize)]
struct InteractionUsage {
    #[serde(default, alias = "input_tokens")]
    total_input_tokens: u64,
    #[serde(default, alias = "output_tokens")]
    total_output_tokens: u64,
    /// Thinking tokens, billed as output and reported apart from it.
    #[serde(default, alias = "thought_tokens")]
    total_thought_tokens: u64,
}

/// One generated image and what its interaction used.
struct Generated {
    b64: String,
    mime_type: Option<String>,
    input_tokens: u64,
    output_tokens: u64,
}

impl GoogleProvider {
    async fn generate_one(
        &self,
        req: &ImageRequest,
        cancel: &CancellationToken,
    ) -> Result<Generated, ProviderError> {
        let text_field = |name: &str| req.extra.get(name).and_then(Value::as_str);
        let body = InteractionRequest {
            model: &req.model,
            input: [InteractionInput {
                kind: "text",
                text: &req.prompt,
            }],
            response_format: ResponseFormat {
                kind: "image",
                mime_type: req
                    .output_format
                    .as_deref()
                    .map(|format| format!("image/{}", format.to_ascii_lowercase())),
                aspect_ratio: text_field("aspect_ratio"),
                image_size: text_field("image_size"),
            },
            store: false,
        };
        let url = format!("{}/v1beta/interactions", self.base_url);
        let headers = [
            ("x-goog-api-key", self.api_key.as_deref().unwrap_or("")),
            ("Api-Revision", API_REVISION),
        ];
        let bytes = post_json_with_headers(
            &self.client,
            &url,
            &body,
            &headers,
            &self.provider_name,
            cancel,
        )
        .await?;
        let parsed: InteractionResponse = serde_json::from_slice(&bytes)
            .map_err(|e| ProviderError::Translation(format!("google interaction response: {e}")))?;

        let image = parsed
            .steps
            .into_iter()
            .filter(|step| step.kind == "model_output")
            .flat_map(|step| step.content)
            .chain(parsed.outputs)
            .find(|block| {
                block.kind == "image" && block.data.as_deref().is_some_and(|d| !d.is_empty())
            });
        let Some(image) = image else {
            // A refusal or a text-only answer: no image to return. Nothing of
            // the answer is logged or echoed (it may quote the prompt).
            return Err(ProviderError::Translation(
                "google interaction response: the model returned no image".to_owned(),
            ));
        };
        let usage = parsed.usage;
        Ok(Generated {
            b64: image.data.unwrap_or_default(),
            mime_type: image.mime_type,
            input_tokens: usage.as_ref().map_or(0, |u| u.total_input_tokens),
            output_tokens: usage.as_ref().map_or(0, |u| {
                u.total_output_tokens.saturating_add(u.total_thought_tokens)
            }),
        })
    }
}

#[async_trait]
impl ImageProvider for GoogleProvider {
    async fn generate_image(
        &self,
        req: ImageRequest,
        cancel: CancellationToken,
    ) -> Result<ImageResponse, ProviderError> {
        let calls = (0..req.count()).map(|_| self.generate_one(&req, &cancel));
        let images = try_join_all(calls).await?;

        let input_tokens = images
            .iter()
            .fold(0_u64, |sum, i| sum.saturating_add(i.input_tokens));
        let output_tokens = images
            .iter()
            .fold(0_u64, |sum, i| sum.saturating_add(i.output_tokens));
        let output_format = images.first().and_then(|first| {
            first
                .mime_type
                .as_deref()
                .and_then(format_of_media_type)
                .or_else(|| sniff_format(&first.b64))
        });
        Ok(ImageResponse {
            created: unix_now(),
            data: images
                .into_iter()
                .map(|image| ImageData {
                    b64_json: image.b64,
                    revised_prompt: None,
                })
                .collect(),
            output_format: output_format.or(req.output_format),
            // No counts: the gateway estimates (ADR 003).
            usage: (input_tokens > 0 || output_tokens > 0).then_some(ImageUsage {
                input_tokens,
                output_tokens,
                total_tokens: input_tokens.saturating_add(output_tokens),
                estimated: None,
            }),
        })
    }
}
