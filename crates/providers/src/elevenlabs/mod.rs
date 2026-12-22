//! ElevenLabs provider - speech to text (Scribe models, ADR 026).
//!
//! ElevenLabs' transcription endpoint is `POST /v1/speech-to-text`, a
//! multipart upload authenticated with the `xi-api-key` header. It names the
//! model `model_id` and the language `language_code`, and answers
//! `{ language_code, language_probability, text, words }`, where `words`
//! holds the timed words, the spacing between them and tagged audio events,
//! plus the length of the audio in `audio_duration_secs`. It reports no
//! tokens: the gateway estimates them (ADR 003). An answer without the length
//! falls back to the end of the last timed item.
//!
//! The ElevenLabs options in [`FORWARDED_FIELDS`] are forwarded when the
//! client sends them; `prompt` and every other field are dropped. In
//! `verbose_json` the words are returned in OpenAI's shape (`word`, `start`,
//! `end`, plus `speaker_id` when diarized).

use async_trait::async_trait;
use lumen_core::{
    ProviderError, TranscriptionProvider, TranscriptionRequest, TranscriptionResponse,
};
use reqwest::multipart::Form;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::fmt;
use tokio_util::sync::CancellationToken;

use crate::http::post_multipart;
use crate::transcription::{add_fields, file_part, lenient_f64};

/// Default ElevenLabs API base (no version prefix: paths carry `/v1`).
pub const DEFAULT_BASE_URL: &str = "https://api.elevenlabs.io";

/// The header carrying the API key.
pub(crate) const API_KEY_HEADER: &str = "xi-api-key";

/// ElevenLabs request fields forwarded verbatim from the client's extras.
/// Not `use_multi_channel` (its answer is a `transcripts` list, not one
/// transcript), `cloud_storage_url` (the gateway does not have upstreams
/// fetch remote audio) or `webhook` (the answer would be asynchronous).
const FORWARDED_FIELDS: &[&str] = &[
    "diarize",
    "num_speakers",
    "tag_audio_events",
    "timestamps_granularity",
    "diarization_threshold",
    "file_format",
    "seed",
    "keyterms",
];

/// An ElevenLabs speech-to-text provider.
pub struct ElevenLabsProvider {
    client: reqwest::Client,
    provider_name: String,
    base_url: String,
    /// The `xi-api-key`. Redacted from `Debug`; never logged.
    api_key: Option<String>,
}

impl ElevenLabsProvider {
    /// Construct a provider; `base_url` defaults to [`DEFAULT_BASE_URL`].
    #[must_use]
    pub fn new(
        client: reqwest::Client,
        provider_name: impl Into<String>,
        base_url: Option<String>,
        api_key: Option<String>,
    ) -> Self {
        Self {
            client,
            provider_name: provider_name.into(),
            base_url: base_url.map_or_else(
                || DEFAULT_BASE_URL.to_owned(),
                |url| url.trim_end_matches('/').to_owned(),
            ),
            api_key,
        }
    }
}

/// Redacted so the API key can never reach a log line via `{:?}`.
impl fmt::Debug for ElevenLabsProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ElevenLabsProvider")
            .field("provider_name", &self.provider_name)
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .finish_non_exhaustive()
    }
}

#[derive(Deserialize)]
struct UpstreamResponse {
    #[serde(default)]
    text: String,
    #[serde(default)]
    language_code: Option<String>,
    #[serde(default)]
    words: Vec<UpstreamWord>,
    /// Length of the transcribed audio, silence included.
    #[serde(default, deserialize_with = "lenient_f64")]
    audio_duration_secs: Option<f64>,
}

#[derive(Deserialize)]
struct UpstreamWord {
    #[serde(default)]
    text: String,
    #[serde(default, deserialize_with = "lenient_f64")]
    start: Option<f64>,
    #[serde(default, deserialize_with = "lenient_f64")]
    end: Option<f64>,
    /// `word`, `spacing` or `audio_event`.
    #[serde(default, rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    speaker_id: Option<String>,
}

#[async_trait]
impl TranscriptionProvider for ElevenLabsProvider {
    async fn transcribe(
        &self,
        req: TranscriptionRequest,
        cancel: CancellationToken,
    ) -> Result<TranscriptionResponse, ProviderError> {
        let mut form = Form::new()
            .text("model_id", req.model.clone())
            .part("file", file_part(&req.file, &self.provider_name)?);
        if let Some(language) = &req.language {
            form = form.text("language_code", language.clone());
        }
        if let Some(temperature) = req.temperature {
            form = form.text("temperature", temperature.to_string());
        }
        let extra: Map<String, Value> = req
            .extra
            .iter()
            .filter(|(k, _)| FORWARDED_FIELDS.contains(&k.as_str()))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let form = add_fields(form, &extra, "");

        let url = format!("{}/v1/speech-to-text", self.base_url);
        let headers: Vec<(&str, &str)> = self
            .api_key
            .as_deref()
            .map(|k| (API_KEY_HEADER, k))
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
            .map_err(|e| ProviderError::Translation(format!("speech-to-text response: {e}")))?;

        let last_word_end = parsed
            .words
            .iter()
            .filter_map(|w| w.end)
            .fold(None, |max: Option<f64>, end| {
                Some(max.map_or(end, |m| m.max(end)))
            });
        let duration = parsed
            .audio_duration_secs
            .filter(|d| *d > 0.0)
            .or(last_word_end)
            .filter(|d| *d > 0.0);
        let words: Vec<Value> = parsed
            .words
            .iter()
            .filter(|w| w.kind.as_deref().is_none_or(|k| k == "word"))
            .map(|w| {
                let mut word = json!({ "word": w.text, "start": w.start, "end": w.end });
                if let (Some(speaker), Some(obj)) = (&w.speaker_id, word.as_object_mut()) {
                    obj.insert("speaker_id".to_owned(), Value::from(speaker.clone()));
                }
                word
            })
            .collect();
        Ok(TranscriptionResponse {
            text: parsed.text,
            language: parsed.language_code.filter(|l| !l.is_empty()),
            duration,
            segments: None,
            words: (!words.is_empty()).then_some(Value::Array(words)),
            usage: None,
            upstream_seconds: duration,
        })
    }

    fn transcription_provider_name(&self) -> &str {
        &self.provider_name
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_redacts_the_key() {
        let p = ElevenLabsProvider::new(
            reqwest::Client::new(),
            "elevenlabs",
            None,
            Some("xi-secret".to_owned()),
        );
        let shown = format!("{p:?}");
        assert!(!shown.contains("xi-secret"), "{shown}");
        assert!(shown.contains(DEFAULT_BASE_URL), "{shown}");
    }
}
