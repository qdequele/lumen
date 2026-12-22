# Image generation

`POST /v1/images/generations` generates images from a prompt, in the OpenAI
Images format, so the OpenAI SDKs work unchanged. It is the fifth capability
next to chat, embeddings, rerank and decisions
([ADR 024](../adr/024-image-generation-capability.md)).

## Providers

| `kind` | Models (examples) | Output | Usage reported | Billed |
|---|---|---|---|---|
| `openai` | `gpt-image-2.6-flare`, `gpt-image-2.6-sunburst` | png, jpeg, webp | yes (GPT image models) | per token |
| `google` | `gemini-nano-banana-2.1`, `gemini-3.1-flash-lite-image`, `gemini-3-pro-image` (Nano Banana) | png, jpeg | yes | per image or token |
| `xai` | `grok-imagine-image-2.0` | jpeg, png | no, estimated | per image |
| `together` | `black-forest-labs/FLUX.2-pro`, `FLUX.2-dev`, `FLUX.2-max` | jpeg, png | no, estimated | per image |
| `openrouter` | `openai/gpt-image-2`, `black-forest-labs/flux.2-pro` | varies | yes | per token or image |
| `quiver` | `arrow-2`, `arrow-2-telos` | svg | yes | per token |
| `vllm` | whatever a self-hosted OpenAI-compatible server exposes | varies | if the server reports it | free |

Every kind but `quiver` and `google` speaks OpenAI's Images format upstream, so
the request body is forwarded as is: `size`, `quality`, `background`,
`aspect_ratio`, `width`, `height` and the like reach the model unchanged.
See [Providers](../providers.md#image-generation-by-provider-kind) for the
per-kind notes.

## Configure a model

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

The model then appears in `GET /v1/models` with
`"capabilities": ["image_generation"]`.

## Request

```bash
curl -s http://localhost:8080/v1/images/generations \
  -H "Authorization: Bearer $LUMEN_KEY" \
  -H "Content-Type: application/json" \
  -d '{"model": "quiver/arrow-2", "prompt": "a minimalist fox icon", "n": 1}'
```

| Field | Type | Notes |
|---|---|---|
| `model` | string | Required. A foundation or virtual model serving `image_generation`. |
| `prompt` | string | Required, not blank. |
| `n` | integer | 1 to 16, default 1. A provider may allow fewer. |
| `response_format` | string | Only `b64_json` (the default). `url` is refused: the gateway hosts no files. |
| `output_format` | string | The encoding wanted (`svg`, `png`, ...). Omit it to get the model's own. A format the model cannot produce is refused. |
| `stream` | boolean | Not served; `true` is refused. |
| other fields | any | Forwarded when the provider understands them (see [Providers](../providers.md#quiver)), dropped otherwise. |

## Response

```json
{
  "created": 1704067200,
  "data": [{ "b64_json": "PHN2ZyB4bWxucz0i..." }],
  "output_format": "svg",
  "usage": { "input_tokens": 12, "output_tokens": 340, "total_tokens": 352 }
}
```

`b64_json` holds the image bytes in base64. For `output_format: "svg"` that is
the base64 of the SVG markup:

```bash
... | jq -r '.data[0].b64_json' | base64 -d > fox.svg
```

With the OpenAI Python SDK:

```python
import base64
from openai import OpenAI

client = OpenAI(base_url="http://localhost:8080/v1", api_key="<lumen key>")
result = client.images.generate(model="quiver/arrow-2", prompt="a minimalist fox icon")
open("fox.svg", "wb").write(base64.b64decode(result.data[0].b64_json))
```

## Tokens and cost

`usage` follows [token accounting](../operations/token-accounting.md): the
upstream counts when it reports them, otherwise a gateway estimate (prompt
bytes in, image bytes out) with `"estimated": true`. Cost is
`cost_per_1m_input` and `cost_per_1m_output` applied to those counts, plus
`cost_per_image` for each image returned. Set the one your vendor bills by:

```toml
[[providers.models]]
id = "xai/grok-imagine"
upstream_id = "grok-imagine-image-2.0"
capabilities = ["image_generation"]
cost_per_image = 0.04
```

When the price follows the resolution, add `cost_per_image_by_size`:

```toml
cost_per_image = 0.0336
cost_per_image_by_size = { "1K" = 0.0336, "4K" = 0.113 }
```

The size is the one the provider is asked for, in any case: `image_size` on
`google`; `image_size`, `size`, `resolution`, or `width` and `height` (as
`1024x1536`) on the kinds that forward the request body, except `size` on
`together`; none on `quiver`. A field the provider does not take is neither
charged nor refused. A request that names no size, or `auto`, costs
`cost_per_image`. A size that is not listed is refused with `LM-1001`
before any upstream call, on every target of a virtual model. Without
`cost_per_image_by_size`, every size costs `cost_per_image`.

Without upstream usage, an SVG is estimated from the size of its markup and
any other format at a flat 1290 tokens per image.

Before the call, budgets reserve the price of the requested size, and budgets
and the TPM quota the prompt estimate (times `n` on `google`, which is called
once per image) plus an
output allowance per image, times `n`: 8192 tokens, or `max_output_tokens`
when the request sets it to more, or to less on a provider known to stop there
(QuiverAI). The real count is settled after. Reference
images (`references`) are not part of the estimate; the upstream usage counts
them when it reports one.

## Timeouts

One attempt is given at least 270 seconds, even when
`first_token_timeout_ms` is lower (its 30 second default is a chat value): a
detailed image, a long SVG above all, takes minutes. Set a larger
`first_token_timeout_ms` on the provider for slower models, and check that
every proxy in front of the gateway waits as long (many give up at 300
seconds on a response that has sent no header).

An attempt is never retried on the same model: an image that timed out is
usually still being generated, and billed, upstream. A virtual model's
fallback targets still run. `total_timeout_ms` caps the whole request.

## Errors

| Case | Answer |
|---|---|
| Blank `prompt`, `n` outside 1 to 16, `response_format: "url"`, `stream: true`, an `output_format` the model cannot produce | `400 LM-1001`, before any upstream call |
| Unknown model | `404 LM-2001` |
| A model that does not serve `image_generation` | `400 LM-2002` |
| The upstream returned a URL and no inline image | `502`, naming the provider |
| Upstream failure | The usual upstream codes, naming the provider (see [Error codes](../errors.md)) |

The prompt and the generated images are never logged and never stored.

## Not served yet

Streaming (partial images) and hosted image URLs. Image edits and
image-to-SVG vectorization are served by `POST /v1/images/edits`, see
[Image edits](edits.md).
