//! Azure AI Document Intelligence OCR (ADR 027, D8): kind
//! `azure_document_intelligence`, serving `ocr` only.
//!
//! One OCR call is a submit and a poll loop:
//!
//! 1. `POST {endpoint}/documentintelligence/documentModels/{model}:analyze`
//!    `?api-version={v}&stringIndexType=unicodeCodePoint`, plus `&pages=`
//!    (the request's pages as Azure's 1-based ranges) and, for the model id
//!    `prebuilt-layout`, `&outputContentFormat=markdown`. The body is
//!    `{"base64Source": ...}` (the `data:` URI's base64, passed through
//!    without decoding) or `{"urlSource": ...}` (Azure fetches a remote URL
//!    itself, D3). The key goes in `Ocp-Apim-Subscription-Key`. Azure answers
//!    `202` with an `Operation-Location`.
//! 2. `GET {Operation-Location}` with the key until the status is
//!    `succeeded`, `failed` or `canceled`, waiting `Retry-After` seconds
//!    between polls (2 s without one, clamped to 1 to 10 s). The key is sent
//!    there only when the `Operation-Location` has the endpoint's scheme,
//!    host and port, so `base_url` must be the resource's own endpoint (a
//!    proxy in front that answers with another origin fails closed). A poll
//!    that fails for a passing reason (429, 5xx, a transport error) is
//!    polled again after its `Retry-After` (same clamp); any other error
//!    ends the call, and so does a `succeeded` status with no result (no
//!    `analyzeResult`, or one with no `content` or no page). The
//!    loop has no deadline of its own: the attempt timeout or the client's
//!    cancellation drops it, sleep included.
//!
//! The result's `content` (plain text, or Markdown for `prebuilt-layout`) is
//! cut into pages by each page's `spans`, in code points (hence
//! `stringIndexType=unicodeCodePoint`). The Mistral-only request fields are
//! dropped (D5). An HTTP 400, 413, 415 or 422 refuses the document (D15,
//! through [`ocr_upstream_call`]); a `failed` analysis whose error code (or
//! inner code) names the content is the same client fault. The key, the
//! document and the text are never logged and never in an error.

use std::fmt;
use std::time::Duration;

use async_trait::async_trait;
use lumen_core::{
    OcrInputSupport, OcrPage, OcrProvider, OcrRequest, OcrResponse, OcrUsageInfo, PageSelection,
    ProviderError,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::azure::percent_encode;
use crate::http::with_cancel;
use crate::mapping::{classify_error, parse_retry_after};
use crate::ocr::{
    cut_text, document_code_refusal, exchange, ocr_upstream_call, safe_code, shape_error, Answer,
};

/// The Document Intelligence REST API version used when the provider sets
/// no `api_version`.
pub const DEFAULT_API_VERSION: &str = "2024-11-30";

/// The header carrying the resource key.
pub const API_KEY_HEADER: &str = "Ocp-Apim-Subscription-Key";

/// The model id whose content is asked for as Markdown.
const LAYOUT_MODEL: &str = "prebuilt-layout";

/// Wait between polls when Azure gives no `Retry-After`.
const DEFAULT_POLL_DELAY: Duration = Duration::from_secs(2);
/// Shortest wait between polls, whatever `Retry-After` says.
const MIN_POLL_DELAY: Duration = Duration::from_secs(1);
/// Longest wait between polls, whatever `Retry-After` says.
const MAX_POLL_DELAY: Duration = Duration::from_secs(10);

/// How deep a failed analysis' `innererror` chain is read.
const MAX_INNER_ERRORS: usize = 8;

/// An Azure AI Document Intelligence OCR provider.
pub struct AzureDocumentIntelligenceProvider {
    client: reqwest::Client,
    provider_name: String,
    /// The resource endpoint, no trailing slash.
    endpoint: String,
    /// The endpoint parsed, for the `Operation-Location` origin check;
    /// `None` when it does not parse (no poll is ever sent then).
    origin: Option<reqwest::Url>,
    api_version: String,
    /// The resource key. Redacted from `Debug`, never logged.
    api_key: Option<String>,
}

impl fmt::Debug for AzureDocumentIntelligenceProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AzureDocumentIntelligenceProvider")
            .field("provider_name", &self.provider_name)
            .field("endpoint", &self.endpoint)
            .field("api_version", &self.api_version)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .finish_non_exhaustive()
    }
}

