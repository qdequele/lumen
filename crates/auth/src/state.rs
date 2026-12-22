//! In-memory key state and request-path admission control (M5 §5.2).
//!
//! Loaded once at boot from the [store](crate::store), then consulted on
//! every request without ever touching the database:
//!
//! * **authentication** - a BLAKE3 hash lookup in a [`DashMap`];
//! * **hard budget** - a compare-and-swap *reservation* of the estimated cost
//!   before the upstream call, adjusted to the real cost afterwards, so
//!   concurrent requests can never overrun the budget between check and debit;
//! * **RPM/TPM quotas** - per-minute windows packed into single atomics
//!   (window minute in the high 32 bits, count in the low 32), bumped with a
//!   CAS loop. The TPM window debits the pre-call estimate and is then settled
//!   to the real token count afterwards (mirroring the budget); a bump made by
//!   a request that a later admission step refuses is rolled back, so a
//!   rejected request consumes no quota.
//!
//! Money is tracked in integer **micro-USD** so the atomics stay exact; the
//! DB speaks USD floats at the edges ([`usd_to_micro`] / [`micro_to_usd`]).
//!
//! When outbound webhooks are configured (ADR 011) each entry also carries the
//! edge-trigger state for its budget signals; detection is a compare on the
//! settle that already happens per request, and delivery is decoupled through
//! a bounded queue (see [`events`](crate::events)).

use crate::billing::{uuid_v7, BillingPolicy, UsageDelta, UsageEvent, UsageUnits};
use crate::events::{BudgetSignals, EventKind, EventScope, SignalCell, SignalState, Subject};
use crate::key::hash_key;
use crate::lab_alerts::{
    lab_account, BudgetAlertState, LabAlert, LabAlertCell, LabAlerts, Team, BUDGET_THRESHOLDS,
};
use crate::store::{FlushRow, GroupRecord, OutboxInsert, VirtualKeyRecord};
use arc_swap::{ArcSwap, ArcSwapOption};
use dashmap::DashMap;
use lumen_core::{BudgetScope, GatewayError, QuotaKind};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

/// Sentinel meaning "no limit" for the atomic limit fields.
const UNLIMITED: i64 = i64::MAX;

/// Most ancestors a group can have (ADR 029): a pool's project group and
/// the top-level group above it. The store never writes a deeper chain; a
/// deeper (or cyclic) one in memory is refused at admission, never walked.
const MAX_ANCESTORS: usize = 2;

/// Alignment of [`KeyEntry`] and [`GroupEntry`], in bytes: the destructive
/// interference size of the target, so no two entries (and no entry and its
/// neighbour's `Arc` refcount) ever share a cache line. 128 on x86_64 (the
/// adjacent-line prefetcher pulls 64-byte lines in pairs) and aarch64 (Apple
/// cores use 128-byte lines), 64 elsewhere; similar to crossbeam's
/// `CachePadded`. Must match the `repr(align)` on both structs, which a unit
/// test pins.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
const CACHE_LINE: usize = 128;
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
const CACHE_LINE: usize = 64;

/// Most refused requests one key logs in a minute.
const MAX_LOGGED_REFUSALS: i64 = 60;

/// Nano-USD in one micro-USD.
const NANO_PER_MICRO: i64 = 1_000;

/// Convert USD to integer micro-USD (rounding to the nearest micro).
#[must_use]
pub fn usd_to_micro(usd: f64) -> i64 {
    clamped(usd * 1_000_000.0)
}

/// Convert USD to integer nano-USD, the unit one request's cost is settled
/// from ([`SettledUsage::cost_nano`]).
#[must_use]
pub fn usd_to_nano(usd: f64) -> i64 {
    clamped(usd * 1_000_000_000.0)
}

/// `amount` rounded to the nearest integer, clamped to the range of an `i64`.
#[allow(clippy::cast_possible_truncation)] // clamped: budgets are far below i64::MAX micros
fn clamped(amount: f64) -> i64 {
    let amount = amount.round();
    if amount >= 9.2e18 {
        i64::MAX
    } else if amount <= -9.2e18 {
        i64::MIN
    } else {
        amount as i64
    }
}

/// Convert integer micro-USD back to USD.
#[must_use]
#[allow(clippy::cast_precision_loss)] // f64 mantissa covers realistic budgets exactly
pub fn micro_to_usd(micro: i64) -> f64 {
    micro as f64 / 1_000_000.0
}

/// Atomically reserve `reserve` micro-USD against `spent`, bounded by
/// `max_bound` ([`UNLIMITED`] = no bound). Check-and-reserve is one atomic
/// step (a CAS loop), so two requests can never both fit into the same
/// remaining budget. Returns `false`, without reserving, when the addition
/// would exceed the bound. Shared by the key budget and the group pool
/// (ADR 009).
///
/// `hard_stop` also refuses a pool already at or past its cap when `reserve`
/// is 0: team-key traffic has no token cost, so without it a pool with no
/// credit left would keep admitting free-looking requests while bandwidth
/// is the only thing that spends.
fn reserve_micro(spent: &AtomicI64, max_bound: i64, reserve: i64, hard_stop: bool) -> bool {
    if max_bound == UNLIMITED {
        spent.fetch_add(reserve, Ordering::SeqCst);
        return true;
    }
    let mut current = spent.load(Ordering::SeqCst);
    loop {
        if current.saturating_add(reserve) > max_bound || (hard_stop && current >= max_bound) {
            return false;
        }
        match spent.compare_exchange_weak(
            current,
            current + reserve,
            Ordering::SeqCst,
            Ordering::SeqCst,
        ) {
            Ok(_) => return true,
            Err(actual) => current = actual,
        }
    }
}

/// The live, request-path view of one budget group (ADR 009): the budget
/// half of a [`KeyEntry`], shared by every member key through an `Arc`.
///
/// Aligned to the cache line (`CACHE_LINE`): every member's request writes `spent_micro`,
/// and groups are allocated back to back at boot, so an unaligned group would
/// false-share with its neighbour.
#[derive(Debug)]
#[cfg_attr(any(target_arch = "x86_64", target_arch = "aarch64"), repr(align(128)))]
#[cfg_attr(
    not(any(target_arch = "x86_64", target_arch = "aarch64")),
    repr(align(64))
)]
pub struct GroupEntry {
    id: String,
    /// Human-readable label, carried so a webhook payload can name the pool
    /// without a database read. Swappable: an admin PATCH can rename it.
    name: ArcSwap<String>,
    /// Shared hard budget in micro-USD; [`UNLIMITED`] = none.
    budget_max_micro: AtomicI64,
    /// Committed + currently-reserved pool spend in micro-USD.
    spent_micro: AtomicI64,
    /// Committed pool spend alone, in micro-USD: what a flush persists
    /// (ADR 030). Written on settle and on a bandwidth charge, never at
    /// admission.
    committed_micro: AtomicI64,
    /// Pool spend changed since the last flush.
    dirty: AtomicBool,
    /// The live webhook signalling policy, shared with every other entry;
    /// `None` (the default) means no `[webhooks]` block and no detection work.
    signals: Arc<SignalCell>,
    /// Edge-trigger state for this pool's budget signals (ADR 011).
    signal_state: SignalState,
    /// The live Lab alert sink (ADR 015 amendment 2026-11-20), shared with
    /// every entry; `None` outside Lab mode.
    lab: Arc<LabAlertCell>,
    /// Edge-trigger state of this pool's Lab budget alerts. Separate from the
    /// webhook state: its thresholds are fixed and it is restored at boot.
    lab_state: SignalState,
    /// The control-plane account this pool is the lease of (ADR 015); swapped
    /// by admin PATCH. `None` = the pool's keys are never billed.
    account_ref: ArcSwapOption<String>,
    /// Bandwidth rate in micro-USD per 10^9 bytes (Lab-pushed, markup already
    /// divided out); 0 = bandwidth is not charged to the pool.
    bandwidth_micro_per_gb: AtomicI64,
    /// The parent pool's id for a sub-group (ADR 020); `None` for a
    /// top-level group. Never changes.
    parent_id: Option<String>,
    /// The live parent pool, set once it resolves (ADR 020): a read-only
    /// load on the hot path. Empty on a sub-group means the parent is not in
    /// memory yet (an out-of-band DB edit, a reload race); its keys are then
    /// refused, never served unbounded, until a later upsert links it.
    parent: OnceLock<Arc<GroupEntry>>,
    /// The control-plane project of a project group or a pool (ADR 029).
    /// Never changes.
    project_ref: Option<String>,
    /// The in-memory key of the project's virtual models (ADR 029),
    /// `<account>/<project>`, built once so the request path never formats
    /// it. `None` outside a project.
    models_scope: Option<Arc<String>>,
}

impl GroupEntry {
    fn from_record(record: &GroupRecord, signals: Arc<SignalCell>, lab: Arc<LabAlertCell>) -> Self {
        Self {
            lab,
            lab_state: SignalState::default(),
            parent_id: record.parent_id.clone(),
            parent: OnceLock::new(),
            project_ref: record.project_ref.clone(),
            models_scope: record
                .account_ref
                .as_deref()
                .zip(record.project_ref.as_deref())
                .map(|(account, project)| {
                    Arc::new(crate::store::virtual_models_scope(account, project))
                }),
            id: record.id.clone(),
            name: ArcSwap::from_pointee(record.name.clone()),
            budget_max_micro: AtomicI64::new(record.budget_max.map_or(UNLIMITED, usd_to_micro)),
            spent_micro: AtomicI64::new(usd_to_micro(record.budget_spent)),
            committed_micro: AtomicI64::new(usd_to_micro(record.budget_spent)),
            dirty: AtomicBool::new(false),
            signals,
            signal_state: SignalState::default(),
            account_ref: ArcSwapOption::from(record.account_ref.clone().map(Arc::new)),
            bandwidth_micro_per_gb: AtomicI64::new(record.bandwidth_micro_usd_per_gb.max(0)),
        }
    }

    /// Overwrite the adjustable fields from an (admin-updated) record. The
    /// accrued pool spend is deliberately NOT overwritten - memory is the
    /// source of truth for spend after boot, exactly like keys.
    fn apply_limits(&self, record: &GroupRecord) {
        self.name.store(Arc::new(record.name.clone()));
        let cap = record.budget_max.map_or(UNLIMITED, usd_to_micro);
        let previous_cap = self.budget_max_micro.swap(cap, Ordering::SeqCst);
        self.account_ref
            .store(record.account_ref.clone().map(Arc::new));
        self.bandwidth_micro_per_gb
            .store(record.bandwidth_micro_usd_per_gb.max(0), Ordering::SeqCst);
        // A changed cap starts a new budget epoch (ADR 011 §1). An unchanged
        // one does not: a hot reload re-applies every record, and re-arming
        // there would let in-flight reservations move the signal state.
        if previous_cap != cap {
            self.rearm_signals();
        }
    }

    /// Atomically raise the pool's cap by `amount_micro` (admin grant). A
    /// capless (unlimited) pool stays unlimited - see [`grant_cap`].
    fn grant(&self, amount_micro: i64) {
        grant_cap(&self.budget_max_micro, amount_micro);
        self.rearm_signals();
    }

