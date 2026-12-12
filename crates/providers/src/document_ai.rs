//! Google Document AI OCR (ADR 027, D8): kind `document_ai`, serving `ocr`
//! only.
//!
//! One call: `POST {host}/v1/{processor}:process` with
//! `{"rawDocument": {"content": <base64>, "mimeType": ...}, "fieldMask":
//! ...}`, the `data:` URI's base64 passed through without decoding, plus
//! `processOptions.individualPageSelector` (1-based) when the request names
//! `pages`. A model's `upstream_id` is the processor's resource name,
//! `projects/{p}/locations/{l}/processors/{x}`, optionally followed by
//! `/processorVersions/{v}`; its shape is checked when the registry is built.
//! The host is `https://{l}-documentai.googleapis.com` unless `base_url` is
//! set.
//!
//! Auth is the `vertex_ai` service account (inline JSON in `api_key`): a
//! cached OAuth token for the `cloud-platform` scope (see
//! [`crate::google::vertex::auth`]).
//!
//! Each page's text is cut out of `document.text` by its layout's text
//! segments (code point offsets, one pass, clamped; see
//! [`crate::ocr::cut_text`]). Proto3 JSON writes an index as a string or a
//! number and omits it when 0. Errors carry `{"error": {"code", "status",
//! "message"}}`: a 400 `INVALID_ARGUMENT` refuses the document (D15); any
//! other 400 (`FAILED_PRECONDITION`: a processor not enabled or not ready)
//! is an upstream error (502, not retried). The credentials, the document
//! and the text are never logged and never in an error.

use std::collections::BTreeSet;
use std::fmt;

use async_trait::async_trait;
use lumen_core::{
    OcrInputSupport, OcrPage, OcrProvider, OcrRequest, OcrResponse, OcrUsageInfo, ProviderError,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::google::vertex::auth::{ServiceAccountKey, TokenSource};
use crate::http::with_cancel;
use crate::key_check::KeyCheck;
use crate::mapping::classify_error;
use crate::ocr::{
    cut_text, document_code_refusal, exchange, ocr_upstream_call, shape_error, Refusal,
};

/// What Document AI returns: the text, and per page its number, size and
/// text segments (nothing else of the document is sent back).
pub const FIELD_MASK: &str = "text,pages.pageNumber,pages.dimension,pages.layout";

/// The most pages a request may select: Document AI's online processing
/// takes far fewer, so a larger selection is refused before any call
/// rather than sent as a huge list.
const MAX_SELECTED_PAGES: u64 = 1_000;

/// The Google error status that refuses the document (D15) on a 400.
const DOCUMENT_STATUS: &str = "INVALID_ARGUMENT";

/// The location of a processor resource name, or why it is not one:
/// `projects/{p}/locations/{l}/processors/{x}` with an optional
/// `/processorVersions/{v}`, every id made of letters, digits, `-`, `_` and
/// `.` (pretrained versions are dotted), the location of lower-case letters,
/// digits and `-` only (it names the host).
///
/// # Errors
/// A secret-free reason naming the expected shape.
pub fn processor_location(upstream_id: &str) -> Result<&str, String> {
    let segments: Vec<&str> = upstream_id.split('/').collect();
    let well_formed = matches!(segments.len(), 6 | 8)
        && segments[0] == "projects"
        && segments[2] == "locations"
        && segments[4] == "processors"
        && (segments.len() == 6 || segments[6] == "processorVersions")
        && segments
            .iter()
            .skip(1)
            .step_by(2)
            .all(|id| is_resource_id(id))
        // The location names the host: no dot, no upper case.
        && segments[3]
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    if well_formed {
        Ok(segments[3])
    } else {
        Err(
            "kind 'document_ai' needs the processor's resource name as the upstream_id: \
             projects/{project}/locations/{location}/processors/{processor}, optionally \
             followed by /processorVersions/{version}"
                .to_owned(),
        )
    }
}

/// Why a model cannot be served by the `document_ai` kind, if it cannot.
#[must_use]
pub fn model_problem(upstream_id: &str) -> Option<String> {
    processor_location(upstream_id).err()
}

fn is_resource_id(id: &str) -> bool {
    // `.` and `..` (or any run of dots alone) would change the URL path.
    !id.is_empty()
        && !id.bytes().all(|b| b == b'.')
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// Failure while building a [`DocumentAiProvider`] from configuration.
#[derive(Debug, thiserror::Error)]
pub enum DocumentAiConfigError {
    /// The service-account credentials JSON could not be parsed. The message
    /// never echoes the input, so key material cannot leak through it.
    #[error("Document AI provider '{name}' has invalid service-account credentials")]
    InvalidCredentials {
        /// The offending provider's name.
        name: String,
    },
}

/// A Google Document AI OCR provider.
pub struct DocumentAiProvider {
    client: reqwest::Client,
    provider_name: String,
    /// The host override, no trailing slash; `None` derives the regional
    /// host from the processor's location.
    base_url: Option<String>,
    /// `None` when no credentials were configured: the provider builds and
    /// every request fails with a provider-named upstream error.
    auth: Option<TokenSource>,
}

impl fmt::Debug for DocumentAiProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DocumentAiProvider")
            .field("provider_name", &self.provider_name)
            .field("base_url", &self.base_url)
            // TokenSource's own Debug redacts the private key.
            .field("auth", &self.auth)
            .finish_non_exhaustive()
    }
}

