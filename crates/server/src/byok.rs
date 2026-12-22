//! Team provider key pools (BYOK) on the request path.
//!
//! A budget group (one hosted Lab account) may bring its own API keys for a
//! provider: a *pool* of up to 10 keys, plus a flag allowing the fallback to
//! the platform's own key. [`TeamPools`] holds every pool in memory, rebuilt
//! by the reloader from the encrypted store ([`refresh_pools`]); the request
//! path never touches the database.
//!
//! Per request, [`RequestKeys`] snapshots the pools of the authenticated
//! key's group and decides, for each attempt of the fallback chain, which key
//! the upstream call uses ([`RequestKeys::attempt`]):
//!
//! 1. no pool for the provider: the platform key, unless an earlier link of
//!    the same request found its pool exhausted with the fallback off (then
//!    the attempt is refused, so a chain never reaches the platform's keys);
//! 2. a pool: its keys round-robin. A key the provider rate-limits, rejects
//!    (401) or refuses (402, 403) is passed over for the next one, and
//!    benched as narrowly as the cause (below); any other result is the
//!    attempt's result;
//! 3. no usable key left: the platform key when the group turned the
//!    fallback on, else `LM-3021` ([`ProviderError::TeamKeysExhausted`]).
//!
//! "The platform key" is the provider's platform pool (ADR 019) when it has
//! one, that is at least one platform key, enabled or not; the configured key
//! (`api_key_env` / `provider_keys`) is then ignored. Only a provider with no
//! platform key at all uses its configured key.
//!
//! A bench is as narrow as its cause (ADR 019 amendment):
//!
//! - a 429 benches the key **for the model asked for**, for the wait the
//!   provider asked, at most [`MAX_RATE_LIMIT_BENCH`], or
//!   [`RATE_LIMIT_BENCH`] when it named none;
//! - a 402 or 403 benches the key for the model for [`FAILING_BENCH`], and
//!   only once another key served the same request: a refusal every key gives
//!   is about the request, not about a key;
//! - a 401 benches the key for every model for [`FAILING_BENCH`].
//!
//! In Lab mode a team key that starts failing, and one that works again
//! after failing, is reported once per change as
//! `provider_key.status_changed` (ADR 015 amendment 2026-11-20): queued in
//! memory and written to the outbox by the next budget flush.
//!
//! Pools are keyed by the group of the authenticated virtual key, never by
//! anything the client sends: a key with no group never uses a team key, and
//! one group's keys never serve another group. Secrets are held in
//! [`Zeroizing`] strings, never logged and never in `Debug` output.

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use arc_swap::ArcSwap;
use lumen_auth::crypto::MasterKey;
use lumen_auth::lab_alerts::{
    LabAlert, ProviderKeyStatus, ProviderKeyStatusData, REASON_PROVIDER_AUTH, REASON_PROVIDER_QUOTA,
};
use lumen_auth::state::KeyEntry;
use lumen_auth::store::{GroupProviderKeyRecord, KeyStore, PlatformProviderKeyRecord};
use lumen_auth::AuthError;
use lumen_core::ProviderError;
use lumen_providers::{ProviderKind, ProviderSet, Registry};
use lumen_router::executor::Link;
use zeroize::Zeroizing;

use crate::attempts::Called;
use crate::auth::AuthedKey;

/// Bench for a rate-limited key whose provider named no wait.
const RATE_LIMIT_BENCH: Duration = Duration::from_secs(30);
/// Longest bench for a rate-limited key: the wait is the upstream's word, and
/// trying the key again costs one call.
const MAX_RATE_LIMIT_BENCH: Duration = Duration::from_secs(60);
/// Bench for a key the provider rejected (401), or refused for one model while
/// another key was served (402, 403).
const FAILING_BENCH: Duration = Duration::from_secs(600);

/// Which key served an attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Served {
    /// The platform's own provider key: tokens are billed.
    Platform,
    /// One of the group's team keys: tokens are not billed.
    Team {
        /// The team key's id (`gpk_...`), never its secret.
        key_id: String,
    },
}

/// The last observed health of a pool key, as the admin API shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Health {
    /// Never used since the gateway started.
    Unused,
    /// Its last call succeeded.
    Ok,
    /// The provider rate-limited its last call.
    RateLimited,
    /// The provider rejected it.
    Failing {
        /// What the provider answered, without any secret.
        reason: String,
        /// The model it was refused for; `None` when the key itself was
        /// rejected (401).
        model: Option<String>,
        /// Until when a success on another model leaves this status shown.
        until_ms: i64,
    },
}

/// Why a key is benched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cause {
    /// The provider answered 429.
    RateLimited,
    /// The provider refused the key with this status.
    Refused(u16),
}

/// A key set aside until `until_ms`.
#[derive(Debug, Clone, Copy)]
struct Bench {
    until_ms: i64,
    cause: Cause,
}

impl Bench {
    fn new(length: Duration, cause: Cause) -> Self {
        Self {
            until_ms: now_ms().saturating_add(duration_ms(length)),
            cause,
        }
    }
}

/// What is known of a key: its last health, and what it is benched for.
#[derive(Debug)]
struct KeyState {
    health: Health,
    /// Benched for every model.
    key: Option<Bench>,
    /// Benched for one model (gateway id). Expired entries go on the next
    /// insert, so the map holds at most the models refused lately.
    models: HashMap<String, Bench>,
}

impl KeyState {
    /// The live bench that keeps the key from serving `model`, if any.
    fn bench(&self, now_ms: i64, model: &str) -> Option<Bench> {
        [self.key, self.models.get(model).copied()]
            .into_iter()
            .flatten()
            .filter(|bench| now_ms < bench.until_ms)
            .max_by_key(|bench| bench.until_ms)
    }

    /// Bench the key for `model`, unless it already is for longer.
    fn bench_model(&mut self, model: &str, bench: Bench) {
        let now = now_ms();
        self.models.retain(|_, b| now < b.until_ms);
        self.models
            .entry(model.to_owned())
            .and_modify(|b| {
                if b.until_ms < bench.until_ms {
                    *b = bench;
                }
            })
            .or_insert(bench);
    }
}

/// One team key of a pool.
pub struct PoolKey {
    id: String,
    /// The key's label, for a Lab alert; refreshed by every reload.
    label: ArcSwap<String>,
    secret: Zeroizing<String>,
    state: Mutex<KeyState>,
    /// A `failing` status was reported to the Lab and no `ok` since: the
    /// edge that makes `provider_key.status_changed` fire on changes only.
    reported_failing: AtomicBool,
    /// The provider instances built with this key, and the registry
    /// generation they were built under.
    cached: Mutex<Option<(u64, Arc<ProviderSet>)>>,
}

// Hand-written so the secret can never be printed.
impl std::fmt::Debug for PoolKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PoolKey")
            .field("id", &self.id)
            .field("secret", &"<redacted>")
            .field("state", &*lock(&self.state))
            .finish_non_exhaustive()
    }
}

impl PoolKey {
    fn new(id: String, label: String, secret: Zeroizing<String>) -> Self {
        Self {
            id,
            label: ArcSwap::from_pointee(label),
            secret,
            state: Mutex::new(KeyState {
                health: Health::Unused,
                key: None,
                models: HashMap::new(),
            }),
            reported_failing: AtomicBool::new(false),
            cached: Mutex::new(None),
        }
    }

    /// Whether the stored key could not be decrypted (its secret is then
    /// empty): it keeps its place in the pool, and never serves.
    fn sealed(&self) -> bool {
        self.secret.trim().is_empty()
    }

    /// Whether this key can serve `model` right now.
    fn can_serve(&self, now_ms: i64, model: &str) -> bool {
        !self.sealed() && self.bench(now_ms, model).is_none()
    }

    /// Report a team key the provider refuses, once until it works again.
    /// Nothing outside Lab mode or for a key that is not a Lab team's.
    fn report_failing(
        &self,
        team: Option<&KeyEntry>,
        provider: &str,
        status: u16,
        reason: &'static str,
        message: &str,
    ) {
        let Some(team) = team else {
            return;
        };
        if self.reported_failing.swap(true, Ordering::SeqCst) {
            return;
        }
        self.report(
            team,
            ProviderKeyStatusData {
                provider: provider.to_owned(),
                key_id: self.id.clone(),
                key_name: self.label.load().as_str().to_owned(),
                status: ProviderKeyStatus::Failing,
                status_code: Some(status),
                reason: Some(reason),
                message: Some(message.to_owned()),
            },
        );
    }

    /// Report a team key that works again after a reported failure. One
    /// relaxed load per success otherwise.
    fn report_ok(&self, team: Option<&KeyEntry>, provider: &str) {
        let Some(team) = team else {
            return;
        };
        if !self.reported_failing.load(Ordering::Relaxed)
            || !self.reported_failing.swap(false, Ordering::SeqCst)
        {
            return;
        }
        self.report(
            team,
            ProviderKeyStatusData {
                provider: provider.to_owned(),
                key_id: self.id.clone(),
                key_name: self.label.load().as_str().to_owned(),
                status: ProviderKeyStatus::Ok,
                status_code: None,
                reason: None,
                message: None,
            },
        );
    }

    fn report(&self, team: &KeyEntry, data: ProviderKeyStatusData) {
        let Some((alerts, account)) = team.lab_alerts() else {
            return;
        };
        tracing::info!(
            provider = %data.provider,
            key_id = %self.id,
            status = ?data.status,
            "team provider key status reported to the Lab"
        );
        alerts.push(LabAlert::provider_key(account, data, now_ms()));
    }

