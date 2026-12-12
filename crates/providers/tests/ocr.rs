//! Wire conformance for native Mistral OCR (ADR 027): the endpoint path and
//! auth header, the body forwarded as the client sent it, the response passed
//! through with its extra fields, error classification and cancellation.

use lumen_core::{OcrInputSupport, OcrProvider, OcrRequest, ProviderError};
use lumen_providers::MistralProvider;
use serde_json::{json, Value};
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const KEY: &str = "sk-mistral-test-xxx";
const PDF: &str = "data:application/pdf;base64,JVBERi0xLjcKJcfsj6IK";

fn provider(mock: &MockServer) -> MistralProvider {
    MistralProvider::new(
        reqwest::Client::new(),
        "mistral",
        Some(format!("{}/v1", mock.uri())),
        Some(KEY.to_owned()),
    )
}

fn request(body: Value) -> OcrRequest {
    let req = OcrRequest::from_json(body).expect("valid request");
    req.validate().expect("valid request");
    req
}

fn answer() -> Value {
    json!({
        "model": "mistral-ocr-2505",
        "pages": [
            {
                "index": 0,
                "markdown": "# Invoice",
                "images": [],
                "dimensions": { "dpi": 200, "height": 2200, "width": 1700 },
                "tables": [],
                "header": null
            },
            {
                "index": 2,
                "markdown": "Total: 42",
                "images": [{ "id": "img-0.jpeg", "top_left_x": 1 }],
                "dimensions": { "dpi": 200, "height": 2200, "width": 1700 }
            }
        ],
        "usage_info": { "pages_processed": 2, "doc_size_bytes": 12345 },
        "document_annotation": null
    })
}

#[tokio::test]
async fn posts_the_request_verbatim_to_ocr_with_the_bearer_key() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/ocr"))
        .and(header("authorization", format!("Bearer {KEY}").as_str()))
        .respond_with(ResponseTemplate::new(200).set_body_json(answer()))
        .expect(1)
        .mount(&mock)
        .await;

    let document = json!({
        "type": "document_url",
        "document_url": PDF,
        "document_name": "invoice.pdf"
    });
    let mut req = request(json!({
        "model": "mistral/ocr",
        "document": document,
        "pages": "0,2-3",
        "include_image_base64": false,
        "image_limit": 4,
        "table_format": "markdown",
        "extract_header": true
    }));
    req.model = "mistral-ocr-latest".to_owned();

    let resp = provider(&mock)
        .ocr(req, CancellationToken::new())
        .await
        .expect("ocr succeeds");

    let sent: Value = serde_json::from_slice(&mock.received_requests().await.unwrap()[0].body)
        .expect("json body");
    assert_eq!(sent["model"], "mistral-ocr-latest");
    assert_eq!(sent["document"], document);
    assert_eq!(sent["pages"], "0,2-3");
    assert_eq!(sent["include_image_base64"], false);
    assert_eq!(sent["image_limit"], 4);
    assert_eq!(sent["table_format"], "markdown");
    assert_eq!(sent["extract_header"], true);
    assert!(sent.get("stream").is_none());
    assert!(sent.get("image_min_size").is_none());

    assert_eq!(resp.model, "mistral-ocr-2505");
    assert_eq!(resp.pages.len(), 2);
    assert_eq!(resp.pages[1].index, 2);
    assert_eq!(resp.pages[1].markdown, "Total: 42");
    assert_eq!(resp.pages[0].extra["tables"], json!([]));
    assert_eq!(resp.pages_counted(), 2);
    assert_eq!(resp.usage_info.doc_size_bytes, Some(12_345));
    assert_eq!(resp.usage, None, "Mistral reports pages, not tokens");
    assert!(resp.extra.contains_key("document_annotation"));
}

#[tokio::test]
async fn a_page_index_list_and_an_image_object_are_forwarded_as_sent() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/ocr"))
        .respond_with(ResponseTemplate::new(200).set_body_json(answer()))
        .mount(&mock)
        .await;
    let document = json!({
        "type": "image_url",
        "image_url": { "url": "https://example.com/scan.png" }
    });
    let req = request(json!({ "model": "m", "document": document, "pages": [3, 1] }));
    provider(&mock)
        .ocr(req, CancellationToken::new())
        .await
        .unwrap();
    let sent: Value =
        serde_json::from_slice(&mock.received_requests().await.unwrap()[0].body).unwrap();
    assert_eq!(sent["document"], document);
    assert_eq!(sent["pages"], json!([3, 1]));
}

#[tokio::test]
async fn mistral_takes_documents_and_remote_urls() {
    let mock = MockServer::start().await;
    let p = provider(&mock);
    assert_eq!(p.ocr_input(), OcrInputSupport::ANY);
    assert_eq!(p.ocr_provider_name(), "mistral");
    let remote = request(json!({
        "model": "m",
        "document": { "document_url": "https://example.com/a.pdf" }
    }));
    assert!(p.check_ocr(&remote, "mistral/ocr").is_ok());
}

