//! The set of built-in provider implementations.

use serde::{Deserialize, Serialize};

/// Selects which built-in provider implementation backs a configured provider.
///
/// An unknown `kind` in the config is a hard error at load time (the config
/// deserializes into this enum with `deny_unknown_fields` upstream).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    // --- Native integrations (own request/response translation) --------------
    Openai,
    Anthropic,
    Cohere,
    Ollama,
    Tei,
    Jina,
    Voyage,
    Mistral,
    Google,
    /// Azure OpenAI: deployment-routed URLs + `api-version`, `api-key` auth.
    /// Not OpenAI-compatible (own URL scheme), so it is NOT part of
    /// [`is_openai_compatible`](ProviderKind::is_openai_compatible).
    Azure,
    /// Google Vertex AI (regional endpoints, GCP service-account OAuth). Distinct
    /// from `Google`, which is the public Gemini Developer API.
    VertexAi,
    /// Mixedbread reranking (`mxbai-rerank-*`); bearer auth.
    Mixedbread,
    /// Pinecone hosted reranking; `Api-Key` header auth.
    Pinecone,
    /// NVIDIA NIM reranking (`/v1/ranking`); `base_url` required, key optional.
    Nvidia,
    /// QuiverAI SVG generation (Arrow models, `/v1/svgs/generations`); bearer
    /// auth (ADR 024).
    Quiver,
    /// ElevenLabs speech to text (Scribe models, `/v1/speech-to-text`);
    /// `xi-api-key` auth (ADR 026).
    Elevenlabs,
    /// Azure AI Document Intelligence OCR (`:analyze`, then polling);
    /// `base_url` (the resource endpoint) required, `Ocp-Apim-Subscription-Key`
    /// auth (ADR 027).
    AzureDocumentIntelligence,
    /// AWS Textract OCR (`DetectDocumentText`); SigV4 with the Bedrock
    /// credentials format, per-region endpoint (ADR 027).
    Textract,
    /// Google Document AI OCR (a processor's `:process`); the `vertex_ai`
    /// service-account auth (ADR 027).
    DocumentAi,
    /// AWS Bedrock via the Converse API (SigV4 auth, per-region endpoint).
    Bedrock,
    /// TypeSafe typed decisions (Jev) via `/v1/systemone`; bearer
    /// auth (ADR 013).
    Typesafe,
    // --- OpenAI-compatible hosts (served by the OpenAI provider with a
    //     per-kind base URL; chat + embeddings). ------------------------------
    Groq,
    Together,
    Fireworks,
    Deepseek,
    Openrouter,
    Perplexity,
    Xai,
    Deepinfra,
    /// Hugging Face Inference (the OpenAI-compatible router endpoint).
    Huggingface,
    /// Cloudflare Workers AI (OpenAI-compatible endpoint; `base_url` carries the
    /// account id, so it is required).
    Cloudflare,
    /// A self-hosted OpenAI-compatible server (vLLM, llama.cpp, LM Studio, …);
    /// `base_url` required, API key optional.
    Vllm,
}

