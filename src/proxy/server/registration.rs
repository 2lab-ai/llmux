//! Same-user handoff for WebUI logins. No TCP address can receive the
//! registration payload, even if a daemon is replaced after a preflight.
//! The socket lives beside the operator's private configuration.
use super::AppState;
use crate::config::{AccountConfig, AccountCredential, ConfigError, Upsert};
use axum::{
    extract::State,
    routing::{get, post},
    Json, Router,
};
use http::{HeaderMap, StatusCode};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    fs, io,
    os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

fn private_path(config: &Path, port: u16) -> io::Result<PathBuf> {
    let deny = || io::Error::from(io::ErrorKind::PermissionDenied);
    if port == 0 || !config.is_absolute() {
        return Err(deny());
    }
    let config = config.canonicalize()?;
    let dir = config.parent().ok_or_else(deny)?;
    let file = config.metadata()?;
    let parent = dir.metadata()?;
    // SAFETY: geteuid takes no arguments and has no preconditions.
    let uid = unsafe { libc::geteuid() };
    if !file.is_file()
        || file.uid() != uid
        || file.mode() & 0o077 != 0
        || parent.uid() != uid
        || parent.mode() & 0o022 != 0
    {
        return Err(deny());
    }
    let path = dir.join(format!(".llmux-login-{port}.sock"));
    match fs::symlink_metadata(&path) {
        Ok(m) if m.file_type().is_socket() && m.uid() == uid && m.mode() & 0o077 == 0 => {}
        Ok(_) => return Err(deny()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    Ok(path)
}

/// The address is derived from the same config and port as the selected
/// daemon. Reject untrusted parents and never fall back to TCP.
pub fn client(config: &Path, port: u16) -> io::Result<reqwest::Client> {
    let path = private_path(config, port)?;
    reqwest::Client::builder()
        .no_proxy()
        .unix_socket(path)
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(io::Error::other)
}

pub(super) struct Service {
    path: PathBuf,
    inode: u64,
    active: Arc<AtomicBool>,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Service {
    fn drop(&mut self) {
        self.active.store(false, Ordering::Release);
        self.task.abort();
        if fs::symlink_metadata(&self.path)
            .is_ok_and(|m| m.ino() == self.inode && m.file_type().is_socket())
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[derive(Clone)]
struct Handoff {
    app: AppState,
    active: Arc<AtomicBool>,
}
impl Handoff {
    fn authorize(&self, headers: &HeaderMap) -> Result<(), StatusCode> {
        let expected = self
            .app
            .config
            .proxy
            .api_key
            .as_deref()
            .filter(|s| !s.is_empty());
        let presented = headers.get("x-api-key").and_then(|v| v.to_str().ok());
        if !self.active.load(Ordering::Acquire) || expected.is_none() || presented != expected {
            return Err(StatusCode::UNAUTHORIZED);
        }
        Ok(())
    }
}
async fn capabilities(
    State(service): State<Handoff>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    service.authorize(&headers)?;
    Ok(Json(json!({"guarded_writes":true})))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Registration {
    account: AccountConfig,
    gemini_client_id: Option<String>,
}
async fn register(
    State(service): State<Handoff>,
    headers: HeaderMap,
    Json(body): Json<Registration>,
) -> Result<Json<Value>, StatusCode> {
    service.authorize(&headers)?;
    let account = body.account;
    if matches!(&account.credential, AccountCredential::Gemini { .. }) {
        let active = service
            .app
            .config
            .gemini
            .oauth_client()
            .map_err(|_| StatusCode::PRECONDITION_FAILED)?;
        if body.gemini_client_id.as_deref() != Some(active.id.as_str()) {
            return Err(StatusCode::PRECONDITION_FAILED);
        }
    } else if body.gemini_client_id.is_some() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let kind = account.credential.kind();
    let requested = account.name.clone();
    let (name, result) = service
        .app
        .inject_account_checked(account, Some(&requested), None)
        .map_err(|err| match err {
            ConfigError::ProviderChanged => StatusCode::PRECONDITION_FAILED,
            ConfigError::AccountConflict => StatusCode::CONFLICT,
            ConfigError::Invalid(_) => StatusCode::BAD_REQUEST,
            _ => StatusCode::SERVICE_UNAVAILABLE,
        })?;
    Ok(Json(
        json!({"ok":true,"name":name,"added":matches!(result,Upsert::Added),"type":kind}),
    ))
}

/// Called only by the process which already holds the corresponding TCP
/// listener. A stale socket can be reclaimed, other files are left intact.
pub(super) fn start(app: &AppState, port: u16) -> io::Result<Service> {
    let cfg = app.config_path.as_deref().ok_or(io::ErrorKind::NotFound)?;
    let path = private_path(cfg, port)?;
    if path.exists() {
        match std::os::unix::net::UnixStream::connect(&path) {
            Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => fs::remove_file(&path)?,
            _ => return Err(io::ErrorKind::AddrInUse.into()),
        }
    }
    let socket = tokio::net::UnixListener::bind(&path)?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    let inode = path.metadata()?.ino();
    let active = Arc::new(AtomicBool::new(true));
    let state = Handoff {
        app: app.clone(),
        active: active.clone(),
    };
    let routes = Router::new()
        .route("/guard", get(capabilities))
        .route("/register", post(register))
        .with_state(state);
    let task = tokio::spawn(async move {
        let _ = axum::serve(socket, routes).await;
    });
    Ok(Service {
        path,
        inode,
        active,
        task,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::{self, Config},
        scheduler::AccountPool,
    };

    #[tokio::test]
    async fn registration_requires_the_private_socket_matching_client_and_active_daemon() {
        let dir = std::env::temp_dir().join(format!("reg-{:016x}", getrandom::u64().unwrap()));
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.join("test.json");
        let mut cfg = Config::default();
        cfg.gemini.client_id = Some("test-client".into());
        cfg.gemini.client_secret = Some("test-client-secret".into());
        cfg.proxy.api_key = Some("fixture".into());
        config::save_path(&path, &cfg).unwrap();
        let mut state = AppState::new(cfg, AccountPool::new(&[]), None, None).unwrap();
        state.config_path = Some(path.clone());
        let port = 3457;
        let sock = private_path(&path, port).unwrap();
        fs::write(&sock, b"keep").unwrap();
        assert!(start(&state, port).is_err());
        assert_eq!(fs::read(&sock).unwrap(), b"keep");
        fs::remove_file(&sock).unwrap();
        let guard = start(&state, port).unwrap();
        let transport = client(&path, port).unwrap();
        assert_eq!(
            transport
                .get("http://localhost/guard")
                .send()
                .await
                .unwrap()
                .status(),
            401
        );
        let request = |account: Value, client_id: Value| {
            transport
                .post("http://localhost/register")
                .header("x-api-key", "fixture")
                .json(&json!({"account":account,"gemini_client_id":client_id}))
                .send()
        };
        let wrong = json!({"name":"gemini:test","type":"gemini","email":"one@example.test","project_id":"test",
            "access_token":"fake","refresh_token":"fake-refresh","expires_at_ms":100});
        assert_eq!(request(wrong, json!("other")).await.unwrap().status(), 412);
        assert!(config::load_path(&path).unwrap().accounts.is_empty());
        let account = json!({"name":"codex:test","type":"codex","account_id":"test-id","access_token":"fake","refresh_token":"fake-refresh","expires_at_ms":100});
        let result = request(account.clone(), Value::Null).await.unwrap();
        assert_eq!(result.status(), 200);
        let reply = result.json::<Value>().await.unwrap();
        assert_eq!(
            reply,
            json!({"name":"codex:test","type":"codex","added":true,"ok":true})
        );
        assert_eq!(config::load_path(&path).unwrap().accounts.len(), 1);
        drop(guard);
        assert!(!sock.exists());
        assert!(client(&path, port)
            .unwrap()
            .get("http://localhost/guard")
            .send()
            .await
            .is_err());
        let next = request(account, Value::Null).await;
        assert!(next.is_err() || !next.unwrap().status().is_success());
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o777)).unwrap();
        assert!(start(&state, port).is_err());
        fs::remove_file(&path).unwrap();
        fs::remove_dir_all(dir).unwrap();
    }
}
