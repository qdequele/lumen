//! LUMEN server entry point.
//!
//! Thin orchestration only: parse args, load config, initialise logging, then
//! hand off to the library. `anyhow` is used here (and only here).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use anyhow::Context;
use arc_swap::ArcSwap;
use lumen_auth::crypto::MasterKey;
use lumen_auth::key::hash_key;
use lumen_auth::state::AuthState;
use lumen_auth::store::{GroupRecord, KeyStore};
use lumen_auth::usage::{spawn_usage_writer_with_drop_hook, UsageWriterConfig};
use lumen_server::{
    auth::{now_unix, AuthRuntime},
    build_app,
    config::{Config, ConfigSourceKind},
    config_source::{ConfigContext, ConfigSource, DbSource},
    health::{spawn_health_checks, ProviderHealth},
    lifecycle, log_startup,
    pricing::CostTable,
    reload::{spawn_config_reloader, AuthKnobs, ProviderKeySource, ReloadTargets},
    resilience::ResilienceRuntime,
    state::AppState,
    tokenizer::TokenCounter,
    webhooks::WebhookController,
};
use lumen_telemetry::{
    logging::{init_logging, install_panic_flush_hook},
    LatencyMetrics, LogGuard, LogHandle, Metrics, ReloadMetrics, ResilienceMetrics, TokenMetrics,
};
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

/// Env var holding the master key (64 hex chars): admin-API token and
/// at-rest encryption key for stored provider keys. Required when
/// `auth.enabled = true`. The value itself is never logged or stored.
const MASTER_KEY_ENV: &str = "LUMEN_MASTER_KEY";

/// How long to drain in-flight requests after a shutdown signal.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(30);

/// How long shutdown waits for the requests cut at the drain deadline, and for
/// background token recounts, to settle before the final flush (ADR 030).
const SETTLE_TIMEOUT: Duration = Duration::from_secs(2);

/// How long the final accounting write may take, all its steps together. With
/// the drain, [`lifecycle::CUT_TIMEOUT`] and [`SETTLE_TIMEOUT`] a shutdown
/// takes at most 38 s, under the 45 s stop timeout the docs advise.
const FINAL_WRITE_TIMEOUT: Duration = Duration::from_secs(5);

const HELP: &str = "\
lumen - universal LLM gateway

USAGE:
    lumen [--config <PATH>]
    lumen --check-config [--config <PATH>]
    lumen keys <create|list> [OPTIONS]
    lumen config migrate [--config <PATH>] [--dry-run] [--virtual-namespace <NS>]

OPTIONS:
    -c, --config <PATH>    Path to the TOML config file [default: config.toml]
    --check-config         Validate the config and exit: 0 if valid, non-zero
                            otherwise. Binds no listener, opens no database,
                            contacts no provider - safe for CI / deploy
                            pipelines to run ahead of a real boot.
    -h, --help             Print this help

SUBCOMMANDS:
    keys create            Create a virtual key directly in the auth database
                            (offline bootstrap - no running server needed).
    keys list              List virtual keys (records only, never secrets).
    config migrate         Rewrite a pre-0.6 config (per-model `fallbacks`,
                            `[providers.models.rerank]`) into virtual models,
                            and prefix every model id: `<provider>/<model>`,
                            and `<NS>/<model>` for virtual models
                            (--virtual-namespace, default `lumen`). Old bare
                            ids keep working as hidden aliases. File mode
                            backs up to <file>.bak; DB mode writes a new
                            config version. --dry-run prints the result.

Run `lumen keys --help` for the key-management options.
";

const KEYS_HELP: &str = "\
lumen keys - manage virtual keys directly in the auth database

Runs offline against the SQLite file at `auth.db_path`; the server does not
need to be up. Requires `[auth] enabled = true` in the config and the
LUMEN_MASTER_KEY environment variable (the same gate as the /admin API).

If the server IS running, `keys list` is safe, but a key created here only
joins the live in-memory key table at the next restart or config reload -
prefer `POST /admin/keys` against the running server in that case.

USAGE:
    lumen keys create --name <NAME> [OPTIONS]
    lumen keys list [OPTIONS]

OPTIONS:
    -c, --config <PATH>      Path to the TOML config file [default: config.toml]
    --name <NAME>            Human-readable key label (create: required)
    --group-id <ID>          Budget group to join (ADR 009). The group must
                              already exist (created via POST /admin/groups);
                              an unknown id is refused.
    --budget-max <USD>       Hard budget in USD [default: unlimited]
    --rpm-limit <N>          Requests-per-minute cap [default: unlimited]
    --tpm-limit <N>          Tokens-per-minute cap [default: unlimited]
    --expires-at <UNIX>      Expiry as unix seconds [default: never]
    -h, --help               Print this help

`keys create` prints the record plus the one-time plaintext key as JSON on
stdout (the same shape as POST /admin/keys). The plaintext is shown exactly
once and never logged - store it now.
";

fn main() -> ExitCode {
    let action = match parse_args() {
        Ok(action) => action,
        Err(message) => {
            // A failure under `lumen keys ...` gets the keys help, not the
            // server help.
            let help = if std::env::args().nth(1).as_deref() == Some("keys") {
                KEYS_HELP
            } else {
                HELP
            };
            eprintln!("error: {message}\n\n{help}");
            return ExitCode::from(2);
        }
    };

    let config_path = match action {
        Action::Help => return ExitCode::SUCCESS,
        Action::CheckConfig(path) => return run_check_config(&path),
        Action::Keys(keys) => return run_keys(keys),
        Action::ConfigMigrate {
            config,
            dry_run,
            virtual_namespace,
        } => {
            return run_config_migrate(&config, dry_run, &virtual_namespace);
        }
        Action::Serve(path) => path,
    };

    // Load and validate config BEFORE the async runtime so a bad config exits
    // fast with a precise, operator-facing message (never a stack trace). In
    // `config_source = "db"` mode this only sees the boot layer (dynamic
    // fields default), which is enough for `log_format` below; `run` redoes
    // the full ADR 012 boot sequence (including the DB-mode merge) once the
    // async runtime is up, since opening the auth database needs it.
    let config = match Config::load(&config_path) {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("configuration error: {err}");
            return ExitCode::FAILURE;
        }
    };

    // Logging is initialised only after config parses, so the format is known.
    // The guard owns the log writer thread: it lives until `main` returns, where
    // dropping it flushes every queued line (including the error logged below).
    let log_guard = init_logging(config.log_format.into(), "info");
    // A panic aborts (release profile) without dropping the guard: the hook
    // gives the writer the same bounded flush before the process dies.
    if let Some(guard) = &log_guard {
        install_panic_flush_hook(guard.handle());
    }

    match run(config_path, log_guard.as_ref().map(LogGuard::handle)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            tracing::error!(error = %format!("{err:#}"), "server exited with error");
            ExitCode::FAILURE
        }
    }
}

/// What `main` should do, once CLI args are parsed.
#[derive(Debug, PartialEq)]
enum Action {
    /// Serve using the config at this path.
    Serve(PathBuf),
    /// `--check-config`: validate the config at this path and exit.
    CheckConfig(PathBuf),
    /// `keys create` / `keys list`: offline key management, then exit.
    Keys(KeysAction),
    /// `config migrate`: rewrite a pre-virtual-model config, then exit.
    ConfigMigrate {
        /// Boot config file (holds the dynamic document in file mode).
        config: PathBuf,
        /// Print the migrated document instead of writing it.
        dry_run: bool,
        /// The namespace a bare virtual model id gets.
        virtual_namespace: String,
    },
    /// `-h`/`--help`: help was already printed.
    Help,
}

/// The `keys` subcommand (issue #68): manage virtual keys directly in the
/// auth database, without a running server.
#[derive(Debug, PartialEq)]
enum KeysAction {
    /// `keys create`: mint a key and print its one-time plaintext.
    Create {
        /// Config file to read `auth.db_path` from.
        config: PathBuf,
        /// Human-readable label (required, non-blank).
        name: String,
        /// Budget group to join (ADR 009); must name an existing group.
        group_id: Option<String>,
        /// Hard budget in USD; `None` = unlimited.
        budget_max: Option<f64>,
        /// Requests-per-minute cap; `None` = unlimited.
        rpm_limit: Option<i64>,
        /// Tokens-per-minute cap; `None` = unlimited.
        tpm_limit: Option<i64>,
        /// Expiry as unix seconds; `None` = never.
        expires_at: Option<i64>,
    },
    /// `keys list`: print every record (never plaintext, never hashes).
    List {
        /// Config file to read `auth.db_path` from.
        config: PathBuf,
    },
}

/// Parse `--config`/`-c`, `--check-config`, `--help`/`-h` and the `keys`
/// subcommand.
fn parse_args() -> Result<Action, String> {
    parse_args_from(std::env::args().skip(1))
}

/// Parse an explicit argument list (excludes `argv[0]`); split out from
/// [`parse_args`] so the parsing logic is unit-testable without touching the
/// real process arguments.
fn parse_args_from(mut args: impl Iterator<Item = String>) -> Result<Action, String> {
    let mut config_path = PathBuf::from("config.toml");
    let mut check_config = false;
    let mut first = true;
    while let Some(arg) = args.next() {
        if first && arg == "keys" {
            return parse_keys_args(args);
        }
        if first && arg == "config" {
            return parse_config_args(args);
        }
        first = false;
        match arg.as_str() {
            "-h" | "--help" => {
                print!("{HELP}");
                return Ok(Action::Help);
            }
            "-c" | "--config" => {
                let value = args
                    .next()
                    .ok_or_else(|| "--config requires a path argument".to_owned())?;
                config_path = PathBuf::from(value);
            }
            "--check-config" => {
                check_config = true;
            }
            other => {
                if let Some(value) = other.strip_prefix("--config=") {
                    config_path = PathBuf::from(value);
                } else {
                    return Err(format!("unexpected argument '{other}'"));
                }
            }
        }
    }
    Ok(if check_config {
        Action::CheckConfig(config_path)
    } else {
        Action::Serve(config_path)
    })
}

