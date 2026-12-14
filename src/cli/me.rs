//! `llmux me` — the key holder's own view (`.prd/28-account-lending-and-key-
//! pools.md` trace T4): the pools the configured key walks on the target
//! daemon, in walk order, with each pool's subscriptions, and which one served
//! the key last. Reads `GET /llmux/me` with the key the CLI already uses for
//! that target — `remote.api_key` in remote mode, `proxy.api_key` locally — so
//! a default (non-admin) issued key is enough.

use std::fmt::Write as _;
use std::time::{Duration, SystemTime};

use super::{resolve_endpoint, CliError, Endpoint};

const PATH: &str = "/llmux/me";

pub async fn run(remote: Option<String>) -> Result<(), CliError> {
    let config = crate::config::load_or_init()?;
    let endpoint = resolve_endpoint(remote.as_deref(), &config)?;
    let doc = fetch(&endpoint).await?;
    print!("{}", render(&doc, SystemTime::now()));
    Ok(())
}

async fn fetch(endpoint: &Endpoint) -> Result<serde_json::Value, CliError> {
    let client = super::daemon_client()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|err| CliError::Message(format!("http client init failed: {err}")))?;
    let mut request = client.get(format!("{}{PATH}", endpoint.base_url));
    if let Some(key) = &endpoint.api_key {
        request = request.header("x-api-key", key);
    }
    let response = request.send().await.map_err(|err| {
        if err.is_connect() || err.is_timeout() {
            CliError::Message(format!(
                "no llmux server at {} — start it with `llmux server` or `llmux run`",
                endpoint.base_url
            ))
        } else {
            CliError::Message(format!("request to {PATH} failed: {err}"))
        }
    })?;
    let status = response.status();
    if status.is_redirection() {
        return Err(CliError::Message(redirected(endpoint, &response)));
    }
    // A body that times out or is cut off is a transport failure, not a
    // malformed answer.
    let body = response.text().await.map_err(|err| {
        CliError::Message(format!(
            "reading the answer to {PATH} from {} failed: {err}",
            endpoint.base_url
        ))
    })?;
    if status.is_success() {
        return serde_json::from_str(&body)
            .ok()
            .filter(is_me_document)
            .ok_or_else(|| {
                CliError::Message(format!(
                    "{PATH} returned {status} but not a `llmux me` answer — is {} a llmux daemon?",
                    endpoint.base_url
                ))
            });
    }
    let detail = serde_json::from_str::<serde_json::Value>(&body)
        .ok()
        .and_then(|doc| {
            doc.pointer("/error/message")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or(body);
    Err(CliError::Message(refusal(
        status.as_u16(),
        &clean(&detail),
        endpoint.api_key.is_some(),
        endpoint.remote,
    )))
}

/// The shape every `GET /llmux/me` answer has: the key's id and the order.
fn is_me_document(doc: &serde_json::Value) -> bool {
    doc["key"]["id"].is_string() && doc["order"].is_array()
}

/// The error for a 3xx: it is not followed (the key would go with it), and
/// the host it names is shown so a misconfigured or hijacked address shows.
fn redirected(endpoint: &Endpoint, response: &reqwest::Response) -> String {
    let target = response
        .headers()
        .get(http::header::LOCATION)
        .and_then(|location| location.to_str().ok())
        .and_then(|location| {
            reqwest::Url::parse(&endpoint.base_url)
                .ok()?
                .join(location)
                .ok()
        })
        .and_then(|url| {
            let host = url.host_str()?.to_string();
            Some(match url.port_or_known_default() {
                Some(port) => format!("{host}:{port}"),
                None => host,
            })
        })
        .unwrap_or_else(|| "an unnamed location".to_string());
    format!(
        "{PATH} at {} answered {} with a redirect to {} — not followed, so the key was not \
         sent there; check the daemon address",
        endpoint.base_url,
        response.status(),
        clean(&target)
    )
}

/// The error line for a refused `GET /llmux/me`: the daemon's own message,
/// then what to do about it.
fn refusal(status: u16, detail: &str, has_key: bool, remote: bool) -> String {
    let setting = if remote {
        "remote.api_key"
    } else {
        "proxy.api_key"
    };
    let hint = match status {
        // A daemon from before `/llmux/me` answers a non-admin key with its
        // generic control-plane refusal.
        403 if detail.contains("admin credential required") => {
            " — this daemon predates `llmux me`; update it".to_string()
        }
        403 | 401 if !has_key => {
            format!(" — no key is configured: set {setting} in llmux.json")
        }
        403 => format!(" — the daemon does not know this key; check {setting} in llmux.json"),
        // Unknown from another machine, or revoked / suspended / rotated
        // out: the daemon's message says which.
        401 => format!(" — check {setting} in llmux.json"),
        404 | 405 => " — this daemon predates `llmux me`; update it".to_string(),
        _ => String::new(),
    };
    format!("{PATH} returned {status}: {detail}{hint}")
}

/// The human-readable view (pure over the document and an explicit `now`):
/// the key, each pool in walk order with its subscriptions — `►` on the one
/// its lane is using, then label, state, plan, weekly use, time to reset and
/// the loan's end — and the last-served line.
pub(super) fn render(doc: &serde_json::Value, now: SystemTime) -> String {
    let mut out = String::new();
    let name = text(&doc["key"]["name"]).unwrap_or_else(|| "?".into());
    let id = text(&doc["key"]["id"]).unwrap_or_else(|| "?".into());
    // Writing to a String cannot fail.
    if name == id {
        let _ = writeln!(out, "key: {name}");
    } else {
        let _ = writeln!(out, "key: {name} ({id})");
    }
    let empty = Vec::new();
    let order = doc["order"].as_array().unwrap_or(&empty);
    let _ = writeln!(out, "pools, in the order your requests try them:");
    let members: Vec<&serde_json::Value> = order
        .iter()
        .filter_map(|pool| pool["members"].as_array())
        .flatten()
        .collect();
    let width = |field: &str| {
        members
            .iter()
            .map(|member| text(&member[field]).map_or(1, |text| text.chars().count()))
            .max()
            .unwrap_or(0)
    };
    let (label_w, state_w) = (width("label"), width("state"));
    for (i, pool) in order.iter().enumerate() {
        let label = text(&pool["label"]).unwrap_or_else(|| "?".into());
        let mode = text(&pool["mode"]).unwrap_or_else(|| "?".into());
        let _ = writeln!(out, "  {}. {label}  (mode: {mode})", i + 1);
        let rows = pool["members"].as_array().unwrap_or(&empty);
        if rows.is_empty() {
            let _ = writeln!(out, "       no subscriptions");
        }
        for member in rows {
            let marker = if member["current"].as_bool() == Some(true) {
                "►"
            } else {
                " "
            };
            let label = text(&member["label"]).unwrap_or_else(|| "?".into());
            let state = text(&member["state"]).unwrap_or_else(|| "?".into());
            let mut line = format!("     {marker} {label:<label_w$}  {state:<state_w$}");
            for part in [
                text(&member["plan"]),
                used(member),
                reset_in(member, now),
                until(member),
            ]
            .into_iter()
            .flatten()
            {
                line.push_str("  ");
                line.push_str(&part);
            }
            let _ = writeln!(out, "{}", line.trim_end());
        }
    }
    let _ = writeln!(out, "{}", last_served(&doc["last_served"]));
    out
}

/// `used 42%` (weekly); `None` without a reading.
fn used(member: &serde_json::Value) -> Option<String> {
    let used = member["used"].as_f64()?;
    Some(format!("used {}%", (used.clamp(0.0, 1.0) * 100.0).round()))
}

/// `reset in 2d3h`; `None` without a reset time ahead.
fn reset_in(member: &serde_json::Value, now: SystemTime) -> Option<String> {
    let at = SystemTime::UNIX_EPOCH + Duration::from_secs(member["resets_at"].as_u64()?);
    let left = at.duration_since(now).ok()?;
    Some(format!(
        "reset in {}",
        crate::scheduler::select::compact_duration(left)
    ))
}

/// `until 12/11 09:00` (local time) while lent with an end time.
fn until(member: &serde_json::Value) -> Option<String> {
    Some(format!("until {}", local_time(member["until"].as_u64()?)))
}

/// `12/14 10:03` in local time, from epoch seconds.
fn local_time(secs: u64) -> String {
    let at = SystemTime::UNIX_EPOCH + Duration::from_secs(secs);
    crate::tui::format::month_day_hm(at, crate::tui::format::local_offset_secs(at))
}

/// `last served: 12/14 10:03 · claude · Z · claude #1`.
fn last_served(served: &serde_json::Value) -> String {
    let what = match served["at"].as_u64() {
        None => "nothing since the daemon started".to_string(),
        Some(at) => {
            let mut parts = vec![local_time(at)];
            parts.extend(text(&served["group"]));
            match text(&served["pool_label"]) {
                // No pool label: served from a pool the key no longer walks,
                // which the daemon does not describe any more.
                None => parts.push("a pool your key no longer walks".to_string()),
                Some(pool) => {
                    parts.push(pool);
                    parts.push(
                        text(&served["member"])
                            .unwrap_or_else(|| "a subscription no longer in that pool".into()),
                    );
                }
            }
            parts.join(" · ")
        }
    };
    format!("last served: {what}")
}

/// A daemon-provided string, ready to print ([`clean`]).
fn text(value: &serde_json::Value) -> Option<String> {
    value.as_str().map(clean)
}

/// `text` with every control character escaped (`\u{1b}`), so a string the
/// daemon sends — a pool or key named by the operator, an error message —
/// cannot drive the terminal (no escape or OSC sequences reach it).
fn clean(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_control() {
                c.escape_unicode().to_string()
            } else {
                c.to_string()
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use super::*;
    use crate::cli::{Cli, Command};
    use clap::Parser as _;

    #[test]
    fn me_parses_with_and_without_remote() {
        assert!(matches!(
            Cli::try_parse_from(["llmux", "me"]).expect("parse").command,
            Command::Me
        ));
        let cli = Cli::try_parse_from(["llmux", "--remote", "llmux-host", "me"]).expect("parse");
        assert_eq!(cli.remote.as_deref(), Some("llmux-host"));
        assert!(matches!(cli.command, Command::Me));
    }

    /// The key, each pool in walk order with its members aligned (`►` on the
    /// current one, state, used, time to reset, loan end), an empty pool, and
    /// the last-served line.
    #[test]
    fn render_lists_pools_in_order_with_members_and_last_served() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let secs = |offset: u64| 1_800_000_000 + offset;
        let doc = serde_json::json!({
            "key": {"id": "k-1a2b3c4d", "name": "Z"},
            "order": [
                {"pool": "key:k-1a2b3c4d", "label": "Z", "mode": "default", "members": [
                    {"label": "claude #1", "group": "claude", "plan": "max20", "used": 0.42,
                     "resets_at": secs(2 * 86_400 + 3 * 3_600), "state": "active", "current": true,
                     "until": secs(3_600)},
                    {"label": "claude #2", "group": "claude", "plan": null, "used": null,
                     "resets_at": null, "state": "login failed", "current": false, "until": null},
                ]},
                {"pool": "lent", "label": "lent", "mode": "round-robin", "members": []},
                {"pool": "shared", "label": "global", "mode": "default", "members": [
                    {"label": "codex #1", "group": "codex", "plan": "pro", "used": 0.0,
                     "resets_at": secs(600), "state": "ready", "current": false, "until": null},
                ]},
            ],
            "last_served": {"at": secs(0), "group": "claude", "pool_label": "Z", "member": "claude #1"},
        });
        let out = render(&doc, now);
        let lines: Vec<&str> = out.lines().collect();
        let until = local_time(secs(3_600));
        let served = local_time(secs(0));
        assert_eq!(
            lines,
            [
                "key: Z (k-1a2b3c4d)",
                "pools, in the order your requests try them:",
                "  1. Z  (mode: default)",
                &format!(
                    "     ► claude #1  active        max20  used 42%  reset in 2d3h  until {until}"
                ),
                "       claude #2  login failed",
                "  2. lent  (mode: round-robin)",
                "       no subscriptions",
                "  3. global  (mode: default)",
                "       codex #1   ready         pro  used 0%  reset in 10m00s",
                &format!("last served: {served} · claude · Z · claude #1"),
            ],
            "{out}"
        );
    }

    /// The legacy key prints its name once; no request yet, or a member that
    /// left its pool, says so in words.
    #[test]
    fn render_without_last_served_and_for_the_legacy_key() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let mut doc = serde_json::json!({
            "key": {"id": "legacy", "name": "legacy"},
            "order": [{"pool": "shared", "label": "global", "mode": "default", "members": []}],
            "last_served": null,
        });
        let out = render(&doc, now);
        assert!(out.starts_with("key: legacy\n"), "{out}");
        assert!(
            out.ends_with("last served: nothing since the daemon started\n"),
            "{out}"
        );
        doc["last_served"] = serde_json::json!({
            "at": 1_800_000_000u64, "group": "claude", "pool_label": "global", "member": null,
        });
        let out = render(&doc, now);
        assert!(
            out.trim_end()
                .ends_with("global · a subscription no longer in that pool"),
            "{out}"
        );
        doc["last_served"] = serde_json::json!({
            "at": 1_800_000_000u64, "group": "claude", "pool_label": null, "member": null,
        });
        let out = render(&doc, now);
        assert!(
            out.trim_end()
                .ends_with("· claude · a pool your key no longer walks"),
            "{out}"
        );
    }

    /// A minimal valid `GET /llmux/me` answer.
    const ME_DOC: &str = r#"{"key":{"id":"k-1","name":"z"},"order":[],"last_served":null}"#;

    /// A loopback HTTP stub: every connection gets `answer` (raw bytes) and
    /// is counted. Returns an endpoint that presents a key, and the count.
    async fn stub(answer: String) -> (Endpoint, Arc<AtomicUsize>) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let hits = Arc::new(AtomicUsize::new(0));
        let counted = hits.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                counted.fetch_add(1, Ordering::SeqCst);
                let answer = answer.clone();
                tokio::spawn(async move {
                    let mut request = [0u8; 4096];
                    let _ = socket.read(&mut request).await;
                    let _ = socket.write_all(answer.as_bytes()).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        let endpoint = Endpoint {
            base_url: format!("http://127.0.0.1:{port}"),
            api_key: Some("lmk-test-secret".into()),
            remote: true,
            host: "127.0.0.1".into(),
            port,
        };
        (endpoint, hits)
    }

    /// A whole HTTP/1.1 answer; each header line ends in `\r\n`.
    fn http(status: &str, headers: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n{headers}\r\n{body}",
            body.len()
        )
    }

    fn message(err: CliError) -> String {
        match err {
            CliError::Message(message) => message,
            other => panic!("expected a message, got {other:?}"),
        }
    }

    /// Review P1-a: a 3xx is never followed, so the key never reaches the
    /// host it names; the error names that host. The same holds for the
    /// shared client of `llmux key` / `llmux pool`.
    #[tokio::test]
    async fn a_redirect_is_not_followed_and_the_key_is_not_sent_on() {
        let json = "Content-Type: application/json\r\n";
        let (elsewhere, reached) = stub(http("200 OK", json, ME_DOC)).await;
        let location = format!("Location: {}/llmux/me\r\n", elsewhere.base_url);
        let (daemon, _) = stub(http("302 Found", &location, "")).await;
        let refused = message(fetch(&daemon).await.expect_err("a redirect is refused"));
        let host = format!("127.0.0.1:{}", elsewhere.port);
        assert!(refused.contains(&host), "{refused}");
        assert_eq!(
            reached.load(Ordering::SeqCst),
            0,
            "the other origin got nothing"
        );
        assert!(super::super::keys::get(&daemon, "/llmux/keys")
            .await
            .is_err());
        assert_eq!(reached.load(Ordering::SeqCst), 0, "nor from `llmux key`");
    }

    /// Review P2-b: an answer cut off mid-body is a transport failure, not
    /// malformed JSON.
    #[tokio::test]
    async fn an_answer_cut_short_is_a_transport_error() {
        let (daemon, _) = stub(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 500\r\n\
             Connection: close\r\n\r\n{\"key\":"
                .to_string(),
        )
        .await;
        let failed = message(fetch(&daemon).await.expect_err("cut short"));
        assert!(failed.contains("reading the answer"), "{failed}");
        assert!(!failed.contains("unparseable"), "{failed}");
    }

    /// Review P2-c: a 200 that is not a `/llmux/me` document fails instead
    /// of printing an empty view.
    #[tokio::test]
    async fn a_200_that_is_not_a_me_document_fails() {
        for body in [
            r#"{"type":"error","error":{"message":"nope"}}"#,
            "[]",
            r#"{"key":{"name":"z"},"order":[]}"#,
            r#"{"key":{"id":"k-1","name":"z"}}"#,
        ] {
            let (daemon, _) = stub(http("200 OK", "", body)).await;
            let failed = message(fetch(&daemon).await.expect_err(body));
            assert!(
                failed.contains("not a `llmux me` answer"),
                "{body}: {failed}"
            );
        }
        let (daemon, _) = stub(http("200 OK", "", ME_DOC)).await;
        assert_eq!(fetch(&daemon).await.expect("valid")["key"]["id"], "k-1");
    }

    /// Each refusal, read from a real HTTP answer, names what to fix: no key,
    /// an unknown key, a dead key, or a daemon from before `/llmux/me`.
    #[tokio::test]
    async fn refusals_say_what_to_fix() {
        let error = |text: &str| {
            format!(
                r#"{{"type":"error","error":{{"type":"authentication_error","message":"{text}"}}}}"#
            )
        };
        let cases = [
            (
                "403 Forbidden",
                error("GET /llmux/me describes a client key"),
                false,
                "no key is configured: set remote.api_key",
            ),
            (
                "403 Forbidden",
                error("GET /llmux/me describes a client key"),
                true,
                "the daemon does not know this key; check remote.api_key",
            ),
            (
                "403 Forbidden",
                error("admin credential required for llmux control endpoints"),
                true,
                "predates `llmux me`",
            ),
            (
                "401 Unauthorized",
                error("Invalid proxy API key"),
                false,
                "no key is configured: set remote.api_key",
            ),
            (
                "404 Not Found",
                "not found".to_string(),
                true,
                "predates `llmux me`",
            ),
        ];
        for (status, body, keyed, expected) in cases {
            let (mut daemon, _) = stub(http(status, "", &body)).await;
            if !keyed {
                daemon.api_key = None;
            }
            let refused = message(fetch(&daemon).await.expect_err(status));
            assert!(refused.contains(expected), "{status}: {refused}");
        }
        let (daemon, _) = stub(http("401 Unauthorized", "", &error("client key revoked"))).await;
        assert_eq!(
            message(fetch(&daemon).await.expect_err("401")),
            "/llmux/me returned 401: client key revoked — check remote.api_key in llmux.json"
        );
    }

    /// Review P2-d: operator-named strings are printed with their control
    /// characters escaped, so a pool name cannot drive the terminal.
    #[test]
    fn render_escapes_control_characters() {
        let hostile = "lent\u{1b}]52;c;aGk=\u{7}";
        let doc = serde_json::json!({
            "key": {"id": "k-1", "name": hostile},
            "order": [{"pool": "lent", "label": hostile, "mode": hostile, "members": [
                {"label": hostile, "group": "claude", "plan": hostile, "used": null,
                 "resets_at": null, "state": hostile, "current": false, "until": null},
            ]}],
            "last_served": {"at": 1_800_000_000u64, "group": hostile, "pool_label": hostile, "member": hostile},
        });
        let out = render(
            &doc,
            SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000),
        );
        assert!(!out.chars().any(|c| c.is_control() && c != '\n'), "{out:?}");
        assert!(out.contains(r"lent\u{1b}]52;c;aGk=\u{7}"), "{out}");
    }
}
