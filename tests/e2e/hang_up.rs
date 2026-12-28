//! A client that hangs up before it got an answer ends its request: the
//! dashboard must not go on showing it as in progress.
use super::*;

/// The status of a request whose client left before the response headers.
const CLIENT_CLOSED_REQUEST: u64 = 499;

async fn dashboard(proxy: &Proxy) -> serde_json::Value {
    let reply = get_dashboard(proxy, Some(E2E_ADMIN_KEY)).await;
    reply.json().await.expect("dashboard document")
}

fn in_progress(doc: &serde_json::Value) -> usize {
    doc["activity"]["in_flight"].as_array().map_or(0, Vec::len)
}

async fn until(what: &str, proxy: &Proxy, done: impl Fn(&serde_json::Value) -> bool) {
    for _ in 0..100 {
        if done(&dashboard(proxy).await) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!(
        "timed out waiting until {what}: {}",
        dashboard(proxy).await["activity"]
    );
}

/// Send `body` to `path`, hang up once `ready`, and return the document that
/// shows the request as ended.
async fn hang_up(
    proxy: &Proxy,
    path: &str,
    body: &str,
    ready: impl Fn() -> bool,
) -> serde_json::Value {
    let request = reqwest::Client::new()
        .post(proxy.url(path))
        .header("content-type", "application/json")
        .bearer_auth(E2E_ADMIN_KEY)
        .body(body.to_string());
    let request = tokio::spawn(request.send());
    until("the request is in progress", proxy, |doc| {
        ready() && in_progress(doc) == 1
    })
    .await;
    request.abort();
    until("no request is in progress", proxy, |doc| {
        in_progress(doc) == 0
    })
    .await;
    dashboard(proxy).await
}

/// One completed row, with the account and model it was sent to.
fn assert_ended_by_the_client(doc: &serde_json::Value, account: &str, model: &str) {
    let rows = doc["activity"]["completed"].as_array().expect("completed");
    let rows: Vec<_> = rows.iter().filter(|r| r["kind"] == "request").collect();
    assert_eq!(rows.len(), 1, "reported once: {rows:?}");
    let row = rows[0];
    assert_eq!(row["status"], CLIENT_CLOSED_REQUEST, "{row}");
    assert_eq!(row["account"], account, "{row}");
    assert_eq!(row["model"], model, "{row}");
    assert!(row["tokens"].is_null(), "nothing was measured: {row}");
    assert_ne!(row["aborted"], true, "the provider did not fail: {row}");
}

const TURN: &str = r#"{"model":"claude-sonnet-4-5","messages":[{"role":"user","content":"hi"}]}"#;

#[tokio::test]
async fn a_client_that_leaves_before_the_response_headers_ends_its_row() {
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::Silent);
    let proxy = Proxy::spawn(&mock.base_url(), vec![oauth_account("a", "at-a")]).await;
    let sent = || !mock.seen().is_empty();
    let doc = hang_up(&proxy, "/v1/messages", TURN, sent).await;
    assert_ended_by_the_client(&doc, "a", "claude-sonnet-4-5");
    assert_eq!(proxy.pool.snapshot().accounts[0].in_flight, 0);
}

/// The Responses ingress goes through a return adapter of its own.
#[tokio::test]
async fn a_codex_client_that_leaves_before_the_response_headers_ends_its_row() {
    let mock = MockUpstream::spawn().await;
    mock.push(ScriptedResponse::Silent);
    let config = codex_config(&mock, vec![codex_account("cx", "at-codex")]);
    let proxy = Proxy::spawn_config(config).await;
    let turn = r#"{"model":"gpt-5.6-sol","input":"hi","stream":true}"#;
    let sent = || !mock.seen().is_empty();
    let doc = hang_up(&proxy, "/v1/responses", turn, sent).await;
    assert_ended_by_the_client(&doc, "cx", "gpt-5.6-sol");
}

