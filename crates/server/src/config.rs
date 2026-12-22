//! Configuration loading and validation.
//!
//! Config comes from a TOML file, overlaid with `LUMEN_*` environment
//! variables (nested keys use `__`, e.g. `LUMEN_SERVER__PORT=9090`).
//!
//! # Secrets
//! API keys are NEVER stored in this config - only the *name* of the
//! environment variable that holds each key (`api_key_env = "OPENAI_API_KEY"`).
//! The actual secret is read from the environment at provider-construction
//! time, so deriving `Debug` on these structs cannot leak a key.

use figment::{
    providers::{Env, Format, Toml},
    Figment,
};
use lumen_auth::events::SettingsOrigin;
use lumen_core::{Capability, OcrPrompt, ReleaseDate};
use lumen_providers::ocr_chat::{ChatOcrConfig, DEFAULT_OCR_MAX_TOKENS, MAX_OCR_MAX_TOKENS};
use lumen_providers::{ModelSpec, ProviderKind, ProviderSpec};
use lumen_telemetry::logging::LogFormat;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::time::Duration;

/// Top-level gateway configuration.
///
/// Every field belongs to exactly one of two layers (ADR 012): the
/// restart-only **boot layer** (`[server]`, log format, `[telemetry]`,
/// `auth.enabled` / `auth.db_path`, the three usage-log channel knobs,
/// `[usage_events]` (ADR 015: the outbox sender is wired at startup) and
/// `config_source` itself - see [`BootView`]) or the hot-reloadable
/// **dynamic layer** (everything else). The classification is
/// exhaustive and pinned by a test (`every_config_field_is_classified_boot_or_dynamic`
/// in this module's `#[cfg(test)]`): a new top-level field must be added to
/// [`BootView`] and the key classifier behind [`ensure_boot_only`] /
/// [`ensure_dynamic_only`] (if boot) or left out of both (if dynamic), or
/// that test fails. A new `[server]` or `[telemetry]` field needs nothing:
/// both tables are wholly boot-layer and [`boot_layer_diff`] compares them
/// field by field.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// HTTP server settings. Boot layer.
    #[serde(default)]
    pub server: ServerConfig,
    /// Configured upstream providers. Dynamic layer.
    #[serde(default)]
    pub providers: Vec<ProviderConfig>,
    /// Virtual models (ADR 014): public ids carrying routing logic (fallback,
    /// split, switch, presets, decisions rerank remap) over the foundation
    /// models. Dynamic layer.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub virtual_models: Vec<lumen_router::virtual_models::VirtualModelConfig>,
    /// Log output format. Boot layer.
    #[serde(default)]
    pub log_format: LogFormatConfig,
    /// Virtual keys, budgets and usage logging (M5). Disabled by default.
    /// `enabled`, `db_path` and the three usage-log channel knobs
    /// (`usage_channel_capacity`, `usage_batch_max`, `usage_flush_ms`) are
    /// boot layer: a database connection and a bounded channel cannot be
    /// swapped without a restart. `flush_interval_ms` and `retention_days`
    /// are dynamic.
    #[serde(default)]
    pub auth: AuthConfig,
    /// Telemetry knobs (metadata label allowlist, ADR 002). Boot layer: the
    /// allowlist becomes the Prometheus label set, fixed when the metrics are
    /// registered at startup.
    #[serde(default)]
    pub telemetry: TelemetryConfig,
    /// Resilience knobs: retries, circuit breaker, timeouts, health checks (M6).
    /// Dynamic layer.
    #[serde(default)]
    pub resilience: ResilienceConfig,
    /// Guarded server-side image fetching for multimodal embeddings (M9).
    /// Dynamic layer.
    #[serde(default)]
    pub image_fetch: ImageFetchConfig,
    /// Rescaling of inline images before they are sent to a model (ADR 031).
    /// Off by default. Dynamic layer.
    #[serde(default)]
    pub image_rescale: ImageRescaleConfig,
    /// Local token-estimation strategy (ADR 003). Default: the byte
    /// heuristic. Dynamic layer.
    #[serde(default)]
    pub tokenizer: TokenizerConfig,
    /// Outbound webhooks for budget events (ADR 011). Absent by default:
    /// with no `[webhooks]` block the gateway makes no outbound call to
    /// anything but the configured providers. Dynamic layer.
    #[serde(default)]
    pub webhooks: Option<WebhooksConfig>,
    /// Billing usage events for a control plane (ADR 015). Absent by default.
    /// Boot layer: the outbox sender is wired at startup.
    #[serde(default)]
    pub usage_events: Option<UsageEventsConfig>,
    /// Where the dynamic config document lives (ADR 012): the file this
    /// process booted from (`"file"`, the default) or a database-backed
    /// source with a granular admin API (`"db"`, which requires
    /// `auth.enabled = true`). Boot layer: changing it needs a restart.
    #[serde(default)]
    pub config_source: ConfigSourceKind,
}

/// Where the dynamic config document lives (ADR 012 §1). Chosen at boot by
/// the `config_source` key; switching modes is a restart-time decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigSourceKind {
    /// The dynamic document lives in the boot TOML file itself (today's only
    /// mode): `PUT /admin/config` writes it back atomically and the file
    /// watcher hot-reloads on external edits.
    #[default]
    File,
    /// The dynamic document lives in the `config_versions` table of the auth
    /// database. Requires `auth.enabled = true`; the boot TOML may then hold
    /// only boot-layer keys (see [`ensure_boot_only`]).
    Db,
}

/// Outbound webhooks for key and group budget events (ADR 011).
///
/// The type itself lives in [`lumen_auth::events`] because four surfaces
/// share it: this `[webhooks]` block, the `PUT /admin/webhooks` request body,
/// the `webhook_config` database row, and the delivery pipeline built from any
/// of them. A field can therefore never mean one thing in a file and another
/// over the wire.
///
/// Strictly opt-in: the whole section is absent by default, and absent means
/// the gateway calls nothing but its providers (sovereignty pillar). When it
/// is present the gateway POSTs accounting facts (ids, names, budget figures)
/// to `url`; never a plaintext key, never request metadata, never prompt or
/// response content.
///
/// Settings written through `PUT /admin/webhooks` are stored in the database
/// and **win** over this block, so a runtime change is not undone by the next
/// reload (ADR 011 amendment §2). Every field is editable at runtime.
pub use lumen_auth::events::WebhookSettings as WebhooksConfig;

/// Billing usage events pushed to the Meilisearch Lab (ADR 015, platform
/// contract v2). Absent by default: with no `[usage_events]` block and no
/// `LAB_URL` / `LAB_INSTANCE_ID` in the environment the gateway writes no
/// outbox row and makes no call to the Lab. Boot layer.
///
/// The three env vars `LAB_URL`, `LAB_INSTANCE_ID` and `LAB_INSTANCE_SECRET`
/// (the same names Scrapix and glutony read) are first class: `LAB_URL` and
/// `LAB_INSTANCE_ID` overlay `url` and `instance_id` (see [`apply_lab_env`]),
/// and `LAB_INSTANCE_SECRET` is the default `secret_env`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct UsageEventsConfig {
    /// The Lab's base URL (`LAB_URL`); events go to `{url}/internal/events`.
    /// `https`, or `http` to a loopback or private address only.
    pub url: String,
    /// This deployment's Lab instance id (`LAB_INSTANCE_ID`), a UUID minted
    /// by the Lab. Required once the environment overlay has run.
    #[serde(default)]
    pub instance_id: Option<String>,
    /// Env var holding the instance secret (never the secret itself).
    #[serde(default = "default_secret_env")]
    pub secret_env: String,
    /// Deprecated alias of `secret_env` (the ADR 015 name). When set it
    /// wins, and boot logs a warning naming the replacement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signing_key_env: Option<String>,
    /// Optional gateway label for the boot log (`[A-Za-z0-9._-]`, 1 to 64
    /// chars). Events no longer carry it: the Lab knows the instance from
    /// `X-Lab-Instance-Id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Events per delivery request, 1 to [`USAGE_EVENTS_MAX_BATCH`] (500).
    #[serde(default = "default_usage_events_batch_size")]
    pub batch_size: usize,
    /// Per-request timeout, 100 to 60000 ms.
    #[serde(default = "default_usage_events_timeout_ms")]
    pub timeout_ms: u64,
}

fn default_secret_env() -> String {
    "LAB_INSTANCE_SECRET".to_owned()
}

/// The Lab accepts at most 500 events per `POST /internal/events` and
/// answers a larger batch with a 400 for the whole batch (platform contract
/// v2 section 4). A non-2xx never acknowledges anything, so a bigger batch
/// would be retried forever: config load refuses it.
pub const USAGE_EVENTS_MAX_BATCH: usize = 500;

const fn default_usage_events_batch_size() -> usize {
    USAGE_EVENTS_MAX_BATCH
}

const fn default_usage_events_timeout_ms() -> u64 {
    5_000
}

impl UsageEventsConfig {
    /// The delivery endpoint.
    #[must_use]
    pub fn events_url(&self) -> String {
        format!("{}/internal/events", self.url.trim_end_matches('/'))
    }

    /// The self-description endpoint (spec section 3.6).
    #[must_use]
    pub fn instances_me_url(&self) -> String {
        format!("{}/internal/instances/me", self.url.trim_end_matches('/'))
    }

    /// The env var that holds the instance secret: the deprecated
    /// `signing_key_env` when set, else `secret_env`.
    #[must_use]
    pub fn secret_env_name(&self) -> &str {
        self.signing_key_env.as_deref().unwrap_or(&self.secret_env)
    }

    /// The label for log lines: `source`, else the instance id.
    #[must_use]
    pub fn source_label(&self) -> &str {
        self.source
            .as_deref()
            .or(self.instance_id.as_deref())
            .unwrap_or_default()
    }

    fn validate(&self) -> Result<(), String> {
        // `LAB_INSTANCE_ID` alone creates the block with an empty url (see
        // [`apply_lab_env`]): name the missing variable, not a parse error.
        if self.url.trim().is_empty() {
            return Err(
                "usage_events.url (or the LAB_URL env var) is required: the Lab base URL"
                    .to_owned(),
            );
        }
        let url = reqwest::Url::parse(&self.url)
            .map_err(|e| format!("usage_events.url is not a valid URL: {e}"))?;
        // Credentials in the URL would reach logs and `Debug` (the URL is
        // logged on a failed delivery), and a query or a fragment would end
        // up before the `/internal/events` suffix. The URL is never echoed.
        if !url.username().is_empty() || url.password().is_some() {
            return Err(
                "usage_events.url must not carry credentials (user or password); \
                 authenticity comes from the signing secret"
                    .to_owned(),
            );
        }
        if url.query().is_some() || url.fragment().is_some() {
            return Err("usage_events.url must not have a query or a fragment".to_owned());
        }
        let private_host = match url.host_str() {
            Some("localhost") => true,
            Some(h) => h
                .trim_matches(|c| c == '[' || c == ']')
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| match ip {
                    std::net::IpAddr::V4(v4) => v4.is_loopback() || v4.is_private(),
                    std::net::IpAddr::V6(v6) => v6.is_loopback(),
                }),
            None => false,
        };
        match url.scheme() {
            "https" => {}
            "http" if private_host => {}
            _ => {
                return Err(
                    "usage_events.url must be https (plain http only to a loopback or \
                            private address)"
                        .to_owned(),
                )
            }
        }
        let Some(instance_id) = self.instance_id.as_deref() else {
            return Err(
                "usage_events.instance_id (or the LAB_INSTANCE_ID env var) is required: the \
                 Lab instance UUID this gateway reports as"
                    .to_owned(),
            );
        };
        if !lumen_auth::billing::is_uuid(instance_id) {
            return Err(
                "usage_events.instance_id (LAB_INSTANCE_ID) must be the Lab instance UUID"
                    .to_owned(),
            );
        }
        let env_name_ok = |name: &str| !name.trim().is_empty() && name.trim() == name;
        if !env_name_ok(&self.secret_env) {
            return Err(
                "usage_events.secret_env must be a non-blank env var name with no \
                 surrounding whitespace"
                    .to_owned(),
            );
        }
        if self
            .signing_key_env
            .as_deref()
            .is_some_and(|n| !env_name_ok(n))
        {
            return Err(
                "usage_events.signing_key_env (deprecated alias of secret_env) must be a \
                 non-blank env var name with no surrounding whitespace"
                    .to_owned(),
            );
        }
        if let Some(source) = &self.source {
            let source_ok = (1..=64).contains(&source.len())
                && source
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
            if !source_ok {
                return Err(
                    "usage_events.source must be 1 to 64 characters of [A-Za-z0-9._-]".to_owned(),
                );
            }
        }
        if !(1..=USAGE_EVENTS_MAX_BATCH).contains(&self.batch_size) {
            return Err(format!(
                "usage_events.batch_size must be between 1 and {USAGE_EVENTS_MAX_BATCH} (the Lab \
                 refuses a larger batch as a whole)"
            ));
        }
        if !(100..=60_000).contains(&self.timeout_ms) {
            return Err("usage_events.timeout_ms must be between 100 and 60000".to_owned());
        }
        Ok(())
    }
}

/// Opt-in accurate tokenizer (ADR 003). The estimation fallback (used only when
/// an upstream reports no usage) defaults to the cheap byte heuristic; set
/// `mode = "accurate"` for exact per-model BPE counting off the hot path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TokenizerConfig {
    /// Which local estimation strategy to use.
    #[serde(default)]
    pub mode: TokenizerMode,
}

/// Local token-estimation strategy for the ADR 003 fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TokenizerMode {
    /// The cheap ~4-bytes-per-token heuristic: zero cost, hot-path-safe.
    #[default]
    Heuristic,
    /// Exact per-model BPE (tiktoken) for OpenAI-family models, heuristic
    /// fallback for the rest. Runs on the blocking pool via `spawn_blocking`.
    Accurate,
}

/// Retries, circuit breaker, timeouts and background health checks (M6).
///
/// `first_token` is not here - it stays [`ServerConfig::first_token_timeout_ms`]
/// (its M4 home) and can be overridden per provider. `connect` here is the
/// default connect timeout for the shared, pooled HTTP client; a provider may
/// override it with `connect_timeout_ms`, which gives that provider its own
/// client (ADR 005, 2026-07-15 amendment).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ResilienceConfig {
    /// Total attempts per provider, including the first (`1` disables retries).
    #[serde(default = "default_retry_max_attempts")]
    pub retry_max_attempts: u32,
    /// Base backoff delay in ms (pre-jitter wait after the first failure).
    #[serde(default = "default_retry_base_ms")]
    pub retry_base_ms: u64,
    /// Ceiling on the exponential backoff term in ms.
    #[serde(default = "default_retry_max_ms")]
    pub retry_max_ms: u64,
    /// Longest upstream wait hint honoured, in ms (ADR 021): a 429/503
    /// `Retry-After` or a loading `estimated_time` asking for more is not
    /// waited for; the error is returned (or failed over) at once.
    #[serde(default = "default_retry_after_max_ms")]
    pub retry_after_max_ms: u64,
    /// Consecutive provider-fault failures that trip a circuit open.
    #[serde(default = "default_circuit_failure_threshold")]
    pub circuit_failure_threshold: u32,
    /// How long a circuit stays open before a half-open probe, in ms.
    #[serde(default = "default_circuit_cooldown_ms")]
    pub circuit_cooldown_ms: u64,
    /// Connection-establishment timeout in ms (client-wide).
    #[serde(default = "default_connect_timeout_ms")]
    pub connect_timeout_ms: u64,
    /// Overall per-request timeout in ms (all retries + fallbacks together).
    #[serde(default = "default_total_timeout_ms")]
    pub total_timeout_ms: u64,
    /// Enable the background provider health-check probe (default off).
    #[serde(default)]
    pub health_check_enabled: bool,
    /// How often the health-check probe runs, in ms.
    #[serde(default = "default_health_check_interval_ms")]
    pub health_check_interval_ms: u64,
}

impl Default for ResilienceConfig {
    fn default() -> Self {
        Self {
            retry_max_attempts: default_retry_max_attempts(),
            retry_base_ms: default_retry_base_ms(),
            retry_max_ms: default_retry_max_ms(),
            retry_after_max_ms: default_retry_after_max_ms(),
            circuit_failure_threshold: default_circuit_failure_threshold(),
            circuit_cooldown_ms: default_circuit_cooldown_ms(),
            connect_timeout_ms: default_connect_timeout_ms(),
            total_timeout_ms: default_total_timeout_ms(),
            health_check_enabled: false,
            health_check_interval_ms: default_health_check_interval_ms(),
        }
    }
}

impl ResilienceConfig {
    /// Validate the knobs: everything that must be non-zero (M6 §6.1/6.3/6.4).
    fn validate(&self, path_label: &str) -> Result<(), ConfigError> {
        let err = |message: String| ConfigError::Validation {
            path: path_label.to_owned(),
            message,
        };
        let checks: [(&str, u64); 8] = [
            (
                "resilience.retry_max_attempts",
                u64::from(self.retry_max_attempts),
            ),
            ("resilience.retry_base_ms", self.retry_base_ms),
            ("resilience.retry_max_ms", self.retry_max_ms),
            ("resilience.retry_after_max_ms", self.retry_after_max_ms),
            (
                "resilience.circuit_failure_threshold",
                u64::from(self.circuit_failure_threshold),
            ),
            ("resilience.circuit_cooldown_ms", self.circuit_cooldown_ms),
            ("resilience.connect_timeout_ms", self.connect_timeout_ms),
            ("resilience.total_timeout_ms", self.total_timeout_ms),
        ];
        for (field, value) in checks {
            if value == 0 {
                return Err(err(format!("{field} must not be 0")));
            }
        }
        if self.health_check_enabled && self.health_check_interval_ms == 0 {
            return Err(err(
                "resilience.health_check_interval_ms must not be 0 when health checks are enabled"
                    .to_owned(),
            ));
        }
        Ok(())
    }
}

/// Virtual-key auth, hard budgets and usage logging (M5).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AuthConfig {
    /// Master switch. When `false` (default) the gateway is open: no key
    /// checks, no budgets, no usage database.
    #[serde(default)]
    pub enabled: bool,
    /// SQLite database path (created if missing).
    #[serde(default = "default_db_path")]
    pub db_path: String,
    /// How often in-memory budget counters are flushed to the DB, in
    /// milliseconds. A crash loses at most this much *accounting*; it can
    /// never allow a budget overrun (enforcement is in memory).
    #[serde(default = "default_flush_interval_ms")]
    pub flush_interval_ms: u64,
    /// Bounded usage-log channel capacity. Boot layer (restart-only).
    #[serde(default = "default_usage_channel_capacity")]
    pub usage_channel_capacity: usize,
    /// Usage-log batch size that triggers an immediate write. Boot layer
    /// (restart-only).
    #[serde(default = "default_usage_batch_max")]
    pub usage_batch_max: usize,
    /// Maximum time a pending usage batch waits before being written, ms.
    /// Boot layer (restart-only).
    #[serde(default = "default_usage_flush_ms")]
    pub usage_flush_ms: u64,
    /// Usage-log retention in days (purged by a background task).
    #[serde(default = "default_retention_days")]
    pub retention_days: u32,
}

impl AuthConfig {
    /// The sqlx connection URL for [`db_path`](Self::db_path).
    #[must_use]
    pub fn db_url(&self) -> String {
        format!("sqlite://{}", self.db_path)
    }
}

impl Default for AuthConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            db_path: default_db_path(),
            flush_interval_ms: default_flush_interval_ms(),
            usage_channel_capacity: default_usage_channel_capacity(),
            usage_batch_max: default_usage_batch_max(),
            usage_flush_ms: default_usage_flush_ms(),
            retention_days: default_retention_days(),
        }
    }
}

/// The two hot-reloadable `[auth]` knobs: `flush_interval_ms` and
/// `retention_days`, which the background tasks read live on every tick.
/// Every other [`AuthConfig`] field is boot layer (`enabled`, `db_path`, and
/// the usage-log channel's `usage_channel_capacity`, `usage_batch_max`,
/// `usage_flush_ms`, all fixed at startup) and so is absent from this type
/// entirely - `deny_unknown_fields` rejects a `PUT /admin/config/auth` body
/// naming any of them, rather than accepting a value that would not apply.
/// Used only as the request/response shape for that granular endpoint; the
/// document itself still stores these fields inside the single `[auth]`
/// table (see [`crate::config_edit::replace_auth_knobs`], which grafts a
/// write from this type into that table without touching the other keys).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AuthDynamicKnobs {
    /// See [`AuthConfig::flush_interval_ms`].
    #[serde(default = "default_flush_interval_ms")]
    pub flush_interval_ms: u64,
    /// See [`AuthConfig::retention_days`].
    #[serde(default = "default_retention_days")]
    pub retention_days: u32,
}

impl From<&AuthConfig> for AuthDynamicKnobs {
    fn from(auth: &AuthConfig) -> Self {
        Self {
            flush_interval_ms: auth.flush_interval_ms,
            retention_days: auth.retention_days,
        }
    }
}

/// Telemetry configuration (ADR 002).
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TelemetryConfig {
    /// Metadata keys allowed to become Prometheus labels. Default empty:
    /// client metadata NEVER creates time series unless the operator opts a
    /// key in here (cardinality stays operator-bounded).
    #[serde(default)]
    pub metadata_labels: Vec<String>,
}

/// Base label names already used by the token counters - an allowlisted
/// metadata key may not shadow them.
const RESERVED_LABELS: [&str; 5] = ["capability", "model", "provider", "direction", "estimated"];

impl TelemetryConfig {
    /// ADR 002: the allowlist is the ONLY thing that turns metadata into
    /// metric labels, so it must produce valid, non-colliding label names.
    fn validate(&self, path_label: &str) -> Result<(), ConfigError> {
        let err = |message: String| ConfigError::Validation {
            path: path_label.to_owned(),
            message,
        };
        if self.metadata_labels.len() > 16 {
            return Err(err(
                "telemetry.metadata_labels: at most 16 entries".to_owned()
            ));
        }
        let mut seen_labels = HashSet::new();
        for label in &self.metadata_labels {
            if !is_valid_label_name(label) {
                return Err(err(format!(
                    "telemetry.metadata_labels: '{label}' is not a valid Prometheus label \
                     name ([a-zA-Z_][a-zA-Z0-9_]*)"
                )));
            }
            if RESERVED_LABELS.contains(&label.as_str()) {
                return Err(err(format!(
                    "telemetry.metadata_labels: '{label}' collides with a built-in label"
                )));
            }
            if !seen_labels.insert(label.as_str()) {
                return Err(err(format!(
                    "telemetry.metadata_labels: duplicate entry '{label}'"
                )));
            }
        }
        Ok(())
    }
}