    /// Run `f` with this pool's live signalling policy and event subject, or
    /// do nothing when webhooks are off. The name and budget numbers are read
    /// under one snapshot so an event can never mix a stale name with fresh
    /// figures.
    fn with_signals(&self, f: impl FnOnce(&BudgetSignals, &SignalState, &Subject<'_>)) {
        // Borrowed guard, not `load_full`: see `KeyEntry::with_signals`.
        let guard = self.signals.load();
        let Some(signals) = guard.as_ref() else {
            return;
        };
        let name = self.name.load();
        let max = self.budget_max_micro.load(Ordering::SeqCst);
        let subject = Subject {
            scope: EventScope::Group,
            id: &self.id,
            name: name.as_str(),
            max_micro: (max != UNLIMITED).then_some(max),
            spent_micro: self.spent_micro.load(Ordering::SeqCst),
        };
        f(signals, &self.signal_state, &subject);
    }

    /// Re-arm the pool's budget signals against a changed cap. Only lowers
    /// the fired-threshold count; see [`SignalState::rearm`].
    fn rearm_signals(&self) {
        self.with_signals(|signals, state, subject| {
            state.rearm(signals.thresholds(), subject);
        });
        self.with_lab(|_, state, subject| state.rearm(&BUDGET_THRESHOLDS, subject));
    }

    /// Arm the pool's budget signals against current spend for a newly
    /// installed policy; see [`SignalState::arm_to_current`].
    fn arm_signals(&self) {
        self.with_signals(|signals, state, subject| {
            state.arm_to_current(signals.thresholds(), subject);
        });
    }

    /// Run `f` with the Lab alert sink, this pool's Lab state and its
    /// subject; nothing outside Lab mode. Only a group with a parent (a
    /// sub-group, a project group or a pool, ADR 029) is ever a Lab budget
    /// subject: a top-level group is a team's lease (the Lab tracks credits)
    /// or not a team at all.
    fn with_lab(&self, f: impl FnOnce(&LabAlerts, &SignalState, &Subject<'_>)) {
        if self.parent_id.is_none() {
            return;
        }
        let guard = self.lab.load();
        let Some(alerts) = guard.as_ref() else {
            return;
        };
        let name = self.name.load();
        let max = self.budget_max_micro.load(Ordering::SeqCst);
        let subject = Subject {
            scope: EventScope::Group,
            id: &self.id,
            name: name.as_str(),
            max_micro: (max != UNLIMITED).then_some(max),
            spent_micro: self.spent_micro.load(Ordering::SeqCst),
        };
        f(alerts, &self.lab_state, &subject);
    }

    /// The Lab team of a sub-group: its top-level lease's account, and its
    /// project when it is a project group or one of its pools (ADR 029).
    fn lab_team(&self) -> Option<Team> {
        let root = self.ancestors().last()?;
        let account = root.account_ref.load();
        Some(Team {
            account_id: lab_account(account.as_deref().map(String::as_str))?,
            api_key_id: None,
            project_id: self.project_ref.clone(),
        })
    }

    /// Lab `budget.threshold` detection on a settle (groups with a parent
    /// only).
    fn lab_on_settle(&self) {
        // An uncapped pool has no threshold: skip the subject snapshot.
        if self.budget_max_micro.load(Ordering::Relaxed) == UNLIMITED {
            return;
        }
        self.with_lab(|alerts, state, subject| {
            lab_settle(alerts, state, subject, || self.lab_team());
        });
    }

    /// Lab `budget.exhausted` detection on a refusal (groups with a parent
    /// only).
    fn lab_on_refusal(&self) {
        self.with_lab(|alerts, state, subject| {
            lab_refusal(alerts, state, subject, || self.lab_team());
        });
    }

    /// Arm the Lab state for a newly installed sink or a new entry: restored
    /// from `stored` when it was recorded under the current cap, else armed
    /// against current spend (see [`SignalState::arm_to_current`]).
    fn arm_lab(&self, stored: Option<&BudgetAlertState>) {
        self.with_lab(|_, state, subject| arm_lab_state(state, subject, stored));
    }

    /// The group's opaque id (the `budget_groups.id` column).
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Current pool spend (committed + reserved) in micro-USD.
    #[must_use]
    pub fn spent_micro(&self) -> i64 {
        self.spent_micro.load(Ordering::SeqCst)
    }

    /// The pool cap in micro-USD; `None` = unlimited.
    #[must_use]
    pub fn budget_max_micro(&self) -> Option<i64> {
        let max = self.budget_max_micro.load(Ordering::SeqCst);
        (max != UNLIMITED).then_some(max)
    }

    /// The live parent pool of a sub-group (ADR 020); `None` for a
    /// top-level group or a sub-group whose parent is missing.
    #[must_use]
    pub fn parent(&self) -> Option<&Arc<GroupEntry>> {
        self.parent.get()
    }

    /// A sub-group whose parent is not linked yet: admission fails closed.
    fn parent_unresolved(&self) -> bool {
        self.parent_id.is_some() && self.parent.get().is_none()
    }

    /// Reserve `reserve` micro-USD on every ancestor of this group, nearest
    /// first (ADR 020, ADR 029). On a refusal, every ancestor reservation
    /// made so far is given back (the caller unwinds the group and the key)
    /// and the error says which level refused: [`BudgetScope::ProjectGroup`]
    /// for a middle group, [`BudgetScope::ParentGroup`] for the top-level
    /// one. A missing parent or a chain deeper than three levels fails
    /// closed as an internal error. Allocation-free on the success path.
    fn reserve_ancestors(&self, reserve: i64) -> Result<(), GatewayError> {
        let mut reserved: [Option<&Arc<GroupEntry>>; MAX_ANCESTORS] = [None; MAX_ANCESTORS];
        let mut node: &GroupEntry = self;
        let mut hops = 0;
        let refusal = loop {
            let Some(parent) = node.parent() else {
                if node.parent_unresolved() {
                    // Fail closed, as an internal error: the team is not out
                    // of budget, the gateway cannot see the pool that bounds
                    // it.
                    break GatewayError::Internal(format!(
                        "budget group '{}' has no live parent group",
                        node.id
                    ));
                }
                return Ok(());
            };
            if hops == MAX_ANCESTORS {
                // Only an out-of-band edit (or a cycle) gets here: never
                // walk further, never serve it.
                break GatewayError::Internal(format!(
                    "budget group '{}' is nested deeper than three levels",
                    self.id
                ));
            }
            let parent_max = parent.budget_max_micro.load(Ordering::SeqCst);
            if !reserve_micro(&parent.spent_micro, parent_max, reserve, true) {
                parent.with_signals(|signals, state, subject| {
                    state.on_refusal(signals, subject);
                });
                // A project group's own budget; never the lease (its
                // `with_lab` is a no-op: the Lab tracks its credits itself).
                parent.lab_on_refusal();
                break GatewayError::BudgetExceeded {
                    scope: if parent.parent_id.is_none() {
                        BudgetScope::ParentGroup
                    } else {
                        BudgetScope::ProjectGroup
                    },
                };
            }
            parent.dirty.store(true, Ordering::SeqCst);
            reserved[hops] = Some(parent);
            hops += 1;
            node = parent;
        };
        // Leave every refunded ancestor dirty, as `Reservation::drop` does.
        for ancestor in reserved.iter().flatten() {
            ancestor.spent_micro.fetch_sub(reserve, Ordering::SeqCst);
            ancestor.dirty.store(true, Ordering::SeqCst);
        }
        Err(refusal)
    }

    /// The live ancestors of this group, nearest first (ADR 029): its
    /// parent, then the parent's parent. Bounded by [`MAX_ANCESTORS`] and
    /// allocation-free; stops at the first link that is not set.
    pub fn ancestors(&self) -> impl Iterator<Item = &Arc<GroupEntry>> {
        std::iter::successors(self.parent(), |group: &&Arc<GroupEntry>| {
            let group: &Arc<GroupEntry> = group;
            group.parent()
        })
        .take(MAX_ANCESTORS)
    }

    /// The top-level group billing and the bandwidth rate resolve through
    /// (ADR 020, ADR 029): the last ancestor, else the group itself.
    #[must_use]
    pub fn billing_root(self: &Arc<Self>) -> &Arc<Self> {
        self.ancestors().last().unwrap_or(self)
    }

    /// The group team provider keys (BYOK) resolve through (ADR 029): the
    /// project group when this group carries a `project_ref` (itself, or
    /// the parent of a pool), else the top-level group.
    #[must_use]
    pub fn provider_group(self: &Arc<Self>) -> &Arc<Self> {
        if self.project_ref.is_none() {
            return self.billing_root();
        }
        match self.parent() {
            // A pool: its parent is the project group.
            Some(parent) if parent.parent_id.is_some() => parent,
            _ => self,
        }
    }

    /// The control-plane project of this group (ADR 029), if any.
    #[must_use]
    pub fn project_ref(&self) -> Option<&str> {
        self.project_ref.as_deref()
    }
}

/// The live, request-path view of one virtual key.
///
/// Aligned to the cache line (`CACHE_LINE`): every request writes this entry's atomics
/// (`spent_micro`, the quota windows, `dirty`, the settled-cost counters) and
/// its `Arc` refcount, and keys are allocated back to back at boot. Without
/// the alignment, neighbouring tenants false-share and admit+settle on
/// distinct keys ran 2.5x slower in parallel than on one thread
/// (`admit_settle_neighbour_keys_parallel` bench, 2026-10). The cost
/// is padding: a few hundred bytes per key, not per request.
#[derive(Debug)]
#[cfg_attr(any(target_arch = "x86_64", target_arch = "aarch64"), repr(align(128)))]
#[cfg_attr(
    not(any(target_arch = "x86_64", target_arch = "aarch64")),
    repr(align(64))
)]
pub struct KeyEntry {
    id: String,
    /// The budget group this key draws from (ADR 009); lock-free load on
    /// the hot path, swapped by admin membership changes. The `Arc` is
    /// shared with [`AuthState::groups`], so a group budget patch is
    /// visible to every member instantly.
    group: ArcSwapOption<GroupEntry>,
    /// Hard budget in micro-USD; [`UNLIMITED`] = none.
    budget_max_micro: AtomicI64,
    /// Committed + currently-reserved spend in micro-USD.
    spent_micro: AtomicI64,
    /// Committed spend alone, in micro-USD: what a flush persists (ADR 030).
    /// Written on settle and on a bandwidth charge, never at admission.
    committed_micro: AtomicI64,
    /// Requests per minute; [`UNLIMITED`] = none.
    rpm_limit: AtomicI64,
    /// Tokens per minute; [`UNLIMITED`] = none.
    tpm_limit: AtomicI64,
    /// Unix-seconds expiry; [`UNLIMITED`] = never.
    expires_at: AtomicI64,
    disabled: AtomicBool,
    /// Packed quota windows: minute in the high 32 bits, count in the low 32.
    rpm_window: AtomicU64,
    tpm_window: AtomicU64,
    /// Refusals logged this minute; see [`log_refusal`](Self::log_refusal).
    refusal_window: AtomicU64,
    /// Spend changed since the last flush.
    dirty: AtomicBool,
    /// Human-readable label, carried so a webhook payload can name the key
    /// without a database read. Swappable: an admin PATCH can rename it.
    name: ArcSwap<String>,
    /// The live webhook signalling policy, shared with every other entry;
    /// `None` (the default) means no `[webhooks]` block and no detection work.
    signals: Arc<SignalCell>,
    /// Edge-trigger state for this key's budget signals (ADR 011).
    signal_state: SignalState,
    /// The live Lab alert sink (ADR 015 amendment 2026-11-20), shared with
    /// every entry; `None` outside Lab mode.
    lab: Arc<LabAlertCell>,
    /// Edge-trigger state of this key's Lab budget alerts (see
    /// [`GroupEntry`]'s).
    lab_state: SignalState,
    /// Control-plane key reference (ADR 015), reported as `api_key_id`.
    external_ref: ArcSwapOption<String>,
    /// Cumulative settled real cost in micro-USD; the billing source
    /// (ADR 015). Unlike `spent_micro` it never includes in-flight
    /// reservations and never decreases. Starts equal to the watermark at boot
    /// (both mean "billed through here").
    settled_micro: AtomicI64,
    /// The fraction of a micro-USD the settled costs leave over, in nano-USD
    /// (0 to 999). Starts at half a micro-USD, so the running total is the
    /// exact one rounded to the nearest. Memory only: a restart loses less
    /// than one micro-USD per key.
    carry_nano: AtomicI64,
    /// Billing watermark, micro-USD (ADR 015): the settled cost already
    /// reported. Read and written by the flush only.
    billed_micro: AtomicI64,
    /// Unix ms of the last flush that billed this key (boot time initially).
    last_billed_ms: AtomicI64,
    /// Settled requests since the last billed flush (informational units).
    requests: AtomicI64,
    /// Input tokens settled since the last billed flush (informational units).
    tokens_in: AtomicI64,
    /// Output tokens settled since the last billed flush.
    tokens_out: AtomicI64,
    /// Tokens of locally estimated requests since the last billed flush.
    tokens_estimated: AtomicI64,
    /// Request body bytes since the last billed flush.
    bytes_in: AtomicI64,
    /// Response body bytes since the last billed flush.
    bytes_out: AtomicI64,
    /// Input tokens of team-key (BYOK) requests since the last billed flush.
    byok_tokens_in: AtomicI64,
    /// Output tokens of team-key (BYOK) requests since the last billed flush.
    byok_tokens_out: AtomicI64,
}

