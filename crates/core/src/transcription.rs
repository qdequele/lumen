//! Speech-to-text types (ADR 026).
//!
//! The public shape is OpenAI's `POST /v1/audio/transcriptions`: a multipart
//! upload of one audio file plus a model id and a few text fields, answered
//! with the transcript `text` and a `usage` (ADR 003). The audio and the
//! transcript are request content: never logged and never written to
//! `usage_log`. [`AudioFile`]'s `Debug` shows only the size and media type.

use crate::error::GatewayError;
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::fmt;

/// The `response_format` served when the request names none.
pub const RESPONSE_FORMAT_JSON: &str = "json";
/// The `response_format` that adds `language`, `duration`, `segments` and
/// `words` to the response.
pub const RESPONSE_FORMAT_VERBOSE_JSON: &str = "verbose_json";

/// The uploaded audio: its bytes (a cheap, shareable [`Bytes`]), the file
/// name the client gave and the part's media type.
#[derive(Clone, PartialEq, Eq)]
pub struct AudioFile {
    /// The raw audio bytes, as uploaded.
    pub bytes: Bytes,
    /// The client's file name (`speech.mp3`). Upstreams use its extension
    /// to tell the container, so it is forwarded.
    pub filename: String,
    /// The part's `Content-Type`, when the client sent a specific one.
    pub media_type: Option<String>,
}

/// Never prints the audio itself: it is request content and can be large.
impl fmt::Debug for AudioFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AudioFile")
            .field("bytes", &format_args!("<{} bytes>", self.bytes.len()))
            .field("media_type", &self.media_type)
            .finish_non_exhaustive()
    }
}

impl AudioFile {
    /// The media type to send upstream: the part's own, else one inferred
    /// from the file's signature or extension, else
    /// `application/octet-stream`.
    #[must_use]
    pub fn media_type(&self) -> &str {
        self.media_type
            .as_deref()
            .filter(|t| !t.is_empty() && *t != "application/octet-stream")
            .or_else(|| sniff_audio_media_type(&self.bytes))
            .or_else(|| media_type_of_extension(&self.filename))
            .unwrap_or("application/octet-stream")
    }

    /// The audio's duration in seconds, read from a WAV header when the file
    /// is one, else estimated from its size at
    /// [`ESTIMATED_BYTES_PER_SECOND`]. Never zero for a non-empty file.
    #[must_use]
    pub fn estimated_seconds(&self) -> f64 {
        if let Some(seconds) = wav_duration(&self.bytes) {
            return seconds;
        }
        // A byte count far below 2^52 converts exactly.
        #[allow(clippy::cast_precision_loss)]
        let len = self.bytes.len() as f64;
        (len / ESTIMATED_BYTES_PER_SECOND).max(MIN_SECONDS)
    }
}

/// Bytes per second assumed for a compressed file whose header the gateway
/// does not read: a 128 kbit/s stream (MP3, M4A, OGG at a common bitrate).
pub const ESTIMATED_BYTES_PER_SECOND: f64 = 16_000.0;

/// The least duration counted for a non-empty file, so a tiny clip never
/// settles at zero.
const MIN_SECONDS: f64 = 0.1;

/// A speech-to-text request, as read from the multipart body.
#[derive(Debug, Clone, PartialEq)]
pub struct TranscriptionRequest {
    /// Client-facing model id (the upstream id once routed).
    pub model: String,
    /// The audio to transcribe.
    pub file: AudioFile,
    /// The spoken language (ISO 639-1, `en`), when the client knows it.
    pub language: Option<String>,
    /// A text hint (vocabulary, style). Dropped by upstreams without one.
    pub prompt: Option<String>,
    /// `json` (default) or `verbose_json`; anything else is refused.
    pub response_format: Option<String>,
    /// Sampling temperature, when the client sets one.
    pub temperature: Option<f64>,
    /// Streaming is not served yet; `true` is refused.
    pub stream: bool,
    /// Every other text field (`timestamp_granularities`, vendor options),
    /// as JSON values: a repeated field is an array. A provider forwards the
    /// ones its upstream understands and drops the rest.
    pub extra: Map<String, Value>,
}

impl TranscriptionRequest {
    /// Whether the client asked for `verbose_json`.
    #[must_use]
    pub fn verbose(&self) -> bool {
        self.response_format.as_deref() == Some(RESPONSE_FORMAT_VERBOSE_JSON)
    }