impl DocumentAiProvider {
    /// Construct a Document AI provider. `credentials_json` is the
    /// service-account key file contents (its `token_uri` is the OAuth
    /// endpoint, a mock in tests); `None` builds an unconfigured provider.
    /// `base_url` overrides the regional `https://{location}-documentai.googleapis.com`.
    ///
    /// # Errors
    /// [`DocumentAiConfigError::InvalidCredentials`] for unparseable
    /// credentials.
    pub fn new(
        client: reqwest::Client,
        provider_name: impl Into<String>,
        credentials_json: Option<&str>,
        base_url: Option<String>,
    ) -> Result<Self, DocumentAiConfigError> {
        let provider_name = provider_name.into();
        let auth = match credentials_json {
            None => None,
            Some(raw) => {
                let key = ServiceAccountKey::from_json(raw).map_err(|_| {
                    DocumentAiConfigError::InvalidCredentials {
                        name: provider_name.clone(),
                    }
                })?;
                Some(TokenSource::new(client.clone(), provider_name.clone(), key))
            }
        };
        Ok(Self {
            client,
            provider_name,
            base_url: base_url.map(|b| b.trim_end_matches('/').to_owned()),
            auth,
        })
    }

    /// Check the service account by minting a fresh OAuth token (no
    /// document processed, nothing billed).
    pub(crate) async fn check_key(&self, cancel: &CancellationToken) -> KeyCheck {
        match &self.auth {
            None => KeyCheck::missing_key("service-account credentials"),
            Some(auth) => auth.check(cancel).await,
        }
    }

    /// The `:process` URL of a processor.
    fn process_url(&self, processor: &str, location: &str) -> String {
        match &self.base_url {
            Some(base) => format!("{base}/v1/{processor}:process"),
            None => format!("https://{location}-documentai.googleapis.com/v1/{processor}:process"),
        }
    }

