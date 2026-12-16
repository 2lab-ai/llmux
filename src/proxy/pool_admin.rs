//! Operator writes for subscription pools (`.prd/28-account-lending-and-key-
//! pools.md`, trace T2): validation and the config edit of each write, as
//! pure functions over a freshly read [`Config`].
//!
//! The `/llmux/pools*` and `/llmux/keys/pools` handlers run one of these
//! inside a single read-merge-write (`AppState::mutate_pool_config`): a
//! validation failure returns before anything is written, so the config file
//! is untouched; only a successful edit is saved and then applied live.

use crate::config::{normalize_pool_order, AccountPool, Config, PoolConfig, SchedulerMode};
use crate::scheduler::PoolId;

/// Longest accepted named-pool name.
pub const MAX_POOL_NAME_LEN: usize = 32;

/// The furthest an explicit loan end time may be (30 days), as for save mode:
/// a month also catches an epoch sent in milliseconds.
pub const MAX_LEND_AHEAD_SECS: u64 = 30 * 86_400;

/// `until: "reset"` ends the loan this long before the weekly reset.
pub const RESET_LEAD_SECS: u64 = 3_600;

/// `until_source` of an end time taken from the account's weekly reset.
pub const UNTIL_SOURCE_RESET: &str = AccountPool::UNTIL_SOURCE_RESET;

/// Name the CLI accepts as an alias of `shared`; never a named pool, so the
/// alias can not hide one.
const GLOBAL_ALIAS: &str = "global";

/// Why a pool write was refused (400) or could not be persisted.
#[derive(Debug)]
pub enum PoolAdminError {
    /// The request does not hold against the current config; the plain
    /// reason goes back to the caller. Nothing was written.
    Invalid(String),
    /// Reading or writing the config failed.
    Config(crate::config::ConfigError),
}

fn invalid(reason: impl Into<String>) -> PoolAdminError {
    PoolAdminError::Invalid(reason.into())
}

/// The requested end of a loan (`assign`'s `until`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UntilRequest {
    /// The account's next weekly reset minus [`RESET_LEAD_SECS`].
    Reset,
    /// An absolute time, epoch seconds.
    At(u64),
}

/// Parse `assign`'s `until`: absent / `null` = no end time, `"reset"`, or
/// epoch seconds.
pub fn parse_until(value: Option<&serde_json::Value>) -> Result<Option<UntilRequest>, String> {
    match value {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(s)) if s == UNTIL_SOURCE_RESET => {
            Ok(Some(UntilRequest::Reset))
        }
        Some(value) => value
            .as_u64()
            .map(|at| Some(UntilRequest::At(at)))
            .ok_or_else(|| format!("until must be \"reset\" or epoch seconds (got {value})")),
    }
}

/// Parse a pool `mode`: absent / `null` = follow the global scheduler mode.
pub fn parse_mode(value: Option<&str>) -> Result<Option<SchedulerMode>, String> {
    match value {
        None => Ok(None),
        Some("default") => Ok(Some(SchedulerMode::Default)),
        Some("round-robin") => Ok(Some(SchedulerMode::RoundRobin)),
        Some(other) => Err(format!(
            "mode must be \"default\" or \"round-robin\" (got {other:?})"
        )),
    }
}

/// A named pool's name: kebab-case (`a-z`, `0-9`, single inner hyphens), at
/// most [`MAX_POOL_NAME_LEN`] characters, and never an implicit pool name
/// (`shared`, `key:*`) or the CLI's `global` alias.
pub fn validate_pool_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("pool name is required".into());
    }
    if PoolId::is_implicit_name(name) || name == GLOBAL_ALIAS {
        return Err(format!(
            "{name:?} is reserved: shared and key:<id> pools always exist, and global means shared"
        ));
    }
    if name.len() > MAX_POOL_NAME_LEN {
        return Err(format!(
            "pool name {name:?} is longer than {MAX_POOL_NAME_LEN} characters"
        ));
    }
    let kebab = name.split('-').all(|part| {
        !part.is_empty()
            && part
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    });
    if !kebab {
        return Err(format!(
            "pool name {name:?} must be kebab-case: lowercase letters and digits, joined by single hyphens"
        ));
    }
    Ok(())
}

