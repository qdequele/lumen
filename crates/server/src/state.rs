//! Shared application state handed to axum handlers.

use crate::auth::AuthRuntime;
use crate::config_source::ConfigContext;
use crate::health::ProviderHealth;
use crate::image_rescale::ImageRescale;
use crate::pricing::CostTable;
use crate::resilience::ResilienceRuntime;
use crate::tokenizer::TokenCounter;
use arc_swap::ArcSwap;
use lumen_auth::usage::UsageLogger;
use lumen_providers::image_fetch::ImageFetchPolicy;
use lumen_providers::Registry;
use lumen_telemetry::{
    DecisionMetrics, ImageRescaleMetrics, LatencyMetrics, Metrics, TokenMetrics,
};
use std::sync::Arc;
use std::time::Duration;

/// Guard timings for the chat request path (see `chat::to_event_stream`).
///
/// The connect and total timeouts of a call are the executor's (ADR 005).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamGuards {
    /// How long to wait for the upstream's first sign of life before failing
    /// with LM-3011 (504). Streaming: the first SSE frame; non-streaming: the
    /// whole upstream call (indivisible until per-phase timeouts land in M6).
    pub first_token_timeout: Duration,
    /// Idle interval after which a `: ping` SSE comment keeps intermediaries
    /// from reaping a silent stream.
    pub heartbeat_interval: Duration,
    /// How long a stream that has started may go without a byte from the
    /// upstream before it is ended with a terminal LM-3005 frame.
    pub idle_timeout: Duration,
}

impl Default for StreamGuards {
    fn default() -> Self {
        Self {
            first_token_timeout: Duration::from_secs(30),
            heartbeat_interval: Duration::from_secs(15),
            idle_timeout: Duration::from_secs(300),
        }
    }
}

/// Cheap-to-clone state shared across all handlers.
///
/// Holds only process-wide, secret-free handles; the heavy pieces sit behind
/// `Arc`. It is `Clone` because axum clones state per request.
#[derive(Clone)]
pub struct AppState {
    /// The Prometheus metrics registry.
    pub metrics: Metrics,
    /// The provider routing table.
    pub registry: Arc<Registry>,
    /// Chat streaming guard timings.
    pub guards: StreamGuards,
    /// Token-accounting counters (ADR 003) - always on.
    pub tokens: TokenMetrics,
    /// Request-latency histograms (HTTP + per-capability) - always on.
    pub latency: LatencyMetrics,
    /// Decisions counters (ADR 017) - always on.
    pub decision_metrics: DecisionMetrics,
    /// Image rescaling counters (ADR 031) - always on.
    pub image_rescale_metrics: ImageRescaleMetrics,
    /// Virtual-key auth runtime; `None` = auth disabled (open gateway).
    pub auth: Option<Arc<AuthRuntime>>,
    /// Usage-log channel; `None` = no usage database.
    pub usage: Option<UsageLogger>,
    /// Per-model price table (M5 cost counting), behind an [`ArcSwap`] so a
    /// config hot reload can replace it atomically (DEBT-1). Read a consistent
    /// per-request snapshot via [`pricing`](AppState::pricing).
    pub pricing: Arc<ArcSwap<CostTable>>,
    /// Resilience runtime: circuit breakers, retry policy, timeouts, fallback
    /// chains (M6). All in-memory; never on a database path.
    pub resilience: Arc<ResilienceRuntime>,
    /// Background provider-health registry (M6 §6.5), for `/health/providers`.
    pub health: Arc<ProviderHealth>,
    /// Configured max request body size in bytes (for the `LM-1002` message).
    pub body_limit: usize,
    /// Most inputs one `/v1/embeddings` request may carry (`LM-1001` above).
    pub max_embedding_inputs: usize,
    /// Pages reserved for a remote `/v1/ocr` document of unknown length.
    pub ocr_remote_document_pages: u32,
    /// Guarded image-fetch policy for multimodal embeddings (M9). Default:
    /// disabled (a remote image URL yields `LM-2005`). Hot-swapped by config
    /// reload; take a per-request snapshot via
    /// [`image_fetch`](AppState::image_fetch).
    pub image_fetch: Arc<ArcSwap<ImageFetchPolicy>>,
    /// Image rescaling (ADR 031): the switch, the bounds and every model's
    /// limit. Default: disabled. Hot-swapped by config reload.
    pub image_rescale: Arc<ArcSwap<ImageRescale>>,
    /// Hot-reload trigger; `Some` when the config reloader is armed. The admin
    /// API pings it after storing a provider key so the rotation is applied
    /// without a restart (the reloader re-reads the key from the DB). `None` =
    /// no reloader (e.g. tests, or a watcher-setup failure at boot).
    pub reload_trigger: Option<Arc<tokio::sync::Notify>>,
    /// Where the dynamic config document lives (ADR 012); `None` when the
    /// server was built without one (tests). The config admin routes read
    /// and rewrite through this context: file mode stays the source of truth
    /// exactly as before, and DB mode reads and writes the `config_versions`
    /// table instead.
    pub config: Option<Arc<ConfigContext>>,
    /// Serialises the whole config-apply sequence (hash check, boot-layer
    /// diff, validate, persist) across concurrent requests - shared by `PUT
    /// /admin/config` and every granular config endpoint (ADR 012, Task 8).
    /// Without it two racing applies (two operators, or a client retry racing
    /// its own original) could both pass the `If-Match` check against the
    /// same pre-apply hash and then interleave their writes, defeating the
    /// very lost-update guarantee `If-Match` exists to provide. A
    /// `tokio::sync::Mutex`, not `std::sync::Mutex`: the pipeline holds the
    /// guard across `.await` points (`ConfigSource::load`/`persist`,
    /// `ConfigContext::validate_document`), which would either deadlock the
    /// executor or require dropping and reacquiring the guard around every
    /// await if this were a std mutex. Never on the request path (admin-only),
    /// so holding it across awaits is not the blocking-runtime hazard it would
    /// be elsewhere. Always present (not gated behind a builder) so no
    /// construction site needs editing; the data behind it is `()` - only the
    /// mutual exclusion matters.
    pub config_apply_lock: Arc<tokio::sync::Mutex<()>>,
    /// Local token-estimation strategy (ADR 003). Default: the byte heuristic;
    /// `accurate` mode holds pre-built BPE encoders. Shared, never rebuilt on
    /// the request path: a config reload that changes `[tokenizer] mode`
    /// builds the new counter off it and swaps it in. Take a per-request
    /// snapshot via [`token_counter`](AppState::token_counter).
    pub token_counter: Arc<ArcSwap<TokenCounter>>,
    /// Outbound budget-webhook control surface (ADR 011); `Some` whenever auth
    /// is enabled, whether or not webhooks are currently on. The `/admin`
    /// webhook routes read and reconfigure the delivery pipeline through it.
    /// `None` = no auth, so no `/admin` surface either.
    pub webhooks: Option<Arc<crate::webhooks::WebhookController>>,
    /// Every group's team provider key pools (BYOK), rebuilt by the reloader
    /// from the store; empty until auth loads them.
    pub team_pools: Arc<crate::byok::TeamPools>,
    /// Tracks every open accounting record (background token recounts
    /// included), so a shutdown can wait for the last one to be settled
    /// before its final flush (ADR 030).
    pub open_accounting: tokio_util::task::TaskTracker,
}

