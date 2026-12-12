//! Wire conformance for AWS Textract OCR (ADR 027, D8): the signed
//! `DetectDocumentText` call (target, content type, SigV4 for the service
//! `textract` and the region, the base64 passed through), the page text from
//! `LINE` blocks, the error classification by AWS error class (D15 for the
//! document classes, auth and throttling 400s kept in their classes), and
//! cancellation.

use lumen_core::{OcrInputSupport, OcrProvider, OcrRequest, ProviderError};
use lumen_providers::bedrock::Credentials;
use lumen_providers::TextractProvider;
use serde_json::{json, Value};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const ACCESS_KEY: &str = "AKIDTEXTRACTTEST";
const SECRET: &str = "sk-test-textract-secret-xxx";
const TOKEN: &str = "sk-test-textract-session-token";
const BASE64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";

fn provider(mock: &MockServer, session_token: bool) -> TextractProvider {
    TextractProvider::new(
        reqwest::Client::new(),
        "textract",
        "eu-west-3",
        Some(mock.uri()),
        Some(Credentials::new(
            ACCESS_KEY,
            SECRET,
            session_token.then(|| TOKEN.to_owned()),
        )),
    )
}

fn image_request() -> OcrRequest {
    let mut req = OcrRequest::from_json(json!({
        "model": "aws/textract",
        "document": { "type": "image_url", "image_url": format!("data:image/png;base64,{BASE64}") },
        "pages": [0],
        "include_image_base64": true,
        "image_limit": 2,
        "table_format": "html"
    }))
    .expect("valid");
    req.validate().expect("valid");
    "detect-document-text".clone_into(&mut req.model);
    req
}

fn answer() -> Value {
    json!({
        "DocumentMetadata": { "Pages": 1 },
        "DetectDocumentTextModelVersion": "1.0",
        "Blocks": [
            { "BlockType": "PAGE", "Id": "p1", "Page": 1 },
            { "BlockType": "LINE", "Id": "l1", "Page": 1, "Text": "Caf\u{e9} cr\u{e8}me \u{1F600}" },
            { "BlockType": "WORD", "Id": "w1", "Page": 1, "Text": "Caf\u{e9}" },
            { "BlockType": "LINE", "Id": "l2", "Text": "\u{65e5}\u{672c}\u{8a9e}" },
            { "BlockType": "LINE", "Id": "l3", "Page": 1, "Text": "Total: 12 EUR" }
        ]
    })
}

async fn mount(mock: &MockServer, answer: ResponseTemplate) {
    Mock::given(method("POST"))
        .and(path("/"))
        .respond_with(answer)
        .mount(mock)
        .await;
}

#[tokio::test]
async fn signs_detect_document_text_and_joins_the_lines_of_each_page() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .and(header("content-type", "application/x-amz-json-1.1"))
        .and(header("x-amz-target", "Textract.DetectDocumentText"))
        .and(header("x-amz-security-token", TOKEN))
        .respond_with(ResponseTemplate::new(200).set_body_json(answer()))
        .expect(1)
        .mount(&mock)
        .await;

    let resp = provider(&mock, true)
        .ocr(image_request(), CancellationToken::new())
        .await
        .expect("ocr succeeds");

    let request = &mock.received_requests().await.unwrap()[0];
    let sent: Value = serde_json::from_slice(&request.body).expect("json");
    assert_eq!(sent, json!({ "Document": { "Bytes": BASE64 } }));
    let auth = request
        .headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .expect("signed");
    assert!(
        auth.starts_with(&format!("AWS4-HMAC-SHA256 Credential={ACCESS_KEY}/")),
        "{auth}"
    );
    assert!(auth.contains("/eu-west-3/textract/aws4_request"), "{auth}");
    assert!(
        auth.contains(
            "SignedHeaders=content-type;host;x-amz-content-sha256;x-amz-date;\
             x-amz-security-token;x-amz-target"
        ),
        "{auth}"
    );
    assert!(request.headers.get("x-amz-date").is_some());
    for (name, value) in &request.headers {
        let value = value.to_str().unwrap_or_default();
        assert!(!value.contains(SECRET), "the secret is never sent: {name}");
    }

    assert_eq!(resp.model, "", "the server fills in the gateway id");
    assert_eq!(resp.pages.len(), 1);
    assert_eq!(resp.pages[0].index, 0);
    assert_eq!(
        resp.pages[0].markdown,
        "Caf\u{e9} cr\u{e8}me \u{1F600}\n\u{65e5}\u{672c}\u{8a9e}\nTotal: 12 EUR"
    );
    assert_eq!(resp.pages[0].dimensions, None);
    assert_eq!(resp.pages[0].images, Vec::<Value>::new());
    assert_eq!(resp.usage_info.pages_processed, 1);
    assert_eq!(resp.usage_info.doc_size_bytes, Some(70));
    assert_eq!(resp.usage, None);
}

