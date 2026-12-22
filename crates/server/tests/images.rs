//! End-to-end HTTP tests for `POST /v1/images/generations` (ADR 024): routing
//! and alias resolution, the OpenAI Images response shape, usage settlement
//! (upstream-reported and estimated), contract rejections before any upstream
//! call, capability mismatches and upstream error propagation. The upstream
//! is a wiremock server speaking QuiverAI's SVG generation schema.

mod common;

use std::sync::Arc;

use base64::Engine;
use lumen_core::Capability;
use lumen_providers::{http, ModelSpec, ProviderKind, ProviderSpec, Registry};
use serde_json::{json, Value};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const SVG: &str = r#"<svg xmlns="http://www.w3.org/2000/svg"><rect width="8" height="8"/></svg>"#;
const LIMIT: usize = 10 * 1024 * 1024;

fn model(id: &str, upstream_id: &str, capability: Capability) -> ModelSpec {
    ModelSpec {
        id: id.to_owned(),
        upstream_id: upstream_id.to_owned(),
        capabilities: vec![capability],
        modalities: vec!["text".to_owned()],
        release_date: None,
        ocr_chat: None,
    }
}

fn spec(name: &str, kind: ProviderKind, base_url: String, models: Vec<ModelSpec>) -> ProviderSpec {
    ProviderSpec {
        name: name.to_owned(),
        kind,
        api_key: Some("sk-test-xxx".to_owned()),
        base_url: Some(base_url),
        api_version: None,
        strict: false,
        connect_timeout_ms: None,
        models,
        decisions_path: None,
        forward_unknown_fields: None,
    }
}

/// A Quiver provider exposing an aliased image model, next to a chat-only
/// model on another provider.
fn registry_for(upstream: &str) -> Arc<Registry> {
    let specs = vec![
        spec(
            "quiver",
            ProviderKind::Quiver,
            format!("{upstream}/v1"),
            vec![model(
                "quiver/arrow",
                "arrow-2",
                Capability::ImageGeneration,
            )],
        ),
        spec(
            "openai",
            ProviderKind::Openai,
            format!("{upstream}/v1"),
            vec![model("chat-only", "gpt-x", Capability::Chat)],
        ),
    ];
    Arc::new(
        Registry::build(
            specs,
            http::build_client(),
            std::time::Duration::from_secs(300),
        )
        .expect("registry builds"),
    )
}

async fn mount(upstream: &MockServer, status: u16, body: Value) {
    Mock::given(method("POST"))
        .and(path("/v1/svgs/generations"))
        .respond_with(ResponseTemplate::new(status).set_body_json(body))
        .mount(upstream)
        .await;
}

async fn post(base: &str, body: Value) -> reqwest::Response {
    reqwest::Client::new()
        .post(format!("{base}/v1/images/generations"))
        .json(&body)
        .send()
        .await
        .unwrap()
}

fn decode(b64: &Value) -> String {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(b64.as_str().expect("b64_json is a string"))
        .expect("valid base64");
    String::from_utf8(bytes).expect("utf-8")
}

