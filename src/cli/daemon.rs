//! Server lifecycle from the CLI: detect a running server on the configured
//! port, auto-start one as a detached background daemon (`llmux run`),
//! and stop it (`llmux stop` → `POST /llmux/shutdown`).
//!
//! Detection is herdr-style: probe `GET /llmux/status` with a short
//! timeout. Connection refused/timeout = not running; a 200 with a
//! llmux-shaped document = running; anything else answering on the port
//! is FOREIGN and we refuse to spawn over it.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::{proxy_base_url, CliError, ResetUsageArgs, StopArgs};
use crate::config::Config;

/// Probe timeout: long enough for a loaded localhost server, short enough
/// that `llmux run` stays snappy when nothing is listening.
const PROBE_TIMEOUT: Duration = Duration::from_millis(800);

/// Max wait for a spawned daemon to answer the status endpoint (and for a
/// stopped server to release the port). A daemon loading many accounts takes
/// ~10s to answer; 5s produced false "not ready" failures that tempted users
/// into a second restart which drained the healthy new daemon. Polling is
/// every [`POLL_INTERVAL`], so a fast startup is not slowed by the headroom.
const READY_TIMEOUT: Duration = Duration::from_secs(30);

/// Drain budget for a version-gated restart: longer than `stop`'s 5s so an
/// in-flight request on the old daemon (it may hold several live accounts,
/// one actively serving) finishes via cooperative shutdown instead of being
/// cut off. If the port still isn't free after this, we error — never SIGKILL.
const RESTART_DRAIN_TIMEOUT: Duration = Duration::from_secs(30);

/// Poll interval while waiting for readiness / port release.
const POLL_INTERVAL: Duration = Duration::from_millis(50);

/// How long we keep watching a drained daemon's pid after the port frees.
/// hyper releases the listener the instant shutdown starts but keeps the
/// PROCESS alive until every in-flight connection closes, so "port is free"
/// never meant "old daemon is gone" — on a shared host (2026-09-10..21) `llmux
/// restart` reported success while pid 91799 kept running for 25 days, its
/// refresh loop rotating the same OAuth refresh tokens as the new daemon.
/// Short: this is a courtesy note, not a gate — the successor is already
/// starting and the old process now bounds itself
/// ([`crate::proxy::server::SHUTDOWN_DRAIN_DEADLINE`]).
const LINGER_GRACE: Duration = Duration::from_secs(5);

/// What is (or is not) listening on the proxy port.
#[derive(Debug)]
pub enum ServerProbe {
    /// `/llmux/status` answered with a llmux-shaped document.
    Running { status: serde_json::Value },
    /// Connection refused / timed out — nothing is listening.
    NotRunning,
    /// A llmux daemon answered but rejected the credential (HTTP 401): the
    /// endpoint requires an `x-api-key` we did not present (or presented
    /// wrong). Distinct from `Foreign` so remote commands can point at
    /// `remote.api_key` instead of claiming the port is not llmux.
    Unauthorized,
    /// Something answered, but it is not llmux — never spawn over it.
    Foreign { detail: String },
}

/// Outcome of [`ensure_server_running`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnsureOutcome {
    /// A same-version daemon was already up — reused untouched.
    AlreadyRunning,
    /// Nothing was listening; a fresh daemon was spawned.
    Started { pid: u32 },
    /// A running daemon was a different version (or `--force`): drained and
    /// replaced with a freshly spawned one.
    Restarted { pid: u32 },
}

/// Probe `base_url` (e.g. `http://localhost:3456` or a remote host) for a
/// running llmux server.
pub async fn probe_server(base_url: &str, api_key: Option<&str>) -> Result<ServerProbe, CliError> {
    let client = super::daemon_client()
        .connect_timeout(PROBE_TIMEOUT)
        .timeout(PROBE_TIMEOUT)
        .build()
        .map_err(|err| CliError::Message(format!("http client init failed: {err}")))?;
    let url = format!("{base_url}/llmux/status");
    let mut request = client.get(&url);
    if let Some(api_key) = api_key {
        // Localhost is exempt, but sending it is harmless and keeps this
        // working if the exemption ever tightens.
        request = request.header("x-api-key", api_key);
    }
    let response = match request.send().await {
        Ok(response) => response,
        Err(err) if err.is_connect() || err.is_timeout() => return Ok(ServerProbe::NotRunning),
        // The port answered but not as HTTP we could speak — foreign.
        Err(err) => {
            return Ok(ServerProbe::Foreign {
                detail: err.to_string(),
            })
        }
    };
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    Ok(classify_probe(status, &body))
}

