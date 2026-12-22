# ADR 003 - Token accounting for every request, every capability

- Status: accepted (core promise)
- Date: 2026-07-12

## Context

Token counting is a headline reason to run LUMEN: an operator fronting many
providers wants one trustworthy answer to "how many tokens did this cost,
per model / key / team / capability?" - without trusting each upstream to
report it and without leaking prompts to a third party to find out.

The problem is that upstream usage reporting is **inconsistent**:

- OpenAI/Cohere/Voyage embeddings report input tokens; **TEI reports none**
  (its `/embed` is a bare vector array) - so a naive gateway shows `0` tokens
  for TEI embeddings.
- Streaming chat only carries usage if the client sends
  `stream_options.include_usage` (and some providers still omit it).
- Rerank is billed in **search units** by Cohere but in **tokens** by
  Jina/Voyage, and TEI reports neither.

So "count the tokens for all the APIs" cannot mean "pass through whatever the
upstream says." It means the gateway **guarantees a count for every call**, and
is honest about whether that count is measured or estimated.

The hard constraint is pillar 1: **< 1 ms added p99, no blocking the runtime.**
Real tokenizers (BPE) cost real CPU; running one inline on the request path
would blow the latency budget.

## Decision

Token accounting is a first-class, always-on output of every chat, embeddings
and rerank call, produced by a two-tier strategy and surfaced in three places.

### Source, in priority order
1. **Upstream-reported usage** - authoritative and free (already in the response
   body / final SSE chunk). Always preferred. `estimated = false`.
2. **Local estimation fallback** - when the upstream omits usage. `estimated =
   true`. Two levels:
   - default: a cheap, allocation-light **heuristic** (byte/char-based) that is
     safe to compute anywhere;
   - opt-in: an **accurate tokenizer** (`tokenizers`/tiktoken-style) selected
     per model in config, run via `spawn_blocking` so it never occupies a tokio
     worker.

### Hot-path rule
The request path never runs a heavy tokenizer. Upstream usage is passed through
as-is; when it is missing, accurate estimation happens **off the hot path** in
the async usage-writer task. The response `usage` field carries the
upstream value when present, else the cheap heuristic (flagged `estimated`),
never a blocking BPE pass. Counting must **never fail or slow a request**.

### What is counted, per capability
- **Chat:** `input_tokens` (prompt) and `output_tokens` (completion).
- **Embeddings:** `input_tokens`.
- **Rerank:** `search_units` when the provider reports them, plus a token count
  of `query + documents` for uniform observability (`estimated` when derived).

### Three surfaces
1. **Response body** - OpenAI-compatible `usage` (chat/embeddings) unchanged.
2. **Prometheus** - cumulative counters, low fixed cardinality:
   `lumen_tokens_total{capability, model, provider, direction, estimated}`
   and `lumen_rerank_search_units_total{model, provider}`. Optional
   metadata-allowlist labels come from ADR 002 (never client-unbounded).
3. **`usage_log`** - per-request `tokens_in`, `tokens_out`,
   `search_units`, `estimated`, alongside cost and metadata for later slicing.

## Consequences

- Every call gets a token count regardless of provider - the TEI-reports-nothing
  gap is closed by estimation, and the count is labelled honestly.
- The latency pillar holds: passthrough is free; BPE estimation is off-hot-path
  and on the blocking pool.
- The embeddings and rerank paths already surface upstream-reported `usage`;
  this ADR adds the estimation fallback and the Prometheus/usage_log counters
  plus streaming extraction. Cost counting (§5.4) becomes a consumer of these
  token counts rather than the thing that defines them.
- New error/counter surface: a `tokens_estimated_total` counter lets operators
  see how much of their accounting is measured vs estimated.

## Addendum (M8 - vision / image input)

Image content parts (`{"type":"image_url",...}`) do not change the priority
order above; they sharpen what "estimation" means when tier 2 fires.

- **Upstream usage stays authoritative and untouched.** OpenAI, Anthropic and
  Gemini all fold image tokens into their reported `prompt_tokens`, so a vision
  request with upstream-reported usage is exactly as accurate as a text-only
  one - no special-casing needed.
