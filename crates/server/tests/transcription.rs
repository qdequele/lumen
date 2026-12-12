//! End-to-end HTTP tests for `POST /v1/audio/transcriptions` (ADR 026): a
//! multipart upload as the OpenAI SDKs send it, routing and alias resolution,
//! the response shape, usage settlement (upstream-reported and estimated),
//! contract rejections before any upstream call, capability mismatches and
//! upstream error propagation. The upstreams are wiremock servers speaking
//! Groq's OpenAI-format endpoint and ElevenLabs' speech-to-text endpoint.

mod common;

use std::sync::Arc;

use lumen_core::Capability;
use lumen_providers::{http, ModelSpec, ProviderKind, ProviderSpec, Registry};
use reqwest::multipart::{Form, Part};
use serde_json::{json, Value};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const LIMIT: usize = 10 * 1024 * 1024;

fn model(id: &str, upstream_id: &str, capability: Capability) -> ModelSpec {
    ModelSpec {
        id: id.to_owned(),
        upstream_id: upstream_id.to_owned(),
        capabilities: vec![capability],
        modalities: vec!["audio".to_owned()],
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

/// Groq and ElevenLabs speech-to-text models (aliased), next to a chat-only
/// model.
fn registry_for(upstream: &str) -> Arc<Registry> {
    let specs = vec![
        spec(
            "groq",
            ProviderKind::Groq,
            format!("{upstream}/openai/v1"),
            vec![model(
                "groq/whisper",
                "whisper-large-v3-turbo",
                Capability::SpeechToText,
            )],
        ),
        spec(
            "elevenlabs",
            ProviderKind::Elevenlabs,
            upstream.to_owned(),
            vec![model(
                "elevenlabs/scribe",
                "scribe_v1",
                Capability::SpeechToText,
            )],
        ),
        spec(
            "openai",
            ProviderKind::Openai,
            format!("{upstream}/v1"),
            vec![ModelSpec {
                modalities: vec!["text".to_owned()],
                ..model("chat-only", "gpt-x", Capability::Chat)
            }],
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

/// 2 seconds of 16 kHz mono 16-bit silence.
fn wav() -> Vec<u8> {
    let data_len: u32 = 64_000;
    let mut out = Vec::new();
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&16_000u32.to_le_bytes());
    out.extend_from_slice(&32_000u32.to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    out.resize(out.len() + data_len as usize, 0);
    out
}

fn form(model: &str, fields: &[(&str, &str)]) -> Form {
    let mut form = Form::new()
        .text("model", model.to_owned())
        .part("file", Part::bytes(wav()).file_name("speech.wav"));
    for (k, v) in fields {
        form = form.text((*k).to_owned(), (*v).to_owned());
    }
    form
}

async fn post(base: &str, form: Form) -> reqwest::Response {
    reqwest::Client::new()
        .post(format!("{base}/v1/audio/transcriptions"))
        .multipart(form)
        .send()
        .await
        .unwrap()
}

async fn mount(upstream: &MockServer, route: &str, status: u16, body: Value) {
    Mock::given(method("POST"))
        .and(path(route))
        .respond_with(ResponseTemplate::new(status).set_body_json(body))
        .mount(upstream)
        .await;
}

#[tokio::test]
async fn an_openai_sdk_upload_is_transcribed_with_the_upstream_usage() {
    let upstream = MockServer::start().await;
    mount(
        &upstream,
        "/openai/v1/audio/transcriptions",
        200,
        json!({
            "text": "Hello from Lumen.",
            "usage": { "type": "tokens", "input_tokens": 33, "output_tokens": 5, "total_tokens": 38 }
        }),
    )
    .await;
    let base = common::spawn_with(registry_for(&upstream.uri()), LIMIT).await;

    let resp = post(&base, form("groq/whisper", &[("language", "en")])).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers()
            .get("x-lumen-model-used")
            .and_then(|v| v.to_str().ok()),
        Some("groq/whisper")
    );
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["text"], "Hello from Lumen.");
    assert_eq!(body["usage"]["type"], "tokens");
    assert_eq!(body["usage"]["input_tokens"], 33);
    assert_eq!(body["usage"]["output_tokens"], 5);
    assert_eq!(body["usage"]["total_tokens"], 38);
    // The duration is the WAV header's: exact, but the gateway's own.
    assert_eq!(body["usage"]["seconds"], 2.0);
    assert_eq!(body["usage"]["estimated"], true);
    // `json`: no verbose fields.
    assert!(body.get("duration").is_none());

    // The alias was resolved to the upstream id before the call.
    let requests = upstream.received_requests().await.unwrap();
    let sent = String::from_utf8_lossy(&requests[0].body);
    assert!(sent.contains("whisper-large-v3-turbo"), "upstream model id");
    assert!(!sent.contains("groq/whisper"));
    // A Whisper host is always asked for its duration.
    assert!(sent.contains("verbose_json"), "{sent}");
}

#[tokio::test]
async fn a_whisper_host_duration_prices_the_call_and_json_stays_json() {
    let upstream = MockServer::start().await;
    mount(
        &upstream,
        "/openai/v1/audio/transcriptions",
        200,
        json!({
            "task": "transcribe",
            "language": "english",
            "duration": 61.5,
            "text": "A long meeting.",
            "segments": [{ "id": 0, "start": 0.0, "end": 61.5, "text": "A long meeting." }]
        }),
    )
    .await;
    let base = common::spawn_with(registry_for(&upstream.uri()), LIMIT).await;

    let resp = post(&base, form("groq/whisper", &[])).await;
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    // The client asked for `json`: the verbose fields are trimmed.
    assert_eq!(
        body.as_object().unwrap().keys().collect::<Vec<_>>(),
        ["text", "usage"]
    );
    // 61.5 s from the upstream, not the 2 s WAV: 1025 audio tokens.
    assert_eq!(body["usage"]["seconds"], 61.5);
    assert_eq!(body["usage"]["input_tokens"], 1_025);
    // The tokens are still the gateway's estimate.
    assert_eq!(body["usage"]["estimated"], true);
}

#[tokio::test]
async fn elevenlabs_usage_is_estimated_and_verbose_json_has_words() {
    let upstream = MockServer::start().await;
    mount(
        &upstream,
        "/v1/speech-to-text",
        200,
        json!({
            "language_code": "eng",
            "text": "Hello world",
            "words": [
                { "text": "Hello", "start": 0.0, "end": 0.5, "type": "word" },
                { "text": " ", "start": 0.5, "end": 0.6, "type": "spacing" },
                { "text": "world", "start": 0.6, "end": 1.5, "type": "word" }
            ]
        }),
    )
    .await;
    let base = common::spawn_with(registry_for(&upstream.uri()), LIMIT).await;

    let resp = post(
        &base,
        form(
            "elevenlabs/scribe",
            &[("response_format", "verbose_json"), ("diarize", "true")],
        ),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["text"], "Hello world");
    assert_eq!(body["language"], "eng");
    assert_eq!(body["duration"], 1.5);
    assert_eq!(body["words"].as_array().unwrap().len(), 2);
    assert_eq!(body["words"][1]["word"], "world");
    // 1.5 s from the upstream's timings; tokens are the gateway's estimate:
    // 25 audio tokens (1000 a minute) and the 11-byte transcript as 3.
    assert_eq!(body["usage"]["seconds"], 1.5);
    assert_eq!(body["usage"]["input_tokens"], 25);
    assert_eq!(body["usage"]["output_tokens"], 3);
    assert_eq!(body["usage"]["estimated"], true);
}

#[tokio::test]
async fn contract_violations_are_lm_1001_before_any_upstream_call() {
    let upstream = MockServer::start().await;
    let base = common::spawn_with(registry_for(&upstream.uri()), LIMIT).await;
    let client = reqwest::Client::new();

    // A JSON body: the audio must be a multipart upload.
    let resp = client
        .post(format!("{base}/v1/audio/transcriptions"))
        .json(&json!({ "model": "groq/whisper", "file": "aGVsbG8=" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);
    let err: Value = resp.json().await.unwrap();
    assert_eq!(err["error"]["code"], "LM-1001");
    assert!(err["error"]["message"]
        .as_str()
        .unwrap()
        .contains("multipart"));

    // No file part.
    let resp = post(&base, Form::new().text("model", "groq/whisper")).await;
    assert_eq!(resp.status(), 400);
    let err: Value = resp.json().await.unwrap();
    assert_eq!(err["error"]["code"], "LM-1001");
    assert!(err["error"]["message"].as_str().unwrap().contains("file"));

    for (field, value) in [
        ("response_format", "srt"),
        ("stream", "true"),
        ("temperature", "hot"),
    ] {
        let resp = post(&base, form("groq/whisper", &[(field, value)])).await;
        assert_eq!(resp.status(), 400, "{field}");
        let err: Value = resp.json().await.unwrap();
        assert_eq!(err["error"]["code"], "LM-1001", "{field}");
        assert!(
            err["error"]["message"].as_str().unwrap().contains(field),
            "{field}: {err}"
        );
    }
    assert!(upstream.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn unknown_and_wrong_capability_models_are_routing_errors() {
    let upstream = MockServer::start().await;
    let base = common::spawn_with(registry_for(&upstream.uri()), LIMIT).await;

    let resp = post(&base, form("nope", &[])).await;
    assert_eq!(resp.status(), 404);
    let err: Value = resp.json().await.unwrap();
    assert_eq!(err["error"]["code"], "LM-2001");

    let resp = post(&base, form("chat-only", &[])).await;
    assert_eq!(resp.status(), 400);
    let err: Value = resp.json().await.unwrap();
    assert_eq!(err["error"]["code"], "LM-2002");
    assert!(err["error"]["message"]
        .as_str()
        .unwrap()
        .contains("speech_to_text"));
}

#[tokio::test]
async fn an_upstream_failure_names_the_provider_not_the_content() {
    let upstream = MockServer::start().await;
    mount(
        &upstream,
        "/v1/speech-to-text",
        402,
        json!({ "detail": { "status": "quota_exceeded", "message": "top up" } }),
    )
    .await;
    let base = common::spawn_with(registry_for(&upstream.uri()), LIMIT).await;

    let resp = post(
        &base,
        form("elevenlabs/scribe", &[("prompt", "secret-prompt-text")]),
    )
    .await;
    assert_eq!(resp.status(), 502);
    let text = resp.text().await.unwrap();
    assert!(text.contains("elevenlabs"), "{text}");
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
    let scribe = body["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == "elevenlabs/scribe")
        .expect("the speech-to-text model is listed");
    assert_eq!(scribe["capabilities"], json!(["speech_to_text"]));
}
