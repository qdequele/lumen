# OCR

`POST /v1/ocr` turns a document (a PDF, an Office file) or an image into
Markdown, page by page, in Mistral's OCR format, so the Mistral SDKs'
`ocr.process` works unchanged. It is the seventh capability, `ocr`, next to
chat, embeddings, rerank, decisions, image generation and speech to text
([ADR 027](adr/027-ocr-capability.md)).

## Providers

| `kind` | Models (examples) | Takes | Usage reported | Billed |
|---|---|---|---|---|
| `mistral` | `mistral-ocr-latest` | PDFs and images, inline or remote | pages | per page |
| every other kind with chat (`openai`, `vllm`, `anthropic`, `ollama`, ...) | olmOCR, dots.ocr, DeepSeek-OCR, Qwen-VL, GPT, Claude | one image, inline or remote | tokens | per token |
| `google`, `vertex_ai`, `bedrock` | Gemini, Claude on Bedrock | one image, inline only | tokens | per token |
| `azure_document_intelligence` | `prebuilt-read`, `prebuilt-layout` | PDFs and images, inline or remote | pages | per page |
| `textract` | `detect-document-text` | one image or a one-page PDF, inline only | pages | per page |
| `document_ai` | a processor's resource name | PDFs and images, inline only | pages | per page |

