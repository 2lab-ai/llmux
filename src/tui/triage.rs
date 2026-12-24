//! glance-triage: the render-only triage layer over already-in-memory state.
//!
//! Three pure pieces, all consumed by `ui.rs`:
//!
//! 1. [`health_verdict`] — the always-present header verdict: an
//!    `[OK]/[WARN]/[FAIL]` tag plus ONE named dominant condition and a `+N`
//!    overflow marker, computed from a rolling 5-minute window
//!    ([`HealthCounts`]), poller staleness, and account states. Dominance:
//!    poller-stale / auth-broken, then 429·5xx storm, then exhausted, then
//!    healthy.
//! 2. [`display_order`] — the accounts table in backend-group blocks (Claude,
//!    Codex, Grok, OpenRouter, Gemini), ordered within a block by [`AccountSort`]:
//!    account name in natural order ([`natural_key`], the default) or the
//!    scheduler's own next-pick order. in-flight
//!    is deliberately NOT a sort key anywhere (it toggles per request and
//!    would destroy the row-position memory a glance table exists for).
//! 3. [`collapse_completed`] — folds runs of at least [`FOLD_MIN`] CONSECUTIVE
//!    completed-2xx entries with an identical (method, path, account, group,
//!    model) key into one counted row. Non-2xx, in-flight, notes and control
//!    events never fold; non-consecutive entries are never grouped (that would
//!    reorder history).
//!
//! No persistence, no config surface: thresholds are the named constants below.

use std::collections::HashMap;
use std::time::{Duration, SystemTime};

use crate::routing::BackendGroup;
use crate::scheduler::select::{self, IneligibleReason, SelectParams};
use crate::scheduler::{AccountSnapshot, Lane, PoolSnapshot};

use super::activity::{Completed, CompletedBody};
use super::view::DashboardView;

/// A storm needs a SUSTAINED count in the 5m window — a single 429 is normal
/// backoff and must never flip the verdict (MUST-FIX 3).
pub(crate) const STORM_MIN_EVENTS: u64 = 10;
/// Generic error storm: at least this many errors AND at least half of the
/// window's requests failing.
pub(crate) const ERROR_STORM_MIN: u64 = 10;
/// An oauth poller whose last success is older than this is stale — the proxy
/// is flying blind on that account's quota.
pub(crate) const POLLER_STALE_AFTER: Duration = Duration::from_secs(300);
/// Or: this many consecutive poll failures, whichever trips first.
pub(crate) const POLLER_FAILS_MIN: u32 = 3;
/// Fold runs only from this length: 1–2 repeats read fine as-is.
pub(crate) const FOLD_MIN: usize = 3;

// ---------------------------------------------------------------------------
// Header verdict
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VerdictLevel {
    Ok,
    Warn,
    Fail,
}

/// One named condition, worst-first. `account` carries the RAW id — the render
/// site masks it (`email_anonymous`) exactly like every other surface.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Condition {
    pub level: VerdictLevel,
    /// Condition name + numbers, without the account id ("429 STORM ×186/5m").
    pub text: String,
    /// Raw account id to append (masked at render), when account-scoped.
    pub account: Option<String>,
}

/// The header verdict: the single worst live condition plus how many more are
/// active. `conditions` is the full dominance-ordered list (first = headline).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Verdict {
    pub conditions: Vec<Condition>,
}

impl Verdict {
    pub(crate) fn level(&self) -> VerdictLevel {
        self.conditions
            .first()
            .map_or(VerdictLevel::Ok, |c| c.level)
    }

    pub(crate) fn headline(&self) -> Option<&Condition> {
        self.conditions.first()
    }

    /// Additional active conditions beyond the headline (the `+N` marker).
    pub(crate) fn more(&self) -> usize {
        self.conditions.len().saturating_sub(1)
    }
}

/// The gate every account's own lane selects it with, by index into
/// `snapshot.accounts`: what the scheduler decides for a non-Fable request.
/// The table, the compact list, the fold, the detail pane and the account
/// modal all read this one list, so they cannot disagree about an account.
///
/// Both degraded modes belong to a LANE (provider group + pool), never to the
/// whole frame. With every Claude account parked by a 429 burst and one Codex
/// account free, a pool-wide flag reads "not degraded" and shows accounts as
/// cooling down that the Claude lane is in fact serving from. With routing off
/// the scheduler has one group-less lane per pool, and so does this list.
pub(crate) fn account_gates(
    view: &DashboardView,
    now: SystemTime,
) -> Vec<Option<IneligibleReason>> {
    let (snapshot, params) = (&view.snapshot, &view.select_params);
    let mut degraded: HashMap<Lane, (bool, bool)> = HashMap::new();
    snapshot
        .accounts
        .iter()
        .map(|account| {
            let (headers_only, heuristic) = *degraded
                .entry(account_lane(view, account))
                .or_insert_with_key(|lane| lane_degraded(snapshot, params, lane, now));
            select::gate_scoped(
                account,
                params,
                now,
                headers_only,
                heuristic,
                select::RequestScope::NonFable,
            )
        })
        .collect()
}

/// The lane that selects `account`: [`PoolSnapshot::lanes`], for one account.
/// A daemon too old to send its config facts (it names no default group) has
/// routing on, the default.
pub(crate) fn account_lane(view: &DashboardView, account: &AccountSnapshot) -> Lane {
    let facts = &view.config_facts;
    let grouped = facts.routing_enabled || facts.routing_default_group.is_empty();
    Lane::new(grouped.then_some(account.group), account.pool.clone())
}

/// `(headers-only, heuristic-degraded)` of one lane.
pub(crate) fn lane_degraded(
    snapshot: &PoolSnapshot,
    params: &SelectParams,
    lane: &Lane,
    now: SystemTime,
) -> (bool, bool) {
    (
        select::headers_only_mode_in(snapshot, params, lane, now),
        select::heuristic_degraded_mode_in(snapshot, params, lane, now),
    )
}

