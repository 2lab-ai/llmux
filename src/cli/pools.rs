//! `llmux pool <assign|new|mode|rm|default|list>` — subscription pools on the
//! target daemon (`.prd/28-account-lending-and-key-pools.md`). Every
//! subcommand talks to the daemon's admin `/llmux/pools*` endpoints (and reads
//! `/llmux/status` + `/llmux/keys`), so it works the same with `--remote`;
//! like `llmux key`, it needs an admin credential.

use super::keys::{get, post, resolve_id_in};
use super::{resolve_endpoint, CliError, PoolArgs, PoolCommand, PoolMode, PoolModeSetting};

pub async fn run(args: PoolArgs, remote: Option<String>) -> Result<(), CliError> {
    let config = crate::config::load_or_init()?;
    let endpoint = resolve_endpoint(remote.as_deref(), &config)?;
    match args.command {
        PoolCommand::Assign(assign) => {
            let pool = match parse_target(&assign.pool)? {
                Target::Shared => crate::scheduler::PoolId::SHARED.to_string(),
                Target::Named(name) => name,
                Target::Key(selector) => {
                    let keys = get(&endpoint, "/llmux/keys").await?;
                    crate::scheduler::PoolId::for_key(&resolve_id_in(&keys, &selector)?).0
                }
            };
            let until = assign.until.as_deref().map(parse_until).transpose()?;
            let body = serde_json::json!({
                "account": assign.account,
                "pool": pool,
                "until": until,
            });
            let doc = post(&endpoint, "/llmux/pools/assign", &body).await?;
            println!("{}", describe_assignment(&doc["entry"]));
            Ok(())
        }
        PoolCommand::New(new) => {
            let mode = new.mode.map(|mode| match mode {
                PoolMode::Default => "default",
                PoolMode::RoundRobin => "round-robin",
            });
            let body = serde_json::json!({ "name": new.name, "mode": mode });
            let doc = post(&endpoint, "/llmux/pools", &body).await?;
            let created = doc
                .pointer("/entry/created")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            println!(
                "{} pool {} ({})",
                if created { "created" } else { "updated" },
                new.name,
                mode_label(mode)
            );
            Ok(())
        }
        PoolCommand::Mode(args) => {
            let pool = match parse_target(&args.pool)? {
                // The daemon refuses it with the reason: shared follows the
                // scheduler's mode.
                Target::Shared => crate::scheduler::PoolId::SHARED.to_string(),
                Target::Named(name) => name,
                Target::Key(selector) => {
                    let keys = get(&endpoint, "/llmux/keys").await?;
                    crate::scheduler::PoolId::for_key(&resolve_id_in(&keys, &selector)?).0
                }
            };
            let mode = match args.mode {
                PoolModeSetting::Default => Some("default"),
                PoolModeSetting::RoundRobin => Some("round-robin"),
                PoolModeSetting::Follow => None,
            };
            let body = serde_json::json!({ "pool": pool, "mode": mode });
            post(&endpoint, "/llmux/pools/mode", &body).await?;
            println!("pool {} ({})", args.pool.trim(), mode_label(mode));
            Ok(())
        }
        PoolCommand::Rm(rm) => {
            let body = serde_json::json!({ "name": rm.name });
            post(&endpoint, "/llmux/pools/remove", &body).await?;
            println!("removed pool {}", rm.name);
            Ok(())
        }
        PoolCommand::Default(default) => {
            let body = serde_json::json!({ "pools": default.pools });
            let doc = post(&endpoint, "/llmux/pools/default", &body).await?;
            let order = names(doc.pointer("/entry/default_pools"));
            if order.is_empty() {
                println!("default order cleared: keys without their own order go to shared");
            } else {
                println!("default order: {}, then shared", order.join(", "));
            }
            Ok(())
        }
        PoolCommand::List => {
            let status = get(&endpoint, "/llmux/status").await?;
            let keys = get(&endpoint, "/llmux/keys").await?;
            print!("{}", render_pool_list(&status, &keys)?);
            Ok(())
        }
    }
}

/// What `llmux pool assign` was asked to move the account into.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Target {
    /// `global` or `shared`.
    Shared,
    /// `key:<id or exact name>` — the key's dedicated pool.
    Key(String),
    /// A named pool.
    Named(String),
}

/// Parse the POOL argument of `llmux pool assign`.
pub(super) fn parse_target(arg: &str) -> Result<Target, CliError> {
    let arg = arg.trim();
    match arg {
        "" => Err(CliError::Message("pool is required".into())),
        "global" | crate::scheduler::PoolId::SHARED => Ok(Target::Shared),
        _ => match arg.strip_prefix(crate::scheduler::PoolId::KEY_PREFIX) {
            Some("") => Err(CliError::Message(
                "key: needs a key id or name, e.g. key:k-1a2b3c4d".into(),
            )),
            Some(selector) => Ok(Target::Key(selector.to_string())),
            None => Ok(Target::Named(arg.to_string())),
        },
    }
}

