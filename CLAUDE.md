# LUMEN - Universal LLM Gateway in Rust

## Mission
A self-hostable, lightweight and fast gateway for **all types of models**: chat/LLM, embeddings, reranking. An alternative to LiteLLM (too heavy, Python, 1.7-4x overhead) and OpenRouter (SaaS, not self-hostable, telemetry).

## Non-negotiable pillars (in order)
1. **Performance**: < 1 ms added latency p99, zero-copy streaming, ~15 MB RAM idle.
2. **Sovereignty**: zero telemetry, prompts NEVER logged by default, single self-host binary.
3. **Robustness**: propagated cancellation, backpressure, DB off the request path.
4. **Multi-capability**: chat + embeddings + rerank are first-class citizens.
5. **Token observability**: EVERY request of EVERY capability produces a token count (never zero by default) - upstream usage if available, otherwise a local estimate marked `estimated`. Exposed in the response, in Prometheus, and in `usage_log`. A central reason for being. See ADR 003.

## Architecture (Cargo workspace)
```
crates/
├── core        # shared types, Provider traits, errors (thiserror)
├── providers   # 1 module per provider (openai, anthropic, cohere, ollama, tei...)
├── router      # model→provider resolution, fallback, load balancing
├── auth        # virtual keys, quotas, hard budgets
├── telemetry   # Prometheus metrics, structured logs (tracing), TOKEN counting (ADR 003) + costs
└── server      # axum binary, SSE, config, hot reload
```

### Capability traits (crates/core)
```rust
#[async_trait]
pub trait ChatProvider: Send + Sync {
    async fn chat(&self, req: ChatRequest, cancel: CancellationToken)
        -> Result<ChatResponse, ProviderError>;
    async fn chat_stream(&self, req: ChatRequest, cancel: CancellationToken)
        -> Result<BoxStream<'static, Result<ChatChunk, ProviderError>>, ProviderError>;
}

#[async_trait]
pub trait EmbeddingProvider: Send + Sync {
    async fn embed(&self, req: EmbedRequest, cancel: CancellationToken)
        -> Result<EmbedResponse, ProviderError>;
    fn max_batch_size(&self) -> usize;
}

#[async_trait]
pub trait RerankProvider: Send + Sync {
    async fn rerank(&self, req: RerankRequest, cancel: CancellationToken)
        -> Result<RerankResponse, ProviderError>;
}
```
A provider implements 1 to N traits. The router routes by (capability, model).

### Public API
- `POST /v1/chat/completions` - OpenAI format, SSE streaming
- `POST /v1/embeddings` - OpenAI format
- `POST /v1/rerank` - Cohere format (`query`, `documents`, `top_n`)
- `POST /v1/images/generations` - OpenAI Images format, images inline as `b64_json` (ADR 024)
- `POST /v1/images/edits` - image in, image out, OpenAI edit format (JSON or multipart), same response (ADR 025)
- `POST /v1/audio/transcriptions` - speech to text, OpenAI multipart format, JSON response (ADR 026)
- `POST /v1/ocr` - a document or an image to Markdown per page, Mistral OCR format (ADR 027)
- `GET /v1/models` - exposes `"capabilities": ["chat"|"embed"|"rerank"|"decisions"|"image_generation"|"speech_to_text"|"ocr"]` per model
- `GET /health` - isolated path, touches NEITHER the DB NOR the providers
- `GET /metrics` - Prometheus

## Mandated stack
- **Runtime**: tokio (multi-thread), axum, tower, hyper
- **HTTP client**: reqwest (rustls, NOT openssl)
- **Serialization**: serde + serde_json
- **DB**: sqlx + SQLite (Postgres support is a v2 backlog item, see `docs/backlog.md`)
- **Errors**: thiserror in libs, anyhow ONLY in main.rs
- **Logs**: tracing + tracing-subscriber (JSON in prod)
- **Config**: figment (TOML + env vars), hot reload via notify
- **Tests**: wiremock to mock providers, tokio::test

