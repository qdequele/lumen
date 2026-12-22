# ADR 031 - Rescaling images before they are sent to a model

- Status: Accepted
- Date: 2026-12-22
- Builds on: ADR 003 (token accounting), ADR 006, ADR 014, ADR 025, ADR 027

## Context

A phone photo is 12 megapixels and several megabytes. Most models look at far
fewer pixels: the provider either downsizes the image itself (the upload was
wasted) or bills every pixel (the tokens were wasted), and some refuse it.
Clients that cannot resize on their side want the gateway to do it.

### Where images reach a model

| Route | Image in the request | Today |
|---|---|---|
| `/v1/chat/completions` | `image_url` part, `data:` URI | forwarded (or translated) with its base64 untouched |
| | `image_url` part, `http(s)` URL | URL forwarded to a provider that fetches it, else `LM-2004` |
| | provider file reference | forwarded, else `LM-2008` |
| `/v1/embeddings` | `data:` URI | forwarded |
| | `http(s)` URL | fetched and inlined when `[image_fetch]` is on, else `LM-2005` |
| `/v1/decisions` | `data:` URI only | forwarded |
| `/v1/images/edits` | `data:` URI or multipart file (`images`, `mask`) | forwarded |
| | `http(s)` URL | URL forwarded or refused, never fetched |
| `/v1/images/generations` | vendor `references` in the body | forwarded as opaque vendor fields |
| `/v1/ocr` | `image_url` document, `data:` URI | forwarded, or decoded for the document services |
| | `document_url` document, `http(s)` URL | forwarded, never fetched |

### What the providers do with a large image (official docs, 2026-12-22)

For a 4032x3024 photo, sent as is and at 1568x1176:

| Provider | Sizing and billing | As is | At 1568 |
|---|---|---|---|
| OpenAI, 32 px patches, `detail: original` (what `auto` means on gpt-5.5, gpt-5.6 and gpt-6) | patches x 1.2; no downscale below 6000 px or more | 14,364 tokens (gpt-5.5 caps at 10,000 patches) | 2,176 tokens |
| OpenAI, 32 px patches, `detail: high` | downscaled to 2,500 patches | at most 3,000 tokens | 2,176 tokens |
| OpenAI, 512 px tiles (gpt-4o, gpt-4.1, gpt-5.1) | downscaled to 768 px on the short side | 765 tokens (gpt-4o) | 765: **nothing saved** |
| Anthropic, 4.7 and later | 28 px patches; downscaled to 2576 px and 4,784 tokens | at most 4,784 tokens | 2,352 tokens |
| Anthropic, other models | downscaled to 1568 px and 1,568 tokens | at most 1,568 tokens | at most 1,568: **nothing saved** |
| Google, `media_resolution` models | a fixed count per image (1,120 by default) | 1,120 | 1,120: **nothing saved** |
| Mistral vision | pixels / 784; downscaled to 1540 px | at most 3,025 tokens | the same: **nothing saved** (a limit of 1024 saves) |
| Voyage multimodal | pixels / 560; more than 16 Mpx or 20 MB refused | 21,773 tokens | 3,293 tokens |
| Cohere embed | billed per image; downscaled to 2.46 Mpx; more than 5 MB refused | 1 image | 1 image: **nothing saved** |
| OCR services (Mistral, Azure, Textract, Document AI) | billed per page | 1 page | 1 page: **nothing saved** |

Where no token is saved, the upload is still smaller, and Anthropic advises
resizing first to lower latency. Rescaling also avoids refusals: Anthropic
(8000 px a side, 3000 px with more than 20 images, 10 MB an image, 5 MB on
Bedrock), OpenAI (30,000 patches), Mistral (10,000 px), Textract (10,000 px,
10 MB), Azure (10,000 px), Document AI (40 Mpx).

The cost is detail. Anthropic, OpenAI and Google all warn that small text
needs resolution; Textract needs text 15 px high and Azure 12 px. A letter
page scanned at 300 dpi and cut to 1568 px is at about 143 dpi, just under
the 150 dpi both services use as their reference for 8-point text.

## Decision

### 1. Off by default, one operator switch

`[image_rescale] enabled = false`. While it is off nothing is inspected and
every request is forwarded as before. It is a dynamic section (hot reload,
`/admin/config/image_rescale`), so it also works as a kill switch: turning it
off stops all rescaling without editing the models.

