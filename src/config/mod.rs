//! Load/save of `~/.config/llmux.json` — atomic writes, 0600 perms, and
//! read-merge-write so server and CLI can edit concurrently.

pub mod migrate;
pub mod schema;
mod unknown;

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

pub use schema::{
    default_domain_abbrev, default_fable_weekly_max, normalize_pool_order, AccountConfig,
    AccountCredential, AccountLimits, AccountPool, AgyConfig, ClaudeThreads, ClientKey,
    ClientKeyKind, CodexConfig, Config, EventBanner, GeminiConfig, GrokConfig, IdleProbeConfig,
    OpenRouterConfig, PoolConfig, ProxyConfig, QuotaDisplay, RawIoConfig, RemoteConfig,
    RetiredDigest, RoutingConfig, SchedulerConfig, SchedulerMode, TuiGradient, TuiTheme, Upsert,
    DEFAULT_CODEX_TOKEN_URL, DEFAULT_MAX_REQUEST_BYTES, DEFAULT_PORT, DEFAULT_UPSTREAM,
};

/// Environment variable overriding the config file location.
pub const CONFIG_ENV: &str = "LLMUX_CONFIG";

/// Prefix of auto-generated proxy api keys.
const API_KEY_PREFIX: &str = "lm-";

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("config io error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("config parse error: {0}")]
    Parse(#[from] serde_json::Error),
    #[error("unsupported config version {0}")]
    UnsupportedVersion(u32),
    #[error("could not determine config directory")]
    NoConfigDir,
    #[error("no config path — persistence unavailable")]
    PersistenceUnavailable,
    #[error("invalid import data: {0}")]
    Invalid(String),
    #[error("account name or identity already exists")]
    AccountConflict,
    #[error("provider settings changed during sign-in")]
    ProviderChanged,
}

fn io_err(path: &Path, source: std::io::Error) -> ConfigError {
    ConfigError::Io {
        path: path.to_path_buf(),
        source,
    }
}

/// Resolve the config path: `$LLMUX_CONFIG` if set, else
/// `$XDG_CONFIG_HOME/llmux.json`, else `~/.config/llmux.json`.
///
/// Deliberately NOT `dirs::config_dir()`: on macOS that is
/// `~/Library/Application Support`, but the contract (FR2, teamclaude
/// compatibility) is `~/.config` on every Unix platform.
pub fn config_path() -> Result<PathBuf, ConfigError> {
    if let Some(path) = std::env::var_os(CONFIG_ENV) {
        if !path.is_empty() {
            return Ok(PathBuf::from(path));
        }
    }
    xdg_config_dir()
        .map(|dir| dir.join("llmux.json"))
        .ok_or(ConfigError::NoConfigDir)
}

/// `$XDG_CONFIG_HOME` when set and non-empty, else `~/.config`.
pub(crate) fn xdg_config_dir() -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
        if !xdg.is_empty() {
            return Some(PathBuf::from(xdg));
        }
    }
    dirs::home_dir().map(|home| home.join(".config"))
}

/// One-time `teamagent` → `llmux` config adoption. When the config is resolved
/// from the DEFAULT location (no `$LLMUX_CONFIG` override) and `llmux.json` does
/// not yet exist but the previous tool's `teamagent.json` sits beside it, copy
/// it across so a renamed install keeps its accounts. The original is left in
/// place as a fallback — copy, never move.
///
/// TODO(remove after public uptake): drop once installs have migrated.
fn adopt_legacy_config_if_needed() -> Result<(), ConfigError> {
    if std::env::var_os(CONFIG_ENV).is_some_and(|v| !v.is_empty()) {
        return Ok(()); // explicit override path: never adopt implicitly
    }
    match xdg_config_dir() {
        Some(dir) => adopt_legacy_in_dir(&dir),
        None => Ok(()),
    }
}

/// Byte-for-byte copy `teamagent.json` → `llmux.json` in `dir`, but only when
/// the new file is absent and the legacy one is present. Idempotent.
fn adopt_legacy_in_dir(dir: &Path) -> Result<(), ConfigError> {
    let new = dir.join("llmux.json");
    let legacy = dir.join("teamagent.json");
    if new.exists() || !legacy.exists() {
        return Ok(());
    }
    let raw = fs::read(&legacy).map_err(|e| io_err(&legacy, e))?;
    fs::create_dir_all(dir).map_err(|e| io_err(dir, e))?;
    let tmp = dir.join(format!(
        ".llmux.json.tmp.{}.{}",
        std::process::id(),
        ulid::Ulid::new()
    ));
    if let Err(err) = write_tmp_and_rename(&tmp, &new, &raw) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    tracing::info!(
        from = %legacy.display(),
        to = %new.display(),
        "adopted legacy teamagent.json into llmux.json"
    );
    Ok(())
}

/// Load the config from [`config_path`]. A missing file yields
/// `Config::default()` (first run); nothing is written — use
/// [`load_or_init`] to also create the file with a fresh api key.
pub fn load() -> Result<Config, ConfigError> {
    adopt_legacy_config_if_needed()?;
    load_path(&config_path()?)
}

/// Codex ids the ChatGPT-account backend no longer serves. `gpt-5.5` left the
/// catalog on 2026-11-19 (#309; the backend answers 400 since 2026-10-14).
const RETIRED_CODEX_MODELS: &[&str] = &["gpt-5.5"];

fn is_retired_codex_model(value: &str) -> bool {
    let value = value.trim().to_ascii_lowercase();
    let base = value.strip_suffix("[1m]").unwrap_or(&value);
    RETIRED_CODEX_MODELS.contains(&base)
}

/// Retired-codex-model migration (#309, 2026-11-19). A config may name
/// `gpt-5.5` where llmux picks a codex model: `codex.default_model` defaulted
/// to it from 2026-06-13 to 2026-07-10 and is always written out, and the
/// `claude_code` mapping accepted it while it was a catalog row. The backend
/// rejects it, and the `claude_code` check now refuses a non-catalog id, so
/// such a config would stop loading. Each such field moves to its default
/// BEFORE validation; any other value is kept verbatim.
fn heal_retired_codex_models(config: &mut Config) {
    if is_retired_codex_model(&config.codex.default_model) {
        config.codex.default_model = schema::CodexConfig::default().default_model;
    }
    let defaults = schema::ClaudeCodeConfig::default();
    let mapping = &mut config.claude_code.gpt_model_mapping;
    for (value, default) in [
        (&mut mapping.opus, &defaults.gpt_model_mapping.opus),
        (&mut mapping.sonnet, &defaults.gpt_model_mapping.sonnet),
        (&mut mapping.haiku, &defaults.gpt_model_mapping.haiku),
        (
            &mut config.claude_code.auto_classifier_model,
            &defaults.auto_classifier_model,
        ),
    ] {
        if is_retired_codex_model(value) {
            *value = default.clone();
        }
    }
}

/// Pool orders (`.prd/28-account-lending-and-key-pools.md` rule 2): `shared`
/// is always walked last, exactly once, so a hand-edited `shared` or a
/// duplicate in `default_pools` / a `key_pools` value is dropped on load. A key
/// whose list normalizes to empty keeps its (empty) entry: that still means
/// "no extra pools", not "use `default_pools`".
fn normalize_pool_orders(config: &mut Config) {
    config.default_pools = normalize_pool_order(&config.default_pools);
    for order in config.key_pools.values_mut() {
        *order = normalize_pool_order(order);
    }
}

/// [`load`] against an explicit path.
pub fn load_path(path: &Path) -> Result<Config, ConfigError> {
    let raw = match fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Config::default());
        }
        Err(err) => return Err(io_err(path, err)),
    };
    let mut config: Config = serde_json::from_str(&raw)?;
    heal_retired_codex_models(&mut config);
    config
        .claude_code
        .validate()
        .map_err(ConfigError::Invalid)?;
    if config.version != 1 {
        return Err(ConfigError::UnsupportedVersion(config.version));
    }
    normalize_pool_orders(&mut config);
    // Idle-probe always-on migration (#45). Pre-#45 builds serialized the OLD
    // conservative default triple — enabled=false, cooldown=3600, sweep=0 — for
    // every user who never touched the block, so a live config carrying EXACTLY
    // that triple is indistinguishable from "unset". Treat it as unset and adopt
    // the new always-on defaults, otherwise the stale serialized value would
    // pin probing off forever. Any OTHER combination is an operator's explicit
    // choice and is kept verbatim: an operator opting out post-upgrade sets
    // enabled=false with a non-default cooldown or a non-zero sweep, which no
    // longer matches this triple.
    const LEGACY_IDLE_PROBE_DEFAULT: IdleProbeConfig = IdleProbeConfig {
        enabled: false,
        per_account_cooldown_secs: 3600,
        sweep_secs: 0,
        // Field postdates the pre-#45 era; absent from old files, it always
        // deserializes to its serde default — include that value here so the
        // legacy triple still reads as "unset".
        stale_after_secs: 900,
    };
    // Same migration for the #45-era always-on default (enabled, 3600, 3600):
    // users who never touched the block carry exactly it, and would otherwise
    // stay pinned to the hourly cadence instead of the 15-min cold-refresh
    // defaults (Z 2026-07-15).
    const LEGACY_IDLE_PROBE_HOURLY_DEFAULT: IdleProbeConfig = IdleProbeConfig {
        enabled: true,
        per_account_cooldown_secs: 3600,
        sweep_secs: 3600,
        stale_after_secs: 900,
    };
    if config.proxy.idle_probe == LEGACY_IDLE_PROBE_DEFAULT
        || config.proxy.idle_probe == LEGACY_IDLE_PROBE_HOURLY_DEFAULT
    {
        config.proxy.idle_probe = IdleProbeConfig::default();
    }
    // OpenRouter default-pin migration (#243, sweep 2026-11-18). Every config
    // written before the roll serialized the old default `stealth/ox-alpha`,
    // so a persisted RETIRED slug reads as "unset" — and OpenRouter no longer
    // serves it, so keeping it could only make every bare `or` request fail.
    // Adopt the current default. A live slug is an operator's choice and is
    // kept verbatim.
    // Matched the way the provider reads a pin: trimmed, lowercased, and in
    // either the wire slug (`stealth/ox-alpha`) or the advertised id
    // (`or-ox-alpha`) spelling.
    if crate::catalog::is_retired_openrouter_pin(&config.openrouter.default_model) {
        config.openrouter.default_model = crate::catalog::OPENROUTER_DEFAULT_PIN.to_string();
    }
    // Gemini User-Agent migration (sweep 2026-11-21, #244). Every config
    // written before the bump serialized the old default hub identity
    // (`antigravity/hub/2.23.1`), so a persisted value EXACTLY equal to it
    // reads as "unset" — and Cloud Code reportedly hides the Gemini 4 ids
    // from hub versions below 2.29. Adopt the current default. Any other
    // value is an operator's choice and is kept verbatim (same rule as the
    // OpenRouter pin migration above).
    if config.gemini.user_agent == schema::LEGACY_GEMINI_USER_AGENT {
        config.gemini.user_agent = schema::DEFAULT_GEMINI_USER_AGENT.to_string();
    }
    // Gemini default-model migration (sweep 2026-12-27, #348). Same rule:
    // every config written before the move serialized the old default
    // `gemini-3.8-flash-high`, which Google lists for Enterprise plans only
    // (the owner's Plus account answered 404 on it, 2026-12-22). A persisted
    // value EXACTLY equal to it reads as "unset". An Enterprise operator who
    // wants Flash there writes `gemini-3.8-flash-high[1m]`, the same upstream
    // model; the Settings screen stores that spelling by itself.
    if config.gemini.default_model == schema::LEGACY_GEMINI_MODEL {
        config.gemini.default_model = schema::DEFAULT_GEMINI_MODEL.to_string();
    }
    // Demo mode: swap account identities for stable fakes at the source so every
    // surface (dashboard, logs, status) shows the alias. Credentials are keyed
    // by token/uuid, not name, so they keep working.
    if crate::demo::enabled() {
        alias_account_names(&mut config, crate::demo::alias_always);
    }
    Ok(config)
}