impl AzureDocumentIntelligenceProvider {
    /// A provider for the resource `endpoint` (for example
    /// `https://myres.cognitiveservices.azure.com`), with `api_version`
    /// (default [`DEFAULT_API_VERSION`]) and the resource key.
    #[must_use]
    pub fn new(
        client: reqwest::Client,
        provider_name: impl Into<String>,
        endpoint: &str,
        api_version: Option<String>,
        api_key: Option<String>,
    ) -> Self {
        let endpoint = endpoint.trim_end_matches('/').to_owned();
        Self {
            client,
            provider_name: provider_name.into(),
            origin: reqwest::Url::parse(&endpoint).ok(),
            endpoint,
            api_version: api_version.unwrap_or_else(|| DEFAULT_API_VERSION.to_owned()),
            api_key,
        }
    }

    /// The `:analyze` URL for `model` and the request's pages.
    fn analyze_url(&self, model: &str, pages: Option<&PageSelection>) -> String {
        let mut url = format!(
            "{}/documentintelligence/documentModels/{}:analyze?api-version={}\
             &stringIndexType=unicodeCodePoint",
            self.endpoint,
            percent_encode(model),
            percent_encode(&self.api_version),
        );
        if let Some(pages) = pages {
            url.push_str("&pages=");
            url.push_str(&azure_pages(pages));
        }
        if model == LAYOUT_MODEL {
            url.push_str("&outputContentFormat=markdown");
        }
        url
    }

    /// Whether `location` has the endpoint's scheme, host and port, so the
    /// key may be sent there.
    fn same_origin(&self, location: &str) -> bool {
        let (Some(origin), Ok(url)) = (&self.origin, reqwest::Url::parse(location)) else {
            return false;
        };
        url.scheme() == origin.scheme()
            && url.host_str() == origin.host_str()
            && url.port_or_known_default() == origin.port_or_known_default()
    }

    /// A request carrying the key.
    fn keyed(&self, builder: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match &self.api_key {
            Some(key) => builder.header(API_KEY_HEADER, key),
            None => builder,
        }
    }

    /// A malformed answer from Azure (no or foreign `Operation-Location`, an
    /// unknown status): an upstream error naming the provider, not retried.
    fn bad_answer(&self, why: &'static str) -> ProviderError {
        tracing::warn!(provider = %self.provider_name, why, "unusable Azure Document Intelligence answer");
        ProviderError::Upstream {
            provider: self.provider_name.clone(),
            status: 502,
            retryable: false,
            retry_after: None,
        }
    }

    /// Submit, then poll until the analysis ends.
    async fn analyze(&self, req: &OcrRequest) -> Result<OcrResponse, ProviderError> {
        let provider = self.provider_name.as_str();
        let source = req.source().ok_or_else(|| {
            ProviderError::Translation("the OCR document has no source".to_owned())
        })?;
        let body = match source.inline() {
            Some(inline) => Source::Base64 {
                base64: inline.base64,
            },
            None if source.is_remote() => Source::Url { url: source.url },
            None => {
                return Err(ProviderError::UnsupportedInput {
                    provider: provider.to_owned(),
                    reason: "a document that is neither a base64 data: URI nor an http(s) URL"
                        .to_owned(),
                })
            }
        };
        let url = self.analyze_url(&req.model, req.pages.as_ref());
        let submitted = self
            .send(self.keyed(self.client.post(&url).json(&body)))
            .await?;
        let location = submitted
            .headers
            .get("operation-location")
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| self.bad_answer("no Operation-Location on the analyze answer"))?
            .to_owned();
        if !self.same_origin(&location) {
            // Never send the key to a host other than the configured one.
            return Err(self.bad_answer("Operation-Location is not on the configured endpoint"));
        }
        let mut wait = poll_delay(&submitted.headers);
        loop {
            tokio::time::sleep(wait).await;
            let answer = match self.send(self.keyed(self.client.get(&location))).await {
                Ok(answer) => answer,
                // A poll that failed for a passing reason (429, 5xx, a
                // transport error) is asked again: the analysis goes on at
                // Azure, and starting over would bill it twice.
                Err(e) if e.is_retryable() => {
                    wait = clamp_poll_delay(e.retry_after());
                    continue;
                }
                Err(e) => return Err(e),
            };
            let operation: Operation = serde_json::from_slice(&answer.body)
                .map_err(|e| shape_error("azure document intelligence", &e))?;
            match operation.status.as_str() {
                "notStarted" | "running" => wait = poll_delay(&answer.headers),
                "succeeded" => {
                    // A result with no page (no `analyzeResult`, an empty
                    // one, or no `content`) is a malformed answer, never one
                    // blank page that is counted and billed.
                    let result = operation
                        .analyze_result
                        .filter(AnalyzeResult::has_pages)
                        .ok_or_else(|| self.bad_answer("a succeeded analysis with no result"))?;
                    return build_response(req, result);
                }
                "failed" => return Err(self.failed(operation.error.as_ref())),
                "canceled" => return Err(self.bad_answer("the analysis was canceled")),
                _ => return Err(self.bad_answer("unknown analysis status")),
            }
        }
    }

    /// Send one request: the answer on a 2xx, the classified error otherwise.
    async fn send(&self, builder: reqwest::RequestBuilder) -> Result<Answer, ProviderError> {
        exchange(builder, &self.provider_name)
            .await?
            .map_err(|r| classify_error(&self.provider_name, r.status, r.retry_after, &r.body))
    }

    /// A `failed` analysis: the document refusal when a code of the error
    /// chain names the content, else an upstream error. The codes (never the
    /// message) are logged.
    fn failed(&self, error: Option<&AzureError>) -> ProviderError {
        let mut codes = Vec::new();
        let mut next = error;
        while let Some(error) = next {
            if codes.len() >= MAX_INNER_ERRORS {
                break;
            }
            if let Some(code) = error.code.as_deref() {
                codes.push(code);
            }
            next = error.innererror.as_deref();
        }
        if let Some(code) = codes.iter().find(|c| is_content_code(c)) {
            return document_code_refusal(&self.provider_name, code);
        }
        let codes: Vec<&str> = codes.iter().map(|c| safe_code(c)).collect();
        tracing::warn!(
            provider = %self.provider_name,
            upstream_error_codes = ?codes,
            "Azure Document Intelligence analysis failed"
        );
        let internal = codes.first().is_some_and(|c| {
            matches!(*c, "InternalServerError" | "ServiceUnavailable" | "Timeout")
        });
        ProviderError::Upstream {
            provider: self.provider_name.clone(),
            status: 502,
            retryable: internal,
            retry_after: None,
        }
    }
}