/// HTTP server settings.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ServerConfig {
    /// Bind address. Defaults to `127.0.0.1`.
    #[serde(default = "default_host")]
    pub host: String,
    /// Bind port. Defaults to `8080`.
    #[serde(default = "default_port")]
    pub port: u16,
    /// Maximum request body size in bytes. Defaults to 10 MiB.
    #[serde(default = "default_body_limit")]
    pub body_limit: usize,
    /// Most inputs one `/v1/embeddings` request may carry, whatever the
    /// provider's own batch size. Defaults to 2048 (OpenAI's limit).
    #[serde(default = "default_max_embedding_inputs")]
    pub max_embedding_inputs: usize,
    /// Pages reserved against a budget for a remote `/v1/ocr` document whose
    /// request names no `pages`: its length is unknown until it is processed.
    /// Defaults to 50.
    #[serde(default = "default_ocr_remote_document_pages")]
    pub ocr_remote_document_pages: u32,
    /// How long to wait for the upstream's first sign of life before failing
    /// with LM-3011 (504), in milliseconds. Streaming: time to the first SSE
    /// frame; non-streaming: the whole upstream call. Defaults to 30 000.
    #[serde(default = "default_first_token_timeout_ms")]
    pub first_token_timeout_ms: u64,
    /// Idle interval after which a `: ping` SSE comment is sent on silent
    /// streams (keep-alive for proxies), in milliseconds. Defaults to 15 000.
    #[serde(default = "default_sse_heartbeat_ms")]
    pub sse_heartbeat_ms: u64,
    /// How long a chat stream that has started may go without a byte from the
    /// upstream before the gateway ends it with an LM-3005 error frame.
    /// Defaults to 300 000 (five minutes).
    #[serde(default = "default_stream_idle_timeout_ms")]
    pub stream_idle_timeout_ms: u64,
}

/// Guarded server-side image fetching for multimodal embeddings (M9).
///
/// Off by default. When enabled, remote `http(s)` image URLs in an embeddings
/// request are fetched under SSRF/resource guards and inlined as `data:` URIs.
/// The private-IP block is always on and has no config knob.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ImageFetchConfig {
    /// Master switch. `false` → a remote image URL is rejected with `LM-2005`.
    #[serde(default)]
    pub enabled: bool,
    /// Maximum bytes downloaded per image.
    #[serde(default = "default_image_max_bytes")]
    pub max_bytes: u64,
    /// Maximum bytes downloaded for all the images of one request. Raised to
    /// `max_bytes` when lower.
    #[serde(default = "default_image_max_total_bytes")]
    pub max_total_bytes: u64,
    /// Per-fetch timeout in milliseconds.
    #[serde(default = "default_image_timeout_ms")]
    pub timeout_ms: u64,
    /// Permitted URL schemes. Defaults to `["https"]`.
    #[serde(default = "default_image_schemes")]
    pub allowed_schemes: Vec<String>,
    /// Permitted hosts (exact, or `.suffix` for a domain + subdomains). Empty =
    /// any public host.
    #[serde(default)]
    pub allowed_hosts: Vec<String>,
    /// Permitted URL prefixes. Empty = no prefix restriction.
    #[serde(default)]
    pub allowed_url_prefixes: Vec<String>,
}

impl Default for ImageFetchConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_bytes: default_image_max_bytes(),
            max_total_bytes: default_image_max_total_bytes(),
            timeout_ms: default_image_timeout_ms(),
            allowed_schemes: default_image_schemes(),
            allowed_hosts: Vec::new(),
            allowed_url_prefixes: Vec::new(),
        }
    }
}

impl ImageFetchConfig {
    /// Build the runtime policy. `allow_private_ips` is hard-wired to `false`:
    /// the private-IP SSRF block is never configurable.
    #[must_use]
    pub fn to_policy(&self) -> lumen_providers::image_fetch::ImageFetchPolicy {
        lumen_providers::image_fetch::ImageFetchPolicy {
            enabled: self.enabled,
            max_bytes: self.max_bytes,
            // One image within its own limit always fits.
            max_total_bytes: self.max_total_bytes.max(self.max_bytes),
            timeout: std::time::Duration::from_millis(self.timeout_ms),
            allowed_schemes: self.allowed_schemes.clone(),
            allowed_hosts: self.allowed_hosts.clone(),
            allowed_url_prefixes: self.allowed_url_prefixes.clone(),
            allow_private_ips: false,
        }
    }

    /// Whether fetching is enabled with no host/prefix allowlist - worth a
    /// startup warning (only the scheme and private-IP guards then apply).
    #[must_use]
    pub fn is_unrestricted(&self) -> bool {
        self.enabled && self.allowed_hosts.is_empty() && self.allowed_url_prefixes.is_empty()
    }
}

/// Rescaling of inline images before they are sent to a model (ADR 031).
///
/// Off by default. While it is off, `image_max_side` on a model has no effect
/// and images are forwarded as received.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ImageRescaleConfig {
    /// Master switch.
    #[serde(default)]
    pub enabled: bool,
    /// Most pixels of one image. A larger one is forwarded as received.
    #[serde(default = "default_rescale_max_pixels")]
    pub max_pixels: u64,
    /// Most pixels decoded for one request. Raised to `max_pixels` when
    /// lower.
    #[serde(default = "default_rescale_max_total_pixels")]
    pub max_total_pixels: u64,
    /// Most memory, in bytes, used by all the images being decoded at one
    /// time in the process. At least 16 MiB.
    #[serde(default = "default_rescale_max_memory_bytes")]
    pub max_memory_bytes: u64,
}

impl Default for ImageRescaleConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_pixels: default_rescale_max_pixels(),
            max_total_pixels: default_rescale_max_total_pixels(),
            max_memory_bytes: default_rescale_max_memory_bytes(),
        }
    }
}

impl ImageRescaleConfig {
    /// The runtime bounds.
    #[must_use]
    pub fn limits(&self) -> lumen_providers::image_rescale::RescaleLimits {
        lumen_providers::image_rescale::RescaleLimits {
            max_pixels: self.max_pixels,
            max_total_pixels: self.max_total_pixels.max(self.max_pixels),
            max_memory_bytes: self.max_memory_bytes,
        }
    }

    fn validate(&self, err: &impl Fn(String) -> ConfigError) -> Result<(), ConfigError> {
        if self.max_pixels == 0 {
            return Err(err("image_rescale.max_pixels must be at least 1".to_owned()));
        }
        if self.max_memory_bytes < MIN_RESCALE_MEMORY_BYTES {
            return Err(err(format!(
                "image_rescale.max_memory_bytes must be at least {MIN_RESCALE_MEMORY_BYTES}"
            )));
        }
        Ok(())
    }
}

/// Least `image_rescale.max_memory_bytes`: what a small photo needs.
const MIN_RESCALE_MEMORY_BYTES: u64 = 16 * 1024 * 1024;

/// A single upstream provider and the models it serves.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderConfig {
    /// Unique, user-chosen name for this provider instance.
    pub name: String,
    /// Which built-in provider implementation backs it.
    pub kind: ProviderKind,
    /// Name of the env var holding the API key (never the key itself).
    /// Optional for keyless local providers (Ollama, TEI).
    #[serde(default)]
    pub api_key_env: Option<String>,
    /// Override the provider's default base URL (required for self-hosted).
    #[serde(default)]
    pub base_url: Option<String>,
    /// Azure OpenAI `api-version` (the `azure` kind only; setting it on any
    /// other kind is a boot-time validation error). Takes precedence over an
    /// `?api-version=...` query string on `base_url` (kept for back-compat),
    /// which takes precedence over the built-in default (issue #65).
    #[serde(default)]
    pub api_version: Option<String>,
    /// `typesafe` kind only: the decisions endpoint path appended to
    /// `base_url` (default `/v1/systemone`), for TypeSafe-format vendors
    /// (ADR 017). Must start with `/`.
    #[serde(default)]
    pub decisions_path: Option<String>,
    /// `typesafe` kind only: forward unknown top-level request fields
    /// (default `true`); set `false` for vendors that reject them.
    #[serde(default)]
    pub forward_unknown_fields: Option<bool>,
    /// Per-provider first-token timeout override in ms (else the global
    /// [`ServerConfig::first_token_timeout_ms`]).
    #[serde(default)]
    pub first_token_timeout_ms: Option<u64>,
    /// Per-provider total timeout override in ms (else the global
    /// [`ResilienceConfig::total_timeout_ms`]).
    #[serde(default)]
    pub total_timeout_ms: Option<u64>,
    /// Reject requests that set an unsupported-but-meaningful field instead of
    /// silently dropping it: strict returns a 400 (`LM-1001`); lenient (the
    /// default) drops the field with a debug log. Honored by Ollama for
    /// `dimensions` (issue #25) and by the translated chat providers
    /// (`anthropic`, `google`, `vertex_ai`, `bedrock`, `cohere`) for OpenAI
    /// chat fields their upstream schema cannot express - e.g.
    /// `response_format`/`seed`/`logprobs` on Anthropic (issue #72). See
    /// `docs/providers.md` for the per-provider field matrix.
    #[serde(default)]
    pub strict: bool,
    /// Per-provider connection-establishment timeout override in ms (else the
    /// global [`ResilienceConfig::connect_timeout_ms`]). Setting it gives this
    /// provider its OWN HTTP client, so it no longer shares the process-wide
    /// connection pool (ADR 005, 2026-07-15 amendment): a deliberate trade-off
    /// for an upstream that needs a tighter or looser connect deadline than the
    /// rest.
    #[serde(default)]
    pub connect_timeout_ms: Option<u64>,
    /// Per-provider retry override (ADR 021): total attempts incl. the first
    /// (else [`ResilienceConfig::retry_max_attempts`]). A scale-to-zero
    /// endpoint that answers 503 while it wakes up can be given more
    /// attempts than the rest.
    #[serde(default)]
    pub retry_max_attempts: Option<u32>,
    /// Per-provider base backoff in ms (else [`ResilienceConfig::retry_base_ms`]).
    #[serde(default)]
    pub retry_base_ms: Option<u64>,
    /// Per-provider backoff ceiling in ms (else [`ResilienceConfig::retry_max_ms`]).
    #[serde(default)]
    pub retry_max_ms: Option<u64>,
    /// Per-provider cap on an upstream wait hint in ms (else
    /// [`ResilienceConfig::retry_after_max_ms`]).
    #[serde(default)]
    pub retry_after_max_ms: Option<u64>,
    /// Models this provider exposes.
    #[serde(default)]
    pub models: Vec<ModelConfig>,
}

/// A model exposed by the gateway, mapped to an upstream model id.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ModelConfig {
    /// The model id clients use (owned entirely by the operator).
    pub id: String,
    /// The upstream model id to send. Defaults to `id` when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_id: Option<String>,
    /// Capabilities this model serves.
    pub capabilities: Vec<Capability>,
    /// Modalities this model accepts as input. Defaults to `["text"]`; add
    /// `"image"` to allow image content parts on chat (vision) and embeddings.
    /// Unknown modalities parse but are ignored in this release.
    #[serde(default = "default_modalities")]
    pub modalities: Vec<String>,
    /// Price per **million input tokens**, USD (M5 cost counting).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_per_1m_input: Option<f64>,
    /// Price per **million input tokens read from the provider's prompt
    /// cache**, USD (ADR 003 amendment). Unset: the input price, so cached
    /// input is charged like any other input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_per_1m_cached_input: Option<f64>,
    /// Price per **million input tokens written to the provider's prompt
    /// cache** (Anthropic cache creation), USD. Unset: the input price.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_per_1m_cache_write: Option<f64>,
    /// Price per **million output tokens**, USD.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_per_1m_output: Option<f64>,
    /// Price per **million output tokens of a `/v1/decisions` call**, USD.
    /// Unset: decision output is free, whatever `cost_per_1m_output` says,
    /// because decision models bill their input only. Set apart from the
    /// output price so one model can serve both chat and decisions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_per_1m_decision_output: Option<f64>,
    /// Price per **million image input tokens** of an image call (the input
    /// images of an edit), USD, for vendors that price them apart from text.
    /// Unset: the input price.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_per_1m_image_input: Option<f64>,
    /// Price per **thousand rerank searches**, USD.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_per_1k_searches: Option<f64>,
    /// Price per **generated image**, USD (ADR 024), for vendors that bill
    /// image generation per image and not per token. Added to the token cost.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_per_image: Option<f64>,
    /// Price per generated image by requested size (`"4K"`, `"1024x1536"`),
    /// USD, for vendors whose price follows the resolution. Needs
    /// `cost_per_image`, the price of a request that names no size. Once
    /// set, a size it does not price is refused (`LM-1001`) before any
    /// upstream call. Sizes are compared without regard to case.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub cost_per_image_by_size: BTreeMap<String, f64>,
    /// Price per **minute of audio**, USD (ADR 026), for speech-to-text
    /// vendors that bill by duration. Added to the token cost.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_per_minute: Option<f64>,
    /// Price per **OCR'd page**, USD (ADR 027), for OCR vendors that bill by
    /// page. Added to the token cost.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_per_page: Option<f64>,
    /// The longest side, in pixels, of the inline images sent to this model
    /// (ADR 031), from 64 to 16384. A larger image is rescaled to it; a
    /// smaller one is never touched. Needs `[image_rescale] enabled = true`.
    /// Unset: images are sent as received. A request overrides it with
    /// `x-lumen-image-max-side`. Not applied to `/v1/ocr`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_max_side: Option<u32>,
    /// The prompt a chat-backed OCR model sends with each page image (ADR
    /// 027, D6): an `ocr` model on a kind served through its chat route
    /// (every kind with chat but `mistral`). Unset: a built-in prompt asking
    /// for a faithful GitHub-Flavored Markdown transcription. At most 32 KiB,
    /// not blank. Operator config, like a virtual model's preset prompt:
    /// never logged, never in `Debug`, never echoed in an error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ocr_prompt: Option<OcrPrompt>,
    /// The output-token cap of a chat-backed OCR call (ADR 027, D7), from 1
    /// to 65 536. Unset: 8192. Sent as `max_completion_tokens` on the
    /// `openai` and `azure` kinds, `max_tokens` elsewhere. A page cut at it
    /// is marked `truncated`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ocr_max_tokens: Option<u32>,
    /// The sampling temperature of a chat-backed OCR call (ADR 027, D6), a
    /// finite number from 0.0 to 2.0. Unset: no temperature is sent (current
    /// OpenAI models refuse one); a dedicated OCR model wants the value of
    /// its model card.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ocr_temperature: Option<f32>,
    /// Legacy per-model fallback chain. Removed by ADR 014; still parsed
    /// only so validation can point at `lumen config migrate`, and so the
    /// migrator can read old documents.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fallbacks: Vec<String>,
    /// Legacy `[providers.models.rerank]` Jev converter block. Removed by
    /// ADR 014; still parsed only so validation can point at `lumen config
    /// migrate`, and so the migrator can read old documents.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rerank: Option<RerankConverterConfig>,
    /// The date the model was released, ISO 8601 `YYYY-MM-DD` (validated at
    /// load). Exposed on `GET /v1/models` as `release_date` and as the
    /// OpenAI-compatible integer `created`, so clients can sort by release.
    /// Metadata only: it never affects routing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_date: Option<ReleaseDate>,
    /// Taken out of service by the operator without deleting it: the model
    /// stays in the config (its id, prices and the virtual models naming it
    /// stay valid) but the registry is built without it, so it is neither
    /// listed on `GET /v1/models` nor served (`LM-2001`), and a virtual
    /// model skips it like any leaf the registry does not know (ADR 014
    /// decision 8). Omitted when false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub disabled: bool,
}

impl ModelConfig {
    /// A model with only an id and default optional fields (migration helper).
    #[must_use]
    pub fn minimal(id: &str) -> Self {
        Self {
            id: id.to_owned(),
            upstream_id: None,
            capabilities: Vec::new(),
            modalities: default_modalities(),
            cost_per_1m_input: None,
            cost_per_1m_cached_input: None,
            cost_per_1m_cache_write: None,
            cost_per_1m_output: None,
            cost_per_1m_decision_output: None,
            cost_per_1m_image_input: None,
            cost_per_1k_searches: None,
            cost_per_image: None,
            cost_per_image_by_size: BTreeMap::new(),
            cost_per_minute: None,
            cost_per_page: None,
            image_max_side: None,
            ocr_prompt: None,
            ocr_max_tokens: None,
            ocr_temperature: None,
            fallbacks: Vec::new(),
            rerank: None,
            release_date: None,
            disabled: false,
        }
    }
}

/// What is wrong with a model's `cost_per_image_by_size`, if anything.
fn image_size_price_problem(model: &ModelConfig) -> Option<String> {
    let prices = &model.cost_per_image_by_size;
    if prices.is_empty() {
        return None;
    }
    if model.cost_per_image.is_none() {
        return Some(
            "cost_per_image_by_size needs cost_per_image, the price of a request that \
             names no size"
                .to_owned(),
        );
    }
    let mut seen = HashSet::new();
    for (size, price) in prices {
        if size.trim().is_empty() || !seen.insert(size.trim().to_ascii_lowercase()) {
            return Some("cost_per_image_by_size has a blank or repeated size".to_owned());
        }
        if !price.is_finite() || *price < 0.0 {
            return Some(format!(
                "cost_per_image_by_size '{size}' must be a finite, non-negative number"
            ));
        }
    }
    None
}

/// The legacy `[providers.models.rerank]` converter block. Removed by ADR
/// 014; still parsed only so validation can point at `lumen config migrate`,
/// and so the migrator can read old documents. `Debug` prints lengths only
/// (remap text is operator prompt text and never logged).
#[derive(Clone, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RerankConverterConfig {
    /// The yes/no question asked about each `document`, relative to the
    /// query in the state.
    #[serde(default)]
    pub instructions: Option<String>,
    /// What a yes and a no mean.
    #[serde(default)]
    pub criteria: Option<RerankCriteriaConfig>,
}

/// `criteria.true` / `criteria.false` of a legacy rerank converter. Removed
/// by ADR 014; still parsed only so validation can point at `lumen config
/// migrate`, and so the migrator can read old documents. `Debug` prints
/// lengths only.
#[derive(Clone, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RerankCriteriaConfig {
    /// What a yes (relevant) means.
    #[serde(default, rename = "true")]
    pub yes: Option<String>,
    /// What a no (not relevant) means.
    #[serde(default, rename = "false")]
    pub no: Option<String>,
}

impl std::fmt::Debug for RerankConverterConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RerankConverterConfig")
            .field(
                "instructions_len",
                &self.instructions.as_ref().map(String::len),
            )
            .field("criteria", &self.criteria)
            .finish()
    }
}

impl std::fmt::Debug for RerankCriteriaConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RerankCriteriaConfig")
            .field("true_len", &self.yes.as_ref().map(String::len))
            .field("false_len", &self.no.as_ref().map(String::len))
            .finish()
    }
}

impl ModelConfig {
    /// The chat-backed OCR settings the registry gets (ADR 027, D6, D7):
    /// `None` for a model that does not serve `ocr` or sets none of the
    /// fields (the registry then uses the defaults). The registry sets the
    /// cap's field from the provider kind.
    #[must_use]
    pub fn chat_ocr_config(&self) -> Option<ChatOcrConfig> {
        let configured = self.ocr_prompt.is_some()
            || self.ocr_max_tokens.is_some()
            || self.ocr_temperature.is_some();
        (configured && self.capabilities.contains(&Capability::Ocr)).then(|| ChatOcrConfig {
            prompt: self.ocr_prompt.clone(),
            max_tokens: self.ocr_max_tokens.unwrap_or(DEFAULT_OCR_MAX_TOKENS),
            temperature: self.ocr_temperature,
            ..ChatOcrConfig::default()
        })
    }

    /// The upstream model id to send to the provider (falls back to `id`).
    /// Ignores the `provider/` prefix: see [`Self::upstream_for`].
    #[must_use]
    pub fn resolved_upstream_id(&self) -> &str {
        self.upstream_id.as_deref().unwrap_or(&self.id)
    }

    /// The upstream model id for this model on provider `provider`: the
    /// explicit `upstream_id`, else `id` without its `provider/` prefix
    /// (`openai/gpt-4o` sends `gpt-4o`).
    #[must_use]
    pub fn upstream_for(&self, provider: &str) -> &str {
        self.upstream_id.as_deref().unwrap_or_else(|| {
            self.id
                .strip_prefix(provider)
                .and_then(|rest| rest.strip_prefix('/'))
                .filter(|rest| !rest.is_empty())
                .unwrap_or(&self.id)
        })
    }
}

/// Why a foundation model id is not `<provider>/<model>`, or `None` when it is.
#[must_use]
pub fn foundation_id_problem(provider: &str, id: &str) -> Option<String> {
    match id.split_once('/') {
        Some((prefix, rest)) if prefix == provider && !rest.trim().is_empty() => None,
        Some((prefix, rest)) if !rest.trim().is_empty() => Some(format!(
            "model id '{id}' must start with its provider's name ('{prefix}' is not provider \
             '{provider}'), here '{provider}/{id}'"
        )),
        _ => Some(format!(
            "model id '{id}' must be '<provider>/<model>', here '{provider}/{}'",
            id.trim_end_matches('/')
        )),
    }
}

/// Why a virtual model id is not `<namespace>/<model>`, or `None` when it is.
#[must_use]
pub fn virtual_id_problem(id: &str) -> Option<String> {
    match id.split_once('/') {
        Some((namespace, rest)) if !namespace.trim().is_empty() && !rest.trim().is_empty() => None,
        _ => Some(format!(
            "virtual model id '{id}' must be '<namespace>/<model>' (for example 'lumen/{}')",
            id.trim_matches('/')
        )),
    }
}

/// Log output format, mirrored to [`LogFormat`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LogFormatConfig {
    /// Human-readable output (default for local dev).
    #[default]
    Pretty,
    /// JSON lines (recommended in production).
    Json,
}

impl From<LogFormatConfig> for LogFormat {
    fn from(value: LogFormatConfig) -> Self {
        match value {
            LogFormatConfig::Pretty => LogFormat::Pretty,
            LogFormatConfig::Json => LogFormat::Json,
        }
    }
}

