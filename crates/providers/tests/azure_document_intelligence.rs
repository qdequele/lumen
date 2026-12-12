//! Wire conformance for Azure AI Document Intelligence OCR (ADR 027, D8):
//! the `:analyze` submit (path, query, key header, body), the poll loop on
//! `Operation-Location` (its origin check, `Retry-After`), the page cutting
//! of `content` by code point spans, error classification (D15) and
//! cancellation of both the submit and the polling.

use lumen_core::{OcrInputSupport, OcrProvider, OcrRequest, ProviderError};
use lumen_providers::AzureDocumentIntelligenceProvider;
use serde_json::{json, Value};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{header, method, path, query_param, query_param_is_missing};
use wiremock::{Mock, MockServer, ResponseTemplate};

const KEY: &str = "sk-test-azure-di-xxx";
const BASE64: &str = "JVBERi0xLjcKJcfsj6IK";
const PDF: &str = "data:application/pdf;base64,JVBERi0xLjcKJcfsj6IK";
const ANALYZE: &str = "/documentintelligence/documentModels/prebuilt-read:analyze";
const RESULT: &str = "/documentintelligence/documentModels/prebuilt-read/analyzeResults/op-1";

/// Text with accents, an emoji and CJK: a byte offset taken for a code point
/// offset cuts it in the wrong place (or panics).
const CONTENT: &str = "Caf\u{e9} \u{1F600}\n\u{65e5}\u{672c}\u{8a9e}\nfin";

fn provider(mock: &MockServer) -> AzureDocumentIntelligenceProvider {
    AzureDocumentIntelligenceProvider::new(
        reqwest::Client::new(),
        "adi",
        &format!("{}/", mock.uri()),
        None,
        Some(KEY.to_owned()),
    )
}

fn request(body: Value, upstream: &str) -> OcrRequest {
    let mut req = OcrRequest::from_json(body).expect("valid request");
    req.validate().expect("valid request");
    upstream.clone_into(&mut req.model);
    req
}

fn pdf_request() -> OcrRequest {
    request(
        json!({
            "model": "azure/read",
            "document": { "type": "document_url", "document_url": PDF },
            "pages": [0, 1, 2, 4],
            "include_image_base64": true,
            "image_limit": 3,
            "image_min_size": 10,
            "table_format": "html"
        }),
        "prebuilt-read",
    )
}

fn location(mock: &MockServer) -> String {
    format!("{}{RESULT}?api-version=2024-11-30", mock.uri())
}

/// `202 Accepted` with the poll location and an optional `Retry-After`.
fn accepted(location: &str, retry_after: Option<&str>) -> ResponseTemplate {
    let mut answer = ResponseTemplate::new(202).insert_header("Operation-Location", location);
    if let Some(seconds) = retry_after {
        answer = answer.insert_header("Retry-After", seconds);
    }
    answer
}

fn succeeded() -> Value {
    json!({
        "status": "succeeded",
        "createdDateTime": "2026-12-12T10:00:00Z",
        "analyzeResult": {
            "apiVersion": "2024-11-30",
            "modelId": "prebuilt-read",
            "stringIndexType": "unicodeCodePoint",
            "content": CONTENT,
            "pages": [
                {
                    "pageNumber": 1, "width": 8.5, "height": 11.0, "unit": "inch",
                    "spans": [{ "offset": 0, "length": 6 }]
                },
                {
                    "pageNumber": 2, "width": 8.5, "height": 11.0, "unit": "inch",
                    "spans": [{ "offset": 7, "length": 3 }]
                },
                {
                    "pageNumber": 3,
                    "spans": [{ "offset": 11, "length": 3 }]
                }
            ]
        }
    })
}

async fn mount_submit(mock: &MockServer, answer: ResponseTemplate) {
    Mock::given(method("POST"))
        .and(path(ANALYZE))
        .respond_with(answer)
        .mount(mock)
        .await;
}

async fn mount_poll(mock: &MockServer, answer: ResponseTemplate) {
    Mock::given(method("GET"))
        .and(path(RESULT))
        .respond_with(answer)
        .mount(mock)
        .await;
}

async fn calls(mock: &MockServer, verb: &str) -> usize {
    mock.received_requests()
        .await
        .expect("recording on")
        .iter()
        .filter(|r| r.method.as_str() == verb)
        .count()
}

