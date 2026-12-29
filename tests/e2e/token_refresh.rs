//! A refreshed token must reach the pool and the config file exactly once,
//! whatever happens to the request that asked for it. Every provider whose
//! token expires goes through the same cases; the token endpoint is the mock.
use super::*;
use llmux::proxy::server::background_refresh_pass;

/// Every kind of account that refreshes a token.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    Claude,
    Codex,
    Grok,
    Gemini,
}

const KINDS: [Kind; 4] = [Kind::Claude, Kind::Codex, Kind::Grok, Kind::Gemini];

impl Kind {
    fn account(self, mock: &MockUpstream, name: &str, expires_at_ms: u64) -> AccountConfig {
        let access_token = format!("at-{name}");
        let refresh_token = format!("rt-{name}");
        let credential = match self {
            Self::Claude => AccountCredential::Oauth {
                account_uuid: format!("uuid-{name}"),
                access_token,
                refresh_token,
                expires_at_ms,
                tier: None,
                last_refresh_ms: None,
                login_expires_at_ms: None,
            },
            Self::Codex => AccountCredential::Codex {
                account_id: format!("acct-{name}"),
                access_token,
                refresh_token,
                expires_at_ms,
                last_refresh_ms: None,
            },
            Self::Grok => AccountCredential::Grok {
                subject: format!("sub-{name}"),
                access_token,
                refresh_token,
                expires_at_ms,
                token_endpoint: format!("{}/v1/oauth/token", mock.base_url()),
                last_refresh_ms: None,
            },
            Self::Gemini => AccountCredential::Gemini {
                email: format!("{name}@example.com"),
                access_token,
                refresh_token,
                expires_at_ms,
                project_id: "proj-1".into(),
                last_refresh_ms: None,
            },
        };
        AccountConfig {
            name: name.to_string(),
            credential,
        }
    }

    /// A streamed turn addressed to this kind's models.
    fn request(self) -> String {
        let model = match self {
            Self::Claude => "claude-sonnet-4-5",
            Self::Codex => "gpt-5.6-sol",
            Self::Grok => "grok-4.5",
            Self::Gemini => "gemini",
        };
        serde_json::json!({"model": model, "max_tokens": 16, "stream": true,
            "messages": [{"role": "user", "content": "hi"}]})
        .to_string()
    }

    /// What this kind's upstream answers a turn with.
    fn answer(self) -> ScriptedResponse {
        match self {
            Self::Claude => ScriptedResponse::ok(MockUpstream::DEFAULT_OK),
            Self::Codex | Self::Grok => ScriptedResponse::sse_plain(CODEX_RESPONSES_SSE, 64),
            Self::Gemini => ScriptedResponse::sse_plain(&gemini_text_turn("ok"), 64),
        }
    }
}

/// Every endpoint points at the mock. The background refresh is off, so a
/// token grant can only come from a request.
fn config(mock: &MockUpstream, accounts: Vec<AccountConfig>) -> Config {
    let mut config = gemini_config_with(mock, gemini_account("proj-1", far_future_ms()));
    config.accounts = accounts;
    config.codex.token_url = format!("{}/v1/oauth/token", mock.base_url());
    config.scheduler.refresh_ahead_secs = 0;
    config
}

/// Inside the 5-minute window in which a request refreshes the token first.
fn about_to_expire() -> u64 {
    epoch_ms_now() + 60_000
}

fn tokens(credential: &AccountCredential) -> (String, String) {
    let (AccountCredential::Oauth { access_token, .. }
    | AccountCredential::Codex { access_token, .. }
    | AccountCredential::Grok { access_token, .. }
    | AccountCredential::Gemini { access_token, .. }) = credential
    else {
        panic!("no tokens in {credential:?}");
    };
    let refresh_token = credential.refresh_token().expect("a kind that refreshes");
    (access_token.clone(), refresh_token.to_string())
}

fn refreshed() -> (String, String) {
    (
        MockUpstream::REFRESHED_ACCESS_TOKEN.into(),
        MockUpstream::REFRESHED_REFRESH_TOKEN.into(),
    )
}

fn on_disk(proxy: &Proxy, name: &str) -> (String, String) {
    let config = config::load_path(&proxy.config_path).expect("config");
    let account = config.accounts.iter().find(|a| a.name == name);
    tokens(&account.expect("account on disk").credential)
}

fn in_pool(pool: &AccountPool, name: &str) -> (String, String) {
    tokens(&pool.credential(&AccountId(name.into())).expect("in pool"))
}

async fn until(what: &str, mut done: impl FnMut() -> bool) {
    for _ in 0..200 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("timed out waiting until {what}");
}

/// Wait until `n` requests hold an account, so until they are past the lease.
async fn in_flight(proxy: &Proxy, n: u32) {
    let held = || proxy.pool.snapshot().accounts[0].in_flight == n;
    until(&format!("{n} requests are in flight"), held).await;
}