    /// The live bench that keeps this key from serving `model`, if any.
    fn bench(&self, now_ms: i64, model: &str) -> Option<Bench> {
        lock(&self.state).bench(now_ms, model)
    }

    /// Record a success on `model`. Returns whether the key now counts as
    /// healthy: a call that was in flight when the key was benched, or a
    /// success on another model than the one refused lately, says nothing
    /// about that failure.
    fn succeeded(&self, model: &str) -> bool {
        let now = now_ms();
        let mut state = lock(&self.state);
        let still_failing = match &state.health {
            Health::Failing {
                model: refused,
                until_ms,
                ..
            } => {
                let same = refused.as_deref().is_none_or(|refused| refused == model);
                (!same && now < *until_ms)
                    || (same
                        && state
                            .bench(now, model)
                            .is_some_and(|b| matches!(b.cause, Cause::Refused(_))))
            }
            _ => false,
        };
        if !still_failing {
            state.health = Health::Ok;
        }
        !still_failing
    }

    /// Record a 429 on `model`, benching the key for it for `length`.
    fn rate_limited(&self, model: &str, length: Option<Duration>) {
        let mut state = lock(&self.state);
        if !matches!(state.health, Health::Failing { until_ms, .. } if now_ms() < until_ms) {
            state.health = Health::RateLimited;
        }
        if let Some(length) = length {
            state.bench_model(model, Bench::new(length, Cause::RateLimited));
        }
    }

    /// Record a refusal (401, 402 or 403) on `model`. A 401 benches the key
    /// itself; the caller benches the others once it knows the key is the
    /// cause ([`refused_for`](Self::refused_for)).
    fn refused(&self, model: &str, status: u16, reason: String) {
        let bench = Bench::new(FAILING_BENCH, Cause::Refused(status));
        let whole_key = status == 401;
        let mut state = lock(&self.state);
        state.health = Health::Failing {
            reason,
            model: (!whole_key).then(|| model.to_owned()),
            until_ms: bench.until_ms,
        };
        if whole_key {
            state.key = Some(bench);
        }
    }

    /// Bench this key for `model`: it was refused a request that another key
    /// was served.
    fn refused_for(&self, model: &str, status: u16) {
        lock(&self.state).bench_model(model, Bench::new(FAILING_BENCH, Cause::Refused(status)));
    }

    /// This key's provider instances for the live registry, rebuilt when the
    /// registry was reloaded since they were cached.
    fn providers(&self, registry: &Registry, provider: &str) -> Option<Arc<ProviderSet>> {
        let generation = registry.generation();
        let mut cached = lock(&self.cached);
        if let Some((built_at, set)) = cached.as_ref() {
            if *built_at == generation {
                return Some(Arc::clone(set));
            }
        }
        let set = registry.rekeyed(provider, &self.secret)?;
        *cached = Some((generation, Arc::clone(&set)));
        Some(set)
    }
}

/// One group's keys for one provider.
#[derive(Debug)]
pub struct Pool {
    keys: Vec<Arc<PoolKey>>,
    fallback: bool,
    cursor: AtomicUsize,
}

impl Pool {
    /// Whether a key of the pool can serve `model` right now.
    fn usable(&self, model: &str) -> bool {
        let now = now_ms();
        self.keys.iter().any(|k| k.can_serve(now, model))
    }

    /// How long until a key rate-limited for `model` may serve it again: the
    /// soonest of them, `None` when no key is benched for that cause.
    fn rate_limit_wait(&self, model: &str) -> Option<Duration> {
        let now = now_ms();
        self.keys
            .iter()
            .filter_map(|k| k.bench(now, model))
            .filter(|b| b.cause == Cause::RateLimited)
            .map(|b| b.until_ms.saturating_sub(now))
            .min()
            .map(|ms| Duration::from_millis(u64::try_from(ms).unwrap_or(0)))
    }

    /// The error of a platform pool none of whose keys can serve `model`,
    /// named after its cause: a rate limit while at least one key only waits
    /// for one, else the refusal the provider gave (never a rate limit).
    fn exhausted(&self, provider: &str, model: &str, last: Option<ProviderError>) -> ProviderError {
        let wait = self.rate_limit_wait(model);
        match (last, wait) {
            // The provider's own 429, with the wait after which a key is free
            // (it may be another key than the last one tried).
            (
                Some(ProviderError::RateLimited {
                    provider,
                    retry_after: Some(_),
                }),
                Some(wait),
            ) => ProviderError::RateLimited {
                provider,
                retry_after: Some(wait),
            },
            (Some(error @ ProviderError::RateLimited { .. }), _) | (Some(error), None) => error,
            (_, Some(wait)) => ProviderError::PlatformKeysRateLimited {
                provider: provider.to_owned(),
                retry_after: Some(wait),
            },
            (None, None) => {
                let now = now_ms();
                let status = self
                    .keys
                    .iter()
                    .find_map(|k| match k.bench(now, model)?.cause {
                        Cause::Refused(status) => Some(status),
                        Cause::RateLimited => None,
                    });
                match status {
                    Some(status) => ProviderError::Upstream {
                        provider: provider.to_owned(),
                        status,
                        retryable: false,
                        retry_after: None,
                    },
                    // The last bench ended since the pass over the keys.
                    None => ProviderError::PlatformKeysRateLimited {
                        provider: provider.to_owned(),
                        retry_after: None,
                    },
                }
            }
        }
    }
}

/// group id -> provider name -> pool.
type GroupPools = HashMap<String, Arc<HashMap<String, Arc<Pool>>>>;

/// provider name -> pool.
type ProviderPools = HashMap<String, Arc<Pool>>;

/// Every group's team key pools, and the platform's own key pools (ADR 019),
/// each swapped whole on reload.
#[derive(Default)]
pub struct TeamPools {
    pools: ArcSwap<GroupPools>,
    /// The platform's keys per provider: a pool for every provider with at
    /// least one platform key row, enabled or not, holding its enabled keys
    /// only (so possibly none). `fallback` unused. A provider with a pool
    /// here never uses its configured key.
    platform: ArcSwap<ProviderPools>,
}

impl std::fmt::Debug for TeamPools {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TeamPools")
            .field("groups", &self.pools.load().len())
            .field("platform_providers", &self.platform.load().len())
            .finish()
    }
}

impl TeamPools {
    /// Replace every pool with `keys` (decrypted store rows) and `settings`
    /// (`(group_id, provider, fallback)` rows). A key already present keeps
    /// its health and cached instances, and a pool keeps its cursor; a key
    /// absent from `keys` is gone for every new request (one in flight
    /// finishes on its own snapshot). A setting without keys makes no pool.
    pub fn replace(
        &self,
        keys: Vec<(GroupProviderKeyRecord, Zeroizing<String>)>,
        settings: &[(String, String, bool)],
    ) {
        let old = self.pools.load_full();
        let mut grouped: HashMap<String, HashMap<String, Vec<Arc<PoolKey>>>> = HashMap::new();
        for (record, secret) in keys {
            let previous = old
                .get(&record.group_id)
                .and_then(|providers| providers.get(&record.provider))
                .and_then(|pool| pool.keys.iter().find(|k| k.id == record.id && !k.sealed()))
                .cloned();
            if let Some(previous) = &previous {
                previous.label.store(Arc::new(record.label.clone()));
            }
            let key =
                previous.unwrap_or_else(|| Arc::new(PoolKey::new(record.id, record.label, secret)));
            grouped
                .entry(record.group_id)
                .or_default()
                .entry(record.provider)
                .or_default()
                .push(key);
        }
        let mut next = GroupPools::new();
        for (group, providers) in grouped {
            let mut built = HashMap::new();
            for (provider, keys) in providers {
                let fallback = settings
                    .iter()
                    .any(|(g, p, on)| *on && *g == group && *p == provider);
                let cursor = old
                    .get(&group)
                    .and_then(|providers| providers.get(&provider))
                    .map_or(0, |pool| pool.cursor.load(Ordering::Relaxed));
                built.insert(
                    provider,
                    Arc::new(Pool {
                        keys,
                        fallback,
                        cursor: AtomicUsize::new(cursor),
                    }),
                );
            }
            next.insert(group, Arc::new(built));
        }
        self.pools.store(Arc::new(next));
    }

    /// The live status of one team key: `unused` | `ok` | `rate_limited` |
    /// `failing`, with a secret-free detail when it is not healthy. A key the
    /// pools do not hold (not loaded yet, or its provider no longer takes a
    /// team key) is `unused`.
    #[must_use]
    pub fn status(&self, group_id: &str, key_id: &str) -> (&'static str, Option<String>) {
        let pools = self.pools.load();
        let key = pools.get(group_id).and_then(|providers| {
            providers
                .values()
                .find_map(|pool| pool.keys.iter().find(|k| k.id == key_id))
        });
        key.map_or(("unused", None), |key| health_status(key))
    }

    /// Drop one key from the live pools now, without waiting for the
    /// reloader (which stays the reconciler): a deleted key serves no new
    /// request once the delete has answered. A request already holding a
    /// snapshot finishes on it. A pool left without keys goes away.
    pub fn remove(&self, group_id: &str, provider: &str, key_id: &str) {
        self.pools.rcu(|current| {
            let mut next = GroupPools::clone(current);
            let Some(providers) = current.get(group_id) else {
                return next;
            };
            let mut providers = HashMap::clone(providers);
            if let Some(pool) = providers.get(provider) {
                let keys: Vec<_> = pool
                    .keys
                    .iter()
                    .filter(|k| k.id != key_id)
                    .cloned()
                    .collect();
                if keys.is_empty() {
                    providers.remove(provider);
                } else {
                    let cursor = pool.cursor.load(Ordering::Relaxed) % keys.len();
                    providers.insert(
                        provider.to_owned(),
                        Arc::new(Pool {
                            keys,
                            fallback: pool.fallback,
                            cursor: AtomicUsize::new(cursor),
                        }),
                    );
                }
            }
            if providers.is_empty() {
                next.remove(group_id);
            } else {
                next.insert(group_id.to_owned(), Arc::new(providers));
            }
            next
        });
    }