impl AppState {
    /// Create application state. `tokens` and `latency` must be registered
    /// against `metrics` (see [`TokenMetrics::register`] and
    /// [`LatencyMetrics::register`]); auth, usage logging and pricing are
    /// attached with the builder methods below.
    #[must_use]
    pub fn new(
        metrics: Metrics,
        registry: Arc<Registry>,
        tokens: TokenMetrics,
        latency: LatencyMetrics,
    ) -> Self {
        // A second state on the same registry keeps counting, unexported.
        let decision_metrics =
            DecisionMetrics::register(&metrics).unwrap_or_else(|_| DecisionMetrics::detached());
        let image_rescale_metrics = ImageRescaleMetrics::register(&metrics)
            .unwrap_or_else(|_| ImageRescaleMetrics::detached());
        Self {
            metrics,
            registry,
            guards: StreamGuards::default(),
            tokens,
            latency,
            decision_metrics,
            image_rescale_metrics,
            auth: None,
            usage: None,
            pricing: Arc::new(ArcSwap::from_pointee(CostTable::default())),
            resilience: Arc::new(ResilienceRuntime::defaults()),
            health: Arc::new(ProviderHealth::default()),
            // Matches `config::default_body_limit()`; overridden via
            // `with_body_limit` once the real config is known (main.rs boot).
            body_limit: 10 * 1024 * 1024,
            max_embedding_inputs: crate::config::DEFAULT_MAX_EMBEDDING_INPUTS,
            ocr_remote_document_pages: crate::config::DEFAULT_OCR_REMOTE_DOCUMENT_PAGES,
            image_fetch: Arc::new(ArcSwap::from_pointee(ImageFetchPolicy::default())),
            image_rescale: Arc::new(ArcSwap::from_pointee(ImageRescale::default())),
            reload_trigger: None,
            config: None,
            config_apply_lock: Arc::new(tokio::sync::Mutex::new(())),
            token_counter: Arc::new(ArcSwap::from_pointee(TokenCounter::Heuristic)),
            webhooks: None,
            team_pools: Arc::new(crate::byok::TeamPools::default()),
            open_accounting: tokio_util::task::TaskTracker::new(),
        }
    }

    /// Attach the team key pools the reloader maintains (builder style).
    #[must_use]
    pub fn with_team_pools(mut self, pools: Arc<crate::byok::TeamPools>) -> Self {
        self.team_pools = pools;
        self
    }

    /// Attach the outbound-webhook controller (builder style).
    #[must_use]
    pub fn with_webhooks(mut self, webhooks: Arc<crate::webhooks::WebhookController>) -> Self {
        self.webhooks = Some(webhooks);
        self
    }