/// Whether `id` is a live client key in `config` (not revoked; a suspended
/// key is live, `.prd/28` rule 6).
fn is_live_key(config: &Config, id: &str) -> bool {
    config
        .client_keys
        .iter()
        .any(|key| key.id == id && key.revoked_at_ms.is_none())
}

fn require_live_key(config: &Config, id: &str) -> Result<(), PoolAdminError> {
    if is_live_key(config, id) {
        Ok(())
    } else {
        Err(invalid(format!("no live client key with id {id:?}")))
    }
}

fn require_named_pool(config: &Config, name: &str) -> Result<(), PoolAdminError> {
    if !PoolId::is_implicit_name(name) && config.pools.contains_key(name) {
        Ok(())
    } else {
        Err(invalid(format!("no pool named {name:?}")))
    }
}

/// A pool order (`key_pools` value, `default_pools`) as it is stored:
/// normalized (`shared` and duplicates dropped), every entry an existing
/// named pool.
fn checked_order(config: &Config, order: &[String]) -> Result<Vec<String>, PoolAdminError> {
    let order = normalize_pool_order(order);
    for name in &order {
        require_named_pool(config, name)?;
    }
    Ok(order)
}

/// One account's assignment as written: the account and its
/// `account_pools` entry (`pool: "shared"` and no end time when it is in
/// `shared`, which is stored as no entry).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assigned {
    pub account: String,
    pub entry: AccountPool,
}

impl Assigned {
    /// The `entry` object of the `POST /llmux/pools/assign` answer.
    pub fn to_json(&self) -> serde_json::Value {
        let mut json = serde_json::json!({
            "account": self.account,
            "pool": self.entry.pool,
        });
        if let Some(until) = self.entry.until {
            json["until"] = serde_json::json!(until);
        }
        if let Some(source) = &self.entry.until_source {
            json["until_source"] = serde_json::json!(source);
        }
        json
    }
}

/// `POST /llmux/pools/assign`: move `account` into `pool` (`shared`,
/// `key:<live key id>` or an existing named pool), optionally until a time.
///
/// `weekly_reset` is the account's live 7d `resets_at` (epoch seconds) when a
/// reading exists. `until: "reset"` resolves to it minus [`RESET_LEAD_SECS`]
/// now; with no reading (or one already past) it is stored as
/// `until_source: "reset"` with no `until`, to be resolved at the first
/// reading. A resolved or explicit end time must be in the future and at
/// most [`MAX_LEND_AHEAD_SECS`] away. Assigning `shared` removes the entry.
pub fn assign(
    config: &mut Config,
    account: &str,
    pool: &str,
    until: Option<UntilRequest>,
    weekly_reset: Option<u64>,
    now: u64,
) -> Result<Assigned, PoolAdminError> {
    if !config.accounts.iter().any(|a| a.name == account) {
        return Err(invalid(format!("no account named {account:?}")));
    }
    if pool == PoolId::SHARED {
        if until.is_some() {
            return Err(invalid(
                "until needs a key or named pool: shared is global use and has no end",
            ));
        }
        config.account_pools.remove(account);
        return Ok(Assigned {
            account: account.to_string(),
            entry: AccountPool {
                pool: PoolId::SHARED.to_string(),
                until: None,
                until_source: None,
            },
        });
    }
    match pool.strip_prefix(PoolId::KEY_PREFIX) {
        Some(id) => require_live_key(config, id)?,
        None => require_named_pool(config, pool)?,
    }
    let check_ahead = |at: u64| -> Result<u64, PoolAdminError> {
        if at <= now {
            return Err(invalid(format!("until {at} is not in the future")));
        }
        if at - now > MAX_LEND_AHEAD_SECS {
            return Err(invalid(format!(
                "until {at} is more than 30 days away (epoch seconds expected)"
            )));
        }
        Ok(at)
    };
    let (until, until_source) = match until {
        None => (None, None),
        Some(UntilRequest::At(at)) => (Some(check_ahead(at)?), None),
        Some(UntilRequest::Reset) => match weekly_reset.filter(|&reset| reset > now) {
            Some(reset) => {
                let at = reset.saturating_sub(RESET_LEAD_SECS);
                if at <= now {
                    return Err(invalid(format!(
                        "the weekly reset of {account:?} is less than an hour away, so a loan until reset would end at once"
                    )));
                }
                (Some(check_ahead(at)?), Some(UNTIL_SOURCE_RESET.to_string()))
            }
            None => (None, Some(UNTIL_SOURCE_RESET.to_string())),
        },
    };
    let entry = AccountPool {
        pool: pool.to_string(),
        until,
        until_source,
    };
    config
        .account_pools
        .insert(account.to_string(), entry.clone());
    Ok(Assigned {
        account: account.to_string(),
        entry,
    })
}