#[tokio::test]
async fn lines_are_grouped_by_page_in_the_order_returned() {
    let mock = MockServer::start().await;
    mount(
        &mock,
        ResponseTemplate::new(200).set_body_json(json!({
            "Blocks": [
                { "BlockType": "PAGE", "Page": 2 },
                { "BlockType": "LINE", "Page": 2, "Text": "second b" },
                { "BlockType": "LINE", "Page": 1, "Text": "first" },
                { "BlockType": "LINE", "Page": 2, "Text": "second a" },
                { "BlockType": "PAGE", "Page": 3 }
            ]
        })),
    )
    .await;
    let resp = provider(&mock, false)
        .ocr(image_request(), CancellationToken::new())
        .await
        .expect("ocr succeeds");
    let pages: Vec<(u32, &str)> = resp
        .pages
        .iter()
        .map(|p| (p.index, p.markdown.as_str()))
        .collect();
    assert_eq!(
        pages,
        vec![(0, "first"), (1, "second b\nsecond a"), (2, "")]
    );
    assert_eq!(resp.usage_info.pages_processed, 3, "the pages returned");
}

#[tokio::test]
async fn a_document_with_no_text_is_one_empty_page() {
    let mock = MockServer::start().await;
    mount(
        &mock,
        ResponseTemplate::new(200).set_body_json(json!({
            "DocumentMetadata": { "Pages": 1 },
            "Blocks": []
        })),
    )
    .await;
    let resp = provider(&mock, false)
        .ocr(image_request(), CancellationToken::new())
        .await
        .expect("ocr succeeds");
    assert_eq!(resp.pages.len(), 1);
    assert_eq!(resp.pages[0].index, 0);
    assert_eq!(resp.pages[0].markdown, "");
    assert_eq!(resp.usage_info.pages_processed, 1);
}

/// A 200 with neither `Blocks` nor `DocumentMetadata` is a malformed
/// answer (`LM-3002`), never one empty page that is counted and billed.
#[tokio::test]
async fn a_success_with_no_result_is_a_shape_error() {
    for body in [json!({}), json!({ "Blocks": null })] {
        let mock = MockServer::start().await;
        mount(&mock, ResponseTemplate::new(200).set_body_json(&body)).await;
        let err = provider(&mock, false)
            .ocr(image_request(), CancellationToken::new())
            .await
            .expect_err("no result");
        assert!(
            matches!(err, ProviderError::Translation(_)),
            "{body}: {err:?}"
        );
    }
}

fn aws_error(class: &str) -> ResponseTemplate {
    ResponseTemplate::new(400)
        .insert_header(
            "x-amzn-ErrorType",
            format!("{class}:http://internal.amazon.com/"),
        )
        .set_body_json(json!({
            "__type": format!("com.amazonaws.textract#{class}"),
            "message": format!("UPSTREAM-DETAIL {SECRET} https://bucket.example.com/doc")
        }))
}

async fn error_for(template: ResponseTemplate) -> ProviderError {
    let mock = MockServer::start().await;
    mount(&mock, template).await;
    let err = provider(&mock, false)
        .ocr(image_request(), CancellationToken::new())
        .await
        .expect_err("refused");
    let text = format!("{err} {err:?}");
    assert!(!text.contains("UPSTREAM-DETAIL"), "{text}");
    assert!(!text.contains(SECRET), "{text}");
    assert!(!text.contains(BASE64), "{text}");
    err
}

#[tokio::test]
async fn document_classes_refuse_the_document() {
    for class in [
        "UnsupportedDocumentException",
        "BadDocumentException",
        "DocumentTooLargeException",
        "InvalidParameterException",
    ] {
        let err = error_for(aws_error(class)).await;
        match &err {
            ProviderError::UnsupportedInput { provider, reason } => {
                assert_eq!(provider, "textract");
                assert!(reason.contains(class), "{reason}");
            }
            other => panic!("{class}: {other:?}"),
        }
        let client = lumen_core::GatewayError::from_provider("textract", err);
        assert_eq!(client.code(), "LM-1001", "{class}");
    }
}

