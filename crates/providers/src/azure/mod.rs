//! Azure OpenAI provider - deployment routing + `api-version`.
//!
//! Azure OpenAI reuses the OpenAI request/response wire schema verbatim (this
//! module is a near-passthrough, like [`crate::openai`]), but its API shape
//! differs from public OpenAI in three ways this module bridges:
//!
//! * the URL encodes the **deployment**, not the model:
//!   `{endpoint}/openai/deployments/{deployment}/chat/completions?api-version=...`
//!   (same shape for `/embeddings`). Azure routes purely on the URL path; the
//!   `model` field carried in the request body is accepted but ignored by
//!   Azure for routing purposes.
//! * every request carries an `api-version` query parameter (a dated string,
//!   e.g. `2024-10-21`), never a header or a path segment.
//! * auth is the `api-key` header, never a bearer token.
//!
//! **Deployment routing.** LUMEN already resolves `(capability, model id)` to
//! an `upstream_id` before calling a provider, and rewrites `req.model` to
//! that `upstream_id` on every attempt (see `crates/server/src/chat.rs` and
//! `embeddings.rs`). Azure deployment routing therefore needs no dedicated
//! config field: set a model's `upstream_id` to the Azure **deployment
//! name**, and by the time this provider runs, `req.model` already carries it.
//!
//! **`api-version`.** The operator selects the version with the provider's
//! first-class `api_version` config field (threaded through
//! [`crate::registry::ProviderSpec`]). For back-compat, appending
//! `?api-version=YYYY-MM-DD` to `base_url` still works. Precedence (issue
//! #65): the explicit `api_version` field wins over an `?api-version=...`
//! query string on `base_url`, which wins over [`DEFAULT_API_VERSION`].

use async_trait::async_trait;
use bytes::Bytes;
use futures::stream::BoxStream;
use lumen_core::{
    developer_role_as_system, ChatChunk, ChatCompletion, ChatProvider, ChatRequest, ChatResponse,
    EmbedCompletion, EmbedRequest, EmbedResponse, EmbeddingProvider, ProviderError,
};
use std::fmt;
use tokio_util::sync::CancellationToken;

use crate::chat::{enable_stream_usage, single_shot_stream};
use crate::http::{open_stream_with_headers, post_json_with_headers};
use crate::passthrough::guard_errors;

/// Azure OpenAI `api-version` used when neither the provider's `api_version`
/// config field nor an `?api-version=YYYY-MM-DD` query string on `base_url`
/// supplies one. Pinned rather than "latest" so a given LUMEN build's
/// upstream wire shape never shifts under an operator without a deliberate
/// config change.
pub(crate) const DEFAULT_API_VERSION: &str = "2024-10-21";

/// Azure OpenAI's documented maximum number of inputs per embeddings request
/// (the same array-size ceiling as the OpenAI embedding models it hosts).
const MAX_BATCH_SIZE: usize = 2048;

/// An Azure OpenAI provider: deployment-routed URLs, `api-version`, `api-key`
/// auth.
pub struct AzureProvider {
    client: reqwest::Client,
    /// The configured provider name, used to attribute upstream errors.
    provider_name: String,
    /// Resource endpoint, e.g. `https://my-resource.openai.azure.com`
    /// (scheme + host + path only; any query string from `base_url`, e.g.
    /// `?api-version=...`, is stripped here and parsed into `api_version`).
    endpoint: String,
    api_version: String,
    /// Sent as the `api-key` header, never a bearer token. Redacted from
    /// `Debug`; never logged.
    api_key: Option<String>,
}

impl AzureProvider {
    /// Construct a provider. `base_url` is the Azure resource endpoint
    /// (`https://<resource>.openai.azure.com`), optionally carrying an
    /// `?api-version=...` override (kept for back-compat). Required: unlike
    /// the public OpenAI kind, Azure has no shared default endpoint - every
    /// resource is operator specific.
    ///
    /// `api_version` is the first-class config field (issue #65). Precedence:
    /// an explicit `api_version` wins over an `?api-version=...` query string
    /// on `base_url`, which wins over [`DEFAULT_API_VERSION`].
    #[must_use]
    pub fn new(
        client: reqwest::Client,
        provider_name: impl Into<String>,
        base_url: &str,
        api_version: Option<String>,
        api_key: Option<String>,
    ) -> Self {
        let provider_name = provider_name.into();
        let (endpoint, url_version) = split_endpoint_and_version(base_url);
        if let (Some(explicit), Some(from_url)) = (&api_version, &url_version) {
            if explicit != from_url {
                tracing::warn!(
                    provider = %provider_name,
                    api_version = %explicit,
                    base_url_api_version = %from_url,
                    "both the api_version field and an ?api-version= query on \
                     base_url are set; the explicit api_version field wins"
                );
            }
        }
        let api_version = api_version
            .or(url_version)
            .unwrap_or_else(|| DEFAULT_API_VERSION.to_owned());
        Self {
            client,
            provider_name,
            endpoint,
            api_version,
            api_key,
        }
    }

