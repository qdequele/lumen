//! OpenAI-format speech to text (ADR 026), shared by every host that serves
//! `POST {base}/audio/transcriptions` as a multipart upload.
//!
//! The hosts agree on the request (`file`, `model`, `language`,
//! `temperature`) and on the response (`text`, with `language`, `duration`,
//! `segments` and `words` in `verbose_json`), and differ in what they accept
//! on top, captured by [`TranscriptionDialect`]:
//!
//! * OpenAI, Groq, Together, DeepInfra and vLLM take `prompt` and
//!   `response_format`, and a list field as repeated `name[]` parts
//!   (`timestamp_granularities[]=word`); every other client field is
//!   forwarded as is;
//! * the Whisper hosts (Groq, Together, DeepInfra, vLLM) report no usage, so
//!   they are always asked for `verbose_json`, whose `duration` prices the
//!   call by the minute; the gateway trims the answer to `json` when that is
//!   what the client asked for. OpenAI itself is not: its GPT transcribe
//!   models reject `verbose_json` and report tokens;
//! * Mistral (Voxtral) rejects `prompt` and `response_format`, takes a list
//!   as repeated `name` parts, and returns `segments` only when
//!   `timestamp_granularities` asks for them, so a `verbose_json` request
//!   with none asks for segments.
//!
//! Usage: OpenAI's GPT transcribe models report tokens, Whisper on OpenAI
//! reports `seconds`, Mistral reports tokens and `prompt_audio_seconds`, the
//! others nothing. Whatever is missing, the gateway estimates (ADR 003).
//!
//! The audio is forwarded from the shared [`bytes::Bytes`] buffer without a
//! copy, and never logged.

use async_trait::async_trait;
use lumen_core::transcription::RESPONSE_FORMAT_VERBOSE_JSON;
use lumen_core::{
    AudioFile, ProviderError, TranscriptionProvider, TranscriptionRequest, TranscriptionResponse,
    TranscriptionUsage,
};
use reqwest::multipart::{Form, Part};
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value};
use std::fmt;
use tokio_util::sync::CancellationToken;

use crate::http::post_multipart;
use crate::kind::ProviderKind;

/// Request fields the gateway owns; never forwarded from the client's extras.
pub(crate) const RESERVED_FIELDS: &[&str] = &[
    "model",
    "file",
    "language",
    "prompt",
    "response_format",
    "temperature",
    "stream",
];

/// How one host's transcription endpoint differs from OpenAI's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TranscriptionDialect {
    /// OpenAI itself: the client's `response_format` is sent as is.
    OpenAi,
    /// A host that copies OpenAI's endpoint but reports no usage: always
    /// asked for `verbose_json`, for the audio `duration`.
    Whisper,
    /// Mistral: no `prompt` or `response_format`, list fields without `[]`.
    Mistral,
}

impl TranscriptionDialect {
    /// The dialect of a kind whose upstream serves OpenAI-format
    /// transcription, or `None` when it has no such endpoint (checked
    /// against vendor docs, 2026-12).
    #[must_use]
    pub const fn for_kind(kind: ProviderKind) -> Option<Self> {
        match kind {
            ProviderKind::Openai => Some(Self::OpenAi),
            ProviderKind::Groq
            | ProviderKind::Together
            | ProviderKind::Deepinfra
            | ProviderKind::Vllm => Some(Self::Whisper),
            ProviderKind::Mistral => Some(Self::Mistral),
            _ => None,
        }
    }
}

/// A speech-to-text provider for an OpenAI-format transcription endpoint.
pub struct OpenAiTranscriptionProvider {
    client: reqwest::Client,
    provider_name: String,
    base_url: String,
    /// Bearer token. Redacted from `Debug`; never logged.
    api_key: Option<String>,
    dialect: TranscriptionDialect,
}

impl OpenAiTranscriptionProvider {
    /// Construct a provider for the endpoint under `base_url` (which carries
    /// the version prefix, e.g. `https://api.openai.com/v1`).
    #[must_use]
    pub fn new(
        client: reqwest::Client,
        provider_name: impl Into<String>,
        base_url: &str,
        api_key: Option<String>,
        dialect: TranscriptionDialect,
    ) -> Self {
        Self {
            client,
            provider_name: provider_name.into(),
            base_url: base_url.trim_end_matches('/').to_owned(),
            api_key,
            dialect,
        }
    }
}

