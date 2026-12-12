//! Wire conformance for Google Document AI OCR (ADR 027, D8): the
//! `:process` call (OAuth token from the service account, the base64 and
//! media type passed through, the field mask, 1-based page selection), the
//! page text cut out of `document.text` by proto3 text segments (code point
//! offsets, string or number indexes, a missing start), the error
//! classification by Google status (D15), and cancellation.

use lumen_core::{OcrInputSupport, OcrProvider, OcrRequest, ProviderError};
use lumen_providers::DocumentAiProvider;
use serde_json::{json, Value};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const TEST_KEY: &str = include_str!("../src/google/vertex/testdata/test_private_key.pem");
const TOKEN_PATH: &str = "/token";
const ACCESS_TOKEN: &str = "sk-test-docai-access-token";
const PROCESSOR: &str = "projects/demo-project/locations/eu/processors/ocr123";
const PROCESS_PATH: &str = "/v1/projects/demo-project/locations/eu/processors/ocr123:process";
const PDF_BASE64: &str = "JVBERi0xLjcKJcfsj6IKMSAwIG9iago8PC9UeXBlL0NhdGFsb2c+PgplbmRvYmoK";

fn credentials(mock: &MockServer) -> String {
    json!({
        "type": "service_account",
        "client_email": "ocr@demo-project.iam.gserviceaccount.com",
        "private_key": TEST_KEY,
        "token_uri": format!("{}{TOKEN_PATH}", mock.uri()),
        "project_id": "demo-project"
    })
    .to_string()
}

async fn mount_token(mock: &MockServer) {
    Mock::given(method("POST"))
        .and(path(TOKEN_PATH))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "access_token": ACCESS_TOKEN,
            "expires_in": 3600,
            "token_type": "Bearer"
        })))
        .mount(mock)
        .await;
}

fn provider(mock: &MockServer) -> DocumentAiProvider {
    DocumentAiProvider::new(
        reqwest::Client::new(),
        "docai",
        Some(&credentials(mock)),
        Some(mock.uri()),
    )
    .expect("builds")
}

fn pdf_request(pages: Option<Value>) -> OcrRequest {
    let mut body = json!({
        "model": "google/docai",
        "document": { "type": "document_url", "document_url": format!("data:application/pdf;base64,{PDF_BASE64}") },
        "include_image_base64": true,
        "image_limit": 3
    });
    if let Some(pages) = pages {
        body["pages"] = pages;
    }
    let mut req = OcrRequest::from_json(body).expect("valid");
    req.validate().expect("valid");
    PROCESSOR.clone_into(&mut req.model);
    req
}

/// `"Café ☕\n"` is 7 code points (9 bytes in UTF-8); page 2 starts at 7.
fn answer() -> Value {
    json!({
        "document": {
            "text": "Caf\u{e9} \u{2615}\n\u{65e5}\u{672c} page two\n",
            "pages": [
                {
                    "pageNumber": 1,
                    "dimension": { "width": 612, "height": 792, "unit": "points" },
                    "layout": { "textAnchor": { "textSegments": [ { "endIndex": "7" } ] } }
                },
                {
                    "pageNumber": 2,
                    "dimension": { "width": 612.5, "height": 792 },
                    "layout": { "textAnchor": { "textSegments": [
                        { "startIndex": 7, "endIndex": "10" },
                        { "startIndex": "10", "endIndex": 9999 }
                    ] } }
                }
            ]
        }
    })
}

async fn mount_process(mock: &MockServer, template: ResponseTemplate) {
    Mock::given(method("POST"))
        .and(path(PROCESS_PATH))
        .respond_with(template)
        .mount(mock)
        .await;
}

