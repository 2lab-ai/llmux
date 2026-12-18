//! A single operator-initiated browser login. No listener, browser launch,
//! config write, command-line credentials, inherited logging or token output.
//! The parent can abort until its final "commit" after rechecking the grant.
use std::{net::SocketAddr, path::PathBuf, time::Duration};

use llmux::{
    auth::{
        codex, grok,
        oauth::PkcePair,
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

// Five minutes for consent, up to fifteen seconds for an accepted return
// and another fifteen for registration. Leave time for pipe startup/cleanup.
const HELPER_SECONDS: u64 = 345;

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum Failure {
    Unconfigured,
    GeminiMissing,
    DeviceUnavailable,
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

fn daemon_address(raw: &str) -> Result<SocketAddr> {
    let addr: SocketAddr = raw
        .strip_prefix("http://")
        .ok_or(Failure::Unconfigured)?
        .trim_end_matches('/')
        .parse()
        .map_err(|_| Failure::Unconfigured)?;
    if !addr.ip().is_loopback() || addr.port() == 0 {
        return Err(Failure::Unconfigured);
    }
    Ok(addr)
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
    endpoint: SocketAddr,
    // Separate from the provider client. Only a same-user Unix socket
    // receives the admin key or a newly-issued subscription.
    registration: Client,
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

// OpenAI Codex device authorization. Only the public user code is shown
// to the initiating browser. The device id and PKCE material stay here.
#[derive(serde::Deserialize)]
struct DeviceChallenge {
    device_auth_id: String,
    #[serde(alias = "usercode")]
    user_code: String,
    interval: Option<Value>,
}

#[derive(serde::Deserialize)]
struct DeviceGrant {
    authorization_code: String,
    code_challenge: String,
    code_verifier: String,
}

fn device_backoff(headers: &http::HeaderMap, interval: Duration) -> Duration {
    let retry = llmux::proxy::forward::parse_retry_after(headers).or_else(|| {
        let raw = headers.get(http::header::RETRY_AFTER)?.to_str().ok()?;
        httpdate::parse_http_date(raw)
            .ok()?
            .duration_since(std::time::SystemTime::now())
            .ok()
    });
    // Remain cancellable. A longer delay simply reaches the overall limit.
    retry
        .unwrap_or(interval + Duration::from_secs(5))
        .max(interval)
        .min(Duration::from_secs(HELPER_SECONDS))
}

async fn codex_device<R: AsyncBufRead + Unpin, W: AsyncWrite + Unpin>(
    client: &Client,
    issuer: &str,
    token_url: &str,
    pipe: &mut Pipe<R, W>,
) -> Result<AccountConfig> {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
    use sha2::{Digest, Sha256};
    let base = format!("{issuer}/api/accounts/deviceauth");
    let challenge: DeviceChallenge = client
        .post(format!("{base}/usercode"))
        .json(&json!({"client_id":codex::OPENAI_CLIENT_ID}))
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|_| Failure::DeviceUnavailable)?
        .json()
        .await
        .map_err(|_| Failure::DeviceUnavailable)?;
    if challenge.device_auth_id.is_empty()
        || challenge.user_code == challenge.device_auth_id
        || !(4..=32).contains(&challenge.user_code.len())
        || !challenge
            .user_code
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-')
    {
        return Err(Failure::DeviceUnavailable);
    }
    let seconds = challenge
        .interval
        .and_then(|v| v.as_u64().or_else(|| v.as_str()?.trim().parse().ok()))
        .unwrap_or(5)
        // Never shorten a provider
        // interval to poll again during the remaining lifetime.
        .clamp(1, HELPER_SECONDS);
    pipe.send(json!({
        "verification_uri": format!("{issuer}/codex/device"),
        "user_code": challenge.user_code,
    }))
    .await?;
    let grant: DeviceGrant = loop {
        let poll = client.post(format!("{base}/token")).json(&json!({
            "device_auth_id": challenge.device_auth_id,
            "user_code": challenge.user_code,
        }));
        let response = tokio::select! {
            reply = poll.send() => reply.map_err(|_| Failure::Provider)?,
            _ = pipe.receive() => return Err(Failure::Aborted),
        };
        let interval = Duration::from_secs(seconds);
        let wait = match response.status() {
            StatusCode::FORBIDDEN | StatusCode::NOT_FOUND => interval,
            StatusCode::TOO_MANY_REQUESTS => device_backoff(response.headers(), interval),
            StatusCode::OK => break response.json().await.map_err(|_| Failure::Provider)?,
            _ => return Err(Failure::Provider),
        };
        tokio::select! {
            _ = tokio::time::sleep(wait) => {},
            _ = pipe.receive() => return Err(Failure::Aborted),
        }
    };
    if grant.authorization_code.is_empty()
        || !(43..=128).contains(&grant.code_verifier.len())
        || URL_SAFE_NO_PAD.encode(Sha256::digest(grant.code_verifier.as_bytes()))
            != grant.code_challenge
    {
        return Err(Failure::BadCallback);
    }
    let pair = PkcePair {
        verifier: grant.code_verifier,
        challenge: grant.code_challenge,
    };
    codex::finish_codex_login(
        client,
        token_url,
        &grant.authorization_code,
        &format!("{issuer}/deviceauth/callback"),
        &pair,
    )
    .await
    .map_err(Into::into)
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
        let account = if self.provider == Provider::Codex
            && std::env::var("LLMUX_WEBUI_CODEX_DEVICE").as_deref() == Ok("1")
        {
            codex_device(
                client,
                "https://auth.openai.com",
                &cfg.codex.token_url,
                pipe,
            )
            .await?
        } else if self.provider == Provider::Grok {
            // The daemon's built-in device flow also opens its local browser.
            // Request and poll here so no host desktop is involved.
            let discovery = grok::discover(client).await?;
            grok_login(client, &discovery, pipe).await?
        } else {
            self.browser(client, cfg, pipe).await?
        };
        let warn = matches!(&account.credential, AccountCredential::Gemini{project_id,..} if project_id.is_empty());
        let account = self.commit(cfg, account, pipe).await?;
        Ok(if warn {
            json!({"account":account,"warning":"project_unresolved"})
        } else {
            json!({"account":account})
        })
    }

    // Check the running service independently of the console. An old
    // daemon ignores unknown JSON fields and cannot safely register a key.
    async fn require_guards(&self, key: &str) -> Result<()> {
        let response = self
            .registration
            .get(format!("http://{}/guard", self.endpoint))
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
        expected_name(&fresh, &account)?;
        let gemini_client_id = if self.provider == Provider::Gemini {
            Some(
                original
                    .gemini
                    .oauth_client()
                    .map_err(|_| Failure::ProviderChanged)?
                    .id,
            )
        } else {
            None
        };
        let payload = json!({"account":&account,"gemini_client_id":gemini_client_id});
        self.require_guards(key).await?;
        pipe.registering = true;
        let response = self
            .registration
            .post(format!("http://{}/register", self.endpoint))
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
        // A concurrent writer can remove or add this identity after the
        // initial read. Resolve the receipt from the post-commit roster.
        let latest = self.load().map_err(|_| Failure::Uncertain)?;
        let resolved = expected_name(&latest, &account).map_err(|_| Failure::Uncertain)?;
        let saved = latest
            .accounts
            .iter()
            .find(|row| row.name == resolved)
            .ok_or(Failure::Uncertain)?;
        if saved.credential != account.credential {
            return Err(Failure::Uncertain);
        }
        receipt(&data, account.credential.kind(), &resolved)?;
        Ok(resolved)
    }

    async fn browser<R: AsyncBufRead + Unpin, W: AsyncWrite + Unpin>(
        &self,
        client: &Client,
        cfg: &Config,
        pipe: &mut Pipe<R, W>,
    ) -> Result<AccountConfig> {
        let setting = |name| match std::env::var(name) {
            Ok(value) => Ok(Some(value)),
            Err(std::env::VarError::NotPresent) => Ok(None),
            Err(_) => Err(Failure::Unconfigured),
        };
        let path = setting("LLMUX_WEBUI_RETURN")?;
        let port = setting("LLMUX_WEBUI_CALLBACK_PORT")?;
        let challenge = web_challenge(self.provider, cfg, path.as_deref(), port.as_deref())?;
        pipe.send(json!({"authorize_url":challenge.url})).await?;
        let callback = pipe.receive().await?;
        if self.provider == Provider::OpenRouter {
            // An OpenRouter exchange creates a long-lived provider key.
            // Check the web grant before minting, then again at registration.
            pipe.send(json!({"authorize_exchange":true})).await?;
            if pipe.receive().await? != "exchange" {
                return Err(Failure::Aborted);
            }
            let fresh = self.load()?;
            self.require_guards(
                fresh
                    .proxy
                    .api_key
                    .as_deref()
                    .ok_or(Failure::Unconfigured)?,
            )
            .await?;
        }
        Ok(challenge.finish(client, cfg, &callback).await?)
    }
}

// The native receiver chooses one high loopback port. This is not an
// arbitrary redirect override, and cannot be combined with a hosted return.
fn web_challenge(
    provider: Provider,
    cfg: &Config,
    web_return: Option<&str>,
    callback_port: Option<&str>,
) -> Result<Challenge> {
    match (web_return, callback_port) {
        (Some(path), None) => Ok(Challenge::web(provider, cfg, path)?),
        (None, None) => Ok(Challenge::start(provider, cfg, None)?),
        (None, Some(raw)) if provider == Provider::Claude => {
            if raw.len() != 5 || !raw.bytes().all(|b| b.is_ascii_digit()) {
                return Err(Failure::Unconfigured);
            }
            let port = raw.parse::<u16>().map_err(|_| Failure::Unconfigured)?;
            Ok(Challenge::start(provider, cfg, Some(port))?)
        }
        _ => Err(Failure::Unconfigured),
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
            || prior.credential.account_uuid() != account.credential.account_uuid()
            || (prior.credential.account_uuid().is_none() && prior.credential != account.credential)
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
    let config_path =
        PathBuf::from(std::env::var_os(config::CONFIG_ENV).ok_or(Failure::Unconfigured)?);
    let endpoint = daemon_address(daemon)?;
    #[cfg(unix)]
    let registration = llmux::proxy::server::registration::client(&config_path, endpoint.port())
        .map_err(|_| Failure::UpgradeRequired)?;
    #[cfg(not(unix))]
    let registration: Client = Err(Failure::Unconfigured)?;
    let login = Login {
        provider: Provider::parse(name)
            .filter(|p| p.as_str() == name)
            .ok_or(Failure::Unconfigured)?,
        config_path,
        endpoint,
        registration,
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
    let outcome =
        tokio::time::timeout(Duration::from_secs(HELPER_SECONDS), execute(&mut pipe)).await;
    let frame = match outcome {
        Ok(Ok(receipt)) => receipt,
        Ok(Err(error)) => json!({"error":error}),
        Err(_) if pipe.registering => json!({"error":Failure::Uncertain}),
        Err(_) => json!({"error":Failure::Aborted}),
    };
    let _ = tokio::time::timeout(Duration::from_secs(2), pipe.send(frame)).await;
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
    use llmux::auth::oauth;
    use sha2::{Digest, Sha256};
    use std::collections::HashMap;
    use tokio::io::duplex;

    #[test]
    fn native_web_return_uses_only_a_claude_high_port_and_rejects_conflicts() {
        let cfg = Config::default();
        for port in ["49152", "52345", "65535"] {
            let challenge = web_challenge(Provider::Claude, &cfg, None, Some(port)).unwrap();
            let url = reqwest::Url::parse(&challenge.url).unwrap();
            assert_eq!(
                url.query_pairs()
                    .find(|(key, _)| key == "redirect_uri")
                    .unwrap()
                    .1,
                format!("http://localhost:{port}/callback")
            );
        }
        for port in [
            "", "0", "49151", "65536", " 52345", "52345 ", "+52345", "052345", "5e4",
        ] {
            assert!(web_challenge(Provider::Claude, &cfg, None, Some(port)).is_err());
        }
        for provider in [
            Provider::Codex,
            Provider::Grok,
            Provider::Gemini,
            Provider::OpenRouter,
        ] {
            assert!(web_challenge(provider, &cfg, None, Some("52345")).is_err());
        }
        assert!(web_challenge(
            Provider::Claude,
            &cfg,
            Some("https://platform.claude.com/oauth/code/callback"),
            Some("52345")
        )
        .is_err());
    }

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
            assert!(daemon_address(bad).is_err());
        }
        assert_eq!(
            daemon_address("http://127.0.0.1:3456/").unwrap(),
            "127.0.0.1:3456".parse::<SocketAddr>().unwrap()
        );
        assert!(daemon_address("http://[::1]:3456").is_ok());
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
        let config_path =
            std::env::temp_dir().join(format!("llmux-login-{}.json", oauth::random_b64url_32()));
        let target = config_path.clone();
        let (forms, mut received) = tokio::sync::mpsc::channel(2);
        let (writes, mut writes_rx) = tokio::sync::mpsc::channel(2);
        let app = Router::new()
            .route("/token",post(move |body:String| async move {
                forms.send(body).await.unwrap();
                let jwt = URL_SAFE_NO_PAD.encode(json!({"email":"name@example.test","https://api.openai.com/auth":{"chatgpt_account_id":"stable-id"}}).to_string());
                Json(json!({"id_token":format!("header.{jwt}.signature"),"access_token":"PRIVATE-access","refresh_token":"PRIVATE-refresh","expires_in":3600}))
            }))
            .route("/guard",get(|| async { Json(json!({"guarded_writes":true})) }))
            .route("/register",post(move |headers:HeaderMap,Json(body):Json<Value>| async move {
                assert_eq!(headers["x-api-key"],"PRIVATE-rotated");
                let row:AccountConfig=serde_json::from_value(body["account"].clone()).unwrap();
                config::update_path(&target,|cfg|{ cfg.upsert_account(row.clone()); }).unwrap();
                writes.send((headers,body["account"].clone())).await.unwrap();
                Json(json!({"ok":true,"name":"old-label","added":false,"type":"codex","access_token_masked":"PRIVATE"}))
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let fixture = json!({"proxy":{"api_key":"PRIVATE-admin"},"accounts":[{"name":"old-label","type":"codex",
            "account_id":"stable-id","access_token":"old","refresh_token":"old","expires_at_ms":0}]});
        std::fs::write(&config_path, fixture.to_string()).unwrap();
        let login = Login {
            provider: Provider::Codex,
            config_path: config_path.clone(),
            registration: http_client().unwrap(),
            endpoint: daemon_address(&base).unwrap(),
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
        assert_eq!(account["name"], "codex:name@example.test");
        assert_eq!(account["type"], "codex");
        assert_eq!(account["access_token"], "PRIVATE-access");
        assert_eq!(account["refresh_token"], "PRIVATE-refresh");
        assert!(writes_rx.try_recv().is_err());
        assert!(received.try_recv().is_err());
        server.abort();
        std::fs::remove_file(config_path).unwrap();
    }

    #[tokio::test]
    async fn ack_for_a_stale_same_identity_credential_is_not_success() {
        let app = Router::new()
            .route(
                "/guard",
                get(|| async { Json(json!({"guarded_writes":true})) }),
            )
            .route(
                "/register",
                post(|| async {
                    Json(json!({"ok":true,"type":"codex","name":"seat","added":false}))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let config_path =
            std::env::temp_dir().join(format!("test-{}.json", oauth::random_b64url_32()));
        let mut row = json!({"name":"seat","type":"codex","account_id":"one","access_token":"old-access","refresh_token":"old-refresh","expires_at_ms":0});
        std::fs::write(
            &config_path,
            json!({"proxy":{"api_key":"test-admin"},"accounts":[row.clone()]}).to_string(),
        )
        .unwrap();
        row["access_token"] = json!("reissued-access");
        let login = Login {
            provider: Provider::Codex,
            endpoint,
            config_path: config_path.clone(),
            registration: http_client().unwrap(),
        };
        let mut pipe = Pipe {
            input: &b"commit\n"[..],
            output: Vec::new(),
            registering: false,
        };
        let outcome = login
            .commit(
                &Config::default(),
                serde_json::from_value(row).unwrap(),
                &mut pipe,
            )
            .await;
        assert!(matches!(outcome, Err(Failure::Uncertain)));
        task.abort();
        std::fs::remove_file(config_path).unwrap();
    }

    #[tokio::test]
    async fn legacy_daemon_never_receives_the_credential_even_after_parent_commit() {
        let (tx, mut received) = tokio::sync::mpsc::channel(1);
        let app = Router::new()
            .route("/guard", get(|| async { Json(json!({"keys":[]})) }))
            .route(
                "/register",
                post(move || async move {
                    tx.send(()).await.unwrap();
                    StatusCode::BAD_REQUEST
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint =
            daemon_address(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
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
            registration: http_client().unwrap(),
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
        let result = login.commit(&Config::default(), account, &mut pipe).await;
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
            "/register",
            post(move || async move {
                writes.send(()).await.unwrap();
                Json(json!({"ok":true,"name":"sample","added":true,"type":"codex"}))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint =
            daemon_address(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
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
            registration: http_client().unwrap(),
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
            login.commit(&Config::default(), account, &mut pipe).await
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
        let config_path =
            std::env::temp_dir().join(format!("llmux-device-{}.json", oauth::random_b64url_32()));
        let target = config_path.clone();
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
            .route("/guard",get(|| async { Json(json!({"guarded_writes":true})) }))
            .route("/register",post(move |Json(body):Json<Value>| async move {
                let stored:AccountConfig = serde_json::from_value(body["account"].clone()).unwrap();
                config::update_path(&target,|cfg|cfg.accounts.push(stored.clone())).unwrap();
                let response = json!({"ok":true,"name":stored.name,"added":true,"type":"grok"});
                writes.send(stored).await.unwrap();
                Json(response)
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        std::fs::write(
            &config_path,
            json!({"proxy":{"api_key":"PRIVATE-admin"}}).to_string(),
        )
        .unwrap();
        let login = Login {
            provider: Provider::Grok,
            config_path: config_path.clone(),
            registration: http_client().unwrap(),
            endpoint: daemon_address(&base).unwrap(),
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
            login.commit(&Config::default(), account, &mut pipe).await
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

    #[test]
    fn rate_limits_preserve_the_device_interval_and_accept_http_dates() {
        let mut headers = HeaderMap::new();
        let interval = Duration::from_secs(5);
        assert_eq!(device_backoff(&headers, interval), Duration::from_secs(10));
        headers.insert(http::header::RETRY_AFTER, "1".parse().unwrap());
        assert_eq!(device_backoff(&headers, interval), interval);
        let date = httpdate::fmt_http_date(std::time::SystemTime::now() + Duration::from_secs(180));
        headers.insert(http::header::RETRY_AFTER, date.parse().unwrap());
        assert!((170..=180).contains(&device_backoff(&headers, interval).as_secs()));
    }

    #[tokio::test]
    async fn codex_approval_is_polled_and_tokens_never_reach_the_handoff() {
        codex_approval_fixture(false).await;
    }

    #[tokio::test]
    async fn mismatched_pkce_device_grant_never_reaches_the_token_endpoint() {
        codex_approval_fixture(true).await;
    }

    async fn codex_approval_fixture(mismatch: bool) {
        use axum::response::IntoResponse;
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        let count = Arc::new(AtomicUsize::new(0));
        let observed = count.clone();
        let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
        let service=Router::new()
        .route("/api/accounts/deviceauth/usercode",post(|Json(body):Json<Value>|async move {
            assert_eq!(body["client_id"],codex::OPENAI_CLIENT_ID);
            Json(json!({"device_auth_id":"private-device-id","usercode":"ABCD-1234","interval":"1"}))
        }))
        .route("/api/accounts/deviceauth/token",post(move|Json(body):Json<Value>|{
            let count=count.clone();
            async move {
                assert_eq!(body["device_auth_id"],"private-device-id");
                assert_eq!(body["user_code"],"ABCD-1234");
                let n = count.fetch_add(1, Ordering::Relaxed);
                if !mismatch {
                    if n == 0 {
                        return (StatusCode::TOO_MANY_REQUESTS, [("retry-after","2")]).into_response();
                    }
                    if n == 1 { return StatusCode::FORBIDDEN.into_response(); }
                }
                let verifier = "v".repeat(43);
                let challenge = if mismatch { "z".repeat(43) } else {
                    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
                };
                Json(json!({"authorization_code":"private-auth-code","code_verifier":verifier,
                    "code_challenge":challenge})).into_response()
            }
        }))
        .route("/oauth/token",post(move|body:String| async move{
            sender.send(body).await.unwrap();
            let jwt = URL_SAFE_NO_PAD.encode(json!({"email":"fixture@example.test","https://api.openai.com/auth":{"chatgpt_account_id":"test-id"}}).to_string());
            Json(json!({"id_token":format!("header.{jwt}.signature"),"access_token":"private-access","refresh_token":"private-refresh","expires_in":3600}))
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let issuer = format!("http://{}", listener.local_addr().unwrap());
        let worker = tokio::spawn(async move { axum::serve(listener, service).await.unwrap() });
        let (_peer, rx) = duplex(2048);
        let mut pipe = Pipe {
            registering: false,
            input: BufReader::new(rx),
            output: Vec::new(),
        };
        let began = std::time::Instant::now();
        let outcome = tokio::time::timeout(
            Duration::from_secs(10),
            codex_device(
                &http_client().unwrap(),
                &issuer,
                &format!("{issuer}/oauth/token"),
                &mut pipe,
            ),
        )
        .await
        .unwrap();
        if mismatch {
            assert!(matches!(outcome, Err(Failure::BadCallback)));
            assert!(receiver.try_recv().is_err());
            worker.abort();
            return;
        }
        let account = outcome.unwrap();
        assert!(began.elapsed() >= Duration::from_secs(3));
        assert_eq!(account.credential.account_uuid(), Some("test-id"));
        assert_eq!(observed.load(Ordering::Relaxed), 3);
        assert_eq!(
            serde_json::from_slice::<Value>(&pipe.output).unwrap(),
            json!({"verification_uri":format!("{issuer}/codex/device"),"user_code":"ABCD-1234"})
        );
        let mut url = reqwest::Url::parse("http://localhost/").unwrap();
        url.set_query(Some(&receiver.try_recv().unwrap()));
        let form: HashMap<_, _> = url.query_pairs().collect();
        assert_eq!(
            form["redirect_uri"],
            format!("{issuer}/deviceauth/callback")
        );
        assert_eq!(form["code_verifier"], "v".repeat(43));
        assert_eq!(form["code"], "private-auth-code");
        worker.abort();
    }
}