/// `image_max_side` (ADR 031) is in range and on a model it applies to.
fn validate_image_max_side(
    model: &ModelConfig,
    err: &impl Fn(String) -> ConfigError,
) -> Result<(), ConfigError> {
    use lumen_providers::image_rescale::{MAX_MAX_SIDE, MIN_MAX_SIDE};
    let Some(side) = model.image_max_side else {
        return Ok(());
    };
    if !(MIN_MAX_SIDE..=MAX_MAX_SIDE).contains(&side) {
        return Err(err(format!(
            "model '{}': image_max_side must be from {MIN_MAX_SIDE} to {MAX_MAX_SIDE}",
            model.id
        )));
    }
    let takes_images = [
        Capability::Chat,
        Capability::Embed,
        Capability::Decisions,
        Capability::ImageGeneration,
    ]
    .iter()
    .any(|c| model.capabilities.contains(c));
    if !takes_images {
        return Err(err(format!(
            "model '{}': image_max_side applies to chat, embeddings, decisions and image \
             edits, and this model serves none of them (on /v1/ocr only the \
             x-lumen-image-max-side request header rescales)",
            model.id
        )));
    }
    Ok(())
}

/// `ocr_prompt`, `ocr_max_tokens` and `ocr_temperature` (ADR 027, D6, D7):
/// only on a model serving `ocr` on a kind served through its chat route (a
/// kind with chat and no native OCR route: not `mistral`, not the document
/// services, not a kind without chat such as `jina`, `tei` or `voyage`), the
/// prompt not blank and at most 32 KiB, the cap from 1 to 65 536, the
/// temperature a finite number from 0.0 to 2.0. No message quotes the
/// prompt.
fn validate_ocr_fields(
    provider: &ProviderConfig,
    model: &ModelConfig,
    err: &impl Fn(String) -> ConfigError,
) -> Result<(), ConfigError> {
    let field = match (
        &model.ocr_prompt,
        model.ocr_max_tokens,
        model.ocr_temperature,
    ) {
        (Some(_), _, _) => "ocr_prompt",
        (None, Some(_), _) => "ocr_max_tokens",
        (None, None, Some(_)) => "ocr_temperature",
        (None, None, None) => return Ok(()),
    };
    if !model.capabilities.contains(&Capability::Ocr) {
        return Err(err(format!(
            "model '{}': {field} is for a model serving the 'ocr' capability",
            model.id
        )));
    }
    if provider.kind.serves_ocr_natively() {
        return Err(err(format!(
            "model '{}': {field} is for a chat-backed OCR model; kind '{}' serves OCR \
             natively and sends no prompt",
            model.id,
            provider.kind.as_str()
        )));
    }
    if !provider.kind.serves_ocr_through_chat() {
        return Err(err(format!(
            "model '{}': {field} is for a chat-backed OCR model; kind '{}' has no chat \
             route to serve OCR through",
            model.id,
            provider.kind.as_str()
        )));
    }
    if let Some(problem) = model.ocr_prompt.as_ref().and_then(OcrPrompt::problem) {
        return Err(err(format!("model '{}': {problem}", model.id)));
    }
    if model
        .ocr_max_tokens
        .is_some_and(|cap| cap == 0 || cap > MAX_OCR_MAX_TOKENS)
    {
        return Err(err(format!(
            "model '{}': ocr_max_tokens must be from 1 to {MAX_OCR_MAX_TOKENS}",
            model.id
        )));
    }
    if model
        .ocr_temperature
        .is_some_and(|t| !t.is_finite() || !(0.0..=2.0).contains(&t))
    {
        return Err(err(format!(
            "model '{}': ocr_temperature must be a finite number from 0.0 to 2.0",
            model.id
        )));
    }
    Ok(())
}

/// Per-provider knob validation: timeout and retry overrides must not be 0, and
/// `api_version` must be non-blank, carry no leading/trailing whitespace
/// (a padded value would be percent-encoded verbatim into the request URL
/// and fail upstream with an Azure 4xx only at request time), and only
/// appear on the Azure kinds (issue #65) - every other kind would silently
/// ignore it, so a boot-time error beats a misconfigured provider
/// discovered at request time.
fn validate_provider_knobs(
    provider: &ProviderConfig,
    err: &impl Fn(String) -> ConfigError,
) -> Result<(), ConfigError> {
    for (field, value) in [
        ("first_token_timeout_ms", provider.first_token_timeout_ms),
        ("total_timeout_ms", provider.total_timeout_ms),
        ("connect_timeout_ms", provider.connect_timeout_ms),
        (
            "retry_max_attempts",
            provider.retry_max_attempts.map(u64::from),
        ),
        ("retry_base_ms", provider.retry_base_ms),
        ("retry_max_ms", provider.retry_max_ms),
        ("retry_after_max_ms", provider.retry_after_max_ms),
    ] {
        if value == Some(0) {
            return Err(err(format!(
                "provider '{}': {field} must not be 0",
                provider.name
            )));
        }
    }
    if let Some(api_version) = &provider.api_version {
        if api_version.is_empty() || api_version.trim() != api_version {
            return Err(err(format!(
                "provider '{}': api_version must be non-empty with no leading or \
                 trailing whitespace",
                provider.name
            )));
        }
        if !provider.kind.takes_api_version() {
            return Err(err(format!(
                "provider '{}': api_version is only supported by kinds 'azure' and \
                 'azure_document_intelligence' (kind '{}' would ignore it)",
                provider.name,
                provider.kind.as_str()
            )));
        }
    }
    for (field, set) in [
        ("decisions_path", provider.decisions_path.is_some()),
        (
            "forward_unknown_fields",
            provider.forward_unknown_fields.is_some(),
        ),
    ] {
        if set && provider.kind != ProviderKind::Typesafe {
            return Err(err(format!(
                "provider '{}': {field} is only supported by kind 'typesafe' (kind '{}' would ignore it)",
                provider.name,
                provider.kind.as_str()
            )));
        }
    }
    if let Some(path) = &provider.decisions_path {
        if !path.starts_with('/') || path.trim() != path {
            return Err(err(format!(
                "provider '{}': decisions_path must start with '/' and carry no whitespace",
                provider.name
            )));
        }
    }
    Ok(())
}

/// Prometheus label names: `[a-zA-Z_][a-zA-Z0-9_]*`.
fn is_valid_label_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn default_host() -> String {
    "127.0.0.1".to_owned()
}
const fn default_port() -> u16 {
    8080
}
/// Default of `server.max_embedding_inputs`.
pub const DEFAULT_MAX_EMBEDDING_INPUTS: usize = 2048;
const fn default_max_embedding_inputs() -> usize {
    DEFAULT_MAX_EMBEDDING_INPUTS
}
/// Default of `server.ocr_remote_document_pages`.
pub const DEFAULT_OCR_REMOTE_DOCUMENT_PAGES: u32 = 50;
const fn default_ocr_remote_document_pages() -> u32 {
    DEFAULT_OCR_REMOTE_DOCUMENT_PAGES
}
const fn default_body_limit() -> usize {
    10 * 1024 * 1024
}
fn default_modalities() -> Vec<String> {
    vec!["text".to_owned()]
}
const fn default_image_max_bytes() -> u64 {
    10 * 1024 * 1024
}
const fn default_image_max_total_bytes() -> u64 {
    20 * 1024 * 1024
}
const fn default_rescale_max_pixels() -> u64 {
    50_000_000
}
const fn default_rescale_max_total_pixels() -> u64 {
    200_000_000
}
const fn default_rescale_max_memory_bytes() -> u64 {
    256 * 1024 * 1024
}
const fn default_image_timeout_ms() -> u64 {
    5000
}
fn default_image_schemes() -> Vec<String> {
    vec!["https".to_owned()]
}
const fn default_first_token_timeout_ms() -> u64 {
    30_000
}
const fn default_stream_idle_timeout_ms() -> u64 {
    300_000
}
const fn default_sse_heartbeat_ms() -> u64 {
    15_000
}
fn default_db_path() -> String {
    "lumen.db".to_owned()
}
const fn default_flush_interval_ms() -> u64 {
    10_000
}
const fn default_usage_channel_capacity() -> usize {
    10_000
}
const fn default_usage_batch_max() -> usize {
    500
}
const fn default_usage_flush_ms() -> u64 {
    2_000
}
const fn default_retention_days() -> u32 {
    30
}
const fn default_retry_max_attempts() -> u32 {
    3
}
const fn default_retry_base_ms() -> u64 {
    200
}
const fn default_retry_max_ms() -> u64 {
    5_000
}
const fn default_retry_after_max_ms() -> u64 {
    60_000
}
const fn default_circuit_failure_threshold() -> u32 {
    5
}
const fn default_circuit_cooldown_ms() -> u64 {
    30_000
}
const fn default_connect_timeout_ms() -> u64 {
    5_000
}
/// The provider key held by the environment variable `var`. A blank value
/// counts as unset, so a key stored in the database still applies.
pub(crate) fn provider_key_from_env(var: &str) -> Option<String> {
    std::env::var(var).ok().filter(|key| !key.trim().is_empty())
}

const fn default_total_timeout_ms() -> u64 {
    600_000
}
const fn default_health_check_interval_ms() -> u64 {
    30_000
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            host: default_host(),
            port: default_port(),
            body_limit: default_body_limit(),
            max_embedding_inputs: default_max_embedding_inputs(),
            ocr_remote_document_pages: default_ocr_remote_document_pages(),
            first_token_timeout_ms: default_first_token_timeout_ms(),
            sse_heartbeat_ms: default_sse_heartbeat_ms(),
            stream_idle_timeout_ms: default_stream_idle_timeout_ms(),
        }
    }
}

/// A description of one loaded model, safe to log (no secrets).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedModel {
    /// Client-facing model id.
    pub id: String,
    /// The provider serving it.
    pub provider: String,
    /// Capabilities it exposes.
    pub capabilities: Vec<Capability>,
}

/// Errors produced while loading or validating configuration.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    /// The explicitly-requested config file does not exist.
    #[error("config file '{path}' not found")]
    NotFound {
        /// The path that was requested.
        path: String,
    },
    /// The file could not be read or parsed, or a value had the wrong type.
    #[error("invalid config file '{path}': {message}")]
    Parse {
        /// The config file path (for the operator's benefit).
        path: String,
        /// Human-readable reason, naming the offending field where possible.
        /// May embed document content (toml renders the offending source
        /// line, figment the offending value): fit for the client that sent
        /// the document or the operator's terminal, never for a log line.
        message: String,
        /// The same failure with no document content: error kind, key path
        /// and line/column only. What [`ConfigError::log_summary`] prints.
        summary: String,
    },
    /// The config parsed but failed a semantic validation rule.
    #[error("invalid config '{path}': {message}")]
    Validation {
        /// The config file path.
        path: String,
        /// What is wrong, naming the field.
        message: String,
    },
    /// A boot-only document (the `config_source = "db"` boot TOML) named a
    /// dynamic-layer key (ADR 012 §1): never silently ignored as a second
    /// source of that key, always a boot error.
    #[error(
        "boot config '{path}': unexpected key '{key}' in boot-only document: remove it from \
         the boot file, or set config_source = \"file\""
    )]
    DynamicKeyInBootConfig {
        /// The boot document's path or label.
        path: String,
        /// The offending key, dotted for a nested field (e.g.
        /// `auth.flush_interval_ms`) or bare for a top-level one (e.g.
        /// `providers`).
        key: String,
    },
    /// A dynamic-layer document (the `config_source = "db"` candidate applied
    /// through `PUT /admin/config` or a granular write) named a boot-layer
    /// key (ADR 012 §1, the inverse of [`DynamicKeyInBootConfig`]): never
    /// applied, even when the value happens to equal the field's built-in
    /// default - see [`ensure_dynamic_only`] for why an equal-to-default
    /// value cannot be waved through.
    #[error(
        "dynamic config '{path}': unexpected key '{key}' in dynamic document: boot-layer keys \
         are restart-only in config_source = \"db\" mode; set them in the boot config file \
         instead"
    )]
    BootKeyInDynamicConfig {
        /// The candidate document's label (never a filesystem path - see the
        /// call site in `admin::apply_document`).
        path: String,
        /// The offending key, dotted for a nested field (e.g.
        /// `auth.db_path`) or bare for a top-level one (e.g. `server`).
        key: String,
    },
}

/// Render a `figment` extraction error without the trailing `" in {source}
/// {name}"` fragment its own `Display` appends (e.g. `" in /srv/lumen/lumen
/// .toml TOML file"`): `source` is the path figment actually read, which is
/// the real boot config path on a normal boot (`Config::load` /
/// `Config::load_with_dynamic`, both merge `Toml::file`). `PUT /admin/config`
/// candidate validation never reads a file at all - `Config::load_text`
/// (file mode) and the dynamic half of `Config::load_with_dynamic` (db mode)
/// merge only `Toml::string`, so there is no staging copy for this fragment
/// to name. `ConfigError::Parse` already carries the correct path in its own
/// `path` field, so repeating figment's copy would still be redundant on a
/// normal load and, on a `PUT` rejection, a needless filesystem-path leak
/// (`describe_validation_rejection` in `admin.rs` strips `path` from what
/// reaches the client for exactly that reason).
///
/// Reconstructed structurally from `figment::Error`'s public fields (`kind`,
/// `path`, `profile`, `metadata`), not by trimming the formatted string: this
/// stays correct if figment ever reorders or restyles its own `Display`,
/// where a suffix-trim would silently stop matching.
fn describe_figment_error(error: &figment::Error) -> String {
    render_figment_error(error, ToString::to_string)
}

/// [`describe_figment_error`] with every piece of document content withheld,
/// for log lines: a config document holds operator prompt text
/// (`remap.instructions`, presets), and figment's own rendering embeds the
/// offending value (`invalid type: found string "..."`) or, for a syntax
/// error, toml's rendering of the whole offending source line. Kept: the
/// error kind, what was expected, key and field NAMES, and the line/column.
fn summarize_figment_error(error: &figment::Error) -> String {
    render_figment_error(error, summarize_figment_kind)
}

/// A figment error kind with the offending value reduced to its type.
fn summarize_figment_kind(kind: &figment::error::Kind) -> String {
    use figment::error::Kind;

    match kind {
        // A free-form message. The one this loader produces in practice is
        // toml's syntax error, whose FIRST line is the position alone
        // ("TOML parse error at line 5, column 90"); the lines after it
        // quote the source. Any other custom message is withheld whole.
        Kind::Message(message) => match message.lines().next() {
            Some(first) if first.starts_with("TOML parse error at line ") => first.to_owned(),
            _ => "invalid value (detail withheld)".to_owned(),
        },
        Kind::InvalidType(actual, expected) => {
            format!(
                "invalid type: found {}, expected {expected}",
                actual_kind(actual)
            )
        }
        Kind::InvalidValue(actual, expected) => {
            format!(
                "invalid value: found {}, expected {expected}",
                actual_kind(actual)
            )
        }
        Kind::InvalidLength(length, expected) => {
            format!("invalid length {length}, expected {expected}")
        }
        // The variant found is a document VALUE: withheld. The accepted
        // names are compiled in.
        Kind::UnknownVariant(_, expected) => {
            format!("unknown variant, expected one of: {}", expected.join(", "))
        }
        // Field names are keys, not values.
        Kind::UnknownField(field, _) => format!("unknown field `{field}`"),
        Kind::MissingField(field) => format!("missing field `{field}`"),
        Kind::DuplicateField(field) => format!("duplicate field `{field}`"),
        Kind::ISizeOutOfRange(_) | Kind::USizeOutOfRange(_) => "integer out of range".to_owned(),
        Kind::Unsupported(actual) => format!("unsupported type {}", actual_kind(actual)),
        Kind::UnsupportedKey(actual, _) => {
            format!("unsupported key type {}", actual_kind(actual))
        }
    }
}

/// The TYPE of a value figment found, never the value itself.
fn actual_kind(actual: &figment::error::Actual) -> &'static str {
    use figment::error::Actual;

    match actual {
        Actual::Bool(_) => "bool",
        Actual::Unsigned(_) => "unsigned int",
        Actual::Signed(_) => "signed int",
        Actual::Float(_) => "float",
        Actual::Char(_) => "char",
        Actual::Str(_) => "string",
        Actual::Bytes(_) => "bytes",
        Actual::Unit => "unit",
        Actual::Option => "option",
        Actual::Seq => "sequence",
        Actual::Map => "map",
        Actual::NewtypeStruct
        | Actual::Enum
        | Actual::UnitVariant
        | Actual::NewtypeVariant
        | Actual::TupleVariant
        | Actual::StructVariant
        | Actual::Other(_) => "another type",
    }
}

/// "line L, column C" (both from 1) for the start of `span` in `text`, the
/// content-free way to point at a TOML error. `toml` and `toml_edit` errors
/// both expose their position only as a byte span (or inside a `Display`
/// that quotes the source line).
pub(crate) fn toml_position(text: &str, span: Option<std::ops::Range<usize>>) -> String {
    let Some(span) = span else {
        return "an unknown position".to_owned();
    };
    // Clamp to the text and back off to a char boundary: a span is produced
    // by the parser, but nothing here may panic on a surprising one.
    let mut start = span.start.min(text.len());
    while !text.is_char_boundary(start) {
        start -= 1;
    }
    let before = &text[..start];
    let line = before.matches('\n').count() + 1;
    let column = before
        .rsplit('\n')
        .next()
        .map_or(0, |tail| tail.chars().count())
        + 1;
    format!("line {line}, column {column}")
}

/// One line per error level: `render` turns the kind into text, and the key
/// path (when figment knows it) is appended.
fn render_figment_error(
    error: &figment::Error,
    render: impl Fn(&figment::error::Kind) -> String,
) -> String {
    use std::fmt::Write as _;

    error
        .clone()
        .into_iter()
        .map(|level| {
            let mut message = render(&level.kind);
            if let (Some(profile), Some(metadata)) = (&level.profile, &level.metadata) {
                if !level.path.is_empty() {
                    let key = metadata.interpolate(profile, &level.path);
                    // `write!` into a `String` is infallible.
                    let _ = write!(message, " for key {key:?}");
                }
            }
            message
        })
        .collect::<Vec<_>>()
        .join("\n")
}

impl ConfigError {
    /// This error for a LOG line: identical to its `Display`, except that a
    /// [`ConfigError::Parse`] prints its content-free `summary` (error kind,
    /// key path, line/column) instead of the full message.
    ///
    /// A config document holds operator prompt text (`remap.instructions`,
    /// presets), which is never logged, and the parsers' own messages quote
    /// the document. Every other variant names only paths, keys and
    /// hand-written validation text.
    #[must_use]
    pub fn log_summary(&self) -> String {
        match self {
            Self::Parse { path, summary, .. } => {
                format!("invalid config file '{path}': {summary}")
            }
            other => other.to_string(),
        }
    }
}

/// The `LUMEN_`-prefixed environment variables that are process **secrets**
/// (or other boot-time process settings), not config fields, and so must be
/// excluded from figment's env overlay.
///
/// `Config` denies unknown fields, so a `LUMEN_`-prefixed variable that does
/// not name a config key makes every load fail - `--check-config` and real
/// boots alike - with an "unknown field" parse error. The variables kept out
/// of the overlay are:
///
/// * `LUMEN_MASTER_KEY`, read by `boot_auth_stack`, whose name is fixed.
/// * `LUMEN_WEBHOOK_ALLOWED_HOSTS`, the webhook receiver allowlist read by
///   `boot_webhooks`, whose name is fixed too.
/// * The webhook signing secret (ADR 011), whose name is **not** fixed: the
///   operator chooses it in `webhooks.signing_key_env`, and the ADR's own
///   example names it `LUMEN_WEBHOOK_SECRET`. It is discovered here by peeking
///   at the TOML file alone: a permissive parse of that single key, with no
///   env overlay and no validation, so a malformed file still produces the
///   real error from the full load rather than one from this peek.
/// * The Lab instance secret (ADR 015, platform contract v2), named by
///   `usage_events.secret_env` (default `LAB_INSTANCE_SECRET`, which has no
///   `LUMEN_` prefix) or its deprecated alias `usage_events.signing_key_env`,
///   both discovered by the same peek.
///
/// Only the exact variable named in config is excluded, so a typo elsewhere in
/// the `LUMEN_*` namespace is still caught. A name containing `__` is
/// excluded too: figment applies `ignore` to the whole lowercased key before
/// `split("__")` nests it, so no validation needs to reject that shape.
fn secret_env_keys(path: &Path) -> Vec<String> {
    secret_env_keys_with_dynamic(path, "")
}

/// [`secret_env_keys`], extended for `config_source = "db"` boot: the
/// `[webhooks]` block lives in the *dynamic* document there (ADR 012), not in
/// the boot file, so the signing-variable peek must also scan `dynamic_toml`.
/// `Config::load` (file mode) calls this with `dynamic_toml = ""`, so its
/// behavior is unchanged; `Config::load_with_dynamic` (db mode) passes the
/// real dynamic text.
fn secret_env_keys_with_dynamic(path: &Path, dynamic_toml: &str) -> Vec<String> {
    let peek_figment = Figment::new()
        .merge(Toml::file(path))
        .merge(Toml::string(dynamic_toml));
    secret_env_keys_from_figment(&peek_figment)
}

/// [`secret_env_keys`], for a candidate document that exists only as TEXT, not
/// yet on disk: [`Config::load_text`] validates exactly the bytes about to be
/// persisted (the `PUT /admin/config` candidate in file mode), so the
/// signing-variable peek must run over that text directly rather than a file
/// path.
fn secret_env_keys_from_text(text: &str) -> Vec<String> {
    let peek_figment = Figment::new().merge(Toml::string(text));
    secret_env_keys_from_figment(&peek_figment)
}

/// Shared peek logic behind [`secret_env_keys_with_dynamic`] and
/// [`secret_env_keys_from_text`]: find the webhook signing variable's name (if
/// any) in an already-assembled figment, so it can be excluded from the real
/// `LUMEN_` env overlay.
fn secret_env_keys_from_figment(peek_figment: &Figment) -> Vec<String> {
    /// Just enough of the config to find the signing variable's name.
    #[derive(Deserialize)]
    struct Peek {
        webhooks: Option<PeekSigning>,
        usage_events: Option<PeekSigning>,
    }
    #[derive(Deserialize)]
    struct PeekSigning {
        signing_key_env: Option<String>,
        secret_env: Option<String>,
    }

    let mut keys = vec!["master_key".to_owned(), "webhook_allowed_hosts".to_owned()];
    if let Ok(peek) = peek_figment.extract::<Peek>() {
        for block in [peek.webhooks, peek.usage_events].into_iter().flatten() {
            for var in [block.secret_env, block.signing_key_env]
                .into_iter()
                .flatten()
            {
                if let Some(suffix) = var.strip_prefix("LUMEN_") {
                    keys.push(suffix.to_lowercase());
                }
            }
        }
    }
    keys
}

