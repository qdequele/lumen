//! End-to-end HTTP tests for chat-backed OCR (ADR 027, D6, D7, D12):
//! `POST /v1/ocr` on a model of a kind served through its chat route. The
//! happy path through an `openai`-kind model listing both `chat` and `ocr`,
//! what such a model refuses before any upstream call (a PDF; a remote URL
//! for a kind that takes none), fallback skips across a virtual model whose
//! first target is native Mistral OCR, token billing, the model list, and
//! the config rules of `ocr_prompt` and `ocr_max_tokens`.
//!
//! Every provider and model is declared through the TOML config contract.
//! The upstreams are wiremock servers.

mod common;

use std::sync::Arc;
use std::time::Duration;

use lumen_auth::crypto::MasterKey;
use lumen_auth::key::hash_key;
use lumen_auth::state::AuthState;
use lumen_auth::store::{KeyStore, NewKey};
use lumen_auth::usage::{spawn_usage_writer, UsageWriterConfig};
use lumen_providers::{http, Registry};
use lumen_server::auth::AuthRuntime;
use lumen_server::config::Config;
use lumen_server::pricing::CostTable;
use lumen_server::resilience::ResilienceRuntime;
use serde_json::{json, Value};
use sqlx::Row;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const LIMIT: usize = 10 * 1024 * 1024;
const PROVIDER_KEY: &str = "sk-test-xxx-ocr-chat";
const OCR_PROMPT: &str = "Below is the image of one page. Return its plain text as Markdown.";

const PNG_DATA_URI: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";
const PDF_DATA_URI: &str =
    "data:application/pdf;base64,JVBERi0xLjcKJcOkw7zDtsOfCjEgMCBvYmoKPDw+PgplbmRvYmoK";
const REMOTE_IMAGE: &str = "https://images.example.com/scans/page-1.png";

/// Upstreams: an OpenAI-format host behind kind `openai` (vLLM), one behind
/// kind `vllm`, a Gemini host and Mistral.
struct Upstreams {
    vllm: MockServer,
    selfhost: MockServer,
    google: MockServer,
    mistral: MockServer,
}

impl Upstreams {
    async fn start() -> Self {
        Self {
            vllm: MockServer::start().await,
            selfhost: MockServer::start().await,
            google: MockServer::start().await,
            mistral: MockServer::start().await,
        }
    }
}

fn config_text(u: &Upstreams) -> String {
    format!(
        r#"
        [[providers]]
        name = "vllm"
        kind = "openai"
        base_url = "{vllm}/v1"
        api_key_env = "LUMEN_TEST_OCR_CHAT_KEY_UNUSED"
        [[providers.models]]
        id = "vllm/olmocr"
        upstream_id = "allenai/olmOCR-2-7B"
        capabilities = ["chat", "ocr"]
        modalities = ["text", "image"]
        ocr_prompt = "{OCR_PROMPT}"
        ocr_max_tokens = 4096
        cost_per_1m_input = 1.0
        cost_per_1m_output = 2.0

        [[providers]]
        name = "selfhost"
        kind = "vllm"
        base_url = "{selfhost}/v1"
        api_key_env = "LUMEN_TEST_OCR_CHAT_KEY_UNUSED"
        [[providers.models]]
        id = "selfhost/dots-ocr"
        upstream_id = "rednote-hilab/dots.ocr"
        capabilities = ["ocr"]
        modalities = ["image"]
        ocr_max_tokens = 12000
        ocr_temperature = 0.1

        [[providers]]
        name = "google"
        kind = "google"
        base_url = "{google}"
        api_key_env = "LUMEN_TEST_OCR_CHAT_KEY_UNUSED"
        [[providers.models]]
        id = "google/gemini-flash"
        upstream_id = "gemini-2.5-flash"
        capabilities = ["ocr"]
        modalities = ["image"]

        [[providers]]
        name = "mistral"
        kind = "mistral"
        base_url = "{mistral}/v1"
        api_key_env = "LUMEN_TEST_OCR_CHAT_KEY_UNUSED"
        [[providers.models]]
        id = "mistral/ocr"
        upstream_id = "mistral-ocr-latest"
        capabilities = ["ocr"]
        cost_per_page = 0.001

        [[virtual_models]]
        id = "acme/ocr"
        capability = "ocr"
        strategy = "fallback"
        targets = [{{ model = "mistral/ocr" }}, {{ model = "vllm/olmocr" }}]
        "#,
        vllm = u.vllm.uri(),
        selfhost = u.selfhost.uri(),
        google = u.google.uri(),
        mistral = u.mistral.uri(),
    )
}

