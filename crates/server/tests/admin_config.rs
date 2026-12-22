//! Integration tests for `GET /admin/config` (ADR 010): master-key gating,
//! and the central design constraint that the response is the config file's
//! raw bytes, never a re-serialisation of the in-memory `Config` (which would
//! render environment overrides as if they were file content).

mod common;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwap;

use lumen_auth::crypto::MasterKey;
use lumen_auth::key::hash_key;
use lumen_auth::state::AuthState;
use lumen_auth::store::KeyStore;
use lumen_auth::usage::{spawn_usage_writer, UsageWriterConfig};
use lumen_providers::{http, Registry};
use lumen_server::auth::AuthRuntime;
use lumen_server::config::Config;
use lumen_server::config_source::{ConfigContext, DbSource};
use lumen_server::health::ProviderHealth;
use lumen_server::pricing::CostTable;
use lumen_server::reload::{spawn_config_reloader, ReloadTargets};
use lumen_server::resilience::ResilienceRuntime;
use lumen_server::webhooks::WebhookController;
use lumen_server::AppState;
use lumen_telemetry::{LatencyMetrics, Metrics, ReloadMetrics, TokenMetrics};
use serde_json::Value;
use tempfile::TempDir;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

const LIMIT: usize = 10 * 1024 * 1024;

/// The master key value (64 hex chars) used as the admin bearer token.
fn master() -> String {
    "a".repeat(64)
}

/// Name of the env var the harness config references via `api_key_env`.
/// Distinctive so it cannot race any other test in this workspace, and
/// deliberately NOT `LUMEN_`-prefixed: `Config::load` merges every
/// `LUMEN_`-prefixed env var as a config override via figment, and `Config`
/// denies unknown fields, so a `LUMEN_`-prefixed provider-key var here would
/// make every `Config::load` call in this file fail with "unknown field"
/// (only surfaces once a test exercises a real load, i.e. `PUT`'s
/// `ConfigContext::validate_document` - `GET` never calls `Config::load`).
const PROVIDER_KEY_ENV: &str = "TEST_PROVIDER_API_KEY";
/// The sentinel value exported under `PROVIDER_KEY_ENV`. Must never appear in
/// the rendered config: only the env var *name* is file content.
const PROVIDER_KEY_VALUE: &str = "sentinel-provider-secret";

/// `LUMEN_`-prefixed env var that `Config::load`'s figment merge genuinely
/// folds into a `Config` field: `Env::prefixed("LUMEN_").split("__")` maps
/// `LUMEN_SERVER__PORT` onto `server.port` (config.rs, `Config::load`), and
/// `config.rs`'s own `env_var_overrides_file_value` test proves this - it
/// sets exactly this var and asserts `cfg.server.port` changes to match.
/// Used here, set to a value the config file never mentions, to prove the
/// handler returns the raw file rather than a `Config` merged with env
/// overrides: a handler that round-tripped through `Config::load` and
/// re-serialized the result would leak this value into the response.
const ENV_OVERRIDE_PORT: &str = "LUMEN_SERVER__PORT";
/// The env override value for `ENV_OVERRIDE_PORT`. Distinct from `FILE_PORT`
/// and from `Config`'s own default port (8080), so its presence in the
/// response can only be explained by a merge that must not happen.
const ENV_OVERRIDE_PORT_VALUE: &str = "40404";
/// The port the harness config file specifies directly, distinct from
/// `ENV_OVERRIDE_PORT_VALUE` and from the default, so the response containing
/// it can only be explained by reading the file.
const FILE_PORT: &str = "7777";

/// Config file content the harness boots with: an explicit `server.port`
/// (see `FILE_PORT`) distinct from what the env override would set, and a
/// provider that resolves its key from `PROVIDER_KEY_ENV`, so the
/// "never expose a resolved value" test has something to resolve.
const CONFIG_TOML: &str = r#"# fleet config
[server]
port = 7777

[[providers]]
name = "test-provider"
kind = "openai"
api_key_env = "TEST_PROVIDER_API_KEY"

[[providers.models]]
id = "test-provider/gpt-4o"
capabilities = ["chat"]
"#;

struct Harness {
    base: String,
    client: reqwest::Client,
    /// Path of the on-disk config file `AppState::config_path` points at.
    config_path: std::path::PathBuf,
    /// Kept alive for the harness's lifetime: dropping it would delete
    /// `config_path` out from under the running server.
    _dir: TempDir,
}

impl Harness {
    /// GET an admin path with the master key.
    async fn get(&self, path: &str) -> reqwest::Response {
        self.client
            .get(format!("{}{path}", self.base))
            .bearer_auth(master())
            .send()
            .await
            .expect("send")
    }

    /// The current config hash, via GET.
    async fn current_hash(&self) -> String {
        let body: Value = self.get("/admin/config").await.json().await.expect("json");
        body["hash"].as_str().expect("hash").to_owned()
    }

    /// PUT a config document with an `If-Match` header.
    async fn put_config(&self, body: &str, if_match: &str) -> reqwest::Response {
        self.client
            .put(format!("{}/admin/config", self.base))
            .bearer_auth(master())
            .header("If-Match", if_match)
            .body(body.to_owned())
            .send()
            .await
            .expect("request sent")
    }

    /// PUT any admin path with a JSON body and an `If-Match` header (the
    /// granular provider/section endpoints, Task 8).
    async fn put_json(&self, path: &str, body: &Value, if_match: &str) -> reqwest::Response {
        self.client
            .put(format!("{}{path}", self.base))
            .bearer_auth(master())
            .header("If-Match", if_match)
            .json(body)
            .send()
            .await
            .expect("request sent")
    }

    /// DELETE any admin path with an `If-Match` header.
    async fn delete(&self, path: &str, if_match: &str) -> reqwest::Response {
        self.client
            .delete(format!("{}{path}", self.base))
            .bearer_auth(master())
            .header("If-Match", if_match)
            .send()
            .await
            .expect("request sent")
    }

    /// The config document the harness booted from.
    fn valid_config(&self) -> String {
        std::fs::read_to_string(&self.config_path).expect("read config")
    }
}

/// The same minimal registry the other admin test suites use: no providers
/// configured, since these tests only exercise the admin config route.
fn registry() -> Arc<Registry> {
    common::empty_registry()
}

/// Spawn an auth-enabled gateway booted against a real config file on disk.
async fn spawn_admin(registry: Arc<Registry>) -> Harness {
    spawn_admin_with_config(registry, CONFIG_TOML).await
}

/// Like [`spawn_admin`], but with caller-supplied config file content: used
/// by the Task 8 granular-endpoint tests that need a document shape
/// `CONFIG_TOML` does not provide (e.g. two providers with a fallback
/// between their models).
async fn spawn_admin_with_config(registry: Arc<Registry>, config_toml: &str) -> Harness {
    init_env();
    let dir = TempDir::new().expect("create temp dir");
    let config_path = dir.path().join("lumen.toml");
    std::fs::write(&config_path, config_toml).expect("write config file");

    let state = admin_state(registry)
        .await
        .with_config_context(Arc::new(ConfigContext::file(config_path.clone())));
    let base = common::spawn_state(state, LIMIT).await;

    Harness {
        base,
        client: reqwest::Client::new(),
        config_path,
        _dir: dir,
    }
}

/// Like [`spawn_admin`], but with the real hot reloader armed over the config
/// file, sharing the provider-health registry with the served state: what
/// `main.rs` wires, minus the parts these tests do not observe.
async fn spawn_admin_with_reloader() -> Harness {
    init_env();
    let dir = TempDir::new().expect("create temp dir");
    let config_path = dir.path().join("lumen.toml");
    std::fs::write(&config_path, CONFIG_TOML).expect("write config file");

    let config = Config::load(&config_path).expect("boot config loads");
    let registry = Arc::new(
        Registry::build(
            config.provider_specs(),
            http::build_client(),
            Duration::from_secs(300),
        )
        .expect("registry"),
    );
    let names: Vec<String> = config.providers.iter().map(|p| p.name.clone()).collect();
    let health = Arc::new(ProviderHealth::with_providers(&names));
    let ctx = Arc::new(ConfigContext::file(config_path.clone()));
    let trigger = Arc::new(Notify::new());
    let targets = ReloadTargets {
        registry: Arc::clone(&registry),
        pricing: Arc::new(ArcSwap::from_pointee(CostTable::default())),
        resilience: Arc::new(ResilienceRuntime::defaults()),
        metrics: ReloadMetrics::register(&Metrics::new()).expect("reload metrics"),
        key_backfill: Arc::new(ArcSwap::from_pointee(HashMap::new())),
        key_source: None,
        auth_knobs: None,
        webhooks: None,
        auth_runtime: None,
        image_fetch: None,
        image_rescale: None,
        token_counter: None,
        health: Some(Arc::clone(&health)),
        team_pools: None,
    };
    spawn_config_reloader(Arc::clone(&ctx), targets, Arc::clone(&trigger));

    let state = admin_state(registry)
        .await
        .with_config_context(ctx)
        .with_health(health)
        .with_reload_trigger(trigger);
    let base = common::spawn_state(state, LIMIT).await;

    Harness {
        base,
        client: reqwest::Client::new(),
        config_path,
        _dir: dir,
    }
}

/// Export the env vars the harness config references.
///
/// Written exactly once per process, before any server in this file can
/// start. `set_var` is not merely "racy with other tests that also write":
/// `PUT /admin/config` calls `Config::load` on a blocking worker, which
/// READS the environment, so a concurrent test entering `spawn_admin` and
/// writing it is the classic setenv/getenv data race. Setting the same
/// value twice does not make that safe, because the race is write-vs-read,
/// not write-vs-write. `Once` removes the writes after the first.
fn init_env() {
    static ENV_ONCE: std::sync::Once = std::sync::Once::new();
    ENV_ONCE.call_once(|| {
        // Distinctive var name (see `PROVIDER_KEY_ENV` doc comment) so setting
        // it process-wide cannot collide with any other test in the workspace.
        std::env::set_var(PROVIDER_KEY_ENV, PROVIDER_KEY_VALUE);
        // Genuinely merges into `Config.server.port` via figment (see
        // `ENV_OVERRIDE_PORT` doc comment).
        std::env::set_var(ENV_OVERRIDE_PORT, ENV_OVERRIDE_PORT_VALUE);
    });
}

