//! The `ConfigSource` abstraction (ADR 012): where the config document lives
//! and how it is read and atomically replaced, behind a trait so the file
//! source ([`FileSource`]) and the SQLite source ([`DbSource`]) share one API
//! and every caller stays mode-agnostic.
//!
//! [`FileSource`] is the extraction of the file read / staged-write machinery
//! that used to live inline in `admin::apply_config_document`: unique `.tmp`
//! staging, a `.bak` of the previous document, and an atomic rename, all
//! behind a compare-and-swap [`ConfigSource::persist`]. Validation is
//! deliberately NOT part of this module: the admin pipeline validates a
//! candidate document before ever calling `persist`, and the hot-reload path
//! re-validates independently after. `persist` only owns the "does this write
//! land" question, never "is this document any good".

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use lumen_auth::crypto::MasterKey;
use lumen_auth::store::KeyStore;
use lumen_providers::RegistryError;

use crate::config::{ensure_dynamic_only, Config, ConfigError, ConfigSourceKind};

/// A config document read from a [`ConfigSource`], paired with the content
/// hash a later `persist` must present as `expected_hash` to replace it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionedConfig {
    /// The document's contents, byte for byte (as UTF-8 text).
    pub toml: String,
    /// [`config_hash`] of `toml`'s bytes.
    pub hash: String,
}