struct Gateway {
    base: String,
    metered: Option<(KeyStore, String)>,
}

async fn boot(u: &Upstreams, metered: bool) -> Gateway {
    let cfg = Config::load_text(&config_text(u), "test").expect("config loads");
    let mut specs = cfg.provider_specs();
    for spec in &mut specs {
        spec.api_key = Some(PROVIDER_KEY.to_owned());
    }
    let registry = Arc::new(
        Registry::build(specs, http::build_client(), Duration::from_secs(300))
            .expect("registry builds"),
    );
    let state = common::base_state(registry)
        .with_pricing(CostTable::from_config(&cfg))
        .with_resilience(Arc::new(ResilienceRuntime::from_config(&cfg, None)));
    if !metered {
        return Gateway {
            base: common::spawn_state(state, LIMIT).await,
            metered: None,
        };
    }
    let store = KeyStore::in_memory().await.expect("open store");
    let master = "a".repeat(64);
    let runtime = Arc::new(AuthRuntime {
        keys: AuthState::load(Vec::new(), Vec::new()),
        store: store.clone(),
        admin_token_hash: hash_key(&master),
        master: Some(MasterKey::from_env_value(&master).expect("master key")),
    });
    let (plaintext, record) = store
        .create_key(NewKey {
            name: "ocr-chat".to_owned(),
            budget_max: Some(100.0),
            ..NewKey::default()
        })
        .await
        .expect("create key");
    runtime.keys.upsert(hash_key(plaintext.reveal()), &record);
    let (logger, _writer) = spawn_usage_writer(
        store.clone(),
        UsageWriterConfig {
            capacity: 64,
            batch_max: 500,
            flush_interval: Duration::from_millis(25),
        },
    );
    Gateway {
        base: common::spawn_state(state.with_auth(runtime).with_usage(logger), LIMIT).await,
        metered: Some((store, plaintext.reveal().to_owned())),
    }
}

impl Gateway {
    async fn post(&self, body: &Value) -> reqwest::Response {
        let mut req = reqwest::Client::new()
            .post(format!("{}/v1/ocr", self.base))
            .json(body);
        if let Some((_, key)) = &self.metered {
            req = req.bearer_auth(key);
        }
        req.send().await.expect("send")
    }
}

fn chat_answer(text: &str, finish_reason: &str) -> Value {
    json!({
        "id": "chatcmpl-1",
        "object": "chat.completion",
        "created": 1,
        "model": "allenai/olmOCR-2-7B",
        "choices": [{
            "index": 0,
            "message": { "role": "assistant", "content": text },
            "finish_reason": finish_reason
        }],
        "usage": { "prompt_tokens": 1000, "completion_tokens": 500, "total_tokens": 1500 }
    })
}

async fn mount_vllm(u: &Upstreams, body: Value) {
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(&u.vllm)
        .await;
}

async fn calls(server: &MockServer) -> usize {
    server.received_requests().await.expect("recording").len()
}

fn image(url: &str) -> Value {
    json!({ "type": "image_url", "image_url": url })
}

// ---- Happy path ----

