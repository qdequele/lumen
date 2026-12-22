# Error codes

Every error LUMEN returns to a client carries a stable `LM-XXXX` code, an
HTTP status, and a coarse `type`. The response body is always:

```json
{ "error": { "code": "LM-1001", "message": "…", "type": "invalid_request" } }
```

The `type` is one of `invalid_request`, `upstream_error`, `internal`, or
`client_cancelled`. The gateway always distinguishes these situations and
never disguises one as another - in particular, an internal malfunction is
never reported as a misleading `401` (a lesson from OpenRouter outages), a
malformed *upstream* response is a `502`, never a gateway `500`, and a
client-initiated cancel (`client_cancelled`) is never counted as an internal
malfunction either (see `LM-6xxx` below).

Codes are stable: once assigned, a code keeps its meaning across releases. The
code prefix groups by cause: `1xxx` request, `2xxx` routing, `3xxx` upstream,
`4xxx` auth/budget, `5xxx` internal, `6xxx` client-cancellation.

## Request errors - `LM-1xxx` · `type: invalid_request`

| Code      | HTTP | Meaning                                                        |
|-----------|------|----------------------------------------------------------------|
| `LM-1001` | 400  | Malformed or invalid request body / parameters, including an unknown field in the body of a key or group create, patch or grant. Also returned, before the body is parsed, for a JSON body holding more than 100,000 objects and arrays or 1,000,000 values, on every route. The same limits hold for a chat request together with the JSON inside its strings that a provider sends as JSON: the `arguments` of tool calls (Anthropic, Bedrock, Gemini, Vertex AI) and tool results that are objects (Gemini, Vertex AI); the message then names the provider. Also returned when a provider in `strict` mode is sent an unsupported-but-meaningful field it cannot honor (e.g. `dimensions` to Ollama, or `response_format`/`seed`/`logprobs`/`parallel_tool_calls` to a translated chat provider that has no native equivalent - see the [chat-extras matrix](providers.md#openai-chat-extras-on-translated-providers)), and when an input *shape* a provider cannot consume at all is sent (pre-tokenized token-id arrays to a text-only embed API: Cohere, TEI, Ollama, Jina, Voyage, Mistral). Both are rejected before any upstream call; the message names the field/shape and provider. Also covers every rejection of a config write under `/admin/config*` (ADR 012, both `config_source` modes) that is not specifically `LM-1003` or `LM-1004`: a missing `If-Match` header on any mutating call, granular included; a candidate document that changes a restart-only boot-layer key (`server.*`, `log_format`, `telemetry.*`, `auth.enabled`, `auth.db_path`, the usage-log channel knobs, `usage_events`, `config_source` itself) - the message names the changed key(s) and says "edit the boot config file and restart"; in `config_source = "db"` mode, a candidate that carries any boot-layer key at all, even at its default value (the message names the key); a candidate that fails validation (bad TOML, an unknown field, an invalid virtual model such as a cycle, a missing target, a bad `when` or a mismatched `remap`, see [Virtual models](virtual-models.md#composition-and-limits)); a config that still uses the removed per-model `fallbacks`, `[providers.models.rerank]` or a `rerank` capability on a `typesafe` model, which names the model and points to `lumen config migrate`; `PUT /admin/config/providers/{name}` where the path name and the body's own `name` disagree; a delete that would leave a virtual model reference dangling (`DELETE /admin/config/providers/{name}` of a provider, or `DELETE /admin/config/virtual_models/{id}` of a model, that a virtual model still targets), naming the dependent virtual model; `PUT /admin/config/virtual_models/{id}` where the path id and the body's own `id` disagree; and a `PUT /admin/config/auth` body naming a boot-layer `[auth]` field (`enabled`, `db_path`, or a usage-log channel knob), since that route accepts only the 2 dynamic knobs (`flush_interval_ms`, `retention_days`). Also covers a `choice` remap rerank (a Jev virtual model, see [Virtual models](virtual-models.md#7-jev-as-a-reranker)) over 255 documents or whose documents do not fit one upstream call, rejected before any upstream call. Also covers every `POST /v1/decisions` request-contract violation other than empty `questions` (that one is `LM-2011`), see [Decisions](decisions/decisions.md#validation-and-errors): a body that is not JSON, or that is neither format (the message reads "send either OpenAI format (`input`, `questions` array) or TypeSafe format (`state`, `questions` object)"; a body in Google's own decisions format, `input` with a `questions` object, gets a message that names that format, [ADR 028](adr/028-google-decisions.md)); an unknown top-level parameter in an OpenAI-format body; a `null` `state`, or a question with a missing or unknown `type`, missing `instructions`, or malformed `criteria` or `choices` or `levels`; and a request that no target in the chain can take, found before any upstream call (more questions than a target allows, such as Perplexity's 128, Cloudflare's 64 or Google's 1,000; more than 4 images for Cloudflare; a `choice` with one option for OpenAI, Ollama or Google, a `score` with one level for Ollama or Google, or a `choice` or `score` with more than 26 options or levels for Ollama; a `noul` without `instructions` for a `typesafe` or `google` model; a `choice` holding both `"true"` and `true`). The message names the offending question and, for a target limit, the provider; with several targets, an incompatible one is skipped and the error surfaces only when none is left. A provider that sets `decisions_path` or `forward_unknown_fields` while its `kind` is not `typesafe`, or a `decisions_path` that does not start with `/`, is refused at config load (the process does not boot) and, through the admin config writes, with this code. Also returned by the key and group admin routes for an invalid control-plane ref (ADR 015): an empty or over-128-character `external_ref` or `account_ref`, or an `account_ref` that is not a UUID while `[usage_events]` is configured; the message names the field. The same routes (create and `PATCH`) refuse a blank `name` or one over 255 characters, a negative `budget_max`, `rpm_limit`, `tpm_limit` or `expires_at`, and a `budget_max` above `1e12` USD, naming the field. Also returned by `PUT /admin/webhooks` for a receiver `url` whose host is internal (loopback, private, link-local, unique-local or otherwise reserved, a `localhost` name, or a hostname resolving to such an address or not resolving at all) and not listed in `LUMEN_WEBHOOK_ALLOWED_HOSTS`, and by `PUT /admin/config` or `PUT /admin/config/webhooks` when the write introduces or changes such a `[webhooks]` receiver; the message names the host and the variable. Also returned by the key, group and usage admin routes for an `X-Lumen-Account-Ref` header that is not a UUID (platform contract v2 section 8.3; a malformed value is refused, never read as "unscoped"), and on an account-scoped call for a key creation without `group_id`, a group creation whose `account_ref` differs from the header, a key `PATCH` setting `group_id` to `null`, and a group `PATCH` that sets `account_ref`. Also returned for an `X-Lumen-Project-Ref` header that is not exactly one UUID, or that is sent without `X-Lumen-Account-Ref` ([ADR 029](adr/029-project-groups.md)), and on a project-scoped group creation that sets `project_ref` or `account_ref`. The group routes also answer it for the depth rules of ADR 029: a group under a group that already has a grandparent (more than three levels), a `project_ref` on a group that is not a direct child of a top-level group with an `account_ref`, a second live project group for the same project (a create that repeats the existing one, with the same parent, project and `name` and no different `budget_max`, answers 200 with it instead), a `project_ref` that is not a UUID (in a group creation body or the `?project_ref=` filter of `GET /admin/groups`), and any `PATCH` of `project_ref` (it never changes). Also returned by the team key pool routes (`/admin/groups/{id}/byok/...`) for a provider kind that does not take a team key (only plain-API-key kinds do), a key shorter than 16 characters (after trimming) or longer than 1024 bytes, a label outside 1 to 64 characters, and an 11th key for one (group, provider). Also returned by the platform key pool routes (`/admin/platform-keys/...`) for the same ineligible kind, key and label rules, a 21st key for one provider, and an unknown body field. Also returned by the account-scoped virtual-model routes (`/admin/config/virtual_models*` with `X-Lumen-Account-Ref`, [ADR 022](adr/022-account-virtual-models.md)) for an id that is a current platform id (a foundation model, a platform virtual model or a deprecated alias), a target that is unknown to the account (another account's models are unknown), any ADR 014 rule (depth and attempts counted through platform targets), a 33rd model or a document over 256 KiB, a save that breaks another model of the account (the message names it), and a delete of a model another model of the account still targets. Also returned by `PUT /admin/config` and `PUT /admin/config/webhooks` when the write introduces or changes a `webhooks.signing_key_env` this process cannot resolve (the variable is unset or empty and no secret is stored with `PUT /admin/webhooks/signing-key`); the message names the variable, never a value, and a document whose `signing_key_env` is unchanged is not re-checked. In `config_source = "db"` mode, also returned by every config write whose resulting document has a `webhooks.signing_key_env` starting with `LUMEN_` (that prefix is the config loader's own namespace, and the boot file is parsed before the database is read): name the variable without the prefix or store the secret with `PUT /admin/webhooks/signing-key`. Also returned by `POST /v1/rerank` for `top_n: 0` (it must be at least 1), more than 10,000 `documents`, and more than 64 `rank_fields` or one named twice, and by `POST /v1/embeddings` for more than `server.max_embedding_inputs` inputs (2048 by default) or a `user` over 4096 bytes, all before any upstream call. Also returned by `GET /admin/keys` and `GET /admin/groups` for a `limit` of 0 or above 1000, and for a `cursor` that is not an `X-Next-Cursor` value this gateway issued ([ADR 023](adr/023-admin-listing-pagination.md)). Also returned by `POST /v1/images/generations` ([ADR 024](adr/024-image-generation-capability.md)) for a blank `prompt`, an `n` outside 1 to 16, `response_format: "url"` (images are returned inline), `stream: true`, and an `output_format` the model cannot produce (the message names the provider), all before any upstream call. Also returned by `POST /v1/images/edits` ([ADR 025](adr/025-image-edits.md)) for no `images` or more than 16, an input image that is neither an `http(s)` URL nor a base64 data URI, a blank `prompt`, the same `n`, `response_format` and `stream` rules, a multipart file part that is empty or not an image, and an edit the model's provider cannot do (no `prompt` where one is required, a mask, a remote URL for `google`, too many images, a kind with no edit endpoint such as `together`), naming the provider, all before any upstream call. Also returned for a chat request with `n` outside 1 to 128, and for one with `n` above 1 to an `anthropic` provider in `strict` mode (the Messages API returns one completion; without `strict` the field is dropped). Also returned by `POST /v1/ocr` ([ADR 027](adr/027-ocr-capability.md), [OCR](ocr.md#errors)) for a request-contract violation (no `model` or `document`, a `file` document, a URL that is neither `data:` nor `http(s)`, an inline `image_url` that does not hold an image, a malformed `pages`, `stream: true`), a document sent to a model that takes images only, an inline document that is not an image (`data:image/...`, the subtype an RFC 6838 name) sent to a chat-backed model (the message names its media type), and an inline image type the chat-backed model's provider cannot send (`bedrock`: other than PNG, JPEG, GIF, WebP), before any upstream call; and when Mistral or a document service refuses the document with HTTP 400, 413, 415 or 422 (Document AI: a 400 `INVALID_ARGUMENT` only), whatever its message says (a 413 "Input is too long" is this code, not `LM-2012`): the message names the provider and the upstream status, never the upstream's own message, and the request is neither retried nor sent to a fallback target. A chat-backed model's upstream 4xx keeps its chat code (`LM-3003`, `LM-2012` or `LM-2013`). |
| `LM-1002` | 413  | Request body exceeded the configured size limit.               |
| `LM-1003` | 404  | No route matches the request path (a known path with another method is `LM-1005`). Returned by the router fallback for trailing-slash, extra-segment and other near-miss paths, so an unmatched request carries the same envelope as every other rejection instead of a bare, empty-body 404. The message names no path and discloses no route. The fallback sits *outside* the virtual-key auth layer, so an unmatched path answers 404 even when auth is enabled (it leaks no more than the bare 404 did); a *matched* `/v1` route without a key is still `LM-4004`. Distinct from `LM-2001`, which means the HTTP route matched but the requested model id does not exist. Also returned by the granular config surface (ADR 012) for a provider name `GET`/`PUT`/`DELETE /admin/config/providers/{name}` does not recognize in the current document, and for a virtual model id `GET`/`DELETE /admin/config/virtual_models/{id}` (and `.../{id}/plan`) does not recognize in the current document, and for a section name `GET`/`PUT /admin/config/{section}` outside the fixed set (`resilience`, `tokenizer`, `image_fetch`, `webhooks`, `auth`; `telemetry` is boot-layer and has no granular route) - the same per-entity-404 style every other admin lookup in LUMEN uses. Also returned by `POST /admin/providers/{name}/check` for a provider name the live routing table does not contain (the check's own verdict, including a rejected provider key, is data in a `200`, never an error code). Also returned, with a message naming the id, by `PATCH`/`DELETE /admin/keys/{id}`, `POST /admin/keys/{id}/rotate`, `POST /admin/keys/{id}/grant`, `PATCH`/`DELETE /admin/groups/{id}` and `POST /admin/groups/{id}/grant` for an id that does not exist or is a soft-deleted tombstone (these were `400` `LM-1001` before), and by `PUT /admin/provider-keys/{name}` for a provider name the current config document does not define (nothing is stored). `GET /admin/groups/{id}` answers the same 404 for an unknown or deleted group id. An account-scoped `GET`/`DELETE /admin/config/virtual_models/{id}` (and `.../plan`) answers it for an id the account does not hold, including another account's ([ADR 022](adr/022-account-virtual-models.md)). On a call carrying `X-Lumen-Account-Ref` (platform contract v2 section 8.3), a key or group of another account, and a key with no group, get this exact 404 too, so a scoped caller cannot tell a foreign id from one that never existed; so does a `group_id` of another account in a scoped key creation or `PATCH`. With `X-Lumen-Project-Ref` as well ([ADR 029](adr/029-project-groups.md)), the same 404 covers a key or group of another project of the account (and the account's lease), and a project-scoped group creation without `parent_id` answers it when the project has no project group yet, as do the project-scoped `/admin/config/virtual_models*` routes, reads and writes alike. The team key pool routes (`/admin/groups/{id}/byok/...`) answer it for an unknown or out-of-scope group (same as the other group routes), an unknown provider and an unknown team key id. The platform key pool routes (`/admin/platform-keys/...`) answer it for an unknown provider and an unknown platform key id. |
| `LM-1004` | 412  | The submitted `If-Match` no longer matches the current config document's hash - the document changed since it was read, most often another operator's apply landing first (or, in `config_source = "file"` mode, an external edit: a human or a GitOps sync). Applies to every mutating call under `/admin/config*` (ADR 012): the whole-document `PUT /admin/config` and every granular write (`PUT`/`DELETE /admin/config/providers/{name}`, `PUT /admin/config/{section}`) alike, in both `config_source` modes. An account-scoped virtual-model write (`X-Lumen-Account-Ref`, [ADR 022](adr/022-account-virtual-models.md)) is checked against that account's own hash instead: another account's writes and the platform's never make it stale, and the platform hash is not a valid account version. The hash is source-verbatim in both modes - file mode: the whole config file's bytes; DB mode: the stored `config_versions` document, or the empty document's hash before the first `PUT` - so `If-Match` semantics are identical either way and a client cannot tell which mode it is talking to. The request is refused before anything is staged, patched or written; re-`GET` the resource for the current hash and content, then re-apply. Kept distinct from a missing/malformed `If-Match` header, which is a plain `LM-1001` `400`: the console needs to tell "you sent no token" from "your token is stale" apart, since only the second case calls for a re-read-and-retry rather than a client bug fix. |
| `LM-1005` | 405  | The path exists but not with this method. The `Allow` header lists the methods it takes. |

## Routing & capability-request errors - `LM-2xxx` · `type: invalid_request`

| Code      | HTTP | Meaning                                                        |
|-----------|------|----------------------------------------------------------------|
| `LM-2001` | 404  | The requested model id (foundation or virtual) was not found. An account's own virtual model ([ADR 022](adr/022-account-virtual-models.md)) is found only for that account's keys. Also returned for an account model a platform change disabled, and for an account model whose every target reached by the request was removed by the platform (the message names the first missing target). |
| `LM-2002` | 400  | The model (foundation or virtual) exists but does not serve the requested capability. |
| `LM-2003` | 400  | An image content part was sent to a model without the `image` modality (chat vision M8, embeddings M9 and `/v1/decisions`). For a decisions request routed through a virtual model, the message names the leaf model that could not take the image, not the virtual id; targets without `image` are skipped first and this surfaces only when none is left. For a chat request carrying an image, the model the request resolves to first is checked and rejected with this code when it lacks `image`; the fallback targets after it that do not declare `image` are skipped, so a fail-over never sends the image to a text-only model. |
| `LM-2004` | 400  | A remote image URL was sent to a provider that only accepts inline base64 image data (chat vision M8). `/v1/decisions` accepts `data:` URLs only, so any `http(s)` image URL in either format is `LM-2004`. For a chat request, checked before any upstream call on the provider of the model the request resolves to first, which the error names. Fallback targets whose provider cannot fetch a remote URL are skipped for a request carrying one, so a fail-over never sends them the URL and this code never surfaces from a fallback: the request goes on to the next target that can take it, or ends with the error of the last target tried (GH #13). `/v1/ocr` answers it, before any upstream call, for a remote `http(s)` document sent to a model whose upstream cannot fetch one; such a fallback target is skipped (ADR 027). |
| `LM-2005` | 400  | A remote image URL was supplied to `/v1/embeddings` but server-side image fetching is disabled (`[image_fetch] enabled = false`). Inline the image as a `data:` URI or enable fetching (M9). |
| `LM-2006` | 400  | A remote image URL was rejected by a fetch guard (scheme, host/prefix allowlist, private-IP block, size cap per image or for the whole request, per-request count cap, or non-image content type). The specific reason is logged server-side, never returned (M9). |
| `LM-2007` | 502  | A permitted image fetch failed at the remote host (network error, timeout, or error status). `type: upstream_error` (M9). |
| `LM-2008` | 400  | A provider-native image source (Anthropic `file_id`, spelled `anthropic-file:<id>`; Gemini `fileUri`, a `gs://` GCS URI or a Gemini Files API URI) was sent to a provider that cannot resolve it - the resolved primary provider must match the reference's own provider. Checked before any upstream call on the model the request resolves to first; fallback targets whose provider cannot resolve the reference are skipped for that request, so a fail-over never sends it to them. |
| `LM-2010` | 400  | A rerank request supplied no `documents` to score.             |
| `LM-2011` | 400  | A decisions request (`POST /v1/decisions`) supplied empty `questions`: an empty array in the OpenAI format, an empty map in the TypeSafe format. Rejected before any upstream call; other decisions contract violations are `LM-1001` ([ADR 017](adr/017-decisions-capability.md), [Decisions](decisions/decisions.md#validation-and-errors)). The code is unchanged from the SystemOne era. |
| `LM-2012` | 4xx  | The upstream rejected the input as longer than the model's context window (classified from its error body, ADR 014). Names the provider; the HTTP status is the upstream's (400, 403, 413 or 422). A virtual model can fail over on it with `fallback_on = ["context_length"]`; this code surfaces when no target absorbed it. |
| `LM-2013` | 4xx  | The upstream refused the request on content policy: with an error body (classified, ADR 014; this includes the Gemini Decisions API's `400` whose `error.code` is `safety`, `prohibited_content`, `blocklist`, `image_safety` or `content_blocked`, ADR 028); for a `choice` rerank remap, with a `refusal` answer in a 200 response (ADR 017); or, for Gemini (`google`, `vertex_ai`), with a 200 that carries `promptFeedback.blockReason` and no candidates, streaming and not; or, for a chat-backed OCR model (`POST /v1/ocr`), with a reply whose `finish_reason` is `content_filter` or `refusal`, or that has no content and a `refusal`. Names the provider. The HTTP status is the upstream's when it was a 4xx (usually 400 or 403), else 400 (a refused rerank choice and a blocked Gemini prompt are always 400). A virtual model can fail over on it with `fallback_on = ["content_filter"]`. |

## Upstream errors - `LM-3xxx` · `type: upstream_error`

These always name the provider that failed. Retriable ones may be transparently
retried on a fallback before surfacing.

| Code      | HTTP | Meaning                                                        |
|-----------|------|----------------------------------------------------------------|
| `LM-3001` | 429  | An upstream provider rate limited the request, or every platform key of the provider (ADR 019) that could serve the model is waiting for a rate limit to pass; `Retry-After` is then when the first one is free. A pool whose keys were all rejected answers `LM-3003` with the provider's status instead. |
| `LM-3002` | 502  | An upstream provider returned an unparseable/malformed response. Also a response that parses but cannot be matched to the request: an embeddings response whose vector count differs from the input count, or whose `index` values in a sub-batch are not exactly `0..n`; a rerank response with an `index` out of range or repeated; a `choice` rerank remap answer with no option probabilities to rank by. Also an OCR success that carries no result (`POST /v1/ocr`, [OCR](ocr.md#errors)): a Mistral answer with no `pages`, a Textract answer with neither `Blocks` nor `DocumentMetadata`, a Document AI answer with no `document` (or one with neither text nor pages), a chat-backed model's reply with no choice, and a document service answer whose page ranges cover its text more than twice; never an empty page that is counted and billed. A `succeeded` Azure Document Intelligence analysis with no `analyzeResult`, or one with no `content` or no page, is `LM-3003` (502, naming the provider). |
| `LM-3003` | 502  | An upstream provider returned an error status. Also a Cloudflare Workers AI decisions call answered HTTP 200 with `success: false` (the upstream `errors[].message` is kept out of the client response), and a Perplexity 413 (body over 32 MiB) or 504 (no answer within about 60 s; the 504 is retryable). For an upstream 4xx, the provider's own message is usually in the preceding `upstream returned an error` log line (field `upstream_error`, same `request_id`; bounded, credentials redacted, never sent to the client). That line is absent when the upstream body carries no JSON message string. |
| `LM-3004` | 503  | The upstream provider could not be reached at all (DNS failure, connection refused, TLS error), as opposed to answering with an error status. An exhausted fallback chain does not turn into this code: it returns the last link's own error. |
| `LM-3005` | 504  | An upstream provider timed out. In a stream that has started, the terminal error frame when the upstream sent nothing for `server.stream_idle_timeout_ms` (five minutes by default). |
| `LM-3010` | 502  | An upstream stream ended prematurely (no terminator).          |
| `LM-3011` | 504  | An upstream produced no first token within the first-token deadline. |
| `LM-3012` | 504  | The connection to an upstream could not be established within the connect timeout. |
| `LM-3013` | 504  | The whole request (all retries + fallbacks) exceeded the total timeout. Names the provider that was being called when the deadline fired. |
| `LM-3020` | 503  | The named provider's circuit breaker is open and the chain does not move past it: it is the last link, or its level's `fallback_on` does not list `circuit_open`. Any link of the chain, not only the first. |
| `LM-3021` | 429  | Every team (BYOK) key of the caller's group for the provider is rate-limited or failing (a stored key that cannot be decrypted included), and the group's fallback to the platform's keys is off. |
| `LM-3022` | 503  | The provider has a platform key pool (ADR 019) and every key of it is disabled. The pool replaces the configured key, so nothing can serve the request until an operator enables or adds a key. |

For `LM-3001`, `LM-3020` (and `LM-4002`/`LM-4003`), a `Retry-After` value may be
advertised. The three timeouts (`LM-3011` first-token, `LM-3012` connect,
`LM-3013` total) are distinct codes purely for debugging - see §6.4 and
`docs/adr/005-resilience-execution.md`.

### How resilience shapes these codes

The `3xxx` codes are what a client sees only *after* the resilience machinery
has given up. Before surfacing, a retryable failure (`LM-3001` 429,
`LM-3003` 5xx, `LM-3004`, the `LM-3012` connect timeout) is retried with exponential
backoff (floored at a 429/503 `Retry-After` or a Hugging Face loading
`estimated_time`; a hint above `retry_after_max_ms`, or a wait that would end
past the total timeout, is not waited for and the `LM-3001`/`LM-3003` surfaces
at once, see [ADR 021](adr/021-upstream-cold-start-retry.md)). A call that was
sent and timed out (`LM-3005`, `LM-3011`) is not retried. Then the request fails over to the next target of the virtual model (its `fallback_on` triggers decide which failures move on, see [Virtual models](virtual-models.md#3-fallback_on-triggers)).
The mapping between a failure and the code that eventually surfaces:

- **`LM-3020` (503)** - the chain reached a link whose circuit is open and
  could not move past it: that link is the last one, or the `fallback_on` of
  its level does not list `circuit_open` (the default list does). This can be
  any link, a fallback as well as the primary, and the error names that
  link's provider. Skipping an open circuit is instant (no upstream call), and the response
  carries a `Retry-After` equal to the cooldown remainder. A link served from
  a group's team keys (BYOK) has its own breaker, apart from the platform
  key's, so one never opens the other.
- **`LM-3021` (429)** - the caller's group brought its own keys for the
  provider and none is usable for this model right now (each is rate-limited,
  rejected or refused, see
  [Team provider keys](providers.md#team-provider-keys-byok)). Decided by the gateway, so it is never retried and never counts
  against the circuit breaker. A fallback chain may move on under its
  `rate_limited` trigger, but a later link only runs if the group also serves
  it with its own keys: with the fallback off, no link reaches the platform's
  keys. When an earlier link of the chain already failed upstream (say the
  team key answered 503), a later link refused this way surfaces that earlier
  error instead, so the refusal never hides the real failure. The message
  tells the team to add a key or turn on the fallback; it never names a key.
- **`LM-3022` (503)** - the provider has platform keys (ADR 019), all of them
  disabled. Once a provider has a platform key, enabled or not, its
  configured key (`api_key_env` / `provider_keys`) is ignored, so the gateway
  refuses without calling upstream. Never retried, never counted against the
  circuit breaker; a fallback chain may move on under its `provider_error`
  trigger. Enabling or adding a key fixes it; deleting every platform key of
  the provider brings back the configured key.
- **`LM-3004` (503)** - the provider could not be reached at all (DNS
  failure, connection refused, TLS error). Retried and failed over like any
  provider fault. It is not a summary code for an exhausted chain: when every
  link was tried and failed, the client gets the **last link's own error**
  (`LM-3001`, `LM-3003`, `LM-3011`, `LM-3020`, ...), naming that link's
  provider ([ADR 014](adr/014-virtual-models.md)). So `LM-3004` after a
  fallback means the last link tried was unreachable.
- **`LM-3013` (504)** - the total per-request deadline elapsed while retrying or
  failing over; it bounds *all* attempts together, so a slow chain fails here
  rather than hanging. The error names the provider of the link that was
  being called when the deadline fired, and that link's circuit breaker
  records a failure.
- **`LM-3011` / `LM-3012` (504)** - first-token and connect timeouts. A connect
  timeout is retried before it surfaces. After a first-token timeout the call,
  streaming or not, is not sent again to the same target; a fallback target is
  still tried. The timed-out call is
  settled at an input estimate
  ([ADR 030](adr/030-settling-unfinished-calls.md)).

A hard upstream client error (a 4xx bad request) is **never** retried or failed
over - a different provider would reject it too - and surfaces immediately.
Whichever model ultimately served a successful request is reported in the
`x-lumen-model-used` response header.

## Auth / budget errors - `LM-4xxx` · `type: invalid_request`

Codes pinned by the spec. Enforcement happens in memory, **before** any
upstream call - a rejected request never leaks spend to a provider.

| Code      | HTTP | Meaning                                                        |
|-----------|------|----------------------------------------------------------------|
| `LM-4001` | 402  | A hard budget the key is subject to is exhausted: the key's own `budget_max` or its budget group's shared pool ([ADR 009](adr/009-shared-parent-budgets.md)). For a key in a sub-group, also its parent group's pool ([ADR 020](adr/020-team-sub-groups.md)); for a key in a project's pool, also the project group's pool between them ([ADR 029](adr/029-project-groups.md)). Same code and status for all of them; the message text discloses the scope ("budget exceeded for this key", "budget exceeded for this key's group", "budget exceeded for this key's project group" or "budget exceeded for this key's parent group", the last one always the top-level group). |
| `LM-4002` | 429  | The key's requests-per-minute quota was exceeded.              |
| `LM-4003` | 429  | The key's tokens-per-minute quota was exceeded. A request whose own estimate (input plus reserved output) is over the key's whole `tpm_limit` is `LM-1001` (400) instead, since no wait lets it through: the message gives both numbers. |
| `LM-4004` | 401  | Missing or invalid virtual key. Deliberately does not say *why* (unknown, disabled and expired are indistinguishable) so callers cannot probe key state. |
| `LM-4005` | 403  | The call carried `X-Lumen-Account-Ref` (an account-scoped control-plane call, platform contract v2 section 8.3) on a platform-only route: `/admin/provider-keys/*`, `/admin/platform-keys*`, `/admin/providers/*`, `/admin/webhooks*`, `/admin/config*` (except `/admin/config/virtual_models*`, which serve the account's own virtual models, [ADR 022](adr/022-account-virtual-models.md)), `/openapi.json`, `GET /health/providers` and `GET /metrics` (both need no key, but describe the whole platform: provider names and health, and metric labels across every account). Keys, groups and usage routes accept the header and are filtered by it. `X-Lumen-Project-Ref` ([ADR 029](adr/029-project-groups.md)) is refused on the same platform-only routes. Under a project scope, also returned by `PATCH`, `DELETE` and `POST .../grant` on the project group itself: its cap and its existence are the account's to manage (send the call with the account header only). |

## Internal errors - `LM-5xxx` · `type: internal`

| Code      | HTTP | Meaning                                                        |
|-----------|------|----------------------------------------------------------------|
| `LM-5001` | 500  | Internal gateway malfunction.                                  |
| `LM-5002` | 500  | No enabled platform key of the named provider ([ADR 019](adr/019-platform-provider-key-pools.md)) can be decrypted with the gateway's master key. |

`LM-5001` returns an opaque `"internal error"` message to the client; the
underlying detail is written only to the server logs, never the response.

`LM-5002` names the provider, never a key. No upstream was called, it is never
retried and never counts against the circuit breaker; a fallback chain may move
on under its `provider_error` trigger. The operator restores the
`LUMEN_MASTER_KEY` the keys were stored with, or deletes them and adds them
again. The logs name each key's id, and the admin API lists it as `failing`.

## Client-cancellation - `LM-6xxx` · `type: client_cancelled`

| Code      | HTTP | Meaning                                                        |
|-----------|------|----------------------------------------------------------------|
| `LM-6001` | 499  | The client disconnected before the request completed; the upstream call was aborted. |

`499` is the conventional "client closed request" status (nginx). The client
is normally already gone by the time this would be returned, so the status
exists for logs and metrics, not for anything a client reads. It is
deliberately kept out of both `type: internal` and the `5xx` status class: a
client hanging up is not a gateway malfunction, and must never inflate the
`internal`-error metrics or alerts a real one would (issue #11, see
`docs/adr/006-client-cancellation-error-code.md`).

Two paths produce it. A cancellation surfacing mid-stream is emitted as a
terminal SSE error frame carrying this envelope. A client that simply
disconnects mid-stream never sees a frame at all, but the request's
accounting record (`usage_log.status` and the
`lumen_request_duration_seconds{status="499"}` sample) is settled at 499
instead of being miscounted as a 200 success. A non-streaming disconnect
produces no latency sample; when the upstream call had been sent, it leaves a
`usage_log` row at 499 with the estimate it is settled at
([ADR 030](adr/030-settling-unfinished-calls.md)).
