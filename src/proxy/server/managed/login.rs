//! OAuth for a remote Islands window. Each flow belongs to one grant and
//! one version of the issued credential. Only a live owner can commit it.
use axum::extract::Query;
use http::{StatusCode, Uri};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};
use tokio::task::JoinHandle;

use super::Permit;
use crate::{
    auth::{
        grok, oauth,
        remote::{self, Challenge, RemoteError},
    },
    config::{AccountConfig, ConfigError},
    proxy::{login::LoginProvider as Provider, server::AppState},
};

const LIFE: Duration = Duration::from_secs(300);
const MAX: usize = 12;
type Reply = Result<Value, StatusCode>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Start {
    provider: String,
    #[serde(default)]
    client_callback: bool,
    callback_port: Option<u16>,
    attempt_id: Option<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Complete {
    state: String,
    callback: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Handle {
    state: String,
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub(super) enum Cancel {
    State { state: String },
    Attempt { attempt_id: String },
}

enum Step {
    Preparing,
    Browser(Box<Challenge>),
    Device {
        url: String,
        code: String,
        poll: DevicePoll,
    },
    Exchanging,
    Done(String),
    Failed,
}
struct DevicePoll(JoinHandle<Option<AccountConfig>>);
impl Drop for DevicePoll {
    fn drop(&mut self) {
        self.0.abort();
    }
}
struct Job {
    owner: Permit,
    attempt_id: Option<String>,
    deadline: Instant,
    step: Step,
}

#[derive(Default)]
pub(in crate::proxy::server) struct Logins(Mutex<HashMap<String, Job>>);
impl Logins {
    fn jobs(&self) -> MutexGuard<'_, HashMap<String, Job>> {
        let mut jobs = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = Instant::now();
        jobs.retain(|_, job| job.deadline > now);
        jobs
    }
    fn reserve(
        self: &Arc<Self>,
        owner: Permit,
        attempt_id: Option<String>,
    ) -> Result<String, StatusCode> {
        let mut jobs = self.jobs();
        if jobs
            .values()
            .any(|job| job.owner == owner && !matches!(job.step, Step::Done(_) | Step::Failed))
        {
            return Err(StatusCode::CONFLICT);
        }
        jobs.retain(|_, job| job.owner.id != owner.id);
        if jobs.len() >= MAX {
            return Err(StatusCode::TOO_MANY_REQUESTS);
        }
        let handle = oauth::random_b64url_32();
        jobs.insert(
            handle.clone(),
            Job {
                owner,
                deadline: Instant::now() + LIFE,
                step: Step::Preparing,
                attempt_id,
            },
        );
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            tokio::time::sleep(LIFE).await;
            if let Some(registry) = weak.upgrade() {
                drop(registry.jobs());
            }
        });
        Ok(handle)
    }
}

// Hold a cancellable reservation even while obtaining a device code.
// On a network error, task abort or failed grant recheck, release it.
struct Preparing<'a>(&'a Logins, &'a str);
impl Drop for Preparing<'_> {
    fn drop(&mut self) {
        let mut jobs = self.0.jobs();
        if jobs
            .get(self.1)
            .is_some_and(|j| matches!(j.step, Step::Preparing))
        {
            jobs.remove(self.1);
        }
    }
}

fn client() -> Result<reqwest::Client, StatusCode> {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
}
fn failure(err: RemoteError) -> StatusCode {
    match err {
        RemoteError::BadCallback => StatusCode::BAD_REQUEST,
        RemoteError::GeminiMissing => StatusCode::UNPROCESSABLE_ENTITY,
        RemoteError::Unconfigured => StatusCode::SERVICE_UNAVAILABLE,
        RemoteError::Provider => StatusCode::BAD_GATEWAY,
    }
}

pub(super) async fn start(app: &AppState, permit: &Permit, body: Start) -> Reply {
    let provider = Provider::parse(&body.provider)
        .filter(|p| *p != Provider::OpenRouter)
        .ok_or(StatusCode::FORBIDDEN)?;
    if provider == Provider::Grok && body.callback_port.is_some() {
        return Err(StatusCode::BAD_REQUEST);
    }
    if !body.client_callback && provider != Provider::Grok {
        return Err(StatusCode::UPGRADE_REQUIRED);
    }
    if !remote::trusted(provider, &app.config) || app.config_path.is_none() {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    if body
        .attempt_id
        .as_deref()
        .is_some_and(|s| s.len() != 36 || !s.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-'))
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    let handle = app
        .managed_logins
        .reserve(permit.clone(), body.attempt_id)?;
    let _preparing = Preparing(&app.managed_logins, &handle);
    let (step, url) = if provider == Provider::Grok {
        let client = client()?;
        let discovery = grok::discover(&client)
            .await
            .map_err(|_| StatusCode::BAD_GATEWAY)?;
        let device = grok::request_device_code(&client, &discovery)
            .await
            .map_err(|_| StatusCode::BAD_GATEWAY)?;
        let url = device.open_url().to_owned();
        let code = device.user_code.clone();
        let link = reqwest::Url::parse(&url).map_err(|_| StatusCode::BAD_GATEWAY)?;
        if link.scheme() != "https"
            || !link.username().is_empty()
            || link.password().is_some()
            || link.port().is_some()
            || !link.host_str().is_some_and(|s| {
                s == "x.ai" || s.ends_with(".x.ai") || s == "grok.com" || s.ends_with(".grok.com")
            })
            || code.is_empty()
            || code.len() > 64
            || code == device.device_code
            || url.contains(&device.device_code)
            || !code
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '-')
        {
            return Err(StatusCode::BAD_GATEWAY);
        }
        let poll = DevicePoll(tokio::spawn(async move {
            let bundle = grok::poll_token(&client, &discovery.token_endpoint, &device)
                .await
                .ok()?;
            grok::account_from_bundle(&bundle, &discovery.token_endpoint).ok()
        }));
        (Step::Device { url, code, poll }, None)
    } else {
        let challenge =
            Challenge::start(provider, &app.config, body.callback_port).map_err(failure)?;
        let url = challenge.url.clone();
        (Step::Browser(Box::new(challenge)), Some(url))
    };
    if !permit.active(app) {
        return Err(StatusCode::FORBIDDEN);
    }
    job(&mut app.managed_logins.jobs(), permit, &handle)?.step = step;
    Ok(json!({"ok":true,"provider":provider.as_str(),"state":handle,"authorize_url":url}))
}

fn job<'a>(
    jobs: &'a mut HashMap<String, Job>,
    permit: &Permit,
    state: &str,
) -> Result<&'a mut Job, StatusCode> {
    jobs.get_mut(state)
        .filter(|job| job.owner == *permit)
        .ok_or(StatusCode::NOT_FOUND)
}

