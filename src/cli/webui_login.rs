//! A single operator-initiated browser login. No listener, browser launch,
//! config write, command-line credentials, inherited logging or token output.
//! The parent can abort until its final "commit" after rechecking the grant.
use std::{net::SocketAddr, path::PathBuf, time::Duration};

use llmux::{
    auth::{
        grok, oauth,
        remote::{compatible, trusted, Challenge, RemoteError},
        AuthError,
    },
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
    ProviderChanged,
    UpgradeRequired,
    BadCallback,
    Provider,
    Duplicate,
    Uncertain,
    Aborted,
}

type Result<T> = std::result::Result<T, Failure>;
impl From<RemoteError> for Failure {
    fn from(err: RemoteError) -> Self {
        match err {
            RemoteError::Unconfigured => Self::Unconfigured,
            RemoteError::GeminiMissing => Self::GeminiMissing,
            RemoteError::BadCallback => Self::BadCallback,
            RemoteError::Provider => Self::Provider,
        }
    }
}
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
    registering: bool,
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
    ) -> Result<Value> {
        let account = if self.provider == Provider::Grok {
            // The daemon's built-in device flow also opens its local browser.
            // Request and poll here so no host desktop is involved.
            let discovery = grok::discover(client).await?;
            grok_login(client, &discovery, pipe).await?
        } else {
            self.browser(client, cfg, pipe).await?
        };
        let warn = matches!(&account.credential, AccountCredential::Gemini{project_id,..} if project_id.is_empty());
        let account = self.commit(client, cfg, account, pipe).await?;
        Ok(if warn {
            json!({"account":account,"warning":"project_unresolved"})
        } else {
            json!({"account":account})
        })
    }

    // Check the running service independently of the console. An old
    // daemon ignores unknown JSON fields and cannot safely register a key.
    async fn require_guards(&self, client: &Client, key: &str) -> Result<()> {
        let endpoint = self
            .endpoint
            .strip_suffix("/inject-account")
            .ok_or(Failure::Unconfigured)?;
        let response = client
            .get(format!("{endpoint}/keys"))
            .timeout(Duration::from_secs(3))
            .header("x-api-key", key)
            .send()
            .await
            .map_err(|_| Failure::Unconfigured)?;
        if response.status() != StatusCode::OK {
            return Err(Failure::Unconfigured);
        }
        let capabilities: Value = response.json().await.map_err(|_| Failure::Unconfigured)?;
        if capabilities["guarded_writes"] != true {
            return Err(Failure::UpgradeRequired);
        }
        Ok(())
    }

    async fn commit<R: AsyncBufRead + Unpin, W: AsyncWrite + Unpin>(
        &self,
        client: &Client,
        original: &Config,
        account: AccountConfig,
        pipe: &mut Pipe<R, W>,
    ) -> Result<String> {
        pipe.send(json!({"ready":true})).await?;
        if pipe.receive().await? != "commit" {
            return Err(Failure::Aborted);
        }
        // Refresh the roster and admin key after the human interaction.
        let fresh = self.load()?;
        if self.provider == Provider::Gemini && !compatible(self.provider, original, &fresh) {
            return Err(Failure::ProviderChanged);
        }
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
        }
        // OpenRouter also needs the daemon's active-backend guard, even
        // though the daemon derives its name.
        payload["web_login_name"] = account.name.clone().into();
        self.require_guards(client, key).await?;
        pipe.registering = true;
        let response = client
            .post(&self.endpoint)
            .timeout(Duration::from_secs(10))
            .header("x-api-key", key)
            .json(&payload)
            .send()
            .await
            .map_err(|_| Failure::Uncertain)?;
        if response.status() == StatusCode::PRECONDITION_FAILED {
            return Err(Failure::ProviderChanged);
        }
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
        } else if data["added"] == true && data["name"] == payload["name"] {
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
        let challenge = Challenge::start(self.provider, cfg, None)?;
        pipe.send(json!({"authorize_url":challenge.url})).await?;
        let callback = pipe.receive().await?;
        if self.provider == Provider::OpenRouter {
            // An OpenRouter exchange creates a long-lived provider key.
            // Check the web grant before minting, then again at registration.
            pipe.send(json!({"authorize_exchange":true})).await?;
            if pipe.receive().await? != "exchange" {
                return Err(Failure::Aborted);
            }
        }
        Ok(challenge.finish(client, cfg, &callback).await?)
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
) -> Result<Value> {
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
        registering: false,
        input: BufReader::new(tokio::io::stdin()),
        output: tokio::io::stdout(),
    };
    let outcome = tokio::time::timeout(Duration::from_secs(320), execute(&mut pipe)).await;
    let frame = match outcome {
        Ok(Ok(receipt)) => receipt,
        Ok(Err(error)) => json!({"error":error}),
        Err(_) if pipe.registering => json!({"error":Failure::Uncertain}),
        Err(_) => json!({"error":Failure::Aborted}),
    };
    let _ = pipe.send(frame).await;
    // Tokio's blocking stdin reader can otherwise delay runtime shutdown.
    std::process::exit(0);
}
#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        http::HeaderMap,
        routing::{get, post},
        Json, Router,
    };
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
            .route("/llmux/keys",get(|| async { Json(json!({"guarded_writes":true})) }))
            .route("/llmux/inject-account",post(move |headers:HeaderMap,Json(body):Json<Value>| async move {
                assert_eq!(headers["x-api-key"],"PRIVATE-rotated");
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
            registering: false,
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
        let mut rotated = fixture;
        rotated["proxy"]["api_key"] = "PRIVATE-rotated".into();
        std::fs::write(&config_path, rotated.to_string()).unwrap();
        browser.get_mut().write_all(b"commit\n").await.unwrap();
        assert_eq!(task.await.unwrap().unwrap(), json!({"account":"old-label"}));
        let (headers, account) = writes_rx.recv().await.unwrap();
        assert_eq!(headers["x-api-key"], "PRIVATE-rotated");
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
    async fn legacy_daemon_never_receives_the_credential_even_after_parent_commit() {
        let (tx, mut received) = tokio::sync::mpsc::channel(1);
        let app = Router::new()
            .route("/llmux/keys", get(|| async { Json(json!({"keys":[]})) }))
            .route(
                "/llmux/inject-account",
                post(move || async move {
                    tx.send(()).await.unwrap();
                    StatusCode::BAD_REQUEST
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint =
            injection_url(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let worker = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let config_path =
            std::env::temp_dir().join(format!("llmux-old-{}.json", oauth::random_b64url_32()));
        std::fs::write(
            &config_path,
            json!({"proxy":{"api_key":"test-fixture"}}).to_string(),
        )
        .unwrap();
        let login = Login {
            provider: Provider::Codex,
            config_path: config_path.clone(),
            endpoint,
        };
        let mut pipe = Pipe {
            registering: false,
            input: &b"commit\n"[..],
            output: Vec::new(),
        };
        let account =
            serde_json::from_value(json!({"name":"sample","type":"codex","account_id":"one",
            "access_token":"dummy-access","refresh_token":"dummy-refresh","expires_at_ms":600}))
            .unwrap();
        let result = login
            .commit(
                &http_client().unwrap(),
                &Config::default(),
                account,
                &mut pipe,
            )
            .await;
        assert!(matches!(result, Err(Failure::UpgradeRequired)));
        assert!(!pipe.registering);
        assert!(received.try_recv().is_err());
        worker.abort();
        std::fs::remove_file(config_path).unwrap();
    }

    #[tokio::test]
    async fn closing_the_handoff_after_ready_cannot_register_an_account() {
        let (writes, mut received) = tokio::sync::mpsc::channel(1);
        let app = Router::new().route(
            "/llmux/inject-account",
            post(move || async move {
                writes.send(()).await.unwrap();
                Json(json!({"ok":true,"name":"sample","added":true,"type":"codex"}))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint =
            injection_url(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let config_path =
            std::env::temp_dir().join(format!("llmux-abort-{}.json", oauth::random_b64url_32()));
        std::fs::write(
            &config_path,
            json!({"proxy":{"api_key":"test-fixture"}}).to_string(),
        )
        .unwrap();
        let login = Login {
            provider: Provider::Codex,
            config_path: config_path.clone(),
            endpoint,
        };
        let account =
            serde_json::from_value(json!({"name":"sample","type":"codex","account_id":"one",
            "access_token":"dummy-access","refresh_token":"dummy-refresh","expires_at_ms":600}))
            .unwrap();
        let (peer, helper) = duplex(2048);
        let (input, output) = tokio::io::split(helper);
        let task = tokio::spawn(async move {
            let mut pipe = Pipe {
                registering: false,
                input: BufReader::new(input),
                output,
            };
            login
                .commit(
                    &http_client().unwrap(),
                    &Config::default(),
                    account,
                    &mut pipe,
                )
                .await
        });
        let mut browser = BufReader::new(peer);
        let mut line = String::new();
        browser.read_line(&mut line).await.unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&line).unwrap(),
            json!({"ready":true})
        );
        drop(browser);
        let result = tokio::time::timeout(Duration::from_secs(3), task)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(result, Err(Failure::Aborted)));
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
            .route("/llmux/keys",get(|| async { Json(json!({"guarded_writes":true})) }))
            .route("/llmux/inject-account",post(move |Json(body):Json<Value>| async move {
                let mut stored:AccountConfig = serde_json::from_value(body.clone()).unwrap();
                stored.name=body["web_login_name"].as_str().unwrap().to_owned();
                let response = json!({"ok":true,"name":stored.name,"added":true,"type":"grok"});
                writes.send(stored).await.unwrap();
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
            registering: false,
            input: BufReader::new(input),
            output,
        };
        let task = tokio::spawn(async move {
            let client = http_client().unwrap();
            let account = grok_login(&client, &discovery, &mut pipe).await?;
            login
                .commit(&client, &Config::default(), account, &mut pipe)
                .await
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
        assert_eq!(label, "grok:device@example.test");
        assert!(!label.contains("PRIVATE"));
        server.abort();
        std::fs::remove_file(config_path).unwrap();
    }
}
