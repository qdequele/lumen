//! Native Mistral OCR (ADR 027, D5): `POST {base_url}/ocr`.
//!
//! The gateway's public `POST /v1/ocr` is Mistral's own format, so the call
//! is faithful in both directions: the request goes out as the client sent
//! it (the model replaced by the upstream id; `document`, `pages`, the known
//! optional fields and every extra field as sent), and every page field and
//! top-level field Mistral returns reaches the client. Mistral fetches a
//! remote document URL itself and takes PDFs and images alike.
//!
//! Mistral reports pages (`usage_info.pages_processed`), not tokens; the
//! gateway estimates the tokens (ADR 003). A `usage` object with token
//! counts, should Mistral add one, is read and never passed through twice.
//! The document, its URL and the returned text are never logged and never
//! appear in an error. The call goes through [`ocr_upstream_call`]: an
//! upstream 400, 413, 415 or 422 is the client's document (D15).

use async_trait::async_trait;
use lumen_core::{OcrInputSupport, OcrProvider, OcrRequest, OcrResponse, OcrUsage, ProviderError};
use serde_json::{Map, Value};
use tokio_util::sync::CancellationToken;

use super::MistralProvider;
use crate::http::post_json;
use crate::ocr::ocr_upstream_call;

#[async_trait]
impl OcrProvider for MistralProvider {
    async fn ocr(
        &self,
        req: OcrRequest,
        cancel: CancellationToken,
    ) -> Result<OcrResponse, ProviderError> {
        let url = format!("{}/ocr", self.base_url);
        // D13 and D15: a logged upstream message is cut at the first URL or
        // `data:` URI, and a refused document is the client's fault.
        let bytes = ocr_upstream_call(post_json(
            &self.client,
            &url,
            &req,
            self.api_key.as_deref(),
            &self.provider_name,
            &cancel,
        ))
        .await?;
        parse_response(&bytes)
    }

    fn ocr_provider_name(&self) -> &str {
        &self.provider_name
    }

    fn ocr_input(&self) -> OcrInputSupport {
        OcrInputSupport::ANY
    }
}

/// Mistral's OCR answer as an [`OcrResponse`]: pages and top-level fields as
/// returned, a token `usage` kept only when it carries counts. A parse error
/// names its position, never the content (which is the document's text).
fn parse_response(bytes: &[u8]) -> Result<OcrResponse, ProviderError> {
    let shape = |e: &serde_json::Error| {
        ProviderError::Translation(format!(
            "mistral ocr response does not have the OCR shape ({:?} error at line {} column {})",
            e.classify(),
            e.line(),
            e.column()
        ))
    };
    let mut map: Map<String, Value> = serde_json::from_slice(bytes).map_err(|e| shape(&e))?;
    let usage = map.remove("usage").and_then(|u| upstream_usage(&u));
    let mut response: OcrResponse =
        serde_json::from_value(Value::Object(map)).map_err(|e| shape(&e))?;
    response.usage = usage;
    Ok(response)
}

/// Token counts from an upstream `usage` object, when it has any (chat
/// names or the `input_tokens` / `output_tokens` spelling).
fn upstream_usage(usage: &Value) -> Option<OcrUsage> {
    let count = |names: [&str; 2]| {
        names
            .iter()
            .find_map(|n| usage.get(*n).and_then(Value::as_u64))
            .unwrap_or(0)
    };
    let prompt = count(["prompt_tokens", "input_tokens"]);
    let completion = count(["completion_tokens", "output_tokens"]);
    (prompt > 0 || completion > 0).then(|| OcrUsage {
        prompt_tokens: prompt,
        completion_tokens: completion,
        total_tokens: prompt.saturating_add(completion),
        pages: 0,
        estimated: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_response_without_usage_has_none_and_keeps_its_fields() {
        let body = json!({
            "model": "mistral-ocr-latest",
            "pages": [{ "index": 0, "markdown": "a", "images": [], "dimensions": null, "footer": "f" }],
            "usage_info": { "pages_processed": 1, "doc_size_bytes": null },
            "document_annotation": "{\"a\":1}"
        });
        let resp = parse_response(body.to_string().as_bytes()).unwrap();
        assert_eq!(resp.usage, None);
        assert_eq!(resp.pages[0].extra["footer"], "f");
        assert_eq!(resp.extra["document_annotation"], "{\"a\":1}");
        assert!(!resp.extra.contains_key("usage"));
    }

    #[test]
    fn token_usage_is_read_and_never_passed_through_twice() {
        let body = json!({
            "pages": [],
            "usage_info": { "pages_processed": 0 },
            "usage": { "prompt_tokens": 10, "completion_tokens": 4 }
        });
        let resp = parse_response(body.to_string().as_bytes()).unwrap();
        let usage = resp.usage.unwrap();
        assert_eq!((usage.prompt_tokens, usage.total_tokens), (10, 14));
        assert!(!resp.extra.contains_key("usage"));
        let empty = json!({ "pages": [], "usage": { "pages": 3 } });
        assert_eq!(
            parse_response(empty.to_string().as_bytes()).unwrap().usage,
            None
        );
    }

    #[test]
    fn a_success_without_pages_is_a_shape_error_not_an_empty_answer() {
        for body in [json!({}), json!({ "usage_info": { "pages_processed": 0 } })] {
            let err = parse_response(body.to_string().as_bytes()).unwrap_err();
            assert!(matches!(err, ProviderError::Translation(_)), "{err:?}");
        }
        // A result that is there but has no page stays an answer.
        let none = json!({ "pages": [], "usage_info": { "pages_processed": 0 } });
        assert!(parse_response(none.to_string().as_bytes())
            .unwrap()
            .pages
            .is_empty());
    }

    #[test]
    fn a_malformed_response_never_quotes_its_content() {
        let body = json!({ "pages": [{ "index": "SECRET PAGE TEXT", "markdown": "x" }] });
        let err = parse_response(body.to_string().as_bytes()).unwrap_err();
        assert!(matches!(err, ProviderError::Translation(_)));
        assert!(!err.to_string().contains("SECRET"), "{err}");
    }
}