### 2. A limit per model and a choice per request

- Model: `image_max_side = 1568` on a `[[providers.models]]` entry, the
  longest side in pixels, from 64 to 16384. Unset: no rescaling. There is no
  global default, because the right value depends on the model (see above).
- Request: the header `x-lumen-image-max-side`, a number in the same range,
  or `off`. A header rather than a body field, because it is the same for
  JSON and multipart bodies on every route and can never leak to an upstream.

**The request wins** in both directions, `off` included: the caller knows
whether the image holds fine print, and budgets already bound what the call
may cost. A value that is not a number in range or `off` is `400 LM-1001`. A
number while the section is disabled is `400 LM-1001` too: silently sending
the full image would hide a cost the caller asked to avoid.

With a virtual model, the limit is the one of the foundation model that
serves each attempt, so a fallback gets the image its own setting asks for.
The routing facts of a `switch` are computed before a model is chosen and
keep the flat image estimate.

### 3. OCR only on request

On `/v1/ocr` the model setting is ignored; only the header applies. OCR is
billed per page, so rescaling saves no money and can lose text. The remaining
use is an image over a service's pixel or byte limit, which the caller knows
about. `image_max_side` on a model that serves only `ocr` is refused at load,
so that it is not mistaken for something that works.

### 4. Inline images only; the gateway fetches nothing new

A remote URL is forwarded exactly as today, even when rescaling is on. The
one exception already exists: embeddings images fetched under `[image_fetch]`
are inline by then, and are rescaled. Fetching chat images would turn a
bounded resize into an outbound request to a client-chosen host, and would
need its own opt-in. Noted in the backlog.

### 5. What is done to an image

- Longest side over the limit: resized to it, aspect ratio kept (Lanczos).
  **Never upscaled**, and an image already within the limit is forwarded byte
  for byte, metadata included.
- JPEG stays JPEG (quality 90) and PNG stays PNG, so a screenshot gets no
  JPEG artifacts. WebP becomes JPEG, or PNG when it declares an alpha
  channel, since no maintained pure-Rust encoder writes lossy WebP.
- Transparency is kept, and blended correctly (premultiplied) at the edges.
- EXIF orientation is applied to the pixels, then all metadata is dropped
  (GPS position included). The ICC profile is kept.
- 16-bit samples become 8-bit.
- Animated images (GIF, animated WebP, APNG) are forwarded untouched: keeping
  one frame would change the meaning. GIF is never decoded.
- An edit request with a `mask` is forwarded untouched: the mask and the
  image must keep exactly the same size, and the area to edit its precision.

Coordinates a model returns in pixels refer to the image it received, so to
the rescaled one. This is documented for callers.

### 6. Rescaling never fails a request

An image the gateway cannot handle (unknown format, broken, over a limit
below, not done in time) is forwarded untouched and counted in
`lumen_image_rescale_total{outcome}`. So is a result whose file is larger than
the original by more than a few megabytes (a black and white scan becomes
grey), since it could pass a provider's byte limit. The upstream stays the judge of its own
input, and turning the option on can never break a call that worked.

### 7. Limits

Decoding is where a small file becomes gigabytes, so on a shared gateway:

- The format, size and memory need are read from the image headers, without
  decoding, and before admission. The decoder is then held to that size. The
  probe reads as far as the decoders' memory depends on: the first scan of a
  JPEG, every chunk of a WebP.
- `max_pixels` (50 Mpx) per image, and `max_total_pixels` (200 Mpx) decoded
  per request.
- `max_memory_bytes` (256 MiB) for all images being decoded at one time, in
  the whole process. An image reserves its worst case (a progressive JPEG or
  a 16-bit PNG needs several times a plain one); one that could never fit is
  forwarded untouched. The minimum setting is 16 MiB. A reload that changes it
  keeps counting the images being decoded. A test counts real
  allocations against the reservation, for each format and for crafted files.
- A lossless WebP reserves 256 bytes per byte of file, for the decoding tables
  it can ask for, so by default one over about 900 KB is forwarded untouched.
- Work runs on the blocking pool, on at most half the cores at a time, one
  image at a time per request, so a request with many images cannot take the
  whole queue.
