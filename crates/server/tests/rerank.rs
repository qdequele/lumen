//! End-to-end HTTP tests for `POST /v1/rerank`: Cohere-format routing, alias
//! resolution, gateway-side ordering / `top_n` clamp / document echo, upstream
//! error propagation, and the LM-2010 empty-documents rejection. The upstream
//! is a wiremock server speaking Cohere's v2 rerank schema.

mod common;

use std::sync::Arc;

use lumen_core::Capability;
use lumen_providers::{http, ModelSpec, ProviderKind, ProviderSpec, Registry};
use serde_json::{json, Value};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// Registry with one Cohere-kind provider pointed at `upstream`, exposing a
/// rerank model (aliased) and an embed-only model.
fn registry_for(upstream: &str) -> Arc<Registry> {
    let specs = vec![ProviderSpec {
        name: "cohere".to_owned(),
        kind: ProviderKind::Cohere,
        api_key: Some("sk-test-xxx".to_owned()),
        base_url: Some(upstream.to_owned()),
        api_version: None,
        strict: false,
        connect_timeout_ms: None,
        models: vec![
            ModelSpec {
                id: "rerank-fast".to_owned(),
                upstream_id: "rerank-v3.5".to_owned(),
                capabilities: vec![Capability::Rerank],
                modalities: vec!["text".to_owned()],
                release_date: None,
                ocr_chat: None,
            },
            ModelSpec {
                id: "embed-only".to_owned(),
                upstream_id: "embed-v4.0".to_owned(),
                capabilities: vec![Capability::Embed],
                modalities: vec!["text".to_owned()],
                release_date: None,
                ocr_chat: None,
            },
        ],
        decisions_path: None,
        forward_unknown_fields: None,
    }];
    Arc::new(
        Registry::build(
            specs,
            http::build_client(),
            std::time::Duration::from_secs(300),
        )
        .expect("registry builds"),
    )
}

const LIMIT: usize = 10 * 1024 * 1024;

/// Mount a Cohere v2 rerank responder returning scores deliberately OUT of
/// order, so the gateway's descending sort is what produces the final order.
async fn mount_cohere_rerank(upstream: &MockServer) {
    Mock::given(method("POST"))
        .and(path("/v2/rerank"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "results": [
                { "index": 0, "relevance_score": 0.10 },
                { "index": 1, "relevance_score": 0.99 },
                { "index": 2, "relevance_score": 0.50 }
            ],
            "meta": { "billed_units": { "search_units": 1 } }
        })))
        .mount(upstream)
        .await;
}

