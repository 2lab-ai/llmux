//! Every setting the dashboard can change, defined once.
//!
//! A setting is a path into [`Config`] plus what a person needs to change it:
//! a name, one sentence, the values it takes and when a change applies. The
//! daemon checks and stores a change with this table
//! ([`checked`]); the dashboard draws its Settings screen from the same
//! table, so the two cannot disagree about a name, a range or a default.
//!
//! Values travel as the JSON the config file holds (`GET /llmux/settings`,
//! `POST /llmux/settings/set`).

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::{schema, Config};

/// When a change takes effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Applies {
    Now,
    /// Stored now, used from the daemon's next start.
    Restart,
}

/// The values a setting takes, and so how it is edited.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Kind {
    Switch,
    /// A share, `0.0..=1.0` in the file, shown as a percentage.
    Percent,
    Seconds {
        min: u64,
        max: u64,
    },
    Bytes {
        min: u64,
        max: u64,
    },
    Number {
        min: u64,
        max: u64,
    },
    Decimal {
        min: f64,
        max: f64,
    },
    /// One of a few words, each with what it means.
    Choice(&'static [(&'static str, &'static str)]),
    /// A model id; the dashboard offers the catalog's.
    Model,
    Text,
    Url,
    /// `#rrggbb`.
    Color,
    /// `domain=short` pairs.
    Pairs,
    /// A moment, epoch seconds in the file, picked as "for how long".
    Until,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Setting {
    /// Path into the config file (`scheduler.seven_day_max`).
    pub key: &'static str,
    pub section: &'static str,
    pub name: &'static str,
    /// What it does, in one sentence.
    pub about: &'static str,
    pub kind: Kind,
    pub applies: Applies,
    /// What an empty value means; `None` = it cannot be empty.
    pub unset: Option<&'static str>,
    /// What can go wrong, for a change that is asked about first.
    pub risk: Option<&'static str>,
}

const fn now(
    key: &'static str,
    section: &'static str,
    name: &'static str,
    kind: Kind,
    about: &'static str,
) -> Setting {
    Setting {
        key,
        section,
        name,
        about,
        kind,
        applies: Applies::Now,
        unset: None,
        risk: None,
    }
}

const fn restart(
    key: &'static str,
    section: &'static str,
    name: &'static str,
    kind: Kind,
    about: &'static str,
) -> Setting {
    Setting {
        applies: Applies::Restart,
        ..now(key, section, name, kind, about)
    }
}

impl Setting {
    const fn or(self, unset: &'static str) -> Setting {
        Setting {
            unset: Some(unset),
            ..self
        }
    }

    const fn risky(self, risk: &'static str) -> Setting {
        Setting {
            risk: Some(risk),
            ..self
        }
    }
}

const CODEX_EFFORT: Kind = Kind::Choice(&[
    ("none", ""),
    ("minimal", ""),
    ("low", ""),
    ("medium", ""),
    ("high", ""),
    ("xhigh", ""),
    ("max", ""),
    ("ultra", "the newest models; others use their strongest"),
    ("persistent", "gpt-6.3 only; others use their strongest"),
]);
const GROK_EFFORT: Kind = Kind::Choice(&[
    ("none", ""),
    ("low", ""),
    ("medium", ""),
    ("high", ""),
    ("xhigh", ""),
]);
const GROUPS: Kind = Kind::Choice(&[
    ("claude", ""),
    ("codex", ""),
    ("grok", ""),
    ("openrouter", ""),
    ("gemini", ""),
]);
const DAY: u64 = 86_400;
const URL_RISK: &str = "A wrong address makes every request fail after the restart.";

/// All of them, in the order the screen shows them.
pub const SETTINGS: &[Setting] = &[
    // --- Accounts -------------------------------------------------------
    now(
        "scheduler.mode",
        "Accounts",
        "Choose accounts by",
        Kind::Choice(&[
            ("default", "quota that would expire unused goes first"),
            (
                "round-robin",
                "use one up, then the next; keeps prompt caches",
            ),
        ]),
        "How the next account is picked when the current one cannot serve.",
    )
    .risky("It changes which accounts serve requests from now on."),
    now(
        "scheduler.seven_day_max",
        "Accounts",
        "Stop an account at",
        Kind::Percent,
        "Share of its weekly quota an account may use before another one takes over.",
    ),
    now(
        "scheduler.fable_weekly_max",
        "Accounts",
        "Stop Fable at",
        Kind::Percent,
        "The same limit for the separate weekly Fable quota.",
    ),
    now(
        "scheduler.save_until",
        "Accounts",
        "Save quota",
        Kind::Until,
        "Until then only accounts whose week ends sooner serve; the others keep their quota.",
    )
    .or("off"),
    now(
        "scheduler.usage_max_age_secs",
        "Accounts",
        "Trust a quota reading for",
        Kind::Seconds { min: 5, max: 3_600 },
        "An account whose last reading is older is not used until it is read again.",
    ),
    restart(
        "scheduler.usage_poll_secs",
        "Accounts",
        "Read quotas every",
        Kind::Seconds { min: 30, max: DAY },
        "How often each account's quota is asked for.",
    ),
    restart(
        "scheduler.refresh_ahead_secs",
        "Accounts",
        "Renew logins ahead by",
        Kind::Seconds {
            min: 60,
            max: 30 * DAY,
        },
        "A login with less time left than this is renewed in the background.",
    ),
    restart(
        "proxy.idle_probe.enabled",
        "Accounts",
        "Test idle accounts",
        Kind::Switch,
        "Sends one tiny request to an account whose quota is unknown, so it can be ranked.",
    ),
    restart(
        "proxy.idle_probe.sweep_secs",
        "Accounts",
        "Test them every",
        Kind::Seconds { min: 0, max: DAY },
        "How often idle accounts are looked for. 0 tests only when a request needs one.",
    ),
    restart(
        "proxy.idle_probe.per_account_cooldown_secs",
        "Accounts",
        "Test one at most every",
        Kind::Seconds {
            min: 60,
            max: 7 * DAY,
        },
        "The shortest time between two test requests to the same account.",
    ),
    restart(
        "proxy.idle_probe.stale_after_secs",
        "Accounts",
        "Test again after",
        Kind::Seconds {
            min: 0,
            max: 7 * DAY,
        },
        "Age of a reading after which an idle account is tested again. 0 never repeats it.",
    ),
    // --- Codex ----------------------------------------------------------
    now(
        "codex.default_model",
        "Codex",
        "Model",
        Kind::Model,
        "Used when a request names a model Codex does not have.",
    ),
    now(
        "codex.reasoning_effort",
        "Codex",
        "Effort",
        CODEX_EFFORT,
        "Overrides the effort of every Codex request.",
    )
    .or("what the client asks for"),
    now(
        "codex.fast",
        "Codex",
        "Fast mode",
        Kind::Switch,
        "Asks for the priority tier: quicker answers, more quota used.",
    ),
    now(
        "codex.client_model",
        "Codex",
        "Report the model as",
        Kind::Text,
        "Name shown to Claude Code, which sizes its context window by it.",
    )
    .or("the real model"),
    restart(
        "codex.upstream",
        "Codex",
        "Address",
        Kind::Url,
        "Where Codex requests are sent.",
    )
    .risky(URL_RISK),
    restart(
        "codex.trace",
        "Codex",
        "Write a trace file",
        Kind::Switch,
        "Adds a line per request to codex-trace.jsonl, for looking into token counts.",
    ),
    // --- Grok -----------------------------------------------------------
    now(
        "grok.default_model",
        "Grok",
        "Model",
        Kind::Model,
        "Used when a request names a model Grok does not have.",
    ),
    now(
        "grok.reasoning_effort",
        "Grok",
        "Effort",
        GROK_EFFORT,
        "Overrides the effort of every Grok request.",
    )
    .or("what the client asks for"),
    now(
        "grok.client_model",
        "Grok",
        "Report the model as",
        Kind::Text,
        "Name shown to Claude Code, which sizes its context window by it.",
    )
    .or("the real model"),
    restart(
        "grok.upstream",
        "Grok",
        "Address",
        Kind::Url,
        "Where Grok requests are sent.",
    )
    .risky(URL_RISK),
    restart(
        "grok.trace",
        "Grok",
        "Write a trace file",
        Kind::Switch,
        "Adds a line per request to a trace file.",
    ),
    // --- Gemini ---------------------------------------------------------
    restart(
        "gemini.default_model",
        "Gemini",
        "Model",
        Kind::Model,
        "Used when a request names a model Gemini does not have.",
    ),
    restart(
        "gemini.client_model",
        "Gemini",
        "Report the model as",
        Kind::Text,
        "Name shown to Claude Code, which sizes its context window by it.",
    )
    .or("the real model"),
    restart(
        "gemini.upstream",
        "Gemini",
        "Address",
        Kind::Url,
        "Where Gemini requests are sent.",
    )
    .risky(URL_RISK),
    restart(
        "gemini.user_agent",
        "Gemini",
        "Client version",
        Kind::Text,
        "Google serves newer models only to recent Antigravity versions.",
    ),
    restart(
        "gemini.trace",
        "Gemini",
        "Write a trace file",
        Kind::Switch,
        "Adds a line per request to a trace file.",
    ),
    // --- OpenRouter -----------------------------------------------------
    restart(
        "openrouter.default_model",
        "OpenRouter",
        "Model",
        Kind::Text,
        "What the short name \"or\" stands for.",
    ),
    restart(
        "openrouter.upstream",
        "OpenRouter",
        "Address",
        Kind::Url,
        "Where OpenRouter requests are sent.",
    )
    .risky(URL_RISK),
    // --- Claude Code ----------------------------------------------------
    restart(
        "claude_code.gpt_model_mapping.opus",
        "Claude Code",
        "For Opus, Codex runs",
        Kind::Model,
        "In a GPT session, the model that serves what Claude Code sends to Opus.",
    ),
    restart(
        "claude_code.gpt_model_mapping.sonnet",
        "Claude Code",
        "For Sonnet, Codex runs",
        Kind::Model,
        "In a GPT session, the model that serves what Claude Code sends to Sonnet.",
    ),
    restart(
        "claude_code.gpt_model_mapping.haiku",
        "Claude Code",
        "For Haiku, Codex runs",
        Kind::Model,
        "In a GPT session, the model that serves what Claude Code sends to Haiku.",
    ),
    restart(
        "claude_code.auto_classifier_model",
        "Claude Code",
        "Auto mode checks with",
        Kind::Model,
        "In a GPT session, the model that decides whether a command may run.",
    ),
    restart(
        "proxy.claude_threads",
        "Claude Code",
        "Send only new messages",
        Kind::Choice(&[
            ("subscriptions", "for subscription logins"),
            ("all", "for API keys too"),
            ("any-upstream", "also when the address is not Anthropic's"),
            ("off", "always send the whole conversation"),
        ]),
        "Anthropic keeps the earlier part of a conversation, so uploads stay small.",
    ),
    restart(
        "claude_cli_version",
        "Claude Code",
        "Claude Code version",
        Kind::Text,
        "Version llmux names when it reads reset credits.",
    )
    .or("built in"),
    restart(
        "agy.default_model",
        "Claude Code",
        "Antigravity starts with",
        Kind::Model,
        "The model `llmux run --agy` opens on.",
    )
    .or("the Codex model"),
    // --- Routing --------------------------------------------------------
    now(
        "routing.enabled",
        "Routing",
        "Route by model",
        Kind::Switch,
        "The model a request names decides which provider serves it.",
    )
    .risky("It reroutes the requests that are coming in now."),
    restart(
        "routing.default_group",
        "Routing",
        "Unknown models go to",
        GROUPS,
        "The provider for a request without a model, or with one nobody claims.",
    ),
    restart(
        "routing.on_empty_group",
        "Routing",
        "Provider without accounts",
        Kind::Choice(&[
            ("error", "answer with an error"),
            ("fallback", "let another provider answer"),
        ]),
        "What happens when the right provider has no account set up.",
    ),
    // --- Dashboard ------------------------------------------------------
    now(
        "tui_theme",
        "Dashboard",
        "Colours",
        Kind::Choice(&[
            ("new", "dark violet"),
            ("classic", "the terminal's own colours"),
        ]),
        "Every dashboard attached to this daemon draws in these colours.",
    )
    .or("new"),
    now(
        "quota_display",
        "Dashboard",
        "Quota bars show",
        Kind::Choice(&[("remaining", "what is left"), ("used", "what is used")]),
        "Whether a bar empties or fills as quota is used.",
    ),
    now(
        "show_fable_weekly",
        "Dashboard",
        "Show Fable quota",
        Kind::Switch,
        "Shows the separate weekly Fable quota beside each Claude account.",
    ),
    now(
        "email_anonymous",
        "Dashboard",
        "Hide e-mail addresses",
        Kind::Switch,
        "Shows made-up names, for screenshots and shared screens.",
    ),
    now(
        "tui_effects",
        "Dashboard",
        "Animated names",
        Kind::Switch,
        "Moving colours on the top models and on max effort.",
    ),
    restart(
        "tui_gradient.speed",
        "Dashboard",
        "Animation speed",
        Kind::Decimal {
            min: 0.01,
            max: 10.0,
        },
        "1 is normal, 2 is twice as fast.",
    ),
    restart(
        "tui_gradient.claude",
        "Dashboard",
        "Claude name colour",
        Kind::Color,
        "Base colour of the animated Claude names.",
    ),
    restart(
        "tui_gradient.codex",
        "Dashboard",
        "Codex name colour",
        Kind::Color,
        "Base colour of the animated Codex names.",
    ),
    restart(
        "tui_gradient.max_effort",
        "Dashboard",
        "Max effort colour",
        Kind::Color,
        "Base colour of the word max.",
    )
    .or("rainbow"),
    restart(
        "domain_abbrev",
        "Dashboard",
        "Shorten mail domains",
        Kind::Pairs,
        "Written as example.com=ex, separated by spaces.",
    )
    .or("none"),
    // --- Recording ------------------------------------------------------
    now(
        "raw_io.enabled",
        "Recording",
        "Keep requests and answers",
        Kind::Switch,
        "Stores each request and its answer in full, so they can be opened from Requests.",
    )
    .risky("What people type is written to this machine's disk while it is on."),
    restart(
        "raw_io.hot_days",
        "Recording",
        "Open without unpacking",
        Kind::Number { min: 0, max: 365 },
        "Past days that stay directly readable. Older days are compressed, never deleted.",
    ),
    restart(
        "raw_io.max_body_bytes",
        "Recording",
        "Keep at most",
        Kind::Bytes {
            min: 1_024,
            max: 1 << 30,
        },
        "Longer requests and answers are cut at this size in the record.",
    ),
    // --- Server ---------------------------------------------------------
    restart(
        "upstream",
        "Server",
        "Anthropic address",
        Kind::Url,
        "Where Claude requests are sent.",
    )
    .risky(URL_RISK),
    restart(
        "proxy.port",
        "Server",
        "Port",
        Kind::Number {
            min: 1,
            max: 65_535,
        },
        "Where llmux listens.",
    )
    .risky("Clients that use the old port lose the connection after the restart."),
    restart(
        "proxy.forward_idle_timeout_secs",
        "Server",
        "Give up on silence after",
        Kind::Seconds { min: 5, max: 3_600 },
        "A provider that sends nothing for this long is treated as failed.",
    ),
    restart(
        "proxy.max_request_bytes",
        "Server",
        "Largest request",
        Kind::Bytes {
            min: 65_536,
            max: 1 << 30,
        },
        "Bigger requests are refused.",
    ),
];

/// Parts of the config file that are lists and tables: edited there, or by
/// the command named.
pub const FILE_ONLY: &[(&str, &str)] = &[
    (
        "Model lists per provider",
        "routing.claude_models, routing.codex_models, …",
    ),
    ("Prices", "pricing"),
    ("Pools", "llmux pools"),
    ("Client keys", "llmux key"),
    ("Announcements", "events"),
    ("Remote daemon", "remote"),
];

/// A share of a quota as a person types it, everywhere the same: `98`,
/// `98%` and `0.98` are one value, and `1` is 1 %. Never 0: that would stop
/// everything.
pub fn parse_share(typed: &str) -> Result<f64, String> {
    let (number, percent) = match typed.trim().strip_suffix('%') {
        Some(number) => (number.trim_end(), true),
        None => (typed.trim(), false),
    };
    let n: f64 = number
        .parse()
        .map_err(|_| format!("{typed:?} is not a percentage, like 98"))?;
    let percent = if percent || n >= 1.0 { n } else { n * 100.0 };
    if !(percent > 0.0 && percent <= 100.0) {
        return Err("must be above 0%, up to 100%".into());
    }
    // Rounded, so 99 is stored as 0.99 and not 0.9900000000000001.
    Ok((percent * 1e4).round() / 1e6)
}

pub fn find(key: &str) -> Option<&'static Setting> {
    SETTINGS.iter().find(|s| s.key == key)
}

