//! End-to-end HTTP tests for `POST /v1/ocr` (ADR 027), native Mistral part:
//! the request contract (Mistral's `ocr.process` body), the faithful
//! pass-through of extra request and response fields (D5), remote URLs left
//! for Mistral to fetch (D3), the response shape and the gateway's `usage`
//! with pages (D4, D9), page pricing (D10), contract rejections before any
//! upstream call, capability mismatches, upstream error propagation, secret
//! and content hygiene in logs (D13) and client-disconnect cancellation.
//!
//! Every provider and model is declared through the TOML config contract
//! (`capabilities = ["ocr"]`, `cost_per_page`), never through Rust types, so
//! the file depends only on the public contract. The upstream is a wiremock
//! server speaking Mistral's `POST /v1/ocr`.

mod common;

use std::io::Write;
use std::sync::{Arc, Mutex};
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
use serde_json::{json, Value};
use sqlx::Row;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const LIMIT: usize = 10 * 1024 * 1024;

/// The provider key configured for the Mistral upstream: never echoed to a
/// client, never logged.
const PROVIDER_KEY: &str = "sk-mistral-DO-NOT-LEAK-THIS-KEY";

/// The OCR model's client id and the id Mistral expects.
const OCR_MODEL: &str = "mistral/ocr";
const OCR_UPSTREAM: &str = "mistral-ocr-latest";

/// A tiny PNG, as a `data:` URI.
const PNG_DATA_URI: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";

/// A (fake) PDF, as a `data:` URI: `%PDF-1.7` and a few bytes.
const PDF_DATA_URI: &str =
    "data:application/pdf;base64,JVBERi0xLjcKJcOkw7zDtsOfCjEgMCBvYmoKPDw+PgplbmRvYmoK";

/// The config every test uses: a Mistral provider with an OCR model priced
/// by the page, and a chat-only model next to it.
fn config_text(upstream: &str) -> String {
    format!(
        r#"
        [[providers]]
        name = "mistral"
        kind = "mistral"
        base_url = "{upstream}/v1"
        api_key_env = "LUMEN_TEST_MISTRAL_OCR_KEY_UNUSED"

        [[providers.models]]
        id = "{OCR_MODEL}"
        upstream_id = "{OCR_UPSTREAM}"
        capabilities = ["ocr"]
        modalities = ["image"]
        cost_per_page = 0.001

        [[providers.models]]
        id = "mistral/small"
        upstream_id = "mistral-small-latest"
        capabilities = ["chat"]
        "#
    )
}

fn load_config(upstream: &str) -> Config {
    Config::load_text(&config_text(upstream), "test").expect("the OCR config loads")
}

/// The registry built from the config, with the provider key set inline (the
/// config reads keys from the environment; tests must not mutate it).
fn registry_from(cfg: &Config) -> Arc<Registry> {
    let mut specs = cfg.provider_specs();
    for spec in &mut specs {
        spec.api_key = Some(PROVIDER_KEY.to_owned());
    }
    Arc::new(
        Registry::build(specs, http::build_client(), Duration::from_secs(300))
            .expect("registry builds"),
    )
}

/// Boot the gateway (no auth, no usage log) against `upstream`.
async fn spawn(upstream: &str) -> String {
    let cfg = load_config(upstream);
    let state = common::base_state(registry_from(&cfg)).with_pricing(CostTable::from_config(&cfg));
    common::spawn_state(state, LIMIT).await
}

async fn post(base: &str, body: &Value) -> reqwest::Response {
    reqwest::Client::new()
        .post(format!("{base}/v1/ocr"))
        .json(body)
        .send()
        .await
        .expect("send")
}

/// A Mistral page as the upstream returns it.
fn page(index: u64, markdown: &str) -> Value {
    json!({
        "index": index,
        "markdown": markdown,
        "images": [],
        "dimensions": { "dpi": 200, "height": 2200, "width": 1700 }
    })
}

/// A Mistral OCR answer with the given pages.
fn mistral_answer(pages: &[Value]) -> Value {
    let count = pages.len();
    json!({
        "model": OCR_UPSTREAM,
        "pages": pages,
        "usage_info": { "pages_processed": count, "doc_size_bytes": 3_456 },
        "document_annotation": null
    })
}

