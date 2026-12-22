//! Capability traits implemented by providers.
//!
//! Every method that performs an upstream call takes a [`CancellationToken`].
//! When the token fires (because the downstream client disconnected), the
//! provider MUST abort its in-flight HTTP request so the upstream model stops
//! generating - dropping the response body is not enough (lesson: LiteLLM
//! issue #22805).

use crate::chat::{ChatChunk, ChatCompletion, ChatRequest, ChatResponse};
use crate::decisions::{DecisionLimits, DecisionRequest, DecisionResponse};
use crate::embed::{EmbedCompletion, EmbedRequest, EmbedResponse};
use crate::error::{GatewayError, ProviderError};
use crate::image::{ImageEditRequest, ImageRequest, ImageResponse};
use crate::ocr::{OcrInputSupport, OcrRequest, OcrResponse};
use crate::rerank::{RerankRequest, RerankResponse};
use crate::transcription::{TranscriptionRequest, TranscriptionResponse};
use async_trait::async_trait;
use bytes::Bytes;
use futures::stream::{self, BoxStream, StreamExt};
use tokio_util::sync::CancellationToken;

/// A provider that can serve chat completions.
#[async_trait]
pub trait ChatProvider: Send + Sync {
    /// Perform a non-streaming chat completion.
    async fn chat(
        &self,
        req: ChatRequest,
        cancel: CancellationToken,
    ) -> Result<ChatResponse, ProviderError>;

    /// Perform a non-streaming chat completion for the request path, which
    /// forwards an upstream body unchanged when it can (ADR 004, 2026-11-12
    /// amendment).
    ///
    /// The default wraps [`chat`](ChatProvider::chat): correct for every
    /// provider that translates a foreign schema. Providers whose upstream
    /// already answers in the OpenAI format override it with
    /// [`ChatCompletion::from_openai_body`], so the body is not parsed into a
    /// [`ChatResponse`] and serialized again.
    async fn chat_completion(
        &self,
        req: ChatRequest,
        cancel: CancellationToken,
    ) -> Result<ChatCompletion, ProviderError> {
        self.chat(req, cancel).await.map(ChatCompletion::Typed)
    }

    /// Perform a streaming chat completion, yielding typed chunks as they arrive.
    ///
    /// The returned stream is `'static` so it can be handed directly to the SSE
    /// responder without borrowing the provider. This is the path translating
    /// providers (Anthropic, Gemini) implement; passthrough providers instead
    /// override [`chat_stream_bytes`](ChatProvider::chat_stream_bytes).
    async fn chat_stream(
        &self,
        req: ChatRequest,
        cancel: CancellationToken,
    ) -> Result<BoxStream<'static, Result<ChatChunk, ProviderError>>, ProviderError>;