/// Content hash of a config document: BLAKE3, lowercase hex.
///
/// Used as the concurrency token for `PUT /admin/config` and for every
/// [`ConfigSource::persist`] compare-and-swap. It is a change detector, not a
/// security boundary.
#[must_use]
pub fn config_hash(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

/// The document a [`ConfigSource`] is deemed to hold before anything has ever
/// been written to it: the empty string. A DB-backed source with no row yet
/// starts here, the same way a file source starting from a zero-byte file
/// would.
pub const EMPTY_DOC: &str = "";

/// [`config_hash`] of [`EMPTY_DOC`], i.e. the hash a fresh, never-written
/// [`ConfigSource`] reports.
#[must_use]
pub fn empty_doc_hash() -> String {
    config_hash(EMPTY_DOC.as_bytes())
}

/// Failure from a [`ConfigSource`] operation.
///
/// Never reaches an HTTP client directly: callers (`admin::apply_config_document`
/// today) map this onto the existing `GatewayError` taxonomy, which already
/// carries the stable `LM-xxxx` codes documented in `docs/errors.md`.
#[derive(Debug, thiserror::Error)]
pub enum ConfigSourceError {
    /// A filesystem operation failed (read, write, rename, ...).
    #[error("config source I/O error: {0}")]
    Io(String),
    /// A `persist` compare-and-swap lost the race: the stored document no
    /// longer matches `expected_hash`. Carries the hash actually stored now,
    /// so the caller can decide whether to re-read and retry.
    #[error("config changed since it was read (current hash {current_hash})")]
    Stale {
        /// The hash of the document currently stored, as of this rejection.
        current_hash: String,
    },
    /// A database-backed source failed: produced by [`DbSource`]'s `load`
    /// and `persist` ([`FileSource`] never produces this variant).
    #[error("config source database error: {0}")]
    Db(String),
    /// The stored bytes are not valid UTF-8, so they cannot be returned as a
    /// [`VersionedConfig::toml`] string.
    #[error("config document is not valid UTF-8")]
    NotUtf8,
}

/// Where the live config document lives, and how it is read and atomically
/// replaced.
///
/// Every method is safe to call from an async context: an implementation
/// that touches the filesystem or a database runs that work off the tokio
/// runtime (e.g. via `spawn_blocking`), never blocking a worker thread.
#[async_trait::async_trait]
pub trait ConfigSource: Send + Sync {
    /// Read the current document and its hash.
    async fn load(&self) -> Result<VersionedConfig, ConfigSourceError>;

    /// Compare-and-swap: replace the stored document with `toml` iff the
    /// document currently stored still hashes to `expected_hash`. Returns the
    /// new hash on success, or [`ConfigSourceError::Stale`] (carrying the
    /// hash actually stored) when another writer landed first.
    ///
    /// Does not validate `toml`: the caller is expected to have validated the
    /// candidate document already (see the module docs).
    async fn persist(&self, toml: &str, expected_hash: &str) -> Result<String, ConfigSourceError>;

    /// File path an external writer (a human editor, a GitOps sync) might
    /// change, for a hot-reload watcher to arm on. `None` means there is no
    /// such path - a change can only ever arrive through this trait's own
    /// `persist` (e.g. [`DbSource`], which has no on-disk mirror).
    fn watch_path(&self) -> Option<&Path>;
}

/// [`ConfigSource`] backed by a plain file on disk (`config_source = "file"`,
/// the default). The file stays the source of truth; `.bak`
/// of the previous document is kept alongside it on every successful
/// `persist`.
///
/// `Clone` (cheap: one `PathBuf`) is what lets `load`/`persist` below move an
/// owned copy of `self` into `tokio::task::spawn_blocking`'s `'static`
/// closure instead of trying to smuggle a borrow of `&self` across the
/// thread hop.
#[derive(Debug, Clone)]
pub struct FileSource {
    path: PathBuf,
}

impl FileSource {
    /// Back this source with the config file at `path`. Does not touch the
    /// filesystem; `path` need not exist yet (a first `load` will fail with
    /// [`ConfigSourceError::Io`] if it doesn't).
    #[must_use]
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    /// Blocking half of [`ConfigSource::load`]: read `self.path` and hash it.
    /// Never call this from a runtime worker thread; only from
    /// `spawn_blocking` or another already-blocking context (e.g.
    /// `admin::apply_config_document`, which runs inside its own
    /// `spawn_blocking`).
    pub(crate) fn load_blocking(&self) -> Result<VersionedConfig, ConfigSourceError> {
        let bytes = std::fs::read(&self.path)
            .map_err(|e| ConfigSourceError::Io(format!("reading config: {e}")))?;
        let toml = String::from_utf8(bytes).map_err(|_| ConfigSourceError::NotUtf8)?;
        let hash = config_hash(toml.as_bytes());
        Ok(VersionedConfig { toml, hash })
    }

    /// Blocking half of [`ConfigSource::persist`]: the exact staged-write
    /// sequence that used to live inline in `admin::apply_config_document`
    /// (unique `.tmp` staging, permission preservation, a `.bak` of the
    /// previous document, atomic rename, best-effort directory fsync), with
    /// the CAS check re-run against the on-disk hash inside this same
    /// blocking section so a write racing a concurrent external edit (a human
    /// editor, a GitOps sync) is caught rather than silently lost. Never call
    /// this from a runtime worker thread; see [`Self::load_blocking`].
    pub(crate) fn persist_blocking(
        &self,
        toml: &str,
        expected_hash: &str,
    ) -> Result<String, ConfigSourceError> {
        // Resolve the path once and do everything at the resolved location.
        // A config path is often a symlink (`/etc/lumen/config.toml` pointing
        // into a managed directory): renaming a staged file over `self.path`
        // itself would replace the LINK with a regular file and silently
        // sever it from its target. `replace_file_in_place` in `main.rs`
        // canonicalises for the same reason. Staging next to the resolved
        // target also keeps the rename on one filesystem, which a link into
        // another mount would not.
        let resolved = std::fs::canonicalize(&self.path)
            .map_err(|e| ConfigSourceError::Io(format!("resolving config path: {e}")))?;
        let path = resolved.as_path();

        let current = std::fs::read(path)
            .map_err(|e| ConfigSourceError::Io(format!("reading config: {e}")))?;
        let current_hash = config_hash(&current);
        if current_hash != expected_hash {
            return Err(ConfigSourceError::Stale { current_hash });
        }

        // Unique per call (process id + a monotonic counter): a process that
        // was killed or crashed mid-persist can leave a stale `.tmp` behind,
        // and a fixed name would let a later call mistake it for its own
        // staging file. Same directory as `path` throughout - a rename is
        // only atomic within one filesystem.
        let staged = path.with_extension(format!("toml.{}.tmp", unique_suffix()));
        // Armed BEFORE the file is created, not after the write block: a
        // failing `write_all` or `sync_all` (a full disk is the realistic
        // trigger) returns through `?` with the file already created, and a
        // guard armed after the block would never see it. `commit()` is the
        // only way to suppress the removal, called exactly once, after the
        // rename that consumes the file.
        let staging = StagingGuard::new(&staged);
        {
            // `File::create` + `write_all` + `sync_all`, not `std::fs::write`:
            // `sync_all` is the step that actually matters here. `rename`
            // only makes the NAME change atomic; it says nothing about
            // whether the bytes behind the old name ever reached disk. On
            // ext4 with delayed allocation in particular, the rename's
            // metadata can be durable while the data blocks are not, so a
            // crash shortly after a persist can leave `path` pointing at a
            // zero-length file - `.bak` still holds the previous good
            // document, but nothing tells the operator to reach for it.
            // Flushing the data before the rename closes that window.
            let mut file = std::fs::File::create(&staged)
                .map_err(|e| ConfigSourceError::Io(format!("staging config: {e}")))?;
            file.write_all(toml.as_bytes())
                .map_err(|e| ConfigSourceError::Io(format!("staging config: {e}")))?;
            file.sync_all()
                .map_err(|e| ConfigSourceError::Io(format!("staging config: {e}")))?;
        }

        // `File::create` above always creates with mode `0o666 & !umask` -
        // typically `0644` - regardless of what `path` was actually set to,
        // and the live file adopts the STAGED file's mode on rename, not the
        // original's. Without this, a config file an operator hardened to
        // e.g. `0600` would silently widen to whatever the process umask
        // allows on the very first persist through this source, exposing
        // base URLs, model topology, `db_path` and `api_key_env` names to any
        // other local account on a shared host. Best-effort, like
        // `sync_parent_dir` below: on a filesystem with no Unix permission
        // model to speak of (CIFS/FAT-style mounts, some FUSE layers),
        // `chmod` fails not because a real permission would be widened, but
        // because there was never a permission bit to preserve in the first
        // place.
        if let Err(error) = preserve_permissions(path, &staged) {
            tracing::warn!(
                %error,
                path = %path.display(),
                "failed to preserve the config file's permissions across the apply; \
                 continuing, since a filesystem without a permission model has \
                 nothing to protect"
            );
        }

        // The backup stays a sibling of the path the operator configured
        // (the link, when there is one), where it has always been and where
        // the docs say to look for it.
        let backup = self.path.with_extension("toml.bak");
        std::fs::copy(path, &backup)
            .map_err(|e| ConfigSourceError::Io(format!("backing up config: {e}")))?;
        std::fs::rename(&staged, path)
            .map_err(|e| ConfigSourceError::Io(format!("applying config: {e}")))?;
        staging.commit();

        // Fsync the containing directory too: a data-only fsync guarantees
        // the staged bytes are durable, but says nothing about whether the
        // RENAME itself (the directory-entry update that gives `path` its
        // new contents) survived a crash. Best-effort and non-fatal on
        // purpose: directory fsync is a documented no-op or an outright error
        // on some platforms (Windows in particular), and the persist has
        // already succeeded on disk by this point.
        sync_parent_dir(path);

        Ok(config_hash(toml.as_bytes()))
    }
}

#[async_trait::async_trait]
impl ConfigSource for FileSource {
    async fn load(&self) -> Result<VersionedConfig, ConfigSourceError> {
        let this = self.clone();
        tokio::task::spawn_blocking(move || this.load_blocking())
            .await
            .map_err(|e| ConfigSourceError::Io(format!("load task failed: {e}")))?
    }

    async fn persist(&self, toml: &str, expected_hash: &str) -> Result<String, ConfigSourceError> {
        let this = self.clone();
        let toml = toml.to_owned();
        let expected_hash = expected_hash.to_owned();
        tokio::task::spawn_blocking(move || this.persist_blocking(&toml, &expected_hash))
            .await
            .map_err(|e| ConfigSourceError::Io(format!("persist task failed: {e}")))?
    }

    fn watch_path(&self) -> Option<&Path> {
        Some(&self.path)
    }
}

/// [`ConfigSource`] backed by a SQLite database table: the config document
/// is stored in `config_versions`, one immutable row per write, with the
/// newest row always bearing the live document. Unlike [`FileSource`], there
/// is no on-disk backup or external watcher: the row history IS the backup,
/// and a change can only arrive through `persist`, never through an external
/// editor or GitOps sync.
#[derive(Debug, Clone)]
pub struct DbSource {
    store: KeyStore,
}

impl DbSource {
    /// Back this source with the given SQLite store (typically the live
    /// [`KeyStore`] that serves the auth API and keys).
    #[must_use]
    pub fn new(store: KeyStore) -> Self {
        Self { store }
    }
}

#[async_trait::async_trait]
impl ConfigSource for DbSource {
    async fn load(&self) -> Result<VersionedConfig, ConfigSourceError> {
        let result = self
            .store
            .current_config()
            .await
            .map_err(|e| ConfigSourceError::Db(format!("{e}")))?;

        match result {
            Some((toml, hash)) => Ok(VersionedConfig { toml, hash }),
            None => Ok(VersionedConfig {
                toml: EMPTY_DOC.into(),
                hash: empty_doc_hash(),
            }),
        }
    }

    async fn persist(&self, toml: &str, expected_hash: &str) -> Result<String, ConfigSourceError> {
        let new_hash = config_hash(toml.as_bytes());
        let empty_hash = empty_doc_hash();
        let outcome = self
            .store
            .insert_config_version(toml, &new_hash, expected_hash, &empty_hash)
            .await
            .map_err(|e| ConfigSourceError::Db(format!("{e}")))?;

        match outcome {
            lumen_auth::store::ConfigCasOutcome::Applied => Ok(new_hash),
            lumen_auth::store::ConfigCasOutcome::Stale { current_hash } => {
                Err(ConfigSourceError::Stale { current_hash })
            }
        }
    }

    fn watch_path(&self) -> Option<&Path> {
        None
    }
}

/// Failure while turning a [`ConfigSource`] document into a validated
/// [`Config`] (`ConfigContext::load_config` / `validate_document`): either the
/// source itself could not be read, or the document it returned did not parse
/// or validate.
#[derive(Debug, thiserror::Error)]
pub enum ConfigLoadError {
    /// The [`ConfigSource`] could not be read (I/O, DB, stale CAS, not UTF-8).
    #[error(transparent)]
    Source(#[from] ConfigSourceError),
    /// The document was read but did not parse or pass validation.
    #[error(transparent)]
    Config(#[from] ConfigError),
    /// The document parsed and validated, but a routing table could not be
    /// built from it - e.g. a keyless provider missing `base_url` (issue
    /// #74). Parsing and validation alone miss this class of error, so
    /// [`ConfigContext::validate_document`] runs this check too, the same
    /// registry-build check `reload::apply_reload` runs before swapping the
    /// live routing table. [`ConfigContext::load_config`] never produces
    /// this variant: its caller (`reload::reload_once`) rebuilds the
    /// registry itself right after, merging in the DB provider-key backfill
    /// first, so a redundant throwaway build here would just be wasted work
    /// on every reload.
    #[error(transparent)]
    Registry(#[from] RegistryError),
}

impl ConfigLoadError {
    /// This error for a LOG line: a config parse failure prints its
    /// content-free summary ([`ConfigError::log_summary`]) so no document
    /// content (operator prompt text included) reaches a log; the other
    /// variants carry none and print as usual.
    #[must_use]
    pub fn log_summary(&self) -> String {
        match self {
            Self::Config(error) => error.log_summary(),
            Self::Source(_) | Self::Registry(_) => self.to_string(),
        }
    }
}

/// Where the dynamic config document lives, bundled with the boot file path
/// and the mode (ADR 012): the one thing every caller that needs "the current
/// config" or "is this candidate document valid" goes through, instead of
/// learning `ConfigSourceKind`'s two different loading recipes itself.
///
/// Not `Clone` itself (`dyn ConfigSource` is not object-safe for `Clone`);
/// meant to be shared behind its own `Arc` across the hot-reload task and the
/// admin handlers (`AppState::config`) - cheap to clone an `Arc<ConfigContext>`,
/// as every call site in this codebase does.
pub struct ConfigContext {
    /// The file this process booted from. In file mode this is the whole
    /// document (boot layer + dynamic layer); in DB mode it holds only the
    /// boot layer (`server`, `log_format`, `auth.enabled`/`auth.db_path`,
    /// `config_source`) and the dynamic layer lives in `source` instead.
    pub boot_path: PathBuf,
    /// Where the dynamic document is read from and written to.
    pub source: Arc<dyn ConfigSource>,
    /// Which mode `source` implements - cached here (rather than re-derived
    /// from `source`'s concrete type) so callers can match on it without
    /// downcasting a trait object.
    pub kind: ConfigSourceKind,
}

impl ConfigContext {
    /// File mode (ADR 012 §1, today's only mode): `path` holds the whole
    /// document, boot and dynamic layers together, and is both `boot_path`
    /// and the [`FileSource`] this context reads and writes.
    #[must_use]
    pub fn file(path: PathBuf) -> Self {
        Self {
            source: Arc::new(FileSource::new(path.clone())),
            boot_path: path,
            kind: ConfigSourceKind::File,
        }
    }

    /// DB mode: `boot_path` supplies the boot layer only, and `source` is the
    /// already-connected [`DbSource`] the dynamic document lives in.
    #[must_use]
    pub fn db(boot_path: PathBuf, source: DbSource) -> Self {
        Self {
            source: Arc::new(source),
            boot_path,
            kind: ConfigSourceKind::Db,
        }
    }

    /// Parse and fully validate the CURRENT document into a [`Config`].
    ///
    /// File mode: [`Config::load`] on `boot_path` (the whole document). DB
    /// mode: `source.load()` for the dynamic document, merged with
    /// `boot_path`'s boot layer via [`Config::load_with_dynamic`]. Either
    /// way, the actual figment parse runs on `spawn_blocking` - it is
    /// synchronous work (TOML parsing, and in file mode a file read), never
    /// safe to run on a runtime worker thread.
    ///
    /// DB mode also refuses a stored document carrying any boot-layer key
    /// ([`ensure_dynamic_only`]) before merging it. `Config::load_with_dynamic`
    /// merges the dynamic document OVER the boot file, so such a key would
    /// silently override the boot file (a different `server.port`, `auth`
    /// switched off). The admin write path already refuses these keys; this
    /// read-side check covers every other way a row can reach
    /// `config_versions` (a hand edit, a restored backup), at boot and on
    /// every reload alike.
    ///
    /// # Errors
    /// [`ConfigLoadError::Source`] if the source itself could not be read;
    /// [`ConfigLoadError::Config`] if the resulting document does not parse,
    /// fails validation, or (DB mode) carries a boot-layer key.
    pub async fn load_config(&self) -> Result<Config, ConfigLoadError> {
        match self.kind {
            ConfigSourceKind::File => {
                let boot_path = self.boot_path.clone();
                load_blocking(move || Config::load(&boot_path)).await
            }
            ConfigSourceKind::Db => {
                let doc = self.source.load().await?;
                let boot_path = self.boot_path.clone();
                load_blocking(move || {
                    ensure_dynamic_only(&doc.toml, "stored config document")?;
                    Config::load_with_dynamic(&boot_path, &doc.toml)
                })
                .await
            }
        }
    }

    /// Parse and fully validate a CANDIDATE document's text, without ever
    /// persisting it - the apply pipeline's validator, run before a
    /// `ConfigSource::persist` is ever called.
    ///
    /// File mode: `text` is the whole candidate document (boot layer +
    /// dynamic layer together, matching today's single-file semantics), so
    /// it is parsed with [`Config::load_text`] - a `Toml::string` parse of
    /// `text` itself, deliberately NOT a read of `boot_path` on disk, so this
    /// validates exactly the bytes about to replace it. DB mode: `text` is
    /// the candidate DYNAMIC document alone, merged against `boot_path`'s
    /// on-disk boot layer via [`Config::load_with_dynamic`], mirroring
    /// `load_config`.
    ///
    /// Runs the same two checks in the same order as `reload::apply_reload`
    /// (parse-and-validate, then a candidate registry build): a keyless
    /// provider missing `base_url` passes `Config::validate` and is only
    /// caught by the registry build (issue #74), so skipping it here would
    /// let this validator wave through a document `apply_reload` (via
    /// `load_config` + a real registry rebuild) would then reject at the next
    /// reload - a document that passed `PUT /admin/config` only to silently
    /// break hot reload afterward. This is the validator the mode-agnostic
    /// admin apply pipeline (ADR 012 §3) uses: `admin::apply_document` calls
    /// it directly for both `PUT /admin/config` and every granular config
    /// endpoint. An earlier, file-mode-only iteration of the admin handler
    /// ran this same pair of checks synchronously as `reload::validate_candidate`,
    /// since Task 5 kept that handler synchronous; it has since been removed
    /// as dead code now that this method is the sole validator on the apply
    /// path.
    ///
    /// `stored_keys` (the auth database and its master key) supplies the
    /// provider keys a reload and a restart would add to the document, so a
    /// provider whose kind cannot use its stored key is refused here too.
    ///
    /// # Errors
    /// [`ConfigLoadError::Config`] if `text` does not parse or fails
    /// validation; [`ConfigLoadError::Registry`] if a registry cannot be
    /// built from it. Never [`ConfigLoadError::Source`]: no [`ConfigSource`]
    /// method is called.
    pub async fn validate_document(
        &self,
        text: &str,
        stored_keys: Option<(&KeyStore, &MasterKey)>,
    ) -> Result<(), ConfigLoadError> {
        let config = match self.kind {
            ConfigSourceKind::File => {
                let text = text.to_owned();
                let label = self.boot_path.display().to_string();
                load_blocking(move || Config::load_text(&text, &label)).await?
            }
            ConfigSourceKind::Db => {
                let text = text.to_owned();
                let boot_path = self.boot_path.clone();
                load_blocking(move || {
                    let config = Config::load_with_dynamic(&boot_path, &text)?;
                    ensure_db_mode_signing_env(&config, &boot_path)?;
                    Ok(config)
                })
                .await?
            }
        };
        // A throwaway client: this runs on an admin route, never the hot
        // path. Off the runtime worker is not required here (no file/DB
        // I/O, just in-memory routing-table construction).
        let mut specs = config.provider_specs();
        if let Some((store, master)) = stored_keys {
            for spec in specs.iter_mut().filter(|spec| spec.api_key.is_none()) {
                match store.load_provider_key(&spec.name, master).await {
                    Ok(key) => spec.api_key = key,
                    // Not this document's fault, and refusing it could block
                    // the very write that repairs the gateway.
                    Err(error) => tracing::warn!(
                        provider = %spec.name,
                        %error,
                        "stored provider key unreadable; validating the document without it"
                    ),
                }
            }
        }
        lumen_providers::Registry::build(
            specs,
            lumen_providers::http::build_client(),
            std::time::Duration::from_secs(300),
        )?;
        Ok(())
    }
}

/// Refuse a `config_source = "db"` candidate whose `[webhooks]` block names a
/// `LUMEN_`-prefixed `signing_key_env`.
///
/// `LUMEN_`-prefixed variables live in the config loader's overlay namespace
/// and are only kept out of it by being named in the document the loader is
/// reading. At boot (and in `--check-config`) the boot file is parsed alone,
/// before the database is open, so a name stored in the dynamic document is
/// unknown to that load: once the variable is exported it is read as an
/// unknown config key and the process exits before it ever reaches the
/// database. `lumen_auth::events` refuses the prefix on the stored
/// `/admin/webhooks` row for the same reason.
///
/// Write path only: a document stored before this check existed still loads
/// (it boots whenever the variable is unset and a sealed secret signs), and
/// refusing it on the read path would turn that working boot into a failure.
fn ensure_db_mode_signing_env(config: &Config, boot_path: &Path) -> Result<(), ConfigError> {
    let Some(var) = config
        .webhooks
        .as_ref()
        .and_then(|w| w.signing_key_env.as_deref())
    else {
        return Ok(());
    };
    if !var.starts_with("LUMEN_") {
        return Ok(());
    }
    Err(ConfigError::Validation {
        path: boot_path.display().to_string(),
        message: format!(
            "webhooks.signing_key_env '{var}' must not start with 'LUMEN_' in config_source = \
             \"db\" mode: that prefix is the config loader's namespace and the boot file is \
             parsed before the database is read, so the variable cannot be excluded from it. \
             Name the variable without the prefix, or store the secret with PUT \
             /admin/webhooks/signing-key"
        ),
    })
}

/// Run a synchronous `Config`-parsing closure on the blocking pool and fold
/// both failure modes (the join itself, and the parse/validate result) into
/// one [`ConfigLoadError`]. Shared by every branch of
/// [`ConfigContext::load_config`] and [`ConfigContext::validate_document`].
async fn load_blocking<F>(f: F) -> Result<Config, ConfigLoadError>
where
    F: FnOnce() -> Result<Config, ConfigError> + Send + 'static,
{
    let joined = tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| ConfigSourceError::Io(format!("config load task failed: {e}")))?;
    Ok(joined?)
}

/// A process id + monotonic counter suffix, unique within this process's
/// lifetime. Not a security token - only meant to keep a crash-orphaned
/// staging file from colliding with a live one; the ordinary case is
/// serialised by the caller (`AppState::config_apply_lock` for the admin
/// route).
pub(crate) fn unique_suffix() -> String {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{}-{n}", std::process::id())
}

/// Removes a staged file on drop, unless [`commit`](Self::commit) was called
/// first. Exists so every failure path out of a staged write - or, in
/// `admin::apply_config_document`, a rejected validation - cleans up its
/// staging file without each call site having to remember to.
pub(crate) struct StagingGuard<'a> {
    path: &'a Path,
    committed: bool,
}

impl<'a> StagingGuard<'a> {
    /// Guard `path`, the staged file, which need NOT exist yet: the guard is
    /// armed before creation so a failed write or fsync cannot leak a
    /// partially written file, and `Drop` ignores a path that is not there.
    pub(crate) fn new(path: &'a Path) -> Self {
        Self {
            path,
            committed: false,
        }
    }

    /// Declare the staged file consumed (renamed into place): `Drop` must
    /// not attempt to remove a path that no longer names the staging file.
    pub(crate) fn commit(mut self) {
        self.committed = true;
    }
}

impl Drop for StagingGuard<'_> {
    fn drop(&mut self) {
        if !self.committed {
            // Best-effort: the file may already be gone (e.g. a concurrent
            // cleanup), and there is no client left to report a failure to.
            let _ = std::fs::remove_file(self.path);
        }
    }
}

/// Preserve `source`'s Unix file mode on `target`, best-effort.
///
/// `std::fs::File::create` always creates a new file with mode
/// `0o666 & !umask`, never the mode of any existing file at a neighbouring
/// path, so staging a config document in a fresh file and renaming it into
/// place would otherwise silently change the live file's permissions on
/// every persist. A no-op on non-Unix targets: there is no equivalent
/// permission-bit model to copy there.
///
/// The caller treats a returned error as best-effort too (log and continue):
/// on a filesystem that implements no Unix permission model at all
/// (CIFS/FAT-style mounts, some FUSE layers), `chmod` fails, but there was
/// never a permission to widen, so there is nothing to protect by refusing
/// the persist.
#[cfg(unix)]
fn preserve_permissions(source: &Path, target: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(source)?.permissions().mode();
    std::fs::set_permissions(target, std::fs::Permissions::from_mode(mode))
}

/// Non-Unix targets have no permission bits to copy.
#[cfg(not(unix))]
fn preserve_permissions(_source: &Path, _target: &Path) -> std::io::Result<()> {
    Ok(())
}

/// Best-effort fsync of `path`'s containing directory, so a rename into
/// `path` is durable across a crash, not just present in the page cache.
/// Never returns an error: see the call site in [`FileSource::persist_blocking`]
/// for why a failure here must not fail a persist that already landed.
fn sync_parent_dir(path: &Path) {
    let parent = match path.parent() {
        // A bare filename (e.g. "lumen.toml", no directory component) has
        // an empty parent; its containing directory is the CWD.
        Some(p) if p.as_os_str().is_empty() => Path::new("."),
        Some(p) => p,
        None => return,
    };
    if let Err(error) = std::fs::File::open(parent).and_then(|dir| dir.sync_all()) {
        tracing::warn!(
            %error,
            path = %parent.display(),
            "failed to fsync the config directory after persisting a new config; \
             the rename may not survive a crash even though the persist itself succeeded"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lumen_auth::store::KeyStore;

    #[tokio::test]
    async fn file_source_load_returns_bytes_and_hash() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "# hello\n[server]\nport = 8080\n").unwrap();
        let src = FileSource::new(path);
        let doc = src.load().await.unwrap();
        assert_eq!(doc.toml, "# hello\n[server]\nport = 8080\n");
        assert_eq!(doc.hash, config_hash(doc.toml.as_bytes()));
    }

    #[tokio::test]
    async fn file_source_persist_is_a_cas() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "a = 1\n").unwrap();
        let src = FileSource::new(path.clone());
        let doc = src.load().await.unwrap();
        // Simulate a human edit landing between load and persist.
        std::fs::write(&path, "a = 2\n").unwrap();
        let err = src.persist("a = 3\n", &doc.hash).await.unwrap_err();
        assert!(matches!(err, ConfigSourceError::Stale { .. }));
        // With the fresh hash it applies, and a .bak of the previous doc exists.
        let doc = src.load().await.unwrap();
        let new_hash = src.persist("a = 3\n", &doc.hash).await.unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "a = 3\n");
        assert_eq!(new_hash, config_hash(b"a = 3\n"));
        assert_eq!(
            std::fs::read_to_string(path.with_extension("toml.bak")).unwrap(),
            "a = 2\n"
        );
    }

    /// A config path that is a symlink (a common `/etc/lumen/config.toml`
    /// layout) must stay one: the write goes to the file it points at, not
    /// over the link itself.
    #[cfg(unix)]
    #[tokio::test]
    async fn file_source_persist_writes_through_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let real_dir = dir.path().join("real");
        std::fs::create_dir(&real_dir).unwrap();
        let target = real_dir.join("lumen.toml");
        std::fs::write(&target, "a = 1\n").unwrap();
        let link_dir = dir.path().join("etc");
        std::fs::create_dir(&link_dir).unwrap();
        let link = link_dir.join("config.toml");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let src = FileSource::new(link.clone());
        let doc = src.load().await.unwrap();
        src.persist("a = 2\n", &doc.hash).await.unwrap();

        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the config path must still be a symlink after a persist"
        );
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "a = 2\n");
        assert_eq!(std::fs::read_to_string(&link).unwrap(), "a = 2\n");
        // The backup stays next to the path the operator configured, and no
        // staging file is left in either directory.
        assert_eq!(
            std::fs::read_to_string(link.with_extension("toml.bak")).unwrap(),
            "a = 1\n"
        );
        let names = |dir: &Path| {
            let mut names: Vec<String> = std::fs::read_dir(dir)
                .unwrap()
                .filter_map(Result::ok)
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        };
        assert_eq!(names(&real_dir), ["lumen.toml"]);
        assert_eq!(names(&link_dir), ["config.toml", "config.toml.bak"]);
        // A second persist still works through the link.
        let doc = src.load().await.unwrap();
        src.persist("a = 3\n", &doc.hash).await.unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "a = 3\n");
    }

    #[tokio::test]
    async fn empty_doc_hash_matches_config_hash_of_empty_bytes() {
        assert_eq!(empty_doc_hash(), config_hash(EMPTY_DOC.as_bytes()));
    }

    #[tokio::test]
    async fn file_source_watch_path_is_its_own_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let src = FileSource::new(path.clone());
        assert_eq!(src.watch_path(), Some(path.as_path()));
    }

    #[tokio::test]
    async fn db_source_empty_first_load_and_cas() {
        let store = KeyStore::in_memory().await.unwrap();
        let src = DbSource::new(store);
        let doc = src.load().await.unwrap();
        assert_eq!(doc.toml, "");
        assert_eq!(doc.hash, empty_doc_hash());
        let h1 = src
            .persist("[tokenizer]\nmode = \"accurate\"\n", &doc.hash)
            .await
            .unwrap();
        let doc = src.load().await.unwrap();
        assert_eq!(doc.hash, h1);
        let err = src.persist("x = 1", &empty_doc_hash()).await.unwrap_err();
        assert!(matches!(err, ConfigSourceError::Stale { .. }));
    }

    /// A provider whose `kind` has no built-in default `base_url`: passes
    /// `Config::validate` (issue #74's whole point - the keylessness/missing
    /// URL is only a REGISTRY-construction failure, not a config-shape one),
    /// so a validator that skips the registry build would wave it through.
    const CANDIDATE_MISSING_BASE_URL: &str = r#"
        [[providers]]
        name = "nowhere"
        kind = "vllm"
        [[providers.models]]
        id = "nowhere/m"
        capabilities = ["chat"]
    "#;

    #[tokio::test]
    async fn validate_document_file_mode_runs_the_registry_check_too() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        // The boot file's own content is irrelevant to `validate_document`:
        // file mode parses the CANDIDATE text, never a read of `boot_path`.
        std::fs::write(&path, "").unwrap();
        let ctx = ConfigContext::file(path);

        ctx.validate_document(
            r#"
            [[providers]]
            name = "openai"
            kind = "openai"
            [[providers.models]]
            id = "openai/gpt"
            capabilities = ["chat"]
            "#,
            None,
        )
        .await
        .expect("a config that both parses and builds a registry is accepted");

        let err = ctx
            .validate_document(CANDIDATE_MISSING_BASE_URL, None)
            .await
            .expect_err("a config that parses but cannot build a registry must be rejected");
        assert!(
            matches!(err, ConfigLoadError::Registry(_)),
            "expected a Registry error, got {err:?}"
        );
    }

    #[tokio::test]
    async fn validate_document_db_mode_runs_the_registry_check_too() {
        let dir = tempfile::tempdir().unwrap();
        let boot_path = dir.path().join("boot.toml");
        std::fs::write(&boot_path, "[server]\nport = 8080\n").unwrap();
        let store = KeyStore::in_memory().await.unwrap();
        let ctx = ConfigContext::db(boot_path, DbSource::new(store));

        ctx.validate_document(
            r#"
            [[providers]]
            name = "openai"
            kind = "openai"
            [[providers.models]]
            id = "openai/gpt"
            capabilities = ["chat"]
            "#,
            None,
        )
        .await
        .expect("a candidate dynamic document that builds a registry is accepted");

        let err = ctx
            .validate_document(CANDIDATE_MISSING_BASE_URL, None)
            .await
            .expect_err("a candidate dynamic document the registry rejects must be rejected too");
        assert!(
            matches!(err, ConfigLoadError::Registry(_)),
            "expected a Registry error, got {err:?}"
        );
    }

    #[tokio::test]
    async fn load_config_db_mode_refuses_a_stored_boot_layer_key() {
        let dir = tempfile::tempdir().unwrap();
        let boot_path = dir.path().join("boot.toml");
        std::fs::write(&boot_path, "[server]\nport = 8080\n").unwrap();
        let store = KeyStore::in_memory().await.unwrap();
        let source = DbSource::new(store);
        // Written straight through the source, bypassing the admin guard, as
        // a hand edit or a restored backup would.
        source
            .persist("[server]\nport = 9\n", &empty_doc_hash())
            .await
            .unwrap();
        let ctx = ConfigContext::db(boot_path, source);

        let err = ctx
            .load_config()
            .await
            .expect_err("a stored document with a boot-layer key must not load");
        assert!(
            matches!(
                err,
                ConfigLoadError::Config(ConfigError::BootKeyInDynamicConfig { ref key, .. })
                    if key == "server"
            ),
            "expected BootKeyInDynamicConfig for 'server', got {err:?}"
        );
    }
}
