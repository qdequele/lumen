//! Integration tests for the SQLite key store (M5 §5.1).
//!
//! Everything runs against an in-memory SQLite database with the embedded
//! migrations applied, exactly as the server does at boot.

// Exact float literals stored and read back unchanged through SQLite REAL
// columns - strict equality is the correct assertion here.
#![allow(clippy::float_cmp)]

use lumen_auth::crypto::MasterKey;
use lumen_auth::events::{EventKind, WebhookSettings};
use lumen_auth::key::hash_key;
use lumen_auth::store::{
    ConfigCasOutcome, KeyPatch, KeyStore, NewKey, UsageFilter, UsageGroupBy, UsageRecord,
};

fn new_key(name: &str) -> NewKey {
    NewKey {
        name: name.to_owned(),
        group_id: None,
        budget_max: Some(10.0),
        rpm_limit: Some(60),
        tpm_limit: Some(100_000),
        expires_at: None,
        external_ref: None,
    }
}

fn usage(key_id: &str, ts: i64) -> UsageRecord {
    UsageRecord {
        key_id: Some(key_id.to_owned()),
        group_id: None,
        model: "gpt-test".to_owned(),
        model_used: "gpt-test".to_owned(),
        route: None,
        provider: "openai".to_owned(),
        capability: "chat".to_owned(),
        tokens_in: 12,
        tokens_out: 34,
        search_units: None,
        cached_tokens: None,
        reasoning_tokens: None,
        cache_write_tokens: None,
        media_count: 0,
        media_bytes: 0,
        estimated: false,
        cost: 0.001,
        latency_ms: 42,
        status: 200,
        metadata: None,
        ts,
    }
}

/// Issue #99: the token-breakdown columns persist and read back, and an
/// absent breakdown stays NULL (never a fabricated 0) - ADR 003.
#[tokio::test]
async fn usage_log_persists_token_breakdown_and_keeps_absent_null() {
    let store = KeyStore::in_memory().await.expect("open store");
    let mut with_breakdown = usage("key-a", 100);
    with_breakdown.cached_tokens = Some(64);
    with_breakdown.reasoning_tokens = Some(30);
    with_breakdown.cache_write_tokens = Some(8);
    let without = usage("key-b", 200); // all breakdown fields None
    store
        .insert_usage(&[with_breakdown, without])
        .await
        .expect("insert");

    let dump = store.debug_dump().await.expect("dump");
    // The reported breakdown round-trips as concrete integers.
    assert!(
        dump.contains("|64|30|8|"),
        "breakdown values missing:\n{dump}"
    );
    // The absent row keeps NULLs, not zeros.
    assert!(
        dump.contains("|NULL|NULL|NULL|"),
        "absent breakdown should be NULL:\n{dump}"
    );
}

#[tokio::test]
async fn create_key_returns_plaintext_once_and_stores_only_the_hash() {
    let store = KeyStore::in_memory().await.expect("open store");
    let (plaintext, record) = store.create_key(new_key("ci")).await.expect("create");

    // The plaintext has the documented shape: `fg-` + 64 hex chars (32 bytes).
    let revealed = plaintext.reveal();
    assert!(revealed.starts_with("fg-"), "prefix");
    assert_eq!(revealed.len(), 3 + 64, "fg- + 32 random bytes hex");

    // The record never carries the plaintext, and the stored hash matches.
    let fetched = store
        .find_by_hash(&hash_key(revealed))
        .await
        .expect("lookup")
        .expect("key exists");
    assert_eq!(fetched.id, record.id);
    assert_eq!(fetched.name, "ci");
    assert_eq!(fetched.budget_max, Some(10.0));
    assert_eq!(fetched.budget_spent, 0.0);
    assert_eq!(fetched.rpm_limit, Some(60));
    assert_eq!(fetched.tpm_limit, Some(100_000));
    assert!(!fetched.disabled);

    // Acceptance criterion 5 (DB half): the plaintext key appears nowhere in
    // the database - not in the keys table, not anywhere else.
    assert!(
        !store.debug_dump().await.expect("dump").contains(revealed),
        "plaintext virtual key must never be stored"
    );
}

#[tokio::test]
async fn plaintext_key_debug_output_is_redacted() {
    let store = KeyStore::in_memory().await.expect("open store");
    let (plaintext, _) = store.create_key(new_key("dbg")).await.expect("create");
    let debugged = format!("{plaintext:?}");
    assert!(!debugged.contains(plaintext.reveal()), "Debug must redact");
    assert!(debugged.contains("REDACTED"));
}

#[tokio::test]
async fn find_by_hash_misses_return_none() {
    let store = KeyStore::in_memory().await.expect("open store");
    let miss = store
        .find_by_hash(&hash_key("fg-does-not-exist"))
        .await
        .expect("lookup");
    assert!(miss.is_none());
}

#[tokio::test]
async fn list_keys_returns_all_records() {
    let store = KeyStore::in_memory().await.expect("open store");
    store.create_key(new_key("a")).await.expect("a");
    store.create_key(new_key("b")).await.expect("b");
    let all = store.list_keys(false).await.expect("list");
    assert_eq!(all.len(), 2);
}