#[tokio::test]
async fn processes_inline_bytes_with_a_bearer_token_and_cuts_pages() {
    let mock = MockServer::start().await;
    mount_token(&mock).await;
    Mock::given(method("POST"))
        .and(path(PROCESS_PATH))
        .and(header(
            "authorization",
            format!("Bearer {ACCESS_TOKEN}").as_str(),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(answer()))
        .expect(1)
        .mount(&mock)
        .await;

    let resp = provider(&mock)
        .ocr(pdf_request(None), CancellationToken::new())
        .await
        .expect("ocr succeeds");

    let sent: Value = mock
        .received_requests()
        .await
        .unwrap()
        .iter()
        .find(|r| r.url.path() == PROCESS_PATH)
        .map(|r| serde_json::from_slice(&r.body).expect("json"))
        .expect("process call");
    assert_eq!(
        sent,
        json!({
            "rawDocument": { "content": PDF_BASE64, "mimeType": "application/pdf" },
            "fieldMask": "text,pages.pageNumber,pages.dimension,pages.layout"
        })
    );

    assert_eq!(resp.model, "", "the server fills in the gateway id");
    let pages: Vec<(u32, &str)> = resp
        .pages
        .iter()
        .map(|p| (p.index, p.markdown.as_str()))
        .collect();
    assert_eq!(
        pages,
        vec![
            (0, "Caf\u{e9} \u{2615}\n"),
            (1, "\u{65e5}\u{672c} page two\n")
        ]
    );
    assert_eq!(
        resp.pages[0].dimensions,
        Some(json!({ "width": 612.0, "height": 792.0, "unit": "points" }))
    );
    assert_eq!(
        resp.pages[1].dimensions,
        Some(json!({ "width": 612.5, "height": 792.0, "unit": null }))
    );
    assert!(resp
        .pages
        .iter()
        .all(|p| p.images.is_empty() && !p.truncated));
    assert_eq!(resp.usage_info.pages_processed, 2);
    assert_eq!(resp.usage_info.doc_size_bytes, Some(48));
    assert_eq!(resp.usage, None);
}

#[tokio::test]
async fn pages_become_a_one_based_selector() {
    let mock = MockServer::start().await;
    mount_token(&mock).await;
    mount_process(
        &mock,
        ResponseTemplate::new(200).set_body_json(json!({
            "document": {
                "text": "third",
                "pages": [ { "pageNumber": 3, "layout": { "textAnchor": { "textSegments": [ { "endIndex": "5" } ] } } } ]
            }
        })),
    )
    .await;
    let resp = provider(&mock)
        .ocr(pdf_request(Some(json!([0, 2]))), CancellationToken::new())
        .await
        .expect("ocr succeeds");
    let sent: Value = mock
        .received_requests()
        .await
        .unwrap()
        .iter()
        .find(|r| r.url.path() == PROCESS_PATH)
        .map(|r| serde_json::from_slice(&r.body).expect("json"))
        .expect("process call");
    assert_eq!(
        sent["processOptions"],
        json!({ "individualPageSelector": { "pages": [1, 3] } })
    );
    assert_eq!(resp.pages.len(), 1);
    assert_eq!(resp.pages[0].index, 2);
    assert_eq!(resp.pages[0].markdown, "third");
    assert_eq!(resp.pages[0].dimensions, None);
}

#[tokio::test]
async fn a_document_without_pages_is_one_page_of_its_text() {
    let mock = MockServer::start().await;
    mount_token(&mock).await;
    mount_process(
        &mock,
        ResponseTemplate::new(200).set_body_json(json!({ "document": { "text": "whole text" } })),
    )
    .await;
    let resp = provider(&mock)
        .ocr(pdf_request(None), CancellationToken::new())
        .await
        .expect("ocr succeeds");
    assert_eq!(resp.pages.len(), 1);
    assert_eq!(resp.pages[0].index, 0);
    assert_eq!(resp.pages[0].markdown, "whole text");
    assert_eq!(resp.usage_info.pages_processed, 1);
}

/// A 200 with no `document`, or a document with neither text nor pages, is
/// a malformed answer (`LM-3002`), never one blank page that is counted and
/// billed. A blank page Document AI reports (a page with no text) is still
/// a page.
#[tokio::test]
async fn a_success_with_no_document_is_a_shape_error() {
    for body in [
        json!({}),
        json!({ "document": {} }),
        json!({ "document": null }),
    ] {
        let mock = MockServer::start().await;
        mount_token(&mock).await;
        mount_process(&mock, ResponseTemplate::new(200).set_body_json(&body)).await;
        let err = provider(&mock)
            .ocr(pdf_request(None), CancellationToken::new())
            .await
            .expect_err("no document");
        assert!(
            matches!(err, ProviderError::Translation(_)),
            "{body}: {err:?}"
        );
    }
    let mock = MockServer::start().await;
    mount_token(&mock).await;
    mount_process(
        &mock,
        ResponseTemplate::new(200)
            .set_body_json(json!({ "document": { "pages": [{ "pageNumber": 1 }] } })),
    )
    .await;
    let resp = provider(&mock)
        .ocr(pdf_request(None), CancellationToken::new())
        .await
        .expect("a blank page");
    assert_eq!(resp.pages.len(), 1);
    assert_eq!(resp.pages[0].markdown, "");
}

fn google_error(code: u16, status: &str) -> ResponseTemplate {
    ResponseTemplate::new(code).set_body_json(json!({
        "error": {
            "code": code,
            "status": status,
            "message": "UPSTREAM-DETAIL https://storage.example.com/doc.pdf"
        }
    }))
}

async fn error_for(template: ResponseTemplate) -> ProviderError {
    let mock = MockServer::start().await;
    mount_token(&mock).await;
    mount_process(&mock, template).await;
    let err = provider(&mock)
        .ocr(pdf_request(None), CancellationToken::new())
        .await
        .expect_err("refused");
    let text = format!("{err} {err:?}");
    assert!(!text.contains("UPSTREAM-DETAIL"), "{text}");
    assert!(!text.contains(ACCESS_TOKEN), "{text}");
    assert!(!text.contains(PDF_BASE64), "{text}");
    err
}

#[tokio::test]
async fn invalid_argument_refuses_the_document() {
    let err = error_for(google_error(400, "INVALID_ARGUMENT")).await;
    match &err {
        ProviderError::UnsupportedInput { provider, reason } => {
            assert_eq!(provider, "docai");
            assert!(reason.contains("INVALID_ARGUMENT"), "{reason}");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(
        lumen_core::GatewayError::from_provider("docai", err).code(),
        "LM-1001"
    );
}

/// A 400 `FAILED_PRECONDITION` (a processor not enabled or not ready), or
/// any other 400, is the operator's setup, not the client's document: an
/// upstream error, not retried.
#[tokio::test]
async fn another_400_is_an_upstream_error_not_a_refusal() {
    for template in [
        google_error(400, "FAILED_PRECONDITION"),
        google_error(400, "OUT_OF_RANGE"),
        ResponseTemplate::new(400).set_body_string("Bad Request"),
    ] {
        let err = error_for(template).await;
        assert!(
            matches!(
                &err,
                ProviderError::Upstream {
                    status: 502,
                    retryable: false,
                    ..
                }
            ),
            "{err:?}"
        );
        assert_eq!(
            lumen_core::GatewayError::from_provider("docai", err).code(),
            "LM-3003"
        );
    }
}

/// The last u32 page index has no 1-based number: refused before any call.
#[tokio::test]
async fn a_page_index_with_no_one_based_number_is_refused_before_any_call() {
    let mock = MockServer::start().await;
    mount_token(&mock).await;
    mount_process(&mock, ResponseTemplate::new(200).set_body_json(answer())).await;
    let err = provider(&mock)
        .ocr(
            pdf_request(Some(json!([4_294_967_295_u64]))),
            CancellationToken::new(),
        )
        .await
        .expect_err("refused");
    assert!(
        matches!(&err, ProviderError::UnsupportedInput { .. }),
        "{err:?}"
    );
    assert_eq!(
        lumen_core::GatewayError::from_provider("docai", err).code(),
        "LM-1001"
    );
    assert!(
        mock.received_requests().await.unwrap().is_empty(),
        "no token call, no process call"
    );
}

/// Document AI matches `mimeType` case-sensitively: it is sent lowercased.
#[tokio::test]
async fn the_mime_type_is_sent_lowercased() {
    let mock = MockServer::start().await;
    mount_token(&mock).await;
    mount_process(&mock, ResponseTemplate::new(200).set_body_json(answer())).await;
    let mut req = OcrRequest::from_json(json!({
        "model": "google/docai",
        "document": { "type": "document_url", "document_url": format!("data:Application/PDF;base64,{PDF_BASE64}") }
    }))
    .expect("valid");
    req.validate().expect("valid");
    PROCESSOR.clone_into(&mut req.model);
    provider(&mock)
        .ocr(req, CancellationToken::new())
        .await
        .expect("ocr succeeds");
    let sent: Value = mock
        .received_requests()
        .await
        .unwrap()
        .iter()
        .find(|r| r.url.path() == PROCESS_PATH)
        .map(|r| serde_json::from_slice(&r.body).expect("json"))
        .expect("process call");
    assert_eq!(sent["rawDocument"]["mimeType"], "application/pdf");
}

#[tokio::test]
async fn auth_rate_limit_and_server_errors_keep_their_classes() {
    for (code, status) in [(401, "UNAUTHENTICATED"), (403, "PERMISSION_DENIED")] {
        let err = error_for(google_error(code, status)).await;
        assert!(
            matches!(&err, ProviderError::Upstream { status: s, retryable: false, .. } if *s == code),
            "{status}: {err:?}"
        );
    }
    let err =
        error_for(google_error(429, "RESOURCE_EXHAUSTED").insert_header("retry-after", "7")).await;
    match err {
        ProviderError::RateLimited { retry_after, .. } => {
            assert_eq!(retry_after, Some(Duration::from_secs(7)));
        }
        other => panic!("{other:?}"),
    }
    for (code, status) in [(500, "INTERNAL"), (503, "UNAVAILABLE")] {
        let err = error_for(google_error(code, status)).await;
        assert!(
            matches!(&err, ProviderError::Upstream { status: s, retryable: true, .. } if *s == code),
            "{status}: {err:?}"
        );
    }
}

#[tokio::test]
async fn a_rejected_service_account_fails_before_processing() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(TOKEN_PATH))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({ "error": "invalid_grant" })))
        .mount(&mock)
        .await;
    let err = provider(&mock)
        .ocr(pdf_request(None), CancellationToken::new())
        .await
        .expect_err("no token");
    assert!(
        matches!(
            err,
            ProviderError::Upstream {
                status: 401,
                retryable: false,
                ..
            }
        ),
        "a token failure is the operator's credential, never the client's document: {err:?}"
    );
    let process_calls = mock
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path() == PROCESS_PATH)
        .count();
    assert_eq!(process_calls, 0);
}

