//! `llmux status` — herdr-style client/server/update sections from a
//! running server; `--json` emits the raw status document.
//!
//! Exit codes: 0 = server running, 1 = server not running (or any error).

use std::fmt::Write as _;
use std::time::{Duration, SystemTime};

use super::daemon::{self, ServerProbe};
use super::{resolve_endpoint, CliError, StatusArgs};

/// Probe the configured port (shared with `llmux run`'s auto-start —
/// see `cli::daemon`) and render the herdr-style sections. A server that is
/// not running prints the client section + `status: not running` and exits 1.
pub async fn run(args: StatusArgs, remote: Option<String>) -> Result<(), CliError> {
    let config = crate::config::load_or_init()?;
    let endpoint = resolve_endpoint(remote.as_deref(), &config)?;
    let port = endpoint.port;
    let client_version = crate::build_info::version_string();

    match daemon::probe_server(&endpoint.base_url, endpoint.api_key.as_deref()).await? {
        ServerProbe::Running { status } => {
            if args.json {
                println!("{status:#}");
            } else {
                print!(
                    "{}",
                    render(&client_version, Some(&status), port, SystemTime::now())
                );
            }
            Ok(())
        }
        ServerProbe::NotRunning => {
            if args.json {
                println!(
                    "{:#}",
                    serde_json::json!({ "server": "not running", "port": port })
                );
            } else {
                print!("{}", render(&client_version, None, port, SystemTime::now()));
            }
            std::process::exit(1);
        }
        ServerProbe::Unauthorized => Err(CliError::Message(format!(
            "llmux on port {port} rejected the api key (401) — check `remote.api_key` \
             (remote) or `proxy.api_key` (local) in the config"
        ))),
        ServerProbe::Foreign { detail } => Err(CliError::Message(format!(
            "port {port} answers but is not llmux: {detail}"
        ))),
    }
}

/// Render the human-readable sections (pure over the status document and an
/// explicit `now`, so the layout is unit-testable). `server: None` = not
/// running.
fn render(
    client_version: &str,
    server: Option<&serde_json::Value>,
    port: u16,
    now: SystemTime,
) -> String {
    let mut out = String::new();
    // Writing to a String cannot fail.
    let _ = writeln!(out, "client:");
    let _ = writeln!(out, "  version: {}", display_version(client_version));
    let _ = writeln!(out);
    let _ = writeln!(out, "server:");
    let Some(doc) = server else {
        let _ = writeln!(out, "  status: not running");
        let _ = writeln!(out, "  port: {port}");
        return out;
    };
    let _ = writeln!(out, "  status: running");
    let server_version = doc["version"].as_str().unwrap_or("unknown");
    let _ = writeln!(out, "  version: {}", display_version(server_version));
    let _ = writeln!(
        out,
        "  port: {}",
        doc["port"].as_u64().unwrap_or(u64::from(port))
    );
    if let Some(uptime) = doc["uptime_secs"].as_u64() {
        let _ = writeln!(out, "  uptime: {}", format_uptime(uptime));
    }
    if let Some(pid) = doc["pid"].as_u64() {
        let _ = writeln!(out, "  pid: {pid}");
    }
    let _ = writeln!(out, "  accounts: {}", accounts_summary(doc));
    for line in account_lines(doc, now) {
        let _ = writeln!(out, "{line}");
    }
    for line in action_lines(doc, now) {
        let _ = writeln!(out, "{line}");
    }
    let _ = writeln!(
        out,
        "  current: {}",
        doc["current"].as_str().unwrap_or("(none)")
    );
    let _ = writeln!(out);
    let _ = writeln!(out, "update:");
    if server_version == client_version {
        let _ = writeln!(out, "  client/server match: yes");
    } else {
        let _ = writeln!(
            out,
            "  client/server match: no (client {} vs server {} — restart server to apply)",
            display_version(client_version),
            display_version(server_version)
        );
    }
    out
}

