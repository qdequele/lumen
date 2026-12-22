//! What an admin write promises its caller: the database and the live tables
//! change together even when the caller leaves early, a field the gateway
//! does not know is refused rather than ignored, and a creation whose answer
//! was lost can be asked for again.

mod common;

use std::sync::Arc;
use std::time::Duration;

use lumen_auth::events::{BudgetSignals, EventKind, NoopCounters, SignalQueue};
use lumen_auth::key::hash_key;
use lumen_auth::state::AuthState;
use lumen_auth::store::KeyStore;
use lumen_server::auth::AuthRuntime;
use lumen_server::AppState;
use lumen_telemetry::{LatencyMetrics, Metrics, TokenMetrics};
use reqwest::Method;
use serde_json::{json, Value};

const MASTER: &str = "admin-master-token";
const ACCOUNT: &str = "0192f3c1-7c2e-7b1a-9f00-3c9d2e4a5b61";
const PROJECT: &str = "11111111-2222-4333-8444-555555555555";
/// The caller gives up this fast: far shorter than the guard is held.
const IMPATIENT: Duration = Duration::from_millis(150);

struct Gateway {
    base: String,
    runtime: Arc<AuthRuntime>,
}

async fn spawn() -> Gateway {
    let runtime = Arc::new(AuthRuntime {
        keys: AuthState::load(Vec::new(), Vec::new()),
        store: KeyStore::in_memory().await.expect("store"),
        admin_token_hash: hash_key(MASTER),
        master: None,
    });
    let metrics = Metrics::new();
    let tokens = TokenMetrics::register(&metrics, &[]).expect("tokens");
    let latency = LatencyMetrics::register(&metrics).expect("latency");
    let state = AppState::new(metrics, common::empty_registry(), tokens, latency)
        .with_auth(Arc::clone(&runtime));
    Gateway {
        base: common::spawn_state(state, 1 << 20).await,
        runtime,
    }
}

impl Gateway {
    fn request(&self, method: Method, path: &str, body: Option<&Value>) -> reqwest::RequestBuilder {
        let req = reqwest::Client::new()
            .request(method, format!("{}{path}", self.base))
            .bearer_auth(MASTER);
        match body {
            Some(body) => req.json(body),
            None => req,
        }
    }

    async fn call(&self, method: Method, path: &str, body: Value) -> (u16, Value) {
        let body = (!body.is_null()).then_some(body);
        let resp = self
            .request(method, path, body.as_ref())
            .send()
            .await
            .expect("send");
        let status = resp.status().as_u16();
        (status, resp.json().await.unwrap_or(Value::Null))
    }

    /// Send a write that cannot finish yet (the caller of this holds the
    /// guard) and hang up on it.
    async fn call_and_leave(&self, method: Method, path: &str, body: Value) {
        let body = (!body.is_null()).then_some(body);
        let sent = self
            .request(method, path, body.as_ref())
            .timeout(IMPATIENT)
            .send()
            .await;
        assert!(sent.is_err(), "the write must still be waiting");
    }

    async fn new_key(&self, body: Value) -> (String, String) {
        let (status, created) = self.call(Method::POST, "/admin/keys", body).await;
        assert_eq!(status, 201, "{created}");
        (text(&created, "id"), text(&created, "key"))
    }
}

fn text(value: &Value, field: &str) -> String {
    value[field].as_str().expect("string field").to_owned()
}

