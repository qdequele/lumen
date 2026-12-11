//! The upstream-call policy every OCR provider shares (ADR 027, D13 and
//! D15).
//!
//! An OCR call carries a document the gateway does not check (base64, file
//! type, page count) and fields it forwards unread, so:
//!
//! - an upstream 400, 413, 415 or 422 is the client's document, not an
//!   upstream fault: [`document_refusal`] turns it into
//!   [`ProviderError::UnsupportedInput`] (400 `LM-1001`, naming the provider
//!   and the upstream status, never the upstream's message), which is never
//!   retried, never a breaker failure and never a fallback trigger. 401, 403,
//!   404, 429 and 5xx keep their classes, and so does an error the body
//!   classifies (context length, content policy, a rejected key);
//! - the upstream message logged for the operator is cut at the first URL
//!   or `data:` URI ([`crate::mapping::DOCUMENT_URL_MARKERS`]), since it can
//!   quote the document's (signed) URL or its bytes.
//!
//! A provider wraps its whole upstream call in [`ocr_upstream_call`], which
//! applies both, whatever transport or chat provider it goes through.

use lumen_core::ProviderError;
use std::future::Future;

use crate::mapping::{with_error_detail_cuts, DOCUMENT_URL_MARKERS};

/// Upstream statuses that, on an OCR call, refuse the document itself (ADR
/// 027, D15).
pub const DOCUMENT_REFUSAL_STATUSES: [u16; 4] = [400, 413, 415, 422];

/// D15: an upstream 400, 413, 415 or 422 (unclassified by its body) becomes
/// a client fault naming the provider and the status; every other error is
/// returned as is.
#[must_use]
pub fn document_refusal(error: ProviderError) -> ProviderError {
    match error {
        ProviderError::Upstream {
            provider, status, ..
        } if DOCUMENT_REFUSAL_STATUSES.contains(&status) => ProviderError::UnsupportedInput {
            provider,
            reason: format!(
                "the document it was sent (upstream HTTP {status}): check the document's \
                 format, size and pages"
            ),
        },
        other => other,
    }
}

/// Run one OCR upstream call: upstream error details it logs are cut at the
/// first URL or `data:` URI, and a document refusal is mapped by
/// [`document_refusal`]. Cancellation is the wrapped future's own.
///
/// # Errors
/// The call's error, mapped by [`document_refusal`].
pub async fn ocr_upstream_call<T, F>(fut: F) -> Result<T, ProviderError>
where
    F: Future<Output = Result<T, ProviderError>>,
{
    with_error_detail_cuts(DOCUMENT_URL_MARKERS, fut)
        .await
        .map_err(document_refusal)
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
            ProviderError::ContextLengthExceeded {
                provider: "p".to_owned(),
                status: 400,
            },
            ProviderError::ContentFiltered {
                provider: "p".to_owned(),
                status: 400,
            },
            ProviderError::Cancelled,
        ] {
            let mapped = document_refusal(original.clone());
            assert_eq!(format!("{mapped:?}"), format!("{original:?}"));
        }
    }
}
