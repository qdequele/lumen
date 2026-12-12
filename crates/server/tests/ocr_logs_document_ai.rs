//! Log hygiene of the `document_ai` kind (ADR 027, D13): an upstream error
//! quoting the document's location or its text leaves neither it, the
//! access token nor the service account's key in the logs. One test per
//! binary: see `common::logs`.

mod common;

use std::sync::Arc;
use std::time::Duration;

use lumen_providers::{http, Registry};
use lumen_server::config::Config;
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const LIMIT: usize = 10 * 1024 * 1024;
const MODEL: &str = "docai/ocr";
const PROCESSOR: &str = "projects/demo/locations/eu/processors/ocr42";
const PROCESS_PATH: &str = "/v1/projects/demo/locations/eu/processors/ocr42:process";
const ACCESS_TOKEN: &str = "sk-test-docai-logs-token-DO-NOT-LEAK";
const TEST_KEY: &str =
    include_str!("../../providers/src/google/vertex/testdata/test_private_key.pem");
const PNG_BASE64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";
const DOC_URL: &str = "gs://private-bucket/SIGNED-URL-SECRET/scan.png";
const PAGE_TEXT: &str = "SENTINEL-PAGE-TEXT 13";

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
    common::spawn_state(common::base_state(registry), LIMIT).await
}

#[tokio::test(flavor = "current_thread")]
async fn document_ai_errors_never_log_the_document_its_text_or_the_credentials() {
    let (buffer, _guard) = common::logs::capture();
    for (status, google_status) in [(400, "INVALID_ARGUMENT"), (500, "INTERNAL")] {
        let upstream = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(PROCESS_PATH))
            .respond_with(ResponseTemplate::new(status).set_body_json(json!({
                "error": {
                    "code": status,
                    "status": google_status,
                    "message": format!("Unreadable page at https://storage.example.com/{DOC_URL}: '{PAGE_TEXT}'")
                }
            })))
            .mount(&upstream)
            .await;
        let base = spawn(&upstream).await;
        let answer = reqwest::Client::new()
            .post(format!("{base}/v1/ocr"))
            .json(&json!({
                "model": MODEL,
                "document": { "type": "image_url", "image_url": format!("data:image/png;base64,{PNG_BASE64}") }
            }))
            .send()
            .await
            .expect("send")
            .text()
            .await
            .expect("body");
        assert!(!answer.contains("SENTINEL"), "{answer}");
        assert!(!answer.contains("SIGNED-URL-SECRET"), "{answer}");
    }

    let logs = common::logs::text(&buffer);
    // The provider, status and vendor code are logged; the vendor's
    // message, which can quote the document, is not.
    assert!(
        logs.contains("INVALID_ARGUMENT"),
        "code not logged:\n{logs}"
    );
    assert!(
        !logs.contains("Unreadable page"),
        "the upstream message is logged:\n{logs}"
    );
    assert!(!logs.contains("SIGNED-URL-SECRET"), "URL logged:\n{logs}");
    assert!(
        !logs.contains("storage.example.com"),
        "host logged:\n{logs}"
    );
    assert!(!logs.contains("SENTINEL"), "page text logged:\n{logs}");
    assert!(!logs.contains(ACCESS_TOKEN), "access token logged:\n{logs}");
    assert!(
        !logs.contains("PRIVATE KEY"),
        "service account key logged:\n{logs}"
    );
}
