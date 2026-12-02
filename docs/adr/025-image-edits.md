# ADR 025 - Image edits: image in, image out

- Status: accepted
- Date: 2026-12-02

## Context

ADR 024 serves text to image and leaves image edits out. Several image
models also take images as input: OpenAI's GPT image models and xAI's Grok
Imagine edit them (`/v1/images/edits`), Gemini's image models take image
parts next to the prompt, and QuiverAI traces a raster image into SVG
(`/v1/svgs/vectorizations`) or draws a new SVG guided by reference images.

## Decision

| # | Decision |
|---|---|
| D1 | **`POST /v1/images/edits`**, in OpenAI's shape. The JSON body carries `model`, `prompt`, `images: [{ image_url }]` (1 to 16), an optional `mask: { image_url }`, `n`, `response_format`, `output_format`. A `multipart/form-data` body, as the OpenAI SDKs send an edit, is accepted too: each `image` or `image[]` file part is one input image (turned into a base64 data URI), `mask` the mask, and every other text part a field. The response is ADR 024's. |
| D2 | **No new capability.** A model that declares `image_generation` serves both routes, and a provider that cannot edit refuses the request before any upstream call (`LM-1001`, naming the provider). Like every client fault, the refusal ends the request: a virtual model's later targets are not tried, so a virtual model meant for edits should list only targets that can do them. Usage rows keep `capability = "image_generation"`. |
| D3 | `prompt` is **optional** in the contract: Quiver vectorizes without one. Every other provider requires it and refuses the request without one. |
| D4 | An input image is an `http(s)` URL or a base64 data URI. The gateway **never fetches a URL**: it forwards it to upstreams that take URLs (OpenAI, xAI, Quiver) and refuses it for those that need the bytes (Gemini). Image bytes are request content, never logged. |
| D5 | Per kind: `quiver` without a prompt calls `svgs/vectorizations` with the one image (`n` must be 1; `auto_crop`, `target_size` and the sampling fields are forwarded), and with a prompt calls `svgs/generations` with the images as `references` (at most 14). `openai` and `vllm` call `{base}/images/edits` with the JSON body; `xai` the same path with one `image: { url, type: "image_url" }` and no mask. `google` sends the images as inline `image` parts after the prompt in the same interaction as a generation (no mask). `together` and `openrouter` have no edit endpoint in this format: refused. Masks are only forwarded to `openai` and `vllm`. |
| D6 | Accounting follows ADR 024, D6. The input estimate adds the flat per-image figure of ADR 003's vision addendum for each input image and the mask, since the bytes are never decoded. |
| D7 | Timeouts, the one-attempt rule, admission, budgets and routing are ADR 024's (D8, D9 and the 2026-12-02 amendment). |

## Consequences

- `docs/openapi.yaml` gains a route and two schemas: a contract change the
  Lab re-vendors after the release.
- axum's `multipart` feature (multer) is enabled; the body limit applies to
  multipart bodies as to JSON. A base64 data URI is a third larger than the
  file it carries, so the largest input image is about three quarters of
  `server.body_limit`.
- Quiver's `svgs/edits` (SVG in, SVG out) is not served: its input is SVG
  markup, not an image.

## Alternatives rejected

- A separate `image_edit` capability: every model that edits also generates,
  so operators would declare both for nothing, and the Lab, usage rows and
  `GET /v1/models` would gain a value with no use yet.
- Vectorization on its own route: it is image in, image out, the OpenAI SDK
  edit call already fits it, and the prompt being optional is enough.
- Fetching remote images for Gemini: the gateway does not dereference
  user-supplied URLs outside the opt-in embedding fetch stage.