    /// `{endpoint}/openai/deployments/{deployment}/{path}?api-version={version}`.
    /// `deployment` is `req.model`: the router already rewrote it to the
    /// model's `upstream_id` before calling this provider.
    ///
    /// The deployment name and the api-version value are percent-encoded, so
    /// a hostile or typo'd value can never rewrite the URL structure (path
    /// traversal via `/`, query smuggling via `?`/`&`/`=`, fragment via `#`).
    /// The deployment always stays exactly one opaque path segment.
    fn deployment_url(&self, deployment: &str, path: &str) -> String {
        format!(
            "{}/openai/deployments/{}/{path}?api-version={}",
            self.endpoint,
            percent_encode(deployment),
            percent_encode(&self.api_version)
        )
    }

    /// The single `api-key` auth header (never a bearer token).
    fn headers(&self) -> [(&str, &str); 1] {
        [("api-key", self.api_key.as_deref().unwrap_or(""))]
    }

    /// Send an embeddings request and return the upstream body.
    async fn post_embed(
        &self,
        req: &EmbedRequest,
        cancel: &CancellationToken,
    ) -> Result<Bytes, ProviderError> {
        let url = self.deployment_url(&req.model, "embeddings");
        post_json_with_headers(
            &self.client,
            &url,
            req,
            &self.headers(),
            &self.provider_name,
            cancel,
        )
        .await
    }

    /// Send a non-streaming completion and return the upstream body.
    async fn post_chat(
        &self,
        mut req: ChatRequest,
        cancel: &CancellationToken,
    ) -> Result<Bytes, ProviderError> {
        // This entry point is non-streaming; never ask the upstream to stream.
        req.stream = false;
        // `developer` needs api-version 2024-12-01-preview or later, and the
        // GA default predates it; `system` is equivalent on every version.
        developer_role_as_system(&mut req.messages);
        let url = self.deployment_url(&req.model, "chat/completions");
        post_json_with_headers(
            &self.client,
            &url,
            &req,
            &self.headers(),
            &self.provider_name,
            cancel,
        )
        .await
    }
}

/// Percent-encode a URL path segment or query value: every byte outside the
/// RFC 3986 `unreserved` set (`A-Z a-z 0-9 - . _ ~`) becomes `%XX`. Stricter
/// than the minimum for either position, which keeps one tiny, obviously
/// correct encoder for both (a dependency on the `url`/`percent-encoding`
/// crates just for two values is not warranted).
pub(crate) fn percent_encode(input: &str) -> String {
    // Worst case every byte expands to three characters.
    let mut out = String::with_capacity(input.len().saturating_mul(3));
    for &byte in input.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(char::from(byte));
            }
            _ => {
                out.push('%');
                out.push(hex_digit(byte >> 4));
                out.push(hex_digit(byte & 0x0F));
            }
        }
    }
    out
}

/// The uppercase hex digit for a nibble (always `0..=15` at the call sites).
const fn hex_digit(nibble: u8) -> char {
    match nibble {
        0..=9 => (b'0' + nibble) as char,
        _ => (b'A' + nibble - 10) as char,
    }
}

/// Split a configured `base_url` into its bare endpoint (scheme + host,
/// trailing slash and any query string stripped) and the `api-version`
/// carried by an `?api-version=...` query parameter, `None` when absent
/// (the caller applies the field/default precedence).
pub(crate) fn split_endpoint_and_version(base_url: &str) -> (String, Option<String>) {
    let trimmed = base_url.trim_end_matches('/');
    let Some((endpoint, query)) = trimmed.split_once('?') else {
        return (trimmed.to_owned(), None);
    };
    let version = query
        .split('&')
        .find_map(|pair| pair.strip_prefix("api-version="))
        .filter(|v| !v.is_empty())
        .map(str::to_owned);
    (endpoint.trim_end_matches('/').to_owned(), version)
}

