//! Wire conformance for Gemini image generation (ADR 024, 2026-12-02
//! amendment): the native Interactions endpoint and its headers, the request
//! body, the image read from a `model_output` step, usage, one interaction
//! per image, and the failure modes. Built through the registry, as in
//! production.

use lumen_core::attempt::{scope, Attempt, Spent, Unfinished};
use lumen_core::{Capability, ImageRequest, ProviderError};
use lumen_providers::{ImageRoute, ModelSpec, ProviderKind, ProviderSpec, Registry};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const KEY: &str = "sk-test-xxx";
/// The first bytes of a PNG file, base64-encoded.
const PNG_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk";

fn route(mock: &MockServer) -> ImageRoute {
    let registry = Registry::build(
        vec![ProviderSpec {
            name: "google".to_owned(),
            kind: ProviderKind::Google,
            api_key: Some(KEY.to_owned()),
            // The API root, as for chat: the provider adds `/v1beta/...`.
            base_url: Some(mock.uri()),
            api_version: None,
            strict: false,
            connect_timeout_ms: None,
            models: vec![ModelSpec {
                id: "google/nano-banana".to_owned(),
                upstream_id: "gemini-nano-banana-2.1".to_owned(),
                capabilities: vec![Capability::ImageGeneration],
                modalities: vec!["text".to_owned()],
                release_date: None,
                ocr_chat: None,
            }],
            decisions_path: None,
            forward_unknown_fields: None,
        }],
        reqwest::Client::new(),
        std::time::Duration::from_secs(30),
    )
    .expect("registry builds");
    registry
        .image_route("google/nano-banana")
        .expect("google serves images")
}

fn request(body: Value) -> ImageRequest {
    let mut req: ImageRequest = serde_json::from_value(body).expect("valid image request");
    "gemini-nano-banana-2.1".clone_into(&mut req.model);
    req
}

async fn mock_returning(status: u16, body: Value) -> MockServer {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1beta/interactions"))
        .respond_with(ResponseTemplate::new(status).set_body_json(body))
        .mount(&mock)
        .await;
    mock
}

fn interaction(image: &Value) -> Value {
    json!({
        "id": "int_1",
        "status": "completed",
        "steps": [
            { "type": "thought", "content": [{ "type": "text", "text": "planning" }] },
            { "type": "model_output", "content": [
                { "type": "text", "text": "Here is your image." },
                image
            ] }
        ],
        "usage": { "total_input_tokens": 12, "total_output_tokens": 1120, "total_thought_tokens": 80, "total_tokens": 1212 }
    })
}

#[tokio::test]
async fn posts_one_interaction_and_reads_the_image_from_the_output_step() {
    let mock = mock_returning(
        200,
        interaction(&json!({ "type": "image", "mime_type": "image/png", "data": PNG_B64 })),
    )
    .await;

    let resp = route(&mock)
        .provider
        .generate_image(
            request(json!({
                "model": "x", "prompt": "a fox", "aspect_ratio": "16:9", "image_size": "2K",
                "output_format": "PNG", "size": "1024x1024"
            })),
            CancellationToken::new(),
        )
        .await
        .expect("generation succeeds");

    assert_eq!(resp.data.len(), 1);
    assert_eq!(resp.data[0].b64_json, PNG_B64);
    assert_eq!(resp.output_format.as_deref(), Some("png"));
    // Thinking tokens are billed as output.
    let usage = resp.usage.expect("upstream usage is carried");
    assert_eq!(
        (usage.input_tokens, usage.output_tokens, usage.total_tokens),
        (12, 1200, 1212)
    );

    let requests = mock.received_requests().await.unwrap();
    let sent = &requests[0];
    assert_eq!(sent.headers.get("x-goog-api-key").unwrap(), KEY);
    assert_eq!(sent.headers.get("api-revision").unwrap(), "2026-05-20");
    // The key is a header: never a bearer token, never in the URL.
    assert!(sent.headers.get("authorization").is_none());
    assert!(!sent.url.as_str().contains(KEY));
    let body: Value = serde_json::from_slice(&sent.body).unwrap();
    assert_eq!(
        body,
        json!({
            "model": "gemini-nano-banana-2.1",
            "input": [{ "type": "text", "text": "a fox" }],
            "response_format": {
                "type": "image", "mime_type": "image/png",
                "aspect_ratio": "16:9", "image_size": "2K"
            },
            // Nothing is retained upstream for a later turn.
            "store": false
        })
    );
}

#[tokio::test]
async fn n_images_are_n_interactions_with_their_usage_added_up() {
    let mock = mock_returning(
        200,
        interaction(&json!({ "type": "image", "data": PNG_B64 })),
    )
    .await;

    let resp = route(&mock)
        .provider
        .generate_image(
            request(json!({ "model": "x", "prompt": "a fox", "n": 3 })),
            CancellationToken::new(),
        )
        .await
        .unwrap();

    assert_eq!(resp.data.len(), 3);
    assert_eq!(mock.received_requests().await.unwrap().len(), 3);
    // No mime type upstream: the format is read from the image signature.
    assert_eq!(resp.output_format.as_deref(), Some("png"));
    let usage = resp.usage.unwrap();
    assert_eq!((usage.input_tokens, usage.output_tokens), (36, 3600));
}

