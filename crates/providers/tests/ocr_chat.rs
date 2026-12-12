//! Chat-backed OCR (ADR 027, D6 and D7): one adapter turns an OCR request
//! into one chat call on the provider's own `ChatProvider`, so every chat
//! kind's translation applies. Wire conformance against an OpenAI-format
//! upstream (the exact chat body, prompts, fences, truncation, usage,
//! errors, cancellation) and one Anthropic upstream proving the adapter goes
//! through that provider's own translation.

use std::sync::Arc;
use std::time::Duration;

use lumen_core::{
    ChatProvider, OcrInputSupport, OcrPrompt, OcrProvider, OcrRequest, ProviderError,
};
use lumen_providers::ocr_chat::{
    ChatOcrConfig, ChatOcrProvider, DEFAULT_OCR_MAX_TOKENS, DEFAULT_OCR_PROMPT,
};
use lumen_providers::{AnthropicProvider, GoogleProvider, OpenAiProvider};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const KEY: &str = "sk-test-xxx-ocr-chat-key";
const PNG: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";
const PNG_BASE64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";

fn openai(mock: &MockServer) -> Arc<dyn ChatProvider> {
    Arc::new(OpenAiProvider::new(
        reqwest::Client::new(),
        "vllm",
        Some(format!("{}/v1", mock.uri())),
        Some(KEY.to_owned()),
    ))
}

fn adapter(chat: Arc<dyn ChatProvider>, config: ChatOcrConfig) -> ChatOcrProvider {
    ChatOcrProvider::new(chat, "vllm", config)
}

fn request(document: &Value) -> OcrRequest {
    let mut req = OcrRequest::from_json(json!({ "model": "vllm/ocr", "document": document }))
        .expect("parses");
    req.validate().expect("valid");
    // As the server sends it: the upstream id.
    "olmocr-2".clone_into(&mut req.model);
    req
}

fn image() -> OcrRequest {
    request(&json!({ "type": "image_url", "image_url": PNG }))
}

fn completion(content: &Value, finish_reason: &str, usage: Option<Value>) -> Value {
    let mut body = json!({
        "id": "chatcmpl-1",
        "object": "chat.completion",
        "created": 1,
        "model": "olmocr-2-7b",
        "choices": [{
            "index": 0,
            "message": { "role": "assistant", "content": content },
            "finish_reason": finish_reason
        }]
    });
    if let Some(usage) = usage {
        body["usage"] = usage;
    }
    body
}

async fn mount_chat(mock: &MockServer, body: Value) {
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(mock)
        .await;
}

async fn sent_body(mock: &MockServer) -> Value {
    let requests = mock.received_requests().await.expect("recording");
    assert_eq!(requests.len(), 1, "exactly one upstream call");
    serde_json::from_slice(&requests[0].body).expect("json body")
}

/// Run the adapter against an OpenAI-format upstream answering `content`.
async fn ocr_reply(content: &str) -> lumen_core::OcrResponse {
    let mock = MockServer::start().await;
    mount_chat(&mock, completion(&json!(content), "stop", None)).await;
    adapter(openai(&mock), ChatOcrConfig::default())
        .ocr(image(), CancellationToken::new())
        .await
        .expect("ocr succeeds")
}

#[tokio::test]
async fn sends_one_user_message_with_the_image_then_the_default_prompt() {
    let mock = MockServer::start().await;
    mount_chat(
        &mock,
        completion(
            &json!("# Invoice 42"),
            "stop",
            Some(json!({ "prompt_tokens": 812, "completion_tokens": 9, "total_tokens": 821 })),
        ),
    )
    .await;

    adapter(openai(&mock), ChatOcrConfig::default())
        .ocr(image(), CancellationToken::new())
        .await
        .expect("ocr succeeds");

    let sent = sent_body(&mock).await;
    assert_eq!(
        sent,
        json!({
            "model": "olmocr-2",
            "messages": [{
                "role": "user",
                "content": [
                    { "type": "image_url", "image_url": { "url": PNG } },
                    { "type": "text", "text": DEFAULT_OCR_PROMPT }
                ]
            }],
            "temperature": 0.0,
            "max_tokens": DEFAULT_OCR_MAX_TOKENS,
            "stream": false
        }),
        "exactly one user message, no system message, not streamed"
    );
    let requests = mock.received_requests().await.expect("recording");
    assert_eq!(
        requests[0]
            .headers
            .get("authorization")
            .and_then(|v| v.to_str().ok()),
        Some(format!("Bearer {KEY}").as_str())
    );
}