/// The daemon's pid from a `/llmux/status` (or `/llmux/dashboard`)
/// document, for the attach-mode header marker before the first dashboard
/// poll lands. `None` if the field is missing (older server).
pub fn status_pid(status: &serde_json::Value) -> Option<u32> {
    status
        .get("pid")
        .and_then(serde_json::Value::as_u64)
        .and_then(|p| u32::try_from(p).ok())
}

/// Classify a status-endpoint response: only a 2xx carrying a
/// llmux-shaped document counts as a running server.
fn classify_probe(status: http::StatusCode, body: &str) -> ServerProbe {
    if status == http::StatusCode::UNAUTHORIZED {
        // llmux's own client-auth gate (FR1) — the endpoint IS llmux, it just
        // wants the api key. Off-loopback that means `remote.api_key`.
        return ServerProbe::Unauthorized;
    }
    if status == http::StatusCode::FORBIDDEN {
        // The two-axis gate (multi-tenant #22): the endpoint IS llmux, the
        // presented credential just isn't admin-scoped (e.g. a default client
        // key probing /llmux/status). Same recovery as 401: present an admin
        // credential.
        return ServerProbe::Unauthorized;
    }
    if !status.is_success() {
        return ServerProbe::Foreign {
            detail: format!("status endpoint returned {status}"),
        };
    }
    match serde_json::from_str::<serde_json::Value>(body) {
        Ok(doc) if is_llmux_status(&doc) => ServerProbe::Running { status: doc },
        _ => ServerProbe::Foreign {
            detail: "status response is not a llmux document".into(),
        },
    }
}

/// The minimal shape every llmux server has served since v0.1:
/// `version` ("llmux ...") and an `accounts` array.
fn is_llmux_status(doc: &serde_json::Value) -> bool {
    doc.get("version")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|v| v.starts_with("llmux"))
        && doc.get("accounts").is_some_and(serde_json::Value::is_array)
}

/// Should `run`/`restart` replace an already-running daemon? Compares the
/// running daemon's reported version to THIS binary's version.
///
/// - `force` → always restart.
/// - versions differ → restart (the running daemon predates this install).
/// - versions match → reuse (must NOT churn a healthy same-version server).
/// - version unparseable (`None`) and not forced → reuse: an old/odd status
///   document is not a reason to drain live accounts.
fn should_restart(running_version: Option<&str>, current_version: &str, force: bool) -> bool {
    force || matches!(running_version, Some(v) if v != current_version)
}

