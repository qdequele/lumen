//! Integration tests for budget groups in the SQLite store (ADR 009):
//! CRUD round-trips, tombstone semantics, member-guarded deletion,
//! group-membership validation on key create/patch, and the group budget
//! flush - all against an in-memory SQLite database with the embedded
//! migrations applied, exactly as the server does at boot.

// Exact float literals stored and read back unchanged through SQLite REAL
// columns - strict equality is the correct assertion here.
#![allow(clippy::float_cmp)]

use lumen_auth::key::hash_key;
use lumen_auth::store::{DeleteGroupOutcome, GroupPatch, KeyPatch, KeyStore, NewGroup, NewKey};
use lumen_auth::AuthError;

fn new_group(name: &str) -> NewGroup {
    NewGroup {
        name: name.to_owned(),
        budget_max: Some(25.0),
        account_ref: None,
        parent_id: None,
        project_ref: None,
    }
}

fn member_key(name: &str, group_id: &str) -> NewKey {
    NewKey {
        name: name.to_owned(),
        group_id: Some(group_id.to_owned()),
        ..NewKey::default()
    }
}

#[tokio::test]
async fn create_group_returns_the_record_with_zero_spend() {
    let store = KeyStore::in_memory().await.expect("open store");
    let record = store
        .create_group(new_group("acme"))
        .await
        .expect("create group");

    assert!(!record.id.is_empty(), "a group gets an opaque id");
    assert_eq!(record.name, "acme");
    assert_eq!(record.budget_max, Some(25.0));
    assert_eq!(record.budget_spent, 0.0);
    assert!(record.deleted_at.is_none());

    let listed = store.list_groups(false).await.expect("list");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, record.id);
}

#[tokio::test]
async fn a_group_without_a_budget_is_a_pure_attribution_container() {
    // ADR 009 §1: budget_max = NULL means unlimited.
    let store = KeyStore::in_memory().await.expect("open store");
    let record = store
        .create_group(NewGroup {
            name: "tracking-only".to_owned(),
            budget_max: None,
            account_ref: None,
            parent_id: None,
            project_ref: None,
        })
        .await
        .expect("create group");
    assert_eq!(record.budget_max, None);
}

#[tokio::test]
async fn update_group_patches_only_provided_fields() {
    let store = KeyStore::in_memory().await.expect("open store");
    let record = store
        .create_group(new_group("patch-me"))
        .await
        .expect("create");

    let renamed = store
        .update_group(
            &record.id,
            GroupPatch {
                name: Some("renamed".to_owned()),
                ..GroupPatch::default()
            },
        )
        .await
        .expect("patch")
        .expect("group exists");
    assert_eq!(renamed.name, "renamed");
    assert_eq!(renamed.budget_max, Some(25.0), "untouched field survives");

    let raised = store
        .update_group(
            &record.id,
            GroupPatch {
                budget_max: Some(99.0),
                ..GroupPatch::default()
            },
        )
        .await
        .expect("patch")
        .expect("group exists");
    assert_eq!(raised.budget_max, Some(99.0));
    assert_eq!(raised.name, "renamed", "untouched field survives");
}

#[tokio::test]
async fn update_group_of_unknown_or_deleted_id_returns_none() {
    let store = KeyStore::in_memory().await.expect("open store");
    assert!(store
        .update_group("nope", GroupPatch::default())
        .await
        .expect("patch")
        .is_none());

    let record = store.create_group(new_group("dead")).await.expect("create");
    assert!(matches!(
        store.delete_group(&record.id).await.expect("delete"),
        DeleteGroupOutcome::Deleted(_)
    ));
    // A tombstone behaves like an unknown id: it cannot be resurrected.
    assert!(store
        .update_group(&record.id, GroupPatch::default())
        .await
        .expect("patch")
        .is_none());
}

