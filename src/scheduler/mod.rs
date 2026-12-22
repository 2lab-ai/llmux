//! AccountPool: owns per-account scheduler state and applies events.
//!
//! Concurrency model (see `.prd/02-architecture.md`): `PoolState` lives behind
//! `Arc<std::sync::RwLock<_>>` — every mutation is sync and IO-free, so a std
//! lock is correct (short critical sections, no `.await` while held) and lets
//! `AccountLease::drop` release synchronously. Decisions are NOT made here:
//! `select::pick` is a pure function over a `PoolSnapshot`.

pub mod affinity;
pub mod headers;
pub mod idle_probe;
pub mod select;
pub mod usage;
pub mod window;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime};

use crate::config::{AccountConfig, AccountCredential};
use crate::routing::BackendGroup;
use headers::{ParsedRateLimitHeaders, WindowReading};
use usage::{ScopedLimitReading, UsageSnapshot};
use window::{QuotaWindow, ScopedQuotaWindow, WindowSource};

/// The group slot used for the legacy (routing-disabled) selection path:
/// when callers pass `group = None`, a SINGLE shared current slot is used so
/// behavior is byte-for-byte unchanged. `Claude` is that slot. Routing-on
/// callers always pass `Some(group)`, so the legacy slot never coexists with
/// real per-group slots in one process.
const LEGACY_GROUP: BackendGroup = BackendGroup::Claude;

/// Heuristic cooldown applied to a 429 WITHOUT `retry-after`. Such a 429 is
/// almost always a transient, server-side limit (Anthropic "Server is
/// temporarily limiting requests (not your usage limit)") rather than the
/// account's own quota — a real quota 429 carries `retry-after`/reset headers,
/// and the 7d usage window is the authoritative quota gate anyway. So this
/// is SHORT (recover fast, let the client retry) and self-heals early on fresh
/// data showing capacity. A 60-minute park here would strand a fully-usable
/// account (≈2% utilized) for an hour on a momentary blip.
///
/// 8s, not 30s: a retry-after-less 429 is a per-minute-window blip, so 30s
/// over-parks. Paired with heuristic-degraded selection
/// (`select::heuristic_degraded_mode`), which serves the soonest-freed account
/// when an in-flight burst parks the whole group this way — so even this short
/// park no longer hard-locks the pool.
pub const DEFAULT_HEURISTIC_COOLDOWN: Duration = Duration::from_secs(8);

/// Utilization at/above which a window is treated as "critical" for Fable
/// scope decisions (fable-usage W2): the preemptive Fable-routing exclusion
/// (`AccountSnapshot::fable_weekly_exhausted`) and the account-wide escalation
/// of a Fable 429 (`AccountState::account_wide_critical`). Matches the ≥95%
/// bar the W0 design fixed for Fable avoidance.
pub const CRITICAL_UTILIZATION: f64 = 0.95;

/// Smallest fall in the weekly utilization, from one reading to the next, that
/// counts as quota handed back — a limit reset on the provider's site, bought
/// usage, a redeemed reset credit. Inside one window the utilization only
/// climbs, so a fall this large is a replenishment, not the rounding gap
/// between the header and usage-poll scales. It is what lets a `retry-after`
/// 429 park lift before its time (`AccountState::maybe_self_heal`).
pub const REPLENISH_MIN_DROP: f64 = 0.10;

/// Stable account identifier — the config `name`. Newtype so ids don't get
/// mixed up with credentials or display strings.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct AccountId(pub String);

impl std::fmt::Display for AccountId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// The pool a subscription belongs to (`.prd/28-account-lending-and-key-pools.md`).
/// Every account is in exactly one pool; [`PoolId::shared`] (global) always
/// exists and is where every account sits until membership is applied.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PoolId(pub String);

impl PoolId {
    /// Name of the global pool.
    pub const SHARED: &'static str = "shared";

    /// Prefix of a client key's dedicated pool: `key:<client key id>`.
    pub const KEY_PREFIX: &'static str = "key:";

    /// The global pool every key falls back to last.
    pub fn shared() -> Self {
        Self(Self::SHARED.to_string())
    }

    /// The dedicated pool of client key `key_id`.
    pub fn for_key(key_id: &str) -> Self {
        Self(format!("{}{key_id}", Self::KEY_PREFIX))
    }

    pub fn is_shared(&self) -> bool {
        self.0 == Self::SHARED
    }

    /// The client key id of a dedicated `key:<id>` pool; `None` for `shared`
    /// and named pools.
    pub fn key_id(&self) -> Option<&str> {
        self.0.strip_prefix(Self::KEY_PREFIX)
    }

    /// Whether `name` can only be an implicit pool (`shared` or `key:*`),
    /// never a named one (config `pools` may hold a `key:*` entry, but only
    /// for that key pool's mode).
    pub fn is_implicit_name(name: &str) -> bool {
        name == Self::SHARED || name.starts_with(Self::KEY_PREFIX)
    }

    /// The operator-facing label of this pool (`.prd/28` "Where the operator
    /// sets and sees it") — the one wording the status `pool_label`, the
    /// dashboard document and the TUI `pool` column share:
    ///
    /// - `shared` reads `global`;
    /// - `key:<id>` reads the key's name, looked up by `key_name` (the live key
    ///   registry); a key that is gone, or has an empty name, reads its id;
    /// - a named pool reads its name.
    ///
    /// The loan's end time is a separate field (`pool_until`); this label
    /// never carries it.
    pub fn label<'a>(&self, key_name: impl FnOnce(&str) -> Option<&'a str>) -> String {
        if self.is_shared() {
            return Self::GLOBAL_LABEL.to_string();
        }
        match self.key_id() {
            Some(id) => key_name(id)
                .filter(|name| !name.is_empty())
                .unwrap_or(id)
                .to_string(),
            None => self.0.clone(),
        }
    }

    /// The label of `shared` ([`Self::label`]).
    pub const GLOBAL_LABEL: &'static str = "global";
}

impl std::fmt::Display for PoolId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Resolve a pool name from config (`account_pools[].pool`) to the live pool
/// it denotes: `shared`; `key:<id>` while `id` is a live client key (suspended
/// included, revoked excluded); or a name in `pools`. `None` = the pool does
/// not exist (any more), and the caller falls back to `shared`.
pub fn resolve_pool(
    name: &str,
    pools: &BTreeMap<String, crate::config::PoolConfig>,
    live_key_ids: &BTreeSet<String>,
) -> Option<PoolId> {
    if name == PoolId::SHARED {
        return Some(PoolId::shared());
    }
    if let Some(key_id) = name.strip_prefix(PoolId::KEY_PREFIX) {
        return live_key_ids
            .contains(key_id)
            .then(|| PoolId(name.to_string()));
    }
    pools.contains_key(name).then(|| PoolId(name.to_string()))
}

/// One selection lane: a backend group (`None` = routing off, every group)
/// inside one pool. The selector only considers the lane's members, and each
/// lane keeps its own sticky current, Fable current and manual pin, keyed by
/// [`Lane::slot`]. A group-only caller means the `shared` lane, which is
/// exactly the per-group pool of before.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Lane {
    pub group: Option<BackendGroup>,
    pub pool: PoolId,
}

impl Lane {
    pub fn new(group: Option<BackendGroup>, pool: PoolId) -> Self {
        Self { group, pool }
    }

    /// The `shared` lane of `group` — what every group-only entry point uses.
    pub fn shared(group: Option<BackendGroup>) -> Self {
        Self::new(group, PoolId::shared())
    }

    /// The key of this lane's sticky state: the routing-off `None` group maps
    /// to the [`LEGACY_GROUP`] slot, as the group-keyed slots did before.
    pub fn slot(&self) -> LaneSlot {
        LaneSlot {
            group: self.group.unwrap_or(LEGACY_GROUP),
            pool: self.pool.clone(),
        }
    }
}

impl From<Option<BackendGroup>> for Lane {
    fn from(group: Option<BackendGroup>) -> Self {
        Self::shared(group)
    }
}

/// Key of one lane's sticky state in [`PoolState`] / [`PoolSnapshot`]:
/// `(group, pool)`. Ordered group first, so the `shared`-only maps iterate in
/// the same order as the group-keyed maps they replace.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct LaneSlot {
    pub group: BackendGroup,
    pub pool: PoolId,
}

impl LaneSlot {
    /// The `shared` lane's slot for `group`.
    pub fn shared(group: BackendGroup) -> Self {
        Self {
            group,
            pool: PoolId::shared(),
        }
    }

    /// The lane's key in the status / dashboard `current_by_lane` map:
    /// `<group>/<pool>`, e.g. `claude/shared`, `claude/key:k-1a2b3c4d`.
    pub fn key(&self) -> String {
        format!("{}/{}", self.group.as_str(), self.pool)
    }

    /// Parse [`Self::key`] back; `None` when there is no `/`. An unknown group
    /// label reads as Claude, as [`BackendGroup::from_label`] does.
    pub fn from_key(key: &str) -> Option<Self> {
        let (group, pool) = key.split_once('/')?;
        Some(Self {
            group: BackendGroup::from_label(group),
            pool: PoolId(pool.to_string()),
        })
    }
}

/// Auth-level health, distinct from quota state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountHealth {
    Healthy,
    /// Refresh failed or upstream said 401 twice — needs re-login.
    AuthFailed,
    /// Persistent non-auth error; message kept for status output.
    Errored(String),
}

/// Why an account is cooling down — fresh usage data may self-heal a
/// `Heuristic` guess but must not override an explicit `RetryAfter` park.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CooldownSource {
    /// Upstream 429 carried `retry-after`; park exactly that long.
    RetryAfter,
    /// Heuristic cooldown (no retry-after); clearable by fresh capacity.
    Heuristic,
}

/// The scope a cooldown applies to (fable-usage W2). The cooldown KEY is
/// `Account × CooldownScope`: an account can hold an [`Self::AccountWide`]
/// cooldown AND one-or-more [`Self::ModelScoped`] cooldowns at the same time,
/// independently. `AccountWide` is realized by the account's existing
/// `cooldown_until`/`cooldown_source` fields (unchanged behavior); `ModelScoped`
/// entries live in [`AccountState::scoped_cooldowns`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CooldownScope {
    /// The whole account is parked (RetryAfter park, whole-account exhaustion,
    /// or a scope-blind / non-Fable 429).
    AccountWide,
    /// Only requests for a given model scope are parked (the String is the
    /// scope label, e.g. "Fable"), matched case-insensitively via
    /// [`Self::matches_label`]. Other scopes on the same account stay eligible.
    ModelScoped(String),
}

impl CooldownScope {
    /// The scope label for a [`Self::ModelScoped`], else `None`.
    pub fn label(&self) -> Option<&str> {
        match self {
            CooldownScope::AccountWide => None,
            CooldownScope::ModelScoped(label) => Some(label),
        }
    }

    /// Whether this scope is the model scope `label` (case-insensitive). The
    /// CENTRAL matcher — callers never compare scope strings by hand.
    pub fn matches_label(&self, label: &str) -> bool {
        matches!(self, CooldownScope::ModelScoped(l) if l.eq_ignore_ascii_case(label))
    }
}

/// Classification of a 429 that drives cooldown scoping (fable-usage W2). A
/// scope-blind 429 carries no model info, so this records WHY a given scope was
/// chosen — the guard both strategists demanded against collapsing scope back
/// into a single bool. Kept on the recorded [`ModelScopedCooldown`] and returned
/// by [`PoolState::record_429_classified`] for logging / status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cooldown429Reason {
    /// `retry-after` header present → account-wide RetryAfter park (unchanged).
    HeaderRetryAfter,
    /// Fable-family request 429'd AND the account's `fable_weekly` snapshot
    /// corroborates (is_active / critical / ≥95%). Fable-scoped cooldown set.
    FableObservedCritical,
    /// Fable-family request 429'd but the snapshot shows Fable healthy — the
    /// observed anomaly (`.prd/13` §2c: Fable 429 while snapshot says Fable OK).
    /// Fable-scoped cooldown set ANYWAY (same-account non-Fable 200 proves the
    /// account isn't dead); flagged for a usage-poll refresh. Non-Fable stays
    /// eligible. Never escalated to account-wide on the mismatch alone.
    FableSuspectSnapshotMismatch,
    /// Non-Fable (scope-blind) 429 → account-wide heuristic park. A non-Fable
    /// request failing IS whole-account corroboration (unchanged behavior).
    AccountAllObserved,
    /// The account vanished between selection and recording — nothing applied.
    Unknown,
}

/// One model-scoped cooldown entry on an account (fable-usage W2) — the
/// `ModelScoped` half of the `Account × CooldownScope` key. Fable-scoped
/// cooldowns are always heuristic in nature (a `retry-after` 429 parks
/// account-wide instead), so no `CooldownSource` is stored; the `reason`
/// records the classification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelScopedCooldown {
    /// The scope this cooldown parks (always [`CooldownScope::ModelScoped`]).
    pub scope: CooldownScope,
    /// When the scoped park expires.
    pub until: SystemTime,
    /// When it was set (parity with the account-wide `cooldown_set_at`).
    pub set_at: SystemTime,
    /// Why this scoped park was chosen — the scope-provenance guard.
    pub reason: Cooldown429Reason,
}

/// Full per-account scheduler state.
#[derive(Debug, Clone)]
pub struct AccountState {
    pub id: AccountId,
    pub credential: AccountCredential,
    pub health: AccountHealth,
    /// HTTP status observed when this credential was marked unhealthy.
    pub auth_failure_status: Option<u16>,
    /// Why and when this credential was benched (`None` while healthy, or
    /// when the failing path predates classification).
    pub auth_failure: Option<crate::auth_cause::AuthFailure>,
    pub seven_day: Option<QuotaWindow>,
    /// Model-scoped weekly limits from the usage poll's `limits[]` (e.g. the
    /// "Fable" weekly gauge) — generic, keyed by scope label; empty until a
    /// poll reports one. Entries persist until overwritten by fresher data;
    /// an entry whose window has reset reads as unconstrained via
    /// [`QuotaWindow::effective_utilization`], same as the account windows.
    pub scoped_limits: Vec<ScopedQuotaWindow>,
    /// Model-scoped cooldowns (fable-usage W2), keyed by scope label — the
    /// `ModelScoped` half of `Account × CooldownScope`. Independent of the
    /// account-wide `cooldown_until` below: a Fable-scoped park here benches
    /// ONLY Fable requests while the account keeps serving non-Fable traffic.
    pub scoped_cooldowns: Vec<ModelScopedCooldown>,
    pub cooldown_until: Option<SystemTime>,
    pub cooldown_source: Option<CooldownSource>,
    /// When the active cooldown was set. Self-healing requires evidence
    /// STRICTLY NEWER than this — otherwise the same response that carried
    /// the 429 could immediately clear its own cooldown via its headers.
    pub cooldown_set_at: Option<SystemTime>,
    /// Live leases (in-flight requests pinned to this account).
    pub in_flight: u32,
    /// Operator pause (config `paused_accounts`): excluded from automatic
    /// selection AND manual switch until resumed. Windows keep polling so the
    /// gauges stay truthful while parked.
    pub paused: bool,
    /// Per-account ceiling overrides (config `account_limits`); empty = the
    /// global scheduler ceilings apply.
    pub limits: crate::config::AccountLimits,
    /// Roster generation of THIS entry: a fresh process-wide id taken when the
    /// entry is created, and retaken when a reload swaps in a different
    /// credential. In-flight usage-control operations compare it (inside the
    /// write lock) so a removed-and-re-added account cannot receive its
    /// predecessor's result. See [`AccountFingerprint`].
    pub generation: u64,
    /// The pool this subscription belongs to. Always [`PoolId::shared`] until
    /// pool membership is applied.
    pub pool: PoolId,
    /// When the loan into [`Self::pool`] ends (config `account_pools[].until`),
    /// set by [`PoolState::apply_pools`]; `None` with no end time, while the
    /// end is still to be resolved from a reading, and always in `shared`.
    /// From this time on the gate refuses the account
    /// ([`select::IneligibleReason::LendEnded`]) until the evaluation tick
    /// has returned it to `shared` paused (`.prd/28` trace T3).
    pub lend_until: Option<SystemTime>,
    /// The loan ends at the next weekly reset, but that time is not known
    /// yet (config `until_source: "reset"` with no `until`): the evaluation
    /// tick resolves it from the first 7d reading and stores it once. Set by
    /// [`PoolState::apply_pools`]; never in `shared`.
    pub lend_pending_reset: bool,
}

impl AccountState {
    fn fresh(config: &AccountConfig) -> Self {
        Self {
            id: AccountId(config.name.clone()),
            credential: config.credential.clone(),
            generation: next_generation(),
            pool: PoolId::shared(),
            lend_until: None,
            lend_pending_reset: false,
            health: AccountHealth::Healthy,
            auth_failure_status: None,
            auth_failure: None,
            seven_day: None,
            scoped_limits: Vec::new(),
            scoped_cooldowns: Vec::new(),
            cooldown_until: None,
            cooldown_source: None,
            cooldown_set_at: None,
            in_flight: 0,
            paused: false,
            limits: crate::config::AccountLimits::default(),
        }
    }

    /// Merge one window observation, freshest `fetched_at` wins.
    fn merge_window(
        slot: &mut Option<QuotaWindow>,
        reading: WindowReading,
        fetched_at: SystemTime,
        source: WindowSource,
    ) -> bool {
        let keep_existing = slot.is_some_and(|old| old.fetched_at > fetched_at);
        if keep_existing {
            return false;
        }
        *slot = Some(QuotaWindow {
            utilization: reading.utilization,
            resets_at: reading.resets_at,
            fetched_at,
            source,
        });
        true
    }

    /// Merge one scoped-limit observation into the account's scoped list,
    /// keyed by scope label (case-insensitive), freshest `fetched_at` wins —
    /// same policy as [`Self::merge_window`].
    fn merge_scoped(
        slots: &mut Vec<ScopedQuotaWindow>,
        reading: &ScopedLimitReading,
        fetched_at: SystemTime,
        source: WindowSource,
    ) -> bool {
        let merged = ScopedQuotaWindow {
            scope_label: reading.scope_label.clone(),
            window: QuotaWindow {
                utilization: reading.reading.utilization,
                resets_at: reading.reading.resets_at,
                fetched_at,
                source,
            },
            severity: reading.severity,
            is_active: reading.is_active,
        };
        match slots
            .iter_mut()
            .find(|s| s.scope_label.eq_ignore_ascii_case(&reading.scope_label))
        {
            Some(existing) => {
                if existing.window.fetched_at > fetched_at {
                    return false;
                }
                *existing = merged;
            }
            None => slots.push(merged),
        }
        true
    }

    /// Cooldown self-healing on fresh data (strictly newer than the
    /// cooldown). A `Heuristic` park clears when the weekly window shows
    /// capacity (under 100%). A `RetryAfter` park is an explicit upstream
    /// instruction, so capacity alone never clears it — the park may be for a
    /// limit the weekly gauge does not show. It clears only when the quota was
    /// REPLENISHED ([`Self::quota_replenished`]): a reset or bought usage took
    /// away the reason for the park. `prior` is the weekly reading this fresh
    /// one replaced.
    fn maybe_self_heal(&mut self, prior: Option<QuotaWindow>, now: SystemTime) {
        let Some(source) = self.cooldown_source else {
            return;
        };
        let newer_than_cooldown = self.cooldown_set_at.is_none_or(|set_at| now > set_at);
        if !newer_than_cooldown {
            return;
        }
        let heals = match source {
            CooldownSource::Heuristic => self
                .seven_day
                .is_some_and(|w| w.effective_utilization(now) < 1.0),
            CooldownSource::RetryAfter => self.quota_replenished(prior, now),
        };
        if heals {
            if source == CooldownSource::RetryAfter {
                tracing::info!(
                    account = %self.id,
                    before = prior.map(|w| w.effective_utilization(now)),
                    after = self.seven_day.map(|w| w.effective_utilization(now)),
                    "weekly quota replenished; lifting the retry-after 429 park"
                );
            }
            self.clear_cooldown();
        }
    }

    /// Whether the weekly window just got quota back: the current reading sits
    /// at least [`REPLENISH_MIN_DROP`] below `prior` and under 100%. Both read
    /// reset-aware, so a prior window that already expired reads 0% and never
    /// counts as a fall. The 1e-9 slack keeps an exact minimum fall (1.0 → 0.9)
    /// from being lost to float steps.
    fn quota_replenished(&self, prior: Option<QuotaWindow>, now: SystemTime) -> bool {
        let (Some(prior), Some(fresh)) = (prior, self.seven_day) else {
            return false;
        };
        let before = prior.effective_utilization(now);
        let after = fresh.effective_utilization(now);
        after < 1.0 && before - after >= REPLENISH_MIN_DROP - 1e-9
    }

    /// Drop the account-wide park, whatever its source.
    fn clear_cooldown(&mut self) {
        self.cooldown_until = None;
        self.cooldown_source = None;
        self.cooldown_set_at = None;
    }

    /// Set (or refresh, keyed by scope label) one model-scoped cooldown
    /// (fable-usage W2). Never touches the account-wide cooldown — that is a
    /// separate, explicit step — so recording a Fable-scoped park here leaves
    /// non-Fable traffic eligible. A `None` `until` (clock overflow) or an
    /// `AccountWide` scope is a no-op.
    fn set_scoped_cooldown(
        &mut self,
        scope: CooldownScope,
        until: Option<SystemTime>,
        set_at: SystemTime,
        reason: Cooldown429Reason,
    ) {
        let (Some(until), Some(label)) = (until, scope.label().map(str::to_string)) else {
            return;
        };
        let entry = ModelScopedCooldown {
            scope,
            until,
            set_at,
            reason,
        };
        match self
            .scoped_cooldowns
            .iter_mut()
            .find(|c| c.scope.matches_label(&label))
        {
            Some(existing) => *existing = entry,
            None => self.scoped_cooldowns.push(entry),
        }
    }

    /// Whether this account's Fable weekly bucket is currently constraining —
    /// the corroboration test for classifying a Fable 429 (observed-critical vs
    /// suspect-snapshot-mismatch). Reset-aware.
    fn fable_weekly_constraining(&self, now: SystemTime) -> bool {
        self.scoped_limits
            .iter()
            .find(|s| {
                s.scope_label
                    .eq_ignore_ascii_case(crate::routing::FABLE_SCOPE_LABEL)
            })
            .is_some_and(|s| s.is_constraining(now, CRITICAL_UTILIZATION))
    }

    /// Whether the account-wide (7d) window ITSELF reads critical
    /// (≥ [`CRITICAL_UTILIZATION`], reset-aware) — the only corroboration that
    /// escalates a Fable 429 to an account-wide park.
    fn account_wide_critical(&self, now: SystemTime) -> bool {
        self.seven_day
            .is_some_and(|w| w.effective_utilization(now) >= CRITICAL_UTILIZATION)
    }
}

/// The pool's mutable state. All mutations re-validate preconditions before
/// applying (CAS pattern) — see `commit_switch`.
#[derive(Debug, Clone, Default)]
pub struct PoolState {
    pub accounts: Vec<AccountState>,
    /// Currently selected account PER lane — `(backend group, pool)`, see
    /// [`Lane::slot`] (session stickiness, independent per lane). A lane is
    /// absent until its first selection and removed when its accounts are
    /// all exhausted. With routing disabled only the [`LEGACY_GROUP`] slots
    /// are ever populated, so with every account in `shared` the map
    /// degenerates to the single-current-slot behavior of before.
    ///
    /// This is the NonFable / representative slot: every display, status, and
    /// legacy reader keys off it, and it is what a non-Fable request pins.
    pub current: BTreeMap<LaneSlot, AccountId>,
    /// Separate sticky current PER lane for [`select::RequestScope::
    /// Fable`] requests (fable-usage: fable-head isolation). A Fable request
    /// pins and moves ONLY this slot, so its account rotation never disturbs
    /// the non-Fable `current` above (and vice versa). Same lifecycle: a lane
    /// is absent until its first Fable selection, removed when Fable is
    /// exhausted for that lane. Draws from the same accounts as `current`
    /// — this isolates stickiness, not inventory.
    pub fable_current: BTreeMap<LaneSlot, AccountId>,
    /// Manual operator pin PER lane (issue #122): a manual switch is
    /// an informed operator decision, so for [`MANUAL_PIN_DURATION`] the
    /// selector keeps EVERY request of the lane — Fable lane included — on
    /// the chosen account. Thresholds, staleness and preemptive Fable
    /// exclusion do not break the pin; only a real failure does (auth
    /// failure, a recorded 429 park, operator pause) or expiry. Cleared on
    /// the pinned account's 429.
    pub manual_pin: BTreeMap<LaneSlot, ManualPin>,
    /// Selection mode of each pool that sets one (config `pools[].mode`): a
    /// named pool, or a live key's own `key:<id>` pool; a pool absent here
    /// follows the global mode. Never holds `shared`. Set by
    /// [`Self::apply_pools`].
    pub pool_modes: BTreeMap<PoolId, crate::config::SchedulerMode>,
    /// `(account, pool)` assignments that named a pool which does not exist,
    /// already warned about; see [`AccountPool::apply_pools`].
    unknown_pools_warned: BTreeSet<(AccountId, String)>,
}

