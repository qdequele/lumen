//! Wire conformance for the speech-to-text providers (ADR 026): the real
//! endpoint paths and auth headers, the multipart fields each upstream gets,
//! the translation of each response to the OpenAI shape, usage and duration
//! handling, error classification and cancellation.

use bytes::Bytes;
use lumen_core::{AudioFile, ProviderError, TranscriptionProvider, TranscriptionRequest};
use lumen_providers::{ElevenLabsProvider, OpenAiTranscriptionProvider, TranscriptionDialect};
use serde_json::{json, Value};
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

const KEY: &str = "sk-test-xxx";
const AUDIO: &[u8] = b"ID3\x04fake-mp3-audio-bytes";

fn request(extra: Value) -> TranscriptionRequest {
    let Value::Object(extra) = extra else {
        panic!("extra must be an object");
    };
    TranscriptionRequest {
        model: "upstream-model".to_owned(),
        file: AudioFile {
            bytes: Bytes::from_static(AUDIO),
            filename: "speech.mp3".to_owned(),
            media_type: None,
        },
        language: Some("en".to_owned()),
        prompt: Some("Lumen, Meilisearch".to_owned()),
        response_format: None,
        temperature: Some(0.0),
        stream: false,
        extra,
    }
}

fn openai(mock: &MockServer, dialect: TranscriptionDialect) -> OpenAiTranscriptionProvider {
    OpenAiTranscriptionProvider::new(
        reqwest::Client::new(),
        "openai",
        &format!("{}/v1", mock.uri()),
        Some(KEY.to_owned()),
        dialect,
    )
}

fn elevenlabs(mock: &MockServer) -> ElevenLabsProvider {
    ElevenLabsProvider::new(
        reqwest::Client::new(),
        "elevenlabs",
        Some(mock.uri()),
        Some(KEY.to_owned()),
    )
}

/// The multipart text parts of a recorded request, in order, and the file
/// part's raw bytes.
fn parts(req: &Request) -> (Vec<(String, String)>, Vec<u8>) {
    let content_type = req
        .headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let boundary = content_type
        .split("boundary=")
        .nth(1)
        .expect("multipart boundary")
        .trim_matches('"')
        .to_owned();
    let body = String::from_utf8_lossy(&req.body).into_owned();
    let mut fields = Vec::new();
    let mut file = Vec::new();
    for chunk in body.split(&format!("--{boundary}")) {
        let Some((head, value)) = chunk.split_once("\r\n\r\n") else {
            continue;
        };
        let Some(name) = head
            .split("name=\"")
            .nth(1)
            .and_then(|r| r.split('"').next())
        else {
            continue;
        };
        let value = value.strip_suffix("\r\n").unwrap_or(value);
        if head.contains("filename=") {
            file = value.as_bytes().to_vec();
        } else {
            fields.push((name.to_owned(), value.to_owned()));
        }
    }
    (fields, file)
}

fn field<'a>(fields: &'a [(String, String)], name: &str) -> Vec<&'a str> {
    fields
        .iter()
        .filter(|(n, _)| n == name)
        .map(|(_, v)| v.as_str())
        .collect()
}

async fn mock_at(route: &str, status: u16, body: Value) -> MockServer {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(route))
        .respond_with(ResponseTemplate::new(status).set_body_json(body))
        .mount(&mock)
        .await;
    mock
}

#[tokio::test]
async fn openai_format_posts_the_upload_and_forwards_every_field() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/audio/transcriptions"))
        .and(header("authorization", format!("Bearer {KEY}").as_str()))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "text": "Hello from Lumen.",
            "usage": {
                "type": "tokens",
                "input_tokens": 42,
                "input_token_details": { "audio_tokens": 40, "text_tokens": 2 },
                "output_tokens": 5,
                "total_tokens": 47
            }
        })))
        .mount(&mock)
        .await;

    let mut req = request(json!({ "timestamp_granularities": ["word", "segment"] }));
    req.response_format = Some("verbose_json".to_owned());
    let resp = openai(&mock, TranscriptionDialect::OpenAi)
        .transcribe(req, CancellationToken::new())
        .await
        .expect("transcribed");
    assert_eq!(resp.text, "Hello from Lumen.");
    let usage = resp.usage.expect("upstream usage");
    assert_eq!((usage.input_tokens, usage.output_tokens), (42, 5));
    assert_eq!(resp.upstream_seconds, None);

    let received = mock.received_requests().await.unwrap();
    let (fields, file) = parts(&received[0]);
    assert_eq!(file, AUDIO, "the audio is sent byte for byte");
    assert_eq!(field(&fields, "model"), ["upstream-model"]);
    assert_eq!(field(&fields, "language"), ["en"]);
    assert_eq!(field(&fields, "prompt"), ["Lumen, Meilisearch"]);
    assert_eq!(field(&fields, "response_format"), ["verbose_json"]);
    assert_eq!(field(&fields, "temperature"), ["0"]);
    assert_eq!(
        field(&fields, "timestamp_granularities[]"),
        ["word", "segment"]
    );
    let head = String::from_utf8_lossy(&received[0].body);
    assert!(head.contains("filename=\"speech.mp3\""), "{head}");
    assert!(head.contains("Content-Type: audio/mpeg"), "{head}");
}