    fn group(&self, group_id: &str) -> Option<Arc<HashMap<String, Arc<Pool>>>> {
        self.pools.load().get(group_id).cloned()
    }

    /// Replace every platform pool with `keys` (decrypted store rows): a
    /// provider with any row, enabled or not, has a pool of its enabled keys
    /// (an empty one when every key is disabled). A key already present
    /// keeps its health and cached instances, and a pool keeps its cursor.
    pub fn replace_platform(&self, keys: Vec<(PlatformProviderKeyRecord, Zeroizing<String>)>) {
        let old = self.platform.load_full();
        let mut grouped: HashMap<String, Vec<Arc<PoolKey>>> = HashMap::new();
        for (record, secret) in keys {
            let pool = grouped.entry(record.provider.clone()).or_default();
            if !record.enabled {
                continue;
            }
            let previous = old
                .get(&record.provider)
                .and_then(|pool| pool.keys.iter().find(|k| k.id == record.id && !k.sealed()))
                .cloned();
            pool.push(
                previous.unwrap_or_else(|| Arc::new(PoolKey::new(record.id, record.label, secret))),
            );
        }
        let next = grouped
            .into_iter()
            .map(|(provider, keys)| {
                let cursor = old
                    .get(&provider)
                    .map_or(0, |pool| pool.cursor.load(Ordering::Relaxed));
                let pool = Pool {
                    keys,
                    fallback: false,
                    cursor: AtomicUsize::new(cursor),
                };
                (provider, Arc::new(pool))
            })
            .collect();
        self.platform.store(Arc::new(next));
    }

    /// The live status of one platform key, as [`status`](Self::status). A
    /// key the pools do not hold (disabled, not loaded yet, or its provider
    /// no longer takes a key of its own) is `unused`.
    #[must_use]
    pub fn platform_status(&self, key_id: &str) -> (&'static str, Option<String>) {
        let pools = self.platform.load();
        pools
            .values()
            .find_map(|pool| pool.keys.iter().find(|k| k.id == key_id))
            .map_or(("unused", None), |key| health_status(key))
    }

    /// Whether `provider` has a platform pool (at least one platform key,
    /// enabled or not): its configured key is then never used.
    #[must_use]
    pub fn has_platform_pool(&self, provider: &str) -> bool {
        self.platform.load().contains_key(provider)
    }

    /// Whether the live platform pool of `provider` holds `key_id`.
    #[must_use]
    pub fn has_platform_key(&self, provider: &str, key_id: &str) -> bool {
        self.platform
            .load()
            .get(provider)
            .is_some_and(|pool| pool.keys.iter().any(|k| k.id == key_id))
    }

    /// Drop one platform key from the live pools now (a disable or a
    /// delete), without waiting for the reloader. The provider keeps its
    /// pool, even empty, unless `last` says no platform key of it is left
    /// in the store: only then does its configured key serve again. A
    /// request already holding a snapshot finishes on it.
    pub fn remove_platform(&self, provider: &str, key_id: &str, last: bool) {
        self.platform.rcu(|current| {
            let mut next = ProviderPools::clone(current);
            if last {
                next.remove(provider);
                return next;
            }
            // Not loaded yet: an empty pool still keeps the configured key
            // out until the reloader fills it.
            let (keys, cursor) = current.get(provider).map_or((Vec::new(), 0), |pool| {
                let keys: Vec<_> = pool
                    .keys
                    .iter()
                    .filter(|k| k.id != key_id)
                    .cloned()
                    .collect();
                let cursor = pool.cursor.load(Ordering::Relaxed) % keys.len().max(1);
                (keys, cursor)
            });
            next.insert(
                provider.to_owned(),
                Arc::new(Pool {
                    keys,
                    fallback: false,
                    cursor: AtomicUsize::new(cursor),
                }),
            );
            next
        });
    }
}

/// A key's health as the admin API shows it: a status and a secret-free
/// detail when it is not healthy.
fn health_status(key: &PoolKey) -> (&'static str, Option<String>) {
    if key.sealed() {
        return (
            "failing",
            Some("the stored key cannot be decrypted: delete it and add it again".to_owned()),
        );
    }
    match lock(&key.state).health.clone() {
        Health::Unused => ("unused", None),
        Health::Ok => ("ok", None),
        Health::RateLimited => (
            "rate_limited",
            Some("the provider rate-limited this key".to_owned()),
        ),
        Health::Failing { reason, .. } => ("failing", Some(reason)),
    }
}

/// Rebuild `pools` from the store: every team key (decrypted), fallback
/// setting and enabled platform key (ADR 019), keeping only pools whose provider is configured in `registry`
/// with a kind that takes a team key (a whole-document config write can drop
/// a provider or change its kind without deleting its pool rows). Runs in the
/// reloader, never on the request path.
///
/// # Errors
/// A store or decryption error; the pools are then left as they were.
pub async fn refresh_pools(
    pools: &TeamPools,
    store: &KeyStore,
    master: &MasterKey,
    registry: &Registry,
) -> Result<(), AuthError> {
    let keys = store.load_group_provider_keys(master).await?;
    let settings = store.group_provider_settings().await?;
    let eligible = |provider: &str| {
        registry
            .provider_kind(provider)
            .is_some_and(ProviderKind::byok_eligible)
    };
    let keys: Vec<_> = keys
        .into_iter()
        .filter(|(record, _)| eligible(&record.provider))
        .collect();
    let platform: Vec<_> = store
        .load_platform_provider_keys(master)
        .await?
        .into_iter()
        .filter(|(record, _)| eligible(&record.provider))
        .collect();
    pools.replace(keys, &settings);
    pools.replace_platform(platform);
    Ok(())
}

/// The team key pools one request may use: those of its authenticated key's
/// group, snapshotted at the start of the request.
#[derive(Debug)]
pub struct RequestKeys {
    /// The authenticated key's budget group, when it has any pool.
    group: Option<String>,
    /// The authenticated key, when its group has a pool: the team a
    /// provider-key status change is reported for.
    team: Option<Arc<KeyEntry>>,
    pools: Option<Arc<HashMap<String, Arc<Pool>>>>,
    /// The platform's key pools (ADR 019), used wherever the platform key
    /// would serve.
    platform: Arc<ProviderPools>,
    /// The first link of the chain (index, provider) served by a team pool
    /// with the fallback off, decided up front from chain order: every later
    /// link without a team pool refuses, whatever happened to that link (an
    /// error, a first-token timeout, an open circuit that skipped it).
    chain_lock: Option<(usize, String)>,
    /// The provider whose team pool (fallback off) failed this request: a
    /// later link without a pool refuses instead of using the platform key.
    locked: Mutex<Option<String>>,
}

impl RequestKeys {
    /// The pools of `key`'s group; none when the request has no
    /// authenticated key or the key has no group.
    #[must_use]
    pub fn new(pools: &Arc<TeamPools>, key: Option<&AuthedKey>) -> Self {
        // A sub-group's keys use the team keys of its top-level group (ADR
        // 020); a project's keys, those of its project group (ADR 029).
        let group = key.and_then(|AuthedKey(entry)| entry.provider_group_id());
        let platform = pools.platform.load_full();
        let pools = group.as_deref().and_then(|group| pools.group(group));
        let team = key
            .filter(|_| pools.is_some())
            .map(|AuthedKey(entry)| Arc::clone(entry));
        Self {
            group: group.filter(|_| pools.is_some()),
            team,
            pools,
            platform,
            chain_lock: None,
            locked: Mutex::new(None),
        }
    }

