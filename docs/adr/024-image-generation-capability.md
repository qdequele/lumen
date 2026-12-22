# ADR 024 - Image generation, a fifth capability

- Status: accepted
- Date: 2026-12-01

## Context

LUMEN serves chat, embeddings, rerank and decisions. A model whose output is
not text has no route: the catalog generators drop every model whose output
modality is not `["text"]`, so image generators (OpenAI `gpt-image-*`, Gemini
image models, QuiverAI Arrow) cannot be exposed at all.

QuiverAI is the first vendor we want to serve. Its Arrow models turn a prompt
into SVG markup (`POST /v1/svgs/generations`), bill by token and report real
`usage` counts, which fits ADR 003. It has no Chat Completions endpoint, so it
cannot ride on the OpenAI-compatible provider.

## Decision

| # | Decision |
|---|---|
| D1 | A fifth capability, **`image_generation`** (`Capability::ImageGeneration`). Not `image`: that word is already the input modality in `modalities`. |
| D2 | **`POST /v1/images/generations`** is the public endpoint, in OpenAI's Images format: `model`, `prompt`, `n`, `response_format`, `output_format`, and the response `{ created, data: [{ b64_json }], output_format, usage }`. The OpenAI SDKs work unchanged. |
| D3 | The image is always returned inline as **`b64_json`**. `response_format = "url"` is refused (`LM-1001`): the gateway hosts no files and stays stateless. |
| D4 | The response's `output_format` names what the bytes are (`svg`, `png`, ...). A vector model answers `"svg"` and `b64_json` holds the base64 of the SVG markup. A request `output_format` the model cannot produce is refused (`LM-1001`), never silently ignored. |
| D5 | **No streaming** in this version: `stream = true` is refused (`LM-1001`). Partial images are a follow-up. |
| D6 | Accounting follows ADR 003: upstream `usage` when reported, otherwise an estimate flagged `estimated` (prompt bytes in, image bytes out). Admission reserves the prompt estimate plus an output allowance per image (`max_output_tokens` when the request sets it, else 8192 tokens), because image cost is mostly output. Cost uses the existing `cost_per_1m_input` / `cost_per_1m_output` prices. A model may also set **`cost_per_image`** (USD per generated image, added to the token cost) for vendors that bill by image. Without upstream usage, an SVG is estimated from its markup and any other format at a flat 1290 tokens per image. |
| D7 | One new provider kind in this change: **`quiver`** (QuiverAI, bearer key, BYOK eligible). Vendor-specific request fields (`instructions`, `temperature`, `top_p`, `presence_penalty`, `max_output_tokens`, `reasoning_effort`, `attributes`, `references`) are forwarded from the request body when present; every other unknown field is dropped. |
| D10 | **OpenAI-format hosts** share one provider (`OpenAiImageProvider`), like chat does: `openai`, `google` (Gemini's OpenAI compatibility layer, so the Nano Banana models), `xai`, `together`, `openrouter` (`POST /images`) and `vllm` (any self-hosted OpenAI-compatible server). The client body is forwarded as is; the gateway only sets what makes the upstream return inline base64 (`response_format`, spelled per host). An upstream answer holding only a URL is a `502`: the gateway does not fetch generated images. Kinds whose upstream has no such endpoint (Groq, Mistral, DeepSeek, Perplexity, Hugging Face) build no image route. |
| D8 | Virtual models, fallback chains, team and platform key pools, budgets and quotas apply as for every other capability. No request field is overridable yet, and `switch` conditions are limited to `group`, `metadata` and `input_tokens`. |
| D9 | One attempt is given at least **120 s**, whatever `first_token_timeout_ms` says: for a non-streaming call that deadline bounds the whole generation, and its 30 s default would abandon and retry a slow image that the upstream may still bill. A larger configured value is kept; `total_timeout_ms` still caps the request. |

## Amendment (2026-12-02): Gemini through its native API

D10 listed `google` among the OpenAI-format hosts, through Gemini's OpenAI
compatibility layer. In production that layer answered `404` for every
current Gemini image model ("not supported for predict"): it only serves the
older ones. `google` now has a native module (`google::image`) on the
Interactions API, `POST /v1beta/interactions` with `x-goog-api-key`:

- one interaction per image (`n` images are `n` concurrent calls);
- `store = false`, so nothing is retained upstream;
- `aspect_ratio` and `image_size` are forwarded, `output_format` becomes the
  requested MIME type, other fields are dropped;
- token usage is reported (thinking tokens counted as output).

## Amendment (2026-12-02): one attempt, 270 seconds

D9 gave an attempt at least 120 s and left the usual three retries. In
production a detailed SVG took longer than that, so each request was cut and
restarted three times: six minutes, three generations billed upstream, then a
504. An attempt now gets at least **270 s** (under the 300 s at which clients
and proxies commonly drop a response with no header) and is **never retried
on the same model**. Fallback targets still run.

## Amendment (2026-12-22): prices by size and for image input

A single `cost_per_image` cannot follow vendors that charge several times
more for a larger image. A model may set `cost_per_image_by_size`, a map from
requested size to price. A size it does not list is refused (`LM-1001`)
rather than billed at a price nobody set; a request without a size, or with
`auto`, costs `cost_per_image`. Each provider says which sizes it sends
upstream (`ImageProvider::requested_sizes`), and only those count: a field it
drops is neither charged nor refused. OpenAI also prices the image part of an edit's input apart
from its text: `cost_per_1m_image_input` applies to
`usage.input_tokens_details.image_tokens`, and defaults to the input price.
The reservation and the settlement of a call that did not finish use both
prices ([ADR 030](030-settling-unfinished-calls.md)).

## Consequences

- `GET /v1/models` can list `"capabilities": ["image_generation"]`, and the
  `capability` label and `usage_log.capability` gain that value.
- `docs/openapi.yaml` gains a route and four schemas: a contract change the
  Lab re-vendors after the release.
- The catalog generator (qdq-server) must stop dropping image-output models
  for the kinds that serve this capability, or list them by hand.
- `azure` (deployment-routed URLs), `vertex_ai`, `bedrock`, `cloudflare`,
  `deepinfra` and `fireworks` are not wired: each needs its own URL scheme
  or its endpoint could not be confirmed from the vendor's docs.
- Image edits (`/v1/images/edits`, multipart) and image-to-SVG vectorization
  are not served. Quiver `references` cover prompt-with-reference generation.

## Alternatives rejected

- Quiver as a chat model (SVG markup as the assistant message): no new route,
  but the model is listed as chat, `n` and vectorization do not fit, and it
  leaves no place for raster generators.
- A capability named `image`: collides with the input modality of the same
  name in the same model entry.
- Returning the SVG as a raw string in a new `svg` field: every OpenAI SDK
  client would need special handling for one vendor.

## Amendment 2026-12-22 - `max_output_tokens` in the reservation

D6 reserved the request's `max_output_tokens` whatever the provider did with
it, and most ignore it or never receive it. The provider now says whether its
upstream stops there (`ImageProvider::honours_max_output_tokens`, QuiverAI
only). Elsewhere a value under the 8192 default does not lower the
reservation; a larger one still raises it. 0 is no cap.