/// One manual operator pin (issue #122): the chosen account and when the
/// pin lapses.
#[derive(Debug, Clone, PartialEq)]
pub struct ManualPin {
    pub account: AccountId,
    pub until: SystemTime,
}

/// How long a manual switch pins its group (issue #122): long enough that
/// the operator's deliberate choice survives the evaluation ticks, short
/// enough that automatic quota scheduling resumes on its own.
pub const MANUAL_PIN_DURATION: Duration = Duration::from_secs(300);

/// Switch failed; nothing was mutated.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum SwitchError {
    /// CAS failure: `current` is no longer what the caller observed.
    #[error("current account changed (now {actual:?})")]
    CurrentChanged { actual: Option<AccountId> },
    #[error("unknown account {0}")]
    UnknownAccount(AccountId),
    /// Target failed re-validation at commit time.
    #[error("target {account} ineligible: {reason:?}")]
    TargetIneligible {
        account: AccountId,
        reason: select::IneligibleReason,
    },
}

/// STABLE non-secret identity of a credential: its kind plus the upstream
/// account identity (`account_uuid` / `account_id` / `subject`). Survives token
/// refreshes and daemon restarts, which is exactly what a PERSISTED pending
/// redemption must be keyed by. It is deliberately NOT sufficient to accept an
/// in-flight result — two accounts can both carry an empty upstream id, and a
/// name can be removed and re-added — so live checks use
/// [`AccountFingerprint`]. Never contains a token.
pub fn credential_identity(credential: &AccountCredential) -> String {
    format!(
        "{}:{}",
        credential.kind(),
        credential.account_uuid().unwrap_or_default()
    )
}

/// Process-wide source of account GENERATIONS. Every [`AccountState`] ever
/// constructed takes the next value, so a name that is removed and re-added
/// with a byte-identical credential still lands on a NEW generation — the one
/// replacement a content digest cannot see.
static NEXT_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn next_generation() -> u64 {
    NEXT_GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// NON-SECRET content digest of a credential: truncated `sha256` over its
/// serialized form. Secrets go INTO the hash and never come out — this is what
/// makes "the token was swapped" observable without storing or logging either
/// token. An unserializable credential (never, in practice) yields a sentinel
/// that keeps the caller's comparison conservative.
pub fn credential_digest(credential: &AccountCredential) -> String {
    use sha2::{Digest as _, Sha256};
    let Ok(bytes) = serde_json::to_vec(credential) else {
        return "unserializable".to_string();
    };
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    let out = hasher.finalize();
    let mut hex = String::with_capacity(16);
    for b in out.iter().take(8) {
        use std::fmt::Write as _;
        let _ = write!(hex, "{b:02x}");
    }
    hex
}

/// What an in-flight operation captured about an account BEFORE its IO: the
/// stable identity, the roster GENERATION of the live entry, and the credential
/// content digest. All three must still match when the result is applied
/// (`.prd/16-codex-usage-controls.md` §Account identity/generation safety) —
/// generation catches remove/re-add, the digest catches a credential swap
/// (including one that keeps the same upstream account id), and the identity
/// keeps the comparison legible. Non-secret by construction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountFingerprint {
    pub identity: String,
    pub generation: u64,
    pub digest: String,
}

/// A process-scoped, opaque version for control clients. Computed solely
/// from the entry generation, never from a name, token or credential hash.
/// Restarting invalidates outstanding versions even if the counter repeats.
fn control_revision(generation: u64) -> String {
    use sha2::{Digest, Sha256};
    static INSTANCE: std::sync::LazyLock<ulid::Ulid> = std::sync::LazyLock::new(ulid::Ulid::new);
    let mut hash = Sha256::new();
    hash.update(INSTANCE.to_bytes());
    hash.update(generation.to_le_bytes());
    use base64::Engine as _;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(hash.finalize())
}

impl AccountFingerprint {
    pub(crate) fn revision(&self) -> String {
        control_revision(self.generation)
    }

    fn of(account: &AccountState) -> Self {
        Self {
            identity: credential_identity(&account.credential),
            generation: account.generation,
            digest: credential_digest(&account.credential),
        }
    }
}

impl PoolState {
    /// Build initial state from config; all accounts healthy with no windows
    /// (cold account = immediately eligible).
    pub fn from_accounts(accounts: &[AccountConfig]) -> Self {
        Self {
            accounts: accounts.iter().map(AccountState::fresh).collect(),
            current: BTreeMap::new(),
            fable_current: BTreeMap::new(),
            manual_pin: BTreeMap::new(),
            pool_modes: BTreeMap::new(),
            unknown_pools_warned: BTreeSet::new(),
        }
    }

    /// Apply pool membership and pool modes from config
    /// (`.prd/28-account-lending-and-key-pools.md` rules 1, 4, 6; trace T2 3c).
    ///
    /// - Every account takes the pool its `account_pools` entry names; no
    ///   entry, or `shared`, is `shared`.
    /// - A `key:<id>` pool whose id is not in `live_key_ids` (revoked, removed
    ///   or unknown) resolves to `shared`: the subscription returns to global
    ///   use. A suspended key is still live, so its members stay.
    /// - A named pool missing from `pools` resolves to `shared`; it is
    ///   returned in the result so the caller can warn.
    /// - Pool modes are taken from `pools`: a named pool's, and a `key:<id>`
    ///   pool's while the key is live; `shared` never carries one.
    /// - Every current / Fable current / manual pin whose account is no
    ///   longer a member of its lane is dropped (as [`AccountPool::reload_accounts`]
    ///   drops a removed account's), so the next evaluation of that lane picks
    ///   among its real members.
    ///
    /// Returns the `(account, requested pool)` pairs that named an unknown pool.
    pub fn apply_pools(
        &mut self,
        pools: &BTreeMap<String, crate::config::PoolConfig>,
        account_pools: &BTreeMap<String, crate::config::AccountPool>,
        live_key_ids: &BTreeSet<String>,
    ) -> Vec<(AccountId, String)> {
        let mut unknown = Vec::new();
        for account in &mut self.accounts {
            let entry = account_pools.get(&account.id.0);
            account.pool = match entry.map(|entry| &entry.pool) {
                Some(name) => match resolve_pool(name, pools, live_key_ids) {
                    Some(pool) => pool,
                    None => {
                        if !name.starts_with(PoolId::KEY_PREFIX) {
                            unknown.push((account.id.clone(), name.clone()));
                        }
                        PoolId::shared()
                    }
                },
                None => PoolId::shared(),
            };
            // A loan's end time only means something outside `shared`; an
            // assignment that fell back to `shared` carries none.
            account.lend_until = entry
                .and_then(|entry| entry.until)
                .filter(|_| !account.pool.is_shared())
                .map(|secs| SystemTime::UNIX_EPOCH + Duration::from_secs(secs));
            account.lend_pending_reset = !account.pool.is_shared()
                && entry.is_some_and(crate::config::AccountPool::awaits_reset_reading);
        }
        self.pool_modes = pools
            .iter()
            .filter(|(name, _)| match name.strip_prefix(PoolId::KEY_PREFIX) {
                Some(key_id) => live_key_ids.contains(key_id),
                None => name.as_str() != PoolId::SHARED,
            })
            .filter_map(|(name, pool)| pool.mode.map(|mode| (PoolId(name.clone()), mode)))
            .collect();
        // A slot keeps its account only while that account is still a member
        // of the slot's pool. The group never changes here, and with routing
        // off the legacy slot legitimately holds any group, so only the pool
        // is checked.
        let accounts = &self.accounts;
        let member = |slot: &LaneSlot, id: &AccountId| {
            accounts.iter().any(|a| &a.id == id && a.pool == slot.pool)
        };
        self.current.retain(|slot, id| member(slot, id));
        self.fable_current.retain(|slot, id| member(slot, id));
        self.manual_pin
            .retain(|slot, pin| member(slot, &pin.account));
        unknown
    }

    fn account_mut(&mut self, account: &AccountId) -> Option<&mut AccountState> {
        self.accounts.iter_mut().find(|a| &a.id == account)
    }

    /// Whether `account`'s LIVE entry still matches `expected` — identity,
    /// generation AND credential digest (`.prd/16-codex-usage-controls.md`
    /// §Account identity/generation safety). The ONE place a guarded mutation
    /// decides "is the result I am about to apply still about this account?".
    /// Called with the write lock already held, so the answer cannot go stale
    /// between the check and the mutation it guards.
    fn matches_fingerprint(&self, account: &AccountId, expected: &AccountFingerprint) -> bool {
        self.accounts
            .iter()
            .find(|a| &a.id == account)
            .map(AccountFingerprint::of)
            .as_ref()
            == Some(expected)
    }

    /// Record rate-limit headers from an upstream response. Freshest
    /// `fetched_at` wins per window; header data also self-heals a
    /// `Heuristic` cooldown when it shows capacity.
    pub fn record_headers(
        &mut self,
        account: &AccountId,
        parsed: &ParsedRateLimitHeaders,
        now: SystemTime,
    ) {
        let Some(acct) = self.account_mut(account) else {
            return;
        };
        let prior = acct.seven_day;
        let mut recorded = false;
        if let Some(reading) = parsed.seven_day {
            recorded |= AccountState::merge_window(
                &mut acct.seven_day,
                reading,
                now,
                WindowSource::Headers,
            );
        }
        if let Some(reading) = parsed.fable_weekly {
            // The `7d_oi` scoped bucket rides every response (issue #123), so
            // the Fable gauge stays live between usage polls and a COLD gauge
            // heals on the first request through the account. Severity is
            // derived for DISPLAY only (`is_constraining` keys on utilization,
            // never on these labels); the next usage poll's freshest-wins
            // merge restores upstream's own labels.
            let severity = if reading.utilization >= 0.95 {
                window::LimitSeverity::Critical
            } else if reading.utilization >= 0.80 {
                window::LimitSeverity::Warning
            } else {
                window::LimitSeverity::Normal
            };
            recorded |= AccountState::merge_scoped(
                &mut acct.scoped_limits,
                &usage::ScopedLimitReading {
                    scope_label: crate::routing::FABLE_SCOPE_LABEL.to_string(),
                    reading,
                    severity,
                    is_active: false,
                },
                now,
                WindowSource::Headers,
            );
        }
        if recorded {
            acct.maybe_self_heal(prior, now);
        }
    }

    /// Record a `/api/oauth/usage` poll result. Same freshness merge as
    /// headers; fresh data showing capacity clears `Heuristic` cooldowns, and
    /// a weekly reading that fell (replenished quota) clears a `RetryAfter`
    /// park too. Scoped (`limits[]`) readings merge into the account's scoped
    /// list but deliberately do NOT feed the self-heal gate: cooldown behavior
    /// stays keyed to the account-wide windows only (scope-aware cooldown is W2).
    pub fn record_usage(&mut self, account: &AccountId, usage: &UsageSnapshot, now: SystemTime) {
        let Some(acct) = self.account_mut(account) else {
            return;
        };
        let prior = acct.seven_day;
        let mut recorded = false;
        if let Some(reading) = usage.seven_day {
            recorded |= AccountState::merge_window(
                &mut acct.seven_day,
                reading,
                now,
                WindowSource::UsagePoll,
            );
        }
        for reading in &usage.scoped {
            AccountState::merge_scoped(
                &mut acct.scoped_limits,
                reading,
                now,
                WindowSource::UsagePoll,
            );
        }
        if recorded {
            acct.maybe_self_heal(prior, now);
        }
    }

    /// Force every account's usage state back to COLD (issue #115): providers
    /// occasionally reset quota server-side, leaving these in-memory windows
    /// and cooldowns overstating utilization until they age out. Clears the
    /// account windows, the model-scoped limits and every cooldown — and ONLY
    /// usage: health, pause state, per-account ceilings, credentials and
    /// in-flight leases are operator/liveness state and stay untouched.
    /// Gauges repopulate from the next usage poll / response headers (the
    /// idle-probe cold sweep keeps cold accounts refreshing). Returns the
    /// number of accounts reset.
    pub fn reset_usage(&mut self) -> usize {
        for account in &mut self.accounts {
            account.seven_day = None;
            account.scoped_limits.clear();
            account.scoped_cooldowns.clear();
            account.cooldown_until = None;
            account.cooldown_source = None;
            account.cooldown_set_at = None;
        }
        self.accounts.len()
    }

    /// Record an upstream 429. With `retry_after` the account parks exactly
    /// that long (`CooldownSource::RetryAfter`); without it a default
    /// heuristic cooldown applies.
    pub fn record_429(
        &mut self,
        account: &AccountId,
        retry_after: Option<Duration>,
        now: SystemTime,
    ) {
        self.clear_manual_pin_for(account);
        let Some(acct) = self.account_mut(account) else {
            return;
        };
        let (duration, source) = match retry_after {
            Some(d) => (d, CooldownSource::RetryAfter),
            None => (DEFAULT_HEURISTIC_COOLDOWN, CooldownSource::Heuristic),
        };
        acct.cooldown_until = now.checked_add(duration);
        acct.cooldown_source = Some(source);
        acct.cooldown_set_at = Some(now);
    }

    /// Record an upstream 429 with SCOPE-AWARE classification (fable-usage W2,
    /// the core U8 requirement). A scope-blind 429 carries no model info, so the
    /// requested `model` decides the cooldown scope:
    ///
    /// - `retry_after` present → account-wide RetryAfter park, exactly as today
    ///   ([`Self::record_429`]).
    /// - Non-Fable request (no retry-after) → account-wide heuristic park, as
    ///   today: a non-Fable failure IS whole-account corroboration.
    /// - **Fable-family request (no retry-after) → a `ModelScoped("Fable")`
    ///   cooldown FIRST, ALWAYS** — even when the snapshot says Fable looks
    ///   healthy (the `.prd/13` §2c anomaly), because a same-account non-Fable
    ///   200 proves the account isn't dead. The account-wide cooldown is left
    ///   untouched, so non-Fable traffic stays eligible. It escalates to an
    ///   account-wide park ONLY when the 7d window ITSELF reads critical.
    ///
    /// Returns the [`Cooldown429Reason`] chosen, for logging / status. NB: on
    /// [`Cooldown429Reason::FableSuspectSnapshotMismatch`] the design also wants
    /// an immediate usage-poll refresh; that refresh wiring is deferred (the
    /// recorded reason is the flag) — the load-bearing invariant here is that
    /// non-Fable stays eligible, which holds regardless.
    pub fn record_429_classified(
        &mut self,
        account: &AccountId,
        retry_after: Option<Duration>,
        model: Option<&str>,
        now: SystemTime,
    ) -> Cooldown429Reason {
        // A 429 on a manually pinned account is the real failure that ends
        // the operator pin (issue #122) — every branch below parks something,
        // so clear up front (idempotent).
        self.clear_manual_pin_for(account);
        if retry_after.is_some() {
            self.record_429(account, retry_after, now);
            return Cooldown429Reason::HeaderRetryAfter;
        }
        if !crate::routing::is_fable_model(model) {
            self.record_429(account, None, now);
            return Cooldown429Reason::AccountAllObserved;
        }
        let Some(acct) = self.account_mut(account) else {
            return Cooldown429Reason::Unknown;
        };
        let reason = if acct.fable_weekly_constraining(now) {
            Cooldown429Reason::FableObservedCritical
        } else {
            Cooldown429Reason::FableSuspectSnapshotMismatch
        };
        acct.set_scoped_cooldown(
            CooldownScope::ModelScoped(crate::routing::FABLE_SCOPE_LABEL.to_string()),
            now.checked_add(DEFAULT_HEURISTIC_COOLDOWN),
            now,
            reason,
        );
        // Escalate to an account-wide park ONLY on genuine corroboration: the
        // 7d window itself reads critical. `acct`'s borrow ends here.
        let escalate = acct.account_wide_critical(now);
        if escalate {
            self.record_429(account, None, now);
        }
        reason
    }

    /// Record an auth failure (second 401 after a forced refresh, or a
    /// failed refresh). Marks the account `AuthFailed` until re-login. An
    /// auth failure on a manually pinned account ends the pin (issue #122).
    pub fn record_auth_failure(&mut self, account: &AccountId, status: Option<http::StatusCode>) {
        self.record_auth_failure_with(account, status, None);
    }

    /// [`Self::record_auth_failure`] that also records WHY (the classified
    /// cause and when), so every surface can name the fix instead of a bare
    /// status code. `None` keeps the cause unknown.
    pub fn record_auth_failure_with(
        &mut self,
        account: &AccountId,
        status: Option<http::StatusCode>,
        failure: Option<crate::auth_cause::AuthFailure>,
    ) {
        self.clear_manual_pin_for(account);
        if let Some(acct) = self.account_mut(account) {
            // The strongest verdict on this credential stays the reported
            // cause (with its status and time): a later, weaker failure of
            // the SAME credential — a usage poll already in flight answering
            // 403, a request 401, a bare refresh rejection after the provider
            // suspended the account — must not replace it. An equal or
            // stronger verdict does (`AuthCause::rank`). A re-login clears
            // the verdict first.
            let keeps_root_cause = acct.health == AccountHealth::AuthFailed
                && acct.auth_failure.is_some_and(|known| {
                    failure.map_or(0, |new| new.cause.rank()) < known.cause.rank()
                });
            acct.health = AccountHealth::AuthFailed;
            if !keeps_root_cause {
                acct.auth_failure_status = status.map(|code| code.as_u16());
                acct.auth_failure = failure;
            }
        }
    }

    /// Replace an account's credential after a successful OAuth refresh or a
    /// config reload; restores `Healthy` if it was `AuthFailed`.
    pub fn update_credential(&mut self, account: &AccountId, credential: AccountCredential) {
        if let Some(acct) = self.account_mut(account) {
            acct.credential = credential;
            if acct.health == AccountHealth::AuthFailed {
                acct.health = AccountHealth::Healthy;
                acct.auth_failure_status = None;
                acct.auth_failure = None;
            }
        }
    }

    /// Commit an account switch with compare-and-swap semantics: aborts with
    /// `CurrentChanged` if `current` differs from `expected_current` (another
    /// task already switched) and with `TargetIneligible` if the target
    /// stopped being eligible between selection and commit. Never cancels
    /// in-flight leases — they keep their pinned credential until Drop.
    pub fn commit_switch(
        &mut self,
        group: Option<BackendGroup>,
        expected_current: Option<&AccountId>,
        target: &AccountId,
        params: &select::SelectParams,
        now: SystemTime,
    ) -> Result<(), SwitchError> {
        self.commit_switch_scoped(
            group,
            expected_current,
            target,
            params,
            now,
            select::RequestScope::NonFable,
        )
    }

    /// Scope-aware [`Self::commit_switch`] (fable-usage W2): re-validates the
    /// target through the SAME scope-aware gate the scope-aware selector used,
    /// so a Fable request never commits an account its Fable-scoped cooldown /
    /// preemptive exclusion would refuse. `RequestScope::NonFable` is exactly
    /// the pre-W2 behavior.
    pub fn commit_switch_scoped(
        &mut self,
        group: Option<BackendGroup>,
        expected_current: Option<&AccountId>,
        target: &AccountId,
        params: &select::SelectParams,
        now: SystemTime,
        scope: select::RequestScope,
    ) -> Result<(), SwitchError> {
        self.commit_switch_in(
            &Lane::shared(group),
            expected_current,
            target,
            params,
            now,
            scope,
        )
    }

    /// Lane-aware [`Self::commit_switch_scoped`]: the CAS reads and writes the
    /// lane's own slot, and the target is re-validated with the lane's
    /// headers-only / heuristic-degraded flags.
    pub fn commit_switch_in(
        &mut self,
        lane: &Lane,
        expected_current: Option<&AccountId>,
        target: &AccountId,
        params: &select::SelectParams,
        now: SystemTime,
        scope: select::RequestScope,
    ) -> Result<(), SwitchError> {
        let slot = lane.slot();
        // CAS against the scope's OWN slot: a Fable commit compares/writes
        // `fable_current`, a non-Fable commit `current` — so the two scopes'
        // sticky currents never clobber each other. `observed`'s borrow ends
        // before `self.snapshot()` below re-borrows `self`.
        let observed = match scope {
            select::RequestScope::Fable => self.fable_current.get(&slot),
            _ => self.current.get(&slot),
        };
        if observed != expected_current {
            return Err(SwitchError::CurrentChanged {
                actual: observed.cloned(),
            });
        }
        let snapshot = self.snapshot();
        let target_snapshot = snapshot
            .accounts
            .iter()
            .find(|a| &a.id == target)
            .ok_or_else(|| SwitchError::UnknownAccount(target.clone()))?;
        // Membership first (`.prd/28` trace T1 3c): a target moved to another
        // pool between the pick and this commit is refused, before the gate,
        // so no manual pin can waive it.
        if !select::in_lane(target_snapshot, lane) {
            return Err(SwitchError::TargetIneligible {
                account: target.clone(),
                reason: select::IneligibleReason::NotInLane,
            });
        }
        let headers_only = select::headers_only_mode_in(&snapshot, params, lane, now);
        let heuristic_degraded = select::heuristic_degraded_mode_in(&snapshot, params, lane, now);
        // The selector may legitimately pick a Heuristic-parked account in
        // heuristic-degraded mode (transient-429 lockout recovery); the commit
        // re-validation must use the SAME gate so it does not reject what
        // `pick` just chose.
        if let Some(reason) = select::gate_scoped(
            target_snapshot,
            params,
            now,
            headers_only,
            heuristic_degraded,
            scope,
        ) {
            // A target under an active manual pin (issue #122) is the
            // operator's explicit choice: only a REAL failure refuses it —
            // thresholds / staleness / the preemptive Fable exclusion were
            // just overridden. Everything else keeps the full gate.
            let pinned = self
                .manual_pin
                .get(&slot)
                .is_some_and(|pin| &pin.account == target && pin.until > now);
            if !pinned || reason.hard_failure() {
                return Err(SwitchError::TargetIneligible {
                    account: target.clone(),
                    reason,
                });
            }
        }
        match scope {
            select::RequestScope::Fable => self.fable_current.insert(slot, target.clone()),
            _ => self.current.insert(slot, target.clone()),
        };
        Ok(())
    }

    /// Immutable snapshot for the pure selector and for `/llmux/status`.
    pub fn snapshot(&self) -> PoolSnapshot {
        PoolSnapshot {
            accounts: self
                .accounts
                .iter()
                .map(|a| AccountSnapshot {
                    id: a.id.clone(),
                    healthy: a.health == AccountHealth::Healthy,
                    auth_failure_status: a.auth_failure_status,
                    auth_failure: a.auth_failure,
                    login_expires_at_ms: a.credential.login_expires_at_ms(),
                    credential_kind: a.credential.kind(),
                    group: BackendGroup::from_kind(a.credential.kind()),
                    pool: a.pool.clone(),
                    lend_until: a.lend_until,
                    seven_day: a.seven_day,
                    scoped_limits: a.scoped_limits.clone(),
                    scoped_cooldowns: a.scoped_cooldowns.clone(),
                    cooldown_until: a.cooldown_until,
                    cooldown_source: a.cooldown_source,
                    in_flight: a.in_flight,
                    token_expires_at_ms: match &a.credential {
                        AccountCredential::Oauth { expires_at_ms, .. }
                        | AccountCredential::Codex { expires_at_ms, .. }
                        | AccountCredential::Gemini { expires_at_ms, .. }
                            if *expires_at_ms > 0 =>
                        {
                            Some(*expires_at_ms)
                        }
                        _ => None,
                    },
                    last_refresh_ms: a.credential.last_refresh_ms(),
                    paused: a.paused,
                    limits: a.limits,
                })
                .collect(),
            current: self.current.clone(),
            fable_current: self.fable_current.clone(),
            manual_pin: self.manual_pin.clone(),
            pool_modes: self.pool_modes.clone(),
        }
    }

    /// Drop a manual pin naming `account` (issue #122): a real failure on
    /// the pinned account — a recorded 429 park or an auth failure — ends
    /// the operator pin immediately; thresholds never call this.
    fn clear_manual_pin_for(&mut self, account: &AccountId) {
        self.manual_pin.retain(|_, pin| &pin.account != account);
    }
}

impl PoolSnapshot {
    /// The current account for one backend group's `shared` lane, if any.
    pub fn current_for_group(&self, group: BackendGroup) -> Option<&AccountId> {
        self.current.get(&LaneSlot::shared(group))
    }

    /// The `shared` lane's current per backend group, in group order — the
    /// source of the status / dashboard `current_by_group` map. Other lanes
    /// are left out, so a key's own lane never shadows the global one.
    pub fn current_by_group(&self) -> impl Iterator<Item = (BackendGroup, &AccountId)> {
        self.current
            .iter()
            .filter(|(slot, _)| slot.pool.is_shared())
            .map(|(slot, id)| (slot.group, id))
    }

    /// The current account of every lane (non-Fable), keyed by
    /// [`LaneSlot::key`] — the status / dashboard `current_by_lane` map. The
    /// `shared` lanes are included, so a reader can rebuild every slot from
    /// this map alone.
    pub fn current_by_lane(&self) -> impl Iterator<Item = (String, &AccountId)> {
        self.current.iter().map(|(slot, id)| (slot.key(), id))
    }