    /// Fix the chain this request runs, in link order (`providers[i]` is
    /// link `i`'s provider), so [`attempt`](Self::attempt) can refuse every
    /// link after the first one served by a team pool with the fallback off.
    #[must_use]
    pub fn for_chain<'a>(
        mut self,
        registry: &Registry,
        providers: impl IntoIterator<Item = &'a str>,
    ) -> Self {
        self.chain_lock = providers.into_iter().enumerate().find_map(|(i, p)| {
            self.team_pool(registry, p)
                .filter(|pool| !pool.fallback)
                .map(|_| (i, p.to_owned()))
        });
        self
    }

    /// Give each link the request serves from a team pool its own circuit
    /// breaker scope (the group, ADR 018): a link whose provider has a team
    /// pool of an eligible kind with a key usable for the link's model. Every
    /// other link keeps the platform breaker.
    pub fn scope_links(&self, registry: &Registry, links: &mut [Link]) {
        for link in links {
            let usable = self
                .team_pool(registry, &link.provider_name)
                .is_some_and(|pool| pool.usable(&link.model_id));
            link.breaker_scope = self.group.clone().filter(|_| usable);
        }
    }

    /// Whether link `link` of the chain, on `provider`, may be served by the
    /// platform's keys, whose cost admission then reserves. A team pool with
    /// the fallback on may always end there: its keys can be refused at any
    /// time. With the fallback off neither the link nor, past it, a link
    /// without a team pool ever does. Call after [`for_chain`](Self::for_chain).
    #[must_use]
    pub fn platform_may_serve(&self, registry: &Registry, link: usize, provider: &str) -> bool {
        self.team_pool(registry, provider)
            .map_or_else(|| self.refusal(link).is_none(), |pool| pool.fallback)
    }

    fn pool(&self, provider: &str) -> Option<&Arc<Pool>> {
        self.pools.as_ref()?.get(provider)
    }

    /// The group's pool for `provider`, if the live registry still has the
    /// provider with a kind that takes a team key (rows are filtered at load,
    /// and checked again here: a reload may have changed the kind).
    fn team_pool(&self, registry: &Registry, provider: &str) -> Option<&Arc<Pool>> {
        let eligible = registry
            .provider_kind(provider)
            .is_some_and(ProviderKind::byok_eligible);
        self.pool(provider).filter(|_| eligible)
    }

    /// Why a link without a team pool must refuse, if it must.
    fn refusal(&self, link: usize) -> Option<String> {
        if let Some((first, provider)) = &self.chain_lock {
            if link > *first {
                return Some(provider.clone());
            }
        }
        lock(&self.locked).clone()
    }

    /// Run one attempt for link `link` of the chain, served by
    /// `called.provider`:
    /// `keyed` with each usable team key's provider instances, or `platform`
    /// with the platform key, per the module rules. `platform` is called at
    /// most once, and never on a refused link. Every upstream call made on a
    /// platform key is recorded in `called.log`, for what it costs when it
    /// does not end in an answer (ADR 030); a team key's calls cost nothing.
    ///
    /// # Errors
    /// The attempt's own error, or [`ProviderError::TeamKeysExhausted`] when
    /// the pool has no usable key and the fallback is off, or when `provider`
    /// has no pool and the link comes after one served by a pool with the
    /// fallback off (see [`for_chain`](Self::for_chain)).
    pub async fn attempt<T, P, PF, K, KF>(
        &self,
        registry: &Registry,
        link: usize,
        called: Called<'_>,
        platform: P,
        mut keyed: K,
    ) -> Result<(T, Served), ProviderError>
    where
        P: FnOnce() -> PF,
        PF: Future<Output = Result<T, ProviderError>>,
        K: FnMut(Arc<ProviderSet>) -> KF,
        KF: Future<Output = Result<T, ProviderError>>,
    {
        let provider = called.provider;
        let Some(pool) = self.team_pool(registry, provider) else {
            if let Some(locked) = self.refusal(link) {
                return Err(ProviderError::TeamKeysExhausted { provider: locked });
            }
            return self
                .serve_platform(registry, called, platform, &mut keyed)
                .await;
        };
        // A pool with the fallback off locks the rest of the request before
        // any key is tried: every error from it (and a drop mid-rotation, on a
        // first-token timeout) leaves later pool-less links refusing.
        if !pool.fallback {
            *lock(&self.locked) = Some(provider.to_owned());
        }

        let refused = match rotate(
            pool,
            registry,
            called,
            Owner::Team(self.team.as_deref()),
            &mut keyed,
        )
        .await
        {
            Rotation::Served(value, key_id) => return Ok((value, Served::Team { key_id })),
            Rotation::Failed(error) => return Err(error),
            Rotation::Exhausted { refused, .. } => refused,
        };

        if pool.fallback {
            let outcome = self
                .serve_platform(registry, called, platform, &mut keyed)
                .await;
            if outcome.is_ok() {
                // The platform key was served what the team's keys were
                // refused: they are the cause.
                bench_refused(&refused, called.model);
            }
            return outcome;
        }
        Err(ProviderError::TeamKeysExhausted {
            provider: provider.to_owned(),
        })
    }

    /// Serve an attempt on the platform's keys (ADR 019): the platform pool
    /// for `provider` round-robin when it has one, else the provider's
    /// configured key (`platform`). A pool, even with every key disabled,
    /// replaces the configured key: an exhausted pool ends the attempt with
    /// an error naming the cause ([`Pool::exhausted`]), and a pool with no
    /// enabled key with [`ProviderError::PlatformKeysDisabled`], or with
    /// [`ProviderError::PlatformKeysUnreadable`] when none can be decrypted.
    async fn serve_platform<T, P, PF, K, KF>(
        &self,
        registry: &Registry,
        called: Called<'_>,
        platform: P,
        keyed: &mut K,
    ) -> Result<(T, Served), ProviderError>
    where
        P: FnOnce() -> PF,
        PF: Future<Output = Result<T, ProviderError>>,
        K: FnMut(Arc<ProviderSet>) -> KF,
        KF: Future<Output = Result<T, ProviderError>>,
    {
        let provider = called.provider;
        let eligible = registry
            .provider_kind(provider)
            .is_some_and(ProviderKind::byok_eligible);
        if let Some(pool) = self.platform.get(provider).filter(|_| eligible) {
            match rotate(pool, registry, called, Owner::Platform, keyed).await {
                Rotation::Served(value, _) => return Ok((value, Served::Platform)),
                Rotation::Failed(error) => return Err(error),
                Rotation::Exhausted { .. } if pool.keys.is_empty() => {
                    return Err(ProviderError::PlatformKeysDisabled {
                        provider: provider.to_owned(),
                    });
                }
                Rotation::Exhausted { .. } if pool.keys.iter().all(|k| k.sealed()) => {
                    return Err(ProviderError::PlatformKeysUnreadable {
                        provider: provider.to_owned(),
                    });
                }
                Rotation::Exhausted { last, .. } => {
                    return Err(pool.exhausted(provider, called.model, last));
                }
            }
        }
        called
            .on_platform_key(platform())
            .await
            .map(|value| (value, Served::Platform))
    }
}

/// Whose pool a rotation runs over.
#[derive(Clone, Copy)]
enum Owner<'a> {
    /// A group's own keys (BYOK), with the authenticated key the Lab status
    /// alerts are reported for.
    Team(Option<&'a KeyEntry>),
    /// The platform's keys (ADR 019).
    Platform,
}

/// How one pass over a pool ended.
enum Rotation<T> {
    /// A key served the attempt: its value and the key id.
    Served(T, String),
    /// A key returned an error that is not about the key: the attempt's
    /// result.
    Failed(ProviderError),
    /// No key is usable any more.
    Exhausted {
        /// The last key error, when a key was tried.
        last: Option<ProviderError>,
        /// The keys refused with a 402 or 403, with the status.
        refused: Vec<(Arc<PoolKey>, u16)>,
    },
}

/// Bench for `model` the keys that were refused a request another key served.
fn bench_refused(refused: &[(Arc<PoolKey>, u16)], model: &str) {
    for (key, status) in refused {
        key.refused_for(model, *status);
    }
}

/// One pass over `pool`, from its cursor: each key not benched for
/// `called.model` is tried with `keyed`; a key that is rate-limited, rejected
/// or refused is benched per the module rules and the next one is tried.
///
/// The cursor moves when the pass starts, so requests in flight together
/// start on different keys.
async fn rotate<T, K, KF>(
    pool: &Pool,
    registry: &Registry,
    called: Called<'_>,
    owner: Owner<'_>,
    keyed: &mut K,
) -> Rotation<T>
where
    K: FnMut(Arc<ProviderSet>) -> KF,
    KF: Future<Output = Result<T, ProviderError>>,
{
    let Called {
        provider, model, ..
    } = called;
    let (who, team) = match owner {
        Owner::Team(team) => ("team", team),
        Owner::Platform => ("platform", None),
    };
    let count = pool.keys.len();
    let start = pool.cursor.fetch_add(1, Ordering::Relaxed) % count.max(1);
    let mut last = None;
    // Allocates only once a key is refused.
    let mut refused = Vec::new();
    for step in 0..count {
        let index = (start + step) % count;
        let Some(key) = pool.keys.get(index) else {
            continue;
        };
        if !key.can_serve(now_ms(), model) {
            continue;
        }
        let Some(set) = key.providers(registry, provider) else {
            continue;
        };
        let result = match owner {
            Owner::Team(_) => called.on_team_key(keyed(set)).await,
            Owner::Platform => called.on_platform_key(keyed(set)).await,
        };
        match result {
            Ok(value) => {
                if key.succeeded(model) {
                    key.report_ok(team, provider);
                }
                bench_refused(&refused, model);
                return Rotation::Served(value, key.id.clone());
            }
            Err(error @ ProviderError::RateLimited { retry_after, .. }) => {
                let bench = match (retry_after, owner) {
                    (Some(wait), _) => Some(wait.min(MAX_RATE_LIMIT_BENCH)),
                    // Nothing else can serve: leave the key to the executor's
                    // backoff, as a configured key would be.
                    (None, Owner::Platform)
                        if pool.keys.iter().filter(|k| !k.sealed()).count() == 1 =>
                    {
                        None
                    }
                    (None, _) => Some(RATE_LIMIT_BENCH),
                };
                key.rate_limited(model, bench);
                tracing::info!(provider, model, key_id = %key.id, pool = who, "provider key rate-limited; trying the next one");
                last = Some(error);
            }
            Err(error @ ProviderError::Upstream { status, .. }) if matches!(status, 401..=403) => {
                let (reason, code) = if status == 402 {
                    (
                        format!(
                            "the provider refused this key: out of quota or credit (HTTP {status})"
                        ),
                        REASON_PROVIDER_QUOTA,
                    )
                } else {
                    (
                        format!("the provider rejected this key (HTTP {status})"),
                        REASON_PROVIDER_AUTH,
                    )
                };
                key.report_failing(team, provider, status, code, &reason);
                key.refused(model, status, reason);
                if status != 401 {
                    refused.push((Arc::clone(key), status));
                }
                tracing::warn!(provider, model, key_id = %key.id, pool = who, status, "provider key refused by the provider; trying the next one");
                last = Some(error);
            }
            Err(error) => return Rotation::Failed(error),
        }
    }
    Rotation::Exhausted { last, refused }
}