#[tokio::test]
async fn submits_base64_with_pages_then_polls_and_cuts_pages_by_code_points() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(ANALYZE))
        .and(query_param("api-version", "2024-11-30"))
        .and(query_param("stringIndexType", "unicodeCodePoint"))
        .and(query_param("pages", "1-3,5"))
        .and(query_param_is_missing("outputContentFormat"))
        .and(header("Ocp-Apim-Subscription-Key", KEY))
        .respond_with(accepted(&location(&mock), Some("1")))
        .expect(1)
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path(RESULT))
        .and(query_param("api-version", "2024-11-30"))
        .and(header("Ocp-Apim-Subscription-Key", KEY))
        .respond_with(ResponseTemplate::new(200).set_body_json(succeeded()))
        .expect(1)
        .mount(&mock)
        .await;

    let resp = provider(&mock)
        .ocr(pdf_request(), CancellationToken::new())
        .await
        .expect("ocr succeeds");

    let requests = mock.received_requests().await.unwrap();
    let sent: Value = serde_json::from_slice(&requests[0].body).expect("json body");
    // The base64 passes through untouched, and nothing else is sent (the
    // Mistral-only fields are dropped).
    assert_eq!(sent, json!({ "base64Source": BASE64 }));

    assert_eq!(resp.model, "", "the server fills in the gateway id");
    assert_eq!(resp.pages.len(), 3);
    assert_eq!(resp.pages[0].index, 0);
    assert_eq!(resp.pages[0].markdown, "Caf\u{e9} \u{1F600}");
    assert_eq!(resp.pages[1].index, 1);
    assert_eq!(resp.pages[1].markdown, "\u{65e5}\u{672c}\u{8a9e}");
    assert_eq!(resp.pages[2].index, 2);
    assert_eq!(resp.pages[2].markdown, "fin");
    assert_eq!(
        resp.pages[0].dimensions,
        Some(json!({ "width": 8.5, "height": 11.0, "unit": "inch" }))
    );
    assert_eq!(resp.pages[2].dimensions, None);
    assert!(resp
        .pages
        .iter()
        .all(|p| p.images.is_empty() && !p.truncated));
    assert_eq!(resp.usage_info.pages_processed, 3);
    assert_eq!(resp.usage_info.doc_size_bytes, Some(15));
    assert_eq!(resp.usage, None, "the gateway estimates the tokens");
}

#[tokio::test]
async fn layout_asks_for_markdown_and_a_remote_url_is_sent_as_url_source() {
    let mock = MockServer::start().await;
    let analyze = "/documentintelligence/documentModels/prebuilt-layout:analyze";
    let result = "/documentintelligence/documentModels/prebuilt-layout/analyzeResults/op-2";
    Mock::given(method("POST"))
        .and(path(analyze))
        .and(query_param("outputContentFormat", "markdown"))
        .and(query_param_is_missing("pages"))
        .respond_with(accepted(&format!("{}{result}", mock.uri()), Some("1")))
        .expect(1)
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path(result))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "status": "succeeded",
            "analyzeResult": {
                "content": "# Title\n\n| a | b |",
                "pages": [{ "pageNumber": 1, "spans": [{ "offset": 0, "length": 18 }] }]
            }
        })))
        .mount(&mock)
        .await;
    let url = "https://docs.example.com/scan.pdf?sig=secret";
    let req = request(
        json!({ "model": "azure/layout", "document": { "type": "document_url", "document_url": url } }),
        "prebuilt-layout",
    );

    let resp = provider(&mock)
        .ocr(req, CancellationToken::new())
        .await
        .expect("ocr succeeds");

    let sent: Value =
        serde_json::from_slice(&mock.received_requests().await.unwrap()[0].body).unwrap();
    assert_eq!(sent, json!({ "urlSource": url }));
    assert_eq!(resp.pages[0].markdown, "# Title\n\n| a | b |");
    assert_eq!(
        resp.usage_info.doc_size_bytes, None,
        "a remote size is unknown"
    );
}

#[tokio::test]
async fn polls_while_running_and_honours_retry_after() {
    let mock = MockServer::start().await;
    mount_submit(&mock, accepted(&location(&mock), Some("0"))).await;
    Mock::given(method("GET"))
        .and(path(RESULT))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Retry-After", "1")
                .set_body_json(json!({ "status": "running" })),
        )
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&mock)
        .await;
    mount_poll(&mock, ResponseTemplate::new(200).set_body_json(succeeded())).await;

    let started = Instant::now();
    let resp = provider(&mock)
        .ocr(pdf_request(), CancellationToken::new())
        .await
        .expect("ocr succeeds");
    let elapsed = started.elapsed();

    assert_eq!(resp.pages.len(), 3);
    assert_eq!(calls(&mock, "GET").await, 2, "running, then succeeded");
    // `Retry-After: 0` is raised to the 1 s floor, then `Retry-After: 1`.
    assert!(elapsed >= Duration::from_secs(2), "{elapsed:?}");
    assert!(elapsed < Duration::from_secs(6), "{elapsed:?}");
}