#[tokio::test]
async fn the_model_prompt_and_max_tokens_replace_the_defaults() {
    let mock = MockServer::start().await;
    mount_chat(&mock, completion(&json!("text"), "stop", None)).await;
    let config = ChatOcrConfig {
        prompt: Some(OcrPrompt::new("Read this page. Output Markdown.")),
        max_tokens: 1234,
    };
    adapter(openai(&mock), config)
        .ocr(
            request(&json!({ "type": "image_url", "image_url": { "url": PNG } })),
            CancellationToken::new(),
        )
        .await
        .expect("ocr succeeds");
    let sent = sent_body(&mock).await;
    assert_eq!(sent["max_tokens"], 1234);
    let parts = &sent["messages"][0]["content"];
    assert_eq!(parts[0]["image_url"]["url"], PNG);
    assert_eq!(parts[1]["text"], "Read this page. Output Markdown.");
    assert_eq!(sent["messages"].as_array().map(Vec::len), Some(1));
}

#[tokio::test]
async fn the_answer_is_one_page_with_upstream_usage_and_the_document_size() {
    let mock = MockServer::start().await;
    mount_chat(
        &mock,
        completion(
            &json!("# Invoice 42\n\nTotal: 12 EUR\n"),
            "stop",
            Some(json!({ "prompt_tokens": 812, "completion_tokens": 9, "total_tokens": 821 })),
        ),
    )
    .await;
    let resp = adapter(openai(&mock), ChatOcrConfig::default())
        .ocr(image(), CancellationToken::new())
        .await
        .expect("ocr succeeds");

    assert_eq!(resp.model, "olmocr-2-7b", "the upstream's own model name");
    assert_eq!(resp.pages.len(), 1);
    let page = &resp.pages[0];
    assert_eq!(page.index, 0);
    assert_eq!(page.markdown, "# Invoice 42\n\nTotal: 12 EUR");
    assert_eq!(page.images.len(), 0);
    assert_eq!(page.dimensions, None);
    assert!(!page.truncated);
    assert_eq!(resp.usage_info.pages_processed, 1);
    let decoded = base64_len(PNG_BASE64);
    assert_eq!(resp.usage_info.doc_size_bytes, Some(decoded));
    let usage = resp.usage.expect("upstream usage");
    assert_eq!((usage.prompt_tokens, usage.completion_tokens), (812, 9));
    assert_eq!(usage.total_tokens, 821);
    assert_eq!(usage.estimated, None);
}

fn base64_len(b64: &str) -> u64 {
    use base64::Engine;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .expect("valid base64");
    u64::try_from(bytes.len()).expect("fits")
}

#[tokio::test]
async fn one_surrounding_code_fence_is_removed() {
    for (reply, expected) in [
        ("```\n# Title\n\nText\n```", "# Title\n\nText"),
        ("```markdown\n# Title\n```\n", "# Title"),
        ("```md\n| a | b |\n|---|---|\n```", "| a | b |\n|---|---|"),
        ("  # Unfenced\n\nText  \n", "# Unfenced\n\nText"),
        (
            "Intro\n\n```python\nprint(1)\n```\n\nOutro",
            "Intro\n\n```python\nprint(1)\n```\n\nOutro",
        ),
        (
            "```\nfirst\n```\n\n```\nsecond\n```",
            "```\nfirst\n```\n\n```\nsecond\n```",
        ),
    ] {
        let resp = ocr_reply(reply).await;
        assert_eq!(resp.pages[0].markdown, expected, "{reply:?}");
    }
}