/// Parse everything after `lumen config`: only `migrate` exists.
fn parse_config_args(mut args: impl Iterator<Item = String>) -> Result<Action, String> {
    match args.next().as_deref() {
        Some("migrate") => {}
        Some(other) => {
            return Err(format!(
                "unknown config subcommand '{other}' - expected: migrate"
            ))
        }
        None => return Err("config requires a subcommand: migrate".to_owned()),
    }
    let mut config = PathBuf::from("config.toml");
    let mut dry_run = false;
    let mut virtual_namespace = lumen_server::config_migrate::DEFAULT_VIRTUAL_NAMESPACE.to_owned();
    while let Some(arg) = args.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f.to_owned(), Some(v.to_owned())),
            _ => (arg.clone(), None),
        };
        match flag.as_str() {
            "-c" | "--config" => {
                config = PathBuf::from(flag_value("--config", inline, &mut args)?);
            }
            "--dry-run" => dry_run = true,
            "--virtual-namespace" => {
                virtual_namespace = flag_value("--virtual-namespace", inline, &mut args)?;
                if virtual_namespace.is_empty() || virtual_namespace.contains('/') {
                    return Err("--virtual-namespace must be non-empty, without '/'".to_owned());
                }
            }
            "-h" | "--help" => {
                print!("{HELP}");
                return Ok(Action::Help);
            }
            other => return Err(format!("unexpected argument '{other}'")),
        }
    }
    Ok(Action::ConfigMigrate {
        config,
        dry_run,
        virtual_namespace,
    })
}

/// The value of a `--flag`: the inline `--flag=value` part when present,
/// otherwise the next argument; fails naming the flag.
fn flag_value(
    flag: &str,
    inline: Option<String>,
    args: &mut impl Iterator<Item = String>,
) -> Result<String, String> {
    match inline {
        Some(value) => Ok(value),
        None => args
            .next()
            .ok_or_else(|| format!("{flag} requires a value")),
    }
}

/// Parse a `--flag` value as a number, failing with the flag name on error.
fn number_of<T: std::str::FromStr>(flag: &str, value: &str) -> Result<T, String> {
    value
        .parse()
        .map_err(|_| format!("{flag} expects a number, got '{value}'"))
}

/// Refuse a negative value for `flag` (a negative cap would mint a key that
/// is dead on arrival, silently defeating the contract).
fn ensure_non_negative(flag: &str, value: Option<i64>) -> Result<(), String> {
    match value.filter(|v| *v < 0) {
        Some(v) => Err(format!("{flag} must not be negative, got '{v}'")),
        None => Ok(()),
    }
}

/// Parse everything after `lumen keys`: the `create`/`list` subcommand and
/// its flags. Every value flag accepts both `--flag value` and `--flag=value`.
fn parse_keys_args(mut args: impl Iterator<Item = String>) -> Result<Action, String> {
    let missing = "keys requires a subcommand: create | list".to_owned();
    let sub = args.next().ok_or_else(|| missing.clone())?;
    let create = match sub.as_str() {
        "create" => true,
        "list" => false,
        "-h" | "--help" => {
            print!("{KEYS_HELP}");
            return Ok(Action::Help);
        }
        other => return Err(format!("unknown keys subcommand '{other}' - {missing}")),
    };

    let mut config = PathBuf::from("config.toml");
    let mut name: Option<String> = None;
    let mut group_id: Option<String> = None;
    let mut budget_max: Option<f64> = None;
    let mut rpm_limit: Option<i64> = None;
    let mut tpm_limit: Option<i64> = None;
    let mut expires_at: Option<i64> = None;

    while let Some(arg) = args.next() {
        // Split `--flag=value` so every value flag accepts both spellings.
        let (flag, inline) = match arg.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f.to_owned(), Some(v.to_owned())),
            _ => (arg.clone(), None),
        };
        match flag.as_str() {
            "-h" | "--help" => {
                print!("{KEYS_HELP}");
                return Ok(Action::Help);
            }
            "-c" | "--config" => {
                config = PathBuf::from(flag_value("--config", inline, &mut args)?);
            }
            "--name" if create => name = Some(flag_value("--name", inline, &mut args)?),
            "--group-id" if create => {
                group_id = Some(flag_value("--group-id", inline, &mut args)?);
            }
            "--budget-max" if create => {
                budget_max = Some(number_of(
                    "--budget-max",
                    &flag_value("--budget-max", inline, &mut args)?,
                )?);
            }
            "--rpm-limit" if create => {
                rpm_limit = Some(number_of(
                    "--rpm-limit",
                    &flag_value("--rpm-limit", inline, &mut args)?,
                )?);
            }
            "--tpm-limit" if create => {
                tpm_limit = Some(number_of(
                    "--tpm-limit",
                    &flag_value("--tpm-limit", inline, &mut args)?,
                )?);
            }
            "--expires-at" if create => {
                expires_at = Some(number_of(
                    "--expires-at",
                    &flag_value("--expires-at", inline, &mut args)?,
                )?);
            }
            _ => return Err(format!("unexpected argument '{arg}' for `keys {sub}`")),
        }
    }

    if !create {
        return Ok(Action::Keys(KeysAction::List { config }));
    }
    let name = name.ok_or_else(|| "keys create requires --name <NAME>".to_owned())?;
    if name.trim().is_empty() {
        return Err("--name must not be blank".to_owned());
    }
    // A non-finite budget (NaN/inf) would slip through as "unlimited" and a
    // negative budget/limit/expiry would mint a key that is dead on arrival -
    // both silently defeat the hard-budget contract, so refuse them here.
    if let Some(v) = budget_max {
        if !v.is_finite() || v < 0.0 {
            return Err(format!(
                "--budget-max must be a finite, non-negative amount of USD, got '{v}'"
            ));
        }
    }
    ensure_non_negative("--rpm-limit", rpm_limit)?;
    ensure_non_negative("--tpm-limit", tpm_limit)?;
    if let Some(v) = expires_at.filter(|v| *v < 0) {
        return Err(format!(
            "--expires-at must be a non-negative unix timestamp, got '{v}'"
        ));
    }
    if let Some(v) = &group_id {
        if v.trim().is_empty() {
            return Err("--group-id must not be blank".to_owned());
        }
    }
    Ok(Action::Keys(KeysAction::Create {
        config,
        name,
        group_id,
        budget_max,
        rpm_limit,
        tpm_limit,
        expires_at,
    }))
}

/// `--check-config`: validate `config_path` and print a clear success or
/// failure message. Exits 0 when the config is valid, non-zero otherwise.
/// Delegates to [`lumen_server::check_config`], which stays local-only (no
/// listener, no database, no provider contacted) so it is safe for CI /
/// deploy pipelines to run ahead of a real boot.
fn run_check_config(config_path: &Path) -> ExitCode {
    match lumen_server::check_config(config_path) {
        Ok(report) => {
            println!(
                "config OK: {} ({} provider(s), {} model(s))",
                config_path.display(),
                report.provider_count,
                report.model_count
            );
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("configuration error: {err}");
            ExitCode::FAILURE
        }
    }
}

/// `keys create` / `keys list` (issue #68): manage virtual keys **offline**,
/// straight against the SQLite file at `auth.db_path` - the bootstrap path
/// for a fresh deployment, where no usable client key exists yet.
///
/// Gate parity with the server: `[auth] enabled = true` is required and
/// `LUMEN_MASTER_KEY` must be present and well-formed, exactly like
/// [`boot_auth_stack`] and the `/admin/*` API (key records store only
/// hashes, but the CLI must not be a way around the admin gate).
///
/// Running this against a live server's database is fine for *reads*
/// (`keys list`); a *created* key, however, only joins the live in-memory
/// key table at the next restart or config reload, so prefer
/// `POST /admin/keys` while the server is up.
///
/// The one-time plaintext goes to **stdout only**, inside the JSON response
/// (the same `CreatedKey` shape as `POST /admin/keys`). No logging is
/// initialised on this path and errors go to stderr, so the plaintext can
/// never leak through tracing.
fn run_keys(action: KeysAction) -> ExitCode {
    match run_keys_inner(action) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err:#}");
            ExitCode::FAILURE
        }
    }
}

