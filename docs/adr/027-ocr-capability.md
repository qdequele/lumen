# ADR 027 - OCR, a seventh capability

- Status: accepted
- Date: 2026-12-12

## Context

LUMEN serves chat, embeddings, rerank, decisions, image generation and speech
to text. A model that takes a page (an image or a PDF) and returns its text
has no route. Two engines of the Lab need one: Scrapix runs OCR on scanned
PDF pages with a vision chat call and its own prompt, and Pipelines (glutony)
has an `ocr` step with no built-in plugin. Both need one hosted, metered
place to do it, under the team's own key, billed by the page.

OCR models come in three families, and the gateway serves all of them:

1. **A dedicated OCR endpoint.** Mistral OCR (`POST /v1/ocr`): a JSON body
   naming one document (a PDF or an image, by URL or `data:` URI), answered
   with Markdown per page, billed by the page.
2. **OCR as a chat call.** The open OCR models (olmOCR, dots.ocr,
   DeepSeek-OCR, PaddleOCR-VL, Nanonets-OCR, LightOnOCR, Chandra, Qwen-VL on
   vLLM, Together, DeepInfra, Ollama) and the general vision models (GPT,
   Claude, Gemini) take one page image and a prompt on the chat endpoint.
   Each model expects its own prompt.
3. **Cloud document services.** Azure Document Intelligence (submit, then
   poll; text or Markdown), AWS Textract (`DetectDocumentText`: one image or
   a one-page PDF, at most 10 MB, answered with text lines) and Google
   Document AI (`processors.process`: up to 15 pages and 40 MB per
   synchronous call, answered with the text and a text anchor per page).
   Textract and Document AI return plain text, not Markdown.

Only Mistral's shape is a vendor standard with SDK reach, as OpenAI's was for
transcriptions (ADR 026) and Cohere's for rerank.

## Decision

