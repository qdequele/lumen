//! End-to-end HTTP tests for `POST /v1/ocr` (ADR 027) beyond the happy path
//! of `tests/ocr.rs`: upstream refusals of the document as client faults
//! (D15) and their effect on fallback, fallback across virtual-model targets with
//! the cost at the serving model's page price (D10, D12), and admission
//! against a key's budget (D10).
//!
//! Every provider and model is declared through the TOML config contract.
//! The upstreams are wiremock servers speaking Mistral's `POST /v1/ocr`.

mod common;

use std::sync::Arc;
use std::time::Duration;

use lumen_auth::crypto::MasterKey;
use lumen_auth::key::hash_key;
use lumen_auth::state::AuthState;
use lumen_auth::store::{KeyStore, NewKey};
use lumen_auth::usage::{spawn_usage_writer, UsageWriterConfig};
use lumen_providers::{http, Registry};
use lumen_server::auth::AuthRuntime;
use lumen_server::config::Config;
use lumen_server::pricing::CostTable;
use lumen_server::resilience::ResilienceRuntime;
use serde_json::{json, Value};
use sqlx::Row;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const LIMIT: usize = 10 * 1024 * 1024;
const PROVIDER_KEY: &str = "sk-test-xxx-ocr-resilience";

const PNG_DATA_URI: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";
const PDF_DATA_URI: &str =
    "data:application/pdf;base64,JVBERi0xLjcKJcOkw7zDtsOfCjEgMCBvYmoKPDw+PgplbmRvYmoK";

/// Two Mistral providers, each with one OCR model, and a fallback virtual
/// model over both. The first model costs $1 a page, the second $2.
fn config_text(first: &str, second: &str) -> String {
    format!(
        r#"
        [[providers]]
        name = "mistral-a"
        kind = "mistral"
        base_url = "{first}/v1"
        api_key_env = "LUMEN_TEST_OCR_RESILIENCE_KEY_UNUSED"
        [[providers.models]]
        id = "mistral-a/ocr"
        upstream_id = "mistral-ocr-a"
        capabilities = ["ocr"]
        cost_per_page = 1.0

        [[providers]]
        name = "mistral-b"
        kind = "mistral"
        base_url = "{second}/v1"
        api_key_env = "LUMEN_TEST_OCR_RESILIENCE_KEY_UNUSED"
        [[providers.models]]
        id = "mistral-b/ocr"
        upstream_id = "mistral-ocr-b"
        capabilities = ["ocr"]
        cost_per_page = 2.0

        [[virtual_models]]
        id = "acme/ocr"
        capability = "ocr"
        strategy = "fallback"
        targets = [{{ model = "mistral-a/ocr" }}, {{ model = "mistral-b/ocr" }}]
        "#
    )
}

struct Gateway {
    base: String,
    /// With auth on: the store and a key with a budget.
    metered: Option<(KeyStore, String)>,
}

