//! ADR 028: the admin surface scoped to one project of an account through
//! `X-Lumen-Project-Ref` next to `X-Lumen-Account-Ref`. Two projects of the
//! same account never see each other's groups, keys or usage; a scoped
//! group create lands under the project group; the project group is
//! read-only to its project.

mod common;

use lumen_auth::key::hash_key;
use lumen_auth::state::AuthState;
use lumen_auth::store::{KeyStore, UsageRecord};
use lumen_server::auth::AuthRuntime;
use lumen_server::state::AppState;
use lumen_telemetry::{LatencyMetrics, Metrics, TokenMetrics};
use reqwest::Method;
use serde_json::{json, Value};
use std::sync::Arc;

const MASTER: &str = "admin-master-token";
const ACCOUNT: &str = "0192f3c1-7c2e-7b1a-9f00-3c9d2e4a5b61";
const P1: &str = "11111111-2222-4333-8444-555555555555";
const P2: &str = "66666666-7777-4888-8999-aaaaaaaaaaaa";
const P3: &str = "99999999-7777-4888-8999-aaaaaaaaaaaa";

async fn spawn() -> (String, Arc<AuthRuntime>) {
    let runtime = Arc::new(AuthRuntime {
        keys: AuthState::load(Vec::new(), Vec::new()),
        store: KeyStore::in_memory().await.unwrap(),
        admin_token_hash: hash_key(MASTER),
        master: None,
    });
    let metrics = Metrics::new();
    let tokens = TokenMetrics::register(&metrics, &[]).unwrap();
    let latency = LatencyMetrics::register(&metrics).unwrap();
    let state = AppState::new(metrics, common::empty_registry(), tokens, latency)
        .with_auth(Arc::clone(&runtime));
    (common::spawn_state(state, 1 << 20).await, runtime)
}

/// Who calls: the platform (no header), the account, or one project.
#[derive(Clone, Copy)]
enum As {
    Platform,
    Account,
    Project(&'static str),
}

async fn call(
    base: &str,
    method: Method,
    path: &str,
    who: As,
    body: Option<Value>,
) -> (u16, Value) {
    let mut req = reqwest::Client::new()
        .request(method, format!("{base}{path}"))
        .bearer_auth(MASTER);
    match who {
        As::Platform => {}
        As::Account => req = req.header("X-Lumen-Account-Ref", ACCOUNT),
        As::Project(project) => {
            req = req
                .header("X-Lumen-Account-Ref", ACCOUNT)
                .header("X-Lumen-Project-Ref", project);
        }
    }
    if let Some(body) = body {
        req = req.json(&body);
    }
    let resp = req.send().await.unwrap();
    let status = resp.status().as_u16();
    (status, resp.json().await.unwrap_or(Value::Null))
}

fn id(value: &Value) -> String {
    value["id"].as_str().unwrap().to_owned()
}

fn ids(list: &Value) -> Vec<String> {
    let mut ids: Vec<String> = list.as_array().unwrap().iter().map(id).collect();
    ids.sort();
    ids
}

fn sorted(mut v: Vec<String>) -> Vec<String> {
    v.sort();
    v
}

struct Seeded {
    lease: String,
    project_group: [String; 2],
    pool: [String; 2],
    key: [String; 2],
}

/// The account's lease and, for each project, its project group (made with
/// the account scope, as the Lab does), one pool (made with the project
/// scope, no parent given) and one key in that pool.
async fn seed(base: &str) -> Seeded {
    let (status, lease) = call(
        base,
        Method::POST,
        "/admin/groups",
        As::Account,
        Some(json!({"name": format!("lab-{ACCOUNT}"), "budget_max": 100.0})),
    )
    .await;
    assert_eq!(status, 201, "{lease}");
    let lease = id(&lease);
    let mut project_group = Vec::new();
    let mut pool = Vec::new();
    let mut key = Vec::new();
    for project in [P1, P2] {
        let (status, group) = call(
            base,
            Method::POST,
            "/admin/groups",
            As::Account,
            Some(json!({"name": "project", "parent_id": lease, "project_ref": project, "budget_max": 10.0})),
        )
        .await;
        assert_eq!(status, 201, "{group}");
        assert_eq!(group["project_ref"], project);
        assert_eq!(group["account_ref"], ACCOUNT);
        project_group.push(id(&group));
        let (status, p) = call(
            base,
            Method::POST,
            "/admin/groups",
            As::Project(project),
            Some(json!({"name": "pool", "budget_max": 1.0})),
        )
        .await;
        assert_eq!(status, 201, "{p}");
        assert_eq!(p["parent_id"], json!(project_group.last().unwrap()));
        assert_eq!(p["project_ref"], project);
        pool.push(id(&p));
        let (status, k) = call(
            base,
            Method::POST,
            "/admin/keys",
            As::Project(project),
            Some(json!({"name": "k", "group_id": pool.last().unwrap()})),
        )
        .await;
        assert_eq!(status, 201, "{k}");
        key.push(id(&k));
    }
    let two = |v: Vec<String>| -> [String; 2] { [v[0].clone(), v[1].clone()] };
    Seeded {
        lease,
        project_group: two(project_group),
        pool: two(pool),
        key: two(key),
    }
}

#[tokio::test]
async fn the_project_header_needs_the_account_header() {
    let (base, _) = spawn().await;
    let resp = reqwest::Client::new()
        .get(format!("{base}/admin/groups"))
        .bearer_auth(MASTER)
        .header("X-Lumen-Project-Ref", P1)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 400);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["error"]["code"], "LM-1001", "{body}");
    // A platform-only route refuses it like the account header.
    let resp = reqwest::Client::new()
        .get(format!("{base}/admin/webhooks"))
        .bearer_auth(MASTER)
        .header("X-Lumen-Project-Ref", P1)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 403);
}