| # | Decision |
|---|---|
| D1 | A seventh capability, **`ocr`** (`Capability::Ocr`). |
| D2 | **`POST /v1/ocr`** is the public endpoint, in Mistral's format: a JSON body with `model`, `document`, and the optional `pages`, `include_image_base64`, `image_limit`, `image_min_size`. `document` is `{ "type": "document_url", "document_url": "..." }` (a PDF or another document) or `{ "type": "image_url", "image_url": "..." }` (`image_url` is a string or `{ "url": "..." }`). `pages` is a list of 0-based page indexes or Mistral's range string (`"0-5"`, `"0,2-4"`). The Mistral SDKs' `ocr.process` works unchanged. `{ "type": "file", "file_id": "..." }` is refused (`LM-1001`): the gateway has no Files API. |
| D3 | **The gateway never fetches the document.** A `data:` URI is accepted for every model. A remote `http(s)` URL is forwarded to an upstream that fetches it itself (Mistral, Azure Document Intelligence, a chat provider that accepts remote image URLs) and refused before any upstream call otherwise (`LM-2004`). This is the rule of chat vision, unchanged. |
| D4 | The response is Mistral's: `{ model, pages: [{ index, markdown, images, dimensions }], usage_info: { pages_processed, doc_size_bytes }, usage }`. `index` is 0-based. `usage` is the gateway's (ADR 003): `prompt_tokens`, `completion_tokens`, `total_tokens`, `pages`, and `estimated: true` when any count is the gateway's. A service that returns plain text (Textract, Document AI, Azure's read model) fills `markdown` with that text, lines in reading order separated by a newline: plain text is the Markdown the service can give, and callers index the text either way. `images` is empty and `dimensions` is `null` when the upstream gives neither. `model` is the model the upstream names (Mistral, a chat model); for a service that names none (Azure Document Intelligence, Textract, Document AI) it is the gateway's id of the model that served, never the upstream id, which there is the operator's own resource name. An upstream success that carries no result (no `pages`, no document, no chat choice) is an upstream error (502), never an empty page that is counted and billed; a page the upstream reports as blank stays an empty page. |
| D5 | **Mistral is served natively** (kind `mistral`, `POST /v1/ocr` upstream) and faithfully in both directions, as same-family decision calls are (ADR 017, D9): every other request field (`table_format`, `extract_header`, `extract_footer`, `include_blocks`, `confidence_scores_granularity`, `bbox_annotation_format`, `document_annotation_format`, `document_annotation_prompt`, any field Mistral adds) is forwarded, and every page field and top-level field Mistral returns (`tables`, `hyperlinks`, `header`, `footer`, `blocks`, `confidence_scores`, `document_annotation`) reaches the client. Every other upstream drops those request fields. |
| D6 | **A chat model serves OCR through its chat endpoint.** On every provider kind with a chat route other than `mistral`, a model whose capabilities include `ocr` is served by one adapter: the page image and a prompt go to the provider's chat call as one user message, and the reply is the page's `markdown` (one surrounding code fence is removed). No temperature is sent unless the model sets **`ocr_temperature`** (config): current OpenAI models refuse one, and a dedicated OCR model wants the value of its model card. An inline image must be a plain `data:image/...;base64,` URI whose subtype is a valid media type name (`LM-1001` otherwise): a chat provider that cannot translate an image must never answer from the prompt alone. A reply the upstream filtered or refused is the content-filter error of chat (`LM-2013`), never an empty page. The prompt is the model's **`ocr_prompt`** (operator-authored config, at most 32 KB, never client-supplied, never logged or echoed in errors), else a built-in default that asks for a faithful GitHub-Flavored Markdown transcription. A new OCR model is a config entry, not a release. Such a model takes **one image per request**: a `document_url` is refused (`LM-1001`, naming the model as image-only), because the gateway does not rasterize PDFs and one chat call over a whole PDF cannot answer page by page. Callers that hold a PDF send its pages as images, or name a model that takes PDFs. |
| D7 | A page cut short is said so: when the chat reply stops at the token limit (`finish_reason: "length"`), the page carries **`truncated: true`** (a gateway field, absent otherwise). The adapter asks for the model's **`ocr_max_tokens`** (config, 8192 by default, at most 65 536), sent as `max_completion_tokens` on the `openai` and `azure` kinds and as `max_tokens` elsewhere. |
| D8 | Three new provider kinds, each serving `ocr` only. **`azure_document_intelligence`**: `base_url` is the resource endpoint, the key goes in `Ocp-Apim-Subscription-Key`, `api_version` defaults to `2024-11-30`, the model's `upstream_id` is the Azure model id (`prebuilt-read`, `prebuilt-layout`). The call is `:analyze` with `base64Source` or `urlSource`, `stringIndexType=unicodeCodePoint`, `pages` translated to Azure's 1-based ranges, and `outputContentFormat=markdown` when the model id is `prebuilt-layout`; the gateway then polls `Operation-Location`, honouring `Retry-After` (at least 1 s between polls), until the result, the attempt's deadline or the client's cancellation. The result's `content` is cut into pages with each page's `spans`. **`textract`**: AWS SigV4 (the Bedrock signer and credentials format), region from the provider, `DetectDocumentText` with the document bytes; LINE blocks of a page, in the order returned, are the page's text. It takes an image or a one-page PDF of at most 10 MB; a remote URL is refused (D3) and a longer PDF is Textract's own client error. **`document_ai`**: Google service-account OAuth (the Vertex AI flow), the model's `upstream_id` is the processor's resource name (`projects/.../locations/.../processors/...`), the host is `{location}-documentai.googleapis.com` unless `base_url` is set, the call is `:process` with `rawDocument` and, when `pages` is given, `processOptions.individualPageSelector` (1-based); each page's text is the slice of `document.text` its layout's text anchor names. |
| D9 | Accounting follows ADR 003, with **pages** as a second dimension, as audio seconds are for speech to text. Pages are the upstream's count (`usage_info.pages_processed`), else the number of pages returned. Tokens are the upstream's when reported (the chat adapter), else estimated: the image estimate of ADR 003 per page as input and the returned text as output. |
| D10 | A model may set **`cost_per_page`** (USD per page, added to the token cost), for vendors that bill by the page. Admission reserves, per expected page, the page cost, the image estimate and an output allowance of 2 000 tokens (the model's `ocr_max_tokens` when it is chat-backed and asks for more); it is settled to the real counts. Expected pages: 1 for an image, the length of `pages` when given, else one page per 100 KB of document, at least 1; a target that reads a fixed number of pages whatever `pages` says (Textract: one) caps it. |
| D11 | One attempt is given at least **270 s** and is never retried on the same model, as for images and transcriptions: a long document takes minutes, and a timed-out call may still be running and billed upstream. Fallback targets still run. |
| D12 | Virtual models, fallback chains, team and platform key pools, budgets and quotas apply as for every other capability. No request field is overridable, and `switch` conditions are limited to `group`, `metadata` and `input_tokens` (the page estimate in tokens). A fallback target that cannot take the request (a PDF to an image-only model, a remote URL to an upstream that takes none, an inline image type the upstream cannot take, such as a TIFF for Bedrock's Converse) is skipped before any upstream call; it is not an attempt and never a circuit failure. |
| D13 | The document and its text are request content: never logged, never in `usage_log`. The request's `Debug` shows the document's kind, its size and its media type when that is a known one (the client writes it), never its bytes or its URL. The body is subject to `server.body_limit` (10 MiB by default, about 7.5 MB of document once base64 is counted); an operator serving large PDFs raises it. |
| D14 | **No streaming, no batch, no multipart upload** in this version. |
| D15 | **A document the upstream refuses is the client's fault.** The gateway does not check the base64, the file type or the page count, and forwards Mistral's fields unread (D5), so on a call to an upstream that takes the document as the client sent it (Mistral and the three document services) an upstream 400, 413, 415 or 422 (for Textract and Document AI, the vendor's own document error classes) answers **400 `LM-1001`** naming the provider and the upstream status, not 502 `LM-3003`, whatever the message says (a 413 worded as an input that is too long is still about the document). It is not retried and does not fail over. The upstream's own message is not returned (it can quote the document). Mistral's is logged for the operator, cut at the first URL or `data:` URI. The three document services receive the document as a bare payload, which a quote would carry with no marker to cut at, so their message is never logged: the log line holds the provider, the status and the vendor's error code. 401, 403, 404, 429 and 5xx keep their usual classes, and every such refusal is logged at `warn` for the operator. **A chat-backed model is not covered**: the gateway writes that request (prompt, token cap), so an upstream 400 keeps the classes of chat (502 `LM-3003` unless it is a context-length or content-filter error); only the cut of the logged detail applies. |

## Consequences

- `GET /v1/models` can list `"capabilities": ["ocr"]`, and the `capability`
  label and `usage_log.capability` gain that value.
- `docs/openapi.yaml` gains a route and its schemas: a contract change the
  Lab re-vendors after the release. The Lab's hosted catalog
  (`HostedGatewayCatalog`) must learn `ocr` and `cost_per_page` before a
  hosted OCR model can be declared.
- Pages reach the response and the cost, not `usage_log` or Prometheus, like
  audio seconds (ADR 026).
- Output differs between families: Mistral and `prebuilt-layout` give
  structured Markdown, the chat models give what their prompt asks for, and
  Textract, Document AI and `prebuilt-read` give plain lines with no tables
  or headings. A fallback chain across families changes the shape of the
  text; `x-lumen-model-used` says which model answered.
- The default `ocr_prompt` suits general vision models. A dedicated OCR model
  served through chat (olmOCR, dots.ocr, DeepSeek-OCR) needs its own prompt
  in `ocr_prompt`, from its model card.
- The catalog generator (qdq-server) must list OCR models, or they are
  declared by hand.
- A page is priced the same whatever the request asks of it. A vendor that
  bills more for an option (Mistral's annotations) is under-charged by
  `cost_per_page` alone; a second page price is a follow-up.
- The upstream's answer is read whole, with no size cap, as for every other
  capability; `include_image_base64` on a long remote document makes it
  large.
- Follow-ups: a multipart upload for large documents, Textract's
  `AnalyzeDocument` (tables and forms), asynchronous Textract and Document AI
  batch (both need object storage), bounding boxes for the text services in
  Mistral's `blocks` shape, a PDF content part for chat models that take one
  (Claude, Gemini), and a way to serve a Mistral chat model as an OCR model.

## Alternatives rejected

- OCR only as a chat model, with no route: Mistral OCR and the three cloud
  services have no chat form, and a chat call is billed in tokens, not pages.
- An OpenAI-shaped endpoint: OpenAI has no OCR endpoint to copy.
- A virtual-model `remap` from `ocr` to `chat`, as rerank maps to decisions
  (ADR 014): the prompt is a property of the model, not of a route, so it
  sits on the model (`ocr_prompt`) and every OCR model stays a foundation
  model that virtual models compose as usual.
- Prompts per model family compiled into the gateway: every new OCR model
  would need a release.
- Rasterizing PDFs in the gateway (PDFium): a large native dependency against
  the single-binary and 15 MB idle goals. Scrapix already rasterizes.
- Fetching remote documents in the gateway: the SSRF surface chat vision
  already refuses.
- Rebuilding Markdown (headings, tables) from the text services' geometry:
  guesswork the caller did not ask for; the text is returned as the service
  gives it.

## Amendment 2026-12-22 - pages of a remote document, and what an image is

- D10: a remote document whose request names no `pages` reserves
  `server.ocr_remote_document_pages` pages (default 50) against a budget
  instead of 1
  ([ADR 030](030-settling-unfinished-calls.md#amendment-2026-12-22---what-admission-reserves)).
- D2: an inline `image_url` must hold an image: a media type other than
  `image/*`, or the bytes of a PDF, is `LM-1001` for every target. An image is
  reserved and expected as one page, and some services read the bytes whatever
  the type says.
