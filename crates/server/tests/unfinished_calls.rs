//! ADR 030, end to end: what a request that did not finish costs. A sent call
//! whose outcome is unknown settles an estimate, a refused one nothing, a
//! split one what it completed, and a shutdown settles what it cuts. The
//! upstream is wiremock (or a raw socket for endless streams) behind a
//! gateway with keys, budgets and a usage log.

mod common;

use std::sync::Arc;
use std::time::Duration;

use figment::providers::{Format, Toml};
use figment::Figment;
use futures::StreamExt;
use lumen_auth::key::hash_key;
use lumen_auth::state::{AuthState, KeyEntry};
use lumen_auth::store::{KeyStore, NewKey};
use lumen_auth::usage::{spawn_usage_writer, UsageWriterConfig};
use lumen_providers::{http, Registry};
use lumen_server::auth::AuthRuntime;
use lumen_server::config::Config;
use lumen_server::lifecycle::settle_open_accounting;
use lumen_server::pricing::CostTable;
use lumen_server::resilience::ResilienceRuntime;
use lumen_server::{AppState, StreamGuards};
use lumen_telemetry::{LatencyMetrics, Metrics, TokenMetrics};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use wiremock::matchers::{body_string_contains, method};
use wiremock::{Mock, MockServer, ResponseTemplate};

const LIMIT: usize = 10 * 1024 * 1024;
/// $1 in micro-USD: the test prices are $1 per token, image and page.
const DOLLAR: i64 = 1_000_000;

struct Gateway {
    state: AppState,
    runtime: Arc<AuthRuntime>,
    store: KeyStore,
    key: String,
    entry: Arc<KeyEntry>,
    client: reqwest::Client,
}

/// Two OpenAI-style providers, `main` and `backup`, at the given addresses.
fn config(main: &str, backup: &str, total_ms: u64, first_token_ms: u64) -> Config {
    Figment::new()
        .merge(Toml::string(&format!(
            r#"
            [server]
            first_token_timeout_ms = {first_token_ms}
            [resilience]
            total_timeout_ms = {total_ms}
            retry_max_attempts = 3
            retry_base_ms = 1

            [[providers]]
            name = "main"
            kind = "openai"
            base_url = "{main}"
            [[providers.models]]
            id = "main/chat"
            upstream_id = "chat"
            capabilities = ["chat"]
            cost_per_1m_input = 1000000.0
            cost_per_1m_output = 1000000.0
            [[providers.models]]
            id = "main/embed"
            upstream_id = "embed"
            capabilities = ["embed"]
            cost_per_1m_input = 1000000.0
            [[providers.models]]
            id = "main/image"
            upstream_id = "gpt-image-1"
            capabilities = ["image_generation"]
            cost_per_image = 1.0
            [[providers.models]]
            id = "main/sized"
            upstream_id = "gpt-image-1"
            capabilities = ["image_generation"]
            cost_per_1m_input = 1000000.0
            cost_per_1m_image_input = 3000000.0
            cost_per_image = 1.0
            cost_per_image_by_size = {{ "1024x1536" = 4.0 }}
            [[providers.models]]
            id = "main/decide"
            upstream_id = "gpt-6-luna"
            capabilities = ["decisions"]
            cost_per_1m_input = 1000000.0
            cost_per_1m_output = 7000000.0
            cost_per_1m_decision_output = 2000000.0

            [[providers]]
            name = "gemini"
            kind = "google"
            base_url = "{main}"
            [[providers.models]]
            id = "gemini/image"
            upstream_id = "gemini-image"
            capabilities = ["image_generation"]
            cost_per_1m_input = 1000000.0
            cost_per_1m_image_input = 3000000.0
            cost_per_image = 1.0
            cost_per_image_by_size = {{ "4K" = 4.0 }}

            [[providers]]
            name = "claude"
            kind = "anthropic"
            base_url = "{main}"
            [[providers.models]]
            id = "claude/chat"
            upstream_id = "claude"
            capabilities = ["chat"]
            cost_per_1m_input = 1000000.0
            cost_per_1m_output = 1000000.0

            [[providers]]
            name = "backup"
            kind = "openai"
            base_url = "{backup}"
            [[providers.models]]
            id = "backup/chat"
            upstream_id = "chat"
            capabilities = ["chat"]
            cost_per_1m_input = 2000000.0
            cost_per_1m_output = 2000000.0

            [[virtual_models]]
            id = "team/chat"
            capability = "chat"
            strategy = "fallback"
            targets = [{{ model = "main/chat" }}, {{ model = "backup/chat" }}]
            "#
        )))
        .extract()
        .expect("valid config")
}

