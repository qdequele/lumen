//! What the AWS-signed provider kinds share: SigV4 request signing
//! ([`sigv4`]), the credentials and where they come from, and the region
//! helpers.
//!
//! Bedrock (chat and embeddings) and Textract (OCR, ADR 027) sign with the
//! same credentials format: an access key id and a secret, plus an optional
//! STS session token, read from the standard AWS environment variables (the
//! secret overridable through `api_key_env`). Only the signing service name
//! and the endpoint differ.

pub(crate) mod sigv4;

use std::fmt;

use lumen_core::ProviderError;

/// Where a provider's signing credentials come from.
pub(crate) enum CredentialSource {
    /// Fixed credentials captured at construction (tests, embedders). Never
    /// refreshed.
    Static(Credentials),
    /// Re-read the standard AWS environment variables on every signing call,
    /// with an optional secret-access-key override from `api_key_env`.
    Env { secret_override: Option<String> },
    /// No credentials were provided; every request fails with a clear error.
    Missing,
}

// Manual Debug: `Env.secret_override` is a secret and must never leak through
// a stray `{:?}` (CLAUDE.md rule 5). `Static` defers to `Credentials`' own
// redacting Debug.
impl fmt::Debug for CredentialSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CredentialSource::Static(creds) => f.debug_tuple("Static").field(creds).finish(),
            CredentialSource::Env { secret_override } => f
                .debug_struct("Env")
                .field(
                    "secret_override",
                    &secret_override.as_ref().map(|_| "<redacted>"),
                )
                .finish(),
            CredentialSource::Missing => write!(f, "Missing"),
        }
    }
}

impl CredentialSource {
    /// Resolve the credentials to sign one request with. The env source
    /// re-reads the environment on every call (three cheap lookups) so
    /// updated values are picked up per request.
    ///
    /// # Errors
    /// No credentials: a non-retryable upstream 401 naming `provider` (no
    /// request was sent, so it is not an unparseable upstream response; never
    /// a misleading gateway 401). Only the fact that config is incomplete is
    /// logged, never a secret.
    pub(crate) fn resolve(&self, provider: &str) -> Result<Credentials, ProviderError> {
        let missing = || {
            tracing::warn!(
                provider,
                "AWS provider has no credentials configured \
                 (set AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY)"
            );
            ProviderError::Upstream {
                provider: provider.to_owned(),
                status: 401,
                retryable: false,
                retry_after: None,
            }
        };
        match self {
            CredentialSource::Static(creds) => Ok(creds.clone()),
            CredentialSource::Env { secret_override } => {
                Credentials::from_env(secret_override.clone()).ok_or_else(missing)
            }
            CredentialSource::Missing => Err(missing()),
        }
    }
}

/// Resolved AWS credentials. The secret access key and session token are
/// secrets: this type's `Debug` reveals only the (public) access key id, so a
/// stray `{:?}` can never leak signing material (CLAUDE.md rule 5).
#[derive(Clone)]
pub struct Credentials {
    /// AWS access key id (public half).
    pub access_key_id: String,
    /// AWS secret access key (secret).
    pub(crate) secret_access_key: String,
    /// Optional STS session token (secret), for temporary credentials.
    pub(crate) session_token: Option<String>,
}

impl Credentials {
    /// Construct credentials from their parts.
    #[must_use]
    pub fn new(
        access_key_id: impl Into<String>,
        secret_access_key: impl Into<String>,
        session_token: Option<String>,
    ) -> Self {
        Self {
            access_key_id: access_key_id.into(),
            secret_access_key: secret_access_key.into(),
            session_token,
        }
    }

    /// Resolve credentials from the standard AWS environment variables
    /// (`AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, and the optional
    /// `AWS_SESSION_TOKEN`), overriding the secret with `api_key_override` when
    /// the operator configured one via `api_key_env`. Returns `None` when the
    /// access key id or secret is absent (the provider then fails cleanly at
    /// request time rather than sending an unsigned request). An empty (or
    /// all-whitespace) value counts as absent: an empty override falls back
    /// to `AWS_SECRET_ACCESS_KEY`, and an empty session token is no token.
    #[must_use]
    pub fn from_env(api_key_override: Option<String>) -> Option<Self> {
        fn present(value: Option<String>) -> Option<String> {
            value.filter(|v| !v.trim().is_empty())
        }
        let env = |name: &str| present(std::env::var(name).ok());
        let access_key_id = env("AWS_ACCESS_KEY_ID")?;
        let secret_access_key =
            present(api_key_override).or_else(|| env("AWS_SECRET_ACCESS_KEY"))?;
        let session_token = env("AWS_SESSION_TOKEN");
        Some(Self::new(access_key_id, secret_access_key, session_token))
    }