#[tokio::test]
async fn happy_path_sorts_by_score_and_resolves_alias() {
    let upstream = MockServer::start().await;
    mount_cohere_rerank(&upstream).await;

    let base = common::spawn_with(registry_for(&upstream.uri()), LIMIT).await;

    let resp = reqwest::Client::new()
        .post(format!("{base}/v1/rerank"))
        .json(&json!({
            "model": "rerank-fast",
            "query": "best fruit",
            "documents": ["apple", "banana", "cherry"]
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();

    // Sorted by descending score; index points to the ORIGINAL position.
    assert_eq!(body["results"][0]["index"], 1);
    assert_eq!(body["results"][1]["index"], 2);
    assert_eq!(body["results"][2]["index"], 0);
    assert_eq!(body["results"][0]["relevance_score"], 0.99);
    assert_eq!(body["usage"]["search_units"], 1);
    // return_documents defaulted to false → no echoed document.
    assert!(body["results"][0].get("document").is_none());

    // The alias was resolved to the upstream id before the call.
    let requests = upstream.received_requests().await.unwrap();
    let sent: Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(sent["model"], "rerank-v3.5");
}

#[tokio::test]
async fn return_documents_true_echoes_source_text_by_original_index() {
    let upstream = MockServer::start().await;
    mount_cohere_rerank(&upstream).await;

    let base = common::spawn_with(registry_for(&upstream.uri()), LIMIT).await;

    let resp = reqwest::Client::new()
        .post(format!("{base}/v1/rerank"))
        .json(&json!({
            "model": "rerank-fast",
            "query": "q",
            "documents": ["apple", "banana", "cherry"],
            "return_documents": true
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    // Top result is original index 1 → "banana".
    assert_eq!(body["results"][0]["index"], 1);
    assert_eq!(body["results"][0]["document"]["text"], "banana");
    assert_eq!(body["results"][2]["document"]["text"], "apple");
}

#[tokio::test]
async fn top_n_greater_than_documents_is_clamped_and_forwarded() {
    let upstream = MockServer::start().await;
    mount_cohere_rerank(&upstream).await;

    let base = common::spawn_with(registry_for(&upstream.uri()), LIMIT).await;

    let resp = reqwest::Client::new()
        .post(format!("{base}/v1/rerank"))
        .json(&json!({
            "model": "rerank-fast",
            "query": "q",
            "documents": ["a", "b", "c"],
            "top_n": 99
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 200);

    // The upstream saw the clamped value (3), never 99.
    let requests = upstream.received_requests().await.unwrap();
    let sent: Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(sent["top_n"], 3);
}

#[tokio::test]
async fn documents_accept_object_form() {
    let upstream = MockServer::start().await;
    mount_cohere_rerank(&upstream).await;

    let base = common::spawn_with(registry_for(&upstream.uri()), LIMIT).await;

    let resp = reqwest::Client::new()
        .post(format!("{base}/v1/rerank"))
        .json(&json!({
            "model": "rerank-fast",
            "query": "q",
            "documents": [{ "text": "apple" }, "banana", { "text": "cherry" }]
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 200);
    // The provider received plain text strings for all three documents.
    let requests = upstream.received_requests().await.unwrap();
    let sent: Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(sent["documents"][0], "apple");
    assert_eq!(sent["documents"][2], "cherry");
}

/// ADR 003: the token estimate covers the text the provider ranks. Object
/// documents selected by `rank_fields` have no `text` field, and must not
/// count as empty.
#[tokio::test]
async fn rank_fields_documents_are_counted_in_the_token_estimate() {
    let upstream = MockServer::start().await;
    mount_cohere_rerank(&upstream).await;
    let base = common::spawn_with(registry_for(&upstream.uri()), LIMIT).await;

    let body = "b".repeat(400);
    let resp = reqwest::Client::new()
        .post(format!("{base}/v1/rerank"))
        .json(&json!({
            "model": "rerank-fast",
            "query": "abcd",
            "rank_fields": ["title", "body"],
            "documents": [
                { "title": "abcd", "body": body },
                { "title": "abcd", "body": body },
                { "title": "abcd", "body": body }
            ]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let json: Value = resp.json().await.unwrap();
    // Per document: query (1) + "abcd\n" + 400 bytes (405 bytes, 102 tokens).
    assert_eq!(json["usage"]["total_tokens"], 3 * (1 + 102), "{json}");
    assert_eq!(json["usage"]["tokens_estimated"], true);

    // The estimate is on the same text the provider received.
    let requests = upstream.received_requests().await.unwrap();
    let sent: Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(sent["documents"][0], format!("abcd\n{body}"));
}

/// `rank_fields` copies the named field once per entry, so a repeated name
/// or an endless list would multiply the body in memory. Both are refused
/// before the token estimate and before any upstream call, and so is a
/// document list over the limit.
#[tokio::test]
async fn an_oversized_rerank_shape_is_400_lm1001_without_an_upstream_call() {
    let upstream = MockServer::start().await;
    let base = common::spawn_with(registry_for(&upstream.uri()), 1024 * 1024).await;
    let too_many: Vec<String> = (0..65).map(|i| format!("f{i}")).collect();
    for (rank_fields, documents, needle) in [
        (json!(["a", "b", "a"]), json!([{ "a": "x" }]), "rank_fields"),
        (json!(too_many), json!([{ "f1": "x" }]), "rank_fields"),
        (json!(["a"]), json!(vec![""; 10_001]), "documents"),
    ] {
        let resp = reqwest::Client::new()
            .post(format!("{base}/v1/rerank"))
            .json(&json!({
                "model": "rerank-fast",
                "query": "q",
                "rank_fields": rank_fields,
                "documents": documents
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400, "{needle}");
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["error"]["code"], "LM-1001");
        let message = body["error"]["message"].as_str().unwrap();
        assert!(message.contains(needle), "{message}");
    }
    assert!(upstream.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn empty_documents_is_400_fg2010() {
    let upstream = MockServer::start().await;
    let base = common::spawn_with(registry_for(&upstream.uri()), LIMIT).await;

    let resp = reqwest::Client::new()
        .post(format!("{base}/v1/rerank"))
        .json(&json!({ "model": "rerank-fast", "query": "q", "documents": [] }))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 400);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["error"]["code"], "LM-2010");
    assert_eq!(body["error"]["type"], "invalid_request");
    // No upstream call was made for a request rejected at the edge.
    assert_eq!(upstream.received_requests().await.unwrap().len(), 0);
}

#[tokio::test]
async fn unknown_model_is_404_fg2001() {
    let upstream = MockServer::start().await;
    let base = common::spawn_with(registry_for(&upstream.uri()), LIMIT).await;

    let resp = reqwest::Client::new()
        .post(format!("{base}/v1/rerank"))
        .json(&json!({ "model": "nope", "query": "q", "documents": ["a"] }))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 404);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["error"]["code"], "LM-2001");
}

#[tokio::test]
async fn embed_only_model_requested_for_rerank_is_400_fg2002() {
    let upstream = MockServer::start().await;
    let base = common::spawn_with(registry_for(&upstream.uri()), LIMIT).await;

    let resp = reqwest::Client::new()
        .post(format!("{base}/v1/rerank"))
        .json(&json!({ "model": "embed-only", "query": "q", "documents": ["a"] }))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 400);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["error"]["code"], "LM-2002");
}

#[tokio::test]
async fn upstream_5xx_propagates_as_502_fg3003() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v2/rerank"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&upstream)
        .await;

    let base = common::spawn_with(registry_for(&upstream.uri()), LIMIT).await;

    let resp = reqwest::Client::new()
        .post(format!("{base}/v1/rerank"))
        .json(&json!({ "model": "rerank-fast", "query": "q", "documents": ["a"] }))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 502);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["error"]["code"], "LM-3003");
    assert_eq!(body["error"]["type"], "upstream_error");
}

// --------------------------------------------------------------------------
// Token-based rerank usage (issue #10) - Jina/Voyage bill in tokens, not
// search units. `usage.total_tokens`, when the upstream reports it, must
// surface un-flagged (not estimated); when absent, the gateway must fall
// back to a local, non-zero estimate flagged `tokens_estimated: true`.
// --------------------------------------------------------------------------

/// Registry with one Jina-kind provider pointed at `upstream`, exposing a
/// rerank model.
fn registry_for_jina(upstream: &str) -> Arc<Registry> {
    let specs = vec![ProviderSpec {
        name: "jina".to_owned(),
        kind: ProviderKind::Jina,
        api_key: Some("sk-test-xxx".to_owned()),
        base_url: Some(upstream.to_owned()),
        api_version: None,
        strict: false,
        connect_timeout_ms: None,
        models: vec![ModelSpec {
            id: "jina-rerank".to_owned(),
            upstream_id: "jina-reranker-v2".to_owned(),
            capabilities: vec![Capability::Rerank],
            modalities: vec!["text".to_owned()],
            release_date: None,
            ocr_chat: None,
        }],
        decisions_path: None,
        forward_unknown_fields: None,
    }];
    Arc::new(
        Registry::build(
            specs,
            http::build_client(),
            std::time::Duration::from_secs(300),
        )
        .expect("registry builds"),
    )
}

/// Registry with one Voyage-kind provider pointed at `upstream`, exposing a
/// rerank model.
fn registry_for_voyage(upstream: &str) -> Arc<Registry> {
    let specs = vec![ProviderSpec {
        name: "voyage".to_owned(),
        kind: ProviderKind::Voyage,
        api_key: Some("sk-test-xxx".to_owned()),
        base_url: Some(upstream.to_owned()),
        api_version: None,
        strict: false,
        connect_timeout_ms: None,
        models: vec![ModelSpec {
            id: "voyage-rerank".to_owned(),
            upstream_id: "rerank-2".to_owned(),
            capabilities: vec![Capability::Rerank],
            modalities: vec!["text".to_owned()],
            release_date: None,
            ocr_chat: None,
        }],
        decisions_path: None,
        forward_unknown_fields: None,
    }];
    Arc::new(
        Registry::build(
            specs,
            http::build_client(),
            std::time::Duration::from_secs(300),
        )
        .expect("registry builds"),
    )
}

#[tokio::test]
async fn jina_upstream_total_tokens_surface_as_not_estimated() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/rerank"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "results": [{ "index": 0, "relevance_score": 0.9 }],
            "usage": { "total_tokens": 42 }
        })))
        .mount(&upstream)
        .await;

    let base = common::spawn_with(registry_for_jina(&upstream.uri()), LIMIT).await;

    let resp = reqwest::Client::new()
        .post(format!("{base}/v1/rerank"))
        .json(&json!({ "model": "jina-rerank", "query": "q", "documents": ["a"] }))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["usage"]["total_tokens"], 42);
    // Upstream-reported: never flagged estimated.
    assert!(body["usage"].get("tokens_estimated").is_none());
}

#[tokio::test]
async fn jina_missing_usage_falls_back_to_local_token_estimate() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/rerank"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "results": [{ "index": 0, "relevance_score": 0.9 }]
        })))
        .mount(&upstream)
        .await;

    let base = common::spawn_with(registry_for_jina(&upstream.uri()), LIMIT).await;

    let resp = reqwest::Client::new()
        .post(format!("{base}/v1/rerank"))
        .json(&json!({
            "model": "jina-rerank",
            "query": "best fruit for pie",
            "documents": ["apple", "banana"]
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    let tokens = body["usage"]["total_tokens"]
        .as_u64()
        .expect("total_tokens");
    assert!(tokens > 0, "gateway must derive a non-zero local estimate");
    assert_eq!(body["usage"]["tokens_estimated"], true);
}

#[tokio::test]
async fn voyage_upstream_total_tokens_surface_as_not_estimated() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/rerank"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{ "index": 0, "relevance_score": 0.9 }],
            "usage": { "total_tokens": 17 }
        })))
        .mount(&upstream)
        .await;

    let base = common::spawn_with(registry_for_voyage(&upstream.uri()), LIMIT).await;

    let resp = reqwest::Client::new()
        .post(format!("{base}/v1/rerank"))
        .json(&json!({ "model": "voyage-rerank", "query": "q", "documents": ["a"] }))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["usage"]["total_tokens"], 17);
    assert!(body["usage"].get("tokens_estimated").is_none());
}

#[tokio::test]
async fn voyage_missing_usage_falls_back_to_local_token_estimate() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/rerank"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{ "index": 0, "relevance_score": 0.9 }]
        })))
        .mount(&upstream)
        .await;

    let base = common::spawn_with(registry_for_voyage(&upstream.uri()), LIMIT).await;

    let resp = reqwest::Client::new()
        .post(format!("{base}/v1/rerank"))
        .json(&json!({
            "model": "voyage-rerank",
            "query": "best fruit for pie",
            "documents": ["apple", "banana"]
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    let tokens = body["usage"]["total_tokens"]
        .as_u64()
        .expect("total_tokens");
    assert!(tokens > 0, "gateway must derive a non-zero local estimate");
    assert_eq!(body["usage"]["tokens_estimated"], true);
}