/// The setting's value inside a config's JSON; `Null` when it is not there.
pub fn value_in(config: &Value, key: &str) -> Value {
    let mut at = config;
    for part in key.split('.') {
        match at.get(part) {
            Some(next) => at = next,
            None => return Value::Null,
        }
    }
    at.clone()
}

/// One setting as the daemon answers it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SettingValue {
    pub key: String,
    /// In the config file now.
    pub value: Value,
    /// What a config without this key gets.
    pub default: Value,
    /// What the running daemon uses. Differs from `value` until a restart.
    pub running: Value,
}

/// `GET /llmux/settings`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SettingsPage {
    #[serde(default)]
    pub config_path: Option<String>,
    pub settings: Vec<SettingValue>,
}

/// `POST /llmux/settings/set`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SetRequest {
    pub key: String,
    /// `null` puts the default back.
    pub value: Value,
}

/// Its answer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SetAck {
    pub key: String,
    pub value: Value,
    /// `false`: stored, and used from the next start.
    pub applied: bool,
}

/// Every setting's value: `stored` is the config file, `running` what the
/// daemon uses now.
pub fn page(stored: &Config, running: &Config, config_path: Option<String>) -> SettingsPage {
    let json = |c: &Config| serde_json::to_value(c).unwrap_or(Value::Null);
    let (stored, running, default) = (json(stored), json(running), json(&Config::default()));
    SettingsPage {
        config_path,
        settings: SETTINGS
            .iter()
            .map(|s| {
                let value = value_in(&stored, s.key);
                SettingValue {
                    key: s.key.to_string(),
                    default: value_in(&default, s.key),
                    running: value_in(&running, s.key),
                    value,
                }
            })
            .collect(),
    }
}

