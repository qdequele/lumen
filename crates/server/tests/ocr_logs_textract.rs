//! Log hygiene of the `textract` kind (ADR 027, D13): an upstream error
//! quoting the document's location or its text leaves neither it, the
//! secret key nor the session token in the logs. One test per binary: see
//! `common::logs`. Like `ocr_textract`, this binary sets dummy AWS
//! credentials in its own process before any registry is built.

mod common;

use std::sync::Arc;
use std::time::Duration;

use lumen_providers::{http, Registry};
use lumen_server::config::Config;
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const LIMIT: usize = 10 * 1024 * 1024;
const MODEL: &str = "aws/textract";
const SECRET: &str = "sk-test-textract-logs-DO-NOT-LEAK";
const TOKEN: &str = "sk-test-textract-logs-session-DO-NOT-LEAK";
const PNG_BASE64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";
const DOC_URL: &str =
    "https://bucket.example.com/private/scan.png?X-Amz-Signature=SIGNED-URL-SECRET";
const PAGE_TEXT: &str = "SENTINEL-PAGE-TEXT 91";

async fn spawn(upstream: &str) -> String {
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
    common::spawn_state(common::base_state(registry), LIMIT).await
}

#[tokio::test(flavor = "current_thread")]
async fn textract_errors_never_log_the_document_its_text_or_the_credentials() {
    std::env::set_var("AWS_ACCESS_KEY_ID", "AKIDTEXTRACTLOGSTEST");
    std::env::set_var("AWS_SECRET_ACCESS_KEY", SECRET);
    std::env::set_var("AWS_SESSION_TOKEN", TOKEN);
    std::env::set_var("AWS_REGION", "eu-west-3");
    let (buffer, _guard) = common::logs::capture();

    for (status, class) in [
        (400, "InvalidParameterException"),
        (500, "InternalServerError"),
    ] {
        let upstream = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/"))
            .respond_with(ResponseTemplate::new(status).set_body_json(json!({
                "__type": format!("com.amazonaws.textract#{class}"),
                "message": format!("Bad document from {DOC_URL}: '{PAGE_TEXT}'")
            })))
            .mount(&upstream)
            .await;
        let base = spawn(&upstream.uri()).await;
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
        logs.contains("InvalidParameterException"),
        "code not logged:\n{logs}"
    );
    assert!(
        !logs.contains("Bad document from"),
        "the upstream message is logged:\n{logs}"
    );
    assert!(!logs.contains("SIGNED-URL-SECRET"), "URL logged:\n{logs}");
    assert!(!logs.contains("bucket.example.com"), "host logged:\n{logs}");
    assert!(!logs.contains("SENTINEL"), "page text logged:\n{logs}");
    assert!(!logs.contains(SECRET), "secret key logged:\n{logs}");
    assert!(!logs.contains(TOKEN), "session token logged:\n{logs}");
}