async fn mount(upstream: &MockServer, status: u16, body: Value) {
    Mock::given(method("POST"))
        .and(path("/v1/ocr"))
        .respond_with(ResponseTemplate::new(status).set_body_json(body))
        .mount(upstream)
        .await;
}

/// The JSON body of the only request the upstream received.
async fn sent_body(upstream: &MockServer) -> Value {
    let requests = upstream.received_requests().await.expect("recording on");
    assert_eq!(requests.len(), 1, "exactly one upstream call");
    assert_eq!(requests[0].url.path(), "/v1/ocr");
    serde_json::from_slice(&requests[0].body).expect("upstream body is JSON")
}

async fn upstream_calls(upstream: &MockServer) -> usize {
    upstream
        .received_requests()
        .await
        .expect("recording on")
        .len()
}

// ---- Happy paths ----

#[tokio::test]
async fn an_image_data_uri_is_ocred_with_estimated_usage_and_one_page() {
    let upstream = MockServer::start().await;
    mount(
        &upstream,
        200,
        mistral_answer(&[page(0, "# Invoice 42\n\nTotal: 12 EUR")]),
    )
    .await;
    let base = spawn(&upstream.uri()).await;

    let document = json!({ "type": "image_url", "image_url": PNG_DATA_URI });
    let resp = post(&base, &json!({ "model": OCR_MODEL, "document": document })).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers()
            .get("x-lumen-model-used")
            .and_then(|v| v.to_str().ok()),
        Some(OCR_MODEL)
    );
    let body: Value = resp.json().await.expect("json");
    assert_eq!(body["pages"][0]["index"], 0);
    assert_eq!(
        body["pages"][0]["markdown"],
        "# Invoice 42\n\nTotal: 12 EUR"
    );
    assert_eq!(body["usage_info"]["pages_processed"], 1);

    // The gateway's usage (ADR 003): Mistral reports no tokens, so they are
    // estimated, never zero, and the page count is the upstream's.
    let usage = &body["usage"];
    assert_eq!(usage["pages"], 1, "{usage}");
    let prompt = usage["prompt_tokens"].as_u64().expect("prompt_tokens");
    let completion = usage["completion_tokens"]
        .as_u64()
        .expect("completion_tokens");
    assert!(prompt > 0, "{usage}");
    assert!(completion > 0, "{usage}");
    assert_eq!(usage["total_tokens"].as_u64(), Some(prompt + completion));
    assert_eq!(usage["estimated"], true, "{usage}");

    // The alias was resolved and the document forwarded as sent.
    let sent = sent_body(&upstream).await;
    assert_eq!(sent["model"], OCR_UPSTREAM);
    assert_eq!(sent["document"], document);
    let requests = upstream.received_requests().await.expect("recording on");
    assert_eq!(
        requests[0]
            .headers
            .get("authorization")
            .and_then(|v| v.to_str().ok()),
        Some(format!("Bearer {PROVIDER_KEY}").as_str()),
        "the provider key authenticates the upstream call"
    );
}