#[async_trait]
impl OcrProvider for AzureDocumentIntelligenceProvider {
    async fn ocr(
        &self,
        req: OcrRequest,
        cancel: CancellationToken,
    ) -> Result<OcrResponse, ProviderError> {
        // The whole submit and poll loop races the cancellation: a cancelled
        // call drops the in-flight request or the sleep at once.
        ocr_upstream_call(with_cancel(&cancel, self.analyze(&req))).await
    }

    fn ocr_provider_name(&self) -> &str {
        &self.provider_name
    }

    fn ocr_input(&self) -> OcrInputSupport {
        OcrInputSupport::new(true, true)
    }
}

/// The analyze body: the base64 or the URL, borrowed from the request (one
/// copy, into the JSON body).
#[derive(Serialize)]
#[serde(untagged)]
enum Source<'a> {
    Base64 {
        #[serde(rename = "base64Source")]
        base64: &'a str,
    },
    Url {
        #[serde(rename = "urlSource")]
        url: &'a str,
    },
}

/// The poll answer.
#[derive(Deserialize)]
struct Operation {
    status: String,
    #[serde(default)]
    error: Option<AzureError>,
    #[serde(default, rename = "analyzeResult")]
    analyze_result: Option<AnalyzeResult>,
}

/// An error of a failed analysis: only the codes are read (the message can
/// quote the document).
#[derive(Deserialize)]
struct AzureError {
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    innererror: Option<Box<AzureError>>,
}

/// A succeeded analysis' result. `content` and `pages` are optional here so
/// that a result missing either reads as no result
/// ([`has_pages`](Self::has_pages)) rather than as a parse error.
#[derive(Deserialize, Default)]
struct AnalyzeResult {
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    pages: Vec<AzurePage>,
}

impl AnalyzeResult {
    /// Whether the result is really there: its `content` (empty for a blank
    /// document) and at least one page.
    fn has_pages(&self) -> bool {
        self.content.is_some() && !self.pages.is_empty()
    }
}

#[derive(Deserialize)]
struct AzurePage {
    #[serde(rename = "pageNumber")]
    page_number: u32,
    #[serde(default)]
    spans: Vec<Span>,
    #[serde(default)]
    width: Option<f64>,
    #[serde(default)]
    height: Option<f64>,
    #[serde(default)]
    unit: Option<String>,
}

#[derive(Deserialize)]
struct Span {
    offset: u64,
    length: u64,
}