/// `POST /llmux/pools`: create a named pool, or replace its settings. `mode`
/// `None` = the pool follows the global scheduler mode. Returns whether the
/// pool is new.
pub fn upsert_pool(
    config: &mut Config,
    name: &str,
    mode: Option<SchedulerMode>,
) -> Result<bool, PoolAdminError> {
    validate_pool_name(name).map_err(PoolAdminError::Invalid)?;
    let created = config
        .pools
        .insert(name.to_string(), PoolConfig { mode })
        .is_none();
    Ok(created)
}

/// `POST /llmux/pools/mode`: set the selection mode of a named pool or of a
/// live key's own `key:<id>` pool (`.prd/28` rule 4, R4); `None` = the pool
/// follows the global scheduler mode again. A key pool's mode is stored as
/// `pools["key:<id>"] = {mode}` and the entry is removed when cleared; a
/// named pool keeps its entry. `shared` is refused: it always follows
/// `scheduler.mode`. Returns the stored mode.
pub fn set_pool_mode(
    config: &mut Config,
    pool: &str,
    mode: Option<SchedulerMode>,
) -> Result<Option<SchedulerMode>, PoolAdminError> {
    if pool == PoolId::SHARED || pool == GLOBAL_ALIAS {
        return Err(invalid(
            "shared follows the scheduler's mode (scheduler.mode); set that instead",
        ));
    }
    match pool.strip_prefix(PoolId::KEY_PREFIX) {
        Some(id) => {
            require_live_key(config, id)?;
            match mode {
                Some(mode) => {
                    config
                        .pools
                        .insert(pool.to_string(), PoolConfig { mode: Some(mode) });
                }
                None => {
                    config.pools.remove(pool);
                }
            }
        }
        None => {
            require_named_pool(config, pool)?;
            if let Some(named) = config.pools.get_mut(pool) {
                named.mode = mode;
            }
        }
    }
    Ok(mode)
}

/// `POST /llmux/pools/remove`: delete a named pool. Refused while any
/// account is in it, any key's `key_pools` lists it, or `default_pools`
/// lists it.
pub fn remove_pool(config: &mut Config, name: &str) -> Result<(), PoolAdminError> {
    require_named_pool(config, name)?;
    let members: Vec<&str> = config
        .account_pools
        .iter()
        .filter(|(_, entry)| entry.pool == name)
        .map(|(account, _)| account.as_str())
        .collect();
    if !members.is_empty() {
        return Err(invalid(format!(
            "pool {name:?} still has {} subscription(s) ({}); move them out first",
            members.len(),
            members.join(", ")
        )));
    }
    let keys: Vec<&str> = config
        .key_pools
        .iter()
        .filter(|(_, order)| order.iter().any(|pool| pool == name))
        .map(|(key, _)| key.as_str())
        .collect();
    if !keys.is_empty() {
        return Err(invalid(format!(
            "pool {name:?} is in the pool order of key(s) {}; change those orders first",
            keys.join(", ")
        )));
    }
    if config.default_pools.iter().any(|pool| pool == name) {
        return Err(invalid(format!(
            "pool {name:?} is in default_pools; change the default order first"
        )));
    }
    config.pools.remove(name);
    Ok(())
}

/// `POST /llmux/pools/default`: the extra pools of keys without their own
/// order and of the built-in tenants. Returns the stored (normalized) order.
pub fn set_default_pools(
    config: &mut Config,
    pools: &[String],
) -> Result<Vec<String>, PoolAdminError> {
    let order = checked_order(config, pools)?;
    config.default_pools = order.clone();
    Ok(order)
}