/// `config` with `key` set to `value` (`Null` = its default), or why not, in
/// words for the person who typed it.
pub fn checked(config: &Config, key: &str, value: &Value) -> Result<Config, String> {
    let setting = find(key).ok_or_else(|| format!("{key} is not a setting"))?;
    let value = if value.is_null() && setting.unset.is_none() {
        let default = serde_json::to_value(Config::default()).map_err(|e| e.to_string())?;
        value_in(&default, key)
    } else {
        value.clone()
    };
    if !value.is_null() {
        check(setting, &value)?;
    }
    // Load takes the bare Flash id for the old default and moves it (#348).
    // Picked here it is a choice, so store the spelling load keeps. `value` is
    // the owned one from above, not the `&Value` parameter.
    let value: Value = if key == "gemini.default_model" && value == schema::LEGACY_GEMINI_MODEL {
        Value::from(schema::KEPT_GEMINI_FLASH_MODEL)
    } else {
        value
    };
    let mut json = serde_json::to_value(config).map_err(|e| e.to_string())?;
    put(&mut json, key, value);
    let changed: Config =
        serde_json::from_value(json).map_err(|e| format!("{}: {e}", setting.name))?;
    changed.claude_code.validate()?;
    Ok(changed)
}

/// Set `key` in `json`, making the objects on the way. A `Null` takes the key
/// out: absent is how the file says "not set".
fn put(json: &mut Value, key: &str, value: Value) {
    let (path, last) = key.rsplit_once('.').unwrap_or(("", key));
    let mut at = json;
    for part in path.split('.').filter(|p| !p.is_empty()) {
        if !at.get(part).is_some_and(Value::is_object) {
            at[part] = Value::Object(Default::default());
        }
        at = &mut at[part];
    }
    if let Some(object) = at.as_object_mut() {
        if value.is_null() {
            object.remove(last);
        } else {
            object.insert(last.to_string(), value);
        }
    }
}

