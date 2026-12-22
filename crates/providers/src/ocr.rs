//! The upstream-call policy every OCR provider shares (ADR 027, D13 and
//! D15).
//!
//! An OCR call carries a document the gateway does not check (base64, file
//! type, page count) and fields it forwards unread, so:
//!
//! - on a native OCR call, an upstream 400, 413, 415 or 422 is the client's
//!   document, not an upstream fault: [`document_refusal`] turns it into
//!   [`ProviderError::UnsupportedInput`] (400 `LM-1001`, naming the provider
//!   and the upstream status, never the upstream's message), which is never
//!   retried, never a breaker failure and never a fallback trigger. 401, 403,
//!   404, 429 and 5xx keep their classes, and so does an error the body
//!   classifies (context length, content policy, a rejected key);
//! - the upstream message logged for the operator is cut at the first URL
//!   or `data:` URI ([`crate::mapping::DOCUMENT_URL_MARKERS`]), since it can
//!   quote the document's (signed) URL or its bytes. The cloud document
//!   services receive the document as a bare payload (base64 with no
//!   `data:` prefix), which no marker finds in a quote: their error message
//!   is not logged at all ([`classify_payload_error`]), only the provider,
//!   the status and the vendor's error code.
//!
//! A native OCR provider (Mistral, the document services) wraps its whole
//! upstream call in [`ocr_upstream_call`], which applies both, whatever
//! transport it goes through. A chat-backed OCR model wraps its chat call in
//! [`ocr_log_cuts`], the cut only: the gateway writes that request (prompt,
//! token cap), so an upstream 400 there keeps the class chat gives it. A
//! vendor that names a refused document by its own error code rather than
//! by the status alone (Textract, Document AI, a failed Azure analysis) maps
//! it with [`document_code_refusal`], the same client fault naming the code.
//!
//! The cloud document services (Azure Document Intelligence, Textract,
//! Document AI) also share [`exchange`] (one request, the answer's status,
//! headers and body, the error body bounded) and [`cut_text`] (pages cut out
//! of one text by code point offsets, in one pass).

use bytes::Bytes;
use lumen_core::ProviderError;
use std::future::Future;
use std::time::Duration;

use crate::http::{error_body_prefix, map_transport};
use crate::mapping::{parse_retry_after, with_error_detail_cuts, DOCUMENT_URL_MARKERS};

/// Upstream statuses that, on an OCR call, refuse the document itself (ADR
/// 027, D15).
pub const DOCUMENT_REFUSAL_STATUSES: [u16; 4] = [400, 413, 415, 422];

/// D15: an upstream 400, 413, 415 or 422 becomes a client fault naming the
/// provider and the status, whatever its body made of it: an unclassified
/// error, and also a context-length or content-policy class the shared chat
/// classifier read in the message ("Input is too long" on a 413 is the
/// document's size, not a prompt's). Every other error is returned as is. Each refusal is logged at `warn` with the provider and
/// the upstream status only, so the operator sees it even when the upstream
/// body was not JSON (an HTML 413 page) and so logged nothing.
#[must_use]
pub fn document_refusal(error: ProviderError) -> ProviderError {
    match error {
        ProviderError::Upstream {
            provider, status, ..
        }
        | ProviderError::ContextLengthExceeded { provider, status }
        | ProviderError::ContentFiltered { provider, status }
            if DOCUMENT_REFUSAL_STATUSES.contains(&status) =>
        {
            tracing::warn!(
                provider = %provider,
                upstream_status = status,
                "OCR upstream refused the document; answered as a client error"
            );
            ProviderError::UnsupportedInput {
                provider,
                reason: format!(
                    "the document it was sent (upstream HTTP {status}): check the document's \
                     format, size and pages"
                ),
            }
        }
        other => other,
    }
}

/// Run one native OCR upstream call (Mistral, the document services):
/// upstream error details it logs are cut at the first URL or `data:` URI
/// ([`ocr_log_cuts`]), and a document refusal is mapped by
/// [`document_refusal`]. Cancellation is the wrapped future's own.
///
/// # Errors
/// The call's error, mapped by [`document_refusal`].
pub async fn ocr_upstream_call<T, F>(fut: F) -> Result<T, ProviderError>
where
    F: Future<Output = Result<T, ProviderError>>,
{
    ocr_log_cuts(fut).await.map_err(document_refusal)
}

