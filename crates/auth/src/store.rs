//! The SQLite store: virtual keys, usage log, encrypted provider keys.
//!
//! The store is **off the request path** by design (M5 §5.2): the server
//! reads it at boot, writes budget flushes and usage batches from background
//! tasks, and serves the admin API from it. Request-time enforcement happens
//! against in-memory state only.

use crate::crypto::MasterKey;
use crate::events::{EventScope, WebhookSettings};
use crate::key::{generate, hash_key, random_id, PlaintextKey};
use crate::lab_alerts::BudgetAlertState;
use crate::{now_unix, AuthError};
use sqlx::sqlite::{SqliteConnectOptions, SqliteConnection, SqliteJournalMode, SqlitePoolOptions};
use sqlx::{Row, SqlitePool};
use std::str::FromStr;
use std::time::Duration;
use zeroize::Zeroizing;

/// One virtual-key row, as loaded from the database. Never carries the
/// plaintext key - only its hash identifies it, and even that stays private
/// to the store.
#[derive(Debug, Clone, PartialEq, serde::Serialize, sqlx::FromRow)]
pub struct VirtualKeyRecord {
    /// Opaque identifier (primary key, safe to expose in the admin API).
    pub id: String,
    /// Human-readable label.
    pub name: String,
    /// The budget group this key draws from (ADR 009); `None` = no group.
    pub group_id: Option<String>,
    /// Hard budget in USD; `None` = unlimited.
    pub budget_max: Option<f64>,
    /// Spend accumulated so far (flushed periodically from memory).
    pub budget_spent: f64,
    /// Requests-per-minute cap; `None` = unlimited.
    pub rpm_limit: Option<i64>,
    /// Tokens-per-minute cap; `None` = unlimited.
    pub tpm_limit: Option<i64>,
    /// Expiry as unix seconds; `None` = never.
    pub expires_at: Option<i64>,
    /// Disabled keys authenticate as invalid.
    pub disabled: bool,
    /// Creation time, unix seconds.
    pub created_at: i64,
    /// Soft-delete tombstone (unix seconds); `None` = active. A deleted key
    /// never authenticates and rejects further updates, but its row stays so
    /// `usage_log.key_id` attribution survives (issue #66).
    pub deleted_at: Option<i64>,
    /// Opaque control-plane reference for this key (ADR 015), e.g. the Lab's
    /// own key id; reported as `api_key_id` on usage events. `None` = unset.
    pub external_ref: Option<String>,
    /// Billing watermark in micro-USD (ADR 015): the part of `budget_spent`
    /// already reported as usage events. Internal bookkeeping, never part of
    /// the admin API.
    #[serde(skip_serializing)]
    pub billed_micro: i64,
}

/// The stored webhook configuration (ADR 011 amendment §2): the settings plus
/// whether they are currently in force.
///
/// `enabled = false` is meaningful, not merely absent: it shadows a
/// `[webhooks]` config-file block, so a `DELETE /admin/webhooks` survives the
/// next reload instead of being quietly re-applied.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct StoredWebhookConfig {
    /// Whether these settings are in force.
    pub enabled: bool,
    /// The settings themselves (kept even while disabled, so a re-enable does
    /// not have to resend them).
    pub settings: WebhookSettings,
    /// When the row was last written, unix seconds.
    pub updated_at: i64,
}

/// Most keys one group may hold for one provider.
pub const MAX_GROUP_PROVIDER_KEYS: usize = 10;

/// Most platform keys one provider may hold (ADR 019).
pub const MAX_PLATFORM_PROVIDER_KEYS: usize = 20;

/// One platform provider key (ADR 019), as listed: everything except the
/// secret.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, sqlx::FromRow)]
pub struct PlatformProviderKeyRecord {
    /// `ppk_` + random hex.
    pub id: String,
    /// The configured provider instance name the key is for.
    pub provider: String,
    /// Human label, 1 to 64 characters.
    pub label: String,
    /// Last 4 characters of the trimmed key: the only readable part.
    pub last4: String,
    /// Whether the key is in the live pool.
    pub enabled: bool,
    /// Creation time, unix seconds.
    pub created_at: i64,
}

/// One team provider key, as listed: everything except the secret.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, sqlx::FromRow)]
pub struct GroupProviderKeyRecord {
    /// `gpk_` + random hex.
    pub id: String,
    /// The budget group (hosted Lab account) that owns the key.
    pub group_id: String,
    /// The configured provider instance name the key is for.
    pub provider: String,
    /// Human label, 1 to 64 characters.
    pub label: String,
    /// Last 4 characters of the trimmed key: the only readable part.
    pub last4: String,
    /// Creation time, unix seconds.
    pub created_at: i64,
}

/// One budget-group row (ADR 009): a shared budget pool any number of
/// virtual keys can belong to. Groups have no secret - there is no hash and
/// no plaintext, only the record.
#[derive(Debug, Clone, PartialEq, serde::Serialize, sqlx::FromRow)]
pub struct GroupRecord {
    /// Opaque identifier (primary key, safe to expose in the admin API).
    pub id: String,
    /// Human-readable label.
    pub name: String,
    /// Shared hard budget in USD; `None` = unlimited (pure attribution).
    pub budget_max: Option<f64>,
    /// Pool spend accumulated so far (flushed periodically from memory).
    pub budget_spent: f64,
    /// Creation time, unix seconds.
    pub created_at: i64,
    /// Soft-delete tombstone (unix seconds); `None` = active. A deleted
    /// group stops enforcing and cannot gain members, but its row stays so
    /// `usage_log.group_id` attribution survives.
    pub deleted_at: Option<i64>,
    /// Opaque control-plane account this group is the lease of (ADR 015),
    /// e.g. the Lab account id. Keys in a group with an `account_ref` are
    /// billable when `[usage_events]` is configured.
    pub account_ref: Option<String>,
    /// Bandwidth rate in micro-USD per 10^9 bytes (billing: the Lab pushes it
    /// already divided by its markup); 0 = bandwidth is not charged.
    pub bandwidth_micro_usd_per_gb: i64,
    /// The top-level group this sub-group draws from (ADR 020); `None` = a
    /// top-level group. Set at creation and never changed. A sub-group's
    /// `account_ref` is its parent's, and its bandwidth is charged at the
    /// parent's rate.
    pub parent_id: Option<String>,
    /// The control-plane project this group belongs to (ADR 029): set on a
    /// project group (a direct child of a top-level group with an
    /// `account_ref`) and copied onto its pools. `None` outside a project.
    /// Set at creation and never changed.
    pub project_ref: Option<String>,
}

impl GroupRecord {
    /// Whether this is a sub-group (it has a parent, ADR 020).
    #[must_use]
    pub fn is_sub_group(&self) -> bool {
        self.parent_id.is_some()
    }
}

/// Parameters for creating a budget group.
#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewGroup {
    /// Human-readable label.
    pub name: String,
    /// Shared hard budget in USD; `None` = unlimited.
    pub budget_max: Option<f64>,
    /// Opaque control-plane account reference (ADR 015). Refused on a
    /// sub-group, which takes its parent's.
    pub account_ref: Option<String>,
    /// Create a sub-group of this group (ADR 020, ADR 029): a top-level
    /// group, or a group whose own parent is top-level.
    pub parent_id: Option<String>,
    /// Make this a project group (ADR 029): only on a direct child of a
    /// top-level group that has an `account_ref`. A pool inherits its
    /// project group's, and refuses one of its own.
    pub project_ref: Option<String>,
}

/// A partial group update: `None` fields are left unchanged.
#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GroupPatch {
    /// New label.
    pub name: Option<String>,
    /// New shared hard budget in USD.
    pub budget_max: Option<f64>,
    /// Control-plane account change (ADR 015): absent = unchanged,
    /// `null` = clear, string = set.
    #[allow(clippy::option_option)]
    #[serde(default, deserialize_with = "double_option")]
    pub account_ref: Option<Option<String>>,
    /// New bandwidth rate in micro-USD per 10^9 bytes (>= 0).
    pub bandwidth_micro_usd_per_gb: Option<i64>,
    /// Read only to refuse it: a group's parent never changes (ADR 020).
    #[allow(clippy::option_option)]
    #[serde(default, deserialize_with = "double_option")]
    pub parent_id: Option<Option<String>>,
    /// Read only to refuse it: a group's project never changes (ADR 029).
    #[allow(clippy::option_option)]
    #[serde(default, deserialize_with = "double_option")]
    pub project_ref: Option<Option<String>>,
}

/// The outcome of a [`KeyStore::delete_group`] call. A group with live
/// member keys refuses deletion - silently orphaning members into
/// unlimited spend would be worse than an error.
#[derive(Debug, Clone, PartialEq)]
pub enum DeleteGroupOutcome {
    /// The group was tombstoned; the final record is returned.
    Deleted(GroupRecord),
    /// The group still has this many active member keys; nothing changed.
    HasMembers(i64),
    /// The group still has this many live sub-groups (ADR 020); nothing
    /// changed.
    HasSubGroups(i64),
    /// No active group with that id exists (unknown or already deleted).
    NotFound,
}

/// One account's stored virtual-model document (ADR 022).
// No Debug derive: the document carries preset and remap text.
#[derive(Clone, PartialEq, Eq)]
pub struct AccountModelsRow {
    /// The account (canonical lowercase UUID).
    pub account_ref: String,
    /// The project (ADR 029); empty for the account-wide document.
    pub project_ref: String,
    /// The JSON array of virtual-model objects.
    pub document: String,
    /// BLAKE3 hex of `document`: the account's `If-Match` version.
    pub hash: String,
    /// The table-wide write counter value of this row's last write.
    pub generation: i64,
}

impl AccountModelsRow {
    /// The key of this document's compiled table in memory:
    /// [`virtual_models_scope`].
    #[must_use]
    pub fn scope_key(&self) -> String {
        virtual_models_scope(&self.account_ref, &self.project_ref)
    }
}

/// The in-memory key of the virtual models of `account` (ADR 022), or of
/// one of its projects (ADR 029): the account alone for the account-wide
/// document (`project` empty), else `<account>/<project>`. A `project_ref`
/// never contains `/`, so two scopes never share a key.
#[must_use]
pub fn virtual_models_scope(account: &str, project: &str) -> String {
    if project.is_empty() {
        account.to_owned()
    } else {
        format!("{account}/{project}")
    }
}

impl std::fmt::Debug for AccountModelsRow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AccountModelsRow")
            .field("account_ref", &self.account_ref)
            .field("project_ref", &self.project_ref)
            .field("hash", &self.hash)
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

/// The outcome of [`KeyStore::save_account_virtual_models`] (ADR 022).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountModelsCas {
    /// Written; the row now carries this generation.
    Applied {
        /// The new generation.
        generation: i64,
    },
    /// The stored hash did not match `expected_hash`; nothing changed.
    Stale {
        /// The hash that is actually current.
        current_hash: String,
    },
}

/// The outcome of a [`KeyStore::insert_config_version`] compare-and-swap
/// (ADR 012).
#[derive(Debug, Clone, PartialEq)]
pub enum ConfigCasOutcome {
    /// `expected_hash` matched the current version; the new one was
    /// inserted and is now current.
    Applied,
    /// `expected_hash` did not match the current version - nothing changed.
    /// A caller sees this when another writer applied a config in between
    /// its read and its write, and should reload before retrying.
    Stale {
        /// The hash of the version that is actually current.
        current_hash: String,
    },
}

/// Parameters for creating a key.
#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewKey {
    /// Human-readable label.
    pub name: String,
    /// Budget group to join (ADR 009); must name an active group.
    pub group_id: Option<String>,
    /// Hard budget in USD; `None` = unlimited.
    pub budget_max: Option<f64>,
    /// Requests-per-minute cap.
    pub rpm_limit: Option<i64>,
    /// Tokens-per-minute cap.
    pub tpm_limit: Option<i64>,
    /// Expiry as unix seconds.
    pub expires_at: Option<i64>,
    /// Opaque control-plane reference (ADR 015).
    pub external_ref: Option<String>,
}

/// A partial update: `None` fields are left unchanged (fields cannot be
/// cleared back to NULL through a patch - create a new key instead).
///
/// `group_id` is the one deliberate exception (ADR 009): leaving a group
/// must not require re-minting the key, so it is tri-state - absent leaves
/// membership unchanged, JSON `null` leaves the group, a string joins one.
#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KeyPatch {
    /// New label.
    pub name: Option<String>,
    /// Group membership change: `None` = unchanged, `Some(None)` = leave,
    /// `Some(Some(id))` = join (the group must be active).
    // The nesting IS the wire contract (absent vs null vs value), so the
    // clippy::option_option lint's "use an enum" advice would only rename
    // the same three states.
    #[allow(clippy::option_option)]
    #[serde(default, deserialize_with = "double_option")]
    pub group_id: Option<Option<String>>,
    /// New hard budget in USD.
    pub budget_max: Option<f64>,
    /// New RPM cap.
    pub rpm_limit: Option<i64>,
    /// New TPM cap.
    pub tpm_limit: Option<i64>,
    /// New expiry (unix seconds).
    pub expires_at: Option<i64>,
    /// Enable/disable the key.
    pub disabled: Option<bool>,
    /// Control-plane reference change (ADR 015): absent = unchanged,
    /// `null` = clear, string = set.
    #[allow(clippy::option_option)]
    #[serde(default, deserialize_with = "double_option")]
    pub external_ref: Option<Option<String>>,
}

/// Deserialize a field so that *absent* and *null* are distinguishable:
/// absent stays `None` (via `#[serde(default)]`), an explicit JSON `null`
/// becomes `Some(None)`, and a value becomes `Some(Some(value))`.
// See the allow on `KeyPatch::group_id`: the nesting is the wire contract.
#[allow(clippy::option_option)]
fn double_option<'de, D>(deserializer: D) -> Result<Option<Option<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    serde::Deserialize::deserialize(deserializer).map(Some)
}

/// Largest accepted `budget_max`, in USD. The same bound the grant routes
/// enforce: far below the in-memory micro-USD clamp (~9.2e12), so a stored cap
/// can never round onto the unlimited sentinel.
pub const MAX_BUDGET_USD: f64 = 1e12;

/// The limit checks shared by key and group writes: a budget must be a finite
/// number in `0..=MAX_BUDGET_USD`, and quotas and the expiry non-negative.
/// Zero is legal everywhere (a real "spend nothing" / "admit nothing" cap).
fn validate_limits(
    budget_max: Option<f64>,
    rpm_limit: Option<i64>,
    tpm_limit: Option<i64>,
    expires_at: Option<i64>,
) -> Result<(), String> {
    if let Some(budget) = budget_max {
        if !(budget.is_finite() && (0.0..=MAX_BUDGET_USD).contains(&budget)) {
            return Err(format!(
                "`budget_max` must be a number between 0 and {MAX_BUDGET_USD:e} USD, got {budget}"
            ));
        }
    }
    for (field, value) in [
        ("rpm_limit", rpm_limit),
        ("tpm_limit", tpm_limit),
        ("expires_at", expires_at),
    ] {
        if let Some(value) = value.filter(|v| *v < 0) {
            return Err(format!("`{field}` must not be negative, got {value}"));
        }
    }
    Ok(())
}

/// The virtual-model document of an owner with no models: the text the
/// server's `document_text(&[])` writes, whose hash is the version of an
/// owner that never wrote one (ADR 022).
pub const EMPTY_VIRTUAL_MODELS: &str = "[]";

/// A `project_ref` is a UUID (ADR 029), in any case; it is stored
/// lowercase. Anything else could never be reached: the
/// `X-Lumen-Project-Ref` header of a project-scoped call must be a UUID.
/// A UUID has no `/` either, so the in-memory virtual-model scope
/// `<account>/<project>` stays unambiguous.
///
/// # Errors
/// A message naming the field.
pub fn validate_project_ref(project: &str) -> Result<(), String> {
    if crate::billing::is_uuid(project) {
        Ok(())
    } else {
        Err("`project_ref` must be a UUID".to_owned())
    }
}

/// Longest key or group name, in characters. Names stay in memory for the
/// life of the key, so an unbounded one would let a caller fill the process.
pub const MAX_NAME_CHARS: usize = 255;

/// A label must carry at least one non-whitespace character and at most
/// [`MAX_NAME_CHARS`].
fn validate_name(name: &str) -> Result<(), String> {
    if name.trim().is_empty() {
        Err("`name` must not be empty".to_owned())
    } else if name.chars().nth(MAX_NAME_CHARS).is_some() {
        Err(format!(
            "`name` must be at most {MAX_NAME_CHARS} characters"
        ))
    } else {
        Ok(())
    }
}