// Compile-time guard: the `repr(align)` attributes above must match
// `CACHE_LINE`, or neighbouring entries could share a cache line again.
const _: () = assert!(std::mem::align_of::<KeyEntry>() == CACHE_LINE);
const _: () = assert!(std::mem::align_of::<GroupEntry>() == CACHE_LINE);

impl KeyEntry {
    fn from_record(
        record: &VirtualKeyRecord,
        signals: Arc<SignalCell>,
        lab: Arc<LabAlertCell>,
    ) -> Self {
        let entry = Self {
            lab,
            lab_state: SignalState::default(),
            id: record.id.clone(),
            group: ArcSwapOption::empty(),
            budget_max_micro: AtomicI64::new(UNLIMITED),
            spent_micro: AtomicI64::new(usd_to_micro(record.budget_spent)),
            committed_micro: AtomicI64::new(usd_to_micro(record.budget_spent)),
            rpm_limit: AtomicI64::new(UNLIMITED),
            tpm_limit: AtomicI64::new(UNLIMITED),
            expires_at: AtomicI64::new(UNLIMITED),
            disabled: AtomicBool::new(record.disabled),
            rpm_window: AtomicU64::new(0),
            tpm_window: AtomicU64::new(0),
            refusal_window: AtomicU64::new(0),
            dirty: AtomicBool::new(false),
            name: ArcSwap::from_pointee(record.name.clone()),
            signals,
            signal_state: SignalState::default(),
            external_ref: ArcSwapOption::from(record.external_ref.clone().map(Arc::new)),
            settled_micro: AtomicI64::new(record.billed_micro),
            carry_nano: AtomicI64::new(NANO_PER_MICRO / 2),
            billed_micro: AtomicI64::new(record.billed_micro),
            last_billed_ms: AtomicI64::new(crate::now_unix_ms()),
            requests: AtomicI64::new(0),
            tokens_in: AtomicI64::new(0),
            tokens_out: AtomicI64::new(0),
            tokens_estimated: AtomicI64::new(0),
            bytes_in: AtomicI64::new(0),
            bytes_out: AtomicI64::new(0),
            byok_tokens_in: AtomicI64::new(0),
            byok_tokens_out: AtomicI64::new(0),
        };
        entry.apply_limits(record);
        entry
    }

    /// The whole micro-USD to settle for a cost of `nano`, leaving the
    /// fraction for the next request. Lock-free: concurrent settles each take
    /// their own share of the running total.
    fn whole_micro(&self, nano: i64) -> i64 {
        let nano = nano.max(0);
        let (whole, fraction) = (nano / NANO_PER_MICRO, nano % NANO_PER_MICRO);
        if fraction == 0 {
            return whole;
        }
        let mut carry = self.carry_nano.load(Ordering::Relaxed);
        loop {
            let sum = carry + fraction;
            match self.carry_nano.compare_exchange_weak(
                carry,
                sum % NANO_PER_MICRO,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return whole + sum / NANO_PER_MICRO,
                Err(actual) => carry = actual,
            }
        }
    }

    /// Swap the live group this key draws from (admin membership change /
    /// boot resolve). The pointer is resolved by [`AuthState`], never here:
    /// the entry knows only the group it enforces against.
    fn set_group(&self, group: Option<Arc<GroupEntry>>) {
        self.group.store(group);
    }

    /// The id of the budget group this key currently draws from, if any -
    /// a snapshot for usage attribution at accounting begin.
    #[must_use]
    pub fn group_id(&self) -> Option<String> {
        self.group.load().as_ref().map(|g| g.id.clone())
    }

    /// The Lab account this key belongs to: the `account_ref` of its group's
    /// billing root (ADR 015, ADR 020), or `None` for a key without a group
    /// or a group without an account. Lock-free; read on the request path to
    /// resolve the account's own virtual models (ADR 022).
    #[must_use]
    pub fn account_ref(&self) -> Option<Arc<String>> {
        self.group
            .load()
            .as_ref()
            .and_then(|g| g.billing_root().account_ref.load_full())
    }

    /// The id of the top-level group this key's group resolves to (ADR 020):
    /// the last ancestor when the key is in a sub-group, else its own group.
    #[must_use]
    pub fn root_group_id(&self) -> Option<String> {
        self.group
            .load()
            .as_ref()
            .map(|g| g.billing_root().id.clone())
    }

    /// The id of the group this key's team provider keys (BYOK) are looked
    /// up by (ADR 029): its project group when the key is in a project, else
    /// its top-level group.
    #[must_use]
    pub fn provider_group_id(&self) -> Option<String> {
        self.group
            .load()
            .as_ref()
            .map(|g| g.provider_group().id.clone())
    }

    /// The in-memory key of the virtual models this key resolves (ADR 022,
    /// ADR 029): its project's (`<account>/<project>`) when its group carries
    /// a `project_ref`, else its account's. `None` for a key with no group
    /// or no account. Lock-free and allocation-free (an `Arc` clone).
    #[must_use]
    pub fn virtual_models_scope(&self) -> Option<Arc<String>> {
        let group = self.group.load();
        let group = group.as_ref()?;
        if group.project_ref.is_some() {
            return group.models_scope.clone();
        }
        group.billing_root().account_ref.load_full()
    }

    /// Overwrite the adjustable fields from an (admin-updated) record. The
    /// accrued spend is deliberately NOT overwritten - memory is the source
    /// of truth for spend after boot.
    fn apply_limits(&self, record: &VirtualKeyRecord) {
        self.name.store(Arc::new(record.name.clone()));
        let cap = record.budget_max.map_or(UNLIMITED, usd_to_micro);
        let previous_cap = self.budget_max_micro.swap(cap, Ordering::SeqCst);
        self.rpm_limit
            .store(record.rpm_limit.unwrap_or(UNLIMITED), Ordering::SeqCst);
        self.tpm_limit
            .store(record.tpm_limit.unwrap_or(UNLIMITED), Ordering::SeqCst);
        self.expires_at
            .store(record.expires_at.unwrap_or(UNLIMITED), Ordering::SeqCst);
        self.disabled.store(record.disabled, Ordering::SeqCst);
        // The billing watermark is NOT overwritten, like spend.
        self.external_ref
            .store(record.external_ref.clone().map(Arc::new));
        // A changed cap starts a new budget epoch (ADR 011 §1). An unchanged
        // one does not: a hot reload re-applies every record, and re-arming
        // there would let in-flight reservations move the signal state.
        if previous_cap != cap {
            self.rearm_signals();
        }
    }

    /// The key's opaque id (the `virtual_keys.id` column).
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Current spend (committed + reserved) in micro-USD.
    #[must_use]
    pub fn spent_micro(&self) -> i64 {
        self.spent_micro.load(Ordering::SeqCst)
    }

    /// Whether the key is currently disabled. Read by the admin API to
    /// edge-trigger the `key.disabled` webhook: a PATCH that leaves an
    /// already-disabled key disabled is not a state change and must not
    /// re-notify the billing backend (ADR 011 §1).
    #[must_use]
    pub fn is_disabled(&self) -> bool {
        self.disabled.load(Ordering::SeqCst)
    }

    /// Atomically raise the key's cap by `amount_micro` (admin grant). A
    /// capless (unlimited) key stays capless - see [`grant_cap`].
    fn grant(&self, amount_micro: i64) {
        grant_cap(&self.budget_max_micro, amount_micro);
        self.rearm_signals();
    }