/// Compute the dominance-ordered condition list for one frame. Pure: reads
/// only the view + `now`, so a deterministic clock tests every threshold.
pub(crate) fn health_verdict(view: &DashboardView, now: SystemTime) -> Verdict {
    let mut conditions: Vec<Condition> = Vec::new();
    let snapshot = &view.snapshot;
    let params = &view.select_params;
    let headers_only = select::headers_only_mode(snapshot, params, None, now);

    // 1. Auth broken / poller stale — the proxy is BLIND, worse than a storm.
    //    Auth comes first and names its cause: a benched login also fails
    //    every usage poll, and on 2026-11-13 the header read "POLLER STALE
    //    ai30" for four dead logins — the symptom, not the fix. A benched
    //    account's poll staleness is therefore never its own condition.
    let broken: Vec<&AccountSnapshot> = snapshot.accounts.iter().filter(|a| !a.healthy).collect();
    if let Some(first) = broken.first() {
        conditions.push(Condition {
            level: VerdictLevel::Fail,
            text: auth_broken_text(&broken),
            account: Some(first.id.0.clone()),
        });
    }
    let mut stale_poll: Option<(String, Duration)> = None;
    for account in snapshot.accounts.iter().filter(|a| a.healthy) {
        if let Some(health) = view.poll_health(&account.id.0) {
            let aged = health
                .last_ok
                .and_then(|ok| now.duration_since(ok).ok())
                .filter(|&age| age > POLLER_STALE_AFTER);
            if health.consecutive_failures >= POLLER_FAILS_MIN || aged.is_some() {
                let age = aged.unwrap_or_default();
                // Keep the WORST (oldest) stale account as the representative.
                if stale_poll.as_ref().is_none_or(|(_, worst)| age > *worst) {
                    stale_poll = Some((account.id.0.clone(), age));
                }
            }
        }
    }
    if let Some((account, age)) = stale_poll {
        let since = if age > Duration::ZERO {
            format!(" last ok {}", select::compact_duration(age))
        } else {
            String::new()
        };
        conditions.push(Condition {
            level: VerdictLevel::Fail,
            text: format!("POLLER STALE{since}"),
            account: Some(account),
        });
    }

    // 2. Storms over the rolling 5m window (dedicated per-second buckets,
    //    never the capacity-bounded ring — MUST-FIX 3). An old daemon sends
    //    no health telemetry (`None`): storm detection is UNAVAILABLE then,
    //    not "0 errors" — the header renders the err surface as `—`.
    if let Some(health) = view.health {
        if health.s429 >= STORM_MIN_EVENTS {
            conditions.push(Condition {
                level: VerdictLevel::Fail,
                text: format!("429 STORM ×{}/5m", health.s429),
                account: None,
            });
        } else if health.s5xx >= STORM_MIN_EVENTS {
            conditions.push(Condition {
                level: VerdictLevel::Fail,
                text: format!("5xx STORM ×{}/5m", health.s5xx),
                account: None,
            });
        } else if health.errors >= ERROR_STORM_MIN && health.errors * 2 >= health.requests {
            conditions.push(Condition {
                level: VerdictLevel::Fail,
                text: format!("ERROR STORM ×{}/5m", health.errors),
                account: None,
            });
        }
    }

    // 3. Exhausted / quota-critical accounts (worst utilization first).
    let mut exhausted: Vec<(&AccountSnapshot, &'static str, f64)> = snapshot
        .accounts
        .iter()
        .filter_map(|account| {
            let gate = select::eligibility(account, params, now, headers_only);
            let window = match gate {
                Some(IneligibleReason::SevenDayOverThreshold) => {
                    ("7d", account.seven_day.as_ref().map(|w| w.utilization))
                }
                Some(IneligibleReason::FableWeeklyExhausted) => ("fable", None),
                _ => return None,
            };
            Some((account, window.0, window.1.unwrap_or(1.0)))
        })
        .collect();
    exhausted.sort_by(|a, b| b.2.total_cmp(&a.2));
    if let Some(&(account, window, util)) = exhausted.first() {
        let extra = exhausted.len() - 1;
        let suffix = if extra > 0 {
            format!(" +{extra}")
        } else {
            String::new()
        };
        conditions.push(Condition {
            level: VerdictLevel::Warn,
            text: format!("QUOTA CRITICAL {window} {:.0}%{suffix}", util * 100.0),
            account: Some(account.id.0.clone()),
        });
    }

    // 3b. Logins that end soon: a refresh cannot extend a sign-in, so the
    //     operator re-signs these before they die (soonest first).
    let expiring: Vec<(&AccountSnapshot, Duration)> = snapshot
        .accounts
        .iter()
        .filter_map(|a| select::login_expiring(a, now).map(|left| (a, left)))
        .collect();
    if let Some(&(first, left)) = expiring.iter().min_by_key(|(_, left)| *left) {
        conditions.push(Condition {
            level: VerdictLevel::Warn,
            text: format!(
                "LOGIN EXPIRING ×{} in {}",
                expiring.len(),
                select::compact_duration(left)
            ),
            account: Some(first.id.0.clone()),
        });
    }

    // 4. No health telemetry (attach to an old daemon): the verdict CANNOT
    //    say healthy — absence of data is never evidence of health. Lowest
    //    dominance: any real condition above still headlines, but a
    //    condition-free old daemon renders [WARN], not a false [OK].
    if view.health.is_none() {
        conditions.push(Condition {
            level: VerdictLevel::Warn,
            text: "ERR TELEMETRY UNAVAILABLE (old daemon)".to_string(),
            account: None,
        });
    }

    Verdict { conditions }
}

/// "AUTH BROKEN: login expired ×4 · re-login": the first benched account's
/// classified cause, how many share it, how many carry another cause, and
/// "re-login" when signing in again fixes every one of them. When the first
/// account's cause is unknown (an older daemon) the text stays the plain
/// "AUTH BROKEN" / "AUTH BROKEN +N" — no guessed cause.
fn auth_broken_text(broken: &[&AccountSnapshot]) -> String {
    let mut causes = broken.iter().map(|a| a.auth_failure.map(|f| f.cause));
    let Some(Some(cause)) = causes.clone().next() else {
        return match broken.len().saturating_sub(1) {
            0 => "AUTH BROKEN".to_string(),
            extra => format!("AUTH BROKEN +{extra}"),
        };
    };
    let same = causes.clone().filter(|c| *c == Some(cause)).count();
    let mut text = format!("AUTH BROKEN: {} ×{same}", cause.label());
    let other = broken.len() - same;
    if other > 0 {
        text.push_str(&format!(" +{other} other"));
    }
    if causes.all(|c| c.is_some_and(crate::auth_cause::AuthCause::needs_relogin)) {
        text.push_str(" · re-login");
    }
    text
}

// ---------------------------------------------------------------------------
// Accounts display order
// ---------------------------------------------------------------------------

/// Urgency tier of one account row: lower = more urgent. It no longer drives
/// render order (that is [`display_order`]'s group blocks + [`AccountSort`]);
/// its only consumer is [`urgent`], the leading `!` marker. in-flight is NOT a
/// key anywhere here (MUST-FIX 4 — row jitter would destroy position memory).
fn tier(account: &AccountSnapshot, gate: Option<IneligibleReason>) -> u8 {
    match gate {
        Some(IneligibleReason::SevenDayOverThreshold | IneligibleReason::FableWeeklyExhausted) => 0,
        Some(IneligibleReason::AuthUnhealthy) => 1,
        // Cooling down still has KNOWN usage — it sorts with the usage tier.
        Some(IneligibleReason::CoolingDown | IneligibleReason::FableCoolingDown) => 2,
        None if account.seven_day.is_some() => 2,
        // Eligible but no weekly sample yet: "ready" — below the known rows.
        None => 3,
        // Save mode and an ended loan hold like a pause: an operator
        // decision, not a fault. (The gate never says `NotInLane`; it sorts
        // with them for completeness.)
        Some(
            IneligibleReason::Paused
            | IneligibleReason::Saved
            | IneligibleReason::LendEnded
            | IneligibleReason::NotInLane,
        ) => 4,
        // cold / unknown last — distinctly BELOW paused so a stale account
        // can't shadow an operator decision. (#33 keeps the label distinct.)
        Some(IneligibleReason::UsageStale) => 5,
    }
}

/// Whether the row deserves the leading `!` urgency marker (tiers 0–1).
pub(crate) fn urgent(account: &AccountSnapshot, gate: Option<IneligibleReason>) -> bool {
    tier(account, gate) <= 1
}

/// Within-group order of the accounts table. The group blocks themselves are
/// fixed in BOTH modes; this only picks the key used inside a block. Session
/// local (`o` toggles it), never persisted to config.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum AccountSort {
    /// Account name ascending, case-insensitive and NATURAL ([`natural_key`]:
    /// digit runs compare as numbers, so `ai` < `ai1` < `ai2` < `ai10`), with
    /// the lowercased name and then the config index as the stable tiebreak.
    /// The default: a name order never moves under live usage.
    #[default]
    Name,
    /// The scheduler's literal next-pick order, per lane of the group
    /// ([`select::lanes_selection_order`]).
    Next,
}

