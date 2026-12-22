//! Project groups in the store (ADR 029): where a `project_ref` may be set,
//! what a pool inherits, uniqueness per project, the lookups the admin
//! scope uses, and the per-project virtual-model documents.

use lumen_auth::store::{GroupListFilter, GroupPatch, KeyListFilter, KeyStore, NewGroup, NewKey};
use lumen_auth::AuthError;

const ACCOUNT: &str = "0192f3c1-7c2e-7b1a-9f00-3c9d2e4a5b61";
const P1: &str = "11111111-2222-4333-8444-555555555555";
const P2: &str = "66666666-7777-4888-8999-aaaaaaaaaaaa";
const EMPTY: &str = "empty";

fn group(name: &str) -> NewGroup {
    NewGroup {
        name: name.to_owned(),
        budget_max: Some(100.0),
        ..NewGroup::default()
    }
}

async fn lease(store: &KeyStore) -> String {
    store
        .create_group(NewGroup {
            account_ref: Some(ACCOUNT.to_owned()),
            ..group("lease")
        })
        .await
        .expect("lease")
        .id
}

async fn project(store: &KeyStore, lease: &str, project: &str) -> String {
    store
        .create_group(NewGroup {
            parent_id: Some(lease.to_owned()),
            project_ref: Some(project.to_owned()),
            ..group("project")
        })
        .await
        .expect("project group")
        .id
}

async fn child(
    store: &KeyStore,
    parent: &str,
) -> Result<lumen_auth::store::GroupRecord, AuthError> {
    store
        .create_group(NewGroup {
            parent_id: Some(parent.to_owned()),
            ..group("pool")
        })
        .await
}

#[tokio::test]
async fn a_project_group_takes_the_account_and_its_pools_inherit_both_refs() {
    let store = KeyStore::in_memory().await.expect("store");
    let lease = lease(&store).await;
    let upper = P1.to_ascii_uppercase();
    let project = store
        .create_group(NewGroup {
            parent_id: Some(lease.clone()),
            project_ref: Some(upper),
            ..group("project")
        })
        .await
        .expect("project group");
    assert_eq!(project.account_ref.as_deref(), Some(ACCOUNT));
    assert_eq!(
        project.project_ref.as_deref(),
        Some(P1),
        "canonical lowercase"
    );
    let pool = child(&store, &project.id).await.expect("pool");
    assert_eq!(pool.account_ref.as_deref(), Some(ACCOUNT));
    assert_eq!(pool.project_ref.as_deref(), Some(P1));
    assert_eq!(store.get_group(&pool.id).await.unwrap(), Some(pool.clone()));

    assert!(store.is_project_group(&project).await.unwrap());
    assert!(!store.is_project_group(&pool).await.unwrap(), "a pool");
    let lease_record = store.get_group(&lease).await.unwrap().unwrap();
    assert!(!store.is_project_group(&lease_record).await.unwrap());
    assert_eq!(
        store
            .find_project_group(ACCOUNT, P1)
            .await
            .unwrap()
            .map(|g| g.id),
        Some(project.id)
    );
    assert_eq!(store.find_project_group(ACCOUNT, P2).await.unwrap(), None);
}

#[tokio::test]
async fn project_ref_is_refused_anywhere_but_under_a_lease() {
    let store = KeyStore::in_memory().await.expect("store");
    let lease = lease(&store).await;
    let project_id = project(&store, &lease, P1).await;
    let bare = store.create_group(group("bare")).await.expect("bare").id;

    let with_project = |parent: &str| NewGroup {
        parent_id: Some(parent.to_owned()),
        project_ref: Some(P2.to_owned()),
        ..group("p")
    };
    // Under a project group (that would be a pool naming a project).
    let under_project = store.create_group(with_project(&project_id)).await;
    assert!(
        matches!(under_project, Err(AuthError::SubGroupRule(_))),
        "{under_project:?}"
    );
    // Under a top-level group with no account.
    let no_account = store.create_group(with_project(&bare)).await;
    assert!(
        matches!(no_account, Err(AuthError::SubGroupRule(_))),
        "{no_account:?}"
    );
    // Top level (validation, before the store).
    let top = NewGroup {
        project_ref: Some(P1.to_owned()),
        ..group("top")
    };
    assert!(top.validate().is_err());
    // A project ref is a UUID: anything else no project-scoped call (whose
    // header must be a UUID) could ever reach.
    for bad in ["a/b", "web", "", "11111111-2222-4333-8444-55555555555"] {
        let not_uuid = NewGroup {
            parent_id: Some(lease.clone()),
            project_ref: Some(bad.to_owned()),
            ..group("bad")
        };
        assert!(not_uuid.validate().is_err(), "{bad:?}");
    }
    let upper = NewGroup {
        parent_id: Some(lease.clone()),
        project_ref: Some(P2.to_ascii_uppercase()),
        ..group("upper")
    };
    assert!(upper.validate().is_ok(), "any case of a UUID");
    // A second live project group for the same project.
    let twice = store
        .create_group(NewGroup {
            parent_id: Some(lease.clone()),
            project_ref: Some(P1.to_owned()),
            ..group("again")
        })
        .await;
    assert!(
        matches!(twice, Err(AuthError::SubGroupRule(_))),
        "{twice:?}"
    );
    // Once deleted, the project may get a new one.
    store.delete_group(&project_id).await.expect("delete");
    project(&store, &lease, P1).await;
}