/// A gateway whose `main` and `backup` providers are at the given addresses.
/// `total_ms` bounds a request, `first_token_ms` one attempt of a primary.
async fn gateway(main: &str, backup: &str, total_ms: u64, first_token_ms: u64) -> Gateway {
    let config = config(main, backup, total_ms, first_token_ms);
    let mut specs = config.provider_specs();
    for spec in &mut specs {
        spec.api_key = Some("sk-test-xxx".to_owned());
    }
    let registry = Registry::build(specs, http::build_client(), Duration::from_secs(300))
        .expect("registry builds");

    let store = KeyStore::in_memory().await.expect("open store");
    let runtime = Arc::new(AuthRuntime {
        keys: AuthState::load(Vec::new(), Vec::new()),
        store: store.clone(),
        admin_token_hash: hash_key(&"a".repeat(64)),
        master: None,
    });
    let (plaintext, record) = store
        .create_key(NewKey {
            name: "k".to_owned(),
            group_id: None,
            budget_max: Some(1_000_000.0),
            rpm_limit: None,
            tpm_limit: None,
            expires_at: None,
            external_ref: None,
        })
        .await
        .expect("create key");
    let key = plaintext.reveal().to_owned();
    runtime.keys.upsert(hash_key(&key), &record);
    let entry = runtime
        .keys
        .authenticate(&key, lumen_server::auth::now_unix())
        .expect("key");

    let (logger, _writer) = spawn_usage_writer(
        store.clone(),
        UsageWriterConfig {
            capacity: 64,
            batch_max: 500,
            flush_interval: Duration::from_millis(10),
        },
    );
    let metrics = Metrics::new();
    let tokens = TokenMetrics::register(&metrics, &[]).expect("token metrics");
    let latency = LatencyMetrics::register(&metrics).expect("latency metrics");
    let state = AppState::new(metrics, Arc::new(registry), tokens, latency)
        .with_pricing(CostTable::from_config(&config))
        .with_resilience(Arc::new(ResilienceRuntime::from_config(&config, None)))
        .with_guards(StreamGuards {
            first_token_timeout: Duration::from_millis(first_token_ms),
            heartbeat_interval: Duration::from_secs(60),
            idle_timeout: Duration::from_secs(300),
        })
        .with_auth(Arc::clone(&runtime))
        .with_max_embedding_inputs(4096)
        .with_usage(logger);
    Gateway {
        state,
        runtime,
        store,
        key,
        entry,
        client: reqwest::Client::new(),
    }
}

/// One `usage_log` row: model used, tokens in and out, estimated, cost, status.
type Row = (String, i64, i64, bool, f64, i64);

impl Gateway {
    async fn spawn(&self) -> String {
        common::spawn_state(self.state.clone(), LIMIT).await
    }

    fn post(&self, base: &str, route: &str, body: &Value) -> reqwest::RequestBuilder {
        self.client
            .post(format!("{base}{route}"))
            .bearer_auth(&self.key)
            .json(body)
    }

