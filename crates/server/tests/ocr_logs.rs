//! Log hygiene for `POST /v1/ocr` (ADR 027, D6, D13 and D15): an upstream
//! error message that quotes the document's signed URL or its `data:` URI
//! is logged cut before it, nothing of the document reaches the client, a
//! chat-backed model's `ocr_prompt` and returned text are never logged, and
//! a native upstream's refusal of the document is logged at `warn` with the
//! provider and the status even when its body is not JSON.
//!
//! Which assertions guard the cut itself: the absence of `data:image/png`
//! and of the document's host (`docs.example.com`) and signed query. The
//! long base64 token (`iVBORw0KGgo...`) is masked by `redact_secrets`
//! whatever the cut does, so its absence alone proves nothing about it.
//!
//! Log capture uses a thread-local subscriber, and tracing caches per
//! callsite whether anyone listens: two tests of one binary logging at once
//! race on that cache. So this binary holds a single test, which runs each
//! scenario in turn.

mod common;

use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use lumen_providers::{http, Registry};
use lumen_server::config::Config;
use lumen_server::pricing::CostTable;
use serde_json::{json, Value};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const LIMIT: usize = 10 * 1024 * 1024;
const PROVIDER_KEY: &str = "sk-test-xxx-ocr-logs";

const PNG_DATA_URI: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";

fn image() -> Value {
    json!({ "type": "image_url", "image_url": PNG_DATA_URI })
}

/// Boot the gateway (no auth) on `config`, with every provider keyed with
/// [`PROVIDER_KEY`].
async fn boot(config: &str) -> String {
    let cfg = Config::load_text(config, "test").expect("config loads");
    let mut specs = cfg.provider_specs();
    for spec in &mut specs {
        spec.api_key = Some(PROVIDER_KEY.to_owned());
    }
    let registry = Arc::new(
        Registry::build(specs, http::build_client(), Duration::from_secs(300))
            .expect("registry builds"),
    );
    let state = common::base_state(registry).with_pricing(CostTable::from_config(&cfg));
    common::spawn_state(state, LIMIT).await
}

async fn post(base: &str, body: &Value) -> reqwest::Response {
    reqwest::Client::new()
        .post(format!("{base}/v1/ocr"))
        .json(body)
        .send()
        .await
        .expect("send")
}

fn mistral_config(upstream: &str) -> String {
    format!(
        r#"
        [[providers]]
        name = "mistral-a"
        kind = "mistral"
        base_url = "{upstream}/v1"
        api_key_env = "LUMEN_TEST_OCR_LOGS_KEY_UNUSED"
        [[providers.models]]
        id = "mistral-a/ocr"
        upstream_id = "mistral-ocr-a"
        capabilities = ["ocr"]
        "#
    )
}