    /// Run `f` with this key's live signalling policy and event subject, or do
    /// nothing when webhooks are off (one pointer load on the settle path).
    /// The name and budget numbers are read under one snapshot so an event can
    /// never mix a stale name with fresh figures.
    fn with_signals(&self, f: impl FnOnce(&BudgetSignals, &SignalState, &Subject<'_>)) {
        // `load` (a borrowed guard), not `load_full`: the common case is that
        // webhooks are off, and even when they are on there is no reason to
        // bump a refcount for a value used entirely within this call.
        let guard = self.signals.load();
        let Some(signals) = guard.as_ref() else {
            return;
        };
        let name = self.name.load();
        let max = self.budget_max_micro.load(Ordering::SeqCst);
        let subject = Subject {
            scope: EventScope::Key,
            id: &self.id,
            name: name.as_str(),
            max_micro: (max != UNLIMITED).then_some(max),
            spent_micro: self.spent_micro.load(Ordering::SeqCst),
        };
        f(signals, &self.signal_state, &subject);
    }

    /// Re-arm the key's budget signals against a changed cap. Only lowers
    /// the fired-threshold count; see [`SignalState::rearm`].
    fn rearm_signals(&self) {
        self.with_signals(|signals, state, subject| {
            state.rearm(signals.thresholds(), subject);
        });
        self.with_lab(|_, state, subject| state.rearm(&BUDGET_THRESHOLDS, subject));
    }

    /// Arm the key's budget signals against current spend for a newly
    /// installed policy; see [`SignalState::arm_to_current`].
    fn arm_signals(&self) {
        self.with_signals(|signals, state, subject| {
            state.arm_to_current(signals.thresholds(), subject);
        });
    }

    /// Run `f` with the Lab alert sink, this key's Lab state and its
    /// subject; nothing outside Lab mode.
    fn with_lab(&self, f: impl FnOnce(&LabAlerts, &SignalState, &Subject<'_>)) {
        let guard = self.lab.load();
        let Some(alerts) = guard.as_ref() else {
            return;
        };
        let name = self.name.load();
        let max = self.budget_max_micro.load(Ordering::SeqCst);
        let subject = Subject {
            scope: EventScope::Key,
            id: &self.id,
            name: name.as_str(),
            max_micro: (max != UNLIMITED).then_some(max),
            spent_micro: self.spent_micro.load(Ordering::SeqCst),
        };
        f(alerts, &self.lab_state, &subject);
    }

    /// The Lab team of this key: the account of its group's top-level group
    /// (the lease), when that is a Lab account, and the project of its group
    /// when the key is in a project group or one of its pools (ADR 029).
    fn lab_team(&self) -> Option<Team> {
        let group = self.group.load_full()?;
        let account = group.billing_root().account_ref.load_full()?;
        Some(Team {
            account_id: lab_account(Some(account.as_str()))?,
            api_key_id: self.external_ref.load_full().map(|r| r.as_str().to_owned()),
            project_id: group.project_ref.clone(),
        })
    }

    /// The live Lab alert sink and this key's Lab account, for alerts raised
    /// outside the budget (a team provider key changing status). `None`
    /// outside Lab mode or for a key that is not a Lab team's.
    #[must_use]
    pub fn lab_alerts(&self) -> Option<(Arc<LabAlerts>, String)> {
        let alerts = self.lab.load_full()?;
        let account = lab_account(self.account_ref().as_deref().map(String::as_str))?;
        Some((alerts, account))
    }

    /// Lab `budget.threshold` detection on a settle.
    fn lab_on_settle(&self) {
        // An uncapped key has no threshold: skip the subject snapshot.
        if self.budget_max_micro.load(Ordering::Relaxed) == UNLIMITED {
            return;
        }
        self.with_lab(|alerts, state, subject| {
            lab_settle(alerts, state, subject, || self.lab_team());
        });
    }

    /// Lab `budget.exhausted` detection on a refusal of the key's budget.
    fn lab_on_refusal(&self) {
        self.with_lab(|alerts, state, subject| {
            lab_refusal(alerts, state, subject, || self.lab_team());
        });
    }

    /// See [`GroupEntry`]'s `arm_lab`.
    fn arm_lab(&self, stored: Option<&BudgetAlertState>) {
        self.with_lab(|_, state, subject| arm_lab_state(state, subject, stored));
    }

    /// Emit one administrative lifecycle event (`key.disabled` / `key.rotated`
    /// / `key.deleted`) for this key. A no-op when webhooks are off or the
    /// kind is not enabled; the caller decides when the state change happened,
    /// since each admin action IS the edge (ADR 011 §1).
    pub fn signal_lifecycle(&self, kind: EventKind) {
        self.with_signals(|signals, _, subject| signals.emit(kind, subject));
    }

    fn usable(&self, now: i64) -> bool {
        !self.disabled.load(Ordering::SeqCst) && now < self.expires_at.load(Ordering::SeqCst)
    }

    /// Whether one more request refused at admission gets its own usage-log
    /// row: the first [`MAX_LOGGED_REFUSALS`] of the minute do. A refusal
    /// costs its sender nothing, and every key shares the log. Lock-free.
    #[must_use]
    pub fn log_refusal(&self, now: i64) -> bool {
        let minute = now.div_euclid(60);
        bump_window(&self.refusal_window, minute, MAX_LOGGED_REFUSALS, 1)
    }

    /// Admit one request: bump the RPM and TPM windows, then atomically
    /// reserve the estimated cost against the key's hard budget and, when
    /// the key belongs to a budget group (ADR 009), against the group's
    /// shared pool. When a later admission step refuses (TPM after RPM, the
    /// key budget after both, or the group pool after all three), the
    /// earlier bumps and reservations are rolled back so a rejected request
    /// consumes no quota and never reserves budget.
    ///
    /// The TPM window is debited with the pre-call **estimate**;
    /// [`Reservation::settle`] later adjusts it to the real token count, and
    /// dropping the reservation unsettled refunds the estimate (the call never
    /// happened).
    ///
    /// # Errors
    ///
    /// [`GatewayError::QuotaExceeded`] (429),
    /// [`GatewayError::InvalidRequest`] (400) when the estimate alone is over
    /// the key's whole tokens-per-minute limit, or
    /// [`GatewayError::BudgetExceeded`] (402) - all decided in memory,
    /// *before* any upstream call.
    pub fn admit(
        self: &Arc<Self>,
        now: i64,
        estimated_tokens: i64,
        estimated_cost_micro: i64,
    ) -> Result<Reservation, GatewayError> {
        let minute = now.div_euclid(60);
        let retry_after = || Some(Duration::from_secs(window_remaining_secs(now)));

        let rpm = self.rpm_limit.load(Ordering::SeqCst);
        let rpm_tracked = rpm != UNLIMITED;
        if rpm_tracked && !bump_window(&self.rpm_window, minute, rpm, 1) {
            return Err(GatewayError::QuotaExceeded {
                quota: QuotaKind::Rpm,
                retry_after: retry_after(),
            });
        }

        let tpm = self.tpm_limit.load(Ordering::SeqCst);
        let tpm_tracked = tpm != UNLIMITED;
        let tpm_debit = estimated_tokens.max(0);
        if tpm_tracked && !bump_window(&self.tpm_window, minute, tpm, tpm_debit) {
            // A rejected request must not burn a request slot: roll back the
            // RPM bump we just made.
            if rpm_tracked {
                adjust_window(&self.rpm_window, minute, -1);
            }
            // Larger than the whole limit: no wait lets it through, so it is
            // not a rate-limit error a client would retry.
            if tpm_debit > tpm {
                return Err(GatewayError::InvalidRequest(format!(
                    "this request is estimated at {tpm_debit} tokens (input plus the output \
                     reserved for it), over this key's limit of {tpm} tokens per minute; \
                     shorten it, lower `max_tokens`, or raise the key's `tpm_limit`"
                )));
            }
            return Err(GatewayError::QuotaExceeded {
                quota: QuotaKind::Tpm,
                retry_after: retry_after(),
            });
        }

        let reserve = estimated_cost_micro.max(0);
        let unwind_windows = |entry: &Self| {
            // Refused after the quota bumps: unwind them so a budget
            // rejection does not also consume the caller's quota (ADR 007).
            if rpm_tracked {
                adjust_window(&entry.rpm_window, minute, -1);
            }
            if tpm_tracked {
                adjust_window(&entry.tpm_window, minute, -tpm_debit);
            }
        };
        let key_max = self.budget_max_micro.load(Ordering::SeqCst);
        if !reserve_micro(&self.spent_micro, key_max, reserve, false) {
            unwind_windows(self);
            // First LM-4001 since this key last had headroom: signal the
            // billing backend (ADR 011 §1). Edge-triggered, so a key that
            // keeps being refused does not flood the queue.
            self.with_signals(|signals, state, subject| state.on_refusal(signals, subject));
            self.lab_on_refusal();
            return Err(GatewayError::BudgetExceeded {
                scope: BudgetScope::Key,
            });
        }

        // Group pool last (ADR 009): a refusal here unwinds everything the
        // earlier steps took, key-budget reservation included. Between that
        // reservation and this unwind a concurrent request may observe the
        // key's spend transiently inflated and get refused - conservative,
        // never an overrun.
        let group = self.group.load_full();
        if let Some(group) = &group {
            let group_max = group.budget_max_micro.load(Ordering::SeqCst);
            if !reserve_micro(&group.spent_micro, group_max, reserve, true) {
                self.spent_micro.fetch_sub(reserve, Ordering::SeqCst);
                // The refund is a spend change too: a flush may have drained
                // the transiently inflated value between the reserve and this
                // unwind, so leave the entry dirty for the next flush to
                // correct (mirrors `Reservation::drop`).
                self.dirty.store(true, Ordering::SeqCst);
                unwind_windows(self);
                group.with_signals(|signals, state, subject| state.on_refusal(signals, subject));
                // A sub-group's own budget (never the lease: its refusal
                // below is the Lab's credits, which the Lab tracks itself).
                group.lab_on_refusal();
                return Err(GatewayError::BudgetExceeded {
                    scope: BudgetScope::Group,
                });
            }
            group.dirty.store(true, Ordering::SeqCst);

            // The ancestors last, nearest first (ADR 020, ADR 029): the
            // top-level group always binds, so a sub-group's or a project's
            // own cap can only narrow what its keys spend.
            let refusal = group.reserve_ancestors(reserve).err();
            if let Some(error) = refusal {
                // Same reason as the group unwind above: leave all dirty.
                group.spent_micro.fetch_sub(reserve, Ordering::SeqCst);
                group.dirty.store(true, Ordering::SeqCst);
                self.spent_micro.fetch_sub(reserve, Ordering::SeqCst);
                self.dirty.store(true, Ordering::SeqCst);
                unwind_windows(self);
                return Err(error);
            }
        }
        self.dirty.store(true, Ordering::SeqCst);

        Ok(Reservation {
            entry: Arc::clone(self),
            group,
            reserved_micro: reserve,
            tpm_debit: tpm_tracked.then_some(tpm_debit),
            minute,
            settled: false,
        })
    }
}

/// A budget (and TPM) reservation held for the duration of one upstream call.
///
/// [`settle`](Self::settle) replaces the reserved estimate with the real cost
/// and real token count. Dropping without settling refunds the **budget**
/// reservation (nothing was sent, or the upstream refused the call; an
/// abandoned call is settled or [charged](Self::charge) first, ADR 030) but
/// deliberately keeps the **TPM** debit: the tokens-per-minute window is a
/// rate limiter, and a request that hit the gateway counts even when the
/// upstream call then failed. Only a successful [`settle`](Self::settle),
/// which knows the real token count, adjusts the TPM window.
#[derive(Debug)]
pub struct Reservation {
    entry: Arc<KeyEntry>,
    /// The group pool the reservation was ALSO made against, captured at
    /// admission (ADR 009): a key moved to another group mid-flight still
    /// settles against the pool that admitted it.
    group: Option<Arc<GroupEntry>>,
    reserved_micro: i64,
    /// Tokens debited to the TPM window at admit, to settle/refund against the
    /// real usage; `None` when TPM is untracked (no debit was made).
    tpm_debit: Option<i64>,
    /// The minute the debits were made in: a settle/refund only touches the
    /// TPM window while it still belongs to this minute, otherwise the slot
    /// has already rolled over and there is nothing to adjust.
    minute: i64,
    settled: bool,
}

/// What one finished request really used, as `settle_usage` records it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettledUsage {
    /// Real cost in billionths of a dollar ([`usd_to_nano`]). Settled in
    /// whole micro-USD (the billing source); the key carries the fraction over
    /// to its next request.
    pub cost_nano: i64,
    /// Input tokens.
    pub tokens_in: i64,
    /// Output tokens.
    pub tokens_out: i64,
    /// Whether the token counts were a local estimate (ADR 003).
    pub estimated: bool,
    /// `false` when the request was served on a team (BYOK) key: the cost
    /// and tokens are then not platform spend, and only the BYOK token units
    /// are counted.
    pub billable: bool,
}

impl Reservation {
    /// The id of the group pool this reservation was charged against, if
    /// any - the authoritative attribution for the request's usage row: a
    /// concurrent admin membership swap cannot make the row disagree with
    /// the pool that actually admitted it (ADR 009).
    #[must_use]
    pub fn group_id(&self) -> Option<String> {
        self.group.as_ref().map(|g| g.id.clone())
    }

    /// Commit the real cost and token count of the call. The budget releases
    /// any over-reservation (or charges the shortfall), and the TPM window is
    /// adjusted from the pre-call estimate to the real token count. In both
    /// dimensions the real figure wins even past the limit - the *next*
    /// request is the one that gets refused.
    pub fn settle(self, actual_cost_micro: i64, actual_tokens: i64) {
        self.settle_usage(SettledUsage {
            cost_nano: actual_cost_micro.saturating_mul(NANO_PER_MICRO),
            tokens_in: actual_tokens,
            tokens_out: 0,
            estimated: false,
            billable: true,
        });
    }

    /// [`settle`](Self::settle) with the full usage breakdown the billing
    /// units need (ADR 015, platform contract v2).
    pub fn settle_usage(mut self, usage: SettledUsage) {
        let actual_tokens = self.record(usage, self.reserved_micro);
        if let Some(debited) = self.tpm_debit {
            adjust_window(&self.entry.tpm_window, self.minute, actual_tokens - debited);
        }
        // Published to the flush by the dirty store below, like the figures
        // `record` wrote.
        self.entry.requests.fetch_add(1, Ordering::Relaxed);
        self.entry.dirty.store(true, Ordering::SeqCst);
        self.settled = true;

        self.signal();
    }

    /// Charge one upstream attempt that was sent and abandoned (ADR 030),
    /// keeping the reservation for the rest of the request: the cost and the
    /// tokens are committed now, on top of what is reserved. It does not
    /// count a request. A team-key (BYOK) attempt charges nothing.
    pub fn charge(&self, usage: SettledUsage) {
        if !usage.billable {
            return;
        }
        let tokens = self.record(usage, 0);
        if self.tpm_debit.is_some() {
            adjust_window(&self.entry.tpm_window, self.minute, tokens);
        }
        self.entry.dirty.store(true, Ordering::SeqCst);
        self.signal();
    }

    /// Commit `usage` on the key, the pool and its ancestors, releasing
    /// `release_micro` of the reservation; returns the tokens counted. The
    /// caller marks the key dirty afterwards.
    fn record(&self, usage: SettledUsage, release_micro: i64) -> i64 {
        // A team-key request spends nothing from the platform budget.
        let cost = if usage.billable {
            self.entry.whole_micro(usage.cost_nano)
        } else {
            0
        };
        let tokens_in = usage.tokens_in.max(0);
        let tokens_out = usage.tokens_out.max(0);
        let tokens = tokens_in.saturating_add(tokens_out);
        let delta = cost - release_micro;
        self.entry.spent_micro.fetch_add(delta, Ordering::SeqCst);
        self.entry.committed_micro.fetch_add(cost, Ordering::SeqCst);
        if let Some(group) = &self.group {
            // The pool sees the same real cost as the key (ADR 009), and so
            // does every ancestor (ADR 020, ADR 029).
            for level in std::iter::once(group).chain(group.ancestors()) {
                level.spent_micro.fetch_add(delta, Ordering::SeqCst);
                level.committed_micro.fetch_add(cost, Ordering::SeqCst);
                level.dirty.store(true, Ordering::SeqCst);
            }
        }
        // Billing figures (ADR 015): the settled real cost (the billing
        // source) and the informational units, relaxed increments on the
        // entry this settle already touches. They come BEFORE the caller's
        // SeqCst dirty store, which publishes them to the flush's SeqCst swap.
        self.entry.settled_micro.fetch_add(cost, Ordering::Relaxed);
        if usage.billable {
            self.entry.tokens_in.fetch_add(tokens_in, Ordering::Relaxed);
            self.entry
                .tokens_out
                .fetch_add(tokens_out, Ordering::Relaxed);
            if usage.estimated {
                self.entry
                    .tokens_estimated
                    .fetch_add(tokens, Ordering::Relaxed);
            }
        } else {
            self.entry
                .byok_tokens_in
                .fetch_add(tokens_in, Ordering::Relaxed);
            self.entry
                .byok_tokens_out
                .fetch_add(tokens_out, Ordering::Relaxed);
        }
        tokens
    }