/// Poll `done` for up to two seconds.
async fn eventually(done: impl Fn() -> bool) -> bool {
    for _ in 0..100 {
        if done() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    false
}

#[tokio::test]
async fn a_write_finishes_and_applies_after_its_caller_left() {
    let gw = spawn().await;
    let (id, secret) = gw.new_key(json!({"name": "k"})).await;
    let (rotated_id, old_secret) = gw.new_key(json!({"name": "r"})).await;

    let guard = gw.runtime.keys.sync_guard().await;
    gw.call_and_leave(
        Method::PATCH,
        &format!("/admin/keys/{id}"),
        json!({"disabled": true}),
    )
    .await;
    gw.call_and_leave(
        Method::POST,
        &format!("/admin/keys/{rotated_id}/rotate"),
        Value::Null,
    )
    .await;
    gw.call_and_leave(Method::POST, "/admin/groups", json!({"name": "late"}))
        .await;
    drop(guard);

    let keys = &gw.runtime.keys;
    assert!(
        eventually(|| keys.authenticate(&secret, 0).is_none()).await,
        "the disabled key still authenticates"
    );
    assert!(
        eventually(|| keys.authenticate(&old_secret, 0).is_none()).await,
        "the rotated secret still authenticates"
    );
    let row = gw.runtime.store.get_key(&id).await.expect("read").unwrap();
    assert!(row.disabled);
    let mut group = None;
    for _ in 0..100 {
        group = gw.runtime.store.list_groups(false).await.unwrap().pop();
        if group.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let group = group.expect("the group was created");
    assert!(
        eventually(|| keys.group(&group.id).is_some()).await,
        "a stored group must be enforced"
    );
}

#[tokio::test]
async fn an_unknown_field_is_refused_on_every_key_and_group_write() {
    let gw = spawn().await;
    let (id, _) = gw.new_key(json!({"name": "k"})).await;
    let (_, group) = gw
        .call(Method::POST, "/admin/groups", json!({"name": "g"}))
        .await;
    let group = text(&group, "id");
    for (method, path, body) in [
        (
            Method::POST,
            "/admin/keys".to_owned(),
            json!({"name": "x", "budget": 5}),
        ),
        (
            Method::PATCH,
            format!("/admin/keys/{id}"),
            json!({"rpm": 5}),
        ),
        (
            Method::POST,
            "/admin/groups".to_owned(),
            json!({"name": "x", "budget_usd": 5}),
        ),
        (
            Method::PATCH,
            format!("/admin/groups/{group}"),
            json!({"budget": 5}),
        ),
        (
            Method::POST,
            format!("/admin/groups/{group}/grant"),
            json!({"amount": 1, "currency": "EUR"}),
        ),
    ] {
        let (status, answer) = gw.call(method.clone(), &path, body).await;
        assert_eq!(status, 400, "{method} {path}: {answer}");
        assert_eq!(answer["error"]["code"], "LM-1001", "{answer}");
    }
    let keys = gw.runtime.store.list_keys(false).await.expect("list");
    assert_eq!(keys.len(), 1, "nothing was created");
}

/// The bodies a control plane sends today, field for field.
#[tokio::test]
async fn every_documented_field_is_accepted() {
    let gw = spawn().await;
    let (status, lease) = gw
        .call(
            Method::POST,
            "/admin/groups",
            json!({"name": "lab", "account_ref": ACCOUNT, "budget_max": 0.0}),
        )
        .await;
    assert_eq!(status, 201, "{lease}");
    let lease = text(&lease, "id");
    let (status, answer) = gw
        .call(
            Method::PATCH,
            &format!("/admin/groups/{lease}"),
            json!({"budget_max": 12.5, "bandwidth_micro_usd_per_gb": 100}),
        )
        .await;
    assert_eq!(status, 200, "{answer}");
    let (id, _) = gw
        .new_key(json!({
            "name": "k", "group_id": lease, "external_ref": "lab-k", "budget_max": null,
            "rpm_limit": 60, "tpm_limit": null, "expires_at": null
        }))
        .await;
    let (status, answer) = gw
        .call(
            Method::PATCH,
            &format!("/admin/keys/{id}"),
            json!({
                "name": "k2", "group_id": lease, "budget_max": 1.0, "rpm_limit": 10,
                "tpm_limit": 10, "expires_at": null, "disabled": false
            }),
        )
        .await;
    assert_eq!(status, 200, "{answer}");
}

#[tokio::test]
async fn asking_again_for_a_project_group_returns_the_same_one() {
    let gw = spawn().await;
    let (_, lease) = gw
        .call(
            Method::POST,
            "/admin/groups",
            json!({"name": "lab", "account_ref": ACCOUNT, "budget_max": 100.0}),
        )
        .await;
    let lease = text(&lease, "id");
    let body = json!({"name": "lab-project", "parent_id": lease, "project_ref": PROJECT});
    let (status, first) = gw.call(Method::POST, "/admin/groups", body.clone()).await;
    assert_eq!(status, 201, "{first}");
    let id = text(&first, "id");

    // The first answer was lost, and so was the live entry.
    drop(gw.runtime.keys.remove_group(&id));
    let (status, again) = gw.call(Method::POST, "/admin/groups", body).await;
    assert_eq!(status, 200, "{again}");
    assert_eq!(again, first);
    assert!(gw.runtime.keys.group(&id).is_some(), "enforced again");

    // Not the same creation: refused, and the refusal names the group.
    for other in [
        json!({"name": "another", "parent_id": lease, "project_ref": PROJECT}),
        json!({"name": "lab-project", "parent_id": lease, "project_ref": PROJECT, "budget_max": 5.0}),
    ] {
        let (status, refused) = gw.call(Method::POST, "/admin/groups", other).await;
        assert_eq!(status, 400, "{refused}");
        assert!(
            text(&refused["error"], "message").contains(&id),
            "{refused}"
        );
    }

    // A budget is compared with the group's current one, not the first asked.
    let path = format!("/admin/groups/{id}");
    let (status, _) = gw
        .call(Method::PATCH, &path, json!({"budget_max": 5.0}))
        .await;
    assert_eq!(status, 200);
    for (budget, expected) in [(None, 200), (Some(5.0), 200), (Some(6.0), 400)] {
        let mut body = json!({"name": "lab-project", "parent_id": lease, "project_ref": PROJECT});
        if let Some(budget) = budget {
            body["budget_max"] = json!(budget);
        }
        let (status, answer) = gw.call(Method::POST, "/admin/groups", body).await;
        assert_eq!(status, expected, "{budget:?}: {answer}");
    }
}

#[tokio::test]
async fn overlapping_disables_announce_the_key_once() {
    let gw = spawn().await;
    let (id, _) = gw.new_key(json!({"name": "k"})).await;
    let (queue, mut rx) = SignalQueue::new(16, Arc::new(NoopCounters));
    gw.runtime
        .keys
        .set_signals(Some(Arc::new(BudgetSignals::new(
            queue,
            &EventKind::ALL,
            &[80],
        ))));
    let path = format!("/admin/keys/{id}");
    let guard = gw.runtime.keys.sync_guard().await;
    let release = async {
        tokio::time::sleep(IMPATIENT).await;
        drop(guard);
    };
    let ((first, _), (second, _), ()) = tokio::join!(
        gw.call(Method::PATCH, &path, json!({"disabled": true})),
        gw.call(Method::PATCH, &path, json!({"disabled": true})),
        release,
    );
    assert_eq!((first, second), (200, 200));
    let mut disabled = 0;
    while let Ok(event) = rx.try_recv() {
        disabled += usize::from(event.event == EventKind::KeyDisabled);
    }
    assert_eq!(disabled, 1);
}

#[tokio::test]
async fn a_wrong_method_answers_405_in_the_error_envelope() {
    let gw = spawn().await;
    for (method, path, allow) in [
        (Method::GET, "/v1/chat/completions", "POST"),
        (Method::DELETE, "/v1/models", "GET"),
        (Method::POST, "/health", "GET"),
        (Method::PUT, "/admin/keys", "POST"),
    ] {
        let resp = gw
            .request(method.clone(), path, None)
            .send()
            .await
            .expect("send");
        assert_eq!(resp.status(), 405, "{method} {path}");
        let allowed = resp.headers()["allow"].to_str().unwrap().to_owned();
        assert!(allowed.contains(allow), "{path}: {allowed}");
        let body: Value = resp.json().await.expect("a JSON body");
        assert_eq!(body["error"]["code"], "LM-1005", "{body}");
    }
}