/// An auth-enabled state over an in-memory store, with no config context yet.
async fn admin_state(registry: Arc<Registry>) -> AppState {
    let store = KeyStore::in_memory().await.expect("open store");
    let groups = store.load_groups().await.expect("load groups");
    let entries = store.load_auth_entries().await.expect("load entries");
    let keys = AuthState::load(groups, entries);
    let runtime = Arc::new(AuthRuntime {
        keys,
        store: store.clone(),
        admin_token_hash: hash_key(&master()),
        master: Some(MasterKey::from_env_value(&master()).expect("master key")),
    });
    let (logger, _writer) = spawn_usage_writer(
        store.clone(),
        UsageWriterConfig {
            capacity: 64,
            batch_max: 500,
            flush_interval: Duration::from_millis(25),
        },
    );

    let metrics = Metrics::new();
    let tokens = TokenMetrics::register(&metrics, &[]).expect("register token metrics");
    let latency = LatencyMetrics::register(&metrics).expect("register latency metrics");
    AppState::new(metrics, registry, tokens, latency)
        .with_auth(Arc::clone(&runtime))
        .with_usage(logger)
}

#[tokio::test]
async fn get_config_requires_the_master_key() {
    let h = spawn_admin(registry()).await;
    let response = h
        .client
        .get(format!("{}/admin/config", h.base))
        .send()
        .await
        .expect("request sent");
    assert_eq!(response.status(), 401);
}

#[tokio::test]
async fn get_config_returns_the_file_bytes_verbatim() {
    let h = spawn_admin(registry()).await;
    let on_disk = std::fs::read_to_string(&h.config_path).expect("read config");

    let body: Value = h.get("/admin/config").await.json().await.expect("json");
    assert_eq!(
        body["config"].as_str().expect("config string"),
        on_disk,
        "the operator sees the file, not a re-serialised merge of file and env"
    );
    assert_eq!(body["hash"].as_str().expect("hash").len(), 64);
}

#[tokio::test]
async fn get_config_never_exposes_a_resolved_provider_key() {
    // The harness config sets api_key_env = "TEST_PROVIDER_API_KEY" and the
    // harness exports that variable with a sentinel value.
    let h = spawn_admin(registry()).await;
    let body: Value = h.get("/admin/config").await.json().await.expect("json");
    let rendered = body["config"].as_str().expect("config string");
    assert!(
        !rendered.contains(PROVIDER_KEY_VALUE),
        "the config exposes the env var NAME, never its resolved value"
    );
    assert!(rendered.contains(PROVIDER_KEY_ENV));
}

#[tokio::test]
async fn get_config_never_exposes_a_merged_env_override() {
    // `ENV_OVERRIDE_PORT` (`LUMEN_SERVER__PORT`) genuinely merges into
    // `Config.server.port` via figment (see its doc comment and
    // `config.rs`'s `env_var_overrides_file_value` test) - unlike the
    // provider-key case above, there is a real code path (`Config::load`
    // followed by re-serializing the merged struct) that WOULD leak this
    // value into the response. The file itself says `port = 7777`
    // (`FILE_PORT`), never `ENV_OVERRIDE_PORT_VALUE`, so this test can only
    // pass if the handler returns the file's own bytes.
    let h = spawn_admin(registry()).await;
    let body: Value = h.get("/admin/config").await.json().await.expect("json");
    let rendered = body["config"].as_str().expect("config string");
    assert!(
        !rendered.contains(ENV_OVERRIDE_PORT_VALUE),
        "an env override merged into `Config` must never leak into the file \
         contents returned to the operator"
    );
    assert!(
        rendered.contains(FILE_PORT),
        "the file's own value must still be present"
    );
}

#[tokio::test]
async fn put_config_rejects_invalid_toml_and_leaves_the_file_untouched() {
    let h = spawn_admin(registry()).await;
    let before = std::fs::read(&h.config_path).expect("read config");
    let hash = h.current_hash().await;

    let response = h.put_config("this is not valid toml {{{", &hash).await;
    assert_eq!(response.status(), 400);

    let after = std::fs::read(&h.config_path).expect("read config");
    assert_eq!(before, after, "a rejected apply must not touch the file");
}

/// Regression coverage for a leak `put_config_rejection_names_the_field_but_not_the_staging_path`
/// (below) does not exercise: that test's payload fails `Config::validate`
/// (a hand-written, path-free message), never `figment`'s own TOML parser.
/// A genuine TOML syntax error goes through `ConfigError::Parse`, whose
/// `message` used to be `figment::Error::to_string()` verbatim - and
/// figment's own `Display` appends `" in {source} {name}"`, where `source`
/// is the path it actually read, i.e. the staged `.tmp` file here, never
/// anything the operator wrote. The offending line/column must still come
/// through: the fix is to stop leaking the path, not to blank the message.
#[tokio::test]
async fn put_config_rejects_invalid_toml_without_leaking_the_staging_path() {
    let h = spawn_admin(registry()).await;
    let hash = h.current_hash().await;

    let response = h.put_config("this is not valid toml {{{", &hash).await;
    assert_eq!(response.status(), 400);
    let body: Value = response.json().await.expect("json");
    let message = body["error"]["message"].as_str().expect("message");

    let config_dir = h
        .config_path
        .parent()
        .expect("a parent directory")
        .to_string_lossy()
        .into_owned();
    assert!(
        !message.contains(&config_dir) && !message.contains(".tmp"),
        "the response must not leak the staging file's filesystem path: {message}"
    );
    assert!(
        message.to_lowercase().contains("line"),
        "the operator must still learn where the document is malformed: {message}"
    );
}

/// Finding 3: `PUT /admin/config` must not widen the live file's Unix
/// permissions. `std::fs::File::create` (used to stage the submitted bytes)
/// always creates with mode `0o666 & !umask`, and the rename makes the live
/// file inherit whatever mode the STAGED file has, not the original's - so
/// an operator-hardened `0600` config would otherwise become `0644` (or
/// looser) on the very first successful apply through this route.
#[cfg(unix)]
#[tokio::test]
async fn put_config_preserves_unix_permissions_across_a_successful_apply() {
    use std::os::unix::fs::PermissionsExt;

    let h = spawn_admin(registry()).await;
    std::fs::set_permissions(&h.config_path, std::fs::Permissions::from_mode(0o600))
        .expect("chmod 0600");
    let hash = h.current_hash().await;

    let updated = format!("{}\n# applied by the console\n", h.valid_config());
    let response = h.put_config(&updated, &hash).await;
    assert_eq!(response.status(), 204);

    let mode = std::fs::metadata(&h.config_path)
        .expect("stat config")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(
        mode, 0o600,
        "an apply must not widen the config file's permissions"
    );
}

#[tokio::test]
async fn put_config_rejects_a_config_the_registry_cannot_build() {
    let h = spawn_admin(registry()).await;
    let before = std::fs::read(&h.config_path).expect("read config");
    let hash = h.current_hash().await;

    // A keyless provider with no base_url passes Config::validate and is only
    // caught when the registry is built. `kind = "vllm"` has no built-in
    // default base URL (unlike `"openai"`, which falls back to
    // api.openai.com and would pass registry construction too), so this is
    // the shape that actually exercises `RegistryError::MissingBaseUrl`.
    // `[server] port = 7777` is repeated verbatim (matching the harness's
    // own file) so this candidate exercises the registry-build rejection
    // specifically, not the boot-layer guard - an omitted `[server]` block
    // would resolve to the DEFAULT port (8080), which differs from the
    // harness's explicit 7777 and would be refused earlier, for the wrong
    // reason, by `boot_layer_diff`.
    let bad = r#"
[server]
port = 7777

[[providers]]
name = "nowhere"
kind = "vllm"
[[providers.models]]
id = "nowhere/m"
capabilities = ["chat"]
"#;
    let response = h.put_config(bad, &hash).await;
    assert_eq!(response.status(), 400);
    assert_eq!(
        std::fs::read(&h.config_path).expect("read config"),
        before,
        "registry rejection must also leave the file untouched"
    );
}

#[tokio::test]
async fn put_config_rejects_a_stale_if_match() {
    let h = spawn_admin(registry()).await;
    let before = std::fs::read(&h.config_path).expect("read config");

    let response = h
        .put_config(&h.valid_config(), "0".repeat(64).as_str())
        .await;
    assert_eq!(response.status(), 412);
    let body: Value = response.json().await.expect("json");
    assert_eq!(
        body["error"]["code"].as_str().expect("code"),
        "LM-1004",
        "a stale If-Match must be distinguishable from a plain LM-1001 400"
    );
    assert_eq!(
        std::fs::read(&h.config_path).expect("read config"),
        before,
        "a lost-update guard must not apply the write it refused"
    );
}

/// Regression coverage for ADR 012 task 1's `ConfigSource` extraction: the
/// hash check must still run BEFORE the submitted body is ever staged or
/// validated, exactly like the pre-extraction inline sequence did. A request
/// that is both stale AND semantically invalid must fail on staleness alone
/// (412 `LM-1004`) - not 400, and not after writing anything to disk - the
/// same way a request that is only stale (never even glanced at the body) has
/// always behaved.
#[tokio::test]
async fn put_config_stale_if_match_wins_over_an_invalid_body() {
    let h = spawn_admin(registry()).await;
    let before = std::fs::read(&h.config_path).expect("read config");

    let response = h
        .put_config("this is not valid toml {{{", "0".repeat(64).as_str())
        .await;
    assert_eq!(
        response.status(),
        412,
        "staleness must be checked before the body is validated"
    );
    let body: Value = response.json().await.expect("json");
    assert_eq!(
        body["error"]["code"].as_str().expect("code"),
        "LM-1004",
        "a stale If-Match must win over an invalid body, not be masked by it"
    );
    assert_eq!(
        std::fs::read(&h.config_path).expect("read config"),
        before,
        "a request rejected as stale must never touch the live file"
    );

    let dir = h.config_path.parent().expect("a parent directory");
    let strays: Vec<_> = std::fs::read_dir(dir)
        .expect("read dir")
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().contains(".tmp"))
        .collect();
    assert!(
        strays.is_empty(),
        "a stale rejection must fail before staging anything, invalid body or not"
    );
}