    /// The selection lanes of this snapshot, in evaluation and display order
    /// (`.prd/28` rule 4). With routing DISABLED a single `None` group — the
    /// legacy single-slot path; with routing ENABLED one group per distinct
    /// backend group that has an account, in group order. Per group: its
    /// `shared` lane always, then one lane per other pool with at least one
    /// member of that group, in pool order. With every account in `shared`
    /// this is exactly one lane per group, and every account is a member of
    /// exactly one returned lane.
    pub fn lanes(&self, routing_enabled: bool) -> Vec<Lane> {
        let groups: Vec<Option<BackendGroup>> = if routing_enabled {
            let mut groups: Vec<BackendGroup> = self.accounts.iter().map(|a| a.group).collect();
            groups.sort();
            groups.dedup();
            groups.into_iter().map(Some).collect()
        } else {
            vec![None]
        };
        let mut lanes = Vec::new();
        for group in groups {
            lanes.push(Lane::shared(group));
            let mut pools: Vec<&PoolId> = self
                .accounts
                .iter()
                .filter(|a| !a.pool.is_shared() && group.is_none_or(|g| a.group == g))
                .map(|a| &a.pool)
                .collect();
            pools.sort();
            pools.dedup();
            lanes.extend(pools.into_iter().map(|pool| Lane::new(group, pool.clone())));
        }
        lanes
    }

    /// The manual operator pin for a (possibly legacy / group-less) slot
    /// (issue #122) — same slot resolution as the current-slot readers.
    pub fn manual_pin_for(&self, group: Option<BackendGroup>) -> Option<&ManualPin> {
        self.manual_pin_in(&Lane::shared(group))
    }

    /// Lane-aware [`Self::manual_pin_for`].
    pub fn manual_pin_in(&self, lane: &Lane) -> Option<&ManualPin> {
        self.manual_pin.get(&lane.slot())
    }

    /// The current account for the legacy / group-less path (routing
    /// disabled): the [`LEGACY_GROUP`] slot of the `shared` lane.
    pub fn legacy_current(&self) -> Option<&AccountId> {
        self.current.get(&LaneSlot::shared(LEGACY_GROUP))
    }

    /// A single representative current account for scalar status output and
    /// for the many display readers that show "the" active account: the
    /// claude-group slot if present, else the codex-group slot, both of the
    /// `shared` lane. With routing disabled this is exactly the legacy current.
    pub fn representative_current(&self) -> Option<&AccountId> {
        self.current_for_group(BackendGroup::Claude)
            .or_else(|| self.current_for_group(BackendGroup::Codex))
    }

    /// Whether `id` is the current account in ANY group, in EITHER scope
    /// (non-Fable or Fable) — the predicate the display layer uses to mark the
    /// active row(s). A Fable-head account is marked active even when it is not
    /// the non-Fable current.
    ///
    /// Lanes (`.prd/28` W18): this counts EVERY lane, so it answers "is this
    /// subscription being used in its own lane" — an account is a member of
    /// exactly one pool, so the only lane it can be current in is its own. A
    /// subscription lent to a key and serving that key reads `active` / `►`
    /// like any other in-use row, never idle. The readers that describe THE
    /// global current — the scalar `current`, `current_by_group`, the summary's
    /// per-group `current` lines and the dashboard `next_in_line` — read the
    /// `shared` lane instead ([`Self::current_by_group`],
    /// [`Self::representative_current`], [`Self::current_for_group`]). Row
    /// readers that stay on this predicate: the status / dashboard `active`
    /// word, the TUI row marker, compact list, detail pane and account modal,
    /// and the switch prompt (a manual switch pins the target's own lane).
    pub fn is_current(&self, id: &AccountId) -> bool {
        self.current.values().any(|c| c == id) || self.fable_current.values().any(|c| c == id)
    }

    /// The current account for one backend group in a given request scope: the
    /// `fable_current` slot for [`select::RequestScope::Fable`], the non-Fable
    /// `current` slot otherwise. This is the scope-correct read the selector /
    /// commit path key off; the group-only [`Self::current_for_group`] stays
    /// the non-Fable/representative reader for display.
    pub fn current_for_scope(
        &self,
        group: BackendGroup,
        scope: select::RequestScope,
    ) -> Option<&AccountId> {
        self.current_in(&Lane::shared(Some(group)), scope)
    }

    /// Scope-aware [`Self::legacy_current`]: the [`LEGACY_GROUP`] slot in the
    /// scope's own map (routing-disabled path).
    pub fn legacy_current_scoped(&self, scope: select::RequestScope) -> Option<&AccountId> {
        self.current_in(&Lane::shared(None), scope)
    }

    /// The current account of one lane in a given request scope (the lane's
    /// `fable_current` slot for [`select::RequestScope::Fable`], its `current`
    /// slot otherwise). A `None`-group lane reads the [`LEGACY_GROUP`] slot.
    pub fn current_in(&self, lane: &Lane, scope: select::RequestScope) -> Option<&AccountId> {
        let slot = lane.slot();
        match scope {
            select::RequestScope::Fable => self.fable_current.get(&slot),
            _ => self.current.get(&slot),
        }
    }
}

/// Read-only projection of one account for selection / status.
#[derive(Debug, Clone, PartialEq)]
pub struct AccountSnapshot {
    pub id: AccountId,
    pub healthy: bool,
    pub auth_failure_status: Option<u16>,
    /// Classified cause + time of the auth failure; `None` while healthy or
    /// when unknown (an older daemon, an unclassified path).
    pub auth_failure: Option<crate::auth_cause::AuthFailure>,
    /// When the login behind this credential ends (epoch ms; Claude OAuth,
    /// from the token endpoint). `None` = not known yet.
    pub login_expires_at_ms: Option<u64>,
    pub credential_kind: &'static str,
    /// Backend group this account belongs to, derived from `credential_kind`
    /// (codex credential → Codex, oauth/apikey → Claude). The selector's
    /// group filter and per-group stickiness key off this.
    pub group: BackendGroup,
    /// The pool this subscription belongs to (see [`AccountState::pool`]);
    /// with `group` it decides which [`Lane`] the account serves.
    pub pool: PoolId,
    /// When the loan into `pool` ends (see [`AccountState::lend_until`]).
    pub lend_until: Option<SystemTime>,
    pub seven_day: Option<QuotaWindow>,
    /// Model-scoped weekly limits (`limits[]` weekly_scoped rows from the
    /// usage poll), e.g. the "Fable" weekly gauge. Empty when never seen.
    pub scoped_limits: Vec<ScopedQuotaWindow>,
    /// Active model-scoped cooldowns (fable-usage W2) — the `ModelScoped` half
    /// of `Account × CooldownScope`, projected for the scope-aware selector and
    /// for status/display to show "fable cooldown" distinct from a whole-account
    /// cooldown. Empty when no scoped park is set.
    pub scoped_cooldowns: Vec<ModelScopedCooldown>,
    pub cooldown_until: Option<SystemTime>,
    pub cooldown_source: Option<CooldownSource>,
    pub in_flight: u32,
    /// Access-token expiry (epoch ms) for the dashboard's token-health
    /// column — anthropic oauth, codex and gemini; `None` for API-key (and
    /// grok/openrouter) accounts and when the expiry is unknown
    /// (`expires_at_ms == 0`).
    pub token_expires_at_ms: Option<u64>,
    /// When the access token was last successfully refreshed (epoch ms);
    /// `None` for API-key accounts and never-refreshed oauth accounts —
    /// rendered as "never" in the dashboard.
    pub last_refresh_ms: Option<u64>,
    /// Operator pause (config `paused_accounts`): gates automatic selection
    /// and manual switch in every mode until resumed.
    pub paused: bool,
    /// Per-account ceiling overrides (config `account_limits`); `None` fields
    /// fall back to the global [`select::SelectParams`] ceilings.
    pub limits: crate::config::AccountLimits,
}

impl AccountSnapshot {
    /// The "Fable" weekly scoped window, if this account carries one — the
    /// entry in [`Self::scoped_limits`] whose `scope_label` matches "Fable"
    /// case-insensitively. Convenience surface for the dashboard doc /
    /// `/llmux/status` JSON; the full scoped list stays available for other
    /// (future) scoped models without another lookup helper.
    pub fn fable_weekly(&self) -> Option<&ScopedQuotaWindow> {
        self.scoped_limits.iter().find(|s| {
            s.scope_label
                .eq_ignore_ascii_case(crate::routing::FABLE_SCOPE_LABEL)
        })
    }

    /// Whether a model-scoped cooldown for `label` is currently parked
    /// (case-insensitive, wall-clock live). The central scoped-cooldown query.
    pub fn scoped_cooldown_active(&self, label: &str, now: SystemTime) -> bool {
        self.scoped_cooldowns
            .iter()
            .any(|c| c.scope.matches_label(label) && c.until > now)
    }

    /// The live Fable-scoped cooldown's expiry, if any — for the blocking
    /// reason / status readout.
    pub fn fable_cooldown_until(&self, now: SystemTime) -> Option<SystemTime> {
        self.scoped_cooldowns
            .iter()
            .find(|c| c.scope.matches_label(crate::routing::FABLE_SCOPE_LABEL) && c.until > now)
            .map(|c| c.until)
    }

    /// Whether a Fable request must avoid this account right now (fable-usage
    /// W2): a live Fable-scoped cooldown OR the preemptive Fable-critical
    /// exclusion. Non-Fable requests IGNORE this entirely.
    pub fn fable_cooldown_active(&self, now: SystemTime) -> bool {
        self.scoped_cooldown_active(crate::routing::FABLE_SCOPE_LABEL, now)
    }

    /// Preemptive Fable-routing exclusion (W2 point 4): this account's Fable
    /// weekly bucket is currently constraining (`is_active` / critical / over
    /// `threshold`, reset-aware), so Fable requests should avoid it while
    /// non-Fable traffic stays eligible. `threshold` is the account's
    /// EFFECTIVE Fable ceiling (config `scheduler.fable_weekly_max`, default
    /// 0.98, overridable per account via `account_limits`).
    pub fn fable_weekly_exhausted(&self, now: SystemTime, threshold: f64) -> bool {
        self.fable_weekly()
            .is_some_and(|s| s.is_constraining(now, threshold))
    }
}

/// Read-only projection of the whole pool. `select::pick` takes this plus an
/// explicit `now` — it must never read the clock or any shared state itself.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PoolSnapshot {
    pub accounts: Vec<AccountSnapshot>,
    /// Current account per lane (see [`PoolState::current`]).
    pub current: BTreeMap<LaneSlot, AccountId>,
    /// Fable-scope current per lane (see [`PoolState::fable_current`]).
    pub fable_current: BTreeMap<LaneSlot, AccountId>,
    /// Manual operator pin per lane (see [`PoolState::manual_pin`]).
    pub manual_pin: BTreeMap<LaneSlot, ManualPin>,
    /// Selection mode per named pool that sets one (see
    /// [`PoolState::pool_modes`]); read through [`select::lane_mode`].
    pub pool_modes: BTreeMap<PoolId, crate::config::SchedulerMode>,
}

/// Shared handle around `PoolState`. Cheap to clone; every method takes the
/// lock briefly and never does IO under it.
#[derive(Clone)]
pub struct AccountPool {
    inner: Arc<RwLock<PoolState>>,
}

impl std::fmt::Debug for AccountPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AccountPool").finish_non_exhaustive()
    }
}

/// No account is currently usable. Carries WHY (issue #71): a transient
/// cooldown park vs a genuine window/health exhaustion. The client-facing
/// `retry-after` is not computed here: the request walk answers with the
/// lane's own recovery on a fresh snapshot (`proxy::forward::lane_exhaustion`),
/// so a lease refusal never advertises another lane's or group's reset.
#[derive(Debug, thiserror::Error)]
#[error("no account available ({kind:?})")]
pub struct NoAccountAvailable {
    /// Transient cooldown park vs real quota/health exhaustion.
    pub kind: select::ExhaustionKind,
    /// How many accounts the answer speaks for (in-scope count, not the
    /// whole multi-group pool).
    pub eligible: usize,
}

impl AccountPool {
    pub fn new(accounts: &[AccountConfig]) -> Self {
        Self {
            inner: Arc::new(RwLock::new(PoolState::from_accounts(accounts))),
        }
    }

    pub fn snapshot(&self) -> PoolSnapshot {
        self.read().snapshot()
    }

    /// Read the roster and its versions under the same guard. This stays
    /// out of the scheduler's per-request snapshot path.
    pub(crate) fn control_snapshot(&self) -> (PoolSnapshot, BTreeMap<String, String>) {
        let state = self.read();
        let versions = state
            .accounts
            .iter()
            .map(|a| (a.id.0.clone(), control_revision(a.generation)))
            .collect();
        (state.snapshot(), versions)
    }

    /// Credential of one account, cloned (the usage poller needs the live
    /// access token; the snapshot intentionally carries only the kind).
    pub fn credential(&self, account: &AccountId) -> Option<AccountCredential> {
        self.read()
            .accounts
            .iter()
            .find(|a| &a.id == account)
            .map(|a| a.credential.clone())
    }

    /// Lease the CURRENT account for one request within `group` (or the
    /// legacy single slot when `group` is `None`): clones its credential and
    /// increments `in_flight`. The lease pins the account for the request's
    /// lifetime — switching away never affects live leases. Errors when no
    /// account is selected for the group or the current one is hard-down
    /// (auth failure / active cooldown); threshold drift is left to the
    /// evaluation tick, per session stickiness.
    ///
    /// `params` lets the usability check honor heuristic-degraded mode: when
    /// the WHOLE group is parked by retry-after-less (Heuristic) 429s the
    /// selector picks the soonest-freed account, and this lease must accept it
    /// rather than re-reject it on the raw `cooldown_until`. RetryAfter parks
    /// and auth failure still refuse the lease.
    pub fn lease_for(
        &self,
        group: Option<BackendGroup>,
        params: &select::SelectParams,
    ) -> Result<AccountLease, NoAccountAvailable> {
        self.lease_for_scoped(group, params, select::RequestScope::NonFable)
    }

    /// Scope-aware [`Self::lease_for`] (fable-usage W2): a Fable request also
    /// refuses the sticky current when that account holds a live Fable-scoped
    /// cooldown or is preemptively Fable-excluded — so it rotates to a
    /// Fable-eligible account instead of re-hitting the exhausted one.
    /// `RequestScope::NonFable` is exactly the pre-W2 behavior (Fable state
    /// ignored).
    pub fn lease_for_scoped(
        &self,
        group: Option<BackendGroup>,
        params: &select::SelectParams,
        scope: select::RequestScope,
    ) -> Result<AccountLease, NoAccountAvailable> {
        self.lease_in(&Lane::shared(group), params, scope)
    }

    /// Lane-aware [`Self::lease_for_scoped`]: leases the sticky current of
    /// `lane`'s own slot, and the lease records that lane (taken under the
    /// same write lock as the lease itself).
    pub fn lease_in(
        &self,
        lane: &Lane,
        params: &select::SelectParams,
        scope: select::RequestScope,
    ) -> Result<AccountLease, NoAccountAvailable> {
        let slot = lane.slot();
        let now = SystemTime::now();
        let mut state = self.write();
        let no_account = |state: &PoolState| {
            let (kind, eligible) =
                select::classify_exhaustion_in(&state.snapshot(), params, lane, scope, now);
            NoAccountAvailable { kind, eligible }
        };
        // Lease the sticky current of the request's OWN scope: a Fable request
        // reads `fable_current`, a non-Fable request `current`.
        let scope_current = match scope {
            select::RequestScope::Fable => state.fable_current.get(&slot),
            _ => state.current.get(&slot),
        };
        let Some(current) = scope_current.cloned() else {
            return Err(no_account(&state));
        };
        // An active manual pin on the leased current (issue #122) relaxes
        // the preemptive Fable-weekly exclusion below: the operator's
        // explicit choice serves until a REAL failure.
        let pinned_current = state
            .manual_pin
            .get(&slot)
            .is_some_and(|pin| pin.account == current && pin.until > now);
        let snapshot = state.snapshot();
        let headers_only = select::headers_only_mode_in(&snapshot, params, lane, now);
        let heuristic_degraded = select::heuristic_degraded_mode_in(&snapshot, params, lane, now);
        let unusable = match snapshot.accounts.iter().find(|a| a.id == current) {
            // A current that is no longer a member of the lane (its pool
            // changed after the slot was written; `.prd/28` trace T1 3c) is
            // refused like an ineligible one: the caller falls back to a
            // selection pass among the lane's members.
            Some(acct) if !select::in_lane(acct, lane) => true,
            // Reuse the pure gate so the lease agrees with what the selector
            // chose. Auth failure, operator pause and a RetryAfter cooldown
            // always refuse; a Heuristic cooldown refuses UNLESS the group is
            // in degraded mode. 7d/staleness gates are evaluation-tick
            // concerns, not a reason to refuse a request already routed to
            // the sticky current — so ignore those reasons here. A Fable
            // request ALSO refuses on its scope-specific gates (Fable
            // cooldown / Fable preemptive exclusion), so it never leases a
            // Fable-dead current. Paused is in the refuse set because pause
            // is the operator's ABSOLUTE bench (issue #121): the fable slot
            // used to keep leasing a paused sticky current indefinitely —
            // the NonFable slot healed on the next evaluation tick, but
            // nothing re-evaluated `fable_current`.
            Some(acct) => match select::gate_scoped(
                acct,
                params,
                now,
                headers_only,
                heuristic_degraded,
                scope,
            ) {
                Some(select::IneligibleReason::FableWeeklyExhausted) => !pinned_current,
                Some(reason) => reason.hard_failure(),
                None => false,
            },
            None => true,
        };
        if unusable {
            return Err(no_account(&state));
        }
        // Mutable now that the immutable checks are done.
        self.lease_account(&mut state, lane, &current)
            .ok_or(NoAccountAvailable {
                kind: select::ExhaustionKind::WindowBlocked,
                eligible: 0,
            })
    }

    /// Lease, in `lane`, one of the accounts that hold a request's reasoning
    /// (`accounts`, best first), when [`select::kept_account`] says it can
    /// stay there. The lane's sticky current is neither read nor moved: one
    /// conversation keeping its account never drags the rest of the traffic
    /// along. Decision and lease happen under one write lock.
    pub fn lease_kept(
        &self,
        lane: &Lane,
        accounts: &[AccountId],
        params: &select::SelectParams,
        scope: select::RequestScope,
    ) -> Option<AccountLease> {
        if accounts.is_empty() {
            return None;
        }
        let now = SystemTime::now();
        let mut state = self.write();
        let account = select::kept_account(&state.snapshot(), params, lane, accounts, now, scope)?;
        self.lease_account(&mut state, lane, account)
    }

    /// Lease `account` from `lane`: the caller has already decided, under this
    /// same write lock, that it may serve. `None` when it is not in the pool.
    fn lease_account(
        &self,
        state: &mut PoolState,
        lane: &Lane,
        account: &AccountId,
    ) -> Option<AccountLease> {
        let acct = state.account_mut(account)?;
        acct.in_flight = acct.in_flight.saturating_add(1);
        Some(AccountLease {
            pool: Arc::clone(&self.inner),
            id: acct.id.clone(),
            credential: acct.credential.clone(),
            // Taken from the SAME borrow that cloned the credential, under the
            // SAME write lock: a fingerprint read separately could already
            // describe a different credential than the one this request will
            // send, which is exactly the race the guards exist to refuse.
            fingerprint: AccountFingerprint::of(acct),
            // The lane this lease was served from, and the account's pool,
            // both under the same lock.
            lane: lane.clone(),
            account_pool: acct.pool.clone(),
        })
    }

    /// Run the pure selector over a fresh snapshot and commit the resulting
    /// decision (CAS). Returns the decision actually applied. This is the
    /// ONLY entry point that changes `current` — called from the periodic
    /// re-evaluation tick and from the 429/ineligibility paths, never
    /// per-request. Snapshot, decision, and commit happen under ONE write
    /// lock, so the CAS cannot race (the CAS in `commit_switch` still guards
    /// direct external callers).
    pub fn evaluate(
        &self,
        group: Option<BackendGroup>,
        params: &select::SelectParams,
        now: SystemTime,
    ) -> select::Decision {
        self.evaluate_scoped(group, params, now, select::RequestScope::NonFable)
    }

    /// Scope-aware [`Self::evaluate`] (fable-usage W2): runs the scope-aware
    /// selector and commits with the SAME scope, so a Fable request selects and
    /// pins a Fable-eligible account (avoiding Fable-cooling / Fable-critical
    /// accounts) while non-Fable selection is unchanged.
    pub fn evaluate_scoped(
        &self,
        group: Option<BackendGroup>,
        params: &select::SelectParams,
        now: SystemTime,
        scope: select::RequestScope,
    ) -> select::Decision {
        self.evaluate_in(&Lane::shared(group), params, now, scope)
    }

    /// Lane-aware [`Self::evaluate_scoped`]: selects among `lane`'s members
    /// and commits into the lane's own slot.
    pub fn evaluate_in(
        &self,
        lane: &Lane,
        params: &select::SelectParams,
        now: SystemTime,
        scope: select::RequestScope,
    ) -> select::Decision {
        self.evaluate_in_avoiding(lane, params, now, scope, &std::collections::HashSet::new())
    }

    /// [`Self::evaluate_in`] for a request that has already 429'd the
    /// accounts in `avoid`: the selection is [`select::pick_in_avoiding`], so
    /// a heuristic-degraded lane prefers a candidate outside `avoid`.
    pub fn evaluate_in_avoiding(
        &self,
        lane: &Lane,
        params: &select::SelectParams,
        now: SystemTime,
        scope: select::RequestScope,
        avoid: &std::collections::HashSet<AccountId>,
    ) -> select::Decision {
        let slot = lane.slot();
        let mut state = self.write();
        let snapshot = state.snapshot();
        let decision = select::pick_in_avoiding(&snapshot, params, lane, now, scope, avoid);
        match &decision {
            select::Decision::Stay => decision,
            select::Decision::Switch { to } => {
                let expected = snapshot.current_in(lane, scope);
                match state.commit_switch_in(lane, expected, to, params, now, scope) {
                    Ok(()) => decision,
                    // Unreachable while the write lock is held (pick and
                    // commit see the same state) — degrade honestly anyway.
                    Err(err) => {
                        tracing::error!(?err, "commit_switch failed under evaluate lock");
                        select::Decision::Exhausted {
                            retry_after: select::soonest_reset(&snapshot, now),
                        }
                    }
                }
            }
            select::Decision::Exhausted { .. } => {
                // Nothing usable in this group FOR THIS SCOPE: clear the scope's
                // own slot so lease_for refuses until a later evaluation finds
                // capacity again. A Fable exhaustion never clears the non-Fable
                // current (and vice versa).
                match scope {
                    select::RequestScope::Fable => state.fable_current.remove(&slot),
                    _ => state.current.remove(&slot),
                };
                decision
            }
        }
    }

    /// Manual switch to an explicit target (TUI `s`): validates eligibility
    /// via the same pure gate the selector uses and commits like
    /// [`PoolState::commit_switch`] — snapshot, gate, and commit happen under
    /// ONE write lock, so the CAS against `current` cannot race. Lease-guard
    /// semantics are preserved: in-flight requests keep their pinned
    /// account/credential until Drop; only NEW leases land on the target.
    pub fn switch_to(
        &self,
        target: &AccountId,
        params: &select::SelectParams,
        now: SystemTime,
    ) -> Result<(), SwitchError> {
        self.switch_to_checked(target, None, params, now)
    }