/// `version_string` is "llmux X (channel id)" — drop the binary name
/// for display (the surrounding text already says whose version it is).
/// Shared with `update` so every version line strips the same way: `status`
/// prints the client/server pair, `update` the installed/server pair.
pub(super) fn display_version(version: &str) -> &str {
    version.strip_prefix("llmux ").unwrap_or(version)
}

/// "3 (2 ready, 1 cooldown)" — ready = active/ok; cooldown and auth-failed
/// shown only when non-zero.
fn accounts_summary(doc: &serde_json::Value) -> String {
    let accounts = doc["accounts"].as_array().cloned().unwrap_or_default();
    let mut ready = 0usize;
    let mut cooldown = 0usize;
    let mut auth_failed = 0usize;
    for account in &accounts {
        match account["status"].as_str() {
            Some("active") | Some("ok") => ready += 1,
            Some("cooldown") => cooldown += 1,
            Some("auth_failed") => auth_failed += 1,
            _ => {}
        }
    }
    let mut parts = vec![format!("{ready} ready")];
    if cooldown > 0 {
        parts.push(format!("{cooldown} cooldown"));
    }
    if auth_failed > 0 {
        parts.push(format!("{auth_failed} auth-failed"));
    }
    format!("{} ({})", accounts.len(), parts.join(", "))
}

/// One indented line per account, in the server's selection order (B1: the
/// array already arrives ordered current → eligible by rank → ineligible,
/// with each non-global pool's members in a block after — `.prd/28`).
/// Shows the order number, the state — the concrete `blocked` reason when
/// the server sent one, the plain status otherwise — and the token summary
/// ("tok 6h52m ↻3m": expiry countdown + refreshed-ago) when the server
/// reports a token expiry.
fn account_lines(doc: &serde_json::Value, now: SystemTime) -> Vec<String> {
    let accounts = doc["accounts"].as_array().cloned().unwrap_or_default();
    let width = accounts
        .iter()
        .filter_map(|a| a["name"].as_str().map(str::len))
        .max()
        .unwrap_or(0);
    accounts
        .iter()
        .enumerate()
        .map(|(idx, account)| {
            let order = account["order"].as_u64().unwrap_or(idx as u64 + 1);
            let name = account["name"].as_str().unwrap_or("?");
            let state = match account["blocked"].as_str() {
                Some(blocked) => blocked,
                None => match account["status"].as_str() {
                    Some("active") => "active",
                    Some("ok") => "ready",
                    Some(other) => other,
                    None => "?",
                },
            };
            let pool = pool_summary(account)
                .map(|p| format!("  {p}"))
                .unwrap_or_default();
            let quota = quota_summary(account)
                .map(|q| format!("  {q}"))
                .unwrap_or_default();
            let token = token_summary(account, now)
                .map(|t| format!("  {t}"))
                .unwrap_or_default();
            format!("    {order}. {name:<width$}  {state}{pool}{quota}{token}")
        })
        .collect()
}

