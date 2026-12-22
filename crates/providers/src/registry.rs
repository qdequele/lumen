//! Provider registry.
//!
//! Builds concrete provider instances from resolved specs and resolves
//! `(capability, model id)` to a provider plus the upstream model id to send.
//!
//! The inner table lives behind an [`ArcSwap`] so a future hot reload (M7) can
//! atomically swap the whole routing table without locking the request path.
//! API keys are resolved from the environment by the caller (the server) and
//! passed in already - the registry never reads env vars or holds config.

use arc_swap::ArcSwap;
use lumen_core::{
    Capability, ChatProvider, DecisionProvider, EmbeddingProvider, ImageProvider, OcrProvider,
    ReleaseDate, RerankProvider, TranscriptionProvider,
};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

use crate::anthropic::AnthropicProvider;
use crate::azure::AzureProvider;
use crate::azure_document_intelligence::AzureDocumentIntelligenceProvider;
use crate::bedrock::{self, BedrockProvider};
use crate::cloudflare::CloudflareRerankProvider;
use crate::cohere::CohereProvider;
use crate::decisions::family::FamilyDecisionProvider;
use crate::decisions::google::GoogleDecisionProvider;
use crate::decisions::openai::OpenAiDecisionProvider;
use crate::document_ai::{self, DocumentAiProvider};
use crate::elevenlabs::ElevenLabsProvider;
use crate::google::vertex::VertexProvider;
use crate::google::GoogleProvider;
use crate::images::{ImageDialect, OpenAiImageProvider};
use crate::jina::JinaProvider;
use crate::key_check::{HttpProber, KeyCheck, KeyProber};
use crate::kind::ProviderKind;
use crate::mistral::MistralProvider;
use crate::mixedbread::MixedbreadProvider;
use crate::nvidia::NvidiaProvider;
use crate::ocr_chat::{ChatOcrConfig, ChatOcrProvider, TokenCapField};
use crate::ollama::OllamaProvider;
use crate::openai::OpenAiProvider;
use crate::pinecone::PineconeProvider;
use crate::quiver::QuiverProvider;
use crate::tei::TeiProvider;
use crate::textract::{self, TextractProvider};
use crate::together::TogetherRerankProvider;
use crate::transcription::{OpenAiTranscriptionProvider, TranscriptionDialect};
use crate::voyage::VoyageProvider;

/// A model exposed by a provider, with its upstream id and capabilities.
#[derive(Debug, Clone)]
pub struct ModelSpec {
    /// Client-facing model id.
    pub id: String,
    /// Upstream model id to send.
    pub upstream_id: String,
    /// Declared capabilities.
    pub capabilities: Vec<Capability>,
    /// Declared input modalities (e.g. `["text","image"]`).
    pub modalities: Vec<String>,
    /// Operator-declared release date, surfaced on `GET /v1/models` so
    /// clients can sort by release. Metadata only: never used for routing.
    pub release_date: Option<ReleaseDate>,
    /// A chat-backed OCR model's `ocr_prompt` and `ocr_max_tokens` (ADR
    /// 027, D6 and D7); `None` for the defaults. Read only when the model
    /// serves `ocr` on a kind without a native OCR route.
    pub ocr_chat: Option<ChatOcrConfig>,
}

/// A provider instance to build. `api_key` is already resolved from the
/// environment (or, since M5, decrypted from the store) by the caller -
/// `None` for keyless providers.
#[derive(Clone)]
pub struct ProviderSpec {
    /// Unique provider name (used to attribute upstream errors).
    pub name: String,
    /// Which implementation backs it.
    pub kind: ProviderKind,
    /// Resolved API key value, or `None`.
    pub api_key: Option<String>,
    /// Base URL override.
    pub base_url: Option<String>,
    /// Azure OpenAI `api-version` (honored by the `azure` kind only; other
    /// kinds ignore it with a warning). Wins over an `?api-version=...` query
    /// string on `base_url` (kept for back-compat), which wins over the
    /// provider's built-in default (issue #65).
    pub api_version: Option<String>,
    /// `typesafe` kind only: the decisions endpoint path appended to
    /// `base_url` (default `/v1/systemone`), for TypeSafe-format vendors
    /// (Liquid, Inception, Upstage, Kev). ADR 017.
    pub decisions_path: Option<String>,
    /// `typesafe` kind only: forward unknown top-level request fields
    /// (default `true`; `false` for vendors that reject them).
    pub forward_unknown_fields: Option<bool>,
    /// Reject requests that set an unsupported-but-meaningful field (rather than
    /// silently dropping it). Honored by Ollama for `dimensions` (issue #25) and
    /// by the translated chat providers (Anthropic, Google/Vertex, Bedrock,
    /// Cohere) for OpenAI chat fields their upstream schema cannot express
    /// (issue #72). Defaults to `false` (lenient: drop with a `debug!` trace).
    pub strict: bool,
    /// Per-provider connection-establishment timeout, in ms. When set, this
    /// provider is given its OWN [`reqwest::Client`] (built at registry
    /// construction) with this connect timeout; the trade-off is that such a
    /// provider no longer shares the process-wide connection pool (ADR 005,
    /// 2026-07-15 amendment). `None` (the common case) keeps the provider on
    /// the shared, pooled client.
    pub connect_timeout_ms: Option<u64>,
    /// Models this provider serves.
    pub models: Vec<ModelSpec>,
}

// Manual Debug: the spec carries a RESOLVED key value, and a future
// `debug!(?spec)` must never be able to leak it (CLAUDE.md rule 5).
impl std::fmt::Debug for ProviderSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderSpec")
            .field("name", &self.name)
            .field("kind", &self.kind)
            .field("api_key", &self.api_key.as_ref().map(|_| "REDACTED"))
            .field("base_url", &self.base_url)
            .field("api_version", &self.api_version)
            .field("decisions_path", &self.decisions_path)
            .field("forward_unknown_fields", &self.forward_unknown_fields)
            .field("strict", &self.strict)
            .field("connect_timeout_ms", &self.connect_timeout_ms)
            .field("models", &self.models)
            .finish()
    }
}

/// Failure while building the registry.
#[derive(Debug, thiserror::Error)]
pub enum RegistryError {
    /// A provider that requires a base URL did not have one configured.
    #[error("provider '{name}' (kind '{kind}') requires a base_url")]
    MissingBaseUrl {
        /// The offending provider's name.
        name: String,
        /// Its kind, for the operator's benefit.
        kind: &'static str,
    },

    /// A Bedrock provider whose AWS region could not be determined. Signing
    /// with a guessed default region would only fail later with an opaque
    /// upstream 403, so this is surfaced at build time instead.
    #[error(
        "provider '{name}' (kind '{kind}') needs an AWS region: set base_url to a \
         regional endpoint of the service (bedrock-runtime.<region>, \
         textract.<region>), or export AWS_REGION / AWS_DEFAULT_REGION"
    )]
    MissingRegion {
        /// The offending provider's name.
        name: String,
        /// Its kind (`bedrock`, `textract`).
        kind: &'static str,
    },

    /// A model that its kind can never serve, as declared (a `textract`
    /// model whose `upstream_id` is not an operation it serves, a
    /// `document_ai` model whose `upstream_id` is not a processor name).
    /// Every request could only fail, so the build fails instead, like
    /// [`RegistryError::NoUpstreamEmbeddings`].
    #[error("model '{model}' on provider '{name}' (kind '{kind}'): {reason}")]
    UnusableModel {
        /// The offending provider's name.
        name: String,
        /// Its kind.
        kind: &'static str,
        /// The model.
        model: String,
        /// What is wrong, secret-free.
        reason: String,
    },

    /// Two providers declared the same model id. The registry is the last line
    /// of defence: the server config validates this at boot, but any other
    /// caller (e.g. M7 hot reload building specs directly) must not be able to
    /// silently shadow a route. Names both conflicting providers.
    #[error(
        "duplicate model id '{id}': declared by both provider '{first_provider}' \
         and provider '{second_provider}'"
    )]
    DuplicateModelId {
        /// The colliding model id.
        id: String,
        /// The provider that first declared it.
        first_provider: String,
        /// The provider that redeclared it.
        second_provider: String,
    },

    /// A model declared `embed` on a hosted kind whose upstream has no
    /// embeddings API (see [`ProviderKind::supports_embeddings`]), while the
    /// provider points at the vendor's default base URL. Such a request could
    /// only ever 404 upstream, so it is rejected at build time (config load
    /// or hot reload) instead of failing on the first request. A custom
    /// `base_url` (an operator-run proxy in front of the host) bypasses the
    /// check.
    #[error(
        "model '{model}' on provider '{name}' declares the 'embed' capability, \
         but kind '{kind}' has no upstream embeddings API; remove the \
         capability, or, to front this host with an embedding-capable \
         endpoint, set a base_url (or use kind = \"openai\")"
    )]
    NoUpstreamEmbeddings {
        /// The offending provider's name.
        name: String,
        /// Its kind, for the operator's benefit.
        kind: &'static str,
        /// The model that declared `embed`.
        model: String,
    },

    /// A provider's own configuration was rejected by its implementation (e.g.
    /// Vertex AI service-account credentials that were missing or unparseable).
    /// The message is secret-free.
    #[error("provider '{name}' configuration error: {message}")]
    ProviderConfig {
        /// The offending provider's name.
        name: String,
        /// A secret-free description of what was wrong.
        message: String,
    },
}

/// A resolved embedding route: the provider to call and the upstream model id.
#[derive(Clone)]
pub struct EmbeddingRoute {
    /// The provider serving the model.
    pub provider: Arc<dyn EmbeddingProvider>,
    /// The configured provider name (for attributing upstream errors).
    pub provider_name: String,
    /// The upstream model id to send (already alias-resolved).
    pub upstream_id: String,
}

impl std::fmt::Debug for EmbeddingRoute {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EmbeddingRoute")
            .field("provider_name", &self.provider_name)
            .field("upstream_id", &self.upstream_id)
            .field("provider", &"<dyn EmbeddingProvider>")
            .finish()
    }
}

/// A resolved rerank route: the provider to call and the upstream model id.
#[derive(Clone)]
pub struct RerankRoute {
    /// The provider serving the model.
    pub provider: Arc<dyn RerankProvider>,
    /// The configured provider name (for attributing upstream errors).
    pub provider_name: String,
    /// The upstream model id to send (already alias-resolved).
    pub upstream_id: String,
}

impl std::fmt::Debug for RerankRoute {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RerankRoute")
            .field("provider_name", &self.provider_name)
            .field("upstream_id", &self.upstream_id)
            .field("provider", &"<dyn RerankProvider>")
            .finish()
    }
}

/// A resolved decision route: the provider to call and the upstream model id
/// (ADR 017).
#[derive(Clone)]
pub struct DecisionRoute {
    /// The provider serving the model.
    pub provider: Arc<dyn DecisionProvider>,
    /// The configured provider name (for attributing upstream errors).
    pub provider_name: String,
    /// The upstream model id to send (already alias-resolved).
    pub upstream_id: String,
}

impl std::fmt::Debug for DecisionRoute {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DecisionRoute")
            .field("provider_name", &self.provider_name)
            .field("upstream_id", &self.upstream_id)
            .field("provider", &"<dyn DecisionProvider>")
            .finish()
    }
}

/// A resolved image generation route: the provider to call and the upstream
/// model id (ADR 024).
#[derive(Clone)]
pub struct ImageRoute {
    /// The provider serving the model.
    pub provider: Arc<dyn ImageProvider>,
    /// The configured provider name (for attributing upstream errors).
    pub provider_name: String,
    /// The upstream model id to send (already alias-resolved).
    pub upstream_id: String,
}

impl std::fmt::Debug for ImageRoute {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ImageRoute")
            .field("provider_name", &self.provider_name)
            .field("upstream_id", &self.upstream_id)
            .field("provider", &"<dyn ImageProvider>")
            .finish()
    }
}

/// A resolved speech-to-text route: the provider to call and the upstream
/// model id (ADR 026).
#[derive(Clone)]
pub struct TranscriptionRoute {
    /// The provider serving the model.
    pub provider: Arc<dyn TranscriptionProvider>,
    /// The configured provider name (for attributing upstream errors).
    pub provider_name: String,
    /// The upstream model id to send (already alias-resolved).
    pub upstream_id: String,
}

impl std::fmt::Debug for TranscriptionRoute {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TranscriptionRoute")
            .field("provider_name", &self.provider_name)
            .field("upstream_id", &self.upstream_id)
            .field("provider", &"<dyn TranscriptionProvider>")
            .finish()
    }
}

/// A resolved OCR route: the provider to call and the upstream model id
/// (ADR 027).
#[derive(Clone)]
pub struct OcrRoute {
    /// The provider serving the model.
    pub provider: Arc<dyn OcrProvider>,
    /// The configured provider name (for attributing upstream errors).
    pub provider_name: String,
    /// The upstream model id to send (already alias-resolved).
    pub upstream_id: String,
    /// For a model served through its kind's chat route (ADR 027, D6): its
    /// prompt and token cap, so a team or platform key's [`ProviderSet`]
    /// can serve it too ([`OcrRoute::provider_in`]). `None` for a native
    /// OCR route.
    pub chat_ocr: Option<Arc<ChatOcrConfig>>,
}

impl OcrRoute {
    /// The OCR provider for this route out of a provider set built for
    /// another key (BYOK, platform key pools): the set's native OCR
    /// provider, or, for a chat-backed model, an adapter over the set's
    /// chat provider with this model's prompt. `None` when the set cannot
    /// serve it.
    #[must_use]
    pub fn provider_in(&self, set: &ProviderSet) -> Option<Arc<dyn OcrProvider>> {
        match &self.chat_ocr {
            None => set.ocr.clone(),
            Some(config) => set.chat.clone().map(|chat| {
                Arc::new(ChatOcrProvider::new(
                    chat,
                    self.provider_name.clone(),
                    config.clone(),
                )) as Arc<dyn OcrProvider>
            }),
        }
    }
}

impl std::fmt::Debug for OcrRoute {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OcrRoute")
            .field("provider_name", &self.provider_name)
            .field("upstream_id", &self.upstream_id)
            .field("provider", &"<dyn OcrProvider>")
            .field("chat_ocr", &self.chat_ocr)
            .finish()
    }
}

