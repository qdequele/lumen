# ADR 026 - Speech to text, a sixth capability

- Status: accepted
- Date: 2026-12-03

## Context

LUMEN serves chat, embeddings, rerank, decisions and image generation. A
model that takes audio and returns text (OpenAI `whisper-1` and
`gpt-4o-transcribe`, Groq Whisper, Mistral Voxtral, ElevenLabs Scribe) has no
route. The Lab's Pipelines engine (glutony) transcribes audio and video
during ingestion and needs one hosted, metered place to do it, under the
team's own key, like every other AI step.

The vendors agree on the shape of the call more than they differ: a
`multipart/form-data` upload of one audio file plus a model id, answered
with the transcript text. OpenAI's `POST /v1/audio/transcriptions` is the de
facto format: Groq, Together, DeepInfra and vLLM serve it unchanged, Mistral
serves a close variant (no `prompt`, no `response_format`), and ElevenLabs
has its own endpoint (`POST /v1/speech-to-text`, `model_id`, `xi-api-key`).

They differ on billing: OpenAI's GPT transcribe models and Mistral report
tokens, Whisper on OpenAI reports audio seconds, Groq and ElevenLabs report
nothing, and most vendors price by the minute of audio.

## Decision

| # | Decision |
|---|---|
| D1 | A sixth capability, **`speech_to_text`** (`Capability::SpeechToText`). Not `transcription` or `audio`: the name leaves room for a `text_to_speech` capability, and `audio` is an input modality. |
| D2 | **`POST /v1/audio/transcriptions`** is the public endpoint, in OpenAI's format: a `multipart/form-data` body with a `file` part and the `model`, `language`, `prompt`, `response_format`, `temperature` text parts; every other text part is a vendor option, and a repeated part (`timestamp_granularities[]`) is a list. The OpenAI SDKs' `audio.transcriptions.create` works unchanged. A JSON body is refused (`LM-1001`): the file is binary and the gateway does not fetch remote audio. |
| D3 | The response is always JSON: `{ text, language?, duration?, segments?, words?, usage }`. `response_format` may be `json` (the default: `text` and `usage`) or `verbose_json` (also `language`, `duration`, `segments` and `words` when the upstream gives them). `text`, `srt` and `vtt` are refused (`LM-1001`): the gateway must read the transcript to count it (ADR 003), and subtitles are a follow-up. |
| D4 | **No streaming** in this version: `stream = true` is refused (`LM-1001`). |
| D5 | Accounting follows ADR 003, with audio **seconds** as a second dimension. Seconds come from the upstream (`usage.seconds`, `duration`, Mistral's `prompt_audio_seconds`, ElevenLabs' `audio_duration_secs`, or the end of its last word when the answer has no length), else from the file itself (exact for WAV, else 16 000 bytes per second, a 128 kbit/s stream). Tokens are the upstream's when reported, else estimated: 1 000 input tokens per minute of audio (OpenAI's own rate for its transcribe models) and the transcript text as output. The usage carries `estimated: true` when any count is the gateway's. |
| D6 | A model may set **`cost_per_minute`** (USD per minute of audio), added to the token cost, for vendors that bill by duration. Admission reserves the estimated input tokens, a transcript allowance (200 tokens per minute) and the minute cost of the estimated duration; it is settled to the real counts. |
| D7 | **OpenAI-format hosts** share one provider (`OpenAiTranscriptionProvider`), in three dialects. `openai` gets the client's fields as they came. `groq`, `together`, `deepinfra` and `vllm` (dialect `Whisper`) report no usage, so they are always asked for `verbose_json`, whose `duration` prices the call by the minute; the gateway trims the answer to what the client asked for. `mistral` (dialect `Mistral`) gets no `prompt` or `response_format` (its upstream rejects both); in `verbose_json` it is asked for `timestamp_granularities=segment`, unless the request names a `language` (Mistral takes one or the other). Every text part is forwarded as the text the client sent. Kinds whose upstream has no such endpoint build no route. |
| D8 | One new provider kind: **`elevenlabs`** (ElevenLabs, `xi-api-key`, BYOK eligible), on `POST /v1/speech-to-text`. `model` becomes `model_id`, `language` becomes `language_code`, and the ElevenLabs options (`diarize`, `num_speakers`, `tag_audio_events`, `timestamps_granularity`, `diarization_threshold`, `file_format`, `seed`, `temperature`, `keyterms`) are forwarded; `use_multi_channel` (a list of transcripts), `cloud_storage_url` (a remote fetch) and `webhook` (an asynchronous answer) are not; `prompt` and every other field are dropped. `verbose_json` maps its word list to OpenAI's `words` (`word`, `start`, `end`, plus `speaker_id` when diarized). |
| D9 | One attempt is given at least **270 s** and is never retried on the same model, as for images (ADR 024, amendment): a long recording takes minutes, and a timed-out transcription may still be running and billed upstream. Fallback targets still run. |
| D10 | Virtual models, fallback chains, team and platform key pools, budgets and quotas apply as for every other capability. No request field is overridable yet, and `switch` conditions are limited to `group`, `metadata` and `input_tokens` (the duration estimate in tokens). |
| D11 | The audio and the transcript are request content: never logged, never in `usage_log`. The request's `Debug` shows the file's size and media type, never its bytes. The whole multipart body is subject to `server.body_limit` (10 MiB by default); an operator serving long recordings raises it. |

## Consequences

- `GET /v1/models` can list `"capabilities": ["speech_to_text"]`, and the
  `capability` label and `usage_log.capability` gain that value.
- `docs/openapi.yaml` gains a route and its schemas: a contract change the
  Lab re-vendors after the release.
- The audio seconds reach the response and the cost, not `usage_log` or
  Prometheus: `usage_log` has no duration column yet. Adding one is a later,
  additive migration.
- The catalog generator (qdq-server) must list speech-to-text models, or
  they are declared by hand.
- `azure` (deployment URLs), `fireworks` (a separate audio host), `google`
  and Deepgram are not wired yet. Translation (`/v1/audio/translations`),
  subtitles and streaming are follow-ups.

## Alternatives rejected

- Transcription as a chat model (audio content parts): every vendor but
  OpenAI's GPT models takes audio only on a dedicated endpoint, and the
  Whisper-family hosts have no audio chat at all.
- Forwarding the upstream body unchanged: ElevenLabs and Mistral answer in
  their own shapes, and the gateway must read the text and duration to count
  the call.
- A JSON body with the audio as a data URI: no OpenAI SDK sends it, and
  base64 inflates a large upload by a third.

## Amendment 2026-12-22 - how a WAV file is timed

D5's exact WAV duration is computed from the sample rate, the channel count
and the bits per sample of an uncompressed file (PCM, float, A-law, mu-law),
the values a decoder uses. The header's byte rate only repeats them and is
ignored. A WAV holding a compressed codec, or values no recording has, is
timed by its size like any other file.
