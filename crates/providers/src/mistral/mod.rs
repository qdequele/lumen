//! Mistral provider - chat completions, embeddings and OCR.
//!
//! Both of Mistral's `chat/completions` and `embeddings` endpoints are
//! OpenAI-compatible, so this is a near-passthrough (like [`crate::openai`]).
//! One exception: reasoning models answer with `content` as an array of
//! chunks, which [`content`] flattens to the OpenAI string shape.
//!
//! OCR (`POST /v1/ocr`, ADR 027) is served natively by the same instance
//! ([`ocr`]): the gateway's public OCR format is Mistral's own.

use async_trait::async_trait;
use bytes::Bytes;
use futures::stream::BoxStream;
use lumen_core::{
    developer_role_as_system, ChatChunk, ChatCompletion, ChatProvider, ChatRequest, ChatResponse,
    EmbedCompletion, EmbedRequest, EmbedResponse, EmbeddingProvider, ProviderError,
};
use std::fmt;
use tokio_util::sync::CancellationToken;

use crate::chat::{enable_stream_usage, single_shot_stream};
use crate::http::{open_stream, post_json};
use crate::passthrough::guard_errors;

mod content;
pub mod ocr;

/// Default Mistral API base (includes the `/v1` prefix).
pub(crate) const DEFAULT_BASE_URL: &str = "https://api.mistral.ai/v1";

/// Conservative batch ceiling for Mistral embeddings.
const MAX_BATCH_SIZE: usize = 512;

/// A Mistral chat provider.
pub struct MistralProvider {
    client: reqwest::Client,
    provider_name: String,
    base_url: String,
    /// Bearer token. Redacted from `Debug`; never logged.
    api_key: Option<String>,
}

impl MistralProvider {
    /// Construct a provider. `base_url` defaults to the public Mistral API.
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

    /// Send an embeddings request and return the upstream body.
    async fn post_embed(
        &self,
        req: &EmbedRequest,
        cancel: &CancellationToken,
    ) -> Result<Bytes, ProviderError> {
        // Mistral's embeddings API takes strings only (unlike OpenAI, it does
        // not accept token-id arrays); the passthrough would forward a raw int
        // array and fail opaquely upstream. Honest 400 before any call
        // (issue #25).
        crate::mapping::reject_pretokenized_input(&self.provider_name, &req.input)?;

        // OpenAI-compatible schema: near-passthrough in both directions.
        let url = format!("{}/embeddings", self.base_url);
        post_json(
            &self.client,
            &url,
            req,
            self.api_key.as_deref(),
            &self.provider_name,
            cancel,
        )
        .await
    }

    /// Send a non-streaming completion and return the upstream body.
    async fn post_chat(
        &self,
        mut req: ChatRequest,
        cancel: &CancellationToken,
    ) -> Result<Bytes, ProviderError> {
        req.stream = false;
        // Mistral has no `developer` role (OpenAI's alias for `system`).
        developer_role_as_system(&mut req.messages);
        content::strip_reasoning(&mut req.messages);
        let url = format!("{}/chat/completions", self.base_url);
        let body = post_json(
            &self.client,
            &url,
            &req,
            self.api_key.as_deref(),
            &self.provider_name,
            cancel,
        )
        .await?;
        // Reasoning models send `content` as chunks: flatten them so the
        // body (forwarded or parsed) has OpenAI's string content.
        Ok(content::normalize_completion(body))
    }
}

/// Redacted so the API key can never reach a log line via `{:?}`.
impl fmt::Debug for MistralProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MistralProvider")
            .field("provider_name", &self.provider_name)
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl ChatProvider for MistralProvider {
    async fn chat(
        &self,
        req: ChatRequest,
        cancel: CancellationToken,
    ) -> Result<ChatResponse, ProviderError> {
        let bytes = self.post_chat(req, &cancel).await?;
        serde_json::from_slice::<ChatResponse>(&bytes)
            .map_err(|e| ProviderError::Translation(format!("mistral chat response: {e}")))
    }

    async fn chat_completion(
        &self,
        req: ChatRequest,
        cancel: CancellationToken,
    ) -> Result<ChatCompletion, ProviderError> {
        // Mistral answers in the OpenAI format: keep its body as bytes when
        // nothing in it has to change (ADR 004, 2026-11-12).
        let bytes = self.post_chat(req, &cancel).await?;
        ChatCompletion::from_openai_body(bytes)
            .map_err(|e| ProviderError::Translation(format!("mistral chat response: {e}")))
    }

    async fn chat_stream(
        &self,
        req: ChatRequest,
        cancel: CancellationToken,
    ) -> Result<BoxStream<'static, Result<ChatChunk, ProviderError>>, ProviderError> {
        let resp = self.chat(req, cancel).await?;
        Ok(single_shot_stream(resp))
    }

    async fn chat_stream_bytes(
        &self,
        mut req: ChatRequest,
        cancel: CancellationToken,
    ) -> Result<BoxStream<'static, Result<Bytes, ProviderError>>, ProviderError> {
        // Zero-copy passthrough (Mistral speaks OpenAI SSE), except for the
        // frames whose `content` is an array of chunks. See ADR 004.
        enable_stream_usage(&mut req);
        developer_role_as_system(&mut req.messages);
        content::strip_reasoning(&mut req.messages);
        let url = format!("{}/chat/completions", self.base_url);
        let bytes = open_stream(
            &self.client,
            &url,
            &req,
            self.api_key.as_deref(),
            &self.provider_name,
            &cancel,
        )
        .await?;
        let bytes = guard_errors(bytes, &self.provider_name);
        Ok(content::normalize_stream(bytes))
    }
}

#[async_trait]
impl EmbeddingProvider for MistralProvider {
    async fn embed(
        &self,
        req: EmbedRequest,
        cancel: CancellationToken,
    ) -> Result<EmbedResponse, ProviderError> {
        let bytes = self.post_embed(&req, &cancel).await?;
        serde_json::from_slice::<EmbedResponse>(&bytes)
            .map_err(|e| ProviderError::Translation(format!("mistral embeddings response: {e}")))
    }

    async fn embed_completion(
        &self,
        req: EmbedRequest,
        cancel: CancellationToken,
    ) -> Result<EmbedCompletion, ProviderError> {
        // Keep the body as bytes when its vectors are already in the encoding
        // the client wants (ADR 004, 2026-11-12).
        let bytes = self.post_embed(&req, &cancel).await?;
        EmbedCompletion::from_openai_body(bytes, req.output_encoding())
            .map_err(|e| ProviderError::Translation(format!("mistral embeddings response: {e}")))
    }

    fn max_batch_size(&self) -> usize {
        MAX_BATCH_SIZE
    }
}
