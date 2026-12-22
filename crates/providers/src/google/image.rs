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
//!
//! An edit (ADR 025) is the same interaction with the input images added
//! after the prompt as inline `image` parts. Only base64 data URIs are
//! accepted: the gateway never fetches a remote URL, and the Interactions
//! API does not take arbitrary ones. Masks are not supported.

use async_trait::async_trait;
use futures::future::try_join_all;
use lumen_core::attempt::{self, Spent};
use lumen_core::{
    tokens, ImageData, ImageEditRequest, ImageProvider, ImageRequest, ImageResponse, ImageUsage,
    ProviderError,
};
use serde::{Deserialize, Serialize};
use serde_json::Map;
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
    input: &'a [InteractionInput<'a>],
    response_format: ResponseFormat<'a>,
    store: bool,
}

#[derive(Serialize)]
struct InteractionInput<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<&'a str>,
    /// Base64 bytes of an `image` part.
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mime_type: Option<&'a str>,
}

/// What one interaction is asked to do: the prompt, any input images, and
/// the output options.
struct Job<'a> {
    model: &'a str,
    input: Vec<InteractionInput<'a>>,
    output_format: Option<&'a str>,
    extra: &'a Map<String, Value>,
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

/// The one size field the Interactions API takes (`1K`, `2K`, `4K`).
fn image_size(extra: &Map<String, Value>) -> Option<&str> {
    extra.get("image_size").and_then(Value::as_str)
}

impl Job<'_> {
    /// The input tokens of one interaction, estimated (ADR 003).
    fn estimated_input(&self) -> u64 {
        self.input
            .iter()
            .map(|part| match part.text {
                Some(text) => tokens::estimate_text(text),
                None => tokens::estimate_image_tokens(None),
            })
            .sum()
    }

    /// The part of [`estimated_input`](Self::estimated_input) that is images.
    fn estimated_image_input(&self) -> u64 {
        let images = self.input.iter().filter(|part| part.text.is_none());
        images.map(|_| tokens::estimate_image_tokens(None)).sum()
    }
}

impl GoogleProvider {
    async fn generate_one(
        &self,
        job: &Job<'_>,
        cancel: &CancellationToken,
    ) -> Result<Generated, ProviderError> {
        let text_field = |name: &str| job.extra.get(name).and_then(Value::as_str);
        let body = InteractionRequest {
            model: job.model,
            input: &job.input,
            response_format: ResponseFormat {
                kind: "image",
                mime_type: job
                    .output_format
                    .map(|format| format!("image/{}", format.to_ascii_lowercase())),
                aspect_ratio: text_field("aspect_ratio"),
                image_size: image_size(job.extra),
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
        let usage = parsed.usage;
        let input_tokens = usage.as_ref().map_or(0, |u| u.total_input_tokens);
        let output_tokens = usage.as_ref().map_or(0, |u| {
            u.total_output_tokens.saturating_add(u.total_thought_tokens)
        });
        let Some(image) = image else {
            // A refusal or a text-only answer: no image to return. Nothing of
            // the answer is logged or echoed (it may quote the prompt). The
            // tokens it reports are billed upstream, so they are settled.
            attempt::note_refused(Spent {
                tokens_in: input_tokens,
                image_tokens_in: job.estimated_image_input().min(input_tokens),
                tokens_out: output_tokens,
                ..Spent::default()
            });
            return Err(ProviderError::Translation(
                "google interaction response: the model returned no image".to_owned(),
            ));
        };
        Ok(Generated {
            b64: image.data.unwrap_or_default(),
            mime_type: image.mime_type,
            input_tokens,
            output_tokens,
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
        let job = Job {
            model: &req.model,
            input: vec![text_part(&req.prompt)],
            output_format: req.output_format.as_deref(),
            extra: &req.extra,
        };
        self.run(&job, req.count(), &cancel).await
    }

    async fn edit_image(
        &self,
        req: ImageEditRequest,
        cancel: CancellationToken,
    ) -> Result<ImageResponse, ProviderError> {
        let unsupported = |reason: &str| ProviderError::UnsupportedInput {
            provider: self.provider_name.clone(),
            reason: reason.to_owned(),
        };
        let Some(prompt) = req.prompt() else {
            return Err(unsupported("an image edit without a `prompt`"));
        };
        if req.mask.is_some() {
            return Err(unsupported("a mask"));
        }
        let mut input = Vec::with_capacity(req.images.len() + 1);
        input.push(text_part(prompt));
        for image in &req.images {
            let Some((mime_type, data)) = image.as_data_uri() else {
                return Err(unsupported(
                    "a remote image URL (send the image as a base64 data URI)",
                ));
            };
            input.push(InteractionInput {
                kind: "image",
                text: None,
                data: Some(data),
                mime_type: Some(mime_type),
            });
        }
        let job = Job {
            model: &req.model,
            input,
            output_format: req.output_format.as_deref(),
            extra: &req.extra,
        };
        self.run(&job, req.count(), &cancel).await
    }

    fn requested_sizes(&self, extra: &Map<String, Value>) -> Vec<String> {
        image_size(extra).map(str::to_owned).into_iter().collect()
    }

    /// One interaction yields one image.
    fn upstream_calls(&self, count: u32) -> u32 {
        count
    }

    fn image_provider_name(&self) -> &str {
        &self.provider_name
    }
}

fn text_part(text: &str) -> InteractionInput<'_> {
    InteractionInput {
        kind: "text",
        text: Some(text),
        data: None,
        mime_type: None,
    }
}

impl GoogleProvider {
    /// `count` concurrent interactions of `job`, their images and usage added
    /// up.
    async fn run(
        &self,
        job: &Job<'_>,
        count: u32,
        cancel: &CancellationToken,
    ) -> Result<ImageResponse, ProviderError> {
        let calls = (0..count).map(|_| async {
            // Reported on its own: when another interaction fails, the images
            // already made are still settled (ADR 030).
            let call = attempt::sub_call(Spent {
                tokens_in: job.estimated_input(),
                image_tokens_in: job.estimated_image_input(),
                units: 1,
                ..Spent::default()
            });
            let result = self.generate_one(job, cancel).await;
            match &result {
                Ok(image) => call.completed(Some((image.input_tokens, image.output_tokens))),
                Err(error) => call.failed(error),
            }
            result
        });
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
            output_format: output_format.or_else(|| job.output_format.map(str::to_owned)),
            // No counts: the gateway estimates (ADR 003).
            usage: (input_tokens > 0 || output_tokens > 0).then_some(ImageUsage {
                input_tokens,
                output_tokens,
                input_tokens_details: None,
                total_tokens: input_tokens.saturating_add(output_tokens),
                estimated: None,
            }),
        })
    }
}