/// Lock, recovering from a poisoned mutex rather than panicking (CLAUDE.md
/// rule 1): the guarded data is plain state, harmless after a panic.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

fn duration_ms(duration: Duration) -> i64 {
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lumen_core::Capability;
    use lumen_providers::{ModelSpec, ProviderSpec};
    use std::sync::atomic::AtomicUsize;

    /// The target of a call, whose unfinished attempts nobody reads here.
    fn called(provider: &str) -> Called<'_> {
        static LOG: crate::attempts::AttemptLog = crate::attempts::AttemptLog::new();
        Called {
            provider,
            model: "p/m",
            log: &LOG,
        }
    }

    fn registry(kind: ProviderKind) -> Registry {
        registry_with(kind, Some("platform"))
    }

    fn registry_with(kind: ProviderKind, api_key: Option<&str>) -> Registry {
        let spec = ProviderSpec {
            name: "p".to_owned(),
            kind,
            api_key: api_key.map(str::to_owned),
            base_url: Some("http://127.0.0.1:9/v1".to_owned()),
            api_version: None,
            decisions_path: None,
            forward_unknown_fields: None,
            strict: false,
            connect_timeout_ms: None,
            models: vec![ModelSpec {
                id: "m".to_owned(),
                upstream_id: "m".to_owned(),
                capabilities: vec![Capability::Chat],
                modalities: vec!["text".to_owned()],
                release_date: None,
                ocr_chat: None,
            }],
        };
        Registry::build(vec![spec], reqwest::Client::new(), Duration::from_secs(5))
            .expect("registry")
    }

    fn record(id: &str, group: &str) -> (GroupProviderKeyRecord, Zeroizing<String>) {
        (
            GroupProviderKeyRecord {
                id: id.to_owned(),
                group_id: group.to_owned(),
                provider: "p".to_owned(),
                label: "l".to_owned(),
                last4: "0000".to_owned(),
                created_at: 0,
            },
            Zeroizing::new(format!("secret-{id}")),
        )
    }

    fn keys_for(pools: &TeamPools, group: &str) -> RequestKeys {
        RequestKeys {
            group: Some(group.to_owned()),
            team: None,
            pools: pools.group(group),
            platform: pools.platform.load_full(),
            chain_lock: None,
            locked: Mutex::new(None),
        }
    }

    fn platform_record(id: &str, enabled: bool) -> (PlatformProviderKeyRecord, Zeroizing<String>) {
        (
            PlatformProviderKeyRecord {
                id: id.to_owned(),
                provider: "p".to_owned(),
                label: "l".to_owned(),
                last4: "0000".to_owned(),
                enabled,
                created_at: 0,
            },
            Zeroizing::new(format!("platform-secret-{id}")),
        )
    }

    #[tokio::test]
    async fn platform_pool_serves_platform_requests_and_rotates() {
        let reg = registry(ProviderKind::Openai);
        let pools = Arc::new(TeamPools::default());
        pools.replace_platform(vec![
            platform_record("pk1", true),
            platform_record("pk2", true),
        ]);
        let keys = RequestKeys::new(&pools, None);
        let (platform_calls, keyed_calls) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let ((), served) = keys
            .attempt(
                &reg,
                0,
                called("p"),
                || {
                    platform_calls.fetch_add(1, Ordering::SeqCst);
                    async { Ok::<_, ProviderError>(()) }
                },
                |_| {
                    let n = keyed_calls.fetch_add(1, Ordering::SeqCst);
                    async move {
                        if n == 0 {
                            Err(rate_limited())
                        } else {
                            Ok(())
                        }
                    }
                },
            )
            .await
            .expect("served");
        assert_eq!(served, Served::Platform, "a platform pool key bills tokens");
        assert_eq!(
            platform_calls.load(Ordering::SeqCst),
            0,
            "the pool comes first"
        );
        assert_eq!(keyed_calls.load(Ordering::SeqCst), 2);
        assert_eq!(pools.platform_status("pk1").0, "rate_limited");
        assert_eq!(pools.platform_status("pk2").0, "ok");
        assert_eq!(pools.platform_status("nope").0, "unused");
        assert!(
            !keys.has_usable_pool("p", "p/m"),
            "a platform pool is not a team pool: admission still reserves token cost"
        );
    }

    /// One platform-key attempt on provider `p`: `configured` counts calls
    /// to the configured key, `keyed` answers every pool key.
    async fn platform_attempt(
        pools: &Arc<TeamPools>,
        reg: &Registry,
        configured: &AtomicUsize,
        keyed: fn() -> Result<(), ProviderError>,
    ) -> Result<((), Served), ProviderError> {
        RequestKeys::new(pools, None)
            .attempt(
                reg,
                0,
                called("p"),
                || {
                    configured.fetch_add(1, Ordering::SeqCst);
                    async { Ok::<_, ProviderError>(()) }
                },
                |_| async move { keyed() },
            )
            .await
    }

    #[tokio::test]
    async fn an_exhausted_platform_pool_never_falls_back_to_the_configured_key() {
        let reg = registry(ProviderKind::Openai);
        let pools = Arc::new(TeamPools::default());
        pools.replace_platform(vec![platform_record("pk1", true)]);
        let configured = AtomicUsize::new(0);

        // The pool's own failure is the answer, configured key or not.
        let err = platform_attempt(&pools, &reg, &configured, || {
            Err(ProviderError::RateLimited {
                provider: "p".to_owned(),
                retry_after: Some(Duration::from_secs(20)),
            })
        })
        .await
        .unwrap_err();
        assert!(matches!(err, ProviderError::RateLimited { ref provider, .. } if provider == "p"));
        // Benched only: a rate limit without calling upstream.
        let err = platform_attempt(&pools, &reg, &configured, || Ok(()))
            .await
            .unwrap_err();
        assert!(
            matches!(err, ProviderError::PlatformKeysRateLimited { ref provider, .. } if provider == "p")
        );
        let keyless = registry_with(ProviderKind::Openai, None);
        let err = platform_attempt(&pools, &keyless, &configured, || Ok(()))
            .await
            .unwrap_err();
        assert!(matches!(err, ProviderError::PlatformKeysRateLimited { .. }));
        assert_eq!(
            configured.load(Ordering::SeqCst),
            0,
            "a pool replaces the configured key"
        );
    }

    impl RequestKeys {
        /// Whether the group has a pool with a key usable for `model`.
        fn has_usable_pool(&self, provider: &str, model: &str) -> bool {
            self.pool(provider).is_some_and(|pool| pool.usable(model))
        }
    }

    impl PoolKey {
        /// Forget every bench, as if they had all expired.
        fn unbench(&self) {
            let mut state = lock(&self.state);
            state.key = None;
            state.models.clear();
        }
    }

    fn refused(status: u16) -> ProviderError {
        ProviderError::Upstream {
            provider: "p".to_owned(),
            status,
            retryable: false,
            retry_after: None,
        }
    }

    fn limited(retry_after: Duration) -> ProviderError {
        ProviderError::RateLimited {
            provider: "p".to_owned(),
            retry_after: Some(retry_after),
        }
    }

    /// One platform request for `model`; the pool keys answer `answers` in
    /// order, then succeed. Returns the outcome and the upstream calls made.
    async fn platform_call(
        pools: &Arc<TeamPools>,
        model: &str,
        answers: Vec<ProviderError>,
    ) -> (Result<(), ProviderError>, usize) {
        let reg = registry(ProviderKind::Openai);
        let calls = AtomicUsize::new(0);
        let outcome = RequestKeys::new(pools, None)
            .attempt(
                &reg,
                0,
                Called {
                    model,
                    ..called("p")
                },
                || async { Ok::<_, ProviderError>(()) },
                |_| {
                    let n = calls.fetch_add(1, Ordering::SeqCst);
                    let answer = answers.get(n).cloned();
                    async move { answer.map_or(Ok(()), Err) }
                },
            )
            .await
            .map(|(value, _)| value);
        (outcome, calls.into_inner())
    }

    fn two_platform_keys() -> Arc<TeamPools> {
        let pools = Arc::new(TeamPools::default());
        pools.replace_platform(vec![
            platform_record("pk1", true),
            platform_record("pk2", true),
        ]);
        pools
    }

    #[tokio::test]
    async fn a_rate_limit_benches_the_key_for_that_model_only() {
        let pools = two_platform_keys();
        let hint = Duration::from_secs(20);
        let (outcome, calls) =
            platform_call(&pools, "p/a", vec![limited(hint), limited(hint)]).await;
        assert!(outcome.is_err());
        assert_eq!(calls, 2);
        // Same model: benched, no upstream call, and the wait is told.
        let (outcome, calls) = platform_call(&pools, "p/a", vec![]).await;
        assert_eq!(calls, 0);
        let error = outcome.unwrap_err();
        assert!(!error.is_provider_fault(), "never opens the breaker");
        assert!(error
            .retry_after()
            .is_some_and(|d| d <= hint && d > Duration::from_secs(15)));
        assert_eq!(
            lumen_core::GatewayError::from_provider("p", error).code(),
            "LM-3001"
        );
        // Another model of the provider is not affected.
        let (outcome, calls) = platform_call(&pools, "p/b", vec![]).await;
        assert!(outcome.is_ok());
        assert_eq!(calls, 1);
    }

    #[tokio::test]
    async fn an_upstream_wait_is_capped_and_a_short_one_is_kept() {
        let pools = two_platform_keys();
        let day = Duration::from_secs(86_400);
        platform_call(&pools, "p/a", vec![limited(day), limited(day)])
            .await
            .0
            .unwrap_err();
        let error = platform_call(&pools, "p/a", vec![]).await.0.unwrap_err();
        assert!(error
            .retry_after()
            .is_some_and(|d| d <= Duration::from_secs(60)));

        let short = Duration::from_millis(40);
        platform_call(&pools, "p/b", vec![limited(short), limited(short)])
            .await
            .0
            .unwrap_err();
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(platform_call(&pools, "p/b", vec![]).await.0.is_ok());
    }

    #[tokio::test]
    async fn a_pool_of_one_key_retries_like_a_configured_key() {
        let pools = Arc::new(TeamPools::default());
        pools.replace_platform(vec![platform_record("pk1", true)]);
        let (outcome, _) = platform_call(&pools, "p/a", vec![rate_limited()]).await;
        assert!(outcome.unwrap_err().is_retryable());
        let (outcome, calls) = platform_call(&pools, "p/a", vec![]).await;
        assert!(outcome.is_ok(), "no wait was asked for: the key is tried");
        assert_eq!(calls, 1);
    }

    #[tokio::test]
    async fn a_refusal_every_key_gives_benches_none_of_them() {
        let pools = two_platform_keys();
        let (outcome, calls) = platform_call(&pools, "p/a", vec![refused(403), refused(403)]).await;
        assert!(matches!(
            outcome,
            Err(ProviderError::Upstream { status: 403, .. })
        ));
        assert_eq!(calls, 2);
        // The next request, same model or not, reaches the provider.
        for model in ["p/a", "p/b"] {
            let (outcome, calls) = platform_call(&pools, model, vec![]).await;
            assert!(outcome.is_ok());
            assert_eq!(calls, 1);
        }
    }

    #[tokio::test]
    async fn a_refusal_another_key_does_not_give_benches_that_key_for_the_model() {
        let pools = two_platform_keys();
        let (outcome, calls) = platform_call(&pools, "p/a", vec![refused(403)]).await;
        assert!(outcome.is_ok());
        assert_eq!(calls, 2);
        assert_eq!(pools.platform_status("pk1").0, "failing");
        // pk1 is skipped for this model, whatever the cursor says.
        for _ in 0..2 {
            let (outcome, calls) = platform_call(&pools, "p/a", vec![refused(500)]).await;
            assert_eq!(calls, 1);
            assert!(outcome.is_err());
        }
        // And still used for another one: two refusals, so two keys tried.
        let (_, calls) = platform_call(&pools, "p/b", vec![refused(403), refused(403)]).await;
        assert_eq!(calls, 2);
    }

    #[tokio::test]
    async fn a_rejected_key_is_benched_for_every_model_and_is_not_a_rate_limit() {
        let pools = two_platform_keys();
        let (outcome, _) = platform_call(&pools, "p/a", vec![refused(401), refused(401)]).await;
        assert!(outcome.is_err());
        for model in ["p/a", "p/b"] {
            let (outcome, calls) = platform_call(&pools, model, vec![]).await;
            assert_eq!(calls, 0);
            let error = outcome.unwrap_err();
            assert!(
                matches!(error, ProviderError::Upstream { status: 401, .. }),
                "{error:?}"
            );
            assert!(!error.is_provider_fault() && !error.is_retryable());
        }
    }

    #[tokio::test]
    async fn concurrent_requests_are_spread_over_the_pool() {
        let reg = registry(ProviderKind::Openai);
        let pools = TeamPools::default();
        let names = ["k1", "k2", "k3", "k4"];
        pools.replace(names.iter().map(|k| record(k, "g")).collect(), &[]);
        let served = futures::future::join_all((0..40).map(|_| async {
            let ((), served) = keys_for(&pools, "g")
                .attempt(
                    &reg,
                    0,
                    called("p"),
                    || async { Ok::<_, ProviderError>(()) },
                    |_| async {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                        Ok(())
                    },
                )
                .await
                .expect("served");
            served
        }))
        .await;
        for name in names {
            let count = served
                .iter()
                .filter(|s| matches!(s, Served::Team { key_id } if key_id == name))
                .count();
            assert_eq!(count, 10, "{name}");
        }
    }

    #[tokio::test]
    async fn a_pool_of_disabled_keys_still_replaces_the_configured_key() {
        let reg = registry(ProviderKind::Openai);
        let pools = Arc::new(TeamPools::default());
        pools.replace_platform(vec![
            platform_record("pk1", false),
            platform_record("pk2", true),
        ]);
        assert!(pools.has_platform_pool("p"));
        let configured = AtomicUsize::new(0);

        // pk2 serves; disabling it leaves a pool with no enabled key.
        let ((), served) = platform_attempt(&pools, &reg, &configured, || Ok(()))
            .await
            .expect("served by pk2");
        assert_eq!(served, Served::Platform);
        pools.remove_platform("p", "pk2", false);
        assert!(pools.has_platform_pool("p"), "pk1's row keeps the pool");
        let err = platform_attempt(&pools, &reg, &configured, || Ok(()))
            .await
            .unwrap_err();
        assert!(
            matches!(err, ProviderError::PlatformKeysDisabled { ref provider } if provider == "p")
        );
        // Every row disabled at load is a pool too.
        pools.replace_platform(vec![platform_record("pk1", false)]);
        assert!(platform_attempt(&pools, &reg, &configured, || Ok(()))
            .await
            .is_err());
        assert_eq!(
            configured.load(Ordering::SeqCst),
            0,
            "the env key is ignored"
        );

        // The last platform key deleted: no pool, the configured key serves.
        pools.remove_platform("p", "pk1", true);
        assert!(!pools.has_platform_pool("p"));
        let ((), served) = platform_attempt(&pools, &reg, &configured, || Ok(()))
            .await
            .expect("served by the configured key");
        assert_eq!(served, Served::Platform);
        assert_eq!(configured.load(Ordering::SeqCst), 1);
    }

    /// A platform key row whose secret could not be decrypted.
    fn sealed_platform(id: &str) -> (PlatformProviderKeyRecord, Zeroizing<String>) {
        (platform_record(id, true).0, Zeroizing::default())
    }

    #[test]
    fn a_link_whose_team_keys_cannot_be_decrypted_keeps_the_platform_breaker() {
        let reg = registry(ProviderKind::Openai);
        let pools = TeamPools::default();
        let sealed = (record("k1", "g").0, Zeroizing::default());
        pools.replace(vec![sealed], &[]);
        let keys = keys_for(&pools, "g");
        assert!(!keys.has_usable_pool("p", "p/m"));
        assert_eq!(pools.status("g", "k1").0, "failing");
        assert!(!keys.platform_may_serve(&reg, 0, "p"), "fails closed");

        pools.replace(
            vec![
                (record("k1", "g").0, Zeroizing::default()),
                record("k2", "g"),
            ],
            &[],
        );
        assert!(keys_for(&pools, "g").has_usable_pool("p", "p/m"));

        // The secret can be opened again: the key serves.
        pools.replace(vec![record("k1", "g")], &[]);
        assert!(keys_for(&pools, "g").has_usable_pool("p", "p/m"));
        assert_eq!(pools.status("g", "k1").0, "unused");
    }

    #[tokio::test]
    async fn the_only_key_that_can_serve_is_not_benched_without_a_hint() {
        let reg = registry(ProviderKind::Openai);
        let pools = Arc::new(TeamPools::default());
        pools.replace_platform(vec![sealed_platform("pk1"), platform_record("pk2", true)]);
        let configured = AtomicUsize::new(0);
        for _ in 0..2 {
            let err = platform_attempt(&pools, &reg, &configured, || Err(rate_limited()))
                .await
                .unwrap_err();
            assert!(matches!(err, ProviderError::RateLimited { .. }), "{err}");
        }
    }

    #[tokio::test]
    async fn disabling_a_key_not_loaded_yet_still_keeps_the_configured_key_out() {
        let reg = registry(ProviderKind::Openai);
        let pools = Arc::new(TeamPools::default());
        pools.remove_platform("p", "pk1", false);
        let configured = AtomicUsize::new(0);
        let err = platform_attempt(&pools, &reg, &configured, || Ok(()))
            .await
            .unwrap_err();
        assert!(matches!(err, ProviderError::PlatformKeysDisabled { .. }));
        assert_eq!(configured.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn team_fallback_off_never_reaches_the_platform_pool() {
        let reg = registry(ProviderKind::Openai);
        let pools = TeamPools::default();
        pools.replace(vec![record("k1", "g")], &[]);
        pools.replace_platform(vec![platform_record("pk1", true)]);
        let keys = keys_for(&pools, "g");
        let err = keys
            .attempt(
                &reg,
                0,
                called("p"),
                || async { Ok::<_, ProviderError>(()) },
                |_| async { Err(rate_limited()) },
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ProviderError::TeamKeysExhausted { .. }));
        assert_eq!(pools.platform_status("pk1").0, "unused", "never tried");

        // With the fallback on, the platform pool serves after the team keys.
        pools.replace(vec![record("k1", "g")], &[("g".into(), "p".into(), true)]);
        let keys = keys_for(&pools, "g");
        let calls = AtomicUsize::new(0);
        let ((), served) = keys
            .attempt(
                &reg,
                0,
                called("p"),
                || async { Ok::<_, ProviderError>(()) },
                |_| {
                    calls.fetch_add(1, Ordering::SeqCst);
                    async { Ok(()) }
                },
            )
            .await
            .expect("served");
        assert_eq!(served, Served::Platform);
        assert_eq!(calls.load(Ordering::SeqCst), 1, "k1 is benched: pk1 only");
        assert_eq!(pools.platform_status("pk1").0, "ok");
    }

    fn rate_limited() -> ProviderError {
        ProviderError::RateLimited {
            provider: "p".to_owned(),
            retry_after: None,
        }
    }

    #[tokio::test]
    async fn round_robins_on_success_and_benches_rate_limited_keys() {
        let reg = registry(ProviderKind::Openai);
        let pools = TeamPools::default();
        pools.replace(vec![record("k1", "g"), record("k2", "g")], &[]);
        let keys = keys_for(&pools, "g");
        let calls = AtomicUsize::new(0);

        // k1 is rate-limited: k2 serves, k1 is benched.
        let ((), served) = keys
            .attempt(
                &reg,
                0,
                called("p"),
                || async { Ok::<_, ProviderError>(()) },
                |_| {
                    let n = calls.fetch_add(1, Ordering::SeqCst);
                    async move {
                        if n == 0 {
                            Err(rate_limited())
                        } else {
                            Ok(())
                        }
                    }
                },
            )
            .await
            .expect("served");
        assert_eq!(
            served,
            Served::Team {
                key_id: "k2".into()
            }
        );
        assert_eq!(pools.status("g", "k1").0, "rate_limited");
        assert_eq!(pools.status("g", "k2").0, "ok");
        assert_eq!(pools.status("g", "nope").0, "unused");

        // Next request: the cursor moved past k2, k1 is benched, k2 serves.
        let ((), served) = keys
            .attempt(
                &reg,
                0,
                called("p"),
                || async { Ok::<_, ProviderError>(()) },
                |_| async { Ok(()) },
            )
            .await
            .expect("served");
        assert_eq!(
            served,
            Served::Team {
                key_id: "k2".into()
            }
        );
        assert!(keys.has_usable_pool("p", "p/m"));
    }

    #[tokio::test]
    async fn exhausted_pool_locks_the_request_unless_fallback_is_on() {
        let reg = registry(ProviderKind::Openai);
        let pools = TeamPools::default();
        pools.replace(vec![record("k1", "g")], &[]);
        let keys = keys_for(&pools, "g");
        let platform_calls = AtomicUsize::new(0);
        let platform = || {
            platform_calls.fetch_add(1, Ordering::SeqCst);
            async { Ok::<_, ProviderError>(()) }
        };
        let err = keys
            .attempt(&reg, 0, called("p"), platform, |_| async {
                Err(rate_limited())
            })
            .await
            .unwrap_err();
        assert!(
            matches!(err, ProviderError::TeamKeysExhausted { ref provider } if provider == "p")
        );
        assert!(!keys.has_usable_pool("p", "p/m"));
        // A provider without a pool is refused for the rest of this request.
        let err = keys
            .attempt(
                &reg,
                1,
                called("other"),
                || {
                    platform_calls.fetch_add(1, Ordering::SeqCst);
                    async { Ok::<_, ProviderError>(()) }
                },
                |_| async { Ok(()) },
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, ProviderError::TeamKeysExhausted { ref provider } if provider == "p")
        );
        assert_eq!(platform_calls.load(Ordering::SeqCst), 0);

        // The same pool with the fallback on serves on the platform key.
        pools.replace(vec![record("k1", "g")], &[("g".into(), "p".into(), true)]);
        assert_eq!(
            pools.status("g", "k1").0,
            "rate_limited",
            "health survives a reload"
        );
        let keys = keys_for(&pools, "g");
        let ((), served) = keys
            .attempt(
                &reg,
                0,
                called("p"),
                || async { Ok::<_, ProviderError>(()) },
                |_| async { Ok(()) },
            )
            .await
            .expect("served");
        assert_eq!(served, Served::Platform);
    }

    #[tokio::test]
    async fn rejected_key_is_failing_and_other_errors_are_returned() {
        let reg = registry(ProviderKind::Openai);
        let pools = TeamPools::default();
        pools.replace(vec![record("k1", "g"), record("k2", "g")], &[]);
        let keys = keys_for(&pools, "g");
        let calls = AtomicUsize::new(0);
        let err = keys
            .attempt(
                &reg,
                0,
                called("p"),
                || async { Ok::<_, ProviderError>(()) },
                |_| {
                    let n = calls.fetch_add(1, Ordering::SeqCst);
                    async move {
                        Err(ProviderError::Upstream {
                            provider: "p".into(),
                            status: if n == 0 { 401 } else { 500 },
                            retryable: n != 0,
                            retry_after: None,
                        })
                    }
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ProviderError::Upstream { status: 500, .. }));
        let (status, detail) = pools.status("g", "k1");
        assert_eq!(status, "failing");
        assert!(detail.is_some_and(|d| d.contains("401") && !d.contains("secret")));
        // The 500 is the second key's result, not a health change.
        assert_eq!(pools.status("g", "k2").0, "unused");
    }

    const LAB_ACCOUNT: &str = "0192f3c1-7c2e-7b1a-9f00-3c9d2e4a5b61";

    /// A Lab team's key (group `g`, the lease) under a live Lab alert sink.
    fn lab_team_key(account_ref: &str) -> (lumen_auth::state::AuthState, Arc<KeyEntry>) {
        use lumen_auth::store::{GroupRecord, VirtualKeyRecord};
        let state = lumen_auth::state::AuthState::load(
            vec![GroupRecord {
                id: "g".to_owned(),
                name: format!("lab-{account_ref}"),
                budget_max: None,
                budget_spent: 0.0,
                created_at: 0,
                deleted_at: None,
                account_ref: Some(account_ref.to_owned()),
                bandwidth_micro_usd_per_gb: 0,
                parent_id: None,
                project_ref: None,
            }],
            vec![(
                lumen_auth::key::hash_key("sk"),
                VirtualKeyRecord {
                    id: "vk".to_owned(),
                    name: "vk".to_owned(),
                    group_id: Some("g".to_owned()),
                    budget_max: None,
                    budget_spent: 0.0,
                    rpm_limit: None,
                    tpm_limit: None,
                    expires_at: None,
                    disabled: false,
                    created_at: 0,
                    deleted_at: None,
                    external_ref: None,
                    billed_micro: 0,
                },
            )],
        );
        state.set_lab_alerts(
            Some(Arc::new(lumen_auth::lab_alerts::LabAlerts::default())),
            &[],
        );
        let entry = state.authenticate("sk", 0).expect("key");
        (state, entry)
    }

    /// One attempt on a one-key team pool whose key answers `status`
    /// (0 = success; 429 = rate limited).
    async fn team_attempt(reg: &Registry, keys: &RequestKeys, status: u16) {
        let _ = keys
            .attempt(
                reg,
                0,
                called("p"),
                || async { Ok::<_, ProviderError>(()) },
                |_| async move {
                    if status == 429 {
                        Err(ProviderError::RateLimited {
                            provider: "p".into(),
                            retry_after: None,
                        })
                    } else if status != 0 {
                        Err(ProviderError::Upstream {
                            provider: "p".into(),
                            status,
                            retryable: false,
                            retry_after: None,
                        })
                    } else {
                        Ok(())
                    }
                },
            )
            .await;
    }

    fn statuses(state: &lumen_auth::state::AuthState) -> Vec<serde_json::Value> {
        state
            .lab_alerts()
            .expect("Lab mode")
            .take()
            .iter()
            .map(|a| serde_json::from_str::<serde_json::Value>(&a.body().unwrap()).unwrap())
            .collect()
    }

    #[tokio::test]
    async fn a_team_key_reports_failing_and_recovery_once_each() {
        let reg = registry(ProviderKind::Openai);
        let pools = TeamPools::default();
        pools.replace(vec![record("k1", "g")], &[]);
        let (state, entry) = lab_team_key(LAB_ACCOUNT);
        let mut keys = keys_for(&pools, "g");
        keys.team = Some(entry);
        let unbench = || {
            let group = pools.group("g").expect("pool");
            group["p"].keys[0].unbench();
        };

        team_attempt(&reg, &keys, 401).await;
        let events = statuses(&state);
        assert_eq!(events.len(), 1, "{events:?}");
        let e = &events[0];
        assert_eq!(e["type"], "provider_key.status_changed");
        assert_eq!(e["account_id"], LAB_ACCOUNT);
        assert_eq!(e["data"]["status"], "failing");
        assert_eq!(e["data"]["status_code"], 401);
        assert_eq!(e["data"]["reason"], "provider_auth");
        assert_eq!(e["data"]["key_id"], "k1");
        assert_eq!(e["data"]["key_name"], "l");
        assert_eq!(e["data"]["provider"], "p");
        assert!(!e.to_string().contains("secret-k1"), "never the secret");

        // Still failing after its bench: not a change, nothing reported.
        unbench();
        team_attempt(&reg, &keys, 403).await;
        assert_eq!(statuses(&state), [] as [serde_json::Value; 0]);

        // Works again: one `ok`, then nothing on further successes.
        unbench();
        team_attempt(&reg, &keys, 0).await;
        team_attempt(&reg, &keys, 0).await;
        let events = statuses(&state);
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0]["data"]["status"], "ok");
        assert!(events[0]["data"].get("reason").is_none());

        // Out of quota is its own reason.
        team_attempt(&reg, &keys, 402).await;
        let events = statuses(&state);
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0]["data"]["reason"], "provider_quota");
        assert_eq!(pools.status("g", "k1").0, "failing");
    }

    #[tokio::test]
    async fn rate_limits_platform_keys_and_non_lab_teams_are_not_reported() {
        let reg = registry(ProviderKind::Openai);
        let pools = TeamPools::default();
        pools.replace(vec![record("k1", "g")], &[]);
        pools.replace_platform(vec![platform_record("pk1", true)]);

        // A rate limit is a bench, not a status change.
        let (state, entry) = lab_team_key(LAB_ACCOUNT);
        let mut keys = keys_for(&pools, "g");
        keys.team = Some(Arc::clone(&entry));
        team_attempt(&reg, &keys, 429).await;
        assert_eq!(statuses(&state), [] as [serde_json::Value; 0]);

        // The platform pool is never a team's key.
        let platform_only = keys_for(&pools, "other");
        let _ = platform_only
            .attempt(
                &reg,
                0,
                called("p"),
                || async { Ok::<_, ProviderError>(()) },
                |_| async {
                    Err::<(), _>(ProviderError::Upstream {
                        provider: "p".into(),
                        status: 401,
                        retryable: false,
                        retry_after: None,
                    })
                },
            )
            .await;
        assert_eq!(statuses(&state), [] as [serde_json::Value; 0]);

        // A group whose account is not a Lab account id reports nothing.
        let (operator, entry) = lab_team_key("team-a");
        let mut keys = keys_for(&pools, "g");
        keys.team = Some(entry);
        let group = pools.group("g").expect("pool");
        group["p"].keys[0].unbench();
        team_attempt(&reg, &keys, 401).await;
        assert_eq!(statuses(&operator), [] as [serde_json::Value; 0]);
    }

    #[tokio::test]
    async fn no_group_or_ineligible_kind_uses_the_platform_key() {
        let pools = Arc::new(TeamPools::default());
        pools.replace(vec![record("k1", "g")], &[]);
        let no_group = RequestKeys::new(&pools, None);
        assert!(!no_group.has_usable_pool("p", "p/m"));
        let other_group = keys_for(&pools, "h");
        assert!(!other_group.has_usable_pool("p", "p/m"));

        let vllm = registry(ProviderKind::Vllm);
        let keys = keys_for(&pools, "g");
        let ((), served) = keys
            .attempt(
                &vllm,
                0,
                called("p"),
                || async { Ok::<_, ProviderError>(()) },
                |_| async { Err(rate_limited()) },
            )
            .await
            .expect("served");
        assert_eq!(served, Served::Platform);
    }

    #[tokio::test]
    async fn chain_order_decides_the_lock_up_front() {
        let reg = registry(ProviderKind::Openai);
        let pools = TeamPools::default();
        pools.replace(vec![record("k1", "g")], &[]);
        let platform_calls = AtomicUsize::new(0);
        let platform = || {
            platform_calls.fetch_add(1, Ordering::SeqCst);
            async { Ok::<_, ProviderError>(()) }
        };

        // Chain p -> other: link 1 refuses although link 0 never ran (an
        // open circuit skipped it, or a timeout dropped it).
        let keys = keys_for(&pools, "g").for_chain(&reg, ["p", "other"]);
        let err = keys
            .attempt(&reg, 1, called("other"), platform, |_| async { Ok(()) })
            .await
            .unwrap_err();
        assert!(
            matches!(err, ProviderError::TeamKeysExhausted { ref provider } if provider == "p")
        );
        assert_eq!(platform_calls.load(Ordering::SeqCst), 0);

        // Chain other -> p: the platform-keyed link before the team link runs.
        let keys = keys_for(&pools, "g").for_chain(&reg, ["other", "p"]);
        let ((), served) = keys
            .attempt(
                &reg,
                0,
                called("other"),
                || async { Ok::<_, ProviderError>(()) },
                |_| async { Ok(()) },
            )
            .await
            .expect("served");
        assert_eq!(served, Served::Platform);

        // With the fallback on, nothing locks.
        pools.replace(vec![record("k1", "g")], &[("g".into(), "p".into(), true)]);
        let keys = keys_for(&pools, "g").for_chain(&reg, ["p", "other"]);
        let ((), served) = keys
            .attempt(
                &reg,
                1,
                called("other"),
                || async { Ok::<_, ProviderError>(()) },
                |_| async { Ok(()) },
            )
            .await
            .expect("served");
        assert_eq!(served, Served::Platform);
    }

    #[test]
    fn a_request_reserves_its_dearest_target_the_platform_may_serve() {
        use crate::reserve::{dearest, Estimate};
        let reg = registry(ProviderKind::Openai);
        let pools = TeamPools::default();
        let link = |provider: &str, model: &str| Link {
            provider_name: provider.to_owned(),
            model_id: model.to_owned(),
            escapes: Vec::new(),
            breaker_scope: None,
            retry: None,
            first_token: None,
        };
        let links = [link("p", "cheap"), link("other", "dear")];
        let reserved = |links: &[Link]| {
            let providers = links.iter().map(|l| l.provider_name.as_str());
            let keys = keys_for(&pools, "g").for_chain(&reg, providers);
            dearest(&keys, &reg, links, |i, model| Estimate {
                tokens: [10, 5][i],
                cost: if model == "cheap" { 1.0 } else { 3.0 },
            })
        };
        // No team pool: any target may serve, on the platform's key.
        assert_eq!(
            reserved(&links),
            Estimate {
                tokens: 10,
                cost: 3.0
            }
        );
        // Fallback off: the team's keys serve the first, nobody the second.
        pools.replace(vec![record("k1", "g")], &[]);
        assert!(reserved(&links).cost.abs() < f64::EPSILON);
        assert_eq!(reserved(&links).tokens, 10);
        // Fallback on: the platform may serve either.
        pools.replace(vec![record("k1", "g")], &[("g".into(), "p".into(), true)]);
        assert!((reserved(&links).cost - 3.0).abs() < f64::EPSILON);
        assert!((reserved(&links[..1]).cost - 1.0).abs() < f64::EPSILON);
    }

    #[tokio::test]
    async fn any_team_key_error_without_fallback_locks_later_links() {
        let reg = registry(ProviderKind::Openai);
        let pools = TeamPools::default();
        pools.replace(vec![record("k1", "g")], &[]);
        // No chain given: the dynamic lock alone covers it.
        let keys = keys_for(&pools, "g");
        let err = keys
            .attempt(
                &reg,
                0,
                called("p"),
                || async { Ok::<_, ProviderError>(()) },
                |_| async {
                    Err::<(), _>(ProviderError::Upstream {
                        provider: "p".into(),
                        status: 503,
                        retryable: true,
                        retry_after: None,
                    })
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ProviderError::Upstream { status: 503, .. }));
        let err = keys
            .attempt(
                &reg,
                1,
                called("other"),
                || async { Ok::<_, ProviderError>(()) },
                |_| async { Ok(()) },
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ProviderError::TeamKeysExhausted { .. }));
    }

    #[tokio::test]
    async fn removed_key_is_gone_for_new_requests() {
        let reg = registry(ProviderKind::Openai);
        let pools = TeamPools::default();
        pools.replace(vec![record("k1", "g"), record("k2", "g")], &[]);
        let before = keys_for(&pools, "g");
        pools.remove("g", "p", "k1");
        for _ in 0..3 {
            let ((), served) = keys_for(&pools, "g")
                .attempt(
                    &reg,
                    0,
                    called("p"),
                    || async { Ok::<_, ProviderError>(()) },
                    |_| async { Ok(()) },
                )
                .await
                .expect("served");
            assert_eq!(
                served,
                Served::Team {
                    key_id: "k2".into()
                }
            );
        }
        // A snapshot taken before the delete still holds both keys.
        assert_eq!(before.pool("p").map(|p| p.keys.len()), Some(2));
        pools.remove("g", "p", "k2");
        assert!(!keys_for(&pools, "g").has_usable_pool("p", "p/m"));
        pools.remove("nope", "p", "k2");
    }

    #[test]
    fn debug_never_shows_the_secret() {
        let key = PoolKey::new(
            "k1".into(),
            "label".into(),
            Zeroizing::new("sk-very-secret".into()),
        );
        let dbg = format!("{key:?}");
        assert!(
            !dbg.contains("sk-very-secret") && dbg.contains("<redacted>"),
            "{dbg}"
        );
    }

    #[test]
    fn only_links_with_a_usable_team_pool_get_a_breaker_scope() {
        let reg = registry(ProviderKind::Openai);
        let pools = Arc::new(TeamPools::default());
        pools.replace(vec![record("k1", "g")], &[]);
        let link = |provider: &str| Link {
            provider_name: provider.to_owned(),
            model_id: "m".to_owned(),
            escapes: Vec::new(),
            breaker_scope: None,
            retry: None,
            first_token: None,
        };
        let mut links = vec![link("p"), link("other")];
        keys_for(&pools, "g").scope_links(&reg, &mut links);
        assert_eq!(links[0].breaker_scope.as_deref(), Some("g"));
        assert_eq!(links[1].breaker_scope, None);

        // No group, or another group: platform scope everywhere.
        let mut links = vec![link("p")];
        RequestKeys::new(&pools, None).scope_links(&reg, &mut links);
        assert_eq!(links[0].breaker_scope, None);
        keys_for(&pools, "h").scope_links(&reg, &mut links);
        assert_eq!(links[0].breaker_scope, None);

        // An ineligible kind: the pool is ignored, so is the scope.
        let mut links = vec![link("p")];
        keys_for(&pools, "g").scope_links(&registry(ProviderKind::Vllm), &mut links);
        assert_eq!(links[0].breaker_scope, None);

        // Every key benched: the link runs on the platform key, or refuses.
        if let Some(pool) = pools.group("g").and_then(|g| g.get("p").cloned()) {
            for key in &pool.keys {
                key.rate_limited("m", Some(MAX_RATE_LIMIT_BENCH));
            }
        }
        let mut links = vec![link("p")];
        keys_for(&pools, "g").scope_links(&reg, &mut links);
        assert_eq!(links[0].breaker_scope, None);
    }
}