#[tokio::test]
async fn an_empty_document_is_pages_with_empty_markdown() {
    let mock = MockServer::start().await;
    mount_submit(&mock, accepted(&location(&mock), Some("1"))).await;
    mount_poll(
        &mock,
        ResponseTemplate::new(200).set_body_json(json!({
            "status": "succeeded",
            "analyzeResult": {
                "content": "",
                "pages": [{ "pageNumber": 1, "width": 1, "height": 2, "unit": "pixel", "spans": [] }]
            }
        })),
    )
    .await;
    let resp = provider(&mock)
        .ocr(pdf_request(), CancellationToken::new())
        .await
        .expect("ocr succeeds");
    assert_eq!(resp.pages.len(), 1);
    assert_eq!(resp.pages[0].markdown, "");
    assert_eq!(resp.usage_info.pages_processed, 1);
}

#[tokio::test]
async fn a_submit_400_413_415_or_422_refuses_the_document() {
    for status in [400, 413, 415, 422] {
        let mock = MockServer::start().await;
        mount_submit(
            &mock,
            ResponseTemplate::new(status).set_body_json(json!({
                "error": {
                    "code": "InvalidRequest",
                    "message": "Invalid request: SECRET PAGE TEXT",
                    "innererror": { "code": "InvalidContent", "message": "corrupted" }
                }
            })),
        )
        .await;
        let err = provider(&mock)
            .ocr(pdf_request(), CancellationToken::new())
            .await
            .expect_err("refused");
        match &err {
            ProviderError::UnsupportedInput { provider, reason } => {
                assert_eq!(provider, "adi");
                assert!(reason.contains(&status.to_string()), "{reason}");
            }
            other => panic!("{status}: {other:?}"),
        }
        assert!(!err.to_string().contains("SECRET"), "{err}");
        assert_eq!(calls(&mock, "GET").await, 0);
    }
}

#[tokio::test]
async fn auth_rate_limit_and_server_errors_keep_their_classes() {
    let mock = MockServer::start().await;
    mount_submit(
        &mock,
        ResponseTemplate::new(401).set_body_json(json!({
            "error": { "code": "401", "message": format!("Access denied for key {KEY}") }
        })),
    )
    .await;
    let err = provider(&mock)
        .ocr(pdf_request(), CancellationToken::new())
        .await
        .expect_err("401");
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
    assert!(!format!("{err:?}").contains(KEY), "{err:?}");

    let mock = MockServer::start().await;
    mount_submit(
        &mock,
        ResponseTemplate::new(429).insert_header("Retry-After", "7"),
    )
    .await;
    let err = provider(&mock)
        .ocr(pdf_request(), CancellationToken::new())
        .await
        .expect_err("429");
    assert!(
        matches!(&err, ProviderError::RateLimited { retry_after: Some(d), .. } if *d == Duration::from_secs(7)),
        "{err:?}"
    );

    let mock = MockServer::start().await;
    mount_submit(&mock, ResponseTemplate::new(500)).await;
    let err = provider(&mock)
        .ocr(pdf_request(), CancellationToken::new())
        .await
        .expect_err("500");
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

    // A poll that fails for a passing reason is polled again: a 503, then
    // the result, succeeds.
    let mock = MockServer::start().await;
    mount_submit(&mock, accepted(&location(&mock), Some("1"))).await;
    Mock::given(method("GET"))
        .and(path(RESULT))
        .respond_with(ResponseTemplate::new(503).insert_header("Retry-After", "1"))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&mock)
        .await;
    mount_poll(&mock, ResponseTemplate::new(200).set_body_json(succeeded())).await;
    let resp = provider(&mock)
        .ocr(pdf_request(), CancellationToken::new())
        .await
        .expect("a passing poll error is polled again");
    assert_eq!(resp.pages.len(), 3);
    assert_eq!(calls(&mock, "GET").await, 2);

    // A poll error that is not passing ends the call, classified the same
    // way as a submit error.
    let mock = MockServer::start().await;
    mount_submit(&mock, accepted(&location(&mock), Some("1"))).await;
    mount_poll(&mock, ResponseTemplate::new(401)).await;
    let err = provider(&mock)
        .ocr(pdf_request(), CancellationToken::new())
        .await
        .expect_err("401");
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
    assert_eq!(calls(&mock, "GET").await, 1);
}

