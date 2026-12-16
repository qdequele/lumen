//! ADR 028: admission three levels deep. A key in a pool is admitted
//! against its own budget, the pool's, the project group's and the lease's,
//! in that order; a refusal at any level unwinds every reservation; settle,
//! refund and bandwidth reach every level; billing names the project; a
//! broken or too-deep chain fails closed. Memory-only.

use lumen_auth::billing::BillingPolicy;
use lumen_auth::events::EventScope;
use lumen_auth::key::hash_key;
use lumen_auth::lab_alerts::{AlertData, LabAlerts};
use lumen_auth::state::{usd_to_micro, AuthState};
use lumen_auth::store::{GroupRecord, VirtualKeyRecord};
use lumen_core::{BudgetScope, GatewayError};
use std::sync::Arc;

const NOW: i64 = 1_800_000_000;
const ACCOUNT: &str = "0192f3c1-7c2e-7b1a-9f00-3c9d2e4a5b61";
const PROJECT: &str = "11111111-2222-4333-8444-555555555555";
const LEVELS: [&str; 3] = ["pool", "project", "lease"];

fn group(id: &str, budget_max: Option<f64>, parent_id: Option<&str>) -> GroupRecord {
    GroupRecord {
        id: id.to_owned(),
        name: id.to_owned(),
        budget_max,
        budget_spent: 0.0,
        created_at: 0,
        deleted_at: None,
        account_ref: Some(ACCOUNT.to_owned()),
        bandwidth_micro_usd_per_gb: 0,
        parent_id: parent_id.map(str::to_owned),
        project_ref: parent_id.map(|_| PROJECT.to_owned()),
    }
}

fn key(group_id: &str) -> VirtualKeyRecord {
    VirtualKeyRecord {
        id: "k".to_owned(),
        name: "k".to_owned(),
        group_id: Some(group_id.to_owned()),
        budget_max: None,
        budget_spent: 0.0,
        rpm_limit: None,
        tpm_limit: None,
        expires_at: None,
        disabled: false,
        created_at: 0,
        deleted_at: None,
        external_ref: Some("lab-key".to_owned()),
        billed_micro: 0,
    }
}

/// lease > project > pool, listed child first (load order must not
/// matter), and key `k` in the pool.
fn chain(lease: Option<f64>, project: Option<f64>, pool: Option<f64>) -> AuthState {
    AuthState::load(
        vec![
            group("pool", pool, Some("project")),
            group("project", project, Some("lease")),
            group("lease", lease, None),
        ],
        vec![(hash_key("sk"), key("pool"))],
    )
}

fn spent(state: &AuthState, id: &str) -> i64 {
    state.group(id).expect("live group").spent_micro()
}

fn refused_scope(state: &AuthState, usd: f64) -> BudgetScope {
    let k = state.authenticate("sk", NOW).expect("key");
    match k.admit(NOW, 1, usd_to_micro(usd)) {
        Err(GatewayError::BudgetExceeded { scope }) => scope,
        Err(other) => panic!("not a budget refusal: {other:?}"),
        Ok(_) => panic!("admitted"),
    }
}

fn assert_nothing_held(state: &AuthState) {
    let k = state.authenticate("sk", NOW).expect("key");
    assert_eq!(k.spent_micro(), 0);
    for id in LEVELS {
        assert_eq!(spent(state, id), 0, "{id} kept a reservation");
    }
}

#[test]
fn each_level_refuses_with_its_own_scope_and_unwinds_everything() {
    let cases = [
        ((Some(10.0), Some(10.0), Some(1.0)), BudgetScope::Group),
        (
            (Some(10.0), Some(1.0), Some(10.0)),
            BudgetScope::ProjectGroup,
        ),
        (
            (Some(1.0), Some(10.0), Some(10.0)),
            BudgetScope::ParentGroup,
        ),
        // An uncapped pool and project are still bounded by the lease.
        ((Some(1.0), None, None), BudgetScope::ParentGroup),
    ];
    for ((lease, project, pool), want) in cases {
        let state = chain(lease, project, pool);
        assert_eq!(refused_scope(&state, 5.0), want);
        assert_nothing_held(&state);
    }
}

#[test]
fn settle_reaches_every_level_and_drop_refunds_every_level() {
    let state = chain(Some(10.0), Some(10.0), Some(10.0));
    let k = state.authenticate("sk", NOW).expect("key");
    let reservation = k.admit(NOW, 1, 500).expect("fits");
    for id in LEVELS {
        assert_eq!(spent(&state, id), 500, "{id} reserved");
    }
    reservation.settle(300, 1);
    assert_eq!(k.spent_micro(), 300);
    for id in LEVELS {
        assert_eq!(spent(&state, id), 300, "{id} settled");
    }
    drop(k.admit(NOW, 1, 700).expect("fits"));
    assert_eq!(k.spent_micro(), 300);
    for id in LEVELS {
        assert_eq!(spent(&state, id), 300, "{id} refunded");
    }
}

#[test]
fn bandwidth_is_charged_at_the_lease_rate_to_every_level() {
    let mut lease = group("lease", None, None);
    lease.bandwidth_micro_usd_per_gb = 2_000_000;
    let mut project = group("project", None, Some("lease"));
    project.bandwidth_micro_usd_per_gb = 9_000_000;
    let state = AuthState::load(
        vec![group("pool", None, Some("project")), project, lease],
        vec![(hash_key("sk"), key("pool"))],
    );
    let k = state.authenticate("sk", NOW).expect("key");
    k.add_bytes(500_000_000, 500_000_000); // 1 GB at $2/GB
    assert_eq!(k.spent_micro(), 2_000_000);
    for id in LEVELS {
        assert_eq!(spent(&state, id), 2_000_000, "{id}");
    }
}

