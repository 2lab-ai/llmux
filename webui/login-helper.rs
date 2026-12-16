//! A single operator-initiated browser login. No listener, browser launch,
//! config write, command-line credentials, inherited logging or token output.
//! The parent can abort until its final "commit" after rechecking the grant.
use std::{net::SocketAddr, path::PathBuf, time::Duration};

use llmux::{
    auth::{codex, gemini, grok, oauth, openrouter, profile, AuthError},
    cli::login,
    config::{self, AccountConfig, AccountCredential, Config},
    proxy::{logging::mask_credentials, login::LoginProvider as Provider},
};
use reqwest::{Client, StatusCode};
use serde_json::{json, Value};
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
};

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum Failure {
    Unconfigured,
    GeminiMissing,
    BadCallback,
    Provider,
    Duplicate,
    Uncertain,
    Aborted,
}

type Result<T> = std::result::Result<T, Failure>;
impl From<AuthError> for Failure {
    fn from(_: AuthError) -> Self {
        Self::Provider
    }
}
impl From<std::io::Error> for Failure {
    fn from(_: std::io::Error) -> Self {
        Self::Aborted
    }
}

struct Pipe<R, W> {
    input: R,
    output: W,
}

impl<R: AsyncBufRead + Unpin, W: AsyncWrite + Unpin> Pipe<R, W> {
    async fn send(&mut self, frame: Value) -> Result<()> {
        self.output
            .write_all(format!("{frame}\n").as_bytes())
            .await?;
        self.output.flush().await?;
        Ok(())
    }

    async fn receive(&mut self) -> Result<String> {
        let mut line = String::new();
        (&mut self.input).take(8193).read_line(&mut line).await?;
        if line.pop() != Some('\n') {
            return Err(Failure::Aborted);
        }
        Ok(line)
    }
}

fn injection_url(raw: &str) -> Result<String> {
    let addr: SocketAddr = raw
        .strip_prefix("http://")
        .ok_or(Failure::Unconfigured)?
        .trim_end_matches('/')
        .parse()
        .map_err(|_| Failure::Unconfigured)?;
    if !addr.ip().is_loopback() || addr.port() == 0 {
        return Err(Failure::Unconfigured);
    }
    Ok(format!("http://{addr}/llmux/inject-account"))
}

fn http_client() -> Result<Client> {
    Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|_| Failure::Unconfigured)
}