    /// Signal the budget thresholds a settle or a charge has just crossed.
    fn signal(&self) {
        // Budget-threshold detection (ADR 011 §2), on the settle that has just
        // moved the spend. Off entirely when no `[webhooks]` block is
        // configured; when it is, a crossing is a compare plus a non-blocking
        // `try_send` - never a network call and never a database write on the
        // request path.
        //
        // Lab alerts (ADR 015 amendment 2026-11-20) are the same compare on
        // their own state, queued in memory for the next flush: every group
        // with a parent (ADR 029), never the top-level lease, whose
        // `with_lab` is a no-op. One walk of the chain serves both.
        self.entry
            .with_signals(|signals, state, subject| state.on_settle(signals, subject));
        self.entry.lab_on_settle();
        if let Some(group) = &self.group {
            for level in std::iter::once(group).chain(group.ancestors()) {
                level.with_signals(|signals, state, subject| state.on_settle(signals, subject));
                level.lab_on_settle();
            }
        }
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if !self.settled {
            // Refund the budgets only: no money was spent. The TPM debit is
            // kept on purpose (see the struct doc) - a request that hit the
            // gateway counts against the rate limit even when it failed.
            self.entry
                .spent_micro
                .fetch_sub(self.reserved_micro, Ordering::SeqCst);
            self.entry.dirty.store(true, Ordering::SeqCst);
            if let Some(group) = &self.group {
                group
                    .spent_micro
                    .fetch_sub(self.reserved_micro, Ordering::SeqCst);
                group.dirty.store(true, Ordering::SeqCst);
                for ancestor in group.ancestors() {
                    ancestor
                        .spent_micro
                        .fetch_sub(self.reserved_micro, Ordering::SeqCst);
                    ancestor.dirty.store(true, Ordering::SeqCst);
                }
            }
        }
    }
}

/// The full in-memory key table: hash → entry for authentication, id → the
/// same entries for admin updates and flushing, plus the budget groups the
/// keys draw from (ADR 009).
#[derive(Debug, Default)]
pub struct AuthState {
    by_hash: DashMap<String, Arc<KeyEntry>>,
    by_id: DashMap<String, Arc<KeyEntry>>,
    groups: DashMap<String, Arc<GroupEntry>>,
    /// The one webhook signalling cell every entry shares (ADR 011). `None`
    /// (the default) = no `[webhooks]` block: entries do no detection work at
    /// all. Installed and swapped through [`set_signals`](Self::set_signals).
    signals: Arc<SignalCell>,
    /// The Lab alert sink every entry shares (ADR 015 amendment 2026-11-20);
    /// `None` outside Lab mode. See [`set_lab_alerts`](Self::set_lab_alerts).
    lab: Arc<LabAlertCell>,
    /// The billing policy (ADR 015); `None` = no `[usage_events]` block, every
    /// key non-billable.
    billing: ArcSwapOption<BillingPolicy>,
    /// Keys evicted by an admin delete whose final spend is not yet durably
    /// flushed and billed (ADR 015); drained into every flush until a commit.
    retired: std::sync::Mutex<Vec<Arc<KeyEntry>>>,
    /// Serializes flushers; see [`flush_guard`](Self::flush_guard).
    flush_lock: tokio::sync::Mutex<()>,
    /// Orders admin key/group mutations against the hot reload's table
    /// refresh; see [`sync_guard`](Self::sync_guard).
    sync_lock: tokio::sync::Mutex<()>,
}

impl AuthState {
    /// Build the state from the group records and `(key hash, record)` pairs
    /// loaded at boot. Groups load first: keys resolve their group pointer
    /// against them.
    #[must_use]
    // Owned on purpose: the signature every caller (boot, tests) already
    // uses; the records are read in depth order, not consumed.
    #[allow(clippy::needless_pass_by_value)]
    pub fn load(groups: Vec<GroupRecord>, entries: Vec<(String, VirtualKeyRecord)>) -> Self {
        let state = Self::default();
        // Parents first, so every sub-group finds its parent.
        state.upsert_groups(&groups);
        for (hash, record) in entries {
            state.upsert(hash, &record);
        }
        state
    }

    /// Install (or clear, with `None`) the live webhook signalling policy
    /// and, when its arming differs from the previous policy's, arm every
    /// live entry against current spend.
    ///
    /// Arming matters twice. At boot it stops a key already past a
    /// threshold from re-firing that threshold on its first settle - the
    /// budget it was flushed with is the epoch it is already in. On a hot
    /// reload that changes `thresholds`, it arms the new list against current
    /// spend instead of replaying every threshold below it.
    ///
    /// A policy that arms like the one it replaces (same thresholds, same
    /// budget events: what every config reload re-installs) leaves the
    /// entries alone. Arming marks thresholds fired without emitting, and
    /// spend includes in-flight reservations, so doing it on every reload
    /// would swallow the event of a crossing whose settle is still to come.
    ///
    /// The queue behind the policy is created once and reused, so the sender
    /// task keeps the receiver it was spawned with.
    pub fn set_signals(&self, signals: Option<Arc<BudgetSignals>>) {
        let unchanged = match (self.signals.load().as_ref(), &signals) {
            (Some(old), Some(new)) => old.arms_like(new),
            // Nothing to arm against when the policy is cleared.
            (_, None) => true,
            (None, Some(_)) => false,
        };
        self.signals.store(signals);
        if unchanged {
            return;
        }
        for group in &self.groups {
            group.arm_signals();
        }
        for entry in &self.by_id {
            entry.arm_signals();
        }
    }

    /// Install (or clear, with `None`) the Lab alert sink: Lab mode, set once
    /// at boot with the billing policy. Every live entry's Lab state is then
    /// restored from `stored` (the states persisted with the alerts) when it
    /// was recorded under the entry's current cap, and armed against current
    /// spend otherwise, so a restart neither replays nor loses an alert.
    pub fn set_lab_alerts(&self, alerts: Option<Arc<LabAlerts>>, stored: &[BudgetAlertState]) {
        let enabled = alerts.is_some();
        self.lab.store(alerts);
        if !enabled {
            return;
        }
        let stored: HashMap<(&str, &str), &BudgetAlertState> = stored
            .iter()
            .map(|s| ((s.scope.as_str(), s.subject_id.as_str()), s))
            .collect();
        for group in &self.groups {
            group.arm_lab(stored.get(&("group", group.id.as_str())).copied());
        }
        for entry in &self.by_id {
            entry.arm_lab(stored.get(&("key", entry.id.as_str())).copied());
        }
    }

    /// The live Lab alert sink, in Lab mode.
    #[must_use]
    pub fn lab_alerts(&self) -> Option<Arc<LabAlerts>> {
        self.lab.load_full()
    }

    /// Install (or clear) the billing policy. Set once at boot from
    /// `[usage_events]`; a boot-layer setting, never swapped by reload.
    pub fn set_billing(&self, policy: Option<Arc<BillingPolicy>>) {
        self.billing.store(policy);
    }

    /// The live billing policy, if `[usage_events]` is configured.
    #[must_use]
    pub fn billing(&self) -> Option<Arc<BillingPolicy>> {
        self.billing.load_full()
    }

    /// Whether `[usage_events]` is configured (admin validation of `account_ref`).
    #[must_use]
    pub fn billing_enabled(&self) -> bool {
        self.billing.load().is_some()
    }

    /// The live signalling policy, for callers that emit events of their own
    /// (the admin API's lifecycle events); `None` when webhooks are off.
    #[must_use]
    pub fn signals(&self) -> Option<Arc<BudgetSignals>> {
        self.signals.load_full()
    }

    /// Whether a live key is currently disabled; `None` when the id is not
    /// live. Read by the admin API to edge-trigger `key.disabled`.
    #[must_use]
    pub fn key_disabled(&self, id: &str) -> Option<bool> {
        self.by_id.get(id).map(|entry| entry.is_disabled())
    }

    /// Emit one administrative lifecycle event for a live key (ADR 011 §1).
    /// A no-op - returning `false` - when the id is not live, so an admin
    /// action on a key this process never loaded cannot announce a state
    /// change that did not happen here. Also a no-op when webhooks are off or
    /// the kind is not enabled.
    pub fn signal_key_lifecycle(&self, id: &str, kind: EventKind) -> bool {
        match self.by_id.get(id) {
            Some(entry) => {
                entry.signal_lifecycle(kind);
                true
            }
            None => false,
        }
    }

    /// Resolve a record's `group_id` to the live group entry. A dangling id
    /// (only reachable through out-of-band DB edits - the store validates
    /// membership writes) leaves the key without live pool enforcement,
    /// with a warning, rather than refusing all its traffic.
    fn resolve_group(&self, record: &VirtualKeyRecord) -> Option<Arc<GroupEntry>> {
        let group_id = record.group_id.as_deref()?;
        let resolved = self.groups.get(group_id).map(|g| Arc::clone(&g));
        if resolved.is_none() {
            tracing::warn!(
                key_id = %record.id,
                group_id = %group_id,
                "key references an unknown budget group; pool enforcement disabled for it"
            );
        }
        resolved
    }

    /// Number of keys loaded.
    #[must_use]
    pub fn len(&self) -> usize {
        self.by_id.len()
    }

    /// True when no keys are loaded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.by_id.is_empty()
    }

    /// Resolve a presented bearer key to its live entry. `None` for unknown,
    /// disabled or expired keys - indistinguishable to the caller by design.
    #[must_use]
    pub fn authenticate(&self, presented: &str, now: i64) -> Option<Arc<KeyEntry>> {
        let entry = self.by_hash.get(&hash_key(presented))?;
        entry.usable(now).then(|| Arc::clone(&entry))
    }

    /// Insert a brand-new key (admin create / boot load). Holding the
    /// `by_id` entry across the decision keeps two concurrent upserts of the
    /// same id from installing divergent entries in the two maps. Either
    /// way the key's group pointer is re-resolved from the record.
    pub fn upsert(&self, hash: String, record: &VirtualKeyRecord) {
        let group = self.resolve_group(record);
        match self.by_id.entry(record.id.clone()) {
            dashmap::Entry::Occupied(existing) => {
                existing.get().apply_limits(record);
                existing.get().set_group(group);
            }
            dashmap::Entry::Vacant(slot) => {
                let entry = Arc::new(KeyEntry::from_record(
                    record,
                    Arc::clone(&self.signals),
                    Arc::clone(&self.lab),
                ));
                entry.set_group(group);
                // A key that arrives under a live policy (a hot reload, the
                // rotate fallback) carries its spend with it: the thresholds
                // already behind it are armed as fired, without an event.
                // Nothing is in flight on an entry no request can reach yet.
                entry.arm_signals();
                entry.arm_lab(None);
                self.by_hash.insert(hash, Arc::clone(&entry));
                slot.insert(entry);
            }
        }
    }

    /// Apply an admin update to an existing key (by id). Spend is preserved;
    /// limits, expiry, the disabled flag and group membership take effect
    /// immediately.
    pub fn apply(&self, record: &VirtualKeyRecord) {
        if let Some(entry) = self.by_id.get(&record.id) {
            entry.apply_limits(record);
            entry.set_group(self.resolve_group(record));
        }
    }