#[tokio::test]
async fn lists_and_reads_stay_inside_the_project() {
    let (base, _) = spawn().await;
    let s = seed(&base).await;

    let (_, groups) = call(&base, Method::GET, "/admin/groups", As::Project(P1), None).await;
    assert_eq!(
        ids(&groups),
        sorted(vec![s.project_group[0].clone(), s.pool[0].clone()])
    );
    let (_, keys) = call(&base, Method::GET, "/admin/keys", As::Project(P2), None).await;
    assert_eq!(ids(&keys), vec![s.key[1].clone()]);
    // The account scope still sees everything of the account.
    let (_, groups) = call(&base, Method::GET, "/admin/groups", As::Account, None).await;
    assert_eq!(groups.as_array().unwrap().len(), 5);
    // A query filter by project narrows the account listing...
    let (_, groups) = call(
        &base,
        Method::GET,
        &format!("/admin/groups?project_ref={P2}"),
        As::Account,
        None,
    )
    .await;
    assert_eq!(
        ids(&groups),
        sorted(vec![s.project_group[1].clone(), s.pool[1].clone()])
    );
    // ...and never widens a project scope.
    let (status, groups) = call(
        &base,
        Method::GET,
        &format!("/admin/groups?project_ref={P2}"),
        As::Project(P1),
        None,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(groups, json!([]));
    // The project group is readable by its project.
    let (status, _) = call(
        &base,
        Method::GET,
        &format!("/admin/groups/{}", s.project_group[0]),
        As::Project(P1),
        None,
    )
    .await;
    assert_eq!(status, 200);
}

#[tokio::test]
async fn another_projects_ids_are_unknown_everywhere() {
    let (base, _) = spawn().await;
    let s = seed(&base).await;
    let foreign_group = &s.pool[1];
    let foreign_key = &s.key[1];
    let cases = [
        (Method::GET, format!("/admin/groups/{foreign_group}"), None),
        (
            Method::PATCH,
            format!("/admin/groups/{foreign_group}"),
            Some(json!({"budget_max": 50.0})),
        ),
        (
            Method::POST,
            format!("/admin/groups/{foreign_group}/grant"),
            Some(json!({"amount": 1.0})),
        ),
        (
            Method::DELETE,
            format!("/admin/groups/{foreign_group}"),
            None,
        ),
        (Method::GET, format!("/admin/groups/{}", s.lease), None),
        (
            Method::PATCH,
            format!("/admin/keys/{foreign_key}"),
            Some(json!({"name": "x"})),
        ),
        (
            Method::POST,
            format!("/admin/keys/{foreign_key}/rotate"),
            None,
        ),
        (
            Method::POST,
            format!("/admin/keys/{foreign_key}/grant"),
            Some(json!({"amount": 1.0})),
        ),
        (Method::DELETE, format!("/admin/keys/{foreign_key}"), None),
        // A pool of the other project as a parent, or a key's group.
        (
            Method::POST,
            "/admin/groups".to_owned(),
            Some(json!({"name": "x", "parent_id": foreign_group})),
        ),
        (
            Method::POST,
            "/admin/keys".to_owned(),
            Some(json!({"name": "x", "group_id": foreign_group})),
        ),
        // Moving one's own key into the other project.
        (
            Method::PATCH,
            format!("/admin/keys/{}", s.key[0]),
            Some(json!({"group_id": foreign_group})),
        ),
    ];
    for (method, path, body) in cases {
        let (status, error) = call(&base, method.clone(), &path, As::Project(P1), body).await;
        assert_eq!(status, 404, "{method} {path}: {error}");
        assert_eq!(error["error"]["code"], "LM-1003", "{method} {path}");
    }
}

#[tokio::test]
async fn the_project_group_is_read_only_to_its_project() {
    let (base, _) = spawn().await;
    let s = seed(&base).await;
    let pg = &s.project_group[0];
    for (method, path, body) in [
        (
            Method::PATCH,
            format!("/admin/groups/{pg}"),
            Some(json!({"budget_max": 50.0})),
        ),
        (
            Method::POST,
            format!("/admin/groups/{pg}/grant"),
            Some(json!({"amount": 1.0})),
        ),
        (Method::DELETE, format!("/admin/groups/{pg}"), None),
    ] {
        let (status, error) = call(&base, method.clone(), &path, As::Project(P1), body).await;
        assert_eq!(status, 403, "{method} {path}: {error}");
        assert_eq!(error["error"]["code"], "LM-4005");
    }
    // The account sets the project's cap.
    let (status, group) = call(
        &base,
        Method::PATCH,
        &format!("/admin/groups/{pg}"),
        As::Account,
        Some(json!({"budget_max": 50.0})),
    )
    .await;
    assert_eq!(status, 200, "{group}");
    assert_eq!(group["budget_max"], 50.0);
    // Pools stay the project's to manage.
    let (status, _) = call(
        &base,
        Method::PATCH,
        &format!("/admin/groups/{}", s.pool[0]),
        As::Project(P1),
        Some(json!({"budget_max": 2.0})),
    )
    .await;
    assert_eq!(status, 200);
}

#[tokio::test]
async fn a_project_scoped_create_is_always_a_pool() {
    let (base, _) = spawn().await;
    let s = seed(&base).await;
    for body in [
        json!({"name": "x", "project_ref": P1}),
        json!({"name": "x", "account_ref": ACCOUNT}),
    ] {
        let (status, error) = call(
            &base,
            Method::POST,
            "/admin/groups",
            As::Project(P1),
            Some(body),
        )
        .await;
        assert_eq!(status, 400, "{error}");
        assert_eq!(error["error"]["code"], "LM-1001");
    }
    // Under a pool: too deep.
    let (status, error) = call(
        &base,
        Method::POST,
        "/admin/groups",
        As::Project(P1),
        Some(json!({"name": "x", "parent_id": s.pool[0]})),
    )
    .await;
    assert_eq!(status, 400, "{error}");
    // A project with no project group yet.
    let (status, error) = call(
        &base,
        Method::POST,
        "/admin/groups",
        As::Project(P3),
        Some(json!({"name": "x"})),
    )
    .await;
    assert_eq!(status, 404, "{error}");
    assert_eq!(error["error"]["code"], "LM-1003");
    // A key still names its group under a project scope.
    let (status, _) = call(
        &base,
        Method::POST,
        "/admin/keys",
        As::Project(P1),
        Some(json!({"name": "x"})),
    )
    .await;
    assert_eq!(status, 400);
    // Keys may live in the project group itself.
    let (status, key) = call(
        &base,
        Method::POST,
        "/admin/keys",
        As::Project(P1),
        Some(json!({"name": "x", "group_id": s.project_group[0]})),
    )
    .await;
    assert_eq!(status, 201, "{key}");
    // A second project group for the same project is refused.
    let (status, error) = call(
        &base,
        Method::POST,
        "/admin/groups",
        As::Account,
        Some(json!({"name": "again", "parent_id": s.lease, "project_ref": P1})),
    )
    .await;
    assert_eq!(status, 400, "{error}");
}

#[tokio::test]
async fn a_project_ref_must_be_a_uuid_wherever_it_enters() {
    let (base, _) = spawn().await;
    let s = seed(&base).await;
    // In the body of a project group create: a ref no project-scoped call
    // (whose header must be a UUID) could ever reach.
    for bad in ["web", "a/b", "11111111-2222-4333-8444-55555555555"] {
        let (status, error) = call(
            &base,
            Method::POST,
            "/admin/groups",
            As::Account,
            Some(json!({"name": "p", "parent_id": s.lease, "project_ref": bad})),
        )
        .await;
        assert_eq!(status, 400, "{bad}: {error}");
        assert_eq!(error["error"]["code"], "LM-1001", "{bad}");
    }
    // In the listing filter.
    let (status, error) = call(
        &base,
        Method::GET,
        "/admin/groups?project_ref=web",
        As::Account,
        None,
    )
    .await;
    assert_eq!(status, 400, "{error}");
    assert_eq!(error["error"]["code"], "LM-1001");
    // Any case of a UUID is the same project, stored and matched lowercase.
    let (status, groups) = call(
        &base,
        Method::GET,
        &format!("/admin/groups?project_ref={}", P2.to_ascii_uppercase()),
        As::Account,
        None,
    )
    .await;
    assert_eq!(status, 200, "{groups}");
    assert_eq!(
        ids(&groups),
        sorted(vec![s.project_group[1].clone(), s.pool[1].clone()])
    );
    let (status, group) = call(
        &base,
        Method::POST,
        "/admin/groups",
        As::Account,
        Some(json!({"name": "p3", "parent_id": s.lease, "project_ref": P3.to_ascii_uppercase()})),
    )
    .await;
    assert_eq!(status, 201, "{group}");
    assert_eq!(group["project_ref"], P3);
}

#[tokio::test]
async fn usage_report_and_export_are_scoped_to_the_project() {
    let (base, runtime) = spawn().await;
    let s = seed(&base).await;
    let row = |key: &str, group: &str| UsageRecord {
        key_id: Some(key.to_owned()),
        group_id: Some(group.to_owned()),
        model: "gpt".to_owned(),
        model_used: "gpt".to_owned(),
        route: None,
        provider: "openai".to_owned(),
        capability: "chat".to_owned(),
        tokens_in: 1,
        tokens_out: 2,
        search_units: None,
        cached_tokens: None,
        reasoning_tokens: None,
        cache_write_tokens: None,
        media_count: 0,
        media_bytes: 0,
        estimated: false,
        cost: 0.5,
        latency_ms: 5,
        status: 200,
        metadata: None,
        ts: 1_000,
    };
    runtime
        .store
        .insert_usage(&[
            row(&s.key[0], &s.pool[0]),
            row(&s.key[1], &s.pool[1]),
            row(&s.key[1], &s.pool[1]),
        ])
        .await
        .unwrap();
    let report = |who| {
        let base = base.clone();
        async move {
            let (status, report) = call(
                &base,
                Method::GET,
                "/admin/usage?since=0&until=2000&group_by=total",
                who,
                None,
            )
            .await;
            assert_eq!(status, 200, "{report}");
            report["groups"][0]["requests"].clone()
        }
    };
    assert_eq!(report(As::Project(P1)).await, 1);
    assert_eq!(report(As::Project(P2)).await, 2);
    assert_eq!(report(As::Account).await, 3);
    assert_eq!(report(As::Platform).await, 3);
    let (_, page) = call(
        &base,
        Method::GET,
        "/admin/usage/export?since=0&until=2000",
        As::Project(P1),
        None,
    )
    .await;
    let rows = page["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{page}");
    assert_eq!(rows[0]["group_id"], json!(s.pool[0]));
}