- **The local estimation fallback counts text plus a flat per-image estimate.**
  When the upstream omits usage, the heuristic estimator (`estimate_chat_prompt`,
  `crates/core/src/tokens.rs`) counts tool definitions and earlier tool calls
  ([ADR 030](030-settling-unfinished-calls.md)), and sums
  `MessageContent::text()` per message (the
  concatenation of `text` parts) plus, for every `image_url` part, a flat
  per-image token constant chosen from the part's `detail` hint:
  `"low"` -> `85` tokens (OpenAI's exact, resolution-independent low-detail
  cost - no dimensions needed to reproduce it); `"high"`/`"auto"`/unset ->
  `765` tokens, an approximation of OpenAI's `85 + 170 * tiles` tile formula
  for a typical ~1024x1024 image. The response is still flagged
  `"estimated": true`, so the client is never told a number is measured when
  it is not.
- **A true per-dimension tile count is still deferred** - see
  `docs/backlog.md`. OpenAI's real high-detail formula depends on decoded
  pixel dimensions, which a `data:` URI does not carry and this gateway does
  not extract (the hot-path rule above - never decode/inspect image bytes on
  the request path - still holds). The flat `765`-token constant is a
  documented approximation, not an attempt at per-image precision; it trades
  some accuracy for closing the "silently counts as 0" gap entirely.

## Addendum (issue #10 - rerank token usage shape)

`RerankUsage` (§ "What is counted, per capability") carries `search_units`
and `total_tokens` as two independent counts, each with its own
`*_estimated` flag (`estimated` for `search_units`, `tokens_estimated` for
`total_tokens`) rather than one shared flag - a response can have a real
`search_units` (Cohere) alongside a derived `total_tokens`, or the reverse
(Jina/Voyage). The priority order from the "Source" section above applies
per count: Jina and Voyage report `usage.total_tokens` in their rerank
response, which the gateway passes through unflagged; when a provider omits
it (Cohere, TEI, or Jina/Voyage without `usage`), the gateway derives
`total_tokens` from `query + documents` via the existing byte-heuristic
estimator, flagged `"tokens_estimated": true`.

## Addendum (M9 - multimodal embeddings)

The same priority order applies to image content parts in `/v1/embeddings`:
upstream `usage` is trusted when reported (Cohere, Voyage and Jina all fold
image cost into their reported token/usage counts). When the upstream reports
nothing, the local fallback estimates text parts only (image parts contribute
0 tokens) and the response is still flagged `estimated: true`. This undercounts
image-heavy requests on a no-usage upstream; a per-image token heuristic is a
backlog item (see the ROADMAP M9 note). Media volume itself is accounted
separately (count + decoded bytes) via `lumen_media_total` /
`lumen_media_bytes_total` and the `usage_log` `media_count`/`media_bytes`
columns, not through the token counters.

## Addendum (opt-in accurate tokenizer)

The "opt-in accurate tokenizer" tier promised above is now implemented, behind
a config knob, without disturbing the default heuristic path.

- **Config.** A new `[tokenizer] mode = "heuristic" | "accurate"` selects the
  local estimation strategy (default `heuristic`). The knob is global, not
  per-model: accurate mode already keys off the model id internally (below), so
  a single switch covers a mixed fleet without per-model config.
- **Encoder.** Accurate mode uses `tiktoken-rs` (pure Rust, MIT, no OpenSSL)
  and picks the vocabulary by model prefix: `cl100k_base` for `gpt-4` /
  `gpt-3.5` / `text-embedding-3`, `o200k_base` for `gpt-4o` / `o1` / `o3` /
  `gpt-4.1` / `gpt-5`. A model that matches no OpenAI-family prefix (Claude,
  Mistral, Llama, TEI models, ...) keeps the byte heuristic - tiktoken does not
  describe those vocabularies, so a BPE count would be a false precision.
- **Hot-path rule, upheld.** The heuristic is unchanged: free, inline, used
  for the pre-call budget admission estimate on every request AND for the
  response envelope. The response `usage` field always carries the cheap
  heuristic (flagged `estimated`) - never a BPE pass, never a wait - exactly as
  this ADR's hot-path rule states. The accurate BPE count is computed *only
  when tier 2 fires* (an upstream reported no usage) and *after the response is
  handed off*: the handler settles the envelope with the heuristic, then
  defers the accounting close to a spawned background task that recounts with
  exact BPE *on the blocking pool* via `spawn_blocking` (never on a tokio
  worker, repo rule 2) and finishes the record. The accurate number therefore
  surfaces in **Prometheus and `usage_log`** (the operator-facing accounting
  surfaces), not in the response envelope, and the client response is never
  delayed by refinement. The end-to-end latency histogram and
  `usage_log.latency_ms` are frozen at response time before the deferral, so
  they measure the request, not the refinement. Encoders are built once at
  config load, never lazily on a request.