    /// The signing parameters of these credentials for `service` in `region`.
    pub(crate) fn signing_params<'a>(
        &'a self,
        service: &'a str,
        region: &'a str,
    ) -> sigv4::SigningParams<'a> {
        sigv4::SigningParams {
            access_key_id: &self.access_key_id,
            secret_access_key: &self.secret_access_key,
            session_token: self.session_token.as_deref(),
            region,
            service,
        }
    }
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credentials")
            .field("access_key_id", &self.access_key_id)
            .field("secret_access_key", &"<redacted>")
            .field(
                "session_token",
                &self.session_token.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

/// The host of a URL (scheme, userinfo, port and path stripped), if any.
pub(crate) fn url_host(url: &str) -> Option<&str> {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = host.split(':').next()?;
    (!host.is_empty()).then_some(host)
}

/// The region label following the first of `service_labels` in the host of
/// `base_url` (`bedrock-runtime.us-east-1.amazonaws.com`,
/// `vpce-x.textract.eu-west-1.vpce.amazonaws.com`), when it looks like a
/// region. Host names are compared without regard to case, and the region
/// is returned lowercased (SigV4 signs the lowercase name). `None` for any
/// other host (a proxy, a test mock).
pub(crate) fn region_after_label(
    base_url: Option<&str>,
    service_labels: &[&str],
) -> Option<String> {
    let host = url_host(base_url?)?.to_ascii_lowercase();
    let labels: Vec<&str> = host.split('.').collect();
    let index = labels
        .iter()
        .position(|l| service_labels.iter().any(|s| s.eq_ignore_ascii_case(l)))?;
    let candidate = labels.get(index + 1)?;
    looks_like_region(candidate).then(|| (*candidate).to_owned())
}

/// The region from `AWS_REGION`, else `AWS_DEFAULT_REGION` (empty values
/// ignored).
pub(crate) fn region_from_env() -> Option<String> {
    std::env::var("AWS_REGION")
        .ok()
        .filter(|r| !r.is_empty())
        .or_else(|| {
            std::env::var("AWS_DEFAULT_REGION")
                .ok()
                .filter(|r| !r.is_empty())
        })
}

/// Whether a host label plausibly names an AWS region (`us-east-1`,
/// `ap-southeast-2`, `us-gov-west-1`, ...): lowercase alphanumerics and
/// hyphens, at least one hyphen, starting with a letter and ending with a
/// digit. Deliberately shape-based, not a hard-coded region list.
pub(crate) fn looks_like_region(label: &str) -> bool {
    label.contains('-')
        && label.starts_with(|c: char| c.is_ascii_lowercase())
        && label.ends_with(|c: char| c.is_ascii_digit())
        && label
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_is_cut_out_of_a_url() {
        assert_eq!(
            url_host("https://user:pw@textract.eu-west-1.amazonaws.com:443/x?y"),
            Some("textract.eu-west-1.amazonaws.com")
        );
        assert_eq!(
            url_host("textract.us-east-1.amazonaws.com"),
            Some("textract.us-east-1.amazonaws.com")
        );
        assert_eq!(url_host("https://"), None);
    }

    #[test]
    fn region_follows_the_service_label() {
        let labels = &["textract", "textract-fips"];
        assert_eq!(
            region_after_label(Some("https://textract.eu-west-3.amazonaws.com"), labels),
            Some("eu-west-3".to_owned())
        );
        assert_eq!(
            region_after_label(
                Some("https://textract-fips.us-east-1.amazonaws.com/"),
                labels
            ),
            Some("us-east-1".to_owned())
        );
        assert_eq!(
            region_after_label(Some("http://127.0.0.1:9000"), labels),
            None
        );
        assert_eq!(region_after_label(None, labels), None);
        // A host name is case-insensitive.
        assert_eq!(
            region_after_label(Some("https://Textract.EU-West-3.AmazonAWS.com"), labels),
            Some("eu-west-3".to_owned())
        );
        assert_eq!(
            region_after_label(
                Some("https://BEDROCK-RUNTIME.US-EAST-1.amazonaws.com"),
                &["bedrock-runtime"]
            ),
            Some("us-east-1".to_owned())
        );
    }
}
