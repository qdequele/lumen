//! End-to-end tests for M5: virtual-key auth, hard budgets, quotas, token
//! accounting, cost counting, usage logging, metadata (ADR 002) and the
//! admin API. The upstream is wiremock; LUMEN sits in front with auth
//! enabled and an in-memory SQLite store.

// Exact float literals stored and read back unchanged through SQLite REAL
// columns (`budget_spent`) - strict equality is the correct assertion here.
#![allow(clippy::float_cmp)]

mod common;

use std::sync::Arc;
use std::time::Duration;

use figment::providers::{Format, Toml};
use figment::Figment;
use lumen_auth::crypto::MasterKey;
use lumen_auth::key::hash_key;
use lumen_auth::state::AuthState;
use lumen_auth::store::{KeyStore, NewKey, VirtualKeyRecord};
use lumen_auth::usage::{spawn_usage_writer, UsageWriterConfig};
use lumen_core::Capability;
use lumen_providers::{http, ModelSpec, ProviderKind, ProviderSpec, Registry};
use lumen_server::auth::AuthRuntime;
use lumen_server::config::Config;
use lumen_server::pricing::CostTable;
use lumen_server::resilience::ResilienceRuntime;
use lumen_server::AppState;
use lumen_telemetry::{Metrics, TokenMetrics};
use serde_json::{json, Value};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const LIMIT: usize = 10 * 1024 * 1024;

/// The master key value (64 hex chars) used as the admin bearer token.
fn master() -> String {
    "a".repeat(64)
}

/// One registry over a single wiremock server: OpenAI (chat + embeddings),
/// Cohere (rerank) and TEI (keyless embeddings) - the paths never collide.
fn full_registry(upstream: &str) -> Arc<Registry> {
    let specs = vec![
        ProviderSpec {
            name: "openai".to_owned(),
            kind: ProviderKind::Openai,
            api_key: Some("sk-test-xxx".to_owned()),
            base_url: Some(upstream.to_owned()),
            api_version: None,
            strict: false,
            connect_timeout_ms: None,
            models: vec![
                ModelSpec {
                    id: "openai/gpt".to_owned(),
                    upstream_id: "gpt-4o-2024-08-06".to_owned(),
                    capabilities: vec![Capability::Chat],
                    modalities: vec!["text".to_owned()],
                    release_date: None,
                    ocr_chat: None,
                },
                ModelSpec {
                    id: "openai/embed-small".to_owned(),
                    upstream_id: "text-embedding-3-small".to_owned(),
                    capabilities: vec![Capability::Embed],
                    modalities: vec!["text".to_owned()],
                    release_date: None,
                    ocr_chat: None,
                },
            ],
            decisions_path: None,
            forward_unknown_fields: None,
        },
        ProviderSpec {
            name: "cohere".to_owned(),
            kind: ProviderKind::Cohere,
            api_key: Some("sk-co-test".to_owned()),
            base_url: Some(upstream.to_owned()),
            api_version: None,
            strict: false,
            connect_timeout_ms: None,
            models: vec![ModelSpec {
                id: "cohere/rerank-fast".to_owned(),
                upstream_id: "rerank-v3.5".to_owned(),
                capabilities: vec![Capability::Rerank],
                modalities: vec!["text".to_owned()],
                release_date: None,
                ocr_chat: None,
            }],
            decisions_path: None,
            forward_unknown_fields: None,
        },
        ProviderSpec {
            name: "typesafe".to_owned(),
            kind: ProviderKind::Typesafe,
            api_key: Some("ts-test".to_owned()),
            base_url: Some(upstream.to_owned()),
            api_version: None,
            strict: false,
            connect_timeout_ms: None,
            models: vec![ModelSpec {
                id: "typesafe/jev".to_owned(),
                upstream_id: "jev-latest".to_owned(),
                capabilities: vec![Capability::Decisions],
                modalities: vec!["text".to_owned()],
                release_date: None,
                ocr_chat: None,
            }],
            decisions_path: None,
            forward_unknown_fields: None,
        },
        ProviderSpec {
            name: "tei".to_owned(),
            kind: ProviderKind::Tei,
            api_key: None,
            base_url: Some(upstream.to_owned()),
            api_version: None,
            strict: false,
            connect_timeout_ms: None,
            models: vec![ModelSpec {
                id: "tei/tei-embed".to_owned(),
                upstream_id: "tei-model".to_owned(),
                capabilities: vec![Capability::Embed],
                modalities: vec!["text".to_owned()],
                release_date: None,
                ocr_chat: None,
            }],
            decisions_path: None,
            forward_unknown_fields: None,
        },
    ];
    Arc::new(
        Registry::build(
            specs,
            http::build_client(),
            std::time::Duration::from_secs(300),
        )
        .expect("registry builds"),
    )
}

/// $1 per token / per search: budget arithmetic in the tests is 1:1.
fn dollar_pricing() -> CostTable {
    let toml = r#"
        [[providers]]
        name = "openai"
        kind = "openai"
        [[providers.models]]
        id = "openai/gpt"
        capabilities = ["chat"]
        cost_per_1m_input = 1000000.0
        cost_per_1m_output = 1000000.0
        [[providers.models]]
        id = "openai/embed-small"
        capabilities = ["embed"]
        cost_per_1m_input = 1000000.0

        [[providers]]
        name = "cohere"
        kind = "cohere"
        [[providers.models]]
        id = "cohere/rerank-fast"
        capabilities = ["rerank"]
        cost_per_1k_searches = 1000.0

        [[providers]]
        name = "typesafe"
        kind = "typesafe"
        [[providers.models]]
        id = "typesafe/jev"
        capabilities = ["decisions"]
        # Input-only pricing, like Jev itself: output tokens are free.
        cost_per_1m_input = 1000000.0
    "#;
    let config: Config = Figment::new()
        .merge(Toml::string(toml))
        .extract()
        .expect("valid pricing config");
    CostTable::from_config(&config)
}

struct Harness {
    base: String,
    store: KeyStore,
    runtime: Arc<AuthRuntime>,
    client: reqwest::Client,
    /// The usage writer task, so tests can kill it (jammed-DB scenarios).
    writer: tokio::task::JoinHandle<()>,
}

impl Harness {
    async fn create_key(&self, budget: Option<f64>, rpm: Option<i64>, tpm: Option<i64>) -> String {
        let (plaintext, record) = self
            .store
            .create_key(NewKey {
                name: "test-key".to_owned(),
                group_id: None,
                budget_max: budget,
                rpm_limit: rpm,
                tpm_limit: tpm,
                expires_at: None,
                external_ref: None,
            })
            .await
            .expect("create key");
        self.runtime
            .keys
            .upsert(hash_key(plaintext.reveal()), &record);
        plaintext.reveal().to_owned()
    }

    async fn metrics_text(&self) -> String {
        self.client
            .get(format!("{}/metrics", self.base))
            .send()
            .await
            .expect("scrape metrics")
            .text()
            .await
            .expect("metrics body")
    }