    /// Check the request contract before any routing or upstream call.
    ///
    /// # Errors
    /// `LM-1001` naming the offending field: a blank `model`, an empty
    /// `file`, a `response_format` other than `json` or `verbose_json`, a
    /// `temperature` outside `0..=1`, or `stream = true`.
    pub fn validate(&self) -> Result<(), GatewayError> {
        let invalid = |msg: String| Err(GatewayError::InvalidRequest(msg));
        if self.model.trim().is_empty() {
            return invalid("`model` must not be empty".to_owned());
        }
        if self.file.bytes.is_empty() {
            return invalid("`file` must not be empty".to_owned());
        }
        if let Some(format) = self.response_format.as_deref() {
            if format != RESPONSE_FORMAT_JSON && format != RESPONSE_FORMAT_VERBOSE_JSON {
                return invalid(format!(
                    "`response_format` must be \"{RESPONSE_FORMAT_JSON}\" or \
                     \"{RESPONSE_FORMAT_VERBOSE_JSON}\": the gateway answers in JSON"
                ));
            }
        }
        if self
            .temperature
            .is_some_and(|t| !t.is_finite() || !(0.0..=1.0).contains(&t))
        {
            return invalid("`temperature` must be between 0 and 1".to_owned());
        }
        if self.stream {
            return invalid("`stream` is not supported for speech to text".to_owned());
        }
        Ok(())
    }
}

/// Token and duration accounting for a speech-to-text call (ADR 003, 026).
///
/// Serialized with `"type": "tokens"` so the OpenAI SDKs parse it as their
/// token usage; `seconds` is the audio duration counted.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct TranscriptionUsage {
    /// Audio (and prompt) tokens.
    #[serde(default)]
    pub input_tokens: u64,
    /// Transcript tokens.
    #[serde(default)]
    pub output_tokens: u64,
    /// `input_tokens + output_tokens`.
    #[serde(default)]
    pub total_tokens: u64,
    /// Seconds of audio, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seconds: Option<f64>,
    /// `Some(true)` when the gateway derived a count itself; omitted for
    /// upstream-reported usage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated: Option<bool>,
}

/// Serialize the usage with OpenAI's `type` discriminator.
#[derive(Serialize)]
struct TaggedUsage<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    #[serde(flatten)]
    usage: &'a TranscriptionUsage,
}

// serde's `serialize_with` hands the field by reference.
#[allow(clippy::ref_option)]
fn serialize_usage<S: serde::Serializer>(
    usage: &Option<TranscriptionUsage>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match usage {
        Some(usage) => TaggedUsage {
            kind: "tokens",
            usage,
        }
        .serialize(serializer),
        None => serializer.serialize_none(),
    }
}

/// A speech-to-text response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TranscriptionResponse {
    /// The transcript.
    pub text: String,
    /// The detected (or given) language, `verbose_json` only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    /// The audio duration in seconds, `verbose_json` only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration: Option<f64>,
    /// Timed segments, as the upstream gave them, `verbose_json` only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub segments: Option<Value>,
    /// Timed words (`word`, `start`, `end`), `verbose_json` only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub words: Option<Value>,
    /// Usage. `None` from a provider whose upstream reported nothing; the
    /// gateway fills it before answering.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_usage"
    )]
    pub usage: Option<TranscriptionUsage>,
    /// The seconds of audio the upstream reported, when it did. Feeds the
    /// usage; never serialized (the usage carries it).
    #[serde(skip)]
    pub upstream_seconds: Option<f64>,
}

impl TranscriptionResponse {
    /// Keep only what `json` answers (`text` and `usage`) unless the client
    /// asked for `verbose_json`.
    pub fn shape_for(&mut self, verbose: bool) {
        if !verbose {
            self.language = None;
            self.duration = None;
            self.segments = None;
            self.words = None;
        }
    }
}

/// The media type of an audio file from its first bytes.
#[must_use]
pub fn sniff_audio_media_type(bytes: &[u8]) -> Option<&'static str> {
    const SIGNATURES: &[(&[u8], &str)] = &[
        (b"ID3", "audio/mpeg"),
        (b"\xff\xfb", "audio/mpeg"),
        (b"\xff\xf3", "audio/mpeg"),
        (b"\xff\xf2", "audio/mpeg"),
        (b"OggS", "audio/ogg"),
        (b"fLaC", "audio/flac"),
        (b"\x1a\x45\xdf\xa3", "audio/webm"),
    ];
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WAVE" {
        return Some("audio/wav");
    }
    if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" {
        return Some("audio/mp4");
    }
    SIGNATURES
        .iter()
        .find(|(sig, _)| bytes.starts_with(sig))
        .map(|(_, t)| *t)
}

/// The media type of an audio file from its extension.
fn media_type_of_extension(filename: &str) -> Option<&'static str> {
    let ext = filename.rsplit_once('.')?.1.to_ascii_lowercase();
    Some(match ext.as_str() {
        "mp3" | "mpga" | "mpeg" => "audio/mpeg",
        "wav" => "audio/wav",
        "m4a" | "mp4" => "audio/mp4",
        "ogg" | "oga" | "opus" => "audio/ogg",
        "flac" => "audio/flac",
        "webm" => "audio/webm",
        _ => return None,
    })
}