#[tokio::test]
async fn a_chat_and_ocr_model_transcribes_an_image_through_its_chat_route() {
    let u = Upstreams::start().await;
    mount_vllm(
        &u,
        chat_answer("```markdown\n# Invoice 42\n\nTotal: 12 EUR\n```", "stop"),
    )
    .await;
    let gw = boot(&u, false).await;

    let resp = gw
        .post(&json!({ "model": "vllm/olmocr", "document": image(PNG_DATA_URI) }))
        .await;
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers()
            .get("x-lumen-model-used")
            .and_then(|v| v.to_str().ok()),
        Some("vllm/olmocr")
    );
    let body: Value = resp.json().await.expect("json");
    assert_eq!(body["model"], "allenai/olmOCR-2-7B");
    assert_eq!(body["pages"][0]["index"], 0);
    assert_eq!(
        body["pages"][0]["markdown"],
        "# Invoice 42\n\nTotal: 12 EUR"
    );
    assert!(body["pages"][0].get("truncated").is_none(), "{body}");
    assert_eq!(body["usage_info"]["pages_processed"], 1);
    let usage = &body["usage"];
    assert_eq!(usage["prompt_tokens"], 1000, "{usage}");
    assert_eq!(usage["completion_tokens"], 500, "{usage}");
    assert_eq!(usage["total_tokens"], 1500, "{usage}");
    assert_eq!(usage["pages"], 1, "{usage}");
    assert!(usage.get("estimated").is_none(), "upstream usage: {usage}");

    let requests = u.vllm.received_requests().await.expect("recording");
    assert_eq!(requests.len(), 1);
    let sent: Value = serde_json::from_slice(&requests[0].body).expect("json");
    assert_eq!(sent["model"], "allenai/olmOCR-2-7B");
    // Kind `openai`: the cap is `max_completion_tokens`, and no temperature
    // is sent when the model sets none (D6, D7).
    assert_eq!(sent["max_completion_tokens"], 4096);
    assert!(sent.get("max_tokens").is_none(), "{sent}");
    assert!(sent.get("temperature").is_none(), "{sent}");
    let messages = sent["messages"].as_array().expect("messages");
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0]["role"], "user");
    assert_eq!(messages[0]["content"][0]["image_url"]["url"], PNG_DATA_URI);
    assert_eq!(messages[0]["content"][1]["text"], OCR_PROMPT);

    // The same model still serves chat.
    let chat = reqwest::Client::new()
        .post(format!("{}/v1/chat/completions", gw.base))
        .json(&json!({ "model": "vllm/olmocr", "messages": [{ "role": "user", "content": "hi" }] }))
        .send()
        .await
        .expect("send");
    assert_eq!(chat.status(), 200);
}

#[tokio::test]
async fn a_reply_at_the_token_limit_marks_the_page_truncated() {
    let u = Upstreams::start().await;
    mount_vllm(&u, chat_answer("# Cut short", "length")).await;
    let gw = boot(&u, false).await;
    let resp = gw
        .post(&json!({ "model": "vllm/olmocr", "document": image(PNG_DATA_URI) }))
        .await;
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.expect("json");
    assert_eq!(body["pages"][0]["truncated"], true, "{body}");
}

#[tokio::test]
async fn an_openai_compatible_kind_gets_max_tokens_and_the_model_temperature() {
    let u = Upstreams::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_answer("# Page", "stop")))
        .mount(&u.selfhost)
        .await;
    let gw = boot(&u, false).await;
    let resp = gw
        .post(&json!({ "model": "selfhost/dots-ocr", "document": image(PNG_DATA_URI) }))
        .await;
    assert_eq!(resp.status(), 200);
    let requests = u.selfhost.received_requests().await.expect("recording");
    assert_eq!(requests.len(), 1);
    let sent: Value = serde_json::from_slice(&requests[0].body).expect("json");
    assert_eq!(sent["max_tokens"], 12000, "{sent}");
    assert!(sent.get("max_completion_tokens").is_none(), "{sent}");
    let temperature = sent["temperature"].as_f64().expect("temperature");
    assert!((temperature - 0.1).abs() < 1e-6, "{sent}");
}

// ---- D15 does not cover chat-backed models ----

#[tokio::test]
async fn an_upstream_400_of_a_chat_backed_model_is_a_502_naming_the_provider() {
    let u = Upstreams::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "error": {
                "message": "Unsupported parameter: 'max_tokens' is not supported with this model.",
                "type": "invalid_request_error",
                "param": "max_tokens",
                "code": "unsupported_parameter"
            }
        })))
        .mount(&u.vllm)
        .await;
    let gw = boot(&u, false).await;
    let resp = gw
        .post(&json!({ "model": "vllm/olmocr", "document": image(PNG_DATA_URI) }))
        .await;
    assert_eq!(resp.status(), 502);
    let err: Value = resp.json().await.expect("json");
    assert_eq!(err["error"]["code"], "LM-3003", "{err}");
    let message = err["error"]["message"].as_str().expect("message");
    assert!(message.contains("vllm"), "{message}");
    assert!(!message.contains("Unsupported parameter"), "{message}");
    assert_eq!(calls(&u.vllm).await, 1, "not retried on the same model");
}