/// Parse `--until`: `reset`, epoch seconds, or an RFC3339 time with an
/// offset. The daemon checks the range (future, at most 30 days).
pub(super) fn parse_until(arg: &str) -> Result<serde_json::Value, CliError> {
    let arg = arg.trim();
    if arg == "reset" {
        return Ok(serde_json::json!("reset"));
    }
    if !arg.is_empty() && arg.bytes().all(|b| b.is_ascii_digit()) {
        return arg
            .parse::<u64>()
            .map(|at| serde_json::json!(at))
            .map_err(|err| CliError::Message(format!("--until {arg}: {err}")));
    }
    crate::event::parse_event_time(arg)
        .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|at| serde_json::json!(at.as_secs()))
        .ok_or_else(|| {
            CliError::Message(format!(
                "--until {arg:?}: expected reset, an RFC3339 time (2026-12-12T09:00:00+09:00) or epoch seconds"
            ))
        })
}

/// The confirmation line of an assignment (`entry` of the answer).
fn describe_assignment(entry: &serde_json::Value) -> String {
    let account = entry["account"].as_str().unwrap_or("?");
    let pool = entry["pool"].as_str().unwrap_or("?");
    if pool == crate::scheduler::PoolId::SHARED {
        return format!("{account} → global (shared)");
    }
    let until = match (entry["until"].as_u64(), entry["until_source"].as_str()) {
        (Some(at), _) => {
            let at = std::time::UNIX_EPOCH + std::time::Duration::from_secs(at);
            let offset = crate::tui::format::local_offset_secs(at);
            format!(" until {}", crate::tui::format::month_day_hm(at, offset))
        }
        (None, Some(_)) => " until its weekly reset (set at the first usage reading)".into(),
        (None, None) => String::new(),
    };
    format!("{account} → {pool}{until}")
}

/// A pool's selection mode as shown to the reader. A pool without its own
/// mode follows the scheduler's; "global" is reserved for the shared pool.
fn mode_label(mode: Option<&str>) -> String {
    match mode {
        Some(mode) => format!("mode: {mode}"),
        None => "mode: follows scheduler".into(),
    }
}