/// The `needs action:` block: every auth-failed account grouped by its
/// classified cause, each group with the why and the fix, so the operator
/// reads what to do without opening the daemon log. Empty (no block) when
/// nothing is benched. An auth-failed account without an `auth_failure`
/// object (an older daemon, an unclassified path) still gets a group — the
/// count must never hide an account — but no guessed cause.
fn action_lines(doc: &serde_json::Value, now: SystemTime) -> Vec<String> {
    struct Group {
        label: String,
        why: String,
        fix: String,
        members: Vec<String>,
    }
    let accounts = doc["accounts"].as_array().into_iter().flatten();
    let mut groups: Vec<Group> = Vec::new();
    for account in accounts.filter(|a| a["status"].as_str() == Some("auth_failed")) {
        let name = account["name"].as_str().unwrap_or("?");
        let failure = &account["auth_failure"];
        let (label, why, fix) = match failure["label"].as_str() {
            Some(label) => (
                label.to_string(),
                failure["why"].as_str().unwrap_or_default().to_string(),
                failure["fix"].as_str().unwrap_or_default().to_string(),
            ),
            // No recorded cause: name the login command only when the
            // document says which kind of credential this is — an unknown
            // failure must not imply a Claude login.
            None => (
                "auth failed".to_string(),
                "no cause recorded (older daemon or unclassified failure)".to_string(),
                match account["type"].as_str() {
                    Some(kind) => format!(
                        "check the daemon log, then sign in again on the daemon's host: `{}`",
                        crate::auth_cause::login_command(kind)
                    ),
                    None => {
                        "check the daemon log, then sign in again on the daemon's host".to_string()
                    }
                },
            ),
        };
        let since = failure["since_ms"]
            .as_u64()
            .map(|ms| SystemTime::UNIX_EPOCH + Duration::from_millis(ms))
            .and_then(|at| now.duration_since(at).ok())
            .map(|age| {
                format!(
                    "  since {} ago",
                    crate::scheduler::select::compact_duration(age)
                )
            })
            .unwrap_or_default();
        let member = format!("{name}{since}");
        match groups.iter_mut().find(|g| g.label == label && g.fix == fix) {
            Some(group) => group.members.push(member),
            None => groups.push(Group {
                label,
                why,
                fix,
                members: vec![member],
            }),
        }
    }
    // Healthy accounts whose login ends within the warning window: a
    // refresh cannot extend a sign-in, so the fix is a new one before then.
    let warn = crate::scheduler::select::LOGIN_EXPIRY_WARN;
    let mut expiring: Vec<(Duration, String, String)> = doc["accounts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|a| a["status"].as_str() != Some("auth_failed"))
        .filter_map(|a| {
            let ends =
                SystemTime::UNIX_EPOCH + Duration::from_millis(a["login_expires_at_ms"].as_u64()?);
            let left = ends.duration_since(now).unwrap_or(Duration::ZERO);
            (left <= warn).then(|| {
                let kind = a["type"].as_str().unwrap_or("oauth");
                (
                    left,
                    a["name"].as_str().unwrap_or("?").to_string(),
                    crate::auth_cause::login_command(kind).to_string(),
                )
            })
        })
        .collect();
    expiring.sort();
    for (left, name, login) in expiring {
        let fix = format!("sign in again on the daemon's host before then: `{login}`");
        let member = format!(
            "{name}  ends in {}",
            crate::scheduler::select::compact_duration(left)
        );
        let label = "login expiring".to_string();
        match groups.iter_mut().find(|g| g.label == label && g.fix == fix) {
            Some(group) => group.members.push(member),
            None => groups.push(Group {
                label,
                why: format!(
                    "the sign-in ends within {} days and a refresh cannot extend it",
                    warn.as_secs() / 86_400
                ),
                fix,
                members: vec![member],
            }),
        }
    }
    if groups.is_empty() {
        return Vec::new();
    }
    let mut lines = vec!["  needs action:".to_string()];
    for group in groups {
        lines.push(format!(
            "    {} ×{} — {}",
            group.label,
            group.members.len(),
            group.why
        ));
        lines.extend(group.members.iter().map(|m| format!("      {m}")));
        lines.push(format!("      fix: {}", group.fix));
    }
    lines
}

/// "pool global", "pool Z until 12/11 09:00" — the pool the subscription
/// serves (`.prd/28`): the daemon's `pool_label` (`global`, the key's name or
/// the pool's name) and, while lent with an end time, when the loan ends in
/// local month-day time. `None` from a daemon that reports no pools.
fn pool_summary(account: &serde_json::Value) -> Option<String> {
    let label = account["pool_label"].as_str().filter(|l| !l.is_empty())?;
    Some(match account["pool_until"].as_u64() {
        Some(secs) => {
            let at = SystemTime::UNIX_EPOCH + Duration::from_secs(secs);
            let offset = crate::tui::format::local_offset_secs(at);
            format!(
                "pool {label} until {}",
                crate::tui::format::month_day_hm(at, offset)
            )
        }
        None => format!("pool {label}"),
    })
}

/// "max20 personal · 7d 66% left" — the account's subscription plan and
/// whether it is a personal subscription or a team seat (`.prd/25`, amended
/// 2026-11-16), beside its remaining weekly quota. Either half alone when only
/// one is known; `None` when neither is (older daemons, api-key accounts).
fn quota_summary(account: &serde_json::Value) -> Option<String> {
    let label = account["plan"].as_str().filter(|p| !p.is_empty());
    let kind = account["account_type"].as_str().filter(|k| !k.is_empty());
    let plan = crate::auth::plan::plan_summary(label, kind);
    let left = account["seven_day"]["utilization"].as_f64().map(|used| {
        format!(
            "7d {}% left",
            ((1.0 - used.clamp(0.0, 1.0)) * 100.0).round()
        )
    });
    match (plan, left) {
        (Some(plan), Some(left)) => Some(format!("{plan} · {left}")),
        (Some(plan), None) => Some(plan),
        (None, Some(left)) => Some(left),
        (None, None) => None,
    }
}

/// "tok 6h52m ↻3m" — expiry countdown plus refreshed-ago marker, mirroring
/// the dashboard's token column. `None` when the server reports no token
/// expiry (apikey accounts, pre-upgrade servers). "tok expired" past expiry;
/// the ↻ marker is omitted when the token was never refreshed.
fn token_summary(account: &serde_json::Value, now: SystemTime) -> Option<String> {
    let expires_ms = account["token_expires_at_ms"].as_u64()?;
    let expires_at = SystemTime::UNIX_EPOCH + Duration::from_millis(expires_ms);
    let expiry = match expires_at.duration_since(now) {
        Ok(left) => crate::scheduler::select::compact_duration(left),
        Err(_) => "expired".to_string(),
    };
    let mut out =
        match crate::tui::format::refreshed_marker(account["last_refresh_ms"].as_u64(), now) {
            Some(marker) => format!("tok {expiry} {marker}"),
            None => format!("tok {expiry}"),
        };
    // The login's own end, which no refresh moves: "login 12d", "login ended".
    if let Some(ends_ms) = account["login_expires_at_ms"].as_u64() {
        let ends = SystemTime::UNIX_EPOCH + Duration::from_millis(ends_ms);
        match ends.duration_since(now) {
            Ok(left) => {
                out.push_str(" · login ");
                out.push_str(&crate::scheduler::select::compact_duration(left));
            }
            Err(_) => out.push_str(" · login ended"),
        }
    }
    Some(out)
}

/// "2h 13m" style uptime.
fn format_uptime(secs: u64) -> String {
    if secs >= 86_400 {
        format!("{}d {}h", secs / 86_400, (secs % 86_400) / 3600)
    } else if secs >= 3600 {
        format!("{}h {}m", secs / 3600, (secs % 3600) / 60)
    } else if secs >= 60 {
        format!("{}m {}s", secs / 60, secs % 60)
    } else {
        format!("{secs}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_lines_show_actual_auth_failure_status() {
        let doc = serde_json::json!({"accounts":[
            {"name":"a", "status":"auth_failed", "blocked":"! 404 auth X"},
            {"name":"b", "status":"auth_failed", "blocked":"! 503 auth X"},
            {"name":"c", "status":"ok", "blocked":"paused"},
            {"name":"d", "status":"auth_failed", "blocked":"paused + 503 auth X"}
        ]});
        let lines = account_lines(&doc, SystemTime::now());
        assert!(lines[0].contains("! 404 auth X"));
        assert!(lines[1].contains("! 503 auth X"));
        assert!(lines[2].contains("paused"));
        assert!(lines[3].contains("paused + 503 auth X"));
    }

    /// What the operator saw on 2026-11-13: four `! 400 auth X` rows and no
    /// way to tell why without the daemon log. The block now groups them by
    /// cause with the why and the fix, and still counts an account whose
    /// daemon recorded no cause.
    #[test]
    fn needs_action_block_groups_auth_failures_by_cause() {
        let expired = serde_json::json!({
            "cause": "login_expired", "label": "login expired",
            "why": "the provider ended this login",
            "fix": "sign in again on the daemon's host: `llmux login`",
            "needs_relogin": true,
            "since_ms": 1_781_308_800_000u64 - 3 * 86_400_000,
        });
        let doc = serde_json::json!({"accounts":[
            {"name":"ok@x", "status":"active", "blocked":null},
            {"name":"a@x", "status":"auth_failed", "blocked":"! 400 login expired", "auth_failure": expired},
            {"name":"b@x", "status":"auth_failed", "blocked":"! 400 login expired", "auth_failure": expired},
            {"name":"c@x", "status":"auth_failed", "blocked":"! 401 auth X", "auth_failure": null},
            {"name":"codex:d@x", "type":"codex", "status":"auth_failed", "blocked":"! 401 auth X"},
        ]});
        let lines = action_lines(&doc, test_now());
        assert_eq!(
            lines,
            vec![
                "  needs action:",
                "    login expired ×2 — the provider ended this login",
                "      a@x  since 3d0h ago",
                "      b@x  since 3d0h ago",
                "      fix: sign in again on the daemon's host: `llmux login`",
                "    auth failed ×1 — no cause recorded (older daemon or unclassified failure)",
                "      c@x",
                "      fix: check the daemon log, then sign in again on the daemon's host",
                "    auth failed ×1 — no cause recorded (older daemon or unclassified failure)",
                "      codex:d@x",
                "      fix: check the daemon log, then sign in again on the daemon's host: `llmux login --codex`",
            ]
        );
        let healthy = serde_json::json!({"accounts":[{"name":"ok@x","status":"ok"}]});
        assert!(action_lines(&healthy, test_now()).is_empty());
    }

    /// A login's end shows on every token line, and a healthy account whose
    /// login ends within the warning window is announced before it dies.
    #[test]
    fn login_end_is_shown_and_announced_inside_the_window() {
        let day = 86_400_000u64;
        let now_ms = 1_781_308_800_000u64;
        let doc = serde_json::json!({"accounts":[
            {"name":"soon@x", "type":"oauth", "status":"ok",
             "token_expires_at_ms": now_ms + 3_600_000, "login_expires_at_ms": now_ms + 2 * day},
            {"name":"later@x", "type":"oauth", "status":"active",
             "token_expires_at_ms": now_ms + 3_600_000, "login_expires_at_ms": now_ms + 20 * day},
        ]});
        let lines = account_lines(&doc, test_now());
        assert!(lines[0].contains("· login 2d0h"), "{lines:?}");
        assert!(lines[1].contains("· login 20d0h"), "{lines:?}");
        assert_eq!(
            action_lines(&doc, test_now()),
            vec![
                "  needs action:",
                "    login expiring ×1 — the sign-in ends within 5 days and a refresh cannot extend it",
                "      soon@x  ends in 2d0h",
                "      fix: sign in again on the daemon's host before then: `llmux login`",
            ]
        );
    }

    /// Fixed test clock: 2026-06-13 00:00:00 UTC.
    fn test_now() -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_781_308_800)
    }

    fn status_doc(version: &str) -> serde_json::Value {
        serde_json::json!({
            "version": version,
            "pid": 4321,
            "uptime_secs": 7980,
            "port": 3456,
            "current": "a@x.com",
            "accounts": [
                { "name": "a@x.com", "status": "active", "order": 1, "blocked": null },
                { "name": "b@x.com", "status": "ok", "order": 2, "blocked": null },
                { "name": "c@x.com", "status": "cooldown", "order": 3, "blocked": "cooldown 3m12s" },
            ],
        })
    }

    #[test]
    fn render_running_server_has_all_sections() {
        let client = "llmux 0.1.0 (dev dev)";
        let out = render(client, Some(&status_doc(client)), 3456, test_now());
        let expected = "\
client:
  version: 0.1.0 (dev dev)

server:
  status: running
  version: 0.1.0 (dev dev)
  port: 3456
  uptime: 2h 13m
  pid: 4321
  accounts: 3 (2 ready, 1 cooldown)
    1. a@x.com  active
    2. b@x.com  ready
    3. c@x.com  cooldown 3m12s
  current: a@x.com

update:
  client/server match: yes
";
        assert_eq!(out, expected);
    }

    #[test]
    fn render_version_mismatch_says_restart() {
        let out = render(
            "llmux 0.2.0 (dev dev)",
            Some(&status_doc("llmux 0.1.0 (dev dev)")),
            3456,
            test_now(),
        );
        assert!(
            out.contains(
                "client/server match: no (client 0.2.0 (dev dev) vs server 0.1.0 (dev dev) \
                 — restart server to apply)"
            ),
            "unexpected output:\n{out}"
        );
    }

    #[test]
    fn render_not_running_prints_client_only() {
        let out = render("llmux 0.1.0 (dev dev)", None, 3456, test_now());
        let expected = "\
client:
  version: 0.1.0 (dev dev)

server:
  status: not running
  port: 3456
";
        assert_eq!(out, expected);
    }

    #[test]
    fn render_tolerates_older_servers_without_new_fields() {
        // A pre-A3 server has no pid/uptime_secs/port — those lines are
        // simply omitted (backwards compat is additive both ways).
        let doc = serde_json::json!({
            "version": "llmux 0.1.0 (dev dev)",
            "current": null,
            "accounts": [{ "name": "a", "status": "auth_failed" }],
        });
        let out = render("llmux 0.1.0 (dev dev)", Some(&doc), 3456, test_now());
        assert!(
            out.contains("  port: 3456"),
            "falls back to config port:\n{out}"
        );
        assert!(!out.contains("uptime:"), "{out}");
        assert!(!out.contains("pid:"), "{out}");
        assert!(
            out.contains("  accounts: 1 (0 ready, 1 auth-failed)"),
            "{out}"
        );
        // Pre-B1 servers send no order/blocked — positional numbering and
        // the raw status word fill in.
        assert!(out.contains("    1. a  auth_failed"), "{out}");
        assert!(out.contains("  current: (none)"), "{out}");
    }

    #[test]
    fn account_lines_show_token_expiry_and_refreshed_ago() {
        let now = test_now();
        let now_ms = 1_781_308_800_000u64;
        let doc = serde_json::json!({
            "accounts": [
                {
                    // 6h52m left, refreshed 3m ago → "tok 6h52m ↻3m".
                    "name": "a@x.com", "status": "active", "order": 1,
                    "token_expires_at_ms": now_ms + (6 * 3600 + 52 * 60) * 1000,
                    "last_refresh_ms": now_ms - 3 * 60 * 1000,
                },
                {
                    // Known expiry, never refreshed → no ↻ marker.
                    "name": "b@x.com", "status": "ok", "order": 2,
                    "token_expires_at_ms": now_ms + 3600 * 1000,
                    "last_refresh_ms": null,
                },
                {
                    // Expired token, refreshed 2h ago.
                    "name": "c@x.com", "status": "auth_failed", "order": 3,
                    "token_expires_at_ms": now_ms - 1000,
                    "last_refresh_ms": now_ms - 2 * 3600 * 1000,
                },
                // apikey: no token fields at all → no tok column.
                { "name": "api-1", "status": "ok", "order": 4 },
            ],
        });
        let lines = account_lines(&doc, now);
        assert_eq!(lines[0], "    1. a@x.com  active  tok 6h52m \u{21bb}3m");
        assert_eq!(lines[1], "    2. b@x.com  ready  tok 1h00m");
        assert_eq!(
            lines[2],
            "    3. c@x.com  auth_failed  tok expired \u{21bb}2h"
        );
        assert_eq!(lines[3], "    4. api-1    ready");
    }

    /// `.prd/25`: the plan sits beside the remaining weekly quota.
    #[test]
    fn account_lines_show_the_plan_beside_the_weekly_quota_left() {
        let doc = serde_json::json!({
            "accounts": [
                { "name": "claude:a", "status": "ok", "order": 1, "plan": "max20",
                  "seven_day": { "utilization": 0.34, "resets_at": 0, "resets_in_secs": 0 } },
                { "name": "codex:b", "status": "ok", "order": 2, "plan": "promax", "seven_day": null },
                { "name": "codex:c", "status": "ok", "order": 3,
                  "seven_day": { "utilization": 1.0, "resets_at": 0, "resets_in_secs": 0 } },
                { "name": "grok:d", "status": "ok", "order": 4 },
            ],
        });
        let lines = account_lines(&doc, test_now());
        assert_eq!(lines[0], "    1. claude:a  ready  max20 · 7d 66% left");
        assert_eq!(lines[1], "    2. codex:b   ready  promax");
        assert_eq!(lines[2], "    3. codex:c   ready  7d 0% left");
        assert_eq!(lines[3], "    4. grok:d    ready");
    }

    /// `.prd/28`: each line names the pool — `global`, the key's name, a
    /// named pool — and when a loan ends; an older daemon's lines are
    /// unchanged.
    #[test]
    fn account_lines_show_the_pool_and_the_loan_end() {
        let until: u64 = 1_800_000_000;
        let at = SystemTime::UNIX_EPOCH + Duration::from_secs(until);
        let local = crate::tui::format::month_day_hm(at, crate::tui::format::local_offset_secs(at));
        let doc = serde_json::json!({
            "accounts": [
                { "name": "claude:a", "status": "active", "order": 1, "pool": "shared",
                  "pool_label": "global", "pool_until": null },
                { "name": "claude:k", "status": "active", "order": 2, "pool": "key:k-1",
                  "pool_label": "Z", "pool_until": until },
                { "name": "claude:t", "status": "ok", "order": 3, "pool": "team",
                  "pool_label": "team" },
                { "name": "claude:o", "status": "ok", "order": 4 },
            ],
        });
        let lines = account_lines(&doc, test_now());
        assert_eq!(lines[0], "    1. claude:a  active  pool global");
        assert_eq!(
            lines[1],
            format!("    2. claude:k  active  pool Z until {local}")
        );
        assert_eq!(lines[2], "    3. claude:t  ready  pool team");
        assert_eq!(lines[3], "    4. claude:o  ready");
    }

    /// `.prd/25` amendment 2026-11-16: the line says whether the plan is a
    /// personal subscription or a team seat — a team seat with a Max x5 tier
    /// no longer reads like a personal Max x5.
    #[test]
    fn account_lines_say_personal_or_team_beside_the_plan() {
        let doc = serde_json::json!({
            "accounts": [
                { "name": "claude:a", "status": "ok", "order": 1, "plan": "max5",
                  "account_type": "personal",
                  "seven_day": { "utilization": 0.34, "resets_at": 0, "resets_in_secs": 0 } },
                { "name": "claude:b", "status": "ok", "order": 2, "plan": "max5",
                  "account_type": "team",
                  "seven_day": { "utilization": 0.34, "resets_at": 0, "resets_in_secs": 0 } },
                { "name": "codex:c", "status": "ok", "order": 3, "plan": "team",
                  "account_type": "team", "seven_day": null },
            ],
        });
        let lines = account_lines(&doc, test_now());
        assert_eq!(
            lines[0],
            "    1. claude:a  ready  max5 personal · 7d 66% left"
        );
        assert_eq!(lines[1], "    2. claude:b  ready  max5 team · 7d 66% left");
        assert_eq!(lines[2], "    3. codex:c   ready  team");
    }

    #[test]
    fn uptime_formats_across_magnitudes() {
        assert_eq!(format_uptime(42), "42s");
        assert_eq!(format_uptime(65), "1m 5s");
        assert_eq!(format_uptime(7980), "2h 13m");
        assert_eq!(format_uptime(90_000), "1d 1h");
    }
}