/// Boot the gateway; with `budget`, auth and the usage log are on and the
/// key carries that hard budget (USD).
async fn boot(config: &str, budget: Option<f64>) -> Gateway {
    let cfg = Config::load_text(config, "test").expect("config loads");
    let mut specs = cfg.provider_specs();
    for spec in &mut specs {
        spec.api_key = Some(PROVIDER_KEY.to_owned());
    }
    let registry = Arc::new(
        Registry::build(specs, http::build_client(), Duration::from_secs(300))
            .expect("registry builds"),
    );
    let state = common::base_state(registry)
        .with_pricing(CostTable::from_config(&cfg))
        .with_ocr_remote_document_pages(cfg.server.ocr_remote_document_pages)
        .with_resilience(Arc::new(ResilienceRuntime::from_config(&cfg, None)));
    let Some(budget) = budget else {
        return Gateway {
            base: common::spawn_state(state, LIMIT).await,
            metered: None,
        };
    };
    let store = KeyStore::in_memory().await.expect("open store");
    let master = "a".repeat(64);
    let runtime = Arc::new(AuthRuntime {
        keys: AuthState::load(Vec::new(), Vec::new()),
        store: store.clone(),
        admin_token_hash: hash_key(&master),
        master: Some(MasterKey::from_env_value(&master).expect("master key")),
    });
    let (plaintext, record) = store
        .create_key(NewKey {
            name: "ocr".to_owned(),
            budget_max: Some(budget),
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
    let state = state.with_auth(runtime).with_usage(logger);
    Gateway {
        base: common::spawn_state(state, LIMIT).await,
        metered: Some((store, plaintext.reveal().to_owned())),
    }
}

impl Gateway {
    async fn post(&self, body: &Value) -> reqwest::Response {
        let mut req = reqwest::Client::new()
            .post(format!("{}/v1/ocr", self.base))
            .json(body);
        if let Some((_, key)) = &self.metered {
            req = req.bearer_auth(key);
        }
        req.send().await.expect("send")
    }
}

fn answer(model: &str, pages: usize) -> Value {
    let pages: Vec<Value> = (0..pages)
        .map(|i| json!({ "index": i, "markdown": format!("page {i}"), "images": [], "dimensions": null }))
        .collect();
    json!({
        "model": model,
        "pages": pages,
        "usage_info": { "pages_processed": pages.len(), "doc_size_bytes": null }
    })
}

async fn mount(upstream: &MockServer, status: u16, body: Value) {
    Mock::given(method("POST"))
        .and(path("/v1/ocr"))
        .respond_with(ResponseTemplate::new(status).set_body_json(body))
        .mount(upstream)
        .await;
}

async fn calls(upstream: &MockServer) -> usize {
    upstream.received_requests().await.expect("recording").len()
}

fn image() -> Value {
    json!({ "type": "image_url", "image_url": PNG_DATA_URI })
}

// ---- D15: a refused document is the client's fault ----

#[tokio::test]
async fn an_upstream_422_is_a_400_naming_the_provider_and_status_not_the_message() {
    let (a, b) = (MockServer::start().await, MockServer::start().await);
    mount(
        &a,
        422,
        json!({ "object": "error", "message": "UPSTREAM-DETAIL: the PDF has no pages", "type": "invalid_request_error" }),
    )
    .await;
    let gw = boot(&config_text(&a.uri(), &b.uri()), None).await;

    let resp = gw
        .post(&json!({
            "model": "mistral-a/ocr",
            "document": { "type": "document_url", "document_url": PDF_DATA_URI }
        }))
        .await;
    assert_eq!(resp.status(), 400);
    let err: Value = resp.json().await.expect("json");
    assert_eq!(err["error"]["code"], "LM-1001", "{err}");
    let message = err["error"]["message"].as_str().expect("message");
    assert!(message.contains("mistral-a"), "{message}");
    assert!(message.contains("422"), "{message}");
    assert!(!err.to_string().contains("UPSTREAM-DETAIL"), "{err}");
    assert!(!err.to_string().contains("JVBERi0"), "{err}");
    // Not retried on the same model.
    assert_eq!(calls(&a).await, 1);
}

#[tokio::test]
async fn a_refused_document_does_not_fail_over_to_the_next_target() {
    let (a, b) = (MockServer::start().await, MockServer::start().await);
    mount(&a, 422, json!({ "message": "unprocessable document" })).await;
    mount(&b, 200, answer("mistral-ocr-b", 1)).await;
    let gw = boot(&config_text(&a.uri(), &b.uri()), None).await;

    let resp = gw
        .post(&json!({ "model": "acme/ocr", "document": image() }))
        .await;
    assert_eq!(resp.status(), 400);
    let err: Value = resp.json().await.expect("json");
    assert_eq!(err["error"]["code"], "LM-1001", "{err}");
    assert_eq!(calls(&a).await, 1);
    assert_eq!(
        calls(&b).await,
        0,
        "the second target is never called for a document the first refused"
    );
}

// ---- D12: fallback across targets ----

async fn wait_for_usage(store: &KeyStore, rows: i64) {
    for _ in 0..200 {
        if store.count_usage().await.expect("count") >= rows {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("no usage row after 5 s");
}

#[tokio::test]
async fn an_upstream_500_falls_over_to_the_second_target_billed_at_its_page_price() {
    let (a, b) = (MockServer::start().await, MockServer::start().await);
    mount(&a, 500, json!({ "message": "internal error" })).await;
    mount(&b, 200, answer("mistral-ocr-b", 1)).await;
    let gw = boot(&config_text(&a.uri(), &b.uri()), Some(100.0)).await;

    let resp = gw
        .post(&json!({ "model": "acme/ocr", "document": image() }))
        .await;
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers()
            .get("x-lumen-model-used")
            .and_then(|v| v.to_str().ok()),
        Some("mistral-b/ocr")
    );
    let body: Value = resp.json().await.expect("json");
    assert_eq!(body["usage"]["pages"], 1, "{body}");
    // One attempt per target (D11), the second one served.
    assert_eq!(calls(&a).await, 1);
    assert_eq!(calls(&b).await, 1);
    let sent: Value =
        serde_json::from_slice(&b.received_requests().await.expect("recording")[0].body)
            .expect("json");
    assert_eq!(sent["model"], "mistral-ocr-b");

    let (store, _) = gw.metered.as_ref().expect("metered");
    wait_for_usage(store, 1).await;
    let row = sqlx::query("SELECT model, capability, cost FROM usage_log WHERE status = 200")
        .fetch_one(store.pool())
        .await
        .expect("one served usage row");
    let model: String = row.get("model");
    let capability: String = row.get("capability");
    let cost: f64 = row.get("cost");
    assert_eq!(capability, "ocr");
    assert_eq!(model, "acme/ocr");
    // The second model's page price ($2), not the first's ($1).
    assert!((cost - 2.0).abs() < 1e-9, "cost {cost}");
}

// ---- D10: admission ----

#[tokio::test]
async fn a_budget_too_small_for_the_expected_pages_is_refused_before_any_upstream_call() {
    let (a, b) = (MockServer::start().await, MockServer::start().await);
    mount(&a, 200, answer("mistral-ocr-a", 3)).await;
    let gw = boot(&config_text(&a.uri(), &b.uri()), Some(2.5)).await;

    // Three expected pages at $1 a page: $3 cannot be reserved from $2.50.
    let resp = gw
        .post(&json!({
            "model": "mistral-a/ocr",
            "document": { "type": "document_url", "document_url": PDF_DATA_URI },
            "pages": [0, 1, 2]
        }))
        .await;
    assert_eq!(resp.status(), 402);
    let err: Value = resp.json().await.expect("json");
    assert_eq!(err["error"]["code"], "LM-4001", "{err}");
    assert_eq!(calls(&a).await, 0, "refused before any upstream call");

    // Two expected pages fit.
    let resp = gw
        .post(&json!({
            "model": "mistral-a/ocr",
            "document": { "type": "document_url", "document_url": PDF_DATA_URI },
            "pages": [0, 1]
        }))
        .await;
    assert_eq!(resp.status(), 200);
    assert_eq!(calls(&a).await, 1);
}

/// A remote document's length is unknown: a request that names no `pages`
/// reserves `server.ocr_remote_document_pages`, one that does reserves those,
/// and both settle at the pages really processed.
#[tokio::test]
async fn a_remote_document_of_unknown_length_reserves_the_configured_pages() {
    let (a, b) = (MockServer::start().await, MockServer::start().await);
    mount(&a, 200, answer("mistral-ocr-a", 1)).await;
    let document =
        json!({ "type": "document_url", "document_url": "https://example.com/contract.pdf" });
    let whole = json!({ "model": "mistral-a/ocr", "document": document });
    let first_page = json!({ "model": "mistral-a/ocr", "document": document, "pages": [0] });

    // The default does not fit $10 at $1 a page.
    let text = config_text(&a.uri(), &b.uri());
    let gw = boot(&text, Some(10.0)).await;
    let resp = gw.post(&whole).await;
    assert_eq!(resp.status(), 402);
    assert_eq!(calls(&a).await, 0);
    assert_eq!(gw.post(&first_page).await.status(), 200);

    let low = format!("[server]\nocr_remote_document_pages = 8\n{text}");
    let gw = boot(&low, Some(10.0)).await;
    // One page settled each time: $8 fits in what is left after two calls.
    for _ in 0..3 {
        assert_eq!(gw.post(&whole).await.status(), 200);
    }
    assert_eq!(gw.post(&whole).await.status(), 402, "$7 left");
}

/// A target that reads one page per call (Textract) reserves one page,
/// whatever `pages` asks for: three requested pages at $1 a page fit a
/// $1.50 budget, since only one can be processed and billed.
#[tokio::test]
async fn a_one_page_target_reserves_one_page_whatever_pages_asks() {
    // Only this test of the binary reads AWS credentials.
    std::env::set_var("AWS_ACCESS_KEY_ID", "AKIDRESILIENCETEST");
    std::env::remove_var("AWS_SESSION_TOKEN");
    std::env::set_var("AWS_REGION", "eu-west-3");
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "DocumentMetadata": { "Pages": 1 },
            "Blocks": [{ "BlockType": "LINE", "Page": 1, "Text": "one" }]
        })))
        .mount(&upstream)
        .await;
    let config = format!(
        r#"
        [[providers]]
        name = "aws"
        kind = "textract"
        base_url = "{}"
        [[providers.models]]
        id = "aws/textract"
        upstream_id = "detect-document-text"
        capabilities = ["ocr"]
        cost_per_page = 1.0
        "#,
        upstream.uri()
    );
    let gw = boot(&config, Some(1.5)).await;
    let resp = gw
        .post(&json!({
            "model": "aws/textract",
            "document": { "type": "document_url", "document_url": PDF_DATA_URI },
            "pages": [0, 1, 2]
        }))
        .await;
    assert_eq!(
        resp.status(),
        200,
        "{}",
        resp.text().await.unwrap_or_default()
    );
    assert_eq!(calls(&upstream).await, 1);
}