#[tokio::test]
async fn a_reply_cut_at_the_token_limit_is_marked_truncated() {
    let mock = MockServer::start().await;
    mount_chat(
        &mock,
        completion(
            &json!("# Long page, cut"),
            "length",
            Some(json!({ "prompt_tokens": 800, "completion_tokens": 8192 })),
        ),
    )
    .await;
    let resp = adapter(openai(&mock), ChatOcrConfig::default())
        .ocr(image(), CancellationToken::new())
        .await
        .expect("ocr succeeds");
    assert!(resp.pages[0].truncated);
    let wire = serde_json::to_value(&resp).expect("serializes");
    assert_eq!(wire["pages"][0]["truncated"], true);
}

#[tokio::test]
async fn an_empty_reply_is_an_empty_page_without_usage_when_none_is_reported() {
    let mock = MockServer::start().await;
    mount_chat(&mock, completion(&json!(""), "stop", None)).await;
    let resp = adapter(openai(&mock), ChatOcrConfig::default())
        .ocr(image(), CancellationToken::new())
        .await
        .expect("an empty page is not an error");
    assert_eq!(resp.pages.len(), 1);
    assert_eq!(resp.pages[0].markdown, "");
    assert_eq!(resp.usage, None, "the gateway estimates what is missing");

    let null_content = MockServer::start().await;
    mount_chat(&null_content, completion(&Value::Null, "stop", None)).await;
    let resp = adapter(openai(&null_content), ChatOcrConfig::default())
        .ocr(image(), CancellationToken::new())
        .await
        .expect("a null content is an empty page");
    assert_eq!(resp.pages[0].markdown, "");
}

#[tokio::test]
async fn a_remote_image_url_is_forwarded_and_has_no_size() {
    let mock = MockServer::start().await;
    mount_chat(&mock, completion(&json!("text"), "stop", None)).await;
    let url = "https://images.example.com/scan.png";
    let resp = adapter(openai(&mock), ChatOcrConfig::default())
        .ocr(
            request(&json!({ "type": "image_url", "image_url": url })),
            CancellationToken::new(),
        )
        .await
        .expect("ocr succeeds");
    assert_eq!(resp.usage_info.doc_size_bytes, None);
    let sent = sent_body(&mock).await;
    assert_eq!(sent["messages"][0]["content"][0]["image_url"]["url"], url);
}

#[tokio::test]
async fn input_support_is_images_only_and_remote_urls_as_the_chat_provider_takes() {
    let mock = MockServer::start().await;
    let openai_ocr = adapter(openai(&mock), ChatOcrConfig::default());
    assert_eq!(openai_ocr.ocr_input(), OcrInputSupport::new(false, true));
    assert_eq!(openai_ocr.ocr_provider_name(), "vllm");

    let pdf = request(&json!({
        "type": "document_url",
        "document_url": "data:application/pdf;base64,JVBERi0xLjcK"
    }));
    let err = openai_ocr.check_ocr(&pdf, "vllm/ocr").unwrap_err();
    assert_eq!(err.code(), "LM-1001");
    assert!(err.to_string().contains("vllm/ocr"), "{err}");

    let gemini: Arc<dyn ChatProvider> = Arc::new(GoogleProvider::new(
        reqwest::Client::new(),
        "google",
        Some(mock.uri()),
        Some(KEY.to_owned()),
    ));
    let gemini_ocr = ChatOcrProvider::new(gemini, "google", ChatOcrConfig::default());
    assert_eq!(gemini_ocr.ocr_input(), OcrInputSupport::new(false, false));
    let remote = request(&json!({ "type": "image_url", "image_url": "https://x.example/a.png" }));
    assert_eq!(
        gemini_ocr
            .check_ocr(&remote, "google/gemini")
            .unwrap_err()
            .code(),
        "LM-2004"
    );
}

#[tokio::test]
async fn an_upstream_401_never_leaks_the_key_or_the_image() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({
            "error": { "message": format!("Incorrect API key provided: {KEY}") }
        })))
        .mount(&mock)
        .await;
    let err = adapter(openai(&mock), ChatOcrConfig::default())
        .ocr(image(), CancellationToken::new())
        .await
        .unwrap_err();
    let shown = format!("{err} {err:?}");
    assert!(!shown.contains(KEY), "{shown}");
    assert!(!shown.contains("iVBORw0KGgo"), "{shown}");
    assert!(
        matches!(
            err,
            ProviderError::Upstream {
                status: 401,
                retryable: false,
                ..
            }
        ),
        "{err:?}"
    );
}