impl NewKey {
    /// Check the fields a caller supplies, before anything is written.
    ///
    /// # Errors
    /// A message naming the offending field.
    pub fn validate(&self) -> Result<(), String> {
        validate_name(&self.name)?;
        validate_limits(
            self.budget_max,
            self.rpm_limit,
            self.tpm_limit,
            self.expires_at,
        )
    }
}

impl KeyPatch {
    /// The [`NewKey::validate`] rules, for the fields this patch sets.
    ///
    /// # Errors
    /// A message naming the offending field.
    pub fn validate(&self) -> Result<(), String> {
        if let Some(name) = &self.name {
            validate_name(name)?;
        }
        validate_limits(
            self.budget_max,
            self.rpm_limit,
            self.tpm_limit,
            self.expires_at,
        )
    }
}

impl NewGroup {
    /// Check the fields a caller supplies, before anything is written.
    ///
    /// # Errors
    /// A message naming the offending field.
    pub fn validate(&self) -> Result<(), String> {
        validate_name(&self.name)?;
        if self.parent_id.is_some() && self.account_ref.is_some() {
            return Err(
                "`account_ref` cannot be set on a sub-group: it is the parent's".to_owned(),
            );
        }
        if self.project_ref.is_some() && self.parent_id.is_none() {
            return Err(
                "`project_ref` needs `parent_id`: a project group is a direct child of a \
                 top-level group"
                    .to_owned(),
            );
        }
        if let Some(project) = &self.project_ref {
            validate_project_ref(project)?;
        }
        validate_limits(self.budget_max, None, None, None)
    }
}

impl GroupPatch {
    /// The [`NewGroup::validate`] rules, for the fields this patch sets.
    ///
    /// # Errors
    /// A message naming the offending field.
    pub fn validate(&self) -> Result<(), String> {
        if let Some(name) = &self.name {
            validate_name(name)?;
        }
        if self.bandwidth_micro_usd_per_gb.is_some_and(|rate| rate < 0) {
            return Err("`bandwidth_micro_usd_per_gb` must be >= 0".to_owned());
        }
        if self.parent_id.is_some() {
            return Err("`parent_id` cannot change after a group is created".to_owned());
        }
        if self.project_ref.is_some() {
            return Err("`project_ref` cannot change after a group is created".to_owned());
        }
        validate_limits(self.budget_max, None, None, None)
    }
}

/// One usage-log entry (M5 §5.3 / ADR 003). No prompt or response content -
/// counts, cost and labels only.
#[derive(Debug, Clone)]
pub struct UsageRecord {
    /// The virtual key that made the call; `None` when auth is disabled.
    pub key_id: Option<String>,
    /// The key's budget group at accounting begin (ADR 009); `None` when the
    /// key had none or auth is disabled. Stamped on refusal rows too.
    pub group_id: Option<String>,
    /// Client-facing model id the client requested.
    pub model: String,
    /// Model that actually served the request - the same as `model` unless a
    /// fallback fired (M6 §6.2).
    pub model_used: String,
    /// The route a virtual-model request took (ADR 014), e.g.
    /// `acme/chat>acme/eu>mistral-large`; `None` for a direct call.
    pub route: Option<String>,
    /// Provider instance that served the request (issue #64). Empty for rows
    /// written before the column existed.
    pub provider: String,
    /// `chat` | `embed` | `rerank` | `decisions`.
    pub capability: String,
    /// Input/prompt tokens.
    pub tokens_in: i64,
    /// Output/completion tokens (0 for embed/rerank).
    pub tokens_out: i64,
    /// Rerank search units, when the provider bills in them.
    pub search_units: Option<i64>,
    /// Prompt tokens served from cache (cache read), when the upstream reported
    /// the breakdown (issue #99). `None`, never 0, when absent (ADR 003).
    pub cached_tokens: Option<i64>,
    /// Reasoning tokens billed within the completion, when reported. `None`
    /// when absent.
    pub reasoning_tokens: Option<i64>,
    /// Prompt tokens written to cache (Anthropic cache-creation), when
    /// reported. `None` when absent.
    pub cache_write_tokens: Option<i64>,
    /// Number of media items (images, …) in the request (M9). 0 for text-only.
    pub media_count: i64,
    /// Total decoded media bytes in the request (M9). 0 for text-only.
    pub media_bytes: i64,
    /// Whether the token counts were locally estimated (ADR 003).
    pub estimated: bool,
    /// Cost in USD derived from the configured price table.
    pub cost: f64,
    /// End-to-end latency of the call in milliseconds.
    pub latency_ms: i64,
    /// HTTP status returned to the client.
    pub status: u16,
    /// ADR 002 metadata as a compact JSON object, when supplied.
    pub metadata: Option<String>,
    /// Unix seconds.
    pub ts: i64,
}

/// `usage_log.capability` values a filter matches: rows written before ADR 017
/// carry `systemone`, later rows `decisions`; either spelling matches both.
fn capability_values(filter: Option<&str>) -> Vec<&str> {
    match filter {
        None => Vec::new(),
        Some("decisions" | "systemone") => vec!["decisions", "systemone"],
        Some(other) => vec![other],
    }
}

/// Filters for a [`KeyStore::usage_summary`] query. All string filters are
/// exact matches; the time window is inclusive on both ends (unix seconds).
#[derive(Debug, Clone, Default)]
pub struct UsageFilter {
    /// Only rows for this virtual key id.
    pub key_id: Option<String>,
    /// Only rows attributed to this budget group id (ADR 009).
    pub group_id: Option<String>,
    /// Only rows for this client-facing model id.
    pub model: Option<String>,
    /// Only rows served by this provider instance.
    pub provider: Option<String>,
    /// Only rows of this capability (`chat` | `embed` | `rerank` | `decisions`).
    pub capability: Option<String>,
    /// Only rows of groups with this `account_ref` (platform contract v2
    /// section 8.3); rows with no group never match.
    pub account_ref: Option<String>,
    /// Only rows of groups with this `project_ref` (ADR 029); rows with no
    /// group never match.
    pub project_ref: Option<String>,
    /// Window start, unix seconds (inclusive).
    pub since: i64,
    /// Window end, unix seconds (inclusive).
    pub until: i64,
    /// Maximum number of groups returned - the bound on the result size.
    pub limit: i64,
}

/// The dimension a [`KeyStore::usage_summary`] aggregates over. A closed set:
/// each variant maps to a fixed SQL expression, so nothing caller-supplied
/// ever reaches the query text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsageGroupBy {
    /// Group by the client-facing model id the client requested.
    Model,
    /// Group by the model that actually served the request (fallbacks).
    ModelUsed,
    /// Group by the provider instance that served the request.
    Provider,
    /// Group by capability (`chat` | `embed` | `rerank` | `decisions`).
    Capability,
    /// Group by virtual key id (rows without a key group under `""`).
    KeyId,
    /// Group by budget group id (ADR 009; rows without one group under `""`).
    GroupId,
    /// Group by the HTTP status returned to the client.
    Status,
    /// No grouping: one aggregate row over every matching request.
    Total,
}

impl UsageGroupBy {
    /// Parse the wire name (`model`, `model_used`, `provider`, `capability`,
    /// `key_id`, `status`, `total`). `None` for anything else.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "model" => Some(Self::Model),
            "model_used" => Some(Self::ModelUsed),
            "provider" => Some(Self::Provider),
            "capability" => Some(Self::Capability),
            "key_id" => Some(Self::KeyId),
            "group_id" => Some(Self::GroupId),
            "status" => Some(Self::Status),
            "total" => Some(Self::Total),
            _ => None,
        }
    }

    /// The canonical wire name (inverse of [`parse`](Self::parse)).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Model => "model",
            Self::ModelUsed => "model_used",
            Self::Provider => "provider",
            Self::Capability => "capability",
            Self::KeyId => "key_id",
            Self::GroupId => "group_id",
            Self::Status => "status",
            Self::Total => "total",
        }
    }

    /// The SQL expression the summary groups by - a fixed whitelist, never
    /// caller-supplied text.
    const fn group_expr(self) -> &'static str {
        match self {
            Self::Model => "model",
            Self::ModelUsed => "model_used",
            Self::Provider => "provider",
            Self::Capability => "capability",
            Self::KeyId => "COALESCE(key_id, '')",
            Self::GroupId => "COALESCE(group_id, '')",
            Self::Status => "CAST(status AS TEXT)",
            Self::Total => "'total'",
        }
    }
}

/// One aggregate row of a [`KeyStore::usage_summary`]: request counts by
/// status class, token totals, the estimated-vs-upstream split (ADR 003),
/// search units, media accounting and cost.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct UsageAggregate {
    /// The group value (a model id, provider name, ... per the grouping).
    pub group: String,
    /// Total requests in the group, whatever their status.
    pub requests: i64,
    /// Requests answered 2xx.
    pub requests_ok: i64,
    /// Requests answered 4xx (budget/quota refusals, bad requests, client
    /// disconnects recorded as 499).
    pub requests_client_error: i64,
    /// Requests answered 5xx (upstream and internal failures).
    pub requests_server_error: i64,
    /// Input/prompt tokens.
    pub tokens_in: i64,
    /// Output/completion tokens.
    pub tokens_out: i64,
    /// `tokens_in + tokens_out`.
    pub tokens_total: i64,
    /// Requests whose token counts were locally estimated (ADR 003).
    pub estimated_requests: i64,
    /// Requests whose counts came from the upstream response (including
    /// zero-consumption admission refusals, which are exact).
    pub upstream_requests: i64,
    /// Rerank search units, where the provider bills in them.
    pub search_units: i64,
    /// Media items (images, ...) across the group's requests (M9).
    pub media_count: i64,
    /// Total decoded media bytes across the group's requests (M9).
    pub media_bytes: i64,
    /// Cost in USD, from the configured price table.
    pub cost: f64,
}

/// One raw `usage_log` row, for cursor-paginated export (ADR 010).
///
/// Carries no prompt or response content: the table has no such columns by
/// construction (sovereignty pillar). `metadata` is the flat JSON object the
/// caller attached through the ADR 002 request-metadata header, and is the
/// only caller-supplied field here.
#[derive(Debug, Clone, PartialEq, serde::Serialize, sqlx::FromRow)]
pub struct UsageRow {
    /// Primary key, and the pagination cursor: rows are only ever appended.
    pub id: i64,
    /// The virtual key that made the call; `None` when auth was disabled.
    pub key_id: Option<String>,
    /// The key's budget group at accounting begin (ADR 009).
    pub group_id: Option<String>,
    /// Client-facing model id the client requested.
    pub model: String,
    /// Model that actually served the request (differs when a fallback fired).
    pub model_used: String,
    /// The route a virtual-model request took (ADR 014); `None` for a direct
    /// call and for rows written before the column existed.
    pub route: Option<String>,
    /// Provider instance that served the request.
    pub provider: String,
    /// `chat` | `embed` | `rerank` | `decisions`.
    pub capability: String,
    /// Input/prompt tokens.
    pub tokens_in: i64,
    /// Output/completion tokens.
    pub tokens_out: i64,
    /// Prompt tokens served from cache, when the upstream reported it.
    pub cached_tokens: Option<i64>,
    /// Reasoning tokens billed within the completion, when reported.
    pub reasoning_tokens: Option<i64>,
    /// Prompt tokens written to cache, when reported.
    pub cache_write_tokens: Option<i64>,
    /// Rerank search units, where the provider bills in them.
    pub search_units: Option<i64>,
    /// Number of media items in the request.
    pub media_count: i64,
    /// Total decoded media bytes in the request.
    pub media_bytes: i64,
    /// Whether the token counts were locally estimated (ADR 003).
    pub estimated: bool,
    /// Cost in USD derived from the configured price table.
    pub cost: f64,
    /// End-to-end latency of the call in milliseconds.
    pub latency_ms: i64,
    /// HTTP status returned to the client.
    pub status: i64,
    /// ADR 002 metadata as a compact JSON object, when supplied.
    pub metadata: Option<String>,
    /// Unix seconds.
    pub ts: i64,
}

/// One key's row in a budget flush (ADR 015): the absolute spend and the
/// billing watermark to persist together.
#[derive(Debug, Clone, PartialEq)]
pub struct FlushRow {
    /// The key id.
    pub key_id: String,
    /// Absolute spend in USD (the `budget_spent` column).
    pub spent_usd: f64,
    /// The billing watermark after this flush, micro-USD.
    pub billed_micro: i64,
}

/// One usage event to enqueue in the flush transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboxInsert {
    /// Event id (UUIDv7).
    pub id: String,
    /// Serialized event JSON.
    pub body: String,
    /// Creation time, unix ms (also the first attempt time).
    pub created_ms: i64,
}

/// A Lab team key with an expiry, as the `key.expiring` scan reads it
/// (ADR 015, amendment 2026-11-20).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpiringKey {
    /// The key id.
    pub id: String,
    /// The key name.
    pub name: String,
    /// Expiry, unix seconds.
    pub expires_at: i64,
    /// The key's `external_ref` (the Lab key id), if any.
    pub external_ref: Option<String>,
    /// The `account_ref` of the key's top-level group.
    pub account_ref: Option<String>,
}

/// Rows deleted per statement by [`KeyStore::purge_usage_older_than`].
pub const USAGE_PURGE_CHUNK: i64 = 5000;

/// Rows deleted per statement by [`KeyStore::outbox_purge_delivered`].
pub const OUTBOX_PURGE_CHUNK: i64 = 5000;

/// One due outbox row, as the sender reads it.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct OutboxRow {
    /// Event id.
    pub id: String,
    /// Serialized event JSON, sent verbatim.
    pub body: String,
    /// When a 2xx answer from the Lab first left this event out of
    /// `accepted`, unix ms; `None` until then (contract v2 section 3.5).
    pub first_skipped_ms: Option<i64>,
}

/// One row settled by [`KeyStore::outbox_record_skips`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedRow {
    /// Event id.
    pub id: String,
    /// The first skip, unix ms (`now_ms` when this was the first one).
    pub first_skipped_ms: i64,
    /// The event had been skipped for the whole window and is now dropped.
    pub dropped: bool,
}

/// Every `virtual_keys` column a [`VirtualKeyRecord`] reads, in one place so
/// a new column cannot be forgotten in one of the SELECTs.
macro_rules! key_columns {
    () => {
        "id, name, group_id, budget_max, budget_spent, rpm_limit, tpm_limit, \
         expires_at, disabled, created_at, deleted_at, external_ref, billed_micro"
    };
}

/// Every `budget_groups` column a [`GroupRecord`] reads.
macro_rules! group_columns {
    () => {
        "id, name, budget_max, budget_spent, created_at, deleted_at, account_ref, \
         bandwidth_micro_usd_per_gb, parent_id, project_ref"
    };
}

/// What [`KeyStore::list_keys_filtered`] returns: every condition is part of
/// the SQL (bound parameters), so a filtered listing never loads the whole
/// table to drop most of it in memory.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeyListFilter {
    /// Also list soft-deleted tombstones.
    pub include_deleted: bool,
    /// Only keys with exactly this `external_ref`.
    pub external_ref: Option<String>,
    /// Only keys whose group belongs to this account (the admin account
    /// scope, canonical form). A key with no group is in no account; a
    /// tombstoned group still counts, so the tombstones of its keys stay
    /// visible to their account.
    pub scope_account_ref: Option<String>,
    /// Only keys whose group belongs to this project (the admin project
    /// scope, ADR 029). Applied on top of `scope_account_ref`.
    pub scope_project_ref: Option<String>,
}

impl KeyListFilter {
    /// The query for this filter. Values are never part of the text: each
    /// `Some` field contributes one `?`, bound by
    /// [`KeyStore::list_keys_filtered`] in field order (`external_ref`,
    /// `scope_account_ref`, then `scope_project_ref`). Public so a test can check the plan of the SQL
    /// that actually runs.
    #[must_use]
    pub fn sql(&self) -> String {
        list_sql(key_columns!(), "virtual_keys", &self.conditions())
    }

    /// The query for one page of this filter ([`KeyStore::list_keys_page`]):
    /// the same conditions and order as [`sql`](Self::sql), plus the keyset
    /// bound when `after` is set and a `LIMIT`. Bind order: the filter's
    /// values, then the cursor's `created_at` and `id`, then the limit.
    #[must_use]
    pub fn page_sql(&self, after: bool) -> String {
        page_sql(key_columns!(), "virtual_keys", &self.conditions(), after)
    }

    fn conditions(&self) -> Vec<&'static str> {
        let mut conditions = Vec::new();
        if !self.include_deleted {
            conditions.push("deleted_at IS NULL");
        }
        if self.external_ref.is_some() {
            conditions.push("external_ref = ?");
        }
        if self.scope_account_ref.is_some() {
            conditions.push("group_id IN (SELECT id FROM budget_groups WHERE account_ref = ?)");
        }
        if self.scope_project_ref.is_some() {
            conditions.push("group_id IN (SELECT id FROM budget_groups WHERE project_ref = ?)");
        }
        conditions
    }
}

