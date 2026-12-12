//! Wire conformance for the OpenAI-format image provider (ADR 024): each
//! dialect's real path and `response_format`, body passthrough, response
//! translation (base64, format detection, usage) and the URL-only refusal.
//! The registry tests prove each kind is built with the right base URL.

use lumen_core::{Capability, ImageProvider, ImageRequest, ProviderError};
use lumen_providers::{
    ImageDialect, ModelSpec, OpenAiImageProvider, ProviderKind, ProviderSpec, Registry,
};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const KEY: &str = "sk-test-xxx";
/// The first bytes of a PNG file, base64-encoded.
const PNG_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk";

fn request(body: Value) -> ImageRequest {
    serde_json::from_value(body).expect("valid image request")
}

async fn mock_at(endpoint: &str, body: Value) -> MockServer {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(endpoint))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(&mock)
        .await;
    mock
}

fn provider(mock: &MockServer, dialect: ImageDialect) -> OpenAiImageProvider {
    OpenAiImageProvider::new(
        reqwest::Client::new(),
        "p",
        &format!("{}/v1", mock.uri()),
        Some(KEY.to_owned()),
        dialect,
    )
}

async fn sent_body(mock: &MockServer) -> Value {
    let requests = mock.received_requests().await.unwrap();
    assert_eq!(
        requests[0]
            .headers
            .get("authorization")
            .unwrap()
            .to_str()
            .unwrap(),
        format!("Bearer {KEY}")
    );
    serde_json::from_slice(&requests[0].body).unwrap()
}

#[tokio::test]
async fn openai_gpt_image_forwards_the_body_and_carries_usage() {
    let mock = mock_at(
        "/v1/images/generations",
        json!({
            "created": 1_713_833_628,
            "data": [{ "b64_json": PNG_B64 }],
            "output_format": "webp",
            "usage": {
                "total_tokens": 100, "input_tokens": 40, "output_tokens": 60,
                "input_tokens_details": { "text_tokens": 40, "image_tokens": 0 }
            }
        }),
    )
    .await;

    let resp = provider(&mock, ImageDialect::OpenAi)
        .generate_image(
            request(json!({
                "model": "gpt-image-2", "prompt": "a fox", "n": 2,
                "size": "1024x1024", "quality": "low", "background": "transparent",
                "output_format": "webp",
                // Gateway-owned fields a client cannot smuggle through.
                "response_format": "b64_json", "stream": false
            })),
            CancellationToken::new(),
        )
        .await
        .unwrap();

    assert_eq!(resp.created, 1_713_833_628);
    assert_eq!(resp.data[0].b64_json, PNG_B64);
    // The upstream's own word wins over the image signature.
    assert_eq!(resp.output_format.as_deref(), Some("webp"));
    let usage = resp.usage.unwrap();
    assert_eq!(
        (usage.input_tokens, usage.output_tokens, usage.total_tokens),
        (40, 60, 100)
    );

    // GPT image models reject `response_format`: it must not be sent.
    assert_eq!(
        sent_body(&mock).await,
        json!({
            "model": "gpt-image-2", "prompt": "a fox", "n": 2,
            "size": "1024x1024", "quality": "low", "background": "transparent",
            "output_format": "webp"
        })
    );
}