/// `POST /llmux/keys/pools`: a live key's extra pools. `None` removes the
/// key's entry (it follows `default_pools` again); `Some` stores the
/// normalized order, where an empty one means "no extra pools" (not
/// `default_pools`). Returns what is stored.
pub fn set_key_pools(
    config: &mut Config,
    id: &str,
    pools: Option<&[String]>,
) -> Result<Option<Vec<String>>, PoolAdminError> {
    require_live_key(config, id)?;
    match pools {
        None => {
            config.key_pools.remove(id);
            Ok(None)
        }
        Some(pools) => {
            let order = checked_order(config, pools)?;
            config.key_pools.insert(id.to_string(), order.clone());
            Ok(Some(order))
        }
    }
}

/// A revoked key's pools end with it (`.prd/28` rule 6): its `key_pools`
/// entry and its own pool's mode are dropped, and its dedicated members
/// return to `shared` (their entries are removed). Returns the accounts that
/// returned.
pub fn release_key(config: &mut Config, id: &str) -> Vec<String> {
    config.key_pools.remove(id);
    let dedicated = PoolId::for_key(id).0;
    config.pools.remove(&dedicated);
    let returned: Vec<String> = config
        .account_pools
        .iter()
        .filter(|(_, entry)| entry.pool == dedicated)
        .map(|(account, _)| account.clone())
        .collect();
    config
        .account_pools
        .retain(|_, entry| entry.pool != dedicated);
    returned
}

/// What one loan tick wrote (`.prd/28` rule 5, trace T3).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LoansSettled {
    /// `(account, until)`: a pending `until: "reset"` resolved and stored.
    pub resolved: Vec<(String, u64)>,
    /// `(account, pool)`: a loan whose end time had passed, returned to
    /// `shared` and paused.
    pub ended: Vec<(String, String)>,
    /// Accounts due to end that the config does not list (removed from the
    /// file while the daemon still serves them): nothing to end, so they
    /// stay refused live until the roster is re-applied.
    pub missing: Vec<String>,
    /// Accounts due to end whose entry in the config no longer ends now (it
    /// is gone, or names another end): the file already moved past the live
    /// state, which the caller re-applies.
    pub stale: Vec<String>,
}

