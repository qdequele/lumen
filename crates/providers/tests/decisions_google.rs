//! Wiremock tests of the Google Gemini decision provider (ADR 028): URL,
//! `x-goog-api-key` auth, body translation from both edge formats, images,
//! usage, safety blocks, status mapping, cancellation, Debug redaction.

use std::time::{Duration, Instant};

use lumen_core::decisions::format::parse;
use lumen_core::decisions::{Answer, ChoiceValue};
use lumen_core::{DecisionProvider, DecisionRequest, ProviderError};
use lumen_providers::decisions::google::GoogleDecisionProvider;
use lumen_providers::http::build_client;
use serde_json::json;
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{body_json, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const KEY: &str = "google-decisions-key-do-not-leak";

fn req(body: &str) -> DecisionRequest {
    let mut req = parse(body.as_bytes()).unwrap().1;
    "gemini-decision-2".clone_into(&mut req.model);
    req
}

fn provider(mock: &MockServer) -> GoogleDecisionProvider {
    GoogleDecisionProvider::new(build_client(), "google", Some(mock.uri()), Some(KEY.into()))
}

fn ok(body: serde_json::Value) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(body)
}

#[tokio::test]
async fn typesafe_request_translates_to_google_wire_with_goog_key() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1beta/decisions"))
        .and(header("x-goog-api-key", KEY))
        .and(body_json(json!({
            "model": "gemini-decision-2",
            "input": "Help! My payouts have been failing for 3 days.",
            "questions": {
                "q0": {"type": "noul", "instructions": "Urgent?",
                       "criteria": {"true_description": "needs action today", "false_description": "can wait"}},
                "q1": {"type": "choice", "instructions": "Which team?",
                       "criteria": {"technical": "Bugs", "billing": ""}},
                "q2": {"type": "score", "instructions": "Mood?", "criteria": ["calm", "angry"]}
            }
        })))
        .respond_with(ok(json!({
            "answers": {
                "q0": {"type": "noul", "noul": 0.97, "confidence": 0.97},
                "q1": {"type": "choice", "choice": "billing",
                       "probabilities": {"technical": 0.1, "billing": 0.9}, "confidence": 0.9},
                "q2": {"type": "score", "score": 0.8, "legend": {"0": "calm", "1": "angry"},
                       "probabilities": {"0": 0.2, "1": 0.8}, "confidence": 0.8}
            },
            "usage": {"total_input_tokens": 120,
                      "input_tokens_by_modality": [{"modality": "text", "tokens": 120}],
                      "total_output_tokens": 0, "total_tokens": 120}
        })))
        .expect(1)
        .mount(&mock)
        .await;
    let r = req(
        r#"{"model":"client","state":"Help! My payouts have been failing for 3 days.","questions":{
        "urgent":{"type":"noul","instructions":"Urgent?","criteria":{"true":"needs action today","false":"can wait"}},
        "team":{"type":"choice","instructions":"Which team?","criteria":{"technical":"Bugs","billing":null}},
        "mood":{"type":"score","instructions":"Mood?","criteria":["calm","angry"]}}}"#,
    );
    let resp = provider(&mock)
        .decide(r, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(resp.model, "gemini-decision-2");
    assert!(
        matches!(resp.answers[0], Answer::Predicate { probability } if (probability - 0.97).abs() < 1e-9)
    );
    match &resp.answers[1] {
        Answer::Choice { choice, .. } => assert!(*choice == ChoiceValue::Str("billing".into())),
        other => panic!("{other:?}"),
    }
    assert!(matches!(resp.answers[2], Answer::Score { .. }));
    let usage = resp.usage.unwrap();
    assert_eq!((usage.input_tokens, usage.output_tokens), (120, 0));
    assert_eq!(usage.estimated, None);
    // Google's bytes are never re-emitted verbatim: the TypeSafe client gets
    // a synthesized response.
    assert!(resp.upstream.is_none());
}

#[tokio::test]
async fn openai_request_with_images_sends_content_blocks() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1beta/decisions"))
        .and(body_json(json!({
            "model": "gemini-decision-2",
            "input": [
                {"type": "text", "text": "one\n\ntwo"},
                {"type": "image", "data": "QUJD", "mime_type": "image/png", "resolution": "low"},
                {"type": "text", "text": "three"}
            ],
            "questions": {"q0": {"type": "noul", "instructions": "cat?"}}
        })))
        .respond_with(ok(json!({
            "answers": {"q0": {"type": "noul", "noul": 0.4, "confidence": 0.6}},
            "usage": {"total_input_tokens": 300, "total_output_tokens": 0, "total_tokens": 300}
        })))
        .expect(1)
        .mount(&mock)
        .await;
    let r = req(r#"{"model":"m","input":[{"role":"user","content":[
        {"type":"input_text","text":"one"},
        {"type":"input_text","text":"two"},
        {"type":"input_image","image_url":"data:image/png;base64,QUJD","detail":"low"},
        {"type":"input_text","text":"three"}]}],
        "questions":[{"type":"predicate","name":"is a cat?","instructions":"cat?"}]}"#);
    let resp = provider(&mock)
        .decide(r, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(resp.usage.unwrap().input_tokens, 300);
}

