//! Gateway added-latency micro-benchmarks (M7 §7.1).
//!
//! These measure the CPU work the gateway adds *per request, off the network*:
//! the M6 resilience executor wrapping a provider call (circuit-breaker admit,
//! retry loop, per-attempt timeout) and the JSON (de)serialization the OpenAI
//! surface performs. No sockets are involved - the "provider" resolves
//! instantly - so the numbers isolate gateway overhead from upstream/network
//! latency, matching the "< 1 ms added p99 off-network" target.
//!
//! Run with `cargo bench -p server`. The full head-to-head vs LiteLLM under
//! load lives in `bench/` (docker-compose + k6) and is documented in
//! `docs/perf-baseline.md`.

use std::hint::black_box;
use std::time::Duration;

use async_trait::async_trait;
use criterion::{criterion_group, criterion_main, Criterion};
use futures::stream::BoxStream;
use lumen_core::{
    ChatChoice, ChatMessage, ChatProvider, ChatRequest, ChatResponse, MessageContent,
    ProviderError, Usage,
};
use lumen_router::circuit::{BreakerConfig, CircuitBreakers};
use lumen_router::executor::{execute, ExecConfig, Link};
use lumen_router::retry::RetryPolicy;
use tokio_util::sync::CancellationToken;

/// A provider that returns a canned response with zero I/O - the constant part
/// of the gateway pipeline under test.
struct InstantProvider {
    response: ChatResponse,
}

#[async_trait]
impl ChatProvider for InstantProvider {
    async fn chat(
        &self,
        _req: ChatRequest,
        _cancel: CancellationToken,
    ) -> Result<ChatResponse, ProviderError> {
        Ok(self.response.clone())
    }

    async fn chat_stream(
        &self,
        _req: ChatRequest,
        _cancel: CancellationToken,
    ) -> Result<BoxStream<'static, Result<lumen_core::ChatChunk, ProviderError>>, ProviderError>
    {
        Ok(Box::pin(futures::stream::empty()))
    }
}

fn sample_request() -> ChatRequest {
    serde_json::from_str(
        r#"{"model":"gpt-4o","messages":[
            {"role":"system","content":"You are a helpful assistant."},
            {"role":"user","content":"Explain the CAP theorem in two sentences."}
        ],"temperature":0.7}"#,
    )
    .expect("valid request fixture")
}

fn sample_response() -> ChatResponse {
    ChatResponse {
        id: "chatcmpl-1".to_owned(),
        object: "chat.completion".to_owned(),
        created: 1,
        model: "gpt-4o".to_owned(),
        choices: vec![ChatChoice {
            index: 0,
            message: ChatMessage {
                role: "assistant".to_owned(),
                content: Some(MessageContent::Text(
                    "Consistency, availability and partition tolerance cannot all be \
                     guaranteed at once. Under a partition you must trade one for another."
                        .to_owned(),
                )),
                name: None,
                extra: serde_json::Map::new(),
            },
            finish_reason: Some("stop".to_owned()),
        }],
        usage: Some(Usage {
            prompt_tokens: 20,
            completion_tokens: 30,
            total_tokens: 50,
            estimated: None,
            prompt_tokens_details: None,
            completion_tokens_details: None,
        }),
        extra: serde_json::Map::new(),
    }
}

/// The resilience executor overhead around a zero-cost provider call.
fn bench_executor(c: &mut Criterion) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let provider = InstantProvider {
        response: sample_response(),
    };
    let links = vec![Link {
        provider_name: "openai".to_owned(),
        model_id: "gpt-4o".to_owned(),
        escapes: Vec::new(),
        breaker_scope: None,
        retry: None,
        first_token: None,
    }];
    let breakers = CircuitBreakers::new(BreakerConfig::default(), None);
    let config = ExecConfig {
        retry: RetryPolicy::default(),
        retry_timeouts: false,
        first_token: Duration::from_secs(30),
        total: Duration::from_secs(600),
    };
    let cancel = CancellationToken::new();
    let req = sample_request();

    let provider = &provider;
    c.bench_function("executor_overhead_chat", |b| {
        b.to_async(&rt).iter(|| async {
            // The closure returns the provider's (borrowed) future directly, so
            // nothing is moved out of the FnMut across retries.
            let out = execute(&links, &breakers, &config, &cancel, |_i| {
                provider.chat(req.clone(), cancel.clone())
            })
            .await
            .expect("executed");
            black_box(out.model_used);
        });
    });
}