#[tokio::test]
async fn a_failed_call_releases_its_reservation() {
    let (a, b) = (MockServer::start().await, MockServer::start().await);
    mount(&a, 500, json!({ "message": "internal error" })).await;
    // $1.50 covers one reservation of one page at $1, never two.
    let gw = boot(&config_text(&a.uri(), &b.uri()), Some(1.5)).await;
    let body = json!({ "model": "mistral-a/ocr", "document": image() });

    for attempt in 0..3 {
        let resp = gw.post(&body).await;
        assert_eq!(
            resp.status(),
            502,
            "request {attempt} is admitted: a failed call holds no reservation"
        );
        let err: Value = resp.json().await.expect("json");
        assert_eq!(err["error"]["code"], "LM-3003", "{err}");
    }
    assert_eq!(calls(&a).await, 3);
}

/// A chat-backed OCR model on kind `openai`, priced on output tokens only
/// ($100 per million), with the token cap `cap`.
fn chat_config(upstream: &str, cap: u32) -> String {
    format!(
        r#"
        [[providers]]
        name = "vllm"
        kind = "openai"
        base_url = "{upstream}/v1"
        api_key_env = "LUMEN_TEST_OCR_RESILIENCE_KEY_UNUSED"
        [[providers.models]]
        id = "vllm/ocr"
        upstream_id = "olmocr"
        capabilities = ["ocr"]
        ocr_max_tokens = {cap}
        cost_per_1m_input = 0.0
        cost_per_1m_output = 100.0
        "#
    )
}