/// Send a turn and hang up while the token endpoint holds back its answer.
/// Returns once the daemon has dropped the request.
async fn hang_up_during_the_refresh(mock: &MockUpstream, proxy: &Proxy, body: String) {
    let client = reqwest::Client::new();
    tokio::select! {
        _ = post_messages(&client, proxy, &body) => panic!("answered without the token"),
        () = until("the token grant is sent", || mock.token_hits() == 1) => {}
    }
    in_flight(proxy, 0).await;
}

/// The bearer of each turn the provider was asked for. The usage reads of the
/// background poller are GETs, or go to a path of their own.
fn turns(mock: &MockUpstream) -> Vec<String> {
    mock.seen()
        .into_iter()
        .filter(|r| r.method == "POST" && r.path != GEMINI_QUOTA_PATH)
        .map(|r| r.authorization.unwrap_or_default())
        .collect()
}

/// The provider retires the old refresh token when it answers. A client that
/// hangs up in that moment must not take the new one with it.
#[tokio::test]
async fn a_client_that_hangs_up_during_a_refresh_does_not_lose_the_new_tokens() {
    for kind in KINDS {
        let mock = MockUpstream::spawn().await;
        mock.hold_tokens(true);
        mock.set_default(kind.answer());
        let account = kind.account(&mock, "a", about_to_expire());
        let proxy = Proxy::spawn_config(config(&mock, vec![account])).await;

        hang_up_during_the_refresh(&mock, &proxy, kind.request()).await;
        mock.hold_tokens(false);

        until(&format!("{kind:?}: the pool has the new tokens"), || {
            in_pool(&proxy.pool, "a") == refreshed()
        })
        .await;
        until(&format!("{kind:?}: the file has the new tokens"), || {
            on_disk(&proxy, "a") == refreshed()
        })
        .await;

        let next = post_messages(&reqwest::Client::new(), &proxy, &kind.request()).await;
        assert_eq!(next.status(), 200, "{kind:?}");
        assert_eq!(mock.token_hits(), 1, "{kind:?}: no second grant");
    }
}

/// The daemon stops while a refresh is running that no connection waits for
/// any more. `serve` may return only after the new tokens are in the file.
#[tokio::test]
async fn shutdown_waits_for_a_refresh_whose_client_is_gone() {
    let mock = MockUpstream::spawn().await;
    mock.hold_tokens(true);
    let account = Kind::Grok.account(&mock, "a", about_to_expire());
    let mut proxy = Proxy::spawn_config(config(&mock, vec![account])).await;

    hang_up_during_the_refresh(&mock, &proxy, Kind::Grok.request()).await;
    let stopped = reqwest::Client::new()
        .post(proxy.url("/llmux/shutdown"))
        .header("x-api-key", E2E_ADMIN_KEY)
        .send()
        .await
        .expect("shutdown reachable");
    assert_eq!(stopped.status(), 200);
    drop(stopped);

    // No connection is open, so nothing but the refresh holds the daemon.
    let early = tokio::time::timeout(Duration::from_secs(1), &mut proxy.served).await;
    assert!(early.is_err(), "the daemon left the refresh behind");
    assert_eq!(on_disk(&proxy, "a").1, "rt-a");
    mock.hold_tokens(false);
    tokio::time::timeout(Duration::from_secs(20), &mut proxy.served)
        .await
        .expect("the daemon exits")
        .expect("serve does not panic")
        .expect("serve ends cleanly");
    assert_eq!(on_disk(&proxy, "a"), refreshed());
}

/// docs/grok/trace.md T3 §5: a 401 refreshes the token once and retries. The
/// client sees the answer, not a 429 for an account that was benched.
#[tokio::test]
async fn grok_401_refreshes_once_and_retries() {
    let mock = MockUpstream::spawn().await;
    let account = Kind::Grok.account(&mock, "a", far_future_ms());
    let proxy = Proxy::spawn_config(config(&mock, vec![account])).await;
    mock.push(ScriptedResponse::AuthRejected);
    mock.set_default(Kind::Grok.answer());

    let response = post_messages(&reqwest::Client::new(), &proxy, &Kind::Grok.request()).await;
    assert_eq!(response.status(), 200);
    assert!(response
        .text()
        .await
        .expect("body")
        .contains("message_stop"));

    assert_eq!(mock.token_hits(), 1, "exactly one refresh");
    assert_eq!(turns(&mock), ["Bearer at-a", "Bearer at-refreshed"]);
    assert!(proxy.pool.snapshot().accounts[0].healthy, "never benched");
    assert_eq!(on_disk(&proxy, "a"), refreshed());
}

/// The token is refreshed before the turn, and the provider still answers 401.
/// The retry must not spend the new refresh token on a grant whose result the
/// pool then turns away.
#[tokio::test]
async fn a_401_right_after_a_refresh_does_not_burn_the_new_refresh_token() {
    for kind in KINDS {
        let mock = MockUpstream::spawn().await;
        let account = kind.account(&mock, "a", about_to_expire());
        let proxy = Proxy::spawn_config(config(&mock, vec![account])).await;
        mock.push(ScriptedResponse::AuthRejected);
        mock.set_default(kind.answer());

        let response = post_messages(&reqwest::Client::new(), &proxy, &kind.request()).await;
        assert_eq!(response.status(), 200, "{kind:?}");
        assert_eq!(mock.token_hits(), 1, "{kind:?}");
        assert_eq!(turns(&mock), ["Bearer at-refreshed"; 2], "{kind:?}");
        assert_eq!(in_pool(&proxy.pool, "a"), refreshed(), "{kind:?}");
    }
}