impl ProviderKind {
    /// A stable, human-readable identifier for logs and errors.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            ProviderKind::Openai => "openai",
            ProviderKind::Anthropic => "anthropic",
            ProviderKind::Cohere => "cohere",
            ProviderKind::Ollama => "ollama",
            ProviderKind::Tei => "tei",
            ProviderKind::Jina => "jina",
            ProviderKind::Voyage => "voyage",
            ProviderKind::Mistral => "mistral",
            ProviderKind::Google => "google",
            ProviderKind::Azure => "azure",
            ProviderKind::VertexAi => "vertex_ai",
            ProviderKind::Mixedbread => "mixedbread",
            ProviderKind::Pinecone => "pinecone",
            ProviderKind::Nvidia => "nvidia",
            ProviderKind::Quiver => "quiver",
            ProviderKind::Elevenlabs => "elevenlabs",
            ProviderKind::AzureDocumentIntelligence => "azure_document_intelligence",
            ProviderKind::Textract => "textract",
            ProviderKind::DocumentAi => "document_ai",
            ProviderKind::Bedrock => "bedrock",
            ProviderKind::Typesafe => "typesafe",
            ProviderKind::Groq => "groq",
            ProviderKind::Together => "together",
            ProviderKind::Fireworks => "fireworks",
            ProviderKind::Deepseek => "deepseek",
            ProviderKind::Openrouter => "openrouter",
            ProviderKind::Perplexity => "perplexity",
            ProviderKind::Xai => "xai",
            ProviderKind::Deepinfra => "deepinfra",
            ProviderKind::Huggingface => "huggingface",
            ProviderKind::Cloudflare => "cloudflare",
            ProviderKind::Vllm => "vllm",
        }
    }

    /// Whether a team may bring its own key for this kind (BYOK): kinds that
    /// take a plain API key on the vendor's own URL (Google is the Gemini
    /// API and its `x-goog-api-key`). Cloud-credential kinds (Azure, Azure
    /// Document Intelligence, Bedrock, Textract, Vertex, Document AI), whose key is tied to the
    /// operator's own resource or account, self-hosted and keyless kinds are
    /// not.
    #[must_use]
    pub const fn byok_eligible(self) -> bool {
        matches!(
            self,
            ProviderKind::Openai
                | ProviderKind::Anthropic
                | ProviderKind::Mistral
                | ProviderKind::Cohere
                | ProviderKind::Jina
                | ProviderKind::Voyage
                | ProviderKind::Groq
                | ProviderKind::Together
                | ProviderKind::Fireworks
                | ProviderKind::Deepseek
                | ProviderKind::Openrouter
                | ProviderKind::Perplexity
                | ProviderKind::Xai
                | ProviderKind::Deepinfra
                | ProviderKind::Google
                | ProviderKind::Quiver
                | ProviderKind::Elevenlabs
        )
    }

    /// Whether this kind has a native OCR route (ADR 027): Mistral and the
    /// document services. Its OCR models send no prompt, unlike a chat-backed
    /// OCR model (`ocr_prompt`, `ocr_max_tokens`).
    #[must_use]
    pub const fn serves_ocr_natively(self) -> bool {
        matches!(
            self,
            ProviderKind::Mistral
                | ProviderKind::AzureDocumentIntelligence
                | ProviderKind::Textract
                | ProviderKind::DocumentAi
        )
    }

    /// Whether this kind has a chat route (`ChatProvider`). The kinds that
    /// serve only embeddings, rerank, decisions, images, speech to text or
    /// OCR do not.
    #[must_use]
    pub const fn serves_chat(self) -> bool {
        !matches!(
            self,
            ProviderKind::Tei
                | ProviderKind::Jina
                | ProviderKind::Voyage
                | ProviderKind::Mixedbread
                | ProviderKind::Pinecone
                | ProviderKind::Nvidia
                | ProviderKind::Quiver
                | ProviderKind::Elevenlabs
                | ProviderKind::AzureDocumentIntelligence
                | ProviderKind::Textract
                | ProviderKind::DocumentAi
                | ProviderKind::Typesafe
        )
    }

    /// Whether an `ocr` model of this kind is served through its chat route
    /// (ADR 027, D6): a kind with chat and no native OCR route. Only such a
    /// model sends a prompt, so only it takes `ocr_prompt`, `ocr_max_tokens`
    /// and `ocr_temperature`.
    #[must_use]
    pub const fn serves_ocr_through_chat(self) -> bool {
        self.serves_chat() && !self.serves_ocr_natively()
    }

    /// Whether this kind honours the provider's `api_version` (the Azure
    /// kinds); every other kind would ignore it.
    #[must_use]
    pub const fn takes_api_version(self) -> bool {
        matches!(
            self,
            ProviderKind::Azure | ProviderKind::AzureDocumentIntelligence
        )
    }

    /// Whether this kind is served by the OpenAI provider (OpenAI-compatible
    /// `/chat/completions` + `/embeddings`).
    #[must_use]
    pub const fn is_openai_compatible(self) -> bool {
        matches!(
            self,
            ProviderKind::Openai
                | ProviderKind::Groq
                | ProviderKind::Together
                | ProviderKind::Fireworks
                | ProviderKind::Deepseek
                | ProviderKind::Openrouter
                | ProviderKind::Perplexity
                | ProviderKind::Xai
                | ProviderKind::Deepinfra
                | ProviderKind::Huggingface
                | ProviderKind::Cloudflare
                | ProviderKind::Vllm
        )
    }

    /// The built-in base URL for OpenAI-compatible hosts, or `None` when the
    /// operator must supply one (self-hosted vLLM, or Cloudflare whose URL
    /// embeds the account id). `None` for native kinds (they own their URLs).
    #[must_use]
    pub const fn default_base_url(self) -> Option<&'static str> {
        match self {
            ProviderKind::Groq => Some("https://api.groq.com/openai/v1"),
            ProviderKind::Together => Some("https://api.together.xyz/v1"),
            ProviderKind::Fireworks => Some("https://api.fireworks.ai/inference/v1"),
            ProviderKind::Deepseek => Some("https://api.deepseek.com/v1"),
            ProviderKind::Openrouter => Some("https://openrouter.ai/api/v1"),
            ProviderKind::Perplexity => Some("https://api.perplexity.ai"),
            ProviderKind::Xai => Some("https://api.x.ai/v1"),
            ProviderKind::Deepinfra => Some("https://api.deepinfra.com/v1/openai"),
            ProviderKind::Huggingface => Some("https://router.huggingface.co/v1"),
            _ => None,
        }
    }

    /// Whether this kind's upstream actually serves an embeddings API.
    ///
    /// `false` only for hosted OpenAI-compatible kinds that share the OpenAI
    /// embed wiring but whose upstream exposes no `/embeddings` endpoint
    /// (Groq, DeepSeek, Perplexity, xAI, checked against vendor API docs
    /// 2026-07; the xAI entry could not be corroborated by unauthenticated
    /// probing, since api.x.ai answers 401 rather than 404 on
    /// `/v1/embeddings`, so it rests on the docs alone). OpenRouter was on
    /// this list until it shipped an OpenAI-format `/embeddings` endpoint
    /// (re-checked 2026-10-31). An embed model
    /// declared there could only ever 404 at request time, so the registry
    /// rejects it at build time instead. The check applies only when the
    /// provider uses the kind's default base URL: a custom `base_url` (an
    /// operator-run proxy in front of the host) bypasses it. Every other kind
    /// returns `true`, permissively: self-hosted or catalog-dependent kinds
    /// (`vllm`, `huggingface`, `cloudflare`) let the operator decide what is
    /// served, and kinds with no embed implementation at all (e.g.
    /// `anthropic`) are already covered by the registry's
    /// unsupported-capability warning.
    ///
    /// This method exists only because the OpenAI-compatible registry arm
    /// builds the embed wiring unconditionally for every kind it covers, so
    /// nothing else distinguishes "wired but guaranteed to 404" from "wired
    /// and served". Chat and rerank need no counterpart: their wiring is
    /// already built per kind, so a kind that cannot serve them simply builds
    /// no implementation and hits the unsupported-capability warning.
    #[must_use]
    pub const fn supports_embeddings(self) -> bool {
        !matches!(
            self,
            ProviderKind::Groq
                | ProviderKind::Deepseek
                | ProviderKind::Perplexity
                | ProviderKind::Xai
        )
    }

    /// Whether this provider requires an API key to be configured.
    ///
    /// Local, self-hosted providers (Ollama, TEI, vLLM) are keyless. NVIDIA NIM
    /// is treated as keyless-optional: self-hosted NIMs run without a key, while
    /// the hosted API still works when one is supplied. Bedrock and Textract
    /// are also keyless in the LUMEN `api_key` sense: they authenticate with
    /// AWS SigV4 credentials drawn from the standard AWS environment
    /// variables, not a bearer key (an optional `api_key_env` may still
    /// override the secret).
    #[must_use]
    pub const fn requires_api_key(self) -> bool {
        !matches!(
            self,
            ProviderKind::Ollama
                | ProviderKind::Tei
                | ProviderKind::Vllm
                | ProviderKind::Nvidia
                | ProviderKind::Bedrock
                | ProviderKind::Textract
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byok_eligible_is_exactly_the_plain_api_key_kinds() {
        let eligible = [
            ProviderKind::Openai,
            ProviderKind::Anthropic,
            ProviderKind::Mistral,
            ProviderKind::Cohere,
            ProviderKind::Jina,
            ProviderKind::Voyage,
            ProviderKind::Groq,
            ProviderKind::Together,
            ProviderKind::Fireworks,
            ProviderKind::Deepseek,
            ProviderKind::Openrouter,
            ProviderKind::Perplexity,
            ProviderKind::Xai,
            ProviderKind::Deepinfra,
            ProviderKind::Google,
            ProviderKind::Quiver,
            ProviderKind::Elevenlabs,
        ];
        for kind in eligible {
            assert!(kind.byok_eligible(), "{kind:?}");
        }
        for kind in [
            ProviderKind::Azure,
            ProviderKind::AzureDocumentIntelligence,
            ProviderKind::Textract,
            ProviderKind::DocumentAi,
            ProviderKind::Bedrock,
            ProviderKind::VertexAi,
            ProviderKind::Ollama,
            ProviderKind::Tei,
            ProviderKind::Vllm,
            ProviderKind::Nvidia,
            ProviderKind::Cloudflare,
            ProviderKind::Huggingface,
            ProviderKind::Mixedbread,
            ProviderKind::Pinecone,
            ProviderKind::Typesafe,
        ] {
            assert!(!kind.byok_eligible(), "{kind:?}");
        }
    }

    #[test]
    fn hosted_kinds_without_an_upstream_embeddings_api_report_it() {
        // Verified against upstream API docs (issue #74): these hosted
        // OpenAI-compatible kinds serve chat only - no /embeddings endpoint -
        // so an embed model there could only ever 404 at request time.
        for kind in [
            ProviderKind::Groq,
            ProviderKind::Deepseek,
            ProviderKind::Perplexity,
            ProviderKind::Xai,
        ] {
            assert!(!kind.supports_embeddings(), "{kind:?} has no upstream API");
        }
        // Hosts that genuinely serve embeddings, plus self-hosted or
        // catalog-dependent kinds where the operator controls what is served,
        // stay permissive. OpenRouter gained an OpenAI-format /embeddings
        // endpoint after the issue #74 check (re-verified 2026-10-31).
        for kind in [
            ProviderKind::Openai,
            ProviderKind::Openrouter,
            ProviderKind::Together,
            ProviderKind::Fireworks,
            ProviderKind::Deepinfra,
            ProviderKind::Huggingface,
            ProviderKind::Cloudflare,
            ProviderKind::Vllm,
            ProviderKind::Azure,
            ProviderKind::Cohere,
            ProviderKind::Voyage,
        ] {
            assert!(kind.supports_embeddings(), "{kind:?} serves embeddings");
        }
    }

    #[test]
    fn azure_is_a_native_kind_requiring_its_own_base_url_and_api_key() {
        // Azure's URL scheme (deployment routing + api-version) is not the
        // generic OpenAI-compatible path, so it must stay out of both the
        // "compatible" set and the built-in default-base-URL table - every
        // Azure resource endpoint is operator-specific.
        assert!(!ProviderKind::Azure.is_openai_compatible());
        assert_eq!(ProviderKind::Azure.default_base_url(), None);
        assert!(ProviderKind::Azure.requires_api_key());
        assert_eq!(ProviderKind::Azure.as_str(), "azure");
    }

    #[test]
    fn azure_document_intelligence_is_a_keyed_kind_with_its_own_endpoint() {
        let kind = ProviderKind::AzureDocumentIntelligence;
        assert_eq!(kind.as_str(), "azure_document_intelligence");
        assert!(!kind.is_openai_compatible());
        assert_eq!(kind.default_base_url(), None);
        assert!(kind.requires_api_key());
        let parsed: ProviderKind =
            serde_json::from_value(serde_json::json!("azure_document_intelligence")).unwrap();
        assert_eq!(parsed, kind);
    }

    #[test]
    fn document_ai_serves_ocr_with_a_service_account() {
        let kind = ProviderKind::DocumentAi;
        assert_eq!(kind.as_str(), "document_ai");
        assert!(kind.serves_ocr_natively());
        assert!(!kind.takes_api_version());
        let parsed: ProviderKind =
            serde_json::from_value(serde_json::json!("document_ai")).unwrap();
        assert_eq!(parsed, kind);
    }

    #[test]
    fn textract_signs_with_aws_credentials_not_an_api_key() {
        let kind = ProviderKind::Textract;
        assert_eq!(kind.as_str(), "textract");
        assert!(!kind.requires_api_key());
        assert!(kind.serves_ocr_natively());
        assert!(!kind.takes_api_version());
        let parsed: ProviderKind = serde_json::from_value(serde_json::json!("textract")).unwrap();
        assert_eq!(parsed, kind);
    }
}
