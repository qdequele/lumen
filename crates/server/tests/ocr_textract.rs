//! End-to-end `POST /v1/ocr` through the `textract` kind (ADR 027, D8): a
//! signed `DetectDocumentText` against a wiremock endpoint, the gateway's
//! response shape and estimated usage, a refused document as a client fault
//! (D15), a remote URL refused before any upstream call (D3), and the model
//! in `GET /v1/models`. Declared through the TOML config contract only.
//!
//! The kind reads AWS credentials and the region from the environment, as
//! Bedrock does. This test binary is its own process: it sets the same
//! dummy values once, before any registry is built.

mod common;

use std::sync::{Arc, Once};
use std::time::Duration;

use lumen_providers::{http, Registry};
use lumen_server::config::Config;
use lumen_server::pricing::CostTable;
use serde_json::{json, Value};
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const LIMIT: usize = 10 * 1024 * 1024;
const MODEL: &str = "aws/textract";
const SECRET: &str = "sk-test-textract-DO-NOT-LEAK";
const PNG_BASE64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";

static AWS_ENV: Once = Once::new();

async fn spawn(upstream: &str) -> String {
    AWS_ENV.call_once(|| {
        std::env::set_var("AWS_ACCESS_KEY_ID", "AKIDTEXTRACTSERVERTEST");
        std::env::set_var("AWS_SECRET_ACCESS_KEY", SECRET);
        std::env::remove_var("AWS_SESSION_TOKEN");
        std::env::set_var("AWS_REGION", "eu-west-3");
    });
    let text = format!(
        r#"
        [[providers]]
        name = "aws"
        kind = "textract"
        base_url = "{upstream}"

        [[providers.models]]
        id = "{MODEL}"
        upstream_id = "detect-document-text"
        capabilities = ["ocr"]
        modalities = ["image"]
        cost_per_page = 0.0015
        "#
    );
    let cfg = Config::load_text(&text, "test").expect("config loads");
    let registry = Arc::new(
        Registry::build(
            cfg.provider_specs(),
            http::build_client(),
            Duration::from_secs(300),
        )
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

fn image() -> Value {
    json!({ "type": "image_url", "image_url": format!("data:image/png;base64,{PNG_BASE64}") })
}

#[tokio::test]
async fn an_inline_image_is_read_with_estimated_usage() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .and(header("x-amz-target", "Textract.DetectDocumentText"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "DocumentMetadata": { "Pages": 1 },
            "Blocks": [
                { "BlockType": "PAGE", "Page": 1 },
                { "BlockType": "LINE", "Page": 1, "Text": "Invoice 42" },
                { "BlockType": "LINE", "Page": 1, "Text": "Total: 12 EUR" }
            ]
        })))
        .expect(1)
        .mount(&upstream)
        .await;
    let base = spawn(&upstream.uri()).await;

    let resp = post(&base, &json!({ "model": MODEL, "document": image() })).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers()
            .get("x-lumen-model-used")
            .and_then(|v| v.to_str().ok()),
        Some(MODEL)
    );
    let body: Value = resp.json().await.expect("json");
    // Textract names no model: the answer names the gateway id.
    assert_eq!(body["model"], MODEL);
    assert_eq!(body["pages"][0]["index"], 0);
    assert_eq!(body["pages"][0]["markdown"], "Invoice 42\nTotal: 12 EUR");
    assert_eq!(body["pages"][0]["images"], json!([]));
    assert_eq!(body["pages"][0]["dimensions"], Value::Null);
    assert_eq!(body["usage_info"]["pages_processed"], 1);
    let usage = &body["usage"];
    assert_eq!(usage["pages"], 1, "{usage}");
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
    let sent: Value = serde_json::from_slice(&requests[0].body).expect("json");
    assert_eq!(sent, json!({ "Document": { "Bytes": PNG_BASE64 } }));
    let auth = requests[0]
        .headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .expect("signed");
    assert!(auth.contains("/eu-west-3/textract/aws4_request"), "{auth}");
}

#[tokio::test]
async fn an_unsupported_document_is_a_400_naming_the_class_not_the_message() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "__type": "UnsupportedDocumentException",
            "Message": "UPSTREAM-DETAIL: Request has unsupported document format"
        })))
        .mount(&upstream)
        .await;
    let base = spawn(&upstream.uri()).await;

    let resp = post(
        &base,
        &json!({
            "model": MODEL,
            "document": { "type": "document_url", "document_url": "data:application/pdf;base64,JVBERi0xLjcK" }
        }),
    )
    .await;
    assert_eq!(resp.status(), 400);
    let err: Value = resp.json().await.expect("json");
    assert_eq!(err["error"]["code"], "LM-1001", "{err}");
    let message = err["error"]["message"].as_str().expect("message");
    assert!(message.contains("aws"), "{message}");
    assert!(
        message.contains("UnsupportedDocumentException"),
        "{message}"
    );
    let text = err.to_string();
    assert!(!text.contains("UPSTREAM-DETAIL"), "{text}");
    assert!(!text.contains(SECRET), "{text}");
    assert_eq!(upstream.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn a_remote_url_is_refused_before_any_upstream_call() {
    let upstream = MockServer::start().await;
    let base = spawn(&upstream.uri()).await;
    let resp = post(
        &base,
        &json!({
            "model": MODEL,
            "document": { "type": "image_url", "image_url": "https://example.com/scan.png" }
        }),
    )
    .await;
    assert_eq!(resp.status(), 400);
    let err: Value = resp.json().await.expect("json");
    assert_eq!(err["error"]["code"], "LM-2004", "{err}");
    assert_eq!(upstream.received_requests().await.unwrap().len(), 0);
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