#[tokio::test]
async fn delete_group_tombstones_and_stays_visible_on_request() {
    let store = KeyStore::in_memory().await.expect("open store");
    let keep = store.create_group(new_group("keep")).await.expect("keep");
    let drop = store.create_group(new_group("drop")).await.expect("drop");

    let outcome = store.delete_group(&drop.id).await.expect("delete");
    let DeleteGroupOutcome::Deleted(tombstone) = outcome else {
        panic!("expected the empty group to be deleted");
    };
    assert!(
        tombstone.deleted_at.is_some(),
        "tombstone carries a timestamp"
    );

    let visible = store.list_groups(false).await.expect("list");
    assert_eq!(visible.len(), 1);
    assert_eq!(visible[0].id, keep.id);

    let all = store.list_groups(true).await.expect("list all");
    assert_eq!(all.len(), 2);
    let listed_tombstone = all
        .iter()
        .find(|g| g.id == drop.id)
        .expect("tombstone listed");
    assert!(listed_tombstone.deleted_at.is_some());
}

#[tokio::test]
async fn delete_group_with_active_member_keys_reports_the_member_count() {
    let store = KeyStore::in_memory().await.expect("open store");
    let group = store.create_group(new_group("busy")).await.expect("create");
    store
        .create_key(member_key("m1", &group.id))
        .await
        .expect("m1");
    let (_, m2) = store
        .create_key(member_key("m2", &group.id))
        .await
        .expect("m2");

    assert!(matches!(
        store.delete_group(&group.id).await.expect("delete"),
        DeleteGroupOutcome::HasMembers(2)
    ));
    // The refusal wrote nothing: the group is still active.
    assert_eq!(store.list_groups(false).await.expect("list").len(), 1);

    // Tombstoned member keys stop counting: with one key soft-deleted, one
    // active member remains.
    store
        .delete_key(&m2.id)
        .await
        .expect("delete key")
        .expect("key exists");
    assert!(matches!(
        store.delete_group(&group.id).await.expect("delete"),
        DeleteGroupOutcome::HasMembers(1)
    ));
}

#[tokio::test]
async fn delete_group_succeeds_once_every_member_key_is_deleted() {
    let store = KeyStore::in_memory().await.expect("open store");
    let group = store
        .create_group(new_group("emptying"))
        .await
        .expect("create");
    let (_, member) = store
        .create_key(member_key("last", &group.id))
        .await
        .expect("member");

    assert!(matches!(
        store.delete_group(&group.id).await.expect("delete"),
        DeleteGroupOutcome::HasMembers(1)
    ));

    store
        .delete_key(&member.id)
        .await
        .expect("delete key")
        .expect("key exists");
    let DeleteGroupOutcome::Deleted(tombstone) =
        store.delete_group(&group.id).await.expect("delete")
    else {
        panic!("expected deletion once the last member key is tombstoned");
    };
    assert!(tombstone.deleted_at.is_some());
}

#[tokio::test]
async fn delete_group_of_unknown_or_already_deleted_id_is_not_found() {
    let store = KeyStore::in_memory().await.expect("open store");
    assert!(matches!(
        store.delete_group("nope").await.expect("delete"),
        DeleteGroupOutcome::NotFound
    ));

    let record = store
        .create_group(new_group("twice"))
        .await
        .expect("create");
    assert!(matches!(
        store.delete_group(&record.id).await.expect("delete"),
        DeleteGroupOutcome::Deleted(_)
    ));
    // A tombstone cannot be deleted twice.
    assert!(matches!(
        store.delete_group(&record.id).await.expect("delete again"),
        DeleteGroupOutcome::NotFound
    ));
}

#[tokio::test]
async fn create_key_with_unknown_or_deleted_group_is_refused_before_any_write() {
    let store = KeyStore::in_memory().await.expect("open store");

    let err = store
        .create_key(member_key("orphan", "nope"))
        .await
        .expect_err("an unknown group must refuse the create");
    assert!(matches!(err, AuthError::UnknownGroup(id) if id == "nope"));

    let group = store.create_group(new_group("gone")).await.expect("create");
    assert!(matches!(
        store.delete_group(&group.id).await.expect("delete"),
        DeleteGroupOutcome::Deleted(_)
    ));
    let err = store
        .create_key(member_key("orphan", &group.id))
        .await
        .expect_err("a deleted group is as unknown as a made-up one");
    assert!(matches!(err, AuthError::UnknownGroup(id) if id == group.id));

    // Refused BEFORE any write: no key row landed.
    assert_eq!(
        store.list_keys(false).await.expect("list"),
        [] as [lumen_auth::store::VirtualKeyRecord; 0]
    );
}