/// D10: admission of a chat-backed model reserves its own token cap per
/// page when it is above the default 2000 tokens, so a key cannot start a
/// call whose worst case its budget does not cover.
#[tokio::test]
async fn a_chat_backed_model_reserves_its_own_token_cap() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "c", "object": "chat.completion", "created": 1, "model": "olmocr",
            "choices": [{ "index": 0, "message": { "role": "assistant", "content": "# Page" }, "finish_reason": "stop" }],
            "usage": { "prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15 }
        })))
        .mount(&upstream)
        .await;
    let body = json!({ "model": "vllm/ocr", "document": image() });

    // 50 000 tokens at $100 per million: $5 cannot be reserved from $1.
    let gw = boot(&chat_config(&upstream.uri(), 50_000), Some(1.0)).await;
    let resp = gw.post(&body).await;
    assert_eq!(resp.status(), 402);
    let err: Value = resp.json().await.expect("json");
    assert_eq!(err["error"]["code"], "LM-4001", "{err}");
    assert_eq!(
        calls(&upstream).await,
        0,
        "refused before any upstream call"
    );

    // A cap under the default reserves the default 2000 tokens: $0.20.
    let gw = boot(&chat_config(&upstream.uri(), 1_000), Some(1.0)).await;
    let resp = gw.post(&body).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(calls(&upstream).await, 1);
}
