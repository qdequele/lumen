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
use lumen_providers::bedrock::Credentials;
use lumen_providers::ocr_chat::{
    ChatOcrConfig, ChatOcrProvider, TokenCapField, DEFAULT_OCR_MAX_TOKENS, DEFAULT_OCR_PROMPT,
};
use lumen_providers::{AnthropicProvider, BedrockProvider, GoogleProvider, OpenAiProvider};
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

/// An OpenAI-compatible kind (`vllm`): the cap is `max_tokens`, and no
/// temperature is sent unless the model sets one (D6, D7).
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
            "max_tokens": DEFAULT_OCR_MAX_TOKENS,
            "stream": false
        }),
        "exactly one user message, no system message, no temperature, not streamed"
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

/// Kind `openai` (and `azure`): the cap is `max_completion_tokens`, never
/// `max_tokens`, and no temperature (current OpenAI models refuse one).
#[tokio::test]
async fn an_openai_kind_gets_max_completion_tokens_and_no_temperature() {
    let mock = MockServer::start().await;
    mount_chat(&mock, completion(&json!("# Page"), "stop", None)).await;
    let config = ChatOcrConfig {
        token_field: TokenCapField::MaxCompletionTokens,
        ..ChatOcrConfig::default()
    };
    adapter(openai(&mock), config)
        .ocr(image(), CancellationToken::new())
        .await
        .expect("ocr succeeds");
    assert_eq!(
        sent_body(&mock).await,
        json!({
            "model": "olmocr-2",
            "messages": [{
                "role": "user",
                "content": [
                    { "type": "image_url", "image_url": { "url": PNG } },
                    { "type": "text", "text": DEFAULT_OCR_PROMPT }
                ]
            }],
            "max_completion_tokens": DEFAULT_OCR_MAX_TOKENS,
            "stream": false
        })
    );
}

/// `ocr_temperature` is sent as the model sets it, with the cap's field of
/// the kind.
#[tokio::test]
async fn a_model_temperature_is_sent_when_set() {
    let mock = MockServer::start().await;
    mount_chat(&mock, completion(&json!("# Page"), "stop", None)).await;
    let config = ChatOcrConfig {
        temperature: Some(0.1),
        max_tokens: 3000,
        ..ChatOcrConfig::default()
    };
    adapter(openai(&mock), config)
        .ocr(image(), CancellationToken::new())
        .await
        .expect("ocr succeeds");
    let sent = sent_body(&mock).await;
    let temperature = sent["temperature"].as_f64().expect("a temperature");
    assert!((temperature - 0.1).abs() < 1e-6, "{sent}");
    assert_eq!(sent["max_tokens"], 3000);
    assert!(sent.get("max_completion_tokens").is_none(), "{sent}");
}

#[tokio::test]
async fn the_model_prompt_and_max_tokens_replace_the_defaults() {
    let mock = MockServer::start().await;
    mount_chat(&mock, completion(&json!("text"), "stop", None)).await;
    let config = ChatOcrConfig {
        prompt: Some(OcrPrompt::new("Read this page. Output Markdown.")),
        max_tokens: 1234,
        ..ChatOcrConfig::default()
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
        // Tildes, and a longer fence holding a three-backtick block.
        ("~~~\n# Title\n~~~", "# Title"),
        ("~~~markdown\n# Title\n~~~~", "# Title"),
        (
            "````markdown\n# Code\n\n```rust\nfn a() {}\n```\n````",
            "# Code\n\n```rust\nfn a() {}\n```",
        ),
        // A complete reply that never closes its fence is left as it is.
        ("```\n# Open", "```\n# Open"),
    ] {
        let resp = ocr_reply(reply).await;
        assert_eq!(resp.pages[0].markdown, expected, "{reply:?}");
    }
}

