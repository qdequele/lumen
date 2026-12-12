//! End-to-end `POST /v1/ocr` through the `document_ai` kind (ADR 027, D8):
//! a processor's `:process` against a wiremock host (and its OAuth token
//! endpoint), the gateway's response shape and estimated usage, a refused
//! document as a client fault (D15), a remote URL refused before any
//! upstream call (D3), and the model in `GET /v1/models`. Declared through
//! the TOML config contract only; the service-account JSON is set on the
//! spec, as an `api_key_env` value would be.

mod common;

use std::sync::Arc;
use std::time::Duration;

use lumen_providers::{http, Registry};
use lumen_server::config::Config;
use lumen_server::pricing::CostTable;
use serde_json::{json, Value};
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const LIMIT: usize = 10 * 1024 * 1024;
const MODEL: &str = "docai/ocr";
const PROCESSOR: &str = "projects/demo/locations/eu/processors/ocr42";
const PROCESS_PATH: &str = "/v1/projects/demo/locations/eu/processors/ocr42:process";
const ACCESS_TOKEN: &str = "sk-test-docai-token-DO-NOT-LEAK";
const TEST_KEY: &str =
    include_str!("../../providers/src/google/vertex/testdata/test_private_key.pem");
const PNG_BASE64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";

async fn spawn(upstream: &MockServer) -> String {
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "access_token": ACCESS_TOKEN,
            "expires_in": 3600,
            "token_type": "Bearer"
        })))
        .mount(upstream)
        .await;
    let text = format!(
        r#"
        [[providers]]
        name = "docai"
        kind = "document_ai"
        base_url = "{base}"
        api_key_env = "LUMEN_TEST_DOCAI_CREDENTIALS_UNUSED"

        [[providers.models]]
        id = "{MODEL}"
        upstream_id = "{PROCESSOR}"
        capabilities = ["ocr"]
        modalities = ["image"]
        cost_per_page = 0.0015
        "#,
        base = upstream.uri()
    );
    let cfg = Config::load_text(&text, "test").expect("config loads");
    let credentials = json!({
        "type": "service_account",
        "client_email": "ocr@demo.iam.gserviceaccount.com",
        "private_key": TEST_KEY,
        "token_uri": format!("{}/token", upstream.uri()),
    })
    .to_string();
    let mut specs = cfg.provider_specs();
    for spec in &mut specs {
        spec.api_key = Some(credentials.clone());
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

fn image() -> Value {
    json!({ "type": "image_url", "image_url": format!("data:image/png;base64,{PNG_BASE64}") })
}

#[tokio::test]
async fn an_inline_image_is_processed_with_estimated_usage() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(PROCESS_PATH))
        .and(header(
            "authorization",
            format!("Bearer {ACCESS_TOKEN}").as_str(),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "document": {
                "text": "Invoice 42\nTotal: 12 EUR\n",
                "pages": [{
                    "pageNumber": 1,
                    "dimension": { "width": 1240, "height": 1754, "unit": "pixels" },
                    "layout": { "textAnchor": { "textSegments": [ { "endIndex": "25" } ] } }
                }]
            }
        })))
        .expect(1)
        .mount(&upstream)
        .await;
    let base = spawn(&upstream).await;

    let resp = post(&base, &json!({ "model": MODEL, "document": image() })).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers()
            .get("x-lumen-model-used")
            .and_then(|v| v.to_str().ok()),
        Some(MODEL)
    );
    let body: Value = resp.json().await.expect("json");
    // Document AI names no model: the answer names the gateway id.
    assert_eq!(body["model"], MODEL);
    assert_eq!(body["pages"][0]["index"], 0);
    assert_eq!(body["pages"][0]["markdown"], "Invoice 42\nTotal: 12 EUR\n");
    assert_eq!(body["pages"][0]["images"], json!([]));
    assert_eq!(
        body["pages"][0]["dimensions"],
        json!({ "width": 1240.0, "height": 1754.0, "unit": "pixels" })
    );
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
    assert!(!body.to_string().contains(ACCESS_TOKEN));

    let sent: Value = upstream
        .received_requests()
        .await
        .expect("recording on")
        .iter()
        .find(|r| r.url.path() == PROCESS_PATH)
        .map(|r| serde_json::from_slice(&r.body).expect("json"))
        .expect("process call");
    assert_eq!(
        sent["rawDocument"],
        json!({ "content": PNG_BASE64, "mimeType": "image/png" })
    );
}

#[tokio::test]
async fn an_invalid_argument_is_a_400_naming_the_status_not_the_message() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(PROCESS_PATH))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "error": {
                "code": 400,
                "status": "INVALID_ARGUMENT",
                "message": "UPSTREAM-DETAIL: Unsupported input file format."
            }
        })))
        .mount(&upstream)
        .await;
    let base = spawn(&upstream).await;

    let resp = post(&base, &json!({ "model": MODEL, "document": image() })).await;
    assert_eq!(resp.status(), 400);
    let err: Value = resp.json().await.expect("json");
    assert_eq!(err["error"]["code"], "LM-1001", "{err}");
    let message = err["error"]["message"].as_str().expect("message");
    assert!(message.contains("docai"), "{message}");
    assert!(message.contains("INVALID_ARGUMENT"), "{message}");
    let text = err.to_string();
    assert!(!text.contains("UPSTREAM-DETAIL"), "{text}");
    assert!(!text.contains(ACCESS_TOKEN), "{text}");
}

#[tokio::test]
async fn a_remote_url_is_refused_before_any_upstream_call() {
    let upstream = MockServer::start().await;
    let base = spawn(&upstream).await;
    let resp = post(
        &base,
        &json!({
            "model": MODEL,
            "document": { "type": "document_url", "document_url": "https://example.com/doc.pdf" }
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
    let base = spawn(&upstream).await;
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