/// The fallible body of [`run_keys`]: load the config, enforce the auth
/// gate, open the store and execute the subcommand on a local runtime.
fn run_keys_inner(action: KeysAction) -> anyhow::Result<()> {
    use zeroize::Zeroize;

    let config_path = match &action {
        KeysAction::Create { config, .. } | KeysAction::List { config } => config.clone(),
    };
    let config = match Config::load(&config_path) {
        Ok(cfg) => cfg,
        Err(err) => anyhow::bail!("configuration error: {err}"),
    };
    anyhow::ensure!(
        config.auth.enabled,
        "auth is disabled in '{}': set `[auth] enabled = true` (and `db_path`) \
         before managing virtual keys",
        config_path.display()
    );

    // Same gate as boot_auth_stack: the master key must be present and valid.
    // It is only validated here (key records store hashes, nothing sealed),
    // then wiped - it is never logged and never printed.
    let mut master_value = std::env::var(MASTER_KEY_ENV).with_context(|| {
        format!("`keys` requires the {MASTER_KEY_ENV} env var (64 hex chars), the same gate as the /admin API")
    })?;
    let master_check = MasterKey::from_env_value(&master_value);
    master_value.zeroize();
    master_check.with_context(|| format!("invalid {MASTER_KEY_ENV}"))?;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("failed to build tokio runtime")?;
    runtime.block_on(async move {
        let store = KeyStore::connect(&config.auth.db_url())
            .await
            .with_context(|| format!("failed to open auth database '{}'", config.auth.db_path))?;
        match action {
            KeysAction::Create {
                name,
                group_id,
                budget_max,
                rpm_limit,
                tpm_limit,
                expires_at,
                ..
            } => {
                let new_key = lumen_auth::store::NewKey {
                    name,
                    group_id,
                    budget_max,
                    rpm_limit,
                    tpm_limit,
                    expires_at,
                    external_ref: None,
                };
                new_key.validate().map_err(anyhow::Error::msg)?;
                let (plaintext, record) = store
                    .create_key(new_key)
                    .await
                    .context("failed to create key")?;
                let created = lumen_server::admin::CreatedKey {
                    key: plaintext.reveal().to_owned(),
                    record,
                };
                // stdout is the command's output and the ONLY place the
                // plaintext ever appears - store it now.
                println!(
                    "{}",
                    serde_json::to_string_pretty(&created)
                        .context("failed to serialize created key")?
                );
            }
            KeysAction::List { .. } => {
                let records = store
                    .list_keys(false)
                    .await
                    .context("failed to list keys")?;
                println!(
                    "{}",
                    serde_json::to_string_pretty(&records)
                        .context("failed to serialize key records")?
                );
            }
        }
        Ok(())
    })
}

/// Build the app and serve until shutdown. Uses its own multi-thread runtime.
/// Build the guarded image-fetch policy from config, logging its posture once
/// at boot (a warning when enabled with no host/prefix allowlist).
fn build_image_fetch_policy(
    config: &Config,
) -> std::sync::Arc<lumen_providers::image_fetch::ImageFetchPolicy> {
    if config.image_fetch.enabled {
        if config.image_fetch.is_unrestricted() {
            tracing::warn!(
                "image fetch enabled with no host/prefix allowlist; only scheme and private-IP guards apply"
            );
        } else {
            tracing::info!("image fetch enabled (host/prefix allowlist active)");
        }
    }
    std::sync::Arc::new(config.image_fetch.to_policy())
}

/// Build the token counter once at boot (ADR 003). In `accurate` mode this
/// constructs the BPE encoders here (off the request path); the default
/// heuristic is free.
fn build_token_counter(config: &Config) -> Arc<TokenCounter> {
    let token_counter = Arc::new(TokenCounter::from_config(&config.tokenizer));
    if token_counter.is_accurate() {
        tracing::info!("accurate per-model tokenizer enabled (tiktoken, spawn_blocking)");
    }
    token_counter
}

/// ADR 012 boot sequence: read `config_path` and, from its own
/// `config_source` key, decide file vs DB mode, returning the fully merged
/// [`Config`], the [`ConfigContext`] every admin/reload consumer shares, and
/// (DB mode only) the already-open [`KeyStore`] so `boot_auth_stack` can
/// reuse its connection pool instead of opening a second one onto the same
/// database.
///
/// File mode is byte-for-byte today's boot: `boot` itself is the whole
/// (boot + dynamic) config, and the context just wraps the same path the
/// process has always read and rewritten. DB mode reads ONLY the boot layer
/// from `config_path` (a dynamic key there is a boot error -
/// `ensure_boot_only`), requires `auth.enabled = true`, opens the auth
/// database early, and loads the stored dynamic document through
/// [`ConfigContext::load_config`], which refuses one carrying a boot-layer
/// key and merges it over the boot layer. An empty stored document (a
/// fresh DB-mode deployment with nothing ever persisted) is a valid,
/// provider-less boot state - logged, not an error - since the operator's
/// next step is `PUT /admin/config`, not a restart.
async fn boot_config_context(
    config_path: &Path,
) -> anyhow::Result<(Config, ConfigContext, Option<KeyStore>)> {
    // Reading and parsing the boot file is synchronous file I/O, and this
    // runs inside the runtime: do it on the blocking pool.
    let path = config_path.to_path_buf();
    // `Config::load_boot` is the preflight `--check-config` runs too: every
    // boot-file check that needs no database (db mode: boot-layer keys only,
    // auth enabled) lives there, so the deploy gate and the boot agree.
    let boot = tokio::task::spawn_blocking(move || Config::load_boot(&path))
        .await
        .context("boot config load task failed")??;

    match boot.config_source {
        ConfigSourceKind::File => Ok((boot, ConfigContext::file(config_path.to_path_buf()), None)),
        ConfigSourceKind::Db => {
            let store = KeyStore::connect(&boot.auth.db_url()).await?; // runs migrations
            let source = DbSource::new(store.clone());
            if source.load().await?.toml.is_empty() {
                tracing::warn!(
                    "config_source = \"db\" and no config stored yet; \
                     PUT /admin/config to install one"
                );
            }
            let ctx = ConfigContext::db(config_path.to_path_buf(), source);
            // `load_config` refuses a stored document that carries any
            // boot-layer key (`ensure_dynamic_only`) before merging it over
            // the boot file, so the bind address, log format, auth switch
            // and DB path always come from the boot file alone - a stored
            // document can neither disable auth nor silently rebind.
            // `log_summary`: this error ends up in the fatal log line, and a
            // parse failure's full message quotes the stored document.
            let config = ctx.load_config().await.map_err(|error| {
                anyhow::anyhow!(
                    "config_source = \"db\": the stored config document cannot be loaded: {}",
                    error.log_summary()
                )
            })?;
            Ok((config, ctx, Some(store)))
        }
    }
}

