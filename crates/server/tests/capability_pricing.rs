//! Prices read by one capability only: decision output
//! (`cost_per_1m_decision_output`, free when unset), the image part of an
//! image edit's input (`cost_per_1m_image_input`) and per-size image prices
//! (`cost_per_image_by_size`). Each test reads the cost settled in
//! `usage_log`.

mod common;

use std::sync::Arc;
use std::time::Duration;

use figment::providers::{Format, Toml};
use figment::Figment;
use lumen_auth::crypto::MasterKey;
use lumen_auth::key::hash_key;
use lumen_auth::state::AuthState;
use lumen_auth::store::{KeyStore, NewKey};
use lumen_auth::usage::{spawn_usage_writer, UsageWriterConfig};
use lumen_providers::{http, Registry};
use lumen_server::auth::AuthRuntime;
use lumen_server::config::Config;
use lumen_server::pricing::CostTable;
use lumen_server::AppState;
use lumen_telemetry::{LatencyMetrics, Metrics, TokenMetrics};
use serde_json::{json, Value};
use sqlx::Row;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const LIMIT: usize = 10 * 1024 * 1024;

/// One model per case, at prices that read as token counts ($1 per input
/// token, $5 per output token).
fn config(upstream: &str) -> Config {
    let toml = format!(
        r#"
        [[providers]]
        name = "openai"
        kind = "openai"
        base_url = "{upstream}"
        [[providers.models]]
        id = "openai/luna"
        capabilities = ["chat", "decisions"]
        cost_per_1m_input = 1000000.0
        cost_per_1m_output = 5000000.0
        [[providers.models]]
        id = "openai/luna-priced"
        capabilities = ["decisions"]
        cost_per_1m_input = 1000000.0
        cost_per_1m_decision_output = 2000000.0
        [[providers.models]]
        id = "openai/image"
        capabilities = ["image_generation"]
        cost_per_1m_input = 1000000.0
        cost_per_1m_image_input = 3000000.0
        cost_per_1m_output = 5000000.0
        [[providers.models]]
        id = "openai/flat-image"
        capabilities = ["image_generation"]
        cost_per_1m_input = 1000000.0
        [[providers.models]]
        id = "openai/sized-image"
        capabilities = ["image_generation"]
        cost_per_image = 1.0
        cost_per_image_by_size = {{ "1024x1024" = 1.0, "1024x1536" = 1.5 }}

        [[providers]]
        name = "google"
        kind = "google"
        base_url = "{upstream}"
        [[providers.models]]
        id = "google/image"
        capabilities = ["image_generation"]
        cost_per_image = 1.0
        cost_per_image_by_size = {{ "1K" = 1.0, "4K" = 4.0 }}
        [[providers.models]]
        id = "google/one-price"
        capabilities = ["image_generation"]
        cost_per_image = 1.0
        "#
    );
    Figment::new()
        .merge(Toml::string(&toml))
        .extract()
        .expect("valid config")
}

struct Harness {
    base: String,
    store: KeyStore,
    key: String,
    upstream: MockServer,
}

impl Harness {
    async fn post(&self, route: &str, body: Value) -> (u16, Value) {
        let resp = reqwest::Client::new()
            .post(format!("{}{route}", self.base))
            .bearer_auth(&self.key)
            .json(&body)
            .send()
            .await
            .expect("send");
        (resp.status().as_u16(), resp.json().await.expect("json"))
    }