#[tokio::test]
async fn create_key_with_a_valid_group_persists_the_membership() {
    let store = KeyStore::in_memory().await.expect("open store");
    let group = store
        .create_group(new_group("home"))
        .await
        .expect("create group");
    let (plaintext, record) = store
        .create_key(member_key("member", &group.id))
        .await
        .expect("create key");
    assert_eq!(record.group_id, Some(group.id.clone()));

    // The membership rides every read path the gateway uses.
    let fetched = store
        .find_by_hash(&hash_key(plaintext.reveal()))
        .await
        .expect("lookup")
        .expect("key exists");
    assert_eq!(fetched.group_id, Some(group.id.clone()));

    let entries = store.load_auth_entries().await.expect("entries");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].1.group_id, Some(group.id.clone()));
}

#[tokio::test]
async fn key_patch_group_id_is_tri_state_absent_join_and_leave() {
    let store = KeyStore::in_memory().await.expect("open store");
    let g1 = store.create_group(new_group("g1")).await.expect("g1");
    let g2 = store.create_group(new_group("g2")).await.expect("g2");
    let (_, key) = store
        .create_key(member_key("mover", &g1.id))
        .await
        .expect("key");

    // Absent = unchanged: a patch that says nothing about group_id keeps it.
    let unchanged = store
        .update_key(&key.id, KeyPatch::default())
        .await
        .expect("patch")
        .expect("key exists");
    assert_eq!(unchanged.group_id, Some(g1.id.clone()));

    // A string = join that group.
    let moved = store
        .update_key(
            &key.id,
            KeyPatch {
                group_id: Some(Some(g2.id.clone())),
                ..KeyPatch::default()
            },
        )
        .await
        .expect("patch")
        .expect("key exists");
    assert_eq!(moved.group_id, Some(g2.id.clone()));

    // Explicit null = leave the group - the one deliberate exception to the
    // "patches cannot clear to NULL" rule (ADR 009 §6).
    let left = store
        .update_key(
            &key.id,
            KeyPatch {
                group_id: Some(None),
                ..KeyPatch::default()
            },
        )
        .await
        .expect("patch")
        .expect("key exists");
    assert_eq!(left.group_id, None);
}

#[tokio::test]
async fn key_patch_joining_an_unknown_or_deleted_group_is_refused() {
    let store = KeyStore::in_memory().await.expect("open store");
    let home = store.create_group(new_group("home")).await.expect("home");
    let (_, key) = store
        .create_key(member_key("loyal", &home.id))
        .await
        .expect("key");

    let err = store
        .update_key(
            &key.id,
            KeyPatch {
                group_id: Some(Some("nope".to_owned())),
                ..KeyPatch::default()
            },
        )
        .await
        .expect_err("an unknown group must refuse the patch");
    assert!(matches!(err, AuthError::UnknownGroup(id) if id == "nope"));

    let dead = store.create_group(new_group("dead")).await.expect("dead");
    assert!(matches!(
        store.delete_group(&dead.id).await.expect("delete"),
        DeleteGroupOutcome::Deleted(_)
    ));
    let err = store
        .update_key(
            &key.id,
            KeyPatch {
                group_id: Some(Some(dead.id.clone())),
                ..KeyPatch::default()
            },
        )
        .await
        .expect_err("a deleted group is refused too");
    assert!(matches!(err, AuthError::UnknownGroup(id) if id == dead.id));

    // Refused before any write: the membership is untouched.
    let entries = store.load_auth_entries().await.expect("entries");
    assert_eq!(entries[0].1.group_id, Some(home.id.clone()));
}