impl AccountSort {
    /// Short label for the pane title / status line.
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Name => "name",
            Self::Next => "next",
        }
    }

    pub(crate) fn toggle(self) -> Self {
        match self {
            Self::Name => Self::Next,
            Self::Next => Self::Name,
        }
    }
}

/// One comparable piece of a [`natural_key`]: a separator character, a whole
/// run of digits taken as the number it spells, or a letter.
///
/// The declaration order IS the rule — the derived `Ord` orders variants by
/// declaration, so at one position `Sep` < `Num` < `Alpha`:
///
/// - a separator beats a number, which is the owner's picture of the fix
///   (Z 2026-09-18): the number is a right-aligned padded slot and the name
///   whose slot is EMPTY comes first, so `ai@…` < `ai1@…`;
/// - a number beats a letter, which is Finder / `sort -V` order, so
///   `dev1@…` < `devteam@…` and `codex:2@…` < `codex:backup@…`.
///
/// ```text
/// ai[    ]@example.com
/// ai[   1]@example.com
/// ai[  10]@example.com
/// ```
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum NatChunk {
    /// One non-alphanumeric character (`@`, `.`, `:`, `-`, `_`, `+` …) — the
    /// boundary an empty number slot falls on.
    Sep(char),
    /// A digit run read as a number. Saturating: a run too long for `u128`
    /// keeps the ceiling instead of panicking (ids are operator input).
    Num(u128),
    /// One lowercased alphanumeric non-digit character.
    Alpha(char),
}

/// The human ("natural") sort key for an account name: lowercased, with every
/// digit run compared as a NUMBER rather than character by character, so a
/// block reads `ai`, `ai1`, `ai2`, … `ai10` instead of `ai10, ai1, ai2, ai`.
///
/// Per-character (rather than per-word) chunks are what makes the comparison
/// land on the divergence itself, where [`NatChunk`]'s three kinds decide:
/// separator < number < letter. Hence `ai@x` < `ai1@x` (empty slot
/// first) and `dev1@x` < `devteam@x` / `codex:2@x` < `codex:backup@x`
/// (a number is not a letter, and does not sort as one).
///
/// Digit runs that spell the same number (`ai01` vs `ai1`) tie here; callers
/// break the tie with the lowercased name and then the config index.
pub(crate) fn natural_key(name: &str) -> Vec<NatChunk> {
    let mut key = Vec::with_capacity(name.len());
    let mut chars = name.chars().peekable();
    while let Some(c) = chars.next() {
        let Some(digit) = c.to_digit(10) else {
            key.push(if c.is_alphanumeric() {
                NatChunk::Alpha(c.to_ascii_lowercase())
            } else {
                NatChunk::Sep(c)
            });
            continue;
        };
        let mut value = u128::from(digit);
        while let Some(next) = chars.peek().and_then(|c| c.to_digit(10)) {
            value = value.saturating_mul(10).saturating_add(u128::from(next));
            chars.next();
        }
        key.push(NatChunk::Num(value));
    }
    key
}