    /// The usage rows once there are `expected` of them, oldest first.
    async fn rows(&self, expected: i64) -> Vec<Row> {
        for _ in 0..400 {
            if self.store.count_usage().await.expect("count") >= expected {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let rows = self.stored_rows().await;
        assert_eq!(i64::try_from(rows.len()), Ok(expected), "{rows:?}");
        rows
    }

    async fn stored_rows(&self) -> Vec<Row> {
        sqlx::query_as(
            "SELECT model_used, tokens_in, tokens_out, estimated, cost, status \
             FROM usage_log ORDER BY id",
        )
        .fetch_all(self.store.pool())
        .await
        .expect("rows")
    }

    /// Wait until no request holds an open accounting record.
    async fn settled(&self) {
        assert!(settle_open_accounting(&self.state.open_accounting, Duration::from_secs(5)).await);
        self.state.open_accounting.reopen();
    }
}

fn chat(model: &str) -> Value {
    // "hello!!!" is 2 tokens, plus 4 for the message.
    json!({ "model": model, "messages": [{ "role": "user", "content": "hello!!!" }], "max_tokens": 50 })
}

const CHAT_INPUT: i64 = 6;

fn silent() -> ResponseTemplate {
    ResponseTemplate::new(200)
        .set_body_json(json!({}))
        .set_delay(Duration::from_secs(30))
}

async fn mock(response: ResponseTemplate) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(response)
        .mount(&server)
        .await;
    server
}

async fn wait_for_calls(server: &MockServer, calls: usize) {
    for _ in 0..500 {
        if server.received_requests().await.expect("recorded").len() >= calls {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the upstream never got {calls} calls");
}

#[tokio::test]
async fn a_client_that_leaves_pays_the_input_it_sent_and_never_the_reserved_output() {
    let upstream = mock(silent()).await;
    let gw = gateway(&upstream.uri(), &upstream.uri(), 60_000, 60_000).await;
    let base = gw.spawn().await;
    let request = tokio::spawn(
        gw.post(&base, "/v1/chat/completions", &chat("main/chat"))
            .send(),
    );
    wait_for_calls(&upstream, 1).await;
    request.abort();
    let rows = gw.rows(1).await;
    assert_eq!(
        rows[0],
        ("main/chat".to_owned(), CHAT_INPUT, 0, true, 6.0, 499)
    );
    assert_eq!(gw.entry.spent_micro(), CHAT_INPUT * DOLLAR);
}

#[tokio::test]
async fn a_client_that_leaves_an_image_call_pays_the_images_it_asked_for() {
    let upstream = mock(silent()).await;
    let gw = gateway(&upstream.uri(), &upstream.uri(), 60_000, 60_000).await;
    let base = gw.spawn().await;
    let body = json!({ "model": "main/image", "prompt": "a fox", "n": 2 });
    let request = tokio::spawn(gw.post(&base, "/v1/images/generations", &body).send());
    wait_for_calls(&upstream, 1).await;
    request.abort();
    let rows = gw.rows(1).await;
    assert_eq!((rows[0].2, rows[0].3, rows[0].4), (0, true, 2.0));
    assert_eq!(gw.entry.spent_micro(), 2 * DOLLAR);
}

/// An edit of one image: 3 tokens of prompt and the gateway's flat estimate
/// of an image.
fn edit(model: &str, n: u32, size: &Value) -> Value {
    let mut body = json!({
        "model": model, "prompt": "make it blue", "n": n,
        "images": [{ "image_url": "data:image/png;base64,iVBORw0KGgo=" }]
    });
    for (name, value) in size.as_object().expect("an object") {
        body[name] = value.clone();
    }
    body
}

const EDIT_TEXT: i64 = 3;
const EDIT_IMAGE: i64 = 765;

#[tokio::test]
async fn an_unanswered_edit_costs_its_size_and_its_image_input_as_reserved() {
    let upstream = mock(silent()).await;
    let gw = gateway(&upstream.uri(), &upstream.uri(), 60_000, 60_000).await;
    let base = gw.spawn().await;
    let body = edit("main/sized", 2, &json!({ "size": "1024x1536" }));
    let request = tokio::spawn(gw.post(&base, "/v1/images/edits", &body).send());
    wait_for_calls(&upstream, 1).await;
    // Two images at $4, the text at $1 a token and the image at $3.
    let cost = 2 * 4 + EDIT_TEXT + 3 * EDIT_IMAGE;
    assert_eq!(gw.entry.spent_micro(), cost * DOLLAR);
    request.abort();
    let rows = gw.rows(1).await;
    assert_eq!((rows[0].1, rows[0].2), (EDIT_TEXT + EDIT_IMAGE, 0));
    assert_eq!(gw.entry.spent_micro(), cost * DOLLAR);
}

#[tokio::test]
async fn an_edit_made_of_several_calls_counts_its_input_in_each() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "steps": [{
                "type": "model_output",
                "content": [{ "type": "image", "mime_type": "image/png", "data": "iVBORw0KGgo=" }]
            }]
        })))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(400).set_delay(Duration::from_millis(500)))
        .mount(&upstream)
        .await;
    let gw = gateway(&upstream.uri(), &upstream.uri(), 60_000, 60_000).await;
    let base = gw.spawn().await;
    let body = edit("gemini/image", 2, &json!({ "image_size": "4K" }));
    let request = tokio::spawn(gw.post(&base, "/v1/images/edits", &body).send());
    wait_for_calls(&upstream, 2).await;
    let one = 4 + EDIT_TEXT + 3 * EDIT_IMAGE;
    assert_eq!(gw.entry.spent_micro(), 2 * one * DOLLAR);
    // One image was made, the other call was refused.
    let resp = request.await.expect("join").expect("send");
    assert_eq!(resp.status(), 502);
    let rows = gw.rows(1).await;
    assert_eq!((rows[0].1, rows[0].3), (EDIT_TEXT + EDIT_IMAGE, true));
    assert_eq!(gw.entry.spent_micro(), one * DOLLAR);
}