#[tokio::test]
async fn happy_path_returns_the_openai_images_shape() {
    let upstream = MockServer::start().await;
    mount(
        &upstream,
        200,
        json!({
            "created": 1_704_067_200,
            "data": [{ "mime_type": "image/svg+xml", "svg": SVG }],
            "usage": { "input_tokens": 9, "output_tokens": 120, "total_tokens": 129 }
        }),
    )
    .await;
    let base = common::spawn_with(registry_for(&upstream.uri()), LIMIT).await;

    let resp = post(
        &base,
        json!({ "model": "quiver/arrow", "prompt": "a square icon" }),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();

    assert_eq!(body["created"], 1_704_067_200);
    assert_eq!(body["output_format"], "svg");
    assert_eq!(body["data"].as_array().unwrap().len(), 1);
    assert_eq!(decode(&body["data"][0]["b64_json"]), SVG);
    // Upstream-reported usage: carried as is, not flagged.
    assert_eq!(body["usage"]["input_tokens"], 9);
    assert_eq!(body["usage"]["output_tokens"], 120);
    assert_eq!(body["usage"]["total_tokens"], 129);
    assert!(body["usage"].get("estimated").is_none());

    // The alias was resolved to the upstream id before the call.
    let requests = upstream.received_requests().await.unwrap();
    let sent: Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(sent["model"], "arrow-2");
    assert_eq!(sent["prompt"], "a square icon");
}

#[tokio::test]
async fn usage_is_estimated_and_flagged_when_the_upstream_reports_none() {
    let upstream = MockServer::start().await;
    mount(
        &upstream,
        200,
        json!({ "created": 1, "credits": 1, "data": [{ "svg": SVG }] }),
    )
    .await;
    let base = common::spawn_with(registry_for(&upstream.uri()), LIMIT).await;

    let resp = post(
        &base,
        json!({ "model": "quiver/arrow", "prompt": "a square icon" }),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();

    // ADR 003: never a silent zero.
    assert_eq!(body["usage"]["estimated"], true);
    let input = body["usage"]["input_tokens"].as_u64().unwrap();
    let output = body["usage"]["output_tokens"].as_u64().unwrap();
    assert!(input > 0 && output > 0, "{body}");
    assert_eq!(output, (SVG.len() as u64).div_ceil(4));
    assert_eq!(body["usage"]["total_tokens"], input + output);
}

#[tokio::test]
async fn contract_violations_are_lm_1001_before_any_upstream_call() {
    let upstream = MockServer::start().await;
    mount(&upstream, 200, json!({ "data": [{ "svg": SVG }] })).await;
    let base = common::spawn_with(registry_for(&upstream.uri()), LIMIT).await;

    for body in [
        json!({ "model": "quiver/arrow", "prompt": "" }),
        json!({ "model": "quiver/arrow", "prompt": "p", "n": 0 }),
        json!({ "model": "quiver/arrow", "prompt": "p", "n": 99 }),
        json!({ "model": "quiver/arrow", "prompt": "p", "response_format": "url" }),
        json!({ "model": "quiver/arrow", "prompt": "p", "stream": true }),
        // The model draws SVG only.
        json!({ "model": "quiver/arrow", "prompt": "p", "output_format": "png" }),
        // No prompt at all.
        json!({ "model": "quiver/arrow" }),
    ] {
        let resp = post(&base, body.clone()).await;
        assert_eq!(resp.status(), 400, "{body}");
        let err: Value = resp.json().await.unwrap();
        assert_eq!(err["error"]["code"], "LM-1001", "{body}");
    }
    assert!(upstream.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn unknown_and_wrong_capability_models_are_routing_errors() {
    let upstream = MockServer::start().await;
    let base = common::spawn_with(registry_for(&upstream.uri()), LIMIT).await;

    let resp = post(&base, json!({ "model": "nope", "prompt": "p" })).await;
    assert_eq!(resp.status(), 404);
    let err: Value = resp.json().await.unwrap();
    assert_eq!(err["error"]["code"], "LM-2001");

    let resp = post(&base, json!({ "model": "chat-only", "prompt": "p" })).await;
    assert_eq!(resp.status(), 400);
    let err: Value = resp.json().await.unwrap();
    assert_eq!(err["error"]["code"], "LM-2002");
    assert!(err["error"]["message"]
        .as_str()
        .unwrap()
        .contains("image_generation"));

    // And the image model does not serve chat.
    let resp = reqwest::Client::new()
        .post(format!("{base}/v1/chat/completions"))
        .json(&json!({
            "model": "quiver/arrow",
            "messages": [{ "role": "user", "content": "hi" }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);
    let err: Value = resp.json().await.unwrap();
    assert_eq!(err["error"]["code"], "LM-2002");
}

#[tokio::test]
async fn an_upstream_failure_names_the_provider_not_the_prompt() {
    let upstream = MockServer::start().await;
    mount(
        &upstream,
        402,
        json!({ "code": "insufficient_credits", "message": "top up", "status": 402 }),
    )
    .await;
    let base = common::spawn_with(registry_for(&upstream.uri()), LIMIT).await;

    let resp = post(
        &base,
        json!({ "model": "quiver/arrow", "prompt": "secret-prompt-text" }),
    )
    .await;
    assert_eq!(resp.status(), 502);
    let text = resp.text().await.unwrap();
    assert!(text.contains("quiver"), "{text}");
    assert!(!text.contains("secret-prompt-text"), "{text}");
    assert!(!text.contains("sk-test-xxx"), "{text}");
}

#[tokio::test]
async fn the_models_list_exposes_the_capability() {
    let upstream = MockServer::start().await;
    let base = common::spawn_with(registry_for(&upstream.uri()), LIMIT).await;

    let body: Value = reqwest::Client::new()
        .get(format!("{base}/v1/models"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let arrow = body["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == "quiver/arrow")
        .expect("the image model is listed");
    assert_eq!(arrow["capabilities"], json!(["image_generation"]));
}

/// ADR 024, D8: a virtual model serves image generation like any other
/// capability. The first target fails upstream, the second answers, and the
/// response names the model that served it.
#[tokio::test]
async fn a_virtual_model_falls_back_to_the_next_image_model() {
    use lumen_server::config::Config;
    use lumen_server::pricing::CostTable;
    use lumen_server::resilience::ResilienceRuntime;
    use wiremock::matchers::body_partial_json;

    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/svgs/generations"))
        .and(body_partial_json(json!({ "model": "arrow-2" })))
        .respond_with(ResponseTemplate::new(503))
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/svgs/generations"))
        .and(body_partial_json(json!({ "model": "arrow-2-telos" })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "created": 1,
            "data": [{ "svg": SVG }],
            "usage": { "input_tokens": 5, "output_tokens": 50, "total_tokens": 55 }
        })))
        .mount(&upstream)
        .await;

    let cfg = Config::load_text(
        &format!(
            r#"
            [resilience]
            retry_max_attempts = 1
            retry_base_ms = 10
            retry_max_ms = 20

            [[providers]]
            name = "quiver"
            kind = "quiver"
            base_url = "{}/v1"
            api_key_env = "LUMEN_TEST_QUIVER_KEY_UNUSED"
            [[providers.models]]
            id = "quiver/arrow-2"
            upstream_id = "arrow-2"
            capabilities = ["image_generation"]
            cost_per_1m_input = 4.0
            cost_per_1m_output = 20.0
            [[providers.models]]
            id = "quiver/arrow-2-telos"
            upstream_id = "arrow-2-telos"
            capabilities = ["image_generation"]
            cost_per_1m_input = 6.0
            cost_per_1m_output = 30.0

            [[virtual_models]]
            id = "acme/draw"
            capability = "image_generation"
            strategy = "fallback"
            targets = [{{ model = "quiver/arrow-2" }}, {{ model = "quiver/arrow-2-telos" }}]
            "#,
            upstream.uri()
        ),
        "test",
    )
    .unwrap();
    let registry = Arc::new(
        Registry::build(
            cfg.provider_specs(),
            http::build_client(),
            std::time::Duration::from_secs(300),
        )
        .unwrap(),
    );
    let state = common::base_state(registry)
        .with_pricing(CostTable::from_config(&cfg))
        .with_resilience(Arc::new(ResilienceRuntime::from_config(&cfg, None)));
    let base = common::spawn_state(state, LIMIT).await;

    let resp = post(&base, json!({ "model": "acme/draw", "prompt": "a square" })).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers().get("x-lumen-model-used").unwrap(),
        "quiver/arrow-2-telos"
    );
    let body: Value = resp.json().await.unwrap();
    assert_eq!(decode(&body["data"][0]["b64_json"]), SVG);
    assert_eq!(body["usage"]["total_tokens"], 55);
}

/// A raster model on an OpenAI-format host: the upstream body is forwarded,
/// the format is reported, and a host that returns no usage gets a flat
/// per-image estimate (not one derived from the size of a compressed file).
#[tokio::test]
async fn an_openai_format_host_serves_raster_images() {
    const PNG_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk";
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/images/generations"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{ "b64_json": PNG_B64 }, { "b64_json": PNG_B64 }]
        })))
        .mount(&upstream)
        .await;
    let registry = Arc::new(
        Registry::build(
            vec![spec(
                "xai",
                ProviderKind::Xai,
                format!("{}/v1", upstream.uri()),
                vec![model(
                    "xai/grok-imagine",
                    "grok-imagine-image-2.0",
                    Capability::ImageGeneration,
                )],
            )],
            http::build_client(),
            std::time::Duration::from_secs(300),
        )
        .expect("registry builds"),
    );
    let base = common::spawn_with(registry, LIMIT).await;

    let resp = post(
        &base,
        json!({ "model": "xai/grok-imagine", "prompt": "a fox", "n": 2, "aspect_ratio": "16:9" }),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["output_format"], "png");
    assert_eq!(body["data"].as_array().unwrap().len(), 2);
    assert_eq!(body["usage"]["estimated"], true);
    assert_eq!(body["usage"]["output_tokens"], 2 * 1290);

    let requests = upstream.received_requests().await.unwrap();
    let sent: Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(
        sent,
        json!({
            "model": "grok-imagine-image-2.0", "prompt": "a fox", "n": 2,
            "response_format": "b64_json", "aspect_ratio": "16:9"
        })
    );
}

/// An image attempt is never repeated on the same model: one that failed or
/// timed out may still be generating (and billed) upstream. The default retry
/// policy (three attempts) applies to the other capabilities only.
#[tokio::test]
async fn a_failed_image_attempt_is_not_retried_on_the_same_model() {
    let upstream = MockServer::start().await;
    mount(
        &upstream,
        503,
        json!({ "code": "model_unavailable", "message": "busy", "status": 503 }),
    )
    .await;
    let base = common::spawn_with(registry_for(&upstream.uri()), LIMIT).await;

    let resp = post(&base, json!({ "model": "quiver/arrow", "prompt": "a fox" })).await;
    assert!(resp.status().is_server_error());
    assert_eq!(upstream.received_requests().await.unwrap().len(), 1);

    // The same failure on chat is retried: the single attempt is the image
    // handler's choice, not the test setup's.
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&upstream)
        .await;
    let before = upstream.received_requests().await.unwrap().len();
    let resp = reqwest::Client::new()
        .post(format!("{base}/v1/chat/completions"))
        .json(&json!({ "model": "chat-only", "messages": [{ "role": "user", "content": "hi" }] }))
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_server_error());
    assert!(upstream.received_requests().await.unwrap().len() - before > 1);
}

// ---- POST /v1/images/edits (ADR 025) ----

const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";

async fn mount_vectorize(upstream: &MockServer) {
    Mock::given(method("POST"))
        .and(path("/v1/svgs/vectorizations"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "created": 5,
            "data": [{ "mime_type": "image/svg+xml", "svg": SVG }],
            "usage": { "input_tokens": 1100, "output_tokens": 800, "total_tokens": 1900 }
        })))
        .mount(upstream)
        .await;
}

