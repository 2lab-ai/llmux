//! The Codex frontend of `llmux run --codex`: spawn `codex` with
//! session-scoped `-c` provider flags pointing it at the llmux Responses
//! ingress and (unless opted out) a private model catalog file built from the
//! llmux catalog, so the user's own Codex config and auth stay untouched.

use std::convert::Infallible;

use super::{fetch_catalog, row_description, spawn, CatalogRow, Frontend, SessionFile};
use crate::cli::{CliError, Endpoint};

/// Codex 0.177.4, models-manager/models.json @ 50c90d2e (2026-12-15).
/// Only the published base default is a default, not a served cap. The
/// public `[1m]` spelling opts into the native maximum, not the API window.
fn codex_windows(
    row: &CatalogRow,
    base: &str,
    native: Option<&serde_json::Value>,
) -> (Option<u64>, Option<u64>) {
    let Some(served) = row.max_context.filter(|&n| n > 0) else {
        return (None, None);
    };
    let Some((published, maximum)) =
        crate::catalog::codex_limits(base).filter(|_| row.group == "codex")
    else {
        return (Some(served), Some(served));
    };
    let field = |key: &str| native.and_then(|m| m[key].as_u64()).filter(|&n| n > 0);
    let default = field("context_window").unwrap_or(published);
    let ceiling = field("max_context_window").unwrap_or(maximum).min(maximum);
    let max = if row.id == base && served == published {
        ceiling
    } else {
        served.min(ceiling)
    };
    let window = if row.id == base {
        default.min(max)
    } else {
        max
    };
    (Some(window), Some(max))
}

/// Codex owns its model-specific coding prompts. Reuse its local catalog
/// metadata when available and overlay only llmux's model identity/capacity.
/// Only the models array is read; cache identity/account fields never leave it.
fn codex_catalog(models: &[CatalogRow], cached: Option<&serde_json::Value>) -> serde_json::Value {
    use serde_json::json;
    let native = cached.and_then(|v| v["models"].as_array());
    // The template for rows Codex has no entry for (claude, grok, …): a
    // current codex model's, else the first entry. It was keyed on `gpt-5.5`
    // until 2026-11-19, which the live Codex list stopped carrying when the
    // ChatGPT backend retired it (#309), so every such row lost its template.
    let fallback = native.and_then(|a| {
        a.iter()
            .find(|m| m["slug"] == crate::provider::codex::CODEX_MODEL)
            .or_else(|| a.first())
    });
    let mut entries = Vec::new();
    for (priority, row) in models.iter().enumerate() {
        let base_id = row.id.strip_suffix("[1m]").unwrap_or(&row.id);
        let exact = native
            .filter(|_| row.group == "codex")
            .and_then(|a| a.iter().find(|m| m["slug"] == base_id));
        let (window, max) = codex_windows(row, base_id, exact);
        let template = exact.or(fallback);
        let mut entry=template.cloned().unwrap_or(json!({
            "shell_type":"unified_exec","visibility":"list","supported_in_api":true,"upgrade":null,
            "model_messages":{"instructions_template":"You are Codex, a coding assistant working with the user in their workspace. Read repository instructions before changes. Use the provided tools to inspect the actual state, make focused changes, and verify results. Preserve unrelated user work. Keep tool execution in the client sandbox and obey its permission decisions. Explain outcomes and remaining limitations clearly."},
            "support_verbosity":false,"default_verbosity":null,"apply_patch_tool_type":"freeform",
            "truncation_policy":{"mode":"bytes","limit":10000},"experimental_supported_tools":[],
            "tool_mode":"direct","supports_search_tool":false,"use_responses_lite":false
        }));
        let mut picker = row.clone();
        picker.max_context = window;
        if row.group == "codex" && row.id != base_id && window != row.max_context {
            picker.name = row.name.replace("[1M]", "[extended]");
        }
        entry["slug"] = json!(row.id);
        entry["display_name"] = json!(picker.name);
        entry["description"] = json!(row_description(&picker));
        entry["priority"] = json!(priority);
        entry["visibility"] = json!("list");
        entry["supported_in_api"] = json!(true);
        entry["context_window"] = json!(window);
        entry["max_context_window"] = json!(max);
        if exact.is_none() {
            entry["auto_compact_token_limit"] = serde_json::Value::Null;
            entry["supports_experimental_context"] = json!(false);
            if let Some(fields) = entry.as_object_mut() {
                fields.remove("effective_context_window_percent");
            }
        }
        // The template may be an audio model's (the codex pin): every row
        // states its own modalities, so Codex offers audio only where llmux
        // delivers it (`.prd/29-audio-input.md`).
        entry["input_modalities"] = json!(row.input_modalities);
        entry["supported_reasoning_levels"] = json!(row
            .efforts
            .iter()
            .map(|effort| json!({"effort":effort,"description":effort}))
            .collect::<Vec<_>>());
        entry["default_reasoning_level"] = json!(row
            .efforts
            .iter()
            .find(|e| e.as_str() == "medium")
            .or(row.efforts.first()));
        if row.group != "codex" {
            entry["additional_speed_tiers"] = json!([]);
            entry["service_tiers"] = json!([]);
            entry["default_service_tier"] = serde_json::Value::Null;
            entry["tool_mode"] = json!("direct");
            entry["supports_search_tool"] = json!(false);
            entry["use_responses_lite"] = json!(false);
            entry["supports_reasoning_effort_updates"] = json!(false);
        }
        entries.push(entry.clone());
        for alias in &row.aliases {
            let mut alias_entry = entry.clone();
            alias_entry["slug"] = json!(alias);
            alias_entry["visibility"] = json!("hide");
            entries.push(alias_entry);
        }
    }
    json!({"models":entries})
}