#[tokio::test]
async fn put_config_requires_an_if_match_header() {
    // 400, not 428: a missing header is a malformed request like any other,
    // and the console always sends one. 412 is reserved for a STALE hash,
    // which the console must distinguish because it retries after re-reading.
    let h = spawn_admin(registry()).await;
    let response = h
        .client
        .put(format!("{}/admin/config", h.base))
        .bearer_auth(master())
        .body(h.valid_config())
        .send()
        .await
        .expect("request sent");
    assert_eq!(response.status(), 400);
}

#[tokio::test]
async fn put_config_applies_a_valid_document_and_keeps_a_backup() {
    let h = spawn_admin(registry()).await;
    let before = std::fs::read_to_string(&h.config_path).expect("read config");
    let hash = h.current_hash().await;

    let updated = format!("{before}\n# applied by the console\n");
    let response = h.put_config(&updated, &hash).await;
    assert_eq!(response.status(), 204);

    assert_eq!(
        std::fs::read_to_string(&h.config_path).expect("read config"),
        updated
    );

    let backup = h.config_path.with_extension("toml.bak");
    assert_eq!(
        std::fs::read_to_string(&backup).expect("read backup"),
        before,
        "the previous document is kept so the console can offer a revert"
    );
}

#[tokio::test]
async fn put_config_leaves_no_temporary_file_behind() {
    let h = spawn_admin(registry()).await;
    let hash = h.current_hash().await;
    let _ = h.put_config("not toml at all {{{", &hash).await;

    let dir = h.config_path.parent().expect("a parent directory");
    let strays: Vec<_> = std::fs::read_dir(dir)
        .expect("read dir")
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().contains(".tmp"))
        .collect();
    assert!(
        strays.is_empty(),
        "a rejected apply must clean up its staging file"
    );
}

/// Regression coverage for a check-then-rename race: an unsynchronised
/// handler could let two concurrent `PUT`s both pass the `If-Match` check
/// against the same pre-apply hash and then clobber each other's staged
/// bytes before either validated, so a caller could receive `204` while a
/// DIFFERENT document is what actually went live. `If-Match`'s whole reason
/// to exist is that two operators editing at once cannot silently lose one
/// edit, so this must hold under real concurrency, not just sequentially.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn put_config_serializes_concurrent_applies_no_lost_update() {
    let h = spawn_admin(registry()).await;
    let before = h.valid_config();
    let hash = h.current_hash().await;

    let doc_a = format!("{before}\n# applied by operator A\n");
    let doc_b = format!("{before}\n# applied by operator B\n");

    let (resp_a, resp_b) = tokio::join!(h.put_config(&doc_a, &hash), h.put_config(&doc_b, &hash));
    let status_a = resp_a.status();
    let status_b = resp_b.status();

    // Exactly one racing apply wins (204); the other must observe that the
    // hash already moved and be refused as stale (412) - never both
    // succeeding (a lost update) and never both failing (a live apply
    // starved out by its own race).
    let successes = [status_a, status_b]
        .into_iter()
        .filter(|s| *s == 204)
        .count();
    let stale = [status_a, status_b]
        .into_iter()
        .filter(|s| *s == 412)
        .count();
    assert_eq!(
        (successes, stale),
        (1, 1),
        "expected exactly one winner and one stale rejection, got {status_a} and {status_b}"
    );

    let landed = std::fs::read_to_string(&h.config_path).expect("read config");
    let winner = if status_a == 204 { &doc_a } else { &doc_b };
    assert_eq!(
        &landed, winner,
        "the live file must exactly equal the document reported as applied, \
         never a mix of the two racing writes"
    );
}

#[tokio::test]
async fn put_config_rejection_names_the_field_but_not_the_staging_path() {
    // A semantic validation failure (never a TOML parse error, so the
    // message comes from `Config::validate`, which is exactly where a
    // `ConfigError::Validation { path, message }` used to leak `path` -
    // the staged `.tmp` file's full filesystem path - into the client
    // response.
    let h = spawn_admin(registry()).await;
    let hash = h.current_hash().await;

    // A duplicate provider name (not under `[server]`, so it cannot be
    // masked by the harness's `LUMEN_SERVER__PORT` env override the way
    // `server.port = 0` would be). `[server] port = 7777` is repeated
    // verbatim so this candidate exercises the semantic-validation rejection
    // specifically, not the boot-layer guard - an omitted `[server]` block
    // would resolve to the default port (8080) and be refused earlier, for
    // the wrong reason, by `boot_layer_diff`.
    let bad = r#"
[server]
port = 7777

[[providers]]
name = "dup"
kind = "openai"
[[providers.models]]
id = "dup/a"
capabilities = ["chat"]

[[providers]]
name = "dup"
kind = "openai"
[[providers.models]]
id = "dup/b"
capabilities = ["chat"]
"#;
    let response = h.put_config(bad, &hash).await;
    assert_eq!(response.status(), 400);
    let body: Value = response.json().await.expect("json");
    let message = body["error"]["message"].as_str().expect("message");

    assert!(
        message.contains("dup"),
        "the operator must still learn which field was rejected: {message}"
    );
    let config_dir = h
        .config_path
        .parent()
        .expect("a parent directory")
        .to_string_lossy()
        .into_owned();
    assert!(
        !message.contains(&config_dir) && !message.contains(".tmp"),
        "the response must not leak the staging file's filesystem path: {message}"
    );
}

// ---- File mode: boot-layer guard (Task 6) ----------------------------------

/// (a) A PUT that changes `server.port` (a boot-layer field, ADR 012 §1) is
/// refused with `LM-1001` naming the changed key: only a restart picks up a
/// new bind port, and this route promises everything it accepts applies
/// immediately.
#[tokio::test]
async fn put_config_rejects_a_changed_restart_only_key() {
    let h = spawn_admin(registry()).await;
    let before = std::fs::read(&h.config_path).expect("read config");
    let hash = h.current_hash().await;

    let changed_port = h.valid_config().replace("port = 7777", "port = 9999");
    assert_ne!(
        changed_port,
        h.valid_config(),
        "the replacement must actually apply"
    );

    let response = h.put_config(&changed_port, &hash).await;
    assert_eq!(response.status(), 400);
    let body: Value = response.json().await.expect("json");
    assert_eq!(body["error"]["code"].as_str().expect("code"), "LM-1001");
    let message = body["error"]["message"].as_str().expect("message");
    assert!(
        message.contains("server.port"),
        "the rejection must name the changed boot-layer key: {message}"
    );
    assert_eq!(
        std::fs::read(&h.config_path).expect("read config"),
        before,
        "a boot-layer rejection must leave the file untouched"
    );
}

/// (b) A PUT whose `[server]` block is byte-for-byte UNCHANGED, but which
/// adds a new `[[providers]]` entry (a dynamic-layer change), is accepted:
/// the whole file is the candidate in file mode, so an unchanged boot block
/// must not itself trigger the restart-only guard.
#[tokio::test]
async fn put_config_accepts_an_unchanged_boot_layer_with_a_new_provider() {
    let h = spawn_admin(registry()).await;
    let hash = h.current_hash().await;

    let updated = format!(
        "{}\n[[providers]]\nname = \"second\"\nkind = \"openai\"\n[[providers.models]]\nid = \"second/m2\"\ncapabilities = [\"chat\"]\n",
        h.valid_config()
    );
    let response = h.put_config(&updated, &hash).await;
    assert_eq!(response.status(), 204);
    assert_eq!(
        std::fs::read_to_string(&h.config_path).expect("read config"),
        updated
    );
}

// ---- DB mode: GET/PUT /admin/config over ConfigContext::db (Task 6) -------

/// A thin harness mirroring [`Harness`] but over a `ConfigContext::db`, so
/// the db-mode config pipeline can be exercised the same way the file-mode
/// tests above exercise `Harness`.
struct DbHarness {
    base: String,
    client: reqwest::Client,
    /// Kept alive for the harness's lifetime: `boot_path` lives inside this
    /// directory, and db-mode `validate_document`/`load_config` read it off
    /// disk (`Config::load_with_dynamic`) on every PUT - dropping the
    /// directory early would make every apply fail with a missing boot file.
    _dir: TempDir,
}

impl DbHarness {
    async fn get(&self, path: &str) -> reqwest::Response {
        self.client
            .get(format!("{}{path}", self.base))
            .bearer_auth(master())
            .send()
            .await
            .expect("send")
    }

    async fn current_hash(&self) -> String {
        let body: Value = self.get("/admin/config").await.json().await.expect("json");
        body["hash"].as_str().expect("hash").to_owned()
    }

    async fn put_config(&self, body: &str, if_match: &str) -> reqwest::Response {
        self.client
            .put(format!("{}/admin/config", self.base))
            .bearer_auth(master())
            .header("If-Match", if_match)
            .body(body.to_owned())
            .send()
            .await
            .expect("request sent")
    }
}

/// Build an auth-enabled `AppState` over a `ConfigContext::db`, so the
/// db-mode config pipeline can be exercised without ever going through
/// `main.rs`'s boot sequence. The boot file sets `auth.enabled = true` only
/// (no `[server]` block, so it never contributes a boot-layer key to a
/// `boot_layer_diff` - see the module doc comment on that function: the diff
/// only ever compares the two DOCUMENT TEXTS being loaded/applied through
/// `ConfigSource`, never `ctx.boot_path` on disk).
async fn spawn_admin_db_mode(registry: Arc<Registry>) -> DbHarness {
    let store = KeyStore::in_memory().await.expect("open store");
    let groups = store.load_groups().await.expect("load groups");
    let entries = store.load_auth_entries().await.expect("load entries");
    let keys = AuthState::load(groups, entries);
    let runtime = Arc::new(AuthRuntime {
        keys,
        store: store.clone(),
        admin_token_hash: hash_key(&master()),
        master: Some(MasterKey::from_env_value(&master()).expect("master key")),
    });

    let dir = TempDir::new().expect("create temp dir");
    let boot_path = dir.path().join("boot.toml");
    std::fs::write(&boot_path, "[auth]\nenabled = true\n").expect("write boot file");
    let ctx = Arc::new(ConfigContext::db(boot_path, DbSource::new(store)));

    let metrics = Metrics::new();
    let tokens = TokenMetrics::register(&metrics, &[]).expect("register token metrics");
    let latency = LatencyMetrics::register(&metrics).expect("register latency metrics");
    let state = AppState::new(metrics, registry, tokens, latency)
        .with_auth(runtime)
        .with_config_context(ctx);
    let base = common::spawn_state(state, LIMIT).await;
    DbHarness {
        base,
        client: reqwest::Client::new(),
        _dir: dir,
    }
}

