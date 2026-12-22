# ADR 004 - Zero-copy SSE streaming vs. the typed chunk trait

- Status: accepted
- Date: 2026-07-12

## Context

`CLAUDE.md` sketches `ChatProvider::chat_stream -> BoxStream<ChatChunk>`: a
stream of *typed* chunks. But the streaming spec (§4.2) demands **zero-copy
passthrough** - when the upstream already speaks OpenAI SSE (OpenAI, Mistral,
Ollama, vLLM), the gateway must forward the SSE frames as `Bytes` **without
deserializing each chunk**. Deserializing a `ChatChunk` and re-serializing it
per frame is exactly the per-token allocation overhead that makes LiteLLM
1.7–4× slower; it violates pillar 1 (< 1 ms added p99).

So the typed stream and the zero-copy requirement pull in opposite directions.
Translating providers (Anthropic, Gemini) genuinely need typed chunks - they
build OpenAI chunks from a foreign event schema. Passthrough providers must
not pay for typing they don't need.

## Decision

Both paths converge on a single server contract: a provider yields the
**complete SSE response body as a `Bytes` stream** - framing (`data: …\n\n`) and
the terminal `data: [DONE]\n\n` included. The server pipes that byte stream
straight into the HTTP response body; it does not re-frame, and for passthrough
it does not deserialize.

Concretely, add one method to `ChatProvider`:

```rust
async fn chat_stream_bytes(&self, req, cancel)
    -> Result<BoxStream<'static, Result<Bytes, ProviderError>>, ProviderError>;
```

with a **default** implementation that adapts the typed `chat_stream`: serialize
each `ChatChunk` to `data: {json}\n\n` and append `data: [DONE]\n\n`. Providers
that translate a foreign schema (Anthropic) inherit the default - correct, if
not zero-copy, which is fine because they must build chunks anyway.

Passthrough providers (**OpenAI, Mistral**) **override** `chat_stream_bytes`:
set `stream: true` upstream, send, and on success return
`reqwest::Response::bytes_stream()` mapped to `ProviderError` - the upstream's
own bytes, verbatim, `[DONE]` and all. No `serde` round-trip on the hot path.

### Errors and cancellation
- Failures *before* the stream (non-2xx status, transport) surface as a normal
  `Err` → JSON error envelope, exactly like non-streaming. Only a *mid-stream*
  failure becomes an SSE error frame.
