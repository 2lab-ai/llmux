//! Browser authorization shared by the WebUI helper and scoped Islands sessions.
//! No browser, callbacks or credentials are written to disk by this module.
use super::{codex, gemini, oauth, openrouter, profile, AuthError};
use crate::{
    cli::login,
    config::{AccountConfig, AccountCredential, Config},
    proxy::login::LoginProvider as Provider,
};
use reqwest::Client;

#[derive(Debug, PartialEq, Eq)]
pub enum RemoteError {
    Unconfigured,
    GeminiMissing,
    BadCallback,
    Provider,
}
impl From<AuthError> for RemoteError {
    fn from(_: AuthError) -> Self {
        Self::Provider
    }
}

pub fn trusted(provider: Provider, cfg: &Config) -> bool {
    let defaults = Config::default();
    match provider {
        Provider::Claude => cfg.upstream == defaults.upstream,
        Provider::Codex => {
            cfg.codex.token_url == defaults.codex.token_url
                && cfg.codex.upstream == defaults.codex.upstream
        }
        Provider::Gemini => {
            cfg.gemini.token_url == defaults.gemini.token_url
                && cfg.gemini.upstream == defaults.gemini.upstream
        }
        Provider::OpenRouter => cfg.openrouter.upstream == defaults.openrouter.upstream,
        Provider::Grok => cfg.grok.upstream == defaults.grok.upstream,
    }
}

/// Verify the active daemon and saved settings independently. A Gemini
/// refresh token is bound to the OAuth client used at authorization.
pub fn compatible(provider: Provider, active: &Config, saved: &Config) -> bool {
    if !trusted(provider, active) || !trusted(provider, saved) {
        return false;
    }
    if provider != Provider::Gemini {
        return true;
    }
    matches!((active.gemini.oauth_client(),saved.gemini.oauth_client()),(Ok(a),Ok(b)) if a.id==b.id && a.secret==b.secret)
}

/// Challenge material stays with the issuer. Only the public URL leaves it.
pub struct Challenge {
    provider: Provider,
    pkce: oauth::PkcePair,
    state: String,
    redirect: String,
    pub url: String,
}

impl Challenge {
    pub fn start(provider: Provider, cfg: &Config, port: Option<u16>) -> Result<Self, RemoteError> {
        match (provider, port) {
            (_, None) | (Provider::Claude, Some(49152..=65535)) => {}
            (Provider::Codex, Some(n)) if codex::CODEX_CALLBACK_PORTS.contains(&n) => {}
            (Provider::Gemini, Some(gemini::GEMINI_CALLBACK_PORT)) => {}
            _ => return Err(RemoteError::BadCallback),
        }
        // Any high port is valid for Claude/OpenRouter. Never bind a server
        // port on behalf of a remote browser.
        let redirect = match provider {
            Provider::Codex => format!(
                "http://localhost:{}{}",
                port.unwrap_or(codex::CODEX_CALLBACK_PORTS[0]),
                codex::CODEX_CALLBACK_PATH
            ),
            Provider::Gemini => format!(
                "http://localhost:{}{}",
                gemini::GEMINI_CALLBACK_PORT,
                gemini::GEMINI_CALLBACK_PATH
            ),
            Provider::Claude | Provider::OpenRouter => {
                let port = match port {
                    Some(n) => n,
                    None => {
                        49152
                            + (getrandom::u32().map_err(|_| RemoteError::Unconfigured)? % 16384)
                                as u16
                    }
                };
                format!("http://localhost:{port}/callback")
            }
            Provider::Grok => return Err(RemoteError::Unconfigured),
        };
        Self::with_redirect(provider, cfg, redirect)
    }