/// D7: a reply cut at the token limit that opened a fence never closes it;
/// the opening fence line goes too.
#[tokio::test]
async fn a_truncated_reply_loses_its_unclosed_opening_fence() {
    for (reply, expected) in [
        (
            "```markdown\n# Long page\n\nText cut",
            "# Long page\n\nText cut",
        ),
        ("~~~\n# Long page", "# Long page"),
        ("````\n# Long\n```python\nx", "# Long\n```python\nx"),
        ("```python\nprint(1)", "```python\nprint(1)"),
        ("# Unfenced, cut", "# Unfenced, cut"),
    ] {
        let mock = MockServer::start().await;
        mount_chat(&mock, completion(&json!(reply), "length", None)).await;
        let resp = adapter(openai(&mock), ChatOcrConfig::default())
            .ocr(image(), CancellationToken::new())
            .await
            .expect("ocr succeeds");
        assert_eq!(resp.pages[0].markdown, expected, "{reply:?}");
        assert!(resp.pages[0].truncated);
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

/// A chat-backed model on Bedrock declares the image types Converse takes:
/// a TIFF is refused before any call when it is the primary (`LM-1001`
/// naming the type), and such a fallback target is skipped (D12).
#[tokio::test]
async fn a_bedrock_backed_model_declares_the_image_types_converse_takes() {
    let bedrock: Arc<dyn ChatProvider> = Arc::new(BedrockProvider::new(
        reqwest::Client::new(),
        "bedrock",
        "us-east-1",
        Some("http://127.0.0.1:9".to_owned()),
        Some(Credentials::new("AKIDEXAMPLE", "secret-example", None)),
    ));
    let ocr = ChatOcrProvider::new(bedrock, "bedrock", ChatOcrConfig::default());
    let input = ocr.ocr_input();
    assert!(!input.documents && !input.remote_urls);
    assert!(input.image_types.is_some_and(|t| t.contains(&"image/png")));
    assert!(ocr.check_ocr(&image(), "bedrock/claude").is_ok());
    let tiff = request(&json!({
        "type": "image_url",
        "image_url": "data:image/tiff;base64,SUkqAAgAAAA="
    }));
    let err = ocr.check_ocr(&tiff, "bedrock/claude").unwrap_err();
    assert_eq!(err.code(), "LM-1001");
    assert!(err.to_string().contains("image/tiff"), "{err}");
    assert!(!err.to_string().contains("SUkqAAgAAAA"), "{err}");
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

/// D15 does not cover a chat-backed call: the gateway wrote the request
/// (prompt, token cap), so a plain 400, 413, 415 or 422 from the chat
/// upstream keeps the class chat gives it, an upstream error, never the
/// client's document fault. Its message is never in the error. A
/// context-length refusal keeps its own class.
#[tokio::test]
async fn an_upstream_4xx_keeps_its_chat_class() {
    for status in [400, 413, 415, 422] {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(status).set_body_json(json!({
                "error": { "message": "UPSTREAM-SAYS: Unsupported parameter: 'max_tokens'" }
            })))
            .mount(&mock)
            .await;
        let err = adapter(openai(&mock), ChatOcrConfig::default())
            .ocr(image(), CancellationToken::new())
            .await
            .unwrap_err();
        assert!(
            matches!(err, ProviderError::Upstream { status: s, .. } if s == status),
            "{status}: {err:?}"
        );
        assert!(!matches!(err, ProviderError::UnsupportedInput { .. }));
        assert!(!err.to_string().contains("UPSTREAM-SAYS"));
        assert!(!format!("{err:?}").contains("iVBORw0KGgo"));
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

/// The example of ADR 027 D15: a model that refuses `max_tokens` is the
/// operator's configuration, not the client's image.
#[tokio::test]
async fn an_unsupported_parameter_400_is_not_a_client_fault() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "error": {
                "message": "Unsupported parameter: 'max_tokens' is not supported with this model. Use 'max_completion_tokens' instead.",
                "type": "invalid_request_error",
                "param": "max_tokens",
                "code": "unsupported_parameter"
            }
        })))
        .mount(&mock)
        .await;
    let err = adapter(openai(&mock), ChatOcrConfig::default())
        .ocr(image(), CancellationToken::new())
        .await
        .unwrap_err();
    assert!(
        !matches!(err, ProviderError::UnsupportedInput { .. }),
        "{err:?}"
    );
    let client = lumen_core::GatewayError::from_provider("vllm", err);
    assert_eq!(client.code(), "LM-3003");
}

// ---- D6: only real images reach the chat provider ----

const TIFF: &str = "data:image/tiff;base64,SUkqAAgAAAA=";

/// The image the adapter sent upstream for `document`.
async fn sent_image(document: &Value) -> Value {
    let mock = MockServer::start().await;
    mount_chat(&mock, completion(&json!("text"), "stop", None)).await;
    adapter(openai(&mock), ChatOcrConfig::default())
        .ocr(request(document), CancellationToken::new())
        .await
        .expect("ocr succeeds");
    sent_body(&mock).await["messages"][0]["content"][0]["image_url"].clone()
}

#[tokio::test]
async fn an_image_of_any_subtype_passes_through_in_canonical_form() {
    assert_eq!(
        sent_image(&json!({ "type": "image_url", "image_url": TIFF })).await,
        json!({ "url": TIFF })
    );
    assert_eq!(
        sent_image(&json!({
            "type": "image_url",
            "image_url": format!("DATA:image/PNG;base64,{PNG_BASE64}")
        }))
        .await,
        json!({ "url": PNG })
    );
    assert_eq!(
        sent_image(&json!({
            "type": "image_url",
            "image_url": format!("data:image/png;charset=x;base64,{PNG_BASE64}")
        }))
        .await,
        json!({ "url": PNG })
    );
}