/// Redacted so the API key can never reach a log line via `{:?}`.
impl fmt::Debug for OpenAiTranscriptionProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenAiTranscriptionProvider")
            .field("provider_name", &self.provider_name)
            .field("base_url", &self.base_url)
            .field("dialect", &self.dialect)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .finish_non_exhaustive()
    }
}

#[derive(Deserialize)]
struct UpstreamResponse {
    #[serde(default)]
    text: String,
    #[serde(default)]
    language: Option<String>,
    #[serde(default, deserialize_with = "lenient_f64")]
    duration: Option<f64>,
    #[serde(default)]
    segments: Option<Value>,
    #[serde(default)]
    words: Option<Value>,
    #[serde(default)]
    usage: Option<UpstreamUsage>,
}

/// OpenAI names the counts `input_tokens` / `output_tokens` (or reports
/// `seconds` for Whisper); Mistral uses the chat names and
/// `prompt_audio_seconds`.
#[derive(Deserialize)]
///
/// Each name is its own field (not a serde alias), so a host that sends both
/// spellings does not fail the parse of a call it already billed.
struct UpstreamUsage {
    #[serde(default)]
    input_tokens: Option<u64>,
    #[serde(default)]
    prompt_tokens: Option<u64>,
    #[serde(default)]
    output_tokens: Option<u64>,
    #[serde(default)]
    completion_tokens: Option<u64>,
    #[serde(default, deserialize_with = "lenient_f64")]
    seconds: Option<f64>,
    #[serde(default, deserialize_with = "lenient_f64")]
    prompt_audio_seconds: Option<f64>,
}

impl UpstreamUsage {
    fn input(&self) -> u64 {
        self.input_tokens.or(self.prompt_tokens).unwrap_or(0)
    }

    fn output(&self) -> u64 {
        self.output_tokens.or(self.completion_tokens).unwrap_or(0)
    }

    fn seconds(&self) -> Option<f64> {
        self.seconds.or(self.prompt_audio_seconds)
    }
}

#[async_trait]
impl TranscriptionProvider for OpenAiTranscriptionProvider {
    async fn transcribe(
        &self,
        req: TranscriptionRequest,
        cancel: CancellationToken,
    ) -> Result<TranscriptionResponse, ProviderError> {
        let form = self.form(&req)?;
        let url = format!("{}/audio/transcriptions", self.base_url);
        let auth = self.api_key.as_deref().map(|k| format!("Bearer {k}"));
        let headers: Vec<(&str, &str)> = auth
            .as_deref()
            .map(|v| ("authorization", v))
            .into_iter()
            .collect();
        let bytes = post_multipart(
            &self.client,
            &url,
            form,
            &headers,
            &self.provider_name,
            &cancel,
        )
        .await?;
        let parsed: UpstreamResponse = serde_json::from_slice(&bytes)
            .map_err(|e| ProviderError::Translation(format!("transcription response: {e}")))?;
        let usage = parsed.usage.as_ref();
        Ok(TranscriptionResponse {
            text: parsed.text,
            language: parsed.language.filter(|l| !l.is_empty()),
            duration: parsed.duration,
            segments: parsed.segments.filter(|v| !v.is_null()),
            words: parsed.words.filter(|v| !v.is_null()),
            usage: usage
                .filter(|u| u.input() > 0 || u.output() > 0)
                .map(|u| TranscriptionUsage {
                    input_tokens: u.input(),
                    output_tokens: u.output(),
                    total_tokens: u.input().saturating_add(u.output()),
                    seconds: None,
                    estimated: None,
                }),
            upstream_seconds: usage
                .and_then(UpstreamUsage::seconds)
                .or(parsed.duration)
                .filter(|s| s.is_finite() && *s > 0.0),
        })
    }

    fn transcription_provider_name(&self) -> &str {
        &self.provider_name
    }
}