/// Whether `value` is one the setting takes.
fn check(setting: &Setting, value: &Value) -> Result<(), String> {
    let whole = |min: u64, max: u64, show: fn(u64) -> String| match value.as_u64() {
        Some(n) if (min..=max).contains(&n) => Ok(()),
        _ => Err(format!("must be from {} to {}", show(min), show(max))),
    };
    let text = || {
        value
            .as_str()
            .filter(|s| !s.trim().is_empty() && !s.chars().any(char::is_control))
            .ok_or_else(|| "must not be empty".to_string())
    };
    match setting.kind {
        Kind::Switch => match value.as_bool() {
            Some(_) => Ok(()),
            None => Err("must be on or off".into()),
        },
        Kind::Percent => match value.as_f64() {
            Some(n) if n > 0.0 && n <= 1.0 => Ok(()),
            _ => Err("must be above 0%, up to 100%".into()),
        },
        Kind::Seconds { min, max } => whole(min, max, seconds_text),
        Kind::Bytes { min, max } => whole(min, max, bytes_text),
        Kind::Number { min, max } => whole(min, max, |n| n.to_string()),
        Kind::Until => match value.as_u64() {
            // Milliseconds would be a date thousands of years off.
            Some(n) if n < 100_000_000_000 => Ok(()),
            _ => Err("must be a time in seconds".into()),
        },
        Kind::Decimal { min, max } => match value.as_f64() {
            Some(n) if (min..=max).contains(&n) => Ok(()),
            _ => Err(format!("must be from {min} to {max}")),
        },
        Kind::Choice(options) => {
            if value
                .as_str()
                .is_some_and(|v| options.iter().any(|(o, _)| *o == v))
            {
                return Ok(());
            }
            let words: Vec<&str> = options.iter().map(|(o, _)| *o).collect();
            Err(format!("must be one of {}", words.join(", ")))
        }
        Kind::Model | Kind::Text => text().map(|_| ()),
        Kind::Color => {
            let hex = text()?.strip_prefix('#').unwrap_or_default();
            if hex.len() == 6 && hex.chars().all(|c| c.is_ascii_hexdigit()) {
                Ok(())
            } else {
                Err("must look like #ff79c6".into())
            }
        }
        Kind::Url => {
            // Parsed, not matched by its start: an address without a host
            // would make every request fail.
            let url = reqwest::Url::parse(text()?).map_err(|e| format!("not an address: {e}"))?;
            if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
                return Err("must be an http or https address".into());
            }
            Ok(())
        }
        Kind::Pairs => {
            let word = |s: &str| !s.trim().is_empty() && !s.chars().any(char::is_control);
            match value.as_object() {
                Some(map)
                    if map
                        .iter()
                        .all(|(k, v)| word(k) && v.as_str().is_some_and(word)) =>
                {
                    Ok(())
                }
                _ => Err("must be pairs like example.com=ex".into()),
            }
        }
    }
}

