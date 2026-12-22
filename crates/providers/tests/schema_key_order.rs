//! A JSON schema reaches every chat provider with its keys in the client's
//! order. Structured-output engines generate the fields in schema property
//! order, so `reasoning` before `answer` is part of the request's meaning.

use lumen_core::{ChatProvider, ChatRequest};
use lumen_providers::{AnthropicProvider, CohereProvider, GoogleProvider, OpenAiProvider};
use tokio_util::sync::CancellationToken;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

/// Parsed from text, as the server does, with properties in an order that is
/// not alphabetical.
fn request() -> ChatRequest {
    serde_json::from_str(
        r#"{"model":"m","messages":[{"role":"user","content":"hi"}],
        "response_format":{"type":"json_schema","json_schema":{"name":"r","schema":{
            "$schema":"https://json-schema.org/draft/2020-12/schema",
            "type":"object","additionalProperties":false,
            "properties":{"reasoning":{"type":"string"},"answer":{"type":"string"},
                "opt":{"type":"object","additionalProperties":false,
                    "properties":{"zeta":{"type":"string"},"alpha":{"type":"string"}},
                    "required":["zeta","alpha"]}},
            "required":["reasoning","answer","opt"]}}},
        "tools":[{"type":"function","function":{"name":"f","parameters":{
            "type":"object","properties":{"why":{"type":"string"},"act":{"type":"string"}},
            "required":["why","act"]}}}]}"#,
    )
    .unwrap()
}

/// The body `provider` sends, as text (the response is not looked at).
async fn sent_by<P: ChatProvider>(make: impl FnOnce(String) -> P) -> String {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&upstream)
        .await;
    let _ = make(upstream.uri())
        .chat(request(), CancellationToken::new())
        .await;
    let requests = upstream.received_requests().await.unwrap();
    String::from_utf8(requests[0].body.clone()).unwrap()
}

fn assert_client_order(provider: &str, body: &str) {
    for pair in [
        ["\"reasoning\":{", "\"answer\":{"],
        ["\"answer\":{", "\"opt\":{"],
        ["\"zeta\":{", "\"alpha\":{"],
        ["\"why\":{", "\"act\":{"],
    ] {
        let at = pair.map(|key| body.find(key).unwrap_or_else(|| panic!("{key}: {body}")));
        assert!(at[0] < at[1], "{provider}: {pair:?} in {body}");
    }
}

#[tokio::test]
async fn schema_properties_keep_the_client_order_on_every_provider() {
    let client = reqwest::Client::new;
    let key = || Some("k".to_owned());
    let openai = sent_by(|uri| OpenAiProvider::new(client(), "openai", Some(uri), key())).await;
    assert_client_order("openai", &openai);
    let google = sent_by(|uri| GoogleProvider::new(client(), "google", Some(uri), key())).await;
    assert_client_order("google", &google);
    let anthropic =
        sent_by(|uri| AnthropicProvider::new(client(), "anthropic", Some(uri), key())).await;
    assert_client_order("anthropic", &anthropic);
    let cohere = sent_by(|uri| CohereProvider::new(client(), "cohere", Some(uri), key())).await;
    assert_client_order("cohere", &cohere);
}
