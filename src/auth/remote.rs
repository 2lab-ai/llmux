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

pub fn trusted_type(kind: &str, cfg: &Config) -> bool {
    Provider::parse(kind).is_some_and(|p| trusted(p, cfg))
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
    pub fn start(provider: Provider, cfg: &Config) -> Result<Self, RemoteError> {
        Self::start_at(provider, cfg, None)
    }
    pub fn start_at(
        provider: Provider,
        cfg: &Config,
        port: Option<u16>,
    ) -> Result<Self, RemoteError> {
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
            let c = Challenge::start(provider, &cfg).unwrap();
            let url = reqwest::Url::parse(&c.url).unwrap();
            let params: std::collections::HashMap<_, _> = url.query_pairs().collect();
            assert_eq!(params["code_challenge"], c.pkce.challenge);
            assert_eq!(params["code_challenge_method"], "S256");
            assert!(!c.url.contains(&c.pkce.verifier));
            assert!(!c.url.contains("private-test-client-secret"));
            let bad = format!("{}?state=wrong&code=ignored", c.redirect);
            assert_eq!(
                c.finish(&reqwest::Client::new(), &cfg, &bad)
                    .await
                    .unwrap_err(),
                RemoteError::BadCallback
            );
        }
    }
}