// Linear boot sequence: each step depends on the previous one's output.
#[allow(clippy::too_many_lines)]
fn run(config_path: PathBuf, log: Option<LogHandle>) -> anyhow::Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("failed to build tokio runtime")?;

    runtime.block_on(async move {
        // ADR 012: the boot document's own `config_source` key picks file vs
        // DB mode; see `boot_config_context`'s doc comment.
        let (config, ctx, prebuilt_store) = boot_config_context(&config_path).await?;
        let ctx = Arc::new(ctx);

        log_startup(&config);

        let addr = format!("{}:{}", config.server.host, config.server.port);
        let listener = TcpListener::bind(&addr)
            .await
            .with_context(|| format!("failed to bind {addr}"))?;
        tracing::info!(%addr, "listening");

        let guards = lumen_server::StreamGuards {
            first_token_timeout: Duration::from_millis(config.server.first_token_timeout_ms),
            heartbeat_interval: Duration::from_millis(config.server.sse_heartbeat_ms),
            idle_timeout: Duration::from_millis(config.server.stream_idle_timeout_ms),
        };
        let RegisteredMetrics {
            metrics,
            tokens,
            latency,
            resilience: resilience_metrics,
            reload: reload_metrics,
        } = register_metrics(&config, log.as_ref())?;
        let resilience = Arc::new(ResilienceRuntime::from_config(
            &config,
            Some(resilience_metrics.clone()),
        ));

        // The M5 auth stack: SQLite store, in-memory key state, usage writer,
        // periodic budget flush and retention purge. All optional - the
        // gateway stays a stateless open proxy when auth is disabled.
        let mut provider_specs = config.provider_specs();
        let (auth_runtime, usage_logger, usage_writer, boot_backfill, key_source, auth_knobs) =
            if config.auth.enabled {
                let boot =
                    boot_auth_stack(&config, &mut provider_specs, prebuilt_store, &tokens).await?;
                (
                    Some(boot.runtime),
                    Some(boot.usage_logger),
                    Some(boot.usage_writer),
                    boot.key_backfill,
                    Some(boot.key_source),
                    Some(boot.auth_knobs),
                )
            } else {
                (None, None, None, HashMap::new(), None, None)
            };

        let (client, registry) = build_http_stack(&config, provider_specs)?;

        // Team key pools (BYOK): loaded once here, then rebuilt by the
        // reloader after every pool write and config reload. A load failure
        // boots with empty pools (platform keys only) rather than refusing
        // to start; the next reload retries.
        let team_pools = Arc::new(lumen_server::byok::TeamPools::default());
        let boot_pool_targets = auth_runtime
            .as_ref()
            .and_then(|runtime| runtime.master.as_ref().map(|master| (runtime, master)));
        if let Some((runtime, master)) = boot_pool_targets {
            if let Err(error) =
                lumen_server::byok::refresh_pools(&team_pools, &runtime.store, master, &registry)
                    .await
            {
                tracing::warn!(%error, "team key pools could not be loaded at boot");
            }
        }

        // Account virtual models (ADR 022): every stored document loaded and
        // compiled once here, then kept current by the admin writes, every
        // reload and the background refresher (other processes' writes). A
        // load failure boots without them; the refresher retries.
        if let Some(runtime) = &auth_runtime {
            lumen_server::account_models::refresh(&runtime.store, &resilience).await;
            drop(lumen_server::account_models::spawn_refresher(
                runtime.store.clone(),
                Arc::clone(&resilience),
            ));
        }

        // Billing usage events (ADR 015). Strictly opt-in: with no
        // [usage_events] block nothing below runs and no metric is registered.
        let usage_events_cancel = CancellationToken::new();
        let usage_events = match (&config.usage_events, &auth_runtime) {
            (Some(ue), Some(runtime)) => {
                Some(boot_usage_events(ue, runtime, &metrics, &usage_events_cancel).await?)
            }
            _ => None,
        };

        // Shared cell so the hot reloader swaps the very cell handlers read.
        let pricing = Arc::new(ArcSwap::from_pointee(CostTable::from_config(&config)));

        // Outbound budget webhooks (ADR 011). Strictly opt-in: with no
        // `[webhooks]` block nothing below runs, no counter is registered and
        // the gateway makes no outbound call to anything but its providers.
        let webhook_cancel = CancellationToken::new();
        let webhooks = boot_webhooks(
            &config,
            &metrics,
            &client,
            auth_runtime.as_ref(),
            &webhook_cancel,
        )
        .await?;

        // Config hot reload (M7 §7.3; scope in the `reload` module docs). The
        // cells below are shared with `AppState` so a swap reaches handlers.
        let image_fetch = Arc::new(ArcSwap::new(build_image_fetch_policy(&config)));
        let token_counter = Arc::new(ArcSwap::new(build_token_counter(&config)));
        let reload_trigger = Arc::new(tokio::sync::Notify::new());
        let health = boot_health(&config, &client, &resilience_metrics);
        let reload_targets = ReloadTargets {
            registry: Arc::clone(&registry),
            pricing: Arc::clone(&pricing),
            resilience: Arc::clone(&resilience),
            metrics: reload_metrics,
            key_backfill: Arc::new(ArcSwap::from_pointee(boot_backfill)),
            key_source,
            auth_knobs,
            webhooks: webhooks.clone(),
            auth_runtime: auth_runtime.clone(),
            image_fetch: Some(Arc::clone(&image_fetch)),
            token_counter: Some(Arc::clone(&token_counter)),
            health: Some(Arc::clone(&health)),
            team_pools: auth_runtime.as_ref().map(|_| Arc::clone(&team_pools)),
        };
        // Cloned before the move into `arm_config_reload`: the admin config
        // routes read and write through the same context the reloader
        // watches, so a `PUT` (file mode) or a granular DB write is exactly
        // what a SIGHUP or file-watch reload would re-read.
        let ctx_for_state = Arc::clone(&ctx);
        let reload_armed = arm_config_reload(ctx, reload_targets, &reload_trigger);

        let state = AppState::new(metrics, registry, tokens, latency)
            .with_guards(guards)
            .with_pricing_cell(pricing)
            .with_resilience(resilience)
            .with_health(health)
            .with_body_limit(config.server.body_limit)
            .with_max_embedding_inputs(config.server.max_embedding_inputs)
            .with_ocr_remote_document_pages(config.server.ocr_remote_document_pages)
            .with_image_fetch_cell(image_fetch)
            .with_token_counter_cell(token_counter)
            .with_config_context(ctx_for_state)
            .with_team_pools(team_pools);
        // Expose the reload trigger only when the reloader is actually armed.
        let state = attach_optional(
            state,
            reload_armed.then(|| Arc::clone(&reload_trigger)),
            auth_runtime.clone(),
            usage_logger,
            webhooks,
        );
        let open_accounting = state.open_accounting.clone();
        let app = build_app(state);

        lifecycle::serve(listener, app, DRAIN_TIMEOUT, lifecycle::shutdown_signal())
            .await
            .context("server error")?;

        // Abandon anything still queued for delivery: webhooks are a
        // convenience signal and the export route is the system of record, so
        // shutdown must never wait on a sick receiver (ADR 011 §2).
        webhook_cancel.cancel();

        // Requests cut at the drain deadline and background recounts settle
        // first, so the final flush holds all of them.
        lifecycle::settle_open_accounting(&open_accounting, SETTLE_TIMEOUT).await;
        drain_on_shutdown(
            auth_runtime,
            usage_writer,
            usage_events,
            usage_events_cancel,
        )
        .await;

        tracing::info!("shutdown complete");
        Ok(())
    })
}

/// Attach the subsystems that exist only in some deployments: the reload
/// trigger (only when the reloader is armed), and the auth runtime, usage log
/// and webhook controller (only when auth is enabled).
fn attach_optional(
    mut state: AppState,
    reload_trigger: Option<Arc<tokio::sync::Notify>>,
    auth_runtime: Option<Arc<AuthRuntime>>,
    usage_logger: Option<lumen_auth::usage::UsageLogger>,
    webhooks: Option<Arc<WebhookController>>,
) -> AppState {
    if let Some(trigger) = reload_trigger {
        state = state.with_reload_trigger(trigger);
    }
    if let Some(runtime) = auth_runtime {
        state = state.with_auth(runtime);
    }
    if let Some(logger) = usage_logger {
        state = state.with_usage(logger);
    }
    if let Some(controller) = webhooks {
        state = state.with_webhooks(controller);
    }
    state
}

/// Build and spawn the usage-event sender (ADR 015). The signing secret must
/// be set and not blank: billing without authenticity is refused at boot.
/// The error names only the variable, never its value. Once, before the
/// sender starts, the instance credentials are confirmed against the Lab
/// (`GET /internal/instances/me`, contract v2 section 3.6).
async fn boot_usage_events(
    config: &lumen_server::config::UsageEventsConfig,
    runtime: &Arc<AuthRuntime>,
    metrics: &Metrics,
    cancel: &CancellationToken,
) -> anyhow::Result<UsageEventsHandle> {
    if let Some(alias) = &config.signing_key_env {
        tracing::warn!(
            variable = %alias,
            "usage_events.signing_key_env is deprecated: name the instance secret with \
             usage_events.secret_env (default LAB_INSTANCE_SECRET)"
        );
    }
    // Validated `Some` (a UUID) at config load whenever the block exists;
    // never fall back to an empty id on the wire.
    let instance_id = config
        .instance_id
        .clone()
        .context("usage_events.instance_id missing after validation")?;
    let secret_var = config.secret_env_name();
    let secret = std::env::var(secret_var)
        .ok()
        .filter(|s| !s.trim().is_empty())
        .with_context(|| {
            format!("[usage_events] requires the {secret_var} env var (the Lab instance secret)")
        })?;
    let metrics = lumen_telemetry::UsageEventMetrics::register(metrics)
        .context("could not register the usage-event metrics")?;
    // No redirects: the body is a signed bill and must reach this endpoint only.
    let timeout = Duration::from_millis(config.timeout_ms);
    let client = lumen_providers::http::build_client_with(timeout, timeout);
    // Confirm the credentials and log who we are to the Lab (contract v2
    // section 3.6). Rejected credentials or an answer for another product
    // or another instance abort boot; an unreachable Lab is only a warning:
    // a control-plane outage must never keep a gateway down.
    let identity_client = lumen_server::lab_identity::LabIdentityClient::new(
        client.clone(),
        &config.url,
        instance_id.clone(),
        secret.clone(),
    );
    match identity_client.fetch().await {
        Ok(identity) => tracing::info!(
            instance_id = %identity.instance_id,
            region = identity.region.as_deref().unwrap_or("-"),
            source = %config.source_label(),
            "Lab instance identity confirmed"
        ),
        Err(error) if error.is_fatal() => anyhow::bail!("[usage_events]: {error}"),
        Err(error) => tracing::warn!(
            %error,
            "Lab instance identity not confirmed at boot; events will still be sent and retried"
        ),
    }
    let sender = Arc::new(lumen_server::usage_events::UsageEventsSender::new(
        runtime.store.clone(),
        client,
        config.events_url(),
        instance_id,
        lumen_server::webhooks::SigningKey::new(secret.into_bytes()),
        config.batch_size,
        metrics,
    ));
    let handle =
        lumen_server::usage_events::spawn_usage_events_sender(Arc::clone(&sender), cancel.clone());
    Ok((sender, handle))
}

/// Clean-shutdown drain, once every request is settled: a final budget flush
/// (so a clean shutdown loses zero accounting), then, side by side, one
/// delivery of the usage events that flush may have written and the usage
/// writer's last rows. `serve` returning and the last accounting record
/// closing dropped every `UsageLogger` clone, which closes the writer's
/// channel. The steps share one deadline ([`FINAL_WRITE_TIMEOUT`]), so
/// shutdown never hangs on a sick database or receiver.
async fn drain_on_shutdown(
    auth_runtime: Option<Arc<AuthRuntime>>,
    usage_writer: Option<tokio::task::JoinHandle<()>>,
    usage_events: Option<UsageEventsHandle>,
    usage_events_cancel: CancellationToken,
) {
    let flush = async {
        if let Some(runtime) = &auth_runtime {
            // The flush outcome only matters to the admin pre-change path; at
            // shutdown there is nothing left to do with a failure.
            let _ = lumen_server::budget_flush::flush_budgets(runtime).await;
        }
    };
    final_write(flush, usage_writer, usage_events, usage_events_cancel).await;
}