#[tokio::test]
async fn a_filtered_reply_is_lm_2013_not_an_empty_page() {
    let u = Upstreams::start().await;
    mount_vllm(&u, chat_answer("", "content_filter")).await;
    let gw = boot(&u, false).await;
    let resp = gw
        .post(&json!({ "model": "vllm/olmocr", "document": image(PNG_DATA_URI) }))
        .await;
    assert_eq!(resp.status(), 400);
    let err: Value = resp.json().await.expect("json");
    assert_eq!(err["error"]["code"], "LM-2013", "{err}");
}

#[tokio::test]
async fn a_pdf_sent_as_an_image_is_lm_1001_with_no_upstream_call() {
    let u = Upstreams::start().await;
    mount_vllm(&u, chat_answer("never", "stop")).await;
    let gw = boot(&u, false).await;
    let resp = gw
        .post(&json!({ "model": "vllm/olmocr", "document": image(PDF_DATA_URI) }))
        .await;
    assert_eq!(resp.status(), 400);
    let err: Value = resp.json().await.expect("json");
    assert_eq!(err["error"]["code"], "LM-1001", "{err}");
    let message = err["error"]["message"].as_str().expect("message");
    assert!(message.contains("application/pdf"), "{message}");
    assert_eq!(calls(&u.vllm).await, 0);
}

// ---- Refused before any upstream call ----

#[tokio::test]
async fn a_pdf_to_an_image_only_model_is_lm_1001_with_no_upstream_call() {
    let u = Upstreams::start().await;
    mount_vllm(&u, chat_answer("never", "stop")).await;
    let gw = boot(&u, false).await;
    let resp = gw
        .post(&json!({
            "model": "vllm/olmocr",
            "document": { "type": "document_url", "document_url": PDF_DATA_URI }
        }))
        .await;
    assert_eq!(resp.status(), 400);
    let err: Value = resp.json().await.expect("json");
    assert_eq!(err["error"]["code"], "LM-1001", "{err}");
    let message = err["error"]["message"].as_str().expect("message");
    assert!(message.contains("vllm/olmocr"), "{message}");
    assert!(message.contains("images only"), "{message}");
    assert_eq!(calls(&u.vllm).await, 0);
}

#[tokio::test]
async fn a_remote_image_url_is_refused_for_gemini_and_forwarded_for_openai() {
    let u = Upstreams::start().await;
    mount_vllm(&u, chat_answer("remote page", "stop")).await;
    let gw = boot(&u, false).await;

    let resp = gw
        .post(&json!({ "model": "google/gemini-flash", "document": image(REMOTE_IMAGE) }))
        .await;
    assert_eq!(resp.status(), 400);
    let err: Value = resp.json().await.expect("json");
    assert_eq!(err["error"]["code"], "LM-2004", "{err}");
    assert_eq!(calls(&u.google).await, 0);

    let resp = gw
        .post(&json!({ "model": "vllm/olmocr", "document": image(REMOTE_IMAGE) }))
        .await;
    assert_eq!(resp.status(), 200);
    let sent: Value =
        serde_json::from_slice(&u.vllm.received_requests().await.expect("recording")[0].body)
            .expect("json");
    assert_eq!(
        sent["messages"][0]["content"][0]["image_url"]["url"], REMOTE_IMAGE,
        "the URL is the upstream's to fetch"
    );
}

// ---- D12: fallback skips ----

#[tokio::test]
async fn a_pdf_skips_the_chat_backed_fallback_and_answers_mistrals_error() {
    let u = Upstreams::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/ocr"))
        .respond_with(ResponseTemplate::new(500).set_body_json(json!({ "message": "boom" })))
        .mount(&u.mistral)
        .await;
    mount_vllm(&u, chat_answer("never", "stop")).await;
    let gw = boot(&u, false).await;

    let resp = gw
        .post(&json!({
            "model": "acme/ocr",
            "document": { "type": "document_url", "document_url": PDF_DATA_URI }
        }))
        .await;
    assert_eq!(resp.status(), 502);
    let err: Value = resp.json().await.expect("json");
    assert_eq!(err["error"]["code"], "LM-3003", "{err}");
    assert!(err.to_string().contains("mistral"), "{err}");
    assert_eq!(calls(&u.mistral).await, 1);
    assert_eq!(calls(&u.vllm).await, 0, "the image-only target is skipped");
}