#[tokio::test]
async fn missing_credentials_fail_without_a_request() {
    let mock = MockServer::start().await;
    let p = DocumentAiProvider::new(reqwest::Client::new(), "docai", None, Some(mock.uri()))
        .expect("builds");
    let err = p
        .ocr(pdf_request(None), CancellationToken::new())
        .await
        .expect_err("no credentials");
    assert!(
        matches!(
            &err,
            ProviderError::Upstream {
                status: 401,
                retryable: false,
                ..
            }
        ),
        "{err:?}"
    );
    assert_eq!(mock.received_requests().await.unwrap().len(), 0);
}

#[tokio::test]
async fn cancellation_aborts_the_call() {
    let mock = MockServer::start().await;
    mount_token(&mock).await;
    mount_process(
        &mock,
        ResponseTemplate::new(200)
            .set_body_json(answer())
            .set_delay(Duration::from_secs(30)),
    )
    .await;
    let cancel = CancellationToken::new();
    let trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        trigger.cancel();
    });
    let started = Instant::now();
    let err = provider(&mock)
        .ocr(pdf_request(None), cancel)
        .await
        .expect_err("cancelled");
    assert!(matches!(err, ProviderError::Cancelled), "{err:?}");
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[tokio::test]
async fn document_ai_takes_documents_inline_only() {
    let mock = MockServer::start().await;
    let p = provider(&mock);
    assert_eq!(p.ocr_input(), OcrInputSupport::new(true, false));
    assert_eq!(p.ocr_provider_name(), "docai");
    let remote = OcrRequest::from_json(json!({
        "model": "m",
        "document": { "type": "document_url", "document_url": "https://example.com/doc.pdf" }
    }))
    .unwrap();
    let refusal = p
        .check_ocr(&remote, "google/docai")
        .expect_err("remote refused");
    assert_eq!(refusal.code(), "LM-2004");
}
