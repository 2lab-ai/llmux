//! `llmux me` — the key holder's own view (`.prd/28-account-lending-and-key-
//! pools.md` trace T4): the pools the configured key walks on the target
//! daemon, in walk order, with each pool's subscriptions, and which one served
//! the key last. Reads `GET /llmux/me` with the key the CLI already uses for
//! that target — `remote.api_key` in remote mode, `proxy.api_key` locally — so
//! a default (non-admin) issued key is enough.

use std::fmt::Write as _;
use std::time::{Duration, SystemTime};

use super::{resolve_endpoint, CliError, Endpoint, MeArgs};

const PATH: &str = "/llmux/me";

pub async fn run(_args: MeArgs, remote: Option<String>) -> Result<(), CliError> {
    let config = crate::config::load_or_init()?;
    let endpoint = resolve_endpoint(remote.as_deref(), &config)?;
    let doc = fetch(&endpoint).await?;
    print!("{}", render(&doc, SystemTime::now()));
    Ok(())
}

async fn fetch(endpoint: &Endpoint) -> Result<serde_json::Value, CliError> {
    let client = reqwest::Client::builder()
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
    let status = response.status().as_u16();
    let body = response.text().await.unwrap_or_default();
    if (200..300).contains(&status) {
        return serde_json::from_str(&body)
            .map_err(|err| CliError::Message(format!("{PATH} returned unparseable JSON: {err}")));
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
        status,
        &detail,
        endpoint.api_key.is_some(),
        endpoint.remote,
    )))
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
    let name = doc["key"]["name"].as_str().unwrap_or("?");
    let id = doc["key"]["id"].as_str().unwrap_or("?");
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
            .map(|member| member[field].as_str().unwrap_or("?").chars().count())
            .max()
            .unwrap_or(0)
    };
    let (label_w, state_w) = (width("label"), width("state"));
    for (i, pool) in order.iter().enumerate() {
        let label = pool["label"].as_str().unwrap_or("?");
        let mode = pool["mode"].as_str().unwrap_or("?");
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
            let label = member["label"].as_str().unwrap_or("?");
            let state = member["state"].as_str().unwrap_or("?");
            let mut line = format!("     {marker} {label:<label_w$}  {state:<state_w$}");
            let plan = member["plan"].as_str().map(str::to_string);
            for part in [plan, used(member), reset_in(member, now), until(member)]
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
    let Some(at) = served["at"].as_u64() else {
        return "last served: nothing since the daemon started".to_string();
    };
    let mut parts = vec![local_time(at)];
    if let Some(group) = served["group"].as_str() {
        parts.push(group.to_string());
    }
    // No pool label: served from a pool the key no longer walks, which the
    // daemon does not describe any more.
    let Some(pool) = served["pool_label"].as_str() else {
        parts.push("a pool your key no longer walks".to_string());
        return format!("last served: {}", parts.join(" · "));
    };
    parts.push(pool.to_string());
    parts.push(
        served["member"]
            .as_str()
            .unwrap_or("a subscription no longer in that pool")
            .to_string(),
    );
    format!("last served: {}", parts.join(" · "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{Cli, Command};
    use clap::Parser as _;

    #[test]
    fn me_parses_with_and_without_remote() {
        assert!(matches!(
            Cli::try_parse_from(["llmux", "me"]).expect("parse").command,
            Command::Me(_)
        ));
        let cli = Cli::try_parse_from(["llmux", "--remote", "llmux-host", "me"]).expect("parse");
        assert_eq!(cli.remote.as_deref(), Some("llmux-host"));
        assert!(matches!(cli.command, Command::Me(_)));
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

    /// Each refusal names what to fix: no key, an unknown key, a dead key, or
    /// a daemon from before `/llmux/me`.
    #[test]
    fn refusals_say_what_to_fix() {
        let keyless = refusal(403, "GET /llmux/me describes a client key", false, false);
        assert!(keyless.contains("set proxy.api_key"), "{keyless}");
        let unknown = refusal(403, "GET /llmux/me describes a client key", true, true);
        assert!(unknown.contains("check remote.api_key"), "{unknown}");
        let old = refusal(
            403,
            "admin credential required for llmux control endpoints",
            true,
            true,
        );
        assert!(old.contains("predates `llmux me`"), "{old}");
        // A 401 keeps the daemon's own cause and points at the setting; with
        // no key at all (a remote daemon refuses keyless) it says to set one.
        let dead = refusal(401, "client key revoked", true, true);
        assert_eq!(
            dead,
            "/llmux/me returned 401: client key revoked — check remote.api_key in llmux.json"
        );
        let remote_keyless = refusal(401, "Invalid proxy API key", false, true);
        assert!(
            remote_keyless.contains("no key is configured: set remote.api_key"),
            "{remote_keyless}"
        );
        assert!(refusal(404, "not found", true, false).contains("predates"));
    }
}