/// The only Codex settings that affect this estimate. `Err` is deliberately
/// not a diagnostic: no config contents or parser errors go to logs or headers.
#[derive(Default)]
struct PickerSettings<'a> {
    custom_catalog: bool,
    ignore_user: bool,
    profile: Option<&'a str>,
    cwd: Option<&'a str>,
    window: Option<&'a str>,
}

impl<'a> PickerSettings<'a> {
    fn parse(args: &'a [String]) -> Self {
        let mut out = Self::default();
        let mut args = args.iter().map(String::as_str).take_while(|a| *a != "--");
        while let Some(arg) = args.next() {
            let mut option = |short: &str, long: &str| {
                if arg == short || arg == long {
                    args.next()
                } else {
                    arg.strip_prefix(long)
                        .and_then(|v| v.strip_prefix('='))
                        .or_else(|| {
                            arg.strip_prefix(short)
                                .map(|v| v.strip_prefix('=').unwrap_or(v))
                        })
                }
            };
            if arg == "--ignore-user-config" {
                out.ignore_user = true;
            } else if let Some(cwd) = option("-C", "--cd") {
                out.cwd = Some(cwd);
            } else if let Some(profile) = option("-p", "--profile") {
                out.profile = Some(profile);
            } else if let Some((key, value)) =
                option("-c", "--config").and_then(|s| s.split_once('='))
            {
                match key.trim() {
                    "model_catalog_json" => out.custom_catalog = true,
                    "model_context_window" => out.window = Some(value.trim()),
                    _ => {}
                }
            }
        }
        out
    }

    fn window(&self, home: Option<&std::path::Path>) -> Result<Option<u64>, ()> {
        if let Some(raw) = self.window {
            return positive_window(&raw.parse::<toml::Value>().map_err(|_| ())?).map(Some);
        }
        // Project settings can supersede the profile. Even --ignore-user-config
        // doesn't preclude a separate trust grant. Never infer trust or send a
        // project value; only an explicit CLI window wins unconditionally.
        check_project_window(self.cwd, home)?;
        if self.ignore_user {
            return Ok(None);
        }
        let home = home.ok_or(())?;
        if let Some(profile) = self.profile {
            // Codex 0.177.4 uses a single file beneath CODEX_HOME, not [profiles.*].
            if profile.is_empty()
                || !profile
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
            {
                return Err(());
            }
            if let Some(n) = config_window(&home.join(format!("{profile}.config.toml")), false)? {
                return Ok(Some(n));
            }
        }
        config_window(&home.join("config.toml"), true)
    }
}

