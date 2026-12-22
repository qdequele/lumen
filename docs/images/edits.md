# Image edits (image in, image out)

`POST /v1/images/edits` produces images from input images: edit a photo,
combine several, or trace a raster logo into SVG. It takes OpenAI's edit
format, as JSON or as `multipart/form-data`, so the OpenAI SDKs'
`images.edit` works unchanged
([ADR 025](../adr/025-image-edits.md)). The response is the one of
[Image generation](generation.md).

A model serves edits when it declares `image_generation` and its provider
kind can take input images; no other configuration is needed.

## Providers

| `kind` | Without `prompt` | With `prompt` | Input images | Mask |
|---|---|---|---|---|
| `quiver` | Vectorizes the one image into SVG (`svgs/vectorizations`) | A new SVG guided by the images as `references` (`svgs/generations`) | URL or data URI, 1 (vectorize) or up to 14 | no |
| `openai` | refused | `POST {base_url}/images/edits` | URL or data URI, up to 16 | yes |
| `xai` | refused | `POST {base_url}/images/edits` | URL or data URI, 1 | no |
| `google` | refused | Image parts after the prompt, same interaction as a generation | data URI only, up to 16 | no |
| `vllm` | refused | `POST {base_url}/images/edits` (OpenAI JSON shape) | as the server allows | yes |

`together` and `openrouter` have no edit endpoint in this format: an edit sent
to them is `400 LM-1001`. A refusal happens before any upstream call and,
like any client fault, ends the request: a virtual model's later targets are
not tried. A virtual model used for edits should list only targets that can
do them.

## Request (JSON)

```bash
curl -s http://localhost:8080/v1/images/edits \
  -H "Authorization: Bearer $LUMEN_KEY" \
  -H "Content-Type: application/json" \
  -d '{
    "model": "quiver/arrow-2",
    "images": [{ "image_url": "data:image/png;base64,iVBORw0KGgo..." }],
    "auto_crop": true
  }'
```

| Field | Type | Notes |
|---|---|---|
| `model` | string | Required. A model serving `image_generation`. |
| `images` | array of `{ "image_url": string }` | Required, 1 to 16. Each is an `http(s)` URL or a `data:<type>;base64,...` URI. |
| `prompt` | string | What to do. Optional for `quiver` (vectorize), required by every other kind. Not blank. |
| `mask` | `{ "image_url": string }` | The area to edit, for `openai` and `vllm`. |
| `n` | integer | 1 to 16, default 1. Vectorizing gives one image. |
| `response_format` | string | Only `b64_json`. |
| `output_format` | string | As for generation. `quiver` only produces `svg`. |
| other fields | any | Forwarded when the provider understands them: `size`, `quality`, `input_fidelity` for `openai`; `auto_crop`, `target_size`, `instructions`, `reasoning_effort` and the sampling fields for `quiver`; `aspect_ratio`, `image_size` for `google`. |

The gateway never downloads a URL. `google` needs the bytes, so send it data
URIs.

## Request (multipart, OpenAI SDKs)

```python
import base64
from openai import OpenAI

client = OpenAI(base_url="http://localhost:8080/v1", api_key="<lumen key>")

# Trace a PNG logo into SVG.
result = client.images.edit(model="quiver/arrow-2", image=open("logo.png", "rb"), prompt=None)
open("logo.svg", "wb").write(base64.b64decode(result.data[0].b64_json))

# Edit a photo.
result = client.images.edit(
    model="openai/gpt-image-2.6-flare",
    image=[open("room.png", "rb")],
    prompt="add a green sofa",
)
```

Each `image` or `image[]` file part is one input image and `mask` the mask.
The media type comes from the part's `Content-Type`, or from the file itself
(PNG, JPEG, WebP, GIF, SVG). Other parts are fields; a value that reads as a
number or a boolean (`target_size=512`, `auto_crop=true`) is sent as one.

The body limit (`server.body_limit`, 10 MiB by default) applies to the whole
request. Inside the gateway an image travels as base64, a third larger than
the file.

## Large images

Inline input images can be shrunk before they are sent, unless the request
has a `mask`. See [Image rescaling](rescaling.md).

## Tokens and cost

As for [generation](generation.md#tokens-and-cost). Before the call, each
input image and the mask count a flat 765 tokens on top of the prompt (by
dimensions when [rescaling](rescaling.md) applies); the
upstream counts replace the estimate when they are reported.

## Errors

| Case | Answer |
|---|---|
| No `images` or more than 16, an image that is neither a URL nor a data URI, a blank `prompt`, `n` outside 1 to 16, `response_format: "url"`, `stream: true` | `400 LM-1001`, before any upstream call |
| An edit the provider cannot do (no prompt, a mask, a remote URL for `google`, too many images, a kind with no edit endpoint) | `400 LM-1001`, naming the provider, before any upstream call |
| A multipart file part that is empty or not an image | `400 LM-1001` |
| A body over the limit | `413 LM-1002` |
| Unknown model, wrong capability, upstream failure | As for [generation](generation.md#errors) |

Input and output images are never logged and never stored.