    /// Wait (bounded) until the usage log holds `expected` rows.
    async fn wait_usage_rows(&self, expected: i64) {
        for _ in 0..200 {
            if self.store.count_usage().await.expect("count") >= expected {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!(
            "expected {expected} usage rows, has {}",
            self.store.count_usage().await.expect("count")
        );
    }
}

/// Spawn a full auth-enabled gateway around `registry`.
async fn spawn_auth(registry: Arc<Registry>, metadata_labels: &[&str]) -> Harness {
    let store = KeyStore::in_memory().await.expect("open store");
    spawn_auth_with_store(registry, metadata_labels, store).await
}

/// Same, but around an existing store - the "restart" scenario.
async fn spawn_auth_with_store(
    registry: Arc<Registry>,
    metadata_labels: &[&str],
    store: KeyStore,
) -> Harness {
    spawn_auth_inner(registry, metadata_labels, store, None).await
}

/// Same, with a resilience runtime carrying virtual models (ADR 014).
async fn spawn_auth_routed(registry: Arc<Registry>, resilience: ResilienceRuntime) -> Harness {
    let store = KeyStore::in_memory().await.expect("open store");
    spawn_auth_inner(registry, &[], store, Some(Arc::new(resilience))).await
}

async fn spawn_auth_inner(
    registry: Arc<Registry>,
    metadata_labels: &[&str],
    store: KeyStore,
    resilience: Option<Arc<ResilienceRuntime>>,
) -> Harness {
    let groups = store.load_groups().await.expect("load groups");
    let entries = store.load_auth_entries().await.expect("load entries");
    let keys = AuthState::load(groups, entries);
    let runtime = Arc::new(AuthRuntime {
        keys,
        store: store.clone(),
        admin_token_hash: hash_key(&master()),
        master: Some(MasterKey::from_env_value(&master()).expect("master key")),
    });
    let (logger, writer) = spawn_usage_writer(
        store.clone(),
        UsageWriterConfig {
            capacity: 64,
            batch_max: 500,
            flush_interval: Duration::from_millis(25),
        },
    );

    let metrics = Metrics::new();
    let labels: Vec<String> = metadata_labels.iter().map(|&l| l.to_owned()).collect();
    let tokens = TokenMetrics::register(&metrics, &labels).expect("register token metrics");
    let latency =
        lumen_telemetry::LatencyMetrics::register(&metrics).expect("register latency metrics");
    let mut state = AppState::new(metrics, registry, tokens, latency)
        .with_pricing(dollar_pricing())
        .with_auth(Arc::clone(&runtime))
        .with_usage(logger);
    if let Some(resilience) = resilience {
        state = state.with_resilience(resilience);
    }
    let base = common::spawn_state(state, LIMIT).await;

    Harness {
        base,
        store,
        runtime,
        client: reqwest::Client::new(),
        writer,
    }
}

// ---- Upstream fixtures ------------------------------------------------------

async fn mount_openai_embeddings(upstream: &MockServer, prompt_tokens: u32) {
    Mock::given(method("POST"))
        .and(path("/embeddings"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "object": "list",
            "data": [{ "object": "embedding", "index": 0, "embedding": [0.1, 0.2] }],
            "model": "text-embedding-3-small",
            "usage": { "prompt_tokens": prompt_tokens, "total_tokens": prompt_tokens }
        })))
        .mount(upstream)
        .await;
}

async fn mount_tei_embeddings(upstream: &MockServer) {
    // TEI's /embed is a bare vector array: NO usage anywhere (criterion 9).
    Mock::given(method("POST"))
        .and(path("/embed"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([[0.1, 0.2, 0.3]])))
        .mount(upstream)
        .await;
}

async fn mount_openai_chat(upstream: &MockServer) {
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "chatcmpl-1",
            "object": "chat.completion",
            "created": 1,
            "model": "gpt-4o-2024-08-06",
            "choices": [{
                "index": 0,
                "message": { "role": "assistant", "content": "hello" },
                "finish_reason": "stop"
            }],
            "usage": { "prompt_tokens": 12, "completion_tokens": 34, "total_tokens": 46 }
        })))
        .mount(upstream)
        .await;
}

async fn mount_cohere_rerank(upstream: &MockServer) {
    Mock::given(method("POST"))
        .and(path("/v2/rerank"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "results": [
                { "index": 0, "relevance_score": 0.9 },
                { "index": 1, "relevance_score": 0.1 }
            ],
            "meta": { "billed_units": { "search_units": 1 } }
        })))
        .mount(upstream)
        .await;
}

/// A TypeSafe `/v1/systemone` responder reporting `input_tokens` of usage
/// (and 20 free output tokens).
async fn mount_typesafe(upstream: &MockServer, input_tokens: u32) {
    Mock::given(method("POST"))
        .and(path("/v1/systemone"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "model": "jev-1.13.0",
            "answers": { "q": { "type": "noul", "noul": 0.9 } },
            "usage": { "input_tokens": input_tokens, "output_tokens": 20 }
        })))
        .mount(upstream)
        .await;
}

fn typesafe_decisions_body() -> Value {
    json!({
        "model": "typesafe/jev",
        "state": "abcd",
        "questions": { "q": { "type": "noul", "instructions": "?" } }
    })
}

fn embed_body() -> Value {
    // "abcd" = 4 bytes → exactly 1 estimated token → $1 at test pricing.
    json!({ "model": "openai/embed-small", "input": "abcd" })
}

// ---- Authentication ---------------------------------------------------------

#[tokio::test]
async fn missing_or_invalid_key_is_401_fg4004_before_upstream() {
    let upstream = MockServer::start().await;
    // No mounts: zero upstream traffic expected.
    let h = spawn_auth(full_registry(&upstream.uri()), &[]).await;

    // No Authorization header at all.
    let resp = h
        .client
        .post(format!("{}/v1/embeddings", h.base))
        .json(&embed_body())
        .send()
        .await
        .expect("send");
    assert_eq!(resp.status(), 401);
    let body: Value = resp.json().await.expect("json");
    assert_eq!(body["error"]["code"], "LM-4004");

    // A made-up key.
    let resp = h
        .client
        .post(format!("{}/v1/embeddings", h.base))
        .bearer_auth("fg-not-a-real-key")
        .json(&embed_body())
        .send()
        .await
        .expect("send");
    assert_eq!(resp.status(), 401);

    assert!(upstream.received_requests().await.expect("reqs").is_empty());
}

#[tokio::test]
async fn health_and_metrics_stay_open_when_auth_is_enabled() {
    let upstream = MockServer::start().await;
    let h = spawn_auth(full_registry(&upstream.uri()), &[]).await;

    let health = h
        .client
        .get(format!("{}/health", h.base))
        .send()
        .await
        .expect("health");
    assert_eq!(health.status(), 200);
    let metrics = h
        .client
        .get(format!("{}/metrics", h.base))
        .send()
        .await
        .expect("metrics");
    assert_eq!(metrics.status(), 200);
}

#[tokio::test]
async fn model_retrieve_sits_behind_virtual_key_auth() {
    let upstream = MockServer::start().await;
    let h = spawn_auth(full_registry(&upstream.uri()), &[]).await;

    // No key: 401 with the standard auth envelope, like every /v1 route.
    let resp = h
        .client
        .get(format!("{}/v1/models/openai/gpt", h.base))
        .send()
        .await
        .expect("send");
    assert_eq!(resp.status(), 401);
    let body: Value = resp.json().await.expect("json");
    assert_eq!(body["error"]["code"], "LM-4004");
    assert_eq!(body["error"]["type"], "invalid_request");

    // A slash-containing path (HF-style id) without a key must ALSO be the
    // 401 envelope, not a bare route-miss 404: the wildcard retrieve route
    // has to sit inside the same auth layer.
    let resp = h
        .client
        .get(format!("{}/v1/models/mistralai/mistral-7b", h.base))
        .send()
        .await
        .expect("send");
    assert_eq!(resp.status(), 401);
    let body: Value = resp.json().await.expect("json");
    assert_eq!(body["error"]["code"], "LM-4004");
    assert_eq!(body["error"]["type"], "invalid_request");

    // A valid virtual key gets the model object.
    let key = h.create_key(None, None, None).await;
    let resp = h
        .client
        .get(format!("{}/v1/models/openai/gpt", h.base))
        .bearer_auth(&key)
        .send()
        .await
        .expect("send");
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.expect("json");
    assert_eq!(body["id"], "openai/gpt");
    assert_eq!(body["object"], "model");
}

#[tokio::test]
async fn unmatched_route_falls_back_outside_auth_with_lm_1003() {
    // Issue #88: the route-miss fallback sits OUTSIDE the virtual-key auth
    // layer. An unmatched path answers with the LM-1003 route-not-found
    // envelope even when auth is enabled and no key is presented - a 404
    // envelope leaks no more than the bare 404 it replaces. This is distinct
    // from a MATCHED /v1 route without a key, which is 401 LM-4004 (that path
    // exists, so its existence is not the secret; its auth state is).
    let upstream = MockServer::start().await;
    let h = spawn_auth(full_registry(&upstream.uri()), &[]).await;

    // A wholly unknown path under /v1, no Authorization header.
    let resp = h
        .client
        .get(format!("{}/v1/does/not/exist", h.base))
        .send()
        .await
        .expect("send");
    assert_eq!(resp.status(), 404);
    let body: Value = resp.json().await.expect("json");
    assert_eq!(body["error"]["code"], "LM-1003");
    assert_eq!(body["error"]["type"], "invalid_request");

    // A trailing-slash near-miss of an operational route, likewise 404, never
    // 401.
    let resp = h
        .client
        .get(format!("{}/health/", h.base))
        .send()
        .await
        .expect("send");
    assert_eq!(resp.status(), 404);
    let body: Value = resp.json().await.expect("json");
    assert_eq!(body["error"]["code"], "LM-1003");
}