    /// Stream the complete SSE response body as raw bytes: `data: {json}\n\n`
    /// frames including the terminal `data: [DONE]\n\n`.
    ///
    /// The default adapts [`chat_stream`](ChatProvider::chat_stream) by
    /// serializing each typed chunk - correct for translating providers.
    /// Passthrough providers (whose upstream already speaks OpenAI SSE) override
    /// this to forward upstream bytes verbatim with no per-chunk `serde` round
    /// trip (zero-copy; see ADR 004). Errors before the first frame surface as
    /// `Err`; a mid-stream failure is emitted as an SSE error frame by the
    /// server. See ADR 004 for the design.
    async fn chat_stream_bytes(
        &self,
        req: ChatRequest,
        cancel: CancellationToken,
    ) -> Result<BoxStream<'static, Result<Bytes, ProviderError>>, ProviderError> {
        let chunks = self.chat_stream(req, cancel).await?;
        let framed = chunks.map(|item| {
            item.map(|chunk| {
                let json = serde_json::to_string(&chunk).unwrap_or_else(|_| "{}".to_owned());
                Bytes::from(format!("data: {json}\n\n"))
            })
        });
        let done = stream::once(async { Ok(Bytes::from_static(b"data: [DONE]\n\n")) });
        Ok(framed.chain(done).boxed())
    }

    /// Whether this provider can accept a remote (`http(s)`) image URL in a
    /// content part. Providers that only accept inline base64 image bytes
    /// (Gemini) return `false`, so the gateway rejects a remote URL with
    /// `LM-2004` rather than forwarding one the upstream cannot fetch.
    fn accepts_remote_image_url(&self) -> bool {
        true
    }

    /// The inline image media types this provider can send (lowercase), when
    /// it takes only some (Bedrock Converse: PNG, JPEG, GIF, WebP). `None`
    /// (the default): any image type. A chat-backed OCR model declares it in
    /// its [`OcrInputSupport`], so a fallback that cannot take the image is
    /// skipped and a primary refuses it with `LM-1001` (ADR 027, D12).
    fn inline_image_types(&self) -> Option<&'static [&'static str]> {
        None
    }

    /// Whether this provider can resolve an Anthropic-native `file_id` image
    /// source (`ImageUrl::anthropic_file_id`). Only the Anthropic provider
    /// does; the gateway rejects a mismatch with `LM-2008` before any
    /// upstream call rather than sending a reference the resolved provider
    /// cannot use.
    fn accepts_anthropic_file_id(&self) -> bool {
        false
    }

    /// Whether this provider can resolve a Gemini-native file/GCS image
    /// source (`ImageUrl::gemini_file_uri`). Only the Google provider does;
    /// the gateway rejects a mismatch with `LM-2008` before any upstream call.
    fn accepts_gemini_file_uri(&self) -> bool {
        false
    }
}

/// A provider that can produce text embeddings.
#[async_trait]
pub trait EmbeddingProvider: Send + Sync {
    /// Embed one or more inputs. Batches larger than [`max_batch_size`] are
    /// split and reassembled in order by the router, not the provider.
    ///
    /// [`max_batch_size`]: EmbeddingProvider::max_batch_size
    async fn embed(
        &self,
        req: EmbedRequest,
        cancel: CancellationToken,
    ) -> Result<EmbedResponse, ProviderError>;

    /// Embed one batch (at most [`max_batch_size`] inputs) for the request
    /// path, which forwards an upstream body unchanged when it can (ADR 004,
    /// 2026-11-12 amendment).
    ///
    /// The default wraps [`embed`](EmbeddingProvider::embed). Providers whose
    /// upstream answers in the OpenAI format override it with
    /// [`EmbedCompletion::from_openai_body`], so vectors already in the
    /// encoding the client asked for are not decoded and encoded again.
    ///
    /// [`max_batch_size`]: EmbeddingProvider::max_batch_size
    async fn embed_completion(
        &self,
        req: EmbedRequest,
        cancel: CancellationToken,
    ) -> Result<EmbedCompletion, ProviderError> {
        self.embed(req, cancel).await.map(EmbedCompletion::Typed)
    }

    /// Maximum number of inputs the upstream accepts in a single request.
    fn max_batch_size(&self) -> usize;
}

/// A provider that can rerank documents against a query.
#[async_trait]
pub trait RerankProvider: Send + Sync {
    /// Score and order `documents` by relevance to `query`.
    async fn rerank(
        &self,
        req: RerankRequest,
        cancel: CancellationToken,
    ) -> Result<RerankResponse, ProviderError>;

    /// The input tokens the upstream is expected to bill for `req` when they
    /// are more than the query and the documents (a rerank turned into
    /// questions repeats its template). `None`: the text of the request.
    fn expected_tokens(&self, req: &RerankRequest) -> Option<u64> {
        let _ = req;
        None
    }
}

/// A provider that answers typed decision questions (ADR 017).
#[async_trait]
pub trait DecisionProvider: Send + Sync {
    /// Answer every question of `req` (with `req.model` already the
    /// upstream id); the call is aborted when `cancel` fires.
    async fn decide(
        &self,
        req: DecisionRequest,
        cancel: CancellationToken,
    ) -> Result<DecisionResponse, ProviderError>;

    /// What this target accepts and how a rerank remap packs calls for it.
    fn limits(&self) -> &DecisionLimits;

    /// The configured provider name (for errors).
    fn provider_name(&self) -> &str;

