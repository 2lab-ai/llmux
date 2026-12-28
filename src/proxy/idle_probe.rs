//! Production [`Prober`] for the on-demand idle-account usage probe (issue
//! #21). Builds a `max_tokens = 1` request for the account's provider —
//! reusing the SAME credential-injection / request-build hooks the forward
//! path uses — sends it with the shared `reqwest::Client`, and hands the
//! response headers back to the scheduler's [`crate::scheduler::idle_probe::IdleProber`] orchestrator, which
//! parses the `anthropic-ratelimit-*` set into the 7d window
//! (`WindowSource::Headers`).
//!
//! Codex path (issue #21 §Codex): a Codex account's `count_tokens` is answered
//! locally with no upstream call, so it emits no ratelimit headers — a real
//! `/responses` ping is therefore used for Codex too (built via
//! [`crate::provider::codex::CodexProvider::build_request`]). That is the only
//! path that actually moves/returns Codex's 7d window. Its body is built
//! separately from the Anthropic one because Codex accepts no output cap (see
//! [`codex_probe_body`]).

use std::sync::Arc;

use http::{HeaderMap, Method};

use crate::config::AccountCredential;
use crate::provider::codex::{CodexProvider, CodexShape};
use crate::provider::{anthropic, ProviderRequest};
use crate::scheduler::idle_probe::{ProbeError, Prober};

/// The minimal `POST /v1/messages` probe body for an Anthropic subscription
/// account: a one-character user turn capped at a single output token, on
/// the smallest current Claude model, carrying the Claude Code identity block
/// a subscription token requires. Live 2026-11-12 on one subscription account:
/// without that block the request was a 429 `rate_limit_error` with no
/// `anthropic-ratelimit-unified-*` headers; with it, a 200 carrying all 11; the
/// previous pinned `claude-3-5-haiku-20241022` answered 404 with none, so the
/// probe had been learning nothing.
fn anthropic_probe_body(model: &str) -> bytes::Bytes {
    let body = serde_json::json!({
        "model": model,
        "max_tokens": 1,
        "system": [{ "type": "text", "text": crate::proxy::auto_classifier::MAIN }],
        "messages": [{ "role": "user", "content": "." }],
    });
    bytes::Bytes::from(body.to_string())
}

/// The beta flag Claude Code sends with a subscription (OAuth) token.
const OAUTH_BETA: &str = "oauth-2025-04-20";

/// The `POST /v1/messages` probe body for a Codex account: a one-character
/// user turn and NO `max_tokens`.
///
/// Codex's Responses endpoint has no output cap to ask for
/// (`max_output_tokens` is rejected outright), so the compatibility policy
/// drops `max_tokens` and reports it as a loss. Reusing the Anthropic probe
/// body here would therefore send a `max_tokens: 1` that nothing honors: the
/// probe would claim a one-token budget it never gets, and every probe would
/// generate a compatibility warning about llmux's own request. The probe asks
/// for what it can actually have — a real request whose only job is to return
/// the quota headers.
fn codex_probe_body(model: &str) -> bytes::Bytes {
    let body = serde_json::json!({
        "model": model,
        "messages": [{ "role": "user", "content": "." }],
    });
    bytes::Bytes::from(body.to_string())
}

/// The probe is an automatic llmux call, so it runs on each provider's
/// smallest tier, named by alias and resolved on every probe: a model update
/// that moves the alias moves the probe (`.prd/27`). The quota headers are
/// account-scoped, not model-scoped — live 2026-11-12 on one Codex account,
/// `gpt-6-astra` and `gpt-6-luna` replies carried the same
/// `x-codex-active-limit`, `x-codex-primary-used-percent` and reset.
const ANTHROPIC_PROBE_ALIAS: &str = "haiku";
const CODEX_PROBE_ALIAS: &str = "luna";

/// The catalog owner of the `haiku` alias as an upstream id: the `[1m]`
/// suffix is client-side metadata, and a one-token probe needs no 1M window.
fn anthropic_probe_model() -> String {
    crate::catalog::catalog("", "")
        .into_iter()
        .find(|m| m.group == "claude" && m.aliases.iter().any(|a| a == ANTHROPIC_PROBE_ALIAS))
        .map(|m| m.id.strip_suffix("[1m]").unwrap_or(&m.id).to_string())
        .unwrap_or_else(|| ANTHROPIC_PROBE_ALIAS.to_string())
}

/// A request-owned Codex shape: the `luna` alias at low effort, independent
/// of the global `codex.default_model` / `codex.reasoning_effort` that serve
/// real traffic.
fn codex_probe_shape() -> CodexShape {
    CodexShape {
        model: CODEX_PROBE_ALIAS.to_string(),
        client_model: None,
        fast: false,
        effort: Some("low".to_string()),
    }
}

