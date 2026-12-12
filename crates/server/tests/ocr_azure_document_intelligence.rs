//! End-to-end `POST /v1/ocr` through the `azure_document_intelligence` kind
//! (ADR 027, D8): the submit and poll against a wiremock resource, the
//! gateway's response shape and estimated usage, a remote URL left for Azure
//! to fetch (D3), a failed analysis that names the content as a client fault
//! (D15), and the model in `GET /v1/models`. Declared through the TOML
//! config contract only.

mod common;

use std::sync::Arc;
use std::time::Duration;

use lumen_providers::{http, Registry};
use lumen_server::config::Config;
use lumen_server::pricing::CostTable;
use serde_json::{json, Value};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const LIMIT: usize = 10 * 1024 * 1024;
const PROVIDER_KEY: &str = "sk-test-azure-di-DO-NOT-LEAK";
const MODEL: &str = "azure-di/read";
const PDF_DATA_URI: &str =
    "data:application/pdf;base64,JVBERi0xLjcKJcOkw7zDtsOfCjEgMCBvYmoKPDw+PgplbmRvYmoK";
const ANALYZE: &str = "/documentintelligence/documentModels/prebuilt-read:analyze";
const RESULT: &str = "/documentintelligence/documentModels/prebuilt-read/analyzeResults/op-9";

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
        modalities = ["image"]
        cost_per_page = 0.0015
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
    let state = common::base_state(registry).with_pricing(CostTable::from_config(&cfg));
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

async fn mount(upstream: &MockServer, result: Value) {
    Mock::given(method("POST"))
        .and(path(ANALYZE))
        .respond_with(
            ResponseTemplate::new(202)
                .insert_header("Operation-Location", format!("{}{RESULT}", upstream.uri()))
                .insert_header("Retry-After", "1"),
        )
        .mount(upstream)
        .await;
    Mock::given(method("GET"))
        .and(path(RESULT))
        .respond_with(ResponseTemplate::new(200).set_body_json(result))
        .mount(upstream)
        .await;
}

fn two_pages() -> Value {
    json!({
        "status": "succeeded",
        "analyzeResult": {
            "content": "Invoice 42\nTotal: 12 EUR",
            "pages": [
                { "pageNumber": 1, "width": 8.5, "height": 11, "unit": "inch", "spans": [{ "offset": 0, "length": 10 }] },
                { "pageNumber": 2, "width": 8.5, "height": 11, "unit": "inch", "spans": [{ "offset": 11, "length": 13 }] }
            ]
        }
    })
}

#[tokio::test]
async fn an_inline_pdf_is_analyzed_with_estimated_usage_and_two_pages() {
    let upstream = MockServer::start().await;
    mount(&upstream, two_pages()).await;
    let base = spawn(&upstream.uri()).await;

    let resp = post(
        &base,
        &json!({
            "model": MODEL,
            "document": { "type": "document_url", "document_url": PDF_DATA_URI }
        }),
    )
    .await;
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers()
            .get("x-lumen-model-used")
            .and_then(|v| v.to_str().ok()),
        Some(MODEL)
    );
    let body: Value = resp.json().await.expect("json");
    // Azure names no model: the answer names the gateway id.
    assert_eq!(body["model"], MODEL);
    assert_eq!(body["pages"][0]["index"], 0);
    assert_eq!(body["pages"][0]["markdown"], "Invoice 42");
    assert_eq!(body["pages"][1]["index"], 1);
    assert_eq!(body["pages"][1]["markdown"], "Total: 12 EUR");
    assert_eq!(body["pages"][1]["images"], json!([]));
    assert_eq!(body["pages"][1]["dimensions"]["unit"], "inch");
    assert!(body["pages"][0].get("truncated").is_none());
    assert_eq!(body["usage_info"]["pages_processed"], 2);
    let usage = &body["usage"];
    assert_eq!(usage["pages"], 2, "{usage}");
    assert!(
        usage["prompt_tokens"].as_u64().is_some_and(|n| n > 0),
        "{usage}"
    );
    assert!(
        usage["completion_tokens"].as_u64().is_some_and(|n| n > 0),
        "{usage}"
    );
    assert_eq!(usage["estimated"], true, "{usage}");

    let requests = upstream.received_requests().await.expect("recording on");
    let submit: Value = serde_json::from_slice(&requests[0].body).expect("json");
    assert_eq!(
        submit["base64Source"],
        PDF_DATA_URI.split_once(',').expect("data uri").1
    );
    assert_eq!(
        requests[0]
            .headers
            .get("ocp-apim-subscription-key")
            .and_then(|v| v.to_str().ok()),
        Some(PROVIDER_KEY)
    );
}

#[tokio::test]
async fn a_remote_document_url_is_forwarded_for_azure_to_fetch() {
    let upstream = MockServer::start().await;
    mount(&upstream, two_pages()).await;
    let base = spawn(&upstream.uri()).await;
    let url = "https://docs.example.com/papers/scan.pdf";

    let resp = post(
        &base,
        &json!({ "model": MODEL, "document": { "type": "document_url", "document_url": url } }),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.expect("json");
    assert_eq!(body["usage_info"]["doc_size_bytes"], Value::Null);
    let requests = upstream.received_requests().await.expect("recording on");
    let submit: Value = serde_json::from_slice(&requests[0].body).expect("json");
    assert_eq!(submit, json!({ "urlSource": url }));
}

#[tokio::test]
async fn a_failed_analysis_naming_the_content_is_a_400_without_the_message() {
    let upstream = MockServer::start().await;
    mount(
        &upstream,
        json!({
            "status": "failed",
            "error": {
                "code": "InvalidRequest",
                "message": "UPSTREAM-DETAIL: the file is corrupted",
                "innererror": { "code": "InvalidContent", "message": "UPSTREAM-DETAIL" }
            }
        }),
    )
    .await;
    let base = spawn(&upstream.uri()).await;

    let resp = post(
        &base,
        &json!({
            "model": MODEL,
            "document": { "type": "document_url", "document_url": PDF_DATA_URI }
        }),
    )
    .await;
    assert_eq!(resp.status(), 400);
    let err: Value = resp.json().await.expect("json");
    assert_eq!(err["error"]["code"], "LM-1001", "{err}");
    let message = err["error"]["message"].as_str().expect("message");
    assert!(message.contains("azure-di"), "{message}");
    assert!(message.contains("InvalidContent"), "{message}");
    let text = err.to_string();
    assert!(!text.contains("UPSTREAM-DETAIL"), "{text}");
    assert!(!text.contains(PROVIDER_KEY), "{text}");
    assert!(!text.contains("JVBERi0"), "{text}");
}

#[tokio::test]
async fn the_models_list_exposes_the_ocr_model() {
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
    let model = body["data"]
        .as_array()
        .expect("data")
        .iter()
        .find(|m| m["id"] == MODEL)
        .expect("listed");
    assert_eq!(model["capabilities"], json!(["ocr"]));
}