/// Check only the effective working directory's project layers. We need to
/// know whether a window *might* apply, not which directories Codex trusts.
fn check_project_window(cwd: Option<&str>, codex_home: Option<&std::path::Path>) -> Result<(), ()> {
    let start = std::fs::canonicalize(cwd.unwrap_or(".")).map_err(|_| ())?;
    let user_home = dirs::home_dir();
    let mut configs = 0;
    for dir in start.ancestors().take(32) {
        if dir.parent().is_none() || Some(dir) == user_home.as_deref() {
            return Ok(());
        }
        let layer = dir.join(".codex");
        if Some(layer.as_path()) == codex_home {
            return Ok(());
        }
        match layer.symlink_metadata() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Ok(meta) if meta.is_dir() => {
                configs += 1;
                if configs > 4 || config_window(&layer.join("config.toml"), true)?.is_some() {
                    return Err(());
                }
            }
            _ => return Err(()), // includes symlinked .codex directories
        }
        // A worktree has a .git file. An empty .git directory alone didn't
        // stop Codex 0.177.4 from loading a higher project layer.
        let git = dir.join(".git");
        match git.symlink_metadata() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Ok(meta) if meta.is_file() => return Ok(()),
            Ok(meta) if meta.is_dir() => {
                if git.join("HEAD").try_exists().map_err(|_| ())? {
                    return Ok(());
                }
            }
            _ => return Err(()),
        }
    }
    Err(()) // no boundary within the search budget
}

fn positive_window(value: &toml::Value) -> Result<u64, ()> {
    value
        .as_integer()
        .filter(|n| *n > 0)
        .map(|n| n as u64)
        .ok_or(())
}

fn config_window(path: &std::path::Path, optional: bool) -> Result<Option<u64>, ()> {
    use std::io::Read;
    const LIMIT: u64 = 1024 * 1024;
    match path.symlink_metadata() {
        Err(e) if optional && e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Ok(meta) if meta.is_file() && meta.len() <= LIMIT => {}
        _ => return Err(()),
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut text = String::new();
    let n = options
        .open(path)
        .map_err(|_| ())?
        .take(LIMIT + 1)
        .read_to_string(&mut text)
        .map_err(|_| ())?;
    if n as u64 > LIMIT {
        return Err(());
    }
    let config = text.parse::<toml::Table>().map_err(|_| ())?;
    config
        .get("model_context_window")
        .map(positive_window)
        .transpose()
}

/// Read the final picker entries, not the raw cache. The header is constant
/// across `/model` switches; alternate rows need a hint only for overrides.
fn picker_windows(catalog: &serde_json::Value, requested: Result<Option<u64>, ()>) -> String {
    catalog["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| {
            let id = m["slug"].as_str()?;
            let row = crate::catalog::PICKER_ROWS.iter().find(|r| r.id == id)?;
            if row.group != "codex" && requested == Ok(None) {
                return None;
            }
            let window = match requested {
                Ok(None) => m["context_window"].as_u64()?,
                Ok(Some(n)) => n.min(m["max_context_window"].as_u64()?),
                Err(()) => return Some(format!("{id}=?")),
            };
            Some(format!("{id}={window}"))
        })
        .collect::<Vec<_>>()
        .join(",")
}

async fn codex_catalog_file(
    endpoint: &Endpoint,
    args: &[String],
    no_picker: bool,
) -> Option<(SessionFile, String)> {
    let settings = PickerSettings::parse(args);
    if no_picker || settings.custom_catalog {
        return None;
    }
    let rows = match fetch_catalog(&endpoint.base_url, endpoint.api_key.as_deref()).await {
        Ok(rows) if !rows.is_empty() => rows,
        Ok(_) => return None,
        Err(reason) => {
            eprintln!("warning: model picker not injected: {reason}");
            return None;
        }
    };
    let home = std::env::var_os("CODEX_HOME")
        .filter(|dir| !dir.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| dirs::home_dir().map(|p| p.join(".codex")));
    let cached = home
        .as_ref()
        .and_then(|p| std::fs::read(p.join("models_cache.json")).ok())
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok());
    let catalog = codex_catalog(&rows, cached.as_ref());
    match SessionFile::create("llmux-codex-models", catalog.to_string().as_bytes()) {
        Ok(file) => Some((
            file,
            picker_windows(&catalog, settings.window(home.as_deref())),
        )),
        Err(_) => {
            eprintln!("warning: could not create Codex model catalog");
            None
        }
    }
}