#[tokio::test]
async fn an_answered_edit_made_of_several_calls_prices_the_input_of_each() {
    let upstream = mock(ResponseTemplate::new(200).set_body_json(json!({
        "steps": [{
            "type": "model_output",
            "content": [{ "type": "image", "mime_type": "image/png", "data": "iVBORw0KGgo=" }]
        }],
        "usage": { "total_input_tokens": EDIT_TEXT + EDIT_IMAGE, "total_output_tokens": 9 }
    })))
    .await;
    let gw = gateway(&upstream.uri(), &upstream.uri(), 60_000, 60_000).await;
    let base = gw.spawn().await;
    let body = edit("gemini/image", 2, &json!({ "image_size": "4K" }));
    let resp = gw.post(&base, "/v1/images/edits", &body).send().await;
    assert_eq!(resp.expect("send").status(), 200);
    gw.rows(1).await;
    let one = 4 + EDIT_TEXT + 3 * EDIT_IMAGE;
    assert_eq!(gw.entry.spent_micro(), 2 * one * DOLLAR);
}

#[tokio::test]
async fn a_priced_decision_output_is_reserved_and_never_charged_unseen() {
    let upstream = mock(silent()).await;
    let gw = gateway(&upstream.uri(), &upstream.uri(), 60_000, 60_000).await;
    let base = gw.spawn().await;
    let body = json!({
        "model": "main/decide", "input": "the site is down",
        "questions": [
            { "type": "predicate", "name": "urgent", "instructions": "Is it urgent?" },
            { "type": "choice", "name": "team", "instructions": "Which team?",
              "choices": [{ "value": "tech" }, { "value": "billing" }] }
        ]
    });
    let request = tokio::spawn(gw.post(&base, "/v1/decisions", &body).send());
    wait_for_calls(&upstream, 1).await;
    let reserved = gw.entry.spent_micro();
    request.abort();
    let rows = gw.rows(1).await;
    let input = rows[0].1;
    assert_eq!((rows[0].2, gw.entry.spent_micro()), (0, input * DOLLAR));
    // 16 tokens a question and 4 an option, at $2.
    assert_eq!(reserved, (input + 2 * (2 * 16 + 2 * 4)) * DOLLAR);
}

/// A failed generation is retried: each call the provider worked on is
/// settled at the tokens it reported.
async fn failed_generations(model: &str, answer: ResponseTemplate, stream: bool) {
    let upstream = mock(answer).await;
    let gw = gateway(&upstream.uri(), &upstream.uri(), 60_000, 60_000).await;
    let base = gw.spawn().await;
    let mut body = chat(model);
    body["stream"] = json!(stream);
    let resp = gw.post(&base, "/v1/chat/completions", &body).send().await;
    assert_eq!(resp.expect("send").status(), 502, "{model}");
    for row in gw.rows(3).await {
        assert_eq!(row, (model.to_owned(), 25, 5, false, 30.0, 502));
    }
    assert_eq!(gw.entry.spent_micro(), 3 * 30 * DOLLAR);
}

#[tokio::test]
async fn a_failed_generation_settles_the_usage_it_reported() {
    let answer = ResponseTemplate::new(200).set_body_json(json!({
        "id": "m", "model": "claude", "content": [], "stop_reason": "schema_enforcement_failed",
        "usage": { "input_tokens": 25, "output_tokens": 5 }
    }));
    failed_generations("claude/chat", answer, false).await;
}

#[tokio::test]
async fn a_stream_that_opens_on_a_failure_settles_the_usage_it_reported() {
    let event = json!({
        "error": { "code": 500, "message": "failed" },
        "usage": { "prompt_tokens": 25, "completion_tokens": 5, "total_tokens": 30 }
    });
    let answer =
        ResponseTemplate::new(200).set_body_raw(format!("data: {event}\n\n"), "text/event-stream");
    failed_generations("main/chat", answer, true).await;
}

#[tokio::test]
async fn a_refused_call_and_an_unreachable_provider_cost_nothing() {
    let refusing = mock(ResponseTemplate::new(400)).await;
    let gw = gateway(&refusing.uri(), "http://127.0.0.1:1", 60_000, 60_000).await;
    let base = gw.spawn().await;
    for model in ["main/chat", "backup/chat"] {
        let resp = gw
            .post(&base, "/v1/chat/completions", &chat(model))
            .send()
            .await
            .expect("send");
        assert!(resp.status().is_server_error());
    }
    for row in gw.rows(2).await {
        assert_eq!((row.1, row.2, row.3, row.4), (0, 0, false, 0.0), "{row:?}");
    }
    assert_eq!(gw.entry.spent_micro(), 0);
}