/// Production prober backed by `reqwest`, reusing the proxy's provider hooks.
#[derive(Clone)]
pub struct ReqwestProber {
    client: reqwest::Client,
    /// Anthropic upstream base URL (config `upstream`).
    anthropic_base: String,
    /// Codex provider (holds the per-process session id + endpoint + shape),
    /// reused so the Codex probe is byte-shaped exactly like a real request.
    codex: Arc<CodexProvider>,
}

impl ReqwestProber {
    pub fn new(client: reqwest::Client, anthropic_base: String, codex: Arc<CodexProvider>) -> Self {
        Self {
            client,
            anthropic_base,
            codex,
        }
    }

    /// Build the upstream `(request, base_url)` for one probe, per credential
    /// kind. Codex → `/responses` via the codex provider; oauth/apikey →
    /// `/v1/messages` with the credential injected exactly as the forward path
    /// does.
    fn build(
        &self,
        credential: &AccountCredential,
    ) -> Result<(ProviderRequest, String), ProbeError> {
        match credential {
            AccountCredential::Codex { .. } => {
                let body = codex_probe_body(CODEX_PROBE_ALIAS);
                let (req, _client_stream) = self
                    .codex
                    .build_request_with_shape(&body, credential, &codex_probe_shape())
                    .map_err(|err| ProbeError::Build(err.to_string()))?;
                Ok((req, self.codex.endpoint().to_string()))
            }
            // Grok exposes no quota headers and no usage endpoint (spec
            // §R3): a probe can never learn anything, so it is never built.
            // The scheduler also gates grok out (`probe_if_idle`); this is
            // the backstop.
            AccountCredential::Grok { .. } => Err(ProbeError::Build(
                "grok accounts expose no quota headers; idle probe skipped".into(),
            )),
            // OpenRouter's quota model is per-key credit/rate limits, not the
            // 7d rolling window the prober exists to sample, and the free
            // models cost nothing — a probe would burn a request to learn
            // nothing the scheduler ranks on. Gated out alongside grok.
            AccountCredential::OpenRouter { .. } => Err(ProbeError::Build(
                "openrouter accounts expose no 7d quota window; idle probe skipped".into(),
            )),
            // Gemini streams carry no quota headers either; its windows come
            // from the `fetchAvailableModels` usage poll instead
            // (docs/gemini/spec.md §R6). Gated out alongside grok.
            AccountCredential::Gemini { .. } => Err(ProbeError::Build(
                "gemini accounts expose no quota headers; idle probe skipped".into(),
            )),
            AccountCredential::Oauth { .. } | AccountCredential::Apikey { .. } => {
                let mut headers = HeaderMap::new();
                headers.insert(
                    http::header::CONTENT_TYPE,
                    http::HeaderValue::from_static("application/json"),
                );
                headers.insert(
                    "anthropic-version",
                    http::HeaderValue::from_static("2023-06-01"),
                );
                anthropic::inject_credential(&mut headers, credential)
                    .map_err(|err| ProbeError::Build(err.to_string()))?;
                if matches!(credential, AccountCredential::Oauth { .. }) {
                    headers.insert("anthropic-beta", http::HeaderValue::from_static(OAUTH_BETA));
                }
                let req = ProviderRequest {
                    method: Method::POST,
                    path: "/v1/messages".to_string(),
                    headers,
                    body: anthropic_probe_body(&anthropic_probe_model()),
                };
                Ok((req, self.anthropic_base.clone()))
            }
        }
    }
}

