//! Decision providers (ADR 017): the TypeSafe-family codec and provider
//! (TypeSafe, Perplexity, Ollama, Cloudflare and any TypeSafe-format
//! vendor), the OpenAI and Google codecs and providers, and the rerank remap that turns
//! any decision model into a reranker.

pub mod family;
pub mod google;
pub mod openai;
pub mod rerank;