#[tokio::test]
async fn base_url_with_v1beta_is_tolerated() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1beta/decisions"))
        .respond_with(ok(json!({
            "answers": {"q0": {"type": "noul", "noul": 0.5, "confidence": 0.5}}
        })))
        .expect(1)
        .mount(&mock)
        .await;
    let p = GoogleDecisionProvider::new(
        build_client(),
        "google",
        Some(format!("{}/v1beta/", mock.uri())),
        Some(KEY.into()),
    );
    let resp = p
        .decide(
            req(r#"{"model":"m","input":"x","questions":[{"type":"predicate","instructions":"i"}]}"#),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    // No usage upstream: left for the gateway to estimate.
    assert!(resp.usage.is_none());
}

#[tokio::test]
async fn safety_block_is_a_content_filter_refusal() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "error": {"code": "safety", "message": "Request blocked due to safety violations (harmful content). Please modify your input and retry."}
        })))
        .mount(&mock)
        .await;
    let err = provider(&mock)
        .decide(
            req(r#"{"model":"m","input":"x","questions":[{"type":"predicate","instructions":"i"}]}"#),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    match err {
        ProviderError::ContentFiltered { provider, status } => {
            assert_eq!((provider.as_str(), status), ("google", 400));
        }
        other => panic!("expected ContentFiltered, got {other:?}"),
    }
}

#[tokio::test]
async fn status_mapping_never_leaks_the_key() {
    for (status, retryable) in [(401, false), (429, true), (500, true), (503, true)] {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(status).set_body_string("upstream says no"))
            .mount(&mock)
            .await;
        let err = provider(&mock)
            .decide(
                req(r#"{"model":"m","input":"x","questions":[{"type":"predicate","instructions":"i"}]}"#),
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        match &err {
            ProviderError::Upstream {
                status: s,
                retryable: r,
                ..
            } => assert_eq!((*s, *r), (status, retryable)),
            ProviderError::RateLimited { .. } => assert_eq!(status, 429),
            other => panic!("{status}: {other:?}"),
        }
        assert!(!format!("{err:?} {err}").contains(KEY));
    }
}

#[tokio::test]
async fn malformed_answers_are_translation_errors() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ok(
            json!({"answers": {"q9": {"type": "noul", "noul": 0.1}}}),
        ))
        .mount(&mock)
        .await;
    let err = provider(&mock)
        .decide(
            req(r#"{"model":"m","input":"x","questions":[{"type":"predicate","instructions":"i"}]}"#),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, ProviderError::Translation(_)), "{err:?}");
}

#[tokio::test]
async fn cancellation_aborts_the_upstream_call() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ok(json!({"answers": {"q0": {"type": "noul", "noul": 0.5}}}))
                .set_delay(Duration::from_secs(30)),
        )
        .mount(&mock)
        .await;
    let cancel = CancellationToken::new();
    let trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        trigger.cancel();
    });
    let started = Instant::now();
    let err = provider(&mock)
        .decide(
            req(r#"{"model":"m","input":"x","questions":[{"type":"predicate","instructions":"i"}]}"#),
            cancel,
        )
        .await
        .unwrap_err();
    assert!(matches!(err, ProviderError::Cancelled));
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[test]
fn debug_never_leaks_the_key() {
    let p = GoogleDecisionProvider::new(build_client(), "google", None, Some(KEY.into()));
    let printed = format!("{p:?}");
    assert!(!printed.contains(KEY), "{printed}");
    assert!(printed.contains("redacted"), "{printed}");
}

#[tokio::test]
async fn a_non_base64_image_is_a_client_error_before_any_call() {
    let mock = MockServer::start().await;
    for url in [
        "data:image/png,abc",
        "data:image/jpeg;name=a.jpg;base64,QUJD",
    ] {
        let body = format!(
            r#"{{"model":"m","input":[{{"role":"user","content":[{{"type":"input_image","image_url":"{url}"}}]}}],"questions":[{{"type":"predicate","instructions":"i"}}]}}"#
        );
        let err = provider(&mock)
            .decide(req(&body), CancellationToken::new())
            .await
            .unwrap_err();
        assert!(
            matches!(err, ProviderError::UnsupportedInput { .. }),
            "{url}: {err:?}"
        );
    }
    assert!(mock.received_requests().await.unwrap().is_empty());
}
