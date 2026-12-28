//! Upstream backends.
//!
//! [`anthropic`] and [`openrouter`] speak the Messages API themselves: a request
//! passes through them almost as the client sent it ([`Provider`]). [`codex`],
//! [`grok`] and [`gemini`] translate it and turn the answer back as it streams
//! (`proxy::sse::SseTransform`).

pub mod anthropic;
pub mod claude_sdk;
pub mod codex;
pub mod gemini;
pub mod grok;
mod messages_out;
pub mod openrouter;
pub mod responses;
// Private module behind `responses`: the Anthropic→Responses REQUEST
// translation + its compatibility contract. Callers reach it through the
// `responses` facade so there is one import path for the shared machinery.
pub(crate) mod responses_request;

use http::HeaderValue;

use crate::config::AccountCredential;

const CLIENT_CONTEXT_SUFFIX: &str = "[1m]";

/// Trim a model for lookup and remove one client-only context suffix.
/// Callers decide whether to lowercase the base or normalize a configured pin.
fn strip_client_context_suffix(model: &str) -> &str {
    let model = model.trim();
    model
        .strip_suffix(CLIENT_CONTEXT_SUFFIX)
        .or_else(|| model.strip_suffix("[1M]"))
        .unwrap_or(model)
}

#[test]
fn context_suffix_is_single_trailing_and_utf8_safe() {
    assert_eq!(strip_client_context_suffix("  模型-A[1M]\t"), "模型-A");
    assert_eq!(strip_client_context_suffix("a[1m][1m]"), "a[1m]");
    assert_eq!(strip_client_context_suffix("a[1m]b"), "a[1m]b");
    assert_eq!(strip_client_context_suffix("  é☀ "), "é☀");
}

#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    #[error("credential injection failed: {0}")]
    Auth(String),
    #[error("format conversion failed: {0}")]
    Convert(String),
    /// The CLIENT's request cannot be expressed for this backend (an image the
    /// endpoint refuses, an unknown content block, a malformed field). The
    /// message names the offending JSON path and NEVER the payload. Callers
    /// answer 400 locally — no upstream call, no credential refresh — because
    /// the fault is in the request, not in the provider.
    #[error("invalid request: {0}")]
    InvalidRequest(String),
}

/// An account secret as a header value.
fn secret_header(secret: &str) -> Result<HeaderValue, ProviderError> {
    HeaderValue::from_str(secret).map_err(|err| ProviderError::Auth(err.to_string()))
}

/// `Bearer <token>` for the `Authorization` header.
fn bearer(token: &str) -> Result<HeaderValue, ProviderError> {
    secret_header(&format!("Bearer {token}"))
}

/// The credential belongs to another backend and must not leave with this
/// request. The proxy picks the provider by the account's backend before this
/// point, so reaching it is a routing bug.
fn wrong_credential(credential: &AccountCredential, provider: &str) -> ProviderError {
    ProviderError::Auth(format!(
        "{} credential cannot authenticate against the {provider} provider",
        credential.kind()
    ))
}

/// The client's body. One that is not JSON is the CLIENT's fault, so the proxy
/// answers 400 locally instead of blaming the upstream with a 502.
fn json_body(body: &[u8]) -> Result<serde_json::Value, ProviderError> {
    serde_json::from_slice(body)
        .map_err(|err| ProviderError::InvalidRequest(format!("request body is not JSON: {err}")))
}

/// A request for a provider's base URL.
#[derive(Debug, Clone)]
pub struct ProviderRequest {
    pub method: http::Method,
    /// Path + query relative to the base URL (e.g. `/v1/messages`).
    pub path: String,
    pub headers: http::HeaderMap,
    pub body: bytes::Bytes,
}

/// A backend that takes a Messages request as it is.
pub trait Provider {
    /// Upstream base URL requests for this provider are sent to.
    fn endpoint(&self) -> &str;

    /// Change what this backend cannot take from the client.
    fn prepare(&self, req: &mut ProviderRequest);

    /// Replace the client's credential with the account's
    /// (`Authorization: Bearer ...` or `x-api-key`).
    fn auth(
        &self,
        req: &mut ProviderRequest,
        account: &AccountCredential,
    ) -> Result<(), ProviderError>;
}