    async fn process(
        &self,
        req: &OcrRequest,
        cancel: &CancellationToken,
    ) -> Result<OcrResponse, ProviderError> {
        let provider = self.provider_name.as_str();
        let Some(inline) = req.inline() else {
            // The server refuses a remote URL before any call (D3).
            return Err(ProviderError::ImageUrlNotSupported {
                provider: provider.to_owned(),
            });
        };
        let location = processor_location(&req.model)
            .map_err(|_| ProviderError::Translation("document_ai processor name".to_owned()))?;
        let pages = match &req.pages {
            None => None,
            Some(selection) if selection.count() > MAX_SELECTED_PAGES => {
                return Err(ProviderError::UnsupportedInput {
                    provider: provider.to_owned(),
                    reason: format!(
                        "a selection of more than {MAX_SELECTED_PAGES} pages (Document AI \
                         processes far fewer per call)"
                    ),
                });
            }
            Some(selection) => {
                // Document AI numbers pages from 1; the last u32 index has
                // no such number.
                let pages = selection
                    .indexes()
                    .map(|i| i.checked_add(1))
                    .collect::<Option<Vec<u32>>>()
                    .ok_or_else(|| ProviderError::UnsupportedInput {
                        provider: provider.to_owned(),
                        reason: format!("a page index above {}", u32::MAX - 1),
                    })?;
                Some(pages)
            }
        };
        let Some(auth) = &self.auth else {
            tracing::warn!(
                provider,
                "no Document AI service-account credentials configured"
            );
            return Err(ProviderError::Upstream {
                provider: provider.to_owned(),
                status: 401,
                retryable: false,
                retry_after: None,
            });
        };
        // The token endpoint refuses a bad service account with a 400
        // (`invalid_grant`): that is the operator's credential, never the
        // client's document, so it must not reach the D15 mapping as a 400.
        let token = auth.token(cancel).await.map_err(|e| match e {
            ProviderError::Upstream {
                provider, status, ..
            } if (400..500).contains(&status) && status != 429 => ProviderError::Upstream {
                provider,
                status: 401,
                retryable: false,
                retry_after: None,
            },
            other => other,
        })?;
        // One copy of the document: into the JSON body.
        let body = ProcessRequest {
            raw_document: RawDocument {
                content: inline.base64,
                // Document AI matches the media type case-sensitively.
                mime_type: inline.media_type.to_ascii_lowercase(),
            },
            field_mask: FIELD_MASK,
            process_options: pages.map(|pages| ProcessOptions {
                individual_page_selector: PageSelector { pages },
            }),
        };
        let builder = self
            .client
            .post(self.process_url(&req.model, location))
            .bearer_auth(token)
            .json(&body);
        let answer = exchange(builder, provider)
            .await?
            .map_err(|refusal| classify(provider, &refusal))?;
        let parsed: ProcessResponse =
            serde_json::from_slice(&answer.body).map_err(|e| shape_error("document_ai", &e))?;
        build_response(inline.decoded_len(), parsed.document)
    }
}

#[async_trait]
impl OcrProvider for DocumentAiProvider {
    async fn ocr(
        &self,
        req: OcrRequest,
        cancel: CancellationToken,
    ) -> Result<OcrResponse, ProviderError> {
        ocr_upstream_call(with_cancel(&cancel, self.process(&req, &cancel))).await
    }

    fn ocr_provider_name(&self) -> &str {
        &self.provider_name
    }