/// THE display order: indices into `snapshot.accounts` in backend-group blocks
/// ([`BackendGroup::ALL`] — Claude, Codex, Grok, OpenRouter, Gemini) as the primary
/// key in both modes, ordered within each block by `sort`. The old
/// intervention order is retired (it reshuffled rows as usage moved); the `!`
/// urgency marker ([`urgent`]) carries the "act on this" signal instead.
///
/// Next-pick order is per lane (`.prd/28` scenario 8): within a group, the
/// `shared` lane's block, then one block per other pool with a member of the
/// group, each the selector's own order for that lane in that lane's mode
/// ([`select::lanes_selection_order`]). Every account is in exactly one lane,
/// so every row appears once in both sorts.
pub(crate) fn display_order(
    snapshot: &PoolSnapshot,
    params: &SelectParams,
    sort: AccountSort,
    now: SystemTime,
) -> Vec<usize> {
    match sort {
        AccountSort::Name => {
            let mut order: Vec<usize> = Vec::with_capacity(snapshot.accounts.len());
            for &group in BackendGroup::ALL {
                let mut block: Vec<usize> = (0..snapshot.accounts.len())
                    .filter(|&idx| snapshot.accounts[idx].group == group)
                    .collect();
                block.sort_by_key(|&idx| {
                    let id = &snapshot.accounts[idx].id.0;
                    (natural_key(id), id.to_ascii_lowercase(), idx)
                });
                order.extend(block);
            }
            order
        }
        // Delegated to the selector itself, so the table can never disagree
        // with what the daemon would serve for each lane. Group blocks come
        // first as in the name sort: lanes are enumerated per group.
        AccountSort::Next => select::lanes_selection_order(snapshot, params, true, now),
    }
}

// ---------------------------------------------------------------------------
// Activity run folding
// ---------------------------------------------------------------------------

/// One renderable activity row after folding: either a single entry or a run
/// of ≥[`FOLD_MIN`] consecutive same-key completed-2xx entries. Indices point
/// into the newest-first `completed` slice; a run's `start` is its NEWEST
/// entry. The run's stable CLICK identity is its OLDEST member — the newest
/// end grows with fresh traffic, the oldest survives until the ring drops it,
/// so an expanded run stays expanded across refreshes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ActivityRow {
    Single(usize),
    Run { start: usize, len: usize },
}

/// The fold identity — (method, path, account, group, model): consecutive
/// completed entries with 2xx status and this exact key collapse into one
/// counted row.
type FoldKey<'a> = (
    crate::tui::Endpoint,
    &'a str,
    &'a str,
    Option<&'a str>,
    Option<&'a str>,
    Option<&'a str>,
);

/// `None` = never foldable. Only `count` probes group (Z 2026-07-15 "그루핑
/// count빼고 하지마"): count_tokens is the one traffic class Claude Code fires
/// in walls; every other kind — user turns, security passes, upstream errors —
/// renders 1:1 so nothing meaningful hides inside a fold. Notes, non-2xx and
/// keyless entries stay unfoldable as before.
fn fold_key(entry: &Completed) -> Option<FoldKey<'_>> {
    match &entry.body {
        CompletedBody::Request {
            endpoint,
            method,
            path,
            account,
            status,
            group,
            model,
            kind,
            ..
        } if (200..300).contains(status) && kind.as_deref() == Some("count") => Some((
            *endpoint,
            method.as_str(),
            path.as_str(),
            account.as_deref(),
            group.as_deref(),
            model.as_deref(),
        )),
        _ => None,
    }
}

/// Whether a folded run is the one the operator expanded, and the key a
/// click should toggle. The expansion key is matched against EVERY member —
/// not just the oldest — so a long-lived run at the FULL ring's tail (whose
/// oldest member is evicted on each append) stays expanded until the clicked
/// member itself ages out of the ring. Returns the toggle key: the matched
/// member's key while expanded (so the next click collapses), else the
/// oldest member's key (the stable expand target).
pub(crate) fn run_toggle_key(
    run: &[Completed],
    expanded: Option<&super::activity::ActivityKey>,
) -> (bool, Option<super::activity::ActivityKey>) {
    if let Some(expanded) = expanded {
        for entry in run {
            if entry.activity_key().as_ref() == Some(expanded) {
                return (true, Some(expanded.clone()));
            }
        }
    }
    (false, run.last().and_then(|entry| entry.activity_key()))
}