/// A resolved chat route: the provider to call and the upstream model id.
#[derive(Clone)]
pub struct ChatRoute {
    /// The provider serving the model.
    pub provider: Arc<dyn ChatProvider>,
    /// The configured provider name (for attributing upstream errors).
    pub provider_name: String,
    /// The upstream model id to send (already alias-resolved).
    pub upstream_id: String,
}

impl std::fmt::Debug for ChatRoute {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChatRoute")
            .field("provider_name", &self.provider_name)
            .field("upstream_id", &self.upstream_id)
            .field("provider", &"<dyn ChatProvider>")
            .finish()
    }
}

/// A secret-free summary of one exposed model, for `GET /v1/models`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedModelSummary {
    /// Client-facing model id.
    pub id: String,
    /// The provider that owns it.
    pub owned_by: String,
    /// Capabilities it exposes.
    pub capabilities: Vec<Capability>,
    /// Declared input modalities.
    pub modalities: Vec<String>,
    /// Operator-declared release date, if any.
    pub release_date: Option<ReleaseDate>,
}

#[derive(Default)]
struct Inner {
    /// model id -> chat route.
    chat: HashMap<String, ChatRoute>,
    /// model id -> embedding route.
    embedding: HashMap<String, EmbeddingRoute>,
    /// model id -> rerank route.
    rerank: HashMap<String, RerankRoute>,
    /// model id -> decision route (ADR 017).
    decisions: HashMap<String, DecisionRoute>,
    /// model id -> image generation route (ADR 024).
    image: HashMap<String, ImageRoute>,
    /// model id -> speech-to-text route (ADR 026).
    transcription: HashMap<String, TranscriptionRoute>,
    /// model id -> OCR route (ADR 027).
    ocr: HashMap<String, OcrRoute>,
    /// model id -> declared capabilities (all of them, even not-yet-served
    /// ones like chat). Lets the router tell "unknown model" apart from
    /// "known model, wrong capability".
    model_capabilities: HashMap<String, Vec<Capability>>,
    /// model id -> declared modalities.
    model_modalities: HashMap<String, Vec<String>>,
    /// Every exposed model, in configuration order, for `GET /v1/models`.
    models: Vec<LoadedModelSummary>,
    /// provider name -> its key checker, built from the same spec (and so the
    /// same live credentials) as its routes.
    probers: HashMap<String, (ProviderKind, Arc<KeyProber>)>,
    /// provider name -> its spec and the HTTP client its instances use, so a
    /// team key can rebuild the same provider with only the key swapped
    /// ([`Registry::rekeyed`]).
    specs: HashMap<String, (ProviderSpec, reqwest::Client)>,
}

/// One provider's capability instances, built for a team (BYOK) key: the
/// same kind and base URL as the configured provider, only the API key
/// differs (see [`Registry::rekeyed`]). A field is `None` when the kind has
/// no implementation for that capability.
#[derive(Clone)]
pub struct ProviderSet {
    /// The chat provider, if the kind serves chat.
    pub chat: Option<Arc<dyn ChatProvider>>,
    /// The embedding provider, if the kind serves embeddings.
    pub embed: Option<Arc<dyn EmbeddingProvider>>,
    /// The rerank provider, if the kind serves rerank.
    pub rerank: Option<Arc<dyn RerankProvider>>,
    /// The decision provider, if the kind serves decisions (ADR 017).
    pub decide: Option<Arc<dyn DecisionProvider>>,
    /// The image provider, if the kind serves image generation (ADR 024).
    pub image: Option<Arc<dyn ImageProvider>>,
    /// The speech-to-text provider, if the kind serves it (ADR 026).
    pub transcribe: Option<Arc<dyn TranscriptionProvider>>,
    /// The OCR provider, if the kind serves it (ADR 027).
    pub ocr: Option<Arc<dyn OcrProvider>>,
}

impl std::fmt::Debug for ProviderSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderSet")
            .field("chat", &self.chat.is_some())
            .field("embed", &self.embed.is_some())
            .field("rerank", &self.rerank.is_some())
            .field("decide", &self.decide.is_some())
            .field("image", &self.image.is_some())
            .field("transcribe", &self.transcribe.is_some())
            .field("ocr", &self.ocr.is_some())
            .finish()
    }
}

/// Concrete provider instances built for one spec. A single provider type may
/// implement several capability traits; those are the same instance behind
/// distinct trait-object pointers.
struct BuiltProviders {
    chat: Option<Arc<dyn ChatProvider>>,
    embed: Option<Arc<dyn EmbeddingProvider>>,
    rerank: Option<Arc<dyn RerankProvider>>,
    decisions: Option<Arc<dyn DecisionProvider>>,
    image: Option<Arc<dyn ImageProvider>>,
    transcribe: Option<Arc<dyn TranscriptionProvider>>,
    ocr: Option<Arc<dyn OcrProvider>>,
}

/// The HTTP client every provider without its own connect timeout shares.
struct SharedHttp {
    client: reqwest::Client,
    /// The connect timeout `client` was built with, `None` when the caller
    /// built it.
    connect: Option<Duration>,
    /// Overall-timeout backstop, also given to any dedicated per-provider
    /// client (built when a spec overrides its connect timeout), so an
    /// overriding provider only changes its connect timeout, nothing else.
    overall_backstop: Duration,
}

/// The process-wide provider registry.
pub struct Registry {
    inner: ArcSwap<Inner>,
    /// The shared HTTP client, retained for hot-reload rebuilds (M7).
    http: ArcSwap<SharedHttp>,
    /// Bumped on every successful [`reload`](Self::reload), so a cache of
    /// [`rekeyed`](Self::rekeyed) instances can tell it is stale.
    generation: AtomicU64,
}

impl Registry {
    /// Build the registry from provider specs, sharing `client` across all
    /// provider instances that do not override their connect timeout. A spec
    /// with `connect_timeout_ms` set is given its own client (built here, once)
    /// with that connect timeout and `overall_backstop` as the overall cap - so
    /// pooling is preserved for every provider that does not override. Takes
    /// ownership of the spec set (a full description of the routing table).
    #[allow(clippy::needless_pass_by_value)]
    pub fn build(
        specs: Vec<ProviderSpec>,
        client: reqwest::Client,
        overall_backstop: Duration,
    ) -> Result<Self, RegistryError> {
        Self::build_shared(
            &specs,
            SharedHttp {
                client,
                connect: None,
                overall_backstop,
            },
        )
    }

    /// [`build`](Self::build), with the shared client built here from its two
    /// timeouts, so that [`reload_with_timeouts`](Self::reload_with_timeouts)
    /// knows when they change.
    ///
    /// # Errors
    /// The specs do not describe a routing table that can be built.
    pub fn build_with_timeouts(
        specs: &[ProviderSpec],
        connect: Duration,
        overall_backstop: Duration,
    ) -> Result<Self, RegistryError> {
        Self::build_shared(
            specs,
            SharedHttp {
                client: crate::http::build_client_with(connect, overall_backstop),
                connect: Some(connect),
                overall_backstop,
            },
        )
    }

    fn build_shared(specs: &[ProviderSpec], http: SharedHttp) -> Result<Self, RegistryError> {
        let inner = build_inner(specs, &http.client, http.overall_backstop)?;
        Ok(Self {
            inner: ArcSwap::from_pointee(inner),
            http: ArcSwap::from_pointee(http),
            generation: AtomicU64::new(0),
        })
    }

    /// Atomically replace the routing table (hot reload - M7). Dedicated
    /// per-provider clients are rebuilt from the new specs, so a changed (or
    /// newly added/removed) `connect_timeout_ms` override takes effect on reload.
    #[allow(clippy::needless_pass_by_value)]
    pub fn reload(&self, specs: Vec<ProviderSpec>) -> Result<(), RegistryError> {
        let http = self.http.load_full();
        self.swap(&specs, http)
    }

    /// [`reload`](Self::reload) under these timeouts. The shared client, and
    /// its warm connections, are kept unless one of them changed.
    ///
    /// # Errors
    /// The specs do not describe a routing table that can be built; the
    /// running table and client are kept.
    pub fn reload_with_timeouts(
        &self,
        specs: &[ProviderSpec],
        connect: Duration,
        overall_backstop: Duration,
    ) -> Result<(), RegistryError> {
        let mut http = self.http.load_full();
        if http.connect != Some(connect) || http.overall_backstop != overall_backstop {
            http = Arc::new(SharedHttp {
                client: crate::http::build_client_with(connect, overall_backstop),
                connect: Some(connect),
                overall_backstop,
            });
        }
        self.swap(specs, http)
    }