/// Demo mode's load-time substitution: every account name through `alias`,
/// and the `account_pools` keys with them (they are account names, so the
/// assignments keep matching).
fn alias_account_names(config: &mut Config, alias: impl Fn(&str) -> String) {
    for account in &mut config.accounts {
        account.name = alias(&account.name);
    }
    config.account_pools = std::mem::take(&mut config.account_pools)
        .into_iter()
        .map(|(name, entry)| (alias(&name), entry))
        .collect();
}

/// Load the config, creating it on first run: when the file does not exist,
/// a default config with a freshly generated proxy api key is written
/// (mode 0600) and returned.
pub fn load_or_init() -> Result<Config, ConfigError> {
    adopt_legacy_config_if_needed()?;
    load_or_init_path(&config_path()?)
}

/// [`load_or_init`] against an explicit path.
pub fn load_or_init_path(path: &Path) -> Result<Config, ConfigError> {
    if path.exists() {
        let mut config = load_path(path)?;
        // Admin-0 self-heal (multi-tenant #22 review MUST-FIX): since the
        // control plane requires an admin credential EVEN on loopback, a
        // pre-existing config with `api_key: null` and no active admin client
        // key would boot a daemon whose entire `/llmux/*` surface is 403 with
        // no in-band recovery (key issuance sits behind the same gate). Mint
        // and persist the shared admin key here — the same one first-run
        // would have created — so an admin credential always exists.
        let has_admin_client_key = config.client_keys.iter().any(|k| {
            matches!(k.kind, schema::ClientKeyKind::Admin)
                && !k.suspended
                && k.revoked_at_ms.is_none()
        });
        if config.proxy.api_key.is_none() && !has_admin_client_key {
            config.proxy.api_key = Some(generate_api_key());
            save_path(path, &config)?;
            tracing::warn!(
                path = %path.display(),
                "no admin credential in config — generated proxy.api_key so \
                 the control plane stays reachable"
            );
        }
        return Ok(config);
    }
    let mut config = Config::default();
    config.proxy.api_key = Some(generate_api_key());
    save_path(path, &config)?;
    tracing::info!(path = %path.display(), "created config");
    Ok(config)
}

/// Atomically persist `config` (write temp file mode 0600 in the same
/// directory, fsync, then rename over the target).
pub fn save(config: &Config) -> Result<(), ConfigError> {
    save_path(&config_path()?, config)
}

/// [`save`] against an explicit path. Keys of the file that this version does
/// not know stay in it ([`unknown`]).
pub fn save_path(path: &Path, config: &Config) -> Result<(), ConfigError> {
    config
        .claude_code
        .validate()
        .map_err(ConfigError::Invalid)?;
    // Demo mode loads aliased account names; never let those reach disk.
    if crate::demo::enabled() {
        tracing::debug!("LLMUX_DEMO_MODE: config save suppressed");
        return Ok(());
    }
    let dir = match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => {
            fs::create_dir_all(dir).map_err(|e| io_err(dir, e))?;
            dir.to_path_buf()
        }
        _ => PathBuf::from("."),
    };

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("llmux.json");
    let tmp = dir.join(format!(
        ".{file_name}.tmp.{}.{}",
        std::process::id(),
        ulid::Ulid::new()
    ));

    // Never over a file that cannot be read: it may hold accounts, and what
    // this version would drop from it is not known.
    let kept = match fs::read_to_string(path) {
        Ok(file) => unknown::keep(&file, config)?,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return Err(io_err(path, err)),
    };
    let mut data = match &kept {
        Some(merged) => serde_json::to_vec_pretty(merged)?,
        None => serde_json::to_vec_pretty(config)?,
    };
    data.push(b'\n');

    let result = write_tmp_and_rename(&tmp, path, &data);
    if result.is_err() {
        // Best-effort cleanup of the orphaned temp file.
        let _ = fs::remove_file(&tmp);
    }
    result
}

fn write_tmp_and_rename(tmp: &Path, path: &Path, data: &[u8]) -> Result<(), ConfigError> {
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let mut file = opts.open(tmp).map_err(|e| io_err(tmp, e))?;
    file.write_all(data).map_err(|e| io_err(tmp, e))?;
    file.sync_all().map_err(|e| io_err(tmp, e))?;
    drop(file);

    fs::rename(tmp, path).map_err(|e| io_err(path, e))?;

    // Best-effort directory fsync so the rename itself is durable.
    if let Some(dir) = path.parent() {
        if let Ok(d) = fs::File::open(dir) {
            let _ = d.sync_all();
        }
    }
    Ok(())
}

/// Read-merge-write update: re-reads the file, applies `mutate` to the
/// freshest on-disk state, and saves atomically.
/// This is the ONLY safe way to write when the server may also be writing
/// (e.g. persisting refreshed tokens) — never `save(load()?)` around edits.
///
/// Concurrency contract: callers express intent as *merges* on the fresh
/// state — `Config::upsert_account` (keyed by `account_uuid`/`name`) and
/// `Config::update_oauth_tokens` (keyed by account identity) — never as a
/// blind overwrite of a stale in-memory snapshot. Two writers each doing
/// `update(|c| c.upsert_account(...))` therefore both land: each rewrite
/// starts from the other's persisted accounts.
pub fn update<F>(mutate: F) -> Result<Config, ConfigError>
where
    F: FnOnce(&mut Config),
{
    update_path(&config_path()?, mutate)
}