/// What [`KeyStore::list_groups_filtered`] returns; the group half of
/// [`KeyListFilter`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GroupListFilter {
    /// Also list soft-deleted tombstones.
    pub include_deleted: bool,
    /// Only groups with exactly this `account_ref` (canonical form).
    pub account_ref: Option<String>,
    /// Only the sub-groups of this group (ADR 020).
    pub parent_id: Option<String>,
    /// Only groups of this account (the admin account scope). Applied on top
    /// of `account_ref`: asking for another account narrows to nothing.
    pub scope_account_ref: Option<String>,
    /// Only groups of this project (ADR 029), as a query filter.
    pub project_ref: Option<String>,
    /// Only groups of this project (the admin project scope, ADR 029).
    /// Applied on top of `project_ref`, like `scope_account_ref`.
    pub scope_project_ref: Option<String>,
}

impl GroupListFilter {
    /// The values bound to [`sql`](Self::sql)'s placeholders, in order:
    /// `account_ref`, `parent_id`, `scope_account_ref`, `project_ref`,
    /// `scope_project_ref` (the `Some` ones only).
    fn bound(&self) -> impl Iterator<Item = &str> {
        [
            &self.account_ref,
            &self.parent_id,
            &self.scope_account_ref,
            &self.project_ref,
            &self.scope_project_ref,
        ]
        .into_iter()
        .flatten()
        .map(String::as_str)
    }

    /// The query for this filter; see [`KeyListFilter::sql`]. Bind order:
    /// `account_ref`, `parent_id`, `scope_account_ref`, `project_ref`,
    /// `scope_project_ref`.
    #[must_use]
    pub fn sql(&self) -> String {
        list_sql(group_columns!(), "budget_groups", &self.conditions())
    }

    /// The query for one page of this filter; see [`KeyListFilter::page_sql`].
    #[must_use]
    pub fn page_sql(&self, after: bool) -> String {
        page_sql(group_columns!(), "budget_groups", &self.conditions(), after)
    }

    fn conditions(&self) -> Vec<&'static str> {
        let mut conditions = Vec::new();
        if !self.include_deleted {
            conditions.push("deleted_at IS NULL");
        }
        if self.account_ref.is_some() {
            conditions.push("account_ref = ?");
        }
        if self.parent_id.is_some() {
            conditions.push("parent_id = ?");
        }
        if self.scope_account_ref.is_some() {
            conditions.push("account_ref = ?");
        }
        if self.project_ref.is_some() {
            conditions.push("project_ref = ?");
        }
        if self.scope_project_ref.is_some() {
            conditions.push("project_ref = ?");
        }
        conditions
    }
}

/// A position in a listing ordered by `(created_at, id)`: the last row of
/// the page before (ADR 023). Both columns are written once at creation and
/// never updated, so a position stays valid whatever is created, patched or
/// soft-deleted between two pages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListCursor {
    /// `created_at` of that row, unix seconds.
    pub created_at: i64,
    /// Its `id` (the tie-break within one second).
    pub id: String,
}

/// One page to read from a keyset-paginated listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageRequest {
    /// Most rows to return.
    pub limit: u32,
    /// Return rows strictly after this position; `None` starts at the
    /// beginning.
    pub after: Option<ListCursor>,
}

/// One page of a keyset-paginated listing.
#[derive(Debug, Clone, PartialEq)]
pub struct ListPage<T> {
    /// At most [`PageRequest::limit`] rows, oldest first.
    pub rows: Vec<T>,
    /// Where the next page starts; `None` when this page ends the listing.
    pub next: Option<ListCursor>,
}

impl<T> ListPage<T> {
    /// Build a page from `rows`, which were read with `LIMIT limit + 1`: the
    /// extra row only proves that more exist, so a page that happens to end
    /// the listing carries no cursor (no empty trailing page).
    fn cut(mut rows: Vec<T>, limit: u32, position: impl Fn(&T) -> ListCursor) -> Self {
        let limit = limit as usize;
        let more = rows.len() > limit;
        rows.truncate(limit);
        let next = if more {
            rows.last().map(position)
        } else {
            None
        };
        Self { rows, next }
    }
}

/// `SELECT columns FROM table [WHERE a AND b] ORDER BY created_at, id`, from
/// fixed fragments only (no caller-supplied text).
fn list_sql(columns: &str, table: &str, conditions: &[&str]) -> String {
    let mut sql = format!("SELECT {columns} FROM {table}");
    if !conditions.is_empty() {
        sql.push_str(" WHERE ");
        sql.push_str(&conditions.join(" AND "));
    }
    sql.push_str(" ORDER BY created_at, id");
    sql
}

/// [`list_sql`] for one page: the keyset bound `(created_at, id) > (?, ?)`
/// when `after` is set (a row-value comparison the `(created_at, id)` index
/// of migration 0021 answers by a seek, never an `OFFSET`), and `LIMIT ?`.
fn page_sql(columns: &str, table: &str, conditions: &[&str], after: bool) -> String {
    let mut conditions = conditions.to_vec();
    if after {
        conditions.push("(created_at, id) > (?, ?)");
    }
    let mut sql = list_sql(columns, table, &conditions);
    sql.push_str(" LIMIT ?");
    sql
}

/// Handle to the SQLite database (pooled; cheap to clone).
#[derive(Debug, Clone)]
pub struct KeyStore {
    pool: SqlitePool,
}

impl KeyStore {
    /// Open (creating if missing) the database at `url` - e.g.
    /// `sqlite:///var/lib/lumen/lumen.db` - and apply embedded
    /// migrations.
    pub async fn connect(url: &str) -> Result<Self, AuthError> {
        let options = SqliteConnectOptions::from_str(url)?
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .busy_timeout(Duration::from_secs(5));
        let pool = SqlitePoolOptions::new()
            .max_connections(4)
            .connect_with(options)
            .await?;
        Self::migrate(pool).await
    }

    /// Open a fresh in-memory database (tests and ephemeral runs).
    ///
    /// A single never-recycled connection: each new SQLite `:memory:`
    /// connection is a *different* empty database, so pooling more than one -
    /// or letting the pool close an idle one - would silently lose all data.
    pub async fn in_memory() -> Result<Self, AuthError> {
        let options = SqliteConnectOptions::from_str("sqlite::memory:")?;
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .idle_timeout(None)
            .max_lifetime(None)
            .connect_with(options)
            .await?;
        Self::migrate(pool).await
    }

    async fn migrate(pool: SqlitePool) -> Result<Self, AuthError> {
        sqlx::migrate!("./migrations").run(&pool).await?;
        Ok(Self { pool })
    }

    /// The underlying pool - a **test/diagnostic** escape hatch for
    /// assertions that need a raw query (e.g. row counts), mirroring
    /// [`Self::debug_dump`]. Never call this from request-path code.
    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    // ---- Virtual keys -------------------------------------------------------