/// The model Codex starts on: `default_model`, except that a bare gemini
/// family id (`gemini-4-neon`, ± `[1m]`, persisted before the Gemini 4 rows
/// became level ids) is its `-high` row, so it names a slug of the injected
/// catalog.
fn start_model(default_model: &str) -> &str {
    crate::catalog::gemini_family_default_row(default_model).unwrap_or(default_model)
}

/// Session-scoped provider flags keep the user's Codex config/auth untouched.
pub(super) async fn launch(
    endpoint: &Endpoint,
    args: &[String],
    no_picker: bool,
    default_model: &str,
) -> Result<Infallible, CliError> {
    let mut command = tokio::process::Command::new(Frontend::Codex.binary());
    // clap's subcommand config list replaces its parent's list. Put the
    // provider flags in the actual client command's argument scope.
    let args = if args.first().is_some_and(|a| {
        matches!(
            a.as_str(),
            "exec" | "e" | "review" | "resume" | "fork" | "app-server" | "mcp-server"
        )
    }) {
        command.arg(&args[0]);
        &args[1..]
    } else {
        args
    };

    let q = |value: &str| serde_json::Value::String(value.to_string()).to_string();
    let settings = [
        "model_provider=\"llmux\"".to_string(),
        format!("model={}", q(start_model(default_model))),
        "model_providers.llmux.name=\"llmux\"".into(),
        format!(
            "model_providers.llmux.base_url={}",
            q(&format!("{}/v1", endpoint.base_url.trim_end_matches('/')))
        ),
        "model_providers.llmux.wire_api=\"responses\"".into(),
        "model_providers.llmux.requires_openai_auth=false".into(),
        "model_providers.llmux.supports_websockets=false".into(),
    ];
    for setting in settings {
        command.arg("-c").arg(setting);
    }
    let catalog = codex_catalog_file(endpoint, args, no_picker)
        .await
        .map(|(file, windows)| {
            command.arg("-c").arg(format!(
                "model_catalog_json={}",
                q(&file.path().to_string_lossy())
            ));
            if !windows.is_empty() {
                command.arg("-c").arg(format!(
                    "model_providers.llmux.http_headers.{}={}",
                    crate::catalog::CODEX_WINDOWS_HEADER,
                    q(&windows)
                ));
            }
            file
        });
    // This key belongs only to the selected llmux endpoint.
    if let Some(key) = &endpoint.api_key {
        command.env("LLMUX_CODEX_API_KEY", key);
        command
            .arg("-c")
            .arg("model_providers.llmux.env_key=\"LLMUX_CODEX_API_KEY\"");
    } else {
        command.env_remove("LLMUX_CODEX_API_KEY");
    }
    command.args(args);
    spawn(command, Frontend::Codex, catalog.into_iter().collect()).await
}

#[cfg(test)]
mod context_tests;

#[cfg(test)]
mod tests {
    use super::super::tests::row;
    use super::*;

    /// #309: rows Codex has no entry for take a CURRENT codex model's
    /// template (the default pin's), not the retired `gpt-5.5`'s, and fall back
    /// to the first entry when the pin is missing too.
    /// `.prd/29`: each row states its own modalities, so a claude row built
    /// on an audio model's template does not inherit `audio`.
    #[test]
    fn codex_catalog_rows_state_their_own_input_modalities() {
        let mut astra = row("gpt-6.3-astra", "Astra", &[], None, "codex");
        astra.input_modalities = vec!["text".into(), "image".into(), "audio".into()];
        let rows = vec![astra, row("claude-opus-5-5", "Opus", &[], None, "claude")];
        let cached = serde_json::json!({"models": [{"slug": crate::provider::codex::CODEX_MODEL,
            "input_modalities": ["text", "image", "audio"]}]});
        let catalog = codex_catalog(&rows, Some(&cached));
        assert_eq!(
            catalog["models"][0]["input_modalities"],
            serde_json::json!(["text", "image", "audio"])
        );
        assert_eq!(
            catalog["models"][1]["input_modalities"],
            serde_json::json!(["text", "image"])
        );
    }

