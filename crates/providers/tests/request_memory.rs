//! A request must not cost many times its own size in memory: sub-requests
//! are built when they are sent, never all up front. Measured with a counting
//! allocator, so a return to eager building fails here rather than in
//! production.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use lumen_core::decisions::{Answer, DecisionLimits, DecisionRequest, DecisionResponse};
use lumen_core::{
    ChatProvider, ChatRequest, DecisionProvider, EmbedData, EmbedInput, EmbedRequest,
    EmbedResponse, EmbedUsage, EmbeddingEncoding, EmbeddingProvider, ProviderError, RerankDocument,
    RerankProvider, RerankRequest,
};
use lumen_providers::anthropic::AnthropicProvider;
use lumen_providers::batch::embed_batched;
use lumen_providers::bedrock::{BedrockProvider, Credentials};
use lumen_providers::decisions::rerank::{
    CompositeQuestion, DecisionRerankProvider, RerankStrategy, RerankTemplate,
};
use lumen_providers::google::GoogleProvider;
use serde_json::json;
use tokio_util::sync::CancellationToken;

struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

// SAFETY: every call is forwarded unchanged to the system allocator; the
// counters never influence the pointers returned. `realloc` uses the trait's
// default, which goes through `alloc` and `dealloc`.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let live = LIVE.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
        PEAK.fetch_max(live, Ordering::Relaxed);
        System.alloc(layout)
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        System.dealloc(ptr, layout);
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

const MIB: usize = 1024 * 1024;

struct OneAtATime;

#[async_trait]
impl EmbeddingProvider for OneAtATime {
    async fn embed(
        &self,
        req: EmbedRequest,
        _cancel: CancellationToken,
    ) -> Result<EmbedResponse, ProviderError> {
        tokio::task::yield_now().await;
        Ok(EmbedResponse {
            object: "list".to_owned(),
            data: vec![EmbedData {
                object: "embedding".to_owned(),
                index: 0,
                embedding: vec![1.0],
                encoding: EmbeddingEncoding::default(),
            }],
            model: req.model,
            usage: EmbedUsage::default(),
        })
    }

    fn max_batch_size(&self) -> usize {
        1
    }
}

struct AlwaysYes;

#[async_trait]
impl DecisionProvider for AlwaysYes {
    async fn decide(
        &self,
        req: DecisionRequest,
        _cancel: CancellationToken,
    ) -> Result<DecisionResponse, ProviderError> {
        tokio::task::yield_now().await;
        Ok(DecisionResponse {
            model: "jev-1".to_owned(),
            answers: req
                .questions()
                .iter()
                .map(|_| Answer::Predicate { probability: 0.5 })
                .collect(),
            usage: None,
            upstream: None,
        })
    }

    fn limits(&self) -> &DecisionLimits {
        &DecisionLimits::TYPESAFE
    }

    fn provider_name(&self) -> &'static str {
        "fake"
    }
}