impl Prober for ReqwestProber {
    fn probe(
        &self,
        credential: &AccountCredential,
    ) -> impl std::future::Future<Output = Result<HeaderMap, ProbeError>> + Send {
        // Build synchronously (no IO) so the async block borrows nothing.
        let built = self.build(credential);
        let client = self.client.clone();
        async move {
            let (req, base) = built?;
            let url = format!("{}{}", base.trim_end_matches('/'), req.path);
            let response = client
                .request(req.method, url)
                .headers(req.headers)
                .body(req.body)
                .send()
                .await?;
            // The rate-limit headers ride on EVERY response (200, 429, even
            // some errors), so we read them regardless of status — a 429 still
            // tells us the account's current 7d utilization.
            Ok(response.headers().clone())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn codex_provider() -> Arc<CodexProvider> {
        Arc::new(CodexProvider::new("http://codex.invalid"))
    }

    fn prober() -> ReqwestProber {
        ReqwestProber::new(
            reqwest::Client::new(),
            "http://anthropic.invalid".to_string(),
            codex_provider(),
        )
    }

    #[test]
    fn codex_probe_body_carries_no_output_cap() {
        let bytes = codex_probe_body("gpt-5.5");
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(
            value.get("max_tokens").is_none(),
            "codex has no output cap to ask for: {value}"
        );
        assert_eq!(value["messages"].as_array().unwrap().len(), 1);
        assert_eq!(value["model"], "gpt-5.5");
    }

    #[test]
    fn anthropic_probe_body_is_minimal() {
        let bytes = anthropic_probe_body(&anthropic_probe_model());
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["max_tokens"], 1, "single output token");
        assert_eq!(value["messages"].as_array().unwrap().len(), 1);
        assert_eq!(
            value["system"][0]["text"],
            crate::proxy::auto_classifier::MAIN,
            "a subscription token needs the Claude Code identity block"
        );
    }

    #[test]
    fn builds_anthropic_request_with_injected_oauth_bearer() {
        let credential = AccountCredential::Oauth {
            account_uuid: "uuid-a".into(),
            access_token: "at-a".into(),
            refresh_token: "rt-a".into(),
            expires_at_ms: 0,
            tier: None,
            last_refresh_ms: None,
            login_expires_at_ms: None,
        };
        let (req, base) = prober().build(&credential).unwrap();
        assert_eq!(req.path, "/v1/messages");
        assert_eq!(base, "http://anthropic.invalid");
        assert_eq!(
            req.headers
                .get(http::header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok()),
            Some("Bearer at-a"),
            "oauth credential injected as Bearer"
        );
        assert!(
            req.headers.get(anthropic::X_API_KEY).is_none(),
            "no x-api-key leaked for oauth"
        );
        assert_eq!(
            req.headers
                .get("anthropic-beta")
                .and_then(|v| v.to_str().ok()),
            Some(OAUTH_BETA),
            "a subscription token needs the oauth beta"
        );
    }

    #[test]
    fn builds_anthropic_request_with_injected_api_key() {
        let credential = AccountCredential::Apikey {
            api_key: "sk-ant-test".into(),
        };
        let (req, _) = prober().build(&credential).unwrap();
        assert_eq!(
            req.headers
                .get(anthropic::X_API_KEY)
                .and_then(|v| v.to_str().ok()),
            Some("sk-ant-test"),
            "apikey credential injected as x-api-key"
        );
    }

    #[test]
    fn builds_codex_request_via_codex_provider() {
        let credential = AccountCredential::Codex {
            account_id: "acct-a".into(),
            access_token: "at-codex".into(),
            refresh_token: "rt-codex".into(),
            expires_at_ms: 0,
            last_refresh_ms: None,
        };
        let (req, base) = prober().build(&credential).unwrap();
        assert_eq!(base, "http://codex.invalid", "codex endpoint");
        assert_eq!(
            req.headers
                .get(http::header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok()),
            Some("Bearer at-codex"),
        );
        assert_eq!(
            req.headers
                .get("chatgpt-account-id")
                .and_then(|v| v.to_str().ok()),
            Some("acct-a"),
        );
    }

    #[test]
    fn probes_use_the_small_tier_aliases_not_pinned_or_main_models() {
        // Anthropic: the catalog's `haiku` owner, never the retired 3.5 pin.
        let model = anthropic_probe_model();
        let owner = crate::catalog::catalog("", "")
            .into_iter()
            .find(|m| m.aliases.iter().any(|a| a == "haiku"))
            .expect("catalog carries a haiku owner");
        assert_eq!(model, owner.id.strip_suffix("[1m]").unwrap_or(&owner.id));
        assert!(model.starts_with("claude-haiku-"), "{model}");
        assert_ne!(model, "claude-3-5-haiku-20241022");

        // Codex: `luna` at low effort, even when the live shape serves the
        // biggest model at the highest effort.
        let codex = Arc::new(CodexProvider::with_shape(
            "http://codex.invalid",
            CodexShape {
                model: "astra".into(),
                client_model: None,
                fast: false,
                effort: Some("max".into()),
            },
        ));
        let prober = ReqwestProber::new(
            reqwest::Client::new(),
            "http://anthropic.invalid".to_string(),
            codex,
        );
        let credential = AccountCredential::Codex {
            account_id: "acct".into(),
            access_token: "at".into(),
            refresh_token: "rt".into(),
            expires_at_ms: u64::MAX,
            last_refresh_ms: None,
        };
        let (req, _) = prober.build(&credential).expect("codex probe builds");
        let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
        let luna = crate::provider::codex::effective_request_meta(
            &serde_json::json!({"model": "luna"}),
            &codex_probe_shape(),
        )
        .0;
        assert_eq!(body["model"], luna.as_str());
        assert!(luna.contains("luna"), "{luna}");
        assert_eq!(body["reasoning"]["effort"], "low");
    }
}