// ---- Hard budgets (criteria 1 & 2) -----------------------------------------

#[tokio::test]
async fn exhausted_budget_is_402_fg4001_with_zero_upstream_calls() {
    // Criterion 2: the refusal happens BEFORE any upstream call.
    let upstream = MockServer::start().await;
    let h = spawn_auth(full_registry(&upstream.uri()), &[]).await;
    // Budget covers nothing: the $1 estimate cannot be reserved.
    let key = h.create_key(Some(0.5), None, None).await;

    let resp = h
        .client
        .post(format!("{}/v1/embeddings", h.base))
        .bearer_auth(&key)
        .json(&embed_body())
        .send()
        .await
        .expect("send");
    assert_eq!(resp.status(), 402);
    let body: Value = resp.json().await.expect("json");
    assert_eq!(body["error"]["code"], "LM-4001");

    // wiremock received NOTHING (criterion 2).
    assert!(upstream.received_requests().await.expect("reqs").is_empty());
}

#[tokio::test]
async fn decisions_budget_is_enforced_before_the_upstream_call() {
    // ADR 017: decisions admission reserves the state+questions input
    // estimate (several tokens, i.e. several dollars here) like any other
    // capability; a key that cannot cover it never reaches TypeSafe.
    let upstream = MockServer::start().await;
    mount_typesafe(&upstream, 5).await;
    let h = spawn_auth(full_registry(&upstream.uri()), &[]).await;
    let key = h.create_key(Some(0.5), None, None).await;

    let resp = h
        .client
        .post(format!("{}/v1/decisions", h.base))
        .bearer_auth(&key)
        .json(&typesafe_decisions_body())
        .send()
        .await
        .expect("send");
    assert_eq!(resp.status(), 402);
    let body: Value = resp.json().await.expect("json");
    assert_eq!(body["error"]["code"], "LM-4001");
    assert!(upstream.received_requests().await.expect("reqs").is_empty());
}

#[tokio::test]
async fn decisions_usage_row_records_tokens_and_input_only_cost() {
    let upstream = MockServer::start().await;
    mount_typesafe(&upstream, 5).await;
    let h = spawn_auth(full_registry(&upstream.uri()), &[]).await;
    let key = h.create_key(Some(100.0), None, None).await;

    let resp = h
        .client
        .post(format!("{}/v1/decisions", h.base))
        .bearer_auth(&key)
        .json(&typesafe_decisions_body())
        .send()
        .await
        .expect("send");
    assert_eq!(resp.status(), 200);

    h.wait_usage_rows(1).await;
    let dump = h.store.debug_dump().await.expect("dump");
    // model, capability, tokens_in=5 / tokens_out=20 (upstream), cost $5:
    // output tokens are free at this price table.
    // Columns: model|model_used|capability|tokens_in|tokens_out|search_units|
    // cached|reasoning|cache_write|estimated|cost.
    assert!(
        dump.contains("'typesafe/jev'|'typesafe/jev'|'decisions'|5|20|NULL|NULL|NULL|NULL|0|5.0|"),
        "dump:\n{dump}"
    );
    // The request content never reaches the usage log.
    assert!(
        !dump.contains("abcd"),
        "state leaked into usage_log:\n{dump}"
    );
}

#[tokio::test]
async fn jev_rerank_is_billed_per_input_token() {
    // A token-priced reranker (Jev through a virtual model `remap`, ADR 014)
    // is charged the serving leaf's `cost_per_1m_input` on the upstream token
    // count, not only per search.
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/systemone"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "model": "jev-1.13.0",
            "answers": { "0": { "type": "noul", "noul": 0.7 } },
            "usage": { "input_tokens": 5, "output_tokens": 1 }
        })))
        .mount(&upstream)
        .await;
    let routing: Config = toml::from_str(
        r#"
        [[providers]]
        name = "typesafe"
        kind = "typesafe"
        [[providers.models]]
        id = "typesafe/jev"
        capabilities = ["decisions"]
        [[virtual_models]]
        id = "lumen/jev-rerank"
        capability = "rerank"
        strategy = "single"
        targets = [{ model = "typesafe/jev", remap = { instructions = "Relevant?" } }]
        "#,
    )
    .expect("valid routing config");
    let h = spawn_auth_routed(
        full_registry(&upstream.uri()),
        ResilienceRuntime::from_config(&routing, None),
    )
    .await;
    let key = h.create_key(Some(100.0), None, None).await;

    let resp = h
        .client
        .post(format!("{}/v1/rerank", h.base))
        .bearer_auth(&key)
        .json(&json!({ "model": "jev-rerank", "query": "q", "documents": ["d"] }))
        .send()
        .await
        .expect("send");
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.expect("json");
    assert_eq!(body["results"][0]["relevance_score"], 0.7);

    h.wait_usage_rows(1).await;
    let dump = h.store.debug_dump().await.expect("dump");
    // tokens_in=5 (upstream), one derived search unit priced at 0, $5 of
    // tokens at `jev`'s price (the leaf that served).
    assert!(
        dump.contains("'lumen/jev-rerank'|'typesafe/jev'|'rerank'|5|0|1|NULL|NULL|NULL|0|5.0|"),
        "dump:\n{dump}"
    );
}

/// A remapped rerank bills the template's questions, not only the query and
/// the documents: that is what a budget reserves, and what stands in for a
/// count the upstream did not report.
#[tokio::test]
async fn a_remapped_rerank_reserves_and_estimates_its_template() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/systemone"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "model": "jev-1.13.0",
            "answers": { "0": { "type": "noul", "noul": 0.7 } }
        })))
        .mount(&upstream)
        .await;
    let instructions = "word ".repeat(400); // about 500 tokens, $1 each
    let routing: Config = toml::from_str(&format!(
        r#"
        [[providers]]
        name = "typesafe"
        kind = "typesafe"
        [[providers.models]]
        id = "typesafe/jev"
        capabilities = ["decisions"]
        [[virtual_models]]
        id = "lumen/jev-rerank"
        capability = "rerank"
        strategy = "single"
        targets = [{{ model = "typesafe/jev", remap = {{ instructions = "{instructions}" }} }}]
        "#
    ))
    .expect("valid routing config");
    let h = spawn_auth_routed(
        full_registry(&upstream.uri()),
        ResilienceRuntime::from_config(&routing, None),
    )
    .await;
    let post = |key: String| {
        h.client
            .post(format!("{}/v1/rerank", h.base))
            .bearer_auth(key)
            .json(&json!({ "model": "jev-rerank", "query": "q", "documents": ["d"] }))
            .send()
    };

    let small = h.create_key(Some(400.0), None, None).await;
    assert_eq!(post(small).await.expect("send").status(), 402);
    assert!(upstream.received_requests().await.expect("reqs").is_empty());

    let key = h.create_key(Some(2_000.0), None, None).await;
    let resp = post(key).await.expect("send");
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.expect("json");
    assert_eq!(body["usage"]["tokens_estimated"], true);
    let tokens = body["usage"]["total_tokens"].as_u64().expect("tokens");
    assert!((500..700).contains(&tokens), "{tokens}");
}

#[tokio::test]
async fn decisions_are_refunded_on_an_upstream_error_and_settled_on_a_disconnect() {
    // ADR 030: a request the upstream refused leaves the key's spend at 0; one
    // the client abandoned mid-call settles its input estimate.
    let failing = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/systemone"))
        .respond_with(ResponseTemplate::new(422))
        .mount(&failing)
        .await;
    let h = spawn_auth(full_registry(&failing.uri()), &[]).await;
    let key = h.create_key(Some(100.0), None, None).await;
    let entry = h
        .runtime
        .keys
        .authenticate(&key, lumen_server::auth::now_unix())
        .expect("key");

    let resp = h
        .client
        .post(format!("{}/v1/decisions", h.base))
        .bearer_auth(&key)
        .json(&typesafe_decisions_body())
        .send()
        .await
        .expect("send");
    assert_eq!(resp.status(), 502);
    assert_eq!(entry.spent_micro(), 0, "refunded after an upstream error");

    let slow = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/systemone"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({ "model": "typesafe/jev", "answers": {} }))
                .set_delay(Duration::from_secs(3)),
        )
        .mount(&slow)
        .await;
    let h = spawn_auth(full_registry(&slow.uri()), &[]).await;
    let key = h.create_key(Some(100.0), None, None).await;
    let entry = h
        .runtime
        .keys
        .authenticate(&key, lumen_server::auth::now_unix())
        .expect("key");
    let result = h
        .client
        .post(format!("{}/v1/decisions", h.base))
        .bearer_auth(&key)
        .timeout(Duration::from_millis(200))
        .json(&typesafe_decisions_body())
        .send()
        .await;
    assert!(result.is_err(), "client should have timed out");
    assert_eq!(slow.received_requests().await.expect("reqs").len(), 1);
    h.wait_usage_rows(1).await;
    let (cost, estimated, status): (f64, bool, i64) =
        sqlx::query_as("SELECT cost, estimated, status FROM usage_log")
            .fetch_one(h.store.pool())
            .await
            .expect("row");
    assert!(cost > 0.0);
    assert_eq!((estimated, status), (true, 499));
    assert_eq!(entry.spent_micro(), lumen_auth::state::usd_to_micro(cost));
}