#[allow(clippy::too_many_lines)]
/// One test, so nothing else allocates while a peak is measured.
#[tokio::test]
async fn a_split_request_only_holds_the_sub_requests_in_flight() {
    // 200 sub-batches, each needing a copy of a 1 MiB `user`.
    let req = EmbedRequest {
        model: "m".to_owned(),
        input: EmbedInput::Batch(vec![String::new(); 200]),
        encoding_format: None,
        dimensions: None,
        user: Some("u".repeat(MIB)),
        extra: serde_json::Map::new(),
    };
    let before = LIVE.load(Ordering::Relaxed);
    PEAK.store(before, Ordering::Relaxed);
    let resp = embed_batched(&OneAtATime, req, &CancellationToken::new(), 4)
        .await
        .unwrap();
    let grown = PEAK.load(Ordering::Relaxed) - before;
    assert_eq!(resp.data.len(), 200);
    // 4 in flight, each with the copy kept for a retry.
    assert!(grown < 16 * MIB, "embeddings grew by {} MiB", grown / MIB);

    // 500 empty documents through a template of 8 x 30 KB questions: 117 MiB
    // of question text if it is all built at once.
    let questions = (0..8)
        .map(|_| CompositeQuestion {
            instructions: "i".repeat(30_000),
            criteria_true: "yes".to_owned(),
            criteria_false: "no".to_owned(),
            weight: 1.0,
        })
        .collect();
    let provider = DecisionRerankProvider::new(
        Arc::new(AlwaysYes),
        "fake",
        Arc::new(RerankTemplate {
            context: None,
            strategy: RerankStrategy::Composite { questions },
        }),
    );
    let req = RerankRequest {
        model: "jev".to_owned(),
        query: "q".to_owned(),
        documents: vec![RerankDocument::Text(String::new()); 500],
        rank_fields: None,
        top_n: None,
        return_documents: false,
    };
    let before = LIVE.load(Ordering::Relaxed);
    PEAK.store(before, Ordering::Relaxed);
    let resp = provider
        .rerank(req, CancellationToken::new())
        .await
        .unwrap();
    let grown = PEAK.load(Ordering::Relaxed) - before;
    assert_eq!(resp.results.len(), 500);
    assert!(grown < 16 * MIB, "rerank grew by {} MiB", grown / MIB);

    // The largest JSON the server lets through to the parser
    // (`json_shape::MAX_CONTAINERS` and `MAX_VALUES`).
    for (item, count) in [(r#"{"":0}"#, 99_000), ("0", 990_000)] {
        let junk = vec![item; count].join(",");
        let embed = format!(r#"{{"model":"m","input":"x","junk":[{junk}]}}"#);
        let rerank =
            format!(r#"{{"model":"m","query":"q","documents":[{{"text":"x","junk":[{junk}]}}]}}"#);
        drop(junk);
        for (body, is_embed) in [(embed, true), (rerank, false)] {
            let before = LIVE.load(Ordering::Relaxed);
            PEAK.store(before, Ordering::Relaxed);
            if is_embed {
                serde_json::from_str::<EmbedRequest>(&body).unwrap();
            } else {
                serde_json::from_str::<RerankRequest>(&body).unwrap();
            }
            let grown = PEAK.load(Ordering::Relaxed) - before;
            println!("{item} embed={is_embed}: {} MiB", grown / MIB);
            assert!(grown < 160 * MIB, "parsing grew by {} MiB", grown / MIB);
        }
    }

    json_inside_strings_is_refused_before_it_is_parsed().await;
}

/// The JSON a request carries in strings counts as a whole: each of these is
/// within the limits, the two together are not.
async fn json_inside_strings_is_refused_before_it_is_parsed() {
    let client = reqwest::Client::new;
    let url = || Some("http://127.0.0.1:1".to_owned());
    let credentials = Credentials::new("id", "secret", None);
    let google: Arc<dyn ChatProvider> = Arc::new(GoogleProvider::new(client(), "p", url(), None));
    let anthropic = Arc::new(AnthropicProvider::new(client(), "p", url(), None));
    let bedrock = BedrockProvider::new(client(), "p", "us-east-1", url(), Some(credentials));
    let providers = [google.clone(), anthropic, Arc::new(bedrock)];

    for (item, count) in [(r#"{"a":1}"#, 60_000), ("1", 600_000)] {
        let text = format!(r#"{{"a":[{}]}}"#, vec![item; count].join(","));
        let call = |id: &str| {
            json!({ "id": id, "type": "function",
                "function": { "name": "f", "arguments": text } })
        };
        let calls = json!([{ "role": "assistant", "tool_calls": [call("1"), call("2")] }]);
        let result = json!([
            { "role": "assistant", "tool_calls": [call("1")] },
            { "role": "tool", "tool_call_id": "1", "content": text },
        ]);
        let cases = providers.iter().map(|p| (p, &calls));
        for (provider, messages) in cases.chain([(&google, &result)]) {
            let req = json!({ "model": "m", "messages": messages });
            let req: ChatRequest = serde_json::from_value(req).unwrap();
            let before = LIVE.load(Ordering::Relaxed);
            PEAK.store(before, Ordering::Relaxed);
            let answer = provider.chat(req, CancellationToken::new()).await;
            let grown = PEAK.load(Ordering::Relaxed) - before;
            assert!(
                matches!(answer, Err(ProviderError::UnsupportedInput { .. })),
                "{answer:?}"
            );
            // The first one, parsed, as for a body at the limits.
            assert!(grown < 160 * MIB, "{item} grew by {} MiB", grown / MIB);
        }
    }
}