impl OpenAiTranscriptionProvider {
    /// The multipart body for this host.
    fn form(&self, req: &TranscriptionRequest) -> Result<Form, ProviderError> {
        let mut form = Form::new()
            .text("model", req.model.clone())
            .part("file", file_part(&req.file, &self.provider_name)?);
        if let Some(language) = &req.language {
            form = form.text("language", language.clone());
        }
        if let Some(temperature) = req.temperature {
            form = form.text("temperature", temperature.to_string());
        }
        let mut extra = forwarded(&req.extra);
        match self.dialect {
            TranscriptionDialect::OpenAi => {
                if let Some(prompt) = &req.prompt {
                    form = form.text("prompt", prompt.clone());
                }
                if let Some(format) = &req.response_format {
                    form = form.text("response_format", format.clone());
                }
            }
            TranscriptionDialect::Whisper => {
                if let Some(prompt) = &req.prompt {
                    form = form.text("prompt", prompt.clone());
                }
                form = form.text("response_format", RESPONSE_FORMAT_VERBOSE_JSON);
            }
            TranscriptionDialect::Mistral => {
                // Segments come back only when asked for, and Mistral takes
                // timestamps or a `language`, not both.
                if req.verbose()
                    && req.language.is_none()
                    && !extra.contains_key("timestamp_granularities")
                {
                    extra.insert(
                        "timestamp_granularities".to_owned(),
                        Value::Array(vec![Value::from("segment")]),
                    );
                }
            }
        }
        let list_suffix = match self.dialect {
            TranscriptionDialect::OpenAi | TranscriptionDialect::Whisper => "[]",
            TranscriptionDialect::Mistral => "",
        };
        Ok(add_fields(form, &extra, list_suffix))
    }
}