#[tokio::test]
async fn race_50_concurrent_requests_on_budget_for_10_exactly_10_pass() {
    // Criterion 1, at the HTTP level: 50 concurrent $1 requests against a
    // $10 budget → exactly 10 × 200, 40 × 402, zero overrun.
    let upstream = MockServer::start().await;
    mount_openai_embeddings(&upstream, 1).await;
    let h = spawn_auth(full_registry(&upstream.uri()), &[]).await;
    let key = h.create_key(Some(10.0), None, None).await;

    let mut futures = Vec::new();
    for _ in 0..50 {
        let client = h.client.clone();
        let url = format!("{}/v1/embeddings", h.base);
        let key = key.clone();
        futures.push(tokio::spawn(async move {
            client
                .post(url)
                .bearer_auth(key)
                .json(&embed_body())
                .send()
                .await
                .expect("send")
                .status()
                .as_u16()
        }));
    }
    let mut ok = 0;
    let mut rejected = 0;
    for f in futures {
        match f.await.expect("task") {
            200 => ok += 1,
            402 => rejected += 1,
            other => panic!("unexpected status {other}"),
        }
    }
    assert_eq!(ok, 10, "exactly the budget-covered requests pass");
    assert_eq!(rejected, 40);
    // Exactly 10 calls reached the provider.
    assert_eq!(upstream.received_requests().await.expect("reqs").len(), 10);
}

#[tokio::test]
async fn restart_reloads_flushed_budgets_and_an_exhausted_key_stays_exhausted() {
    // Criterion 6.
    let upstream = MockServer::start().await;
    mount_openai_embeddings(&upstream, 1).await;
    let h = spawn_auth(full_registry(&upstream.uri()), &[]).await;
    let key = h.create_key(Some(1.0), None, None).await;

    let resp = h
        .client
        .post(format!("{}/v1/embeddings", h.base))
        .bearer_auth(&key)
        .json(&embed_body())
        .send()
        .await
        .expect("send");
    assert_eq!(resp.status(), 200);

    // Simulate the periodic flush, then a restart over the same database.
    let dirty = h.runtime.keys.drain_dirty();
    assert!(!dirty.is_empty(), "spend must be flushable");
    h.store.persist_budgets(&dirty).await.expect("flush");

    let restarted =
        spawn_auth_with_store(full_registry(&upstream.uri()), &[], h.store.clone()).await;
    let resp = restarted
        .client
        .post(format!("{}/v1/embeddings", restarted.base))
        .bearer_auth(&key)
        .json(&embed_body())
        .send()
        .await
        .expect("send");
    assert_eq!(resp.status(), 402, "reloaded budget stays exhausted");
}

// ---- Quotas ------------------------------------------------------------------

#[tokio::test]
async fn rpm_quota_is_429_fg4002_with_retry_after() {
    let upstream = MockServer::start().await;
    mount_openai_embeddings(&upstream, 1).await;
    let h = spawn_auth(full_registry(&upstream.uri()), &[]).await;
    let key = h.create_key(None, Some(1), None).await;

    let url = format!("{}/v1/embeddings", h.base);
    let first = h
        .client
        .post(&url)
        .bearer_auth(&key)
        .json(&embed_body())
        .send()
        .await
        .expect("send");
    assert_eq!(first.status(), 200);

    let second = h
        .client
        .post(&url)
        .bearer_auth(&key)
        .json(&embed_body())
        .send()
        .await
        .expect("send");
    assert_eq!(second.status(), 429);
    assert!(second.headers().contains_key("retry-after"));
    let body: Value = second.json().await.expect("json");
    assert_eq!(body["error"]["code"], "LM-4002");
}

#[tokio::test]
async fn tpm_quota_is_429_fg4003() {
    let upstream = MockServer::start().await;
    mount_openai_embeddings(&upstream, 1).await;
    let h = spawn_auth(full_registry(&upstream.uri()), &[]).await;
    // 1 token per minute: the first request ("abcd" ≈ 1 token) uses it all.
    let key = h.create_key(None, None, Some(1)).await;

    let url = format!("{}/v1/embeddings", h.base);
    assert_eq!(
        h.client
            .post(&url)
            .bearer_auth(&key)
            .json(&embed_body())
            .send()
            .await
            .expect("send")
            .status(),
        200
    );
    let second = h
        .client
        .post(&url)
        .bearer_auth(&key)
        .json(&embed_body())
        .send()
        .await
        .expect("send");
    assert_eq!(second.status(), 429);
    let body: Value = second.json().await.expect("json");
    assert_eq!(body["error"]["code"], "LM-4003");
}

// ---- Usage logging (criteria 3 & 4) -----------------------------------------

#[tokio::test]
async fn dead_usage_writer_never_blocks_requests_and_drops_are_counted() {
    // Criteria 3 + 4 (HTTP level): with the writer killed - the extreme
    // stand-in for a locked/unavailable DB - every log entry is dropped and
    // counted, and requests keep flowing at full speed. The full-but-alive
    // channel variant is covered deterministically by the auth crate's
    // `full_channel_drops_instead_of_blocking` unit test.
    let upstream = MockServer::start().await;
    mount_openai_embeddings(&upstream, 1).await;
    let h = spawn_auth(full_registry(&upstream.uri()), &[]).await;
    h.writer.abort(); // nobody drains the channel any more
    let key = h.create_key(None, None, None).await;

    let url = format!("{}/v1/embeddings", h.base);
    let started = std::time::Instant::now();
    for _ in 0..70 {
        let resp = h
            .client
            .post(&url)
            .bearer_auth(&key)
            .json(&embed_body())
            .send()
            .await
            .expect("send");
        assert_eq!(resp.status(), 200, "request path must not block on logging");
    }
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "requests must not be slowed by the dead writer"
    );

    let metrics = h.metrics_text().await;
    assert!(
        metrics.contains("lumen_usage_log_dropped_total 70"),
        "every entry dropped AND counted, metrics:\n{metrics}"
    );
}

#[tokio::test]
async fn successful_requests_land_in_the_usage_log_with_cost() {
    let upstream = MockServer::start().await;
    mount_openai_embeddings(&upstream, 3).await;
    let h = spawn_auth(full_registry(&upstream.uri()), &[]).await;
    let key = h.create_key(Some(100.0), None, None).await;

    let resp = h
        .client
        .post(format!("{}/v1/embeddings", h.base))
        .bearer_auth(&key)
        .json(&embed_body())
        .send()
        .await
        .expect("send");
    assert_eq!(resp.status(), 200);

    h.wait_usage_rows(1).await;
    let dump = h.store.debug_dump().await.expect("dump");
    // model, capability, tokens_in=3 (upstream), cost $3, status 200.
    assert!(dump.contains("'openai/embed-small'"), "dump:\n{dump}");
    assert!(dump.contains("'embed'"));
    assert!(dump.contains("|3|0|"), "tokens_in=3, tokens_out=0:\n{dump}");
    assert!(dump.contains("3.0"), "cost at $1/token:\n{dump}");
}

