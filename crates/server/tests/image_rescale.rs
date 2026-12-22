//! End-to-end tests of image rescaling (ADR 031): what the upstream receives
//! on every route, who decides (model, request header, master switch), and
//! that the estimates describe the image sent. The upstreams are wiremock
//! servers; images are read back from the bodies they received.

// Test pictures: colours may wrap.
#![allow(clippy::cast_possible_truncation)]

mod common;

use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwap;
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use image::codecs::jpeg::JpegEncoder;
use lumen_auth::crypto::MasterKey;
use lumen_auth::key::hash_key;
use lumen_auth::state::AuthState;
use lumen_auth::store::{KeyStore, NewKey};
use lumen_providers::image_fetch::ImageFetchPolicy;
use lumen_providers::{http, Registry};
use lumen_server::auth::AuthRuntime;
use lumen_server::config::Config;
use lumen_server::image_rescale::{ImageRescale, MAX_SIDE_HEADER};
use lumen_server::resilience::ResilienceRuntime;
use lumen_server::AppState;
use serde_json::{json, Value};
use wiremock::matchers::{method, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

const ON: &str = "[image_rescale]\nenabled = true\n";

/// One provider of each route, with a limit of 512 px on the `limited`
/// models and none on the others.
fn config(upstream: &str, section: &str) -> Config {
    let text = format!(
        r#"
        {section}
        [resilience]
        retry_max_attempts = 1

        [[providers]]
        name = "openai"
        kind = "openai"
        base_url = "{upstream}/v1"

        [[providers.models]]
        id = "openai/limited"
        capabilities = ["chat", "decisions"]
        modalities = ["text", "image"]
        image_max_side = 512
        [[providers.models]]
        id = "openai/plain"
        capabilities = ["chat"]
        modalities = ["text", "image"]
        [[providers.models]]
        id = "openai/editor"
        capabilities = ["image_generation"]
        image_max_side = 512
        [[providers.models]]
        id = "openai/slow"
        capabilities = ["chat"]
        modalities = ["text", "image"]
        image_max_side = 512
        [[providers.models]]
        id = "openai/failing"
        capabilities = ["chat"]
        modalities = ["text", "image"]

        [[providers]]
        name = "voyage"
        kind = "voyage"
        base_url = "{upstream}/v1"
        [[providers.models]]
        id = "voyage/limited"
        capabilities = ["embed"]
        modalities = ["text", "image"]
        image_max_side = 512

        [[providers]]
        name = "quiver"
        kind = "quiver"
        base_url = "{upstream}/v1"
        [[providers.models]]
        id = "quiver/limited"
        capabilities = ["image_generation"]
        image_max_side = 512

        [[providers]]
        name = "mistral"
        kind = "mistral"
        base_url = "{upstream}/v1"
        [[providers.models]]
        id = "mistral/ocr"
        capabilities = ["ocr"]
        modalities = ["image"]

        [[virtual_models]]
        id = "lumen/limited-first"
        capability = "chat"
        strategy = "fallback"
        targets = [{{ model = "openai/limited" }}, {{ model = "openai/plain" }}]

        [[virtual_models]]
        id = "lumen/fallback"
        capability = "chat"
        strategy = "fallback"
        targets = [{{ model = "openai/failing" }}, {{ model = "openai/limited" }}]
        "#
    );
    Config::load_text(&text, "test").expect("the config loads")
}

fn state(cfg: &Config) -> AppState {
    let mut specs = cfg.provider_specs();
    for spec in &mut specs {
        spec.api_key = Some("test-key".to_owned());
    }
    let registry =
        Registry::build(specs, http::build_client(), Duration::from_secs(300)).expect("registry");
    let state = common::base_state(Arc::new(registry));
    let resilience = ResilienceRuntime::from_config(cfg, None);
    state
        .with_resilience(Arc::new(resilience))
        .with_image_rescale_cell(Arc::new(ArcSwap::from_pointee(ImageRescale::from_config(
            cfg,
        ))))
}

fn fetch_policy() -> ImageFetchPolicy {
    ImageFetchPolicy {
        enabled: true,
        allow_private_ips: true,
        allowed_schemes: vec!["http".to_owned()],
        ..ImageFetchPolicy::default()
    }
}

struct Gateway {
    base: String,
    upstream: MockServer,
}

async fn gateway(section: &str) -> Gateway {
    let upstream = MockServer::start().await;
    mount(&upstream).await;
    let base = common::spawn_state(state(&config(&upstream.uri(), section)), 10 << 20).await;
    Gateway { base, upstream }
}

/// Answers of the routes under test, none of which reports a usage. A route
/// left out answers 404: its test only reads what was sent.
async fn mount(upstream: &MockServer) {
    Mock::given(method("POST"))
        .and(path_regex("chat/completions$"))
        .respond_with(|req: &wiremock::Request| {
            let body: Value = serde_json::from_slice(&req.body).unwrap();
            if body["model"] == "failing" {
                return ResponseTemplate::new(500);
            }
            let delay = Duration::from_secs(if body["model"] == "slow" { 60 } else { 0 });
            ResponseTemplate::new(200)
                .set_delay(delay)
                .set_body_json(json!({
                    "id": "x", "object": "chat.completion", "created": 1, "model": "m",
                    "choices": [{ "index": 0, "finish_reason": "stop",
                                  "message": { "role": "assistant", "content": "ok" } }]
                }))
        })
        .mount(upstream)
        .await;
    Mock::given(method("POST"))
        .and(path_regex("embeddings$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "object": "list", "model": "m",
            "data": [{ "object": "embedding", "index": 0, "embedding": [0.1, 0.2] }],
            "usage": { "text_tokens": 0, "image_pixels": 0, "total_tokens": 0 }
        })))
        .mount(upstream)
        .await;
    Mock::given(method("POST"))
        .and(path_regex("ocr$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "model": "m", "pages": [{ "index": 0, "markdown": "abcd" }],
            "usage_info": { "pages_processed": 1 }
        })))
        .mount(upstream)
        .await;
}