/// A non-streamed turn on a translated backend is collected before anything
/// goes to the client, so the wait goes on after the upstream headers.
#[tokio::test]
async fn a_client_that_leaves_while_its_answer_is_collected_ends_its_row() {
    let mock = MockUpstream::spawn().await;
    // The first bytes come at once, the rest never does.
    mock.hold_streams(true);
    mock.push(ScriptedResponse::Sse {
        body: CODEX_RESPONSES_SSE.into(),
        chunk_size: 64,
        chunk_delay: Duration::ZERO,
        seven_day: None,
        content_type: true,
        extra_headers: [
            ("x-codex-secondary-used-percent", "2".to_string()),
            ("x-codex-secondary-window-minutes", "10080".to_string()),
            (
                "x-codex-secondary-reset-at",
                epoch_secs_in(465_379).to_string(),
            ),
        ]
        .map(|(name, value)| (name.to_string(), value))
        .into(),
    });
    let config = codex_config(&mock, vec![codex_account("cx", "at-codex")]);
    let proxy = Proxy::spawn_config(config).await;
    let turn = r#"{"model":"gpt-5.6-sol","messages":[{"role":"user","content":"hi"}]}"#;
    // The quota headers of the answer reached the pool: it is being read.
    let collecting = || proxy.pool.snapshot().accounts[0].seven_day.is_some();
    let doc = hang_up(&proxy, "/v1/messages", turn, collecting).await;
    assert_ended_by_the_client(&doc, "cx", "gpt-5.6-sol");
}

/// An answered request keeps its one row, whatever the client does next.
#[tokio::test]
async fn an_answered_request_is_reported_once() {
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn(&mock.base_url(), vec![oauth_account("a", "at-a")]).await;
    let reply = post_messages(&reqwest::Client::new(), &proxy, TURN).await;
    assert_eq!(reply.status(), 200);
    drop(reply);
    let doc = accounting_doc(&proxy).await;
    let rows = doc["activity"]["completed"].as_array().expect("completed");
    let rows: Vec<_> = rows.iter().filter(|r| r["kind"] == "request").collect();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["status"], 200);
    assert_eq!(in_progress(&doc), 0);
}

/// Every start gets its end, also on an exit that reports nothing itself: no
/// account serves the model's group.
#[tokio::test]
async fn a_request_no_account_can_serve_ends_its_row() {
    let mock = MockUpstream::spawn().await;
    let proxy = Proxy::spawn(&mock.base_url(), vec![oauth_account("a", "at-a")]).await;
    let turn = r#"{"model":"gpt-5.6-sol","messages":[{"role":"user","content":"hi"}]}"#;
    let reply = post_messages(&reqwest::Client::new(), &proxy, turn).await;
    assert_eq!(reply.status(), 404);
    let doc = accounting_doc(&proxy).await;
    assert_eq!(finished_row(&doc)["status"], 404);
    assert_eq!(in_progress(&doc), 0);
}

/// A streamed answer goes on after the handler has returned its headers. The
/// row ends with the stream, and with what the provider metered.
#[tokio::test]
async fn a_streamed_request_ends_with_its_stream() {
    let mock = MockUpstream::spawn().await;
    mock.hold_streams(true);
    mock.push(ScriptedResponse::sse_plain(CODEX_RESPONSES_SSE, 400));
    let config = codex_config(&mock, vec![codex_account("cx", "at-codex")]);
    let proxy = Proxy::spawn_config(config).await;
    let turn =
        r#"{"model":"gpt-5.6-sol","stream":true,"messages":[{"role":"user","content":"hi"}]}"#;
    // The mock holds the rest back, so a proxy that waits for it would hang.
    let limit = Duration::from_secs(20);
    let client = reqwest::Client::new();
    let reply = tokio::time::timeout(limit, post_messages(&client, &proxy, turn)).await;
    let mut reply = reply.expect("the headers arrive before the rest of the stream");
    assert_eq!(reply.status(), 200);
    let first = tokio::time::timeout(limit, reply.chunk()).await;
    let first = first.expect("the first part arrives before the rest of the stream");
    assert!(first.expect("chunk").is_some());
    let doc = dashboard(&proxy).await;
    assert_eq!(in_progress(&doc), 1, "still streaming: {}", doc["activity"]);

    mock.hold_streams(false);
    while reply.chunk().await.expect("chunk").is_some() {}
    let doc = accounting_doc(&proxy).await;
    assert_eq!(in_progress(&doc), 0);
    let rows = doc["activity"]["completed"].as_array().expect("completed");
    let rows: Vec<_> = rows.iter().filter(|r| r["kind"] == "request").collect();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["status"], 200);
    assert_eq!(rows[0]["tokens"]["output"], 11, "{}", rows[0]);
}
