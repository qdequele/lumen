//! ADR 029: a streaming request by a key in a project's pool that the
//! client cancels mid-stream gives back what it reserved at every level of
//! the chain (the key, the pool, the project group and the lease). Each
//! level is left holding exactly what the stream settled, never the
//! reservation.

mod common;

use std::sync::Arc;
use std::time::Duration;

use figment::providers::Format as _;
use lumen_auth::key::hash_key;
use lumen_auth::state::AuthState;
use lumen_auth::store::{KeyStore, NewGroup, NewKey};
use lumen_core::Capability;
use lumen_providers::{http, ModelSpec, ProviderKind, ProviderSpec, Registry};
use lumen_server::auth::AuthRuntime;
use lumen_server::config::Config;
use lumen_server::pricing::CostTable;
use lumen_server::AppState;
use lumen_telemetry::{LatencyMetrics, Metrics, TokenMetrics};
use serde_json::json;

const ACCOUNT: &str = "0192f3c1-7c2e-7b1a-9f00-3c9d2e4a5b61";
const PROJECT: &str = "11111111-2222-4333-8444-555555555555";

fn registry(upstream: &str) -> Arc<Registry> {
    let spec = ProviderSpec {
        name: "openai".to_owned(),
        kind: ProviderKind::Openai,
        api_key: Some("sk-test-xxx".to_owned()),
        base_url: Some(upstream.to_owned()),
        api_version: None,
        strict: false,
        connect_timeout_ms: None,
        models: vec![ModelSpec {
            id: "openai/gpt".to_owned(),
            upstream_id: "gpt-4o".to_owned(),
            capabilities: vec![Capability::Chat],
            modalities: vec!["text".to_owned()],
            release_date: None,
            ocr_chat: None,
        }],
        decisions_path: None,
        forward_unknown_fields: None,
    };
    Arc::new(
        Registry::build(vec![spec], http::build_client(), Duration::from_secs(300))
            .expect("registry builds"),
    )
}

/// Priced, so the stream reserves a real amount up front.
fn pricing() -> CostTable {
    let toml = r#"
        [[providers]]
        name = "openai"
        kind = "openai"
        [[providers.models]]
        id = "openai/gpt"
        capabilities = ["chat"]
        cost_per_1m_input = 1000.0
        cost_per_1m_output = 1000.0
    "#;
    let config: Config = figment::Figment::new()
        .merge(figment::providers::Toml::string(toml))
        .extract()
        .expect("valid pricing config");
    CostTable::from_config(&config)
}

/// A raw upstream streaming one chat frame every 20 ms until the peer
/// closes; it never sends a usage chunk nor a terminator.
async fn endless_sse_upstream() -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut req = [0u8; 8192];
                let _ = socket.read(&mut req).await;
                let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n";
                if socket.write_all(head.as_bytes()).await.is_err() {
                    return;
                }
                for i in 0.. {
                    let frame = format!(
                        "data: {{\"id\":\"c\",\"object\":\"chat.completion.chunk\",\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"tok{i}\"}}}}]}}\n\n"
                    );
                    if socket.write_all(frame.as_bytes()).await.is_err() {
                        return;
                    }
                    let _ = socket.flush().await;
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            });
        }
    });
    format!("http://{addr}")
}

struct Chain {
    runtime: Arc<AuthRuntime>,
    key: String,
    groups: [String; 3],
}

impl Chain {
    /// `(key, pool, project group, lease)` spend, micro-USD, reservations
    /// included.
    fn spent(&self) -> [i64; 4] {
        let keys = &self.runtime.keys;
        let group = |id: &str| keys.group(id).expect("live group").spent_micro();
        let now = i64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_secs(),
        )
        .expect("fits");
        let key = keys
            .authenticate(&self.key, now)
            .expect("live key")
            .spent_micro();
        [
            key,
            group(&self.groups[0]),
            group(&self.groups[1]),
            group(&self.groups[2]),
        ]
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancelled_stream_by_a_pool_key_refunds_every_level() {
    let upstream = endless_sse_upstream().await;
    let store = KeyStore::in_memory().await.expect("store");
    let group = |name: &str, parent: Option<&str>, project: Option<&str>| NewGroup {
        name: name.to_owned(),
        budget_max: Some(100.0),
        account_ref: parent.is_none().then(|| ACCOUNT.to_owned()),
        parent_id: parent.map(str::to_owned),
        project_ref: project.map(str::to_owned),
    };
    let lease = store
        .create_group(group("lease", None, None))
        .await
        .expect("lease")
        .id;
    let project = store
        .create_group(group("project", Some(&lease), Some(PROJECT)))
        .await
        .expect("project group")
        .id;
    let pool = store
        .create_group(group("pool", Some(&project), None))
        .await
        .expect("pool")
        .id;
    let (plain, _) = store
        .create_key(NewKey {
            name: "k".to_owned(),
            group_id: Some(pool.clone()),
            budget_max: Some(100.0),
            ..NewKey::default()
        })
        .await
        .expect("key");
    let runtime = Arc::new(AuthRuntime {
        keys: AuthState::load(
            store.load_groups().await.expect("groups"),
            store.load_auth_entries().await.expect("entries"),
        ),
        store,
        admin_token_hash: hash_key("admin"),
        master: None,
    });
    let chain = Chain {
        runtime: Arc::clone(&runtime),
        key: plain.reveal().to_owned(),
        groups: [pool, project, lease],
    };
    let metrics = Metrics::new();
    let tokens = TokenMetrics::register(&metrics, &[]).expect("tokens");
    let latency = LatencyMetrics::register(&metrics).expect("latency");
    let state = AppState::new(metrics, registry(&upstream), tokens, latency)
        .with_pricing(pricing())
        .with_auth(Arc::clone(&runtime));
    let base = common::spawn_state(state, 1 << 20).await;

    let mut resp = reqwest::Client::new()
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth(plain.reveal())
        .json(&json!({
            "model": "openai/gpt",
            "messages": [{ "role": "user", "content": "hello there" }],
            "max_tokens": 1000,
            "stream": true
        }))
        .send()
        .await
        .expect("send");
    assert_eq!(resp.status(), 200);
    assert!(!resp
        .chunk()
        .await
        .expect("chunk")
        .expect("a first frame")
        .is_empty());

    // Mid-stream: the same reservation is held at every level.
    let held = chain.spent();
    assert!(held[0] > 0, "the stream reserved nothing: {held:?}");
    assert!(held.iter().all(|&s| s == held[0]), "{held:?}");

    drop(resp);

    // Once the server sees the disconnect, every level keeps only what the
    // stream settled (the few frames it forwarded), the same everywhere,
    // and the rest of the reservation is given back.
    let mut settled = chain.spent();
    for _ in 0..250 {
        if settled[0] < held[0] {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        settled = chain.spent();
    }
    assert!(
        settled[0] < held[0],
        "never refunded: {held:?} -> {settled:?}"
    );
    assert!(
        settled.iter().all(|&s| s == settled[0]),
        "a level kept a reservation: {settled:?}"
    );
    // Settled once: nothing moves afterwards.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(chain.spent(), settled);
}