fn names(value: Option<&serde_json::Value>) -> Vec<String> {
    value
        .and_then(serde_json::Value::as_array)
        .map(|names| {
            names
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// `llmux pool list`: one row per pool from `/llmux/status` `pools` — name
/// (a key's pool also shows the key's name), mode, members — and, for a
/// named pool, the live keys whose order lists it and whether the default
/// order does; then the default order.
pub(super) fn render_pool_list(
    status: &serde_json::Value,
    keys: &serde_json::Value,
) -> Result<String, CliError> {
    let pools = status
        .get("pools")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| {
            CliError::Message(
                "the daemon does not report pools — it predates them; update it".into(),
            )
        })?;
    let empty = Vec::new();
    let live_keys: Vec<&serde_json::Value> = keys
        .get("keys")
        .and_then(serde_json::Value::as_array)
        .unwrap_or(&empty)
        .iter()
        .filter(|key| {
            key.get("revoked_at_ms")
                .is_none_or(serde_json::Value::is_null)
        })
        .collect();
    let key_name = |id: &str| {
        live_keys
            .iter()
            .find(|key| key["id"] == id)
            .and_then(|key| key["name"].as_str())
            .unwrap_or("revoked")
            .to_string()
    };
    let default_order = names(status.get("default_pools"));
    let rows: Vec<[String; 4]> = pools
        .iter()
        .map(|pool| {
            let name = pool["name"].as_str().unwrap_or("?");
            let label = match name.strip_prefix(crate::scheduler::PoolId::KEY_PREFIX) {
                Some(id) => format!("{name} ({})", key_name(id)),
                None if name == crate::scheduler::PoolId::SHARED => format!("{name} (global)"),
                None => name.to_string(),
            };
            let mode = mode_label(pool["mode"].as_str());
            let members = names(pool.get("members"));
            let members = if members.is_empty() {
                "-".to_string()
            } else {
                members.join(", ")
            };
            let named = !crate::scheduler::PoolId::is_implicit_name(name);
            let mut listed: Vec<String> = Vec::new();
            if named {
                listed.extend(
                    live_keys
                        .iter()
                        .filter(|key| names(key.get("pools")).iter().any(|p| p == name))
                        .map(|key| key["name"].as_str().unwrap_or("?").to_string()),
                );
                if default_order.iter().any(|p| p == name) {
                    listed.push("default order".into());
                }
            }
            let listed = if !named {
                String::new()
            } else if listed.is_empty() {
                "listed by: -".to_string()
            } else {
                format!("listed by: {}", listed.join(", "))
            };
            [label, mode, members, listed]
        })
        .collect();
    let width = |i: usize| {
        rows.iter()
            .map(|row| row[i].chars().count())
            .max()
            .unwrap_or(0)
    };
    let (w0, w1, w2) = (width(0), width(1), width(2));
    let mut out = String::new();
    for [label, mode, members, listed] in &rows {
        let line = format!("  {label:<w0$}  {mode:<w1$}  {members:<w2$}  {listed}");
        out.push_str(line.trim_end());
        out.push('\n');
    }
    if default_order.is_empty() {
        out.push_str("default order: none (keys without their own order go to shared)\n");
    } else {
        out.push_str(&format!(
            "default order: {}, then shared\n",
            default_order.join(", ")
        ));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{Cli, Command, KeyCommand};
    use clap::Parser as _;

    fn keys_doc() -> serde_json::Value {
        serde_json::json!({"keys": [
            {"id": "k-1", "name": "z", "revoked_at_ms": null, "pools": ["lent"]},
            {"id": "k-2", "name": "bot", "revoked_at_ms": null, "pools": null},
            {"id": "k-3", "name": "dup", "revoked_at_ms": null, "pools": []},
            {"id": "k-4", "name": "dup", "revoked_at_ms": null, "pools": []},
            {"id": "k-5", "name": "bot", "revoked_at_ms": 9, "pools": null},
        ]})
    }

    #[test]
    fn pool_commands_parse() {
        let parse = |args: &[&str]| Cli::try_parse_from(args).expect("parse").command;
        let Command::Pool(args) = parse(&["llmux", "pool", "assign", "a@x", "global"]) else {
            panic!("expected pool");
        };
        let PoolCommand::Assign(assign) = args.command else {
            panic!("expected assign");
        };
        assert_eq!(
            (assign.account.as_str(), assign.pool.as_str()),
            ("a@x", "global")
        );
        assert_eq!(assign.until, None);

        let Command::Pool(args) = parse(&[
            "llmux", "pool", "assign", "a@x", "key:z", "--until", "reset",
        ]) else {
            panic!("expected pool");
        };
        let PoolCommand::Assign(assign) = args.command else {
            panic!("expected assign");
        };
        assert_eq!(assign.until.as_deref(), Some("reset"));

        let Command::Pool(args) = parse(&["llmux", "pool", "new", "lent", "--mode", "round-robin"])
        else {
            panic!("expected pool");
        };
        let PoolCommand::New(new) = args.command else {
            panic!("expected new");
        };
        assert_eq!(new.mode, Some(PoolMode::RoundRobin));
        assert!(Cli::try_parse_from(["llmux", "pool", "new", "lent", "--mode", "fast"]).is_err());

        let Command::Pool(args) = parse(&["llmux", "pool", "mode", "key:z", "round-robin"]) else {
            panic!("expected pool");
        };
        let PoolCommand::Mode(mode) = args.command else {
            panic!("expected mode");
        };
        assert_eq!(
            (mode.pool.as_str(), mode.mode),
            ("key:z", PoolModeSetting::RoundRobin)
        );
        let Command::Pool(args) = parse(&["llmux", "pool", "mode", "lent", "follow"]) else {
            panic!("expected pool");
        };
        let PoolCommand::Mode(mode) = args.command else {
            panic!("expected mode");
        };
        assert_eq!(mode.mode, PoolModeSetting::Follow);
        assert!(Cli::try_parse_from(["llmux", "pool", "mode", "lent", "fast"]).is_err());
        assert!(Cli::try_parse_from(["llmux", "pool", "mode", "lent"]).is_err());

        let Command::Pool(args) = parse(&["llmux", "pool", "default"]) else {
            panic!("expected pool");
        };
        let PoolCommand::Default(default) = args.command else {
            panic!("expected default");
        };
        assert!(default.pools.is_empty(), "no args = clear");
        assert!(matches!(
            parse(&["llmux", "pool", "rm", "lent"]),
            Command::Pool(PoolArgs {
                command: PoolCommand::Rm(_)
            })
        ));
        assert!(matches!(
            parse(&["llmux", "pool", "list"]),
            Command::Pool(PoolArgs {
                command: PoolCommand::List
            })
        ));

        let Command::Key(args) = parse(&["llmux", "key", "pools", "z", "lent", "team"]) else {
            panic!("expected key");
        };
        let KeyCommand::Pools(pools) = args.command else {
            panic!("expected key pools");
        };
        assert_eq!(pools.key, "z");
        assert_eq!(pools.pools, ["lent", "team"]);
        let Command::Key(args) = parse(&["llmux", "key", "pools", "z"]) else {
            panic!("expected key");
        };
        let KeyCommand::Pools(pools) = args.command else {
            panic!("expected key pools");
        };
        assert!(pools.pools.is_empty(), "no args = clear");
    }

    /// `global` is `shared`; `key:` takes an id or an exact name (an id wins,
    /// a name shared by two live keys is an error); anything else is a
    /// named pool.
    #[test]
    fn pool_targets_resolve_global_and_keys_by_id_or_name() {
        assert_eq!(parse_target("global").expect("global"), Target::Shared);
        assert_eq!(parse_target("shared").expect("shared"), Target::Shared);
        assert_eq!(
            parse_target("lent").expect("named"),
            Target::Named("lent".into())
        );
        assert!(parse_target("key:").is_err());
        let Target::Key(selector) = parse_target("key:z").expect("key") else {
            panic!("expected a key");
        };
        let keys = keys_doc();
        assert_eq!(resolve_id_in(&keys, &selector).expect("by name"), "k-1");
        assert_eq!(resolve_id_in(&keys, "k-4").expect("by id"), "k-4");
        assert_eq!(
            resolve_id_in(&keys, "bot").expect("revoked namesake ignored"),
            "k-2"
        );
        let CliError::Message(ambiguous) = resolve_id_in(&keys, "dup").expect_err("ambiguous")
        else {
            panic!("expected a message");
        };
        assert!(ambiguous.contains("matches 2 keys"), "{ambiguous}");
        assert!(resolve_id_in(&keys, "nobody").is_err());
    }

    #[test]
    fn until_accepts_reset_epoch_and_rfc3339() {
        assert_eq!(
            parse_until("reset").expect("reset"),
            serde_json::json!("reset")
        );
        assert_eq!(
            parse_until("1800000000").expect("epoch"),
            serde_json::json!(1_800_000_000u64)
        );
        for rfc3339 in ["2026-12-12T00:00:00Z", "2026-12-12T09:00:00+09:00"] {
            assert_eq!(
                parse_until(rfc3339).expect("rfc3339"),
                serde_json::json!(1_797_033_600u64),
                "{rfc3339}"
            );
        }
        assert!(parse_until("tomorrow").is_err());
        assert!(parse_until("").is_err());
    }

    #[test]
    fn pool_list_shows_members_modes_and_who_lists_each_pool() {
        let status = serde_json::json!({
            "default_pools": ["lent"],
            "pools": [
                {"name": "shared", "mode": null, "members": ["a", "b"]},
                {"name": "lent", "mode": "round-robin", "members": ["c"]},
                {"name": "team", "mode": null, "members": []},
                {"name": "key:k-1", "mode": null, "members": ["d"]},
                {"name": "key:k-2", "mode": "round-robin", "members": []},
            ],
        });
        let out = render_pool_list(&status, &keys_doc()).expect("render");
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 6, "{out}");
        assert!(
            lines[0].starts_with("  shared (global)  ") && lines[0].ends_with("a, b"),
            "{out}"
        );
        // A pool without its own mode follows the scheduler's; "global" is
        // only ever the shared pool, never a mode.
        assert!(lines[0].contains("  mode: follows scheduler  "), "{out}");
        assert!(!out.contains("global  "), "{out}");
        assert!(
            lines[1].contains("  mode: round-robin  ") && lines[1].contains(" c "),
            "{out}"
        );
        assert!(lines[1].ends_with("listed by: z, default order"), "{out}");
        assert!(
            lines[2].ends_with("listed by: -") && lines[2].contains(" - "),
            "{out}"
        );
        assert!(
            lines[3].starts_with("  key:k-1 (z)") && lines[3].ends_with('d'),
            "{out}"
        );
        // A key pool with its own mode shows it, member or not.
        assert!(
            lines[4].starts_with("  key:k-2 (bot)") && lines[4].contains("  mode: round-robin  "),
            "{out}"
        );
        assert_eq!(lines[5], "default order: lent, then shared");

        assert!(render_pool_list(&serde_json::json!({}), &keys_doc()).is_err());
    }

    /// `llmux pool new` confirms the mode in the same words as `pool list`.
    #[test]
    fn pool_mode_label_never_calls_a_mode_global() {
        assert_eq!(mode_label(None), "mode: follows scheduler");
        assert_eq!(mode_label(Some("round-robin")), "mode: round-robin");
    }
}