/// Make sure a server is listening on `config.proxy.port`: probe, and when
/// nothing is running spawn `llmux server --no-tui` as a detached daemon
/// (stderr → [`server_log_path`]) and wait until the status endpoint answers.
///
/// When a daemon is already running, its version is compared to this binary's
/// (`force` overrides): a mismatch drains the old daemon cooperatively
/// ([`RESTART_DRAIN_TIMEOUT`]) and spawns a fresh one ([`EnsureOutcome::Restarted`]);
/// a match reuses it untouched ([`EnsureOutcome::AlreadyRunning`]). A foreign
/// listener on the port is an error, never spawned over.
pub async fn ensure_server_running(
    config: &Config,
    force: bool,
    server_exe: Option<PathBuf>,
) -> Result<EnsureOutcome, CliError> {
    let port = config.proxy.port;
    let api_key = config.proxy.api_key.as_deref();
    let mut restarting = false;
    let mut exe: Option<PathBuf> = None;
    match probe_server(&proxy_base_url(port), api_key).await? {
        ServerProbe::Running { status } => {
            let current = crate::build_info::version_string();
            let running = status.get("version").and_then(serde_json::Value::as_str);
            if should_restart(running, &current, force) {
                // Resolve and verify the spawn target BEFORE draining:
                // killing the old daemon and then failing to spawn would
                // leave the user with no server at all (exactly what a
                // channel switch did when it spawned the keg brew had just
                // uninstalled). Only spawn-reaching paths resolve — the
                // reuse path above must keep working from an unlinked
                // binary against a healthy daemon.
                exe = Some(resolve_server_exe(server_exe.clone())?);
                // Drain the old daemon cooperatively before we spawn over it.
                // Its pid comes from the probe we already have, so the drain
                // can report a process that outlives its port.
                shutdown_and_wait(port, api_key, RESTART_DRAIN_TIMEOUT, status_pid(&status))
                    .await?;
                restarting = true;
            } else {
                return Ok(EnsureOutcome::AlreadyRunning);
            }
        }
        ServerProbe::Unauthorized => {
            return Err(CliError::Message(format!(
                "a llmux daemon on port {port} rejected the local api key (401) — \
                 check proxy.api_key in the config"
            )));
        }
        ServerProbe::Foreign { detail } => {
            return Err(CliError::Message(format!(
                "port {port} is in use by something that is not llmux ({detail})\n\
                 Free the port or change proxy.port in the config."
            )));
        }
        ServerProbe::NotRunning => {}
    }
    // The daemon would refuse to start without accounts; fail here with the
    // same guidance instead of timing out on readiness.
    if config.accounts.is_empty() {
        return Err(CliError::Message(
            "no accounts configured\n\
             Add one first:\n  \
             llmux import           Import from Claude Code / teamclaude\n  \
             llmux login            OAuth login via browser\n  \
             llmux login --api      Add an API key"
                .into(),
        ));
    }
    let exe = match exe {
        Some(exe) => exe,
        // Nothing was drained above (fresh start) — resolve just before the
        // spawn, still failing cleanly with no daemon harmed.
        None => resolve_server_exe(server_exe)?,
    };
    let log_path = server_log_path()?;
    let pid = spawn_server_daemon(&log_path, &exe)?;
    wait_until_ready(port, api_key, READY_TIMEOUT)
        .await
        .map_err(|err| CliError::Message(format!("{err}\nServer log: {}", log_path.display())))?;
    if restarting {
        Ok(EnsureOutcome::Restarted { pid })
    } else {
        Ok(EnsureOutcome::Started { pid })
    }
}

/// `llmux restart` — explicitly drain-if-running and (re)spawn the daemon,
/// then print status. Unlike `run`, this never execs `claude`: it is just the
/// server-lifecycle half, with `force` so a same-version daemon is replaced
/// too. `server_exe` overrides which binary is spawned (`update`/`channel`
/// pass the freshly installed one); `None` spawns this CLI's own image.
pub async fn restart(server_exe: Option<PathBuf>) -> Result<(), CliError> {
    let config = crate::config::load_or_init()?;
    let port = config.proxy.port;
    let outcome = ensure_server_running(&config, true, server_exe).await?;
    // Report the version the daemon actually runs, not this CLI's: after an
    // update/switch the spawned binary is newer than the invoking process.
    // Display-only, so a transient probe miss must never fail a restart that
    // already succeeded (a "failed" report invites the second restart that
    // drains the healthy new daemon).
    let version = match probe_server(&proxy_base_url(port), config.proxy.api_key.as_deref()).await {
        Ok(ServerProbe::Running { status }) => status
            .get("version")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(crate::build_info::version_string),
        _ => crate::build_info::version_string(),
    };
    match outcome {
        EnsureOutcome::Started { pid } => {
            println!("started llmux server (pid {pid}) on port {port} → {version}");
        }
        EnsureOutcome::Restarted { pid } => {
            println!("restarted llmux server (pid {pid}) on port {port} → {version}");
        }
        // With force=true this is unreachable, but stay total rather than panic.
        EnsureOutcome::AlreadyRunning => {
            println!("llmux server already running on port {port} → {version}");
        }
    }
    Ok(())
}

/// The executable a (re)spawned daemon runs: the caller's override or this
/// CLI's own image — verified to exist. `current_exe()` can name a path that
/// no longer exists (macOS keeps answering after the file is unlinked), e.g.
/// the brew keg an update/switch just removed; spawning it would ENOENT
/// *after* the old daemon was already drained.
fn resolve_server_exe(server_exe: Option<PathBuf>) -> Result<PathBuf, CliError> {
    let exe = match server_exe {
        Some(exe) => exe,
        None => std::env::current_exe()?,
    };
    if exe.exists() {
        Ok(exe)
    } else {
        Err(CliError::Message(format!(
            "server binary no longer exists at {} (removed by an update/uninstall?)\n\
             The running daemon was left untouched. Re-run from the installed \
             binary: llmux restart",
            exe.display()
        )))
    }
}