/// Redacted so the API key can never reach a log line via `{:?}`.
impl fmt::Debug for AzureProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AzureProvider")
            .field("provider_name", &self.provider_name)
            .field("endpoint", &self.endpoint)
            .field("api_version", &self.api_version)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            // `client` is intentionally omitted.
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl ChatProvider for AzureProvider {
    async fn chat(
        &self,
        req: ChatRequest,
        cancel: CancellationToken,
    ) -> Result<ChatResponse, ProviderError> {
        let bytes = self.post_chat(req, &cancel).await?;
        serde_json::from_slice::<ChatResponse>(&bytes)
            .map_err(|e| ProviderError::Translation(format!("azure chat response: {e}")))
    }

    async fn chat_completion(
        &self,
        req: ChatRequest,
        cancel: CancellationToken,
    ) -> Result<ChatCompletion, ProviderError> {
        // Azure OpenAI answers in the OpenAI format: keep its body as bytes
        // when nothing in it has to change (ADR 004, 2026-11-12).
        let bytes = self.post_chat(req, &cancel).await?;
        ChatCompletion::from_openai_body(bytes)
            .map_err(|e| ProviderError::Translation(format!("azure chat response: {e}")))
    }

    async fn chat_stream(
        &self,
        req: ChatRequest,
        cancel: CancellationToken,
    ) -> Result<BoxStream<'static, Result<ChatChunk, ProviderError>>, ProviderError> {
        // Typed fallback (rarely used: the server streams via chat_stream_bytes).
        let resp = self.chat(req, cancel).await?;
        Ok(single_shot_stream(resp))
    }

    async fn chat_stream_bytes(
        &self,
        mut req: ChatRequest,
        cancel: CancellationToken,
    ) -> Result<BoxStream<'static, Result<Bytes, ProviderError>>, ProviderError> {
        // Zero-copy passthrough: Azure OpenAI speaks OpenAI SSE verbatim, so
        // forward the upstream body bytes as-is (framing + `[DONE]`), no
        // per-chunk serde round trip. See ADR 004.
        enable_stream_usage(&mut req);
        developer_role_as_system(&mut req.messages);
        let url = self.deployment_url(&req.model, "chat/completions");
        let bytes = open_stream_with_headers(
            &self.client,
            &url,
            &req,
            &self.headers(),
            &self.provider_name,
            &cancel,
        )
        .await?;
        Ok(guard_errors(bytes, &self.provider_name))
    }
}

#[async_trait]
impl EmbeddingProvider for AzureProvider {
    async fn embed(
        &self,
        req: EmbedRequest,
        cancel: CancellationToken,
    ) -> Result<EmbedResponse, ProviderError> {
        let bytes = self.post_embed(&req, &cancel).await?;
        serde_json::from_slice::<EmbedResponse>(&bytes)
            .map_err(|e| ProviderError::Translation(format!("azure embeddings response: {e}")))
    }

    async fn embed_completion(
        &self,
        req: EmbedRequest,
        cancel: CancellationToken,
    ) -> Result<EmbedCompletion, ProviderError> {
        // Keep the body as bytes when its vectors are already in the encoding
        // the client wants (ADR 004, 2026-11-12).
        let bytes = self.post_embed(&req, &cancel).await?;
        EmbedCompletion::from_openai_body(bytes, req.output_encoding())
            .map_err(|e| ProviderError::Translation(format!("azure embeddings response: {e}")))
    }

