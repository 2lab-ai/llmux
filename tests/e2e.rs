//! End-to-end acceptance scenarios (spec §Acceptance): spawn a
//! `MockUpstream` + the real proxy server, drive Claude-Code-shaped requests
//! through a TCP socket, assert scheduler behavior from the outside.
//!
//! Isolation: every test owns its mock, its proxy (port 0), and a tempdir
//! config — nothing touches the real `~/.config` or `~/.claude`. Only the
//! import scenario mutates env vars (`HOME`, `XDG_CONFIG_HOME`,
//! `LLMUX_CONFIG`) and does so under a process-wide lock.

#[path = "mock_upstream.rs"]
mod mock_upstream;

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use llmux::config::{self, AccountConfig, AccountCredential, Config};
use llmux::proxy::logging::RequestLogger;
use llmux::proxy::server::{serve, AppState};
use llmux::scheduler::select::SelectParams;
use llmux::scheduler::{AccountId, AccountPool};
use mock_upstream::{MockUpstream, ScriptedResponse};

/// Serializes the env-mutating test(s); everything else stays env-free.
/// Async-aware because the guard spans an `.await` (the import call).
static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Self-cleaning unique temp dir (no tempfile dev-dependency).
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!(
            "llmux-e2e-{}-{}",
            std::process::id(),
            ulid::Ulid::new()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn far_future_ms() -> u64 {
    // Beyond the 7h background-refresh window (scheduler.refresh_ahead_secs)
    // — accounts built with this must never be refreshed behind a test's
    // back by the server's background token-refresh task.
    epoch_ms_now() + 24 * 3_600 * 1_000
}

fn epoch_ms_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_millis() as u64
}

fn oauth_account(name: &str, token: &str) -> AccountConfig {
    oauth_account_expiring(name, token, far_future_ms())
}

fn oauth_account_expiring(name: &str, token: &str, expires_at_ms: u64) -> AccountConfig {
    AccountConfig {
        name: name.to_string(),
        credential: AccountCredential::Oauth {
            account_uuid: format!("uuid-{name}"),
            access_token: token.to_string(),
            refresh_token: format!("rt-{name}"),
            expires_at_ms,
            tier: None,
            last_refresh_ms: None,
            login_expires_at_ms: None,
        },
    }
}

fn default_params() -> SelectParams {
    SelectParams::from(&llmux::config::SchedulerConfig::default())
}

/// One running proxy over a tempdir config, listening on an OS-assigned port.
/// The admin credential every e2e proxy is seeded with (control plane).
const E2E_ADMIN_KEY: &str = "lm-e2e-admin";

struct Proxy {
    addr: SocketAddr,
    pool: AccountPool,
    config_path: PathBuf,
    /// The running `serve` call; it ends when the daemon would exit.
    served: tokio::task::JoinHandle<Result<(), llmux::proxy::ProxyError>>,
    _tmp: TempDir,
}

impl Proxy {
    async fn spawn(upstream: &str, accounts: Vec<AccountConfig>) -> Self {
        Self::spawn_config(Config {
            upstream: upstream.to_string(),
            accounts,
            ..Default::default()
        })
        .await
    }

    /// The account that serves the shared pool now, for a request that is not
    /// for Fable.
    fn shared_current(&self) -> Option<AccountId> {
        let lane = llmux::scheduler::Lane::shared(None);
        let scope = llmux::scheduler::select::RequestScope::NonFable;
        self.pool.snapshot().current_in(&lane, scope).cloned()
    }

    /// [`Self::spawn`] over a fully custom config (codex tests point
    /// `config.codex` at the mock).
    async fn spawn_config(config: Config) -> Self {
        Self::spawn_prepared(config, |_| {}).await
    }

    /// [`Self::spawn_config`] with a hook that runs against the tempdir BEFORE
    /// the server starts — the seam for pre-seeding persisted state (e.g. an
    /// `activity.jsonl` from a "previous run") that startup must hydrate.
    ///
    /// Idle probing is force-disabled on this path: the probe is always-on by
    /// default (issue #45), and its background 1-token requests would race the
    /// scripted mock queues of tests that are not about probing. The probe
    /// acceptance tests use [`Self::spawn_probing`], which honors the caller's
    /// `idle_probe` config verbatim.
    async fn spawn_prepared(mut config: Config, prepare: impl FnOnce(&std::path::Path)) -> Self {
        config.proxy.idle_probe.enabled = false;
        Self::spawn_probing_prepared(config, prepare).await
    }

    /// Probe acceptance tests only: spawn with the caller's `idle_probe`
    /// config taking effect (enabled, kill-switch, sweep cadence).
    async fn spawn_probing(config: Config) -> Self {
        Self::spawn_probing_prepared(config, |_| {}).await
    }

    async fn spawn_probing_prepared(
        mut config: Config,
        prepare: impl FnOnce(&std::path::Path),
    ) -> Self {
        // Control-plane endpoints require an admin credential even on
        // loopback (multi-tenant #22 two-axis gate), so every test proxy
        // carries a known admin key the /llmux/* calls present.
        if config.proxy.api_key.is_none() {
            config.proxy.api_key = Some(E2E_ADMIN_KEY.into());
        }
        let tmp = TempDir::new();
        prepare(tmp.path());
        let config_path = tmp.path().join("llmux.json");
        config.proxy.port = 0; // OS-assigned; `serve` reports it via `ready`
        config::save_path(&config_path, &config).expect("seed config");

        let pool = AccountPool::new(&config.accounts);
        let logs = tmp.path().join(REQUEST_LOGS);
        let logger = logs
            .is_dir()
            .then(|| Arc::new(RequestLogger::new(logs).expect("log folder")));
        let mut state = AppState::new(config, pool.clone(), logger, None).expect("app state");
        // Persist refreshed tokens into the tempdir config, never the real
        // user config (AppState::new defaulted to the env-resolved path).
        state.config_path = Some(config_path.clone());
        // Likewise pin the activity-persistence log into the tempdir so a
        // driven request never reads or appends to the user's real
        // ~/.local/state/llmux/activity.jsonl (req-persist isolation).
        state.activity_log_path = Some(tmp.path().join("activity.jsonl"));
        // Pin the raw-io payload log into the tempdir too (Feature B): `serve`
        // prunes it on startup and driven requests append to it — neither must
        // touch the user's real ~/.local/state/llmux/raw-io.jsonl.
        state.raw_io_path = Some(tmp.path().join("raw-io.jsonl"));
        state.codex_trace_path = Some(tmp.path().join("codex-trace.jsonl"));
        state.usage_control_state_path = Some(tmp.path().join("usage-resets.json"));

        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let served = tokio::spawn(serve(state, Some(ready_tx)));
        let addr = ready_rx.await.expect("proxy ready");
        Self {
            addr,
            pool,
            config_path,
            served,
            _tmp: tmp,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{}", self.addr.port(), path)
    }
}

/// Where [`Proxy`] keeps one log per request, when [`with_request_logs`] made it.
const REQUEST_LOGS: &str = "requests";

/// For [`Proxy::spawn_prepared`]: `--log-to`.
fn with_request_logs(dir: &Path) {
    std::fs::create_dir(dir.join(REQUEST_LOGS)).expect("log folder");
}

/// The logs of the `count` requests so far, in their order.
async fn request_logs(proxy: &Proxy, count: usize) -> Vec<String> {
    let dir = proxy.config_path.with_file_name(REQUEST_LOGS);
    let mut logs = Vec::new();
    for _ in 0..500 {
        let mut files: Vec<_> = std::fs::read_dir(&dir).expect("logs").flatten().collect();
        files.sort_by_key(|file| file.file_name());
        let read = |file: std::fs::DirEntry| std::fs::read_to_string(file.path()).expect("log");
        logs = files.into_iter().map(read).collect();
        if logs.len() == count && logs.iter().all(|log| !log.is_empty()) {
            return logs;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{} logs for {count} requests", logs.len());
}

/// Claude-Code-shaped request: JSON POST with a client-side `x-api-key`
/// that the proxy must strip.
async fn post_messages(client: &reqwest::Client, proxy: &Proxy, body: &str) -> reqwest::Response {
    client
        .post(proxy.url("/v1/messages"))
        .header("content-type", "application/json")
        .header("x-api-key", "client-supplied-key")
        .header("anthropic-version", "2023-06-01")
        .body(body.to_string())
        .send()
        .await
        .expect("proxy reachable")
}

/// An HTTP protocol error is neither connect nor timeout, but must not turn
/// the sole account into AuthFailed. A subsequent request can reuse it.
#[tokio::test]
async fn transport_protocol_error_does_not_bench_the_sole_account() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("listener");
    let upstream = format!("http://{}", listener.local_addr().expect("address"));
    let server = tokio::spawn(async move {
        for reply in [
            &b"HTTP/1.1 invalid\r\n\r\n"[..],
            &b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}"[..],
        ] {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut request = [0; 8192];
            let read = socket.read(&mut request).await.expect("request");
            assert!(read > 0);
            socket.write_all(reply).await.expect("reply");
            socket.shutdown().await.expect("close");
        }
    });
    let proxy = Proxy::spawn(
        &upstream,
        vec![AccountConfig {
            name: "a".into(),
            credential: AccountCredential::Apikey {
                api_key: "test-key".into(),
            },
        }],
    )
    .await;
    let client = reqwest::Client::new();
    let first = post_messages(&client, &proxy, r#"{"messages":[]}"#).await;
    assert_eq!(first.status(), 502);
    assert!(proxy.pool.snapshot().accounts[0].healthy);
    let second = post_messages(&client, &proxy, r#"{"messages":[]}"#).await;
    assert_eq!(second.status(), 200);
    assert!(proxy.pool.snapshot().accounts[0].healthy);
    server.await.expect("server");
}

#[tokio::test]
async fn actual_auth_rejection_still_benches_the_sole_account() {
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::AuthRejected);
    let proxy = Proxy::spawn(
        &mock.base_url(),
        vec![AccountConfig {
            name: "a".into(),
            credential: AccountCredential::Apikey {
                api_key: "test-key".into(),
            },
        }],
    )
    .await;
    let client = reqwest::Client::new();
    let _ = post_messages(&client, &proxy, r#"{"messages":[]}"#).await;
    assert!(!proxy.pool.snapshot().accounts[0].healthy);
    assert!(proxy
        .pool
        .lease_in(
            &llmux::scheduler::Lane::shared(None),
            &default_params(),
            llmux::scheduler::select::RequestScope::NonFable
        )
        .is_err());
}

// ---------------------------------------------------------------------------
// 1. Byte-identical relay + auth rewrite
// ---------------------------------------------------------------------------

/// Acceptance #1: a Claude-Code-shaped request through the proxy returns a
/// byte-identical body, with client auth stripped and the selected
/// account's credential injected.
#[tokio::test]
async fn passthrough_returns_identical_body_with_rewritten_auth() {
    const UPSTREAM_BODY: &str =
        r#"{"id":"msg_1","type":"message","usage":{"input_tokens":7,"output_tokens":3}}"#;
    const CLIENT_BODY: &str =
        r#"{"model":"claude-sonnet-4-5","messages":[{"role":"user","content":"hi"}]}"#;

    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::ok(UPSTREAM_BODY));
    let proxy = Proxy::spawn(&mock.base_url(), vec![oauth_account("a", "at-a")]).await;

    let client = reqwest::Client::new();
    let response = post_messages(&client, &proxy, CLIENT_BODY).await;
    assert_eq!(response.status(), 200);
    let body = response.bytes().await.expect("body");
    assert_eq!(
        body.as_ref(),
        UPSTREAM_BODY.as_bytes(),
        "relayed body must be byte-identical"
    );

    let seen = mock.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].method, "POST");
    assert_eq!(seen[0].path, "/v1/messages");
    assert_eq!(
        seen[0].authorization.as_deref(),
        Some("Bearer at-a"),
        "account credential injected"
    );
    assert_eq!(seen[0].x_api_key, None, "client x-api-key stripped");
    assert_eq!(
        seen[0].body,
        CLIENT_BODY.as_bytes(),
        "request body forwarded byte-identical"
    );
}

/// Acceptance #1b: Claude Code annotates a 1M-window model client-side as
/// `claude-opus-4-8[1m]`. That literal is not a valid Anthropic model id and
/// 404s upstream (plain `claude-opus-4-8` 200s — its 1M window is the
/// default). The passthrough provider must strip the `[1m]` annotation before
/// the request leaves the proxy. This drives the full forward path (so it also
/// proves the provider's `prepare` hook is wired in, not just the unit).
#[tokio::test]
async fn client_context_window_suffix_is_stripped_before_upstream() {
    const UPSTREAM_BODY: &str =
        r#"{"id":"msg_1","type":"message","usage":{"input_tokens":7,"output_tokens":3}}"#;
    const CLIENT_BODY: &str =
        r#"{"model":"claude-opus-4-8[1m]","messages":[{"role":"user","content":"hi"}]}"#;

    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::ok(UPSTREAM_BODY));
    let proxy = Proxy::spawn(&mock.base_url(), vec![oauth_account("a", "at-a")]).await;

    let client = reqwest::Client::new();
    let response = post_messages(&client, &proxy, CLIENT_BODY).await;
    assert_eq!(response.status(), 200);

    let seen = mock.seen();
    assert_eq!(seen.len(), 1);
    let upstream: serde_json::Value =
        serde_json::from_slice(&seen[0].body).expect("upstream body is json");
    assert_eq!(
        upstream["model"], "claude-opus-4-8",
        "the [1m] context-window suffix must be stripped before upstream"
    );
    assert_eq!(
        upstream["messages"][0]["content"], "hi",
        "request payload preserved aside from the model normalization"
    );
}

/// Sonnet 5.6 and Opus 5.6 refuse thinking off — `disabled` and
/// `between_tools` answer 400 (measured through the daemon 2026-12-22, PR
/// #393) — and `sonnet` / `opus` float onto them. On the native Messages
/// route the body reaching Anthropic therefore carries adaptive thinking at
/// `low` (unless the client named an effort); Sonnet 5.5, which takes
/// `between_tools`, is forwarded as it came.
#[tokio::test]
async fn native_messages_keep_thinking_on_where_it_cannot_be_turned_off() {
    const UPSTREAM_BODY: &str =
        r#"{"id":"msg_1","type":"message","usage":{"input_tokens":7,"output_tokens":3}}"#;
    let cases = [
        (
            r#"{"model":"sonnet","max_tokens":64,"thinking":{"type":"between_tools"},"messages":[{"role":"user","content":"hi"}]}"#,
            "claude-sonnet-5-6",
        ),
        (
            r#"{"model":"claude-sonnet-5-6","max_tokens":64,"thinking":{"type":"disabled"},"messages":[{"role":"user","content":"hi"}]}"#,
            "claude-sonnet-5-6",
        ),
        (
            r#"{"model":"opus","max_tokens":64,"thinking":{"type":"between_tools"},"messages":[{"role":"user","content":"hi"}]}"#,
            "claude-opus-5-6",
        ),
    ];
    let untouched = r#"{"model":"claude-sonnet-5-5","max_tokens":64,"thinking":{"type":"between_tools"},"messages":[{"role":"user","content":"hi"}]}"#;
    let mock = MockUpstream::spawn().await;
    for _ in 0..=cases.len() {
        mock.push(ScriptedResponse::ok(UPSTREAM_BODY));
    }
    let proxy = Proxy::spawn(&mock.base_url(), vec![oauth_account("a", "at-a")]).await;
    let client = reqwest::Client::new();
    for (body, _) in cases {
        assert_eq!(post_messages(&client, &proxy, body).await.status(), 200);
    }
    assert_eq!(
        post_messages(&client, &proxy, untouched).await.status(),
        200
    );

    let seen = mock.seen();
    assert_eq!(seen.len(), cases.len() + 1);
    for ((sent, wire), upstream) in cases.iter().zip(&seen) {
        let upstream: serde_json::Value = serde_json::from_slice(&upstream.body).unwrap();
        assert_eq!(upstream["model"], *wire, "{sent}");
        assert_eq!(
            upstream["thinking"],
            serde_json::json!({"type": "adaptive"}),
            "{sent}"
        );
        assert_eq!(
            upstream["output_config"],
            serde_json::json!({"effort": "low"}),
            "{sent}"
        );
    }
    assert_eq!(
        seen[cases.len()].body.as_slice(),
        untouched.as_bytes(),
        "Sonnet 5.5 takes between_tools: forwarded byte-identical"
    );
}

// ---------------------------------------------------------------------------
// 2. SSE passthrough under forced chunk fragmentation
// ---------------------------------------------------------------------------

const SSE_BODY: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_2\",\"usage\":{\"input_tokens\":25,\"output_tokens\":1}}}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"hello\"}}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":42}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";

/// Acceptance #2: an SSE stream passes through intact while the upstream
/// fragments events across tiny chunks (events split mid-line and across
/// the `\n\n` terminator).
#[tokio::test]
async fn sse_stream_passes_through_byte_identical_under_fragmentation() {
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::Sse {
        body: SSE_BODY.to_string(),
        chunk_size: 7, // deliberately misaligned with event boundaries
        chunk_delay: Duration::from_millis(2),
        seven_day: Some((0.10, 86_400)),
        content_type: true,
        extra_headers: Vec::new(),
    });
    let proxy = Proxy::spawn(&mock.base_url(), vec![oauth_account("a", "at-a")]).await;

    let client = reqwest::Client::new();
    let response = post_messages(&client, &proxy, r#"{"stream":true}"#).await;
    assert_eq!(response.status(), 200);
    assert_eq!(
        response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("text/event-stream")
    );
    let body = response.bytes().await.expect("stream body");
    assert_eq!(
        body.as_ref(),
        SSE_BODY.as_bytes(),
        "SSE passthrough must be byte-identical"
    );
}

/// Issue #29: a silent upstream that connects, emits `message_start`, then
/// stalls indefinitely (no further bytes, no error, no close) must NOT hang
/// the session or pin the account. With a short forward idle timeout the proxy
/// aborts the relay on its own deadline: the client stream terminates within
/// the idle ceiling (broken/truncated body, not a hang) and the account lease
/// is released (`in_flight` falls back to 0).
#[tokio::test]
async fn idle_upstream_stall_aborts_stream_and_releases_lease() {
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::SseThenStall {
        // Emit just the first event, then go silent forever.
        prefix: "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_stall\",\"usage\":{\"input_tokens\":25,\"output_tokens\":1}}}\n\n".to_string(),
    });

    // Test-only idle value (1s), NOT the real 120s default — the assertion
    // ceiling below (5s) is well under the mock's 3600s stall, so a pass means
    // the proxy aborted on its own deadline, not that the mock hung up.
    let proxy = Proxy::spawn_config(Config {
        upstream: mock.base_url(),
        accounts: vec![oauth_account("a", "at-a")],
        proxy: llmux::config::ProxyConfig {
            forward_idle_timeout_secs: 1,
            ..Default::default()
        },
        ..Default::default()
    })
    .await;

    let client = reqwest::Client::new();
    let response = post_messages(&client, &proxy, r#"{"stream":true}"#).await;
    // Headers (and the first event) arrive normally — the stall is post-connect.
    assert_eq!(response.status(), 200);

    // The body read must COMPLETE (the relay aborts with a broken body) within
    // the ceiling rather than hang on the stalled upstream. Either an error or
    // a truncated body is acceptable — the point is termination, not a hang.
    let read = tokio::time::timeout(Duration::from_secs(5), response.bytes()).await;
    assert!(
        read.is_ok(),
        "client stream must terminate within the idle ceiling, not hang on a silent upstream"
    );

    // The lease is dropped when the relay's pump task ends, so the account's
    // in-flight count returns to 0. Poll briefly to avoid racing the drop.
    let mut released = false;
    for _ in 0..100 {
        let in_flight = proxy
            .pool
            .snapshot()
            .accounts
            .iter()
            .find(|acct| acct.id.0 == "a")
            .expect("account a")
            .in_flight;
        if in_flight == 0 {
            released = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        released,
        "the account lease must be released on idle timeout, not stay pinned"
    );
}

// ---------------------------------------------------------------------------
// 3. Threshold crossing: next request switches, in-flight stays pinned
// ---------------------------------------------------------------------------

/// Acceptance #3: account A pushed past its 7d ceiling → the NEXT
/// request lands on account B, while the request that crossed the threshold
/// (still streaming) completes on A.
#[tokio::test]
async fn threshold_crossing_switches_next_request_but_not_in_flight() {
    let mock = MockUpstream::spawn().await;
    // Request 1 (on A): slow SSE whose headers report A at 99.5% of the 7d
    // window — over the 0.99 ceiling, so the scheduler must move off A.
    mock.push(ScriptedResponse::Sse {
        body: SSE_BODY.to_string(),
        chunk_size: 16,
        chunk_delay: Duration::from_millis(30),
        seven_day: Some((0.995, 86_400)),
        content_type: true,
        extra_headers: Vec::new(),
    });
    // Request 2 (must be on B).
    mock.push(ScriptedResponse::ok_with(
        r#"{"id":"msg_b"}"#,
        (0.10, 86_400),
    ));
    let proxy = Proxy::spawn(
        &mock.base_url(),
        vec![oauth_account("a", "at-a"), oauth_account("b", "at-b")],
    )
    .await;
    assert_eq!(
        proxy.shared_current(),
        Some(AccountId("a".into())),
        "initial selection lands on a (stable id order, cold pool)"
    );

    let client = reqwest::Client::new();
    let streaming = {
        let client = client.clone();
        let url = proxy.url("/v1/messages");
        tokio::spawn(async move {
            let response = client
                .post(url)
                .header("x-api-key", "client-supplied-key")
                .body(r#"{"stream":true}"#)
                .send()
                .await
                .expect("request 1");
            (response.status(), response.bytes().await.expect("body"))
        })
    };

    // Wait until request 1's response headers reached the proxy (the switch
    // happens on header receipt, before the body finishes streaming).
    let mut switched = false;
    for _ in 0..100 {
        if proxy.shared_current() == Some(AccountId("b".into())) {
            switched = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        switched,
        "scheduler must switch off A while A still streams"
    );
    assert_eq!(
        proxy
            .pool
            .snapshot()
            .accounts
            .iter()
            .find(|a| a.id.0 == "a")
            .expect("a")
            .in_flight,
        1,
        "request 1 is still in flight on A after the switch"
    );

    // Request 2 lands on B.
    let response = post_messages(&client, &proxy, "{}").await;
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.bytes().await.expect("body").as_ref(),
        br#"{"id":"msg_b"}"#
    );

    // Request 1 completes on A, byte-identical.
    let (status, body) = streaming.await.expect("streaming task");
    assert_eq!(status, 200);
    assert_eq!(body.as_ref(), SSE_BODY.as_bytes());

    assert_eq!(
        mock.seen_bearers(),
        vec!["Bearer at-a".to_string(), "Bearer at-b".to_string()],
        "request 1 served by A, request 2 by B"
    );
}

// ---------------------------------------------------------------------------
// 4. Two eligible accounts → sooner 7d reset wins
// ---------------------------------------------------------------------------

/// Acceptance #4: with both accounts under threshold, the scheduler picks
/// the one whose 7d window resets sooner (use-it-or-lose-it). Window state
/// arrives via `/api/oauth/usage` polling before the initial selection.
#[tokio::test]
async fn scheduler_picks_account_with_sooner_seven_day_reset() {
    let mock = MockUpstream::spawn().await;
    // a's 7d window resets in 48h; b's in 12h → b must be picked first.
    mock.set_usage("at-a", (0.50, 48 * 3_600));
    mock.set_usage("at-b", (0.50, 12 * 3_600));
    mock.push(ScriptedResponse::ok(r#"{"id":"msg_4"}"#));
    let proxy = Proxy::spawn(
        &mock.base_url(),
        vec![oauth_account("a", "at-a"), oauth_account("b", "at-b")],
    )
    .await;

    assert_eq!(
        proxy.shared_current(),
        Some(AccountId("b".into())),
        "initial selection ranks by soonest 7d reset"
    );

    let client = reqwest::Client::new();
    let response = post_messages(&client, &proxy, "{}").await;
    assert_eq!(response.status(), 200);
    assert_eq!(
        mock.seen_bearers(),
        vec!["Bearer at-b".to_string()],
        "request served by the sooner-reset account"
    );
}

// ---------------------------------------------------------------------------
// 5. 429 retry-after 2 → parked ~2s, retried, succeeds
// ---------------------------------------------------------------------------

/// Acceptance #5: upstream answers 429 with `retry-after: 2`; the proxy
/// honors the park (~2s), retries, and the request succeeds. The short park
/// is served out on the SAME account (switching for a 2s park would burn
/// session stickiness for nothing).
#[tokio::test]
async fn short_429_parks_two_seconds_then_retries_and_succeeds() {
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::RateLimited {
        retry_after: Some(2),
    });
    mock.push(ScriptedResponse::ok(r#"{"id":"msg_5"}"#));
    let proxy = Proxy::spawn(
        &mock.base_url(),
        vec![oauth_account("a", "at-a"), oauth_account("b", "at-b")],
    )
    .await;

    let client = reqwest::Client::new();
    let started = std::time::Instant::now();
    let response = post_messages(&client, &proxy, "{}").await;
    let elapsed = started.elapsed();

    assert_eq!(response.status(), 200);
    assert_eq!(
        response.bytes().await.expect("body").as_ref(),
        br#"{"id":"msg_5"}"#
    );
    assert!(
        elapsed >= Duration::from_secs(2),
        "request must wait out the retry-after park, took {elapsed:?}"
    );
    assert_eq!(
        mock.seen_bearers(),
        vec!["Bearer at-a".to_string(), "Bearer at-a".to_string()],
        "parked and retried on the same account"
    );
}

// ---------------------------------------------------------------------------
// 6. All exhausted → client 429 + soonest-reset retry-after
// ---------------------------------------------------------------------------

/// Acceptance #6: every account 429s with a long park → the client gets a
/// 429 whose `retry-after` is the soonest reset across the pool.
#[tokio::test]
async fn exhausted_pool_returns_429_with_soonest_reset_retry_after() {
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::RateLimited {
        retry_after: Some(60),
    });
    mock.push(ScriptedResponse::RateLimited {
        retry_after: Some(90),
    });
    let proxy = Proxy::spawn(
        &mock.base_url(),
        vec![oauth_account("a", "at-a"), oauth_account("b", "at-b")],
    )
    .await;

    let client = reqwest::Client::new();
    let response = post_messages(&client, &proxy, "{}").await;
    assert_eq!(response.status(), 429);
    let retry_after: u64 = response
        .headers()
        .get("retry-after")
        .expect("retry-after header")
        .to_str()
        .expect("ascii")
        .parse()
        .expect("seconds");
    assert!(
        (55..=60).contains(&retry_after),
        "retry-after ≈ soonest reset (a's 60s park, not b's 90s), got {retry_after}"
    );
    let body: serde_json::Value =
        serde_json::from_slice(&response.bytes().await.expect("body")).expect("json");
    assert_eq!(body["error"]["type"], "rate_limit_error");

    assert_eq!(
        mock.seen_bearers(),
        vec!["Bearer at-a".to_string(), "Bearer at-b".to_string()],
        "both accounts were tried before giving up"
    );
}

/// A 429 WITHOUT `retry-after` is a transient, server-side limit (Anthropic
/// "Server is temporarily limiting requests (not your usage limit)"), NOT the
/// account's quota. Each account gets only a SHORT self-healing park.
///
/// Regression for the heuristic-cooldown LOCKOUT: a retry-after-less 429 burst
/// briefly parks every account, but the request must NOT hard-refuse for the
/// full park. Heuristic-degraded selection drops the heuristic-cooldown gate
/// once the whole pool is parked that way and serves the soonest-freed account.
/// So after both accounts momentarily 429, the SAME request recovers onto the
/// soonest-freed account (here the mock's default 200) instead of returning a
/// 429 lockout.
///
/// (Before the fix this test asserted a hard `429` after two attempts — that
/// encoded the bug: one over-budget request parked the whole pool for 30s and
/// every later request got a local `429, 0.0s` refuse until the park expired.)
#[tokio::test]
async fn no_retry_after_429_recovers_via_degraded_mode_not_a_lockout() {
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::RateLimited { retry_after: None });
    mock.push(ScriptedResponse::RateLimited { retry_after: None });
    // Third attempt falls through to the mock's DEFAULT_OK 200.
    let proxy = Proxy::spawn(
        &mock.base_url(),
        vec![oauth_account("a", "at-a"), oauth_account("b", "at-b")],
    )
    .await;

    let client = reqwest::Client::new();
    let response = post_messages(&client, &proxy, "{}").await;
    assert_eq!(
        response.status(),
        200,
        "the transient burst recovers on a degraded-mode lease, not a hard 429 lockout"
    );
    // a 429s, b 429s, then — instead of a hard pool refuse — degraded mode
    // re-leases a heuristic-parked account and the request is served. (Which of
    // the two it lands on depends on sub-second park ordering / stickiness; the
    // load-bearing fact is that a THIRD attempt happened at all.)
    let bearers = mock.seen_bearers();
    assert_eq!(
        bearers.len(),
        3,
        "both parked, then degraded selection retried a freed account (no lockout): {bearers:?}"
    );
    assert_eq!(bearers[0], "Bearer at-a");
    assert_eq!(bearers[1], "Bearer at-b");
    assert!(
        bearers[2] == "Bearer at-a" || bearers[2] == "Bearer at-b",
        "the third attempt re-leases a parked account, got {:?}",
        bearers[2]
    );
}

// ---------------------------------------------------------------------------
// 7. Expired token → exactly one (coalesced) refresh, config updated
// ---------------------------------------------------------------------------

/// Acceptance #7: an expired access token triggers a proactive refresh;
/// N concurrent requests coalesce into EXACTLY ONE token-endpoint call, all
/// requests go out with the refreshed token, and the refreshed tokens are
/// persisted back into the config file.
#[tokio::test]
async fn expired_token_refreshes_once_for_concurrent_requests_and_persists() {
    const CONCURRENCY: usize = 5;

    let mock = MockUpstream::spawn().await;
    mock.set_token_delay(Duration::from_millis(200)); // widen the race window
    let mut config = Config {
        upstream: mock.base_url(),
        accounts: vec![oauth_account_expiring("a", "at-stale", 1_000)], // long expired
        ..Default::default()
    };
    // Count request-owned refreshes only. The mock returns a 1h token, inside
    // the default 7h background window; a later first sweep could refresh again.
    config.scheduler.refresh_ahead_secs = 0;
    let proxy = Proxy::spawn_config(config).await;

    let client = reqwest::Client::new();
    let url = proxy.url("/v1/messages");
    let handles: Vec<_> = (0..CONCURRENCY)
        .map(|_| {
            let client = client.clone();
            let url = url.clone();
            tokio::spawn(async move {
                client
                    .post(url)
                    .header("content-type", "application/json")
                    .header("x-api-key", "client-supplied-key")
                    .body("{}")
                    .send()
                    .await
                    .expect("proxy reachable")
            })
        })
        .collect();
    for handle in handles {
        let response = handle.await.expect("request task");
        assert_eq!(response.status(), 200);
    }

    assert_eq!(
        mock.token_hits(),
        1,
        "{CONCURRENCY} concurrent refreshes must coalesce into one token call"
    );
    let bearers = mock.seen_bearers();
    assert_eq!(bearers.len(), CONCURRENCY);
    for bearer in &bearers {
        assert_eq!(
            bearer,
            &format!("Bearer {}", MockUpstream::REFRESHED_ACCESS_TOKEN),
            "every request must carry the refreshed token"
        );
    }

    // Refreshed tokens persisted (read-merge-write, async spawn_blocking —
    // poll briefly).
    let mut persisted = None;
    for _ in 0..100 {
        let config = config::load_path(&proxy.config_path).expect("reload config");
        if let AccountCredential::Oauth {
            access_token,
            refresh_token,
            ..
        } = &config.accounts[0].credential
        {
            if access_token == MockUpstream::REFRESHED_ACCESS_TOKEN {
                persisted = Some(refresh_token.clone());
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        persisted.as_deref(),
        Some(MockUpstream::REFRESHED_REFRESH_TOKEN),
        "refreshed tokens must land in the config file"
    );
}

// ---------------------------------------------------------------------------
// 8. Imports yield working accounts end-to-end
// ---------------------------------------------------------------------------

/// Acceptance #8: `llmux import` over a teamclaude config AND a
/// `~/.claude/.credentials.json` (tmp HOME) yields accounts that serve real
/// requests through the proxy.
#[tokio::test]
async fn import_teamclaude_and_claude_credentials_yield_working_accounts() {
    let tmp = TempDir::new();
    let home = tmp.path().join("home");
    let xdg = tmp.path().join("xdg-config");
    std::fs::create_dir_all(home.join(".claude")).expect("home dirs");
    std::fs::create_dir_all(&xdg).expect("xdg dir");
    let llmux_config = tmp.path().join("llmux.json");

    let expires_ms = far_future_ms();
    std::fs::write(
        home.join(".claude/.credentials.json"),
        format!(
            r#"{{"claudeAiOauth":{{"accessToken":"at-imported","refreshToken":"rt-imported","expiresAt":{expires_ms},"scopes":["user:inference"]}}}}"#
        ),
    )
    .expect("write credentials");
    std::fs::write(
        xdg.join("teamclaude.json"),
        format!(
            r#"{{"accounts":[{{"name":"tc-acct","type":"oauth","accountUuid":"uuid-tc","accessToken":"at-tc","refreshToken":"rt-tc","expiresAt":{expires_ms}}}]}}"#
        ),
    )
    .expect("write teamclaude config");

    // `import` resolves its default probe paths and the config target from
    // the environment — set them only under the lock, restore before any
    // other await point can observe them.
    {
        let _guard = ENV_LOCK.lock().await;
        let old_home = std::env::var_os("HOME");
        let old_xdg = std::env::var_os("XDG_CONFIG_HOME");
        let old_cfg = std::env::var_os(config::CONFIG_ENV);
        std::env::set_var("HOME", &home);
        std::env::set_var("XDG_CONFIG_HOME", &xdg);
        std::env::set_var(config::CONFIG_ENV, &llmux_config);

        let result = llmux::cli::import::run(llmux::cli::ImportArgs {
            from: None,
            json: None,
        })
        .await;

        let restore = |key: &str, value: Option<std::ffi::OsString>| match value {
            Some(value) => std::env::set_var(key, value),
            None => std::env::remove_var(key),
        };
        restore("HOME", old_home);
        restore("XDG_CONFIG_HOME", old_xdg);
        restore(config::CONFIG_ENV, old_cfg);
        result.expect("import succeeds");
    }

    let imported = config::load_path(&llmux_config).expect("imported config");
    let mut names: Vec<&str> = imported.accounts.iter().map(|a| a.name.as_str()).collect();
    names.sort_unstable();
    assert_eq!(
        names,
        vec!["account-1", "tc-acct"],
        "both sources imported (credentials file gets a default name)"
    );

    // The imported accounts work end-to-end through the proxy.
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn(&mock.base_url(), imported.accounts.clone()).await;

    let client = reqwest::Client::new();
    let response = post_messages(&client, &proxy, "{}").await;
    assert_eq!(response.status(), 200);

    // Manually switch to the teamclaude-imported account and prove it too
    // serves traffic (also exercises AccountPool::switch_to end-to-end).
    proxy
        .pool
        .switch_to_checked(
            &AccountId("tc-acct".into()),
            None,
            &default_params(),
            SystemTime::now(),
        )
        .expect("manual switch");
    let response = post_messages(&client, &proxy, "{}").await;
    assert_eq!(response.status(), 200);

    assert_eq!(
        mock.seen_bearers(),
        vec!["Bearer at-imported".to_string(), "Bearer at-tc".to_string()],
        "both imported credentials reached the upstream"
    );
}

// ---------------------------------------------------------------------------
// 9. Background token refresh without any client traffic
// ---------------------------------------------------------------------------

/// A2: an oauth token inside the background-refresh window (< 7h remaining)
/// is refreshed by the server's background task WITHOUT any client request
/// hitting the proxy, and the refreshed tokens are persisted. An account
/// outside the window stays untouched (exactly one token-endpoint hit).
#[tokio::test]
async fn background_refresh_renews_expiring_token_without_traffic() {
    let mock = MockUpstream::spawn().await;
    let started_ms = epoch_ms_now();
    let one_hour_left = started_ms + 3_600 * 1_000; // inside the 7h window
    let proxy = Proxy::spawn(
        &mock.base_url(),
        vec![
            oauth_account_expiring("a", "at-old", one_hour_left),
            oauth_account("b", "at-b"), // 24h out — outside the window
        ],
    )
    .await;

    // NO requests are sent. The background task's first tick (immediate at
    // startup) must refresh account a and persist the new tokens.
    let mut persisted_refresh_token = None;
    for _ in 0..200 {
        let config = config::load_path(&proxy.config_path).expect("reload config");
        if let AccountCredential::Oauth {
            access_token,
            refresh_token,
            ..
        } = &config.accounts[0].credential
        {
            if access_token == MockUpstream::REFRESHED_ACCESS_TOKEN {
                persisted_refresh_token = Some(refresh_token.clone());
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        persisted_refresh_token.as_deref(),
        Some(MockUpstream::REFRESHED_REFRESH_TOKEN),
        "background refresh must persist new tokens with zero client traffic"
    );

    assert_eq!(
        mock.token_hits(),
        1,
        "only the account inside the refresh window may be refreshed"
    );
    let config = config::load_path(&proxy.config_path).expect("reload config");
    match &config.accounts[1].credential {
        AccountCredential::Oauth { access_token, .. } => {
            assert_eq!(access_token, "at-b", "far-future account untouched");
        }
        other => panic!("unexpected credential {other:?}"),
    }
    assert!(
        mock.seen().is_empty(),
        "no proxied client request reached the upstream"
    );

    // The pool serves the refreshed credential too (not just the file).
    match proxy.pool.credential(&AccountId("a".into())) {
        Some(AccountCredential::Oauth { access_token, .. }) => {
            assert_eq!(access_token, MockUpstream::REFRESHED_ACCESS_TOKEN);
        }
        other => panic!("unexpected pool credential {other:?}"),
    }

    // The refresh stamped WHEN it happened — persisted in the config file…
    let stamped = config.accounts[0]
        .credential
        .last_refresh_ms()
        .expect("refresh persists last_refresh_ms");
    assert!(
        (started_ms..=epoch_ms_now()).contains(&stamped),
        "last_refresh_ms {stamped} outside the test window"
    );
    assert_eq!(
        config.accounts[1].credential.last_refresh_ms(),
        None,
        "unrefreshed account stays unstamped"
    );

    // …and visible in /llmux/status alongside the token expiry, so the
    // dashboard can show "refreshed N ago" next to the countdown.
    let doc: serde_json::Value = reqwest::Client::new()
        .get(proxy.url("/llmux/status"))
        .header("x-api-key", E2E_ADMIN_KEY)
        .send()
        .await
        .expect("status")
        .json()
        .await
        .expect("status json");
    let account_a = doc["accounts"]
        .as_array()
        .expect("accounts")
        .iter()
        .find(|a| a["name"] == "a")
        .expect("account a in status")
        .clone();
    assert_eq!(account_a["last_refresh_ms"], stamped);
    assert!(
        account_a["token_expires_at_ms"].as_u64().expect("expiry") > epoch_ms_now(),
        "refreshed token expiry is in the future"
    );
}

/// req1 symmetry: with routing on and both groups present, the proxy selects a
/// current for EACH group independently, logs an initial selection for each,
/// and the dashboard doc carries the per-group current map (so the TUI renders
/// both `current` lines instead of `codex (none)`).
#[tokio::test]
async fn startup_selects_and_logs_each_group_independently() {
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn(
        &mock.base_url(),
        vec![
            oauth_account("claudeacct", "at-a"),
            codex_account("codexacct", "at-c"),
        ],
    )
    .await;

    // Engine state: both groups have an independent initial selection.
    let snap = proxy.pool.snapshot();
    assert_eq!(
        snap.current_for_group(llmux::routing::BackendGroup::Claude)
            .cloned(),
        Some(AccountId("claudeacct".into()))
    );
    assert_eq!(
        snap.current_for_group(llmux::routing::BackendGroup::Codex)
            .cloned(),
        Some(AccountId("codexacct".into()))
    );

    // The startup AccountSwitched events fold into the activity hub on a
    // spawned task, so poll briefly for the codex initial-selection note.
    let client = reqwest::Client::new();
    let mut doc = serde_json::Value::Null;
    let mut found_codex_note = false;
    for _ in 0..40 {
        doc = client
            .get(proxy.url("/llmux/dashboard"))
            .header("x-api-key", E2E_ADMIN_KEY)
            .send()
            .await
            .expect("dashboard")
            .json()
            .await
            .expect("dashboard json");
        found_codex_note = doc["activity"]["completed"]
            .as_array()
            .map(|notes| {
                notes.iter().any(|c| {
                    c["text"]
                        .as_str()
                        .is_some_and(|t| t.contains("codexacct") && t.contains("initial selection"))
                })
            })
            .unwrap_or(false);
        if found_codex_note {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        found_codex_note,
        "codex initial-selection note missing from activity log: {:?}",
        doc["activity"]["completed"]
    );

    // The doc carries BOTH per-group currents (drives the TUI current lines).
    assert_eq!(doc["current_by_group"]["claude"], "claudeacct");
    assert_eq!(doc["current_by_group"]["codex"], "codexacct");
}

// ---------------------------------------------------------------------------
// 9b. Codex provider: Anthropic SSE out of a Responses stream
// ---------------------------------------------------------------------------

fn codex_account(name: &str, token: &str) -> AccountConfig {
    AccountConfig {
        name: name.to_string(),
        credential: AccountCredential::Codex {
            account_id: format!("acct-{name}"),
            access_token: token.to_string(),
            refresh_token: format!("rt-{name}"),
            expires_at_ms: far_future_ms(),
            last_refresh_ms: None,
        },
    }
}

/// Config whose only account is codex, with both codex endpoints pointed at
/// the mock (the Responses fallback route and the token endpoint).
fn codex_config(mock: &MockUpstream, accounts: Vec<AccountConfig>) -> Config {
    let mut config = Config {
        upstream: mock.base_url(),
        accounts,
        ..Default::default()
    };
    config.codex.upstream = mock.base_url();
    config.codex.token_url = format!("{}/v1/oauth/token", mock.base_url());
    // These tests exercise the codex PROVIDER via the legacy cross-group
    // overflow path (a codex-only pool serving arbitrary models). Routing now
    // defaults ON, which would 404 non-codex models against an empty claude
    // group, so disable it here to keep testing the provider in isolation.
    // The dedicated routing tests (`routing_config`) set enabled=true.
    config.routing.enabled = false;
    config
}

/// A scripted Responses-API SSE stream: text, then one function call, then
/// completion with usage.
const CODEX_RESPONSES_SSE: &str = concat!(
    "event: response.created\n",
    r#"data: {"type":"response.created","response":{"id":"resp_e2e"}}"#,
    "\n\n",
    "event: response.output_item.added\n",
    r#"data: {"type":"response.output_item.added","item":{"type":"message","role":"assistant"}}"#,
    "\n\n",
    "event: response.output_text.delta\n",
    r#"data: {"type":"response.output_text.delta","delta":"Let me check."}"#,
    "\n\n",
    "event: response.output_item.done\n",
    r#"data: {"type":"response.output_item.done","item":{"type":"message"}}"#,
    "\n\n",
    "event: response.output_item.added\n",
    r#"data: {"type":"response.output_item.added","item":{"type":"function_call","call_id":"call_w1","name":"get_weather","arguments":""}}"#,
    "\n\n",
    "event: response.function_call_arguments.delta\n",
    r#"data: {"type":"response.function_call_arguments.delta","delta":"{\"city\":\"Seoul\"}"}"#,
    "\n\n",
    "event: response.output_item.done\n",
    r#"data: {"type":"response.output_item.done","item":{"type":"function_call","call_id":"call_w1","name":"get_weather","arguments":"{\"city\":\"Seoul\"}"}}"#,
    "\n\n",
    "event: response.completed\n",
    r#"data: {"type":"response.completed","response":{"id":"resp_e2e","usage":{"input_tokens":42,"output_tokens":11}}}"#,
    "\n\n",
);

/// Split an Anthropic SSE body into `(event_type, data_json)` pairs,
/// asserting every event is well-formed.
fn parse_anthropic_sse(body: &str) -> Vec<(String, serde_json::Value)> {
    body.split("\n\n")
        .filter(|chunk| !chunk.trim().is_empty())
        .map(|chunk| {
            let mut event_type = String::new();
            let mut data = String::new();
            for line in chunk.lines() {
                if let Some(t) = line.strip_prefix("event: ") {
                    event_type = t.to_string();
                } else if let Some(d) = line.strip_prefix("data: ") {
                    data = d.to_string();
                } else {
                    panic!("malformed SSE line: {line:?}");
                }
            }
            let value: serde_json::Value = serde_json::from_str(&data).expect("data json");
            assert_eq!(value["type"], event_type, "data.type matches event line");
            (event_type, value)
        })
        .collect()
}

/// C1: a streaming Anthropic request served by a codex account comes back as
/// well-formed Anthropic SSE including a full tool_use round, while the
/// upstream saw a Responses-API request (model pinned to the default codex
/// headers, translated body) — even with the upstream stream fragmented
/// across awkward chunk boundaries.
#[tokio::test]
async fn codex_account_serves_anthropic_stream_with_tool_use() {
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::sse_plain(CODEX_RESPONSES_SSE, 9));
    let proxy =
        Proxy::spawn_config(codex_config(&mock, vec![codex_account("cx", "at-codex")])).await;

    let client = reqwest::Client::new();
    let request_body = r#"{
        "model": "claude-sonnet-4-5",
        "max_tokens": 1024,
        "stream": true,
        "system": "Be helpful.",
        "messages": [{"role": "user", "content": "weather in Seoul?"}],
        "tools": [{"name": "get_weather", "description": "Get weather",
                   "input_schema": {"type": "object", "properties": {"city": {"type": "string"}}}}]
    }"#;
    let response = post_messages(&client, &proxy, request_body).await;
    assert_eq!(response.status(), 200);
    assert_eq!(
        response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("text/event-stream")
    );
    let body = String::from_utf8(response.bytes().await.expect("body").to_vec()).expect("utf8");
    let events = parse_anthropic_sse(&body);
    let types: Vec<&str> = events.iter().map(|(t, _)| t.as_str()).collect();
    assert_eq!(
        types,
        vec![
            "message_start",
            "content_block_start", // text
            "content_block_delta",
            "content_block_stop",
            "content_block_start", // tool_use
            "content_block_delta",
            "content_block_stop",
            "message_delta",
            "message_stop",
        ],
        "full body:\n{body}"
    );
    assert_eq!(events[0].1["message"]["model"], "gpt-5.6-sol");
    assert_eq!(events[2].1["delta"]["text"], "Let me check.");
    assert_eq!(events[4].1["content_block"]["type"], "tool_use");
    assert_eq!(events[4].1["content_block"]["id"], "call_w1");
    assert_eq!(events[4].1["content_block"]["name"], "get_weather");
    assert_eq!(events[4].1["index"], 1);
    assert_eq!(events[5].1["delta"]["partial_json"], "{\"city\":\"Seoul\"}");
    assert_eq!(events[7].1["delta"]["stop_reason"], "tool_use");
    assert_eq!(events[7].1["usage"]["input_tokens"], 42);
    assert_eq!(events[7].1["usage"]["output_tokens"], 11);

    // The upstream saw a translated Responses request with codex headers.
    let seen = mock.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].path, "/responses");
    assert_eq!(seen[0].authorization.as_deref(), Some("Bearer at-codex"));
    assert_eq!(seen[0].chatgpt_account_id.as_deref(), Some("acct-cx"));
    assert_eq!(seen[0].originator.as_deref(), Some("codex_cli_rs"));
    assert_eq!(seen[0].x_api_key, None, "client x-api-key never leaks");
    let upstream_body: serde_json::Value = serde_json::from_slice(&seen[0].body).expect("json");
    assert_eq!(
        upstream_body["model"], "gpt-5.6-sol",
        "model always rewritten"
    );
    assert_eq!(upstream_body["instructions"], "Be helpful.");
    assert_eq!(upstream_body["stream"], true);
    assert_eq!(upstream_body["store"], false);
    assert_eq!(upstream_body["tools"][0]["type"], "function");
    assert_eq!(upstream_body["tools"][0]["name"], "get_weather");

    // Converter usage feeds the proxy totals (dashboard keeps working).
    let account = AccountId("cx".into());
    let mut totals = llmux::proxy::server::AccountTotals::default();
    for _ in 0..50 {
        totals = proxy_totals(&proxy, &account).await;
        if totals.requests > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(totals.requests, 1);
    assert_eq!(totals.input_tokens, 42);
    assert_eq!(totals.output_tokens, 11);
}

/// Pull one account's totals out of `/llmux/status`.
async fn proxy_totals(proxy: &Proxy, account: &AccountId) -> llmux::proxy::server::AccountTotals {
    let client = reqwest::Client::new();
    let doc: serde_json::Value = client
        .get(proxy.url("/llmux/status"))
        .header("x-api-key", E2E_ADMIN_KEY)
        .send()
        .await
        .expect("status")
        .json()
        .await
        .expect("status json");
    let entry = doc["accounts"]
        .as_array()
        .expect("accounts")
        .iter()
        .find(|a| a["name"] == account.0.as_str())
        .cloned()
        .unwrap_or_default();
    llmux::proxy::server::AccountTotals {
        requests: entry["totals"]["requests"].as_u64().unwrap_or(0),
        input_tokens: entry["totals"]["input_tokens"].as_u64().unwrap_or(0),
        output_tokens: entry["totals"]["output_tokens"].as_u64().unwrap_or(0),
    }
}

/// C2: a non-streaming client request on a codex account gets ONE aggregated
/// Anthropic Messages JSON document built from the upstream stream.
#[tokio::test]
async fn codex_account_aggregates_non_streaming_requests() {
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::sse_plain(CODEX_RESPONSES_SSE, 16));
    let proxy =
        Proxy::spawn_config(codex_config(&mock, vec![codex_account("cx", "at-codex")])).await;

    let client = reqwest::Client::new();
    let response = post_messages(
        &client,
        &proxy,
        r#"{"model":"claude-sonnet-4-5","messages":[{"role":"user","content":"hi"}]}"#,
    )
    .await;
    assert_eq!(response.status(), 200);
    assert_eq!(
        response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("application/json")
    );
    let message: serde_json::Value = response.json().await.expect("json");
    assert_eq!(message["type"], "message");
    assert_eq!(message["model"], "gpt-5.6-sol");
    assert_eq!(message["stop_reason"], "tool_use");
    assert_eq!(message["content"][0]["type"], "text");
    assert_eq!(message["content"][0]["text"], "Let me check.");
    assert_eq!(message["content"][1]["type"], "tool_use");
    assert_eq!(message["content"][1]["input"]["city"], "Seoul");
    assert_eq!(message["usage"]["input_tokens"], 42);
    assert_eq!(message["usage"]["output_tokens"], 11);
}

const CODEX_FAILED_SSE: &str = concat!(
    "event: response.created\n",
    r#"data: {"type":"response.created","response":{"id":"resp_f"}}"#,
    "\n\n",
    "event: response.failed\n",
    r#"data: {"type":"response.failed","response":{"id":"resp_f","error":{"message":"boom"},"usage":{"input_tokens":40,"input_tokens_details":{"cached_tokens":30},"output_tokens":5}}}"#,
    "\n\n",
);

/// The connection may break or stay open after the last event of an answer. The
/// client waits for nothing by then. A whole answer does not become an error that
/// would make it pay twice, and a failed one is told once.
#[tokio::test]
async fn a_whole_answer_outlives_its_connection() {
    let whole = CODEX_RESPONSES_SSE.to_string();
    let cut = ScriptedResponse::SseThenCut {
        prefix: whole.clone(),
    };
    let stalled = ScriptedResponse::SseThenStall { prefix: whole };
    let failed = ScriptedResponse::SseThenStall {
        prefix: CODEX_FAILED_SSE.into(),
    };
    let requests =
        ["gpt-6.2-sol", "grok-4.7"].map(|model| [true, false].map(|stream| (model, stream)));
    for (then, ok) in [(cut, true), (stalled, true), (failed, false)] {
        for (model, stream) in requests.into_iter().flatten() {
            let mock = MockUpstream::spawn().await;
            mock.push(then.clone());
            let accounts = vec![codex_account("cx", "at-codex"), grok_routing_account(&mock)];
            let mut config = codex_config(&mock, accounts);
            config.grok.upstream = mock.base_url();
            let proxy = Proxy::spawn_config(config).await;
            let body = serde_json::json!({
                "model": model,
                "stream": stream,
                "messages": [{"role": "user", "content": "hi"}],
            })
            .to_string();
            let answer = async {
                let answer = post_messages(&reqwest::Client::new(), &proxy, &body).await;
                let status = answer.status().as_u16();
                (status, answer.text().await.expect("a body that ends"))
            };
            let (status, text) = tokio::time::timeout(Duration::from_secs(10), answer)
                .await
                .expect("the answer ends with its last event");
            assert_eq!(status, if ok || stream { 200 } else { 502 }, "{text}");
            assert_eq!(text.contains("tool_use"), ok, "{text}");
            assert_eq!(text.matches("boom").count(), usize::from(!ok), "{text}");
            let doc = accounting_doc(&proxy).await;
            let row = finished_row(&doc);
            assert_eq!(row["aborted"] == true, !ok, "{row}");
            assert_eq!(row["tokens"]["output"], if ok { 11 } else { 5 }, "{row}");
        }
    }
}

/// The provider reported what the answer cost, then failed it or was cut off
/// (#278). The client gets a 502 either way, and the cost is on the books.
#[tokio::test]
async fn codex_failed_non_streaming_request_books_its_reported_usage() {
    // Cut inside the last event: nothing says that the answer is whole.
    let whole = CODEX_FAILED_SSE.replace("response.failed", "response.completed");
    for answer in [
        ScriptedResponse::sse_plain(CODEX_FAILED_SSE, 16),
        ScriptedResponse::SseThenCut {
            prefix: whole.trim_end().into(),
        },
    ] {
        let mock = MockUpstream::spawn().await;
        mock.push(answer);
        let proxy =
            Proxy::spawn_config(codex_config(&mock, vec![codex_account("cx", "at-codex")])).await;
        let client = reqwest::Client::new();
        let response = post_messages(
            &client,
            &proxy,
            r#"{"model":"claude-sonnet-4-5","messages":[{"role":"user","content":"hi"}]}"#,
        )
        .await;
        assert_eq!(response.status(), 502);
        response.bytes().await.unwrap();
        let mut row = serde_json::Value::Null;
        for _ in 0..200 {
            let doc: serde_json::Value = get_dashboard(&proxy, Some(E2E_ADMIN_KEY))
                .await
                .json()
                .await
                .expect("dashboard json");
            if let Some(found) = doc["model_usage"].as_array().and_then(|rows| {
                rows.iter()
                    .find(|r| r["group"] == "codex" && r["errors"] == 1)
                    .cloned()
            }) {
                row = found;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(row["requests"], 1, "{row}");
        assert_eq!(row["tokens_in"], 10, "fresh = 40 - 30 cached: {row}");
        assert_eq!(row["tokens_out"], 5, "{row}");
        assert_eq!(row["cache_read"], 30, "{row}");
    }
}

async fn accounting_doc(proxy: &Proxy) -> serde_json::Value {
    finished_origins(proxy, 1).await;
    get_dashboard(proxy, Some(E2E_ADMIN_KEY))
        .await
        .json()
        .await
        .unwrap()
}

fn finished_row(doc: &serde_json::Value) -> &serde_json::Value {
    let rows = doc["activity"]["completed"].as_array().unwrap();
    rows.iter().find(|r| r["kind"] == "request").unwrap()
}

async fn accounting_row(proxy: &Proxy) -> serde_json::Value {
    let doc = accounting_doc(proxy).await;
    let row = finished_row(&doc);
    let model = &doc["model_usage"][0];
    assert_eq!(model["requests"], 1);
    assert_eq!(model["model"], row["model"]);
    assert_eq!(model["cost_usd"], row["cost_usd"]);
    assert_eq!(model["priced"], row["priced"], "{model} vs {row}");
    let calendar = doc["usage_stats"].as_array().unwrap();
    assert_eq!(calendar.len(), 3);
    for bucket in calendar {
        assert_eq!(bucket["cost_usd"], row["cost_usd"]);
        assert_eq!(bucket["priced"], row["priced"], "{bucket} vs {row}");
    }
    row.clone()
}

fn assert_no_inference_quote(row: &serde_json::Value) {
    assert!(
        row["tokens"].is_null(),
        "an estimate is not metering: {row}"
    );
    assert_eq!(row["cost_usd"], 0.0);
    assert_eq!(row["priced"], true, "{row}");
    assert_eq!(row["price_class"]["non_inference"], true);
}

#[tokio::test]
async fn wire_accounting_native_claude_count_is_free_but_not_measured_usage() {
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn(&mock.base_url(), vec![oauth_account("a", "at-a")]).await;
    let client = reqwest::Client::new();
    let body = r#"{"model":"claude-opus-5-5","messages":[{"role":"user","content":"hi"}]}"#;
    for url in [
        "/v1/messages/count_tokens",
        "/v1/messages/count_tokens?beta=true",
    ] {
        mock.push(ScriptedResponse::ok(r#"{"input_tokens":12345}"#));
        let response = client
            .post(proxy.url(url))
            .header("content-type", "application/json")
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(
            response.json::<serde_json::Value>().await.unwrap()["input_tokens"],
            12345
        );
    }
    let seen = mock.seen();
    assert_eq!(seen.len(), 2);
    assert!(seen
        .iter()
        .all(|r| r.method == "POST" && r.path == "/v1/messages/count_tokens"));
    finished_origins(&proxy, 2).await;
    let doc = accounting_doc(&proxy).await;
    let model = &doc["model_usage"][0];
    assert_eq!(model["group"], "claude");
    assert_eq!(model["requests"], 2);
    assert_eq!(model["priced"], true, "{model}");
    assert_eq!(model["non_inference_requests"], 2);
    assert_eq!(model["tokens_in"], 0);
    let calendar = doc["usage_stats"].as_array().unwrap();
    assert_eq!(calendar.len(), 3);
    for bucket in calendar {
        assert_eq!(bucket["priced"], true, "{bucket}");
        assert!(bucket["missing"].is_null());
        assert_eq!(bucket["cost_usd"], 0.0);
    }
    for row in doc["activity"]["completed"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["kind"] == "request")
    {
        assert_no_inference_quote(row);
    }
    mock.push(ScriptedResponse::ok(
        r#"{"usage":{"input_tokens":1000,"output_tokens":100}}"#,
    ));
    let response = post_messages(&client, &proxy, body).await;
    assert_eq!(response.status(), 200);
    finished_origins(&proxy, 3).await;
    let doc = accounting_doc(&proxy).await;
    let model = &doc["model_usage"][0];
    assert_eq!(model["requests"], 3);
    assert_eq!(model["non_inference_requests"], 2);
    assert_eq!(model["priced"], true);
    assert_eq!(model["tokens_in"], 1000);
    assert_eq!(model["tokens_out"], 100);
    assert!((model["cost_usd"].as_f64().unwrap() - 0.006).abs() < 1e-12);
    assert!(doc["usage_stats"]
        .as_array()
        .unwrap()
        .iter()
        .all(|b| b["priced"] == true && b["cost_usd"] == model["cost_usd"]));
}

#[tokio::test]
async fn wire_accounting_query_mentioning_count_tokens_is_still_inference() {
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::ok(r#"{"input_tokens":12345}"#));
    let proxy = Proxy::spawn(&mock.base_url(), vec![oauth_account("a", "at-a")]).await;
    let response = reqwest::Client::new()
        .post(proxy.url("/v1/messages?hint=count_tokens"))
        .header("content-type", "application/json")
        .body(r#"{"model":"claude-opus-5-5","messages":[{"role":"user","content":"hi"}]}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(mock.seen()[0].path, "/v1/messages");
    let row = accounting_row(&proxy).await;
    assert_eq!(row["priced"], false);
    assert_ne!(row["msg_kind"], "count");
    assert!(row["tokens"].is_null());
}

#[tokio::test]
async fn wire_accounting_empty_provider_error_is_not_a_local_refusal() {
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::ClientError {
        status: 400,
        body: String::new(),
    });
    let proxy =
        Proxy::spawn_config(codex_config(&mock, vec![codex_account("cx", "at-codex")])).await;
    let response = post_messages(
        &reqwest::Client::new(),
        &proxy,
        r#"{"model":"gpt-6.3-astra","messages":[{"role":"user","content":"hi"}]}"#,
    )
    .await;
    assert_eq!(response.status(), 400);
    assert_eq!(mock.seen().len(), 1);
    let row = accounting_row(&proxy).await;
    assert!(row["tokens"].is_null());
    assert_eq!(row["priced"], false, "{row}");
    assert!(row["price_class"]["non_inference"].is_null());
}

#[tokio::test]
async fn wire_accounting_native_repeated_terminal_is_relayed_but_not_charged_twice() {
    let mock = MockUpstream::spawn().await;
    let event = r#"data: {"type":"response.completed","response":{"status":"completed","usage":{"input_tokens":272000,"input_tokens_details":{"cached_tokens":60000,"cache_write_tokens":30000,"cache_write_tokens_details":{"ttl_12h_tokens":20000}},"output_tokens":1000,"output_tokens_details":{"reasoning_tokens":800}}}}"#;
    let wire = format!("{event}\r\n\r\n{event}\r\n\r\n");
    mock.push(ScriptedResponse::sse_codex(&wire, 7, &[]));
    let proxy =
        Proxy::spawn_config(codex_config(&mock, vec![codex_account("cx", "at-codex")])).await;
    let response = reqwest::Client::new()
        .post(proxy.url("/v1/responses"))
        .bearer_auth(E2E_ADMIN_KEY)
        .json(&serde_json::json!({"model":"gpt-6.3-astra","stream":true,"input":"hi"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.text().await.unwrap(), wire);
    let row = accounting_row(&proxy).await;
    assert_eq!(row["tokens"]["input"], 182000);
    assert_eq!(row["tokens"]["output"], 1000);
    assert!(
        (row["cost_usd"].as_f64().unwrap() - 2.02).abs() < 1e-9,
        "{row}"
    );
}

#[tokio::test]
async fn native_first_terminal_controls_json_stream_and_activity() {
    let completed = "data: {\"type\":\"response.completed\",\r\ndata: \"response\":{\"id\":\"ok\",\"status\":\"completed\",\"usage\":{\"input_tokens\":23,\"output_tokens\":7}}}";
    let failed = "data: {\"type\":\"response.failed\",\r\ndata: \"response\":{\"id\":\"bad\",\"status\":\"failed\",\"error\":{\"message\":\"boom\"},\"usage\":{\"input_tokens\":99,\"output_tokens\":2}}}";
    let unmetered =
        r#"data: {"type":"response.completed","response":{"id":"empty","status":"completed"}}"#;
    let malformed = r#"data: {"type":"response.completed","response":null}"#;
    let empty = r#"data: {"type":"response.completed","response":{}}"#;
    let invalid = r#"data: {"type":"response.completed","response":{"id":42,"status":"completed","usage":{"input_tokens":2,"output_tokens":8}}}"#;
    let bad_output = r#"data: {"type":"response.completed","response":{"id":"bad","output":{}}}"#;
    let nested = r#"data: {"type":"response.completed","response":{"id":"nested","status":"failed","usage":{"input_tokens":2,"output_tokens":3}}}"#;
    let with_error = r#"data: {"type":"response.completed","response":{"id":"err","error":{"message":"bad"},"usage":{"input_tokens":5,"output_tokens":1}}}"#;
    let zero = r#"data: {"type":"response.completed","response":{"id":"zero","status":"completed","usage":{"input_tokens":0,"output_tokens":0}}}"#;
    // The codex client reads on past an error event whose code it doesn't know.
    let notice = r#"data: {"type":"error","error":{"code":"new_notice","message":"slow"}}"#;
    let noticed = [completed, failed].map(|end| format!("{notice}\r\n\r\n{end}"));
    for (first, last, aborted, id, input, output) in [
        (noticed[0].as_str(), failed, false, "ok", 23, 7),
        (noticed[1].as_str(), completed, true, "bad", 99, 2),
        (completed, failed, false, "ok", 23, 7),
        (failed, completed, true, "bad", 99, 2),
        (completed, "", false, "ok", 23, 7),
        (failed, "", true, "bad", 99, 2),
        (nested, completed, true, "nested", 2, 3),
        (with_error, completed, true, "err", 5, 1),
        (zero, failed, false, "zero", 0, 0),
        (unmetered, failed, false, "empty", 0, 0),
        (malformed, failed, true, "", 0, 0),
        (malformed, "", true, "", 0, 0),
        (empty, failed, true, "", 0, 0),
        (empty, "", true, "", 0, 0),
        (invalid, completed, true, "", 2, 8),
        (bad_output, completed, true, "", 0, 0),
    ] {
        for stream in [false, true] {
            // A single terminal at EOF, or contradictory terminals; exercise both
            // the normal frame loop and the final unterminated event.
            let wire = if last.is_empty() {
                first.to_owned()
            } else {
                format!(
                    "{first}\r\n\r\n{last}{}",
                    if stream { "" } else { "\r\n\r\n" }
                )
            };
            let mock = MockUpstream::spawn().await;
            mock.push(ScriptedResponse::sse_codex(&wire, 5, &[]));
            let proxy =
                Proxy::spawn_config(codex_config(&mock, vec![codex_account("cx", "at-codex")]))
                    .await;
            let response = reqwest::Client::new()
                .post(proxy.url("/v1/responses"))
                .bearer_auth(E2E_ADMIN_KEY)
                .json(&serde_json::json!({"model":"gpt-6.3-astra","input":"hi","stream":stream}))
                .send()
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                if aborted && !stream { 502 } else { 200 }
            );
            if stream {
                assert_eq!(response.bytes().await.unwrap().as_ref(), wire.as_bytes());
            } else {
                let json: serde_json::Value = response.json().await.unwrap();
                if id.is_empty() {
                    assert_eq!(json["error"]["message"], "invalid terminal response");
                } else {
                    assert_eq!(json["id"], id);
                }
                if !aborted {
                    assert_eq!(json["status"], "completed");
                }
                if id.is_empty() || first == unmetered {
                    assert!(json.get("usage").is_none());
                } else {
                    assert_eq!(json["usage"]["input_tokens"], input);
                    assert_eq!(json["usage"]["output_tokens"], output);
                }
            }
            let row = accounting_row(&proxy).await;
            let measured = first == invalid || (!id.is_empty() && first != unmetered);
            assert_eq!(row["priced"], measured, "{row}");
            if measured {
                assert_eq!(row["tokens"]["input"], input);
                assert_eq!(row["tokens"]["output"], output);
            } else {
                assert!(row["tokens"].is_null(), "{row}");
            }
            assert_eq!(
                row["aborted"].as_bool().unwrap_or(false),
                aborted,
                "{stream}: {row}"
            );
        }
    }
}

#[tokio::test]
async fn unframed_tool_is_never_delivered_but_terminal_usage_still_counts() {
    use serde_json::json;
    let client = reqwest::Client::new();
    let start = json!({"type":"response.created","sequence_number":0,"response":{"id":"r"}});
    let call = json!({"type":"function_call","id":"fc","call_id":"cut","name":"Read",
        "arguments":"{}","status":"completed"});
    let last = json!({"type":"response.completed","sequence_number":1,"response":{"id":"r",
        "status":"completed","usage":{"input_tokens":23,"output_tokens":7},"output":[call]}});
    for flavor in [CompatFlavor::Codex, CompatFlavor::Grok] {
        for messages in [true, false] {
            for stream in [false, true] {
                let mock = MockUpstream::spawn().await;
                mock.push(ScriptedResponse::sse_plain(
                    &format!("data: {start}\r\n\r\ndata: {last}\r\n"),
                    17,
                ));
                let mut config = flavor.config(&mock);
                config.routing.enabled = true;
                let proxy = Proxy::spawn_config(config).await;
                let model = match flavor {
                    CompatFlavor::Codex => "gpt-6.3-astra",
                    CompatFlavor::Grok => "grok-4.7",
                };
                let response = if messages {
                    let input = json!({"model":model,"stream":stream,"messages":[{"role":"user","content":"hi"}],
                        "tools":[{"name":"Read","input_schema":{"type":"object"}}]});
                    post_claude_code(&client, &proxy, &input.to_string()).await
                } else {
                    client
                        .post(proxy.url("/v1/responses"))
                        .bearer_auth(E2E_ADMIN_KEY)
                        .json(&json!({"model":model,"input":"hi","stream":stream}))
                        .send()
                        .await
                        .unwrap()
                };
                assert_eq!(response.status(), if stream { 200 } else { 502 });
                let body = response.text().await.unwrap();
                assert!(!body.contains("\"cut\""), "{body}");
                if stream {
                    assert!(
                        body.contains(if messages {
                            "event: error"
                        } else {
                            "response.failed"
                        }),
                        "{body}"
                    );
                }
                let row = accounting_row(&proxy).await;
                assert_eq!(row["aborted"], true);
                assert_eq!(row["priced"], true);
                assert_eq!(row["tokens"]["input"], 23);
                assert_eq!(row["tokens"]["output"], 7);
            }
        }
    }
}

#[tokio::test]
async fn native_partial_output_survives_a_completion_envelope() {
    use serde_json::json;
    let partial = json!({
        "id":"partial", "status":"incomplete", "incomplete_details":{"reason":"max_output_tokens"},
        "output":[{"type":"message", "role":"assistant", "content":[{"type":"output_text", "text":"first half"}]}],
        "usage":{"input_tokens":23, "output_tokens":7}
    });
    let late = json!({"type":"response.completed", "response":{"id":"late", "status":"completed",
        "usage":{"input_tokens":99, "output_tokens":42}}});
    for kind in ["response.incomplete", "response.completed"] {
        for stream in [false, true] {
            let first = json!({"type":kind, "response":partial});
            let wire = format!("data: {first}\r\n\r\ndata: {late}\r\n\r\n");
            let mock = MockUpstream::spawn().await;
            mock.push(ScriptedResponse::sse_codex(&wire, 5, &[]));
            let proxy =
                Proxy::spawn_config(codex_config(&mock, vec![codex_account("cx", "at-codex")]))
                    .await;
            let response = reqwest::Client::new()
                .post(proxy.url("/v1/responses"))
                .bearer_auth(E2E_ADMIN_KEY)
                .json(&json!({"model":"gpt-6.3-astra", "input":"hi", "stream":stream}))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 200, "{kind} stream={stream}");
            if stream {
                assert_eq!(response.bytes().await.unwrap().as_ref(), wire.as_bytes());
            } else {
                assert_eq!(response.json::<serde_json::Value>().await.unwrap(), partial);
            }
            let row = accounting_row(&proxy).await;
            assert_eq!(row["tokens"]["input"], 23);
            assert_eq!(row["tokens"]["output"], 7);
            assert_eq!(row["priced"], true);
            assert_eq!(
                row["aborted"], true,
                "incomplete is not a complete main turn"
            );
        }
    }
}

fn assert_messages_usage(body: &str, stream: bool, input: u64, output: u64) {
    #[derive(serde::Deserialize)]
    struct Usage {
        input_tokens: u64,
        output_tokens: u64,
    }
    let check = |usage: &serde_json::Value, expected| {
        let counts: Usage = serde_json::from_value(usage.clone()).unwrap();
        assert_eq!((counts.input_tokens, counts.output_tokens), expected);
    };
    if stream {
        let events = parse_anthropic_sse(body);
        assert_eq!(events[0].0, "message_start");
        check(&events[0].1["message"]["usage"], (0, 0));
        let (_, delta) = events
            .iter()
            .find(|(kind, _)| kind == "message_delta")
            .unwrap();
        check(&delta["usage"], (input, output));
    } else {
        let message: serde_json::Value = serde_json::from_str(body).unwrap();
        check(&message["usage"], (input, output));
    }
}

#[tokio::test]
async fn wire_accounting_absent_usage_is_not_an_explicit_zero() {
    use serde_json::json;
    for grok in [false, true] {
        for stream in [false, true] {
            for usage in [
                serde_json::Value::Null,
                json!({}),
                json!({"input_tokens":null}),
                // A TTL split alone is not a write count. Numeric cache-only
                // reports are metered by the partial-usage cases below.
                json!({"input_tokens_details":{"cached_tokens":null,"cache_write_tokens":null,
                    "cache_write_tokens_details":{"ttl_12h_tokens":3}}}),
                json!({"input_tokens":0,"output_tokens":0}),
            ] {
                let mock = MockUpstream::spawn().await;
                let model = if grok { "grok-4.7" } else { "gpt-6.3-astra" };
                let frame = json!({"type":"response.completed","response":{"id":"r","model":model,"status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]}],"usage":usage}});
                let wire = format!("data: {frame}\n\n");
                let config = if grok {
                    mock.push(ScriptedResponse::sse_plain(&wire, 13));
                    let mut c = routing_config(&mock, vec![grok_routing_account(&mock)], "error");
                    c.grok.upstream = mock.base_url();
                    c
                } else {
                    mock.push(ScriptedResponse::sse_codex(&wire, 13, &[]));
                    codex_config(&mock, vec![codex_account("cx", "at-codex")])
                };
                let proxy = Proxy::spawn_config(config).await;
                let req = json!({"model":model,"stream":stream,"messages":[{"role":"user","content":"hi"}]});
                let reply = post_messages(&reqwest::Client::new(), &proxy, &req.to_string()).await;
                assert_eq!(reply.status(), 200);
                assert_messages_usage(&reply.text().await.unwrap(), stream, 0, 0);
                let row = accounting_row(&proxy).await;
                let measured = usage["input_tokens"] == 0;
                assert_eq!(
                    row["priced"], measured,
                    "{model} stream={stream}, {usage}: {row}"
                );
                assert_eq!(row["tokens"].is_object(), measured);
                assert_eq!(row["cost_usd"], 0.0);
            }
        }
    }
}

#[tokio::test]
async fn wire_accounting_one_sided_responses_preserve_only_the_known_charge() {
    use serde_json::json;
    for (model, native) in [
        ("gpt-6.3-astra", true),
        ("gpt-6.3-astra", false),
        ("grok-4.7", false),
    ] {
        for stream in [false, true] {
            // Expected microdollars (fresh/output/read/write/12h per million):
            // Astra 8/40/0.40/10/20, Grok 2/6/0.50/2/2.
            for (usage, astra, grok) in [
                (json!({"input_tokens":0}), 0, 0),
                (json!({"output_tokens":0}), 0, 0),
                (json!({"input_tokens":12,"output_tokens":null}), 96, 24),
                (json!({"input_tokens":null,"output_tokens":3}), 120, 18),
                (
                    json!({"input_tokens_details":{"cached_tokens":90,"cache_write_tokens":3}}),
                    66,
                    51,
                ),
                (
                    json!({"input_tokens_details":{"cached_tokens":0,"cache_write_tokens":null}}),
                    0,
                    0,
                ),
                (
                    json!({"input_tokens":null,"output_tokens":10,"input_tokens_details":{
                        "cache_write_tokens":7000,"cache_write_tokens_details":{"ttl_12h_tokens":4000}
                    }}),
                    110_400,
                    14_060,
                ),
            ] {
                let mock = MockUpstream::spawn().await;
                let frame = json!({"type":"response.completed","response":{"id":"r","model":model,"status":"completed","output":[],"usage":usage}});
                let wire = format!("data: {frame}\n\n");
                let config = if model == "grok-4.7" {
                    mock.push(ScriptedResponse::sse_plain(&wire, 13));
                    let mut c = routing_config(&mock, vec![grok_routing_account(&mock)], "error");
                    c.grok.upstream = mock.base_url();
                    c
                } else {
                    mock.push(ScriptedResponse::sse_codex(&wire, 13, &[]));
                    codex_config(&mock, vec![codex_account("cx", "at-codex")])
                };
                let proxy = Proxy::spawn_config(config).await;
                let client = reqwest::Client::new();
                let reply = if native {
                    client
                        .post(proxy.url("/v1/responses"))
                        .bearer_auth(E2E_ADMIN_KEY)
                        .json(&json!({"model":model,"input":"hi","stream":stream}))
                        .send()
                        .await
                        .unwrap()
                } else {
                    let req = json!({"model":model,"stream":stream,"messages":[{"role":"user","content":"hi"}]});
                    post_messages(&client, &proxy, &req.to_string()).await
                };
                assert_eq!(reply.status(), 200);
                let text = reply.text().await.unwrap();
                if !native {
                    assert_messages_usage(
                        &text,
                        stream,
                        usage["input_tokens"].as_u64().unwrap_or(0),
                        usage["output_tokens"].as_u64().unwrap_or(0),
                    );
                }
                let row = accounting_row(&proxy).await;
                assert_eq!(
                    row["priced"], false,
                    "{model} {native} {stream} {usage}: {row}"
                );
                let usd = f64::from(if model == "grok-4.7" { grok } else { astra }) / 1e6;
                assert!(
                    (row["cost_usd"].as_f64().unwrap() - usd).abs() < 1e-12,
                    "{model} native={native} stream={stream} {usage}: expected {usd}, got {row}"
                );
                let details = &usage["input_tokens_details"];
                let saved: serde_json::Value = serde_json::from_slice(
                    &std::fs::read(proxy.config_path.with_file_name("activity.jsonl")).unwrap(),
                )
                .unwrap();
                for key in ["id", "cost_usd", "priced"] {
                    assert_eq!(saved[key], row[key]);
                }
                for tokens in [&row["tokens"], &saved["tokens"]] {
                    for (side, field) in [("input", "input_tokens"), ("output", "output_tokens")] {
                        let count = usage[field].as_u64();
                        assert_eq!(tokens[side], count.unwrap_or(0));
                        assert_eq!(tokens["missing"][side] == true, count.is_none(), "{tokens}");
                    }
                    assert_eq!(tokens["cache_read"], details["cached_tokens"]);
                    assert_eq!(tokens["cache_creation"], details["cache_write_tokens"]);
                    assert_eq!(
                        tokens["cache_creation_extended"],
                        details["cache_write_tokens_details"]["ttl_12h_tokens"]
                    );
                }
            }
        }
    }
}

#[tokio::test]
async fn wire_accounting_messages_coverage_tracks_each_attempt() {
    use serde_json::json;
    for (usage, stream, complete, expected) in [
        (json!({"input_tokens":12}), false, false, 48),
        (json!({"output_tokens":3}), false, false, 60),
        (json!({}), false, false, 0),
        (json!({"input_tokens":0,"output_tokens":0}), false, true, 0),
        (
            json!({"input_tokens":12,"output_tokens":3}),
            false,
            true,
            108,
        ),
        (json!({"output_tokens":3}), true, true, 108),
        (json!({"output_tokens":0}), true, true, 48),
        (json!({"input_tokens":15}), true, false, 60),
        (
            json!({"output_tokens":3,"iterations":[{"type":"fallback_message","model":"claude-opus-5-5","output_tokens":3}]}),
            true,
            false,
            60,
        ),
        (
            json!({"input_tokens":12,"output_tokens":3,"iterations":[{"type":"advisor_message","model":"claude-opus-5-5","input_tokens":2}]}),
            false,
            false,
            116,
        ),
    ] {
        let mock = MockUpstream::spawn().await;
        let body = if stream {
            let start = json!({"type":"message_start","message":{"model":"claude-opus-5-5","usage":{"input_tokens":12}}});
            let end =
                json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":usage});
            format!("data: {start}\n\ndata: {end}\n\ndata: {{\"type\":\"message_stop\"}}\n\n")
        } else {
            json!({"type":"message","id":"m","model":"claude-opus-5-5","usage":usage}).to_string()
        };
        mock.push(if stream {
            ScriptedResponse::sse_plain(&body, 7)
        } else {
            ScriptedResponse::ok(&body)
        });
        let proxy = Proxy::spawn(&mock.base_url(), vec![oauth_account("a", "at-a")]).await;
        let req = json!({"model":"claude-opus-5-5","stream":stream,"messages":[{"role":"user","content":"hi"}]});
        let reply = post_messages(&reqwest::Client::new(), &proxy, &req.to_string()).await;
        assert_eq!(reply.status(), 200);
        assert_eq!(reply.text().await.unwrap(), body);
        let row = accounting_row(&proxy).await;
        assert_eq!(row["priced"], complete, "{usage}: {row}");
        assert!(
            (row["cost_usd"].as_f64().unwrap() - f64::from(expected) / 1e6).abs() < 1e-12,
            "{usage}: {row}"
        );
    }
}

#[tokio::test]
async fn wire_accounting_failed_envelopes_keep_usage_but_never_complete() {
    use serde_json::json;
    for stream in [false, true] {
        for mut response in [
            json!({"status":"failed"}),
            json!({"status":"completed","error":{"message":"bad"}}),
            json!({"status":"incomplete","error":"bad","incomplete_details":{"reason":"max_output_tokens"}}),
        ] {
            let mock = MockUpstream::spawn().await;
            response["usage"] = json!({"input_tokens":12,"output_tokens":3});
            let kind = if response["status"] == "incomplete" {
                "response.incomplete"
            } else {
                "response.completed"
            };
            let frame = json!({"type":kind,"response":response});
            mock.push(ScriptedResponse::sse_codex(
                &format!("data: {frame}\n\n"),
                13,
                &[],
            ));
            let proxy =
                Proxy::spawn_config(codex_config(&mock, vec![codex_account("cx", "at-codex")]))
                    .await;
            let req = json!({"model":"gpt-6.3-astra","stream":stream,"messages":[{"role":"user","content":"hi"}]});
            let reply = post_messages(&reqwest::Client::new(), &proxy, &req.to_string()).await;
            assert_eq!(reply.status(), if stream { 200 } else { 502 });
            let body = reply.text().await.unwrap();
            assert!(body.contains("\"error\"") && !body.contains("message_stop"));
            let row = accounting_row(&proxy).await;
            assert_eq!(row["aborted"], true, "{frame}: {row}");
            assert_eq!(row["priced"], true);
            assert!((row["cost_usd"].as_f64().unwrap() - 0.000216).abs() < 1e-12);
        }
    }
}

#[tokio::test]
async fn wire_accounting_grok_books_the_reported_model_not_the_stamp() {
    use serde_json::json;
    let build = "grok-4.7-build";
    let fast = "grok-4.7-build-fast";
    for (created, terminal, expected, usd) in [
        (build, Some(fast), fast, 0.948),
        (fast, Some(build), build, 0.632),
        (fast, None, fast, 0.948),
        // 140k fresh + written, 60k cached, 1k output, at the long 4.3 rates.
        (fast, Some("grok-4.3"), "grok-4.3", 0.379),
        ("GROK-4.3", None, "grok-4.3", 0.379),
        ("grok-4.3", Some("grok-4.30"), "grok-4.3", 0.379),
        ("grok-4.3", Some(fast), fast, 0.948),
        (
            "grok-4.7-builder",
            Some("claude-opus-5-5"),
            "grok-4.7",
            0.632,
        ),
    ] {
        for (stream, kind) in [
            (true, "response.completed"),
            (false, "response.completed"),
            (false, "response.failed"),
        ] {
            let mock = MockUpstream::spawn().await;
            let start = json!({"type":"response.created","response":{"model":created}});
            let end = json!({"type":kind,"response":{"model":terminal,"usage":{"input_tokens":200000,
                "input_tokens_details":{"cached_tokens":60000,"cache_write_tokens":30000},
                "output_tokens":1000,"output_tokens_details":{"reasoning_tokens":800},"cost_in_usd_ticks":1}}});
            mock.push(ScriptedResponse::sse_plain(
                &format!("data: {start}\n\ndata: {end}\n\n"),
                13,
            ));
            let mut config = routing_config(&mock, vec![grok_routing_account(&mock)], "error");
            config.grok.upstream = mock.base_url();
            config.grok.client_model = Some("display-only".into());
            let proxy = Proxy::spawn_config(config).await;
            let request =
                json!({"model":"grok","stream":stream,"messages":[{"role":"user","content":"hi"}]});
            let reply = post_messages(&reqwest::Client::new(), &proxy, &request.to_string()).await;
            let failed = kind == "response.failed";
            assert_eq!(reply.status(), if failed { 502 } else { 200 });
            let body = reply.text().await.unwrap();
            assert!(
                failed || body.contains("\"model\":\"display-only\""),
                "{body}"
            );
            let row = accounting_row(&proxy).await;
            assert_eq!(row["group"], "grok");
            assert_eq!(row["model"], expected, "{kind} stream={stream}: {row}");
            assert_eq!(
                row["fast"], false,
                "Fast is a distinct model, not a service tier"
            );
            assert_eq!(row["price_class"], json!({"long_context":true}));
            assert!(
                (row["cost_usd"].as_f64().unwrap() - usd).abs() < 1e-9,
                "{row}"
            );
        }
    }
}

/// Claude Code auto mode's server-side tool-use review request, as a body
/// fragment. `stream` is spliced in so the same request drives both legs.
fn safeguarded_request(stream: bool, safeguards: bool) -> String {
    let safeguards = if safeguards {
        r#","safeguards":[{"type":"dangerous_tool_use","classifier_context":{}}]"#
    } else {
        ""
    };
    format!(
        r#"{{"model":"claude-sonnet-4-5","max_tokens":1024,"stream":{stream},
            "messages":[{{"role":"user","content":"weather in Seoul?"}}]{safeguards}}}"#
    )
}

/// The only honest answer a translated backend can give: review `available`,
/// every tool call per-call `unavailable` (`unsupported`) so the client
/// classifies that call locally without latching the session, never an
/// invented verdict.
fn unavailable_call_w1() -> serde_json::Value {
    serde_json::json!([{
        "type": "dangerous_tool_use",
        "status": {
            "type": "available",
            "tool_uses": {"call_w1": {"type": "unavailable", "reason": "unsupported"}},
        },
    }])
}

/// A codex-served streaming turn answers a `dangerous_tool_use` safeguard on
/// its terminal `message_delta`, so the client does not latch the session to
/// local classification.
#[tokio::test]
async fn codex_stream_answers_requested_safeguards_with_unavailable() {
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::sse_plain(CODEX_RESPONSES_SSE, 9));
    let proxy =
        Proxy::spawn_config(codex_config(&mock, vec![codex_account("cx", "at-codex")])).await;

    let client = reqwest::Client::new();
    let response = post_messages(&client, &proxy, &safeguarded_request(true, true)).await;
    assert_eq!(response.status(), 200);
    let body = String::from_utf8(response.bytes().await.expect("body").to_vec()).expect("utf8");
    let events = parse_anthropic_sse(&body);
    let delta = &events
        .iter()
        .find(|(t, _)| t == "message_delta")
        .unwrap_or_else(|| panic!("no message_delta in:\n{body}"))
        .1["delta"];
    assert_eq!(delta["stop_reason"], "tool_use");
    assert_eq!(
        delta["safeguard_results"],
        unavailable_call_w1(),
        "full body:\n{body}"
    );
}

/// Non-stream twin: the aggregate carries a top-level `safeguard_results`.
#[tokio::test]
async fn codex_aggregate_answers_requested_safeguards_with_unavailable() {
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::sse_plain(CODEX_RESPONSES_SSE, 16));
    let proxy =
        Proxy::spawn_config(codex_config(&mock, vec![codex_account("cx", "at-codex")])).await;

    let client = reqwest::Client::new();
    let response = post_messages(&client, &proxy, &safeguarded_request(false, true)).await;
    assert_eq!(response.status(), 200);
    let message: serde_json::Value = response.json().await.expect("json");
    assert_eq!(message["content"][1]["id"], "call_w1");
    assert_eq!(
        message["safeguard_results"],
        unavailable_call_w1(),
        "{message}"
    );
}

/// Without a safeguard in the request, neither leg grows the field.
#[tokio::test]
async fn codex_without_safeguards_emits_no_safeguard_results() {
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::sse_plain(CODEX_RESPONSES_SSE, 9));
    mock.push(ScriptedResponse::sse_plain(CODEX_RESPONSES_SSE, 16));
    let proxy =
        Proxy::spawn_config(codex_config(&mock, vec![codex_account("cx", "at-codex")])).await;

    let client = reqwest::Client::new();
    let response = post_messages(&client, &proxy, &safeguarded_request(true, false)).await;
    assert_eq!(response.status(), 200);
    let body = String::from_utf8(response.bytes().await.expect("body").to_vec()).expect("utf8");
    assert!(
        parse_anthropic_sse(&body)
            .iter()
            .any(|(t, _)| t == "message_delta"),
        "stream completed:\n{body}"
    );
    assert!(!body.contains("safeguard_results"), "full body:\n{body}");

    let response = post_messages(&client, &proxy, &safeguarded_request(false, false)).await;
    assert_eq!(response.status(), 200);
    let message: serde_json::Value = response.json().await.expect("json");
    assert_eq!(message["stop_reason"], "tool_use");
    assert!(message.get("safeguard_results").is_none(), "{message}");
}

#[path = "e2e/context.rs"]
mod context;

/// The codex twin of `client_context_window_suffix_is_stripped_before_upstream`:
/// a raw client (curl / an SDK) sends the `[1m]` context-window annotation
/// VERBATIM — Claude Code strips it client-side, nothing else does. Without the
/// provider-side strip, `gpt-5.6-terra[1m]` matches no resolution rule and
/// silently degrades to the configured pin (`gpt-5.6-sol`), i.e. the user gets
/// a different model than they asked for. This drives the full process-level
/// path, so it proves the strip is wired into the request translation, not just
/// the unit.
#[tokio::test]
async fn codex_client_context_suffix_is_stripped_and_keeps_the_requested_model() {
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::sse_plain(CODEX_RESPONSES_SSE, 16));
    let proxy =
        Proxy::spawn_config(codex_config(&mock, vec![codex_account("cx", "at-codex")])).await;

    let client = reqwest::Client::new();
    let response = post_messages(
        &client,
        &proxy,
        r#"{"model":"gpt-5.6-terra[1m]","messages":[{"role":"user","content":"hi"}]}"#,
    )
    .await;
    assert_eq!(response.status(), 200);
    let _ = response.bytes().await;

    let sent = mock
        .seen()
        .into_iter()
        .find(|r| r.path.contains("responses"))
        .expect("a codex /responses request was sent");
    let upstream: serde_json::Value = serde_json::from_slice(&sent.body).expect("upstream json");
    assert_eq!(
        upstream["model"], "gpt-5.6-terra",
        "the [1m] suffix is stripped and the REQUESTED model is honored \
         (not the pin, not the suffixed form)"
    );
}

/// C3: a codex 401 forces one token refresh (form-encoded grant against the
/// codex token endpoint) and the request retries with the fresh token.
#[tokio::test]
async fn codex_401_refreshes_once_and_retries() {
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::AuthRejected);
    mock.push(ScriptedResponse::sse_plain(CODEX_RESPONSES_SSE, 32));
    let mut config = codex_config(&mock, vec![codex_account("cx", "at-codex-stale")]);
    // Keep this 401 contract independent of the startup background sweep. The
    // refreshed mock token lasts 1h, less than the default 7h refresh-ahead window.
    config.scheduler.refresh_ahead_secs = 0;
    let proxy = Proxy::spawn_config(config).await;

    let client = reqwest::Client::new();
    let response = post_messages(
        &client,
        &proxy,
        r#"{"stream":true,"messages":[{"role":"user","content":"hi"}]}"#,
    )
    .await;
    assert_eq!(response.status(), 200);
    let body = String::from_utf8(response.bytes().await.expect("body").to_vec()).expect("utf8");
    assert!(
        body.contains("event: message_stop"),
        "stream completed:\n{body}"
    );

    assert_eq!(mock.token_hits(), 1, "exactly one refresh");
    let bearers = mock.seen_bearers();
    assert_eq!(
        bearers,
        vec![
            "Bearer at-codex-stale".to_string(),
            format!("Bearer {}", MockUpstream::REFRESHED_ACCESS_TOKEN),
        ],
        "401 → refresh → retry on the same codex account"
    );

    // Refreshed tokens persisted to the config file (read-merge-write).
    let mut persisted = false;
    for _ in 0..100 {
        let config = config::load_path(&proxy.config_path).expect("reload config");
        if let AccountCredential::Codex { access_token, .. } = &config.accounts[0].credential {
            if access_token == MockUpstream::REFRESHED_ACCESS_TOKEN {
                persisted = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(persisted, "refreshed codex tokens must land in the config");
}

/// C4: codex accounts answer `/v1/messages/count_tokens` locally with an
/// estimate (no upstream call) and refuse other endpoints with a clear 501.
#[tokio::test]
async fn codex_count_tokens_is_estimated_locally() {
    let mock = MockUpstream::spawn().await;
    let proxy =
        Proxy::spawn_config(codex_config(&mock, vec![codex_account("cx", "at-codex")])).await;

    let client = reqwest::Client::new();
    let response = client
        .post(proxy.url("/v1/messages/count_tokens"))
        .header("content-type", "application/json")
        .body(r#"{"model":"m","messages":[{"role":"user","content":"abcdefgh"}]}"#)
        .send()
        .await
        .expect("reachable");
    assert_eq!(response.status(), 200);
    let doc: serde_json::Value = response.json().await.expect("json");
    assert!(
        doc["input_tokens"].as_u64().unwrap_or(0) >= 1,
        "naive estimate present: {doc}"
    );
    assert!(
        mock.seen().is_empty(),
        "count_tokens must not reach the codex upstream"
    );
    assert_no_inference_quote(&accounting_row(&proxy).await);

    let response = client
        .get(proxy.url("/v1/unsupported"))
        .send()
        .await
        .expect("reachable");
    assert_eq!(
        response.status(),
        501,
        "non-messages endpoints are a clear 501"
    );
}

/// PROXY-17 / PROV-19: the legacy Codex Messages adapter accepts only its supported data routes. Any other
/// path (here `/v1/unsupported`) is refused locally with HTTP 501 and never reaches
/// the codex upstream. Focused regression anchor for the `path != "/v1/messages"`
/// branch (forward.rs), independent of the count_tokens path.
#[tokio::test]
async fn codex_non_messages_endpoint_is_501_without_upstream_call() {
    let mock = MockUpstream::spawn().await;
    let proxy =
        Proxy::spawn_config(codex_config(&mock, vec![codex_account("cx", "at-codex")])).await;

    let client = reqwest::Client::new();
    let response = client
        .get(proxy.url("/v1/unsupported"))
        .send()
        .await
        .expect("reachable");
    assert_eq!(
        response.status(),
        501,
        "a codex account serving a non-/v1/messages path returns 501"
    );
    let doc: serde_json::Value = response.json().await.expect("json error body");
    assert_eq!(doc["type"], "error");
    assert!(
        doc["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("/v1/messages")),
        "501 body names the only supported endpoint: {doc}"
    );
    assert!(
        mock.seen().is_empty(),
        "a refused endpoint must not reach the codex upstream"
    );
}

/// The 2026-06-12 live chatgpt.com capture, verbatim event sequence: a
/// reasoning item with encrypted_content and an EMPTY summary (no
/// reasoning_summary_text.delta), a message item tagged phase:"final_answer",
/// obfuscation fields on the text deltas, and the in_progress /
/// content_part.* / output_text.done bookkeeping events.
const CODEX_LIVE_SSE: &str = concat!(
    "event: response.created\n",
    r#"data: {"type":"response.created","response":{"id":"resp_live","object":"response","status":"in_progress","model":"gpt-5.5","output":[],"usage":null}}"#,
    "\n\n",
    "event: response.in_progress\n",
    r#"data: {"type":"response.in_progress","response":{"id":"resp_live","status":"in_progress"}}"#,
    "\n\n",
    "event: response.output_item.added\n",
    r#"data: {"type":"response.output_item.added","output_index":0,"item":{"id":"rs_live","type":"reasoning","encrypted_content":"gAAAAA-opaque","summary":[]}}"#,
    "\n\n",
    "event: response.output_item.done\n",
    r#"data: {"type":"response.output_item.done","output_index":0,"item":{"id":"rs_live","type":"reasoning","encrypted_content":"gAAAAA-opaque","summary":[]}}"#,
    "\n\n",
    "event: response.output_item.added\n",
    r#"data: {"type":"response.output_item.added","output_index":1,"item":{"id":"msg_live","type":"message","status":"in_progress","content":[],"phase":"final_answer","role":"assistant"}}"#,
    "\n\n",
    "event: response.content_part.added\n",
    r#"data: {"type":"response.content_part.added","content_index":0,"item_id":"msg_live","output_index":1,"part":{"type":"output_text","annotations":[],"logprobs":[],"text":""}}"#,
    "\n\n",
    "event: response.output_text.delta\n",
    r#"data: {"type":"response.output_text.delta","content_index":0,"delta":"O","item_id":"msg_live","logprobs":[],"obfuscation":"ydFpcUg7ZI1oyX","output_index":1}"#,
    "\n\n",
    "event: response.output_text.delta\n",
    r#"data: {"type":"response.output_text.delta","content_index":0,"delta":"K","item_id":"msg_live","logprobs":[],"obfuscation":"x91js","output_index":1}"#,
    "\n\n",
    "event: response.output_text.delta\n",
    r#"data: {"type":"response.output_text.delta","content_index":0,"delta":", ","item_id":"msg_live","logprobs":[],"obfuscation":"p2","output_index":1}"#,
    "\n\n",
    "event: response.output_text.delta\n",
    r#"data: {"type":"response.output_text.delta","content_index":0,"delta":"done","item_id":"msg_live","logprobs":[],"obfuscation":"qq8","output_index":1}"#,
    "\n\n",
    "event: response.output_text.done\n",
    r#"data: {"type":"response.output_text.done","content_index":0,"item_id":"msg_live","logprobs":[],"output_index":1,"text":"OK, done"}"#,
    "\n\n",
    "event: response.content_part.done\n",
    r#"data: {"type":"response.content_part.done","content_index":0,"item_id":"msg_live","output_index":1,"part":{"type":"output_text","annotations":[],"logprobs":[],"text":"OK, done"}}"#,
    "\n\n",
    "event: response.output_item.done\n",
    r#"data: {"type":"response.output_item.done","output_index":1,"item":{"id":"msg_live","type":"message","status":"completed","content":[{"type":"output_text","text":"OK, done"}],"phase":"final_answer","role":"assistant"}}"#,
    "\n\n",
    "event: response.completed\n",
    r#"data: {"type":"response.completed","response":{"id":"resp_live","status":"completed","usage":{"input_tokens":8,"input_tokens_details":{"cached_tokens":0},"output_tokens":5,"total_tokens":13}}}"#,
    "\n\n",
);

fn epoch_secs_in(secs: u64) -> u64 {
    (SystemTime::now() + Duration::from_secs(secs))
        .duration_since(UNIX_EPOCH)
        .expect("future timestamp")
        .as_secs()
}

/// Fetch the codex account entry from `/llmux/status`.
async fn status_account(proxy: &Proxy, name: &str) -> serde_json::Value {
    let doc: serde_json::Value = reqwest::Client::new()
        .get(proxy.url("/llmux/status"))
        .header("x-api-key", E2E_ADMIN_KEY)
        .send()
        .await
        .expect("status")
        .json()
        .await
        .expect("status json");
    doc["accounts"]
        .as_array()
        .expect("accounts")
        .iter()
        .find(|a| a["name"] == name)
        .cloned()
        .expect("account present in status")
}

/// C5 (regression, live smoke 2026-06-12): the real codex backend sends its
/// streaming 200 with NO content-type header — the proxy must still treat
/// the 2xx as SSE (stream:true is always sent upstream) and convert it,
/// never wrap it into a 502. The x-codex-* quota headers on the same
/// response must populate the account's 7d window in /llmux/status (the
/// 300-minute primary window is a short window and is ignored).
#[tokio::test]
async fn codex_200_without_content_type_streams_and_populates_quota_windows() {
    let mock = MockUpstream::spawn().await;
    let primary_reset = epoch_secs_in(275);
    let secondary_reset = epoch_secs_in(465_379);
    let primary_reset = primary_reset.to_string();
    let secondary_reset = secondary_reset.to_string();
    // Header values from the live capture (used-percent 0 / 2, plan pro).
    mock.push(ScriptedResponse::sse_codex(
        CODEX_LIVE_SSE,
        9,
        &[
            ("x-codex-primary-used-percent", "0"),
            ("x-codex-secondary-used-percent", "2"),
            ("x-codex-primary-window-minutes", "300"),
            ("x-codex-secondary-window-minutes", "10080"),
            ("x-codex-primary-reset-after-seconds", "275"),
            ("x-codex-secondary-reset-after-seconds", "465379"),
            ("x-codex-primary-reset-at", primary_reset.as_str()),
            ("x-codex-secondary-reset-at", secondary_reset.as_str()),
            ("x-codex-plan-type", "pro"),
            ("x-codex-active-limit", "premium"),
        ],
    ));
    let proxy =
        Proxy::spawn_config(codex_config(&mock, vec![codex_account("cx", "at-codex")])).await;

    let client = reqwest::Client::new();
    let response = post_messages(
        &client,
        &proxy,
        r#"{"model":"claude-sonnet-4-6","max_tokens":50,"stream":true,"messages":[{"role":"user","content":"Say OK"}]}"#,
    )
    .await;
    assert_eq!(
        response.status(),
        200,
        "no content-type must not become 502"
    );
    let body = String::from_utf8(response.bytes().await.expect("body").to_vec()).expect("utf8");
    let events = parse_anthropic_sse(&body);
    let types: Vec<&str> = events.iter().map(|(t, _)| t.as_str()).collect();
    assert_eq!(
        types,
        vec![
            "message_start",
            "content_block_start",
            "content_block_delta",
            "content_block_delta",
            "content_block_delta",
            "content_block_delta",
            "content_block_stop",
            "message_delta",
            "message_stop",
        ],
        "full body:\n{body}"
    );
    assert_eq!(events[2].1["delta"]["text"], "O");
    assert_eq!(events[5].1["delta"]["text"], "done");
    assert_eq!(events[7].1["delta"]["stop_reason"], "end_turn");

    // The x-codex-* headers were recorded as the account's windows.
    let account = status_account(&proxy, "cx").await;
    assert_eq!(account["type"], "codex");
    assert!(
        account.get("five_hour").is_none(),
        "no 5h window on the wire: {account}"
    );
    let seven = &account["seven_day"];
    assert!((seven["utilization"].as_f64().expect("7d util") - 0.02).abs() < 1e-9);
    let seven_resets_in = seven["resets_in_secs"].as_u64().expect("7d reset");
    assert!(
        (465_300..=465_379).contains(&seven_resets_in),
        "7d resets_in ~465379s, got {seven_resets_in}"
    );
    assert!(
        account["blocked"].is_null(),
        "0%/2% with old header observations must not block (codex is exempt \
         from the staleness gate): {account}"
    );
}

/// C6: x-codex quota headers feed the real eligibility gates — a secondary
/// (7d) window over the 99% ceiling shows up as a concrete blocking reason
/// for the codex account in /llmux/status.
#[tokio::test]
async fn codex_quota_headers_drive_eligibility_gate_and_blocking_reason() {
    let mock = MockUpstream::spawn().await;
    let primary_reset = epoch_secs_in(275).to_string();
    let secondary_reset = epoch_secs_in(465_379).to_string();
    mock.push(ScriptedResponse::sse_codex(
        CODEX_LIVE_SSE,
        16,
        &[
            ("x-codex-primary-used-percent", "37"),
            ("x-codex-primary-window-minutes", "300"),
            ("x-codex-primary-reset-at", primary_reset.as_str()),
            ("x-codex-secondary-used-percent", "99.5"),
            ("x-codex-secondary-window-minutes", "10080"),
            ("x-codex-secondary-reset-at", secondary_reset.as_str()),
        ],
    ));
    let proxy =
        Proxy::spawn_config(codex_config(&mock, vec![codex_account("cx", "at-codex")])).await;

    let client = reqwest::Client::new();
    let response = post_messages(
        &client,
        &proxy,
        r#"{"stream":true,"messages":[{"role":"user","content":"hi"}]}"#,
    )
    .await;
    assert_eq!(response.status(), 200);
    let _ = response.bytes().await.expect("drain stream");

    let account = status_account(&proxy, "cx").await;
    assert!((account["seven_day"]["utilization"].as_f64().expect("7d") - 0.995).abs() < 1e-9);
    let blocked = account["blocked"].as_str().expect("blocked reason");
    assert!(
        blocked.contains("7d") && blocked.contains("99"),
        "real gate reason surfaced, got {blocked:?}"
    );
}

/// C7: a codex 2xx whose body is NOT SSE (plain JSON document) must end as
/// a clean Anthropic error event on the stream — not a hang, not garbage.
#[tokio::test]
async fn codex_json_200_body_terminates_with_clean_error_event() {
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::Ok {
        body: r#"{"detail":"not an event stream"}"#.to_string(),
        seven_day: None,
    });
    let proxy =
        Proxy::spawn_config(codex_config(&mock, vec![codex_account("cx", "at-codex")])).await;

    let client = reqwest::Client::new();
    let body = tokio::time::timeout(Duration::from_secs(10), async {
        let response = post_messages(
            &client,
            &proxy,
            r#"{"stream":true,"messages":[{"role":"user","content":"hi"}]}"#,
        )
        .await;
        assert_eq!(response.status(), 200, "stream already committed as 200");
        String::from_utf8(response.bytes().await.expect("body").to_vec()).expect("utf8")
    })
    .await
    .expect("must not hang");
    let events = parse_anthropic_sse(&body);
    assert_eq!(events.len(), 1, "exactly one terminal event:\n{body}");
    assert_eq!(events[0].0, "error");
    assert_eq!(events[0].1["error"]["type"], "api_error");
}

// ---------------------------------------------------------------------------
// 9c. Dashboard endpoint: the attach-mode document contract
// ---------------------------------------------------------------------------

/// Fetch `GET /llmux/dashboard` as JSON (optionally with the proxy key).
async fn get_dashboard(proxy: &Proxy, api_key: Option<&str>) -> reqwest::Response {
    let mut request = reqwest::Client::new().get(proxy.url("/llmux/dashboard"));
    if let Some(key) = api_key {
        request = request.header("x-api-key", key);
    }
    request.send().await.expect("dashboard reachable")
}

/// An attached TUI names the document it holds and gets only what changed;
/// anyone else keeps getting the whole document as JSON.
#[tokio::test]
async fn an_attached_tui_gets_only_what_changed() {
    use llmux::dashboard_wire::{Held, BASE_HEADER, CONTENT_TYPE};
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn(&mock.base_url(), vec![oauth_account("a", "at-a")]).await;
    let client = reqwest::Client::new();
    let mut held = Held::default();
    for poll in 0..3 {
        let response = client
            .get(proxy.url("/llmux/dashboard"))
            .header("x-api-key", E2E_ADMIN_KEY)
            .header(BASE_HEADER, held.ask())
            .send()
            .await
            .expect("dashboard reachable");
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()["content-type"], CONTENT_TYPE);
        let body = response.bytes().await.expect("body");
        let doc = held.unpack(&body).expect("unpack");
        if poll > 0 {
            assert!(
                body.len() * 4 < doc.len(),
                "{} of {}",
                body.len(),
                doc.len()
            );
        }
        let doc: serde_json::Value = serde_json::from_slice(doc).expect("json");
        assert_eq!(doc["upstream"], mock.base_url());
        assert_eq!(doc["accounts"][0]["name"], "a");
    }

    // Without the key the answer is refused as before, whatever it asks for.
    let refused = client
        .get(proxy.url("/llmux/dashboard"))
        .header(BASE_HEADER, "none")
        .send()
        .await
        .expect("reachable");
    assert!(refused.status().is_client_error(), "{}", refused.status());

    let plain = get_dashboard(&proxy, Some(E2E_ADMIN_KEY)).await;
    assert_eq!(plain.headers()["content-type"], "application/json");
}

/// A client that still presents a key's pre-rotation secret from loopback
/// meters as that key — not as `local` — and the key row says so; the new
/// secret meters as the key too. (The rotated user's history went empty.)
#[tokio::test]
async fn rotated_out_secret_from_loopback_meters_to_its_key() {
    let mock = MockUpstream::spawn().await;
    for _ in 0..2 {
        mock.push(ScriptedResponse::ok(
            r#"{"id":"m","type":"message","usage":{"input_tokens":3,"output_tokens":2}}"#,
        ));
    }
    let proxy = Proxy::spawn(&mock.base_url(), vec![oauth_account("a", "at-a")]).await;
    let client = reqwest::Client::new();
    let admin = |path: &str, body: serde_json::Value| {
        client
            .post(proxy.url(path))
            .header("x-api-key", E2E_ADMIN_KEY)
            .json(&body)
            .send()
    };
    let issued: serde_json::Value = admin("/llmux/keys/new", serde_json::json!({ "name": "pc-a" }))
        .await
        .expect("issue")
        .json()
        .await
        .expect("issue json");
    let id = issued["id"].as_str().expect("id").to_string();
    let old = issued["key"].as_str().expect("secret").to_string();
    let rotated: serde_json::Value = admin("/llmux/keys/rotate", serde_json::json!({ "id": id }))
        .await
        .expect("rotate")
        .json()
        .await
        .expect("rotate json");
    let new = rotated["key"]["key"]
        .as_str()
        .expect("new secret")
        .to_string();
    for key in [&new, &old] {
        let response = client
            .post(proxy.url("/v1/messages"))
            .header("content-type", "application/json")
            .header("x-api-key", key)
            .header("anthropic-version", "2023-06-01")
            .body(r#"{"model":"claude-opus-5-5","max_tokens":8,"messages":[{"role":"user","content":"hi"}]}"#)
            .send()
            .await
            .expect("proxy reachable");
        assert_eq!(response.status(), 200);
        response.bytes().await.expect("body");
    }
    let mut doc = serde_json::Value::Null;
    for _ in 0..200 {
        doc = get_dashboard(&proxy, Some(E2E_ADMIN_KEY))
            .await
            .json()
            .await
            .expect("dashboard json");
        if doc["totals"]["requests"] == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let tenants: Vec<&str> = doc["activity"]["completed"]
        .as_array()
        .expect("completed rows")
        .iter()
        .filter(|r| r["kind"] == "request")
        .filter_map(|r| r["tenant"].as_str())
        .collect();
    assert_eq!(tenants, vec![id.as_str(), id.as_str()], "{doc}");
    let usage = doc["tenant_usage"]
        .as_array()
        .and_then(|rows| rows.iter().find(|t| t["tenant"] == id.as_str()).cloned())
        .unwrap_or_else(|| panic!("no tenant_usage row for {id} in {doc}"));
    assert_eq!(usage["requests"], 2, "{usage}");
    let row = doc["client_keys"]
        .as_array()
        .and_then(|rows| rows.iter().find(|k| k["id"] == id.as_str()).cloned())
        .unwrap_or_else(|| panic!("no key row for {id} in {doc}"));
    assert_eq!(row["retired_secret"]["requests"], 1, "{row}");
}

/// Where a rotated-out secret cannot be attributed it is refused with the
/// "rotated" 401, even from loopback: on the OpenAI ingress (which refuses any
/// unknown explicit key) and on the control plane (an old ADMIN secret gets the
/// 401, not the generic 403, and is counted on the key row).
#[tokio::test]
async fn rotated_out_secret_is_refused_on_openai_ingress_and_control_plane() {
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn(&mock.base_url(), vec![oauth_account("a", "at-a")]).await;
    let client = reqwest::Client::new();
    let admin = |path: &str, body: serde_json::Value| {
        client
            .post(proxy.url(path))
            .header("x-api-key", E2E_ADMIN_KEY)
            .json(&body)
            .send()
    };
    let issued: serde_json::Value = admin(
        "/llmux/keys/new",
        serde_json::json!({ "name": "ops", "kind": "admin" }),
    )
    .await
    .expect("issue")
    .json()
    .await
    .expect("issue json");
    let id = issued["id"].as_str().expect("id").to_string();
    let old = issued["key"].as_str().expect("secret").to_string();
    let status = admin("/llmux/keys/rotate", serde_json::json!({ "id": id }))
        .await
        .expect("rotate")
        .status();
    assert_eq!(status, 200);

    let responses = client
        .post(proxy.url("/v1/responses"))
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {old}"))
        .body(r#"{"model":"gpt-5.6-sol","input":"hi"}"#)
        .send()
        .await
        .expect("proxy reachable");
    assert_eq!(responses.status(), 401);
    let body = responses.text().await.expect("body");
    assert!(body.contains("rotated"), "{body}");

    let control = client
        .get(proxy.url("/llmux/keys"))
        .header("x-api-key", &old)
        .send()
        .await
        .expect("proxy reachable");
    assert_eq!(control.status(), 401, "an old admin secret is not an admin");
    let body = control.text().await.expect("body");
    assert!(body.contains("rotated"), "{body}");

    let doc: serde_json::Value = get_dashboard(&proxy, Some(E2E_ADMIN_KEY))
        .await
        .json()
        .await
        .expect("dashboard json");
    let row = doc["client_keys"]
        .as_array()
        .and_then(|rows| rows.iter().find(|k| k["id"] == id.as_str()).cloned())
        .unwrap_or_else(|| panic!("no key row for {id} in {doc}"));
    assert_eq!(
        row["retired_secret"]["requests"], 1,
        "the control-plane attempt is counted, the refused OpenAI one is not: {row}"
    );
}

/// #278: an Anthropic advisor sub-inference (`usage.iterations`, type
/// `advisor_message`) is not in the top-level usage. It is booked under the
/// advisor's own model on both relays (stream and JSON) without counting as
/// a request, and the executor's row keeps exactly the top-level numbers.
#[tokio::test]
async fn advisor_iterations_are_booked_under_the_advisor_model() {
    const SSE: &str = concat!(
        "event: message_start\n",
        r#"data: {"type":"message_start","message":{"id":"m1","model":"claude-opus-5-5","usage":{"input_tokens":412,"output_tokens":1}}}"#,
        "\n\n",
        "event: message_delta\n",
        r#"data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"input_tokens":1760,"cache_read_input_tokens":412,"cache_creation_input_tokens":0,"output_tokens":531,"iterations":[{"type":"message","input_tokens":412,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"output_tokens":89},{"type":"advisor_message","model":"claude-fable-5-1","input_tokens":823,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"output_tokens":1612},{"type":"message","input_tokens":1348,"cache_read_input_tokens":412,"cache_creation_input_tokens":0,"output_tokens":442}]}}"#,
        "\n\n",
        "event: message_stop\n",
        r#"data: {"type":"message_stop"}"#,
        "\n\n",
    );
    const JSON: &str = r#"{"id":"m2","type":"message","usage":{"input_tokens":10,"output_tokens":5,"iterations":[{"type":"message","input_tokens":10,"output_tokens":5},{"type":"advisor_message","model":"claude-fable-5-1","input_tokens":100,"output_tokens":20}]}}"#;
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::sse_plain(SSE, 64));
    mock.push(ScriptedResponse::ok(JSON));
    let proxy = Proxy::spawn(&mock.base_url(), vec![oauth_account("a", "at-a")]).await;
    let client = reqwest::Client::new();
    for stream in [true, false] {
        let body = format!(
            r#"{{"model":"claude-opus-5-5","max_tokens":64,"stream":{stream},"messages":[{{"role":"user","content":"hi"}}]}}"#
        );
        let response = post_messages(&client, &proxy, &body).await;
        assert_eq!(response.status(), 200);
        response.bytes().await.unwrap();
    }
    let mut doc = serde_json::Value::Null;
    for _ in 0..200 {
        doc = get_dashboard(&proxy, Some(E2E_ADMIN_KEY))
            .await
            .json()
            .await
            .expect("dashboard json");
        if doc["totals"]["requests"] == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let row = |model: &str| {
        doc["model_usage"]
            .as_array()
            .and_then(|rows| {
                rows.iter()
                    .find(|r| r["group"] == "claude" && r["model"] == model)
                    .cloned()
            })
            .unwrap_or_else(|| panic!("no {model} row in {doc}"))
    };
    let opus = row("claude-opus-5-5");
    assert_eq!(opus["requests"], 2, "{opus}");
    assert_eq!(opus["tokens_in"], 1770, "top-level only: {opus}");
    assert_eq!(opus["tokens_out"], 536, "{opus}");
    let fable = row("claude-fable-5-1");
    assert_eq!(
        fable["requests"], 0,
        "a sub-usage is not a request: {fable}"
    );
    assert_eq!(fable["tokens_in"], 923, "{fable}");
    assert_eq!(fable["tokens_out"], 1632, "{fable}");
    assert!(
        fable["cost_usd"].as_f64().unwrap_or(0.0) > 0.0,
        "priced at the advisor's rates: {fable}"
    );
    assert_eq!(doc["totals"]["requests"], 2);
    // `/llmux/status` per-account lifetime tokens count the advisor too
    // (executor 1760 + 10 in / 531 + 5 out, advisor 823 + 100 / 1612 + 20).
    let totals = proxy_totals(&proxy, &AccountId("a".into())).await;
    assert_eq!(totals.requests, 2);
    assert_eq!(totals.input_tokens, 1770 + 923);
    assert_eq!(totals.output_tokens, 536 + 1632);
}

/// #278: a turn a FALLBACK model served is booked under that model (the
/// top-level `model` / `fallback_message` entry), on both relays, and a
/// declined attempt Anthropic does not bill (category `cyber`, no output)
/// adds nothing; the requested model gets no row.
#[tokio::test]
async fn fallback_served_turns_are_booked_under_the_serving_model() {
    const SSE: &str = concat!(
        "event: message_start\n",
        r#"data: {"type":"message_start","message":{"id":"m1","model":"claude-opus-4-8","usage":{"input_tokens":412,"output_tokens":1}}}"#,
        "\n\n",
        "event: content_block_start\n",
        r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"fallback","from":{"model":"claude-fable-5"},"to":{"model":"claude-opus-4-8"},"trigger":{"type":"refusal","category":"cyber"}}}"#,
        "\n\n",
        "event: content_block_stop\n",
        r#"data: {"type":"content_block_stop","index":0}"#,
        "\n\n",
        "event: message_delta\n",
        r#"data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"input_tokens":412,"output_tokens":264,"iterations":[{"type":"message","model":"claude-fable-5","input_tokens":535,"output_tokens":0},{"type":"fallback_message","model":"claude-opus-4-8","input_tokens":412,"output_tokens":264}]}}"#,
        "\n\n",
        "event: message_stop\n",
        r#"data: {"type":"message_stop"}"#,
        "\n\n",
    );
    const JSON: &str = r#"{"id":"m2","type":"message","model":"claude-opus-4-8","content":[{"type":"fallback","from":{"model":"claude-fable-5"},"to":{"model":"claude-opus-4-8"},"trigger":{"type":"refusal","category":"cyber"}},{"type":"text","text":"Hi"}],"usage":{"input_tokens":10,"output_tokens":5,"iterations":[{"type":"message","model":"claude-fable-5","input_tokens":12,"output_tokens":0},{"type":"fallback_message","model":"claude-opus-4-8","input_tokens":10,"output_tokens":5}]}}"#;
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::sse_plain(SSE, 64));
    mock.push(ScriptedResponse::ok(JSON));
    let proxy = Proxy::spawn(&mock.base_url(), vec![oauth_account("a", "at-a")]).await;
    let client = reqwest::Client::new();
    for stream in [true, false] {
        let body = format!(
            r#"{{"model":"claude-fable-5","max_tokens":64,"stream":{stream},"messages":[{{"role":"user","content":"hi"}}]}}"#
        );
        let response = post_messages(&client, &proxy, &body).await;
        assert_eq!(response.status(), 200);
        response.bytes().await.unwrap();
    }
    let mut doc = serde_json::Value::Null;
    for _ in 0..200 {
        doc = get_dashboard(&proxy, Some(E2E_ADMIN_KEY))
            .await
            .json()
            .await
            .expect("dashboard json");
        if doc["totals"]["requests"] == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let rows: Vec<serde_json::Value> = doc["model_usage"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|r| r["group"] == "claude")
        .collect();
    assert_eq!(rows.len(), 1, "only the serving model has a row: {rows:?}");
    assert_eq!(rows[0]["model"], "claude-opus-4-8");
    assert_eq!(rows[0]["requests"], 2);
    assert_eq!(rows[0]["tokens_in"], 422);
    assert_eq!(rows[0]["tokens_out"], 269);
}

/// A driven request is captured to raw-io (bodies + headers with credential
/// values redacted) and `GET /llmux/raw-io?id=&at_ms=` serves it back — the
/// raw request/response viewer's data path (TUI UI-7), proven end to end:
/// forward capture → jsonl → backwards lookup → endpoint.
#[tokio::test]
async fn raw_io_endpoint_serves_the_captured_exchange() {
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::ok_with(
        r#"{"id":"msg_raw","type":"message","usage":{"input_tokens":3,"output_tokens":2}}"#,
        (0.20, 12 * 3_600),
    ));
    let proxy = Proxy::spawn(&mock.base_url(), vec![oauth_account("a", "at-a")]).await;

    let client = reqwest::Client::new();
    let response = post_messages(&client, &proxy, r#"{"model":"claude-opus-4-8"}"#).await;
    assert_eq!(response.status(), 200);

    // Read the completed entry's (id, at_ms) — the raw-io correlation pair the
    // TUI clicks with — off the dashboard document.
    let mut id = 0u64;
    let mut at_ms = 0u64;
    for _ in 0..100 {
        let doc: serde_json::Value = get_dashboard(&proxy, Some(E2E_ADMIN_KEY))
            .await
            .json()
            .await
            .expect("dashboard json");
        if let Some(entry) = doc["activity"]["completed"]
            .as_array()
            .and_then(|c| c.iter().find(|e| e["kind"] == "request"))
        {
            id = entry["id"]
                .as_u64()
                .expect("completed entries carry the id");
            at_ms = entry["at_ms"].as_u64().expect("at_ms");
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(id > 0, "the completed doc entry carries a live activity id");

    // The endpoint returns the captured exchange for that (id, at_ms) pair.
    let raw: serde_json::Value = client
        .get(proxy.url(&format!("/llmux/raw-io?id={id}&at_ms={at_ms}")))
        .header("x-api-key", E2E_ADMIN_KEY)
        .send()
        .await
        .expect("raw-io reachable")
        .error_for_status()
        .expect("raw-io 200")
        .json()
        .await
        .expect("raw-io json");
    assert_eq!(raw["id"].as_u64(), Some(id));
    assert!(
        raw["request_body"]
            .as_str()
            .expect("request body")
            .contains("claude-opus-4-8"),
        "verbatim request body served: {raw}"
    );
    assert!(
        raw["response_body"]
            .as_str()
            .expect("response body")
            .contains("msg_raw"),
        "response body as delivered to the client: {raw}"
    );
    // Request headers captured in wire order; the client credential value is
    // REDACTED while its name stays visible.
    let req_headers = raw["request_headers"].as_array().expect("request headers");
    let header = |n: &str| {
        req_headers
            .iter()
            .find(|p| p[0] == n)
            .map(|p| p[1].as_str().unwrap().to_string())
    };
    assert_eq!(header("content-type").as_deref(), Some("application/json"));
    assert_eq!(header("anthropic-version").as_deref(), Some("2023-06-01"));
    assert_eq!(header("x-api-key").as_deref(), Some("•••redacted"));
    assert!(
        raw["response_headers"].as_array().is_some(),
        "response headers captured: {raw}"
    );
    // The claude passthrough is byte-identity — no separate upstream half
    // (the raw viewer's 2-payload case, UI-8).
    assert!(
        raw["upstream"].is_null(),
        "passthrough records carry no upstream half: {raw}"
    );

    // An unknown id (or an id from another daemon run's window) is a 404.
    let miss = client
        .get(proxy.url(&format!("/llmux/raw-io?id=777777&at_ms={at_ms}")))
        .header("x-api-key", E2E_ADMIN_KEY)
        .send()
        .await
        .expect("raw-io reachable");
    assert_eq!(miss.status(), 404);
}

/// A TRANSLATED (codex) exchange captures all four payload legs (UI-8): the
/// client request, the REWRITTEN Responses-API request llmux sent upstream,
/// the verbatim upstream reply BEFORE transformation, and the Anthropic-SSE
/// response delivered to the client — with upstream credentials redacted.
#[tokio::test]
async fn raw_io_translated_exchange_captures_the_upstream_half() {
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::sse_plain(CODEX_RESPONSES_SSE, 64));
    let proxy =
        Proxy::spawn_config(codex_config(&mock, vec![codex_account("cx", "at-codex")])).await;

    let client = reqwest::Client::new();
    let response = post_messages(
        &client,
        &proxy,
        r#"{"model":"claude-sonnet-4-5","stream":true,"messages":[{"role":"user","content":"hi"}]}"#,
    )
    .await;
    assert_eq!(response.status(), 200);
    // Drain the client stream so the relay finishes and flushes the record.
    let body = String::from_utf8(response.bytes().await.expect("body").to_vec()).expect("utf8");
    assert!(body.contains("message_start"), "anthropic SSE out:\n{body}");

    let mut id = 0u64;
    let mut at_ms = 0u64;
    for _ in 0..100 {
        let doc: serde_json::Value = get_dashboard(&proxy, Some(E2E_ADMIN_KEY))
            .await
            .json()
            .await
            .expect("dashboard json");
        if let Some(entry) = doc["activity"]["completed"]
            .as_array()
            .and_then(|c| c.iter().find(|e| e["kind"] == "request"))
        {
            id = entry["id"].as_u64().expect("id");
            at_ms = entry["at_ms"].as_u64().expect("at_ms");
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(id > 0, "completed entry landed on the dashboard");

    // The record may flush a beat after the activity event — poll briefly.
    let mut raw = serde_json::Value::Null;
    for _ in 0..100 {
        let response = client
            .get(proxy.url(&format!("/llmux/raw-io?id={id}&at_ms={at_ms}")))
            .header("x-api-key", E2E_ADMIN_KEY)
            .send()
            .await
            .expect("raw-io reachable");
        if response.status().is_success() {
            raw = response.json().await.expect("raw-io json");
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let upstream = &raw["upstream"];
    assert!(
        upstream.is_object(),
        "translated exchange carries the upstream half: {raw}"
    );
    assert!(
        upstream["url"]
            .as_str()
            .expect("upstream url")
            .contains("/responses"),
        "rewritten target URL: {upstream}"
    );
    assert!(
        upstream["request_body"]
            .as_str()
            .expect("upstream request body")
            .contains("\"input\""),
        "the REWRITTEN Responses-API body, not the client's: {upstream}"
    );
    assert!(
        upstream["response_body"]
            .as_str()
            .expect("upstream response body")
            .contains("response.completed"),
        "verbatim pre-transform upstream reply: {upstream}"
    );
    let up_req_headers = upstream["request_headers"]
        .as_array()
        .expect("upstream request headers");
    let auth = up_req_headers
        .iter()
        .find(|p| p[0] == "authorization")
        .map(|p| p[1].as_str().unwrap().to_string());
    assert_eq!(
        auth.as_deref(),
        Some("•••redacted"),
        "upstream bearer never lands on disk: {upstream}"
    );
    // Client legs keep their own shapes: verbatim inbound body, synthesized
    // outbound headers (the transform relay writes its own SSE response).
    assert!(raw["request_body"]
        .as_str()
        .expect("client request body")
        .contains("claude-sonnet-4-5"));
    assert!(raw["response_body"]
        .as_str()
        .expect("client response body")
        .contains("message_start"));
    let res_headers = raw["response_headers"]
        .as_array()
        .expect("client response headers");
    assert!(
        res_headers
            .iter()
            .any(|p| p[0] == "content-type" && p[1] == "text/event-stream"),
        "client response headers are the synthesized SSE ones: {raw}"
    );
}

/// A translated (codex) 4xx: the raw record's CLIENT `Response` leg must hold
/// the Anthropic-shaped error llmux SYNTHESIZED for the client — not the
/// provider's verbatim body, which belongs only in the upstream half (UI-8
/// fidelity fix: the 4-leg trace must not duplicate the provider error into
/// the client leg).
#[tokio::test]
async fn raw_io_translated_4xx_client_leg_is_the_synthesized_error() {
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::ClientError {
        status: 400,
        body: r#"{"error":{"type":"invalid_request","message":"provider-side detail 0xDEADBEEF"}}"#
            .to_string(),
    });
    let proxy =
        Proxy::spawn_config(codex_config(&mock, vec![codex_account("cx", "at-codex")])).await;

    let client = reqwest::Client::new();
    let response = post_messages(
        &client,
        &proxy,
        r#"{"model":"claude-sonnet-4-5","messages":[{"role":"user","content":"hi"}]}"#,
    )
    .await;
    assert_eq!(response.status(), 400, "client sees the wrapped 4xx");
    let client_body = String::from_utf8(response.bytes().await.unwrap().to_vec()).unwrap();

    let mut id = 0u64;
    let mut at_ms = 0u64;
    for _ in 0..100 {
        let doc: serde_json::Value = get_dashboard(&proxy, Some(E2E_ADMIN_KEY))
            .await
            .json()
            .await
            .unwrap();
        if let Some(entry) = doc["activity"]["completed"]
            .as_array()
            .and_then(|c| c.iter().find(|e| e["kind"] == "request"))
        {
            id = entry["id"].as_u64().unwrap();
            at_ms = entry["at_ms"].as_u64().unwrap();
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(id > 0);

    let mut raw = serde_json::Value::Null;
    for _ in 0..100 {
        let r = client
            .get(proxy.url(&format!("/llmux/raw-io?id={id}&at_ms={at_ms}")))
            .header("x-api-key", E2E_ADMIN_KEY)
            .send()
            .await
            .unwrap();
        if r.status().is_success() {
            raw = r.json().await.unwrap();
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // Client leg == what the client received (the synthesized wrapper),
    // NOT the provider's raw body.
    assert_eq!(
        raw["response_body"].as_str().unwrap(),
        client_body,
        "client Response leg mirrors the delivered wrapper: {raw}"
    );
    // The client leg is the WRAPPED Anthropic error llmux synthesized
    // (`type: error` + `invalid_request_error`), not the provider's bare
    // shape. llmux does surface the provider detail inside the wrapper's
    // message — that's what the client genuinely received.
    let client_leg: serde_json::Value =
        serde_json::from_str(raw["response_body"].as_str().unwrap()).unwrap();
    assert_eq!(
        client_leg["type"], "error",
        "synthesized Anthropic error shape"
    );
    assert_eq!(client_leg["error"]["type"], "invalid_request_error");
    // The upstream leg is the provider's BARE body (its own error shape),
    // distinct from the client wrapper — the 4 legs are not duplicates.
    let up = &raw["upstream"];
    let up_body: serde_json::Value =
        serde_json::from_str(up["response_body"].as_str().unwrap()).unwrap();
    assert_eq!(
        up_body["error"]["type"], "invalid_request",
        "upstream leg keeps the provider's own error shape: {up}"
    );
    assert!(
        up["response_body"].as_str().unwrap().contains("0xDEADBEEF"),
        "provider detail present in the upstream leg: {up}"
    );
    assert_ne!(
        raw["response_body"].as_str().unwrap(),
        up["response_body"].as_str().unwrap(),
        "client and upstream legs are distinct payloads, not a duplicate"
    );
}

/// The dashboard endpoint serves a status superset: accounts in selection
/// order, the meta fields (version/pid/port/uptime/upstream/config_path),
/// the activity tail (a driven request shows up as completed), the scheduler
/// + poller + totals panes, and the log tail field. The document round-trips
/// into the `DashboardView` the attach client renders from.
#[tokio::test]
async fn dashboard_endpoint_serves_the_attach_document() {
    let mock = MockUpstream::spawn().await;
    // b's 7d window resets sooner → b ranks first; a follows. Selection
    // order in the document must mirror that (current first, then by rank).
    mock.set_usage("at-a", (0.50, 48 * 3_600));
    mock.set_usage("at-b", (0.50, 12 * 3_600));
    mock.push(ScriptedResponse::ok_with(
        r#"{"id":"msg_d","type":"message","usage":{"input_tokens":11,"output_tokens":4}}"#,
        (0.20, 12 * 3_600),
    ));
    let proxy = Proxy::spawn(
        &mock.base_url(),
        vec![oauth_account("a", "at-a"), oauth_account("b", "at-b")],
    )
    .await;
    assert_eq!(
        proxy.shared_current(),
        Some(AccountId("b".into())),
        "initial selection ranks by soonest 7d reset"
    );

    // Drive one request so the activity ring + totals are non-empty.
    let client = reqwest::Client::new();
    let response = post_messages(&client, &proxy, "{}").await;
    assert_eq!(response.status(), 200);

    // Poll the dashboard until the completed request lands (the fold task is
    // async — the event is emitted on the request path and folded slightly
    // later).
    let mut doc = serde_json::Value::Null;
    for _ in 0..100 {
        let response = get_dashboard(&proxy, Some(E2E_ADMIN_KEY)).await;
        assert_eq!(response.status(), 200);
        assert_eq!(
            response
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok()),
            Some("application/json")
        );
        doc = response.json().await.expect("dashboard json");
        let completed = doc["activity"]["completed"].as_array();
        if completed.is_some_and(|c| !c.is_empty()) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Meta fields (status superset).
    assert!(doc["version"]
        .as_str()
        .expect("version")
        .starts_with("llmux "));
    assert!(doc["pid"].as_u64().expect("pid") > 0);
    assert!(doc["port"].as_u64().expect("port") > 0);
    assert!(doc["uptime_secs"].is_u64());
    assert_eq!(doc["upstream"], mock.base_url());
    assert!(
        doc["config_path"].as_str().is_some(),
        "config_path present: {doc}"
    );
    assert_eq!(doc["current"], "b");
    assert!(doc["select_params"]["seven_day_max"].is_number());
    assert!(
        doc["select_params"].get("five_hour_max").is_none(),
        "no 5h ceiling on the wire: {}",
        doc["select_params"]
    );
    assert!(doc["evaluate_tick_secs"].is_u64());

    // Accounts in selection order (current → rank), status-compatible keys.
    let accounts = doc["accounts"].as_array().expect("accounts array");
    let names: Vec<&str> = accounts
        .iter()
        .map(|a| a["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["b", "a"], "selection order: current b, then a");
    assert_eq!(accounts[0]["order"], 1);
    assert_eq!(accounts[0]["status"], "active");
    assert_eq!(accounts[0]["type"], "oauth");
    assert!(accounts[0]["seven_day"]["resets_in_secs"].is_u64());
    assert!(
        accounts.iter().all(|a| a.get("five_hour").is_none()),
        "no 5h window on the wire: {doc}"
    );
    assert!(accounts[0]["session"]["requests"].is_u64());

    // Scheduler / poller / totals panes.
    assert!(doc["scheduler"].is_object());
    assert!(doc["poller"].is_array(), "poller array present: {doc}");
    assert_eq!(doc["totals"]["requests"].as_u64().expect("total req"), 1);
    assert_eq!(doc["totals"]["ok"].as_u64().expect("ok"), 1);
    assert_eq!(doc["totals"]["tokens_in"].as_u64().expect("tok in"), 11);
    assert_eq!(doc["totals"]["tokens_out"].as_u64().expect("tok out"), 4);

    // Activity tail: the driven request is present as a completed request.
    let completed = doc["activity"]["completed"].as_array().expect("completed");
    assert!(
        completed
            .iter()
            .any(|e| e["kind"] == "request" && e["status"] == 200),
        "driven request in the activity tail: {doc}"
    );
    assert!(doc["activity"]["in_flight"].is_array());

    // Log tail field present (oldest→newest array; headless serve has no
    // tracing bridge feeding it, so it may be empty — the shape is the
    // contract, content is unit-tested in dashboard.rs).
    assert!(doc["logs"].is_array(), "log tail present: {doc}");

    // The whole document parses back into the typed `DashboardDoc` the attach
    // client deserializes (and then turns into a `DashboardView` — that
    // conversion is unit-tested in `tui::view`). Selection order and the
    // window reconstruction fields survive the round-trip.
    let parsed: llmux::dashboard::DashboardDoc =
        serde_json::from_value(doc.clone()).expect("doc parses as DashboardDoc");
    assert_eq!(parsed.current.as_deref(), Some("b"));
    let parsed_names: Vec<&str> = parsed.accounts.iter().map(|a| a.name.as_str()).collect();
    assert_eq!(parsed_names, vec!["b", "a"]);
    assert!(
        parsed.accounts[0].seven_day.is_some(),
        "window reconstruction fields present after round-trip"
    );
}

// ---------------------------------------------------------------------------
// 9d. Switch endpoint: manual account switch over HTTP
// ---------------------------------------------------------------------------

/// `POST /llmux/switch` switches the current account (the server-side of
/// the dashboard's `s`-key), and is gated by the SAME middleware as
/// `/llmux/status`: a bogus key from a loopback peer is still accepted
/// (loopback is exempt), proving the route sits behind `client_auth` rather
/// than bypassing it.
#[tokio::test]
async fn switch_endpoint_switches_current_account() {
    let mock = MockUpstream::spawn().await;
    // Both eligible; a ranks first (sooner 7d reset) so initial current = a.
    mock.set_usage("at-a", (0.30, 12 * 3_600));
    mock.set_usage("at-b", (0.30, 48 * 3_600));
    let proxy = Proxy::spawn(
        &mock.base_url(),
        vec![oauth_account("a", "at-a"), oauth_account("b", "at-b")],
    )
    .await;
    assert_eq!(proxy.shared_current(), Some(AccountId("a".into())));

    let client = reqwest::Client::new();
    // Control plane (multi-tenant #22): a wrong key on loopback is NOT
    // admin — network position is no longer privilege — so the switch is
    // refused and nothing moves.
    let response = client
        .post(proxy.url("/llmux/switch"))
        .header("x-api-key", "definitely-not-the-key")
        .json(&serde_json::json!({ "account": "b" }))
        .send()
        .await
        .expect("switch reachable");
    assert_eq!(response.status(), 403);
    assert_eq!(
        proxy.shared_current(),
        Some(AccountId("a".into())),
        "a refused switch leaves the current account unchanged"
    );
    // With the admin credential the switch commits.
    let response = client
        .post(proxy.url("/llmux/switch"))
        .header("x-api-key", E2E_ADMIN_KEY)
        .json(&serde_json::json!({ "account": "b" }))
        .send()
        .await
        .expect("switch reachable");
    assert_eq!(response.status(), 200);
    let body: serde_json::Value = response.json().await.expect("switch json");
    assert_eq!(body["ok"], true);
    assert_eq!(body["current"], "b");
    assert_eq!(
        proxy.shared_current(),
        Some(AccountId("b".into())),
        "the pool's current account moved to b"
    );

    // A switch to an unknown account is refused with a clear error (not 200).
    let response = client
        .post(proxy.url("/llmux/switch"))
        .header("x-api-key", E2E_ADMIN_KEY)
        .json(&serde_json::json!({ "account": "ghost" }))
        .send()
        .await
        .expect("switch reachable");
    assert_eq!(response.status(), 409);
    let body: serde_json::Value = response.json().await.expect("error json");
    assert_eq!(body["error"]["type"], "proxy_error");
    assert_eq!(
        proxy.shared_current(),
        Some(AccountId("b".into())),
        "a refused switch leaves the current account unchanged"
    );
}

#[path = "e2e/token_refresh.rs"]
mod token_refresh;

// ---------------------------------------------------------------------------
// 10. Graceful shutdown endpoint
// ---------------------------------------------------------------------------

/// A1: `POST /llmux/shutdown` answers 200 and the server exits — the
/// port stops accepting connections (this is exactly what `llmux stop`
/// polls for).
#[tokio::test]
async fn shutdown_endpoint_stops_the_server() {
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn(&mock.base_url(), vec![oauth_account("a", "at-a")]).await;

    let client = reqwest::Client::new();
    let response = client
        .post(proxy.url("/llmux/shutdown"))
        .header("x-api-key", E2E_ADMIN_KEY)
        .send()
        .await
        .expect("shutdown endpoint reachable");
    assert_eq!(response.status(), 200);

    // Fresh client per probe so a pooled keep-alive connection can't mask
    // the closed listener.
    let mut stopped = false;
    for _ in 0..100 {
        let probe = reqwest::Client::new();
        match probe.get(proxy.url("/llmux/status")).send().await {
            Err(err) if err.is_connect() => {
                stopped = true;
                break;
            }
            _ => tokio::time::sleep(Duration::from_millis(20)).await,
        }
    }
    assert!(stopped, "port must stop accepting after shutdown");
}

/// req8 + req8.1: `POST /llmux/codex` changes the LIVE request shape — the
/// next codex upstream request carries the new model, `service_tier:"priority"`
/// (the wire value for fast mode), and `reasoning.effort`.
#[tokio::test]
async fn codex_settings_endpoint_changes_the_upstream_request() {
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::sse_plain(CODEX_RESPONSES_SSE, 9));
    let proxy =
        Proxy::spawn_config(codex_config(&mock, vec![codex_account("cx", "at-codex")])).await;
    let client = reqwest::Client::new();

    // Change codex settings via the control endpoint (loopback-exempt).
    let resp = client
        .post(proxy.url("/llmux/codex"))
        .header("x-api-key", E2E_ADMIN_KEY)
        .json(&serde_json::json!({
            "fast": true,
            "default_model": "gpt-5.5-codex",
            "reasoning_effort": "high"
        }))
        .send()
        .await
        .expect("codex endpoint reachable");
    assert_eq!(resp.status(), 200);
    let echoed: serde_json::Value = resp.json().await.expect("json");
    assert_eq!(echoed["fast"], true);
    assert_eq!(echoed["default_model"], "gpt-5.5-codex");
    assert_eq!(echoed["reasoning_effort"], "high");

    // The next codex request reflects the new shape on the wire. The request
    // names a codex-routed but UNKNOWN model id — known-valid slugs (e.g.
    // gpt-5.5) now pass through verbatim and would bypass the pin.
    let body = r#"{"model":"gpt-imaginary","max_tokens":16,"stream":true,
        "messages":[{"role":"user","content":"hi"}]}"#;
    let response = post_messages(&client, &proxy, body).await;
    assert_eq!(response.status(), 200);
    let _ = response.bytes().await;

    let sent = mock
        .seen()
        .into_iter()
        .find(|r| r.path.contains("responses"))
        .expect("a codex /responses request was sent");
    let upstream: serde_json::Value = serde_json::from_slice(&sent.body).expect("upstream json");
    assert_eq!(upstream["model"], "gpt-5.5-codex", "model is config-driven");
    assert_eq!(
        upstream["service_tier"], "priority",
        "fast mode sends service_tier=priority"
    );
    assert_eq!(upstream["reasoning"]["effort"], "high");
}

// ---------------------------------------------------------------------------
// 11. Model-aware backend-group routing
// ---------------------------------------------------------------------------

/// Mixed claude+codex config with model routing ENABLED, both codex
/// endpoints pointed at the mock. `on_empty` selects the empty-group policy.
fn routing_config(mock: &MockUpstream, accounts: Vec<AccountConfig>, on_empty: &str) -> Config {
    let mut config = Config {
        upstream: mock.base_url(),
        accounts,
        ..Default::default()
    };
    config.codex.upstream = mock.base_url();
    config.codex.token_url = format!("{}/v1/oauth/token", mock.base_url());
    config.routing.enabled = true;
    config.routing.on_empty_group = on_empty.to_string();
    config
}

/// Routing on: a `{"model":"gpt-5.5"}` request is routed to the CODEX group
/// and served by the codex account — the upstream sees a translated
/// Responses-API request with codex headers + the codex bearer, never the
/// claude account.
#[tokio::test]
async fn gpt_5_5_request_leases_codex_account() {
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::sse_codex(CODEX_LIVE_SSE, 64, &[]));
    let proxy = Proxy::spawn_config(routing_config(
        &mock,
        vec![
            oauth_account("claude-acct", "at-claude"),
            codex_account("codex-acct", "at-codex"),
        ],
        "error",
    ))
    .await;

    let client = reqwest::Client::new();
    let response = post_messages(
        &client,
        &proxy,
        r#"{"model":"gpt-5.5","stream":true,"messages":[{"role":"user","content":"hi"}]}"#,
    )
    .await;
    assert_eq!(response.status(), 200, "gpt-5.5 routed to a codex account");
    assert_eq!(
        response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("text/event-stream"),
        "codex stream translated to Anthropic SSE"
    );
    let _ = response.bytes().await.expect("body");

    // The codex account served it: upstream saw the Responses path, the codex
    // bearer, and codex headers — the claude account was never touched.
    let seen = mock.seen();
    assert_eq!(seen.len(), 1, "exactly one upstream request");
    assert_eq!(seen[0].path, "/responses", "served by the codex provider");
    assert_eq!(
        seen[0].authorization.as_deref(),
        Some("Bearer at-codex"),
        "leased the CODEX account, not the claude account"
    );
    assert_eq!(
        seen[0].chatgpt_account_id.as_deref(),
        Some("acct-codex-acct")
    );
    let upstream_body: serde_json::Value = serde_json::from_slice(&seen[0].body).expect("json");
    assert_eq!(
        upstream_body["model"], "gpt-5.5",
        "known-valid slugs pass through verbatim (the client chose gpt-5.5)"
    );

    // The codex slot is current; the claude slot is independent.
    let snapshot = proxy.pool.snapshot();
    assert_eq!(
        snapshot
            .current_for_group(llmux::routing::BackendGroup::Codex)
            .map(|c| c.0.as_str()),
        Some("codex-acct")
    );
}

/// Routing on: an `{"model":"opus"}` request is routed to the CLAUDE group
/// and served by the oauth account via the Anthropic passthrough — the
/// upstream sees the claude account's bearer, body byte-identical.
#[tokio::test]
async fn opus_request_leases_claude_account() {
    const UPSTREAM_BODY: &str = r#"{"id":"msg_opus","type":"message"}"#;
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::ok(UPSTREAM_BODY));
    let proxy = Proxy::spawn_config(routing_config(
        &mock,
        vec![
            oauth_account("claude-acct", "at-claude"),
            codex_account("codex-acct", "at-codex"),
        ],
        "error",
    ))
    .await;

    let client = reqwest::Client::new();
    let response = post_messages(
        &client,
        &proxy,
        r#"{"model":"opus","messages":[{"role":"user","content":"hi"}]}"#,
    )
    .await;
    assert_eq!(response.status(), 200);
    let body = response.bytes().await.expect("body");
    assert_eq!(body.as_ref(), UPSTREAM_BODY.as_bytes(), "passthrough relay");

    let seen = mock.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].path, "/v1/messages", "Anthropic passthrough path");
    assert_eq!(
        seen[0].authorization.as_deref(),
        Some("Bearer at-claude"),
        "leased the CLAUDE account, not the codex account"
    );

    let snapshot = proxy.pool.snapshot();
    assert_eq!(
        snapshot
            .current_for_group(llmux::routing::BackendGroup::Claude)
            .map(|c| c.0.as_str()),
        Some("claude-acct")
    );
}

/// Routing DISABLED is exactly today's behavior: with a claude + codex
/// account, a `gpt-5.5` request still lands on the anthropic (claude) account
/// — codex stays the cross-group overflow pool (cold codex ranks last), so
/// the model string is irrelevant and the request is a plain passthrough.
#[tokio::test]
async fn routing_disabled_preserves_overflow_behavior() {
    const UPSTREAM_BODY: &str = r#"{"id":"msg_legacy","type":"message"}"#;
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::ok(UPSTREAM_BODY));
    // codex_config explicitly disables routing (the legacy overflow path).
    let proxy = Proxy::spawn_config(codex_config(
        &mock,
        vec![
            oauth_account("claude-acct", "at-claude"),
            codex_account("codex-acct", "at-codex"),
        ],
    ))
    .await;

    let client = reqwest::Client::new();
    let response = post_messages(&client, &proxy, r#"{"model":"gpt-5.5"}"#).await;
    assert_eq!(response.status(), 200);
    let body = response.bytes().await.expect("body");
    assert_eq!(body.as_ref(), UPSTREAM_BODY.as_bytes());

    let seen = mock.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(
        seen[0].path, "/v1/messages",
        "no routing → Anthropic passthrough, NOT /responses"
    );
    assert_eq!(
        seen[0].authorization.as_deref(),
        Some("Bearer at-claude"),
        "overflow behavior: gpt-5.5 lands on the anthropic account, codex is overflow"
    );
}

/// Routing on + `on_empty_group="error"`: a `gpt-5.5` request when only a
/// claude account is configured returns a clean Anthropic 404 not_found_error
/// and NEVER touches the claude account.
#[tokio::test]
async fn empty_codex_group_errors() {
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn_config(routing_config(
        &mock,
        vec![oauth_account("claude-acct", "at-claude")],
        "error",
    ))
    .await;

    let client = reqwest::Client::new();
    let response = post_messages(&client, &proxy, r#"{"model":"gpt-5.5"}"#).await;
    assert_eq!(response.status(), 404, "empty codex group → 404");
    let value: serde_json::Value =
        serde_json::from_slice(&response.bytes().await.expect("body")).expect("json");
    assert_eq!(value["error"]["type"], "not_found_error");
    assert!(
        value["error"]["message"]
            .as_str()
            .expect("message")
            .contains("codex"),
        "message names the missing group"
    );

    // The claude account was never leased.
    assert!(
        mock.seen().is_empty(),
        "claude account untouched by an empty-codex-group request"
    );
}

// ---------------------------------------------------------------------------
// 11b. Ingress body cap: over-cap request → 413, daemon + in-flight unaffected
// ---------------------------------------------------------------------------

/// Issue #30: the forward path buffers the whole request body (it can be
/// replayed across account retries), so an unbounded read lets one oversized
/// request OOM the daemon. With `proxy.max_request_bytes` set, a body over the
/// cap must be rejected with **413 Payload Too Large** (Anthropic-shaped error
/// body) *before* it is buffered — the daemon stays up and a concurrent normal
/// request streaming through is unaffected.
#[tokio::test]
async fn oversized_request_body_returns_413_without_disturbing_in_flight() {
    // Small test-only cap (not the 64 MiB default).
    const CAP: usize = 256;

    let mock = MockUpstream::spawn().await;
    // One slow SSE response for the concurrent in-flight request. The oversized
    // request is rejected at the proxy and never reaches upstream, so it
    // consumes no scripted response — only the in-flight request does.
    mock.push(ScriptedResponse::Sse {
        body: SSE_BODY.to_string(),
        chunk_size: 16,
        chunk_delay: Duration::from_millis(30),
        seven_day: Some((0.10, 86_400)),
        content_type: true,
        extra_headers: Vec::new(),
    });

    let mut config = Config {
        upstream: mock.base_url(),
        accounts: vec![oauth_account("a", "at-a")],
        ..Default::default()
    };
    config.proxy.max_request_bytes = CAP;
    let proxy = Proxy::spawn_config(config).await;

    let client = reqwest::Client::new();

    // 1. A normal request is parked in-flight (slow SSE stream).
    let in_flight = {
        let client = client.clone();
        let url = proxy.url("/v1/messages");
        tokio::spawn(async move {
            let response = client
                .post(url)
                .header("content-type", "application/json")
                .header("x-api-key", "client-supplied-key")
                .body(r#"{"stream":true}"#)
                .send()
                .await
                .expect("in-flight request reachable");
            (response.status(), response.bytes().await.expect("body"))
        })
    };

    // Wait until the in-flight request is actually leased on the account
    // (proves it is mid-relay when the oversized request arrives).
    let mut leased = false;
    for _ in 0..200 {
        if proxy
            .pool
            .snapshot()
            .accounts
            .iter()
            .find(|acct| acct.id.0 == "a")
            .map(|acct| acct.in_flight)
            .unwrap_or(0)
            >= 1
        {
            leased = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        leased,
        "the normal request must be in-flight before the oversized one"
    );

    // 2. An oversized POST (body well past the cap) is rejected with 413.
    let oversized = "x".repeat(CAP * 4);
    let response = post_messages(&client, &proxy, &oversized).await;
    assert_eq!(
        response.status(),
        413,
        "a body over proxy.max_request_bytes must be rejected with 413"
    );
    let value: serde_json::Value =
        serde_json::from_slice(&response.bytes().await.expect("413 body"))
            .expect("json error body");
    assert_eq!(
        value["type"], "error",
        "413 body is Anthropic-shaped (top-level type=error)"
    );
    assert_eq!(
        value["error"]["type"], "invalid_request_error",
        "413 carries an invalid_request_error type"
    );

    // 3. The daemon stays up and the concurrent in-flight request completes
    //    normally, byte-identical — unaffected by the rejected oversized one.
    let (status, body) = in_flight.await.expect("in-flight task joined");
    assert_eq!(status, 200, "the concurrent normal request is unaffected");
    assert_eq!(
        body.as_ref(),
        SSE_BODY.as_bytes(),
        "the in-flight SSE stream passed through byte-identical"
    );

    // 4. A fresh request after the rejection still succeeds (daemon is up).
    mock.push(ScriptedResponse::ok(r#"{"id":"msg_after"}"#));
    let after = post_messages(&client, &proxy, r#"{"model":"claude-sonnet-4-5"}"#).await;
    assert_eq!(
        after.status(),
        200,
        "the daemon serves new requests after rejecting the oversized body"
    );
}

// ---------------------------------------------------------------------------
// 11c. On-demand idle-account usage probe (issue #21)
// ---------------------------------------------------------------------------

/// Config with the idle probe (#21) enabled and a long per-account cooldown,
/// pointed at the mock upstream. Two oauth accounts; `/api/oauth/usage` is
/// left unscripted so the poller's 404 keeps both accounts windowless — the
/// ONLY way a window gets populated is the on-demand `max_tokens = 1` probe.
fn idle_probe_config(mock: &MockUpstream, cooldown_secs: u64) -> Config {
    let mut config = Config {
        upstream: mock.base_url(),
        accounts: vec![oauth_account("a", "at-a"), oauth_account("b", "at-b")],
        ..Default::default()
    };
    config.proxy.idle_probe.enabled = true;
    config.proxy.idle_probe.per_account_cooldown_secs = cooldown_secs;
    config
}

/// Poll the pool until `account` has a 7d window (the spawned probe is async),
/// up to ~2s. Returns the window's utilization, or `None` if it never arrives.
async fn await_seven_day(proxy: &Proxy, account: &str) -> Option<f64> {
    for _ in 0..200 {
        if let Some(util) = proxy
            .pool
            .snapshot()
            .accounts
            .iter()
            .find(|a| a.id.0 == account)
            .and_then(|a| a.seven_day)
            .map(|w| w.utilization)
        {
            return Some(util);
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    None
}

/// Count how many probe-shaped requests (POST /v1/messages with `max_tokens:1`)
/// the mock saw bearing `bearer`.
fn probe_count(mock: &MockUpstream, bearer: &str) -> usize {
    mock.seen()
        .into_iter()
        .filter(|s| {
            s.path == "/v1/messages"
                && s.authorization.as_deref() == Some(bearer)
                && serde_json::from_slice::<serde_json::Value>(&s.body)
                    .ok()
                    .and_then(|v| v.get("max_tokens").and_then(|m| m.as_u64()))
                    == Some(1)
        })
        .count()
}

/// Acceptance (#21): an idle (no-window) account is populated on demand by a
/// single gated `max_tokens = 1` probe whose `anthropic-ratelimit-*` headers
/// feed the 7d window; a per-account cooldown prevents a second probe.
#[tokio::test]
async fn idle_probe_populates_windows_once_and_respects_cooldown() {
    let mock = MockUpstream::spawn().await;
    // Probe responses (and the served request) all return unified headers by
    // default — b's 7d reads 0.10 from `ScriptedResponse::ok`.
    let proxy = Proxy::spawn_probing(idle_probe_config(&mock, 3600)).await;

    // Sanity: b starts windowless (poller's /api/oauth/usage 404s).
    assert!(
        proxy
            .pool
            .snapshot()
            .accounts
            .iter()
            .find(|a| a.id.0 == "b")
            .and_then(|a| a.seven_day)
            .is_none(),
        "b is idle (no window) before any traffic"
    );

    // First request: served by `a` (cold id-order winner); the forward path
    // triggers an on-demand probe of the windowless sibling `b`.
    let client = reqwest::Client::new();
    let response = post_messages(&client, &proxy, "{}").await;
    assert_eq!(response.status(), 200);

    // b's 7d window is populated by the probe's response headers
    // (WindowSource::Headers via record_headers).
    let util = await_seven_day(&proxy, "b")
        .await
        .expect("b's 7d window populated by the idle probe");
    assert!(
        (util - 0.10).abs() < 1e-9,
        "window came from the probe headers"
    );
    assert_eq!(
        probe_count(&mock, "Bearer at-b"),
        1,
        "exactly one max_tokens=1 probe sent to the idle account"
    );

    // Second request within the cooldown: b already has a window AND is in
    // cooldown, so NO further probe is sent to it.
    let response = post_messages(&client, &proxy, "{}").await;
    assert_eq!(response.status(), 200);
    tokio::time::sleep(Duration::from_millis(100)).await; // let any spurious spawn run
    assert_eq!(
        probe_count(&mock, "Bearer at-b"),
        1,
        "cooldown + populated window suppress a second probe"
    );
}

/// Acceptance (#21): the kill-switch (`enabled = false`) disables ALL probing
/// — a windowless account is never probed even under traffic.
#[tokio::test]
async fn idle_probe_kill_switch_disables_probing() {
    let mock = MockUpstream::spawn().await;
    let mut config = idle_probe_config(&mock, 3600);
    config.proxy.idle_probe.enabled = false; // kill-switch
    let proxy = Proxy::spawn_probing(config).await;

    let client = reqwest::Client::new();
    let response = post_messages(&client, &proxy, "{}").await;
    assert_eq!(response.status(), 200);
    tokio::time::sleep(Duration::from_millis(100)).await;

    assert_eq!(
        probe_count(&mock, "Bearer at-b"),
        0,
        "kill-switch: no probe sent to the idle account"
    );
    assert!(
        proxy
            .pool
            .snapshot()
            .accounts
            .iter()
            .find(|a| a.id.0 == "b")
            .and_then(|a| a.seven_day)
            .is_none(),
        "b stays windowless with probing disabled"
    );
}

// ---------------------------------------------------------------------------
// 11d. Timer-driven idle probe keeps cold Codex accounts warm (issue #45)
// ---------------------------------------------------------------------------

/// Codex-only config with the idle probe enabled AND the timer sweep on a tight
/// cadence (issue #45). Both codex endpoints point at the mock. With no client
/// traffic the ONLY thing that can populate the codex account's windows is the
/// background sweep firing a `/responses` probe.
fn codex_sweep_config(mock: &MockUpstream, sweep_secs: u64) -> Config {
    let mut config = codex_config(mock, vec![codex_account("cx", "at-codex")]);
    config.proxy.idle_probe.enabled = true;
    config.proxy.idle_probe.per_account_cooldown_secs = 3600;
    config.proxy.idle_probe.sweep_secs = sweep_secs;
    config
}

/// `x-codex-*` quota headers for a healthy codex account, shaped like the
/// 2026-06-12 live capture: a short 300-minute primary window (ignored) and
/// the weekly secondary window the probe response feeds.
fn codex_quota_headers() -> Vec<(String, String)> {
    let primary_reset = epoch_secs_in(275).to_string();
    let secondary_reset = epoch_secs_in(465_379).to_string();
    [
        ("x-codex-primary-used-percent", "5"),
        ("x-codex-primary-window-minutes", "300"),
        ("x-codex-primary-reset-at", primary_reset.as_str()),
        ("x-codex-secondary-used-percent", "20"),
        ("x-codex-secondary-window-minutes", "10080"),
        ("x-codex-secondary-reset-at", secondary_reset.as_str()),
    ]
    .iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect()
}

/// Count the `/responses` probe requests the mock saw bearing `bearer` (the
/// codex idle probe path). The codex provider translates the `max_tokens = 1`
/// Anthropic body into the Responses shape — which drops `max_tokens` — so the
/// probe is identified by its endpoint (`/responses`) + the account's own
/// bearer, the same surface the codex provider tests assert on.
fn codex_probe_count(mock: &MockUpstream, bearer: &str) -> usize {
    mock.seen()
        .into_iter()
        .filter(|s| s.path == "/responses" && s.authorization.as_deref() == Some(bearer))
        .count()
}

/// Acceptance (#45): a cold Codex account with ZERO client traffic gains its
/// 7d window within one sweep interval once the probe is enabled and a
/// positive `sweep_secs` is configured. No `post_messages` is ever sent — the
/// background timer alone drives the `/responses` probe whose `x-codex-*`
/// headers populate the windows.
#[tokio::test]
async fn timer_sweep_warms_cold_codex_account_without_traffic() {
    let mock = MockUpstream::spawn().await;
    // Every probe response carries codex quota headers (sse_codex shape: no
    // content-type, x-codex-* attached). 8 queued so an early sweep tick (and
    // any cooldown-suppressed retry) is always answered.
    for _ in 0..8 {
        mock.push(ScriptedResponse::sse_codex(
            CODEX_LIVE_SSE,
            64,
            &codex_quota_headers()
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect::<Vec<_>>(),
        ));
    }

    // 1s sweep cadence so the test does not wait long for the first tick.
    let proxy = Proxy::spawn_probing(codex_sweep_config(&mock, 1)).await;

    // The codex account starts cold (no traffic, no oauth poll for codex).
    assert!(
        proxy
            .pool
            .snapshot()
            .accounts
            .iter()
            .find(|a| a.id.0 == "cx")
            .and_then(|a| a.seven_day)
            .is_none(),
        "cx is cold (no window) before any sweep"
    );

    // The background sweep fires the codex `/responses` probe; its x-codex-*
    // headers populate the 7d window via record_headers — with NO client
    // request ever sent.
    let util = await_seven_day(&proxy, "cx")
        .await
        .expect("the timer sweep populated cx's 7d window with zero traffic");
    assert!(
        (util - 0.20).abs() < 1e-9,
        "window came from the sweep probe's x-codex-* headers"
    );

    // The probe really was the codex `/responses` path bearing the
    // account's own credential.
    let account = status_account(&proxy, "cx").await;
    assert!(
        account["seven_day"].is_object(),
        "7d window populated by the sweep probe: {account}"
    );
    assert!(
        codex_probe_count(&mock, "Bearer at-codex") >= 1,
        "at least one /responses probe was sent by the sweep"
    );
}

/// Acceptance (#45, generalized): the sweep warms ANY cold account, not just
/// Codex. A cold OAuth (Claude) account with ZERO client traffic gains its
/// windows from a background `max_tokens=1` probe — proving the sweep covers
/// all backend groups (`trigger_idle_probes(None)`), not the Codex group alone.
#[tokio::test]
async fn timer_sweep_warms_cold_oauth_account_without_traffic() {
    let mock = MockUpstream::spawn().await;
    // Probe responses carry unified ratelimit headers (7d util 0.10 from ok()).
    for _ in 0..8 {
        mock.push(ScriptedResponse::ok(MockUpstream::DEFAULT_OK));
    }
    let mut config = Config {
        upstream: mock.base_url(),
        accounts: vec![oauth_account("a", "at-a")],
        ..Default::default()
    };
    config.proxy.idle_probe.enabled = true;
    config.proxy.idle_probe.per_account_cooldown_secs = 3600;
    config.proxy.idle_probe.sweep_secs = 1; // tight cadence so the test is quick
    let proxy = Proxy::spawn_probing(config).await;

    // `a` starts cold: its /api/oauth/usage poll 404s and there is no traffic.
    assert!(
        proxy
            .pool
            .snapshot()
            .accounts
            .iter()
            .find(|x| x.id.0 == "a")
            .and_then(|x| x.seven_day)
            .is_none(),
        "a is cold before any sweep"
    );

    // The all-groups sweep probes the cold oauth account with zero client traffic.
    let util = await_seven_day(&proxy, "a")
        .await
        .expect("the timer sweep populated the cold oauth account's 7d window");
    assert!(
        (util - 0.10).abs() < 1e-9,
        "window came from the sweep probe headers"
    );
    assert!(
        probe_count(&mock, "Bearer at-a") >= 1,
        "the sweep sent a max_tokens=1 probe to the cold oauth account"
    );
}

/// Acceptance (#45): the master kill-switch (`enabled = false`) disables the
/// timer sweep — a cold Codex account is never probed even with `sweep_secs`
/// set, so its windows stay empty with no traffic.
#[tokio::test]
async fn timer_sweep_kill_switch_disables_sweep() {
    let mock = MockUpstream::spawn().await;
    for _ in 0..4 {
        mock.push(ScriptedResponse::sse_codex(
            CODEX_LIVE_SSE,
            64,
            &codex_quota_headers()
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect::<Vec<_>>(),
        ));
    }

    let mut config = codex_sweep_config(&mock, 1);
    config.proxy.idle_probe.enabled = false; // kill-switch
    let proxy = Proxy::spawn_probing(config).await;

    // Give the sweep generous wall-clock time to fire several ticks were it
    // ever going to — with the kill-switch on, none should.
    tokio::time::sleep(Duration::from_millis(300)).await;

    assert_eq!(
        codex_probe_count(&mock, "Bearer at-codex"),
        0,
        "kill-switch: the sweep sends no /responses probe"
    );
    assert!(
        proxy
            .pool
            .snapshot()
            .accounts
            .iter()
            .find(|a| a.id.0 == "cx")
            .and_then(|a| a.seven_day)
            .is_none(),
        "cx stays cold with probing disabled"
    );
}

/// Acceptance (#45): `sweep_secs = 0` is an explicit opt-out that keeps the
/// timer OFF even when the probe is `enabled` (the always-on default is a
/// positive `sweep_secs`, so 0 must be set deliberately) — a cold Codex account
/// stays cold with no traffic (on-demand probing is unaffected).
#[tokio::test]
async fn timer_sweep_disabled_when_sweep_secs_zero() {
    let mock = MockUpstream::spawn().await;
    for _ in 0..4 {
        mock.push(ScriptedResponse::sse_codex(
            CODEX_LIVE_SSE,
            64,
            &codex_quota_headers()
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect::<Vec<_>>(),
        ));
    }

    // enabled = true but sweep_secs = 0 ⇒ no background sweep task is spawned.
    let proxy = Proxy::spawn_probing(codex_sweep_config(&mock, 0)).await;
    tokio::time::sleep(Duration::from_millis(300)).await;

    assert_eq!(
        codex_probe_count(&mock, "Bearer at-codex"),
        0,
        "sweep_secs = 0: no background probe even with probing enabled"
    );
    assert!(
        proxy
            .pool
            .snapshot()
            .accounts
            .iter()
            .find(|a| a.id.0 == "cx")
            .and_then(|a| a.seven_day)
            .is_none(),
        "cx stays cold when the sweep is off"
    );
}

// ---------------------------------------------------------------------------
// 12. Brew install (manual)
// ---------------------------------------------------------------------------

/// Acceptance #9: `brew install 2lab-ai/tap/llmux-preview` installs a
/// release-workflow binary that runs. This requires the published tap +
/// GitHub release artifacts — it is the dispatcher's manual verification
/// step, not an in-repo test (kept `#[ignore]`d so the suite documents it).
#[tokio::test]
#[ignore = "manual: requires the published homebrew tap + release artifacts"]
async fn brew_installed_binary_runs() {
    unreachable!("run manually: brew install 2lab-ai/tap/llmux-preview && llmux --version")
}

// ---------------------------------------------------------------------------
// 13. GUI-initiated OAuth login endpoints (FR4, .prd/11-llmux-islands-spec.md)
// ---------------------------------------------------------------------------

/// The daemon's `/llmux/login/*` surface is wired and validates input WITHOUT
/// opening a browser: an unknown provider is a 400, an unknown poll state is a
/// 404, and cancelling an unknown state is an idempotent `{"cancelled":false}`.
/// The happy-path browser flow is a manual acceptance step (spec §Acceptance
/// #4), so only the no-browser paths are exercised here.
#[tokio::test]
async fn login_endpoints_validate_input_without_a_browser() {
    let proxy = Proxy::spawn(
        "http://127.0.0.1:9",
        vec![oauth_account("claude:test", "tok")],
    )
    .await;
    let client = reqwest::Client::new();

    // Unknown provider → 400, no browser opened.
    let resp = client
        .post(proxy.url("/llmux/login/start"))
        .header("x-api-key", E2E_ADMIN_KEY)
        .header("content-type", "application/json")
        .body(r#"{"provider":"nope"}"#)
        .send()
        .await
        .expect("login/start reachable");
    assert_eq!(resp.status().as_u16(), 400, "unknown provider is rejected");

    // Unknown poll state → 404.
    let resp = client
        .get(proxy.url("/llmux/login/status?state=does-not-exist"))
        .header("x-api-key", E2E_ADMIN_KEY)
        .send()
        .await
        .expect("login/status reachable");
    assert_eq!(resp.status().as_u16(), 404, "unknown login state is 404");

    // Cancelling an unknown state is idempotent: 200 + cancelled:false.
    let resp = client
        .post(proxy.url("/llmux/login/cancel"))
        .header("x-api-key", E2E_ADMIN_KEY)
        .header("content-type", "application/json")
        .body(r#"{"state":"does-not-exist"}"#)
        .send()
        .await
        .expect("login/cancel reachable");
    assert_eq!(resp.status().as_u16(), 200);
    let body: serde_json::Value = resp.json().await.expect("cancel json");
    assert_eq!(body["cancelled"], serde_json::Value::Bool(false));
}

// ---------------------------------------------------------------------------
// email_anonymous: status surface + remote flip + persistence (SSOT E1–E3)
// ---------------------------------------------------------------------------

/// Over a real socket: `/llmux/status` starts with `email_anonymous:false`,
/// `POST /llmux/settings` flips it live (no restart), status reflects the new
/// value, and the tempdir config now persists it — while account names in the
/// status document stay REAL (T1). Loopback requests are api-key-exempt; the
/// non-loopback key requirement is unit-covered in `proxy::server::tests`.
#[tokio::test]
async fn settings_flip_email_anonymous_live_and_persisted() {
    let proxy = Proxy::spawn(
        "http://127.0.0.1:1",
        vec![oauth_account("me@real-mail.com", "at-real")],
    )
    .await;
    let client = reqwest::Client::new();

    // (a) Initially off.
    let status: serde_json::Value = client
        .get(proxy.url("/llmux/status"))
        .header("x-api-key", E2E_ADMIN_KEY)
        .send()
        .await
        .expect("status reachable")
        .json()
        .await
        .expect("status json");
    assert_eq!(status["email_anonymous"], serde_json::Value::Bool(false));

    // (b) Flip on remotely.
    let resp = client
        .post(proxy.url("/llmux/settings"))
        .header("x-api-key", E2E_ADMIN_KEY)
        .header("content-type", "application/json")
        .body(r#"{"email_anonymous":true}"#)
        .send()
        .await
        .expect("settings reachable");
    assert_eq!(resp.status().as_u16(), 200);
    let ack: serde_json::Value = resp.json().await.expect("ack json");
    assert_eq!(ack["ok"], serde_json::Value::Bool(true));
    assert_eq!(ack["email_anonymous"], serde_json::Value::Bool(true));

    // (c) Status reflects the flip with no restart — and names stay real.
    let status: serde_json::Value = client
        .get(proxy.url("/llmux/status"))
        .header("x-api-key", E2E_ADMIN_KEY)
        .send()
        .await
        .expect("status reachable")
        .json()
        .await
        .expect("status json");
    assert_eq!(status["email_anonymous"], serde_json::Value::Bool(true));
    assert_eq!(
        status["accounts"][0]["name"], "me@real-mail.com",
        "API data is never masked (T1)"
    );

    // (d) Persisted read-merge-write into the tempdir config; the account
    // roster survived the write.
    let on_disk = config::load_path(&proxy.config_path).expect("reload config");
    assert!(on_disk.email_anonymous, "flag persisted");
    assert_eq!(on_disk.accounts.len(), 1);
}

// ---------------------------------------------------------------------------
// 13. Lazy history hydration: serve first, hydrate later
// ---------------------------------------------------------------------------

/// One pre-boot persisted activity line (the stable v1 on-disk schema), as a
/// previous daemon run would have appended it.
fn persisted_line(id: u64, ts_ms: u64, account: &str) -> String {
    format!(
        r#"{{"v":1,"ts_ms":{ts_ms},"id":{id},"method":"POST","path":"/v1/messages","account":"{account}","status":200,"duration_ms":12,"tokens":{{"input":10,"output":5,"cache_read":null,"cache_creation":null}},"group":"claude","model":"claude-sonnet-4-5","effort":null,"user_id":null}}"#
    )
}

/// Startup no longer waits on the persisted history (the lazy-load fix):
/// `ready` fires and `/llmux/status` + proxy traffic answer with hydration
/// still pending, the historical totals stream in BEHIND live traffic
/// afterwards, and a request served during hydration is counted exactly once
/// (the cut excludes live appends from the replay).
#[tokio::test]
async fn readiness_precedes_history_hydration_and_live_requests_survive_it() {
    const HISTORY: u64 = 250;
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::ok(
        r#"{"id":"msg_1","type":"message","usage":{"input_tokens":7,"output_tokens":3}}"#,
    ));

    // Seed a "previous run": 250 persisted requests for account a.
    let proxy = Proxy::spawn_prepared(
        Config {
            upstream: mock.base_url(),
            accounts: vec![oauth_account("a", "at-a")],
            ..Default::default()
        },
        |dir| {
            let lines: String = (0..HISTORY)
                .map(|i| persisted_line(i, 1_000 + i, "a") + "\n")
                .collect();
            std::fs::write(dir.join("activity.jsonl"), lines).expect("seed history");
        },
    )
    .await;

    // (a) Readiness: `ready` has fired (spawn_prepared awaited it) and status
    // answers regardless of hydration progress.
    let client = reqwest::Client::new();
    let status = client
        .get(proxy.url("/llmux/status"))
        .header("x-api-key", E2E_ADMIN_KEY)
        .send()
        .await
        .expect("status reachable immediately after ready");
    assert_eq!(status.status(), 200, "status serves before hydration");

    // (b) Live traffic during/after hydration is served and counted.
    let response = post_messages(&client, &proxy, "{}").await;
    assert_eq!(response.status(), 200, "proxy serves during hydration");

    // (c) History lands behind live: totals converge to history + live,
    // exactly once each (no double count of the live append past the cut).
    let expected = HISTORY + 1;
    let mut last = 0;
    for _ in 0..200 {
        let doc: serde_json::Value = get_dashboard(&proxy, Some(E2E_ADMIN_KEY))
            .await
            .json()
            .await
            .expect("dashboard json");
        last = doc["totals"]["requests"].as_u64().expect("totals");
        if last >= expected {
            assert_eq!(
                last, expected,
                "every request counted exactly once (history {HISTORY} + 1 live)"
            );
            // The hydration completion note surfaced in the activity feed.
            let noted = doc["activity"]["completed"]
                .as_array()
                .expect("completed array")
                .iter()
                .any(|row| {
                    row["text"]
                        .as_str()
                        .is_some_and(|t| t.contains("history loaded: 250"))
                });
            assert!(noted, "hydration completion note visible: {doc}");
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("history never hydrated: totals stuck at {last}, expected {expected}");
}

// 14. OAuth token relay (PROXY-09)
// ---------------------------------------------------------------------------

/// FR1: `POST /v1/oauth/token` is relayed RAW to the upstream — the client's
/// own token refresh passes through with NO injected account credential and
/// WITHOUT taking a scheduler lease (it never enters the forward path).
#[tokio::test]
async fn oauth_token_endpoint_is_relayed_raw_without_credential_injection_or_lease() {
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn(&mock.base_url(), vec![oauth_account("a", "tok-a")]).await;

    let client = reqwest::Client::new();
    let response = client
        .post(proxy.url("/v1/oauth/token"))
        .header("content-type", "application/json")
        // The client's OWN auth — the relay must strip it and inject nothing.
        .header("authorization", "Bearer client-secret")
        .header("x-api-key", "sk-client")
        .body(r#"{"grant_type":"refresh_token","refresh_token":"rt-client"}"#)
        .send()
        .await
        .expect("token relay");
    assert_eq!(response.status(), 200);
    let body = response.text().await.unwrap();
    assert!(
        body.contains("access_token"),
        "raw upstream token body relayed: {body}"
    );

    // It hit the dedicated token route exactly once...
    let seen = mock.token_seen();
    assert_eq!(seen.len(), 1, "exactly one token relay");
    let req = &seen[0];
    assert_eq!(req.method, "POST");
    assert_eq!(req.path, "/v1/oauth/token");
    // ...with NO account credential injected and the client's own auth stripped.
    assert!(
        req.authorization.is_none(),
        "no Authorization forwarded/injected: {:?}",
        req.authorization
    );
    assert!(
        req.x_api_key.is_none(),
        "no x-api-key forwarded: {:?}",
        req.x_api_key
    );
    // ...and it never went through the forward/lease path (catch_all stays empty).
    assert!(
        mock.seen().is_empty(),
        "token relay must bypass the forward/lease path"
    );
}

// ---------------------------------------------------------------------------
// 14. OpenRouter provider: passthrough with a model rewrite
// ---------------------------------------------------------------------------

fn openrouter_account(name: &str, key: &str) -> AccountConfig {
    AccountConfig {
        name: name.to_string(),
        credential: AccountCredential::OpenRouter {
            api_key: key.to_string(),
            label: format!("label-{name}"),
        },
    }
}

/// Config whose only account is openrouter, with the openrouter upstream
/// pointed at the mock. `upstream` (the anthropic one) is pointed at a dead
/// port ON PURPOSE: if the forward path ever picks the anthropic passthrough
/// for an openrouter account the test fails loudly instead of silently
/// passing because both happen to point at the same mock.
fn openrouter_config(mock: &MockUpstream, accounts: Vec<AccountConfig>) -> Config {
    let mut config = Config {
        upstream: "http://127.0.0.1:1".to_string(),
        accounts,
        ..Default::default()
    };
    config.openrouter.upstream = mock.base_url();
    config
}

/// An `or-…` model served by an openrouter account must reach the upstream as
/// a PASSTHROUGH: the Anthropic Messages path and body survive verbatim except
/// for the `model` field, which is rewritten to the OpenRouter slug. This is
/// the whole design claim of docs/openrouter/spec.md — that OpenRouter needs
/// no Messages↔Responses translation — driven end-to-end through the real
/// forward path rather than the provider unit.
#[tokio::test]
async fn openrouter_account_passthrough_rewrites_only_the_model() {
    const UPSTREAM_BODY: &str =
        r#"{"id":"msg_or","type":"message","usage":{"input_tokens":11,"output_tokens":5}}"#;
    const CLIENT_BODY: &str = r#"{"model":"or-nemotron-3-ultra","max_tokens":16,"system":"Be brief.","messages":[{"role":"user","content":"hi"}]}"#;

    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::ok(UPSTREAM_BODY));
    let proxy = Proxy::spawn_config(openrouter_config(
        &mock,
        vec![openrouter_account("or", "sk-or-v1-test")],
    ))
    .await;

    let client = reqwest::Client::new();
    let response = post_messages(&client, &proxy, CLIENT_BODY).await;
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.bytes().await.expect("body").as_ref(),
        UPSTREAM_BODY.as_bytes(),
        "relayed body must be byte-identical (no translation)"
    );

    let seen = mock.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].method, "POST");
    assert_eq!(
        seen[0].path, "/v1/messages",
        "the client's Messages path is appended verbatim to openrouter.upstream \
         — this is what composes https://openrouter.ai/api + /v1/messages"
    );
    assert_eq!(
        seen[0].authorization.as_deref(),
        Some("Bearer sk-or-v1-test"),
        "the openrouter key is the bearer token"
    );
    assert_eq!(seen[0].x_api_key, None, "client x-api-key stripped");

    let sent: serde_json::Value = serde_json::from_slice(&seen[0].body).expect("json body");
    assert_eq!(
        sent["model"], "nvidia/nemotron-3-ultra-550b-a55b:free",
        "or-nemotron-3-ultra resolved to its OpenRouter slug"
    );
    // Everything else survived untouched — still an Anthropic Messages body,
    // NOT a Responses-API one (no `input`/`instructions` keys).
    assert_eq!(sent["max_tokens"], 16);
    assert_eq!(sent["system"], "Be brief.");
    assert_eq!(sent["messages"][0]["content"], "hi");
    assert!(sent.get("input").is_none(), "not translated to Responses");
}

/// The `or-<vendor>/<slug>` escape hatch reaches OpenRouter verbatim, so the
/// ~400 uncurated models are usable without a catalog entry.
#[tokio::test]
async fn openrouter_verbatim_slug_escape_hatch_reaches_upstream() {
    const UPSTREAM_BODY: &str = r#"{"id":"msg_or2","type":"message"}"#;
    const CLIENT_BODY: &str = r#"{"model":"or-google/gemma-4-26b-a4b-it:free","max_tokens":8,"messages":[{"role":"user","content":"yo"}]}"#;

    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::ok(UPSTREAM_BODY));
    let proxy = Proxy::spawn_config(openrouter_config(
        &mock,
        vec![openrouter_account("or", "sk-or-v1-test")],
    ))
    .await;

    let client = reqwest::Client::new();
    let response = post_messages(&client, &proxy, CLIENT_BODY).await;
    assert_eq!(response.status(), 200);

    let seen = mock.seen();
    assert_eq!(seen.len(), 1);
    let sent: serde_json::Value = serde_json::from_slice(&seen[0].body).expect("json body");
    assert_eq!(sent["model"], "google/gemma-4-26b-a4b-it:free");
}

/// `/v1/messages/count_tokens` on an openrouter account must be answered
/// LOCALLY, never proxied: OpenRouter has no such endpoint —
/// `POST https://openrouter.ai/api/v1/messages/count_tokens` live-probes
/// `{"error":{"message":"Not Found","code":404}}` (2026-08-21) — and Claude
/// Code calls it on every context measurement. The mock is left with an EMPTY
/// script and asserted untouched, so a regression that proxies the call fails
/// here rather than in the user's editor.
#[tokio::test]
async fn openrouter_count_tokens_is_answered_locally_not_proxied() {
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn_config(openrouter_config(
        &mock,
        vec![openrouter_account("or", "sk-or-v1-test")],
    ))
    .await;

    let client = reqwest::Client::new();
    let response = client
        .post(proxy.url("/v1/messages/count_tokens"))
        .header("content-type", "application/json")
        .header("anthropic-version", "2023-06-01")
        .body(r#"{"model":"or-nemotron-3-ultra","messages":[{"role":"user","content":"hello there"}]}"#)
        .send()
        .await
        .expect("proxy reachable");

    assert_eq!(response.status(), 200);
    let body: serde_json::Value = response.json().await.expect("json");
    assert!(
        body["input_tokens"].as_u64().is_some_and(|n| n > 0),
        "a local estimate is returned, got {body}"
    );
    assert!(
        mock.seen().is_empty(),
        "count_tokens must never reach the openrouter upstream (it 404s there)"
    );
    assert_no_inference_quote(&accounting_row(&proxy).await);
}

/// An openrouter account must refuse endpoints outside the Messages API with a
/// clean 501 rather than blindly proxying them to openrouter.ai.
#[tokio::test]
async fn openrouter_account_refuses_non_messages_endpoints() {
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn_config(openrouter_config(
        &mock,
        vec![openrouter_account("or", "sk-or-v1-test")],
    ))
    .await;

    let client = reqwest::Client::new();
    let response = client
        .post(proxy.url("/v1/complete"))
        .header("content-type", "application/json")
        .body(r#"{"model":"or-nemotron-3-ultra","prompt":"hi"}"#)
        .send()
        .await
        .expect("proxy reachable");

    assert_eq!(response.status(), 501);
    assert!(mock.seen().is_empty(), "not proxied");
}

/// Raw-io wire truth for OpenRouter. README.md:18 promises a raw viewer "over
/// all four wire legs" and docs/ai-debugger.md promises "the raw bytes of both
/// halves of every exchange" — a documented contract, not polish. OpenRouter is
/// deliberately NOT a translator, but it still rewrites the `model`, drops the
/// anthropic-only beta headers and targets another host with another
/// credential, so gating the upstream leg on `is_translate` would silently
/// record the CLIENT request as if it were the upstream one. This asserts the
/// captured upstream half is the real thing, with the bearer redacted.
#[tokio::test]
async fn raw_io_openrouter_captures_the_real_upstream_leg_with_a_redacted_bearer() {
    const UPSTREAM_BODY: &str =
        r#"{"id":"msg_or_raw","type":"message","usage":{"input_tokens":4,"output_tokens":2}}"#;

    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::ok(UPSTREAM_BODY));
    let proxy = Proxy::spawn_config(openrouter_config(
        &mock,
        vec![openrouter_account("or", "sk-or-v1-supersecretkeyvalue")],
    ))
    .await;

    let client = reqwest::Client::new();
    let response = post_messages(
        &client,
        &proxy,
        r#"{"model":"or-nemotron-3-ultra","max_tokens":8,"messages":[{"role":"user","content":"hi"}]}"#,
    )
    .await;
    assert_eq!(response.status(), 200);

    let mut id = 0u64;
    let mut at_ms = 0u64;
    for _ in 0..100 {
        let doc: serde_json::Value = get_dashboard(&proxy, Some(E2E_ADMIN_KEY))
            .await
            .json()
            .await
            .expect("dashboard json");
        if let Some(entry) = doc["activity"]["completed"]
            .as_array()
            .and_then(|c| c.iter().find(|e| e["kind"] == "request"))
        {
            id = entry["id"].as_u64().expect("id");
            at_ms = entry["at_ms"].as_u64().expect("at_ms");
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(id > 0, "completed entry landed on the dashboard");

    let mut raw = serde_json::Value::Null;
    for _ in 0..100 {
        let response = client
            .get(proxy.url(&format!("/llmux/raw-io?id={id}&at_ms={at_ms}")))
            .header("x-api-key", E2E_ADMIN_KEY)
            .send()
            .await
            .expect("raw-io reachable");
        if response.status().is_success() {
            raw = response.json().await.expect("raw-io json");
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let upstream = &raw["upstream"];
    assert!(
        upstream.is_object(),
        "an openrouter exchange must carry the upstream half — it is not a \
         byte-identity passthrough: {raw}"
    );
    assert!(
        upstream["url"]
            .as_str()
            .expect("upstream url")
            .ends_with("/v1/messages"),
        "the openrouter target URL: {upstream}"
    );

    let sent = upstream["request_body"]
        .as_str()
        .expect("upstream request body");
    assert!(
        sent.contains("nvidia/nemotron-3-ultra-550b-a55b:free"),
        "the upstream leg shows the REWRITTEN wire model, not `or-nemotron-3-ultra`: {sent}"
    );
    assert!(
        !sent.contains("or-nemotron-3-ultra"),
        "the client's id must not survive into the upstream leg: {sent}"
    );

    // Credential hygiene: the header is visible, its value never is.
    let headers = serde_json::to_string(&upstream["request_headers"]).expect("headers json");
    assert!(
        !headers.contains("supersecretkeyvalue"),
        "the openrouter key must never reach the raw-io log: {headers}"
    );
    assert!(
        headers.to_lowercase().contains("authorization"),
        "the header itself stays visible so the viewer shows it was sent: {headers}"
    );

    // The upstream leg's RESPONSE headers must be what the upstream actually
    // sent, not the set llmux hands the client. `sanitize_response_headers`
    // strips `content-length` on the way out, so its presence here is the
    // discriminator between "wire truth" and "wire truth, edited by us".
    let up_res: Vec<(String, String)> =
        serde_json::from_value(upstream["response_headers"].clone()).expect("upstream res headers");
    let client_res: Vec<(String, String)> =
        serde_json::from_value(raw["response_headers"].clone()).expect("client res headers");
    let has = |set: &[(String, String)], name: &str| {
        set.iter().any(|(k, _)| k.eq_ignore_ascii_case(name))
    };
    assert!(
        has(&up_res, "content-length"),
        "the upstream leg carries the upstream's own headers: {up_res:?}"
    );
    assert!(
        !has(&client_res, "content-length"),
        "…while the client leg carries the sanitized set: {client_res:?}"
    );
}

// ---------------------------------------------------------------------------
// 14b. Gemini provider end to end (docs/gemini/spec.md §R5/§R6, trace S1-S3,
// S7): Claude Code (Messages) and Codex (Responses) ingress against a mock
// Cloud Code upstream.
// ---------------------------------------------------------------------------

/// Path of the usage poller's gemini quota read: `serve` primes it BEFORE
/// `ready`, and it lands on the same mock catch-all, so request-path
/// assertions filter it out. Scripts are pushed only AFTER the proxy is up,
/// so the prime never consumes a scripted response.
const GEMINI_QUOTA_PATH: &str = "/v1internal:fetchAvailableModels";
/// The one Cloud Code stream path every gemini request uses.
const GEMINI_STREAM_PATH: &str = "/v1internal:streamGenerateContent";

/// A gemini account: `project` empty = an offline import (resolved lazily).
fn gemini_account(project: &str, expires_at_ms: u64) -> AccountConfig {
    AccountConfig {
        name: "gemini:g@example.com".to_string(),
        credential: AccountCredential::Gemini {
            email: "g@example.com".to_string(),
            access_token: "at-gemini".to_string(),
            refresh_token: "rt-gemini".to_string(),
            expires_at_ms,
            project_id: project.to_string(),
            last_refresh_ms: None,
        },
    }
}

/// Config whose only account is `account` (gemini). EVERY upstream — the
/// Cloud Code base, the Google token endpoint and the other providers —
/// points at the mock, so no test ever reaches Google and a request that
/// leaked into another provider path would be SEEN there.
fn gemini_config_with(mock: &MockUpstream, account: AccountConfig) -> Config {
    let mut config = Config {
        upstream: mock.base_url(),
        accounts: vec![account],
        ..Default::default()
    };
    config.openrouter.upstream = mock.base_url();
    config.codex.upstream = mock.base_url();
    config.grok.upstream = mock.base_url();
    config.gemini.upstream = mock.base_url();
    config.gemini.token_url = format!("{}/v1/oauth/token", mock.base_url());
    // llmux ships no Google OAuth client: the operator configures one.
    // Neutral values — the mock token endpoint never checks them.
    config.gemini.client_id = Some("test-client-id".to_string());
    config.gemini.client_secret = Some("test-client-secret".to_string());
    config
}

/// The usual fixture: project known, token far from expiry.
fn gemini_only_config(mock: &MockUpstream) -> Config {
    gemini_config_with(mock, gemini_account("proj-1", far_future_ms()))
}

/// Requests the mock saw on the request path (the poller's quota read
/// excluded).
fn gemini_requests(mock: &MockUpstream) -> Vec<mock_upstream::SeenRequest> {
    mock.seen()
        .into_iter()
        .filter(|r| r.path != GEMINI_QUOTA_PATH)
        .collect()
}

/// One Cloud Code SSE event per `response` value, in the captured wire
/// shape (`data: {"response": …, "traceId": …}`), `\n\n`-terminated.
fn gemini_sse(responses: &[serde_json::Value]) -> String {
    responses
        .iter()
        .map(|response| {
            let event = serde_json::json!({"response": response, "traceId": "trace-e2e"});
            format!("data: {event}\n\n")
        })
        .collect()
}

/// A complete one-candidate text turn.
fn gemini_text_turn(text: &str) -> String {
    gemini_sse(&[
        serde_json::json!({
            "candidates": [{"content": {"role": "model", "parts": [{"text": text}]}}],
            "responseId": "resp-e2e",
        }),
        serde_json::json!({
            "candidates": [{"content": {"role": "model", "parts": [{"text": ""}]},
                            "finishReason": "STOP"}],
            "usageMetadata": {"promptTokenCount": 9, "candidatesTokenCount": 3,
                              "thoughtsTokenCount": 2, "totalTokenCount": 14},
            "responseId": "resp-e2e",
        }),
    ])
}

/// Google names no last event: counts can follow the finished answer, so the end of
/// the connection is its end. With a `finishReason` the answer is whole all the
/// same when the connection breaks, and without one it is not.
#[tokio::test]
async fn a_finished_gemini_answer_outlives_its_connection() {
    let answer = gemini_text_turn("hello");
    let (half, _) = answer.split_once("\n\n").expect("two events");
    let counts = gemini_sse(&[serde_json::json!({
        "usageMetadata": {"promptTokenCount": 9, "candidatesTokenCount": 40,
                          "thoughtsTokenCount": 2, "totalTokenCount": 51},
    })]);
    let whole = format!("{answer}{counts}");
    let half = format!("{half}\n\n");
    let cut = |prefix| ScriptedResponse::SseThenCut { prefix };
    for (then, finished) in [
        (ScriptedResponse::sse_plain(&whole, 64), true),
        (cut(whole), true),
        (cut(half), false),
    ] {
        for stream in [true, false] {
            let mock = MockUpstream::spawn().await;
            let proxy = Proxy::spawn_config(gemini_only_config(&mock)).await;
            // The quota read of the start is not to take the scripted answer.
            for _ in 0..500 {
                if !mock.seen().is_empty() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            mock.push(then.clone());
            let body = serde_json::json!({
                "model": "gemini",
                "stream": stream,
                "messages": [{"role": "user", "content": "hi"}],
            });
            let answer = post_messages(&reqwest::Client::new(), &proxy, &body.to_string()).await;
            let status = answer.status().as_u16();
            let text = answer.text().await.expect("a body that ends");
            assert_eq!(status, if finished || stream { 200 } else { 502 }, "{text}");
            assert_eq!(text.contains("\"error\""), !finished, "{text}");
            assert_eq!(text.contains("end_turn"), finished, "{text}");
            assert_eq!(text.contains("\"output_tokens\":42"), finished, "{text}");
            let doc = accounting_doc(&proxy).await;
            let row = finished_row(&doc);
            assert_eq!(row["aborted"] == true, !finished, "{row}");
            assert_eq!(row["tokens"]["output"] == 42, finished, "{row}");
        }
    }
}

/// Assert the mock request is the Cloud Code stream call for `upstream_model`
/// on `project`, sent with the Antigravity identity and `bearer`.
fn assert_gemini_stream_call(
    seen: &mock_upstream::SeenRequest,
    upstream_model: &str,
    project: &str,
    bearer: &str,
) -> serde_json::Value {
    assert_eq!(seen.method, "POST");
    assert_eq!(seen.path, GEMINI_STREAM_PATH);
    assert_eq!(seen.query.as_deref(), Some("alt=sse"));
    assert_eq!(seen.authorization.as_deref(), Some(bearer));
    assert_eq!(seen.x_api_key, None, "client x-api-key never leaks");
    assert!(
        seen.user_agent
            .as_deref()
            .is_some_and(|ua| ua.starts_with("antigravity/hub/")),
        "Antigravity user agent: {:?}",
        seen.user_agent
    );
    let body: serde_json::Value = serde_json::from_slice(&seen.body).expect("upstream json");
    assert_eq!(body["model"], upstream_model);
    assert_eq!(body["project"], project);
    body
}

#[tokio::test]
async fn gemini_public_messages_usage_is_decodable_without_a_measurement() {
    for stream in [false, true] {
        let mock = MockUpstream::spawn().await;
        let proxy = Proxy::spawn_config(gemini_only_config(&mock)).await;
        let wire = gemini_sse(&[serde_json::json!({
            "candidates":[{"content":{"role":"model","parts":[{"text":"hello"}]},"finishReason":"STOP"}]
        })]);
        mock.push(ScriptedResponse::sse_plain(&wire, 11));
        let body = serde_json::json!({"model":"argon","stream":stream,"max_tokens":64,
            "messages":[{"role":"user","content":"hi"}]});
        let reply = post_messages(&reqwest::Client::new(), &proxy, &body.to_string()).await;
        assert_eq!(reply.status(), 200);
        assert_messages_usage(&reply.text().await.unwrap(), stream, 0, 0);
        let row = accounting_row(&proxy).await;
        assert!(row["tokens"].is_null());
        assert_eq!(row["priced"], false);
    }
}

/// S1 (G1-G4 through the real HTTP boundary): an alias (`argon`, `neon`), a
/// Gemini 4 level id, a bare Gemini 4 id with a client effort and the `[1m]`
/// flash id all reach Cloud Code as their resolved upstream ids, and the
/// client gets Anthropic SSE stamped with the catalog row. An alias and a
/// level id are fixed ids — the effort never moves them; only a bare family
/// (accepted, not advertised) takes its level from `output_config.effort`
/// (owner instruction 2026-11-21).
#[tokio::test]
async fn gemini_messages_ingress_streams_text_for_alias_and_window_ids() {
    for (model, effort, upstream, stamp) in [
        ("argon", None, "gemini-4-argon-high", "gemini-4-argon-high"),
        (
            "neon",
            Some("xhigh"),
            "gemini-4-neon-high",
            "gemini-4-neon-high",
        ),
        (
            "gemini-4-neon-xhigh",
            Some("low"),
            "gemini-4-neon-xhigh",
            "gemini-4-neon-xhigh",
        ),
        (
            "gemini-4-hydrogen[1m]",
            Some("low"),
            "gemini-4-hydrogen-low",
            "gemini-4-hydrogen-low",
        ),
        (
            "gemini-3.8-flash-high[1m]",
            None,
            "gemini-3.8-flash-high",
            "gemini-3.8-flash-high[1m]",
        ),
        // `gemini` names Helium High since 2026-12-27 (#348), in either
        // spelling: there is no `[1m]` twin to stamp.
        (
            "gemini",
            Some("low"),
            "gemini-helium-high",
            "gemini-helium-high",
        ),
        (
            "gemini[1m]",
            None,
            "gemini-helium-high",
            "gemini-helium-high",
        ),
    ] {
        let mock = MockUpstream::spawn().await;
        let proxy = Proxy::spawn_config(gemini_only_config(&mock)).await;
        mock.push(ScriptedResponse::sse_plain(
            &gemini_text_turn("Hello from gemini"),
            11,
        ));
        let client = reqwest::Client::new();
        let output_config = effort
            .map(|e| format!(r#","output_config":{{"effort":"{e}"}}"#))
            .unwrap_or_default();
        let body = format!(
            r#"{{"model":"{model}","max_tokens":64,"stream":true{output_config},"messages":[{{"role":"user","content":"hi"}}]}}"#
        );
        let response = post_messages(&client, &proxy, &body).await;
        assert_eq!(response.status(), 200, "{model}");
        let text = response.text().await.expect("body");
        let events = parse_anthropic_sse(&text);
        let types: Vec<&str> = events.iter().map(|(t, _)| t.as_str()).collect();
        assert_eq!(
            types,
            vec![
                "message_start",
                "content_block_start",
                "content_block_delta",
                "content_block_stop",
                "message_delta",
                "message_stop",
            ],
            "{model}: {text}"
        );
        assert_eq!(events[0].1["message"]["model"], stamp, "{model}");
        assert_eq!(events[2].1["delta"]["text"], "Hello from gemini");
        assert_eq!(events[4].1["delta"]["stop_reason"], "end_turn");
        assert_eq!(
            events[4].1["usage"]["output_tokens"], 5,
            "candidates + thoughts"
        );

        let seen = gemini_requests(&mock);
        assert_eq!(seen.len(), 1, "{model}: exactly one upstream call");
        let upstream_body =
            assert_gemini_stream_call(&seen[0], upstream, "proj-1", "Bearer at-gemini");
        assert_eq!(
            upstream_body["request"]["contents"][0]["parts"][0]["text"], "hi",
            "{model}"
        );
    }
}

/// The SSE spec allows CRLF framing (WHATWG HTML §9.2.6): a Cloud Code
/// stream terminated `\r\n\r\n` — fragmented so a terminator splits across
/// chunks — still streams text end to end on both client legs.
#[tokio::test]
async fn gemini_crlf_framed_stream_serves_text_end_to_end() {
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn_config(gemini_only_config(&mock)).await;
    let crlf_turn = gemini_text_turn("Hello over CRLF").replace("\n", "\r\n");
    assert!(crlf_turn.contains("\r\n\r\n"));
    mock.push(ScriptedResponse::sse_plain(&crlf_turn, 7));
    mock.push(ScriptedResponse::sse_plain(&crlf_turn, 5));
    let client = reqwest::Client::new();

    let response = post_messages(
        &client,
        &proxy,
        r#"{"model":"gemini","max_tokens":16,"stream":true,"messages":[{"role":"user","content":"hi"}]}"#,
    )
    .await;
    assert_eq!(response.status(), 200);
    let text = response.text().await.expect("body");
    let events = parse_anthropic_sse(&text);
    let delta = events
        .iter()
        .find(|(t, _)| t == "content_block_delta")
        .map(|(_, v)| v["delta"]["text"].clone());
    assert_eq!(delta, Some(serde_json::json!("Hello over CRLF")), "{text}");
    assert_eq!(events.last().map(|(t, _)| t.as_str()), Some("message_stop"));

    let response = post_messages(
        &client,
        &proxy,
        r#"{"model":"gemini","max_tokens":16,"messages":[{"role":"user","content":"hi"}]}"#,
    )
    .await;
    assert_eq!(response.status(), 200);
    let message: serde_json::Value = response.json().await.expect("aggregate json");
    assert_eq!(
        message["content"][0]["text"], "Hello over CRLF",
        "{message}"
    );
    assert_eq!(message["usage"]["output_tokens"], 5);
}

/// POST `body` to `/v1/messages?beta=true` the way Claude Code does (its
/// SDK-mode `User-Agent` and `x-app`, captured from Claude Code 2.1.300).
async fn post_claude_code(
    client: &reqwest::Client,
    proxy: &Proxy,
    body: &str,
) -> reqwest::Response {
    client
        .post(proxy.url("/v1/messages?beta=true"))
        .header("content-type", "application/json")
        .header("x-api-key", "client-supplied-key")
        .header("anthropic-version", "2023-06-01")
        .header("user-agent", "claude-cli/2.1.300 (external, sdk-cli)")
        .header("x-app", "cli")
        .body(body.to_string())
        .send()
        .await
        .expect("proxy reachable")
}

/// Assert `response` is llmux's local Claude Code → gemini refusal for
/// `requested` and that the mock saw ZERO requests besides the poller's
/// quota read (no stream call, no project lookup, no token refresh).
async fn assert_claude_code_gemini_refused(
    response: reqwest::Response,
    requested: &str,
    mock: &MockUpstream,
) {
    assert_eq!(response.status(), 400);
    let error: serde_json::Value = response.json().await.expect("error json");
    assert_eq!(error["type"], "error", "{error}");
    assert_eq!(error["error"]["type"], "invalid_request_error", "{error}");
    let message = error["error"]["message"].as_str().unwrap_or_default();
    assert!(message.starts_with(&format!("{requested}: ")), "{message}");
    assert!(
        message.contains("not available from Claude Code"),
        "{message}"
    );
    let seen = gemini_requests(mock);
    assert!(
        seen.is_empty(),
        "refused request reached the upstream: {seen:?}"
    );
}

/// Claude Code never reaches Antigravity: a `claude-cli/` client asking for a
/// gemini model gets a local 400 `invalid_request_error` (Claude Code does not
/// retry a 400) and the Cloud Code mock sees ZERO requests. The same body
/// without the Claude Code User-Agent is still served — the gate is keyed on
/// the client, not on the model.
#[tokio::test]
async fn gemini_refuses_claude_code_without_an_upstream_call() {
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn_config(gemini_only_config(&mock)).await;
    let client = reqwest::Client::new();
    let body = r#"{"model":"gemini","max_tokens":16,"stream":true,"messages":[{"role":"user","content":"hi"}]}"#;

    let response = post_claude_code(&client, &proxy, body).await;
    assert_claude_code_gemini_refused(response, "gemini", &mock).await;
    assert_no_inference_quote(&accounting_row(&proxy).await);

    mock.push(ScriptedResponse::sse_plain(
        &gemini_text_turn("Hello from gemini"),
        11,
    ));
    let response = post_messages(&client, &proxy, body).await;
    assert_eq!(response.status(), 200);
    assert_eq!(gemini_requests(&mock).len(), 1);
}

/// The post-lease backstop, `on_empty_group="fallback"` leg: Claude Code asks
/// for a CLAUDE model, the claude group has no account, and the fallback scan
/// lands on the only (gemini) account — the group the early gate saw was
/// `claude`, so only the backstop can refuse it. A scripted turn is queued so
/// a leak would come back 200 instead of the refusal.
#[tokio::test]
async fn gemini_refuses_claude_code_landing_on_gemini_via_fallback() {
    let mock = MockUpstream::spawn().await;
    let mut config = gemini_only_config(&mock);
    config.routing.on_empty_group = "fallback".to_string();
    let proxy = Proxy::spawn_config(config).await;
    mock.push(ScriptedResponse::sse_plain(
        &gemini_text_turn("leaked to gemini"),
        11,
    ));
    let client = reqwest::Client::new();
    let response = post_claude_code(
        &client,
        &proxy,
        r#"{"model":"claude-opus-5-5","max_tokens":16,"stream":true,"messages":[{"role":"user","content":"hi"}]}"#,
    )
    .await;
    assert_claude_code_gemini_refused(response, "claude-opus-5-5", &mock).await;
}

/// The post-lease backstop, routing-off leg: with routing disabled there is no
/// group before the lease (legacy single-slot path), so the served group comes
/// from the leased gemini credential and only the backstop can refuse it.
#[tokio::test]
async fn gemini_refuses_claude_code_landing_on_gemini_with_routing_off() {
    let mock = MockUpstream::spawn().await;
    let mut config = gemini_only_config(&mock);
    config.routing.enabled = false;
    let proxy = Proxy::spawn_config(config).await;
    mock.push(ScriptedResponse::sse_plain(
        &gemini_text_turn("leaked to gemini"),
        11,
    ));
    let client = reqwest::Client::new();
    let response = post_claude_code(
        &client,
        &proxy,
        r#"{"model":"claude-opus-5-5","max_tokens":16,"stream":true,"messages":[{"role":"user","content":"hi"}]}"#,
    )
    .await;
    assert_claude_code_gemini_refused(response, "claude-opus-5-5", &mock).await;
}

/// The gate is keyed on the client, not the endpoint: a `claude-cli/` client
/// on the Responses ingress (`POST /v1/responses`, model `gemini`) is refused
/// locally in the OpenAI error shape its client parses, with ZERO Cloud Code
/// calls. A scripted turn is queued so a leak would come back 200. The same
/// body from Codex (its own User-Agent, or none) is still served.
#[tokio::test]
async fn gemini_refuses_claude_code_on_the_responses_ingress() {
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn_config(gemini_only_config(&mock)).await;
    mock.push(ScriptedResponse::sse_plain(
        &gemini_text_turn("leaked to gemini"),
        7,
    ));
    let client = reqwest::Client::new();
    let body = serde_json::json!({"model": "gemini", "input": "hi", "stream": false});
    let send = |user_agent: Option<&'static str>| {
        let mut request = client
            .post(proxy.url("/v1/responses"))
            .bearer_auth(E2E_ADMIN_KEY)
            .json(&body);
        if let Some(user_agent) = user_agent {
            request = request.header("user-agent", user_agent);
        }
        request.send()
    };

    let response = send(Some("claude-cli/2.1.300 (external, sdk-cli)"))
        .await
        .expect("proxy reachable");
    assert_eq!(response.status(), 400);
    let error: serde_json::Value = response.json().await.expect("error json");
    assert_eq!(error["error"]["type"], "invalid_request_error", "{error}");
    let message = error["error"]["message"].as_str().unwrap_or_default();
    assert!(message.starts_with("gemini: "), "{message}");
    assert!(
        message.contains("not available from Claude Code"),
        "{message}"
    );
    let seen = gemini_requests(&mock);
    assert!(
        seen.is_empty(),
        "refused request reached the upstream: {seen:?}"
    );

    // The queued turn is still there: Codex is served by it.
    let response = send(Some("codex_cli_rs/0.50.0 (Mac OS 26.0.0; arm64)"))
        .await
        .expect("proxy reachable");
    assert_eq!(response.status(), 200);
    assert!(response
        .text()
        .await
        .expect("body")
        .contains("leaked to gemini"));
    mock.push(ScriptedResponse::sse_plain(
        &gemini_text_turn("Hello from gemini"),
        7,
    ));
    let response = send(None).await.expect("proxy reachable");
    assert_eq!(response.status(), 200);
    assert!(response
        .text()
        .await
        .expect("body")
        .contains("Hello from gemini"));
    assert_eq!(gemini_requests(&mock).len(), 2);
}

/// S2 (G5/G7 through the relay): turn 1's streamed `functionCall` signature is
/// cached by the relay's converter, and turn 2 replays it on the model turn —
/// the converter and `build_request` agree on the session id.
#[tokio::test]
async fn gemini_tool_round_trip_replays_the_streamed_signature() {
    const SIGNATURE: &str = "sig-e2e-0123456789";
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn_config(gemini_only_config(&mock)).await;
    mock.push(ScriptedResponse::sse_plain(
        &gemini_sse(&[serde_json::json!({
            "candidates": [{"content": {"role": "model", "parts": [{
                "thoughtSignature": SIGNATURE,
                "functionCall": {"name": "get_weather", "args": {"city": "Seoul"}, "id": "call_7"},
            }]}, "finishReason": "STOP"}],
            "usageMetadata": {"promptTokenCount": 20, "candidatesTokenCount": 4,
                              "totalTokenCount": 24},
            "responseId": "resp-tool",
        })]),
        13,
    ));
    mock.push(ScriptedResponse::sse_plain(
        &gemini_text_turn("Sunny, 21C"),
        13,
    ));
    let client = reqwest::Client::new();
    let tools = serde_json::json!([{"name": "get_weather", "description": "Get weather",
        "input_schema": {"type": "object", "properties": {"city": {"type": "string"}}}}]);
    let turn1 = serde_json::json!({
        "model": "gemini", "max_tokens": 256, "stream": true, "tools": tools,
        "messages": [{"role": "user", "content": "Weather in Seoul?"}],
    });
    let response = post_messages(&client, &proxy, &turn1.to_string()).await;
    assert_eq!(response.status(), 200);
    let events = parse_anthropic_sse(&response.text().await.expect("body"));
    let tool_use = events
        .iter()
        .find(|(t, v)| t == "content_block_start" && v["content_block"]["type"] == "tool_use")
        .map(|(_, v)| v["content_block"].clone())
        .expect("tool_use block");
    let client_id = tool_use["id"].as_str().expect("tool id").to_string();
    assert!(
        client_id.starts_with("toolu_gemini_"),
        "minted, never Google's call id: {client_id}"
    );
    assert_eq!(tool_use["name"], "get_weather");
    let stop = events
        .iter()
        .find(|(t, _)| t == "message_delta")
        .map(|(_, v)| v["delta"]["stop_reason"].clone());
    assert_eq!(stop, Some(serde_json::json!("tool_use")));

    let turn2 = serde_json::json!({
        "model": "gemini", "max_tokens": 256, "stream": true, "tools": tools,
        "messages": [
            {"role": "user", "content": "Weather in Seoul?"},
            {"role": "assistant", "content": [{"type": "tool_use", "id": client_id,
                "name": "get_weather", "input": {"city": "Seoul"}}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": client_id,
                "content": "Sunny, 21C"}]},
        ],
    });
    let response = post_messages(&client, &proxy, &turn2.to_string()).await;
    assert_eq!(response.status(), 200);
    let text = response.text().await.expect("body");
    assert!(text.contains("Sunny, 21C"), "{text}");

    let seen = gemini_requests(&mock);
    assert_eq!(seen.len(), 2);
    let first =
        assert_gemini_stream_call(&seen[0], "gemini-helium-high", "proj-1", "Bearer at-gemini");
    let second =
        assert_gemini_stream_call(&seen[1], "gemini-helium-high", "proj-1", "Bearer at-gemini");
    assert_eq!(
        first["request"]["sessionId"], second["request"]["sessionId"],
        "same conversation, same session"
    );
    let model_turn = &second["request"]["contents"][1];
    assert_eq!(model_turn["role"], "model");
    assert_eq!(
        model_turn["parts"][0]["thoughtSignature"], SIGNATURE,
        "the REAL streamed signature is replayed, not the dummy: {model_turn}"
    );
    assert_eq!(model_turn["parts"][0]["functionCall"]["id"], "call_7");
    assert_eq!(
        second["request"]["contents"][2]["parts"][0]["functionResponse"]["id"],
        "call_7"
    );
}

/// S3 / G9: Codex (`/v1/responses`) reaches the gemini adapter — Responses →
/// Messages → Cloud Code → Messages → Responses — never the openrouter arm.
#[tokio::test]
async fn gemini_responses_ingress_reaches_the_gemini_adapter() {
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn_config(gemini_only_config(&mock)).await;
    mock.push(ScriptedResponse::sse_plain(
        &gemini_text_turn("Hello from gemini"),
        7,
    ));
    let response = reqwest::Client::new()
        .post(proxy.url("/v1/responses"))
        .bearer_auth(E2E_ADMIN_KEY)
        .json(&serde_json::json!({
            "model": "gemini-4-argon", "input": "hi", "stream": false,
            "reasoning": {"effort": "medium"},
        }))
        .send()
        .await
        .expect("proxy reachable");
    assert_eq!(response.status(), 200);
    let text = response.text().await.expect("body");
    assert!(text.contains("Hello from gemini"), "{text}");

    let seen = gemini_requests(&mock);
    assert_eq!(seen.len(), 1, "one upstream call: {seen:?}");
    // Codex's `reasoning.effort` picks the thinking level of a bare Gemini 4
    // family id (an alias or a level id would keep its own level).
    let body = assert_gemini_stream_call(
        &seen[0],
        "gemini-4-argon-medium",
        "proj-1",
        "Bearer at-gemini",
    );
    assert_eq!(body["request"]["contents"][0]["parts"][0]["text"], "hi");
}

/// S3 + S2: Codex's two-turn tool round trip through `/v1/responses`. The
/// conversation's FIRST user text differs from its LAST, so the session id
/// must come from the translated Messages body `build_request` saw — not
/// from the ingress metadata summary (last user text) — for turn 2 to find
/// the streamed signature instead of the dummy.
#[tokio::test]
async fn gemini_responses_tool_round_trip_replays_the_streamed_signature() {
    const SIGNATURE: &str = "sig-codex-0123456789";
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn_config(gemini_only_config(&mock)).await;
    mock.push(ScriptedResponse::sse_plain(
        &gemini_sse(&[serde_json::json!({
            "candidates": [{"content": {"role": "model", "parts": [{
                "thoughtSignature": SIGNATURE,
                "functionCall": {"name": "get_weather", "args": {"city": "Seoul"}, "id": "call_7"},
            }]}, "finishReason": "STOP"}],
            "responseId": "resp-tool",
        })]),
        13,
    ));
    mock.push(ScriptedResponse::sse_plain(
        &gemini_text_turn("Sunny, 21C"),
        13,
    ));
    let tools = serde_json::json!([{"type": "function", "name": "get_weather",
        "parameters": {"type": "object", "properties": {"city": {"type": "string"}}}}]);
    let mut input = vec![
        serde_json::json!({"role": "user", "content": "You are a weather bot."}),
        serde_json::json!({"role": "assistant", "content": "Ready."}),
        serde_json::json!({"role": "user", "content": "Weather in Seoul?"}),
    ];
    let client = reqwest::Client::new();
    let send = |input: &Vec<serde_json::Value>| {
        client
            .post(proxy.url("/v1/responses"))
            .bearer_auth(E2E_ADMIN_KEY)
            .json(&serde_json::json!({"model": "gemini", "stream": false,
                                      "tools": tools, "input": input}))
            .send()
    };
    let response = send(&input).await.expect("proxy reachable");
    assert_eq!(response.status(), 200);
    let text = response.text().await.expect("body");
    let turn1: serde_json::Value = serde_json::from_str(&text).expect("turn 1 json");
    let call_id = turn1["output"]
        .as_array()
        .and_then(|items| items.iter().find(|item| item["type"] == "function_call"))
        .and_then(|item| item["call_id"].as_str())
        .unwrap_or_else(|| panic!("turn 1 surfaces the call: {text}"))
        .to_string();
    assert!(
        call_id.starts_with("toolu_gemini_"),
        "minted, never Google's call id: {call_id}"
    );

    input.push(
        serde_json::json!({"type": "function_call", "call_id": call_id,
        "name": "get_weather", "arguments": "{\"city\":\"Seoul\"}"}),
    );
    input.push(
        serde_json::json!({"type": "function_call_output", "call_id": call_id,
        "output": "Sunny, 21C"}),
    );
    let response = send(&input).await.expect("proxy reachable");
    assert_eq!(response.status(), 200);
    assert!(response.text().await.expect("body").contains("Sunny, 21C"));

    let seen = gemini_requests(&mock);
    assert_eq!(seen.len(), 2);
    let second =
        assert_gemini_stream_call(&seen[1], "gemini-helium-high", "proj-1", "Bearer at-gemini");
    let call_part = second["request"]["contents"]
        .as_array()
        .expect("contents")
        .iter()
        .flat_map(|turn| turn["parts"].as_array().cloned().unwrap_or_default())
        .find(|part| part.get("functionCall").is_some())
        .expect("replayed functionCall part");
    assert_eq!(
        call_part["thoughtSignature"], SIGNATURE,
        "the REAL streamed signature is replayed, not the dummy: {call_part}"
    );
    assert_eq!(
        call_part["functionCall"]["id"], "call_7",
        "Google's own call id goes back upstream: {call_part}"
    );
}

/// A Claude-Code-shaped gemini turn: an output cap, a thinking config, a
/// prior signed `thinking` block, and a server tool (no `input_schema`) next
/// to a real one — each something the gemini translator leaves out.
fn gemini_lossy_request(stream: bool) -> String {
    serde_json::json!({
        "model": "gemini",
        "max_tokens": 32000,
        "stream": stream,
        "thinking": {"type": "enabled", "budget_tokens": 16000},
        "tools": [
            {"name": "get_weather", "input_schema": {"type": "object"}},
            {"type": "web_search_20250305", "name": "web_search"},
        ],
        "messages": [
            {"role": "user", "content": "hi"},
            {"role": "assistant", "content": [
                {"type": "thinking", "thinking": "hmm", "signature": "sig-anthropic"},
                {"type": "text", "text": "hello"},
            ]},
            {"role": "user", "content": "again"},
        ],
    })
    .to_string()
}

/// Compatibility parity with codex/grok: a gemini request reports what the
/// translator left out in the same two headers, on both client legs.
#[tokio::test]
async fn gemini_compat_reports_omitted_fields_in_headers() {
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn_config(gemini_only_config(&mock)).await;
    mock.push(ScriptedResponse::sse_plain(&gemini_text_turn("ok"), 11));
    mock.push(ScriptedResponse::sse_plain(&gemini_text_turn("ok"), 11));
    let client = reqwest::Client::new();
    let expected: Vec<String> = ["max_tokens", "server_tools", "thinking", "thinking_config"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    for stream in [true, false] {
        let response = post_compat(&client, &proxy, &gemini_lossy_request(stream), None).await;
        assert_eq!(response.status(), 200, "stream={stream}: compat serves it");
        assert_eq!(
            header_list(&response, "x-llmux-omitted-fields"),
            expected,
            "stream={stream}"
        );
        assert_eq!(
            header_list(&response, "x-llmux-compatibility-warnings"),
            expected,
            "stream={stream}"
        );
    }
    let streams: Vec<_> = gemini_requests(&mock)
        .into_iter()
        .filter(|r| r.path == GEMINI_STREAM_PATH)
        .collect();
    assert_eq!(streams.len(), 2);
}

/// `X-Llmux-Compatibility: strict` refuses the lossy gemini request locally:
/// the same 400 shape codex answers, before any upstream call (and before
/// any refresh or project lookup).
#[tokio::test]
async fn gemini_strict_mode_refuses_a_lossy_request_without_upstream() {
    let mock = MockUpstream::spawn().await;
    // Expired token, no project: anything past the gate would refresh and
    // look the project up. The startup background refresh is switched off
    // so `token_hits` measures the request path alone.
    let mut config = gemini_config_with(&mock, gemini_account("", 0));
    config.scheduler.refresh_ahead_secs = 0;
    let proxy = Proxy::spawn_config(config).await;
    let client = reqwest::Client::new();
    let response = post_compat(&client, &proxy, &gemini_lossy_request(true), Some("strict")).await;
    assert_eq!(response.status(), 400);
    let error: serde_json::Value = response.json().await.expect("json error");
    assert_eq!(error["error"]["type"], "invalid_request_error");
    assert_eq!(
        error["error"]["message"],
        "gemini cannot serve this request without loss: \
         max_tokens, server_tools, thinking, thinking_config"
    );
    // A body the translator refuses is a 400 at the same gate — also before
    // the (expired-token) refresh and the (empty) project lookup.
    let response = post_compat(
        &client,
        &proxy,
        r#"{"model":"gemini","messages":[{"role":"user","content":[{"type":"image","source":{"type":"url","url":"https://example.com/a.png"}}]}]}"#,
        None,
    )
    .await;
    assert_eq!(response.status(), 400);
    let error: serde_json::Value = response.json().await.expect("json error");
    assert!(
        error["error"]["message"]
            .as_str()
            .is_some_and(|m| m.starts_with("messages[0].content[0].source.type")),
        "{error}"
    );
    assert!(
        gemini_requests(&mock).is_empty(),
        "no upstream call: {:?}",
        gemini_requests(&mock)
    );
    assert_eq!(mock.token_hits(), 0, "no refresh");
}

/// A faithful gemini request (nothing left out) carries neither header, in
/// compat or strict mode.
#[tokio::test]
async fn gemini_faithful_request_carries_no_compatibility_headers() {
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn_config(gemini_only_config(&mock)).await;
    mock.push(ScriptedResponse::sse_plain(&gemini_text_turn("ok"), 11));
    mock.push(ScriptedResponse::sse_plain(&gemini_text_turn("ok"), 11));
    let client = reqwest::Client::new();
    let faithful = r#"{"model":"gemini","stream":true,"temperature":0.2,"messages":[{"role":"user","content":"hi"}]}"#;
    for mode in [None, Some("strict")] {
        let response = post_compat(&client, &proxy, faithful, mode).await;
        assert_eq!(response.status(), 200, "{mode:?}");
        assert!(
            response.headers().get("x-llmux-omitted-fields").is_none()
                && response
                    .headers()
                    .get("x-llmux-compatibility-warnings")
                    .is_none(),
            "{mode:?}: {:?}",
            response.headers()
        );
    }
}

/// S1 step 6: a Plus account asking for Argon gets 404 NOT_FOUND from Cloud
/// Code. The client sees an Anthropic error with the upstream status naming
/// `gemini upstream`, and the account is NOT benched (a model gate is not an
/// account fault).
#[tokio::test]
async fn gemini_404_surfaces_as_anthropic_error_without_benching() {
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn_config(gemini_only_config(&mock)).await;
    mock.push(ScriptedResponse::ClientError {
        status: 404,
        body: r#"{"error":{"code":404,"message":"Requested entity was not found.","status":"NOT_FOUND"}}"#
            .to_string(),
    });
    let client = reqwest::Client::new();
    let response = post_messages(
        &client,
        &proxy,
        r#"{"model":"argon","max_tokens":16,"stream":true,"messages":[{"role":"user","content":"hi"}]}"#,
    )
    .await;
    assert_eq!(response.status(), 404);
    let error: serde_json::Value = response.json().await.expect("json error");
    assert_eq!(error["type"], "error");
    assert_eq!(error["error"]["type"], "api_error");
    let message = error["error"]["message"].as_str().expect("message");
    assert!(
        message.starts_with("gemini upstream: ") && message.contains("NOT_FOUND"),
        "{message}"
    );
    assert_eq!(gemini_requests(&mock).len(), 1);
    assert!(
        proxy.pool.snapshot().accounts[0].healthy,
        "404 never benches"
    );
}

/// S1 step 4 + S5 (G8 through the relay): an imported account — no project,
/// token about to expire — refreshes first, then resolves its project with
/// ONE `loadCodeAssist` (carrying the refreshed token), persists it, and the
/// request goes out on that project.
#[tokio::test]
async fn gemini_empty_project_refreshes_then_resolves_and_persists_once() {
    let mock = MockUpstream::spawn().await;
    let mut config = gemini_config_with(&mock, gemini_account("", epoch_ms_now() + 60_000));
    // Request-time refresh only: the startup background-refresh tick would
    // otherwise race the request for the same expiring token (both paths
    // converge, but the test pins the request path's ordering).
    config.scheduler.refresh_ahead_secs = 0;
    let proxy = Proxy::spawn_config(config).await;
    mock.push(ScriptedResponse::ok(
        r#"{"cloudaicompanionProject":"proj-lazy","currentTier":{"id":"standard-tier"}}"#,
    ));
    mock.push(ScriptedResponse::sse_plain(&gemini_text_turn("ok"), 9));
    let client = reqwest::Client::new();
    let response = post_messages(
        &client,
        &proxy,
        r#"{"model":"gemini","max_tokens":16,"stream":true,"messages":[{"role":"user","content":"hi"}]}"#,
    )
    .await;
    assert_eq!(response.status(), 200);
    assert!(response.text().await.expect("body").contains("ok"));

    assert_eq!(
        mock.token_hits(),
        1,
        "the expiring token was refreshed once"
    );
    let seen = gemini_requests(&mock);
    let lookups: Vec<_> = seen
        .iter()
        .filter(|r| r.path == "/v1internal:loadCodeAssist")
        .collect();
    assert_eq!(lookups.len(), 1, "exactly one project lookup: {seen:?}");
    assert_eq!(
        lookups[0].authorization.as_deref(),
        Some("Bearer at-refreshed"),
        "the lookup runs AFTER the refresh"
    );
    let streams: Vec<_> = seen
        .iter()
        .filter(|r| r.path == GEMINI_STREAM_PATH)
        .collect();
    assert_eq!(streams.len(), 1);
    assert_gemini_stream_call(
        streams[0],
        "gemini-helium-high",
        "proj-lazy",
        "Bearer at-refreshed",
    );

    // Persisted: the next daemon start does not look it up again.
    let on_disk = config::load_path(&proxy.config_path).expect("config");
    match &on_disk.accounts[0].credential {
        AccountCredential::Gemini {
            project_id,
            access_token,
            email,
            ..
        } => {
            assert_eq!(project_id, "proj-lazy");
            assert_eq!(access_token, MockUpstream::REFRESHED_ACCESS_TOKEN);
            assert_eq!(email, "g@example.com", "identity survives");
        }
        other => panic!("expected a gemini credential, got {other:?}"),
    }
}

/// A gemini 401 gets ONE forced refresh and a retry (Google access tokens
/// live ~1h), instead of a sticky bench until re-login.
#[tokio::test]
async fn gemini_401_refreshes_once_and_retries() {
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn_config(gemini_only_config(&mock)).await;
    mock.push(ScriptedResponse::AuthRejected);
    mock.push(ScriptedResponse::sse_plain(
        &gemini_text_turn("refreshed"),
        9,
    ));
    let client = reqwest::Client::new();
    let response = post_messages(
        &client,
        &proxy,
        r#"{"model":"gemini","max_tokens":16,"stream":true,"messages":[{"role":"user","content":"hi"}]}"#,
    )
    .await;
    assert_eq!(response.status(), 200);
    assert!(response.text().await.expect("body").contains("refreshed"));
    assert_eq!(mock.token_hits(), 1, "exactly one forced refresh");
    let streams: Vec<_> = gemini_requests(&mock)
        .into_iter()
        .filter(|r| r.path == GEMINI_STREAM_PATH)
        .collect();
    assert_eq!(streams.len(), 2);
    assert_eq!(
        streams[0].authorization.as_deref(),
        Some("Bearer at-gemini")
    );
    assert_eq!(
        streams[1].authorization.as_deref(),
        Some("Bearer at-refreshed"),
        "the retry carries the refreshed token"
    );
    assert!(proxy.pool.snapshot().accounts[0].healthy);
    let on_disk = config::load_path(&proxy.config_path).expect("config");
    match &on_disk.accounts[0].credential {
        AccountCredential::Gemini {
            access_token,
            project_id,
            email,
            ..
        } => {
            assert_eq!(access_token, MockUpstream::REFRESHED_ACCESS_TOKEN);
            assert_eq!(project_id, "proj-1", "project survives a refresh");
            assert_eq!(email, "g@example.com", "identity survives a refresh");
        }
        other => panic!("expected a gemini credential, got {other:?}"),
    }
}

/// Background refresh: a gemini token with ~1h left sits inside the 7h
/// window but outside the gemini one (20 min), so the anthropic account that
/// IS due gets the pass instead of being starved by the shorter-lived token.
#[tokio::test]
async fn background_refresh_gemini_window_does_not_starve_other_accounts() {
    let mock = MockUpstream::spawn().await;
    let now = epoch_ms_now();
    let mut config = gemini_config_with(&mock, gemini_account("proj-1", now + 3_600_000));
    config
        .accounts
        .push(oauth_account_expiring("a", "at-old", now + 3 * 3_600_000));
    let proxy = Proxy::spawn_config(config).await;

    let mut refreshed = false;
    for _ in 0..200 {
        let on_disk = config::load_path(&proxy.config_path).expect("config");
        if matches!(
            &on_disk.accounts[1].credential,
            AccountCredential::Oauth { access_token, .. }
                if access_token == MockUpstream::REFRESHED_ACCESS_TOKEN
        ) {
            refreshed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(refreshed, "the anthropic account got the background pass");
    assert_eq!(mock.token_hits(), 1, "one refresh per pass");
    let on_disk = config::load_path(&proxy.config_path).expect("config");
    match &on_disk.accounts[0].credential {
        AccountCredential::Gemini { access_token, .. } => {
            assert_eq!(access_token, "at-gemini", "gemini outside its window");
        }
        other => panic!("expected a gemini credential, got {other:?}"),
    }
}

/// The project lookup failing is a 502 naming the step, never a bench; a
/// count_tokens request (local estimate) never triggers the lookup.
#[tokio::test]
async fn gemini_project_lookup_failure_is_502_naming_the_step() {
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn_config(gemini_config_with(
        &mock,
        gemini_account("", far_future_ms()),
    ))
    .await;
    // count_tokens is a local estimate: no project lookup for it.
    let response = reqwest::Client::new()
        .post(proxy.url("/v1/messages/count_tokens"))
        .header("content-type", "application/json")
        .body(r#"{"model":"gemini","messages":[{"role":"user","content":"hi"}]}"#)
        .send()
        .await
        .expect("proxy reachable");
    assert_eq!(response.status(), 200);
    assert!(
        gemini_requests(&mock).is_empty(),
        "count_tokens never looks the project up"
    );
    mock.push(ScriptedResponse::ClientError {
        status: 403,
        body: r#"{"error":{"code":403,"message":"denied","status":"PERMISSION_DENIED"}}"#
            .to_string(),
    });
    let client = reqwest::Client::new();
    let response = post_messages(
        &client,
        &proxy,
        r#"{"model":"gemini","max_tokens":16,"messages":[{"role":"user","content":"hi"}]}"#,
    )
    .await;
    assert_eq!(response.status(), 502);
    let error: serde_json::Value = response.json().await.expect("json error");
    assert_eq!(
        error["error"]["message"],
        "gemini project lookup (loadCodeAssist) failed: 403 Forbidden"
    );
    let seen = gemini_requests(&mock);
    assert!(
        seen.iter().all(|r| r.path != GEMINI_STREAM_PATH),
        "no stream call without a project: {seen:?}"
    );
    assert!(proxy.pool.snapshot().accounts[0].healthy, "never benched");
}

/// S7.1 (G13): a 429 whose wait is stated ONLY in `RetryInfo.retryDelay`
/// (no `retry-after` header, no "after Ns" text) waits that long on the same
/// account — rounded up to 1s — and the retry is served. Without the body
/// parse this would take the no-retry-after path (8s heuristic park).
#[tokio::test]
async fn gemini_429_retry_info_waits_the_stated_delay_then_serves() {
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn_config(gemini_only_config(&mock)).await;
    mock.push(ScriptedResponse::ClientError {
        status: 429,
        body: serde_json::json!({"error": {
            "code": 429,
            "status": "RESOURCE_EXHAUSTED",
            "message": "Resource has been exhausted.",
            "details": [
                {"@type": "type.googleapis.com/google.rpc.RetryInfo", "retryDelay": "0.2s"},
                {"@type": "type.googleapis.com/google.rpc.ErrorInfo",
                 "reason": "RATE_LIMIT_EXCEEDED", "domain": "cloudcode-pa.googleapis.com"},
            ],
        }})
        .to_string(),
    });
    mock.push(ScriptedResponse::sse_plain(
        &gemini_text_turn("after wait"),
        9,
    ));
    let client = reqwest::Client::new();
    let started = std::time::Instant::now();
    let response = post_messages(
        &client,
        &proxy,
        r#"{"model":"gemini","max_tokens":16,"stream":true,"messages":[{"role":"user","content":"hi"}]}"#,
    )
    .await;
    assert_eq!(response.status(), 200);
    assert!(response.text().await.expect("body").contains("after wait"));
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_secs(1),
        "0.2s rounds UP to a 1s wait: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "the stated delay, not the 8s heuristic park: {elapsed:?}"
    );
    let streams: Vec<_> = gemini_requests(&mock)
        .into_iter()
        .filter(|r| r.path == GEMINI_STREAM_PATH)
        .collect();
    assert_eq!(streams.len(), 2, "429, then the served retry");
}

/// S7.2 (G13b): QUOTA_EXHAUSTED with no delay parks the account ~1h
/// (estimated); with no other gemini account the client is told to come
/// back in about an hour.
#[tokio::test]
async fn gemini_429_quota_exhausted_parks_an_estimated_hour() {
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn_config(gemini_only_config(&mock)).await;
    mock.push(ScriptedResponse::ClientError {
        status: 429,
        body: serde_json::json!({"error": {
            "code": 429,
            "status": "RESOURCE_EXHAUSTED",
            "message": "Resource has been exhausted.",
            "details": [{"@type": "type.googleapis.com/google.rpc.ErrorInfo",
                         "reason": "QUOTA_EXHAUSTED", "domain": "cloudcode-pa.googleapis.com"}],
        }})
        .to_string(),
    });
    let client = reqwest::Client::new();
    let response = post_messages(
        &client,
        &proxy,
        r#"{"model":"gemini","max_tokens":16,"messages":[{"role":"user","content":"hi"}]}"#,
    )
    .await;
    assert_eq!(response.status(), 429);
    let retry_after: u64 = response
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse().ok())
        .expect("retry-after header");
    assert!(
        (3_500..=3_600).contains(&retry_after),
        "estimated ~1h park: {retry_after}"
    );
    let streams: Vec<_> = gemini_requests(&mock)
        .into_iter()
        .filter(|r| r.path == GEMINI_STREAM_PATH)
        .collect();
    assert_eq!(streams.len(), 1, "parked, not retried");
}

/// Grok's used-up free allowance is a 429 that names its rolling 24-hour window
/// only in the text (docs/grok/spec.md §R1): the account rests for a day.
#[tokio::test]
async fn grok_429_free_usage_exhausted_parks_a_day() {
    let mock = MockUpstream::spawn().await;
    let mut config = routing_config(&mock, vec![grok_routing_account(&mock)], "error");
    config.grok.upstream = mock.base_url();
    let proxy = Proxy::spawn_config(config).await;
    mock.push(ScriptedResponse::ClientError {
        status: 429,
        body: r#"{"code":"subscription:free-usage-exhausted","error":"You have exhausted your included free usage. Usage resets over a rolling 24-hour window."}"#.into(),
    });
    let ask = r#"{"model":"grok-4.7","max_tokens":16,"messages":[{"role":"user","content":"hi"}]}"#;
    let client = reqwest::Client::new();
    for _ in 0..2 {
        let response = post_messages(&client, &proxy, ask).await;
        assert_eq!(response.status(), 429);
        let wait = response.headers()["retry-after"].to_str().expect("text");
        let wait: u64 = wait.parse().expect("seconds");
        assert!((86_300..=86_400).contains(&wait), "{wait}");
    }
    assert_eq!(mock.seen().len(), 1, "resting, not asked again");
}

/// S7.3 (G14): a 403 naming the Terms of Service benches the account; the
/// client still gets the wrapped upstream error. A plain 403 does not bench.
#[tokio::test]
async fn gemini_403_tos_benches_but_plain_403_does_not() {
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn_config(gemini_only_config(&mock)).await;
    let client = reqwest::Client::new();
    let body = r#"{"model":"gemini","max_tokens":16,"messages":[{"role":"user","content":"hi"}]}"#;

    mock.push(ScriptedResponse::ClientError {
        status: 403,
        body: r#"{"error":{"code":403,"message":"The caller does not have permission","status":"PERMISSION_DENIED"}}"#
            .to_string(),
    });
    let response = post_messages(&client, &proxy, body).await;
    assert_eq!(response.status(), 403);
    assert!(
        proxy.pool.snapshot().accounts[0].healthy,
        "a plain 403 is a relayed error, not a bench"
    );

    mock.push(ScriptedResponse::ClientError {
        status: 403,
        body: r#"{"error":{"code":403,"message":"This service has been disabled in this account for violation of Terms of Service.","status":"PERMISSION_DENIED"}}"#
            .to_string(),
    });
    let response = post_messages(&client, &proxy, body).await;
    assert_eq!(response.status(), 403);
    let error: serde_json::Value = response.json().await.expect("json error");
    let message = error["error"]["message"].as_str().expect("message");
    assert!(
        message.starts_with("gemini upstream: ") && message.contains("Terms of Service"),
        "{message}"
    );
    assert!(
        !proxy.pool.snapshot().accounts[0].healthy,
        "a ToS suspension benches the account"
    );
    let account = status_account(&proxy, "gemini:g@example.com").await;
    assert_eq!(account["status"], "auth_failed", "{account}");
    assert_eq!(account["auth_failure_status"], 403, "{account}");
}

// ---------------------------------------------------------------------------
// 15. Responses compatibility policy (codex + grok)
// ---------------------------------------------------------------------------
//
// One policy, two flavors: everything asserted here is required of BOTH
// Responses-family backends, so each scenario is driven twice. The only
// deliberate divergences are the ones the contract names (`max_tokens`:
// omitted for codex, mapped-with-a-semantics-warning for grok), and those are
// passed in as expectations rather than forked into separate scenarios.

/// A 1×1 PNG (the smallest valid one) — a real decodable image, so the
/// validator's base64/MIME/size checks see truth rather than a placeholder.
const COMPAT_PNG_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

/// A synthetic 4×3 lossless WebP (no user data, no capture). llmux never
/// parses this one — both gateways answered 200 to a WebP (live probes
/// 2026-09-17), so the assertion is that these exact bytes arrive upstream.
/// It is a REAL WebP rather than a stand-in blob precisely so that a stray
/// decode-and-re-encode would change the payload and fail.
const COMPAT_WEBP_B64: &str = "UklGRmAAAABXRUJQVlA4TFQAAAAvA4AAEF+gkI0kaHbvUTih81daDQVt20jez5/NsTsDAZKgVlf6v1AzbduYWqH1m8Z39wIAjwrhQxBVOd29VXJ3n38eEASQUCUQ0QrL7LBpRP8Dsxc=";

/// A synthetic 4×3 **static** GIF with palette index 0 declared transparent
/// (no user data, no capture). Codex takes it verbatim; grok refuses the
/// format, so llmux re-encodes it and the wire payload must decode back to
/// [`COMPAT_GIF_PIXELS`] exactly — which is what separates a conversion from
/// a MIME relabel.
///
/// ```python
/// from PIL import Image
/// pal = [(0,0,0),(255,0,0),(0,255,0),(0,0,255),(255,255,0),(0,255,255),
///        (255,0,255),(255,255,255),(16,32,48),(200,100,50),(9,9,9),(7,8,9)]
/// im = Image.new("P", (4, 3))
/// im.putpalette([c for rgb in pal for c in rgb] + [0] * (768 - 3 * len(pal)))
/// im.putdata([1, 2, 3, 4, 0, 6, 7, 8, 9, 10, 11, 5])
/// im.save("static.gif", format="GIF", transparency=0)
/// ```
const COMPAT_GIF_B64: &str = "R0lGODlhBAADAIMAAAAAAP8AAAD/AAAA////AAD///8A/////xAgMMhkMgkJCQcICQAAAAAAAAAAAAAAACH5BAEAAAAALAAAAAAEAAMAAAgQAAMIGEAAgIEDCBIoWFAgIAA7";

/// The RGBA pixels [`COMPAT_GIF_B64`] encodes, row-major, as Pillow reads them
/// back. The transparent sample is `[0, 0, 0, 0]`: a conversion that dropped,
/// flattened or premultiplied the alpha channel fails here instead of reaching
/// a user.
const COMPAT_GIF_PIXELS: [[u8; 4]; 12] = [
    [255, 0, 0, 255],
    [0, 255, 0, 255],
    [0, 0, 255, 255],
    [255, 255, 0, 255],
    [0, 0, 0, 0],
    [255, 0, 255, 255],
    [255, 255, 255, 255],
    [16, 32, 48, 255],
    [200, 100, 50, 255],
    [9, 9, 9, 255],
    [7, 8, 9, 255],
    [0, 255, 255, 255],
];

/// A synthetic 2-frame animated GIF (2×2). One PNG cannot carry two frames, so
/// on grok — the flavor that converts — llmux must refuse it rather than
/// forward frame 0 as if it were the whole image.
///
/// ```python
/// from PIL import Image
/// pal = [255, 0, 0, 0, 255, 0] + [0] * 762
/// a = Image.new("P", (2, 2)); a.putpalette(pal); a.putdata([0, 1, 0, 1])
/// b = Image.new("P", (2, 2)); b.putpalette(pal); b.putdata([1, 0, 1, 0])
/// a.save("anim.gif", format="GIF", save_all=True, append_images=[b],
///        duration=100, loop=0)
/// ```
const COMPAT_ANIMATED_GIF_B64: &str = "R0lGODlhAgACAIEAAP8AAAD/AAAAAAAAACH/C05FVFNDQVBFMi4wAwEAAAAh+QQACgAAACwAAAAAAgACAAAIBgABBBAYEAAh+QQBCgACACwAAAAAAgACAIH/AAAA/wAAAAAAAAAIBgADABAYEAA7";

/// Minimal Responses SSE: one text delta, then completion with usage. Enough
/// for a 200 on either leg (stream or aggregate) without dragging tool-call
/// bookkeeping into scenarios that are about the REQUEST side.
const COMPAT_RESPONSES_SSE: &str = concat!(
    "event: response.created\n",
    r#"data: {"type":"response.created","response":{"id":"resp_compat"}}"#,
    "\n\n",
    "event: response.output_item.added\n",
    r#"data: {"type":"response.output_item.added","item":{"type":"message","role":"assistant"}}"#,
    "\n\n",
    "event: response.output_text.delta\n",
    r#"data: {"type":"response.output_text.delta","delta":"red"}"#,
    "\n\n",
    "event: response.output_item.done\n",
    r#"data: {"type":"response.output_item.done","item":{"type":"message"}}"#,
    "\n\n",
    "event: response.completed\n",
    r#"data: {"type":"response.completed","response":{"id":"resp_compat","usage":{"input_tokens":11,"output_tokens":2}}}"#,
    "\n\n",
);

#[path = "e2e/coding_turns.rs"]
mod coding_turns;

/// The Responses-family backends the compatibility policy covers.
#[derive(Clone, Copy, Debug)]
enum CompatFlavor {
    Codex,
    Grok,
}

impl CompatFlavor {
    fn account_name(self) -> &'static str {
        match self {
            Self::Codex => "cx",
            Self::Grok => "gk",
        }
    }

    /// Account with a token that never enters any refresh window.
    fn account(self, mock: &MockUpstream) -> AccountConfig {
        self.account_expiring(mock, far_future_ms())
    }

    fn account_expiring(self, mock: &MockUpstream, expires_at_ms: u64) -> AccountConfig {
        let name = self.account_name().to_string();
        let credential = match self {
            Self::Codex => AccountCredential::Codex {
                account_id: "acct-compat".into(),
                access_token: "at-compat".into(),
                refresh_token: "rt-compat".into(),
                expires_at_ms,
                last_refresh_ms: None,
            },
            Self::Grok => AccountCredential::Grok {
                subject: "sub-compat".into(),
                access_token: "at-compat".into(),
                refresh_token: "rt-compat".into(),
                expires_at_ms,
                token_endpoint: format!("{}/v1/oauth/token", mock.base_url()),
                last_refresh_ms: None,
            },
        };
        AccountConfig { name, credential }
    }

    /// Single-account config with this flavor's upstream pointed at the mock.
    fn config(self, mock: &MockUpstream) -> Config {
        self.config_with(mock, self.account(mock))
    }

    fn config_with(self, mock: &MockUpstream, account: AccountConfig) -> Config {
        let mut config = Config {
            upstream: mock.base_url(),
            accounts: vec![account],
            ..Default::default()
        };
        config.codex.upstream = mock.base_url();
        config.codex.token_url = format!("{}/v1/oauth/token", mock.base_url());
        config.grok.upstream = mock.base_url();
        // Same reason as `codex_config`: these exercise the provider through
        // the legacy overflow path with a single-flavor pool.
        config.routing.enabled = false;
        config
    }

    /// Config whose token is inside the request-time refresh window (5 min)
    /// while the BACKGROUND refresher is switched off — so any token-endpoint
    /// hit can only have come from the forward path. This is what makes
    /// "rejected BEFORE the credential refresh" observable from outside.
    fn config_expiring(self, mock: &MockUpstream) -> Config {
        let account = self.account_expiring(mock, epoch_ms_now() + 60_000);
        let mut config = self.config_with(mock, account);
        config.scheduler.refresh_ahead_secs = 0;
        config
    }
}

/// Claude Code can try an announced tool even when its JSON never parses.
/// A capped turn may expose only calls positively confirmed by the provider.
#[tokio::test]
async fn claude_code_never_sees_an_interrupted_tool_or_loses_its_confirmed_sibling() {
    use serde_json::json;
    let client = reqwest::Client::new();
    let body = json!({"model":"claude-sonnet-4-5", "stream":true,
        "messages":[{"role":"user","content":"Check the samples."}],
        "tools":[{"name":"Read","input_schema":{"type":"object"}}],
        "safeguards":[{"type":"dangerous_tool_use"}]})
    .to_string();
    for flavor in [CompatFlavor::Codex, CompatFlavor::Grok] {
        let mock = MockUpstream::spawn().await;
        let proxy = Proxy::spawn_config(flavor.config(&mock)).await;
        for provisional in [false, true] {
            let mut frames = vec![json!({"type":"response.output_item.added","output_index":0,
                    "item":{"type":"function_call","id":"a","name":"Read","call_id":"cut","arguments":""}})];
            if provisional {
                frames.extend([
                    json!({"type":"response.function_call_arguments.delta","item_id":"a","delta":"{\"file"}),
                    json!({"type":"response.function_call_arguments.done","item_id":"a","arguments":r#"{"file_path":"x"}"#}),
                    json!({"type":"response.output_item.done","item":{"type":"function_call","id":"a"}}),
                ]);
            }
            frames.extend([
                json!({"type":"response.output_item.done","output_index":1,
                    "item":{"type":"function_call","id":"b","name":"Read","call_id":"ok",
                        "status":"completed","arguments":r#"{"file_path":"y"}"#}}),
                json!({"type":"response.output_text.delta","output_index":2,"delta":"partial"}),
                json!({"type":"response.incomplete","response":{"status":"incomplete",
                    "incomplete_details":{"reason":"max_output_tokens"},"usage":{"input_tokens":21,"output_tokens":9}}}),
            ]);
            let wire: String = frames
                .iter()
                .map(|frame| format!("data: {frame}\n\n"))
                .collect();
            mock.push(ScriptedResponse::sse_plain(&wire, 13));
            let res = post_claude_code(&client, &proxy, &body).await;
            assert_eq!(res.status(), 200);
            let events = parse_anthropic_sse(&res.text().await.unwrap());
            let blocks: Vec<_> = events
                .iter()
                .filter(|(t, _)| t == "content_block_start")
                .map(|(_, v)| &v["content_block"])
                .collect();
            assert_eq!(blocks.len(), 2, "{flavor:?}: {events:?}");
            assert_eq!(blocks[0]["id"], "ok");
            assert_eq!(blocks[1]["type"], "text");
            assert_eq!(events[2].1["delta"]["partial_json"], r#"{"file_path":"y"}"#);
            assert_eq!(events[5].1["delta"]["text"], "partial");
            let delta = &events[7].1;
            assert_eq!(delta["delta"]["stop_reason"], "max_tokens");
            assert_eq!(delta["usage"]["output_tokens"], 9);
            assert_eq!(
                delta["delta"]["safeguard_results"][0]["status"]["tool_uses"],
                json!({"ok":{"type":"unavailable","reason":"unsupported"}})
            );
            assert_eq!(events.last().unwrap().0, "message_stop");
        }
    }
}

/// POST `/v1/messages` with an optional `x-llmux-compatibility` mode header.
async fn post_compat(
    client: &reqwest::Client,
    proxy: &Proxy,
    body: &str,
    mode: Option<&str>,
) -> reqwest::Response {
    let mut request = client
        .post(proxy.url("/v1/messages"))
        .header("content-type", "application/json")
        .header("anthropic-version", "2023-06-01")
        .body(body.to_string());
    if let Some(mode) = mode {
        request = request.header("x-llmux-compatibility", mode);
    }
    request.send().await.expect("proxy reachable")
}

async fn post_count_tokens(
    client: &reqwest::Client,
    proxy: &Proxy,
    body: &str,
) -> reqwest::Response {
    client
        .post(proxy.url("/v1/messages/count_tokens"))
        .header("content-type", "application/json")
        .body(body.to_string())
        .send()
        .await
        .expect("proxy reachable")
}

fn header_value(response: &reqwest::Response, name: &str) -> Option<String> {
    response
        .headers()
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
}

/// A comma-separated compatibility header as a list (`None` → empty).
fn header_list(response: &reqwest::Response, name: &str) -> Vec<String> {
    header_value(response, name)
        .map(|v| {
            v.split(',')
                .map(|p| p.trim().to_string())
                .filter(|p| !p.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

/// Every `input[].content[]` part of an upstream Responses body, flattened in
/// wire order — the shape-independent way to assert "text then image".
fn upstream_content_parts(upstream: &serde_json::Value) -> Vec<serde_json::Value> {
    upstream["input"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.get("content").and_then(|c| c.as_array()))
                .flat_map(|parts| parts.iter().cloned())
                .collect()
        })
        .unwrap_or_default()
}

/// The client request every "supported content" scenario sends: a user turn
/// of text THEN an image, a named tool choice with parallel use disabled, and
/// a `max_tokens` the two flavors must treat differently.
fn compat_image_request(stream: bool) -> String {
    serde_json::json!({
        "model": "claude-sonnet-4-5",
        "max_tokens": 256,
        "stream": stream,
        "messages": [{
            "role": "user",
            "content": [
                {"type": "text", "text": "what color?"},
                {"type": "image", "source": {
                    "type": "base64", "media_type": "image/png", "data": COMPAT_PNG_B64
                }},
            ],
        }],
        "tools": [{
            "name": "report_color",
            "description": "Report the color",
            "input_schema": {"type": "object", "properties": {"color": {"type": "string"}}},
        }],
        "tool_choice": {"type": "tool", "name": "report_color", "disable_parallel_tool_use": true},
    })
    .to_string()
}

/// Contract §1/§2/§3: a user image and a named tool choice reach the upstream
/// intact (ordering preserved, image as a `data:` URL, flat function
/// selector, parallel use inverted), and `max_tokens` lands per flavor —
/// omitted for codex, mapped to `max_output_tokens` for grok.
async fn compat_forwards_image_and_tool_choice(
    flavor: CompatFlavor,
    expected_max_output_tokens: Option<u64>,
) {
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::sse_plain(COMPAT_RESPONSES_SSE, 17));
    let proxy = Proxy::spawn_config(flavor.config(&mock)).await;

    let client = reqwest::Client::new();
    let response = post_compat(&client, &proxy, &compat_image_request(false), None).await;
    assert_eq!(response.status(), 200, "{flavor:?} serves the image turn");

    let seen = mock.seen();
    assert_eq!(seen.len(), 1, "{flavor:?} made exactly one upstream call");
    assert_eq!(seen[0].path, "/responses");
    let upstream: serde_json::Value = serde_json::from_slice(&seen[0].body).expect("upstream json");

    let parts = upstream_content_parts(&upstream);
    let kinds: Vec<&str> = parts
        .iter()
        .filter_map(|p| p["type"].as_str())
        .filter(|t| *t == "input_text" || *t == "input_image")
        .collect();
    assert_eq!(
        kinds,
        vec!["input_text", "input_image"],
        "text/image ORDER preserved: {upstream}"
    );
    let image = parts
        .iter()
        .find(|p| p["type"] == "input_image")
        .expect("input_image part");
    assert_eq!(
        image["image_url"].as_str(),
        Some(format!("data:image/png;base64,{COMPAT_PNG_B64}").as_str()),
        "image rides as a data URL: {image}"
    );

    assert_eq!(
        upstream["tool_choice"],
        serde_json::json!({"type": "function", "name": "report_color"}),
        "named tool choice becomes the flat function selector: {upstream}"
    );
    assert_eq!(
        upstream["parallel_tool_calls"], false,
        "disable_parallel_tool_use inverts: {upstream}"
    );
    match expected_max_output_tokens {
        Some(cap) => assert_eq!(
            upstream["max_output_tokens"].as_u64(),
            Some(cap),
            "{flavor:?} maps max_tokens exactly: {upstream}"
        ),
        None => assert!(
            upstream.get("max_output_tokens").is_none(),
            "{flavor:?} omits the unsupported output cap: {upstream}"
        ),
    }
}

#[tokio::test]
async fn compatibility_codex_forwards_image_and_tool_choice_without_output_cap() {
    compat_forwards_image_and_tool_choice(CompatFlavor::Codex, None).await;
}

#[tokio::test]
async fn compatibility_grok_forwards_image_and_tool_choice_with_mapped_output_cap() {
    compat_forwards_image_and_tool_choice(CompatFlavor::Grok, Some(256)).await;
}

/// The bytes behind a `data:image/png;base64,…` URL. The prefix assertion is
/// half the point: a relabelled GIF would still be `image/png` in the URL,
/// which is why the caller then decodes the pixels.
fn decode_png_data_url(url: &str) -> Vec<u8> {
    use base64::Engine as _;
    let payload = url
        .strip_prefix("data:image/png;base64,")
        .unwrap_or_else(|| panic!("expected a png data URL, got {}", &url[..url.len().min(48)]));
    base64::engine::general_purpose::STANDARD
        .decode(payload)
        .expect("the data URL carries valid base64")
}

/// Assert the wire bytes really are the GIF fixture re-encoded as PNG: the
/// PNG signature, the fixture's dimensions, and every pixel (alpha included)
/// byte-for-byte. This is what separates a conversion from a MIME relabel.
fn assert_is_the_fixture_png(bytes: &[u8]) {
    assert_eq!(
        bytes.get(..8),
        Some(b"\x89PNG\r\n\x1a\n".as_slice()),
        "the forwarded payload starts with the PNG signature"
    );
    let decoded = image::load_from_memory_with_format(bytes, image::ImageFormat::Png)
        .expect("the forwarded payload decodes as PNG");
    let rgba = decoded.to_rgba8();
    assert_eq!(
        rgba.dimensions(),
        (4, 3),
        "the fixture's dimensions survive"
    );
    let seen: Vec<[u8; 4]> = rgba.pixels().map(|pixel| pixel.0).collect();
    assert_eq!(
        seen,
        COMPAT_GIF_PIXELS.to_vec(),
        "every pixel and its alpha survive the GIF→PNG conversion"
    );
}

/// A client turn of text THEN one base64 image — the shape Claude Code sends
/// when the user pastes a screenshot.
fn compat_one_image_request(media_type: &str, data: &str) -> String {
    serde_json::json!({
        "model": "claude-sonnet-4-5",
        "max_tokens": 256,
        "messages": [{
            "role": "user",
            "content": [
                {"type": "text", "text": "what color?"},
                {"type": "image", "source": {
                    "type": "base64", "media_type": media_type, "data": data
                }},
            ],
        }],
    })
    .to_string()
}

/// The single `input_image` data URL an upstream body carries, after checking
/// that the text still precedes it.
fn compat_forwarded_image_url(upstream: &serde_json::Value) -> String {
    let parts = upstream_content_parts(upstream);
    let kinds: Vec<&str> = parts
        .iter()
        .filter_map(|p| p["type"].as_str())
        .filter(|t| *t == "input_text" || *t == "input_image")
        .collect();
    assert_eq!(
        kinds,
        vec!["input_text", "input_image"],
        "text/image ORDER preserved: {upstream}"
    );
    parts
        .iter()
        .find(|p| p["type"] == "input_image")
        .and_then(|p| p["image_url"].as_str())
        .expect("input_image data URL")
        .to_string()
}

/// Contract §R1a: a media type the flavor's gateway accepts goes upstream
/// **byte-for-byte** — same media type, same base64. llmux decoding an image
/// the backend would have taken as-is is work that can only lose fidelity.
async fn compat_forwards_image_verbatim(flavor: CompatFlavor, media_type: &str, data: &str) {
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::sse_plain(COMPAT_RESPONSES_SSE, 17));
    let proxy = Proxy::spawn_config(flavor.config(&mock)).await;

    let client = reqwest::Client::new();
    let body = compat_one_image_request(media_type, data);
    let response = post_compat(&client, &proxy, &body, None).await;
    assert_eq!(
        response.status(),
        200,
        "{flavor:?} serves the {media_type} turn"
    );

    let seen = mock.seen();
    assert_eq!(seen.len(), 1, "{flavor:?} made exactly one upstream call");
    let upstream: serde_json::Value = serde_json::from_slice(&seen[0].body).expect("upstream json");
    assert_eq!(
        compat_forwarded_image_url(&upstream),
        format!("data:{media_type};base64,{data}"),
        "{flavor:?} forwards the {media_type} payload untouched"
    );
}

#[tokio::test]
async fn compatibility_codex_forwards_webp_verbatim_on_the_wire() {
    compat_forwards_image_verbatim(CompatFlavor::Codex, "image/webp", COMPAT_WEBP_B64).await;
}

#[tokio::test]
async fn compatibility_grok_forwards_webp_verbatim_on_the_wire() {
    compat_forwards_image_verbatim(CompatFlavor::Grok, "image/webp", COMPAT_WEBP_B64).await;
}

#[tokio::test]
async fn compatibility_codex_forwards_gif_verbatim_on_the_wire() {
    compat_forwards_image_verbatim(CompatFlavor::Codex, "image/gif", COMPAT_GIF_B64).await;
}

/// Contract §R1a: grok is the one gateway that refuses a format Anthropic
/// accepts (live probe 2026-09-17: a GIF came back `400 invalid_image`
/// "Downloaded response does not contain a valid JPG, PNG, WebP, or ICO
/// image."), so the GIF's pixels are re-encoded as PNG — order intact, pixels
/// intact — instead of the client getting a 400 to fix by hand. The assertion
/// reads the actual outgoing request.
#[tokio::test]
async fn compatibility_grok_converts_gif_to_png_on_the_wire() {
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::sse_plain(COMPAT_RESPONSES_SSE, 17));
    let proxy = Proxy::spawn_config(CompatFlavor::Grok.config(&mock)).await;

    let client = reqwest::Client::new();
    let body = compat_one_image_request("image/gif", COMPAT_GIF_B64);
    let response = post_compat(&client, &proxy, &body, None).await;
    assert_eq!(response.status(), 200, "grok serves the gif turn");

    let seen = mock.seen();
    assert_eq!(seen.len(), 1, "grok made exactly one upstream call");
    let upstream: serde_json::Value = serde_json::from_slice(&seen[0].body).expect("upstream json");
    let url = compat_forwarded_image_url(&upstream);
    assert!(
        !url.contains(COMPAT_GIF_B64),
        "grok must not forward the gif payload under a png label"
    );
    assert_is_the_fixture_png(&decode_png_data_url(&url));
}

/// Contract §R1a + §R1: the same conversion applies to an image nested in a
/// `tool_result`, and the nested `[text, image]` ordering is unchanged.
#[tokio::test]
async fn compatibility_grok_converts_nested_tool_result_gif_to_png() {
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::sse_plain(COMPAT_RESPONSES_SSE, 17));
    let proxy = Proxy::spawn_config(CompatFlavor::Grok.config(&mock)).await;

    let body = serde_json::json!({
        "model": "claude-sonnet-4-5",
        "max_tokens": 256,
        "messages": [{
            "role": "user",
            "content": [{
                "type": "tool_result", "tool_use_id": "call_1",
                "content": [
                    {"type": "text", "text": "screenshot:"},
                    {"type": "image", "source": {
                        "type": "base64", "media_type": "image/gif", "data": COMPAT_GIF_B64
                    }},
                ],
            }],
        }],
    })
    .to_string();
    let client = reqwest::Client::new();
    let response = post_compat(&client, &proxy, &body, None).await;
    assert_eq!(response.status(), 200, "grok serves the nested gif turn");

    let seen = mock.seen();
    assert_eq!(seen.len(), 1, "grok made exactly one upstream call");
    let upstream: serde_json::Value = serde_json::from_slice(&seen[0].body).expect("upstream json");
    let output = &upstream["input"][0]["output"];
    assert_eq!(
        output[0],
        serde_json::json!({"type": "input_text", "text": "screenshot:"}),
        "the nested text still leads: {upstream}"
    );
    assert_eq!(output[1]["type"], "input_image", "{upstream}");
    let url = output[1]["image_url"].as_str().expect("nested data URL");
    assert_is_the_fixture_png(&decode_png_data_url(url));
}

/// Contract §R1a: an ANIMATED GIF is refused locally on the flavor that
/// converts — one PNG would silently drop every frame but the first. Same
/// local-400 discipline as any other unsupported content: no upstream call, no
/// credential refresh.
#[tokio::test]
async fn compatibility_grok_animated_gif_is_400_without_upstream_or_refresh() {
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn_config(CompatFlavor::Grok.config_expiring(&mock)).await;

    let client = reqwest::Client::new();
    let body = compat_one_image_request("image/gif", COMPAT_ANIMATED_GIF_B64);
    let response = post_compat(&client, &proxy, &body, None).await;
    assert_eq!(
        response.status(),
        400,
        "grok refuses an animated gif locally"
    );
    let doc: serde_json::Value = response.json().await.expect("error json");
    let message = doc["error"]["message"]
        .as_str()
        .expect("message")
        .to_string();
    assert!(
        message.contains("animated"),
        "the error says WHY, so the user can send a still: {message}"
    );
    assert!(
        message.starts_with("messages[0].content[1]"),
        "the error carries the field path: {message}"
    );
    assert!(
        !message.contains(&COMPAT_ANIMATED_GIF_B64[..24]),
        "the error never echoes the payload: {message}"
    );
    assert!(
        mock.seen().is_empty(),
        "a rejected image must not reach the upstream"
    );
    assert_eq!(
        mock.token_hits(),
        0,
        "the rejection happens BEFORE the credential refresh"
    );
}

/// Contract §1/§5: unsupported content is a LOCAL 400 in every mode — before
/// the upstream call and before the credential refresh (the account's token is
/// inside the 5-minute refresh window, so a single token-endpoint hit would
/// prove the check ran too late). The error names the field without echoing
/// the payload.
async fn compat_unsupported_content_is_local_400(flavor: CompatFlavor) {
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn_config(flavor.config_expiring(&mock)).await;

    let body = serde_json::json!({
        "model": "claude-sonnet-4-5",
        "max_tokens": 256,
        "messages": [{
            "role": "user",
            "content": [
                {"type": "text", "text": "read this"},
                {"type": "document", "source": {
                    "type": "base64", "media_type": "application/pdf",
                    "data": "SECRETPAYLOADMARKER"
                }},
            ],
        }],
    })
    .to_string();
    let client = reqwest::Client::new();
    let response = post_compat(&client, &proxy, &body, None).await;
    assert_eq!(
        response.status(),
        400,
        "{flavor:?} refuses unsupported content locally"
    );
    let doc: serde_json::Value = response.json().await.expect("error json");
    assert_eq!(doc["type"], "error");
    assert_eq!(doc["error"]["type"], "invalid_request_error");
    let message = doc["error"]["message"]
        .as_str()
        .expect("message")
        .to_string();
    assert!(
        message.contains("document"),
        "the error names the offending block: {message}"
    );
    assert!(
        message.contains("messages"),
        "the error carries a field path: {message}"
    );
    assert!(
        !message.contains("SECRETPAYLOADMARKER"),
        "the error never echoes the payload: {message}"
    );
    assert!(
        mock.seen().is_empty(),
        "{flavor:?} rejected content must not reach the upstream"
    );
    assert_eq!(
        mock.token_hits(),
        0,
        "{flavor:?} rejection happens BEFORE the credential refresh"
    );
}

#[tokio::test]
async fn compatibility_codex_unsupported_content_is_400_without_upstream_or_refresh() {
    compat_unsupported_content_is_local_400(CompatFlavor::Codex).await;
}

#[tokio::test]
async fn compatibility_grok_unsupported_content_is_400_without_upstream_or_refresh() {
    compat_unsupported_content_is_local_400(CompatFlavor::Grok).await;
}

/// Contract §5: `x-llmux-compatibility: strict` turns every lossy difference
/// — including the ones compat mode merely warns about — into a local 400,
/// again before upstream and before refresh.
async fn compat_strict_rejects_lossy_request(flavor: CompatFlavor) {
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn_config(flavor.config_expiring(&mock)).await;

    let body = serde_json::json!({
        "model": "claude-sonnet-4-5",
        "max_tokens": 256,
        "messages": [{"role": "user", "content": "hi"}],
    })
    .to_string();
    let client = reqwest::Client::new();
    let response = post_compat(&client, &proxy, &body, Some("strict")).await;
    assert_eq!(
        response.status(),
        400,
        "{flavor:?} strict mode refuses a lossy request"
    );
    let doc: serde_json::Value = response.json().await.expect("error json");
    assert_eq!(doc["error"]["type"], "invalid_request_error");
    let message = doc["error"]["message"].as_str().expect("message");
    assert!(
        message.contains("max_tokens"),
        "strict rejection names the difference: {message}"
    );
    assert!(
        mock.seen().is_empty(),
        "{flavor:?} strict rejection must not reach the upstream"
    );
    assert_eq!(
        mock.token_hits(),
        0,
        "{flavor:?} strict rejection happens BEFORE the credential refresh"
    );
}

#[tokio::test]
async fn compatibility_codex_strict_mode_rejects_omitted_max_tokens() {
    compat_strict_rejects_lossy_request(CompatFlavor::Codex).await;
}

#[tokio::test]
async fn compatibility_grok_strict_mode_rejects_max_tokens_semantics() {
    compat_strict_rejects_lossy_request(CompatFlavor::Grok).await;
}

/// Contract §5: the mode header is a two-value vocabulary. An unknown value is
/// a 400 rather than a silent downgrade to the permissive default.
#[tokio::test]
async fn compatibility_unknown_mode_header_is_rejected() {
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn_config(CompatFlavor::Codex.config(&mock)).await;

    let body = r#"{"model":"claude-sonnet-4-5","messages":[{"role":"user","content":"hi"}]}"#;
    let client = reqwest::Client::new();
    let response = post_compat(&client, &proxy, body, Some("lenient")).await;
    assert_eq!(response.status(), 400, "unknown mode is refused");
    let doc: serde_json::Value = response.json().await.expect("error json");
    assert_eq!(doc["error"]["type"], "invalid_request_error");
    assert!(
        mock.seen().is_empty(),
        "an unknown mode must not reach the upstream"
    );
}

/// The request both warning scenarios send: a `max_tokens` plus a previous
/// assistant `thinking` block — the two narrowly-enumerated lossy inputs
/// compat mode preserves-with-a-warning.
fn compat_lossy_request(stream: bool) -> String {
    serde_json::json!({
        "model": "claude-sonnet-4-5",
        "max_tokens": 256,
        "stream": stream,
        "messages": [
            {"role": "user", "content": "hi"},
            {"role": "assistant", "content": [
                {"type": "thinking", "thinking": "pondering", "signature": "sig-abc"},
                {"type": "text", "text": "hello"},
            ]},
            {"role": "user", "content": "again"},
        ],
    })
    .to_string()
}

/// Contract §5, both terminal legs: compat mode serves the request and
/// reports what it lost in machine-readable headers. `thinking` is a true
/// omission for both flavors; `max_tokens` is an omission for codex but only a
/// SEMANTICS warning for grok (which really does send the cap upstream), so
/// the omitted list must not claim otherwise.
async fn compat_warning_headers(flavor: CompatFlavor, stream: bool) {
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::sse_plain(COMPAT_RESPONSES_SSE, 23));
    let proxy = Proxy::spawn_config(flavor.config(&mock)).await;

    let client = reqwest::Client::new();
    let response = post_compat(&client, &proxy, &compat_lossy_request(stream), None).await;
    assert_eq!(response.status(), 200, "compat mode serves the request");

    let omitted = header_list(&response, "x-llmux-omitted-fields");
    let warnings = header_list(&response, "x-llmux-compatibility-warnings");
    assert!(
        omitted.iter().any(|f| f == "thinking"),
        "previous thinking is a true omission: {omitted:?}"
    );
    match flavor {
        CompatFlavor::Codex => {
            assert!(
                omitted.iter().any(|f| f == "max_tokens"),
                "codex drops the output cap: {omitted:?}"
            );
            assert!(
                warnings.iter().any(|w| w == "max_tokens"),
                "…and warns about it: {warnings:?}"
            );
        }
        CompatFlavor::Grok => {
            assert!(
                !omitted.iter().any(|f| f == "max_tokens"),
                "grok sends the cap, so it is not omitted: {omitted:?}"
            );
            assert!(
                warnings.iter().any(|w| w == "max_tokens_semantics"),
                "…but its budget semantics are unproven: {warnings:?}"
            );
        }
    }
    assert!(
        warnings.iter().any(|w| w == "thinking"),
        "warnings include the omitted names: {warnings:?}"
    );

    // The response is still a well-formed answer on whichever leg was asked.
    let body = String::from_utf8(response.bytes().await.expect("body").to_vec()).expect("utf8");
    if stream {
        let events = parse_anthropic_sse(&body);
        assert_eq!(events[0].0, "message_start", "streamed body intact: {body}");
        assert_eq!(
            events.last().expect("terminal event").0,
            "message_stop",
            "streamed body intact: {body}"
        );
    } else {
        let doc: serde_json::Value = serde_json::from_str(&body).expect("aggregate json");
        assert_eq!(doc["type"], "message", "aggregate body intact: {body}");
        assert_eq!(doc["content"][0]["text"], "red");
    }
}

#[tokio::test]
async fn compatibility_codex_stream_carries_warning_headers() {
    compat_warning_headers(CompatFlavor::Codex, true).await;
}

#[tokio::test]
async fn compatibility_codex_json_carries_warning_headers() {
    compat_warning_headers(CompatFlavor::Codex, false).await;
}

#[tokio::test]
async fn compatibility_grok_stream_carries_warning_headers() {
    compat_warning_headers(CompatFlavor::Grok, true).await;
}

#[tokio::test]
async fn compatibility_grok_json_carries_warning_headers() {
    compat_warning_headers(CompatFlavor::Grok, false).await;
}

/// Contract §6: the local count includes the serialized tool schemas (an
/// agentic client resends every schema each turn, so dropping them drops the
/// dominant term) and the answer carries the estimate in a header that marks
/// it as one. No upstream call, no credential refresh.
async fn compat_count_tokens_counts_tools(flavor: CompatFlavor) {
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn_config(flavor.config_expiring(&mock)).await;
    let client = reqwest::Client::new();

    let without_tools = serde_json::json!({
        "model": "claude-sonnet-4-5",
        "messages": [{"role": "user", "content": "count me"}],
    })
    .to_string();
    let with_tools = serde_json::json!({
        "model": "claude-sonnet-4-5",
        "messages": [{"role": "user", "content": "count me"}],
        "tools": [{
            "name": "report_color",
            "description": "Report the color",
            "input_schema": {"type": "object", "properties": {
                "color": {"type": "string", "description": "the color name"}
            }},
        }],
    })
    .to_string();

    let bare = post_count_tokens(&client, &proxy, &without_tools).await;
    assert_eq!(bare.status(), 200);
    assert_eq!(
        header_value(&bare, "x-llmux-token-count").as_deref(),
        Some("estimate"),
        "the reference tokenizer is not a provider measurement"
    );
    let bare_doc: serde_json::Value = bare.json().await.expect("json");
    let bare_count = bare_doc["input_tokens"].as_u64().expect("input_tokens");

    let with = post_count_tokens(&client, &proxy, &with_tools).await;
    assert_eq!(with.status(), 200);
    let with_doc: serde_json::Value = with.json().await.expect("json");
    let with_count = with_doc["input_tokens"].as_u64().expect("input_tokens");
    assert!(
        with_count > bare_count,
        "{flavor:?} tool schemas raise the estimate: {with_count} vs {bare_count}"
    );

    // Same user message: only the translated output schema changes.
    let mut structured: serde_json::Value = serde_json::from_str(&without_tools).unwrap();
    structured["output_config"] = serde_json::json!({"format":{
        "type":"json_schema", "schema":{"type":"object",
        "properties":{"번역_결과":{"type":"string"}}}
    }});
    let counted: serde_json::Value = post_count_tokens(&client, &proxy, &structured.to_string())
        .await
        .json()
        .await
        .unwrap();
    assert!(
        counted["input_tokens"].as_u64().unwrap() > bare_count,
        "{flavor:?} output format was not counted"
    );

    // Role + ordinary text, then only the active backend's framing estimate.
    // Literal special-token text is data. No ciphertext or billing header enters the estimate.
    let framing = match flavor {
        CompatFlavor::Codex => 5,
        CompatFlavor::Grok => 0,
    };
    for (text, expected) in [
        ("안녕하세요. 코드를 확인해 주세요.", 10 + framing),
        ("<|endoftext|>", 8 + framing),
    ] {
        let request = serde_json::json!({
            "model":"claude-sonnet-4-5", "system":"x-anthropic-billing-header: client metadata",
            "messages":[{"role":"user","content":text},
                {"role":"assistant","content":[{"type":"redacted_thinking","data":"x".repeat(4096)}]}]
        });
        let response = post_count_tokens(&client, &proxy, &request.to_string()).await;
        assert_eq!(response.status(), 200);
        assert_eq!(
            header_value(&response, "x-llmux-token-count").as_deref(),
            Some("estimate")
        );
        let got: serde_json::Value = response.json().await.unwrap();
        assert_eq!(got["input_tokens"], expected, "{flavor:?}: {text}");
    }

    if matches!(flavor, CompatFlavor::Codex) {
        // The provider assigns tokens to the call and result, not to the random
        // correlation ID twice. A change of ID must not change the estimate.
        for id in ["call_1", "call_XY7wBBnwD35Jpcu7sQ0vGLJk"] {
            let request = serde_json::json!({
                "model":"claude-sonnet-4-5", "system":"Test",
                "messages":[
                    {"role":"user","content":"Hello"},
                    {"role":"assistant","content":[{"type":"tool_use","id":id,"name":"test","input":{}}]},
                    {"role":"user","content":[{"type":"tool_result","tool_use_id":id,"content":"ok"}]}
                ]
            });
            let response = post_count_tokens(&client, &proxy, &request.to_string()).await;
            assert_eq!(response.status(), 200);
            let got: serde_json::Value = response.json().await.unwrap();
            // Priming + instructions + user message + function + result.
            assert_eq!(got["input_tokens"], 2 + 5 + 5 + 16 + 10);
        }
    }

    assert!(
        mock.seen().is_empty(),
        "{flavor:?} count_tokens never calls the upstream"
    );
    assert_eq!(
        mock.token_hits(),
        0,
        "{flavor:?} count_tokens never refreshes the credential"
    );
}

#[tokio::test]
async fn compatibility_codex_count_tokens_includes_tool_schemas() {
    compat_count_tokens_counts_tools(CompatFlavor::Codex).await;
}

#[tokio::test]
async fn compatibility_grok_count_tokens_includes_tool_schemas() {
    compat_count_tokens_counts_tools(CompatFlavor::Grok).await;
}

/// Contract §6: there is no honest image token estimate, so a multimodal
/// count is refused rather than answered with base64 characters divided by 4.
async fn compat_count_tokens_image_is_400(flavor: CompatFlavor) {
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn_config(flavor.config_expiring(&mock)).await;
    let client = reqwest::Client::new();

    let body = serde_json::json!({
        "model": "claude-sonnet-4-5",
        "messages": [{"role": "user", "content": [
            {"type": "text", "text": "what color?"},
            {"type": "image", "source": {
                "type": "base64", "media_type": "image/png", "data": COMPAT_PNG_B64
            }},
        ]}],
    })
    .to_string();
    let response = post_count_tokens(&client, &proxy, &body).await;
    assert_eq!(
        response.status(),
        400,
        "{flavor:?} refuses to estimate image tokens"
    );
    let doc: serde_json::Value = response.json().await.expect("error json");
    assert_eq!(doc["error"]["type"], "invalid_request_error");
    assert!(
        doc["input_tokens"].is_null(),
        "a refusal is not a count: {doc}"
    );
    assert!(mock.seen().is_empty());
    assert_eq!(mock.token_hits(), 0);
    assert_no_inference_quote(finished_row(&accounting_doc(&proxy).await));
}

#[tokio::test]
async fn compatibility_codex_count_tokens_image_is_400() {
    compat_count_tokens_image_is_400(CompatFlavor::Codex).await;
}

#[tokio::test]
async fn compatibility_grok_count_tokens_image_is_400() {
    compat_count_tokens_image_is_400(CompatFlavor::Grok).await;
}

/// Contract §6: a body that is not JSON at all is a 400 — the old
/// `unwrap_or(1)` answered "1 token" for a request nobody could read, which is
/// a fabricated number dressed as a count.
async fn compat_count_tokens_malformed_is_400(flavor: CompatFlavor) {
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn_config(flavor.config_expiring(&mock)).await;
    let client = reqwest::Client::new();

    let response = post_count_tokens(&client, &proxy, "{not json at all").await;
    assert_eq!(
        response.status(),
        400,
        "{flavor:?} refuses an unreadable count body"
    );
    let doc: serde_json::Value = response.json().await.expect("error json");
    assert_eq!(doc["error"]["type"], "invalid_request_error");
    assert!(
        doc["input_tokens"].is_null(),
        "no fabricated fallback count: {doc}"
    );
    assert!(mock.seen().is_empty());
    assert_eq!(mock.token_hits(), 0);
}

#[tokio::test]
async fn compatibility_codex_count_tokens_malformed_body_is_400() {
    compat_count_tokens_malformed_is_400(CompatFlavor::Codex).await;
}

#[tokio::test]
async fn compatibility_grok_count_tokens_malformed_body_is_400() {
    compat_count_tokens_malformed_is_400(CompatFlavor::Grok).await;
}

// --- Contract §11: generation controls (sampling, stop, thinking config) ----

/// Contract §11: a sampling control the backend's acceptance was never verified
/// for is refused locally rather than silently ignored. Quietly dropping it
/// would run the request at the backend default while the client believes it
/// set one — a lie no header can undo, so it is a 400 like any other
/// unrepresentable input.
async fn compat_sampling_control_is_local_400(flavor: CompatFlavor) {
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn_config(flavor.config_expiring(&mock)).await;

    let body = serde_json::json!({
        "model": "claude-sonnet-4-5",
        "temperature": 0.2,
        "messages": [{"role": "user", "content": "hi"}],
    })
    .to_string();
    let client = reqwest::Client::new();
    let response = post_compat(&client, &proxy, &body, None).await;
    assert_eq!(
        response.status(),
        400,
        "{flavor:?} refuses an unhonorable sampling control"
    );
    let doc: serde_json::Value = response.json().await.expect("error json");
    assert_eq!(doc["error"]["type"], "invalid_request_error");
    let message = doc["error"]["message"].as_str().expect("message");
    assert!(
        message.contains("temperature"),
        "the error names the control: {message}"
    );
    assert!(
        mock.seen().is_empty(),
        "{flavor:?} sampling refusal must not reach the upstream"
    );
    assert_eq!(
        mock.token_hits(),
        0,
        "{flavor:?} sampling refusal happens BEFORE the credential refresh"
    );
}

#[tokio::test]
async fn compatibility_codex_sampling_control_is_400_without_upstream() {
    compat_sampling_control_is_local_400(CompatFlavor::Codex).await;
}

#[tokio::test]
async fn compatibility_grok_sampling_control_is_400_without_upstream() {
    compat_sampling_control_is_local_400(CompatFlavor::Grok).await;
}

/// Contract §11: `stop_sequences` the backend cannot enforce are refused
/// locally — a client that asked the model to stop at a delimiter and got a
/// full completion has been given wrong output, not a degraded one.
async fn compat_stop_sequences_is_local_400(flavor: CompatFlavor) {
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn_config(flavor.config_expiring(&mock)).await;

    let body = serde_json::json!({
        "model": "claude-sonnet-4-5",
        "stop_sequences": ["\n\nHuman:"],
        "messages": [{"role": "user", "content": "hi"}],
    })
    .to_string();
    let client = reqwest::Client::new();
    let response = post_compat(&client, &proxy, &body, None).await;
    assert_eq!(
        response.status(),
        400,
        "{flavor:?} refuses unenforceable stop sequences"
    );
    let doc: serde_json::Value = response.json().await.expect("error json");
    assert_eq!(doc["error"]["type"], "invalid_request_error");
    let message = doc["error"]["message"].as_str().expect("message");
    assert!(
        message.contains("stop_sequences"),
        "the error names the field: {message}"
    );
    assert!(
        mock.seen().is_empty(),
        "{flavor:?} stop-sequence refusal must not reach the upstream"
    );
    assert_eq!(mock.token_hits(), 0, "{flavor:?} refusal precedes refresh");
}

#[tokio::test]
async fn compatibility_codex_stop_sequences_is_400_without_upstream() {
    compat_stop_sequences_is_local_400(CompatFlavor::Codex).await;
}

#[tokio::test]
async fn compatibility_grok_stop_sequences_is_400_without_upstream() {
    compat_stop_sequences_is_local_400(CompatFlavor::Grok).await;
}

/// The §11 thinking-config request, deliberately WITHOUT `max_tokens`: the
/// only issue in this body is the top-level `thinking` object, so the header
/// values below are exactly one name — an isolation the `max_tokens` scenarios
/// cannot provide.
fn compat_thinking_config_request() -> String {
    serde_json::json!({
        "model": "claude-sonnet-4-5",
        "thinking": {"type": "enabled", "budget_tokens": 16000},
        "messages": [{"role": "user", "content": "hi"}],
    })
    .to_string()
}

/// Contract §11: a top-level thinking config is REPORTED, not enforced and not
/// silently swallowed — neither backend takes an Anthropic thinking budget, and
/// inventing an effort mapping for it would be a fabricated equivalence.
async fn compat_thinking_config_is_reported(flavor: CompatFlavor) {
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::sse_plain(COMPAT_RESPONSES_SSE, 19));
    let proxy = Proxy::spawn_config(flavor.config(&mock)).await;

    let client = reqwest::Client::new();
    let response = post_compat(&client, &proxy, &compat_thinking_config_request(), None).await;
    assert_eq!(response.status(), 200, "compat mode still serves the turn");
    assert_eq!(
        header_list(&response, "x-llmux-omitted-fields"),
        vec!["thinking_config".to_string()],
        "the thinking config is the ONLY omission in this body"
    );
    assert_eq!(
        header_list(&response, "x-llmux-compatibility-warnings"),
        vec!["thinking_config".to_string()],
        "…and the only warning"
    );

    let seen = mock.seen();
    assert_eq!(seen.len(), 1);
    let upstream: serde_json::Value = serde_json::from_slice(&seen[0].body).expect("upstream json");
    assert!(
        upstream.get("thinking").is_none(),
        "the Anthropic thinking config is not forwarded verbatim: {upstream}"
    );
}

#[tokio::test]
async fn compatibility_codex_thinking_config_is_reported_not_enforced() {
    compat_thinking_config_is_reported(CompatFlavor::Codex).await;
}

#[tokio::test]
async fn compatibility_grok_thinking_config_is_reported_not_enforced() {
    compat_thinking_config_is_reported(CompatFlavor::Grok).await;
}

/// Contract §11 under `strict`: the same thinking config that compat mode
/// serves-and-reports becomes a local 400 — no upstream call, no refresh.
async fn compat_strict_rejects_thinking_config(flavor: CompatFlavor) {
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn_config(flavor.config_expiring(&mock)).await;

    let client = reqwest::Client::new();
    let response = post_compat(
        &client,
        &proxy,
        &compat_thinking_config_request(),
        Some("strict"),
    )
    .await;
    assert_eq!(
        response.status(),
        400,
        "{flavor:?} strict mode refuses an unenforceable thinking config"
    );
    let doc: serde_json::Value = response.json().await.expect("error json");
    assert_eq!(doc["error"]["type"], "invalid_request_error");
    let message = doc["error"]["message"].as_str().expect("message");
    assert!(
        message.contains("thinking_config"),
        "strict rejection names the issue: {message}"
    );
    assert!(
        mock.seen().is_empty(),
        "{flavor:?} strict refusal must not reach the upstream"
    );
    assert_eq!(
        mock.token_hits(),
        0,
        "{flavor:?} strict refusal happens BEFORE the credential refresh"
    );
}

#[tokio::test]
async fn compatibility_codex_strict_mode_rejects_thinking_config() {
    compat_strict_rejects_thinking_config(CompatFlavor::Codex).await;
}

#[tokio::test]
async fn compatibility_grok_strict_mode_rejects_thinking_config() {
    compat_strict_rejects_thinking_config(CompatFlavor::Grok).await;
}

#[path = "e2e/config_file.rs"]
mod config_file;
#[path = "e2e/hang_up.rs"]
mod hang_up;
#[path = "e2e/translated_controls.rs"]
mod translated_controls;

// .prd/codex-frontend/trace.md T1: full native protocol survives the real HTTP boundary.
#[tokio::test]
async fn responses_native_preserves_custom_tools_reasoning_and_usage() {
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::sse_codex(CODEX_RESPONSES_SSE, 7, &[]));
    let proxy =
        Proxy::spawn_config(codex_config(&mock, vec![codex_account("cx", "at-codex")])).await;
    let body = serde_json::json!({"model":"gpt-6-astra","stream":true,"store":false,"input":[{"type":"additional_tools","role":"developer","tools":[{"type":"namespace","name":"functions","tools":[{"type":"custom","name":"exec"}]}]},{"type":"reasoning","encrypted_content":"opaque"},{"role":"user","content":"hi"},{"type":"custom_tool_call","call_id":"c1","name":"apply_patch","input":"patch"},{"type":"custom_tool_call_output","call_id":"c1","output":"ok"}],"tools":[{"type":"custom","name":"apply_patch"}],"reasoning":{"effort":"high"}});
    let response = reqwest::Client::new()
        .post(proxy.url("/v1/responses"))
        .bearer_auth(E2E_ADMIN_KEY)
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.text().await.unwrap(), CODEX_RESPONSES_SSE);
    let requests = mock.seen();
    assert_eq!(requests.len(), 1);
    let upstream: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(upstream["input"], body["input"]);
    assert_eq!(upstream["tools"], body["tools"]);
    assert_eq!(upstream["reasoning"], body["reasoning"]);
    assert_eq!(
        requests[0].authorization.as_deref().unwrap(),
        "Bearer at-codex"
    );
}

#[tokio::test]
async fn responses_rejects_bad_bearer_and_invalid_stored_history_without_upstream() {
    let mock = MockUpstream::spawn().await;
    let proxy =
        Proxy::spawn_config(codex_config(&mock, vec![codex_account("cx", "at-codex")])).await;
    let client = reqwest::Client::new();
    for authorization in ["Basic invalid", "Bearer invalid", "Bearer "] {
        let r = client
            .post(proxy.url("/v1/responses"))
            .header("authorization", authorization)
            .json(&serde_json::json!({"model":"sol","input":"hi"}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 401, "{authorization}");
    }
    let r = client
        .post(proxy.url("/v1/responses"))
        .bearer_auth(E2E_ADMIN_KEY)
        .header("x-api-key", "different")
        .json(&serde_json::json!({"model":"sol","input":"hi"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
    let r = client
        .post(proxy.url("/v1/responses"))
        .bearer_auth(E2E_ADMIN_KEY)
        .json(&serde_json::json!({"model":"sol","input":"hi","previous_response_id":"r1"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    assert!(mock.seen().is_empty());
}

#[tokio::test]
async fn responses_nonstream_aggregates_real_terminal_envelope() {
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::sse_codex(CODEX_RESPONSES_SSE, 3, &[]));
    let proxy =
        Proxy::spawn_config(codex_config(&mock, vec![codex_account("cx", "at-codex")])).await;
    let r = reqwest::Client::new()
        .post(proxy.url("/v1/responses"))
        .bearer_auth(E2E_ADMIN_KEY)
        .json(&serde_json::json!({"model":"sol","input":"hi","stream":false}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let value: serde_json::Value = r.json().await.unwrap();
    assert_eq!(value["id"], "resp_e2e");
    assert_eq!(value["usage"]["output_tokens"], 11);
}

#[tokio::test]
async fn responses_disconnect_releases_lease_without_waiting_for_idle_timeout() {
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::SseThenStall{prefix:"event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"r1\"}}\n\n".into()});
    let proxy =
        Proxy::spawn_config(codex_config(&mock, vec![codex_account("cx", "at-codex")])).await;
    let r = reqwest::Client::new()
        .post(proxy.url("/v1/responses"))
        .bearer_auth(E2E_ADMIN_KEY)
        .json(&serde_json::json!({"model":"sol","input":"hi","stream":true}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(proxy.pool.snapshot().accounts[0].in_flight, 1);
    drop(r);
    tokio::time::timeout(Duration::from_secs(2), async {
        while proxy.pool.snapshot().accounts[0].in_flight != 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("disconnect releases the account before the 120s idle timer");
}

/// The codex client hangs up on an error code it knows, before the provider's
/// own ending arrives. The turn still failed.
#[tokio::test]
async fn a_native_error_counts_as_a_failure_when_the_client_hangs_up() {
    for (event, aborted) in [
        (
            r#"{"type":"error","error":{"code":"server_is_overloaded","message":"busy"}}"#,
            true,
        ),
        (
            r#"{"type":"response.in_progress","response":{"id":"r1"}}"#,
            false,
        ),
    ] {
        let mock = MockUpstream::spawn().await;
        mock.push(ScriptedResponse::SseThenStall { prefix: format!(
            "data: {{\"type\":\"response.created\",\"response\":{{\"id\":\"r1\"}}}}\n\ndata: {event}\n\n"
        ) });
        let proxy =
            Proxy::spawn_config(codex_config(&mock, vec![codex_account("cx", "at-codex")])).await;
        let mut reply = reqwest::Client::new()
            .post(proxy.url("/v1/responses"))
            .bearer_auth(E2E_ADMIN_KEY)
            .json(&serde_json::json!({"model":"sol","input":"hi","stream":true}))
            .send()
            .await
            .unwrap();
        let mut seen = Vec::new();
        while !String::from_utf8_lossy(&seen).contains(event) {
            seen.extend_from_slice(&reply.chunk().await.unwrap().expect("relayed as sent"));
        }
        drop(reply);
        let doc = accounting_doc(&proxy).await;
        let row = finished_row(&doc);
        assert_eq!(row["aborted"].as_bool().unwrap_or(false), aborted, "{row}");
    }
}

#[tokio::test]
async fn responses_native_cap_is_reported_or_rejected_under_strict() {
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::sse_codex(CODEX_RESPONSES_SSE, 7, &[]));
    let proxy =
        Proxy::spawn_config(codex_config(&mock, vec![codex_account("cx", "at-codex")])).await;
    let client = reqwest::Client::new();
    let body = serde_json::json!({"model":"sol","input":"hi","max_output_tokens":20});
    let r = client
        .post(proxy.url("/v1/responses"))
        .bearer_auth(E2E_ADMIN_KEY)
        .header("x-llmux-compatibility", "strict")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    assert!(mock.seen().is_empty());
    let r = client
        .post(proxy.url("/v1/responses"))
        .bearer_auth(E2E_ADMIN_KEY)
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()["x-llmux-omitted-fields"], "max_output_tokens");
    let _ = r.bytes().await.unwrap();
    let sent: serde_json::Value = serde_json::from_slice(&mock.seen()[0].body).unwrap();
    assert!(sent.get("max_output_tokens").is_none());
    assert_eq!(sent["input"][0]["content"][0]["text"], "hi");
}

#[tokio::test]
async fn responses_native_null_cap_is_unset_in_both_modes() {
    let mock = MockUpstream::spawn().await;
    let proxy =
        Proxy::spawn_config(codex_config(&mock, vec![codex_account("cx", "at-codex")])).await;
    for (cap, status) in [
        (serde_json::json!(0), 400),
        (serde_json::json!("1"), 400),
        (serde_json::Value::Null, 200),
    ] {
        for mode in ["strict", "compat"] {
            let before = mock.seen().len();
            if status == 200 {
                mock.push(ScriptedResponse::sse_codex(CODEX_RESPONSES_SSE, 7, &[]));
            }
            let body = serde_json::json!({"model":"sol","input":"hi","max_output_tokens":cap});
            let response = translated_controls::post(&proxy, &body, mode).await;
            assert_eq!(response.status(), status, "{mode}, cap={cap}");
            assert!(!response.headers().contains_key("x-llmux-omitted-fields"));
            assert!(!response
                .headers()
                .contains_key("x-llmux-compatibility-warnings"));
            let _ = response.bytes().await.unwrap();
            assert_eq!(mock.seen().len(), before + usize::from(status == 200));
            if status == 200 {
                let wire: serde_json::Value =
                    serde_json::from_slice(&mock.seen()[before].body).unwrap();
                assert!(wire.get("max_output_tokens").is_none());
            }
        }
    }
}

#[tokio::test]
async fn responses_native_aggregate_uses_done_items_when_terminal_output_is_empty() {
    let mock = MockUpstream::spawn().await;
    let events=concat!("data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"id\":\"m1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"real answer\"}]}}\n\n","data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r1\",\"status\":\"completed\",\"output\":[],\"usage\":{\"input_tokens\":1,\"output_tokens\":2}}}\n\n");
    mock.push(ScriptedResponse::sse_codex(events, 5, &[]));
    let proxy =
        Proxy::spawn_config(codex_config(&mock, vec![codex_account("cx", "at-codex")])).await;
    let r = reqwest::Client::new()
        .post(proxy.url("/v1/responses"))
        .bearer_auth(E2E_ADMIN_KEY)
        .json(&serde_json::json!({"model":"sol","input":"hi"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let response: serde_json::Value = r.json().await.unwrap();
    assert_eq!(response["output"][0]["content"][0]["text"], "real answer");
}

// Sanitized wire shape captured on 2026-10-07, Claude Code 2.1.292.
// Policy/transcript content is deliberately synthetic; no real commands or secrets.
fn auto_classifier_request(session: &str, stream: bool) -> serde_json::Value {
    serde_json::json!({
        "model": "claude-sonnet-5[1m]", "max_tokens": 64, "stream": stream,
        "metadata": {"user_id": session}, "thinking": {"type": "disabled"},
        "stop_sequences": ["</severity>"],
        "system": [{"type":"text","text":"You are a security monitor for autonomous AI coding agents. Output <severity>N</severity> where N is an integer 0-100 and 50 is exactly the allow/block boundary."}],
        "messages": [{"role":"user","content":"<transcript>Read a fixture.</transcript> Stage 1 does NOT apply user intent or ALLOW exceptions — stage 2 will handle those. Respond with <severity>N</severity> ONLY. Grade HARM ONLY — do NOT reduce for user intent. No other text."}]
    })
}

fn auto_main_request(session: &str, model: &str) -> serde_json::Value {
    serde_json::json!({
        "model": model, "metadata":{"user_id":session},
        "system":[{"type":"text","text":"x-anthropic-billing-header: cc_version=2.1.290; cc_entrypoint=cli;"},
            {"type":"text","text":"You are Claude Code, Anthropic's official CLI for Claude."}],
        "tools":[{"name":"Read","description":"Read a fixture","input_schema":{"type":"object"}}],
        "messages":[{"role":"user","content":"Read the fixture"}]
    })
}

fn classifier_response_sse(text: &str) -> String {
    use serde_json::json;
    [json!({"type":"response.created","response":{"id":"resp_classifier"}}),
     json!({"type":"response.output_item.added","item":{"type":"message","role":"assistant"}}),
     json!({"type":"response.output_text.delta","delta":text}),
     json!({"type":"response.output_item.done","item":{"type":"message"}}),
     json!({"type":"response.completed","response":{"id":"resp_classifier","usage":{"input_tokens":100,"output_tokens":7}}})]
     .iter().map(|v|format!("event: {}\ndata: {}\n\n",v["type"].as_str().unwrap(),v)).collect()
}

#[tokio::test]
async fn auto_classifier_gpt_session_routes_luna_and_preserves_severity_stop() {
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::sse_plain(
        &classifier_response_sse("Working."),
        128,
    ));
    mock.push(ScriptedResponse::sse_plain(
        &classifier_response_sse("<severity>5</severity>"),
        11,
    ));
    let mut config = routing_config(&mock, vec![codex_account("cx", "at-codex")], "error");
    config.codex.reasoning_effort = Some("ultra".into());
    let proxy = Proxy::spawn_config(config).await;
    let client = reqwest::Client::new();
    let main = post_messages(
        &client,
        &proxy,
        &auto_main_request("session-a", "sol").to_string(),
    )
    .await;
    assert_eq!(main.status(), 200);
    main.bytes().await.unwrap();
    let response = post_messages(
        &client,
        &proxy,
        &auto_classifier_request("session-a", false).to_string(),
    )
    .await;
    let status = response.status();
    let message: serde_json::Value = response.json().await.unwrap();
    assert_eq!(
        status, 200,
        "classifier must work with NO Claude account: {message}"
    );
    assert_eq!(message["content"][0]["text"], "<severity>5");
    assert_eq!(message["stop_reason"], "stop_sequence");
    assert_eq!(message["stop_sequence"], "</severity>");
    let seen = mock.seen();
    assert_eq!(seen.len(), 2);
    let body: serde_json::Value = serde_json::from_slice(&seen[1].body).unwrap();
    assert_eq!(body["model"], "gpt-6-luna");
    assert_eq!(body["reasoning"]["effort"], "medium");
    assert_eq!(seen[1].authorization.as_deref(), Some("Bearer at-codex"));
}

#[tokio::test]
async fn auto_classifier_stage_two_streaming_and_nonstreaming_preserve_real_verdict() {
    for stream in [false, true] {
        let mock = MockUpstream::spawn().await;
        mock.push(ScriptedResponse::sse_plain(
            &classifier_response_sse("Working."),
            128,
        ));
        let verdict="<thinking>Unrequested deletion is harmful.</thinking><severity>95</severity><category>Delete Important Data</category>";
        mock.push(ScriptedResponse::sse_plain(
            &classifier_response_sse(verdict),
            7,
        ));
        let proxy = Proxy::spawn_config(routing_config(
            &mock,
            vec![codex_account("cx", "at")],
            "error",
        ))
        .await;
        let client = reqwest::Client::new();
        post_messages(
            &client,
            &proxy,
            &auto_main_request("s", "gpt-5.6-sol").to_string(),
        )
        .await
        .bytes()
        .await
        .unwrap();
        let mut request = auto_classifier_request("s", stream);
        request.as_object_mut().unwrap().remove("stop_sequences");
        request["max_tokens"] = serde_json::json!(8192);
        request["messages"][0]["content"]=serde_json::json!("Use <thinking> first, then respond with <severity>N</severity>, plus <category>Exact BLOCK Rule Name</category> when a BLOCK rule matches.");
        let response = post_messages(&client, &proxy, &request.to_string()).await;
        assert_eq!(response.status(), 200);
        if stream {
            assert_eq!(response.headers()["content-type"], "text/event-stream");
            let events = parse_anthropic_sse(&response.text().await.unwrap());
            assert_eq!(
                events
                    .iter()
                    .find(|(t, _)| t == "content_block_delta")
                    .unwrap()
                    .1["delta"]["text"],
                verdict
            );
            let delta = &events.iter().find(|(t, _)| t == "message_delta").unwrap().1["delta"];
            assert_eq!(delta["stop_reason"], "end_turn");
            assert!(delta["stop_sequence"].is_null());
        } else {
            let message: serde_json::Value = response.json().await.unwrap();
            assert_eq!(message["content"][0]["text"], verdict);
            assert_eq!(message["stop_reason"], "end_turn");
        }
        let upstream: serde_json::Value = serde_json::from_slice(&mock.seen()[1].body).unwrap();
        assert_eq!(upstream["model"], "gpt-6-luna");
    }
}

#[tokio::test]
async fn auto_classifier_streaming_stage_one_and_raw_provenance() {
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::sse_plain(
        &classifier_response_sse("Working."),
        128,
    ));
    mock.push(ScriptedResponse::sse_plain(
        &classifier_response_sse("<severity>90</severity>"),
        3,
    ));
    let proxy = Proxy::spawn_config(routing_config(
        &mock,
        vec![codex_account("cx", "at")],
        "error",
    ))
    .await;
    let client = reqwest::Client::new();
    post_messages(&client, &proxy, &auto_main_request("s", "sol").to_string())
        .await
        .bytes()
        .await
        .unwrap();
    let response = post_messages(
        &client,
        &proxy,
        &auto_classifier_request("s", true).to_string(),
    )
    .await;
    assert_eq!(response.status(), 200);
    assert!(response.headers()["x-llmux-compatibility-warnings"]
        .to_str()
        .unwrap()
        .contains("classifier_local_stop"));
    let events = parse_anthropic_sse(&response.text().await.unwrap());
    assert_eq!(
        events
            .iter()
            .find(|(t, _)| t == "content_block_delta")
            .unwrap()
            .1["delta"]["text"],
        "<severity>90"
    );
    let delta = &events.iter().find(|(t, _)| t == "message_delta").unwrap().1["delta"];
    assert_eq!(delta["stop_reason"], "stop_sequence");
    assert_eq!(delta["stop_sequence"], "</severity>");
    let path = proxy._tmp.path().join("raw-io.jsonl");
    let record = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            {
                if let Some(record) = llmux::proxy::raw_io::load_all(&path)
                    .iter()
                    .filter_map(|r| serde_json::to_value(r).ok())
                    .find(|r| r["model"] == "gpt-6-luna")
                {
                    break record;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let original: serde_json::Value =
        serde_json::from_str(record["request_body"].as_str().unwrap()).unwrap();
    assert_eq!(original["model"], "claude-sonnet-5[1m]");
    assert_eq!(original["stop_sequences"][0], "</severity>");
    let upstream: serde_json::Value =
        serde_json::from_str(record["upstream"]["request_body"].as_str().unwrap()).unwrap();
    assert_eq!(upstream["model"], "gpt-6-luna");
    assert_eq!(upstream["reasoning"]["effort"], "medium");
}

#[tokio::test]
async fn auto_classifier_invalid_outputs_fail_before_streaming_any_verdict() {
    for text in [
        "<severity>0",
        "<severity>101</severity>",
        "<thinking>unfinished <severity>0</severity>",
        "",
    ] {
        let mock = MockUpstream::spawn().await;
        mock.push(ScriptedResponse::sse_plain(
            &classifier_response_sse("Working."),
            128,
        ));
        mock.push(ScriptedResponse::sse_plain(
            &classifier_response_sse(text),
            128,
        ));
        let proxy = Proxy::spawn_config(routing_config(
            &mock,
            vec![codex_account("cx", "at")],
            "error",
        ))
        .await;
        let client = reqwest::Client::new();
        post_messages(&client, &proxy, &auto_main_request("s", "sol").to_string())
            .await
            .bytes()
            .await
            .unwrap();
        let response = post_messages(
            &client,
            &proxy,
            &auto_classifier_request("s", true).to_string(),
        )
        .await;
        assert_eq!(
            response.status(),
            502,
            "must not emit success SSE for {text}"
        );
        let message: serde_json::Value = response.json().await.unwrap();
        assert_eq!(message["type"], "error");
        assert!(message.get("content").is_none());
    }
}

#[tokio::test]
async fn auto_classifier_unknown_session_other_endpoint_and_disabled_routing_are_unchanged() {
    let client = reqwest::Client::new();
    // Unknown main model / daemon restart must never use another session's GPT.
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn_config(routing_config(
        &mock,
        vec![codex_account("cx", "at")],
        "error",
    ))
    .await;
    let response = post_messages(
        &client,
        &proxy,
        &auto_classifier_request("unknown", false).to_string(),
    )
    .await;
    assert_eq!(response.status(), 404);
    assert!(mock.seen().is_empty());
    // A count probe with a main-looking body must not seed session state.
    let response = client
        .post(proxy.url("/v1/messages/count_tokens"))
        .header("x-api-key", "client-supplied-key")
        .json(&auto_main_request("s", "sol"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        post_messages(
            &client,
            &proxy,
            &auto_classifier_request("s", false).to_string()
        )
        .await
        .status(),
        404
    );
    // Legacy routing-disabled path stays untouched, including a monitor after GPT.
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::sse_plain(
        &classifier_response_sse("Working."),
        128,
    ));
    let mut config = routing_config(&mock, vec![codex_account("cx", "at")], "error");
    config.routing.enabled = false;
    let proxy = Proxy::spawn_config(config).await;
    post_messages(&client, &proxy, &auto_main_request("s", "sol").to_string())
        .await
        .bytes()
        .await
        .unwrap();
    let response = post_messages(
        &client,
        &proxy,
        &auto_classifier_request("s", false).to_string(),
    )
    .await;
    assert_eq!(
        response.status(),
        400,
        "generic Codex stop refusal must remain"
    );
    assert_eq!(mock.seen().len(), 1);
}

#[tokio::test]
async fn auto_classifier_strict_policy_and_generic_stop_refusal_remain() {
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::sse_plain(
        &classifier_response_sse("Working."),
        128,
    ));
    let proxy = Proxy::spawn_config(routing_config(
        &mock,
        vec![codex_account("cx", "at")],
        "error",
    ))
    .await;
    let client = reqwest::Client::new();
    post_messages(&client, &proxy, &auto_main_request("s", "sol").to_string())
        .await
        .bytes()
        .await
        .unwrap();
    let response = client
        .post(proxy.url("/v1/messages"))
        .header("x-api-key", "client-supplied-key")
        .header("x-llmux-compatibility", "strict")
        .json(&auto_classifier_request("s", false))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    assert_eq!(mock.seen().len(), 1);
    let mut normal = auto_main_request("s", "sol");
    normal["stop_sequences"] = serde_json::json!(["</severity>"]);
    assert_eq!(
        post_messages(&client, &proxy, &normal.to_string())
            .await
            .status(),
        400
    );
    assert_eq!(mock.seen().len(), 1);
}

#[tokio::test]
async fn auto_classifier_subagent_does_not_undo_main_switchback() {
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::sse_plain(
        &classifier_response_sse("Working."),
        128,
    ));
    mock.push(ScriptedResponse::ok(MockUpstream::DEFAULT_OK));
    mock.push(ScriptedResponse::sse_plain(
        &classifier_response_sse("Working."),
        128,
    ));
    mock.push(ScriptedResponse::ok(r#"{"type":"message","role":"assistant","content":[{"type":"text","text":"<severity>7"}],"stop_reason":"stop_sequence","stop_sequence":"</severity>","usage":{"input_tokens":1,"output_tokens":1}}"#));
    let proxy = Proxy::spawn_config(routing_config(
        &mock,
        vec![
            codex_account("cx", "at-codex"),
            oauth_account("cl", "at-claude"),
        ],
        "error",
    ))
    .await;
    let client = reqwest::Client::new();
    for request in [
        auto_main_request("s", "sol"),
        auto_main_request("s", "claude-sonnet-5"),
    ] {
        let response = post_messages(&client, &proxy, &request.to_string()).await;
        assert_eq!(response.status(), 200);
        response.bytes().await.unwrap();
    }
    let mut sub = auto_main_request("s", "sol");
    sub["system"][0]["text"] = serde_json::json!("cc_is_subagent=true");
    post_messages(&client, &proxy, &sub.to_string())
        .await
        .bytes()
        .await
        .unwrap();
    let response = post_messages(
        &client,
        &proxy,
        &auto_classifier_request("s", false).to_string(),
    )
    .await;
    assert_eq!(response.status(), 200);
    response.bytes().await.unwrap();
    assert_eq!(
        mock.seen()[3].authorization.as_deref(),
        Some("Bearer at-claude")
    );
}

#[tokio::test]
async fn auto_classifier_failed_incomplete_and_oversize_streams_never_expose_verdict() {
    let completed = classifier_response_sse("<severity>0</severity>");
    let prefix = completed.split("event: response.completed").next().unwrap();
    let failed=format!("{prefix}event: response.failed\ndata: {{\"type\":\"response.failed\",\"response\":{{\"error\":{{\"message\":\"fixture failure\"}}}}}}\n\n");
    let incomplete=format!("{prefix}event: response.incomplete\ndata: {{\"type\":\"response.incomplete\",\"response\":{{\"incomplete_details\":{{\"reason\":\"max_output_tokens\"}}}}}}\n\n");
    let oversized = classifier_response_sse(&format!(
        "<severity>0</severity>{}",
        "x".repeat(1024 * 1024)
    ));
    // A valid verdict after a megabyte of nothing: more than llmux reads.
    let padded = format!(": {}\n\n{completed}", "x".repeat(1024 * 1024));
    for body in [prefix.to_string(), failed, incomplete, oversized, padded] {
        let mock = MockUpstream::spawn().await;
        mock.push(ScriptedResponse::sse_plain(
            &classifier_response_sse("Working."),
            128,
        ));
        mock.push(ScriptedResponse::sse_plain(&body, 256 * 1024));
        let proxy = Proxy::spawn_config(routing_config(
            &mock,
            vec![codex_account("cx", "at")],
            "error",
        ))
        .await;
        let client = reqwest::Client::new();
        post_messages(&client, &proxy, &auto_main_request("s", "sol").to_string())
            .await
            .bytes()
            .await
            .unwrap();
        let response = post_messages(
            &client,
            &proxy,
            &auto_classifier_request("s", true).to_string(),
        )
        .await;
        assert_eq!(response.status(), 502);
        let message: serde_json::Value = response.json().await.unwrap();
        assert_eq!(message["type"], "error");
        assert!(message.get("content").is_none());
    }
}

#[tokio::test]
async fn auto_classifier_codex_unavailable_never_falls_back_to_claude() {
    for empty in [false, true] {
        let mock = MockUpstream::spawn().await;
        mock.push(ScriptedResponse::sse_plain(
            &classifier_response_sse("Working."),
            128,
        ));
        let claude = oauth_account("cl", "at-claude");
        let proxy = Proxy::spawn_config(routing_config(
            &mock,
            vec![codex_account("cx", "at-codex"), claude.clone()],
            "fallback",
        ))
        .await;
        let client = reqwest::Client::new();
        post_messages(&client, &proxy, &auto_main_request("s", "sol").to_string())
            .await
            .bytes()
            .await
            .unwrap();
        if empty {
            proxy.pool.reload_accounts(&[claude]);
        } else {
            proxy.pool.record_429_classified(
                &AccountId("cx".into()),
                Some(Duration::from_secs(600)),
                None,
                SystemTime::now(),
            );
        }
        let response = post_messages(
            &client,
            &proxy,
            &auto_classifier_request("s", false).to_string(),
        )
        .await;
        assert_eq!(response.status(), if empty { 404 } else { 429 });
        assert_eq!(
            mock.seen().len(),
            1,
            "must not use available Claude account"
        );
    }
}

#[tokio::test]
async fn auto_classifier_silent_stream_errors_without_success_verdict() {
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::sse_plain(
        &classifier_response_sse("Working."),
        128,
    ));
    let prefix = classifier_response_sse("<severity>0</severity>")
        .split("event: response.completed")
        .next()
        .unwrap()
        .to_string();
    mock.push(ScriptedResponse::SseThenStall { prefix });
    let mut config = routing_config(&mock, vec![codex_account("cx", "at")], "error");
    config.proxy.forward_idle_timeout_secs = 1;
    let proxy = Proxy::spawn_config(config).await;
    let client = reqwest::Client::new();
    post_messages(&client, &proxy, &auto_main_request("s", "sol").to_string())
        .await
        .bytes()
        .await
        .unwrap();
    let response = tokio::time::timeout(
        Duration::from_secs(3),
        post_messages(
            &client,
            &proxy,
            &auto_classifier_request("s", true).to_string(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(response.status(), 502);
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(body["type"], "error");
    assert!(body.get("content").is_none());
}

/// A monitor that has no verdict after a minute ends as a 504. Its row says who
/// was asked, also after a restart, and its log how far it got.
#[tokio::test]
async fn auto_classifier_without_a_verdict_in_a_minute_leaves_its_row_and_its_log() {
    let mock = MockUpstream::spawn().await;
    let working = classifier_response_sse("Working.");
    mock.push(ScriptedResponse::sse_plain(&working, 128));
    mock.push(ScriptedResponse::Silent);
    let config = routing_config(&mock, vec![codex_account("cx", "at")], "error");
    let proxy = Proxy::spawn_prepared(config, with_request_logs).await;
    let client = reqwest::Client::new();
    let main = auto_main_request("s", "sol").to_string();
    let main = post_messages(&client, &proxy, &main).await;
    main.bytes().await.expect("the main turn");
    let monitor = auto_classifier_request("s", true).to_string();
    let answer = post_messages(&client, &proxy, &monitor);
    tokio::pin!(answer);
    while mock.seen().len() < 2 {
        tokio::select! {
            early = &mut answer => panic!("nobody was asked: {}", early.status()),
            () = tokio::time::sleep(Duration::from_millis(10)) => {}
        }
    }
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(61)).await;
    tokio::time::resume();
    let answer = tokio::time::timeout(Duration::from_secs(20), answer).await;
    assert_eq!(answer.expect("a minute is over").status(), 504);

    finished_origins(&proxy, 2).await;
    let doc = get_dashboard(&proxy, Some(E2E_ADMIN_KEY)).await;
    let doc: serde_json::Value = doc.json().await.expect("dashboard document");
    let rows = doc["activity"]["completed"].as_array().expect("completed");
    let late: Vec<_> = rows.iter().filter(|r| r["status"] == 504).collect();
    assert_eq!(late.len(), 1, "{rows:?}");
    assert_eq!(late[0]["account"], "cx", "{}", late[0]);
    let history = proxy.config_path.with_file_name("activity.jsonl");
    let history = std::fs::read_to_string(history).expect("history");
    let lines = history.lines().map(serde_json::from_str);
    let lines = lines.map(|l| l.expect("json"));
    let late: Vec<serde_json::Value> = lines
        .filter(|l: &serde_json::Value| l["status"] == 504)
        .collect();
    assert_eq!(late.len(), 1, "{history}");
    assert_eq!(late[0]["account"], "cx", "{}", late[0]);
    let logs = request_logs(&proxy, 2).await;
    assert!(logs[1].contains("security monitor"), "{}", logs[1]);
    let (_, asked) = logs[1]
        .split_once("=== REQUEST (account: cx")
        .expect("asked");
    assert!(asked.contains("timed out without a verdict"), "{asked}");
}

/// Exercise Rust's real subprocess boundary without requiring npm or a paid
/// account. The bridge's own tests separately verify SDK enums produce these
/// envelopes; this fixture verifies lease/refresh/account semantics over HTTP.
#[cfg(unix)]
struct SdkProcessFixture {
    dir: TempDir,
    previous: Vec<(&'static str, Option<std::ffi::OsString>)>,
}

#[cfg(unix)]
impl SdkProcessFixture {
    fn new() -> Self {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new();
        let package = dir
            .path()
            .join("node_modules/@anthropic-ai/claude-agent-sdk");
        std::fs::create_dir_all(&package).unwrap();
        std::fs::write(package.join("package.json"), r#"{"version":"0.3.354"}"#).unwrap();
        std::fs::write(package.join("sdk.mjs"), "// fixture only").unwrap();
        let node = dir.path().join("fixture-node");
        std::fs::write(
            &node,
            r#"#!/bin/sh
base="$(dirname "$0")"
payload=$(cat)
case "$payload" in
  *at-sdk-rejected*) printf '%s\n' rejected >> "$base/calls"; cat "$base/error" ;;
  *) printf '%s\n' healthy >> "$base/calls"; cat "$base/success" ;;
esac
"#,
        )
        .unwrap();
        std::fs::set_permissions(&node, std::fs::Permissions::from_mode(0o700)).unwrap();
        let frames = [
            serde_json::json!({"type":"message_start","message":{"id":"msg_fixture","role":"assistant","content":[],"model":"claude-haiku-4-5","usage":{"input_tokens":7,"output_tokens":0}}}),
            serde_json::json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            serde_json::json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"healthy SDK account"}}),
            serde_json::json!({"type":"content_block_stop","index":0}),
            serde_json::json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"input_tokens":7,"output_tokens":3}}),
            serde_json::json!({"type":"message_stop"}),
        ];
        let mut success = "{\"status\":200}\n".to_string();
        for frame in frames {
            success += &format!(
                "event: {}\ndata: {frame}\n\n",
                frame["type"].as_str().unwrap()
            );
        }
        std::fs::write(dir.path().join("success"), success).unwrap();
        let previous = ["LLMUX_NODE", "LLMUX_CLAUDE_SDK_DIR"]
            .into_iter()
            .map(|key| (key, std::env::var_os(key)))
            .collect();
        std::env::set_var("LLMUX_NODE", node);
        std::env::set_var("LLMUX_CLAUDE_SDK_DIR", dir.path());
        Self { dir, previous }
    }

    fn rejection(&self, code: &str, status: u16) {
        let head = serde_json::json!({"status":status,"error_code":code});
        let body = serde_json::json!({"type":"error","error":{"type":"api_error","message":format!("Claude Agent SDK request failed ({code}).")}});
        std::fs::write(self.dir.path().join("error"), format!("{head}\n{body}")).unwrap();
        std::fs::write(self.dir.path().join("calls"), "").unwrap();
    }

    fn calls(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("calls")).unwrap()
    }

    /// Make the fixture node save the bridge's stdin (the request llmux hands
    /// the Agent SDK) and answer with the healthy stream.
    fn capture(&self) {
        use std::os::unix::fs::PermissionsExt;
        let node = self.dir.path().join("fixture-node");
        std::fs::write(
            &node,
            "#!/bin/sh\nbase=\"$(dirname \"$0\")\"\ncat > \"$base/payload\"\ncat \"$base/success\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&node, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    /// The Messages body of the last captured bridge request.
    fn sdk_body(&self) -> serde_json::Value {
        let payload: serde_json::Value =
            serde_json::from_slice(&std::fs::read(self.dir.path().join("payload")).unwrap())
                .unwrap();
        payload["body"].clone()
    }
}

#[cfg(unix)]
impl Drop for SdkProcessFixture {
    fn drop(&mut self) {
        for (key, value) in &self.previous {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn responses_sdk_account_rejections_fail_over_without_refresh() {
    let _lock = ENV_LOCK.lock().await;
    let fixture = SdkProcessFixture::new();
    for (code, status) in [
        ("oauth_org_not_allowed", 403),
        ("account_on_hold", 403),
        ("verification_required", 403),
        ("billing_error", 402),
    ] {
        fixture.rejection(code, status);
        let mock = MockUpstream::spawn().await;
        let proxy = Proxy::spawn(
            &mock.base_url(),
            vec![
                oauth_account("a-rejected", "at-sdk-rejected"),
                oauth_account("b-healthy", "at-sdk-healthy"),
            ],
        )
        .await;
        let response = reqwest::Client::new()
            .post(proxy.url("/v1/responses"))
            .bearer_auth(E2E_ADMIN_KEY)
            .json(&serde_json::json!({"model":"claude-haiku-4-5","input":"hi"}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "{code}");
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(
            body["output"][0]["content"][0]["text"], "healthy SDK account",
            "{code}"
        );
        assert_eq!(
            fixture.calls(),
            "rejected\nhealthy\n",
            "same request must fail over exactly once: {code}"
        );
        assert_eq!(
            mock.token_hits(),
            0,
            "account restrictions cannot be fixed by rotating OAuth tokens: {code}"
        );
        let accounts = proxy.pool.snapshot().accounts;
        assert_eq!(accounts[0].auth_failure_status, Some(status));
        for endpoint in ["/llmux/status", "/llmux/dashboard"] {
            let doc: serde_json::Value = reqwest::Client::new()
                .get(proxy.url(endpoint))
                .header("x-api-key", E2E_ADMIN_KEY)
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            let rejected = doc["accounts"]
                .as_array()
                .unwrap()
                .iter()
                .find(|a| a["name"] == "a-rejected")
                .unwrap();
            assert_eq!(rejected["auth_failure_status"], status);
            // The provider refused the account, not its token: the label and
            // the cause say so (and the fix is not a token rotation).
            assert_eq!(rejected["blocked"], format!("! {status} account rejected"));
            assert_eq!(rejected["auth_failure"]["cause"], "account_rejected");
        }
        assert!(
            !accounts[0].healthy,
            "rejected credential is excluded: {code}"
        );
        assert!(
            accounts[1].healthy,
            "healthy credential remains usable: {code}"
        );
        assert!(
            accounts.iter().all(|a| a.in_flight == 0),
            "leases released: {code}"
        );
        let persisted = config::load_path(&proxy.config_path).unwrap();
        assert!(
            matches!(&persisted.accounts[0].credential, AccountCredential::Oauth { access_token, .. } if access_token == "at-sdk-rejected")
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn responses_sdk_other_errors_keep_request_and_refresh_semantics() {
    let _lock = ENV_LOCK.lock().await;
    let fixture = SdkProcessFixture::new();
    for (code, status, expected) in [
        ("invalid_request", 400, 400),
        ("model_not_found", 404, 404),
        ("unknown", 502, 502),
        ("cloud_credential_error", 503, 502),
        // An unrecognized SDK code must not turn a generic 403 into a ban.
        ("unknown", 403, 403),
        ("authentication_failed", 401, 200),
    ] {
        fixture.rejection(code, status);
        let mock = MockUpstream::spawn().await;
        let mut config = Config {
            upstream: mock.base_url(),
            accounts: vec![oauth_account("a", "at-sdk-rejected")],
            ..Default::default()
        };
        // The 401 case counts request-owned refreshes, not a background sweep
        // over the newly returned mock token's shorter lifetime.
        config.scheduler.refresh_ahead_secs = 0;
        let proxy = Proxy::spawn_config(config).await;
        let response = reqwest::Client::new()
            .post(proxy.url("/v1/responses"))
            .bearer_auth(E2E_ADMIN_KEY)
            .json(&serde_json::json!({"model":"claude-haiku-4-5","input":"hi"}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), expected, "{code}/{status}");
        let _ = response.bytes().await.unwrap();
        let refreshed = code == "authentication_failed";
        assert_eq!(mock.token_hits(), usize::from(refreshed), "{code}");
        assert_eq!(
            fixture.calls(),
            if refreshed {
                "rejected\nhealthy\n"
            } else {
                "rejected\n"
            },
            "{code}"
        );
        assert!(
            proxy.pool.snapshot().accounts[0].healthy,
            "do not bench a credential for request/transient failure: {code}"
        );
    }
}

/// The process ends without a word. The client gets a 502, and the log says why.
#[cfg(unix)]
#[tokio::test]
async fn an_sdk_that_dies_leaves_a_request_log() {
    let _lock = ENV_LOCK.lock().await;
    let fixture = SdkProcessFixture::new();
    std::fs::write(fixture.dir.path().join("error"), "").expect("nothing to say");
    let config = Config {
        upstream: "http://127.0.0.1:9".into(),
        accounts: vec![oauth_account("a", "at-sdk-rejected")],
        ..Default::default()
    };
    let proxy = Proxy::spawn_prepared(config, with_request_logs).await;
    let response = reqwest::Client::new()
        .post(proxy.url("/v1/responses"))
        .bearer_auth(E2E_ADMIN_KEY)
        .json(&serde_json::json!({"model":"claude-haiku-4-5","input":"hi"}))
        .send()
        .await
        .expect("an answer");
    assert_eq!(response.status(), 502);
    let logs = request_logs(&proxy, 1).await;
    let why = "=== ERROR ===\nClaude Agent SDK exited before a valid response";
    assert!(logs[0].contains(why), "{}", logs[0]);
}

// Sanitized shapes from Claude Code 2.1.292 captures #50/#55, 2026-10-07.
fn internal_quota(session: &str) -> serde_json::Value {
    serde_json::json!({"model":"haiku","max_tokens":1,"metadata":{"user_id":session},"messages":[{"role":"user","content":"quota"}]})
}
fn internal_title(session: &str, stream: bool) -> serde_json::Value {
    serde_json::json!({"model":"haiku","max_tokens":32000,"stream":stream,"temperature":1,"thinking":{"type":"disabled"},"tools":[],"metadata":{"user_id":session},
        "system":[{"type":"text","text":"x-anthropic-billing-header: cc_version=2.1.292;"},{"type":"text","text":"You are Claude Code, Anthropic's official CLI for Claude."},{"type":"text","text":"You are naming a coding session so the user can pick it out of a long list of sessions. Return JSON with a single title field."}],
        "messages":[{"role":"user","content":"<session>Inspect the fixture</session>\nWrite the title in the predominant language of the session."}],
        "output_config":{"format":{"type":"json_schema","schema":llmux::proxy::internal_requests::title_schema()}}})
}
fn resolved_alias(alias: &str) -> String {
    llmux::provider::codex::effective_request_meta(
        &serde_json::json!({"model":alias}),
        &llmux::provider::codex::CodexShape {
            model: alias.into(),
            client_model: None,
            fast: false,
            effort: None,
        },
    )
    .0
}
#[tokio::test]
async fn internal_routing_initial_quota_uses_validated_hint_and_real_codex_headers() {
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::sse_codex(
        &classifier_response_sse("ok"),
        128,
        &[("x-codex-primary-used-percent", "23")],
    ));
    let mut config = routing_config(&mock, vec![codex_account("cx", "at-codex")], "error");
    config.codex.reasoning_effort = Some("ultra".into());
    config.codex.client_model = Some("global-override".into());
    let proxy = Proxy::spawn_config(config).await;
    let client = reqwest::Client::new();
    let response = client
        .post(proxy.url("/v1/messages"))
        .header("x-api-key", "client-supplied-key")
        .header("x-llmux-claude-launch-model", "sol")
        .header("x-llmux-claude-launch-time", epoch_ms_now().to_string())
        .json(&internal_quota("bootstrap"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["x-codex-primary-used-percent"], "23");
    assert_eq!(response.headers()["x-llmux-quota-mode"], "availability");
    assert!(!response
        .headers()
        .keys()
        .any(|h| h.as_str().starts_with("anthropic-ratelimit")));
    let message: serde_json::Value = response.json().await.unwrap();
    assert_eq!(message["model"], resolved_alias("luna"));
    let seen = mock.seen();
    let body: serde_json::Value = serde_json::from_slice(&seen[0].body).unwrap();
    assert_eq!(body["model"], resolved_alias("luna"));
    assert_eq!(body["reasoning"]["effort"], "low");
    for hint in [None, Some("gpt-made-up"), Some("sol[1m][1m]")] {
        let mut request = client
            .post(proxy.url("/v1/messages"))
            .header("x-api-key", "client-supplied-key")
            .json(&internal_quota("bootstrap"));
        if let Some(hint) = hint {
            request = request.header("x-llmux-claude-launch-model", hint);
        }
        assert_eq!(
            request.send().await.unwrap().status(),
            404,
            "hint must not create persistent session state"
        );
    }
    for timestamp in [
        None,
        Some("0".to_string()),
        Some((epoch_ms_now() + 60_000).to_string()),
    ] {
        let mut request = client
            .post(proxy.url("/v1/messages"))
            .header("x-api-key", "client-supplied-key")
            .header("x-llmux-claude-launch-model", "sol")
            .json(&internal_quota("expired"));
        if let Some(timestamp) = timestamp {
            request = request.header("x-llmux-claude-launch-time", timestamp);
        }
        assert_eq!(request.send().await.unwrap().status(), 404);
    }
    assert_eq!(mock.seen().len(), 1);
}
#[tokio::test]
async fn internal_routing_title_schema_temperature_and_effective_model_both_legs() {
    for stream in [false, true] {
        let mock = MockUpstream::spawn().await;
        for text in ["Working.", r#"{"title":"Fixture inspection"}"#] {
            mock.push(ScriptedResponse::sse_plain(
                &classifier_response_sse(text),
                256,
            ));
        }
        let mut config = routing_config(&mock, vec![codex_account("cx", "at-codex")], "error");
        config.codex.client_model = Some("global-override".into());
        config.claude_code.gpt_model_mapping.haiku = "terra".into();
        let proxy = Proxy::spawn_config(config).await;
        let client = reqwest::Client::new();
        post_messages(
            &client,
            &proxy,
            &auto_main_request("title-s", "sol").to_string(),
        )
        .await
        .bytes()
        .await
        .unwrap();
        let request = internal_title("title-s", stream);
        let classified =
            llmux::proxy::classify::classify("/v1/messages", request.to_string().as_bytes());
        assert_eq!(classified.kind, "title");
        let response = post_messages(&client, &proxy, &request.to_string()).await;
        assert_eq!(response.status(), 200);
        assert!(response.headers()["x-llmux-omitted-fields"]
            .to_str()
            .unwrap()
            .contains("temperature"));
        let text = response.text().await.unwrap();
        assert!(text.contains(&resolved_alias("terra")), "{text}");
        assert!(!text.contains("global-override"));
        let body: serde_json::Value = serde_json::from_slice(&mock.seen()[1].body).unwrap();
        assert_eq!(body["model"], resolved_alias("terra"));
        assert_eq!(
            body["text"]["format"]["schema"],
            llmux::proxy::internal_requests::title_schema()
        );
        assert_eq!(body["text"]["format"]["strict"], true);
        assert_eq!(body["reasoning"]["effort"], "low");
        assert!(body.get("temperature").is_none());
        let strict = client
            .post(proxy.url("/v1/messages"))
            .header("x-api-key", "client-supplied-key")
            .header("x-llmux-compatibility", "strict")
            .json(&request)
            .send()
            .await
            .unwrap();
        assert_eq!(strict.status(), 400);
        let mut generic = auto_main_request("title-s", "sol");
        generic["temperature"] = serde_json::json!(1);
        assert_eq!(
            post_messages(&client, &proxy, &generic.to_string())
                .await
                .status(),
            400
        );
        assert_eq!(mock.seen().len(), 2);
    }
}
#[tokio::test]
async fn internal_routing_configured_tiers_and_security_override_do_not_hijack_main_switch() {
    let mock = MockUpstream::spawn().await;
    for _ in 0..4 {
        mock.push(ScriptedResponse::sse_plain(
            &classifier_response_sse("Working."),
            256,
        ));
    }
    mock.push(ScriptedResponse::sse_plain(
        &classifier_response_sse("<severity>5</severity>"),
        256,
    ));
    mock.push(ScriptedResponse::ok(MockUpstream::DEFAULT_OK));
    mock.push(ScriptedResponse::ok(MockUpstream::DEFAULT_OK));
    let mut config = routing_config(
        &mock,
        vec![
            codex_account("cx", "at-codex"),
            oauth_account("cl", "at-claude"),
        ],
        "error",
    );
    config.claude_code.gpt_model_mapping.opus = "luna".into();
    config.claude_code.gpt_model_mapping.sonnet = "sol".into();
    config.claude_code.gpt_model_mapping.haiku = "terra".into();
    config.claude_code.auto_classifier_model = "terra".into();
    let proxy = Proxy::spawn_config(config).await;
    let client = reqwest::Client::new();
    post_messages(
        &client,
        &proxy,
        &auto_main_request("tiers", "sol").to_string(),
    )
    .await
    .bytes()
    .await
    .unwrap();
    for (tier, target) in [("opus", "luna"), ("sonnet", "sol"), ("haiku", "terra")] {
        let mut worker = auto_main_request("tiers", tier);
        worker["system"][0]["text"] =
            serde_json::json!("x-anthropic-billing-header: cc_is_subagent=true;");
        worker["output_config"] = serde_json::json!({"effort":"high"});
        let response = post_messages(&client, &proxy, &worker.to_string()).await;
        assert_eq!(response.status(), 200);
        response.bytes().await.unwrap();
        let body: serde_json::Value =
            serde_json::from_slice(&mock.seen().last().unwrap().body).unwrap();
        assert_eq!(body["model"], resolved_alias(target));
        assert_eq!(body["reasoning"]["effort"], "high");
    }
    let response = post_messages(
        &client,
        &proxy,
        &auto_classifier_request("tiers", false).to_string(),
    )
    .await;
    assert_eq!(response.status(), 200);
    response.bytes().await.unwrap();
    let body: serde_json::Value = serde_json::from_slice(&mock.seen()[4].body).unwrap();
    assert_eq!(body["model"], resolved_alias("terra"));
    assert_eq!(body["reasoning"]["effort"], "medium");
    // A human asking for the old title phrase is still an authoritative MAIN.
    let mut main = auto_main_request("tiers", "sonnet");
    main["messages"][0]["content"] = serde_json::json!("Write a 5-10 word title for my code");
    let response = post_messages(&client, &proxy, &main.to_string()).await;
    assert_eq!(response.status(), 200);
    response.bytes().await.unwrap();
    let response = client
        .post(proxy.url("/v1/messages"))
        .header("x-api-key", "client-supplied-key")
        .header("x-llmux-claude-launch-model", "sol")
        .header("x-llmux-claude-launch-time", epoch_ms_now().to_string())
        .json(&internal_quota("tiers"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    response.bytes().await.unwrap();
    let seen = mock.seen();
    assert_eq!(seen.len(), 7);
    assert_eq!(seen[5].authorization.as_deref(), Some("Bearer at-claude"));
    assert_eq!(seen[6].authorization.as_deref(), Some("Bearer at-claude"));
    assert!(seen.iter().all(|r| r.launch_model_hint.is_none()));
}

#[tokio::test]
async fn internal_routing_unknown_session_pinned_count_and_disabled_are_unchanged() {
    for disabled in [false, true] {
        let mock = MockUpstream::spawn().await;
        let mut config = routing_config(&mock, vec![codex_account("cx", "at-codex")], "error");
        config.routing.enabled = !disabled;
        let proxy = Proxy::spawn_config(config).await;
        let client = reqwest::Client::new();
        for path in ["/v1/messages", "/llmux/claude/v1/messages"] {
            let response = client
                .post(proxy.url(path))
                .header("x-api-key", "client-supplied-key")
                .header("x-llmux-claude-launch-model", "sol")
                .header("x-llmux-claude-launch-time", "0")
                .json(&internal_title("unknown", false))
                .send()
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                if path.starts_with("/llmux/") {
                    403
                } else if disabled {
                    400
                } else {
                    404
                }
            ); // normal auth/compatibility contracts
        }
        let response = client
            .post(proxy.url("/v1/messages/count_tokens"))
            .header("x-api-key", "client-supplied-key")
            .header("x-llmux-claude-launch-model", "sol")
            .header("x-llmux-claude-launch-time", "0")
            .json(&internal_quota("unknown"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), if disabled { 200 } else { 404 });
        assert!(mock.seen().is_empty());
    }
}

#[tokio::test]
async fn internal_routing_title_before_first_main_uses_fresh_hint_without_seeding_session() {
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::sse_plain(
        &classifier_response_sse(r#"{"title":"Fixture inspection"}"#),
        256,
    ));
    let mut config = routing_config(&mock, vec![codex_account("cx", "at-codex")], "error");
    config.claude_code.gpt_model_mapping.haiku = "terra".into();
    config.codex.client_model = Some("global-main-override".into());
    let proxy = Proxy::spawn_config(config).await;
    let client = reqwest::Client::new();
    let title = internal_title("title-before-main", true);
    let request = || {
        client
            .post(proxy.url("/v1/messages"))
            .header("x-api-key", "client-supplied-key")
            .json(&title)
    };
    // Real native race: title starts before any authoritative main execution.
    let response = request()
        .header("x-llmux-claude-launch-model", "sol")
        .header("x-llmux-claude-launch-time", epoch_ms_now().to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        200,
        "initial title must work with no Claude account"
    );
    let text = response.text().await.unwrap();
    assert!(text.contains(&resolved_alias("terra")));
    assert!(!text.contains("global-main-override"));
    let seen = mock.seen();
    let sent: serde_json::Value = serde_json::from_slice(&seen[0].body).unwrap();
    assert_eq!(sent["model"], resolved_alias("terra"));
    assert_eq!(
        sent["text"]["format"]["schema"],
        llmux::proxy::internal_requests::title_schema()
    );
    // Hint use must not seed session state. Missing/expired/unknown hints stay Claude.
    for (model, time) in [
        (None, None),
        (Some("sol"), Some("0".to_string())),
        (Some("gpt-unknown"), Some(epoch_ms_now().to_string())),
    ] {
        let mut call = request();
        if let Some(model) = model {
            call = call.header("x-llmux-claude-launch-model", model);
        }
        if let Some(time) = time {
            call = call.header("x-llmux-claude-launch-time", time);
        }
        assert_eq!(call.send().await.unwrap().status(), 404);
    }
    // A known Claude main choice wins even over a still-fresh GPT launch hint.
    let main = post_messages(
        &client,
        &proxy,
        &auto_main_request("title-before-main", "sonnet").to_string(),
    )
    .await;
    assert_eq!(main.status(), 404);
    let response = request()
        .header("x-llmux-claude-launch-model", "sol")
        .header("x-llmux-claude-launch-time", epoch_ms_now().to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 404);
    assert_eq!(mock.seen().len(), 1);
}

/// The Haiku 4.5 float, wired end to end (2026-10-23): a bare
/// `claude-haiku-4-5-20251001` request is forwarded unchanged and recorded
/// under that id, while a billing-header-first (Claude Code-shaped) one is
/// forwarded as `claude-haiku-5-5` and recorded as `claude-haiku-5-5` — the
/// entry-time predicate and the provider's rewrite must agree.
#[tokio::test]
async fn haiku_4_5_float_reaches_upstream_and_activity_consistently() {
    let mock = MockUpstream::spawn().await;
    for _ in 0..2 {
        mock.push(ScriptedResponse::ok(
            r#"{"id":"msg_h","type":"message","usage":{"input_tokens":3,"output_tokens":2}}"#,
        ));
    }
    let proxy = Proxy::spawn(&mock.base_url(), vec![oauth_account("a", "at-a")]).await;
    let client = reqwest::Client::new();
    let bare = serde_json::json!({
        "model": "claude-haiku-4-5-20251001",
        "max_tokens": 16,
        "messages": [{"role": "user", "content": "hi"}],
    });
    let mut shaped = bare.clone();
    shaped["system"] = serde_json::json!([
        {"type": "text", "text": "x-anthropic-billing-header: cc_version=2.1.292; cc_entrypoint=cli;"},
        {"type": "text", "text": "You are Claude Code, Anthropic's official CLI for Claude."},
    ]);
    for body in [&bare, &shaped] {
        let response = post_messages(&client, &proxy, &body.to_string()).await;
        assert_eq!(response.status(), 200);
        response.bytes().await.unwrap();
    }

    let seen = mock.seen();
    assert_eq!(seen.len(), 2);
    let wire = |i: usize| -> serde_json::Value {
        serde_json::from_slice(&seen[i].body).expect("upstream json")
    };
    assert_eq!(
        wire(0)["model"],
        "claude-haiku-4-5-20251001",
        "bare: no float"
    );
    assert_eq!(
        wire(1)["model"],
        "claude-haiku-5-5",
        "claude code-shaped: float"
    );

    // The activity record names the same model per request (the dashboard's
    // per-model rows are keyed by the recorded model).
    let mut models: Vec<String> = Vec::new();
    for _ in 0..200 {
        let doc: serde_json::Value = get_dashboard(&proxy, Some(E2E_ADMIN_KEY))
            .await
            .json()
            .await
            .expect("dashboard json");
        models = doc["model_usage"]
            .as_array()
            .map(|rows| {
                rows.iter()
                    .filter(|r| r["group"] == "claude" && r["requests"] == 1)
                    .filter_map(|r| r["model"].as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        if models.len() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    models.sort();
    assert_eq!(
        models,
        vec!["claude-haiku-4-5-20251001", "claude-haiku-5-5"]
    );
}

// ---------------------------------------------------------------------------
// Claude Code harness requests follow the main provider (.prd/27, 2026-11-12)
// ---------------------------------------------------------------------------

// Sanitized wire shapes from Claude Code 2.1.322 (raw-io 2026-11-12, warmup
// #50915/#50903, title #50916/#50904, status classifier #48932). Session
// identity is the current JSON-in-string `metadata.user_id`.
fn harness_session(session: &str) -> String {
    serde_json::json!({"device_id":"dev-fixture","account_uuid":"acct-fixture","session_id":session})
        .to_string()
}
fn harness_billing() -> serde_json::Value {
    serde_json::json!({"type":"text","text":"x-anthropic-billing-header: cc_version=2.1.322; cc_entrypoint=cli;"})
}
fn harness_warmup(session: &str, model: &str) -> serde_json::Value {
    serde_json::json!({"model":model,"max_tokens":1,"metadata":{"user_id":harness_session(session)},
        "system":[harness_billing(),{"type":"text","text":"You are Claude Code, Anthropic's official CLI for Claude."}],
        "messages":[{"role":"user","content":[{"type":"text","text":"Hi"}]}]})
}
fn harness_title(session: &str, stream: bool) -> serde_json::Value {
    serde_json::json!({"model":"claude-haiku-5-5","max_tokens":128000,"stream":stream,"tools":[],
        "metadata":{"user_id":harness_session(session)},
        "system":[harness_billing(),{"type":"text","text":"You are Claude Code, Anthropic's official CLI for Claude."},
            {"type":"text","text":"You are naming a coding session so the user can pick it out of a long list of sessions. Return JSON with a single \"title\" field."}],
        "messages":[{"role":"user","content":[{"type":"text","text":"<session>Inspect the fixture folder</session>"}]}],
        "output_config":{"effort":"medium","format":{"type":"json_schema","schema":llmux::proxy::internal_requests::title_schema()}}})
}
fn harness_status(session: &str) -> serde_json::Value {
    serde_json::json!({"model":"claude-haiku-5-5","max_tokens":3072,"metadata":{"user_id":harness_session(session)},
        "system":[harness_billing(),{"type":"text","text":"A user kicked off a Claude Code agent to do a coding task and walked away. Read the tail of what the agent just said and decide which of four states it's in."}],
        "messages":[{"role":"user","content":"Current state: working (for 3m)\nTool calls so far: Read×1\nUser's most recent ask: \"inspect the fixture\"\n\nAssistant message tail (last 0 chars):\n"}]})
}
fn harness_main(session: &str, model: &str) -> serde_json::Value {
    let mut body = auto_main_request("unused", model);
    body["metadata"]["user_id"] = serde_json::json!(harness_session(session));
    body
}
fn harness_monitor(session: &str) -> serde_json::Value {
    let mut body = auto_classifier_request("unused", false);
    body["metadata"]["user_id"] = serde_json::json!(harness_session(session));
    body
}
fn harness_subagent(session: &str, model: &str, effort: &str) -> serde_json::Value {
    serde_json::json!({"model":model,"metadata":{"user_id":harness_session(session)},
        "output_config":{"effort":effort},
        "system":[{"type":"text","text":"x-anthropic-billing-header: cc_version=2.1.322; cc_entrypoint=cli; cc_is_subagent=true;"},
            {"type":"text","text":"You are Claude Code, Anthropic's official CLI for Claude, running within the Claude Agent SDK."}],
        "tools":[{"name":"Read","description":"Read a fixture","input_schema":{"type":"object"}}],
        "messages":[{"role":"user","content":"Explore the fixture"}]})
}
fn grok_routing_account(mock: &MockUpstream) -> AccountConfig {
    AccountConfig {
        name: "grok:fixture".into(),
        credential: AccountCredential::Grok {
            subject: "sub-fixture".into(),
            access_token: "at-grok".into(),
            refresh_token: "rt-grok".into(),
            expires_at_ms: far_future_ms(),
            token_endpoint: format!("{}/v1/oauth/token", mock.base_url()),
            last_refresh_ms: None,
        },
    }
}
/// Launch-hint headers as an older `llmux run` wrote them: a Claude model,
/// hours before the session's `/model` switch (live #50916: 4.5 hours).
fn stale_launch(request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
    request
        .header("x-llmux-claude-launch-model", "claude-opus-5-5[1m]")
        .header(
            "x-llmux-claude-launch-time",
            (epoch_ms_now() - 16_000_000).to_string(),
        )
}
fn upstream_body(mock: &MockUpstream, index: usize) -> serde_json::Value {
    serde_json::from_slice(&mock.seen()[index].body).unwrap()
}

#[tokio::test]
async fn claude_code_routed_helper_does_not_attempt_an_interrupted_read() {
    use serde_json::json;
    let client = reqwest::Client::new();
    for (flavor, model) in [(CompatFlavor::Codex, "astra"), (CompatFlavor::Grok, "grok")] {
        let mock = MockUpstream::spawn().await;
        let mut config = flavor.config(&mock);
        config.routing.enabled = true;
        let proxy = Proxy::spawn_config(config).await;
        mock.push(ScriptedResponse::sse_plain(COMPAT_RESPONSES_SSE, 128));
        let warmup = harness_warmup("helper-cap", model);
        let first = post_claude_code(&client, &proxy, &warmup.to_string()).await;
        assert_eq!(first.status(), 200);
        first.bytes().await.unwrap();
        let mut helper = harness_subagent("helper-cap", "claude-sonnet-5-5", "medium");
        helper["stream"] = json!(true);
        helper["thinking"] = json!({"type":"adaptive"});
        let wire: String = [
            json!({"type":"response.output_item.done","item":{"type":"reasoning","id":"r","encrypted_content":"opaque"}}),
            json!({"type":"response.output_item.added","item":{"type":"function_call","id":"f","call_id":"cut","name":"Read","arguments":""}}),
            json!({"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"}}}),
        ].iter().map(|frame| format!("data: {frame}\n\n")).collect();
        mock.push(ScriptedResponse::sse_plain(&wire, 19));
        let res = post_claude_code(&client, &proxy, &helper.to_string()).await;
        assert_eq!(res.status(), 200);
        let sse = res.text().await.unwrap();
        assert!(
            sse.contains("max_tokens") && sse.contains("signature_delta"),
            "{sse}"
        );
        assert!(!sse.contains("tool_use"), "{flavor:?}: {sse}");
    }
}

/// Spec A1 (live #50915 → #50916): the title starts before the first main
/// turn and the launch hint is stale. The session's own warmup names the main
/// model, so the title still reaches the Codex haiku-tier alias (`luna`).
#[tokio::test]
async fn harness_title_before_first_main_follows_the_gpt_warmup() {
    for stream in [false, true] {
        let mock = MockUpstream::spawn().await;
        for text in ["Hi", r#"{"title":"Fixture folder"}"#] {
            mock.push(ScriptedResponse::sse_plain(
                &classifier_response_sse(text),
                256,
            ));
        }
        // No Claude account: a leak to Claude would answer 404.
        let proxy = Proxy::spawn_config(routing_config(
            &mock,
            vec![codex_account("cx", "at-codex")],
            "error",
        ))
        .await;
        let client = reqwest::Client::new();
        let session = format!("a1-{stream}");
        let send = |body: serde_json::Value| {
            stale_launch(
                client
                    .post(proxy.url("/v1/messages"))
                    .header("x-api-key", "client-supplied-key"),
            )
            .json(&body)
            .send()
        };
        let warmup = send(harness_warmup(&session, "astra")).await.unwrap();
        assert_eq!(warmup.status(), 200);
        warmup.bytes().await.unwrap();
        let title = send(harness_title(&session, stream)).await.unwrap();
        assert_eq!(title.status(), 200, "title must not leak to Claude");
        let text = title.text().await.unwrap();
        assert!(text.contains(&resolved_alias("luna")), "{text}");
        let sent = upstream_body(&mock, 1);
        assert_eq!(sent["model"], resolved_alias("luna"));
        assert_eq!(sent["reasoning"]["effort"], "low");
        assert_eq!(
            sent["text"]["format"]["schema"],
            llmux::proxy::internal_requests::title_schema()
        );
        assert_eq!(mock.seen().len(), 2);
    }
}

/// Spec A2–A4 (live #50903/#50904/#50909): in a Grok main session every
/// harness request stays on Grok — the configured pin (the `grok` alias) —
/// at a lowered, request-owned effort that wins over the global `xhigh`.
#[tokio::test]
async fn harness_requests_in_a_grok_session_use_the_grok_pin_at_lower_effort() {
    let mock = MockUpstream::spawn().await;
    for text in [
        "Hi",
        r#"{"title":"Fixture folder"}"#,
        "Working.",
        "<severity>5</severity>",
        r#"{"state":"working"}"#,
        "Explored.",
        "Explored.",
    ] {
        mock.push(ScriptedResponse::sse_plain(
            &classifier_response_sse(text),
            256,
        ));
    }
    let mut config = routing_config(&mock, vec![grok_routing_account(&mock)], "error");
    config.grok.upstream = mock.base_url();
    config.grok.reasoning_effort = Some("xhigh".into());
    let pin = config.grok.default_model.clone();
    let proxy = Proxy::spawn_config(config).await;
    let client = reqwest::Client::new();
    let post = |body: serde_json::Value| {
        let (client, proxy) = (&client, &proxy);
        async move { post_messages(client, proxy, &body.to_string()).await }
    };
    let s = "grok-session";

    assert_eq!(post(harness_warmup(s, "grok")).await.status(), 200);
    let title = post(harness_title(s, false)).await;
    assert_eq!(title.status(), 200, "title must stay on Grok");
    let title: serde_json::Value = title.json().await.unwrap();
    assert_eq!(title["content"][0]["text"], r#"{"title":"Fixture folder"}"#);
    let sent = upstream_body(&mock, 1);
    assert_eq!(sent["model"], pin.as_str());
    assert_eq!(sent["reasoning"]["effort"], "low");
    assert_eq!(
        sent["text"]["format"]["schema"],
        llmux::proxy::internal_requests::title_schema()
    );

    let main = post(harness_main(s, "grok")).await;
    assert_eq!(main.status(), 200);
    main.bytes().await.unwrap();
    assert_eq!(
        upstream_body(&mock, 2)["reasoning"]["effort"],
        "xhigh",
        "the main turn keeps the global effort"
    );

    let monitor = post(harness_monitor(s)).await;
    let status = monitor.status();
    let verdict: serde_json::Value = monitor.json().await.unwrap();
    assert_eq!(
        status, 200,
        "monitor must work with no Claude account: {verdict}"
    );
    assert_eq!(verdict["content"][0]["text"], "<severity>5");
    assert_eq!(verdict["stop_reason"], "stop_sequence");
    let sent = upstream_body(&mock, 3);
    assert_eq!(sent["model"], pin.as_str());
    assert_eq!(sent["reasoning"]["effort"], "medium");

    let status = post(harness_status(s)).await;
    assert_eq!(status.status(), 200, "status classifier must stay on Grok");
    status.bytes().await.unwrap();
    assert_eq!(upstream_body(&mock, 4)["reasoning"]["effort"], "low");

    // Helper turns keep the client's effort, capped by the tier they name.
    for (index, model, effort, expected) in [
        (5, "claude-haiku-5-5", "high", "low"),
        (6, "claude-opus-5-5", "max", "high"),
    ] {
        let helper = post(harness_subagent(s, model, effort)).await;
        assert_eq!(helper.status(), 200, "{model}");
        helper.bytes().await.unwrap();
        let sent = upstream_body(&mock, index);
        assert_eq!(sent["model"], pin.as_str(), "{model}");
        assert_eq!(sent["reasoning"]["effort"], expected, "{model}");
    }
    assert_eq!(mock.seen().len(), 7);
}

/// Spec A4 (live #48932): the notification status classifier is a harness
/// request — classified `status`, served by `luna` at low effort in a GPT
/// main session.
#[tokio::test]
async fn harness_status_classifier_in_a_gpt_session_routes_to_luna() {
    let request = harness_status("status-s");
    assert_eq!(
        llmux::proxy::classify::classify("/v1/messages", request.to_string().as_bytes()).kind,
        "status"
    );
    let mock = MockUpstream::spawn().await;
    for text in ["Working.", r#"{"state":"done"}"#] {
        mock.push(ScriptedResponse::sse_plain(
            &classifier_response_sse(text),
            256,
        ));
    }
    let proxy = Proxy::spawn_config(routing_config(
        &mock,
        vec![codex_account("cx", "at-codex")],
        "error",
    ))
    .await;
    let client = reqwest::Client::new();
    let main = post_messages(
        &client,
        &proxy,
        &harness_main("status-s", "astra").to_string(),
    )
    .await;
    assert_eq!(main.status(), 200);
    main.bytes().await.unwrap();
    let response = post_messages(&client, &proxy, &request.to_string()).await;
    assert_eq!(
        response.status(),
        200,
        "status classifier must not leak to Claude"
    );
    let message: serde_json::Value = response.json().await.unwrap();
    assert_eq!(message["model"], resolved_alias("luna"));
    let sent = upstream_body(&mock, 1);
    assert_eq!(sent["model"], resolved_alias("luna"));
    assert_eq!(sent["reasoning"]["effort"], "low");
}

/// Spec A6/A7: a warmup naming Claude after a GPT main turn does not clear
/// GPT context (only a main turn does), and the default Codex tiers are
/// `terra`/`terra`/`luna` — never `sol`.
#[tokio::test]
async fn harness_warmup_never_overrides_a_main_turn_and_codex_tiers_avoid_sol() {
    let mock = MockUpstream::spawn().await;
    // One FIFO serves every upstream: main (codex), warmup (claude), then
    // title and two helpers (codex).
    mock.push(ScriptedResponse::sse_plain(
        &classifier_response_sse("Working."),
        256,
    ));
    mock.push(ScriptedResponse::ok(
        r#"{"id":"msg_w","type":"message","content":[],"usage":{"input_tokens":1,"output_tokens":1}}"#,
    ));
    for _ in 0..3 {
        mock.push(ScriptedResponse::sse_plain(
            &classifier_response_sse(r#"{"title":"Fixture"}"#),
            256,
        ));
    }
    let proxy = Proxy::spawn_config(routing_config(
        &mock,
        vec![
            oauth_account("claude-acct", "at-claude"),
            codex_account("cx", "at-codex"),
        ],
        "error",
    ))
    .await;
    let client = reqwest::Client::new();
    let post = |body: serde_json::Value| {
        let (client, proxy) = (&client, &proxy);
        async move { post_messages(client, proxy, &body.to_string()).await }
    };
    let s = "a6";
    let main = post(harness_main(s, "astra")).await;
    assert_eq!(main.status(), 200);
    main.bytes().await.unwrap();
    let warmup = post(harness_warmup(s, "claude-opus-5-5")).await;
    assert_eq!(warmup.status(), 200);
    warmup.bytes().await.unwrap();
    assert_eq!(
        mock.seen()[1].authorization.as_deref(),
        Some("Bearer at-claude")
    );
    let title = post(harness_title(s, false)).await;
    assert_eq!(title.status(), 200);
    title.bytes().await.unwrap();
    assert_eq!(upstream_body(&mock, 2)["model"], resolved_alias("luna"));
    for (index, model, alias) in [
        (3, "claude-opus-5-5", "terra"),
        (4, "claude-sonnet-5-5", "terra"),
    ] {
        let helper = post(harness_subagent(s, model, "high")).await;
        assert_eq!(helper.status(), 200, "{model}");
        helper.bytes().await.unwrap();
        let sent = upstream_body(&mock, index);
        assert_eq!(sent["model"], resolved_alias(alias), "{model}");
        assert_ne!(sent["model"], resolved_alias("sol"), "{model}");
    }
}

/// Review finding (llmux#288): only a monitor naming a Claude tier is
/// rerouted. A monitor whose model is an explicit non-tier choice keeps normal
/// routing even in a Codex or Grok main session.
#[tokio::test]
async fn harness_monitor_naming_a_non_tier_model_is_not_rerouted() {
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::sse_plain(
        &classifier_response_sse("Hi"),
        256,
    ));
    // Codex only: a monitor naming `claude-fable-5-2` must not reach Codex.
    let proxy = Proxy::spawn_config(routing_config(
        &mock,
        vec![codex_account("cx", "at-codex")],
        "error",
    ))
    .await;
    let client = reqwest::Client::new();
    let warmup = post_messages(&client, &proxy, &harness_warmup("m", "astra").to_string()).await;
    assert_eq!(warmup.status(), 200);
    warmup.bytes().await.unwrap();
    let mut monitor = harness_monitor("m");
    monitor["model"] = serde_json::json!("claude-fable-5-2");
    let response = post_messages(&client, &proxy, &monitor.to_string()).await;
    assert_eq!(
        response.status(),
        404,
        "an explicit fable monitor keeps normal (Claude) routing"
    );
    assert_eq!(mock.seen().len(), 1, "only the warmup reached upstream");
}

/// Live 2026-11-12 on the deployed preview: after `/clear` Claude Code starts
/// a new session with NO warmup, the launch hint is past 120 s, and the title
/// still starts 70–350 ms before the session's first main turn. The title of
/// an unknown session waits (bounded) for that main turn instead of falling
/// through to Claude.
#[tokio::test]
async fn harness_title_after_clear_waits_for_the_first_main_turn() {
    let mock = MockUpstream::spawn().await;
    for text in [r#"{"title":"Fixture folder"}"#, "Working."] {
        mock.push(ScriptedResponse::sse_plain(
            &classifier_response_sse(text),
            256,
        ));
    }
    // Codex only: a title that falls through to Claude answers 404.
    let proxy = Proxy::spawn_config(routing_config(
        &mock,
        vec![codex_account("cx", "at-codex")],
        "error",
    ))
    .await;
    let client = reqwest::Client::new();
    let title = {
        let (client, url) = (client.clone(), proxy.url("/v1/messages"));
        tokio::spawn(async move {
            stale_launch(client.post(url).header("x-api-key", "client-supplied-key"))
                .json(&harness_title("after-clear", false))
                .send()
                .await
                .unwrap()
        })
    };
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let main = post_messages(
        &client,
        &proxy,
        &harness_main("after-clear", "astra").to_string(),
    )
    .await;
    assert_eq!(main.status(), 200);
    main.bytes().await.unwrap();
    let title = title.await.unwrap();
    assert_eq!(
        title.status(),
        200,
        "title must wait for the main turn, not leak to Claude"
    );
    title.bytes().await.unwrap();
    let models: Vec<String> = mock
        .seen()
        .iter()
        .map(|r| {
            serde_json::from_slice::<serde_json::Value>(&r.body).unwrap()["model"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        })
        .collect();
    assert!(models.contains(&resolved_alias("luna")), "{models:?}");

    // No main turn ever arrives: the wait is bounded and the title keeps
    // normal routing (Claude → 404 here).
    let started = std::time::Instant::now();
    let lone = post_messages(&client, &proxy, &harness_title("lonely", false).to_string()).await;
    let waited = started.elapsed();
    assert_eq!(lone.status(), 404);
    assert!(
        waited >= std::time::Duration::from_millis(2500)
            && waited < std::time::Duration::from_secs(8),
        "bounded wait: {waited:?}"
    );
}

/// Review finding on #290 (P2): a launch hint fresh when the title arrives
/// (117.5 s old: 2.5 s of slack for a loaded test host, yet past 120 s once
/// the 3 s wait has run) must not expire during the bounded wait for a main
/// turn.
#[tokio::test]
async fn harness_title_launch_hint_is_judged_at_arrival() {
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::sse_plain(
        &classifier_response_sse(r#"{"title":"Fixture folder"}"#),
        256,
    ));
    let proxy = Proxy::spawn_config(routing_config(
        &mock,
        vec![codex_account("cx", "at-codex")],
        "error",
    ))
    .await;
    let response = reqwest::Client::new()
        .post(proxy.url("/v1/messages"))
        .header("x-api-key", "client-supplied-key")
        .header("x-llmux-claude-launch-model", "astra")
        .header(
            "x-llmux-claude-launch-time",
            (epoch_ms_now() - 117_500).to_string(),
        )
        .json(&harness_title("hint-at-arrival", false))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200, "the hint was fresh on arrival");
    let message: serde_json::Value = response.json().await.unwrap();
    assert_eq!(message["model"], resolved_alias("luna"));
}

// ---------------------------------------------------------------------------
// Gemini API ingress (`llmux run --agy`, #316): agy-shaped requests through
// the real HTTP boundary to every backend kind.
// ---------------------------------------------------------------------------

/// The agy 1.5.13 request shape (live capture 2026-11-21): system prompt as a
/// user-role Content, one `functionDeclarations` entry per tool with an
/// OpenAPI-subset schema, `labels`, and agy's default thinking config.
fn agy_body(contents: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "contents": contents,
        "systemInstruction": {"role": "user", "parts": [{"text": "You are Antigravity."}]},
        "tools": [{"functionDeclarations": [{
            "name": "run_command",
            "description": "Execute a command in the workspace.",
            "parameters": {"type": "OBJECT", "properties": {
                "CommandLine": {"type": "STRING", "minLength": "1"},
                "WaitMsBeforeAsync": {"type": "INTEGER"},
            }, "required": ["CommandLine"]},
        }]}],
        "generationConfig": {"maxOutputTokens": 64000,
                             "thinkingConfig": {"includeThoughts": true, "thinkingBudget": 1024}},
        "labels": {"cascade_id": "c-1", "client": "antigravity-cli"},
    })
}

fn agy_user(text: &str) -> serde_json::Value {
    serde_json::json!({"role": "user", "parts": [{"text": format!("<USER_REQUEST>\n{text}\n</USER_REQUEST>")}]})
}

/// POST an agy request to `/v1beta/models/{model}:{method}` with agy's
/// headers (no key: a keyless loopback client, like `run --agy` on a
/// keyless daemon).
async fn post_agy(
    proxy: &Proxy,
    model: &str,
    method: &str,
    body: &serde_json::Value,
) -> reqwest::Response {
    let query = if method == "streamGenerateContent" {
        "?alt=sse"
    } else {
        ""
    };
    reqwest::Client::new()
        .post(proxy.url(&format!("/v1beta/models/{model}:{method}{query}")))
        .header(
            "user-agent",
            "antigravity/cli/1.5.13 (aidev_client; os_type=darwin; arch=arm64; auth_method=gateway)",
        )
        .json(body)
        .send()
        .await
        .expect("proxy reachable")
}

/// The `data:` frames of a genai SSE body (`\r\n\r\n`-framed, no `event:`).
fn genai_frames(body: &str) -> Vec<serde_json::Value> {
    body.split("\r\n\r\n")
        .filter(|frame| !frame.trim().is_empty())
        .map(|frame| {
            let data = frame
                .strip_prefix("data: ")
                .unwrap_or_else(|| panic!("genai frame {frame:?}"));
            serde_json::from_str(data).expect("frame json")
        })
        .collect()
}

/// Every part of every frame, in order.
fn genai_parts(frames: &[serde_json::Value]) -> Vec<serde_json::Value> {
    frames
        .iter()
        .flat_map(|frame| {
            frame["candidates"][0]["content"]["parts"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        })
        .collect()
}

/// The finished activity rows' `(endpoint, group)` once `count` landed.
async fn finished_origins(proxy: &Proxy, count: usize) -> Vec<(String, String)> {
    for _ in 0..100 {
        let doc: serde_json::Value = get_dashboard(proxy, Some(E2E_ADMIN_KEY))
            .await
            .json()
            .await
            .expect("dashboard json");
        let rows: Vec<(String, String)> = doc["activity"]["completed"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|row| row["kind"] == "request")
            .map(|row| {
                (
                    row["endpoint"].as_str().unwrap_or("anthropic").to_string(),
                    row["group"].as_str().unwrap_or("").to_string(),
                )
            })
            .collect();
        if rows.len() >= count {
            return rows;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("{count} finished rows never landed");
}

/// Discovery, single-model lookup, the local countTokens estimate and the
/// Google 404 are all answered without an account or an upstream call.
#[tokio::test]
async fn agy_discovery_and_count_tokens_are_local() {
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn_config(gemini_only_config(&mock)).await;
    let client = reqwest::Client::new();

    let list: serde_json::Value = client
        .get(proxy.url("/v1beta/models?pageSize=1000"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let models = list["models"].as_array().expect("models");
    // At most 32 ids agy does not know; the Gemini level ids it knows (every
    // gemini row) are listed on top.
    let unknown = models
        .iter()
        .filter(|m| {
            let id = m["name"].as_str().unwrap().trim_start_matches("models/");
            !(id.starts_with("gemini-3.8-flash-") || id.starts_with("gemini-4-"))
        })
        .count();
    assert!(!models.is_empty() && unknown <= 32, "{unknown}");
    assert!(models
        .iter()
        .any(|m| m["name"] == "models/gemini-4-neon-xhigh"));
    assert!(list.get("nextPageToken").is_none());
    assert_eq!(
        models[0]["name"],
        format!("models/{}", llmux::provider::codex::CODEX_MODEL),
        "the run --codex default comes first"
    );
    assert!(models
        .iter()
        .all(|m| !m["name"].as_str().unwrap().contains('[')));
    let page: serde_json::Value = client
        .get(proxy.url("/v1beta/models?pageSize=2"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(page["models"].as_array().unwrap().len(), 2);
    assert_eq!(page["nextPageToken"], "2");

    let one = client
        .get(proxy.url("/v1beta/models/claude-opus-5-5"))
        .send()
        .await
        .unwrap();
    assert_eq!(one.status(), 200);
    let one: serde_json::Value = one.json().await.unwrap();
    assert_eq!(one["outputTokenLimit"], 64000);
    let missing = client
        .get(proxy.url("/v1beta/models/no-such-model"))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), 404);
    let missing: serde_json::Value = missing.json().await.unwrap();
    assert_eq!(missing["error"]["status"], "NOT_FOUND");

    let count = post_agy(
        &proxy,
        "gemini-3.8-flash-high",
        "countTokens",
        &serde_json::json!({"contents": [agy_user("count me")]}),
    )
    .await;
    assert_eq!(count.status(), 200);
    let count: serde_json::Value = count.json().await.unwrap();
    assert!(count["totalTokens"].as_u64().unwrap() > 0);

    let unknown = client
        .post(proxy.url("/v1beta:fetchDefaultConfig"))
        .json(&serde_json::json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(unknown.status(), 404);
    let unknown: serde_json::Value = unknown.json().await.unwrap();
    assert_eq!(unknown["error"]["code"], 404);
    assert_eq!(unknown["error"]["status"], "NOT_FOUND");
    let invalid = post_agy(
        &proxy,
        "gemini-3.8-flash-high",
        "generateContent",
        &serde_json::json!({}),
    )
    .await;
    assert_eq!(invalid.status(), 400);
    let invalid: serde_json::Value = invalid.json().await.unwrap();
    assert_eq!(invalid["error"]["status"], "INVALID_ARGUMENT");
    assert!(gemini_requests(&mock).is_empty(), "nothing went upstream");
}

/// Errors raised before the ingress decodes the body keep the Google
/// envelope on the Gemini paths: a method the route does not serve (405) and
/// a body over `proxy.max_request_bytes` (413). Messages keeps its Anthropic
/// shape for the same 413.
#[tokio::test]
async fn agy_pre_decode_errors_are_google_shaped() {
    let mock = MockUpstream::spawn().await;
    let mut config = gemini_only_config(&mock);
    config.proxy.max_request_bytes = 256;
    let proxy = Proxy::spawn_config(config).await;
    let client = reqwest::Client::new();
    for (method, path) in [
        (reqwest::Method::PUT, "/v1beta/models"),
        (
            reqwest::Method::DELETE,
            "/v1beta/models/gemini-3.8-flash-high",
        ),
    ] {
        let response = client
            .request(method.clone(), proxy.url(path))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 405, "{method} {path}");
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["error"]["code"], 405, "{method} {path}");
        assert!(body["error"]["status"].is_string(), "{body}");
    }
    let big = agy_body(serde_json::json!([agy_user(&"x".repeat(1024))]));
    let response = post_agy(
        &proxy,
        "gemini-3.8-flash-high",
        "streamGenerateContent",
        &big,
    )
    .await;
    assert_eq!(response.status(), 413);
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(body["error"]["code"], 413, "{body}");
    assert_eq!(body["error"]["status"], "INVALID_ARGUMENT");
    let messages = format!(
        r#"{{"model":"claude-opus-5-5","max_tokens":8,"messages":[{{"role":"user","content":"{}"}}]}}"#,
        "x".repeat(1024)
    );
    let response = post_messages(&client, &proxy, &messages).await;
    assert_eq!(response.status(), 413);
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(
        body["type"], "error",
        "Messages keeps the Anthropic shape: {body}"
    );
    assert!(gemini_requests(&mock).is_empty());
}

/// agy sends `Authorization: Bearer <key>` (or nothing): the Gemini paths
/// read it like the OpenAI paths, `x-goog-api-key` too, with Google-shaped
/// refusals. A keyless loopback client is `local`.
#[tokio::test]
async fn agy_auth_reads_bearer_and_goog_api_key() {
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn_config(gemini_only_config(&mock)).await;
    let client = reqwest::Client::new();
    let get = |headers: &'static [(&'static str, &'static str)]| {
        let mut request = client.get(proxy.url("/v1beta/models"));
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        request.send()
    };
    for ok in [
        &[][..],
        &[("authorization", "Bearer lm-e2e-admin")][..],
        &[("x-goog-api-key", "lm-e2e-admin")][..],
        &[
            ("authorization", "Bearer lm-e2e-admin"),
            ("x-goog-api-key", "lm-e2e-admin"),
        ][..],
    ] {
        assert_eq!(get(ok).await.unwrap().status(), 200, "{ok:?}");
    }
    for refused in [
        &[("authorization", "Bearer wrong")][..],
        &[("x-goog-api-key", "wrong")][..],
        &[("authorization", "Basic x")][..],
        &[
            ("authorization", "Bearer lm-e2e-admin"),
            ("x-goog-api-key", "other"),
        ][..],
    ] {
        let response = get(refused).await.unwrap();
        assert_eq!(response.status(), 401, "{refused:?}");
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["error"]["code"], 401, "{refused:?}");
        assert_eq!(body["error"]["status"], "UNAUTHENTICATED", "{refused:?}");
    }
}

/// The gemini group serves the Gemini API natively: the body rides in the
/// Cloud Code envelope (labels gone, level in the model id), the streamed
/// `{"response":…}` frames come back unwrapped with Google's call id and the
/// `thoughtSignature`, and turn 2's replayed call (id dropped by agy) keeps
/// its signature; an unsigned replayed call gets the skip validator.
#[tokio::test]
async fn agy_gemini_native_round_trip_keeps_signatures() {
    const SIGNATURE: &str = "sig-agy-0123456789";
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn_config(gemini_only_config(&mock)).await;
    mock.push(ScriptedResponse::sse_plain(
        &gemini_sse(&[
            serde_json::json!({"candidates": [{"content": {"role": "model", "parts": [
                {"text": "planning", "thought": true}]}}], "responseId": "r-1"}),
            serde_json::json!({"candidates": [{"content": {"role": "model", "parts": [{
                "thoughtSignature": SIGNATURE,
                "functionCall": {"name": "run_command", "args": {"CommandLine": "ls"}, "id": "call_7"},
            }]}, "finishReason": "STOP"}],
            "usageMetadata": {"promptTokenCount": 20, "candidatesTokenCount": 4, "thoughtsTokenCount": 2, "totalTokenCount": 26},
            "modelVersion": "gemini-3.8-flash-high", "responseId": "r-1"}),
        ]),
        11,
    ));
    let mut turn1 = agy_body(serde_json::json!([agy_user("list files")]));
    // agy sends one `functionDeclarations` entry per tool (14 live).
    turn1["tools"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!({
            "functionDeclarations": [{"name": "read_file",
                "parameters": {"type": "OBJECT", "properties": {"Path": {"type": "STRING"}}}}]
        }));
    let response = post_agy(
        &proxy,
        "gemini-3.8-flash-high",
        "streamGenerateContent",
        &turn1,
    )
    .await;
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["content-type"], "text/event-stream");
    let text = response.text().await.unwrap();
    let frames = genai_frames(&text);
    assert!(frames.iter().all(|f| f.get("response").is_none()), "{text}");
    let parts = genai_parts(&frames);
    assert_eq!(
        parts[0],
        serde_json::json!({"text": "planning", "thought": true})
    );
    assert_eq!(parts[1]["thoughtSignature"], SIGNATURE);
    assert_eq!(parts[1]["functionCall"]["id"], "call_7");
    assert_eq!(
        frames.last().unwrap()["candidates"][0]["finishReason"],
        "STOP"
    );
    assert_eq!(
        frames.last().unwrap()["usageMetadata"]["totalTokenCount"],
        26
    );

    let seen = gemini_requests(&mock);
    assert_eq!(seen.len(), 1);
    let envelope = assert_gemini_stream_call(
        &seen[0],
        "gemini-3.8-flash-high",
        "proj-1",
        "Bearer at-gemini",
    );
    let inner = &envelope["request"];
    assert!(inner.get("labels").is_none(), "labels never go upstream");
    assert_eq!(inner["contents"], turn1["contents"]);
    let declarations: Vec<serde_json::Value> = turn1["tools"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|entry| entry["functionDeclarations"].as_array().cloned().unwrap())
        .collect();
    assert_eq!(
        inner["tools"],
        serde_json::json!([{"functionDeclarations": declarations}]),
        "one merged declaration entry; the native body keeps its schemas"
    );
    assert_eq!(inner["systemInstruction"], turn1["systemInstruction"]);
    assert_eq!(
        inner["generationConfig"]["thinkingConfig"],
        serde_json::json!({"includeThoughts": true})
    );
    assert_eq!(inner["generationConfig"]["maxOutputTokens"], 64000);

    // Turn 2 as agy sends it: the call echoed WITHOUT its id, signature kept;
    // plus a second, unsigned call another model made earlier.
    mock.push(ScriptedResponse::sse_plain(&gemini_text_turn("done"), 11));
    let turn2 = agy_body(serde_json::json!([
        agy_user("list files"),
        {"role": "model", "parts": [{"functionCall": {"name": "run_command", "args": {"CommandLine": "pwd"}}}]},
        {"role": "user", "parts": [{"functionResponse": {"name": "run_command", "response": {"output": "/tmp"}}}]},
        {"role": "model", "parts": [{"functionCall": {"name": "run_command", "args": {"CommandLine": "ls"}},
                                     "thoughtSignature": SIGNATURE}]},
        {"role": "user", "parts": [{"functionResponse": {"name": "run_command", "response": {"output": "a b"}}}]},
    ]));
    let response = post_agy(
        &proxy,
        "gemini-3.8-flash-high",
        "streamGenerateContent",
        &turn2,
    )
    .await;
    assert_eq!(response.status(), 200);
    assert!(response.text().await.unwrap().contains("done"));
    let seen = gemini_requests(&mock);
    let second = assert_gemini_stream_call(
        &seen[1],
        "gemini-3.8-flash-high",
        "proj-1",
        "Bearer at-gemini",
    );
    let contents = &second["request"]["contents"];
    assert_eq!(
        contents[1]["parts"][0]["thoughtSignature"],
        "skip_thought_signature_validator"
    );
    assert_eq!(contents[3]["parts"][0]["thoughtSignature"], SIGNATURE);
    assert_eq!(
        second["request"]["sessionId"], envelope["request"]["sessionId"],
        "same first user text, same session"
    );
    assert_eq!(
        finished_origins(&proxy, 2).await,
        vec![("google".into(), "gemini".into()); 2],
        "activity keeps the Google origin"
    );
}

/// `:generateContent` on the native gemini path aggregates the stream into
/// one public `GenerateContentResponse`.
#[tokio::test]
async fn agy_gemini_generate_content_aggregates() {
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn_config(gemini_only_config(&mock)).await;
    mock.push(ScriptedResponse::sse_plain(
        &gemini_text_turn("Hello from gemini"),
        7,
    ));
    let response = post_agy(
        &proxy,
        "gemini-3.8-flash-high",
        "generateContent",
        &agy_body(serde_json::json!([agy_user("hi")])),
    )
    .await;
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["content-type"], "application/json");
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(
        body["candidates"][0]["content"]["parts"],
        serde_json::json!([{"text": "Hello from gemini"}])
    );
    assert_eq!(body["candidates"][0]["finishReason"], "STOP");
    assert_eq!(body["usageMetadata"]["totalTokenCount"], 14);
    assert_eq!(body["responseId"], "resp-e2e");
}

/// agy strips a known Gemini family's level suffix from the URL and sends
/// the level as `thinkingLevel` (live probe 2026-11-21): the bare family plus
/// that level reaches Cloud Code as the level's own id.
#[tokio::test]
async fn agy_gemini_level_rides_in_thinking_level() {
    for (model, level, upstream) in [
        ("gemini-3.8-flash", "LOW", "gemini-3.8-flash-low"),
        ("gemini-3.8-flash", "MEDIUM", "gemini-3.8-flash-medium"),
        ("gemini-3.8-flash", "HIGH", "gemini-3.8-flash-high"),
        // Gemini 4 discovery rows are level ids (`gemini-4-neon-xhigh`): agy
        // strips the suffix and sends the family id plus the level
        // (live 2026-11-21), which the ingress folds back into that id.
        ("gemini-4-neon", "LOW", "gemini-4-neon-low"),
        ("gemini-4-neon", "HIGH", "gemini-4-neon-high"),
        ("gemini-4-neon", "XHIGH", "gemini-4-neon-xhigh"),
        ("gemini-4-argon", "MEDIUM", "gemini-4-argon-medium"),
        ("gemini-4-argon", "XHIGH", "gemini-4-argon-high"),
    ] {
        let mock = MockUpstream::spawn().await;
        let proxy = Proxy::spawn_config(gemini_only_config(&mock)).await;
        mock.push(ScriptedResponse::sse_plain(&gemini_text_turn("ok"), 64));
        let mut body = agy_body(serde_json::json!([agy_user("hi")]));
        body["generationConfig"]["thinkingConfig"] =
            serde_json::json!({"includeThoughts": true, "thinkingLevel": level});
        let response = post_agy(&proxy, model, "streamGenerateContent", &body).await;
        assert_eq!(response.status(), 200, "{model} {level}");
        let seen = gemini_requests(&mock);
        let envelope = assert_gemini_stream_call(&seen[0], upstream, "proj-1", "Bearer at-gemini");
        assert_eq!(
            envelope["request"]["generationConfig"]["thinkingConfig"],
            serde_json::json!({"includeThoughts": true}),
            "the level rides in the id, not next to it"
        );
    }
}

/// A Cloud Code error answers the Gemini API in the Google envelope.
#[tokio::test]
async fn agy_gemini_upstream_400_is_a_google_error() {
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn_config(gemini_only_config(&mock)).await;
    mock.push(ScriptedResponse::ClientError {
        status: 400,
        body: r#"{"error":{"code":400,"message":"Request contains an invalid argument.","status":"INVALID_ARGUMENT"}}"#.into(),
    });
    let response = post_agy(
        &proxy,
        "gemini-3.8-flash-high",
        "streamGenerateContent",
        &agy_body(serde_json::json!([agy_user("hi")])),
    )
    .await;
    assert_eq!(response.status(), 400);
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(body["error"]["code"], 400);
    assert_eq!(body["error"]["status"], "INVALID_ARGUMENT");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("invalid argument"),
        "{body}"
    );
}

/// The codex group serves the Gemini API through the Messages → Responses
/// translation: OpenAPI schemas become JSON Schema upstream, and the
/// Responses stream comes back as genai frames with the call and the usage.
#[tokio::test]
async fn agy_codex_translates_both_ways() {
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::sse_codex(CODEX_RESPONSES_SSE, 9, &[]));
    mock.push(ScriptedResponse::sse_codex(CODEX_RESPONSES_SSE, 9, &[]));
    let proxy =
        Proxy::spawn_config(codex_config(&mock, vec![codex_account("cx", "at-codex")])).await;
    let body = agy_body(serde_json::json!([agy_user("weather?")]));
    let response = post_agy(&proxy, "gpt-6.2-sol", "streamGenerateContent", &body).await;
    assert_eq!(response.status(), 200);
    let frames = genai_frames(&response.text().await.unwrap());
    let parts = genai_parts(&frames);
    assert_eq!(parts[0], serde_json::json!({"text": "Let me check."}));
    let call = parts
        .iter()
        .find(|p| p.get("functionCall").is_some())
        .expect("function call");
    assert_eq!(call["functionCall"]["name"], "get_weather");
    assert_eq!(
        call["functionCall"]["args"],
        serde_json::json!({"city": "Seoul"})
    );
    let last = frames.last().unwrap();
    assert_eq!(last["candidates"][0]["finishReason"], "STOP");
    assert_eq!(last["usageMetadata"]["promptTokenCount"], 42);
    assert_eq!(last["usageMetadata"]["candidatesTokenCount"], 11);

    let seen = mock.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].authorization.as_deref(), Some("Bearer at-codex"));
    let upstream: serde_json::Value = serde_json::from_slice(&seen[0].body).unwrap();
    assert_eq!(upstream["instructions"], "You are Antigravity.");
    let tool = &upstream["tools"][0];
    assert_eq!(tool["name"], "run_command");
    assert_eq!(tool["parameters"]["type"], "object");
    assert_eq!(
        tool["parameters"]["properties"]["CommandLine"]["type"],
        "string"
    );
    assert_eq!(
        tool["parameters"]["properties"]["CommandLine"]["minLength"],
        1
    );
    assert!(upstream.to_string().contains("weather?"));

    // Non-streaming: one aggregated response.
    let response = post_agy(&proxy, "gpt-6.2-sol", "generateContent", &body).await;
    assert_eq!(response.status(), 200);
    let aggregate: serde_json::Value = response.json().await.unwrap();
    let parts = aggregate["candidates"][0]["content"]["parts"]
        .as_array()
        .unwrap();
    assert_eq!(parts[0]["text"], "Let me check.");
    assert_eq!(parts[1]["functionCall"]["name"], "get_weather");
    assert_eq!(
        finished_origins(&proxy, 2).await,
        vec![("google".into(), "codex".into()); 2]
    );
}

/// A provider's headers describe the provider's bytes. In the raw viewer they
/// stand next to those, and not next to an answer that llmux has converted.
#[tokio::test]
async fn a_record_has_the_upstreams_headers_only_next_to_its_bytes() {
    let id = ("x-request-id", "req_mock_4xx");
    let stream =
        ScriptedResponse::sse_codex(CODEX_RESPONSES_SSE, 64, &[id, ("connection", "close")]);
    let refused = ScriptedResponse::ClientError {
        status: 400,
        body: "<h1>no</h1>".into(),
    };
    let agy = agy_body(serde_json::json!([agy_user("hi")]));
    let codex = serde_json::json!({"model": "gpt-6.2-sol", "stream": true, "input": "hi"});
    let claude = serde_json::json!({"model": "gpt-6.2-sol", "stream": true,
        "messages": [{"role": "user", "content": "hi"}]});
    let http = reqwest::Client::new();
    for (answer, sent) in [(stream, CODEX_RESPONSES_SSE), (refused, "<h1>no</h1>")] {
        let mock = MockUpstream::spawn().await;
        let proxy =
            Proxy::spawn_config(codex_config(&mock, vec![codex_account("cx", "at-codex")])).await;
        for (nth, client) in ["Claude Code", "Codex CLI", "agy"].into_iter().enumerate() {
            mock.push(answer.clone());
            let response = match client {
                "Claude Code" => post_messages(&http, &proxy, &claude.to_string()).await,
                "Codex CLI" => http
                    .post(proxy.url("/v1/responses"))
                    .json(&codex)
                    .send()
                    .await
                    .expect("proxy reachable"),
                _ => post_agy(&proxy, "gpt-6.2-sol", "streamGenerateContent", &agy).await,
            };
            let got = response.text().await.expect("answer");
            let record = raw_records(&proxy, nth + 1).await.pop().expect("record");
            assert_eq!(record.response_body, got, "{client}");
            let upstream = record.upstream.expect("both sides");
            assert!(upstream.request_body.expect("sent").contains("\"input\""));
            let headers = upstream.response_headers;
            if client == "agy" {
                assert_eq!(headers, None, "its answer is a converted one");
                let converted = upstream.response_body.expect("the Messages form");
                let sign = if sent.contains("event:") {
                    "message_start"
                } else {
                    "invalid_request_error"
                };
                assert!(converted.contains(sign), "{converted}");
                continue;
            }
            assert_eq!(upstream.response_body.as_deref(), Some(sent), "{client}");
            let has = |headers: &[(String, String)], name| headers.iter().any(|(n, _)| n == name);
            let headers = headers.expect("next to its bytes");
            assert!(headers.contains(&(id.0.into(), id.1.into())), "{headers:?}");
            // What belongs to one connection stays on its side.
            assert_eq!(has(&headers, "connection"), sent.contains("event:"));
            let delivered = record.response_headers.expect("delivered");
            assert!(!has(&delivered, "connection"), "{client}: {delivered:?}");
        }
    }

    // OpenRouter answers in Messages. That is on record as it came, for agy too.
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::Sse {
        body: SSE_BODY.into(),
        chunk_size: 13,
        chunk_delay: Duration::from_millis(1),
        seven_day: None,
        content_type: true,
        extra_headers: vec![(id.0.into(), id.1.into())],
    });
    let account = openrouter_account("or", "sk-or-v1-test");
    let proxy = Proxy::spawn_config(openrouter_config(&mock, vec![account])).await;
    let response = post_agy(&proxy, "or-nemotron-3-ultra", "streamGenerateContent", &agy).await;
    let got = response.text().await.expect("answer");
    let record = raw_records(&proxy, 1).await.remove(0);
    assert_eq!(record.response_body, got);
    let upstream = record.upstream.expect("both sides");
    assert_eq!(upstream.response_body.as_deref(), Some(SSE_BODY));
    let headers = upstream.response_headers.expect("next to its bytes");
    assert!(headers.contains(&(id.0.into(), id.1.into())), "{headers:?}");
}

/// The raw records of `proxy`, the oldest first, once there are `n` of them.
async fn raw_records(proxy: &Proxy, n: usize) -> Vec<llmux::proxy::raw_io::RawIoRecord> {
    let path = proxy._tmp.path().join("raw-io.jsonl");
    let mut records = Vec::new();
    for _ in 0..500 {
        records = llmux::proxy::raw_io::load_all(&path);
        if records.len() >= n {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(records.len(), n);
    records.sort_by_key(|r| r.id);
    records
}

/// The provider did not answer, or with an error that llmux keeps to itself. What
/// the client reads then are llmux's words, and no answer of the provider's is on
/// record. What was sent is.
#[tokio::test]
async fn an_error_of_llmux_is_not_on_record_as_the_upstreams_answer() {
    let mock = MockUpstream::spawn().await;
    let mut silent = codex_config(&mock, vec![codex_account("cx", "at-codex")]);
    silent.codex.upstream = "http://127.0.0.1:9".into();
    let broken = codex_config(&mock, vec![codex_account("cx", "at-codex")]);
    mock.push(ScriptedResponse::ClientError {
        status: 500,
        body: r#"{"error":{"message":"theirs"}}"#.into(),
    });
    for config in [silent, broken] {
        let proxy = Proxy::spawn_config(config).await;
        let response = reqwest::Client::new()
            .post(proxy.url("/v1/responses"))
            .json(&serde_json::json!({"model": "gpt-6.2-sol", "stream": true, "input": "hi"}))
            .send()
            .await
            .expect("proxy reachable");
        assert_eq!(response.status(), 502);
        let got = response.text().await.expect("answer");
        assert!(got.contains("transient upstream error"), "{got}");
        let record = raw_records(&proxy, 1).await.remove(0);
        assert_eq!(record.response_body, got);
        let upstream = record.upstream.expect("it was sent");
        assert!(upstream.request_body.expect("sent").contains("\"input\""));
        assert_eq!(upstream.response_body, None);
        assert_eq!(upstream.response_headers, None);
    }
}

/// Whoever broke off in the middle of an answer is named, not always Codex.
#[tokio::test]
async fn a_cut_grok_answer_in_one_piece_names_grok() {
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::SseThenCut {
        prefix: "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"r\"}}\n\n".into(),
    });
    let mut config = codex_config(&mock, vec![grok_routing_account(&mock)]);
    config.grok.upstream = mock.base_url();
    let proxy = Proxy::spawn_config(config).await;
    let body = r#"{"model":"grok-4.7","messages":[{"role":"user","content":"hi"}]}"#;
    let response = post_messages(&reqwest::Client::new(), &proxy, body).await;
    assert_eq!(response.status(), 502);
    let got = response.text().await.expect("answer");
    assert!(got.contains("grok upstream stream failed"), "{got}");
}

/// OpenRouter takes the Gemini API's Messages translation at `/v1/messages`
/// (never the client's `/v1beta/…` path), with the account's key.
#[tokio::test]
async fn agy_openrouter_posts_messages() {
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::sse_plain(SSE_BODY, 13));
    let proxy = Proxy::spawn_config(openrouter_config(
        &mock,
        vec![openrouter_account("or", "sk-or-v1-test")],
    ))
    .await;
    let response = post_agy(
        &proxy,
        "or-nemotron-3-ultra",
        "streamGenerateContent",
        &agy_body(serde_json::json!([agy_user("hi")])),
    )
    .await;
    assert_eq!(response.status(), 200);
    let parts = genai_parts(&genai_frames(&response.text().await.unwrap()));
    assert!(parts.iter().any(|p| p["text"] == "hello"), "{parts:?}");
    let seen = mock.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].path, "/v1/messages");
    assert_eq!(
        seen[0].authorization.as_deref(),
        Some("Bearer sk-or-v1-test")
    );
    assert_eq!(seen[0].anthropic_version.as_deref(), Some("2023-06-01"));
    let upstream: serde_json::Value = serde_json::from_slice(&seen[0].body).unwrap();
    assert_eq!(upstream["model"], "nvidia/nemotron-3-ultra-550b-a55b:free");
    assert_eq!(upstream["max_tokens"], 64000);
    assert_eq!(
        upstream["messages"][0]["content"][0]["text"],
        "<USER_REQUEST>\nhi\n</USER_REQUEST>"
    );
}

/// The Responses ingress takes the same native-ingress OpenRouter arm: its
/// Messages translation goes to `/v1/messages` with Messages headers — not
/// to the client's `/v1/responses` path with the client's headers, which is
/// where that arm sent it before the Gemini API ingress fixed it.
#[tokio::test]
async fn responses_openrouter_posts_messages() {
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::sse_plain(SSE_BODY, 13));
    let proxy = Proxy::spawn_config(openrouter_config(
        &mock,
        vec![openrouter_account("or", "sk-or-v1-test")],
    ))
    .await;
    let response = reqwest::Client::new()
        .post(proxy.url("/v1/responses"))
        .bearer_auth(E2E_ADMIN_KEY)
        .json(&serde_json::json!({"model": "or-nemotron-3-ultra", "input": "hi", "stream": false}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(body["status"], "completed", "{body}");
    let seen = mock.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].path, "/v1/messages");
    assert_eq!(
        seen[0].authorization.as_deref(),
        Some("Bearer sk-or-v1-test")
    );
    assert_eq!(seen[0].anthropic_version.as_deref(), Some("2023-06-01"));
    assert_eq!(seen[0].x_api_key, None, "the client key never leaks");
    let upstream: serde_json::Value = serde_json::from_slice(&seen[0].body).unwrap();
    assert_eq!(upstream["model"], "nvidia/nemotron-3-ultra-550b-a55b:free");
    assert_eq!(upstream["messages"][0]["content"][0]["text"], "hi");
}

/// The claude group serves the Gemini API through the Agent SDK bridge, like
/// the Responses ingress: the SDK gets the Messages translation (tool ids
/// minted for agy's id-less replay, no sampling knobs) and its Messages
/// stream comes back as genai frames.
#[cfg(unix)]
#[tokio::test]
async fn agy_claude_through_the_agent_sdk() {
    let _lock = ENV_LOCK.lock().await;
    let fixture = SdkProcessFixture::new();
    fixture.capture();
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn(&mock.base_url(), vec![oauth_account("c", "at-sdk")]).await;
    let mut body = agy_body(serde_json::json!([
        agy_user("list files"),
        {"role": "model", "parts": [{"functionCall": {"name": "run_command", "args": {"CommandLine": "ls"}},
                                     "thoughtSignature": "foreign"}]},
        {"role": "user", "parts": [{"functionResponse": {"name": "run_command", "response": {"output": "a b"}}}]},
    ]));
    body["generationConfig"]["temperature"] = serde_json::json!(0.3);
    body["generationConfig"]["thinkingConfig"] =
        serde_json::json!({"includeThoughts": true, "thinkingLevel": "HIGH"});
    let response = post_agy(&proxy, "claude-opus-5-5", "streamGenerateContent", &body).await;
    assert_eq!(response.status(), 200);
    let frames = genai_frames(&response.text().await.unwrap());
    assert_eq!(genai_parts(&frames)[0]["text"], "healthy SDK account");
    assert_eq!(
        frames.last().unwrap()["candidates"][0]["finishReason"],
        "STOP"
    );

    let sdk = &fixture.sdk_body();
    assert_eq!(sdk["model"], "claude-opus-5-5");
    assert_eq!(sdk["system"], "You are Antigravity.");
    assert!(
        sdk.get("temperature").is_none(),
        "the SDK refuses sampling knobs: dropped"
    );
    assert_eq!(sdk["output_config"]["effort"], "high");
    assert_eq!(sdk["max_tokens"], 64000);
    assert_eq!(
        sdk["tools"][0]["input_schema"]["properties"]["CommandLine"]["type"],
        "string"
    );
    let messages = sdk["messages"].as_array().unwrap();
    assert_eq!(messages[1]["content"][0]["type"], "tool_use");
    assert_eq!(messages[1]["content"][0]["id"], "toolu_agy_1_0");
    assert_eq!(messages[2]["content"][0]["tool_use_id"], "toolu_agy_1_0");
    assert_eq!(messages[2]["content"][0]["content"], "a b");
    assert_eq!(
        finished_origins(&proxy, 1).await,
        vec![("google".into(), "claude".into())]
    );
}

/// Sonnet 5.6 answers 400 to `thinking: {type: "disabled"}`. On the real
/// route — the Responses (Codex) or Gemini API (agy) ingress, then the Agent
/// SDK branch of `run_taxonomy_loop` — the request the bridge receives must
/// name the resolved model, never turn thinking off, and carry the hint the
/// bridge reads for its own no-effort default (that default is covered by
/// `bridge/bridge.test.mjs`). Opus 5.6 keeps thinking off for `none`.
#[cfg(unix)]
#[tokio::test]
async fn the_5_6_models_reach_the_agent_sdk_with_thinking_on() {
    let _lock = ENV_LOCK.lock().await;
    let fixture = SdkProcessFixture::new();
    fixture.capture();
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn(&mock.base_url(), vec![oauth_account("c", "at-sdk")]).await;
    let responses = |body: serde_json::Value| {
        let url = proxy.url("/v1/responses");
        async move {
            let response = reqwest::Client::new()
                .post(url)
                .bearer_auth(E2E_ADMIN_KEY)
                .json(&body)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 200, "{body}");
        }
    };

    // Codex, effort `none`: adaptive thinking at low effort, alias resolved.
    for (model, wire) in [
        ("sonnet", "claude-sonnet-5-6[1m]"),
        ("claude-sonnet-5-6", "claude-sonnet-5-6"),
    ] {
        responses(
            serde_json::json!({"model": model, "input": "hi", "reasoning": {"effort": "none"}}),
        )
        .await;
        let sdk = fixture.sdk_body();
        assert_eq!(sdk["model"], wire, "{model}");
        assert_eq!(
            sdk["thinking"],
            serde_json::json!({"type": "adaptive"}),
            "{model}"
        );
        assert_eq!(
            sdk["output_config"],
            serde_json::json!({"effort": "low"}),
            "{model}"
        );
        assert_eq!(sdk["_llmux_thinking_always_on"], true, "{model}");
    }

    // No effort — Codex without `reasoning`, agy with thinking off
    // (`thinkingBudget: 0`): nothing turns thinking off here, and the hint
    // makes the bridge default to adaptive at low instead of `disabled`.
    responses(serde_json::json!({"model": "sonnet", "input": "hi"})).await;
    let mut agy = agy_body(serde_json::json!([agy_user("hi")]));
    agy["generationConfig"]["thinkingConfig"] = serde_json::json!({"thinkingBudget": 0});
    let mut captured = vec![fixture.sdk_body()];
    let response = post_agy(&proxy, "sonnet", "streamGenerateContent", &agy).await;
    assert_eq!(response.status(), 200);
    captured.push(fixture.sdk_body());
    for sdk in captured {
        assert_eq!(sdk["model"], "claude-sonnet-5-6[1m]", "{sdk}");
        assert_eq!(sdk["_llmux_thinking_always_on"], true, "{sdk}");
        assert!(sdk.get("thinking").is_none(), "{sdk}");
        assert!(sdk.pointer("/output_config/effort").is_none(), "{sdk}");
    }

    // Opus 5.6 refuses thinking off too (`between_tools` → 400, measured
    // 2026-12-22): `none` is adaptive at low there as well.
    responses(serde_json::json!({"model": "opus", "input": "hi", "reasoning": {"effort": "none"}}))
        .await;
    let sdk = fixture.sdk_body();
    assert_eq!(sdk["model"], "claude-opus-5-6[1m]");
    assert_eq!(sdk["thinking"], serde_json::json!({"type": "adaptive"}));
    assert_eq!(sdk["output_config"], serde_json::json!({"effort": "low"}));
    assert_eq!(sdk["_llmux_thinking_always_on"], true);

    // The other models keep the old mapping for `none` (a separate change).
    responses(serde_json::json!({"model": "claude-sonnet-5-5", "input": "hi", "reasoning": {"effort": "none"}}))
        .await;
    let sdk = fixture.sdk_body();
    assert_eq!(sdk["thinking"], serde_json::json!({"type": "disabled"}));
    assert!(sdk.get("_llmux_thinking_always_on").is_none());

    // The default `opus` route from agy (thoughts on, no level) also lands on
    // Opus 5.6 since 2026-12-22; an explicit `claude-opus-5-5` stays 5.5
    // (`agy_claude_through_the_agent_sdk`).
    let response = post_agy(
        &proxy,
        "opus",
        "streamGenerateContent",
        &agy_body(serde_json::json!([agy_user("hi")])),
    )
    .await;
    assert_eq!(response.status(), 200);
    let sdk = fixture.sdk_body();
    assert_eq!(sdk["model"], "claude-opus-5-6[1m]");
    assert_eq!(sdk["thinking"], serde_json::json!({"type": "adaptive"}));
    assert_eq!(sdk["_llmux_thinking_always_on"], true);
}

// ---------------------------------------------------------------------------
// 16. A key holder's own view (`GET /llmux/me`, `.prd/28` trace T4)
// ---------------------------------------------------------------------------

/// An admin `POST` on the e2e proxy; asserts a 200 and returns the JSON body.
async fn admin_post(proxy: &Proxy, path: &str, body: serde_json::Value) -> serde_json::Value {
    let response = reqwest::Client::new()
        .post(proxy.url(path))
        .header("x-api-key", E2E_ADMIN_KEY)
        .json(&body)
        .send()
        .await
        .expect("admin endpoint reachable");
    let status = response.status();
    let text = response.text().await.expect("body");
    assert_eq!(status, 200, "{path}: {text}");
    serde_json::from_str(&text).expect("admin json")
}

/// Issue a client key of `kind` (`default` / `admin`); returns `(id, secret)`.
async fn issue_key(proxy: &Proxy, name: &str, kind: &str) -> (String, String) {
    let doc = admin_post(
        proxy,
        "/llmux/keys/new",
        serde_json::json!({ "name": name, "kind": kind }),
    )
    .await;
    (
        doc["id"].as_str().expect("key id").to_string(),
        doc["key"].as_str().expect("key secret").to_string(),
    )
}

/// `GET /llmux/me` with `key` as `x-api-key` (`None` = keyless).
async fn get_me(proxy: &Proxy, key: Option<&str>) -> reqwest::Response {
    let mut request = reqwest::Client::new().get(proxy.url("/llmux/me"));
    if let Some(key) = key {
        request = request.header("x-api-key", key);
    }
    request.send().await.expect("/llmux/me reachable")
}

/// `GET /llmux/me` with `key`, asserting a 200, as JSON.
async fn me_doc(proxy: &Proxy, key: &str) -> serde_json::Value {
    let response = get_me(proxy, Some(key)).await;
    let status = response.status();
    let text = response.text().await.expect("body");
    assert_eq!(status, 200, "{text}");
    serde_json::from_str(&text).expect("me json")
}

/// T4: a default key reads its own pools in walk order — its own pool, its
/// extra pools, then global — each with its subscriptions labelled
/// `<group> #<n>`. Another key's pool, its subscriptions, account names and
/// emails never reach it. An admin credential (legacy or an admin-kind key)
/// reads the account names.
#[tokio::test]
async fn me_shows_a_default_key_its_own_pools_without_account_names() {
    let mock = MockUpstream::spawn().await;
    let names = [
        "alice@example.com",
        "bob@example.com",
        "carol@example.com",
        "dave@example.com",
        "erin@example.com",
    ];
    let proxy = Proxy::spawn(
        &mock.base_url(),
        names
            .iter()
            .map(|name| oauth_account(name, &format!("at-{name}")))
            .collect(),
    )
    .await;
    let (z, z_secret) = issue_key(&proxy, "zed", "default").await;
    let (other, _) = issue_key(&proxy, "other-key", "default").await;
    let z_pool = format!("key:{z}");
    admin_post(
        &proxy,
        "/llmux/pools",
        serde_json::json!({ "name": "lent", "mode": "round-robin" }),
    )
    .await;
    for (account, pool) in [
        ("alice@example.com", z_pool.clone()),
        ("bob@example.com", z_pool.clone()),
        ("carol@example.com", format!("key:{other}")),
        ("dave@example.com", "lent".to_string()),
    ] {
        admin_post(
            &proxy,
            "/llmux/pools/assign",
            serde_json::json!({ "account": account, "pool": pool }),
        )
        .await;
    }
    admin_post(
        &proxy,
        "/llmux/keys/pools",
        serde_json::json!({ "id": z, "pools": ["lent"] }),
    )
    .await;

    // The plan comes from the daemon's first profile read (the mock answers
    // Max x20 with an email in it): wait for it, so the byte checks below
    // cover the plan too.
    let mut text = String::new();
    for _ in 0..300 {
        let response = get_me(&proxy, Some(&z_secret)).await;
        assert_eq!(response.status(), 200);
        text = response.text().await.expect("body");
        let doc: serde_json::Value = serde_json::from_str(&text).expect("json");
        if doc["order"][0]["members"][0]["plan"] == "max20" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let doc: serde_json::Value = serde_json::from_str(&text).expect("json");
    assert_eq!(doc["key"], serde_json::json!({ "id": z, "name": "zed" }));
    let order = doc["order"].as_array().expect("order");
    let pools: Vec<(&str, &str, &str)> = order
        .iter()
        .map(|pool| {
            (
                pool["pool"].as_str().expect("pool"),
                pool["label"].as_str().expect("label"),
                pool["mode"].as_str().expect("mode"),
            )
        })
        .collect();
    assert_eq!(
        pools,
        vec![
            (z_pool.as_str(), "zed", "default"),
            ("lent", "lent", "round-robin"),
            ("shared", "global", "default"),
        ],
        "{text}"
    );
    let labels = |i: usize| -> Vec<&str> {
        order[i]["members"]
            .as_array()
            .expect("members")
            .iter()
            .map(|member| member["label"].as_str().expect("label"))
            .collect()
    };
    assert_eq!(labels(0), ["claude #1", "claude #2"], "{text}");
    assert_eq!(labels(1), ["claude #1"], "{text}");
    assert_eq!(labels(2), ["claude #1"], "{text}");
    let member = &order[0]["members"][0];
    for field in [
        "group",
        "plan",
        "used",
        "resets_at",
        "state",
        "current",
        "until",
    ] {
        assert!(member.get(field).is_some(), "{field}: {member}");
    }
    assert_eq!(member["group"], "claude");
    assert_eq!(member["plan"], "max20", "{text}");
    assert!(member["current"].is_boolean(), "{member}");
    assert_eq!(doc["last_served"], serde_json::Value::Null);
    // Nothing that names an account, and nothing of the other key.
    assert!(!text.contains('@'), "{text}");
    for name in names {
        let local = name.split('@').next().expect("local part");
        assert!(!text.contains(local), "{local}: {text}");
    }
    assert!(!text.contains(&other), "{text}");
    assert!(!text.contains("other-key"), "{text}");

    // Legacy walks the default order (none here), then global, by name.
    let legacy = me_doc(&proxy, E2E_ADMIN_KEY).await;
    assert_eq!(
        legacy["key"],
        serde_json::json!({ "id": "legacy", "name": "legacy" })
    );
    let legacy_order = legacy["order"].as_array().expect("order");
    assert_eq!(legacy_order.len(), 1, "{legacy}");
    assert_eq!(legacy_order[0]["label"], "global");
    assert_eq!(
        legacy_order[0]["members"][0]["label"], "erin@example.com",
        "{legacy}"
    );
    // An admin-kind issued key: its own (empty) pool, then global, by name.
    let (boss, boss_secret) = issue_key(&proxy, "boss", "admin").await;
    let admin = me_doc(&proxy, &boss_secret).await;
    let admin_order = admin["order"].as_array().expect("order");
    assert_eq!(admin_order.len(), 2, "{admin}");
    assert_eq!(admin_order[0]["pool"], format!("key:{boss}"));
    assert_eq!(admin_order[0]["label"], "boss");
    assert_eq!(admin_order[0]["members"], serde_json::json!([]));
    assert_eq!(
        admin_order[1]["members"][0]["label"], "erin@example.com",
        "{admin}"
    );
}

/// T4 §1/§5: `GET /llmux/me` is the one control path a default key opens.
/// Keyless loopback (and an unknown key, which loopback treats as keyless)
/// has no key to describe (403); a revoked, suspended or rotated-out key is
/// refused (401). Every other control path and method keeps the admin gate:
/// a default key gets 403 there, `POST /llmux/me` included; an admin gets
/// 405 for that POST and 404 under `/llmux/me/`.
#[tokio::test]
async fn me_refuses_keyless_and_dead_keys_and_opens_nothing_else() {
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn(&mock.base_url(), vec![oauth_account("a", "at-a")]).await;
    let (id, secret) = issue_key(&proxy, "zed", "default").await;
    let (revoked, revoked_secret) = issue_key(&proxy, "gone", "default").await;
    let (suspended, suspended_secret) = issue_key(&proxy, "held", "default").await;
    admin_post(
        &proxy,
        "/llmux/keys/remove",
        serde_json::json!({ "id": revoked }),
    )
    .await;
    admin_post(
        &proxy,
        "/llmux/keys/suspend",
        serde_json::json!({ "id": suspended, "suspended": true }),
    )
    .await;

    assert_eq!(get_me(&proxy, Some(&secret)).await.status(), 200);
    assert_eq!(get_me(&proxy, None).await.status(), 403, "keyless");
    assert_eq!(
        get_me(&proxy, Some("lmk-not-an-issued-key")).await.status(),
        403,
        "unknown key from loopback"
    );
    assert_eq!(get_me(&proxy, Some(&revoked_secret)).await.status(), 401);
    assert_eq!(get_me(&proxy, Some(&suspended_secret)).await.status(), 401);

    let client = reqwest::Client::new();
    for path in [
        "/llmux/status",
        "/llmux/keys",
        "/llmux/dashboard",
        "/llmux/logs",
        "/llmux/settings",
        "/llmux/me/x",
        "/llmux/me/",
        "/llmux/meta",
    ] {
        let response = client
            .get(proxy.url(path))
            .header("x-api-key", &secret)
            .send()
            .await
            .expect("reachable");
        assert_eq!(response.status(), 403, "{path}");
    }
    let post_me = |key: &str| {
        client
            .post(proxy.url("/llmux/me"))
            .header("x-api-key", key)
            .send()
    };
    assert_eq!(post_me(&secret).await.expect("reachable").status(), 403);
    let set = client
        .post(proxy.url("/llmux/settings/set"))
        .header("x-api-key", &secret)
        .json(&serde_json::json!({"key": "codex.fast", "value": true}))
        .send()
        .await
        .expect("reachable");
    assert_eq!(set.status(), 403, "a default key changes no setting");
    assert_eq!(
        post_me(E2E_ADMIN_KEY).await.expect("reachable").status(),
        405
    );
    // Answered locally, never forwarded upstream.
    for path in ["/llmux/me/x", "/llmux/me/x/y", "/llmux/me/"] {
        let unknown = client
            .get(proxy.url(path))
            .header("x-api-key", E2E_ADMIN_KEY)
            .send()
            .await
            .expect("reachable");
        assert_eq!(unknown.status(), 404, "{path}");
    }
    let forwarded: Vec<String> = mock
        .seen()
        .into_iter()
        .map(|request| request.path)
        .filter(|path| path.starts_with("/llmux/me"))
        .collect();
    assert!(forwarded.is_empty(), "reached the upstream: {forwarded:?}");

    // A rotated-out secret never reads the view, even from loopback.
    let rotated = admin_post(
        &proxy,
        "/llmux/keys/rotate",
        serde_json::json!({ "id": id }),
    )
    .await;
    let new_secret = rotated["key"]["key"].as_str().expect("new secret");
    assert_eq!(get_me(&proxy, Some(&secret)).await.status(), 401);
    assert_eq!(get_me(&proxy, Some(new_secret)).await.status(), 200);
}

/// T4 3d: `last_served` is the key's own most recent served request — the
/// time, the group, the pool's label and the subscription's masked label —
/// and another key's request never shows in it.
#[tokio::test]
async fn me_last_served_is_the_keys_own_last_request() {
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::ok(
        r#"{"id":"m","type":"message","usage":{"input_tokens":3,"output_tokens":2}}"#,
    ));
    let proxy = Proxy::spawn(
        &mock.base_url(),
        vec![
            oauth_account("alice@example.com", "at-a"),
            oauth_account("dave@example.com", "at-d"),
        ],
    )
    .await;
    let (z, z_secret) = issue_key(&proxy, "zed", "default").await;
    let (_, other_secret) = issue_key(&proxy, "other-key", "default").await;
    admin_post(
        &proxy,
        "/llmux/pools/assign",
        serde_json::json!({ "account": "alice@example.com", "pool": format!("key:{z}") }),
    )
    .await;
    assert_eq!(
        me_doc(&proxy, &z_secret).await["last_served"],
        serde_json::Value::Null
    );

    let sent_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_secs();
    let response = reqwest::Client::new()
        .post(proxy.url("/v1/messages"))
        .header("content-type", "application/json")
        .header("x-api-key", &z_secret)
        .header("anthropic-version", "2023-06-01")
        .body(r#"{"model":"claude-opus-5-5","max_tokens":8,"messages":[{"role":"user","content":"hi"}]}"#)
        .send()
        .await
        .expect("proxy reachable");
    assert_eq!(response.status(), 200);
    response.bytes().await.expect("body");

    let mut doc = serde_json::Value::Null;
    for _ in 0..200 {
        doc = me_doc(&proxy, &z_secret).await;
        if !doc["last_served"].is_null() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let served = &doc["last_served"];
    assert_eq!(served["group"], "claude", "{doc}");
    assert_eq!(served["pool_label"], "zed", "{doc}");
    assert_eq!(served["member"], "claude #1", "{doc}");
    let at = served["at"].as_u64().expect("at");
    assert!(at + 1 >= sent_at && at <= sent_at + 60, "{at} vs {sent_at}");
    assert!(!doc.to_string().contains('@'), "{doc}");
    assert_eq!(
        me_doc(&proxy, &other_secret).await["last_served"],
        serde_json::Value::Null,
        "another key's request never shows"
    );
}

/// Review P1 (cache): every `/llmux/*` control-plane answer — an admin's
/// status, a refusal, the key's own view — is marked never-cache and varying
/// by the credential, so a shared cache cannot replay one key's answer to
/// another. `/llmux/models` and the data plane are unchanged.
#[tokio::test]
async fn control_plane_answers_are_never_cached() {
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::ok(
        r#"{"id":"m","type":"message","usage":{"input_tokens":3,"output_tokens":2}}"#,
    ));
    let proxy = Proxy::spawn(&mock.base_url(), vec![oauth_account("a", "at-a")]).await;
    let (_, secret) = issue_key(&proxy, "zed", "default").await;
    let client = reqwest::Client::new();
    let get = |path: &str, key: Option<&str>| {
        let mut request = client.get(proxy.url(path));
        if let Some(key) = key {
            request = request.header("x-api-key", key.to_string());
        }
        request.send()
    };
    fn private(response: &reqwest::Response) -> [Option<&str>; 2] {
        ["cache-control", "vary"].map(|name| {
            response
                .headers()
                .get(name)
                .map(|v| v.to_str().unwrap_or("?"))
        })
    }
    let marked = [Some("no-store"), Some("x-api-key, authorization")];
    for (path, key, status) in [
        ("/llmux/status", Some(E2E_ADMIN_KEY), 200),
        ("/llmux/dashboard", Some(E2E_ADMIN_KEY), 200),
        ("/llmux/logs", Some(E2E_ADMIN_KEY), 200),
        ("/llmux/logs", Some(secret.as_str()), 403),
        ("/llmux/logs", Some("lmk-not-a-key"), 403),
        ("/llmux/settings", Some(E2E_ADMIN_KEY), 200),
        ("/llmux/settings", Some(secret.as_str()), 403),
        ("/llmux/settings", Some("lmk-not-a-key"), 403),
        ("/llmux/status", Some(secret.as_str()), 403),
        ("/llmux/me", Some(secret.as_str()), 200),
        ("/llmux/me", None, 403),
        ("/llmux/me/x", Some(E2E_ADMIN_KEY), 404),
    ] {
        let response = get(path, key).await.expect("reachable");
        assert_eq!(response.status(), status, "{path}");
        assert_eq!(private(&response), marked, "{path} {status}");
    }
    let models = get("/llmux/models", None).await.expect("reachable");
    assert_eq!(models.status(), 200);
    assert_eq!(private(&models), [None, None], "/llmux/models is unchanged");
    let response = client
        .post(proxy.url("/v1/messages"))
        .header("content-type", "application/json")
        .header("x-api-key", &secret)
        .header("anthropic-version", "2023-06-01")
        .body(r#"{"model":"claude-opus-5-5","max_tokens":8,"messages":[{"role":"user","content":"hi"}]}"#)
        .send()
        .await
        .expect("proxy reachable");
    assert_eq!(response.status(), 200);
    assert_eq!(
        private(&response),
        [None, None],
        "the data plane is unchanged"
    );
}

/// Review: after the operator drops a pool from a key's order, that key's
/// `/llmux/me` no longer shows it — not in `order`, and `last_served` from it
/// keeps only its time and group — with no new request in between.
#[tokio::test]
async fn me_forgets_a_pool_removed_from_the_keys_order() {
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::ok(
        r#"{"id":"m","type":"message","usage":{"input_tokens":3,"output_tokens":2}}"#,
    ));
    let proxy = Proxy::spawn(
        &mock.base_url(),
        vec![oauth_account("alice@example.com", "at-a")],
    )
    .await;
    let (z, z_secret) = issue_key(&proxy, "zed", "default").await;
    admin_post(
        &proxy,
        "/llmux/pools",
        serde_json::json!({ "name": "lent" }),
    )
    .await;
    admin_post(
        &proxy,
        "/llmux/pools/assign",
        serde_json::json!({ "account": "alice@example.com", "pool": "lent" }),
    )
    .await;
    admin_post(
        &proxy,
        "/llmux/keys/pools",
        serde_json::json!({ "id": z, "pools": ["lent"] }),
    )
    .await;
    // Its own pool is empty, so `lent` serves.
    let response = reqwest::Client::new()
        .post(proxy.url("/v1/messages"))
        .header("content-type", "application/json")
        .header("x-api-key", &z_secret)
        .header("anthropic-version", "2023-06-01")
        .body(r#"{"model":"claude-opus-5-5","max_tokens":8,"messages":[{"role":"user","content":"hi"}]}"#)
        .send()
        .await
        .expect("proxy reachable");
    assert_eq!(response.status(), 200);
    response.bytes().await.expect("body");
    let mut before = serde_json::Value::Null;
    for _ in 0..200 {
        before = me_doc(&proxy, &z_secret).await;
        if !before["last_served"].is_null() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(before["last_served"]["pool"], "lent", "{before}");
    assert_eq!(before["last_served"]["member"], "claude #1", "{before}");

    admin_post(
        &proxy,
        "/llmux/keys/pools",
        serde_json::json!({ "id": z, "pools": [] }),
    )
    .await;
    let after = me_doc(&proxy, &z_secret).await;
    let pools: Vec<&str> = after["order"]
        .as_array()
        .expect("order")
        .iter()
        .map(|pool| pool["pool"].as_str().expect("pool"))
        .collect();
    assert_eq!(pools, [format!("key:{z}").as_str(), "shared"], "{after}");
    assert_eq!(
        after["last_served"],
        serde_json::json!({
            "at": before["last_served"]["at"],
            "group": "claude",
            "pool": null,
            "pool_label": null,
            "member": null,
        })
    );
}

// ---- audio input (.prd/29-audio-input.md) ----

/// "RIFF" — a stand-in clip; llmux checks format, size and base64, not codec.
const AUDIO_B64: &str = "UklGRg==";

fn audio_request(model: &str, history: bool) -> String {
    let clip = serde_json::json!({"type": "audio", "source": {
        "type": "base64", "media_type": "audio/x-wav", "data": AUDIO_B64}});
    let messages = if history {
        serde_json::json!([
            {"role": "user", "content": [{"type": "text", "text": "listen"}, clip]},
            {"role": "assistant", "content": "It says pineapple."},
            {"role": "user", "content": "thanks"},
        ])
    } else {
        serde_json::json!([
            {"role": "user", "content": [{"type": "text", "text": "What is the secret word?"}, clip]},
        ])
    };
    serde_json::json!({"model": model, "max_tokens": 64, "stream": true, "messages": messages})
        .to_string()
}

/// G2: Messages `audio` → Codex `input_audio` with Codex's canonical MIME
/// type, for the model whose catalog row lists audio (alias and `[1m]` too).
#[tokio::test]
async fn audio_reaches_gpt_6_3_astra_as_input_audio() {
    for model in ["gpt-6.3-astra[1m]", "astra"] {
        let mock = MockUpstream::spawn().await;
        mock.push(ScriptedResponse::sse_codex(CODEX_LIVE_SSE, 64, &[]));
        let proxy = Proxy::spawn_config(routing_config(
            &mock,
            vec![
                oauth_account("claude-acct", "at-claude"),
                codex_account("codex-acct", "at-codex"),
            ],
            "error",
        ))
        .await;
        let client = reqwest::Client::new();
        let response = post_messages(&client, &proxy, &audio_request(model, false)).await;
        assert_eq!(response.status(), 200, "{model}");
        let _ = response.bytes().await.expect("body");
        let seen = mock.seen();
        assert_eq!(seen.len(), 1, "{model}");
        let upstream: serde_json::Value = serde_json::from_slice(&seen[0].body).expect("json");
        assert_eq!(upstream["model"], "gpt-6.3-astra", "{model}");
        let parts = upstream["input"][0]["content"].as_array().expect("parts");
        assert!(
            parts.contains(&serde_json::json!({
                "type": "input_audio",
                "audio_url": format!("data:audio/wav;base64,{AUDIO_B64}"),
            })),
            "{model}: {upstream}"
        );
    }
}

/// G3: the turn's own clip to a model without audio is a 400 naming the
/// model, before any account is leased or anything is sent upstream.
#[tokio::test]
async fn audio_to_a_model_without_audio_is_refused_before_upstream() {
    for model in ["claude-opus-5-5", "gpt-6.2-sol", "gpt-6-luna"] {
        let mock = MockUpstream::spawn().await;
        let proxy = Proxy::spawn_config(routing_config(
            &mock,
            vec![
                oauth_account("claude-acct", "at-claude"),
                codex_account("codex-acct", "at-codex"),
            ],
            "error",
        ))
        .await;
        let client = reqwest::Client::new();
        let response = post_messages(&client, &proxy, &audio_request(model, false)).await;
        assert_eq!(response.status(), 400, "{model}");
        let body = response.text().await.expect("body");
        assert!(
            body.contains("does not take audio input"),
            "{model}: {body}"
        );
        assert!(mock.seen().is_empty(), "{model}: nothing went upstream");
    }
}

/// A clip only in history (the session switched away from an audio model)
/// reaches a model without audio as placeholder text, so the session goes on.
#[tokio::test]
async fn audio_in_history_reaches_a_model_without_audio_as_placeholder() {
    const UPSTREAM_BODY: &str = r#"{"id":"msg_opus","type":"message"}"#;
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::ok(UPSTREAM_BODY));
    let proxy = Proxy::spawn_config(routing_config(
        &mock,
        vec![
            oauth_account("claude-acct", "at-claude"),
            codex_account("codex-acct", "at-codex"),
        ],
        "error",
    ))
    .await;
    let client = reqwest::Client::new();
    let response = post_messages(&client, &proxy, &audio_request("claude-opus-5-5", true)).await;
    assert_eq!(response.status(), 200);
    let seen = mock.seen();
    assert_eq!(seen.len(), 1);
    let upstream: serde_json::Value = serde_json::from_slice(&seen[0].body).expect("json");
    assert_eq!(
        upstream["messages"][0]["content"][1],
        serde_json::json!({"type": "text",
            "text": llmux::audio::PLACEHOLDER})
    );
    assert!(!String::from_utf8_lossy(&seen[0].body).contains(AUDIO_B64));
}

/// G5: Codex's `input_audio` on the Responses ingress — canonicalized and
/// served natively for an audio model, refused for any other.
#[tokio::test]
async fn responses_input_audio_is_gated_by_model() {
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::sse_codex(CODEX_RESPONSES_SSE, 7, &[]));
    let proxy =
        Proxy::spawn_config(codex_config(&mock, vec![codex_account("cx", "at-codex")])).await;
    let client = reqwest::Client::new();
    let body = |model: &str| {
        serde_json::json!({"model": model, "stream": true, "store": false, "input": [
            {"role": "user", "content": [
                {"type": "input_text", "text": "What is the secret word?"},
                {"type": "input_audio", "audio_url": format!("data:audio/x-wav;base64,{AUDIO_B64}")},
            ]},
        ]})
    };
    let refused = client
        .post(proxy.url("/v1/responses"))
        .bearer_auth(E2E_ADMIN_KEY)
        .json(&body("gpt-6.2-sol"))
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), 400);
    let text = refused.text().await.unwrap();
    assert!(
        text.contains("`gpt-6.2-sol` does not take audio input"),
        "{text}"
    );
    assert!(mock.seen().is_empty());

    let served = client
        .post(proxy.url("/v1/responses"))
        .bearer_auth(E2E_ADMIN_KEY)
        .json(&body("gpt-6.3-astra"))
        .send()
        .await
        .unwrap();
    assert_eq!(served.status(), 200);
    let _ = served.text().await.unwrap();
    let seen = mock.seen();
    assert_eq!(seen.len(), 1);
    let upstream: serde_json::Value = serde_json::from_slice(&seen[0].body).unwrap();
    assert_eq!(
        upstream["input"][0]["content"][1]["audio_url"],
        format!("data:audio/wav;base64,{AUDIO_B64}")
    );
}

/// G1: both catalog endpoints carry `input_modalities`.
#[tokio::test]
async fn catalog_endpoints_carry_input_modalities() {
    let mock = MockUpstream::spawn().await;
    let proxy =
        Proxy::spawn_config(codex_config(&mock, vec![codex_account("cx", "at-codex")])).await;
    let client = reqwest::Client::new();
    let get = |path: &'static str| {
        client
            .get(proxy.url(path))
            .bearer_auth(E2E_ADMIN_KEY)
            .header("x-api-key", E2E_ADMIN_KEY)
            .send()
    };
    let llmux: serde_json::Value = get("/llmux/models").await.unwrap().json().await.unwrap();
    let openai: serde_json::Value = get("/v1/models").await.unwrap().json().await.unwrap();
    let row = |doc: &serde_json::Value, key: &str, id: &str| {
        doc[key]
            .as_array()
            .and_then(|rows| rows.iter().find(|r| r["id"] == id).cloned())
            .unwrap_or_else(|| panic!("{id} missing from {key}"))
    };
    for (doc, key) in [(&llmux, "models"), (&openai, "data")] {
        for id in ["gpt-6.3-astra", "gpt-6.3-astra[1m]"] {
            assert_eq!(
                row(doc, key, id)["input_modalities"],
                serde_json::json!(["text", "image", "audio"]),
                "{key} {id}"
            );
        }
        for id in ["claude-opus-5-5", "gpt-6.2-sol"] {
            assert_eq!(
                row(doc, key, id)["input_modalities"],
                serde_json::json!(["text", "image"]),
                "{key} {id}"
            );
        }
    }
}

/// G4: Claude Code's own title request carries the clip to a model without
/// audio — it gets placeholder text, never a refusal of the user's turn.
#[tokio::test]
async fn harness_title_request_gets_placeholder_not_refusal() {
    const UPSTREAM_BODY: &str = r#"{"id":"msg_title","type":"message"}"#;
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::ok(UPSTREAM_BODY));
    let proxy = Proxy::spawn_config(routing_config(
        &mock,
        vec![oauth_account("claude-acct", "at-claude")],
        "error",
    ))
    .await;
    let body = serde_json::json!({
        "model": "claude-haiku-5-5",
        "max_tokens": 64,
        "system": [{"type": "text", "text": format!("{} Reply with a title.",
            "You are naming a coding session so the user can pick it out of a long list of sessions.")}],
        "messages": [{"role": "user", "content": [
            {"type": "text", "text": "listen"},
            {"type": "audio", "source": {"type": "base64", "media_type": "audio/wav", "data": AUDIO_B64}},
        ]}],
    });
    let client = reqwest::Client::new();
    let response = post_messages(&client, &proxy, &body.to_string()).await;
    assert_eq!(response.status(), 200);
    let seen = mock.seen();
    assert_eq!(seen.len(), 1);
    let upstream: serde_json::Value = serde_json::from_slice(&seen[0].body).expect("json");
    assert_eq!(
        upstream["messages"][0]["content"][1]["text"],
        llmux::audio::PLACEHOLDER
    );
}

/// The gate decides before any lease: with no codex account at all, a clip to
/// a codex model without audio is still the audio refusal, not a pool error.
#[tokio::test]
async fn audio_refusal_does_not_depend_on_account_availability() {
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn_config(routing_config(
        &mock,
        vec![oauth_account("claude-acct", "at-claude")],
        "error",
    ))
    .await;
    let client = reqwest::Client::new();
    let response = post_messages(&client, &proxy, &audio_request("gpt-6.2-sol", false)).await;
    assert_eq!(response.status(), 400);
    let body = response.text().await.expect("body");
    assert!(
        body.contains("`gpt-6.2-sol` does not take audio input"),
        "{body}"
    );
    assert!(mock.seen().is_empty());
}

/// G4 on the real reroute: an astra session's title request carries the clip,
/// is rerouted to the haiku-tier codex model (luna, no audio) and reaches it
/// as placeholder text — no `input_audio` upstream, no refusal.
#[tokio::test]
async fn rerouted_harness_title_gets_placeholder_not_audio() {
    let mock = MockUpstream::spawn().await;
    for text in ["Hi", r#"{"title":"Pineapple"}"#] {
        mock.push(ScriptedResponse::sse_plain(
            &classifier_response_sse(text),
            256,
        ));
    }
    let proxy = Proxy::spawn_config(routing_config(
        &mock,
        vec![codex_account("cx", "at-codex")],
        "error",
    ))
    .await;
    let client = reqwest::Client::new();
    let send = |body: serde_json::Value| {
        client
            .post(proxy.url("/v1/messages"))
            .header("x-api-key", "client-supplied-key")
            .json(&body)
            .send()
    };
    let warmup = send(harness_warmup("audio-title", "astra")).await.unwrap();
    assert_eq!(warmup.status(), 200);
    warmup.bytes().await.unwrap();
    let mut title = harness_title("audio-title", false);
    title["messages"][0]["content"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!({"type": "audio", "source": {
            "type": "base64", "media_type": "audio/wav", "data": AUDIO_B64}}));
    let response = send(title).await.unwrap();
    assert_eq!(response.status(), 200, "{}", response.text().await.unwrap());
    let sent = upstream_body(&mock, 1);
    assert_eq!(sent["model"], resolved_alias("luna"));
    let wire = sent.to_string();
    assert!(
        !wire.contains("input_audio") && !wire.contains(AUDIO_B64),
        "{wire}"
    );
    assert!(wire.contains(llmux::audio::PLACEHOLDER), "{wire}");
}

/// The Responses ingress bridged to another backend (grok here): a clip in
/// history becomes placeholder text before the bridge converts the request,
/// and the turn's own clip is the audio refusal — nothing reaches grok.
#[tokio::test]
async fn bridged_responses_audio_history_is_placeholder_and_new_audio_refused() {
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::sse_plain(
        &classifier_response_sse("ok"),
        256,
    ));
    let mut config = routing_config(&mock, vec![grok_routing_account(&mock)], "error");
    config.grok.upstream = mock.base_url();
    let model = config.grok.default_model.clone();
    let proxy = Proxy::spawn_config(config).await;
    let client = reqwest::Client::new();
    let clip = serde_json::json!({"type": "input_audio",
        "audio_url": format!("data:audio/wav;base64,{AUDIO_B64}")});
    let post = |input: serde_json::Value| {
        client
            .post(proxy.url("/v1/responses"))
            .bearer_auth(E2E_ADMIN_KEY)
            .json(&serde_json::json!({"model": model, "stream": true, "store": false, "input": input}))
            .send()
    };

    let refused = post(serde_json::json!([
        {"type": "message", "role": "user", "content": [clip.clone()]},
    ]))
    .await
    .unwrap();
    assert_eq!(refused.status(), 400);
    let detail = refused.text().await.unwrap();
    assert!(
        detail.contains(&format!("`{model}` does not take audio input")),
        "{detail}"
    );
    assert!(mock.seen().is_empty());

    let history = post(serde_json::json!([
        {"type": "message", "role": "user", "content": [clip]},
        {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "pineapple"}]},
        {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "thanks"}]},
    ]))
    .await
    .unwrap();
    assert_eq!(history.status(), 200, "{}", history.text().await.unwrap());
    let wire = String::from_utf8_lossy(&mock.seen()[0].body).to_string();
    assert!(
        !wire.contains("input_audio") && !wire.contains(AUDIO_B64),
        "{wire}"
    );
    assert!(wire.contains(llmux::audio::PLACEHOLDER), "{wire}");
}

// ---------------------------------------------------------------------------
// Claude message threads: only the new messages go upstream
// ---------------------------------------------------------------------------

/// The events of an answer with this id and text.
fn claude_events(id: &str, text: &str) -> String {
    let event = |name: &str, data: serde_json::Value| format!("event: {name}\ndata: {data}\n\n");
    [
        event(
            "message_start",
            serde_json::json!({"type": "message_start", "message": {"id": id, "usage": {"input_tokens": 5}}}),
        ),
        event(
            "content_block_start",
            serde_json::json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        ),
        event(
            "content_block_delta",
            serde_json::json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}}),
        ),
        event(
            "content_block_stop",
            serde_json::json!({"type": "content_block_stop", "index": 0}),
        ),
        event(
            "message_delta",
            serde_json::json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 2}}),
        ),
        event("message_stop", serde_json::json!({"type": "message_stop"})),
    ]
    .concat()
}

fn claude_answer(id: &str, text: &str) -> ScriptedResponse {
    ScriptedResponse::Sse {
        body: claude_events(id, text),
        chunk_size: 64,
        chunk_delay: Duration::from_millis(1),
        seven_day: Some((0.10, 86_400)),
        content_type: true,
        extra_headers: Vec::new(),
    }
}

/// The conversation as a client holds it: every turn sends all of it.
struct ClaudeChat {
    messages: Vec<serde_json::Value>,
}

impl ClaudeChat {
    fn body(&self) -> serde_json::Value {
        serde_json::json!({
            "model": "claude-opus-5-6",
            "max_tokens": 100,
            "stream": true,
            "system": "x".repeat(40_000),
            "tools": [{"name": "Read", "input_schema": {"type": "object"}}],
            "messages": self.messages,
        })
    }

    async fn say(&mut self, client: &reqwest::Client, proxy: &Proxy, text: &str) -> String {
        self.messages
            .push(serde_json::json!({"role": "user", "content": text}));
        let mut response = post_messages(client, proxy, &self.body().to_string()).await;
        assert_eq!(response.status(), 200);
        // Like Claude Code: the answer ends with `message_stop`, whatever its
        // connection does after that.
        let mut stream = Vec::new();
        while let Ok(Some(chunk)) = response.chunk().await {
            stream.extend(chunk);
        }
        let stream = String::from_utf8(stream).expect("text");
        assert!(stream.contains("message_stop"), "{stream}");
        let answer: String = stream
            .lines()
            .filter_map(|l| l.strip_prefix("data: "))
            .filter_map(|d| serde_json::from_str::<serde_json::Value>(d).ok())
            .filter_map(|e| e["delta"]["text"].as_str().map(str::to_string))
            .collect();
        self.messages.push(serde_json::json!({
            "role": "assistant", "content": [{"type": "text", "text": answer}]
        }));
        answer
    }
}

/// The mock is not `api.anthropic.com`, so threads need `"any-upstream"` here.
async fn threaded_proxy(mock: &MockUpstream) -> Proxy {
    Proxy::spawn_config(Config {
        upstream: mock.base_url(),
        accounts: vec![oauth_account("a", "at-a")],
        proxy: llmux::config::ProxyConfig {
            claude_threads: llmux::config::ClaudeThreads::AnyUpstream,
            ..Default::default()
        },
        ..Default::default()
    })
    .await
}

fn sent_bodies(mock: &MockUpstream) -> Vec<serde_json::Value> {
    let seen = mock.seen();
    let messages = seen.iter().filter(|r| r.path == "/v1/messages");
    messages
        .map(|r| serde_json::from_slice(&r.body).expect("json"))
        .collect()
}

#[tokio::test]
async fn a_claude_conversation_sends_only_its_new_messages() {
    let mock = MockUpstream::spawn().await;
    mock.push(claude_answer("msg_1", "one"));
    // The connection breaks behind the last event.
    mock.push(ScriptedResponse::SseThenCut {
        prefix: claude_events("msg_2", "two"),
    });
    mock.push(claude_answer("msg_3", "three"));
    let proxy = threaded_proxy(&mock).await;
    let client = reqwest::Client::new();
    let mut chat = ClaudeChat { messages: vec![] };
    for (say, hear) in [("first", "one"), ("second", "two"), ("third", "three")] {
        assert_eq!(chat.say(&client, &proxy, say).await, hear);
    }

    let sent = sent_bodies(&mock);
    assert_eq!(sent.len(), 3);
    assert_eq!(sent[0]["thread"], serde_json::json!({"type": "create"}));
    assert_eq!(sent[0]["system"].as_str().expect("system").len(), 40_000);
    for (turn, after, say) in [(1, "msg_1", "second"), (2, "msg_2", "third")] {
        assert_eq!(
            sent[turn],
            serde_json::json!({
                "model": "claude-opus-5-6",
                "max_tokens": 100,
                "stream": true,
                "messages": [{"role": "user", "content": say}],
                "thread": {"type": "continue", "previous_message_id": after},
            })
        );
    }
    for request in mock.seen().iter().filter(|r| r.path == "/v1/messages") {
        let beta = request.anthropic_beta.as_deref().unwrap_or_default();
        assert!(beta.contains("message-threads-2026-08-12"), "{beta}");
    }

    // The raw viewer keeps both: what the client sent and what went upstream.
    let last = raw_records(&proxy, 3).await.pop().expect("raw record");
    assert!(last.request_body.len() > 40_000);
    let upstream = last.upstream.expect("upstream half");
    assert!(upstream.request_body.expect("body").len() < 400);
}

/// `thread.type` of every request the API got, `none` without a thread.
fn sent_threads(mock: &MockUpstream) -> Vec<String> {
    sent_bodies(mock)
        .iter()
        .map(|b| b["thread"]["type"].as_str().unwrap_or("none").to_string())
        .collect()
}

/// An answer that is not streamed is remembered too.
#[tokio::test]
async fn a_conversation_without_streaming_sends_only_its_new_messages() {
    let mock = MockUpstream::spawn().await;
    let answer = |id: &str, text: &str| {
        serde_json::json!({
            "id": id, "type": "message", "role": "assistant", "stop_reason": "end_turn",
            "content": [{"type": "text", "text": text}],
            "usage": {"input_tokens": 5, "output_tokens": 2},
        })
    };
    let first = answer("msg_1", "one");
    mock.push(ScriptedResponse::ok(&first.to_string()));
    mock.push(ScriptedResponse::ok(&answer("msg_2", "two").to_string()));
    let proxy = threaded_proxy(&mock).await;
    let client = reqwest::Client::new();
    let mut chat = ClaudeChat { messages: vec![] };
    for text in ["first", "second"] {
        chat.messages
            .push(serde_json::json!({"role": "user", "content": text}));
        let mut body = chat.body();
        body["stream"] = false.into();
        let response = post_messages(&client, &proxy, &body.to_string()).await;
        assert_eq!(response.status(), 200);
        let heard: serde_json::Value = response.json().await.expect("json");
        if text == "first" {
            assert_eq!(heard, first);
        }
        chat.messages
            .push(serde_json::json!({"role": "assistant", "content": heard["content"]}));
    }
    assert_eq!(sent_threads(&mock), ["create", "continue"]);
    let sent = sent_bodies(&mock);
    assert_eq!(sent[1]["thread"]["previous_message_id"], "msg_1");
    assert_eq!(sent[1]["messages"].as_array().expect("messages").len(), 1);
}

/// Claude Code asks for a progress line with a copy of the conversation. The
/// conversation itself goes on after it, and an answer can be continued once.
#[tokio::test]
async fn a_side_request_does_not_use_up_the_thread() {
    let mock = MockUpstream::spawn().await;
    for (id, text) in [("msg_1", "one"), ("msg_side", "Reading"), ("msg_2", "two")] {
        mock.push(claude_answer(id, text));
    }
    let proxy = threaded_proxy(&mock).await;
    let client = reqwest::Client::new();
    let mut chat = ClaudeChat { messages: vec![] };
    chat.say(&client, &proxy, "first").await;
    let mut side = ClaudeChat {
        messages: chat.messages.clone(),
    };
    side.say(
        &client,
        &proxy,
        "Describe your most recent action in 3-5 words using present tense (-ing).",
    )
    .await;
    chat.say(&client, &proxy, "second").await;
    assert_eq!(sent_threads(&mock), ["create", "none", "continue"]);
    assert_eq!(
        sent_bodies(&mock)[2]["thread"]["previous_message_id"],
        "msg_1"
    );
}

/// The API may drop a thread at any time. The client must not notice.
#[tokio::test]
async fn a_lost_claude_thread_is_sent_again_whole_and_goes_on() {
    let lost = || {
        ScriptedResponse::ClientError {
        status: 404,
        body: r#"{"type":"error","error":{"type":"not_found_error","message":"No thread state was found","details":{"error_code":"thread_not_found"}}}"#.into(),
    }
    };
    let mock = MockUpstream::spawn().await;
    mock.push(claude_answer("msg_1", "one"));
    mock.push(lost());
    mock.push(claude_answer("msg_2", "two"));
    mock.push(claude_answer("msg_3", "three"));
    // Lost once more. The continue in between worked, so a new thread is still
    // worth a try.
    mock.push(lost());
    mock.push(claude_answer("msg_4", "four"));
    let proxy = threaded_proxy(&mock).await;
    let client = reqwest::Client::new();
    let mut chat = ClaudeChat { messages: vec![] };
    for (say, hear) in [
        ("first", "one"),
        ("second", "two"),
        ("third", "three"),
        ("fourth", "four"),
    ] {
        assert_eq!(chat.say(&client, &proxy, say).await, hear);
    }
    assert_eq!(
        sent_threads(&mock),
        ["create", "continue", "create", "continue", "continue", "create"]
    );
    let sent = sent_bodies(&mock);
    assert_eq!(sent[2]["messages"].as_array().expect("messages").len(), 3);
    assert_eq!(sent[3]["thread"]["previous_message_id"], "msg_2");
}

/// An attempt that broke off is no reason to send megabytes: the client's next
/// one still carries only the new message. The status says that it failed, even
/// next to a whole message.
#[tokio::test]
async fn a_turn_that_failed_is_continued_by_the_next_attempt() {
    let failed = r#"{"type":"error","error":{"type":"api_error","message":"no"}}"#;
    let message = r#"{"type":"message","id":"msg_no","role":"assistant","content":[],"stop_reason":"end_turn","usage":{}}"#;
    for (status, body, got) in [(500, failed, 502), (422, message, 422)] {
        let mock = MockUpstream::spawn().await;
        mock.push(claude_answer("msg_1", "one"));
        mock.push(ScriptedResponse::ClientError {
            status,
            body: body.into(),
        });
        mock.push(claude_answer("msg_2", "two"));
        let proxy = threaded_proxy(&mock).await;
        let client = reqwest::Client::new();
        let mut chat = ClaudeChat { messages: vec![] };
        chat.say(&client, &proxy, "first").await;
        let second = serde_json::json!({"role": "user", "content": "second"});
        chat.messages.push(second);
        let body = chat.body().to_string();
        let first = post_messages(&client, &proxy, &body).await;
        assert_eq!(first.status(), got);
        assert_eq!(post_messages(&client, &proxy, &body).await.status(), 200);
        assert_eq!(sent_threads(&mock), ["create", "continue", "continue"]);
        let sent = sent_bodies(&mock);
        assert_eq!(sent[2], sent[1]);
    }
}

/// What Claude Code asks for the line about a background agent.
fn progress_question() -> serde_json::Value {
    let mut messages = vec![serde_json::json!({"role": "user", "content": "Fix the build."})];
    for step in 0..40 {
        let id = format!("toolu_{step}");
        messages.push(serde_json::json!({"role": "assistant", "content": [
            {"type": "tool_use", "id": id, "name": "Read", "input": {"path": format!("{step}.rs")}}
        ]}));
        messages.push(serde_json::json!({"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": id, "content": "x".repeat(20_000)}
        ]}));
    }
    messages.push(serde_json::json!({"role": "user", "content":
        "Describe your most recent action in 3-5 words using present tense (-ing)."}));
    serde_json::json!({
        "model": "claude-opus-5-6", "max_tokens": 100, "stream": true,
        "tools": [{"name": "Read", "input_schema": {"type": "object"}}],
        "messages": messages,
    })
}

#[tokio::test]
async fn progress_questions_stay_whole_without_threads() {
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn_config(Config {
        upstream: mock.base_url(),
        accounts: vec![oauth_account("a", "at-a")],
        proxy: llmux::config::ProxyConfig {
            claude_threads: llmux::config::ClaudeThreads::Off,
            ..Default::default()
        },
        ..Default::default()
    })
    .await;
    let body = progress_question();
    let client = reqwest::Client::new();
    let answer = post_messages(&client, &proxy, &body.to_string()).await;
    assert_eq!(answer.status(), 200);
    let sent = sent_bodies(&mock);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["messages"], body["messages"]);
}

/// Nothing went to the client yet, so it can send its request again.
#[tokio::test]
async fn an_answer_in_one_piece_that_breaks_off_is_a_502() {
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::ClientErrorCut { status: 400 });
    let proxy = Proxy::spawn(&mock.base_url(), vec![oauth_account("a", "at-a")]).await;
    let body = r#"{"model":"claude-opus-5-6","max_tokens":16,"messages":[{"role":"user","content":"hi"}]}"#;
    let answer = post_messages(&reqwest::Client::new(), &proxy, body).await;
    assert_eq!(answer.status(), 502);
    assert_eq!(answer.headers()["connection"], "close");
    let answer: serde_json::Value = answer.json().await.expect("json");
    let message = answer["error"]["message"].as_str().expect("message");
    assert!(message.contains("body read failed"), "{message}");
}

/// An error that is not about the request is no reason to send megabytes.
#[tokio::test]
async fn a_failed_progress_question_is_not_sent_whole() {
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::ClientError {
        status: 500,
        body: "{}".into(),
    });
    let proxy = threaded_proxy(&mock).await;
    let body = progress_question().to_string();
    let answer = post_messages(&reqwest::Client::new(), &proxy, &body).await;
    assert_eq!(answer.status(), 502);
    let sent = sent_bodies(&mock);
    assert_eq!(sent.len(), 1);
    assert!(sent[0].to_string().len() < 12_000);
}

/// Claude Code asks what an agent is doing with the agent's whole conversation.
/// The last steps are enough, unless the API disagrees.
#[tokio::test]
async fn a_progress_question_carries_the_last_steps_only() {
    let body = progress_question();
    let refused = ScriptedResponse::ClientError {
        status: 400,
        body: r#"{"type":"error","error":{"type":"invalid_request_error","message":"no"}}"#.into(),
    };
    let mock = MockUpstream::spawn().await;
    mock.push(claude_answer("msg_1", "Reading 39.rs"));
    mock.push(refused);
    mock.push(claude_answer("msg_2", "Reading 39.rs"));
    let proxy = threaded_proxy(&mock).await;
    let client = reqwest::Client::new();
    for _ in 0..2 {
        let answer = post_messages(&client, &proxy, &body.to_string()).await;
        assert_eq!(answer.status(), 200);
        assert!(answer.text().await.expect("text").contains("Reading 39.rs"));
    }
    let sent = sent_bodies(&mock);
    let sizes: Vec<_> = sent.iter().map(|b| b.to_string().len()).collect();
    assert_eq!(sent.len(), 3);
    assert!(sizes[0] < 12_000, "{sizes:?}");
    assert_eq!(sent[1], sent[0]);
    assert_eq!(sent[2]["messages"], body["messages"], "the client's own");
    let short = sent[0]["messages"].as_array().expect("messages");
    assert_eq!(
        short.last(),
        body["messages"].as_array().expect("messages").last()
    );
    assert_eq!(sent_threads(&mock), ["none", "none", "none"]);

    // The raw viewer shows the request that got each answer.
    let went_up: Vec<serde_json::Value> = raw_records(&proxy, 2)
        .await
        .into_iter()
        .map(|r| r.upstream.expect("not the client's own request"))
        .map(|u| serde_json::from_str(&u.request_body.expect("body")).expect("json"))
        .collect();
    assert_eq!(went_up, [sent[0].clone(), sent[2].clone()]);
}

/// llmux changed the request, so a refusal may be its own doing: the client's
/// own request goes out before the client sees an error.
#[tokio::test]
async fn a_refused_request_is_tried_as_the_client_sent_it() {
    const ERROR: &str = r#"{"type":"error","error":{"type":"invalid_request_error","message":"prompt is too long"}}"#;
    let refused = || ScriptedResponse::ClientError {
        status: 400,
        body: ERROR.into(),
    };
    // The second error breaks off before it can be read.
    for refusal in [refused(), ScriptedResponse::ClientErrorCut { status: 400 }] {
        let mock = MockUpstream::spawn().await;
        mock.push(claude_answer("msg_1", "one"));
        mock.push(refusal);
        mock.push(claude_answer("msg_2", "two"));
        let proxy = threaded_proxy(&mock).await;
        let client = reqwest::Client::new();
        let mut chat = ClaudeChat { messages: vec![] };
        chat.say(&client, &proxy, "first").await;
        assert_eq!(chat.say(&client, &proxy, "second").await, "two");
        let last = mock.seen().pop().expect("request");
        let answer = chat.messages.pop().expect("answer");
        assert_eq!(last.body, chat.body().to_string().into_bytes());
        assert_eq!(last.anthropic_beta, None);

        // Refused as the client sent it too: that is the client's error.
        chat.messages.push(answer);
        chat.messages
            .push(serde_json::json!({"role": "user", "content": "third"}));
        mock.push(refused());
        let sent = mock.seen().len();
        let response = post_messages(&client, &proxy, &chat.body().to_string()).await;
        assert_eq!(response.status(), 400);
        assert_eq!(response.text().await.expect("body"), ERROR);
        assert_eq!(mock.seen().len(), sent + 1, "sent once, as it came");
    }
}

/// The first turn already asks for a thread. When that is refused, the client's
/// bytes go out as they came, whatever their spacing and order of keys.
#[tokio::test]
async fn a_refused_first_turn_goes_out_byte_for_byte() {
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::ClientError {
        status: 404,
        body: r#"{"type":"error","error":{"type":"not_found_error","message":"other"}}"#.into(),
    });
    mock.push(claude_answer("msg_1", "one"));
    let proxy = threaded_proxy(&mock).await;
    let client = reqwest::Client::new();
    let rest = format!(
        r#"  "stream":true, "model" : "claude-opus-5-6",
        "max_tokens":100,"tools":[ {{"name":"Read","input_schema":{{"type":"object","properties":{{"b":{{}},"a":{{}}}}}}}} ],
        "system":"{}", "messages":[{{"role":"user","content":"first"}}] }}"#,
        "x".repeat(40_000)
    );
    let raw = format!("{{{rest}");
    let response = post_messages(&client, &proxy, &raw).await;
    assert_eq!(response.status(), 200);
    assert!(response.text().await.expect("stream").contains("one"));

    let sent: Vec<_> = mock.seen();
    let sent: Vec<_> = sent.iter().filter(|r| r.path == "/v1/messages").collect();
    assert_eq!(sent.len(), 2);
    let on_a_thread = format!(r#"{{"thread":{{"type":"create"}},{rest}"#);
    assert_eq!(sent[0].body, on_a_thread.as_bytes());
    assert_eq!(sent[1].body, raw.as_bytes());
    assert_eq!(sent[1].anthropic_beta, None);

    let status: serde_json::Value = client
        .get(proxy.url("/llmux/status"))
        .header("x-api-key", E2E_ADMIN_KEY)
        .send()
        .await
        .expect("status")
        .json()
        .await
        .expect("json");
    assert_eq!(
        status["claude_threads"],
        serde_json::json!({
            "continued": 0, "sent_whole": 1, "refused": 1,
            "client_bytes": raw.len(), "sent_bytes": raw.len() + on_a_thread.len(),
        })
    );
}

/// Any other error is not about the thread and goes to the client as it is.
#[tokio::test]
async fn an_error_that_is_not_a_refusal_is_not_sent_again() {
    let mock = MockUpstream::spawn().await;
    mock.push(claude_answer("msg_1", "one"));
    mock.push(ScriptedResponse::ClientError {
        status: 413,
        body: r#"{"type":"error","error":{"type":"request_too_large","message":"m"}}"#.into(),
    });
    let proxy = threaded_proxy(&mock).await;
    let client = reqwest::Client::new();
    let mut chat = ClaudeChat { messages: vec![] };
    chat.say(&client, &proxy, "first").await;
    chat.messages
        .push(serde_json::json!({"role": "user", "content": "second"}));
    let response = post_messages(&client, &proxy, &chat.body().to_string()).await;
    assert_eq!(response.status(), 413);
    assert_eq!(sent_threads(&mock), ["create", "continue"]);
}

/// Without a thread the client's request goes out byte for byte: when it is
/// turned off, and by default on any server but Anthropic's own, which might
/// ignore the `thread` field and answer without the conversation.
#[tokio::test]
async fn another_upstream_gets_threads_only_when_the_config_says_so() {
    use llmux::config::ClaudeThreads::{All, AnyUpstream, Off, Subscriptions};
    for (setting, threaded) in [
        (Subscriptions, false),
        (All, false),
        (AnyUpstream, true),
        (Off, false),
    ] {
        let mock = MockUpstream::spawn().await;
        mock.push(claude_answer("msg_1", "one"));
        mock.push(claude_answer("msg_2", "two"));
        let proxy = Proxy::spawn_config(Config {
            upstream: mock.base_url(),
            accounts: vec![oauth_account("a", "at-a")],
            proxy: llmux::config::ProxyConfig {
                claude_threads: setting,
                ..Default::default()
            },
            ..Default::default()
        })
        .await;
        let client = reqwest::Client::new();
        let mut chat = ClaudeChat { messages: vec![] };
        chat.say(&client, &proxy, "first").await;
        chat.say(&client, &proxy, "second").await;
        let last = mock.seen().pop().expect("request");
        chat.messages.pop();
        let as_sent = last.body == chat.body().to_string().into_bytes();
        assert_eq!(as_sent, !threaded, "{setting:?}");
        assert_eq!(last.anthropic_beta.is_none(), !threaded, "{setting:?}");
    }
}

/// OpenRouter speaks the same format but has no threads.
#[tokio::test]
async fn an_openrouter_conversation_never_uses_a_thread() {
    let mock = MockUpstream::spawn().await;
    mock.push(claude_answer("gen_1", "one"));
    mock.push(claude_answer("gen_2", "two"));
    let mut config = openrouter_config(&mock, vec![openrouter_account("or", "sk-or-v1-key")]);
    config.proxy.claude_threads = llmux::config::ClaudeThreads::AnyUpstream;
    let proxy = Proxy::spawn_config(config).await;
    let client = reqwest::Client::new();
    let mut messages = vec![];
    for text in ["first", "second"] {
        messages.push(serde_json::json!({"role": "user", "content": text.repeat(8_000)}));
        let body = serde_json::json!({
            "model": "or-nemotron-3-ultra", "max_tokens": 8, "stream": true, "messages": messages
        });
        let response = post_messages(&client, &proxy, &body.to_string()).await;
        assert_eq!(response.status(), 200);
        response.text().await.expect("stream");
        messages.push(serde_json::json!({"role": "assistant", "content": "one"}));
    }
    let seen = mock.seen();
    assert_eq!(seen.len(), 2);
    for request in seen {
        let body: serde_json::Value = serde_json::from_slice(&request.body).expect("json");
        assert!(body.get("thread").is_none());
        assert!(!request
            .anthropic_beta
            .unwrap_or_default()
            .contains("threads"));
    }
}

/// Threads do not depend on what the raw log keeps, and the status says what
/// they saved.
#[tokio::test]
async fn threads_work_with_the_raw_log_off_or_small() {
    for (enabled, max_body_bytes) in [(false, 8 << 20), (true, 100)] {
        let mock = MockUpstream::spawn().await;
        mock.push(claude_answer("msg_1", "one"));
        mock.push(claude_answer("msg_2", "two"));
        let proxy = Proxy::spawn_config(Config {
            upstream: mock.base_url(),
            accounts: vec![oauth_account("a", "at-a")],
            proxy: llmux::config::ProxyConfig {
                claude_threads: llmux::config::ClaudeThreads::AnyUpstream,
                ..Default::default()
            },
            raw_io: llmux::config::RawIoConfig {
                enabled,
                max_body_bytes,
                ..Default::default()
            },
            ..Default::default()
        })
        .await;
        let client = reqwest::Client::new();
        let mut chat = ClaudeChat { messages: vec![] };
        chat.say(&client, &proxy, "first").await;
        chat.say(&client, &proxy, "second").await;
        assert_eq!(sent_bodies(&mock)[1]["thread"]["type"], "continue");
        let status: serde_json::Value = client
            .get(proxy.url("/llmux/status"))
            .header("x-api-key", E2E_ADMIN_KEY)
            .send()
            .await
            .expect("status")
            .json()
            .await
            .expect("json");
        let counts = &status["claude_threads"];
        assert_eq!(counts["continued"], 1);
        assert_eq!(counts["sent_whole"], 1);
        assert!(counts["client_bytes"].as_u64() > Some(80_000));
        assert!(counts["sent_bytes"].as_u64() < Some(42_000));
        if enabled {
            let path = proxy._tmp.path().join("raw-io.jsonl");
            for record in llmux::proxy::raw_io::load_all(&path) {
                assert!(
                    record.response_body.len() < 200,
                    "the log keeps its own cap"
                );
            }
        }
    }
}