/// D15 on a chat-backed call: a plain 400, 413, 415 or 422 from the chat
/// upstream refuses the image (the only client input), a client fault.
/// A context-length refusal keeps its own class.
#[tokio::test]
async fn an_image_the_upstream_refuses_is_a_client_fault() {
    for status in [400, 413, 415, 422] {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(status).set_body_json(json!({
                "error": { "message": "UPSTREAM-SAYS: the image is not a valid PNG" }
            })))
            .mount(&mock)
            .await;
        let err = adapter(openai(&mock), ChatOcrConfig::default())
            .ocr(image(), CancellationToken::new())
            .await
            .unwrap_err();
        assert!(
            matches!(err, ProviderError::UnsupportedInput { ref provider, ref reason }
                if provider == "vllm" && reason.contains(&status.to_string())),
            "{status}: {err:?}"
        );
        assert!(!err.to_string().contains("UPSTREAM-SAYS"));
    }

    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "error": { "message": "This model's maximum context length is 8192 tokens", "code": "context_length_exceeded" }
        })))
        .mount(&mock)
        .await;
    let err = adapter(openai(&mock), ChatOcrConfig::default())
        .ocr(image(), CancellationToken::new())
        .await
        .unwrap_err();
    assert!(
        matches!(err, ProviderError::ContextLengthExceeded { .. }),
        "{err:?}"
    );
}

#[tokio::test]
async fn cancellation_aborts_the_upstream_chat_call() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(completion(&json!("late"), "stop", None))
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
    let err = adapter(openai(&mock), ChatOcrConfig::default())
        .ocr(image(), cancel)
        .await
        .unwrap_err();
    assert!(matches!(err, ProviderError::Cancelled), "{err:?}");
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[tokio::test]
async fn an_anthropic_model_gets_its_own_messages_translation() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "msg_1",
            "type": "message",
            "role": "assistant",
            "model": "claude-sonnet-4-5",
            "content": [{ "type": "text", "text": "```markdown\n# Scanned title\n```" }],
            "stop_reason": "end_turn",
            "usage": { "input_tokens": 1500, "output_tokens": 7 }
        })))
        .mount(&mock)
        .await;
    let chat: Arc<dyn ChatProvider> = Arc::new(AnthropicProvider::new(
        reqwest::Client::new(),
        "anthropic",
        Some(mock.uri()),
        Some(KEY.to_owned()),
    ));
    let ocr = ChatOcrProvider::new(chat, "anthropic", ChatOcrConfig::default());
    let mut req = image();
    "claude-sonnet-4-5".clone_into(&mut req.model);
    let resp = ocr
        .ocr(req, CancellationToken::new())
        .await
        .expect("ocr succeeds");
    assert_eq!(resp.pages[0].markdown, "# Scanned title");
    let usage = resp.usage.expect("upstream usage");
    assert_eq!((usage.prompt_tokens, usage.completion_tokens), (1500, 7));

    let sent = sent_body(&mock).await;
    assert_eq!(sent["model"], "claude-sonnet-4-5");
    assert_eq!(sent["max_tokens"], DEFAULT_OCR_MAX_TOKENS);
    assert_eq!(sent["temperature"], 0.0);
    assert!(sent.get("system").is_none(), "no system prompt: {sent}");
    let content = &sent["messages"][0]["content"];
    assert_eq!(sent["messages"][0]["role"], "user");
    assert_eq!(content[0]["type"], "image");
    assert_eq!(content[0]["source"]["type"], "base64");
    assert_eq!(content[0]["source"]["media_type"], "image/png");
    assert_eq!(content[0]["source"]["data"], PNG_BASE64);
    assert_eq!(content[1]["type"], "text");
    assert_eq!(content[1]["text"], DEFAULT_OCR_PROMPT);
}

#[test]
fn the_prompt_never_shows_in_debug() {
    let config = ChatOcrConfig {
        prompt: Some(OcrPrompt::new("SECRET-OPERATOR-PROMPT")),
        max_tokens: 10,
    };
    let shown = format!("{config:?}");
    assert!(!shown.contains("SECRET"), "{shown}");
}