    fn max_batch_size(&self) -> usize {
        MAX_BATCH_SIZE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_and_version_split_from_a_query_string() {
        let (endpoint, version) = split_endpoint_and_version(
            "https://my-resource.openai.azure.com/?api-version=2024-06-01",
        );
        assert_eq!(endpoint, "https://my-resource.openai.azure.com");
        assert_eq!(version.as_deref(), Some("2024-06-01"));
    }

    #[test]
    fn missing_query_falls_back_to_the_default_version() {
        let (endpoint, version) =
            split_endpoint_and_version("https://my-resource.openai.azure.com");
        assert_eq!(endpoint, "https://my-resource.openai.azure.com");
        assert_eq!(version, None);
        // The constructor applies the pinned default when neither the field
        // nor the query string supplies a version.
        let provider = AzureProvider::new(
            reqwest::Client::new(),
            "azure-test",
            "https://my-resource.openai.azure.com",
            None,
            Some("sk-test-xxx".to_owned()),
        );
        assert_eq!(provider.api_version, DEFAULT_API_VERSION);
    }

    #[test]
    fn explicit_api_version_field_wins_over_the_query_string() {
        let provider = AzureProvider::new(
            reqwest::Client::new(),
            "azure-test",
            "https://my-resource.openai.azure.com/?api-version=2023-05-15",
            Some("2025-01-01-preview".to_owned()),
            Some("sk-test-xxx".to_owned()),
        );
        assert_eq!(provider.api_version, "2025-01-01-preview");
        let url = provider.deployment_url("d", "chat/completions");
        assert!(
            url.ends_with("?api-version=2025-01-01-preview"),
            "unexpected url: {url}"
        );
    }

    #[test]
    fn explicit_api_version_field_wins_over_the_default() {
        let provider = AzureProvider::new(
            reqwest::Client::new(),
            "azure-test",
            "https://my-resource.openai.azure.com",
            Some("2025-01-01-preview".to_owned()),
            Some("sk-test-xxx".to_owned()),
        );
        assert_eq!(provider.api_version, "2025-01-01-preview");
    }

    #[test]
    fn query_string_version_still_wins_over_the_default_without_the_field() {
        // Back-compat: the pre-#65 configuration form behaves unchanged.
        let provider = AzureProvider::new(
            reqwest::Client::new(),
            "azure-test",
            "https://my-resource.openai.azure.com/?api-version=2024-06-01",
            None,
            Some("sk-test-xxx".to_owned()),
        );
        assert_eq!(provider.api_version, "2024-06-01");
    }

    #[test]
    fn deployment_url_uses_the_request_model_as_the_deployment() {
        let provider = AzureProvider::new(
            reqwest::Client::new(),
            "azure-test",
            "https://my-resource.openai.azure.com",
            None,
            Some("sk-test-xxx".to_owned()),
        );
        let url = provider.deployment_url("my-gpt4o-deployment", "chat/completions");
        assert_eq!(
            url,
            "https://my-resource.openai.azure.com/openai/deployments/my-gpt4o-deployment/chat/completions?api-version=2024-10-21"
        );
    }

    #[test]
    fn split_handles_extra_unrelated_query_params_in_any_order() {
        // api-version after an unrelated param.
        let (endpoint, version) = split_endpoint_and_version(
            "https://my-resource.openai.azure.com/?foo=bar&api-version=2024-06-01",
        );
        assert_eq!(endpoint, "https://my-resource.openai.azure.com");
        assert_eq!(version.as_deref(), Some("2024-06-01"));
        // api-version before an unrelated param.
        let (_, version) = split_endpoint_and_version(
            "https://my-resource.openai.azure.com/?api-version=2024-06-01&foo=bar",
        );
        assert_eq!(version.as_deref(), Some("2024-06-01"));
        // Only unrelated params: nothing to extract (the constructor then
        // falls back to the default).
        let (_, version) =
            split_endpoint_and_version("https://my-resource.openai.azure.com/?foo=bar");
        assert_eq!(version, None);
    }

    #[test]
    fn deployment_url_percent_encodes_reserved_characters() {
        let provider = AzureProvider::new(
            reqwest::Client::new(),
            "azure-test",
            "https://my-resource.openai.azure.com",
            None,
            Some("sk-test-xxx".to_owned()),
        );
        // A hostile/typo'd deployment name must stay ONE opaque path segment:
        // '/' must not create extra segments, '?'/'#' must not start a query
        // or fragment, '&'/'=' must not smuggle query pairs, and a space must
        // not produce an invalid URL.
        let url = provider.deployment_url("my deploy/../x?a=b&c#frag", "chat/completions");
        assert_eq!(
            url,
            "https://my-resource.openai.azure.com/openai/deployments/\
             my%20deploy%2F..%2Fx%3Fa%3Db%26c%23frag/chat/completions?api-version=2024-10-21"
        );
    }

    #[test]
    fn api_version_query_value_is_percent_encoded() {
        // An operator-supplied version with reserved characters must not be
        // able to inject extra query parameters into the upstream URL.
        let provider = AzureProvider::new(
            reqwest::Client::new(),
            "azure-test",
            "https://my-resource.openai.azure.com/?api-version=2024-06-01&x=y",
            None,
            Some("sk-test-xxx".to_owned()),
        );
        let url = provider.deployment_url("d", "embeddings");
        assert!(
            url.ends_with("/openai/deployments/d/embeddings?api-version=2024-06-01"),
            "unexpected url: {url}"
        );
        // A version value that itself carries reserved characters is encoded.
        let (_, version) = split_endpoint_and_version(
            "https://my-resource.openai.azure.com/?api-version=2024 06 01&sig=a=b",
        );
        assert_eq!(version.as_deref(), Some("2024 06 01"));
        let provider = AzureProvider::new(
            reqwest::Client::new(),
            "azure-test",
            "https://my-resource.openai.azure.com/?api-version=2024 06 01",
            None,
            Some("sk-test-xxx".to_owned()),
        );
        let url = provider.deployment_url("d", "embeddings");
        assert!(
            url.ends_with("?api-version=2024%2006%2001"),
            "unexpected url: {url}"
        );
    }

    #[test]
    fn debug_never_leaks_the_api_key() {
        let provider = AzureProvider::new(
            reqwest::Client::new(),
            "azure-test",
            "https://my-resource.openai.azure.com",
            None,
            Some("sk-test-xxx".to_owned()),
        );
        let dbg = format!("{provider:?}");
        assert!(!dbg.contains("sk-test-xxx"));
        assert!(dbg.contains("<redacted>"));
    }
}