## STRICT code rules
1. **FORBIDDEN**: `unwrap()`, `expect()`, `panic!()` outside tests and main.rs (justify with a comment if an exception).
2. **FORBIDDEN**: blocking the tokio runtime (no `std::thread::sleep`, no sync I/O).
3. **MANDATORY**: every provider call takes a `CancellationToken`; dropping the HTTP client = abort of the upstream request (lesson from LiteLLM issue #22805).
4. **MANDATORY**: request logging goes through a bounded mpsc channel → async batched writer. NEVER a synchronous DB write in the request path (lesson from LiteLLM issue #12067).
5. **MANDATORY**: provider secrets are NEVER logged, never in errors returned to the client, never in Debug (custom `#[derive]` or the `secrecy` crate).
6. Clippy pedantic enabled: `cargo clippy --workspace --all-targets -- -D warnings` must pass.
7. Every public module has a doc comment. Every error has a stable code (`LM-1001` etc.) documented in `docs/errors.md`.
8. Errors ALWAYS distinguish: client error (4xx) / upstream provider error (502/503 + provider name) / internal gateway error (500). Never a misleading 401 during an internal outage (lesson from OpenRouter).
9. **FORBIDDEN**: em-dashes (the U+2014 character) anywhere in the repo, in source, docs, config or commit messages. Use hyphens, commas, colons, parentheses, or restructure the sentence. CI rejects em-dashes (`no-em-dashes` job).

## Work loop (to follow every session)
0. **Dependency freshness (ALWAYS, at the start of a session)**: `rustup update`
   for the latest stable, then `cargo outdated --workspace --root-deps-only`.
   Bump the versions in `Cargo.toml` when it is safe, then re-run the
   validation (step 4) - clippy pedantic may introduce new lints with
   each Rust version. Note any notable bump in `CHANGELOG.md`.
1. Identify the work: an open GitHub issue, a bug report, or a feature request.
   (The initial M1-M7 build-out is complete; the project is now in
   maintenance/enhancement mode. Consult `docs/backlog.md` and `docs/adr/` for
   context and prior decisions.)
2. Scope the task: read the relevant crate(s) and any related ADR in `docs/adr/`.
3. For each task: write the tests FIRST, then the implementation.
4. Validate: `cargo test --workspace && cargo clippy --workspace --all-targets -- -D warnings && cargo fmt --check`.
5. Add an entry in `CHANGELOG.md`.
6. Atomic commit per task: `feat(router): fallback chain with circuit breaker`.
7. If an architecture choice is not already covered by an ADR: write a short ADR in `docs/adr/NNN-titre.md` BEFORE implementing.

## Definition of Done (per task)
- [ ] Unit tests + at least 1 integration test (wiremock)
- [ ] No clippy warning
- [ ] Cancellation tested if the task touches the request path
- [ ] No secret in the logs (verify with a test)
- [ ] Doc comments on the public API

## Commands
```bash
cargo test --workspace                # tests
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --check
cargo run -p server -- --config config.example.toml
cargo bench                           # benchmarks (criterion)
```

## Versioning, releases and deployment
One version, in four places that must agree: `[workspace.package] version`
in `Cargo.toml`, the workspace crates in `Cargo.lock`, `info.version` in
`docs/openapi.yaml` (the Gateway contract the Lab vendors), and the newest
`CHANGELOG.md` section. CI's `version sync` job (`scripts/prepare-release.sh --check`) enforces it.

- **Every PR**: add its entries under `## [Unreleased]` in `CHANGELOG.md`, in
  the same PR as the change. Leave every version alone: only
  `scripts/prepare-release.sh` writes them.
- **Release**: run the "Prepare release" workflow (bump `auto`, or
  `patch`/`minor`/`major`/`X.Y.Z`), then merge the `chore(release): vX.Y.Z`
  PR it opens. The merge tags `vX.Y.Z`, runs `release.yml` (test gate,
  binaries, `ghcr.io/qdequele/lumen:vX.Y.Z`) and sends `lumen-released` to
  the Lab. Tags come only from that merge: never push or move one by hand.
  Details: CONTRIBUTING.md, "Cutting a release".
  With `ship` ticked the run also waits for the PR's CI, merges it and
  releases, with no human step: the Lab's Admin > Deploys **Release** button
  starts it that way.
- **Contract change** (`docs/openapi.yaml`): merge it here, release, then the
  Lab's Contracts sync PR re-vendors it (or re-vendor in the Lab in the same
  cross-repo task, same branch name, linked PRs). The Lab ships code that
  uses the new contract only after the release is out.
- **Deploy**: production (`lumen.meilisearch.com`, the Lab's hosted
  Gateway) follows the newest *published* `vX.Y.Z` release, not `main`:
  qdq-server's `qdq-autodeploy` backs up `lumen.db` and the binary, builds
  the tag, runs `lumen --check-config` on `/etc/lumen/config.toml` before
  any restart, and rolls back if `verify.sh` fails. SQLite migrations run at
  boot and are forward-only (`docs/operations/upgrades.md`).
- **Release that needs an operator step** (a config rewrite such as
  `lumen config migrate`, a new required config key or env var): the
  autodeploy refuses or rolls it back. Say so in the CHANGELOG entry
  (upgrade note) and in the PR description, and land the matching qdq-server
  change (`lumen/5x-upgrade-*.sh`, `/etc/lumen/lumen.env`) with
  `lumen` paused (`touch /etc/qdq/autodeploy-lumen.paused`) before the
  release publishes.
- **PR description**: a "Deploy notes" section listing config or env
  changes, migrations and the rollout order, or "none".

## Available subagents (.claude/agents/)
- `provider-integrator`: adds a new provider (repeatable pattern)
- `test-writer`: writes the tests before the implementation
- `code-reviewer`: read-only review after each task, before committing
- `perf-auditor`: tracks allocations, copies, runtime blocking
- `docs-writer`: user docs, README, config examples

## Issue labels (when triaging or filing GitHub issues)
Classify along four independent axes. Apply one label from each relevant axis;
`scope:` may be multiple or omitted. Full reference in `CONTRIBUTING.md`.
- **Type**: `bug`, `enhancement`, `documentation`, `question` (+ `good first issue`, `help wanted`, `duplicate`/`invalid`/`wontfix`).
- **`priority:`**: `high` (correctness/spec gap or high-demand) / `medium` / `low`.
- **`area:`** (subsystem): `providers`, `streaming`, `tokenizer`, `observability`, `config`, `resilience`, `testing`, `vision`.
- **`scope:`** (capability): `chat`, `embedding`, `reranking`. Apply one or more; omit for cross-cutting infra (config, resilience, tokenizer, testing, observability) not tied to a single capability.

## What we do NOT do (v1)
Web UI, billing, semantic cache, guardrails/moderation, text to speech and audio streaming, image streaming, plugin system. Note the ideas in `docs/backlog.md` and move on.