#[tokio::test]
async fn load_groups_returns_only_active_groups() {
    let store = KeyStore::in_memory().await.expect("open store");
    let live = store.create_group(new_group("live")).await.expect("live");
    let doomed = store
        .create_group(new_group("doomed"))
        .await
        .expect("doomed");
    assert!(matches!(
        store.delete_group(&doomed.id).await.expect("delete"),
        DeleteGroupOutcome::Deleted(_)
    ));

    // What a restarted gateway (or a reload) loads: tombstones excluded.
    let loaded = store.load_groups().await.expect("load");
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].id, live.id);
}

#[tokio::test]
async fn persist_group_budgets_survives_reload() {
    // Mirror of `persist_budgets_survives_reload` for keys: the flushed
    // group spend is what a restarted gateway reloads, so an exhausted pool
    // stays exhausted across a restart.
    let store = KeyStore::in_memory().await.expect("open store");
    let record = store
        .create_group(new_group("spender"))
        .await
        .expect("create");

    store
        .persist_group_budgets(&[(record.id.clone(), 12.5)])
        .await
        .expect("flush");

    let reloaded = store.load_groups().await.expect("load");
    assert_eq!(reloaded[0].budget_spent, 12.5);
    let listed = store.list_groups(false).await.expect("list");
    assert_eq!(listed[0].budget_spent, 12.5);
}

// ---- Atomic budget grants (prepaid top-ups) ---------------------------------
//
// A prepaid-credits control plane tops budgets up while traffic flows; a
// read-modify-write PATCH would race concurrent top-ups, so a grant is one
// atomic SQL increment (budget_max = budget_max + amount) on the active row.

#[tokio::test]
async fn grant_key_budget_adds_to_the_cap_and_leaves_spend_untouched() {
    let store = KeyStore::in_memory().await.expect("open store");
    let (plaintext, record) = store
        .create_key(NewKey {
            name: "topped-up".to_owned(),
            budget_max: Some(10.0),
            ..NewKey::default()
        })
        .await
        .expect("create key");
    // Accrue some spend first, so "spend untouched" is a real assertion.
    store
        .persist_budgets(&[(record.id.clone(), 2.0)])
        .await
        .expect("flush spend");

    let granted = store
        .grant_key_budget(&record.id, 5.0)
        .await
        .expect("grant")
        .expect("key exists");
    assert_eq!(granted.budget_max, Some(15.0), "10 + 5 = 15");
    assert_eq!(granted.budget_spent, 2.0, "a grant never touches spend");

    // Memory-independent read-back: the increment landed in SQLite, not in
    // some copy the grant call returned.
    let fetched = store
        .find_by_hash(&hash_key(plaintext.reveal()))
        .await
        .expect("lookup")
        .expect("key exists");
    assert_eq!(fetched.budget_max, Some(15.0));
    assert_eq!(fetched.budget_spent, 2.0);
}

#[tokio::test]
async fn grant_group_budget_adds_to_the_cap_and_leaves_spend_untouched() {
    let store = KeyStore::in_memory().await.expect("open store");
    let record = store
        .create_group(new_group("prepaid"))
        .await
        .expect("create group");
    // new_group carries a $25 cap; accrue $2.50 of pool spend first.
    store
        .persist_group_budgets(&[(record.id.clone(), 2.5)])
        .await
        .expect("flush spend");

    let granted = store
        .grant_group_budget(&record.id, 5.0)
        .await
        .expect("grant")
        .expect("group exists");
    assert_eq!(granted.budget_max, Some(30.0), "25 + 5 = 30");
    assert_eq!(granted.budget_spent, 2.5, "a grant never touches spend");

    // Memory-independent read-back: what a restarted gateway would load.
    let reloaded = store.load_groups().await.expect("load");
    assert_eq!(reloaded[0].budget_max, Some(30.0));
    assert_eq!(reloaded[0].budget_spent, 2.5);
}

