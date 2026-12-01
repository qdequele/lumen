//! Model capabilities.

use serde::{Deserialize, Serialize};
use std::fmt;

/// A capability that a model (and the provider backing it) can serve.
///
/// A single provider may implement one to five of the capability traits;
/// the router dispatches by `(capability, model)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Capability {
    /// Chat / text completion (`POST /v1/chat/completions`).
    Chat,
    /// Text embeddings (`POST /v1/embeddings`).
    Embed,
    /// Document reranking (`POST /v1/rerank`).
    Rerank,
    /// Typed decisions over an input (`POST /v1/decisions`, ADR 017).
    /// `"systemone"` (ADR 013) is accepted as an alias.
    #[serde(rename = "decisions", alias = "systemone")]
    Decisions,
    /// Image generation (`POST /v1/images/generations`, ADR 024).
    #[serde(rename = "image_generation")]
    ImageGeneration,
}

impl Capability {
    /// The stable string identifier exposed in `GET /v1/models`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Capability::Chat => "chat",
            Capability::Embed => "embed",
            Capability::Rerank => "rerank",
            Capability::Decisions => "decisions",
            Capability::ImageGeneration => "image_generation",
        }
    }
}

impl fmt::Display for Capability {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_generation_uses_its_full_name_on_the_wire() {
        assert_eq!(Capability::ImageGeneration.as_str(), "image_generation");
        assert_eq!(
            serde_json::to_string(&Capability::ImageGeneration).unwrap(),
            "\"image_generation\""
        );
        let parsed: Capability = serde_json::from_str("\"image_generation\"").unwrap();
        assert_eq!(parsed, Capability::ImageGeneration);
    }

    #[test]
    fn decisions_serializes_as_decisions_and_accepts_the_systemone_alias() {
        assert_eq!(Capability::Decisions.as_str(), "decisions");
        assert_eq!(
            serde_json::to_string(&Capability::Decisions).unwrap(),
            "\"decisions\""
        );
        let old: Capability = serde_json::from_str("\"systemone\"").unwrap();
        let new: Capability = serde_json::from_str("\"decisions\"").unwrap();
        assert_eq!(old, Capability::Decisions);
        assert_eq!(new, Capability::Decisions);
    }
}