    /// The server constructs the hosted return. Keep each provider on its
    /// fixed callback path; never accept a browser-supplied return address.
    /// The legacy Claude code page remains available to explicit old clients.
    pub fn web(provider: Provider, cfg: &Config, redirect: &str) -> Result<Self, RemoteError> {
        let uri = reqwest::Url::parse(redirect).map_err(|_| RemoteError::Unconfigured)?;
        let allowed = match provider {
            Provider::Claude => {
                uri.path() == "/oauth/claude"
                    || redirect == "https://platform.claude.com/oauth/code/callback"
            }
            Provider::Gemini => uri.path() == "/oauth/gemini",
            Provider::OpenRouter => {
                uri.path()
                    .strip_prefix("/oauth/openrouter/")
                    .is_some_and(|nonce| {
                        nonce.len() == 43
                            && nonce
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
                    })
            }
            _ => false,
        };
        if !allowed
            || uri.scheme() != "https"
            || uri.host_str().is_none()
            || !uri.username().is_empty()
            || uri.password().is_some()
            || uri.query().is_some()
            || uri.fragment().is_some()
            || uri.as_str() != redirect
        {
            return Err(RemoteError::Unconfigured);
        }
        Self::with_redirect(provider, cfg, redirect.to_owned())
    }

    fn with_redirect(
        provider: Provider,
        cfg: &Config,
        redirect: String,
    ) -> Result<Self, RemoteError> {
        let pkce = oauth::PkcePair::generate();
        let state = oauth::random_b64url_32();
        let google = || {
            cfg.gemini
                .oauth_client()
                .map_err(|_| RemoteError::GeminiMissing)
        };
        let url = match provider {
            Provider::Claude => oauth::authorize_url(&pkce, &state, &redirect),
            Provider::Codex => codex::codex_authorize_url(&pkce, &state, &redirect),
            Provider::Gemini => format!(
                "{}&code_challenge={}&code_challenge_method=S256",
                gemini::gemini_authorize_url(&google()?, &state, &redirect),
                pkce.challenge
            ),
            Provider::OpenRouter => openrouter::authorize_url(&pkce.challenge, &redirect),
            Provider::Grok => return Err(RemoteError::Unconfigured),
        };

        Ok(Self {
            provider,
            pkce,
            state,
            redirect,
            url,
        })
    }