/// A valid dynamic-only document: no boot-layer keys at all, matching what a
/// well-behaved db-mode candidate always looks like.
const DB_MODE_VALID_DOC: &str = r#"
[[providers]]
name = "db-provider"
kind = "openai"
[[providers.models]]
id = "db-provider/gpt-4o"
capabilities = ["chat"]
"#;

#[tokio::test]
async fn get_config_returns_empty_document_before_first_put_in_db_mode() {
    let h = spawn_admin_db_mode(registry()).await;
    let body: Value = h.get("/admin/config").await.json().await.expect("json");
    assert_eq!(body["config"].as_str().expect("config string"), "");
    assert_eq!(
        body["hash"].as_str().expect("hash"),
        lumen_server::config_source::empty_doc_hash(),
        "an empty document must hash the same way an empty file would"
    );
}

/// (c) The full db-mode round trip: GET before any PUT returns the empty
/// document and its hash; a PUT with that hash as `If-Match` applies and
/// returns 204; GET afterward returns exactly what was applied; and a second
/// PUT reusing the now-stale original hash is refused as `LM-1004`.
#[tokio::test]
async fn put_config_round_trips_in_db_mode() {
    let h = spawn_admin_db_mode(registry()).await;
    let empty_hash = h.current_hash().await;
    assert_eq!(empty_hash, lumen_server::config_source::empty_doc_hash());

    let response = h.put_config(DB_MODE_VALID_DOC, &empty_hash).await;
    assert_eq!(response.status(), 204);

    let body: Value = h.get("/admin/config").await.json().await.expect("json");
    assert_eq!(
        body["config"].as_str().expect("config string"),
        DB_MODE_VALID_DOC
    );
    let applied_hash = body["hash"].as_str().expect("hash").to_owned();
    assert_ne!(applied_hash, empty_hash);

    // Reusing the stale (pre-apply) hash must be refused, never silently
    // reapplied or accepted as a no-op.
    let stale_response = h.put_config(DB_MODE_VALID_DOC, &empty_hash).await;
    assert_eq!(stale_response.status(), 412);
    let stale_body: Value = stale_response.json().await.expect("json");
    assert_eq!(
        stale_body["error"]["code"].as_str().expect("code"),
        "LM-1004"
    );
}

/// (d) A db-mode candidate containing a boot-layer key (`[server] port`)
/// that differs from the built-in default is refused with the same
/// restart-only `LM-1001`, even though the current (empty) dynamic document
/// has no boot keys of its own to compare against - the comparison is
/// against the DEFAULT a boot-key-free document resolves to.
#[tokio::test]
async fn put_config_rejects_restart_only_boot_layer_keys_in_db_mode() {
    let h = spawn_admin_db_mode(registry()).await;
    let empty_hash = h.current_hash().await;

    let response = h.put_config("[server]\nport = 1\n", &empty_hash).await;
    assert_eq!(response.status(), 400);
    let body: Value = response.json().await.expect("json");
    assert_eq!(body["error"]["code"].as_str().expect("code"), "LM-1001");
    let message = body["error"]["message"].as_str().expect("message");
    assert!(
        message.contains("server.port"),
        "the rejection must name the changed boot-layer key: {message}"
    );

    // Confirm nothing was persisted: GET still reports the empty document.
    let after: Value = h.get("/admin/config").await.json().await.expect("json");
    assert_eq!(after["config"].as_str().expect("config string"), "");
}

/// In db mode the boot file is parsed before the database is open, so the
/// loader cannot know a stored `signing_key_env` name and keep it out of its
/// `LUMEN_` overlay: once the variable is exported, `deny_unknown_fields`
/// rejects it as config key `webhook_secret` and the process never reaches
/// the database. A db-mode document therefore may not name a
/// `LUMEN_`-prefixed variable, exactly like the stored `/admin/webhooks` row.
#[tokio::test]
async fn put_config_rejects_a_lumen_prefixed_signing_key_env_in_db_mode() {
    let h = spawn_admin_db_mode(registry()).await;
    let empty_hash = h.current_hash().await;

    let doc =
        "[webhooks]\nurl = \"https://b.example/e\"\nsigning_key_env = \"LUMEN_WEBHOOK_SECRET\"\n";
    let response = h.put_config(doc, &empty_hash).await;
    assert_eq!(response.status(), 400);
    let body: Value = response.json().await.expect("json");
    assert_eq!(body["error"]["code"].as_str().expect("code"), "LM-1001");
    let message = body["error"]["message"].as_str().expect("message");
    assert!(
        message.contains("signing_key_env") && message.contains("LUMEN_"),
        "the rejection must name the field and the prefix: {message}"
    );
    let after: Value = h.get("/admin/config").await.json().await.expect("json");
    assert_eq!(after["config"].as_str().expect("config string"), "");

    // The same block under a name outside the loader's namespace is fine.
    let doc = doc.replace("LUMEN_WEBHOOK_SECRET", "BILLING_WEBHOOK_SECRET");
    assert_eq!(h.put_config(&doc, &empty_hash).await.status(), 204);
}

/// Final-review fix wave, Finding 1: a candidate that sets a boot-layer key
/// EXPLICITLY to its own built-in default produces NO diff against
/// `boot_layer_diff` alone - in db mode the current (empty) document already
/// resolves every boot field to its default, so a candidate that names the
/// same default is indistinguishable from one that never mentioned the key.
/// But `Config::load_with_dynamic` merges the dynamic document OVER the boot
/// file on every restart, so the stored key would silently win regardless:
/// `auth.enabled = false` refuses to boot outright, a different `db_path`
/// under the covers would point at the wrong database, and `server.port =
/// 8080` would silently rebind. Each of the three cases below is refused
/// unconditionally, independent of whether the value differs from the
/// default - the dynamic document may never carry a boot-layer key at all.
#[tokio::test]
async fn put_config_rejects_a_boot_layer_key_in_db_mode_even_at_its_default_value() {
    let h = spawn_admin_db_mode(registry()).await;
    let empty_hash = h.current_hash().await;

    for (doc, key) in [
        ("[auth]\nenabled = false\n", "auth.enabled"),
        ("[auth]\ndb_path = \"lumen.db\"\n", "auth.db_path"),
        ("[server]\nport = 8080\n", "server"),
    ] {
        let response = h.put_config(doc, &empty_hash).await;
        assert_eq!(
            response.status(),
            400,
            "candidate {doc:?} (boot key at its own default) must still be refused"
        );
        let body: Value = response.json().await.expect("json");
        assert_eq!(body["error"]["code"].as_str().expect("code"), "LM-1001");
        let message = body["error"]["message"].as_str().expect("message");
        assert!(
            message.contains(key),
            "the rejection must name the offending boot-layer key {key}: {message}"
        );

        // Confirm nothing was persisted: GET still reports the empty document.
        let after: Value = h.get("/admin/config").await.json().await.expect("json");
        assert_eq!(after["config"].as_str().expect("config string"), "");
    }
}

// ---- Task 8: granular admin config endpoints (ADR 012) --------------------

/// A second file-mode fixture, distinct from [`CONFIG_TOML`]: two providers
/// whose models form a fallback dependency (the virtual model
/// `primary-model` falls back from `primary/primary-model` to
/// `backup-model`, owned by a different provider), used only by the
/// delete-still-referenced test below.
const FALLBACK_CONFIG_TOML: &str = r#"# fleet config
[[providers]]
name = "primary"
kind = "openai"

[[providers.models]]
id = "primary/primary-model"
upstream_id = "primary-model"
capabilities = ["chat"]

[[providers]]
name = "backup"
kind = "openai"

[[providers.models]]
id = "backup/backup-model"
capabilities = ["chat"]

[[virtual_models]]
id = "lumen/primary-model"
capability = "chat"
strategy = "fallback"
targets = [{ model = "primary/primary-model" }, { model = "backup/backup-model" }]
"#;

/// The `/admin` model routes enforce the `<provider>/<model>` rule: a bare
/// model id, or one with another provider's prefix, is `LM-1001` naming the
/// expected id, and nothing is applied.
#[tokio::test]
async fn put_provider_with_an_unprefixed_model_id_is_lm_1001() {
    let h = spawn_admin(registry()).await;
    let hash = h.current_hash().await;
    for (id, expected) in [
        ("gpt-4o-mini", "second/gpt-4o-mini"),
        ("openai/gpt-4o-mini", "second/openai/gpt-4o-mini"),
    ] {
        let provider = serde_json::json!({
            "name": "second",
            "kind": "openai",
            "models": [{"id": id, "capabilities": ["chat"]}]
        });
        let response = h
            .put_json("/admin/config/providers/second", &provider, &hash)
            .await;
        assert_eq!(response.status(), 400, "{id}");
        let body: Value = response.json().await.expect("json");
        assert_eq!(body["error"]["code"], "LM-1001");
        let message = body["error"]["message"].as_str().expect("message");
        assert!(message.contains(expected), "{message}");
        assert!(message.contains("lumen config migrate"), "{message}");
    }
    assert_eq!(h.current_hash().await, hash, "nothing was applied");

    // A bare virtual model id is refused the same way.
    let vm = serde_json::json!({
        "id": "chat", "capability": "chat", "strategy": "single",
        "targets": [{ "model": "test-provider/gpt-4o" }]
    });
    let response = h
        .put_json("/admin/config/virtual_models/chat", &vm, &hash)
        .await;
    assert_eq!(response.status(), 400);
    let body: Value = response.json().await.expect("json");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("<namespace>/<model>"),
        "{body}"
    );
}