#[tokio::test]
async fn delete_key_tombstones_without_touching_usage_history() {
    let store = KeyStore::in_memory().await.expect("open store");
    let (plaintext, record) = store.create_key(new_key("gone")).await.expect("create");
    store
        .insert_usage(&[usage(&record.id, 1)])
        .await
        .expect("usage");

    let deleted = store
        .delete_key(&record.id)
        .await
        .expect("delete")
        .expect("key exists");
    assert!(
        deleted.deleted_at.is_some(),
        "tombstone carries a timestamp"
    );

    // Soft delete: the usage history keeps its key_id attribution.
    assert_eq!(store.count_usage().await.expect("count"), 1);
    // The hash no longer authenticates...
    assert!(store
        .find_by_hash(&hash_key(plaintext.reveal()))
        .await
        .expect("lookup")
        .is_none());
    // ...and a restarted gateway would not load the key either.
    assert_eq!(
        store.load_auth_entries().await.expect("entries"),
        [] as [(std::string::String, lumen_auth::store::VirtualKeyRecord); 0]
    );
}

#[tokio::test]
async fn deleted_keys_are_hidden_from_the_default_list_but_visible_on_request() {
    let store = KeyStore::in_memory().await.expect("open store");
    let (_, keep) = store.create_key(new_key("keep")).await.expect("keep");
    let (_, drop) = store.create_key(new_key("drop")).await.expect("drop");
    store
        .delete_key(&drop.id)
        .await
        .expect("delete")
        .expect("key exists");

    let visible = store.list_keys(false).await.expect("list");
    assert_eq!(visible.len(), 1);
    assert_eq!(visible[0].id, keep.id);

    let all = store.list_keys(true).await.expect("list all");
    assert_eq!(all.len(), 2);
    let tombstone = all.iter().find(|k| k.id == drop.id).expect("tombstone");
    assert!(tombstone.deleted_at.is_some());
}

#[tokio::test]
async fn a_deleted_key_rejects_further_patch_delete_and_rotate() {
    let store = KeyStore::in_memory().await.expect("open store");
    let (_, record) = store.create_key(new_key("dead")).await.expect("create");
    store
        .delete_key(&record.id)
        .await
        .expect("delete")
        .expect("key exists");

    // A tombstone behaves like an unknown id: it cannot be resurrected.
    assert!(store
        .update_key(&record.id, KeyPatch::default())
        .await
        .expect("patch")
        .is_none());
    assert!(store
        .delete_key(&record.id)
        .await
        .expect("delete")
        .is_none());
    assert!(store
        .rotate_key(&record.id)
        .await
        .expect("rotate")
        .is_none());
}

#[tokio::test]
async fn rotate_key_swaps_the_hash_and_preserves_the_record() {
    let store = KeyStore::in_memory().await.expect("open store");
    let (old_plaintext, record) = store.create_key(new_key("spin")).await.expect("create");
    store
        .persist_budgets(&[(record.id.clone(), 4.5)])
        .await
        .expect("flush");

    let (new_plaintext, rotated) = store
        .rotate_key(&record.id)
        .await
        .expect("rotate")
        .expect("key exists");

    // Same generation contract as creation, and a genuinely new secret.
    assert!(new_plaintext.reveal().starts_with("fg-"));
    assert_eq!(new_plaintext.reveal().len(), 3 + 64);
    assert_ne!(new_plaintext.reveal(), old_plaintext.reveal());

    // Identity, budgets, spend and limits are all preserved.
    assert_eq!(rotated.id, record.id);
    assert_eq!(rotated.name, "spin");
    assert_eq!(rotated.budget_max, Some(10.0));
    assert_eq!(rotated.budget_spent, 4.5);
    assert_eq!(rotated.rpm_limit, Some(60));

    // The old hash stops resolving; the new one resolves to the same record.
    assert!(store
        .find_by_hash(&hash_key(old_plaintext.reveal()))
        .await
        .expect("old lookup")
        .is_none());
    let via_new = store
        .find_by_hash(&hash_key(new_plaintext.reveal()))
        .await
        .expect("new lookup")
        .expect("key exists");
    assert_eq!(via_new.id, record.id);

    // Neither plaintext ever lands at rest.
    let dump = store.debug_dump().await.expect("dump");
    assert!(!dump.contains(old_plaintext.reveal()));
    assert!(!dump.contains(new_plaintext.reveal()));
}

#[tokio::test]
async fn rotate_of_unknown_key_returns_none() {
    let store = KeyStore::in_memory().await.expect("open store");
    assert!(store.rotate_key("nope").await.expect("rotate").is_none());
}

#[tokio::test]
async fn patch_updates_only_provided_fields() {
    let store = KeyStore::in_memory().await.expect("open store");
    let (_, record) = store.create_key(new_key("patch-me")).await.expect("create");

    let updated = store
        .update_key(
            &record.id,
            KeyPatch {
                disabled: Some(true),
                budget_max: Some(99.0),
                ..KeyPatch::default()
            },
        )
        .await
        .expect("patch")
        .expect("key exists");

    assert!(updated.disabled);
    assert_eq!(updated.budget_max, Some(99.0));
    // Untouched fields survive.
    assert_eq!(updated.name, "patch-me");
    assert_eq!(updated.rpm_limit, Some(60));
}

#[tokio::test]
async fn patch_of_unknown_key_returns_none() {
    let store = KeyStore::in_memory().await.expect("open store");
    let missing = store
        .update_key("nope", KeyPatch::default())
        .await
        .expect("patch");
    assert!(missing.is_none());
}