/// The steps of [`drain_on_shutdown`], `flush` being the budget flush.
async fn final_write(
    flush: impl std::future::Future<Output = ()>,
    usage_writer: Option<tokio::task::JoinHandle<()>>,
    usage_events: Option<UsageEventsHandle>,
    usage_events_cancel: CancellationToken,
) {
    let deadline = tokio::time::Instant::now() + FINAL_WRITE_TIMEOUT;
    if tokio::time::timeout_at(deadline, flush).await.is_err() {
        tracing::warn!("the final budget flush did not finish in time; giving up");
    }
    let deliver = async {
        let Some((sender, handle)) = usage_events else {
            return;
        };
        // The final flush above may have written events: one bounded
        // delivery attempt now, the rest is durable and goes out next boot.
        usage_events_cancel.cancel();
        let delivery = async {
            let _ = handle.await;
            sender.deliver_once(lumen_auth::now_unix_ms()).await
        };
        if tokio::time::timeout_at(deadline, delivery).await.is_err() {
            tracing::warn!(
                "usage events: final delivery did not finish in time; pending events go out next boot"
            );
        }
    };
    let write = async {
        let Some(writer) = usage_writer else {
            return;
        };
        if tokio::time::timeout_at(deadline, writer).await.is_err() {
            tracing::warn!("usage writer did not drain in time; giving up");
        }
    };
    tokio::join!(deliver, write);
}

/// Arm the config hot reloader (SIGHUP + file watch (file mode only) + admin
/// trigger). A watcher-setup failure only disables reload - the server still
/// runs - so it is logged, not fatal. Returns whether the reloader is armed,
/// so the caller only exposes the admin reload trigger when a reload can
/// actually happen.
fn arm_config_reload(
    ctx: Arc<ConfigContext>,
    targets: ReloadTargets,
    trigger: &Arc<tokio::sync::Notify>,
) -> bool {
    // Captured before `ctx` moves into `spawn_config_reloader`, so the log
    // line below can name what actually got armed: the file watcher never
    // exists in DB mode (`ctx.source.watch_path()` is `None` there), and
    // claiming otherwise would mislead an operator debugging why an external
    // edit to the boot file (DB mode has no dynamic file to watch anyway)
    // never triggered a reload.
    let watch_armed = ctx.kind == ConfigSourceKind::File;
    match spawn_config_reloader(ctx, targets, Arc::clone(trigger)) {
        Ok(_handle) => {
            if watch_armed {
                tracing::info!("config hot reload armed (SIGHUP + file watch + admin trigger)");
            } else {
                tracing::info!(
                    "config hot reload armed (SIGHUP + admin trigger; no file watch in \
                     config_source = \"db\" mode)"
                );
            }
            true
        }
        Err(error) => {
            tracing::warn!(%error, "config hot reload unavailable");
            false
        }
    }
}

/// Seed the provider-health registry (every provider `unknown`) and, when
/// enabled, spawn the background probe task (M6 §6.5). Only providers with a
/// configured `base_url` are probed; vendor-default URLs stay `unknown`. The
/// registry is shared with the reloader, which re-syncs it on every reload,
/// so the task is spawned even when no provider is probeable yet: one added
/// at runtime is picked up on the next tick.
fn boot_health(
    config: &Config,
    client: &reqwest::Client,
    resilience_metrics: &ResilienceMetrics,
) -> Arc<ProviderHealth> {
    let health = Arc::new(ProviderHealth::from_config(config));
    if !config.resilience.health_check_enabled {
        return health;
    }
    if health.targets().is_empty() {
        tracing::warn!(
            "health checks enabled but no provider has a configured base_url; providers on \
             built-in vendor URLs report 'unknown' (never probed)"
        );
    }
    spawn_health_checks(
        client.clone(),
        Arc::clone(&health),
        Some(resilience_metrics.clone()),
        Duration::from_millis(config.resilience.health_check_interval_ms),
        Duration::from_millis(config.resilience.connect_timeout_ms),
    );
    health
}

/// Build the provider routing table over the shared provider HTTP client,
/// and return the separate client for the health probe and the webhook
/// sender.
///
/// The shared provider client sets the default (process-wide) connect
/// timeout and an overall cap that backstops the executor's total timeout
/// (M6 §6.4), and never follows redirects (a 3xx would forward custom
/// provider auth headers to another host). A provider that sets
/// `connect_timeout_ms` gets its own client with the same overall backstop
/// (ADR 005, 2026-07-15 amendment). The returned client has the same
/// timeouts but keeps reqwest's default redirect policy: the health probe
/// and webhook deliveries (ADR 011) carry no provider credential, and a
/// redirecting liveness endpoint or webhook receiver must keep working.
fn build_http_stack(
    config: &Config,
    provider_specs: Vec<lumen_providers::ProviderSpec>,
) -> anyhow::Result<(reqwest::Client, Arc<lumen_providers::Registry>)> {
    let overall_backstop =
        Duration::from_millis(config.resilience.total_timeout_ms.saturating_add(30_000));
    let connect = Duration::from_millis(config.resilience.connect_timeout_ms);
    let provider_client = lumen_providers::http::build_client_with(connect, overall_backstop);
    let registry = Arc::new(
        lumen_providers::Registry::build(provider_specs, provider_client, overall_backstop)
            .context("failed to build provider registry")?,
    );
    let credential_free =
        lumen_providers::http::build_credential_free_client_with(connect, overall_backstop);
    Ok((credential_free, registry))
}

/// The always-on Prometheus collectors, registered against one registry.
/// (The webhook collectors are registered separately, only when a
/// `[webhooks]` block exists - see [`boot_webhooks`].)
struct RegisteredMetrics {
    metrics: Metrics,
    tokens: TokenMetrics,
    latency: LatencyMetrics,
    resilience: ResilienceMetrics,
    reload: ReloadMetrics,
}

/// Create the registry and register every always-on collector.
///
/// `log` is the log writer's handle, absent only when logging was already
/// initialised by someone else: it exposes the lines the log queue dropped.
fn register_metrics(config: &Config, log: Option<&LogHandle>) -> anyhow::Result<RegisteredMetrics> {
    let metrics = Metrics::new();
    let tokens = TokenMetrics::register(&metrics, &config.telemetry.metadata_labels)
        .context("failed to register token metrics")?;
    let latency =
        LatencyMetrics::register(&metrics).context("failed to register latency metrics")?;
    let resilience =
        ResilienceMetrics::register(&metrics).context("failed to register resilience metrics")?;
    let reload = ReloadMetrics::register(&metrics).context("failed to register reload metrics")?;
    if let Some(log) = log {
        log.register_dropped_lines(&metrics)
            .context("failed to register log metrics")?;
    }
    Ok(RegisteredMetrics {
        metrics,
        tokens,
        latency,
        resilience,
        reload,
    })
}

/// Boot the outbound-webhook control surface (ADR 011 and its amendment).
///
/// Returns `None` when auth is off: every event describes a virtual key or a
/// budget group, so without auth there is nothing to signal about and no
/// `/admin` surface to configure it from.
///
/// With auth on, the controller is created but stays **inert** - no queue, no
/// sender task, no Prometheus collector - until something enables webhooks.
/// That something is either a stored row (written by a previous
/// `PUT /admin/webhooks`, which wins) or the `[webhooks]` config block. Either
/// way a `PUT` later in the process's life can enable them from scratch, which
/// is why nothing here depends on the block being present at boot.
///
/// A `[webhooks]` block that cannot be applied is fatal: an operator who
/// declared webhooks and got a silently dead integration is worse off than one
/// whose gateway refused to start. A *stored* row that cannot be applied is
/// not - the database may name an environment variable this deployment does
/// not have, and refusing to boot would leave no way in to fix it - so it is
/// logged and webhooks stay off.
async fn boot_webhooks(
    config: &Config,
    metrics: &Metrics,
    client: &reqwest::Client,
    auth_runtime: Option<&Arc<AuthRuntime>>,
    cancel: &CancellationToken,
) -> anyhow::Result<Option<Arc<WebhookController>>> {
    let Some(auth_runtime) = auth_runtime else {
        // `Config::validate` refuses `[webhooks]` without auth, so a block
        // here would already have failed to load.
        return Ok(None);
    };
    // Internal hosts an admin-supplied receiver may name (SSRF guard on
    // `PUT /admin/webhooks`). Read once: env does not change at runtime.
    let receiver_allowlist = std::env::var(lumen_server::webhooks::ALLOWED_HOSTS_ENV)
        .map(|v| lumen_server::webhooks::parse_receiver_allowlist(&v))
        .unwrap_or_default();
    if !receiver_allowlist.is_empty() {
        tracing::info!(
            hosts = ?receiver_allowlist,
            "webhook receivers set through the admin API may name these internal hosts"
        );
    }
    let controller = Arc::new(
        WebhookController::new(metrics.clone(), client.clone(), cancel.clone())
            .with_receiver_allowlist(receiver_allowlist),
    );
    controller
        .refresh_from_store(&auth_runtime.store, auth_runtime.master.as_ref())
        .await;

    let from_database = controller.stored().is_some();
    match controller.resolve_and_apply(config.webhooks.as_ref(), &auth_runtime.keys) {
        Ok(lumen_auth::events::SettingsSource::None) => {
            tracing::debug!("outbound budget webhooks are off");
        }
        Ok(source) => {
            let settings = controller
                .live_settings()
                .unwrap_or_else(|| unreachable!("an applied source always has live settings"));
            let events: Vec<&str> = settings.events.iter().map(|e| e.as_str()).collect();
            // The URL is operator-configured and secret-free; the signing
            // secret and even its resolved value never appear here.
            tracing::info!(
                ?source,
                url = %settings.url,
                ?events,
                thresholds = ?settings.thresholds,
                signed = controller.is_signed(),
                "outbound budget webhooks enabled"
            );
        }
        Err(error) if from_database => {
            tracing::error!(
                %error,
                "the stored webhook configuration could not be applied; webhooks are off. \
                 Fix it with PUT /admin/webhooks"
            );
        }
        Err(error) => anyhow::bail!("invalid [webhooks] configuration: {error}"),
    }
    Ok(Some(controller))
}