/// (a) A `PUT` with a fresh hash applies (204); the new provider then shows
/// up in `GET /admin/config/providers`; and the whole-document `GET` still
/// contains the file's original comment - a granular edit is format
/// preserving, not a rewrite of the whole document.
#[tokio::test]
async fn put_provider_with_fresh_hash_applies_and_lists_it() {
    let h = spawn_admin(registry()).await;
    let hash = h.current_hash().await;

    let provider = serde_json::json!({
        "name": "second",
        "kind": "openai",
        "models": [
            {"id": "second/gpt-4o-mini", "capabilities": ["chat"]}
        ]
    });
    let response = h
        .put_json("/admin/config/providers/second", &provider, &hash)
        .await;
    assert_eq!(response.status(), 204);

    let list: Value = h
        .get("/admin/config/providers")
        .await
        .json()
        .await
        .expect("json");
    let names: Vec<&str> = list["providers"]
        .as_array()
        .expect("array")
        .iter()
        .map(|p| p["name"].as_str().expect("name"))
        .collect();
    assert!(
        names.contains(&"test-provider") && names.contains(&"second"),
        "providers: {names:?}"
    );

    let doc: Value = h.get("/admin/config").await.json().await.expect("json");
    let text = doc["config"].as_str().expect("config string");
    assert!(
        text.contains("# fleet config"),
        "a granular edit must preserve comments: {text}"
    );
    assert!(text.contains("\"second\""));
}

/// A model PUT with `disabled: true` keeps it in the provider, and the GET
/// returns the flag; re-enabling is a PUT without it. (That a disabled model
/// is not served is `tests/models.rs`.)
#[tokio::test]
async fn put_provider_can_disable_and_re_enable_a_model() {
    let h = spawn_admin(registry()).await;
    let provider = |disabled: bool| {
        let mut model = serde_json::json!({"id": "second/gpt-4o-mini", "capabilities": ["chat"]});
        if disabled {
            model["disabled"] = Value::Bool(true);
        }
        serde_json::json!({"name": "second", "kind": "openai", "models": [model]})
    };

    for disabled in [true, false] {
        let hash = h.current_hash().await;
        let response = h
            .put_json("/admin/config/providers/second", &provider(disabled), &hash)
            .await;
        assert_eq!(response.status(), 204);
        let doc: Value = h
            .get("/admin/config/providers/second")
            .await
            .json()
            .await
            .expect("json");
        let flag = doc["models"][0].get("disabled");
        if disabled {
            assert_eq!(flag, Some(&Value::Bool(true)), "{doc}");
        } else {
            assert!(flag.is_none(), "{doc}");
        }
    }
}

/// ADR 027 (D6, D7): `ocr_prompt` and `ocr_max_tokens` go through the admin
/// provider routes like any model field, validated by the shared pipeline.
/// The stored prompt is returned to the master key as written (as a virtual
/// model's preset prompt is), and a refusal never quotes it.
#[tokio::test]
async fn put_provider_validates_and_round_trips_the_chat_backed_ocr_fields() {
    const PROMPT: &str = "SENTINEL-OCR-PROMPT: transcribe the page.";
    let h = spawn_admin(registry()).await;
    let provider =
        |model: Value| serde_json::json!({"name": "second", "kind": "openai", "models": [model]});

    let refused = [
        serde_json::json!({"id": "second/ocr", "capabilities": ["ocr"], "ocr_prompt": "   "}),
        serde_json::json!({"id": "second/ocr", "capabilities": ["ocr"], "ocr_prompt": format!("SENTINEL-OCR-PROMPT{}", "x".repeat(32 * 1024))}),
        serde_json::json!({"id": "second/ocr", "capabilities": ["ocr"], "ocr_max_tokens": 0}),
        serde_json::json!({"id": "second/chat", "capabilities": ["chat"], "ocr_prompt": PROMPT}),
    ];
    for model in refused {
        let hash = h.current_hash().await;
        let response = h
            .put_json(
                "/admin/config/providers/second",
                &provider(model.clone()),
                &hash,
            )
            .await;
        assert_eq!(response.status(), 400, "{model}");
        let body: Value = response.json().await.expect("json");
        assert_eq!(body["error"]["code"], "LM-1001", "{body}");
        let message = body["error"]["message"].as_str().expect("message");
        assert!(message.contains("ocr_"), "{message}");
        assert!(!message.contains("SENTINEL"), "{message}");
    }

    let hash = h.current_hash().await;
    let model = serde_json::json!({
        "id": "second/ocr",
        "capabilities": ["chat", "ocr"],
        "modalities": ["text", "image"],
        "ocr_prompt": PROMPT,
        "ocr_max_tokens": 4096
    });
    let response = h
        .put_json("/admin/config/providers/second", &provider(model), &hash)
        .await;
    assert_eq!(response.status(), 204);
    let doc: Value = h
        .get("/admin/config/providers/second")
        .await
        .json()
        .await
        .expect("json");
    assert_eq!(doc["models"][0]["ocr_prompt"], PROMPT, "{doc}");
    assert_eq!(doc["models"][0]["ocr_max_tokens"], 4096, "{doc}");
}

/// (b) A stale `If-Match` on a provider `PUT` is `412` `LM-1004`; a missing
/// one is `400` `LM-1001` - the same distinction the whole-document `PUT`
/// makes.
#[tokio::test]
async fn put_provider_requires_a_fresh_if_match() {
    let h = spawn_admin(registry()).await;
    let provider = serde_json::json!({"name": "second", "kind": "openai"});

    let stale = h
        .put_json("/admin/config/providers/second", &provider, &"0".repeat(64))
        .await;
    assert_eq!(stale.status(), 412);
    let stale_body: Value = stale.json().await.expect("json");
    assert_eq!(
        stale_body["error"]["code"].as_str().expect("code"),
        "LM-1004"
    );

    let missing = h
        .client
        .put(format!("{}/admin/config/providers/second", h.base))
        .bearer_auth(master())
        .json(&provider)
        .send()
        .await
        .expect("request sent");
    assert_eq!(missing.status(), 400);
    let missing_body: Value = missing.json().await.expect("json");
    assert_eq!(
        missing_body["error"]["code"].as_str().expect("code"),
        "LM-1001"
    );

    // Neither rejected attempt may have been persisted.
    let list: Value = h
        .get("/admin/config/providers")
        .await
        .json()
        .await
        .expect("json");
    let names: Vec<&str> = list["providers"]
        .as_array()
        .expect("array")
        .iter()
        .map(|p| p["name"].as_str().expect("name"))
        .collect();
    assert!(!names.contains(&"second"), "providers: {names:?}");
}

/// The path `{name}` must equal the body's own `name` field, else `LM-1001`
/// (Task 8 route notes): retargeting a name mismatch silently would be a
/// confusing way to rename a provider.
#[tokio::test]
async fn put_provider_path_name_must_match_body_name() {
    let h = spawn_admin(registry()).await;
    let hash = h.current_hash().await;
    let provider = serde_json::json!({"name": "other-name", "kind": "openai"});

    let response = h
        .put_json("/admin/config/providers/second", &provider, &hash)
        .await;
    assert_eq!(response.status(), 400);
    let body: Value = response.json().await.expect("json");
    assert_eq!(body["error"]["code"].as_str().expect("code"), "LM-1001");
}

/// (c) Deleting a provider whose model is still a virtual model's fallback
/// target is refused: full validation runs inside `apply_document` and
/// rejects with `LM-1001` naming the dependent virtual model, exactly like
/// the whole-document `PUT` would. Nothing is persisted.
#[tokio::test]
async fn delete_provider_still_referenced_by_a_fallback_is_rejected() {
    let h = spawn_admin_with_config(registry(), FALLBACK_CONFIG_TOML).await;
    let hash = h.current_hash().await;

    let response = h.delete("/admin/config/providers/backup", &hash).await;
    assert_eq!(response.status(), 400);
    let body: Value = response.json().await.expect("json");
    assert_eq!(body["error"]["code"].as_str().expect("code"), "LM-1001");
    let message = body["error"]["message"].as_str().expect("message");
    assert!(
        message.contains("virtual model 'lumen/primary-model'"),
        "the rejection must name the dependent virtual model: {message}"
    );

    let list: Value = h
        .get("/admin/config/providers")
        .await
        .json()
        .await
        .expect("json");
    let names: Vec<&str> = list["providers"]
        .as_array()
        .expect("array")
        .iter()
        .map(|p| p["name"].as_str().expect("name"))
        .collect();
    assert!(
        names.contains(&"backup"),
        "a rejected delete must not persist: {names:?}"
    );
}

/// (d) `PUT /admin/config/tokenizer {"mode":"accurate"}` applies (204), and
/// the whole-document `GET` afterward contains `mode = "accurate"`.
#[tokio::test]
async fn put_tokenizer_section_applies_and_shows_in_whole_document() {
    let h = spawn_admin(registry()).await;
    let hash = h.current_hash().await;

    let response = h
        .put_json(
            "/admin/config/tokenizer",
            &serde_json::json!({"mode": "accurate"}),
            &hash,
        )
        .await;
    assert_eq!(response.status(), 204);

    let doc: Value = h.get("/admin/config").await.json().await.expect("json");
    let text = doc["config"].as_str().expect("config string");
    assert!(text.contains("mode = \"accurate\""), "{text}");

    let section: Value = h
        .get("/admin/config/tokenizer")
        .await
        .json()
        .await
        .expect("json");
    assert_eq!(
        section["tokenizer"]["mode"].as_str().expect("mode"),
        "accurate"
    );
    assert_eq!(section["hash"].as_str().expect("hash").len(), 64);
}