/// The request's 0-based pages as Azure's 1-based ranges (`1-3,5`).
fn azure_pages(pages: &PageSelection) -> String {
    pages
        .ranges()
        .iter()
        .map(|&(start, end)| {
            let (start, end) = (u64::from(start) + 1, u64::from(end) + 1);
            if start == end {
                start.to_string()
            } else {
                format!("{start}-{end}")
            }
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// The wait before the next poll: `Retry-After` seconds, else 2 s, clamped
/// to 1 to 10 s.
fn poll_delay(headers: &reqwest::header::HeaderMap) -> Duration {
    clamp_poll_delay(parse_retry_after(headers))
}

/// The wait before the next poll: `retry_after` when the answer gave one,
/// else 2 s, clamped to 1 to 10 s.
fn clamp_poll_delay(retry_after: Option<Duration>) -> Duration {
    retry_after
        .unwrap_or(DEFAULT_POLL_DELAY)
        .clamp(MIN_POLL_DELAY, MAX_POLL_DELAY)
}

/// Whether an Azure error code names the document's content (or a source
/// Azure could not read).
fn is_content_code(code: &str) -> bool {
    code.starts_with("InvalidContent")
        || code.starts_with("ContentSource")
        || code == "UnsupportedContent"
}

/// The gateway's response from a succeeded analysis.
///
/// # Errors
/// A shape error when the pages' spans overlap past [`cut_text`]'s bound.
fn build_response(req: &OcrRequest, result: AnalyzeResult) -> Result<OcrResponse, ProviderError> {
    let spans: Vec<Vec<(u64, u64)>> = result
        .pages
        .iter()
        .map(|page| {
            page.spans
                .iter()
                .map(|s| (s.offset, s.offset.saturating_add(s.length)))
                .collect()
        })
        .collect();
    let texts = cut_text(
        "azure document intelligence",
        result.content.as_deref().unwrap_or_default(),
        &spans,
    )?;
    let pages: Vec<OcrPage> = result
        .pages
        .into_iter()
        .zip(texts)
        .map(|(page, markdown)| {
            let mut out = OcrPage::new(page.page_number.saturating_sub(1), markdown);
            out.dimensions = match (page.width, page.height) {
                (Some(width), Some(height)) => {
                    Some(json!({ "width": width, "height": height, "unit": page.unit }))
                }
                _ => None,
            };
            out
        })
        .collect();
    let pages_processed = u64::try_from(pages.len()).unwrap_or(u64::MAX);
    Ok(OcrResponse {
        // Azure names no model in its answer: the gateway fills in the id
        // of the model that served (ADR 027).
        model: String::new(),
        pages,
        usage_info: OcrUsageInfo {
            pages_processed,
            doc_size_bytes: req.inline().map(|inline| inline.decoded_len()),
            extra: serde_json::Map::new(),
        },
        usage: None,
        extra: serde_json::Map::<String, Value>::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::{HeaderMap, HeaderValue, RETRY_AFTER};

    fn retry_after(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, HeaderValue::from_str(value).unwrap());
        headers
    }

    #[test]
    fn retry_after_is_honoured_and_clamped() {
        assert_eq!(poll_delay(&HeaderMap::new()), Duration::from_secs(2));
        assert_eq!(poll_delay(&retry_after("0")), Duration::from_secs(1));
        assert_eq!(poll_delay(&retry_after("3")), Duration::from_secs(3));
        assert_eq!(poll_delay(&retry_after("60")), Duration::from_secs(10));
        assert_eq!(poll_delay(&retry_after("soon")), Duration::from_secs(2));
    }

    #[test]
    fn pages_become_one_based_ranges() {
        let pages = PageSelection::parse(json!("0-2,4")).unwrap();
        assert_eq!(azure_pages(&pages), "1-3,5");
        let pages = PageSelection::from_indexes(&[7]).unwrap();
        assert_eq!(azure_pages(&pages), "8");
    }

    #[test]
    fn only_a_same_origin_location_is_polled() {
        let p = AzureDocumentIntelligenceProvider::new(
            reqwest::Client::new(),
            "adi",
            "https://res.cognitiveservices.azure.com/",
            None,
            Some("sk-test-xxx".to_owned()),
        );
        assert!(p.same_origin(
            "https://res.cognitiveservices.azure.com/documentintelligence/x?api-version=1"
        ));
        assert!(p.same_origin("https://RES.cognitiveservices.azure.com:443/x"));
        for other in [
            "http://res.cognitiveservices.azure.com/x",
            "https://res.cognitiveservices.azure.com:8443/x",
            "https://evil.example.com/x",
            "https://res.cognitiveservices.azure.com.evil.example.com/x",
            "/relative/path",
        ] {
            assert!(!p.same_origin(other), "{other}");
        }
        let dbg = format!("{p:?}");
        assert!(!dbg.contains("sk-test-xxx"), "{dbg}");
    }

    #[test]
    fn content_codes_are_recognised() {
        for code in [
            "InvalidContent",
            "InvalidContentLength",
            "InvalidContentDimensions",
            "UnsupportedContent",
            "ContentSourceNotAccessible",
        ] {
            assert!(is_content_code(code), "{code}");
        }
        for code in ["InternalServerError", "InvalidRequest", "Unauthorized"] {
            assert!(!is_content_code(code), "{code}");
        }
    }
}