#[tokio::test]
async fn whisper_seconds_and_verbose_fields_are_read() {
    let mock = mock_at(
        "/v1/audio/transcriptions",
        200,
        json!({
            "task": "transcribe",
            "language": "english",
            "duration": 8.47,
            "text": "The beach was a popular spot.",
            "segments": [{ "id": 0, "start": 0.0, "end": 3.2, "text": "The beach" }],
            "usage": { "type": "duration", "seconds": 9 }
        }),
    )
    .await;
    let resp = openai(&mock, TranscriptionDialect::OpenAi)
        .transcribe(request(json!({})), CancellationToken::new())
        .await
        .unwrap();
    // No token counts: left to the gateway's estimate.
    assert!(resp.usage.is_none());
    // The billed seconds win over the duration.
    assert_eq!(resp.upstream_seconds, Some(9.0));
    assert_eq!(resp.duration, Some(8.47));
    assert_eq!(resp.language.as_deref(), Some("english"));
    assert!(resp.segments.is_some());
}

#[tokio::test]
async fn mistral_gets_no_prompt_nor_format_and_asks_for_segments_in_verbose() {
    let mock = mock_at(
        "/v1/audio/transcriptions",
        200,
        json!({
            "model": "voxtral-mini-2507",
            "text": "Bonjour.",
            "language": "fr",
            "segments": [{ "text": "Bonjour.", "start": 0.1, "end": 0.9 }],
            "usage": {
                "prompt_audio_seconds": 2,
                "prompt_tokens": 12,
                "completion_tokens": 3,
                "total_tokens": 15
            }
        }),
    )
    .await;
    let mut req = request(json!({ "context_bias": "Meilisearch" }));
    req.language = None;
    req.response_format = Some("verbose_json".to_owned());
    let resp = openai(&mock, TranscriptionDialect::Mistral)
        .transcribe(req, CancellationToken::new())
        .await
        .unwrap();
    let usage = resp.usage.expect("mistral reports tokens");
    assert_eq!((usage.input_tokens, usage.output_tokens), (12, 3));
    assert_eq!(resp.upstream_seconds, Some(2.0));

    let received = mock.received_requests().await.unwrap();
    let (fields, _) = parts(&received[0]);
    assert_eq!(field(&fields, "prompt"), Vec::<&str>::new(), "{fields:?}");
    assert_eq!(
        field(&fields, "response_format"),
        Vec::<&str>::new(),
        "{fields:?}"
    );
    assert_eq!(field(&fields, "timestamp_granularities"), ["segment"]);
    assert_eq!(field(&fields, "context_bias"), ["Meilisearch"]);
}

#[tokio::test]
async fn mistral_with_a_language_gets_no_timestamps_added() {
    let mock = mock_at(
        "/v1/audio/transcriptions",
        200,
        json!({ "text": "Bonjour.", "language": "fr" }),
    )
    .await;
    let mut req = request(json!({}));
    req.response_format = Some("verbose_json".to_owned());
    openai(&mock, TranscriptionDialect::Mistral)
        .transcribe(req, CancellationToken::new())
        .await
        .unwrap();
    let received = mock.received_requests().await.unwrap();
    let (fields, _) = parts(&received[0]);
    assert_eq!(field(&fields, "language"), ["en"]);
    assert_eq!(
        field(&fields, "timestamp_granularities"),
        Vec::<&str>::new()
    );
}

#[tokio::test]
async fn a_whisper_host_is_always_asked_for_verbose_json() {
    let mock = mock_at(
        "/v1/audio/transcriptions",
        200,
        json!({ "text": "hi", "duration": 4.0 }),
    )
    .await;
    let resp = openai(&mock, TranscriptionDialect::Whisper)
        .transcribe(request(json!({})), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(resp.upstream_seconds, Some(4.0));
    let received = mock.received_requests().await.unwrap();
    let (fields, _) = parts(&received[0]);
    assert_eq!(field(&fields, "response_format"), ["verbose_json"]);
    assert_eq!(field(&fields, "prompt"), ["Lumen, Meilisearch"]);
}

/// The length ElevenLabs reports wins over the last word (silence is billed
/// too) and is there without word timings.
#[tokio::test]
async fn elevenlabs_duration_is_the_reported_audio_length() {
    for words in [
        json!([{ "text": "Hello", "start": 0.0, "end": 5.0, "type": "word" }]),
        json!([{ "text": "Hello", "type": "word" }]),
        json!([]),
    ] {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/speech-to-text"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "text": "Hello",
                "words": words,
                "audio_duration_secs": 60.0
            })))
            .mount(&mock)
            .await;
        let resp = elevenlabs(&mock)
            .transcribe(request(json!({})), CancellationToken::new())
            .await
            .expect("transcribed");
        assert_eq!(resp.upstream_seconds, Some(60.0));
        assert_eq!(resp.duration, Some(60.0));
    }
}