/// The loan tick's config edit, against a fresh read (`.prd/28` rule 5,
/// trace T3). The live state chose the candidates; each is re-checked here,
/// so an entry the operator changed in between is left alone.
///
/// - `resets`: `(account, weekly reset)` for loans whose end waits on the
///   reset reading. An entry that still waits on it gets
///   `until = reset − RESET_LEAD_SECS`, once; an entry that already has an
///   `until` is never moved.
/// - `due`: accounts whose loan's end time has passed. Each one, and each
///   loan just resolved to a time already past, whose stored `until` is at
///   or before `now` loses its entry (back to `shared`) and is paused. A due
///   account the config does not list is left alone and reported in
///   `missing`; one whose entry no longer ends now, in `stale`.
pub fn settle_loans(
    config: &mut Config,
    resets: &[(String, u64)],
    due: &[String],
    now: u64,
) -> LoansSettled {
    let mut settled = LoansSettled::default();
    for (account, reset) in resets {
        if let Some(entry) = config
            .account_pools
            .get_mut(account)
            .filter(|entry| entry.awaits_reset_reading())
        {
            let until = reset.saturating_sub(RESET_LEAD_SECS);
            entry.until = Some(until);
            settled.resolved.push((account.clone(), until));
        }
    }
    let candidates: Vec<String> = due
        .iter()
        .chain(settled.resolved.iter().map(|(account, _)| account))
        .cloned()
        .collect();
    for account in candidates {
        if !config.accounts.iter().any(|a| a.name == account) {
            if due.contains(&account) && !settled.missing.contains(&account) {
                settled.missing.push(account);
            }
            continue;
        }
        let ended = config
            .account_pools
            .get(&account)
            .and_then(|entry| entry.until)
            .is_some_and(|until| until <= now);
        if !ended {
            if due.contains(&account) && !settled.stale.contains(&account) {
                settled.stale.push(account);
            }
            continue;
        }
        if let Some(entry) = config.account_pools.remove(&account) {
            config.paused_accounts.insert(account.clone());
            settled.ended.push((account, entry.pool));
        }
    }
    settled
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AccountConfig, AccountCredential, ClientKey, ClientKeyKind};

    const NOW: u64 = 1_800_000_000;

    fn account(name: &str) -> AccountConfig {
        AccountConfig {
            name: name.to_string(),
            credential: AccountCredential::Apikey {
                api_key: format!("sk-{name}"),
            },
        }
    }

    fn key(id: &str, revoked: bool) -> ClientKey {
        ClientKey {
            id: id.to_string(),
            name: format!("name-{id}"),
            email: None,
            kind: ClientKeyKind::Default,
            key_prefix: "lmk-test".into(),
            key_digest: format!("sha256:{id}"),
            account_manager_grant: None,
            retired_digests: Vec::new(),
            suspended: false,
            created_at_ms: 1,
            revoked_at_ms: revoked.then_some(2),
        }
    }

    fn names(order: &[&str]) -> Vec<String> {
        order.iter().map(|n| n.to_string()).collect()
    }

    fn config() -> Config {
        let mut config = Config {
            accounts: vec![account("a"), account("b")],
            ..Default::default()
        };
        config.client_keys.push(key("k-1", false));
        config.client_keys.push(key("k-old", true));
        config.pools.insert("lent".into(), PoolConfig::default());
        config
    }

    fn reason(err: PoolAdminError) -> String {
        match err {
            PoolAdminError::Invalid(reason) => reason,
            PoolAdminError::Config(err) => panic!("expected a validation error, got {err}"),
        }
    }

    #[test]
    fn assign_accepts_shared_a_live_key_and_a_named_pool() {
        let mut config = config();
        let done = assign(&mut config, "a", "key:k-1", None, None, NOW).expect("key");
        assert_eq!(done.entry.pool, "key:k-1");
        assert_eq!(config.account_pools["a"].pool, "key:k-1");
        assign(&mut config, "b", "lent", None, None, NOW).expect("named");
        assert_eq!(config.account_pools["b"].pool, "lent");
        // Shared removes the entry.
        let done = assign(&mut config, "a", "shared", None, None, NOW).expect("shared");
        assert_eq!(
            done.to_json(),
            serde_json::json!({"account": "a", "pool": "shared"})
        );
        assert!(!config.account_pools.contains_key("a"));
    }

    /// Scenario 9: an unknown pool, an unknown or revoked key, an unknown
    /// account — each refused with a reason, and the config is unchanged.
    #[test]
    fn assign_refuses_unknown_targets_without_changing_the_config() {
        for (account, pool) in [
            ("a", "ghost"),
            ("a", "key:k-ghost"),
            ("a", "key:k-old"),
            ("a", "key:"),
            ("ghost", "lent"),
        ] {
            let mut config = config();
            let before = config.clone();
            let err = assign(&mut config, account, pool, None, None, NOW).expect_err(pool);
            assert!(!reason(err).is_empty());
            assert_eq!(config, before, "{account} → {pool}");
        }
    }

    #[test]
    fn assign_until_epoch_must_be_ahead_and_within_30_days() {
        let mut config = config();
        let done = assign(
            &mut config,
            "a",
            "lent",
            Some(UntilRequest::At(NOW + 60)),
            None,
            NOW,
        )
        .expect("ahead");
        assert_eq!(done.entry.until, Some(NOW + 60));
        assert_eq!(done.entry.until_source, None);
        for at in [NOW, NOW - 1, NOW + MAX_LEND_AHEAD_SECS + 1] {
            let mut config = config.clone();
            let before = config.clone();
            assert!(assign(
                &mut config,
                "b",
                "lent",
                Some(UntilRequest::At(at)),
                None,
                NOW
            )
            .is_err());
            assert_eq!(config, before);
        }
        // Shared has no end.
        let before = config.clone();
        assert!(assign(
            &mut config,
            "a",
            "shared",
            Some(UntilRequest::At(NOW + 60)),
            None,
            NOW
        )
        .is_err());
        assert_eq!(config, before);
    }

    /// `until: "reset"` with a reading resolves now to `resets_at − 1 h` and
    /// records where it came from; without one (or with one already past)
    /// only the source is stored.
    #[test]
    fn assign_until_reset_resolves_from_a_live_reading_or_stays_pending() {
        let mut config = config();
        let reset = NOW + 10 * 3_600;
        let done = assign(
            &mut config,
            "a",
            "key:k-1",
            Some(UntilRequest::Reset),
            Some(reset),
            NOW,
        )
        .expect("reading");
        assert_eq!(done.entry.until, Some(reset - 3_600));
        assert_eq!(done.entry.until_source.as_deref(), Some("reset"));
        assert_eq!(
            done.to_json(),
            serde_json::json!({
                "account": "a", "pool": "key:k-1",
                "until": reset - 3_600, "until_source": "reset",
            })
        );

        for reading in [None, Some(NOW), Some(NOW - 600)] {
            let done = assign(
                &mut config,
                "b",
                "lent",
                Some(UntilRequest::Reset),
                reading,
                NOW,
            )
            .expect("no reading");
            assert_eq!(done.entry.until, None, "{reading:?}");
            assert_eq!(done.entry.until_source.as_deref(), Some("reset"));
        }

        // Under an hour to the reset: the loan would end at once.
        let before = config.clone();
        assert!(assign(
            &mut config,
            "a",
            "lent",
            Some(UntilRequest::Reset),
            Some(NOW + 1_800),
            NOW
        )
        .is_err());
        assert_eq!(config, before);
    }

    #[test]
    fn until_and_mode_parse_loosely_typed_input() {
        assert_eq!(parse_until(None), Ok(None));
        assert_eq!(parse_until(Some(&serde_json::Value::Null)), Ok(None));
        assert_eq!(
            parse_until(Some(&serde_json::json!("reset"))),
            Ok(Some(UntilRequest::Reset))
        );
        assert_eq!(
            parse_until(Some(&serde_json::json!(NOW))),
            Ok(Some(UntilRequest::At(NOW)))
        );
        for bad in [
            serde_json::json!("tomorrow"),
            serde_json::json!(-5),
            serde_json::json!(1.5),
            serde_json::json!(true),
        ] {
            assert!(parse_until(Some(&bad)).is_err(), "{bad}");
        }
        assert_eq!(parse_mode(None), Ok(None));
        assert_eq!(
            parse_mode(Some("default")),
            Ok(Some(SchedulerMode::Default))
        );
        assert_eq!(
            parse_mode(Some("round-robin")),
            Ok(Some(SchedulerMode::RoundRobin))
        );
        assert!(parse_mode(Some("roundrobin")).is_err());
    }

    #[test]
    fn pool_names_are_kebab_case_and_never_implicit() {
        for good in ["lent", "team-a", "z9", "a-b-c-1", &"a".repeat(32)] {
            assert_eq!(validate_pool_name(good), Ok(()), "{good}");
        }
        for bad in [
            "",
            "shared",
            "global",
            "key:k-1",
            "Lent",
            "team_a",
            "-lent",
            "lent-",
            "a--b",
            "with space",
            &"a".repeat(33),
        ] {
            assert!(validate_pool_name(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn upsert_pool_creates_then_replaces_the_mode() {
        let mut config = config();
        assert!(upsert_pool(&mut config, "team", Some(SchedulerMode::RoundRobin)).expect("new"));
        assert_eq!(config.pools["team"].mode, Some(SchedulerMode::RoundRobin));
        assert!(!upsert_pool(&mut config, "team", None).expect("update"));
        assert_eq!(config.pools["team"].mode, None, "no mode = follow global");
        let before = config.clone();
        assert!(upsert_pool(&mut config, "shared", None).is_err());
        assert_eq!(config, before);
    }

    /// Scenario 9: removing a pool that is unknown, non-empty, or listed by a
    /// key or by `default_pools` is refused and changes nothing.
    #[test]
    fn remove_pool_refuses_while_the_pool_is_in_use() {
        let refused = |configure: &dyn Fn(&mut Config), name: &str| {
            let mut config = config();
            configure(&mut config);
            let before = config.clone();
            let err = remove_pool(&mut config, name).expect_err(name);
            assert_eq!(config, before);
            reason(err)
        };
        refused(&|_| {}, "ghost");
        refused(&|_| {}, "shared");
        let member = refused(
            &|c| {
                assign(c, "a", "lent", None, None, NOW).expect("assign");
            },
            "lent",
        );
        assert!(member.contains("(a)"), "{member}");
        refused(
            &|c| {
                c.key_pools.insert("k-1".into(), names(&["lent"]));
            },
            "lent",
        );
        refused(&|c| c.default_pools = names(&["lent"]), "lent");

        let mut config = config();
        remove_pool(&mut config, "lent").expect("unused pool");
        assert!(!config.pools.contains_key("lent"));
    }

    /// Scenario 9: `[shared, lent]` is stored as `[lent]`; an unknown pool
    /// or a `key:` pool in an order is refused.
    #[test]
    fn orders_are_normalized_and_checked() {
        let mut config = config();
        assert_eq!(
            set_key_pools(
                &mut config,
                "k-1",
                Some(&names(&["shared", "lent", "lent"]))
            )
            .expect("key"),
            Some(names(&["lent"]))
        );
        assert_eq!(config.key_pools["k-1"], names(&["lent"]));
        assert_eq!(
            set_default_pools(&mut config, &names(&["shared", "lent"])).expect("default"),
            names(&["lent"])
        );
        assert_eq!(config.default_pools, names(&["lent"]));
        // An empty order is kept (no extras); None removes the entry.
        assert_eq!(
            set_key_pools(&mut config, "k-1", Some(&names(&["shared"]))).expect("empty"),
            Some(Vec::new())
        );
        assert_eq!(config.key_pools["k-1"], Vec::<String>::new());
        assert_eq!(
            set_key_pools(&mut config, "k-1", None).expect("clear"),
            None
        );
        assert!(!config.key_pools.contains_key("k-1"));

        for (id, order) in [
            ("k-1", names(&["ghost"])),
            ("k-1", names(&["key:k-1"])),
            ("k-ghost", names(&["lent"])),
            ("k-old", names(&["lent"])),
        ] {
            let mut config = config.clone();
            let before = config.clone();
            assert!(
                set_key_pools(&mut config, id, Some(&order)).is_err(),
                "{id} {order:?}"
            );
            assert_eq!(config, before);
        }
        let before = config.clone();
        assert!(set_default_pools(&mut config, &names(&["lent", "ghost"])).is_err());
        assert_eq!(config, before);
    }

    #[test]
    fn release_key_drops_its_order_and_returns_its_members() {
        let mut config = config();
        assign(&mut config, "a", "key:k-1", None, None, NOW).expect("a");
        assign(&mut config, "b", "lent", None, None, NOW).expect("b");
        config.key_pools.insert("k-1".into(), names(&["lent"]));
        set_pool_mode(&mut config, "key:k-1", Some(SchedulerMode::RoundRobin)).expect("mode");
        assert_eq!(release_key(&mut config, "k-1"), names(&["a"]));
        assert!(!config.key_pools.contains_key("k-1"));
        assert!(!config.account_pools.contains_key("a"));
        assert!(!config.pools.contains_key("key:k-1"), "its mode goes too");
        assert_eq!(config.account_pools["b"].pool, "lent", "other pools stay");
        assert!(config.pools.contains_key("lent"));
    }

    /// Rule 4 (R4): a named pool or a live key's own pool sets its mode;
    /// `None` follows the scheduler again. A key pool's mode is stored as
    /// `pools["key:<id>"]` and removed, not emptied, when cleared; a named
    /// pool keeps its entry. `shared`, `global`, an unknown pool and a
    /// revoked or unknown key are refused and change nothing.
    #[test]
    fn set_pool_mode_on_named_and_key_pools() {
        let mut config = config();
        let round_robin = Some(SchedulerMode::RoundRobin);
        assert_eq!(
            set_pool_mode(&mut config, "key:k-1", round_robin).expect("key"),
            round_robin
        );
        assert_eq!(config.pools["key:k-1"].mode, round_robin);
        set_pool_mode(&mut config, "lent", round_robin).expect("named");
        assert_eq!(config.pools["lent"].mode, round_robin);

        set_pool_mode(&mut config, "key:k-1", None).expect("follow");
        assert!(!config.pools.contains_key("key:k-1"));
        set_pool_mode(&mut config, "lent", None).expect("follow");
        assert_eq!(config.pools["lent"].mode, None);
        assert!(config.pools.contains_key("lent"), "the named pool stays");

        for pool in [
            "shared",
            "global",
            "ghost",
            "key:k-old",
            "key:k-ghost",
            "key:",
        ] {
            let before = config.clone();
            let err = set_pool_mode(&mut config, pool, round_robin).expect_err(pool);
            assert!(!reason(err).is_empty(), "{pool}");
            assert_eq!(config, before, "{pool}");
        }
    }

    // ---- loan tick (`.prd/28` rule 5, trace T3) ----

    fn lend(config: &mut Config, account: &str, until: Option<u64>, source: Option<&str>) {
        config.account_pools.insert(
            account.into(),
            AccountPool {
                pool: "key:k-1".into(),
                until,
                until_source: source.map(str::to_string),
            },
        );
    }

    /// A pending `until: "reset"` is resolved once from the reset; a later
    /// reset, and an entry that already has an `until`, never move it.
    #[test]
    fn settle_loans_resolves_a_pending_reset_once() {
        let mut config = config();
        lend(&mut config, "a", None, Some("reset"));
        lend(&mut config, "b", Some(NOW + 600), Some("reset"));
        let reset = NOW + 10 * 3_600;
        let resets = vec![("a".to_string(), reset), ("b".to_string(), reset)];
        let done = settle_loans(&mut config, &resets, &[], NOW);
        assert_eq!(done.resolved, vec![("a".to_string(), reset - 3_600)]);
        assert!(done.ended.is_empty());
        assert_eq!(config.account_pools["a"].until, Some(reset - 3_600));
        assert_eq!(config.account_pools["b"].until, Some(NOW + 600));
        let next_week = vec![("a".to_string(), reset + 7 * 86_400)];
        assert_eq!(
            settle_loans(&mut config, &next_week, &[], NOW),
            LoansSettled::default()
        );
        assert_eq!(config.account_pools["a"].until, Some(reset - 3_600));
    }

    /// A loan whose stored end has passed returns to `shared` paused; one the
    /// operator moved later in between, or already returned, is left alone.
    #[test]
    fn settle_loans_ends_only_loans_still_due_on_disk() {
        let mut config = config();
        lend(&mut config, "a", Some(NOW), None);
        lend(&mut config, "b", Some(NOW + 1), None);
        let due = names(&["a", "b", "gone"]);
        let done = settle_loans(&mut config, &[], &due, NOW);
        assert_eq!(done.ended, vec![("a".to_string(), "key:k-1".to_string())]);
        assert!(!config.account_pools.contains_key("a"));
        assert!(config.paused_accounts.contains("a"));
        assert_eq!(config.account_pools["b"].until, Some(NOW + 1));
        assert!(!config.paused_accounts.contains("b"));
        assert!(!config.paused_accounts.contains("gone"));
        // An account the config does not list, and one whose stored end is
        // not due (moved since the live state read it), are reported, not
        // edited.
        assert_eq!(done.missing, names(&["gone"]));
        assert_eq!(done.stale, names(&["b"]));
        let read = config.clone();
        assert_eq!(
            settle_loans(&mut config, &[], &due, NOW),
            LoansSettled {
                missing: names(&["gone"]),
                stale: names(&["a", "b"]),
                ..LoansSettled::default()
            },
            "a's entry is gone now too"
        );
        assert_eq!(config, read, "nothing left to edit");
    }

    /// A first reading less than an hour before the reset resolves to a time
    /// already past (rule 5 resolves the reset as it is), and the loan ends
    /// in the same write.
    #[test]
    fn settle_loans_ends_a_loan_resolved_into_the_past_at_once() {
        let mut config = config();
        lend(&mut config, "a", None, Some("reset"));
        let resets = vec![("a".to_string(), NOW + 600)];
        let done = settle_loans(&mut config, &resets, &[], NOW);
        assert_eq!(done.resolved, vec![("a".to_string(), NOW + 600 - 3_600)]);
        assert_eq!(done.ended, vec![("a".to_string(), "key:k-1".to_string())]);
        assert!(!config.account_pools.contains_key("a"));
        assert!(config.paused_accounts.contains("a"));
    }
}