/// The daemon's one config-write lock. Every in-process read-merge-write
/// (HTTP handlers, the local TUI, background tasks such as the loan tick and
/// token persists) holds it from the read through the save and the live apply
/// that follows, so no writer saves over a change another one made in
/// between. Never hold it across an `.await` that waits on the network.
static CONFIG_WRITE: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Take [`CONFIG_WRITE`]. A poisoned lock is taken anyway: it guards no data,
/// only the order of writes.
pub fn write_lock() -> std::sync::MutexGuard<'static, ()> {
    CONFIG_WRITE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Whether [`CONFIG_WRITE`] is held right now (tests: a read that must run
/// under the lock asserts it from inside). Another test holding it can only
/// make this read `true`, never hide a missing lock as `false`.
#[cfg(test)]
pub(crate) fn write_lock_is_held() -> bool {
    CONFIG_WRITE.try_lock().is_err()
}

/// [`update`] against an explicit path. Daemon callers hold [`write_lock`];
/// a write from another process (the CLI) is not covered — there is no
/// cross-process lock.
pub fn update_path<F>(path: &Path, mutate: F) -> Result<Config, ConfigError>
where
    F: FnOnce(&mut Config),
{
    try_update_path(path, |cfg| {
        mutate(cfg);
        Ok(())
    })
}

/// Validate against the merged snapshot before saving. An error must not
/// replace the file, including a rejected web login after a slow exchange.
pub(crate) fn try_update_path(
    path: &Path,
    mutate: impl FnOnce(&mut Config) -> Result<(), ConfigError>,
) -> Result<Config, ConfigError> {
    let mut config = load_path(path)?;
    mutate(&mut config)?;
    save_path(path, &config)?;
    Ok(config)
}

/// Generate a proxy api key: `lm-` + 32 random bytes, base64url (no pad).
pub fn generate_api_key() -> String {
    use base64::Engine as _;
    format!(
        "{API_KEY_PREFIX}{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(random_bytes_32())
    )
}

/// Prefix of ISSUED downstream client keys (multi-tenant; issue #22).
/// Distinct from the legacy shared proxy key (`lm-`) so the two namespaces
/// never collide; still matched by the `lm-` masking rule in
/// `proxy::logging::mask_credentials`.
pub const CLIENT_KEY_PREFIX: &str = "lmk-";

/// How many pre-rotation secret digests a client key remembers
/// (`ClientKey::retired_digests`); a rotation past this drops the oldest.
pub const RETIRED_DIGESTS_MAX: usize = 8;

/// How long after a rotation the old secret is still attributed to its key
/// from loopback (7 days). Long enough for sessions started before the
/// rotation to end; short enough that rotating a leaked secret soon stops it
/// billing the owner.
pub const RETIRED_SECRET_GRACE_MS: u64 = 7 * 24 * 60 * 60 * 1000;

/// A freshly issued client-key secret plus the derived fields that get
/// stored. The `secret` is shown to the caller exactly once and never
/// persisted — only `prefix` + `digest` reach the config.
pub struct IssuedClientKey {
    pub secret: String,
    pub prefix: String,
    pub digest: String,
}

/// Generate a downstream client key: `lmk-` + 32 random bytes base64url,
/// with its display prefix (first 8 chars) and `sha256:<hex>` digest.
pub fn generate_client_key() -> IssuedClientKey {
    use base64::Engine as _;
    let secret = format!(
        "{CLIENT_KEY_PREFIX}{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(random_bytes_32())
    );
    IssuedClientKey {
        prefix: secret.chars().take(8).collect(),
        digest: client_key_digest(&secret),
        secret,
    }
}

/// `sha256:<hex>` digest of a client-key secret — the stored/compared form.
pub fn client_key_digest(secret: &str) -> String {
    use sha2::{Digest as _, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(secret.as_bytes());
    let out = hasher.finalize();
    let mut hex = String::with_capacity(7 + out.len() * 2);
    hex.push_str("sha256:");
    for b in out {
        use std::fmt::Write as _;
        let _ = write!(hex, "{b:02x}");
    }
    hex
}

/// Generate a stable client-key attribution id: `k-` + 8 hex chars.
pub fn generate_client_key_id() -> String {
    let bytes = random_bytes_32();
    format!(
        "k-{:02x}{:02x}{:02x}{:02x}",
        bytes[0], bytes[1], bytes[2], bytes[3]
    )
}

/// 32 bytes of entropy. `/dev/urandom` on Unix (the only tier-1 targets are
/// macOS/Linux); falls back to hashing rand-backed ULIDs + time + pid, which
/// still carries ≥256 bits of entropy through SHA-256.
fn random_bytes_32() -> [u8; 32] {
    #[cfg(unix)]
    {
        use std::io::Read as _;
        if let Ok(mut f) = fs::File::open("/dev/urandom") {
            let mut buf = [0u8; 32];
            if f.read_exact(&mut buf).is_ok() {
                return buf;
            }
        }
    }
    use sha2::{Digest as _, Sha256};
    let mut hasher = Sha256::new();
    for _ in 0..4 {
        hasher.update(ulid::Ulid::new().to_bytes());
    }
    if let Ok(elapsed) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        hasher.update(elapsed.as_nanos().to_le_bytes());
    }
    hasher.update(std::process::id().to_le_bytes());
    hasher.finalize().into()
}

#[cfg(test)]
mod tests {
    /// A rotation retires the old digest, drops entries past the grace window
    /// and keeps only the newest `RETIRED_DIGESTS_MAX`.
    /// A file this version cannot read may hold accounts and settings of
    /// another one. Saving over it would delete them without a word.
    #[test]
    fn a_save_never_replaces_a_file_it_cannot_read() {
        let dir = std::env::temp_dir().join(format!("llmux-unreadable-{}", ulid::Ulid::new()));
        fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("llmux.json");
        for content in [
            &b"{\"accounts\": ["[..],
            br#"{"accounts": [{"name": "a", "type": "a-newer-provider"}]}"#,
            b"\xff\xfe",
        ] {
            fs::write(&path, content).expect("write");
            assert!(save_path(&path, &Config::default()).is_err());
            assert_eq!(fs::read(&path).expect("read"), content);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn retire_digest_bounds_the_list_by_age_and_count() {
        let mut key = schema::ClientKey {
            id: "k-1".into(),
            name: "pc".into(),
            email: None,
            kind: schema::ClientKeyKind::Default,
            key_prefix: "lmk-x".into(),
            key_digest: "sha256:d0".into(),
            account_manager_grant: None,
            retired_digests: Vec::new(),
            suspended: false,
            created_at_ms: 1,
            revoked_at_ms: None,
        };
        key.retire_digest("sha256:d1".into(), 10);
        assert_eq!(key.key_digest, "sha256:d1");
        assert_eq!(
            key.retired_digests,
            vec![schema::RetiredDigest {
                digest: "sha256:d0".into(),
                retired_at_ms: 10
            }]
        );
        // Past the grace window the first entry is dropped on the next rotation.
        key.retire_digest("sha256:d2".into(), 10 + RETIRED_SECRET_GRACE_MS);
        let digests: Vec<&str> = key
            .retired_digests
            .iter()
            .map(|r| r.digest.as_str())
            .collect();
        assert_eq!(digests, vec!["sha256:d1"]);
        for n in 3..20 {
            key.retire_digest(format!("sha256:d{n}"), 20 + RETIRED_SECRET_GRACE_MS);
        }
        assert_eq!(key.retired_digests.len(), RETIRED_DIGESTS_MAX);
        assert_eq!(
            key.retired_digests.last().map(|r| r.digest.as_str()),
            Some("sha256:d18")
        );
    }

    use super::*;

    /// Self-cleaning unique temp dir (no tempfile dev-dependency).
    pub(crate) struct TempDir(PathBuf);

    impl TempDir {
        pub(crate) fn new() -> Self {
            let dir = std::env::temp_dir().join(format!(
                "llmux-test-{}-{}",
                std::process::id(),
                ulid::Ulid::new()
            ));
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }

        pub(crate) fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn grok_account_fixture(name: &str, subject: &str) -> AccountConfig {
        AccountConfig {
            name: name.to_string(),
            credential: AccountCredential::Grok {
                subject: subject.to_string(),
                access_token: "at-g".to_string(),
                refresh_token: "rt-g".to_string(),
                expires_at_ms: 1_900_000_000_000,
                token_endpoint: "https://auth.x.ai/token".to_string(),
                last_refresh_ms: Some(1_750_000_000_000),
            },
        }
    }

    // ---- C7: grok credential serde round-trip + upsert dedup ----
    #[test]
    fn c7_grok_credential_round_trips_and_dedups() {
        let account = grok_account_fixture("grok:a@b.c", "sub-1");
        let json = serde_json::to_string(&account).expect("serialize");
        assert!(json.contains(r#""type":"grok""#), "{json}");
        let back: AccountConfig = serde_json::from_str(&json).expect("parse");
        assert_eq!(back, account);

        let mut config = Config::default();
        assert_eq!(config.upsert_account(account.clone()), Upsert::Added);
        // Same name → update, not duplicate.
        assert_eq!(config.upsert_account(account), Upsert::Updated);
        assert_eq!(config.accounts.len(), 1);
        assert_eq!(config.accounts[0].credential.kind(), "grok");
        assert_eq!(config.accounts[0].credential.account_uuid(), Some("sub-1"));
    }

    // ---- C17: pre-grok config parses and round-trips VALUE-stable ----
    // (Not byte-stable: the new binary serializes the default `grok` section;
    // old binaries ignore unknown sections. The additive guarantee is
    // semantic — no field lost, no meaning changed.)
    #[test]
    fn c17_pre_grok_config_round_trips_without_grok_fields() {
        // A config written before grok existed: no `grok` section, no
        // `routing.grok_models`, codex + oauth accounts only.
        let raw = r#"{
  "version": 1,
  "routing": { "enabled": true, "default_group": "claude" },
  "accounts": [
    { "name": "a", "type": "apikey", "api_key": "sk-1" }
  ]
}"#;
        let config: Config = serde_json::from_str(raw).expect("pre-grok config parses");
        assert_eq!(config.grok.default_model, "grok-4.7", "defaults fill in");
        assert!(config.routing.grok_models.is_empty());
        // Round-trip: serialize → parse → identical value (additive-only).
        let round: Config =
            serde_json::from_str(&serde_json::to_string(&config).expect("serialize"))
                .expect("round trip");
        assert_eq!(round, config);
    }

    fn gemini_account_fixture(name: &str, email: &str) -> AccountConfig {
        AccountConfig {
            name: name.to_string(),
            credential: AccountCredential::Gemini {
                email: email.to_string(),
                access_token: "at-gm".to_string(),
                refresh_token: "rt-gm".to_string(),
                expires_at_ms: 1_900_000_000_000,
                project_id: "proj-123".to_string(),
                last_refresh_ms: Some(1_750_000_000_000),
            },
        }
    }

    // ---- G15: gemini credential serde round-trip + upsert dedup ----
    #[test]
    fn g15_gemini_credential_round_trips_and_dedups_by_email() {
        let account = gemini_account_fixture("gemini:a@b.c", "a@b.c");
        let json = serde_json::to_string(&account).expect("serialize");
        assert!(json.contains(r#""type":"gemini""#), "{json}");
        let back: AccountConfig = serde_json::from_str(&json).expect("parse");
        assert_eq!(back, account);
        assert_eq!(account.credential.kind(), "gemini");
        assert_eq!(account.credential.account_uuid(), Some("a@b.c"));
        assert_eq!(
            account.credential.last_refresh_ms(),
            Some(1_750_000_000_000)
        );

        let mut config = Config::default();
        assert_eq!(config.upsert_account(account.clone()), Upsert::Added);
        // Same EMAIL under a different name → the identity match updates the
        // existing row instead of adding a duplicate.
        let renamed = gemini_account_fixture("gemini-renamed", "a@b.c");
        assert_eq!(config.upsert_account(renamed), Upsert::Updated);
        assert_eq!(config.accounts.len(), 1);
        assert_eq!(
            config.accounts[0].name, "gemini:a@b.c",
            "an identity match keeps the established name"
        );
        assert_eq!(config.accounts[0].credential.kind(), "gemini");
        // A different email is a different account.
        assert_eq!(
            config.upsert_account(gemini_account_fixture("gemini:x@y.z", "x@y.z")),
            Upsert::Added
        );
        assert_eq!(config.accounts.len(), 2);
    }

    /// The optional fields are optional on disk: an offline import writes no
    /// `project_id` (resolved lazily) and no `last_refresh_ms`; an unknown
    /// email is empty and is no dedup key.
    #[test]
    fn g15_gemini_credential_minimal_json_parses_with_defaults() {
        let raw = r#"{
  "name": "gemini:import",
  "type": "gemini",
  "access_token": "at",
  "refresh_token": "rt",
  "expires_at_ms": 0
}"#;
        let account: AccountConfig = serde_json::from_str(raw).expect("minimal gemini parses");
        let AccountCredential::Gemini {
            email,
            project_id,
            last_refresh_ms,
            ..
        } = &account.credential
        else {
            panic!("expected a gemini credential, got {:?}", account.credential);
        };
        assert!(email.is_empty());
        assert!(project_id.is_empty());
        assert_eq!(*last_refresh_ms, None);
        assert_eq!(account.credential.account_uuid(), None);
        // `None` stays off the wire.
        let json = serde_json::to_string(&account).expect("serialize");
        assert!(!json.contains("last_refresh_ms"), "{json}");
    }

    // ---- G15: pre-gemini config parses and round-trips VALUE-stable ----
    #[test]
    fn g15_pre_gemini_config_round_trips_without_gemini_fields() {
        // A config written before gemini existed: no `gemini` section, no
        // `routing.gemini_models`, accounts of every older kind.
        let raw = r#"{
  "version": 1,
  "grok": { "default_model": "grok-4.7" },
  "openrouter": { "default_model": "stealth/ox-alpha" },
  "routing": {
    "enabled": true,
    "default_group": "claude",
    "grok_models": [],
    "openrouter_models": []
  },
  "accounts": [
    { "name": "a", "type": "apikey", "api_key": "sk-1" },
    { "name": "or:k", "type": "openrouter", "api_key": "sk-or-v1-x", "label": "k" }
  ]
}"#;
        let config: Config = serde_json::from_str(raw).expect("pre-gemini config parses");
        assert_eq!(config.gemini, GeminiConfig::default(), "defaults fill in");
        assert_eq!(
            config.gemini.upstream,
            "https://daily-cloudcode-pa.googleapis.com"
        );
        assert_eq!(config.gemini.default_model, "gemini-helium-high");
        assert_eq!(config.gemini.client_model, None);
        assert_eq!(
            config.gemini.user_agent,
            "antigravity/hub/2.34.0 darwin/arm64"
        );
        assert_eq!(
            config.gemini.token_url,
            "https://oauth2.googleapis.com/token"
        );
        assert!(!config.gemini.trace);
        assert!(config.routing.gemini_models.is_empty());
        // Round-trip: serialize → parse → identical value (additive-only).
        let round: Config =
            serde_json::from_str(&serde_json::to_string(&config).expect("serialize"))
                .expect("round trip");
        assert_eq!(round, config);
    }

    /// `Debug` of the gemini section — and of the whole config, which embeds
    /// it — never prints the client secret; the id and the other fields
    /// still show.
    #[test]
    fn gemini_client_secret_never_reaches_debug_output() {
        const SENTINEL: &str = "sentinel-secret-7f3a";
        let mut config = Config::default();
        config.gemini.client_id = Some("test-client-id".into());
        config.gemini.client_secret = Some(SENTINEL.into());

        for debug in [
            format!("{:?}", config.gemini),
            format!("{:#?}", config.gemini),
            format!("{config:?}"),
        ] {
            assert!(!debug.contains(SENTINEL), "secret leaked into Debug");
            assert!(debug.contains("test-client-id"), "{debug}");
            assert!(debug.contains(r#""<redacted>""#), "{debug}");
            assert!(debug.contains("token_url"), "{debug}");
        }
        assert!(
            format!("{:?}", config.gemini).contains(r#"client_secret: Some("<redacted>")"#),
            "the compact form reads Some(\"<redacted>\")"
        );
        config.gemini.client_secret = None;
        assert!(format!("{:?}", config.gemini).contains("client_secret: None"));
    }

    /// The gemini OAuth client fields survive a save/load; unset they are
    /// absent from the file (no key, no default value anywhere).
    #[test]
    fn gemini_oauth_client_fields_round_trip_and_stay_absent_when_unset() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let mut config = Config::default();
        save_path(&path, &config).expect("save");
        let raw = fs::read_to_string(&path).expect("read");
        assert!(
            !raw.contains("client_id") && !raw.contains("client_secret"),
            "unset fields are not written: {raw}"
        );
        assert_eq!(load_path(&path).expect("load").gemini.client_id, None);

        config.gemini.client_id = Some("test-client-id".into());
        config.gemini.client_secret = Some("test-client-secret".into());
        save_path(&path, &config).expect("save");
        let loaded = load_path(&path).expect("load");
        assert_eq!(loaded.gemini.client_id.as_deref(), Some("test-client-id"));
        assert_eq!(
            loaded.gemini.client_secret.as_deref(),
            Some("test-client-secret")
        );
        assert_eq!(loaded, config);
    }

    /// One resolver: a non-blank environment value wins over the config
    /// field, a blank one is ignored, and either half missing is the one
    /// operator-facing error.
    #[test]
    fn gemini_oauth_client_resolves_env_over_config_and_names_the_fix() {
        use crate::config::schema::{GEMINI_CLIENT_ID_ENV, GEMINI_CLIENT_SECRET_ENV};
        let no_env = |_: &str| None;
        let configured = GeminiConfig {
            client_id: Some("cfg-id".into()),
            client_secret: Some("cfg-secret".into()),
            ..GeminiConfig::default()
        };

        let from_config = configured.oauth_client_from(no_env).expect("configured");
        assert_eq!(
            (from_config.id.as_str(), from_config.secret.as_str()),
            ("cfg-id", "cfg-secret")
        );

        let env = |name: &str| match name {
            GEMINI_CLIENT_ID_ENV => Some("env-id".to_string()),
            GEMINI_CLIENT_SECRET_ENV => Some("env-secret".to_string()),
            _ => None,
        };
        let from_env = configured.oauth_client_from(env).expect("env");
        assert_eq!(
            (from_env.id.as_str(), from_env.secret.as_str()),
            ("env-id", "env-secret")
        );
        // The environment alone is enough.
        let env_only = GeminiConfig::default()
            .oauth_client_from(env)
            .expect("env only");
        assert_eq!(env_only.id, "env-id");

        // A blank environment value does not shadow the config.
        let blank = |_: &str| Some("  ".to_string());
        assert_eq!(
            configured.oauth_client_from(blank).expect("blank env").id,
            "cfg-id"
        );

        let expected = "gemini OAuth client not configured: set gemini.client_id and \
             gemini.client_secret in llmux.json (or LLMUX_GEMINI_CLIENT_ID / \
             LLMUX_GEMINI_CLIENT_SECRET) — the daemon reads them at startup, so restart llmux \
             after setting them";
        let half = |id: Option<&str>, secret: Option<&str>| GeminiConfig {
            client_id: id.map(str::to_string),
            client_secret: secret.map(str::to_string),
            ..GeminiConfig::default()
        };
        for config in [
            GeminiConfig::default(),
            half(Some("cfg-id"), None),
            half(None, Some("cfg-secret")),
            half(Some(" "), Some("cfg-secret")),
        ] {
            let err = config
                .oauth_client_from(no_env)
                .expect_err("not configured");
            assert_eq!(err.to_string(), expected);
        }
    }

    #[test]
    fn g15_gemini_section_and_routing_list_parse() {
        let raw = r#"{
  "version": 1,
  "gemini": { "default_model": "gemini-3.8-flash-low", "trace": true },
  "routing": { "gemini_models": ["=bard"] },
  "accounts": []
}"#;
        let config: Config = serde_json::from_str(raw).expect("config parses");
        assert_eq!(config.gemini.default_model, "gemini-3.8-flash-low");
        assert!(config.gemini.trace);
        // Omitted fields keep their defaults.
        assert_eq!(
            config.gemini.upstream,
            "https://daily-cloudcode-pa.googleapis.com"
        );
        assert_eq!(config.routing.gemini_models, vec!["=bard".to_string()]);
    }

    /// The default-pin roll (`grok-4.6` → `grok-4.7`, 2026-09-23) must move
    /// only the DEFAULT: an on-disk config that names a model keeps it, and a
    /// `grok` section that omits the field still picks up the new default.
    #[test]
    fn explicit_grok_model_survives_a_default_pin_roll() {
        let raw = r#"{
  "version": 1,
  "grok": { "default_model": "grok-4.6" },
  "accounts": []
}"#;
        let config: Config = serde_json::from_str(raw).expect("config parses");
        assert_eq!(
            config.grok.default_model, "grok-4.6",
            "an explicit pin is never rewritten to the new default"
        );
    }

    #[test]
    fn grok_section_without_a_model_takes_the_current_default() {
        let raw = r#"{
  "version": 1,
  "grok": { "reasoning_effort": "high" },
  "accounts": []
}"#;
        let config: Config = serde_json::from_str(raw).expect("config parses");
        assert_eq!(config.grok.default_model, "grok-4.7");
        assert_eq!(config.grok.reasoning_effort.as_deref(), Some("high"));
    }

    /// The OpenRouter default-pin roll (`stealth/ox-alpha` →
    /// `nvidia/nemotron-3-ultra-550b-a55b:free`, 2026-11-18, #243): a fresh or
    /// model-less section takes the new pin, a persisted RETIRED slug is
    /// moved to it at load, and a live slug the operator chose is kept.
    #[test]
    fn openrouter_default_pin_roll_heals_retired_slugs_only() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let write = |model: &str| {
            let raw = format!(
                r#"{{ "version": 1, "openrouter": {{ "default_model": "{model}" }}, "accounts": [] }}"#
            );
            fs::write(&path, raw).expect("write config");
        };
        // The 2026-12-13 retirements (`or-dots-3-note`, `or-north-mini-code`)
        // take the same path, in either spelling.
        let spellings = crate::catalog::RETIRED_OPENROUTER_SLUGS
            .iter()
            .map(|s| s.to_string())
            .chain(
                [
                    "or-ox-alpha",
                    " Stealth/Ox-Alpha ",
                    "or-dots-3-note",
                    " OR-North-Mini-Code ",
                ]
                .map(str::to_string),
            );
        for retired in spellings {
            write(&retired);
            assert_eq!(
                load_path(&path).expect("load").openrouter.default_model,
                crate::catalog::OPENROUTER_DEFAULT_PIN,
                "a persisted retired slug {retired} moves to the current pin"
            );
        }
        write("google/gemma-4-26b-a4b-it:free");
        assert_eq!(
            load_path(&path).expect("load").openrouter.default_model,
            "google/gemma-4-26b-a4b-it:free",
            "a live slug the operator chose is never rewritten"
        );
        let raw = r#"{
  "version": 1,
  "openrouter": { "upstream": "https://openrouter.ai/api" },
  "accounts": []
}"#;
        let config: Config = serde_json::from_str(raw).expect("config parses");
        assert_eq!(
            config.openrouter.default_model,
            "nvidia/nemotron-3-ultra-550b-a55b:free"
        );
        assert_eq!(
            Config::default().openrouter.default_model,
            crate::catalog::OPENROUTER_DEFAULT_PIN
        );
    }

    /// The gemini User-Agent bump (2.23.1 → 2.34.0, sweep 2026-11-21): a
    /// persisted value EXACTLY equal to the old default moves to the new one
    /// at load; any other value, a near miss included, is the operator's and
    /// is kept; a config without the key takes the new default.
    #[test]
    fn gemini_user_agent_migrates_only_the_exact_old_default() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let load_ua = |user_agent: Option<&str>| {
            let gemini = match user_agent {
                Some(ua) => format!(r#""gemini": {{ "user_agent": "{ua}" }},"#),
                None => String::new(),
            };
            fs::write(
                &path,
                format!(r#"{{ "version": 1, {gemini} "accounts": [] }}"#),
            )
            .expect("write config");
            load_path(&path).expect("load").gemini.user_agent
        };
        assert_eq!(
            schema::LEGACY_GEMINI_USER_AGENT,
            "antigravity/hub/2.23.1 darwin/arm64"
        );
        assert_eq!(
            load_ua(Some("antigravity/hub/2.23.1 darwin/arm64")),
            "antigravity/hub/2.34.0 darwin/arm64",
            "the persisted old default moves to the new default"
        );
        assert_eq!(load_ua(None), schema::DEFAULT_GEMINI_USER_AGENT);
        for kept in [
            "antigravity/hub/2.29.0 darwin/arm64",
            "antigravity/hub/2.23.1 linux/amd64",
            "Antigravity/Hub/2.23.1 darwin/arm64",
            " antigravity/hub/2.23.1 darwin/arm64",
            "antigravity/hub/2.40.0 (aidev_client; os_type=darwin; arch=arm64)",
        ] {
            assert_eq!(load_ua(Some(kept)), kept, "an operator's value is kept");
        }
        assert_eq!(
            Config::default().gemini.user_agent,
            schema::DEFAULT_GEMINI_USER_AGENT
        );
    }

    /// The gemini default-model move (Flash → Helium, sweep 2026-12-27,
    /// #348): a persisted value EXACTLY equal to the old default moves at
    /// load; any other value is the operator's and is kept, the `[1m]`
    /// spelling of the same Flash model included; a config without the key
    /// takes the new default, which is the row the `gemini` alias names.
    #[test]
    fn gemini_default_model_migrates_only_the_exact_old_default() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let load_model = |model: Option<&str>| {
            let gemini = match model {
                Some(model) => format!(r#""gemini": {{ "default_model": "{model}" }},"#),
                None => String::new(),
            };
            fs::write(
                &path,
                format!(r#"{{ "version": 1, {gemini} "accounts": [] }}"#),
            )
            .expect("write config");
            load_path(&path).expect("load").gemini.default_model
        };
        assert_eq!(
            load_model(Some("gemini-3.8-flash-high")),
            "gemini-helium-high",
            "the persisted old default moves to the new default"
        );
        assert_eq!(load_model(None), "gemini-helium-high");
        for kept in [
            "gemini-3.8-flash-high[1m]",
            "gemini-3.8-flash",
            "gemini-3.8-flash-low",
            "gemini-4-neon-high",
            "gemini",
        ] {
            assert_eq!(load_model(Some(kept)), kept, "an operator's value is kept");
        }
        assert_eq!(
            crate::catalog::gemini_alias_owner("gemini"),
            Some(schema::DEFAULT_GEMINI_MODEL),
            "the alias and the default name the same row"
        );
    }

    /// The model list offers the bare Flash row. Picked for the Gemini
    /// default it is stored as the `[1m]` row, the same upstream model,
    /// because load moves the bare id, the old default, to the new one
    /// (#348). Every other model is stored as it was picked.
    #[test]
    fn flash_picked_as_the_gemini_default_survives_a_reload() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        for (picked, stored) in [
            ("gemini-3.8-flash-high", "gemini-3.8-flash-high[1m]"),
            ("gemini-3.8-flash-high[1m]", "gemini-3.8-flash-high[1m]"),
            ("gemini-3.8-flash-low", "gemini-3.8-flash-low"),
            ("gemini-helium-high", "gemini-helium-high"),
        ] {
            let changed = crate::settings::checked(
                &Config::default(),
                "gemini.default_model",
                &serde_json::json!(picked),
            )
            .expect("a model");
            assert_eq!(changed.gemini.default_model, stored, "{picked}");
            save_path(&path, &changed).expect("save");
            let loaded = load_path(&path).expect("load");
            assert_eq!(loaded.gemini.default_model, stored, "{picked} after a load");
            let provider = crate::provider::gemini::GeminiProvider::new("https://x");
            provider.set_shape(crate::provider::gemini::GeminiShape::from_config(
                &loaded.gemini,
            ));
            assert_eq!(
                provider.request_meta(b"{}").0,
                stored.strip_suffix("[1m]").unwrap_or(stored),
                "{picked} upstream"
            );
        }
        // Another provider's key takes the same text as it is.
        let other = crate::settings::checked(
            &Config::default(),
            "agy.default_model",
            &serde_json::json!("gemini-3.8-flash-high"),
        )
        .expect("a model");
        assert_eq!(
            other.agy.default_model.as_deref(),
            Some("gemini-3.8-flash-high")
        );
    }

    /// #309: a config naming the retired `gpt-5.5` (any case, with or without
    /// `[1m]`) as a codex pick still loads; each such field moves to its
    /// default, and a live value is kept.
    #[test]
    fn retired_codex_model_heals_to_field_defaults() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let raw = r#"{
  "version": 1,
  "codex": { "default_model": "gpt-5.5" },
  "claude_code": {
    "gpt_model_mapping": { "opus": "GPT-5.5[1m]", "sonnet": "sol", "haiku": " gpt-5.5 " },
    "auto_classifier_model": "gpt-5.5"
  },
  "accounts": []
}"#;
        fs::write(&path, raw).expect("write config");
        let config = load_path(&path).expect("a retired codex pick no longer blocks loading");
        let defaults = schema::ClaudeCodeConfig::default();
        assert_eq!(
            config.codex.default_model,
            schema::CodexConfig::default().default_model
        );
        assert_eq!(
            config.claude_code.gpt_model_mapping.opus,
            defaults.gpt_model_mapping.opus
        );
        assert_eq!(config.claude_code.gpt_model_mapping.sonnet, "sol");
        assert_eq!(
            config.claude_code.gpt_model_mapping.haiku,
            defaults.gpt_model_mapping.haiku
        );
        assert_eq!(
            config.claude_code.auto_classifier_model,
            defaults.auto_classifier_model
        );
    }

    pub(crate) fn oauth_account(name: &str, uuid: &str) -> AccountConfig {
        AccountConfig {
            name: name.to_string(),
            credential: AccountCredential::Oauth {
                account_uuid: uuid.to_string(),
                access_token: format!("at-{name}"),
                refresh_token: format!("rt-{name}"),
                expires_at_ms: 1_750_000_000_000,
                tier: None,
                last_refresh_ms: None,
                login_expires_at_ms: None,
            },
        }
    }

    fn apikey_account(name: &str) -> AccountConfig {
        AccountConfig {
            name: name.to_string(),
            credential: AccountCredential::Apikey {
                api_key: format!("sk-ant-api03-{name}"),
            },
        }
    }

    fn codex_account(name: &str, account_id: &str) -> AccountConfig {
        AccountConfig {
            name: name.to_string(),
            credential: AccountCredential::Codex {
                account_id: account_id.to_string(),
                access_token: format!("at-{name}"),
                refresh_token: format!("rt-{name}"),
                expires_at_ms: 1_750_000_000_000,
                last_refresh_ms: None,
            },
        }
    }

    #[test]
    fn missing_file_loads_default() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let config = load_path(&path).expect("load");
        assert_eq!(config, Config::default());
        assert!(!path.exists(), "plain load must not create the file");
    }

    #[test]
    fn load_or_init_creates_file_with_api_key_and_0600() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let config = load_or_init_path(&path).expect("init");

        let key = config.proxy.api_key.as_deref().expect("api key generated");
        assert!(key.starts_with("lm-"), "prefix: {key}");
        // 32 bytes -> 43 base64url chars, no padding.
        assert_eq!(key.len(), 3 + 43, "key length: {key}");
        assert!(path.exists());

        // Second init must NOT regenerate the key.
        let again = load_or_init_path(&path).expect("reload");
        assert_eq!(again.proxy.api_key, config.proxy.api_key);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::metadata(&path).expect("meta").permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "mode {mode:o}");
        }
    }

    /// Admin-0 self-heal (multi-tenant #22 review MUST-FIX): a PRE-EXISTING
    /// config with no `proxy.api_key` and no admin client key would boot a
    /// daemon whose whole control plane is 403 with no in-band recovery —
    /// `load_or_init` must mint and persist the admin key instead. A plain
    /// `load` (used by pure readers) stays non-writing.
    #[test]
    fn load_or_init_heals_admin_zero_config() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        fs::write(&path, r#"{ "version": 1, "proxy": { "port": 9999 } }"#).expect("write");

        let config = load_or_init_path(&path).expect("load_or_init");
        let key = config.proxy.api_key.as_deref().expect("healed admin key");
        assert!(key.starts_with("lm-"));
        // Persisted, not just in-memory.
        let reloaded = load_path(&path).expect("reload");
        assert_eq!(reloaded.proxy.api_key.as_deref(), Some(key));
        assert_eq!(reloaded.proxy.port, 9999, "rest of the config untouched");

        // With an ACTIVE admin client key present, api_key stays None (the
        // operator's explicit key is the admin credential).
        let path2 = dir.path().join("llmux2.json");
        let mut with_admin = Config::default();
        with_admin.client_keys.push(schema::ClientKey {
            id: "k-1".into(),
            name: "boss".into(),
            email: None,
            kind: schema::ClientKeyKind::Admin,
            key_prefix: "lmk-x".into(),
            key_digest: "sha256:00".into(),
            account_manager_grant: None,
            retired_digests: Vec::new(),
            suspended: false,
            created_at_ms: 1,
            revoked_at_ms: None,
        });
        save_path(&path2, &with_admin).expect("seed");
        let loaded = load_or_init_path(&path2).expect("load_or_init");
        assert_eq!(loaded.proxy.api_key, None, "explicit admin key suffices");
    }

    #[test]
    fn partial_file_fills_defaults() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        fs::write(&path, r#"{ "proxy": { "port": 9999 } }"#).expect("write");

        let config = load_path(&path).expect("load");
        assert_eq!(config.version, 1);
        assert_eq!(config.proxy.port, 9999);
        assert_eq!(config.proxy.api_key, None);
        // Additive: a proxy block without `forward_idle_timeout_secs` (every
        // config written before issue #29) loads the 120s default.
        assert_eq!(config.proxy.forward_idle_timeout_secs, 120);
        assert_eq!(config.upstream, schema::DEFAULT_UPSTREAM);
        assert!((config.scheduler.seven_day_max - 0.99).abs() < f64::EPSILON);
        assert_eq!(config.scheduler.usage_poll_secs, 300);
        assert_eq!(config.scheduler.usage_max_age_secs, 600);
        assert_eq!(config.scheduler.refresh_ahead_secs, 7 * 3600);
        assert!(config.accounts.is_empty());
    }

    #[test]
    fn adopts_legacy_teamagent_config_as_byte_copy() {
        let dir = TempDir::new();
        let legacy = dir.path().join("teamagent.json");
        let new = dir.path().join("llmux.json");
        let body = r#"{ "version": 1, "proxy": { "port": 9999, "api_key": "ta-keep-me" } }"#;
        fs::write(&legacy, body).expect("write legacy");

        adopt_legacy_in_dir(dir.path()).expect("adopt");

        assert!(new.exists(), "llmux.json created");
        assert!(legacy.exists(), "legacy left in place (copy, not move)");
        assert_eq!(
            fs::read(&new).expect("read new"),
            body.as_bytes(),
            "byte-for-byte copy preserves the stored api key"
        );
        let config = load_path(&new).expect("load adopted");
        assert_eq!(config.proxy.port, 9999);
        assert_eq!(config.proxy.api_key.as_deref(), Some("ta-keep-me"));
    }

    #[test]
    fn adopt_is_idempotent_and_never_overwrites() {
        let dir = TempDir::new();
        let legacy = dir.path().join("teamagent.json");
        let new = dir.path().join("llmux.json");
        fs::write(&legacy, r#"{ "version": 1, "proxy": { "port": 1111 } }"#).expect("legacy");
        fs::write(&new, r#"{ "version": 1, "proxy": { "port": 2222 } }"#).expect("new");

        // llmux.json already exists → adoption is a no-op, must not clobber it.
        adopt_legacy_in_dir(dir.path()).expect("adopt");
        assert_eq!(load_path(&new).expect("load").proxy.port, 2222);
    }

    #[test]
    fn adopt_is_noop_without_a_legacy_file() {
        let dir = TempDir::new();
        adopt_legacy_in_dir(dir.path()).expect("adopt");
        assert!(!dir.path().join("llmux.json").exists());
    }

    #[test]
    fn round_trip_preserves_all_fields() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");

        let mut config = Config::default();
        config.proxy.port = 4000;
        config.proxy.api_key = Some("lm-test".into());
        config.upstream = "https://example.test".into();
        config.scheduler.seven_day_max = 0.5;
        config.email_anonymous = true;
        config.accounts.push(oauth_account("a@x.com", "uuid-a"));
        config.accounts.push(apikey_account("api-1"));
        config.accounts.push(codex_account("cx@x.com", "acct-cx"));
        config.codex.upstream = "https://codex.test/backend".into();
        config.codex.token_url = "https://codex.test/oauth/token".into();

        save_path(&path, &config).expect("save");
        let loaded = load_path(&path).expect("load");
        assert_eq!(loaded, config);
    }

    #[test]
    fn codex_credential_serializes_with_type_codex_and_defaults_apply() {
        let json = serde_json::to_value(codex_account("cx", "acct-1")).expect("json");
        assert_eq!(json["type"], "codex");
        assert_eq!(json["account_id"], "acct-1");

        // A config without a codex section gets the production defaults.
        let config: Config = serde_json::from_str(r#"{ "version": 1 }"#).expect("parse");
        assert_eq!(config.codex.upstream, schema::DEFAULT_CODEX_UPSTREAM);
        assert_eq!(config.codex.token_url, schema::DEFAULT_CODEX_TOKEN_URL);
    }

    #[test]
    fn routing_config_is_additive_and_defaults_to_enabled() {
        // A config written before routing existed (no `routing` key) loads
        // with routing ON — model→group routing is now the default so that
        // `gpt-5.5` reaches a codex account instead of being forwarded
        // verbatim to Anthropic. The other fields keep their safe defaults
        // (default_group=claude, on_empty_group=error ⇒ a missing group 404s
        // cleanly rather than misrouting).
        let config: Config =
            serde_json::from_str(r#"{ "version": 1 }"#).expect("old config parses");
        assert!(config.routing.enabled, "routing defaults to enabled");
        assert_eq!(config.routing.default_group, "claude");
        assert_eq!(config.routing.on_empty_group, "error");
        assert!(config.routing.claude_models.is_empty());
        assert!(config.routing.codex_models.is_empty());

        // An explicit routing block round-trips through save→load.
        let raw = r#"{
            "version": 1,
            "routing": {
                "enabled": true,
                "codex_models": ["gpt-", "~codex"],
                "default_group": "codex",
                "on_empty_group": "fallback"
            }
        }"#;
        let config: Config = serde_json::from_str(raw).expect("routing config parses");
        assert!(config.routing.enabled);
        assert_eq!(config.routing.codex_models, vec!["gpt-", "~codex"]);
        assert_eq!(config.routing.default_group, "codex");
        assert_eq!(config.routing.on_empty_group, "fallback");
        let reparsed: Config =
            serde_json::from_str(&serde_json::to_string(&config).expect("serialize"))
                .expect("re-parse");
        assert_eq!(reparsed.routing, config.routing);
    }

    #[test]
    fn raw_io_config_is_additive_with_a_configurable_max_body_bytes() {
        // A config written before `max_body_bytes` existed (no key, or no
        // `raw_io` block at all) loads with the 8 MiB default — decoupled from
        // the 8 KiB debug body-log cap, so full streamed responses are retained.
        let config: Config =
            serde_json::from_str(r#"{ "version": 1 }"#).expect("old config parses");
        assert!(config.raw_io.enabled, "capture defaults on");
        assert_eq!(
            config.raw_io.retention_days, 0,
            "retention is inert: nothing is deleted"
        );
        assert_eq!(
            config.raw_io.hot_days, 1,
            "today + yesterday stay hot by default"
        );
        assert_eq!(
            config.raw_io.max_body_bytes,
            crate::proxy::raw_io::RESPONSE_CAP_BYTES,
            "max_body_bytes defaults to RESPONSE_CAP_BYTES (8 MiB), not the 8 KiB debug cap"
        );

        // An explicit max_body_bytes override is respected and round-trips.
        let raw = r#"{
            "version": 1,
            "raw_io": { "enabled": true, "retention_days": 30, "max_body_bytes": 1048576 }
        }"#;
        let config: Config = serde_json::from_str(raw).expect("raw_io config parses");
        assert_eq!(config.raw_io.max_body_bytes, 1_048_576);
        assert_eq!(config.raw_io.retention_days, 30);
        let reparsed: Config =
            serde_json::from_str(&serde_json::to_string(&config).expect("serialize"))
                .expect("re-parse");
        assert_eq!(reparsed.raw_io, config.raw_io);
    }

    #[test]
    fn pricing_overrides_are_additive_and_parse_per_model() {
        // A config written before Feature D (no `pricing` key) loads with an
        // empty override map — the built-in default rate table is used.
        let config: Config =
            serde_json::from_str(r#"{ "version": 1 }"#).expect("old config parses");
        assert!(config.pricing.is_empty());

        // An explicit pricing block round-trips and is keyed by model slug.
        let raw = r#"{
            "version": 1,
            "pricing": {
                "gpt-5.5": { "input": 9.99, "output": 0.0, "cache_read": 0.0, "cache_creation": 0.0 },
                "claude-opus-5-5": { "input": 4.0, "output": 20.0, "cache_read": 0.2, "cache_creation": 5.0, "cache_creation_extended": 8.0 }
            }
        }"#;
        let config: Config = serde_json::from_str(raw).expect("pricing config parses");
        let price = config.pricing.get("gpt-5.5").expect("override present");
        assert_eq!(price.input, 9.99);
        // #278: the extended-TTL write rate is optional; absent = the
        // override's `cache_creation` rate.
        assert_eq!(price.cache_creation_extended, None);
        let opus = config.pricing.get("claude-opus-5-5").expect("override");
        assert_eq!(opus.cache_creation_extended, Some(8.0));
        let reparsed: Config =
            serde_json::from_str(&serde_json::to_string(&config).expect("serialize"))
                .expect("re-parse");
        assert_eq!(reparsed.pricing, config.pricing);
    }

    #[test]
    fn email_anonymous_is_additive_and_round_trips() {
        // A config written before the field existed (no `email_anonymous` key)
        // loads with masking OFF — old configs load unchanged (SSOT E1).
        let config: Config =
            serde_json::from_str(r#"{ "version": 1 }"#).expect("old config parses");
        assert!(!config.email_anonymous, "defaults to false");

        // An explicit value round-trips through save→load.
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let config = Config {
            email_anonymous: true,
            ..Default::default()
        };
        save_path(&path, &config).expect("save");
        let loaded = load_path(&path).expect("load");
        assert!(loaded.email_anonymous, "explicit true persists");

        // The setter's read-merge-write shape: update() flips ONLY this field
        // and preserves the rest of the fresh on-disk state.
        update_path(&path, |c| c.email_anonymous = false).expect("update");
        assert!(!load_path(&path).expect("reload").email_anonymous);
    }

    #[test]
    fn event_banners_are_additive_and_parse_when_present() {
        // A config written before the `events` block existed — and one still
        // carrying the removed singular `event` key — both load with an empty
        // list (the orphan key is ignored, nothing reserved on screen).
        let old: Config = serde_json::from_str(r#"{ "version": 1 }"#).expect("old config parses");
        assert!(old.events.is_empty(), "absent block → empty");
        let orphan: Config =
            serde_json::from_str(r#"{ "version": 1, "event": { "label": "x", "until": "y" } }"#)
                .expect("orphan event key ignored");
        assert!(orphan.events.is_empty(), "removed singular key dropped");

        // A present list parses each entry verbatim (accepting the compact form).
        let raw = r#"{
            "version": 1,
            "events": [
                { "id": "20260712-fable5", "from": "202607080000", "to": "202607130000",
                  "content": "Fable 5 Available until 7/12" }
            ]
        }"#;
        let config: Config = serde_json::from_str(raw).expect("events config parses");
        assert_eq!(config.events.len(), 1);
        let event = &config.events[0];
        assert_eq!(event.id, "20260712-fable5");
        assert_eq!(event.from, "202607080000");
        assert_eq!(event.to, "202607130000");
        assert_eq!(event.content, "Fable 5 Available until 7/12");

        // An empty list is omitted on write (byte-compatible until one is set)
        // and a populated list round-trips.
        assert!(
            serde_json::to_value(&old)
                .expect("json")
                .get("events")
                .is_none(),
            "empty list omitted on write"
        );
        let round: Config =
            serde_json::from_str(&serde_json::to_string(&config).expect("serialize"))
                .expect("re-parse");
        assert_eq!(round.events, config.events);
    }

    #[test]
    fn codex_accounts_dedup_by_account_id_and_update_tokens() {
        let mut config = Config::default();
        config.accounts.push(codex_account("codex-old", "acct-1"));

        // Re-import with the same account_id replaces, never duplicates. The
        // ESTABLISHED name survives the identity-matched replace
        // (`docs/keys-history/relogin-trace.md` B6): paused_accounts,
        // account_limits and the scheduler's per-account state are keyed by
        // name, so a re-login must not rename the account out from under them.
        let outcome = config.upsert_account(codex_account("cx@x.com", "acct-1"));
        assert_eq!(outcome, Upsert::Updated);
        assert_eq!(config.accounts.len(), 1);
        assert_eq!(config.accounts[0].name, "codex-old");

        // Refreshed codex tokens persist through the shared updater.
        assert!(config.update_oauth_tokens("acct-1", "at-new", Some("rt-new"), 99, 77));
        match &config.accounts[0].credential {
            AccountCredential::Codex {
                access_token,
                refresh_token,
                expires_at_ms,
                last_refresh_ms,
                ..
            } => {
                assert_eq!(access_token, "at-new");
                assert_eq!(refresh_token, "rt-new");
                assert_eq!(*expires_at_ms, 99);
                assert_eq!(*last_refresh_ms, Some(77), "refresh stamps the timestamp");
            }
            other => panic!("unexpected credential {other:?}"),
        }
    }

    #[test]
    fn last_refresh_ms_is_additive_and_round_trips() {
        // Pre-upgrade config (no last_refresh_ms anywhere) loads unchanged.
        let raw = r#"{
            "version": 1,
            "accounts": [
                { "name": "a@x.com", "type": "oauth", "account_uuid": "uuid-a",
                  "access_token": "at", "refresh_token": "rt", "expires_at_ms": 42 },
                { "name": "cx", "type": "codex", "account_id": "acct-1",
                  "access_token": "at", "refresh_token": "rt", "expires_at_ms": 42 }
            ]
        }"#;
        let config: Config = serde_json::from_str(raw).expect("old config parses");
        assert_eq!(config.accounts[0].credential.last_refresh_ms(), None);
        assert_eq!(config.accounts[1].credential.last_refresh_ms(), None);

        // None is omitted on write (the file stays byte-compatible until
        // the first refresh actually happens).
        let json = serde_json::to_value(&config.accounts[0]).expect("json");
        assert!(
            json.get("last_refresh_ms").is_none(),
            "None omitted: {json}"
        );

        // A stamped refresh round-trips through save/load.
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let mut config = config;
        assert!(config.update_oauth_tokens("uuid-a", "at-new", None, 99, 88));
        save_path(&path, &config).expect("save");
        let loaded = load_path(&path).expect("load");
        assert_eq!(loaded.accounts[0].credential.last_refresh_ms(), Some(88));
        assert_eq!(loaded, config);
    }

    /// `.prd/28` rule 2: `shared` and duplicates are dropped from a pool
    /// order, everything else keeps its order.
    #[test]
    fn pool_order_normalization_drops_shared_and_duplicates() {
        let order = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        assert_eq!(
            normalize_pool_order(&order(&["shared", "lent", "lent"])),
            order(&["lent"])
        );
        assert_eq!(
            normalize_pool_order(&order(&["b", "shared", "a", "b", "shared"])),
            order(&["b", "a"])
        );
        assert!(normalize_pool_order(&order(&["shared"])).is_empty());
    }

    /// The four pool maps are additive: an older config loads with them
    /// empty and writes back byte-identical, with none of the new keys.
    #[test]
    fn pool_maps_are_omitted_from_an_untouched_config() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let mut config = Config::default();
        config.accounts.push(oauth_account("a@x.com", "uuid-a"));
        config.paused_accounts.insert("a@x.com".into());
        save_path(&path, &config).expect("save");
        let before = fs::read(&path).expect("read");
        let text = String::from_utf8(before.clone()).expect("utf8");
        for key in [
            "\"pools\"",
            "\"account_pools\"",
            "\"key_pools\"",
            "\"default_pools\"",
        ] {
            assert!(!text.contains(key), "{key} written for an untouched config");
        }
        let loaded = load_path(&path).expect("load");
        assert!(loaded.pools.is_empty() && loaded.account_pools.is_empty());
        assert!(loaded.key_pools.is_empty() && loaded.default_pools.is_empty());
        save_path(&path, &loaded).expect("save again");
        assert_eq!(fs::read(&path).expect("read"), before, "byte-identical");
    }

    /// A config carrying pools round-trips, and its orders are normalized on
    /// load (a hand-written `shared` or duplicate is dropped); a key whose
    /// order normalizes to empty keeps its entry.
    #[test]
    fn pool_maps_round_trip_and_orders_normalize_on_load() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        fs::write(
            &path,
            r#"{
                "version": 1,
                "pools": { "lent": { "mode": "round-robin" }, "team": {} },
                "account_pools": {
                    "a@x.com": { "pool": "key:k-1", "until": 1800000000 },
                    "b@x.com": { "pool": "lent", "until_source": "reset" }
                },
                "key_pools": { "k-1": ["shared", "team", "team"], "k-2": ["shared"] },
                "default_pools": ["shared", "lent", "lent"]
            }"#,
        )
        .expect("write");
        let config = load_path(&path).expect("load");
        assert_eq!(
            config.pools["lent"].mode,
            Some(schema::SchedulerMode::RoundRobin)
        );
        assert_eq!(config.pools["team"].mode, None);
        assert_eq!(config.account_pools["a@x.com"].pool, "key:k-1");
        assert_eq!(config.account_pools["a@x.com"].until, Some(1_800_000_000));
        assert_eq!(
            config.account_pools["b@x.com"].until_source.as_deref(),
            Some("reset")
        );
        assert_eq!(config.key_pools["k-1"], vec!["team".to_string()]);
        assert_eq!(config.key_pools["k-2"], Vec::<String>::new());
        assert_eq!(config.default_pools, vec!["lent".to_string()]);
        save_path(&path, &config).expect("save");
        assert_eq!(load_path(&path).expect("reload"), config);
    }

    #[test]
    fn unsupported_version_is_rejected() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        fs::write(&path, r#"{ "version": 2 }"#).expect("write");
        match load_path(&path) {
            Err(ConfigError::UnsupportedVersion(2)) => {}
            other => panic!("expected UnsupportedVersion(2), got {other:?}"),
        }
    }

    #[test]
    fn update_two_writers_preserve_each_others_accounts() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        save_path(&path, &Config::default()).expect("seed");

        // Both "processes" hold the same stale snapshot, then write
        // through update(): each upsert is re-applied to fresh disk state,
        // so neither write clobbers the other.
        let _stale_a = load_path(&path).expect("stale a");
        let _stale_b = load_path(&path).expect("stale b");

        update_path(&path, |c| {
            c.upsert_account(oauth_account("a@x.com", "uuid-a"));
        })
        .expect("writer a");
        update_path(&path, |c| {
            c.upsert_account(oauth_account("b@x.com", "uuid-b"));
        })
        .expect("writer b");

        let merged = load_path(&path).expect("load");
        let names: Vec<_> = merged.accounts.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, vec!["a@x.com", "b@x.com"]);
    }

    #[test]
    fn upsert_matches_uuid_over_name() {
        let mut config = Config::default();
        config.accounts.push(oauth_account("old-name", "uuid-a"));
        config.accounts.push(apikey_account("api-1"));

        // Same uuid, new name -> replaces the CREDENTIAL in place and KEEPS
        // the established name (relogin-trace B6; the old "a re-login renames
        // the account to its profile email" contract is retired).
        let outcome = config.upsert_account(oauth_account("new@x.com", "uuid-a"));
        assert_eq!(outcome, Upsert::Updated);
        assert_eq!(config.accounts.len(), 2);
        assert_eq!(config.accounts[0].name, "old-name");

        // Unknown uuid, unknown name -> appended.
        let outcome = config.upsert_account(oauth_account("c@x.com", "uuid-c"));
        assert_eq!(outcome, Upsert::Added);
        assert_eq!(config.accounts.len(), 3);

        // No uuid -> falls back to name match.
        let outcome = config.upsert_account(apikey_account("api-1"));
        assert_eq!(outcome, Upsert::Updated);
        assert_eq!(config.accounts.len(), 3);
    }

    #[test]
    fn update_oauth_tokens_preserves_refresh_on_none() {
        let mut config = Config::default();
        config.accounts.push(oauth_account("a@x.com", "uuid-a"));

        assert!(config.update_oauth_tokens("uuid-a", "at-new", None, 42, 41));
        match &config.accounts[0].credential {
            AccountCredential::Oauth {
                access_token,
                refresh_token,
                expires_at_ms,
                last_refresh_ms,
                ..
            } => {
                assert_eq!(access_token, "at-new");
                assert_eq!(refresh_token, "rt-a@x.com", "refresh preserved");
                assert_eq!(*expires_at_ms, 42);
                assert_eq!(*last_refresh_ms, Some(41), "refresh stamps the timestamp");
            }
            other => panic!("unexpected credential {other:?}"),
        }

        // Match by name too; unknown identity is reported.
        assert!(config.update_oauth_tokens("a@x.com", "at-2", Some("rt-2"), 43, 42));
        assert!(!config.update_oauth_tokens("nobody", "at", None, 0, 0));
    }

    /// A refresh that reports the sign-in's end stores it; one that does not
    /// keeps the known end (a refresh never moves it).
    #[test]
    fn rotated_tokens_carry_the_login_end() {
        let mut config = Config::default();
        config.accounts.push(oauth_account("a@x.com", "uuid-a"));
        let login_end = |c: &Config| c.accounts[0].credential.login_expires_at_ms();
        assert!(config.update_oauth_tokens_if("uuid-a", |_| true, "at-1", None, 1, 1, Some(500)));
        assert_eq!(login_end(&config), Some(500));
        assert!(config.update_oauth_tokens_if("uuid-a", |_| true, "at-2", None, 2, 2, None));
        assert_eq!(login_end(&config), Some(500), "an unreported end is kept");
        assert!(config.update_oauth_tokens_if("uuid-a", |_| true, "at-3", None, 3, 3, Some(510)));
        assert_eq!(
            login_end(&config),
            Some(500),
            "a later computed end never moves it out"
        );
        assert!(config.update_oauth_tokens_if("uuid-a", |_| true, "at-4", None, 4, 4, Some(490)));
        assert_eq!(login_end(&config), Some(490));
    }

    #[test]
    fn remove_account_by_name() {
        let mut config = Config::default();
        config.accounts.push(oauth_account("a@x.com", "uuid-a"));
        assert!(config.remove_account("a@x.com"));
        assert!(!config.remove_account("a@x.com"));
        assert!(config.accounts.is_empty());
    }

    /// `.prd/28` trace T2 4: removing an account also drops the entries keyed
    /// by its name — pool assignment, pause and ceilings — and only those.
    #[test]
    fn remove_account_drops_its_pool_pause_and_limit_entries() {
        let mut config = Config::default();
        config.accounts.push(oauth_account("a@x.com", "uuid-a"));
        config.accounts.push(oauth_account("b@x.com", "uuid-b"));
        let limits = AccountLimits {
            seven_day_max: Some(0.5),
            fable_weekly_max: None,
        };
        for name in ["a@x.com", "b@x.com"] {
            config.account_pools.insert(
                name.into(),
                AccountPool {
                    pool: "lent".into(),
                    until: None,
                    until_source: None,
                },
            );
            config.paused_accounts.insert(name.into());
            config.account_limits.insert(name.into(), limits);
        }
        assert!(config.remove_account("a@x.com"));
        assert!(!config.account_pools.contains_key("a@x.com"));
        assert!(!config.paused_accounts.contains("a@x.com"));
        assert!(!config.account_limits.contains_key("a@x.com"));
        assert!(config.account_pools.contains_key("b@x.com"));
        assert!(config.paused_accounts.contains("b@x.com"));
        assert!(config.account_limits.contains_key("b@x.com"));
    }

    /// Demo mode aliases account names at load; the `account_pools` keys are
    /// the same names, so they alias the same way and still match.
    #[test]
    fn demo_aliasing_covers_account_pool_keys() {
        let mut config = Config::default();
        config.accounts.push(oauth_account("a@x.com", "uuid-a"));
        config.account_pools.insert(
            "a@x.com".into(),
            AccountPool {
                pool: "lent".into(),
                until: Some(1),
                until_source: None,
            },
        );
        alias_account_names(&mut config, crate::demo::alias_always);
        let alias = crate::demo::alias_always("a@x.com");
        assert_ne!(alias, "a@x.com");
        assert_eq!(config.accounts[0].name, alias);
        assert_eq!(
            config.account_pools.keys().collect::<Vec<_>>(),
            vec![&alias]
        );
        assert_eq!(config.account_pools[&alias].until, Some(1));
    }

    #[test]
    fn atomic_save_leaves_no_temp_files() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        save_path(&path, &Config::default()).expect("save");
        save_path(&path, &Config::default()).expect("overwrite");

        let entries: Vec<_> = fs::read_dir(dir.path())
            .expect("read dir")
            .map(|e| e.expect("entry").file_name())
            .collect();
        assert_eq!(entries, vec![std::ffi::OsString::from("llmux.json")]);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::metadata(&path).expect("meta").permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "mode {mode:o}");
        }
    }

    #[test]
    fn idle_probe_defaults_are_always_on() {
        // Issue #45: the probe is ALWAYS-ON out of the box — a cold account
        // (no 7d window) gets a 1-token probe without any operator opt-in.
        // Both the Rust default and a config file missing the block entirely
        // must load enabled with an hourly sweep.
        let defaults = IdleProbeConfig::default();
        assert!(defaults.enabled, "probing on by default");
        assert_eq!(defaults.per_account_cooldown_secs, 900);
        assert_eq!(defaults.sweep_secs, 900, "15-min sweep by default");
        assert_eq!(
            defaults.stale_after_secs, 900,
            "stale windows re-probe by default (Z 2026-07-15 cold-refresh)"
        );

        let parsed: IdleProbeConfig = serde_json::from_str("{}").expect("empty block parses");
        assert_eq!(parsed, defaults, "missing fields load always-on");
    }

    #[test]
    fn legacy_idle_probe_default_triple_upgrades_to_always_on() {
        // A config written by a pre-#45 build for a user who never touched the
        // block carries EXACTLY the old conservative triple. That is
        // indistinguishable from "unset", so load_path must treat it as unset
        // and adopt the new always-on defaults (else it would pin probing off).
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        fs::write(
            &path,
            r#"{ "version": 1, "proxy": { "idle_probe": {
                "enabled": false, "per_account_cooldown_secs": 3600, "sweep_secs": 0 } } }"#,
        )
        .expect("write");

        let loaded = load_path(&path).expect("load");
        assert_eq!(
            loaded.proxy.idle_probe,
            IdleProbeConfig::default(),
            "legacy triple upgrades to always-on"
        );
        assert!(loaded.proxy.idle_probe.enabled);
        assert_eq!(loaded.proxy.idle_probe.sweep_secs, 900);
    }

    #[test]
    fn legacy_idle_probe_hourly_default_upgrades_to_cold_refresh() {
        // A config written by a #45-era build for a user who never touched the
        // block carries EXACTLY the old always-on hourly quadruple — also
        // indistinguishable from "unset", so it adopts the 15-min cold-refresh
        // defaults (Z 2026-07-15) instead of pinning the hourly cadence.
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        fs::write(
            &path,
            r#"{ "version": 1, "proxy": { "idle_probe": {
                "enabled": true, "per_account_cooldown_secs": 3600, "sweep_secs": 3600 } } }"#,
        )
        .expect("write");

        let loaded = load_path(&path).expect("load");
        assert_eq!(loaded.proxy.idle_probe, IdleProbeConfig::default());
        assert_eq!(loaded.proxy.idle_probe.sweep_secs, 900);
    }

    #[test]
    fn explicit_idle_probe_opt_out_survives_load_unchanged() {
        // enabled=false BUT with a non-default cooldown → an operator's explicit
        // post-upgrade opt-out, not the legacy triple. It must load verbatim.
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        fs::write(
            &path,
            r#"{ "version": 1, "proxy": { "idle_probe": {
                "enabled": false, "per_account_cooldown_secs": 7200, "sweep_secs": 0 } } }"#,
        )
        .expect("write");

        let loaded = load_path(&path).expect("load");
        assert_eq!(
            loaded.proxy.idle_probe,
            IdleProbeConfig {
                enabled: false,
                per_account_cooldown_secs: 7200,
                sweep_secs: 0,
                stale_after_secs: 900,
            },
            "an explicit non-default opt-out is kept verbatim"
        );
    }

    #[test]
    fn missing_idle_probe_block_loads_always_on_via_load_path() {
        // A config with no idle_probe (or no proxy) block at all loads the
        // always-on defaults through the serde defaults — no migration needed.
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        fs::write(&path, r#"{ "version": 1 }"#).expect("write");

        let loaded = load_path(&path).expect("load");
        assert_eq!(loaded.proxy.idle_probe, IdleProbeConfig::default());
        assert!(loaded.proxy.idle_probe.enabled);
    }

    #[test]
    fn config_path_env_override() {
        // Only this test touches LLMUX_CONFIG; every other test uses
        // the *_path variants, so no env race across the parallel runner.
        std::env::set_var(CONFIG_ENV, "/tmp/llmux-override.json");
        let path = config_path().expect("path");
        std::env::remove_var(CONFIG_ENV);
        assert_eq!(path, PathBuf::from("/tmp/llmux-override.json"));
    }

    /// `tui_theme`: a config that does not name it means `new`, and no
    /// unrelated write adds the key to it; the two names load as themselves
    /// and survive a write; anything else, `null` included, fails the load
    /// with a message that names the field.
    #[test]
    fn tui_theme_loads_by_name_and_is_never_added_to_a_config() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let load = |body: &str| {
            fs::write(&path, body).expect("write");
            load_path(&path)
        };
        let after_a_write = || {
            update_path(&path, |c| c.tui_effects = false).expect("unrelated write");
            fs::read_to_string(&path).expect("read")
        };

        let config = load(r#"{ "version": 1 }"#).expect("a config from before themes");
        assert_eq!(config.tui_theme, None);
        assert_eq!(config.tui_theme.unwrap_or_default(), TuiTheme::New);
        assert_eq!(config.version, 1);
        let raw = after_a_write();
        assert!(!raw.contains("tui_theme"), "{raw}");

        for (name, theme) in [("classic", TuiTheme::Classic), ("new", TuiTheme::New)] {
            let config = load(&format!(r#"{{ "tui_theme": "{name}" }}"#)).expect(name);
            assert_eq!(config.tui_theme, Some(theme));
            assert_eq!(theme.as_str(), name);
            let raw = after_a_write();
            assert!(raw.contains(&format!(r#""tui_theme": "{name}""#)), "{raw}");
        }

        for bad in [
            r#""dark""#,
            r#""New""#,
            r#"" new""#,
            r#""""#,
            "null",
            "1",
            "true",
        ] {
            let err = load(&format!(r#"{{ "tui_theme": {bad} }}"#))
                .expect_err(bad)
                .to_string();
            assert!(
                err.contains("tui_theme") && err.contains("classic") && err.contains("new"),
                "{bad}: {err}"
            );
        }
    }
}