/// A `succeeded` status with no `analyzeResult` is a malformed answer, not
/// an empty document.
#[tokio::test]
async fn a_success_with_no_result_is_an_upstream_error() {
    let mock = MockServer::start().await;
    mount_submit(&mock, accepted(&location(&mock), Some("1"))).await;
    mount_poll(
        &mock,
        ResponseTemplate::new(200).set_body_json(json!({ "status": "succeeded" })),
    )
    .await;
    let err = provider(&mock)
        .ocr(pdf_request(), CancellationToken::new())
        .await
        .expect_err("no result");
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
}

/// A `succeeded` status whose `analyzeResult` holds no page (an empty
/// object, or no `pages`) is a malformed answer too, never one blank page
/// that is counted and billed. A blank page Azure reports is still a page
/// (see `an_empty_document_is_pages_with_empty_markdown`).
#[tokio::test]
async fn a_success_with_an_empty_result_is_an_upstream_error() {
    for result in [
        json!({}),
        json!({ "content": "x" }),
        json!({ "content": "x", "pages": [] }),
        json!({ "pages": [{ "pageNumber": 1, "spans": [] }] }),
    ] {
        let mock = MockServer::start().await;
        mount_submit(&mock, accepted(&location(&mock), Some("1"))).await;
        mount_poll(
            &mock,
            ResponseTemplate::new(200)
                .set_body_json(json!({ "status": "succeeded", "analyzeResult": result })),
        )
        .await;
        let err = provider(&mock)
            .ocr(pdf_request(), CancellationToken::new())
            .await
            .expect_err("an empty result");
        assert!(
            matches!(
                &err,
                ProviderError::Upstream {
                    status: 502,
                    retryable: false,
                    ..
                }
            ),
            "{result}: {err:?}"
        );
    }
}

/// The gateway's client follows no redirect: a 307 on the submit or on the
/// poll, pointing at another host, never reaches it (nor sends it the key).
#[tokio::test]
async fn a_redirect_is_never_followed() {
    let elsewhere = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(accepted(&format!("{}{RESULT}", elsewhere.uri()), None))
        .mount(&elsewhere)
        .await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(succeeded()))
        .mount(&elsewhere)
        .await;
    let gateway_provider = |mock: &MockServer| {
        AzureDocumentIntelligenceProvider::new(
            lumen_providers::http::build_client(),
            "adi",
            &format!("{}/", mock.uri()),
            None,
            Some(KEY.to_owned()),
        )
    };
    let redirect = ResponseTemplate::new(307)
        .insert_header("Location", format!("{}{ANALYZE}", elsewhere.uri()).as_str());

    // On the submit.
    let mock = MockServer::start().await;
    mount_submit(&mock, redirect.clone()).await;
    let err = gateway_provider(&mock)
        .ocr(pdf_request(), CancellationToken::new())
        .await
        .expect_err("a 307 is not followed");
    assert!(matches!(&err, ProviderError::Upstream { .. }), "{err:?}");

    // On the poll.
    let mock = MockServer::start().await;
    mount_submit(&mock, accepted(&location(&mock), Some("1"))).await;
    mount_poll(
        &mock,
        ResponseTemplate::new(307)
            .insert_header("Location", format!("{}{RESULT}", elsewhere.uri()).as_str()),
    )
    .await;
    let err = gateway_provider(&mock)
        .ocr(pdf_request(), CancellationToken::new())
        .await
        .expect_err("a 307 is not followed");
    assert!(
        matches!(
            &err,
            ProviderError::Upstream {
                retryable: false,
                ..
            }
        ),
        "{err:?}"
    );
    assert_eq!(
        elsewhere.received_requests().await.unwrap().len(),
        0,
        "the other host received nothing"
    );
}