#[tokio::test]
async fn a_json_edit_vectorizes_through_quiver() {
    let upstream = MockServer::start().await;
    mount_vectorize(&upstream).await;
    let base = common::spawn_with(registry_for(&upstream.uri()), LIMIT).await;

    let resp = reqwest::Client::new()
        .post(format!("{base}/v1/images/edits"))
        .json(&json!({
            "model": "quiver/arrow",
            "images": [{ "image_url": "data:image/png;base64,iVBORw0KGgo" }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["output_format"], "svg");
    assert_eq!(decode(&body["data"][0]["b64_json"]), SVG);
    assert_eq!(body["usage"]["total_tokens"], 1900);

    let requests = upstream.received_requests().await.unwrap();
    let sent: Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(sent["model"], "arrow-2");
    assert_eq!(sent["image"], json!({ "base64": "iVBORw0KGgo" }));
}

#[tokio::test]
async fn a_multipart_edit_as_the_openai_sdks_send_it_is_served() {
    let upstream = MockServer::start().await;
    mount_vectorize(&upstream).await;
    let base = common::spawn_with(registry_for(&upstream.uri()), LIMIT).await;

    let boundary = "lumen-test-boundary";
    let mut body = Vec::new();
    for (name, value) in [("model", "quiver/arrow"), ("target_size", "512")] {
        body.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n")
                .as_bytes(),
        );
    }
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"image\"; filename=\"logo.png\"\r\nContent-Type: image/png\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(PNG);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

    let resp = reqwest::Client::new()
        .post(format!("{base}/v1/images/edits"))
        .header(
            "content-type",
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "{}", resp.text().await.unwrap());

    let requests = upstream.received_requests().await.unwrap();
    let sent: Value = serde_json::from_slice(&requests[0].body).unwrap();
    let b64 = base64::engine::general_purpose::STANDARD.encode(PNG);
    assert_eq!(sent["image"], json!({ "base64": b64 }));
    // A numeric form field is forwarded as a number.
    assert_eq!(sent["target_size"], 512);
}

#[tokio::test]
async fn edit_contract_violations_are_lm_1001_before_any_upstream_call() {
    let upstream = MockServer::start().await;
    mount_vectorize(&upstream).await;
    let base = common::spawn_with(registry_for(&upstream.uri()), LIMIT).await;

    for body in [
        json!({ "model": "quiver/arrow" }),
        json!({ "model": "quiver/arrow", "images": [{ "image_url": "file:///etc/passwd" }] }),
        json!({ "model": "quiver/arrow", "stream": true, "images": [{ "image_url": "https://x/a.png" }] }),
        // Quiver refuses a mask: a client fault, not an upstream one.
        json!({ "model": "quiver/arrow", "prompt": "p", "images": [{ "image_url": "https://x/a.png" }], "mask": { "image_url": "https://x/m.png" } }),
    ] {
        let resp = reqwest::Client::new()
            .post(format!("{base}/v1/images/edits"))
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400, "{body}");
        let err: Value = resp.json().await.unwrap();
        assert_eq!(err["error"]["code"], "LM-1001", "{body}: {err}");
    }
    assert!(upstream.received_requests().await.unwrap().is_empty());
}

/// The API's string fields keep the text the form sent, even when it looks
/// like a number or like JSON.
#[tokio::test]
async fn string_fields_of_a_multipart_edit_are_forwarded_as_sent() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/images/edits"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "created": 5,
            "data": [{ "b64_json": "aW1n" }],
        })))
        .mount(&upstream)
        .await;
    let registry = Arc::new(
        Registry::build(
            vec![spec(
                "openai",
                ProviderKind::Openai,
                format!("{}/v1", upstream.uri()),
                vec![model(
                    "openai/img",
                    "gpt-image-1",
                    Capability::ImageGeneration,
                )],
            )],
            http::build_client(),
            std::time::Duration::from_secs(300),
        )
        .expect("registry builds"),
    );
    let base = common::spawn_with(registry, LIMIT).await;

    let prompt = "{\"a\":   1}";
    let boundary = "lumen-test-boundary";
    let mut body = Vec::new();
    for (name, value) in [
        ("model", "openai/img"),
        ("prompt", prompt),
        ("user", "12345"),
        ("n", "1"),
    ] {
        body.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n")
                .as_bytes(),
        );
    }
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"image\"; filename=\"a.png\"\r\nContent-Type: image/png\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(PNG);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    let resp = reqwest::Client::new()
        .post(format!("{base}/v1/images/edits"))
        .header(
            "content-type",
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "{}", resp.text().await.unwrap());

    let requests = upstream.received_requests().await.unwrap();
    let sent: Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(sent["user"], "12345");
    assert_eq!(sent["prompt"], prompt);
    assert_eq!(sent["n"], 1);
}
