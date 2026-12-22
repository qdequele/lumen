# Speech to text

`POST /v1/audio/transcriptions` turns an audio file into text, in OpenAI's
audio transcription format, so the OpenAI SDKs work unchanged. It is the
sixth capability, `speech_to_text`, next to chat, embeddings, rerank,
decisions and image generation
([ADR 026](../adr/026-speech-to-text-capability.md)).

## Providers

| `kind` | Models (examples) | Usage reported | Billed |
|---|---|---|---|
| `openai` | `gpt-4o-transcribe`, `gpt-4o-mini-transcribe`, `whisper-1` | tokens (GPT models), seconds (Whisper) | per token or minute |
| `groq` | `whisper-large-v3`, `whisper-large-v3-turbo` | no, estimated | per hour of audio |
| `mistral` | `voxtral-mini-latest` | tokens and seconds | per minute |
| `elevenlabs` | `scribe_v1` | no, estimated | per hour of audio |
| `together` | `openai/whisper-large-v3` | no, estimated | per minute |
| `deepinfra` | `openai/whisper-large-v3-turbo` | no, estimated | per minute |
| `vllm` | whatever a self-hosted OpenAI-compatible server exposes | if the server reports it | free |

`openai`, `groq`, `together`, `deepinfra` and `vllm` speak OpenAI's format
upstream, so every field the client sends reaches the model unchanged, as
the text it was. `groq`, `together`, `deepinfra` and `vllm` report no usage,
so the gateway always asks them for `verbose_json` and prices the call by
its `duration`; the answer is trimmed back to `json` when that is what you
asked for. `mistral` gets no `prompt` or `response_format` (Voxtral rejects
both); with `verbose_json` it is asked for segments, unless the request names
a `language` (Voxtral takes one or the other).
`elevenlabs` has its own endpoint: see [below](#elevenlabs).

## Configure a model

```toml
[[providers]]
name = "elevenlabs"
kind = "elevenlabs"
api_key_env = "ELEVENLABS_API_KEY"

[[providers.models]]
id = "elevenlabs/scribe"
upstream_id = "scribe_v1"
capabilities = ["speech_to_text"]
modalities = ["audio"]
cost_per_minute = 0.0067

[[providers]]
name = "mistral"
kind = "mistral"
api_key_env = "MISTRAL_API_KEY"

[[providers.models]]
id = "mistral/voxtral-mini"
upstream_id = "voxtral-mini-latest"
capabilities = ["speech_to_text"]
modalities = ["audio"]
cost_per_minute = 0.001
```

The model then appears in `GET /v1/models` with
`"capabilities": ["speech_to_text"]`. A `mistral` or `openai` provider block
can hold chat, embedding and speech-to-text models side by side.

## Request

The body is `multipart/form-data` with a `file` part:

```bash
curl -s http://localhost:8080/v1/audio/transcriptions \
  -H "Authorization: Bearer $LUMEN_KEY" \
  -F model=elevenlabs/scribe \
  -F file=@meeting.mp3 \
  -F language=en
```

With the OpenAI Python SDK:

```python
from openai import OpenAI

client = OpenAI(base_url="http://localhost:8080/v1", api_key="<lumen key>")
with open("meeting.mp3", "rb") as audio:
    result = client.audio.transcriptions.create(model="mistral/voxtral-mini", file=audio)
print(result.text)
```

| Field | Type | Notes |
|---|---|---|
| `file` | file | Required. The audio: mp3, wav, m4a, ogg, flac, webm, ... |
| `model` | string | Required. A foundation or virtual model serving `speech_to_text`. |
| `language` | string | ISO 639-1 code of the audio, when known. |
| `prompt` | string | A text hint (names, vocabulary). Dropped by `mistral` and `elevenlabs`. |
| `response_format` | string | `json` (default) or `verbose_json`. `text`, `srt` and `vtt` are refused. |
| `temperature` | number | 0 to 1. |
| `stream` | boolean | Not served; `true` is refused. |
| other fields | text | Forwarded when the provider understands them, dropped otherwise. A part named `name[]`, or repeated, is a list (`timestamp_granularities[]=word`). |

The whole body counts against `server.body_limit` (10 MiB by default, about
ten minutes of 128 kbit/s MP3). Raise it to serve longer recordings; the
upstreams have their own limits (25 MB on OpenAI and Groq).

## Response

```json
{
  "text": "Welcome to the weekly sync.",
  "usage": {
    "type": "tokens",
    "input_tokens": 1500,
    "output_tokens": 7,
    "total_tokens": 1507,
    "seconds": 90.0,
    "estimated": true
  }
}
```

`verbose_json` adds, when the upstream gives them, `language`, `duration`
(seconds), `segments` and `words` (`word`, `start`, `end`, plus `speaker_id`
when diarized).

## ElevenLabs

`kind = "elevenlabs"` calls `POST /v1/speech-to-text` with the `xi-api-key`
header (`base_url` defaults to `https://api.elevenlabs.io`). The gateway maps
`model` to `model_id` and `language` to `language_code`, and forwards these
options from the request: `diarize`, `num_speakers`, `tag_audio_events`,
`timestamps_granularity`, `diarization_threshold`, `file_format`, `seed`
and `keyterms`. In `verbose_json` the timed words come
back in OpenAI's `words` shape, spacing and audio events left out.

```bash
curl -s http://localhost:8080/v1/audio/transcriptions \
  -H "Authorization: Bearer $LUMEN_KEY" \
  -F model=elevenlabs/scribe -F file=@interview.wav \
  -F response_format=verbose_json -F diarize=true -F num_speakers=2
```

`elevenlabs` is BYOK eligible: a team can bring its own key.

## Tokens and cost

`usage` follows [token accounting](../operations/token-accounting.md), with
the audio duration as a second dimension:

- **seconds**: the upstream's (Whisper's `seconds`, the verbose `duration`
  the Whisper hosts are always asked for,
  Mistral's `prompt_audio_seconds`, ElevenLabs' `audio_duration_secs`, or the
  end of its last word without it), else read from the file: exact for an
  uncompressed WAV (from its sample rate, channels and sample size),
  otherwise its size at 16 000 bytes per second (a 128 kbit/s stream);
- **input tokens**: the upstream's, else 1 000 per minute of audio plus the
  prompt;
- **output tokens**: the upstream's, else estimated from the transcript.

`"estimated": true` marks a usage where any of these is the gateway's. The
seconds are in the response and the cost, not yet in `usage_log`. Cost
is `cost_per_1m_input` and `cost_per_1m_output` applied to the tokens, plus
`cost_per_minute` for the seconds. Set the one your vendor bills by.

Before the call, budgets and the TPM quota reserve the audio's estimated
tokens and minutes plus a transcript allowance of 200 tokens a minute; the
real counts are settled after.

## Timeouts

One attempt is given at least 270 seconds, even when
`first_token_timeout_ms` is lower, and is never retried on the same model: a
long recording takes minutes, and a transcription that timed out may still be
running, and billed, upstream. A virtual model's fallback targets still run.
`total_timeout_ms` caps the whole request.

## Errors

| Case | Answer |
|---|---|
| A JSON body, no `file` part, an empty file, a `response_format` other than `json` or `verbose_json`, `stream: true`, a `temperature` that is not a number from 0 to 1 | `400 LM-1001`, before any upstream call |
| A body over `server.body_limit` | `413 LM-1002` |
| Unknown model | `404 LM-2001` |
| A model that does not serve `speech_to_text` | `400 LM-2002` |
| Upstream failure | The usual upstream codes, naming the provider (see [Error codes](../errors.md)) |
