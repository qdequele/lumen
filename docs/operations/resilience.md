# Resilience tuning

LUMEN survives flaky upstreams without becoming flaky itself. A request goes
through, in order: **retries**, then **fallback** to the next target of a
[virtual model](../virtual-models.md), then the **circuit breaker** deciding
whether to even try a given provider. None of this touches the database on the
request path. Retries and the circuit breaker are always active with sane
defaults; fallback exists only where you declare a virtual model, and
background health checks are opt-in. All of it lives under
`[resilience]` - see [ADR 005](../adr/005-resilience-execution.md) for the
design.

## Retries

Applied **only** to retryable upstream failures: 5xx, failed connections, connect
timeouts, and 429. A client 4xx is **never** retried - a fallback provider would reject
it too. A call, streaming or not, that ran into the first-token or read timeout
is not sent again to the same target, since the provider may still be working
on (and billing) it; the next target of the virtual model is still tried. A
connection that failed or timed out is retried. Backoff is exponential with
**equal jitter**, and honors an upstream
wait hint as a floor: a 429 or 503 `Retry-After` header (a `Retry-After: 3`
guarantees at least a 3-second wait), or, on a 503 without that header, the
`estimated_time` of a Hugging Face loading response. A hint longer than
`retry_after_max_ms` is not waited for, and a wait that would end past the
total timeout is not started: in both cases the upstream error is returned
(or failed over) at once ([ADR 021](../adr/021-upstream-cold-start-retry.md)).
While streaming, commitment happens at the **first content
frame**, not at the open: after the upstream opens (2xx + headers), the
gateway peeks the first frame before committing. An upstream that opens
`200` then errors (also with an `error` event in the stream), sends nothing
but comments, or closes before delivering any content still retries and
falls over, charging the circuit breaker like an open failure, instead of
surfacing a terminal SSE error frame - so an immediately-dead stream is
still retried even though it opened. Once the first content frame reaches
the client the request is committed and a later mid-stream error becomes a
clean SSE error frame instead of a retry. See [ADR 005 (first-frame-peek
amendment)](../adr/005-resilience-execution.md) and
[Streaming](../chat/streaming.md).

```toml
[resilience]
retry_max_attempts = 3       # total attempts per provider incl. the first (>= 1)
retry_base_ms = 200          # base backoff wait after the first failure
retry_max_ms = 5000          # ceiling on the exponential backoff term
retry_after_max_ms = 60000   # longest upstream wait hint honoured
```

Set `retry_max_attempts = 1` to disable retries entirely.

An embeddings request with more inputs than the provider takes per call is
split into several upstream calls. A sub-batch that fails with a retryable
error is retried on its own, so the completed (and billed) sub-batches are
kept: up to `min(3, retry_max_attempts)` calls per sub-batch, with at most
10 s of waiting per request. It follows the same switch: with
`retry_max_attempts = 1`, globally or on the provider called, a failed
sub-batch is not retried.

A failed attempt the provider refused costs nothing. One that was sent and
never answered is settled at an input estimate, next to the attempt that
succeeded, because the provider bills both
([ADR 030](../adr/030-settling-unfinished-calls.md)). The request is admitted
once and counts as one request.

### Scale-to-zero upstreams (cold start)