    #[test]
    fn codex_catalog_template_follows_a_live_codex_model() {
        let rows = vec![row(
            "claude-opus-5-5[1m]",
            "Opus",
            &[],
            Some(1_000_000),
            "claude",
        )];
        let cached = serde_json::json!({"models": [
            {"slug": "gpt-6.2-sol", "base_instructions": "first"},
            {"slug": crate::provider::codex::CODEX_MODEL, "base_instructions": "pin"}
        ]});
        let out = codex_catalog(&rows, Some(&cached));
        assert_eq!(out["models"][0]["base_instructions"], "pin");
        let cached =
            serde_json::json!({"models": [{"slug": "gpt-6.2-sol", "base_instructions": "first"}]});
        let out = codex_catalog(&rows, Some(&cached));
        assert_eq!(out["models"][0]["base_instructions"], "first");
    }

    #[test]
    fn a_bare_gemini_family_start_model_is_its_high_row() {
        assert_eq!(start_model("gemini-4-neon"), "gemini-4-neon-high");
        assert_eq!(start_model("gemini-4-argon[1m]"), "gemini-4-argon-high");
        assert_eq!(start_model("gemini-4-neon-low"), "gemini-4-neon-low");
        assert_eq!(start_model("gpt-5.6-sol"), "gpt-5.6-sol");
    }

    /// The Codex picker over the REAL catalog (2026-11-21): every Gemini 4
    /// thinking level is its own slug (`gemini-4-neon-xhigh`, Antigravity's
    /// own picker shape) with an empty reasoning menu, like the 3.8 Flash
    /// rows; an alias (`neon`, …) rides as a hidden entry for its `-high`
    /// row.
    #[test]
    fn codex_catalog_offers_gemini_4_levels_from_the_real_catalog() {
        let entries = crate::catalog::catalog(
            "grok-4.7",
            "gpt-6.2-sol",
            crate::catalog::OPENROUTER_DEFAULT_PIN,
        );
        let doc = serde_json::json!({ "models": entries }).to_string();
        let rows = serde_json::from_str::<super::super::CatalogResponse>(&doc)
            .expect("the served catalog parses as CLI catalog rows")
            .models;
        let out = codex_catalog(&rows, None);
        let models = out["models"].as_array().expect("models");
        let by_slug = |slug: &str| {
            models
                .iter()
                .find(|m| m["slug"] == slug)
                .unwrap_or_else(|| panic!("{slug} in the codex catalog"))
        };
        let levels = |slug: &str| -> Vec<String> {
            by_slug(slug)["supported_reasoning_levels"]
                .as_array()
                .expect("levels")
                .iter()
                .map(|l| l["effort"].as_str().expect("effort").to_string())
                .collect()
        };
        // One listed slug per catalog level row, in catalog order (the
        // catalog test locks those rows to the family table), each with an
        // empty menu: the level is the model, as on the 3.8 Flash rows.
        let gemini_4: Vec<&str> = models
            .iter()
            .filter(|m| m["visibility"] == "list")
            .filter_map(|m| m["slug"].as_str())
            .filter(|slug| slug.starts_with("gemini-4-"))
            .collect();
        let catalog_rows: Vec<&str> = entries
            .iter()
            .filter(|e| e.group == "gemini" && e.id.starts_with("gemini-4-"))
            .map(|e| e.id.as_ref())
            .collect();
        assert!(!catalog_rows.is_empty());
        assert_eq!(gemini_4, catalog_rows);
        for slug in &gemini_4 {
            assert!(levels(slug).is_empty(), "{slug}: the level is in the id");
        }
        assert_eq!(by_slug("gemini-4-neon-xhigh")["context_window"], 524_288);
        assert_eq!(by_slug("gemini-4-argon-low")["context_window"], 1_048_576);
        assert_eq!(
            by_slug("gemini-4-neon-high")["display_name"],
            "Gemini 4 Neon (High)"
        );
        assert!(levels("gemini-3.8-flash-high[1m]").is_empty());
        for (alias, owner) in [
            ("neon", "gemini-4-neon-high"),
            ("argon", "gemini-4-argon-high"),
            ("carbon", "gemini-4-carbon-high"),
            ("hydrogen", "gemini-4-hydrogen-high"),
            ("helium", "gemini-helium-high"),
            ("gemini", "gemini-helium-high"),
        ] {
            let entry = by_slug(alias);
            assert_eq!(entry["visibility"], "hide", "{alias}");
            assert_eq!(entry["display_name"], by_slug(owner)["display_name"]);
            assert!(levels(alias).is_empty(), "{alias}");
        }
    }
}