    pub async fn finish(
        self,
        client: &Client,
        cfg: &Config,
        callback: &str,
    ) -> Result<AccountConfig, RemoteError> {
        let Self {
            provider,
            pkce,
            state,
            redirect,
            ..
        } = self;
        let expected = (provider != Provider::OpenRouter).then_some(state.as_str());
        let code = oauth::remote_callback_code(callback, &redirect, expected)
            .map_err(|_| RemoteError::BadCallback)?;
        match provider {
            Provider::Claude => {
                let tokens = oauth::exchange_code_with_state(
                    client,
                    oauth::TOKEN_URL,
                    &code,
                    expected,
                    &pkce,
                    &redirect,
                )
                .await?;
                let profile =
                    profile::fetch_profile(client, &cfg.upstream, &tokens.access_token).await?;
                login::claude_account(tokens, profile).map_err(|_| RemoteError::Provider)
            }
            Provider::Codex => Ok(codex::finish_codex_login(
                client,
                &cfg.codex.token_url,
                &code,
                &redirect,
                &pkce,
            )
            .await?),
            Provider::Gemini => {
                let tokens = gemini::exchange_gemini_with_pkce(
                    client,
                    &cfg.gemini
                        .oauth_client()
                        .map_err(|_| RemoteError::GeminiMissing)?,
                    &cfg.gemini.token_url,
                    &code,
                    &redirect,
                    Some(&pkce.verifier),
                )
                .await?;
                let (account, _) = gemini::finish_gemini_login(
                    client,
                    tokens,
                    &cfg.gemini.upstream,
                    &cfg.gemini.user_agent,
                )
                .await?;
                Ok(account)
            }
            Provider::OpenRouter => {
                let api_key =
                    openrouter::exchange_code(client, openrouter::KEYS_URL, &code, &pkce.verifier)
                        .await?;
                let label = openrouter::fetch_key_label(client, openrouter::KEY_INFO_URL, &api_key)
                    .await
                    .filter(|v| !login::label_is_key_shaped(v) && !v.contains(&api_key))
                    .unwrap_or_default();
                Ok(AccountConfig {
                    name: String::new(),
                    credential: AccountCredential::OpenRouter { api_key, label },
                })
            }
            Provider::Grok => Err(RemoteError::Unconfigured),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn managed_browser_login_binds_the_loopback_return_to_a_private_per_attempt_challenge() {
        let mut cfg = Config::default();
        cfg.gemini.client_id = Some("test-client-id".into());
        cfg.gemini.client_secret = Some("private-test-client-secret".into());
        for provider in [Provider::Claude, Provider::Codex, Provider::Gemini] {
            let c = Challenge::start(provider, &cfg, None).unwrap();
            let url = reqwest::Url::parse(&c.url).unwrap();
            let params: std::collections::HashMap<_, _> = url.query_pairs().collect();
            assert_eq!(params["code_challenge"], c.pkce.challenge);
            assert_eq!(params["code_challenge_method"], "S256");
            assert!(!c.url.contains(&c.pkce.verifier));
            assert!(!c.url.contains("private-test-client-secret"));
            let port = reqwest::Url::parse(&c.redirect).unwrap().port().unwrap();
            let other = Challenge::start(provider, &cfg, Some(port)).unwrap();
            assert_eq!(c.redirect, other.redirect);
            assert_ne!(c.state, other.state);
            assert_ne!(c.pkce.challenge, other.pkce.challenge);
            let bad = format!("{}?state={}&code=ignored", c.redirect, other.state);
            assert_eq!(
                c.finish(&reqwest::Client::new(), &cfg, &bad)
                    .await
                    .unwrap_err(),
                RemoteError::BadCallback
            );
        }
    }

    #[test]
    fn gemini_client_must_be_the_same_at_commit() {
        let mut prior = Config::default();
        prior.gemini.client_id = Some("client-a".into());
        prior.gemini.client_secret = Some("secret-a".into());
        let mut next = prior.clone();
        assert!(compatible(Provider::Gemini, &prior, &next));
        next.gemini.client_secret = Some("secret-b".into());
        let secret_override =
            std::env::var("LLMUX_GEMINI_CLIENT_SECRET").is_ok_and(|s| !s.trim().is_empty());
        assert_eq!(compatible(Provider::Gemini, &prior, &next), secret_override);
        next.gemini.client_secret = prior.gemini.client_secret.clone();
        next.gemini.client_id = Some("client-b".into());
        // An environment override applies to both configurations.
        let overridden =
            std::env::var("LLMUX_GEMINI_CLIENT_ID").is_ok_and(|s| !s.trim().is_empty());
        assert_eq!(compatible(Provider::Gemini, &prior, &next), overridden);
        assert!(compatible(Provider::Claude, &prior, &next));
    }

    #[tokio::test]
    async fn remote_gemini_exchange_posts_the_original_redirect_and_pkce_verifier() {
        use axum::{routing::post, Router};
        use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
        use sha2::{Digest, Sha256};
        use std::collections::HashMap;
        let (send, mut received) = tokio::sync::mpsc::channel(1);
        let app = Router::new().route(
            "/token",
            post(move |body: String| async move {
                send.send(body).await.unwrap();
                http::StatusCode::BAD_REQUEST
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut cfg = Config::default();
        cfg.gemini.client_id = Some("test-client-id".into());
        cfg.gemini.client_secret = Some("test-secret".into());
        cfg.gemini.token_url = format!("http://{}/token", listener.local_addr().unwrap());
        let worker = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let challenge = Challenge::start(Provider::Gemini, &cfg, None).unwrap();
        let authorization = reqwest::Url::parse(&challenge.url).unwrap();
        let params: HashMap<_, _> = authorization.query_pairs().collect();
        let callback = format!(
            "{}?code=synthetic&state={}",
            params["redirect_uri"], params["state"]
        );
        let client = Client::builder().no_proxy().build().unwrap();
        assert!(matches!(
            challenge.finish(&client, &cfg, &callback).await,
            Err(RemoteError::Provider)
        ));
        let mut form = reqwest::Url::parse("http://localhost").unwrap();
        form.set_query(Some(&received.try_recv().unwrap()));
        let sent: HashMap<_, _> = form.query_pairs().collect();
        assert_eq!(sent["redirect_uri"], params["redirect_uri"]);
        assert_eq!(
            URL_SAFE_NO_PAD.encode(Sha256::digest(sent["code_verifier"].as_bytes())),
            params["code_challenge"]
        );
        worker.abort();
    }

    #[test]
    fn hosted_openrouter_return_is_confined_to_one_https_path() {
        let token = "q".repeat(43);
        let path = format!("https://web.example.test/oauth/openrouter/{token}");
        let c = Challenge::web(Provider::OpenRouter, &Config::default(), &path).unwrap();
        let url = reqwest::Url::parse(&c.url).unwrap();
        let query: std::collections::HashMap<_, _> = url.query_pairs().collect();
        assert_eq!(query["callback_url"], path);
        assert_eq!(query["code_challenge"], c.pkce.challenge);
        for invalid in [
            path.replace("https:", "http:"),
            path.replace("web.", "user@web."),
            path.replace("openrouter", "other"),
            path.replace(&token, "short"),
            format!("{path}?next=/"),
            format!("{path}#x"),
        ] {
            assert!(Challenge::web(Provider::OpenRouter, &Config::default(), &invalid).is_err());
        }
    }

    #[tokio::test]
    async fn hosted_challenges_pin_the_redirect_and_refuse_a_different_login_before_exchange() {
        let mut cfg = Config::default();
        cfg.gemini.client_id = Some("web-client".to_owned());
        cfg.gemini.client_secret = Some("private-client-secret".to_owned());
        for (provider, target) in [
            (
                Provider::Claude,
                "https://platform.claude.com/oauth/code/callback",
            ),
            (Provider::Claude, "https://web.example.test/oauth/claude"),
            (Provider::Gemini, "https://web.example.test/oauth/gemini"),
        ] {
            let c = Challenge::web(provider, &cfg, target).unwrap();
            let url = reqwest::Url::parse(&c.url).unwrap();
            let query: std::collections::HashMap<_, _> = url.query_pairs().collect();
            assert_eq!(query["redirect_uri"], target);
            assert_eq!(query["code_challenge"], c.pkce.challenge);
            assert_eq!(query["state"], c.state);
            assert!(!c.url.contains("private-client-secret"));
            assert!(!c.url.contains(&c.pkce.verifier));
            let wrong = format!("{target}?code=synthetic&state=wrong");
            assert_eq!(
                c.finish(&Client::new(), &cfg, &wrong).await.unwrap_err(),
                RemoteError::BadCallback
            );
            for invalid in [
                target.replace("https:", "http:"),
                format!("{target}/"),
                format!("{target}?redirect=/"),
                format!("{target}#fragment"),
            ] {
                assert!(Challenge::web(provider, &cfg, &invalid).is_err());
            }
        }
        assert!(Challenge::web(
            Provider::Claude,
            &cfg,
            "https://example.test/oauth/code/callback"
        )
        .is_err());
        assert!(
            Challenge::web(Provider::Codex, &cfg, "https://example.test/oauth/gemini").is_err()
        );
        assert!(Challenge::web(Provider::Grok, &cfg, "https://example.test/oauth/gemini").is_err());
        assert!(matches!(
            Challenge::web(
                Provider::Gemini,
                &Config::default(),
                "https://example.test/oauth/gemini"
            ),
            Err(RemoteError::GeminiMissing)
        ));
    }
}
