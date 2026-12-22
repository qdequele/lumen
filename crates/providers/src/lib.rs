//! Provider implementations for LUMEN.
//!
//! Each provider lives in its own module and implements one or more of the
//! capability traits from [`lumen_core`]. The [`registry`] builds concrete
//! instances from config-derived specs and resolves `(capability, model)` to a
//! provider; [`batch`] splits oversized embedding requests across sub-batches.
//!
//! OpenAI ([`openai`]) is the canonical reference; new providers follow its
//! shape and must pass the shared conformance suite (see the crate's tests).

#![forbid(unsafe_code)]

pub mod anthropic;
pub mod aws;
pub mod azure;
pub mod azure_document_intelligence;
pub mod batch;
pub mod bedrock;
pub mod chat;
pub mod cloudflare;
pub mod cohere;
pub mod decisions;
pub mod document_ai;
pub mod elevenlabs;
pub mod google;
pub mod http;
pub mod image_fetch;
pub mod image_rescale;
pub mod images;
pub mod jina;
pub mod key_check;
pub mod kind;
pub mod mapping;
pub mod mistral;
pub mod mixedbread;
pub mod nvidia;
pub mod ocr;
pub mod ocr_chat;
pub mod ollama;
pub mod openai;
mod passthrough;
pub mod pinecone;
pub mod quiver;
pub mod registry;
pub mod rerank;
pub mod sse;
pub mod tei;
pub mod textract;
pub mod together;
pub mod transcription;
pub mod voyage;

pub use anthropic::AnthropicProvider;
pub use azure::AzureProvider;
pub use azure_document_intelligence::AzureDocumentIntelligenceProvider;
pub use batch::embed_batched;
pub use bedrock::BedrockProvider;
pub use cloudflare::CloudflareRerankProvider;
pub use cohere::CohereProvider;
pub use decisions::family::FamilyDecisionProvider;
pub use decisions::google::GoogleDecisionProvider;
pub use decisions::openai::OpenAiDecisionProvider;
pub use document_ai::DocumentAiProvider;
pub use elevenlabs::ElevenLabsProvider;
pub use google::vertex::VertexProvider;
pub use google::GoogleProvider;
pub use images::{ImageDialect, OpenAiImageProvider};
pub use jina::JinaProvider;
pub use key_check::KeyCheck;
pub use kind::ProviderKind;
pub use mistral::MistralProvider;
pub use mixedbread::MixedbreadProvider;
pub use nvidia::NvidiaProvider;
pub use ollama::OllamaProvider;
pub use openai::OpenAiProvider;
pub use pinecone::PineconeProvider;
pub use quiver::QuiverProvider;
pub use registry::{
    ChatRoute, DecisionRoute, EmbeddingRoute, ImageRoute, LoadedModelSummary, ModelSpec, OcrRoute,
    ProviderSet, ProviderSpec, Registry, RegistryError, RerankRoute, TranscriptionRoute,
};
pub use tei::TeiProvider;
pub use textract::TextractProvider;
pub use together::TogetherRerankProvider;
pub use transcription::{OpenAiTranscriptionProvider, TranscriptionDialect};
pub use voyage::VoyageProvider;