    /// `(tokens_in, tokens_out, cost)` of the single usage row.
    async fn usage_row(&self) -> (i64, i64, f64) {
        for _ in 0..200 {
            if self.store.count_usage().await.expect("count") >= 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let row = sqlx::query("SELECT tokens_in, tokens_out, cost FROM usage_log")
            .fetch_one(self.store.pool())
            .await
            .expect("one usage row");
        (row.get("tokens_in"), row.get("tokens_out"), row.get("cost"))
    }
}

async fn spawn() -> Harness {
    let upstream = MockServer::start().await;
    let config = config(&upstream.uri());
    let mut specs = config.provider_specs();
    for spec in &mut specs {
        spec.api_key = Some("sk-test-xxx".to_owned());
    }
    let registry = Registry::build(specs, http::build_client(), Duration::from_secs(300))
        .expect("registry builds");

    let master = "a".repeat(64);
    let store = KeyStore::in_memory().await.expect("open store");
    let runtime = Arc::new(AuthRuntime {
        keys: AuthState::load(Vec::new(), Vec::new()),
        store: store.clone(),
        admin_token_hash: hash_key(&master),
        master: Some(MasterKey::from_env_value(&master).expect("master key")),
    });
    let (plaintext, record) = store
        .create_key(NewKey {
            name: "k".to_owned(),
            budget_max: Some(1_000_000_000.0),
            ..NewKey::default()
        })
        .await
        .expect("create key");
    runtime.keys.upsert(hash_key(plaintext.reveal()), &record);
    let (logger, _writer) = spawn_usage_writer(
        store.clone(),
        UsageWriterConfig {
            capacity: 64,
            batch_max: 500,
            flush_interval: Duration::from_millis(25),
        },
    );
    let metrics = Metrics::new();
    let tokens = TokenMetrics::register(&metrics, &[]).expect("token metrics");
    let latency = LatencyMetrics::register(&metrics).expect("latency metrics");
    let state = AppState::new(metrics, Arc::new(registry), tokens, latency)
        .with_pricing(CostTable::from_config(&config))
        .with_auth(runtime)
        .with_usage(logger);
    Harness {
        base: common::spawn_state(state, LIMIT).await,
        store,
        key: plaintext.reveal().to_owned(),
        upstream,
    }
}

async fn mount(h: &Harness, route: &str, body: Value) {
    Mock::given(method("POST"))
        .and(path(route))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(&h.upstream)
        .await;
}

async fn decide(model: &str) -> (i64, i64, f64) {
    let h = spawn().await;
    mount(
        &h,
        "/decisions",
        json!({
            "model": model,
            "answers": [{ "type": "predicate", "name": "urgent", "probability": 0.9 }],
            "usage": { "input_tokens": 1000, "output_tokens": 300, "total_tokens": 1300 }
        }),
    )
    .await;
    let (status, body) = h
        .post(
            "/v1/decisions",
            json!({
                "model": model,
                "input": "the site is down",
                "questions": [{ "type": "predicate", "name": "urgent", "instructions": "Is it urgent?" }]
            }),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    h.usage_row().await
}

#[tokio::test]
async fn decision_output_is_free_on_a_model_with_a_chat_output_price() {
    // The output count is still recorded; only its price is zero.
    assert_eq!(decide("openai/luna").await, (1000, 300, 1000.0));
}

#[tokio::test]
async fn decision_output_is_charged_at_its_own_price_when_set() {
    assert_eq!(decide("openai/luna-priced").await, (1000, 300, 1600.0));
}

async fn edit(model: &str) -> (Value, (i64, i64, f64)) {
    let details = json!({ "text_tokens": 10, "image_tokens": 1000 });
    edit_with_details(model, details).await
}

async fn edit_with_details(model: &str, details: Value) -> (Value, (i64, i64, f64)) {
    let h = spawn().await;
    mount(
        &h,
        "/images/edits",
        json!({
            "created": 1,
            "data": [{ "b64_json": "iVBORw0KGgo=" }],
            "usage": {
                "input_tokens": 1010, "output_tokens": 100, "total_tokens": 1110,
                "input_tokens_details": details
            }
        }),
    )
    .await;
    let (status, body) = h
        .post(
            "/v1/images/edits",
            json!({
                "model": model,
                "prompt": "make it blue",
                "images": [{ "image_url": "data:image/png;base64,iVBORw0KGgo=" }]
            }),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    (body, h.usage_row().await)
}

#[tokio::test]
async fn image_input_tokens_are_charged_at_the_image_input_price() {
    let (body, row) = edit("openai/image").await;
    // 10 text at $1, 1000 image at $3, 100 out at $5.
    assert_eq!(row, (1010, 100, 10.0 + 3000.0 + 500.0));
    assert_eq!(body["usage"]["input_tokens_details"]["image_tokens"], 1000);
    assert_eq!(body["usage"]["input_tokens_details"]["text_tokens"], 10);
}

#[tokio::test]
async fn image_input_costs_the_input_price_when_no_image_price_is_set() {
    let (_, row) = edit("openai/flat-image").await;
    assert_eq!(row, (1010, 100, 1010.0));
}

#[tokio::test]
async fn input_details_without_an_image_count_leave_the_answer_and_the_estimate() {
    // The gateway's own count of one input image.
    const IMAGE_ESTIMATE: f64 = 765.0;
    for details in [
        json!({ "text_tokens": null, "image_tokens": null }),
        json!({ "text_tokens": "x", "image_tokens": -1 }),
        json!({ "cached_tokens": 0 }),
        json!({ "text_tokens": 0, "image_tokens": 0 }),
        json!({ "text_tokens": 0 }),
        json!([1, 2]),
        json!("none"),
        Value::Null,
    ] {
        let (body, (tokens_in, _, cost)) = edit_with_details("openai/image", details.clone()).await;
        assert_eq!(body["data"][0]["b64_json"], "iVBORw0KGgo=");
        assert_eq!(tokens_in, 1010);
        assert!(
            body["usage"].get("input_tokens_details").is_none(),
            "{body}"
        );
        // The estimated image part at $3, the rest at $1, 100 out at $5.
        assert_eq!(cost, 1010.0 + 2.0 * IMAGE_ESTIMATE + 500.0, "{details}");
    }
}

#[tokio::test]
async fn one_reported_part_of_the_input_gives_the_other() {
    for details in [
        json!({ "text_tokens": 10, "image_tokens": null }),
        json!({ "image_tokens": 1000 }),
    ] {
        let (body, (_, _, cost)) = edit_with_details("openai/image", details).await;
        assert_eq!(
            body["usage"]["input_tokens_details"],
            json!({ "text_tokens": 10, "image_tokens": 1000 })
        );
        assert_eq!(cost, 10.0 + 3000.0 + 500.0);
    }
}

async fn generate(model: &str, size: Option<&str>) -> Result<f64, Value> {
    let fields = size.map_or(json!({}), |s| json!({ "image_size": s }));
    generate_with(model, fields).await.map(|(cost, _)| cost)
}

/// The settled cost of a request for two images with these extra fields, and
/// the body the upstream got.
async fn generate_with(model: &str, fields: Value) -> Result<(f64, Value), Value> {
    let h = spawn().await;
    mount(
        &h,
        "/images/generations",
        json!({ "created": 1, "data": [
            { "b64_json": "iVBORw0KGgo=" }, { "b64_json": "iVBORw0KGgo=" }
        ] }),
    )
    .await;
    mount(
        &h,
        "/v1beta/interactions",
        json!({
            "steps": [{
                "type": "model_output",
                "content": [{ "type": "image", "mime_type": "image/png", "data": "iVBORw0KGgo=" }]
            }]
        }),
    )
    .await;
    let mut body = json!({ "model": model, "prompt": "a fox", "n": 2 });
    for (name, value) in fields.as_object().expect("an object") {
        body[name] = value.clone();
    }
    let (status, body) = h.post("/v1/images/generations", body).await;
    if status != 200 {
        assert_eq!(status, 400, "{body}");
        assert!(h
            .upstream
            .received_requests()
            .await
            .expect("recorded")
            .is_empty());
        return Err(body);
    }
    let sent = h.upstream.received_requests().await.expect("recorded");
    let sent = sent[0].body_json().expect("a JSON body");
    Ok((h.usage_row().await.2, sent))
}

#[tokio::test]
async fn a_size_field_the_provider_does_not_send_is_neither_priced_nor_refused() {
    for ignored in [
        json!({ "size": "4K" }),
        json!({ "size": "1024x1024" }),
        json!({ "size": "auto" }),
        json!({ "resolution": "4K", "width": 4096, "height": 4096 }),
        json!({ "image_size": 4096 }),
    ] {
        let (cost, sent) = generate_with("google/image", ignored)
            .await
            .expect("served");
        assert_eq!(cost, 2.0, "{sent}");
        assert_eq!(sent["response_format"], json!({ "type": "image" }));
    }
    // The size sent is the one charged.
    let both = json!({ "size": "1024x1024", "image_size": "4K" });
    let (cost, sent) = generate_with("google/image", both).await.expect("served");
    assert_eq!(cost, 8.0);
    assert_eq!(sent["response_format"]["image_size"], "4K");
}

#[tokio::test]
async fn an_openai_format_size_is_the_one_sent_and_auto_names_none() {
    for (size, expected) in [("1024x1536", 3.0), ("auto", 2.0)] {
        let (cost, sent) = generate_with("openai/sized-image", json!({ "size": size }))
            .await
            .expect("served");
        assert_eq!((cost, &sent["size"]), (expected, &json!(size)));
    }
    let other = generate_with("openai/sized-image", json!({ "size": "4096x4096" })).await;
    assert_eq!(other.unwrap_err()["error"]["code"], "LM-1001");
}

#[tokio::test]
async fn an_image_is_charged_at_the_price_of_the_requested_size() {
    assert_eq!(generate("google/image", None).await, Ok(2.0));
    assert_eq!(generate("google/image", Some("1K")).await, Ok(2.0));
    assert_eq!(generate("google/image", Some("4k")).await, Ok(8.0));
    // Without size prices, every size costs the one price.
    assert_eq!(generate("google/one-price", Some("4K")).await, Ok(2.0));
}

#[tokio::test]
async fn a_size_without_a_price_is_refused_before_any_upstream_call() {
    let err = generate("google/image", Some("8K")).await.unwrap_err();
    assert_eq!(err["error"]["code"], "LM-1001");
    let message = err["error"]["message"].as_str().expect("message");
    assert!(message.contains("google/image"), "{message}");
    assert!(message.contains("4k"), "{message}");
}