/// (e) `PUT /admin/config/auth` carries only the two hot-reloadable knobs
/// (`flush_interval_ms`, `retention_days`). A body naming any boot-layer
/// `[auth]` key - `db_path`, `enabled`, or one of the usage-log channel knobs,
/// which size a channel fixed at startup - is `400` `LM-1001` via
/// `AuthDynamicKnobs`'s `deny_unknown_fields`, never accepted-then-ignored.
/// The two-knob body is accepted and grafted into the existing `[auth]`
/// table.
#[tokio::test]
async fn put_auth_section_rejects_boot_layer_fields_but_accepts_the_two_knobs() {
    let h = spawn_admin(registry()).await;
    let hash = h.current_hash().await;

    for (key, value) in [
        (
            "db_path",
            serde_json::json!("/tmp/should-not-be-allowed.db"),
        ),
        ("enabled", serde_json::json!(true)),
        ("usage_channel_capacity", serde_json::json!(100)),
        ("usage_batch_max", serde_json::json!(50)),
        ("usage_flush_ms", serde_json::json!(500)),
    ] {
        let mut body = serde_json::json!({"flush_interval_ms": 5000, "retention_days": 30});
        body[key] = value;
        let response = h.put_json("/admin/config/auth", &body, &hash).await;
        assert_eq!(response.status(), 400, "{key} must be refused");
        let body: Value = response.json().await.expect("json");
        assert_eq!(body["error"]["code"].as_str().expect("code"), "LM-1001");
    }

    let valid_body = serde_json::json!({"flush_interval_ms": 5000, "retention_days": 30});
    let ok = h.put_json("/admin/config/auth", &valid_body, &hash).await;
    assert_eq!(ok.status(), 204);

    let doc: Value = h.get("/admin/config").await.json().await.expect("json");
    let text = doc["config"].as_str().expect("config string");
    assert!(text.contains("flush_interval_ms = 5000"), "{text}");
}

/// `[telemetry]` is boot-layer (its label allowlist is fixed when the
/// Prometheus metrics are registered), so it has no granular route, and a
/// whole-document PUT changing it is refused as restart-only.
#[tokio::test]
async fn telemetry_is_restart_only() {
    let h = spawn_admin(registry()).await;
    assert_eq!(h.get("/admin/config/telemetry").await.status(), 404);

    let hash = h.current_hash().await;
    let candidate = format!("{CONFIG_TOML}\n[telemetry]\nmetadata_labels = [\"tenant\"]\n");
    let response = h.put_config(&candidate, &hash).await;
    assert_eq!(response.status(), 400);
    let body: Value = response.json().await.expect("json");
    let message = body["error"]["message"].as_str().expect("message");
    assert!(message.contains("telemetry.metadata_labels"), "{message}");
}

/// (f) An unknown `{section}` name is `404` `LM-1003` - the same code and
/// status the whole-document route fallback uses.
#[tokio::test]
async fn get_unknown_config_section_is_404() {
    let h = spawn_admin(registry()).await;
    let response = h.get("/admin/config/nope").await;
    assert_eq!(response.status(), 404);
    let body: Value = response.json().await.expect("json");
    assert_eq!(body["error"]["code"].as_str().expect("code"), "LM-1003");
}

#[tokio::test]
async fn list_providers_reports_name_kind_and_hash() {
    let h = spawn_admin(registry()).await;
    let list: Value = h
        .get("/admin/config/providers")
        .await
        .json()
        .await
        .expect("json");
    let providers = list["providers"].as_array().expect("array");
    assert_eq!(providers.len(), 1);
    assert_eq!(
        providers[0]["name"].as_str().expect("name"),
        "test-provider"
    );
    assert_eq!(providers[0]["kind"].as_str().expect("kind"), "openai");
    assert_eq!(list["hash"].as_str().expect("hash").len(), 64);
}

/// `GET .../providers/{name}` returns the full provider config, flattened,
/// plus `hash` - and, like the whole-document `GET`, never the resolved
/// secret behind `api_key_env`, only its name.
#[tokio::test]
async fn get_provider_by_name_returns_full_config_and_hash() {
    let h = spawn_admin(registry()).await;
    let doc: Value = h
        .get("/admin/config/providers/test-provider")
        .await
        .json()
        .await
        .expect("json");
    assert_eq!(doc["name"].as_str().expect("name"), "test-provider");
    assert_eq!(doc["kind"].as_str().expect("kind"), "openai");
    assert_eq!(
        doc["api_key_env"].as_str().expect("api_key_env"),
        PROVIDER_KEY_ENV
    );
    assert!(!doc.to_string().contains(PROVIDER_KEY_VALUE));
    assert_eq!(doc["hash"].as_str().expect("hash").len(), 64);
}

#[tokio::test]
async fn get_unknown_provider_is_404() {
    let h = spawn_admin(registry()).await;
    let response = h.get("/admin/config/providers/does-not-exist").await;
    assert_eq!(response.status(), 404);
    let body: Value = response.json().await.expect("json");
    assert_eq!(body["error"]["code"].as_str().expect("code"), "LM-1003");
}

/// `None` from `delete_provider` (no such name) is `404` BEFORE
/// `apply_document` ever runs - so this holds even with a fresh `If-Match`,
/// never a `412`.
#[tokio::test]
async fn delete_unknown_provider_is_404() {
    let h = spawn_admin(registry()).await;
    let hash = h.current_hash().await;
    let response = h
        .delete("/admin/config/providers/does-not-exist", &hash)
        .await;
    assert_eq!(response.status(), 404);
}

/// The `webhooks` section reports the `[webhooks]` block from the DOCUMENT
/// alone; absent, it is `null` (never the DB-backed `/admin/webhooks`
/// surface's view, which this route does not touch).
#[tokio::test]
async fn get_webhooks_section_is_null_when_absent_from_the_document() {
    let h = spawn_admin(registry()).await;
    let section: Value = h
        .get("/admin/config/webhooks")
        .await
        .json()
        .await
        .expect("json");
    assert!(section["webhooks"].is_null());
    assert_eq!(section["hash"].as_str().expect("hash").len(), 64);
}

/// `PUT /admin/config/webhooks` accepts the same `null` its GET reports for
/// an absent block, and removes the block: a webhooks block set through the
/// granular API can be cleared through it too.
#[tokio::test]
async fn put_webhooks_section_null_removes_the_block() {
    // `[webhooks]` requires auth (every budget event names a key or group).
    let h = spawn_admin_with_config(
        registry(),
        &format!("{CONFIG_TOML}\n[auth]\nenabled = true\n"),
    )
    .await;

    let hash = h.current_hash().await;
    let response = h
        .put_json(
            "/admin/config/webhooks",
            &serde_json::json!({"url": "https://hooks.example.com/lumen"}),
            &hash,
        )
        .await;
    assert_eq!(response.status(), 204);
    let section: Value = h
        .get("/admin/config/webhooks")
        .await
        .json()
        .await
        .expect("json");
    assert_eq!(
        section["webhooks"]["url"].as_str().expect("url"),
        "https://hooks.example.com/lumen"
    );

    let hash = h.current_hash().await;
    let response = h
        .put_json("/admin/config/webhooks", &Value::Null, &hash)
        .await;
    assert_eq!(response.status(), 204);
    let section: Value = h
        .get("/admin/config/webhooks")
        .await
        .json()
        .await
        .expect("json");
    assert!(section["webhooks"].is_null(), "{section}");
    let doc: Value = h.get("/admin/config").await.json().await.expect("json");
    assert!(
        !doc["config"]
            .as_str()
            .expect("config")
            .contains("[webhooks]"),
        "the block must be gone from the document"
    );
}

#[tokio::test]
async fn get_config_reports_where_each_provider_key_comes_from() {
    let h = spawn_admin(registry()).await;
    // GET reads the file on disk, so rewrite it with one provider per source.
    std::fs::write(
        &h.config_path,
        r#"
[[providers]]
name = "from-env"
kind = "openai"
api_key_env = "TEST_PROVIDER_API_KEY"

[[providers]]
name = "from-db"
kind = "cohere"
api_key_env = "LUMEN_TEST_UNSET_KEY_VAR"

[[providers]]
name = "no-key"
kind = "anthropic"
api_key_env = "LUMEN_TEST_UNSET_KEY_VAR"

[[providers]]
name = "local"
kind = "ollama"
base_url = "http://127.0.0.1:11434"
"#,
    )
    .expect("rewrite config");
    let stored = h
        .client
        .put(format!("{}/admin/provider-keys/from-db", h.base))
        .bearer_auth(master())
        .json(&serde_json::json!({ "key": "stored-secret" }))
        .send()
        .await
        .expect("send");
    assert_eq!(stored.status(), 204);

    let body: Value = h.get("/admin/config").await.json().await.expect("json");
    assert_eq!(
        body["key_sources"],
        serde_json::json!({
            "from-env": "env",
            "from-db": "stored",
            "no-key": "missing",
            "local": "not_required",
        })
    );
    let text = body.to_string();
    assert!(!text.contains("stored-secret") && !text.contains(PROVIDER_KEY_VALUE));
}

/// `key_sources` works off the dynamic document in db mode too: empty before
/// the first PUT, then one entry per provider in the stored document.
#[tokio::test]
async fn get_config_reports_key_sources_in_db_mode() {
    let h = spawn_admin_db_mode(registry()).await;
    let body: Value = h.get("/admin/config").await.json().await.expect("json");
    assert_eq!(body["key_sources"], serde_json::json!({}));

    let hash = h.current_hash().await;
    assert_eq!(h.put_config(DB_MODE_VALID_DOC, &hash).await.status(), 204);
    let body: Value = h.get("/admin/config").await.json().await.expect("json");
    assert_eq!(
        body["key_sources"],
        serde_json::json!({ "db-provider": "missing" })
    );
}