    fn swap(&self, specs: &[ProviderSpec], http: Arc<SharedHttp>) -> Result<(), RegistryError> {
        let inner = build_inner(specs, &http.client, http.overall_backstop)?;
        self.http.store(http);
        self.inner.store(Arc::new(inner));
        self.generation.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    /// The routing-table generation: 0 at build, +1 on every successful
    /// [`reload`](Self::reload). A [`rekeyed`](Self::rekeyed) instance built
    /// under an older generation may carry a stale kind or base URL.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    /// The kind of a configured provider, if any provider has that name.
    #[must_use]
    pub fn provider_kind(&self, provider_name: &str) -> Option<ProviderKind> {
        self.inner
            .load()
            .specs
            .get(provider_name)
            .map(|(spec, _)| spec.kind)
    }

    /// Whether the provider named `provider_name` was built with an API key
    /// of its own (its `api_key_env` variable or the stored
    /// `provider_keys` row). The admin API reports it; a provider with a
    /// platform key pool ignores it (ADR 019). `false` for an unknown name
    /// or a keyless provider.
    #[must_use]
    pub fn has_api_key(&self, provider_name: &str) -> bool {
        self.inner
            .load()
            .specs
            .get(provider_name)
            .is_some_and(|(spec, _)| {
                spec.api_key
                    .as_deref()
                    .is_some_and(|k| !k.trim().is_empty())
            })
    }

    /// Build the provider named `provider_name` again with `api_key` in place
    /// of its configured key: same kind, base URL, options and HTTP client.
    /// `None` when no provider has that name, when its kind does not take a
    /// team key ([`ProviderKind::byok_eligible`]), when `api_key` is blank (a
    /// stored key that could not be decrypted), or when the build fails.
    /// Not cached here: callers cache it against [`generation`](Self::generation).
    #[must_use]
    pub fn rekeyed(&self, provider_name: &str, api_key: &str) -> Option<Arc<ProviderSet>> {
        let inner = self.inner.load();
        let (spec, client) = inner.specs.get(provider_name)?;
        if !spec.kind.byok_eligible() || api_key.trim().is_empty() {
            return None;
        }
        let mut spec = spec.clone();
        spec.api_key = Some(api_key.to_owned());
        match build_providers(&spec, client) {
            Ok(built) => Some(Arc::new(ProviderSet {
                chat: built.chat,
                embed: built.embed,
                rerank: built.rerank,
                decide: built.decisions,
                image: built.image,
                transcribe: built.transcribe,
                ocr: built.ocr,
            })),
            Err(error) => {
                // Unreachable in practice (the same spec built at reload);
                // the error text is secret-free.
                tracing::warn!(provider = %provider_name, %error, "team key provider build failed");
                None
            }
        }
    }

    /// Resolve a model id to a chat route, if one serves it.
    #[must_use]
    pub fn chat_route(&self, model_id: &str) -> Option<ChatRoute> {
        self.inner.load().chat.get(model_id).cloned()
    }

    /// Resolve a model id to an embedding route, if one serves it.
    #[must_use]
    pub fn embedding_route(&self, model_id: &str) -> Option<EmbeddingRoute> {
        self.inner.load().embedding.get(model_id).cloned()
    }

    /// Resolve a model id to a rerank route, if one serves it.
    #[must_use]
    pub fn rerank_route(&self, model_id: &str) -> Option<RerankRoute> {
        self.inner.load().rerank.get(model_id).cloned()
    }

    /// Resolve a decision model to its route (ADR 017).
    #[must_use]
    pub fn decision_route(&self, model_id: &str) -> Option<DecisionRoute> {
        self.inner.load().decisions.get(model_id).cloned()
    }

    /// Resolve an image generation model to its route (ADR 024).
    #[must_use]
    pub fn image_route(&self, model_id: &str) -> Option<ImageRoute> {
        self.inner.load().image.get(model_id).cloned()
    }

    /// Resolve a speech-to-text model to its route (ADR 026).
    #[must_use]
    pub fn transcription_route(&self, model_id: &str) -> Option<TranscriptionRoute> {
        self.inner.load().transcription.get(model_id).cloned()
    }

    /// Resolve an OCR model to its route (ADR 027).
    #[must_use]
    pub fn ocr_route(&self, model_id: &str) -> Option<OcrRoute> {
        self.inner.load().ocr.get(model_id).cloned()
    }

    /// Whether any provider declares this model id (for any capability).
    #[must_use]
    pub fn knows_model(&self, model_id: &str) -> bool {
        self.inner.load().model_capabilities.contains_key(model_id)
    }

    /// The capabilities declared for a model id, if known.
    #[must_use]
    pub fn capabilities(&self, model_id: &str) -> Option<Vec<Capability>> {
        self.inner.load().model_capabilities.get(model_id).cloned()
    }

    /// The modalities declared for a model id, if known.
    #[must_use]
    pub fn modalities(&self, model_id: &str) -> Option<Vec<String>> {
        self.inner.load().model_modalities.get(model_id).cloned()
    }

    /// Every exposed model, in configuration order (for `GET /v1/models`).
    #[must_use]
    pub fn list_models(&self) -> Vec<LoadedModelSummary> {
        self.inner.load().models.clone()
    }

    /// One exposed model by client-facing id, if configured (for
    /// `GET /v1/models/{id}`). Reads the same snapshot as [`Self::list_models`],
    /// so a retrieve can never disagree with the list.
    #[must_use]
    pub fn model(&self, model_id: &str) -> Option<LoadedModelSummary> {
        self.inner
            .load()
            .models
            .iter()
            .find(|m| m.id == model_id)
            .cloned()
    }

    /// Check a configured provider's credentials without spending tokens (see
    /// [`crate::key_check`]), returning the provider's kind alongside the
    /// outcome. `None` when no provider has that name. Kind and credentials
    /// come from ONE routing-table snapshot, so a concurrent hot reload can
    /// never pair one generation's kind with another's outcome; a rotated key
    /// is what gets checked once its reload lands.
    pub async fn check_key(
        &self,
        provider: &str,
        cancel: &CancellationToken,
    ) -> Option<(ProviderKind, KeyCheck)> {
        // Clone the Arc out so the table snapshot is not held across the await.
        let (kind, prober) = self.inner.load().probers.get(provider).cloned()?;
        Some((kind, prober.check(cancel).await))
    }
}

// One flat per-capability route loop; grows with each capability.
#[allow(clippy::too_many_lines)]
fn build_inner(
    specs: &[ProviderSpec],
    client: &reqwest::Client,
    overall_backstop: Duration,
) -> Result<Inner, RegistryError> {
    let mut inner = Inner::default();
    // model id -> the provider that first declared it, so a collision names both.
    let mut owner: HashMap<&str, &str> = HashMap::new();

    for spec in specs {
        // A provider that overrides its connect timeout gets a dedicated client
        // (built once, here) with that timeout; every other provider stays on
        // the shared, pooled client. Owned locally so its lifetime spans the
        // `build_providers` call below.
        let dedicated = spec
            .connect_timeout_ms
            .map(|ms| crate::http::build_client_with(Duration::from_millis(ms), overall_backstop));
        let provider_client = dedicated.as_ref().unwrap_or(client);

        // One instance per provider, shared across all of its models via `Arc`.
        let built = build_providers(spec, provider_client)?;
        insert_prober(&mut inner, spec, provider_client)?;
        inner
            .specs
            .insert(spec.name.clone(), (spec.clone(), provider_client.clone()));

        for model in &spec.models {
            if let Some(first) = owner.insert(model.id.as_str(), spec.name.as_str()) {
                return Err(RegistryError::DuplicateModelId {
                    id: model.id.clone(),
                    first_provider: first.to_owned(),
                    second_provider: spec.name.clone(),
                });
            }

            inner
                .model_capabilities
                .entry(model.id.clone())
                .or_default()
                .extend(model.capabilities.iter().copied());

            inner
                .model_modalities
                .entry(model.id.clone())
                .or_default()
                .extend(model.modalities.iter().cloned());

            inner.models.push(LoadedModelSummary {
                id: model.id.clone(),
                owned_by: spec.name.clone(),
                capabilities: model.capabilities.clone(),
                modalities: model.modalities.clone(),
                release_date: model.release_date,
            });

            if model.capabilities.contains(&Capability::Chat) {
                if let Some(provider) = &built.chat {
                    inner.chat.insert(
                        model.id.clone(),
                        ChatRoute {
                            provider: provider.clone(),
                            provider_name: spec.name.clone(),
                            upstream_id: model.upstream_id.clone(),
                        },
                    );
                } else {
                    warn_unsupported(spec, &model.id, "chat");
                }
            }

            if model.capabilities.contains(&Capability::Embed) {
                // A hosted kind with no upstream embeddings API would accept
                // the model here (its OpenAI-compatible wiring builds an embed
                // provider) and then 404 on every request: reject at build
                // time instead (issue #74). Only when the provider points at
                // the vendor's own default base URL, though: a custom
                // `base_url` means the operator fronts the kind with their own
                // endpoint (a proxy or gateway), which may well serve
                // embeddings, so the override is the escape hatch.
                if spec.base_url.is_none() && !spec.kind.supports_embeddings() {
                    return Err(RegistryError::NoUpstreamEmbeddings {
                        name: spec.name.clone(),
                        kind: spec.kind.as_str(),
                        model: model.id.clone(),
                    });
                }
                if let Some(provider) = &built.embed {
                    inner.embedding.insert(
                        model.id.clone(),
                        EmbeddingRoute {
                            provider: provider.clone(),
                            provider_name: spec.name.clone(),
                            upstream_id: model.upstream_id.clone(),
                        },
                    );
                } else {
                    warn_unsupported(spec, &model.id, "embed");
                }
            }

            if model.capabilities.contains(&Capability::Rerank) {
                if let Some(provider) = &built.rerank {
                    inner.rerank.insert(
                        model.id.clone(),
                        RerankRoute {
                            provider: provider.clone(),
                            provider_name: spec.name.clone(),
                            upstream_id: model.upstream_id.clone(),
                        },
                    );
                } else {
                    warn_unsupported(spec, &model.id, "rerank");
                }
            }

            if model.capabilities.contains(&Capability::Decisions) {
                if let Some(provider) = &built.decisions {
                    inner.decisions.insert(
                        model.id.clone(),
                        DecisionRoute {
                            provider: provider.clone(),
                            provider_name: spec.name.clone(),
                            upstream_id: model.upstream_id.clone(),
                        },
                    );
                }
                if built.decisions.is_none() {
                    warn_unsupported(spec, &model.id, "decisions");
                }
            }

            if model.capabilities.contains(&Capability::ImageGeneration) {
                if let Some(provider) = &built.image {
                    inner.image.insert(
                        model.id.clone(),
                        ImageRoute {
                            provider: provider.clone(),
                            provider_name: spec.name.clone(),
                            upstream_id: model.upstream_id.clone(),
                        },
                    );
                } else {
                    warn_unsupported(spec, &model.id, "image_generation");
                }
            }

            if model.capabilities.contains(&Capability::SpeechToText) {
                if let Some(provider) = &built.transcribe {
                    inner.transcription.insert(
                        model.id.clone(),
                        TranscriptionRoute {
                            provider: provider.clone(),
                            provider_name: spec.name.clone(),
                            upstream_id: model.upstream_id.clone(),
                        },
                    );
                } else {
                    warn_unsupported(spec, &model.id, "speech_to_text");
                }
            }

            if model.capabilities.contains(&Capability::Ocr) {
                if let Some(reason) = ocr_model_problem(spec.kind, &model.upstream_id) {
                    return Err(RegistryError::UnusableModel {
                        name: spec.name.clone(),
                        kind: spec.kind.as_str(),
                        model: model.id.clone(),
                        reason,
                    });
                }
                // A native OCR route (Mistral, the document services) wins;
                // any other kind with a chat route serves OCR through it
                // (ADR 027, D6).
                if let Some(provider) = &built.ocr {
                    inner.ocr.insert(
                        model.id.clone(),
                        OcrRoute {
                            provider: provider.clone(),
                            provider_name: spec.name.clone(),
                            upstream_id: model.upstream_id.clone(),
                            chat_ocr: None,
                        },
                    );
                } else if let Some(chat) = &built.chat {
                    let mut config = model.ocr_chat.clone().unwrap_or_default();
                    // The cap goes in the field the kind takes (D7).
                    config.token_field = TokenCapField::for_kind(spec.kind);
                    let config = Arc::new(config);
                    inner.ocr.insert(
                        model.id.clone(),
                        OcrRoute {
                            provider: Arc::new(ChatOcrProvider::new(
                                chat.clone(),
                                spec.name.clone(),
                                config.clone(),
                            )),
                            provider_name: spec.name.clone(),
                            upstream_id: model.upstream_id.clone(),
                            chat_ocr: Some(config),
                        },
                    );
                } else {
                    warn_unsupported(spec, &model.id, "ocr");
                }
            }
        }
    }

    Ok(inner)
}

/// Whether an `openai`-kind provider talks to OpenAI itself, the only
/// upstream with the `developer` role: no `base_url` (the built-in default)
/// or one whose host is `api.openai.com`. A `kind = "openai"` provider
/// pointed elsewhere (LiteLLM, llama.cpp, LM Studio, a proxy) gets
/// `developer` rewritten to `system`, like every compatible kind (ADR 016).
fn has_native_developer_role(kind: ProviderKind, base_url: Option<&str>) -> bool {
    kind == ProviderKind::Openai
        && base_url.is_none_or(|url| {
            reqwest::Url::parse(url).is_ok_and(|u| u.host_str() == Some("api.openai.com"))
        })
}

/// Whether an `ollama` base_url mistakenly carries the OpenAI-compatible
/// `/v1` suffix. The documented shape for this kind is the server ROOT
/// (`http://localhost:11434`): the registry appends `/v1` itself for chat,
/// embeddings hang off `/api/embed`, and the health probe off `/api/version`,
/// so a configured `/v1` breaks all three.
fn ollama_base_url_has_v1_suffix(base_url: &str) -> bool {
    base_url.trim_end_matches('/').ends_with("/v1")
}

/// The OpenAI-format image provider for `spec`'s kind under `base_url`, or
/// `None` when the kind's upstream has no Images endpoint (ADR 024).
fn openai_format_images(
    spec: &ProviderSpec,
    client: &reqwest::Client,
    base_url: &str,
) -> Option<Arc<dyn ImageProvider>> {
    let dialect = ImageDialect::for_kind(spec.kind)?;
    Some(Arc::new(OpenAiImageProvider::new(
        client.clone(),
        spec.name.clone(),
        base_url,
        spec.api_key.clone(),
        dialect,
    )))
}

/// The OpenAI-format speech-to-text provider for `spec`'s kind under
/// `base_url`, or `None` when the kind's upstream has no transcription
/// endpoint (ADR 026).
fn openai_format_transcription(
    spec: &ProviderSpec,
    client: &reqwest::Client,
    base_url: &str,
) -> Option<Arc<dyn TranscriptionProvider>> {
    let dialect = TranscriptionDialect::for_kind(spec.kind)?;
    Some(Arc::new(OpenAiTranscriptionProvider::new(
        client.clone(),
        spec.name.clone(),
        base_url,
        spec.api_key.clone(),
        dialect,
    )))
}

/// Warn that a model declares a capability its provider kind cannot serve yet.
fn warn_unsupported(spec: &ProviderSpec, model_id: &str, capability: &str) {
    tracing::warn!(
        provider = %spec.name,
        kind = %spec.kind.as_str(),
        model = %model_id,
        capability,
        "model declares a capability this provider kind has no implementation \
         for yet; it will not resolve for that capability"
    );
}

/// Build the key checker for one spec and register it under the provider's
/// name: Vertex AI, Document AI, Bedrock and Textract sign with their
/// provider's own machinery, every other kind is one plain request.
fn insert_prober(
    inner: &mut Inner,
    spec: &ProviderSpec,
    client: &reqwest::Client,
) -> Result<(), RegistryError> {
    let prober = match spec.kind {
        ProviderKind::VertexAi => KeyProber::Vertex(vertex_from_spec(spec, client)?),
        ProviderKind::Bedrock => KeyProber::Bedrock(bedrock_from_spec(spec, client)?),
        ProviderKind::Textract => KeyProber::Textract(textract_from_spec(spec, client)?),
        ProviderKind::DocumentAi => KeyProber::DocumentAi(document_ai_from_spec(spec, client)?),
        kind => KeyProber::Http(HttpProber {
            client: client.clone(),
            kind,
            base_url: spec.base_url.clone(),
            api_key: spec.api_key.clone(),
            api_version: spec.api_version.clone(),
        }),
    };
    inner
        .probers
        .insert(spec.name.clone(), (spec.kind, Arc::new(prober)));
    Ok(())
}

/// Vertex AI carries its config in the existing spec fields: `base_url`
/// holds the GCP region, `api_key` holds the inline service-account JSON
/// (the provider secret). The project id comes from the credentials.
fn vertex_from_spec(
    spec: &ProviderSpec,
    client: &reqwest::Client,
) -> Result<VertexProvider, RegistryError> {
    let location = spec.base_url.clone().ok_or(RegistryError::MissingBaseUrl {
        name: spec.name.clone(),
        kind: spec.kind.as_str(),
    })?;
    VertexProvider::new(
        client.clone(),
        spec.name.clone(),
        spec.api_key.as_deref(),
        None,
        Some(location),
        None,
    )
    .map_err(|e| RegistryError::ProviderConfig {
        name: spec.name.clone(),
        message: e.to_string(),
    })
    .map(|p| p.with_strict(spec.strict))
}

/// The signing region comes from the endpoint host (standard or VPC shapes)
/// or from AWS_REGION / AWS_DEFAULT_REGION; a region that cannot be
/// determined is a BUILD error - silently signing for a default region would
/// just 403 at request time. Credentials are re-read from the AWS environment
/// variables on every request (with the optional api_key override for the
/// secret), so a missing key here is not a build error: the provider reports
/// it at request time, and rotated values are picked up without a reload.
fn bedrock_from_spec(
    spec: &ProviderSpec,
    client: &reqwest::Client,
) -> Result<BedrockProvider, RegistryError> {
    let region = bedrock::resolve_region(spec.base_url.as_deref()).ok_or_else(|| {
        RegistryError::MissingRegion {
            name: spec.name.clone(),
            kind: spec.kind.as_str(),
        }
    })?;
    Ok(BedrockProvider::new_with_env_credentials(
        client.clone(),
        spec.name.clone(),
        region,
        spec.base_url.clone(),
        spec.api_key.clone(),
    )
    .with_strict(spec.strict))
}

/// Textract signs like Bedrock (see [`bedrock_from_spec`]): the region from
/// a `textract.<region>` endpoint host or the AWS environment, a missing one
/// a build error; credentials re-read from the environment per request.
fn textract_from_spec(
    spec: &ProviderSpec,
    client: &reqwest::Client,
) -> Result<TextractProvider, RegistryError> {
    let region = textract::resolve_region(spec.base_url.as_deref()).ok_or_else(|| {
        RegistryError::MissingRegion {
            name: spec.name.clone(),
            kind: spec.kind.as_str(),
        }
    })?;
    Ok(TextractProvider::new_with_env_credentials(
        client.clone(),
        spec.name.clone(),
        region,
        spec.base_url.clone(),
        spec.api_key.clone(),
    ))
}

/// Document AI takes the `vertex_ai` service account in `api_key` (inline
/// JSON; garbage is a build error, an absent one fails per request) and an
/// optional host override in `base_url`.
fn document_ai_from_spec(
    spec: &ProviderSpec,
    client: &reqwest::Client,
) -> Result<DocumentAiProvider, RegistryError> {
    DocumentAiProvider::new(
        client.clone(),
        spec.name.clone(),
        spec.api_key.as_deref(),
        spec.base_url.clone(),
    )
    .map_err(|e| RegistryError::ProviderConfig {
        name: spec.name.clone(),
        message: e.to_string(),
    })
}

/// Why `kind` can never serve an OCR model with this `upstream_id`, if it
/// cannot (ADR 027, D8).
fn ocr_model_problem(kind: ProviderKind, upstream_id: &str) -> Option<String> {
    match kind {
        ProviderKind::Textract => textract::model_problem(upstream_id),
        ProviderKind::DocumentAi => document_ai::model_problem(upstream_id),
        _ => None,
    }
}

/// Build the capability-provider instances for one spec.
// A flat per-kind dispatch table; length scales with the number of providers,
// not complexity. Splitting it would only scatter the mapping.
#[allow(clippy::too_many_lines)]
fn build_providers(
    spec: &ProviderSpec,
    client: &reqwest::Client,
) -> Result<BuiltProviders, RegistryError> {
    let require_base_url = || {
        spec.base_url.clone().ok_or(RegistryError::MissingBaseUrl {
            name: spec.name.clone(),
            kind: spec.kind.as_str(),
        })
    };

    // `api_version` is an Azure-only knob (`azure` and
    // `azure_document_intelligence`). The server config rejects it on other
    // kinds at boot; this warning covers callers that build specs directly
    // (mirrors `warn_unsupported` for capabilities).
    if spec.api_version.is_some() && !spec.kind.takes_api_version() {
        tracing::warn!(
            provider = %spec.name,
            kind = %spec.kind.as_str(),
            "api_version is only honored by kinds 'azure' and \
             'azure_document_intelligence'; ignoring it"
        );
    }

    match spec.kind {
        // OpenAI + every OpenAI-compatible host (Groq, Fireworks, DeepSeek,
        // OpenRouter, Perplexity, xAI, DeepInfra, Hugging Face router,
        // self-hosted vLLM/llama.cpp/LM Studio) share the OpenAI provider;
        // only the base URL differs. The base is the explicit override, else
        // the kind's built-in default. Kinds with no built-in default (vLLM)
        // must not silently fall through to api.openai.com, so a missing URL
        // is a build error. Cloudflare Workers AI and Together each have
        // their own arm below: they share this chat/embed wiring but also
        // build a native rerank provider from the same `base_url`.
        ProviderKind::Openai
        | ProviderKind::Groq
        | ProviderKind::Fireworks
        | ProviderKind::Deepseek
        | ProviderKind::Openrouter
        | ProviderKind::Perplexity
        | ProviderKind::Xai
        | ProviderKind::Deepinfra
        | ProviderKind::Huggingface
        | ProviderKind::Vllm => {
            let base_url = spec
                .base_url
                .clone()
                .or_else(|| spec.kind.default_base_url().map(str::to_owned));
            if base_url.is_none() && spec.kind != ProviderKind::Openai {
                return Err(RegistryError::MissingBaseUrl {
                    name: spec.name.clone(),
                    kind: spec.kind.as_str(),
                });
            }
            // Only OpenAI itself has the `developer` role; the compatible
            // hosts (and `openai` pointed elsewhere) get it as `system`.
            let chat: Arc<dyn ChatProvider> = Arc::new(
                OpenAiProvider::new(
                    client.clone(),
                    spec.name.clone(),
                    base_url.clone(),
                    spec.api_key.clone(),
                )
                .with_native_developer_role(has_native_developer_role(
                    spec.kind,
                    spec.base_url.as_deref(),
                )),
            );
            // Decisions (ADR 017): OpenAI Responses-style for `openai`, the
            // family codec for `perplexity`; every other kind has none.
            let decisions: Option<Arc<dyn DecisionProvider>> = match spec.kind {
                ProviderKind::Openai => Some(Arc::new(OpenAiDecisionProvider::new(
                    client.clone(),
                    spec.name.clone(),
                    base_url.clone(),
                    spec.api_key.clone(),
                ))),
                ProviderKind::Perplexity => base_url.clone().map(|base| {
                    Arc::new(FamilyDecisionProvider::perplexity(
                        client.clone(),
                        spec.name.clone(),
                        base,
                        spec.api_key.clone(),
                    )) as Arc<dyn DecisionProvider>
                }),
                _ => None,
            };
            let image = openai_format_images(
                spec,
                client,
                base_url
                    .as_deref()
                    .unwrap_or(crate::openai::DEFAULT_BASE_URL),
            );
            let transcribe = openai_format_transcription(
                spec,
                client,
                base_url
                    .as_deref()
                    .unwrap_or(crate::openai::DEFAULT_BASE_URL),
            );
            // Same instance shape behind the embedding trait object.
            let embed: Arc<dyn EmbeddingProvider> = Arc::new(OpenAiProvider::new(
                client.clone(),
                spec.name.clone(),
                base_url,
                spec.api_key.clone(),
            ));
            Ok(BuiltProviders {
                chat: Some(chat),
                embed: Some(embed),
                rerank: None,
                decisions,
                image,
                transcribe,
                ocr: None,
            })
        }
        // Cloudflare Workers AI: chat + embed via the same OpenAI-compatible
        // wiring as above (its `base_url` carries the account id, so it is
        // always required - never falls through to a built-in default), plus
        // rerank via the native `/ai/run/{model}` endpoint (bge-reranker-*),
        // which is not OpenAI-shaped (see `crate::cloudflare`).
        ProviderKind::Cloudflare => {
            let base_url = require_base_url()?;
            let chat: Arc<dyn ChatProvider> = Arc::new(OpenAiProvider::new(
                client.clone(),
                spec.name.clone(),
                Some(base_url.clone()),
                spec.api_key.clone(),
            ));
            let embed: Arc<dyn EmbeddingProvider> = Arc::new(OpenAiProvider::new(
                client.clone(),
                spec.name.clone(),
                Some(base_url.clone()),
                spec.api_key.clone(),
            ));
            let decisions: Arc<dyn DecisionProvider> =
                Arc::new(FamilyDecisionProvider::cloudflare(
                    client.clone(),
                    spec.name.clone(),
                    base_url.clone(),
                    spec.api_key.clone(),
                ));
            let rerank: Arc<dyn RerankProvider> = Arc::new(CloudflareRerankProvider::new(
                client.clone(),
                spec.name.clone(),
                base_url,
                spec.api_key.clone(),
            ));
            Ok(BuiltProviders {
                chat: Some(chat),
                embed: Some(embed),
                rerank: Some(rerank),
                decisions: Some(decisions),
                image: None,
                transcribe: None,
                ocr: None,
            })
        }
        // Together AI: chat + embed via the same OpenAI-compatible wiring as
        // above (built-in default base URL, overridable), plus native rerank
        // (LlamaRank) via Together's own `/rerank` endpoint, which is
        // Cohere-shaped (see `crate::together`). Mirrors the Cloudflare arm.
        ProviderKind::Together => {
            let base_url = spec
                .base_url
                .clone()
                .or_else(|| spec.kind.default_base_url().map(str::to_owned));
            let chat: Arc<dyn ChatProvider> = Arc::new(OpenAiProvider::new(
                client.clone(),
                spec.name.clone(),
                base_url.clone(),
                spec.api_key.clone(),
            ));
            let embed: Arc<dyn EmbeddingProvider> = Arc::new(OpenAiProvider::new(
                client.clone(),
                spec.name.clone(),
                base_url.clone(),
                spec.api_key.clone(),
            ));
            let image = base_url
                .as_deref()
                .and_then(|base| openai_format_images(spec, client, base));
            let transcribe = base_url
                .as_deref()
                .and_then(|base| openai_format_transcription(spec, client, base));
            let rerank: Arc<dyn RerankProvider> = Arc::new(TogetherRerankProvider::new(
                client.clone(),
                spec.name.clone(),
                base_url,
                spec.api_key.clone(),
            ));
            Ok(BuiltProviders {
                chat: Some(chat),
                embed: Some(embed),
                rerank: Some(rerank),
                decisions: None,
                image,
                transcribe,
                ocr: None,
            })
        }
        ProviderKind::Quiver => {
            let image: Arc<dyn ImageProvider> = Arc::new(QuiverProvider::new(
                client.clone(),
                spec.name.clone(),
                spec.base_url.clone(),
                spec.api_key.clone(),
            ));
            Ok(BuiltProviders {
                chat: None,
                embed: None,
                rerank: None,
                decisions: None,
                image: Some(image),
                transcribe: None,
                ocr: None,
            })
        }
        ProviderKind::Elevenlabs => {
            let transcribe: Arc<dyn TranscriptionProvider> = Arc::new(ElevenLabsProvider::new(
                client.clone(),
                spec.name.clone(),
                spec.base_url.clone(),
                spec.api_key.clone(),
            ));
            Ok(BuiltProviders {
                chat: None,
                embed: None,
                rerank: None,
                decisions: None,
                image: None,
                transcribe: Some(transcribe),
                ocr: None,
            })
        }
        // Azure AI Document Intelligence: OCR only (ADR 027, D8). The
        // resource endpoint is operator-specific, so `base_url` is required.
        ProviderKind::AzureDocumentIntelligence => {
            let base_url = require_base_url()?;
            let ocr: Arc<dyn OcrProvider> = Arc::new(AzureDocumentIntelligenceProvider::new(
                client.clone(),
                spec.name.clone(),
                &base_url,
                spec.api_version.clone(),
                spec.api_key.clone(),
            ));
            Ok(BuiltProviders {
                chat: None,
                embed: None,
                rerank: None,
                decisions: None,
                image: None,
                transcribe: None,
                ocr: Some(ocr),
            })
        }
        // Google Document AI: OCR only (ADR 027, D8), Vertex's auth.
        ProviderKind::DocumentAi => {
            let ocr: Arc<dyn OcrProvider> = Arc::new(document_ai_from_spec(spec, client)?);
            Ok(BuiltProviders {
                chat: None,
                embed: None,
                rerank: None,
                decisions: None,
                image: None,
                transcribe: None,
                ocr: Some(ocr),
            })
        }
        // AWS Textract: OCR only (ADR 027, D8), signed like Bedrock.
        ProviderKind::Textract => {
            let ocr: Arc<dyn OcrProvider> = Arc::new(textract_from_spec(spec, client)?);
            Ok(BuiltProviders {
                chat: None,
                embed: None,
                rerank: None,
                decisions: None,
                image: None,
                transcribe: None,
                ocr: Some(ocr),
            })
        }
        ProviderKind::Mixedbread => {
            let rerank: Arc<dyn RerankProvider> = Arc::new(MixedbreadProvider::new(
                client.clone(),
                spec.name.clone(),
                spec.base_url.clone(),
                spec.api_key.clone(),
            ));
            Ok(BuiltProviders {
                chat: None,
                embed: None,
                rerank: Some(rerank),
                decisions: None,
                image: None,
                transcribe: None,
                ocr: None,
            })
        }
        ProviderKind::Pinecone => {
            let rerank: Arc<dyn RerankProvider> = Arc::new(PineconeProvider::new(
                client.clone(),
                spec.name.clone(),
                spec.base_url.clone(),
                spec.api_key.clone(),
            ));
            Ok(BuiltProviders {
                chat: None,
                embed: None,
                rerank: Some(rerank),
                decisions: None,
                image: None,
                transcribe: None,
                ocr: None,
            })
        }
        // NVIDIA NIM: rerank via `/v1/ranking`. `base_url` is required (the NIM
        // root); the key is optional (self-hosted NIMs are keyless).
        ProviderKind::Nvidia => {
            let base_url = require_base_url()?;
            let rerank: Arc<dyn RerankProvider> = Arc::new(NvidiaProvider::new(
                client.clone(),
                spec.name.clone(),
                base_url,
                spec.api_key.clone(),
            ));
            Ok(BuiltProviders {
                chat: None,
                embed: None,
                rerank: Some(rerank),
                decisions: None,
                image: None,
                transcribe: None,
                ocr: None,
            })
        }
        // TypeSafe: typed decisions only (ADR 013, 016). `base_url`
        // defaults to the public API and is overridable.
        ProviderKind::Typesafe => {
            let decisions: Arc<dyn DecisionProvider> = Arc::new(FamilyDecisionProvider::typesafe(
                client.clone(),
                spec.name.clone(),
                spec.base_url.clone(),
                spec.decisions_path.clone(),
                spec.forward_unknown_fields.unwrap_or(true),
                spec.api_key.clone(),
            ));
            Ok(BuiltProviders {
                chat: None,
                embed: None,
                rerank: None,
                decisions: Some(decisions),
                image: None,
                transcribe: None,
                ocr: None,
            })
        }
        ProviderKind::Mistral => {
            let provider = Arc::new(MistralProvider::new(
                client.clone(),
                spec.name.clone(),
                spec.base_url.clone(),
                spec.api_key.clone(),
            ));
            let chat: Arc<dyn ChatProvider> = provider.clone();
            let embed: Arc<dyn EmbeddingProvider> = provider.clone();
            // Mistral OCR, served natively (ADR 027, D5).
            let ocr: Arc<dyn OcrProvider> = provider;
            // Voxtral speech to text (ADR 026): Mistral's own variant of the
            // OpenAI transcription endpoint.
            let transcribe = openai_format_transcription(
                spec,
                client,
                spec.base_url
                    .as_deref()
                    .unwrap_or(crate::mistral::DEFAULT_BASE_URL),
            );
            Ok(BuiltProviders {
                chat: Some(chat),
                embed: Some(embed),
                rerank: None,
                decisions: None,
                image: None,
                transcribe,
                ocr: Some(ocr),
            })
        }
        ProviderKind::Anthropic => {
            let chat: Arc<dyn ChatProvider> = Arc::new(
                AnthropicProvider::new(
                    client.clone(),
                    spec.name.clone(),
                    spec.base_url.clone(),
                    spec.api_key.clone(),
                )
                .with_strict(spec.strict),
            );
            Ok(BuiltProviders {
                chat: Some(chat),
                embed: None,
                rerank: None,
                decisions: None,
                image: None,
                transcribe: None,
                ocr: None,
            })
        }
        // Ollama: native embeddings via `{root}/api/embed`, chat via its
        // OpenAI-compatible surface, which lives under `/v1` on the SAME
        // server root the embed path uses. The documented `base_url` shape
        // for this kind is the server root (no `/v1` - the health probe also
        // appends `/api/version` to it), so the chat provider gets
        // `{root}/v1` appended here and reuses the shared OpenAI
        // implementation - streaming (zero-copy passthrough, ADR 004),
        // cancellation, and ADR 003 token accounting come along with it
        // (issue #63).
        ProviderKind::Ollama => {
            let base_url = require_base_url()?;
            // A base_url that already carries the /v1 suffix is misconfigured
            // for this kind: chat would hit /v1/v1/chat/completions, embed
            // /v1/api/embed, and the health probe /v1/api/version. Warn
            // rather than auto-trim - trimming only here would silently fix
            // chat while leaving embed and the probe broken, hiding the real
            // problem from the operator.
            if ollama_base_url_has_v1_suffix(&base_url) {
                tracing::warn!(
                    provider = %spec.name,
                    base_url = %base_url,
                    "ollama base_url ends in /v1; the documented shape is the \
                     server root (e.g. http://localhost:11434) - with this \
                     value chat, embeddings, and the health probe will all \
                     target wrong paths"
                );
            }
            let chat_base_url = format!("{}/v1", base_url.trim_end_matches('/'));
            let chat: Arc<dyn ChatProvider> = Arc::new(OpenAiProvider::new(
                client.clone(),
                spec.name.clone(),
                Some(chat_base_url),
                spec.api_key.clone(), // keyless in practice; forwarded if set
            ));
            let decisions: Arc<dyn DecisionProvider> = Arc::new(FamilyDecisionProvider::ollama(
                client.clone(),
                spec.name.clone(),
                base_url.clone(),
                spec.api_key.clone(),
            ));
            let embed: Arc<dyn EmbeddingProvider> = Arc::new(
                OllamaProvider::new(client.clone(), spec.name.clone(), base_url, spec.strict)
                    // Keyless in practice; forwarded if set, like chat above.
                    .with_api_key(spec.api_key.clone()),
            );
            Ok(BuiltProviders {
                chat: Some(chat),
                embed: Some(embed),
                rerank: None,
                decisions: Some(decisions),
                image: None,
                transcribe: None,
                ocr: None,
            })
        }
        ProviderKind::Cohere => {
            let provider = Arc::new(
                CohereProvider::new(
                    client.clone(),
                    spec.name.clone(),
                    spec.base_url.clone(),
                    spec.api_key.clone(),
                )
                .with_strict(spec.strict),
            );
            let chat: Arc<dyn ChatProvider> = provider.clone();
            let embed: Arc<dyn EmbeddingProvider> = provider.clone();
            let rerank: Arc<dyn RerankProvider> = provider;
            Ok(BuiltProviders {
                chat: Some(chat),
                embed: Some(embed),
                rerank: Some(rerank),
                decisions: None,
                image: None,
                transcribe: None,
                ocr: None,
            })
        }
        ProviderKind::Jina => {
            let provider = Arc::new(JinaProvider::new(
                client.clone(),
                spec.name.clone(),
                spec.base_url.clone(),
                spec.api_key.clone(),
            ));
            let embed: Arc<dyn EmbeddingProvider> = provider.clone();
            let rerank: Arc<dyn RerankProvider> = provider;
            Ok(BuiltProviders {
                chat: None,
                embed: Some(embed),
                rerank: Some(rerank),
                decisions: None,
                image: None,
                transcribe: None,
                ocr: None,
            })
        }
        ProviderKind::Tei => {
            let base_url = require_base_url()?;
            let provider = Arc::new(TeiProvider::new(
                client.clone(),
                spec.name.clone(),
                base_url,
                spec.api_key.clone(),
            ));
            let embed: Arc<dyn EmbeddingProvider> = provider.clone();
            let rerank: Arc<dyn RerankProvider> = provider;
            Ok(BuiltProviders {
                chat: None,
                embed: Some(embed),
                rerank: Some(rerank),
                decisions: None,
                image: None,
                transcribe: None,
                ocr: None,
            })
        }
        ProviderKind::Voyage => {
            let provider = Arc::new(VoyageProvider::new(
                client.clone(),
                spec.name.clone(),
                spec.base_url.clone(),
                spec.api_key.clone(),
            ));
            let embed: Arc<dyn EmbeddingProvider> = provider.clone();
            let rerank: Arc<dyn RerankProvider> = provider;
            Ok(BuiltProviders {
                chat: None,
                embed: Some(embed),
                rerank: Some(rerank),
                decisions: None,
                image: None,
                transcribe: None,
                ocr: None,
            })
        }
        // Gemini Developer API: chat via `generateContent`, embeddings via
        // `batchEmbedContents` (issue #62) - one instance behind both traits.
        ProviderKind::Google => {
            let provider = Arc::new(
                GoogleProvider::new(
                    client.clone(),
                    spec.name.clone(),
                    spec.base_url.clone(),
                    spec.api_key.clone(),
                )
                .with_strict(spec.strict),
            );
            let chat: Arc<dyn ChatProvider> = provider.clone();
            // Gemini image models ("Nano Banana"): the native Interactions
            // API, same instance and key (ADR 024, 2026-12-02 amendment).
            let image: Arc<dyn ImageProvider> = provider.clone();
            let embed: Arc<dyn EmbeddingProvider> = provider;
            // Gemini decision models (`gemini-decision-*`, ADR 028), same key.
            let decisions: Arc<dyn DecisionProvider> = Arc::new(GoogleDecisionProvider::new(
                client.clone(),
                spec.name.clone(),
                spec.base_url.clone(),
                spec.api_key.clone(),
            ));
            Ok(BuiltProviders {
                chat: Some(chat),
                embed: Some(embed),
                rerank: None,
                decisions: Some(decisions),
                image: Some(image),
                transcribe: None,
                ocr: None,
            })
        }
        ProviderKind::Azure => {
            // Every Azure resource endpoint is operator-specific - there is no
            // shared public default (unlike `openai`).
            let base_url = require_base_url()?;
            let provider = Arc::new(AzureProvider::new(
                client.clone(),
                spec.name.clone(),
                &base_url,
                spec.api_version.clone(),
                spec.api_key.clone(),
            ));
            let chat: Arc<dyn ChatProvider> = provider.clone();
            let embed: Arc<dyn EmbeddingProvider> = provider;
            Ok(BuiltProviders {
                chat: Some(chat),
                embed: Some(embed),
                rerank: None,
                decisions: None,
                image: None,
                transcribe: None,
                ocr: None,
            })
        }
        ProviderKind::VertexAi => {
            let provider = vertex_from_spec(spec, client)?;
            // Chat via `generateContent`, embeddings via `:predict` (issue
            // #62) - the same authenticated instance behind both traits.
            let provider = Arc::new(provider);
            let chat: Arc<dyn ChatProvider> = provider.clone();
            let embed: Arc<dyn EmbeddingProvider> = provider;
            Ok(BuiltProviders {
                chat: Some(chat),
                embed: Some(embed),
                rerank: None,
                decisions: None,
                image: None,
                transcribe: None,
                ocr: None,
            })
        }
        ProviderKind::Bedrock => {
            // One signed instance serves both traits: chat via Converse and
            // embeddings via per-model InvokeModel (Titan / Cohere on Bedrock,
            // issue #95). SigV4 signing and region resolution are shared.
            let provider = Arc::new(bedrock_from_spec(spec, client)?);
            let chat: Arc<dyn ChatProvider> = provider.clone();
            let embed: Arc<dyn EmbeddingProvider> = provider;
            Ok(BuiltProviders {
                chat: Some(chat),
                embed: Some(embed),
                rerank: None,
                decisions: None,
                image: None,
                transcribe: None,
                ocr: None,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_openai_itself_has_the_native_developer_role() {
        assert!(has_native_developer_role(ProviderKind::Openai, None));
        assert!(has_native_developer_role(
            ProviderKind::Openai,
            Some("https://api.openai.com/v1")
        ));
        for url in [
            "http://localhost:4000/v1",
            "https://litellm.internal/v1",
            "https://api.openai.com.evil.example/v1",
            "not a url",
        ] {
            assert!(
                !has_native_developer_role(ProviderKind::Openai, Some(url)),
                "{url}"
            );
        }
        for kind in [
            ProviderKind::Vllm,
            ProviderKind::Groq,
            ProviderKind::Openrouter,
        ] {
            assert!(!has_native_developer_role(kind, None), "{kind:?}");
        }
    }

    #[test]
    fn provider_spec_debug_never_shows_the_key() {
        let s = spec(ProviderKind::Openai, "openai", None, Vec::new());
        let dbg = format!("{s:?}");
        assert!(!dbg.contains("sk-test-xxx"), "leaked: {dbg}");
        assert!(dbg.contains("REDACTED"));
    }

    #[test]
    fn decisions_are_served_by_the_five_kinds_only() {
        for (kind, base) in [
            (ProviderKind::Typesafe, None),
            (ProviderKind::Openai, None),
            (ProviderKind::Perplexity, None),
            (ProviderKind::Ollama, Some("http://localhost:11434")),
            (
                ProviderKind::Cloudflare,
                Some("https://api.cloudflare.com/client/v4/accounts/a/ai/v1"),
            ),
        ] {
            let s = spec(kind, "p", base, vec![model("d", &[Capability::Decisions])]);
            let reg =
                Registry::build(vec![s], reqwest::Client::new(), Duration::from_secs(5)).unwrap();
            let route = reg
                .decision_route("d")
                .unwrap_or_else(|| panic!("{kind:?} serves decisions"));
            assert_eq!(route.provider.provider_name(), "p");
        }
        let groq = spec(
            ProviderKind::Groq,
            "g",
            None,
            vec![model("d", &[Capability::Decisions])],
        );
        let reg =
            Registry::build(vec![groq], reqwest::Client::new(), Duration::from_secs(5)).unwrap();
        assert!(reg.decision_route("d").is_none());
    }

    #[test]
    fn perplexity_mixes_chat_and_decision_models_on_one_provider() {
        let s = spec(
            ProviderKind::Perplexity,
            "pplx",
            None,
            vec![
                model("sonar", &[Capability::Chat]),
                model("decider", &[Capability::Decisions]),
            ],
        );
        let reg = Registry::build(vec![s], reqwest::Client::new(), Duration::from_secs(5)).unwrap();
        assert!(reg.chat_route("sonar").is_some());
        assert!(reg.decision_route("decider").is_some());
        assert!(reg.decision_route("sonar").is_none());
    }

    #[test]
    fn the_profile_limits_reach_the_route() {
        let mut s = spec(
            ProviderKind::Typesafe,
            "ts",
            None,
            vec![model("jev", &[Capability::Decisions])],
        );
        s.decisions_path = Some("/v1/decisions".into());
        s.forward_unknown_fields = Some(false);
        let reg = Registry::build(vec![s], reqwest::Client::new(), Duration::from_secs(5)).unwrap();
        assert!(
            reg.decision_route("jev")
                .unwrap()
                .provider
                .limits()
                .predicate_needs_instructions
        );
    }

    #[test]
    fn spec_debug_shows_decision_fields() {
        let mut s = spec(ProviderKind::Typesafe, "ts", None, Vec::new());
        s.decisions_path = Some("/v1/decisions".into());
        let dbg = format!("{s:?}");
        assert!(dbg.contains("/v1/decisions") && dbg.contains("forward_unknown_fields"));
    }

    fn spec(
        kind: ProviderKind,
        name: &str,
        base_url: Option<&str>,
        models: Vec<ModelSpec>,
    ) -> ProviderSpec {
        ProviderSpec {
            name: name.to_owned(),
            kind,
            api_key: Some("sk-test-xxx".to_owned()),
            base_url: base_url.map(str::to_owned),
            api_version: None,
            decisions_path: None,
            forward_unknown_fields: None,
            strict: false,
            connect_timeout_ms: None,
            models,
        }
    }

    /// A provider whose connect timeout is overridden gets a dedicated client
    /// with that timeout, so a connect to an unroutable host fails fast well
    /// before the shared client's default (10 s) connect timeout would. The
    /// non-routable 10.255.255.1 address swallows the SYN, so the only thing
    /// that can end the call is the connect timeout: a fast return proves the
    /// per-provider override took effect. Kept deterministic (no wiremock) by
    /// asserting a generous upper bound far below the default.
    #[tokio::test]
    async fn overriding_provider_uses_its_own_fast_connect_timeout() {
        use lumen_core::{ChatRequest, ProviderError};
        use std::time::{Duration, Instant};
        use tokio_util::sync::CancellationToken;

        let mut overriding = spec(
            ProviderKind::Openai,
            "slow-host",
            Some("http://10.255.255.1:81/v1"),
            vec![model("m", &[Capability::Chat])],
        );
        overriding.connect_timeout_ms = Some(150);

        let reg = Registry::build(
            vec![overriding],
            reqwest::Client::new(),
            Duration::from_secs(300),
        )
        .expect("registry builds");

        let route = reg.chat_route("m").expect("chat route present");
        let started = Instant::now();
        let result = route
            .provider
            .chat(
                ChatRequest {
                    model: "m".to_owned(),
                    messages: Vec::new(),
                    temperature: None,
                    top_p: None,
                    max_tokens: None,
                    n: None,
                    stop: None,
                    stream: false,
                    extra: serde_json::Map::new(),
                },
                CancellationToken::new(),
            )
            .await;
        let elapsed = started.elapsed();

        assert!(
            matches!(result, Err(ProviderError::ConnectTimeout { .. })),
            "expected a connect timeout, got {result:?}"
        );
        // Default connect timeout is 10 s; a return under 5 s can only mean the
        // 150 ms per-provider override was applied to a dedicated client.
        assert!(
            elapsed < Duration::from_secs(5),
            "connect should have failed fast under the override, took {elapsed:?}"
        );
    }

    #[test]
    fn rekeyed_rebuilds_eligible_providers_only_and_reload_bumps_the_generation() {
        let reg = Registry::build(
            vec![
                spec(
                    ProviderKind::Openai,
                    "openai",
                    None,
                    vec![model("gpt", &[Capability::Chat, Capability::Embed])],
                ),
                spec(
                    ProviderKind::Vllm,
                    "vllm",
                    Some("http://localhost:8000/v1"),
                    vec![model("local", &[Capability::Chat])],
                ),
            ],
            reqwest::Client::new(),
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(reg.generation(), 0);
        assert_eq!(reg.provider_kind("openai"), Some(ProviderKind::Openai));
        assert_eq!(reg.provider_kind("nope"), None);

        let set = reg.rekeyed("openai", "sk-team").expect("eligible kind");
        assert!(set.chat.is_some() && set.embed.is_some());
        assert!(set.rerank.is_none());
        assert!(!format!("{set:?}").contains("sk-team"));
        assert!(reg.rekeyed("vllm", "sk-team").is_none(), "ineligible kind");
        assert!(reg.rekeyed("nope", "sk-team").is_none(), "unknown provider");

        reg.reload(Vec::new()).unwrap();
        assert_eq!(reg.generation(), 1);
        assert!(
            reg.rekeyed("openai", "sk-team").is_none(),
            "provider removed"
        );
        // A failed reload keeps the table and the generation.
        let bad = spec(ProviderKind::Vllm, "v", None, Vec::new());
        assert!(reg.reload(vec![bad]).is_err());
        assert_eq!(reg.generation(), 1);
    }

    #[tokio::test]
    async fn rekeyed_instance_sends_the_team_key_to_the_same_base_url() {
        use lumen_core::ChatRequest;
        use tokio_util::sync::CancellationToken;
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .and(header("authorization", "Bearer sk-team"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "c", "object": "chat.completion", "created": 1, "model": "m",
                "choices": [{ "index": 0, "message": { "role": "assistant", "content": "ok" },
                              "finish_reason": "stop" }]
            })))
            .expect(1)
            .mount(&server)
            .await;
        let reg = Registry::build(
            vec![spec(
                ProviderKind::Openai,
                "openai",
                Some(&server.uri()),
                vec![model("m", &[Capability::Chat])],
            )],
            reqwest::Client::new(),
            Duration::from_secs(5),
        )
        .unwrap();
        let chat = reg
            .rekeyed("openai", "sk-team")
            .and_then(|set| set.chat.clone())
            .expect("chat");
        let out = chat
            .chat(
                ChatRequest {
                    model: "m".to_owned(),
                    messages: Vec::new(),
                    temperature: None,
                    top_p: None,
                    max_tokens: None,
                    n: None,
                    stop: None,
                    stream: false,
                    extra: serde_json::Map::new(),
                },
                CancellationToken::new(),
            )
            .await;
        assert!(out.is_ok(), "{out:?}");
    }

    /// The Gemini API takes a pool key too: the rebuilt instance sends it as
    /// `x-goog-api-key`, and a key Gemini rejects (a 400 naming
    /// `API_KEY_INVALID`) comes back as an upstream 401, the status a pool
    /// benches a key on.
    #[tokio::test]
    async fn rekeyed_google_sends_the_pool_key_and_reports_a_rejected_one_as_401() {
        use lumen_core::{ChatRequest, ProviderError};
        use tokio_util::sync::CancellationToken;
        use wiremock::matchers::{header, method};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(header("x-goog-api-key", "pool-key-good"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "candidates": [{
                    "content": { "parts": [{ "text": "ok" }], "role": "model" },
                    "finishReason": "STOP"
                }],
                "usageMetadata": {
                    "promptTokenCount": 1, "candidatesTokenCount": 1, "totalTokenCount": 2
                }
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(header("x-goog-api-key", "pool-key-bad"))
            .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "error": {
                    "code": 400,
                    "message": "API key not valid. Please pass a valid API key.",
                    "status": "INVALID_ARGUMENT",
                    "details": [{
                        "@type": "type.googleapis.com/google.rpc.ErrorInfo",
                        "reason": "API_KEY_INVALID",
                        "domain": "googleapis.com"
                    }]
                }
            })))
            .expect(1)
            .mount(&server)
            .await;
        let reg = Registry::build(
            vec![spec(
                ProviderKind::Google,
                "google",
                Some(&server.uri()),
                vec![model("m", &[Capability::Chat])],
            )],
            reqwest::Client::new(),
            Duration::from_secs(5),
        )
        .unwrap();
        let request = || ChatRequest {
            model: "m".to_owned(),
            messages: Vec::new(),
            temperature: None,
            top_p: None,
            max_tokens: None,
            n: None,
            stop: None,
            stream: false,
            extra: serde_json::Map::new(),
        };
        let chat = |key: &str| {
            reg.rekeyed("google", key)
                .and_then(|set| set.chat.clone())
                .expect("chat")
        };
        let ok = chat("pool-key-good")
            .chat(request(), CancellationToken::new())
            .await;
        assert!(ok.is_ok(), "{ok:?}");
        let rejected = chat("pool-key-bad")
            .chat(request(), CancellationToken::new())
            .await;
        assert!(
            matches!(rejected, Err(ProviderError::Upstream { status: 401, .. })),
            "{rejected:?}"
        );
    }

    fn model(id: &str, caps: &[Capability]) -> ModelSpec {
        ModelSpec {
            id: id.to_owned(),
            upstream_id: id.to_owned(),
            capabilities: caps.to_vec(),
            modalities: vec!["text".to_owned()],
            release_date: None,
            ocr_chat: None,
        }
    }

    #[test]
    fn resolves_embedding_model_and_reports_capabilities() {
        let reg = Registry::build(
            vec![spec(
                ProviderKind::Openai,
                "openai",
                None,
                vec![
                    model("embed-1", &[Capability::Embed]),
                    model("chat-1", &[Capability::Chat]),
                ],
            )],
            reqwest::Client::new(),
            Duration::from_secs(300),
        )
        .unwrap();

        assert!(reg.embedding_route("embed-1").is_some());
        // chat-only model is known but not embeddable.
        assert!(reg.embedding_route("chat-1").is_none());
        assert!(reg.knows_model("chat-1"));
        assert!(!reg.knows_model("does-not-exist"));
    }

    #[test]
    fn mistral_serves_ocr_natively_chat_kinds_through_chat_others_only_warn() {
        // ADR 027: Mistral serves OCR natively (D5); a kind with a chat
        // route serves it through chat (D6), with the model's settings; a
        // kind with neither keeps loading (a warning, not an error) and gets
        // no OCR route.
        let reg = Registry::build(
            vec![
                spec(
                    ProviderKind::Mistral,
                    "mistral",
                    None,
                    vec![ModelSpec {
                        upstream_id: "mistral-ocr-latest".to_owned(),
                        ..model("mistral/ocr", &[Capability::Ocr])
                    }],
                ),
                spec(
                    ProviderKind::Openai,
                    "openai",
                    None,
                    vec![
                        ModelSpec {
                            ocr_chat: Some(ChatOcrConfig {
                                prompt: Some(lumen_core::OcrPrompt::new("SECRET-PROMPT")),
                                max_tokens: 99,
                                ..ChatOcrConfig::default()
                            }),
                            ..model("openai/ocr", &[Capability::Chat, Capability::Ocr])
                        },
                        model("openai/plain-ocr", &[Capability::Ocr]),
                    ],
                ),
                spec(
                    ProviderKind::Jina,
                    "jina",
                    None,
                    vec![model("jina/ocr", &[Capability::Ocr])],
                ),
            ],
            reqwest::Client::new(),
            Duration::from_secs(300),
        )
        .unwrap();

        let route = reg.ocr_route("mistral/ocr").expect("ocr route");
        assert_eq!(route.provider_name, "mistral");
        assert_eq!(route.upstream_id, "mistral-ocr-latest");
        assert_eq!(route.provider.ocr_provider_name(), "mistral");
        assert!(route.chat_ocr.is_none(), "mistral stays native");
        assert!(!format!("{route:?}").contains("sk-test"));
        assert!(reg.chat_route("mistral/ocr").is_none());

        let chat_backed = reg.ocr_route("openai/ocr").expect("chat-backed route");
        assert_eq!(chat_backed.provider_name, "openai");
        let config = chat_backed.chat_ocr.as_deref().expect("chat settings");
        assert_eq!(config.max_tokens, 99);
        assert_eq!(config.prompt_text(), "SECRET-PROMPT");
        assert_eq!(
            config.token_field,
            TokenCapField::MaxCompletionTokens,
            "kind openai takes max_completion_tokens"
        );
        assert!(!format!("{chat_backed:?}").contains("SECRET"));
        assert!(
            reg.chat_route("openai/ocr").is_some(),
            "both routes of a chat and ocr model"
        );
        let defaults = reg.ocr_route("openai/plain-ocr").expect("default settings");
        assert_eq!(
            defaults.chat_ocr.as_deref(),
            Some(&ChatOcrConfig {
                token_field: TokenCapField::MaxCompletionTokens,
                ..ChatOcrConfig::default()
            })
        );

        assert!(reg.ocr_route("jina/ocr").is_none());
        assert!(reg.knows_model("jina/ocr"));
    }

    #[test]
    fn a_team_key_set_serves_a_chat_backed_ocr_model_with_its_settings() {
        let reg = Registry::build(
            vec![spec(
                ProviderKind::Openai,
                "openai",
                None,
                vec![model("openai/ocr", &[Capability::Ocr])],
            )],
            reqwest::Client::new(),
            Duration::from_secs(300),
        )
        .unwrap();
        let route = reg.ocr_route("openai/ocr").expect("route");
        let set = reg.rekeyed("openai", "sk-test-team-key").expect("rekeyed");
        let provider = route.provider_in(&set).expect("served by the set");
        assert_eq!(provider.ocr_provider_name(), "openai");
        assert!(set.ocr.is_none(), "the set has no native OCR provider");
        let empty = ProviderSet {
            chat: None,
            embed: None,
            rerank: None,
            decide: None,
            image: None,
            transcribe: None,
            ocr: None,
        };
        assert!(route.provider_in(&empty).is_none());
    }

    #[test]
    fn ollama_resolves_chat_and_embed() {
        // Issue #63: the native ollama kind serves chat via Ollama's
        // OpenAI-compatible /v1 surface, alongside its native embed path.
        let reg = Registry::build(
            vec![spec(
                ProviderKind::Ollama,
                "ollama",
                Some("http://localhost:11434"),
                vec![model("m", &[Capability::Chat, Capability::Embed])],
            )],
            reqwest::Client::new(),
            Duration::from_secs(300),
        )
        .expect("ollama with base_url builds");
        assert!(reg.chat_route("m").is_some(), "ollama chat must resolve");
        assert!(reg.embedding_route("m").is_some(), "ollama embed");
        assert!(reg.rerank_route("m").is_none(), "ollama has no rerank");
    }

    /// An `api_key` configured on an ollama provider (an authenticating proxy
    /// in front of it) must reach the native embed path as bearer auth, as it
    /// already does for chat and decisions on the same provider.
    #[tokio::test]
    async fn ollama_embed_route_sends_the_configured_api_key() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/embed"))
            .and(header("authorization", "Bearer sk-test-xxx"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "model": "m",
                "embeddings": [[0.5]],
                "prompt_eval_count": 1
            })))
            .expect(1)
            .mount(&mock)
            .await;