#[tokio::test]
async fn sequential_grants_accumulate_on_the_same_row() {
    // Grants are increments, not sets: two top-ups sum on the stored cap.
    let store = KeyStore::in_memory().await.expect("open store");

    let (_, key) = store
        .create_key(NewKey {
            name: "accumulator".to_owned(),
            budget_max: Some(10.0),
            ..NewKey::default()
        })
        .await
        .expect("create key");
    store
        .grant_key_budget(&key.id, 5.0)
        .await
        .expect("grant")
        .expect("key exists");
    let key_after = store
        .grant_key_budget(&key.id, 2.5)
        .await
        .expect("grant")
        .expect("key exists");
    assert_eq!(key_after.budget_max, Some(17.5), "10 + 5 + 2.5 = 17.5");

    let group = store
        .create_group(NewGroup {
            name: "pool-accumulator".to_owned(),
            budget_max: Some(10.0),
            account_ref: None,
            parent_id: None,
            project_ref: None,
        })
        .await
        .expect("create group");
    store
        .grant_group_budget(&group.id, 5.0)
        .await
        .expect("grant")
        .expect("group exists");
    let group_after = store
        .grant_group_budget(&group.id, 2.5)
        .await
        .expect("grant")
        .expect("group exists");
    assert_eq!(group_after.budget_max, Some(17.5), "10 + 5 + 2.5 = 17.5");
}

#[tokio::test]
async fn grant_key_budget_of_unknown_or_deleted_id_returns_none() {
    let store = KeyStore::in_memory().await.expect("open store");
    assert!(store
        .grant_key_budget("nope", 5.0)
        .await
        .expect("grant")
        .is_none());

    let (_, key) = store
        .create_key(NewKey {
            name: "dead".to_owned(),
            budget_max: Some(10.0),
            ..NewKey::default()
        })
        .await
        .expect("create key");
    store
        .delete_key(&key.id)
        .await
        .expect("delete")
        .expect("key exists");
    // A tombstone behaves like an unknown id...
    assert!(store
        .grant_key_budget(&key.id, 5.0)
        .await
        .expect("grant")
        .is_none());
    // ...and its row is untouched: no increment landed on the tombstone.
    let all = store.list_keys(true).await.expect("list all");
    assert_eq!(all[0].budget_max, Some(10.0));
}

#[tokio::test]
async fn grant_group_budget_of_unknown_or_deleted_id_returns_none() {
    let store = KeyStore::in_memory().await.expect("open store");
    assert!(store
        .grant_group_budget("nope", 5.0)
        .await
        .expect("grant")
        .is_none());

    let group = store.create_group(new_group("dead")).await.expect("create");
    assert!(matches!(
        store.delete_group(&group.id).await.expect("delete"),
        DeleteGroupOutcome::Deleted(_)
    ));
    // A tombstone behaves like an unknown id...
    assert!(store
        .grant_group_budget(&group.id, 5.0)
        .await
        .expect("grant")
        .is_none());
    // ...and its row is untouched: no increment landed on the tombstone.
    let all = store.list_groups(true).await.expect("list all");
    assert_eq!(all[0].budget_max, Some(25.0));
}

#[tokio::test]
async fn grant_key_budget_to_an_uncapped_key_is_refused_and_writes_nothing() {
    // budget_max NULL means unlimited: adding credits to infinity is
    // meaningless, so the store refuses instead of silently no-opping - the
    // caller must PATCH a cap on first.
    let store = KeyStore::in_memory().await.expect("open store");
    let (_, key) = store
        .create_key(NewKey {
            name: "uncapped".to_owned(),
            ..NewKey::default()
        })
        .await
        .expect("create key");

    let err = store
        .grant_key_budget(&key.id, 5.0)
        .await
        .expect_err("an uncapped key must refuse the grant");
    assert!(matches!(err, AuthError::NoBudgetCap(id) if id == key.id));

    // The refusal wrote nothing: the row still has no cap and no spend.
    let rows = store.list_keys(false).await.expect("list");
    assert_eq!(rows[0].budget_max, None);
    assert_eq!(rows[0].budget_spent, 0.0);
}

#[tokio::test]
async fn grant_group_budget_to_an_uncapped_group_is_refused_and_writes_nothing() {
    let store = KeyStore::in_memory().await.expect("open store");
    let group = store
        .create_group(NewGroup {
            name: "tracking-only".to_owned(),
            budget_max: None,
            account_ref: None,
            parent_id: None,
            project_ref: None,
        })
        .await
        .expect("create group");

    let err = store
        .grant_group_budget(&group.id, 5.0)
        .await
        .expect_err("an uncapped group must refuse the grant");
    assert!(matches!(err, AuthError::NoBudgetCap(id) if id == group.id));

    // The refusal wrote nothing: the row still has no cap and no spend.
    let rows = store.list_groups(false).await.expect("list");
    assert_eq!(rows[0].budget_max, None);
    assert_eq!(rows[0].budget_spent, 0.0);
}