A scale-to-zero endpoint (a Hugging Face Inference Endpoint, a serverless
GPU host) answers 503 while it wakes up, often for 10 to 60 seconds. When it
says how long (`Retry-After`, or Hugging Face's `estimated_time`), the
gateway waits that long and retries, with no configuration. When it does not,
the default policy (3 attempts in about 600 ms) gives up too early. Give that
provider its own, longer policy; every other provider keeps the global one:

```toml
[[providers]]
name = "hf-bge-m3"
kind = "tei"
base_url = "https://xyz.endpoints.huggingface.cloud"
retry_max_attempts = 6       # 5 backoffs: about 15 to 30 s in total
retry_base_ms = 1000
retry_max_ms = 15000
# retry_after_max_ms = 120000  # if its hints can exceed the 60 s default
```

A hint above `retry_after_max_ms` gets no retry at all: a big model whose
loading `estimated_time` is over 60 s needs that cap raised on its provider.

The four `retry_*` keys can be set on any provider; unset keys inherit
`[resilience]`. In a virtual model each target is retried on its own
provider's policy. The total timeout still bounds the whole request.

## Fallback chains

Fallback is declared on a [virtual model](../virtual-models.md), not on the
foundation model. A `fallback` virtual model lists targets to try in order,
and `fallback_on` says which failures move on to the next one (default: a
5xx, a 429, a timeout or an open circuit; opt in to `context_length` and
`content_filter`). Targets can be other virtual models, so chains compose.
Chains are validated **at boot and on every reload**: every target must exist
and serve the same capability, with no cycles, so a runtime resolution miss
never happens in practice. Whichever foundation model actually served a
request is reported in the `x-lumen-model-used` response header, and the path
taken in `x-lumen-route`, so a caller (and the usage log) can see when a
fallback fired.

```toml
[[virtual_models]]
id = "lumen/gpt-4o"
capability = "chat"
strategy = "fallback"
fallback_on = ["provider_error", "rate_limited", "timeout", "circuit_open"]
targets = [{ model = "openai/gpt-4o" }, { model = "anthropic/claude-sonnet-4-5" }]
```

## Circuit breaker

Tracked per `(provider, model)` pair:

```toml
circuit_failure_threshold = 5     # consecutive failures that trip it open
circuit_cooldown_ms = 30000       # time spent open before a half-open probe
```

After `circuit_failure_threshold` consecutive provider-fault failures, the
circuit opens. While open, that link is skipped instantly - no upstream
call - straight to the next fallback, or answered with `503 LM-3020` (plus
`Retry-After` set to the cooldown remainder) if none remains. After
`circuit_cooldown_ms`, a single half-open probe decides whether to close
again. State is exported as `lumen_circuit_state{provider,model}` (`0`
closed, `1` open, `2` half-open).

## The three timeouts

| Timeout | Code | Where configured |
|---|---|---|
| Connect | `LM-3012` (504) | `[resilience].connect_timeout_ms`, shared by one pooled `reqwest::Client`. A provider may override it with its own `connect_timeout_ms`, at the cost of its own unpooled client (cross-provider connection pooling is lost for that provider only). A `connect_timeout_ms` of `0` is rejected at config validation. |
| First-token | `LM-3011` (504) | `[server].first_token_timeout_ms`; per-provider overridable. Streaming: time to the first content frame (bounds the open-then-peek). Non-streaming: the whole call. |
| Total | `LM-3013` (504) | `[resilience].total_timeout_ms`; per-provider overridable. Bounds the entire request - all retries and fallbacks together. |

A provider's own `connect_timeout_ms` override is picked up on hot reload
like the other resilience knobs, since the registry rebuilds its clients
from the new config. So are the global connect timeout and every total
timeout: the HTTP client also caps a whole call, 30 seconds above the longest
total timeout configured, and the cap follows them.

```toml
[resilience]
connect_timeout_ms = 5000
total_timeout_ms = 600000   # 10 minutes
```

## Health checks

Off by default. When `health_check_enabled = true`, a background task
probes, on `health_check_interval_ms`, every provider that has an explicit
`base_url` (self-hosted TEI/Ollama, or any explicit override) - providers on
a built-in vendor URL are never probed and report `unknown`, since the
gateway hardcodes no vendor endpoints. Results are published at `GET
/health/providers` and the `lumen_provider_up{provider}` gauge. The list
follows the live config: a provider added or removed by a hot reload
(including one requested by `PUT`/`DELETE /admin/config/providers/{name}`)
appears as `unknown` or disappears once that reload has run, and, when
health checks were enabled at boot, a new provider with a `base_url` is
probed from the next interval on (`health_check_enabled` and
`health_check_interval_ms` themselves are read at boot: changing them takes
a restart). This is
independent of the gateway's own liveness: `GET /health` never depends on
provider state and does no I/O.

These probes never send provider credentials, so a revoked key still reads
`up`. To check a key on demand, use
[`POST /admin/providers/{name}/check`](keys-budgets.md#check-a-provider-key-post-adminprovidersnamecheck).

```toml
health_check_enabled = false
health_check_interval_ms = 30000
```

## How this shapes the error codes you see

Retries, fallback and the circuit breaker all happen before a `3xxx` error
ever reaches a client - by the time one surfaces, the resilience machinery
has already given up. See [Error codes: "How resilience shapes these
codes"](../errors.md#how-resilience-shapes-these-codes) for the full mapping
from a given upstream failure to the code you'll see.