#[tokio::test]
async fn a_timed_out_call_is_sent_once_and_settled_once() {
    let upstream = mock(silent()).await;
    let gw = gateway(&upstream.uri(), &upstream.uri(), 60_000, 100).await;
    let base = gw.spawn().await;
    let resp = gw
        .post(&base, "/v1/chat/completions", &chat("main/chat"))
        .send()
        .await
        .expect("send");
    assert_eq!(resp.status(), 504);
    let rows = gw.rows(1).await;
    assert_eq!(
        rows[0],
        ("main/chat".to_owned(), CHAT_INPUT, 0, true, 6.0, 504)
    );
    assert_eq!(gw.entry.spent_micro(), CHAT_INPUT * DOLLAR);
    // The provider may still be working on it: no second call.
    assert_eq!(upstream.received_requests().await.expect("calls").len(), 1);
}

#[tokio::test]
async fn a_stream_that_never_opened_is_asked_for_once_per_target() {
    let slow = mock(silent()).await;
    let gw = gateway(&slow.uri(), &slow.uri(), 60_000, 100).await;
    let base = gw.spawn().await;
    let mut body = chat("main/chat");
    body["stream"] = json!(true);
    let resp = gw
        .post(&base, "/v1/chat/completions", &body)
        .send()
        .await
        .expect("send");
    assert_eq!(resp.status(), 504);
    assert_eq!(slow.received_requests().await.expect("calls").len(), 1);
    assert_eq!(gw.entry.spent_micro(), CHAT_INPUT * DOLLAR);
    // The next target of a virtual model is still tried, once too.
    body["model"] = json!("team/chat");
    let resp = gw
        .post(&base, "/v1/chat/completions", &body)
        .send()
        .await
        .expect("send");
    assert_eq!(resp.status(), 504);
    assert_eq!(slow.received_requests().await.expect("calls").len(), 3);
}

/// The HTTP client does not say how far a call got, so one abandoned while its
/// connection is being set up counts as sent (ADR 030).
#[tokio::test]
async fn a_client_that_leaves_during_the_connection_set_up_pays_the_input() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let upstream = format!("https://{}", listener.local_addr().expect("addr"));
    let gw = gateway(&upstream, &upstream, 60_000, 60_000).await;
    let base = gw.spawn().await;
    let request = tokio::spawn(
        gw.post(&base, "/v1/chat/completions", &chat("main/chat"))
            .send(),
    );
    // The TLS handshake is never answered.
    let _socket = listener.accept().await.expect("accept");
    request.abort();
    let rows = gw.rows(1).await;
    assert_eq!((rows[0].1, rows[0].3, rows[0].5), (CHAT_INPUT, true, 499));
}

#[tokio::test]
async fn a_call_cut_by_the_total_timeout_is_settled_too() {
    let upstream = mock(silent()).await;
    let gw = gateway(&upstream.uri(), &upstream.uri(), 300, 60_000).await;
    let base = gw.spawn().await;
    let resp = gw
        .post(&base, "/v1/chat/completions", &chat("main/chat"))
        .send()
        .await
        .expect("send");
    assert_eq!(resp.status(), 504);
    let rows = gw.rows(1).await;
    assert_eq!((rows[0].1, rows[0].3, rows[0].5), (CHAT_INPUT, true, 504));
}

#[tokio::test]
async fn a_timed_out_target_and_the_fallback_that_answered_are_both_settled() {
    let slow = mock(silent()).await;
    let answer = json!({
        "id": "c", "object": "chat.completion", "created": 1, "model": "chat",
        "choices": [{ "index": 0, "message": { "role": "assistant", "content": "ok" }, "finish_reason": "stop" }],
        "usage": { "prompt_tokens": 5, "completion_tokens": 1, "total_tokens": 6 }
    });
    let backup = mock(ResponseTemplate::new(200).set_body_json(answer)).await;
    let gw = gateway(&slow.uri(), &backup.uri(), 60_000, 100).await;
    let base = gw.spawn().await;
    let resp = gw
        .post(&base, "/v1/chat/completions", &chat("team/chat"))
        .send()
        .await
        .expect("send");
    assert_eq!(resp.status(), 200);
    assert_eq!(slow.received_requests().await.expect("calls").len(), 1);
    let rows = gw.rows(2).await;
    // Each at the price of its own model.
    assert_eq!(
        rows[0],
        ("main/chat".to_owned(), CHAT_INPUT, 0, true, 6.0, 504)
    );
    assert_eq!(rows[1], ("backup/chat".to_owned(), 5, 1, false, 12.0, 200));
    assert_eq!(gw.entry.spent_micro(), (CHAT_INPUT + 12) * DOLLAR);
}

