# ADR 028 - Google Gemini decision models

- Status: accepted
- Date: 2026-12-17
- Amends: ADR 017 (a sixth provider kind serves `decisions`; the edge
  formats stay two)

## Context

Google released two decision models on its Gemini Developer API:
`gemini-decision-1` (2026-11-11) and `gemini-decision-2` (2026-12-15), both
at $0.10 per 1M input tokens, output free. The API
(`POST https://generativelanguage.googleapis.com/v1beta/decisions`, key in
the `x-goog-api-key` header) is close to the TypeSafe format but differs on
every point the TypeSafe-family codec (`FamilyProfile`) treats as fixed:

| | TypeSafe format | Google |
|---|---|---|
| Content field | `state` (string, object or array) | `input` (string, or content blocks `text`, `image`, `audio`, `video`, `document`, each `data` or `uri` plus `mime_type`) |
| `noul` criteria | `{"true": ..., "false": ...}` | `{"true_description": ..., "false_description": ...}` |
| `choice` criteria | option to description or `null` | option to description string (`""` allowed) |
| Text fields | a string or any JSON value | strings only |
| Question ids | any string | 1 to 64 characters of `[A-Za-z0-9_-]` |
| `usage` | `input_tokens`, `output_tokens` | `total_input_tokens`, `input_tokens_by_modality`, `total_output_tokens` (always 0), `total_tokens` |
| Response `model` | present | absent |
| Auth | bearer | `x-goog-api-key` |

Limits: 1 to 1,000 questions, `choice` 2 to 255 options, `score` 2 to 255
levels, `instructions` required on every question, 262,144-token context. A
blocked input is a `400` with `{"error": {"code": "safety", ...}}` (other
codes: `prohibited_content`, `blocklist`, `image_safety`,
`content_blocked`). Decision 1 clamps `noul` to [0.01, 0.99]; Decision 2
spans [0, 1].

The question for the edge: `/v1/decisions` detects OpenAI (`input` +
`questions` array) and TypeSafe (`state` + `questions` object). A Google
body (`input` + `questions` object) is unambiguous, so it could be a third
client format.

## Decision

| # | Decision |
|---|---|
| G1 | The existing **`google` kind serves `decisions`** next to chat, embed and images: same provider block, same key (and key pool), dispatch per model. `POST {base_url}/v1beta/decisions` (a trailing `/v1beta` on `base_url` is tolerated). |
| G2 | **Its own codec** (`decisions::google`), not a `FamilyProfile`: the content field, criteria keys, usage and auth all differ, and no client body can be forwarded verbatim (D9 does not apply). It reuses the family's answer decoding, which Google's answers match. |
| G3 | **The Google format is not a client format (yet).** `/v1/decisions` keeps two formats; a body with `input` and a `questions` object gets an `LM-1001` that names Google's format and says what to send instead. |
| G4 | Every question is **synthesized**: wire ids are positional (`q0`, `q1`, ...) so a client name Google would reject never reaches it; structured `instructions`, criteria or levels are sent as their JSON text; a `choice` option without a description, or the missing side of a one-sided predicate criteria, is sent as `""`; a level with a description as `"label: description"` (as for the family). |
| G5 | Images must be `data:<mime>;base64,` URLs with a bare MIME type. A remote `http(s)` image is refused at the edge for every provider (`LM-2004`); the edge accepts any `data:` URL, so a non-base64 one, or one whose media type has parameters, is refused by the Google provider before the call as a client error (`LM-1001`), never a `502`. Input: a string for text-only content (a TypeSafe `state` object or array as its JSON text, OpenAI messages joined with a blank line); with images, content blocks, consecutive text parts merged with a blank line (Google concatenates adjacent text blocks with no separator) and each image as `{"type": "image", "data", "mime_type"}` from its `data:` URL. OpenAI's `detail` maps to `resolution` for `low` and `high`, and is dropped otherwise. |
| G6 | Limits: 1,000 questions, `choice` 2 to 255, `score` 2 to 255, `instructions` required (a criteria-only TypeSafe `noul` is skipped in a chain, `LM-1001` alone). Images follow the model's `modalities`, as everywhere. Rerank packing: 128k estimated tokens and 100 documents per call, 4 calls in flight. |
| G7 | Usage: `total_input_tokens` and `total_output_tokens` map to `input_tokens` and `output_tokens`; missing or malformed usage falls back to the gateway's estimate (ADR 003). The response `model` is the upstream id the gateway sent. |
| G8 | Google's safety codes are content-policy codes **for this call only**: a 4xx whose top-level `error.code` is exactly one of them is `ContentFiltered` (`LM-2013`, always reported as 400), not an opaque `LM-3003`, and a virtual model with `fallback_on = ["content_filter"]` can fail over on it. The shared classifier is unchanged: it matches code keys anywhere in a body, and these words are generic enough to appear in another vendor's error that echoes request JSON. |

## Consequences

- `gemini-decision-1` and `gemini-decision-2` are configured as
  `[[providers.models]]` with `capabilities = ["decisions"]` on a `google`
  provider (`modalities = ["text", "image"]` to send images) and are valid
  targets of decision virtual models and rerank remaps.
- A TypeSafe-format client answered by Google receives a synthesized
  TypeSafe response (answers under its own question ids, `usage` as
  `input_tokens`/`output_tokens`), not Google's bytes.
- Audio, video and PDF inputs, and `uri` sources, are not reachable: the core
  input type carries text and inline images only, and the gateway refuses
  remote media URLs. Noted in `docs/backlog.md`.
- Every other error status follows the shared classification (an invalid
  key's `API_KEY_INVALID` still benches the key, ADR 018).
- Google's upstream error messages are never logged (they can quote a
  question or an option): only the provider, the status and the vendor's
  `error.code`.
- A 429 is a rate limit whatever its body (its body is not read, as for
  every provider); Google documents safety blocks as 400.

## Alternatives rejected

- **Accept the Google format at the edge** (third detected format). The
  google-genai SDK cannot be pointed at it: it calls `/v1beta/decisions`
  with `x-goog-api-key`, not `/v1/decisions` with a bearer key. Its content
  blocks carry audio, video, PDF and `uri` sources the core type cannot
  hold, so accepting it would mean a partial format that rejects much of
  what the vendor documents. Clients already reach Google models through the
  OpenAI and TypeSafe formats. Revisit when a client needs it, together
  with a `/v1beta/decisions` alias and an audio/document input part.
- **A `FamilyProfile` with more knobs** (content key, criteria keys, usage
  keys, header auth): it would turn the family's data into a second codec
  behind flags, and break the family's verbatim passthrough assumption.
- **Forward client question names as ids**: a name outside
  `[A-Za-z0-9_-]{1,64}` (allowed by both edge formats) would be an upstream
  400. Positional ids cost nothing: answers are mapped back by id anyway.