#[tokio::test]
async fn a_project_has_one_live_project_group_per_account_across_leases() {
    // `account_ref` is not unique across top-level groups: two of them may
    // carry the same account. A project group is still unique per
    // (account, project), or a project scope would span both and
    // `find_project_group` would silently pick one.
    let store = KeyStore::in_memory().await.expect("store");
    let first = lease(&store).await;
    let second = lease(&store).await;
    let kept = project(&store, &first, P1).await;
    for parent in [&first, &second] {
        let twice = store
            .create_group(NewGroup {
                parent_id: Some(parent.clone()),
                project_ref: Some(P1.to_ascii_uppercase()),
                ..group("again")
            })
            .await;
        assert!(
            matches!(twice, Err(AuthError::SubGroupRule(_))),
            "{twice:?}"
        );
    }
    // Another project of the account under the second lease is fine, and so
    // is the same project in another account.
    project(&store, &second, P2).await;
    let other_account = store
        .create_group(NewGroup {
            account_ref: Some("0192f3c1-7c2e-7b1a-9f00-000000000000".to_owned()),
            ..group("other lease")
        })
        .await
        .expect("other lease")
        .id;
    project(&store, &other_account, P1).await;
    // A pool carries the project_ref too, but it is not a project group: it
    // does not count against the project.
    child(&store, &kept).await.expect("pool");
    assert_eq!(
        store
            .find_project_group(ACCOUNT, P1)
            .await
            .unwrap()
            .map(|g| g.id),
        Some(kept.clone())
    );
    // Once deleted, the project may get a new one under the other lease.
    let pools = store
        .list_groups_filtered(&GroupListFilter {
            parent_id: Some(kept.clone()),
            ..GroupListFilter::default()
        })
        .await
        .unwrap();
    for pool in pools {
        store.delete_group(&pool.id).await.expect("delete pool");
    }
    store.delete_group(&kept).await.expect("delete");
    project(&store, &second, P1).await;
}

#[tokio::test]
async fn a_pool_cannot_have_children_and_project_ref_never_changes() {
    let store = KeyStore::in_memory().await.expect("store");
    let lease = lease(&store).await;
    let project_id = project(&store, &lease, P1).await;
    let pool = child(&store, &project_id).await.expect("pool");
    let deeper = child(&store, &pool.id).await;
    assert!(
        matches!(deeper, Err(AuthError::SubGroupRule(_))),
        "{deeper:?}"
    );

    for value in [None, Some(P2.to_owned())] {
        let patch = GroupPatch {
            project_ref: Some(value),
            ..GroupPatch::default()
        };
        assert!(patch.validate().is_err());
    }
    // A project group with a live pool cannot go.
    assert!(matches!(
        store.delete_group(&project_id).await.unwrap(),
        lumen_auth::store::DeleteGroupOutcome::HasSubGroups(1)
    ));
}

#[tokio::test]
async fn listings_filter_by_project() {
    let store = KeyStore::in_memory().await.expect("store");
    let lease = lease(&store).await;
    let p1 = project(&store, &lease, P1).await;
    let p2 = project(&store, &lease, P2).await;
    let pool1 = child(&store, &p1).await.expect("pool").id;
    for (name, group_id) in [("k1", &pool1), ("k2", &p2), ("k-lease", &lease)] {
        store
            .create_key(NewKey {
                name: name.to_owned(),
                group_id: Some(group_id.clone()),
                ..NewKey::default()
            })
            .await
            .expect("key");
    }

    let groups = store
        .list_groups_filtered(&GroupListFilter {
            scope_account_ref: Some(ACCOUNT.to_owned()),
            scope_project_ref: Some(P1.to_owned()),
            ..GroupListFilter::default()
        })
        .await
        .unwrap();
    let mut ids: Vec<_> = groups.into_iter().map(|g| g.id).collect();
    ids.sort();
    let mut want = vec![p1.clone(), pool1.clone()];
    want.sort();
    assert_eq!(ids, want);

    let keys = store
        .list_keys_filtered(&KeyListFilter {
            scope_account_ref: Some(ACCOUNT.to_owned()),
            scope_project_ref: Some(P2.to_owned()),
            ..KeyListFilter::default()
        })
        .await
        .unwrap();
    assert_eq!(
        keys.iter().map(|k| k.name.as_str()).collect::<Vec<_>>(),
        ["k2"]
    );
}