/// The running usage-event sender and its task handle (ADR 015), kept so
/// shutdown can stop the loop and deliver once more.
type UsageEventsHandle = (
    Arc<lumen_server::usage_events::UsageEventsSender>,
    tokio::task::JoinHandle<()>,
);

/// Everything [`boot_auth_stack`] hands back to [`run`].
struct AuthBoot {
    /// The virtual-key auth runtime (in-memory table, store, admin token).
    runtime: Arc<AuthRuntime>,
    /// The usage-log channel handle exposed to the request path.
    usage_logger: lumen_auth::usage::UsageLogger,
    /// The usage writer task (drained on shutdown).
    usage_writer: tokio::task::JoinHandle<()>,
    /// Boot-time DB provider-key snapshot (seeds the hot-reload backfill cell).
    key_backfill: HashMap<String, String>,
    /// DB key source the reloader re-reads on every reload (rotation support).
    key_source: Arc<ProviderKeySource>,
    /// Live auth knobs the flush/purge tasks read and a reload retunes.
    auth_knobs: Arc<AuthKnobs>,
}

/// Periodic budget flush: memory → DB, keys then group pools (ADR 009) on
/// the same cadence. A crash loses at most one interval of *accounting*;
/// enforcement lives in memory and is reloaded from the last flush at boot.
/// The cadence is read live from `knobs` so a hot reload retunes it without
/// a restart (a sleep loop, since a live period change can't be pushed into
/// a fixed `tokio::time::Interval`).
fn spawn_budget_flush_task(runtime: Arc<AuthRuntime>, knobs: Arc<AuthKnobs>) {
    tokio::spawn(async move {
        loop {
            // `.max(1)` guards a reload that disabled auth (knob validated to be
            // non-zero while auth is enabled, but a disabling reload sets 0).
            let interval = Duration::from_millis(knobs.flush_interval_ms().max(1));
            tokio::time::sleep(interval).await;
            // A failure is logged inside and retried by the next interval.
            let _ = lumen_server::budget_flush::flush_budgets(&runtime).await;
        }
    });
}

/// Lab mode (ADR 015): the billing policy and the Lab alert sink. The states
/// persisted with earlier alerts resume each subject's budget period, so a
/// restart neither replays nor loses an alert (amendment 2026-11-20).
async fn enable_lab_mode(
    keys: &AuthState,
    store: &KeyStore,
    config: &Config,
) -> anyhow::Result<()> {
    let Some(usage_events) = &config.usage_events else {
        return Ok(());
    };
    keys.set_billing(Some(Arc::new(lumen_auth::billing::BillingPolicy {
        source: usage_events.source_label().to_owned(),
    })));
    tracing::info!(source = %usage_events.source_label(), "billing usage events enabled");
    let states = store
        .load_lab_budget_states()
        .await
        .context("failed to load Lab alert states")?;
    keys.set_lab_alerts(
        Some(Arc::new(lumen_auth::lab_alerts::LabAlerts::default())),
        &states,
    );
    Ok(())
}

/// Refuse to bill with a live group whose `account_ref` is not a UUID (ADR
/// 015): the admin API only enforces the shape while `[usage_events]` is on,
/// so a ref written before it was enabled would be sent as an `account_id`
/// the Lab rejects forever. The error names only the group ids.
fn ensure_account_refs_are_uuids(groups: &[GroupRecord]) -> anyhow::Result<()> {
    let offending: Vec<&str> = groups
        .iter()
        .filter(|g| {
            g.account_ref
                .as_deref()
                .is_some_and(|r| !lumen_auth::billing::is_uuid(r))
        })
        .map(|g| g.id.as_str())
        .collect();
    if offending.is_empty() {
        return Ok(());
    }
    anyhow::bail!(
        "[usage_events] requires every group's account_ref to be a Lab account UUID; \
         these groups have one that is not: {}. Boot without [usage_events], \
         PATCH /admin/groups/{{id}} each of them with the account UUID (or null), \
         then re-enable the block",
        offending.join(", ")
    )
}

/// Boot the M5 auth stack: master key, SQLite store, provider-key back-fill,
/// in-memory key table, usage writer, periodic budget flush and retention
/// purge. The flush and purge tasks read their cadence/window from the shared
/// [`AuthKnobs`] so a hot reload retunes them with no restart.
///
/// `prebuilt_store`: `Some` when the caller already opened the auth database
/// as part of its own boot sequence (ADR 012 `config_source = "db"`, which
/// must open the store early to load the dynamic document before `Config` is
/// even fully known) - reused here instead of opening a second pool onto the
/// same file. File mode always passes `None`, taking today's own-connect path
/// byte-for-byte.
async fn boot_auth_stack(
    config: &Config,
    provider_specs: &mut [lumen_providers::ProviderSpec],
    prebuilt_store: Option<KeyStore>,
    tokens: &TokenMetrics,
) -> anyhow::Result<AuthBoot> {
    use zeroize::Zeroize;
    let mut master_value = std::env::var(MASTER_KEY_ENV).with_context(|| {
        format!("auth.enabled requires the {MASTER_KEY_ENV} env var (64 hex chars)")
    })?;
    let master = MasterKey::from_env_value(&master_value)
        .with_context(|| format!("invalid {MASTER_KEY_ENV}"))?;
    // A live knob cell shared with the flush/purge tasks and swapped on reload.
    let auth_knobs = Arc::new(AuthKnobs::from_config(config));

    let store = match prebuilt_store {
        Some(store) => store,
        None => KeyStore::connect(&config.auth.db_url())
            .await
            .with_context(|| format!("failed to open auth database '{}'", config.auth.db_path))?,
    };

    // Provider keys stored encrypted in the DB back-fill any provider whose
    // env var is unset (env vars stay the primary source). The snapshot is
    // handed to the hot-reload path so a reload re-applies these keys instead
    // of stripping them (they are absent from the env-only spec rebuild).
    let mut key_backfill = HashMap::new();
    for spec in provider_specs.iter_mut() {
        if spec.api_key.is_none() {
            if let Some(key) = store
                .load_provider_key(&spec.name, &master)
                .await
                .with_context(|| format!("failed to decrypt stored provider key '{}'", spec.name))?
            {
                spec.api_key = Some(key.clone());
                key_backfill.insert(spec.name.clone(), key);
            }
        }
    }

    let groups = store
        .load_groups()
        .await
        .context("failed to load budget groups")?;
    let group_count = groups.len();
    if config.usage_events.is_some() {
        ensure_account_refs_are_uuids(&groups)?;
    }
    let entries = store
        .load_auth_entries()
        .await
        .context("failed to load virtual keys")?;
    let keys = AuthState::load(groups, entries);
    enable_lab_mode(&keys, &store, config).await?;
    tracing::info!(key_count = keys.len(), group_count, "virtual keys loaded");

    // Rows the writer finally discards (a batch the DB refused twice) land in
    // the same `lumen_usage_log_dropped_total` as the channel-full drops.
    let dropped = tokens.clone();
    let (logger, writer) = spawn_usage_writer_with_drop_hook(
        store.clone(),
        UsageWriterConfig {
            capacity: config.auth.usage_channel_capacity,
            batch_max: config.auth.usage_batch_max,
            flush_interval: Duration::from_millis(config.auth.usage_flush_ms),
        },
        Arc::new(move |rows| (0..rows).for_each(|_| dropped.inc_usage_dropped())),
    );

    // The reloader re-reads DB provider keys on each reload (rotation without a
    // restart). It needs its own master handle (the runtime's is moved in
    // below), built here before the clear master string is wiped.
    let source_master = MasterKey::from_env_value(&master_value)
        .with_context(|| format!("invalid {MASTER_KEY_ENV}"))?;
    let key_source = Arc::new(ProviderKeySource::new(store.clone(), source_master));

    let runtime = Arc::new(AuthRuntime {
        keys,
        store: store.clone(),
        admin_token_hash: hash_key(&master_value),
        master: Some(master),
    });
    // The raw master key is now only needed as the redacted `MasterKey` bytes
    // (zeroized on drop) and the one-way admin hash; wipe the clear copy.
    master_value.zeroize();

    spawn_budget_flush_task(Arc::clone(&runtime), Arc::clone(&auth_knobs));
    if config.usage_events.is_some() {
        lumen_server::lab_alerts::spawn_key_expiry_task(store.clone());
    }

    // Retention purge: drop usage_log rows older than the window. The window is
    // read live from `auth_knobs` each tick so a reload retunes it in place.
    let purge_knobs = Arc::clone(&auth_knobs);
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(3_600));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            // `None` = a zero window (a reload that disabled auth stores 0):
            // skip, never purge with a cutoff of "now".
            let Some(cutoff) = purge_knobs.retention_cutoff(now_unix()) else {
                continue;
            };
            match store.purge_usage_older_than(cutoff).await {
                Ok(0) => {}
                Ok(purged) => tracing::info!(purged, "usage-log retention purge"),
                Err(error) => tracing::warn!(%error, "usage-log purge failed"),
            }
        }
    });

    Ok(AuthBoot {
        runtime,
        usage_logger: logger,
        usage_writer: writer,
        key_backfill,
        key_source,
        auth_knobs,
    })
}

/// `config migrate`: rewrite the dynamic config document (ADR 014). Errors go
/// to stderr; nothing here logs config content.
fn run_config_migrate(path: &Path, dry_run: bool, namespace: &str) -> ExitCode {
    match run_config_migrate_inner(path, dry_run, namespace) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err:#}");
            ExitCode::FAILURE
        }
    }
}