    /// [`Self::switch_to`] gated on the target's [`AccountFingerprint`]
    /// (`.prd/16-codex-usage-controls.md` §Account identity/generation safety):
    /// an operation that read a credential BEFORE some IO passes the
    /// fingerprint it saw, and the commit is refused when the pool no longer
    /// carries it — so a removed/replaced account cannot be switched to on the
    /// strength of a predecessor's read. Reported as
    /// [`SwitchError::UnknownAccount`]: the account the caller acted on is
    /// genuinely gone. `None` keeps the unchecked behavior.
    pub fn switch_to_checked(
        &self,
        target: &AccountId,
        expected: Option<&AccountFingerprint>,
        params: &select::SelectParams,
        now: SystemTime,
    ) -> Result<(), SwitchError> {
        let mut state = self.write();
        if let Some(expected) = expected {
            let live = state
                .accounts
                .iter()
                .find(|a| &a.id == target)
                .map(AccountFingerprint::of);
            if live.as_ref() != Some(expected) {
                return Err(SwitchError::UnknownAccount(target.clone()));
            }
        }
        // A manual switch lands the target into ITS OWN lane's slot: its
        // group (derived from the credential kind) inside its own pool — so
        // switching a codex account never displaces the claude slot and vice
        // versa, and a pool member never displaces another pool's current.
        let lane = state.accounts.iter().find(|a| &a.id == target).map(|a| {
            Lane::new(
                Some(BackendGroup::from_kind(a.credential.kind())),
                a.pool.clone(),
            )
        });
        let Some(lane) = lane else {
            return Err(SwitchError::UnknownAccount(target.clone()));
        };
        let slot = lane.slot();
        let expected = state.current.get(&slot).cloned();
        // A manual switch is an informed operator decision (issue #122):
        // pin the lane — Fable slot included — for MANUAL_PIN_DURATION, so
        // the evaluation ticks cannot immediately override it. Only a real
        // failure (429 park / auth failure / pause) or expiry releases it.
        // The pin is inserted BEFORE the commit on purpose: the commit's
        // re-validation relaxes to hard failures for a pinned target, which
        // is exactly the operator-override contract — a manual switch to an
        // over-threshold account must succeed ("send it until it actually
        // errors"), while auth-dead / paused / parked targets still refuse.
        // A refused commit rolls the pin back.
        state.manual_pin.insert(
            slot.clone(),
            ManualPin {
                account: target.clone(),
                until: now
                    .checked_add(MANUAL_PIN_DURATION)
                    .unwrap_or(SystemTime::UNIX_EPOCH),
            },
        );
        if let Err(err) = state.commit_switch_in(
            &lane,
            expected.as_ref(),
            target,
            params,
            now,
            select::RequestScope::NonFable,
        ) {
            state.manual_pin.remove(&slot);
            return Err(err);
        }
        // The fable slot follows the operator's choice at once, so the very
        // next fable request lands on the chosen account rather than
        // waiting a tick.
        state.fable_current.insert(slot, target.clone());
        Ok(())
    }

    pub fn record_headers(
        &self,
        account: &AccountId,
        parsed: &ParsedRateLimitHeaders,
        now: SystemTime,
    ) {
        self.write().record_headers(account, parsed, now);
    }

    pub fn record_usage(&self, account: &AccountId, usage: &UsageSnapshot, now: SystemTime) {
        self.write().record_usage(account, usage, now);
    }

    /// The fingerprint an in-flight operation must capture BEFORE its IO (see
    /// [`AccountFingerprint`]). `None` when no account carries that name.
    pub fn fingerprint(&self, account: &AccountId) -> Option<AccountFingerprint> {
        self.read()
            .accounts
            .iter()
            .find(|a| &a.id == account)
            .map(AccountFingerprint::of)
    }

    /// [`Self::record_usage`] gated on the fingerprint the caller read the
    /// observation with (`.prd/16-codex-usage-controls.md`): the check and the
    /// merge happen under ONE write lock, so an account removed, re-added or
    /// re-credentialed during the fetch cannot receive its predecessor's
    /// reading. Returns `false` when the observation was DISCARDED.
    pub fn record_usage_if(
        &self,
        account: &AccountId,
        expected: &AccountFingerprint,
        usage: &UsageSnapshot,
        now: SystemTime,
    ) -> bool {
        let mut state = self.write();
        if !state.matches_fingerprint(account, expected) {
            return false;
        }
        state.record_usage(account, usage, now);
        true
    }

    /// Lift `account`'s account-wide 429 park, whatever its source, when the
    /// caller holds proof the limits behind it were reset (a reset redeemed
    /// through llmux) — which also covers a park the weekly gauge cannot
    /// explain. A reset only explains parks set no later than
    /// `reset_started_at`; a park set after it stays. Gated on the
    /// fingerprint the caller captured before its IO, checked under the same
    /// write lock as [`Self::record_usage_if`], so a credential replaced in
    /// flight keeps its own park. Returns whether a park was lifted.
    pub fn clear_cooldown_if(
        &self,
        account: &AccountId,
        expected: &AccountFingerprint,
        reset_started_at: SystemTime,
    ) -> bool {
        let mut state = self.write();
        if !state.matches_fingerprint(account, expected) {
            return false;
        }
        let Some(acct) = state.account_mut(account) else {
            return false;
        };
        let explained = acct
            .cooldown_set_at
            .is_some_and(|set_at| set_at <= reset_started_at);
        if acct.cooldown_until.is_none() || !explained {
            return false;
        }
        acct.clear_cooldown();
        true
    }

    /// See [`PoolState::reset_usage`] — the `POST /llmux/reset-usage`
    /// operator command (issue #115).
    pub fn reset_usage(&self) -> usize {
        self.write().reset_usage()
    }

    pub fn record_429(&self, account: &AccountId, retry_after: Option<Duration>, now: SystemTime) {
        self.write().record_429(account, retry_after, now);
    }

    /// Scope-aware 429 recording (fable-usage W2). See
    /// [`PoolState::record_429_classified`]; returns the classification reason
    /// for logging / status.
    pub fn record_429_classified(
        &self,
        account: &AccountId,
        retry_after: Option<Duration>,
        model: Option<&str>,
        now: SystemTime,
    ) -> Cooldown429Reason {
        self.write()
            .record_429_classified(account, retry_after, model, now)
    }

    pub fn record_auth_failure(&self, account: &AccountId, status: Option<http::StatusCode>) {
        self.write().record_auth_failure(account, status);
    }

    pub fn update_credential(&self, account: &AccountId, credential: AccountCredential) {
        self.write().update_credential(account, credential);
    }

    /// [`Self::record_auth_failure`] gated on the fingerprint the caller read
    /// the failing credential with (`docs/keys-history/relogin-trace.md` B1):
    /// a 401 — or a dead refresh token — earned by a credential a re-login has
    /// since RETIRED must not bench the account that re-login healed. Check and
    /// mutation happen under ONE write lock. Returns `false` when the failure
    /// was DISCARDED as stale.
    pub fn record_auth_failure_if(
        &self,
        account: &AccountId,
        expected: &AccountFingerprint,
        status: Option<http::StatusCode>,
        cause: crate::auth_cause::AuthCause,
    ) -> bool {
        let failure = crate::auth_cause::AuthFailure {
            cause,
            at_ms: crate::account_history::epoch_ms(SystemTime::now()),
        };
        let mut state = self.write();
        if !state.matches_fingerprint(account, expected) {
            return false;
        }
        state.record_auth_failure_with(account, status, Some(failure));
        true
    }

    /// [`Self::update_credential`] gated the same way (relogin-trace B2): a
    /// refresh that started from the retired credential must not overwrite the
    /// one the re-login installed. Returns `false` when the refreshed
    /// credential was DISCARDED.
    pub fn update_credential_if(
        &self,
        account: &AccountId,
        expected: &AccountFingerprint,
        credential: AccountCredential,
    ) -> bool {
        let mut state = self.write();
        if !state.matches_fingerprint(account, expected) {
            return false;
        }
        state.update_credential(account, credential);
        true
    }

    /// Credential AND fingerprint of one account, captured under ONE read lock
    /// — the atomic capture every guarded background path starts from
    /// (relogin-trace B4/B5). Reading them with two calls would leave a window
    /// in which the fingerprint describes a credential the caller never used.
    pub fn credential_with_fingerprint(
        &self,
        account: &AccountId,
    ) -> Option<(AccountCredential, AccountFingerprint)> {
        self.read()
            .accounts
            .iter()
            .find(|a| &a.id == account)
            .map(|a| (a.credential.clone(), AccountFingerprint::of(a)))
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, PoolState> {
        self.inner.read().expect("pool lock poisoned")
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, PoolState> {
        self.inner.write().expect("pool lock poisoned")
    }

    /// Replace the account roster after a config reload (TUI `R`, `import`
    /// while running, a re-login's `inject_account`). Existing
    /// window/cooldown/pause state is kept for accounts that survive
    /// (credentials refresh from config); leases on removed accounts drain
    /// naturally. A removed `current` clears the selection. A survivor whose
    /// credential actually CHANGED takes a new generation and has an
    /// `AuthFailed` health restored to `Healthy` — the re-login path.
    ///
    /// That heal ALSO drops the account's usage evidence (the 7d window and
    /// scoped limits), so the account re-enters COLD. A re-login answers an
    /// auth failure, which means every window on the entry was read under the
    /// credential this re-login retired — evidence about a dead login. Keeping
    /// it deadlocks the account: the staleness gate (`select::usage_is_stale`)
    /// treats an old window as `UsageStale` → never selected → never receives
    /// the response headers that would refill it, while the usage poller is
    /// the only other refill path and can be
    /// 429-rate-limited out. Observed on a shared host 2026-09-18..21: two re-logged
    /// accounts sat at "usage stale 2d14h" for two days with healthy tokens.
    /// A cold account (no live windows) is explicitly eligible, so dropping
    /// the readings re-opens selection and the first response refills them.
    /// Byte-identical credentials (no re-login) and healthy accounts whose
    /// credential merely rotated (a token refresh landing as a reload — same
    /// login, so its windows are still true) keep their windows.
    pub fn reload_accounts(&self, accounts: &[AccountConfig]) {
        let mut state = self.write();
        let next: Vec<AccountState> = accounts
            .iter()
            .map(|config| {
                let id = AccountId(config.name.clone());
                match state.accounts.iter().find(|a| a.id == id) {
                    Some(existing) => {
                        let mut kept = existing.clone();
                        // A swapped credential is a NEW generation, so results
                        // read with the old one are refused when they land.
                        if credential_digest(&existing.credential)
                            != credential_digest(&config.credential)
                        {
                            kept.generation = next_generation();
                            // A CHANGED credential is the re-login itself
                            // arriving (`docs/keys-history/spec.md` §L): heal
                            // the auth failure it answers, exactly as
                            // `PoolState::update_credential` does after a token
                            // refresh. Byte-identical credentials are no new
                            // evidence, so an unrelated reload never resurrects
                            // a failed account; a non-auth `Errored` is not
                            // something a credential can answer either.
                            if kept.health == AccountHealth::AuthFailed {
                                kept.health = AccountHealth::Healthy;
                                kept.auth_failure_status = None;
                                kept.auth_failure = None;
                                // Usage read under the RETIRED credential is
                                // evidence about a dead login. Re-enter COLD
                                // (cold is eligible, stale is not) or the
                                // healed account can never be selected and so
                                // can never refill from headers — the shared-host
                                // "usage stale 2d14h" deadlock documented
                                // above. Cooldowns, pause, ceilings and
                                // in-flight leases are NOT usage evidence and
                                // stay exactly as they were.
                                kept.seven_day = None;
                                kept.scoped_limits.clear();
                            }
                        }
                        kept.credential = config.credential.clone();
                        kept
                    }
                    None => AccountState::fresh(config),
                }
            })
            .collect();
        // Drop any group slot whose current account no longer exists; other
        // slots keep their sticky selection. Same for manual pins (#122) and
        // the fable slot.
        state
            .current
            .retain(|_, current| next.iter().any(|a| &a.id == current));
        state
            .fable_current
            .retain(|_, current| next.iter().any(|a| &a.id == current));
        state
            .manual_pin
            .retain(|_, pin| next.iter().any(|a| a.id == pin.account));
        state.accounts = next;
    }

    /// Apply the operator pause set (config `paused_accounts`) to the live
    /// pool — called next to [`Self::reload_accounts`] whenever the config is
    /// (re)applied, so the config file stays the single source of truth. A
    /// paused CURRENT account is not force-switched here; the next
    /// `evaluate` tick sees it ineligible and moves off it cooperatively.
    pub fn apply_paused(&self, paused: &std::collections::BTreeSet<String>) {
        let mut state = self.write();
        for account in &mut state.accounts {
            account.paused = paused.contains(&account.id.0);
        }
        // Pausing a manually pinned account ENDS the pin (issue #122 review
        // M1): pause is a real operator failure signal, and a merely-blocked
        // pin would re-grab the account the moment it is resumed inside the
        // pin window — the resume must hand control back to automatic
        // scheduling, not to a stale override.
        state
            .manual_pin
            .retain(|_, pin| !paused.contains(&pin.account.0));
    }

    /// End the manual pins on every account save mode holds right now, as
    /// [`Self::apply_paused`] does for a pause (issue #122 review M1): when
    /// save mode is turned off inside the pin window, control goes back to
    /// automatic scheduling, not to a stale override.
    pub fn end_pins_held_by_save(&self, params: &select::SelectParams, now: SystemTime) {
        let held: Vec<AccountId> = self
            .snapshot()
            .accounts
            .iter()
            .filter(|a| select::save_held(a, params, now))
            .map(|a| a.id.clone())
            .collect();
        if held.is_empty() {
            return;
        }
        self.write()
            .manual_pin
            .retain(|_, pin| !held.contains(&pin.account));
    }

    /// Every loan whose end waits on the weekly reset
    /// ([`AccountState::lend_pending_reset`]) and whose account now has a 7d
    /// reading with a reset ahead of `now`, with that reset. An expired
    /// reading (`resets_at <= now`) does not count: the next reset is not
    /// known from it.
    pub fn pending_reset_loans(&self, now: SystemTime) -> Vec<(AccountId, SystemTime)> {
        self.read()
            .accounts
            .iter()
            .filter(|a| a.lend_pending_reset)
            .filter_map(|a| {
                let resets_at = a.seven_day.as_ref()?.resets_at;
                (resets_at > now).then(|| (a.id.clone(), resets_at))
            })
            .collect()
    }

    /// Apply the per-account ceiling overrides (config `account_limits`) to
    /// the live pool — same config-is-SSOT convention as [`Self::apply_paused`].
    pub fn apply_limits(
        &self,
        limits: &std::collections::BTreeMap<String, crate::config::AccountLimits>,
    ) {
        let mut state = self.write();
        for account in &mut state.accounts {
            account.limits = limits.get(&account.id.0).copied().unwrap_or_default();
        }
    }

    /// Apply pool membership and pool modes (config `pools` / `account_pools`)
    /// to the live pool — same config-is-SSOT convention as
    /// [`Self::apply_paused`], called next to it whenever the config is
    /// (re)applied and after every client-key mutation (a revoked key's
    /// members return to `shared`). See [`PoolState::apply_pools`]. An
    /// assignment to a pool that does not exist serves from `shared` and is
    /// warned about once, until it resolves again. Callers re-evaluate the
    /// lanes afterwards.
    pub fn apply_pools(
        &self,
        pools: &BTreeMap<String, crate::config::PoolConfig>,
        account_pools: &BTreeMap<String, crate::config::AccountPool>,
        live_key_ids: &BTreeSet<String>,
    ) {
        let (changed, newly_unknown) = {
            let mut state = self.write();
            let before: Vec<(AccountId, PoolId)> = state
                .accounts
                .iter()
                .map(|a| (a.id.clone(), a.pool.clone()))
                .collect();
            let unknown: BTreeSet<(AccountId, String)> = state
                .apply_pools(pools, account_pools, live_key_ids)
                .into_iter()
                .collect();
            let newly_unknown: Vec<(AccountId, String)> = unknown
                .difference(&state.unknown_pools_warned)
                .cloned()
                .collect();
            state.unknown_pools_warned = unknown;
            let changed: Vec<(AccountId, PoolId, PoolId)> = before
                .into_iter()
                .filter_map(|(id, from)| {
                    let to = state.accounts.iter().find(|a| a.id == id)?.pool.clone();
                    (to != from).then_some((id, from, to))
                })
                .collect();
            (changed, newly_unknown)
        };
        // Logged after the lock is released.
        for (account, pool) in newly_unknown {
            tracing::warn!(%account, %pool, "account assigned to an unknown pool; it serves from shared");
        }
        for (account, from, to) in changed {
            tracing::info!(%account, %from, %to, "pool membership applied");
        }
    }
}

/// Drop-based guard pinning one account for one in-flight request.
/// Holds a CLONE of the credential taken at lease time — a concurrent
/// credential refresh or switch does not change what this request sends.
pub struct AccountLease {
    pool: Arc<RwLock<PoolState>>,
    id: AccountId,
    credential: AccountCredential,
    fingerprint: AccountFingerprint,
    lane: Lane,
    account_pool: PoolId,
}

/// Manual impl: never print the pinned credential (it holds live secrets).
impl std::fmt::Debug for AccountLease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AccountLease")
            .field("id", &self.id)
            .field("lane", &self.lane)
            .finish_non_exhaustive()
    }
}

impl AccountLease {
    pub fn account_id(&self) -> &AccountId {
        &self.id
    }

    pub fn credential(&self) -> &AccountCredential {
        &self.credential
    }

    /// The account's fingerprint AT LEASE TIME — the token a result carries
    /// back to [`AccountPool::record_auth_failure_if`] /
    /// [`AccountPool::update_credential_if`] so a 401 (or a refresh) earned by
    /// THIS credential cannot land on the credential that replaced it.
    pub fn fingerprint(&self) -> &AccountFingerprint {
        &self.fingerprint
    }

    /// The lane this lease was served from, recorded under the same lock as
    /// the lease — the lane every later call for the request must use.
    pub fn lane(&self) -> &Lane {
        &self.lane
    }

    /// The leased account's pool AT LEASE TIME, recorded under the same lock
    /// as [`Self::lane`] — the request loop's routing invariant checks it
    /// equals the lane's pool.
    pub fn account_pool(&self) -> &PoolId {
        &self.account_pool
    }
}

