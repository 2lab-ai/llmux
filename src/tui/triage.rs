//! What the dashboard makes of the state it is given: pure functions, no
//! drawing.
//!
//! 1. [`health_verdict`]: what is wrong now, worst first, in words, for the
//!    status line. From the last five minutes of requests ([`super::activity::HealthCounts`]),
//!    the accounts' logins and how old the quota readings are.
//! 2. [`display_order`]: the accounts in provider blocks (Claude, Codex,
//!    Grok, OpenRouter, Gemini), within a block by [`AccountSort`]: name in
//!    natural order ([`natural_key`], the default) or the order the scheduler
//!    would pick them. Requests in flight are never a sort key: rows would
//!    jump under the reader.

use std::collections::HashMap;
use std::time::{Duration, SystemTime};

use crate::routing::BackendGroup;
use crate::scheduler::select::{self, IneligibleReason, SelectParams};
use crate::scheduler::{AccountSnapshot, Lane, PoolSnapshot};

use super::view::DashboardView;

/// A storm needs a SUSTAINED count in the 5m window — a single 429 is normal
/// backoff and must never flip the verdict (MUST-FIX 3).
pub(crate) const STORM_MIN_EVENTS: u64 = 10;

/// Generic error storm: at least this many errors AND at least half of the
/// window's requests failing.
pub(crate) const ERROR_STORM_MIN: u64 = 5;

/// An account whose quota should have been read this long ago is not being
/// read.
pub(crate) const POLLER_STALE_AFTER: Duration = Duration::from_secs(300);

/// Or: this many consecutive poll failures, whichever trips first.
pub(crate) const POLLER_FAILS_MIN: u32 = 3;

// ---------------------------------------------------------------------------
// Header verdict
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VerdictLevel {
    Warn,
    Fail,
}

/// One named condition, worst-first. `account` carries the RAW id — the render
/// site masks it (`email_anonymous`) exactly like every other surface.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Condition {
    pub level: VerdictLevel,
    /// In words, without the account.
    pub text: String,
    /// Raw account id to append (masked at render), when account-scoped.
    pub account: Option<String>,
}

/// The gate every account's own lane selects it with, by index into
/// `snapshot.accounts`: what the scheduler decides for a non-Fable request.
/// Every screen reads this one list, so they cannot disagree about an account.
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