/// Run one OCR upstream call with the upstream error details it logs cut at
/// the first URL or `data:` URI ([`DOCUMENT_URL_MARKERS`]), its errors
/// unchanged. The chat-backed adapter's call: the gateway wrote that
/// request, so an upstream 400 keeps the class chat gives it (ADR 027, D15).
pub async fn ocr_log_cuts<F: Future>(fut: F) -> F::Output {
    with_error_detail_cuts(DOCUMENT_URL_MARKERS, fut).await
}

/// Longest vendor error code named in a client error or a log line.
const MAX_CODE_CHARS: usize = 64;

/// A vendor error code fit to name in an error or a log: an identifier
/// (letters, digits, `_`, `.`, `-`) of at most [`MAX_CODE_CHARS`]
/// characters, else `unknown`. Never a message, which can quote the
/// document.
#[must_use]
pub fn safe_code(code: &str) -> &str {
    let ok = !code.is_empty()
        && code.len() <= MAX_CODE_CHARS
        && code
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'));
    if ok {
        code
    } else {
        "unknown"
    }
}

/// D15 for a vendor that names the refusal by its own error code: the same
/// client fault as [`document_refusal`] (400 `LM-1001`), naming the provider
/// and the code (made safe by [`safe_code`]), never the upstream's message.
/// Logged at `warn` with the provider and the code only.
#[must_use]
pub fn document_code_refusal(provider: &str, code: &str) -> ProviderError {
    let code = safe_code(code);
    tracing::warn!(
        provider,
        upstream_error_code = code,
        "OCR upstream refused the document; answered as a client error"
    );
    ProviderError::UnsupportedInput {
        provider: provider.to_owned(),
        reason: format!(
            "the document it was sent (upstream error {code}): check the document's format, \
             size and pages"
        ),
    }
}

/// Classify an error answer of an upstream that receives the document as a
/// bare payload (the cloud document services: base64 with no `data:`
/// prefix, or raw bytes), by [`crate::mapping::classify_error_unlogged`].
/// Its message is never logged, whatever its wording: a quoted run of the
/// document's base64 carries no marker to cut at, and a short one passes
/// [`crate::mapping::redact_secrets`]. The log line names the provider, the
/// status and the vendor's error code (made safe by [`safe_code`]) only.
pub(crate) fn classify_payload_error(provider: &str, refusal: &Refusal) -> ProviderError {
    let code = serde_json::from_slice::<serde_json::Value>(&refusal.body)
        .ok()
        .and_then(|v| {
            ["/error/code", "/error/status", "/__type", "/code"]
                .iter()
                .find_map(|ptr| v.pointer(ptr).and_then(serde_json::Value::as_str))
                // AWS writes `namespace#Class`: keep the class.
                .map(|code| safe_code(code.rsplit('#').next().unwrap_or(code)).to_owned())
        });
    tracing::warn!(
        provider,
        status = refusal.status,
        upstream_error_code = code.as_deref().unwrap_or("none"),
        "upstream returned an error (its message is not logged: it can quote the document)"
    );
    crate::mapping::classify_error_unlogged(
        provider,
        refusal.status,
        refusal.retry_after,
        &refusal.body,
    )
}

/// A success answer: headers and the whole body.
pub(crate) struct Answer {
    /// The response headers.
    pub headers: reqwest::header::HeaderMap,
    /// The body.
    pub body: Bytes,
}

/// An error answer: status, `Retry-After`, headers and the bounded error
/// body (see [`crate::http::error_body_prefix`]).
pub(crate) struct Refusal {
    /// The HTTP status.
    pub status: u16,
    /// The `Retry-After` delta, if any.
    pub retry_after: Option<Duration>,
    /// The response headers (AWS names the error class in one).
    pub headers: reqwest::header::HeaderMap,
    /// At most 16 KiB of the error body.
    pub body: Vec<u8>,
}

/// Send one request and read its answer: the whole body on a 2xx, the
/// bounded error body otherwise. Transport failures map as everywhere else
/// (never with the URL). Cancellation is the caller's (the whole call runs
/// inside [`crate::http::with_cancel`]).
pub(crate) async fn exchange(
    builder: reqwest::RequestBuilder,
    provider: &str,
) -> Result<Result<Answer, Refusal>, ProviderError> {
    lumen_core::attempt::mark_sent();
    let response = builder
        .send()
        .await
        .map_err(|e| map_transport(provider, &e))?;
    let status = response.status();
    let headers = response.headers().clone();
    if status.is_success() {
        let body = response
            .bytes()
            .await
            .map_err(|e| map_transport(provider, &e))?;
        return Ok(Ok(Answer { headers, body }));
    }
    let retry_after = parse_retry_after(&headers);
    let body = error_body_prefix(response).await;
    Ok(Err(Refusal {
        status: status.as_u16(),
        retry_after,
        headers,
        body,
    }))
}