/// Spawn `<exe> server --no-tui` fully detached: own process group
/// (survives this CLI and its terminal), stdin/stdout null, stderr appended
/// to the log file (the non-TUI server logs to stderr). Never waited on.
fn spawn_server_daemon(log_path: &Path, exe: &Path) -> Result<u32, CliError> {
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)?;
    let mut command = std::process::Command::new(exe);
    command
        .args(["server", "--no-tui"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(log);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        // New process group: no SIGHUP/SIGINT from the spawning terminal.
        command.process_group(0);
    }
    let child = command.spawn()?;
    Ok(child.id())
}

/// Daemon stderr log: `$XDG_STATE_HOME/llmux/server.log`, defaulting to
/// `~/.local/state/llmux/server.log` (state, not config — same
/// deliberate Unix-everywhere choice as `config::config_path`).
pub fn server_log_path() -> Result<PathBuf, CliError> {
    let dir = state_dir().ok_or_else(|| {
        CliError::Message("could not determine a state directory for the server log".into())
    })?;
    std::fs::create_dir_all(&dir)?;
    Ok(dir.join("server.log"))
}

/// Codex request/response trace: `$XDG_STATE_HOME/llmux/codex-trace.jsonl`,
/// resolved the same way as [`server_log_path`] (state, not config). One JSON
/// line per codex request when `codex.trace` is enabled. `None` when no state
/// directory can be determined — the trace is best-effort and simply skipped.
pub fn codex_trace_path() -> Option<PathBuf> {
    Some(state_dir()?.join("codex-trace.jsonl"))
}

/// Activity persistence log: `$XDG_STATE_HOME/llmux/activity.jsonl`, resolved
/// the same way as [`codex_trace_path`] (state, not config). One JSON line per
/// finished request, append-only with no retention limit; replayed on startup
/// to rebuild the cumulative model/account aggregates and seed the activity
/// ring. `None` when no state directory can be determined — persistence is
/// best-effort and simply skipped.
pub fn activity_log_path() -> Option<PathBuf> {
    Some(state_dir()?.join("activity.jsonl"))
}

/// Raw input/output payload log: `$XDG_STATE_HOME/llmux/raw-io.jsonl`, resolved
/// the same way as [`activity_log_path`] (state, not config). One JSON line per
/// request — the raw request and response bodies (Feature B) — appended when
/// `raw_io.enabled` is set, pruned to `raw_io.retention_days` on startup.
/// DISTINCT from [`activity_log_path`], which holds per-request metadata only.
/// `None` when no state directory can be determined — capture is best-effort
/// and simply skipped.
pub fn raw_io_path() -> Option<PathBuf> {
    Some(state_dir()?.join("raw-io.jsonl"))
}

/// `$XDG_STATE_HOME/llmux` when set and non-empty, else
/// `~/.local/state/llmux`.
fn state_dir() -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_STATE_HOME") {
        if !xdg.is_empty() {
            return Some(PathBuf::from(xdg).join("llmux"));
        }
    }
    dirs::home_dir().map(|home| home.join(".local/state/llmux"))
}

