//! What the translated chat providers (Anthropic, Gemini, Cohere, Bedrock)
//! cannot express is refused with `strict = true`, naming the field or the
//! kind of content, and dropped otherwise. Never lost without a trace.

use lumen_core::{ChatProvider, ChatRequest, ProviderError};
use lumen_providers::{AnthropicProvider, CohereProvider, GoogleProvider};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

const PNG: &str = "data:image/png;base64,iVBORw0KGgo=";

fn request(messages: &Value, extra: &Value) -> ChatRequest {
    let mut body = json!({ "model": "m", "messages": messages });
    for (k, v) in extra.as_object().into_iter().flatten() {
        body[k] = v.clone();
    }
    serde_json::from_value(body).unwrap()
}

/// An upstream whose one answer every provider here can parse.
async fn upstream() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "r1",
            "model": "m",
            "content": [{ "type": "text", "text": "ok" }],
            "message": { "role": "assistant", "content": [{ "type": "text", "text": "ok" }] },
            "candidates": [{ "content": { "parts": [{ "text": "ok" }] }, "finishReason": "STOP" }],
        })))
        .mount(&server)
        .await;
    server
}

fn providers(server: &MockServer, strict: bool) -> Vec<Box<dyn ChatProvider>> {
    let client = reqwest::Client::new();
    let (url, key) = (Some(server.uri()), Some("k".to_owned()));
    vec![
        Box::new(
            AnthropicProvider::new(client.clone(), "anthropic", url.clone(), key.clone())
                .with_strict(strict),
        ),
        Box::new(
            GoogleProvider::new(client.clone(), "google", url.clone(), key.clone())
                .with_strict(strict),
        ),
        Box::new(CohereProvider::new(client, "cohere", url, key).with_strict(strict)),
    ]
}

async fn refusals(req: &ChatRequest, strict: bool) -> Vec<Option<ProviderError>> {
    let server = upstream().await;
    let mut out = Vec::new();
    for provider in providers(&server, strict) {
        out.push(
            provider
                .chat(req.clone(), CancellationToken::new())
                .await
                .err(),
        );
    }
    out
}

/// Strict refuses with a message holding `named`; lenient answers.
async fn assert_refused_only_when_strict(req: ChatRequest, named: &str) {
    for err in refusals(&req, true).await {
        let err = err.expect("strict refuses");
        assert!(
            matches!(
                err,
                ProviderError::UnsupportedField { .. } | ProviderError::UnsupportedInput { .. }
            ),
            "{err:?}"
        );
        assert!(err.to_string().contains(named), "{err}");
        assert!(!err.to_string().contains("SECRET"), "{err}");
    }
    for err in refusals(&req, false).await {
        assert!(err.is_none(), "{err:?}");
    }
}

#[tokio::test]
async fn file_and_audio_parts() {
    for (part, named) in [
        (
            json!({ "type": "file", "file": { "file_data": "SECRET" } }),
            "`file`",
        ),
        (
            json!({ "type": "input_audio", "input_audio": { "data": "SECRET", "format": "wav" } }),
            "`input_audio`",
        ),
    ] {
        let messages =
            json!([{ "role": "user", "content": [{ "type": "text", "text": "Read" }, part] }]);
        assert_refused_only_when_strict(request(&messages, &json!({})), named).await;
    }
}

#[tokio::test]
async fn an_image_in_a_tool_message() {
    let messages = json!([
        { "role": "user", "content": "Look" },
        { "role": "assistant", "content": null, "tool_calls": [{ "id": "c1", "type": "function",
            "function": { "name": "shot", "arguments": "{}" } }] },
        { "role": "tool", "tool_call_id": "c1", "content": [
            { "type": "text", "text": "Here" },
            { "type": "image_url", "image_url": { "url": PNG } }
        ] }
    ]);
    assert_refused_only_when_strict(request(&messages, &json!({})), "`tool`").await;
}

#[tokio::test]
async fn reasoning_effort_and_several_completions() {
    let messages = json!([{ "role": "user", "content": "Hi" }]);
    assert_refused_only_when_strict(
        request(&messages, &json!({ "reasoning_effort": "high" })),
        "reasoning_effort",
    )
    .await;
    assert_refused_only_when_strict(request(&messages, &json!({ "n": 2 })), "n").await;
}

#[tokio::test]
async fn a_user_image_and_one_completion_stay_supported_in_strict_mode() {
    let messages = json!([{ "role": "user", "content": [
        { "type": "text", "text": "What is it?" },
        { "type": "image_url", "image_url": { "url": PNG } }
    ] }]);
    for err in refusals(&request(&messages, &json!({ "n": 1 })), true).await {
        assert!(err.is_none(), "{err:?}");
    }
}