#[tokio::test]
async fn upstream_errors_are_classified_and_never_quote_the_key_or_document() {
    for (status, retryable) in [
        (500, true),
        (502, true),
        (503, true),
        (401, false),
        (403, false),
        (404, false),
        (429, true),
    ] {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/ocr"))
            .respond_with(ResponseTemplate::new(status).set_body_json(json!({
                "message": format!("bad request for {KEY}")
            })))
            .mount(&mock)
            .await;
        let req = request(json!({ "model": "m", "document": { "document_url": PDF } }));
        let err = provider(&mock)
            .ocr(req, CancellationToken::new())
            .await
            .unwrap_err();
        let shown = format!("{err} {err:?}");
        assert!(!shown.contains(KEY), "{status}: {shown}");
        assert!(!shown.contains("JVBERi0"), "{status}: {shown}");
        match err {
            ProviderError::Upstream {
                provider,
                status: s,
                retryable: r,
                ..
            } => {
                assert_eq!((provider.as_str(), s, r), ("mistral", status, retryable));
            }
            ProviderError::RateLimited { provider, .. } if status == 429 => {
                assert_eq!(provider, "mistral");
            }
            other => panic!("{status}: unexpected {other:?}"),
        }
    }
}

/// ADR 027, D15: an upstream 400, 413, 415 or 422 refuses the document: a
/// client fault naming the provider and the status, never the upstream's
/// message (which can quote the document).
#[tokio::test]
async fn a_refused_document_is_a_client_fault_naming_the_status_not_the_message() {
    for status in [400, 413, 415, 422] {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/ocr"))
            .respond_with(ResponseTemplate::new(status).set_body_json(json!({
                "object": "error",
                "message": format!("UPSTREAM-SAYS document {PDF} is not a valid PDF"),
                "type": "invalid_request_error"
            })))
            .expect(1)
            .mount(&mock)
            .await;
        let req = request(json!({ "model": "m", "document": { "document_url": PDF } }));
        let err = provider(&mock)
            .ocr(req, CancellationToken::new())
            .await
            .unwrap_err();
        assert!(!err.is_retryable(), "{status}");
        assert!(!err.is_provider_fault(), "{status}");
        let client = lumen_core::GatewayError::from_provider("mistral", err.clone());
        assert_eq!(client.code(), "LM-1001", "{status}");
        let message = client.to_string();
        assert!(message.contains("mistral"), "{status}: {message}");
        assert!(message.contains(&status.to_string()), "{status}: {message}");
        assert!(!message.contains("UPSTREAM-SAYS"), "{status}: {message}");
        assert!(!message.contains("JVBERi0"), "{status}: {message}");
        assert!(
            matches!(err, ProviderError::UnsupportedInput { ref provider, .. } if provider == "mistral"),
            "{status}: {err:?}"
        );
    }
}

/// A message the chat classifier reads as context length ("Input is too
/// long") or content policy does not change D15: on a 400, 413, 415 or 422
/// the document is refused (`LM-1001`), never `LM-2012` or `LM-2013`.
#[tokio::test]
async fn a_too_long_or_filtered_message_is_still_a_document_refusal() {
    for (status, message) in [
        (413, "Input is too long for requested model."),
        (400, "Input is too long"),
        (422, "Prompt violates our content policy"),
    ] {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/ocr"))
            .respond_with(ResponseTemplate::new(status).set_body_json(json!({
                "object": "error",
                "message": message,
                "type": "invalid_request_error"
            })))
            .mount(&mock)
            .await;
        let req = request(json!({ "model": "m", "document": { "document_url": PDF } }));
        let err = provider(&mock)
            .ocr(req, CancellationToken::new())
            .await
            .unwrap_err();
        let client = lumen_core::GatewayError::from_provider("mistral", err);
        assert_eq!(client.code(), "LM-1001", "{status} {message}");
    }
}

#[tokio::test]
async fn a_body_without_the_ocr_shape_is_a_translation_error() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/ocr"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "pages": "nope" })))
        .mount(&mock)
        .await;
    let req = request(json!({ "model": "m", "document": { "document_url": PDF } }));
    let err = provider(&mock)
        .ocr(req, CancellationToken::new())
        .await
        .unwrap_err();
    assert!(matches!(err, ProviderError::Translation(_)), "{err:?}");
}

#[tokio::test]
async fn cancellation_aborts_the_upstream_call() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/ocr"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(answer())
                .set_delay(Duration::from_secs(30)),
        )
        .mount(&mock)
        .await;
    let cancel = CancellationToken::new();
    let trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        trigger.cancel();
    });
    let started = std::time::Instant::now();
    let req = request(json!({ "model": "m", "document": { "document_url": PDF } }));
    let err = provider(&mock).ocr(req, cancel).await.unwrap_err();
    assert!(matches!(err, ProviderError::Cancelled), "{err:?}");
    assert!(started.elapsed() < Duration::from_secs(5));
}
