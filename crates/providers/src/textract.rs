//! AWS Textract OCR (ADR 027, D8): kind `textract`, serving `ocr` only.
//!
//! One call: `POST {endpoint}/` with `Content-Type:
//! application/x-amz-json-1.1`, `X-Amz-Target: Textract.DetectDocumentText`
//! and the body `{"Document": {"Bytes": ...}}`, the `data:` URI's base64
//! passed through without decoding. The request is SigV4-signed for the
//! service `textract` with the Bedrock credentials format (the standard AWS
//! environment variables, re-read per request, the secret overridable by
//! `api_key_env`); the endpoint is `https://textract.{region}.amazonaws.com`
//! unless `base_url` is set, and the region comes from that host or from
//! `AWS_REGION` / `AWS_DEFAULT_REGION`.
//!
//! `DetectDocumentText` takes one image or a one-page PDF of at most 10 MB,
//! inline only: the gateway checks neither (Textract refuses), and the
//! request's `pages` and the Mistral-only fields are dropped (D5). A model's
//! `upstream_id` is [`DETECT_DOCUMENT_TEXT`], the only operation served (the
//! name keeps room for `analyze-document`).
//!
//! The answer's `LINE` blocks of each page, in the order returned, joined
//! with a newline, are that page's text (D4). AWS names its error class in
//! the body's `__type` (and `x-amzn-ErrorType`), mostly on an HTTP 400, so
//! errors are classified by that class first: a refused document is the
//! client's fault (D15), an auth or throttling 400 keeps its class. The
//! credentials, the document and the text are never logged and never in an
//! error.

use std::collections::BTreeMap;
use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use lumen_core::{
    OcrInputSupport, OcrPage, OcrProvider, OcrRequest, OcrResponse, OcrUsageInfo, ProviderError,
};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::aws::sigv4::{sign, RequestParts};
use crate::aws::{region_after_label, region_from_env, CredentialSource, Credentials};
use crate::http::with_cancel;
use crate::key_check::KeyCheck;

use crate::ocr::{
    classify_payload_error, document_code_refusal, exchange, ocr_upstream_call, safe_code,
    shape_error, Refusal,
};

/// The one `upstream_id` a `textract` model may have: the
/// `DetectDocumentText` operation.
pub const DETECT_DOCUMENT_TEXT: &str = "detect-document-text";

/// The SigV4 signing service.
const SERVICE: &str = "textract";
/// The AWS JSON protocol content type.
const CONTENT_TYPE: &str = "application/x-amz-json-1.1";
/// The operation header value.
const TARGET: &str = "Textract.DetectDocumentText";

/// AWS error classes that refuse the document (D15).
const DOCUMENT_ERRORS: &[&str] = &[
    "UnsupportedDocumentException",
    "BadDocumentException",
    "DocumentTooLargeException",
    "InvalidParameterException",
];
/// AWS error classes of rejected credentials.
const AUTH_ERRORS: &[&str] = &[
    "UnrecognizedClientException",
    "InvalidSignatureException",
    "ExpiredTokenException",
    "IncompleteSignature",
    "MissingAuthenticationTokenException",
];
/// AWS error classes of a rate limit.
const THROTTLE_ERRORS: &[&str] = &[
    "ProvisionedThroughputExceededException",
    "ThrottlingException",
    "LimitExceededException",
];

/// Why a model cannot be served by the `textract` kind, if it cannot.
#[must_use]
pub fn model_problem(upstream_id: &str) -> Option<String> {
    (upstream_id != DETECT_DOCUMENT_TEXT).then(|| {
        format!(
            "kind 'textract' serves the upstream_id \"{DETECT_DOCUMENT_TEXT}\" only \
             (Textract's DetectDocumentText)"
        )
    })
}

/// The signing region: from a `textract.{region}` (or `textract-fips.`)
/// `base_url` host, else from `AWS_REGION` / `AWS_DEFAULT_REGION`. `None`
/// fails the build (a guessed region would only 403).
#[must_use]
pub fn resolve_region(base_url: Option<&str>) -> Option<String> {
    region_after_label(base_url, &["textract", "textract-fips"]).or_else(region_from_env)
}

/// An AWS Textract OCR provider.
pub struct TextractProvider {
    client: reqwest::Client,
    provider_name: String,
    region: String,
    /// The endpoint, no trailing slash.
    endpoint: String,
    credentials: CredentialSource,
}