/// Poll the status endpoint until the server answers as llmux, or fail
/// after `timeout`.
async fn wait_until_ready(
    port: u16,
    api_key: Option<&str>,
    timeout: Duration,
) -> Result<(), CliError> {
    let deadline = Instant::now() + timeout;
    loop {
        if let ServerProbe::Running { .. } = probe_server(&proxy_base_url(port), api_key).await? {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(CliError::Message(format!(
                "server did not become ready within {}s on port {port}",
                timeout.as_secs()
            )));
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

/// Cooperatively shut down the llmux daemon on `port` and wait up to
/// `timeout` for the port to free: POST `/llmux/shutdown` (hyper graceful
/// shutdown — in-flight requests finish) then poll [`probe_server`] until
/// `NotRunning`. Never SIGKILLs; if the port is still held at the deadline it
/// returns an error. The caller is responsible for having confirmed a
/// llmux (not foreign) daemon is on the port first.
///
/// `old_pid` (from [`status_pid`] on the probe the caller already did) turns
/// "the port is free" into a statement about the PROCESS too: a daemon whose
/// in-flight connections never close outlives its port by design, so we watch
/// the pid for [`LINGER_GRACE`] and say so on stderr instead of letting a
/// silent "restarted" imply the old daemon is gone. Informational only — never
/// an error, never a signal.
async fn shutdown_and_wait(
    port: u16,
    api_key: Option<&str>,
    timeout: Duration,
    old_pid: Option<u32>,
) -> Result<(), CliError> {
    let client = super::daemon_client()
        .connect_timeout(Duration::from_secs(2))
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|err| CliError::Message(format!("http client init failed: {err}")))?;
    let url = format!("{}/llmux/shutdown", proxy_base_url(port));
    let mut request = client.post(&url);
    if let Some(api_key) = api_key {
        request = request.header("x-api-key", api_key);
    }
    let response = request
        .send()
        .await
        .map_err(|err| CliError::Message(format!("shutdown request failed: {err}")))?;
    if !response.status().is_success() {
        return Err(CliError::Message(format!(
            "server returned {} for {url}",
            response.status()
        )));
    }

    let deadline = Instant::now() + timeout;
    loop {
        if let ServerProbe::NotRunning = probe_server(&proxy_base_url(port), api_key).await? {
            break;
        }
        if Instant::now() >= deadline {
            return Err(CliError::Message(format!(
                "server acknowledged shutdown but port {port} did not free within {}s",
                timeout.as_secs()
            )));
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }

    if let Some(pid) = old_pid {
        if !wait_for_exit(pid, LINGER_GRACE).await {
            // stderr, not stdout: the restart SUCCEEDED (the new daemon owns
            // the port) — this is a note about a process that is finishing its
            // own business, so it must not pollute a piped "restarted ..." line.
            // The CLI cannot know which build the old daemon is. A daemon with
            // the drain deadline exits by itself; an older one (the shared-host pid
            // 91799 class) drains forever — so promise nothing, say what to
            // check, and name the manual exit.
            eprintln!("{}", linger_note(pid));
        }
    }
    Ok(())
}

/// The stderr note for an old daemon that outlived its port. Two things it
/// deliberately does NOT promise: that the daemon exits at all (only builds
/// carrying `SHUTDOWN_DRAIN_DEADLINE` do, and the CLI is talking about a
/// process it did not build), and a hard process-exit time (the deadline
/// bounds the connection DRAIN; the daemon then still settles a pending token
/// refresh and its config persist before returning). Names the manual exit so
/// the operator is not left waiting on either.
fn linger_note(pid: u32) -> String {
    format!(
        "note: old daemon (pid {pid}) released the port but is still alive, draining \
         in-flight connections. Daemons at or above this version stop draining after \
         {}m by default ({} overrides it) and then finish shutting down (a pending token \
         refresh may add up to {}s); an older daemon may drain indefinitely — if the pid \
         is still alive well past that, stop it with `kill {pid}`.",
        crate::proxy::server::SHUTDOWN_DRAIN_DEADLINE.as_secs() / 60,
        crate::proxy::server::SHUTDOWN_DRAIN_DEADLINE_ENV,
        crate::proxy::server::REFRESH_SETTLE_TIMEOUT.as_secs()
    )
}

/// Poll `pid` until it exits or `timeout` elapses; `true` = it is gone.
async fn wait_for_exit(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if !pid_alive(pid) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

/// Is `pid` still a live process? `kill(pid, 0)` performs the existence +
/// permission check WITHOUT delivering a signal — we only ever observe the old
/// daemon, never SIGKILL it (a drain we cut short is a dropped client
/// response). A pid we are not allowed to signal (`EPERM`) counts as alive;
/// only "no such process" counts as gone.
#[cfg(unix)]
pub(crate) fn pid_alive(pid: u32) -> bool {
    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    // SAFETY: `kill` with signal 0 is a pure query — no signal is delivered,
    // no memory is touched, and any errno (ESRCH/EPERM) is reported in the
    // return value.
    let rc = unsafe { libc::kill(pid, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Non-unix has no `libc` dependency here (see `Cargo.toml`
/// `[target.'cfg(unix)'.dependencies]`); report "gone" so the note is simply
/// never printed rather than guessed at.
#[cfg(not(unix))]
pub(crate) fn pid_alive(_pid: u32) -> bool {
    false
}

/// `llmux reset-usage` — `POST /llmux/reset-usage` on the target daemon
/// (local, or the remote in remote mode): force every account's usage
/// windows, scoped limits and cooldowns back to cold after a provider-side
/// quota reset (issue #115). Gauges repopulate from the next usage poll /
/// response headers. A missing server is an error — there is no live usage
/// to reset without a daemon.
pub async fn reset_usage(_args: ResetUsageArgs, remote: Option<String>) -> Result<(), CliError> {
    let config = crate::config::load_or_init()?;
    let endpoint = super::resolve_endpoint(remote.as_deref(), &config)?;
    match probe_server(&endpoint.base_url, endpoint.api_key.as_deref()).await? {
        ServerProbe::NotRunning => {
            return Err(CliError::Message(format!(
                "server not running on {}:{} — no live usage to reset",
                endpoint.host, endpoint.port
            )));
        }
        ServerProbe::Unauthorized => {
            return Err(CliError::Message(format!(
                "llmux on {}:{} rejected the api key (401) — check `remote.api_key` \
                 (remote) or `proxy.api_key` (local) in the config",
                endpoint.host, endpoint.port
            )));
        }
        ServerProbe::Foreign { detail } => {
            return Err(CliError::Message(format!(
                "port {} answers but is not llmux: {detail}",
                endpoint.port
            )));
        }
        ServerProbe::Running { .. } => {}
    }
    let client = super::daemon_client()
        .connect_timeout(Duration::from_secs(2))
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|err| CliError::Message(format!("http client init failed: {err}")))?;
    let url = format!("{}/llmux/reset-usage", endpoint.base_url);
    let mut request = client.post(&url);
    if let Some(api_key) = endpoint.api_key.as_deref() {
        request = request.header("x-api-key", api_key);
    }
    let response = request
        .send()
        .await
        .map_err(|err| CliError::Message(format!("reset-usage request failed: {err}")))?;
    if !response.status().is_success() {
        return Err(CliError::Message(format!(
            "server returned {} for {url}",
            response.status()
        )));
    }
    let body: serde_json::Value = response
        .json()
        .await
        .map_err(|err| CliError::Message(format!("reset-usage response parse failed: {err}")))?;
    let accounts = body
        .get("accounts")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    println!(
        "usage reset to cold for {accounts} account(s) on {}:{} — gauges repopulate on the next poll",
        endpoint.host, endpoint.port
    );
    Ok(())
}

/// `llmux stop` — cooperatively shut down the running server and wait for
/// the port to release (5s budget). A missing server is not an error
/// (idempotent stop); a foreign listener is refused.
pub async fn stop(_args: StopArgs) -> Result<(), CliError> {
    let config = crate::config::load_or_init()?;
    let port = config.proxy.port;
    let api_key = config.proxy.api_key.as_deref();

    // The probe that proves it IS llmux also carries the pid, so the drain can
    // tell the user when the process outlives the port.
    let old_pid = match probe_server(&proxy_base_url(port), api_key).await? {
        ServerProbe::NotRunning => {
            println!("server not running on port {port}");
            return Ok(());
        }
        ServerProbe::Unauthorized => {
            return Err(CliError::Message(format!(
                "a llmux daemon on port {port} rejected the api key (401) — \
                 check proxy.api_key in the config"
            )));
        }
        ServerProbe::Foreign { detail } => {
            return Err(CliError::Message(format!(
                "port {port} is in use by something that is not llmux ({detail}) — refusing to stop it"
            )));
        }
        ServerProbe::Running { status } => status_pid(&status),
    };

    shutdown_and_wait(port, api_key, READY_TIMEOUT, old_pid).await?;
    println!("stopped llmux server on port {port}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::get;
    use axum::Router;
    use http::StatusCode;

    fn llmux_status_body() -> String {
        serde_json::json!({
            "version": crate::build_info::version_string(),
            "current": null,
            "accounts": [],
        })
        .to_string()
    }

    #[test]
    fn classify_probe_accepts_llmux_shape() {
        let probe = classify_probe(StatusCode::OK, &llmux_status_body());
        assert!(matches!(probe, ServerProbe::Running { .. }), "{probe:?}");
    }

    #[test]
    fn classify_probe_maps_401_to_unauthorized() {
        // A remote llmux that wants an api_key we didn't present: NOT foreign.
        let body = r#"{"type":"error","error":{"type":"authentication_error","message":"Invalid proxy API key"}}"#;
        let probe = classify_probe(StatusCode::UNAUTHORIZED, body);
        assert!(matches!(probe, ServerProbe::Unauthorized), "{probe:?}");
    }

    #[test]
    fn classify_probe_rejects_non_llmux_bodies() {
        for body in [
            "<html>hello</html>",
            "{}",
            r#"{"version":"nginx/1.25","accounts":[]}"#,
            r#"{"version":"llmux 0.1.0 (dev dev)"}"#, // no accounts array
        ] {
            let probe = classify_probe(StatusCode::OK, body);
            assert!(
                matches!(probe, ServerProbe::Foreign { .. }),
                "{body}: {probe:?}"
            );
        }
    }

    #[test]
    fn classify_probe_rejects_non_2xx() {
        let probe = classify_probe(StatusCode::NOT_FOUND, &llmux_status_body());
        assert!(matches!(probe, ServerProbe::Foreign { .. }), "{probe:?}");
    }

    /// The probe-then-attach decision: a running daemon's status document
    /// classifies as `Running` (the trigger for attach mode) and its pid is
    /// extracted for the attach-mode header marker.
    #[test]
    fn running_probe_yields_attach_pid() {
        let body = serde_json::json!({
            "version": crate::build_info::version_string(),
            "pid": 4321u32,
            "accounts": [],
        })
        .to_string();
        let probe = classify_probe(StatusCode::OK, &body);
        let ServerProbe::Running { status } = probe else {
            panic!("expected Running, got {probe:?}");
        };
        assert_eq!(status_pid(&status), Some(4321));
    }

    #[test]
    fn status_pid_is_none_without_the_field() {
        // Older server (status without a pid) → attach still works, header
        // just shows "pid ?".
        let doc = serde_json::json!({ "version": "llmux 0.1.0", "accounts": [] });
        assert_eq!(status_pid(&doc), None);
    }

    /// The version-gated restart decision matrix (`should_restart`).
    #[test]
    fn should_restart_matrix() {
        let cur = "llmux 0.1.0 (dev dev)";
        let same = "llmux 0.1.0 (dev dev)";
        let other = "llmux 0.1.0 (preview preview-20260612-abc1234)";

        // force always wins, regardless of version (or its absence).
        assert!(should_restart(Some(same), cur, true), "force + same");
        assert!(should_restart(Some(other), cur, true), "force + different");
        assert!(should_restart(None, cur, true), "force + unparseable");

        // Without force: only a parseable, differing version restarts.
        assert!(
            !should_restart(Some(same), cur, false),
            "same version must reuse, never churn"
        );
        assert!(
            should_restart(Some(other), cur, false),
            "different version must restart"
        );
        assert!(
            !should_restart(None, cur, false),
            "unparseable version must not churn on its own"
        );
    }

    /// The spawn target is verified up front: a caller-provided path that no
    /// longer exists (a brew keg removed by update/switch) must error out
    /// BEFORE any running daemon would be drained.
    #[test]
    fn resolve_server_exe_rejects_missing_override() {
        let missing = std::env::temp_dir().join("llmux-test-definitely-missing/bin/llmux");
        let err = resolve_server_exe(Some(missing.clone())).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains(&missing.display().to_string()),
            "error names the missing path: {msg}"
        );
        assert!(
            msg.contains("left untouched"),
            "error promises the daemon was not drained: {msg}"
        );
    }

    /// Regression: a healthy same-version daemon must be REUSED even when the
    /// spawn target doesn't exist (e.g. this CLI's keg was unlinked by a brew
    /// upgrade in another shell). The resolve must only run on spawn-reaching
    /// paths — never in front of the read-only reuse path.
    #[tokio::test]
    async fn already_running_reuses_without_resolving_missing_exe() {
        let port = spawn_status_mock(llmux_status_body()).await;
        let config: crate::config::Config = serde_json::from_value(serde_json::json!({
            "proxy": { "port": port }
        }))
        .unwrap();
        let missing = std::env::temp_dir().join("llmux-test-missing-reuse/bin/llmux");
        let outcome = ensure_server_running(&config, false, Some(missing))
            .await
            .unwrap();
        assert_eq!(outcome, EnsureOutcome::AlreadyRunning);
    }

    #[test]
    fn resolve_server_exe_accepts_existing_override_and_self() {
        // An existing override passes through unchanged.
        let exe = std::env::current_exe().unwrap();
        assert_eq!(resolve_server_exe(Some(exe.clone())).unwrap(), exe);
        // No override → this binary (the test runner exists by definition).
        assert_eq!(resolve_server_exe(None).unwrap(), exe);
    }

    /// Serve `body` (200) at `/llmux/status` on 127.0.0.1:0.
    async fn spawn_status_mock(body: String) -> u16 {
        let app = Router::new().route("/llmux/status", get(move || async move { body }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        port
    }

    /// The linger note may not promise an automatic exit (the old daemon may
    /// predate the drain deadline) nor a hard exit TIME (the deadline bounds
    /// the drain, not the process — review M3, both rounds). It must name the
    /// pid, scope the claim to this version and to draining, mention the
    /// settle tail, and hand over the manual stop.
    #[test]
    fn linger_note_scopes_the_claim_to_draining_and_names_the_manual_stop() {
        let note = linger_note(91799);
        assert!(note.contains("pid 91799"), "{note}");
        assert!(
            note.contains("at or above this version stop draining after 10m"),
            "{note}"
        );
        assert!(
            note.contains("pending token refresh may add up to 30s"),
            "{note}"
        );
        assert!(
            note.contains("an older daemon may drain indefinitely"),
            "{note}"
        );
        assert!(note.contains("kill 91799"), "{note}");
        assert!(!note.contains("exit by themselves"), "{note}");
        assert!(!note.contains("exits by itself"), "{note}");
    }

    /// "The port is free" never meant "the old daemon exited" (shared host: pid
    /// 91799 outlived its port by 25 days), so the liveness probe has to be
    /// right about both answers: this process is alive, a reaped child is not.
    #[cfg(unix)]
    #[test]
    fn pid_alive_distinguishes_a_live_process_from_an_exited_one() {
        assert!(pid_alive(std::process::id()), "our own pid is alive");

        let mut child = std::process::Command::new("true")
            .spawn()
            .expect("spawn /usr/bin/true");
        let pid = child.id();
        // `wait` REAPS it — an unreaped zombie still answers kill(pid, 0).
        child.wait().expect("child exits");
        assert!(!pid_alive(pid), "a reaped child (pid {pid}) is gone");
    }

    /// The linger watch is bounded: a pid that never exits must return
    /// "still alive" at the deadline instead of hanging the CLI.
    #[cfg(unix)]
    #[tokio::test]
    async fn wait_for_exit_gives_up_on_a_live_pid_and_returns_at_once_for_a_dead_one() {
        assert!(
            !wait_for_exit(std::process::id(), Duration::from_millis(120)).await,
            "a live pid must time out, not report exit"
        );
        let mut child = std::process::Command::new("true")
            .spawn()
            .expect("spawn /usr/bin/true");
        let pid = child.id();
        child.wait().expect("child exits");
        assert!(wait_for_exit(pid, Duration::from_secs(5)).await);
    }

    #[tokio::test]
    async fn probe_detects_running_llmux() {
        let port = spawn_status_mock(llmux_status_body()).await;
        let probe = probe_server(&proxy_base_url(port), Some("lm-key"))
            .await
            .unwrap();
        assert!(matches!(probe, ServerProbe::Running { .. }), "{probe:?}");
    }

    #[tokio::test]
    async fn probe_flags_foreign_listener() {
        let port = spawn_status_mock("welcome to my blog".into()).await;
        let probe = probe_server(&proxy_base_url(port), None).await.unwrap();
        assert!(matches!(probe, ServerProbe::Foreign { .. }), "{probe:?}");
    }

    #[tokio::test]
    async fn probe_reports_not_running_on_refused_connection() {
        // Bind then drop to reserve-and-free a port nobody listens on.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let probe = probe_server(&proxy_base_url(port), None).await.unwrap();
        assert!(matches!(probe, ServerProbe::NotRunning), "{probe:?}");
    }

    #[tokio::test]
    async fn wait_until_ready_succeeds_against_live_server_and_times_out_otherwise() {
        let port = spawn_status_mock(llmux_status_body()).await;
        wait_until_ready(port, None, Duration::from_secs(1))
            .await
            .expect("live server is ready");

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_port = listener.local_addr().unwrap().port();
        drop(listener);
        let err = wait_until_ready(dead_port, None, Duration::from_millis(150))
            .await
            .expect_err("nothing listening must time out");
        assert!(
            err.to_string().contains("did not become ready"),
            "unexpected error: {err}"
        );
    }
}