/// `90` → `1m 30s`, `3600` → `1h`: the largest units, zeros left out.
pub fn seconds_text(secs: u64) -> String {
    let parts = [
        (secs / DAY, "d"),
        (secs % DAY / 3_600, "h"),
        (secs % 3_600 / 60, "m"),
        (secs % 60, "s"),
    ];
    let text: Vec<String> = parts
        .iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, unit)| format!("{n}{unit}"))
        .collect();
    if text.is_empty() {
        "0s".into()
    } else {
        text.join(" ")
    }
}

/// `67108864` → `64 MB`, in units of 1024.
pub fn bytes_text(bytes: u64) -> String {
    for (size, unit) in [(1u64 << 30, "GB"), (1 << 20, "MB"), (1 << 10, "KB")] {
        if bytes >= size {
            let n = bytes as f64 / size as f64;
            let n = format!("{n:.1}");
            return format!("{} {unit}", n.strip_suffix(".0").unwrap_or(&n));
        }
    }
    format!("{bytes} B")
}

impl Setting {
    /// The value as the screen writes it.
    pub fn show(&self, value: &Value, now_secs: u64) -> String {
        if value.is_null() {
            return self.unset.unwrap_or("not set").to_string();
        }
        match self.kind {
            Kind::Switch => if value.as_bool() == Some(true) {
                "on"
            } else {
                "off"
            }
            .into(),
            Kind::Percent => value.as_f64().map_or_else(String::new, |n| {
                let n = format!("{:.1}", n * 100.0);
                format!("{}%", n.strip_suffix(".0").unwrap_or(&n))
            }),
            Kind::Seconds { .. } => value.as_u64().map_or_else(String::new, seconds_text),
            Kind::Bytes { .. } => value.as_u64().map_or_else(String::new, bytes_text),
            Kind::Until => match value.as_u64() {
                Some(until) if until > now_secs => {
                    format!("on, {} left", seconds_text((until - now_secs) / 60 * 60))
                }
                _ => "off".into(),
            },
            Kind::Pairs => {
                let pairs: Vec<String> = value
                    .as_object()
                    .into_iter()
                    .flatten()
                    .map(|(k, v)| format!("{k}={}", v.as_str().unwrap_or_default()))
                    .collect();
                if pairs.is_empty() {
                    "none".into()
                } else {
                    pairs.join(" ")
                }
            }
            _ => match value {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            },
        }
    }

    /// The value a person typed, or why it is not one. An empty line unsets
    /// what can be unset.
    pub fn parse(&self, typed: &str) -> Result<Value, String> {
        let typed = typed.trim();
        if typed.is_empty() {
            return match self.unset {
                Some(_) => Ok(Value::Null),
                None => Err("must not be empty".into()),
            };
        }
        let value = match self.kind {
            Kind::Switch => match typed {
                "on" | "true" | "yes" => Value::Bool(true),
                "off" | "false" | "no" => Value::Bool(false),
                _ => return Err("must be on or off".into()),
            },
            Kind::Percent => {
                serde_json::json!(parse_share(typed)?)
            }
            Kind::Seconds { .. } => parse_seconds(typed)
                .ok_or("must be a time, like 90s, 5m or 2h")?
                .into(),
            Kind::Bytes { .. } => parse_bytes(typed)
                .ok_or("must be a size, like 64 MB")?
                .into(),
            // Offered as a list of lengths, never typed.
            Kind::Until => return Err("is picked from a list".into()),
            Kind::Number { .. } => typed
                .parse::<u64>()
                .map_err(|_| "must be a whole number".to_string())?
                .into(),
            Kind::Decimal { .. } => serde_json::json!(typed
                .parse::<f64>()
                .map_err(|_| "must be a number".to_string())?),
            Kind::Pairs => {
                let mut pairs = serde_json::Map::new();
                for pair in typed.split([' ', ',']).filter(|p| !p.is_empty()) {
                    match pair.split_once('=') {
                        Some((k, v)) if !k.is_empty() && !v.is_empty() => {
                            pairs.insert(k.to_string(), v.into());
                        }
                        _ => return Err("must be pairs like example.com=ex".into()),
                    }
                }
                Value::Object(pairs)
            }
            Kind::Choice(_) | Kind::Model | Kind::Text | Kind::Url | Kind::Color => typed.into(),
        };
        check(self, &value)?;
        Ok(value)
    }
}