#[tokio::test]
async fn elevenlabs_maps_fields_words_and_duration() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/speech-to-text"))
        .and(header("xi-api-key", KEY))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "language_code": "eng",
            "language_probability": 0.98,
            "text": "Hello world",
            "words": [
                { "text": "Hello", "start": 0.0, "end": 0.4, "type": "word", "speaker_id": "speaker_0" },
                { "text": " ", "start": 0.4, "end": 0.5, "type": "spacing", "speaker_id": "speaker_0" },
                { "text": "world", "start": 0.5, "end": 1.25, "type": "word", "speaker_id": "speaker_0" },
                { "text": "(laughs)", "start": 1.3, "end": 2.5, "type": "audio_event" }
            ]
        })))
        .mount(&mock)
        .await;

    let req = request(json!({ "diarize": "true", "num_speakers": "2", "unknown_option": "x" }));
    let resp = elevenlabs(&mock)
        .transcribe(req, CancellationToken::new())
        .await
        .expect("transcribed");
    assert_eq!(resp.text, "Hello world");
    assert_eq!(resp.language.as_deref(), Some("eng"));
    // The end of the last timed item, events included.
    assert_eq!(resp.upstream_seconds, Some(2.5));
    assert!(resp.usage.is_none(), "ElevenLabs reports no tokens");
    assert_eq!(
        resp.words,
        Some(json!([
            { "word": "Hello", "start": 0.0, "end": 0.4, "speaker_id": "speaker_0" },
            { "word": "world", "start": 0.5, "end": 1.25, "speaker_id": "speaker_0" }
        ]))
    );

    let received = mock.received_requests().await.unwrap();
    let (fields, file) = parts(&received[0]);
    assert_eq!(file, AUDIO);
    assert_eq!(field(&fields, "model_id"), ["upstream-model"]);
    assert_eq!(field(&fields, "language_code"), ["en"]);
    assert_eq!(field(&fields, "diarize"), ["true"]);
    assert_eq!(field(&fields, "num_speakers"), ["2"]);
    assert_eq!(field(&fields, "model"), Vec::<&str>::new());
    assert_eq!(
        field(&fields, "prompt"),
        Vec::<&str>::new(),
        "no prompt upstream"
    );
    assert_eq!(field(&fields, "unknown_option"), Vec::<&str>::new());
}

#[tokio::test]
async fn upstream_errors_are_classified_and_never_echo_the_key() {
    for (status, retryable) in [(500, true), (429, true), (401, false), (400, false)] {
        let mock = mock_at(
            "/v1/speech-to-text",
            status,
            json!({ "detail": { "status": "error", "message": "nope" } }),
        )
        .await;
        let err = elevenlabs(&mock)
            .transcribe(request(json!({})), CancellationToken::new())
            .await
            .unwrap_err();
        assert_eq!(err.is_retryable(), retryable, "{status}: {err:?}");
        assert!(!format!("{err:?}{err}").contains(KEY), "{status}");
    }
}

#[tokio::test]
async fn a_malformed_body_is_a_translation_error() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/audio/transcriptions"))
        .respond_with(ResponseTemplate::new(200).set_body_string("not json"))
        .mount(&mock)
        .await;
    let err = openai(&mock, TranscriptionDialect::OpenAi)
        .transcribe(request(json!({})), CancellationToken::new())
        .await
        .unwrap_err();
    assert!(matches!(err, ProviderError::Translation(_)), "{err:?}");
}

#[tokio::test]
async fn cancellation_aborts_the_upstream_call() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/audio/transcriptions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({ "text": "late" }))
                .set_delay(Duration::from_secs(30)),
        )
        .mount(&mock)
        .await;
    let cancel = CancellationToken::new();
    let trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        trigger.cancel();
    });
    let started = std::time::Instant::now();
    let err = openai(&mock, TranscriptionDialect::OpenAi)
        .transcribe(request(json!({})), cancel)
        .await
        .unwrap_err();
    assert!(matches!(err, ProviderError::Cancelled), "{err:?}");
    assert!(started.elapsed() < Duration::from_secs(5));
}