#[tokio::test]
async fn an_answer_without_usage_leaves_the_estimate_to_the_gateway() {
    // The older response shape: output blocks at the top level, no usage.
    let mock = mock_returning(
        200,
        json!({ "outputs": [{ "type": "image", "mime_type": "image/jpeg", "data": "/9j/4AAQSkZJRgABAQA" }] }),
    )
    .await;
    let resp = route(&mock)
        .provider
        .generate_image(
            request(json!({ "model": "x", "prompt": "a fox" })),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(resp.output_format.as_deref(), Some("jpeg"));
    assert!(resp.usage.is_none());
}

#[tokio::test]
async fn a_text_only_answer_is_an_error_that_does_not_echo_it() {
    let mock = mock_returning(
        200,
        json!({ "steps": [{ "type": "model_output", "content": [
            { "type": "text", "text": "I cannot draw secret-prompt-text." }
        ] }] }),
    )
    .await;
    let err = route(&mock)
        .provider
        .generate_image(
            request(json!({ "model": "x", "prompt": "secret-prompt-text" })),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, ProviderError::Translation(_)), "{err:?}");
    assert!(!format!("{err:?} {err}").contains("secret-prompt-text"));
}

#[tokio::test]
async fn upstream_errors_are_classified_and_never_carry_the_key() {
    let mock = mock_returning(
        404,
        json!({ "error": { "code": 404, "message": "models/x is not found", "status": "NOT_FOUND" } }),
    )
    .await;
    let err = route(&mock)
        .provider
        .generate_image(
            request(json!({ "model": "x", "prompt": "p" })),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, ProviderError::Upstream { status: 404, .. }),
        "{err:?}"
    );
    assert!(!format!("{err:?} {err}").contains(KEY));

    let mock = mock_returning(429, json!({ "error": { "code": 429 } })).await;
    let err = route(&mock)
        .provider
        .generate_image(
            request(json!({ "model": "x", "prompt": "p" })),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, ProviderError::RateLimited { .. }), "{err:?}");
}

#[tokio::test]
async fn cancellation_aborts_the_upstream_call() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1beta/interactions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(interaction(&json!({ "type": "image", "data": PNG_B64 })))
                .set_delay(std::time::Duration::from_secs(30)),
        )
        .mount(&mock)
        .await;

    let cancel = CancellationToken::new();
    let trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        trigger.cancel();
    });
    let started = std::time::Instant::now();
    let err = route(&mock)
        .provider
        .generate_image(
            request(json!({ "model": "x", "prompt": "p", "n": 2 })),
            cancel,
        )
        .await
        .unwrap_err();
    assert!(matches!(err, ProviderError::Cancelled), "{err:?}");
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
}

// ---- Edits (ADR 025) ----

fn edit(body: Value) -> lumen_core::ImageEditRequest {
    let mut req: lumen_core::ImageEditRequest =
        serde_json::from_value(body).expect("valid edit request");
    "gemini-nano-banana-2.1".clone_into(&mut req.model);
    req
}

#[tokio::test]
async fn an_edit_sends_the_input_images_as_inline_parts_after_the_prompt() {
    let mock = mock_returning(
        200,
        interaction(&json!({ "type": "image", "mime_type": "image/png", "data": PNG_B64 })),
    )
    .await;
    let resp = route(&mock)
        .provider
        .edit_image(
            edit(json!({
                "model": "x",
                "prompt": "put the cat on the sofa",
                "images": [
                    { "image_url": "data:image/jpeg;base64,/9j/AAAA" },
                    { "image_url": "data:image/png;base64,iVBORw0KGgo" }
                ]
            })),
            CancellationToken::new(),
        )
        .await
        .expect("edit succeeds");
    assert_eq!(resp.data[0].b64_json, PNG_B64);

    let requests = mock.received_requests().await.unwrap();
    let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(
        body["input"],
        json!([
            { "type": "text", "text": "put the cat on the sofa" },
            { "type": "image", "data": "/9j/AAAA", "mime_type": "image/jpeg" },
            { "type": "image", "data": "iVBORw0KGgo", "mime_type": "image/png" }
        ])
    );
    assert_eq!(body["store"], false);
}

#[tokio::test]
async fn edits_gemini_cannot_serve_are_refused_before_any_upstream_call() {
    let mock = MockServer::start().await;
    let data = json!({ "image_url": "data:image/png;base64,iVBO" });
    for body in [
        json!({ "model": "x", "images": [data] }),
        json!({ "model": "x", "prompt": "p", "images": [{ "image_url": "https://x/a.png" }] }),
        json!({ "model": "x", "prompt": "p", "images": [data], "mask": data }),
    ] {
        let err = route(&mock)
            .provider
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

/// ADR 030: two images asked for, one refused. The client gets the error, and
/// both interactions are reported at the usage the upstream billed.
#[tokio::test]
async fn a_refused_image_reports_what_both_interactions_used() {
    let mock = MockServer::start().await;
    let refusal = json!({
        "steps": [{ "type": "model_output", "content": [{ "type": "text", "text": "no" }] }],
        "usage": { "total_input_tokens": 12, "total_output_tokens": 5 }
    });
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(interaction(
            &json!({ "type": "image", "mime_type": "image/png", "data": PNG_B64 }),
        )))
        .up_to_n_times(1)
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(refusal)
                .set_delay(std::time::Duration::from_millis(300)),
        )
        .mount(&mock)
        .await;

    let attempt = std::sync::Arc::new(Attempt::default());
    let route = route(&mock);
    let error = scope(
        std::sync::Arc::clone(&attempt),
        route.provider.generate_image(
            request(json!({ "model": "x", "prompt": "a fox", "n": 2 })),
            CancellationToken::new(),
        ),
    )
    .await
    .expect_err("one interaction returned no image");
    assert!(matches!(error, ProviderError::Translation(_)), "{error:?}");
    assert_eq!(
        attempt.unfinished(Some(&error)),
        Unfinished::Calls(Spent {
            tokens_in: 24,
            tokens_out: 1205,
            units: 1,
            ..Spent::default()
        })
    );
}
