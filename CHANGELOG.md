# Changelog

All notable changes to LUMEN are documented here. The format is based on
[Keep a Changelog](https://keepachangelog.com/en/1.0.0/) and the project follows
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.17.2] - 2026-12-30

### Fixed

- Route non-streaming text chats with functions on OpenAI GPT-6.3 Astra and GPT-6.2 Sol through stateless Responses. The gateway still accepts Chat Completions messages. Keep the full assistant message for subsequent tool turns.

## [0.17.1] - 2026-12-22

First published release of the 0.17 line: 0.17.0 was tagged but never
published, so everything listed under 0.17.0 below ships here. Read its upgrade
notes when coming from 0.16.

### Changed

- Release binaries may be up to 35 MB (was 25 MB). The x86_64 one is now about
  31 MB: image rescaling brings the image decoders, and unwinding on panic adds
  code throughout. CI checks the size on every pull request.

## [0.17.0] - 2026-12-22

### Added

- **Image rescaling** (ADR 031), off by default. With
  `[image_rescale] enabled = true`, inline JPEG, PNG and WebP images larger
  than a model's new `image_max_side` (longest side in pixels) are shrunk
  before they are sent, on chat, embeddings, decisions and image edits. A
  request chooses with the header `x-lumen-image-max-side: <pixels>` or
  `off`, which is also how OCR uses it. An image that cannot be rescaled is
  sent as received. Estimates, budgets and quotas then follow the size of the
  image sent. New metrics `lumen_image_rescale_total{outcome}` and
  `lumen_image_rescale_bytes_total{direction}`. See
  [Image rescaling](docs/images/rescaling.md).
- `cost_per_1m_decision_output` on a model: USD per million output tokens of
  `/v1/decisions` calls, for a vendor that bills them.
- `cost_per_1m_image_input` on a model: USD per million image tokens in an
  image call's input (the images of an edit). Unset, they cost
  `cost_per_1m_input` as before. The response's `usage` now carries the
  upstream's `input_tokens_details`; without a usable count in it, the image
  part is estimated.
- `cost_per_image_by_size` on a model: USD per generated image by requested
  size, used by the budget reservation and the settled cost. Once set, a size
  it does not list is refused with `LM-1001`. Only a size the provider sends
  upstream counts (`image_size` on `google`), and `auto` names none.

### Changed

- Release builds unwind on panic so that a fault in an image decoder stays
  within its image. Any other panic still stops the process as before.
- **Request limits.** Each is refused with `400 LM-1001` before any upstream
  call:
  - on every route, a JSON body of more than 100,000 objects and arrays or
    1,000,000 values (checked before it is parsed). On Anthropic, Bedrock,
    Gemini and Vertex AI the JSON inside tool call arguments counts with it,
    and so do the tool results sent as objects to Gemini and Vertex AI;
  - `/v1/embeddings`: more than 2048 inputs (new
    `server.max_embedding_inputs`) or a `user` over 4096 bytes. A client that
    sends longer lists must split them, or the operator raise the setting;
  - `/v1/rerank`: more than 10,000 `documents`, more than 64 `rank_fields` or
    a field named twice, and through a decision model a query that fills an
    upstream call by itself;
  - `/v1/images/edits`: more than 1 MiB of JSON in the text parts of a form;
  - a key or group `name` over 255 characters. An existing longer name is
    kept until it is written again.
- A virtual model id over 255 characters is refused at config load and on
  writes.
- Remote images fetched for one embeddings request are limited to 20 MiB
  together (new `[image_fetch] max_total_bytes`, never below `max_bytes`), on
  top of the limit per image; over it is `LM-2006`.
- `GET /admin/config/virtual_models/{id}/plan` expands a virtual model that
  is reached several times once; its other targets carry `"repeated": true`
  instead of `plan`.
- **Key and group bodies refuse unknown fields.** A create, patch or grant of a
  key or a group with a field Lumen does not know is `400 LM-1001` instead of
  succeeding without it. Upgrade note: a client that sends extra fields must
  stop.
- A path called with a method it does not take answers `405 LM-1005` (new
  code) in the usual error envelope, with the `Allow` header.
- `POST /admin/groups` for a project that already has a live project group
  answers `200` with that group, unchanged, when `parent_id`, `project_ref`
  and `name` are the same and `budget_max` is absent or equal to the group's
  current one, so a create whose answer was lost can be sent again. Any other
  create for that project stays `400 LM-1001`.
- `x-request-id` is kept only when it is 1 to 128 characters of
  `[A-Za-z0-9._-]`; anything else is replaced with a generated id.
- **Team keys fail closed at boot.** A stored team or platform key that cannot
  be decrypted (sealed with another master key) keeps its place in its pool and
  serves nothing, so its team is not served on the platform's key unless it
  turned the fallback on; the log names the key's id and the admin API lists it
  as `failing`. A provider none of whose platform keys can be decrypted answers
  `500 LM-5002` (new code), not a rate limit, and its chains move on. If the key
  tables cannot be read at all, the gateway refuses to start.
- `PUT /admin/provider-keys/{name}` refuses, with `400 LM-1001`, a key the
  provider's kind cannot use (service-account credentials that do not parse),
  and config writes are validated with the stored keys a restart would use.
- Migration 0024 adds an index on `usage_log (group_id, ts)`: account and
  project usage reports read only their time window. It is built at the first
  boot, in time proportional to the usage log.
- **Decision output is free** unless the model sets
  `cost_per_1m_decision_output`: a model serving both chat and decisions no
  longer applies its `cost_per_1m_output` to decisions. The output tokens are
  still recorded.
- Virtual models: an override that sets `max_tokens` or
  `max_completion_tokens` replaces the client's value under either name,
  instead of sending both to an OpenAI-compatible provider.
- **A call that was sent and not answered is charged**
  ([ADR 030](docs/adr/030-settling-unfinished-calls.md)). When the gateway
  timed out, the client left or the gateway stopped, a call made on a platform
  key is settled at an estimate marked `estimated`: the input, plus only the
  output already seen, never the output reserved; for models priced per image,
  page, second of audio or search unit, the units asked for. A call the
  provider refused, or whose connection failed, still costs nothing, and so
  does any call on a team's own key. A call abandoned while its connection is
  being set up counts as sent. Such a call has its own `usage_log` row (`504`
  or `499`), so a request that timed out and fell back can have two rows.
- A call that ran into the first-token or read timeout is not sent again to the
  same target, whether it streams or not. Fallback targets are still tried, and
  a connection that failed or timed out is still retried.
- The local input estimate of a chat request, used for admission and when the
  provider reports no usage, now counts tool definitions and earlier tool
  calls. **Upgrade note:** it is also what the `input_tokens` condition of a
  `switch` virtual model compares, so a request with large tools can match a
  higher threshold than before, and go to another model. Check the thresholds of
  rules that serve requests with tools.
- At the end of the 30 s shutdown drain, the requests still running are closed
  and settled before the final accounting write. A clean stop can take up to
  8 s after the drain, 38 s in all: set the supervisor's stop timeout to 45 s
  (it was documented as 40).
- **Provider key pools bench a key only for what it was refused**
  ([ADR 019](docs/adr/019-platform-provider-key-pools.md), team and platform
  pools). A 429 sets the key aside for the model asked for, during the
  provider's `Retry-After` (at most 60 s; 30 s when there is none); a 402 or
  403 for that model during 10 minutes, once another key served the same
  request; only a 401 for every model.
- When no key of a platform pool can serve, the answer names the cause:
  `LM-3001` (429) with a `Retry-After` that tells when a key is free, or
  `LM-3003` (502) with the provider's status when the keys were refused.
  Answers given without calling the provider no longer count against its
  circuit breaker.
- **A request reserves what it may really cost**
  ([What a request reserves](docs/operations/keys-budgets.md#what-a-request-reserves)):
  the dearest target of a virtual model instead of the first one; for chat, the
  output of each of the `n` completions; for images, the price of the requested
  size, the image input price, and the input once per upstream call; for
  decisions, an output estimate when the model prices it. A team pool with the
  platform fallback on now reserves the platform's price (settled at $0 when a
  team key serves), so a group without budget left gets `402 LM-4001` there;
  with the fallback off its own keys still cost it nothing.
- Chat requests with `n` outside 1 to 128 are refused with `400 LM-1001`.
- **OCR of a document sent as a URL without `pages`** reserves 50 pages of
  budget (new `server.ocr_remote_document_pages`) instead of one, and settles
  at the pages really processed. A key with less budget left than that is
  refused: name the `pages`, or lower the setting ([OCR](docs/ocr.md)).
- `/v1/ocr` refuses an inline `image_url` that does not hold an image with
  `400 LM-1001` for every provider, not only for chat-backed models.
- An image request reserves at least 8192 output tokens per image, unless its
  `max_output_tokens` is lower and the provider is known to stop there
  (QuiverAI).
- A request estimated at more tokens than its key's whole `tpm_limit` is a
  `400 LM-1001` giving the estimate and the limit, instead of a
  `429 LM-4003` with a `Retry-After`: waiting could not help.
- The usage log keeps at most 60 refused requests (`402`, `429`) per key and
  minute; the rest are counted in the new
  `lumen_usage_refusals_unlogged_total` metric, so served requests always have
  room in the log.

### Fixed

- An admin write runs to its end when the client disconnects, so the running
  gateway always matches what was stored. Deleting a key or a team key again
  also evicts it if it was still live.
- Team and platform key changes, and the fallback switch, are live before the
  call answers, and apply even while the config document is invalid. They
  cannot be undone by a reload in progress, nor land in a group that was
  deleted meanwhile (`404`).
- Two writes that disable the same key at once send one `key.disabled` event,
  and concurrent `/admin/webhooks` writes always end on the stored settings.
- `total_timeout_ms` and the global `connect_timeout_ms` above their boot value
  are honoured after a reload, and a provider's longer `total_timeout_ms` is no
  longer cut at the global one.
- A config file that cannot be watched no longer turns off reloads by `SIGHUP`
  and by admin writes, and a config reached through a symlink (a Kubernetes
  ConfigMap) reloads when the link or its target changes.
- A blank `api_key_env` variable counts as unset, so the stored key is used.
- `accurate` token counting handles very long runs of the same kind of
  character, whitespace included, in linear time.
- Upstream error messages in the logs leave out signed URLs, and webhook log
  lines name only the receiver's scheme, host and port.
- An embeddings request refused while fetching its images is counted in the
  metrics and the usage log like any other failure.
- Multipart `/v1/images/edits`: the API's string fields (`prompt`, `user`,
  `size`...) are forwarded exactly as sent.
- Docs: the statuses of the admin routes in `openapi.yaml`, what a usage row's
  `cost` leaves out, how to end a scheduled usage export, what
  `--check-config` does not cover in db mode, and the event units and lease
  formula of the Lab integration.
- A crash or a forced stop no longer leaves the estimates of in-flight
  requests in the stored budget of a key or a group: only settled spend is
  written to the database ([ADR 030](docs/adr/030-settling-unfinished-calls.md)).
- Requests still running when the shutdown drain ends, and answers whose
  tokens are still being recounted by the accurate tokenizer, are recorded in
  budgets, usage events and `usage_log`.
- When a split request (embedding batches, a rerank over several decision
  calls, several images) fails part way, the calls that completed are charged
  at their reported usage and the ones still in flight at their estimate. A
  provider that could not be reached costs nothing. A refused or filtered OCR
  page, image or rerank whose reply reports the tokens it was billed is charged
  at that usage too, and so is a chat generation the provider reports as failed,
  on each attempt (its cached tokens at their own price), and so is an embeddings reply that holds the wrong number
  of vectors.
- A chat stream that ends without a usage report counts all the output seen
  (content, reasoning, refusals, tool calls) by the length of its text, parts
  of a content list included, and uses the prompt usage the provider reported at
  the start of the stream.
- A chat reply made of tool calls or reasoning, from a provider that reports
  no usage, no longer counts zero output tokens.
- Memory use of split embedding requests and of reranking through a decision
  model no longer grows with the number of upstream calls: each call is built
  when it is sent.
- Resolving a virtual model whose nested targets are all skipped no longer
  walks a shared child once per path.
- JSON objects keep the key order the client sent, end to end: a structured
  output or tool schema reaches every provider with its `properties` in the
  order they were written, which models follow when they generate.
- Gemini and Vertex AI: full JSON Schema works in structured outputs and tool
  parameters. `$ref`, `const`, `["string", "null"]`, `oneOf`, `allOf` and
  exclusive bounds are rewritten for Gemini's schema type, and keywords it has
  no equivalent for are dropped. A request whose schemas (every tool and
  the response format together) grow by more than about 4 MiB once their
  references are resolved is refused with `LM-1001`.
- Anthropic, Gemini, Vertex AI, Cohere and Bedrock: with `strict = true`, a
  request is refused with `LM-1001` when it carries something the provider
  cannot take: a `file` or `input_audio` content part, an image in a message
  sent as text only (a tool result, for example), `reasoning_effort`, or
  `n > 1`. Without `strict` these are still dropped, now with a `debug` log
  that names the kind of content, never the content.
- Vertex AI: the `global` location and the `us` and `eu` multi-regions reach
  their own endpoints, and a location that is not a region name is a
  configuration error.
- Gemini and Vertex AI: tokens read from the provider's cache are reported in
  `prompt_tokens_details.cached_tokens` and priced at
  `cost_per_1m_cached_input` when the model sets it.
- `finish_reason` is always one of OpenAI's values on Anthropic, Gemini,
  Vertex AI, Cohere and Bedrock: refusals are `content_filter`, a full context
  window is `length`, and a tool call cut by the token limit is `length`. A
  generation the provider reports as failed is a retryable upstream error, so
  retries and fallbacks run. Once a stream has begun it ends with the error
  frame, after a usage chunk when the provider reported the tokens used: they
  are what is settled. OpenAI-compatible providers do the same.
- Gemini and Vertex AI: an error sent inside a stream is returned as the
  upstream error it is, and before any chunk when the stream opens on it.
- Gemini, Vertex AI and Cohere answers carry a real `created` time, and Gemini
  ones a non-empty `id`, the same on every chunk of a stream.
- ElevenLabs transcriptions are measured by the audio length ElevenLabs
  reports (`audio_duration_secs`), silence included, with or without word
  timings. The end of the last word is used only when there is no length.
- Anthropic: `temperature` and `top_p` are no longer sent to the Claude models
  that take neither (version 4.7 and later), and a `temperature` above 1 is
  sent as 1. With `strict = true` such a value is refused with `LM-1001`.
- Bedrock: an empty tool result or message no longer makes the request fail,
  and `tool_choice: "none"` is honoured. Once the history holds a tool call it
  cannot be: the request is then refused with `LM-1001` when `strict = true`.
- Image fetching and webhooks: benchmarking (`198.18.0.0/15`), site-local
  (`fec0::/10`) and IPv6 documentation addresses are treated as non-public. An
  image URL whose host is an IPv6 address is fetched, or refused with
  `LM-2006` when the address is not public.
- Decisions: a choice whose probability the upstream did not send is returned
  with an empty `probabilities` and no `confidence`, not with zeros.
- Streaming from OpenAI-compatible providers, Azure and Mistral: a stream that
  opens on an `error` event, or that holds only comments, is retried or served
  by a fallback, as any failure before the first content. An `error` event
  later in the stream ends it with the gateway's own error frame; an empty
  `error` (`null`, `false`, `""` or `{}`) is none. `[DONE]` is forwarded as
  soon as it is complete, with or without a line feed. An upstream
  that sends only comments for longer than `first_token_timeout_ms` now times
  out.
- Requests in flight together are spread over the keys of a pool.
- A pool of one platform key retries a rate-limited call with backoff, as a
  configured key does.
- The duration of a WAV file is computed from its sample rate, channels and
  sample size, the values a decoder reads; a WAV holding a compressed codec is
  timed by its size.
- A rerank served by a decision model through a `remap` reserves the tokens of
  the template's questions, and uses them as the estimate when the upstream
  reports no count.
- A chat stream whose upstream goes silent after it started ends with an
  `LM-3005` error frame after five minutes without a byte (new
  `server.stream_idle_timeout_ms`). Thinking and keepalive events that are not
  forwarded count as bytes.
- Costs under one micro-USD add up: a key carries the fraction over to its next
  request instead of rounding each request on its own, so spend, budgets and
  usage events follow the real cost of many small requests.

## [0.16.0] - 2026-12-17

### Added

- **Project groups** ([ADR 029](docs/adr/029-project-groups.md)): budget
  groups nest three levels deep, so a Lab team's lease can hold one
  **project group** per project (`project_ref`, a UUID stored lowercase,
  set at creation on a direct child of a top-level group with an
  `account_ref`, one per project, never changed) with the project's **pools** under it. Pools inherit the
  `account_ref` and the `project_ref`. A key in a pool is admitted against
  its own budget, the pool, the project group and the lease; a refusal at
  any level unwinds every reservation, and the middle level refuses with
  `LM-4001` "budget exceeded for this key's project group". Settle, refunds
  and bandwidth (at the lease's rate) reach every level. A pool whose
  project group is missing, or a deeper chain, fails closed (`LM-5001`).
  Admission of a key three levels deep costs about 40 ns (admit plus
  settle) against 29 ns two levels deep, which is unchanged.
- **`X-Lumen-Project-Ref`**: next to `X-Lumen-Account-Ref`, it scopes the
  admin surface to one project (keys, groups, usage report and export,
  team provider keys, virtual models). Another project's ids are the
  unknown-id 404; a group created without `parent_id` lands under the
  project group; the project group itself is read-only to its project
  (`403 LM-4005` on its `PATCH`, `DELETE` and grant). Alone, or not a UUID,
  it is `400 LM-1001`. `GET /admin/groups` takes `?project_ref=` (a UUID,
  else `400 LM-1001`).
- A project's keys use the **team provider keys** of their project group,
  never the lease's, and their project's **own virtual models**, never the
  account-wide ones. A project's virtual models need its live project group
  (`404 LM-1003` otherwise) and are dropped with it. Lab budget alerts cover project groups and pools.
- `usage.recorded`, `budget.threshold` and `budget.exhausted` events name
  the project in a top-level `project_id` for a key, project group or pool
  of a project; `account_id` stays the lease's account. The vendored Lab
  events schema follows the Lab's, which lists `project_id`.
- **Google Gemini decision models** (ADR 028): the `google` kind serves
  `decisions`, so `gemini-decision-1` and `gemini-decision-2` can be
  configured with `capabilities = ["decisions"]` and served by
  `POST /v1/decisions` (and as rerank `remap` targets and virtual model
  targets), on `POST {base_url}/v1beta/decisions` with the provider's
  `x-goog-api-key`. Clients keep sending the OpenAI or TypeSafe format; each
  question goes to Google under a positional id with its text fields as
  strings, images as `input` blocks, and answers come back under the
  client's ids. Usage is Google's `total_input_tokens` (estimated and flagged
  when missing). Limits: 1,000 questions, `choice` and `score` 2 to 255,
  `instructions` required. Price both at `cost_per_1m_input = 0.10`. A
  blocked input (Google's 4xx with `error.code` `safety`,
  `prohibited_content`, `blocklist`, `image_safety` or `content_blocked`) is
  a content-filter refusal, `400 LM-2013`, which
  `fallback_on = ["content_filter"]` fails over on. An image that is not a
  `data:<mime>;base64,` URL is `400 LM-1001` before any call (a remote
  `http(s)` one stays `LM-2004` at the edge). Google's error messages are
  never logged (they can quote a question), only the status and its
  `error.code`.

### Changed

- **Migration 0023** adds `budget_groups.project_ref` and rebuilds
  `account_virtual_models` with the primary key `(account_ref,
  project_ref)`; existing documents become the account-wide ones
  (`project_ref` empty). Forward-only, no operator step.
- **A body in Google's decisions format** (`input` with a `questions`
  object) gets an `LM-1001` that names Google's format and says to send the
  OpenAI or TypeSafe format, instead of the generic format message.

## [0.15.0] - 2026-12-12

### Added