    /// Whether `req` fits this target, checked before any upstream call so
    /// an incompatible fallback is skipped (spec 7.3).
    ///
    /// # Errors
    /// `LM-1001` naming the question and provider.
    fn check(&self, req: &DecisionRequest) -> Result<(), GatewayError> {
        self.limits().check(req, self.provider_name())
    }
}

/// A provider that can generate images from a prompt (ADR 024).
#[async_trait]
pub trait ImageProvider: Send + Sync {
    /// Generate `req.count()` images for `req.prompt` (with `req.model`
    /// already the upstream id); the call is aborted when `cancel` fires.
    async fn generate_image(
        &self,
        req: ImageRequest,
        cancel: CancellationToken,
    ) -> Result<ImageResponse, ProviderError>;

    /// Produce `req.count()` images from the input images in `req` (ADR
    /// 025), with `req.model` already the upstream id. A provider whose
    /// upstream takes no input image keeps this default: a client fault
    /// (`LM-1001`), refused before any upstream call.
    async fn edit_image(
        &self,
        req: ImageEditRequest,
        cancel: CancellationToken,
    ) -> Result<ImageResponse, ProviderError> {
        let _ = (req, cancel);
        Err(ProviderError::UnsupportedInput {
            provider: self.image_provider_name().to_owned(),
            reason: "image edits (input images)".to_owned(),
        })
    }

    /// The image sizes the upstream is asked for when a request carries these
    /// `extra` fields (`<width>x<height>` for a pair of sides). Only what
    /// this provider sends counts: the price of an image can depend on it, and
    /// a field that is not sent must neither be charged nor refused.
    fn requested_sizes(&self, extra: &serde_json::Map<String, serde_json::Value>) -> Vec<String>;

    /// How many upstream calls a request for `count` images is made of. Each
    /// is billed the whole input, so admission and settlement count the input
    /// that many times. One unless the provider sends a call per image.
    fn upstream_calls(&self, count: u32) -> u32 {
        let _ = count;
        1
    }

    /// Whether the upstream is known to stop at the client's
    /// `max_output_tokens`. Admission then reserves that value; otherwise a
    /// value below the default allowance is not relied on. `false` unless the
    /// vendor documents the field.
    fn honours_max_output_tokens(&self) -> bool {
        false
    }

    /// The configured provider name, for errors.
    fn image_provider_name(&self) -> &str;
}

/// A provider that can transcribe speech to text (ADR 026).
#[async_trait]
pub trait TranscriptionProvider: Send + Sync {
    /// Transcribe `req.file` (with `req.model` already the upstream id); the
    /// call is aborted when `cancel` fires.
    async fn transcribe(
        &self,
        req: TranscriptionRequest,
        cancel: CancellationToken,
    ) -> Result<TranscriptionResponse, ProviderError>;

    /// The configured provider name, for errors.
    fn transcription_provider_name(&self) -> &str;
}

/// A provider that can OCR a document or a page image (ADR 027).
#[async_trait]
pub trait OcrProvider: Send + Sync {
    /// OCR `req.document` (with `req.model` already the upstream id); the
    /// call is aborted when `cancel` fires. The response's `usage` is set
    /// only when the upstream reported token counts: the gateway settles
    /// the rest.
    async fn ocr(
        &self,
        req: OcrRequest,
        cancel: CancellationToken,
    ) -> Result<OcrResponse, ProviderError>;

    /// The configured provider name, for errors.
    fn ocr_provider_name(&self) -> &str;

    /// What input this target takes. The gateway refuses a request the
    /// primary target cannot take, and skips such a fallback target, before
    /// any upstream call (ADR 027, D3, D6, D12).
    fn ocr_input(&self) -> OcrInputSupport;

    /// Whether `req` fits this target, `model` being the client-facing id
    /// the error names.
    ///
    /// # Errors
    /// `LM-1001` for a document sent to an image-only target, `LM-2004` for
    /// a remote URL sent to a target that cannot fetch one.
    fn check_ocr(&self, req: &OcrRequest, model: &str) -> Result<(), GatewayError> {
        match self
            .ocr_input()
            .refusal(req, model, self.ocr_provider_name())
        {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}