#[tokio::test]
async fn put_then_get_virtual_model_with_slash_in_id() {
    let h = spawn_admin(registry()).await;
    let hash = h.current_hash().await;
    let body = serde_json::json!({
        "id": "acme/chat", "capability": "chat", "strategy": "single",
        "targets": [{ "model": "test-provider/gpt-4o" }]
    });
    let put = h
        .put_json("/admin/config/virtual_models/acme%2Fchat", &body, &hash)
        .await;
    assert_eq!(put.status(), 204, "{}", put.text().await.unwrap());

    let got: Value = h
        .get("/admin/config/virtual_models/acme%2Fchat")
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(got["id"], "acme/chat");
    assert!(got["hash"].is_string());

    let plan: Value = h
        .get("/admin/config/virtual_models/acme%2Fchat/plan")
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(plan["plan"]["targets"][0]["virtual"], false);
    assert_eq!(plan["plan"]["targets"][0]["model"], "test-provider/gpt-4o");

    let list: Value = h
        .get("/admin/config/virtual_models")
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(list["virtual_models"][0]["id"], "acme/chat");
    assert_eq!(list["virtual_models"][0]["strategy"], "single");

    // The granular edit is format preserving.
    let doc: Value = h.get("/admin/config").await.json().await.unwrap();
    assert!(doc["config"].as_str().unwrap().contains("# fleet config"));
}

#[tokio::test]
async fn invalid_virtual_models_and_dangling_deletes_are_lm_1001() {
    let h = spawn_admin(registry()).await;
    let hash = h.current_hash().await;
    let bad = serde_json::json!({ "id": "lumen/v", "capability": "chat", "strategy": "single", "targets": [{ "model": "test-provider/ghost" }] });
    let resp = h
        .put_json("/admin/config/virtual_models/lumen%2Fv", &bad, &hash)
        .await;
    assert_eq!(resp.status(), 400);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["error"]["code"], "LM-1001");
    assert!(
        body["error"]["message"].as_str().unwrap().contains("ghost"),
        "{body}"
    );

    let good = serde_json::json!({ "id": "lumen/v", "capability": "chat", "strategy": "single", "targets": [{ "model": "test-provider/gpt-4o" }] });
    assert_eq!(
        h.put_json("/admin/config/virtual_models/lumen%2Fv", &good, &hash)
            .await
            .status(),
        204
    );

    // Deleting the provider that owns `test-provider/gpt-4o` would orphan `lumen/v`.
    let hash = h.current_hash().await;
    let resp = h
        .delete("/admin/config/providers/test-provider", &hash)
        .await;
    assert_eq!(resp.status(), 400);
    let body: Value = resp.json().await.unwrap();
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("virtual model 'lumen/v'"),
        "{body}"
    );

    let mismatch = h
        .put_json("/admin/config/virtual_models/other", &good, &hash)
        .await;
    assert_eq!(mismatch.status(), 400);
    assert_eq!(
        h.get("/admin/config/virtual_models/nope").await.status(),
        404
    );
    assert_eq!(
        h.delete("/admin/config/virtual_models/nope", &hash)
            .await
            .status(),
        404
    );
}

/// A JSON `null` has no TOML spelling: a body carrying one inside `when`,
/// `overrides.set` or `overrides.default` (nested included) is a client
/// error naming the field, never a 500 (STRICT rule 8).
#[tokio::test]
async fn a_json_null_in_a_virtual_model_body_is_lm_1001() {
    let h = spawn_admin(registry()).await;
    let hash = h.current_hash().await;
    let bodies = [
        (
            serde_json::json!({ "id": "v", "capability": "chat", "strategy": "switch", "targets": [
                { "model": "gpt-4o", "when": { "group": null } }, { "model": "gpt-4o" } ] }),
            "targets[0].when.group",
        ),
        (
            serde_json::json!({ "id": "v", "capability": "chat", "strategy": "single", "targets": [
                { "model": "gpt-4o", "overrides": { "set": { "temperature": null } } } ] }),
            "targets[0].overrides.set.temperature",
        ),
        (
            serde_json::json!({ "id": "v", "capability": "chat", "strategy": "single", "targets": [
                { "model": "gpt-4o", "overrides": { "default": { "stop": ["a", null] } } } ] }),
            "targets[0].overrides.default.stop[1]",
        ),
        (
            serde_json::json!({ "id": "v", "capability": "chat", "strategy": "single",
                "preset": { "overrides": { "set": { "response_format": { "type": null } } } },
                "targets": [{ "model": "gpt-4o" }] }),
            "preset.overrides.set.response_format.type",
        ),
    ];
    for (body, field) in bodies {
        let resp = h
            .put_json("/admin/config/virtual_models/v", &body, &hash)
            .await;
        assert_eq!(resp.status(), 400, "{field}");
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["error"]["code"], "LM-1001", "{body}");
        let message = body["error"]["message"].as_str().unwrap();
        assert!(message.contains(field), "{message}");
        assert!(message.contains("null"), "{message}");
    }

    // Any other value TOML cannot hold is a client error too.
    let too_big = serde_json::json!({ "id": "v", "capability": "chat", "strategy": "single", "targets": [
        { "model": "gpt-4o", "overrides": { "set": { "max_tokens": u64::MAX } } } ] });
    let resp = h
        .put_json("/admin/config/virtual_models/v", &too_big, &hash)
        .await;
    assert_eq!(resp.status(), 400);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["error"]["code"], "LM-1001", "{body}");
}

// ---- Stored provider keys follow the provider's lifecycle (Lab QA F11) -----

/// A provider whose key can only come from the encrypted store (its env var
/// is never set in this suite).
const DB_KEYED_PROVIDER: &str = r#"
[[providers]]
name = "from-db"
kind = "cohere"
api_key_env = "LUMEN_TEST_UNSET_KEY_VAR"
"#;

/// PUT a provider key with the master key.
async fn put_provider_key(h: &Harness, name: &str, key: &str) -> reqwest::Response {
    h.client
        .put(format!("{}/admin/provider-keys/{name}", h.base))
        .bearer_auth(master())
        .json(&serde_json::json!({ "key": key }))
        .send()
        .await
        .expect("send")
}

/// Where `name`'s key comes from, per `GET /admin/config`.
async fn key_source(h: &Harness, name: &str) -> Value {
    let body: Value = h.get("/admin/config").await.json().await.expect("json");
    body["key_sources"][name].clone()
}

