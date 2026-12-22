# Providers

LUMEN ships twenty-eight built-in provider kinds - seventeen native integrations
(their own request/response translation, including deployment-routed `azure`,
SigV4-signed `bedrock` and decisions-only `typesafe`) plus eleven
**OpenAI-compatible** hosts that reuse the OpenAI path with a per-kind base
URL. Each `[[providers]]` block in your config selects one with a `kind`
string and gives it a unique `name` (your own label). Each `[[providers.models]]` block under it exposes a model to clients:

```toml
[[providers]]
name = "my-openai"        # your label; must be unique
kind = "openai"           # selects the built-in implementation
api_key_env = "OPENAI_API_KEY"   # NAME of the env var holding the key
# base_url = "https://…"  # optional override (required for self-hosted kinds)

[[providers.models]]
id = "my-openai/gpt-4o"             # the id clients send: `<provider name>/<model>`
upstream_id = "gpt-4o-2024-08-06"   # what LUMEN sends upstream (defaults to `id` without `my-openai/`)
capabilities = ["chat"]   # any of "chat", "embed", "rerank", "decisions"
release_date = "2024-08-06"   # optional; lets clients sort GET /v1/models by release
# disabled = true         # optional; takes the model out of service without deleting it
```

Rules that apply to every provider:

- **Model ids are `<provider name>/<model>`.** The prefix is the provider's
  `name` (here `my-openai`), so the id says where a request goes. A bare id or
  another prefix is rejected at load and on the admin API; `lumen config
  migrate` prefixes an older config, and the old bare ids keep resolving as
  hidden deprecated aliases (see [virtual models](virtual-models.md#1-foundation-models-vs-virtual-models)).

- **API keys are never in the config.** `api_key_env` names an environment
  variable; LUMEN reads it only when a request actually routes to that
  provider. A hosted provider whose env var is unset fails only at use, not at
  boot - a partial set of keys is fine.
- **`release_date` is metadata only.** An ISO date (`"2024-08-06"`, or the
  unquoted TOML date `2024-08-06`), validated at load. `GET /v1/models`
  returns it as `release_date` and as the OpenAI integer `created` (Unix
  seconds, midnight UTC); both are omitted for an undated model. It never
  affects routing.
- **`disabled = true` takes a model out of service** without deleting it. It
  stays in the config (prices, and virtual models naming it, stay valid), but
  it is not listed on `GET /v1/models` and a request for it is `404`
  `LM-2001`, like an unknown id; so is its deprecated bare alias. A virtual
  model skips it like any target the gateway does not serve. Re-enable it by removing the field (or setting it to
  `false`). Through the admin API it is the model's `disabled` field in
  `PUT /admin/config/providers/{name}`.
- **Model ids are globally unique** across all providers. A collision aborts
  startup and names both offending providers. Several ids may map to one
  `upstream_id` (versioned aliasing).
- **`capabilities` must match the kind.** A model can only declare capabilities
  its provider kind implements (table below); this is validated at boot.
- **`base_url`** is an optional override for hosted kinds, and **required** for
  the self-hosted kinds (`tei`, `ollama`), which are keyless.
- **Batching**: an embed request with more inputs than the provider's batch
  limit is split into sub-batches, run with bounded concurrency, and reassembled
  in the original order. The limits below are built in.
- **Multimodal embeddings (M9)**: declare `modalities = ["text", "image"]` on a
  model to accept image content parts on `/v1/embeddings`. `input` items may be
  strings or arrays of parts (`{"type":"text",...}` / `{"type":"image_url",...}`).
  Images are passed as `data:` URIs, or - with `[image_fetch]` enabled - as
  remote `http(s)` URLs the gateway fetches under SSRF/resource guards and
  inlines. Image input to a model without `"image"` is rejected with `LM-2003`;
  a remote URL with fetching disabled is `LM-2005`. Cohere (embed-v4) and Voyage
  embed a combined text+image vector per item; **Jina** embeds one modality per
  item (a mixed item is sent as its image, its caption text is not combined).
  See the multimodal-embeddings design spec for the full guard list.

| `kind`      | Chat | Embed | Rerank | Decisions | `api_key_env` | `base_url`     | Embed batch limit |
|-------------|:----:|:-----:|:------:|:---------:|:-------------:|:--------------:|:-----------------:|
| `openai`    |  ✅  |  ✅   |        |    ✅     | required      | optional       | 2048              |
| `mistral`   |  ✅  |  ✅   |        |           | required      | optional       | 512               |
| `anthropic` |  ✅  |       |        |           | required      | optional       | -                 |
| `google`    |  ✅  |  ✅   |        |           | required      | optional       | 100               |
| `vertex_ai` |  ✅  |  ✅   |        |           | required (SA JSON) | **required** (GCP region) | 1 |
| `bedrock`   |  ✅  |  ✅   |        |           | AWS SigV4     | optional       | 1                 |
| `cohere`    |  ✅  |  ✅   |   ✅   |           | required      | optional       | 96                |
| `jina`      |      |  ✅   |   ✅   |           | required      | optional       | 2048              |
| `voyage`    |      |  ✅   |   ✅   |           | required      | optional       | 128               |
| `mixedbread`|      |      |   ✅   |           | required      | optional       | -                 |
| `pinecone`  |      |      |   ✅   |           | required      | optional       | -                 |
| `nvidia`    |      |      |   ✅   |           | keyless       | **required**   | -                 |
| `tei`       |      |  ✅   |   ✅   |           | keyless       | **required**   | 32                |
| `ollama`    |  ✅  |  ✅   |        |    ✅     | keyless       | **required**   | 512               |
| `azure`     |  ✅  |  ✅   |        |           | required      | **required**   | 2048              |
| `typesafe`  |      |       |   ✅   |    ✅     | required      | optional       | -                 |

The `typesafe` kind serves decisions only; reranking a decision model goes
through a virtual model `remap` (see
[Decision models as rerankers](reranking/reranking.md#decision-models-as-rerankers-jev-perplexity-openai-ollama-cloudflare)).
`perplexity` and `cloudflare` (OpenAI-compatible table below) also serve
decisions. The full decisions matrix is [below](#decisions-by-provider-kind).
The `together` kind (in the OpenAI-compatible table below) additionally serves
**rerank** (LlamaRank) natively; see its section for the model config.

OpenAI-compatible hosts (chat + embed via the OpenAI path). The Embed column
reflects what each host actually serves upstream: `groq`, `deepseek`,
`perplexity` and `xai` expose no `/embeddings` endpoint (`perplexity`
and `cloudflare` do serve `decisions`, see [Decisions by provider
kind](#decisions-by-provider-kind)), so a
model declaring `embed` on those kinds is **rejected at config load** (it
could only ever 404 at request time) - unless the provider sets a custom
`base_url`, which is taken to mean an operator-run proxy that may serve
embeddings:

| `kind`        | Chat | Embed | `api_key_env` | `base_url`   | Default base URL                          |
|---------------|:----:|:-----:|:-------------:|:------------:|-------------------------------------------|
| `groq`        |  ✅  |  no   | required      | optional     | `https://api.groq.com/openai/v1`          |
| `together`    |  ✅  |  ✅   | required      | optional     | `https://api.together.xyz/v1`             |
| `fireworks`   |  ✅  |  ✅   | required      | optional     | `https://api.fireworks.ai/inference/v1`   |
| `deepseek`    |  ✅  |  no   | required      | optional     | `https://api.deepseek.com/v1`             |
| `openrouter`  |  ✅  |  ✅   | required      | optional     | `https://openrouter.ai/api/v1`            |
| `perplexity`  |  ✅  |  no   | required      | optional     | `https://api.perplexity.ai`               |
| `xai`         |  ✅  |  no   | required      | optional     | `https://api.x.ai/v1`                     |
| `deepinfra`   |  ✅  |  ✅   | required      | optional     | `https://api.deepinfra.com/v1/openai`     |
| `huggingface` |  ✅  |  ✅   | required      | optional     | `https://router.huggingface.co/v1`        |
| `cloudflare`  |  ✅  |  ✅   | required      | **required** | - (URL embeds your account id)            |
| `vllm`        |  ✅  |  ✅   | keyless       | **required** | - (your self-hosted server)               |

Self-hosted or catalog-dependent kinds (`vllm`, `huggingface`, `cloudflare`)
stay permissive: the operator controls what their endpoint serves. If one of
the embed-less hosts above later ships an embeddings API, point a `kind =
"openai"` provider at it with a `base_url` override, or file an issue to
update the capability table.

All embed-serving OpenAI-compatible kinds use a 2048-input embed batch
limit. Anything that speaks the OpenAI wire format but isn't listed can
still be used via `kind = "openai"` with a `base_url` override.

`cloudflare` additionally serves **rerank** (not shown in the table above,
which covers only the chat/embed OpenAI-compatible path): its BAAI
`bge-reranker-*` models are served through Workers AI's native
`/ai/run/{model}` endpoint rather than an OpenAI-compatible one. See
[`### cloudflare`](#cloudflare) below.

---

## openai

- **kind**: `openai` · **capabilities**: chat, embed, decisions
- **Auth**: `api_key_env` (e.g. `OPENAI_API_KEY`), sent as a bearer token.
- **base_url**: optional; defaults to OpenAI's public API. Set it to point at any
  OpenAI-compatible endpoint.
- **Embed batch limit**: 2048 inputs per upstream call.
- **Decisions**: `gpt-6-luna` on `POST {base_url}/decisions` (public beta).
  A `choice` needs at least 2 options and a request at most 128 images. Set
  `cost_per_1m_input = 0.10` and `modalities = ["text", "image"]`. See
  [Decisions](decisions/decisions.md).

```toml
[[providers]]
name = "openai"
kind = "openai"
api_key_env = "OPENAI_API_KEY"

[[providers.models]]
id = "openai/gpt-4o"
upstream_id = "gpt-4o-2024-08-06"
capabilities = ["chat"]

[[providers.models]]
id = "openai/text-embedding-3-small"
capabilities = ["embed"]

[[providers.models]]
id = "openai/gpt-6-luna"
capabilities = ["decisions"]
modalities = ["text", "image"]
cost_per_1m_input = 0.10
```

## mistral

- **kind**: `mistral` · **capabilities**: chat, embed (OpenAI-compatible),
  speech_to_text (Voxtral, see [Speech to text](audio/transcriptions.md)).
- **Auth**: `api_key_env` (e.g. `MISTRAL_API_KEY`), bearer token.
- **base_url**: optional override.
- **Embed batch limit**: 512.
- **Reasoning models** (Magistral, Mistral Large 4): Mistral sends their
  answer as `thinking` and `text` chunks. LUMEN returns OpenAI's shape:
  `content` is the text, and the thinking is in `reasoning_content` (on the
  message, or on each streamed delta). A `reasoning_content` sent back on an
  assistant message is dropped before the call.

```toml
[[providers]]
name = "mistral"
kind = "mistral"
api_key_env = "MISTRAL_API_KEY"

[[providers.models]]
id = "mistral/mistral-small"
upstream_id = "mistral-small-latest"
capabilities = ["chat"]
```

## anthropic

- **kind**: `anthropic` · **capabilities**: chat only.
- **Auth**: `api_key_env` (e.g. `ANTHROPIC_API_KEY`). LUMEN authenticates
  with the `x-api-key` / `anthropic-version` headers, not a bearer token.
- **Translation**: OpenAI ⇄ Anthropic is bidirectional, including tools and
  streaming events, so clients keep using the OpenAI wire format.
  `parallel_tool_calls: false` maps to `tool_choice.disable_parallel_tool_use`;
  `response_format: json_schema` maps to structured outputs
  (`output_config.format`); `response_format: json_object`, `seed`,
  `logprobs`, `frequency_penalty` and `presence_penalty` have no Messages API
  equivalent - see
  [chat extras](#openai-chat-extras-on-translated-providers) and the
  `strict` flag.
- **Sampling**: current Claude models accept `temperature` or `top_p`, not
  both, and answer 400 to a request carrying the pair. When both are set the
  gateway sends `temperature` and drops `top_p` (logged at `debug`), with or
  without `strict`. Models from version 4.7 on (`claude-opus-4-7`,
  `claude-sonnet-5`, `claude-haiku-5-5`, ...) take neither: both are dropped,
  or a value other than 1 is rejected with 400 `LM-1001` when `strict = true`.
  For the others, a `temperature` above 1 is sent as 1, or rejected when
  strict. The version is read from `upstream_id`, so an id that does not name
  one (a proxy's alias) gets the parameters as sent.
- **`n`**: the Messages API returns one completion. `n > 1` is dropped (one
  completion comes back, logged at `debug`), or rejected with 400 `LM-1001`
  when `strict = true`.
- **Usage**: `prompt_tokens` is the whole input: Anthropic's `input_tokens`
  plus `cache_read_input_tokens` and `cache_creation_input_tokens`. The two
  cache counts are also broken out in `prompt_tokens_details`
  (`cached_tokens`, `cache_creation_tokens`). All of it is priced at the
  model's input rate.
- **base_url**: optional override.

```toml
[[providers]]
name = "anthropic"
kind = "anthropic"
api_key_env = "ANTHROPIC_API_KEY"

[[providers.models]]
id = "anthropic/claude-sonnet-4-5"
upstream_id = "claude-sonnet-4-5-20250929"
capabilities = ["chat"]
```

## google

- **kind**: `google` · **capabilities**: chat, embed, images, decisions (Gemini).
- **Auth**: `api_key_env` (e.g. `GEMINI_API_KEY`). The key rides the
  `x-goog-api-key` header, never the URL.
- **Translation**: OpenAI ⇄ Gemini, including streaming (`streamGenerateContent`).
  `response_format` JSON mode maps to `generationConfig.responseMimeType` /
  `responseSchema`, `seed` to `generationConfig.seed`, and `frequency_penalty`
  / `presence_penalty` to `generationConfig.frequencyPenalty` /
  `presencePenalty`; `logprobs` and `parallel_tool_calls` have no mapping - see
  [chat extras](#openai-chat-extras-on-translated-providers).
- **Tool calls**: tool `parameters` schemas are converted like
  `responseSchema` (see note 1 of
  [chat extras](#openai-chat-extras-on-translated-providers)). Gemini returns no tool-call id, so the
  gateway makes one up per call, unique across responses. A `thoughtSignature`
  on a `functionCall` part is returned as
  `tool_calls[].extra_content.google.thought_signature` (the place Google's
  own OpenAI-compatible endpoint uses), streaming and not. Send the assistant
  message back unchanged on the next turn and the gateway replays the
  signature with the call: Gemini 3 models answer 400 to a `functionCall`
  sent back without it.
- **Cached tokens**: `usageMetadata.cachedContentTokenCount` (implicit and
  explicit caching) is reported in `prompt_tokens_details.cached_tokens` and
  priced at `cost_per_1m_cached_input` when the model sets it.
- **Thinking tokens**: `usageMetadata.thoughtsTokenCount` is counted in
  `completion_tokens` and reported in
  `completion_tokens_details.reasoning_tokens`. It is absent, not `0`, when
  the model did not think.
- **Blocked prompts**: a 200 with `promptFeedback.blockReason` and no
  candidates is returned as a content-filter refusal, 400 `LM-2013`,
  streaming and not.
- **Embeddings**: served through `models/{model}:batchEmbedContents`
  (`gemini-embedding-001`, `text-embedding-004`, ...). One inner request per
  input; the OpenAI `dimensions` field maps to `outputDimensionality`. The API
  is text-only: pre-tokenized token-id arrays and image content parts are
  rejected with `LM-1001` before any upstream call. Usage follows ADR 003:
  `usageMetadata.promptTokenCount` is reported when the upstream returns it,
  otherwise the gateway derives a local estimate marked `estimated`.
- **Embed batch limit**: 100 inputs per upstream call (Gemini's documented
  `batchEmbedContents` ceiling); the gateway splits larger requests.
- **Decisions**: `gemini-decision-1` and `gemini-decision-2` on
  `POST {base_url}/v1beta/decisions`, same key (ADR 028). Clients send the
  OpenAI or TypeSafe format to `/v1/decisions`; see
  [Decisions by provider kind](#decisions-by-provider-kind).
- **base_url**: optional override (default
  `https://generativelanguage.googleapis.com`; a trailing `/v1beta` is
  tolerated for decisions).

```toml
[[providers]]
name = "google"
kind = "google"
api_key_env = "GEMINI_API_KEY"

[[providers.models]]
id = "google/gemini-2.0-flash"
upstream_id = "gemini-2.0-flash"
capabilities = ["chat"]

[[providers.models]]
id = "google/gemini-embedding-001"
capabilities = ["embed"]

[[providers.models]]
id = "google/gemini-decision-2"
upstream_id = "gemini-decision-2"
capabilities = ["decisions"]
modalities = ["text", "image"]
cost_per_1m_input = 0.10
```

## vertex_ai

- **kind**: `vertex_ai` · **capabilities**: chat, embed (Gemini and
  `text-embedding-*` models on Google Cloud Vertex AI). Distinct from
  `google`, which is the public Gemini Developer API: Vertex uses regional
  endpoints and GCP OAuth instead of a static API key.
- **Auth**: `api_key_env` names an env var holding the **full service-account
  key JSON** (the contents of the key file downloaded from GCP, not a path and
  not an API key). LUMEN signs an RS256 JWT assertion with the account's
  private key, exchanges it at the account's `token_uri` for a short-lived
  OAuth2 access token (scope `cloud-platform`), and sends it as a `Bearer`
  header. Tokens are cached in memory and refreshed 60 s before expiry, so the
  exchange stays off the per-request hot path. The private key is redacted from
  all `Debug` output and never appears in logs or errors.
- **base_url**: **required** - it carries the **GCP region** (e.g.
  `us-central1`), not a URL. The endpoint is derived from it:
  `https://{region}-aiplatform.googleapis.com/v1/projects/{project}/locations/{region}/publishers/google/models/{model}:generateContent`
  (and `:streamGenerateContent?alt=sse` when streaming). `global` uses
  `aiplatform.googleapis.com`, and the `us` and `eu` multi-regions
  `aiplatform.{location}.rep.googleapis.com`. Anything but lowercase letters,
  digits and `-` is a configuration error.
- **Project id**: taken from the service-account JSON's `project_id`.
- **Translation**: chat is identical to `google` (same `GenerateContent` wire
  schema), including streaming. Like Gemini, only inline base64 image data is
  accepted; remote image URLs are rejected with `LM-2004`.
- **Embeddings**: Vertex does NOT expose `batchEmbedContents`; embeddings go
  through the prediction API on the same regional, project-scoped path:
  `.../publishers/google/models/{model}:predict` with `instances[].content`.
  The OpenAI `dimensions` field maps to `parameters.outputDimensionality`.
  Text-only: token-id arrays and image parts are rejected with `LM-1001`.
  Usage follows ADR 003: per-input `statistics.token_count` values are summed
  and reported as upstream usage; when absent the gateway derives a local
  estimate marked `estimated`.
- **Embed batch limit**: 1 input per upstream call. `gemini-embedding-001`
  accepts a single instance per `:predict` request (other `text-embedding-*`
  models take more, but the limit is per-model, so the universally safe value
  is used); the gateway fans larger requests out over concurrent calls.

```toml
[[providers]]
name = "vertex"
kind = "vertex_ai"
# The env var holds the service-account key file's JSON contents:
#   export VERTEX_SA_JSON="$(cat service-account.json)"
api_key_env = "VERTEX_SA_JSON"
base_url = "us-central1"   # GCP region

[[providers.models]]
id = "vertex/gemini-flash-vertex"
upstream_id = "gemini-2.0-flash"
capabilities = ["chat"]

[[providers.models]]
id = "vertex/gemini-embedding-vertex"
upstream_id = "gemini-embedding-001"
capabilities = ["embed"]
```

## bedrock

- **kind**: `bedrock` · **capabilities**: chat, embed.
- **Auth**: AWS Signature Version 4 (SigV4), not a bearer key. Credentials are
  read from the standard AWS environment variables (`AWS_ACCESS_KEY_ID`,
  `AWS_SECRET_ACCESS_KEY`, and optionally `AWS_SESSION_TOKEN` for temporary
  credentials) **on every request**, so values updated in the process
  environment (or a config hot reload) take effect without a restart.
  `api_key_env` is optional and, if set, overrides only the secret access key.
  The secret and session token are never logged or shown in `Debug`.
- **Credential scope (v1)**: only static keys and pre-issued STS session tokens.
  There is no AWS credential-provider chain (no IMDS/instance roles, SSO,
  profiles or `credential_process`); an expired session token keeps failing
  with 403 until the environment supplies a fresh one.
- **API (chat)**: the Bedrock **Converse** API (`POST /model/{modelId}/converse`
  and `/converse-stream`), which gives one uniform schema across the Anthropic,
  Meta Llama, Amazon Titan/Nova, Mistral and Cohere model families. The legacy
  per-model `InvokeModel` chat schemas are intentionally not implemented
  (Converse covers the same chat models).
- **API (embeddings)**: Bedrock has no Converse equivalent for embeddings, so
  the embed path uses per-model `InvokeModel` (`POST /model/{modelId}/invoke`),
  routed by model id (issue #95):
  - **Amazon Titan** (`amazon.titan-embed-text-v2:0` and predecessors): embeds
    ONE text per call (`{ "inputText": ... }`); the gateway loops one signed
    request per input and reassembles the batch in order. Titan v2 honors
    `dimensions` (mapped to Titan's `dimensions`/`normalize`); older Titan
    models do not, so `dimensions` is dropped (or rejected under `strict`).
  - **Cohere Embed on Bedrock** (`cohere.embed-english-v3`,
    `cohere.embed-multilingual-v3`): embeds a batch in one call
    (`{ "texts": [...], "input_type": ... }`); `input_type` defaults to
    `search_document` and honors an override. Cohere does not accept
    `dimensions`.
  - **Batch limit**: reported as `1` (the conservative floor across the two
    families, whose real per-call limits are 1 for Titan and 96 for Cohere),
    so the router splits every batch into single-input sub-batches it runs
    concurrently. Pre-tokenized (token-id) and image inputs are rejected with
    an honest 400 before any upstream call (both families are text-only).
  - **Usage (ADR 003)**: Titan's `inputTextTokenCount` and Cohere's
    `x-amzn-bedrock-input-token-count` response header are reported as upstream
    usage; when absent the request edge derives the local estimate (never a
    silent zero).
- **Region / base_url**: set `base_url` to the runtime endpoint for your region,
  `https://bedrock-runtime.{region}.amazonaws.com`; the region is parsed back out
  of it for the SigV4 signing scope. VPC/PrivateLink endpoint hosts
  (`bedrock-runtime.{region}.vpce.amazonaws.com`, including a `vpce-…`-prefixed
  DNS name) are recognised too. For any other custom endpoint the region comes
  from `AWS_REGION` / `AWS_DEFAULT_REGION`; if no source yields a region, startup
  fails with a clear error rather than silently signing for a wrong region.
- **Translation**: OpenAI ⇄ Converse is bidirectional, including system prompts,
  `inferenceConfig` (max tokens, temperature, top-p, stop sequences), tools, and
  streaming. Streaming arrives as AWS event-stream binary frames, decoded and
  translated to OpenAI chunks. Usage (`inputTokens` / `outputTokens`) is mapped
  per ADR 003. Converse has no equivalent for `response_format`, `seed`,
  `logprobs`, `parallel_tool_calls`, `frequency_penalty` or `presence_penalty`
  - see [chat extras](#openai-chat-extras-on-translated-providers) and the
  `strict` flag.
- **Tools**: Converse has no `tool_choice: "none"`, so the tools are left out
  instead. It needs them once the history holds a tool call or result: they
  are then sent and the model may call one (logged at `debug`), or the request
  is rejected with 400 `LM-1001` when `strict = true`.
- **Blank text**: Converse refuses empty or whitespace-only text blocks, so
  they are not sent. A tool result without text is sent as `(no output)`.
- **Images**: only inline `data:` URIs are supported (Converse takes raw image
  bytes); a remote image URL is rejected (`LM-2004`) since Bedrock cannot fetch
  one.

```toml
[[providers]]
name = "bedrock"
kind = "bedrock"
base_url = "https://bedrock-runtime.us-east-1.amazonaws.com"
# api_key_env = "AWS_SECRET_ACCESS_KEY"   # optional secret override

[[providers.models]]
id = "bedrock/bedrock-claude-sonnet-4-5"
upstream_id = "us.anthropic.claude-sonnet-4-5-20250929-v1:0"
capabilities = ["chat"]
modalities = ["text", "image"]

[[providers.models]]
id = "bedrock/bedrock-titan-embed"
upstream_id = "amazon.titan-embed-text-v2:0"
capabilities = ["embed"]

[[providers.models]]
id = "bedrock/bedrock-cohere-embed"
upstream_id = "cohere.embed-english-v3"
capabilities = ["embed"]
```

## cohere

- **kind**: `cohere` · **capabilities**: chat, embed, rerank. A single model can
  serve any combination.
- **Auth**: `api_key_env` (e.g. `COHERE_API_KEY`), bearer token.
- **Chat**: Command R / R+ via `POST /v2/chat`, including streaming. The wire
  shape is OpenAI-adjacent (roles live directly in `messages`, no top-level
  `system` hoist like Anthropic; `tool_calls` are already OpenAI-shaped), so
  translation is closer to identity than Anthropic's. `tool_choice` collapses
  to Cohere's `REQUIRED`/`NONE` (forcing one specific named tool has no v2
  equivalent and falls back to `auto`). `response_format`, `seed`,
  `frequency_penalty` and `presence_penalty` map onto Cohere's native fields;
  `logprobs` and `parallel_tool_calls` do not - see
  [chat extras](#openai-chat-extras-on-translated-providers). Usage prefers
  `usage.tokens` (actual counts) over `usage.billed_units` (what's charged); a
  response reporting neither leaves the gateway's local estimator to fill in
  an honestly-flagged count (ADR 003).
- **Vision (issue #73)**: a user message carrying image parts is translated
  to Cohere v2 content blocks (`text` / `image_url`, OpenAI-shaped); a
  text-only message keeps the plain-string form, and non-user roles always
  flatten to text (Cohere only admits image content on user messages). Declare
  `modalities = ["text", "image"]` on a vision model (Command-A-Vision) to
  opt in. Both inline `data:` URIs and remote `http(s)` URLs are forwarded
  (Cohere fetches remote URLs itself, so `LM-2004` does not apply); the
  optional `detail` hint (`low`/`high`/`auto`) passes through untouched.
  Provider-native references (`anthropic-file:`, `gs://`, Gemini Files API
  URIs) are rejected pre-flight with `LM-2008`.
- **Embed batch limit**: 96.
- **`dimensions`**: sent as Cohere's `output_dimension`, for text and
  multimodal input. Only `embed-v4` and newer accept it; it is forwarded for
  every model, so an unsupported model or size fails upstream instead of
  returning full-width vectors.
- **Cost**: rerank is billed in search units (`cost_per_1k_searches`).
- **`input_type` override**: Cohere's embed v2 API requires an `input_type`
  and the gateway cannot know query-vs-document intent, so it defaults to
  `search_document` (the indexing case). Set `input_type` as an extra field on
  the `/v1/embeddings` request body to override it per request, e.g.
  `{"model": "cohere/embed-multilingual", "input": "...", "input_type": "search_query"}`.
  Allowed values: `search_document`, `search_query`, `classification`,
  `clustering`. An unrecognized value is rejected with `LM-1001` before any
  upstream call. The field is consumed at the gateway: only the Cohere
  translation reads it, and it is never forwarded in the outgoing body of any
  other provider (a strict OpenAI-compatible upstream such as vLLM could
  reject unknown fields).

```toml
[[providers]]
name = "cohere"
kind = "cohere"
api_key_env = "COHERE_API_KEY"

[[providers.models]]
id = "cohere/command-r-plus"
upstream_id = "command-r-plus-08-2024"
capabilities = ["chat"]

[[providers.models]]
id = "cohere/rerank-english"
upstream_id = "rerank-v3.5"
capabilities = ["rerank"]
cost_per_1k_searches = 2.0

[[providers.models]]
id = "cohere/embed-multilingual"
upstream_id = "embed-v4.0"
capabilities = ["embed", "rerank"]
```

## jina

- **kind**: `jina` · **capabilities**: embed, rerank (hosted).
- **Auth**: `api_key_env` (e.g. `JINA_API_KEY`), bearer token.
- **Embed batch limit**: 2048.
- **`dimensions`**: forwarded as Jina's `dimensions`, for text and
  multimodal (content-parts) input. It is sent whenever the client sets it;
  a model without it (`jina-embeddings-v2-*`, `jina-clip-v1`) gets Jina's own
  answer rather than silently full-width vectors.
- **Request fields**: the gateway sends only `model`, `input` and
  `dimensions`. `user` is not forwarded (Jina has no such field), and neither
  is `encoding_format` (Jina's field is `embedding_type`): Jina is always
  asked for float vectors and the gateway encodes base64 itself when the
  client asks for it.

```toml
[[providers]]
name = "jina"
kind = "jina"
api_key_env = "JINA_API_KEY"

[[providers.models]]
id = "jina/jina-rerank"
upstream_id = "jina-reranker-v2-base-multilingual"
capabilities = ["rerank"]
```

## voyage

- **kind**: `voyage` · **capabilities**: embed, rerank (hosted).
- **Auth**: `api_key_env` (e.g. `VOYAGE_API_KEY`), bearer token.
- **Embed batch limit**: 128.

```toml
[[providers]]
name = "voyage"
kind = "voyage"
api_key_env = "VOYAGE_API_KEY"

[[providers.models]]
id = "voyage/voyage-rerank"
upstream_id = "rerank-2"
capabilities = ["rerank"]
```

## mixedbread

- **kind**: `mixedbread` · **capabilities**: rerank (hosted, `mxbai-rerank-*`).
- **Auth**: `api_key_env` (e.g. `MXBAI_API_KEY`), bearer token.
- **base_url**: optional; defaults to `https://api.mixedbread.com/v1`.
- **Schema note**: Mixedbread's endpoint is `POST /v1/reranking` (note the
  path: `reranking`, not `rerank`) and renames the request fields (`input`
  instead of `documents`, `top_k` instead of `top_n`) with results nested under
  `data`; the gateway translates transparently.
- **Usage**: billed in tokens, so the gateway reports an `estimated` token count
  (ADR 003) rather than upstream search units.

```toml
[[providers]]
name = "mixedbread"
kind = "mixedbread"
api_key_env = "MXBAI_API_KEY"

[[providers.models]]
id = "mixedbread/mxbai-rerank"
upstream_id = "mixedbread-ai/mxbai-rerank-large-v1"
capabilities = ["rerank"]
```

## quiver

- **kind**: `quiver` · **capabilities**: image_generation (QuiverAI Arrow
  models, SVG output). See [Image generation](images/generation.md).
- **Auth**: `api_key_env` (e.g. `QUIVERAI_API_KEY`), bearer token. A project
  key, not an organization admin key (those cannot run inference). Team keys
  (BYOK) are accepted.
- **base_url**: optional; defaults to `https://api.quiver.ai/v1`.
- **Schema note**: the gateway calls `POST /v1/svgs/generations` and returns
  each SVG as base64 in `b64_json` with `output_format: "svg"`. A request
  `output_format` other than `svg` is 400 `LM-1001`.
- **Image in, SVG out** (`POST /v1/images/edits`, [Image edits](images/edits.md)):
  without a `prompt`, `POST /v1/svgs/vectorizations` traces the one input
  image into SVG (`auto_crop`, `target_size`, `max_output_tokens`,
  `reasoning_effort`, `attributes` and the sampling fields are forwarded);
  with a `prompt`, `POST /v1/svgs/generations` with the input images as
  `references` (at most 14). No mask.
- **Forwarded fields**: `instructions`, `references`, `temperature`, `top_p`,
  `presence_penalty`, `max_output_tokens`, `reasoning_effort`, `attributes`.
  Other unknown fields (`size`, `quality`, ...) are dropped. Arrow Telos
  rejects the three sampling fields upstream.
- **Usage**: token-priced models report real `usage`; fixed-credit models
  report none, so the gateway returns an `estimated` count (ADR 003).
- **Not served**: streaming, SVG edits (SVG in) and animations.

```toml
[[providers]]
name = "quiver"
kind = "quiver"
api_key_env = "QUIVERAI_API_KEY"

[[providers.models]]
id = "quiver/arrow-2"
upstream_id = "arrow-2"
capabilities = ["image_generation"]
cost_per_1m_input = 4.0
cost_per_1m_output = 20.0
```

## Image generation by provider kind

`POST /v1/images/generations` ([Image generation](images/generation.md),
[ADR 024](adr/024-image-generation-capability.md)) is served by the kinds
below. Declare the model with `capabilities = ["image_generation"]` in the
provider block you already have; no second block is needed. Every kind except
`quiver` and `google` forwards the client body unchanged and only sets `response_format`
so the upstream answers with inline base64.

| `kind` | Upstream call | `response_format` sent | Notes |
|---|---|---|---|
| `openai` | `POST {base_url}/images/generations` | none for `gpt-image-*` (always base64), `b64_json` for the legacy `dall-e-*` | Reports token usage. `output_format` may be `png`, `jpeg` or `webp`. |
| `google` | `POST {base_url}/v1beta/interactions` | n/a | Gemini's native Interactions API (`x-goog-api-key`), one call per image, never stored upstream. Takes `aspect_ratio` (`16:9`, ...) and `image_size` (`1K`, `2K`, `4K`); other fields such as `size` are dropped. Reports token usage. |
| `xai` | `POST {base_url}/images/generations` | `b64_json` | Flat price per image: use `cost_per_image`. No usage. |
| `together` | `POST {base_url}/images/generations` | `base64` | Takes `width` and `height` (or `aspect_ratio` on some models), not `size`. No usage. |
| `openrouter` | `POST {base_url}/images` | none (base64 is the default) | Reports usage. |
| `vllm` | `POST {base_url}/images/generations` | `b64_json` | Any self-hosted OpenAI-compatible server that serves images. |
| `quiver` | `POST {base_url}/svgs/generations` | n/a | SVG only, see [quiver](#quiver). |

Edits (`POST /v1/images/edits`) are served by `openai`, `xai`, `google`,
`vllm` and `quiver`, see [Image edits](images/edits.md#providers).

Not served: `azure`, `vertex_ai`, `bedrock`, `cloudflare`, `deepinfra`,
`fireworks`, `huggingface`. A model that declares `image_generation` on a kind
with no implementation logs a warning at load and answers `400 LM-2002`.

```toml
[[providers]]
name = "openai"
kind = "openai"
api_key_env = "OPENAI_API_KEY"

[[providers.models]]
id = "openai/gpt-image-2.6-flare"
upstream_id = "gpt-image-2.6-flare"
capabilities = ["image_generation"]
cost_per_1m_input = 5.0
cost_per_1m_output = 30.0

[[providers]]
name = "google"
kind = "google"
api_key_env = "GEMINI_API_KEY"

[[providers.models]]
id = "google/nano-banana-2.1"
upstream_id = "gemini-nano-banana-2.1"
capabilities = ["image_generation"]
cost_per_image = 0.0336
```

Prices above are examples: check the vendor's pricing page before use.

## elevenlabs

- **kind**: `elevenlabs` · **capabilities**: speech_to_text (Scribe models).
  See [Speech to text](audio/transcriptions.md).
- **Auth**: `api_key_env` (e.g. `ELEVENLABS_API_KEY`), sent as the
  `xi-api-key` header. Team keys (BYOK) are accepted.
- **base_url**: optional; defaults to `https://api.elevenlabs.io` (no `/v1`:
  the gateway adds it).
- **Schema note**: the gateway calls `POST /v1/speech-to-text`, maps `model`
  to `model_id` and `language` to `language_code`, and returns OpenAI's
  transcription shape. `prompt` is dropped.
- **Forwarded fields**: `diarize`, `num_speakers`, `tag_audio_events`,
  `timestamps_granularity`, `diarization_threshold`, `file_format`, `seed`,
  `keyterms`. Other unknown fields are dropped (`use_multi_channel`,
  `cloud_storage_url` and `webhook` included).
- **Usage**: none reported. The duration is read from the end of the last
  timed word or event, and the tokens are estimated (ADR 003). Price the
  model with `cost_per_minute`.
- **Key check**: `GET /v1/user`.

```toml
[[providers]]
name = "elevenlabs"
kind = "elevenlabs"
api_key_env = "ELEVENLABS_API_KEY"

[[providers.models]]
id = "elevenlabs/scribe"
upstream_id = "scribe_v1"
capabilities = ["speech_to_text"]
modalities = ["audio"]
cost_per_minute = 0.0067
```

## Speech to text by provider kind

`POST /v1/audio/transcriptions` ([Speech to text](audio/transcriptions.md),
[ADR 026](adr/026-speech-to-text-capability.md)) is served by the kinds
below. Declare the model with `capabilities = ["speech_to_text"]` in the
provider block you already have.

| `kind` | Upstream call | Notes |
|---|---|---|
| `openai` | `POST {base_url}/audio/transcriptions` | GPT transcribe models report tokens, `whisper-1` reports seconds. |
| `groq` | `POST {base_url}/audio/transcriptions` | Whisper models. Always asked for `verbose_json`: its `duration` prices the call; tokens estimated. |
| `together` | `POST {base_url}/audio/transcriptions` | Same as `groq`. |
| `deepinfra` | `POST {base_url}/audio/transcriptions` | Same as `groq`. |
| `vllm` | `POST {base_url}/audio/transcriptions` | Same as `groq`, for any self-hosted OpenAI-compatible server that serves transcription. |
| `mistral` | `POST {base_url}/audio/transcriptions` | Voxtral. No `prompt` or `response_format` sent; `verbose_json` asks for segments unless `language` is set. Reports tokens and seconds. |
| `elevenlabs` | `POST {base_url}/v1/speech-to-text` | Scribe, see [elevenlabs](#elevenlabs). |

Not served yet: `azure`, `fireworks` (a separate audio host), `google`,
`vertex_ai`, `bedrock`, `cloudflare`, `huggingface`, `openrouter`. A model
that declares `speech_to_text` on a kind with no implementation logs a
warning at load and answers `400 LM-2002`.

```toml
[[providers]]
name = "groq"
kind = "groq"
api_key_env = "GROQ_API_KEY"

[[providers.models]]
id = "groq/whisper-large-v3-turbo"
upstream_id = "whisper-large-v3-turbo"
capabilities = ["speech_to_text"]
modalities = ["audio"]
cost_per_minute = 0.000667
```

Prices above are examples: check the vendor's pricing page before use.

## azure_document_intelligence

- **kind**: `azure_document_intelligence` · **capabilities**: ocr only
  (Azure AI Document Intelligence). See [OCR](ocr.md#document-services).
- **Auth**: `api_key_env` (e.g. `AZURE_DOCUMENT_INTELLIGENCE_KEY`), sent as
  the `Ocp-Apim-Subscription-Key` header. Team keys (BYOK) are not accepted:
  the key belongs to the operator's own Azure resource, like `azure`.
- **base_url**: **required**, the resource's own endpoint
  (`https://<resource>.cognitiveservices.azure.com`), not a proxy in front of
  it: the poll is followed only on that origin, so a proxy answering with
  another origin fails closed (`502`).
- **api_version**: optional, default `2024-11-30`.
- **upstream_id**: the Azure model id, `prebuilt-read` (plain text) or
  `prebuilt-layout` (Markdown, asked with `outputContentFormat=markdown`).
- **Call**: `POST {base_url}/documentintelligence/documentModels/{model}:analyze?api-version=...&stringIndexType=unicodeCodePoint`
  (plus `pages` as 1-based ranges), body `{"base64Source": ...}` or
  `{"urlSource": ...}`; then `GET` on the `Operation-Location` Azure answers
  with, every `Retry-After` seconds (2 s without one, clamped to 1 to 10 s),
  until `succeeded`; a poll that fails for a passing reason (429, 5xx, a
  transport error) is polled again. The key is sent there only when that URL
  has the endpoint's scheme, host and port.
- **Usage**: pages (the pages returned); tokens estimated.
- **Key check**: `GET {base_url}/documentintelligence/documentModels`.

```toml
[[providers]]
name = "azure-di"
kind = "azure_document_intelligence"
base_url = "https://myres.cognitiveservices.azure.com"
api_key_env = "AZURE_DOCUMENT_INTELLIGENCE_KEY"

[[providers.models]]
id = "azure-di/read"
upstream_id = "prebuilt-read"
capabilities = ["ocr"]
modalities = ["image"]
cost_per_page = 0.0015
```

## textract

- **kind**: `textract` · **capabilities**: ocr only (AWS Textract
  `DetectDocumentText`). See [OCR](ocr.md#aws-textract).
- **Auth**: AWS SigV4 for the service `textract`, with the same credentials
  as `bedrock`: `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` and the optional
  `AWS_SESSION_TOKEN`, re-read per request; `api_key_env`, when set,
  overrides the secret. Team keys (BYOK) are not accepted.
- **base_url**: optional; defaults to `https://textract.{region}.amazonaws.com`.
  The region comes from a `textract.<region>` (or `textract-fips.<region>`)
  host, else `AWS_REGION` / `AWS_DEFAULT_REGION`; none is a load error.
- **upstream_id**: `detect-document-text`, the only value accepted (any other
  is a load error).
- **Call**: `POST /` with `Content-Type: application/x-amz-json-1.1`,
  `X-Amz-Target: Textract.DetectDocumentText` and
  `{"Document": {"Bytes": "<base64>"}}`.
- **Errors**: by the body's `__type` (or `x-amzn-ErrorType`): the document
  classes are `400 LM-1001`, the credential classes keep their auth class
  and the throttling classes are rate limits, even on Textract's HTTP 400.
- **Usage**: `DocumentMetadata.Pages`; tokens estimated.
- **Key check**: none (Textract has no free endpoint): reports whether
  credentials are configured.

```toml
[[providers]]
name = "aws"
kind = "textract"
base_url = "https://textract.eu-west-3.amazonaws.com"

[[providers.models]]
id = "aws/textract"
upstream_id = "detect-document-text"
capabilities = ["ocr"]
modalities = ["image"]
cost_per_page = 0.0015
```

## document_ai

- **kind**: `document_ai` · **capabilities**: ocr only (Google Document AI,
  a processor's `:process`). See [OCR](ocr.md#google-document-ai).
- **Auth**: as `vertex_ai`: `api_key_env` names an env var holding the **full
  service-account key JSON**, exchanged for a cached OAuth2 token (scope
  `cloud-platform`) sent as a `Bearer` header. The private key and the token
  never appear in logs, errors or `Debug`. Team keys (BYOK) are not accepted.
- **upstream_id**: the processor's resource name,
  `projects/{project}/locations/{location}/processors/{processor}`, optionally
  followed by `/processorVersions/{version}`; another shape is a load error.
  Use an OCR processor (Enterprise Document OCR): the gateway reads `text`
  and `pages[].layout`, which other processors (the layout parser, form and
  custom extractors) do not answer. Each page's text is cut out of `text` by
  character position (code points).
- **base_url**: optional host override; defaults to
  `https://{location}-documentai.googleapis.com`, the location taken from the
  `upstream_id`.
- **Call**: `POST {host}/v1/{upstream_id}:process` with
  `{"rawDocument": {"content": "<base64>", "mimeType": "<media type, lowercased>"},
  "fieldMask": "text,pages.pageNumber,pages.dimension,pages.layout"}`, plus
  `processOptions.individualPageSelector.pages` (1-based) for `pages`.
- **Errors**: a 400 `INVALID_ARGUMENT` is `400 LM-1001`; any other 400
  (`FAILED_PRECONDITION`: a processor not enabled or not ready) is
  `502 LM-3003`, not retried; 401/403 are auth, 429 a rate limit, 5xx
  upstream errors.
- **Usage**: the pages returned; tokens estimated.
- **Key check**: mints a fresh OAuth token (nothing processed, nothing
  billed); processor IAM permissions are not verified.

```toml
[[providers]]
name = "docai"
kind = "document_ai"
api_key_env = "GCP_DOCUMENT_AI_CREDENTIALS"

[[providers.models]]
id = "docai/ocr"
upstream_id = "projects/my-project/locations/eu/processors/0123456789abcdef"
capabilities = ["ocr"]
modalities = ["image"]
cost_per_page = 0.0015
```

## OCR by provider kind

`POST /v1/ocr` ([OCR](ocr.md), [ADR 027](adr/027-ocr-capability.md)) is
served by the kinds below. Declare the model with `capabilities = ["ocr"]` in
the provider block you already have.

| `kind` | Upstream call | Takes | Notes |
|---|---|---|---|
| `mistral` | `POST {base_url}/ocr` | PDFs and images, inline or by URL | Native: the request is forwarded as sent and every response field passed through. Reports pages, not tokens: price it with `cost_per_page`. |
| `openai`, `azure`, `anthropic`, `cohere`, `ollama`, `groq`, `together`, `fireworks`, `deepseek`, `openrouter`, `perplexity`, `xai`, `deepinfra`, `huggingface`, `cloudflare`, `vllm` | the kind's chat call | One image, inline or by URL | Chat-backed: the image (an inline one in canonical `data:image/...` form) and the model's `ocr_prompt` in one user message, `ocr_max_tokens` (as `max_completion_tokens` on `openai` and `azure`, `max_tokens` elsewhere), `ocr_temperature` only when set. Billed by the tokens the upstream reports. |
| `google`, `vertex_ai`, `bedrock` | the kind's chat call | One image, inline only | Chat-backed, as above. A remote URL is refused (`LM-2004`): these upstreams take inline image bytes only. |
| `azure_document_intelligence` | `POST {base_url}/documentintelligence/documentModels/{model}:analyze`, then polling | PDFs, Office files and images, inline or by URL | OCR only, see [azure_document_intelligence](#azure_document_intelligence). Reports pages: price it with `cost_per_page`. |
| `document_ai` | `POST https://{location}-documentai.googleapis.com/v1/{processor}:process` | PDFs and images, inline only | OCR only, see [document_ai](#document_ai). Plain text per page. A remote URL is refused (`LM-2004`). |
| `textract` | `POST https://textract.{region}.amazonaws.com/` (`Textract.DetectDocumentText`) | One image or a one-page PDF, inline only | OCR only, see [textract](#textract). Plain text lines. A remote URL is refused (`LM-2004`). |

Chat-backed OCR takes one page image per request: a `document_url` (a PDF)
is refused with `LM-1001` naming the model as image-only. See
[OCR](ocr.md#chat-backed-models). A model that declares `ocr` on a kind with
neither (`tei`, `jina`, `voyage`, `mixedbread`, `pinecone`, `nvidia`,
`quiver`, `elevenlabs`, `typesafe`) logs a
warning at load and answers `400 LM-2002`.

```toml
[[providers.models]]            # under the `mistral` provider
id = "mistral/ocr"
upstream_id = "mistral-ocr-latest"
capabilities = ["ocr"]
modalities = ["image"]
cost_per_page = 0.001

[[providers.models]]            # under an `openai` provider
id = "openai/gpt-4.1-mini"
upstream_id = "gpt-4.1-mini"
capabilities = ["chat", "ocr"]  # chat and OCR from one model
modalities = ["text", "image"]
```

## pinecone

- **kind**: `pinecone` · **capabilities**: rerank (hosted inference).
- **Auth**: `api_key_env` (e.g. `PINECONE_API_KEY`), sent as the `Api-Key`
  header (**not** a bearer token), alongside a pinned `X-Pinecone-API-Version`
  header the inference API requires.
- **base_url**: optional; defaults to `https://api.pinecone.io`.
- **Schema note**: documents are sent as `{ "text": ... }` objects; only the
  default `text` rank field is used (`rank_fields` selection is out of scope for
  v1).
- **Usage**: Pinecone reports `usage.rerank_units`, carried through verbatim as
  the response's `search_units` (not estimated).

```toml
[[providers]]
name = "pinecone"
kind = "pinecone"
api_key_env = "PINECONE_API_KEY"

[[providers.models]]
id = "pinecone/pinecone-rerank"
upstream_id = "pinecone-rerank-v0"
capabilities = ["rerank"]
```

## typesafe

- **kind**: `typesafe` · **capabilities**: decisions (TypeSafe's Jev
  typed-decision models, and any other TypeSafe-format vendor, served on
  `POST /v1/decisions`; see [Decisions](decisions/decisions.md) and
  [ADR 017](adr/017-decisions-capability.md)). Reranking goes through a
  virtual model `remap`
  ([Decision models as rerankers](reranking/reranking.md#decision-models-as-rerankers-jev-perplexity-openai-ollama-cloudflare)).
- **Auth**: `api_key_env` (e.g. `TYPESAFE_API_KEY`), sent as a bearer token.
  Never logged, redacted from `Debug`.
- **base_url**: optional; defaults to `https://api.typesafe.ai`. An override
  is the API root. Without `decisions_path` a trailing `/v1` is tolerated and
  the gateway posts to `{base}/v1/systemone`.
- **`decisions_path`** (optional, `typesafe` only): the upstream path appended
  to `base_url` verbatim. Must start with `/`. Default `/v1/systemone`. This
  and the next field make `typesafe` the generic TypeSafe-format kind.
- **`forward_unknown_fields`** (optional, `typesafe` only, default `true`):
  forward unknown top-level request fields upstream, as TypeSafe accepts them.
  Set `false` for a vendor that rejects them (Perplexity answers 400).
  Setting either field on another `kind` is refused at config load.
- **Schema note**: the request and response are TypeSafe's own, forwarded
  verbatim for a TypeSafe-format client (only `model` is rewritten to the
  `upstream_id`); `state`, question and answer JSON keeps its key order
  byte-for-byte. The question contract is validated at the edge
  (`LM-2011` / `LM-1001`) before any upstream call. An OpenAI-format client is
  translated to this wire format. A `noul` question without `instructions`
  is not sent to a `typesafe` model (Jev requires them): the target is skipped.
- **Models**: `jev-latest` (stable alias), `jev-preview` (preview alias) and
  versioned ids such as `jev-1.13.0`, mapped through `upstream_id`.
- **Errors**: TypeSafe `401` / `422` surface as `LM-3003` (502, not retried,
  upstream body not forwarded); `429` is `LM-3001` honouring `Retry-After`;
  `529 Overloaded` is a retryable 5xx, so retries apply, and a virtual model's
  `provider_error` fallback trigger matches it (not `rate_limited`, which is an
  upstream 429).
- **Cost**: Jev bills input tokens only, $0.042 per 1M (TypeSafe pricing,
  2026-09): set `cost_per_1m_input = 0.042` and no output price.
- **Usage**: upstream `usage.input_tokens` / `output_tokens` when reported;
  otherwise an `estimated` input count over `state` plus every question
  (ADR 003), output 0.
- **Upstream limits** (TypeSafe, 2026-09): 64k tokens of context per request
  (32k for `state` plus the longest question), 250k tokens/s and 1200 RPM,
  dynamic. Not enforced by the gateway.

```toml
[[providers]]
name = "typesafe"
kind = "typesafe"
api_key_env = "TYPESAFE_API_KEY"

[[providers.models]]
id = "typesafe/jev"
upstream_id = "jev-latest"
capabilities = ["decisions"]
cost_per_1m_input = 0.042

# A pinned version for reproducible answers.
[[providers.models]]
id = "typesafe/jev-1.13.0"
upstream_id = "jev-1.13.0"
capabilities = ["decisions"]
cost_per_1m_input = 0.042

# Clients call `jev-1.13.0`; it falls back to the stable alias when the pinned
# version is overloaded (529) or its circuit is open.
[[virtual_models]]
id = "lumen/jev-1.13.0"
capability = "decisions"
strategy = "fallback"
targets = [{ model = "typesafe/jev-1.13.0" }, { model = "typesafe/jev" }]

# Jev as a reranker: plain /v1/rerank, one predicate question per document. A
# `typesafe` model cannot declare `rerank` itself; a virtual model's `remap`
# does the conversion (see docs/virtual-models.md).
[[virtual_models]]
id = "lumen/jev-rerank"
capability = "rerank"
strategy = "single"

[[virtual_models.targets]]
model = "typesafe/jev"
remap = { strategy = "predicate" }
```

### Other TypeSafe-format vendors

Each recipe below is a `typesafe` provider with its own `base_url` and
`decisions_path`. The TypeSafe format is shared, the path is not. LUMEN has
not been tested against these vendors' live APIs: check each vendor's
documentation for the model id and whether it tolerates unknown fields.

```toml
# Liquid d1. Unverified: set forward_unknown_fields = true if Liquid
# accepts unknown fields.
[[providers]]
name = "liquid"
kind = "typesafe"
base_url = "https://api.liquid.ai"
decisions_path = "/decisions/v1/systemone"
forward_unknown_fields = false
api_key_env = "LIQUID_API_KEY"
[[providers.models]]
id = "liquid/liquid-d1"
upstream_id = "d1"
capabilities = ["decisions"]

# Inception Mercury Decide.
[[providers]]
name = "inception"
kind = "typesafe"
base_url = "https://api.inceptionlabs.ai"
decisions_path = "/v1/decisions"
api_key_env = "INCEPTION_API_KEY"
[[providers.models]]
id = "inception/mercury-decide"
upstream_id = "mercury-decide"
capabilities = ["decisions"]

# Self-hosted Kev (kev.serve) on its default path /v1/systemone.
[[providers]]
name = "kev"
kind = "typesafe"
base_url = "http://localhost:8000"
[[providers.models]]
id = "kev/kev"
upstream_id = "kev"
capabilities = ["decisions"]
```

Upstage Solar Decide serves `/v1/systemone`, but its base URL is unconfirmed:
set `base_url` to the host Upstage documents for your account and keep the
default path. The `upstream_id` values above for Inception and Kev
(`mercury-decide`, `kev`) are placeholders: use the model id your vendor
documents. For Inception, Kev and Upstage the `forward_unknown_fields` default
(`true`) is untested.

## Decisions by provider kind

Six kinds serve `decisions`. All use bearer auth except `google` (the
`x-goog-api-key` header) and `ollama` (keyless; a bearer key is sent if one
is configured). Limits are checked before any
upstream call; a target that cannot take the request is skipped (see
[Decisions](decisions/decisions.md#cross-vendor-fallback)).

| `kind` | Endpoint | Image placement | Limits | Price per 1M input (output free) |
|---|---|---|---|---|
| `typesafe` | `{base_url}` (default `https://api.typesafe.ai`) + `decisions_path` (default `/v1/systemone`) | none | a `noul` needs `instructions` | Jev $0.042 |
| `perplexity` | `{base_url}` (default `https://api.perplexity.ai`) + `/v1/decisions` | inside `state` as `image_url` parts | 128 questions; upstream: under 262,144 input tokens, 32 MiB body, 10 RPS per org, 504 after about 60 s | $0.02 |
| `openai` | `{base_url}` (default `https://api.openai.com/v1`) + `/decisions` | OpenAI `input_image` | `choice` needs at least 2 options; at most 128 images | `gpt-6-luna` $0.10 |
| `ollama` | `{base_url}` + `/v1/systemone` (Ollama 0.35+) | top-level `images`, raw base64 | `choice` and `score` take 2 to 26 options or levels; images only on `clef` and `clef-flash` | 0 (local) |
| `cloudflare` | Workers AI `{account root}/ai/run/@cf/cloudflare/{upstream_id}`, with `upstream_id` `clef` or `clef-flash` | top-level `images` | 64 questions, 4 images | Clef $0.24 |
| `google` | `{base_url}` (default `https://generativelanguage.googleapis.com`) + `/v1beta/decisions`, with `upstream_id` `gemini-decision-1` or `gemini-decision-2` | `input` content blocks `{"type": "image", "data", "mime_type"}` | 1,000 questions; `choice` and `score` take 2 to 255 options or levels; every question needs `instructions`; upstream: 262,144 input tokens | $0.10 (both) |

Unknown top-level request fields are forwarded by `typesafe` (unless
`forward_unknown_fields = false`) and stripped by the other kinds; `openai`
sends only `safety_identifier`.

`google` (ADR 028) speaks its own format, close to TypeSafe's: LUMEN sends
`input` (a string, or text and image blocks when there are images), every
question under a positional id (`q0`, `q1`, ...) with its text fields as
strings (structured `instructions` as JSON text, predicate criteria as
`true_description` / `false_description`, an undescribed option as `""`),
and maps Google's `total_input_tokens` to `input_tokens`. Answers come back
under your own question ids. Gemini Decision 1 clamps a `noul` to [0.01,
0.99]; Decision 2 spans [0, 1], so recalibrate thresholds when switching. A
blocked input (Google's `400` with `error.code` `safety`,
`prohibited_content`, `blocklist`, `image_safety` or `content_blocked`) is a
content-filter refusal, `400 LM-2013`, which a virtual model with
`fallback_on = ["content_filter"]` fails over on. An image must be a
`data:<mime>;base64,` URL: a remote `http(s)` image is refused at the edge
(`400 LM-2004`, as for every provider), and a non-base64 `data:` URL, or one
whose media type has parameters, is `400 LM-1001` before any call.
Google's error messages are never logged, only the status and its
`error.code`. Audio, video and PDF
inputs are not reachable through LUMEN.

There is no question-count cap at the gateway
edge: the per-target limits above apply when a target is chosen. Prices are
the published ones as of 2026-10 and only feed `cost_per_1m_input`: set it on
each model, the gateway never fills prices in. A model accepts images only if
it declares `modalities = ["text", "image"]` (the default is `["text"]`).

`perplexity`, `cloudflare` and `google` dispatch per model, so one provider
block can hold chat models and decision models side by side. Status mapping is the
usual one (`429` is `LM-3001` honouring `Retry-After`, `5xx` is retryable
`LM-3003`, upstream bodies never reach the client); see
[Error codes](errors.md). An Ollama server that is not running is
`LM-3004` and falls back like any unavailable upstream.

## nvidia (NIM)

- **kind**: `nvidia` · **capabilities**: rerank (NVIDIA NIM ranking).
- **Auth**: keyless by default (self-hosted NIMs run without a key); supply
  `api_key_env` (e.g. `NVIDIA_API_KEY`) for the hosted API, sent as a bearer
  token.
- **base_url**: **required** - the NIM root (e.g. `http://localhost:8000` or the
  NVIDIA-hosted ranking endpoint root). The gateway posts to `{base}/v1/ranking`.
- **Schema note**: the request nests `query: { text }` and
  `passages: [{ text }]`; there is no `top_n` on the wire, so the gateway
  requests the full ranking and truncates to `top_n` afterwards (as for TEI).
- **Score semantics**: NIM returns a raw **logit**, passed through unchanged as
  `relevance_score`. Scores are unbounded (can be negative) and are only
  comparable *within a single response*; higher is more relevant. No sigmoid is
  applied.
- **Usage**: NIM reports no token usage, so the gateway reports an `estimated`
  token count (ADR 003).

```toml
[[providers]]
name = "nvidia-nim"
kind = "nvidia"
base_url = "http://localhost:8000"
# api_key_env = "NVIDIA_API_KEY"   # only for the hosted API

[[providers.models]]
id = "nvidia-nim/nvidia-rerank"
upstream_id = "nvidia/llama-3.2-nv-rerankqa-1b-v2"
capabilities = ["rerank"]
```

## together (rerank)

The `together` kind (see the OpenAI-compatible section for chat/embed) also
serves **rerank** (LlamaRank) natively through Together's Cohere-shaped
`/rerank` endpoint. One `[[providers]]` entry with `kind = "together"` serves
all three capabilities against the same `base_url` and bearer key. Rerank is
billed in tokens, so the gateway reports an `estimated` token count (ADR 003).

```toml
[[providers]]
name = "together"
kind = "together"
api_key_env = "TOGETHER_API_KEY"

[[providers.models]]
id = "together/llama-rank"
upstream_id = "Salesforce/Llama-Rank-V1"
capabilities = ["rerank"]
```

## tei (self-hosted)

- **kind**: `tei` · **capabilities**: embed, rerank.
- **Auth**: optional. Keyless by default; when `api_key_env` is set, the key
  is sent as a bearer token (for a TEI server started with `--api-key`, or
  one behind an authenticating proxy).
- **base_url**: **required** - points at your Text Embeddings Inference server.
  TEI serves one model per process, so `upstream_id` is ignored by the upstream
  but kept for your own clarity.
- **Embed batch limit**: 32.
- **`dimensions`**: forwarded as `dimensions` on `POST /embed`.

```toml
[[providers]]
name = "tei-local"
kind = "tei"
base_url = "http://localhost:8081"

[[providers.models]]
id = "tei-local/bge-reranker"
upstream_id = "BAAI/bge-reranker-large"
capabilities = ["rerank"]
```

## ollama (self-hosted)

- **kind**: `ollama` · **capabilities**: chat, embed, decisions (Ollama 0.35+,
  on `POST {base_url}/v1/systemone`; `choice` and `score` take 2 to 26 options
  or levels, and only `clef` and `clef-flash` accept images; see
  [Local decision models with Ollama](decisions/decisions.md#local-decision-models-with-ollama)).
- **Auth**: keyless.
- **base_url**: **required** - points at your Ollama server **root** (no
  `/v1`). Embeddings use Ollama's native `POST /api/embed`; chat goes through
  Ollama's OpenAI-compatible endpoint, which lives under `/v1` on the same
  root - the gateway appends the `/v1` itself, so keep `base_url` as the bare
  server root either way.
- **Chat**: served by the shared OpenAI-compatible path - streaming (SSE
  passthrough), cancellation, and token accounting (upstream `usage` when
  Ollama reports it, otherwise a local count marked `estimated`, ADR 003) all
  work exactly as for the `openai` kind.
- **`api_key_env`** (optional): for an Ollama server behind an authenticated
  reverse proxy. The key is sent as a bearer token on chat (`/v1`) and on
  embeddings (`/api/embed`) alike.
- **Embed batch limit**: 512.
- **Tip**: a local model may take a while to load into VRAM on its first call -
  relax `first_token_timeout_ms` / `total_timeout_ms` on the provider block (see
  `config.example.toml`). A self-hosted box on a slow link can also override
  `connect_timeout_ms`; note that doing so gives this provider its own (unpooled)
  HTTP client (ADR 005, 2026-07-15 amendment), whereas the first-token and total
  overrides do not. All three fall back to their global defaults when unset.

```toml
[[providers]]
name = "ollama-local"
kind = "ollama"
base_url = "http://localhost:11434"
first_token_timeout_ms = 60000
total_timeout_ms = 120000
connect_timeout_ms = 10000  # optional: own client, relaxed connect deadline

[[providers.models]]
id = "ollama-local/local-llama"
upstream_id = "llama3.2"
capabilities = ["chat"]

[[providers.models]]
id = "ollama-local/nomic-embed"
upstream_id = "nomic-embed-text"
capabilities = ["embed"]

[[providers.models]]
id = "ollama-local/nimble"
upstream_id = "nimble"
capabilities = ["decisions"]
```

## azure

- **kind**: `azure` · **capabilities**: chat, embed. Reuses the OpenAI JSON
  schema verbatim; only the URL, auth, and routing differ from `openai`.
- **Auth**: `api_key_env`, sent as the `api-key` header (never a bearer token).
- **base_url**: **required** - your Azure resource endpoint, e.g.
  `https://<resource>.openai.azure.com` (no shared public default, every
  resource is operator-specific).
- **api_version**: optional - pins the Azure API version sent as the
  `api-version` query parameter on every request (issue #65). For back-compat
  the older form still works: append `?api-version=YYYY-MM-DD` to `base_url`.
  Precedence: the explicit `api_version` field wins over a `base_url` query
  string, which wins over LUMEN's pinned built-in default (see the `azure`
  module doc comment for the exact value). Any query parameters on `base_url`
  other than `api-version` are ignored when building request URLs.
  `api_version` is for the Azure kinds only (`azure`,
  `azure_document_intelligence`): setting it on any other kind is rejected
  at boot.
- **Deployment routing**: Azure routes by URL path
  (`/openai/deployments/{deployment}/...`), not by the `model` field in the
  body. Set each model's `upstream_id` to the **Azure deployment name** - the
  same `upstream_id` mechanism every other kind uses for aliasing already
  carries it through.
- **Embed batch limit**: 2048 (same array-size ceiling as the OpenAI
  embedding models Azure hosts).

```toml
[[providers]]
name = "azure-openai"
kind = "azure"
api_key_env = "AZURE_OPENAI_API_KEY"
base_url = "https://my-resource.openai.azure.com"
api_version = "2024-10-21"

[[providers.models]]
id = "azure-openai/gpt-4o"
upstream_id = "my-gpt4o-deployment"   # the Azure deployment name
capabilities = ["chat"]

[[providers.models]]
id = "azure-openai/azure-embed"
upstream_id = "my-embedding-deployment"
capabilities = ["embed"]
```

---

## OpenAI-compatible hosts

`groq`, `together`, `fireworks`, `deepseek`, `openrouter`, `perplexity`, `xai`,
`deepinfra` and `huggingface` all work the same way: set the `kind`, point
`api_key_env` at the host's token, and (optionally) override `base_url`. The
built-in default base URL is used otherwise.

```toml
[[providers]]
name = "groq"
kind = "groq"
api_key_env = "GROQ_API_KEY"
[[providers.models]]
id = "groq/fast"
upstream_id = "llama-3.3-70b-versatile"
capabilities = ["chat"]
```

### openrouter

Chat and embeddings, both through OpenRouter's OpenAI-format API
(`/chat/completions` and `/embeddings`). `upstream_id` is OpenRouter's
`vendor/model` id; the embedding catalog is listed at
`https://openrouter.ai/api/v1/embeddings/models`. Token counts come from the
upstream `usage` (OpenRouter's extra `usage.cost` fields are ignored).

```toml
[[providers]]
name = "openrouter"
kind = "openrouter"
api_key_env = "OPENROUTER_API_KEY"
[[providers.models]]
id = "openrouter/titan-embed"
upstream_id = "amazon/titan-embed-text-v2"
capabilities = ["embed"]
```

### huggingface

The OpenAI-compatible **Inference router** (`https://router.huggingface.co/v1`),
distinct from the self-hosted `tei` kind. `api_key_env` holds a Hugging Face
token; `upstream_id` is a routed model id (often `owner/model:provider`).

```toml
[[providers]]
name = "hf"
kind = "huggingface"
api_key_env = "HF_TOKEN"
[[providers.models]]
id = "hf/qwen"
upstream_id = "Qwen/Qwen2.5-72B-Instruct"
capabilities = ["chat"]
```

A **scale-to-zero** Hugging Face endpoint (a dedicated Inference Endpoint
behind this kind, `tei` or `openai`) answers 503 while it wakes up. The
gateway waits out a 503 that says how long (`Retry-After` or the loading
`estimated_time`); for one that does not, give the provider a longer retry
policy (`retry_max_attempts`, `retry_base_ms`, `retry_max_ms`), see
[Resilience: scale-to-zero upstreams](operations/resilience.md#scale-to-zero-upstreams-cold-start).

### cloudflare

Cloudflare **Workers AI**. Chat and embeddings go through its OpenAI-compatible
endpoint; reranking (`bge-reranker-*` models) goes through Workers AI's own
native `POST /ai/run/{model}` endpoint instead, since it is not part of the
OpenAI-compatible surface - one `[[providers]]` entry serves all three
capabilities against the same `base_url`. `base_url` is **required** because
it embeds your account id; `api_key_env` holds a Cloudflare API token.

The native rerank request is `{ query, contexts: [{ text }, ...], top_k }`
(`top_n` is sent as `top_k`); the response is Cloudflare's standard
`{ result: { response: [{ id, score }, ...] }, success, errors }` envelope,
with `id` mapped back onto the original document index. Workers AI reports no
token usage for this model; LUMEN derives a local estimate per ADR 003.

Decisions use the Clef models (`clef`, `clef-flash`) through
`POST {account root}/ai/run/@cf/cloudflare/{upstream_id}` on the same
`base_url`, with at most 64 questions and 4 images per request. HTTP 200 with
`success: false` is `LM-3003`.

```toml
[[providers]]
name = "cf"
kind = "cloudflare"
api_key_env = "CLOUDFLARE_API_TOKEN"
base_url = "https://api.cloudflare.com/client/v4/accounts/YOUR_ACCOUNT_ID/ai/v1"
[[providers.models]]
id = "cf/cf-llama"
upstream_id = "@cf/meta/llama-3.1-8b-instruct"
capabilities = ["chat"]
[[providers.models]]
id = "cf/cf-rerank"
upstream_id = "@cf/baai/bge-reranker-base"
capabilities = ["rerank"]
[[providers.models]]
id = "cf/clef"
upstream_id = "clef"
capabilities = ["decisions"]
modalities = ["text", "image"]
cost_per_1m_input = 0.24
```

### perplexity decisions

The `perplexity` kind also serves Perplexity's decision models
(`pplx-decider-v1.1-27b`, `pplx-decider-v1-27b`) on `POST {base_url}/v1/decisions`,
next to its chat models in the same provider block. Unknown request fields are
stripped (Perplexity answers 400 to them), at most 128 questions, images go in
`state`. A 504 (no answer within about 60 s) is a retryable `LM-3003`; a 413
(body over 32 MiB) is a non-retryable `LM-3003`.

```toml
[[providers]]
name = "perplexity"
kind = "perplexity"
api_key_env = "PERPLEXITY_API_KEY"
[[providers.models]]
id = "perplexity/sonar"
capabilities = ["chat"]
[[providers.models]]
id = "perplexity/pplx-decider"
upstream_id = "pplx-decider-v1.1-27b"
capabilities = ["decisions"]
modalities = ["text", "image"]
cost_per_1m_input = 0.02
```

### vllm

Any self-hosted OpenAI-compatible server (vLLM, llama.cpp `--api`, LM Studio,
SGLang, LocalAI). `base_url` **required**, API key optional. For Ollama,
prefer the native `ollama` kind (chat + embed, see its section above); its
OpenAI-compatible endpoint (`http://localhost:11434/v1`) also works under
this kind, but you lose the native embed path and the `/api/version` health
probe.

```toml
[[providers]]
name = "local"
kind = "vllm"
base_url = "http://localhost:8000/v1"
[[providers.models]]
id = "local/local-llama"
upstream_id = "meta-llama/Llama-3.1-8B-Instruct"
capabilities = ["chat", "embed"]
```

## The `developer` role

OpenAI's `developer` role is its newer name for `system` (Meilisearch chat
sends its system prompt that way). Only the `openai` kind receives it
verbatim; everywhere else it is handled as `system`, in message order with
any `system` messages (ADR 016):

| Kind | What the upstream receives |
|------|----------------------------|
| `openai` (built-in URL or `api.openai.com`) | `developer`, unchanged |
| `anthropic`, `bedrock` | hoisted into the top-level `system` |
| `google`, `vertex_ai` | a `systemInstruction` part |
| `cohere` | an inline `system` message |
| `mistral`, `azure`, `ollama`, every OpenAI-compatible host, and `openai` with any other `base_url` (LiteLLM, llama.cpp, a proxy) | rewritten to `system` in place |

## OpenAI chat extras on translated providers

OpenAI-compatible kinds forward every unmodeled request field verbatim, so
`response_format`, `seed`, `logprobs`, `top_logprobs`, `logit_bias`,
`parallel_tool_calls`, `frequency_penalty` and `presence_penalty` simply work
there. The translated chat kinds rebuild the upstream request field by field,
so each of these is either **mapped** onto a native equivalent or explicitly
**unsupported** (issues #72, #91) - never silently lost:

| Field | `anthropic` | `google` / `vertex_ai` | `bedrock` | `cohere` |
|-----------------------|-------------|------------------------|-----------|----------|
| `response_format` | mapped⁵ | mapped¹ | unsupported | mapped² |
| `seed` | unsupported | mapped (`generationConfig.seed`) | unsupported | mapped |
| `logprobs` | unsupported | unsupported | unsupported | unsupported³ |
| `top_logprobs` | unsupported | unsupported | unsupported | unsupported³ |
| `logit_bias` | unsupported | unsupported | unsupported | unsupported |
| `parallel_tool_calls` | mapped⁴ | unsupported | unsupported | unsupported |
| `frequency_penalty` | unsupported | mapped (`generationConfig.frequencyPenalty`) | unsupported | mapped |
| `presence_penalty` | unsupported | mapped (`generationConfig.presencePenalty`) | unsupported | mapped |
| `reasoning_effort` | unsupported | unsupported | unsupported | unsupported |
| `n` above 1 | unsupported | unsupported | unsupported | unsupported |
| `file`, `input_audio` content parts | unsupported | unsupported | unsupported | unsupported |
| an image outside a plain user or assistant message⁶ | unsupported | unsupported | refused | unsupported |

¹ `{"type": "json_object"}` becomes `generationConfig.responseMimeType:
"application/json"`; `{"type": "json_schema"}` additionally carries
`json_schema.schema` as `generationConfig.responseSchema`, converted to
Gemini's OpenAPI subset: `$ref` is inlined (a recursive one is cut to its
type), `["string", "null"]` and a `null` branch become `nullable`, `oneOf`
becomes `anyOf`, `allOf` is merged, a string `const` becomes a one-value
`enum`, exclusive bounds become inclusive ones, and any other keyword it has
no equivalent for is dropped. A request whose schemas, every
tool and the `response_format` together, grow by more than about 4 MiB once
their references are inlined is refused (400 `LM-1001`). What the client
wrote itself does not count, nor does the first use of a definition, except
for the objects, and lists of objects or lists, it carries as values
(`default`, `example`). Note that `additionalProperties: false` is
therefore **dropped, not enforced**, on Gemini: the model may still emit
extra keys (each strip is logged at `debug` level, naming JSON Schema keywords only).

² Cohere v2 has no separate `json_schema` type: OpenAI's
`{"type": "json_schema", "json_schema": {"schema": ...}}` collapses onto
Cohere's `{"type": "json_object", "json_schema": <schema>}`; `json_object`
and `text` pass through as-is.

³ Cohere v2 does accept a `logprobs` flag upstream, but its response shape is
not translated back to OpenAI's (and `top_logprobs` rides that same response
shape), so the gateway treats both as unsupported rather than returning a
malformed response.

⁴ `parallel_tool_calls: false` becomes Anthropic's
`tool_choice.disable_parallel_tool_use: true` (defaulting the choice to
`auto` when the request carries tools but no explicit `tool_choice`);
`true` is the default on both sides and needs no wire field.

⁵ `{"type": "json_schema", "json_schema": {"schema": ...}}` becomes
Anthropic structured outputs, `output_config: {"format": {"type":
"json_schema", "schema": ...}}`, on both the streaming and non-streaming
paths. The schema is adapted to what structured outputs accept: every object
gets `additionalProperties: false`, numeric and length constraints
(`minimum`, `maximum`, `exclusiveMinimum`, `exclusiveMaximum`, `multipleOf`,
`minLength`, `maxLength`, `maxItems`, and `minItems` above 1) are dropped,
and `oneOf` becomes `anyOf`. `{"type": "text"}` is the default and sends
nothing. `{"type": "json_object"}` (schema-less JSON mode) and a
`json_schema` without a `schema` have no equivalent and stay unsupported,
as does a schema with a free-form object or map (an object with no
`properties` whose `additionalProperties` is not `false`), since closing it
would only allow `{}`. A schema feature Anthropic rejects that the gateway
does not adapt (a recursive `$ref`, for example) comes back as an upstream
400, reported as `502` `LM-3003`.

⁶ An image in a system message, a tool result or an assistant message with
`tool_calls` is sent as text only. Cohere takes images in user messages only.
Bedrock refuses these images whatever `strict` says.

What happens to an **unsupported** field depends on the provider's `strict`
flag (the same switch Ollama uses for embeddings `dimensions`, issue #25):

- `strict = false` (default): the field is dropped and a `debug`-level log
  line names the provider and field.
- `strict = true`: the request is rejected before any upstream call with an
  honest 400 (`LM-1001`) naming the field and provider - never a misleading
  5xx.

```toml
[[providers]]
name = "anthropic"
kind = "anthropic"
api_key_env = "ANTHROPIC_API_KEY"
strict = true   # reject response_format/seed/logprobs instead of dropping
```

An unrecognised `response_format` **shape** (an unknown `type` value) is
dropped with a debug log on the mapping providers, matching how unknown
`tool_choice` shapes are handled: dropped, not guessed.

More translations sit outside the table:

- **`finish_reason`** is always one of OpenAI's values on these kinds. A
  refusal (Claude `refusal`, Gemini `SPII`, `LANGUAGE` and image safety
  reasons) is `content_filter`, a full context window is `length`, and an
  unknown upstream reason is `stop` with a `debug` log. A generation the
  provider reports as failed (Cohere `ERROR` and `TIMEOUT`, Claude
  `schema_enforcement_failed`, a malformed Gemini function call with nothing
  else in the answer) is a retryable upstream error.

- **`top_p` on `anthropic`**: dropped whenever `temperature` is also set,
  whatever `strict` says. Claude accepts only one of the two, and
  `temperature` wins.
- **Gemini thought signatures** (`google` / `vertex_ai`): a tool call's
  `thoughtSignature` is carried as
  `tool_calls[].extra_content.google.thought_signature` and replayed when
  the client sends the assistant message back. Thinking tokens are counted
  in `completion_tokens` and reported in
  `completion_tokens_details.reasoning_tokens`.

## Vision (image input)

`POST /v1/chat/completions` accepts OpenAI's content-parts message shape, so a
user message can carry text and image parts in one array:

```json
{
  "model": "openai/gpt-4o",
  "messages": [{
    "role": "user",
    "content": [
      { "type": "text", "text": "What is this?" },
      { "type": "image_url", "image_url": { "url": "data:image/png;base64,iVBORw0KG..." } }
    ]
  }]
}
```

`image_url.url` is either a `data:<media-type>;base64,<payload>` URI (inline
bytes) or a remote `http(s)` URL.

**Per-model opt-in.** A model only accepts image parts once its config
declares the `image` modality (default is `["text"]`):

```toml
[[providers.models]]
id = "openai/gpt-4o"
capabilities = ["chat"]
modalities = ["text", "image"]   # opts this model into vision
```

`GET /v1/models` reflects this back as `"modalities": ["text","image"]` per
model. Sending an image part to a model whose `modalities` lack `"image"` is
rejected with `LM-2003` (400, see `docs/errors.md`) before any upstream call.

That check is on the model the request resolves to first. Fallback targets
of a virtual model that do not declare `image` are skipped for a request
carrying an image: a fail-over never sends image content to a text-only
model, and the request goes on to the next target that can take it. Declare
`modalities = ["text", "image"]` on every fallback meant to serve vision
traffic.

**Which kinds support it:**

| Provider family | `data:` (inline base64) | `http(s)` URL |
|---|---|---|
| OpenAI-family (`openai` + the OpenAI-compatible kinds) and `vllm` | forwarded verbatim | forwarded verbatim |
| `azure` | forwarded verbatim (OpenAI wire schema) | forwarded verbatim |
| `anthropic` | translated to a `base64` image source block | translated to a `url` image source block (Anthropic fetches it) |
| `cohere` | translated to a v2 `image_url` content block (`data:` URI forwarded inline) | translated to a v2 `image_url` content block (Cohere fetches it) |
| `google` (Gemini) | translated to `inline_data` | rejected - `LM-2004` |
| `vertex_ai` | translated to `inline_data` (same as `google`) | rejected - `LM-2004` |
| `bedrock` | translated to a Converse image block (`png`/`jpeg`/`gif`/`webp`) | rejected - `LM-2004` |

**Never-fetch rule.** LUMEN never dereferences a user-supplied image URL
itself - doing so would be an SSRF vector (the gateway could be aimed at
internal addresses) and would violate the streaming/latency pillar. A remote
`http(s)` `image_url` is only ever forwarded to a provider that fetches it
itself (OpenAI, Anthropic); Gemini's `inline_data` field takes only inline
bytes, so a remote URL routed to Gemini is rejected with `LM-2004` (400)
instead of the gateway silently fetching it on the caller's behalf.

The `LM-2004` pre-flight check judges the **primary**: the provider of the
model the request resolves to first. Fallback targets follow the same rule as
for the `image` modality above: a target whose provider cannot fetch a remote
URL (`google`, `vertex_ai`, `bedrock`) is skipped for a request carrying one.
With an OpenAI primary and a Gemini fallback, a request with a remote image
URL is served by OpenAI or, if OpenAI fails, goes on to the next target that
takes URLs; when none is left it ends with the primary's own error, never
with an `LM-2004` raised by a fail-over. Send inline `data:` URIs when a
Gemini, Vertex or Bedrock fallback is meant to cover vision traffic.

**Provider-native image sources (issue #12).** Two provider-native reference
forms are recognised in the `image_url.url` field, for callers whose images
are already uploaded to the provider:

| Reference form in `url` | Translated for | Becomes |
|---|---|---|
| `anthropic-file:<file_id>` | `anthropic` | `source: {type: "file", file_id}` (Anthropic Files API) |
| `https://generativelanguage.googleapis.com/...` (Gemini Files API URI) | `google` | `fileData.fileUri` |
| `gs://bucket/object` (Cloud Storage URI) | `google` | `fileData.fileUri` |

A provider-native reference routed to a model whose **primary** provider is
not the reference's own provider is rejected pre-flight with `LM-2008` (400) -
an honest client error instead of a confusing upstream failure. A Gemini
Files API URI is also an `https://` URL, but it is exempt from the `LM-2004`
remote-URL check: it is not a URL the provider would have to fetch, and its
routing verdict belongs to the `LM-2008` check. Fallback targets on another
provider are skipped for a request carrying such a reference (an
`anthropic-file:` id only fails over to `anthropic` targets, a Gemini file URI
only to `google` ones), so the reference is never forwarded to a provider
that would read it as a plain image URL.

> **`gs://` caveat.** The gateway forwards a `gs://` URI to Gemini verbatim,
> but the Gemini **Developer API** (`generativelanguage.googleapis.com`, the
> default `base_url` of the `google` kind) documents `fileData.fileUri` for
> its own Files API URIs; Cloud Storage `gs://` URIs are a **Vertex AI**
> capability. Against the default endpoint a `gs://` reference is passed
> through and will be rejected *by the upstream* (surfacing as an upstream
> error naming `google`). It is still parsed and forwarded because the
> reference form is Gemini-native (mismatch routing stays an honest
> `LM-2008`), `base_url` may point at a Vertex-compatible gateway, and the
> upstream - never the gateway - is the authority on which URI forms it
> accepts. Upload via the Gemini Files API and pass the returned URI when
> targeting the Developer API.

For the mime type of a `fileData` part: it is included only when it can be
confidently inferred from the URI's file extension (`.png`, `.jpg`, ...);
otherwise it is omitted rather than guessed. Files API URIs carry no
extension, and Gemini already knows the mime type recorded at upload time.

**Accounting.** Upstream-reported `usage` is authoritative and already folds in
image tokens. When an upstream reports no usage at all, the local estimation
fallback counts each image content part with a flat per-image heuristic (85
tokens at `"detail": "low"`, 765 tokens otherwise) rather than counting it as
zero, and the response is still flagged `"estimated": true` - see the
[ADR 003 addendum](adr/003-token-accounting.md#addendum-m8--vision--image-input).

## Fallbacks across providers

A [virtual model](virtual-models.md) with the `fallback` strategy backs one
model with others when its provider exhausts retries or its circuit is open
(or on any other trigger you list in `fallback_on`). Each target must exist and
serve the virtual model's capability (validated at boot and on every reload),
which lets you survive a single-vendor outage by spanning providers:

```toml
[[providers.models]]
id = "openai/gpt-4o"
upstream_id = "gpt-4o"
capabilities = ["chat"]

[[virtual_models]]
id = "lumen/gpt-4o"
capability = "chat"
strategy = "fallback"
targets = [{ model = "openai/gpt-4o" }, { model = "anthropic/claude-sonnet-4-5" }]   # different vendor, same capability
```

See [`docs/adr/005-resilience-execution.md`](adr/005-resilience-execution.md)
for the resolution and circuit-breaker details, and `config.example.toml` for a
fully worked multi-provider setup including a three-vendor rerank fallback chain.

## Team provider keys (BYOK)

On the hosted gateway a budget group (one Lab account) can bring its own API
keys for a provider ([ADR 018](adr/018-team-provider-keys-and-bandwidth.md)).
Only kinds that take a plain API key on the vendor URL are eligible: openai,
anthropic, mistral, cohere, jina, voyage, groq, together, fireworks, deepseek,
openrouter, perplexity, xai, deepinfra, google (the Gemini API key). Azure,
Bedrock, Vertex AI, self-hosted and keyless kinds are not.

- A group holds up to 10 keys per provider, managed under
  `/admin/groups/{id}/byok` (keys are sealed at rest and only `label`, `last4`
  and status are ever returned).
- Keys are used round-robin, requests in flight together included. A key that
  cannot serve is benched as narrowly as the cause, and the next one is tried:
  - a 429 benches it for the model asked for, during the provider's
    `Retry-After` (at most 60 s; 30 s when there is none);
  - a 401 (rejected) benches it for every model during 10 minutes;
  - a 402 or 403 (refused) benches it for the model during 10 minutes, once
    another key served the same request. When every key refuses it, the
    request itself is the likely cause and no key is benched.

  A 401, 402 or 403 marks the key `failing`. In Lab mode the change to failing, and back to working, is
  reported to the Lab as `provider_key.status_changed`
  ([Lab integration](operations/lab-integration.md#alerts)). A stored key that
  cannot be decrypted is `failing` too and is never used: delete it and add it
  again.
- When no team key is usable, the request goes to the platform's key only if
  the provider's `fallback` is on (default off); otherwise it fails with
  `LM-3021` (429) without calling upstream. With fallback off, later links of
  a fallback chain that have no team pool also refuse, so a chain never
  reaches the platform's keys.
- Team-served requests carry no token cost; the gateway bills bandwidth
  instead (request plus response bytes, only when an upstream call was sent).
- With the fallback off, a request reserves no token cost. With it on, the
  platform's cost is reserved, since the platform's key may serve, and settles
  at 0 when a team key did
  ([What a request reserves](operations/keys-budgets.md#what-a-request-reserves)).
- A link served from a group's team keys has its own circuit breaker, keyed
  by (provider, model, group): platform-key failures (say a run of 429s on
  the platform key) never stop a team served on its own keys, and a team's
  failing keys never open the breaker for platform traffic. The
  `lumen_circuit_state` gauge reports platform breakers only.
- When an earlier link of a chain failed upstream and a later link is refused
  because the fallback is off, the client gets the earlier error, not
  `LM-3021`.

## Platform provider key pools

The platform's own keys (Meilisearch's, on the hosted gateway) can also be a
pool per provider ([ADR 019](adr/019-platform-provider-key-pools.md)), managed
under `/admin/platform-keys` (platform-only: master key, no
`X-Lumen-Account-Ref`). The same kinds are eligible as for team keys.

- A provider holds up to 20 platform keys, each with a label and an
  `enabled` flag. Keys are sealed at rest; only `label`, `last4`, `enabled`
  and status are ever returned.
- Wherever the platform key served a request before (no team pool, or a team
  pool with the fallback on and no usable team key), the pool's enabled keys
  are tried round-robin with the team-key rules above. A pool of one key is
  not benched by a 429 without `Retry-After`: the request is retried with
  backoff, as on a configured key.
- A provider with at least one platform key, enabled or not, has a pool, and
  its configured key (`api_key_env` or `PUT /admin/provider-keys/{name}`) is
  then ignored. When no pool key is usable, the request ends with the cause:
  `LM-3001` (429) with the wait until the first key is free when at least one
  only waits for a rate limit, else `LM-3003` (502) with the status the
  provider refused the keys with. Neither counts against the circuit breaker
  when no call was made. When every key is disabled,
  it fails `LM-3022` (503) without calling upstream. When none of the enabled
  keys can be decrypted (another `LUMEN_MASTER_KEY` sealed them), it fails
  `LM-5002` (500).
- Only once the provider's last platform key is deleted does its configured
  key serve again.
- A team whose fallback is off never reaches the platform pool, directly or
  through a fallback chain (`LM-3021`, as above).
- Pool-served requests are platform requests: tokens are billed and the
  platform circuit breaker applies.