#[tokio::test]
async fn an_image_falls_over_from_mistral_to_the_chat_backed_model() {
    let u = Upstreams::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/ocr"))
        .respond_with(ResponseTemplate::new(500).set_body_json(json!({ "message": "boom" })))
        .mount(&u.mistral)
        .await;
    mount_vllm(&u, chat_answer("# From the chat model", "stop")).await;
    let gw = boot(&u, false).await;

    let resp = gw
        .post(&json!({ "model": "acme/ocr", "document": image(PNG_DATA_URI) }))
        .await;
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers()
            .get("x-lumen-model-used")
            .and_then(|v| v.to_str().ok()),
        Some("vllm/olmocr")
    );
    let body: Value = resp.json().await.expect("json");
    assert_eq!(body["pages"][0]["markdown"], "# From the chat model");
    assert_eq!(calls(&u.mistral).await, 1);
    assert_eq!(calls(&u.vllm).await, 1);
}

// ---- Accounting (B4) ----

#[tokio::test]
async fn a_chat_backed_model_with_token_prices_is_billed_by_tokens_not_estimated() {
    let u = Upstreams::start().await;
    mount_vllm(&u, chat_answer("# Page", "stop")).await;
    let gw = boot(&u, true).await;
    let resp = gw
        .post(&json!({ "model": "vllm/olmocr", "document": image(PNG_DATA_URI) }))
        .await;
    assert_eq!(resp.status(), 200);

    let (store, _) = gw.metered.as_ref().expect("metered");
    for _ in 0..200 {
        if store.count_usage().await.expect("count") >= 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let row = sqlx::query(
        "SELECT model, capability, tokens_in, tokens_out, estimated, cost FROM usage_log",
    )
    .fetch_one(store.pool())
    .await
    .expect("one usage row");
    let model: String = row.get("model");
    let capability: String = row.get("capability");
    let tokens_in: i64 = row.get("tokens_in");
    let tokens_out: i64 = row.get("tokens_out");
    let estimated: i64 = row.get("estimated");
    let cost: f64 = row.get("cost");
    assert_eq!(model, "vllm/olmocr");
    assert_eq!(capability, "ocr");
    assert_eq!((tokens_in, tokens_out), (1000, 500));
    assert_eq!(estimated, 0, "the upstream reported both counts");
    // 1000 in at $1/M + 500 out at $2/M; no page price.
    assert!((cost - 0.002).abs() < 1e-12, "cost {cost}");
}

// ---- Model list ----

#[tokio::test]
async fn the_models_list_shows_chat_and_ocr() {
    let u = Upstreams::start().await;
    let gw = boot(&u, false).await;
    let body: Value = reqwest::Client::new()
        .get(format!("{}/v1/models", gw.base))
        .send()
        .await
        .expect("send")
        .json()
        .await
        .expect("json");
    let model = body["data"]
        .as_array()
        .expect("data")
        .iter()
        .find(|m| m["id"] == "vllm/olmocr")
        .expect("listed");
    assert_eq!(model["capabilities"], json!(["chat", "ocr"]));
}

// ---- Config rules ----

fn one_model(kind: &str, model_fields: &str) -> String {
    format!(
        r#"
        [[providers]]
        name = "p"
        kind = "{kind}"
        base_url = "http://127.0.0.1:9/v1"
        [[providers.models]]
        id = "p/m"
        {model_fields}
        "#
    )
}

#[test]
fn config_refuses_bad_ocr_prompts_and_token_caps_without_quoting_the_prompt() {
    let oversized = format!("SENTINEL{}", "x".repeat(32 * 1024));
    let cases = [
        (
            "blank prompt",
            one_model(
                "openai",
                r#"capabilities = ["ocr"]
        ocr_prompt = "   ""#,
            ),
        ),
        (
            "oversized prompt",
            one_model(
                "openai",
                &format!(
                    r#"capabilities = ["ocr"]
        ocr_prompt = "{oversized}""#
                ),
            ),
        ),
        (
            "zero tokens",
            one_model(
                "openai",
                r#"capabilities = ["ocr"]
        ocr_max_tokens = 0"#,
            ),
        ),
        (
            "prompt on a chat-only model",
            one_model(
                "openai",
                r#"capabilities = ["chat"]
        ocr_prompt = "SENTINEL prompt""#,
            ),
        ),
        (
            "tokens on a chat-only model",
            one_model(
                "openai",
                r#"capabilities = ["chat"]
        ocr_max_tokens = 100"#,
            ),
        ),
        (
            "prompt on native mistral",
            one_model(
                "mistral",
                r#"capabilities = ["ocr"]
        ocr_prompt = "SENTINEL prompt""#,
            ),
        ),
    ];
    for (case, text) in cases {
        let err = Config::load_text(&text, "test")
            .err()
            .unwrap_or_else(|| panic!("{case}: accepted"))
            .to_string();
        assert!(err.contains("ocr_"), "{case}: {err}");
        assert!(err.contains("p/m"), "{case}: {err}");
        assert!(!err.contains("SENTINEL"), "{case}: {err}");
    }

    // Valid: a prompt and a cap on a chat-backed OCR model; the prompt never
    // shows in the config's Debug.
    let ok = Config::load_text(
        &one_model(
            "openai",
            r#"capabilities = ["chat", "ocr"]
        ocr_prompt = "SENTINEL valid prompt"
        ocr_max_tokens = 1"#,
        ),
        "test",
    )
    .expect("valid");
    assert!(!format!("{ok:?}").contains("SENTINEL"));
}

/// D6, D7: a kind with no chat route refuses the OCR prompt fields as a
/// native OCR kind does, and the bounds themselves load.
#[test]
fn config_refuses_ocr_prompt_fields_on_kinds_without_chat_and_takes_the_bounds() {
    // The bounds of the cap and the temperature, and the temperature on a
    // model that sends no prompt.
    for (case, kind, field) in [
        ("tokens over the bound", "openai", "ocr_max_tokens = 65537"),
        ("negative temperature", "openai", "ocr_temperature = -0.1"),
        ("temperature over 2", "openai", "ocr_temperature = 2.5"),
        ("temperature not finite", "openai", "ocr_temperature = nan"),
        (
            "temperature on native mistral",
            "mistral",
            "ocr_temperature = 0.1",
        ),
    ] {
        let text = one_model(kind, &format!("capabilities = [\"ocr\"]\n        {field}"));
        let err = Config::load_text(&text, "test")
            .err()
            .unwrap_or_else(|| panic!("{case}: accepted"))
            .to_string();
        assert!(err.contains("ocr_"), "{case}: {err}");
        assert!(err.contains("p/m"), "{case}: {err}");
    }
    let chat_only = one_model(
        "openai",
        "capabilities = [\"chat\"]\n        ocr_temperature = 0.1",
    );
    let err = Config::load_text(&chat_only, "test")
        .expect_err("temperature on a chat-only model")
        .to_string();
    assert!(err.contains("ocr_temperature"), "{err}");

    // A kind with no chat route (and so no chat-backed OCR) refuses every
    // OCR prompt field, as a native OCR kind does.
    for kind in ["jina", "tei", "voyage", "textract", "document_ai"] {
        for field in [
            "ocr_prompt = \"SENTINEL prompt\"",
            "ocr_max_tokens = 100",
            "ocr_temperature = 0.1",
        ] {
            let text = one_model(kind, &format!("capabilities = [\"ocr\"]\n        {field}"));
            let err = Config::load_text(&text, "test")
                .err()
                .unwrap_or_else(|| panic!("{kind} {field}: accepted"))
                .to_string();
            assert!(err.contains("ocr_"), "{kind} {field}: {err}");
            assert!(!err.contains("SENTINEL"), "{kind} {field}: {err}");
        }
    }

    // Valid: the bounds themselves.
    for fields in [
        "ocr_max_tokens = 65536\n        ocr_temperature = 2.0",
        "ocr_max_tokens = 1\n        ocr_temperature = 0.0",
    ] {
        Config::load_text(
            &one_model(
                "vllm",
                &format!("capabilities = [\"ocr\"]\n        {fields}"),
            ),
            "test",
        )
        .unwrap_or_else(|e| panic!("{fields}: {e}"));
    }
}