/// A response body that does not have the expected shape: a translation
/// error naming the vendor and the error position, never the content (it is
/// the document's text).
pub(crate) fn shape_error(what: &str, e: &serde_json::Error) -> ProviderError {
    ProviderError::Translation(format!(
        "{what} response does not have the expected shape ({:?} error at line {} column {})",
        e.classify(),
        e.line(),
        e.column()
    ))
}

/// How many times the source text the pages cut from it may hold in all.
/// Real pages do not overlap, so their total is at most the text; a
/// malformed answer whose ranges overlap many times over would otherwise
/// make the gateway build pages far larger than the answer it received.
pub const MAX_CUT_FACTOR: usize = 2;

/// Cut `text` into one string per page, each the concatenation of its
/// `[start, end)` ranges given in Unicode code points (a page with no range
/// is empty). Offsets past the end are clamped to it and an inverted range
/// is empty, so a vendor's bad offset never panics. The code point to byte
/// conversion is ONE pass over `text` for every page together, after
/// sorting the distinct boundaries (no rescan per page or per range).
///
/// # Errors
/// A shape error (`LM-3002`) naming `what`, before copying past the bound,
/// when the pages would hold more than [`MAX_CUT_FACTOR`] times the text's
/// bytes in all (ranges overlapping over and over).
pub fn cut_text(
    what: &str,
    text: &str,
    pages: &[Vec<(u64, u64)>],
) -> Result<Vec<String>, ProviderError> {
    let mut bounds: Vec<u64> = pages
        .iter()
        .flatten()
        .flat_map(|&(start, end)| [start, end])
        .collect();
    bounds.sort_unstable();
    bounds.dedup();
    // Byte offset of each boundary, in `bounds` order.
    let mut bytes = Vec::with_capacity(bounds.len());
    let mut starts = text
        .char_indices()
        .map(|(at, _)| at)
        .chain(std::iter::once(text.len()));
    let mut point: u64 = 0;
    let mut current = starts.next();
    for &bound in &bounds {
        while point < bound {
            match current {
                Some(_) => {
                    current = starts.next();
                    point += 1;
                }
                None => break,
            }
        }
        bytes.push(current.unwrap_or(text.len()));
    }
    let byte_of = |point: u64| {
        bounds
            .binary_search(&point)
            .ok()
            .and_then(|i| bytes.get(i).copied())
            .unwrap_or(text.len())
    };
    let limit = text.len().saturating_mul(MAX_CUT_FACTOR);
    let mut copied: usize = 0;
    let mut out = Vec::with_capacity(pages.len());
    for ranges in pages {
        let mut page = String::new();
        for &(start, end) in ranges {
            let (from, to) = (byte_of(start), byte_of(end));
            if from < to {
                copied = copied.saturating_add(to - from);
                if copied > limit {
                    return Err(ProviderError::Translation(format!(
                        "{what} response has page ranges that cover its text more than \
                         {MAX_CUT_FACTOR} times"
                    )));
                }
                page.push_str(text.get(from..to).unwrap_or_default());
            }
        }
        out.push(page);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn upstream(status: u16, retryable: bool) -> ProviderError {
        ProviderError::Upstream {
            provider: "p".to_owned(),
            status,
            retryable,
            retry_after: None,
        }
    }

    #[test]
    fn document_statuses_are_client_faults_naming_provider_and_status() {
        for status in DOCUMENT_REFUSAL_STATUSES {
            let mapped = document_refusal(upstream(status, false));
            match &mapped {
                ProviderError::UnsupportedInput { provider, reason } => {
                    assert_eq!(provider, "p");
                    assert!(reason.contains(&status.to_string()), "{reason}");
                }
                other => panic!("{status}: {other:?}"),
            }
            assert!(!mapped.is_retryable());
            assert!(!mapped.is_provider_fault());
            let client = lumen_core::GatewayError::from_provider("p", mapped);
            assert_eq!(client.code(), "LM-1001");
        }
    }

    #[test]
    fn other_errors_keep_their_class() {
        for status in [401, 403, 404, 500, 502, 503] {
            let original = upstream(status, status >= 500);
            let mapped = document_refusal(original.clone());
            assert_eq!(format!("{mapped:?}"), format!("{original:?}"), "{status}");
        }
        for original in [
            ProviderError::RateLimited {
                provider: "p".to_owned(),
                retry_after: None,
            },
            // A body class on a status that is not a document refusal.
            ProviderError::ContentFiltered {
                provider: "p".to_owned(),
                status: 403,
            },
            ProviderError::Cancelled,
        ] {
            let mapped = document_refusal(original.clone());
            assert_eq!(format!("{mapped:?}"), format!("{original:?}"));
        }
    }

    /// A 413 "Input is too long" was read as a context-length error
    /// (`LM-2012`) by the shared classifier; for native OCR every 400, 413,
    /// 415 and 422 is the document's refusal (`LM-1001`, D15).
    #[test]
    fn a_body_class_on_a_refusal_status_is_still_a_document_refusal() {
        for status in DOCUMENT_REFUSAL_STATUSES {
            for original in [
                ProviderError::ContextLengthExceeded {
                    provider: "p".to_owned(),
                    status,
                },
                ProviderError::ContentFiltered {
                    provider: "p".to_owned(),
                    status,
                },
            ] {
                let mapped = document_refusal(original);
                assert!(
                    matches!(mapped, ProviderError::UnsupportedInput { .. }),
                    "{status}: {mapped:?}"
                );
                let client = lumen_core::GatewayError::from_provider("p", mapped);
                assert_eq!(client.code(), "LM-1001");
            }
        }
    }

    #[test]
    fn a_vendor_code_names_the_refusal_and_only_a_safe_one() {
        let mapped = document_code_refusal("p", "UnsupportedDocumentException");
        assert!(mapped.to_string().contains("UnsupportedDocumentException"));
        let client = lumen_core::GatewayError::from_provider("p", mapped);
        assert_eq!(client.code(), "LM-1001");
        let quoted = document_code_refusal("p", "secret page text: hello");
        assert!(!quoted.to_string().contains("secret"), "{quoted}");
        assert_eq!(safe_code(&"A".repeat(65)), "unknown");
    }

    #[test]
    fn pages_are_cut_by_code_points_not_bytes() {
        // Accents, an emoji (two UTF-16 units, four bytes) and CJK.
        let text = "Caf\u{e9} \u{1F600}\n\u{65e5}\u{672c}\u{8a9e}|fin";
        let pages = cut_text(
            "t",
            text,
            &[vec![(0, 6)], vec![(7, 10)], vec![(11, 14), (6, 7)], vec![]],
        )
        .unwrap();
        assert_eq!(pages[0], "Caf\u{e9} \u{1F600}");
        assert_eq!(pages[1], "\u{65e5}\u{672c}\u{8a9e}");
        assert_eq!(pages[2], "fin\n");
        assert_eq!(pages[3], "");
    }

    #[test]
    fn out_of_range_and_inverted_ranges_are_clamped_never_panic() {
        let text = "\u{e9}t\u{e9}";
        let pages = cut_text("t", text, &[vec![(1, 99)], vec![(50, 60)], vec![(2, 1)]]).unwrap();
        assert_eq!(
            pages,
            vec!["t\u{e9}".to_owned(), String::new(), String::new()]
        );
        assert_eq!(
            cut_text("t", "", &[vec![(0, 3)]]).unwrap(),
            vec![String::new()]
        );
    }

    #[test]
    fn overlapping_ranges_cannot_make_pages_larger_than_a_bound() {
        let text = "x".repeat(1000);
        // The whole text twice is still within the bound.
        let twice = cut_text("t", &text, &[vec![(0, 1000)], vec![(0, 1000)]]).unwrap();
        assert_eq!(twice.len(), 2);
        // A thousand pages each naming the whole text: refused before the
        // third copy, as a shape error naming the vendor.
        let many: Vec<Vec<(u64, u64)>> = (0..1000).map(|_| vec![(0, 1000)]).collect();
        let err = cut_text("vendor", &text, &many).unwrap_err();
        assert!(matches!(err, ProviderError::Translation(_)), "{err:?}");
        assert!(err.to_string().contains("vendor"), "{err}");
        // So do many overlapping ranges on one page.
        let one = vec![(0..1000).map(|_| (0u64, 1000u64)).collect::<Vec<_>>()];
        assert!(cut_text("t", &text, &one).is_err());
    }
}