    fn ocr_input(&self) -> OcrInputSupport {
        OcrInputSupport::new(true, false)
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ProcessRequest<'a> {
    raw_document: RawDocument<'a>,
    field_mask: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    process_options: Option<ProcessOptions>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RawDocument<'a> {
    content: &'a str,
    mime_type: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ProcessOptions {
    individual_page_selector: PageSelector,
}

#[derive(Serialize)]
struct PageSelector {
    pages: Vec<u32>,
}

/// The answer: `document` is required (a success without it is a shape
/// error, never an empty page).
#[derive(Deserialize)]
struct ProcessResponse {
    document: Document,
}

#[derive(Deserialize, Default)]
struct Document {
    #[serde(default)]
    text: String,
    #[serde(default)]
    pages: Vec<Page>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Page {
    #[serde(default, rename = "pageNumber")]
    number: Option<u32>,
    #[serde(default)]
    dimension: Option<Dimension>,
    #[serde(default)]
    layout: Option<Layout>,
}

#[derive(Deserialize)]
struct Dimension {
    #[serde(default)]
    width: Option<f64>,
    #[serde(default)]
    height: Option<f64>,
    #[serde(default)]
    unit: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Layout {
    #[serde(default)]
    text_anchor: Option<TextAnchor>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TextAnchor {
    #[serde(default)]
    text_segments: Vec<TextSegment>,
}

/// Proto3 JSON writes an `int64` as a string (or a number) and omits a 0.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TextSegment {
    #[serde(default)]
    start_index: Option<Value>,
    #[serde(default)]
    end_index: Option<Value>,
}

/// A proto3 `int64` index: missing is 0, a string or a non-negative number.
fn proto_index(value: Option<&Value>) -> Result<u64, ProviderError> {
    let parsed = match value {
        None | Some(Value::Null) => Some(0),
        Some(Value::Number(n)) => n.as_u64(),
        Some(Value::String(s)) => s.parse().ok(),
        Some(_) => None,
    };
    parsed.ok_or_else(|| {
        ProviderError::Translation("document_ai response: a text index is not a number".to_owned())
    })
}

/// Classify a Document AI error: a 400 `INVALID_ARGUMENT` is the client's
/// document (D15). Any other 400 (`FAILED_PRECONDITION`, a processor that
/// is not enabled or not ready, or no status at all) is the operator's setup:
/// an upstream error, not retried, so it never reaches the generic 400
/// refusal. Everything else by status.
fn classify(provider: &str, refusal: &Refusal) -> ProviderError {
    // Logs the upstream message, cut at URLs, as for every provider.
    let by_status = classify_error(provider, refusal.status, refusal.retry_after, &refusal.body);
    if refusal.status != 400 {
        return by_status;
    }
    let status = serde_json::from_slice::<Value>(&refusal.body)
        .ok()
        .and_then(|v| {
            v.pointer("/error/status")
                .and_then(Value::as_str)
                .map(str::to_owned)
        });
    match status {
        Some(status) if status == DOCUMENT_STATUS => document_code_refusal(provider, &status),
        _ => ProviderError::Upstream {
            provider: provider.to_owned(),
            status: 502,
            retryable: false,
            retry_after: None,
        },
    }
}

/// The gateway's response: one page per Document AI page (`index =
/// pageNumber - 1`), its text cut out of `document.text`; a document with
/// text and no page is one page with the whole text, and one with neither
/// is a shape error.
fn build_response(doc_size: u64, document: Document) -> Result<OcrResponse, ProviderError> {
    if document.pages.is_empty() && document.text.is_empty() {
        // Neither text nor a page: no result, not a blank page (a blank
        // page is reported as a page).
        return Err(ProviderError::Translation(
            "document_ai response has a document with neither text nor pages".to_owned(),
        ));
    }
    let mut spans = Vec::with_capacity(document.pages.len());
    for page in &document.pages {
        let segments = page
            .layout
            .as_ref()
            .and_then(|l| l.text_anchor.as_ref())
            .map_or(&[][..], |a| a.text_segments.as_slice());
        let mut ranges = Vec::with_capacity(segments.len());
        for segment in segments {
            ranges.push((
                proto_index(segment.start_index.as_ref())?,
                proto_index(segment.end_index.as_ref())?,
            ));
        }
        spans.push(ranges);
    }
    let texts = cut_text("document_ai", &document.text, &spans)?;
    let mut seen = BTreeSet::new();
    let mut pages: Vec<OcrPage> = Vec::with_capacity(document.pages.len());
    for (position, (page, markdown)) in document.pages.into_iter().zip(texts).enumerate() {
        let number = page
            .number
            .filter(|&n| n > 0)
            .unwrap_or_else(|| u32::try_from(position + 1).unwrap_or(u32::MAX));
        if !seen.insert(number) {
            continue;
        }
        let mut out = OcrPage::new(number - 1, markdown);
        out.dimensions = page.dimension.and_then(|d| match (d.width, d.height) {
            (Some(width), Some(height)) => {
                Some(json!({ "width": width, "height": height, "unit": d.unit }))
            }
            _ => None,
        });
        pages.push(out);
    }
    if pages.is_empty() {
        pages.push(OcrPage::new(0, document.text));
    }
    let pages_processed = u64::try_from(pages.len()).unwrap_or(u64::MAX);
    Ok(OcrResponse {
        // Document AI names no model in its answer: the gateway fills in the
        // id of the model that served (ADR 027).
        model: String::new(),
        pages,
        usage_info: OcrUsageInfo {
            pages_processed,
            doc_size_bytes: Some(doc_size),
            extra: serde_json::Map::new(),
        },
        usage: None,
        extra: serde_json::Map::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn processor_names_are_checked() {
        assert_eq!(
            processor_location("projects/p-1/locations/eu/processors/abc123"),
            Ok("eu")
        );
        assert_eq!(
            processor_location(
                "projects/p/locations/us/processors/abc/processorVersions/pretrained-ocr-v2.0-2023-06-02"
            ),
            Ok("us")
        );
        assert_eq!(
            processor_location("projects/p/locations/us/processors/abc/processorVersions/v1_2"),
            Ok("us")
        );
        for bad in [
            "ocr",
            "projects/p/locations/us/processors",
            "projects/p/locations/us/processors/",
            "projects/p/locations/us/processors/x/versions/v",
            "projects/p/locations/us/processors/x/processorVersions",
            "projects/p/locations/us.evil.com/processors/x",
            "projects/p/locations/EU/processors/x",
            "projects/p q/locations/us/processors/x",
            "projects/p/locations//processors/x",
            "/projects/p/locations/us/processors/x",
            // A segment of dots alone would walk the URL path.
            "projects/../locations/us/processors/x",
            "projects/p/locations/us/processors/.",
            "projects/p/locations/us/processors/x/processorVersions/...",
        ] {
            assert!(model_problem(bad).is_some(), "{bad}");
        }
    }

    #[test]
    fn proto_indexes_are_strings_numbers_or_missing() {
        assert_eq!(proto_index(None).unwrap(), 0);
        assert_eq!(proto_index(Some(&json!("42"))).unwrap(), 42);
        assert_eq!(proto_index(Some(&json!(7))).unwrap(), 7);
        assert!(proto_index(Some(&json!(-1))).is_err());
        assert!(proto_index(Some(&json!("x"))).is_err());
        assert!(proto_index(Some(&json!([1]))).is_err());
    }

    #[test]
    fn the_url_is_regional_unless_overridden() {
        let p = DocumentAiProvider::new(reqwest::Client::new(), "d", None, None).unwrap();
        assert_eq!(
            p.process_url("projects/p/locations/eu/processors/x", "eu"),
            "https://eu-documentai.googleapis.com/v1/projects/p/locations/eu/processors/x:process"
        );
        let p = DocumentAiProvider::new(
            reqwest::Client::new(),
            "d",
            None,
            Some("http://127.0.0.1:9/".to_owned()),
        )
        .unwrap();
        assert_eq!(
            p.process_url("projects/p/locations/eu/processors/x", "eu"),
            "http://127.0.0.1:9/v1/projects/p/locations/eu/processors/x:process"
        );
    }

    #[test]
    fn garbage_credentials_are_a_build_error_that_echoes_nothing() {
        let err = DocumentAiProvider::new(
            reqwest::Client::new(),
            "d",
            Some("{\"private_key\": \"SECRET-PEM\""),
            None,
        )
        .unwrap_err();
        let text = err.to_string();
        assert!(
            text.contains("'d'") && !text.contains("SECRET-PEM"),
            "{text}"
        );
    }
}