        let reg = Registry::build(
            vec![spec(
                ProviderKind::Ollama,
                "ollama",
                Some(&mock.uri()),
                vec![model("m", &[Capability::Embed])],
            )],
            reqwest::Client::new(),
            Duration::from_secs(300),
        )
        .expect("ollama builds");
        let route = reg.embedding_route("m").expect("embed route");
        let req = lumen_core::EmbedRequest {
            model: route.upstream_id.clone(),
            input: lumen_core::EmbedInput::Single("hi".to_owned()),
            encoding_format: None,
            dimensions: None,
            user: None,
            extra: serde_json::Map::new(),
        };
        let resp = route
            .provider
            .embed(req, tokio_util::sync::CancellationToken::new())
            .await
            .expect("embed with bearer auth");
        assert_eq!(resp.data.len(), 1);
    }

    #[test]
    fn ollama_v1_suffix_detection_flags_only_misconfigured_base_urls() {
        // The build-time warning fires exactly when the operator configured
        // the OpenAI-compatible /v1 path instead of the documented server
        // root (the registry appends /v1 itself for chat).
        assert!(ollama_base_url_has_v1_suffix("http://localhost:11434/v1"));
        assert!(ollama_base_url_has_v1_suffix("http://localhost:11434/v1/"));
        assert!(!ollama_base_url_has_v1_suffix("http://localhost:11434"));
        assert!(!ollama_base_url_has_v1_suffix("http://localhost:11434/"));
        // A host segment that merely CONTAINS v1 is fine.
        assert!(!ollama_base_url_has_v1_suffix(
            "http://ollama-v1.local:11434"
        ));
    }

    #[test]
    fn ollama_without_base_url_is_a_build_error() {
        let result = Registry::build(
            vec![spec(
                ProviderKind::Ollama,
                "ollama",
                None,
                vec![model("e", &[Capability::Embed])],
            )],
            reqwest::Client::new(),
            Duration::from_secs(300),
        );
        assert!(matches!(result, Err(RegistryError::MissingBaseUrl { .. })));
    }

    #[test]
    fn openai_compatible_kinds_build_with_their_default_base_url() {
        // A hosted OpenAI-compatible kind resolves for chat (and, when the
        // upstream serves one, embed) with no base_url configured (its
        // built-in default is used).
        for kind in [
            ProviderKind::Groq,
            ProviderKind::Together,
            ProviderKind::Fireworks,
            ProviderKind::Deepseek,
            ProviderKind::Openrouter,
            ProviderKind::Perplexity,
            ProviderKind::Xai,
            ProviderKind::Deepinfra,
            ProviderKind::Huggingface,
        ] {
            assert!(
                kind.default_base_url().is_some(),
                "{kind:?} needs a default"
            );
            let mut caps = vec![Capability::Chat];
            if kind.supports_embeddings() {
                caps.push(Capability::Embed);
            }
            let reg = Registry::build(
                vec![spec(kind, "p", None, vec![model("m", &caps)])],
                reqwest::Client::new(),
                Duration::from_secs(300),
            )
            .unwrap_or_else(|e| panic!("{kind:?} should build: {e}"));
            assert!(reg.chat_route("m").is_some(), "{kind:?} chat");
            assert_eq!(
                reg.embedding_route("m").is_some(),
                kind.supports_embeddings(),
                "{kind:?} embed"
            );
        }
    }

    #[test]
    fn embed_on_a_hosted_kind_with_no_upstream_embeddings_api_is_a_build_error() {
        // Groq, DeepSeek, Perplexity and xAI have no upstream /embeddings
        // endpoint: an embed model there (with no base_url override, i.e.
        // pointing at the vendor's own API) could only ever 404 at request
        // time, so the registry rejects it at build time (issue #74).
        for kind in [
            ProviderKind::Groq,
            ProviderKind::Deepseek,
            ProviderKind::Perplexity,
            ProviderKind::Xai,
        ] {
            let result = Registry::build(
                vec![spec(
                    kind,
                    "p",
                    None,
                    vec![model("emb-model", &[Capability::Embed])],
                )],
                reqwest::Client::new(),
                Duration::from_secs(300),
            );
            match result {
                Err(RegistryError::NoUpstreamEmbeddings {
                    name,
                    kind: kind_str,
                    model,
                }) => {
                    assert_eq!(name, "p");
                    assert_eq!(kind_str, kind.as_str());
                    assert_eq!(model, "emb-model");
                }
                Err(other) => {
                    panic!("{kind:?} embed model must be NoUpstreamEmbeddings, got {other:?}")
                }
                Ok(_) => panic!("{kind:?} embed model must not build"),
            }
        }
    }

    #[test]
    fn embed_on_an_embeddingless_kind_with_a_custom_base_url_builds() {
        // A custom base_url means the operator fronts the host with their own
        // endpoint (a proxy or gateway) that may serve embeddings, so the
        // upstream-capability rejection must not fire.
        let reg = Registry::build(
            vec![spec(
                ProviderKind::Groq,
                "groq-proxy",
                Some("http://gateway.internal:8080/v1"),
                vec![model("emb-model", &[Capability::Embed])],
            )],
            reqwest::Client::new(),
            Duration::from_secs(300),
        )
        .expect("a base_url override is the escape hatch: the build must pass");
        assert!(reg.embedding_route("emb-model").is_some());
    }

    #[test]
    fn embed_on_hosted_kinds_that_serve_embeddings_still_resolves() {
        // Fireworks, Together, DeepInfra and the Hugging Face router genuinely
        // serve embeddings, so their embed models must keep building and
        // resolving (issue #74 acceptance criterion).
        for kind in [
            ProviderKind::Fireworks,
            ProviderKind::Together,
            ProviderKind::Deepinfra,
            ProviderKind::Huggingface,
        ] {
            let reg = Registry::build(
                vec![spec(
                    kind,
                    "p",
                    None,
                    vec![model("emb-model", &[Capability::Embed])],
                )],
                reqwest::Client::new(),
                Duration::from_secs(300),
            )
            .unwrap_or_else(|e| panic!("{kind:?} embed model should build: {e}"));
            assert!(reg.embedding_route("emb-model").is_some(), "{kind:?}");
        }
    }

    #[test]
    fn vllm_and_cloudflare_require_a_base_url() {
        // No built-in default and none configured → a clear build error rather
        // than silently pointing at api.openai.com.
        for kind in [ProviderKind::Vllm, ProviderKind::Cloudflare] {
            assert!(kind.default_base_url().is_none(), "{kind:?} has no default");
            let result = Registry::build(
                vec![spec(kind, "p", None, vec![model("m", &[Capability::Chat])])],
                reqwest::Client::new(),
                Duration::from_secs(300),
            );
            assert!(
                matches!(result, Err(RegistryError::MissingBaseUrl { .. })),
                "{kind:?} without base_url must be MissingBaseUrl"
            );
        }
        // With a base_url they build fine.
        let reg = Registry::build(
            vec![spec(
                ProviderKind::Vllm,
                "p",
                Some("http://localhost:8000/v1"),
                vec![model("m", &[Capability::Chat])],
            )],
            reqwest::Client::new(),
            Duration::from_secs(300),
        )
        .expect("vllm with base_url builds");
        assert!(reg.chat_route("m").is_some());
    }

    #[test]
    fn azure_without_base_url_is_a_build_error() {
        // Azure has no shared public default endpoint (every resource is
        // operator-specific), unlike `openai`.
        let result = Registry::build(
            vec![spec(
                ProviderKind::Azure,
                "azure",
                None,
                vec![model("m", &[Capability::Chat])],
            )],
            reqwest::Client::new(),
            Duration::from_secs(300),
        );
        assert!(matches!(result, Err(RegistryError::MissingBaseUrl { .. })));
    }

    #[test]
    fn azure_with_base_url_resolves_chat_and_embed() {
        let reg = Registry::build(
            vec![spec(
                ProviderKind::Azure,
                "azure",
                Some("https://my-resource.openai.azure.com"),
                vec![model("m", &[Capability::Chat, Capability::Embed])],
            )],
            reqwest::Client::new(),
            Duration::from_secs(300),
        )
        .unwrap();
        assert!(reg.chat_route("m").is_some());
        assert!(reg.embedding_route("m").is_some());
    }

    #[test]
    fn bedrock_with_regional_endpoint_builds_and_serves_chat() {
        let reg = Registry::build(
            vec![spec(
                ProviderKind::Bedrock,
                "bedrock",
                Some("https://bedrock-runtime.eu-west-1.amazonaws.com"),
                vec![model("claude", &[Capability::Chat])],
            )],
            reqwest::Client::new(),
            Duration::from_secs(300),
        )
        .unwrap();
        assert!(reg.chat_route("claude").is_some());
    }

    #[test]
    fn bedrock_with_undeterminable_region_is_a_build_error() {
        // Only this test (and the resolve_region fallback) touches these vars;
        // clearing them makes the custom endpoint's region undeterminable.
        std::env::remove_var("AWS_REGION");
        std::env::remove_var("AWS_DEFAULT_REGION");
        let result = Registry::build(
            vec![spec(
                ProviderKind::Bedrock,
                "bedrock",
                Some("http://127.0.0.1:8080"),
                vec![model("m", &[Capability::Chat])],
            )],
            reqwest::Client::new(),
            Duration::from_secs(300),
        );
        assert!(
            matches!(result, Err(RegistryError::MissingRegion { .. })),
            "a custom endpoint with no region source must fail the build"
        );

        // Textract resolves its region the same way (in this test, which
        // owns the AWS region variables): a custom endpoint with no
        // `textract.<region>` host and no environment fails the build.
        let result = Registry::build(
            vec![spec(
                ProviderKind::Textract,
                "textract",
                Some("http://127.0.0.1:8080"),
                vec![ModelSpec {
                    upstream_id: "detect-document-text".to_owned(),
                    ..model("textract/ocr", &[Capability::Ocr])
                }],
            )],
            reqwest::Client::new(),
            Duration::from_secs(300),
        );
        assert!(
            matches!(
                result,
                Err(RegistryError::MissingRegion {
                    kind: "textract",
                    ..
                })
            ),
            "textract with no region source must fail the build"
        );
    }

    #[test]
    fn tei_without_base_url_is_a_build_error() {
        let result = Registry::build(
            vec![spec(
                ProviderKind::Tei,
                "tei",
                None,
                vec![model("e", &[Capability::Embed])],
            )],
            reqwest::Client::new(),
            Duration::from_secs(300),
        );
        assert!(matches!(result, Err(RegistryError::MissingBaseUrl { .. })));
    }

    #[test]
    fn upstream_id_is_carried_on_the_route() {
        let reg = Registry::build(
            vec![spec(
                ProviderKind::Openai,
                "openai",
                None,
                vec![ModelSpec {
                    id: "friendly".to_owned(),
                    upstream_id: "text-embedding-3-small".to_owned(),
                    capabilities: vec![Capability::Embed],
                    modalities: vec!["text".to_owned()],
                    release_date: None,
                    ocr_chat: None,
                }],
            )],
            reqwest::Client::new(),
            Duration::from_secs(300),
        )
        .unwrap();
        assert_eq!(
            reg.embedding_route("friendly").unwrap().upstream_id,
            "text-embedding-3-small"
        );
    }

    #[test]
    fn vertex_ai_resolves_chat_and_validates_config() {
        let creds = serde_json::json!({
            "type": "service_account",
            "project_id": "proj",
            "client_email": "svc@proj.iam.gserviceaccount.com",
            "private_key": include_str!("google/vertex/testdata/test_private_key.pem"),
            "token_uri": "https://oauth2.googleapis.com/token",
        })
        .to_string();

        // With region (in base_url) + credentials: the chat route resolves.
        let reg = Registry::build(
            vec![ProviderSpec {
                name: "vertex".to_owned(),
                kind: ProviderKind::VertexAi,
                api_key: Some(creds.clone()),
                base_url: Some("us-central1".to_owned()),
                api_version: None,
                strict: false,
                connect_timeout_ms: None,
                models: vec![model("gemini-flash", &[Capability::Chat])],
                decisions_path: None,
                forward_unknown_fields: None,
            }],
            reqwest::Client::new(),
            Duration::from_secs(300),
        )
        .expect("vertex_ai builds");
        assert!(reg.chat_route("gemini-flash").is_some());

        // Without a region there is nothing to route to: a clear build error.
        let no_region = Registry::build(
            vec![ProviderSpec {
                name: "vertex".to_owned(),
                kind: ProviderKind::VertexAi,
                api_key: Some(creds),
                base_url: None,
                api_version: None,
                strict: false,
                connect_timeout_ms: None,
                models: vec![model("m", &[Capability::Chat])],
                decisions_path: None,
                forward_unknown_fields: None,
            }],
            reqwest::Client::new(),
            Duration::from_secs(300),
        );
        assert!(matches!(
            no_region,
            Err(RegistryError::MissingBaseUrl { .. })
        ));

        // A missing credentials env var must NOT fail the boot (parity with
        // every other provider whose key env is unset).
        let keyless = Registry::build(
            vec![ProviderSpec {
                name: "vertex".to_owned(),
                kind: ProviderKind::VertexAi,
                api_key: None,
                base_url: Some("us-central1".to_owned()),
                api_version: None,
                strict: false,
                connect_timeout_ms: None,
                models: vec![model("m", &[Capability::Chat])],
                decisions_path: None,
                forward_unknown_fields: None,
            }],
            reqwest::Client::new(),
            Duration::from_secs(300),
        );
        assert!(keyless.is_ok(), "unset creds env must still boot");

        // Garbage credentials JSON is deterministic misconfiguration: build error.
        let garbage = Registry::build(
            vec![ProviderSpec {
                name: "vertex".to_owned(),
                kind: ProviderKind::VertexAi,
                api_key: Some("sk-test-xxx".to_owned()),
                base_url: Some("us-central1".to_owned()),
                api_version: None,
                strict: false,
                connect_timeout_ms: None,
                models: vec![model("m", &[Capability::Chat])],
                decisions_path: None,
                forward_unknown_fields: None,
            }],
            reqwest::Client::new(),
            Duration::from_secs(300),
        );
        assert!(matches!(garbage, Err(RegistryError::ProviderConfig { .. })));
    }

    /// Issue #62: the google (Gemini API) kind serves embeddings, so a model
    /// declaring both capabilities resolves for both from one provider entry.
    #[test]
    fn google_model_resolves_for_chat_and_embed() {
        let reg = Registry::build(
            vec![spec(
                ProviderKind::Google,
                "google",
                None,
                vec![
                    model("gemini-flash", &[Capability::Chat]),
                    model("gemini-embedding-001", &[Capability::Embed]),
                ],
            )],
            reqwest::Client::new(),
            Duration::from_secs(300),
        )
        .unwrap();
        assert!(reg.chat_route("gemini-flash").is_some());
        assert!(reg.embedding_route("gemini-embedding-001").is_some());
    }

    /// Issue #62: vertex_ai serves embeddings via `:predict` with the same
    /// OAuth/regional wiring as chat.
    #[test]
    fn vertex_ai_model_resolves_for_embed() {
        let creds = serde_json::json!({
            "type": "service_account",
            "project_id": "proj",
            "client_email": "svc@proj.iam.gserviceaccount.com",
            "private_key": include_str!("google/vertex/testdata/test_private_key.pem"),
            "token_uri": "https://oauth2.googleapis.com/token",
        })
        .to_string();
        let reg = Registry::build(
            vec![ProviderSpec {
                name: "vertex".to_owned(),
                kind: ProviderKind::VertexAi,
                api_key: Some(creds),
                base_url: Some("us-central1".to_owned()),
                strict: false,
                connect_timeout_ms: None,
                api_version: None,
                models: vec![model("gemini-embedding-001", &[Capability::Embed])],
                decisions_path: None,
                forward_unknown_fields: None,
            }],
            reqwest::Client::new(),
            Duration::from_secs(300),
        )
        .expect("vertex_ai builds");
        assert!(reg.embedding_route("gemini-embedding-001").is_some());
    }

    /// Issue #72: `ProviderSpec.strict` must reach every translated chat
    /// kind's provider instance (the `with_strict` wiring in
    /// `build_providers`). Proven behaviourally: a strict provider rejects an
    /// unsupported chat field with `UnsupportedField` BEFORE any network I/O,
    /// so no mock upstream is needed (and the Vertex arm never exchanges a
    /// token). Guards each construction site against losing the flag in a
    /// refactor.
    #[tokio::test]
    async fn strict_flag_propagates_to_every_translated_chat_kind() {
        use lumen_core::{ChatRequest, ProviderError};
        use serde_json::json;
        use tokio_util::sync::CancellationToken;

        let vertex_creds = json!({
            "type": "service_account",
            "project_id": "proj",
            "client_email": "svc@proj.iam.gserviceaccount.com",
            "private_key": include_str!("google/vertex/testdata/test_private_key.pem"),
            "token_uri": "https://oauth2.googleapis.com/token",
        })
        .to_string();

        // (kind, base_url, api_key override, unsupported field to probe with)
        let cases: Vec<(ProviderKind, &str, Option<String>, &str)> = vec![
            (
                ProviderKind::Anthropic,
                "http://127.0.0.1:1",
                None,
                "response_format",
            ),
            (ProviderKind::Google, "http://127.0.0.1:1", None, "logprobs"),
            (
                ProviderKind::VertexAi,
                "us-central1",
                Some(vertex_creds),
                "logprobs",
            ),
            (
                ProviderKind::Bedrock,
                "https://bedrock-runtime.eu-west-1.amazonaws.com",
                None,
                "seed",
            ),
            (ProviderKind::Cohere, "http://127.0.0.1:1", None, "logprobs"),
        ];

        for (kind, base_url, api_key, field) in cases {
            let mut s = spec(
                kind,
                "strict-p",
                Some(base_url),
                vec![model("m", &[Capability::Chat])],
            );
            s.strict = true;
            if let Some(key) = api_key {
                s.api_key = Some(key);
            }
            let reg = Registry::build(vec![s], reqwest::Client::new(), Duration::from_secs(300))
                .unwrap_or_else(|e| panic!("{kind:?} should build: {e}"));
            let route = reg.chat_route("m").expect("chat route present");

            let value = match field {
                "response_format" => json!({ "type": "json_object" }),
                "seed" => json!(42),
                _ => json!(true),
            };
            let mut extra = serde_json::Map::new();
            extra.insert(field.to_owned(), value);
            let err = route
                .provider
                .chat(
                    ChatRequest {
                        model: "m".to_owned(),
                        messages: Vec::new(),
                        temperature: None,
                        top_p: None,
                        max_tokens: None,
                        n: None,
                        stop: None,
                        stream: false,
                        extra,
                    },
                    CancellationToken::new(),
                )
                .await
                .unwrap_err();
            assert!(
                matches!(
                    &err,
                    ProviderError::UnsupportedField { field: f, .. } if f == field
                ),
                "{kind:?}: expected strict UnsupportedField for {field}, got {err:?}"
            );
        }
    }

    #[test]
    fn cohere_model_resolves_for_both_embed_and_rerank() {
        let reg = Registry::build(
            vec![spec(
                ProviderKind::Cohere,
                "cohere",
                None,
                vec![model("multi", &[Capability::Embed, Capability::Rerank])],
            )],
            reqwest::Client::new(),
            Duration::from_secs(300),
        )
        .unwrap();
        assert!(reg.embedding_route("multi").is_some());
        assert!(reg.rerank_route("multi").is_some());
    }

    #[test]
    fn cloudflare_model_resolves_for_chat_embed_and_native_rerank() {
        // A single `cloudflare` provider entry serves all three capabilities:
        // chat + embed via the OpenAI-compatible path, rerank via the native
        // `/ai/run/{model}` endpoint - all against the same `base_url`.
        let reg = Registry::build(
            vec![spec(
                ProviderKind::Cloudflare,
                "cf",
                Some("https://api.cloudflare.com/client/v4/accounts/acct123/ai/v1"),
                vec![model(
                    "cf-multi",
                    &[Capability::Chat, Capability::Embed, Capability::Rerank],
                )],
            )],
            reqwest::Client::new(),
            Duration::from_secs(300),
        )
        .unwrap();
        assert!(reg.chat_route("cf-multi").is_some());
        assert!(reg.embedding_route("cf-multi").is_some());
        assert!(reg.rerank_route("cf-multi").is_some());
    }

    #[test]
    fn cohere_model_resolves_for_chat_embed_and_rerank() {
        let reg = Registry::build(
            vec![spec(
                ProviderKind::Cohere,
                "cohere",
                None,
                vec![model(
                    "command-r-plus",
                    &[Capability::Chat, Capability::Embed, Capability::Rerank],
                )],
            )],
            reqwest::Client::new(),
            Duration::from_secs(300),
        )
        .unwrap();
        assert!(reg.chat_route("command-r-plus").is_some());
        assert!(reg.embedding_route("command-r-plus").is_some());
        assert!(reg.rerank_route("command-r-plus").is_some());
    }

    #[test]
    fn mixedbread_and_pinecone_resolve_for_rerank_only() {
        for kind in [ProviderKind::Mixedbread, ProviderKind::Pinecone] {
            let reg = Registry::build(
                vec![spec(
                    kind,
                    "p",
                    None,
                    vec![model("rr", &[Capability::Rerank])],
                )],
                reqwest::Client::new(),
                Duration::from_secs(300),
            )
            .unwrap_or_else(|e| panic!("{kind:?} should build: {e}"));
            assert!(reg.rerank_route("rr").is_some(), "{kind:?} rerank");
            assert!(reg.embedding_route("rr").is_none(), "{kind:?} no embed");
            assert!(reg.chat_route("rr").is_none(), "{kind:?} no chat");
        }
    }

    #[test]
    fn azure_document_intelligence_serves_ocr_only_and_needs_its_endpoint() {
        let reg = Registry::build(
            vec![spec(
                ProviderKind::AzureDocumentIntelligence,
                "adi",
                Some("https://res.cognitiveservices.azure.com"),
                vec![
                    ModelSpec {
                        upstream_id: "prebuilt-read".to_owned(),
                        ..model("adi/read", &[Capability::Ocr])
                    },
                    model("adi/chat", &[Capability::Chat, Capability::Ocr]),
                ],
            )],
            reqwest::Client::new(),
            Duration::from_secs(300),
        )
        .expect("builds");
        let route = reg.ocr_route("adi/read").expect("ocr route");
        assert_eq!(route.upstream_id, "prebuilt-read");
        assert!(route.chat_ocr.is_none(), "native, never chat-backed");
        assert_eq!(route.provider.ocr_provider_name(), "adi");
        // Another capability only warns, as on every kind without it.
        assert!(reg.chat_route("adi/chat").is_none());
        assert!(reg.ocr_route("adi/chat").is_some());

        let missing = Registry::build(
            vec![spec(
                ProviderKind::AzureDocumentIntelligence,
                "adi",
                None,
                vec![model("adi/read", &[Capability::Ocr])],
            )],
            reqwest::Client::new(),
            Duration::from_secs(300),
        );
        assert!(matches!(missing, Err(RegistryError::MissingBaseUrl { .. })));
    }

    #[test]
    fn document_ai_serves_ocr_for_a_processor_name_only() {
        let build = |upstream_id: &str| {
            let mut spec = spec(
                ProviderKind::DocumentAi,
                "docai",
                None,
                vec![ModelSpec {
                    upstream_id: upstream_id.to_owned(),
                    ..model("google/docai", &[Capability::Ocr])
                }],
            );
            // No credentials: the provider builds and fails per request.
            spec.api_key = None;
            Registry::build(vec![spec], reqwest::Client::new(), Duration::from_secs(300))
        };
        let reg = build("projects/p/locations/eu/processors/x").expect("builds");
        let route = reg.ocr_route("google/docai").expect("ocr route");
        assert!(route.chat_ocr.is_none());
        assert_eq!(route.provider.ocr_provider_name(), "docai");
        assert_eq!(
            route.provider.ocr_input(),
            lumen_core::OcrInputSupport::new(true, false)
        );
        match build("ocr-processor") {
            Err(RegistryError::UnusableModel { kind, reason, .. }) => {
                assert_eq!(kind, "document_ai");
                assert!(reason.contains("projects/"), "{reason}");
            }
            Err(other) => panic!("{other:?}"),
            Ok(_) => panic!("an unusable model must fail the build"),
        }
        // Garbage credentials are a build error that never echoes them.
        let mut garbage = spec(
            ProviderKind::DocumentAi,
            "docai",
            None,
            vec![model("google/docai", &[Capability::Ocr])],
        );
        garbage.models[0].upstream_id = "projects/p/locations/eu/processors/x".to_owned();
        match Registry::build(
            vec![garbage],
            reqwest::Client::new(),
            Duration::from_secs(300),
        ) {
            Err(err @ RegistryError::ProviderConfig { .. }) => {
                assert!(!err.to_string().contains("sk-test-xxx"), "{err}");
            }
            Err(other) => panic!("{other:?}"),
            Ok(_) => panic!("unparseable credentials must fail the build"),
        }
    }

    #[test]
    fn textract_serves_detect_document_text_only() {
        let build = |upstream_id: &str| {
            Registry::build(
                vec![spec(
                    ProviderKind::Textract,
                    "textract",
                    Some("https://textract.eu-west-3.amazonaws.com"),
                    vec![ModelSpec {
                        upstream_id: upstream_id.to_owned(),
                        ..model("aws/textract", &[Capability::Ocr])
                    }],
                )],
                reqwest::Client::new(),
                Duration::from_secs(300),
            )
        };
        let reg = build("detect-document-text").expect("builds");
        let route = reg.ocr_route("aws/textract").expect("ocr route");
        assert!(route.chat_ocr.is_none());
        assert_eq!(route.provider.ocr_provider_name(), "textract");
        assert_eq!(
            route.provider.ocr_input(),
            lumen_core::OcrInputSupport::new(true, false).with_max_pages(1)
        );

        match build("analyze-document") {
            Err(RegistryError::UnusableModel {
                name,
                kind,
                model,
                reason,
            }) => {
                assert_eq!((name.as_str(), kind), ("textract", "textract"));
                assert_eq!(model, "aws/textract");
                assert!(reason.contains("detect-document-text"), "{reason}");
            }
            Err(other) => panic!("{other:?}"),
            Ok(_) => panic!("an unusable model must fail the build"),
        }
    }

    #[test]
    fn typesafe_serves_decisions_only() {
        // Jev reranks only through a virtual model `remap` (ADR 014): a
        // typesafe model declaring `rerank` builds no rerank route (config
        // validation rejects it before this point).
        let reg = Registry::build(
            vec![spec(
                ProviderKind::Typesafe,
                "typesafe",
                None,
                vec![
                    model("jev", &[Capability::Decisions]),
                    model("jev-rerank", &[Capability::Rerank]),
                ],
            )],
            reqwest::Client::new(),
            Duration::from_secs(300),
        )
        .expect("typesafe builds with the default base URL");
        let route = reg.decision_route("jev").expect("decisions route");
        assert_eq!(route.provider_name, "typesafe");
        assert!(reg.rerank_route("jev").is_none());
        assert!(reg.rerank_route("jev-rerank").is_none());
        assert!(reg.decision_route("jev-rerank").is_none());
        assert!(reg.chat_route("jev").is_none());
        assert!(reg.embedding_route("jev").is_none());
    }

    #[test]
    fn decisions_are_not_served_by_non_decisions_kinds() {
        let reg = Registry::build(
            vec![spec(
                ProviderKind::Cohere,
                "cohere",
                None,
                vec![model("rr", &[Capability::Decisions])],
            )],
            reqwest::Client::new(),
            Duration::from_secs(300),
        )
        .expect("builds");
        assert!(reg.decision_route("rr").is_none());
        assert!(reg.knows_model("rr"));
    }

    #[test]
    fn together_resolves_for_chat_embed_and_native_rerank() {
        let reg = Registry::build(
            vec![spec(
                ProviderKind::Together,
                "together",
                None,
                vec![model(
                    "multi",
                    &[Capability::Chat, Capability::Embed, Capability::Rerank],
                )],
            )],
            reqwest::Client::new(),
            Duration::from_secs(300),
        )
        .unwrap();
        assert!(reg.chat_route("multi").is_some());
        assert!(reg.embedding_route("multi").is_some());
        assert!(reg.rerank_route("multi").is_some());
    }

    #[test]
    fn nvidia_without_base_url_is_a_build_error() {
        let result = Registry::build(
            vec![spec(
                ProviderKind::Nvidia,
                "nvidia",
                None,
                vec![model("rr", &[Capability::Rerank])],
            )],
            reqwest::Client::new(),
            Duration::from_secs(300),
        );
        assert!(matches!(result, Err(RegistryError::MissingBaseUrl { .. })));
    }

    #[test]
    fn nvidia_with_base_url_resolves_for_rerank() {
        let reg = Registry::build(
            vec![spec(
                ProviderKind::Nvidia,
                "nvidia",
                Some("http://localhost:8000"),
                vec![model("rr", &[Capability::Rerank])],
            )],
            reqwest::Client::new(),
            Duration::from_secs(300),
        )
        .expect("nvidia with base_url builds");
        assert!(reg.rerank_route("rr").is_some());
    }

    #[test]
    fn duplicate_model_id_across_providers_is_a_build_error_naming_both() {
        let result = Registry::build(
            vec![
                spec(
                    ProviderKind::Openai,
                    "provider-one",
                    None,
                    vec![model("dup", &[Capability::Embed])],
                ),
                spec(
                    ProviderKind::Cohere,
                    "provider-two",
                    None,
                    vec![model("dup", &[Capability::Rerank])],
                ),
            ],
            reqwest::Client::new(),
            Duration::from_secs(300),
        );
        match result {
            Err(RegistryError::DuplicateModelId {
                id,
                first_provider,
                second_provider,
            }) => {
                assert_eq!(id, "dup");
                assert_eq!(first_provider, "provider-one");
                assert_eq!(second_provider, "provider-two");
            }
            _ => panic!("expected DuplicateModelId build error"),
        }
    }

    #[test]
    fn list_models_reflects_config_with_owner_and_capabilities() {
        let reg = Registry::build(
            vec![
                spec(
                    ProviderKind::Cohere,
                    "cohere",
                    None,
                    vec![model("rr", &[Capability::Embed, Capability::Rerank])],
                ),
                spec(
                    ProviderKind::Openai,
                    "openai",
                    None,
                    vec![model("emb", &[Capability::Embed])],
                ),
            ],
            reqwest::Client::new(),
            Duration::from_secs(300),
        )
        .unwrap();

        let models = reg.list_models();
        assert_eq!(models.len(), 2);
        let cohere = models.iter().find(|m| m.id == "rr").unwrap();
        assert_eq!(cohere.owned_by, "cohere");
        assert!(cohere.capabilities.contains(&Capability::Rerank));
        assert!(cohere.capabilities.contains(&Capability::Embed));
    }
}
