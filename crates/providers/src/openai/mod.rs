//! OpenAI provider - the canonical reference implementation.
//!
//! For embeddings the OpenAI wire schema is identical to our internal
//! [`EmbedRequest`]/[`EmbedResponse`], so translation is a near-passthrough.
//! Later capabilities (chat, M4) will add a `translate.rs`.

mod responses;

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

/// Default OpenAI API base (includes the `/v1` prefix).
pub(crate) const DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";

/// OpenAI's documented maximum number of inputs per embeddings request.
const MAX_BATCH_SIZE: usize = 2048;

/// An OpenAI-compatible embeddings provider.
///
/// Also serves any OpenAI-compatible endpoint (vLLM, LiteLLM, etc.) via a
/// custom `base_url`.
pub struct OpenAiProvider {
    client: reqwest::Client,
    /// The configured provider name, used to attribute upstream errors.
    provider_name: String,
    base_url: String,
    /// Bearer token. Redacted from `Debug`; never logged.
    api_key: Option<String>,
    /// Whether the upstream understands OpenAI's `developer` role. Only the
    /// `openai` kind does; every other OpenAI-compatible host gets those
    /// messages as `system` (see [`OpenAiProvider::with_native_developer_role`]).
    native_developer_role: bool,
}

impl OpenAiProvider {
    /// Construct a provider. `base_url` defaults to the public OpenAI API.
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
            native_developer_role: false,
        }
    }

    /// Declare whether the upstream has OpenAI's `developer` role (default
    /// `false`). When it does not, `developer` messages are rewritten to
    /// `system` in place before sending: OpenAI defines the two as
    /// equivalent, and hosts such as vLLM chat templates reject the role.
    #[must_use]
    pub fn with_native_developer_role(mut self, native: bool) -> Self {
        self.native_developer_role = native;
        self
    }

    /// Apply the `developer` role policy to an outgoing request.
    fn prepare_roles(&self, req: &mut ChatRequest) {
        if !self.native_developer_role {
            developer_role_as_system(&mut req.messages);
        }
    }

    /// Send an embeddings request and return the upstream body. Shared
    /// transport + error classification; a client disconnect aborts the
    /// in-flight call (see `post_json`).
    async fn post_embed(
        &self,
        req: &EmbedRequest,
        cancel: &CancellationToken,
    ) -> Result<Bytes, ProviderError> {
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
        // This entry point is non-streaming; never ask the upstream to stream.
        req.stream = false;
        self.prepare_roles(&mut req);
        if self.native_developer_role && responses::required(&req) {
            let body = responses::request(&req)?;
            let bytes = post_json(
                &self.client,
                &format!("{}/responses", self.base_url),
                &body,
                self.api_key.as_deref(),
                &self.provider_name,
                cancel,
            )
            .await?;
            return responses::completion(&bytes);
        }
        let url = format!("{}/chat/completions", self.base_url);
        post_json(
            &self.client,
            &url,
            &req,
            self.api_key.as_deref(),
            &self.provider_name,
            cancel,
        )
        .await
    }
}

/// Redacted so the API key can never reach a log line via `{:?}`.
impl fmt::Debug for OpenAiProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenAiProvider")
            .field("provider_name", &self.provider_name)
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            // `client` is intentionally omitted.
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl EmbeddingProvider for OpenAiProvider {
    async fn embed(
        &self,
        req: EmbedRequest,
        cancel: CancellationToken,
    ) -> Result<EmbedResponse, ProviderError> {
        let bytes = self.post_embed(&req, &cancel).await?;

        // The detail stays out of the client response (from_provider discards
        // it) so a malformed body cannot leak upstream data.
        serde_json::from_slice::<EmbedResponse>(&bytes)
            .map_err(|e| ProviderError::Translation(format!("openai embeddings response: {e}")))
    }

    async fn embed_completion(
        &self,
        req: EmbedRequest,
        cancel: CancellationToken,
    ) -> Result<EmbedCompletion, ProviderError> {
        // The upstream was sent the client's `encoding_format`, so its vectors
        // normally come back in the encoding the client wants: keep the body
        // as bytes when they do (ADR 004, 2026-11-12).
        let bytes = self.post_embed(&req, &cancel).await?;
        EmbedCompletion::from_openai_body(bytes, req.output_encoding())
            .map_err(|e| ProviderError::Translation(format!("openai embeddings response: {e}")))
    }

    fn max_batch_size(&self) -> usize {
        MAX_BATCH_SIZE
    }
}

#[async_trait]
impl ChatProvider for OpenAiProvider {
    async fn chat(
        &self,
        req: ChatRequest,
        cancel: CancellationToken,
    ) -> Result<ChatResponse, ProviderError> {
        let bytes = self.post_chat(req, &cancel).await?;
        serde_json::from_slice::<ChatResponse>(&bytes)
            .map_err(|e| ProviderError::Translation(format!("openai chat response: {e}")))
    }

    async fn chat_completion(
        &self,
        req: ChatRequest,
        cancel: CancellationToken,
    ) -> Result<ChatCompletion, ProviderError> {
        // The upstream already answers in the OpenAI format: keep its body as
        // bytes when nothing in it has to change (ADR 004, 2026-11-12).
        let bytes = self.post_chat(req, &cancel).await?;
        ChatCompletion::from_openai_body(bytes)
            .map_err(|e| ProviderError::Translation(format!("openai chat response: {e}")))
    }

    async fn chat_stream(
        &self,
        req: ChatRequest,
        cancel: CancellationToken,
    ) -> Result<BoxStream<'static, Result<ChatChunk, ProviderError>>, ProviderError> {
        // Typed fallback (rarely used: the server streams via chat_stream_bytes).
        let resp = self.chat(req, cancel).await?;
        Ok(single_shot_stream(resp))
    }

    async fn chat_stream_bytes(
        &self,
        mut req: ChatRequest,
        cancel: CancellationToken,
    ) -> Result<BoxStream<'static, Result<Bytes, ProviderError>>, ProviderError> {
        // Zero-copy passthrough: OpenAI already speaks OpenAI SSE, so forward
        // the upstream body bytes verbatim (framing + `[DONE]`), no per-chunk
        // serde round trip. See ADR 004. An in-stream error is an error.
        enable_stream_usage(&mut req);
        self.prepare_roles(&mut req);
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
        Ok(guard_errors(bytes, &self.provider_name))
    }
}