#[tokio::test]
async fn a_partly_failed_embedding_batch_settles_the_part_that_was_done() {
    let upstream = MockServer::start().await;
    // The second sub-batch (it holds the last input) is refused, after the
    // first one was answered.
    Mock::given(method("POST"))
        .and(body_string_contains("last"))
        .respond_with(ResponseTemplate::new(400).set_delay(Duration::from_millis(500)))
        .with_priority(1)
        .mount(&upstream)
        .await;
    let data: Vec<Value> = (0..2048)
        .map(|i| json!({ "object": "embedding", "index": i, "embedding": [0.5] }))
        .collect();
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "object": "list", "model": "embed", "data": data,
            "usage": { "prompt_tokens": 777, "total_tokens": 777 }
        })))
        .mount(&upstream)
        .await;
    let gw = gateway(&upstream.uri(), &upstream.uri(), 60_000, 60_000).await;
    let base = gw.spawn().await;
    let mut input = vec!["a"; 2048];
    input.push("last");
    let resp = gw
        .post(
            &base,
            "/v1/embeddings",
            &json!({ "model": "main/embed", "input": input }),
        )
        .send()
        .await
        .expect("send");
    assert_eq!(resp.status(), 502);
    let rows = gw.rows(1).await;
    assert_eq!(
        rows[0],
        ("main/embed".to_owned(), 777, 0, false, 777.0, 502)
    );
    assert_eq!(gw.entry.spent_micro(), 777 * DOLLAR);
}

/// `count` inputs of one token each, led by `first`.
fn embed(first: &str, count: usize) -> Value {
    let mut input = vec!["a"; count];
    input[0] = first;
    json!({ "model": "main/embed", "input": input })
}

#[tokio::test]
async fn a_part_still_running_when_another_fails_settles_its_estimate() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(body_string_contains("first"))
        .respond_with(ResponseTemplate::new(400).set_delay(Duration::from_millis(500)))
        .with_priority(1)
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .respond_with(silent())
        .mount(&upstream)
        .await;
    let gw = gateway(&upstream.uri(), &upstream.uri(), 60_000, 60_000).await;
    let base = gw.spawn().await;
    let resp = gw
        .post(&base, "/v1/embeddings", &embed("first", 4096))
        .send()
        .await
        .expect("send");
    assert_eq!(resp.status(), 502);
    assert_eq!(upstream.received_requests().await.expect("calls").len(), 2);
    let rows = gw.rows(1).await;
    assert_eq!(
        rows[0],
        ("main/embed".to_owned(), 2048, 0, true, 2048.0, 502)
    );
    assert_eq!(gw.entry.spent_micro(), 2048 * DOLLAR);
}

#[tokio::test]
async fn a_split_request_to_an_unreachable_provider_costs_nothing() {
    let gw = gateway("http://127.0.0.1:1", "http://127.0.0.1:1", 60_000, 60_000).await;
    let base = gw.spawn().await;
    let resp = gw
        .post(&base, "/v1/embeddings", &embed("first", 4096))
        .send()
        .await
        .expect("send");
    assert_eq!(resp.status(), 503);
    let rows = gw.rows(1).await;
    assert_eq!((rows[0].1, rows[0].3, rows[0].4), (0, false, 0.0));
    assert_eq!(gw.entry.spent_micro(), 0);
}

#[tokio::test]
async fn an_unusable_embedding_answer_settles_the_usage_it_reported() {
    let upstream = mock(ResponseTemplate::new(200).set_body_json(json!({
        "object": "list", "model": "embed", "data": [],
        "usage": { "prompt_tokens": 777, "total_tokens": 777 }
    })))
    .await;
    let gw = gateway(&upstream.uri(), &upstream.uri(), 60_000, 60_000).await;
    let base = gw.spawn().await;
    let resp = gw
        .post(&base, "/v1/embeddings", &embed("first", 2))
        .send()
        .await
        .expect("send");
    assert_eq!(resp.status(), 502);
    let rows = gw.rows(1).await;
    assert_eq!(
        rows[0],
        ("main/embed".to_owned(), 777, 0, false, 777.0, 502)
    );
    assert_eq!(gw.entry.spent_micro(), 777 * DOLLAR);
}