/// What is wrong, worst first, in words. An account the operator paused is
/// never on the list: that it does not serve, or that its login ended, is
/// known and wanted. What the quota leads to is the caller's to add
/// ([`super::screens::home::status`]).
pub(crate) fn health_verdict(view: &DashboardView, now: SystemTime) -> Vec<Condition> {
    let mut conditions: Vec<Condition> = Vec::new();
    let mut found = |level, text: String, account: Option<&AccountSnapshot>| {
        conditions.push(Condition {
            level,
            text,
            account: account.map(|a| a.id.0.clone()),
        });
    };
    if let Some(h) = view.health {
        if h.s429 >= STORM_MIN_EVENTS {
            found(
                VerdictLevel::Fail,
                format!("{} requests refused for a limit in 5 minutes", h.s429),
                None,
            );
        } else if h.s5xx >= STORM_MIN_EVENTS
            || (h.errors >= ERROR_STORM_MIN && h.errors * 2 >= h.requests)
        {
            // Many server errors are news whatever their share. Whose fault
            // it is, is not said: a 502 is also what a client gets when this
            // computer could not reach the provider.
            let text = format!(
                "{} of {} requests failed in 5 minutes",
                h.errors, h.requests
            );
            found(VerdictLevel::Fail, text, None);
        }
    }
    let in_use = || view.snapshot.accounts.iter().filter(|a| !a.paused);

    // A login that does not work also fails every reading of its quota: the
    // cause is named, not that symptom.
    let broken: Vec<&AccountSnapshot> = in_use().filter(|a| !a.healthy).collect();
    if let Some(first) = broken.first() {
        let cause = first
            .auth_failure
            .map_or("login does not work", |f| f.cause.label());
        let text = match broken.len() {
            1 => format!("Sign in again, {cause}"),
            n => format!("{n} accounts need a new sign-in, first"),
        };
        found(VerdictLevel::Fail, text, Some(first));
    }
    let unread = in_use()
        .filter(|a| a.healthy)
        .filter_map(|a| {
            let health = view.poll_health(&a.id.0)?;
            let age = health
                .last_ok
                .and_then(|ok| now.duration_since(ok).ok())
                .unwrap_or_default();
            // Overdue, not merely old: how often it is read is a setting.
            let overdue = now
                .duration_since(health.next_at)
                .is_ok_and(|late| late > POLLER_STALE_AFTER);
            let stale = overdue || health.consecutive_failures >= POLLER_FAILS_MIN;
            stale.then_some((a, age))
        })
        .max_by_key(|(_, age)| *age);
    if let Some((account, age)) = unread {
        let since = if age.is_zero() {
            String::new()
        } else {
            format!(" for {}", super::screens::pace::span(age))
        };
        let text = format!("Quota not read{since}");
        found(VerdictLevel::Warn, text, Some(account));
    }
    let ending = in_use()
        .filter_map(|a| select::login_expiring(a, now).map(|left| (a, left)))
        .min_by_key(|(_, left)| *left);
    if let Some((account, left)) = ending {
        let text = format!("A login ends in {}", super::screens::pace::span(left));
        found(VerdictLevel::Warn, text, Some(account));
    }
    if view.history_loading {
        let text = "Still reading old requests, the sums are too low".to_string();
        found(VerdictLevel::Warn, text, None);
    }
    // No telemetry is no evidence of health.
    if view.health.is_none() {
        let text = "This daemon is older than the dashboard: run `llmux restart`".to_string();
        found(VerdictLevel::Warn, text, None);
    }
    conditions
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

    fn view_with(snapshot: PoolSnapshot, health: HealthCounts) -> DashboardView {
        let mut view = crate::tui::ui::tests_support::view();
        view.select_params = params();
        view.snapshot = snapshot;
        view.health = Some(health);
        view
    }

    fn found(view: &DashboardView) -> Vec<(VerdictLevel, String)> {
        health_verdict(view, now())
            .into_iter()
            .map(|c| (c.level, c.text))
            .collect()
    }

    fn signed_out(id: &str) -> AccountSnapshot {
        let mut account = account(id);
        account.healthy = false;
        account
    }

    #[test]
    fn a_failure_now_and_then_is_no_news_and_a_storm_is() {
        let counts = |requests, errors, s429| HealthCounts {
            requests,
            errors,
            s429,
            ..Default::default()
        };
        let quiet = view_with(pool(vec![account("a")]), counts(40, 1, 1));
        assert_eq!(found(&quiet), vec![]);
        let refused = view_with(pool(vec![account("a")]), counts(100, 12, 12));
        assert_eq!(
            found(&refused),
            vec![(
                VerdictLevel::Fail,
                "12 requests refused for a limit in 5 minutes".into()
            )]
        );
        let failing = view_with(pool(vec![account("a")]), counts(20, 10, 0));
        assert_eq!(
            found(&failing)[0].1,
            "10 of 20 requests failed in 5 minutes"
        );
        let unreached = HealthCounts {
            s5xx: 36,
            ..counts(500, 36, 0)
        };
        let unreached = view_with(pool(vec![account("a")]), unreached);
        assert_eq!(
            found(&unreached)[0].1,
            "36 of 500 requests failed in 5 minutes"
        );
    }

    /// After a start the day's cost is a few cents until the old requests are
    /// read: the header says so, or it looks like the truth.
    #[test]
    fn sums_that_are_too_low_are_said_to_be() {
        let mut view = view_with(pool(vec![account("a")]), HealthCounts::default());
        assert_eq!(found(&view), vec![]);
        view.history_loading = true;
        assert_eq!(
            found(&view),
            vec![(
                VerdictLevel::Warn,
                "Still reading old requests, the sums are too low".into()
            )]
        );
    }

    /// Four dead logins the owner had paused filled the header for days.
    #[test]
    fn a_dead_login_is_news_unless_its_account_is_paused() {
        let mut paused = signed_out("paused");
        paused.paused = true;
        let mut view = view_with(pool(vec![account("a"), paused]), HealthCounts::default());
        assert_eq!(found(&view), vec![]);
        view.snapshot.accounts.push(signed_out("b"));
        // Its readings fail as well: the symptom is not a second finding.
        view.poll_health.insert(
            "b".into(),
            crate::tui::PollHealth {
                last_ok: None,
                consecutive_failures: 9,
                next_at: now(),
            },
        );
        assert_eq!(
            found(&view),
            vec![(
                VerdictLevel::Fail,
                "Sign in again, login does not work".into()
            )]
        );
        view.snapshot.accounts.push(signed_out("c"));
        assert_eq!(found(&view)[0].1, "2 accounts need a new sign-in, first");
    }

    /// Read every five minutes, a reading is five minutes old right before
    /// the next one: that is no trouble. Overdue or failing is.
    #[test]
    fn a_reading_that_is_due_is_not_late() {
        let mut view = view_with(pool(vec![account("a")]), HealthCounts::default());
        let mut read = |age: u64, next_in: i64, failures| {
            let next = now().checked_add(Duration::from_secs(next_in.max(0) as u64));
            view.poll_health.insert(
                "a".into(),
                crate::tui::PollHealth {
                    last_ok: Some(now() - Duration::from_secs(age)),
                    consecutive_failures: failures,
                    next_at: match next_in {
                        0.. => next.expect("time"),
                        late => now() - Duration::from_secs(late.unsigned_abs()),
                    },
                },
            );
            found(&view)
        };
        assert_eq!(read(330, 1, 0), vec![]);
        let late = vec![(VerdictLevel::Warn, "Quota not read for 16m".to_string())];
        assert_eq!(read(960, -660, 0), late);
        assert_eq!(read(960, 600, 3), late);
    }

    #[test]
    fn a_login_about_to_end_names_the_soonest() {
        let ends_in = |id: &str, hours: u64| {
            let mut a = account(id);
            let at = now() + Duration::from_secs(hours * 3_600);
            a.login_expires_at_ms = at
                .duration_since(UNIX_EPOCH)
                .ok()
                .map(|d| d.as_millis() as u64);
            a
        };
        let view = view_with(
            pool(vec![ends_in("later", 40), ends_in("soon", 20)]),
            HealthCounts::default(),
        );
        let verdict = health_verdict(&view, now());
        assert_eq!(verdict.len(), 1);
        assert_eq!(verdict[0].text, "A login ends in 20h");
        assert_eq!(verdict[0].account.as_deref(), Some("soon"));
    }

    #[test]
    fn a_daemon_without_telemetry_is_never_called_healthy() {
        let mut view = view_with(pool(vec![account("a")]), HealthCounts::default());
        view.health = None;
        assert!(found(&view)[0].1.contains("older than the dashboard"));
    }
}