/// The JSON round-trip the OpenAI surface performs per request.
fn bench_json_roundtrip(c: &mut Criterion) {
    let raw = br#"{"model":"gpt-4o","messages":[
        {"role":"system","content":"You are a helpful assistant."},
        {"role":"user","content":"Explain the CAP theorem in two sentences."}
    ],"temperature":0.7}"#;
    let response = sample_response();

    c.bench_function("json_request_deserialize", |b| {
        b.iter(|| {
            let req: ChatRequest = serde_json::from_slice(black_box(raw)).expect("parse");
            black_box(req.model);
        });
    });
    c.bench_function("json_response_serialize", |b| {
        b.iter(|| {
            let bytes = serde_json::to_vec(black_box(&response)).expect("serialize");
            black_box(bytes.len());
        });
    });
}

fn typesafe_body(questions: usize, state_bytes: usize) -> Vec<u8> {
    let state = "x".repeat(state_bytes);
    let qs: Vec<String> = (0..questions)
        .map(|i| format!(r#""q{i}":{{"type":"noul","instructions":"Is item {i} relevant?","criteria":{{"true":"yes","false":"no"}}}}"#))
        .collect();
    format!(
        r#"{{"model":"jev","state":"{state}","questions":{{{}}}}}"#,
        qs.join(",")
    )
    .into_bytes()
}

fn openai_body(questions: usize, input_bytes: usize) -> Vec<u8> {
    let input = "x".repeat(input_bytes);
    let qs: Vec<String> = (0..questions)
        .map(|i| {
            format!(
                r#"{{"type":"predicate","name":"q{i}","instructions":"Is item {i} relevant?"}}"#
            )
        })
        .collect();
    format!(
        r#"{{"model":"luna","input":"{input}","questions":[{}]}}"#,
        qs.join(",")
    )
    .into_bytes()
}

/// `/v1/decisions` pipeline: parse + estimate + one attempt's encode
/// (passthrough), and parse + cross-vendor encode (translation). ADR 017.
fn bench_decisions(c: &mut Criterion) {
    use lumen_core::decisions::format::parse;
    use lumen_providers::decisions::{family, openai};
    let ts = family::FamilyProfile::typesafe(true);
    for (name, body) in [
        ("typesafe_small", typesafe_body(3, 1024)),
        ("typesafe_large", typesafe_body(300, 128 * 1024)),
        ("openai_small", openai_body(3, 1024)),
        ("openai_large", openai_body(128, 128 * 1024)),
    ] {
        c.bench_function(&format!("decisions_passthrough_{name}"), |b| {
            b.iter(|| {
                let (_, req) = parse(black_box(&body)).expect("parse");
                black_box(lumen_core::tokens::estimate_decisions(&req));
                let mut attempt = req.clone();
                "upstream".clone_into(&mut attempt.model);
                let bytes = if name.starts_with("typesafe") {
                    let ids = family::wire_ids(attempt.questions());
                    family::encode(&attempt, "upstream", &ts, &ids).expect("encode")
                } else {
                    openai::encode(&attempt, "upstream").expect("encode")
                };
                black_box(bytes.len());
            });
        });
        c.bench_function(&format!("decisions_cross_vendor_{name}"), |b| {
            b.iter(|| {
                let (_, req) = parse(black_box(&body)).expect("parse");
                let bytes = if name.starts_with("typesafe") {
                    openai::encode(&req, "gpt-6-luna").expect("encode")
                } else {
                    let ids = family::wire_ids(req.questions());
                    family::encode(&req, "jev-latest", &ts, &ids).expect("encode")
                };
                black_box(bytes.len());
            });
        });
    }
}

/// The cost of one deep copy of a chat request. The handlers make one per
/// upstream call (the copy the provider consumes); they used to make two.
fn bench_request_clone(c: &mut Criterion) {
    let small = sample_request();
    let mut large = sample_request();
    // A 12-turn conversation of ~8 KB with a tool definition.
    let turn = large.messages[1].clone();
    for i in 0..12 {
        let mut message = turn.clone();
        message.content = Some(MessageContent::Text(format!(
            "turn {i}: {}",
            "x".repeat(660)
        )));
        large.messages.push(message);
    }
    large.extra.insert(
        "tools".to_owned(),
        serde_json::json!([{ "type": "function", "function": {
            "name": "search", "description": "Search the index.",
            "parameters": { "type": "object", "properties": {
                "q": { "type": "string" }, "limit": { "type": "integer" } } } } }]),
    );
    for (name, req) in [("small", small), ("8k", large)] {
        c.bench_function(&format!("chat_request_clone_{name}"), |b| {
            b.iter(|| black_box(black_box(&req).clone()));
        });
    }
}

/// An OpenAI-format completion body whose answer is `content_bytes` long.
fn completion_body(content_bytes: usize) -> bytes::Bytes {
    let content = "The quick brown fox. ".repeat(content_bytes / 21 + 1);
    bytes::Bytes::from(format!(
        r#"{{"id":"chatcmpl-1","object":"chat.completion","created":1,"model":"gpt-4o","choices":[{{"index":0,"message":{{"role":"assistant","content":"{content}","refusal":null}},"logprobs":null,"finish_reason":"stop"}}],"usage":{{"prompt_tokens":20,"completion_tokens":30,"total_tokens":50,"prompt_tokens_details":{{"cached_tokens":0}}}},"system_fingerprint":"fp_1"}}"#
    ))
}

/// What the gateway does with a non-streaming upstream body (ADR 004,
/// 2026-11-12): `typed` parses it into a `ChatResponse` and serializes it
/// again (the path a body without usage still takes), `passthrough` probes
/// `usage` and keeps the bytes.
fn bench_response_passthrough(c: &mut Criterion) {
    use lumen_core::ChatCompletion;
    for (name, body) in [
        ("small", completion_body(128)),
        ("4k", completion_body(4 * 1024)),
    ] {
        c.bench_function(&format!("chat_response_typed_{name}"), |b| {
            b.iter(|| {
                let response: ChatResponse =
                    serde_json::from_slice(black_box(&body)).expect("parse");
                let out = serde_json::to_vec(&response).expect("serialize");
                black_box(out.len());
            });
        });
        c.bench_function(&format!("chat_response_passthrough_{name}"), |b| {
            b.iter(|| {
                let completion =
                    ChatCompletion::from_openai_body(black_box(&body).clone()).expect("probe");
                assert!(matches!(completion, ChatCompletion::Passthrough(_)));
                black_box(completion);
            });
        });
    }
}

/// An OpenAI-format embeddings body: `vectors` vectors of 1536 dimensions,
/// as float arrays or base64 strings.
fn embeddings_body(vectors: usize, base64: bool) -> bytes::Bytes {
    let items: Vec<String> = (0..vectors)
        .map(|index| {
            // Values spread over [-1, 1) with full f32 digits, like a real
            // normalized embedding.
            #[allow(clippy::cast_precision_loss)]
            let vector: Vec<f32> = (0..1536)
                .map(|d| ((index * 1536 + d) as f32 * 0.618_034).sin() * 0.05)
                .collect();
            let embedding = if base64 {
                format!("\"{}\"", lumen_core::encode_embedding_base64(&vector))
            } else {
                serde_json::to_string(&vector).expect("floats")
            };
            format!(r#"{{"object":"embedding","index":{index},"embedding":{embedding}}}"#)
        })
        .collect();
    bytes::Bytes::from(format!(
        r#"{{"object":"list","data":[{}],"model":"text-embedding-3-small","usage":{{"prompt_tokens":64,"total_tokens":64}}}}"#,
        items.join(",")
    ))
}

/// What the gateway does with an embeddings body (ADR 004, 2026-11-12):
/// `typed` decodes every vector to `Vec<f32>` and encodes it again,
/// `passthrough` probes the usage and the vector count and keeps the bytes.
fn bench_embeddings_passthrough(c: &mut Criterion) {
    use lumen_core::{EmbedCompletion, EmbedResponse, EmbeddingEncoding};
    for (name, base64, encoding) in [
        ("float", false, EmbeddingEncoding::Float),
        ("base64", true, EmbeddingEncoding::Base64),
    ] {
        for vectors in [1, 32] {
            let body = embeddings_body(vectors, base64);
            c.bench_function(&format!("embed_response_typed_{name}_{vectors}"), |b| {
                b.iter(|| {
                    let mut response: EmbedResponse =
                        serde_json::from_slice(black_box(&body)).expect("parse");
                    for item in &mut response.data {
                        item.encoding = encoding;
                    }
                    let out = serde_json::to_vec(&response).expect("serialize");
                    black_box(out.len());
                });
            });
            c.bench_function(
                &format!("embed_response_passthrough_{name}_{vectors}"),
                |b| {
                    b.iter(|| {
                        let completion =
                            EmbedCompletion::from_openai_body(black_box(&body).clone(), encoding)
                                .expect("probe");
                        assert!(matches!(completion, EmbedCompletion::Passthrough(_)));
                        black_box(completion);
                    });
                },
            );
        }
    }
}

criterion_group!(
    benches,
    bench_executor,
    bench_json_roundtrip,
    bench_decisions,
    bench_request_clone,
    bench_response_passthrough,
    bench_embeddings_passthrough
);
criterion_main!(benches);