/// Print each migration note on stderr.
fn report_migration_notes(notes: &[String]) {
    for note in notes {
        eprintln!("note: {note}");
    }
}

/// Create `path` exclusively (an existing file or symlink there is refused,
/// never followed; a planted link cannot redirect a privileged run's write).
/// The file is born owner-only, then takes `meta`'s permission bits and, on
/// Unix when this process may set them, its owner and group, all before any
/// content is written. Returns the open handle.
fn create_exclusive(path: &Path, meta: &std::fs::Metadata) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let file = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // Best effort: only a privileged process may give a file away.
        let _ = std::os::unix::fs::fchown(&file, Some(meta.uid()), Some(meta.gid()));
    }
    if let Err(e) = file.set_permissions(meta.permissions()) {
        let _ = std::fs::remove_file(path);
        return Err(e);
    }
    Ok(file)
}

/// Write `text` through `file` and flush it to disk.
fn write_synced(mut file: std::fs::File, text: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    file.write_all(text.as_bytes())?;
    file.sync_all()
}

/// Write the pre-migration text to `backup`, replacing an earlier backup,
/// with the config file's permissions (`meta`). Whatever sits at that path is
/// unlinked first (a symlink is removed, never followed), then the file is
/// created exclusively, so a link planted in between is refused.
fn write_backup(text: &str, backup: &Path, meta: &std::fs::Metadata) -> anyhow::Result<()> {
    match std::fs::remove_file(backup) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).context("failed to remove the previous backup"),
    }
    write_synced(create_exclusive(backup, meta)?, text)?;
    Ok(())
}

/// Replace the file at `path` with `text` atomically (staging file + rename)
/// while keeping what the operator set on it: a symlink stays a symlink (its
/// target is rewritten), and the target's permission bits carry over. On Unix
/// the owner and group are carried over too when this process may set them
/// (for example when run through `sudo`); otherwise they are left as created.
fn replace_file_in_place(path: &Path, text: &str) -> anyhow::Result<()> {
    let target = std::fs::canonicalize(path)
        .with_context(|| format!("failed to resolve '{}'", path.display()))?;
    let meta = std::fs::metadata(&target)
        .with_context(|| format!("failed to read the metadata of '{}'", target.display()))?;
    let mut staging_name = target
        .file_name()
        .map(std::ffi::OsStr::to_os_string)
        .unwrap_or_default();
    staging_name.push(".migrating");
    let staging = target.with_file_name(staging_name);
    let file = create_exclusive(&staging, &meta).with_context(|| {
        format!(
            "failed to create '{}' (if it is left over from an interrupted run, remove it and retry)",
            staging.display()
        )
    })?;
    if let Err(err) = write_synced(file, text) {
        let _ = std::fs::remove_file(&staging);
        return Err(err).context("failed to write the migrated config");
    }
    std::fs::rename(&staging, &target).context("failed to replace the config file")?;
    Ok(())
}

/// The fallible body of [`run_config_migrate`]: file mode rewrites the boot
/// file (backup first, then staging file + rename); DB mode rewrites the
/// stored document through the compare-and-swap `persist`.
fn run_config_migrate_inner(path: &Path, dry_run: bool, namespace: &str) -> anyhow::Result<()> {
    use lumen_server::config::boot_view;
    use lumen_server::config_migrate::migrate_document_with;

    let label = path.display().to_string();
    let boot_text =
        std::fs::read_to_string(path).with_context(|| format!("failed to read '{label}'"))?;
    let boot = boot_view(&boot_text, &label)?;
    match boot.config_source {
        ConfigSourceKind::File => {
            let migration = migrate_document_with(&boot_text, namespace)?;
            if !migration.changed {
                println!("nothing to migrate in '{label}'");
                return Ok(());
            }
            report_migration_notes(&migration.notes);
            Config::load_text(&migration.text, &label)
                .context("the migrated config does not validate")?;
            if dry_run {
                print!("{}", migration.text);
                return Ok(());
            }
            let backup = path.with_extension("toml.bak");
            let meta = std::fs::metadata(path)
                .with_context(|| format!("failed to read the metadata of '{label}'"))?;
            write_backup(&boot_text, &backup, &meta)
                .with_context(|| format!("failed to back up to '{}'", backup.display()))?;
            replace_file_in_place(path, &migration.text)?;
            println!("migrated '{label}' (backup: '{}')", backup.display());
            Ok(())
        }
        ConfigSourceKind::Db => {
            anyhow::ensure!(
                boot.auth_enabled,
                "config_source = \"db\" requires [auth] enabled = true"
            );
            let auth = lumen_server::config::AuthConfig {
                db_path: boot.db_path,
                ..Default::default()
            };
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            runtime.block_on(migrate_db_config(path, &auth.db_url(), dry_run, namespace))
        }
    }
}