#[tokio::test]
async fn virtual_model_documents_are_per_project() {
    let store = KeyStore::in_memory().await.expect("store");
    let lease = lease(&store).await;
    project(&store, &lease, P1).await;
    store
        .save_account_virtual_models(ACCOUNT, "", "[0]", "h0", EMPTY, EMPTY)
        .await
        .unwrap();
    store
        .save_account_virtual_models(ACCOUNT, P1, "[1]", "h1", EMPTY, EMPTY)
        .await
        .unwrap();
    let wide = store
        .load_account_virtual_models(ACCOUNT, "")
        .await
        .unwrap()
        .unwrap();
    let p1 = store
        .load_account_virtual_models(ACCOUNT, P1)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (wide.document.as_str(), wide.scope_key()),
        ("[0]", ACCOUNT.to_owned())
    );
    assert_eq!(
        (p1.document.as_str(), p1.scope_key()),
        ("[1]", format!("{ACCOUNT}/{P1}"))
    );
    assert_eq!(
        store
            .load_account_virtual_models(ACCOUNT, P2)
            .await
            .unwrap(),
        None
    );
    // A stale If-Match on one project leaves the other documents alone.
    let stale = store
        .save_account_virtual_models(ACCOUNT, P1, "[9]", "h9", "h0", EMPTY)
        .await
        .unwrap();
    assert!(matches!(
        stale,
        lumen_auth::store::AccountModelsCas::Stale { current_hash } if current_hash == "h1"
    ));
    let rows = store.account_virtual_models_since(0).await.unwrap();
    assert_eq!(rows.len(), 2);
}

#[tokio::test]
async fn deleting_a_project_group_empties_its_virtual_models_only() {
    let store = KeyStore::in_memory().await.expect("store");
    let lease = lease(&store).await;
    let p1 = project(&store, &lease, P1).await;
    project(&store, &lease, P2).await;
    let pool = child(&store, &p1).await.expect("pool").id;
    for project in ["", P1, P2] {
        store
            .save_account_virtual_models(ACCOUNT, project, "[1]", "h1", EMPTY, EMPTY)
            .await
            .unwrap();
    }
    let before = store.account_virtual_models_generation().await.unwrap();
    // A pool carries the project_ref but is not the project group.
    store.delete_group(&pool).await.expect("delete pool");
    assert_eq!(
        store.account_virtual_models_generation().await.unwrap(),
        before
    );
    store.delete_group(&p1).await.expect("delete");
    let emptied = store
        .load_account_virtual_models(ACCOUNT, P1)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(emptied.document, lumen_auth::store::EMPTY_VIRTUAL_MODELS);
    assert_eq!(
        emptied.hash,
        blake3::hash(b"[]").to_hex().to_string(),
        "the version of a project that never wrote"
    );
    // A new generation, so the refresher of every process sees it.
    assert!(emptied.generation > before);
    let since = store.account_virtual_models_since(before).await.unwrap();
    assert_eq!(since.len(), 1);
    // The account-wide document and the other project are untouched.
    for project in ["", P2] {
        let row = store
            .load_account_virtual_models(ACCOUNT, project)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.document, "[1]", "{project:?}");
    }
}

/// A write that was waiting while the group was deleted must not leave
/// anything behind for it.
#[tokio::test]
async fn a_deleted_group_takes_no_new_team_key_fallback_or_virtual_models() {
    let store = KeyStore::in_memory().await.expect("store");
    let master = lumen_auth::crypto::MasterKey::from_env_value(&"a".repeat(64)).expect("master");
    let lease = lease(&store).await;
    let id = project(&store, &lease, P1).await;
    store.delete_group(&id).await.expect("delete");

    let key = store
        .add_group_provider_key(&id, "openai", "k", "sk-team-0001", &master)
        .await;
    assert!(matches!(key, Err(AuthError::UnknownGroup(_))), "{key:?}");
    let fallback = store.set_group_provider_fallback(&id, "openai", true).await;
    assert!(
        matches!(fallback, Err(AuthError::UnknownGroup(_))),
        "{fallback:?}"
    );
    let models = store
        .save_account_virtual_models(ACCOUNT, P1, "[1]", "h1", EMPTY, EMPTY)
        .await;
    assert!(
        matches!(models, Err(AuthError::UnknownGroup(_))),
        "{models:?}"
    );
    assert_eq!(
        store
            .load_group_provider_keys(&master)
            .await
            .expect("load")
            .len(),
        0
    );
    assert_eq!(
        store
            .group_provider_settings()
            .await
            .expect("settings")
            .len(),
        0
    );
}