/// An upstream that streams `frames`, then stays silent with the stream open.
async fn endless_stream(frames: &'static [&'static str]) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let base = format!("http://{}", listener.local_addr().expect("addr"));
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut request = [0; 4096];
                let _ = socket.read(&mut request).await;
                let _ = socket
                    .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n")
                    .await;
                for frame in frames {
                    let _ = socket
                        .write_all(format!("data: {frame}\n\n").as_bytes())
                        .await;
                }
                tokio::time::sleep(Duration::from_secs(60)).await;
            });
        }
    });
    base
}

/// An Anthropic upstream that thinks for `events` events, 25 ms apart, half of
/// them keepalives, then answers when `answers`, else stays silent.
async fn thinking_stream(events: usize, answers: bool) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let base = format!("http://{}", listener.local_addr().expect("addr"));
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let mut request = [0; 4096];
        let _ = socket.read(&mut request).await;
        let start = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n\
            data: {\"type\":\"message_start\",\"message\":{\"id\":\"m\",\"model\":\"claude\",\"usage\":{\"input_tokens\":5,\"output_tokens\":0}}}\n\n\
            data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n";
        let _ = socket.write_all(start.as_bytes()).await;
        for event in 0..events {
            tokio::time::sleep(Duration::from_millis(25)).await;
            let frame = if event % 2 == 0 {
                "data: {\"type\":\"ping\"}\n\n"
            } else {
                "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"hmm.\"}}\n\n"
            };
            let _ = socket.write_all(frame.as_bytes()).await;
        }
        if answers {
            let end = "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n\
                data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"answer\"}}\n\n\
                data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":9}}\n\n\
                data: {\"type\":\"message_stop\"}\n\n";
            let _ = socket.write_all(end.as_bytes()).await;
        }
        tokio::time::sleep(Duration::from_secs(60)).await;
    });
    base
}

/// The whole body of a stream from [`thinking_stream`], and its usage row,
/// under a 400 ms idle timeout and a 100 ms heartbeat.
async fn thinking_reply(events: usize, answers: bool) -> (String, Row) {
    let upstream = thinking_stream(events, answers).await;
    let mut gw = gateway(&upstream, &upstream, 60_000, 60_000).await;
    gw.state = gw.state.clone().with_guards(StreamGuards {
        first_token_timeout: Duration::from_secs(60),
        heartbeat_interval: Duration::from_millis(100),
        idle_timeout: Duration::from_millis(400),
    });
    let base = gw.spawn().await;
    let mut body = chat("claude/chat");
    body["stream"] = json!(true);
    let reply = gw.post(&base, "/v1/chat/completions", &body).send();
    let reply = async { reply.await.expect("send").text().await.expect("body") };
    let text = tokio::time::timeout(Duration::from_secs(20), reply)
        .await
        .expect("the stream ends");
    (text, gw.rows(1).await.remove(0))
}

#[tokio::test]
async fn a_stream_is_not_idle_while_the_upstream_thinks() {
    let (text, row) = thinking_reply(40, true).await;
    assert!(text.contains("answer") && text.contains("[DONE]"), "{text}");
    assert!(!text.contains("LM-3005"), "{text}");
    assert!(text.contains(": ping"), "the heartbeat goes on: {text}");
    assert_eq!((row.1, row.2, row.5), (5, 9, 200));
}

#[tokio::test]
async fn a_stream_whose_upstream_stops_thinking_aloud_is_idle() {
    let (text, row) = thinking_reply(4, false).await;
    assert!(text.contains("LM-3005"), "{text}");
    // Two "hmm.": the thinking read counts as output.
    assert_eq!((row.1, row.2, row.5), (5, 2, 504));
}

/// 12 bytes of tool call (3 + 9), 8 of reasoning and 4 of content: 6 tokens.
const FRAMES: &[&str] = &[
    r#"{"id":"c","object":"chat.completion.chunk","created":1,"model":"chat","choices":[{"index":0,"delta":{"role":"assistant","reasoning_content":"thinking"}}]}"#,
    r#"{"id":"c","object":"chat.completion.chunk","created":1,"model":"chat","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"t","type":"function","function":{"name":"get","arguments":"{\"id\":42}"}}]}}]}"#,
    r#"{"id":"c","object":"chat.completion.chunk","created":1,"model":"chat","choices":[{"index":0,"delta":{"content":"done"}}]}"#,
];

fn streamed_chat() -> Value {
    let mut body = chat("main/chat");
    body["stream"] = json!(true);
    // 40 bytes of JSON: 10 tokens on top of the message.
    body["tools"] = json!([{ "type": "function", "function": { "a": 1 } }]);
    body
}