/// The client's extra fields minus the gateway-owned ones.
pub(crate) fn forwarded(extra: &Map<String, Value>) -> Map<String, Value> {
    extra
        .iter()
        .filter(|(k, _)| !RESERVED_FIELDS.contains(&k.as_str()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// The audio as a multipart file part, streamed from the shared buffer.
pub(crate) fn file_part(file: &AudioFile, provider: &str) -> Result<Part, ProviderError> {
    let len = u64::try_from(file.bytes.len()).unwrap_or(u64::MAX);
    let filename = upload_name(file);
    Part::stream_with_length(reqwest::Body::from(file.bytes.clone()), len)
        .file_name(filename)
        .mime_str(file.media_type())
        .map_err(|_| ProviderError::UnsupportedInput {
            provider: provider.to_owned(),
            reason: "an audio file whose media type is not a valid MIME type".to_owned(),
        })
}

/// The file name sent upstream: the client's, given an extension from the
/// media type when it has no known audio one (hosts tell the container by
/// the extension, and refuse `blob`).
fn upload_name(file: &AudioFile) -> String {
    const KNOWN: &[&str] = &[
        "mp3", "mpga", "mpeg", "wav", "m4a", "mp4", "ogg", "oga", "opus", "flac", "webm",
    ];
    let has_known = file
        .filename
        .rsplit_once('.')
        .is_some_and(|(_, ext)| KNOWN.contains(&ext.to_ascii_lowercase().as_str()));
    if has_known {
        return file.filename.clone();
    }
    let ext = match file.media_type() {
        "audio/mpeg" | "audio/mp3" => "mp3",
        "audio/wav" | "audio/x-wav" | "audio/wave" => "wav",
        "audio/mp4" | "audio/m4a" | "audio/x-m4a" => "m4a",
        "audio/ogg" | "audio/opus" => "ogg",
        "audio/flac" | "audio/x-flac" => "flac",
        "audio/webm" => "webm",
        _ => {
            return if file.filename.is_empty() {
                "audio".to_owned()
            } else {
                file.filename.clone()
            }
        }
    };
    let stem = if file.filename.is_empty() {
        "audio"
    } else {
        file.filename.as_str()
    };
    format!("{stem}.{ext}")
}

/// Add every field of `fields` as a text part: a string as is, a list as one
/// part per item named `{name}{list_suffix}`, any other value as its JSON
/// text (`true`, `2`). Null values are skipped.
pub(crate) fn add_fields(mut form: Form, fields: &Map<String, Value>, list_suffix: &str) -> Form {
    for (name, value) in fields {
        match value {
            Value::Null => {}
            Value::Array(items) => {
                for item in items {
                    if let Some(text) = text_of(item) {
                        form = form.text(format!("{name}{list_suffix}"), text);
                    }
                }
            }
            other => {
                if let Some(text) = text_of(other) {
                    form = form.text(name.clone(), text);
                }
            }
        }
    }
    form
}

fn text_of(value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        other => Some(other.to_string()),
    }
}

/// A number, or a string holding one (some hosts quote `duration`).
pub(crate) fn lenient_f64<'de, D: Deserializer<'de>>(d: D) -> Result<Option<f64>, D::Error> {
    Ok(match Option::<Value>::deserialize(d)? {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => s.trim().parse().ok(),
        _ => None,
    })
    .map(|v: Option<f64>| v.filter(|f| f.is_finite()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_kinds_with_the_endpoint_have_a_dialect() {
        assert_eq!(
            TranscriptionDialect::for_kind(ProviderKind::Openai),
            Some(TranscriptionDialect::OpenAi)
        );
        assert_eq!(
            TranscriptionDialect::for_kind(ProviderKind::Groq),
            Some(TranscriptionDialect::Whisper)
        );
        assert_eq!(
            TranscriptionDialect::for_kind(ProviderKind::Mistral),
            Some(TranscriptionDialect::Mistral)
        );
        for kind in [
            ProviderKind::Anthropic,
            ProviderKind::Deepseek,
            ProviderKind::Openrouter,
            ProviderKind::Cohere,
        ] {
            assert_eq!(TranscriptionDialect::for_kind(kind), None, "{kind:?}");
        }
    }

    #[test]
    fn reserved_fields_are_not_forwarded() {
        let mut extra = Map::new();
        extra.insert("model".to_owned(), Value::from("x"));
        extra.insert("diarize".to_owned(), Value::Bool(true));
        let kept = forwarded(&extra);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept["diarize"], Value::Bool(true));
    }

    #[test]
    fn durations_parse_from_numbers_and_strings() {
        let r: UpstreamResponse = serde_json::from_str(r#"{"text":"t","duration":"2.5"}"#).unwrap();
        assert_eq!(r.duration, Some(2.5));
        let r: UpstreamResponse = serde_json::from_str(r#"{"text":"t","duration":3}"#).unwrap();
        assert_eq!(r.duration, Some(3.0));
        let r: UpstreamResponse = serde_json::from_str(r#"{"text":"t","duration":null}"#).unwrap();
        assert_eq!(r.duration, None);
    }

    #[test]
    fn both_usage_spellings_parse_and_the_openai_one_wins() {
        let r: UpstreamResponse = serde_json::from_str(
            r#"{"text":"t","usage":{"input_tokens":5,"prompt_tokens":7,"seconds":2,"prompt_audio_seconds":3}}"#,
        )
        .unwrap();
        let u = r.usage.unwrap();
        assert_eq!(u.input(), 5);
        assert_eq!(u.seconds(), Some(2.0));
    }

    #[test]
    fn an_upload_without_an_audio_extension_gets_one() {
        let file = |name: &str, bytes: &'static [u8]| AudioFile {
            bytes: bytes::Bytes::from_static(bytes),
            filename: name.to_owned(),
            media_type: None,
        };
        assert_eq!(upload_name(&file("talk.MP3", b"ID3")), "talk.MP3");
        assert_eq!(upload_name(&file("blob", b"ID3")), "blob.mp3");
        assert_eq!(upload_name(&file("", b"OggS")), "audio.ogg");
        assert_eq!(upload_name(&file("", b"????")), "audio");
    }

    #[test]
    fn debug_redacts_the_key() {
        let p = OpenAiTranscriptionProvider::new(
            reqwest::Client::new(),
            "openai",
            "https://api.openai.com/v1",
            Some("sk-secret".to_owned()),
            TranscriptionDialect::OpenAi,
        );
        let shown = format!("{p:?}");
        assert!(!shown.contains("sk-secret"), "{shown}");
    }
}