#[test]
fn billing_goes_to_the_lease_account_and_names_the_project() {
    let state = chain(None, None, None);
    state.set_billing(Some(Arc::new(BillingPolicy {
        source: "eu-1".to_owned(),
    })));
    let k = state.authenticate("sk", NOW).expect("key");
    assert_eq!(k.root_group_id().as_deref(), Some("lease"));
    assert_eq!(k.provider_group_id().as_deref(), Some("project"));
    assert_eq!(
        k.virtual_models_scope().as_deref().map(String::as_str),
        Some(format!("{ACCOUNT}/{PROJECT}").as_str())
    );
    k.admit(NOW, 1, 700).expect("fits").settle(700, 1);
    let batch = state.drain_flush(1_000);
    let deltas = batch.deltas();
    assert_eq!(deltas.len(), 1);
    assert_eq!(deltas[0].account_ref, ACCOUNT);
    assert_eq!(deltas[0].project_ref.as_deref(), Some(PROJECT));
}

#[test]
fn a_key_in_a_project_group_resolves_through_it() {
    let state = AuthState::load(
        vec![
            group("lease", None, None),
            group("project", Some(1.0), Some("lease")),
        ],
        vec![(hash_key("sk"), key("project"))],
    );
    let k = state.authenticate("sk", NOW).expect("key");
    assert_eq!(k.provider_group_id().as_deref(), Some("project"));
    assert_eq!(k.root_group_id().as_deref(), Some("lease"));
    // The project group is the key's own group here: plain `Group` scope.
    assert_eq!(refused_scope(&state, 5.0), BudgetScope::Group);
}

#[test]
fn a_key_outside_projects_keeps_the_account_scope() {
    let mut lease = group("lease", None, None);
    lease.project_ref = None;
    let mut team = group("team", None, Some("lease"));
    team.project_ref = None;
    let state = AuthState::load(vec![lease, team], vec![(hash_key("sk"), key("team"))]);
    let k = state.authenticate("sk", NOW).expect("key");
    assert_eq!(k.provider_group_id().as_deref(), Some("lease"));
    assert_eq!(
        k.virtual_models_scope().as_deref().map(String::as_str),
        Some(ACCOUNT)
    );
}

#[test]
fn a_pool_whose_project_group_is_missing_fails_closed() {
    let state = AuthState::load(
        vec![
            group("lease", None, None),
            group("pool", None, Some("project")),
        ],
        vec![(hash_key("sk"), key("pool"))],
    );
    let k = state.authenticate("sk", NOW).expect("key");
    assert!(matches!(
        k.admit(NOW, 1, 100),
        Err(GatewayError::Internal(_))
    ));
    assert_eq!(k.spent_micro(), 0);
    assert_eq!(spent(&state, "pool"), 0);
}

#[test]
fn a_chain_deeper_than_three_levels_fails_closed() {
    // Only an out-of-band edit can write this; the gateway never serves it.
    let state = AuthState::load(
        vec![
            group("root", None, None),
            group("lease", None, Some("root")),
            group("project", None, Some("lease")),
            group("pool", None, Some("project")),
        ],
        vec![(hash_key("sk"), key("pool"))],
    );
    let k = state.authenticate("sk", NOW).expect("key");
    assert!(matches!(
        k.admit(NOW, 1, 100),
        Err(GatewayError::Internal(_))
    ));
    assert_eq!(k.spent_micro(), 0);
    for id in ["pool", "project", "lease", "root"] {
        assert_eq!(spent(&state, id), 0, "{id}");
    }
}

#[test]
fn lab_alerts_cover_the_project_group_and_the_pool_never_the_lease() {
    let state = chain(Some(1_000.0), Some(10.0), Some(12.0));
    state.set_billing(Some(Arc::new(BillingPolicy {
        source: "eu-1".to_owned(),
    })));
    state.set_lab_alerts(Some(Arc::new(LabAlerts::default())), &[]);
    let k = state.authenticate("sk", NOW).expect("key");
    // 6 of 12 for the pool, 6 of 10 for the project: 50% each.
    let cost = usd_to_micro(6.0);
    k.admit(NOW, 1, cost).expect("fits").settle(cost, 1);

    let batch = state.drain_flush(2_000);
    let mut subjects: Vec<(EventScope, String)> = batch
        .alerts()
        .iter()
        .map(|a| match &a.data {
            AlertData::Budget(b) => (b.scope, b.subject_id.clone()),
            other => panic!("not a budget alert: {other:?}"),
        })
        .collect();
    state.commit_flush(batch);
    subjects.sort_by(|a, b| a.1.cmp(&b.1));
    assert_eq!(
        subjects,
        [
            (EventScope::Group, "pool".to_owned()),
            (EventScope::Group, "project".to_owned()),
        ]
    );

    // The project group running out reports `budget.exhausted` for it.
    let k = state.authenticate("sk", NOW).expect("key");
    assert!(k.admit(NOW, 1, usd_to_micro(5.0)).is_err());
    let batch = state.drain_flush(3_000);
    let exhausted: Vec<_> = batch
        .alerts()
        .iter()
        .filter(|a| a.kind.as_str() == "budget.exhausted")
        .map(|a| match &a.data {
            AlertData::Budget(b) => b.subject_id.clone(),
            other => panic!("not a budget alert: {other:?}"),
        })
        .collect();
    assert_eq!(exhausted, ["project"]);
}