`mistral` is served natively: the request reaches Mistral as the client sent
it (the model replaced by its upstream id), and every field Mistral returns
reaches the client, so its newer options (`table_format`, `extract_header`,
`document_annotation_format`, ...) work without a gateway release. Every
other kind with a chat route serves OCR through it: see
[Chat-backed models](#chat-backed-models). The cloud document services
serve OCR only: see [Document services](#document-services). The full list
is in [Providers](providers.md#ocr-by-provider-kind).

## Configure a model

```toml
[[providers]]
name = "mistral"
kind = "mistral"
api_key_env = "MISTRAL_API_KEY"

[[providers.models]]
id = "mistral/ocr"
upstream_id = "mistral-ocr-latest"
capabilities = ["ocr"]
modalities = ["image"]
cost_per_page = 0.001
```

The model then appears in `GET /v1/models` with `"capabilities": ["ocr"]`. A
`mistral` provider block can hold chat, embedding, speech-to-text and OCR
models side by side.

## Chat-backed models

A model whose `capabilities` include `ocr` on any kind with a chat route
other than `mistral` is served through that chat route: a new OCR model is a
config entry, not a gateway release. Each request makes one chat call with a
single user message holding the page image then the model's prompt, not
streamed. The image is a remote URL as sent, or an inline image in canonical
form, `data:image/<subtype>;base64,<payload>` (lowercase scheme and type, no
other parameter, the payload untouched); the client's `detail` on an
`image_url` object is passed on. The token cap goes as
`max_completion_tokens` on the `openai` and `azure` kinds (current OpenAI
models refuse `max_tokens`) and as `max_tokens` on every other kind. No
temperature is sent unless the model sets `ocr_temperature`. The reply is the
page's `markdown`, with one code fence around the whole reply removed
(backticks or tildes, three or more, with an optional `markdown` or `md`
info string).

```toml
[[providers]]
name = "vllm-ocr"
kind = "vllm"
base_url = "http://localhost:8000/v1"

[[providers.models]]
id = "vllm-ocr/olmocr"
upstream_id = "allenai/olmOCR-2-7B-1025"
capabilities = ["ocr"]
modalities = ["image"]
# A placeholder: copy the prompt of the model card.
ocr_prompt = "Attached is one page of a document. Return its text as Markdown, in reading order. Return nothing else."
ocr_max_tokens = 8000
ocr_temperature = 0.1           # the model card's value

[[providers]]
name = "openai"
kind = "openai"
api_key_env = "OPENAI_API_KEY"

[[providers.models]]
id = "openai/gpt-4.1-mini"
upstream_id = "gpt-4.1-mini"
capabilities = ["chat", "ocr"]  # one model, both routes
modalities = ["text", "image"]
cost_per_1m_input = 0.40
cost_per_1m_output = 1.60
```

| Field | Default | Notes |
|---|---|---|
| `ocr_prompt` | a built-in prompt asking for a faithful GitHub-Flavored Markdown transcription, in reading order, with headings, lists and pipe tables, and nothing else | Not blank, at most 32 KiB. Operator config, never client-supplied: never logged and never echoed in an error (the admin config API returns it as stored, as it returns a virtual model's preset prompt). |
| `ocr_max_tokens` | `8192` | From 1 to 65 536. The output-token cap of one page, sent as `max_completion_tokens` on `openai` and `azure`, `max_tokens` elsewhere. |
| `ocr_temperature` | none: no temperature is sent | A finite number from 0.0 to 2.0. Set it when the model card asks for one (dedicated OCR models often want 0 or 0.1); leave it unset for current OpenAI models, which refuse one. |

All three are refused at load on a model that does not serve `ocr`, on the
kinds whose OCR is native and sends no prompt (`mistral` and the
[document services](#document-services)), and on the kinds with no chat
route (`jina`, `tei`, `voyage`, ...).

The built-in prompt suits general vision models (GPT, Claude, Gemini, Qwen-VL).
A dedicated OCR model (olmOCR, dots.ocr, DeepSeek-OCR, PaddleOCR-VL,
Nanonets-OCR, Chandra) is trained on its own prompt: copy it from the model
card into `ocr_prompt`.

What a chat-backed model takes and answers:

- **One image per request.** A `document_url` (a PDF) is refused with `400
  LM-1001` naming the model as image-only, before any upstream call: the
  gateway does not rasterize PDFs. Send each page as an `image_url` document,
  or use a model that takes PDFs (`mistral`).
- **Real images only.** An inline document must be a base64 `data:` URI of
  media type `image/...`: anything else (a PDF sent as an `image_url`, a
  `text/plain` URI) is `400 LM-1001` naming its media type, never its data,
  before any upstream call, so a chat model never answers from the prompt
  alone.
- **Remote URLs** go to the upstream when its chat API fetches them (OpenAI
  and the compatible kinds, Anthropic). `google`, `vertex_ai` and `bedrock`
  take inline images only: a remote URL is `400 LM-2004`, before any
  upstream call. `bedrock` (Converse) takes PNG, JPEG, GIF and WebP only:
  another image type (a TIFF, for example) is `400 LM-1001` naming it,
  before any upstream call, and a `bedrock` fallback target is skipped for
  it.
- **`truncated: true`** on the page when the reply stopped at
  `ocr_max_tokens` (`finish_reason: "length"`). The field is absent
  otherwise.
- `pages`, `include_image_base64`, `image_limit`, `image_min_size` and the
  Mistral-only fields are ignored. The answer has one page, index 0, with no
  `images` and `dimensions: null`; `usage_info.doc_size_bytes` is the inline
  image's size (`null` for a URL).
- **`truncated: true`** replies that opened a code fence and were cut before
  closing it lose the opening fence line.
- A reply the upstream filtered or refused (`finish_reason`
  `content_filter` or `refusal`, or no content and a `refusal`) is
  `400 LM-2013`, as on chat, never an empty page. An empty reply that
  stopped normally is a page with empty `markdown`, not an error; a reply
  with no choice at all is `502 LM-3002`.
- **Usage** is the upstream's token counts, so it is not marked estimated
  when the upstream reports them. Cost is the token prices, plus
  `cost_per_page` when set.

As a fallback target, a chat-backed model that cannot take the request (a
PDF, or a remote URL for an inline-only kind) is skipped before any upstream
call, so a chain from `mistral/ocr` to a chat model serves images from either
and PDFs from Mistral only.

## Document services

The cloud document services have their own kind and serve `ocr` only.
They return the text the service gives: plain text lines in reading order
(a newline between lines), or Markdown where the service writes it. There
are no `images`, and `dimensions` carries the service's page size when it
gives one (`width`, `height`, `unit`). `pages`, `include_image_base64`,
`image_limit`, `image_min_size` and the Mistral-only fields are dropped,
except `pages` where the service can select pages (below). They report pages,
not tokens: price them with `cost_per_page`; the tokens are estimated.

| `kind` | Takes | Returns | Limits per call |
|---|---|---|---|
| `azure_document_intelligence` | PDFs, Office files and images, inline or by URL (Azure fetches it) | `prebuilt-read`: plain text lines. `prebuilt-layout`: Markdown (headings, tables) | 500 MB and 2 000 pages on the paid tier (4 MB and 2 pages on the free tier) |
| `textract` | One image (PNG, JPEG, TIFF) or a one-page PDF, inline only | Plain text lines | 10 MB, one page |
| `document_ai` | PDFs and images (PNG, JPEG, TIFF, GIF, BMP, WebP), inline only | Plain text, per page | 40 MB and 15 pages per call (30 with imageless mode, which the gateway does not set) |

A document the service refuses (its type, its size, its page count, a URL
it cannot read) is `400 LM-1001` naming the provider and the service's
status or error code, never its message.

### Azure Document Intelligence

`kind = "azure_document_intelligence"`. `base_url` is the resource's own
endpoint (required, not a proxy in front of it: the gateway follows the poll
only on that origin, so a proxy that answers with another origin fails
closed, `502`), the key goes in the `Ocp-Apim-Subscription-Key` header, and
`api_version` defaults to `2024-11-30`. A model's `upstream_id` is the Azure
model id: `prebuilt-read` (text) or `prebuilt-layout` (Markdown).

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

[[providers.models]]
id = "azure-di/layout"
upstream_id = "prebuilt-layout"
capabilities = ["ocr"]
modalities = ["image"]
cost_per_page = 0.01
```

The gateway submits the document (`:analyze`, the inline base64 as
`base64Source` or the URL as `urlSource`, `pages` as Azure's 1-based ranges),
then polls the operation Azure names, waiting its `Retry-After` (2 s without
one, at least 1 s and at most 10 s) until the result. A poll that fails for
a passing reason (429, 5xx, a transport error) is polled again after its own
`Retry-After` (same bounds): the analysis goes on at Azure. Any other poll
error ends the call. The poll has no deadline of its own: the attempt's
timeout (at least 270 s) or the client's disconnection ends it. The key is
sent to the operation's URL only when it is on the configured endpoint (same
scheme, host and port); the gateway follows no redirect. Each page's text is
cut from the result's `content` by the page's spans. A `failed` analysis
whose error code names the content (`InvalidContent`, `UnsupportedContent`,
...) is `400 LM-1001`; any other failure, and a `succeeded` status with no
result (no `analyzeResult`, or one with no `content` or no page), is a `502`
naming the provider, never an empty page.

### AWS Textract

`kind = "textract"`. Signed with AWS SigV4 exactly like `bedrock`: the
credentials come from `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` and the
optional `AWS_SESSION_TOKEN` (re-read on every request; `api_key_env`, when
set, overrides the secret), and the region from a
`https://textract.<region>.amazonaws.com` `base_url`, else `AWS_REGION` or
`AWS_DEFAULT_REGION` (a provider with no region fails at load). A model's
`upstream_id` must be `detect-document-text`, Textract's
`DetectDocumentText`, the only operation served: any other value fails at
load.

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

The document goes inline as `Document.Bytes` (the `data:` URI's base64,
passed through). A remote URL is `400 LM-2004` before any upstream call, and
`pages` is ignored. The gateway does not check the size or the page count:
Textract refuses a PDF of more than one page or a file over 10 MB, which is
`400 LM-1001` naming its error class (`UnsupportedDocumentException`,
`BadDocumentException`, `DocumentTooLargeException`,
`InvalidParameterException`). Textract answers most errors with HTTP 400, so
the gateway reads the class: rejected credentials (`AccessDeniedException`,
`UnrecognizedClientException`, `InvalidSignatureException`,
`ExpiredTokenException`) are a `502` naming the provider, throttling
(`ThrottlingException`, `ProvisionedThroughputExceededException`,
`LimitExceededException`) a rate limit, never a client fault. A page's text
is its `LINE` blocks in the order returned, one per line; an image with no
text is one page with empty `markdown`. An answer with neither `Blocks` nor
`DocumentMetadata` carries no result: `502 LM-3002`, never an empty page.

### Google Document AI

`kind = "document_ai"`. Authenticates exactly like `vertex_ai`: the env var
named by `api_key_env` holds the full service-account key JSON, exchanged
for a cached OAuth token (scope `cloud-platform`). A model's `upstream_id`
is the processor's resource name,
`projects/{project}/locations/{location}/processors/{processor}`, optionally
followed by `/processorVersions/{version}`; any other shape fails at load.
The call goes to `https://{location}-documentai.googleapis.com` (the
location from the resource name) unless `base_url` sets another host. Use an
OCR processor (Enterprise Document OCR): the gateway reads the document's
`text` and each page's `layout`, which OCR processors answer. Other
processors (the layout parser, form and custom extractors) answer in other
fields and are not supported.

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

The document goes inline as `rawDocument.content` (the `data:` URI's
base64, passed through) with its media type, lowercased, and the gateway asks only for
the text and each page's number, size and layout (`fieldMask`). `pages`
becomes Document AI's 1-based `individualPageSelector`. A remote URL is
`400 LM-2004` before any upstream call. Each page's `markdown` is its text,
cut out of the document's text by the page layout's text segments (by
character position, in code points), and
`dimensions` is the page's `width`, `height` and `unit` as Document AI
reports them. A document with text and no page is one page holding the whole
text; an answer with no `document`, or a document with neither text nor
pages, is `502 LM-3002`, never an empty page. A 400 `INVALID_ARGUMENT` (a format, size or page count it
refuses) is `400 LM-1001` naming that status. Any other 400, such as
`FAILED_PRECONDITION` (a processor that is not enabled or not ready), is the
operator's setup: `502 LM-3003` naming the provider, not retried. A rejected
service account is a `502` naming the provider too, never a client fault. Document AI takes at most 15 pages and 40 MB per call: select
`pages` for a longer PDF.

## Request

```bash
curl -s http://localhost:8080/v1/ocr \
  -H "Authorization: Bearer $LUMEN_KEY" \
  -H "Content-Type: application/json" \
  -d '{
    "model": "mistral/ocr",
    "document": { "type": "document_url", "document_url": "https://arxiv.org/pdf/2201.04234" },
    "pages": "0-2"
  }'
```

With the Mistral Python SDK:

```python
from mistralai import Mistral

client = Mistral(server_url="http://localhost:8080", api_key="<lumen key>")
result = client.ocr.process(
    model="mistral/ocr",
    document={"type": "image_url", "image_url": "data:image/png;base64,iVBORw0..."},
)
print(result.pages[0].markdown)
```

| Field | Type | Notes |
|---|---|---|
| `model` | string | Required. A foundation or virtual model serving `ocr`. |
| `document` | object | Required. An inline `image_url` must hold an image: a PDF there is `LM-1001`. `{ "type": "document_url", "document_url": ... }` for a PDF or another document, `{ "type": "image_url", "image_url": ... }` for one image (`image_url` is a string or `{ "url": ... }`). The URL is a base64 `data:` URI or an `http(s)` URL. |
| `pages` | array or string | 0-based pages: `[0, 2]`, or a range string such as `"0-5"` or `"0,2-4"`. Forwarded as sent. |
| `include_image_base64` | boolean | Return the images found on the pages as base64. |
| `image_limit` | integer | The most images to extract. |
| `image_min_size` | integer | The least size of an extracted image. |
| `stream` | boolean | Not served; `true` is refused. |
| other fields | any | Forwarded to a Mistral model as sent. |

The gateway never fetches the document. A `data:` URI is accepted for every
model; a remote URL goes to an upstream that fetches it itself (Mistral does).
A `file` document (Mistral's Files API) is refused: send the document inline
or as a URL. The whole body counts against `server.body_limit` (10 MiB by
default): raise it to send large PDFs inline, or send them by URL.

## Response

```json
{
  "model": "mistral-ocr-2505",
  "pages": [
    {
      "index": 0,
      "markdown": "# Invoice 42\n\nTotal: 12 EUR",
      "images": [],
      "dimensions": { "dpi": 200, "height": 2200, "width": 1700 }
    }
  ],
  "usage_info": { "pages_processed": 1, "doc_size_bytes": 3456 },
  "usage": {
    "prompt_tokens": 765,
    "completion_tokens": 7,
    "total_tokens": 772,
    "pages": 1,
    "estimated": true
  }
}
```

Every other page field Mistral returns (`tables`, `hyperlinks`, `header`,
`footer`) and every other top-level field (`document_annotation`) is passed
through.

`model` is the upstream's own model name where it gives one (Mistral, and the
chat call of a chat-backed model). The document services name none: their
answer carries the gateway id of the model that served (`azure-di/read`).

## Large images

A model's `image_max_side` does not apply to OCR. To shrink an inline image
for one request, for instance one over a service's size limit, send
`x-lumen-image-max-side`. Small text may become unreadable. See
[Image rescaling](images/rescaling.md).

## Tokens and cost

`usage` follows [token accounting](operations/token-accounting.md), with the
pages as a second dimension:

- **pages**: the upstream's `pages_processed`, else the number of pages
  returned;
- **prompt tokens**: the upstream's, else 765 per page (the flat image
  estimate);
- **completion tokens**: the upstream's, else estimated from the returned
  text.

`"estimated": true` marks a usage where any token count is the gateway's.
Mistral reports pages, not tokens, so its usage is always estimated. Cost is
`cost_per_1m_input` and `cost_per_1m_output` applied to the tokens, plus
`cost_per_page` for the pages. Set the one your vendor bills by.

Before the call, budgets and the TPM quota reserve, per expected page, the
page price, the image estimate and 2 000 output tokens (a chat-backed
model's `ocr_max_tokens` when it is larger). Expected pages are 1
for an image, the number of `pages` when given, else one per 100 KB of an
inline document (at least 1), capped at what the target processes in one
call: a `textract` model reads one page whatever `pages` asks for, so it
reserves one. The real counts are settled after.

The length of a document sent as an `http(s)` URL is not known until the
provider has processed and billed it. Without `pages`, a budget reserves
`server.ocr_remote_document_pages` for it, **50** by default: that covers
ordinary contracts, reports and papers, and is $0.20 at $0.004 a page. The
trade-off:

- a longer document can still cost more than its reservation; it is settled at
  its real length and the next request is refused if the budget is spent;
- a key with less than 50 pages of budget left is refused (`LM-4001`) even for
  a short document. Name the `pages` to reserve exactly those, or send the
  document inline, where its size gives the estimate.

The TPM quota counts such a document as one page until it is settled.

## Virtual models

Virtual models, fallback chains, key pools, budgets and quotas apply as for
every other capability. No request field is overridable, and `switch`
conditions are limited to `group`, `metadata` and `input_tokens` (the page
estimate in tokens). A fallback target that cannot take the request (a PDF to
an image-only model, a remote URL to an upstream that takes none) is skipped
before any upstream call: it is not an attempt and never a circuit failure.

## Timeouts

One attempt is given at least 270 seconds, even when
`first_token_timeout_ms` is lower, and is never retried on the same model: a
long PDF takes minutes, and an OCR call that timed out may still be running,
and billed, upstream. A virtual model's fallback targets still run.
`total_timeout_ms` caps the whole request.

## Errors

| Case | Answer |
|---|---|
| No `model`, no `document`, a `file` document, another `document.type`, a URL that is neither `data:` nor `http(s)`, a malformed `pages`, `stream: true` | `400 LM-1001`, before any upstream call |
| A body over `server.body_limit` | `413 LM-1002` |
| Unknown model | `404 LM-2001` |
| A model that does not serve `ocr` | `400 LM-2002` |
| A `document_url` (a PDF) to a chat-backed model, which takes images only | `400 LM-1001` naming the model, before any upstream call |
| A remote URL to a model whose upstream cannot fetch one | `400 LM-2004`, before any upstream call |
| Mistral or a document service refuses the document: HTTP 400, 413, 415 or 422 (Document AI: a 400 `INVALID_ARGUMENT` only), whatever its message says (an "Input is too long" 413 is the document's size, not `LM-2012`) | `400 LM-1001` naming the provider and the upstream status, not retried and no fallback |
| An inline image type the chat-backed model's provider cannot send (`bedrock`: other than PNG, JPEG, GIF, WebP) | `400 LM-1001` naming the type when it is a known one, before any upstream call; such a fallback target is skipped |
| An inline document that is not an image, to a chat-backed model | `400 LM-1001` naming its media type, before any upstream call |
| A chat-backed model's upstream refuses the call (a 400, 413, 415 or 422) | As on chat: `502 LM-3003` naming the provider, or `LM-2012` / `LM-2013` |
| A chat-backed model's reply was filtered or refused | `400 LM-2013` |
| An upstream success that carries no result: Mistral with no `pages`, Textract with neither `Blocks` nor `DocumentMetadata`, Document AI with no `document` (or one with neither text nor pages), a chat-backed reply with no choice, page ranges that cover the text more than twice | `502 LM-3002` naming the provider, never an empty page that is counted and billed. A `succeeded` Azure analysis with no result is `502 LM-3003` |
| Other upstream failures (401, 403, 404, 429, 5xx, a timeout) | The usual upstream codes, naming the provider (see [Error codes](errors.md)) |

The gateway does not check the document's base64, file type or page count,
and forwards Mistral's fields unread, so a 400, 413, 415 or 422 from Mistral
or a document service is the request's fault, not the provider's: the answer
is a client error, the same document is not sent to a fallback target, and
the circuit breaker is not touched. The gateway logs that refusal at `warn`
with the provider and the status, even when the body is not JSON. This does
not cover a chat-backed model: the gateway writes its request (the prompt,
the token cap), so an upstream 400 there may be the operator's configuration
(a model that refuses `max_tokens`, for example) and keeps the class chat
gives it.

The upstream's own message is not returned (it can quote the document); the
gateway logs it for the operator at `warn`, cut before the first `http://` or
`https://` URL (wherever it starts) or `data:` URI (a `data:` at a word
start followed by more than whitespace, so prose such as "Invalid data:" is
kept), so a signed document URL never reaches the logs. The document
services (Azure Document Intelligence, Textract, Document AI) receive the
document as bare base64 or bytes, which no cut can find in a quote, so their
message is not logged at all: the log line names the provider, the status
and the vendor's error code only (`InvalidContent`, `INVALID_ARGUMENT`,
`InvalidParameterException`).

A chat-backed model's context-length and content-policy refusals keep their
own codes (`LM-2012`, `LM-2013`), as on chat.

The document, its URL, the returned text and a model's `ocr_prompt` are
never logged and never written to `usage_log`.