#[tokio::test]
async fn the_clients_detail_is_forwarded() {
    assert_eq!(
        sent_image(&json!({
            "type": "image_url",
            "image_url": { "url": PNG, "detail": "high" }
        }))
        .await,
        json!({ "url": PNG, "detail": "high" })
    );
}

#[tokio::test]
async fn a_document_that_is_not_an_image_is_refused_with_no_upstream_call() {
    let mock = MockServer::start().await;
    mount_chat(&mock, completion(&json!("never"), "stop", None)).await;
    let document = |url: &str| {
        OcrRequest::from_json(json!({
            "model": "vllm/ocr",
            "document": { "type": "image_url", "image_url": url }
        }))
        .expect("parses")
    };
    // Refused with the request, before any provider.
    let refused = document("data:application/pdf;base64,JVBERi0xLjcKSECRETPAYLOAD")
        .validate()
        .expect_err("not an image");
    assert_eq!(refused.code(), "LM-1001");
    let message = refused.to_string();
    assert!(message.contains("application/pdf"), "{message}");
    assert!(!message.contains("SECRETPAYLOAD"), "{message}");
    // The adapter refuses a type no chat API can be sent.
    let err = adapter(openai(&mock), ChatOcrConfig::default())
        .ocr(
            document("data:image/;base64,SECRETPAYLOAD"),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    match &err {
        ProviderError::UnsupportedInput { provider, reason } => {
            assert_eq!(provider, "vllm");
            assert!(!reason.contains("SECRETPAYLOAD"), "{reason}");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(
        lumen_core::GatewayError::from_provider("vllm", err).code(),
        "LM-1001"
    );
    assert_eq!(
        mock.received_requests().await.expect("recording").len(),
        0,
        "refused before any upstream call"
    );
}

// ---- D6: a filtered or refused reply is an error ----

async fn reply_error(
    message: Value,
    finish_reason: &str,
) -> Result<lumen_core::OcrResponse, ProviderError> {
    let mock = MockServer::start().await;
    let body = json!({
        "id": "chatcmpl-1",
        "object": "chat.completion",
        "created": 1,
        "model": "gpt-x",
        "choices": [{ "index": 0, "message": message, "finish_reason": finish_reason }]
    });
    mount_chat(&mock, body).await;
    adapter(openai(&mock), ChatOcrConfig::default())
        .ocr(image(), CancellationToken::new())
        .await
}

#[tokio::test]
async fn a_filtered_or_refused_reply_is_content_filtered() {
    for (message, finish_reason) in [
        (
            json!({ "role": "assistant", "content": null }),
            "content_filter",
        ),
        (
            json!({ "role": "assistant", "content": "partial" }),
            "content_filter",
        ),
        (json!({ "role": "assistant", "content": "" }), "refusal"),
        (
            json!({ "role": "assistant", "content": null, "refusal": "I can't help with that." }),
            "stop",
        ),
    ] {
        let err = reply_error(message.clone(), finish_reason)
            .await
            .unwrap_err();
        assert!(
            matches!(err, ProviderError::ContentFiltered { ref provider, .. } if provider == "vllm"),
            "{message} {finish_reason}: {err:?}"
        );
        assert_eq!(
            lumen_core::GatewayError::from_provider("vllm", err).code(),
            "LM-2013"
        );
    }
    // An empty reply that stopped normally is an empty page, and so is a
    // null `refusal`.
    for message in [
        json!({ "role": "assistant", "content": "" }),
        json!({ "role": "assistant", "content": "", "refusal": null }),
    ] {
        let resp = reply_error(message, "stop").await.expect("an empty page");
        assert_eq!(resp.pages[0].markdown, "");
    }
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
    assert!(sent.get("temperature").is_none(), "no temperature: {sent}");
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
        ..ChatOcrConfig::default()
    };
    let shown = format!("{config:?}");
    assert!(!shown.contains("SECRET"), "{shown}");
}

/// ADR 030: a filtered reply was answered and billed, so the usage it carries
/// is reported although the client gets an error.
#[tokio::test]
async fn a_filtered_reply_reports_the_usage_it_carries() {
    use lumen_core::attempt::{scope, Attempt, Spent, Unfinished};
    let mock = MockServer::start().await;
    let usage = json!({ "prompt_tokens": 25_000, "completion_tokens": 3, "total_tokens": 25_003 });
    mount_chat(&mock, completion(&json!(""), "content_filter", Some(usage))).await;
    let attempt = std::sync::Arc::new(Attempt::default());
    let ocr = adapter(openai(&mock), ChatOcrConfig::default());
    let error = scope(
        std::sync::Arc::clone(&attempt),
        ocr.ocr(image(), CancellationToken::new()),
    )
    .await
    .expect_err("filtered");
    assert_eq!(
        attempt.unfinished(Some(&error)),
        Unfinished::Calls(Spent {
            tokens_in: 25_000,
            tokens_out: 3,
            ..Spent::default()
        })
    );
}