impl Drop for AccountLease {
    fn drop(&mut self) {
        if let Ok(mut state) = self.pool.write() {
            if let Some(acct) = state.accounts.iter_mut().find(|a| a.id == self.id) {
                acct.in_flight = acct.in_flight.saturating_sub(1);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use select::{Decision, IneligibleReason, SelectParams};

    const NOW_SECS: u64 = 1_000_000;

    fn at(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(secs)
    }

    fn now() -> SystemTime {
        at(NOW_SECS)
    }

    fn params() -> SelectParams {
        SelectParams {
            seven_day_max: 0.99,
            fable_weekly_max: 0.98,
            mode: crate::config::SchedulerMode::Default,
            usage_max_age: Duration::from_secs(600),
            save_until: None,
        }
    }

    fn oauth_account(name: &str) -> AccountConfig {
        AccountConfig {
            name: name.to_string(),
            credential: AccountCredential::Oauth {
                account_uuid: format!("uuid-{name}"),
                access_token: format!("at-{name}"),
                refresh_token: format!("rt-{name}"),
                expires_at_ms: 0,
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
                api_key: format!("sk-ant-{name}"),
            },
        }
    }

    fn grok_account(name: &str) -> AccountConfig {
        AccountConfig {
            name: name.to_string(),
            credential: AccountCredential::Grok {
                subject: format!("sub-{name}"),
                access_token: format!("at-{name}"),
                refresh_token: format!("rt-{name}"),
                expires_at_ms: 0,
                token_endpoint: String::new(),
                last_refresh_ms: None,
            },
        }
    }

    fn id(s: &str) -> AccountId {
        AccountId(s.to_string())
    }

    fn reading(utilization: f64, resets_at_secs: u64) -> WindowReading {
        WindowReading {
            utilization,
            resets_at: at(resets_at_secs),
        }
    }

    fn usage(seven: Option<WindowReading>) -> UsageSnapshot {
        UsageSnapshot {
            seven_day: seven,
            scoped: Vec::new(),
        }
    }

    /// Status / dashboard expiry column: gemini tokens (~1h) show their
    /// expiry like oauth and codex; an unknown (`0`) expiry stays `None`, and
    /// grok is unchanged (not reported).
    #[test]
    fn snapshot_reports_gemini_token_expiry_when_known() {
        let gemini = |name: &str, expires_at_ms: u64| AccountConfig {
            name: name.to_string(),
            credential: AccountCredential::Gemini {
                email: format!("{name}@example.com"),
                access_token: format!("at-{name}"),
                refresh_token: format!("rt-{name}"),
                expires_at_ms,
                project_id: "proj".to_string(),
                last_refresh_ms: None,
            },
        };
        let grok = AccountConfig {
            name: "x".to_string(),
            credential: AccountCredential::Grok {
                subject: "sub-x".to_string(),
                access_token: "at-x".to_string(),
                refresh_token: "rt-x".to_string(),
                expires_at_ms: 1_003_600_000,
                token_endpoint: String::new(),
                last_refresh_ms: None,
            },
        };
        let pool = AccountPool::new(&[gemini("g", 1_003_600_000), gemini("u", 0), grok]);
        let snapshot = pool.snapshot();
        let expiry = |name: &str| {
            snapshot
                .accounts
                .iter()
                .find(|a| a.id.0 == name)
                .map(|a| a.token_expires_at_ms)
        };
        assert_eq!(expiry("g"), Some(Some(1_003_600_000)));
        assert_eq!(expiry("u"), Some(None), "unknown expiry is not zero");
        assert_eq!(expiry("x"), Some(None), "grok unchanged");
    }

    /// `.prd/16-codex-usage-controls.md` §Account identity/generation safety.
    /// The three replacements an in-flight observation must NOT survive —
    /// including the two a stable `kind:account_uuid` identity cannot see.
    #[test]
    fn fingerprint_changes_on_every_kind_of_replacement() {
        let pool = AccountPool::new(&[oauth_account("a")]);
        let before = pool.fingerprint(&id("a")).expect("fingerprint");

        // 1. Same roster re-applied → unchanged, so a benign reload (e.g. a
        //    pause toggle) never discards an in-flight reading.
        pool.reload_accounts(&[oauth_account("a")]);
        assert_eq!(pool.fingerprint(&id("a")).as_ref(), Some(&before));

        // 2. Credential SWAPPED behind the same name and same upstream uuid
        //    (a re-login): identity is unchanged, the digest is not.
        let mut swapped = oauth_account("a");
        if let AccountCredential::Oauth { access_token, .. } = &mut swapped.credential {
            *access_token = "at-a-replacement".into();
        }
        pool.reload_accounts(&[swapped]);
        let after_swap = pool.fingerprint(&id("a")).expect("fingerprint");
        assert_eq!(
            after_swap.identity, before.identity,
            "the upstream account is the same — identity alone cannot see this"
        );
        assert_ne!(after_swap, before, "the fingerprint must change");

        // 3. REMOVED and re-added with a byte-identical credential: identity
        //    AND digest match, only the generation moves.
        pool.reload_accounts(&[]);
        pool.reload_accounts(&[oauth_account("a")]);
        let readded = pool.fingerprint(&id("a")).expect("fingerprint");
        assert_eq!(readded.digest, before.digest, "same credential bytes");
        assert!(
            readded.generation > before.generation,
            "a re-added account is a NEW generation ({} → {})",
            before.generation,
            readded.generation
        );
        assert_ne!(readded, before);

        // And the gate actually refuses the stale observation.
        assert!(
            !pool.record_usage_if(
                &id("a"),
                &before,
                &usage(Some(reading(0.5, NOW_SECS + 60))),
                now()
            ),
            "an observation read before the replacement is discarded"
        );
        assert!(pool.snapshot().accounts[0].seven_day.is_none());
        assert!(
            pool.record_usage_if(
                &id("a"),
                &readded,
                &usage(Some(reading(0.5, NOW_SECS + 60))),
                now()
            ),
            "the CURRENT fingerprint still applies"
        );
    }

    #[test]
    fn from_accounts_starts_cold_and_healthy() {
        let state = PoolState::from_accounts(&[oauth_account("a"), apikey_account("b")]);
        assert_eq!(state.accounts.len(), 2);
        assert!(state.current.is_empty());
        for acct in &state.accounts {
            assert_eq!(acct.health, AccountHealth::Healthy);
            assert!(acct.seven_day.is_none());
            assert!(acct.cooldown_until.is_none());
            assert_eq!(acct.in_flight, 0);
        }
    }

    /// Issue #121 (live defect 2026-07-16): a PAUSED fable sticky current
    /// kept serving new fable leases indefinitely — `Paused` was missing
    /// from the lease refuse set, and nothing re-evaluated `fable_current`.
    /// The full heal cycle: pause refuses the lease, the fable evaluation
    /// moves the slot, the next lease lands on the healthy account.
    #[test]
    fn paused_fable_current_is_refused_and_heals_on_the_fable_tick() {
        let pool = AccountPool::new(&[oauth_account("a"), oauth_account("b")]);
        pool.evaluate(None, &params(), now());
        assert_eq!(
            pool.evaluate_scoped(None, &params(), now(), select::RequestScope::Fable),
            Decision::Switch { to: id("a") },
            "fable slot seeds from the account current"
        );
        assert_eq!(
            pool.lease_for_scoped(None, &params(), select::RequestScope::Fable)
                .expect("healthy current leases")
                .id,
            id("a")
        );

        pool.apply_paused(&std::collections::BTreeSet::from(["a".to_string()]));
        assert!(
            pool.lease_for_scoped(None, &params(), select::RequestScope::Fable)
                .is_err(),
            "a paused fable current must refuse new leases"
        );
        // The fable-scope evaluation (now run by the periodic tick, issue
        // #121) moves the slot off the paused account…
        assert_eq!(
            pool.evaluate_scoped(None, &params(), now(), select::RequestScope::Fable),
            Decision::Switch { to: id("b") }
        );
        // …and leases flow again.
        assert_eq!(
            pool.lease_for_scoped(None, &params(), select::RequestScope::Fable)
                .expect("healed")
                .id,
            id("b")
        );
    }

    /// Issue #122: a manual switch pins BOTH scopes on the chosen account
    /// for MANUAL_PIN_DURATION — the evaluation ticks stay, an
    /// over-threshold target is accepted (operator override), and only a
    /// real failure (recorded 429) releases the pin.
    #[test]
    fn manual_switch_pins_both_scopes_until_a_real_error() {
        let pool = AccountPool::new(&[oauth_account("a"), oauth_account("b")]);
        pool.evaluate(None, &params(), now());
        // Make "b" clearly over the 7d ceiling — automatic selection would
        // never pick it, and the OLD manual switch would refuse it.
        pool.record_usage(&id("b"), &usage(Some(reading(1.0, NOW_SECS + 3600))), now());
        pool.switch_to(&id("b"), &params(), now())
            .expect("operator override lands on an over-threshold account");
        // Pinned: the evaluation tick must NOT move off b, either scope.
        assert_eq!(pool.evaluate(None, &params(), now()), Decision::Stay);
        assert_eq!(
            pool.evaluate_scoped(None, &params(), now(), select::RequestScope::Fable),
            Decision::Stay,
            "the fable slot followed the manual switch"
        );
        assert_eq!(
            pool.lease_for_scoped(None, &params(), select::RequestScope::Fable)
                .expect("pinned account serves fable")
                .id,
            id("b")
        );
        // A real error releases the pin: automatic selection resumes.
        pool.record_429(&id("b"), Some(Duration::from_secs(120)), now());
        assert_eq!(
            pool.evaluate(None, &params(), now()),
            Decision::Switch { to: id("a") },
            "the 429 broke the pin and selection moved on"
        );
    }

    /// Review M1 (PR #124): PAUSING a pinned account ENDS the pin — a
    /// resume inside the pin window must hand control back to automatic
    /// scheduling, not to the stale override.
    #[test]
    fn pausing_a_pinned_account_clears_the_pin() {
        let pool = AccountPool::new(&[oauth_account("a"), oauth_account("b")]);
        pool.evaluate(None, &params(), now());
        pool.switch_to(&id("b"), &params(), now()).expect("switch");
        // Pause b: the pin is hard-blocked AND cleared; the next evaluation
        // moves off b.
        pool.apply_paused(&std::collections::BTreeSet::from(["b".to_string()]));
        assert_eq!(
            pool.evaluate(None, &params(), now()),
            Decision::Switch { to: id("a") },
            "pause benches the pinned account"
        );
        // Resume b INSIDE the pin window: with the pin gone, stickiness
        // keeps the traffic where automatic scheduling put it.
        pool.apply_paused(&std::collections::BTreeSet::new());
        assert_eq!(
            pool.evaluate(None, &params(), now()),
            Decision::Stay,
            "resume must NOT re-grab the account through a stale pin"
        );
        assert_eq!(snap_legacy(&pool), Some(id("a")));
    }

    /// Issue #122: the pin lapses after MANUAL_PIN_DURATION — automatic
    /// perishability scheduling resumes on its own.
    #[test]
    fn manual_pin_expires_after_its_duration() {
        let pool = AccountPool::new(&[oauth_account("a"), oauth_account("b")]);
        pool.evaluate(None, &params(), now());
        pool.record_usage(&id("b"), &usage(Some(reading(1.0, NOW_SECS + 3600))), now());
        pool.switch_to(&id("b"), &params(), now()).expect("switch");
        let later = now() + MANUAL_PIN_DURATION + Duration::from_secs(1);
        assert_eq!(
            pool.evaluate(None, &params(), later),
            Decision::Switch { to: id("a") },
            "after expiry the over-threshold account is abandoned again"
        );
    }

    /// Issue #115: the operator reset returns every account to the cold shape
    /// above — windows/scoped limits/cooldowns gone — while operator state
    /// (pause, per-account ceilings) survives.
    #[test]
    fn reset_usage_clears_windows_and_cooldowns_but_keeps_operator_state() {
        let mut state = PoolState::from_accounts(&[oauth_account("a"), oauth_account("b")]);
        state.record_usage(
            &id("a"),
            &usage(Some(reading(0.42, NOW_SECS + 86_400))),
            now(),
        );
        state.record_429(&id("b"), None, now());
        state.accounts[1].paused = true;
        assert!(state.accounts[0].seven_day.is_some(), "seed took");
        assert!(state.accounts[1].cooldown_until.is_some(), "seed took");

        assert_eq!(state.reset_usage(), 2, "reports the accounts reset");
        for acct in &state.accounts {
            assert!(acct.seven_day.is_none(), "{}: 7d window cold", acct.id.0);
            assert!(
                acct.scoped_limits.is_empty(),
                "{}: scoped limits",
                acct.id.0
            );
            assert!(
                acct.scoped_cooldowns.is_empty(),
                "{}: scoped cooldowns",
                acct.id.0
            );
            assert!(acct.cooldown_until.is_none(), "{}: cooldown", acct.id.0);
            assert!(acct.cooldown_source.is_none(), "{}: source", acct.id.0);
            assert!(acct.cooldown_set_at.is_none(), "{}: set_at", acct.id.0);
        }
        assert!(
            state.accounts[1].paused,
            "pause is operator state, not usage — must survive the reset"
        );
    }

    #[test]
    fn record_headers_merges_unified_windows() {
        let mut state = PoolState::from_accounts(&[oauth_account("a")]);
        let parsed = ParsedRateLimitHeaders {
            seven_day: Some(reading(0.87, NOW_SECS + 86_400)),
            ..Default::default()
        };
        state.record_headers(&id("a"), &parsed, now());
        let acct = &state.accounts[0];
        assert_eq!(acct.seven_day.unwrap().utilization, 0.87);
        assert_eq!(acct.seven_day.unwrap().source, WindowSource::Headers);
        assert_eq!(acct.seven_day.unwrap().fetched_at, now());
    }

    /// Issue #123: the `7d_oi` header reading lands in the Fable scoped slot
    /// — a COLD gauge heals on the first response through the account, and
    /// the scheduler's Fable exclusion sees the same number.
    #[test]
    fn record_headers_populates_the_fable_scoped_gauge() {
        let mut state = PoolState::from_accounts(&[oauth_account("a")]);
        assert!(state.accounts[0].scoped_limits.is_empty(), "starts cold");
        let parsed = ParsedRateLimitHeaders {
            fable_weekly: Some(reading(0.97, NOW_SECS + 86_400)),
            ..Default::default()
        };
        state.record_headers(&id("a"), &parsed, now());
        let snap = state.snapshot();
        let fable = snap.accounts[0].fable_weekly().expect("gauge healed");
        assert_eq!(fable.window.utilization, 0.97);
        assert_eq!(fable.window.source, WindowSource::Headers);
        assert_eq!(fable.severity, window::LimitSeverity::Critical);
        assert!(
            snap.accounts[0].fable_weekly_exhausted(now(), 0.95),
            "the header-fed gauge drives the preemptive Fable exclusion"
        );
    }

    #[test]
    fn stale_observation_does_not_overwrite_fresher_one() {
        let mut state = PoolState::from_accounts(&[oauth_account("a")]);
        let fresh = ParsedRateLimitHeaders {
            seven_day: Some(reading(0.50, NOW_SECS + 3600)),
            ..Default::default()
        };
        state.record_headers(&id("a"), &fresh, at(NOW_SECS + 100));
        // An older (out-of-order) observation must not win.
        let older = ParsedRateLimitHeaders {
            seven_day: Some(reading(0.10, NOW_SECS + 3600)),
            ..Default::default()
        };
        state.record_headers(&id("a"), &older, now());
        assert_eq!(state.accounts[0].seven_day.unwrap().utilization, 0.50);
    }

    /// The API-key / grok token-bucket headers only ever fed the retired 5h
    /// slot (2026-11-10): a response carrying only them records nothing on
    /// any account kind.
    #[test]
    fn token_bucket_headers_record_nothing() {
        let mut headers_map = http::HeaderMap::new();
        for (name, value) in [
            ("anthropic-ratelimit-requests-limit", "100"),
            ("anthropic-ratelimit-requests-remaining", "0"),
            ("anthropic-ratelimit-requests-reset", "2026-06-12T07:13:19Z"),
            ("x-ratelimit-limit-tokens", "15000000"),
            ("x-ratelimit-remaining-tokens", "0"),
        ] {
            headers_map.insert(
                name.parse::<http::HeaderName>().unwrap(),
                http::HeaderValue::from_str(value).unwrap(),
            );
        }
        let parsed = headers::parse(&headers_map);
        for account in [apikey_account("k"), grok_account("g"), oauth_account("o")] {
            let name = account.name.clone();
            let mut state = PoolState::from_accounts(&[account]);
            state.record_headers(&id(&name), &parsed, now());
            assert!(
                state.accounts[0].seven_day.is_none(),
                "{name}: a token bucket is not a weekly window"
            );
        }
    }

    #[test]
    fn record_429_with_retry_after_parks_exactly() {
        let mut state = PoolState::from_accounts(&[oauth_account("a")]);
        state.record_429(&id("a"), Some(Duration::from_secs(2)), now());
        let acct = &state.accounts[0];
        assert_eq!(acct.cooldown_until, Some(at(NOW_SECS + 2)));
        assert_eq!(acct.cooldown_source, Some(CooldownSource::RetryAfter));
    }

    #[test]
    fn record_429_without_retry_after_uses_heuristic_default() {
        // The transient (retry-after-less) park is SHORT: 8s, not the old 30s —
        // a retry-after-less 429 is a per-minute-window blip, and degraded-mode
        // selection serves the soonest-freed account meanwhile.
        assert_eq!(DEFAULT_HEURISTIC_COOLDOWN, Duration::from_secs(8));
        let mut state = PoolState::from_accounts(&[oauth_account("a")]);
        state.record_429(&id("a"), None, now());
        let acct = &state.accounts[0];
        assert_eq!(
            acct.cooldown_until,
            Some(at(NOW_SECS + DEFAULT_HEURISTIC_COOLDOWN.as_secs()))
        );
        assert_eq!(acct.cooldown_source, Some(CooldownSource::Heuristic));
    }

    #[test]
    fn fresh_usage_with_capacity_clears_heuristic_cooldown() {
        let mut state = PoolState::from_accounts(&[oauth_account("a")]);
        state.record_429(&id("a"), None, now());
        // Later poll shows both windows under 100%.
        state.record_usage(
            &id("a"),
            &usage(Some(reading(0.50, NOW_SECS + 86_400))),
            at(NOW_SECS + 300),
        );
        let acct = &state.accounts[0];
        assert!(
            acct.cooldown_until.is_none(),
            "heuristic cooldown self-heals"
        );
        assert!(acct.cooldown_source.is_none());
    }

    #[test]
    fn same_instant_data_cannot_heal_its_own_cooldown() {
        // The 429 response itself carries headers; those must not clear the
        // cooldown the same response just set.
        let mut state = PoolState::from_accounts(&[oauth_account("a")]);
        state.record_429(&id("a"), None, now());
        state.record_usage(
            &id("a"),
            &usage(Some(reading(0.30, NOW_SECS + 3600))),
            now(),
        );
        assert!(state.accounts[0].cooldown_until.is_some());
    }

    #[test]
    fn usage_at_full_capacity_does_not_heal() {
        let mut state = PoolState::from_accounts(&[oauth_account("a")]);
        state.record_429(&id("a"), None, now());
        state.record_usage(
            &id("a"),
            &usage(Some(reading(1.0, NOW_SECS + 3600))),
            at(NOW_SECS + 300),
        );
        assert!(state.accounts[0].cooldown_until.is_some());
    }

    #[test]
    fn retry_after_park_is_not_healed_by_capacity_alone() {
        // A cold account (no earlier reading) gets a retry-after park, then a
        // poll shows room. Room alone is no proof the quota came back — the
        // park may be for a limit the weekly gauge does not show — so the
        // explicit park runs its course.
        let mut state = PoolState::from_accounts(&[oauth_account("a")]);
        state.record_429(&id("a"), Some(Duration::from_secs(600)), now());
        state.record_usage(
            &id("a"),
            &usage(Some(reading(0.0, NOW_SECS + 3600))),
            at(NOW_SECS + 300),
        );
        assert!(
            state.accounts[0].cooldown_until.is_some(),
            "no earlier reading, no replenishment: the park stands"
        );
    }

    /// The weekly-exhaustion park the owner hit (2026-11-25): the account
    /// reads 100% used, Anthropic 429s with `retry-after` = the time to the
    /// weekly reset (~1d6h), then the operator resets the limit (or buys
    /// usage) and the next poll reads 0% used. The park must go with it.
    #[test]
    fn retry_after_park_clears_when_the_weekly_quota_is_replenished() {
        let resets = NOW_SECS + 30 * 3600;
        let mut state = PoolState::from_accounts(&[oauth_account("a")]);
        state.record_usage(&id("a"), &usage(Some(reading(1.0, resets))), now());
        state.record_429(
            &id("a"),
            Some(Duration::from_secs(30 * 3600)),
            at(NOW_SECS + 1),
        );
        // Still exhausted on the next poll: the park holds.
        state.record_usage(
            &id("a"),
            &usage(Some(reading(1.0, resets))),
            at(NOW_SECS + 60),
        );
        assert!(state.accounts[0].cooldown_until.is_some(), "still spent");
        // The reset / purchase lands: 100% used -> 0% used.
        state.record_usage(
            &id("a"),
            &usage(Some(reading(0.0, resets))),
            at(NOW_SECS + 120),
        );
        let acct = &state.accounts[0];
        assert!(
            acct.cooldown_until.is_none(),
            "quota came back: the retry-after park is cleared"
        );
        assert!(acct.cooldown_source.is_none());
        assert!(acct.cooldown_set_at.is_none());
    }

    /// Same replenishment seen through response headers instead of a usage
    /// poll, on a reset that also opens a NEW weekly window (later
    /// `resets_at`).
    #[test]
    fn retry_after_park_clears_on_a_replenishing_header_reading() {
        let mut state = PoolState::from_accounts(&[oauth_account("a")]);
        let spent = ParsedRateLimitHeaders {
            seven_day: Some(reading(0.97, NOW_SECS + 3600)),
            ..Default::default()
        };
        state.record_headers(&id("a"), &spent, now());
        state.record_429(&id("a"), Some(Duration::from_secs(3600)), now());
        let fresh = ParsedRateLimitHeaders {
            seven_day: Some(reading(0.05, NOW_SECS + 7 * 86_400)),
            ..Default::default()
        };
        state.record_headers(&id("a"), &fresh, at(NOW_SECS + 30));
        assert!(state.accounts[0].cooldown_until.is_none());
    }

    /// A retry-after park the weekly gauge does not explain (here: weekly at
    /// 20%, parked for hours — a shorter upstream limit) must NOT be cleared
    /// by polls that keep reading the same 20%, nor by a small wobble.
    #[test]
    fn retry_after_park_holds_while_the_weekly_reading_does_not_fall() {
        let resets = NOW_SECS + 3 * 86_400;
        let mut state = PoolState::from_accounts(&[oauth_account("a")]);
        state.record_usage(&id("a"), &usage(Some(reading(0.20, resets))), now());
        state.record_429(&id("a"), Some(Duration::from_secs(7200)), now());
        for (step, util) in [(60, 0.20), (120, 0.21), (180, 0.15)] {
            state.record_usage(
                &id("a"),
                &usage(Some(reading(util, resets))),
                at(NOW_SECS + step),
            );
            assert!(
                state.accounts[0].cooldown_until.is_some(),
                "{util}: no replenishment, the park holds"
            );
        }
    }

    /// Exactly the minimum fall counts (float steps must not swallow it), and
    /// a fall that leaves the window full does not.
    #[test]
    fn replenishment_threshold_edges() {
        let resets = NOW_SECS + 86_400;
        let parked_at = |util: f64| {
            let mut state = PoolState::from_accounts(&[oauth_account("a")]);
            state.record_usage(&id("a"), &usage(Some(reading(util, resets))), now());
            state.record_429(&id("a"), Some(Duration::from_secs(3600)), now());
            state
        };
        let mut state = parked_at(1.0);
        state.record_usage(
            &id("a"),
            &usage(Some(reading(1.0 - REPLENISH_MIN_DROP, resets))),
            at(NOW_SECS + 60),
        );
        assert!(
            state.accounts[0].cooldown_until.is_none(),
            "a fall of exactly REPLENISH_MIN_DROP clears"
        );
        let mut state = parked_at(1.2);
        state.record_usage(
            &id("a"),
            &usage(Some(reading(1.0, resets))),
            at(NOW_SECS + 60),
        );
        assert!(
            state.accounts[0].cooldown_until.is_some(),
            "still at 100%: nothing to serve, the park holds"
        );
    }

    /// The 429's own response cannot clear the park it sets: replenishing data
    /// stamped at the park's instant is ignored.
    #[test]
    fn replenishment_must_be_newer_than_the_park() {
        let resets = NOW_SECS + 86_400;
        let mut state = PoolState::from_accounts(&[oauth_account("a")]);
        state.record_usage(&id("a"), &usage(Some(reading(1.0, resets))), now());
        state.record_429(&id("a"), Some(Duration::from_secs(3600)), at(NOW_SECS + 10));
        state.record_usage(
            &id("a"),
            &usage(Some(reading(0.0, resets))),
            at(NOW_SECS + 10),
        );
        assert!(state.accounts[0].cooldown_until.is_some());
    }

    /// An operator-confirmed reset (llmux redeemed it) clears the park outright,
    /// even when the weekly gauge shows no fall — the reset also clears the
    /// shorter limits the gauge does not show. Guarded by the fingerprint.
    #[test]
    fn clear_cooldown_if_clears_only_the_matching_account() {
        let resets = NOW_SECS + 86_400;
        let pool = AccountPool::new(&[oauth_account("a"), oauth_account("b")]);
        for name in ["a", "b"] {
            pool.record_usage(&id(name), &usage(Some(reading(0.20, resets))), now());
            pool.record_429(&id(name), Some(Duration::from_secs(7200)), now());
        }
        let fp = pool.fingerprint(&id("a")).expect("a exists");
        let reset_at = at(NOW_SECS + 60);
        assert!(pool.clear_cooldown_if(&id("a"), &fp, reset_at));
        let snap = pool.snapshot();
        assert!(snap.accounts[0].cooldown_until.is_none(), "a cleared");
        assert!(snap.accounts[1].cooldown_until.is_some(), "b untouched");
        assert!(
            !pool.clear_cooldown_if(&id("a"), &fp, reset_at),
            "nothing left to lift"
        );

        // A park set AFTER the reset is not explained by it and stays (a
        // retried redemption answering `already_redeemed`).
        pool.record_429(&id("a"), Some(Duration::from_secs(7200)), at(NOW_SECS + 61));
        assert!(!pool.clear_cooldown_if(&id("a"), &fp, reset_at));
        assert!(pool.snapshot().accounts[0].cooldown_until.is_some());

        // A stale fingerprint (credential replaced in flight) changes nothing.
        let stale = AccountFingerprint {
            generation: fp.generation + 1_000,
            ..fp
        };
        assert!(!pool.clear_cooldown_if(&id("a"), &stale, at(NOW_SECS + 120)));
        assert!(pool.snapshot().accounts[0].cooldown_until.is_some());
    }

    /// Construct a `QuotaWindow` directly for `maybe_self_heal` unit tests.
    fn window(utilization: f64, resets_at_secs: u64, fetched_at_secs: u64) -> QuotaWindow {
        QuotaWindow {
            utilization,
            resets_at: at(resets_at_secs),
            fetched_at: at(fetched_at_secs),
            source: WindowSource::UsagePoll,
        }
    }

    /// Park an account on a `Heuristic` cooldown set at `set_at`, returning it
    /// ready for direct `maybe_self_heal` calls.
    fn heuristic_parked(set_at: SystemTime) -> AccountState {
        let mut acct = AccountState::fresh(&oauth_account("a"));
        acct.cooldown_until = set_at.checked_add(DEFAULT_HEURISTIC_COOLDOWN);
        acct.cooldown_source = Some(CooldownSource::Heuristic);
        acct.cooldown_set_at = Some(set_at);
        acct
    }

    // SCHED-15(a): newer data with the weekly window under 100% clears a
    // Heuristic cooldown.
    #[test]
    fn maybe_self_heal_clears_heuristic_when_all_windows_have_capacity() {
        let mut acct = heuristic_parked(now());
        acct.seven_day = Some(window(0.99, NOW_SECS + 86_400, NOW_SECS + 1));
        acct.maybe_self_heal(None, at(NOW_SECS + 1));
        assert!(acct.cooldown_until.is_none());
        assert!(acct.cooldown_source.is_none());
        assert!(acct.cooldown_set_at.is_none());
    }

    // SCHED-15(b): a RetryAfter park is an explicit upstream instruction:
    // fresh capacity alone never clears it — only a replenishment (the weekly
    // reading FELL since the last one) does.
    #[test]
    fn maybe_self_heal_keeps_retry_after_without_a_replenishment() {
        let parked = || {
            let mut acct = AccountState::fresh(&oauth_account("a"));
            acct.cooldown_until = Some(at(NOW_SECS + 600));
            acct.cooldown_source = Some(CooldownSource::RetryAfter);
            acct.cooldown_set_at = Some(now());
            acct.seven_day = Some(window(0.0, NOW_SECS + 3600, NOW_SECS + 1));
            acct
        };
        // No earlier reading.
        let mut acct = parked();
        acct.maybe_self_heal(None, at(NOW_SECS + 1));
        assert_eq!(acct.cooldown_until, Some(at(NOW_SECS + 600)));
        assert_eq!(acct.cooldown_source, Some(CooldownSource::RetryAfter));
        // Earlier reading already as low.
        let mut acct = parked();
        acct.maybe_self_heal(
            Some(window(0.0, NOW_SECS + 3600, NOW_SECS)),
            at(NOW_SECS + 1),
        );
        assert_eq!(acct.cooldown_until, Some(at(NOW_SECS + 600)));
        // Earlier reading whose window already expired reads 0%: no fall.
        let mut acct = parked();
        acct.maybe_self_heal(
            Some(window(1.0, NOW_SECS - 1, NOW_SECS - 10)),
            at(NOW_SECS + 1),
        );
        assert_eq!(acct.cooldown_until, Some(at(NOW_SECS + 600)));
    }

    // SCHED-15(d): a RetryAfter park clears when the weekly reading falls by
    // at least REPLENISH_MIN_DROP and leaves room (reset or purchased quota).
    #[test]
    fn maybe_self_heal_clears_retry_after_on_replenishment() {
        let mut acct = AccountState::fresh(&oauth_account("a"));
        acct.cooldown_until = Some(at(NOW_SECS + 30 * 3600));
        acct.cooldown_source = Some(CooldownSource::RetryAfter);
        acct.cooldown_set_at = Some(now());
        acct.seven_day = Some(window(0.0, NOW_SECS + 30 * 3600, NOW_SECS + 60));
        acct.maybe_self_heal(
            Some(window(1.0, NOW_SECS + 30 * 3600, NOW_SECS)),
            at(NOW_SECS + 60),
        );
        assert!(acct.cooldown_until.is_none());
        assert!(acct.cooldown_source.is_none());
        assert!(acct.cooldown_set_at.is_none());
    }

    // SCHED-15(c): strict-newer guard — data with `fetched_at == cooldown_set_at`
    // (here, `now == set_at`) must not heal; the 429's own response can't clear
    // the cooldown it just set.
    #[test]
    fn maybe_self_heal_requires_strictly_newer_than_cooldown_set_at() {
        let mut acct = heuristic_parked(now());
        acct.seven_day = Some(window(0.10, NOW_SECS + 3600, NOW_SECS));
        // now == cooldown_set_at -> not strictly newer.
        acct.maybe_self_heal(None, now());
        assert!(acct.cooldown_until.is_some());
        assert_eq!(acct.cooldown_source, Some(CooldownSource::Heuristic));
    }

    // ---- scope-aware 429 classification + Fable cooldown separation (W2) ----

    /// A Fable weekly `limits[]` reading for the account's scoped list.
    fn fable_reading(util: f64, active: bool, critical: bool) -> ScopedLimitReading {
        ScopedLimitReading {
            scope_label: "Fable".into(),
            reading: reading(util, NOW_SECS + 86_400),
            severity: if critical {
                window::LimitSeverity::Critical
            } else {
                window::LimitSeverity::Normal
            },
            is_active: active,
        }
    }

    fn usage_with_fable(seven: Option<WindowReading>, fable: ScopedLimitReading) -> UsageSnapshot {
        UsageSnapshot {
            seven_day: seven,
            scoped: vec![fable],
        }
    }

    /// THE mandatory W0 regression test: a Fable 429 (no Retry-After, no unified
    /// headers) while all-models weekly is NOT critical must bench ONLY the
    /// Fable scope — the account stays eligible for a non-Fable (haiku) request
    /// and is excluded ONLY for a Fable request, by the Fable-scoped cooldown.
    #[test]
    fn fable_429_benches_only_fable_scope_leaving_the_account_eligible_for_non_fable() {
        use select::{gate_scoped, IneligibleReason, RequestScope};
        let mut state = PoolState::from_accounts(&[oauth_account("a")]);
        // All-models weekly well under threshold; no Fable snapshot at all.
        state.record_usage(
            &id("a"),
            &usage(Some(reading(0.40, NOW_SECS + 86_400))),
            now(),
        );

        // Fable-family 429, no retry-after, no headers.
        let recorded = state.record_429_classified(&id("a"), None, Some("fable-5"), now());
        // Snapshot said Fable OK → suspect mismatch, but the Fable-scoped
        // cooldown is set REGARDLESS (never defaulted to account-wide).
        assert_eq!(recorded, Cooldown429Reason::FableSuspectSnapshotMismatch);
        assert!(
            state.accounts[0].cooldown_until.is_none(),
            "a Fable 429 must NOT park the whole account"
        );
        assert_eq!(state.accounts[0].scoped_cooldowns.len(), 1);

        let snapshot = state.snapshot();
        let a = &snapshot.accounts[0];
        let p = params();
        // Non-Fable (haiku) request: A stays eligible.
        assert_eq!(
            gate_scoped(a, &p, now(), false, false, RequestScope::NonFable),
            None,
            "non-Fable request stays eligible despite the Fable-only 429"
        );
        // Fable request: A is excluded by the Fable-scoped cooldown.
        assert_eq!(
            gate_scoped(a, &p, now(), false, false, RequestScope::Fable),
            Some(IneligibleReason::FableCoolingDown),
            "Fable request is benched by the Fable-scoped cooldown"
        );
        // The scoped park is transient (self-limits by DEFAULT_HEURISTIC_COOLDOWN).
        let after = at(NOW_SECS + DEFAULT_HEURISTIC_COOLDOWN.as_secs());
        assert_eq!(
            gate_scoped(a, &p, after, false, false, RequestScope::Fable),
            None,
            "Fable-scoped cooldown lifts once its park expires"
        );
    }

    #[test]
    fn non_fable_429_without_retry_after_still_parks_the_whole_account() {
        // Regression preservation: the pre-W2 whole-account heuristic park is
        // unchanged for non-Fable (scope-blind corroboration) 429s.
        let mut state = PoolState::from_accounts(&[oauth_account("a")]);
        let recorded = state.record_429_classified(&id("a"), None, Some("claude-haiku-4-5"), now());
        assert_eq!(recorded, Cooldown429Reason::AccountAllObserved);
        assert_eq!(
            state.accounts[0].cooldown_until,
            Some(at(NOW_SECS + DEFAULT_HEURISTIC_COOLDOWN.as_secs()))
        );
        assert_eq!(
            state.accounts[0].cooldown_source,
            Some(CooldownSource::Heuristic)
        );
        assert!(state.accounts[0].scoped_cooldowns.is_empty());
    }

    #[test]
    fn retry_after_fable_429_parks_account_wide_not_scoped() {
        // A retry-after 429 is an explicit upstream instruction → account-wide
        // RetryAfter park as today, even for a Fable request.
        let mut state = PoolState::from_accounts(&[oauth_account("a")]);
        let recorded = state.record_429_classified(
            &id("a"),
            Some(Duration::from_secs(60)),
            Some("fable-5"),
            now(),
        );
        assert_eq!(recorded, Cooldown429Reason::HeaderRetryAfter);
        assert_eq!(
            state.accounts[0].cooldown_source,
            Some(CooldownSource::RetryAfter)
        );
        assert!(
            state.accounts[0].scoped_cooldowns.is_empty(),
            "retry-after Fable 429 parks account-wide, not scoped"
        );
    }

    #[test]
    fn fable_429_with_corroborating_snapshot_reasons_observed_critical() {
        // The dev1 evidence shape: Fable weekly 100% active/critical, all-models
        // 7d only 58% → Fable-scoped cooldown + reason ObservedCritical, and NO
        // account-wide escalation (7d not critical) — non-Fable stays eligible.
        let mut state = PoolState::from_accounts(&[oauth_account("a")]);
        state.record_usage(
            &id("a"),
            &usage_with_fable(
                Some(reading(0.58, NOW_SECS + 86_400)),
                fable_reading(1.0, true, true),
            ),
            now(),
        );
        let recorded = state.record_429_classified(&id("a"), None, Some("fable-5"), now());
        assert_eq!(recorded, Cooldown429Reason::FableObservedCritical);
        assert!(
            state.accounts[0].cooldown_until.is_none(),
            "7d not critical → no account-wide escalation"
        );
        let snapshot = state.snapshot();
        let a = &snapshot.accounts[0];
        assert!(a.fable_cooldown_active(now()), "Fable-scoped cooldown set");
        assert!(
            a.fable_weekly_exhausted(now(), 0.98),
            "preemptive Fable exclusion also engaged"
        );
    }

    #[test]
    fn fable_429_escalates_account_wide_when_account_windows_corroborate() {
        // 7d itself reads critical (≥95%): genuine whole-account exhaustion, so
        // the Fable 429 ALSO parks account-wide (belt-and-suspenders over the
        // ceiling gate) — the corroboration escalation path.
        let mut state = PoolState::from_accounts(&[oauth_account("a")]);
        state.record_usage(
            &id("a"),
            &usage(Some(reading(0.97, NOW_SECS + 86_400))),
            now(),
        );
        let recorded = state.record_429_classified(&id("a"), None, Some("fable-5"), now());
        // No Fable snapshot → mismatch reason, but escalation is orthogonal.
        assert_eq!(recorded, Cooldown429Reason::FableSuspectSnapshotMismatch);
        assert!(!state.accounts[0].scoped_cooldowns.is_empty());
        assert!(
            state.accounts[0].cooldown_until.is_some(),
            "critical 7d corroborates → account-wide escalation"
        );
        assert_eq!(
            state.accounts[0].cooldown_source,
            Some(CooldownSource::Heuristic)
        );
    }

    #[test]
    fn record_429_classified_on_missing_account_is_unknown_noop() {
        let mut state = PoolState::from_accounts(&[oauth_account("a")]);
        let recorded = state.record_429_classified(&id("ghost"), None, Some("fable-5"), now());
        assert_eq!(recorded, Cooldown429Reason::Unknown);
    }

    #[test]
    fn cooldown_scope_matches_label_is_case_insensitive() {
        let fable = CooldownScope::ModelScoped("Fable".into());
        assert!(fable.matches_label("fable"));
        assert!(fable.matches_label("FABLE"));
        assert!(!fable.matches_label("Opus"));
        assert_eq!(fable.label(), Some("Fable"));
        assert_eq!(CooldownScope::AccountWide.label(), None);
        assert!(!CooldownScope::AccountWide.matches_label("Fable"));
    }

    #[test]
    fn auth_failure_marks_and_credential_update_heals() {
        let mut state = PoolState::from_accounts(&[oauth_account("a")]);
        state.record_auth_failure(&id("a"), None);
        assert_eq!(state.accounts[0].health, AccountHealth::AuthFailed);
        state.update_credential(
            &id("a"),
            AccountCredential::Oauth {
                account_uuid: "uuid-a".into(),
                access_token: "new-at".into(),
                refresh_token: "new-rt".into(),
                expires_at_ms: 9_999,
                tier: None,
                last_refresh_ms: None,
                login_expires_at_ms: None,
            },
        );
        assert_eq!(state.accounts[0].health, AccountHealth::Healthy);
        match &state.accounts[0].credential {
            AccountCredential::Oauth { access_token, .. } => assert_eq!(access_token, "new-at"),
            other => panic!("unexpected credential {other:?}"),
        }
    }

    /// Legacy (routing-disabled) current — these tests drive the `None`
    /// group, so the single legacy slot holds the selection.
    fn legacy(state: &PoolState) -> Option<AccountId> {
        state.current.get(&LaneSlot::shared(LEGACY_GROUP)).cloned()
    }

    fn snap_legacy(pool: &AccountPool) -> Option<AccountId> {
        pool.snapshot().legacy_current().cloned()
    }

    #[test]
    fn commit_switch_cas_aborts_on_changed_current() {
        let mut state = PoolState::from_accounts(&[oauth_account("a"), oauth_account("b")]);
        state
            .current
            .insert(LaneSlot::shared(LEGACY_GROUP), id("a"));
        let err = state
            .commit_switch(None, None, &id("b"), &params(), now())
            .unwrap_err();
        assert_eq!(
            err,
            SwitchError::CurrentChanged {
                actual: Some(id("a")),
            }
        );
        assert_eq!(legacy(&state), Some(id("a")), "nothing mutated on abort");
    }

    #[test]
    fn commit_switch_rejects_unknown_target() {
        let mut state = PoolState::from_accounts(&[oauth_account("a")]);
        let err = state
            .commit_switch(None, None, &id("ghost"), &params(), now())
            .unwrap_err();
        assert_eq!(err, SwitchError::UnknownAccount(id("ghost")));
    }

    #[test]
    fn commit_switch_rejects_target_that_became_ineligible() {
        let mut state = PoolState::from_accounts(&[oauth_account("a"), oauth_account("b")]);
        // Target b 429s between selection and commit.
        state.record_429(&id("b"), Some(Duration::from_secs(60)), now());
        let err = state
            .commit_switch(None, None, &id("b"), &params(), now())
            .unwrap_err();
        assert_eq!(
            err,
            SwitchError::TargetIneligible {
                account: id("b"),
                reason: IneligibleReason::CoolingDown,
            }
        );
        assert!(legacy(&state).is_none());
    }

    #[test]
    fn commit_switch_applies_on_clean_cas() {
        let mut state = PoolState::from_accounts(&[oauth_account("a"), oauth_account("b")]);
        state
            .current
            .insert(LaneSlot::shared(LEGACY_GROUP), id("a"));
        let current = legacy(&state);
        state
            .commit_switch(None, current.as_ref(), &id("b"), &params(), now())
            .unwrap();
        assert_eq!(legacy(&state), Some(id("b")));
    }

    #[test]
    fn fable_pick_does_not_move_nonfable_current() {
        // The whole point of the fable-head split: a Fable request that switches
        // accounts pins ONLY the fable_current slot and never disturbs the
        // non-Fable current. Non-Fable current is "a"; a Fable commit switches
        // to "b" — "a" must stay put while the fable slot becomes "b".
        let mut state = PoolState::from_accounts(&[oauth_account("a"), oauth_account("b")]);
        state
            .current
            .insert(LaneSlot::shared(LEGACY_GROUP), id("a"));
        // The fable slot starts empty, so the Fable CAS expects None (NOT "a") —
        // the non-Fable current does not block a first Fable pick.
        state
            .commit_switch_scoped(
                None,
                None,
                &id("b"),
                &params(),
                now(),
                select::RequestScope::Fable,
            )
            .expect("fable commit succeeds against the empty fable slot");
        assert_eq!(
            legacy(&state),
            Some(id("a")),
            "non-Fable current is untouched by a Fable switch"
        );
        assert_eq!(
            state.fable_current.get(&LaneSlot::shared(LEGACY_GROUP)),
            Some(&id("b")),
            "the Fable switch pinned its own slot"
        );
    }

    #[test]
    fn nonfable_commit_does_not_move_fable_current() {
        // The mirror invariant: a non-Fable switch never disturbs the fable slot.
        let mut state = PoolState::from_accounts(&[oauth_account("a"), oauth_account("b")]);
        state
            .fable_current
            .insert(LaneSlot::shared(LEGACY_GROUP), id("a"));
        state
            .commit_switch(None, None, &id("b"), &params(), now())
            .expect("non-Fable commit succeeds against the empty non-Fable slot");
        assert_eq!(
            legacy(&state),
            Some(id("b")),
            "non-Fable switch pinned the non-Fable slot"
        );
        assert_eq!(
            state.fable_current.get(&LaneSlot::shared(LEGACY_GROUP)),
            Some(&id("a")),
            "fable current is untouched by a non-Fable switch"
        );
    }

    #[test]
    fn evaluate_initial_selection_commits() {
        let pool = AccountPool::new(&[oauth_account("a")]);
        let decision = pool.evaluate(None, &params(), now());
        assert_eq!(decision, Decision::Switch { to: id("a") });
        assert_eq!(snap_legacy(&pool), Some(id("a")));
    }

    #[test]
    fn evaluate_stays_then_switches_on_429() {
        let pool = AccountPool::new(&[oauth_account("a"), oauth_account("b")]);
        // a wins the initial id tiebreak.
        assert_eq!(
            pool.evaluate(None, &params(), now()),
            Decision::Switch { to: id("a") }
        );
        assert_eq!(pool.evaluate(None, &params(), now()), Decision::Stay);
        pool.record_429(&id("a"), Some(Duration::from_secs(120)), now());
        assert_eq!(
            pool.evaluate(None, &params(), now()),
            Decision::Switch { to: id("b") }
        );
        assert_eq!(snap_legacy(&pool), Some(id("b")));
    }

    #[test]
    fn evaluate_exhausted_clears_current_and_reports_reset() {
        let pool = AccountPool::new(&[oauth_account("a")]);
        assert_eq!(
            pool.evaluate(None, &params(), now()),
            Decision::Switch { to: id("a") }
        );
        pool.record_429(&id("a"), Some(Duration::from_secs(2)), now());
        assert_eq!(
            pool.evaluate(None, &params(), now()),
            Decision::Exhausted {
                retry_after: Some(Duration::from_secs(2)),
            }
        );
        assert!(snap_legacy(&pool).is_none());
        assert!(pool.lease_for(None, &params()).is_err());
        // After the park expires the account is selectable again.
        assert_eq!(
            pool.evaluate(None, &params(), at(NOW_SECS + 3)),
            Decision::Switch { to: id("a") }
        );
    }

    #[test]
    fn switch_to_eligible_target_commits_and_refuses_ineligible() {
        let pool = AccountPool::new(&[oauth_account("a"), oauth_account("b")]);
        pool.evaluate(None, &params(), now());
        assert_eq!(snap_legacy(&pool), Some(id("a")));

        // Eligible target: manual switch commits.
        pool.switch_to(&id("b"), &params(), now()).unwrap();
        assert_eq!(snap_legacy(&pool), Some(id("b")));

        // Ineligible target (parked by a 429): refused, current unchanged.
        pool.record_429(&id("a"), Some(Duration::from_secs(60)), now());
        let err = pool.switch_to(&id("a"), &params(), now()).unwrap_err();
        assert_eq!(
            err,
            SwitchError::TargetIneligible {
                account: id("a"),
                reason: IneligibleReason::CoolingDown,
            }
        );
        assert_eq!(snap_legacy(&pool), Some(id("b")));

        // Unknown target: refused.
        let err = pool.switch_to(&id("ghost"), &params(), now()).unwrap_err();
        assert_eq!(err, SwitchError::UnknownAccount(id("ghost")));
    }

    #[test]
    fn switch_to_does_not_cancel_in_flight_leases() {
        let pool = AccountPool::new(&[oauth_account("a"), oauth_account("b")]);
        pool.evaluate(None, &params(), now());
        let lease = pool.lease_for(None, &params()).unwrap();
        assert_eq!(lease.account_id(), &id("a"));

        pool.switch_to(&id("b"), &params(), now()).unwrap();
        assert_eq!(snap_legacy(&pool), Some(id("b")));
        assert_eq!(
            pool.snapshot().accounts[0].in_flight,
            1,
            "manual switch leaves the live lease pinned to a"
        );
        drop(lease);
        assert_eq!(pool.snapshot().accounts[0].in_flight, 0);
    }

    #[test]
    fn lease_pins_credential_across_switch_and_refresh() {
        let pool = AccountPool::new(&[oauth_account("a"), oauth_account("b")]);
        pool.evaluate(None, &params(), now());
        let lease = pool.lease_for(None, &params()).unwrap();
        assert_eq!(lease.account_id(), &id("a"));
        assert_eq!(pool.snapshot().accounts[0].in_flight, 1);

        // Concurrent refresh + switch must not affect the live lease.
        pool.update_credential(
            &id("a"),
            AccountCredential::Oauth {
                account_uuid: "uuid-a".into(),
                access_token: "rotated".into(),
                refresh_token: "rotated".into(),
                expires_at_ms: 1,
                tier: None,
                last_refresh_ms: None,
                login_expires_at_ms: None,
            },
        );
        pool.record_429(&id("a"), Some(Duration::from_secs(60)), now());
        pool.evaluate(None, &params(), now());
        assert_eq!(snap_legacy(&pool), Some(id("b")));
        match lease.credential() {
            AccountCredential::Oauth { access_token, .. } => {
                assert_eq!(access_token, "at-a", "lease keeps the credential clone");
            }
            other => panic!("unexpected credential {other:?}"),
        }
        assert_eq!(
            pool.snapshot().accounts[0].in_flight,
            1,
            "switching away does not yank the lease"
        );
        drop(lease);
        assert_eq!(pool.snapshot().accounts[0].in_flight, 0);
    }

    /// The lease refusal says why (issue #71); the client's `retry-after` is
    /// the walk's (`proxy::forward::lane_exhaustion`), not the lease's.
    #[test]
    fn lease_for_without_selection_reports_the_park() {
        let pool = AccountPool::new(&[oauth_account("a")]);
        pool.record_429(&id("a"), Some(Duration::from_secs(3600)), SystemTime::now());
        let err = pool.lease_for(None, &params()).unwrap_err();
        assert!(
            matches!(
                err.kind,
                select::ExhaustionKind::CooldownBlocked {
                    upstream_mandated: true,
                    ..
                }
            ),
            "{err:?}"
        );
        assert_eq!(err.eligible, 1);
    }

    #[test]
    fn lease_for_refuses_cooling_current() {
        let pool = AccountPool::new(&[oauth_account("a")]);
        pool.evaluate(None, &params(), now());
        // Park far in the future relative to the real clock used by lease_for.
        pool.record_429(&id("a"), Some(Duration::from_secs(3600)), SystemTime::now());
        assert!(pool.lease_for(None, &params()).is_err());
    }

    #[test]
    fn reload_preserves_state_and_clears_removed_current() {
        let pool = AccountPool::new(&[oauth_account("a"), oauth_account("b")]);
        pool.evaluate(None, &params(), now());
        assert_eq!(snap_legacy(&pool), Some(id("a")));
        pool.record_429(&id("b"), Some(Duration::from_secs(60)), now());

        // Drop a, keep b (cooldown must survive), add c.
        pool.reload_accounts(&[oauth_account("b"), oauth_account("c")]);
        let snapshot = pool.snapshot();
        assert!(
            snapshot.legacy_current().is_none(),
            "removed current is cleared"
        );
        let b = snapshot.accounts.iter().find(|a| a.id == id("b")).unwrap();
        assert!(b.cooldown_until.is_some(), "surviving account keeps state");
        assert!(snapshot.accounts.iter().any(|a| a.id == id("c")));
        assert!(!snapshot.accounts.iter().any(|a| a.id == id("a")));
    }

    /// Same account name and same upstream uuid, DIFFERENT access token —
    /// exactly what a re-login mints (`docs/keys-history/spec.md` §L step 3).
    fn oauth_account_with_token(name: &str, access_token: &str) -> AccountConfig {
        let mut account = oauth_account(name);
        if let AccountCredential::Oauth {
            access_token: slot, ..
        } = &mut account.credential
        {
            *slot = access_token.to_string();
        }
        account
    }

    /// `docs/keys-history/spec.md` §L step 3: a re-login reaches the pool as a
    /// roster reload, not as [`PoolState::update_credential`] — so the reload
    /// is what must end the auth failure. Otherwise the account the operator
    /// just logged back in stays benched until a restart.
    #[test]
    fn reload_with_changed_credential_clears_auth_failure() {
        let pool = AccountPool::new(&[oauth_account("a")]);
        pool.record_auth_failure(&id("a"), None);
        assert!(!pool.snapshot().accounts[0].healthy, "precondition");

        pool.reload_accounts(&[oauth_account_with_token("a", "at-a-relogin")]);

        assert!(
            pool.snapshot().accounts[0].healthy,
            "a re-login's fresh credential ends the auth failure"
        );
    }

    /// §L step 4: the SAME credential re-applied (any unrelated config reload —
    /// a pause toggle, an `import`) is no new evidence, so it must not
    /// resurrect a failed account into selection.
    #[test]
    fn reload_with_unchanged_credential_keeps_auth_failure() {
        let pool = AccountPool::new(&[oauth_account("a")]);
        pool.record_auth_failure(&id("a"), None);

        pool.reload_accounts(&[oauth_account("a")]);

        assert!(
            !pool.snapshot().accounts[0].healthy,
            "byte-identical credentials are not a re-login"
        );
    }

    /// A non-auth `Errored` account is not healed either: only `AuthFailed` is
    /// the failure a new credential answers (same rule as
    /// [`PoolState::update_credential`]).
    #[test]
    fn reload_with_changed_credential_keeps_non_auth_error() {
        let pool = AccountPool::new(&[oauth_account("a")]);
        pool.write().accounts[0].health = AccountHealth::Errored("upstream 500".into());

        pool.reload_accounts(&[oauth_account_with_token("a", "at-a-relogin")]);

        assert_eq!(
            pool.read().accounts[0].health,
            AccountHealth::Errored("upstream 500".into()),
            "a credential swap says nothing about a non-auth error"
        );
    }

    /// §L step 4: a re-login heals auth health and drops the usage evidence the
    /// retired credential earned (see the window tests below) — but the
    /// operator pause and an active cooldown are NOT usage evidence and
    /// survive it.
    #[test]
    fn reload_with_changed_credential_keeps_pause_and_cooldown() {
        let pool = AccountPool::new(&[oauth_account("a")]);
        pool.record_429(&id("a"), Some(Duration::from_secs(600)), now());
        pool.apply_paused(&std::collections::BTreeSet::from(["a".to_string()]));
        pool.record_auth_failure(&id("a"), None);

        pool.reload_accounts(&[oauth_account_with_token("a", "at-a-relogin")]);

        let snapshot = pool.snapshot();
        let a = &snapshot.accounts[0];
        assert!(a.healthy, "auth failure healed");
        assert_eq!(a.cooldown_until, Some(now() + Duration::from_secs(600)));
        assert_eq!(a.cooldown_source, Some(CooldownSource::RetryAfter));
        assert!(a.paused, "the operator pause outlives a re-login");
    }

    /// Shared host 2026-09-18..21: `claude:ai2` / `claude:ai10` were re-logged out of
    /// `AuthFailed` and then sat at "usage stale 2d14h" for two days — the
    /// windows fetched under the RETIRED credential survived the re-login, and
    /// a stale account is never selected, so no response header ever refilled
    /// them (the usage poller was 429-rate-limited). The heal must hand the
    /// account back COLD, which IS eligible.
    #[test]
    fn relogin_of_auth_failed_account_drops_stale_usage_windows() {
        let pool = AccountPool::new(&[oauth_account("a")]);
        // Read while the now-retired credential was still live.
        pool.record_usage(
            &id("a"),
            &usage_with_fable(
                Some(reading(0.80, NOW_SECS + 86_400)),
                fable_reading(0.30, true, false),
            ),
            at(NOW_SECS - 200_000),
        );
        pool.record_auth_failure(&id("a"), None);

        pool.reload_accounts(&[oauth_account_with_token("a", "at-a-relogin")]);

        let state = pool.read();
        let a = &state.accounts[0];
        assert_eq!(a.health, AccountHealth::Healthy, "the re-login heals");
        assert!(
            a.seven_day.is_none(),
            "7d window was read under the retired credential"
        );
        assert!(
            a.scoped_limits.is_empty(),
            "scoped limits are usage evidence too"
        );
    }

    /// A credential that rotates on a HEALTHY account (a token refresh landing
    /// as a config reload) is the SAME login: it answers no auth failure, so
    /// its windows are still true and must not be thrown away.
    #[test]
    fn relogin_of_healthy_account_keeps_usage_windows() {
        let pool = AccountPool::new(&[oauth_account("a")]);
        pool.record_usage(
            &id("a"),
            &usage_with_fable(
                Some(reading(0.80, NOW_SECS + 86_400)),
                fable_reading(0.30, true, false),
            ),
            now(),
        );

        pool.reload_accounts(&[oauth_account_with_token("a", "at-a-relogin")]);

        let state = pool.read();
        let a = &state.accounts[0];
        assert_eq!(
            a.seven_day.map(|w| w.utilization),
            Some(0.80),
            "a healthy account's windows survive a credential rotation"
        );
        assert_eq!(a.scoped_limits.len(), 1, "scoped limits survive too");
    }

    /// §L step 4 again, from the usage side: a byte-identical credential is no
    /// re-login at all, so it neither heals the auth failure nor discards the
    /// windows — an unrelated reload (a pause toggle) must change nothing.
    #[test]
    fn identical_credential_reload_keeps_windows_and_health() {
        let pool = AccountPool::new(&[oauth_account("a")]);
        pool.record_usage(
            &id("a"),
            &usage_with_fable(
                Some(reading(0.80, NOW_SECS + 86_400)),
                fable_reading(0.30, true, false),
            ),
            at(NOW_SECS - 200_000),
        );
        pool.record_auth_failure(&id("a"), None);

        pool.reload_accounts(&[oauth_account("a")]);

        let state = pool.read();
        let a = &state.accounts[0];
        assert_eq!(
            a.health,
            AccountHealth::AuthFailed,
            "same credential bytes are not a re-login"
        );
        assert_eq!(a.seven_day.map(|w| w.utilization), Some(0.80));
        assert_eq!(a.scoped_limits.len(), 1);
    }

    /// `docs/keys-history/relogin-trace.md` B1: a 401 earned by the credential
    /// a re-login RETIRED must not bench the account that re-login healed.
    #[test]
    fn record_auth_failure_if_refuses_a_retired_credential() {
        let pool = AccountPool::new(&[oauth_account("a")]);
        let stale = pool.fingerprint(&id("a")).expect("fingerprint");

        // The re-login lands while the old credential's request is in flight.
        pool.reload_accounts(&[oauth_account_with_token("a", "at-a-relogin")]);

        assert!(
            !pool.record_auth_failure_if(
                &id("a"),
                &stale,
                None,
                crate::auth_cause::AuthCause::TokenRejected
            ),
            "the guard reports the stale result was discarded"
        );
        assert!(
            pool.snapshot().accounts[0].healthy,
            "the re-logged-in account stays healthy"
        );
    }

    /// The same guard still benches on a REAL failure: a 401 from the account's
    /// CURRENT credential is not stale.
    #[test]
    fn record_auth_failure_if_accepts_the_live_credential() {
        let pool = AccountPool::new(&[oauth_account("a")]);
        let live = pool.fingerprint(&id("a")).expect("fingerprint");

        assert!(pool.record_auth_failure_if(
            &id("a"),
            &live,
            None,
            crate::auth_cause::AuthCause::TokenRejected
        ));
        assert!(!pool.snapshot().accounts[0].healthy);
    }

    /// A usage poll or a request already in flight when the background
    /// refresh benched the login as expired completes with a 403 / 401 for
    /// the same credential: the expiry stays the reported cause (status and
    /// time too) — those failures are its symptoms.
    #[test]
    fn late_usage_403_keeps_the_refresh_verdict() {
        use crate::auth_cause::AuthCause;
        for (status, symptom) in [
            (http::StatusCode::FORBIDDEN, AuthCause::UsageForbidden),
            (http::StatusCode::UNAUTHORIZED, AuthCause::TokenRejected),
        ] {
            let pool = AccountPool::new(&[oauth_account("a")]);
            let fp = pool.fingerprint(&id("a")).expect("fingerprint");
            assert!(pool.record_auth_failure_if(
                &id("a"),
                &fp,
                Some(http::StatusCode::BAD_REQUEST),
                AuthCause::LoginExpired,
            ));
            let first = pool.snapshot().accounts[0].auth_failure.expect("cause");
            assert!(pool.record_auth_failure_if(&id("a"), &fp, Some(status), symptom));
            let account = &pool.snapshot().accounts[0];
            assert!(!account.healthy);
            assert_eq!(account.auth_failure, Some(first), "{symptom:?}");
            assert_eq!(account.auth_failure_status, Some(400), "{symptom:?}");
        }
        let pool = AccountPool::new(&[oauth_account("a")]);
        let fp = pool.fingerprint(&id("a")).expect("fingerprint");
        assert!(pool.record_auth_failure_if(
            &id("a"),
            &fp,
            Some(http::StatusCode::BAD_REQUEST),
            AuthCause::LoginExpired,
        ));
        let account = &pool.snapshot().accounts[0];
        assert_eq!(account.auth_failure_status, Some(400));
        // A weaker verdict (a bare refresh rejection) does not replace the
        // named expiry; a stronger one (the provider suspending the account)
        // does.
        assert!(pool.record_auth_failure_if(
            &id("a"),
            &fp,
            Some(http::StatusCode::BAD_REQUEST),
            AuthCause::RefreshRejected,
        ));
        assert_eq!(
            pool.snapshot().accounts[0].auth_failure.map(|f| f.cause),
            Some(AuthCause::LoginExpired)
        );
        assert!(pool.record_auth_failure_if(
            &id("a"),
            &fp,
            Some(http::StatusCode::FORBIDDEN),
            AuthCause::AccessSuspended,
        ));
        let account = &pool.snapshot().accounts[0];
        assert_eq!(
            account.auth_failure.map(|f| f.cause),
            Some(AuthCause::AccessSuspended)
        );
        assert_eq!(account.auth_failure_status, Some(403));
        // …and a later bare refresh rejection does not undo the suspension.
        assert!(pool.record_auth_failure_if(
            &id("a"),
            &fp,
            Some(http::StatusCode::BAD_REQUEST),
            AuthCause::RefreshRejected,
        ));
        assert_eq!(
            pool.snapshot().accounts[0].auth_failure.map(|f| f.cause),
            Some(AuthCause::AccessSuspended)
        );
    }

    /// An equally strong later verdict replaces the recorded one — cause,
    /// status and time together (`AuthCause::rank`).
    #[test]
    fn an_equal_rank_verdict_replaces_the_recorded_one() {
        use crate::auth_cause::{AuthCause, AuthFailure};
        let pool = AccountPool::new(&[oauth_account("a")]);
        let first = AuthFailure {
            cause: AuthCause::AccountRejected,
            at_ms: 1_000,
        };
        let second = AuthFailure {
            cause: AuthCause::AccessSuspended,
            at_ms: 2_000,
        };
        pool.write().record_auth_failure_with(
            &id("a"),
            Some(http::StatusCode::PAYMENT_REQUIRED),
            Some(first),
        );
        pool.write().record_auth_failure_with(
            &id("a"),
            Some(http::StatusCode::FORBIDDEN),
            Some(second),
        );
        let account = &pool.snapshot().accounts[0];
        assert_eq!(account.auth_failure, Some(second));
        assert_eq!(account.auth_failure_status, Some(403));
        // …while a weaker one (same credential) leaves it untouched.
        pool.write().record_auth_failure_with(
            &id("a"),
            Some(http::StatusCode::BAD_REQUEST),
            Some(AuthFailure {
                cause: AuthCause::LoginExpired,
                at_ms: 3_000,
            }),
        );
        let account = &pool.snapshot().accounts[0];
        assert_eq!(account.auth_failure, Some(second));
        assert_eq!(account.auth_failure_status, Some(403));
    }

    #[test]
    fn auth_failure_status_is_credential_scoped_and_cleared_on_healing() {
        let account = oauth_account("a");
        let pool = AccountPool::new(std::slice::from_ref(&account));
        let old = pool.fingerprint(&id("a")).expect("fingerprint");
        assert!(pool.record_auth_failure_if(
            &id("a"),
            &old,
            Some(http::StatusCode::NOT_FOUND),
            crate::auth_cause::AuthCause::LoginExpired,
        ));
        assert_eq!(
            pool.snapshot().accounts[0].auth_failure.map(|f| f.cause),
            Some(crate::auth_cause::AuthCause::LoginExpired)
        );
        assert_eq!(pool.snapshot().accounts[0].auth_failure_status, Some(404));
        // Unrelated reload retains the known status; changed credentials clear it.
        pool.reload_accounts(&[account]);
        assert_eq!(pool.snapshot().accounts[0].auth_failure_status, Some(404));
        pool.reload_accounts(&[oauth_account_with_token("a", "new-token")]);
        assert!(pool.snapshot().accounts[0].healthy);
        assert_eq!(pool.snapshot().accounts[0].auth_failure_status, None);
        assert_eq!(
            pool.snapshot().accounts[0].auth_failure,
            None,
            "the re-login that heals the account clears its cause"
        );
        assert!(!pool.record_auth_failure_if(
            &id("a"),
            &old,
            Some(http::StatusCode::SERVICE_UNAVAILABLE),
            crate::auth_cause::AuthCause::TokenRejected,
        ));
        assert_eq!(pool.snapshot().accounts[0].auth_failure_status, None);
        let current = pool.fingerprint(&id("a")).expect("fingerprint");
        assert!(pool.record_auth_failure_if(
            &id("a"),
            &current,
            Some(http::StatusCode::UNAUTHORIZED),
            crate::auth_cause::AuthCause::TokenRejected,
        ));
        pool.update_credential(
            &id("a"),
            oauth_account_with_token("a", "refreshed-token").credential,
        );
        assert!(pool.snapshot().accounts[0].healthy);
        assert_eq!(pool.snapshot().accounts[0].auth_failure_status, None);
        assert_eq!(pool.snapshot().accounts[0].auth_failure, None);
        pool.record_auth_failure(&id("a"), Some(http::StatusCode::FORBIDDEN));
        pool.record_auth_failure(&id("a"), None);
        assert_eq!(
            pool.snapshot().accounts[0].auth_failure_status,
            None,
            "no status must not reuse an earlier code"
        );
    }

    /// B2: a refresh started from the retired credential must not overwrite the
    /// credential the re-login installed — in-memory half of the race.
    #[test]
    fn update_credential_if_refuses_a_retired_credential() {
        let pool = AccountPool::new(&[oauth_account("a")]);
        let stale = pool.fingerprint(&id("a")).expect("fingerprint");

        pool.reload_accounts(&[oauth_account_with_token("a", "at-a-relogin")]);

        assert!(
            !pool.update_credential_if(
                &id("a"),
                &stale,
                oauth_account_with_token("a", "at-a-from-retired-refresh").credential,
            ),
            "the stale refresh is discarded"
        );
        match pool.credential(&id("a")).expect("credential") {
            AccountCredential::Oauth { access_token, .. } => {
                assert_eq!(access_token, "at-a-relogin", "the re-login token survives")
            }
            other => panic!("unexpected credential {other:?}"),
        }
    }

    /// A refresh of the LIVE credential still applies (and still heals auth
    /// health, same as the unguarded call it replaces).
    #[test]
    fn update_credential_if_accepts_the_live_credential_and_heals() {
        let pool = AccountPool::new(&[oauth_account("a")]);
        pool.record_auth_failure(&id("a"), None);
        let live = pool.fingerprint(&id("a")).expect("fingerprint");

        assert!(pool.update_credential_if(
            &id("a"),
            &live,
            oauth_account_with_token("a", "at-a-refreshed").credential,
        ));
        match pool.credential(&id("a")).expect("credential") {
            AccountCredential::Oauth { access_token, .. } => {
                assert_eq!(access_token, "at-a-refreshed")
            }
            other => panic!("unexpected credential {other:?}"),
        }
        assert!(pool.snapshot().accounts[0].healthy);
    }

    /// The lease pins credential AND fingerprint together, so the request's
    /// result is guarded by the fingerprint of the credential it actually sent.
    #[test]
    fn lease_pins_the_fingerprint_of_the_credential_it_carries() {
        let pool = AccountPool::new(&[oauth_account("a")]);
        pool.evaluate(None, &params(), now());
        let lease = pool.lease_for(None, &params()).expect("lease");
        assert_eq!(
            Some(lease.fingerprint()),
            pool.fingerprint(&id("a")).as_ref(),
            "fresh lease matches the live account"
        );

        pool.reload_accounts(&[oauth_account_with_token("a", "at-a-relogin")]);

        match lease.credential() {
            AccountCredential::Oauth { access_token, .. } => {
                assert_eq!(
                    access_token, "at-a",
                    "the in-flight request keeps its token"
                )
            }
            other => panic!("unexpected credential {other:?}"),
        }
        assert!(
            !pool.record_auth_failure_if(
                &id("a"),
                lease.fingerprint(),
                None,
                crate::auth_cause::AuthCause::TokenRejected
            ),
            "a result from this lease can no longer bench the account"
        );
    }

    /// B4's capture primitive: credential and fingerprint come from ONE lock,
    /// so a poller can never pair a credential with a fingerprint that
    /// describes a different one.
    #[test]
    fn credential_with_fingerprint_captures_both_together() {
        let pool = AccountPool::new(&[oauth_account("a")]);
        let (credential, fingerprint) =
            pool.credential_with_fingerprint(&id("a")).expect("capture");
        assert_eq!(fingerprint.digest, credential_digest(&credential));
        assert_eq!(Some(&fingerprint), pool.fingerprint(&id("a")).as_ref());
        assert!(pool.credential_with_fingerprint(&id("ghost")).is_none());
    }

    /// §L step 4 + `.prd/16` generation safety: the healed account keeps its
    /// in-flight lease (pinned to the OLD credential until Drop) and still
    /// takes a NEW generation, so an observation read before the re-login is
    /// refused when it lands.
    #[test]
    fn reload_with_changed_credential_keeps_leases_and_invalidates_generation() {
        let pool = AccountPool::new(&[oauth_account("a")]);
        pool.evaluate(None, &params(), now());
        let lease = pool.lease_for(None, &params()).expect("lease");
        let before = pool.fingerprint(&id("a")).expect("fingerprint");
        pool.record_auth_failure(&id("a"), None);

        pool.reload_accounts(&[oauth_account_with_token("a", "at-a-relogin")]);

        assert_eq!(
            pool.snapshot().accounts[0].in_flight,
            1,
            "a re-login never yanks an in-flight lease"
        );
        let after = pool.fingerprint(&id("a")).expect("fingerprint");
        assert!(
            after.generation > before.generation,
            "swapped credential is a new generation ({} → {})",
            before.generation,
            after.generation
        );
        assert!(
            !pool.record_usage_if(
                &id("a"),
                &before,
                &usage(Some(reading(0.9, NOW_SECS + 3600))),
                now()
            ),
            "a reading fetched before the re-login is discarded"
        );
        drop(lease);
        assert_eq!(pool.snapshot().accounts[0].in_flight, 0);
    }

    // ---- per-group sticky (routing enabled) ----

    fn codex_account(name: &str) -> AccountConfig {
        AccountConfig {
            name: name.to_string(),
            credential: AccountCredential::Codex {
                account_id: format!("acct-{name}"),
                access_token: format!("at-{name}"),
                refresh_token: format!("rt-{name}"),
                expires_at_ms: 0,
                last_refresh_ms: None,
            },
        }
    }

    #[test]
    fn evaluate_keeps_independent_current_per_group() {
        let pool = AccountPool::new(&[oauth_account("a"), codex_account("cx")]);
        // Selecting the claude group lands on the oauth account; selecting the
        // codex group lands on the codex account — independent slots.
        assert_eq!(
            pool.evaluate(Some(BackendGroup::Claude), &params(), now()),
            Decision::Switch { to: id("a") }
        );
        assert_eq!(
            pool.evaluate(Some(BackendGroup::Codex), &params(), now()),
            Decision::Switch { to: id("cx") }
        );
        let snapshot = pool.snapshot();
        assert_eq!(
            snapshot.current_for_group(BackendGroup::Claude),
            Some(&id("a"))
        );
        assert_eq!(
            snapshot.current_for_group(BackendGroup::Codex),
            Some(&id("cx"))
        );
    }

    #[test]
    fn group_filtered_evaluate_only_selects_in_group() {
        let pool = AccountPool::new(&[oauth_account("a"), codex_account("cx")]);
        // The codex group only ever selects the codex account, never the
        // claude one, even though it would win on id order.
        assert_eq!(
            pool.evaluate(Some(BackendGroup::Codex), &params(), now()),
            Decision::Switch { to: id("cx") }
        );
        // Lease for the codex group returns the codex account.
        let lease = pool
            .lease_for(Some(BackendGroup::Codex), &params())
            .unwrap();
        assert_eq!(lease.account_id(), &id("cx"));
    }

    #[test]
    fn empty_group_evaluates_to_exhausted() {
        // Only a claude account exists; the codex group has nothing.
        let pool = AccountPool::new(&[oauth_account("a")]);
        assert_eq!(
            pool.evaluate(Some(BackendGroup::Codex), &params(), now()),
            Decision::Exhausted { retry_after: None }
        );
        assert!(pool
            .lease_for(Some(BackendGroup::Codex), &params())
            .is_err());
        // The claude group is unaffected.
        assert_eq!(
            pool.evaluate(Some(BackendGroup::Claude), &params(), now()),
            Decision::Switch { to: id("a") }
        );
    }

    #[test]
    fn switch_to_sets_targets_own_group_slot() {
        let pool = AccountPool::new(&[oauth_account("a"), codex_account("cx")]);
        pool.evaluate(Some(BackendGroup::Claude), &params(), now());
        // Manually switching to the codex account sets the CODEX slot, leaving
        // the claude slot intact.
        pool.switch_to(&id("cx"), &params(), now()).unwrap();
        let snapshot = pool.snapshot();
        assert_eq!(
            snapshot.current_for_group(BackendGroup::Claude),
            Some(&id("a"))
        );
        assert_eq!(
            snapshot.current_for_group(BackendGroup::Codex),
            Some(&id("cx"))
        );
    }

    // ---- lanes (group × pool) ----

    fn key_pool() -> PoolId {
        PoolId("key:k-1".into())
    }

    /// Move `account` out of `shared` into `pool` (what pool membership will
    /// do; nothing applies it yet).
    fn move_to(pool: &AccountPool, account: &str, to: PoolId) {
        let mut state = pool.write();
        let acct = state
            .accounts
            .iter_mut()
            .find(|a| a.id.0 == account)
            .expect("account exists");
        acct.pool = to;
    }

    #[test]
    fn lane_and_pool_id_map_onto_the_group_slots() {
        assert!(PoolId::shared().is_shared());
        assert_eq!(PoolId::shared().to_string(), "shared");
        assert!(!key_pool().is_shared());
        // A group-only caller is the shared lane of that group.
        let legacy = Lane::from(None);
        assert_eq!(legacy, Lane::shared(None));
        assert_eq!(legacy.pool, PoolId::shared());
        assert_eq!(legacy.slot(), LaneSlot::shared(LEGACY_GROUP));
        assert_eq!(
            Lane::from(Some(BackendGroup::Codex)).slot(),
            LaneSlot::shared(BackendGroup::Codex)
        );
        assert_eq!(
            Lane::new(Some(BackendGroup::Codex), key_pool()).slot(),
            LaneSlot {
                group: BackendGroup::Codex,
                pool: key_pool(),
            }
        );
        // Slots sort group first, so shared-only maps keep the group order.
        assert!(
            LaneSlot {
                group: BackendGroup::Claude,
                pool: key_pool(),
            } < LaneSlot::shared(BackendGroup::Codex)
        );
    }

    #[test]
    fn every_account_starts_in_the_shared_pool() {
        let pool = AccountPool::new(&[oauth_account("a"), codex_account("cx")]);
        assert!(pool.read().accounts.iter().all(|a| a.pool.is_shared()));
        assert!(pool.snapshot().accounts.iter().all(|a| a.pool.is_shared()));
    }

    #[test]
    fn two_lanes_of_one_group_keep_separate_currents() {
        let pool = AccountPool::new(&[oauth_account("a"), oauth_account("b"), oauth_account("k")]);
        move_to(&pool, "k", key_pool());
        let shared = Lane::shared(Some(BackendGroup::Claude));
        let lent = Lane::new(Some(BackendGroup::Claude), key_pool());
        let non_fable = select::RequestScope::NonFable;
        assert_eq!(
            pool.evaluate_in(&shared, &params(), now(), non_fable),
            Decision::Switch { to: id("a") }
        );
        assert_eq!(
            pool.evaluate_in(&lent, &params(), now(), non_fable),
            Decision::Switch { to: id("k") }
        );
        let snapshot = pool.snapshot();
        assert_eq!(snapshot.current_in(&shared, non_fable), Some(&id("a")));
        assert_eq!(snapshot.current_in(&lent, non_fable), Some(&id("k")));
        // Group-only readers (status, dashboard) see the shared lane only.
        assert_eq!(
            snapshot.current_for_group(BackendGroup::Claude),
            Some(&id("a"))
        );
        assert_eq!(snapshot.representative_current(), Some(&id("a")));
        assert_eq!(
            snapshot.current_by_group().collect::<Vec<_>>(),
            vec![(BackendGroup::Claude, &id("a"))]
        );

        // A lease records the lane it was served from.
        let lease = pool
            .lease_in(&lent, &params(), non_fable)
            .expect("the key lane leases its current");
        assert_eq!(lease.account_id(), &id("k"));
        assert_eq!(lease.lane(), &lent);
        drop(lease);
        let lease = pool
            .lease_for(Some(BackendGroup::Claude), &params())
            .expect("the shared lane leases its current");
        assert_eq!(lease.account_id(), &id("a"));
        assert_eq!(lease.lane(), &shared);
        drop(lease);

        // Exhausting one lane clears only that lane's slot.
        pool.record_429(&id("k"), Some(Duration::from_secs(600)), now());
        assert!(matches!(
            pool.evaluate_in(&lent, &params(), now(), non_fable),
            Decision::Exhausted { .. }
        ));
        let snapshot = pool.snapshot();
        assert_eq!(snapshot.current_in(&lent, non_fable), None);
        assert_eq!(snapshot.current_in(&shared, non_fable), Some(&id("a")));
    }

    #[test]
    fn commit_into_one_lane_leaves_the_other_lane_alone() {
        let mut state = PoolState::from_accounts(&[oauth_account("a"), oauth_account("k")]);
        state.accounts[1].pool = key_pool();
        let shared = Lane::shared(None);
        let lent = Lane::new(None, key_pool());
        state
            .commit_switch(None, None, &id("a"), &params(), now())
            .expect("shared lane commit");
        state
            .commit_switch_in(
                &lent,
                None,
                &id("k"),
                &params(),
                now(),
                select::RequestScope::NonFable,
            )
            .expect("key lane commit: its slot was empty, not the shared current");
        assert_eq!(state.current.get(&shared.slot()), Some(&id("a")));
        assert_eq!(state.current.get(&lent.slot()), Some(&id("k")));
        assert_eq!(state.current.len(), 2);
    }

    #[test]
    fn manual_switch_pins_the_targets_own_lane() {
        let pool = AccountPool::new(&[oauth_account("a"), oauth_account("k")]);
        move_to(&pool, "k", key_pool());
        pool.evaluate(Some(BackendGroup::Claude), &params(), now());
        pool.switch_to(&id("k"), &params(), now())
            .expect("switch to a key-pool account");
        let snapshot = pool.snapshot();
        let lent = Lane::new(Some(BackendGroup::Claude), key_pool());
        assert_eq!(
            snapshot.current_in(&lent, select::RequestScope::NonFable),
            Some(&id("k"))
        );
        assert_eq!(
            snapshot.current_in(&lent, select::RequestScope::Fable),
            Some(&id("k"))
        );
        assert_eq!(
            snapshot.manual_pin_in(&lent).map(|pin| &pin.account),
            Some(&id("k"))
        );
        // The shared lane keeps its own current and carries no pin.
        assert_eq!(
            snapshot.current_for_group(BackendGroup::Claude),
            Some(&id("a"))
        );
        assert!(snapshot
            .manual_pin_for(Some(BackendGroup::Claude))
            .is_none());
    }

    // ---- pool membership (apply_pools) ----

    fn named_pools(entries: &[(&str, Option<crate::config::SchedulerMode>)]) -> PoolsConfig {
        entries
            .iter()
            .map(|(name, mode)| (name.to_string(), crate::config::PoolConfig { mode: *mode }))
            .collect()
    }

    type PoolsConfig = BTreeMap<String, crate::config::PoolConfig>;

    fn assignments(entries: &[(&str, &str)]) -> BTreeMap<String, crate::config::AccountPool> {
        entries
            .iter()
            .map(|(account, pool)| {
                (
                    account.to_string(),
                    crate::config::AccountPool {
                        pool: pool.to_string(),
                        until: None,
                        until_source: None,
                    },
                )
            })
            .collect()
    }

    fn live_keys(ids: &[&str]) -> BTreeSet<String> {
        ids.iter().map(|id| id.to_string()).collect()
    }

    fn pool_of(pool: &AccountPool, account: &str) -> PoolId {
        pool.snapshot()
            .accounts
            .iter()
            .find(|a| a.id.0 == account)
            .map(|a| a.pool.clone())
            .expect("account exists")
    }

    #[test]
    fn apply_pools_sets_members_and_falls_back_to_shared() {
        let pool = AccountPool::new(&[
            oauth_account("plain"),
            oauth_account("lent"),
            oauth_account("named"),
            oauth_account("gone-key"),
            oauth_account("gone-pool"),
            oauth_account("explicit"),
        ]);
        pool.apply_pools(
            &named_pools(&[("team", None)]),
            &assignments(&[
                ("lent", "key:k-1"),
                ("named", "team"),
                ("gone-key", "key:k-dead"),
                ("gone-pool", "deleted"),
                ("explicit", "shared"),
                ("no-such-account", "team"),
            ]),
            &live_keys(&["k-1"]),
        );
        assert_eq!(pool_of(&pool, "plain"), PoolId::shared());
        assert_eq!(pool_of(&pool, "lent"), PoolId::for_key("k-1"));
        assert_eq!(pool_of(&pool, "named"), PoolId("team".into()));
        assert_eq!(pool_of(&pool, "gone-key"), PoolId::shared());
        assert_eq!(pool_of(&pool, "gone-pool"), PoolId::shared());
        assert_eq!(pool_of(&pool, "explicit"), PoolId::shared());

        // Only the unknown NAMED pool is reported for a warning; a dead key's
        // pool is the designed lifecycle (rule 6), not a config error.
        let mut state = PoolState::from_accounts(&[oauth_account("gone-pool")]);
        let unknown = state.apply_pools(
            &BTreeMap::new(),
            &assignments(&[("gone-pool", "deleted")]),
            &BTreeSet::new(),
        );
        assert_eq!(unknown, vec![(id("gone-pool"), "deleted".to_string())]);
    }

    /// Rule 6: a revoked or removed key's dedicated members act as `shared`,
    /// and every slot of the dead lane is dropped; a suspended key is still
    /// live and keeps them.
    #[test]
    fn a_revoked_keys_members_return_to_shared_and_its_lane_slots_drop() {
        let pool = AccountPool::new(&[oauth_account("a"), oauth_account("k")]);
        let assigned = assignments(&[("k", "key:k-1")]);
        pool.apply_pools(&BTreeMap::new(), &assigned, &live_keys(&["k-1"]));
        let shared = Lane::shared(Some(BackendGroup::Claude));
        let lent = Lane::new(Some(BackendGroup::Claude), PoolId::for_key("k-1"));
        pool.evaluate_in(&shared, &params(), now(), select::RequestScope::NonFable);
        pool.evaluate_in(&lent, &params(), now(), select::RequestScope::NonFable);
        pool.evaluate_in(&lent, &params(), now(), select::RequestScope::Fable);
        pool.switch_to(&id("k"), &params(), now())
            .expect("pin the key lane");
        let snapshot = pool.snapshot();
        assert_eq!(
            snapshot.current_in(&lent, select::RequestScope::NonFable),
            Some(&id("k"))
        );
        assert!(snapshot.manual_pin_in(&lent).is_some());

        // Suspended: the key is still live, nothing moves.
        pool.apply_pools(&BTreeMap::new(), &assigned, &live_keys(&["k-1"]));
        assert_eq!(pool_of(&pool, "k"), PoolId::for_key("k-1"));
        assert_eq!(
            pool.snapshot()
                .current_in(&lent, select::RequestScope::NonFable),
            Some(&id("k"))
        );

        // Revoked: no longer live — back to shared, the key lane's current,
        // Fable current and pin are gone, the shared lane keeps its current.
        pool.apply_pools(&BTreeMap::new(), &assigned, &BTreeSet::new());
        assert_eq!(pool_of(&pool, "k"), PoolId::shared());
        let snapshot = pool.snapshot();
        assert_eq!(
            snapshot.current_in(&lent, select::RequestScope::NonFable),
            None
        );
        assert_eq!(
            snapshot.current_in(&lent, select::RequestScope::Fable),
            None
        );
        assert!(snapshot.manual_pin_in(&lent).is_none());
        assert_eq!(
            snapshot.current_in(&shared, select::RequestScope::NonFable),
            Some(&id("a"))
        );
        // The returned subscription is a shared candidate again.
        assert!(snapshot
            .accounts
            .iter()
            .any(|a| a.id == id("k") && select::in_lane(a, &shared)));
    }

    /// With routing off the legacy slot holds any group's account; dropping
    /// non-members must look at the pool only, never the group.
    #[test]
    fn apply_pools_keeps_a_legacy_slot_holding_another_group() {
        let pool = AccountPool::new(&[codex_account("cx")]);
        pool.evaluate(None, &params(), now());
        assert_eq!(pool.snapshot().legacy_current(), Some(&id("cx")));
        pool.apply_pools(&BTreeMap::new(), &BTreeMap::new(), &BTreeSet::new());
        assert_eq!(pool.snapshot().legacy_current(), Some(&id("cx")));
    }

    // ---- read surfaces (`.prd/28` W18) ----

    /// The pool label the status, the dashboard document and the TUI share:
    /// `global`, the key's name, the key id when the key is gone (or has no
    /// name), and a named pool's own name.
    #[test]
    fn pool_label_reads_global_the_key_name_or_the_pool_name() {
        let names: BTreeMap<&str, &str> = [("k-1", "Z"), ("k-blank", "")].into_iter().collect();
        let name = |id: &str| names.get(id).copied();
        assert_eq!(PoolId::shared().label(name), "global");
        assert_eq!(PoolId::for_key("k-1").label(name), "Z");
        assert_eq!(PoolId::for_key("k-gone").label(name), "k-gone");
        assert_eq!(PoolId::for_key("k-blank").label(name), "k-blank");
        assert_eq!(PoolId("lent".into()).label(name), "lent");
    }

    #[test]
    fn lane_keys_round_trip() {
        let slot = LaneSlot {
            group: BackendGroup::Codex,
            pool: PoolId::for_key("k-1a2b3c4d"),
        };
        assert_eq!(slot.key(), "codex/key:k-1a2b3c4d");
        assert_eq!(LaneSlot::from_key(&slot.key()), Some(slot));
        assert_eq!(
            LaneSlot::from_key("claude/shared"),
            Some(LaneSlot::shared(BackendGroup::Claude))
        );
        assert_eq!(LaneSlot::from_key("no-slash"), None);
    }

    /// `pool_until`'s source: `apply_pools` carries an assignment's end time
    /// onto the account, only while the account really is outside `shared`
    /// (a dead key's member is back in `shared`, with no end).
    #[test]
    fn apply_pools_carries_the_loan_end_outside_shared_only() {
        let pool = AccountPool::new(&[
            oauth_account("lent"),
            oauth_account("open"),
            oauth_account("dead"),
        ]);
        let entry = |pool: &str, until: Option<u64>| crate::config::AccountPool {
            pool: pool.to_string(),
            until,
            until_source: None,
        };
        let assigned: BTreeMap<String, crate::config::AccountPool> = [
            ("lent".to_string(), entry("key:k-1", Some(1_800_000_000))),
            ("open".to_string(), entry("key:k-1", None)),
            ("dead".to_string(), entry("key:k-dead", Some(1_800_000_000))),
        ]
        .into_iter()
        .collect();
        pool.apply_pools(&BTreeMap::new(), &assigned, &live_keys(&["k-1"]));
        let until = |name: &str| {
            pool.snapshot()
                .accounts
                .iter()
                .find(|a| a.id.0 == name)
                .and_then(|a| a.lend_until)
        };
        assert_eq!(
            until("lent"),
            Some(SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000))
        );
        assert_eq!(until("open"), None);
        assert_eq!(pool_of(&pool, "dead"), PoolId::shared());
        assert_eq!(until("dead"), None);
        // Back to global: the end goes with the assignment.
        pool.apply_pools(&BTreeMap::new(), &BTreeMap::new(), &live_keys(&["k-1"]));
        assert_eq!(until("lent"), None);
    }

    // ---- loan end (`.prd/28` rule 5, trace T3) ----

    /// Scenario 6, the refusal half: a subscription that is its key lane's
    /// current AND manually pinned there is refused the moment its loan's
    /// end time passes — by the lease fast path, a commit, the pin and a new
    /// manual switch — before any config write moves it.
    #[test]
    fn an_ended_loan_is_refused_at_once_by_lease_commit_pin_and_switch() {
        let non_fable = select::RequestScope::NonFable;
        let pool = AccountPool::new(&[oauth_account("l"), oauth_account("m")]);
        let lane = Lane::new(Some(BackendGroup::Claude), PoolId::for_key("k-1"));
        let lend_l_until = |until: Option<u64>| {
            let entry = |until| crate::config::AccountPool {
                pool: "key:k-1".into(),
                until,
                until_source: None,
            };
            let assigned: BTreeMap<String, crate::config::AccountPool> = [
                ("l".to_string(), entry(until)),
                ("m".to_string(), entry(None)),
            ]
            .into_iter()
            .collect();
            pool.apply_pools(&BTreeMap::new(), &assigned, &live_keys(&["k-1"]));
        };
        lend_l_until(None);
        pool.switch_to(&id("l"), &params(), SystemTime::now())
            .expect("pin l in its key lane");
        let lease = pool
            .lease_in(&lane, &params(), non_fable)
            .expect("l serves while lent");
        assert_eq!(lease.id, id("l"));
        drop(lease);

        // The end time passes; nothing else changes yet.
        let ended = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .expect("after the epoch")
            .as_secs()
            - 1;
        lend_l_until(Some(ended));
        let snapshot = pool.snapshot();
        assert_eq!(snapshot.current_in(&lane, non_fable), Some(&id("l")));
        assert_eq!(
            snapshot.manual_pin_in(&lane).map(|pin| &pin.account),
            Some(&id("l"))
        );

        assert!(
            pool.lease_in(&lane, &params(), non_fable).is_err(),
            "the lease fast path refuses it"
        );
        assert_eq!(
            pool.write().commit_switch_in(
                &lane,
                Some(&id("l")),
                &id("l"),
                &params(),
                SystemTime::now(),
                non_fable,
            ),
            Err(SwitchError::TargetIneligible {
                account: id("l"),
                reason: IneligibleReason::LendEnded,
            }),
            "a commit refuses it, pinned or not"
        );
        assert_eq!(
            pool.evaluate_in(&lane, &params(), SystemTime::now(), non_fable),
            Decision::Switch { to: id("m") },
            "the pin no longer holds it"
        );
        assert_eq!(
            pool.switch_to(&id("l"), &params(), SystemTime::now()),
            Err(SwitchError::TargetIneligible {
                account: id("l"),
                reason: IneligibleReason::LendEnded,
            }),
            "a manual switch refuses it"
        );
    }

    /// The tick's query: a loan whose end waits on the weekly reset is
    /// offered with its reading's reset while that reset is ahead; an
    /// expired reading, a resolved end, or `shared` offers nothing.
    #[test]
    fn a_pending_reset_loan_is_offered_only_with_a_reset_ahead() {
        let pool = AccountPool::new(&[
            oauth_account("pending"),
            oauth_account("resolved"),
            oauth_account("cold"),
        ]);
        let entry = |until: Option<u64>| crate::config::AccountPool {
            pool: "key:k-1".into(),
            until,
            until_source: Some("reset".into()),
        };
        let assigned: BTreeMap<String, crate::config::AccountPool> = [
            ("pending".to_string(), entry(None)),
            ("resolved".to_string(), entry(Some(NOW_SECS + 3_600))),
            ("cold".to_string(), entry(None)),
        ]
        .into_iter()
        .collect();
        pool.apply_pools(&BTreeMap::new(), &assigned, &live_keys(&["k-1"]));
        let resets_at = NOW_SECS + 10 * 3_600;
        for name in ["pending", "resolved"] {
            pool.record_usage(&id(name), &usage(Some(reading(0.2, resets_at))), now());
        }
        assert_eq!(
            pool.pending_reset_loans(now()),
            vec![(id("pending"), at(resets_at))]
        );
        assert!(
            pool.pending_reset_loans(at(resets_at)).is_empty(),
            "a reading whose reset has come is no reading"
        );
        // The key is gone: the account is back in `shared`, nothing pends.
        pool.apply_pools(&BTreeMap::new(), &assigned, &BTreeSet::new());
        assert!(pool.pending_reset_loans(now()).is_empty());
    }

    /// `current_by_lane` lists every lane's current, `shared` lanes included,
    /// while `current_by_group` stays the `shared` lanes only; `is_current`
    /// counts a key lane's current (the subscription is in use in its own
    /// lane).
    #[test]
    fn a_key_lanes_current_is_current_but_not_the_groups_current() {
        let pool = AccountPool::new(&[oauth_account("a"), oauth_account("k")]);
        pool.apply_pools(
            &BTreeMap::new(),
            &assignments(&[("k", "key:k-1")]),
            &live_keys(&["k-1"]),
        );
        let shared = Lane::shared(Some(BackendGroup::Claude));
        let lent = Lane::new(Some(BackendGroup::Claude), PoolId::for_key("k-1"));
        pool.evaluate_in(&shared, &params(), now(), select::RequestScope::NonFable);
        pool.evaluate_in(&lent, &params(), now(), select::RequestScope::NonFable);
        let snapshot = pool.snapshot();
        let lanes: BTreeMap<String, &AccountId> = snapshot.current_by_lane().collect();
        assert_eq!(lanes.get("claude/shared"), Some(&&id("a")));
        assert_eq!(lanes.get("claude/key:k-1"), Some(&&id("k")));
        let groups: Vec<(BackendGroup, &AccountId)> = snapshot.current_by_group().collect();
        assert_eq!(groups, vec![(BackendGroup::Claude, &id("a"))]);
        assert!(snapshot.is_current(&id("k")), "in use in its own lane");
        assert_eq!(snapshot.representative_current(), Some(&id("a")));
    }

    /// `lanes`: per group the `shared` lane, then each other pool with a
    /// member of that group; routing off = one group-less lane per pool.
    #[test]
    fn snapshot_lanes_cover_every_account_once() {
        let pool = AccountPool::new(&[
            oauth_account("a"),
            oauth_account("k"),
            codex_account("cx"),
            codex_account("cy"),
        ]);
        pool.apply_pools(
            &named_pools(&[("team", None)]),
            &assignments(&[("k", "key:k-1"), ("cy", "team")]),
            &live_keys(&["k-1"]),
        );
        let snapshot = pool.snapshot();
        let claude = Some(BackendGroup::Claude);
        let codex = Some(BackendGroup::Codex);
        assert_eq!(
            snapshot.lanes(true),
            vec![
                Lane::shared(claude),
                Lane::new(claude, PoolId::for_key("k-1")),
                Lane::shared(codex),
                Lane::new(codex, PoolId("team".into())),
            ]
        );
        assert_eq!(
            snapshot.lanes(false),
            vec![
                Lane::shared(None),
                Lane::new(None, PoolId::for_key("k-1")),
                Lane::new(None, PoolId("team".into())),
            ]
        );
        for routing in [true, false] {
            for account in &snapshot.accounts {
                let homes = snapshot
                    .lanes(routing)
                    .iter()
                    .filter(|lane| select::in_lane(account, lane))
                    .count();
                assert_eq!(homes, 1, "{} routing={routing}", account.id);
            }
        }
    }

    /// Scenario 5: two lanes of one group. Picks, leases and commits in one
    /// lane never change the other lane's current.
    #[test]
    fn scenario_5_two_lanes_never_move_each_others_current() {
        let pool = AccountPool::new(&[
            oauth_account("a"),
            oauth_account("b"),
            oauth_account("k1"),
            oauth_account("k2"),
        ]);
        pool.apply_pools(
            &BTreeMap::new(),
            &assignments(&[("k1", "key:k-1"), ("k2", "key:k-1")]),
            &live_keys(&["k-1"]),
        );
        let non_fable = select::RequestScope::NonFable;
        let shared = Lane::shared(Some(BackendGroup::Claude));
        let lent = Lane::new(Some(BackendGroup::Claude), PoolId::for_key("k-1"));
        assert_eq!(
            pool.evaluate_in(&shared, &params(), now(), non_fable),
            Decision::Switch { to: id("a") }
        );
        assert_eq!(
            pool.evaluate_in(&lent, &params(), now(), non_fable),
            Decision::Switch { to: id("k1") }
        );
        // K (key lane) and J (shared lane) alternate requests.
        for _ in 0..3 {
            let k = pool
                .lease_in(&lent, &params(), non_fable)
                .expect("K leases");
            assert_eq!(k.account_id(), &id("k1"));
            drop(k);
            assert_eq!(
                pool.evaluate_in(&lent, &params(), now(), non_fable),
                Decision::Stay
            );
            let j = pool
                .lease_in(&shared, &params(), non_fable)
                .expect("J leases");
            assert_eq!(j.account_id(), &id("a"));
            drop(j);
            assert_eq!(
                pool.evaluate_in(&shared, &params(), now(), non_fable),
                Decision::Stay
            );
        }
        // A commit into the shared lane leaves the key lane alone…
        pool.write()
            .commit_switch_in(
                &shared,
                Some(&id("a")),
                &id("b"),
                &params(),
                now(),
                non_fable,
            )
            .expect("shared commit");
        assert_eq!(
            pool.snapshot().current_in(&lent, non_fable),
            Some(&id("k1"))
        );
        // …and a commit into the key lane leaves the shared lane alone.
        pool.write()
            .commit_switch_in(
                &lent,
                Some(&id("k1")),
                &id("k2"),
                &params(),
                now(),
                non_fable,
            )
            .expect("key lane commit");
        let snapshot = pool.snapshot();
        assert_eq!(snapshot.current_in(&shared, non_fable), Some(&id("b")));
        assert_eq!(snapshot.current_in(&lent, non_fable), Some(&id("k2")));
        // A 429 park on the key lane's current re-selects inside that lane only.
        pool.record_429(&id("k2"), Some(Duration::from_secs(600)), now());
        assert_eq!(
            pool.evaluate_in(&lent, &params(), now(), non_fable),
            Decision::Switch { to: id("k1") }
        );
        assert_eq!(
            pool.evaluate_in(&shared, &params(), now(), non_fable),
            Decision::Stay
        );
        assert_eq!(
            pool.snapshot().current_in(&shared, non_fable),
            Some(&id("b"))
        );
    }

    /// Scenario 8 (scheduler part): a pool with `mode = round-robin` keeps its
    /// eligible current, while the `shared` lane under the default global mode
    /// switches to the clearly better score.
    #[test]
    fn scenario_8_round_robin_pool_keeps_its_current_while_shared_switches() {
        let pool = AccountPool::new(&[
            oauth_account("s1"),
            oauth_account("s2"),
            oauth_account("l1"),
            oauth_account("l2"),
        ]);
        pool.apply_pools(
            &named_pools(&[("lent", Some(crate::config::SchedulerMode::RoundRobin))]),
            &assignments(&[("l1", "lent"), ("l2", "lent")]),
            &BTreeSet::new(),
        );
        let lent_pool = PoolId("lent".into());
        let snapshot = pool.snapshot();
        assert_eq!(
            select::lane_mode(&snapshot, &params(), &lent_pool),
            crate::config::SchedulerMode::RoundRobin
        );
        assert_eq!(
            select::lane_mode(&snapshot, &params(), &PoolId::shared()),
            crate::config::SchedulerMode::Default
        );
        let reset = NOW_SECS + 3 * 86_400;
        for (name, used) in [("s1", 0.9), ("s2", 0.1), ("l1", 0.9), ("l2", 0.1)] {
            pool.record_usage(&id(name), &usage(Some(reading(used, reset))), now());
        }
        let non_fable = select::RequestScope::NonFable;
        let shared = Lane::shared(Some(BackendGroup::Claude));
        let lent = Lane::new(Some(BackendGroup::Claude), lent_pool);
        {
            let mut state = pool.write();
            state
                .commit_switch_in(&shared, None, &id("s1"), &params(), now(), non_fable)
                .expect("seed shared current");
            state
                .commit_switch_in(&lent, None, &id("l1"), &params(), now(), non_fable)
                .expect("seed lent current");
        }
        assert_eq!(
            pool.evaluate_in(&shared, &params(), now(), non_fable),
            Decision::Switch { to: id("s2") },
            "the default-mode shared lane moves to the better score"
        );
        assert_eq!(
            pool.evaluate_in(&lent, &params(), now(), non_fable),
            Decision::Stay,
            "the round-robin pool keeps its eligible current"
        );
        // A mode on `shared` in a hand-edited `pools` is ignored; a key
        // pool's is taken only while its key is live (rule 4, R4).
        let round_robin = Some(crate::config::SchedulerMode::RoundRobin);
        pool.apply_pools(
            &named_pools(&[
                ("shared", round_robin),
                ("key:k-1", round_robin),
                ("key:k-dead", round_robin),
            ]),
            &BTreeMap::new(),
            &live_keys(&["k-1"]),
        );
        assert_eq!(
            pool.snapshot().pool_modes,
            [(
                PoolId::for_key("k-1"),
                crate::config::SchedulerMode::RoundRobin
            )]
            .into_iter()
            .collect()
        );
    }

    /// Rule 4 (R4) for a key's own pool: `round-robin` on `key:k-1` keeps
    /// that lane's eligible current while `shared`, on the global default
    /// mode, moves to the clearly better score. Revoking the key drops the
    /// mode with the members.
    #[test]
    fn a_key_pool_with_its_own_mode_round_robins_while_shared_stays_default() {
        let pool = AccountPool::new(&[
            oauth_account("s1"),
            oauth_account("s2"),
            oauth_account("l1"),
            oauth_account("l2"),
        ]);
        let pools = named_pools(&[("key:k-1", Some(crate::config::SchedulerMode::RoundRobin))]);
        let assigned = assignments(&[("l1", "key:k-1"), ("l2", "key:k-1")]);
        pool.apply_pools(&pools, &assigned, &live_keys(&["k-1"]));
        let key_pool = PoolId::for_key("k-1");
        let snapshot = pool.snapshot();
        assert_eq!(
            select::lane_mode(&snapshot, &params(), &key_pool),
            crate::config::SchedulerMode::RoundRobin
        );
        assert_eq!(
            select::lane_mode(&snapshot, &params(), &PoolId::shared()),
            crate::config::SchedulerMode::Default
        );
        let reset = NOW_SECS + 3 * 86_400;
        for (name, used) in [("s1", 0.9), ("s2", 0.1), ("l1", 0.9), ("l2", 0.1)] {
            pool.record_usage(&id(name), &usage(Some(reading(used, reset))), now());
        }
        let non_fable = select::RequestScope::NonFable;
        let shared = Lane::shared(Some(BackendGroup::Claude));
        let key = Lane::new(Some(BackendGroup::Claude), key_pool.clone());
        {
            let mut state = pool.write();
            state
                .commit_switch_in(&shared, None, &id("s1"), &params(), now(), non_fable)
                .expect("seed shared current");
            state
                .commit_switch_in(&key, None, &id("l1"), &params(), now(), non_fable)
                .expect("seed key current");
        }
        assert_eq!(
            pool.evaluate_in(&shared, &params(), now(), non_fable),
            Decision::Switch { to: id("s2") },
            "shared follows the global default mode"
        );
        assert_eq!(
            pool.evaluate_in(&key, &params(), now(), non_fable),
            Decision::Stay,
            "the round-robin key pool keeps its eligible current"
        );

        pool.apply_pools(&pools, &assigned, &BTreeSet::new());
        assert!(pool.snapshot().pool_modes.is_empty(), "revoked: no mode");
    }

    /// Lane membership at the commit (`.prd/28` trace T1 3c): a switch
    /// decided in `shared` whose target is moved to another key's pool before
    /// the commit is refused, and a manual pin on the target does not waive it.
    #[test]
    fn a_commit_refuses_a_target_that_left_the_lane_between_pick_and_commit() {
        let pool = AccountPool::new(&[oauth_account("a"), oauth_account("b")]);
        let reset = NOW_SECS + 86_400;
        pool.record_usage(&id("a"), &usage(Some(reading(0.1, reset))), now());
        pool.record_usage(&id("b"), &usage(Some(reading(0.9, reset))), now());
        let non_fable = select::RequestScope::NonFable;
        let shared = Lane::shared(Some(BackendGroup::Claude));
        let mut state = pool.write();
        let snapshot = state.snapshot();
        assert_eq!(
            select::pick_in(&snapshot, &params(), &shared, now(), non_fable),
            Decision::Switch { to: id("a") }
        );
        state.apply_pools(
            &BTreeMap::new(),
            &assignments(&[("a", "key:k-j")]),
            &live_keys(&["k-j"]),
        );
        let commit = |state: &mut PoolState| {
            state.commit_switch_in(&shared, None, &id("a"), &params(), now(), non_fable)
        };
        let refused = Err(SwitchError::TargetIneligible {
            account: id("a"),
            reason: IneligibleReason::NotInLane,
        });
        assert_eq!(commit(&mut state), refused, "a is in key:k-j now");
        assert_eq!(state.current.get(&shared.slot()), None);
        state.manual_pin.insert(
            shared.slot(),
            ManualPin {
                account: id("a"),
                until: now() + MANUAL_PIN_DURATION,
            },
        );
        assert_eq!(commit(&mut state), refused, "a pin does not waive it");
        assert_eq!(state.current.get(&shared.slot()), None);
    }

    /// Lane membership at the lease (`.prd/28` trace T1 3c): a slot whose
    /// current is no longer a member of the lane is not leased. `apply_pools`
    /// drops such slots under the lock, so the stale slot is built directly.
    #[test]
    fn the_lease_fast_path_refuses_a_current_outside_the_lane() {
        let pool = AccountPool::new(&[oauth_account("a"), oauth_account("b")]);
        pool.apply_pools(
            &BTreeMap::new(),
            &assignments(&[("a", "key:k-j")]),
            &live_keys(&["k-j"]),
        );
        let non_fable = select::RequestScope::NonFable;
        let shared = Lane::shared(Some(BackendGroup::Claude));
        pool.write().current.insert(shared.slot(), id("a"));
        assert!(
            pool.lease_in(&shared, &params(), non_fable).is_err(),
            "a left shared"
        );
        let key = Lane::new(Some(BackendGroup::Claude), PoolId::for_key("k-j"));
        pool.write().current.insert(key.slot(), id("b"));
        assert!(
            pool.lease_in(&key, &params(), non_fable).is_err(),
            "b was never in key:k-j"
        );
        // The walk's fallback, a selection pass, picks among the members.
        assert_eq!(
            pool.evaluate_in(&shared, &params(), SystemTime::now(), non_fable),
            Decision::Switch { to: id("b") }
        );
        let lease = pool.lease_in(&shared, &params(), non_fable).expect("b");
        assert_eq!(lease.account_id(), &id("b"));
    }
}