async fn mount(upstream: &MockServer, route: &str, status: u16, body: Value) {
    Mock::given(method("POST"))
        .and(path(route))
        .respond_with(ResponseTemplate::new(status).set_body_json(body))
        .mount(upstream)
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn ocr_logs_never_carry_the_document_its_url_or_its_text() {
    an_upstream_400_quoting_the_document_url_or_data_uri_never_logs_it().await;
    a_chat_backed_model_never_logs_its_prompt_the_image_or_the_text().await;
    a_native_refusal_with_a_non_json_body_is_logged_at_warn().await;
}

/// D15: a native upstream's 413 HTML page (an nginx limit) carries no
/// message to log, yet the refusal is logged at `warn`, naming the provider
/// and the status, and nothing else of the answer.
async fn a_native_refusal_with_a_non_json_body_is_logged_at_warn() {
    let (buffer, _guard) = capture_logs();
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/ocr"))
        .respond_with(
            ResponseTemplate::new(413)
                .set_body_string(
                    "<html><body>413 Request Entity Too Large SENTINEL-HTML</body></html>",
                )
                .insert_header("content-type", "text/html"),
        )
        .mount(&upstream)
        .await;
    let base = boot(&mistral_config(&upstream.uri())).await;
    let resp = post(
        &base,
        &json!({ "model": "mistral-a/ocr", "document": image() }),
    )
    .await;
    assert_eq!(resp.status(), 400);
    let body = resp.text().await.expect("body");
    assert!(body.contains("LM-1001"), "{body}");

    let logs = String::from_utf8(buffer.lock().expect("log buffer").clone()).expect("utf-8");
    let line = logs
        .lines()
        .find(|line| line.contains("refused the document"))
        .unwrap_or_else(|| panic!("no refusal line:\n{logs}"));
    assert!(line.contains("WARN"), "{line}");
    assert!(line.contains("mistral-a"), "{line}");
    assert!(line.contains("413"), "{line}");
    assert!(
        !logs.contains("SENTINEL-HTML"),
        "upstream body logged:\n{logs}"
    );
    assert!(!logs.contains(PROVIDER_KEY), "provider key logged:\n{logs}");
}

const OCR_PROMPT: &str = "SENTINEL-OCR-PROMPT read the page";
const PAGE_TEXT: &str = "SENTINEL-PAGE-TEXT 4c1d";

fn chat_config(upstream: &str) -> String {
    format!(
        r#"
        [[providers]]
        name = "vllm"
        kind = "openai"
        base_url = "{upstream}/v1"
        api_key_env = "LUMEN_TEST_OCR_LOGS_KEY_UNUSED"
        [[providers.models]]
        id = "vllm/ocr"
        upstream_id = "olmocr"
        capabilities = ["chat", "ocr"]
        ocr_prompt = "{OCR_PROMPT}"
        "#
    )
}

/// A chat-backed model (D6): a served page and an upstream 400 quoting the
/// image's `data:` URI. Neither the prompt, the image, the text nor the key
/// reaches the logs; the 400's own message does, cut before the URI. The
/// 400 keeps its chat class (502 `LM-3003`, D15 does not cover the model).
async fn a_chat_backed_model_never_logs_its_prompt_the_image_or_the_text() {
    let (buffer, _guard) = capture_logs();
    let data_prefix = &PNG_DATA_URI[..60];

    let served = MockServer::start().await;
    mount(
        &served,
        "/v1/chat/completions",
        200,
        json!({
            "id": "c", "object": "chat.completion", "created": 1, "model": "olmocr",
            "choices": [{ "index": 0, "message": { "role": "assistant", "content": PAGE_TEXT }, "finish_reason": "stop" }],
            "usage": { "prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15 }
        }),
    )
    .await;
    let base = boot(&chat_config(&served.uri())).await;
    let resp = post(&base, &json!({ "model": "vllm/ocr", "document": image() })).await;
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.expect("json");
    assert_eq!(body["pages"][0]["markdown"], PAGE_TEXT);

    let refused = MockServer::start().await;
    mount(
        &refused,
        "/v1/chat/completions",
        400,
        json!({ "error": { "message": format!("Invalid image in message: {data_prefix}"), "type": "invalid_request_error" } }),
    )
    .await;
    let base = boot(&chat_config(&refused.uri())).await;
    let resp = post(&base, &json!({ "model": "vllm/ocr", "document": image() })).await;
    assert_eq!(resp.status(), 502);
    let text = resp.text().await.expect("body");
    assert!(text.contains("LM-3003"), "{text}");
    assert!(!text.contains("iVBORw0KGgo"), "{text}");
    assert!(!text.contains("SENTINEL"), "{text}");

    let logs = String::from_utf8(buffer.lock().expect("log buffer").clone()).expect("utf-8");
    assert!(
        logs.contains("Invalid image in message"),
        "the upstream message is still logged:\n{logs}"
    );
    assert!(
        !logs.contains("SENTINEL"),
        "prompt or page text logged:\n{logs}"
    );
    assert!(!logs.contains("iVBORw0KGgo"), "image logged:\n{logs}");
    assert!(!logs.contains("data:image/png"), "data URI logged:\n{logs}");
    assert!(!logs.contains(PROVIDER_KEY), "provider key logged:\n{logs}");
}

#[derive(Clone)]
struct BufMakeWriter(Arc<Mutex<Vec<u8>>>);

struct BufGuard(Arc<Mutex<Vec<u8>>>);

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for BufMakeWriter {
    type Writer = BufGuard;
    fn make_writer(&'a self) -> Self::Writer {
        BufGuard(self.0.clone())
    }
}

impl Write for BufGuard {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .expect("log buffer poisoned")
            .extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Capture the gateway's DEBUG+ events on this thread (single-threaded
/// runtime: the server task logs through this subscriber).
fn capture_logs() -> (Arc<Mutex<Vec<u8>>>, tracing::subscriber::DefaultGuard) {
    let buffer = Arc::new(Mutex::new(Vec::new()));
    let subscriber = tracing_subscriber::fmt()
        .with_writer(BufMakeWriter(buffer.clone()))
        .with_ansi(false)
        .with_env_filter(tracing_subscriber::EnvFilter::new(
            "debug,hyper=off,hyper_util=off,h2=off,reqwest=off,wiremock=off,tower=off",
        ))
        .finish();
    let guard = tracing::subscriber::set_default(subscriber);
    // Another test of this binary may have hit a callsite first, with no
    // subscriber interested: recompute so this one sees every event.
    tracing::callsite::rebuild_interest_cache();
    (buffer, guard)
}

/// An upstream 400 whose message quotes the request's signed
/// `document_url`, then one quoting the first characters of a `data:` URI:
/// the client gets neither, and the logged message is cut before them.
async fn an_upstream_400_quoting_the_document_url_or_data_uri_never_logs_it() {
    const SIGNED_URL: &str =
        "https://docs.example.com/private/scan.pdf?X-Amz-Signature=SIGNED-URL-SECRET-5d1e";
    // The first characters of the inline document, as a validator quotes it.
    let data_prefix = &PNG_DATA_URI[..60];
    let (buffer, _guard) = capture_logs();
    for (document, message) in [
        (
            json!({ "type": "document_url", "document_url": SIGNED_URL }),
            format!("Could not download document from {SIGNED_URL}: 403 Forbidden"),
        ),
        (
            image(),
            format!("Invalid image_url: '{data_prefix}...' is not a supported image"),
        ),
    ] {
        let upstream = MockServer::start().await;
        mount(
            &upstream,
            "/v1/ocr",
            400,
            json!({ "object": "error", "message": message, "type": "invalid_request_error" }),
        )
        .await;
        let base = boot(&mistral_config(&upstream.uri())).await;
        let resp = post(
            &base,
            &json!({ "model": "mistral-a/ocr", "document": document }),
        )
        .await;
        assert_eq!(resp.status(), 400);
        let body = resp.text().await.expect("body");
        assert!(!body.contains("SIGNED-URL-SECRET"), "{body}");
        assert!(!body.contains("iVBORw0KGgo"), "{body}");
    }

    let logs = String::from_utf8(buffer.lock().expect("log buffer").clone()).expect("utf-8");
    // The upstream's message was logged for the operator, cut at the URL.
    // The host, signed query and `data:image/png` assertions below guard the
    // cut; the base64 one is also covered by `redact_secrets`.
    assert!(
        logs.contains("Could not download document from"),
        "the upstream message is still logged:\n{logs}"
    );
    assert!(
        !logs.contains("SIGNED-URL-SECRET"),
        "document URL logged:\n{logs}"
    );
    assert!(
        !logs.contains("docs.example.com"),
        "document host logged:\n{logs}"
    );
    assert!(
        !logs.contains("iVBORw0KGgo"),
        "document bytes logged:\n{logs}"
    );
    assert!(!logs.contains("data:image/png"), "data URI logged:\n{logs}");
    assert!(!logs.contains(PROVIDER_KEY), "provider key logged:\n{logs}");
}