impl Gateway {
    async fn post(&self, route: &str, header: Option<&str>, body: &Value) -> reqwest::Response {
        let mut req = reqwest::Client::new()
            .post(format!("{}/v1/{route}", self.base))
            .json(body);
        if let Some(value) = header {
            req = req.header(MAX_SIDE_HEADER, value);
        }
        req.send().await.expect("send")
    }

    /// The image in each request the upstream received.
    async fn sent(&self) -> Vec<Vec<u8>> {
        let requests = self.upstream.received_requests().await.unwrap();
        requests
            .iter()
            .map(|r| longest_base64(&serde_json::from_slice(&r.body).unwrap()))
            .collect()
    }

    async fn metrics(&self) -> String {
        let url = format!("{}/metrics", self.base);
        reqwest::get(url).await.unwrap().text().await.unwrap()
    }
}

/// The longest string of `body`, decoded: the image, wherever each provider
/// puts it.
fn longest_base64(body: &Value) -> Vec<u8> {
    fn visit<'a>(value: &'a Value, longest: &mut &'a str) {
        match value {
            Value::String(s) if s.len() > longest.len() => *longest = s,
            Value::Array(items) => items.iter().for_each(|v| visit(v, longest)),
            Value::Object(map) => map.values().for_each(|v| visit(v, longest)),
            _ => {}
        }
    }
    let mut longest = "";
    visit(body, &mut longest);
    let payload = longest.rsplit(',').next().unwrap();
    STANDARD.decode(payload).expect("an image upstream")
}

fn size(bytes: &[u8]) -> (u32, u32) {
    let image = image::load_from_memory(bytes).expect("a valid image upstream");
    (image.width(), image.height())
}

fn photo(width: u32, height: u32) -> Vec<u8> {
    let image = image::RgbImage::from_fn(width, height, |x, y| {
        image::Rgb([(x / 8) as u8, (y / 8) as u8, 90])
    });
    let mut out = Vec::new();
    JpegEncoder::new_with_quality(&mut out, 85)
        .encode_image(&image)
        .unwrap();
    out
}

fn uri(bytes: &[u8]) -> String {
    format!("data:image/jpeg;base64,{}", STANDARD.encode(bytes))
}

fn chat(model: &str, bytes: &[u8]) -> Value {
    json!({ "model": model, "messages": [{ "role": "user", "content": [
        { "type": "text", "text": "look" },
        { "type": "image_url", "image_url": { "url": uri(bytes) } }
    ]}]})
}

/// The estimate of the text of [`chat`]: 1 token and 4 of overhead.
const TEXT_TOKENS: u64 = 5;