// A new credential must not travel to a custom issuer, profile or backend.
fn trusted(provider: Provider, cfg: &Config) -> bool {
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

struct Login {
    provider: Provider,
    config_path: PathBuf,
    endpoint: String,
}

async fn grok_login<R: AsyncBufRead + Unpin, W: AsyncWrite + Unpin>(
    client: &Client,
    discovery: &grok::GrokDiscovery,
    pipe: &mut Pipe<R, W>,
) -> Result<AccountConfig> {
    let device = grok::request_device_code(client, discovery).await?;
    let url = device.open_url();
    if url.contains(&device.device_code) || device.user_code == device.device_code {
        return Err(Failure::Provider);
    }
    pipe.send(json!({"verification_uri":url,"user_code":device.user_code}))
        .await?;
    let bundle = tokio::select! {
        result = grok::poll_token(client,&discovery.token_endpoint,&device) => result?,
        _ = pipe.receive() => return Err(Failure::Aborted),
    };
    Ok(grok::account_from_bundle(
        &bundle,
        &discovery.token_endpoint,
    )?)
}

impl Login {
    fn load(&self) -> Result<Config> {
        if !self.config_path.is_absolute() {
            return Err(Failure::Unconfigured);
        }
        let cfg = config::load_path(&self.config_path).map_err(|_| Failure::Unconfigured)?;
        if !trusted(self.provider, &cfg)
            || cfg
                .proxy
                .api_key
                .as_deref()
                .is_none_or(|k| k.trim().is_empty())
        {
            return Err(Failure::Unconfigured);
        }
        Ok(cfg)
    }

    async fn run<R: AsyncBufRead + Unpin, W: AsyncWrite + Unpin>(
        &self,
        client: &Client,
        cfg: &Config,
        pipe: &mut Pipe<R, W>,
    ) -> Result<String> {
        let account = if self.provider == Provider::Grok {
            // The daemon's built-in device flow also opens its local browser.
            // Request and poll here so no host desktop is involved.
            let discovery = grok::discover(client).await?;
            grok_login(client, &discovery, pipe).await?
        } else {
            self.browser(client, cfg, pipe).await?
        };
        self.commit(client, account, pipe).await
    }

    async fn commit<R: AsyncBufRead + Unpin, W: AsyncWrite + Unpin>(
        &self,
        client: &Client,
        account: AccountConfig,
        pipe: &mut Pipe<R, W>,
    ) -> Result<String> {
        pipe.send(json!({"ready":true})).await?;
        if pipe.receive().await? != "commit" {
            return Err(Failure::Aborted);
        }
        // Refresh the roster and admin key after the human interaction.
        let fresh = self.load()?;
        let key = fresh
            .proxy
            .api_key
            .as_deref()
            .ok_or(Failure::Unconfigured)?;
        let name = expected_name(&fresh, &account)?;
        let mut payload = serde_json::to_value(&account).map_err(|_| Failure::Provider)?;
        if !matches!(account.credential, AccountCredential::OpenRouter { .. }) {
            // Older daemons ignore web_login_name and upsert by name when
            // the ID is new. A second operator can claim the human label
            // after this read. Give that fallback 132 independent random bits,
            // even for re-login (the old row could also be removed meanwhile).
            let random = oauth::random_b64url_32();
            let prefix = &account.name[..account.name.floor_char_boundary(489)];
            payload["name"] = format!("{prefix}~{}", &random[..22]).into();
            payload["web_login_name"] = account.name.clone().into();
        }
        let response = client
            .post(&self.endpoint)
            .timeout(Duration::from_secs(10))
            .header("x-api-key", key)
            .json(&payload)
            .send()
            .await
            .map_err(|_| Failure::Uncertain)?;
        if response.status() == StatusCode::CONFLICT {
            return Err(Failure::Duplicate);
        }
        if response.status() != StatusCode::OK {
            return Err(Failure::Uncertain);
        }
        let data: Value = response.json().await.map_err(|_| Failure::Uncertain)?;
        let resolved = if data["added"] == false {
            // Another login of this very identity may have won the race.
            // Both versions retain its established name (including any old
            // suffix). Never accept an arbitrary label from an acknowledgment.
            let latest = self.load().map_err(|_| Failure::Uncertain)?;
            let stored = expected_name(&latest, &account).map_err(|_| Failure::Uncertain)?;
            if !latest.accounts.iter().any(|row| row.name == stored) {
                return Err(Failure::Uncertain);
            }
            stored
        } else if data["added"] == true
            && payload["web_login_name"].is_string()
            && data["name"] == payload["name"]
        {
            payload["name"]
                .as_str()
                .ok_or(Failure::Uncertain)?
                .to_owned()
        } else {
            if fresh.accounts.iter().any(|row| row.name == name) {
                return Err(Failure::Uncertain);
            }
            name
        };
        receipt(&data, account.credential.kind(), &resolved)?;
        Ok(resolved)
    }

    async fn browser<R: AsyncBufRead + Unpin, W: AsyncWrite + Unpin>(
        &self,
        client: &Client,
        cfg: &Config,
        pipe: &mut Pipe<R, W>,
    ) -> Result<AccountConfig> {
        // Any high port is valid for Claude/OpenRouter. Never bind a server
        // port on behalf of a remote browser.
        let redirect = match self.provider {
            Provider::Codex => format!(
                "http://localhost:{}{}",
                codex::CODEX_CALLBACK_PORTS[0],
                codex::CODEX_CALLBACK_PATH
            ),
            Provider::Gemini => format!(
                "http://localhost:{}{}",
                gemini::GEMINI_CALLBACK_PORT,
                gemini::GEMINI_CALLBACK_PATH
            ),
            Provider::Claude | Provider::OpenRouter => {
                let port = 49152 + getrandom::u32().map_err(|_| Failure::Unconfigured)? % 16384;
                format!("http://localhost:{port}/callback")
            }
            Provider::Grok => return Err(Failure::Unconfigured),
        };
        let pkce = oauth::PkcePair::generate();
        let state = oauth::random_b64url_32();
        let google = || {
            cfg.gemini
                .oauth_client()
                .map_err(|_| Failure::GeminiMissing)
        };
        let url = match self.provider {
            Provider::Claude => oauth::authorize_url(&pkce, &state, &redirect),
            Provider::Codex => codex::codex_authorize_url(&pkce, &state, &redirect),
            Provider::Gemini => gemini::gemini_authorize_url(&google()?, &state, &redirect),
            Provider::OpenRouter => openrouter::authorize_url(&pkce.challenge, &redirect),
            Provider::Grok => return Err(Failure::Unconfigured),
        };
        pipe.send(json!({"authorize_url":url})).await?;
        let expected = (self.provider != Provider::OpenRouter).then_some(state.as_str());
        let code = oauth::remote_callback_code(&pipe.receive().await?, &redirect, expected)
            .map_err(|_| Failure::BadCallback)?;
        match self.provider {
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
                login::claude_account(tokens, profile).map_err(|_| Failure::Provider)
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
                let tokens = gemini::exchange_gemini_code(
                    client,
                    &google()?,
                    &cfg.gemini.token_url,
                    &code,
                    &redirect,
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
            Provider::Grok => Err(Failure::Unconfigured),
        }
    }
}

// The daemon upserts by identity, falling back to the name. A name
// collision alone must never replace another credential, including API keys.
fn expected_name(cfg: &Config, account: &AccountConfig) -> Result<String> {
    use AccountCredential::*;
    let secrets = match &account.credential {
        Oauth {
            access_token,
            refresh_token,
            ..
        }
        | Codex {
            access_token,
            refresh_token,
            ..
        }
        | Gemini {
            access_token,
            refresh_token,
            ..
        }
        | Grok {
            access_token,
            refresh_token,
            ..
        } => vec![access_token.as_str(), refresh_token.as_str()],
        OpenRouter { api_key, .. } => vec![api_key.as_str()],
        Apikey { .. } => return Err(Failure::Provider),
    };
    let name = if let OpenRouter { api_key, label } = &account.credential {
        login::openrouter_account_name(cfg, label, api_key)
    } else if let Some(idx) = cfg.find_account(account) {
        let prior = &cfg.accounts[idx];
        if prior.credential.kind() != account.credential.kind()
            || prior.credential.account_uuid().is_none()
            || prior.credential.account_uuid() != account.credential.account_uuid()
        {
            return Err(Failure::Duplicate);
        }
        prior.name.clone()
    } else {
        account.name.clone()
    };
    for label in [&name, &account.name] {
        if label.len() > 512
            || label.trim() != label
            || label.chars().any(char::is_control)
            || mask_credentials(label) != *label
            || label.to_ascii_lowercase().contains("sk-or-")
            || secrets
                .iter()
                .any(|secret| secret.trim().is_empty() || label.contains(secret))
            || cfg
                .proxy
                .api_key
                .as_deref()
                .is_some_and(|key| label.contains(key))
        {
            return Err(Failure::Provider);
        }
    }
    if name.is_empty() {
        return Err(Failure::Provider);
    }
    Ok(name)
}

fn receipt(reply: &Value, kind: &str, name: &str) -> Result<()> {
    if reply["ok"] != true
        || reply["name"] != name
        || reply["type"] != kind
        || !reply["added"].is_boolean()
    {
        return Err(Failure::Uncertain);
    }
    Ok(())
}

async fn execute<R: AsyncBufRead + Unpin, W: AsyncWrite + Unpin>(
    pipe: &mut Pipe<R, W>,
) -> Result<String> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let [name, daemon] = args.as_slice() else {
        return Err(Failure::Unconfigured);
    };
    let login = Login {
        provider: Provider::parse(name)
            .filter(|p| p.as_str() == name)
            .ok_or(Failure::Unconfigured)?,
        config_path: std::env::var_os(config::CONFIG_ENV)
            .ok_or(Failure::Unconfigured)?
            .into(),
        endpoint: injection_url(daemon)?,
    };
    login.run(&http_client()?, &login.load()?, pipe).await
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    // Errors are closed enums. Panic text or an upstream body must never reach
    // the service journal. Always bound orphan lifetime, even on a stuck stdin.
    std::panic::set_hook(Box::new(|_| {}));
    let mut pipe = Pipe {
        input: BufReader::new(tokio::io::stdin()),
        output: tokio::io::stdout(),
    };
    let outcome = tokio::time::timeout(Duration::from_secs(320), execute(&mut pipe)).await;
    let frame = match outcome {
        Ok(Ok(account)) => json!({"account":account}),
        Ok(Err(error)) => json!({"error":error}),
        Err(_) => json!({"error":Failure::Aborted}),
    };
    let _ = pipe.send(frame).await;
    // Tokio's blocking stdin reader can otherwise delay runtime shutdown.
    std::process::exit(0);
}
#[cfg(test)]
mod tests {
    use super::*;
    use axum::{http::HeaderMap, routing::post, Json, Router};
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
    use sha2::{Digest, Sha256};
    use std::collections::HashMap;
    use tokio::io::duplex;

    #[test]
    fn only_explicit_loopback_daemon_and_issuer_defaults_are_allowed() {
        for bad in [
            "http://localhost:3456",
            "https://remote.example",
            "http://127.0.0.1:3456/path",
            "http://127.0.0.1:3456?redirect=foo",
            "http://local@127.0.0.1:3456",
            "http://127.0.0.1:3456#inject",
            "http://0.0.0.0:3456",
        ] {
            assert!(injection_url(bad).is_err());
        }
        assert_eq!(
            injection_url("http://127.0.0.1:3456/").unwrap(),
            "http://127.0.0.1:3456/llmux/inject-account"
        );
        assert!(injection_url("http://[::1]:3456").is_ok());
        let mut cfg = Config::default();
        assert!(trusted(Provider::Codex, &cfg));
        cfg.codex.token_url = "http://elsewhere.test/token".into();
        assert!(!trusted(Provider::Codex, &cfg));
        cfg.upstream = "https://example.test".into();
        assert!(!trusted(Provider::Claude, &cfg));
    }

    #[test]
    fn collisions_and_forged_receipts_fail_closed() {
        let account = |id: &str| AccountConfig {
            name: "codex:new".into(),
            credential: AccountCredential::Codex {
                access_token: "PRIVATE-access".into(),
                refresh_token: "PRIVATE-refresh".into(),
                account_id: id.into(),
                expires_at_ms: 10,
                last_refresh_ms: None,
            },
        };
        let mut cfg = Config::default();
        cfg.accounts.push(account("one"));
        assert!(expected_name(&cfg, &account("two")).is_err());
        cfg.accounts[0].credential = AccountCredential::Apikey {
            api_key: "PRIVATE".into(),
        };
        assert!(expected_name(&cfg, &account("one")).is_err());
        for bad in [
            json!({"ok":true,"type":"codex","name":"other","added":true}),
            json!({"ok":false,"type":"codex","name":"codex:new","added":true}),
            json!({"ok":true,"type":"oauth","name":"codex:new","added":true}),
            json!({"ok":true,"type":"codex","name":"codex:new"}),
        ] {
            assert!(receipt(&bad, "codex", "codex:new").is_err());
        }
    }

    // Only the in-process test supplies a loopback token endpoint. The deployed
    // binary has no alternate issuer, test flag or arbitrary-token input.
    #[tokio::test]
    async fn codex_exchange_checks_pkce_and_commits_once_under_the_established_name() {
        let (forms, mut received) = tokio::sync::mpsc::channel(2);
        let (writes, mut writes_rx) = tokio::sync::mpsc::channel(2);
        let app = Router::new()
            .route("/token",post(move |body:String| async move {
                forms.send(body).await.unwrap();
                let jwt = URL_SAFE_NO_PAD.encode(json!({"email":"name@example.test","https://api.openai.com/auth":{"chatgpt_account_id":"stable-id"}}).to_string());
                Json(json!({"id_token":format!("header.{jwt}.signature"),"access_token":"PRIVATE-access","refresh_token":"PRIVATE-refresh","expires_in":3600}))
            }))
            .route("/llmux/inject-account",post(move |headers:HeaderMap,Json(body):Json<Value>| async move {
                writes.send((headers,body)).await.unwrap();
                Json(json!({"ok":true,"name":"old-label","added":false,"type":"codex","access_token_masked":"PRIVATE"}))
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let config_path =
            std::env::temp_dir().join(format!("llmux-login-{}.json", oauth::random_b64url_32()));
        let fixture = json!({"proxy":{"api_key":"PRIVATE-admin"},"accounts":[{"name":"old-label","type":"codex",
            "account_id":"stable-id","access_token":"old","refresh_token":"old","expires_at_ms":0}]});
        std::fs::write(&config_path, fixture.to_string()).unwrap();
        let login = Login {
            provider: Provider::Codex,
            config_path: config_path.clone(),
            endpoint: injection_url(&base).unwrap(),
        };
        let mut cfg = login.load().unwrap();
        cfg.codex.token_url = format!("{base}/token");
        let (peer, helper) = duplex(16384);
        let (input, output) = tokio::io::split(helper);
        let mut pipe = Pipe {
            input: BufReader::new(input),
            output,
        };
        let task =
            tokio::spawn(async move { login.run(&http_client().unwrap(), &cfg, &mut pipe).await });
        let mut browser = BufReader::new(peer);
        let mut reply = String::new();
        browser.read_line(&mut reply).await.unwrap();
        let start: Value = serde_json::from_str(&reply).unwrap();
        let url = reqwest::Url::parse(start["authorize_url"].as_str().unwrap()).unwrap();
        assert_eq!(url.host_str(), Some("auth.openai.com"));
        let params: HashMap<_, _> = url.query_pairs().collect();
        assert_eq!(
            params["redirect_uri"],
            "http://localhost:1455/auth/callback"
        );
        assert!(!reply.contains("PRIVATE"));
        let callback = format!(
            "{}?code=one%2Btwo&state={}\n",
            params["redirect_uri"], params["state"]
        );
        browser
            .get_mut()
            .write_all(callback.as_bytes())
            .await
            .unwrap();
        reply.clear();
        browser.read_line(&mut reply).await.unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&reply).unwrap(),
            json!({"ready":true})
        );
        let mut form = reqwest::Url::parse("http://localhost").unwrap();
        form.set_query(Some(&received.recv().await.unwrap()));
        let sent: HashMap<_, _> = form.query_pairs().collect();
        assert_eq!(sent["code"], "one+two");
        assert_eq!(sent["redirect_uri"], params["redirect_uri"]);
        assert_eq!(
            URL_SAFE_NO_PAD.encode(Sha256::digest(sent["code_verifier"].as_bytes())),
            params["code_challenge"]
        );
        assert!(!url.as_str().contains(&*sent["code_verifier"]));
        assert!(writes_rx.try_recv().is_err());
        browser.get_mut().write_all(b"commit\n").await.unwrap();
        assert_eq!(task.await.unwrap().unwrap(), "old-label");
        let (headers, account) = writes_rx.recv().await.unwrap();
        assert_eq!(headers["x-api-key"], "PRIVATE-admin");
        assert_eq!(account["account_id"], "stable-id");
        assert_eq!(account["web_login_name"], "codex:name@example.test");
        let wire = account["name"].as_str().unwrap();
        let suffix = wire.strip_prefix("codex:name@example.test~").unwrap();
        assert_eq!(suffix.len(), 22);
        assert!(suffix
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-'));
        assert!(!wire.contains("PRIVATE"));
        assert_eq!(account["type"], "codex");
        assert_eq!(account["access_token"], "PRIVATE-access");
        assert_eq!(account["refresh_token"], "PRIVATE-refresh");
        assert!(writes_rx.try_recv().is_err());
        assert!(received.try_recv().is_err());
        server.abort();
        std::fs::remove_file(config_path).unwrap();
    }

    #[tokio::test]
    async fn grok_device_poll_stays_private_and_waits_for_commit() {
        let (writes, mut received) = tokio::sync::mpsc::channel(2);
        let app = Router::new()
            .route("/device",post(|| async {
                Json(json!({"device_code":"PRIVATE-device","user_code":"OK-12",
                    "verification_uri":"https://accounts.x.ai/device","expires_in":90}))
            }))
            .route("/poll",post(|body:String| async move {
                assert!(body.contains("device_code=PRIVATE-device"));
                let claims = URL_SAFE_NO_PAD.encode(json!({"email":"device@example.test","sub":"stable-device"}).to_string());
                Json(json!({"id_token":format!("header.{claims}.signature"),"access_token":"PRIVATE-access","refresh_token":"PRIVATE-refresh","expires_in":3600}))
            }))
            .route("/llmux/inject-account",post(move |Json(body):Json<Value>| async move {
                // An old daemon does not understand web_login_name.
                let old:AccountConfig = serde_json::from_value(body).unwrap();
                let response = json!({"ok":true,"name":old.name,"added":true,"type":"grok"});
                writes.send(old).await.unwrap();
                Json(response)
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let config_path =
            std::env::temp_dir().join(format!("llmux-device-{}.json", oauth::random_b64url_32()));
        std::fs::write(
            &config_path,
            json!({"proxy":{"api_key":"PRIVATE-admin"}}).to_string(),
        )
        .unwrap();
        let login = Login {
            provider: Provider::Grok,
            config_path: config_path.clone(),
            endpoint: injection_url(&base).unwrap(),
        };
        let discovery = grok::GrokDiscovery {
            device_authorization_endpoint: format!("{base}/device"),
            token_endpoint: format!("{base}/poll"),
        };
        let (peer, helper) = duplex(16384);
        let (input, output) = tokio::io::split(helper);
        let mut pipe = Pipe {
            input: BufReader::new(input),
            output,
        };
        let task = tokio::spawn(async move {
            let client = http_client().unwrap();
            let account = grok_login(&client, &discovery, &mut pipe).await?;
            login.commit(&client, account, &mut pipe).await
        });
        let mut browser = BufReader::new(peer);
        let mut line = String::new();
        browser.read_line(&mut line).await.unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&line).unwrap(),
            json!({"verification_uri":"https://accounts.x.ai/device","user_code":"OK-12"})
        );
        line.clear();
        browser.read_line(&mut line).await.unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&line).unwrap(),
            json!({"ready":true})
        );
        assert!(received.try_recv().is_err());
        browser.get_mut().write_all(b"commit\n").await.unwrap();
        let label = task.await.unwrap().unwrap();
        let saved = received.recv().await.unwrap();
        assert_eq!(saved.name, label);
        assert_eq!(saved.credential.account_uuid(), Some("stable-device"));
        assert_eq!(saved.credential.kind(), "grok");
        assert!(label.starts_with("grok:device@example.test~"));
        assert!(!label.contains("PRIVATE"));
        server.abort();
        std::fs::remove_file(config_path).unwrap();
    }
}