#[tokio::test]
async fn an_auth_400_is_not_a_document_refusal() {
    for (class, status) in [
        ("UnrecognizedClientException", 401),
        ("InvalidSignatureException", 401),
        ("ExpiredTokenException", 401),
        ("AccessDeniedException", 403),
    ] {
        let err = error_for(aws_error(class)).await;
        assert!(
            matches!(&err, ProviderError::Upstream { status: s, retryable: false, .. } if *s == status),
            "{class}: {err:?}"
        );
    }
}

/// The class from the `x-amzn-ErrorType` header alone, in the form AWS
/// sends (the class, a `:`, then a URL full of `#` and `:`), on a 400 that
/// would be a document refusal by its status: a rate limit.
#[tokio::test]
async fn the_class_is_read_from_the_header_when_the_body_has_none() {
    let err = error_for(ResponseTemplate::new(400).insert_header(
        "x-amzn-ErrorType",
        "ThrottlingException:http://internal.amazon.com/coral/com.amazon.coral.availability/",
    ))
    .await;
    assert!(matches!(&err, ProviderError::RateLimited { .. }), "{err:?}");
    // A `#` in the URL is not the namespace separator.
    let err = error_for(ResponseTemplate::new(400).insert_header(
        "x-amzn-ErrorType",
        "ThrottlingException:http://internal.amazon.com/coral/#fragment",
    ))
    .await;
    assert!(matches!(&err, ProviderError::RateLimited { .. }), "{err:?}");
    // A namespaced class in the header too.
    let err = error_for(ResponseTemplate::new(400).insert_header(
        "x-amzn-ErrorType",
        "com.amazonaws.textract#BadDocumentException:http://internal.amazon.com/coral/",
    ))
    .await;
    assert!(
        matches!(&err, ProviderError::UnsupportedInput { reason, .. } if reason.contains("BadDocumentException")),
        "{err:?}"
    );
}

#[tokio::test]
async fn throttling_classes_are_rate_limits_and_server_errors_upstream() {
    for class in [
        "ProvisionedThroughputExceededException",
        "ThrottlingException",
        "LimitExceededException",
    ] {
        let err = error_for(aws_error(class)).await;
        assert!(
            matches!(&err, ProviderError::RateLimited { .. }),
            "{class}: {err:?}"
        );
        assert!(err.is_retryable(), "{class}");
    }
    let err = error_for(
        ResponseTemplate::new(500)
            .insert_header("x-amzn-ErrorType", "InternalServerError")
            .set_body_json(json!({ "__type": "InternalServerError" })),
    )
    .await;
    assert!(
        matches!(
            &err,
            ProviderError::Upstream {
                status: 500,
                retryable: true,
                ..
            }
        ),
        "{err:?}"
    );
    let err = error_for(ResponseTemplate::new(503)).await;
    assert!(
        matches!(
            &err,
            ProviderError::Upstream {
                status: 503,
                retryable: true,
                ..
            }
        ),
        "{err:?}"
    );
}

#[tokio::test]
async fn missing_credentials_fail_without_a_request() {
    let mock = MockServer::start().await;
    let p = TextractProvider::new(
        reqwest::Client::new(),
        "textract",
        "eu-west-3",
        Some(mock.uri()),
        None,
    );
    let err = p
        .ocr(image_request(), CancellationToken::new())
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
    assert!(mock.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn cancellation_aborts_the_call() {
    let mock = MockServer::start().await;
    mount(
        &mock,
        ResponseTemplate::new(200)
            .set_body_json(answer())
            .set_delay(Duration::from_secs(30)),
    )
    .await;
    let cancel = CancellationToken::new();
    let trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        trigger.cancel();
    });
    let started = Instant::now();
    let err = provider(&mock, false)
        .ocr(image_request(), cancel)
        .await
        .expect_err("cancelled");
    assert!(matches!(err, ProviderError::Cancelled), "{err:?}");
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[tokio::test]
async fn textract_takes_documents_inline_only() {
    let mock = MockServer::start().await;
    let p = provider(&mock, false);
    // One page per call: admission reserves one page whatever `pages` asks.
    assert_eq!(
        p.ocr_input(),
        OcrInputSupport::new(true, false).with_max_pages(1)
    );
    assert_eq!(p.ocr_provider_name(), "textract");
    let remote = OcrRequest::from_json(json!({
        "model": "m",
        "document": { "type": "image_url", "image_url": "https://example.com/scan.png" }
    }))
    .unwrap();
    let refusal = p
        .check_ocr(&remote, "aws/textract")
        .expect_err("remote refused");
    assert_eq!(refusal.code(), "LM-2004");
}