#[tokio::test]
async fn rejected_requests_land_in_the_usage_log_with_the_rejection_status() {
    // M5 point 3: a request refused at admission (here 402, budget) still
    // produces a status-only usage row - zero tokens, zero cost - so per-key
    // rejection analytics work. No upstream call happens.
    let upstream = MockServer::start().await;
    let h = spawn_auth(full_registry(&upstream.uri()), &[]).await;
    // Budget covers nothing: the $1 estimate cannot be reserved → 402.
    let key = h.create_key(Some(0.5), None, None).await;

    let resp = h
        .client
        .post(format!("{}/v1/embeddings", h.base))
        .bearer_auth(&key)
        .json(&embed_body())
        .send()
        .await
        .expect("send");
    assert_eq!(resp.status(), 402);

    h.wait_usage_rows(1).await;
    let dump = h.store.debug_dump().await.expect("dump");
    // The refused capability/model, status 402, and zero tokens are recorded.
    assert!(dump.contains("'openai/embed-small'"), "dump:\n{dump}");
    assert!(dump.contains("'embed'"), "dump:\n{dump}");
    assert!(dump.contains("|402|"), "status 402 recorded:\n{dump}");
    assert!(
        dump.contains("|0|0|"),
        "zero tokens on a rejection:\n{dump}"
    );

    // Still no upstream traffic (the refusal is before any provider call).
    assert!(upstream.received_requests().await.expect("reqs").is_empty());
}