#[tokio::test]
async fn off_forwards_the_same_bytes_and_the_flat_estimate() {
    let gw = gateway("").await;
    let original = photo(2000, 1000);
    let resp = gw
        .post("chat/completions", None, &chat("openai/limited", &original))
        .await;
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["usage"]["prompt_tokens"], TEXT_TOKENS + 765);
    assert_eq!(gw.sent().await, std::slice::from_ref(&original));
    assert!(!gw.metrics().await.contains("lumen_image_rescale_total{"));

    // `off` asks for nothing more; a number asks for what is not there.
    let request = chat("openai/limited", &original);
    let resp = gw.post("chat/completions", Some("off"), &request).await;
    assert_eq!(resp.status(), 200);
    let resp = gw.post("chat/completions", Some("512"), &request).await;
    assert_eq!(resp.status(), 400);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["error"]["code"], "LM-1001");
    assert_eq!(gw.sent().await.len(), 2);
}

#[tokio::test]
async fn the_model_sets_the_limit_and_the_request_overrides_it() {
    let gw = gateway(ON).await;
    let original = photo(2000, 1000);
    for (model, header, expected, image_tokens) in [
        ("openai/limited", None, (512, 256), 255),
        // Both ways: a larger limit, a smaller one, none at all.
        ("openai/limited", Some("1024"), (1024, 512), 425),
        ("openai/limited", Some("100"), (100, 50), 255),
        ("openai/limited", Some("off"), (2000, 1000), 765),
        ("openai/plain", None, (2000, 1000), 765),
        ("openai/plain", Some("512"), (512, 256), 255),
        // Never enlarged.
        ("openai/plain", Some("4000"), (2000, 1000), 1105),
    ] {
        let resp = gw
            .post("chat/completions", header, &chat(model, &original))
            .await;
        assert_eq!(resp.status(), 200);
        let body: Value = resp.json().await.unwrap();
        let sent = gw.sent().await.pop().unwrap();
        assert_eq!(size(&sent), expected, "{model} {header:?}");
        assert_eq!(sent == original, expected == (2000, 1000));
        assert_eq!(
            body["usage"]["prompt_tokens"],
            TEXT_TOKENS + image_tokens,
            "{model} {header:?}"
        );
    }
    let metrics = gw.metrics().await;
    assert!(metrics.contains(r#"lumen_image_rescale_total{outcome="rescaled"} 4"#));
    assert!(metrics.contains(r#"lumen_image_rescale_total{outcome="within_limit"} 1"#));
}

#[tokio::test]
async fn an_invalid_header_is_refused_on_every_route() {
    let gw = gateway(ON).await;
    let image = uri(&photo(100, 100));
    for (route, body) in [
        ("chat/completions", chat("openai/plain", b"x")),
        (
            "embeddings",
            json!({ "model": "voyage/limited", "input": "a" }),
        ),
        (
            "images/edits",
            json!({ "model": "quiver/limited", "images": [{ "image_url": image }] }),
        ),
        (
            "ocr",
            json!({ "model": "mistral/ocr", "document": { "image_url": image } }),
        ),
        (
            "decisions",
            json!({ "model": "openai/limited", "input": "a",
                    "questions": [{ "type": "predicate", "instructions": "Is it?" }] }),
        ),
    ] {
        let resp = gw.post(route, Some("big"), &body).await;
        assert_eq!(resp.status(), 400, "{route}");
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["error"]["code"], "LM-1001", "{route}");
    }
    assert!(gw.upstream.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn embeddings_edits_and_decisions_send_the_rescaled_image() {
    let gw = gateway(ON).await;
    let image = uri(&photo(2000, 1000));
    let embed = json!({ "model": "voyage/limited", "input": [[
        { "type": "image_url", "image_url": { "url": image } }
    ]]});
    let resp = gw.post("embeddings", None, &embed).await;
    assert_eq!(resp.status(), 200, "{}", resp.text().await.unwrap());
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["usage"]["prompt_tokens"], 255);

    let edit = json!({ "model": "quiver/limited", "images": [{ "image_url": image }] });
    gw.post("images/edits", None, &edit).await;
    let decide = json!({ "model": "openai/limited",
        "input": [{ "role": "user", "content": [
            { "type": "input_text", "text": "look" },
            { "type": "input_image", "image_url": image }] }],
        "questions": [{ "type": "predicate", "instructions": "Is it a cat?" }] });
    gw.post("decisions", None, &decide).await;

    let sent = gw.sent().await;
    assert_eq!(sent.len(), 3);
    for image in &sent {
        assert_eq!(size(image), (512, 256));
    }
    // The media counters hold the bytes sent, not those received.
    let expected = format!(
        r#"lumen_media_bytes_total{{media_type="image",model="voyage/limited"}} {}"#,
        sent[0].len()
    );
    let metrics = gw.metrics().await;
    let media: Vec<&str> = metrics
        .lines()
        .filter(|l| l.starts_with("lumen_media_bytes"))
        .collect();
    let bytes = sent[0].len().to_string();
    assert!(
        media.iter().any(|l| l.ends_with(&format!(" {bytes}"))),
        "{expected} not in {media:?}"
    );
}

#[tokio::test]
async fn an_embedding_image_fetched_by_the_gateway_is_rescaled() {
    let images = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(photo(2000, 1000), "image/jpeg"))
        .mount(&images)
        .await;
    let upstream = MockServer::start().await;
    mount(&upstream).await;
    let state = state(&config(&upstream.uri(), ON)).with_image_fetch(Arc::new(fetch_policy()));
    let gw = Gateway {
        base: common::spawn_state(state, 10 << 20).await,
        upstream,
    };
    let url = format!("{}/a.jpg", images.uri());
    let body = json!({ "model": "voyage/limited", "input": [[
        { "type": "image_url", "image_url": { "url": url } }
    ]]});
    let resp = gw.post("embeddings", None, &body).await;
    assert_eq!(resp.status(), 200, "{}", resp.text().await.unwrap());
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["usage"]["prompt_tokens"], 255);
    assert_eq!(size(&gw.sent().await[0]), (512, 256));
}

#[tokio::test]
async fn a_chat_image_url_is_forwarded_and_never_fetched() {
    let gw = gateway(ON).await;
    let images = MockServer::start().await;
    let url = format!("{}/a.jpg", images.uri());
    let mut body = chat("openai/limited", b"");
    body["messages"][0]["content"][1]["image_url"]["url"] = json!(url);
    let resp = gw.post("chat/completions", Some("512"), &body).await;
    assert_eq!(resp.status(), 200);
    let sent = gw.upstream.received_requests().await.unwrap();
    assert!(String::from_utf8_lossy(&sent[0].body).contains(&url));
    assert!(images.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn ocr_rescales_only_when_the_request_asks() {
    let gw = gateway(ON).await;
    let original = photo(2000, 1000);
    let body = json!({ "model": "mistral/ocr",
        "document": { "type": "image_url", "image_url": uri(&original), "document_name": "n" } });
    for (header, expected, tokens) in [(None, (2000, 1000), 765), (Some("512"), (512, 256), 255)] {
        let resp = gw.post("ocr", header, &body).await;
        assert_eq!(resp.status(), 200, "{}", resp.text().await.unwrap());
        let answer: Value = resp.json().await.unwrap();
        assert_eq!(answer["usage"]["prompt_tokens"], tokens);
        assert_eq!(answer["usage"]["total_tokens"], tokens + 1);
        assert_eq!(size(&gw.sent().await.pop().unwrap()), expected);
    }
}

#[tokio::test]
async fn each_attempt_gets_its_own_models_limit() {
    let gw = gateway(ON).await;
    let original = photo(2000, 1000);
    let resp = gw
        .post("chat/completions", None, &chat("lumen/fallback", &original))
        .await;
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    // The estimate is the one of the attempt that served.
    assert_eq!(body["usage"]["prompt_tokens"], TEXT_TOKENS + 255);
    let sent = gw.sent().await;
    assert_eq!(sent[0], original);
    assert_eq!(size(sent.last().unwrap()), (512, 256));
}

#[tokio::test]
async fn an_image_that_cannot_be_rescaled_is_sent_as_received() {
    let gw = gateway(ON).await;
    let truncated = {
        let mut whole = photo(2000, 1000);
        whole.truncate(whole.len() / 2);
        whole
    };
    // Says it is 60000 x 60000, in 60 bytes.
    let mut bomb =
        b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR\0\0\xea\x60\0\0\xea\x60\x08\x06\0\0\0".to_vec();
    bomb.extend(b"\0\0\0\0\0\0\0\x04IDAT\0\0\0\0\0\0\0\0");
    let gif = b"GIF89a\xd0\x07\xe8\x03\0\0\0;".to_vec();
    for image in [&truncated, &bomb, &gif] {
        let resp = gw
            .post("chat/completions", None, &chat("openai/limited", image))
            .await;
        assert_eq!(resp.status(), 200);
        assert_eq!(&gw.sent().await.pop().unwrap(), image);
    }
    let metrics = gw.metrics().await;
    for outcome in ["failed", "over_limit", "unsupported"] {
        let line = format!(r#"lumen_image_rescale_total{{outcome="{outcome}"}} 1"#);
        assert!(metrics.contains(&line), "{outcome}");
    }
}

#[tokio::test]
async fn the_pixels_of_one_request_are_bounded() {
    let gw = gateway(&format!(
        "{ON}max_pixels = 2000000\nmax_total_pixels = 3000000\n"
    ))
    .await;
    let image = photo(2000, 1000);
    let part = json!({ "type": "image_url", "image_url": { "url": uri(&image) } });
    let body = json!({ "model": "openai/limited",
        "messages": [{ "role": "user", "content": [part, part] }] });
    let resp = gw.post("chat/completions", None, &body).await;
    assert_eq!(resp.status(), 200);
    let requests = gw.upstream.received_requests().await.unwrap();
    let sent: Value = serde_json::from_slice(&requests[0].body).unwrap();
    let content = &sent["messages"][0]["content"];
    assert_eq!(size(&longest_base64(&content[0])), (512, 256));
    assert_eq!(longest_base64(&content[1]), image);
}

/// A gateway whose only key may use `tpm` tokens a minute, and that key.
async fn gateway_with_key(tpm: i64) -> (Gateway, String) {
    let upstream = MockServer::start().await;
    mount(&upstream).await;
    let store = KeyStore::in_memory().await.unwrap();
    let master = "a".repeat(64);
    let runtime = Arc::new(AuthRuntime {
        keys: AuthState::load(Vec::new(), Vec::new()),
        store: store.clone(),
        admin_token_hash: hash_key(&master),
        master: Some(MasterKey::from_env_value(&master).unwrap()),
    });
    let (plaintext, record) = store
        .create_key(NewKey {
            name: "k".to_owned(),
            tpm_limit: Some(tpm),
            ..NewKey::default()
        })
        .await
        .unwrap();
    runtime.keys.upsert(hash_key(plaintext.reveal()), &record);
    let state = state(&config(&upstream.uri(), ON))
        .with_auth(runtime)
        .with_image_fetch(Arc::new(fetch_policy()));
    let base = common::spawn_state(state, 10 << 20).await;
    (Gateway { base, upstream }, plaintext.reveal().to_owned())
}

/// Whether the quota of `tpm` tokens a minute lets `body` through. A refused
/// request must not have reached the upstream.
async fn admitted(tpm: i64, route: &str, header: Option<&str>, body: &Value) -> bool {
    let (gw, key) = gateway_with_key(tpm).await;
    let mut req = reqwest::Client::new()
        .post(format!("{}/v1/{route}", gw.base))
        .bearer_auth(key)
        .json(body);
    if let Some(value) = header {
        req = req.header(MAX_SIDE_HEADER, value);
    }
    let status = req.send().await.unwrap().status();
    let calls = gw.upstream.received_requests().await.unwrap().len();
    assert_eq!(calls, usize::from(status == 200), "{status}");
    // More than the whole quota is a 400: waiting would not help.
    assert!(status == 200 || status == 400, "{status}");
    status == 200
}

/// A 2000x1000 image counts 1105 tokens, 255 once rescaled. Rescaling can
/// fail, and the original is then sent: that is what is reserved.
#[tokio::test]
async fn admission_reserves_for_the_original_image() {
    let mut body = chat("openai/limited", &photo(2000, 1000));
    body["max_tokens"] = json!(1);
    assert!(!admitted(1000, "chat/completions", None, &body).await);
    assert!(admitted(1200, "chat/completions", None, &body).await);
    // Unknown to the gateway when it only forwards: the flat 765.
    assert!(admitted(1000, "chat/completions", Some("off"), &body).await);
}

/// The size of an image to download is not known at admission: the most an
/// image can count, 1445, is reserved.
#[tokio::test]
async fn admission_reserves_the_most_for_an_image_to_download() {
    let images = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(photo(2000, 1000), "image/jpeg"))
        .mount(&images)
        .await;
    let body = |detail: &str| {
        let url = format!("{}/a.jpg", images.uri());
        json!({ "model": "voyage/limited", "input": [[
            { "type": "image_url", "image_url": { "url": url, "detail": detail } }
        ]]})
    };
    assert!(!admitted(1444, "embeddings", None, &body("high")).await);
    assert!(admitted(1445, "embeddings", None, &body("high")).await);
    assert!(admitted(765, "embeddings", Some("off"), &body("high")).await);
    assert!(admitted(85, "embeddings", None, &body("low")).await);
}

#[tokio::test]
async fn a_multipart_edit_is_rescaled_and_a_masked_one_is_not() {
    let gw = gateway(ON).await;
    let original = photo(2000, 1000);
    let boundary = "lumen-test-boundary";
    let mut body = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nquiver/limited\r\n\
         --{boundary}\r\nContent-Disposition: form-data; name=\"image\"; filename=\"a.jpg\"\r\n\
         Content-Type: image/jpeg\r\n\r\n"
    )
    .into_bytes();
    body.extend_from_slice(&original);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    for (header, expected) in [(None, (512, 256)), (Some("off"), (2000, 1000))] {
        let mut req = reqwest::Client::new()
            .post(format!("{}/v1/images/edits", gw.base))
            .header(
                "content-type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(body.clone());
        if let Some(value) = header {
            req = req.header(MAX_SIDE_HEADER, value);
        }
        req.send().await.unwrap();
        assert_eq!(size(&gw.sent().await.pop().unwrap()), expected);
    }

    let masked = json!({ "model": "openai/editor", "prompt": "a sofa",
        "images": [{ "image_url": uri(&original) }],
        "mask": { "image_url": uri(&photo(200, 100)) } });
    gw.post("images/edits", None, &masked).await;
    let requests = gw.upstream.received_requests().await.unwrap();
    let sent = &requests.last().unwrap().body;
    let encoded = STANDARD.encode(&original);
    assert!(
        sent.windows(original.len()).any(|w| w == original)
            || String::from_utf8_lossy(sent).contains(&encoded),
        "the masked image was changed"
    );
}

/// A client that leaves while its images wait or are being rescaled: the
/// request stops there and nothing is sent upstream.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_that_leaves_during_rescaling_sends_nothing_upstream() {
    let gw = gateway(ON).await;
    // Several large images: seconds of work in a debug build.
    let part = json!({ "type": "image_url", "image_url": { "url": uri(&photo(5000, 4000)) } });
    let body = json!({ "model": "openai/limited",
        "messages": [{ "role": "user", "content": vec![part; 8] }] });
    let result = reqwest::Client::new()
        .post(format!("{}/v1/chat/completions", gw.base))
        .timeout(Duration::from_millis(400))
        .json(&body)
        .send()
        .await;
    assert!(result.is_err(), "the client left first");
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(gw.upstream.received_requests().await.unwrap().is_empty());
    // Its memory is free again: the next request is rescaled.
    let resp = gw
        .post(
            "chat/completions",
            None,
            &chat("openai/limited", &photo(2000, 1000)),
        )
        .await;
    assert_eq!(resp.status(), 200);
    assert_eq!(size(&gw.sent().await[0]), (512, 256));
}

/// A call the client gave up on is settled (ADR 030) at the size that was
/// sent: 255 tokens for the 512x256 image, not the flat 765.
#[tokio::test]
async fn a_call_left_unanswered_is_settled_at_the_size_sent() {
    let gw = gateway(ON).await;
    let url = format!("{}/v1/chat/completions", gw.base);
    let body = chat("openai/slow", &photo(2000, 1000));
    let call = tokio::spawn(reqwest::Client::new().post(url).json(&body).send());
    let wait = Duration::from_millis(20);
    while gw.upstream.received_requests().await.unwrap().is_empty() {
        assert!(!call.is_finished(), "the call ended before it was sent");
        tokio::time::sleep(wait).await;
    }
    call.abort();
    let settled = format!("lumen_tokens_estimated_total {}", 255 + TEXT_TOKENS);
    for _ in 0..250 {
        if gw.metrics().await.lines().any(|line| line == settled) {
            return;
        }
        tokio::time::sleep(wait).await;
    }
    panic!("not settled at `{settled}`:\n{}", gw.metrics().await);
}
