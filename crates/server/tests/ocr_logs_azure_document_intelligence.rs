//! Log hygiene of the `azure_document_intelligence` kind (ADR 027, D13): an
//! upstream error quoting the document's URL, or a failed analysis quoting
//! the page text, leaves neither it nor the key in the logs. One test per
//! binary: see `common::logs`.

mod common;

use std::sync::Arc;
use std::time::Duration;

use lumen_providers::{http, Registry};
use lumen_server::config::Config;
use serde_json::{json, Value};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const LIMIT: usize = 10 * 1024 * 1024;
const PROVIDER_KEY: &str = "sk-test-azure-di-logs-DO-NOT-LEAK";
const MODEL: &str = "azure-di/read";
const ANALYZE: &str = "/documentintelligence/documentModels/prebuilt-read:analyze";
const RESULT: &str = "/documentintelligence/documentModels/prebuilt-read/analyzeResults/op-1";
const SIGNED_URL: &str = "https://docs.example.com/private/scan.pdf?sig=SIGNED-URL-SECRET-a1";
const PAGE_TEXT: &str = "SENTINEL-PAGE-TEXT 77";

async fn spawn(upstream: &str) -> String {
    let text = format!(
        r#"
        [[providers]]
        name = "azure-di"
        kind = "azure_document_intelligence"
        base_url = "{upstream}"
        api_key_env = "LUMEN_TEST_AZURE_DI_KEY_UNUSED"

        [[providers.models]]
        id = "{MODEL}"
        upstream_id = "prebuilt-read"
        capabilities = ["ocr"]
        "#
    );
    let cfg = Config::load_text(&text, "test").expect("config loads");
    let mut specs = cfg.provider_specs();
    for spec in &mut specs {
        spec.api_key = Some(PROVIDER_KEY.to_owned());
    }
    let registry = Arc::new(
        Registry::build(specs, http::build_client(), Duration::from_secs(300))
            .expect("registry builds"),
    );
    common::spawn_state(common::base_state(registry), LIMIT).await
}

async fn post(base: &str, body: &Value) -> String {
    reqwest::Client::new()
        .post(format!("{base}/v1/ocr"))
        .json(body)
        .send()
        .await
        .expect("send")
        .text()
        .await
        .expect("body")
}

#[tokio::test(flavor = "current_thread")]
async fn azure_errors_never_log_the_document_its_text_or_the_key() {
    let (buffer, _guard) = common::logs::capture();
    let body = json!({
        "model": MODEL,
        "document": { "type": "document_url", "document_url": SIGNED_URL }
    });

    // A submit 400 quoting the URL.
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(ANALYZE))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "error": { "code": "InvalidRequest", "message": format!("Could not download {SIGNED_URL}") }
        })))
        .mount(&upstream)
        .await;
    let answer = post(&spawn(&upstream.uri()).await, &body).await;
    assert!(!answer.contains("SIGNED-URL-SECRET"), "{answer}");

    // A failed analysis quoting the page text and the URL.
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(ANALYZE))
        .respond_with(
            ResponseTemplate::new(202)
                .insert_header("Operation-Location", format!("{}{RESULT}", upstream.uri()))
                .insert_header("Retry-After", "1"),
        )
        .mount(&upstream)
        .await;
    Mock::given(method("GET"))
        .and(path(RESULT))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "status": "failed",
            "error": {
                "code": "InternalServerError",
                "message": format!("Failed on '{PAGE_TEXT}' from {SIGNED_URL}")
            }
        })))
        .mount(&upstream)
        .await;
    let answer = post(&spawn(&upstream.uri()).await, &body).await;
    assert!(!answer.contains("SENTINEL"), "{answer}");

    let logs = common::logs::text(&buffer);
    assert!(
        logs.contains("Could not download"),
        "the upstream message is still logged:\n{logs}"
    );
    assert!(!logs.contains("SIGNED-URL-SECRET"), "URL logged:\n{logs}");
    assert!(!logs.contains("docs.example.com"), "host logged:\n{logs}");
    assert!(!logs.contains("SENTINEL"), "page text logged:\n{logs}");
    assert!(!logs.contains(PROVIDER_KEY), "key logged:\n{logs}");
}