- The images of one distinct limit have 10 s together, waiting included; those left
  are forwarded untouched. The primary's are done before its timeouts start. A
  fallback's run inside its own, and get at most half of them.
- A JPEG with more than 32 scans is not decoded (each scan costs a full pass).
- Cancellation (ADR 006): a client that disconnects leaves the queue, and
  running work stops at the next step (decode, resize, encode; a JPEG also
  stops during decoding). Its memory
  reservation is held until the work really stops.

It runs after admission, so a refused key costs no decoding.

### 8. A decoder panic must not stop the gateway

Release builds abort on panic, so one crafted image hitting a decoder bug
would stop the process for every tenant. The release profile now unwinds, and
a panic hook, installed in release builds, aborts the process as before **unless** the panic comes from
the image decoder, whose result is then "cannot handle" (section 6). Every
other panic behaves as it did.

### 9. Accounting describes the image sent

When rescaling is on for an attempt, the gateway knows image dimensions, so
the flat estimate per image (ADR 003) is replaced by OpenAI's tile formula,
the one that flat figure came from, on the dimensions sent. That estimate is
what usage reports when the upstream gives none.

Admission reserves at least that for each target, then keeps the dearest one
(ADR 030). Rescaling runs after it and may fail, and the original is then sent,
so each image is reserved at its original size when that counts more. An
embeddings image still to be downloaded has no known size: the highest estimate
an image can have (1,445 tokens) is reserved. Settlement gives back the difference.

A call that was sent and whose outcome stays unknown (ADR 030) settles the
same estimate, on the dimensions sent. Two cases are less exact:

- A fallback with its own limit counts as planned from the image headers, even
  when rescaling then failed and the original was sent.
- A Google image edit, and an embeddings request split into batches, report
  each upstream call from the provider layer, which does not know the
  dimensions. Unanswered calls keep the flat estimate per image, which can be
  more than was reserved for small images.

Upstream usage still wins. The media bytes counted for embeddings and OCR are
those of the image sent.

### 10. Libraries

`image` 0.25 (`jpeg`, `png`, `webp` only: `zune-jpeg`, `png`, `image-webp`)
to decode PNG and WebP and to encode, `zune-jpeg` 0.5 directly for JPEG (it
decodes at a half, a quarter or an eighth of the size, which cuts time and
memory, and can be cancelled), `fast_image_resize` 6 to resize on 8-bit samples (the
resizer of `image` works in 32-bit floats and needs several times the
memory). Pure Rust, permissive licences, MSRV under ours.

## Alternatives rejected

- **On by default**: changes what models see, and saves nothing on many.
- **A body field**: needs stripping on five routes and in multipart, and any
  miss sends an unknown field upstream.
- **An operator cap the client cannot exceed**: budgets do that job, and a
  cap would silently blur documents.
- **Refusing images that cannot be handled**: makes an optimization a new
  source of failures.
- **A separate decoding process**: isolates crashes fully, but breaks the
  single-binary promise for an option that is off by default.

## Measurements

Release build, Apple M6 shared with other builds, longest side 1568 px, median
of 9 runs. Peak memory counts every allocation, the decoded base64 included.

| Image | Time | Peak memory | Reserved | File |
|---|---|---|---|---|
| 12 Mpx JPEG (4032x3024) | 72 ms | 32 MB | 59 MB | 3.3 MB to 264 KB |
| the same, progressive | 139 ms | 68 MB | 179 MB | 2.9 MB to 264 KB |
| 44 Mpx JPEG (7680x5760) | 88 ms | 28 MB | 55 MB | 1.9 MB to 141 KB |
| 12 Mpx PNG | 130 ms | 57 MB | 124 MB | 12.6 MB to 1.7 MB |
| 12 Mpx lossy WebP | 353 ms | 65 MB | 125 MB | 2.7 MB to 263 KB |
| 1920x1080 PNG | 34 ms | 16 MB | 44 MB | 1.8 MB to 1.3 MB |

Reading a header takes under a microsecond. With the default budget, four
12 Mpx JPEGs decode at one time (fewer on machines with under eight cores).

The macOS release binary grows from 20.1 MB to 25.0 MB: 3.4 MB for unwinding
(section 8), 1.6 MB for the libraries and this code.