#[tokio::test]
async fn a_failed_analysis_with_a_content_code_refuses_the_document() {
    let mock = MockServer::start().await;
    mount_submit(&mock, accepted(&location(&mock), Some("1"))).await;
    mount_poll(
        &mock,
        ResponseTemplate::new(200).set_body_json(json!({
            "status": "failed",
            "error": {
                "code": "InvalidRequest",
                "message": "Invalid request: SECRET PAGE TEXT https://docs.example.com/x",
                "innererror": {
                    "code": "InvalidContentLength",
                    "message": "The input content is too large: SECRET"
                }
            }
        })),
    )
    .await;
    let err = provider(&mock)
        .ocr(pdf_request(), CancellationToken::new())
        .await
        .expect_err("refused");
    match &err {
        ProviderError::UnsupportedInput { provider, reason } => {
            assert_eq!(provider, "adi");
            assert!(reason.contains("InvalidContentLength"), "{reason}");
        }
        other => panic!("{other:?}"),
    }
    assert!(!err.to_string().contains("SECRET"), "{err}");
    let client = lumen_core::GatewayError::from_provider("adi", err);
    assert_eq!(client.code(), "LM-1001");
}

#[tokio::test]
async fn a_failed_analysis_with_another_code_is_an_upstream_error() {
    let mock = MockServer::start().await;
    mount_submit(&mock, accepted(&location(&mock), Some("1"))).await;
    mount_poll(
        &mock,
        ResponseTemplate::new(200).set_body_json(json!({
            "status": "failed",
            "error": { "code": "InternalServerError", "message": "SECRET" }
        })),
    )
    .await;
    let err = provider(&mock)
        .ocr(pdf_request(), CancellationToken::new())
        .await
        .expect_err("failed");
    assert!(
        matches!(&err, ProviderError::Upstream { status: 502, .. }),
        "{err:?}"
    );
    assert!(
        err.is_retryable(),
        "an InternalServerError analysis is retried"
    );
    assert!(!err.to_string().contains("SECRET"), "{err}");
}

#[tokio::test]
async fn a_foreign_operation_location_is_never_sent_the_key() {
    let mock = MockServer::start().await;
    let foreign = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(succeeded()))
        .mount(&foreign)
        .await;
    mount_submit(
        &mock,
        accepted(&format!("{}{RESULT}", foreign.uri()), Some("1")),
    )
    .await;
    let err = provider(&mock)
        .ocr(pdf_request(), CancellationToken::new())
        .await
        .expect_err("foreign location");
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
        foreign.received_requests().await.unwrap().len(),
        0,
        "the other host received nothing"
    );

    // No Operation-Location at all is the same upstream error.
    let mock = MockServer::start().await;
    mount_submit(&mock, ResponseTemplate::new(202)).await;
    let err = provider(&mock)
        .ocr(pdf_request(), CancellationToken::new())
        .await
        .expect_err("no location");
    assert!(
        matches!(&err, ProviderError::Upstream { status: 502, .. }),
        "{err:?}"
    );
}

#[tokio::test]
async fn cancellation_stops_the_polling_at_once() {
    let mock = MockServer::start().await;
    mount_submit(&mock, accepted(&location(&mock), Some("0"))).await;
    mount_poll(
        &mock,
        ResponseTemplate::new(200)
            .insert_header("Retry-After", "10")
            .set_body_json(json!({ "status": "running" })),
    )
    .await;
    let cancel = CancellationToken::new();
    let trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(1_500)).await;
        trigger.cancel();
    });
    let started = Instant::now();
    let err = provider(&mock)
        .ocr(pdf_request(), cancel)
        .await
        .expect_err("cancelled");
    assert!(matches!(err, ProviderError::Cancelled), "{err:?}");
    // Each poll answers `Retry-After: 10`: without the cancellation the call
    // would wait 10 s more. Robust to a slow runner: the first poll may or
    // may not have happened by the cancellation, never a second one.
    assert!(
        started.elapsed() < Duration::from_secs(8),
        "{:?}",
        started.elapsed()
    );
    assert!(
        calls(&mock, "GET").await <= 1,
        "no poll after the cancellation"
    );
}

#[tokio::test]
async fn cancellation_aborts_the_submit() {
    let mock = MockServer::start().await;
    mount_submit(
        &mock,
        accepted("unused", None).set_delay(Duration::from_secs(30)),
    )
    .await;
    let cancel = CancellationToken::new();
    let trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        trigger.cancel();
    });
    let started = Instant::now();
    let err = provider(&mock)
        .ocr(pdf_request(), cancel)
        .await
        .expect_err("cancelled");
    assert!(matches!(err, ProviderError::Cancelled), "{err:?}");
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[tokio::test]
async fn azure_takes_documents_and_remote_urls() {
    let mock = MockServer::start().await;
    let p = provider(&mock);
    assert_eq!(p.ocr_input(), OcrInputSupport::new(true, true));
    assert_eq!(p.ocr_provider_name(), "adi");
}