pub(super) async fn status(app: &AppState, permit: &Permit, uri: &Uri) -> Reply {
    let Query(Handle { state }) =
        Query::<Handle>::try_from_uri(uri).map_err(|_| StatusCode::BAD_REQUEST)?;
    let mut poll = {
        let mut jobs = app.managed_logins.jobs();
        let item = job(&mut jobs, permit, &state)?;
        match &item.step {
            Step::Preparing | Step::Browser(_) | Step::Exchanging => {
                return Ok(json!({"phase":"pending"}))
            }
            Step::Failed => return Ok(json!({"phase":"error","error":"sign-in failed"})),
            Step::Done(name) => return Ok(json!({"phase":"done","account":name})),
            Step::Device { url, code, poll } if !poll.0.is_finished() => {
                return Ok(json!({"phase":"pending","verification_uri":url,"user_code":code}))
            }
            Step::Device { .. } => {}
        }
        let Step::Device { poll, .. } = std::mem::replace(&mut item.step, Step::Exchanging) else {
            return Err(StatusCode::CONFLICT);
        };
        poll
    };
    let result = (&mut poll.0)
        .await
        .ok()
        .flatten()
        .ok_or(StatusCode::BAD_GATEWAY);
    finish(app, permit, &state, result)
}

pub(super) async fn complete(app: &AppState, permit: &Permit, body: Complete) -> Reply {
    let challenge = {
        let mut jobs = app.managed_logins.jobs();
        let item = job(&mut jobs, permit, &body.state)?;
        if !matches!(item.step, Step::Browser(_)) {
            return Err(StatusCode::CONFLICT);
        }
        let Step::Browser(challenge) = std::mem::replace(&mut item.step, Step::Exchanging) else {
            return Err(StatusCode::CONFLICT);
        };
        challenge
    };
    let result = challenge
        .finish(&client()?, &app.config, &body.callback)
        .await
        .map_err(failure);
    finish(app, permit, &body.state, result)
}

// Cancellation and terminal publication are serialized. The credential
// itself never enters a response, log or persisted operation receipt.
fn finish(
    app: &AppState,
    permit: &Permit,
    state: &str,
    result: Result<AccountConfig, StatusCode>,
) -> Reply {
    let mut jobs = app.managed_logins.jobs();
    let item = job(&mut jobs, permit, state)?;
    let account = match result {
        Ok(a) => a,
        Err(StatusCode::BAD_REQUEST) => {
            jobs.remove(state);
            return Err(StatusCode::BAD_REQUEST);
        }
        Err(_) => {
            item.step = Step::Failed;
            return Ok(json!({"phase":"error","error":"sign-in failed"}));
        }
    };
    let label = account.name.clone();
    let result = app.inject_account_checked(account, Some(&label), Some(permit));
    match result {
        Ok((name, _)) => {
            item.step = Step::Done(name.clone());
            Ok(json!({"phase":"done","account":name}))
        }
        Err(err) => {
            item.step = Step::Failed;
            Err(match err {
                ConfigError::AccountConflict => StatusCode::CONFLICT,
                ConfigError::ProviderChanged => StatusCode::PRECONDITION_FAILED,
                _ => StatusCode::SERVICE_UNAVAILABLE,
            })
        }
    }
}

pub(super) fn cancel(app: &AppState, permit: &Permit, body: Cancel) -> Reply {
    let mut jobs = app.managed_logins.jobs();
    let by_attempt = matches!(body, Cancel::Attempt { .. });
    let state = match body {
        Cancel::State { state } => state,
        Cancel::Attempt { attempt_id } => jobs
            .iter()
            .find(|(_, j)| j.owner == *permit && j.attempt_id.as_ref() == Some(&attempt_id))
            .map(|(state, _)| state.clone())
            .ok_or(StatusCode::NOT_FOUND)?,
    };
    let item = job(&mut jobs, permit, &state)?;
    // Background cleanup acts only on a pending challenge. It must never
    // erase a receipt or cancel a callback already being exchanged.
    let cancelled = match item.step {
        Step::Done(_) | Step::Failed => false,
        Step::Exchanging => !by_attempt,
        _ => true,
    };
    if cancelled {
        jobs.remove(&state);
    }
    Ok(json!({"ok":true,"cancelled":cancelled}))
}