/// Overlay the first-class Lab variables onto `[usage_events]` (platform
/// contract v2 section 3.3): `LAB_URL` sets `url` and `LAB_INSTANCE_ID` sets
/// `instance_id`, creating the block when the TOML has none, so a gateway
/// can be pointed at the Lab with the same three variables Scrapix and
/// glutony read. Blank values are ignored. `lookup` is the environment
/// (`std::env::var` at boot; a closure in tests).
pub(crate) fn apply_lab_env(config: &mut Config, lookup: impl Fn(&str) -> Option<String>) {
    let var = |name: &str| lookup(name).filter(|v| !v.trim().is_empty());
    let url = var("LAB_URL");
    let instance_id = var("LAB_INSTANCE_ID");
    if url.is_none() && instance_id.is_none() {
        return;
    }
    let block = config
        .usage_events
        .get_or_insert_with(|| UsageEventsConfig {
            url: String::new(),
            instance_id: None,
            secret_env: default_secret_env(),
            signing_key_env: None,
            source: None,
            batch_size: default_usage_events_batch_size(),
            timeout_ms: default_usage_events_timeout_ms(),
        });
    if let Some(url) = url {
        block.url = url;
    }
    if let Some(id) = instance_id {
        block.instance_id = Some(id);
    }
}

/// The boot-layer fields of [`Config`] (ADR 012 §1), snapshotted from a TOML
/// document with no env overlay and no semantic validation - a pure
/// change-detector over the document text, not a boot-readiness check.
///
/// `server` and `telemetry` are kept whole: every field of both is
/// boot-layer, so [`boot_layer_diff`] compares them generically and a field
/// added to either later is covered without touching this type. An explicit
/// value equal to the default is indistinguishable from an absent one
/// (figment resolves both to the same `Config`), which is the intended
/// behavior: `boot_layer_diff` answers "would a restart see a different
/// effective boot config", not "did the byte text change".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootView {
    /// [`Config::server`], every field of which is boot-layer.
    pub server: ServerConfig,
    /// [`Config::log_format`].
    pub log_format: LogFormatConfig,
    /// [`Config::telemetry`], every field of which is boot-layer.
    pub telemetry: TelemetryConfig,
    /// [`AuthConfig::enabled`].
    pub auth_enabled: bool,
    /// [`AuthConfig::db_path`].
    pub db_path: String,
    /// [`AuthConfig::usage_channel_capacity`].
    pub usage_channel_capacity: usize,
    /// [`AuthConfig::usage_batch_max`].
    pub usage_batch_max: usize,
    /// [`AuthConfig::usage_flush_ms`].
    pub usage_flush_ms: u64,
    /// [`Config::usage_events`].
    pub usage_events: Option<UsageEventsConfig>,
    /// [`Config::config_source`].
    pub config_source: ConfigSourceKind,
}

/// Snapshot the boot-layer fields of the document at `toml_text` (see
/// [`BootView`]). Parses with `Toml::string` only - deliberately no
/// `LUMEN_*` env overlay, since a boot-layer diff compares two documents and
/// the env overlay would apply identically to both sides - and extracts a
/// full [`Config`] WITHOUT running [`Config::validate`]: this is a change
/// detector, not a readiness check, so a document that is individually
/// invalid (e.g. a boot-only file missing every dynamic default) must still
/// produce a view to diff against.
pub fn boot_view(toml_text: &str, label: &str) -> Result<BootView, ConfigError> {
    let figment = Figment::new().merge(Toml::string(toml_text));
    let config: Config = figment.extract().map_err(|e| ConfigError::Parse {
        path: label.to_owned(),
        message: describe_figment_error(&e),
        summary: summarize_figment_error(&e),
    })?;
    Ok(BootView {
        server: config.server,
        log_format: config.log_format,
        telemetry: config.telemetry,
        auth_enabled: config.auth.enabled,
        db_path: config.auth.db_path,
        usage_channel_capacity: config.auth.usage_channel_capacity,
        usage_batch_max: config.auth.usage_batch_max,
        usage_flush_ms: config.auth.usage_flush_ms,
        usage_events: config.usage_events,
        config_source: config.config_source,
    })
}

/// Dotted key names of every boot-layer field that differs between `current`
/// and `candidate` (e.g. `server.port`, `auth.db_path`, `config_source`).
/// Empty means a restart would boot into an equivalent boot configuration -
/// a dynamic-only change (providers, resilience, ...) never appears here.
pub fn boot_layer_diff(current: &str, candidate: &str) -> Result<Vec<String>, ConfigError> {
    let before = boot_view(current, "current")?;
    let after = boot_view(candidate, "candidate")?;
    let mut diffs = table_field_diffs("server", &before.server, &after.server);
    if before.log_format != after.log_format {
        diffs.push("log_format".to_owned());
    }
    diffs.extend(table_field_diffs(
        "telemetry",
        &before.telemetry,
        &after.telemetry,
    ));
    if before.auth_enabled != after.auth_enabled {
        diffs.push("auth.enabled".to_owned());
    }
    if before.db_path != after.db_path {
        diffs.push("auth.db_path".to_owned());
    }
    if before.usage_channel_capacity != after.usage_channel_capacity {
        diffs.push("auth.usage_channel_capacity".to_owned());
    }
    if before.usage_batch_max != after.usage_batch_max {
        diffs.push("auth.usage_batch_max".to_owned());
    }
    if before.usage_flush_ms != after.usage_flush_ms {
        diffs.push("auth.usage_flush_ms".to_owned());
    }
    if before.usage_events != after.usage_events {
        diffs.push("usage_events".to_owned());
    }
    if before.config_source != after.config_source {
        diffs.push("config_source".to_owned());
    }
    Ok(diffs)
}

/// `<table>.<field>` for every field that differs between two copies of a
/// wholly boot-layer table (`server`, `telemetry`), found by comparing the
/// serialized forms field by field rather than from a hand-kept list, so a
/// new field can never be silently left out.
fn table_field_diffs<T: Serialize + PartialEq>(table: &str, before: &T, after: &T) -> Vec<String> {
    if before == after {
        return Vec::new();
    }
    match (serde_json::to_value(before), serde_json::to_value(after)) {
        (Ok(serde_json::Value::Object(before)), Ok(serde_json::Value::Object(after))) => before
            .iter()
            .filter(|(key, value)| after.get(key.as_str()) != Some(*value))
            .map(|(key, _)| format!("{table}.{key}"))
            .collect(),
        // A plain struct always serializes to an object; if it ever did not,
        // still refuse the change (the structs differ) rather than wave it
        // through.
        _ => vec![table.to_owned()],
    }
}

/// Top-level keys that are boot-layer in their entirety (ADR 012 §1).
const BOOT_TOP_LEVEL_KEYS: [&str; 5] = [
    "server",
    "log_format",
    "telemetry",
    "config_source",
    "usage_events",
];

/// The boot-layer keys inside `[auth]`, the one table split across both
/// layers; its other keys (`flush_interval_ms`, `retention_days`) are
/// dynamic.
const BOOT_AUTH_KEYS: [&str; 5] = [
    "enabled",
    "db_path",
    "usage_channel_capacity",
    "usage_batch_max",
    "usage_flush_ms",
];

/// Which config layer a document key belongs to (ADR 012 §1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Layer {
    Boot,
    Dynamic,
}

/// Every key of `toml_text` with its layer, in document order: top-level
/// keys by name, except `[auth]`, which is split into its own dotted keys
/// (`auth.enabled`, `auth.retention_days`, ...). Parses with a plain
/// `toml::Table`, not `Config`, so a document that is otherwise invalid still
/// gets the specific boot/dynamic error from the callers below instead of a
/// generic parse failure. The single source of the classification both
/// [`ensure_boot_only`] and [`ensure_dynamic_only`] enforce.
fn classify_keys(toml_text: &str, label: &str) -> Result<Vec<(String, Layer)>, ConfigError> {
    // Parse as a document (`toml::Table`): since toml 1, `toml::Value`'s
    // `FromStr` parses a single TOML value, not a whole document.
    let table: toml::Table =
        toml_text
            .parse()
            .map_err(|e: toml::de::Error| ConfigError::Parse {
                path: label.to_owned(),
                message: e.to_string(),
                summary: format!("TOML parse error at {}", toml_position(toml_text, e.span())),
            })?;
    let mut keys = Vec::new();
    for (key, entry) in &table {
        if BOOT_TOP_LEVEL_KEYS.contains(&key.as_str()) {
            keys.push((key.clone(), Layer::Boot));
        } else if key == "auth" {
            // A non-table `auth` has no keys to classify; the full parse
            // rejects it later with a precise type error.
            if let Some(auth) = entry.as_table() {
                for auth_key in auth.keys() {
                    let layer = if BOOT_AUTH_KEYS.contains(&auth_key.as_str()) {
                        Layer::Boot
                    } else {
                        Layer::Dynamic
                    };
                    keys.push((format!("auth.{auth_key}"), layer));
                }
            }
        } else {
            keys.push((key.clone(), Layer::Dynamic));
        }
    }
    Ok(keys)
}

/// Reject any key in `toml_text` that is not boot-layer (ADR 012 §1): in
/// `config_source = "db"` mode the boot file may hold ONLY `server`,
/// `log_format`, `telemetry`, `auth.enabled`, `auth.db_path`, the usage-log
/// channel knobs (`auth.usage_channel_capacity`, `auth.usage_batch_max`,
/// `auth.usage_flush_ms`), `usage_events` (ADR 015) and `config_source`
/// itself -
/// a dynamic key there would be a second, silently-diverging source for a
/// value the DB is supposed to own exclusively, which is exactly the
/// drift-prone pattern ADR 012 refuses.
pub fn ensure_boot_only(toml_text: &str, label: &str) -> Result<(), ConfigError> {
    match classify_keys(toml_text, label)?
        .into_iter()
        .find(|(_, layer)| *layer == Layer::Dynamic)
    {
        Some((key, _)) => Err(ConfigError::DynamicKeyInBootConfig {
            path: label.to_owned(),
            key,
        }),
        None => Ok(()),
    }
}

/// Reject any boot-layer key in `toml_text` (ADR 012 §1): the inverse of
/// [`ensure_boot_only`], applied to every `config_source = "db"` dynamic
/// document regardless of the key's value - on the admin write path
/// (`admin::apply_document`, before validation) and on the read path
/// ([`crate::config_source::ConfigContext::load_config`], at boot and on
/// every reload).
///
/// [`boot_layer_diff`] cannot close this on its own: in db mode the CURRENT
/// document never carries boot keys, so every boot field on that side
/// resolves to its built-in default, and a candidate that sets one
/// EXPLICITLY to that same default (`[auth] enabled = false`, `[server]
/// port = 8080`, ...) produces an empty diff. But
/// [`Config::load_with_dynamic`] merges the dynamic document OVER the boot
/// file, so the stored key would silently win at the next boot: auth
/// switched off, a different database, a different bind port. A dynamic
/// document may therefore never carry a boot-layer key at all; the only way
/// to change one is to edit the boot file and restart.
pub fn ensure_dynamic_only(toml_text: &str, label: &str) -> Result<(), ConfigError> {
    match classify_keys(toml_text, label)?
        .into_iter()
        .find(|(_, layer)| *layer == Layer::Boot)
    {
        Some((key, _)) => Err(ConfigError::BootKeyInDynamicConfig {
            path: label.to_owned(),
            key,
        }),
        None => Ok(()),
    }
}

impl Config {
    /// Load and validate configuration from `path`, overlaid with `LUMEN_*`
    /// environment variables.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let label = path.display().to_string();
        // figment silently treats a missing TOML file as empty. Since the
        // operator explicitly requested this path, a missing file is an error,
        // not a fall-through to defaults.
        if !path.exists() {
            return Err(ConfigError::NotFound { path: label });
        }
        // Secrets that live in `LUMEN_`-prefixed variables are read directly
        // from the process environment, never through the config, and must be
        // kept out of the figment overlay - see [`secret_env_keys`].
        let secrets = secret_env_keys(path);
        let ignored: Vec<&str> = secrets.iter().map(String::as_str).collect();
        let figment = Figment::new()
            .merge(Toml::file(path))
            .merge(Env::prefixed("LUMEN_").ignore(&ignored).split("__"));
        Self::from_figment(&figment, &label)
    }

    /// Load the BOOT file and run every boot check that needs no database:
    /// [`Self::load`], then, in `config_source = "db"` mode, the two rules
    /// ADR 012 puts on that file (boot-layer keys only, see
    /// [`ensure_boot_only`], and `auth.enabled = true`, since the dynamic
    /// document lives in the auth database).
    ///
    /// The one preflight shared by the real boot and `--check-config`, so
    /// the deploy gate can never print "config OK" for a boot file the
    /// process then refuses to start from.
    ///
    /// Synchronous file I/O: call it before the runtime starts or on the
    /// blocking pool.
    ///
    /// # Errors
    /// Everything [`Self::load`] returns, plus
    /// [`ConfigError::DynamicKeyInBootConfig`] and a
    /// [`ConfigError::Validation`] for db mode without auth.
    pub fn load_boot(path: &Path) -> Result<Self, ConfigError> {
        let boot = Self::load(path)?;
        if boot.config_source == ConfigSourceKind::Db {
            let label = path.display().to_string();
            let text = std::fs::read_to_string(path).map_err(|e| {
                // An I/O error kind only: no file content can be in it.
                let message = format!("could not read the file: {e}");
                ConfigError::Parse {
                    path: label.clone(),
                    summary: message.clone(),
                    message,
                }
            })?;
            ensure_boot_only(&text, &label)?;
            if !boot.auth.enabled {
                return Err(ConfigError::Validation {
                    path: label,
                    message: "config_source = \"db\" requires [auth] enabled = true with a \
                              database"
                        .to_owned(),
                });
            }
        }
        Ok(boot)
    }

    /// Load and validate configuration for `config_source = "db"` boot
    /// (ADR 012): `boot_path` supplies the boot layer (server bind, log
    /// format, `auth.enabled` / `auth.db_path`, `config_source`), and
    /// `dynamic_toml` (the current document from a
    /// [`crate::config_source::DbSource`]) supplies everything else
    /// (providers, resilience, tokenizer, webhooks, ...). The two merge into
    /// one `Config` the same way the single file does in file mode, then
    /// `LUMEN_*` env vars overlay both, exactly as [`Self::load`]. Nothing in
    /// this function stops `dynamic_toml` from also naming a boot key, which
    /// would then override the boot file; callers enforce that it cannot
    /// with [`ensure_dynamic_only`], on the admin write path
    /// (`admin::apply_document`) and on the read path
    /// ([`crate::config_source::ConfigContext::load_config`]).
    pub fn load_with_dynamic(boot_path: &Path, dynamic_toml: &str) -> Result<Self, ConfigError> {
        let label = boot_path.display().to_string();
        // Mirrors `Self::load`: an explicitly requested boot file that does
        // not exist is an error, not a silent fall-through to defaults.
        if !boot_path.exists() {
            return Err(ConfigError::NotFound { path: label });
        }
        let secrets = secret_env_keys_with_dynamic(boot_path, dynamic_toml);
        let ignored: Vec<&str> = secrets.iter().map(String::as_str).collect();
        let figment = Figment::new()
            .merge(Toml::file(boot_path))
            .merge(Toml::string(dynamic_toml))
            .merge(Env::prefixed("LUMEN_").ignore(&ignored).split("__"));
        Self::from_figment(&figment, &label)
    }

    /// Text-based sibling of [`Self::load`] (ADR 012): parse and validate
    /// `text` as a self-contained config document (`Toml::string`, never a
    /// file read), overlaid with the same `LUMEN_*` environment variables.
    ///
    /// Used by [`crate::config_source::ConfigContext::validate_document`] in
    /// file mode to validate exactly the candidate bytes a `PUT
    /// /admin/config` is about to persist, without ever staging them to disk
    /// first (a candidate that never becomes a temp file can never leak that
    /// temp file's path into an error message). `label` names the document in
    /// any error message - never a filesystem path derived from `text`
    /// itself, since a candidate string has none.
    pub fn load_text(text: &str, label: &str) -> Result<Self, ConfigError> {
        let secrets = secret_env_keys_from_text(text);
        let ignored: Vec<&str> = secrets.iter().map(String::as_str).collect();
        let figment = Figment::new()
            .merge(Toml::string(text))
            .merge(Env::prefixed("LUMEN_").ignore(&ignored).split("__"));
        Self::from_figment(&figment, label)
    }

    /// Build a config from an arbitrary figment, overlay the process's
    /// `LAB_URL` / `LAB_INSTANCE_ID` (see [`apply_lab_env`]) and validate it.
    fn from_figment(figment: &Figment, path_label: &str) -> Result<Self, ConfigError> {
        Self::from_figment_with_env(figment, path_label, |name| std::env::var(name).ok())
    }

    /// [`Self::from_figment`] with the Lab-variable lookup injected, so unit
    /// tests can build a config that a developer's exported `LAB_URL` /
    /// `LAB_INSTANCE_ID` cannot perturb.
    fn from_figment_with_env(
        figment: &Figment,
        path_label: &str,
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Result<Self, ConfigError> {
        let mut config: Config = figment.extract().map_err(|e| ConfigError::Parse {
            path: path_label.to_owned(),
            message: describe_figment_error(&e),
            summary: summarize_figment_error(&e),
        })?;
        apply_lab_env(&mut config, lookup);
        config.validate(path_label)?;
        for message in legacy_spellings(figment) {
            tracing::warn!(
                config = %path_label,
                "{message} (ADR 017); run `lumen config migrate` to rewrite it"
            );
        }
        Ok(config)
    }

    /// Semantic validation, beyond what the type system and serde enforce.
    // One flat list of independent checks, one block per config section.
    #[allow(clippy::too_many_lines)]
    fn validate(&self, path_label: &str) -> Result<(), ConfigError> {
        let err = |message: String| ConfigError::Validation {
            path: path_label.to_owned(),
            message,
        };

        if self.server.port == 0 {
            return Err(err("server.port must not be 0".to_owned()));
        }
        if self.server.max_embedding_inputs == 0 {
            return Err(err("server.max_embedding_inputs must not be 0".to_owned()));
        }
        if self.server.ocr_remote_document_pages == 0 {
            return Err(err(
                "server.ocr_remote_document_pages must not be 0".to_owned()
            ));
        }
        if self.server.first_token_timeout_ms == 0 {
            return Err(err("server.first_token_timeout_ms must not be 0".to_owned()));
        }
        if self.server.sse_heartbeat_ms == 0 {
            return Err(err("server.sse_heartbeat_ms must not be 0".to_owned()));
        }
        if self.server.stream_idle_timeout_ms == 0 {
            return Err(err("server.stream_idle_timeout_ms must not be 0".to_owned()));
        }

        if self.auth.enabled {
            if self.auth.db_path.trim().is_empty() {
                return Err(err("auth.db_path must not be empty".to_owned()));
            }
            if self.auth.flush_interval_ms == 0 {
                return Err(err("auth.flush_interval_ms must not be 0".to_owned()));
            }
            if self.auth.usage_channel_capacity == 0 {
                return Err(err("auth.usage_channel_capacity must not be 0".to_owned()));
            }
            if self.auth.usage_batch_max == 0 {
                return Err(err("auth.usage_batch_max must not be 0".to_owned()));
            }
            if self.auth.usage_flush_ms == 0 {
                return Err(err("auth.usage_flush_ms must not be 0".to_owned()));
            }
            if self.auth.retention_days == 0 {
                return Err(err("auth.retention_days must not be 0".to_owned()));
            }
        }

        if let Some(webhooks) = &self.webhooks {
            // Every event kind is about a virtual key or a budget group, so
            // the block is meaningless - and silently inert - without auth.
            // Say so at boot rather than shipping a dead integration.
            if !self.auth.enabled {
                return Err(err(
                    "[webhooks] requires auth.enabled = true: every budget event describes a \
                     virtual key or a budget group"
                        .to_owned(),
                ));
            }
            webhooks.validate(SettingsOrigin::ConfigFile).map_err(err)?;
        }

        if let Some(usage_events) = &self.usage_events {
            if !self.auth.enabled {
                return Err(err(
                    "[usage_events] requires auth.enabled = true: usage events bill virtual keys"
                        .to_owned(),
                ));
            }
            usage_events.validate().map_err(err)?;
        }

        self.telemetry.validate(path_label)?;
        self.resilience.validate(path_label)?;
        self.image_rescale.validate(&err)?;

        for provider in &self.providers {
            validate_provider_knobs(provider, &err)?;
        }

        let mut provider_names = HashSet::new();
        // model id -> the provider that first declared it, so a collision can
        // cite BOTH conflicting locations (M3 acceptance criterion 4).
        let mut model_owner: HashMap<&str, &str> = HashMap::new();
        for provider in &self.providers {
            if provider.name.trim().is_empty() {
                return Err(err("a provider has an empty 'name'".to_owned()));
            }
            if !provider_names.insert(provider.name.as_str()) {
                return Err(err(format!("duplicate provider name '{}'", provider.name)));
            }
            for model in &provider.models {
                if model.id.trim().is_empty() {
                    return Err(err(format!(
                        "provider '{}' has a model with an empty 'id'",
                        provider.name
                    )));
                }
                if model.capabilities.is_empty() {
                    return Err(err(format!(
                        "model '{}' must declare at least one capability",
                        model.id
                    )));
                }
                for (field, value) in [
                    ("cost_per_1m_input", model.cost_per_1m_input),
                    ("cost_per_1m_cached_input", model.cost_per_1m_cached_input),
                    ("cost_per_1m_cache_write", model.cost_per_1m_cache_write),
                    ("cost_per_1m_output", model.cost_per_1m_output),
                    (
                        "cost_per_1m_decision_output",
                        model.cost_per_1m_decision_output,
                    ),
                    ("cost_per_1m_image_input", model.cost_per_1m_image_input),
                    ("cost_per_1k_searches", model.cost_per_1k_searches),
                    ("cost_per_image", model.cost_per_image),
                    ("cost_per_minute", model.cost_per_minute),
                    ("cost_per_page", model.cost_per_page),
                ] {
                    if value.is_some_and(|v| !v.is_finite() || v < 0.0) {
                        return Err(err(format!(
                            "model '{}': {field} must be a finite, non-negative number",
                            model.id
                        )));
                    }
                }
                if let Some(problem) = image_size_price_problem(model) {
                    return Err(err(format!("model '{}': {problem}", model.id)));
                }
                validate_ocr_fields(provider, model, &err)?;
                validate_image_max_side(model, &err)?;
                self.reject_legacy_fields(provider, model, &err)?;
                if let Some(problem) = foundation_id_problem(&provider.name, &model.id) {
                    return Err(err(format!(
                        "{problem}; run `lumen config migrate` to prefix every id (the old \
                         bare ids keep working as hidden aliases)"
                    )));
                }
                if let Some(first_owner) = model_owner.insert(model.id.as_str(), &provider.name) {
                    return Err(err(format!(
                        "duplicate model id '{}': declared by both provider '{}' and provider \
                         '{}' (model ids must be unique across providers; use distinct aliases \
                         and map each to its upstream_id)",
                        model.id, first_owner, provider.name
                    )));
                }
            }
        }

        for vm in &self.virtual_models {
            if let Some(problem) = virtual_id_problem(&vm.id) {
                return Err(err(format!(
                    "{problem}; run `lumen config migrate` to prefix every id (the old bare \
                     ids keep working as hidden aliases)"
                )));
            }
        }

        self.routing_table().map_err(|e| err(e.to_string()))?;
        Ok(())
    }

    /// The hidden deprecated aliases: each prefixed id's bare form (`gpt-4o`
    /// for `openai/gpt-4o`, `rerank` for `lumen/rerank`) -> that id. They
    /// keep pre-prefix clients working; they resolve but are never listed.
    ///
    /// A bare form that is itself a configured id is no alias. When two ids
    /// share a bare form, a virtual model's wins over a foundation model's (a
    /// migrated fallback chain kept its old client-facing id), and two of the
    /// same kind get no alias at all (ambiguous), with a warning. A disabled
    /// model's bare form is no alias either, and is never handed to another
    /// model sharing it.
    #[must_use]
    pub fn model_aliases(&self) -> HashMap<String, String> {
        let ids: HashSet<&str> = self
            .providers
            .iter()
            .flat_map(|p| p.models.iter().map(|m| m.id.as_str()))
            .chain(self.virtual_models.iter().map(|v| v.id.as_str()))
            .collect();
        let bare = |id: &str| -> Option<String> {
            id.split_once('/')
                .map(|(_, rest)| rest.to_owned())
                .filter(|rest| !rest.is_empty() && !ids.contains(rest.as_str()))
        };
        // Per layer: bare form -> its ids. Virtual models first, so they win
        // a bare form they share with a foundation model.
        let layer = |ids: &mut dyn Iterator<Item = &str>| -> HashMap<String, Vec<String>> {
            let mut forms: HashMap<String, Vec<String>> = HashMap::new();
            for id in ids {
                if let Some(alias) = bare(id) {
                    forms.entry(alias).or_default().push(id.to_owned());
                }
            }
            forms
        };
        let virtuals = layer(&mut self.virtual_models.iter().map(|v| v.id.as_str()));
        let foundations = layer(
            &mut self
                .providers
                .iter()
                .flat_map(|p| p.models.iter().map(|m| m.id.as_str())),
        );
        // A disabled model is out of service, so its alias is dropped too. It
        // still takes part in the ambiguity check above: disabling one model
        // never hands its bare form to another provider's model.
        let disabled: HashSet<&str> = self
            .providers
            .iter()
            .flat_map(|p| p.models.iter().filter(|m| m.disabled))
            .map(|m| m.id.as_str())
            .collect();
        let mut aliases: HashMap<String, String> = HashMap::new();
        for (alias, ids) in virtuals.iter().chain(
            foundations
                .iter()
                .filter(|(alias, _)| !virtuals.contains_key(*alias)),
        ) {
            if let [only] = ids.as_slice() {
                if disabled.contains(only.as_str()) {
                    continue;
                }
                aliases.insert(alias.clone(), only.clone());
            } else {
                tracing::warn!(
                    alias = %alias,
                    ids = ?ids,
                    "several model ids share a bare form: no deprecated alias for it"
                );
            }
        }
        aliases
    }

    /// Reject the fields ADR 014 removed (per-model `fallbacks`, the
    /// `[providers.models.rerank]` block, `rerank` on a typesafe model), leading
    /// with the `lumen config migrate` instruction and then printing the
    /// equivalent virtual-model snippet for that model.
    fn reject_legacy_fields(
        &self,
        provider: &ProviderConfig,
        model: &ModelConfig,
        err: &impl Fn(String) -> ConfigError,
    ) -> Result<(), ConfigError> {
        let legacy = if !model.fallbacks.is_empty() {
            Some("`fallbacks`")
        } else if model.rerank.is_some() {
            Some("`[providers.models.rerank]`")
        } else if provider.kind == ProviderKind::Typesafe
            && model.capabilities.contains(&Capability::Rerank)
        {
            Some(
                "the `rerank` capability on a typesafe model (Jev reranks through a \
                 virtual model `remap`)",
            )
        } else {
            None
        };
        if let Some(what) = legacy {
            let equivalent = crate::config_migrate::hint_for(self, &model.id)
                .map(|hint| format!(" Equivalent:\n{hint}"))
                .unwrap_or_default();
            return Err(err(format!(
                "model '{}' (provider '{}') uses {what}, removed in ADR 014: run `lumen \
                 config migrate` (add --dry-run to preview).{equivalent}",
                model.id, provider.name
            )));
        }
        Ok(())
    }

    /// What virtual-model compilation needs to know about the foundation
    /// models: every model id with its capabilities and modalities.
    #[must_use]
    pub fn foundation_index(&self) -> lumen_router::virtual_models::FoundationIndex {
        let mut index = lumen_router::virtual_models::FoundationIndex::default();
        for provider in &self.providers {
            for model in &provider.models {
                index.insert(
                    model.id.clone(),
                    model.capabilities.clone(),
                    model.modalities.clone(),
                );
            }
        }
        index
    }

    /// Validate and compile `[[virtual_models]]` (ADR 014). Returns the
    /// table and the load warnings.
    ///
    /// # Errors
    /// The first invalid virtual model.
    pub fn routing_table(
        &self,
    ) -> Result<
        (lumen_router::virtual_models::RoutingTable, Vec<String>),
        lumen_router::virtual_models::RoutingConfigError,
    > {
        lumen_router::virtual_models::RoutingTable::compile(
            &self.virtual_models,
            &self.foundation_index(),
        )
    }

    /// Per-model timeout overrides (first-token, total) inherited from the
    /// owning provider. Models whose provider sets no override are omitted
    /// (the caller applies the global defaults).
    #[must_use]
    pub fn model_timeout_overrides(&self) -> HashMap<String, (Option<u64>, Option<u64>)> {
        let mut map = HashMap::new();
        for provider in &self.providers {
            if provider.first_token_timeout_ms.is_none() && provider.total_timeout_ms.is_none() {
                continue;
            }
            for model in &provider.models {
                map.insert(
                    model.id.clone(),
                    (provider.first_token_timeout_ms, provider.total_timeout_ms),
                );
            }
        }
        map
    }

    /// The connect timeout and the overall cap of the shared provider HTTP
    /// client. The cap is a backstop behind the executor's total timeout, so
    /// it sits 30 s above the longest total any provider may use, the global
    /// one or its own override.
    #[must_use]
    pub fn http_timeouts(&self) -> (Duration, Duration) {
        let longest = self
            .providers
            .iter()
            .filter_map(|p| p.total_timeout_ms)
            .fold(self.resilience.total_timeout_ms, u64::max);
        (
            Duration::from_millis(self.resilience.connect_timeout_ms),
            Duration::from_millis(longest.saturating_add(30_000)),
        )
    }

    /// Build the provider specs used to construct the registry, resolving each
    /// `api_key_env` to its value from the environment.
    ///
    /// A missing env var yields `api_key = None` rather than a startup failure,
    /// so the gateway still boots (and `/health` still answers) without secrets;
    /// requests to that provider fail upstream with a clear error instead.
    #[must_use]
    pub fn provider_specs(&self) -> Vec<ProviderSpec> {
        self.providers
            .iter()
            .map(|p| ProviderSpec {
                name: p.name.clone(),
                kind: p.kind,
                api_key: p
                    .api_key_env
                    .as_ref()
                    .and_then(|var| provider_key_from_env(var)),
                base_url: p.base_url.clone(),
                api_version: p.api_version.clone(),
                decisions_path: p.decisions_path.clone(),
                forward_unknown_fields: p.forward_unknown_fields,
                strict: p.strict,
                connect_timeout_ms: p.connect_timeout_ms,
                models: p
                    .models
                    .iter()
                    .filter(|m| !m.disabled)
                    .map(|m| ModelSpec {
                        id: m.id.clone(),
                        upstream_id: m.upstream_for(&p.name).to_owned(),
                        capabilities: m.capabilities.clone(),
                        modalities: m.modalities.clone(),
                        release_date: m.release_date,
                        ocr_chat: m.chat_ocr_config(),
                    })
                    .collect(),
            })
            .collect()
    }

    /// A secret-free summary of every loaded model, for the boot log.
    #[must_use]
    pub fn loaded_models(&self) -> Vec<LoadedModel> {
        self.providers
            .iter()
            .flat_map(|p| {
                p.models.iter().map(move |m| LoadedModel {
                    id: m.id.clone(),
                    provider: p.name.clone(),
                    capabilities: m.capabilities.clone(),
                })
            })
            .collect()
    }
}

