# Image rescaling

LUMEN can shrink the images of a request before it sends them to the model.
A phone photo is about 12 megapixels and several megabytes, and most models
look at far fewer pixels: the provider either shrinks the image itself, so the
upload was wasted, or bills every pixel, so the tokens were.

It is off by default. While it is off, images are forwarded exactly as
received.

## Turn it on

```toml
[image_rescale]
enabled = true

[[providers.models]]
id = "openai/gpt-6-sol"
capabilities = ["chat"]
modalities = ["text", "image"]
image_max_side = 1568   # longest side, in pixels (64 to 16384)
```

Each model has its own limit, because the right value depends on how its
provider bills images. A model without `image_max_side` gets its images as
received. With a [virtual model](../virtual-models.md), each attempt uses the
limit of the model it calls.

The section reloads without a restart, so `enabled = false` also works as a
quick way to stop all rescaling.

## Choose per request

A request can override the model's limit with a header:

| Header | Effect |
|---|---|
| `x-lumen-image-max-side: 1024` | This request's images are at most 1024 px on their longest side, whatever the model's setting |
| `x-lumen-image-max-side: off` | This request's images are sent as received |

The request always wins, in both directions: use a larger value or `off` for
a document with small text. Any other value is `400 LM-1001`, and so is a
number while `[image_rescale]` is disabled.

The header works on `/v1/chat/completions`, `/v1/embeddings`,
`/v1/decisions`, `/v1/images/edits` (JSON and multipart) and `/v1/ocr`.

## Which value, and what it saves

Input tokens of a 4032x3024 photo, from the providers' documentation
(December 2026):

| Provider | As received | At 1568 px |
|---|---|---|
| OpenAI gpt-5.5, gpt-5.6, gpt-6, default detail | 12,000 to 14,364 | 2,176 |
| Voyage multimodal | 21,773 | 3,293 |
| Anthropic, Claude 4.7 and later | up to 4,784 | 2,352 |
| OpenAI gpt-4o, gpt-4.1, gpt-5.1 | 765 (gpt-4o) | no change |
| Anthropic, older models | up to 1,568 | no change |
| Google Gemini | fixed per image | no change |
| Mistral vision | up to 3,025 | no change (1024 px saves) |
| Cohere embed | billed per image | no change |
| OCR services | billed per page | no change |

Where the tokens do not change, the upload is still much smaller, and images
over a provider's size limit are no longer refused.

Shrinking loses detail. 1568 px is a good start for photos; small text may
need more.

## What happens to an image

- Its longest side is cut to the limit and its proportions are kept. An image
  is never enlarged, and one already within the limit is not touched.
- JPEG stays JPEG, PNG stays PNG. WebP becomes JPEG, or PNG when it
  has an alpha channel.
- A photo is turned upright, then its metadata is removed, GPS position
  included. The colour profile is kept when it still describes the pixels: a
  CMYK photo is converted to RGB and loses its CMYK profile.
- If the model returns positions in pixels, they refer to the image it
  received, so to the smaller one.

## What is not rescaled

These are sent as received, and never fail the request:

- images given as an `http(s)` URL or a provider file reference, since the
  gateway does not download them. The exception is `/v1/embeddings` with
  [`[image_fetch]`](../embeddings/multimodal.md), whose images are downloaded
  by the gateway and then rescaled;
- animated images, and every GIF;
- other formats (HEIC, AVIF, TIFF, SVG, PDF);
- an edit that has a `mask`, which must keep the size of its image;
- broken images, and images over the limits below;
- lossless WebP files over about 900 KB, which could need too much memory;
- an image whose new file would be several megabytes larger than the original.

`/v1/ocr` ignores the model's setting and follows only the header: OCR is
billed per page, so shrinking saves nothing and can lose text.
`/v1/images/generations` ignores the header.

## Limits

```toml
[image_rescale]
enabled = true
max_pixels = 50000000         # one image
max_total_pixels = 200000000  # all the images of one request
max_memory_bytes = 268435456  # all images being decoded, whole process
```

The size of an image is read from its header before anything is decoded. An
image over a limit is sent as received. Rescaling uses at most half the CPU
cores.

The images of a request have 10 seconds together, waiting included; those left
are sent as received. This counts for each distinct size limit, not for the
whole request: a fallback model with another `image_max_side` rescales the
images again, in at most 10 seconds and at most half of its own first-token or
total timeout, whichever is shorter. A fallback with the same limit reuses the
images already rescaled.

Rescaling adds latency (about 70 ms for a 12-megapixel JPEG, measured on an
Apple M6),
which a faster upload to the provider usually repays.

## Tokens and metrics

When rescaling applies, budgets, quotas and [estimated usage](../operations/token-accounting.md)
follow the size of the image that is sent. Before the call, though, the
original size is reserved when it counts more, because an image that cannot be
rescaled is sent as received; the difference is given back afterwards. Usage reported by the provider is
used when there is one, as always.

`lumen_image_rescale_total{outcome}` counts images and
`lumen_image_rescale_bytes_total{direction}` the bytes before (`in`) and after
(`out`). See [Metrics](../operations/metrics.md).