#[tokio::test]
async fn persist_budgets_survives_reload() {
    // Acceptance criterion 6: spent budgets flushed to the DB are what a
    // restarted gateway reloads - an exhausted key stays exhausted.
    let store = KeyStore::in_memory().await.expect("open store");
    let (_, record) = store.create_key(new_key("spender")).await.expect("create");

    store
        .persist_budgets(&[(record.id.clone(), 10.0)])
        .await
        .expect("flush");

    let reloaded = store.list_keys(false).await.expect("list");
    assert_eq!(reloaded[0].budget_spent, 10.0);
}

#[tokio::test]
async fn usage_batch_insert_and_retention_purge() {
    let store = KeyStore::in_memory().await.expect("open store");
    let (_, record) = store.create_key(new_key("logger")).await.expect("create");

    let old_ts = 1_000;
    let new_ts = 2_000_000;
    store
        .insert_usage(&[usage(&record.id, old_ts), usage(&record.id, new_ts)])
        .await
        .expect("insert");
    assert_eq!(store.count_usage().await.expect("count"), 2);

    // Purge everything strictly older than the cutoff.
    let purged = store
        .purge_usage_older_than(1_500_000)
        .await
        .expect("purge");
    assert_eq!(purged, 1);
    assert_eq!(store.count_usage().await.expect("count"), 1);
}

/// Insert `count` usage rows with `ts` = 1..=count.
async fn seed_usage_rows(store: &KeyStore, count: i64) {
    sqlx::query(
        "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n WHERE x < ?) \
         INSERT INTO usage_log (model, capability, tokens_in, tokens_out, latency_ms, status, ts) \
         SELECT 'm', 'chat', 1, 1, 1, 200, x FROM n",
    )
    .bind(count)
    .execute(store.pool())
    .await
    .expect("seed usage rows");
}

#[tokio::test]
async fn the_retention_purge_deletes_every_old_row_across_chunks() {
    use lumen_auth::store::USAGE_PURGE_CHUNK;
    let store = KeyStore::in_memory().await.expect("open store");
    // Two full chunks and a partial one past the cutoff, three rows inside.
    let old = 2 * USAGE_PURGE_CHUNK + 1;
    seed_usage_rows(&store, old + 3).await;

    let purged = store.purge_usage_older_than(old + 1).await.expect("purge");
    assert_eq!(purged, old.unsigned_abs());
    assert_eq!(store.count_usage().await.expect("count"), 3);
    assert_eq!(
        store.purge_usage_older_than(old + 1).await.expect("purge"),
        0
    );
}

#[tokio::test]
async fn the_retention_purge_commits_chunk_by_chunk() {
    use lumen_auth::store::USAGE_PURGE_CHUNK;
    // One unbounded DELETE holds the SQLite write lock for the whole table
    // scan. Chunked, each statement commits on its own: when a later chunk
    // fails, the earlier ones stay deleted. The failure is forced on the
    // newest old row, which the oldest-first purge reaches last.
    let store = KeyStore::in_memory().await.expect("open store");
    let old = 2 * USAGE_PURGE_CHUNK + 1;
    seed_usage_rows(&store, old).await;
    sqlx::query("UPDATE usage_log SET status = 599 WHERE ts = ?")
        .bind(old)
        .execute(store.pool())
        .await
        .expect("mark the newest old row");
    sqlx::query(
        "CREATE TRIGGER refuse_last BEFORE DELETE ON usage_log WHEN OLD.status = 599 \
         BEGIN SELECT RAISE(ABORT, 'delete refused'); END",
    )
    .execute(store.pool())
    .await
    .expect("create trigger");

    assert!(store.purge_usage_older_than(old + 1).await.is_err());
    assert_eq!(
        store.count_usage().await.expect("count"),
        1,
        "the two full chunks before the failing statement must already be committed"
    );
}