#[tokio::test]
async fn bandwidth_charge_is_flushed_to_key_and_group_rows() {
    // The bandwidth charge lands in spent only, and the existing flush paths
    // (`persist_flush` for the key, `persist_group_budgets` for the pool)
    // persist it: after a reload the stored spend includes it.
    let store = KeyStore::in_memory().await.expect("open store");
    let group = store.create_group(new_group("bw")).await.expect("group");
    store
        .update_group(
            &group.id,
            GroupPatch {
                bandwidth_micro_usd_per_gb: Some(100_000),
                ..GroupPatch::default()
            },
        )
        .await
        .expect("patch")
        .expect("group exists");
    let (plaintext, key) = store
        .create_key(member_key("m", &group.id))
        .await
        .expect("key");

    let state = lumen_auth::state::AuthState::load(
        store.load_groups().await.expect("groups"),
        store.load_auth_entries().await.expect("entries"),
    );
    let entry = state
        .authenticate(plaintext.reveal(), 0)
        .expect("authenticates");
    entry.add_bytes(400_000_000, 600_000_000);

    let batch = state.drain_flush(1_000);
    store
        .persist_flush(&batch.rows(), &[])
        .await
        .expect("persist key");
    state.commit_flush(batch);
    store
        .persist_group_budgets(&state.drain_dirty_groups())
        .await
        .expect("persist group");

    // 1 GB at 100000 micro-USD/GB = $0.10.
    let stored_key = store.get_key(&key.id).await.expect("get").expect("key");
    assert_eq!(stored_key.budget_spent, 0.1);
    let stored_group = store
        .get_group(&group.id)
        .await
        .expect("get")
        .expect("group");
    assert_eq!(stored_group.budget_spent, 0.1);
    assert_eq!(stored_group.bandwidth_micro_usd_per_gb, 100_000);
}

// ---- Sub-groups (ADR 020) ---------------------------------------------------

const ACCOUNT: &str = "0192f3c1-7c2e-7b1a-9f00-3c9d2e4a5b61";

fn sub_group(name: &str, parent_id: &str) -> NewGroup {
    NewGroup {
        parent_id: Some(parent_id.to_owned()),
        project_ref: None,
        ..new_group(name)
    }
}

#[tokio::test]
async fn a_sub_group_takes_its_parents_account_and_round_trips_parent_id() {
    let store = KeyStore::in_memory().await.expect("open store");
    let team = store
        .create_group(NewGroup {
            account_ref: Some(ACCOUNT.to_owned()),
            ..new_group("team")
        })
        .await
        .expect("team");
    let sub = store
        .create_group(sub_group("staging", &team.id))
        .await
        .expect("sub-group");
    assert_eq!(sub.parent_id.as_deref(), Some(team.id.as_str()));
    assert_eq!(sub.account_ref.as_deref(), Some(ACCOUNT));
    let read = store.get_group(&sub.id).await.expect("get").expect("live");
    assert_eq!(read, sub);
    assert!(read.is_sub_group() && !team.is_sub_group());
}

#[tokio::test]
async fn groups_nest_at_most_three_levels_deep() {
    // ADR 029: a parent may have a parent only when that one is top-level.
    let store = KeyStore::in_memory().await.expect("open store");
    let team = store.create_group(new_group("team")).await.expect("team");
    let sub = store
        .create_group(sub_group("sub", &team.id))
        .await
        .expect("sub");
    let pool = store
        .create_group(sub_group("pool", &sub.id))
        .await
        .expect("a third level");
    assert_eq!(pool.parent_id.as_deref(), Some(sub.id.as_str()));
    let deeper = store.create_group(sub_group("deeper", &pool.id)).await;
    assert!(
        matches!(deeper, Err(AuthError::SubGroupRule(_))),
        "{deeper:?}"
    );
}