/// The bytes per second of the samples a WAV `fmt ` chunk (from its format
/// tag on) describes, or `None` for a compressed codec or values no recording
/// has: the file is then timed by its size. Computed from the sample rate,
/// channels and bits a decoder reads; the chunk's own `byte_rate` repeats them
/// and nothing checks it.
fn wav_sample_bytes_per_second(fmt: &[u8]) -> Option<u32> {
    /// Uncompressed: PCM, IEEE float, A-law, mu-law.
    const SAMPLES: [u16; 4] = [1, 3, 6, 7];
    /// `WAVE_FORMAT_EXTENSIBLE`: the real tag starts the sub-format GUID.
    const EXTENSIBLE: u16 = 0xFFFE;
    const MAX_SAMPLE_RATE: u32 = 768_000;
    const MAX_CHANNELS: u16 = 64;
    const MAX_BITS: u16 = 64;

    let u16_at = |at: usize| -> Option<u16> {
        let b = fmt.get(at..at + 2)?;
        Some(u16::from_le_bytes([b[0], b[1]]))
    };
    let tag = match u16_at(0)? {
        EXTENSIBLE => u16_at(24)?,
        tag => tag,
    };
    let channels = u16_at(2)?;
    let rate = fmt
        .get(4..8)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))?;
    let bits = u16_at(14)?;
    let readable = SAMPLES.contains(&tag)
        && (1..=MAX_CHANNELS).contains(&channels)
        && (1..=MAX_SAMPLE_RATE).contains(&rate)
        && (8..=MAX_BITS).contains(&bits);
    readable.then(|| rate * u32::from(channels) * u32::from(bits.div_ceil(8)))
}