#[tokio::test]
async fn usage_metadata_column_roundtrips_json() {
    let store = KeyStore::in_memory().await.expect("open store");
    let mut rec = usage("k", 1);
    rec.key_id = None;
    rec.metadata = Some(r#"{"team":"search"}"#.to_owned());
    store.insert_usage(&[rec]).await.expect("insert");
    let dump = store.debug_dump().await.expect("dump");
    assert!(dump.contains(r#"{"team":"search"}"#));
}

#[tokio::test]
async fn usage_summary_aggregates_filters_and_groups() {
    let store = KeyStore::in_memory().await.expect("open store");
    let mut chat = usage("key-a", 100);
    chat.estimated = true; // locally estimated counts
    let mut embed = usage("key-b", 200);
    embed.capability = "embed".to_owned();
    embed.model = "embed-small".to_owned();
    embed.model_used = "embed-small".to_owned();
    embed.provider = "tei".to_owned();
    embed.tokens_in = 3;
    embed.tokens_out = 0;
    embed.cost = 0.5;
    let outside = usage("key-a", 900); // outside the window below
    store
        .insert_usage(&[chat, embed, outside])
        .await
        .expect("seed");

    let filter = UsageFilter {
        since: 0,
        until: 500,
        limit: 10,
        ..UsageFilter::default()
    };

    // Grouped by provider: two groups, each with its own aggregates.
    let groups = store
        .usage_summary(&filter, UsageGroupBy::Provider)
        .await
        .expect("summary");
    assert_eq!(groups.len(), 2);
    let openai = groups
        .iter()
        .find(|g| g.group == "openai")
        .expect("openai group");
    assert_eq!(openai.requests, 1);
    assert_eq!(openai.tokens_in, 12);
    assert_eq!(openai.tokens_out, 34);
    assert_eq!(openai.estimated_requests, 1);
    let tei = groups.iter().find(|g| g.group == "tei").expect("tei group");
    assert_eq!(tei.requests, 1);
    assert_eq!(tei.estimated_requests, 0);
    assert_eq!(tei.cost, 0.5);

    // Filtered by capability: only the embed row remains.
    let embed_only = store
        .usage_summary(
            &UsageFilter {
                capability: Some("embed".to_owned()),
                ..filter.clone()
            },
            UsageGroupBy::Model,
        )
        .await
        .expect("summary");
    assert_eq!(embed_only.len(), 1);
    assert_eq!(embed_only[0].group, "embed-small");

    // Filtered by key id.
    let key_a = store
        .usage_summary(
            &UsageFilter {
                key_id: Some("key-a".to_owned()),
                ..filter.clone()
            },
            UsageGroupBy::KeyId,
        )
        .await
        .expect("summary");
    assert_eq!(key_a.len(), 1);
    assert_eq!(key_a[0].group, "key-a");
    assert_eq!(key_a[0].requests, 1);
}

#[tokio::test]
async fn usage_summary_groups_by_model_used_separately_from_model() {
    // A fallback-served request: requested "gpt-test", served by "gpt-mini".
    let store = KeyStore::in_memory().await.expect("open store");
    let mut fell_back = usage("k", 100);
    fell_back.model_used = "gpt-mini".to_owned();
    store
        .insert_usage(&[usage("k", 100), fell_back])
        .await
        .expect("seed");

    let filter = UsageFilter {
        since: 0,
        until: 200,
        limit: 10,
        ..UsageFilter::default()
    };
    let by_model = store
        .usage_summary(&filter, UsageGroupBy::Model)
        .await
        .expect("summary");
    assert_eq!(by_model.len(), 1, "both requested the same model");
    let by_model_used = store
        .usage_summary(&filter, UsageGroupBy::ModelUsed)
        .await
        .expect("summary");
    assert_eq!(by_model_used.len(), 2, "but two different models served");
    assert!(by_model_used.iter().any(|g| g.group == "gpt-mini"));
}

#[tokio::test]
async fn usage_summary_orders_by_cost_and_honors_the_limit() {
    let store = KeyStore::in_memory().await.expect("open store");
    let mut rows = Vec::new();
    for (model, cost) in [("a", 1.0), ("b", 3.0), ("c", 2.0)] {
        let mut r = usage("k", 100);
        r.model = model.to_owned();
        r.cost = cost;
        rows.push(r);
    }
    store.insert_usage(&rows).await.expect("seed");

    let groups = store
        .usage_summary(
            &UsageFilter {
                since: 0,
                until: 1_000,
                limit: 2,
                ..UsageFilter::default()
            },
            UsageGroupBy::Model,
        )
        .await
        .expect("summary");
    assert_eq!(groups.len(), 2, "limit bounds the result size");
    assert_eq!(groups[0].group, "b", "most expensive first");
    assert_eq!(groups[1].group, "c");
}

#[tokio::test]
async fn provider_keys_are_encrypted_at_rest_and_roundtrip() {
    let store = KeyStore::in_memory().await.expect("open store");
    let master = MasterKey::from_env_value(&"a".repeat(64)).expect("master key");

    store
        .store_provider_key("openai", "sk-super-secret", &master)
        .await
        .expect("store");

    // Ciphertext at rest: the plaintext never appears in the DB.
    let dump = store.debug_dump().await.expect("dump");
    assert!(!dump.contains("sk-super-secret"));

    let loaded = store
        .load_provider_key("openai", &master)
        .await
        .expect("load")
        .expect("present");
    assert_eq!(loaded, "sk-super-secret");

    // A different master key cannot decrypt.
    let wrong = MasterKey::from_env_value(&"b".repeat(64)).expect("master key");
    assert!(store.load_provider_key("openai", &wrong).await.is_err());
}

#[tokio::test]
async fn expired_and_disabled_flags_load_correctly() {
    let store = KeyStore::in_memory().await.expect("open store");
    let (_, record) = store
        .create_key(NewKey {
            expires_at: Some(123),
            ..new_key("expiring")
        })
        .await
        .expect("create");
    store
        .update_key(
            &record.id,
            KeyPatch {
                disabled: Some(true),
                ..KeyPatch::default()
            },
        )
        .await
        .expect("patch");

    let all = store.list_keys(false).await.expect("list");
    assert_eq!(all[0].expires_at, Some(123));
    assert!(all[0].disabled);
}

#[tokio::test]
async fn usage_export_pages_by_cursor_without_gaps_or_repeats() {
    let store = KeyStore::in_memory().await.expect("open store");
    let (_plaintext, record) = store
        .create_key(new_key("exporter"))
        .await
        .expect("create key");
    let id = record.id;
    let batch: Vec<_> = (0..5).map(|i| usage(&id, 1_000 + i)).collect();
    store.insert_usage(&batch).await.expect("seed usage");

    let first = store
        .usage_export(0, i64::MAX, None, 2, None, None)
        .await
        .expect("first page");
    assert_eq!(first.len(), 2);

    let cursor = first.last().map(|row| row.id).expect("a last row");
    let second = store
        .usage_export(0, i64::MAX, Some(cursor), 2, None, None)
        .await
        .expect("second page");
    assert_eq!(second.len(), 2);

    // No repeats across the boundary, and ids strictly ascend.
    assert!(second[0].id > cursor);
    assert!(first[0].id < first[1].id);

    let third = store
        .usage_export(0, i64::MAX, second.last().map(|r| r.id), 2, None, None)
        .await
        .expect("third page");
    assert_eq!(third.len(), 1, "five rows over pages of two");

    let all: Vec<i64> = first
        .iter()
        .chain(second.iter())
        .chain(third.iter())
        .map(|row| row.id)
        .collect();
    let mut sorted = all.clone();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(all, sorted, "pages cover every row exactly once, in order");
}

#[tokio::test]
async fn usage_export_honours_the_time_window() {
    let store = KeyStore::in_memory().await.expect("open store");
    let (_plaintext, record) = store
        .create_key(new_key("windowed"))
        .await
        .expect("create key");
    let id = record.id;
    store
        .insert_usage(&[usage(&id, 100), usage(&id, 200), usage(&id, 300)])
        .await
        .expect("seed usage");

    let rows = store
        .usage_export(150, 250, None, 100, None, None)
        .await
        .expect("windowed export");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].ts, 200);

    // Both bounds are INCLUSIVE, which the store doc and the HTTP docs both
    // promise. The interior window above holds whether the SQL uses `>=`/`<=`
    // or `>`/`<`, so it cannot prove that on its own: this one puts a row
    // exactly on each edge, where a half-open window would drop both.
    let inclusive = store
        .usage_export(100, 300, None, 100, None, None)
        .await
        .expect("inclusive export");
    assert_eq!(
        inclusive.iter().map(|row| row.ts).collect::<Vec<_>>(),
        vec![100, 200, 300]
    );
}

#[tokio::test]
async fn usage_export_carries_the_attribution_columns() {
    let store = KeyStore::in_memory().await.expect("open store");
    let (_plaintext, record) = store
        .create_key(new_key("attributed"))
        .await
        .expect("create key");
    let id = record.id;
    store.insert_usage(&[usage(&id, 42)]).await.expect("seed");

    let rows = store
        .usage_export(0, i64::MAX, None, 10, None, None)
        .await
        .expect("export");
    let row = rows.first().expect("one row");
    assert_eq!(row.key_id.as_deref(), Some(id.as_str()));
    assert_eq!(row.provider, "openai");
    assert_eq!(row.capability, "chat");
    assert_eq!(row.model_used, "gpt-test");
}

// ---- Webhook configuration (ADR 011 amendment) ------------------------------

/// A secret used only by the at-rest assertions below.
const WEBHOOK_SECRET: &str = "whsec-never-at-rest-in-clear";

fn webhook_settings() -> WebhookSettings {
    WebhookSettings {
        url: "https://backend.example.com/lumen/events".to_owned(),
        signing_key_env: Some("BILLING_WEBHOOK_SECRET".to_owned()),
        events: vec![EventKind::BudgetThreshold, EventKind::KeyDeleted],
        thresholds: vec![25, 75],
        channel_capacity: 256,
        timeout_ms: 1_500,
        max_attempts: 2,
        retry_base_ms: 100,
    }
}

#[tokio::test]
async fn no_webhook_row_means_fall_back_to_the_config_file() {
    let store = KeyStore::in_memory().await.expect("open store");
    assert!(store.load_webhook_config().await.expect("load").is_none());
}

#[tokio::test]
async fn a_saved_webhook_config_round_trips_every_field() {
    let store = KeyStore::in_memory().await.expect("open store");
    let settings = webhook_settings();
    let saved = store
        .save_webhook_config(&settings)
        .await
        .expect("save the config");
    assert!(saved.enabled);
    assert_eq!(saved.settings, settings);

    let loaded = store
        .load_webhook_config()
        .await
        .expect("load")
        .expect("a row exists");
    assert!(loaded.enabled);
    assert_eq!(
        loaded.settings, settings,
        "every field survives the round trip"
    );
    assert!(loaded.updated_at > 0);
}

#[tokio::test]
async fn saving_twice_replaces_the_single_row_rather_than_adding_one() {
    let store = KeyStore::in_memory().await.expect("open store");
    store
        .save_webhook_config(&webhook_settings())
        .await
        .expect("first save");
    let second = WebhookSettings {
        url: "https://second.example/events".to_owned(),
        ..webhook_settings()
    };
    store
        .save_webhook_config(&second)
        .await
        .expect("second save");
    let loaded = store
        .load_webhook_config()
        .await
        .expect("load")
        .expect("a row exists");
    assert_eq!(loaded.settings.url, "https://second.example/events");
    // The table is single-row by construction (CHECK (id = 1)), so there is
    // nothing to count: a second row could not have been inserted.
    assert!(loaded.enabled);
}

#[tokio::test]
async fn disabling_keeps_the_settings_so_a_re_enable_need_not_resend_them() {
    let store = KeyStore::in_memory().await.expect("open store");
    let settings = webhook_settings();
    store.save_webhook_config(&settings).await.expect("save");

    assert!(store.disable_webhook_config().await.expect("disable"));
    let loaded = store
        .load_webhook_config()
        .await
        .expect("load")
        .expect("the row is still there");
    assert!(!loaded.enabled, "a disabled row shadows the config block");
    assert_eq!(
        loaded.settings, settings,
        "the settings survive so a re-enable does not have to resend them"
    );

    // Idempotent: nothing left to disable.
    assert!(!store.disable_webhook_config().await.expect("disable again"));

    // Re-enabling is just another save.
    store
        .save_webhook_config(&settings)
        .await
        .expect("re-enable");
    assert!(
        store
            .load_webhook_config()
            .await
            .expect("load")
            .expect("row")
            .enabled
    );
}

#[tokio::test]
async fn disabling_with_no_row_leaves_the_config_block_alone() {
    // A DELETE on a gateway that never enabled webhooks must not write a
    // shadow row: that would silently kill a perfectly good [webhooks] block
    // for good.
    let store = KeyStore::in_memory().await.expect("open store");
    assert!(!store.disable_webhook_config().await.expect("disable"));
    assert!(store.load_webhook_config().await.expect("load").is_none());
}

#[tokio::test]
async fn the_webhook_signing_secret_is_encrypted_at_rest_and_round_trips() {
    let store = KeyStore::in_memory().await.expect("open store");
    let master = MasterKey::from_env_value(&"a".repeat(64)).expect("master key");
    assert!(store
        .load_webhook_secret(&master)
        .await
        .expect("load")
        .is_none());
    store
        .store_webhook_secret(WEBHOOK_SECRET, &master)
        .await
        .expect("seal the secret");
    assert_eq!(
        store.load_webhook_secret(&master).await.expect("load"),
        Some(WEBHOOK_SECRET.to_owned())
    );

    // Never in clear anywhere in the database.
    let dump = store.debug_dump().await.expect("dump");
    assert!(
        !dump.contains(WEBHOOK_SECRET),
        "the secret must be encrypted at rest"
    );

    // A rotation replaces it.
    store
        .store_webhook_secret("whsec-rotated", &master)
        .await
        .expect("rotate");
    assert_eq!(
        store.load_webhook_secret(&master).await.expect("load"),
        Some("whsec-rotated".to_owned())
    );

    // And it can be forgotten.
    assert!(store.delete_webhook_secret().await.expect("delete"));
    assert!(store
        .load_webhook_secret(&master)
        .await
        .expect("load")
        .is_none());
    assert!(!store.delete_webhook_secret().await.expect("delete again"));
}

#[tokio::test]
async fn the_wrong_master_key_fails_loudly_rather_than_looking_like_no_secret() {
    // Silently behaving like "unsigned" on a decryption failure would turn a
    // key-management mistake into unsigned billing events.
    let store = KeyStore::in_memory().await.expect("open store");
    let master = MasterKey::from_env_value(&"a".repeat(64)).expect("master key");
    store
        .store_webhook_secret("whsec-sealed", &master)
        .await
        .expect("seal");

    let wrong = MasterKey::from_env_value(&"b".repeat(64)).expect("master key");
    assert!(store.load_webhook_secret(&wrong).await.is_err());
}

#[tokio::test]
async fn the_settings_row_never_carries_the_secret_only_the_variable_name() {
    let store = KeyStore::in_memory().await.expect("open store");
    let master = MasterKey::from_env_value(&"a".repeat(64)).expect("master key");
    store
        .save_webhook_config(&webhook_settings())
        .await
        .expect("save");
    store
        .store_webhook_secret("whsec-elsewhere", &master)
        .await
        .expect("seal");

    let loaded = store
        .load_webhook_config()
        .await
        .expect("load")
        .expect("row");
    assert_eq!(
        loaded.settings.signing_key_env.as_deref(),
        Some("BILLING_WEBHOOK_SECRET")
    );
    let rendered = format!("{loaded:?}");
    assert!(!rendered.contains("whsec-elsewhere"), "{rendered}");
}

// ---- Config versions (ADR 012) --------------------------------------------

#[tokio::test]
async fn config_version_cas_applies_and_rejects_stale() {
    let store = KeyStore::in_memory().await.unwrap();
    let empty = "empty-hash";
    // Empty table: only the empty hash matches.
    let out = store
        .insert_config_version("a = 1", "h1", "wrong", empty)
        .await
        .unwrap();
    assert!(matches!(out, ConfigCasOutcome::Stale { .. }));
    let out = store
        .insert_config_version("a = 1", "h1", empty, empty)
        .await
        .unwrap();
    assert!(matches!(out, ConfigCasOutcome::Applied));
    assert_eq!(
        store.current_config().await.unwrap(),
        Some(("a = 1".into(), "h1".into()))
    );
    // Stale expected hash after a write.
    let out = store
        .insert_config_version("a = 2", "h2", empty, empty)
        .await
        .unwrap();
    assert!(matches!(out, ConfigCasOutcome::Stale { current_hash } if current_hash == "h1"));
}

#[tokio::test]
async fn config_versions_retention_keeps_newest_50() {
    let store = KeyStore::in_memory().await.unwrap();
    let mut prev = "e".to_owned();
    for i in 0..60 {
        let h = format!("h{i}");
        store
            .insert_config_version(&format!("v = {i}"), &h, &prev, "e")
            .await
            .unwrap();
        prev = h;
    }
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM config_versions")
        .fetch_one(store.pool())
        .await
        .unwrap();
    assert_eq!(n, 50);
    assert_eq!(store.current_config().await.unwrap().unwrap().1, "h59");
}

/// The config CAS must not fail when another connection writes to the same
/// file mid-transaction. In production the usage-log writer and budget
/// flusher commit to this database continuously; a DEFERRED transaction that
/// reads and then upgrades to write gets an immediate SQLITE_BUSY ("database
/// is locked", never retried by busy_timeout) when it contends with such a
/// writer, surfacing as a 500 on db-mode config writes.
#[tokio::test]
async fn config_version_cas_survives_concurrent_writers_on_the_same_file() {
    let dir = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("config-cas-contention-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let store = KeyStore::connect(&format!("sqlite://{}", path.display()))
        .await
        .unwrap();
    sqlx::query("CREATE TABLE noise (x INTEGER)")
        .execute(store.pool())
        .await
        .unwrap();

    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let writer = {
        let pool = store.pool().clone();
        let stop = std::sync::Arc::clone(&stop);
        tokio::spawn(async move {
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                // The noise writer only exists to contend with the CAS under
                // test; on a slow runner it can itself be starved past
                // busy_timeout by back-to-back CAS transactions. That is not
                // what this test checks, so a busy noise write just retries.
                if let Err(error) = sqlx::query("INSERT INTO noise (x) VALUES (1)")
                    .execute(&pool)
                    .await
                {
                    let busy = error
                        .as_database_error()
                        .and_then(sqlx::error::DatabaseError::code)
                        .is_some_and(|code| code == "5" || code == "6");
                    assert!(busy, "noise writer failed: {error}");
                }
            }
        })
    };

    let mut prev = "e".to_owned();
    let mut result = Ok(());
    for i in 0..300 {
        let h = format!("h{i}");
        match store
            .insert_config_version(&format!("v = {i}"), &h, &prev, "e")
            .await
        {
            Ok(ConfigCasOutcome::Applied) => prev = h,
            Ok(ConfigCasOutcome::Stale { current_hash }) => {
                result = Err(format!("iteration {i}: unexpected Stale ({current_hash})"));
                break;
            }
            Err(error) => {
                result = Err(format!("iteration {i}: {error}"));
                break;
            }
        }
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    writer.await.unwrap();
    let _ = std::fs::remove_file(&path);
    result.unwrap();
}

/// ADR 014: the route of a virtual-model request persists; a direct call
/// stays NULL.
#[tokio::test]
async fn usage_log_persists_the_virtual_model_route() {
    let store = KeyStore::in_memory().await.expect("open store");
    let mut routed = usage("key-a", 100);
    routed.route = Some("acme/chat>acme/eu>mistral-large".to_owned());
    let direct = usage("key-b", 200);
    store.insert_usage(&[routed, direct]).await.expect("insert");
    let rows = store
        .usage_export(0, i64::MAX, None, 10, None, None)
        .await
        .expect("export");
    assert_eq!(
        rows[0].route.as_deref(),
        Some("acme/chat>acme/eu>mistral-large")
    );
    assert_eq!(rows[1].route, None);
}

/// ADR 017: rows written before the rename carry `systemone`, later rows
/// `decisions`; a filter on either spelling matches both.
#[tokio::test]
async fn usage_summary_capability_filter_matches_both_decisions_spellings() {
    let store = KeyStore::in_memory().await.expect("open store");
    let mut old = usage("key-a", 100);
    old.capability = "systemone".to_owned();
    let mut new = usage("key-a", 200);
    new.capability = "decisions".to_owned();
    let chat = usage("key-a", 300);
    store.insert_usage(&[old, new, chat]).await.expect("seed");

    for spelling in ["decisions", "systemone"] {
        let groups = store
            .usage_summary(
                &UsageFilter {
                    since: 0,
                    until: 1000,
                    limit: 10,
                    capability: Some(spelling.to_owned()),
                    ..UsageFilter::default()
                },
                UsageGroupBy::KeyId,
            )
            .await
            .expect("summary");
        let total: i64 = groups.iter().map(|g| g.requests).sum();
        assert_eq!(total, 2, "filter {spelling}");
    }
}

const TEAM_KEY: &str = "sk-team-store-key-9f3a";

#[tokio::test]
async fn group_provider_keys_are_sealed_limited_and_removed_with_the_group() {
    let store = KeyStore::in_memory().await.expect("open store");
    let master = MasterKey::from_env_value(&"a".repeat(64)).expect("master key");
    let group = store
        .create_group(lumen_auth::store::NewGroup {
            name: "team".to_owned(),
            budget_max: None,
            account_ref: None,
            parent_id: None,
            project_ref: None,
        })
        .await
        .expect("group");

    let record = store
        .add_group_provider_key(
            &group.id,
            "openai",
            "prod",
            &format!("  {TEAM_KEY}\n"),
            &master,
        )
        .await
        .expect("add");
    assert!(record.id.starts_with("gpk_"));
    assert_eq!(record.last4, "9f3a");
    assert!(!store.debug_dump().await.expect("dump").contains(TEAM_KEY));

    let loaded = store.load_group_provider_keys(&master).await.expect("load");
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].0, record);
    assert_eq!(loaded[0].1.as_str(), TEAM_KEY, "the key is stored trimmed");
    let wrong = MasterKey::from_env_value(&"b".repeat(64)).expect("master key");
    // A key that cannot be opened stays listed, with no secret: its pool must
    // not silently vanish.
    let sealed = store.load_group_provider_keys(&wrong).await.expect("load");
    assert_eq!(sealed.len(), 1);
    assert_eq!(sealed[0].0, record);
    assert!(sealed[0].1.is_empty());

    for n in 1..10 {
        store
            .add_group_provider_key(&group.id, "openai", "k", &format!("sk-{n:04}"), &master)
            .await
            .expect("add up to the limit");
    }
    assert!(matches!(
        store
            .add_group_provider_key(&group.id, "openai", "k", "sk-over", &master)
            .await,
        Err(lumen_auth::AuthError::PoolFull(10))
    ));
    // The limit is per (group, provider).
    store
        .add_group_provider_key(&group.id, "anthropic", "k", "sk-ant-1", &master)
        .await
        .expect("another provider has its own pool");

    store
        .set_group_provider_fallback(&group.id, "openai", true)
        .await
        .expect("fallback");
    assert_eq!(
        store.group_provider_settings().await.expect("settings"),
        vec![(group.id.clone(), "openai".to_owned(), true)]
    );

    // Provider removal clears that provider only.
    store
        .delete_group_provider_data_for_provider("anthropic")
        .await
        .expect("provider data");
    assert_eq!(
        store
            .list_group_provider_keys(&group.id)
            .await
            .expect("list")
            .len(),
        10
    );

    // The group's deletion clears the rest.
    store.delete_group(&group.id).await.expect("delete group");
    let left = store.load_group_provider_keys(&master).await.expect("load");
    assert_eq!(left.len(), 0);
    let settings = store.group_provider_settings().await.expect("settings");
    assert_eq!(settings.len(), 0);
}