/// `90`, `90s`, `5m`, `1h 30m`, `2d` → seconds.
fn parse_seconds(typed: &str) -> Option<u64> {
    let (mut total, mut number, mut any) = (0u64, String::new(), false);
    for c in typed.chars().filter(|c| !c.is_whitespace()) {
        if c.is_ascii_digit() {
            number.push(c);
            continue;
        }
        let unit = match c.to_ascii_lowercase() {
            's' => 1,
            'm' => 60,
            'h' => 3_600,
            'd' => DAY,
            _ => return None,
        };
        total = total.checked_add(number.parse::<u64>().ok()?.checked_mul(unit)?)?;
        number.clear();
        any = true;
    }
    if number.is_empty() {
        return any.then_some(total);
    }
    total.checked_add(number.parse().ok()?)
}

/// `65536`, `64 MB`, `1.5gb` → bytes, in units of 1024.
fn parse_bytes(typed: &str) -> Option<u64> {
    let lower = typed.to_ascii_lowercase();
    let split = lower
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(lower.len());
    let (number, unit) = lower.split_at(split);
    let unit: u64 = match unit.trim() {
        "" | "b" => 1,
        "k" | "kb" | "kib" => 1 << 10,
        "m" | "mb" | "mib" => 1 << 20,
        "g" | "gb" | "gib" => 1 << 30,
        _ => return None,
    };
    let bytes = number.parse::<f64>().ok()? * unit as f64;
    (bytes.is_finite() && bytes >= 0.0).then_some(bytes.round() as u64)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;

    /// A value the setting takes that is not its default.
    pub(crate) fn another(s: &Setting, config: &Config) -> Value {
        match s.kind {
            Kind::Switch => {
                let json = serde_json::to_value(config).expect("json");
                json!(value_in(&json, s.key) != json!(true))
            }
            Kind::Percent => json!(0.5),
            Kind::Seconds { min, .. } => json!(min + 61),
            Kind::Bytes { min, .. } => json!(min + 1),
            Kind::Number { min, .. } => json!(min + 7),
            Kind::Decimal { .. } => json!(2.5),
            Kind::Choice(options) => json!(options[options.len() - 1].0),
            Kind::Model => json!("gpt-6-luna"),
            Kind::Text => json!("something"),
            Kind::Url => json!("https://example.com/v1"),
            Kind::Color => json!("#102030"),
            Kind::Pairs => json!({"example.com": "ex"}),
            Kind::Until => json!(1_800_000_000u64),
        }
    }

    fn setting(key: &str) -> &'static Setting {
        find(key).expect(key)
    }

    /// Each key names a real place in the config: its default, set through
    /// the same path a change takes, changes nothing. A key that was mistyped
    /// here, or renamed in the schema, would be dropped by the load.
    #[test]
    fn every_setting_is_a_real_key_of_the_config() {
        let config = Config::default();
        for s in SETTINGS {
            let other = another(s, &config);
            let changed = checked(&config, s.key, &other)
                .unwrap_or_else(|e| panic!("{} refused {other}: {e}", s.key));
            let stored = serde_json::to_value(&changed).expect("json");
            assert_eq!(value_in(&stored, s.key), other, "{} was stored", s.key);
            let back = checked(&changed, s.key, &Value::Null).expect("back to default");
            assert_eq!(
                serde_json::to_value(&back).expect("json"),
                serde_json::to_value(&config).expect("json"),
                "{} went back to its default and touched nothing else",
                s.key
            );
        }
    }

    /// A field of the config that is neither a setting nor named here fails
    /// this test, and a new field does not compile until it is listed.
    #[test]
    fn every_field_of_the_config_is_a_setting_or_is_left_out_on_purpose() {
        use crate::config::schema::{
            AgyConfig, ClaudeCodeConfig, CodexConfig, GeminiConfig, GptModelMapping, GrokConfig,
            IdleProbeConfig, OpenRouterConfig, ProxyConfig, RawIoConfig, RemoteConfig,
            RoutingConfig, SchedulerConfig, TuiGradient,
        };
        /// The names of all fields of a struct: no `..`, so none is missed.
        macro_rules! fields {
            ($found:ident, $prefix:literal, $of:ident, $ty:ident { $($field:ident),* $(,)? }) => {
                let $ty { $($field: _),* } = $of;
                $found.extend([$(concat!($prefix, stringify!($field))),*]);
            };
        }
        // Lists, tables and structs of their own.
        const TABLES: &[&str] = &[
            "proxy",
            "codex",
            "claude_code",
            "grok",
            "openrouter",
            "gemini",
            "agy",
            "scheduler",
            "routing",
            "raw_io",
            "tui_gradient",
            "remote",
            "proxy.idle_probe",
            "claude_code.gpt_model_mapping",
        ];
        const LEFT_OUT: &[(&str, &str)] = &[
            ("version", "llmux writes it"),
            ("pricing", "FILE_ONLY"),
            ("paused_accounts", "`p` on Accounts"),
            ("account_limits", "`L` on Accounts"),
            ("events", "FILE_ONLY"),
            ("client_keys", "FILE_ONLY"),
            ("pools", "FILE_ONLY"),
            ("account_pools", "`d` on Accounts"),
            ("key_pools", "FILE_ONLY"),
            ("default_pools", "FILE_ONLY"),
            ("accounts", "Accounts"),
            ("proxy.api_key", "secret"),
            ("remote.host", "FILE_ONLY"),
            ("remote.port", "FILE_ONLY"),
            ("remote.api_key", "secret"),
            ("codex.token_url", "for tests"),
            ("gemini.token_url", "for tests"),
            ("gemini.client_id", "the login's identity"),
            ("gemini.client_secret", "secret"),
            ("routing.claude_models", "FILE_ONLY"),
            ("routing.codex_models", "FILE_ONLY"),
            ("routing.grok_models", "FILE_ONLY"),
            ("routing.openrouter_models", "FILE_ONLY"),
            ("routing.gemini_models", "FILE_ONLY"),
            ("raw_io.retention_days", "llmux never deletes"),
            ("raw_io.legacy_import", "set by the import itself"),
        ];
        let config = Config::default();
        let (proxy, codex, code, grok) = (
            &config.proxy,
            &config.codex,
            &config.claude_code,
            &config.grok,
        );
        let (openrouter, gemini, agy) = (&config.openrouter, &config.gemini, &config.agy);
        let (scheduler, routing, raw_io) = (&config.scheduler, &config.routing, &config.raw_io);
        let (gradient, remote) = (&config.tui_gradient, &config.remote);
        let (probe, mapping) = (&proxy.idle_probe, &code.gpt_model_mapping);
        let mut found: Vec<&str> = Vec::new();
        let whole = &config;
        fields!(
            found,
            "",
            whole,
            Config {
                version,
                proxy,
                upstream,
                codex,
                claude_code,
                grok,
                openrouter,
                gemini,
                agy,
                scheduler,
                routing,
                pricing,
                raw_io,
                email_anonymous,
                tui_effects,
                tui_theme,
                claude_cli_version,
                tui_gradient,
                show_fable_weekly,
                domain_abbrev,
                quota_display,
                paused_accounts,
                account_limits,
                events,
                remote,
                client_keys,
                pools,
                account_pools,
                key_pools,
                default_pools,
                accounts
            }
        );
        fields!(
            found,
            "proxy.",
            proxy,
            ProxyConfig {
                port,
                api_key,
                forward_idle_timeout_secs,
                max_request_bytes,
                idle_probe,
                claude_threads
            }
        );
        fields!(
            found,
            "codex.",
            codex,
            CodexConfig {
                upstream,
                token_url,
                default_model,
                client_model,
                fast,
                reasoning_effort,
                trace
            }
        );
        fields!(
            found,
            "claude_code.",
            code,
            ClaudeCodeConfig {
                gpt_model_mapping,
                auto_classifier_model
            }
        );
        fields!(
            found,
            "grok.",
            grok,
            GrokConfig {
                upstream,
                default_model,
                client_model,
                reasoning_effort,
                trace
            }
        );
        fields!(
            found,
            "openrouter.",
            openrouter,
            OpenRouterConfig {
                upstream,
                default_model
            }
        );
        fields!(
            found,
            "gemini.",
            gemini,
            GeminiConfig {
                upstream,
                default_model,
                client_model,
                user_agent,
                token_url,
                client_id,
                client_secret,
                trace
            }
        );
        fields!(found, "agy.", agy, AgyConfig { default_model });
        fields!(
            found,
            "scheduler.",
            scheduler,
            SchedulerConfig {
                seven_day_max,
                usage_poll_secs,
                usage_max_age_secs,
                refresh_ahead_secs,
                fable_weekly_max,
                mode,
                save_until
            }
        );
        fields!(
            found,
            "routing.",
            routing,
            RoutingConfig {
                enabled,
                claude_models,
                codex_models,
                grok_models,
                openrouter_models,
                gemini_models,
                default_group,
                on_empty_group
            }
        );
        fields!(
            found,
            "raw_io.",
            raw_io,
            RawIoConfig {
                enabled,
                retention_days,
                hot_days,
                legacy_import,
                max_body_bytes
            }
        );
        fields!(
            found,
            "tui_gradient.",
            gradient,
            TuiGradient {
                speed,
                claude,
                codex,
                max_effort
            }
        );
        fields!(
            found,
            "remote.",
            remote,
            RemoteConfig {
                host,
                port,
                api_key
            }
        );
        fields!(
            found,
            "proxy.idle_probe.",
            probe,
            IdleProbeConfig {
                enabled,
                per_account_cooldown_secs,
                sweep_secs,
                stale_after_secs
            }
        );
        fields!(
            found,
            "claude_code.gpt_model_mapping.",
            mapping,
            GptModelMapping {
                opus,
                sonnet,
                haiku
            }
        );
        for field in &found {
            let ways = [
                find(field).is_some(),
                TABLES.contains(field),
                LEFT_OUT.iter().any(|(key, _)| key == field),
            ];
            assert_eq!(
                ways.iter().filter(|w| **w).count(),
                1,
                "{field}: a setting, a table or left out with a reason"
            );
        }
    }

    #[test]
    fn a_number_that_is_none_is_refused() {
        let speed = setting("tui_gradient.speed");
        for typed in ["nan", "inf", "-inf", "fast"] {
            assert!(speed.parse(typed).is_err(), "{typed}");
        }
    }

    #[test]
    fn a_pair_needs_two_printable_words() {
        let config = Config::default();
        let set = |value| checked(&config, "domain_abbrev", &value);
        assert!(set(json!({"example.com": "ex"})).is_ok());
        assert!(set(json!({})).is_ok(), "none at all");
        for bad in [
            json!({"": "x"}),
            json!({"example.com": ""}),
            json!({"example.com": "e\u{1b}[2J"}),
            json!({"example.com": 1}),
        ] {
            assert!(set(bad.clone()).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_share_reads_the_same_however_it_is_typed() {
        for typed in ["98", "98%", " 98 % ", "0.98"] {
            assert_eq!(parse_share(typed), Ok(0.98), "{typed}");
        }
        assert_eq!(parse_share("1%"), Ok(0.01));
        assert_eq!(parse_share("1"), Ok(0.01), "as 2 is 2 %");
        for typed in ["0", "0%", "101", "-5", "", "x", "NaN"] {
            assert!(parse_share(typed).is_err(), "{typed}");
        }
    }

    #[test]
    fn keys_are_unique_and_sections_do_not_split() {
        let mut seen = std::collections::HashSet::new();
        let mut sections: Vec<&str> = Vec::new();
        for s in SETTINGS {
            assert!(seen.insert(s.key), "{} twice", s.key);
            if sections.last() != Some(&s.section) {
                assert!(!sections.contains(&s.section), "{} is split", s.section);
                sections.push(s.section);
            }
        }
    }

    /// No secret is a setting: values go to every attached dashboard.
    #[test]
    fn no_setting_is_a_secret() {
        for s in SETTINGS {
            for word in ["api_key", "secret", "token", "client_id", "accounts"] {
                assert!(!s.key.contains(word), "{} looks like a credential", s.key);
            }
        }
    }

    #[test]
    fn what_a_person_types_is_read_and_what_is_shown_reads_back() {
        let ceiling = setting("scheduler.seven_day_max");
        assert_eq!(ceiling.parse("98"), Ok(json!(0.98)));
        assert_eq!(ceiling.parse("99 %"), Ok(json!(0.99)));
        assert_eq!(ceiling.show(&json!(0.985), 0), "98.5%");
        assert!(ceiling.parse("140").is_err());
        assert!(ceiling.parse("").is_err(), "a ceiling cannot be empty");

        let silence = setting("proxy.forward_idle_timeout_secs");
        assert_eq!(silence.parse("2m"), Ok(json!(120)));
        assert_eq!(silence.parse("1m 30s"), Ok(json!(90)));
        assert_eq!(silence.parse("90"), Ok(json!(90)));
        assert_eq!(silence.show(&json!(90), 0), "1m 30s");
        assert_eq!(
            silence.parse("3h"),
            Err("must be from 5s to 1h".into()),
            "the range is in the answer"
        );

        let size = setting("proxy.max_request_bytes");
        assert_eq!(size.parse("64 MB"), Ok(json!(67_108_864)));
        assert_eq!(size.show(&json!(67_108_864), 0), "64 MB");
        assert!(size.parse("12 parsecs").is_err());

        let effort = setting("codex.reasoning_effort");
        assert_eq!(effort.parse(""), Ok(Value::Null));
        assert_eq!(effort.show(&Value::Null, 0), "what the client asks for");
        assert!(effort.parse("turbo").is_err());

        let short = setting("domain_abbrev");
        assert_eq!(
            short.parse("example.com=ex 2lab.ai=2l"),
            Ok(json!({"example.com": "ex", "2lab.ai": "2l"}))
        );
        assert!(setting("upstream").parse("http://").is_err());
        assert!(setting("tui_gradient.claude").parse("pink").is_err());

        let save = setting("scheduler.save_until");
        assert_eq!(save.show(&json!(7_300), 100), "on, 2h left");
        assert_eq!(save.show(&json!(50), 100), "off", "it has passed");
    }

    /// The page tells a stored change that waits for a restart from one that
    /// runs, and carries no other part of the config.
    #[test]
    fn the_page_shows_what_waits_for_a_restart() {
        let running = Config::default();
        let stored = checked(&running, "proxy.port", &json!(4000)).expect("port");
        let page = page(&stored, &running, None);
        let row = |key: &str| page.settings.iter().find(|s| s.key == key).expect("row");
        assert_eq!(row("proxy.port").value, json!(4000));
        assert_eq!(row("proxy.port").running, json!(3456));
        assert_eq!(row("codex.fast").value, row("codex.fast").running);
        assert_eq!(page.settings.len(), SETTINGS.len());
    }

    #[test]
    fn an_unknown_key_and_a_wrong_type_are_refused() {
        let config = Config::default();
        assert!(checked(&config, "proxy.api_key", &json!("x")).is_err());
        assert!(checked(&config, "accounts", &json!([])).is_err());
        assert!(checked(&config, "codex.fast", &json!("yes")).is_err());
        assert!(checked(
            &config,
            "claude_code.gpt_model_mapping.opus",
            &json!("nope")
        )
        .is_err());
    }
}