    /// Remove a key from the live table (admin delete). The key stops
    /// authenticating on the very next request - no restart. The `by_hash`
    /// side is found by entry identity, so the hash itself never has to
    /// travel back out of the store.
    ///
    /// Returns the evicted entry so the caller can flush its final accrued
    /// spend before it is dropped (the periodic flusher will never see this
    /// id again once it is gone from `by_id`); `None` when the id was not
    /// live (already removed, or never loaded).
    pub fn remove(&self, id: &str) -> Option<Arc<KeyEntry>> {
        let (_, entry) = self.by_id.remove(id)?;
        self.by_hash.retain(|_, e| !Arc::ptr_eq(e, &entry));
        Some(entry)
    }

    /// Swap the hash an existing key authenticates under (admin rotate).
    /// The live entry itself is KEPT - and with it the accrued spend and the
    /// current quota windows - so rotation never resets budget state. The
    /// old plaintext stops working immediately; the new one works without a
    /// restart. An id missing from the live table is inserted fresh from the
    /// record (defensive - create and boot always populate it).
    pub fn rotate(&self, new_hash: String, record: &VirtualKeyRecord) {
        let Some(entry) = self.by_id.get(&record.id).map(|e| Arc::clone(&e)) else {
            self.upsert(new_hash, record);
            return;
        };
        // Rotation is a rare admin action: a linear sweep of `by_hash` to
        // evict the old alias is fine, and keeps hashes out of `KeyEntry`.
        self.by_hash.retain(|_, e| !Arc::ptr_eq(e, &entry));
        entry.apply_limits(record);
        entry.set_group(self.resolve_group(record));
        self.by_hash.insert(new_hash, entry);
    }

    /// Insert or refresh a budget group (admin create / boot load / reload).
    /// An existing entry only has its limits re-applied and keeps its
    /// in-memory pool spend, mirroring key upserts.
    ///
    /// A new sub-group resolves its parent here (ADR 020), so the parent must
    /// already be live: use [`upsert_groups`](Self::upsert_groups) for a
    /// batch. An existing entry keeps its parent link (`parent_id` never
    /// changes).
    pub fn upsert_group(&self, record: &GroupRecord) {
        let entry = match self.groups.entry(record.id.clone()) {
            dashmap::Entry::Occupied(existing) => {
                existing.get().apply_limits(record);
                Arc::clone(existing.get())
            }
            dashmap::Entry::Vacant(slot) => {
                let entry = Arc::new(GroupEntry::from_record(
                    record,
                    Arc::clone(&self.signals),
                    Arc::clone(&self.lab),
                ));
                // Armed against the spend it arrives with, like a new key in
                // `upsert`: no member can reach the pool before the insert.
                entry.arm_signals();
                entry.arm_lab(None);
                slot.insert(Arc::clone(&entry));
                entry
            }
        };
        // Link a sub-group to its parent (ADR 020) once the parent is live.
        // After the slot guard is dropped: the parent is another map entry,
        // and holding one DashMap guard while reading another shard can
        // deadlock. A link that did not resolve before heals here, on the
        // next upsert (a reload) that finds the parent.
        let Some(parent_id) = entry.parent_id.as_deref() else {
            return;
        };
        if entry.parent.get().is_some() {
            return;
        }
        if let Some(parent) = self
            .group(parent_id)
            .filter(|parent| !Arc::ptr_eq(parent, &entry))
        {
            // An `Err` means a concurrent upsert linked it first, to the
            // same parent entry: nothing to do.
            let _ = entry.parent.set(parent);
        } else {
            tracing::warn!(
                group_id = %record.id,
                parent_id = %parent_id,
                "sub-group references an unknown parent group; its keys are refused"
            );
        }
    }

    /// [`upsert_group`](Self::upsert_group) for a batch (boot load, hot
    /// reload): shallowest first (top-level groups, then their sub-groups,
    /// then pools, ADR 029), so every sub-group finds its parent whatever
    /// order the records came in.
    pub fn upsert_groups(&self, records: &[GroupRecord]) {
        let parents: HashMap<&str, Option<&str>> = records
            .iter()
            .map(|r| (r.id.as_str(), r.parent_id.as_deref()))
            .collect();
        // Depth within the batch, bounded: a parent outside the batch (or a
        // cycle) counts as one more level, never an endless walk.
        let depth = |record: &GroupRecord| {
            let mut depth = 0_usize;
            let mut parent = record.parent_id.as_deref();
            while let Some(id) = parent {
                depth += 1;
                if depth > MAX_ANCESTORS {
                    break;
                }
                parent = parents.get(id).copied().flatten();
            }
            depth
        };
        let mut ordered: Vec<(usize, &GroupRecord)> =
            records.iter().map(|r| (depth(r), r)).collect();
        ordered.sort_by_key(|(depth, _)| *depth);
        for (_, record) in ordered {
            self.upsert_group(record);
        }
    }

    /// The live entry of a group, for the admin API's group view.
    #[must_use]
    pub fn group(&self, id: &str) -> Option<Arc<GroupEntry>> {
        self.groups.get(id).map(|entry| Arc::clone(entry.value()))
    }

    /// Apply an admin update to an existing group (by id). Pool spend is
    /// preserved; the budget takes effect for every member on their very
    /// next request (the members share the entry through an `Arc`).
    pub fn apply_group(&self, record: &GroupRecord) {
        if let Some(entry) = self.groups.get(&record.id) {
            entry.apply_limits(record);
        }
    }

    /// Remove a group from the live table (admin delete). The store refuses
    /// deletion while active member keys exist, so by the time this runs no
    /// live key should still point at the entry; any straggler holding the
    /// `Arc` keeps enforcing against the detached pool until its own next
    /// membership update - never a panic, never unlimited spend.
    ///
    /// Returns the evicted entry so the caller can flush its final accrued
    /// pool spend (the periodic flusher will never see this id again);
    /// `None` when the id was not live.
    pub fn remove_group(&self, id: &str) -> Option<Arc<GroupEntry>> {
        self.groups.remove(id).map(|(_, entry)| entry)
    }

    /// Atomically raise a live key's budget cap by `amount_micro` (admin
    /// grant): a `fetch_add`, never a read-modify-write, so two concurrent
    /// grants both land. Spend and quota windows are untouched; a capless
    /// key stays capless (see [`grant_cap`]). `false` when the id is not
    /// live (unknown or deleted) - the caller decides what that means.
    pub fn grant_key(&self, id: &str, amount_micro: i64) -> bool {
        match self.by_id.get(id) {
            Some(entry) => {
                entry.grant(amount_micro);
                true
            }
            None => false,
        }
    }

    /// The group half of [`grant_key`](Self::grant_key): atomically raise a
    /// live pool's cap. Every member key sees the new headroom on its next
    /// admission (the entry is shared via `Arc`).
    pub fn grant_group(&self, id: &str, amount_micro: i64) -> bool {
        match self.groups.get(id) {
            Some(entry) => {
                entry.grant(amount_micro);
                true
            }
            None => false,
        }
    }

    /// Collect `(key id, spent USD)` for every key whose spend changed since
    /// the last call, marking them clean. Any spend that lands between the
    /// clean-marking and the read re-dirties the entry, so nothing is lost.
    ///
    /// This is NOT a flush path: it bypasses the billing watermark and the
    /// flush guard. Flushes use [`drain_flush`](Self::drain_flush) under
    /// [`flush_guard`](Self::flush_guard).
    #[must_use]
    pub fn drain_dirty(&self) -> Vec<(String, f64)> {
        let mut out = Vec::new();
        for entry in &self.by_id {
            if entry.dirty.swap(false, Ordering::SeqCst) {
                out.push((
                    entry.id.clone(),
                    micro_to_usd(entry.committed_micro.load(Ordering::SeqCst)),
                ));
            }
        }
        out
    }

    /// Hand an evicted key (admin delete) to the flusher so its last spend is
    /// persisted and billed by the next flush, and retried if that flush
    /// fails: the periodic flusher never sees the id again once it is gone
    /// from the live table.
    pub fn retire(&self, entry: Arc<KeyEntry>) {
        let mut retired = self
            .retired
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Retiring the same entry twice (a retried delete) must not bill it twice.
        if !retired.iter().any(|known| Arc::ptr_eq(known, &entry)) {
            retired.push(entry);
        }
    }

    /// Order the writers of the key and group tables against each other.
    ///
    /// Two kinds of caller change both the database and this in-memory state:
    /// an admin mutation (database write, then in-memory apply) and the hot
    /// reload's refresh (database read, then in-memory upsert). Each must hold
    /// this guard across its whole pair. Without it a refresh can read a
    /// snapshot, lose the race to an admin delete or patch, and then upsert
    /// the stale snapshot over the completed mutation: a deleted key
    /// authenticates again until the next restart, a disabled key is
    /// re-enabled, a lowered budget is raised back.
    ///
    /// Never taken on the request path: authentication and admission stay
    /// lock-free. Do not await a flush while holding it (a flush takes
    /// [`flush_guard`](Self::flush_guard) and writes to the database).
    pub async fn sync_guard(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.sync_lock.lock().await
    }

    /// Serialize flushers. Every flush (periodic, shutdown, admin) must hold
    /// this guard from [`drain_flush`](Self::drain_flush) through the persist
    /// to [`commit_flush`](Self::commit_flush) or
    /// [`rollback_flush`](Self::rollback_flush): the billing watermark only
    /// moves at commit, so two overlapping flushes would bill the same spend
    /// twice.
    pub async fn flush_guard(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.flush_lock.lock().await
    }

    /// Drain every retired key and every dirty key into a [`FlushBatch`],
    /// marking the dirty ones clean. Spend landing mid-drain re-dirties the
    /// entry, exactly like [`drain_dirty`](Self::drain_dirty). Retired keys
    /// are included until a [`commit_flush`](Self::commit_flush) removes them.
    pub fn drain_flush(&self, now_ms: i64) -> FlushBatch {
        // Lab alerts first: an alert taken here was queued after the settle
        // that moved the spend, so the spend read below includes its
        // crossing, and both are persisted in the same transaction.
        let alerts = self
            .lab
            .load()
            .as_ref()
            .map(|lab| lab.take())
            .unwrap_or_default();
        let billing_on = self.billing_enabled();
        let mut items: Vec<FlushItem> = self
            .retired
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|entry| {
                // Clear first: bytes credited after this point (a response
                // body ending late) re-dirty the key, so `commit_flush` keeps
                // it listed for one more flush instead of dropping them.
                entry.dirty.store(false, Ordering::SeqCst);
                let mut item = entry.flush_item(billing_on, now_ms);
                item.retired = true;
                item
            })
            .collect();
        items.extend(
            self.by_id
                .iter()
                .filter(|entry| entry.dirty.swap(false, Ordering::SeqCst))
                .map(|entry| entry.value().flush_item(billing_on, now_ms)),
        );
        FlushBatch { items, alerts }
    }

    /// The flush was persisted: move each watermark and each billed key's
    /// window start, and forget the retired keys this batch carried - except
    /// those that can still earn money. A retired key stays listed while a
    /// request admitted before its delete still holds the entry (an in-flight
    /// `Reservation`: its settle lands after this commit and must still be
    /// billed), while settled cost is not yet billed, or while units landed
    /// since its drain (`dirty`: late bandwidth).
    pub fn commit_flush(&self, batch: FlushBatch) {
        let mut committed_retired: Vec<*const KeyEntry> = Vec::new();
        for item in batch.items {
            item.entry
                .billed_micro
                .store(item.billed_after_micro, Ordering::SeqCst);
            if let Some(delta) = &item.delta {
                item.entry
                    .last_billed_ms
                    .store(delta.window_end_ms, Ordering::SeqCst);
            }
            if item.retired {
                committed_retired.push(Arc::as_ptr(&item.entry));
            }
            // `item` (and its `Arc`) is dropped here, so the strong count
            // below only counts the retired list and real outside holders.
        }
        if !committed_retired.is_empty() {
            self.retired
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .retain(|entry| {
                    if !committed_retired.contains(&Arc::as_ptr(entry))
                        || Arc::strong_count(entry) > 1
                    {
                        return true;
                    }
                    // Pair with the release of the last outside holder's
                    // `Arc` (as `Arc::drop` does) before reading its settled cost.
                    std::sync::atomic::fence(Ordering::Acquire);
                    entry.settled_micro.load(Ordering::SeqCst)
                        != entry.billed_micro.load(Ordering::SeqCst)
                        || entry.dirty.load(Ordering::SeqCst)
                });
        }
    }

    /// The flush failed: leave watermarks, re-dirty every key so an idle key
    /// is retried, and give the swapped-out units back. Retired keys stay in
    /// the retired list for the next flush.
    pub fn rollback_flush(&self, batch: FlushBatch) {
        if let Some(lab) = self.lab.load().as_ref() {
            lab.restore(batch.alerts);
        }
        for item in batch.items {
            item.entry.dirty.store(true, Ordering::SeqCst);
            if let Some(delta) = item.delta {
                let u = delta.units;
                item.entry.requests.fetch_add(u.requests, Ordering::Relaxed);
                item.entry
                    .tokens_in
                    .fetch_add(u.tokens_in, Ordering::Relaxed);
                item.entry
                    .tokens_out
                    .fetch_add(u.tokens_out, Ordering::Relaxed);
                item.entry
                    .tokens_estimated
                    .fetch_add(u.tokens_estimated, Ordering::Relaxed);
                item.entry.bytes_in.fetch_add(u.bytes_in, Ordering::Relaxed);
                item.entry
                    .bytes_out
                    .fetch_add(u.bytes_out, Ordering::Relaxed);
                item.entry
                    .byok_tokens_in
                    .fetch_add(u.byok_tokens_in, Ordering::Relaxed);
                item.entry
                    .byok_tokens_out
                    .fetch_add(u.byok_tokens_out, Ordering::Relaxed);
            }
        }
    }

    /// Collect `(group id, pool spend USD)` for every group whose spend
    /// changed since the last call, marking them clean - the group half of
    /// [`drain_dirty`](Self::drain_dirty), with the same re-dirtying
    /// guarantee for spend that lands mid-drain.
    #[must_use]
    pub fn drain_dirty_groups(&self) -> Vec<(String, f64)> {
        let mut out = Vec::new();
        for entry in &self.groups {
            if entry.dirty.swap(false, Ordering::SeqCst) {
                out.push((
                    entry.id.clone(),
                    micro_to_usd(entry.committed_micro.load(Ordering::SeqCst)),
                ));
            }
        }
        out
    }

    /// Mark groups dirty again after a failed persist of what
    /// [`drain_dirty_groups`](Self::drain_dirty_groups) returned: the drain
    /// cleared their flags, so without this an idle group would never be
    /// flushed again and its pool spend would be lost at the next boot. An id
    /// no longer live (deleted meanwhile; the delete flushed it) is skipped.
    pub fn mark_groups_dirty<'a>(&self, ids: impl IntoIterator<Item = &'a str>) {
        for id in ids {
            if let Some(entry) = self.groups.get(id) {
                entry.dirty.store(true, Ordering::SeqCst);
            }
        }
    }
}