const PLATFORM_KEY: &str = "sk-platform-store-key-7c1e";

#[tokio::test]
async fn platform_provider_keys_are_sealed_limited_toggled_and_removed_with_the_provider() {
    let store = KeyStore::in_memory().await.expect("open store");
    let master = MasterKey::from_env_value(&"a".repeat(64)).expect("master key");

    let record = store
        .add_platform_provider_key("openai", "primary", &format!(" {PLATFORM_KEY}\n"), &master)
        .await
        .expect("add");
    assert!(record.id.starts_with("ppk_"));
    assert_eq!(record.last4, "7c1e");
    assert!(record.enabled, "a new key is enabled");
    assert!(!store
        .debug_dump()
        .await
        .expect("dump")
        .contains(PLATFORM_KEY));

    let loaded = store
        .load_platform_provider_keys(&master)
        .await
        .expect("load");
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].0, record);
    assert_eq!(
        loaded[0].1.as_str(),
        PLATFORM_KEY,
        "the key is stored trimmed"
    );
    let wrong = MasterKey::from_env_value(&"b".repeat(64)).expect("master key");
    let sealed = store
        .load_platform_provider_keys(&wrong)
        .await
        .expect("load");
    assert_eq!(sealed.len(), 1);
    assert_eq!(sealed[0].0, record);
    assert!(sealed[0].1.is_empty(), "listed, with no secret");

    // Toggle: the record comes back updated; an unknown id is None.
    let off = store
        .set_platform_provider_key_enabled("openai", &record.id, false)
        .await
        .expect("toggle")
        .expect("known key");
    assert!(!off.enabled);
    assert!(
        store
            .set_platform_provider_key_enabled("anthropic", &record.id, false)
            .await
            .expect("toggle")
            .is_none(),
        "the provider is part of the key's address"
    );
    assert!(
        !store.list_platform_provider_keys().await.expect("list")[0].enabled,
        "the flag is persisted"
    );

    for n in 1..lumen_auth::store::MAX_PLATFORM_PROVIDER_KEYS {
        store
            .add_platform_provider_key("openai", "k", &format!("sk-{n:04}"), &master)
            .await
            .expect("add up to the limit");
    }
    assert!(matches!(
        store
            .add_platform_provider_key("openai", "k", "sk-over", &master)
            .await,
        Err(lumen_auth::AuthError::PoolFull(20))
    ));
    store
        .add_platform_provider_key("anthropic", "k", "sk-ant-1", &master)
        .await
        .expect("another provider has its own pool");

    assert!(store
        .delete_platform_provider_key("openai", &record.id)
        .await
        .expect("delete"));
    assert!(!store
        .delete_platform_provider_key("openai", &record.id)
        .await
        .expect("delete twice"));

    // Removing a provider from the config clears its platform pool too.
    store
        .delete_group_provider_data_for_provider("anthropic")
        .await
        .expect("provider data");
    let left = store.list_platform_provider_keys().await.expect("list");
    assert_eq!(left.len(), 19);
    assert!(left.iter().all(|k| k.provider == "openai"));
}

/// An account or project report seeks its groups' rows within the time window
/// instead of reading their whole history.
#[tokio::test]
async fn a_scoped_usage_report_seeks_on_group_and_time() {
    let store = KeyStore::in_memory().await.expect("open store");
    let plan: Vec<(i64, i64, i64, String)> = sqlx::query_as(
        "EXPLAIN QUERY PLAN SELECT SUM(cost) FROM usage_log WHERE ts >= 1 AND ts <= 2 \
         AND group_id IN (SELECT id FROM budget_groups WHERE account_ref = 'a') \
         AND group_id IN (SELECT id FROM budget_groups WHERE project_ref = 'p')",
    )
    .fetch_all(store.pool())
    .await
    .expect("plan");
    let plan: Vec<String> = plan.into_iter().map(|row| row.3).collect();
    assert!(
        plan.iter()
            .any(|step| step.contains("idx_usage_log_group_ts (group_id=? AND ts>? AND ts<?)")),
        "{plan:#?}"
    );
}