#[tokio::test]
async fn a_pdf_data_uri_forwards_the_page_selection_and_counts_two_pages() {
    let upstream = MockServer::start().await;
    mount(
        &upstream,
        200,
        mistral_answer(&[page(0, "First page"), page(2, "Third page")]),
    )
    .await;
    let base = spawn(&upstream.uri()).await;

    let resp = post(
        &base,
        &json!({
            "model": OCR_MODEL,
            "document": { "type": "document_url", "document_url": PDF_DATA_URI },
            "pages": [0, 2]
        }),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.expect("json");
    assert_eq!(body["usage"]["pages"], 2, "{body}");

    let sent = sent_body(&upstream).await;
    assert_eq!(sent["pages"], json!([0, 2]), "pages forwarded as sent");
    assert_eq!(
        sent["document"],
        json!({ "type": "document_url", "document_url": PDF_DATA_URI })
    );
}

#[tokio::test]
async fn a_range_string_for_pages_is_accepted_and_forwarded() {
    let upstream = MockServer::start().await;
    mount(
        &upstream,
        200,
        mistral_answer(&[page(0, "a"), page(2, "c"), page(3, "d"), page(4, "e")]),
    )
    .await;
    let base = spawn(&upstream.uri()).await;

    let resp = post(
        &base,
        &json!({
            "model": OCR_MODEL,
            "document": { "type": "document_url", "document_url": PDF_DATA_URI },
            "pages": "0,2-4"
        }),
    )
    .await;
    assert_eq!(resp.status(), 200);
    assert_eq!(sent_body(&upstream).await["pages"], "0,2-4");
}

#[tokio::test]
async fn mistral_request_and_response_fields_pass_through_unchanged() {
    let upstream = MockServer::start().await;
    let rich_page = json!({
        "index": 0,
        "markdown": "| a | b |\n|---|---|\n| 1 | 2 |",
        "images": [],
        "dimensions": { "dpi": 200, "height": 2200, "width": 1700 },
        "tables": [{ "id": "tbl-0", "content": "<table><tr><td>1</td></tr></table>" }],
        "hyperlinks": ["https://example.com/terms"],
        "header": "ACME Corp - Annual report",
        "footer": "Page 1 of 1"
    });
    let annotation = json!({ "language": "en", "title": "Annual report" });
    mount(
        &upstream,
        200,
        json!({
            "model": OCR_UPSTREAM,
            "pages": [rich_page.clone()],
            "usage_info": { "pages_processed": 1, "doc_size_bytes": 3_456 },
            "document_annotation": annotation.clone()
        }),
    )
    .await;
    let base = spawn(&upstream.uri()).await;

    let resp = post(
        &base,
        &json!({
            "model": OCR_MODEL,
            "document": { "type": "document_url", "document_url": PDF_DATA_URI },
            "table_format": "html",
            "include_image_base64": true,
            "extract_header": true
        }),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.expect("json");

    // Response direction: every Mistral field reaches the client.
    for field in ["tables", "hyperlinks", "header", "footer"] {
        assert_eq!(
            body["pages"][0][field], rich_page[field],
            "page field {field}"
        );
    }
    assert_eq!(body["document_annotation"], annotation);

    // Request direction: every extra field reaches Mistral.
    let sent = sent_body(&upstream).await;
    assert_eq!(sent["table_format"], "html");
    assert_eq!(sent["include_image_base64"], true);
    assert_eq!(sent["extract_header"], true);
}

#[tokio::test]
async fn a_remote_document_url_is_forwarded_to_mistral_and_never_fetched() {
    let upstream = MockServer::start().await;
    mount(&upstream, 200, mistral_answer(&[page(0, "Remote page")])).await;
    // A host the gateway could fetch from: it must receive nothing.
    let document_host = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"%PDF-1.7".to_vec()))
        .mount(&document_host)
        .await;
    let base = spawn(&upstream.uri()).await;

    for url in [
        "https://docs.example.com/papers/scan.pdf".to_owned(),
        format!("{}/papers/scan.pdf", document_host.uri()),
    ] {
        let resp = post(
            &base,
            &json!({
                "model": OCR_MODEL,
                "document": { "type": "document_url", "document_url": url }
            }),
        )
        .await;
        assert_eq!(resp.status(), 200, "{url}");
    }

    let requests = upstream.received_requests().await.expect("recording on");
    assert_eq!(requests.len(), 2);
    let first: Value = serde_json::from_slice(&requests[0].body).expect("json");
    assert_eq!(
        first["document"]["document_url"], "https://docs.example.com/papers/scan.pdf",
        "the URL is Mistral's to fetch"
    );
    assert_eq!(
        upstream_calls(&document_host).await,
        0,
        "the gateway never fetches the document itself"
    );
}