/// Fold the newest-first completed list into render rows. Order-preserving:
/// only CONSECUTIVE entries group, so history is never rearranged.
pub(crate) fn collapse_completed(completed: &[Completed]) -> Vec<ActivityRow> {
    let mut rows: Vec<ActivityRow> = Vec::with_capacity(completed.len());
    let mut i = 0;
    while i < completed.len() {
        let Some(key) = fold_key(&completed[i]) else {
            rows.push(ActivityRow::Single(i));
            i += 1;
            continue;
        };
        let mut len = 1;
        while i + len < completed.len() && fold_key(&completed[i + len]) == Some(key) {
            len += 1;
        }
        if len >= FOLD_MIN {
            rows.push(ActivityRow::Run { start: i, len });
        } else {
            for offset in 0..len {
                rows.push(ActivityRow::Single(i + offset));
            }
        }
        i += len;
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AccountLimits;
    use crate::routing::BackendGroup;
    use crate::scheduler::window::{QuotaWindow, WindowSource};
    use crate::scheduler::AccountId;
    use crate::tui::activity::HealthCounts;
    use std::collections::BTreeMap;
    use std::time::UNIX_EPOCH;

    fn now() -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(1_000_000)
    }

    fn window(utilization: f64) -> QuotaWindow {
        QuotaWindow {
            utilization,
            resets_at: now() + Duration::from_secs(3600),
            fetched_at: now(),
            source: WindowSource::Headers,
        }
    }

    fn account(id: &str) -> AccountSnapshot {
        AccountSnapshot {
            id: AccountId(id.to_string()),
            healthy: true,
            auth_failure_status: None,
            auth_failure: None,
            login_expires_at_ms: None,
            credential_kind: "oauth",
            group: BackendGroup::Claude,
            pool: crate::scheduler::PoolId::shared(),
            lend_until: None,
            seven_day: Some(window(0.10)),
            scoped_limits: Vec::new(),
            scoped_cooldowns: Vec::new(),
            cooldown_until: None,
            cooldown_source: None,
            in_flight: 0,
            token_expires_at_ms: None,
            last_refresh_ms: None,
            paused: false,
            limits: AccountLimits::default(),
        }
    }

    fn pool(accounts: Vec<AccountSnapshot>) -> PoolSnapshot {
        PoolSnapshot {
            accounts,
            current: BTreeMap::new(),
            fable_current: BTreeMap::new(),
            manual_pin: Default::default(),
            pool_modes: Default::default(),
        }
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

    fn ordered_ids(snapshot: &PoolSnapshot, sort: AccountSort) -> Vec<String> {
        display_order(snapshot, &params(), sort, now())
            .into_iter()
            .map(|i| snapshot.accounts[i].id.0.clone())
            .collect()
    }

    /// An account in an explicit backend group (the credential kind the group
    /// is derived from, so the eligibility gates behave like production).
    fn grouped(id: &str, group: BackendGroup) -> AccountSnapshot {
        let mut a = account(id);
        a.credential_kind = match group {
            BackendGroup::Claude => "oauth",
            BackendGroup::Codex => "codex",
            BackendGroup::Grok => "grok",
            BackendGroup::OpenRouter => "openrouter",
            BackendGroup::Gemini => "gemini",
        };
        a.group = group;
        a
    }

    // ---- natural name key ----

    #[test]
    fn natural_key_orders_like_a_human() {
        let mut names = vec![
            "ai10", "ai1", "ai", "ai2", "ai01", "AI3", "dev1", "dev", "icedac", "info", "notify",
        ];
        names.sort_by_key(|name| (natural_key(name), name.to_ascii_lowercase()));
        assert_eq!(
            names,
            vec![
                "ai", "ai01", "ai1", "ai2", "AI3", "ai10", "dev", "dev1", "icedac", "info",
                "notify",
            ],
            "empty slot first, digit runs numeric, spelling as the tiebreak"
        );

        // At a divergence: separator < number < letter. The empty number slot
        // still sorts first (the owner's TO-BE), but a number now beats a
        // letter — Finder / `sort -V` order, so `devteam` no longer jumps
        // ahead of `dev1`.
        let mut ids = vec![
            "devteam@x",
            "ai2@x",
            "codex:backup@x",
            "ai@x",
            "dev1@x",
            "codex:2@x",
            "ai10@x",
            "ai1@x",
        ];
        ids.sort_by_key(|id| (natural_key(id), id.to_ascii_lowercase()));
        assert_eq!(
            ids,
            vec![
                "ai@x",
                "ai1@x",
                "ai2@x",
                "ai10@x",
                "codex:2@x",
                "codex:backup@x",
                "dev1@x",
                "devteam@x",
            ],
            "separator (the empty number slot) < number < letter"
        );

        // A digit run far past u128 saturates instead of panicking.
        let huge = format!("a{}", "9".repeat(60));
        assert_eq!(
            natural_key(&huge),
            vec![NatChunk::Alpha('a'), NatChunk::Num(u128::MAX)]
        );
    }

    // ---- display order ----

    #[test]
    fn display_order_groups_claude_codex_grok_openrouter_gemini() {
        // Registration order deliberately interleaves the groups.
        let snapshot = pool(vec![
            grouped("gm-1", BackendGroup::Gemini),
            grouped("or-1", BackendGroup::OpenRouter),
            grouped("cx-1", BackendGroup::Codex),
            grouped("cl-1", BackendGroup::Claude),
            grouped("gk-1", BackendGroup::Grok),
            grouped("cx-2", BackendGroup::Codex),
            grouped("cl-2", BackendGroup::Claude),
        ]);
        // The group blocks are the PRIMARY key in BOTH modes.
        for sort in [AccountSort::Name, AccountSort::Next] {
            let ids = ordered_ids(&snapshot, sort);
            let groups: Vec<BackendGroup> = display_order(&snapshot, &params(), sort, now())
                .into_iter()
                .map(|i| snapshot.accounts[i].group)
                .collect();
            assert_eq!(
                groups,
                vec![
                    BackendGroup::Claude,
                    BackendGroup::Claude,
                    BackendGroup::Codex,
                    BackendGroup::Codex,
                    BackendGroup::Grok,
                    BackendGroup::OpenRouter,
                    BackendGroup::Gemini,
                ],
                "{sort:?} blocks: {ids:?}"
            );
            assert_eq!(ids.len(), snapshot.accounts.len(), "{sort:?} drops no row");
        }
    }

    #[test]
    fn display_order_by_name_sorts_within_group() {
        // Case-insensitive ascending within a group; equal names keep config
        // order (stable), and in-flight/usage never move a row.
        let mut busy = grouped("Alpha", BackendGroup::Claude);
        busy.in_flight = 7;
        busy.seven_day = Some(window(0.80));
        let snapshot = pool(vec![
            grouped("zeta", BackendGroup::Claude),
            grouped("Beta", BackendGroup::Claude),
            busy,
            grouped("beta", BackendGroup::Claude),
            grouped("cx", BackendGroup::Codex),
        ]);
        assert_eq!(
            ordered_ids(&snapshot, AccountSort::Name),
            vec!["Alpha", "Beta", "beta", "zeta", "cx"],
            "case-insensitive, config index as the stable tiebreak"
        );
    }

    #[test]
    fn display_order_by_name_is_natural_for_numbered_accounts() {
        // Z 2026-09-18: "ai, ai1, ai2 ... ai10 이거 정렬하면 실제 무낵이랑
        // 정렬이 병신이잖아" — the plain lexicographic key read ai10, ai1, ai;
        // the number slot has to compare as a NUMBER.
        let snapshot = pool(vec![
            grouped("ai10@example.com", BackendGroup::Claude),
            grouped("ai2@example.com", BackendGroup::Claude),
            grouped("ai@example.com", BackendGroup::Claude),
            grouped("ai1@example.com", BackendGroup::Claude),
            grouped("devteam@example.com", BackendGroup::Claude),
            grouped("dev1@example.com", BackendGroup::Claude),
            grouped("icedac@gmail.com", BackendGroup::Claude),
            grouped("notify@example.com", BackendGroup::Claude),
        ]);
        assert_eq!(
            ordered_ids(&snapshot, AccountSort::Name),
            vec![
                "ai@example.com",
                "ai1@example.com",
                "ai2@example.com",
                "ai10@example.com",
                "dev1@example.com",
                "devteam@example.com",
                "icedac@gmail.com",
                "notify@example.com",
            ],
            "digit runs compare numerically; empty slot first, number before letter"
        );
    }

    #[test]
    fn display_order_by_next_follows_group_selection_order() {
        // Within the Claude block: the group's current first even though its
        // name sorts last, then the eligible account, then the exhausted one.
        // The current is only the head while the SELECTOR keeps it (the order
        // is `pick`'s decision, not "current first"): at 5% it beats the cold
        // ready account by less than SWITCH_MARGIN, so pick stays on it.
        let mut current = grouped("z-current", BackendGroup::Claude);
        current.seven_day = Some(window(0.05));
        let ready = grouped("a-ready", BackendGroup::Claude);
        let mut exhausted = grouped("m-exhausted", BackendGroup::Claude);
        exhausted.seven_day = Some(window(0.995));
        let mut snapshot = pool(vec![
            ready,
            exhausted,
            current,
            grouped("cx", BackendGroup::Codex),
        ]);
        snapshot.current.insert(
            crate::scheduler::LaneSlot::shared(BackendGroup::Claude),
            AccountId("z-current".into()),
        );
        assert_eq!(
            ordered_ids(&snapshot, AccountSort::Next),
            vec!["z-current", "a-ready", "m-exhausted", "cx"],
            "current → eligible → ineligible, and the codex block stays last"
        );
        // Name mode is unaffected by who is current.
        assert_eq!(
            ordered_ids(&snapshot, AccountSort::Name),
            vec!["a-ready", "m-exhausted", "z-current", "cx"]
        );
    }

    #[test]
    fn ties_are_stable_by_config_index() {
        let snapshot = pool(vec![account("same"), account("same")]);
        assert_eq!(
            display_order(&snapshot, &params(), AccountSort::Name, now()),
            vec![0, 1]
        );
    }

    #[test]
    fn cold_unknown_still_earns_no_urgency_marker() {
        // cold = an oauth account whose usage sample went STALE (UsageStale
        // gate). It is NOT urgent (tiers 0–1 only), unlike an exhausted or
        // auth-broken account — the marker survived the order change.
        let mut cold = account("cold");
        cold.seven_day = Some(QuotaWindow {
            utilization: 0.10,
            resets_at: now() + Duration::from_secs(3600),
            fetched_at: now() - Duration::from_secs(700), // > usage_max_age 600
            source: WindowSource::UsagePoll,
        });
        let mut exhausted = account("exhausted");
        exhausted.seven_day = Some(window(0.995));
        let mut broken = account("broken");
        broken.healthy = false;
        let mut paused = account("paused");
        paused.paused = true;
        for (acct, want) in [
            (&cold, false),
            (&exhausted, true),
            (&broken, true),
            (&paused, false),
        ] {
            let gate = select::eligibility(acct, &params(), now(), false);
            assert_eq!(urgent(acct, gate), want, "{}", acct.id.0);
        }
    }

    // ---- verdict ----

    #[test]
    fn old_daemon_without_health_never_claims_a_storm_verdict() {
        // `None` health = no telemetry (old daemon): storm detection is
        // unavailable, and account/poller conditions still work.
        let mut exhausted = account("exhausted");
        exhausted.seven_day = Some(window(0.995));
        let verdict = health_verdict(&view_without_health(pool(vec![exhausted])), now());
        assert_eq!(verdict.level(), VerdictLevel::Warn);
        assert!(verdict
            .headline()
            .expect("condition")
            .text
            .contains("QUOTA CRITICAL"));
    }

    fn view_with(snapshot: PoolSnapshot, health: HealthCounts) -> DashboardView {
        DashboardView {
            session_labels: Default::default(),
            grok: Default::default(),
            daily_usage: Vec::new(),
            calendar_day: None,
            daily_perf: Vec::new(),
            config_facts: Default::default(),
            usage_stats: Vec::new(),
            usage_controls: Default::default(),
            plans: Default::default(),
            pool_labels: Default::default(),
            named_pools: Vec::new(),
            auth_history: Default::default(),
            version: "llmux test".into(),
            pid: 1,
            uptime: Duration::from_secs(1),
            port: 3456,
            upstream: None,
            config_path: None,
            select_params: params(),
            refresh_ahead: Duration::from_secs(0),
            evaluate_tick: Duration::from_secs(60),
            snapshot,
            last_switch: None,
            poll_health: std::collections::HashMap::new(),
            session_totals: std::collections::HashMap::new(),
            global_totals: Default::default(),
            rpm_5m: 0.0,
            in_flight: Vec::new(),
            completed: Vec::new(),
            logs: Vec::new(),
            model_usage: Vec::new(),
            client_usage: Vec::new(),
            client_keys: Vec::new(),
            windowed: Vec::new(),
            codex: Default::default(),
            email_anonymous: false,
            tui_effects: true,
            tui_theme: None,
            gradient: crate::tui::ui::GradientCfg::default(),
            show_fable_weekly: false,
            domain_abbrev: BTreeMap::new(),
            quota_display: Default::default(),
            data_quality: Default::default(),
            events: Vec::new(),
            health: Some(health),
        }
    }

    fn view_without_health(snapshot: PoolSnapshot) -> DashboardView {
        let mut view = view_with(snapshot, HealthCounts::default());
        view.health = None;
        view
    }

    #[test]
    fn healthy_is_quiet_and_single_429_never_storms() {
        let health = HealthCounts {
            requests: 40,
            errors: 1,
            s429: 1,
            ..Default::default()
        };
        let verdict = health_verdict(&view_with(pool(vec![account("a")]), health), now());
        assert_eq!(verdict.level(), VerdictLevel::Ok);
        assert!(verdict.conditions.is_empty());
    }

    #[test]
    fn sustained_429s_trip_the_storm_threshold() {
        let health = HealthCounts {
            requests: 40,
            errors: STORM_MIN_EVENTS,
            s429: STORM_MIN_EVENTS,
            ..Default::default()
        };
        let verdict = health_verdict(&view_with(pool(vec![account("a")]), health), now());
        assert_eq!(verdict.level(), VerdictLevel::Fail);
        let head = verdict.headline().expect("condition");
        assert!(head.text.contains("429 STORM"), "got {}", head.text);
    }

    #[test]
    fn auth_broken_dominates_a_storm() {
        let mut broken = account("broken");
        broken.healthy = false;
        let health = HealthCounts {
            requests: 100,
            errors: 50,
            s429: 50,
            ..Default::default()
        };
        let verdict = health_verdict(&view_with(pool(vec![broken]), health), now());
        let head = verdict.headline().expect("condition");
        assert!(head.text.contains("AUTH BROKEN"), "got {}", head.text);
        assert_eq!(verdict.more(), 1, "storm stays visible as +1");
    }

    /// 2026-11-13: four logins expired and the header headlined "POLLER
    /// STALE" on one of them. The auth condition now leads, names the cause
    /// and the fix, and a benched account's failing poll is not a second
    /// condition.
    #[test]
    fn auth_broken_names_the_cause_and_hides_its_poll_symptom() {
        use crate::auth_cause::{AuthCause, AuthFailure};
        let dead = |name: &str, cause: AuthCause| {
            let mut a = account(name);
            a.healthy = false;
            a.auth_failure_status = Some(400);
            a.auth_failure = Some(AuthFailure { cause, at_ms: 1 });
            a
        };
        let mut view = view_with(
            pool(vec![
                dead("ai30", AuthCause::LoginExpired),
                dead("ai41", AuthCause::LoginExpired),
                account("ok"),
            ]),
            HealthCounts {
                requests: 10,
                ..Default::default()
            },
        );
        view.poll_health.insert(
            "ai30".to_string(),
            crate::tui::PollHealth {
                last_ok: Some(now() - Duration::from_secs(3 * 86_400)),
                consecutive_failures: 250,
                next_at: now(),
            },
        );
        let verdict = health_verdict(&view, now());
        let head = verdict.headline().expect("condition");
        assert_eq!(head.text, "AUTH BROKEN: login expired ×2 · re-login");
        assert_eq!(head.account.as_deref(), Some("ai30"));
        assert!(
            verdict
                .conditions
                .iter()
                .all(|c| !c.text.contains("POLLER STALE")),
            "a dead login's failing poll is a symptom: {:?}",
            verdict.conditions
        );

        // A HEALTHY account's stale poll is still its own condition — and the
        // auth cause keeps the headline over it.
        view.poll_health.insert(
            "ok".to_string(),
            crate::tui::PollHealth {
                last_ok: Some(now() - Duration::from_secs(3_600)),
                consecutive_failures: 4,
                next_at: now(),
            },
        );
        let verdict = health_verdict(&view, now());
        assert_eq!(
            verdict.headline().expect("condition").text,
            "AUTH BROKEN: login expired ×2 · re-login"
        );
        let stale: Vec<&Condition> = verdict
            .conditions
            .iter()
            .filter(|c| c.text.starts_with("POLLER STALE"))
            .collect();
        assert_eq!(stale.len(), 1, "{:?}", verdict.conditions);
        assert_eq!(stale[0].account.as_deref(), Some("ok"));

        let mixed = [
            &dead("a", AuthCause::LoginExpired),
            &dead("b", AuthCause::ClientRejected),
        ];
        assert_eq!(
            auth_broken_text(&mixed),
            "AUTH BROKEN: login expired ×1 +1 other"
        );
        let mut unknown = account("u");
        unknown.healthy = false;
        assert_eq!(auth_broken_text(&[&unknown]), "AUTH BROKEN");
        assert_eq!(auth_broken_text(&[&unknown, &unknown]), "AUTH BROKEN +1");
    }

    /// A healthy login ending within the window is a WARN naming the
    /// soonest account; a benched one is left to the auth condition.
    #[test]
    fn login_expiring_is_a_warning_with_the_soonest_account() {
        let ms = |t: SystemTime| t.duration_since(UNIX_EPOCH).unwrap().as_millis() as u64;
        let mut soon = account("soon");
        soon.login_expires_at_ms = Some(ms(now() + Duration::from_secs(36 * 3_600)));
        let mut later = account("later");
        later.login_expires_at_ms = Some(ms(now() + Duration::from_secs(4 * 86_400)));
        let mut far = account("far");
        far.login_expires_at_ms = Some(ms(now() + Duration::from_secs(20 * 86_400)));
        let verdict = health_verdict(
            &view_with(
                pool(vec![later, far, soon]),
                HealthCounts {
                    requests: 10,
                    ..Default::default()
                },
            ),
            now(),
        );
        assert_eq!(verdict.level(), VerdictLevel::Warn);
        let head = verdict.headline().expect("condition");
        assert_eq!(head.text, "LOGIN EXPIRING ×2 in 1d12h");
        assert_eq!(head.account.as_deref(), Some("soon"));
    }

    #[test]
    fn exhausted_account_is_a_warning_not_a_failure() {
        let mut exhausted = account("exhausted");
        exhausted.seven_day = Some(window(0.995));
        let verdict = health_verdict(
            &view_with(pool(vec![exhausted]), HealthCounts::default()),
            now(),
        );
        assert_eq!(verdict.level(), VerdictLevel::Warn);
        let head = verdict.headline().expect("condition");
        assert!(head.text.contains("QUOTA CRITICAL"), "got {}", head.text);
        assert_eq!(head.account.as_deref(), Some("exhausted"));
    }

    #[test]
    fn old_daemon_with_no_conditions_never_says_healthy() {
        // No account/poller condition AND no telemetry: the dangerous case —
        // the verdict must be a named WARN, not a false [OK] healthy.
        let verdict = health_verdict(&view_without_health(pool(vec![account("a")])), now());
        assert_eq!(verdict.level(), VerdictLevel::Warn);
        assert!(verdict
            .headline()
            .expect("condition")
            .text
            .contains("TELEMETRY UNAVAILABLE"));
    }

    // ---- activity folding ----

    fn request_kind(status: u16, path: &str, at_secs: u64, kind: Option<&str>) -> Completed {
        Completed {
            at: UNIX_EPOCH + Duration::from_secs(at_secs),
            body: CompletedBody::Request {
                id: 1,
                method: "POST".into(),
                path: path.into(),
                endpoint: crate::tui::Endpoint::Anthropic,
                account: Some("a@x".into()),
                status,
                duration: Duration::from_secs(1),
                tokens: None,
                group: Some("claude".into()),
                model: Some("opus".into()),
                context_model: None,
                codex_context_window: None,
                codex_session_id: None,
                effort: None,
                fast: Some(false),
                ttfb_ms: None,
                ttft_ms: None,
                gen_ms: None,
                aborted: false,
                user_id: None,
                kind: kind.map(str::to_string),
                excerpt: None,
                tenant: None,
                client_name: None,
                price: None,
                sub_usage: Vec::new(),
                price_class: crate::pricing::PriceClass::STANDARD,
            },
        }
    }

    /// A foldable `count` probe — the only kind that groups (Z 2026-07-15).
    fn request(status: u16, path: &str, at_secs: u64) -> Completed {
        request_kind(status, path, at_secs, Some("count"))
    }

    fn note(at_secs: u64) -> Completed {
        Completed {
            at: UNIX_EPOCH + Duration::from_secs(at_secs),
            body: CompletedBody::Note {
                text: "switch a → b".into(),
                error: false,
            },
        }
    }

    #[test]
    fn consecutive_2xx_runs_fold_from_fold_min() {
        let entries = vec![
            request(200, "/v1/messages", 30),
            request(200, "/v1/messages", 20),
            request(200, "/v1/messages", 10),
        ];
        assert_eq!(
            collapse_completed(&entries),
            vec![ActivityRow::Run { start: 0, len: 3 }]
        );
    }

    #[test]
    fn only_count_kind_folds(/* Z 2026-07-15 "그루핑 count빼고 하지마" */) {
        // Identical consecutive 2xx entries that are NOT count probes (user
        // turns, security passes, untagged rows) render 1:1 — never folded.
        for kind in [Some("user"), Some("security"), None] {
            let entries = vec![
                request_kind(200, "/v1/messages", 30, kind),
                request_kind(200, "/v1/messages", 20, kind),
                request_kind(200, "/v1/messages", 10, kind),
            ];
            assert_eq!(
                collapse_completed(&entries),
                vec![
                    ActivityRow::Single(0),
                    ActivityRow::Single(1),
                    ActivityRow::Single(2),
                ],
                "kind {kind:?} must not fold"
            );
        }
    }

    #[test]
    fn short_runs_stay_single() {
        let entries = vec![
            request(200, "/v1/messages", 20),
            request(200, "/v1/messages", 10),
        ];
        assert_eq!(
            collapse_completed(&entries),
            vec![ActivityRow::Single(0), ActivityRow::Single(1)]
        );
    }

    #[test]
    fn non_2xx_and_notes_never_fold_and_break_runs() {
        let entries = vec![
            request(200, "/v1/messages", 60),
            request(200, "/v1/messages", 50),
            request(429, "/v1/messages", 40),
            request(429, "/v1/messages", 35),
            request(429, "/v1/messages", 33),
            request(200, "/v1/messages", 30),
            note(25),
            request(200, "/v1/messages", 20),
            request(200, "/v1/messages", 15),
            request(200, "/v1/messages", 10),
        ];
        let rows = collapse_completed(&entries);
        // 2×200 stay single; 3×429 stay single (errors NEVER fold); one 200
        // then a note then a foldable 3-run.
        assert_eq!(
            rows,
            vec![
                ActivityRow::Single(0),
                ActivityRow::Single(1),
                ActivityRow::Single(2),
                ActivityRow::Single(3),
                ActivityRow::Single(4),
                ActivityRow::Single(5),
                ActivityRow::Single(6),
                ActivityRow::Run { start: 7, len: 3 },
            ]
        );
    }

    #[test]
    fn run_expansion_survives_oldest_member_eviction() {
        // A full ring evicts its overall-oldest entry on every append. The
        // expansion must match ANY member, so the run the operator expanded
        // stays open when its (previous) oldest member is evicted — and the
        // toggle key echoes the matched member so the next click collapses.
        let run = vec![
            request(200, "/v1/messages", 40),
            request(200, "/v1/messages", 30),
            request(200, "/v1/messages", 20),
        ];
        let clicked = run[1].activity_key().expect("key");
        let (expanded, toggle) = run_toggle_key(&run, Some(&clicked));
        assert!(expanded);
        assert_eq!(toggle.as_ref(), Some(&clicked));
        // Once the clicked member itself ages out, the run collapses
        // gracefully and re-arms on the new oldest member.
        let evicted = vec![run[0].clone(), run[1].clone()];
        let old_oldest = request(200, "/v1/messages", 10)
            .activity_key()
            .expect("key");
        let (expanded, toggle) = run_toggle_key(&evicted, Some(&old_oldest));
        assert!(!expanded);
        assert_eq!(toggle, evicted[1].activity_key());
    }

    #[test]
    fn key_change_breaks_a_run() {
        let entries = vec![
            request(200, "/v1/messages", 40),
            request(200, "/v1/messages", 30),
            request(200, "/other", 20),
            request(200, "/v1/messages", 10),
        ];
        let rows = collapse_completed(&entries);
        assert!(rows.iter().all(|r| matches!(r, ActivityRow::Single(_))));
    }

    #[test]
    fn count_runs_never_mix_endpoint_origins() {
        let mut entries = vec![
            request(200, "/same", 30),
            request(200, "/same", 20),
            request(200, "/same", 10),
        ];
        if let CompletedBody::Request { endpoint, .. } = &mut entries[1].body {
            *endpoint = crate::tui::Endpoint::OpenAi;
        }
        assert_eq!(
            collapse_completed(&entries),
            vec![
                ActivityRow::Single(0),
                ActivityRow::Single(1),
                ActivityRow::Single(2)
            ]
        );
        // A Google-origin row never folds into its Anthropic neighbours either.
        if let CompletedBody::Request { endpoint, .. } = &mut entries[1].body {
            *endpoint = crate::tui::Endpoint::Google;
        }
        assert_eq!(
            collapse_completed(&entries),
            vec![
                ActivityRow::Single(0),
                ActivityRow::Single(1),
                ActivityRow::Single(2)
            ]
        );
    }
}
