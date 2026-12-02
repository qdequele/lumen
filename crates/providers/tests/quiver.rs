//! Wire conformance for the QuiverAI image provider (ADR 024): the real
//! endpoint path and auth header, the request body it sends, the translation
//! of the SVG response to the OpenAI Images shape, usage handling, error
//! classification and cancellation.

use base64::Engine;
use lumen_core::{ImageProvider, ImageRequest, ProviderError};
use lumen_providers::QuiverProvider;
use serde_json::{json, Value};
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const KEY: &str = "sk-test-xxx";
const SVG: &str = r#"<svg xmlns="http://www.w3.org/2000/svg"><circle r="4"/></svg>"#;

fn provider(mock: &MockServer) -> QuiverProvider {
    // Same `/v1` suffix as the real default base, so the asserted path is
    // exactly what production traffic uses.
    QuiverProvider::new(
        reqwest::Client::new(),
        "quiver",
        Some(format!("{}/v1", mock.uri())),
        Some(KEY.to_owned()),
    )
}

fn request(body: Value) -> ImageRequest {
    serde_json::from_value(body).expect("valid image request")
}

async fn mock_returning(status: u16, body: Value) -> MockServer {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/svgs/generations"))
        .respond_with(ResponseTemplate::new(status).set_body_json(body))
        .mount(&mock)
        .await;
    mock
}

fn decode(b64: &str) -> String {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .expect("valid base64");
    String::from_utf8(bytes).expect("utf-8 svg")
}

#[tokio::test]
async fn posts_to_the_svg_endpoint_and_translates_the_response() {
    let mock = mock_returning(
        200,
        json!({
            "id": "resp_1",
            "created": 1_704_067_200,
            "data": [
                { "mime_type": "image/svg+xml", "svg": SVG },
                { "mime_type": "image/svg+xml", "svg": "<svg/>" }
            ],
            "usage": { "input_tokens": 12, "output_tokens": 340, "total_tokens": 352 }
        }),
    )
    .await;

    let resp = provider(&mock)
        .generate_image(
            request(json!({
                "model": "arrow-2",
                "prompt": "a fox icon",
                "n": 2,
                "instructions": "flat, two colors",
                "temperature": 0.4,
                "size": "1024x1024",
                "user": "u-1"
            })),
            CancellationToken::new(),
        )
        .await
        .expect("generation succeeds");

    assert_eq!(resp.created, 1_704_067_200);
    assert_eq!(resp.output_format.as_deref(), Some("svg"));
    assert_eq!(resp.data.len(), 2);
    assert_eq!(decode(&resp.data[0].b64_json), SVG);
    assert_eq!(decode(&resp.data[1].b64_json), "<svg/>");
    let usage = resp.usage.expect("upstream usage is carried");
    assert_eq!(
        (usage.input_tokens, usage.output_tokens, usage.total_tokens),
        (12, 340, 352)
    );
    assert_eq!(usage.estimated, None);

    let requests = mock.received_requests().await.unwrap();
    let sent = &requests[0];
    assert_eq!(
        sent.headers.get("authorization").unwrap().to_str().unwrap(),
        format!("Bearer {KEY}")
    );
    let body: Value = serde_json::from_slice(&sent.body).unwrap();
    // Quiver fields are forwarded; OpenAI-only fields are dropped.
    assert_eq!(
        body,
        json!({
            "model": "arrow-2",
            "prompt": "a fox icon",
            "n": 2,
            "stream": false,
            "instructions": "flat, two colors",
            "temperature": 0.4
        })
    );
}

#[tokio::test]
async fn zero_usage_from_a_fixed_credit_model_is_not_a_usage_report() {
    let mock = mock_returning(
        200,
        json!({
            "created": 1,
            "credits": 1,
            "data": [{ "svg": SVG }],
            "usage": { "input_tokens": 0, "output_tokens": 0, "total_tokens": 0 }
        }),
    )
    .await;

    let resp = provider(&mock)
        .generate_image(
            request(json!({ "model": "arrow-2", "prompt": "p" })),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(resp.usage.is_none(), "the gateway must estimate instead");

    // `n` omitted by the client is omitted upstream too.
    let requests = mock.received_requests().await.unwrap();
    let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert!(body.get("n").is_none());
}

#[tokio::test]
async fn a_raster_output_format_is_refused_before_any_upstream_call() {
    let mock = mock_returning(200, json!({ "data": [{ "svg": SVG }] })).await;

    let err = provider(&mock)
        .generate_image(
            request(json!({ "model": "arrow-2", "prompt": "p", "output_format": "png" })),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(&err, ProviderError::UnsupportedInput { provider, reason }
            if provider == "quiver" && reason.contains("png")),
        "{err:?}"
    );
    assert!(mock.received_requests().await.unwrap().is_empty());

    // Asking for svg explicitly is fine.
    assert!(provider(&mock)
        .generate_image(
            request(json!({ "model": "arrow-2", "prompt": "p", "output_format": "svg" })),
            CancellationToken::new(),
        )
        .await
        .is_ok());
}

#[tokio::test]
async fn an_empty_or_unparseable_response_is_a_translation_error() {
    for body in [json!({ "data": [] }), json!({ "data": "nope" })] {
        let mock = mock_returning(200, body).await;
        let err = provider(&mock)
            .generate_image(
                request(json!({ "model": "arrow-2", "prompt": "p" })),
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ProviderError::Translation(_)), "{err:?}");
    }
}