    /// Attach the token counter (builder style). Default is the byte heuristic.
    #[must_use]
    pub fn with_token_counter(mut self, token_counter: Arc<TokenCounter>) -> Self {
        self.token_counter = Arc::new(ArcSwap::new(token_counter));
        self
    }

    /// Share an existing token-counter cell (builder style), so the config
    /// reloader swaps the very counter this state serves requests with.
    #[must_use]
    pub fn with_token_counter_cell(mut self, cell: Arc<ArcSwap<TokenCounter>>) -> Self {
        self.token_counter = cell;
        self
    }

    /// The current token counter, snapshotted for one request.
    #[must_use]
    pub fn token_counter(&self) -> Arc<TokenCounter> {
        self.token_counter.load_full()
    }

    /// Attach the guarded image-fetch policy (builder style).
    #[must_use]
    pub fn with_image_fetch(mut self, policy: Arc<ImageFetchPolicy>) -> Self {
        self.image_fetch = Arc::new(ArcSwap::new(policy));
        self
    }

    /// Share an existing image-fetch policy cell (builder style), so the
    /// config reloader swaps the very policy this state serves requests with.
    #[must_use]
    pub fn with_image_fetch_cell(mut self, cell: Arc<ArcSwap<ImageFetchPolicy>>) -> Self {
        self.image_fetch = cell;
        self
    }

    /// Share an existing image-rescaling cell (builder style), so the config
    /// reloader swaps the very settings this state serves requests with.
    #[must_use]
    pub fn with_image_rescale_cell(mut self, cell: Arc<ArcSwap<ImageRescale>>) -> Self {
        self.image_rescale = cell;
        self
    }

    /// The current image-fetch policy, snapshotted for one request.
    #[must_use]
    pub fn image_fetch(&self) -> Arc<ImageFetchPolicy> {
        self.image_fetch.load_full()
    }

    /// Attach the hot-reload trigger (builder style) so the admin API can
    /// request a reload after a provider-key rotation.
    #[must_use]
    pub fn with_reload_trigger(mut self, trigger: Arc<tokio::sync::Notify>) -> Self {
        self.reload_trigger = Some(trigger);
        self
    }

    /// Set the config context the config admin routes and the hot reloader
    /// read and rewrite through (builder style).
    #[must_use]
    pub fn with_config_context(mut self, ctx: Arc<ConfigContext>) -> Self {
        self.config = Some(ctx);
        self
    }

    /// Attach the resilience runtime (builder style).
    #[must_use]
    pub fn with_resilience(mut self, resilience: Arc<ResilienceRuntime>) -> Self {
        self.resilience = resilience;
        self
    }

    /// Attach the provider-health registry (builder style).
    #[must_use]
    pub fn with_health(mut self, health: Arc<ProviderHealth>) -> Self {
        self.health = health;
        self
    }

    /// Set the request body-size limit surfaced in `LM-1002`.
    #[must_use]
    pub fn with_body_limit(mut self, body_limit: usize) -> Self {
        self.body_limit = body_limit;
        self
    }

    /// Set the most inputs one embeddings request may carry.
    #[must_use]
    pub fn with_max_embedding_inputs(mut self, max: usize) -> Self {
        self.max_embedding_inputs = max;
        self
    }

    /// Set the pages reserved for a remote OCR document of unknown length.
    #[must_use]
    pub fn with_ocr_remote_document_pages(mut self, pages: u32) -> Self {
        self.ocr_remote_document_pages = pages;
        self
    }

    /// Replace the stream guard timings (builder style).
    #[must_use]
    pub fn with_guards(mut self, guards: StreamGuards) -> Self {
        self.guards = guards;
        self
    }

    /// Attach the virtual-key auth runtime (builder style).
    #[must_use]
    pub fn with_auth(mut self, auth: Arc<AuthRuntime>) -> Self {
        self.auth = Some(auth);
        self
    }

    /// Attach the usage-log channel (builder style).
    #[must_use]
    pub fn with_usage(mut self, usage: UsageLogger) -> Self {
        self.usage = Some(usage);
        self
    }

    /// Attach the per-model price table (builder style).
    #[must_use]
    pub fn with_pricing(mut self, pricing: CostTable) -> Self {
        self.pricing = Arc::new(ArcSwap::from_pointee(pricing));
        self
    }

    /// Attach a shared price-table cell (builder style) - used when the hot
    /// reloader must swap the same cell the handlers read (DEBT-1).
    #[must_use]
    pub fn with_pricing_cell(mut self, pricing: Arc<ArcSwap<CostTable>>) -> Self {
        self.pricing = pricing;
        self
    }

    /// A consistent per-request snapshot of the price table. Taken once per
    /// request so a mid-request hot reload can't change prices between the
    /// pre-call estimate and the post-call settlement.
    #[must_use]
    pub fn pricing(&self) -> Arc<CostTable> {
        self.pricing.load_full()
    }
}