/// One key's contribution to a budget flush (ADR 015).
#[derive(Debug)]
struct FlushItem {
    entry: Arc<KeyEntry>,
    spent_micro: i64,
    billed_after_micro: i64,
    delta: Option<UsageDelta>,
    /// Carried from the retired list (an evicted key), not the live table.
    retired: bool,
}

/// A drained budget flush: every key's spend and watermark to persist, and
/// the usage deltas to bill, captured from ONE read of each key's spend.
/// Persist it, then hand it to [`AuthState::commit_flush`] on success or
/// [`AuthState::rollback_flush`] on failure.
#[derive(Debug, Default)]
#[must_use = "a drained batch must go to AuthState::commit_flush or AuthState::rollback_flush"]
pub struct FlushBatch {
    items: Vec<FlushItem>,
    /// Lab alerts detected since the last flush (ADR 015 amendment
    /// 2026-11-20), written to the outbox with the spend.
    alerts: Vec<LabAlert>,
}

impl FlushBatch {
    /// Nothing to persist.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.items.is_empty() && self.alerts.is_empty()
    }

    /// The Lab alerts in this batch, in detection order.
    #[must_use]
    pub fn alerts(&self) -> &[LabAlert] {
        &self.alerts
    }

    /// The Lab budget states to persist with this batch's alerts, in order
    /// (the last one of a subject wins).
    #[must_use]
    pub fn alert_states(&self) -> Vec<BudgetAlertState> {
        self.alerts
            .iter()
            .filter_map(|alert| alert.state.clone())
            .collect()
    }

    /// The rows for [`KeyStore::persist_flush`](crate::store::KeyStore::persist_flush).
    #[must_use]
    pub fn rows(&self) -> Vec<FlushRow> {
        self.items
            .iter()
            .map(|item| FlushRow {
                key_id: item.entry.id.clone(),
                spent_usd: micro_to_usd(item.spent_micro),
                billed_micro: item.billed_after_micro,
            })
            .collect()
    }

    /// The billable deltas in this batch.
    #[must_use]
    pub fn deltas(&self) -> Vec<&UsageDelta> {
        self.items
            .iter()
            .filter_map(|item| item.delta.as_ref())
            .collect()
    }

    /// One serialized outbox row per delta, each with a fresh UUIDv7 id.
    ///
    /// # Errors
    /// Serialization failure (not expected for these plain structs).
    pub fn outbox_inserts(&self, now_ms: i64) -> Result<Vec<OutboxInsert>, serde_json::Error> {
        self.deltas()
            .into_iter()
            .map(|delta| {
                let id = uuid_v7(now_ms);
                let body = serde_json::to_string(&UsageEvent::from_delta(id.clone(), delta))?;
                Ok(OutboxInsert {
                    id,
                    body,
                    created_ms: now_ms,
                })
            })
            .chain(self.alerts.iter().map(|alert| alert.outbox_insert(now_ms)))
            .collect()
    }
}

impl KeyEntry {
    /// Swap every unit counter out (the flush consumed them).
    fn take_units(&self) -> UsageUnits {
        UsageUnits {
            requests: self.requests.swap(0, Ordering::Relaxed),
            tokens_in: self.tokens_in.swap(0, Ordering::Relaxed),
            tokens_out: self.tokens_out.swap(0, Ordering::Relaxed),
            tokens_estimated: self.tokens_estimated.swap(0, Ordering::Relaxed),
            bytes_in: self.bytes_in.swap(0, Ordering::Relaxed),
            bytes_out: self.bytes_out.swap(0, Ordering::Relaxed),
            byok_tokens_in: self.byok_tokens_in.swap(0, Ordering::Relaxed),
            byok_tokens_out: self.byok_tokens_out.swap(0, Ordering::Relaxed),
        }
    }

    /// Count client-facing body bytes for billable bandwidth and charge them
    /// at the key's group rate. Marks the key dirty so a bandwidth-only window
    /// is still flushed.
    ///
    /// The charge, `ceil((bytes_in + bytes_out) * rate / 10^9)` micro-USD, goes
    /// to the key's and the group's spend only: `settled_micro` is the
    /// platform-cost counter the Lab bills, and bandwidth reaches the Lab as
    /// the byte units. A key with no group, or a group with rate 0, is not
    /// charged. It can land after settlement (the body may finish later) and
    /// may push the pool past its cap; the next admission is the one refused.
    pub fn add_bytes(&self, bytes_in: u64, bytes_out: u64) {
        let clamp = |n: u64| i64::try_from(n).unwrap_or(i64::MAX);
        self.bytes_in.fetch_add(clamp(bytes_in), Ordering::Relaxed);
        self.bytes_out
            .fetch_add(clamp(bytes_out), Ordering::Relaxed);
        if let Some(group) = self.group.load_full() {
            // A sub-group is charged at its top-level group's rate (ADR 020,
            // ADR 029), and the charge lands on every ancestor too.
            let rate = group
                .billing_root()
                .bandwidth_micro_per_gb
                .load(Ordering::SeqCst);
            let charge = bandwidth_charge_micro(bytes_in, bytes_out, rate);
            if charge > 0 {
                saturating_add_micro(&self.spent_micro, charge);
                saturating_add_micro(&self.committed_micro, charge);
                saturating_add_micro(&group.spent_micro, charge);
                saturating_add_micro(&group.committed_micro, charge);
                group.dirty.store(true, Ordering::SeqCst);
                for ancestor in group.ancestors() {
                    saturating_add_micro(&ancestor.spent_micro, charge);
                    saturating_add_micro(&ancestor.committed_micro, charge);
                    ancestor.dirty.store(true, Ordering::SeqCst);
                }
            }
        }
        self.dirty.store(true, Ordering::SeqCst);
    }

    /// Build this key's flush item under the billing rule (ADR 015). The
    /// watermark tracks SETTLED cost, never the reservation-inclusive spend,
    /// so an in-flight estimate is never billed and a delta is never negative.
    fn flush_item(self: &Arc<Self>, billing_on: bool, now_ms: i64) -> FlushItem {
        // Committed spend only: a reservation is never persisted, so a crash
        // cannot turn one into spend (ADR 030).
        let spent = self.committed_micro.load(Ordering::SeqCst);
        let settled = self.settled_micro.load(Ordering::SeqCst);
        let billed = self.billed_micro.load(Ordering::SeqCst);
        let item = |billed_after_micro: i64, delta: Option<UsageDelta>| FlushItem {
            entry: Arc::clone(self),
            spent_micro: spent,
            billed_after_micro,
            delta,
            retired: false,
        };
        let billable = billing_on
            .then(|| self.group.load_full())
            .flatten()
            .and_then(|group| {
                // A sub-group bills to its top-level group's account (ADR 020),
                // and names its project when it has one (ADR 029).
                let account = group.billing_root().account_ref.load_full()?;
                Some((account, group.project_ref.clone()))
            });
        let Some((account, project_ref)) = billable else {
            // Not billed: keep the watermark caught up so the key never bills
            // this cost if it becomes billable later; units are discarded.
            self.take_units();
            return item(settled, None);
        };
        // Take the units first: a window with only bandwidth or BYOK units is
        // still reported (cost 0). When nothing is emitted the taken units
        // are all zero, so there is nothing to give back.
        let units = self.take_units();
        if settled <= billed && units == UsageUnits::default() {
            // Nothing new settled (only reachable at equality).
            return item(billed, None);
        }
        let delta = UsageDelta {
            key_id: self.id.clone(),
            account_ref: account.as_str().to_owned(),
            project_ref,
            external_ref: self.external_ref.load_full().map(|r| r.as_str().to_owned()),
            cost_micro: (settled - billed).max(0),
            units,
            window_start_ms: self.last_billed_ms.load(Ordering::SeqCst),
            window_end_ms: now_ms,
        };
        item(settled, Some(delta))
    }
}

/// The Lab state of `subject` to persist with an alert.
fn lab_budget_state(subject: &Subject<'_>, crossed: u32, exhausted: bool) -> BudgetAlertState {
    BudgetAlertState {
        scope: subject.scope,
        subject_id: subject.id.to_owned(),
        budget_max_micro: subject.max_micro.unwrap_or(UNLIMITED),
        crossed,
        exhausted,
    }
}

/// Claim the Lab thresholds `subject` newly passed and queue one
/// `budget.threshold` per threshold, when the subject is a Lab team's
/// (`team`). Allocates only on a crossing.
fn lab_settle(
    alerts: &LabAlerts,
    state: &SignalState,
    subject: &Subject<'_>,
    team: impl FnOnce() -> Option<Team>,
) {
    let range = state.claim_crossings(&BUDGET_THRESHOLDS, subject);
    if range.is_empty() {
        return;
    }
    let Some(team) = team() else {
        return;
    };
    let now_ms = crate::now_unix_ms();
    for index in range {
        // The state after THIS alert: a flush that persists only part of the
        // batch is impossible (one transaction), but the last state written
        // for a subject must be the one of its last alert.
        let crossed = u32::try_from(index + 1).unwrap_or(u32::MAX);
        alerts.push(LabAlert::budget_threshold(
            team.clone(),
            subject,
            BUDGET_THRESHOLDS[index],
            lab_budget_state(subject, crossed, state.exhausted()),
            now_ms,
        ));
    }
}