#[tokio::test]
async fn upstream_errors_are_classified_and_never_carry_the_key() {
    let mock = mock_returning(
        429,
        json!({ "code": "rate_limit_exceeded", "message": "slow down", "status": 429 }),
    )
    .await;
    let err = provider(&mock)
        .generate_image(
            request(json!({ "model": "arrow-2", "prompt": "p" })),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, ProviderError::RateLimited { .. }), "{err:?}");

    let mock = mock_returning(
        402,
        json!({ "code": "insufficient_credits", "message": "top up", "status": 402 }),
    )
    .await;
    let err = provider(&mock)
        .generate_image(
            request(json!({ "model": "arrow-2", "prompt": "p" })),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, ProviderError::Upstream { status: 402, .. }),
        "{err:?}"
    );
    assert!(!format!("{err:?} {err}").contains(KEY));
}

#[tokio::test]
async fn cancellation_aborts_the_upstream_call() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/svgs/generations"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({ "data": [{ "svg": SVG }] }))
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
    let err = provider(&mock)
        .generate_image(
            request(json!({ "model": "arrow-2", "prompt": "p" })),
            cancel,
        )
        .await
        .unwrap_err();
    assert!(matches!(err, ProviderError::Cancelled), "{err:?}");
    assert!(started.elapsed() < Duration::from_secs(5));
}

// ---- Image in, SVG out (ADR 025) ----

fn edit(body: Value) -> lumen_core::ImageEditRequest {
    serde_json::from_value(body).expect("valid edit request")
}

async fn mock_at(endpoint: &str) -> MockServer {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(endpoint))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "created": 1,
            "data": [{ "mime_type": "image/svg+xml", "svg": SVG }],
            "credits": 1,
            "usage": { "input_tokens": 0, "output_tokens": 0, "total_tokens": 0 }
        })))
        .mount(&mock)
        .await;
    mock
}

#[tokio::test]
async fn an_edit_without_prompt_vectorizes_the_image() {
    let mock = mock_at("/v1/svgs/vectorizations").await;
    let resp = provider(&mock)
        .edit_image(
            edit(json!({
                "model": "arrow-2",
                "images": [{ "image_url": "data:image/png;base64,iVBORw0KGgo" }],
                "auto_crop": true,
                "target_size": 512,
                "size": "1024x1024"
            })),
            CancellationToken::new(),
        )
        .await
        .expect("vectorization succeeds");
    assert_eq!(resp.output_format.as_deref(), Some("svg"));
    assert_eq!(decode(&resp.data[0].b64_json), SVG);
    // Compatibility zeros of a fixed-credit model: estimated by the gateway.
    assert!(resp.usage.is_none());

    let requests = mock.received_requests().await.unwrap();
    let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
    // The data URI is sent as bare base64; Quiver options are forwarded,
    // OpenAI-only ones dropped.
    assert_eq!(
        body,
        json!({
            "model": "arrow-2",
            "image": { "base64": "iVBORw0KGgo" },
            "stream": false,
            "auto_crop": true,
            "target_size": 512
        })
    );
}

#[tokio::test]
async fn an_edit_with_prompt_generates_with_the_images_as_references() {
    let mock = mock_at("/v1/svgs/generations").await;
    provider(&mock)
        .edit_image(
            edit(json!({
                "model": "arrow-2",
                "prompt": "the same logo, in blue",
                "images": [
                    { "image_url": "https://example.com/logo.png" },
                    { "image_url": "data:image/webp;base64,UklGR" }
                ],
                "references": ["https://ignored.example"],
                "instructions": "flat"
            })),
            CancellationToken::new(),
        )
        .await
        .expect("generation succeeds");

    let requests = mock.received_requests().await.unwrap();
    let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(
        body,
        json!({
            "model": "arrow-2",
            "prompt": "the same logo, in blue",
            "stream": false,
            "instructions": "flat",
            "references": [
                { "url": "https://example.com/logo.png" },
                { "base64": "UklGR" }
            ]
        })
    );
}

#[tokio::test]
async fn edits_quiver_cannot_serve_are_refused_before_any_upstream_call() {
    let mock = MockServer::start().await;
    let img = json!({ "image_url": "https://example.com/a.png" });
    for body in [
        // Vectorizing takes exactly one image, one output.
        json!({ "model": "arrow-2", "images": [img, img] }),
        json!({ "model": "arrow-2", "n": 2, "images": [img] }),
        // No masks, no raster output.
        json!({ "model": "arrow-2", "prompt": "p", "images": [img], "mask": img }),
        json!({ "model": "arrow-2", "output_format": "png", "images": [img] }),
        // At most 14 references.
        json!({ "model": "arrow-2", "prompt": "p", "images": vec![img.clone(); 15] }),
    ] {
        let err = provider(&mock)
            .edit_image(edit(body.clone()), CancellationToken::new())
            .await
            .unwrap_err();
        assert!(
            matches!(err, ProviderError::UnsupportedInput { .. }),
            "{body}: {err:?}"
        );
    }
    assert!(mock.received_requests().await.unwrap().is_empty());
}