impl fmt::Debug for TextractProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TextractProvider")
            .field("provider_name", &self.provider_name)
            .field("region", &self.region)
            .field("endpoint", &self.endpoint)
            // Redacts every secret.
            .field("credentials", &self.credentials)
            .finish_non_exhaustive()
    }
}

impl TextractProvider {
    /// A provider with FIXED credentials (`None` fails every request with a
    /// clear error), signing for `region`; `base_url` overrides the
    /// regional endpoint.
    #[must_use]
    pub fn new(
        client: reqwest::Client,
        provider_name: impl Into<String>,
        region: impl Into<String>,
        base_url: Option<String>,
        credentials: Option<Credentials>,
    ) -> Self {
        let source = credentials.map_or(CredentialSource::Missing, CredentialSource::Static);
        Self::build(client, provider_name, region, base_url, source)
    }

    /// A provider whose credentials are re-read from the standard AWS
    /// environment variables on every request; `secret_override` (from
    /// `api_key_env`) replaces only the secret access key.
    #[must_use]
    pub fn new_with_env_credentials(
        client: reqwest::Client,
        provider_name: impl Into<String>,
        region: impl Into<String>,
        base_url: Option<String>,
        secret_override: Option<String>,
    ) -> Self {
        Self::build(
            client,
            provider_name,
            region,
            base_url,
            CredentialSource::Env { secret_override },
        )
    }

    fn build(
        client: reqwest::Client,
        provider_name: impl Into<String>,
        region: impl Into<String>,
        base_url: Option<String>,
        credentials: CredentialSource,
    ) -> Self {
        let region = region.into();
        let endpoint = base_url
            .unwrap_or_else(|| format!("https://textract.{region}.amazonaws.com"))
            .trim_end_matches('/')
            .to_owned();
        Self {
            client,
            provider_name: provider_name.into(),
            region,
            endpoint,
            credentials,
        }
    }

    /// The bare `Host` value and the wire path of the endpoint (`/` for a
    /// bare host).
    fn host_and_path(&self) -> (&str, String) {
        let rest = self
            .endpoint
            .split_once("://")
            .map_or(self.endpoint.as_str(), |(_, rest)| rest);
        match rest.split_once('/') {
            Some((host, path)) => (host, format!("/{path}/")),
            None => (rest, "/".to_owned()),
        }
    }

    /// Without credentials there is nothing to check; with them, no free
    /// Textract endpoint can tell (only a real request can).
    pub(crate) fn check_key(&self) -> KeyCheck {
        match self.credentials.resolve(&self.provider_name) {
            Err(_) => KeyCheck::missing_key("AWS credentials"),
            Ok(_) => KeyCheck::without_request(
                None,
                "no free Textract endpoint checks AWS credentials; only a real request \
                 can verify them",
            ),
        }
    }

    /// Sign and send `DetectDocumentText` for the request's inline document.
    async fn detect(&self, req: &OcrRequest) -> Result<OcrResponse, ProviderError> {
        let provider = self.provider_name.as_str();
        let Some(inline) = req.inline() else {
            // The server refuses a remote URL before any call (D3); this
            // covers a caller that does not.
            return Err(ProviderError::ImageUrlNotSupported {
                provider: provider.to_owned(),
            });
        };
        let creds = self.credentials.resolve(provider)?;
        // One copy of the document: into the JSON body that is signed and
        // sent.
        let body = serde_json::to_vec(&DetectRequest {
            document: DocumentBytes {
                bytes: inline.base64,
            },
        })
        .map_err(|e| ProviderError::Translation(format!("textract request: {e}")))?;
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let (host, path) = self.host_and_path();
        let signed = sign(
            &creds.signing_params(SERVICE, &self.region),
            &RequestParts {
                method: "POST",
                host,
                wire_path: &path,
                content_type: CONTENT_TYPE,
                extra_headers: &[("x-amz-target", TARGET)],
                body: &body,
                timestamp,
            },
        );
        // The endpoint has no trailing slash and `path` is its path plus one.
        let url = format!("{}/", self.endpoint);
        let mut builder = self
            .client
            .post(url)
            .header("content-type", CONTENT_TYPE)
            .header("x-amz-target", TARGET)
            .header("x-amz-date", &signed.amz_date)
            .header("x-amz-content-sha256", &signed.content_sha256)
            .header("authorization", &signed.authorization)
            .body(body);
        if let Some(token) = &signed.security_token {
            builder = builder.header("x-amz-security-token", token);
        }
        let answer = exchange(builder, provider)
            .await?
            .map_err(|refusal| classify(provider, &refusal))?;
        let parsed: DetectResponse =
            serde_json::from_slice(&answer.body).map_err(|e| shape_error("textract", &e))?;
        build_response(inline.decoded_len(), parsed)
    }
}