/// Claim the Lab exhaustion edge and queue `budget.exhausted`, when the
/// subject is a Lab team's.
fn lab_refusal(
    alerts: &LabAlerts,
    state: &SignalState,
    subject: &Subject<'_>,
    team: impl FnOnce() -> Option<Team>,
) {
    if !state.claim_exhaustion() {
        return;
    }
    let Some(team) = team() else {
        return;
    };
    alerts.push(LabAlert::budget_exhausted(
        team,
        subject,
        lab_budget_state(subject, state.crossed(), true),
        crate::now_unix_ms(),
    ));
}

/// Restore a Lab state recorded under the subject's current cap, or arm it
/// against current spend.
fn arm_lab_state(state: &SignalState, subject: &Subject<'_>, stored: Option<&BudgetAlertState>) {
    let cap = subject.max_micro.unwrap_or(UNLIMITED);
    match stored {
        Some(stored) if stored.budget_max_micro == cap => {
            state.restore(stored.crossed, stored.exhausted);
        }
        _ => state.arm_to_current(&BUDGET_THRESHOLDS, subject),
    }
}

/// `ceil((bytes_in + bytes_out) * rate / 10^9)` in micro-USD, for a rate in
/// micro-USD per 10^9 bytes. Integer math in `u128` (a `u64` sum times an
/// `i64` rate cannot overflow it); the result clamps to `i64::MAX`. A
/// non-positive rate charges nothing.
fn bandwidth_charge_micro(bytes_in: u64, bytes_out: u64, rate_micro_per_gb: i64) -> i64 {
    const GB: u128 = 1_000_000_000;
    let Ok(rate) = u128::try_from(rate_micro_per_gb) else {
        return 0;
    };
    let bytes = u128::from(bytes_in) + u128::from(bytes_out);
    let charge = (bytes * rate).div_ceil(GB);
    i64::try_from(charge).unwrap_or(i64::MAX)
}

/// `counter += amount`, saturating at `i64::MAX` instead of wrapping.
fn saturating_add_micro(counter: &AtomicI64, amount: i64) {
    // `fetch_update`: see `grant_cap` for why not `try_update`.
    #[allow(deprecated)]
    let _ = counter.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |current| {
        Some(current.saturating_add(amount))
    });
}

/// Atomically raise a budget cap by `amount_micro` (admin grant). Two rules,
/// both to protect the [`UNLIMITED`] sentinel:
///
/// * a capless entry stays capless - adding to the sentinel would corrupt it
///   into a huge-but-finite cap, so the update is a no-op;
/// * a capped entry saturates at `UNLIMITED - 1` - a grant must never
///   *accidentally* mint an unlimited budget by overflowing into the
///   sentinel value.
fn grant_cap(cap: &AtomicI64, amount_micro: i64) {
    // fetch_update never panics: the closure returning `None` (unlimited
    // case) simply leaves the value untouched. Rust 1.99 renamed it
    // `try_update`, which the 1.94 MSRV does not have yet.
    #[allow(deprecated)]
    let _ = cap.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |max| {
        (max != UNLIMITED).then(|| max.saturating_add(amount_micro).min(UNLIMITED - 1))
    });
}

/// Seconds until the current per-minute quota window rolls over.
fn window_remaining_secs(now: i64) -> u64 {
    let into_window = now.rem_euclid(60);
    // 1..=60: even at the window boundary we advertise a positive wait.
    u64::try_from(60 - into_window).unwrap_or(60)
}

/// Bump a packed `minute << 32 | count` window by `add`, respecting `limit`.
/// Returns `false` (without bumping) when the addition would exceed the
/// limit. A stale window from a previous minute counts as empty.
fn bump_window(window: &AtomicU64, minute: i64, limit: i64, add: i64) -> bool {
    // The minute fits u32 until year ~10430; clamp defensively regardless.
    let minute_tag = u64::try_from(minute).unwrap_or(0) & 0xFFFF_FFFF;
    let mut current = window.load(Ordering::SeqCst);
    loop {
        let count = if current >> 32 == minute_tag {
            i64::from(u32::try_from(current & 0xFFFF_FFFF).unwrap_or(u32::MAX))
        } else {
            0
        };
        if count.saturating_add(add) > limit {
            return false;
        }
        let new_count = u64::try_from(count + add)
            .unwrap_or(u64::from(u32::MAX))
            .min(u64::from(u32::MAX));
        let next = (minute_tag << 32) | new_count;
        match window.compare_exchange_weak(current, next, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return true,
            Err(actual) => current = actual,
        }
    }
}

/// Adjust a packed `minute << 32 | count` window's count by `delta` (which may
/// be negative), saturating into `[0, u32::MAX]`. A no-op once the window has
/// rolled past `minute` - that slot's tokens have already expired, so there is
/// nothing left to unwind or settle. Used to roll back a bump when a later
/// admission step rejects, to refund an unsettled reservation, and to settle
/// the TPM estimate to the real token count.
fn adjust_window(window: &AtomicU64, minute: i64, delta: i64) {
    if delta == 0 {
        return;
    }
    let minute_tag = u64::try_from(minute).unwrap_or(0) & 0xFFFF_FFFF;
    let mut current = window.load(Ordering::SeqCst);
    loop {
        if current >> 32 != minute_tag {
            // The window belongs to another minute now: the debit we would
            // adjust is already gone.
            return;
        }
        let count = i64::from(u32::try_from(current & 0xFFFF_FFFF).unwrap_or(u32::MAX));
        let new_count = count.saturating_add(delta).clamp(0, i64::from(u32::MAX));
        let next = (minute_tag << 32) | u64::try_from(new_count).unwrap_or(0);
        match window.compare_exchange_weak(current, next, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return,
            Err(actual) => current = actual,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usd_micro_conversions_roundtrip() {
        assert_eq!(usd_to_micro(1.0), 1_000_000);
        assert_eq!(usd_to_micro(0.000_001), 1);
        assert!((micro_to_usd(usd_to_micro(12.345_678)) - 12.345_678).abs() < 1e-9);
        // Extreme values clamp instead of overflowing.
        assert_eq!(usd_to_micro(f64::MAX), i64::MAX);
        assert_eq!(usd_to_micro(f64::MIN), i64::MIN);
    }

    #[test]
    fn packed_window_resets_between_minutes() {
        let w = AtomicU64::new(0);
        assert!(bump_window(&w, 100, 2, 1));
        assert!(bump_window(&w, 100, 2, 1));
        assert!(!bump_window(&w, 100, 2, 1));
        // Next minute: fresh count.
        assert!(bump_window(&w, 101, 2, 1));
        // …and an old-minute bump also starts fresh rather than underflowing.
        assert!(bump_window(&w, 99, 2, 1));
    }

    #[test]
    fn hot_entries_start_on_their_own_cache_line() {
        // Request-path atomics of two keys (or a key's tail and the next
        // key's `Arc` refcount) must never share a cache line: the entries
        // are allocated back to back at boot, and false sharing between
        // neighbouring tenants measured 2.5x slower admit+settle. Checked on
        // real allocations: the type's alignment is pinned at compile time,
        // this pins what the allocator actually hands out.
        let record = VirtualKeyRecord {
            id: "k".to_owned(),
            name: "k".to_owned(),
            group_id: None,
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
        };
        let signals = Arc::new(SignalCell::default());
        let lab = Arc::new(LabAlertCell::default());
        let a = Arc::new(KeyEntry::from_record(
            &record,
            Arc::clone(&signals),
            Arc::clone(&lab),
        ));
        let b = Arc::new(KeyEntry::from_record(&record, signals, lab));
        let (pa, pb) = (Arc::as_ptr(&a) as usize, Arc::as_ptr(&b) as usize);
        assert_eq!(pa % CACHE_LINE, 0, "entry starts on a line boundary");
        assert_eq!(pb % CACHE_LINE, 0, "entry starts on a line boundary");
        // Each allocation is the refcount line followed by the entry, so two
        // entries are at least one entry plus one refcount line apart: no
        // line holds data of both, nor one's data and the other's refcount.
        let (lo, hi) = (pa.min(pb), pa.max(pb));
        assert!(hi - lo >= std::mem::size_of::<KeyEntry>() + CACHE_LINE);
    }

    #[test]
    fn window_remaining_is_always_1_to_60() {
        assert_eq!(window_remaining_secs(0), 60);
        assert_eq!(window_remaining_secs(59), 1);
        assert_eq!(window_remaining_secs(60), 60);
        // Pre-epoch clocks still produce a sane hint.
        assert_eq!(window_remaining_secs(-1), 1);
    }

    /// A one-key, one-group state; the group has `budget_max` USD (or none),
    /// `spent` USD already spent and a bandwidth `rate`.
    fn bandwidth_fixture(
        budget_max: Option<f64>,
        spent: f64,
        rate: i64,
        grouped: bool,
    ) -> (Arc<KeyEntry>, Option<Arc<GroupEntry>>) {
        let group = GroupRecord {
            id: "g".to_owned(),
            name: "g".to_owned(),
            budget_max,
            budget_spent: spent,
            created_at: 0,
            deleted_at: None,
            account_ref: None,
            bandwidth_micro_usd_per_gb: rate,
            parent_id: None,
            project_ref: None,
        };
        let key = VirtualKeyRecord {
            id: "k".to_owned(),
            name: "k".to_owned(),
            group_id: grouped.then(|| "g".to_owned()),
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
        };
        let state = AuthState::load(vec![group], vec![(hash_key("sk"), key)]);
        let entry = state.authenticate("sk", 0).expect("key");
        (entry, state.group("g"))
    }

    #[test]
    fn add_bytes_charges_group_at_its_rate() {
        let (key, group) = bandwidth_fixture(Some(100.0), 0.0, 100_000, true);
        let group = group.expect("group");
        key.add_bytes(400_000_000, 600_000_000);
        // 1 GB at 100000 micro-USD/GB.
        assert_eq!(group.spent_micro(), 100_000);
        assert_eq!(key.spent_micro(), 100_000);
        // Spent, never settled: the Lab bills the bandwidth units itself.
        assert_eq!(key.settled_micro.load(Ordering::SeqCst), 0);
        assert!(group.dirty.load(Ordering::SeqCst), "group flushed");
        assert!(key.dirty.load(Ordering::SeqCst), "key flushed");
    }

    #[test]
    fn add_bytes_rounds_the_charge_up() {
        let (key, group) = bandwidth_fixture(None, 0.0, 83_333, true);
        key.add_bytes(1, 0);
        // ceil(1 * 83333 / 10^9) = 1 micro-USD.
        assert_eq!(group.expect("group").spent_micro(), 1);
        key.add_bytes(0, 0);
        assert_eq!(key.spent_micro(), 1, "zero bytes charge nothing");
    }

    #[test]
    fn add_bytes_with_zero_rate_charges_nothing() {
        let (key, group) = bandwidth_fixture(Some(100.0), 0.0, 0, true);
        key.add_bytes(400_000_000, 600_000_000);
        assert_eq!(group.expect("group").spent_micro(), 0);
        assert_eq!(key.spent_micro(), 0);
        assert_eq!(key.bytes_in.load(Ordering::Relaxed), 400_000_000);
    }

    #[test]
    fn add_bytes_without_a_group_only_counts_bytes() {
        let (key, _) = bandwidth_fixture(Some(100.0), 0.0, 100_000, false);
        key.add_bytes(1_000_000_000, 1_000_000_000);
        assert_eq!(key.spent_micro(), 0);
        assert_eq!(key.bytes_out.load(Ordering::Relaxed), 1_000_000_000);
    }

    #[test]
    fn add_bytes_charge_cannot_overflow() {
        let (key, group) = bandwidth_fixture(None, 0.0, i64::MAX, true);
        key.add_bytes(u64::MAX, u64::MAX);
        assert_eq!(group.expect("group").spent_micro(), i64::MAX);
    }

    #[test]
    fn zero_remaining_group_budget_refuses_zero_estimate() {
        let (key, _) = bandwidth_fixture(Some(5.0), 5.0, 0, true);
        assert!(matches!(
            key.admit(0, 0, 0),
            Err(GatewayError::BudgetExceeded {
                scope: BudgetScope::Group
            })
        ));
    }

    #[test]
    fn group_with_headroom_admits_zero_estimate() {
        let (key, _) = bandwidth_fixture(Some(5.0), 4.0, 0, true);
        assert!(key.admit(0, 0, 0).is_ok());
    }
}