/// A key for a provider the config document does not define is refused with
/// a 404 `LM-1003` and stored nowhere: it would otherwise sit in the database
/// and silently attach to any provider created later under that name.
#[tokio::test]
async fn put_provider_key_for_an_unknown_provider_is_404_and_stores_nothing() {
    let h = spawn_admin(registry()).await;

    let refused = put_provider_key(&h, "ghost", "sk-ghost").await;
    assert_eq!(refused.status(), 404);
    let body: Value = refused.json().await.expect("json");
    assert_eq!(body["error"]["code"], "LM-1003");
    assert!(
        body["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("ghost")),
        "the 404 names the provider: {body}"
    );
    assert!(!body.to_string().contains("sk-ghost"));

    // Creating the provider afterwards finds no key waiting for it...
    let hash = h.current_hash().await;
    let provider = serde_json::json!({
        "name": "ghost",
        "kind": "cohere",
        "api_key_env": "LUMEN_TEST_UNSET_KEY_VAR"
    });
    assert_eq!(
        h.put_json("/admin/config/providers/ghost", &provider, &hash)
            .await
            .status(),
        204
    );
    assert_eq!(key_source(&h, "ghost").await, "missing");

    // ...and a key PUT right after the provider PUT is accepted: the check
    // reads the persisted document, not the (asynchronously reloaded)
    // routing table.
    assert_eq!(
        put_provider_key(&h, "ghost", "sk-ghost").await.status(),
        204
    );
    assert_eq!(key_source(&h, "ghost").await, "stored");
}

/// Deleting a provider through the admin API also forgets its stored key, so
/// a provider recreated later under the same name starts without one.
#[tokio::test]
async fn deleting_a_provider_forgets_its_stored_key() {
    let h = spawn_admin_with_config(registry(), DB_KEYED_PROVIDER).await;
    assert_eq!(
        put_provider_key(&h, "from-db", "sk-old").await.status(),
        204
    );
    assert_eq!(key_source(&h, "from-db").await, "stored");

    let hash = h.current_hash().await;
    assert_eq!(
        h.delete("/admin/config/providers/from-db", &hash)
            .await
            .status(),
        204
    );

    let hash = h.current_hash().await;
    let provider = serde_json::json!({
        "name": "from-db",
        "kind": "cohere",
        "api_key_env": "LUMEN_TEST_UNSET_KEY_VAR"
    });
    assert_eq!(
        h.put_json("/admin/config/providers/from-db", &provider, &hash)
            .await
            .status(),
        204
    );
    assert_eq!(
        key_source(&h, "from-db").await,
        "missing",
        "a recreated provider must not inherit the deleted one's key"
    );
}

// ---- /health/providers follows runtime provider edits (Lab QA F2) ----------

/// Poll `/health/providers` until `done` holds for its body, or panic.
async fn wait_for_health(h: &Harness, done: impl Fn(&Value) -> bool) -> Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let body: Value = h
            .client
            .get(format!("{}/health/providers", h.base))
            .send()
            .await
            .expect("send")
            .json()
            .await
            .expect("json");
        if done(&body) {
            return body;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "/health/providers never converged: {body}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// A provider added through `PUT /admin/config/providers/{name}` shows up in
/// `/health/providers` (as `unknown`, never probed yet) once the hot reload
/// the write requests has run, and a deleted one disappears. Before, the
/// registry was filled once at boot and never touched again.
#[tokio::test]
async fn health_providers_follows_providers_added_and_removed_at_runtime() {
    let h = spawn_admin_with_reloader().await;
    let boot = wait_for_health(&h, |b| b.get("test-provider").is_some()).await;
    assert!(boot.get("second").is_none(), "{boot}");

    let hash = h.current_hash().await;
    let provider = serde_json::json!({ "name": "second", "kind": "openai" });
    assert_eq!(
        h.put_json("/admin/config/providers/second", &provider, &hash)
            .await
            .status(),
        204
    );
    let added = wait_for_health(&h, |b| b.get("second").is_some()).await;
    assert_eq!(added["second"]["status"], "unknown");
    assert!(added.get("test-provider").is_some(), "{added}");

    let hash = h.current_hash().await;
    assert_eq!(
        h.delete("/admin/config/providers/test-provider", &hash)
            .await
            .status(),
        204
    );
    let removed = wait_for_health(&h, |b| b.get("test-provider").is_none()).await;
    assert!(removed.get("second").is_some(), "{removed}");
}

// ---- The webhook receiver guard covers config-document writes (F13) --------

/// [`spawn_admin_with_config`] plus a webhook controller with no receiver
/// allowlist, so admin writes go through the SSRF guard.
async fn spawn_admin_with_webhook_guard(config_toml: &str) -> Harness {
    init_env();
    let dir = TempDir::new().expect("create temp dir");
    let config_path = dir.path().join("lumen.toml");
    std::fs::write(&config_path, config_toml).expect("write config file");
    let controller = Arc::new(WebhookController::new(
        Metrics::new(),
        http::build_client(),
        CancellationToken::new(),
    ));
    let state = admin_state(registry())
        .await
        .with_config_context(Arc::new(ConfigContext::file(config_path.clone())))
        .with_webhooks(controller);
    let base = common::spawn_state(state, LIMIT).await;
    Harness {
        base,
        client: reqwest::Client::new(),
        config_path,
        _dir: dir,
    }
}

/// `PUT /admin/config/webhooks` and a whole-document `PUT /admin/config`
/// would otherwise be a way around the `PUT /admin/webhooks` guard: a document
/// block applies on reload whenever no stored row overrides it. A receiver the
/// document already had is not re-checked on an unrelated edit.
#[tokio::test]
async fn config_document_writes_cannot_point_webhooks_at_internal_hosts() {
    let operator_doc = format!(
        "{CONFIG_TOML}\n[auth]\nenabled = true\n\n[webhooks]\nurl = \"http://127.0.0.1:9/events\"\n"
    );
    let h = spawn_admin_with_webhook_guard(&operator_doc).await;

    // An unrelated granular edit keeps the operator's internal receiver.
    let hash = h.current_hash().await;
    let tokenizer = serde_json::json!({"mode": "accurate"});
    assert_eq!(
        h.put_json("/admin/config/tokenizer", &tokenizer, &hash)
            .await
            .status(),
        204
    );

    // Changing it to an internal host through the section route is refused.
    let hash = h.current_hash().await;
    let response = h
        .put_json(
            "/admin/config/webhooks",
            &serde_json::json!({"url": "http://169.254.169.254/latest"}),
            &hash,
        )
        .await;
    assert_eq!(response.status(), 400);
    let body: Value = response.json().await.expect("json");
    assert_eq!(body["error"]["code"], "LM-1001");
    assert!(
        body["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("LUMEN_WEBHOOK_ALLOWED_HOSTS")),
        "{body}"
    );

    // So is the same change through the whole-document route.
    let hash = h.current_hash().await;
    let doc = h
        .valid_config()
        .replace("http://127.0.0.1:9/events", "http://10.0.0.5/events");
    let response = h.put_config(&doc, &hash).await;
    assert_eq!(response.status(), 400);
    let body: Value = response.json().await.expect("json");
    assert_eq!(body["error"]["code"], "LM-1001");
    assert!(
        h.valid_config().contains("http://127.0.0.1:9/events"),
        "a refused write must leave the document untouched"
    );

    // A public receiver is accepted.
    let hash = h.current_hash().await;
    let response = h
        .put_json(
            "/admin/config/webhooks",
            &serde_json::json!({"url": "https://93.184.215.14/lumen/events"}),
            &hash,
        )
        .await;
    assert_eq!(response.status(), 204);
}

/// A `[webhooks]` block whose `signing_key_env` this process cannot resolve
/// (unset variable, no sealed secret) is fatal at boot. Accepting it here
/// would turn a 204 into a failed restart later, so both document routes
/// refuse it with `LM-1001` and leave the document untouched.
#[tokio::test]
async fn config_document_writes_cannot_name_an_unresolvable_signing_key() {
    const UNSET: &str = "BILLING_WEBHOOK_SECRET_UNSET_FOR_CONFIG_DOC";
    let operator_doc = format!("{CONFIG_TOML}\n[auth]\nenabled = true\n");
    let h = spawn_admin_with_webhook_guard(&operator_doc).await;

    let hash = h.current_hash().await;
    let response = h
        .put_json(
            "/admin/config/webhooks",
            &serde_json::json!({
                "url": "https://93.184.215.14/lumen/events",
                "signing_key_env": UNSET,
            }),
            &hash,
        )
        .await;
    assert_eq!(response.status(), 400);
    let body: Value = response.json().await.expect("json");
    assert_eq!(body["error"]["code"], "LM-1001");
    assert!(
        body["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains(UNSET)),
        "the rejection names the variable: {body}"
    );

    let hash = h.current_hash().await;
    let doc = format!(
        "{}\n[webhooks]\nurl = \"https://93.184.215.14/lumen/events\"\nsigning_key_env = \"{UNSET}\"\n",
        h.valid_config()
    );
    let response = h.put_config(&doc, &hash).await;
    assert_eq!(response.status(), 400);
    let body: Value = response.json().await.expect("json");
    assert_eq!(body["error"]["code"], "LM-1001");
    assert!(
        !h.valid_config().contains("[webhooks]"),
        "a refused write must leave the document untouched"
    );

    // A variable this process can see is accepted (`init_env` exports it).
    let hash = h.current_hash().await;
    let response = h
        .put_json(
            "/admin/config/webhooks",
            &serde_json::json!({
                "url": "https://93.184.215.14/lumen/events",
                "signing_key_env": PROVIDER_KEY_ENV,
            }),
            &hash,
        )
        .await;
    assert_eq!(response.status(), 204);
}

// ---- A rejected config write never logs document content -------------------

#[derive(Clone)]
struct BufMakeWriter(Arc<std::sync::Mutex<Vec<u8>>>);
struct BufGuard(Arc<std::sync::Mutex<Vec<u8>>>);

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for BufMakeWriter {
    type Writer = BufGuard;
    fn make_writer(&'a self) -> Self::Writer {
        BufGuard(self.0.clone())
    }
}

impl std::io::Write for BufGuard {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("log buffer").extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A config document holds operator prompt text (`remap.instructions`,
/// presets), which is never logged. toml and figment both embed document
/// content in their error messages (the offending source line for a syntax
/// error, the offending value for a type error), so a rejected write logs
/// only the error kind, key path and position. The client that sent the
/// document still gets the full message.
#[tokio::test(flavor = "current_thread")]
async fn a_rejected_config_write_never_logs_document_content() {
    const PROMPT: &str = "SENTINEL-OPERATOR-PROMPT-TEXT";
    let buffer = Arc::new(std::sync::Mutex::new(Vec::new()));
    let subscriber = tracing_subscriber::fmt()
        .with_writer(BufMakeWriter(buffer.clone()))
        .with_ansi(false)
        .with_max_level(tracing::Level::TRACE)
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    // Another test may have cached "never" for these callsites first.
    tracing::callsite::rebuild_interest_cache();

    let h = spawn_admin(registry()).await;
    let hash = h.current_hash().await;
    let head = "[[virtual_models]]\nid = \"acme/rerank\"\ncapability = \"rerank\"\nstrategy = \"single\"\n";
    // A syntax error on the line holding the prompt, then a type error whose
    // offending value IS the prompt.
    let syntax = format!(
        "{}\n{head}targets = [{{ model = \"x/y\", remap = {{ instructions = \"{PROMPT}\" oops }} }}]\n",
        h.valid_config()
    );
    let wrong_type = format!(
        "{}\n{head}targets = [{{ model = \"x/y\", remap = \"{PROMPT}\" }}]\n",
        h.valid_config()
    );
    for doc in [syntax, wrong_type] {
        let response = h.put_config(&doc, &hash).await;
        assert_eq!(response.status(), 400);
        let body: Value = response.json().await.expect("json");
        assert_eq!(body["error"]["code"], "LM-1001");
    }

    let logs = String::from_utf8_lossy(&buffer.lock().expect("log buffer")).into_owned();
    assert!(
        logs.contains("config apply rejected"),
        "the rejection is still logged: {logs}"
    );
    assert!(
        !logs.contains(PROMPT),
        "document content reached the logs: {logs}"
    );
    assert!(
        logs.contains("line") && logs.contains("column"),
        "the position is still logged: {logs}"
    );
}

/// A credential the provider's kind cannot parse is refused before it is
/// stored: it would fail every reload and the next start.
#[tokio::test]
async fn put_provider_key_refuses_a_credential_the_kind_cannot_use() {
    let h = spawn_admin_with_config(registry(), &format!("{CONFIG_TOML}\n{VERTEX_TOML}")).await;
    let refused = put_provider_key(&h, "vertex", "/etc/secret-path.json").await;
    assert_eq!(refused.status(), 400);
    let body = refused.text().await.expect("body");
    assert!(body.contains("LM-1001"), "{body}");
    assert!(!body.contains("secret-path"), "{body}");
    let listed: Value = h.get("/admin/config").await.json().await.expect("json");
    assert_eq!(listed["key_sources"]["vertex"], "missing");
}

/// A document is validated with the stored keys a restart would give it.
#[tokio::test]
async fn put_config_refuses_a_kind_that_cannot_use_the_stored_key() {
    let plain = VERTEX_TOML.replace("vertex_ai", "openai");
    let h = spawn_admin_with_config(registry(), &format!("{CONFIG_TOML}\n{plain}")).await;
    let stored = put_provider_key(&h, "vertex", "sk-plain-key").await;
    assert_eq!(stored.status(), 204);
    let refused = h
        .put_config(
            &format!("{CONFIG_TOML}\n{VERTEX_TOML}"),
            &h.current_hash().await,
        )
        .await;
    assert_eq!(refused.status(), 400);
    let body = refused.text().await.expect("body");
    assert!(body.contains("LM-1001"), "{body}");
    assert!(!body.contains("sk-plain-key"), "{body}");
}

const VERTEX_TOML: &str = r#"
[[providers]]
name = "vertex"
kind = "vertex_ai"
base_url = "https://europe-west1-aiplatform.googleapis.com"

[[providers.models]]
id = "vertex/m"
capabilities = ["chat"]
"#;