/// Requests that meet the same expired token spend its refresh token once.
#[tokio::test]
async fn concurrent_requests_spend_a_refresh_token_once() {
    for kind in KINDS {
        let mock = MockUpstream::spawn().await;
        mock.hold_tokens(true);
        mock.set_default(kind.answer());
        let account = kind.account(&mock, "a", 1_000);
        let proxy = Proxy::spawn_config(config(&mock, vec![account])).await;

        let client = reqwest::Client::new();
        let body = kind.request();
        let turn = || post_messages(&client, &proxy, &body);
        let all_wait = async {
            in_flight(&proxy, 4).await;
            mock.hold_tokens(false);
        };
        let (a, b, c, d, ()) = tokio::join!(turn(), turn(), turn(), turn(), all_wait);
        for response in [a, b, c, d] {
            assert_eq!(response.status(), 200, "{kind:?}");
        }
        assert_eq!(mock.token_hits(), 1, "{kind:?}: one grant for all requests");
        assert_eq!(turns(&mock), ["Bearer at-refreshed"; 4], "{kind:?}");
        assert_eq!(on_disk(&proxy, "a"), refreshed(), "{kind:?}");
    }
}

/// The background pass and a request that meet the same token share the grant.
#[tokio::test]
async fn a_background_refresh_and_a_request_share_one_grant() {
    for kind in KINDS {
        let mock = MockUpstream::spawn().await;
        mock.hold_tokens(true);
        mock.set_default(kind.answer());
        let account = kind.account(&mock, "a", about_to_expire());
        let mut config = config(&mock, vec![account]);
        config.scheduler.refresh_ahead_secs = 7 * 3_600;
        let proxy = Proxy::spawn_config(config).await;
        // The first pass runs at startup; nobody has sent a request yet.
        until("the background grant is sent", || mock.token_hits() == 1).await;

        let (client, body) = (reqwest::Client::new(), kind.request());
        let both_wait = async {
            in_flight(&proxy, 1).await;
            mock.hold_tokens(false);
        };
        let (turn, ()) = tokio::join!(post_messages(&client, &proxy, &body), both_wait);
        assert_eq!(turn.status(), 200, "{kind:?}");
        assert_eq!(mock.token_hits(), 1, "{kind:?}: the request joined it");
        assert_eq!(turns(&mock), ["Bearer at-refreshed"], "{kind:?}");
        assert_eq!(on_disk(&proxy, "a"), refreshed(), "{kind:?}");
    }
}

/// While the token endpoint is down, requests go on with the token that is
/// still valid, and do not each ask the endpoint again.
#[tokio::test]
async fn requests_share_a_failed_refresh_for_a_while() {
    /// One refresh: the first try and two retries on a 5xx.
    const TRIES: usize = 3;
    for kind in KINDS {
        let mock = MockUpstream::spawn().await;
        mock.fail_refresh("rt-a");
        mock.set_default(kind.answer());
        let account = kind.account(&mock, "a", about_to_expire());
        let proxy = Proxy::spawn_config(config(&mock, vec![account])).await;
        for _ in 0..2 {
            let turn = post_messages(&reqwest::Client::new(), &proxy, &kind.request()).await;
            assert_eq!(turn.status(), 200, "{kind:?}");
            assert_eq!(mock.token_hits(), TRIES, "{kind:?}");
        }
        assert!(proxy.pool.snapshot().accounts[0].healthy, "{kind:?}");
    }
}

/// The background pass refreshes one account per tick, the one that expires
/// first. When that one cannot be refreshed, the next tick is another
/// account's turn.
#[tokio::test]
async fn a_failing_account_does_not_take_every_background_refresh() {
    for kind in KINDS {
        let mock = MockUpstream::spawn().await;
        mock.fail_refresh("rt-broken");
        let soon = epoch_ms_now() + 5 * 60_000;
        let mut config = config(
            &mock,
            vec![
                kind.account(&mock, "broken", soon),
                kind.account(&mock, "waiting", soon + 60_000),
            ],
        );
        config.scheduler.refresh_ahead_secs = 7 * 3_600;
        let pool = AccountPool::new(&config.accounts);
        let mut state = AppState::new(config, pool.clone(), None, None).expect("app state");
        state.config_path = None;
        state.activity_log_path = None;
        state.raw_io_path = None;

        background_refresh_pass(&state).await;
        assert_eq!(in_pool(&pool, "waiting").0, "at-waiting", "{kind:?}");
        background_refresh_pass(&state).await;
        assert_eq!(in_pool(&pool, "waiting"), refreshed(), "{kind:?}");
        assert!(
            pool.snapshot().accounts.iter().all(|a| a.healthy),
            "{kind:?}: an outage benches nobody"
        );
    }
}