/// Spellings ADR 017 renamed, read from the raw document (the typed config
/// already accepted them through serde aliases, so it cannot tell).
#[derive(Deserialize, Default)]
struct LegacyDoc {
    #[serde(default)]
    providers: Vec<LegacyProvider>,
    #[serde(default)]
    virtual_models: Vec<LegacyVirtual>,
}
#[derive(Deserialize, Default)]
struct LegacyProvider {
    #[serde(default)]
    models: Vec<LegacyModel>,
}
#[derive(Deserialize, Default)]
struct LegacyModel {
    #[serde(default)]
    id: String,
    #[serde(default)]
    capabilities: Vec<String>,
}
#[derive(Deserialize, Default)]
struct LegacyVirtual {
    #[serde(default)]
    id: String,
    #[serde(default)]
    capability: String,
    #[serde(default)]
    targets: Vec<LegacyTarget>,
}
#[derive(Deserialize, Default)]
struct LegacyTarget {
    #[serde(default)]
    remap: Option<LegacyRemap>,
}
#[derive(Deserialize, Default)]
struct LegacyRemap {
    #[serde(default)]
    strategy: Option<String>,
}

/// One message per renamed spelling still in the document (ADR 017): the
/// `systemone` capability and the `noul` remap strategy.
pub(crate) fn legacy_spellings(figment: &Figment) -> Vec<String> {
    let Ok(doc) = figment.extract::<LegacyDoc>() else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for model in doc.providers.iter().flat_map(|p| &p.models) {
        if model.capabilities.iter().any(|c| c == "systemone") {
            found.push(format!(
                "model '{}' uses capability \"systemone\", renamed \"decisions\"",
                model.id
            ));
        }
    }
    for vm in &doc.virtual_models {
        if vm.capability == "systemone" {
            found.push(format!(
                "virtual model '{}' uses capability \"systemone\", renamed \"decisions\"",
                vm.id
            ));
        }
        if vm
            .targets
            .iter()
            .any(|t| t.remap.as_ref().and_then(|r| r.strategy.as_deref()) == Some("noul"))
        {
            found.push(format!(
                "virtual model '{}' uses remap strategy \"noul\", renamed \"predicate\"",
                vm.id
            ));
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use lumen_auth::events::EventKind;

    const VALID: &str = r#"
        [server]
        host = "0.0.0.0"
        port = 8080

        [[providers]]
        name = "openai-main"
        kind = "openai"
        api_key_env = "OPENAI_API_KEY"

        [[providers.models]]
        id = "openai-main/gpt-4o"
        upstream_id = "gpt-4o-2024-08-06"
        capabilities = ["chat"]

        [[providers.models]]
        id = "openai-main/text-embed"
        capabilities = ["embed"]
    "#;

    /// Parse and validate `s` with NO `LAB_*` overlay: a developer who
    /// exports `LAB_URL` / `LAB_INSTANCE_ID` must not perturb these tests.
    /// [`apply_lab_env`] is exercised directly with a closure instead.
    fn load_str(s: &str) -> Result<Config, ConfigError> {
        let figment = Figment::new().merge(Toml::string(s));
        Config::from_figment_with_env(&figment, "test.toml", |_| None)
    }

    #[test]
    fn image_size_prices_parse_and_need_a_base_price() {
        let image = |prices: &str| {
            load_str(&format!(
                r#"
                [[providers]]
                name = "google"
                kind = "google"
                [[providers.models]]
                id = "google/image"
                capabilities = ["image_generation"]
                {prices}
                "#
            ))
        };
        let cfg = image(
            "cost_per_image = 0.1\ncost_per_image_by_size = { \"4K\" = 0.24 }\n\
             cost_per_1m_image_input = 8.0",
        )
        .expect("valid config");
        let model = &cfg.providers[0].models[0];
        assert_eq!(model.cost_per_image_by_size.get("4K"), Some(&0.24));
        assert_eq!(model.cost_per_1m_image_input, Some(8.0));
        for bad in [
            "cost_per_image_by_size = { \"4K\" = 0.24 }",
            "cost_per_image = 0.1\ncost_per_image_by_size = { \"4K\" = -1.0 }",
            "cost_per_image = 0.1\ncost_per_image_by_size = { \"4K\" = 1.0, \"4k\" = 2.0 }",
            "cost_per_image = 0.1\ncost_per_image_by_size = { \"\" = 1.0 }",
        ] {
            let err = image(bad).unwrap_err().to_string();
            assert!(err.contains("cost_per_image_by_size"), "{bad}: {err}");
        }
    }

    #[test]
    fn cost_per_page_parses_and_must_be_non_negative() {
        let ocr = |price: &str| {
            load_str(&format!(
                r#"
                [[providers]]
                name = "mistral"
                kind = "mistral"
                [[providers.models]]
                id = "mistral/ocr"
                capabilities = ["ocr"]
                modalities = ["image"]
                cost_per_page = {price}
                "#
            ))
        };
        let cfg = ocr("0.001").expect("valid");
        assert_eq!(cfg.providers[0].models[0].cost_per_page, Some(0.001));
        assert_eq!(
            cfg.providers[0].models[0].capabilities,
            vec![lumen_core::Capability::Ocr]
        );
        let err = ocr("-1.0").unwrap_err().to_string();
        assert!(err.contains("cost_per_page"), "{err}");
    }

    // ---- Outbound budget webhooks (ADR 011) --------------------------------

    /// An `[auth]` section webhooks can legally hang off, plus one provider.
    const AUTH_ON: &str = r#"
        [auth]
        enabled = true

        [[providers]]
        name = "openai-main"
        kind = "openai"

        [[providers.models]]
        id = "openai-main/gpt-4o"
        capabilities = ["chat"]
    "#;

    fn with_webhooks(block: &str) -> Result<Config, ConfigError> {
        load_str(&format!("{AUTH_ON}\n[webhooks]\n{block}"))
    }

    #[test]
    fn a_lumen_prefixed_signing_env_var_is_never_folded_into_the_config() {
        // ADR 011's own example names the secret LUMEN_WEBHOOK_SECRET, which
        // sits inside figment's `LUMEN_` overlay namespace. Without excluding
        // it by name, setting the very variable the config asks for made every
        // load fail with "unknown field: found `webhook_secret`" - a gateway
        // that refuses to boot the moment webhooks are actually configured.
        #[allow(clippy::result_large_err)]
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "config.toml",
                &format!(
                    "{AUTH_ON}\n[webhooks]\nurl = \"https://b.example/e\"\n\
                     signing_key_env = \"LUMEN_WEBHOOK_SECRET\"\n"
                ),
            )?;
            jail.set_env("LUMEN_WEBHOOK_SECRET", "whsec-do-not-fold-me");
            jail.set_env("LUMEN_MASTER_KEY", "a".repeat(64));

            let cfg = Config::load(Path::new("config.toml")).expect("must load");
            let hooks = cfg.webhooks.as_ref().expect("block present");
            // The NAME survives; the value never enters the config at all.
            assert_eq!(
                hooks.signing_key_env.as_deref(),
                Some("LUMEN_WEBHOOK_SECRET")
            );
            let rendered = format!("{cfg:?}");
            assert!(!rendered.contains("whsec-do-not-fold-me"), "{rendered}");
            // Sanity: the rest of the env-override mechanism still works.
            jail.set_env("LUMEN_SERVER__PORT", "9191");
            let cfg = Config::load(Path::new("config.toml")).expect("must load");
            assert_eq!(cfg.server.port, 9191);
            Ok(())
        });
    }

    #[test]
    fn only_the_configured_signing_var_is_excluded_from_the_overlay() {
        // The exclusion is by exact name, so an unrelated LUMEN_ typo is still
        // caught rather than silently swallowed. Asserted against the
        // exclusion list itself rather than by setting a bogus environment
        // variable: `figment::Jail` restores the process environment on drop,
        // but tests share that environment while they run, so a deliberately
        // load-breaking variable would leak into whatever runs beside it.
        #[allow(clippy::result_large_err)]
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "config.toml",
                &format!(
                    "{AUTH_ON}\n[webhooks]\nurl = \"https://b.example/e\"\n\
                     signing_key_env = \"LUMEN_WEBHOOK_SECRET\"\n"
                ),
            )?;
            let excluded = secret_env_keys(Path::new("config.toml"));
            assert_eq!(
                excluded,
                ["master_key", "webhook_allowed_hosts", "webhook_secret"]
            );
            Ok(())
        });
    }

    #[test]
    fn a_signing_var_outside_the_lumen_namespace_needs_no_exclusion() {
        // A name the config loader never looks at does not have to be kept out
        // of the overlay, so it must not bloat the exclusion list.
        #[allow(clippy::result_large_err)]
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "config.toml",
                &format!(
                    "{AUTH_ON}\n[webhooks]\nurl = \"https://b.example/e\"\n\
                     signing_key_env = \"BILLING_WEBHOOK_SECRET\"\n"
                ),
            )?;
            assert_eq!(
                secret_env_keys(Path::new("config.toml")),
                ["master_key", "webhook_allowed_hosts"]
            );
            Ok(())
        });
    }

    #[test]
    fn a_lumen_prefixed_signing_var_containing_a_double_underscore_is_rejected() {
        // figment splits LUMEN_ variables into nested keys on `__`, which no
        // by-name exclusion can match - so the shape is refused at validation
        // instead of producing a baffling "unknown field" at boot.
        let err = with_webhooks(
            "url = \"https://b.example/e\"\nsigning_key_env = \"LUMEN_WEBHOOK__SECRET\"",
        )
        .unwrap_err();
        let ConfigError::Validation { message, .. } = err else {
            panic!("expected a validation error");
        };
        assert!(message.contains("must not contain '__'"), "{message}");

        // A non-LUMEN_ name may contain anything: it never enters the overlay.
        assert!(with_webhooks(
            "url = \"https://b.example/e\"\nsigning_key_env = \"MY_APP__SECRET\""
        )
        .is_ok());
    }

    #[test]
    fn no_webhooks_block_means_no_webhooks() {
        // The sovereignty default: absent, not merely disabled.
        assert!(load_str(VALID).unwrap().webhooks.is_none());
        assert!(load_str("").unwrap().webhooks.is_none());
    }

    #[test]
    fn a_webhooks_block_parses_with_its_documented_defaults() {
        let cfg = with_webhooks(r#"url = "https://backend.example.com/lumen/events""#).unwrap();
        let hooks = cfg.webhooks.expect("block present");
        assert_eq!(hooks.url, "https://backend.example.com/lumen/events");
        assert_eq!(hooks.signing_key_env, None);
        assert_eq!(
            hooks.events,
            [EventKind::BudgetThreshold, EventKind::BudgetExhausted]
        );
        assert_eq!(hooks.thresholds, [50, 80, 95]);
        assert_eq!(hooks.channel_capacity, 1_024);
        assert_eq!(hooks.timeout_ms, 5_000);
        assert_eq!(hooks.max_attempts, 5);
        assert_eq!(hooks.retry_base_ms, 500);
    }

    #[test]
    fn every_event_kind_is_addressable_by_its_dotted_name() {
        let cfg = with_webhooks(
            r#"
            url = "https://b.example/e"
            events = ["budget.threshold", "budget.exhausted", "key.disabled", "key.rotated", "key.deleted"]
            "#,
        )
        .unwrap();
        assert_eq!(cfg.webhooks.expect("block present").events, EventKind::ALL);
    }

    #[test]
    fn an_unknown_event_kind_is_rejected() {
        let err = with_webhooks(
            r#"
            url = "https://b.example/e"
            events = ["budget.almost"]
            "#,
        )
        .unwrap_err();
        assert!(matches!(err, ConfigError::Parse { .. }), "{err:?}");
    }

    #[test]
    fn webhooks_require_auth_to_be_enabled() {
        // Every event describes a key or a group, so the block is inert
        // without auth - say so at boot instead of shipping a dead hook.
        let err = load_str("[webhooks]\nurl = \"https://b.example/e\"\n").unwrap_err();
        let ConfigError::Validation { message, .. } = err else {
            panic!("expected a validation error");
        };
        assert!(message.contains("auth.enabled"), "{message}");
    }

    #[test]
    fn a_webhook_url_must_be_a_non_blank_http_url() {
        for (block, expected) in [
            ("url = \"\"", "must not be empty"),
            ("url = \" https://b.example/e \"", "whitespace"),
            ("url = \"ftp://b.example/e\"", "http:// or https://"),
            ("url = \"b.example/e\"", "http:// or https://"),
        ] {
            let err = with_webhooks(block).unwrap_err();
            let ConfigError::Validation { message, .. } = err else {
                panic!("expected a validation error for {block}");
            };
            assert!(message.contains(expected), "{block}: {message}");
        }
    }

    #[test]
    fn an_empty_event_list_is_rejected_rather_than_treated_as_off() {
        let err = with_webhooks(
            r#"
            url = "https://b.example/e"
            events = []
            "#,
        )
        .unwrap_err();
        let ConfigError::Validation { message, .. } = err else {
            panic!("expected a validation error");
        };
        assert!(message.contains("at least one event kind"), "{message}");
    }

    #[test]
    fn thresholds_are_only_required_when_the_threshold_event_is_enabled() {
        // Enabled and empty: an error, because nothing would ever fire.
        let err = with_webhooks(
            r#"
            url = "https://b.example/e"
            events = ["budget.threshold"]
            thresholds = []
            "#,
        )
        .unwrap_err();
        let ConfigError::Validation { message, .. } = err else {
            panic!("expected a validation error");
        };
        assert!(
            message.contains("thresholds must not be empty"),
            "{message}"
        );

        // Not enabled: an empty list is fine.
        assert!(with_webhooks(
            r#"
            url = "https://b.example/e"
            events = ["budget.exhausted"]
            thresholds = []
            "#,
        )
        .is_ok());
    }

    #[test]
    fn thresholds_must_be_percentages_in_1_to_100() {
        for bad in ["0", "101"] {
            let err = with_webhooks(&format!(
                "url = \"https://b.example/e\"\nthresholds = [50, {bad}]"
            ))
            .unwrap_err();
            let ConfigError::Validation { message, .. } = err else {
                panic!("expected a validation error for {bad}");
            };
            assert!(message.contains("1..=100"), "{bad}: {message}");
        }
        // 100 % is legal: an operator may want a signal exactly at the cap.
        assert!(with_webhooks("url = \"https://b.example/e\"\nthresholds = [100]").is_ok());
    }

    #[test]
    fn zero_valued_webhook_knobs_are_rejected() {
        for field in [
            "channel_capacity",
            "timeout_ms",
            "max_attempts",
            "retry_base_ms",
        ] {
            let err =
                with_webhooks(&format!("url = \"https://b.example/e\"\n{field} = 0")).unwrap_err();
            let ConfigError::Validation { message, .. } = err else {
                panic!("expected a validation error for {field}");
            };
            assert!(message.contains(field), "{field}: {message}");
        }
    }

    #[test]
    fn a_blank_signing_key_env_name_is_rejected() {
        for value in ["\"\"", "\"  \"", "\" LUMEN_WEBHOOK_SECRET \""] {
            let err = with_webhooks(&format!(
                "url = \"https://b.example/e\"\nsigning_key_env = {value}"
            ))
            .unwrap_err();
            let ConfigError::Validation { message, .. } = err else {
                panic!("expected a validation error for {value}");
            };
            assert!(message.contains("signing_key_env"), "{value}: {message}");
        }
    }

    #[test]
    fn an_unknown_webhook_field_is_rejected_and_named() {
        let err = with_webhooks("url = \"https://b.example/e\"\nurll = \"typo\"").unwrap_err();
        let ConfigError::Parse { message, .. } = err else {
            panic!("expected a parse error");
        };
        assert!(message.contains("urll"), "{message}");
    }

    #[test]
    fn the_webhook_block_never_holds_a_secret_only_an_env_var_name() {
        // Same contract as provider keys: a config file (and so a `GET
        // /admin/config` response) can never contain the signing secret.
        let cfg = with_webhooks(
            r#"
            url = "https://b.example/e"
            signing_key_env = "LUMEN_WEBHOOK_SECRET"
            "#,
        )
        .unwrap();
        let rendered = format!("{:?}", cfg.webhooks.as_ref().expect("block present"));
        assert!(rendered.contains("LUMEN_WEBHOOK_SECRET"), "{rendered}");
        // Serialising the config (what a control plane would receive) carries
        // the variable NAME and nothing more.
        let serialized = serde_json::to_string(&cfg).expect("config serializes");
        assert!(serialized.contains("LUMEN_WEBHOOK_SECRET"), "{serialized}");
    }

    // ---- Billing usage events (ADR 015) ------------------------------------

    fn with_usage_events(block: &str) -> Result<Config, ConfigError> {
        load_str(&format!("{AUTH_ON}\n[usage_events]\n{block}"))
    }

    const INSTANCE: &str = "0192f3c1-7c2e-7b1a-9f00-3c9d2e4a5b61";

    const UE_OK: &str =
        "url = \"https://lab.example\"\ninstance_id = \"0192f3c1-7c2e-7b1a-9f00-3c9d2e4a5b61\"\n";

    #[test]
    fn usage_events_parse_with_defaults() {
        let cfg = with_usage_events(UE_OK).unwrap();
        let ue = cfg.usage_events.unwrap();
        assert_eq!(ue.batch_size, 500);
        assert_eq!(ue.timeout_ms, 5_000);
        assert_eq!(ue.secret_env, "LAB_INSTANCE_SECRET");
        assert_eq!(ue.secret_env_name(), "LAB_INSTANCE_SECRET");
        assert_eq!(ue.signing_key_env, None);
        assert_eq!(ue.source, None);
        assert_eq!(ue.source_label(), INSTANCE);
        assert_eq!(ue.events_url(), "https://lab.example/internal/events");
        assert_eq!(
            ue.instances_me_url(),
            "https://lab.example/internal/instances/me"
        );
    }

    #[test]
    fn no_usage_events_block_means_no_usage_events() {
        assert!(load_str(VALID).unwrap().usage_events.is_none());
        assert!(load_str("").unwrap().usage_events.is_none());
    }

    #[test]
    fn usage_events_url_trailing_slash_is_not_doubled() {
        let block = UE_OK.replace("https://lab.example", "https://lab.example/");
        let ue = with_usage_events(&block).unwrap().usage_events.unwrap();
        assert_eq!(ue.events_url(), "https://lab.example/internal/events");
    }

    #[test]
    fn usage_events_require_auth() {
        let err = load_str(&format!("[usage_events]\n{UE_OK}")).unwrap_err();
        assert!(
            err.to_string()
                .contains("[usage_events] requires auth.enabled = true"),
            "{err}"
        );
    }

    #[test]
    fn usage_events_reject_plain_http_to_a_public_host() {
        for (url, ok) in [
            ("http://lab.example", false),
            ("http://127.0.0.1:8091", true),
            ("http://10.0.0.5", true),
            ("http://localhost:8091", true),
            ("http://[::1]:8091", true),
            ("http://172.16.0.1", true),
            ("http://192.168.1.10", true),
            ("ftp://lab.example", false),
        ] {
            let block = UE_OK.replace("https://lab.example", url);
            assert_eq!(with_usage_events(&block).is_ok(), ok, "{url}");
        }
    }

    #[test]
    fn usage_events_url_rejects_userinfo_query_and_fragment() {
        // Credentials in the URL would reach logs and Debug; a query or a
        // fragment would be mangled by the `/internal/events` suffix.
        for url in [
            "https://admin:s3cr3t@lab.example",
            "https://admin@lab.example",
            "https://lab.example?token=x",
            "https://lab.example/?a=1",
            "https://lab.example#frag",
        ] {
            let block = UE_OK.replace("https://lab.example", url);
            let err = with_usage_events(&block).unwrap_err().to_string();
            assert!(err.contains("usage_events.url"), "{url}: {err}");
            assert!(!err.contains("s3cr3t"), "the URL is never echoed: {err}");
        }
        let block = UE_OK.replace("https://lab.example", "https://lab.example/base/");
        assert!(with_usage_events(&block).is_ok(), "a path stays allowed");
    }

    #[test]
    fn usage_events_bound_their_knobs() {
        for bad in [
            "source = \"\"",
            "source = \"has space\"",
            "batch_size = 0",
            "batch_size = 501",
            "timeout_ms = 50",
            "secret_env = \"\"",
            "secret_env = \"  \"",
            "secret_env = \" LAB_INSTANCE_SECRET \"",
            "signing_key_env = \"\"",
            "instance_id = \"acme\"",
            "instance_id = \"\"",
        ] {
            let key = bad.split(" =").next().unwrap();
            let mut lines: Vec<&str> = UE_OK.lines().filter(|l| !l.starts_with(key)).collect();
            lines.push(bad);
            let block = lines.join("\n");
            let err = with_usage_events(&block).unwrap_err().to_string();
            assert!(err.contains(key), "{bad}: {err}");
        }
        // No instance id at all: refused, naming both spellings.
        let err = with_usage_events("url = \"https://lab.example\"\n")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("instance_id") && err.contains("LAB_INSTANCE_ID"),
            "{err}"
        );
    }

    #[test]
    fn a_signing_key_env_alias_is_accepted() {
        let block = format!("{UE_OK}signing_key_env = \"LUMEN_UE_SECRET\"\n");
        let ue = with_usage_events(&block).unwrap().usage_events.unwrap();
        assert_eq!(ue.secret_env_name(), "LUMEN_UE_SECRET", "the alias wins");
    }

    #[test]
    fn lab_env_vars_create_the_block_when_the_toml_has_none() {
        let mut cfg = load_str(AUTH_ON).unwrap();
        assert!(cfg.usage_events.is_none());
        apply_lab_env(&mut cfg, |name| match name {
            "LAB_URL" => Some("https://lab.example/".to_owned()),
            "LAB_INSTANCE_ID" => Some(INSTANCE.to_owned()),
            _ => None,
        });
        let ue = cfg.usage_events.as_ref().unwrap();
        assert_eq!(ue.url, "https://lab.example/");
        assert_eq!(ue.instance_id.as_deref(), Some(INSTANCE));
        assert_eq!(ue.secret_env, "LAB_INSTANCE_SECRET");
        assert!(cfg.validate("test").is_ok());
    }

    #[test]
    fn lab_env_vars_win_over_the_toml_block() {
        let mut cfg = with_usage_events(UE_OK).unwrap();
        apply_lab_env(&mut cfg, |name| match name {
            "LAB_URL" => Some("https://other.example".to_owned()),
            "LAB_INSTANCE_ID" => Some("0192f3c1-7c2e-7b1a-9f00-3c9d2e4a5b62".to_owned()),
            _ => None,
        });
        let ue = cfg.usage_events.as_ref().unwrap();
        assert_eq!(ue.url, "https://other.example");
        assert_eq!(
            ue.instance_id.as_deref(),
            Some("0192f3c1-7c2e-7b1a-9f00-3c9d2e4a5b62")
        );
        // Blank values are ignored, not applied.
        apply_lab_env(&mut cfg, |_| Some("  ".to_owned()));
        assert_eq!(
            cfg.usage_events.as_ref().unwrap().url,
            "https://other.example"
        );
        // Nothing set: nothing created.
        let mut bare = load_str(AUTH_ON).unwrap();
        apply_lab_env(&mut bare, |_| None);
        assert!(bare.usage_events.is_none());
    }

    /// Load `toml` through the real load path with `env` as the only
    /// `LAB_*` variables.
    fn load_with_lab_env(toml: &str, env: &[(&str, &str)]) -> Result<Config, ConfigError> {
        let figment = Figment::new().merge(Toml::string(toml));
        Config::from_figment_with_env(&figment, "test.toml", |name| {
            env.iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| (*v).to_owned())
        })
    }

    #[test]
    fn lab_instance_id_without_lab_url_is_refused_naming_lab_url() {
        let err = load_with_lab_env(AUTH_ON, &[("LAB_INSTANCE_ID", INSTANCE)])
            .unwrap_err()
            .to_string();
        assert!(err.contains("LAB_URL"), "{err}");
        assert!(err.contains("usage_events.url"), "{err}");
        // A blank TOML url gets the same message.
        let err = with_usage_events(&format!("url = \"  \"\ninstance_id = \"{INSTANCE}\"\n"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("LAB_URL"), "{err}");
        // A TOML url plus the env instance id keeps working.
        let toml = format!("{AUTH_ON}\n[usage_events]\nurl = \"https://lab.example\"\n");
        let cfg = load_with_lab_env(&toml, &[("LAB_INSTANCE_ID", INSTANCE)]).unwrap();
        assert_eq!(
            cfg.usage_events.unwrap().instance_id.as_deref(),
            Some(INSTANCE)
        );
    }

    #[test]
    fn lab_env_vars_are_validated_on_the_load_path() {
        let err = load_with_lab_env(
            AUTH_ON,
            &[
                ("LAB_URL", "https://lab.example"),
                ("LAB_INSTANCE_ID", "acme"),
            ],
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("instance_id"), "{err}");
        let cfg = load_with_lab_env(
            AUTH_ON,
            &[
                ("LAB_URL", "https://lab.example"),
                ("LAB_INSTANCE_ID", INSTANCE),
            ],
        )
        .unwrap();
        let ue = cfg.usage_events.unwrap();
        assert_eq!(ue.instance_id.as_deref(), Some(INSTANCE));
        assert_eq!(ue.url, "https://lab.example");
    }

    #[test]
    fn usage_events_are_boot_layer() {
        let doc = format!("[usage_events]\n{UE_OK}");
        assert!(ensure_boot_only(&doc, "boot").is_ok());
        assert!(ensure_dynamic_only(&doc, "dynamic").is_err());
        let changed = doc.replace("lab.example", "lab2.example");
        assert_eq!(boot_layer_diff(&doc, &changed).unwrap(), ["usage_events"]);
    }

    #[test]
    fn a_lumen_prefixed_usage_events_signing_var_is_excluded_from_the_overlay() {
        // Same contract as the webhook secret: the operator-chosen variable
        // is a process secret, not a config field, so it must be kept out of
        // figment's LUMEN_ overlay or `deny_unknown_fields` fails every load.
        // Both spellings are peeked; the default LAB_INSTANCE_SECRET has no
        // LUMEN_ prefix and never collides.
        #[allow(clippy::result_large_err)]
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "config.toml",
                &format!(
                    "{AUTH_ON}\n[usage_events]\n{UE_OK}secret_env = \"LUMEN_UE_SECRET\"\nsigning_key_env = \"LUMEN_UE_OLD\"\n"
                ),
            )?;
            assert_eq!(
                secret_env_keys(Path::new("config.toml")),
                ["master_key", "webhook_allowed_hosts", "ue_secret", "ue_old"]
            );
            Ok(())
        });
    }

    #[test]
    fn valid_config_parses_and_resolves_defaults() {
        let cfg = load_str(VALID).unwrap();
        assert_eq!(cfg.server.port, 8080);
        assert_eq!(cfg.server.body_limit, 10 * 1024 * 1024); // default applied
        assert_eq!(cfg.providers.len(), 1);
        let models = &cfg.providers[0].models;
        assert_eq!(models[0].upstream_for("openai-main"), "gpt-4o-2024-08-06");
        // upstream_id defaults to the id without its provider prefix when omitted
        assert_eq!(models[1].upstream_for("openai-main"), "text-embed");
    }

    #[test]
    fn empty_config_uses_all_defaults() {
        let cfg = load_str("").unwrap();
        assert_eq!(cfg.server.host, "127.0.0.1");
        assert_eq!(cfg.server.port, 8080);
        assert!(cfg.providers.is_empty(), "{:?}", cfg.providers);
    }

    #[test]
    fn unknown_field_is_rejected_and_named() {
        let err = load_str("[server]\nportt = 9090\n").unwrap_err();
        let msg = err.to_string();
        // figment/serde names the unknown key.
        assert!(
            msg.contains("portt"),
            "message should name the field: {msg}"
        );
    }

    /// Regression test: `figment::Error`'s own `Display` appends
    /// `" in {source} {name}"` (e.g. `" in /tmp/x/bad.toml TOML file"`) to a
    /// parse failure. `ConfigError::Parse.message` used to be that full
    /// string verbatim, so a caller who only has `message` (not `path`) -
    /// exactly the situation `admin::describe_rejection` is in when scrubbing
    /// a `PUT /admin/config` rejection - saw figment's own copy of the path,
    /// which is the STAGED `.tmp` file during a `PUT`, not anything the
    /// operator wrote. `Config::load` on a real file (not `Toml::string`, so
    /// figment's `source` is a genuine path) exercises this directly.
    #[test]
    fn parse_error_message_has_no_redundant_path_but_keeps_the_position() {
        let dir = std::env::temp_dir().join(format!(
            "lumen-config-parse-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let path = dir.join("bad.toml");
        std::fs::write(&path, "this is not valid toml {{{").expect("write bad config");

        let err = Config::load(&path).expect_err("malformed TOML must be rejected");
        let ConfigError::Parse { message, .. } = &err else {
            panic!("expected a Parse error, got {err:?}");
        };
        assert!(
            !message.contains(&path.display().to_string()),
            "the message must not repeat figment's own copy of the file path: {message}"
        );
        assert!(
            !message.contains("TOML file"),
            "the message must not carry figment's source-kind tag: {message}"
        );
        assert!(
            message.to_lowercase().contains("line"),
            "the message must still name the offending line/column: {message}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A document whose only defect sits next to operator prompt text
    /// (`remap.instructions`, never logged anywhere else).
    const PROMPT_SENTINEL: &str = "SENTINEL-OPERATOR-PROMPT";

    /// A syntax error on the line that holds the prompt text.
    fn doc_with_a_syntax_error_on_a_prompt_line() -> String {
        format!(
            "[[virtual_models]]\nid = \"acme/rerank\"\ncapability = \"rerank\"\n\
             strategy = \"single\"\ntargets = [{{ model = \"typesafe/jev\", remap = {{ \
             instructions = \"{PROMPT_SENTINEL}\" oops }} }}]\n"
        )
    }

    /// A type error whose offending value IS the prompt text: `remap` given
    /// as a bare string instead of a table.
    fn doc_with_a_type_error_on_a_prompt_value() -> String {
        format!(
            "[[virtual_models]]\nid = \"acme/rerank\"\ncapability = \"rerank\"\n\
             strategy = \"single\"\ntargets = [{{ model = \"typesafe/jev\", remap = \
             \"{PROMPT_SENTINEL}\" }}]\n"
        )
    }

    /// What the pinned toml 0.8 / figment 0.10 print, confirmed here so the
    /// reason for [`ConfigError::log_summary`] cannot silently go stale: a
    /// syntax error renders the offending source LINE, a type error the
    /// offending VALUE. Both are document content, and a document holds
    /// operator prompt text, so the full message is for the client that sent
    /// the document and never for a log line.
    #[test]
    fn parse_error_messages_embed_document_content() {
        for doc in [
            doc_with_a_syntax_error_on_a_prompt_line(),
            doc_with_a_type_error_on_a_prompt_value(),
        ] {
            let err = load_str(&doc).unwrap_err();
            assert!(err.to_string().contains(PROMPT_SENTINEL), "{err}");
            let err = boot_view(&doc, "candidate").unwrap_err();
            assert!(err.to_string().contains(PROMPT_SENTINEL), "{err}");
        }
        let err = ensure_dynamic_only(&doc_with_a_syntax_error_on_a_prompt_line(), "candidate")
            .unwrap_err();
        assert!(err.to_string().contains(PROMPT_SENTINEL), "{err}");
    }

    #[test]
    fn the_log_summary_of_a_syntax_error_has_the_position_and_no_content() {
        let doc = doc_with_a_syntax_error_on_a_prompt_line();
        for summary in [
            load_str(&doc).unwrap_err().log_summary(),
            boot_view(&doc, "candidate").unwrap_err().log_summary(),
            ensure_dynamic_only(&doc, "candidate")
                .unwrap_err()
                .log_summary(),
        ] {
            assert!(!summary.contains(PROMPT_SENTINEL), "{summary}");
            assert!(!summary.contains("typesafe/jev"), "{summary}");
            assert!(summary.contains("line 5, column 90"), "{summary}");
        }
    }

    #[test]
    fn the_log_summary_of_a_type_error_has_the_kind_and_key_and_no_content() {
        let doc = doc_with_a_type_error_on_a_prompt_value();
        for summary in [
            load_str(&doc).unwrap_err().log_summary(),
            boot_view(&doc, "candidate").unwrap_err().log_summary(),
        ] {
            assert!(!summary.contains(PROMPT_SENTINEL), "{summary}");
            assert!(summary.contains("invalid type"), "{summary}");
            assert!(summary.contains("found string"), "{summary}");
            assert!(
                summary.contains("virtual_models.0.targets.0.remap"),
                "{summary}"
            );
        }
    }

    #[test]
    fn the_log_summary_withholds_offending_values_but_keeps_key_names() {
        // An unknown enum variant: the value is withheld, the key is named.
        let summary = load_str("[[providers]]\nname = \"x\"\nkind = \"SENTINEL-KIND\"\n")
            .unwrap_err()
            .log_summary();
        assert!(!summary.contains("SENTINEL-KIND"), "{summary}");
        assert!(summary.contains("unknown variant"), "{summary}");
        assert!(summary.contains("providers.0.kind"), "{summary}");
        // An unknown field is a key NAME, which is what the operator needs.
        let summary = load_str("[server]\nprot = 1\n").unwrap_err().log_summary();
        assert!(summary.contains("unknown field"), "{summary}");
        assert!(summary.contains("prot"), "{summary}");
        // Validation messages are hand-written and name fields only.
        let err = load_str("[server]\nport = 0\n").unwrap_err();
        assert_eq!(err.log_summary(), err.to_string());
    }

    #[test]
    fn toml_position_counts_lines_and_columns_from_one() {
        assert_eq!(
            toml_position("a = 1\nb = 2\n", Some(8..9)),
            "line 2, column 3"
        );
        assert_eq!(toml_position("a = 1", Some(0..1)), "line 1, column 1");
        // Past the end (or no span at all) never panics.
        assert_eq!(toml_position("a", Some(40..41)), "line 1, column 2");
        assert_eq!(toml_position("a", None), "an unknown position");
    }

    #[test]
    fn invalid_port_zero_is_rejected_and_named() {
        let err = load_str("[server]\nport = 0\n").unwrap_err();
        assert!(matches!(err, ConfigError::Validation { .. }));
        assert!(err.to_string().contains("port"));
    }

    #[test]
    fn out_of_range_port_is_rejected() {
        let err = load_str("[server]\nport = 99999\n").unwrap_err();
        assert!(matches!(err, ConfigError::Parse { .. }));
    }

    #[test]
    fn unknown_provider_kind_is_rejected() {
        let toml = "[[providers]]\nname = \"x\"\nkind = \"not_a_provider\"\n";
        let err = load_str(toml).unwrap_err();
        assert!(matches!(err, ConfigError::Parse { .. }));
    }

    #[test]
    fn duplicate_model_id_is_rejected_and_named() {
        // Ids carry their provider's name, so two providers can no longer
        // collide; a provider declaring one id twice still does.
        let toml = r#"
            [[providers]]
            name = "provider-one"
            kind = "openai"
            [[providers.models]]
            id = "provider-one/dup"
            capabilities = ["embed"]
            [[providers.models]]
            id = "provider-one/dup"
            capabilities = ["chat"]
        "#;
        let err = load_str(toml).unwrap_err();
        let msg = err.to_string();
        assert!(matches!(err, ConfigError::Validation { .. }));
        assert!(msg.contains("provider-one/dup"), "{msg}");
        assert!(msg.contains("duplicate model id"), "{msg}");
    }

    #[test]
    fn release_date_parses_and_reaches_the_registry_spec() {
        let config = load_str(
            r#"
            [[providers]]
            name = "openai"
            kind = "openai"
            api_key_env = "OPENAI_API_KEY"
            [[providers.models]]
            id = "openai/gpt-4o"
            capabilities = ["chat"]
            release_date = "2024-05-13"
            [[providers.models]]
            id = "openai/undated"
            capabilities = ["chat"]
            [[providers.models]]
            id = "openai/unquoted"
            capabilities = ["chat"]
            release_date = 2025-02-27
            "#,
        )
        .expect("valid");
        let specs = config.provider_specs();
        let models = &specs[0].models;
        assert_eq!(
            models[0].release_date.map(|d| d.to_string()).as_deref(),
            Some("2024-05-13")
        );
        assert_eq!(models[1].release_date, None);
        // A native (unquoted) TOML date literal is accepted too.
        assert_eq!(
            models[2].release_date.map(|d| d.to_string()).as_deref(),
            Some("2025-02-27")
        );
    }

    #[test]
    fn unquoted_release_date_parses_on_the_toml_crate_path_too() {
        // `config_edit` (DB mode, admin upserts) parses with the `toml`
        // crate directly rather than figment; both must agree.
        let m: ModelConfig = toml::from_str(
            r#"
            id = "gpt-4o"
            capabilities = ["chat"]
            release_date = 2024-05-13
            "#,
        )
        .expect("valid");
        assert_eq!(
            m.release_date.map(|d| d.to_string()).as_deref(),
            Some("2024-05-13")
        );
    }

    #[test]
    fn invalid_release_date_is_rejected_at_load() {
        for bad in [
            r#""2024-02-30""#,
            r#""May 13, 2024""#,
            "20240513",
            // Unquoted TOML datetime / time literals are not dates.
            "2024-05-13T00:00:00",
            "2024-05-13T00:00:00Z",
            "10:30:00",
            r#"{ "$__toml_private_datetime" = "nope" }"#,
        ] {
            let err = load_str(&format!(
                r#"
                [[providers]]
                name = "openai"
                kind = "openai"
                api_key_env = "OPENAI_API_KEY"
                [[providers.models]]
                id = "openai/gpt-4o"
                capabilities = ["chat"]
                release_date = {bad}
                "#
            ))
            .expect_err("rejected");
            let msg = err.to_string();
            assert!(
                msg.contains("release") || msg.contains("date"),
                "{bad}: {msg}"
            );
        }
    }

    #[test]
    fn multiple_aliases_may_share_one_upstream_id() {
        // Two distinct public ids, both mapped to the same upstream model.
        let toml = r#"
            [[providers]]
            name = "openai"
            kind = "openai"
            [[providers.models]]
            id = "openai/fast-embed"
            upstream_id = "text-embedding-3-small"
            capabilities = ["embed"]
            [[providers.models]]
            id = "openai/cheap-embed"
            upstream_id = "text-embedding-3-small"
            capabilities = ["embed"]
        "#;
        let cfg = load_str(toml).unwrap();
        let models = &cfg.providers[0].models;
        assert_eq!(models[0].resolved_upstream_id(), "text-embedding-3-small");
        assert_eq!(models[1].resolved_upstream_id(), "text-embedding-3-small");
    }

    #[test]
    fn model_without_capability_is_rejected() {
        let toml = r#"
            [[providers]]
            name = "a"
            kind = "openai"
            [[providers.models]]
            id = "a/m"
            capabilities = []
        "#;
        let err = load_str(toml).unwrap_err();
        assert!(err.to_string().contains("capability"));
    }

    #[test]
    fn auth_section_defaults_are_off_and_sane() {
        let cfg = load_str("").unwrap();
        assert!(!cfg.auth.enabled);
        assert_eq!(cfg.auth.flush_interval_ms, 10_000);
        assert_eq!(cfg.auth.usage_channel_capacity, 10_000);
        assert_eq!(cfg.auth.usage_batch_max, 500);
        assert_eq!(cfg.auth.usage_flush_ms, 2_000);
        assert_eq!(cfg.auth.retention_days, 30);
        assert!(
            cfg.telemetry.metadata_labels.is_empty(),
            "{:?}",
            cfg.telemetry.metadata_labels
        );
    }

    #[test]
    fn enabled_auth_rejects_zero_knobs() {
        let err = load_str("[auth]\nenabled = true\nflush_interval_ms = 0\n").unwrap_err();
        assert!(err.to_string().contains("flush_interval_ms"));
        let err = load_str("[auth]\nenabled = true\nretention_days = 0\n").unwrap_err();
        assert!(err.to_string().contains("retention_days"));
    }

    #[test]
    fn disabled_auth_ignores_zero_knobs() {
        // The section is inert when disabled; don't block boot on it.
        assert!(load_str("[auth]\nenabled = false\nflush_interval_ms = 0\n").is_ok());
    }

    #[test]
    fn metadata_labels_must_be_valid_and_not_reserved() {
        let err = load_str("[telemetry]\nmetadata_labels = [\"not ok\"]\n").unwrap_err();
        assert!(err.to_string().contains("not ok"));
        let err = load_str("[telemetry]\nmetadata_labels = [\"model\"]\n").unwrap_err();
        assert!(err.to_string().contains("built-in"));
        let err = load_str("[telemetry]\nmetadata_labels = [\"team\", \"team\"]\n").unwrap_err();
        assert!(err.to_string().contains("duplicate"));
        assert!(load_str("[telemetry]\nmetadata_labels = [\"team\", \"env_1\"]\n").is_ok());
    }

    #[test]
    fn model_prices_parse_and_negative_prices_are_rejected() {
        let toml = r#"
            [[providers]]
            name = "openai"
            kind = "openai"
            [[providers.models]]
            id = "openai/gpt"
            capabilities = ["chat"]
            cost_per_1m_input = 2.5
            cost_per_1m_output = 10.0
        "#;
        let cfg = load_str(toml).unwrap();
        assert_eq!(cfg.providers[0].models[0].cost_per_1m_input, Some(2.5));

        let bad = toml.replace("2.5", "-1.0");
        let err = load_str(&bad).unwrap_err();
        assert!(err.to_string().contains("cost_per_1m_input"));
    }

    #[test]
    fn cache_prices_are_optional_and_validated() {
        let toml = r#"
            [[providers]]
            name = "anthropic"
            kind = "anthropic"
            [[providers.models]]
            id = "anthropic/claude"
            capabilities = ["chat"]
            cost_per_1m_input = 3.0
            cost_per_1m_output = 15.0
            cost_per_1m_cached_input = 0.3
            cost_per_1m_cache_write = 3.75
        "#;
        let cfg = load_str(toml).unwrap();
        let model = &cfg.providers[0].models[0];
        assert_eq!(model.cost_per_1m_cached_input, Some(0.3));
        assert_eq!(model.cost_per_1m_cache_write, Some(3.75));

        // Unset by default, and absent from a serialised model.
        let plain = ModelConfig::minimal("anthropic/claude");
        assert_eq!(plain.cost_per_1m_cached_input, None);
        assert_eq!(plain.cost_per_1m_cache_write, None);
        let json = serde_json::to_string(&plain).unwrap();
        assert!(!json.contains("cache"), "{json}");

        for (value, field) in [
            ("0.3", "cost_per_1m_cached_input"),
            ("3.75", "cost_per_1m_cache_write"),
        ] {
            let bad = toml.replace(&format!("{field} = {value}"), &format!("{field} = -1.0"));
            let err = load_str(&bad).unwrap_err();
            assert!(err.to_string().contains(field), "{err}");
        }
    }

    #[test]
    fn missing_config_file_is_an_error_not_silent_defaults() {
        let err = Config::load(Path::new("/tmp/lumen-does-not-exist-xyz.toml")).unwrap_err();
        assert!(matches!(err, ConfigError::NotFound { .. }));
        assert!(err.to_string().contains("not found"));
    }

    #[test]
    fn env_var_overrides_file_value() {
        // The closure must return `figment::Error`, whose size we don't control.
        #[allow(clippy::result_large_err)]
        figment::Jail::expect_with(|jail| {
            jail.create_file("config.toml", VALID)?;
            jail.set_env("LUMEN_SERVER__PORT", "9090");
            let cfg = Config::load(Path::new("config.toml")).unwrap();
            assert_eq!(cfg.server.port, 9090);
            Ok(())
        });
    }

    #[test]
    fn master_key_env_var_is_never_folded_into_the_config() {
        // LUMEN_MASTER_KEY is a secret consumed directly by `boot_auth_stack`
        // via `std::env::var`, never a config field. Setting it (as any real
        // `auth.enabled = true` deployment must) previously made `Config::load`
        // - and therefore `--check-config` and every real boot - fail with
        // "unknown field: found 'master_key'" because `Config` denies unknown
        // fields. This must load cleanly and must not surface `master_key`
        // anywhere in the parsed config.
        #[allow(clippy::result_large_err)]
        figment::Jail::expect_with(|jail| {
            jail.create_file("config.toml", VALID)?;
            jail.set_env(
                "LUMEN_MASTER_KEY",
                "a".repeat(64), // 64 hex chars, matches the real format
            );
            let cfg = Config::load(Path::new("config.toml")).unwrap();
            // Sanity: the rest of the env-override mechanism still works.
            assert_eq!(cfg.server.port, 8080);
            Ok(())
        });
    }

    #[test]
    fn webhook_allowed_hosts_env_var_is_never_folded_into_the_config() {
        // LUMEN_WEBHOOK_ALLOWED_HOSTS is read once at boot by `main.rs`, not a
        // config field; like LUMEN_MASTER_KEY it must not trip the
        // deny-unknown-fields env overlay.
        #[allow(clippy::result_large_err)]
        figment::Jail::expect_with(|jail| {
            jail.create_file("config.toml", VALID)?;
            jail.set_env("LUMEN_WEBHOOK_ALLOWED_HOSTS", "lab.internal,.corp");
            let cfg = Config::load(Path::new("config.toml")).unwrap();
            assert_eq!(cfg.server.port, 8080);
            Ok(())
        });
    }

    #[test]
    fn config_never_holds_a_secret_only_env_var_names() {
        let cfg = load_str(VALID).unwrap();
        // The config references the key by env var NAME, never a value.
        assert_eq!(
            cfg.providers[0].api_key_env.as_deref(),
            Some("OPENAI_API_KEY")
        );
        // Debug output contains the var name but no key material could exist.
        let dbg = format!("{cfg:?}");
        assert!(dbg.contains("OPENAI_API_KEY"));
    }

    #[test]
    fn the_systemone_spellings_are_reported_for_a_boot_warning() {
        let figment = Figment::new().merge(Toml::string(
            r#"
            [[providers]]
            name = "typesafe"
            kind = "typesafe"
            [[providers.models]]
            id = "typesafe/jev"
            capabilities = ["systemone"]
            [[virtual_models]]
            id = "lumen/jev-vm"
            capability = "systemone"
            strategy = "single"
            targets = [{ model = "typesafe/jev" }]
            [[virtual_models]]
            id = "lumen/rr"
            capability = "rerank"
            strategy = "single"
            targets = [{ model = "typesafe/jev", remap = { strategy = "noul" } }]
        "#,
        ));
        let found = legacy_spellings(&figment);
        assert_eq!(found.len(), 3, "{found:?}");
        assert!(found
            .iter()
            .any(|s| s.contains("model 'typesafe/jev'") && s.contains("\"decisions\"")));
        assert!(found
            .iter()
            .any(|s| s.contains("virtual model 'lumen/jev-vm'")));
        assert!(found
            .iter()
            .any(|s| s.contains("virtual model 'lumen/rr'") && s.contains("\"predicate\"")));
    }

    #[test]
    fn config_debug_never_prints_preset_or_remap_text() {
        // Parsed only (a legacy rerank block would fail validation): Debug is
        // the leak surface, whatever the load outcome.
        let cfg: Config = toml::from_str(
            r#"
            [[providers]]
            name = "typesafe"
            kind = "typesafe"
            [[providers.models]]
            id = "typesafe/jev"
            capabilities = ["decisions"]
            [providers.models.rerank]
            instructions = "SENTINEL-LEGACY"
            criteria.true = "SENTINEL-LEGACY-YES"

            [[virtual_models]]
            id = "acme/chat"
            capability = "chat"
            strategy = "single"
            preset = { system_prompt = "SENTINEL-PROMPT" }
            targets = [{ model = "openai-main/gpt-4o" }]

            [[virtual_models]]
            id = "acme/rerank"
            capability = "rerank"
            strategy = "single"
            targets = [{ model = "typesafe/jev", remap = { context = "SENTINEL-CONTEXT", instructions = "SENTINEL-REMAP" } }]
            "#,
        )
        .unwrap();
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("SENTINEL"), "{dbg}");
        assert!(dbg.contains("acme/rerank"), "{dbg}");
    }

    #[test]
    fn shipped_example_config_is_valid() {
        // Guards against the example rotting (a malformed example bit us before).
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../config.example.toml");
        let cfg = Config::load(Path::new(path)).expect("config.example.toml must parse");
        // Sanity: it exercises every rerank provider kind added in M3.
        for kind in [
            ProviderKind::Cohere,
            ProviderKind::Jina,
            ProviderKind::Voyage,
            ProviderKind::Tei,
        ] {
            assert!(
                cfg.providers.iter().any(|p| p.kind == kind),
                "example should demo {kind:?}"
            );
        }
    }

    #[test]
    fn resilience_defaults_are_sane_and_off() {
        let cfg = load_str("").unwrap();
        assert_eq!(cfg.resilience.retry_max_attempts, 3);
        assert_eq!(cfg.resilience.retry_base_ms, 200);
        assert_eq!(cfg.resilience.retry_max_ms, 5_000);
        assert_eq!(cfg.resilience.retry_after_max_ms, 60_000);
        assert_eq!(cfg.resilience.circuit_failure_threshold, 5);
        assert_eq!(cfg.resilience.circuit_cooldown_ms, 30_000);
        assert_eq!(cfg.resilience.connect_timeout_ms, 5_000);
        assert_eq!(cfg.resilience.total_timeout_ms, 600_000);
        assert!(!cfg.resilience.health_check_enabled);
    }

    #[test]
    fn resilience_rejects_zero_knobs() {
        let err = load_str("[resilience]\nretry_max_attempts = 0\n").unwrap_err();
        assert!(err.to_string().contains("retry_max_attempts"));
        let err = load_str("[resilience]\ntotal_timeout_ms = 0\n").unwrap_err();
        assert!(err.to_string().contains("total_timeout_ms"));
        let err = load_str("[resilience]\nretry_after_max_ms = 0\n").unwrap_err();
        assert!(err.to_string().contains("retry_after_max_ms"));
    }

    #[test]
    fn provider_retry_overrides_parse_and_reject_zero() {
        let base = r#"
            [[providers]]
            name = "hf"
            kind = "tei"
            base_url = "http://127.0.0.1:9"
            EXTRA
            [[providers.models]]
            id = "hf/bge-m3"
            capabilities = ["embed"]
        "#;
        let cfg = load_str(&base.replace(
            "EXTRA",
            "retry_max_attempts = 6\nretry_base_ms = 1000\nretry_max_ms = 15000\nretry_after_max_ms = 120000",
        ))
        .unwrap();
        let p = &cfg.providers[0];
        assert_eq!(p.retry_max_attempts, Some(6));
        assert_eq!(p.retry_base_ms, Some(1000));
        assert_eq!(p.retry_max_ms, Some(15_000));
        assert_eq!(p.retry_after_max_ms, Some(120_000));
        for field in [
            "retry_max_attempts",
            "retry_base_ms",
            "retry_max_ms",
            "retry_after_max_ms",
        ] {
            let err = load_str(&base.replace("EXTRA", &format!("{field} = 0"))).unwrap_err();
            assert!(err.to_string().contains(field), "{field}: {err}");
        }
    }

    const LEGACY_FALLBACK: &str = r#"
        [[providers]]
        name = "openai"
        kind = "openai"
        [[providers.models]]
        id = "openai/gpt-4o"
        capabilities = ["chat"]
        fallbacks = ["claude"]
        [[providers.models]]
        id = "openai/claude"
        capabilities = ["chat"]
    "#;

    #[test]
    fn legacy_fallbacks_are_rejected_with_the_migration_hint() {
        let err = load_str(LEGACY_FALLBACK).unwrap_err().to_string();
        assert!(
            err.contains("`fallbacks`") && err.contains("lumen config migrate"),
            "{err}"
        );
        assert!(
            err.contains("openai/gpt-4o") && err.contains("[[virtual_models]]"),
            "{err}"
        );
    }

    #[test]
    fn a_typesafe_reranker_is_rejected_with_the_migration_hint() {
        let err = load_str(
            r#"
            [[providers]]
            name = "typesafe"
            kind = "typesafe"
            api_key_env = "TYPESAFE_API_KEY"
            [[providers.models]]
            id = "typesafe/jev-rerank"
            upstream_id = "jev-latest"
            capabilities = ["rerank"]
        "#,
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("jev-rerank")
                && err.contains("lumen config migrate")
                && err.contains("remap"),
            "{err}"
        );
    }

    #[test]
    fn a_legacy_rerank_block_is_rejected_on_any_kind() {
        for (kind, caps) in [("typesafe", r#"["rerank"]"#), ("cohere", r#"["rerank"]"#)] {
            let err = load_str(&format!(
                r#"
                [[providers]]
                name = "p"
                kind = "{kind}"
                api_key_env = "KEY"
                [[providers.models]]
                id = "p/m"
                capabilities = {caps}
                [providers.models.rerank]
                instructions = "q"
                "#
            ))
            .unwrap_err()
            .to_string();
            assert!(
                err.contains("`[providers.models.rerank]`") && err.contains("lumen config migrate"),
                "{kind}: {err}"
            );
        }
    }

    #[test]
    fn the_same_routing_expressed_as_a_virtual_model_loads() {
        let cfg = load_str(
            r#"
            [[providers]]
            name = "openai"
            kind = "openai"
            [[providers.models]]
            id = "openai/gpt-4o"
            capabilities = ["chat"]
            [[providers.models]]
            id = "openai/claude"
            capabilities = ["chat"]
            [[virtual_models]]
            id = "lumen/gpt-4o"
            capability = "chat"
            strategy = "fallback"
            targets = [{ model = "openai/gpt-4o" }, { model = "openai/claude" }]
        "#,
        )
        .unwrap();
        assert!(cfg.routing_table().unwrap().0.get("lumen/gpt-4o").is_some());
    }

    #[test]
    fn per_provider_timeout_overrides_parse_and_map() {
        let toml = r#"
            [[providers]]
            name = "slowvendor"
            kind = "openai"
            first_token_timeout_ms = 60000
            total_timeout_ms = 120000
            [[providers.models]]
            id = "slowvendor/gpt"
            capabilities = ["chat"]
        "#;
        let cfg = load_str(toml).unwrap();
        let overrides = cfg.model_timeout_overrides();
        assert_eq!(
            overrides.get("slowvendor/gpt"),
            Some(&(Some(60_000), Some(120_000)))
        );
    }

    #[test]
    fn per_provider_connect_timeout_parses_and_reaches_the_spec() {
        let toml = r#"
            [[providers]]
            name = "flakyvendor"
            kind = "openai"
            connect_timeout_ms = 250
            [[providers.models]]
            id = "flakyvendor/gpt"
            capabilities = ["chat"]
        "#;
        let cfg = load_str(toml).unwrap();
        assert_eq!(cfg.providers[0].connect_timeout_ms, Some(250));
        let specs = cfg.provider_specs();
        assert_eq!(specs[0].connect_timeout_ms, Some(250));
    }

    #[test]
    fn per_provider_connect_timeout_of_zero_is_rejected() {
        let toml = r#"
            [[providers]]
            name = "vendor"
            kind = "openai"
            connect_timeout_ms = 0
            [[providers.models]]
            id = "vendor/gpt"
            capabilities = ["chat"]
        "#;
        let err = load_str(toml).unwrap_err();
        assert!(err.to_string().contains("connect_timeout_ms"));
    }

    #[test]
    fn azure_api_version_parses_and_reaches_the_spec() {
        let toml = r#"
            [[providers]]
            name = "azure"
            kind = "azure"
            base_url = "https://my-resource.openai.azure.com"
            api_version = "2025-01-01-preview"
            [[providers.models]]
            id = "azure/gpt"
            capabilities = ["chat"]
        "#;
        let cfg = load_str(toml).unwrap();
        assert_eq!(
            cfg.providers[0].api_version.as_deref(),
            Some("2025-01-01-preview")
        );
        let specs = cfg.provider_specs();
        assert_eq!(specs[0].api_version.as_deref(), Some("2025-01-01-preview"));
    }

    #[test]
    fn azure_api_version_field_coexists_with_a_base_url_query_string() {
        // Back-compat: both forms parse together; the provider gives the
        // explicit field precedence over the query-string value at runtime.
        let toml = r#"
            [[providers]]
            name = "azure"
            kind = "azure"
            base_url = "https://my-resource.openai.azure.com?api-version=2023-05-15"
            api_version = "2025-01-01-preview"
            [[providers.models]]
            id = "azure/gpt"
            capabilities = ["chat"]
        "#;
        let cfg = load_str(toml).unwrap();
        let specs = cfg.provider_specs();
        assert_eq!(specs[0].api_version.as_deref(), Some("2025-01-01-preview"));
        assert_eq!(
            specs[0].base_url.as_deref(),
            Some("https://my-resource.openai.azure.com?api-version=2023-05-15")
        );
    }

    #[test]
    fn decisions_path_and_forward_unknown_fields_are_typesafe_only() {
        let ok = r#"
            [[providers]]
            name = "liquid"
            kind = "typesafe"
            base_url = "https://api.liquid.ai"
            decisions_path = "/decisions/v1/systemone"
            forward_unknown_fields = false
            [[providers.models]]
            id = "liquid/d1"
            capabilities = ["decisions"]
        "#;
        let cfg = load_str(ok).unwrap();
        let spec = &cfg.provider_specs()[0];
        assert_eq!(
            spec.decisions_path.as_deref(),
            Some("/decisions/v1/systemone")
        );
        assert_eq!(spec.forward_unknown_fields, Some(false));

        let wrong_kind = ok.replace(r#"kind = "typesafe""#, r#"kind = "perplexity""#);
        let e = load_str(&wrong_kind).unwrap_err().to_string();
        assert!(
            e.contains("decisions_path") && e.contains("typesafe"),
            "{e}"
        );

        let no_slash = ok.replace(r#""/decisions/v1/systemone""#, r#""decisions""#);
        assert!(load_str(&no_slash)
            .unwrap_err()
            .to_string()
            .contains("start with '/'"));
    }

    #[test]
    fn api_version_on_a_non_azure_kind_is_rejected() {
        let toml = r#"
            [[providers]]
            name = "openai"
            kind = "openai"
            api_version = "2025-01-01-preview"
            [[providers.models]]
            id = "openai/gpt"
            capabilities = ["chat"]
        "#;
        let err = load_str(toml).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("api_version"), "{msg}");
        assert!(msg.contains("azure"), "{msg}");
    }

    #[test]
    fn azure_document_intelligence_takes_api_version_and_refuses_an_ocr_prompt() {
        let toml = r#"
            [[providers]]
            name = "adi"
            kind = "azure_document_intelligence"
            base_url = "https://res.cognitiveservices.azure.com"
            api_version = "2024-11-30"
            [[providers.models]]
            id = "adi/read"
            upstream_id = "prebuilt-read"
            capabilities = ["ocr"]
            cost_per_page = 0.0015
        "#;
        let cfg = load_str(toml).expect("loads");
        let specs = cfg.provider_specs();
        assert_eq!(
            specs[0].kind,
            lumen_providers::ProviderKind::AzureDocumentIntelligence
        );
        assert_eq!(specs[0].api_version.as_deref(), Some("2024-11-30"));

        let with_prompt = toml.replace(
            "cost_per_page = 0.0015",
            "cost_per_page = 0.0015\n            ocr_prompt = \"read it\"",
        );
        let msg = load_str(&with_prompt).unwrap_err().to_string();
        assert!(msg.contains("azure_document_intelligence"), "{msg}");
        assert!(msg.contains("natively"), "{msg}");
    }

    #[test]
    fn blank_api_version_is_rejected() {
        let toml = r#"
            [[providers]]
            name = "azure"
            kind = "azure"
            base_url = "https://my-resource.openai.azure.com"
            api_version = " "
            [[providers.models]]
            id = "azure/gpt"
            capabilities = ["chat"]
        "#;
        let err = load_str(toml).unwrap_err();
        assert!(err.to_string().contains("api_version"), "{err}");
    }

    #[test]
    fn padded_api_version_is_rejected() {
        // " 2024-10-21" would be percent-encoded verbatim into the request
        // URL (api-version=%202024-10-21) and fail only at request time with
        // an Azure 4xx, so surrounding whitespace is rejected at boot.
        for padded in [" 2024-10-21", "2024-10-21 ", "\t2024-10-21\n"] {
            let toml = format!(
                r#"
                    [[providers]]
                    name = "azure"
                    kind = "azure"
                    base_url = "https://my-resource.openai.azure.com"
                    api_version = {padded:?}
                    [[providers.models]]
                    id = "azure/gpt"
                    capabilities = ["chat"]
                "#
            );
            let err = load_str(&toml).unwrap_err();
            assert!(err.to_string().contains("api_version"), "{err}");
        }
    }

    #[test]
    fn provider_without_api_version_leaves_the_spec_none() {
        let cfg = load_str(VALID).unwrap();
        for spec in cfg.provider_specs() {
            assert_eq!(spec.api_version, None);
        }
    }

    #[test]
    fn provider_without_connect_override_leaves_the_spec_none() {
        let cfg = load_str(VALID).unwrap();
        for spec in cfg.provider_specs() {
            assert_eq!(spec.connect_timeout_ms, None);
        }
    }

    #[test]
    fn image_rescale_is_off_by_default_and_checked() {
        let cfg = load_str("").unwrap();
        assert_eq!(cfg.image_rescale, ImageRescaleConfig::default());
        assert!(!cfg.image_rescale.enabled);
        // One image within its own limit always fits the request's.
        let cfg = load_str("[image_rescale]\nenabled = true\nmax_total_pixels = 1\n").unwrap();
        let limits = cfg.image_rescale.limits();
        assert_eq!(limits.max_total_pixels, limits.max_pixels);
        for bad in [
            "max_pixels = 0",
            "max_memory_bytes = 1000",
            "max_side = 1568",
        ] {
            assert!(
                load_str(&format!("[image_rescale]\n{bad}\n")).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn image_max_side_is_in_range_and_on_a_model_that_takes_images() {
        let load = |capability: &str, side: u32| {
            load_str(&format!(
                "[[providers]]\nname = \"mistral\"\nkind = \"mistral\"\n\
                 [[providers.models]]\nid = \"mistral/m\"\ncapabilities = [\"{capability}\"]\n\
                 image_max_side = {side}\n"
            ))
        };
        assert_eq!(
            load("chat", 1568).unwrap().providers[0].models[0].image_max_side,
            Some(1568)
        );
        for (capability, side) in [("chat", 63), ("chat", 16_385), ("ocr", 1568)] {
            let err = load(capability, side).unwrap_err().to_string();
            assert!(err.contains("image_max_side"), "{err}");
        }
    }

    #[test]
    fn tokenizer_mode_defaults_to_heuristic_and_parses_accurate() {
        let cfg = load_str("").unwrap();
        assert_eq!(cfg.tokenizer.mode, TokenizerMode::Heuristic);
        let cfg = load_str("[tokenizer]\nmode = \"accurate\"\n").unwrap();
        assert_eq!(cfg.tokenizer.mode, TokenizerMode::Accurate);
        // An unknown mode is rejected at parse time.
        assert!(matches!(
            load_str("[tokenizer]\nmode = \"exact\"\n").unwrap_err(),
            ConfigError::Parse { .. }
        ));
    }

    #[test]
    fn the_http_cap_follows_the_longest_total_timeout() {
        let base = "[resilience]\nconnect_timeout_ms = 700\ntotal_timeout_ms = 60000\n";
        let config = load_str(base).unwrap();
        let connect = Duration::from_millis(700);
        assert_eq!(config.http_timeouts(), (connect, Duration::from_secs(90)));
        // One provider allowed more time than the others lifts the cap.
        let config = load_str(&format!(
            "{base}[[providers]]\nname = \"slow\"\nkind = \"openai\"\ntotal_timeout_ms = 1800000\n"
        ))
        .unwrap();
        assert_eq!(config.http_timeouts(), (connect, Duration::from_secs(1830)));
    }

    #[test]
    #[allow(clippy::result_large_err)]
    fn a_blank_key_variable_counts_as_unset() {
        figment::Jail::expect_with(|jail| {
            jail.set_env("TEST_BLANK_PROVIDER_KEY", "  ");
            jail.set_env("TEST_SET_PROVIDER_KEY", "sk-set");
            let keys: Vec<Option<String>> = load_str(
                r#"
                [[providers]]
                name = "blank"
                kind = "openai"
                api_key_env = "TEST_BLANK_PROVIDER_KEY"
                [[providers]]
                name = "set"
                kind = "openai"
                api_key_env = "TEST_SET_PROVIDER_KEY"
                "#,
            )
            .unwrap()
            .provider_specs()
            .into_iter()
            .map(|spec| spec.api_key)
            .collect();
            assert_eq!(keys, [None, Some("sk-set".to_owned())]);
            Ok(())
        });
    }

    #[test]
    fn a_disabled_model_stays_in_the_config_but_leaves_the_registry() {
        let cfg = load_str(
            r#"
            [[providers]]
            name = "openai"
            kind = "openai"
            [[providers.models]]
            id = "openai/gpt-4o"
            capabilities = ["chat"]
            [[providers.models]]
            id = "openai/gpt-3.5-turbo"
            capabilities = ["chat"]
            disabled = true
            "#,
        )
        .unwrap();
        let models = &cfg.providers[0].models;
        assert!(!models[0].disabled);
        assert!(models[1].disabled);
        // Not served: the registry is built without it.
        let specs = cfg.provider_specs();
        let ids: Vec<&str> = specs[0].models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["openai/gpt-4o"]);
        // Still a foundation model, so virtual models naming it stay valid.
        assert!(cfg.foundation_index().contains("openai/gpt-3.5-turbo"));
        // Round trip: `disabled` is written only when set.
        let json = serde_json::to_value(models).unwrap();
        assert!(json[0].get("disabled").is_none());
        assert_eq!(json[1]["disabled"], true);
    }

    #[test]
    fn loaded_models_summary_lists_all_models() {
        let cfg = load_str(VALID).unwrap();
        let models = cfg.loaded_models();
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].provider, "openai-main");
        assert!(models.iter().any(|m| m.id == "openai-main/gpt-4o"));
    }

    // ---- Boot vs dynamic layer split (ADR 012, task 4) ---------------------

    #[test]
    fn boot_layer_diff_compares_every_server_field() {
        let base = "[server]\nport = 8080\n";
        let changed = "[server]\nport = 8080\nbody_limit = 1024\nsse_heartbeat_ms = 5\n";
        let mut diff = boot_layer_diff(base, changed).unwrap();
        diff.sort_unstable();
        assert_eq!(diff, ["server.body_limit", "server.sse_heartbeat_ms"]);
    }

    #[test]
    fn boot_layer_diff_names_changed_restart_only_keys() {
        let a = "[server]\nport = 8080\n";
        let b = "[server]\nport = 9090\nhost = \"127.0.0.1\"\n"; // host explicit = default: no diff
        assert_eq!(
            boot_layer_diff(a, b).unwrap(),
            vec!["server.port".to_owned()]
        );
        let got = boot_layer_diff(a, a).unwrap();
        assert!(got.is_empty(), "{got:?}");
        // Dynamic-only change: no boot diff.
        let c = "[server]\nport = 8080\n[tokenizer]\nmode = \"accurate\"\n";
        let got = boot_layer_diff(a, c).unwrap();
        assert!(got.is_empty(), "{got:?}");
    }

    #[test]
    fn ensure_boot_only_rejects_dynamic_keys_and_auth_knobs() {
        assert!(ensure_boot_only("[server]\nport = 1\n[auth]\nenabled = true\n", "t").is_ok());
        // Telemetry and the usage-log channel knobs are boot-layer too.
        assert!(ensure_boot_only(
            "[telemetry]\nmetadata_labels = [\"tenant\"]\n[auth]\nusage_channel_capacity = 1\n\
             usage_batch_max = 1\nusage_flush_ms = 1\n",
            "t"
        )
        .is_ok());
        let err = ensure_boot_only("[[providers]]\nname = \"x\"\n", "t").unwrap_err();
        assert!(err.to_string().contains("providers"));
        let err = ensure_boot_only("[auth]\nflush_interval_ms = 5\n", "t").unwrap_err();
        assert!(err.to_string().contains("flush_interval_ms"));
    }

    /// A dynamic-only document with none of the forbidden top-level keys and
    /// none of the forbidden `[auth]` keys - the shape a well-behaved db-mode
    /// candidate always has - is accepted.
    #[test]
    fn ensure_dynamic_only_accepts_a_document_with_no_boot_keys() {
        assert!(ensure_dynamic_only(
            "[[providers]]\nname = \"x\"\nkind = \"openai\"\n[auth]\nflush_interval_ms = 5\n\
             retention_days = 30\n[resilience]\n[tokenizer]\n[image_fetch]\n[image_rescale]\n[webhooks]\n\
             url = \"https://example.test\"\n",
            "t"
        )
        .is_ok());
        assert!(ensure_dynamic_only("", "t").is_ok());
    }

    /// Each forbidden top-level key is rejected on its own, naming itself in
    /// the error - even when the document is otherwise the empty/default
    /// document a `boot_layer_diff` would see as unchanged (the whole point
    /// of this guard: a value equal to the default must still be refused).
    #[test]
    fn ensure_dynamic_only_rejects_every_forbidden_top_level_key() {
        for (toml, key) in [
            ("[server]\n", "server"),
            ("[server]\nport = 8080\n", "server"),
            ("log_format = \"json\"\n", "log_format"),
            ("config_source = \"db\"\n", "config_source"),
        ] {
            let err = ensure_dynamic_only(toml, "t").unwrap_err();
            assert!(
                matches!(&err, ConfigError::BootKeyInDynamicConfig { key: k, .. } if k == key),
                "expected BootKeyInDynamicConfig naming {key:?}, got {err:?}"
            );
            assert!(
                err.to_string().contains(key),
                "error must name {key}: {err}"
            );
            assert!(
                err.to_string().contains("restart-only"),
                "error must explain the fix: {err}"
            );
        }
    }

    /// The two boot-layer `[auth]` keys are rejected even when set to their
    /// own built-in default value - the exact hole `boot_layer_diff` alone
    /// cannot catch (Finding 1): in db mode the current document has no auth
    /// keys, so `enabled = false` and `db_path = "lumen.db"` both resolve to
    /// what a boot-key-free document already resolves to, producing no diff.
    #[test]
    fn ensure_dynamic_only_rejects_auth_boot_keys_even_at_their_default() {
        let err = ensure_dynamic_only("[auth]\nenabled = false\n", "t").unwrap_err();
        assert!(err.to_string().contains("auth.enabled"));

        let err = ensure_dynamic_only("[auth]\ndb_path = \"lumen.db\"\n", "t").unwrap_err();
        assert!(err.to_string().contains("auth.db_path"));

        // A non-default value must be rejected too, not just the default.
        let err = ensure_dynamic_only("[auth]\nenabled = true\n", "t").unwrap_err();
        assert!(err.to_string().contains("auth.enabled"));
    }

    /// The two dynamic `[auth]` knobs stay allowed; the usage-log channel
    /// knobs are boot-layer (the channel is sized once at startup), and so
    /// is all of `[telemetry]` (its label allowlist is fixed when the
    /// Prometheus metrics are registered).
    #[test]
    fn ensure_dynamic_only_accepts_only_the_two_dynamic_auth_knobs() {
        assert!(
            ensure_dynamic_only("[auth]\nflush_interval_ms = 1\nretention_days = 5\n", "t").is_ok()
        );
        for key in [
            "usage_channel_capacity",
            "usage_batch_max",
            "usage_flush_ms",
        ] {
            let err = ensure_dynamic_only(&format!("[auth]\n{key} = 1\n"), "t").unwrap_err();
            assert!(err.to_string().contains(&format!("auth.{key}")), "{err}");
        }
        let err = ensure_dynamic_only("[telemetry]\nmetadata_labels = []\n", "t").unwrap_err();
        assert!(err.to_string().contains("telemetry"), "{err}");
    }

    #[test]
    fn boot_layer_diff_covers_telemetry_and_the_usage_channel_knobs() {
        let mut diff = boot_layer_diff(
            "",
            "[telemetry]\nmetadata_labels = [\"tenant\"]\n[auth]\nusage_batch_max = 7\n",
        )
        .unwrap();
        diff.sort_unstable();
        assert_eq!(diff, ["auth.usage_batch_max", "telemetry.metadata_labels"]);
    }

    #[test]
    #[allow(clippy::result_large_err)]
    fn load_with_dynamic_merges_boot_file_and_db_text() {
        // figment::Jail as in the existing config tests.
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "boot.toml",
                "config_source = \"db\"\n[server]\nport = 9999\n[auth]\nenabled = true\ndb_path = \"x.db\"\n",
            )?;
            let cfg = Config::load_with_dynamic(
                std::path::Path::new("boot.toml"),
                "[tokenizer]\nmode = \"accurate\"\n",
            )
            .unwrap();
            assert_eq!(cfg.server.port, 9999);
            assert_eq!(cfg.tokenizer.mode, TokenizerMode::Accurate);
            assert_eq!(cfg.config_source, ConfigSourceKind::Db);
            Ok(())
        });
    }

    #[test]
    #[allow(clippy::result_large_err)]
    fn empty_dynamic_document_is_valid() {
        figment::Jail::expect_with(|jail| {
            jail.create_file("boot.toml", "[auth]\nenabled = true\ndb_path = \"x.db\"\n")?;
            let cfg = Config::load_with_dynamic(std::path::Path::new("boot.toml"), "").unwrap();
            assert!(cfg.providers.is_empty(), "{:?}", cfg.providers);
            Ok(())
        });
    }

    #[test]
    fn every_config_field_is_classified_boot_or_dynamic() {
        // Pin the exhaustive classification of Config's top-level fields, so
        // adding one fails CI until it is classified in BootView, the
        // classify_keys constants AND here.
        //
        // Uses serde_json, not toml: a toml serializer has nowhere to put an
        // `Option::None` value (TOML has no `null`), so `webhooks: None` would
        // be silently dropped and the census would miss it. serde_json keeps
        // every field (`null` included), so the key set below is genuinely
        // exhaustive over `Config`'s fields, not just the ones that happen to
        // serialize as TOML.
        let cfg = Config::default();
        let value = serde_json::to_value(&cfg).unwrap();
        let mut keys: Vec<&str> = value
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "auth",
                "config_source",
                "image_fetch",
                "image_rescale",
                "log_format",
                "providers",
                "resilience",
                "server",
                "telemetry",
                "tokenizer",
                "usage_events",
                "webhooks",
            ]
        );
    }

    const VIRTUAL: &str = r#"
        [[virtual_models]]
        id = "acme/chat"
        capability = "chat"
        strategy = "fallback"
        targets = [{ model = "openai-main/gpt-4o" }, { model = "openai-main/gpt-4o" }]
    "#;

    #[test]
    fn virtual_models_parse_validate_and_compile() {
        let cfg = load_str(&format!("{VALID}\n{VIRTUAL}")).unwrap();
        assert_eq!(cfg.virtual_models.len(), 1);
        let (table, warnings) = cfg.routing_table().unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert!(table.get("acme/chat").is_some());
    }

    #[test]
    fn an_invalid_virtual_model_fails_validation_naming_it() {
        let bad = VIRTUAL.replace(
            "{ model = \"openai-main/gpt-4o\" }, { model = \"openai-main/gpt-4o\" }",
            "{ model = \"openai-main/ghost\" }, { model = \"openai-main/gpt-4o\" }",
        );
        let err = load_str(&format!("{VALID}\n{bad}"))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("virtual model 'acme/chat'") && err.contains("ghost"),
            "{err}"
        );
    }

    #[test]
    fn a_virtual_id_may_not_shadow_a_foundation_id() {
        let bad = VIRTUAL.replace("acme/chat", "openai-main/gpt-4o");
        let err = load_str(&format!("{VALID}\n{bad}"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("collides with a foundation model"), "{err}");
    }

    // ---- Prefixed model ids -------------------------------------------------

    fn one_provider(id: &str) -> String {
        format!(
            "[[providers]]\nname = \"openai\"\nkind = \"openai\"\n[[providers.models]]\n\
             id = \"{id}\"\ncapabilities = [\"chat\"]\n"
        )
    }

    #[test]
    fn a_bare_foundation_id_is_rejected_with_the_migrate_hint() {
        let err = load_str(&one_provider("gpt-4o")).unwrap_err().to_string();
        assert!(err.contains("'openai/gpt-4o'"), "{err}");
        assert!(err.contains("lumen config migrate"), "{err}");
    }

    #[test]
    fn a_foundation_id_with_another_providers_prefix_is_rejected() {
        let err = load_str(&one_provider("anthropic/claude"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("must start with its provider's name"), "{err}");
        assert!(err.contains("'openai/anthropic/claude'"), "{err}");
        assert!(err.contains("lumen config migrate"), "{err}");
        // An empty model part is no id either.
        assert!(load_str(&one_provider("openai/")).is_err());
        assert!(load_str(&one_provider("openai/gpt-4o")).is_ok());
    }

    #[test]
    fn a_bare_virtual_id_is_rejected_with_the_migrate_hint() {
        let bad = VIRTUAL.replace("acme/chat", "chat");
        let err = load_str(&format!("{VALID}\n{bad}"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("virtual model id 'chat'"), "{err}");
        assert!(err.contains("<namespace>/<model>"), "{err}");
        assert!(err.contains("lumen config migrate"), "{err}");
    }

    #[test]
    fn upstream_for_strips_only_the_own_provider_prefix() {
        let mut model = ModelConfig::minimal("openai/gpt-4o");
        assert_eq!(model.upstream_for("openai"), "gpt-4o");
        // A nested vendor path keeps everything after the provider name.
        model.id = "openrouter/meta-llama/llama-3".to_owned();
        assert_eq!(model.upstream_for("openrouter"), "meta-llama/llama-3");
        // Another provider's prefix is not stripped.
        assert_eq!(
            model.upstream_for("openai"),
            "openrouter/meta-llama/llama-3"
        );
        // An explicit upstream id always wins.
        model.upstream_id = Some("pinned".to_owned());
        assert_eq!(model.upstream_for("openrouter"), "pinned");
    }

    #[test]
    fn model_aliases_map_each_bare_form_to_its_prefixed_id() {
        let cfg = load_str(
            r#"
            [[providers]]
            name = "openai"
            kind = "openai"
            [[providers.models]]
            id = "openai/gpt-4o"
            capabilities = ["chat"]
            [[providers.models]]
            id = "openai/shared"
            capabilities = ["chat"]
            [[providers.models]]
            id = "openai/both"
            capabilities = ["chat"]
            [[providers]]
            name = "taken"
            kind = "openai"
            base_url = "http://taken.test/v1"
            [[providers.models]]
            id = "taken/x"
            capabilities = ["chat"]
            [[providers]]
            name = "azure"
            kind = "openai"
            base_url = "http://azure.test/v1"
            [[providers.models]]
            id = "azure/shared"
            capabilities = ["chat"]
            [[providers.models]]
            id = "azure/taken/x"
            capabilities = ["chat"]
            [[virtual_models]]
            id = "lumen/both"
            capability = "chat"
            strategy = "single"
            targets = [{ model = "openai/both" }]
            [[virtual_models]]
            id = "lumen/gpt-5"
            capability = "chat"
            strategy = "single"
            targets = [{ model = "openai/gpt-4o" }]
            "#,
        )
        .unwrap();
        let aliases = cfg.model_aliases();
        assert_eq!(
            aliases.get("gpt-4o").map(String::as_str),
            Some("openai/gpt-4o")
        );
        assert_eq!(
            aliases.get("gpt-5").map(String::as_str),
            Some("lumen/gpt-5")
        );
        // A virtual model wins a bare form it shares with a foundation model.
        assert_eq!(aliases.get("both").map(String::as_str), Some("lumen/both"));
        // Two foundation models with one bare form: ambiguous, no alias.
        assert!(!aliases.contains_key("shared"), "{aliases:?}");
        // A bare form that is a configured id (`azure/taken/x` -> `taken/x`)
        // is that id, never an alias.
        assert!(!aliases.contains_key("taken/x"), "{aliases:?}");
        assert_eq!(aliases.get("x").map(String::as_str), Some("taken/x"));
        assert!(!aliases.contains_key("openai/gpt-4o"));
        assert_eq!(aliases.len(), 4, "{aliases:?}");
    }

    #[test]
    fn a_disabled_model_has_no_alias_and_keeps_its_bare_form_ambiguous() {
        let cfg = load_str(
            r#"
            [[providers]]
            name = "openai"
            kind = "openai"
            [[providers.models]]
            id = "openai/gpt-4o"
            capabilities = ["chat"]
            disabled = true
            [[providers.models]]
            id = "openai/shared"
            capabilities = ["chat"]
            disabled = true
            [[providers.models]]
            id = "openai/gpt-4o-mini"
            capabilities = ["chat"]
            [[providers]]
            name = "azure"
            kind = "openai"
            base_url = "http://azure.test/v1"
            [[providers.models]]
            id = "azure/shared"
            capabilities = ["chat"]
            "#,
        )
        .unwrap();
        let aliases = cfg.model_aliases();
        // Out of service: the bare form does not resolve.
        assert!(!aliases.contains_key("gpt-4o"), "{aliases:?}");
        // Disabling `openai/shared` does not hand `shared` to `azure/shared`.
        assert!(!aliases.contains_key("shared"), "{aliases:?}");
        assert_eq!(
            aliases.get("gpt-4o-mini").map(String::as_str),
            Some("openai/gpt-4o-mini")
        );
        assert_eq!(aliases.len(), 1, "{aliases:?}");
    }
}