/// Refusals are free and fast, and the usage log is shared: past 60 a minute
/// a key's refusals are counted, not logged, and served requests always are.
#[tokio::test]
async fn a_key_logs_a_bounded_number_of_refusals_a_minute() {
    let upstream = MockServer::start().await;
    mount_openai_embeddings(&upstream, 1).await;
    let h = spawn_auth(full_registry(&upstream.uri()), &[]).await;
    let refused = h.create_key(Some(0.5), None, None).await;
    let served = h.create_key(None, None, None).await;
    let post = |key: &str| {
        h.client
            .post(format!("{}/v1/embeddings", h.base))
            .bearer_auth(key)
            .json(&embed_body())
            .send()
    };
    for _ in 0..200 {
        assert_eq!(post(&refused).await.expect("send").status(), 402);
    }
    assert_eq!(post(&served).await.expect("send").status(), 200);

    // The served row is the last one queued: once it is there, all are.
    let mut dump = String::new();
    for _ in 0..200 {
        dump = h.store.debug_dump().await.expect("dump");
        if dump.contains("|200|") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(dump.contains("|200|"), "the served request is logged");
    // The minute may turn over during the loop: at most two windows.
    let logged = dump.matches("|402|").count();
    assert!((60..=120).contains(&logged), "{logged}");
    let metrics = h
        .client
        .get(format!("{}/metrics", h.base))
        .send()
        .await
        .expect("send")
        .text()
        .await
        .expect("text");
    let unlogged = format!("lumen_usage_refusals_unlogged_total {}", 200 - logged);
    assert!(metrics.contains(&unlogged), "{unlogged}\n{metrics}");
}

#[tokio::test]
async fn a_quota_rejection_is_also_logged() {
    // M5 point 3, the 429 variant: after the RPM cap is hit, the refused
    // request produces its own status-only row (status 429) alongside the
    // successful one.
    let upstream = MockServer::start().await;
    mount_openai_embeddings(&upstream, 1).await;
    let h = spawn_auth(full_registry(&upstream.uri()), &[]).await;
    let key = h.create_key(None, Some(1), None).await;

    let url = format!("{}/v1/embeddings", h.base);
    let first = h
        .client
        .post(&url)
        .bearer_auth(&key)
        .json(&embed_body())
        .send()
        .await
        .expect("send");
    assert_eq!(first.status(), 200);
    let second = h
        .client
        .post(&url)
        .bearer_auth(&key)
        .json(&embed_body())
        .send()
        .await
        .expect("send");
    assert_eq!(second.status(), 429);

    // Two rows: the success (200) and the rejection (429).
    h.wait_usage_rows(2).await;
    let dump = h.store.debug_dump().await.expect("dump");
    assert!(dump.contains("|429|"), "429 rejection recorded:\n{dump}");
    assert!(dump.contains("|200|"), "200 success recorded:\n{dump}");
}

#[tokio::test]
async fn metadata_numeric_and_bool_values_are_stored_typed() {
    // M5 point 4: the usage-log metadata JSON keeps original value types, so
    // numeric/boolean filtering (SQLite json_extract) is possible - numbers
    // and bools are NOT stringified.
    let upstream = MockServer::start().await;
    mount_openai_embeddings(&upstream, 1).await;
    let h = spawn_auth(full_registry(&upstream.uri()), &[]).await;
    let key = h.create_key(None, None, None).await;

    let resp = h
        .client
        .post(format!("{}/v1/embeddings", h.base))
        .bearer_auth(&key)
        .header(
            "x-lumen-metadata",
            r#"{"batch":42,"canary":true,"team":"search"}"#,
        )
        .json(&embed_body())
        .send()
        .await
        .expect("send");
    assert_eq!(resp.status(), 200);

    h.wait_usage_rows(1).await;
    let dump = h.store.debug_dump().await.expect("dump");
    assert!(
        dump.contains(r#""batch":42"#),
        "number stays typed:\n{dump}"
    );
    assert!(
        dump.contains(r#""canary":true"#),
        "bool stays typed:\n{dump}"
    );
    assert!(
        dump.contains(r#""team":"search""#),
        "string stays quoted:\n{dump}"
    );
    assert!(
        !dump.contains(r#""batch":"42""#),
        "number must not be stringified:\n{dump}"
    );
}

// ---- Token accounting (criteria 9, 10, 11) ----------------------------------

#[tokio::test]
async fn tei_embeddings_without_upstream_usage_are_estimated_never_zero() {
    // Criterion 9.
    let upstream = MockServer::start().await;
    mount_tei_embeddings(&upstream).await;
    let h = spawn_auth(full_registry(&upstream.uri()), &[]).await;
    let key = h.create_key(None, None, None).await;

    let resp = h
        .client
        .post(format!("{}/v1/embeddings", h.base))
        .bearer_auth(&key)
        .json(&json!({ "model": "tei/tei-embed", "input": "twelve bytes" }))
        .send()
        .await
        .expect("send");
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.expect("json");
    // The response surfaces the (flagged) estimate - never a silent zero.
    assert!(body["usage"]["prompt_tokens"].as_u64().expect("tokens") > 0);
    assert_eq!(body["usage"]["estimated"], true);

    let metrics = h.metrics_text().await;
    assert!(metrics.contains(r#"estimated="true""#), "{metrics}");
    assert!(metrics.contains(r#"model="tei/tei-embed""#));
    // The dedicated estimation counter moved too.
    assert!(!metrics.contains("lumen_tokens_estimated_total 0"));

    h.wait_usage_rows(1).await;
    let dump = h.store.debug_dump().await.expect("dump");
    // estimated=1 in the log; tokens_in = ceil(12/4) = 3.
    assert!(dump.contains("|3|0|"), "estimated 3 input tokens:\n{dump}");
}

#[tokio::test]
async fn openai_embeddings_use_upstream_usage_unestimated() {
    // Criterion 10.
    let upstream = MockServer::start().await;
    mount_openai_embeddings(&upstream, 7).await;
    let h = spawn_auth(full_registry(&upstream.uri()), &[]).await;
    let key = h.create_key(None, None, None).await;

    let resp = h
        .client
        .post(format!("{}/v1/embeddings", h.base))
        .bearer_auth(&key)
        .json(&embed_body())
        .send()
        .await
        .expect("send");
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.expect("json");
    assert_eq!(body["usage"]["prompt_tokens"], 7);
    assert!(body["usage"].get("estimated").is_none());

    let metrics = h.metrics_text().await;
    assert!(metrics.contains(r#"estimated="false""#), "{metrics}");
    assert!(metrics.contains("lumen_tokens_estimated_total 0"));
}

#[tokio::test]
async fn every_capability_feeds_the_token_counters_with_its_own_labels() {
    // Criterion 11: chat + embed + rerank each increment lumen_tokens_total
    // with the right capability/direction; rerank also counts search units.
    let upstream = MockServer::start().await;
    mount_openai_chat(&upstream).await;
    mount_openai_embeddings(&upstream, 3).await;
    mount_cohere_rerank(&upstream).await;
    let h = spawn_auth(full_registry(&upstream.uri()), &[]).await;
    let key = h.create_key(None, None, None).await;

    let chat = h
        .client
        .post(format!("{}/v1/chat/completions", h.base))
        .bearer_auth(&key)
        .json(&json!({
            "model": "openai/gpt",
            "messages": [{ "role": "user", "content": "hi" }],
            "max_tokens": 50
        }))
        .send()
        .await
        .expect("chat");
    assert_eq!(chat.status(), 200);

    let embed = h
        .client
        .post(format!("{}/v1/embeddings", h.base))
        .bearer_auth(&key)
        .json(&embed_body())
        .send()
        .await
        .expect("embed");
    assert_eq!(embed.status(), 200);

    let rerank = h
        .client
        .post(format!("{}/v1/rerank", h.base))
        .bearer_auth(&key)
        .json(&json!({
            "model": "cohere/rerank-fast",
            "query": "q",
            "documents": ["a", "b"]
        }))
        .send()
        .await
        .expect("rerank");
    assert_eq!(rerank.status(), 200);

    let metrics = h.metrics_text().await;
    for needle in [
        r#"capability="chat""#,
        r#"capability="embed""#,
        r#"capability="rerank""#,
        r#"direction="input""#,
        r#"direction="output""#,
        "lumen_rerank_search_units_total",
        r#"model="cohere/rerank-fast""#,
    ] {
        assert!(metrics.contains(needle), "missing {needle} in:\n{metrics}");
    }
}

#[tokio::test]
async fn streaming_chat_reads_usage_from_the_final_chunk() {
    // The stream sniffer extracts upstream usage (5.4b) and the usage log
    // records it unestimated.
    let upstream = MockServer::start().await;
    let sse_body = concat!(
        "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"created\":1,",
        "\"model\":\"gpt-4o-2024-08-06\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"}}]}\n\n",
        "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"created\":1,",
        "\"model\":\"gpt-4o-2024-08-06\",\"choices\":[],",
        "\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":34,\"total_tokens\":46}}\n\n",
        "data: [DONE]\n\n"
    );
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_raw(sse_body, "text/event-stream"),
        )
        .mount(&upstream)
        .await;
    let h = spawn_auth(full_registry(&upstream.uri()), &[]).await;
    let key = h.create_key(Some(100.0), None, None).await;

    let resp = h
        .client
        .post(format!("{}/v1/chat/completions", h.base))
        .bearer_auth(&key)
        .json(&json!({
            "model": "openai/gpt",
            "messages": [{ "role": "user", "content": "hi" }],
            "max_tokens": 40,
            "stream": true
        }))
        .send()
        .await
        .expect("send");
    assert_eq!(resp.status(), 200);
    let text = resp.text().await.expect("stream body");
    assert!(text.contains("data: [DONE]"));

    h.wait_usage_rows(1).await;
    let dump = h.store.debug_dump().await.expect("dump");
    assert!(dump.contains("|12|34|"), "upstream 12 in / 34 out:\n{dump}");

    let metrics = h.metrics_text().await;
    assert!(metrics.contains(r#"estimated="false""#), "{metrics}");
}

// ---- Metadata, ADR 002 (criteria 7 & 8) --------------------------------------

#[tokio::test]
async fn metadata_lands_in_usage_log_and_only_allowlisted_keys_become_labels() {
    // Criterion 7.
    let upstream = MockServer::start().await;
    mount_openai_embeddings(&upstream, 1).await;
    let h = spawn_auth(full_registry(&upstream.uri()), &["team"]).await;
    let key = h.create_key(None, None, None).await;

    let resp = h
        .client
        .post(format!("{}/v1/embeddings", h.base))
        .bearer_auth(&key)
        .header("x-lumen-metadata", r#"{"team":"search","user_dim":"u-42"}"#)
        .json(&embed_body())
        .send()
        .await
        .expect("send");
    assert_eq!(resp.status(), 200);

    // Full object in the usage log.
    h.wait_usage_rows(1).await;
    let dump = h.store.debug_dump().await.expect("dump");
    assert!(dump.contains(r#""team":"search""#), "{dump}");
    assert!(dump.contains(r#""user_dim":"u-42""#), "{dump}");

    // Prometheus: the allowlisted key becomes a label; the other key creates
    // NO time series (its value appears nowhere in the exposition).
    let metrics = h.metrics_text().await;
    assert!(metrics.contains(r#"team="search""#), "{metrics}");
    assert!(!metrics.contains("user_dim"), "{metrics}");
    assert!(!metrics.contains("u-42"), "{metrics}");
}

#[tokio::test]
async fn malformed_metadata_never_fails_the_request() {
    // Criterion 8.
    let upstream = MockServer::start().await;
    mount_openai_embeddings(&upstream, 1).await;
    let h = spawn_auth(full_registry(&upstream.uri()), &["team"]).await;
    let key = h.create_key(None, None, None).await;

    let resp = h
        .client
        .post(format!("{}/v1/embeddings", h.base))
        .bearer_auth(&key)
        .header("x-lumen-metadata", "definitely{not json")
        .json(&embed_body())
        .send()
        .await
        .expect("send");
    assert_eq!(resp.status(), 200, "the request must succeed anyway");

    let metrics = h.metrics_text().await;
    assert!(
        metrics.contains("lumen_metadata_rejected_total 1"),
        "{metrics}"
    );
    // Nothing leaked into labels.
    assert!(metrics.contains(r#"team="""#), "{metrics}");
}

// ---- Admin API (§5.5, criterion 5) -------------------------------------------

#[tokio::test]
async fn admin_requires_the_master_key() {
    let upstream = MockServer::start().await;
    let h = spawn_auth(full_registry(&upstream.uri()), &[]).await;

    let no_auth = h
        .client
        .get(format!("{}/admin/keys", h.base))
        .send()
        .await
        .expect("send");
    assert_eq!(no_auth.status(), 401);

    let wrong = h
        .client
        .get(format!("{}/admin/keys", h.base))
        .bearer_auth("b".repeat(64))
        .send()
        .await
        .expect("send");
    assert_eq!(wrong.status(), 401);

    // A virtual key is NOT an admin key.
    let vkey = h.create_key(None, None, None).await;
    let with_vkey = h
        .client
        .get(format!("{}/admin/keys", h.base))
        .bearer_auth(&vkey)
        .send()
        .await
        .expect("send");
    assert_eq!(with_vkey.status(), 401);
}

#[tokio::test]
async fn admin_lifecycle_create_use_patch_disable() {
    let upstream = MockServer::start().await;
    mount_openai_embeddings(&upstream, 1).await;
    let h = spawn_auth(full_registry(&upstream.uri()), &[]).await;

    // Create through the API: the ONLY moment the plaintext is visible.
    let created = h
        .client
        .post(format!("{}/admin/keys", h.base))
        .bearer_auth(master())
        .json(&json!({ "name": "team-search", "budget_max": 5.0 }))
        .send()
        .await
        .expect("create");
    assert_eq!(created.status(), 201);
    let body: Value = created.json().await.expect("json");
    let plaintext = body["key"].as_str().expect("key").to_owned();
    let id = body["id"].as_str().expect("id").to_owned();
    assert!(plaintext.starts_with("fg-"));
    assert_eq!(body["budget_max"], 5.0);

    // Criterion 5 (DB half): the plaintext exists nowhere at rest.
    let dump = h.store.debug_dump().await.expect("dump");
    assert!(
        !dump.contains(&plaintext),
        "plaintext key stored somewhere!"
    );

    // The key is usable immediately, without a restart.
    let use_it = h
        .client
        .post(format!("{}/v1/embeddings", h.base))
        .bearer_auth(&plaintext)
        .json(&embed_body())
        .send()
        .await
        .expect("send");
    assert_eq!(use_it.status(), 200);

    // List shows the record but never key material.
    let list = h
        .client
        .get(format!("{}/admin/keys", h.base))
        .bearer_auth(master())
        .send()
        .await
        .expect("list");
    let listed: Value = list.json().await.expect("json");
    assert_eq!(listed[0]["name"], "team-search");
    assert!(!listed.to_string().contains(&plaintext));

    // Disable via PATCH → refused on the very next call.
    let patched = h
        .client
        .patch(format!("{}/admin/keys/{id}", h.base))
        .bearer_auth(master())
        .json(&json!({ "disabled": true }))
        .send()
        .await
        .expect("patch");
    assert_eq!(patched.status(), 200);
    let denied = h
        .client
        .post(format!("{}/v1/embeddings", h.base))
        .bearer_auth(&plaintext)
        .json(&embed_body())
        .send()
        .await
        .expect("send");
    assert_eq!(denied.status(), 401);
}

#[tokio::test]
async fn admin_delete_stops_authentication_immediately_and_hides_the_key() {
    let upstream = MockServer::start().await;
    mount_openai_embeddings(&upstream, 1).await;
    let h = spawn_auth(full_registry(&upstream.uri()), &[]).await;

    let created = h
        .client
        .post(format!("{}/admin/keys", h.base))
        .bearer_auth(master())
        .json(&json!({ "name": "doomed" }))
        .send()
        .await
        .expect("create");
    assert_eq!(created.status(), 201);
    let body: Value = created.json().await.expect("json");
    let plaintext = body["key"].as_str().expect("key").to_owned();
    let id = body["id"].as_str().expect("id").to_owned();

    // The key works before deletion.
    let before = h
        .client
        .post(format!("{}/v1/embeddings", h.base))
        .bearer_auth(&plaintext)
        .json(&embed_body())
        .send()
        .await
        .expect("send");
    assert_eq!(before.status(), 200);

    // DELETE tombstones the key.
    let deleted = h
        .client
        .delete(format!("{}/admin/keys/{id}", h.base))
        .bearer_auth(master())
        .send()
        .await
        .expect("delete");
    assert_eq!(deleted.status(), 204);

    // It stops authenticating IMMEDIATELY - no restart.
    let after = h
        .client
        .post(format!("{}/v1/embeddings", h.base))
        .bearer_auth(&plaintext)
        .json(&embed_body())
        .send()
        .await
        .expect("send");
    assert_eq!(after.status(), 401);

    // Hidden from the default list...
    let list: Value = h
        .client
        .get(format!("{}/admin/keys", h.base))
        .bearer_auth(master())
        .send()
        .await
        .expect("list")
        .json()
        .await
        .expect("json");
    assert!(
        list.as_array()
            .expect("array")
            .iter()
            .all(|k| k["id"] != *id),
        "deleted key must not appear by default: {list}"
    );
    // ...but visible as a tombstone with ?include_deleted=true.
    let all: Value = h
        .client
        .get(format!("{}/admin/keys?include_deleted=true", h.base))
        .bearer_auth(master())
        .send()
        .await
        .expect("list all")
        .json()
        .await
        .expect("json");
    let tombstone = all
        .as_array()
        .expect("array")
        .iter()
        .find(|k| k["id"] == *id)
        .expect("tombstone listed");
    assert!(tombstone["deleted_at"].is_i64());

    // Further PATCH or DELETE behaves like an unknown id: 404 LM-1003.
    let patch = h
        .client
        .patch(format!("{}/admin/keys/{id}", h.base))
        .bearer_auth(master())
        .json(&json!({ "disabled": false }))
        .send()
        .await
        .expect("patch");
    assert_eq!(patch.status(), 404);
    let patch_body: Value = patch.json().await.expect("json");
    assert_eq!(patch_body["error"]["code"], "LM-1003");

    let again = h
        .client
        .delete(format!("{}/admin/keys/{id}", h.base))
        .bearer_auth(master())
        .send()
        .await
        .expect("delete again");
    assert_eq!(again.status(), 404);
}

#[tokio::test]
async fn admin_rotate_swaps_the_plaintext_live_and_preserves_spend() {
    let upstream = MockServer::start().await;
    mount_openai_embeddings(&upstream, 1).await;
    let h = spawn_auth(full_registry(&upstream.uri()), &[]).await;

    // $2 budget at $1 per request: spend half of it on the OLD key.
    let created = h
        .client
        .post(format!("{}/admin/keys", h.base))
        .bearer_auth(master())
        .json(&json!({ "name": "rotator", "budget_max": 2.0 }))
        .send()
        .await
        .expect("create");
    assert_eq!(created.status(), 201);
    let body: Value = created.json().await.expect("json");
    let old_key = body["key"].as_str().expect("key").to_owned();
    let id = body["id"].as_str().expect("id").to_owned();

    let spend = h
        .client
        .post(format!("{}/v1/embeddings", h.base))
        .bearer_auth(&old_key)
        .json(&embed_body())
        .send()
        .await
        .expect("send");
    assert_eq!(spend.status(), 200);

    // Rotate: same response contract as creation.
    let rotated = h
        .client
        .post(format!("{}/admin/keys/{id}/rotate", h.base))
        .bearer_auth(master())
        .send()
        .await
        .expect("rotate");
    assert_eq!(rotated.status(), 200);
    let rotated_body: Value = rotated.json().await.expect("json");
    let new_key = rotated_body["key"].as_str().expect("key").to_owned();
    assert!(new_key.starts_with("fg-"));
    assert_ne!(new_key, old_key, "rotation must mint a new secret");
    assert_eq!(rotated_body["id"], *id, "identity is preserved");
    assert_eq!(rotated_body["budget_max"], 2.0);
    assert_eq!(rotated_body["name"], "rotator");

    // The new plaintext never lands at rest.
    let dump = h.store.debug_dump().await.expect("dump");
    assert!(!dump.contains(&new_key), "rotated plaintext stored!");

    // The old plaintext stops working IMMEDIATELY...
    let old_denied = h
        .client
        .post(format!("{}/v1/embeddings", h.base))
        .bearer_auth(&old_key)
        .json(&embed_body())
        .send()
        .await
        .expect("send");
    assert_eq!(old_denied.status(), 401);

    // ...the new one works without a restart and inherits the spend: the
    // second dollar fits the $2 budget, the third request is refused. If
    // rotation had reset the spend this third call would still pass.
    let second = h
        .client
        .post(format!("{}/v1/embeddings", h.base))
        .bearer_auth(&new_key)
        .json(&embed_body())
        .send()
        .await
        .expect("send");
    assert_eq!(second.status(), 200);
    let third = h
        .client
        .post(format!("{}/v1/embeddings", h.base))
        .bearer_auth(&new_key)
        .json(&embed_body())
        .send()
        .await
        .expect("send");
    assert_eq!(third.status(), 402, "spend must survive rotation");
}

#[tokio::test]
async fn admin_delete_persists_final_spend_before_eviction() {
    // Regression: once `keys.remove` drops the live entry, the periodic
    // flusher's `drain_dirty` will never see it again - so the accrued spend
    // since the last flush must be persisted as part of delete itself, or
    // the tombstone's `budget_spent` freezes at a stale value.
    let upstream = MockServer::start().await;
    mount_openai_embeddings(&upstream, 1).await;
    let h = spawn_auth(full_registry(&upstream.uri()), &[]).await;

    let created = h
        .client
        .post(format!("{}/admin/keys", h.base))
        .bearer_auth(master())
        .json(&json!({ "name": "spender", "budget_max": 10.0 }))
        .send()
        .await
        .expect("create");
    let body: Value = created.json().await.expect("json");
    let plaintext = body["key"].as_str().expect("key").to_owned();
    let id = body["id"].as_str().expect("id").to_owned();

    // Spend $1 without ever running the periodic flush - the DB row still
    // shows budget_spent = 0 at this point.
    let spend = h
        .client
        .post(format!("{}/v1/embeddings", h.base))
        .bearer_auth(&plaintext)
        .json(&embed_body())
        .send()
        .await
        .expect("send");
    assert_eq!(spend.status(), 200);

    let deleted = h
        .client
        .delete(format!("{}/admin/keys/{id}", h.base))
        .bearer_auth(master())
        .send()
        .await
        .expect("delete");
    assert_eq!(deleted.status(), 204);

    let all = h.store.list_keys(true).await.expect("list all");
    let tombstone = all.iter().find(|k| k.id == id).expect("tombstone present");
    assert_eq!(
        tombstone.budget_spent, 1.0,
        "the last dollar spent before delete must be persisted, not lost"
    );
}

#[tokio::test]
async fn admin_delete_retry_evicts_a_zombie_key_from_memory() {
    // Regression: a client that disconnects between the DB tombstone write
    // and the in-memory eviction - or simply retries after the tombstone
    // already landed - must not leave the key authenticating from memory
    // forever. This simulates that missed-eviction race directly (re-
    // inserting the pre-delete live entry after a real delete already
    // tombstoned the DB row) and asserts the RETRY still evicts it, even
    // though the DB half of that second call reports "already gone".
    let upstream = MockServer::start().await;
    mount_openai_embeddings(&upstream, 1).await;
    let h = spawn_auth(full_registry(&upstream.uri()), &[]).await;

    let created = h
        .client
        .post(format!("{}/admin/keys", h.base))
        .bearer_auth(master())
        .json(&json!({ "name": "zombie" }))
        .send()
        .await
        .expect("create");
    let body: Value = created.json().await.expect("json");
    let plaintext = body["key"].as_str().expect("key").to_owned();
    let id = body["id"].as_str().expect("id").to_owned();

    // A normal delete: DB tombstoned AND memory evicted in the same call.
    let first = h
        .client
        .delete(format!("{}/admin/keys/{id}", h.base))
        .bearer_auth(master())
        .send()
        .await
        .expect("delete");
    assert_eq!(first.status(), 204);

    // Simulate the missed-eviction race: reinstate the live entry exactly as
    // it looked right before deletion, as if `auth.keys.remove` had never
    // run on the first call (e.g. the client disconnected right after the DB
    // write completed).
    let zombie = VirtualKeyRecord {
        id: id.clone(),
        name: "zombie".to_owned(),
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
    h.runtime.keys.upsert(hash_key(&plaintext), &zombie);
    assert!(
        h.runtime.keys.authenticate(&plaintext, 0).is_some(),
        "zombie reinstated for the test"
    );

    // Retry: the DB row no longer matches (already tombstoned by the first
    // call) -> the same 404 LM-1003 as any unknown id, but the live table
    // must STILL be pruned.
    let retry = h
        .client
        .delete(format!("{}/admin/keys/{id}", h.base))
        .bearer_auth(master())
        .send()
        .await
        .expect("retry delete");
    assert_eq!(retry.status(), 404);
    let retry_body: Value = retry.json().await.expect("json");
    assert_eq!(retry_body["error"]["code"], "LM-1003");

    assert!(
        h.runtime.keys.authenticate(&plaintext, 0).is_none(),
        "the retry must repair the missed eviction"
    );
    let denied = h
        .client
        .post(format!("{}/v1/embeddings", h.base))
        .bearer_auth(&plaintext)
        .json(&embed_body())
        .send()
        .await
        .expect("send");
    assert_eq!(
        denied.status(),
        401,
        "the zombie must not keep authenticating"
    );
}

#[tokio::test]
async fn admin_delete_and_rotate_unknown_id_is_404_lm1003() {
    let upstream = MockServer::start().await;
    let h = spawn_auth(full_registry(&upstream.uri()), &[]).await;

    let patch = h
        .client
        .patch(format!("{}/admin/keys/nope", h.base))
        .bearer_auth(master())
        .json(&json!({ "disabled": true }))
        .send()
        .await
        .expect("patch");
    assert_eq!(patch.status(), 404);
    let patch_body: Value = patch.json().await.expect("json");
    assert_eq!(patch_body["error"]["code"], "LM-1003");
    assert!(
        patch_body["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("nope")),
        "the 404 names the unknown id: {patch_body}"
    );

    let del = h
        .client
        .delete(format!("{}/admin/keys/nope", h.base))
        .bearer_auth(master())
        .send()
        .await
        .expect("delete");
    assert_eq!(del.status(), 404);
    let del_body: Value = del.json().await.expect("json");
    assert_eq!(del_body["error"]["code"], "LM-1003");

    let rot = h
        .client
        .post(format!("{}/admin/keys/nope/rotate", h.base))
        .bearer_auth(master())
        .send()
        .await
        .expect("rotate");
    assert_eq!(rot.status(), 404);
    let rot_body: Value = rot.json().await.expect("json");
    assert_eq!(rot_body["error"]["code"], "LM-1003");
}

#[tokio::test]
async fn admin_delete_and_rotate_require_the_master_key() {
    let upstream = MockServer::start().await;
    let h = spawn_auth(full_registry(&upstream.uri()), &[]).await;
    let vkey = h.create_key(None, None, None).await;

    for (request, label) in [
        (
            h.client.delete(format!("{}/admin/keys/x", h.base)),
            "delete no auth",
        ),
        (
            h.client.post(format!("{}/admin/keys/x/rotate", h.base)),
            "rotate no auth",
        ),
    ] {
        let resp = request.send().await.expect(label);
        assert_eq!(resp.status(), 401, "{label}");
    }
    // A virtual key is NOT an admin key on these routes either.
    for (request, label) in [
        (
            h.client.delete(format!("{}/admin/keys/x", h.base)),
            "delete vkey",
        ),
        (
            h.client.post(format!("{}/admin/keys/x/rotate", h.base)),
            "rotate vkey",
        ),
    ] {
        let resp = request.bearer_auth(&vkey).send().await.expect(label);
        assert_eq!(resp.status(), 401, "{label}");
    }
}

#[tokio::test]
async fn stored_provider_keys_are_encrypted_at_rest() {
    let upstream = MockServer::start().await;
    let h = spawn_auth(full_registry(&upstream.uri()), &[]).await;

    let put = h
        .client
        .put(format!("{}/admin/provider-keys/openai", h.base))
        .bearer_auth(master())
        .json(&json!({ "key": "sk-live-super-secret" }))
        .send()
        .await
        .expect("put");
    assert_eq!(put.status(), 204);

    let dump = h.store.debug_dump().await.expect("dump");
    assert!(!dump.contains("sk-live-super-secret"), "{dump}");

    // Round-trips with the master key (what boot does).
    let master_key = MasterKey::from_env_value(&master()).expect("master");
    let loaded = h
        .store
        .load_provider_key("openai", &master_key)
        .await
        .expect("load")
        .expect("present");
    assert_eq!(loaded, "sk-live-super-secret");
}

#[tokio::test]
async fn admin_routes_do_not_exist_when_auth_is_disabled() {
    let base = common::spawn().await;
    let resp = reqwest::Client::new()
        .get(format!("{base}/admin/keys"))
        .send()
        .await
        .expect("send");
    assert_eq!(resp.status(), 404);
}

/// An upstream failure after admission (here a non-retryable upstream 400,
/// surfaced as 502 `LM-3003`) leaves a status-only usage row, like an
/// admission refusal: zero tokens, zero cost, the client-facing status. Before
/// the fix the row was never written, so `requests_server_error` and the
/// usage "errors" never counted upstream outages. The reservation is still
/// refunded: nothing is charged.
#[tokio::test]
async fn upstream_failure_is_recorded_as_a_status_only_usage_row() {
    let upstream = MockServer::start().await;
    for p in [
        "/embeddings",
        "/chat/completions",
        "/v2/rerank",
        "/v1/systemone",
    ] {
        Mock::given(method("POST"))
            .and(path(p))
            .respond_with(
                ResponseTemplate::new(400).set_body_json(json!({ "error": { "message": "bad" } })),
            )
            .mount(&upstream)
            .await;
    }
    let h = spawn_auth(full_registry(&upstream.uri()), &[]).await;
    let key = h.create_key(Some(100.0), None, None).await;

    let calls = [
        ("/v1/embeddings", embed_body()),
        (
            "/v1/chat/completions",
            json!({ "model": "openai/gpt", "messages": [{ "role": "user", "content": "hi" }], "max_tokens": 4 }),
        ),
        (
            "/v1/chat/completions",
            json!({ "model": "openai/gpt", "messages": [{ "role": "user", "content": "hi" }], "max_tokens": 4, "stream": true }),
        ),
        (
            "/v1/rerank",
            json!({ "model": "cohere/rerank-fast", "query": "q", "documents": ["a", "b"] }),
        ),
        ("/v1/decisions", typesafe_decisions_body()),
    ];
    for (route, body) in &calls {
        let resp = h
            .client
            .post(format!("{}{route}", h.base))
            .bearer_auth(&key)
            .json(body)
            .send()
            .await
            .expect("send");
        assert_eq!(resp.status(), 502, "{route}");
    }

    h.wait_usage_rows(5).await;
    let dump = h.store.debug_dump().await.expect("dump");
    let rows: Vec<&str> = dump.lines().filter(|l| l.contains("|502|")).collect();
    assert_eq!(rows.len(), 5, "one 502 row per failed call:\n{dump}");
    for capability in ["'embed'", "'chat'", "'rerank'", "'decisions'"] {
        assert!(
            rows.iter().any(|r| r.contains(capability)),
            "{capability} failure recorded:\n{dump}"
        );
    }
    // Nothing consumed: zero tokens and zero cost on every failure row
    // (debug_dump columns: ...|tokens_in|tokens_out|search_units|cached|
    // reasoning|cache_write|estimated|cost|latency|status|...).
    for row in &rows {
        assert!(row.contains("|0|0|NULL|NULL|NULL|NULL|0|0.0|"), "{row}");
    }
    // Every reservation was refunded: the key has spent nothing.
    let entry = h
        .runtime
        .keys
        .authenticate(&key, lumen_server::auth::now_unix())
        .expect("key");
    assert_eq!(entry.spent_micro(), 0, "refunded after the failures");
}