- **Scope.** Applied to the paths with a post-response settlement: chat
  (non-streaming), embeddings, and rerank. Rerank tokens remain always
  gateway-estimated (uniform observability, above) whether or not the upstream
  billed search units; its refinement follows the same deferred path and is
  usually a no-op, since real rerank model ids rarely carry an OpenAI tiktoken
  family prefix. Streaming input counts stay on the heuristic - the stream is
  forwarded, never buffered (ADR 004), so there is no assembled
  prompt/response to BPE without violating the passthrough rule.
- **Honesty preserved.** Accurate local counts are still flagged
  `estimated = true`. A local count, however exact the tokenizer, is an estimate
  of what the upstream would bill; upstream-reported usage always wins
  (`estimated = false`). On any tokenizer failure the deferred close settles
  with the heuristic numbers, so counting can never fail or reject a request.
  Consequence to be aware of: when refinement fires, the response envelope
  (heuristic) and the accounting surfaces (accurate) intentionally differ -
  the envelope is the hot-path-safe estimate, the accounting surfaces are the
  billing-grade one.

## Addendum (2026-11-12 - cached-input pricing)

Cost is a consumer of the token counts (above), and until now it had one
input rate per model: `tokens_in x cost_per_1m_input`. That stopped being
right once the counts became honest about prompt caching:

- OpenAI-compatible upstreams report `prompt_tokens_details.cached_tokens`
  as a subset of `prompt_tokens`, billed by the provider at a discount.
- Anthropic's `prompt_tokens` now includes `cache_read_input_tokens` and
  `cache_creation_input_tokens` (the provider layer folds them in so the
  OpenAI invariant "cached is a subset of prompt" holds). Anthropic bills a
  cache read well below the input price and a cache write above it.

So a cache-heavy workload was charged to its key and budgets at the full
input rate for tokens the provider sold at a fraction of it.

**Decision.**

- Two optional per-model prices: `cost_per_1m_cached_input` (cache read)
  and `cost_per_1m_cache_write` (cache creation). **Each defaults to
  `cost_per_1m_input` when unset**, so an existing config prices exactly as
  before; nothing is discounted or surcharged that the operator did not ask
  for.
- `CostTable::token_cost_with_cache(model, tokens_in, tokens_out, cached,
  cache_write)` splits `tokens_in` into three parts that always sum to it:
  cached at the cached rate, cache-write at the write rate, the rest at the
  input rate. A breakdown larger than `tokens_in` is clamped (cached first,
  then cache-write), so a malformed upstream count cannot produce a negative
  or inflated input. `token_cost` is the same call with no breakdown.
- The breakdown is the one the accounting already carries for Prometheus and
  `usage_log` (`TokenBreakdown`, issue #99), so nothing new is parsed. It is
  passed at the two chat settlement points: the non-streaming settlement and
  the streaming one (`StreamAccounting::finalize_with_status`, including a
  stream cut short, which settles what the last usage chunk reported).
- **Only the cost moves.** `tokens_in`, `cached_tokens`,
  `cache_write_tokens`, the response `usage`, the Prometheus counters and
  the TPM settlement are unchanged.

**Not covered, on purpose.**

- The pre-call reservation keeps the full input rate: the cache outcome is
  unknown before the call, and over-reserving is the safe side (it is
  released at settlement).
- A locally estimated count has no breakdown (a breakdown is an upstream
  fact, never derived) and is priced at the input rate.
- One cache-write rate per model. Anthropic prices a 1-hour cache write
  above a 5-minute one and reports the split, but the gateway's usage has a
  single `cache_creation_tokens`; the operator sets the rate of the TTL in
  use. Splitting it is a backlog item if a deployment mixes both.
- `/v1/decisions` does not record a cache breakdown today (its settlement
  passes an empty one), so cached input there stays at the input rate.
- There is no built-in price table to seed these from: prices are operator
  config only, and `scripts/model-watch` tracks model ids, not prices.