- **OCR: `POST /v1/ocr`** (ADR 027), a seventh capability, `ocr`. Mistral's
  OCR format, so the Mistral SDKs' `ocr.process` works unchanged: a
  `document` (`document_url` for a PDF, `image_url` for an image, each a
  `data:` URI or an `http(s)` URL the upstream fetches; the gateway never
  fetches it), optional `pages` (indexes or a range string such as
  `"0,2-4"`), answered with Markdown per page. Served natively by `mistral`
  (Mistral OCR): the request is forwarded as sent and every page and
  top-level field Mistral returns is passed through. The response's `usage`
  counts `pages` (Mistral's `pages_processed`) and tokens, estimated when the
  upstream reports none (765 per page in, the text out). Virtual models and
  fallbacks apply; one attempt per target with at least 270 s. For Mistral
  and the document services (not chat-backed models, below), an upstream
  400, 413, 415 or 422 refuses the document, whatever its message says (a
  413 "Input is too long" is not `LM-2012`): `400 LM-1001` naming the
  provider and status, with no retry and no fallback, logged at `warn` with
  the provider and status. Upstream messages are logged cut before any
  `http(s)://` URL or `data:` URI; the document services' messages are not
  logged at all (they can quote the document's bare base64), only the
  provider, status and vendor error code. Debug output of an OCR request
  names its media type only when it is a known one (`unknown` otherwise)
  and never prints the upstream's extra usage fields. The document services name no model, so
  their answer's `model` is the gateway id of the model that served. An
  upstream success that carries no result (no `pages` from Mistral, nothing
  from a document service, no choice from a chat model) is a `502`, never an
  empty page that is counted and billed; a blank page the upstream reports
  is still a page. See [OCR](docs/ocr.md).
- **Chat-backed OCR** (ADR 027, D6, D7): on every kind with a chat route
  but `mistral`, a model with `capabilities` including `ocr` serves
  `POST /v1/ocr` through its chat call: the page image and the model's
  prompt in one user message, the reply as the page's Markdown (one
  surrounding code fence of backticks or tildes removed, an inner fence
  that opens a block kept as content), billed by the
  upstream's tokens. One image per request: a PDF is refused (`LM-1001`),
  and a remote URL on `google`, `vertex_ai` and `bedrock` (`LM-2004`),
  before any upstream call; such a fallback target is skipped. An inline
  image is sent as a canonical `data:image/<subtype>;base64,` URI (the
  subtype an RFC 6838 name), and an inline document of any other media type
  is `LM-1001` naming it, before any call. A chat provider declares the
  image types it can send: on `bedrock` (PNG, JPEG, GIF, WebP) another type
  is `LM-1001` before any call, and such a fallback target is skipped. New per-model `ocr_prompt` (at most 32 KiB, default a faithful
  Markdown transcription prompt; never logged), `ocr_max_tokens` (1 to
  65536, default 8192; sent as `max_completion_tokens` on `openai` and
  `azure`, `max_tokens` elsewhere) and `ocr_temperature` (0.0 to 2.0, sent
  only when set); a page cut at the cap carries `truncated: true`. The three
  fields are refused at load on a kind without a chat route or with native
  OCR. An upstream 4xx keeps its chat class (`502 LM-3003`, `LM-2012`,
  `LM-2013`), and a filtered or refused reply is `LM-2013`, never an empty
  page. Admission reserves the model's `ocr_max_tokens` per page when it is
  above 2000. A model can list both `chat` and `ocr`. See
  [OCR](docs/ocr.md#chat-backed-models).
- **Azure AI Document Intelligence OCR** (ADR 027, D8): a new
  `azure_document_intelligence` kind serving `ocr` only. `base_url` is the
  resource endpoint, the key goes in `Ocp-Apim-Subscription-Key`,
  `api_version` defaults to `2024-11-30` (the field is now accepted on this
  kind too), and `upstream_id` is the Azure model (`prebuilt-read` for plain
  text, `prebuilt-layout` for Markdown). The gateway submits the document
  (inline base64 or a URL Azure fetches, `pages` as 1-based ranges) and
  polls the operation, honouring `Retry-After` (1 to 10 s) and polling again
  through a 429, 5xx or transport error, until the result or the client's
  disconnection; the key is sent only to the configured endpoint's origin,
  so `base_url` must be the resource's own endpoint. A failed analysis
  naming the content is `400 LM-1001`; a success with no result is a `502`.
  Not BYOK eligible. See [OCR](docs/ocr.md#document-services).
- **AWS Textract OCR** (ADR 027, D8): a new `textract` kind serving `ocr`
  only, through `DetectDocumentText`: one image or a one-page PDF of at most
  10 MB, inline only (a remote URL is `400 LM-2004` before any call), plain
  text lines per page. Admission reserves one page, whatever `pages` asks
  for. Signed with SigV4 and the Bedrock credentials and
  region rules; a model's `upstream_id` must be `detect-document-text`
  (another value fails at load). Errors are classified by AWS error class:
  the document classes are `400 LM-1001`, an auth or throttling 400 keeps
  its class. Not BYOK eligible. See [OCR](docs/ocr.md#aws-textract).
- **Google Document AI OCR** (ADR 027, D8): a new `document_ai` kind
  serving `ocr` only, through a processor's `:process`: PDFs and images,
  inline only (a remote URL is `400 LM-2004` before any call), `pages` sent
  as Document AI's page selector, each page's text cut out of the document
  text by its layout (by character position). Use an OCR processor: other
  processors answer in fields the gateway does not read. Auth is the
  `vertex_ai` service account; a model's
  `upstream_id` is the processor's resource name
  (`projects/.../locations/.../processors/...`, checked at load), and the
  regional host comes from its location unless `base_url` overrides it. A
  400 `INVALID_ARGUMENT` is `400 LM-1001`; any other 400 (`FAILED_PRECONDITION`,
  a processor not enabled or not ready) is `502 LM-3003`, not retried. Not
  BYOK eligible. See [OCR](docs/ocr.md#google-document-ai).
- `cost_per_page` on a model: USD per OCR'd page, added to the token cost
  and reserved per expected page at admission. The admin usage filter takes
  `capability=ocr`.

### Fixed

- **Bedrock no longer drops an image it cannot send.** An image part that
  is not a base64 PNG, JPEG, GIF or WebP `data:` URI (a TIFF, for example)
  was left out of the Converse request, so the model answered without it.
  It is now refused before any call, `400 LM-1001` naming the media type.
  So is an image of any format on a message whose images the translation
  drops: a `system` or `developer` message, a `tool` result, or an
  assistant message with `tool_calls`.
- **AWS credentials: an empty value is a missing one.** An empty
  `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` or `api_key_env` value was
  taken as a credential and requests were signed with it (an upstream 403).
  Now an empty key id or secret means no credentials (`bedrock` and
  `textract` fail with the "no credentials configured" warning, before any
  call), an empty `api_key_env` value falls back to
  `AWS_SECRET_ACCESS_KEY`, and an empty `AWS_SESSION_TOKEN` is no token.
  The region in a `base_url` host is now found whatever its case.
- **Google service account: an empty `access_token` is a failure.** A token
  endpoint answering 200 with an empty `access_token` was cached and sent
  as a blank Bearer. It is now the malformed-answer `502` (`vertex_ai`,
  `document_ai`), and nothing is cached.

## [0.14.1] - 2026-12-10

### Security

- serde_json 1.0.157 (was 1.0.154), for RUSTSEC-2026-0649, RUSTSEC-2026-0650
  and RUSTSEC-2026-0659 (a `RawValue` that skips JSON validation, a stack
  overflow on crafted input, and undefined behaviour on `bool` map keys).
  CI's `audit` job refused the old version.

### Changed

- The vendored `lab-events.schema.json` follows the Lab's (Connect's
  `sync.collections_discovered` event). No change to the events Lumen sends.

## [0.14.0] - 2026-12-03

### Added

- **Speech to text: `POST /v1/audio/transcriptions`** (ADR 026), a sixth
  capability, `speech_to_text`. OpenAI's multipart format, so the OpenAI
  SDKs' `audio.transcriptions.create` works unchanged; the answer is always
  JSON (`json`, or `verbose_json` with `language`, `duration`, `segments`
  and `words`). Served by `openai` (`gpt-4o-transcribe`, `whisper-1`),
  `groq` (Whisper), `mistral` (Voxtral), `together`, `deepinfra`, `vllm` and
  a new `elevenlabs` kind (Scribe, `xi-api-key`, BYOK eligible). Usage
  carries the audio `seconds` next to the tokens: the upstream's when
  reported, else read from the file (exact for WAV) and estimated at 1000
  input tokens a minute, flagged `estimated`. The Whisper hosts (`groq`,
  `together`, `deepinfra`, `vllm`) are always asked for `verbose_json` so
  their `duration` prices the call. A model may set
  `cost_per_minute` for vendors that bill by duration. An attempt gets at
  least 270 seconds and is not retried on the same model. Contract change:
  `docs/openapi.yaml` gains the route, the `TranscriptionResponse` and
  `TranscriptionUsage` schemas, `speech_to_text` in `Capability` and
  `cost_per_minute` on models.

## [0.13.0] - 2026-12-02

### Added

- **Image in, image out: `POST /v1/images/edits`** (ADR 025). OpenAI's edit
  format, as JSON (`images: [{ image_url }]`, optional `prompt` and `mask`)
  or as `multipart/form-data` the way the OpenAI SDKs' `images.edit` sends
  it; the response is the one of `/v1/images/generations`. Served by
  `quiver` (no prompt: the image is vectorized into SVG; with a prompt: a new
  SVG drawn from the images as references), `openai`, `xai`, `google` (data
  URIs only, the gateway never fetches a URL) and `vllm`. Any model that
  declares `image_generation` serves it; a provider that cannot do the edit
  answers `400 LM-1001` before any upstream call. Each input image adds a
  flat per-image token estimate to the admission reservation. Contract
  change: `docs/openapi.yaml` gains the route and the `ImageEditRequest`
  and `ImageInput` schemas.

### Changed

- **An image generation is attempted once per model, for up to 270 seconds.**
  Each attempt was cut at 120 seconds and repeated up to three times, so a
  detailed image (a long SVG takes minutes) ended in a `504 LM-3011` after six
  minutes, with three generations started upstream and possibly billed. An
  attempt now gets at least 270 seconds and is never retried on the same
  model; a fallback target of a virtual model still runs. A larger
  `first_token_timeout_ms` on the provider is kept.

### Security

- `sqlx` 0.9.0 to 0.9.1, which accepts `libsqlite3-sys` 0.40 and so bundles
  a SQLite with the fix for RUSTSEC-2026-0459 (uninitialized page-cache
  memory read through a crafted `-wal` file). The advisory exception is
  removed from `deny.toml` and the `cargo audit` CI step.

### Changed

- Dependency refresh: `notify` 8 to 9 (config hot reload), `toml` 0.8 to 1
  (boot-key classification and `lumen config migrate`), `jsonschema` 0.61
  to 0.64 (dev only), `hyper` 1.13, plus semver-compatible updates across
  the lockfile. `reqwest` stays on 0.12: 0.13 swaps the TLS crypto provider
  and the root store, a change to every upstream call that needs its own
  rollout. The Docker build stage moves to `rust:1.100-alpine`, and the
  `monitoring/` stack to Prometheus v3.16.0 and Grafana 12.4.16. The
  licence allowlist gains `BSL-1.0` (`xxhash-rust`, via `notify` 9).

### Fixed

- **Gemini image models answered `502` (`LM-3003`, upstream 404).** 0.12.0
  called them through Gemini's OpenAI compatibility layer, which does not
  serve the current image models (`gemini-nano-banana-2.1`,
  `gemini-3.1-flash-lite-image`, `gemini-3-pro-image`). The `google` kind now
  calls Gemini's native Interactions API: one call per image, never stored
  upstream, with `aspect_ratio` and `image_size` forwarded and token usage
  reported. No config change: the models keep their ids.

## [0.12.0] - 2026-12-01

### Security

- `jsonwebtoken` 11 to 12 (the Vertex AI service-account assertion), which
  moves `curve25519-dalek` to 5.1.0 for RUSTSEC-2026-0620 (wrong results in
  its AVX-512 backend). LUMEN builds on stable Rust and signs with RS256
  only, so it was not affected, but the `audit · deny` CI job failed on it.
  The upgrade also brings `rsa` 0.10 and `crypto-bigint` 0.7, so the
  RUSTSEC-2023-0071 and RUSTSEC-2026-0387 exceptions are removed.

### Added

- **Image generation, a fifth capability** ([ADR 024](docs/adr/024-image-generation-capability.md)).
  `POST /v1/images/generations` takes the OpenAI Images format (`model`,
  `prompt`, `n`) and returns each image inline as `b64_json`, with an
  `output_format` saying what the bytes are and a token `usage` (estimated
  and flagged when the upstream reports none). Models declare
  `capabilities = ["image_generation"]`; `GET /v1/models`, the `capability`
  metric label, `usage_log` and the usage admin filter gain that value.
  Virtual models, fallbacks, budgets, quotas and team or platform key pools
  apply as for the other capabilities. Not served yet: streaming,
  `response_format = "url"` and image edits (each is a `400 LM-1001`).
- **Image generation on six existing provider kinds**: `openai`
  (`gpt-image-*`), `google` (Gemini image models, "Nano Banana",
  through Gemini's OpenAI compatibility layer), `xai`, `together` (FLUX),
  `openrouter` and `vllm`. Add a model with
  `capabilities = ["image_generation"]` to the provider block you already
  have. The request body is forwarded unchanged (`size`, `quality`,
  `aspect_ratio`, ...). See
  [Providers](docs/providers.md#image-generation-by-provider-kind).
- **`cost_per_image`** on a model: USD per generated image, added to the
  token cost, for vendors that bill image generation per image.
- **QuiverAI provider** (`kind = "quiver"`): SVG generation with the Arrow
  models, the first provider of the new capability. The SVG comes back as
  base64 with `output_format = "svg"`. Bearer key, eligible for team keys.
  See [Providers](docs/providers.md#quiver).

## [0.11.1] - 2026-11-26

This is the release once tagged `v0.11.0`. That tag was never published and,
with immutable releases, cannot be reused.

### Security

- `url` 2.5.8 to 2.5.9 (with `form_urlencoded` 1.2.3, which it needs), for
  RUSTSEC-2026-0592: a stack overflow in `Url::origin()` on deeply nested
  `blob:` URLs. Lockfile only. The `audit · deny` CI job failed on it.
- **A hot reload can no longer bring a deleted key back.** A config reload
  re-reads the key and group tables from the database and then updates the
  tables in memory. An admin delete, disable or budget change that landed
  between those two steps was overwritten by the older snapshot: a deleted
  key authenticated again until the next restart, a disabled key was
  re-enabled, a lowered budget was raised back. The reload's refresh and
  every admin key or group write now run one after the other, never
  interleaved. Nothing is added to the request path: authentication and
  admission stay lock-free.

- **`image_fetch.allowed_url_prefixes` can no longer be bypassed with dot
  segments.** The prefix was compared with the URL as the client wrote it,
  so with `allowed_url_prefixes = ["https://cdn.example.com/tenant-a/"]` a
  request for `https://cdn.example.com/tenant-a/../tenant-b/x.png` passed
  and fetched from `tenant-b` (percent-encoded dots too). The check now runs
  on the parsed URL the request is actually sent to, on the first hop and on
  every redirect, and a prefix without a trailing slash stops at a path
  boundary: `https://h/tenant-a` no longer covers `https://h/tenant-ab/` or
  `https://h.evil.example/`. Image fetches also ignore `HTTP_PROXY` /
  `HTTPS_PROXY`: a proxy resolves the host itself, which defeated the
  private-address block and the DNS pin.
  Upgrade note: image fetches no longer go through environment proxies, so a
  gateway that reaches image hosts only through a proxy can no longer fetch
  them. An `allowed_url_prefixes` entry that is not a valid URL now matches
  nothing; check that every entry is a full `http(s)://` URL.

- **A failed request to an account virtual model no longer puts the team's
  model id on `/metrics`.** When a request to an account's own virtual model
  ([ADR 022](docs/adr/022-account-virtual-models.md)) failed before any
  target served it, `lumen_request_duration_seconds` was labelled with the
  id the team chose (`model="team/secret-bot"`), visible to anyone who can
  scrape `/metrics`. The label is now the fixed value `model="account"`.

- **Rejected config writes no longer log document content.** A config write
  refused at parse or validation logged the full error, which quotes the
  document (presets can hold operator prompt text). The log line now carries
  a summary without content (error kind, key path, position); the full
  message still goes to the client that sent the document. The request body
  of `PUT /admin/provider-keys/{name}` also prints as `REDACTED` under
  `Debug`, like the webhook secret body already did.

- **CI workflows run with least-privilege tokens.** Each job declares the
  permissions it needs, and third-party actions are pinned to a commit SHA.

### Added

- **Lab alerts: budget, key-expiry and provider-key events.** In Lab mode
  (`[usage_events]` set) the gateway now reports four more event types
  through the same signed outbox as `usage.recorded`, so the Lab can email
  the team. `budget.threshold` (50, 80 and 95 %) and `budget.exhausted`
  cover the budgets a team set on its own keys and sub-groups, never its
  credit lease. `key.expiring` is sent 7 days and 1 day before a key
  expires and once it has expired (an hourly scan). And
  `provider_key.status_changed` is sent when a team's own provider key
  starts being refused (`provider_auth` for 401/403, `provider_quota` for
  402) and when it works again. Only keys and groups under a Lab account
  (a UUID `account_ref`) are reported. Each alert is written to the outbox
  in the same transaction as the spend or scan that raised it, with the
  state that makes it once-only across restarts and replicas. The
  vendored `lab-events.schema.json` is updated to the Lab's copy that
  accepts these types. See
  [Lab integration](docs/operations/lab-integration.md#alerts).
  Deploy note: migration `0022_lab_alerts.sql` adds two tables (additive).
  The Lab must accept the new types before this release reaches it: it
  rejects an unknown type.

- **Google (Gemini API) providers take team keys and default pool keys.** A
  provider of kind `google` was listed with `eligible: false`, so its key
  could only be changed in the gateway's config. It now accepts keys under
  `/admin/groups/{id}/byok` and `/admin/platform-keys` like the other plain
  API key kinds. Gemini answers a rejected key with a 400 naming
  `API_KEY_INVALID` where other vendors answer 401: that response is now
  reported as an upstream 401, so a pool benches the key and tries the next
  one. Vertex AI (service-account credentials) stays ineligible.

- **`GET /admin/keys` and `GET /admin/groups` can be read page by page.**
  Both take optional `limit` (1 to 1000) and `cursor` query parameters. With
  either, the response is one page, in the same order as the whole listing,
  with an `X-Next-Cursor` header while more rows remain: send it back as
  `cursor` to get the next page (100 rows when `limit` is left out). Without
  them the response is unchanged: the whole listing, as a bare array. An
  invalid `limit` or `cursor` is 400 `LM-1001`. `docs/openapi.yaml` declares
  the parameters and the header. See
  [ADR 023](docs/adr/023-admin-listing-pagination.md).
  Upgrade note: migration 0021 adds `(created_at, id)` indexes on the key
  and group tables. It is index-only (no row changes) and forward-only, and
  the indexes are built at the first boot of the new version.

- **Cached input and cache writes can have their own price.** Cost had one
  input rate per model, so input tokens read from a provider's prompt cache
  were charged at the full input price. Two optional model prices,
  `cost_per_1m_cached_input` and `cost_per_1m_cache_write`, now price the
  cached and the cache-write share of a chat request's `prompt_tokens`,
  streaming and not. Each defaults to `cost_per_1m_input` when unset, so an
  existing config prices exactly as before. Token counts in the response,
  the metrics and `usage_log` are unchanged; only the cost moves. See
  "Prompt caching" in `docs/operations/token-accounting.md`.

### Changed

- The vendored `lab-events.schema.json` follows the Lab's copy, which adds
  `sync.health_changed`, an event only Connect sends. Nothing LUMEN sends
  changes.
- **A team or default pool key answering HTTP 402 is benched like a
  rejected key.** A provider answering 402 (out of quota or credit) for one
  key of a pool now marks that key `failing` for 10 minutes and tries the
  next key, as for 401/403, instead of returning the 402 as the attempt's
  result.

- **Virtual models have size limits.** One virtual model may list at most 64
  targets, one `when` at most 16 conditions (counted through `any`), and the
  targets of one model at most 16 `regex` conditions; a `regex` is at most
  256 bytes long and 64 KiB once compiled. The 64-attempt limit did not
  bound a `switch` (only its largest branch counts), and every `when` is
  scanned per request and every regex compiled on each load. The limits
  apply to platform and account virtual models alike.
  Upgrade note: a config over a limit is now rejected at validation (the
  process does not boot, a reload keeps the previous config, a config write
  is 400 `LM-1001`). Run `lumen --check-config` on your config before
  upgrading.

- **The upstream is always asked for streaming usage.** On the
  OpenAI-compatible kinds, a client that sent
  `stream_options.include_usage: false` got it forwarded, the upstream sent
  no usage chunk, and the stream settled on the local estimate, flagged
  `estimated`. `include_usage` is now always `true` upstream; the client's
  other `stream_options` keys are kept.
  Upgrade note: a client that sent `include_usage: false` still receives the
  final usage chunk (an empty `choices` array with `usage`), because the
  stream is forwarded as the upstream sent it.

- **Streaming does less work per chunk.** Forwarding a chunk no longer
  allocates or registers a timer (one heartbeat timer per stream instead of
  one per wait), and a chunk that carries no `usage` object is no longer
  parsed as JSON for accounting.

- **Embedding vectors and chat prompts are read with fewer copies.** An
  upstream embedding vector (a float array or a base64 string) is
  deserialized in one pass, without the intermediate buffer the previous
  try-each-form decoding built, and the chat token estimate
  measures a multi-part message without first joining its parts into one
  string.

- **`GET /admin/keys` and `GET /admin/groups` filter in SQL.** The
  `external_ref`, `account_ref`, `parent_id` and account-scope filters were
  applied in memory over every row; they are now part of the query, and an
  account-scoped key listing reads a new index on `virtual_keys.group_id`
  where it scanned the table.
  Upgrade note: migration 0020 adds that index. It is index-only (no row
  changes) and forward-only, and the index is built at the first boot of
  the new version.

- **Idle circuit breakers are evicted.** A breaker is created per (provider,
  model), and per team key pool, and was kept for the life of the process.
  Breakers that are closed with no failure streak and not in use are now
  dropped on a config reload and when the registry grows large. An open or
  half-open circuit is never evicted.

- **A deprecated model alias is logged once every 10 minutes per alias**,
  not once per request. `lumen_deprecated_model_alias_total` still counts
  every request.

- **Non-streaming answers from OpenAI-compatible upstreams are forwarded as
  bytes.** A chat completion or an embeddings answer from a same-schema
  upstream (`openai` and the kinds built on it, `mistral`, `azure`) was
  parsed and serialized again, although the gateway reads only the usage
  from it. The upstream body is now forwarded unchanged: for chat, when it
  reports usage and has a `choices` array; for embeddings, when the request
  fits one upstream call, the body reports usage and every vector is already
  in the encoding the client asked for. Every other answer takes the parsed
  path as before (a body without usage gets the flagged estimate, a split
  request is reassembled, the other encoding is converted). See the
  2026-11-12 amendment of
  [ADR 004](docs/adr/004-streaming-passthrough.md).
  Upgrade note: a forwarded body is byte for byte the upstream's. Upstream
  fields the gateway used to drop (unknown keys in `usage` or in a choice,
  such as a provider's `cost`) now reach the client, key order and spacing
  are the upstream's, and the digits of embedding floats are the upstream's
  instead of a re-serialized `f32`. A client that rejects unknown fields or
  compares bodies byte for byte will see the difference.

- **A split embeddings request retries a failed sub-batch on its own.** A
  request with more inputs than the provider takes per call is split into
  sub-batches. The first sub-batch error failed the whole request and
  dropped the sub-responses already received, and the request-level retry
  started again from the first input: with the single-input providers
  (Bedrock, Vertex), a 429 on call 900 of 1,000 re-sent, and re-billed, the
  899 that had succeeded. A sub-batch that fails with a retryable error
  (429, 5xx, timeout) is now retried alone, with the request-level backoff
  and `Retry-After` as a floor: at most 3 calls per sub-batch and 10 s of
  waiting per request. A wait pauses the whole request, so retries never
  add to the 4 upstream calls in flight. See the 2026-11-12 amendment of
  [ADR 005](docs/adr/005-resilience-execution.md).
  Upgrade note: inside one request-level attempt, a split request can now
  call the upstream up to `min(3, retry_max_attempts)` times per sub-batch
  and wait up to 10 s longer. The sub-batch retry follows the retry
  configuration of the provider called: `retry_max_attempts = 1`, in
  `[resilience]` or on the provider, turns it off too. Its delays and the
  10 s budget are not configurable.

- **Logs are written through a bounded, non-blocking queue.** Every log
  line was a blocking write to stdout on a runtime worker, so a slow log
  pipe could stall request handling. Lines now go into a queue of 16,384
  lines drained by a dedicated thread. Shutdown flushes what is queued, and
  so does a panic, for a little over a second before the process aborts.
  The output format is unchanged.
  Upgrade note: when stdout stalls long enough to fill the queue, further
  lines are dropped instead of blocking requests. The new counter
  `lumen_log_lines_dropped_total` on `/metrics` reports them, and the total
  is printed on stderr at exit.

- **Image fetches share one HTTP client.** Every image, and every redirect
  hop, built a new client to pin the vetted DNS address, with its TLS
  configuration and root store. One client per process now serves them,
  with a resolver that answers only with the address vetted for a hop in
  flight and fails for any other name; the port dialled is the one of the
  request URL. The per-hop pin, the size cap, the per-fetch timeout and the
  refusal of proxies and client-followed redirects are unchanged.

- **Less work per upstream call.** The chat, embeddings and rerank handlers
  copied the parsed request twice per attempt; it is now copied once, when a
  provider is about to be called. The SSE parser scanned its buffer from the
  start on every read (quadratic for a large event split over many reads);
  it now scans each byte once and parses events in place.

- **Built and tested on Rust 1.100.0, with refreshed dependencies.** A
  semver-compatible `cargo update` (52 packages), the `jsonschema`
  dev-dependency from 0.58 to 0.61 (tests only), and one new dependency,
  `tracing-appender` 0.2.5, for the log queue above. The minimum supported
  Rust version stays 1.94.
  Upgrade note: nothing to do for a deployment. The reqwest 0.13 and
  toml 1.x major bumps are deliberately deferred: the workspace stays on
  reqwest 0.12 and toml 0.8.

### Fixed

- **Mistral reasoning models answer with string content.** Magistral and
  Mistral Large 4 send `content` as an array of `thinking` and `text`
  chunks, and the gateway forwarded it as is: OpenAI clients got objects
  where they expect a string (the Lab playground printed `[object Object]`
  for every streamed chunk, typed SDKs failed to parse the answer). The
  Mistral provider now returns OpenAI's shape, streamed or not: `content` is
  the text, and the thinking is in `reasoning_content`. A
  `reasoning_content` sent back on an assistant message is dropped before
  the call, since Mistral rejects it. Answers from other Mistral models are
  still forwarded byte for byte.

- **A `server.body_limit` above 2 MiB is now honoured.** The JSON extractors
  kept axum's built-in 2 MiB cap whatever `server.body_limit` said, so with
  the default 10 MiB limit (or the 32 MiB the decisions docs recommend) a
  body over 2 MiB was still refused (400 `LM-1001` on chat, embeddings and
  rerank, 413 on decisions). `server.body_limit` is now the only request
  body limit, on every route, and a chunked body over it answers 413
  `LM-1002` on those four endpoints and on the `/admin` routes.
  Upgrade note: `/admin` request bodies were also held to 2 MiB and now
  follow `server.body_limit` alone, so a larger limit also admits larger
  admin bodies. An `/admin` body that runs over the limit while it is read
  (chunked, no `Content-Length`) now answers 413 `LM-1002` quoting the
  limit, where it answered 400 `LM-1001`.

- **Gemini thinking tokens are counted.** Gemini reports thinking tokens in
  `usageMetadata.thoughtsTokenCount`, apart from `candidatesTokenCount`, and
  the gateway read only the latter: on a thinking model `completion_tokens`
  left out the thinking tokens in the response, in Prometheus, in
  `usage_log` and in the cost charged to the key's budget. They are now
  included in `completion_tokens` and reported in
  `completion_tokens_details.reasoning_tokens`, streaming and not, on
  `google` and `vertex_ai`. Expect higher output-token counts and cost for
  thinking models: they now match what Google bills.

- **Gemini usage adds up.** Gemini reports the tokens a built-in tool (code
  execution, search) feeds back to the model in
  `usageMetadata.toolUsePromptTokenCount`, apart from `promptTokenCount`,
  and the gateway left them out of `prompt_tokens`. A response without
  `totalTokenCount` reported `total_tokens: 0` next to non-zero parts.
  Tool-use prompt tokens now count in `prompt_tokens`, and `total_tokens` is
  the upstream total, raised to `prompt_tokens + completion_tokens` when it
  is absent or lower, streaming and not.
  Upgrade note: for Gemini requests that use built-in tools,
  `prompt_tokens` and the cost charged to the key's budget go up by the
  tool-use prompt tokens.

- **`response_format: json_schema` now works on Anthropic models.** The
  Anthropic provider dropped `response_format` (or refused it with `strict =
  true`), so a client asking Claude for a JSON schema got free text back
  (`Apple` for a `{"fruit": string}` schema). It now maps to Anthropic
  structured outputs (`output_config.format`), streaming and not, with the
  schema adapted to what Anthropic accepts (objects closed with
  `additionalProperties: false`, numeric and length constraints dropped,
  `oneOf` read as `anyOf`). `json_object` has no Anthropic equivalent and is
  still dropped (refused with `strict = true`). See the chat-extras matrix in
  `docs/providers.md`.

- **Voyage embeddings are billed on the upstream token count.** Voyage (and
  MongoDB's Voyage endpoint) reports embedding usage as `total_tokens` only,
  and the gateway read `prompt_tokens`, so every Voyage embedding settled on
  the local estimate, flagged `estimated`, in the response, `usage_log` and
  the key's budget (2,500 tokens charged for an input Voyage counts at about
  2,000). The reported count is now used.

- **Upstream failures are in the usage log.** A request admitted and then
  failed upstream (every attempt failed, timed out, or the fallback chain was
  spent: `LM-3003`, `LM-3004`, `LM-3005`, ...) left no `usage_log` row, so the
  usage summary's `requests_server_error` and the console's error counts
  never showed an upstream outage on chat, embeddings, rerank or decisions.
  It now leaves a status-only row like an admission refusal: zero tokens,
  zero cost, the status the client got. The budget reservation is still
  refunded.

- **Anthropic `prompt_tokens` includes cached tokens.** Anthropic's
  `input_tokens` leaves out the tokens read from or written to the prompt
  cache, and the gateway reported it as `prompt_tokens` unchanged: with
  prompt caching, `prompt_tokens_details.cached_tokens` could exceed
  `prompt_tokens`, and the cached tokens were missing from the token
  counters, `usage_log` and the cost. `prompt_tokens` is now `input_tokens`
  plus `cache_read_input_tokens` plus `cache_creation_input_tokens`,
  streaming and not.
  Upgrade note: for requests that use prompt caching, `prompt_tokens` and
  the cost charged to the key's budget go up. Cache read and cache creation
  tokens are priced at the model's input rate (`cost_per_1m_input`) unless
  the model sets the new optional prices `cost_per_1m_cached_input` (cache
  reads) and `cost_per_1m_cache_write` (cache creation), which both default
  to `cost_per_1m_input` (see Added).

- **A lowered budget cap no longer swallows a `budget.threshold` event.**
  Lowering `budget_max` so that the spend already sat above a threshold
  marked that threshold as fired without sending anything, and so did every
  config reload for a crossing whose request was still in flight. A
  threshold is now recorded as fired only by the settle that emits its
  event; a reload that reinstalls the same thresholds leaves the state
  alone. See the 2026-11-12 amendment of
  [ADR 011](docs/adr/011-budget-webhooks.md).
  Upgrade note: lowering a budget cap past a threshold now emits
  `budget.threshold` on the next settle of that key or group. A receiver
  that tops up on this event will see it after a cap reduction.

- **A blocked Gemini prompt is a content-filter refusal.** When Gemini
  blocks a prompt it answers 200 with `promptFeedback.blockReason` and no
  candidates. The gateway returned that as an empty successful completion,
  and as `LM-3010` (stream ended without a terminator) when streaming. It
  is now 400 `LM-2013` naming the provider, on `google` and `vertex_ai`, and
  a virtual model can fail over on it with
  `fallback_on = ["content_filter"]`.

- **Gemini tool calls survive a second turn.** Three fixes on `google` and
  `vertex_ai`. A `thoughtSignature` on a `functionCall` part was dropped, and
  Gemini 3 models answer 400 to a call sent back without it: it is now
  returned as `tool_calls[].extra_content.google.thought_signature` (where
  Google's own OpenAI-compatible endpoint puts it) and replayed when the
  client sends the assistant message back. The tool-call ids the gateway
  makes up (Gemini returns none) repeated from one response to the next, so
  a multi-turn history held two calls with the same id: they are now unique
  across responses. Tool `parameters` schemas with `additionalProperties`
  or `$schema`, which OpenAI clients send routinely, were refused by Gemini:
  the two keywords are now stripped, as they already were for
  `response_format`.

- **Anthropic accepts requests that set both `temperature` and `top_p`.**
  Current Claude models take one or the other and answer 400 to both, which
  OpenAI clients send routinely. The gateway now sends `temperature` and
  drops `top_p`. `n` above 1, which the Messages API cannot honour, was
  dropped without a trace: it is now logged at `debug`, and refused with 400
  `LM-1001` on a provider with `strict = true`.

- **An error inside an upstream stream keeps its class.** An `error` event
  in an Anthropic stream, or an exception frame in a Bedrock stream, is now
  mapped like the HTTP status the same error carries outside a stream: a
  rate limit or throttle is `LM-3001`, an overload or a service error is a
  retryable upstream error, an invalid request is not retried. Only the
  error type is used and logged, never its message.

- **Bedrock without AWS credentials is an upstream auth failure.** A
  `bedrock` provider with no credentials answered 502 `LM-3002`
  (unparseable upstream response) although no request had been sent. It is
  now 502 `LM-3003` naming the provider, and the log says which variables
  to set.

- **Bedrock merges adjacent messages of the same role.** Converse refuses
  two consecutive `user` (or `assistant`) messages, which OpenAI accepts.
  They are now merged into one message, content blocks in order.

- **Bedrock Titan embeddings return one vector per input.** An input item
  made of several text parts was embedded part by part, so the response
  held more vectors than inputs. The parts of one item are now joined and
  embedded once.

- **`dimensions` reaches Cohere, TEI and Jina multimodal embeddings.** The
  field was dropped, so the client got full-width vectors without an error.
  It is now sent as `output_dimension` to Cohere and as `dimensions` to TEI
  and to Jina's multimodal (content-parts) requests.

- **Voyage text embeddings send only the fields Voyage documents.** The
  OpenAI request was forwarded as is to Voyage's `/embeddings`. `dimensions`
  is now sent as `output_dimension`, and `user` and `encoding_format` are no
  longer forwarded (the gateway encodes the output itself).

- **Jina text embeddings send only the fields Jina documents.** The OpenAI
  request was forwarded as is to Jina's `/embeddings`, with `user` and
  `encoding_format`, which Jina's schema does not define (its output
  encoding field is `embedding_type`). The body now holds `model`, `input`
  and `dimensions` only.
  Upgrade note: `user` and `encoding_format` no longer reach Jina on text
  embeddings. The client's `encoding_format` is still honoured: the gateway
  encodes the output itself.

- **Ollama embeddings send the configured API key.** With `api_key_env` set
  on an `ollama` provider (a server behind an authenticating proxy), chat
  sent the bearer token and `/api/embed` sent none. Both now send it.

- **A rerank response with a bad `index` is refused.** An upstream result
  whose `index` was out of range or repeated was passed on: a score for the
  wrong document, or a result with no document to return. It is now 502
  `LM-3002`.

- **`top_n: 0` on `/v1/rerank` is a client error.** It was forwarded: a 400
  from the upstreams that take `top_n`, reported as an upstream error, and a
  billed empty result from those that do not.
  Upgrade note: rerank now rejects `top_n: 0` with 400 `LM-1001` before any
  upstream call. Omit `top_n` to get every document. `docs/openapi.yaml`
  now declares `top_n` with `minimum: 1` (it said `minimum: 0`): a contract
  change the Lab re-vendors after the release.

- **Split embedding batches are reassembled by the upstream `index`.** When
  a request is split into sub-batches, each sub-response's vectors were
  taken in arrival order. They are now ordered by the `index` the upstream
  gave them, and a sub-response whose indices are not exactly `0..n` is 502
  `LM-3002`.

- **A `choice` rerank answer without probabilities is refused.** When the
  upstream of a `choice` remap rerank left out the option probabilities,
  every document scored 0 and the input order came back as a successful
  rerank. It is now 502 `LM-3002`.

- **A fallback target uses its own first-token timeout.** The first-token
  deadline of the model the request resolved to first applied to every
  link of the chain.
  Upgrade note: a fallback target whose provider sets no
  `first_token_timeout_ms` now uses the global
  `server.first_token_timeout_ms` instead of inheriting the primary's
  override. If you relied on a relaxed primary timeout covering slow
  fallbacks, set `first_token_timeout_ms` on their providers.

- **Circuit breaker tuning is hot-reloaded.** `circuit_failure_threshold`
  and `circuit_cooldown_ms` were read once at boot. A reload now applies
  them, to existing breakers too; an open circuit stays open.

- **A skipped target no longer redirects a fallback out of its level.**
  When a target of a nested virtual model was skipped for a request, a
  fallback step that pointed at it could be re-aimed at a target of an
  outer level, going around that outer level's `fallback_on`. A step whose
  own level has no target left is now removed.

- **A `default` `max_tokens` no longer overrides a client's
  `max_completion_tokens`.** `max_tokens` and `max_completion_tokens` are
  two spellings of one cap. A virtual model `default` on one was added to a
  request that set the other, and the upstream then got both. A client
  value under either spelling now keeps the default out, and admission
  reserves the cap the attempt actually sends, resolving the two spellings
  together.

- **`LM-3013` names the link that was being called.** When the total
  timeout fired during a fallback, the error names the provider of the link
  in flight. That link's circuit breaker records a failure only once the
  link has been running for its own first-token timeout; a link cut earlier
  gets a neutral outcome, which releases a half-open probe it held.

- **A half-open circuit admits one probe at a time.** A call admitted while
  the circuit was still closed, and ending without a verdict (a client
  disconnect, say), released the probe of another call, which let a second
  probe through. Only the call that holds the probe releases it.

- **Frames the gateway inserts in a stream no longer corrupt an event.**
  Passthrough forwards upstream bytes as they come, so a chunk can stop in
  the middle of an SSE event. An error frame sent at that point was glued
  onto the unfinished line: it is now preceded by the newlines that close
  the event. A heartbeat ping is held back until the stream stands between
  two events.

- **An all-zero stream `usage` chunk is not counted as usage.** Some
  upstreams send `"usage": {"prompt_tokens": 0, "completion_tokens": 0}`
  when they measured nothing. The stream settled on those zeros; it now
  settles on the local estimate, flagged `estimated`, like the
  non-streaming path.

- **Rerank and embedding estimates count what is sent.** The local rerank
  token estimate is now taken on the text the provider ranks (the
  `rank_fields` reduction, or the `text` field of an object document), and
  when the accurate tokenizer refines that estimate the cost is computed
  from the refined count, not from the heuristic it replaces. The
  embeddings estimate counts image parts with the flat per-image heuristic
  (85 tokens at `detail: "low"`, 765 otherwise) where it counted zero.

- **A refined chat count keeps its per-image estimate.** With the accurate
  tokenizer, the deferred recount of a chat request covers the text only, so
  a vision request whose upstream reported no usage lost its per-image
  estimate once refined (857 estimated tokens settled as 6 in `usage_log`
  and Prometheus). The image share of the estimate is now added back to the
  refined text count, as embeddings already did.

- **`"stream": null` is accepted on chat.** Some SDKs serialize an unset
  `stream` as `null`, which was a 400. It now reads as `false`.

- **A chat fail-over never sends an image to a target that cannot take
  it.** For a request carrying an image, only the model it resolved to
  first was checked: for the `image` modality, for remote image URLs
  (`LM-2004`) and for provider-native file references (`LM-2008`). A
  fail-over could then reach a text-only model, raise `LM-2004` from a
  Gemini fallback in the middle of a fail-over, or send an
  `anthropic-file:` id or a Gemini file URI as is to a provider that reads
  it as a plain image URL. Fallback targets that do not declare `image`,
  whose provider cannot fetch the request's remote image URLs (`google`,
  `vertex_ai`, `bedrock`) or cannot resolve its file references are now
  skipped for that request. `LM-2003`, `LM-2004` and `LM-2008` are raised
  only for the model the request resolved to first, never from a fallback.

- **Webhook admin writes check before they write.** `PUT /admin/webhooks`
  with a `signing_key_env` the process cannot resolve stored the settings
  and then answered 400, leaving a row no reload or restart could apply.
  `DELETE /admin/webhooks/signing-key` removed the secret before refusing.
  Both now refuse before touching the database. `DELETE /admin/webhooks`
  also disables a stored row that was enabled but never applied, so the
  next reload does not retry it, and it refreshes the cached row before
  disabling, so a concurrent reload cannot re-apply the enabled row it read
  before the write. An internal failure while checking or applying webhook
  settings (a failed metrics registration, say) answers 500 `LM-5001`
  instead of 400 `LM-1001`.

- **A config write whose webhook signing key cannot be resolved is
  refused.** `PUT /admin/config` and `PUT /admin/config/webhooks` accepted
  a `[webhooks]` block naming a `signing_key_env` that is unset or empty
  with no stored secret. The reload only warned, and the next restart
  failed on it.
  Upgrade note: such a write is now 400 `LM-1001` naming the variable.
  Only a `signing_key_env` the write introduces or changes is checked.
  Export the variable, or store the secret with
  `PUT /admin/webhooks/signing-key`, before the write.

- **`config_source = "db"`: a `LUMEN_`-prefixed `signing_key_env` is
  refused on write.** The boot file is parsed before the database is read,
  so a `LUMEN_` variable named only in the stored document was read as an
  unknown config key and the process did not boot once it was exported.
  Upgrade note: in db mode, config writes now answer 400 `LM-1001` when
  `webhooks.signing_key_env` starts with `LUMEN_`. A stored document that
  already uses one keeps loading, but every later config write is refused
  until the variable is renamed or the secret is stored with
  `PUT /admin/webhooks/signing-key`.

- **`lumen --check-config` runs the db-mode boot checks.** With
  `config_source = "db"` it printed OK for a boot file the process then
  refused to start from: one carrying a dynamic-layer key, or with
  `[auth]` disabled.
  Upgrade note: a boot file `--check-config` used to accept can now be
  refused. The autodeploy gate stops such a release before the restart
  instead of failing at boot.

- **A config write through a symlink keeps the symlink.** With the config
  path a symlink (`/etc/lumen/config.toml` pointing into a managed
  directory), an admin config write in file mode replaced the link with a
  regular file. The write now goes to the link's target.

- **A reload no longer re-applies an older stored webhook row.** A reload
  that read the stored webhook settings just before an admin write could
  put its older copy back in the cache afterwards. Refreshes are now
  serialized.

- **A failed group budget flush is retried for idle groups.** When the
  flush of a group's spend failed and the group then received no request,
  nothing marked it for the next flush: the spend stayed unsaved, and was
  lost if the process restarted first. The groups of a failed flush are now
  flushed again on the next interval.

- **A failed usage-log batch is retried once, and counted if lost.** A
  batch the database refused (a busy database during a purge, say) was
  discarded with a log line only. It is now retried after 250 ms, and the
  rows of a batch that fails twice are added to
  `lumen_usage_log_dropped_total`, which until now counted only the rows
  dropped on a full channel.

- **The usage-log retention purge deletes in chunks.** One `DELETE` over a
  large backlog held the SQLite write lock long enough to fail the usage
  writer and the budget flush. The purge now deletes 5000 rows per
  statement, oldest first. A retention window of 0 (reachable through a
  reload that turns `[auth]` off) now skips the purge; it used to delete
  every row.

- **Vertex AI token handling.** A request waiting for the access-token
  cache lock is now cancelled with the client, and a token response
  without `expires_in` is cached for a short time, not minted again on
  every request.

## [0.10.0] - 2026-11-08

### Added

- **Account virtual models ([ADR 022](docs/adr/022-account-virtual-models.md)).**
  Each Lab account on a shared gateway can now own virtual models. The
  `/admin/config/virtual_models` routes (list, `GET`/`PUT`/`DELETE {id}`,
  `{id}/plan`) accept `X-Lumen-Account-Ref`: with it they read and write that
  account's own document, stored in the auth database with its own `hash` for
  `If-Match`; without it they behave as before. The routes no longer answer
  `403 LM-4005` to a scoped call. An account model resolves only for keys of
  that account (and `GET /v1/models` lists it only for them, `owned_by:
  "account"`), may target the account's own, platform virtual and
  foundation models, and may not take a current platform id. A platform
  delete or change is never blocked by account models: a target that
  disappears is skipped at request time and reported in the new `warnings`
  field of the list entry and of `/plan`. Limits: 32 models and 256 KiB per
  account. Compiled tables live in memory (no database on the request
  path); other processes sharing the database pick up a write within 5
  seconds. Account models count under `virtual_model="account"` in
  `lumen_virtual_model_requests_total`. Migration
  `0019_account_virtual_models.sql` is additive.

- **Per-call cost header.** A non-streaming `POST /v1/chat/completions`
  response carries `x-lumen-cost-micro-usd`, the provider cost the call
  settled in integer micro-USD (what the key's budget is charged, bandwidth
  excluded; `0` on a team key). Callers such as the hosted crawler use it to
  show what an AI job cost.

- **Sub-groups ([ADR 020](docs/adr/020-team-sub-groups.md)).** A budget
  group can be created under a top-level group with `parent_id` on
  `POST /admin/groups`. A key in a sub-group must fit its own budget, the
  sub-group's and the parent's, so the parent always binds: on the hosted
  gateway a team can split its credit lease into pools without being able to
  spend past it. A refusal by the parent is `LM-4001` with the message
  "budget exceeded for this key's parent group". Sub-groups nest one level
  deep and never change parent. They bill to the parent's `account_ref`, are
  charged bandwidth at the parent's rate and use the parent's team provider
  keys; their own team key routes are 404. A group with live sub-groups
  cannot be deleted or change `account_ref`. `GET /admin/groups` takes
  `?parent_id=`, and every group record now has `parent_id`. Migration
  `0018_group_parent.sql` is additive: existing groups are top-level and
  behave as before.

### Fixed

- **The first call to a scale-to-zero upstream no longer fails
  ([ADR 021](docs/adr/021-upstream-cold-start-retry.md)).** A Hugging Face
  endpoint that wakes up on demand answers 503 until it is ready; the
  gateway retried it three times within about 600 ms and then returned 502
  `LM-3003`, so a Meilisearch embedder failed its first batch after every
  idle period. A 503 `Retry-After` header, or the `estimated_time` of a
  Hugging Face loading response (the 503 body is now read, bounded), is now
  a backoff floor, as a 429 `Retry-After` already was. A provider can
  override the retry policy with `retry_max_attempts`, `retry_base_ms`,
  `retry_max_ms` and `retry_after_max_ms` (unset keys inherit
  `[resilience]`; in a virtual model each target uses its own provider's
  policy), so an endpoint that gives no hint can be waited out without
  slowing every other provider. A retry still bills once.
  **Behaviour change:** a wait hint above the new
  `resilience.retry_after_max_ms` (default 60 s) is no longer waited for:
  the error is returned, or failed over, at once. Before, a 429
  `Retry-After: 300` held the request for five minutes. And a backoff that
  would end past the total timeout is not started: the client gets the
  upstream error (`LM-3003`, or `LM-3001` for a 429) instead of `LM-3013`.
  `docs/openapi.yaml` gains the four optional provider fields.

- **Text embeddings on Voyage's multimodal models.** A plain-text `input` to
  a `voyage-multimodal-*` model (any provider of kind `voyage`) went to
  Voyage's `/embeddings`, which answers 400 for those models. It now goes to
  `/multimodalembeddings`, one text item per input. On that endpoint a
  requested `dimensions` is now sent as `output_dimension` instead of being
  dropped.

## [0.9.0] - 2026-11-06

### Added

- **`disabled` on a foundation model.** `disabled = true` on a
  `[[providers.models]]` entry (the model's `disabled` field in
  `PUT /admin/config/providers/{name}`) takes it out of service without
  deleting it: it is not listed on `GET /v1/models`, a request for it is
  `404` `LM-2001`, and a virtual model skips it like any target the gateway
  does not serve. Its prices and the virtual models naming it stay valid, so
  re-enabling it is removing the flag. The Meilisearch Lab's staff Admin area
  uses it to take a hosted model out of the catalog.

- **Platform provider key pools (ADR 019).** The platform's own provider
  keys can now be a pool per provider (up to 20 keys, each with a label and
  an `enabled` flag), managed at runtime with the platform-only
  `GET /admin/platform-keys`, `POST /admin/platform-keys/{provider}/keys`,
  `PATCH` and `DELETE .../keys/{key_id}`. Wherever the platform key served
  before, the pool's keys are used round-robin with the BYOK rotation rules
  (429 benches, 401/403 marks failing). Once a provider has a platform key,
  enabled or not, its configured key (`api_key_env` /
  `PUT /admin/provider-keys`) is ignored: an exhausted pool returns its last
  error, and a pool whose keys are all disabled fails `LM-3022` (503)
  without calling upstream. Deleting the last platform key brings the
  configured key back. A team with the fallback off never reaches the pool. Keys are sealed at rest and
  never returned or logged; disable and delete evict the key before
  answering.

- **Automated releases.** `scripts/prepare-release.sh` bumps the workspace
  version in `Cargo.toml`, `Cargo.lock` and `docs/openapi.yaml` and folds
  `[Unreleased]` into a dated CHANGELOG section in one idempotent step (with
  no argument it suggests the bump from the conventional commits since the
  last tag). The "Prepare release" workflow runs it and opens the
  `chore(release): vX.Y.Z` PR; merging that PR tags the merge commit and runs
  `release.yml` (`release-on-merge.yml`), which can now also be called as a
  reusable workflow and optionally notifies `meilisearch/lab` to re-vendor the
  OpenAPI document (`LAB_DISPATCH_TOKEN`). A new CI job, `version sync`, fails
  when the three version copies disagree. See CONTRIBUTING.md.

### Changed

- **Every model id is prefixed (breaking config change).** A foundation model
  id is `<provider name>/<model>` (`openai/gpt-4o-mini` on provider `openai`)
  and a virtual model id `<namespace>/<model>` (`meilisearch/rerank`). A bare
  id, or a foundation id whose prefix is not its provider's name, fails
  validation at boot, on reload and on the admin config routes (`LM-1001`).
  Run `lumen config migrate` (file or DB mode, `--dry-run` to preview,
  `--virtual-namespace NS` for virtual ids, default `lumen`) before upgrading:
  it prefixes every id, pins the old id as `upstream_id` and rewrites virtual
  model targets. A foundation model's `upstream_id` now defaults to its id
  without the `<provider>/` prefix.

### Deprecated

- **Bare model ids are hidden aliases.** A request naming a model by its old
  bare id (`gpt-4o-mini`) still resolves to the prefixed one, which usage,
  `x-lumen-model-used` and metrics then report. Aliases are never listed in
  `GET /v1/models`; each use logs a warning and increments
  `lumen_deprecated_model_alias_total{alias,model}`. A disabled model's alias
  does not resolve. They will be removed once that counter stays at zero.

## [0.8.1] - 2026-11-05

First release with team provider key pools (BYOK) and bandwidth metering
(ADR 018). The `v0.8.0` tag was cut without the workspace version bump, so its
binary reported 0.7.0 and failed deploy health checks; use 0.8.1.

### Added

- **Team key pools route requests (BYOK).** A request whose virtual key
  belongs to a budget group with its own keys for the provider is sent with
  those keys, round-robin; a rate-limited key is benched and a key the
  provider rejects (401/403) is marked failing, and the next key is tried.
  An exhausted pool fails `LM-3021` (429) unless the group turned on the
  fallback to the platform's keys, including through virtual-model chains.
  Team-key traffic is reported as `byok_tokens_in/out` with no token cost,
  bandwidth is billed only when an upstream call is actually sent, and
  `GET /admin/groups/{id}/byok` shows each key's live status.
  A link served from team keys has its own circuit breaker (per provider,
  model and group), so platform-key failures never block a team on its own
  keys and the reverse. A link the gateway refuses hands back a half-open
  probe, and a chain-lock refusal after an upstream failure surfaces that
  failure instead of `LM-3021`. Team keys must be at least 16 characters
  (400 `LM-1001`), since `last4` of a shorter key reveals most of it.

- **`openrouter` providers serve embeddings.** OpenRouter now exposes an
  OpenAI-format `POST /embeddings` endpoint (catalog at
  `/api/v1/embeddings/models`), so a model declaring `embed` on an
  `openrouter` provider is no longer rejected at config load with
  `NoUpstreamEmbeddings`. It routes through the shared OpenAI embed path, and
  token counts come from the upstream `usage`. The 2026-07 check behind
  issue #74 predates the endpoint; `groq`, `deepseek`, `perplexity` and `xai`
  are still embed-less.

### Security

- **TLS and crypto dependencies bumped for the October 2026 RustSec
  advisories.** `rustls` 0.23.45 -> 0.23.46 (RUSTSEC-2026-0346, -0347, -0348,
  -0349: TLS secrets in `Debug` output, data sent after an ECH rejection,
  unbounded Brotli certificate decompression, a key-exchange downgrade),
  `rustls-webpki` 0.103.15 -> 0.103.16 (RUSTSEC-2026-0382, distrusted
  intermediates accepted), `webpki-roots` 1.0.9 -> 1.0.11 (RUSTSEC-2026-0381,
  distrusted emSign root removed), `ctutils` 0.4.3 -> 0.4.7
  (RUSTSEC-2026-0385, non-constant-time masks) and `tokio` 1.53.2 -> 1.54.1
  (RUSTSEC-2026-0386, unsound `AsyncFd` constructors). The lockfile also takes
  the other patch bumps from the dependabot minor-and-patch group
  (`tokio-util`, `serde_json`, `notify`, `arc-swap`, `sha2`, `libc`). Two
  advisories without a compatible fix are ignored in `deny.toml` and CI with
  a dated rationale: RUSTSEC-2026-0387 (`crypto-bigint` 0.5, reachable only
  through jsonwebtoken's ECDSA code, which LUMEN never calls: Vertex AI
  signing is RS256) and RUSTSEC-2024-0449 (`unsafe-libyaml` unmaintained,
  used only to parse the compiled-in `docs/openapi.yaml`). The stale
  RUSTSEC-2024-0384 ignore is dropped (`instant` is gone from the graph), and
  the RUSTSEC-2023-0071 rationale is corrected: `rsa` is compiled in for
  RS256 signing, which offers no remote timing oracle.

### Added

- **Model release watcher.** A daily GitHub Actions workflow
  (`.github/workflows/model-watch.yml`, standard-library Python under
  `scripts/model-watch/`) diffs models.dev, LiteLLM's price JSON and
  OpenRouter's model lists against a committed snapshot, and classifies each
  addition against `ProviderKind` and the `docs/providers.md` capability
  tables: config-only (new model on a supported provider, batched into one
  rolling issue), OpenAI-compatible provider (candidate `ProviderKind`
  variant), or provider needing a real connector (one issue per provider).
  Repository tooling only, nothing changes in the gateway. See
  `docs/operations/model-watch.md`.

### Fixed

- **`max_completion_tokens` is now honoured on non-OpenAI providers.** OpenAI
  reasoning models reject `max_tokens` and require `max_completion_tokens`, so
  clients such as Scrapix send only the latter. The Anthropic, Bedrock, Google
  and Cohere translations read only `max_tokens`, so the cap was silently
  dropped (Anthropic fell back to its 4096 default). They now read the cap
  through `ChatRequest::effective_max_tokens()`, which falls back to
  `max_completion_tokens` when `max_tokens` is absent; `max_tokens` wins when
  both are set. OpenAI-kind providers already forwarded the body unchanged.

## [0.7.0] - 2026-10-11

### Security

- **Webhook receivers set through the admin API must be publicly
  routable.** `PUT /admin/webhooks` accepted any `http(s)` URL, including the
  `169.254.169.254` cloud metadata endpoint, so an admin caller (for example
  a control plane acting for a team admin) could aim the gateway's POSTs at
  internal services. A receiver whose host is a loopback, private,
  link-local, unique-local or otherwise reserved address, a `localhost` name,
  or a hostname that resolves to any such address (or does not resolve) is
  now refused with `400 LM-1001`. The new `LUMEN_WEBHOOK_ALLOWED_HOSTS`
  environment variable (comma-separated hosts, `.suffix` for a domain and its
  subdomains, read at boot) lists internal receivers an operator allows. The
  check reuses the image-fetch SSRF classifier and runs when the URL is set,
  through `PUT /admin/webhooks` and through `PUT /admin/config` /
  `PUT /admin/config/webhooks` when they introduce or change the receiver. A
  receiver already in the config file, or stored before this release, is not
  re-checked; nor are redirects or a hostname re-pointed after the check.

- **The provider HTTP client no longer follows redirects.** reqwest strips
  `Authorization` on a cross-host redirect, but not the custom auth headers
  Anthropic (`x-api-key`), Azure (`api-key`), Gemini (`x-goog-api-key`) and
  Pinecone (`Api-Key`) use, so an upstream, a stale `base_url` or a hostile
  proxy answering with a 3xx to another host would have received the
  provider key. The shared client (and every per-provider client built for
  `connect_timeout_ms`) now uses a no-redirect policy: a 3xx surfaces as a
  fatal upstream error (`LM-3003`, 502 naming the provider), and the key
  check reports it as `key_valid: null` with a `redirected` detail. The
  background health probe and webhook deliveries, which carry no provider
  credential, get their own client and keep following redirects as before.

### Added

- **Meilisearch Lab platform contract v2** (`docs/operations/lab-integration.md`,
  ADR 015 amendment). The gateway is now a Lab *instance*: `LAB_URL`,
  `LAB_INSTANCE_ID` and `LAB_INSTANCE_SECRET` configure billing events with
  the same three variables Scrapix and glutony read, and win over the TOML
  (`[usage_events]` gains `instance_id` and `secret_env`, default
  `LAB_INSTANCE_SECRET`; `signing_key_env` stays as a deprecated alias with a
  boot warning; `source` is optional and only labels the boot log;
  `batch_size` is 1 to 500, the Lab's own batch limit, since it refuses a
  larger batch as a whole).
  `LAB_INSTANCE_ID` without `LAB_URL` (and no `url` in the TOML) refuses to
  boot with an error naming `LAB_URL`. Every batch carries
  `X-Lab-Instance-Id`, `X-Lab-Timestamp` and `X-Lab-Signature:
  sha256=HMAC-SHA256(secret, "<timestamp>.<body>")`. At boot the gateway calls
  `GET {LAB_URL}/internal/instances/me` to confirm the credentials and log
  its identity: rejected credentials, an instance registered for another
  product, or an answer for a different instance id (compared
  case-insensitively) refuse to boot; an unreachable Lab is only a warning.
  Billing attribution is unchanged (a key is billed when its group has an
  `account_ref`). The event is the Lab-owned v2 shape:
  `data.operation = "gateway"`, `data.units = {requests, tokens_in,
  tokens_out, tokens_estimated}`, `data.provider_cost_micro_usd` (the settled
  cost delta) and `data.description = "key <id> <start>..<end>"`; the group
  snapshot, `source`, `key_id` and `window` left `data`. The vendored schema
  also lists `systemone` as a lumen operation (the Lab's spec predates the
  decisions rename); LUMEN sends only `gateway`. The schema is vendored byte
  for byte at `contracts/vendor/lab/lab-events.schema.json` (the old
  `contracts/lab-events.schema.json` is gone) and CI fails on drift from
  `meilisearch/lab` once the `LAB_REPO_TOKEN` secret is set. An event the Lab
  answers with a `2xx` but keeps out of `accepted` is dropped 24 h after the
  first such answer, with an error log, `lumen_usage_events_dropped_total`
  and the starter alert `LumenUsageEventsDropped` (migration 0013 adds `usage_outbox.first_skipped_ms`, when that clock
  started, and `usage_outbox.dropped_ms`); a non-2xx answer or an
  unreachable Lab never starts or resets the clock, so an outage still never
  drops a bill.
- **Per-account scoping of the admin surface** (platform contract v2
  section 8.3): a shared hosted gateway serves many Lab accounts through one
  master key, so an `/admin/*` call carrying `X-Lumen-Account-Ref: <uuid>`
  now lists only the keys, groups and usage of groups with that
  `account_ref`, gets `404 LM-1003` on another account's key or group (or a
  key with no group), must create keys inside a group of that account and
  gets `account_ref` forced on a created group, and is refused with the new
  `403 LM-4005` on the platform-only routes (`/admin/provider-keys/*`,
  `/admin/providers/{name}/check`, `/admin/webhooks*`, `/admin/config*`),
  `/openapi.json`, `/health/providers` and `/metrics` (both open without
  the header, but they describe the whole platform). A malformed or
  repeated header is `400 LM-1001`, never read as unscoped. The header and
  every stored UUID `account_ref` are lowercase, so case never hides a
  group (migration 0014 lowercases UUID refs stored before; a ref that is
  not a UUID is kept as written). Without the header the master key is
  unchanged. New
  `GET /admin/groups/{id}` returns the record plus the live `spent_micro`
  and `budget_max_micro` the Lab's lease sync reads; it sets the lease with
  `PATCH /admin/groups/{id}` (`budget_max`) or `POST /admin/groups/{id}/grant`.
- `docs/openapi.yaml`: the gateway's HTTP contract (`/v1/*`, `/health`,
  `/health/providers`, `/metrics`, every `/admin/*` route), pinned by a test
  against the mounted router, and served at `GET /openapi.json` (master key)
  so a control plane can vendor it.
- Release engineering: `release.yml` no longer fails when the GitHub release
  is already published (the v0.5.0 image push was lost that way), pushes the
  image under the version tag first and moves `latest` only after the
  release is published. The `v0.3.0` tag referenced by older notes was never
  created; `v0.3.1` is the first 0.3 tag.
- `GET /health` reports the gateway version: `{"status": "ok", "version": "x.y.z"}`, still unauthenticated and I/O-free, so a control plane can display it (Lab QA F9).
- `POST /v1/decisions` (ADR 017): decision models from TypeSafe, Perplexity, OpenAI (`gpt-6-luna`), Ollama and Cloudflare, in the OpenAI or the TypeSafe format, answered in the format received. Cross-vendor fallback skips incompatible targets before any upstream call. See `docs/decisions/decisions.md`.
- Decisions hardening: TypeSafe-edge 400 messages never echo client values (a duplicate names only its key); a duplicate answer id from a TypeSafe-family upstream is a translation error (`LM-3002`) instead of keeping the last; rerank `UnsupportedInput` reasons no longer repeat the provider; a render failure is never billed; the `decisions_request` fuzz target replaces `systemone_request`; fewer copies and pre-sized buffers on the decisions request path (TypeSafe large passthrough 307 to 280 us).
- `typesafe` providers accept `decisions_path` and `forward_unknown_fields`, so any TypeSafe-format vendor (Liquid, Inception, Upstage, Kev) can be configured.
- Any decision model can be a rerank `remap` target; packing follows each target's limits.
- Metric `lumen_decision_refusals_total{model}`.
- Meilisearch Lab integration (ADR 015, `docs/operations/lab-integration.md`): opaque `account_ref` on budget groups and `external_ref` on keys (set on create/PATCH, `null` clears, filterable on the list routes; `account_ref` must be a UUID while `[usage_events]` is set), and opt-in, restart-only `[usage_events]` billing events. Each budget flush turns a billable key's newly settled cost (never in-flight reservations, never negative) into a signed `usage.recorded` event (wire shape and signature: the platform contract v2 entry above), stored in the same SQLite transaction as the spend and pushed to `{url}/internal/events` until the control plane lists it in `accepted`: batched, retried with capped exponential backoff (2 s to 5 min), never dropped while the Lab is unreachable (the 24 h rejection rule is in the contract v2 entry), delivered rows purged after 7 days, one bounded delivery attempt on shutdown. Periodic, shutdown and key-delete flushes share one function and one lock; deleted keys are retired until their last spend is billed. With billing on, `PATCH /admin/keys/{id}` with `group_id` and `PATCH /admin/groups/{id}` with `account_ref` flush first and answer `500 LM-5001` without changing anything if that flush fails. New metrics `lumen_usage_events_pending`, `lumen_usage_events_oldest_pending_seconds`, `lumen_usage_events_delivered_total` and `lumen_usage_events_failed_total{reason}`, alert `LumenUsageEventsStuck`, and a vendored event schema with a CI drift job (now `contracts/vendor/lab/lab-events.schema.json`, see the contract v2 entry). Migrations 0011 and 0012. With the block set, boot refuses a blank signing secret and any live group whose `account_ref` is not a UUID (the error lists the group ids), and `url` must carry no credentials, query or fragment. The delivered-row purge deletes in chunks of 5000, and gauges refresh at most every 10 s. New criterion bench `cargo bench -p auth --bench admit_settle` (admit + settle per request, recorded in `docs/perf-baseline.md`). Without the block nothing changes: no outbox rows, no sender, no outbound call.
- `PUT /admin/config/virtual_models/{id}` refuses a body holding a JSON `null` inside `when`, `overrides.set` or `overrides.default` (nested included), or any other value TOML cannot store, with `LM-1001` naming the field instead of a 500.
- Virtual-model validation caps a request at 64 flattened attempts (`MAX_ATTEMPTS`: a `fallback` or `split` sums its targets, a `switch` takes its largest branch) and stops descending at the nesting limit, so a DAG listing the same child many times per level, or a chain of thousands of models, is rejected with the model id instead of slowing every request or overflowing the stack.
- Criterion benches for the virtual-model decide phase (`cargo bench -p router --bench decide`): about 0.95 us per call (mean 926 to 975 ns across runs) for a 3-level plan with a regex rule, and about 60 ns for a foundation id called directly (decide plus the retain pass every handler runs; 142 ns before the direct-path fast paths).
- User guide `docs/virtual-models.md` (strategies, triggers, conditions, overrides, presets, Jev remaps, admin API, migration); the error catalogue, examples, README and `monitoring/lumen.toml` use virtual models instead of `fallbacks`.
- Jev as a reranker through a virtual-model remap: rerank templates with noul, score, composite and choice strategies plus a static context, and cross-capability fallback to a classic reranker.
- `lumen config migrate [--dry-run]`: rewrites per-model fallbacks and Jev rerank blocks into virtual models (file mode keeps a .bak; DB mode writes a new config version).
- Admin API: GET/PUT/DELETE /admin/config/virtual_models/{id} (percent-encode "/" in ids) and GET .../{id}/plan returning the resolved routing tree; deleting anything a virtual model references is rejected with LM-1001 naming the dependent.
- GET /v1/models lists virtual models ("virtual": true, description, modalities common to every reachable leaf); listed = false hides one.
- Virtual models (ADR 014): `[[virtual_models]]` with `single`, `fallback`, `split` and `switch` strategies, typed `fallback_on` triggers, `switch` conditions on budget group, metadata and request facts, per-target overrides and chat presets. Responses carry `x-lumen-route`; `usage_log.route` and `lumen_virtual_model_requests_total` record the path.
- Upstream context-length and content-policy refusals are classified from the error body. When no virtual-model target absorbs one, the client gets a provider-named client error with the upstream 4xx status: `LM-2012` (input longer than the context window) or `LM-2013` (content-policy refusal), `type: invalid_request`, instead of the `LM-3003` 502 that other upstream 4xx errors still return. A vendor error code counts only as the exact value of a `code`, `type`, `reason` or `status` field, so a parameter named `content_filter` or a longer code containing `context_length_exceeded` is not mistaken for a refusal; message phrases (Anthropic, Google, Bedrock, ...) still match.
- ADR 014: virtual models (foundation/virtual split, static routing, presets, SystemOne rerank remap).
- **Provider key check without inference.** `POST
  /admin/providers/{name}/check` (master key) verifies a provider's live
  credentials with one request to a free, authenticated endpoint of its kind
  (`GET /models`, OpenRouter `/key`, Cohere `check-api-key`, a Vertex AI
  OAuth token mint, a SigV4-signed Bedrock `ListFoundationModels`, ...), so
  no tokens are spent. It answers `200` with `key_valid` as
  `true`/`false`/`null` plus `reachable`, `http_status`, `latency_ms`,
  `endpoint` and `detail`; a rejected key is never reported as a gateway
  401, and the key is never echoed. Kinds with no known free endpoint
  (Jina, Voyage, Mixedbread, TypeSafe, Perplexity) report `null` without a
  request. Library: `Registry::check_key`, `BedrockProvider::check_key`,
  `VertexProvider::check_key`.

### Changed

- **Breaking (Lab billing):** `[usage_events]` requires `instance_id` (or `LAB_INSTANCE_ID`); the v1 event shape (`data.cost_micro_usd`, `data.tokens`, `data.group`, `data.source`, `data.key_id`, `data.window`) and the body-only `X-Lab-Signature` are gone. The Lab must run platform contract v2. This only affects builds from `main` after 0.6.1: no tagged release shipped the v1 events. Such a build may hold pending v1 rows; set them aside before upgrading, see "Upgrading a build from main with pending v1 events" in `docs/operations/lab-integration.md`.
- Dependency refresh (October 2026): toolchain to Rust **1.99.0** (from
  1.97.0), Docker builder to `rust:1.99-alpine` and runtime to
  `distroless/static-debian13`, and `Cargo.lock` moved to the highest
  compatible versions (tokio 1.53.2, hyper 1.12.0, tower-http 0.7.1,
  jsonwebtoken 11.1.0, aes-gcm 0.11.1, rand 0.10.3, tiktoken-rs 0.12.1, among
  others). Supersedes dependabot #167. Two majors stay held on purpose:
  `toml` stays on 0.8 to match the version figment 0.10 vendors, and
  `reqwest` 0.13 still needs its own ADR (its `rustls` feature pulls
  `aws-lc-sys` and swaps the bundled roots for the OS trust store).
- **Breaking (admin API):** an unknown or soft-deleted key or group id on `PATCH`/`DELETE /admin/keys/{id}`, `POST /admin/keys/{id}/rotate`, `POST /admin/keys/{id}/grant`, `PATCH`/`DELETE /admin/groups/{id}` and `POST /admin/groups/{id}/grant` is now `404 LM-1003` naming the id (was `400 LM-1001`), like every other admin lookup. `PUT /admin/provider-keys/{name}` for a provider the config document does not define is `404 LM-1003` and stores nothing (was `204`) (Lab QA F11).
- Key and group writes (create and `PATCH`, API and `lumen keys create`) refuse a blank `name`, a negative `budget_max`, `rpm_limit`, `tpm_limit` or `expires_at`, and a `budget_max` above `1e12` USD with `400 LM-1001` naming the field; they were stored as given (Lab QA F11).
- `DELETE /admin/config/providers/{name}` also forgets the provider's stored key, so a provider recreated under the same name no longer silently inherits it (Lab QA F11).
- **Breaking:** the capability `systemone` is renamed `decisions` in `GET /v1/models` and in the `capability` label of every metric. Config keeps accepting `systemone` with a boot warning; `lumen config migrate` rewrites it (and the remap strategy `noul` to `predicate`). `/admin/usage?capability=` matches old and new rows with either spelling; `group_by=capability` shows old rows as `systemone` and new rows as `decisions`. Update dashboards that filter on `capability="systemone"`.
- The remap strategy `noul` is renamed `predicate` (alias kept).
- Dependency refresh: `jsonschema` (auth dev-dependency, billing schema checks) 0.45 to 0.58; no code change needed.
- **Virtual keys and budget groups no longer false-share cache lines.** `KeyEntry` and `GroupEntry` are aligned to the destructive interference size (128 bytes on x86_64 and aarch64, 64 elsewhere, pinned by a compile-time assertion), so the request-path atomics of keys loaded back to back at boot, and a key's tail and its neighbour's `Arc` refcount, no longer share a line. Measured with the new `admit_settle_neighbour_keys_parallel` bench (8 threads, each on its own neighbouring key): 100.1 ns to 57.0 ns per admit+settle (-47 %), single-thread unchanged. Costs about 200 bytes of padding per key (184 to 384 bytes per allocation, about 2 MB per 10,000 keys), paid once at load.
- `GET /admin/config/providers/{name}` omits a model's unset `upstream_id` and prices instead of returning them as `null`, and no longer returns an empty `fallbacks` list.
- The request path takes one routing snapshot per request: the chat preset and the decision come from the same snapshot (a reload between them can no longer pair one config's preset with another's routing), and a foundation id called directly builds no routing facts and skips the retain pass.
- `tokenizer.mode = "accurate"` also matches a provider-prefixed model id on its last path segment, so a foundation model renamed by `lumen config migrate` (`openai/gpt-4o`) keeps exact BPE counts instead of falling back to the heuristic.
- Reading an upstream 400/403/413/422 error body for classification waits at most 500 ms; an upstream that sends the header and stalls the body is classified from the bytes read so far (or its status) instead of holding the request until the first-token timeout and failing over as a timeout.
- The `Debug` output of the virtual-model config types (presets, overrides, remaps, composite questions, criteria) and of the legacy `[providers.models.rerank]` block prints structure only (lengths, keys, counts, strategy names), never prompt, override or remap text; the admin virtual-model document and plan responses no longer implement `Debug`.
- The resilience executor follows per-link escapes (typed fallback triggers, ADR 014); plain chains behave exactly as before.
- Chat admission reserves the largest output cap (`max_tokens` or `max_completion_tokens`, whichever is larger) any attempt of the decision sends upstream once its overrides apply, so a target whose override raises the cap cannot run past a key or group budget on a small client value, and one that lowers it no longer causes a spurious 402/429.
- An embed target's `encoding_format` override now decides the response encoding (the serving attempt's effective value, not the client's).
- Jev remap scores are clamped to `[0, 1]`, and a non-finite score is a translation error (`LM-3002`) instead of a value that breaks sorting.
- `lumen config migrate` keeps the config file's permission bits (and, when allowed, its owner and group), and rewrites a symlinked config through the link instead of replacing the link with a regular file. The staging and backup files are created exclusively with the config file's mode set before any content is written, so a symlink planted at `config.toml.migrating` or `config.toml.bak` can no longer redirect a privileged run into overwriting another file, and the backup of a `0600` config is never world-readable.

### Fixed

- **OpenAI `developer` messages no longer fail on non-OpenAI upstreams (ADR 016).** A message with `"role": "developer"` (how Meilisearch chat sends its system prompt for the `openAi` source) reached Anthropic as a message role and failed with `LM-3003` (upstream 400). It is now treated as `system` everywhere the upstream has no such role: hoisted into `system` (Anthropic, Bedrock) or `systemInstruction` (Gemini, Vertex) in message order alongside `system` messages, sent as `system` to Cohere, and rewritten to `system` in place for Mistral, Azure, every OpenAI-compatible host (vLLM, Groq, Ollama chat, ...) and `kind = "openai"` pointed at a `base_url` other than `api.openai.com` (LiteLLM, llama.cpp). Only OpenAI itself receives it verbatim. Virtual-model presets count it as a client system prompt (`replace` removes it, `if_absent` sees it).
- **Upstream client errors are diagnosable from the log (ADR 016).** An upstream 4xx (except 429) whose JSON body carries a message string now logs a `warn` line `upstream returned an error` with `provider`, `status` and `upstream_error`: the vendor's own message string (for example Anthropic's `error.message`), cut before any echo of the request (pydantic `input`), with probable credentials redacted (including a value printed after `key`, `token`, `password`, ...) and at most 512 characters, under the same request span as the `request failed` line. Previously only the status was logged. A body without a message string is not logged at all, the body is still never returned to the client, and 5xx bodies are still not read. Filter target `lumen_providers::mapping` to drop the line (`docs/operations/logging.md`).
- `/health/providers` follows hot reloads: a provider added through `PUT /admin/config/providers/{name}` (or any reload) is listed as `unknown` and, with health checks on, probed from the next interval; a removed one disappears. The registry was only filled at boot (Lab QA F2).
- A provider added after boot gets its key from `PUT /admin/provider-keys/{name}` on the next reload. The reloader only re-read stored keys for the providers present at boot, so such a key applied only after a restart.

### Removed

- **Breaking:** `POST /v1/systemone` is removed; it now answers `404 LM-1003` like any unknown route. Send the same body to `/v1/decisions`, which detects the TypeSafe format and answers in it (`docs/decisions/decisions.md#migrating-from-v1systemone`). The TypeSafe SDKs call `/v1/systemone`, so they no longer work through the gateway. Upstream calls to TypeSafe-family vendors on their own `/v1/systemone` are unchanged (ADR 017 amendment).
- **Breaking (ADR 014):** per-model `fallbacks`, the `[providers.models.rerank]` block and the `rerank` capability on `typesafe` models are removed. A config using them fails validation with the equivalent `[[virtual_models]]` snippet (remap instructions and criteria show as a placeholder, so operator prompt text never reaches the boot error, the reload log or an admin `LM-1001` body; the migration copies the real text); run `lumen config migrate` (or `--dry-run`). Migrated foundation models are renamed `<provider>/<id>`, so `usage_log.model_used`, the Prometheus `model` label and the `x-lumen-model-used` response header of those models change (for example `gpt-4o` becomes `openai/gpt-4o`; the public id clients send is unchanged). A migrated model that declared several capabilities keeps only the first one under its old id; the others return `LM-2002` there until you add a virtual model for them (the migration prints each one; they still work through `<provider>/<id>`).

## [0.6.1] - 2026-09-29

### Added

- **Model release dates on `GET /v1/models`.** A model may declare
  `release_date = "YYYY-MM-DD"` (quoted, or as a bare TOML date) in its
  `[[providers.models]]` block (validated at load: an impossible or malformed date aborts startup or is
  refused by a reload). `GET /v1/models` and `GET /v1/models/{id}` then
  return it as `release_date` and as the OpenAI-compatible integer `created`
  (Unix seconds at midnight UTC), so clients can sort models by release.
  Both fields are omitted for an undated model rather than reporting a
  misleading epoch 0. Metadata only: it never affects routing.

## [0.6.0] - 2026-09-28

### Added

- **Jev as a reranker (ADR 013 amendment).** A `typesafe` model declaring
  `capabilities = ["rerank"]` serves plain `POST /v1/rerank` through a
  converter: the query becomes the SystemOne `state`, each document one
  `noul` question, and Jev's calibrated noul the `relevance_score`. An
  optional `[providers.models.rerank]` block sets the question
  (`instructions`, `criteria.true`, `criteria.false`); unset fields default
  to a generic relevance question. Documents are packed into as few upstream
  calls as Jev's context allows and run concurrently. Rerank cost now adds
  `cost_per_1m_input` on the token count to the search-unit price, so a
  token-priced reranker is billed per token (search-unit-only models are
  unchanged).

- **SystemOne capability and the TypeSafe (Jev) provider (ADR 013).** A
  fourth first-class capability, `systemone`, served at `POST /v1/systemone`
  with TypeSafe's own wire shape: a `state` plus named `noul` / `choice` /
  `score` questions in, one typed answer per question (with calibrated
  probabilities and `confidence`) out. The TypeSafe SDKs work through the
  gateway unchanged by pointing `TYPESAFE_BASE_URL` at LUMEN. New provider
  kind `typesafe` (bearer auth, default base URL `https://api.typesafe.ai`,
  `529 Overloaded` retried and failed over like any retryable 5xx).
  `state`, question bodies and answers are carried as raw JSON, so key order
  reaches Jev exactly as sent and a large state is never re-serialized. The
  documented question contract is validated at the edge: an empty
  `questions` map is the new `LM-2011` (400), any other malformed question an
  `LM-1001` naming it, both before any upstream call. Virtual keys, hard
  budgets, quotas, fallbacks, `usage_log` and `lumen_tokens_total` apply as
  for every other capability; token usage is upstream-reported when present,
  otherwise estimated over the state plus questions and flagged `estimated`
  (ADR 003). Price Jev with `cost_per_1m_input = 0.042` (output is free).
  `GET /admin/usage?capability=systemone` is accepted. Duplicate top-level
  keys and duplicate question ids are rejected; a malformed upstream `usage`
  block never fails a billed answer (it falls back to the flagged estimate).
  New `systemone_request` fuzz target and `systemone_request_pipeline_*`
  benches (~3 us typical, ~280 us at the 128 KB / 300-question maximum). A
  Jev-backed
  `/v1/rerank` is not included; design proposals for how a rerank model maps
  onto SystemOne questions, including per-tenant mappings, are in
  `docs/design/systemone-rerank-mapping.md`.

## [0.5.0] - 2026-09-26

### Added

- **Docs: config source modes (ADR 012, task 10 of the config-source-abstraction
  plan).** New `docs/operations/config-modes.md`: the
  `config_source = "file" | "db"` boot key, the boot-layer/dynamic-layer
  split and the db-mode boot-file contract, the full granular admin config
  endpoint table, the `If-Match`/boot-layer-guard write pipeline, first-boot
  empty-document behavior, `config_versions` retention (newest 50), and the
  file<->db migration procedures. `docs/errors.md` widens `LM-1001`
  (missing `If-Match`, restart-only key refusal, dependent-provider delete,
  provider name/body mismatch), `LM-1003` (unknown granular provider/section)
  and `LM-1004` (every config write in both modes, hash is source-verbatim).
  `config.example.toml` documents `config_source` at the top of the file,
  including the boot-only key set db mode enforces. `docs/backlog.md` gains
  the three items the design spec deferred: config history/rollback
  endpoints over `config_versions`, a `lumen config export/import` CLI, and
  per-model granular endpoints. README's `/admin/*` capabilities row now
  names the granular config surface and links the new doc.

- **End-to-end test coverage for the config source abstraction, both modes**
  (ADR 012, task 9 of the config-source-abstraction plan).
  New `crates/server/tests/config_source_e2e.rs`: a file-mode provider
  reroute (`PUT /admin/config/providers/{name}`) lands live against a real
  upstream with no restart; a db-mode cold start (empty stored document,
  `GET /health` 200, chat `LM-2001`) installs its first config through
  `PUT /admin/config` and starts routing, still with no restart; a stale
  `If-Match` after a successful db-mode apply is `LM-1004`; an external
  (human/GitOps) edit to a file-mode config on disk makes an `If-Match`
  taken before that edit stale; and neither a whole-document nor a granular
  db-mode `PUT` ever writes a resolved provider secret into
  `config_versions` - only the `api_key_env` name, verified by querying the
  table directly. Also adds the db-mode regression test for
  `PUT /admin/config/auth` deferred from task 8's review: the 5-knob merge
  does not trip the boot-layer guard in db mode.

- **Granular admin config endpoints** (ADR 012, task 8 of the
  config-source-abstraction plan). New routes under the master-key-gated
  `/admin/config` surface, all sharing the existing `PUT /admin/config`
  pipeline (apply-lock, `If-Match`, boot-layer guard, full validation,
  persist, hot reload) so a granular edit can never produce a document a
  restart would refuse: `GET /admin/config/providers` (name + kind summary
  list), `GET`/`PUT`/`DELETE /admin/config/providers/{name}` (a single
  provider's full config; `PUT` requires the path name to match the body's
  `name`; `DELETE` on a provider still referenced by another model's
  fallback chain is refused with `LM-1001` naming the dependent model), and
  `GET`/`PUT /admin/config/{section}` for `resilience`, `tokenizer`,
  `image_fetch`, `webhooks` and `auth` (a new `AuthDynamicKnobs` type
  covering only the 2 hot-reloadable `[auth]` fields, `flush_interval_ms`
  and `retention_days` - the boot-layer `[auth]` keys are rejected 400 if a
  `PUT` body names one). An unknown provider name or section is `LM-1003`
  (404), the same style every other per-entity admin lookup uses.
  `crates/server/src/config_edit.rs` gains `replace_auth_knobs`, a
  field-level merge into the existing `[auth]` table that leaves
  `enabled`/`db_path` untouched.

### Changed

- **Internal: `toml_edit`-based config document editors** (ADR 012, task 7 of
  the config-source-abstraction plan). New `crates/server/src/config_edit.rs`
  module: pure text-to-text `upsert_provider`, `delete_provider`,
  `replace_section` and `provider_names`, built on `toml_edit::DocumentMut`
  instead of `toml::Value`, so an edit preserves every comment and formatting
  choice outside the table it touches. Backs the granular per-resource
  admin config routes (`/admin/config/providers/{name}`,
  `/admin/config/{section}`).
- **`GET`/`PUT /admin/config` now work in both config-source modes** (ADR 012,
  task 6 of the config-source-abstraction plan). Both routes read and write
  through `ConfigContext`/`ConfigSource` instead of the file-only code path:
  `GET` returns the current dynamic document and its hash in either mode (DB
  mode: the empty string and its hash before the first `PUT`); `PUT` runs a
  new boot-layer guard (`boot_layer_diff`) before validating and persisting a
  candidate, refusing with `LM-1001` (400, naming the changed keys) any
  attempt to change a restart-only field (`server.*`, `log_format`,
  `auth.enabled`, `auth.db_path`, `config_source`) - those only take effect on
  a restart, and this route promises everything it accepts applies
  immediately. File mode keeps its previous behavior (an unchanged
  boot-layer block still passes; `If-Match` semantics, staged write and
  `.bak` backup unchanged). DB mode's admin surface, previously an
  unconditional 500, is now fully supported. `AppState::config_apply_lock`
  is now a `tokio::sync::Mutex` (was `std::sync::Mutex`), since the apply
  pipeline holds it across the async `ConfigSource`/`ConfigContext` calls.
- **Internal: `ConfigSource` trait + `FileSource`** (ADR 012, task 1 of the
  config-source-abstraction plan). Extracted the file read / staged-write
  machinery (`config_hash`, unique `.tmp` staging, `.bak` backup, atomic
  rename) out of `admin::apply_config_document` into a new
  `crates/server/src/config_source.rs` module, behind an async `ConfigSource`
  trait with a compare-and-swap `persist`. `admin.rs` calls `FileSource`
  today; no observable behavior change (`PUT /admin/config` still checks
  `If-Match` before touching disk at all, still validates before staging
  anything permanently, same `.bak` naming, same 412 `LM-1004` on a stale
  `If-Match` - including when the submitted body is also invalid TOML).
  The SQLite-backed `DbSource` sits behind the same trait.

### Fixed

- **rustls bumped to 0.23.45 for RUSTSEC-2026-0285**: rustls accepted TLS 1.3
  handshake messages sent across an encryption-level boundary (e.g. a
  plaintext `EncryptedExtensions` in the same record as the `ServerHello`)
  instead of rejecting the connection. The transcript stays authenticated,
  so a handshake cannot be altered, but the `audit` CI job fails on it.
  Lockfile-only (`rustls-webpki` moves to 0.103.15 with it).

- **Every setting the admin config API accepts now applies live** (ADR 012).
  `[tokenizer]` and `[image_fetch]` were saved by an admin write but only
  took effect after a restart; a hot reload now swaps both (the tokenizer is
  rebuilt only when its mode changes). `[telemetry]` and the usage-log
  channel knobs (`usage_channel_capacity`, `usage_batch_max`,
  `usage_flush_ms`) cannot change while running (the metric label set and
  the channel are fixed at startup), so they are now boot-layer: the admin
  API refuses to change them (`400` `LM-1001`) instead of accepting a value
  that never applied, `/admin/config/telemetry` is gone, and
  `/admin/config/auth` covers only `flush_interval_ms` and `retention_days`.
  In db mode these keys now live in the boot file.
- **Docs brought in line with the code**: the config and deployment guides
  now cover db mode, `metrics.md` lists `lumen_token_breakdown_total`, and a
  shipped backlog item is marked resolved.

- **Config source review fixes** (ADR 012). The db-mode config write
  (`config_versions` compare-and-swap) now runs in a `BEGIN IMMEDIATE`
  transaction: the default deferred transaction failed with "database is
  locked" whenever the usage-log writer or budget flusher wrote to the same
  file at the same moment, turning db-mode config writes into intermittent
  500s. A stored document carrying any boot-layer key is now refused on the
  read side too (boot and every reload), so a hand-edited or restored row
  can no longer silently rebind the server port or override the boot file.
  Granular config writes now patch the document loaded under the apply
  lock, not a copy read before it. Granular edits accept the inline TOML
  forms (`auth = { ... }`, `providers = [{ ... }]`) instead of failing with
  a 500. `PUT /admin/config/webhooks` accepts `null` to remove the block.
  The boot-layer diff now compares every `[server]` field generically.

- **DB mode refuses every boot-layer key in the dynamic document, even one
  set to its built-in default** (ADR 012, final-review fix). Previously a
  `PUT /admin/config` (or granular) candidate carrying a boot-layer key
  whose value happened to equal the compiled-in default (`[auth]
  enabled = false`, `[auth] db_path = "lumen.db"`, `[server] port = 8080`,
  ...) slipped past the boot-layer guard, persisted into `config_versions`,
  and - because the stored document merges over the boot file at startup -
  could refuse the next restart (auth re-assertions) or silently repoint a
  boot setting. A new `ensure_dynamic_only` check now rejects any such key
  with `LM-1001` naming it, restoring the invariant that a document the
  API accepts always survives a restart; pinned by a real-restart e2e test.
  The file->db migration procedure in `docs/operations/config-modes.md`
  now includes the required strip-the-boot-keys step. Also retired the
  dead `reload::validate_candidate` (superseded by
  `ConfigContext::validate_document` since the task 6 rework) and its
  stale doc-comment references.

- **`GET /admin/config` reports each provider's key source.** The response
  gains a `key_sources` map, provider name to `env`, `stored`, `missing` or
  `not_required`, resolved with the same precedence as startup and hot reload
  (a set `api_key_env` variable wins, a key stored via
  `PUT /admin/provider-keys/{name}` back-fills an unset one). Operators can see
  which providers would come up keyless without reading secrets: only stored
  key names are queried, nothing is decrypted, and the key itself is never
  returned.

## [0.4.0] - 2026-08-26

### Added

- **Outbound webhooks for budget events** (ADR 011 and its 2026-08-26
  amendment, closes #146). LUMEN can POST `budget.threshold`,
  `budget.exhausted`, `key.disabled`, `key.rotated` and `key.deleted` events
  to a billing backend, so a prepaid-credits control plane can auto-recharge
  through `POST /admin/keys/{id}/grant` *before* a customer hits a 402
  `LM-4001`, instead of polling for it. Both budget events cover keys and
  budget groups (ADR 009).
  - **Absent by default**: with no webhook configured the gateway makes no
    outbound call to anything but its configured providers, and does not even
    register a webhook metric. Webhooks require `auth.enabled = true`.
  - **Never on the request path**: a crossing is detected by comparing the
    armed thresholds on the atomic budget settle that already happens per
    request, then queued with a non-blocking `try_send` into a bounded
    channel drained by a background task. A full queue drops the event and
    counts it (`lumen_webhook_dropped_total`) rather than slowing a request.
  - **Edge-triggered**: a threshold fires once per budget epoch, not once
    per request beyond it; a grant that buys headroom re-arms the thresholds
    it drops below. `budget.exhausted` fires on the first refusal only.
  - **Billing-grade delivery**: hex HMAC-SHA256 over the exact request body
    in `x-lumen-signature`, a per-event `x-lumen-event-id` stable across
    retries, and at-least-once delivery with jittered exponential backoff.
    Payloads carry accounting facts only: never a plaintext key, never client
    metadata, never prompt or response content.
  - **Configured either declaratively or over HTTP.** A `[webhooks]` config
    block serves a GitOps deployment; the admin API serves a control plane
    that can neither restart the gateway nor edit its environment:
    `GET`/`PUT`/`DELETE /admin/webhooks` and
    `PUT`/`DELETE /admin/webhooks/signing-key`, master-key gated like the
    rest of `/admin`. Settings written through the API are stored and **win**
    over the block, and a stored `DELETE` wins too, so neither is undone by
    the next reload. `GET` reports the source (`database` / `config` /
    `none`), the signing state, and never the secret.
  - **Every field is editable at runtime**, `channel_capacity` included: an
    apply rebuilds the queue while the previous sender drains what it had
    already accepted. Webhooks can also be enabled from scratch on a gateway
    that booted without a block, because the queue, sender task and
    Prometheus collectors are created on first enable. The only thing no
    reload can do is observe a newly set environment variable, which a
    running process cannot.
  - **The signing secret** comes from the environment variable named in the
    settings when it is set, and otherwise from
    `PUT /admin/webhooks/signing-key`, which seals it with AES-256-GCM under
    the master key exactly like `PUT /admin/provider-keys/{name}`. It is
    redacted in `Debug`, zeroized on drop, and returned by no route. A named
    variable this process cannot resolve, with nothing stored, is refused
    rather than silently downgraded to unsigned delivery.
  - Shutdown cancels the sender without draining, so a sick receiver can
    never delay shutdown.
  - New metrics: `lumen_webhook_queued_total`, `lumen_webhook_sent_total`,
    `lumen_webhook_dropped_total`, `lumen_webhook_retries_total`,
    `lumen_webhook_dead_total` and the `lumen_webhook_delivery_seconds`
    histogram.
  - New migration `0008_webhook_config.sql`: a single-row `webhook_config`
    table plus a `webhook_secret` table holding only ciphertext.
  - `WebhooksConfig` is now `lumen_auth::events::WebhookSettings`
    (re-exported under the old name), so one type and one validation
    implementation serve the TOML block, the `PUT` body, the database row and
    the delivery pipeline.
  - Documented in `docs/operations/keys-budgets.md` (creating a webhook
    through the API, payload shape, signature verification, guarantees) and
    `config.example.toml`.

### Changed

- **Upstream HTTP/2 and connection keepalive.** The shared provider client
  now enables reqwest's `http2` feature: where the upstream offers h2 via
  ALPN (the hosted providers all do), concurrent requests multiplex over a
  few connections instead of paying one TCP+TLS handshake per in-flight
  request; h1-only upstreams (Ollama, TEI) are untouched by ALPN fallback.
  The client also sends h2 keepalive pings (30 s interval, 10 s timeout,
  including while idle) and TCP keepalive (60 s) so a silently dead pooled
  connection (NAT reap, upstream restart) is detected in seconds instead of
  stalling the next request on it.


- **Docs: README admin row and a maintainer release guide.** The README API
  table's `/admin/*` row now lists all five verbs and names what the surface
  actually covers (keys, budgets, usage reporting and export, provider-key
  rotation, config read/apply); it had not been updated since before ADR 010.
  CONTRIBUTING.md gains a "Cutting a release" section documenting the
  draft-first pipeline and the immutable-release rules (no post-publish asset
  uploads; deleting a published release permanently retires its tag name, so
  a broken release means cutting the next patch version, never re-tagging).

### Fixed

- **Streaming latency: `TCP_NODELAY` on accepted client connections.** axum
  does not set the flag and the kernel default leaves Nagle's algorithm on,
  so every small SSE frame the gateway wrote could stall in the send buffer
  waiting for the previous packet's delayed ACK (tens of ms per frame on a
  real network). A streaming completion is hundreds of small frames, so the
  stalls compounded into a severalfold slowdown of end-to-end streaming time
  versus direct-to-provider; the loopback bench harness could not see it
  (no delayed-ACK stalls on localhost). The serve path now sets
  `TCP_NODELAY` on every accepted socket (the upstream leg already had it
  via reqwest's default), matching the direct-to-provider baseline.


- **Self-sustaining config hot-reload loop.** The reload watcher is armed on
  the config file's parent *directory* (a file-level watch does not survive a
  rename-replace), and `notify`'s inotify backend arms that watch with a
  0xfee mask that includes `IN_OPEN`. Because a reload itself *opens* the
  config file to re-read it, every reload scheduled the next one: one reload
  per 250 ms debounce window, roughly four a second, indefinitely, clearable
  only by a process restart (`systemctl reload` did not help). Any process
  merely *reading* the config file started it, including LUMEN's own
  `lumen --check-config`, documented as the safe pre-reload validation step,
  and `lumen keys list`. Observed on a production box: 16 days of looping,
  3h45m of CPU burnt and 4.0 GB of journal. Reload now filters watcher events
  by kind as well as by path: non-mutating accesses (`IN_OPEN`, reads,
  read-only closes) never schedule a reload, while content and rename events,
  `IN_CLOSE_WRITE` included, still do. Filtering on `notify`'s event kind
  rather than on an explicit inotify mask keeps this backend-agnostic. Hot
  reload is unchanged otherwise: a genuine config change still triggers
  exactly one reload.

## [0.3.1] - 2026-08-25

v0.3.0 was published without binaries (see below) and, releases being
immutable, could not be repaired: its release was deleted and GitHub retires
the tag name of a deleted immutable release permanently. v0.3.1 is therefore
the first installable 0.3 release; it contains everything in 0.3.0 plus the
pipeline fix.

### Fixed

- **Release pipeline: draft-first asset uploads.** GitHub's immutable releases
  reject any asset upload after publication, which left v0.3.0 published with
  zero binaries: the workflow created the release first and attached tarballs
  after. The release is now created as a draft, binaries and checksums attach
  to the draft, and a final `publish` job flips it public only after verifying
  all four assets are present. Re-runs are idempotent while the release is a
  draft, and a re-run against an already-published tag fails fast with a clear
  error instead of a confusing upload rejection.

## [0.3.0] - 2026-08-25

### Changed

- **Dependency major bumps: rand 0.10, aes-gcm 0.11, jsonwebtoken 11, notify 8,
  base64 0.23, prometheus 0.14, criterion 0.8** (supersedes dependabot PRs
  #126-#137). rand 0.10 moved `RngCore` out of the crate root and `fill_bytes`
  onto the `Rng` trait. aes-gcm 0.11 deprecated `Array::from_slice`: key and
  nonce construction now use the infallible `From<[u8; N]>` conversions, and
  `MasterKey::open` converts the split-off nonce with `TryFrom` instead of
  risking a panic. jsonwebtoken 11, notify 8, base64 0.23, prometheus 0.14 and
  criterion 0.8 needed no source changes. Note base64 0.23 adds `simd-unsafe`
  to its default features, so the default build now carries its SIMD fast
  paths. Also refreshes the GitHub Actions pins (actions/checkout 7,
  docker/login-action 4, docker/setup-qemu-action 4, actions/deploy-pages 5,
  actions/upload-pages-artifact 5). reqwest 0.13 is deliberately held back:
  its `rustls` feature pulls aws-lc-sys (vendored C crypto, needs cmake) and
  swaps the bundled webpki-roots for the OS trust store, which conflicts with
  the pure-Rust rustls-only mandate and risks the aarch64-musl cross-builds.
- **MSRV raised to 1.94, and the MSRV job now actually tests it.** The declared
  floor had drifted: sqlx 0.9 requires rustc 1.94, so `rust-version = "1.88"`
  was already unbuildable. CI missed it because `rust-toolchain.toml` pins the
  floating `stable` channel, and a toolchain file outranks the default that
  installing 1.88 set, so the job silently checked stable. The step now sets
  `RUSTUP_TOOLCHAIN` explicitly, which outranks the toolchain file. The bump
  also ungated `clippy::duration_suboptimal_units` (1.94 stabilized
  `Duration::from_mins`), which fired on ~45 timeout and backoff sites; it is
  allowed at the workspace level alongside the other pedantic exemptions,
  because those durations mirror a config surface expressed in seconds and
  milliseconds.
- **Dependency major bumps: sqlx 0.9, jsonwebtoken 10, hmac 0.13, sha2 0.11**
  (supersedes dependabot PRs #115-#120). sqlx 0.9 rejects dynamic SQL strings
  at compile time: the two admin list queries now select between two static
  statements, and the audited `usage_summary` builder (fixed fragments only,
  every caller value a bind) opts in via `AssertSqlSafe`. jsonwebtoken 10
  requires an explicit crypto backend: `rust_crypto` (pure Rust, keeps the
  rustls-only, no-OpenSSL policy). hmac 0.13 / sha2 0.11 (digest 0.11) moved
  HMAC construction from `Mac::new_from_slice` to `KeyInit::new_from_slice`
  in the SigV4 signer. No behavior change; all suites pass unchanged.

### Added

- `KeyStore::usage_export`: cursor-paginated raw `usage_log` read, ordered by
  primary key so pages cannot skip or repeat rows while new requests land
  (ADR 010).
- `GET /admin/usage/export`: cursor-paginated raw usage rows, so a control
  plane can build its own multi-dimensional view instead of making one
  aggregate call per dimension (ADR 010).
- `GET /admin/config`: returns the config file verbatim with a BLAKE3 content
  hash. The file, never a re-serialisation of the merged in-memory config, so
  environment overrides are never written back into it (ADR 010).
- `PUT /admin/config`: apply a config document remotely. The submitted
  document is validated in a staging file before an atomic rename, so a
  rejected apply never touches the live file; `If-Match` guards against two
  operators losing an edit, and the previous document is kept as `.bak`
  (ADR 010).
- **Time to first bit, measured on the bench.** Two additions, one per
  bench layer. (1) The k6 head-to-head report (`bench/run.sh`) now surfaces a
  time-to-first-byte table per target (k6's built-in `http_req_waiting`:
  request fully written to first response byte; added TTFB = gateway − direct).
  The metric was always recorded in every `*.summary.json`, so the table is
  derivable retroactively for committed runs - `docs/perf-baseline.md` now
  shows it for the recorded baseline. (2) A new `stream_ttfb` criterion bench
  (`cargo bench -p server --bench stream_ttfb`) measures what stock k6 cannot:
  streaming time-to-first-chunk over real sockets, the same `stream: true`
  request timed direct-to-upstream vs through the full LUMEN stack, the
  difference being the gateway's added first-bit latency on the streaming
  path. A companion integration test pins the property the bench quantifies
  (first upstream SSE frame reaches the client while the upstream tail is
  verifiably still held back - gated, not sleep-based). k6-side streaming
  TTFT under load needs a body-aware client (xk6-sse); noted in
  `docs/backlog.md`.
- **Atomic budget grant routes** - ADR 009 amendment. `POST
  /admin/keys/{id}/grant` and `POST /admin/groups/{id}/grant` take
  `{"amount": <USD>}` and raise `budget_max` as an atomic increment on both
  the database (`budget_max = budget_max + ?`) and the live in-memory entry
  (`fetch_add`), so concurrent top-ups from a billing control plane never
  lose an update the way read-modify-write PATCHes can. Immediate effect,
  no reload; spend and quotas untouched. Refused with 400 `LM-1001` for a
  non-positive, non-finite or oversized amount (single grants cap at 1e12
  USD so the stored f64 can never sum toward an accidental *unlimited*),
  an unknown or deleted id, or a capless (`budget_max` NULL) target - set
  a cap with a PATCH first. Grants are not idempotent: a timed-out call
  may have landed, verify with a GET before retrying.
- **Shared parent budgets (budget groups)** - ADR 009. A budget group is a
  named pool any number of virtual keys can belong to; admission now checks
  the key's own budget AND the group's shared pool, both in per-process
  memory before any upstream call, with the same reserve/settle/refund
  semantics (and ADR 007 rollback guarantees) as per-key budgets. Both
  refusals stay 402 `LM-4001`; the message text discloses which scope
  refused (`GatewayError::BudgetExceeded` gained a `scope` field -
  key-scope message unchanged). New admin surface: `POST`/`GET
  /admin/groups`, `PATCH`/`DELETE /admin/groups/{id}` (soft delete, refused
  while active member keys exist), `group_id` on key create, tri-state
  `group_id` on key patch (absent = unchanged, `null` = leave, string =
  join), `lumen keys create --group-id`. Usage rows (refusals included)
  carry `group_id`; `GET /admin/usage` gains `group_by=group_id` and a
  `group_id` filter. Groups flush, reload and survive crashes exactly like
  key budgets (migration `0007_budget_groups.sql`). Motivating pattern:
  prepaid credits per customer with one key per project - one group per
  customer, top up the group, no chunk allocation.
- **Operator docs for the questions an SRE asks first.** `deployment.md`
  gains four sections: *Scaling and high availability* (the honest v1
  constraint: with auth enabled, budgets and RPM/TPM quotas are enforced in
  per-process memory over a per-node SQLite file, so N replicas silently
  multiply every limit by N - one active instance is the supported shape,
  Postgres backend is the v2 lift; with auth off the gateway is a stateless
  proxy and scales freely), *Shutdown and restarts* (SIGTERM/SIGINT drain
  in-flight requests up to 30 s; a clean shutdown flushes accounting with
  zero loss, a crash loses at most `flush_interval_ms`; systemd
  `TimeoutStopSec` / Kubernetes `terminationGracePeriodSeconds` guidance),
  *Backups* (WAL-safe `sqlite3 .backup` live, cold copy with sidecars, the
  `LUMEN_MASTER_KEY` pairing, what is unrecoverable), plus a hardened
  systemd unit and reverse-proxy snippets (Caddy; nginx with
  `proxy_buffering off` so SSE streams token by token). Two new book
  pages: [Logging](docs/operations/logging.md) (`RUST_LOG` filtering,
  `log_format = "pretty" | "json"`, what is never logged) and
  [Upgrades](docs/operations/upgrades.md) (auto-run forward-only
  migrations, back up before upgrading, what SemVer promises pre-1.0 per
  surface: API, `LM-xxxx` codes, config keys, metric names).
- **Starter Prometheus alert rules in the monitoring rig**
  (`monitoring/prometheus/alerts.yml`, loaded via `rule_files`): the
  failure modes the gateway keeps deliberately silent on the request path
  now have alerts - usage-log rows shed under pressure, rejected config
  reloads, circuit breakers open 2m+, probe-down providers, and a 5%
  upstream 5xx ratio. `metrics.md` documents the same list as "what to
  alert on".
- **Contributor surface under `.github/`.** Issue forms for bug reports,
  feature requests and questions (their dropdowns mirror the `area:` /
  `scope:` label taxonomy from CONTRIBUTING.md, and blank issues are
  disabled in favor of the forms plus direct links to the docs site and
  private vulnerability reporting), a pull-request template that is the
  Definition-of-Done checklist, weekly Dependabot updates for cargo (root
  and fuzz workspaces, minor/patch bumps grouped) and GitHub Actions, and a
  CODEOWNERS file routing review to the maintainer.

### Fixed

- **h2 bumped to 0.4.18 for RUSTSEC-2026-0258**: h2 accepted and queued empty
  DATA frames without limit, so a stream that was never drained could grow
  memory without bound or panic on length overflow. h2 is a transitive
  dependency through hyper; the advisory is patched in 0.4.16.
- `PUT /admin/config` no longer leaves a partially written staging file behind
  when the write or its fsync fails (a full disk is the realistic trigger). The
  cleanup guard is now armed before the file is created rather than after the
  write completes, so the failure window it was meant to cover is actually
  covered.

- **`PUT /admin/config` no longer leaks the staged file's path on a TOML
  parse rejection.** `ConfigError::Parse`'s message was `figment::Error`'s
  own `Display` verbatim, which appends `" in {source} {name}"` naming the
  file figment actually read - the staged `.tmp` file during a `PUT`, never
  anything the operator wrote. `Config::load` now reconstructs the message
  structurally from `figment::Error`'s public fields instead, dropping that
  trailing fragment while keeping the offending line/column/field. A prior
  fix scrubbed the (hand-written, path-free) validation-failure message but
  missed this one, since the regression test that would have caught it
  happened to exercise validation rather than a genuine parse error.
- **A rejected `PUT /admin/config` apply now leaves a real trace in the
  gateway's own logs.** A code comment claimed `ApiError`'s `IntoResponse`
  "logs `%err` regardless of what is returned to the client"; it does not -
  a non-5xx response only logs `code`/`status`, at `debug`. A rejection
  (stale `If-Match`, invalid TOML, or a registry-build failure) now logs
  the full detail, staged path included, at `warn`, from the config-apply
  path only (no change to `ApiError`'s general 4xx logging).
- **`PUT /admin/config` no longer widens the config file's Unix
  permissions.** Staging always creates the temp file at `0o666 & !umask`,
  and the live file inherited that mode on rename rather than the
  original's - an operator-hardened `0600` config became `0644` (or looser)
  on the first successful apply. The staged file's mode is now copied from
  the live file before the rename (a no-op on non-Unix targets).
- **Hot reload could die silently after the first `PUT /admin/config` when
  the gateway was started with a bare config filename** (`lumen --config
  lumen.toml`, no directory component - the quickstart's own form). The
  file watcher fell back to watching the file itself in that case; a later
  rename-replace (what `PUT /admin/config` and any GitOps sync both do)
  unlinks the watched inode, most visibly under inotify, while the boot log
  still claimed hot reload was armed. It now falls back to watching the
  current directory instead, mirroring the identical fallback already used
  for fsyncing the config directory after an apply.
- **`GET /admin/usage/export` now echoes its effective `since`/`until`**,
  matching `GET /admin/usage`. Without this, a console paginating a backlog
  with no explicit window was filtering each page against a "24 hours
  before now" window recomputed independently on every call - a window that
  moves while it pages through, corresponding to no nameable range.
- **ADR 010's audit-logging claim corrected to match what the gateway
  actually records.** The ADR stated every `PUT /admin/config` call "is
  audit-logged with the acting identity"; the gateway has no acting identity
  to log (ADR decision 4 delegates that to the console, behind the reverse
  proxy), and previously logged one identity-free line with no other detail.
  A successful apply now logs the old and new content hashes at `info`
  (hashes only, never content); rejections are covered by the warn-log fix
  above. The ADR sentence now describes this instead of the identity claim.
- **Documentation: `PUT /admin/config` operator guidance filled in.**
  `configuration.md` now warns that a `204` does not mean every field took
  effect without a restart (names the restart-only set), and adds a
  security note that `api_key_env` accepting any environment variable name
  means the master key is now equivalent to filesystem write access on the
  gateway host plus read access to its entire process environment, once
  remote config apply is enabled - mitigations: a separate master key per
  gateway, a private-network-only admin surface, and the read-only config
  mount opt-out. `deployment.md` cross-references it and notes that an
  atomic apply replaces a symlinked config path with a regular file.
- **`.dockerignore` keeps local secrets and non-build content out of the
  image build context.** `.env` files, `config.local.toml`, SQLite
  artifacts, `fuzz/`, mdBook output, `examples/` and `monitoring/` are now
  excluded from `COPY . .`; none of them are needed to build the binary,
  and env files must never reach an image layer or the builder cache.
- **The `no-em-dashes` CI job now scans every tracked text file.** The old
  extension allowlist (md/rs/toml/yml/yaml/txt) structurally missed `.sql`,
  `.json`, `.sh` and `.py`, which is how migration 0001 shipped with an
  em-dash on its first line (fixed in 0.2.0). The check is inverted to
  `git grep` over all tracked files (binaries skipped) minus explicit
  exclusions: `Cargo.lock`, `LICENSE`, and the verbatim third-party output
  under `bench/results/`.
- **`PUT /admin/config` no longer fails an otherwise-valid apply just
  because the config file lives on a filesystem with no Unix permission
  model** (CIFS/FAT-style mounts, some FUSE layers). Preserving the live
  file's permissions across the staged-file rename is now best-effort,
  matching how the same route already treats the parent-directory fsync: a
  `chmod` failure is logged at `warn` and the apply proceeds, rather than
  being turned into a 500. On a filesystem with no permission bits, there
  was never a permission to widen, so there is nothing to protect by
  refusing the apply. The Unix happy path (an operator-hardened `0600`
  config surviving an apply) is unchanged and stays covered by its own
  test.

## [0.2.0] - 2026-07-21

### Added

- **Release pipeline hardening.** `release.yml` no longer ships untested
  code: a full gate job (fmt, clippy pedantic, workspace tests) must pass on
  the tagged commit before binaries build or the image pushes. Every release
  tarball now gets a `.sha256` checksum file attached alongside it
  (verification documented in the installation guide), and the GitHub Release
  body is generated from this changelog's section for the tag; the job fails
  if the section is missing, so a release can never again ship with empty
  notes.
- **MSRV check in CI.** A new `msrv` job runs
  `cargo check --workspace --locked` on Rust 1.88 for every push and pull
  request, so the published MSRV can no longer drift from what the committed
  `Cargo.lock` actually needs.
- **Route-not-found error envelope** (issue #88). Requests matching no route
  (trailing-slash, extra-segment and other near-miss paths) used to return a
  bare, empty-body 404 outside the LM envelope, and bypassed the virtual-key
  auth layer. A `Router::fallback` now answers every such miss with the new
  stable `LM-1003` route-not-found code (404, `type: invalid_request`),
  documented in `docs/errors.md`. The fallback sits outside the auth layer on
  purpose: an unmatched path answers 404 even when auth is enabled, which
  leaks no more than the bare 404 it replaces (it names no path and discloses
  no route), while a matched `/v1` route without a key still returns 401
  `LM-4004`. `/health` latency isolation and `/metrics` are unchanged.
- **`frequency_penalty` / `presence_penalty` on translated chat providers**
  (issue #91). Both fields rode `ChatRequest.extra` and were silently dropped
  (even in strict mode) on the translated kinds. They now map natively onto
  `generationConfig.frequencyPenalty` / `presencePenalty` for `google` and
  `vertex_ai`, and pass through to Cohere v2's own `frequency_penalty` /
  `presence_penalty` fields; a non-numeric value is dropped, not guessed. On
  `anthropic` and `bedrock` (no Converse/Messages equivalent) they join the
  unsupported-field lists, so strict mode rejects them with an honest 400
  (`LM-1001`) before any upstream call and lenient mode drops them with a
  `debug` trace, consistent with the `response_format` / `seed` handling.
  Provider matrix in `docs/providers.md` updated.
- **AWS Bedrock embeddings** (issue #95). The `bedrock` provider is no longer
  chat-only: a model declaring `capabilities = ["embed"]` now builds and serves
  `POST /v1/embeddings` for two families via per-model `InvokeModel`, reusing
  the existing SigV4 signing and region resolution from the chat path. Amazon
  Titan (`amazon.titan-embed-text-v2:0` and predecessors) embeds one text per
  call (the gateway loops and reassembles in order; Titan v2 honors
  `dimensions`), and Cohere Embed on Bedrock (`cohere.embed-english-v3`,
  `cohere.embed-multilingual-v3`) embeds a batch with a defaulted/overridable
  `input_type`. Token usage follows ADR 003 (Titan's `inputTextTokenCount`,
  Cohere's `x-amzn-bedrock-input-token-count` header, else a local estimate at
  the edge). Pre-tokenized and image inputs are rejected before any upstream
  call. The `bedrock` fixtures join the shared embed conformance suite
  (nominal, batching, 429/5xx, malformed body, cancellation).
- **Cached and reasoning token breakdown** (issue #99). The core `Usage`
  struct now carries optional OpenAI-compatible `prompt_tokens_details`
  (`cached_tokens`, plus a Lumen `cache_creation_tokens` extension) and
  `completion_tokens_details` (`reasoning_tokens`), so upstream-reported
  breakdowns are no longer silently dropped during translation. The OpenAI
  translator passes the nested details through verbatim; the Anthropic
  translator maps `cache_read_input_tokens` to `cached_tokens` (same read/hit
  semantics) and keeps `cache_creation_input_tokens` in the distinct
  cache-write slot (a write, with no OpenAI equivalent), on both the
  non-streaming and streaming paths. The breakdown surfaces consistently on
  all three ADR 003 sinks: the response body (OpenAI-compatible nested shape),
  a new low-cardinality `lumen_token_breakdown_total{capability, model,
  provider, kind}` Prometheus counter (a subset of `lumen_tokens_total`), and
  three nullable `usage_log` columns (`cached_tokens`, `reasoning_tokens`,
  `cache_write_tokens`, migration `0006_token_breakdown.sql`). Following the
  "never zero, never invented" rule, an absent breakdown stays `None`/omitted
  everywhere rather than a fabricated 0, and a locally estimated count carries
  no breakdown at all.
- **Virtual key deletion and rotation** (issue #66). `DELETE /admin/keys/{id}`
  soft-deletes a key: the row is tombstoned (`deleted_at` column, migration
  `0005_key_deleted_at.sql`) rather than removed, so `usage_log.key_id`
  attribution and audit history survive. A deleted key stops authenticating
  immediately (the live in-memory table is updated, like PATCH), is hidden
  from `GET /admin/keys` unless `?include_deleted=true`, and rejects further
  PATCH/DELETE/rotate with 400 `LM-1001`. `POST /admin/keys/{id}/rotate`
  mints a new secret through the same generation path as creation and
  returns it in the same one-time response shape; the id, name, budgets,
  accrued spend and quota windows are all preserved (the live entry is kept,
  only its hash alias swaps), so the old plaintext dies on the spot and the
  new one works without a restart.
- **`lumen keys create` / `lumen keys list`: offline virtual-key bootstrap**
  (issue #68). Creating the first virtual key no longer requires starting the
  server and crafting an authenticated curl against `POST /admin/keys`: the
  new `keys` subcommand opens the SQLite store at `auth.db_path` directly,
  gated by the same `LUMEN_MASTER_KEY` env var as the /admin API, and prints
  the record plus the one-time plaintext (stdout only, never logged) in the
  same JSON shape as the admin route. `keys list` prints the records (no
  hashes, no plaintext). Non-finite (`NaN`/`inf`) and negative budget/limit
  values are refused at parse time (a `NaN` budget would silently mint an
  UNLIMITED key), every value flag accepts both `--flag value` and
  `--flag=value`, and the hot-reload path now re-syncs the in-memory
  virtual-key table from the DB so a CLI-created key becomes live on the next
  reload with no restart (in-memory spend is preserved). Documented in
  `docs/operations/keys-budgets.md`, and the quickstart now links the
  bootstrap step.
- **`GET /admin/usage`: usage and spend reporting over HTTP** (issue #64).
  The `usage_log` table finally has a query surface: a master-key-gated
  admin route returning aggregates per group - request counts split by
  status class, token totals, the estimated-vs-upstream split (ADR 003),
  rerank search units, media counts and cost. Filters: `key_id`, `model`,
  `provider`, `capability` and an inclusive `since`/`until` window (unix
  seconds or RFC3339); `group_by` picks the dimension (`model` default,
  `model_used`, `provider`, `capability`, `key_id`, `status`, `total`) and
  `limit` (default 100, max 1000) bounds the result, with `truncated`
  flagging cutoffs (most expensive groups win). Defaults: last 24 hours,
  grouped by model. Invalid parameters are 400 `LM-1001`. The read runs
  directly against SQLite - admin-only, off the hot path - and rows reach
  it through the batched writer, so the last flush interval may lag. New
  `usage_log.provider` column (migration 0004) records the provider that
  actually served each request (admission refusals carry the requested
  model's primary provider); pre-existing rows report an empty provider.
  Rolling back to a pre-0004 binary only requires clearing the migration
  ledger (`DELETE FROM _sqlx_migrations WHERE version = 4`); the extra
  column itself is harmless to older binaries.
- **`GET /v1/models/{id}` (OpenAI retrieve-model)** (issue #67): returns the
  same per-model object as the corresponding `GET /v1/models` list entry (id,
  `object: "model"`, `owned_by`, `capabilities`, `modalities`), served from the
  same registry snapshot as the list. An unknown id is a 404 with the standard
  `LM-2001` envelope, and the route sits behind the same virtual-key auth layer
  as every other `/v1` route. OpenAI SDK calls like `client.models.retrieve(...)`
  now work against LUMEN.
- **Chat support for the native `ollama` kind** (issue #63). A model declaring
  `capabilities = ["chat"]` on an `ollama` provider now resolves and serves
  `POST /v1/chat/completions`, streaming and non-streaming. Chat reuses the
  shared OpenAI-compatible implementation pointed at `{base_url}/v1` (Ollama's
  OpenAI-compatible surface on the same server root as the native `/api/embed`
  path), so zero-copy SSE passthrough (ADR 004), cancellation on client
  disconnect, and ADR 003 token accounting (upstream usage when present, else
  a local count marked `estimated`) all apply. The `/api/version` health probe
  and the embed path are unchanged. Documented in `docs/providers.md` and
  `config.example.toml`.
- **First-class `api_version` config field for the `azure` kind** (issue
  #65). The Azure OpenAI API version no longer has to be smuggled into
  `base_url` as an `?api-version=...` query string: providers of
  `kind = "azure"` accept an optional `api_version` field, threaded through
  `ProviderSpec` into the provider. Precedence: the explicit `api_version`
  field wins over an `?api-version=...` query string on `base_url` (which
  keeps working for back-compat), which wins over the pinned built-in
  default. Setting `api_version` on any other kind is a boot-time config
  validation error.

#### Test & benchmark debt (issue #27)

- **Direct fuzzing of the Anthropic/Google translation paths.** Each provider
  module gets a `#[cfg(fuzzing)] pub mod fuzzing` shim (compiled only under
  `cargo fuzz`, which sets `--cfg fuzzing` across the dependency graph, so
  normal builds are unaffected) exposing `translate_request`/
  `translate_response`. Four new `fuzz/fuzz_targets/` binaries
  (`anthropic_translate_request`, `anthropic_translate_response`,
  `google_translate_request`, `google_translate_response`), wired into the
  weekly fuzz CI matrix; each ran 10 000 libFuzzer iterations locally with no
  crashes. See `fuzz/README.md`.
- **Reproducible, committed LUMEN-vs-LiteLLM benchmark baseline.** `bench/run.sh`
  drives the full head-to-head (build/start the pinned stack, run k6 against
  direct/lumen/litellm, sample RAM under load, tear down) in one command and
  writes a timestamped report to `bench/results/`. `bench/compose.yaml` now
  pins LiteLLM and mockserver by tag *and* digest. A recorded baseline run is
  committed and linked from `docs/perf-baseline.md`, with an honest caveat
  about the recording host's noise.
- **Real-signal SIGTERM/SIGINT integration test.** `crates/server/tests/signal_shutdown.rs`
  (`#[cfg(unix)]`) spawns the actual `lumen` binary and sends it a genuine
  `SIGTERM`/`SIGINT` via `libc::kill`, asserting an in-flight request still
  completes and the process exits 0 - the real `tokio::signal` path, not just
  the injected-oneshot `serve()` tests.

#### Opt-in accurate per-model tokenizer (ADR 003)

- New `[tokenizer]` config section with `mode = "heuristic"` (default) or
  `"accurate"`. The default is unchanged: the cheap byte heuristic, zero added
  latency, allocation-light, hot-path-safe. `"accurate"` opts into exact
  per-model BPE counting (`tiktoken-rs`) for the local estimation fallback.
- Accurate mode selects the tiktoken vocabulary by model prefix: `cl100k_base`
  for `gpt-4` / `gpt-3.5` / `text-embedding-3`, `o200k_base` for `gpt-4o` /
  `o1` / `o3` / `gpt-4.1` / `gpt-5`. Non-OpenAI models (Claude, Mistral,
  Llama, ...) keep the byte heuristic, as does any tokenizer failure -
  counting never fails or rejects a request.
- The request path is never delayed: the response envelope always carries the
  inline heuristic estimate (flagged `estimated`), and the accurate BPE count
  is computed AFTER the response is handed off, by a spawned background
  accounting task running the BPE pass on the blocking pool via
  `tokio::task::spawn_blocking` (repo rule 2). The accurate number lands in
  Prometheus (`lumen_tokens_total`) and `usage_log` - the accounting surfaces.
  Latency histograms and `usage_log.latency_ms` are frozen at response time,
  so the deferral never inflates them. Refinement fires only when an upstream
  reported no usage (chat non-streaming, embeddings, rerank). Encoders are
  built once at startup, never on the request path. Local counts stay flagged
  `estimated = true`; upstream-reported usage always wins. Streaming input
  counts remain heuristic (the stream is not buffered).
- New dependency `tiktoken-rs` (pure Rust, MIT; pulls no OpenSSL, honoring the
  rustls-only mandate).

#### Per-provider connect timeout (issue #24)

- A provider block may now set `connect_timeout_ms`, joining the existing
  per-provider `first_token_timeout_ms` and `total_timeout_ms` overrides. When
  set, that provider is given its own `reqwest::Client` (built once at registry
  construction) with the override as its connect timeout and the same overall
  backstop as the shared client. Providers that do not override keep sharing the
  one pooled client, so cross-provider connection pooling is preserved for the
  common case. Trade-off: an overriding provider no longer shares the pool (its
  connections pool only within its own client). Config validation rejects a
  `connect_timeout_ms` of `0`. The override is picked up on hot reload like the
  other two, because the registry rebuilds its clients from the new specs.
  Supersedes the ADR 005 deferral of per-provider connect timeouts (amended
  2026-07-15).

#### Hot reload extended to auth knobs + DB provider-key rotation

- **Hot reload now retunes the safe `[auth]` knobs without a restart.** A
  `SIGHUP`, config-file change, or admin trigger swaps the budget-flush cadence
  (`auth.flush_interval_ms`) and the usage-log retention window
  (`auth.retention_days`) into a shared cell the flush/purge background tasks
  read live on their next tick. The bounded usage-log channel knobs
  (`usage_channel_capacity`, `usage_batch_max`, `usage_flush_ms`),
  `auth.db_path`, `auth.enabled` and the server bind address stay boot-time
  (rebinding a live listener is out of scope); this is documented in the
  `reload` module and `docs/backlog.md`.
- **Rotating a DB-stored provider key takes effect without a restart.**
  `PUT /admin/provider-keys/{name}` now pings the hot-reload trigger after
  sealing the key; the reloader re-reads provider keys from the encrypted store
  (off the request path, in the reload task), rebuilds the provider registry and
  swaps it atomically. Every reload (SIGHUP / file change / trigger) re-reads the
  DB keys, so a rotation is picked up even without the admin trigger. A DB read
  error keeps the previous snapshot, so a reload never strips a working key.
  Environment-sourced keys keep precedence (rotation only affects env-keyless
  providers). Closes the M5/M7 backlog debt "DB-stored provider keys are
  boot-time only" and "auth knobs still boot-time".

#### Richer per-kind health probes (#23)

- The background health-check task (`resilience.health_check_enabled`) now
  uses a real liveness endpoint for every self-hosted, keyless provider kind,
  not just TEI: **vLLM** (server-root `GET /health`; a trailing `/v1` in the
  configured `base_url` is stripped, since the documented convention is
  `base_url = "http://host:8000/v1"`) and **Ollama**
  (`GET {base_url}/api/version`), both built for this exact use. A non-2xx
  response on these now correctly marks the provider `down`, same as TEI.
- Keyed vendor kinds (OpenAI, Anthropic, the OpenAI-compatible hosts, ...)
  keep the bare `base_url` reachability probe (any HTTP response counts as
  `up`) - an unauthenticated call to a real endpoint like `/models` would 401
  a healthy server, which is a worse signal, and the probe task does not carry
  provider API keys. This is the explicit default match arm in
  `ProbeTarget::probe_url`/`is_liveness_endpoint`, so any new `ProviderKind`
  (several are landing in parallel PRs) automatically inherits bare
  reachability until it earns a real probe.

#### AWS Bedrock provider (SigV4, Converse API)

- **New `bedrock` provider kind: chat via the AWS Bedrock Converse API.** One
  uniform schema (`POST /model/{modelId}/converse` and `/converse-stream`)
  covers the Anthropic, Meta Llama, Amazon Titan/Nova, Mistral and Cohere model
  families, so the legacy per-model `InvokeModel` schemas are intentionally not
  implemented. Bidirectional OpenAI ⇄ Converse translation including system
  prompts, `inferenceConfig`, tools, images (inline `data:` URIs) and usage
  (`inputTokens`/`outputTokens`, mapped per ADR 003).
- **AWS Signature Version 4 request signing**, hand-rolled over `hmac` + `sha2`
  (pure-Rust, rustls-compatible, no OpenSSL and no AWS SDK runtime) to keep the
  dependency and RAM footprint aligned with the project pillars. The canonical
  request path is double-encoded per the non-S3 SigV4 rule (wire `%3A`, signed
  `%253A`), so versioned model ids containing `:` sign correctly; verified by
  known-answer tests against AWS's published `aws-sig-v4-test-suite` vectors
  (`get-vanilla`, `post-vanilla`) plus a double-encoding KAT. Credentials are
  re-read from the standard AWS environment variables (`AWS_ACCESS_KEY_ID`,
  `AWS_SECRET_ACCESS_KEY`, optional `AWS_SESSION_TOKEN`) on every request, so
  rotated values apply without a restart; only static keys and pre-issued STS
  tokens are supported (no IMDS/SSO chain). The secret and session token are
  never logged and never appear in `Debug`. The signing region is resolved from
  the `bedrock-runtime.{region}` endpoint host (standard and VPC/PrivateLink
  shapes) or from `AWS_REGION` / `AWS_DEFAULT_REGION`; an undeterminable region
  is a startup error, never a silent default.
- **Streaming** parses the AWS event-stream binary framing
  (`vnd.amazon.eventstream`: prelude, headers, payload, CRCs) into OpenAI chunks;
  CRC validation is skipped (TLS assures integrity) but frame lengths are checked
  exactly. Cancellation aborts the in-flight upstream request like every other
  provider. Wiremock tests cover signed-header well-formedness, the Converse
  round-trip, event-stream frame parsing from byte fixtures, streaming
  translation, partial-stream (no fabricated `[DONE]`), cancellation, and
  secret hygiene.

#### Additional rerank providers (Mixedbread, Pinecone, NVIDIA NIM, Together)

- Four new rerank kinds broaden first-class rerank coverage (issue #19):
  - **`mixedbread`** (`mxbai-rerank-*`, hosted): bearer auth,
    `POST /v1/reranking` (note the path: `reranking`, not `rerank`) with the
    renamed request fields `input`/`top_k` and a `data`-nested response
    (`results`/`relevance_score` also accepted). Token-billed, so the gateway
    reports an ADR-003 `estimated` token count.
  - **`pinecone`** (hosted inference): authenticates with the `Api-Key` header
    (not a bearer token) plus a pinned `X-Pinecone-API-Version`, sends
    documents as `{ "text": ... }` objects, and carries the upstream
    `usage.rerank_units` through as `search_units` (not estimated).
  - **`nvidia`** (NIM ranking): `base_url` required (the NIM root), key
    optional (self-hosted NIMs are keyless). Posts to `{base}/v1/ranking` with
    `query: { text }` / `passages: [{ text }]`; NIM returns a raw **logit**,
    passed through unchanged as `relevance_score` (unbounded, comparable only
    within one response, no sigmoid applied). No `top_n` on the wire, so the
    gateway truncates afterwards (as for TEI).
  - **`together`**: the existing OpenAI-compatible `together` kind now also
    serves **rerank** (LlamaRank) natively via its Cohere-shaped `/rerank`
    endpoint, mirroring how `cloudflare` adds native rerank; one provider entry
    serves chat, embed and rerank against the same `base_url` and key.
- All four honour `CancellationToken` (a client disconnect aborts the upstream
  call), map upstream status codes to `ProviderError` with a retry hint, and
  keep the API key out of `Debug`/logs. Covered by the shared rerank
  conformance suite plus dedicated request-shape/auth-header tests.

#### Cohere chat (Command R / R+)

- The `cohere` provider kind now implements `ChatProvider` alongside its
  existing embed and rerank capabilities: `POST /v2/chat`, non-streaming and
  streaming (SSE). Cohere's v2 wire shape is OpenAI-adjacent (roles live
  directly in `messages`, unlike Anthropic's top-level `system` hoist; an
  assistant's `tool_calls` are already OpenAI-shaped), so translation is
  mostly a matter of field renames (`top_p` -> `p`, `stop` -> `stop_sequences`)
  and `tool_choice` collapsing to Cohere's `REQUIRED`/`NONE` strings (forcing
  one named tool has no v2 equivalent and falls back to `auto`, dropped with a
  `debug` trace). `n` (multiple completions) has no v2 equivalent and is
  likewise dropped with a `debug` trace rather than silently ignored.
- Streaming translates Cohere's typed SSE events (`message-start`,
  `content-delta`, `tool-call-start/-delta`, `message-end`) to OpenAI chunks
  event by event, bounded state only (mirrors the Anthropic/Google streaming
  translators) - `message-end` is Cohere's sole terminal event and carries
  both the finish reason and full usage, so it emits the final chunk followed
  immediately by the stream terminator.
- Token usage (ADR 003): `usage.tokens` (actual pre-billing counts) is
  preferred over `usage.billed_units` (what's charged, which can differ e.g.
  under caching discounts); a response reporting neither leaves `usage: None`
  so the gateway's local estimator fills in an honestly-flagged count.
- Every trait method honours `CancellationToken`, including aborting the
  upstream connection on stream drop (client disconnect), matching every
  other provider.

#### Google Vertex AI provider

- New provider `kind = "vertex_ai"`: Gemini models on Google Cloud Vertex AI
  (chat, streaming and non-streaming). Distinct from `kind = "google"` (the
  public Gemini Developer API): requests go to the regional endpoint
  `https://{region}-aiplatform.googleapis.com/v1/projects/{project}/locations/{region}/publishers/google/models/{model}:generateContent`
  (`:streamGenerateContent?alt=sse` when streaming), reusing the existing
  Gemini wire translation.
- GCP service-account OAuth: LUMEN signs an RS256 JWT assertion with the
  account's private key and exchanges it for a short-lived `Bearer` access
  token (scope `cloud-platform`). Tokens are cached in memory and refreshed
  60 s before expiry, keeping the exchange off the per-request hot path;
  concurrent refreshes coalesce onto one fetch. A token-exchange failure is a
  provider-named upstream error (LM-3003 family), never a misleading client
  401. The private key is redacted from all `Debug` output, logs and errors.
- Config: `api_key_env` names an env var holding the full service-account key
  JSON; `base_url` carries the GCP region (e.g. `us-central1`); the project id
  comes from the credentials. An unset credentials env var still boots (parity
  with other providers) and fails per request; garbage credentials JSON is a
  startup error naming the provider.
- New workspace dependency `jsonwebtoken` (RS256 signing; `ring`-backed, no
  OpenSSL, consistent with the rustls-only policy).

#### Azure OpenAI provider (deployment routing + api-version)

- New `azure` provider kind (chat + embeddings): reuses the OpenAI JSON
  wire schema verbatim (near-passthrough, like `mistral`), with the three
  Azure-specific deltas bridged in `crates/providers/src/azure`:
  - URL construction is deployment-routed:
    `{endpoint}/openai/deployments/{deployment}/{chat/completions|embeddings}?api-version=...`,
    not the generic OpenAI-compatible `base_url`-swap path.
  - Auth is the `api-key` header, never a bearer token.
  - Deployment routing reuses the existing `upstream_id` aliasing mechanism -
    set a model's `upstream_id` to the Azure deployment name, no new config
    field needed (the router already rewrites `req.model` to `upstream_id`
    before calling the provider).
  - `api-version` is selected via a `?api-version=YYYY-MM-DD` query string on
    `base_url`, defaulting to a pinned recent version when omitted. There is
    no dedicated `api_version` config field yet - see the module doc comment
    and `docs/providers.md#azure` for the known gap and workaround.
- `base_url` is required for `azure` (every Azure resource endpoint is
  operator-specific; there is no shared public default).
- `config.example.toml` and `docs/providers.md` updated with a worked example.

#### Provider-native file/GCS image URI sources (issue #12)

- Chat vision content parts now accept two provider-native image references
  alongside inline `data:` URIs and remote `http(s)` URLs: an Anthropic Files
  API reference, spelled `anthropic-file:<file_id>` in the `url` field, and a
  Gemini-native file/GCS reference (`gs://bucket/object`, or a Gemini Files
  API URI under `https://generativelanguage.googleapis.com/`).
- Anthropic translates `anthropic-file:<file_id>` to a `source: {type: "file",
  file_id}` content block instead of `base64`/`url`.
- Gemini translates a `gs://`/Files API URI to a `fileData.fileUri` part
  instead of `inlineData`; the mime type is included only when it can be
  confidently inferred from the URI's extension, otherwise omitted so Gemini
  falls back to the mime type it recorded at upload time. Caveat: the Gemini
  Developer API (the `google` kind's default endpoint) only resolves its own
  Files API URIs; `gs://` is a Vertex AI capability, forwarded verbatim and
  rejected by the default upstream (documented in `docs/providers.md`).
- A Gemini Files API URI is also an `https://` URL; it is exempt from the
  `LM-2004` remote-URL pre-flight so it reaches Gemini as `fileData.fileUri`
  instead of being wrongly rejected.
- Sending a provider-native reference to a provider that cannot resolve it
  (e.g. an Anthropic `file_id` routed to Gemini) is now rejected before any
  upstream call with a new `LM-2008` (400) client error, instead of surfacing
  as a translation failure (502) from the mismatched provider.

#### Per-image vision token heuristic for the estimation fallback

- The local prompt-token estimation fallback (`estimate_chat_prompt`, ADR 003)
  no longer counts an image content part as `0` tokens. Each image part now
  contributes a flat per-image estimate: `85` tokens for `"detail": "low"`
  (OpenAI's exact, resolution-independent low-detail cost) or `765` tokens for
  `"detail": "high"`/`"auto"`/unset (an approximation of OpenAI's tile formula
  for a typical ~1024x1024 image, since the gateway does not decode image
  bytes on the request path to learn the real dimensions - see the ADR 003
  vision addendum). This only affects requests where the upstream reports no
  `usage` at all; upstream-reported usage was already accurate and is
  untouched. Fixes #9.

#### Gemini tool calling

- **The Google (Gemini) provider now supports tool calling** instead of
  silently dropping it (issue #4). Request translation maps OpenAI `tools` to
  Gemini `tools[].functionDeclarations` and `tool_choice` to
  `toolConfig.functionCallingConfig` (`auto`/`required`/`none`/specific
  function). Assistant `tool_calls` become `functionCall` parts (role `model`)
  and role `tool` messages become `functionResponse` parts (role `user`,
  consecutive results merged). Both the non-streaming and streaming response
  translators surface Gemini `functionCall` parts as OpenAI `tool_calls` and
  map the trailing `STOP` to `finish_reason: "tool_calls"`. A synthetic call
  id (`call_<n>`) is minted since Gemini does not return one.

#### `--check-config` validation mode

- New `lumen --check-config [--config <PATH>]` mode for CI / deploy pipelines
  (issue #21): loads and fully validates the config the same way the server
  does at boot, including semantic validation and provider registry
  construction (which catches reference errors such as a missing `base_url`
  for a self-hosted provider). Prints a clear success or failure message and
  exits 0 when the config is valid, non-zero otherwise. Binds no listener,
  opens no database, and contacts no provider, so it is safe to run ahead of
  a real boot.
- New `lumen_server::check_config` library function backs the flag, kept
  separate from `main` so the validation logic stays unit-testable.

#### Embeddings/rerank input format gaps (issue #25)

- **Token-array embedding inputs.** `POST /v1/embeddings` now accepts
  pre-tokenized `input`: a single token-id array (`[1,2,3]`, one item) or a batch
  of them (`[[1,2],[3,4]]`). They pass through natively on OpenAI-compatible
  providers and count one token per id in the estimation fallback. String and
  string-batch inputs are unchanged (untagged order tries them first).
  Providers whose APIs only take text (Cohere, TEI, Ollama, Jina, Voyage,
  Mistral) reject token-array input with an honest 400 (`LM-1001`,
  `ProviderError::UnsupportedInput`) BEFORE any upstream call, instead of
  sending an empty or garbled body upstream (rule 8).
- **base64 embedding output.** When a client sets `encoding_format: "base64"`,
  each vector is re-encoded as OpenAI-style base64 (little-endian `f32` bytes) at
  the response edge. Because the gateway always holds vectors as `Vec<f32>`
  internally, this works for every provider, including Ollama and TEI that have
  no upstream `encoding_format`. Any other value serializes as a float array.
- **Rerank object documents with `rank_fields`.** `RerankDocument` object
  documents now keep all their fields, and the request accepts an optional
  Cohere-style `rank_fields` selector. Each object document is reduced to a
  single ranking text at the gateway edge (selected fields joined with newlines,
  or the `text` field when no selector), so providers still only ever see plain
  text. Note: with `return_documents: true`, an object document's echoed
  `document.text` is that reduced ranking text, not the original JSON object.
- **Ollama strict mode.** A new per-provider `strict = true` (config
  `[[providers]] strict`) makes Ollama reject a request that sets `dimensions`
  (which it cannot honor) with a 400 (`LM-1001`) naming the field, instead of
  silently returning full-width vectors. The default stays lenient (drops the
  field with a debug log). Backed by a new `ProviderError::UnsupportedField`
  that maps to a client 400 and is never retried or failed over.

#### Cohere embed `input_type` override (#22)

- `POST /v1/embeddings` now accepts an `input_type` extra field so a caller
  can override Cohere's query-vs-document intent (`search_query`,
  `search_document`, `classification`, `clustering`) instead of always
  getting the `search_document` default - materially affects retrieval
  quality for query-time embeddings. `EmbedRequest` gained an `extra` map
  (the `serde(flatten)` idiom `ChatRequest` already uses) that captures
  unknown request fields for provider translation code and survives automatic
  batching intact. Unlike the chat path, `extra` is never re-serialized into
  an outgoing provider body: only the Cohere translation consumes
  `input_type`, and unknown fields stop at the gateway rather than being
  forwarded to OpenAI-compatible upstreams (which may be strict). An
  unrecognized `input_type` is rejected with `LM-1001` before any upstream
  call. See `docs/providers.md` § cohere.

#### Token-based rerank usage for Jina/Voyage (issue #10)

- `RerankUsage` gains `total_tokens` and `tokens_estimated`, additive to the
  existing `search_units`/`estimated` pair. Jina and Voyage bill rerank in
  tokens rather than search units and report `usage.total_tokens`; the
  gateway now surfaces that upstream count unflagged (`tokens_estimated`
  omitted), instead of always synthesising a local estimate.
- Every rerank response now carries a `total_tokens` count for uniform
  observability (ADR 003): when the upstream does not report one (Cohere,
  TEI, or Jina/Voyage without `usage`), the gateway falls back to the
  existing `query + documents` heuristic and flags it
  `"tokens_estimated": true`.
- `POST /v1/rerank` accounting (`lumen_tokens_total{...,estimated}` and
  `usage_log.estimated`) now reflects whether the *token* count was
  upstream-reported or gateway-derived, rather than always `true`.

#### Cloudflare Workers AI rerank (native endpoint)

- The `cloudflare` kind now serves **rerank** in addition to chat/embed.
  Workers AI's `bge-reranker-*` models are not part of the OpenAI-compatible
  surface, so reranking is translated against Cloudflare's native
  `POST /ai/run/{model}` endpoint (`{ query, contexts, top_k }` in,
  `{ result: { response: [{ id, score }] }, success, errors }` out) rather
  than the OpenAI-compatible path used for chat/embed. One `[[providers]]`
  entry with `kind = "cloudflare"` now serves all three capabilities against
  the same account-scoped `base_url`; the native endpoint's URL is derived by
  stripping a trailing `/ai/v1` (or `/v1`) suffix to reach the account root.
  Cloudflare reports no token usage for this model, so `usage` follows the
  same ADR 003 fallback as TEI (a gateway-derived estimate, marked
  `estimated`).

#### Endpoint latency observability

- **Every endpoint now measures and publishes its latency.** A new middleware
  times each HTTP request (including `/health`, `/health/providers`,
  `/metrics`, `/v1/models` and `/admin/*`) and exports
  `lumen_http_request_duration_seconds{method,path,status}` - `path` is the
  matched route template (or `"unmatched"`), never the raw URI, so cardinality
  stays bounded and user data never reaches a label. Each request also emits a
  `lumen::http` "request completed" log event carrying `latency_ms` inside the
  request span. For streaming responses this layer measures
  time-to-response-headers.
- New `lumen_request_duration_seconds{capability,model,provider,status}`
  histogram: end-to-end latency of accounted API calls (chat/embed/rerank),
  attributed to the model/provider that actually served the request (fallbacks
  included). Recorded when accounting closes, so streaming chat covers the
  full stream - the Prometheus counterpart of `usage_log.latency_ms`.
- The `lumen::usage` structured log event now includes `latency_ms`, from the
  same clock read as the usage-log row and the histogram sample.

#### Multimodal embeddings + guarded image fetch (M9)

- `POST /v1/embeddings` now accepts image inputs via OpenAI-style content parts:
  `input` may be an array whose items are strings or arrays of typed parts
  (`{"type":"text",...}` / `{"type":"image_url",...}`), mixable per item. The
  part `type` defaults to `"text"`, and text-vs-image is decided by which field
  is present, not by `type`. Text-only `input` (string or string array) is
  unchanged. Reuses the shared `ContentPart`/`ImageUrl` types from
  `crates/core/src/chat.rs` (introduced by M8 chat vision).
- Per-model `modalities` config (default `["text"]`), surfaced in
  `GET /v1/models`. Image input to a model without `"image"` fails fast with
  `LM-2003` (400) before any upstream call.
- Multimodal translation for Cohere (embed-v4 `inputs`/`content`), Voyage
  (`/multimodalembeddings`), and Jina (object `input` array). Non-image-capable
  providers are gated by the `modalities` check.
- **Opt-in, guarded server-side image fetch** (`[image_fetch]`, default off):
  a remote `http(s)` image URL is fetched, base64-encoded, and inlined as a
  `data:` URI before provider translation. Guards: scheme/host/prefix
  allowlists, a non-configurable private/loopback/link-local IP block with the
  connection pinned to the vetted resolved address (DNS-rebinding safe), a
  streamed size cap, a per-fetch timeout, an `image/*` MIME allowlist, and
  redirect re-validation. Cancellation-aware. New error codes `LM-2005`
  (fetch disabled), `LM-2006` (rejected by a guard), `LM-2007` (fetch failed).
  A remote URL never leaks internal network detail in the client error.
- Token accounting (ADR 003) for multimodal: upstream `usage` is trusted; the
  local fallback estimates text parts only (images contribute 0, flagged
  `estimated`).
- **Media accounting** as a billing dimension alongside tokens: each request's
  media item count and total **decoded** bytes are measured (per top-level type)
  and exported as Prometheus counters `lumen_media_total` and
  `lumen_media_bytes_total` (labels `capability`/`model`/`provider`/`media_type`
  + the metadata allowlist), added to the `lumen::usage` structured log, and
  persisted to new `usage_log` columns `media_count` / `media_bytes` (migration
  `0003`). Measured uniformly whether the image was a client `data:` URI or
  gateway-fetched.

#### Vision (image input to chat)

- `POST /v1/chat/completions` accepts OpenAI's content-parts message shape
  (`content` as a string *or* an array of `{"type":"text"|"image_url",...}`
  parts); unknown future part types (e.g. `input_audio`) survive round-trip
  verbatim rather than erroring. `MessageContent`/`ContentPart`/`ImageUrl` land
  in `crates/core/src/chat.rs`.
- Per-model opt-in: `modalities = ["text", "image"]` in `[[providers.models]]`
  (default `["text"]`), surfaced in `GET /v1/models`. An image part sent to a
  model that hasn't opted in is rejected with the new `LM-2003` (400) before
  any upstream call.
- **Provider translation:** OpenAI-family kinds (+ `vllm`) forward image parts
  verbatim; **Anthropic** translates `image_url` to `image` source blocks
  (base64 or `url`, both directions); **Gemini** translates to `inline_data`
  (base64 only) - a remote image URL routed to Gemini is rejected with the new
  `LM-2004` (400) rather than the gateway fetching it itself. LUMEN never
  dereferences a user-supplied image URL (SSRF-safety + the latency pillar);
  only providers that fetch remote URLs themselves (OpenAI, Anthropic) may
  receive one.
- **Accounting** (ADR 003 addendum): upstream-reported `usage` already folds in
  image tokens and is trusted as-is; the local estimation fallback counts text
  only (`MessageContent::text()`), so an image part contributes `0` to an
  estimate - the response is still honestly flagged `"estimated": true`, never
  a silent zero. A per-image token heuristic is deferred (`docs/backlog.md`).
- `LM-1002` request-body-size envelope (previously a raw 413) now wraps every
  route, including chat - base64-inlined images can be large.
- Docs: `docs/errors.md` (`LM-2003`/`LM-2004`), a new "Vision (image input)"
  section in `docs/providers.md`, README capability note, and a commented
  `modalities` example in `config.example.toml`.

#### OpenAI-compatible provider kinds

- Eleven new `kind`s served by the OpenAI provider with a per-kind base URL:
  `groq`, `together`, `fireworks`, `deepseek`, `openrouter`, `perplexity`,
  `xai`, `deepinfra`, `huggingface` (the HF Inference router), `cloudflare`
  (Workers AI - `base_url` carries the account id, so it is required), and
  `vllm` (any self-hosted OpenAI-compatible server; `base_url` required, API key
  optional). All serve chat + embeddings. `ProviderKind` gains
  `default_base_url()` and `is_openai_compatible()`; a missing URL for the two
  URL-required kinds is a boot error rather than a silent fall-through to
  api.openai.com. Docs (`docs/providers.md`, README matrix) and registry +
  server wiring tests included.

### Changed

- **MSRV corrected to 1.88.** The declared `rust-version = "1.80"` could not
  build the committed `Cargo.lock` (`home`, `time`, `time-core` and
  `time-macros` all declare `rust-version = 1.88`). `Cargo.toml`, the
  installation guide and CONTRIBUTING now state 1.88; CONTRIBUTING no longer
  calls the floating `stable` channel "pinned"; and the `circuit.rs` `map_or`
  workaround for pre-1.82 `Option::is_none_or` is replaced by the real
  method. The version bump also forces a full re-lint, surfacing the
  warn-by-default `manual_repeat_n` clippy lint in `telemetry` that cached
  lint results had masked (fixed with `repeat_n`).
- **Refreshed the LUMEN-vs-LiteLLM baseline** (`bench/run.sh` at commit
  `51fc809`): new committed run `bench/results/20260715T231135Z/` and updated
  numbers in `docs/perf-baseline.md`. Same relative story as the previous
  baseline: ~2.5 ms added p50 over direct-to-mock for LUMEN vs ~317 ms for
  LiteLLM, ~25x LiteLLM's throughput at ~7.6 MB vs ~1.03 GB RAM under load.
- Documentation restructured around capabilities: the mdBook at
  https://qdequele.github.io/lumen/ is now the canonical documentation home
  (getting started, chat / embeddings / reranking guides, operations incl.
  analytics and budgets, examples); the README slimmed down accordingly.
  Added runnable `examples/` scenarios validated in CI by `--check-config`.

#### First-frame-peek streaming retry (issue #7)

- **Streaming commitment now happens at the first content frame, not at the
  open.** After the upstream stream opens (2xx + headers), the gateway peeks the
  first frame before committing the response. An upstream that opens `200` then
  errors, or closes, before delivering any content frame is now a *pre-commit*
  failure: it retries and falls over per the existing resilience policy (and
  penalises the provider's circuit breaker) instead of sending the client a
  terminal SSE error frame. Once the first content frame arrives the request is
  committed and the M4 frame guards own the rest, unchanged (a mid-stream error
  is still a terminal error frame, never retried).
- The peek buffers at most one frame (zero-copy, ADR 004), is bounded by the
  per-attempt `first_token` timeout (a silent upstream fails over), and aborts
  the upstream on a client disconnect during the peek window (no fallback).
- New `ProviderError::EmptyStream` (retryable, provider-fault) models an upstream
  that opened but sent no content frame; it maps to the existing `LM-3010` when
  every link in the chain empty-streams. See ADR 005, 2026-07-15 amendment.

#### Rate-limit and usage-log accounting refinements (issue #26, ADR 007)

- **TPM is now settled to real usage, like the budget.** A successful request
  debits the pre-call token estimate to the per-minute window and then adjusts
  it to the real token count when accounting closes. A large `max_tokens`
  reservation no longer starves a key for a full minute after a short reply.
  A dropped (failed/cancelled) reservation deliberately keeps the TPM debit -
  a request that hit the gateway still counts against the rate limit - while
  the budget reservation is refunded (no money was spent).
- **A request refused inside admission no longer burns quota.** When TPM
  refuses after RPM was counted, or the budget refuses after RPM and TPM were
  counted, the earlier bumps are rolled back, so a rejected request consumes no
  RPM/TPM.
- **Rejected requests now produce a usage-log row.** An admission refusal
  (402/429) writes a status-only `usage_log` entry (zero tokens, zero cost, the
  `status` column carrying the rejection) via the same bounded, non-blocking
  channel as successful requests - never a synchronous DB write on the request
  path. Enables per-key rejection analytics. (401 stays unlogged: it is refused
  in the auth middleware before accounting opens.)
- **`usage_log.metadata` keeps JSON value types.** Metadata values are stored
  as typed JSON (`{"batch":42,"canary":true}`) instead of stringified
  (`{"batch":"42"}`), so numeric/boolean filtering via SQLite `json_extract`
  works. Prometheus labels still stringify (labels are always strings). The
  column stays TEXT - no migration.

### Fixed

- **README provider matrix matches the shipped code.** The front-page table
  claimed twenty kinds (nine native) and omitted `azure`, `vertex_ai` and
  `bedrock` entirely, while denying `cohere` chat and `google` embeddings -
  all of which are implemented. Regenerated from `docs/providers.md`:
  twenty-six kinds, fifteen native plus eleven OpenAI-compatible, with the two
  native-rerank notes (`together`, `cloudflare`) merged into one sentence.
- **README Benchmarks section no longer denies the recorded head-to-head.**
  It said the LiteLLM comparison "is not executed" although a recorded run is
  committed under `bench/results/` and published in `docs/perf-baseline.md`.
  It now cites that baseline (~2.5 ms added p50 vs LiteLLM's ~324 ms at
  roughly 140x the RAM and 1/25th the throughput) with the shared-host caveat.
- **Retired Claude model replaced in every user-facing config.**
  `claude-3-5-sonnet-20241022` was retired upstream on 2025-10-28, so the
  flagship `examples/multi-provider-fallback` demo (and `config.example.toml`,
  `docs/providers.md`, `docs/examples.md`) failed at request time. They now
  use `claude-sonnet-4-5` / `claude-sonnet-4-5-20250929`; the Bedrock entry
  uses the region-prefixed inference profile id
  `us.anthropic.claude-sonnet-4-5-20250929-v1:0` that current Claude models
  require on Bedrock. Wiremock test fixtures keep the old string (they never
  reach a real upstream).
- **Real Cloudflare account id scrubbed from `monitoring/lumen.toml`.** The
  monitoring docs promise a `YOUR_CLOUDFLARE_ACCOUNT_ID` placeholder, but the
  committed file carried a real account id, which also disarmed `smoke.py`'s
  skip guard (a user's `CLOUDFLARE_API_TOKEN` would have been sent against
  that account's URL). Placeholder restored; the exposed id remains in git
  history and should be treated as burned.
- **SECURITY.md points at a working disclosure channel.** The "email the
  maintainers at the address in the repository metadata" path was a dead end
  (no address exists in the repo). GitHub private vulnerability reporting is
  now the single documented channel, linked directly, and enabled on the
  repository.
- **Docs front page and CONTRIBUTING list all five pillars.**
  `docs/introduction.md` and `CONTRIBUTING.md` both said "the four pillars",
  omitting token observability (pillar 5 and a headline differentiator, per
  ADR 003).
- **Backlog no longer defers shipped work.** `docs/backlog.md` listed
  "Multimodal (images / audio) support" as a v2 idea although image input
  shipped in v1 (chat vision in M8, multimodal embeddings in M9); the entry
  now defers only audio.
- **Em-dash removed from `crates/auth/migrations/0001_init.sql`.** The repo
  bans em-dashes, but migration 0001's first comment line carried one that the
  `no-em-dashes` CI job cannot see (its extension allowlist skips `.sql`; a
  follow-up will invert the check to cover all tracked files). **Upgrade
  note**: sqlx validates checksums of applied migrations, so an auth database
  created before this change fails at the next boot with "migration 1 was
  previously applied but has been modified". Repair the recorded checksum
  in place:
  `sqlite3 lumen.db "UPDATE _sqlx_migrations SET checksum = x'1515FFCF83419118A06CACFB964CADC873574B41B912B40A97AF397BC6D799459835F61AD5260B832CB74EB302330AEB' WHERE version = 1;"`
  New databases are unaffected.

- **Embed batch path: short upstream responses and partial usage (issue #89).**
  The shared batching path (`crates/providers/src/batch.rs`) now verifies that
  the upstream vector count matches the input count on BOTH the single-call fast
  path and each reassembled sub-batch: a short (or long) response fails with a
  502-class `ProviderError::Translation` (LM-3002, "embedding count N != input
  count M") instead of returning fewer, correctly-indexed embeddings while
  usage settles for the full input. Reassembly also sums upstream usage ONLY
  when every sub-batch reported it; if any chunk reported none (reachable via
  Gemini's optional `usageMetadata`), the whole sum is dropped so the server
  falls back to the flagged local estimate rather than treating a partial sum
  as exact (ADR 003).
- **Embed `Multi` items over-fanned into inner requests (issue #90).** A
  `Multi` content-parts item is now the unit of embedding everywhere: one item
  produces exactly one embedding / inner request. `EmbedInput::item_texts()`
  yields one string per item (a `Parts` item's text fragments joined with a
  newline, never an empty concat that would fuse tokens across a boundary; jina
  shares the same `EmbedItem::joined_text` join), and the text-only providers
  (google, vertex, tei, jina) build one inner request per item
  instead of one per text fragment. A multi-part batch therefore never exceeds
  a provider's `max_batch_size` in inner requests (previously a 100-item batch
  of two-part items sent 200 inner requests to Gemini's 100-per-call ceiling,
  and a single multi-part item sent more than one instance to Vertex's
  single-instance `gemini-embedding-001`).
- **Cohere chat silently dropped image parts (issue #73).** The v2 chat
  translator flattened every message to plain text via `MessageContent::text()`,
  so a correctly-declared Command-A-Vision model (`modalities = ["text",
  "image"]` on the `cohere` kind) answered as if the user sent text only.
  Messages carrying image parts are now translated to Cohere v2 content
  blocks (`{"type":"text",...}` / `{"type":"image_url","image_url":{...}}`),
  order preserved, `detail` forwarded untouched; text-only messages keep the
  plain-string fast path. Cohere fetches remote `http(s)` URLs itself, so
  both URL forms pass through and the default `accepts_remote_image_url`
  (true) stands; provider-native references (`anthropic-file:`, `gs://`,
  Gemini Files API URIs) stay honest `LM-2008` pre-flight rejections.
  Upstream usage remains authoritative for vision requests, with the
  ADR 003 per-image estimation fallback when the upstream reports none.
  Covered by translator unit tests plus wiremock conformance tests at the
  provider and gateway levels (wire-shape, remote-URL pass-through, LM-2008
  verdicts, cancellation).
- **A model declaring `embed` on `groq`, `deepseek`, `openrouter`,
  `perplexity` or `xai` is now rejected at config load** (issue #74; new
  `RegistryError::NoUpstreamEmbeddings`, surfaced by boot, `--check-config`
  and hot reload) instead of building silently and 404ing on the first
  `/v1/embeddings` request. These hosted OpenAI-compatible kinds share the
  OpenAI embed wiring but expose no upstream `/embeddings` endpoint, so the
  failure was certain. Backed by a new `ProviderKind::supports_embeddings()`
  capability table; `fireworks`, `together`, `deepinfra`, `huggingface`,
  `cloudflare` and `vllm` embed models keep working. The check only applies
  when the provider uses the kind's default base URL: a custom `base_url`
  (an operator-run proxy that may serve embeddings) bypasses it, and
  `kind = "openai"` with a `base_url` override works as before.
  `docs/providers.md` capability table updated.
- **Gemini and Vertex AI embeddings** (issue #62). The `google` kind now
  serves `/v1/embeddings` through `models/{model}:batchEmbedContents` (batch
  limit 100, `dimensions` mapped to `outputDimensionality`), and `vertex_ai`
  through the regional, OAuth-authenticated `:predict` endpoint
  (`instances[].content`, one input per upstream call because
  `gemini-embedding-001` takes a single instance; the gateway fans batches out
  concurrently). Both kinds are text-only: pre-tokenized token-id arrays and
  image content parts are rejected with an honest `LM-1001` before any
  upstream call. Token accounting follows ADR 003: Gemini's
  `usageMetadata.promptTokenCount` and Vertex's summed
  `statistics.token_count` are reported as upstream usage when present,
  otherwise the gateway's local estimate (marked `estimated`) applies. Both
  kinds pass the shared embed conformance suite, including cancellation.

- **`response_format`, `seed`, `logprobs` and `parallel_tool_calls` were
  silently dropped by the translated chat providers** (issue #72). These
  fields pass through verbatim on OpenAI-compatible kinds but the translated
  kinds (anthropic, google, vertex_ai, bedrock, cohere) rebuilt the upstream
  request without them, so e.g. JSON mode on a Gemini-routed model silently
  returned unconstrained text. Now mapped natively where the upstream supports
  it: Gemini gets `generationConfig.responseMimeType`/`responseSchema` (with
  JSON Schema keys outside Gemini's OpenAPI subset stripped) and
  `generationConfig.seed`; Cohere v2 gets `response_format` (OpenAI's
  `json_schema` type collapsed onto Cohere's `json_object` + `json_schema`)
  and `seed`; Anthropic maps `parallel_tool_calls: false` to
  `tool_choice.disable_parallel_tool_use`. Genuinely unsupported field+kind
  combos now honor the per-provider `strict` flag (the issue #25 pattern):
  strict rejects with an honest 400 (`LM-1001`) naming the field and provider
  before any upstream call, lenient (default) drops with a `debug` log.
  `top_logprobs` and `logit_bias` get the same strict/lenient treatment on
  all four translated kinds. Per-provider matrix documented in
  `docs/providers.md`.
- **`LUMEN_MASTER_KEY` was folded into the config and broke `--check-config`
  and every real auth-enabled boot.** `Config::load` merged all `LUMEN_*`
  environment variables into the config via `figment::providers::Env`, so
  setting `LUMEN_MASTER_KEY` (the secret `boot_auth_stack` reads directly
  from the process environment, never a config value) produced a top-level
  `master_key` key that `Config`'s `#[serde(deny_unknown_fields)]` rejected
  with "unknown field: found `master_key`". This was discovered while
  documenting examples: `--check-config` failed whenever the var was set,
  and since `main()` calls `Config::load` before `boot_auth_stack` on every
  boot, any real deployment with `[auth] enabled = true` (which requires
  `LUMEN_MASTER_KEY`) hit the exact same failure and could not start.
  `Config::load` now excludes `master_key` from the `LUMEN_*` env merge
  (`Env::prefixed("LUMEN_").ignore(&["master_key"])`); the secret is still
  read normally by `boot_auth_stack` via `std::env::var`.
- **Dedicated client-cancel error code (issue #11).** A client-initiated
  cancel (`ProviderError::Cancelled`, typically a disconnect mid-request) no
  longer maps to `GatewayError::Internal` (`LM-5001`, 500). It now has its own
  `GatewayError::ClientCancelled` (`LM-6001`, HTTP 499,
  `type: client_cancelled`), documented in `docs/errors.md` and
  `docs/adr/006-client-cancellation-error-code.md`. `499` (the conventional
  "client closed request" status) keeps it out of the `5xx` class entirely, so
  `lumen_http_request_duration_seconds`/`lumen_request_duration_seconds` and any
  alert built on `status=~"5.."` no longer count a client hanging up as an
  internal gateway malfunction.
- A mid-stream client disconnect now settles the request's accounting record
  (`usage_log.status` and the `lumen_request_duration_seconds` sample) at 499
  instead of a hardcoded 200: previously the most common real-world cancel
  was silently recorded as a success. A stream whose `data: [DONE]`
  terminator was already delivered still settles as 200 even if the client
  disconnects immediately after.
- **LM-2004 pre-flight now covers the whole fallback chain, not just the
  primary route.** The remote-image-URL check in the chat handler only
  inspected `chain[0]`; if the primary provider accepted remote URLs (e.g.
  OpenAI) but a fail-over reached an image-incapable model (e.g. Gemini), the
  fallback's translation failure surfaced as a generic `LM-3002` (502) instead
  of the honest `LM-2004` (400) client error. Added a dedicated
  `ProviderError::ImageUrlNotSupported` variant (deterministic, never
  retried, never faults the circuit breaker - matching `Translation`'s
  fallback-stopping semantics) so this specific failure is classified
  correctly no matter which link in the chain hits it, without eagerly
  rejecting requests a fallback would never actually need to serve (GH #13).
- Anthropic chat responses (both `POST /v1/chat/completions` and its SSE
  stream) now stamp `created` with a real unix timestamp instead of a
  hardcoded `0`. New shared `providers::mapping::unix_timestamp` helper
  (clamped to `0` on a pre-epoch clock, no panics) backs both the
  non-streaming and streaming translation paths.

#### Test determinism

- `monitoring/smoke.py` now exercises the Gemini tool-calling roundtrip
  (`check_chat_tools` added to the `google (gemini)` provider block, skipped
  like the others when `GEMINI_API_KEY` is absent) and its module docstring
  and `monitoring/README.md` no longer claim Gemini tool calls are
  unexercised, now that Gemini tool calling has shipped (issue #4).
- `resilience.rs::health_stays_fast_under_upstream_429_storm` no longer panics
  on a client-side TCP connect reset/broken-pipe under its 500-concurrent-request
  storm (a saturated OS accept backlog on some hosts, not gateway behaviour):
  the shared `post_chat` test helper now retries pre-response transport errors
  with backoff. Storm size is also overridable via
  `LUMEN_RESILIENCE_STORM_SIZE` (default unchanged: 500).
- `providers::embeddings::mistral_passes_embed_conformance_suite`'s
  cancellation scenario widened its mocked-delay/elapsed-bound margin (2s/1s →
  3s/2s) for headroom under full workspace-test parallelism, without weakening
  what it proves.

#### Deterministic 429-storm resilience test

- `health_stays_fast_under_upstream_429_storm` no longer flakes on macOS. The
  kernel clamps every listen backlog to `kern.ipc.somaxconn` (128 by default)
  and answers accept-queue overflow with RST, so the test's 500 simultaneous
  loopback connects were reset by the OS before the gateway ever saw them
  (surfacing as connect `ECONNRESET` or first-write `EPIPE` panics). The storm
  now retries kernel-level connection failures with a bounded budget (matching
  Linux SYN-retransmit semantics), shares one pooled client with a timeout so a
  wedged gateway fails loudly instead of hanging, pre-warms the health probe's
  keep-alive connection so the latency bound measures the handler path rather
  than the kernel's accept queue, and raises the process soft fd limit (the
  storm holds ~2000 sockets across four hops in one process, above launchd's
  256 default). What the test asserts is unchanged: /health stays under the
  same bound during the storm and all 500 requests complete with 429/503.

## [0.1.0] - 2026-07-13

First tagged release. LUMEN is a universal, self-hostable LLM gateway in
Rust - chat, embeddings and reranking as first-class capabilities behind one
OpenAI/Cohere-compatible surface, with a measured **~3 µs** added CPU per
request off-network, **~8.8 MB** idle RAM, hard budgets, end-to-end
cancellation, and zero telemetry. See the entries below for the full feature
history.

### Added - Release (hot reload, packaging, security, benchmarks)

- **Config hot reload** (§7.3): `SIGHUP` or a config-file change re-validates and
  atomically swaps the provider routing table via the registry's ArcSwap;
  in-flight requests are untouched. An invalid reload keeps the running config
  and increments `lumen_config_reload_failures_total`. Scope: the routing
  table (server/auth/pricing/resilience stay boot-time).
- **Packaging** (§7.2): multi-stage `Dockerfile` → static musl binary on
  `distroless/static:nonroot` (no shell, no libc). `release.yml` builds musl
  binaries (x86_64 + aarch64, capped at 25 MB) on `v*` tags and buildx-pushes a
  multi-arch image to GHCR.
- **Default security headers** (§7.4): `X-Content-Type-Options: nosniff`,
  `X-Frame-Options: DENY`, `Referrer-Policy: no-referrer`,
  `Content-Security-Policy: default-src 'none'` on every response; `SECURITY.md`
  documents the disclosure policy and security model.
- **Supply chain** (§7.4): `cargo audit` + `cargo deny` (permissive-license
  allowlist, advisory/source pinning) in CI; a standalone `fuzz/` crate with
  libfuzzer targets for the SSE and request parsers, run 10 min/target weekly.
- **Benchmarks** (§7.1): a Criterion `gateway_overhead` bench and
  `docs/perf-baseline.md` recording the measured in-process overhead, idle RAM
  and binary size; `bench/` is a reproducible docker-compose + k6 head-to-head
  vs LiteLLM.
- **New metrics**: `lumen_config_reloads_total`,
  `lumen_config_reload_failures_total`.

### Added - Resilience (retries, fallback, circuit breaker, timeouts, health)

The gateway now survives flaky upstreams without becoming
flaky itself: retries, multi-provider fallback, a per-provider circuit breaker,
per-phase timeouts and optional background health checks - none of it on a
database path, and `/health` stays independent of provider health (the LiteLLM
#15526 lesson: a 429 storm must not destabilise the gateway).

- **Retries** (`[resilience]`): retryable upstream failures only (5xx,
  connect/read timeout, 429 - *never* a client 4xx) with exponential backoff +
  equal jitter (`retry_base_ms` 200, `retry_max_ms` 5000, `retry_max_attempts`
  3), honouring an upstream `Retry-After` as a floor. The backoff maths are a
  pure, unit-tested function fed a lock-free splitmix64 fraction - no
  dependency, no blocking, no clock read on the hot path.
- **Fallback chains** (§6.2): per-model `fallbacks = ["model-b", …]`, tried in
  order once the primary's retries are spent or its circuit is open. Each
  fallback must exist and serve every capability of the model it backs
  (validated at boot). Responses carry `x-lumen-model-used` and
  `usage_log.model_used` records which model actually served; metrics and cost
  attribute to the served model.
- **Circuit breaker** (§6.3): per (provider, model), Closed → Open (after
  `circuit_failure_threshold` 5 consecutive faults) → Half-Open (after
  `circuit_cooldown_ms` 30 000, exactly one probe) → Closed/Open. In-memory,
  the lock never held across an await; state exported as
  `lumen_circuit_state{provider,model}` (0/1/2). Open with no fallback left
  → 503 `LM-3020` with `Retry-After`.
- **Timeouts** (§6.4): `connect_timeout_ms` (5000, client-wide → `LM-3012`),
  `first_token` (the `server.first_token_timeout_ms`, 30 000 → `LM-3011`) and
  `total_timeout_ms` (600 000 → `LM-3013`), each a distinct code. `first_token`
  and `total` are overridable per provider; `connect` is client-wide (one
  pooled HTTP client). All bounded by the executor's absolute total deadline.
- **Streaming stays committed once it starts**: retry/fallback happen only while
  *opening* the upstream byte stream; after the first frame the stream guards
  (LM-3010/3011, heartbeat) own the stream and never retry.
- **Background health checks** (§6.5, `health_check_enabled` off by default):
  a periodic probe of every provider with a configured `base_url` fills
  `GET /health/providers` and `lumen_provider_up{provider}`; vendor-default
  URLs report `unknown` (never probed). Entirely off the request path.
- **Errors**: `LM-3012` (connect timeout, 504), `LM-3013` (total timeout, 504),
  `LM-3020` (circuit open, 503). `ProviderError` gained `is_retryable` /
  `is_provider_fault` classification shared by the retry loop and the breaker.
- **ADR 005** records the execution model (one generic chain executor,
  capability-specific resolution, breaker placement, streaming boundary, the
  connect-per-provider and first-frame-peek simplifications deferred).

### Added - Auth, virtual keys, hard budgets & token accounting

The gateway can now be shared safely: keys, budgets that
can NEVER be overrun, and a token count for every single request.

- **Virtual keys** (`[auth]`, off by default): `fg-` + 32 random bytes,
  stored as a BLAKE3 hash only (the keys are 256-bit random - a password KDF
  would just burn hot-path CPU). Auth on all of `/v1/*`; unknown, disabled
  and expired keys are one indistinguishable `LM-4004` (401). `/health` and
  `/metrics` stay open.
- **Hard budgets, enforced in memory** (§5.2): the pre-call cost estimate
  is *reserved* with an atomic CAS before the upstream call and settled to
  the real usage after it - 50 concurrent requests against a budget for 10
  admit exactly 10 (tested at both the atomic and the HTTP level). Refusals
  happen BEFORE any upstream traffic: 402 `LM-4001` (budget), 429 `LM-4002`
  (RPM) / `LM-4003` (TPM, with `Retry-After`). The DB is never consulted on
  the request path; budgets flush to SQLite periodically (default 10 s - a
  crash loses at most that much *accounting*, never allows an overrun) and
  reload at boot, so an exhausted key stays exhausted across restarts.
- **Token accounting always on** (ADR 003): every chat/embed/rerank call
  yields a count - upstream usage when reported (`estimated=false`), else a
  byte-heuristic estimate flagged `estimated: true` in the response body, in
  `lumen_tokens_total{capability,model,provider,direction,estimated}`
  and in `usage_log`. TEI's report-nothing embeddings now count > 0.
  Streaming chat sniffs the final usage chunk with bounded state (no
  response accumulation); rerank counts search units (upstream-billed or
  derived, never silently zero). The opt-in accurate tokenizer stays in the
  backlog - only the O(bytes) heuristic runs, inline and hot-path-safe.
- **Cost counting** (§5.4b): per-model prices in config (`cost_per_1m_input`,
  `cost_per_1m_output`, `cost_per_1k_searches`) feed both the budget
  reservation and the `usage_log.cost` column. Unpriced models cost 0.
- **Async usage log** (§5.3): bounded mpsc (default 10 000) → batched writer
  (500 entries / 2 s); a full channel drops the entry and bumps
  `lumen_usage_log_dropped_total` - the request path NEVER blocks on
  logging. Background retention purge (default 30 days). No prompt/response
  content is ever stored.
- **Request metadata** (ADR 002): `x-lumen-metadata` (alias
  `cf-aig-metadata`), a flat JSON object bounded at 16 keys / 64 B keys /
  256 B values / 4 KiB, parsed once at the edge. Full object → structured
  logs + `usage_log.metadata`; ONLY `telemetry.metadata_labels` allowlist
  keys become Prometheus labels (default empty - client metadata can never
  mint a time series). Malformed metadata never fails the request: dropped
  with a warn + `lumen_metadata_rejected_total`.
- **Admin API** (§5.5), mounted only when auth is on and gated by
  `LUMEN_MASTER_KEY` (64 hex chars, compared by hash): `POST/GET
  /admin/keys`, `PATCH /admin/keys/{id}` (changes apply immediately, no
  restart), and `PUT /admin/provider-keys/{name}` to store provider keys
  AES-256-GCM-encrypted at rest (env vars remain the default; DB keys
  back-fill env-less providers at boot). Key creation is the single moment
  the plaintext exists.

### Changed

- **LM-4xxx codes realigned to the spec** (they were placeholders, never
  emitted): `LM-4001` = budget exhausted (402), `LM-4002` = RPM (429),
  `LM-4003` = TPM (429), `LM-4004` = missing/invalid key (401).
- `Usage`, `EmbedUsage` and `RerankUsage` gained an optional `estimated`
  field, omitted unless the gateway estimated the counts (ADR 003).

### Added - Streaming translation, tools, and stream guards

This closes every remaining streaming criterion:

- **Incremental SSE parser** (`providers::sse`): reassembles upstream events
  fragmented across TCP packets (LF and CRLF, multi-line `data:`, comments
  ignored), buffering only the current incomplete event with a hard size cap.
- **Anthropic streaming translation**: typed events (`message_start`,
  `content_block_start/delta`, `message_delta`, `message_stop`) → OpenAI
  chunks, including streamed **tool_use** (`input_json_delta` → `tool_calls`
  argument deltas, OpenAI indices allocated in order of appearance). Bounded
  state - the response text is never accumulated. In-stream `error` events
  propagate only the upstream error *type*, never message bodies.
- **Anthropic tools, both directions** (criterion 3): OpenAI `tools` →
  Anthropic `tools` (+ `tool_choice` mapping), assistant `tool_calls` →
  `tool_use` blocks, role `tool` → `tool_result` blocks (consecutive results
  merged into one user message); response `tool_use` blocks → OpenAI
  `tool_calls` with `arguments` re-encoded as a JSON string. Verified by an
  exact-JSON snapshot test.
- **Gemini streaming** (`streamGenerateContent?alt=sse`): partial responses →
  OpenAI chunks; the final fragment carries `finish_reason` + full usage.
- **Stream guards** in the server (all configurable):
  - *first-token timeout* (`first_token_timeout_ms`, default 30 s) → LM-3011:
    a plain 504 when the upstream never answered, an SSE error frame when the
    stream had started; non-streaming applies the window to the whole upstream
    call (per-phase timeouts come later);
  - *missing terminator* → LM-3010 error frame when the upstream dies without
    `data: [DONE]` (criterion 5) - detection survives a `[DONE]` split across
    frame boundaries; the gateway never fabricates the terminator itself;
  - *heartbeat* (`sse_heartbeat_ms`, default 15 s): `: ping` comments on idle
    streams so proxies don't reap slow upstreams.
- **Streaming usage (ADR 003), upstream half**: passthrough requests
  `stream_options.include_usage`; translated providers emit full usage in the
  final chunk. The local-estimation fallback (`estimated=true`) lands later
  with the Prometheus counters and `usage_log`.

### Added - Google Gemini + Mistral embeddings

- **Google Gemini** chat provider (non-streaming) with bidirectional
  translation: OpenAI messages → `contents` (assistant→`model`, system hoisted
  to `systemInstruction`), params → `generationConfig`, response `candidates`/
  `finishReason`/`usageMetadata` → OpenAI shape. Auth via `x-goog-api-key`
  header; the model rides in the URL path, the key never does.
- **Mistral embeddings** (`EmbeddingProvider`, OpenAI-compatible passthrough) -
  Mistral now serves both chat and embeddings; added to the embeddings
  conformance suite.

  *Still remaining:* Anthropic + Gemini streaming-event
  translation (criterion 4), first-token timeout LM-3011 (criterion 6),
  upstream-closes-without-`[DONE]` → LM-3010 (criterion 5), SSE heartbeat, and
  streaming token estimation (ADR 003).

### Added - Zero-copy SSE streaming

- Real incremental streaming for `stream=true`: the gateway forwards the
  upstream SSE bytes **verbatim** - no per-chunk `serde` round trip (ADR 004).
  New `ChatProvider::chat_stream_bytes` (default serializes the typed
  `chat_stream`; OpenAI/Mistral override it to pipe `reqwest`'s `bytes_stream`
  via the shared `http::open_stream`). The server writes a raw `Bytes` body
  (`Body::from_stream`, `content-type: text/event-stream`) with the cancel
  drop-guard moved inside it, so a client disconnect aborts the upstream.
  Proven byte-identical over 100 chunks; `stream_options.include_usage` is
  requested automatically without overriding a client's choice.

  *Still deferred:* Anthropic streaming-event translation, Google
  Gemini, Mistral embeddings, first-token timeout (LM-3011), SSE heartbeat, and
  streaming token sniffing/estimation (ADR 003).

### Added - Chat completions (non-streaming)

- `POST /v1/chat/completions`: non-streaming JSON end to end (validate → route →
  provider → OpenAI-shaped response), and a functional streaming SSE path
  (`text/event-stream`, `data: {...}` frames, terminal `data: [DONE]`, 15 s
  keep-alive pings). Client disconnect cancels the per-request token and aborts
  the upstream (the drop guard is moved into the SSE body stream).
- Chat providers: **OpenAI** and **Mistral** (OpenAI-compatible passthrough),
  and **Anthropic** with non-streaming bidirectional translation (system hoisted
  to the top-level field, `max_tokens` defaulted, `stop`→`stop_sequences`,
  `stop_reason`→`finish_reason`, `input/output_tokens`→`usage`; auth via
  `x-api-key`/`anthropic-version`, not bearer).
- Chat routing (`resolve_chat`, LM-2001/LM-2002) and registry chat routes; a
  shared `chat::single_shot_stream` adapter backs the interim `chat_stream`.
- Reserved streaming error codes `LM-3010` (upstream stream interrupted, 502)
  and `LM-3011` (first-token timeout, 504) in the taxonomy and `docs/errors.md`.

  *Deferred to the streaming work:* zero-copy incremental SSE passthrough,
  Anthropic streaming-event translation, Google Gemini, Mistral embeddings, the
  first-token timeout, and streaming token estimation (ADR 003).

### Changed

- `http::post_json` gained a header-based sibling `post_json_with_headers` (for
  Anthropic's non-bearer auth); the two share one send/classify core.

### Added - Reranking & model discovery

- `POST /v1/rerank` (Cohere wire format): `documents` accept bare strings or
  `{ "text": ... }` objects; the gateway guarantees the client-facing invariants
  regardless of upstream behaviour - results sorted by descending
  `relevance_score`, `top_n` clamped to the document count then truncated,
  `document` echoed only when `return_documents` is set (off by default). Empty
  `documents` is rejected with `LM-2010` (400) before any upstream call.
- Four new providers, each implementing **both** `EmbeddingProvider` and
  `RerankProvider`: **Cohere** (v2 `embed`/`rerank`), **Jina**
  (OpenAI-compatible embed, Cohere-shaped rerank), **TEI** (self-hosted, keyless,
  bare-array `/embed` and `/rerank`), and **Voyage** (`top_k`/`data[]` rerank).
- A generic **rerank conformance suite** all four providers pass identically
  (ordering, 429/`Retry-After`, 5xx, malformed response, cancellation) - the
  rerank counterpart of the embeddings harness.
- `GET /v1/models`: OpenAI-shaped list extended with a `capabilities` array,
  reflecting only the operator's configuration (no upstream introspection); a
  single Cohere model configured for embed+rerank appears with both.
- Versioned aliasing hardened: a duplicate model id now aborts startup with a
  message naming **both** conflicting providers; several aliases may map to one
  `upstream_id`. `config.example.toml` demonstrates every rerank provider.

### Tooling

- Adopted a session-start dependency-freshness step (`rustup update` +
  `cargo outdated`); documented in the work loop. Toolchain moved to Rust
  **1.97.0** (from 1.95.0) - clippy pedantic and the full suite stay green.
- Planned a Cloudflare-style per-request metadata header
  (`x-lumen-metadata`) for logs, `usage_log` and cardinality-bounded
  Prometheus labels - design in ADR 002, tasks folded into a later change.
- Elevated **token accounting** to a first-class, always-on promise: every
  request of every capability yields a token count (upstream usage when present,
  else a labelled local estimate - never a silent zero, e.g. TEI), surfaced in
  the response, Prometheus counters and `usage_log`. Design in ADR 003; tasks
  threaded through the streaming work (extraction) and the auth/budgets work
  (counters, estimation, storage), and added to the mission pillars and ROADMAP.

### Changed

- Extracted a shared `http::post_json` helper (transport + error classification)
  that every provider now shares, including OpenAI and Ollama (behaviour
  unchanged); only body translation differs per provider.
- Added `LM-2010` (empty rerank `documents`, 400) to the taxonomy and
  `docs/errors.md`, and a `Voyage` variant to `ProviderKind`.

### Added - Embeddings (first complete request path)

- `POST /v1/embeddings` end to end (OpenAI wire format): validate → route →
  provider → response, with the client model id resolved to its upstream alias.
- OpenAI embeddings provider (the canonical reference) and a keyless Ollama
  provider, both driven by a shared, pooled rustls HTTP client.
- A generic embeddings **conformance suite** that both providers pass
  identically (nominal, batching-in-order, 429/`Retry-After`, 5xx, malformed
  response, cancellation) - the reusable harness every future provider must pass.
- Provider **registry** behind `ArcSwap` (ready for hot reload) that builds
  instances from config-derived specs and resolves `(capability, model)`; the
  **router** turns misses into `LM-2001` (unknown model, 404) or `LM-2002`
  (capability mismatch, 400).
- Automatic **batching**: requests over a provider's `max_batch_size` split into
  sub-batches run with bounded concurrency (default 4), reassembled in original
  order with summed usage; any sub-batch failure fails the whole request.
- End-to-end **cancellation**: a per-request `CancellationToken` is cancelled on
  client disconnect and aborts the in-flight upstream call.

### Changed

- Error taxonomy realigned to the codes pinned by the spec: `1xxx` request,
  `2xxx` routing (`LM-2001`/`LM-2002`), `3xxx` upstream (`LM-3001` rate-limited,
  `LM-3002` malformed-response → 502, plus generic/unavailable/timeout), `4xxx`
  auth/budget, `5xxx` internal. Added a `ProviderError::Unavailable` variant for
  transport failures (→ 503). `docs/errors.md` updated.
- `ProviderKind` moved from the server config into the `providers` crate (it is
  the registry's construction discriminant); crate package names stay bare.

### Added - Skeleton & foundations

- Cargo workspace with six crates (`core`, `providers`, `router`, `auth`,
  `telemetry`, `server`), release profile tuned for a small, fast binary
  (`lto = "thin"`, `codegen-units = 1`, `panic = "abort"`, `strip`), pinned
  stable toolchain, and Apache-2.0 license.
- `core`: capability traits (`ChatProvider`, `EmbeddingProvider`,
  `RerankProvider`) taking a `CancellationToken`; OpenAI-shaped chat/embeddings
  types and Cohere-shaped rerank types (unknown fields preserved for
  passthrough); the `Capability` enum; and the two-layer error taxonomy
  (`ProviderError` → `GatewayError`) with stable `LM-XXXX` codes and a standard
  JSON error envelope.
- `telemetry`: a Prometheus registry wrapper and structured-logging setup.
- `server`: axum binary with `GET /health` (no I/O, always 200 while alive) and
  `GET /metrics`; per-request `x-request-id`, tracing spans (metadata only -
  never body or query string), and a configurable body-size limit; bounded
  graceful shutdown on SIGINT/SIGTERM (30 s drain).
- Configuration via figment (TOML + `LUMEN_*` env overrides) with
  boot-time validation that exits non-zero naming the offending field; API keys
  are referenced by env-var name only, never stored. Commented
  `config.example.toml`.
- GitHub Actions CI: `cargo fmt --check`, `cargo clippy --workspace
  --all-targets -D warnings` (pedantic), and `cargo test --workspace`.
- Docs: error-code reference (`docs/errors.md`), ADR 001 (crate/lib naming),
  and this changelog.

[Unreleased]: https://github.com/qdequele/lumen/compare/v0.17.2...HEAD
[0.17.2]: https://github.com/qdequele/lumen/compare/v0.17.1...v0.17.2
[0.17.1]: https://github.com/qdequele/lumen/compare/v0.17.0...v0.17.1
[0.17.0]: https://github.com/qdequele/lumen/compare/v0.16.0...v0.17.0
[0.16.0]: https://github.com/qdequele/lumen/compare/v0.15.0...v0.16.0
[0.15.0]: https://github.com/qdequele/lumen/compare/v0.14.1...v0.15.0
[0.14.1]: https://github.com/qdequele/lumen/compare/v0.14.0...v0.14.1
[0.14.0]: https://github.com/qdequele/lumen/compare/v0.13.0...v0.14.0
[0.13.0]: https://github.com/qdequele/lumen/compare/v0.12.0...v0.13.0
[0.12.0]: https://github.com/qdequele/lumen/compare/v0.11.1...v0.12.0
[0.11.1]: https://github.com/qdequele/lumen/compare/v0.10.0...v0.11.1
[0.10.0]: https://github.com/qdequele/lumen/compare/v0.9.0...v0.10.0
[0.9.0]: https://github.com/qdequele/lumen/compare/v0.8.1...v0.9.0
[0.8.1]: https://github.com/qdequele/lumen/compare/v0.7.0...v0.8.1
[0.7.0]: https://github.com/qdequele/lumen/compare/v0.6.1...v0.7.0
[0.6.1]: https://github.com/qdequele/lumen/compare/v0.6.0...v0.6.1
[0.6.0]: https://github.com/qdequele/lumen/compare/v0.5.0...v0.6.0
[0.5.0]: https://github.com/qdequele/lumen/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/qdequele/lumen/compare/v0.3.1...v0.4.0
[0.3.1]: https://github.com/qdequele/lumen/compare/v0.2.0...v0.3.1
[0.3.0]: https://github.com/qdequele/lumen/compare/v0.2.0...e99e750
[0.2.0]: https://github.com/qdequele/lumen/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/qdequele/lumen/releases/tag/v0.1.0