    /// Create a virtual key. The returned [`PlaintextKey`] is the only copy of
    /// the clear key that will ever exist - the database gets its hash.
    pub async fn create_key(
        &self,
        params: NewKey,
    ) -> Result<(PlaintextKey, VirtualKeyRecord), AuthError> {
        if let Some(group_id) = &params.group_id {
            self.require_active_group(group_id).await?;
        }
        let plaintext = generate();
        let record = VirtualKeyRecord {
            id: random_id(),
            name: params.name,
            group_id: params.group_id,
            budget_max: params.budget_max,
            budget_spent: 0.0,
            rpm_limit: params.rpm_limit,
            tpm_limit: params.tpm_limit,
            expires_at: params.expires_at,
            disabled: false,
            created_at: now_unix(),
            deleted_at: None,
            external_ref: params.external_ref,
            billed_micro: 0,
        };
        sqlx::query(
            "INSERT INTO virtual_keys \
             (id, key_hash, name, group_id, budget_max, budget_spent, rpm_limit, tpm_limit, expires_at, disabled, created_at, external_ref) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&record.id)
        .bind(hash_key(plaintext.reveal()))
        .bind(&record.name)
        .bind(&record.group_id)
        .bind(record.budget_max)
        .bind(record.budget_spent)
        .bind(record.rpm_limit)
        .bind(record.tpm_limit)
        .bind(record.expires_at)
        .bind(record.disabled)
        .bind(record.created_at)
        .bind(&record.external_ref)
        .execute(&self.pool)
        .await?;
        Ok((plaintext, record))
    }

    /// Fail with [`AuthError::UnknownGroup`] unless `group_id` names an
    /// active (non-deleted) budget group.
    async fn require_active_group(&self, group_id: &str) -> Result<(), AuthError> {
        let exists = sqlx::query("SELECT 1 FROM budget_groups WHERE id = ? AND deleted_at IS NULL")
            .bind(group_id)
            .fetch_optional(&self.pool)
            .await?
            .is_some();
        if exists {
            Ok(())
        } else {
            Err(AuthError::UnknownGroup(group_id.to_owned()))
        }
    }

    /// Look a key up by the BLAKE3 hash of its plaintext. Deleted keys are
    /// invisible here: a tombstoned hash must never authenticate.
    pub async fn find_by_hash(&self, hash: &str) -> Result<Option<VirtualKeyRecord>, AuthError> {
        let record = sqlx::query_as::<_, VirtualKeyRecord>(concat!(
            "SELECT ",
            key_columns!(),
            " FROM virtual_keys WHERE key_hash = ? AND deleted_at IS NULL"
        ))
        .bind(hash)
        .fetch_optional(&self.pool)
        .await?;
        Ok(record)
    }

    /// Every **active** key **with its hash** - exclusively for building the
    /// in-memory [`AuthState`](crate::state::AuthState) at boot. The hash
    /// never leaves the auth layer; deleted keys never load.
    pub async fn load_auth_entries(&self) -> Result<Vec<(String, VirtualKeyRecord)>, AuthError> {
        let rows = sqlx::query(concat!(
            "SELECT key_hash, ",
            key_columns!(),
            " FROM virtual_keys WHERE deleted_at IS NULL"
        ))
        .fetch_all(&self.pool)
        .await?;
        let mut entries = Vec::with_capacity(rows.len());
        for row in rows {
            let hash: String = row.try_get("key_hash")?;
            let record = VirtualKeyRecord {
                id: row.try_get("id")?,
                name: row.try_get("name")?,
                group_id: row.try_get("group_id")?,
                budget_max: row.try_get("budget_max")?,
                budget_spent: row.try_get("budget_spent")?,
                rpm_limit: row.try_get("rpm_limit")?,
                tpm_limit: row.try_get("tpm_limit")?,
                expires_at: row.try_get("expires_at")?,
                disabled: row.try_get("disabled")?,
                created_at: row.try_get("created_at")?,
                deleted_at: row.try_get("deleted_at")?,
                external_ref: row.try_get("external_ref")?,
                billed_micro: row.try_get("billed_micro")?,
            };
            entries.push((hash, record));
        }
        Ok(entries)
    }

    /// Every active key, hash included nowhere - for the admin API. Pass
    /// `include_deleted = true` to also see tombstoned keys (audit view).
    pub async fn list_keys(
        &self,
        include_deleted: bool,
    ) -> Result<Vec<VirtualKeyRecord>, AuthError> {
        self.list_keys_filtered(&KeyListFilter {
            include_deleted,
            ..KeyListFilter::default()
        })
        .await
    }

    /// The keys matching `filter`, oldest first. The filter runs in SQL with
    /// bound parameters (`external_ref` through its index), not over every
    /// row in memory.
    ///
    /// # Errors
    ///
    /// [`AuthError::Db`] if the query fails.
    pub async fn list_keys_filtered(
        &self,
        filter: &KeyListFilter,
    ) -> Result<Vec<VirtualKeyRecord>, AuthError> {
        // Built from fixed fragments only; every value is bound below.
        let mut query = sqlx::query_as::<_, VirtualKeyRecord>(sqlx::AssertSqlSafe(filter.sql()));
        for value in [
            &filter.external_ref,
            &filter.scope_account_ref,
            &filter.scope_project_ref,
        ]
        .into_iter()
        .flatten()
        {
            query = query.bind(value.as_str());
        }
        Ok(query.fetch_all(&self.pool).await?)
    }

    /// One page of the keys matching `filter`, in the order of
    /// [`list_keys_filtered`](Self::list_keys_filtered): the pages of a walk
    /// concatenate to that listing (ADR 023).
    ///
    /// # Errors
    ///
    /// [`AuthError::Db`] if the query fails.
    pub async fn list_keys_page(
        &self,
        filter: &KeyListFilter,
        page: &PageRequest,
    ) -> Result<ListPage<VirtualKeyRecord>, AuthError> {
        // Built from fixed fragments only; every value is bound below.
        let sql = filter.page_sql(page.after.is_some());
        let mut query = sqlx::query_as::<_, VirtualKeyRecord>(sqlx::AssertSqlSafe(sql));
        for value in [
            &filter.external_ref,
            &filter.scope_account_ref,
            &filter.scope_project_ref,
        ]
        .into_iter()
        .flatten()
        {
            query = query.bind(value.as_str());
        }
        if let Some(after) = &page.after {
            query = query.bind(after.created_at).bind(after.id.as_str());
        }
        // One row past the page: it tells whether a next page exists.
        let rows = query
            .bind(i64::from(page.limit) + 1)
            .fetch_all(&self.pool)
            .await?;
        Ok(ListPage::cut(rows, page.limit, |key| ListCursor {
            created_at: key.created_at,
            id: key.id.clone(),
        }))
    }

    /// One live key by id: `None` for an unknown id or a tombstone.
    ///
    /// # Errors
    ///
    /// [`AuthError::Db`] if the query fails.
    pub async fn get_key(&self, id: &str) -> Result<Option<VirtualKeyRecord>, AuthError> {
        let record = sqlx::query_as::<_, VirtualKeyRecord>(concat!(
            "SELECT ",
            key_columns!(),
            " FROM virtual_keys WHERE id = ? AND deleted_at IS NULL"
        ))
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(record)
    }

    /// One key by id, tombstones included (`deleted_at` set): `None` only for
    /// an id that never existed. For the admin delete path, whose retry must
    /// still find a tombstoned row to repair a missed in-memory eviction.
    ///
    /// # Errors
    ///
    /// [`AuthError::Db`] if the query fails.
    pub async fn get_key_including_deleted(
        &self,
        id: &str,
    ) -> Result<Option<VirtualKeyRecord>, AuthError> {
        let record = sqlx::query_as::<_, VirtualKeyRecord>(concat!(
            "SELECT ",
            key_columns!(),
            " FROM virtual_keys WHERE id = ?"
        ))
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(record)
    }

    /// Apply a partial update; returns the updated record, or `None` when the
    /// id does not exist (or was deleted - tombstones reject updates).
    pub async fn update_key(
        &self,
        id: &str,
        patch: KeyPatch,
    ) -> Result<Option<VirtualKeyRecord>, AuthError> {
        // Validate a join BEFORE any write, so an unknown group rejects the
        // whole patch instead of half-applying it.
        if let Some(Some(group_id)) = &patch.group_id {
            self.require_active_group(group_id).await?;
        }
        // `group_id` is tri-state (ADR 009): COALESCE cannot express
        // clear-to-NULL, so a flag bind selects between "keep" and "set"
        // (where the set value may itself be NULL) in the same statement.
        let group_change = patch.group_id.is_some();
        let group_value = patch.group_id.flatten();
        let ref_change = patch.external_ref.is_some();
        let ref_value = patch.external_ref.flatten();
        // The write and the re-read commit together: a caller that gets an
        // error knows nothing was stored, so the row and the live entry
        // cannot part ways on a failed read after the write.
        let mut tx = self.pool.begin().await?;
        let changed = sqlx::query(
            "UPDATE virtual_keys SET \
               name = COALESCE(?, name), \
               budget_max = COALESCE(?, budget_max), \
               rpm_limit = COALESCE(?, rpm_limit), \
               tpm_limit = COALESCE(?, tpm_limit), \
               expires_at = COALESCE(?, expires_at), \
               disabled = COALESCE(?, disabled), \
               group_id = CASE WHEN ? THEN ? ELSE group_id END, \
               external_ref = CASE WHEN ? THEN ? ELSE external_ref END \
             WHERE id = ? AND deleted_at IS NULL",
        )
        .bind(patch.name)
        .bind(patch.budget_max)
        .bind(patch.rpm_limit)
        .bind(patch.tpm_limit)
        .bind(patch.expires_at)
        .bind(patch.disabled)
        .bind(group_change)
        .bind(group_value)
        .bind(ref_change)
        .bind(ref_value)
        .bind(id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if changed == 0 {
            return Ok(None);
        }
        let record = Self::fetch_key(&mut tx, id).await?;
        tx.commit().await?;
        Ok(record)
    }

    /// Soft-delete a key: stamp `deleted_at` (and set `disabled` as a belt
    /// and braces for any pre-tombstone reader) instead of removing the row,
    /// so `usage_log.key_id` attribution and audit history survive. Returns
    /// the tombstoned record, or `None` when the id is unknown or already
    /// deleted - a tombstone cannot be deleted twice.
    pub async fn delete_key(&self, id: &str) -> Result<Option<VirtualKeyRecord>, AuthError> {
        let mut tx = self.pool.begin().await?;
        let changed = sqlx::query(
            "UPDATE virtual_keys SET deleted_at = ?, disabled = 1 \
             WHERE id = ? AND deleted_at IS NULL",
        )
        .bind(now_unix())
        .bind(id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if changed == 0 {
            return Ok(None);
        }
        let record = Self::fetch_key(&mut tx, id).await?;
        tx.commit().await?;
        Ok(record)
    }

    /// Rotate a key's secret: generate a fresh plaintext through the same
    /// path as [`create_key`](Self::create_key) and swap the stored hash.
    /// Everything else - id, name, budgets, spend, quotas, expiry - is left
    /// untouched, so `usage_log` attribution is unbroken. Returns `None`
    /// when the id is unknown or deleted. The returned [`PlaintextKey`] is
    /// the only copy of the new clear key that will ever exist.
    pub async fn rotate_key(
        &self,
        id: &str,
    ) -> Result<Option<(PlaintextKey, VirtualKeyRecord)>, AuthError> {
        let plaintext = generate();
        let mut tx = self.pool.begin().await?;
        let changed =
            sqlx::query("UPDATE virtual_keys SET key_hash = ? WHERE id = ? AND deleted_at IS NULL")
                .bind(hash_key(plaintext.reveal()))
                .bind(id)
                .execute(&mut *tx)
                .await?
                .rows_affected();
        if changed == 0 {
            return Ok(None);
        }
        let record = Self::fetch_key(&mut tx, id).await?;
        tx.commit().await?;
        Ok(record.map(|record| (plaintext, record)))
    }

    /// Fetch one record by id, tombstoned or not, on `conn`: the re-read inside
    /// the transaction of a write.
    async fn fetch_key(
        conn: &mut SqliteConnection,
        id: &str,
    ) -> Result<Option<VirtualKeyRecord>, AuthError> {
        let record = sqlx::query_as::<_, VirtualKeyRecord>(concat!(
            "SELECT ",
            key_columns!(),
            " FROM virtual_keys WHERE id = ?"
        ))
        .bind(id)
        .fetch_optional(conn)
        .await?;
        Ok(record)
    }

    /// Persist absolute spent amounts `(key id, spent USD)` - the periodic
    /// flush of in-memory counters. One transaction for the whole batch.
    pub async fn persist_budgets(&self, spent: &[(String, f64)]) -> Result<(), AuthError> {
        let mut tx = self.pool.begin().await?;
        for (id, amount) in spent {
            sqlx::query("UPDATE virtual_keys SET budget_spent = ? WHERE id = ?")
                .bind(amount)
                .bind(id)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Persist a budget flush (ADR 015): every key's absolute spend and
    /// billing watermark, plus the usage events that bill the moved
    /// watermarks, in ONE transaction. The spend and its bill are committed
    /// together or not at all.
    pub async fn persist_flush(
        &self,
        rows: &[FlushRow],
        events: &[OutboxInsert],
    ) -> Result<(), AuthError> {
        self.persist_flush_with_alerts(rows, events, &[], 0).await
    }

    /// [`persist_flush`](Self::persist_flush) plus the Lab alert states of
    /// the budget alerts among `events` (ADR 015, amendment 2026-11-20): an
    /// alert, its subject's state and the spend that crossed it are
    /// committed together or not at all. States are applied in order, so the
    /// last one of a subject wins.
    pub async fn persist_flush_with_alerts(
        &self,
        rows: &[FlushRow],
        events: &[OutboxInsert],
        states: &[BudgetAlertState],
        now_ms: i64,
    ) -> Result<(), AuthError> {
        let mut tx = self.pool.begin().await?;
        for state in states {
            sqlx::query(
                "INSERT INTO lab_budget_alert_state \
                   (scope, subject_id, budget_max_micro, crossed, exhausted, updated_ms) \
                 VALUES (?, ?, ?, ?, ?, ?) \
                 ON CONFLICT (scope, subject_id) DO UPDATE SET \
                   budget_max_micro = excluded.budget_max_micro, crossed = excluded.crossed, \
                   exhausted = excluded.exhausted, updated_ms = excluded.updated_ms",
            )
            .bind(state.scope.as_str())
            .bind(&state.subject_id)
            .bind(state.budget_max_micro)
            .bind(i64::from(state.crossed))
            .bind(state.exhausted)
            .bind(now_ms)
            .execute(&mut *tx)
            .await?;
        }
        for row in rows {
            sqlx::query("UPDATE virtual_keys SET budget_spent = ?, billed_micro = ? WHERE id = ?")
                .bind(row.spent_usd)
                .bind(row.billed_micro)
                .bind(&row.key_id)
                .execute(&mut *tx)
                .await?;
        }
        for event in events {
            sqlx::query(
                "INSERT INTO usage_outbox (id, body, created_ms, next_attempt_ms) VALUES (?, ?, ?, ?)",
            )
            .bind(&event.id)
            .bind(&event.body)
            .bind(event.created_ms)
            .bind(event.created_ms)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Every recorded Lab budget alert state (boot, ADR 015 amendment
    /// 2026-11-20). A row with an unknown scope is skipped.
    pub async fn load_lab_budget_states(&self) -> Result<Vec<BudgetAlertState>, AuthError> {
        let rows = sqlx::query(
            "SELECT scope, subject_id, budget_max_micro, crossed, exhausted \
             FROM lab_budget_alert_state",
        )
        .fetch_all(&self.pool)
        .await?;
        let mut states = Vec::with_capacity(rows.len());
        for row in rows {
            let scope = match row.try_get::<String, _>("scope")?.as_str() {
                "key" => EventScope::Key,
                "group" => EventScope::Group,
                _ => continue,
            };
            states.push(BudgetAlertState {
                scope,
                subject_id: row.try_get("subject_id")?,
                budget_max_micro: row.try_get("budget_max_micro")?,
                crossed: u32::try_from(row.try_get::<i64, _>("crossed")?).unwrap_or(0),
                exhausted: row.try_get("exhausted")?,
            });
        }
        Ok(states)
    }

    /// Live, enabled keys of a group expiring in `(from_secs, to_secs]`,
    /// with the `account_ref` of their top-level group (a sub-group's
    /// parent, ADR 020). The `key.expiring` scan filters Lab teams.
    pub async fn lab_expiring_keys(
        &self,
        from_secs: i64,
        to_secs: i64,
    ) -> Result<Vec<ExpiringKey>, AuthError> {
        let rows = sqlx::query(
            "SELECT k.id, k.name, k.expires_at, k.external_ref, \
                    COALESCE(p.account_ref, g.account_ref) AS account_ref \
             FROM virtual_keys k \
             JOIN budget_groups g ON g.id = k.group_id AND g.deleted_at IS NULL \
             LEFT JOIN budget_groups p ON p.id = g.parent_id \
             WHERE k.deleted_at IS NULL AND k.disabled = 0 \
               AND k.expires_at > ? AND k.expires_at <= ? \
             ORDER BY k.expires_at, k.id",
        )
        .bind(from_secs)
        .bind(to_secs)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(|row| {
                Ok(ExpiringKey {
                    id: row.try_get("id")?,
                    name: row.try_get("name")?,
                    expires_at: row.try_get("expires_at")?,
                    external_ref: row.try_get("external_ref")?,
                    account_ref: row.try_get("account_ref")?,
                })
            })
            .collect()
    }

    /// Record one `key.expiring` notice and enqueue its event, in one
    /// transaction: `false` (and nothing enqueued) when the notice for this
    /// key, expiry and milestone was already recorded, by an earlier scan or
    /// another replica.
    pub async fn record_key_expiry_notice(
        &self,
        key_id: &str,
        expires_at: i64,
        days_left: u32,
        event: &OutboxInsert,
    ) -> Result<bool, AuthError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let inserted = sqlx::query(
            "INSERT OR IGNORE INTO lab_key_expiry_notices \
               (key_id, expires_at, days_left, created_ms) VALUES (?, ?, ?, ?)",
        )
        .bind(key_id)
        .bind(expires_at)
        .bind(i64::from(days_left))
        .bind(event.created_ms)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if inserted == 0 {
            tx.rollback().await?;
            return Ok(false);
        }
        sqlx::query(
            "INSERT OR IGNORE INTO usage_outbox (id, body, created_ms, next_attempt_ms) \
             VALUES (?, ?, ?, ?)",
        )
        .bind(&event.id)
        .bind(&event.body)
        .bind(event.created_ms)
        .bind(event.created_ms)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Up to `limit` pending events whose next attempt is due, oldest first.
    pub async fn outbox_due(&self, now_ms: i64, limit: i64) -> Result<Vec<OutboxRow>, AuthError> {
        let rows = sqlx::query_as::<_, OutboxRow>(
            "SELECT id, body, first_skipped_ms FROM usage_outbox \
             WHERE delivered_ms IS NULL AND dropped_ms IS NULL AND next_attempt_ms <= ? \
             ORDER BY created_ms, id LIMIT ?",
        )
        .bind(now_ms)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// Mark events acknowledged by the control plane. Returns rows changed.
    pub async fn outbox_mark_delivered(
        &self,
        ids: &[String],
        now_ms: i64,
    ) -> Result<u64, AuthError> {
        let mut tx = self.pool.begin().await?;
        let mut changed = 0;
        for id in ids {
            changed += sqlx::query(
                "UPDATE usage_outbox SET delivered_ms = ? WHERE id = ? AND delivered_ms IS NULL",
            )
            .bind(now_ms)
            .bind(id)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        }
        tx.commit().await?;
        Ok(changed)
    }

    /// Record that a reachable Lab left `ids` out of `accepted` at `now_ms`
    /// (contract v2 section 3.5). The first skip starts the clock
    /// (`first_skipped_ms`, never reset); an event whose earlier first skip
    /// is at least `window_ms` old is dropped instead: no longer pending,
    /// never resent, purged with delivered rows. A first skip never drops
    /// in the same call. One statement per row in one transaction, so the
    /// clock and the drop cannot race another sender. Rows already
    /// delivered or dropped are left alone and not returned.
    pub async fn outbox_record_skips(
        &self,
        ids: &[String],
        now_ms: i64,
        window_ms: i64,
    ) -> Result<Vec<SkippedRow>, AuthError> {
        let mut tx = self.pool.begin().await?;
        let mut settled = Vec::with_capacity(ids.len());
        for id in ids {
            // SET expressions read the row as it was before the update.
            let row = sqlx::query(
                "UPDATE usage_outbox SET \
                   first_skipped_ms = COALESCE(first_skipped_ms, ?1), \
                   dropped_ms = CASE WHEN first_skipped_ms IS NOT NULL \
                                      AND ?1 - first_skipped_ms >= ?2 THEN ?1 END \
                 WHERE id = ?3 AND delivered_ms IS NULL AND dropped_ms IS NULL \
                 RETURNING first_skipped_ms, dropped_ms",
            )
            .bind(now_ms)
            .bind(window_ms)
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
            if let Some(row) = row {
                settled.push(SkippedRow {
                    id: id.clone(),
                    first_skipped_ms: row.try_get("first_skipped_ms")?,
                    dropped: row.try_get::<Option<i64>, _>("dropped_ms")?.is_some(),
                });
            }
        }
        tx.commit().await?;
        Ok(settled)
    }

    /// Push failed events back: `attempts += 1` and the next attempt at
    /// `now + min(2^attempts s, 300 s) + jitter_ms`.
    pub async fn outbox_reschedule(
        &self,
        ids: &[String],
        now_ms: i64,
        jitter_ms: i64,
    ) -> Result<(), AuthError> {
        let mut tx = self.pool.begin().await?;
        for id in ids {
            sqlx::query(
                "UPDATE usage_outbox SET attempts = attempts + 1, \
                   next_attempt_ms = ? + MIN(300000, 1000 * (1 << MIN(attempts + 1, 9))) + ? \
                 WHERE id = ? AND delivered_ms IS NULL",
            )
            .bind(now_ms)
            .bind(jitter_ms)
            .bind(id)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Pending event count and the oldest pending `created_ms`.
    pub async fn outbox_stats(&self) -> Result<(i64, Option<i64>), AuthError> {
        let row = sqlx::query(
            "SELECT COUNT(*) AS n, MIN(created_ms) AS oldest FROM usage_outbox \
             WHERE delivered_ms IS NULL AND dropped_ms IS NULL",
        )
        .fetch_one(&self.pool)
        .await?;
        Ok((row.try_get("n")?, row.try_get("oldest")?))
    }

    /// Delete delivered or dropped events settled before `older_than_ms`; returns
    /// the total deleted. Deletes in chunks of [`OUTBOX_PURGE_CHUNK`] rows,
    /// yielding between chunks, so a large backlog never holds the SQLite
    /// write lock (shared with the budget flush) for one long statement.
    pub async fn outbox_purge_delivered(&self, older_than_ms: i64) -> Result<u64, AuthError> {
        let mut total = 0;
        loop {
            let purged = sqlx::query(
                "DELETE FROM usage_outbox WHERE rowid IN (\
                   SELECT rowid FROM usage_outbox \
                   WHERE (delivered_ms IS NOT NULL AND delivered_ms < ?) \
                      OR (dropped_ms IS NOT NULL AND dropped_ms < ?) LIMIT ?)",
            )
            .bind(older_than_ms)
            .bind(older_than_ms)
            .bind(OUTBOX_PURGE_CHUNK)
            .execute(&self.pool)
            .await?
            .rows_affected();
            total += purged;
            if purged < OUTBOX_PURGE_CHUNK.unsigned_abs() {
                return Ok(total);
            }
            tokio::task::yield_now().await;
        }
    }

    // ---- Budget groups (ADR 009) --------------------------------------------

    /// Create a budget group. Groups have no secret: the record is the whole
    /// story.
    ///
    /// With `parent_id` the group is a sub-group (ADR 020, ADR 029). The
    /// parent must be live ([`AuthError::UnknownGroup`] otherwise) and either
    /// top-level or the child of a top-level group: chains are at most three
    /// groups deep ([`AuthError::SubGroupRule`]). The sub-group copies the
    /// parent's `account_ref` and `project_ref`.
    ///
    /// With `project_ref` it is a project group (ADR 029): the parent must be
    /// a top-level group with an `account_ref`, and the account has no other
    /// live project group for that project ([`AuthError::SubGroupRule`]).
    ///
    /// The parent is read and the row written in one IMMEDIATE transaction:
    /// the read cannot race a concurrent delete of the parent, and the write
    /// lock is taken up front (see
    /// [`insert_config_version`](Self::insert_config_version) for why a
    /// deferred read-then-write fails under the flushers).
    pub async fn create_group(&self, params: NewGroup) -> Result<GroupRecord, AuthError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let (account_ref, project_ref) = match params.parent_id.as_deref() {
            None => (
                params
                    .account_ref
                    .map(crate::billing::canonical_account_ref),
                None,
            ),
            Some(parent_id) => {
                let parent = Self::live_group(&mut tx, parent_id)
                    .await?
                    .ok_or_else(|| AuthError::UnknownGroup(parent_id.to_owned()))?;
                if let Some(grandparent_id) = parent.parent_id.as_deref() {
                    let grandparent_has_parent: Option<Option<String>> =
                        sqlx::query_scalar("SELECT parent_id FROM budget_groups WHERE id = ?")
                            .bind(grandparent_id)
                            .fetch_optional(&mut *tx)
                            .await?;
                    if grandparent_has_parent.flatten().is_some() {
                        return Err(AuthError::SubGroupRule(format!(
                            "group '{parent_id}' is already two levels deep: groups nest at \
                             most three levels (a top-level group, a sub-group, a pool)"
                        )));
                    }
                }
                match params.project_ref {
                    None => (parent.account_ref, parent.project_ref),
                    Some(project) => {
                        let project = crate::billing::canonical_account_ref(project);
                        if parent.is_sub_group() {
                            return Err(AuthError::SubGroupRule(format!(
                                "`project_ref` is only allowed on a direct child of a top-level \
                                 group; group '{parent_id}' is a sub-group (its pools inherit \
                                 its project)"
                            )));
                        }
                        let Some(account) = parent.account_ref else {
                            return Err(AuthError::SubGroupRule(format!(
                                "a project group needs a parent with an `account_ref`; group \
                                 '{parent_id}' has none"
                            )));
                        };
                        // Unique per (account, project), not per parent:
                        // two top-level groups may share an `account_ref`.
                        // Same shape as `find_project_group`.
                        let taken: Option<String> = sqlx::query_scalar(
                            "SELECT g.id FROM budget_groups g \
                               JOIN budget_groups p ON p.id = g.parent_id \
                             WHERE g.account_ref = ? AND g.project_ref = ? \
                               AND g.deleted_at IS NULL AND p.parent_id IS NULL",
                        )
                        .bind(&account)
                        .bind(&project)
                        .fetch_optional(&mut *tx)
                        .await?;
                        if let Some(existing) = taken {
                            return Err(AuthError::SubGroupRule(format!(
                                "project '{project}' already has a live project group, \
                                 '{existing}'"
                            )));
                        }
                        (Some(account), Some(project))
                    }
                }
            }
        };
        let record = GroupRecord {
            id: random_id(),
            name: params.name,
            budget_max: params.budget_max,
            budget_spent: 0.0,
            created_at: now_unix(),
            deleted_at: None,
            account_ref,
            bandwidth_micro_usd_per_gb: 0,
            parent_id: params.parent_id,
            project_ref,
        };
        sqlx::query(
            "INSERT INTO budget_groups \
               (id, name, budget_max, budget_spent, created_at, account_ref, parent_id, \
                project_ref) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&record.id)
        .bind(&record.name)
        .bind(record.budget_max)
        .bind(record.budget_spent)
        .bind(record.created_at)
        .bind(&record.account_ref)
        .bind(&record.parent_id)
        .bind(&record.project_ref)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(record)
    }

    /// One live group, read on `conn`.
    async fn live_group(
        conn: &mut SqliteConnection,
        id: &str,
    ) -> Result<Option<GroupRecord>, AuthError> {
        Ok(sqlx::query_as::<_, GroupRecord>(concat!(
            "SELECT ",
            group_columns!(),
            " FROM budget_groups WHERE id = ? AND deleted_at IS NULL"
        ))
        .bind(id)
        .fetch_optional(conn)
        .await?)
    }

    /// The live project group of `project` in `account` (ADR 029): the
    /// group with that `project_ref` whose parent is top-level. `None` when
    /// the project has none.
    ///
    /// # Errors
    ///
    /// [`AuthError::Db`] if the query fails.
    pub async fn find_project_group(
        &self,
        account: &str,
        project: &str,
    ) -> Result<Option<GroupRecord>, AuthError> {
        Ok(sqlx::query_as::<_, GroupRecord>(
            "SELECT g.id, g.name, g.budget_max, g.budget_spent, g.created_at, g.deleted_at, \
                    g.account_ref, g.bandwidth_micro_usd_per_gb, g.parent_id, g.project_ref \
             FROM budget_groups g JOIN budget_groups p ON p.id = g.parent_id \
             WHERE g.account_ref = ? AND g.project_ref = ? AND g.deleted_at IS NULL \
               AND p.parent_id IS NULL \
             ORDER BY g.created_at, g.id LIMIT 1",
        )
        .bind(account)
        .bind(project)
        .fetch_optional(&self.pool)
        .await?)
    }

    /// The live project group that `params` would create a second time, so a
    /// caller whose first answer was lost can ask again: same parent, same
    /// project, same name, and no other budget than the group's own. `None`
    /// when `params` does not repeat a creation ([`create_group`] then
    /// creates the group, or refuses it).
    ///
    /// # Errors
    ///
    /// [`AuthError::Db`] if the query fails.
    ///
    /// [`create_group`]: Self::create_group
    pub async fn repeated_project_group(
        &self,
        params: &NewGroup,
    ) -> Result<Option<GroupRecord>, AuthError> {
        let (Some(parent_id), Some(project)) = (&params.parent_id, &params.project_ref) else {
            return Ok(None);
        };
        let Some(account) = self
            .get_group(parent_id)
            .await?
            .and_then(|parent| parent.account_ref)
        else {
            return Ok(None);
        };
        let project = crate::billing::canonical_account_ref(project.clone());
        Ok(self
            .find_project_group(&account, &project)
            .await?
            .filter(|group| {
                group.parent_id.as_ref() == Some(parent_id)
                    && group.name == params.name
                    && (params.budget_max.is_none() || params.budget_max == group.budget_max)
            }))
    }

    /// Whether `group` is a project group (ADR 029): it carries a
    /// `project_ref` and its parent is top-level. A pool carries its
    /// project's `project_ref` too, but its parent is the project group.
    ///
    /// # Errors
    ///
    /// [`AuthError::Db`] if the query fails.
    pub async fn is_project_group(&self, group: &GroupRecord) -> Result<bool, AuthError> {
        let (Some(_), Some(parent_id)) = (&group.project_ref, &group.parent_id) else {
            return Ok(false);
        };
        let parent_of_parent: Option<Option<String>> =
            sqlx::query_scalar("SELECT parent_id FROM budget_groups WHERE id = ?")
                .bind(parent_id)
                .fetch_optional(&self.pool)
                .await?;
        Ok(matches!(parent_of_parent, Some(None)))
    }

    /// How many live sub-groups `id` has (ADR 020).
    async fn live_sub_groups(conn: &mut SqliteConnection, id: &str) -> Result<i64, AuthError> {
        let count: i64 = sqlx::query(
            "SELECT COUNT(*) AS n FROM budget_groups \
             WHERE parent_id = ? AND deleted_at IS NULL",
        )
        .bind(id)
        .fetch_one(conn)
        .await?
        .try_get("n")?;
        Ok(count)
    }

    /// The sub-group rules of a group patch (ADR 020), read on `conn`.
    /// `Ok(false)` when the group is not live (the caller's 404).
    async fn sub_group_patch_rules(
        conn: &mut SqliteConnection,
        id: &str,
        patch: &GroupPatch,
    ) -> Result<bool, AuthError> {
        if patch.account_ref.is_none() && patch.bandwidth_micro_usd_per_gb.is_none() {
            return Ok(true);
        }
        let current = sqlx::query_as::<_, GroupRecord>(concat!(
            "SELECT ",
            group_columns!(),
            " FROM budget_groups WHERE id = ? AND deleted_at IS NULL"
        ))
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?;
        let Some(current) = current else {
            return Ok(false);
        };
        if current.is_sub_group() {
            return Err(AuthError::SubGroupRule(
                "a sub-group takes `account_ref` and `bandwidth_micro_usd_per_gb` \
                 from its parent"
                    .to_owned(),
            ));
        }
        if patch.account_ref.is_some() {
            let subs = Self::live_sub_groups(conn, id).await?;
            if subs > 0 {
                return Err(AuthError::SubGroupRule(format!(
                    "group '{id}' has {subs} live sub-group(s): its `account_ref` \
                     cannot change"
                )));
            }
        }
        Ok(true)
    }

    /// Check a group patch against the sub-group rules without writing, so a
    /// caller can refuse it before work the write needs first (the billing
    /// flush ahead of an `account_ref` change). `Ok(false)` when the group is
    /// not live. [`update_group`](Self::update_group) checks again, inside
    /// its write transaction.
    ///
    /// # Errors
    /// [`AuthError::SubGroupRule`], or [`AuthError::Db`].
    pub async fn check_group_patch(&self, id: &str, patch: &GroupPatch) -> Result<bool, AuthError> {
        let mut conn = self.pool.acquire().await?;
        Self::sub_group_patch_rules(&mut conn, id, patch).await
    }

    /// Every active group - for the admin API. Pass `include_deleted = true`
    /// to also see tombstones (audit view).
    pub async fn list_groups(&self, include_deleted: bool) -> Result<Vec<GroupRecord>, AuthError> {
        self.list_groups_filtered(&GroupListFilter {
            include_deleted,
            ..GroupListFilter::default()
        })
        .await
    }

    /// The groups matching `filter`, oldest first; the group half of
    /// [`list_keys_filtered`](Self::list_keys_filtered).
    ///
    /// # Errors
    ///
    /// [`AuthError::Db`] if the query fails.
    pub async fn list_groups_filtered(
        &self,
        filter: &GroupListFilter,
    ) -> Result<Vec<GroupRecord>, AuthError> {
        // Built from fixed fragments only; every value is bound below.
        let mut query = sqlx::query_as::<_, GroupRecord>(sqlx::AssertSqlSafe(filter.sql()));
        for value in filter.bound() {
            query = query.bind(value);
        }
        Ok(query.fetch_all(&self.pool).await?)
    }

    /// One page of the groups matching `filter`; the group half of
    /// [`list_keys_page`](Self::list_keys_page).
    ///
    /// # Errors
    ///
    /// [`AuthError::Db`] if the query fails.
    pub async fn list_groups_page(
        &self,
        filter: &GroupListFilter,
        page: &PageRequest,
    ) -> Result<ListPage<GroupRecord>, AuthError> {
        // Built from fixed fragments only; every value is bound below.
        let sql = filter.page_sql(page.after.is_some());
        let mut query = sqlx::query_as::<_, GroupRecord>(sqlx::AssertSqlSafe(sql));
        for value in filter.bound() {
            query = query.bind(value);
        }
        if let Some(after) = &page.after {
            query = query.bind(after.created_at).bind(after.id.as_str());
        }
        let rows = query
            .bind(i64::from(page.limit) + 1)
            .fetch_all(&self.pool)
            .await?;
        Ok(ListPage::cut(rows, page.limit, |group| ListCursor {
            created_at: group.created_at,
            id: group.id.clone(),
        }))
    }

    /// One live group by id: `None` for an unknown id or a tombstone.
    ///
    /// # Errors
    ///
    /// [`AuthError::Db`] if the query fails.
    pub async fn get_group(&self, id: &str) -> Result<Option<GroupRecord>, AuthError> {
        let record = sqlx::query_as::<_, GroupRecord>(concat!(
            "SELECT ",
            group_columns!(),
            " FROM budget_groups WHERE id = ? AND deleted_at IS NULL"
        ))
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(record)
    }

    /// Every **active** group - exclusively for building the in-memory
    /// [`AuthState`](crate::state::AuthState) at boot and on reload.
    pub async fn load_groups(&self) -> Result<Vec<GroupRecord>, AuthError> {
        self.list_groups(false).await
    }

    /// Apply a partial update; returns the updated record, or `None` when
    /// the id does not exist (or was deleted - tombstones reject updates).
    ///
    /// Sub-group rules (ADR 020), [`AuthError::SubGroupRule`]: a sub-group
    /// takes `account_ref` and the bandwidth rate from its parent, so it
    /// cannot set either, and a group with live sub-groups cannot change its
    /// `account_ref` (the pool and its sub-groups would bill to different
    /// accounts).
    pub async fn update_group(
        &self,
        id: &str,
        patch: GroupPatch,
    ) -> Result<Option<GroupRecord>, AuthError> {
        // One IMMEDIATE transaction: a sub-group created between the rule
        // check and the write would otherwise keep the old `account_ref`.
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        if !Self::sub_group_patch_rules(&mut tx, id, &patch).await? {
            return Ok(None);
        }
        let ref_change = patch.account_ref.is_some();
        let ref_value = patch
            .account_ref
            .flatten()
            .map(crate::billing::canonical_account_ref);
        let changed = sqlx::query(
            "UPDATE budget_groups SET \
               name = COALESCE(?, name), \
               budget_max = COALESCE(?, budget_max), \
               account_ref = CASE WHEN ? THEN ? ELSE account_ref END, \
               bandwidth_micro_usd_per_gb = COALESCE(?, bandwidth_micro_usd_per_gb) \
             WHERE id = ? AND deleted_at IS NULL",
        )
        .bind(patch.name)
        .bind(patch.budget_max)
        .bind(ref_change)
        .bind(ref_value)
        .bind(patch.bandwidth_micro_usd_per_gb)
        .bind(id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if changed == 0 {
            return Ok(None);
        }
        let record = Self::fetch_group(&mut tx, id).await?;
        tx.commit().await?;
        Ok(record)
    }

    /// Soft-delete a group, refusing while it still has active member keys
    /// (they would silently fall out of pool enforcement otherwise). The
    /// tombstone keeps `usage_log.group_id` attribution, mirroring key
    /// deletion.
    pub async fn delete_group(&self, id: &str) -> Result<DeleteGroupOutcome, AuthError> {
        let members: i64 = sqlx::query(
            "SELECT COUNT(*) AS n FROM virtual_keys \
             WHERE group_id = ? AND deleted_at IS NULL",
        )
        .bind(id)
        .fetch_one(&self.pool)
        .await?
        .try_get("n")?;
        if members > 0 {
            // Only report members for a group that actually exists (and is
            // not already tombstoned) - otherwise fall through to NotFound.
            let active =
                sqlx::query("SELECT 1 FROM budget_groups WHERE id = ? AND deleted_at IS NULL")
                    .bind(id)
                    .fetch_optional(&self.pool)
                    .await?
                    .is_some();
            if active {
                return Ok(DeleteGroupOutcome::HasMembers(members));
            }
        }
        // The tombstone and the pool rows go together: a deleted group must
        // not leave sealed team keys behind. IMMEDIATE, so no sub-group can be
        // created between the check below and the tombstone.
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        // A parent refuses deletion while sub-groups draw from it (ADR 020):
        // their keys would lose the pool that bounds them.
        let subs = Self::live_sub_groups(&mut tx, id).await?;
        if subs > 0 {
            return Ok(DeleteGroupOutcome::HasSubGroups(subs));
        }
        let changed = sqlx::query(
            "UPDATE budget_groups SET deleted_at = ? WHERE id = ? AND deleted_at IS NULL",
        )
        .bind(now_unix())
        .bind(id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if changed == 0 {
            return Ok(DeleteGroupOutcome::NotFound);
        }
        sqlx::query("DELETE FROM group_provider_keys WHERE group_id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM group_provider_settings WHERE group_id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        Self::drop_project_virtual_models(&mut tx, id).await?;
        let record = Self::fetch_group(&mut tx, id).await?;
        tx.commit().await?;
        match record {
            Some(record) => Ok(DeleteGroupOutcome::Deleted(record)),
            None => Ok(DeleteGroupOutcome::NotFound),
        }
    }

    /// When `id` is a project group (ADR 029), drop its project's virtual
    /// models with it, so a project group recreated for the same project
    /// starts empty. The row is not removed but emptied: the empty document
    /// with the hash of a project that never wrote one, under a new
    /// generation, so every process sharing the database drops the models
    /// at its next refresh (a removed row would never reach them).
    async fn drop_project_virtual_models(
        conn: &mut SqliteConnection,
        id: &str,
    ) -> Result<(), AuthError> {
        let project: Option<(String, String)> = sqlx::query_as(
            "SELECT g.account_ref, g.project_ref \
             FROM budget_groups g JOIN budget_groups p ON p.id = g.parent_id \
             WHERE g.id = ? AND g.account_ref IS NOT NULL AND g.project_ref IS NOT NULL \
               AND p.parent_id IS NULL",
        )
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?;
        let Some((account, project)) = project else {
            return Ok(());
        };
        let generation: i64 = sqlx::query_scalar(
            "SELECT COALESCE(MAX(generation), 0) + 1 FROM account_virtual_models",
        )
        .fetch_one(&mut *conn)
        .await?;
        sqlx::query(
            "UPDATE account_virtual_models \
             SET document = ?, hash = ?, generation = ?, updated_at = ? \
             WHERE account_ref = ? AND project_ref = ?",
        )
        .bind(EMPTY_VIRTUAL_MODELS)
        .bind(
            blake3::hash(EMPTY_VIRTUAL_MODELS.as_bytes())
                .to_hex()
                .to_string(),
        )
        .bind(generation)
        .bind(now_unix())
        .bind(&account)
        .bind(&project)
        .execute(&mut *conn)
        .await?;
        Ok(())
    }

    /// Fetch one group by id, tombstoned or not, on `conn`: the re-read inside
    /// the transaction of a write.
    async fn fetch_group(
        conn: &mut SqliteConnection,
        id: &str,
    ) -> Result<Option<GroupRecord>, AuthError> {
        let record = sqlx::query_as::<_, GroupRecord>(concat!(
            "SELECT ",
            group_columns!(),
            " FROM budget_groups WHERE id = ?"
        ))
        .bind(id)
        .fetch_optional(conn)
        .await?;
        Ok(record)
    }

    /// Atomically raise a key's budget cap by `amount` USD (admin grant).
    /// The increment happens inside SQLite (`budget_max = budget_max + ?`),
    /// never as a read-modify-write, so two concurrent grants both land.
    /// Spend is untouched. `Ok(None)` when the id is unknown or the key is
    /// soft-deleted; [`AuthError::NoBudgetCap`] when the key is active but
    /// capless (`budget_max` NULL) - there is no cap to raise, the caller
    /// must set one with a patch first. Amount-sign validation is the HTTP
    /// handler's job, not the store's.
    pub async fn grant_key_budget(
        &self,
        id: &str,
        amount: f64,
    ) -> Result<Option<VirtualKeyRecord>, AuthError> {
        let mut tx = self.pool.begin().await?;
        let changed = sqlx::query(
            "UPDATE virtual_keys SET budget_max = budget_max + ? \
             WHERE id = ? AND deleted_at IS NULL AND budget_max IS NOT NULL",
        )
        .bind(amount)
        .bind(id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if changed == 0 {
            // Nothing matched: unknown, tombstoned, or active-but-capless.
            return match Self::fetch_key(&mut tx, id).await? {
                Some(record) if record.deleted_at.is_none() => {
                    Err(AuthError::NoBudgetCap(id.to_owned()))
                }
                _ => Ok(None),
            };
        }
        let record = Self::fetch_key(&mut tx, id).await?;
        tx.commit().await?;
        Ok(record)
    }

    /// The group half of [`grant_key_budget`](Self::grant_key_budget):
    /// atomically raise a pool's cap by `amount` USD. Same contract -
    /// `Ok(None)` for unknown/deleted, [`AuthError::NoBudgetCap`] for an
    /// active capless pool, spend untouched.
    pub async fn grant_group_budget(
        &self,
        id: &str,
        amount: f64,
    ) -> Result<Option<GroupRecord>, AuthError> {
        let mut tx = self.pool.begin().await?;
        let changed = sqlx::query(
            "UPDATE budget_groups SET budget_max = budget_max + ? \
             WHERE id = ? AND deleted_at IS NULL AND budget_max IS NOT NULL",
        )
        .bind(amount)
        .bind(id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if changed == 0 {
            return match Self::fetch_group(&mut tx, id).await? {
                Some(record) if record.deleted_at.is_none() => {
                    Err(AuthError::NoBudgetCap(id.to_owned()))
                }
                _ => Ok(None),
            };
        }
        let record = Self::fetch_group(&mut tx, id).await?;
        tx.commit().await?;
        Ok(record)
    }

    /// Persist absolute pool spend `(group id, spent USD)` - the group half
    /// of the periodic budget flush. One transaction for the whole batch.
    pub async fn persist_group_budgets(&self, spent: &[(String, f64)]) -> Result<(), AuthError> {
        let mut tx = self.pool.begin().await?;
        for (id, amount) in spent {
            sqlx::query("UPDATE budget_groups SET budget_spent = ? WHERE id = ?")
                .bind(amount)
                .bind(id)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    // ---- Usage log ----------------------------------------------------------

    /// Insert a batch of usage records in one transaction (the async writer's
    /// flush path).
    pub async fn insert_usage(&self, batch: &[UsageRecord]) -> Result<(), AuthError> {
        let mut tx = self.pool.begin().await?;
        for rec in batch {
            sqlx::query(
                "INSERT INTO usage_log \
                 (key_id, group_id, model, model_used, route, provider, capability, tokens_in, tokens_out, search_units, cached_tokens, reasoning_tokens, cache_write_tokens, media_count, media_bytes, estimated, cost, latency_ms, status, metadata, ts) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(&rec.key_id)
            .bind(&rec.group_id)
            .bind(&rec.model)
            .bind(&rec.model_used)
            .bind(&rec.route)
            .bind(&rec.provider)
            .bind(&rec.capability)
            .bind(rec.tokens_in)
            .bind(rec.tokens_out)
            .bind(rec.search_units)
            .bind(rec.cached_tokens)
            .bind(rec.reasoning_tokens)
            .bind(rec.cache_write_tokens)
            .bind(rec.media_count)
            .bind(rec.media_bytes)
            .bind(rec.estimated)
            .bind(rec.cost)
            .bind(rec.latency_ms)
            .bind(i64::from(rec.status))
            .bind(&rec.metadata)
            .bind(rec.ts)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Delete usage entries with `ts` strictly older than `cutoff` (retention
    /// purge). Returns the number of rows removed.
    ///
    /// Deletes oldest-first in chunks of [`USAGE_PURGE_CHUNK`] rows, yielding
    /// between chunks, like
    /// [`outbox_purge_delivered`](Self::outbox_purge_delivered): one
    /// unbounded `DELETE` over a large table would hold the SQLite write lock
    /// (shared with the budget flush and the usage writer) past their busy
    /// timeout. Each chunk commits on its own, so an error part-way keeps
    /// what was already purged and the next run resumes.
    pub async fn purge_usage_older_than(&self, cutoff: i64) -> Result<u64, AuthError> {
        let mut total = 0;
        loop {
            let purged = sqlx::query(
                "DELETE FROM usage_log WHERE id IN (\
                   SELECT id FROM usage_log WHERE ts < ? ORDER BY ts LIMIT ?)",
            )
            .bind(cutoff)
            .bind(USAGE_PURGE_CHUNK)
            .execute(&self.pool)
            .await?
            .rows_affected();
            total += purged;
            if purged < USAGE_PURGE_CHUNK.unsigned_abs() {
                return Ok(total);
            }
            tokio::task::yield_now().await;
        }
    }

    /// Aggregate the usage log per `group_by`, under `filter` (issue #64).
    ///
    /// Serves `GET /admin/usage` - an admin read, off the request path by
    /// design (the request path only ever touches the bounded channel). The
    /// `WHERE` clause always carries the `ts` window, so an unscoped report
    /// rides `idx_usage_log_ts`, one scoped to a group, an account or a
    /// project rides `idx_usage_log_group_ts` (its groups, within the window),
    /// and a `key_id` filter rides `idx_usage_log_key_id`.
    /// Groups are ordered by cost (descending, then group name) and capped at
    /// `filter.limit` rows, so the result stays bounded whatever the table
    /// holds.
    pub async fn usage_summary(
        &self,
        filter: &UsageFilter,
        group_by: UsageGroupBy,
    ) -> Result<Vec<UsageAggregate>, AuthError> {
        // The SQL text is assembled ONLY from fixed fragments (the group
        // expression is a closed enum); every caller value arrives as a bind.
        let mut sql = format!(
            "SELECT {expr} AS grp, \
             COUNT(*) AS requests, \
             SUM(CASE WHEN status BETWEEN 200 AND 299 THEN 1 ELSE 0 END) AS requests_ok, \
             SUM(CASE WHEN status BETWEEN 400 AND 499 THEN 1 ELSE 0 END) AS requests_client_error, \
             SUM(CASE WHEN status >= 500 THEN 1 ELSE 0 END) AS requests_server_error, \
             SUM(tokens_in) AS tokens_in, \
             SUM(tokens_out) AS tokens_out, \
             SUM(CASE WHEN estimated THEN 1 ELSE 0 END) AS estimated_requests, \
             SUM(COALESCE(search_units, 0)) AS search_units, \
             SUM(media_count) AS media_count, \
             SUM(media_bytes) AS media_bytes, \
             SUM(cost) AS cost \
             FROM usage_log WHERE ts >= ? AND ts <= ?",
            expr = group_by.group_expr()
        );
        for (present, clause) in [
            (filter.key_id.is_some(), " AND key_id = ?"),
            (filter.group_id.is_some(), " AND group_id = ?"),
            (filter.model.is_some(), " AND model = ?"),
            (filter.provider.is_some(), " AND provider = ?"),
        ] {
            if present {
                sql.push_str(clause);
            }
        }
        // Rows written before ADR 017 carry `systemone`, so a decisions filter
        // matches both spellings (fixed fragments only, one `?` per value).
        let capability_values = capability_values(filter.capability.as_deref());
        match capability_values.len() {
            0 => {}
            1 => sql.push_str(" AND capability IN (?)"),
            _ => sql.push_str(" AND capability IN (?, ?)"),
        }
        if filter.account_ref.is_some() {
            sql.push_str(" AND group_id IN (SELECT id FROM budget_groups WHERE account_ref = ?)");
        }
        if filter.project_ref.is_some() {
            sql.push_str(" AND group_id IN (SELECT id FROM budget_groups WHERE project_ref = ?)");
        }
        sql.push_str(" GROUP BY grp ORDER BY cost DESC, grp ASC LIMIT ?");

        // AssertSqlSafe: audited above - only fixed fragments (the capability
        // clause is one of two fixed `IN` lists) and binds.
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(filter.since)
            .bind(filter.until);
        for value in [
            &filter.key_id,
            &filter.group_id,
            &filter.model,
            &filter.provider,
        ]
        .into_iter()
        .flatten()
        {
            query = query.bind(value);
        }
        for value in capability_values {
            query = query.bind(value);
        }
        // Same order as the clauses above: the account and project filters
        // come last.
        if let Some(account) = &filter.account_ref {
            query = query.bind(account);
        }
        if let Some(project) = &filter.project_ref {
            query = query.bind(project);
        }
        let rows = query.bind(filter.limit).fetch_all(&self.pool).await?;

        let mut groups = Vec::with_capacity(rows.len());
        for row in rows {
            let requests: i64 = row.try_get("requests")?;
            let tokens_in: i64 = row.try_get("tokens_in")?;
            let tokens_out: i64 = row.try_get("tokens_out")?;
            let estimated_requests: i64 = row.try_get("estimated_requests")?;
            groups.push(UsageAggregate {
                group: row.try_get("grp")?,
                requests,
                requests_ok: row.try_get("requests_ok")?,
                requests_client_error: row.try_get("requests_client_error")?,
                requests_server_error: row.try_get("requests_server_error")?,
                tokens_in,
                tokens_out,
                tokens_total: tokens_in.saturating_add(tokens_out),
                estimated_requests,
                upstream_requests: requests.saturating_sub(estimated_requests),
                search_units: row.try_get("search_units")?,
                media_count: row.try_get("media_count")?,
                media_bytes: row.try_get("media_bytes")?,
                cost: row.try_get("cost")?,
            });
        }
        Ok(groups)
    }

    /// Export raw usage rows in `[since, until]`, ordered by `id`, starting
    /// strictly after `cursor` (`None` starts at the beginning of the window).
    ///
    /// Pagination is by primary key rather than `LIMIT`/`OFFSET` on purpose:
    /// `usage_log` is append-only, so a cursor scan cannot skip or repeat a
    /// row when new requests land mid-export, which an offset scan would.
    ///
    /// `limit` bounds the page; the caller is responsible for capping it.
    /// `account_ref` keeps only rows of groups with that `account_ref`
    /// (platform contract v2 section 8.3); rows with no group never match it.
    ///
    /// # Errors
    ///
    /// [`AuthError::Db`] if the query fails.
    pub async fn usage_export(
        &self,
        since: i64,
        until: i64,
        cursor: Option<i64>,
        limit: i64,
        account_ref: Option<&str>,
        project_ref: Option<&str>,
    ) -> Result<Vec<UsageRow>, AuthError> {
        let mut sql = String::from(
            "SELECT id, key_id, group_id, model, model_used, route, provider, capability, \
             tokens_in, tokens_out, cached_tokens, reasoning_tokens, cache_write_tokens, \
             search_units, media_count, media_bytes, estimated, cost, latency_ms, \
             status, metadata, ts \
             FROM usage_log \
             WHERE ts >= ? AND ts <= ? AND id > ?",
        );
        if account_ref.is_some() {
            sql.push_str(" AND group_id IN (SELECT id FROM budget_groups WHERE account_ref = ?)");
        }
        if project_ref.is_some() {
            sql.push_str(" AND group_id IN (SELECT id FROM budget_groups WHERE project_ref = ?)");
        }
        sql.push_str(" ORDER BY id LIMIT ?");
        // AssertSqlSafe: fixed fragments only; every caller value is a bind.
        let mut query = sqlx::query_as::<_, UsageRow>(sqlx::AssertSqlSafe(sql))
            .bind(since)
            .bind(until)
            // AUTOINCREMENT ids start at 1, so 0 is a safe "from the beginning".
            .bind(cursor.unwrap_or(0));
        if let Some(account) = account_ref {
            query = query.bind(account.to_owned());
        }
        if let Some(project) = project_ref {
            query = query.bind(project.to_owned());
        }
        let rows = query.bind(limit).fetch_all(&self.pool).await?;
        Ok(rows)
    }

    /// Number of usage rows (tests and diagnostics).
    pub async fn count_usage(&self) -> Result<i64, AuthError> {
        let row = sqlx::query("SELECT COUNT(*) AS n FROM usage_log")
            .fetch_one(&self.pool)
            .await?;
        Ok(row.try_get("n")?)
    }

    // ---- Provider keys (encrypted at rest) ----------------------------------

    /// Names of the providers that have a key stored in the DB. Reads names
    /// only - nothing is decrypted - so it is safe to call for display.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn provider_key_names(
        &self,
    ) -> Result<std::collections::BTreeSet<String>, AuthError> {
        let mut names = std::collections::BTreeSet::new();
        for row in sqlx::query("SELECT name FROM provider_keys")
            .fetch_all(&self.pool)
            .await?
        {
            names.insert(row.try_get::<String, _>("name")?);
        }
        Ok(names)
    }

    /// Store (or replace) a provider key, sealed with the master key.
    pub async fn store_provider_key(
        &self,
        name: &str,
        plaintext: &str,
        master: &MasterKey,
    ) -> Result<(), AuthError> {
        let sealed = master.seal(plaintext.as_bytes())?;
        sqlx::query(
            "INSERT INTO provider_keys (name, ciphertext, created_at) VALUES (?, ?, ?) \
             ON CONFLICT (name) DO UPDATE SET ciphertext = excluded.ciphertext",
        )
        .bind(name)
        .bind(sealed)
        .bind(now_unix())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Forget a stored provider key, so a provider later created under the
    /// same name does not silently inherit it. Returns whether a key existed.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn delete_provider_key(&self, name: &str) -> Result<bool, AuthError> {
        let done = sqlx::query("DELETE FROM provider_keys WHERE name = ?")
            .bind(name)
            .execute(&self.pool)
            .await?;
        Ok(done.rows_affected() > 0)
    }

    /// Load and decrypt a provider key. `Ok(None)` when absent; an error when
    /// present but undecryptable (wrong master key / corruption) - that must
    /// fail loudly, not silently behave like a missing key.
    pub async fn load_provider_key(
        &self,
        name: &str,
        master: &MasterKey,
    ) -> Result<Option<String>, AuthError> {
        let row = sqlx::query("SELECT ciphertext FROM provider_keys WHERE name = ?")
            .bind(name)
            .fetch_optional(&self.pool)
            .await?;
        let Some(row) = row else { return Ok(None) };
        let sealed: Vec<u8> = row.try_get("ciphertext")?;
        let plaintext = master.open(&sealed)?;
        String::from_utf8(plaintext)
            .map(Some)
            .map_err(|_| AuthError::Decrypt)
    }

    // ---- Team provider key pools (BYOK) -------------------------------------

    /// Seal and store a team key for `(group_id, provider)`. The key is
    /// trimmed first; `last4` is its last 4 characters. At most
    /// [`MAX_GROUP_PROVIDER_KEYS`] per pool, enforced inside the INSERT so two
    /// concurrent adds cannot both take the last slot.
    ///
    /// # Errors
    ///
    /// [`AuthError::PoolFull`] when the pool is full;
    /// [`AuthError::UnknownGroup`] when the group is unknown or deleted (a
    /// deleted group must not hold sealed keys); a seal or database error.
    pub async fn add_group_provider_key(
        &self,
        group_id: &str,
        provider: &str,
        label: &str,
        plaintext: &str,
        master: &MasterKey,
    ) -> Result<GroupProviderKeyRecord, AuthError> {
        let key = plaintext.trim();
        let last4: String = {
            let mut tail: Vec<char> = key.chars().rev().take(4).collect();
            tail.reverse();
            tail.into_iter().collect()
        };
        let sealed = master.seal(key.as_bytes())?;
        let record = GroupProviderKeyRecord {
            id: format!("gpk_{}", random_id()),
            group_id: group_id.to_owned(),
            provider: provider.to_owned(),
            label: label.to_owned(),
            last4,
            created_at: now_unix(),
        };
        let inserted = sqlx::query(
            "INSERT INTO group_provider_keys \
             (id, group_id, provider, label, last4, ciphertext, created_at) \
             SELECT ?, ?, ?, ?, ?, ?, ? \
             WHERE (SELECT COUNT(*) FROM group_provider_keys \
                    WHERE group_id = ? AND provider = ?) < ? \
               AND EXISTS (SELECT 1 FROM budget_groups WHERE id = ? AND deleted_at IS NULL)",
        )
        .bind(&record.id)
        .bind(&record.group_id)
        .bind(&record.provider)
        .bind(&record.label)
        .bind(&record.last4)
        .bind(sealed)
        .bind(record.created_at)
        .bind(group_id)
        .bind(provider)
        .bind(i64::try_from(MAX_GROUP_PROVIDER_KEYS).unwrap_or(i64::MAX))
        .bind(group_id)
        .execute(&self.pool)
        .await?
        .rows_affected();
        if inserted == 0 {
            if self.get_group(group_id).await?.is_none() {
                return Err(AuthError::UnknownGroup(group_id.to_owned()));
            }
            return Err(AuthError::PoolFull(MAX_GROUP_PROVIDER_KEYS));
        }
        Ok(record)
    }

    /// Delete one team key. Returns whether it existed.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn delete_group_provider_key(
        &self,
        group_id: &str,
        provider: &str,
        key_id: &str,
    ) -> Result<bool, AuthError> {
        let done = sqlx::query(
            "DELETE FROM group_provider_keys WHERE id = ? AND group_id = ? AND provider = ?",
        )
        .bind(key_id)
        .bind(group_id)
        .bind(provider)
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() > 0)
    }

    /// A group's team keys, oldest first. Never decrypts anything.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn list_group_provider_keys(
        &self,
        group_id: &str,
    ) -> Result<Vec<GroupProviderKeyRecord>, AuthError> {
        let rows = sqlx::query_as::<_, GroupProviderKeyRecord>(
            "SELECT id, group_id, provider, label, last4, created_at \
             FROM group_provider_keys WHERE group_id = ? ORDER BY created_at, id",
        )
        .bind(group_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// Every team key of every group with its decrypted secret, for the
    /// runtime pools. The plaintexts zeroize on drop. A key that cannot be
    /// opened (wrong master key / corruption) is returned with an empty
    /// secret and logged by id: its pool still exists, so its group is never
    /// served on the platform's key by accident, and one bad row does not
    /// take every other group's keys down with it.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn load_group_provider_keys(
        &self,
        master: &MasterKey,
    ) -> Result<Vec<(GroupProviderKeyRecord, Zeroizing<String>)>, AuthError> {
        let rows = sqlx::query(
            "SELECT id, group_id, provider, label, last4, created_at, ciphertext \
             FROM group_provider_keys ORDER BY created_at, id",
        )
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let sealed: Vec<u8> = row.try_get("ciphertext")?;
            let id: String = row.try_get("id")?;
            let secret = open_pool_key(master, &sealed, &id);
            out.push((
                GroupProviderKeyRecord {
                    id,
                    group_id: row.try_get("group_id")?,
                    provider: row.try_get("provider")?,
                    label: row.try_get("label")?,
                    last4: row.try_get("last4")?,
                    created_at: row.try_get("created_at")?,
                },
                secret,
            ));
        }
        Ok(out)
    }

    /// Turn "fall back to the platform's keys" on or off for one pool.
    ///
    /// # Errors
    ///
    /// [`AuthError::UnknownGroup`] when the group is unknown or deleted; a
    /// database error.
    pub async fn set_group_provider_fallback(
        &self,
        group_id: &str,
        provider: &str,
        fallback: bool,
    ) -> Result<(), AuthError> {
        // `WHERE` is also what lets SQLite parse `ON CONFLICT` after a
        // `SELECT`.
        let written = sqlx::query(
            "INSERT INTO group_provider_settings (group_id, provider, fallback) \
             SELECT ?, ?, ? \
             WHERE EXISTS (SELECT 1 FROM budget_groups WHERE id = ? AND deleted_at IS NULL) \
             ON CONFLICT (group_id, provider) DO UPDATE SET fallback = excluded.fallback",
        )
        .bind(group_id)
        .bind(provider)
        .bind(i64::from(fallback))
        .bind(group_id)
        .execute(&self.pool)
        .await?
        .rows_affected();
        if written == 0 {
            return Err(AuthError::UnknownGroup(group_id.to_owned()));
        }
        Ok(())
    }

    /// Every `(group_id, provider, fallback)` setting row.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn group_provider_settings(&self) -> Result<Vec<(String, String, bool)>, AuthError> {
        let mut out = Vec::new();
        for row in sqlx::query(
            "SELECT group_id, provider, fallback FROM group_provider_settings \
             ORDER BY group_id, provider",
        )
        .fetch_all(&self.pool)
        .await?
        {
            out.push((
                row.try_get("group_id")?,
                row.try_get("provider")?,
                row.try_get::<i64, _>("fallback")? != 0,
            ));
        }
        Ok(out)
    }

    /// Forget every group's keys and settings, and the platform keys
    /// (ADR 019), for a provider that was removed from the config, so one
    /// recreated under the same name starts with empty pools.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn delete_group_provider_data_for_provider(
        &self,
        provider: &str,
    ) -> Result<(), AuthError> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("DELETE FROM group_provider_keys WHERE provider = ?")
            .bind(provider)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM group_provider_settings WHERE provider = ?")
            .bind(provider)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM platform_provider_keys WHERE provider = ?")
            .bind(provider)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    // ---- Platform provider key pools (ADR 019) ------------------------------

    /// Seal and store a platform key for `provider`, enabled. The key is
    /// trimmed first; `last4` is its last 4 characters. At most
    /// [`MAX_PLATFORM_PROVIDER_KEYS`] per provider, enforced inside the
    /// INSERT so two concurrent adds cannot both take the last slot.
    ///
    /// # Errors
    ///
    /// [`AuthError::PoolFull`] when the pool is full; a seal or database
    /// error.
    pub async fn add_platform_provider_key(
        &self,
        provider: &str,
        label: &str,
        plaintext: &str,
        master: &MasterKey,
    ) -> Result<PlatformProviderKeyRecord, AuthError> {
        let key = plaintext.trim();
        let last4: String = {
            let mut tail: Vec<char> = key.chars().rev().take(4).collect();
            tail.reverse();
            tail.into_iter().collect()
        };
        let sealed = master.seal(key.as_bytes())?;
        let record = PlatformProviderKeyRecord {
            id: format!("ppk_{}", random_id()),
            provider: provider.to_owned(),
            label: label.to_owned(),
            last4,
            enabled: true,
            created_at: now_unix(),
        };
        let inserted = sqlx::query(
            "INSERT INTO platform_provider_keys \
             (id, provider, label, last4, enabled, ciphertext, created_at) \
             SELECT ?, ?, ?, ?, 1, ?, ? \
             WHERE (SELECT COUNT(*) FROM platform_provider_keys WHERE provider = ?) < ?",
        )
        .bind(&record.id)
        .bind(&record.provider)
        .bind(&record.label)
        .bind(&record.last4)
        .bind(sealed)
        .bind(record.created_at)
        .bind(provider)
        .bind(i64::try_from(MAX_PLATFORM_PROVIDER_KEYS).unwrap_or(i64::MAX))
        .execute(&self.pool)
        .await?
        .rows_affected();
        if inserted == 0 {
            return Err(AuthError::PoolFull(MAX_PLATFORM_PROVIDER_KEYS));
        }
        Ok(record)
    }

    /// Turn one platform key on or off. Returns the updated record, or
    /// `None` when `(provider, key_id)` names no key.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn set_platform_provider_key_enabled(
        &self,
        provider: &str,
        key_id: &str,
        enabled: bool,
    ) -> Result<Option<PlatformProviderKeyRecord>, AuthError> {
        let row = sqlx::query_as::<_, PlatformProviderKeyRecord>(
            "UPDATE platform_provider_keys SET enabled = ? WHERE id = ? AND provider = ? \
             RETURNING id, provider, label, last4, enabled, created_at",
        )
        .bind(i64::from(enabled))
        .bind(key_id)
        .bind(provider)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row)
    }

    /// Delete one platform key. Returns whether it existed.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn delete_platform_provider_key(
        &self,
        provider: &str,
        key_id: &str,
    ) -> Result<bool, AuthError> {
        let done = sqlx::query("DELETE FROM platform_provider_keys WHERE id = ? AND provider = ?")
            .bind(key_id)
            .bind(provider)
            .execute(&self.pool)
            .await?;
        Ok(done.rows_affected() > 0)
    }

    /// Every platform key, oldest first. Never decrypts anything.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn list_platform_provider_keys(
        &self,
    ) -> Result<Vec<PlatformProviderKeyRecord>, AuthError> {
        let rows = sqlx::query_as::<_, PlatformProviderKeyRecord>(
            "SELECT id, provider, label, last4, enabled, created_at \
             FROM platform_provider_keys ORDER BY created_at, id",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// Every platform key (enabled or not) with its decrypted secret, for
    /// the runtime pools. The plaintexts zeroize on drop. A key that cannot
    /// be opened (wrong master key / corruption) is returned with an empty
    /// secret and logged by id, as in
    /// [`load_group_provider_keys`](Self::load_group_provider_keys).
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn load_platform_provider_keys(
        &self,
        master: &MasterKey,
    ) -> Result<Vec<(PlatformProviderKeyRecord, Zeroizing<String>)>, AuthError> {
        let rows = sqlx::query(
            "SELECT id, provider, label, last4, enabled, created_at, ciphertext \
             FROM platform_provider_keys ORDER BY created_at, id",
        )
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let sealed: Vec<u8> = row.try_get("ciphertext")?;
            let id: String = row.try_get("id")?;
            let secret = open_pool_key(master, &sealed, &id);
            out.push((
                PlatformProviderKeyRecord {
                    id,
                    provider: row.try_get("provider")?,
                    label: row.try_get("label")?,
                    last4: row.try_get("last4")?,
                    enabled: row.try_get("enabled")?,
                    created_at: row.try_get("created_at")?,
                },
                secret,
            ));
        }
        Ok(out)
    }

    // ---- Webhook configuration (ADR 011 amendment) --------------------------

    /// Load the stored webhook configuration, if an operator has ever written
    /// one. `Ok(None)` means no row: the caller falls back to the
    /// `[webhooks]` config-file block.
    ///
    /// A row with `enabled = 0` is returned as
    /// [`StoredWebhookConfig::disabled`], which means **off regardless of the
    /// file** - so a `DELETE /admin/webhooks` is not undone by the next
    /// config reload.
    pub async fn load_webhook_config(&self) -> Result<Option<StoredWebhookConfig>, AuthError> {
        let row = sqlx::query(
            "SELECT enabled, url, signing_key_env, events, thresholds, channel_capacity, \
             timeout_ms, max_attempts, retry_base_ms, updated_at FROM webhook_config WHERE id = 1",
        )
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else { return Ok(None) };

        let enabled: i64 = row.try_get("enabled")?;
        let updated_at: i64 = row.try_get("updated_at")?;
        // The settings columns are read even for a disabled row: `GET
        // /admin/webhooks` shows an operator what a re-enable would restore.
        let events_json: String = row.try_get("events")?;
        let thresholds_json: String = row.try_get("thresholds")?;
        let capacity: i64 = row.try_get("channel_capacity")?;
        let settings = WebhookSettings {
            url: row.try_get("url")?,
            signing_key_env: row.try_get("signing_key_env")?,
            // A row this process wrote is always well-formed JSON; a row
            // hand-edited into nonsense falls back to the defaults rather
            // than refusing to boot over a convenience field.
            events: serde_json::from_str(&events_json).unwrap_or_else(|error| {
                tracing::warn!(%error, "stored webhook events unreadable; using the defaults");
                WebhookSettings::default().events
            }),
            thresholds: serde_json::from_str(&thresholds_json).unwrap_or_else(|error| {
                tracing::warn!(%error, "stored webhook thresholds unreadable; using the defaults");
                WebhookSettings::default().thresholds
            }),
            channel_capacity: usize::try_from(capacity).unwrap_or(1),
            timeout_ms: u64::try_from(row.try_get::<i64, _>("timeout_ms")?).unwrap_or(1),
            max_attempts: u32::try_from(row.try_get::<i64, _>("max_attempts")?).unwrap_or(1),
            retry_base_ms: u64::try_from(row.try_get::<i64, _>("retry_base_ms")?).unwrap_or(1),
        };
        Ok(Some(StoredWebhookConfig {
            enabled: enabled != 0,
            settings,
            updated_at,
        }))
    }

    /// Write (or replace) the webhook configuration and mark it enabled.
    /// Single-row by construction: the table's `CHECK (id = 1)` makes the
    /// upsert the only possible shape.
    pub async fn save_webhook_config(
        &self,
        settings: &WebhookSettings,
    ) -> Result<StoredWebhookConfig, AuthError> {
        let updated_at = now_unix();
        // `events` and `thresholds` are simple arrays of plain values, so
        // serialization cannot fail; fall back to `[]` rather than propagate a
        // surprise error type through the admin route.
        let events = serde_json::to_string(&settings.events).unwrap_or_else(|_| "[]".to_owned());
        let thresholds =
            serde_json::to_string(&settings.thresholds).unwrap_or_else(|_| "[]".to_owned());
        sqlx::query(
            "INSERT INTO webhook_config (id, enabled, url, signing_key_env, events, thresholds, \
             channel_capacity, timeout_ms, max_attempts, retry_base_ms, updated_at) \
             VALUES (1, 1, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT (id) DO UPDATE SET enabled = 1, url = excluded.url, \
             signing_key_env = excluded.signing_key_env, events = excluded.events, \
             thresholds = excluded.thresholds, channel_capacity = excluded.channel_capacity, \
             timeout_ms = excluded.timeout_ms, max_attempts = excluded.max_attempts, \
             retry_base_ms = excluded.retry_base_ms, updated_at = excluded.updated_at",
        )
        .bind(&settings.url)
        .bind(settings.signing_key_env.as_deref())
        .bind(&events)
        .bind(&thresholds)
        .bind(i64::try_from(settings.channel_capacity).unwrap_or(i64::MAX))
        .bind(i64::try_from(settings.timeout_ms).unwrap_or(i64::MAX))
        .bind(i64::from(settings.max_attempts))
        .bind(i64::try_from(settings.retry_base_ms).unwrap_or(i64::MAX))
        .bind(updated_at)
        .execute(&self.pool)
        .await?;
        Ok(StoredWebhookConfig {
            enabled: true,
            settings: settings.clone(),
            updated_at,
        })
    }

    /// Mark the stored configuration disabled, keeping its settings so a
    /// later re-enable does not have to resend them.
    ///
    /// Returns `false` when there was no row to disable - the caller reports
    /// that as "nothing was enabled" rather than inventing a disabled row,
    /// which would shadow a perfectly good `[webhooks]` file block for good.
    pub async fn disable_webhook_config(&self) -> Result<bool, AuthError> {
        let result = sqlx::query(
            "UPDATE webhook_config SET enabled = 0, updated_at = ? WHERE id = 1 AND enabled = 1",
        )
        .bind(now_unix())
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Persist a webhook configuration as disabled, so a `DELETE` can shadow
    /// a `[webhooks]` config-file block that would otherwise be re-applied by
    /// the next reload.
    pub async fn save_webhook_config_disabled(
        &self,
        settings: &WebhookSettings,
    ) -> Result<(), AuthError> {
        self.save_webhook_config(settings).await?;
        self.disable_webhook_config().await?;
        Ok(())
    }

    /// Store (or replace) the HMAC signing secret, sealed with the master key
    /// - byte for byte the provider-key mechanism.
    pub async fn store_webhook_secret(
        &self,
        secret: &str,
        master: &MasterKey,
    ) -> Result<(), AuthError> {
        let sealed = master.seal(secret.as_bytes())?;
        sqlx::query(
            "INSERT INTO webhook_secret (id, ciphertext, created_at) VALUES (1, ?, ?) \
             ON CONFLICT (id) DO UPDATE SET ciphertext = excluded.ciphertext",
        )
        .bind(sealed)
        .bind(now_unix())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Load and decrypt the stored signing secret. `Ok(None)` when absent; an
    /// error when present but undecryptable (wrong master key / corruption) -
    /// that must fail loudly, not silently deliver unsigned.
    pub async fn load_webhook_secret(
        &self,
        master: &MasterKey,
    ) -> Result<Option<String>, AuthError> {
        let row = sqlx::query("SELECT ciphertext FROM webhook_secret WHERE id = 1")
            .fetch_optional(&self.pool)
            .await?;
        let Some(row) = row else { return Ok(None) };
        let sealed: Vec<u8> = row.try_get("ciphertext")?;
        let plaintext = master.open(&sealed)?;
        String::from_utf8(plaintext)
            .map(Some)
            .map_err(|_| AuthError::Decrypt)
    }

    /// Remove the stored signing secret. `false` when there was none.
    pub async fn delete_webhook_secret(&self) -> Result<bool, AuthError> {
        let result = sqlx::query("DELETE FROM webhook_secret WHERE id = 1")
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    // ---- Config versions (ADR 012) -------------------------------------------

    /// The current config: `(toml, hash)` of the newest row, or `None` when
    /// the table is empty (no config was ever written through the DB
    /// source).
    pub async fn current_config(&self) -> Result<Option<(String, String)>, AuthError> {
        let row = sqlx::query("SELECT toml, hash FROM config_versions ORDER BY id DESC LIMIT 1")
            .fetch_optional(&self.pool)
            .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let toml: String = row.try_get("toml")?;
        let hash: String = row.try_get("hash")?;
        Ok(Some((toml, hash)))
    }

    /// Compare-and-swap insert of a new config version (ADR 012): the write
    /// only applies when `expected_hash` matches the hash of the current
    /// newest row (or `empty_hash` while the table is still empty), so two
    /// concurrent writers never silently clobber one another. On success,
    /// only the newest 50 versions are retained. The whole check, insert and
    /// prune happen in one transaction.
    pub async fn insert_config_version(
        &self,
        toml: &str,
        hash: &str,
        expected_hash: &str,
        empty_hash: &str,
    ) -> Result<ConfigCasOutcome, AuthError> {
        // IMMEDIATE, not the default DEFERRED: a deferred transaction reads
        // first and must then upgrade to a write lock for the INSERT, and
        // SQLite refuses a read-to-write upgrade that contends with another
        // writer with an immediate SQLITE_BUSY ("database is locked"),
        // without ever consulting busy_timeout. The usage-log writer and
        // budget flusher write to this same file continuously, so a deferred
        // CAS would fail intermittently in production. Taking the write lock
        // up front makes the CAS wait on busy_timeout instead.
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let current: Option<String> =
            sqlx::query_scalar("SELECT hash FROM config_versions ORDER BY id DESC LIMIT 1")
                .fetch_optional(&mut *tx)
                .await?;
        let current_hash = current.unwrap_or_else(|| empty_hash.to_owned());
        if current_hash != expected_hash {
            // Nothing was written yet; dropping `tx` rolls back (a no-op here).
            return Ok(ConfigCasOutcome::Stale { current_hash });
        }
        sqlx::query(
            "INSERT INTO config_versions (toml, hash, applied_at, actor) VALUES (?, ?, ?, NULL)",
        )
        .bind(toml)
        .bind(hash)
        .bind(rfc3339_now())
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "DELETE FROM config_versions WHERE id NOT IN \
             (SELECT id FROM config_versions ORDER BY id DESC LIMIT 50)",
        )
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(ConfigCasOutcome::Applied)
    }

    // ---- Account virtual models (ADR 022) ------------------------------------

    /// One account's stored document (`project_ref` empty), or one of its
    /// projects' (ADR 029); `None` when it never wrote one.
    ///
    /// # Errors
    /// A database error.
    pub async fn load_account_virtual_models(
        &self,
        account_ref: &str,
        project_ref: &str,
    ) -> Result<Option<AccountModelsRow>, AuthError> {
        let row = sqlx::query(
            "SELECT account_ref, project_ref, document, hash, generation \
             FROM account_virtual_models WHERE account_ref = ? AND project_ref = ?",
        )
        .bind(account_ref)
        .bind(project_ref)
        .fetch_optional(&self.pool)
        .await?;
        row.map(|r| account_models_row(&r)).transpose()
    }

    /// Every row written after `generation` (all rows for 0), oldest write
    /// first. Read by the reload task and the background refresher, never on
    /// the request path.
    ///
    /// # Errors
    /// A database error.
    pub async fn account_virtual_models_since(
        &self,
        generation: i64,
    ) -> Result<Vec<AccountModelsRow>, AuthError> {
        let rows = sqlx::query(
            "SELECT account_ref, project_ref, document, hash, generation \
             FROM account_virtual_models WHERE generation > ? ORDER BY generation",
        )
        .bind(generation)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(account_models_row).collect()
    }

    /// The highest generation written (0 when the table is empty): one
    /// indexed read, polled by the background refresher.
    ///
    /// # Errors
    /// A database error.
    pub async fn account_virtual_models_generation(&self) -> Result<i64, AuthError> {
        let max: Option<i64> =
            sqlx::query_scalar("SELECT MAX(generation) FROM account_virtual_models")
                .fetch_one(&self.pool)
                .await?;
        Ok(max.unwrap_or(0))
    }

    /// Compare-and-swap write of one account's document: applies only when
    /// the stored hash, or `empty_hash` when the account has no row yet,
    /// equals `expected_hash`. The new row takes the table's highest
    /// generation plus one. One `BEGIN IMMEDIATE` transaction, for the reason
    /// [`insert_config_version`](Self::insert_config_version) gives. A
    /// project's document (`project_ref` not empty) is written only while the
    /// project has a live group, checked in the same transaction: deleting
    /// the group empties the document, and a write that was waiting must not
    /// bring it back.
    ///
    /// # Errors
    /// [`AuthError::UnknownGroup`] when the project has no live group; a
    /// database error.
    pub async fn save_account_virtual_models(
        &self,
        account_ref: &str,
        project_ref: &str,
        document: &str,
        hash: &str,
        expected_hash: &str,
        empty_hash: &str,
    ) -> Result<AccountModelsCas, AuthError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        if !project_ref.is_empty() {
            let live = sqlx::query(
                "SELECT 1 FROM budget_groups g JOIN budget_groups p ON p.id = g.parent_id \
                 WHERE g.account_ref = ? AND g.project_ref = ? AND g.deleted_at IS NULL \
                   AND p.parent_id IS NULL",
            )
            .bind(account_ref)
            .bind(project_ref)
            .fetch_optional(&mut *tx)
            .await?
            .is_some();
            if !live {
                return Err(AuthError::UnknownGroup(project_ref.to_owned()));
            }
        }
        let current: Option<String> = sqlx::query_scalar(
            "SELECT hash FROM account_virtual_models WHERE account_ref = ? AND project_ref = ?",
        )
        .bind(account_ref)
        .bind(project_ref)
        .fetch_optional(&mut *tx)
        .await?;
        let current_hash = current.unwrap_or_else(|| empty_hash.to_owned());
        if current_hash != expected_hash {
            return Ok(AccountModelsCas::Stale { current_hash });
        }
        let generation: i64 = sqlx::query_scalar(
            "SELECT COALESCE(MAX(generation), 0) + 1 FROM account_virtual_models",
        )
        .fetch_one(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO account_virtual_models \
               (account_ref, project_ref, document, hash, generation, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?) \
             ON CONFLICT (account_ref, project_ref) DO UPDATE SET document = excluded.document, \
             hash = excluded.hash, generation = excluded.generation, \
             updated_at = excluded.updated_at",
        )
        .bind(account_ref)
        .bind(project_ref)
        .bind(document)
        .bind(hash)
        .bind(generation)
        .bind(now_unix())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(AccountModelsCas::Applied { generation })
    }

    // ---- Diagnostics --------------------------------------------------------

    /// Render every stored row as text - a **test/diagnostic** helper backing
    /// the "no plaintext secret at rest" assertions. Never call this from a
    /// request path.
    pub async fn debug_dump(&self) -> Result<String, AuthError> {
        let mut dump = String::new();
        for table in ["virtual_keys", "budget_groups", "usage_log"] {
            // `quote()` renders any SQLite value as a literal; the column list
            // is fixed per table so this stays injection-free.
            let sql = match table {
                "virtual_keys" => {
                    "SELECT quote(id)||'|'||quote(key_hash)||'|'||quote(name)||'|'||quote(group_id)||'|'||quote(budget_max)||'|'||quote(budget_spent)||'|'||quote(rpm_limit)||'|'||quote(tpm_limit)||'|'||quote(expires_at)||'|'||quote(disabled)||'|'||quote(created_at)||'|'||quote(deleted_at) AS r FROM virtual_keys"
                }
                "budget_groups" => {
                    "SELECT quote(id)||'|'||quote(name)||'|'||quote(budget_max)||'|'||quote(budget_spent)||'|'||quote(created_at)||'|'||quote(deleted_at) AS r FROM budget_groups"
                }
                _ => {
                    "SELECT quote(id)||'|'||quote(key_id)||'|'||quote(group_id)||'|'||quote(model)||'|'||quote(model_used)||'|'||quote(capability)||'|'||quote(tokens_in)||'|'||quote(tokens_out)||'|'||quote(search_units)||'|'||quote(cached_tokens)||'|'||quote(reasoning_tokens)||'|'||quote(cache_write_tokens)||'|'||quote(estimated)||'|'||quote(cost)||'|'||quote(latency_ms)||'|'||quote(status)||'|'||coalesce(metadata,'')||'|'||quote(ts) AS r FROM usage_log"
                }
            };
            for row in sqlx::query(sql).fetch_all(&self.pool).await? {
                let r: String = row.try_get("r")?;
                dump.push_str(&r);
                dump.push('\n');
            }
        }
        for row in sqlx::query(
            "SELECT id, group_id, provider, label, last4, ciphertext FROM group_provider_keys",
        )
        .fetch_all(&self.pool)
        .await?
        {
            let blob: Vec<u8> = row.try_get("ciphertext")?;
            for column in ["id", "group_id", "provider", "label", "last4"] {
                dump.push_str(&row.try_get::<String, _>(column)?);
                dump.push('|');
            }
            dump.push_str(&String::from_utf8_lossy(&blob));
            dump.push('\n');
        }
        for row in
            sqlx::query("SELECT id, provider, label, last4, ciphertext FROM platform_provider_keys")
                .fetch_all(&self.pool)
                .await?
        {
            let blob: Vec<u8> = row.try_get("ciphertext")?;
            for column in ["id", "provider", "label", "last4"] {
                dump.push_str(&row.try_get::<String, _>(column)?);
                dump.push('|');
            }
            dump.push_str(&String::from_utf8_lossy(&blob));
            dump.push('\n');
        }
        // Provider-key blobs: decode the raw stored bytes as (lossy) text so a
        // plaintext accidentally stored unencrypted WOULD be caught by greps.
        for row in sqlx::query("SELECT name, ciphertext FROM provider_keys")
            .fetch_all(&self.pool)
            .await?
        {
            let name: String = row.try_get("name")?;
            let blob: Vec<u8> = row.try_get("ciphertext")?;
            dump.push_str(&name);
            dump.push('|');
            dump.push_str(&String::from_utf8_lossy(&blob));
            dump.push('\n');
        }
        Ok(dump)
    }
}

/// Format [`now_unix`] as an RFC 3339 UTC timestamp (`YYYY-MM-DDTHH:MM:SSZ`)
/// for `config_versions.applied_at`.
fn rfc3339_now() -> String {
    format_rfc3339(now_unix())
}

/// Format Unix seconds as an RFC 3339 UTC timestamp (`YYYY-MM-DDTHH:MM:SSZ`).
///
/// Computed from epoch seconds directly (civil-from-days), the same
/// dependency-free approach `providers::bedrock::sigv4::format_amz_time`
/// uses for AWS request signing - auth does not depend on providers, and one
/// timestamp column does not justify pulling in a date/time crate.
#[allow(clippy::cast_sign_loss)] // `now_unix` never returns negative (see its own doc comment).
fn format_rfc3339(secs: i64) -> String {
    let secs = secs.max(0) as u64;
    let days = secs / 86_400;
    let rem = secs % 86_400;
    let (hour, minute, second) = (rem / 3_600, (rem % 3_600) / 60, rem % 60);
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

/// Convert a count of days since the Unix epoch (1970-01-01) into a civil
/// `(year, month, day)` in UTC. Howard Hinnant's public-domain algorithm,
/// duplicated from `providers::bedrock::sigv4::civil_from_days` rather than
/// pulling that crate in as a dependency just for this.
#[allow(
    clippy::cast_possible_wrap,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]
fn civil_from_days(days_since_epoch: u64) -> (i64, u32, u32) {
    // Shift the epoch to 0000-03-01 so leap days fall at the end of each cycle.
    let z = days_since_epoch as i64 + 719_468;
    let era = z / 146_097;
    let doe = z - era * 146_097; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11] (March-based)
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32; // [1, 12]
    let year = if month <= 2 { year + 1 } else { year };
    (year, month, day)
}

#[cfg(test)]
mod rfc3339_tests {
    use super::format_rfc3339;

    #[test]
    fn format_rfc3339_matches_known_epochs() {
        assert_eq!(format_rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_rfc3339(1_000_000_000), "2001-09-09T01:46:40Z");
        // 2020 is a leap year: 2020-02-29 exists.
        assert_eq!(format_rfc3339(1_582_934_400), "2020-02-29T00:00:00Z");
    }
}

#[cfg(test)]
mod input_validation_tests {
    use super::{GroupPatch, KeyPatch, NewGroup, NewKey, MAX_BUDGET_USD, MAX_NAME_CHARS};

    #[test]
    fn key_and_group_inputs_reject_negative_limits_and_blank_names() {
        let key = |f: fn(&mut NewKey)| {
            let mut k = NewKey {
                name: "k".to_owned(),
                ..NewKey::default()
            };
            f(&mut k);
            k.validate()
        };
        assert!(key(|_| {}).is_ok());
        assert!(key(|k| k.name = "é".repeat(MAX_NAME_CHARS)).is_ok());
        assert!(key(|k| k.budget_max = Some(0.0)).is_ok());
        assert!(key(|k| k.budget_max = Some(MAX_BUDGET_USD)).is_ok());
        assert!(key(|k| k.rpm_limit = Some(0)).is_ok());
        for (bad, field) in [
            (key(|k| k.name = " ".to_owned()), "name"),
            (key(|k| k.name = "é".repeat(MAX_NAME_CHARS + 1)), "name"),
            (key(|k| k.budget_max = Some(-0.01)), "budget_max"),
            (key(|k| k.budget_max = Some(f64::NAN)), "budget_max"),
            (key(|k| k.budget_max = Some(f64::INFINITY)), "budget_max"),
            (
                key(|k| k.budget_max = Some(MAX_BUDGET_USD * 2.0)),
                "budget_max",
            ),
            (key(|k| k.rpm_limit = Some(-1)), "rpm_limit"),
            (key(|k| k.tpm_limit = Some(-1)), "tpm_limit"),
            (key(|k| k.expires_at = Some(-1)), "expires_at"),
        ] {
            let message = bad.expect_err(field);
            assert!(message.contains(field), "{message}");
        }

        assert!(
            KeyPatch::default().validate().is_ok(),
            "an empty patch is fine"
        );
        let patch = KeyPatch {
            budget_max: Some(-1.0),
            ..KeyPatch::default()
        };
        assert!(patch.validate().is_err());
        let patch = KeyPatch {
            name: Some(String::new()),
            ..KeyPatch::default()
        };
        assert!(patch.validate().is_err());

        let group = NewGroup {
            name: "g".to_owned(),
            budget_max: Some(-5.0),
            account_ref: None,
            parent_id: None,
            project_ref: None,
        };
        assert!(group.validate().is_err());
        let patch = GroupPatch {
            budget_max: Some(-5.0),
            ..GroupPatch::default()
        };
        assert!(patch.validate().is_err());
        assert!(GroupPatch::default().validate().is_ok());
    }
}

/// Open the sealed secret of pool key `id`. One that cannot be opened (wrong
/// master key / corruption) is logged by id and becomes an empty secret, which
/// no provider is ever built with: the key stays in its pool and serves
/// nothing.
fn open_pool_key(master: &MasterKey, sealed: &[u8], id: &str) -> Zeroizing<String> {
    let opened = master.open(sealed).map(Zeroizing::new);
    if let Ok(Ok(text)) = opened.as_ref().map(|plain| std::str::from_utf8(plain)) {
        return Zeroizing::new(text.to_owned());
    }
    tracing::error!(
        key_id = %id,
        "stored pool key cannot be decrypted; it serves no request until it is deleted \
         and added again"
    );
    Zeroizing::default()
}

/// Read one `account_virtual_models` row.
fn account_models_row(row: &sqlx::sqlite::SqliteRow) -> Result<AccountModelsRow, AuthError> {
    Ok(AccountModelsRow {
        account_ref: row.try_get("account_ref")?,
        project_ref: row.try_get("project_ref")?,
        document: row.try_get("document")?,
        hash: row.try_get("hash")?,
        generation: row.try_get("generation")?,
    })
}