- The server holds the per-request cancel drop-guard **inside** the body stream,
  so a client disconnect drops the body, drops the guard and the underlying
  reqwest byte stream, closing the upstream connection promptly (the LiteLLM
  #22805 lesson). The initial send is wrapped in `with_cancel` too.

### Usage / token accounting (ADR 003)
Pure passthrough does not deserialize, so streaming usage is sniffed off the
final frame opportunistically (or estimated) in the token-accounting path -
it must never block or re-serialize the passthrough path.

## Consequences

- OpenAI/Mistral streaming is true zero-copy: upstream bytes → client bytes, one
  bounded copy through the socket, no per-chunk `serde`.
- Anthropic/Gemini keep the typed path and get correct (non-passthrough) SSE via
  the default adapter.
- The server's streaming handler no longer uses axum's `Sse` type; it writes a
  raw `Bytes` body with `content-type: text/event-stream`. SSE heartbeats move
  to an explicit injected frame rather than axum's `KeepAlive`.
- `core` gains a `bytes` dependency (already ubiquitous via reqwest) for the
  trait's return type.

## Amendment 2026-11-12 - non-streaming responses are forwarded as bytes too

The decision above covered `stream: true` only. A non-streaming completion
from a same-schema upstream was still parsed into `ChatResponse` and
serialized again, although the gateway reads nothing from it but `usage`.

### Chat completions

`ChatProvider` gains `chat_completion`, which returns a `ChatCompletion`:
`Typed(ChatResponse)` or `Passthrough` (the upstream body as `Bytes` plus the
`Usage` read from it). The default wraps `chat`, so translating providers
(Anthropic, Google, Vertex, Bedrock, Cohere) are unchanged. The
OpenAI-compatible providers (`openai` and the kinds built on it, `mistral`,
`azure`) override it with `ChatCompletion::from_openai_body`. `chat` itself
stays typed: the registry probes and the typed streaming fallback use it.

**When a body is forwarded as bytes.** Only when nothing in it has to change,
which today means all of:

- the upstream speaks the OpenAI schema (the provider overrides
  `chat_completion`);
- the body reports usable usage: `usage.prompt_tokens > 0` or
  `usage.completion_tokens > 0`, the same test the handler already used to
  tell reported usage from none (ADR 003);
- the body has a `choices` array.

In every other case the body is parsed into `ChatResponse` as before, and the
handler adds the flagged estimate (`usage.estimated: true`). The handler never
rewrites any other field of a non-streaming completion (the response `model`
is the upstream's, also for a virtual model), so no other condition applies.
A future feature that edits the response body must take the typed path, or
extend the conditions here.

**What is probed.** One `serde_json` pass over the body that builds only the
`Usage` (with its `prompt_tokens_details` / `completion_tokens_details`
breakdown, issue #99) and checks that `choices` is an array. Every other value
is skipped without being built. The pass still rejects a body that is not
well-formed JSON, including a truncated one. A probe that fails, or finds no
usable usage, falls back to the full typed parse, whose error is the
`LM-3002` reported before: a `200` that carries usage but no `choices` is
still an upstream fault.

**What changes for clients.** A forwarded body is byte-identical to the
upstream's. The typed path dropped fields it has no slot for (unknown keys
inside `usage` or a choice, such as a provider's `cost` or `logprobs`) and
normalised spacing and key order; a forwarded body keeps them. The response
headers are unchanged (`content-type: application/json`, the routing headers,
`x-lumen-cost-micro-usd`).

**What is no longer checked.** A forwarded body is not validated against the
`ChatResponse` shape beyond the two probed fields (`id`, `object`, `created`,
`model` and the choice contents are not inspected), as a streamed body never
was. Token accounting is unaffected: it reads the same `Usage` either way.

### Embeddings

Every embeddings answer was decoded to `Vec<f32>` and encoded again; for a
client asking `encoding_format: "base64"` that was base64 to `f32` to bytes to
base64. `EmbeddingProvider` gains `embed_completion`, which returns an
`EmbedCompletion`: `Typed(EmbedResponse)` or `Passthrough` (the body as
`Bytes`, its `EmbedUsage` and its vector count). The default wraps `embed`;
`openai`, `mistral` and `azure` override it with
`EmbedCompletion::from_openai_body`. Every other provider keeps the typed
path: the translating ones have to, Voyage rewrites the usage it receives, and
Jina (same response schema) can adopt the override later.

**When a body is forwarded as bytes.** All of:

- the request fits one upstream call (`input.len() <= max_batch_size`). A
  request that is split into sub-batches is reassembled and re-indexed by
  `batch.rs`, so it is always typed;
- the upstream speaks the OpenAI schema (the provider overrides
  `embed_completion`);
- the body reports usage: `usage.prompt_tokens > 0` (ADR 003);
- every vector is already in the encoding the client asked for: a JSON string
  for `encoding_format: "base64"`, a JSON array otherwise. The upstream is
  sent the client's `encoding_format` (after the attempt's overrides, ADR
  014), so this is the normal case; an upstream that ignores the field, or
  mixes encodings, gets the typed path and the gateway converts as before.

**What is probed.** One `serde_json` pass that builds the `EmbedUsage`, and for
each `data` item checks that `index` is an integer and reads the JSON type of
`embedding` (array or string). No vector is decoded and nothing is allocated
per vector. The vector count from that pass is compared with the number of
inputs sent, exactly as on the typed path: a short or long answer is
`LM-3002`, never forwarded (issue #89). The single-call typed path never
reordered by `index` (only the sub-batch reassembly does), so nothing is lost
there.

**What changes for clients.** A forwarded body is byte-identical to the
upstream's. Float vectors keep the upstream's digits (the typed path printed
the shortest `f32` form, so `0.006929283495992422` came back as
`0.0069292835`); both parse to the same `f32`. Unknown fields (a response
`id`, extra `usage` keys) are kept.

**What is no longer checked.** The contents of a forwarded vector: that an
array holds only numbers, that a base64 string decodes to a whole number of
`f32`. A body that fails those now reaches the client as sent instead of
failing with `LM-3002`.

### Measured

`cargo bench -p server --bench gateway_overhead` (Apple Silicon, release
profile, a shared and noisy host; medians):

| Body | Typed (parse + serialize) | Passthrough (probe) |
|---|---|---|
| chat completion, 128-byte answer | 783 ns | 284 ns |
| chat completion, 4 KB answer | 2.09 µs | 0.46 µs |
| embeddings, 1 x 1536 floats | 36.4 µs | 12.1 µs |
| embeddings, 32 x 1536 floats | 1.29 - 1.67 ms | 0.45 - 0.70 ms |
| embeddings, 1 x 1536 base64 | 6.7 µs | 0.65 µs |
| embeddings, 32 x 1536 base64 | 183 - 490 µs | 18.5 - 19.4 µs |

The float probe still walks every digit to find the end of the array; only the
number conversion, the `Vec<f32>` and the re-serialization are gone.

## Amendment 2026-11-16 - Mistral content chunks

Mistral's reasoning models (Magistral, Mistral Large 4) answer with
`content` as an array of chunks, `thinking` and `text`, in a completion and
in every streamed delta of the thinking phase. OpenAI clients expect a
string there: the Lab playground printed `[object Object]` for each chunk,
and typed OpenAI SDKs fail to parse it. Forwarding those bytes was not "the
upstream speaks the OpenAI schema", so the Mistral provider now rewrites
them, and only them:

- `content` becomes the `text` chunks joined, or `""` when there is none
  (never `null`, so a client that appends each delta keeps a clean string);
- the thinking text goes to `reasoning_content`, the field DeepSeek, vLLM
  and others use for it;
- `reasoning_content` on a message the client sends back is dropped before
  the call, as Mistral rejects fields it does not know.

**What stays zero-copy.** A cheap byte scan for `"content"` followed by `[`
decides. A completion body without one is forwarded as received (it is then
probed like any other, amendment 2026-11-12). On a stream, a transport chunk
that starts and ends on a frame boundary and holds no content array is
forwarded untouched, which is every chunk of a non-reasoning model. A chunk
that does not, goes through the SSE parser (`sse.rs`); each complete frame
is written back as `data: ...` lines, parsed and rewritten only when it
carries a content array, and an incomplete frame waits for the next chunk.
Comment frames (`: ping`) on that slow path are not forwarded.

**What changes for clients.** A rewritten body or frame is re-serialized:
key order and spacing change, values do not. Usage is untouched, so token
accounting (ADR 003) reads the same numbers.

## Amendment 2026-12-22 - in-stream errors are not forwarded

An `error` event inside a forwarded stream carries the vendor's own message,
which every other path keeps out of the client's answer. It now ends the
stream with the gateway's error frame (`LM-3xxx`), and the message is logged
with credentials redacted, as for an error outside a stream.

**What the failure used is counted.** The event that reports a failed
generation often carries its token counts. Once the stream has begun, they are
sent in a usage chunk (no `choices`, no `finish_reason`, only the counts)
before the error frame, by the forwarding and the translating providers alike,
and the stream settles on them instead of an estimate. A failure that comes
first is only an error, so the request can still be served elsewhere.

**What stays zero-copy.** A transport chunk that ends on an event boundary is
forwarded as received after a byte scan for `"error"`; the JSON is parsed only
when the scan matches, which an escaped `\"error\"` in an answer does not. The
end of a chunk that stops inside an event waits for the rest of that event (at
most 256 KiB) and is then forwarded in the upstream's own chunks. A complete
`data: [DONE]` waits for nothing, not even its line feed.