#[async_trait]
impl OcrProvider for TextractProvider {
    async fn ocr(
        &self,
        req: OcrRequest,
        cancel: CancellationToken,
    ) -> Result<OcrResponse, ProviderError> {
        ocr_upstream_call(with_cancel(&cancel, self.detect(&req))).await
    }

    fn ocr_provider_name(&self) -> &str {
        &self.provider_name
    }

    fn ocr_input(&self) -> OcrInputSupport {
        // `DetectDocumentText` reads one page: `pages` is not sent, and
        // admission reserves one page whatever it asks for (D10).
        OcrInputSupport::new(true, false).with_max_pages(1)
    }
}

#[derive(Serialize)]
struct DetectRequest<'a> {
    #[serde(rename = "Document")]
    document: DocumentBytes<'a>,
}

#[derive(Serialize)]
struct DocumentBytes<'a> {
    #[serde(rename = "Bytes")]
    bytes: &'a str,
}

/// The answer. `Blocks` and `DocumentMetadata` are both optional here so
/// that an answer carrying neither reads as no result (a shape error) rather
/// than as one empty page; a blank page has its `PAGE` block or its
/// metadata.
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DetectResponse {
    #[serde(default)]
    blocks: Option<Vec<Block>>,
    #[serde(default)]
    document_metadata: Option<DocumentMetadata>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Block {
    #[serde(default, rename = "BlockType")]
    kind: Option<String>,
    #[serde(default)]
    page: Option<u32>,
    #[serde(default)]
    text: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DocumentMetadata {
    #[serde(default)]
    pages: Option<u64>,
}

/// The AWS error class of a refusal: the body's `__type`, else the
/// `x-amzn-ErrorType` header, without a namespace prefix (`...#Name`) or a
/// suffix (`Name:http://...`).
fn error_class(refusal: &Refusal) -> Option<String> {
    let from_body = serde_json::from_slice::<serde_json::Value>(&refusal.body)
        .ok()
        .and_then(|v| v.get("__type").and_then(|t| t.as_str()).map(str::to_owned));
    let raw = from_body.or_else(|| {
        refusal
            .headers
            .get("x-amzn-errortype")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
    })?;
    // `aws.protocol#Class:http://...`: drop what follows the first `:` (a
    // URL, itself full of `#` and `:`), then the namespace before the `#`.
    let name = raw.split(':').next().unwrap_or(&raw);
    let name = name.rsplit('#').next().unwrap_or(name).trim();
    (!name.is_empty()).then(|| name.to_owned())
}

/// Classify a Textract error by its AWS class first (D15 for the document
/// classes, auth and throttling kept in their classes even on a 400), else
/// by status as everywhere else.
fn classify(provider: &str, refusal: &Refusal) -> ProviderError {
    // Logs the upstream message, cut at URLs (an OCR call), as for every
    // provider; the class decides the outcome.
    let by_status = classify_payload_error(provider, refusal);
    let Some(class) = error_class(refusal) else {
        return by_status;
    };
    let class = class.as_str();
    let upstream = |status, retryable| ProviderError::Upstream {
        provider: provider.to_owned(),
        status,
        retryable,
        retry_after: None,
    };
    if DOCUMENT_ERRORS.contains(&class) {
        document_code_refusal(provider, class)
    } else if class == "AccessDeniedException" {
        upstream(403, false)
    } else if AUTH_ERRORS.contains(&class) {
        upstream(401, false)
    } else if THROTTLE_ERRORS.contains(&class) {
        ProviderError::RateLimited {
            provider: provider.to_owned(),
            retry_after: refusal.retry_after,
        }
    } else if class == "InternalServerError" {
        upstream(refusal.status.max(500), true)
    } else {
        tracing::debug!(
            provider,
            class = safe_code(class),
            "unclassified Textract error class"
        );
        by_status
    }
}

/// The gateway's response: one page per page number seen (`PAGE` or `LINE`
/// blocks; a block without `Page` is page 1), its `LINE` texts in the order
/// returned joined with a newline. No block at all, with the document's
/// metadata or an empty `Blocks`, is one empty page.
///
/// # Errors
/// A shape error when the answer has neither `Blocks` nor
/// `DocumentMetadata`: no result, never a page to count and bill.
fn build_response(doc_size: u64, parsed: DetectResponse) -> Result<OcrResponse, ProviderError> {
    if parsed.blocks.is_none() && parsed.document_metadata.is_none() {
        return Err(ProviderError::Translation(
            "textract response has neither Blocks nor DocumentMetadata".to_owned(),
        ));
    }
    let mut pages: BTreeMap<u32, Vec<String>> = BTreeMap::new();
    for block in parsed.blocks.unwrap_or_default() {
        let page = block.page.unwrap_or(1);
        match block.kind.as_deref() {
            Some("PAGE") => {
                pages.entry(page).or_default();
            }
            Some("LINE") => pages
                .entry(page)
                .or_default()
                .push(block.text.unwrap_or_default()),
            _ => {}
        }
    }
    if pages.is_empty() {
        pages.insert(1, Vec::new());
    }
    let pages: Vec<OcrPage> = pages
        .into_iter()
        .map(|(number, lines)| OcrPage::new(number.saturating_sub(1), lines.join("\n")))
        .collect();
    let pages_processed = parsed
        .document_metadata
        .and_then(|m| m.pages)
        .unwrap_or_else(|| u64::try_from(pages.len()).unwrap_or(u64::MAX));
    Ok(OcrResponse {
        // Textract names no model in its answer: the gateway fills in the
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
    fn only_detect_document_text_is_a_usable_model() {
        assert_eq!(model_problem("detect-document-text"), None);
        let problem = model_problem("analyze-document").expect("refused");
        assert!(problem.contains("detect-document-text"), "{problem}");
    }

    #[test]
    fn the_region_comes_from_a_textract_host() {
        assert_eq!(
            region_after_label(
                Some("https://textract.ap-southeast-2.amazonaws.com"),
                &["textract", "textract-fips"]
            ),
            Some("ap-southeast-2".to_owned())
        );
    }

    #[test]
    fn the_default_endpoint_is_regional_and_the_path_is_the_root() {
        let p = TextractProvider::new(reqwest::Client::new(), "t", "eu-west-3", None, None);
        assert_eq!(p.endpoint, "https://textract.eu-west-3.amazonaws.com");
        assert_eq!(
            p.host_and_path(),
            ("textract.eu-west-3.amazonaws.com", "/".to_owned())
        );
        let proxied = TextractProvider::new(
            reqwest::Client::new(),
            "t",
            "eu-west-3",
            Some("http://127.0.0.1:9000/aws/".to_owned()),
            None,
        );
        assert_eq!(
            proxied.host_and_path(),
            ("127.0.0.1:9000", "/aws/".to_owned())
        );
    }

    #[test]
    fn debug_never_shows_the_secret() {
        let p = TextractProvider::new(
            reqwest::Client::new(),
            "t",
            "eu-west-3",
            None,
            Some(Credentials::new(
                "AKIAPUBLIC",
                "super-secret",
                Some("tok-secret".to_owned()),
            )),
        );
        let dbg = format!("{p:?}");
        assert!(dbg.contains("AKIAPUBLIC"), "{dbg}");
        assert!(
            !dbg.contains("super-secret") && !dbg.contains("tok-secret"),
            "{dbg}"
        );
    }

    #[test]
    fn the_key_check_says_what_it_can_without_a_request() {
        let none = TextractProvider::new(reqwest::Client::new(), "t", "eu-west-3", None, None);
        let outcome = none.check_key();
        assert_eq!(outcome.key_valid, Some(false));
        assert_eq!(outcome.reachable, None);
        let some = TextractProvider::new(
            reqwest::Client::new(),
            "t",
            "eu-west-3",
            None,
            Some(Credentials::new("AKIAPUBLIC", "super-secret", None)),
        );
        let outcome = some.check_key();
        assert_eq!(outcome.key_valid, None);
        assert!(!outcome.detail.contains("super-secret"));
    }
}