#[tokio::test]
async fn openai_dall_e_is_asked_for_base64() {
    let mock = mock_at(
        "/v1/images/generations",
        json!({ "created": 1, "data": [{ "b64_json": PNG_B64, "revised_prompt": "a red fox" }] }),
    )
    .await;
    let resp = provider(&mock, ImageDialect::OpenAi)
        .generate_image(
            request(json!({ "model": "dall-e-3", "prompt": "a fox" })),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(resp.data[0].revised_prompt.as_deref(), Some("a red fox"));
    // No upstream format, no usage: the format is read from the signature
    // and the gateway will estimate usage.
    assert_eq!(resp.output_format.as_deref(), Some("png"));
    assert!(resp.usage.is_none());
    assert_eq!(sent_body(&mock).await["response_format"], "b64_json");
}

#[tokio::test]
async fn together_uses_its_own_base64_spelling() {
    let mock = mock_at(
        "/v1/images/generations",
        json!({
            "id": "x", "object": "list", "model": "black-forest-labs/FLUX.2-dev",
            "data": [{ "index": 0, "b64_json": "/9j/4AAQSkZJRgABAQA", "type": null }]
        }),
    )
    .await;
    let resp = provider(&mock, ImageDialect::Together)
        .generate_image(
            request(json!({
                "model": "black-forest-labs/FLUX.2-dev", "prompt": "a fox",
                "width": 1024, "height": 768, "steps": 20
            })),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    // No `created` upstream: the gateway stamps one.
    assert!(resp.created > 0);
    assert_eq!(resp.output_format.as_deref(), Some("jpeg"));
    let body = sent_body(&mock).await;
    assert_eq!(body["response_format"], "base64");
    assert_eq!(body["width"], 1024);
    assert_eq!(body["steps"], 20);
}

#[tokio::test]
async fn openrouter_posts_to_images_and_reads_its_usage_names() {
    let mock = mock_at(
        "/v1/images",
        json!({
            "created": 5,
            "data": [{ "b64_json": "UklGRiQAAABXRUJQ", "media_type": "image/webp" }],
            "usage": { "prompt_tokens": 7, "completion_tokens": 1290, "total_tokens": 1297, "cost": 0.04 }
        }),
    )
    .await;
    let resp = provider(&mock, ImageDialect::OpenRouter)
        .generate_image(
            request(json!({ "model": "google/gemini-2.5-flash-image", "prompt": "a fox" })),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(resp.output_format.as_deref(), Some("webp"));
    let usage = resp.usage.unwrap();
    assert_eq!((usage.input_tokens, usage.output_tokens), (7, 1290));
    // Base64 is OpenRouter's default: nothing to ask for.
    assert!(sent_body(&mock).await.get("response_format").is_none());
}

#[tokio::test]
async fn a_url_only_or_empty_response_is_a_translation_error() {
    for body in [
        json!({ "data": [{ "url": "https://cdn.example/img.png" }] }),
        json!({ "data": [] }),
        json!({ "data": [{ "b64_json": "" }] }),
    ] {
        let mock = mock_at("/v1/images/generations", body).await;
        let err = provider(&mock, ImageDialect::B64Json)
            .generate_image(
                request(json!({ "model": "m", "prompt": "p" })),
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ProviderError::Translation(_)), "{err:?}");
    }
}

fn spec(kind: ProviderKind, base_url: Option<String>) -> ProviderSpec {
    ProviderSpec {
        name: "p".to_owned(),
        kind,
        api_key: Some(KEY.to_owned()),
        base_url,
        api_version: None,
        strict: false,
        connect_timeout_ms: None,
        models: vec![ModelSpec {
            id: "img".to_owned(),
            upstream_id: "upstream-img".to_owned(),
            capabilities: vec![Capability::ImageGeneration],
            modalities: vec!["text".to_owned()],
            release_date: None,
            ocr_chat: None,
        }],
        decisions_path: None,
        forward_unknown_fields: None,
    }
}

fn registry(kind: ProviderKind, base_url: Option<String>) -> Registry {
    Registry::build(
        vec![spec(kind, base_url)],
        reqwest::Client::new(),
        std::time::Duration::from_secs(30),
    )
    .expect("registry builds")
}

/// Each kind reaches its real path through the registry, with its base URL.
#[tokio::test]
async fn the_registry_builds_each_kind_on_its_own_endpoint() {
    for (kind, base_suffix, endpoint, response_format) in [
        (ProviderKind::Openai, "/v1", "/v1/images/generations", None),
        (
            ProviderKind::Xai,
            "/v1",
            "/v1/images/generations",
            Some("b64_json"),
        ),
        (
            ProviderKind::Together,
            "/v1",
            "/v1/images/generations",
            Some("base64"),
        ),
        (
            ProviderKind::Vllm,
            "/v1",
            "/v1/images/generations",
            Some("b64_json"),
        ),
        (ProviderKind::Openrouter, "/api/v1", "/api/v1/images", None),
    ] {
        let mock = mock_at(endpoint, json!({ "data": [{ "b64_json": PNG_B64 }] })).await;
        let reg = registry(kind, Some(format!("{}{base_suffix}", mock.uri())));
        let route = reg
            .image_route("img")
            .unwrap_or_else(|| panic!("{kind:?} serves images"));
        let mut req = request(json!({ "model": "img", "prompt": "p" }));
        route.upstream_id.clone_into(&mut req.model);
        route
            .provider
            .generate_image(req, CancellationToken::new())
            .await
            .unwrap_or_else(|e| panic!("{kind:?}: {e:?}"));
        let body = sent_body(&mock).await;
        assert_eq!(body["model"], "upstream-img", "{kind:?}");
        assert_eq!(
            body.get("response_format").and_then(Value::as_str),
            response_format,
            "{kind:?}"
        );
    }
}

/// Kinds whose upstream has no Images endpoint build no image route.
#[test]
fn kinds_without_an_images_endpoint_have_no_route() {
    for kind in [
        ProviderKind::Groq,
        ProviderKind::Deepseek,
        ProviderKind::Mistral,
        ProviderKind::Anthropic,
    ] {
        assert!(
            registry(kind, None).image_route("img").is_none(),
            "{kind:?}"
        );
    }
}

// ---- Edits (ADR 025) ----

fn edit(body: Value) -> lumen_core::ImageEditRequest {
    serde_json::from_value(body).expect("valid edit request")
}

#[tokio::test]
async fn openai_edits_post_the_json_shape_to_images_edits() {
    let mock = mock_at(
        "/v1/images/edits",
        json!({
            "created": 7,
            "data": [{ "b64_json": PNG_B64 }],
            "output_format": "png",
            "usage": { "input_tokens": 300, "output_tokens": 1000 }
        }),
    )
    .await;
    let resp = provider(&mock, ImageDialect::OpenAi)
        .edit_image(
            edit(json!({
                "model": "gpt-image-2",
                "prompt": "add a hat",
                "images": [{ "image_url": "data:image/png;base64,iVBO" }],
                "mask": { "image_url": "https://example.com/mask.png" },
                "quality": "high"
            })),
            CancellationToken::new(),
        )
        .await
        .expect("edit succeeds");
    assert_eq!(resp.output_format.as_deref(), Some("png"));
    assert_eq!(resp.usage.unwrap().output_tokens, 1000);
    assert_eq!(
        sent_body(&mock).await,
        json!({
            "model": "gpt-image-2",
            "prompt": "add a hat",
            "images": [{ "image_url": "data:image/png;base64,iVBO" }],
            "mask": { "image_url": "https://example.com/mask.png" },
            "quality": "high"
        })
    );
}

#[tokio::test]
async fn xai_edits_send_one_image_object() {
    let mock = mock_at(
        "/v1/images/edits",
        json!({ "data": [{ "b64_json": PNG_B64 }] }),
    )
    .await;
    provider(&mock, ImageDialect::Xai)
        .edit_image(
            edit(json!({
                "model": "grok-imagine-image-2.0",
                "prompt": "make it night",
                "images": [{ "image_url": "https://example.com/a.png" }]
            })),
            CancellationToken::new(),
        )
        .await
        .expect("edit succeeds");
    assert_eq!(
        sent_body(&mock).await,
        json!({
            "model": "grok-imagine-image-2.0",
            "prompt": "make it night",
            "image": { "url": "https://example.com/a.png", "type": "image_url" },
            "response_format": "b64_json"
        })
    );
}

#[tokio::test]
async fn edits_a_host_cannot_serve_are_refused_before_any_upstream_call() {
    let mock = MockServer::start().await;
    let img = json!({ "image_url": "https://example.com/a.png" });
    for (dialect, body) in [
        // No edit endpoint.
        (
            ImageDialect::Together,
            json!({ "model": "m", "prompt": "p", "images": [img] }),
        ),
        (
            ImageDialect::OpenRouter,
            json!({ "model": "m", "prompt": "p", "images": [img] }),
        ),
        // A prompt is required.
        (
            ImageDialect::OpenAi,
            json!({ "model": "m", "images": [img] }),
        ),
        // xAI: one image, no mask.
        (
            ImageDialect::Xai,
            json!({ "model": "m", "prompt": "p", "images": [img, img] }),
        ),
    ] {
        let err = provider(&mock, dialect)
            .edit_image(edit(body.clone()), CancellationToken::new())
            .await
            .unwrap_err();
        assert!(
            matches!(err, ProviderError::UnsupportedInput { .. }),
            "{dialect:?} {body}: {err:?}"
        );
    }
    assert!(mock.received_requests().await.unwrap().is_empty());
}