/// Open the stream and read it up to its last frame.
async fn read_frames(
    resp: reqwest::Response,
) -> impl futures::Stream<Item = reqwest::Result<bytes::Bytes>> {
    assert_eq!(resp.status(), 200);
    let mut stream = resp.bytes_stream();
    let mut seen = Vec::new();
    while !String::from_utf8_lossy(&seen).contains("done") {
        seen.extend_from_slice(&stream.next().await.expect("open").expect("frame"));
    }
    stream
}

fn tools_tokens() -> i64 {
    let tools = streamed_chat()["tools"].to_string();
    i64::try_from(tools.len().div_ceil(4)).expect("small")
}

#[tokio::test]
async fn a_stream_the_client_leaves_settles_its_tools_and_every_kind_of_output_seen() {
    let upstream = endless_stream(FRAMES).await;
    let gw = gateway(&upstream, &upstream, 60_000, 60_000).await;
    let base = gw.spawn().await;
    let resp = gw
        .post(&base, "/v1/chat/completions", &streamed_chat())
        .send()
        .await
        .expect("send");
    drop(read_frames(resp).await);
    let rows = gw.rows(1).await;
    let tokens_in = CHAT_INPUT + tools_tokens();
    assert_eq!((rows[0].1, rows[0].2), (tokens_in, 6));
    assert_eq!((rows[0].3, rows[0].5), (true, 499));
    assert_eq!(gw.entry.spent_micro(), (tokens_in + 6) * DOLLAR);
}

#[tokio::test]
async fn a_shutdown_settles_what_it_cuts_before_the_final_flush() {
    let upstream = endless_stream(FRAMES).await;
    let silent = mock(silent()).await;
    let gw = gateway(&upstream, &silent.uri(), 60_000, 60_000).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let base = format!("http://{}", listener.local_addr().expect("addr"));
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let app = lumen_server::build_app(gw.state.clone().with_body_limit(LIMIT));
    let server = tokio::spawn(lumen_server::serve(
        listener,
        app,
        Duration::from_millis(100),
        async move {
            let _ = stopped.await;
        },
    ));

    // A stream and a plain call, both still running at the drain deadline.
    let resp = gw
        .post(&base, "/v1/chat/completions", &streamed_chat())
        .send()
        .await
        .expect("send");
    let _open = read_frames(resp).await;
    let _plain = tokio::spawn(
        gw.post(&base, "/v1/chat/completions", &chat("backup/chat"))
            .send(),
    );
    wait_for_calls(&silent, 1).await;

    let _ = stop.send(());
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("serve returns soon after the deadline")
        .expect("no panic")
        .expect("clean");
    gw.settled().await;
    let _ = lumen_server::budget_flush::flush_budgets(&gw.runtime).await;

    let expected = CHAT_INPUT + tools_tokens() + 6 + 2 * CHAT_INPUT;
    assert_eq!(gw.entry.spent_micro(), expected * DOLLAR);
    let stored: f64 = sqlx::query_scalar("SELECT budget_spent FROM virtual_keys")
        .fetch_one(gw.store.pool())
        .await
        .expect("spent");
    assert_eq!(lumen_auth::state::usd_to_micro(stored), expected * DOLLAR);
    for row in gw.rows(2).await {
        assert_eq!((row.3, row.5), (true, 499), "{row:?}");
    }
}

#[tokio::test]
async fn a_reply_made_of_tool_calls_without_usage_counts_its_output() {
    let answer = json!({
        "id": "c", "object": "chat.completion", "created": 1, "model": "chat",
        "choices": [{ "index": 0, "finish_reason": "tool_calls", "message": {
            "role": "assistant", "content": null, "reasoning_content": "thinking",
            "tool_calls": [{ "id": "t", "type": "function",
                "function": { "name": "get", "arguments": "{\"id\":42}" } }]
        } }]
    });
    let upstream = mock(ResponseTemplate::new(200).set_body_json(answer)).await;
    let gw = gateway(&upstream.uri(), &upstream.uri(), 60_000, 60_000).await;
    let base = gw.spawn().await;
    let body: Value = gw
        .post(&base, "/v1/chat/completions", &chat("main/chat"))
        .send()
        .await
        .expect("send")
        .json()
        .await
        .expect("json");
    // 8 + 3 + 9 bytes.
    assert_eq!(body["usage"]["completion_tokens"], 5);
    assert_eq!(body["usage"]["estimated"], true);
    assert_eq!(gw.rows(1).await[0].2, 5);
}