/// DB-mode body of `config migrate`: load the stored document, migrate and
/// validate it against the boot file, then persist it as a new version.
async fn migrate_db_config(
    path: &Path,
    db_url: &str,
    dry_run: bool,
    namespace: &str,
) -> anyhow::Result<()> {
    use lumen_server::config_migrate::migrate_document_with;

    let store = KeyStore::connect(db_url)
        .await
        .context("failed to open the auth database")?;
    let source = DbSource::new(store);
    let current = source.load().await?;
    let migration = migrate_document_with(&current.toml, namespace)?;
    if !migration.changed {
        println!("nothing to migrate in the database config");
        return Ok(());
    }
    report_migration_notes(&migration.notes);
    Config::load_with_dynamic(path, &migration.text)
        .context("the migrated config does not validate")?;
    if dry_run {
        print!("{}", migration.text);
        return Ok(());
    }
    source.persist(&migration.text, &current.hash).await?;
    println!("migrated the database config (a new config version was written)");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// docs/operations/deployment.md states these times, and tells the
    /// operator to set the supervisor's stop timeout to 45 s.
    #[test]
    fn a_shutdown_leaves_headroom_under_the_documented_stop_timeout() {
        let after_drain = lifecycle::CUT_TIMEOUT + SETTLE_TIMEOUT + FINAL_WRITE_TIMEOUT;
        assert_eq!(after_drain, Duration::from_secs(8));
        assert!(DRAIN_TIMEOUT + after_drain <= Duration::from_secs(40));
    }

    /// Every step of the final write is stuck: together they still take one
    /// `FINAL_WRITE_TIMEOUT`.
    #[tokio::test]
    async fn the_final_accounting_write_has_one_deadline_for_all_its_steps() {
        let metrics = lumen_telemetry::Metrics::new();
        let sender = lumen_server::usage_events::UsageEventsSender::new(
            lumen_auth::store::KeyStore::in_memory().await.unwrap(),
            reqwest::Client::new(),
            "http://127.0.0.1:1/internal/events".to_owned(),
            "instance".to_owned(),
            lumen_server::webhooks::SigningKey::new(b"secret".to_vec()),
            10,
            lumen_telemetry::usage_events::UsageEventMetrics::register(&metrics).unwrap(),
        );
        let stuck = || tokio::spawn(std::future::pending::<()>());
        tokio::time::pause();
        let start = tokio::time::Instant::now();
        let slow_flush = tokio::time::sleep(FINAL_WRITE_TIMEOUT * 10);
        let write = final_write(
            slow_flush,
            Some(stuck()),
            Some((Arc::new(sender), stuck())),
            CancellationToken::new(),
        );
        tokio::time::timeout(Duration::from_secs(60), write)
            .await
            .expect("the write is bounded");
        assert!(start.elapsed() <= FINAL_WRITE_TIMEOUT + Duration::from_millis(100));
    }

    /// The client `build_http_stack` hands to the health probe and the
    /// webhook sender carries no provider credential, so it must keep
    /// following redirects (the registry's provider client never does).
    #[tokio::test]
    async fn http_stack_client_for_probes_and_webhooks_follows_redirects() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let target = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/ok"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&target)
            .await;
        let upstream = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(301)
                    .insert_header("location", format!("{}/ok", target.uri()).as_str()),
            )
            .mount(&upstream)
            .await;

        let (client, _registry) =
            build_http_stack(&Config::default(), Vec::new()).expect("stack builds");
        let response = client
            .get(format!("{}/health", upstream.uri()))
            .send()
            .await
            .expect("request succeeds");
        assert_eq!(response.status(), 200);
    }

    fn args(values: &[&str]) -> impl Iterator<Item = String> {
        values
            .iter()
            .map(|s| (*s).to_owned())
            .collect::<Vec<_>>()
            .into_iter()
    }

    #[test]
    fn no_args_serves_the_default_config_path() {
        let action = parse_args_from(args(&[])).expect("no args should parse");
        assert_eq!(action, Action::Serve(PathBuf::from("config.toml")));
    }

    #[test]
    fn short_config_flag_sets_the_path() {
        let action = parse_args_from(args(&["-c", "custom.toml"])).expect("-c should parse");
        assert_eq!(action, Action::Serve(PathBuf::from("custom.toml")));
    }

    #[test]
    fn long_config_flag_with_equals_sets_the_path() {
        let action =
            parse_args_from(args(&["--config=custom.toml"])).expect("--config= should parse");
        assert_eq!(action, Action::Serve(PathBuf::from("custom.toml")));
    }

    #[test]
    fn missing_config_value_is_an_error() {
        let err = parse_args_from(args(&["--config"])).expect_err("bare --config must error");
        assert!(err.contains("--config requires a path argument"));
    }

    #[test]
    fn unexpected_argument_is_an_error() {
        let err = parse_args_from(args(&["--bogus"])).expect_err("unknown flag must error");
        assert!(err.contains("--bogus"));
    }

    #[test]
    fn check_config_flag_defaults_to_the_default_config_path() {
        let action =
            parse_args_from(args(&["--check-config"])).expect("--check-config should parse");
        assert_eq!(action, Action::CheckConfig(PathBuf::from("config.toml")));
    }

    #[test]
    fn check_config_flag_combines_with_an_explicit_config_path() {
        let action = parse_args_from(args(&["--check-config", "-c", "ci.toml"]))
            .expect("--check-config with -c should parse");
        assert_eq!(action, Action::CheckConfig(PathBuf::from("ci.toml")));

        // Order independence: the path flag may come first too.
        let action = parse_args_from(args(&["--config=ci.toml", "--check-config"]))
            .expect("-c with --check-config should parse");
        assert_eq!(action, Action::CheckConfig(PathBuf::from("ci.toml")));
    }

    #[test]
    fn help_flag_wins_and_returns_help() {
        let action = parse_args_from(args(&["--check-config", "-h"])).expect("-h should parse");
        assert_eq!(action, Action::Help);
    }

    // ---- `keys` subcommand (issue #68) --------------------------------------

    #[test]
    fn keys_create_parses_every_flag() {
        let action = parse_args_from(args(&[
            "keys",
            "create",
            "--config",
            "prod.toml",
            "--name",
            "team-search",
            "--budget-max",
            "50.5",
            "--rpm-limit",
            "60",
            "--tpm-limit",
            "100000",
            "--expires-at",
            "1752537600",
        ]))
        .expect("keys create with all flags should parse");
        assert_eq!(
            action,
            Action::Keys(KeysAction::Create {
                config: PathBuf::from("prod.toml"),
                name: "team-search".to_owned(),
                group_id: None,
                budget_max: Some(50.5),
                rpm_limit: Some(60),
                tpm_limit: Some(100_000),
                expires_at: Some(1_752_537_600),
            })
        );
    }

    #[test]
    fn keys_create_parses_a_group_id() {
        let action = parse_args_from(args(&[
            "keys",
            "create",
            "--name",
            "proj-a",
            "--group-id",
            "grp-1",
        ]))
        .expect("keys create with --group-id should parse");
        assert_eq!(
            action,
            Action::Keys(KeysAction::Create {
                config: PathBuf::from("config.toml"),
                name: "proj-a".to_owned(),
                group_id: Some("grp-1".to_owned()),
                budget_max: None,
                rpm_limit: None,
                tpm_limit: None,
                expires_at: None,
            })
        );
    }

    #[test]
    fn keys_create_rejects_a_blank_group_id() {
        let err = parse_args_from(args(&["keys", "create", "--name", "x", "--group-id", " "]))
            .expect_err("a whitespace-only group id must error");
        assert!(err.contains("--group-id"), "error was: {err}");
    }

    #[test]
    fn keys_create_defaults_config_and_leaves_limits_unset() {
        let action = parse_args_from(args(&["keys", "create", "--name", "bootstrap"]))
            .expect("minimal keys create should parse");
        assert_eq!(
            action,
            Action::Keys(KeysAction::Create {
                config: PathBuf::from("config.toml"),
                name: "bootstrap".to_owned(),
                group_id: None,
                budget_max: None,
                rpm_limit: None,
                tpm_limit: None,
                expires_at: None,
            })
        );
    }

    #[test]
    fn keys_create_requires_a_name() {
        let err = parse_args_from(args(&["keys", "create"]))
            .expect_err("keys create without --name must error");
        assert!(err.contains("--name"), "error was: {err}");
    }

    #[test]
    fn keys_create_rejects_a_blank_name() {
        let err = parse_args_from(args(&["keys", "create", "--name", "  "]))
            .expect_err("a whitespace-only name must error");
        assert!(err.contains("--name"), "error was: {err}");
    }

    #[test]
    fn keys_create_rejects_a_non_numeric_budget() {
        let err = parse_args_from(args(&[
            "keys",
            "create",
            "--name",
            "x",
            "--budget-max",
            "cheap",
        ]))
        .expect_err("a non-numeric budget must error");
        assert!(err.contains("--budget-max"), "error was: {err}");
        assert!(err.contains("cheap"), "error was: {err}");
    }

    #[test]
    fn keys_list_parses_with_an_explicit_config() {
        let action = parse_args_from(args(&["keys", "list", "-c", "prod.toml"]))
            .expect("keys list should parse");
        assert_eq!(
            action,
            Action::Keys(KeysAction::List {
                config: PathBuf::from("prod.toml"),
            })
        );
    }

    #[test]
    fn keys_without_a_subcommand_is_an_error() {
        let err = parse_args_from(args(&["keys"])).expect_err("bare `keys` must error");
        assert!(err.contains("create"), "error was: {err}");
        assert!(err.contains("list"), "error was: {err}");
    }

    #[test]
    fn keys_with_an_unknown_subcommand_is_an_error() {
        let err = parse_args_from(args(&["keys", "rotate"]))
            .expect_err("unknown keys subcommand must error");
        assert!(err.contains("rotate"), "error was: {err}");
    }

    #[test]
    fn keys_with_an_unknown_flag_is_an_error() {
        let err = parse_args_from(args(&["keys", "create", "--name", "x", "--bogus"]))
            .expect_err("unknown keys flag must error");
        assert!(err.contains("--bogus"), "error was: {err}");
    }

    #[test]
    fn keys_help_returns_help() {
        let action = parse_args_from(args(&["keys", "--help"])).expect("keys --help should parse");
        assert_eq!(action, Action::Help);
    }

    #[test]
    fn keys_create_rejects_a_non_finite_budget() {
        // NaN and infinity parse as f64 but would silently become an
        // UNLIMITED budget: they must be refused, not accepted.
        for bad in ["NaN", "nan", "inf", "-inf", "infinity"] {
            let err = parse_args_from(args(&[
                "keys",
                "create",
                "--name",
                "x",
                "--budget-max",
                bad,
            ]))
            .expect_err("a non-finite budget must error");
            assert!(err.contains("--budget-max"), "error for '{bad}' was: {err}");
        }
    }

    #[test]
    fn keys_create_rejects_negative_values() {
        let cases = [
            ("--budget-max", "-5"),
            ("--rpm-limit", "-1"),
            ("--tpm-limit", "-100"),
            ("--expires-at", "-1"),
        ];
        for (flag, value) in cases {
            let err = parse_args_from(args(&["keys", "create", "--name", "x", flag, value]))
                .expect_err("a negative value must error");
            assert!(err.contains(flag), "error for '{flag} {value}' was: {err}");
        }
    }

    #[test]
    fn keys_flags_accept_the_equals_form() {
        let action = parse_args_from(args(&[
            "keys",
            "create",
            "--config=prod.toml",
            "--name=team-search",
            "--group-id=grp-1",
            "--budget-max=50.5",
            "--rpm-limit=60",
            "--tpm-limit=100000",
            "--expires-at=1752537600",
        ]))
        .expect("keys create with --flag=value should parse");
        assert_eq!(
            action,
            Action::Keys(KeysAction::Create {
                config: PathBuf::from("prod.toml"),
                name: "team-search".to_owned(),
                group_id: Some("grp-1".to_owned()),
                budget_max: Some(50.5),
                rpm_limit: Some(60),
                tpm_limit: Some(100_000),
                expires_at: Some(1_752_537_600),
            })
        );

        let action = parse_args_from(args(&["keys", "list", "--config=prod.toml"]))
            .expect("keys list with --config= should parse");
        assert_eq!(
            action,
            Action::Keys(KeysAction::List {
                config: PathBuf::from("prod.toml"),
            })
        );
    }

    #[test]
    fn config_migrate_parses_with_path_and_dry_run() {
        let action =
            parse_args_from(args(&["config", "migrate", "-c", "prod.toml", "--dry-run"])).unwrap();
        assert_eq!(
            action,
            Action::ConfigMigrate {
                config: PathBuf::from("prod.toml"),
                dry_run: true,
                virtual_namespace: "lumen".to_owned(),
            }
        );
        let action = parse_args_from(args(&["config", "migrate"])).unwrap();
        assert_eq!(
            action,
            Action::ConfigMigrate {
                config: PathBuf::from("config.toml"),
                dry_run: false,
                virtual_namespace: "lumen".to_owned(),
            }
        );
        let action = parse_args_from(args(&["config", "migrate", "--config=x.toml"])).unwrap();
        assert_eq!(
            action,
            Action::ConfigMigrate {
                config: PathBuf::from("x.toml"),
                dry_run: false,
                virtual_namespace: "lumen".to_owned(),
            }
        );
        let action = parse_args_from(args(&[
            "config",
            "migrate",
            "--virtual-namespace",
            "meilisearch",
        ]))
        .unwrap();
        assert_eq!(
            action,
            Action::ConfigMigrate {
                config: PathBuf::from("config.toml"),
                dry_run: false,
                virtual_namespace: "meilisearch".to_owned(),
            }
        );
        assert!(parse_args_from(args(&["config", "migrate", "--virtual-namespace=a/b"])).is_err());
        assert!(parse_args_from(args(&["config"])).is_err());
        assert!(parse_args_from(args(&["config", "explode"])).is_err());
        assert!(parse_args_from(args(&["config", "migrate", "--bogus"])).is_err());
    }
}