/// The duration of an uncompressed WAV file from its `fmt ` and `data`
/// chunks, or `None` when the bytes are not one the gateway can time.
fn wav_duration(bytes: &[u8]) -> Option<f64> {
    if bytes.len() < 12 || &bytes[..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return None;
    }
    let u32_at = |at: usize| -> Option<u32> {
        let b = bytes.get(at..at + 4)?;
        Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    };
    let mut at = 12;
    let mut byte_rate = None;
    while at + 8 <= bytes.len() {
        let id = &bytes[at..at + 4];
        let size = usize::try_from(u32_at(at + 4)?).ok()?;
        if id == b"fmt " {
            byte_rate = bytes.get(at + 8..).and_then(wav_sample_bytes_per_second);
        } else if id == b"data" {
            // A streamed WAV may leave the data size at 0 or u32::MAX: count
            // what is actually there.
            let available = bytes.len().saturating_sub(at + 8);
            let data = if size == 0 || size > available {
                available
            } else {
                size
            };
            // Sizes far below 2^52 convert exactly.
            #[allow(clippy::cast_precision_loss)]
            return byte_rate.map(|rate| (data as f64 / f64::from(rate)).max(MIN_SECONDS));
        }
        at = at.checked_add(8)?.checked_add(size + (size & 1))?;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(bytes: &'static [u8], filename: &str) -> AudioFile {
        AudioFile {
            bytes: Bytes::from_static(bytes),
            filename: filename.to_owned(),
            media_type: None,
        }
    }

    fn request() -> TranscriptionRequest {
        TranscriptionRequest {
            model: "m".to_owned(),
            file: file(b"ID3audio", "a.mp3"),
            language: None,
            prompt: None,
            response_format: None,
            temperature: None,
            stream: false,
            extra: Map::new(),
        }
    }

    /// A 16 kHz mono 16-bit WAV of `samples` samples.
    pub(crate) fn wav(samples: u32) -> Vec<u8> {
        let data_len = samples * 2;
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36 + data_len).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes()); // PCM
        out.extend_from_slice(&1u16.to_le_bytes()); // mono
        out.extend_from_slice(&16_000u32.to_le_bytes());
        out.extend_from_slice(&32_000u32.to_le_bytes()); // byte rate
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_len.to_le_bytes());
        out.resize(out.len() + data_len as usize, 0);
        out
    }

    #[test]
    fn a_valid_request_passes() {
        let mut r = request();
        r.response_format = Some("verbose_json".to_owned());
        r.temperature = Some(0.2);
        assert!(r.validate().is_ok());
        assert!(r.verbose());
    }

    #[test]
    fn contract_violations_are_lm_1001_naming_the_field() {
        type Mutation = Box<dyn Fn(&mut TranscriptionRequest)>;
        let cases: Vec<(Mutation, &str)> = vec![
            (Box::new(|r| r.model = " ".to_owned()), "model"),
            (Box::new(|r| r.file.bytes = Bytes::new()), "file"),
            (
                Box::new(|r| r.response_format = Some("srt".to_owned())),
                "response_format",
            ),
            (Box::new(|r| r.temperature = Some(1.5)), "temperature"),
            (Box::new(|r| r.stream = true), "stream"),
        ];
        for (mutate, field) in cases {
            let mut r = request();
            mutate(&mut r);
            let err = r.validate().unwrap_err();
            assert_eq!(err.code(), "LM-1001", "{field}");
            assert!(err.to_string().contains(field), "{field}: {err}");
        }
    }

    #[test]
    fn debug_never_prints_the_audio() {
        let f = file(b"secret-audio-bytes", "a.mp3");
        let shown = format!("{f:?}");
        assert!(!shown.contains("secret"), "{shown}");
        assert!(shown.contains("18 bytes"), "{shown}");
    }

    #[test]
    fn a_wav_duration_is_read_from_its_header() {
        let bytes: &'static [u8] = Box::leak(wav(48_000).into_boxed_slice());
        let f = file(bytes, "x.bin");
        assert!((f.estimated_seconds() - 3.0).abs() < 1e-9);
        assert_eq!(f.media_type(), "audio/wav");
    }

    /// `wav(48_000)` (3 s) with one field of its header replaced.
    fn wav_with(at: usize, value: &[u8]) -> AudioFile {
        let mut bytes = wav(48_000);
        bytes[at..at + value.len()].copy_from_slice(value);
        file(Box::leak(bytes.into_boxed_slice()), "a.wav")
    }

    #[test]
    fn a_wav_duration_follows_its_samples_not_its_declared_byte_rate() {
        for rate in [0u32, 1, u32::MAX] {
            let f = wav_with(28, &rate.to_le_bytes());
            assert!((f.estimated_seconds() - 3.0).abs() < 1e-9, "{rate}");
        }
        // Mu-law (7), 8 bits a sample: 96 000 bytes at 16 kHz.
        let mut bytes = wav(48_000);
        bytes[20..22].copy_from_slice(&7u16.to_le_bytes());
        bytes[34..36].copy_from_slice(&8u16.to_le_bytes());
        let f = file(Box::leak(bytes.into_boxed_slice()), "a.wav");
        assert!((f.estimated_seconds() - 6.0).abs() < 1e-9);
    }

    #[test]
    fn a_wav_the_gateway_cannot_time_is_estimated_from_its_size() {
        let by_size = f64::from(44 + 96_000) / ESTIMATED_BYTES_PER_SECOND;
        for f in [
            wav_with(20, &0x55u16.to_le_bytes()),  // MP3 in a WAV
            wav_with(24, &u32::MAX.to_le_bytes()), // no such sample rate
            wav_with(24, &0u32.to_le_bytes()),
            wav_with(22, &u16::MAX.to_le_bytes()), // channels
            wav_with(34, &0u16.to_le_bytes()),     // bits per sample
        ] {
            assert!((f.estimated_seconds() - by_size).abs() < 1e-6);
        }
    }

    #[test]
    fn other_files_are_estimated_from_their_size_and_never_zero() {
        let bytes: &'static [u8] = Box::leak(vec![0u8; 32_000].into_boxed_slice());
        assert!((file(bytes, "a.mp3").estimated_seconds() - 2.0).abs() < 1e-9);
        assert!(file(b"x", "a.mp3").estimated_seconds() > 0.0);
    }

    #[test]
    fn media_type_prefers_the_part_then_signature_then_extension() {
        let mut f = file(b"OggS....", "a.mp3");
        assert_eq!(f.media_type(), "audio/ogg");
        f.media_type = Some("audio/x-custom".to_owned());
        assert_eq!(f.media_type(), "audio/x-custom");
        assert_eq!(file(b"????", "talk.M4A").media_type(), "audio/mp4");
        assert_eq!(
            file(b"????", "talk").media_type(),
            "application/octet-stream"
        );
    }

    #[test]
    fn usage_is_tagged_like_openai_and_json_drops_verbose_fields() {
        let mut resp = TranscriptionResponse {
            text: "hello".to_owned(),
            language: Some("en".to_owned()),
            duration: Some(1.5),
            segments: None,
            words: Some(serde_json::json!([])),
            usage: Some(TranscriptionUsage {
                input_tokens: 25,
                output_tokens: 2,
                total_tokens: 27,
                seconds: Some(1.5),
                estimated: Some(true),
            }),
            upstream_seconds: Some(1.5),
        };
        resp.shape_for(false);
        let v = serde_json::to_value(&resp).unwrap();
        assert_eq!(
            v,
            serde_json::json!({
                "text": "hello",
                "usage": {
                    "type": "tokens",
                    "input_tokens": 25,
                    "output_tokens": 2,
                    "total_tokens": 27,
                    "seconds": 1.5,
                    "estimated": true
                }
            })
        );
    }
}