#[tokio::test]
async fn an_unknown_or_deleted_parent_is_an_unknown_group() {
    let store = KeyStore::in_memory().await.expect("open store");
    let missing = store.create_group(sub_group("sub", "nope")).await;
    assert!(matches!(missing, Err(AuthError::UnknownGroup(id)) if id == "nope"));

    let gone = store.create_group(new_group("gone")).await.expect("group");
    store.delete_group(&gone.id).await.expect("delete");
    let tombstoned = store.create_group(sub_group("sub", &gone.id)).await;
    assert!(matches!(tombstoned, Err(AuthError::UnknownGroup(_))));
}

#[test]
fn a_sub_group_cannot_name_an_account_and_a_patch_cannot_move_a_group() {
    let with_ref = NewGroup {
        account_ref: Some(ACCOUNT.to_owned()),
        ..sub_group("sub", "team")
    };
    assert!(with_ref.validate().is_err());
    let reparent = GroupPatch {
        parent_id: Some(Some("other".to_owned())),
        project_ref: None,
        ..GroupPatch::default()
    };
    assert!(reparent.validate().is_err());
    let detach = GroupPatch {
        parent_id: Some(None),
        project_ref: None,
        ..GroupPatch::default()
    };
    assert!(detach.validate().is_err());
}

#[tokio::test]
async fn billing_fields_are_the_parents() {
    let store = KeyStore::in_memory().await.expect("open store");
    let team = store
        .create_group(NewGroup {
            account_ref: Some(ACCOUNT.to_owned()),
            ..new_group("team")
        })
        .await
        .expect("team");
    let sub = store
        .create_group(sub_group("sub", &team.id))
        .await
        .expect("sub");

    for patch in [
        GroupPatch {
            account_ref: Some(None),
            ..GroupPatch::default()
        },
        GroupPatch {
            bandwidth_micro_usd_per_gb: Some(1),
            ..GroupPatch::default()
        },
    ] {
        let refused = store.update_group(&sub.id, patch).await;
        assert!(
            matches!(refused, Err(AuthError::SubGroupRule(_))),
            "{refused:?}"
        );
    }
    // The parent cannot re-point its account while a sub-group bills to it...
    let moved = store
        .update_group(
            &team.id,
            GroupPatch {
                account_ref: Some(None),
                ..GroupPatch::default()
            },
        )
        .await;
    assert!(
        matches!(moved, Err(AuthError::SubGroupRule(_))),
        "{moved:?}"
    );
    // ...but its budget and rate stay the control plane's to set.
    let updated = store
        .update_group(
            &team.id,
            GroupPatch {
                budget_max: Some(40.0),
                bandwidth_micro_usd_per_gb: Some(5),
                ..GroupPatch::default()
            },
        )
        .await
        .expect("update")
        .expect("live");
    assert_eq!(updated.budget_max, Some(40.0));
    // A sub-group's own name and budget are freely editable.
    let renamed = store
        .update_group(
            &sub.id,
            GroupPatch {
                name: Some("staging".to_owned()),
                budget_max: Some(3.0),
                ..GroupPatch::default()
            },
        )
        .await
        .expect("update")
        .expect("live");
    assert_eq!(
        (renamed.name.as_str(), renamed.budget_max),
        ("staging", Some(3.0))
    );
}

#[tokio::test]
async fn a_parent_with_live_sub_groups_cannot_be_deleted() {
    let store = KeyStore::in_memory().await.expect("open store");
    let team = store.create_group(new_group("team")).await.expect("team");
    let sub = store
        .create_group(sub_group("sub", &team.id))
        .await
        .expect("sub");
    assert_eq!(
        store.delete_group(&team.id).await.expect("delete"),
        DeleteGroupOutcome::HasSubGroups(1)
    );
    assert!(matches!(
        store.delete_group(&sub.id).await.expect("delete sub"),
        DeleteGroupOutcome::Deleted(_)
    ));
    assert!(matches!(
        store.delete_group(&team.id).await.expect("delete team"),
        DeleteGroupOutcome::Deleted(_)
    ));
}