#[tokio::test]
async fn an_image_url_object_is_accepted() {
    let upstream = MockServer::start().await;
    mount(&upstream, 200, mistral_answer(&[page(0, "Object form")])).await;
    let base = spawn(&upstream.uri()).await;

    let resp = post(
        &base,
        &json!({
            "model": OCR_MODEL,
            "document": { "type": "image_url", "image_url": { "url": PNG_DATA_URI } }
        }),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.expect("json");
    assert_eq!(body["pages"][0]["markdown"], "Object form");
    let sent = sent_body(&upstream).await;
    assert!(
        sent["document"].to_string().contains(PNG_DATA_URI),
        "the image reaches Mistral: {}",
        sent["document"]
    );
}

// ---- Contract rejections ----

/// Every body here is refused with 400 `LM-1001`, before any upstream call.
#[tokio::test]
async fn contract_violations_are_lm_1001_before_any_upstream_call() {
    let upstream = MockServer::start().await;
    mount(&upstream, 200, mistral_answer(&[page(0, "never")])).await;
    let base = spawn(&upstream.uri()).await;
    let image = json!({ "type": "image_url", "image_url": PNG_DATA_URI });
    let pdf = json!({ "type": "document_url", "document_url": PDF_DATA_URI });

    let cases = [
        ("missing model", json!({ "document": image })),
        ("blank model", json!({ "model": "  ", "document": image })),
        ("missing document", json!({ "model": OCR_MODEL })),
        (
            "file document",
            json!({ "model": OCR_MODEL, "document": { "type": "file", "file_id": "file-abc123" } }),
        ),
        (
            "unknown document type",
            json!({ "model": OCR_MODEL, "document": { "type": "audio_url", "audio_url": PNG_DATA_URI } }),
        ),
        (
            "ftp document_url",
            json!({ "model": OCR_MODEL, "document": { "type": "document_url", "document_url": "ftp://example.com/a.pdf" } }),
        ),
        (
            "file:// document_url",
            json!({ "model": OCR_MODEL, "document": { "type": "document_url", "document_url": "file:///etc/passwd" } }),
        ),
        (
            "negative page index",
            json!({ "model": OCR_MODEL, "document": pdf, "pages": [0, -1] }),
        ),
        (
            "pages string that is not a range list",
            json!({ "model": OCR_MODEL, "document": pdf, "pages": "first-three" }),
        ),
        (
            "a document under image_url",
            json!({ "model": OCR_MODEL, "document": { "type": "image_url", "image_url": PDF_DATA_URI } }),
        ),
        (
            "a PDF called an image",
            json!({ "model": OCR_MODEL, "document": {
                "type": "image_url",
                "image_url": PDF_DATA_URI.replace("application/pdf", "image/png")
            } }),
        ),
        (
            "stream",
            json!({ "model": OCR_MODEL, "document": image, "stream": true }),
        ),
    ];
    for (case, body) in cases {
        let resp = post(&base, &body).await;
        assert_eq!(resp.status(), 400, "{case}");
        let err: Value = resp.json().await.expect("json error envelope");
        assert_eq!(err["error"]["code"], "LM-1001", "{case}: {err}");
    }
    assert_eq!(
        upstream_calls(&upstream).await,
        0,
        "no upstream call at all"
    );
}

#[tokio::test]
async fn unknown_and_wrong_capability_models_are_routing_errors() {
    let upstream = MockServer::start().await;
    let base = spawn(&upstream.uri()).await;
    let document = json!({ "type": "image_url", "image_url": PNG_DATA_URI });

    let resp = post(&base, &json!({ "model": "nope", "document": document })).await;
    assert_eq!(resp.status(), 404);
    let err: Value = resp.json().await.expect("json");
    assert_eq!(err["error"]["code"], "LM-2001");

    let resp = post(
        &base,
        &json!({ "model": "mistral/small", "document": document }),
    )
    .await;
    assert_eq!(resp.status(), 400);
    let err: Value = resp.json().await.expect("json");
    assert_eq!(err["error"]["code"], "LM-2002");
    assert!(
        err["error"]["message"]
            .as_str()
            .expect("message")
            .contains("ocr"),
        "{err}"
    );
    assert_eq!(upstream_calls(&upstream).await, 0);
}

#[tokio::test]
async fn the_models_list_exposes_the_ocr_capability() {
    let upstream = MockServer::start().await;
    let base = spawn(&upstream.uri()).await;

    let body: Value = reqwest::Client::new()
        .get(format!("{base}/v1/models"))
        .send()
        .await
        .expect("send")
        .json()
        .await
        .expect("json");
    let ocr = body["data"]
        .as_array()
        .expect("data array")
        .iter()
        .find(|m| m["id"] == OCR_MODEL)
        .expect("the OCR model is listed");
    assert_eq!(ocr["capabilities"], json!(["ocr"]));
}

// ---- Upstream errors ----

#[tokio::test]
async fn an_upstream_500_is_an_upstream_error_naming_the_provider_and_not_retried() {
    let upstream = MockServer::start().await;
    mount(
        &upstream,
        500,
        json!({ "object": "error", "message": "internal error", "type": "internal_error" }),
    )
    .await;
    let base = spawn(&upstream.uri()).await;

    let resp = post(
        &base,
        &json!({
            "model": OCR_MODEL,
            "document": { "type": "image_url", "image_url": PNG_DATA_URI }
        }),
    )
    .await;
    assert_eq!(resp.status(), 502);
    let err: Value = resp.json().await.expect("json");
    assert_eq!(err["error"]["code"], "LM-3003", "{err}");
    assert!(
        err.to_string().contains("mistral"),
        "the provider is named: {err}"
    );
    // D11: an OCR attempt is never repeated on the same model.
    assert_eq!(upstream_calls(&upstream).await, 1);
}

#[tokio::test]
async fn an_upstream_401_never_leaks_the_provider_key_or_the_document() {
    let upstream = MockServer::start().await;
    mount(
        &upstream,
        401,
        json!({
            "message": format!("Unauthorized: key {PROVIDER_KEY} is invalid"),
            "request_id": "req-1"
        }),
    )
    .await;
    let base = spawn(&upstream.uri()).await;

    let resp = post(
        &base,
        &json!({
            "model": OCR_MODEL,
            "document": { "type": "image_url", "image_url": PNG_DATA_URI }
        }),
    )
    .await;
    // Never a misleading 401: the provider refused the gateway, not the client.
    assert_eq!(resp.status(), 502);
    let text = resp.text().await.expect("body");
    assert!(text.contains("mistral"), "{text}");
    assert!(!text.contains(PROVIDER_KEY), "{text}");
    assert!(!text.contains("iVBORw0KGgo"), "{text}");
}

// ---- Cost ----

struct Metered {
    base: String,
    store: KeyStore,
    key: String,
}

/// The gateway with auth and the usage log on, priced from the config.
async fn spawn_metered(upstream: &str) -> Metered {
    let cfg = load_config(upstream);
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
            budget_max: Some(1_000.0),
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
    let state = common::base_state(registry_from(&cfg))
        .with_pricing(CostTable::from_config(&cfg))
        .with_auth(runtime)
        .with_usage(logger);
    Metered {
        base: common::spawn_state(state, LIMIT).await,
        store,
        key: plaintext.reveal().to_owned(),
    }
}

#[tokio::test]
async fn two_pages_cost_two_page_prices_in_the_usage_log() {
    let upstream = MockServer::start().await;
    mount(
        &upstream,
        200,
        mistral_answer(&[page(0, "One"), page(1, "Two")]),
    )
    .await;
    let h = spawn_metered(&upstream.uri()).await;

    let resp = reqwest::Client::new()
        .post(format!("{}/v1/ocr", h.base))
        .bearer_auth(&h.key)
        .json(&json!({
            "model": OCR_MODEL,
            "document": { "type": "document_url", "document_url": PDF_DATA_URI }
        }))
        .send()
        .await
        .expect("send");
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.expect("json");
    assert_eq!(body["usage"]["pages"], 2);

    for _ in 0..200 {
        if h.store.count_usage().await.expect("count") >= 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let row = sqlx::query("SELECT model, capability, cost FROM usage_log")
        .fetch_one(h.store.pool())
        .await
        .expect("one usage row");
    let model: String = row.get("model");
    let capability: String = row.get("capability");
    let cost: f64 = row.get("cost");
    assert_eq!(model, OCR_MODEL);
    assert_eq!(capability, "ocr");
    // No token prices are set: the cost is the page cost alone, 2 x $0.001.
    assert!((cost - 0.002).abs() < 1e-9, "cost {cost}");
}

// ---- Logs ----

#[derive(Clone)]
struct BufMakeWriter(Arc<Mutex<Vec<u8>>>);

struct BufGuard(Arc<Mutex<Vec<u8>>>);

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for BufMakeWriter {
    type Writer = BufGuard;
    fn make_writer(&'a self) -> Self::Writer {
        BufGuard(self.0.clone())
    }
}

impl Write for BufGuard {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .expect("log buffer poisoned")
            .extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Capture the gateway's DEBUG+ events on this thread (the HTTP libraries'
/// own wire logs are left out). The test runs on a single-threaded runtime,
/// so the server task spawned on it logs through this subscriber.
fn capture_logs() -> (Arc<Mutex<Vec<u8>>>, tracing::subscriber::DefaultGuard) {
    let buffer = Arc::new(Mutex::new(Vec::new()));
    let subscriber = tracing_subscriber::fmt()
        .with_writer(BufMakeWriter(buffer.clone()))
        .with_ansi(false)
        .with_env_filter(tracing_subscriber::EnvFilter::new(
            "debug,hyper=off,hyper_util=off,h2=off,reqwest=off,wiremock=off,tower=off",
        ))
        .finish();
    let guard = tracing::subscriber::set_default(subscriber);
    (buffer, guard)
}

#[tokio::test(flavor = "current_thread")]
async fn neither_the_key_nor_the_document_nor_its_text_is_logged() {
    const PAGE_TEXT: &str = "CONFIDENTIAL-PAGE-TEXT-7f3a";
    const SIGNED_URL: &str = "https://docs.example.com/private/scan.pdf?sig=SIGNED-URL-SECRET-91c2";
    let (buffer, _guard) = capture_logs();

    let upstream = MockServer::start().await;
    mount(&upstream, 200, mistral_answer(&[page(0, PAGE_TEXT)])).await;
    let base = spawn(&upstream.uri()).await;

    for document in [
        json!({ "type": "image_url", "image_url": PNG_DATA_URI }),
        json!({ "type": "document_url", "document_url": SIGNED_URL }),
    ] {
        let resp = post(&base, &json!({ "model": OCR_MODEL, "document": document })).await;
        assert_eq!(resp.status(), 200);
        let _ = resp.text().await.expect("body");
    }

    let logs = String::from_utf8(buffer.lock().expect("log buffer").clone()).expect("utf-8");
    assert!(!logs.contains(PROVIDER_KEY), "provider key logged:\n{logs}");
    assert!(
        !logs.contains("iVBORw0KGgo"),
        "document bytes logged:\n{logs}"
    );
    assert!(
        !logs.contains("SIGNED-URL-SECRET"),
        "document URL logged:\n{logs}"
    );
    assert!(!logs.contains(PAGE_TEXT), "page text logged:\n{logs}");
}

// ---- Cancellation ----

/// A raw TCP "upstream" that reads the request and never answers, and
/// signals when the gateway closes the connection (FIN seen as a 0-byte
/// read).
async fn spawn_silent_upstream() -> (String, tokio::sync::oneshot::Receiver<()>) {
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let mut buf = [0u8; 4096];
        loop {
            match socket.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
        let _ = tx.send(());
    });
    (format!("http://{addr}"), rx)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_disconnect_aborts_the_upstream_ocr_call() {
    let (upstream_url, rx) = spawn_silent_upstream().await;
    let base = spawn(&upstream_url).await;

    let result = reqwest::Client::new()
        .post(format!("{base}/v1/ocr"))
        .timeout(Duration::from_millis(300))
        .json(&json!({
            "model": OCR_MODEL,
            "document": { "type": "image_url", "image_url": PNG_DATA_URI }
        }))
        .send()
        .await;
    assert!(
        result.is_err(),
        "the client gave up while the upstream was silent"
    );

    let closed = tokio::time::timeout(Duration::from_secs(3), rx).await;
    assert!(
        matches!(closed, Ok(Ok(()))),
        "the upstream OCR call was not aborted after the client disconnected"
    );
}
