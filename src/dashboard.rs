//! Dashboard state + document: the single source of truth behind both the
//! in-process TUI and the remote attach mode (`llmux dashboard`).
//!
//! - [`DashboardHub`] — server-owned fold of the activity-event stream and
//!   the tracing bridge: activity ring, per-account totals, last switch,
//!   poller health, log console. Lives in `proxy::server::AppState`; one
//!   fold task ([`fold`]) consumes the event/log channels into it.
//! - [`DashboardDoc`] — the serializable superset of `/llmux/status`
//!   served at `GET /llmux/dashboard`. The local TUI builds the SAME
//!   document in-process every frame and the remote client parses it from JSON,
//!   so both render paths share one contract (`tui::view` converts it into
//!   the view-model the draw code consumes).

use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::logging::LogLine;
use crate::proxy::server::{AppState, UsageTotals, EVALUATE_TICK};
use crate::scheduler::select::{self, SelectParams};
use crate::scheduler::{AccountSnapshot, CooldownSource, PoolSnapshot};
use crate::tui::activity::{
    normalize_model, ActivityLog, ClientUsage, Completed, CompletedBody, InFlight, ModelUsage,
    StatsWindow, Totals, UsageCoverage, WindowedRow,
};
use crate::tui::logs::LogConsole;
use crate::tui::{ActivityEvent, PollHealth, TokenCounts};

/// Completed-activity entries served in the document. Matches the hub ring
/// ([`crate::tui::activity::LOG_CAPACITY`]) so the attach client can scroll
/// the FULL retained history (the activity panel is scrollable now), not just
/// a glance window. At a 1 Hz poll this is ~200 small JSON objects — cheap.
pub const ACTIVITY_TAIL: usize = 200;
/// Tracing lines served in the document.
pub const LOG_TAIL: usize = 100;
/// Trailing window for the requests-per-minute figure.
pub const RPM_WINDOW: Duration = Duration::from_secs(5 * 60);

// ---------------------------------------------------------------------------
// Hub: server-owned observability state
// ---------------------------------------------------------------------------

/// The last committed account switch, kept apart from the activity ring,
/// which forgets.
#[derive(Debug, Clone)]
pub(crate) struct LastSwitch {
    pub from: Option<String>,
    pub to: String,
    pub reason: Option<String>,
    pub at: SystemTime,
}

/// Server-side fold of activity events + tracing lines. All mutations are
/// sync and short (std Mutex, never held across an await) — same locking
/// discipline as the scheduler pool.
pub struct DashboardHub {
    inner: Mutex<HubState>,
    pub account_history: crate::account_history::AccountHistory,
    pricing_overrides: HashMap<String, crate::pricing::ModelPrice>,
}

struct HubState {
    log: ActivityLog,
    last_switch: Option<LastSwitch>,
    poll_health: HashMap<String, PollHealth>,
    poll_generations: HashMap<String, u64>,
    console: LogConsole,
    /// Where finished requests are appended (req-persist A/C). `None` until the
    /// daemon arms persistence in [`DashboardHub::load_from_state_dir`]; left
    /// `None` in unit tests (which build the hub via `default()` and never call
    /// `serve`), so folding events through the hub never touches the real state
    /// dir during tests.
    persist_path: Option<std::path::PathBuf>,
    /// Durable keys-usage store (`docs/keys-history/spec.md` K). `None` until
    /// `serve` arms it ([`DashboardHub::arm_usage_store`]) — same test-isolation
    /// rule as `persist_path`: a hub built with `default()` opens no database,
    /// so unit tests can never touch the user's real `usage.sqlite3`.
    usage_store: Option<std::sync::Arc<crate::key_usage::KeyUsageStore>>,
    /// The requests of before this start are not all counted yet.
    history_loading: bool,
    /// Each tenant's most recent served request, by tenant id — the
    /// `last_served` of `GET /llmux/me` (`.prd/28` trace T4 3d). Live folds
    /// only: hydrated history never passes [`DashboardHub::apply_classified`],
    /// so this holds nothing from before the daemon started. One entry per
    /// tenant the auth gate resolved (issued keys, `local`, `legacy`).
    last_served: HashMap<String, LastServed>,
}

/// A tenant's most recent request that a subscription served (status below
/// 400) — [`DashboardHub::last_served`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LastServed {
    pub at: SystemTime,
    /// Backend group (`claude` / `codex` / …), when the request knew it.
    pub group: Option<String>,
    /// The pool of the lane the request was leased from.
    pub pool: String,
    /// The account that served it. Never shown to a non-admin key as is.
    pub account: String,
}

impl Default for DashboardHub {
    fn default() -> Self {
        // Pure construction — NO filesystem IO. Tests build the hub via
        // `default()` and must start from an empty log; the persisted-log
        // replay is an explicit, daemon-only step ([`Self::load_from_state_dir`])
        // run once at serve startup, never on construction.
        Self {
            inner: Mutex::new(HubState {
                log: ActivityLog::new(crate::tui::activity::LOG_CAPACITY),
                last_switch: None,
                poll_health: HashMap::new(),
                poll_generations: HashMap::new(),
                console: LogConsole::new(crate::tui::logs::LOG_CONSOLE_CAPACITY),
                persist_path: None,
                usage_store: None,
                history_loading: false,
                last_served: HashMap::new(),
            }),
            account_history: crate::account_history::AccountHistory::default(),
            pricing_overrides: HashMap::new(),
        }
    }
}

impl DashboardHub {
    pub(crate) fn with_pricing_overrides(
        prices: &HashMap<String, crate::pricing::ModelPrice>,
    ) -> Self {
        Self {
            pricing_overrides: prices.clone(),
            ..Self::default()
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HubState> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Arm persistence at `path` (req-persist A/C): record the append target so
    /// subsequent `apply_event`s persist finished requests. Deliberately does
    /// NOT read the file — resuming the persisted history is a separate,
    /// post-readiness step ([`Self::hydrate_persisted`]), so a large log can
    /// never delay the listener coming up.
    ///
    /// Returns the file's CURRENT byte length (0 when missing/`None`): the
    /// hydration cut. Everything before it is pre-boot history to replay;
    /// everything after it is live appends from this process — reading only up
    /// to the cut is what prevents double-counting a request that finished
    /// while history was still loading.
    ///
    /// `path` is `state.activity_log_path`: the state-dir `activity.jsonl` for a
    /// real daemon, a tempdir for e2e, `None` to disable. Called once from
    /// `serve` — never from `Default`, so unit tests that build the hub via
    /// `default()` and fold events stay isolated (their `persist_path` is
    /// `None`).
    pub fn arm_persistence(&self, path: Option<std::path::PathBuf>) -> u64 {
        let cut = path
            .as_deref()
            .and_then(|p| std::fs::metadata(p).ok())
            .map(|m| m.len())
            .unwrap_or(0);
        let mut state = self.lock();
        state.persist_path = path;
        state.history_loading = cut > 0;
        cut
    }

    /// Resume the persisted activity history (req-persist A/C), background
    /// edition: replay the first `up_to` bytes of `path` (the cut returned by
    /// [`Self::arm_persistence`]) into a FRESH log OFF the hub lock, then merge
    /// it BEHIND whatever live traffic has already folded
    /// ([`ActivityLog::merge_history_behind`] — live rows stay in front, sums
    /// commute, windowed buckets land in their original hours, live in-flight
    /// rows are never touched).
    ///
    /// Blocking (file IO + parse) — call from `spawn_blocking`. The hub lock is
    /// held only for the in-memory merge. Degrades gracefully: a missing file
    /// or `up_to == 0` is a silent no-op (first boot); a read error starts with
    /// empty history and leaves a warning + an error note in the activity log,
    /// never a crash.
    pub fn hydrate_persisted(&self, path: Option<&std::path::Path>, up_to: u64) {
        let Some(path) = path else {
            return;
        };
        if up_to == 0 {
            return; // nothing persisted before this boot
        }
        let mut history = ActivityLog::new(crate::tui::activity::LOG_CAPACITY);
        let loaded = history.load_persisted_prefix(path, up_to, &self.pricing_overrides);
        let now = SystemTime::now();
        let mut state = self.lock();
        state.history_loading = false;
        match loaded {
            Ok(()) => {
                let merged = state.log.merge_history_behind(history);
                if merged > 0 {
                    state.log.push_note(
                        format!("history loaded: {merged} persisted requests resumed"),
                        false,
                        now,
                    );
                }
            }
            Err(err) => {
                tracing::warn!(path = %path.display(), error = %err, "activity history load failed");
                state.log.push_note(
                    format!("history load failed ({err}) — starting with empty history"),
                    true,
                    now,
                );
            }
        }
    }

    /// Arm the durable keys-usage store (`docs/keys-history/spec.md` K): every
    /// subsequent finished request is ALSO queued into SQLite, which is what
    /// makes the keys panel windowed, filterable and restart-proof.
    ///
    /// Called once from `serve` — never from `Default` — so unit tests that
    /// build the hub via `default()` and fold events stay isolated (their
    /// store is `None` and no database file is ever opened).
    pub fn arm_usage_store(&self, store: Option<std::sync::Arc<crate::key_usage::KeyUsageStore>>) {
        self.lock().usage_store = store;
    }

    /// The armed keys-usage store, if any. `None` means "no durable metering
    /// on this daemon" — the surface must say so, never render zeros.
    pub fn usage_store(&self) -> Option<std::sync::Arc<crate::key_usage::KeyUsageStore>> {
        self.lock().usage_store.clone()
    }

    /// The most recent request of tenant `tenant` that a subscription served
    /// since the daemon started (`GET /llmux/me` `last_served`); `None`
    /// when there is none.
    pub fn last_served(&self, tenant: &str) -> Option<LastServed> {
        self.lock().last_served.get(tenant).cloned()
    }

    pub fn reset_poll_health(&self, account: &str, generation: u64, now: SystemTime) {
        let mut state = self.lock();
        if state
            .poll_generations
            .get(account)
            .is_some_and(|old| *old >= generation)
        {
            return;
        }
        state
            .poll_generations
            .insert(account.to_string(), generation);
        state.poll_health.insert(
            account.to_string(),
            PollHealth {
                last_ok: None,
                consecutive_failures: 0,
                next_at: now,
            },
        );
    }

    /// Fold one proxy/scheduler event: last-switch + poller-health pane
    /// state, then the activity log itself.
    #[cfg(test)]
    pub fn apply_event(&self, mut event: ActivityEvent, now: SystemTime) {
        let quote = self.quote(&mut event, now);
        self.apply_classified(event, now, quote);
    }

    /// Resolve a finished request's price class and its cost ONCE (#278), so
    /// the logged cost is the cost it is recorded and aggregated at.
    fn quote(&self, event: &mut ActivityEvent, now: SystemTime) -> crate::pricing::RequestPrice {
        crate::pricing::classify_finished(event, now);
        event_price(event, &self.pricing_overrides)
    }

    /// [`Self::apply_event`] for an event whose price class is already
    /// resolved at `now` (the fold resolves it once, before its trace line).
    fn apply_classified(
        &self,
        event: ActivityEvent,
        now: SystemTime,
        quote: crate::pricing::RequestPrice,
    ) {
        let mut state = self.lock();
        match &event {
            ActivityEvent::AccountSwitched { from, to, reason } => {
                state.last_switch = Some(LastSwitch {
                    from: from.clone(),
                    to: to.clone(),
                    reason: reason.clone(),
                    at: now,
                });
            }
            // A request a subscription served: the tenant's `last_served`.
            // Pre-routing failures (no account) and error answers do not
            // count — they were not served.
            ActivityEvent::RequestFinished {
                tenant: Some(tenant),
                account: Some(account),
                pool: Some(pool),
                group,
                status,
                ..
            } if *status < 400 => {
                state.last_served.insert(
                    tenant.clone(),
                    LastServed {
                        at: now,
                        group: group.clone(),
                        pool: pool.clone(),
                        account: account.clone(),
                    },
                );
            }
            ActivityEvent::UsagePolled {
                account,
                generation,
                ok,
                consecutive_failures,
                next_in,
            } => {
                if state
                    .poll_generations
                    .get(account)
                    .is_some_and(|current| generation < current)
                {
                    return;
                }
                state.poll_generations.insert(account.clone(), *generation);
                let entry = state
                    .poll_health
                    .entry(account.clone())
                    .or_insert(PollHealth {
                        last_ok: None,
                        consecutive_failures: 0,
                        next_at: now,
                    });
                if *ok {
                    entry.last_ok = Some(now);
                }
                entry.consecutive_failures = *consecutive_failures;
                entry.next_at = now + *next_in;
            }
            _ => {}
        }
        // The request's price class was resolved once, at the instant it is
        // recorded (#278): the trace line, the persisted line, the key-usage
        // rows and the fold below all carry the same classes.
        // Persist finished requests before folding (req-persist A/C). Borrow,
        // not move: the activity log consumes the event below. The append target
        // is `None` until the daemon armed persistence in `load_from_state_dir`,
        // so this is a no-op in unit tests. Best-effort — a persistence failure
        // must never break the fold (and a non-finished event is a no-op inside
        // `persist_priced_request`).
        if let Some(path) = state.persist_path.as_deref() {
            crate::tui::activity::persist_priced_request(path, &event, now, Some(quote));
        }
        // Durable keys metering (keys-history K-3/K-4). `record` is a queue
        // push handled by the store's own writer thread — NO disk IO here, so
        // the hub lock is never held across database work.
        if let Some(store) = state.usage_store.as_ref() {
            for row in crate::key_usage::UsageRow::rows_from_event(&event, now) {
                store.record(row);
            }
        }
        state.log.apply_with_price(event, now, Some(quote), quote);
    }

    /// Append a raw tracing line to the log console ring.
    pub fn push_log(&self, line: LogLine) {
        self.lock().console.push(line);
    }

    /// The daemon's own log from line `from` on (`GET /llmux/logs`).
    pub fn logs_since(&self, from: u64, limit: usize) -> LogPageDoc {
        let (lines, next) = self.lock().console.since(from, limit);
        LogPageDoc {
            pid: std::process::id(),
            started_ms: started_ms(),
            next,
            lines: lines
                .iter()
                .map(|(seq, line)| LogLineDoc::numbered(*seq, line))
                .collect(),
        }
    }

    /// Append an operator note ("config reloaded", …) to the activity log.
    pub fn push_note(&self, text: String, error: bool, now: SystemTime) {
        self.lock().log.push_note(text, error, now);
    }

    /// Point-in-time clone of everything the dashboard document needs.
    pub(crate) fn view(&self, now: SystemTime) -> HubView {
        let mut state = self.lock();
        // Sweep leaked in-flight rows on every read so the dashboard reflects
        // the daemon's real `in_flight` even when a `RequestFinished` event was
        // dropped on a full activity channel (BUG: zombie 25,000s+ rows).
        state.log.prune_stale_in_flight(now);
        HubView {
            last_switch: state.last_switch.clone(),
            poll_health: state.poll_health.clone(),
            account_history: self.account_history.snapshot(),
            health: state.log.health_counts(now),
            history_loading: state.history_loading,
            in_flight: state.log.in_flight().to_vec(),
            completed: state.log.completed().take(ACTIVITY_TAIL).cloned().collect(),
            account_totals: state.log.totals_map(),
            global_totals: state.log.totals_global(),
            rpm_5m: state.log.requests_per_minute(now, RPM_WINDOW),
            model_usage: state.log.model_usage(),
            client_usage: state.log.client_usage(),
            tenant_stats: state.log.tenant_stats().clone(),
            // Windowed heatmap rows per window (issue #23). Computed under the
            // same lock as the rest of the view so one read is consistent.
            windowed: StatsWindow::ALL
                .iter()
                .map(|&w| (w, state.log.windowed_rows(w, now)))
                .collect(),
            // For readers older than `/llmux/logs`: without the two lines
            // every request writes, which would push out all others.
            logs: {
                let mut told: Vec<_> = state
                    .console
                    .newest()
                    .filter(|l| !l.message.starts_with("routing:"))
                    .filter(|l| l.message != "request finished")
                    .take(LOG_TAIL)
                    .cloned()
                    .collect();
                told.reverse();
                told
            },
            session_labels: state.log.session_labels(),
            daily_usage: state.log.daily_usage(),
            daily_perf: state.log.daily_perf(),
            calendar_day: state.log.civil_day(now),
            usage_stats: state.log.usage_stats(now),
        }
    }
}

/// Cloned hub state for one document build (no lock held while rendering).
pub(crate) struct HubView {
    pub last_switch: Option<LastSwitch>,
    pub poll_health: HashMap<String, PollHealth>,
    pub account_history: HashMap<String, Vec<crate::account_history::AccountEvent>>,
    /// Rolling 5-minute status-class counts for the header health verdict
    /// (glance-triage). From the log's dedicated sample deque, NOT the
    /// capacity-bounded completed ring.
    pub health: super::tui::activity::HealthCounts,
    pub history_loading: bool,
    pub in_flight: Vec<InFlight>,
    /// Newest first (activity renders newest-top).
    pub completed: Vec<Completed>,
    pub account_totals: HashMap<String, Totals>,
    pub global_totals: Totals,
    pub rpm_5m: f64,
    /// Aggregated per-(group, model) usage rows, sorted by total tokens desc.
    pub model_usage: Vec<ModelUsage>,
    /// Per-client request attribution rows (issue #32), sorted by requests desc.
    pub client_usage: Vec<ClientUsage>,
    /// Per-TENANT aggregates (multi-tenant #22), keyed by attribution id
    /// (`k-…` / `legacy` / `local` / `unknown`): counts + per-model token
    /// sums + first/last-seen span. Priced into the doc at build time.
    pub tenant_stats: std::collections::BTreeMap<String, super::tui::activity::TenantStats>,
    /// Windowed heatmap rows per window (issue #23): one `(window, rows)` pair
    /// per [`StatsWindow`], each already sorted by total tokens desc.
    pub windowed: Vec<(StatsWindow, Vec<WindowedRow>)>,
    /// Oldest→newest (console renders the tail at the bottom).
    pub logs: Vec<LogLine>,
    /// Derived session titles (TUI UI-3 U2): client `user_id` → first
    /// user-input excerpt.
    pub session_labels: HashMap<String, String>,
    /// Tokens-per-day chart rows (UI-3 U14).
    pub daily_usage: Vec<DailyUsageDoc>,
    /// Observed-performance rows (perf telemetry v1).
    pub daily_perf: Vec<DailyPerfDoc>,
    /// The civil day `now` falls on, on the calendar of the two rows above.
    pub calendar_day: u64,
    /// Usage-tab calendar rows (usage-stats), cost not yet priced (the doc
    /// build adds it — pricing overrides live in the app state, not the log).
    pub usage_stats: Vec<UsageStatDoc>,
}

/// Consume the activity-event and tracing-line channels into the hub. The
/// single consumer of both streams; spawned next to the listener in
/// `proxy::server::serve` and aborted on shutdown. Each activity event is
/// also traced, so the log carries the request history.
pub async fn fold(
    hub: std::sync::Arc<DashboardHub>,
    mut events: tokio::sync::mpsc::Receiver<ActivityEvent>,
    logs: Option<tokio::sync::mpsc::Receiver<LogLine>>,
) {
    let mut logs_open = logs.is_some();
    let mut logs = logs;
    loop {
        tokio::select! {
            event = events.recv() => {
                match event {
                    Some(event) => fold_event(&hub, event, SystemTime::now()),
                    None => return, // every sender gone — server is down
                }
            }
            line = async {
                match logs.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            }, if logs_open => {
                match line {
                    Some(line) => hub.push_log(line),
                    None => logs_open = false,
                }
            }
        }
    }
}

/// [`DashboardHub::apply_event`] with the event's line in the log.
fn fold_event(hub: &DashboardHub, mut event: ActivityEvent, now: SystemTime) {
    let quote = hub.quote(&mut event, now);
    trace_event(&event, quote);
    hub.apply_classified(event, now, quote);
}

/// Resolve a tenant attribution id to its display name: the key's name for
/// `k-…` ids, the bucket id itself for builtins (`local`/`legacy`). `None`
/// (unattributed / pre-tenant history) stays `None` — never coerced into
/// `local`. Shared by the completed AND in-flight row builders so the Name
/// column cannot drift between a running request and the row it becomes.
fn resolve_client_name(tenant: Option<&String>, keys: &[KeyRowDoc]) -> Option<String> {
    tenant.map(|id| {
        keys.iter()
            .find(|k| &k.id == id)
            .map(|k| k.name.clone())
            .unwrap_or_else(|| id.clone())
    })
}

pub(crate) fn event_price(
    event: &ActivityEvent,
    prices: &HashMap<String, crate::pricing::ModelPrice>,
) -> crate::pricing::RequestPrice {
    match event {
        ActivityEvent::RequestFinished {
            group,
            model,
            tokens,
            price_class,
            sub_usage,
            ..
        } => activity_price(
            group.as_deref(),
            model.as_deref(),
            tokens.as_ref(),
            *price_class,
            sub_usage,
            prices,
        ),
        _ => Default::default(),
    }
}

fn activity_price(
    group: Option<&str>,
    model: Option<&str>,
    tokens: Option<&TokenCounts>,
    class: crate::pricing::PriceClass,
    sub_usage: &[crate::tui::SubUsage],
    prices: &HashMap<String, crate::pricing::ModelPrice>,
) -> crate::pricing::RequestPrice {
    match group {
        Some(g) => crate::pricing::request_price(g, model, class, tokens, sub_usage, prices),
        None => crate::pricing::RequestPrice {
            usd: 0.0,
            priced: class.non_inference && sub_usage.is_empty(),
            group_rate: false,
        },
    }
}

/// Render one activity event as a tracing log line (daemon mode parity with
/// the old non-TTY event drain).
fn trace_event(event: &ActivityEvent, quote: crate::pricing::RequestPrice) {
    match event {
        ActivityEvent::RequestStarted {
            id,
            method,
            path,
            kind,
            ..
        } => {
            tracing::debug!(
                id,
                %method,
                %path,
                kind = kind.as_deref().unwrap_or("-"),
                "request started"
            );
        }
        ActivityEvent::RequestRouted {
            id,
            account,
            group,
            model,
            effort,
            fast,
            pool,
        } => {
            tracing::debug!(
                id,
                %account,
                pool = pool.as_deref().unwrap_or("-"),
                group = group.as_deref().unwrap_or("-"),
                model = model.as_deref().unwrap_or("-"),
                effort = effort.as_deref().unwrap_or("-"),
                fast = *fast,
                "request routed"
            );
        }
        ActivityEvent::RequestFinished {
            id,
            method,
            path,
            endpoint,
            account,
            pool,
            status,
            duration,
            tokens,
            group,
            model,
            context_model: _,
            codex_context_window: _,
            codex_session_id: _,
            effort,
            fast,
            user_id,
            kind,
            excerpt: _,
            ttfb_ms: _,
            ttft_ms: _,
            gen_ms: _,
            aborted: _,
            tenant,
            sub_usage,
            price_class: _,
        } => {
            tracing::info!(
                id, %method, %path, ?endpoint,
                account = account.as_deref().unwrap_or("-"),
                pool = pool.as_deref().unwrap_or("-"),
                status,
                duration_ms = duration.as_millis() as u64,
                tokens = tokens
                    .map(TokenCounts::total)
                    .unwrap_or(0)
                    .saturating_add(crate::tui::SubUsage::total(sub_usage)),
                cost = format!("{:.4}", quote.usd),
                priced = quote.priced,
                group_rate = quote.group_rate,
                group = group.as_deref().unwrap_or("-"),
                model = model.as_deref().unwrap_or("-"),
                effort = effort.as_deref().unwrap_or("-"),
                fast = fast.unwrap_or(false),
                client = user_id.as_deref().unwrap_or("unknown"),
                tenant = tenant.as_deref().unwrap_or("unknown"),
                kind = kind.as_deref().unwrap_or("-"),
                "request finished"
            );
        }
        ActivityEvent::AccountSwitched { from, to, reason } => {
            tracing::info!(
                from = from.as_deref().unwrap_or("(none)"),
                %to,
                reason = reason.as_deref().unwrap_or("-"),
                "account switched"
            );
        }
        ActivityEvent::TokenRefreshed {
            account,
            expires_at_ms,
        } => {
            tracing::info!(%account, expires_at_ms, "token refreshed");
        }
        ActivityEvent::UsagePolled {
            account,
            generation: _,
            ok,
            consecutive_failures,
            next_in,
        } => {
            tracing::debug!(
                %account,
                ok,
                consecutive_failures,
                next_in_secs = next_in.as_secs(),
                "usage polled"
            );
        }
        ActivityEvent::Error { message, .. }
            if message.starts_with(crate::proxy::forward::NO_ANSWER) => {}
        ActivityEvent::Error { context, message } => {
            // Not a field named `message`: that is the line's own text.
            tracing::warn!(context = context.as_deref().unwrap_or("-"), error = %message, "proxy error");
        }
    }
}

// ---------------------------------------------------------------------------
// Document: the GET /llmux/dashboard contract
// ---------------------------------------------------------------------------

/// The `/llmux/dashboard` document — a strict superset of
/// `/llmux/status` (same account fields and ordering) plus scheduler /
/// poller / totals / activity / log state. Serialized by the server, parsed
/// by the attach-mode client, and built in-process by the local TUI — one
/// contract, one renderer. Fields are additive only.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DashboardDoc {
    /// Supports account revision checks, atomic create-only writes, and
    /// browser login upstream validation on the active daemon.
    #[serde(default)]
    pub guarded_writes: bool,
    pub version: String,
    pub pid: u32,
    pub uptime_secs: u64,
    pub port: u16,
    pub current: Option<String>,
    /// Per-group sticky current account (req1): `"claude"`/`"codex"` → account
    /// name, one entry per group that has a selection. The scalar `current`
    /// above stays the representative (claude slot first) for back-compat; this
    /// map drives the per-group `current` lines. Additive: docs written before
    /// this field default to an empty map and the renderer falls back to the
    /// scalar.
    #[serde(default)]
    pub current_by_group: BTreeMap<String, String>,
    /// Every lane's current account (`.prd/28`): `"<group>/<pool>"` →
    /// account name, `shared` lanes included (`"claude/shared"`,
    /// `"claude/key:k-1a2b3c4d"`). `current` / `current_by_group` stay the
    /// `shared` lane. Additive: omitted while empty, and a doc from an older
    /// daemon parses it empty — the reader falls back to `current_by_group`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub current_by_lane: BTreeMap<String, String>,
    /// The pools (`.prd/28`), same list as `/llmux/status` `pools`: `shared`,
    /// every named pool, then each key pool with a member, with the pool's
    /// own mode (`null` = the global mode) and its members. Additive: an
    /// older daemon's doc parses it empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pools: Vec<PoolDoc>,
    pub upstream: String,
    pub config_path: Option<String>,
    pub select_params: SelectParamsDoc,
    pub refresh_ahead_secs: u64,
    pub evaluate_tick_secs: u64,
    /// Selection order (current → eligible by rank → ineligible) over the
    /// `shared` members, then one block per other pool's lane, same as
    /// `/llmux/status` ([`select::accounts_order`]; without pools exactly the
    /// single order).
    pub accounts: Vec<AccountDoc>,
    pub scheduler: SchedulerDoc,
    pub poller: Vec<PollerDoc>,
    pub totals: GlobalTotalsDoc,
    /// Per-(group, served model) usage rows (req1-20). Additive: absent in docs
    /// written before this existed → an older client parses it as empty and an
    /// upgraded client attaching to an older daemon renders no model panel.
    #[serde(default)]
    pub model_usage: Vec<ModelUsageDoc>,
    /// Per-client request attribution (issue #32): in-memory request/token
    /// counts keyed by `metadata.user_id` (the `unknown` bucket holds
    /// requests with no id). Pure metering — no key issuance, no auth change.
    /// Additive: absent in docs written before this existed → an older client
    /// parses it as empty and an upgraded client attaching to an older daemon
    /// renders no client panel.
    #[serde(default)]
    pub client_usage: Vec<ClientUsageDoc>,
    /// Per-TENANT attribution rows (multi-tenant #22): keyed usage buckets
    /// resolved by the auth gate (`k-…` ids, `legacy`, `local`; `unknown` =
    /// pre-tenant history). Additive: absent in older docs → parses empty.
    #[serde(default)]
    pub tenant_usage: Vec<TenantUsageDoc>,
    /// Issued client keys (metadata ONLY — secrets are never stored, let
    /// alone serialized). Additive: absent in older docs → parses empty.
    #[serde(default)]
    pub client_keys: Vec<KeyRowDoc>,
    /// Windowed (24h/72h) per-account/per-model token heatmap rows (issue #23).
    /// Additive: absent in pre-#23 docs → an older client parses it empty and an
    /// upgraded client attaching to an older daemon shows no heatmap. These are
    /// a BEST-EFFORT sample (the activity event channel is lossy — events are
    /// `try_send` and dropped on a full channel), not an exact ledger.
    #[serde(default)]
    pub windowed: Vec<WindowedStatsDoc>,
    pub activity: ActivityDoc,
    /// Rolling 5-minute status-class counts for the header health verdict
    /// (glance-triage). Additive AND presence-preserving: `None` from an
    /// older daemon means "no telemetry", which the verdict renders as an
    /// unavailable err surface — never as a fabricated healthy 0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<HealthDoc>,
    /// The daemon is still reading the requests of before its start: every
    /// sum in this document is too low.
    #[serde(default)]
    pub history_loading: bool,
    /// Derived session titles (TUI UI-3 U2): client `user_id` → the first
    /// plain user-input excerpt seen for it. Additive: absent in older docs →
    /// empty map, rows just render without a session label.
    #[serde(default)]
    pub session_labels: BTreeMap<String, String>,
    /// Tracing tail, oldest→newest.
    pub logs: Vec<LogLineDoc>,
    /// Live codex request settings (req8.1 — dashboard fast/model/effort).
    /// Additive: absent in docs written before this existed.
    #[serde(default)]
    pub codex: CodexSettingsDoc,
    /// Live grok request settings (UI-3 U12 — group-settings bar effort
    /// override). Additive: absent in older docs → unavailable.
    #[serde(default)]
    pub grok: GrokSettingsDoc,
    /// Tokens-per-day chart rows (UI-3 U14), oldest first. Additive.
    #[serde(default)]
    pub daily_usage: Vec<DailyUsageDoc>,
    /// Observed-performance rows (perf telemetry v1), oldest day first.
    /// Additive: absent from an older daemon → empty Perf tab with a hint;
    /// `skip_serializing_if` keeps it off the wire with no history.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub daily_perf: Vec<DailyPerfDoc>,
    /// Today on the calendar `daily_usage` and `daily_perf` are keyed by: the
    /// daemon's local civil day, as days since the epoch. Absent from a daemon
    /// that keyed those rows by UTC day, so a reader falls back to the UTC day.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calendar_day: Option<u64>,
    /// Config-editor facts (additive: defaults on older daemons).
    #[serde(default)]
    pub config_facts: ConfigFactsDoc,
    /// Usage-tab calendar rows (usage-stats): every granularity flattened,
    /// newest bucket first, cost priced server-side (T6 — the attach client
    /// has no pricing overrides). Additive: absent from an older daemon →
    /// empty tab with a hint; `skip_serializing_if` keeps it off the wire
    /// when there is no history yet.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub usage_stats: Vec<UsageStatDoc>,
    /// Live `email_anonymous` display setting. Account names in THIS document
    /// stay real (SSOT T1); the renderer masks at draw time when this is on,
    /// so an API flip reflects on the next frame/poll without restart — in
    /// BOTH TUI backends (local builds the doc in-process; attach receives it
    /// here). Additive: absent in docs from an older daemon → false.
    #[serde(default)]
    pub email_anonymous: bool,
    /// Config `tui_effects`: whether the TUI plays the cosmetic effort-token
    /// rainbow marquee and headline-model name gradient. Carried here so BOTH
    /// TUI backends honor the config setting (local builds the doc in-process;
    /// attach receives it here), same convention as `email_anonymous` /
    /// `show_fable_weekly`. Additive: absent in docs from an older daemon →
    /// the client defaults effects ON.
    #[serde(default = "default_true")]
    pub tui_effects: bool,
    /// Live `tui_theme`: the colours both TUI backends draw this daemon's
    /// dashboard with. This daemon always sends it. Absent means an older
    /// daemon, which has no themes: the client draws classic, never the
    /// config default, and its Config row is read-only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tui_theme: Option<crate::config::TuiTheme>,
    /// Config `tui_gradient` (UI-8): gradient drift speed + base colors,
    /// carried like `tui_effects` so both TUI backends honor it. Additive:
    /// absent in docs from an older daemon → the built-in defaults.
    #[serde(default)]
    pub tui_gradient: crate::config::TuiGradient,
    /// Whether the TUI should render the model-scoped "Fable" weekly gauge in
    /// the accounts table (fable-usage U9a — config `show_fable_weekly`,
    /// default ON). The scoped data itself is ALWAYS emitted (`fable_weekly` /
    /// `scoped_limits` on each account below); this flag only gates the render,
    /// carried here so BOTH TUI backends honor the config setting (local builds
    /// the doc in-process; attach receives it here). Additive: absent in docs
    /// from an older daemon → the client defaults the gauge ON.
    #[serde(default = "default_true")]
    pub show_fable_weekly: bool,
    /// Domain abbreviations for the accounts table's name column (config
    /// `domain_abbrev`): `ai3@example.com` renders `ai3@ex`. Carried
    /// here so BOTH TUI backends abbreviate identically (local builds the doc
    /// in-process; attach receives it here); account names in the document
    /// itself stay real, same convention as `email_anonymous`. Additive:
    /// absent in docs from an older daemon → the built-in default map.
    #[serde(default = "crate::config::default_domain_abbrev")]
    pub domain_abbrev: BTreeMap<String, String>,
    /// Fill direction for the TUI quota gauges (config `quota_display`):
    /// `remaining` (default) drains toward the reset, `used` fills as quota
    /// burns. Display-only boot default — the TUI `u` key overrides it live
    /// for the session. Additive: absent in docs from an older daemon →
    /// `remaining`.
    #[serde(default)]
    pub quota_display: crate::config::QuotaDisplay,
    /// Data-quality qualifiers for the derived statistics (issue #62 S2).
    /// The server is the SSOT for the label wording — the TUI and the Islands
    /// app render these strings verbatim instead of hardcoding copies that
    /// could drift. Additive: absent in docs from an older daemon → the serde
    /// default, which is byte-identical to the canonical wording by
    /// construction (see [`DataQualityDoc`]).
    #[serde(default)]
    pub data_quality: DataQualityDoc,
    /// Live top-of-dashboard event banners (config `events`), read from the
    /// daemon's live [`crate::proxy::server::AppState::event_banners`] holder
    /// each frame / poll. Carried here so BOTH TUI backends render them
    /// identically (local builds the doc in-process; attach receives it here)
    /// and a `POST /llmux/events` reflects on the next document without restart.
    /// Additive: `skip_serializing_if = "Vec::is_empty"` keeps it off the wire
    /// when empty, and an absent field parses back to an empty list, so an older
    /// client attaching to a newer daemon (and vice versa) is unaffected.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub events: Vec<crate::config::EventBanner>,
}

/// One pool of [`DashboardDoc::pools`] / the `/llmux/status` `pools` array.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolDoc {
    /// `shared`, `key:<id>` or a named pool.
    pub name: String,
    /// The pool's own selection mode; `null` = it follows the global mode.
    pub mode: Option<crate::config::SchedulerMode>,
    /// Account names in roster order, from the live membership.
    pub members: Vec<String>,
}

/// The pool list (`.prd/28` trace T2 6): `shared` first, then every named
/// pool (members or not, from `named` — the live routing's named pools),
/// then each key's dedicated pool that has a member or its own mode (the
/// live `pool_modes`), in pool order.
pub fn pool_docs(
    snapshot: &PoolSnapshot,
    named: &BTreeMap<String, crate::config::PoolConfig>,
) -> Vec<PoolDoc> {
    let members = |pool: &str| -> Vec<String> {
        snapshot
            .accounts
            .iter()
            .filter(|a| a.pool.0 == pool)
            .map(|a| a.id.0.clone())
            .collect()
    };
    let mut pools = vec![PoolDoc {
        name: crate::scheduler::PoolId::SHARED.to_string(),
        mode: None,
        members: members(crate::scheduler::PoolId::SHARED),
    }];
    for (name, pool) in named {
        pools.push(PoolDoc {
            name: name.clone(),
            mode: pool.mode,
            members: members(name),
        });
    }
    let mut dedicated: Vec<&crate::scheduler::PoolId> = snapshot
        .accounts
        .iter()
        .map(|a| &a.pool)
        .chain(snapshot.pool_modes.keys())
        .filter(|pool| pool.key_id().is_some())
        .collect();
    dedicated.sort_unstable();
    dedicated.dedup();
    for pool in dedicated {
        pools.push(PoolDoc {
            name: pool.0.clone(),
            mode: snapshot.pool_modes.get(pool).copied(),
            members: members(&pool.0),
        });
    }
    pools
}

/// `skip_serializing_if` for the additive #278 counters: a zero is omitted, so
/// a document without extended-TTL writes or web searches is unchanged.
fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// Serde default for additive `bool` fields that default ON.
fn default_true() -> bool {
    true
}

/// Data-quality label wording for the dashboard's derived statistics
/// (issue #62 S2, gist-01 §Phase 4). One string per qualified surface:
///
/// - `model_usage` — scope of the per-model rows (persisted history hydrated
///   at startup + the live runtime's activity, not an upstream ledger),
/// - `windowed` — accuracy of the 24h/72h heatmap (lossy channel sample),
/// - `cost` — nature of every `$` figure (API-equivalent estimate, not a bill),
/// - `cache` — cache-counter semantics (absent upstream fields render as
///   unavailable, never as zero).
///
/// The SERVER owns this wording; the TUI and the Islands app render the
/// strings verbatim. `Default` returns exactly the canonical strings, and
/// each field also carries a per-field serde default, so a document from an
/// older daemon (field absent) — or a partial object from a skewed one —
/// parses into byte-identical labels. That IS the old-daemon fallback: no
/// client-side fallback constant can drift from the server wording.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DataQualityDoc {
    #[serde(default = "dq_model_usage")]
    pub model_usage: String,
    #[serde(default = "dq_windowed")]
    pub windowed: String,
    #[serde(default = "dq_cost")]
    pub cost: String,
    #[serde(default = "dq_cache")]
    pub cache: String,
}

fn dq_model_usage() -> String {
    "hydrated activity/runtime".to_string()
}

fn dq_windowed() -> String {
    "best effort".to_string()
}

fn dq_cost() -> String {
    "API-equivalent estimate".to_string()
}

fn dq_cache() -> String {
    "missing fields shown as unavailable".to_string()
}

impl Default for DataQualityDoc {
    fn default() -> Self {
        Self {
            model_usage: dq_model_usage(),
            windowed: dq_windowed(),
            cost: dq_cost(),
            cache: dq_cache(),
        }
    }
}

/// Live codex provider settings, surfaced so the dashboard can show and toggle
/// them (req8.1). `available` is false when no codex account is configured —
/// the dashboard then hides the controls.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CodexSettingsDoc {
    #[serde(default)]
    pub available: bool,
    #[serde(default)]
    pub fast: bool,
    #[serde(default)]
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

/// One (day, group, model) row of the Tokens-per-Day chart (UI-3 U14).
/// `day` is a day number since the epoch on the daemon's local calendar
/// ([`DashboardDoc::calendar_day`]). Additive: absent in older docs → no chart.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DailyUsageDoc {
    pub day: u64,
    pub group: String,
    pub model: String,
    pub tokens_in: u64,
    pub tokens_out: u64,
    #[serde(default)]
    pub cache_read: u64,
    #[serde(default)]
    pub cache_creation: u64,
}

/// Config facts the TUI config editor renders that ride no other doc field
/// (config-editor v1, additive). Live-holder-backed values report the
/// EFFECTIVE state; restart-only values report the boot snapshot — after an
/// edit the daemon keeps running on the old value, and the editor labels the
/// row "restart required" instead of pretending it applied.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ConfigFactsDoc {
    #[serde(default)]
    pub routing_enabled: bool,
    #[serde(default)]
    pub routing_default_group: String,
    #[serde(default)]
    pub routing_on_empty_group: String,
    #[serde(default)]
    pub raw_io_enabled: bool,
    #[serde(default)]
    pub raw_io_retention_days: u64,
    #[serde(default)]
    pub raw_io_max_body_bytes: u64,
    #[serde(default)]
    pub gradient_speed: f32,
    #[serde(default)]
    pub codex_upstream: String,
    #[serde(default)]
    pub proxy_max_request_bytes: u64,
    /// On-disk sizes of the persistence files (bytes), refreshed at most
    /// every 30s (never per frame — the misc tab reads these). `None` = file
    /// absent or stat failed.
    #[serde(default)]
    pub raw_io_bytes: Option<u64>,
    #[serde(default)]
    pub activity_log_bytes: Option<u64>,
}

/// 30s-TTL cache for the persistence-file sizes shown on the misc tab — a
/// stat per render frame would be wasteful; staleness up to the TTL is fine
/// for a glance fact.
fn persist_file_sizes(
    raw_io: Option<&std::path::Path>,
    activity: Option<&std::path::Path>,
) -> (Option<u64>, Option<u64>) {
    use std::sync::Mutex;
    use std::time::Instant;
    type SizesAt = (Instant, Option<u64>, Option<u64>);
    static CACHE: Mutex<Option<SizesAt>> = Mutex::new(None);
    let mut cache = CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some((at, raw, act)) = *cache {
        if at.elapsed() < std::time::Duration::from_secs(30) {
            return (raw, act);
        }
    }
    let stat =
        |p: Option<&std::path::Path>| p.and_then(|p| std::fs::metadata(p).ok()).map(|m| m.len());
    // Raw-io = the day-partitioned store (hot + archives + spool + legacy)
    // plus a legacy `raw-io.jsonl` still awaiting import.
    let raw = raw_io
        .map(|p| stat(Some(p)).unwrap_or(0) + crate::proxy::raw_store::store_for(p).disk_bytes());
    let fresh = (raw, stat(activity));
    *cache = Some((Instant::now(), fresh.0, fresh.1));
    fresh
}

/// One (day, group, model, fast) row of the observed-performance stats
/// (perf telemetry v1 — the Perf tab). `day` is bucketed like
/// [`DailyUsageDoc::day`]. All counters are raw sums; clients derive
/// throughput as `Σoutput/Σms` and NEVER average per-request rates. `fast`
/// is three-state: `None` = recorded before the field existed ("unknown"),
/// rendered as its own series — never merged into fast=off. Additive: absent
/// in older docs → no perf rows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DailyPerfDoc {
    pub day: u64,
    pub group: String,
    pub model: String,
    #[serde(default)]
    pub fast: Option<bool>,
    pub requests: u64,
    pub ok: u64,
    pub errors: u64,
    /// Throughput samples (output > 0, duration > 0) and their raw sums.
    pub tps_n: u64,
    pub output_tokens: u64,
    pub e2e_ms: u64,
    /// Measured subset (ttft present, duration > ttft) and its raw sums —
    /// the only samples in the "estimated post-delta" series.
    #[serde(default)]
    pub measured_n: u64,
    #[serde(default)]
    pub measured_output: u64,
    #[serde(default)]
    pub post_ttft_ms: u64,
    /// TTFB observations.
    #[serde(default)]
    pub ttfb_n: u64,
    #[serde(default)]
    pub ttfb_ms_sum: u64,
}

/// One (bucket, group, model) row of the Usage tab (usage-stats).
///
/// `gran` is the stable wire tag (`"hour"` / `"day"` / `"month"` —
/// [`crate::tui::activity::UsageGran::tag`]); `bucket` is the granularity's
/// sort key (epoch hours / local civil days / `year*12+month0`); `label` is
/// the server-rendered calendar label (daemon-local civil dates — the daemon
/// owns what "a day" means, so local and attach clients can never disagree).
/// `cost_usd` is the API-equivalent estimate priced at doc-build time with
/// the daemon's pricing overrides (see [`DataQualityDoc::cost`]). Additive:
/// absent in older docs → no usage rows.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageStatDoc {
    /// No inference to price, even on a model with no published rate.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub non_inference_only: bool,
    /// Whether the daemon could price the measured counters. Unlike `priced`,
    /// this is independent of missing counters. Absent on older daemons.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_known: Option<bool>,
    #[serde(default, skip_serializing_if = "crate::tui::MissingCounts::is_empty")]
    pub missing: crate::tui::MissingCounts,
    pub gran: String,
    pub bucket: u64,
    pub label: String,
    pub group: String,
    pub model: String,
    pub requests: u64,
    pub tokens_in: u64,
    pub tokens_out: u64,
    #[serde(default)]
    pub cache_read: u64,
    #[serde(default)]
    pub cache_creation: u64,
    /// Extended-TTL subset of `cache_creation` (Anthropic 1h, OpenAI 12h)
    /// and Anthropic web searches (#278). Additive: omitted when 0.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub cache_creation_extended: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub web_search_requests: u64,
    /// The part of the row's tokens in each non-standard price class (#278:
    /// long-context, Fast, dated rates, unbilled refusal), each with its own
    /// cost; the rest is the standard class. Additive: omitted when empty,
    /// absent (= all standard) in docs from older daemons.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub price_classes: Vec<crate::pricing::ClassShare>,
    #[serde(default)]
    pub cost_usd: f64,
    /// A rate and complete measurements are both required. Otherwise
    /// `cost_usd` holds only the known subtotal, which may be zero.
    #[serde(default = "default_true")]
    pub priced: bool,
    /// Includes a positive amount at a family or provider default rate.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub group_rate: bool,
}

/// Live grok provider settings (UI-3 U12), mirroring [`CodexSettingsDoc`]:
/// `available` is false when no grok account is configured; `effort` `None`
/// = bypass (the client's `output_config.effort` rides through).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GrokSettingsDoc {
    #[serde(default)]
    pub available: bool,
    #[serde(default)]
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct SelectParamsDoc {
    pub seven_day_max: f64,
    /// Fable-weekly ceiling (additive: docs from older daemons default 0.98).
    #[serde(default = "crate::config::default_fable_weekly_max")]
    pub fable_weekly_max: f64,
    /// Selection algorithm (additive: docs from older daemons default
    /// `default`). Carried so attach-mode display order / next-in-line match
    /// the daemon's actual scheduler.
    #[serde(default)]
    pub mode: crate::config::SchedulerMode,
    pub usage_max_age_secs: u64,
    /// Save mode cutoff, epoch seconds (config `scheduler.save_until`), so the
    /// attach-mode view gates exactly like the daemon. Additive: absent = off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub save_until: Option<u64>,
}

impl From<&SelectParams> for SelectParamsDoc {
    fn from(params: &SelectParams) -> Self {
        Self {
            seven_day_max: params.seven_day_max,
            fable_weekly_max: params.fable_weekly_max,
            mode: params.mode,
            usage_max_age_secs: params.usage_max_age.as_secs(),
            save_until: params.save_until.map(epoch_secs),
        }
    }
}

impl From<&SelectParamsDoc> for SelectParams {
    fn from(doc: &SelectParamsDoc) -> Self {
        Self {
            seven_day_max: doc.seven_day_max,
            fable_weekly_max: doc.fable_weekly_max,
            mode: doc.mode,
            usage_max_age: Duration::from_secs(doc.usage_max_age_secs),
            save_until: doc
                .save_until
                .map(|secs| SystemTime::UNIX_EPOCH + Duration::from_secs(secs)),
        }
    }
}

/// One account, status-document-compatible plus the raw scheduler fields the
/// remote view-model needs to re-run the pure eligibility/ranking functions
/// client-side (`healthy`, window `fetched_at_ms`/`source`,
/// `cooldown_source`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountDoc {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    pub name: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub status: String,
    pub order: u64,
    pub blocked: Option<String>,
    pub healthy: bool,
    /// Optional for documents from older daemons.
    #[serde(default)]
    pub auth_failure_status: Option<u16>,
    /// Classified cause + time of the auth failure (additive; absent on
    /// older daemons and while healthy). Decoded leniently: a cause this
    /// client does not know (a newer daemon) reads as unclassified instead of
    /// rejecting the whole document.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "lenient_auth_failure"
    )]
    pub auth_failure: Option<crate::auth_cause::AuthFailure>,
    /// When the account's login ends (epoch ms; additive, absent when not
    /// known or on older daemons).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login_expires_at_ms: Option<u64>,
    pub seven_day: Option<WindowDoc>,
    /// The "Fable" model-scoped weekly window surfaced for convenient reads;
    /// `null` when this account carries no Fable scope. Additive — absent in
    /// docs written before scoped windows existed.
    #[serde(default)]
    pub fable_weekly: Option<ScopedWindowDoc>,
    /// The full generic list of model-scoped weekly windows (`fable_weekly` is
    /// just the "Fable" entry surfaced above). Empty when none seen. Additive.
    #[serde(default)]
    pub scoped_limits: Vec<ScopedLimitDoc>,
    /// Epoch seconds (status parity); only present while cooling.
    pub cooldown_until: Option<u64>,
    pub cooldown_source: Option<String>,
    pub in_flight: u32,
    pub token_expires_at_ms: Option<u64>,
    pub last_refresh_ms: Option<u64>,
    /// Operator pause (config `paused_accounts`): the scheduler will not
    /// auto-select this account, and manual switch is refused until resumed.
    /// Additive: absent in docs from an older daemon → false.
    #[serde(default)]
    pub paused: bool,
    /// Per-account ceiling overrides (config `account_limits`); absent/null =
    /// the global scheduler ceilings apply. Additive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<crate::config::AccountLimits>,
    /// The pool this subscription serves (`.prd/28`, status parity):
    /// `shared`, `key:<id>` or a named pool. Additive: absent from an older
    /// daemon, which the reader takes as `shared`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool: Option<String>,
    /// The pool's label ([`crate::scheduler::PoolId::label`]): `global`, the
    /// key's name or the pool's name. Additive, absent from older daemons.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool_label: Option<String>,
    /// When the loan into `pool` ends, epoch seconds; absent without one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool_until: Option<u64>,
    /// Proxy-lifetime relayed totals (status parity).
    pub totals: LifetimeTotalsDoc,
    /// Activity-log totals (ok/err + token split) for the table/detail panes.
    pub session: SessionTotalsDoc,
    /// Daemon-owned usage-control metadata (`.prd/16-codex-usage-controls.md`):
    /// reset counters, last successful refresh, sanitized last error, pending
    /// redemption id. Additive — `None` from a daemon that never observed this
    /// account (and from one predating the feature), which means UNKNOWN, not
    /// "no resets". It lives here rather than on `AccountSnapshot` because it
    /// is daemon state, not scheduler state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_control: Option<crate::proxy::usage_controls::UsageControlDoc>,
    /// Daemon-learned subscription plan (`.prd/25`). Additive — `None` when
    /// not (yet) known and from an older daemon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<crate::proxy::plans::AccountPlan>,
    /// Newest-first, bounded, safe lifecycle receipts; absent on older daemons.
    #[serde(default)]
    pub auth_history: Vec<crate::account_history::AccountEvent>,
}

/// `AccountDoc::auth_failure` decoder: any value that is not a known
/// [`crate::auth_cause::AuthFailure`] becomes `None` (unclassified).
fn lenient_auth_failure<'de, D>(
    deserializer: D,
) -> Result<Option<crate::auth_cause::AuthFailure>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(value.and_then(|v| serde_json::from_value(v).ok()))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowDoc {
    pub utilization: f64,
    /// Epoch seconds (status parity).
    pub resets_at: u64,
    pub resets_in_secs: u64,
    /// Epoch ms — staleness is judged against this client-side.
    pub fetched_at_ms: u64,
    /// "headers" | "poll".
    pub source: String,
}

/// One model-scoped weekly window (`limits[]` `weekly_scoped`, e.g. the
/// "Fable" gauge) in document form. Shares the `utilization`/`resets_at`/
/// `resets_in_secs` shape with [`WindowDoc`] (built by the same helper) and
/// adds the scope row's `severity` + `is_active`. Deliberately omits
/// `fetched_at_ms`/`source`: the scoped list is a convenience read-surface,
/// not a scheduler-reconstruction input (the reconstructable account windows
/// stay [`WindowDoc`]).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScopedWindowDoc {
    pub utilization: f64,
    /// Epoch seconds (status parity).
    pub resets_at: u64,
    pub resets_in_secs: u64,
    /// Lowercase upstream severity label ("normal" | "warning" | "critical").
    pub severity: String,
    pub is_active: bool,
    /// Reset-aware "this limit is actually constraining right now" bool, from
    /// [`ScopedQuotaWindow::is_constraining`]. Unlike `severity`, this
    /// short-circuits on an expired/just-reset window, so a client (e.g. the
    /// Swift islands app, which can't call `is_constraining`) can paint the red
    /// state without re-flashing red on a post-reset 0% window whose `severity`
    /// field is still a stale `Critical`. `#[serde(default)]` (→ `false`) so a
    /// newer client parsing an older daemon's doc that predates the field
    /// degrades to "not constraining" instead of failing the whole parse —
    /// mirrors the wire-compat convention of `show_fable_weekly` /
    /// `email_anonymous` and the Swift decode's optional `constraining`.
    #[serde(default)]
    pub constraining: bool,
}

/// One entry of the generic `scoped_limits` list: a [`ScopedWindowDoc`] tagged
/// with its scope label (`scope.model.display_name`). Flattened so the entry
/// serializes as a flat `{ scope_label, utilization, resets_at,
/// resets_in_secs, severity, is_active }` object — future scoped models appear
/// here without another schema change. The flattened object gained a
/// `constraining` bool alongside `severity`/`is_active`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScopedLimitDoc {
    pub scope_label: String,
    #[serde(flatten)]
    pub window: ScopedWindowDoc,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct LifetimeTotalsDoc {
    pub requests: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct SessionTotalsDoc {
    pub requests: u64,
    pub ok: u64,
    pub errors: u64,
    pub tokens_in: u64,
    pub tokens_out: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SchedulerDoc {
    pub last_switch: Option<LastSwitchDoc>,
    /// First eligible non-current `shared`-lane account in selection order —
    /// what the global current would switch to next (a key's or a named
    /// pool's lane is never named here, `.prd/28`).
    pub next_in_line: Option<String>,
    pub next_eval_in_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LastSwitchDoc {
    pub from: Option<String>,
    pub to: String,
    pub reason: Option<String>,
    pub at_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PollerDoc {
    pub account: String,
    pub last_ok_ms: Option<u64>,
    pub consecutive_failures: u32,
    pub next_at_ms: u64,
}

/// Rolling 5-minute status-class counts for the header health verdict
/// (glance-triage). Mirrors [`crate::tui::activity::HealthCounts`] 1:1 so
/// local and attach render the identical verdict.
#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize)]
pub struct HealthDoc {
    pub requests: u64,
    pub errors: u64,
    pub s429: u64,
    pub s401: u64,
    pub s5xx: u64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct GlobalTotalsDoc {
    pub requests: u64,
    pub ok: u64,
    pub errors: u64,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub rpm_5m: f64,
    pub in_flight: u32,
    /// API-equivalent USD cost (Feature D), defined as the **sum of the
    /// per-model-row costs** ([`ModelUsageDoc::cost_usd`]). Summing per row is
    /// the only correct aggregation because the global `tokens_in`/`tokens_out`
    /// mix models with different rates; a row already knows its own model's
    /// price. Additive: absent in docs written before Feature D → `0.0`.
    #[serde(default)]
    pub cost_usd: f64,
    /// Missing on older dashboards, not evidence of a complete amount.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priced: Option<bool>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub group_rate: bool,
}

/// One model-usage row in the document (req1-20). Cache counters are omitted
/// from the JSON when unavailable (`None`), so the client distinguishes
/// "unavailable" from an explicit zero.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelUsageDoc {
    /// Included in `requests` but not in the denominator for inference costs.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub non_inference_requests: u64,
    #[serde(default, skip_serializing_if = "crate::tui::MissingCounts::is_empty")]
    pub missing: crate::tui::MissingCounts,
    pub group: String,
    pub model: String,
    pub requests: u64,
    pub ok: u64,
    pub errors: u64,
    /// Fresh (non-cached) input + output tokens.
    pub tokens_in: u64,
    pub tokens_out: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_creation: Option<u64>,
    /// Extended-TTL subset of `cache_creation` and web searches (#278).
    /// Additive: absent when no request reported one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_creation_extended: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_search_requests: Option<u64>,
    /// Non-standard price-class parts of the row's tokens, each with its own
    /// cost (#278; see [`UsageStatDoc::price_classes`]). Additive.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub price_classes: Vec<crate::pricing::ClassShare>,
    /// Epoch ms of the last completed request for this model.
    pub last_used_ms: u64,
    /// In-flight requests currently attributed to this model (req11).
    #[serde(default)]
    pub in_flight: u32,
    /// Which account(s) served it (req19).
    #[serde(default)]
    pub accounts: Vec<ModelAccountDoc>,
    /// Reasoning/effort distribution (req18).
    #[serde(default)]
    pub efforts: Vec<ModelCountDoc>,
    /// Endpoint-class distribution (req20).
    #[serde(default)]
    pub endpoints: Vec<ModelCountDoc>,
    /// API-equivalent USD cost estimate for this model row (issue #62 S1):
    /// the row's accumulated token parts priced via [`crate::pricing`] with
    /// the daemon's pricing overrides, so clients need not duplicate the rate
    /// table. Additive: absent in docs from older daemons → `0.0` (a client
    /// may recompute from the row's tokens as a fallback).
    #[serde(default)]
    pub cost_usd: f64,
    /// None on older daemons. True includes explicit zero rates; false can
    /// still carry a subtotal from the measurements we have.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priced: Option<bool>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub group_rate: bool,
    /// The part of `cost_usd` booked from SUB-USAGES (#278: advisor /
    /// compaction / billed fallback attempt that requests of any model ran
    /// on this one) — tokens with no request of this row, so a per-request
    /// average excludes this amount and non-inference requests. Additive: omitted
    /// when 0, absent (→ 0) in docs from older daemons.
    #[serde(default, skip_serializing_if = "is_zero_usd")]
    pub sub_cost_usd: f64,
}

/// `skip_serializing_if` helper: an exactly-zero USD amount.
fn is_zero_usd(usd: &f64) -> bool {
    *usd == 0.0
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelAccountDoc {
    pub name: String,
    pub requests: u64,
    pub ok: u64,
    pub errors: u64,
    pub tokens_in: u64,
    pub tokens_out: u64,
}

/// A labelled request count (an effort level or an endpoint class).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelCountDoc {
    pub label: String,
    pub requests: u64,
}

/// One per-client attribution row (issue #32): a client identity
/// (`metadata.user_id`, or `unknown`) and its in-memory request/token counts.
/// Counting only — never a credential, never gates a request.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientUsageDoc {
    pub client: String,
    pub requests: u64,
    pub ok: u64,
    pub errors: u64,
    pub tokens_in: u64,
    pub tokens_out: u64,
    /// API-equivalent USD cost attributed to this client (issue #62 S1).
    #[serde(default)]
    pub cost_usd: f64,
    /// `false` means a known subtotal only. Older daemons omit coverage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priced: Option<bool>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub group_rate: bool,
    /// Epoch ms of this client's most recent request (issue #62 S1).
    #[serde(default)]
    pub last_seen_ms: u64,
}

/// One per-tenant attribution row (multi-tenant #22): the stable tenant id,
/// its display name resolved at build time (key name; the id itself for the
/// builtin `local`/`legacy`/`unknown` buckets), and its lifetime counts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TenantUsageDoc {
    /// Stable attribution id: `k-…` / `legacy` / `local` / `unknown`.
    pub tenant: String,
    /// Display name (key name, or the bucket id itself).
    pub name: String,
    #[serde(default)]
    pub email: Option<String>,
    pub requests: u64,
    pub ok: u64,
    pub errors: u64,
    pub tokens_in: u64,
    pub tokens_out: u64,
    /// Union over the selected rows. An unknown rate alone does not mark a count missing.
    #[serde(default, skip_serializing_if = "crate::tui::MissingCounts::is_empty")]
    pub missing: crate::tui::MissingCounts,
    /// API-equivalent USD cost, summed over the priced per-model cells.
    #[serde(default)]
    pub cost_usd: f64,
    /// False if any selected inference lacks measurements or a rate.
    #[serde(default = "default_true")]
    pub priced: bool,
    /// Includes a positive amount at a family or provider default rate.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub group_rate: bool,
    /// First/last finished-request stamps (epoch ms; 0 = no data) — the
    /// "used from … to …" span the keys panel renders.
    #[serde(default)]
    pub first_ms: u64,
    #[serde(default)]
    pub last_ms: u64,
    /// Per-(group, model) breakdown, sorted by total tokens desc.
    #[serde(default)]
    pub models: Vec<TenantModelDoc>,
}

/// One tenant's usage of one served model (multi-tenant #22).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TenantModelDoc {
    pub group: String,
    pub model: String,
    pub requests: u64,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub cache_read: u64,
    pub cache_creation: u64,
    /// Extended-TTL subset of `cache_creation` and web searches (#278).
    /// Additive: omitted when 0.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub cache_creation_extended: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub web_search_requests: u64,
    /// Non-standard price-class parts of the cell's tokens, each with its
    /// own cost (#278; see [`UsageStatDoc::price_classes`]). Additive.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub price_classes: Vec<crate::pricing::ClassShare>,
    /// Union over the selected rows. An unknown rate alone does not mark a count missing.
    #[serde(default, skip_serializing_if = "crate::tui::MissingCounts::is_empty")]
    pub missing: crate::tui::MissingCounts,
    /// API-equivalent subtotal for the measured counters at known rates.
    pub cost_usd: f64,
    #[serde(default = "default_true")]
    pub priced: bool,
    /// Includes a positive amount at a family or provider default rate.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub group_rate: bool,
}

impl TenantModelDoc {
    /// The same price and coverage rules apply to rolling SQLite queries
    /// and the in-memory dashboard. A partial cell still contributes USD.
    pub(crate) fn from_usage(
        (group, model): (String, String),
        requests: u64,
        tokens: TokenCounts,
        unclassified: Option<TokenCounts>,
        coverage: UsageCoverage,
        classes: &crate::pricing::ClassSplit,
        overrides: &HashMap<String, crate::pricing::ModelPrice>,
    ) -> Self {
        let mut price_classes = classes.shares();
        // Damaged metadata has no trustworthy class. Retain the counters for
        // display but do not let them fall into the standard-rate remainder.
        let billable = unclassified.map_or(tokens, |t| tokens.saturating_sub(t));
        let cost =
            crate::pricing::share_quote(&group, &model, &billable, &mut price_classes, overrides);
        Self {
            group,
            model,
            requests,
            tokens_in: tokens.input,
            tokens_out: tokens.output,
            cache_read: tokens.cache_read.unwrap_or_default(),
            cache_creation: tokens.cache_creation.unwrap_or_default(),
            cache_creation_extended: tokens.cache_creation_extended.unwrap_or_default(),
            web_search_requests: tokens.web_search_requests.unwrap_or_default(),
            price_classes,
            cost_usd: cost.map_or(0.0, |c| c.usd),
            missing: coverage.missing,
            priced: unclassified.is_none() && coverage.priced(cost),
            group_rate: cost.is_some_and(|c| c.group_rate),
        }
    }
}

/// One issued client key's metadata for the dashboard (multi-tenant #22).
/// NEVER carries the secret or digest — display fields only.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KeyRowDoc {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub email: Option<String>,
    /// `"default"` or `"admin"`.
    pub kind: String,
    #[serde(default)]
    pub key_prefix: String,
    pub suspended: bool,
    pub created_at_ms: u64,
    #[serde(default)]
    pub revoked_at_ms: Option<u64>,
    /// Requests that presented this key's pre-rotation secret since the daemon
    /// started — a client that still holds the old secret: metered to this key
    /// on the Anthropic data plane from loopback, refused on the control plane.
    /// Additive: absent when none, and in docs from older daemons.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retired_secret: Option<crate::proxy::keys::RetiredUse>,
}

/// One trailing-window slice of the per-account/per-model heatmap (issue #23):
/// a window label ("24h"/"72h") + every `(group, model, account)` cell with
/// activity in that window, sorted by total tokens desc. Additive document
/// type, carried in [`DashboardDoc::windowed`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowedStatsDoc {
    /// Short window label ("24h" / "72h").
    pub window: String,
    /// Trailing duration this window covers, in seconds (so a client need not
    /// hardcode the label→duration map).
    pub window_secs: u64,
    pub cells: Vec<WindowedCellDoc>,
}

/// One `(group, model, account)` heatmap cell over a window. Token fields are
/// the in-window sums; `tokens` is the combined intensity (in+out+cache) the
/// heatmap colours by.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowedCellDoc {
    pub group: String,
    pub model: String,
    pub account: String,
    pub requests: u64,
    pub ok: u64,
    pub errors: u64,
    pub tokens_in: u64,
    pub tokens_out: u64,
    #[serde(default)]
    pub cache_read: u64,
    #[serde(default)]
    pub cache_creation: u64,
    /// Combined token intensity (in + out + cache_read + cache_creation).
    pub tokens: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActivityDoc {
    /// Started-but-unfinished requests, oldest→newest (render reversed).
    pub in_flight: Vec<InFlightDoc>,
    /// Completed entries, newest first, capped at [`ACTIVITY_TAIL`].
    pub completed: Vec<CompletedDoc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InFlightDoc {
    pub id: u64,
    pub method: String,
    pub path: String,
    #[serde(default)]
    pub endpoint: crate::tui::Endpoint,
    pub account: Option<String>,
    pub started_at_ms: u64,
    /// Backend group / served model / per-request effort / fast, filled at
    /// routing time so the in-flight row can show the same metadata badge as a
    /// completed row while running (issue #2 2a). Additive: absent in docs
    /// written before these fields existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fast: bool,
    /// Message-kind classification, known at start time (TUI UI-6 item 1) so
    /// the attached in-flight row shows the same `kind` column as a completed
    /// row. Additive: absent in docs written before this field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// Client identity / tenant attribution / input excerpt, known at start
    /// time, plus the tenant's display name resolved HERE (the fold cannot —
    /// key metadata lives in config), so the running row renders the same
    /// Name column and session/input text as its completed row. Additive:
    /// absent in docs written before these fields existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub excerpt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_name: Option<String>,
    /// Pool of the lane the request was leased from (`.prd/28`), filled at
    /// routing time with `account`. Additive: absent before routing and from
    /// older daemons.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool: Option<String>,
}

// Request dwarfs Note by design (see `tui::activity::CompletedBody`): almost
// every entry is a Request, so the boxed-variant fix would cost an allocation
// per real entry.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CompletedDoc {
    Request {
        /// Activity id — the raw-io correlation key for the raw viewer
        /// (paired with `at_ms` to disambiguate across daemon restarts).
        /// Additive: absent (→ `0` = unknown) in docs from older daemons.
        #[serde(default)]
        id: u64,
        at_ms: u64,
        method: String,
        path: String,
        #[serde(default)]
        endpoint: crate::tui::Endpoint,
        account: Option<String>,
        status: u16,
        duration_ms: u64,
        tokens: Option<TokensDoc>,
        /// API-equivalent USD for this request, including sub-usages. When
        /// `priced` is false only the known subtotal is available. Older
        /// documents may have neither field.
        #[serde(default)]
        cost_usd: f64,
        /// Whether all components have rates. Absent from older documents.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        priced: Option<bool>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        group_rate: bool,
        /// Backend group / served model / reasoning effort (additive: absent
        /// in docs written before these fields existed).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        group: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        /// Optional catalog row for context only; `model` remains the served id.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context_model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        codex_context_window: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        codex_session_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effort: Option<String>,
        /// The Fast tier was in effect (codex, or served Claude fast mode;
        /// `None` =
        /// pre-field replayed history — "unknown"). Additive both ways:
        /// absent (→ `None`) in docs written before this field existed, and
        /// `None` is skipped on the wire so an OLDER attach client's plain
        /// `bool` default still parses.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fast: Option<bool>,
        /// Perf telemetry v1 (additive): millis to first upstream body chunk
        /// and to the first streamed output delta.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ttfb_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ttft_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        gen_ms: Option<u64>,
        /// Upstream stream aborted mid-body. Skipped when false so older
        /// attach clients keep parsing.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        aborted: bool,
        /// Client identity / message kind / input excerpt (TUI UI-3 U1/U2).
        /// Additive: absent in docs written before these fields existed.
        ///
        /// PRIVACY: `excerpt` carries up to 400 chars of PROMPT TEXT into
        /// this document and the persisted request log — the same class of
        /// content the raw-io capture already stores verbatim, behind the
        /// same boundary (loopback-only bind or `proxy.api_key`). The
        /// renderer-side `email_anonymous` masking applies at DRAW time
        /// only; it does not redact this wire field.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        user_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        msg_kind: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        excerpt: Option<String>,
        /// KEYED tenant attribution id (`k-…` / `legacy` / `local`) and its
        /// resolved display name (key name for `k-…`, the bucket id itself
        /// for builtins — same join as `tenant_usage`). Additive: absent in
        /// docs written before these fields existed, and `None` (pre-tenant
        /// replayed history) is skipped on the wire — never coerced.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tenant: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        client_name: Option<String>,
        /// Sub-inferences this request ran under their own model (#278:
        /// advisor / compaction / billed fallback attempt). `tokens` keep the
        /// request's own top-level counters; `cost_usd` includes these, each
        /// at its own model's rates. Additive: omitted when empty, absent in
        /// docs from older daemons.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        sub_usage: Vec<crate::tui::SubUsage>,
        /// The request's price class (#278, #283): which rates `cost_usd`
        /// took. Additive: omitted when standard, absent (= standard) in docs
        /// from older daemons.
        #[serde(
            default,
            skip_serializing_if = "crate::pricing::PriceClass::is_standard"
        )]
        price_class: crate::pricing::PriceClass,
    },
    Note {
        at_ms: u64,
        text: String,
        error: bool,
    },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct TokensDoc {
    #[serde(default, skip_serializing_if = "crate::tui::MissingCounts::is_empty")]
    pub missing: crate::tui::MissingCounts,
    pub input: u64,
    pub output: u64,
    /// Cache-read / cache-write splits, when the upstream reported them.
    /// `None` (absent on the wire) is distinct from `Some(0)` — the TUI detail
    /// row renders unavailable as `—`. Additive: docs written before these
    /// fields existed deserialize as `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_creation: Option<u64>,
    /// [`TokenCounts::cache_creation_extended`] and
    /// [`TokenCounts::web_search_requests`] (#278). Additive, absent when
    /// `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_creation_extended: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_search_requests: Option<u64>,
}

impl From<&TokenCounts> for TokensDoc {
    fn from(t: &TokenCounts) -> Self {
        Self {
            input: t.input,
            output: t.output,
            cache_read: t.cache_read,
            cache_creation: t.cache_creation,
            cache_creation_extended: t.cache_creation_extended,
            web_search_requests: t.web_search_requests,
            missing: t.missing,
        }
    }
}

impl From<&TokensDoc> for TokenCounts {
    fn from(t: &TokensDoc) -> Self {
        Self {
            input: t.input,
            output: t.output,
            cache_read: t.cache_read,
            cache_creation: t.cache_creation,
            cache_creation_extended: t.cache_creation_extended,
            web_search_requests: t.web_search_requests,
            missing: t.missing,
        }
    }
}

impl ModelUsageDoc {
    /// The row's summed counters, for pricing.
    pub fn token_counts(&self) -> TokenCounts {
        TokenCounts {
            input: self.tokens_in,
            output: self.tokens_out,
            cache_read: self.cache_read,
            cache_creation: self.cache_creation,
            cache_creation_extended: self.cache_creation_extended,
            web_search_requests: self.web_search_requests,
            missing: self.missing,
        }
    }
}

impl UsageStatDoc {
    /// The row's summed counters, for pricing.
    pub fn token_counts(&self) -> TokenCounts {
        TokenCounts {
            input: self.tokens_in,
            output: self.tokens_out,
            cache_read: Some(self.cache_read),
            cache_creation: Some(self.cache_creation),
            cache_creation_extended: Some(self.cache_creation_extended),
            web_search_requests: Some(self.web_search_requests),
            missing: self.missing,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogLineDoc {
    pub level: String,
    /// The whole line, for readers that only print it.
    pub text: String,
    /// When it was logged; 0 from a daemon that did not say.
    #[serde(default)]
    pub at_ms: u64,
    /// The parts of `text`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub target: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub message: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fields: Vec<(String, String)>,
    /// Its number since the daemon started; only on `GET /llmux/logs`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
}

impl From<&LogLine> for LogLineDoc {
    fn from(line: &LogLine) -> Self {
        Self {
            level: line.level.to_string(),
            text: line.text(),
            at_ms: epoch_ms(line.at),
            target: line.target.clone(),
            message: line.message.clone(),
            fields: line.fields.clone(),
            seq: None,
        }
    }
}

impl From<&LogLineDoc> for LogLine {
    fn from(doc: &LogLineDoc) -> Self {
        // An older daemon sends `text` only.
        let message = if doc.message.is_empty() {
            doc.text.clone()
        } else {
            doc.message.clone()
        };
        Self {
            level: doc.level.parse().unwrap_or(tracing::Level::INFO),
            at: std::time::UNIX_EPOCH
                .checked_add(std::time::Duration::from_millis(doc.at_ms))
                .unwrap_or(std::time::UNIX_EPOCH),
            target: doc.target.clone(),
            // A daemon from before `ChannelLayer` cleaned its lines.
            message: crate::logging::printable(&message),
            fields: doc.fields.clone(),
        }
    }
}

impl LogLineDoc {
    fn numbered(seq: u64, line: &LogLine) -> Self {
        Self {
            seq: Some(seq),
            ..Self::from(line)
        }
    }
}

/// The same number for as long as this process lives.
fn started_ms() -> u64 {
    static AT: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *AT.get_or_init(crate::proxy::raw_io::now_ms)
}

/// One page of the daemon's log (`GET /llmux/logs?after=N`): the lines
/// numbered `after` or later, oldest first, and the number to ask from next.
/// Another `pid` or `started_ms` than last time means that the daemon was
/// restarted and counts from 0.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogPageDoc {
    pub pid: u32,
    /// When this process first answered: a pid can come back.
    #[serde(default)]
    pub started_ms: u64,
    pub next: u64,
    pub lines: Vec<LogLineDoc>,
}

/// Server-process facts + config-derived display fields for one document.
#[derive(Debug, Clone)]
pub struct DocMeta {
    pub pid: u32,
    pub uptime_secs: u64,
    pub port: u16,
    pub upstream: String,
    pub config_path: Option<String>,
    pub refresh_ahead_secs: u64,
    pub evaluate_tick_secs: u64,
    pub codex: CodexSettingsDoc,
    /// Live grok settings (UI-3 U12), same convention as `codex`.
    pub grok: GrokSettingsDoc,
    /// Live `email_anonymous` display setting (see
    /// [`DashboardDoc::email_anonymous`]).
    pub email_anonymous: bool,
    /// Config `tui_effects`: whether the TUI plays cosmetic animations. See
    /// [`DashboardDoc::tui_effects`].
    pub tui_effects: bool,
    /// Live `tui_theme`. See [`DashboardDoc::tui_theme`].
    pub tui_theme: crate::config::TuiTheme,
    /// Config `tui_gradient` (UI-8). See [`DashboardDoc::tui_gradient`].
    pub tui_gradient: crate::config::TuiGradient,
    /// Config `show_fable_weekly` (fable-usage U9a): whether the TUI renders
    /// the Fable weekly gauge. See [`DashboardDoc::show_fable_weekly`].
    pub show_fable_weekly: bool,
    /// Config `domain_abbrev`: accounts-table domain abbreviations. See
    /// [`DashboardDoc::domain_abbrev`].
    pub domain_abbrev: BTreeMap<String, String>,
    /// Config `quota_display`: quota-gauge fill direction. See
    /// [`DashboardDoc::quota_display`].
    pub quota_display: crate::config::QuotaDisplay,
    /// API-equivalent pricing overrides from `[pricing]` in the live config
    /// (Feature D). Empty = use the built-in default rate table. Threaded here
    /// (rather than into the pure `dashboard_doc` signature) because `DocMeta`
    /// already carries the config-derived display fields the builder needs.
    pub pricing_overrides: HashMap<String, crate::pricing::ModelPrice>,
    /// Live event banners (config `events`), read from the daemon's live
    /// [`crate::proxy::server::AppState::event_banners`] holder. See
    /// [`DashboardDoc::events`].
    pub events: Vec<crate::config::EventBanner>,
    /// Config-editor facts (see [`ConfigFactsDoc`]).
    pub config_facts: ConfigFactsDoc,
    /// Issued client keys (metadata only), from the LIVE registry.
    pub client_keys: Vec<KeyRowDoc>,
    /// Daemon-owned usage-control metadata by account name, from the live
    /// [`crate::proxy::server::AppState::usage_controls`] store. Threaded
    /// through `DocMeta` (like `pricing_overrides`) so `dashboard_doc` stays a
    /// pure function of its inputs. See [`AccountDoc::usage_control`].
    pub usage_controls: HashMap<String, crate::proxy::usage_controls::UsageControlDoc>,
    /// Daemon-learned subscription plan by account name (`.prd/25`), from the
    /// live [`crate::proxy::server::AppState::plans`] store.
    pub plans: HashMap<String, crate::proxy::plans::AccountPlan>,
    /// Config `routing.enabled`: which lanes the pool blocks of the
    /// `accounts` order are built over ([`select::accounts_order`]).
    pub routing_enabled: bool,
    /// The named pools of the live routing (`.prd/28`), for
    /// [`DashboardDoc::pools`].
    pub named_pools: BTreeMap<String, crate::config::PoolConfig>,
}

pub(crate) fn epoch_ms(at: SystemTime) -> u64 {
    at.duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

fn epoch_secs(at: SystemTime) -> u64 {
    at.duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Derive the status word + blocking reason for one account — shared by
/// `/llmux/status` and `/llmux/dashboard` so the wording never
/// drifts between the two documents.
pub(crate) fn account_status_blocked(
    account: &AccountSnapshot,
    snapshot: &PoolSnapshot,
    params: &SelectParams,
    now: SystemTime,
    headers_only: bool,
) -> (&'static str, Option<String>) {
    let cooling = account.cooldown_until.is_some_and(|until| until > now);
    let status = if !account.healthy {
        "auth_failed"
    } else if cooling {
        "cooldown"
    } else if snapshot.is_current(&account.id) {
        "active"
    } else {
        "ok"
    };
    let blocked = select::eligibility(account, params, now, headers_only)
        .map(|reason| select::blocking_reason(account, reason, params, now));
    (status, blocked)
}

fn window_doc(
    window: &Option<crate::scheduler::window::QuotaWindow>,
    now: SystemTime,
) -> Option<WindowDoc> {
    window.map(|w| WindowDoc {
        utilization: w.utilization,
        resets_at: epoch_secs(w.resets_at),
        resets_in_secs: w
            .resets_at
            .duration_since(now)
            .map(|d| d.as_secs())
            .unwrap_or(0),
        fetched_at_ms: epoch_ms(w.fetched_at),
        source: match w.source {
            crate::scheduler::window::WindowSource::Headers => "headers".into(),
            crate::scheduler::window::WindowSource::UsagePoll => "poll".into(),
        },
    })
}

/// Document form of one model-scoped window. Utilization is the RAW window
/// value (same convention as [`window_doc`], which keeps the raw number so the
/// client can compute its own expiry from the reconstruction fields); the
/// account-window docs and this one stay consistent within the dashboard doc.
fn scoped_window_doc(
    scoped: &crate::scheduler::window::ScopedQuotaWindow,
    now: SystemTime,
    threshold: f64,
) -> ScopedWindowDoc {
    ScopedWindowDoc {
        utilization: scoped.window.utilization,
        resets_at: epoch_secs(scoped.window.resets_at),
        resets_in_secs: scoped
            .window
            .resets_at
            .duration_since(now)
            .map(|d| d.as_secs())
            .unwrap_or(0),
        severity: scoped.severity.label().to_string(),
        is_active: scoped.is_active,
        constraining: scoped.is_constraining(now, threshold),
    }
}

/// Build the model-usage rows for the document: the finished aggregation from
/// the hub, with in-flight requests overlaid per model (req11). A model seen
/// only in-flight (no completed request yet) still gets a row so a long active
/// request is visible before it finishes.
///
/// Each completed row carries its own API-equivalent USD cost
/// ([`ModelUsageDoc::cost_usd`], issue #62 S1), computed once here from the
/// row's token parts + the daemon's pricing overrides. The returned total
/// (Feature D) is the **sum of those per-row costs** — the only correct
/// aggregation, since each model carries its own rate. In-flight-only rows
/// have no completed tokens and contribute `0`.
fn model_usage_docs(
    hub: &HubView,
    now: SystemTime,
    pricing_overrides: &HashMap<String, crate::pricing::ModelPrice>,
) -> (Vec<ModelUsageDoc>, f64) {
    let row = |m: &ModelUsage| {
        let mut price_classes = m.classes.shares();
        let cost_usd = crate::pricing::share_quote(
            &m.group,
            &m.model,
            &m.token_counts(),
            &mut price_classes,
            pricing_overrides,
        );
        ModelUsageDoc {
            group: m.group.clone(),
            model: m.model.clone(),
            requests: m.requests,
            ok: m.ok,
            errors: m.errors,
            tokens_in: m.tokens_in,
            tokens_out: m.tokens_out,
            cache_read: m.cache_read,
            cache_creation: m.cache_creation,
            cache_creation_extended: m.cache_creation_extended,
            web_search_requests: m.web_search_requests,
            price_classes,
            last_used_ms: epoch_ms(m.last_used),
            in_flight: 0,
            missing: m.coverage.missing,
            non_inference_requests: m.coverage.non_inference_requests,
            priced: Some(m.coverage.priced(cost_usd)),
            cost_usd: cost_usd.map_or(0.0, |c| c.usd),
            group_rate: cost_usd.is_some_and(|c| c.group_rate),
            accounts: m
                .accounts
                .iter()
                .map(|a| ModelAccountDoc {
                    name: a.name.clone(),
                    requests: a.requests,
                    ok: a.ok,
                    errors: a.errors,
                    tokens_in: a.tokens_in,
                    tokens_out: a.tokens_out,
                })
                .collect(),
            efforts: m
                .efforts
                .iter()
                .map(|c| ModelCountDoc {
                    label: c.label.clone(),
                    requests: c.requests,
                })
                .collect(),
            endpoints: m
                .endpoints
                .iter()
                .map(|c| ModelCountDoc {
                    label: c.label.clone(),
                    requests: c.requests,
                })
                .collect(),
            sub_cost_usd: crate::pricing::aggregate_cost_usd(
                &m.group,
                &m.model,
                &m.sub_tokens,
                &m.sub_classes,
                pricing_overrides,
            ),
        }
    };
    let mut docs: Vec<ModelUsageDoc> = hub.model_usage.iter().map(row).collect();

    // Count in-flight requests per (group, normalized model) — the in-flight
    // entries carry the served identity set at routing time.
    let mut in_flight: BTreeMap<(String, String), u32> = BTreeMap::new();
    for r in &hub.in_flight {
        if let (Some(group), Some(model)) = (&r.group, &r.model) {
            *in_flight
                .entry((group.clone(), normalize_model(model)))
                .or_default() += 1;
        }
    }
    for doc in docs.iter_mut() {
        if let Some(n) = in_flight.remove(&(doc.group.clone(), doc.model.clone())) {
            doc.in_flight = n;
        }
    }
    // Append rows for models that are ONLY in-flight (sorted by the BTreeMap).
    for ((group, model), n) in in_flight {
        docs.push(ModelUsageDoc {
            group,
            model,
            requests: 0,
            ok: 0,
            errors: 0,
            tokens_in: 0,
            tokens_out: 0,
            cache_read: None,
            cache_creation: None,
            cache_creation_extended: None,
            web_search_requests: None,
            price_classes: Vec::new(),
            last_used_ms: epoch_ms(now),
            in_flight: n,
            accounts: Vec::new(),
            efforts: Vec::new(),
            endpoints: Vec::new(),
            // No completed request yet → no accumulated tokens to price.
            // The per-request cost lands on the row once the request finishes.
            cost_usd: 0.0,
            missing: Default::default(),
            non_inference_requests: 0,
            priced: Some(true),
            group_rate: false,
            sub_cost_usd: 0.0,
        });
    }
    // Global total = Σ per-row costs, by construction (in-flight-only rows
    // are 0.0) — the invariant the doc tests pin down.
    let total_cost: f64 = docs.iter().map(|d| d.cost_usd).sum();
    (docs, total_cost)
}

/// Build the windowed heatmap document rows from the hub view (issue #23): one
/// [`WindowedStatsDoc`] per retained window, each carrying every in-window
/// `(group, model, account)` cell. The rows are already sorted by the hub.
fn windowed_docs(hub: &HubView) -> Vec<WindowedStatsDoc> {
    hub.windowed
        .iter()
        .map(|(window, rows)| WindowedStatsDoc {
            window: window.label().to_string(),
            window_secs: window.duration().as_secs(),
            cells: rows
                .iter()
                .map(|r: &WindowedRow| WindowedCellDoc {
                    group: r.group.clone(),
                    model: r.model.clone(),
                    account: r.account.clone(),
                    requests: r.counts.requests,
                    ok: r.counts.ok,
                    errors: r.counts.errors,
                    tokens_in: r.counts.tokens_in,
                    tokens_out: r.counts.tokens_out,
                    cache_read: r.counts.cache_read,
                    cache_creation: r.counts.cache_creation,
                    tokens: r.counts.tokens(),
                })
                .collect(),
        })
        .collect()
}

/// Build the dashboard document — pure over snapshot/hub/totals/params so
/// the shape is unit-testable without a socket.
pub(crate) fn dashboard_doc(
    snapshot: &PoolSnapshot,
    hub: &HubView,
    totals: &UsageTotals,
    params: &SelectParams,
    now: SystemTime,
    meta: &DocMeta,
) -> DashboardDoc {
    let headers_only = select::headers_only_mode(snapshot, params, None, now);
    let order = select::accounts_order(snapshot, params, meta.routing_enabled, now);
    let key_name = |id: &str| -> Option<&str> {
        meta.client_keys
            .iter()
            .find(|k| k.id == id)
            .map(|k| k.name.as_str())
    };
    let accounts: Vec<AccountDoc> = order
        .iter()
        .enumerate()
        .map(|(pos, &idx)| {
            let account = &snapshot.accounts[idx];
            let (status, blocked) =
                account_status_blocked(account, snapshot, params, now, headers_only);
            let cooling = account.cooldown_until.is_some_and(|until| until > now);
            // The account's EFFECTIVE Fable ceiling: per-account override else
            // global — the doc's `constraining` then matches the selector.
            let fable_max = select::effective_limits(account, params).1;
            let lifetime = totals.get(&account.id);
            let session = hub
                .account_totals
                .get(&account.id.0)
                .copied()
                .unwrap_or_default();
            AccountDoc {
                revision: None,
                name: account.id.0.clone(),
                kind: account.credential_kind.to_string(),
                status: status.to_string(),
                order: pos as u64 + 1,
                blocked,
                healthy: account.healthy,
                auth_failure_status: account.auth_failure_status,
                auth_failure: account.auth_failure,
                login_expires_at_ms: account.login_expires_at_ms,
                seven_day: window_doc(&account.seven_day, now),
                fable_weekly: account
                    .fable_weekly()
                    .map(|s| scoped_window_doc(s, now, fable_max)),
                scoped_limits: account
                    .scoped_limits
                    .iter()
                    .map(|s| ScopedLimitDoc {
                        scope_label: s.scope_label.clone(),
                        window: scoped_window_doc(s, now, fable_max),
                    })
                    .collect(),
                cooldown_until: account.cooldown_until.filter(|_| cooling).map(epoch_secs),
                cooldown_source: account.cooldown_source.map(|s| match s {
                    CooldownSource::RetryAfter => "retry_after".to_string(),
                    CooldownSource::Heuristic => "heuristic".to_string(),
                }),
                in_flight: account.in_flight,
                token_expires_at_ms: account.token_expires_at_ms,
                last_refresh_ms: account.last_refresh_ms,
                paused: account.paused,
                limits: (!account.limits.is_empty()).then_some(account.limits),
                pool: Some(account.pool.0.clone()),
                pool_label: Some(account.pool.label(key_name)),
                pool_until: account.lend_until.map(epoch_secs),
                totals: LifetimeTotalsDoc {
                    requests: lifetime.requests,
                    input_tokens: lifetime.input_tokens,
                    output_tokens: lifetime.output_tokens,
                },
                session: SessionTotalsDoc {
                    requests: session.requests,
                    ok: session.ok,
                    errors: session.errors,
                    tokens_in: session.tokens_in,
                    tokens_out: session.tokens_out,
                },
                usage_control: meta.usage_controls.get(&account.id.0).cloned(),
                plan: meta.plans.get(&account.id.0).cloned(),
                auth_history: hub
                    .account_history
                    .get(&account.id.0)
                    .cloned()
                    .unwrap_or_default(),
            }
        })
        .collect();

    // First eligible non-current account in selection order, in the
    // `shared` lane: like the scalar `current`, this describes the global
    // current, never a key's own lane (`.prd/28`; see `is_current`).
    let next_in_line = order
        .iter()
        .map(|&i| &snapshot.accounts[i])
        .filter(|a| a.pool.is_shared())
        .filter(|a| !snapshot.is_current(&a.id))
        .find(|a| select::eligibility(a, params, now, headers_only).is_none())
        .map(|a| a.id.0.clone());
    let tick = meta.evaluate_tick_secs.max(1);
    let scheduler = SchedulerDoc {
        last_switch: hub.last_switch.as_ref().map(|s| LastSwitchDoc {
            from: s.from.clone(),
            to: s.to.clone(),
            reason: s.reason.clone(),
            at_ms: epoch_ms(s.at),
        }),
        next_in_line,
        next_eval_in_secs: tick - (meta.uptime_secs % tick),
    };

    let mut poller: Vec<PollerDoc> = hub
        .poll_health
        .iter()
        .map(|(account, health)| PollerDoc {
            account: account.clone(),
            last_ok_ms: health.last_ok.map(epoch_ms),
            consecutive_failures: health.consecutive_failures,
            next_at_ms: epoch_ms(health.next_at),
        })
        .collect();
    poller.sort_by(|a, b| a.account.cmp(&b.account));

    let in_flight_total: u32 = snapshot.accounts.iter().map(|a| a.in_flight).sum();
    let activity = ActivityDoc {
        in_flight: hub
            .in_flight
            .iter()
            .map(|r| InFlightDoc {
                id: r.id,
                method: r.method.clone(),
                path: r.path.clone(),
                endpoint: r.endpoint,
                account: r.account.clone(),
                started_at_ms: epoch_ms(r.started_at),
                group: r.group.clone(),
                model: r.model.clone(),
                effort: r.effort.clone(),
                fast: r.fast,
                kind: r.kind.clone(),
                // Identity + input, known since the start event, so the
                // RUNNING row renders the same Name / session / input cells
                // as the completed row it becomes (activity in-flight
                // identity). The name join happens HERE for the same reason
                // it does for completed rows: key metadata lives in config.
                user_id: r.user_id.clone(),
                codex_session_id: r.codex_session_id.clone(),
                tenant: r.tenant.clone(),
                excerpt: r.excerpt.clone(),
                client_name: resolve_client_name(r.tenant.as_ref(), &meta.client_keys),
                pool: r.pool.clone(),
            })
            .collect(),
        completed: hub
            .completed
            .iter()
            .take(ACTIVITY_TAIL)
            .map(|entry| match &entry.body {
                CompletedBody::Request {
                    id,
                    method,
                    path,
                    endpoint,
                    account,
                    status,
                    duration,
                    tokens,
                    group,
                    model,
                    context_model,
                    codex_context_window,
                    codex_session_id,
                    effort,
                    fast,
                    ttfb_ms,
                    ttft_ms,
                    gen_ms,
                    aborted,
                    user_id,
                    kind,
                    excerpt,
                    tenant,
                    // Fold-time name is always None (no key metadata at the
                    // fold) — the doc resolves it below from `meta`.
                    client_name: _,
                    sub_usage,
                    price_class,
                    price,
                } => {
                    // Preserve a replayed request's original quote. Legacy rows
                    // without one still price from their recorded counters.
                    let quote = price.unwrap_or_else(|| {
                        activity_price(
                            group.as_deref(),
                            model.as_deref(),
                            tokens.as_ref(),
                            *price_class,
                            sub_usage,
                            &meta.pricing_overrides,
                        )
                    });
                    CompletedDoc::Request {
                        id: *id,
                        at_ms: epoch_ms(entry.at),
                        method: method.clone(),
                        path: path.clone(),
                        endpoint: *endpoint,
                        account: account.clone(),
                        status: *status,
                        duration_ms: u64::try_from(duration.as_millis()).unwrap_or(u64::MAX),
                        tokens: tokens.as_ref().map(TokensDoc::from),
                        cost_usd: quote.usd,
                        priced: Some(quote.priced),
                        group_rate: quote.group_rate,
                        group: group.clone(),
                        model: model.clone(),
                        context_model: context_model.clone(),
                        codex_context_window: *codex_context_window,
                        codex_session_id: codex_session_id.clone(),
                        effort: effort.clone(),
                        fast: *fast,
                        ttfb_ms: *ttfb_ms,
                        ttft_ms: *ttft_ms,
                        gen_ms: *gen_ms,
                        aborted: *aborted,
                        user_id: user_id.clone(),
                        msg_kind: kind.clone(),
                        excerpt: excerpt.clone(),
                        tenant: tenant.clone(),
                        // Per-row client name (activity Name column) — the same
                        // join as `tenant_usage` below and as the in-flight rows
                        // above.
                        client_name: resolve_client_name(tenant.as_ref(), &meta.client_keys),
                        sub_usage: sub_usage.clone(),
                        price_class: *price_class,
                    }
                }
                CompletedBody::Note { text, error } => CompletedDoc::Note {
                    at_ms: epoch_ms(entry.at),
                    text: text.clone(),
                    error: *error,
                },
            })
            .collect(),
    };

    // Build model rows once; the builder also returns the global cost as the
    // sum of each completed row's per-model cost (Feature D).
    let (model_usage, total_cost_usd) = model_usage_docs(hub, now, &meta.pricing_overrides);

    // The same lookup supplies the subtotal and evidence for estimating older
    // history. A row with no inference needs no rate to be a complete zero.
    let usage_stats: Vec<UsageStatDoc> = hub
        .usage_stats
        .iter()
        .map(|r| {
            let mut price_classes = r.price_classes.clone();
            let cost = crate::pricing::share_quote(
                &r.group,
                &r.model,
                &r.token_counts(),
                &mut price_classes,
                &meta.pricing_overrides,
            );
            UsageStatDoc {
                rate_known: Some(cost.is_some()),
                priced: r.non_inference_only || (cost.is_some() && r.missing.is_empty()),
                cost_usd: cost.map_or(0.0, |c| c.usd),
                group_rate: cost.is_some_and(|c| c.group_rate),
                price_classes,
                ..r.clone()
            }
        })
        .collect();

    // Client summaries are already priced, including requests outside the ring.
    let client_usage = hub
        .client_usage
        .iter()
        .map(|c| {
            let totals = &c.stats.totals;
            ClientUsageDoc {
                client: c.client.clone(),
                requests: totals.requests,
                ok: totals.ok,
                errors: totals.errors,
                tokens_in: totals.tokens_in,
                tokens_out: totals.tokens_out,
                cost_usd: c.stats.cost_usd,
                priced: Some(!c.stats.incomplete),
                group_rate: c.stats.group_rate,
                last_seen_ms: c.stats.last_ms,
            }
        })
        .collect();

    // Per-tenant rows (multi-tenant #22): join the hub's aggregates with the
    // key metadata (names/emails) and price each model cell — same rate path
    // as the model-usage rows, overrides included. Builtin buckets
    // (`local`/`legacy`/`unknown`) name themselves.
    let mut tenant_usage: Vec<TenantUsageDoc> = hub
        .tenant_stats
        .iter()
        .map(|(id, t)| {
            let key = meta.client_keys.iter().find(|k| &k.id == id);
            let mut models: Vec<TenantModelDoc> = t
                .models
                .iter()
                .map(|((group, model), cell)| {
                    TenantModelDoc::from_usage(
                        (group.clone(), model.clone()),
                        cell.requests,
                        cell.token_counts(),
                        None,
                        cell.coverage,
                        &cell.classes,
                        &meta.pricing_overrides,
                    )
                })
                .collect();
            models.sort_by(|a, b| {
                (b.tokens_in + b.tokens_out + b.cache_read + b.cache_creation)
                    .cmp(&(a.tokens_in + a.tokens_out + a.cache_read + a.cache_creation))
            });
            TenantUsageDoc {
                tenant: id.clone(),
                name: key.map(|k| k.name.clone()).unwrap_or_else(|| id.clone()),
                email: key.and_then(|k| k.email.clone()),
                requests: t.totals.requests,
                ok: t.totals.ok,
                errors: t.totals.errors,
                tokens_in: t.totals.tokens_in,
                tokens_out: t.totals.tokens_out,
                cost_usd: models.iter().map(|m| m.cost_usd).sum(),
                missing: t.missing,
                priced: !t.unattributed_inference && models.iter().all(|m| m.priced),
                group_rate: models.iter().any(|m| m.group_rate),
                first_ms: t.first_ms,
                last_ms: t.last_ms,
                models,
            }
        })
        .collect();
    tenant_usage.sort_by(|a, b| {
        b.requests
            .cmp(&a.requests)
            .then((b.tokens_in + b.tokens_out).cmp(&(a.tokens_in + a.tokens_out)))
            .then(a.tenant.cmp(&b.tenant))
    });

    DashboardDoc {
        guarded_writes: false,
        version: crate::build_info::version_string(),
        pid: meta.pid,
        uptime_secs: meta.uptime_secs,
        port: meta.port,
        current: snapshot.representative_current().map(|c| c.0.clone()),
        current_by_group: snapshot
            .current_by_group()
            .map(|(group, id)| (group.as_str().to_string(), id.0.clone()))
            .collect(),
        current_by_lane: snapshot
            .current_by_lane()
            .map(|(lane, id)| (lane, id.0.clone()))
            .collect(),
        pools: pool_docs(snapshot, &meta.named_pools),
        upstream: meta.upstream.clone(),
        config_facts: meta.config_facts.clone(),
        config_path: meta.config_path.clone(),
        select_params: SelectParamsDoc::from(params),
        refresh_ahead_secs: meta.refresh_ahead_secs,
        evaluate_tick_secs: meta.evaluate_tick_secs,
        accounts,
        scheduler,
        poller,
        totals: GlobalTotalsDoc {
            requests: hub.global_totals.requests,
            ok: hub.global_totals.ok,
            errors: hub.global_totals.errors,
            tokens_in: hub.global_totals.tokens_in,
            tokens_out: hub.global_totals.tokens_out,
            rpm_5m: hub.rpm_5m,
            in_flight: in_flight_total,
            cost_usd: total_cost_usd,
            // Tenant coverage includes dispatched work without a model row.
            priced: Some(
                tenant_usage.iter().all(|row| row.priced)
                    && model_usage.iter().all(|row| row.priced == Some(true)),
            ),
            group_rate: model_usage.iter().any(|row| row.group_rate),
        },
        model_usage,
        client_usage,
        tenant_usage,
        client_keys: meta.client_keys.clone(),
        windowed: windowed_docs(hub),
        activity,
        history_loading: hub.history_loading,
        health: Some(HealthDoc {
            requests: hub.health.requests,
            errors: hub.health.errors,
            s429: hub.health.s429,
            s401: hub.health.s401,
            s5xx: hub.health.s5xx,
        }),
        session_labels: hub
            .session_labels
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
        logs: hub.logs.iter().map(LogLineDoc::from).collect(),
        codex: meta.codex.clone(),
        grok: meta.grok.clone(),
        daily_usage: hub.daily_usage.clone(),
        daily_perf: hub.daily_perf.clone(),
        calendar_day: Some(hub.calendar_day),
        usage_stats,
        email_anonymous: meta.email_anonymous,
        tui_effects: meta.tui_effects,
        tui_theme: Some(meta.tui_theme),
        tui_gradient: meta.tui_gradient.clone(),
        show_fable_weekly: meta.show_fable_weekly,
        domain_abbrev: meta.domain_abbrev.clone(),
        quota_display: meta.quota_display,
        // Canonical label wording (issue #62 S2) — constant per build, not
        // state-derived; `Default` IS the canonical set.
        data_quality: DataQualityDoc::default(),
        // Live event banners (config `events`), read from the daemon's live
        // holder in `build_doc`; carried so both TUI backends render them.
        events: meta.events.clone(),
    }
}

/// Build the document from live server state — what `GET /llmux/dashboard`
/// serves and what the local TUI renders each frame.
/// Display metadata for every issued client key — NEVER the secret or digest.
/// Shared by the dashboard document and the keys-usage endpoint so both render
/// the same names/emails against the same attribution ids.
pub fn key_row_docs(state: &AppState) -> Vec<KeyRowDoc> {
    state
        .keys
        .list()
        .iter()
        .map(|k| KeyRowDoc {
            id: k.id.clone(),
            name: k.name.clone(),
            email: k.email.clone(),
            kind: k.role().to_owned(),
            key_prefix: k.key_prefix.clone(),
            suspended: k.suspended,
            created_at_ms: k.created_at_ms,
            revoked_at_ms: k.revoked_at_ms,
            retired_secret: state.keys.retired_use(&k.id),
        })
        .collect()
}

pub(crate) fn build_doc(state: &AppState, now: SystemTime) -> DashboardDoc {
    let (snapshot, mut revisions) = state.pool.control_snapshot();
    let params = state.select_params();
    let hub = state.hub.view(now);
    let codex_shape = state.codex.shape();
    let grok_shape = state.grok.shape();
    let routing_enabled = state
        .settings_live
        .routing_enabled
        .load(std::sync::atomic::Ordering::Relaxed);
    let meta = DocMeta {
        pid: std::process::id(),
        client_keys: key_row_docs(state),
        routing_enabled,
        named_pools: state.pool_routing.get().named.clone(),
        uptime_secs: state.started.elapsed().as_secs(),
        port: state.bound_port.load(std::sync::atomic::Ordering::Relaxed),
        upstream: state.config.upstream.clone(),
        config_facts: ConfigFactsDoc {
            routing_enabled,
            routing_default_group: state.config.routing.default_group.clone(),
            routing_on_empty_group: state.config.routing.on_empty_group.clone(),
            raw_io_enabled: state
                .settings_live
                .raw_io_enabled
                .load(std::sync::atomic::Ordering::Relaxed),
            raw_io_retention_days: state.config.raw_io.retention_days,
            raw_io_max_body_bytes: state.config.raw_io.max_body_bytes as u64,
            gradient_speed: state.config.tui_gradient.speed,
            codex_upstream: state.config.codex.upstream.clone(),
            proxy_max_request_bytes: state.config.proxy.max_request_bytes as u64,
            raw_io_bytes: persist_file_sizes(
                state.raw_io_path.as_deref(),
                state.activity_log_path.as_deref(),
            )
            .0,
            activity_log_bytes: persist_file_sizes(
                state.raw_io_path.as_deref(),
                state.activity_log_path.as_deref(),
            )
            .1,
        },
        config_path: state.config_path.as_ref().map(|p| p.display().to_string()),
        refresh_ahead_secs: state.config.scheduler.refresh_ahead_secs,
        evaluate_tick_secs: EVALUATE_TICK.as_secs(),
        codex: CodexSettingsDoc {
            available: snapshot
                .accounts
                .iter()
                .any(|a| a.group == crate::routing::BackendGroup::Codex),
            fast: codex_shape.fast,
            model: codex_shape.model,
            effort: codex_shape.effort,
        },
        grok: GrokSettingsDoc {
            available: snapshot
                .accounts
                .iter()
                .any(|a| a.group == crate::routing::BackendGroup::Grok),
            model: grok_shape.model,
            effort: grok_shape.effort,
        },
        // Always render with the same loaded rates as live and replayed folds.
        pricing_overrides: state.hub.pricing_overrides.clone(),
        // Live atomic, not the config snapshot: a `POST /llmux/settings` flip
        // must reflect on the very next frame/poll without restart.
        email_anonymous: state
            .email_anonymous
            .load(std::sync::atomic::Ordering::Relaxed),
        // Config-file display gate, same convention as show_fable_weekly: no
        // runtime toggle / endpoint, so read the loaded config snapshot.
        tui_effects: state
            .settings_live
            .tui_effects
            .load(std::sync::atomic::Ordering::Relaxed),
        tui_theme: state.settings_live.tui_theme(),
        tui_gradient: state.config.tui_gradient.clone(),
        // Config-file gate (fable-usage U9a). No runtime toggle / endpoint by
        // design — a default-ON config field is the whole TUI-side ask — so
        // this reads the loaded config snapshot directly.
        show_fable_weekly: state
            .settings_live
            .show_fable_weekly
            .load(std::sync::atomic::Ordering::Relaxed),
        // Config-file display settings, same convention as show_fable_weekly:
        // no runtime endpoint; the TUI `u` key overrides quota_display locally.
        domain_abbrev: state.config.domain_abbrev.clone(),
        quota_display: state.settings_live.quota_display(),
        // Live event holder, not the config snapshot: a `POST /llmux/events`
        // must reflect on the very next frame/poll without restart.
        events: state
            .event_banners
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone(),
        // Live store, not a config snapshot: a refresh/redemption must show up
        // on the very next frame/poll.
        usage_controls: state.usage_controls.all(),
        plans: state.plans.all(),
    };
    let mut doc = dashboard_doc(&snapshot, &hub, &state.totals, &params, now, &meta);
    doc.guarded_writes = true;
    for row in &mut doc.accounts {
        row.revision = revisions.remove(&row.name);
    }
    doc
}

#[cfg(test)]
mod tests {
    /// The proxy logs a request without an answer itself. Every other error
    /// is logged here, or nowhere.
    #[test]
    fn a_failure_the_proxy_has_logged_is_not_logged_again() {
        use tracing_subscriber::layer::SubscriberExt;
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let subscriber = tracing_subscriber::registry().with(crate::logging::ChannelLayer::new(tx));
        let error = |message: String| ActivityEvent::Error {
            context: Some("upstream".into()),
            message,
        };
        tracing::subscriber::with_default(subscriber, || {
            for message in [
                format!("{} claude:a: no route", crate::proxy::forward::NO_ANSWER),
                "429 from claude:a: slow down".into(),
            ] {
                trace_event(&error(message), Default::default());
            }
        });
        let line = rx.try_recv().expect("the refusal");
        assert_eq!(line.field("error"), Some("429 from claude:a: slow down"));
        assert!(rx.try_recv().is_err(), "one line only");
    }

    /// A daemon from before the parts were sent has a level and one text.
    #[test]
    fn a_log_line_of_an_older_daemon_keeps_its_text() {
        let old = r#"{"level":"WARN","text":"llmux::auth: refresh failed\u001b[2J n=3"}"#;
        let doc: LogLineDoc = serde_json::from_str(old).expect("the old shape");
        let line = LogLine::from(&doc);
        assert_eq!(line.level, tracing::Level::WARN);
        assert_eq!(line.text(), "llmux::auth: refresh failed [2J n=3");
    }

    #[test]
    fn daily_perf_doc_wire_round_trip_preserves_every_field() {
        // Attach parity (perf telemetry v1): the perf rows an attach client
        // parses must be exactly what the daemon serialized — including the
        // three-state `fast` (None must survive, never collapse to false).
        let rows = vec![
            super::DailyPerfDoc {
                day: 20_600,
                group: "codex".into(),
                model: "gpt-5.5".into(),
                fast: None,
                requests: 3,
                ok: 2,
                errors: 1,
                tps_n: 2,
                output_tokens: 100,
                e2e_ms: 2_000,
                measured_n: 1,
                measured_output: 60,
                post_ttft_ms: 500,
                ttfb_n: 2,
                ttfb_ms_sum: 240,
            },
            super::DailyPerfDoc {
                fast: Some(true),
                ..{
                    let mut r = super::DailyPerfDoc {
                        day: 20_601,
                        group: "claude".into(),
                        model: "opus".into(),
                        fast: Some(false),
                        requests: 1,
                        ok: 1,
                        errors: 0,
                        tps_n: 1,
                        output_tokens: 10,
                        e2e_ms: 100,
                        measured_n: 0,
                        measured_output: 0,
                        post_ttft_ms: 0,
                        ttfb_n: 0,
                        ttfb_ms_sum: 0,
                    };
                    r.fast = Some(true);
                    r
                }
            },
        ];
        let json = serde_json::to_string(&rows).expect("serialize");
        let parsed: Vec<super::DailyPerfDoc> = serde_json::from_str(&json).expect("parse");
        assert_eq!(rows, parsed, "wire round-trip is lossless");
        assert_eq!(parsed[0].fast, None, "unknown fast survives the wire");
    }

    use super::*;
    use crate::config::{AccountConfig, AccountCredential};
    use crate::scheduler::headers::{ParsedRateLimitHeaders, WindowReading};
    use crate::scheduler::{AccountId, AccountPool};
    use crate::tui::activity::UNKNOWN_CLIENT;

    const NOW_SECS: u64 = 1_000_000;

    fn now() -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(NOW_SECS)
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

    fn meta() -> DocMeta {
        DocMeta {
            client_keys: Vec::new(),
            routing_enabled: true,
            named_pools: BTreeMap::new(),
            usage_controls: HashMap::new(),
            plans: HashMap::new(),
            grok: GrokSettingsDoc::default(),
            pid: 4321,
            uptime_secs: 130,
            port: 3456,
            upstream: "https://api.anthropic.com".into(),
            config_facts: Default::default(),
            config_path: Some("/tmp/llmux.json".into()),
            refresh_ahead_secs: 7 * 3600,
            evaluate_tick_secs: 60,
            codex: CodexSettingsDoc {
                available: true,
                fast: false,
                model: "gpt-5.5".into(),
                effort: None,
            },
            pricing_overrides: HashMap::new(),
            email_anonymous: false,
            tui_effects: true,
            tui_theme: crate::config::TuiTheme::New,
            tui_gradient: crate::config::TuiGradient::default(),
            show_fable_weekly: true,
            domain_abbrev: crate::config::default_domain_abbrev(),
            quota_display: crate::config::QuotaDisplay::Used,
            events: Vec::new(),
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

    /// Hub fed with a realistic event sequence: request lifecycle, a switch,
    /// a usage poll, and a tracing line.
    fn seeded_hub() -> DashboardHub {
        seed(DashboardHub::default())
    }

    fn seed(hub: DashboardHub) -> DashboardHub {
        hub.apply_event(
            ActivityEvent::AccountSwitched {
                from: None,
                to: "a".into(),
                reason: Some("initial selection".into()),
            },
            now() - Duration::from_secs(90),
        );
        hub.apply_event(
            ActivityEvent::RequestStarted {
                id: 1,
                method: "POST".into(),
                path: "/v1/messages".into(),
                endpoint: crate::tui::Endpoint::Anthropic,
                kind: None,
                user_id: None,
                codex_session_id: None,
                tenant: None,
                excerpt: None,
            },
            now() - Duration::from_secs(60),
        );
        hub.apply_event(
            ActivityEvent::RequestFinished {
                id: 1,
                method: "POST".into(),
                path: "/v1/messages".into(),
                endpoint: crate::tui::Endpoint::Anthropic,
                account: Some("a".into()),
                pool: None,
                status: 200,
                duration: Duration::from_millis(1_400),
                tokens: Some(TokenCounts {
                    missing: Default::default(),
                    input: 700,
                    output: 300,
                    cache_read: Some(120),
                    cache_creation: None,
                    cache_creation_extended: None,
                    web_search_requests: None,
                }),
                group: Some("codex".into()),
                model: Some("gpt-5.5".into()),
                context_model: None,
                codex_context_window: None,
                codex_session_id: None,
                effort: Some("high".into()),
                fast: Some(true),
                ttfb_ms: None,
                ttft_ms: None,
                gen_ms: None,
                aborted: false,
                user_id: Some("acct_seed".into()),
                kind: None,
                excerpt: None,
                tenant: None,
                sub_usage: Vec::new(),
                price_class: crate::pricing::PriceClass::STANDARD,
            },
            now() - Duration::from_secs(58),
        );
        hub.apply_event(
            ActivityEvent::RequestStarted {
                id: 2,
                method: "POST".into(),
                path: "/v1/messages".into(),
                endpoint: crate::tui::Endpoint::Anthropic,
                kind: None,
                user_id: None,
                codex_session_id: None,
                tenant: None,
                excerpt: None,
            },
            now() - Duration::from_secs(3),
        );
        // In-flight request routed to the same codex model — exercises the
        // per-model in-flight overlay (req11).
        hub.apply_event(
            ActivityEvent::RequestRouted {
                id: 2,
                account: "a".into(),
                group: Some("codex".into()),
                model: Some("gpt-5.5".into()),
                effort: Some("xhigh".into()),
                fast: true,
                pool: None,
            },
            now() - Duration::from_secs(2),
        );
        hub.apply_event(
            ActivityEvent::UsagePolled {
                account: "a".into(),
                generation: 0,
                ok: true,
                consecutive_failures: 0,
                next_in: Duration::from_secs(300),
            },
            now() - Duration::from_secs(10),
        );
        hub.push_log(LogLine {
            level: tracing::Level::INFO,
            at: now(),
            target: "proxy".into(),
            message: "proxy listening".into(),
            fields: Vec::new(),
        });
        hub
    }

    fn seeded_doc() -> DashboardDoc {
        let pool = AccountPool::new(&[oauth_account("a"), oauth_account("b")]);
        pool.evaluate(None, &params(), now());
        pool.record_headers(
            &AccountId("a".into()),
            &ParsedRateLimitHeaders {
                seven_day: Some(WindowReading {
                    utilization: 0.42,
                    resets_at: now() + Duration::from_secs(86_400),
                }),
                ..Default::default()
            },
            now(),
        );
        pool.record_429(
            &AccountId("b".into()),
            Some(Duration::from_secs(120)),
            now(),
        );
        let totals = UsageTotals::default();
        totals.record(&AccountId("a".into()), 1, 700, 300);
        let hub = seeded_hub();
        dashboard_doc(
            &pool.snapshot(),
            &hub.view(now()),
            &totals,
            &params(),
            now(),
            &meta(),
        )
    }

    // ---- pools (`.prd/28` W18 read surfaces) ----

    /// A pool with every pool kind: `a` global and current, `k` and `k2` in
    /// key `k-1`'s pool (`k` lent until a fixed end), `t1`..`t3` in the
    /// round-robin pool `team`. Every lane is evaluated (the team lane's
    /// round-robin starts at `t1`), then `t1` crosses its ceiling, so the
    /// lane's next pick rotates to `t2` in roster order although `t3` resets
    /// sooner and ranks first.
    fn pooled() -> (AccountPool, DocMeta) {
        let pool = AccountPool::new(&[
            oauth_account("a"),
            oauth_account("k"),
            oauth_account("k2"),
            oauth_account("t1"),
            oauth_account("t2"),
            oauth_account("t3"),
        ]);
        let mut named = BTreeMap::new();
        named.insert(
            "team".to_string(),
            crate::config::PoolConfig {
                mode: Some(crate::config::SchedulerMode::RoundRobin),
            },
        );
        let entry = |pool: &str, until: Option<u64>| crate::config::AccountPool {
            pool: pool.to_string(),
            until,
            until_source: None,
        };
        let assigned: BTreeMap<String, crate::config::AccountPool> = [
            ("k", entry("key:k-1", Some(NOW_SECS + 7_200))),
            ("k2", entry("key:k-1", None)),
            ("t1", entry("team", None)),
            ("t2", entry("team", None)),
            ("t3", entry("team", None)),
        ]
        .into_iter()
        .map(|(name, entry)| (name.to_string(), entry))
        .collect();
        let live: std::collections::BTreeSet<String> = ["k-1".to_string()].into_iter().collect();
        pool.apply_pools(&named, &assigned, &live);
        // Readings: in `team`, `t3` resets soonest (rank would pick it).
        for (name, util, resets_in) in [
            ("a", 0.2, 400_000),
            ("k", 0.2, 300_000),
            ("k2", 0.2, 500_000),
            ("t1", 0.2, 200_000),
            ("t2", 0.2, 600_000),
            ("t3", 0.2, 100_000),
        ] {
            pool.record_headers(
                &AccountId(name.into()),
                &ParsedRateLimitHeaders {
                    seven_day: Some(WindowReading {
                        utilization: util,
                        resets_at: now() + Duration::from_secs(resets_in),
                    }),
                    ..Default::default()
                },
                now(),
            );
        }
        let team = crate::scheduler::Lane::new(
            Some(crate::routing::BackendGroup::Claude),
            crate::scheduler::PoolId("team".into()),
        );
        for lane in pool.snapshot().lanes(true) {
            pool.evaluate_in(&lane, &params(), now(), select::RequestScope::NonFable);
        }
        assert_eq!(
            pool.snapshot()
                .current_in(&team, select::RequestScope::NonFable)
                .map(|id| id.0.as_str()),
            Some("t1"),
            "round-robin starts at the roster's first member"
        );
        // Spend the team lane's current.
        pool.record_headers(
            &AccountId("t1".into()),
            &ParsedRateLimitHeaders {
                seven_day: Some(WindowReading {
                    utilization: 0.995,
                    resets_at: now() + Duration::from_secs(200_000),
                }),
                ..Default::default()
            },
            now() + Duration::from_secs(1),
        );
        let mut meta = meta();
        meta.named_pools = named;
        meta.client_keys = vec![KeyRowDoc {
            id: "k-1".into(),
            name: "Z".into(),
            email: None,
            kind: "default".into(),
            key_prefix: "lmk-test".into(),
            suspended: false,
            created_at_ms: 1,
            revoked_at_ms: None,
            retired_secret: None,
        }];
        (pool, meta)
    }

    fn pooled_doc(pool: &AccountPool, meta: &DocMeta) -> DashboardDoc {
        dashboard_doc(
            &pool.snapshot(),
            &seeded_hub().view(now()),
            &UsageTotals::default(),
            &params(),
            now(),
            meta,
        )
    }

    /// The `accounts` names of both documents for `pool`, plus the live
    /// snapshot they were built from.
    fn both_orders(pool: &AccountPool, meta: &DocMeta) -> (Vec<String>, Vec<String>) {
        let snapshot = pool.snapshot();
        let doc = dashboard_doc(
            &snapshot,
            &seeded_hub().view(now()),
            &UsageTotals::default(),
            &params(),
            now(),
            meta,
        );
        let status = crate::proxy::server::status_json(
            &snapshot,
            &UsageTotals::default(),
            &params(),
            now(),
            &crate::proxy::server::ServerMeta {
                pid: 1,
                uptime_secs: 0,
                port: 3456,
                email_anonymous: false,
                usage_controls: Default::default(),
                plans: Default::default(),
                routing_enabled: true,
                key_names: Default::default(),
            },
        );
        let doc_names = doc.accounts.iter().map(|a| a.name.clone()).collect();
        let status_names = status["accounts"]
            .as_array()
            .expect("accounts")
            .iter()
            .map(|a| a["name"].as_str().expect("name").to_string())
            .collect();
        (doc_names, status_names)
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

    fn evaluate_every_lane(pool: &AccountPool) {
        for lane in pool.snapshot().lanes(true) {
            pool.evaluate_in(&lane, &params(), now(), select::RequestScope::NonFable);
        }
    }

    /// Without pools nothing moves: the status and dashboard `accounts`
    /// order is the single selection order of before (each group's current
    /// first, then eligible by rank), not per-lane blocks, and the TUI's
    /// next-pick sort is the per-group order of before.
    #[test]
    fn without_pools_the_accounts_order_is_the_legacy_selection_order() {
        use crate::tui::triage::AccountSort;
        let pool = AccountPool::new(&[
            oauth_account("c1"),
            oauth_account("c2"),
            codex_account("x1"),
            grok_account("g1"),
        ]);
        evaluate_every_lane(&pool);
        let live = pool.snapshot();
        let names = |snapshot: &PoolSnapshot, order: Vec<usize>| -> Vec<String> {
            order
                .into_iter()
                .map(|i| snapshot.accounts[i].id.0.clone())
                .collect()
        };
        let legacy = names(&live, select::selection_order(&live, &params(), now()));
        assert_eq!(legacy, vec!["c1", "x1", "g1", "c2"], "currents first");
        let (doc, status) = both_orders(&pool, &meta());
        assert_eq!(doc, legacy);
        assert_eq!(status, legacy);
        // The TUI's next-pick sort: per group, the group's own order.
        let per_group: Vec<String> = crate::routing::BackendGroup::ALL
            .iter()
            .flat_map(|&g| {
                names(
                    &live,
                    select::lane_selection_order(
                        &live,
                        &params(),
                        &crate::scheduler::Lane::shared(Some(g)),
                        now(),
                    ),
                )
            })
            .collect();
        let view = crate::tui::view::DashboardView::from_doc(&pooled_doc(&pool, &meta()));
        assert_eq!(
            names(&view.snapshot, view.display_order(AccountSort::Next, now())),
            per_group
        );
    }

    /// With a key pool: the `shared` members in the single selection order,
    /// then the key lane's block, headed by what that lane's selector picks.
    #[test]
    fn with_a_key_pool_the_shared_block_keeps_the_legacy_order() {
        let pool = AccountPool::new(&[
            oauth_account("k1"),
            oauth_account("c1"),
            codex_account("x1"),
            oauth_account("k2"),
            oauth_account("c2"),
        ]);
        let entry = || crate::config::AccountPool {
            pool: "key:k-1".into(),
            until: None,
            until_source: None,
        };
        let assigned: BTreeMap<String, crate::config::AccountPool> =
            [("k1".to_string(), entry()), ("k2".to_string(), entry())]
                .into_iter()
                .collect();
        let live_keys: std::collections::BTreeSet<String> =
            ["k-1".to_string()].into_iter().collect();
        pool.apply_pools(&BTreeMap::new(), &assigned, &live_keys);
        // k2 resets sooner: the key lane's selector picks it over k1.
        for (name, resets_in) in [("k1", 600_000), ("k2", 100_000)] {
            pool.record_headers(
                &AccountId(name.into()),
                &ParsedRateLimitHeaders {
                    seven_day: Some(WindowReading {
                        utilization: 0.2,
                        resets_at: now() + Duration::from_secs(resets_in),
                    }),
                    ..Default::default()
                },
                now(),
            );
        }
        evaluate_every_lane(&pool);
        let live = pool.snapshot();
        let shared_legacy: Vec<String> = select::selection_order(&live, &params(), now())
            .into_iter()
            .map(|i| &live.accounts[i])
            .filter(|a| a.pool.is_shared())
            .map(|a| a.id.0.clone())
            .collect();
        assert_eq!(shared_legacy, vec!["c1", "x1", "c2"]);
        let lane = crate::scheduler::Lane::new(
            Some(crate::routing::BackendGroup::Claude),
            crate::scheduler::PoolId::for_key("k-1"),
        );
        let head = match select::pick_in(
            &live,
            &params(),
            &lane,
            now(),
            select::RequestScope::NonFable,
        ) {
            select::Decision::Stay => live
                .current_in(&lane, select::RequestScope::NonFable)
                .expect("lane current")
                .0
                .clone(),
            select::Decision::Switch { to } => to.0,
            select::Decision::Exhausted { .. } => panic!("the key lane can serve"),
        };
        assert_eq!(head, "k2");
        let expected: Vec<String> = shared_legacy
            .into_iter()
            .chain([head, "k1".to_string()])
            .collect();
        let (doc, status) = both_orders(&pool, &meta());
        assert_eq!(doc, expected);
        assert_eq!(status, expected);
    }

    /// The dashboard document carries what `/llmux/status` does: each
    /// account's pool, label and loan end, every lane's current and the pool
    /// list with modes; `current` / `current_by_group` stay the `shared` lane
    /// and `next_in_line` describes the global current only.
    #[test]
    fn dashboard_doc_carries_pools_labels_loan_ends_and_lane_currents() {
        let (pool, meta) = pooled();
        let doc = pooled_doc(&pool, &meta);
        let account = |name: &str| {
            doc.accounts
                .iter()
                .find(|a| a.name == name)
                .unwrap_or_else(|| panic!("{name}"))
        };
        assert_eq!(account("a").pool.as_deref(), Some("shared"));
        assert_eq!(account("a").pool_label.as_deref(), Some("global"));
        assert_eq!(account("k").pool.as_deref(), Some("key:k-1"));
        assert_eq!(account("k").pool_label.as_deref(), Some("Z"));
        assert_eq!(account("k").pool_until, Some(NOW_SECS + 7_200));
        assert_eq!(account("k2").pool_until, None);
        assert_eq!(account("t1").pool_label.as_deref(), Some("team"));
        assert_eq!(account("k").status, "active", "in use in its own lane");
        assert_eq!(doc.current.as_deref(), Some("a"));
        assert_eq!(
            doc.current_by_group,
            BTreeMap::from([("claude".to_string(), "a".to_string())])
        );
        assert_eq!(
            doc.current_by_lane.get("claude/shared").map(String::as_str),
            Some("a")
        );
        assert_eq!(
            doc.current_by_lane
                .get("claude/key:k-1")
                .map(String::as_str),
            Some("k")
        );
        assert_eq!(
            doc.current_by_lane.get("claude/team").map(String::as_str),
            Some("t1")
        );
        let team = doc.pools.iter().find(|p| p.name == "team").expect("team");
        assert_eq!(team.mode, Some(crate::config::SchedulerMode::RoundRobin));
        assert_eq!(team.members, vec!["t1", "t2", "t3"]);
        // `k2` is eligible and not current, but serves a key's lane: it is
        // never the global "next".
        assert_eq!(doc.scheduler.next_in_line, None);
    }

    /// Scenario 8 display agreement through the wire: the TUI rebuilds lane
    /// slots and pool modes from the document, so its next-pick order — per
    /// lane, the round-robin pool rotating in roster order — is the daemon's
    /// own, and every account appears exactly once in both sorts.
    #[test]
    fn view_next_order_matches_the_daemons_lane_order_through_the_document() {
        use crate::tui::triage::AccountSort;
        let (pool, meta) = pooled();
        let live = pool.snapshot();
        let names = |snapshot: &PoolSnapshot, order: Vec<usize>| -> Vec<String> {
            order
                .into_iter()
                .map(|i| snapshot.accounts[i].id.0.clone())
                .collect()
        };
        let daemon = names(
            &live,
            select::lanes_selection_order(&live, &params(), true, now()),
        );
        // The team lane: round-robin's next after the spent `t1` is `t2`
        // (rank would have put `t3` first), then `t3`, then the spent one.
        assert_eq!(daemon, vec!["a", "k", "k2", "t2", "t3", "t1"]);
        let json = serde_json::to_string(&pooled_doc(&pool, &meta)).expect("serialize");
        let doc: DashboardDoc = serde_json::from_str(&json).expect("parse");
        let view = crate::tui::view::DashboardView::from_doc(&doc);
        assert_eq!(
            names(&view.snapshot, view.display_order(AccountSort::Next, now())),
            daemon
        );
        let mut by_name = view.display_order(AccountSort::Name, now());
        by_name.sort_unstable();
        assert_eq!(by_name, (0..6).collect::<Vec<_>>());
        assert!(view.snapshot.is_current(&AccountId("k".into())));
        assert_eq!(view.pool_labels.get("k").map(String::as_str), Some("Z"));
    }

    /// A key pool's own mode (rule 4, R4) rides the document: `pools` names
    /// it, and the TUI's rebuilt snapshot carries it, so that lane's displayed
    /// order runs in the mode its selector runs in.
    #[test]
    fn a_key_pool_mode_reaches_the_tui_through_the_document() {
        let (pool, meta) = pooled();
        let round_robin = crate::config::PoolConfig {
            mode: Some(crate::config::SchedulerMode::RoundRobin),
        };
        let named: BTreeMap<String, crate::config::PoolConfig> = [
            ("team".to_string(), round_robin.clone()),
            ("key:k-1".to_string(), round_robin),
        ]
        .into_iter()
        .collect();
        let entry = |pool: &str| crate::config::AccountPool {
            pool: pool.to_string(),
            until: None,
            until_source: None,
        };
        let assigned: BTreeMap<String, crate::config::AccountPool> = [
            ("k", entry("key:k-1")),
            ("k2", entry("key:k-1")),
            ("t1", entry("team")),
            ("t2", entry("team")),
            ("t3", entry("team")),
        ]
        .into_iter()
        .map(|(name, entry)| (name.to_string(), entry))
        .collect();
        let live: std::collections::BTreeSet<String> = ["k-1".to_string()].into_iter().collect();
        pool.apply_pools(&named, &assigned, &live);
        let json = serde_json::to_string(&pooled_doc(&pool, &meta)).expect("serialize");
        let doc: DashboardDoc = serde_json::from_str(&json).expect("parse");
        let key = doc
            .pools
            .iter()
            .find(|p| p.name == "key:k-1")
            .expect("key pool");
        assert_eq!(key.mode, Some(crate::config::SchedulerMode::RoundRobin));
        let view = crate::tui::view::DashboardView::from_doc(&doc);
        assert_eq!(view.snapshot.pool_modes, pool.snapshot().pool_modes);
    }

    /// Additive both ways: a document from an older daemon (no pool fields)
    /// parses, and its view puts every account in `shared` with no pool
    /// labels — the TUI shows no `pool` column — and the per-group current.
    #[test]
    fn a_doc_without_pool_fields_parses_as_all_shared() {
        let (pool, meta) = pooled();
        let mut value = serde_json::to_value(pooled_doc(&pool, &meta)).expect("serialize");
        let obj = value.as_object_mut().expect("object");
        assert!(obj.remove("current_by_lane").is_some());
        assert!(obj.remove("pools").is_some());
        for account in value["accounts"].as_array_mut().expect("accounts") {
            let account = account.as_object_mut().expect("account");
            account.remove("pool");
            account.remove("pool_label");
            account.remove("pool_until");
        }
        let doc: DashboardDoc = serde_json::from_value(value).expect("older doc parses");
        assert!(doc.current_by_lane.is_empty() && doc.pools.is_empty());
        let view = crate::tui::view::DashboardView::from_doc(&doc);
        assert!(view.pool_labels.is_empty());
        assert!(view.snapshot.accounts.iter().all(|a| a.pool.is_shared()));
        assert!(view
            .snapshot
            .accounts
            .iter()
            .all(|a| a.lend_until.is_none()));
        assert_eq!(
            view.snapshot
                .current_for_group(crate::routing::BackendGroup::Claude)
                .map(|id| id.0.as_str()),
            Some("a")
        );
        // A current daemon always sends them.
        let json = serde_json::to_value(pooled_doc(&pool, &meta)).expect("serialize");
        assert!(json["accounts"]
            .as_array()
            .expect("accounts")
            .iter()
            .all(|a| a["pool"].is_string() && a["pool_label"].is_string()));
    }

    #[test]
    fn account_state_line_reaches_dashboard_and_status_without_details() {
        for (healthy, paused, code, expected) in [
            (false, false, None, "! auth X"),
            (
                false,
                false,
                Some(http::StatusCode::NOT_FOUND),
                "! 404 auth X",
            ),
            (true, true, None, "paused"),
            (false, true, None, "paused + auth X"),
            (
                false,
                true,
                Some(http::StatusCode::SERVICE_UNAVAILABLE),
                "paused + 503 auth X",
            ),
        ] {
            let pool = AccountPool::new(&[oauth_account("a")]);
            if !healthy {
                pool.record_auth_failure(&AccountId("a".into()), code);
            }
            if paused {
                pool.apply_paused(&std::collections::BTreeSet::from(["a".to_string()]));
            }
            let doc = dashboard_doc(
                &pool.snapshot(),
                &seeded_hub().view(now()),
                &UsageTotals::default(),
                &params(),
                now(),
                &meta(),
            );
            let json = serde_json::to_value(&doc).expect("serialize");
            assert_eq!(
                json["accounts"][0]["auth_failure_status"],
                serde_json::json!(code.map(|c| c.as_u16()))
            );
            assert_eq!(json["accounts"][0]["blocked"], expected);
            assert_eq!(json["accounts"][0]["paused"], paused);
            let decoded: DashboardDoc = serde_json::from_value(json).expect("decode");
            assert_eq!(
                decoded.accounts[0].auth_failure_status,
                code.map(|c| c.as_u16())
            );
            let status = crate::proxy::server::status_json(
                &pool.snapshot(),
                &UsageTotals::default(),
                &params(),
                now(),
                &crate::proxy::server::ServerMeta {
                    pid: 1,
                    uptime_secs: 0,
                    port: 3456,
                    email_anonymous: false,
                    usage_controls: Default::default(),
                    plans: Default::default(),
                    routing_enabled: true,
                    key_names: Default::default(),
                },
            );
            assert_eq!(status["accounts"][0]["blocked"], expected);
            if !healthy {
                assert_eq!(status["accounts"][0]["status"], "auth_failed");
            }
            assert_eq!(
                status["accounts"][0]["auth_failure_status"],
                serde_json::json!(code.map(|c| c.as_u16()))
            );
        }
    }

    /// A daemon newer than this client may report a cause it does not know.
    /// The account reads as unclassified; the rest of the document decodes.
    #[test]
    fn unknown_auth_cause_decodes_as_unclassified() {
        let pool = AccountPool::new(&[oauth_account("a")]);
        let doc = dashboard_doc(
            &pool.snapshot(),
            &seeded_hub().view(now()),
            &UsageTotals::default(),
            &params(),
            now(),
            &meta(),
        );
        let mut json = serde_json::to_value(&doc).expect("serialize");
        json["accounts"][0]["auth_failure"] =
            serde_json::json!({"cause": "a_cause_from_the_future", "at_ms": 1});
        let decoded: DashboardDoc = serde_json::from_value(json.clone()).expect("decode");
        assert_eq!(decoded.accounts[0].auth_failure, None);
        json["accounts"][0]["auth_failure"] =
            serde_json::json!({"cause": "login_expired", "at_ms": 7});
        let decoded: DashboardDoc = serde_json::from_value(json).expect("decode");
        assert_eq!(
            decoded.accounts[0].auth_failure,
            Some(crate::auth_cause::AuthFailure {
                cause: crate::auth_cause::AuthCause::LoginExpired,
                at_ms: 7
            })
        );
    }

    /// Multi-tenant #22: the doc's tenant rows join hub aggregates with key
    /// metadata (name/email), price the per-model cells, and carry the
    /// first/last-seen span. Unknown ids (pre-tenant history) name themselves.
    #[test]
    fn doc_tenant_rows_are_priced_named_and_spanned() {
        let hub = DashboardHub::default();
        let finished = |id: u64, tenant: Option<&str>, at: SystemTime| {
            (
                ActivityEvent::RequestFinished {
                    id,
                    method: "POST".into(),
                    path: "/v1/messages".into(),
                    endpoint: crate::tui::Endpoint::Anthropic,
                    account: Some("a".into()),
                    pool: None,
                    status: 200,
                    duration: Duration::from_millis(900),
                    tokens: Some(TokenCounts {
                        missing: Default::default(),
                        input: 1_000_000,
                        output: 0,
                        cache_read: None,
                        cache_creation: None,
                        cache_creation_extended: None,
                        web_search_requests: None,
                    }),
                    group: Some("claude".into()),
                    model: Some("claude-opus-4-8".into()),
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
                    kind: None,
                    excerpt: None,
                    tenant: tenant.map(str::to_string),
                    sub_usage: Vec::new(),
                    price_class: crate::pricing::PriceClass::STANDARD,
                },
                at,
            )
        };
        let (e, at) = finished(1, Some("k-t1"), now() - Duration::from_secs(500));
        hub.apply_event(e, at);
        let (e, at) = finished(2, Some("k-t1"), now() - Duration::from_secs(50));
        hub.apply_event(e, at);
        let (e, at) = finished(3, None, now() - Duration::from_secs(10));
        hub.apply_event(e, at);

        let mut meta = meta();
        meta.client_keys.push(KeyRowDoc {
            id: "k-t1".into(),
            name: "pc-a".into(),
            email: Some("a@x.com".into()),
            kind: "default".into(),
            key_prefix: "lmk-aaaa".into(),
            suspended: false,
            created_at_ms: 1,
            revoked_at_ms: None,
            retired_secret: None,
        });
        let pool = AccountPool::new(&[oauth_account("a")]);
        let doc = dashboard_doc(
            &pool.snapshot(),
            &hub.view(now()),
            &UsageTotals::default(),
            &params(),
            now(),
            &meta,
        );

        assert_eq!(doc.tenant_usage.len(), 2, "keyed tenant + unknown bucket");
        let t1 = &doc.tenant_usage[0];
        assert_eq!(t1.tenant, "k-t1");
        assert_eq!(t1.name, "pc-a", "name joined from key metadata");
        assert_eq!(t1.email.as_deref(), Some("a@x.com"));
        assert_eq!(t1.requests, 2);
        assert_eq!(t1.tokens_in, 2_000_000);
        // Span covers both requests.
        assert_eq!(t1.first_ms, (NOW_SECS - 500) * 1000);
        assert_eq!(t1.last_ms, (NOW_SECS - 50) * 1000);
        // Priced per-model breakdown: 2M input tokens of opus have a real
        // API-equivalent cost (built-in rate table, no overrides).
        assert_eq!(t1.models.len(), 1);
        assert_eq!(t1.models[0].group, "claude");
        assert_eq!(t1.models[0].requests, 2);
        assert!(t1.models[0].cost_usd > 0.0, "priced from the rate table");
        assert!((t1.cost_usd - t1.models[0].cost_usd).abs() < f64::EPSILON);
        // Pre-tenant history: named after its bucket, never a live one.
        let unk = &doc.tenant_usage[1];
        assert_eq!(unk.tenant, UNKNOWN_CLIENT);
        assert_eq!(unk.name, UNKNOWN_CLIENT);
        // The doc's key list is metadata-only (no secret material fields).
        assert_eq!(doc.client_keys.len(), 1);
        let serialized = serde_json::to_string(&doc.client_keys).expect("json");
        assert!(!serialized.contains("digest"));
    }

    /// Activity client-name: every completed request row carries its tenant
    /// id plus the resolved display name — key name for `k-…` ids, the
    /// bucket id itself for builtins (`local`), and `None` (skipped on the
    /// wire) for pre-tenant history — never coerced into `local`.
    #[test]
    fn doc_completed_rows_carry_tenant_and_resolved_client_name() {
        let hub = DashboardHub::default();
        let finished = |id: u64, tenant: Option<&str>, at: SystemTime| {
            (
                ActivityEvent::RequestFinished {
                    id,
                    method: "POST".into(),
                    path: "/v1/messages".into(),
                    endpoint: crate::tui::Endpoint::Anthropic,
                    account: Some("a".into()),
                    pool: None,
                    status: 200,
                    duration: Duration::from_millis(900),
                    tokens: None,
                    group: Some("claude".into()),
                    model: Some("claude-opus-4-8".into()),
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
                    kind: None,
                    excerpt: None,
                    tenant: tenant.map(str::to_string),
                    sub_usage: Vec::new(),
                    price_class: crate::pricing::PriceClass::STANDARD,
                },
                at,
            )
        };
        let (e, at) = finished(1, Some("k-t1"), now() - Duration::from_secs(30));
        hub.apply_event(e, at);
        let (e, at) = finished(2, Some("local"), now() - Duration::from_secs(20));
        hub.apply_event(e, at);
        let (e, at) = finished(3, None, now() - Duration::from_secs(10));
        hub.apply_event(e, at);

        let mut meta = meta();
        meta.client_keys.push(KeyRowDoc {
            id: "k-t1".into(),
            name: "Z (U0TESTUSER1)".into(),
            email: None,
            kind: "default".into(),
            key_prefix: "lmk-aaaa".into(),
            suspended: false,
            created_at_ms: 1,
            revoked_at_ms: None,
            retired_secret: None,
        });
        let pool = AccountPool::new(&[oauth_account("a")]);
        let doc = dashboard_doc(
            &pool.snapshot(),
            &hub.view(now()),
            &UsageTotals::default(),
            &params(),
            now(),
            &meta,
        );

        let row = |i: usize| match &doc.activity.completed[i] {
            CompletedDoc::Request {
                tenant,
                client_name,
                ..
            } => (tenant.clone(), client_name.clone()),
            other => panic!("expected request, got {other:?}"),
        };
        // Newest first: [0] = pre-tenant, [1] = local, [2] = keyed.
        assert_eq!(row(0), (None, None), "None stays None, never `local`");
        assert_eq!(
            row(1),
            (Some("local".into()), Some("local".into())),
            "builtin buckets name themselves"
        );
        assert_eq!(
            row(2),
            (Some("k-t1".into()), Some("Z (U0TESTUSER1)".into()),),
            "key name joined from key metadata"
        );
        // Additive wire shape: the pre-tenant row omits both keys entirely.
        let json = serde_json::to_value(&doc.activity.completed[0]).expect("json");
        assert!(json.get("tenant").is_none());
        assert!(json.get("client_name").is_none());
    }

    /// activity in-flight identity: a RUNNING row carries the same tenant +
    /// resolved display name a completed row does, so the Name column is
    /// populated while the request is still in flight instead of only after
    /// it finishes. Same join, same `None`-stays-`None` rule, same additive
    /// wire shape.
    #[test]
    fn doc_in_flight_rows_carry_tenant_and_resolved_client_name() {
        let hub = DashboardHub::default();
        let started = |id: u64, tenant: Option<&str>| ActivityEvent::RequestStarted {
            id,
            method: "POST".into(),
            path: "/v1/messages".into(),
            endpoint: crate::tui::Endpoint::Anthropic,
            kind: Some("user".into()),
            user_id: Some("u1".into()),
            codex_session_id: None,
            tenant: tenant.map(str::to_string),
            excerpt: Some("hello world".into()),
        };
        hub.apply_event(started(1, Some("k-t1")), now() - Duration::from_secs(3));
        hub.apply_event(started(2, None), now() - Duration::from_secs(2));

        let mut meta = meta();
        meta.client_keys.push(KeyRowDoc {
            id: "k-t1".into(),
            name: "Z (U0TESTUSER1)".into(),
            email: None,
            kind: "default".into(),
            key_prefix: "lmk-aaaa".into(),
            suspended: false,
            created_at_ms: 1,
            revoked_at_ms: None,
            retired_secret: None,
        });
        let pool = AccountPool::new(&[oauth_account("a")]);
        let doc = dashboard_doc(
            &pool.snapshot(),
            &hub.view(now()),
            &UsageTotals::default(),
            &params(),
            now(),
            &meta,
        );

        let keyed = &doc.activity.in_flight[0];
        assert_eq!(keyed.tenant.as_deref(), Some("k-t1"));
        assert_eq!(keyed.client_name.as_deref(), Some("Z (U0TESTUSER1)"));
        assert_eq!(keyed.user_id.as_deref(), Some("u1"));
        assert_eq!(keyed.excerpt.as_deref(), Some("hello world"));

        let unattributed = &doc.activity.in_flight[1];
        assert_eq!(unattributed.tenant, None);
        assert_eq!(
            unattributed.client_name, None,
            "None stays None, never coerced into `local`"
        );
        // Additive wire shape: the unattributed row omits the keys entirely.
        let json = serde_json::to_value(unattributed).expect("json");
        assert!(json.get("tenant").is_none());
        assert!(json.get("client_name").is_none());
    }

    #[test]
    fn doc_is_a_status_superset_with_accounts_in_selection_order() {
        let doc = seeded_doc();
        assert!(doc.version.starts_with("llmux "));
        assert_eq!(doc.pid, 4321);
        assert_eq!(doc.port, 3456);
        assert_eq!(doc.uptime_secs, 130);
        assert_eq!(doc.current.as_deref(), Some("a"));
        assert_eq!(doc.upstream, "https://api.anthropic.com");
        assert_eq!(doc.config_path.as_deref(), Some("/tmp/llmux.json"));

        // Selection order: current first, parked account last.
        let names: Vec<&str> = doc.accounts.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, vec!["a", "b"]);
        assert_eq!(doc.accounts[0].order, 1);
        assert_eq!(doc.accounts[0].status, "active");
        assert!(doc.accounts[0].healthy);
        assert_eq!(doc.accounts[1].status, "cooldown");
        assert_eq!(doc.accounts[1].blocked.as_deref(), Some("cooldown 2m00s"));
        assert_eq!(
            doc.accounts[1].cooldown_source.as_deref(),
            Some("retry_after")
        );

        // Window carries the reconstruction fields.
        let seven = doc.accounts[0].seven_day.as_ref().expect("7d window");
        assert!((seven.utilization - 0.42).abs() < 1e-9);
        assert_eq!(seven.resets_at, NOW_SECS + 86_400);
        assert_eq!(seven.resets_in_secs, 86_400);
        assert_eq!(seven.fetched_at_ms, NOW_SECS * 1000);
        assert_eq!(seven.source, "headers");

        // Lifetime (proxy) + session (activity) totals both present.
        assert_eq!(doc.accounts[0].totals.requests, 1);
        assert_eq!(doc.accounts[0].totals.input_tokens, 700);
        assert_eq!(doc.accounts[0].session.requests, 1);
        assert_eq!(doc.accounts[0].session.ok, 1);
        assert_eq!(doc.accounts[0].session.tokens_out, 300);
    }

    #[test]
    fn doc_surfaces_fable_weekly_and_scoped_limits_and_round_trips() {
        // A Fable (`limits[]` weekly_scoped) window recorded via the usage path
        // reaches the AccountDoc as `fable_weekly` + a generic `scoped_limits`
        // entry, and the whole doc survives a JSON round-trip (guards the
        // flattened `scoped_limits` shape). Account "b", never polled, proves the
        // null / empty case.
        let pool = AccountPool::new(&[oauth_account("a"), oauth_account("b")]);
        pool.evaluate(None, &params(), now());
        let usage = crate::scheduler::usage::parse_usage_body(
            crate::scheduler::usage::DEV1_USAGE_FIXTURE.as_bytes(),
        )
        .expect("fixture parses");
        pool.record_usage(&AccountId("a".into()), &usage, now());
        let doc = dashboard_doc(
            &pool.snapshot(),
            &seeded_hub().view(now()),
            &UsageTotals::default(),
            &params(),
            now(),
            &meta(),
        );

        let a = doc
            .accounts
            .iter()
            .find(|acc| acc.name == "a")
            .expect("account a");
        let b = doc
            .accounts
            .iter()
            .find(|acc| acc.name == "b")
            .expect("account b");

        let fable = a.fable_weekly.as_ref().expect("fable_weekly present");
        assert!((fable.utilization - 1.0).abs() < 1e-9);
        assert_eq!(fable.severity, "critical");
        assert!(fable.is_active);
        assert_eq!(fable.resets_at, 1_783_115_999);
        // Reset-aware `constraining`: this fixture window is critical AND live
        // (resets_at 1_783_115_999 ≫ now 1_000_000, so NOT expired), so
        // `is_constraining` returns true — unambiguously distinct from the
        // stale-severity/expired case the field exists to disambiguate.
        assert!(
            fable.constraining,
            "critical + non-expired window is constraining"
        );
        assert_eq!(a.scoped_limits.len(), 1);
        assert_eq!(a.scoped_limits[0].scope_label, "Fable");
        assert_eq!(a.scoped_limits[0].window.severity, "critical");
        assert!(a.scoped_limits[0].window.constraining);

        assert!(b.fable_weekly.is_none(), "no poll → no Fable window");
        assert!(b.scoped_limits.is_empty());

        // JSON round-trip: fable_weekly is a flat object without scope_label;
        // each scoped_limits entry flattens scope_label alongside the window
        // fields; and a re-parsed doc keeps the same values.
        let json: serde_json::Value = serde_json::to_value(&doc).expect("doc serializes");
        let a_json = json["accounts"]
            .as_array()
            .expect("accounts")
            .iter()
            .find(|acc| acc["name"] == "a")
            .expect("a json");
        assert!(a_json["fable_weekly"].get("scope_label").is_none());
        assert_eq!(a_json["fable_weekly"]["is_active"], true);
        // The reset-aware `constraining` bool serializes under its own JSON key.
        assert_eq!(a_json["fable_weekly"]["constraining"], true);
        assert_eq!(a_json["scoped_limits"][0]["scope_label"], "Fable");
        assert_eq!(a_json["scoped_limits"][0]["is_active"], true);
        assert_eq!(a_json["scoped_limits"][0]["constraining"], true);
        let reparsed: DashboardDoc = serde_json::from_value(json).expect("doc deserializes");
        let a2 = reparsed
            .accounts
            .iter()
            .find(|acc| acc.name == "a")
            .expect("reparsed a");
        assert_eq!(a2.scoped_limits[0].scope_label, "Fable");
        assert!(a2.fable_weekly.as_ref().expect("fable").is_active);
        // `constraining` survives the serialize → deserialize round-trip.
        assert!(a2.fable_weekly.as_ref().expect("fable").constraining);
        assert!(a2.scoped_limits[0].window.constraining);
    }

    #[test]
    fn doc_carries_per_group_current_slots() {
        // Routing on: claude and codex each pick a current independently, so
        // the doc must carry BOTH slots — not just the representative scalar.
        let pool = AccountPool::new(&[oauth_account("a"), codex_account("c")]);
        pool.evaluate(Some(crate::routing::BackendGroup::Claude), &params(), now());
        pool.evaluate(Some(crate::routing::BackendGroup::Codex), &params(), now());
        let doc = dashboard_doc(
            &pool.snapshot(),
            &seeded_hub().view(now()),
            &UsageTotals::default(),
            &params(),
            now(),
            &meta(),
        );
        // Representative scalar stays the claude slot (back-compat).
        assert_eq!(doc.current.as_deref(), Some("a"));
        // The new per-group map carries both group currents.
        assert_eq!(
            doc.current_by_group.get("claude").map(String::as_str),
            Some("a")
        );
        assert_eq!(
            doc.current_by_group.get("codex").map(String::as_str),
            Some("c")
        );
    }

    #[test]
    fn doc_carries_scheduler_poller_totals_activity_and_log_tails() {
        let doc = seeded_doc();

        let switch = doc.scheduler.last_switch.as_ref().expect("last switch");
        assert_eq!(switch.to, "a");
        assert_eq!(switch.reason.as_deref(), Some("initial selection"));
        assert_eq!(switch.at_ms, (NOW_SECS - 90) * 1000);
        assert_eq!(
            doc.scheduler.next_in_line, None,
            "b is parked — nothing eligible besides current"
        );
        assert_eq!(doc.scheduler.next_eval_in_secs, 60 - (130 % 60));

        assert_eq!(doc.poller.len(), 1);
        assert_eq!(doc.poller[0].account, "a");
        assert_eq!(doc.poller[0].last_ok_ms, Some((NOW_SECS - 10) * 1000));
        assert_eq!(doc.poller[0].consecutive_failures, 0);
        assert_eq!(doc.poller[0].next_at_ms, (NOW_SECS - 10 + 300) * 1000);

        assert_eq!(doc.totals.requests, 1);
        assert_eq!(doc.totals.ok, 1);
        assert_eq!(doc.totals.errors, 0);
        assert_eq!(doc.totals.tokens_in, 700);
        assert_eq!(doc.totals.tokens_out, 300);

        // Activity: one in-flight (id 2), completed request + switch note.
        assert_eq!(doc.activity.in_flight.len(), 1);
        assert_eq!(doc.activity.in_flight[0].id, 2);
        assert_eq!(doc.activity.in_flight[0].path, "/v1/messages");
        // Routed effort/fast ride the in-flight doc so the running badge
        // matches the eventual completed badge.
        assert_eq!(doc.activity.in_flight[0].effort.as_deref(), Some("xhigh"));
        assert!(doc.activity.in_flight[0].fast);
        assert!(matches!(
            &doc.activity.completed[0],
            CompletedDoc::Request {
                status: 200,
                duration_ms: 1400,
                ..
            }
        ));
        // group/model/effort/fast (req7) are carried into the doc.
        match &doc.activity.completed[0] {
            CompletedDoc::Request {
                group,
                model,
                effort,
                fast,
                tokens,
                ..
            } => {
                assert_eq!(group.as_deref(), Some("codex"));
                assert_eq!(model.as_deref(), Some("gpt-5.5"));
                assert_eq!(effort.as_deref(), Some("high"));
                assert!(
                    matches!(fast, Some(true)),
                    "codex fast mode is carried into the doc"
                );
                // The full token split rides the doc — cache counters included,
                // so the ATTACH-mode detail row is not permanently `—`.
                let t = tokens.expect("tokens");
                assert_eq!(t.cache_read, Some(120));
                assert_eq!(t.cache_creation, None, "unreported stays None");
            }
            other => panic!("expected request, got {other:?}"),
        }
        assert!(doc
            .activity
            .completed
            .iter()
            .any(|e| matches!(e, CompletedDoc::Note { text, .. } if text.contains("switch"))));

        assert_eq!(doc.logs.len(), 1);
        assert_eq!(doc.logs[0].level, "INFO");
        assert!(doc.logs[0].text.contains("proxy listening"));
    }

    #[test]
    fn tokens_doc_cache_fields_are_additive_and_round_trip() {
        // Docs written before the cache split existed deserialize to None.
        let old: TokensDoc = serde_json::from_str(r#"{"input":70,"output":30}"#).expect("old doc");
        assert_eq!(old.cache_read, None);
        assert_eq!(old.cache_creation, None);
        // Round-trip preserves the split; absent counters are omitted on the
        // wire (never serialized as null/0).
        let json = serde_json::to_string(&TokensDoc {
            missing: Default::default(),
            input: 1,
            output: 2,
            cache_read: Some(3),
            cache_creation: None,
            cache_creation_extended: None,
            web_search_requests: None,
        })
        .expect("serialize");
        assert!(json.contains(r#""cache_read":3"#));
        assert!(!json.contains("cache_creation"));
        let back: TokensDoc = serde_json::from_str(&json).expect("round-trip");
        assert_eq!(back.cache_read, Some(3));
        assert_eq!(back.cache_creation, None);
    }

    #[test]
    fn doc_carries_model_usage_rows_with_cache_breakdowns_and_in_flight() {
        let doc = seeded_doc();
        // One finished codex/gpt-5.5 request + one in-flight routed to it.
        assert_eq!(doc.model_usage.len(), 1);
        let row = &doc.model_usage[0];
        assert_eq!(row.group, "codex");
        assert_eq!(row.model, "gpt-5.5");
        assert_eq!(row.requests, 1);
        assert_eq!(row.ok, 1);
        assert_eq!(row.errors, 0);
        assert_eq!(row.tokens_in, 700);
        assert_eq!(row.tokens_out, 300);
        // cache_read captured; cache_creation never reported → omitted.
        assert_eq!(row.cache_read, Some(120));
        assert_eq!(row.cache_creation, None);
        assert_eq!(row.last_used_ms, (NOW_SECS - 58) * 1000);
        // The routed-but-unfinished request overlays as in-flight (req11).
        assert_eq!(row.in_flight, 1);
        // Breakdowns.
        assert_eq!(row.accounts.len(), 1);
        assert_eq!(row.accounts[0].name, "a");
        assert_eq!(row.accounts[0].tokens_in, 700);
        assert_eq!(
            row.efforts
                .iter()
                .find(|e| e.label == "high")
                .map(|e| e.requests),
            Some(1)
        );
        assert_eq!(
            row.endpoints
                .iter()
                .find(|e| e.label == "messages")
                .map(|e| e.requests),
            Some(1)
        );
    }

    #[test]
    fn doc_carries_usage_calendar_rows_priced_and_round_trips() {
        let doc = seeded_doc();
        // One finished codex/gpt-5.5 request → exactly one row per
        // granularity (hour, day, month), each carrying the same counters.
        assert_eq!(doc.usage_stats.len(), 3, "hour + day + month rows");
        for gran in ["hour", "day", "month"] {
            let row = doc
                .usage_stats
                .iter()
                .find(|r| r.gran == gran)
                .unwrap_or_else(|| panic!("missing {gran} row"));
            assert_eq!(
                (row.group.as_str(), row.model.as_str()),
                ("codex", "gpt-5.5")
            );
            assert_eq!(row.requests, 1);
            assert_eq!(row.tokens_in, 700);
            assert_eq!(row.tokens_out, 300);
            assert_eq!(row.cache_read, 120);
            assert_eq!(row.cache_creation, 0);
            assert!(!row.label.is_empty(), "server-rendered label present");
            // Priced server-side (T6) at the built-in gpt-5.5 rates — the
            // seeded request ran in codex Fast mode, so its Fast rates (#278):
            // the doc build and a direct pricing call must agree exactly.
            let want = fast_cost(
                "gpt-5.5",
                &TokenCounts {
                    input: 700,
                    output: 300,
                    cache_read: Some(120),
                    cache_creation: Some(0),
                    ..Default::default()
                },
            );
            assert!(want > 0.0, "seeded model has a nonzero rate");
            assert!((row.cost_usd - want).abs() < 1e-12, "doc cost == pricing");
            assert!(row.priced, "known (group, model) is marked priced");
        }
        // Round-trip: rows survive serialization (attach mode parses these).
        let json = serde_json::to_string(&doc).expect("serialize");
        let back: DashboardDoc = serde_json::from_str(&json).expect("parse");
        assert_eq!(back.usage_stats, doc.usage_stats);
        // Additive contract: a document from an OLDER daemon (field absent)
        // parses to an empty list, never an error.
        let mut value: serde_json::Value = serde_json::to_value(&doc).expect("to_value");
        assert!(value["calendar_day"].is_u64(), "the daemon names its today");
        let object = value.as_object_mut().expect("object");
        object.remove("usage_stats");
        object.remove("calendar_day");
        let old: DashboardDoc = serde_json::from_value(value).expect("parse older doc");
        assert!(old.usage_stats.is_empty());
        assert_eq!(old.calendar_day, None, "the client falls back to UTC days");
    }

    #[test]
    fn cache_creation_omitted_from_json_when_unavailable() {
        let doc = seeded_doc();
        let value: serde_json::Value = serde_json::to_value(&doc).expect("serialize");
        let row = &value["model_usage"][0];
        assert_eq!(row["cache_read"], 120);
        // None → skipped entirely, so the client renders "unavailable" not 0.
        assert!(row.get("cache_creation").is_none());
    }

    /// Same seed as [`seeded_doc`] but with a caller-supplied [`DocMeta`] so a
    /// test can inject pricing overrides (Feature D).
    fn seeded_doc_with_meta(meta: &DocMeta) -> DashboardDoc {
        let pool = AccountPool::new(&[oauth_account("a"), oauth_account("b")]);
        pool.evaluate(None, &params(), now());
        let totals = UsageTotals::default();
        totals.record(&AccountId("a".into()), 1, 700, 300);
        let hub = seed(DashboardHub::with_pricing_overrides(
            &meta.pricing_overrides,
        ));
        dashboard_doc(
            &pool.snapshot(),
            &hub.view(now()),
            &totals,
            &params(),
            now(),
            meta,
        )
    }

    #[test]
    fn doc_carries_events_from_meta_and_skips_them_when_empty() {
        // Present: the meta's live-holder events land in the doc and survive a
        // JSON round-trip verbatim.
        let mut meta = meta();
        meta.events = vec![crate::config::EventBanner {
            id: "20260712-fable5".into(),
            from: "202607080000".into(),
            to: "202607130000".into(),
            content: "Fable 5 Available until 7/12".into(),
        }];
        let doc = seeded_doc_with_meta(&meta);
        assert_eq!(doc.events.len(), 1, "meta events carried into doc");
        assert_eq!(doc.events[0].id, "20260712-fable5");
        let json: serde_json::Value = serde_json::to_value(&doc).expect("serialize");
        assert_eq!(json["events"][0]["id"], "20260712-fable5");
        assert_eq!(json["events"][0]["content"], "Fable 5 Available until 7/12");
        let reparsed: DashboardDoc = serde_json::from_value(json).expect("deserialize");
        assert_eq!(reparsed.events, doc.events);

        // Empty: `meta()` defaults `events: []`, so the additive
        // `skip_serializing_if` keeps the field off the wire entirely — an
        // older client never sees an unexpected key.
        let doc_none = seeded_doc();
        assert!(doc_none.events.is_empty());
        let json_none: serde_json::Value = serde_json::to_value(&doc_none).expect("serialize");
        assert!(
            json_none.get("events").is_none(),
            "events omitted from the wire when empty"
        );
    }

    /// The seeded request's cost: codex Fast mode on `model` (#278).
    fn fast_cost(model: &str, tokens: &TokenCounts) -> f64 {
        let fast = crate::pricing::PriceClass {
            fast: true,
            ..crate::pricing::PriceClass::STANDARD
        };
        crate::pricing::class_cost("codex", model, fast, tokens, &HashMap::new()).unwrap_or(0.0)
    }

    #[test]
    fn doc_carries_api_equivalent_cost_with_default_pricing() {
        // The single completed request is codex/gpt-5.5 with input=700,
        // output=300, cache_read=120, in Fast mode. Under the built-in
        // gpt-5.5 Fast rates {12.5, 75.0, 1.25} per 1e6 (2.5x Standard):
        // 0.00875 + 0.0225 + 0.00015 = 0.0314.
        let tokens = TokenCounts {
            missing: Default::default(),
            input: 700,
            output: 300,
            cache_read: Some(120),
            cache_creation: None,
            cache_creation_extended: None,
            web_search_requests: None,
        };
        let expected = fast_cost("gpt-5.5", &tokens);

        let doc = seeded_doc();
        // Global total = sum of per-model row costs (here, the one codex row).
        assert!(
            (doc.totals.cost_usd - expected).abs() < 1e-9,
            "global cost {} != {expected}",
            doc.totals.cost_usd
        );
        assert!(
            (expected - 0.0314).abs() < 1e-9,
            "sanity: expected gpt-5.5 Fast cost is 0.0314, got {expected}"
        );

        // Per-request activity line carries the same cost.
        match &doc.activity.completed[0] {
            CompletedDoc::Request { cost_usd, .. } => {
                assert!(
                    (*cost_usd - expected).abs() < 1e-9,
                    "per-request cost {cost_usd} != {expected}"
                );
            }
            other => panic!("expected request, got {other:?}"),
        }
    }

    /// #278 Done-when: aggregate cost == sum of per-request costs. A request
    /// that ran an advisor carries the advisor's cost on its own row, so the
    /// per-request costs add up to the model rows, which book the advisor
    /// under its own model.
    #[test]
    fn per_request_costs_sum_to_the_model_rows_with_an_advisor() {
        let hub = seeded_hub();
        let executor = TokenCounts {
            missing: Default::default(),
            input: 1_760,
            output: 531,
            cache_read: Some(412),
            cache_creation: Some(0),
            cache_creation_extended: None,
            web_search_requests: None,
        };
        let advisor = crate::tui::SubUsage {
            model: Some("claude-fable-5-1".into()),
            tokens: TokenCounts {
                missing: Default::default(),
                input: 823,
                output: 1_612,
                cache_read: Some(0),
                cache_creation: Some(0),
                cache_creation_extended: None,
                web_search_requests: None,
            },
            price_class: crate::pricing::PriceClass::STANDARD,
        };
        hub.apply_event(
            ActivityEvent::RequestFinished {
                id: 9,
                method: "POST".into(),
                path: "/v1/messages".into(),
                endpoint: crate::tui::Endpoint::Anthropic,
                account: Some("a".into()),
                pool: None,
                status: 200,
                duration: Duration::from_millis(900),
                tokens: Some(executor),
                group: Some("claude".into()),
                model: Some("claude-opus-5-5".into()),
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
                kind: None,
                excerpt: None,
                tenant: None,
                sub_usage: vec![advisor.clone()],
                price_class: crate::pricing::PriceClass::STANDARD,
            },
            now() - Duration::from_secs(1),
        );
        let pool = AccountPool::new(&[oauth_account("a"), oauth_account("b")]);
        pool.evaluate(None, &params(), now());
        let doc = dashboard_doc(
            &pool.snapshot(),
            &hub.view(now()),
            &UsageTotals::default(),
            &params(),
            now(),
            &meta(),
        );
        let none = HashMap::new();
        let want = crate::pricing::cost_usd("claude", "claude-opus-5-5", &executor, &none)
            + crate::pricing::cost_usd("claude", "claude-fable-5-1", &advisor.tokens, &none);
        let mut per_request = 0.0;
        let mut advisor_row = None;
        for entry in &doc.activity.completed {
            if let CompletedDoc::Request {
                id,
                cost_usd,
                sub_usage,
                ..
            } = entry
            {
                per_request += cost_usd;
                if *id == 9 {
                    advisor_row = Some((*cost_usd, sub_usage.clone()));
                }
            }
        }
        let (cost, sub_usage) = advisor_row.expect("the advisor request row");
        assert!((cost - want).abs() < 1e-9, "row cost {cost} != {want}");
        assert_eq!(sub_usage, vec![advisor.clone()]);
        let rows: f64 = doc.model_usage.iter().map(|m| m.cost_usd).sum();
        assert!(
            (per_request - rows).abs() < 1e-9,
            "sum of per-request costs {per_request} != model rows {rows}"
        );
        // The advisor's model row says how much of its cost is sub-usage (no
        // request of that row), so a per-request average can leave it out.
        let row = |model: &str| {
            doc.model_usage
                .iter()
                .find(|m| m.model == model)
                .unwrap_or_else(|| panic!("no {model} row"))
        };
        let advisor_cost =
            crate::pricing::cost_usd("claude", "claude-fable-5-1", &advisor.tokens, &none);
        let fable = row("claude-fable-5-1");
        assert_eq!(fable.requests, 0);
        assert!(
            (fable.sub_cost_usd - advisor_cost).abs() < 1e-12,
            "{} != {advisor_cost}",
            fable.sub_cost_usd
        );
        assert_eq!(row("claude-opus-5-5").sub_cost_usd, 0.0);
        assert!((doc.totals.cost_usd - rows).abs() < 1e-9);
    }

    /// #278: extended-TTL writes and web searches are priced per request,
    /// and every aggregate the document carries — the model rows, the
    /// hour/day/month usage rows and the tenant cells — keeps the counters
    /// it needs to price as the sum of its requests, sub-usage included.
    #[test]
    fn extended_writes_and_web_searches_price_alike_on_every_aggregate() {
        let hub = seeded_hub();
        let request = |id: u64, tokens: TokenCounts, sub_usage: Vec<crate::tui::SubUsage>| {
            ActivityEvent::RequestFinished {
                id,
                method: "POST".into(),
                path: "/v1/messages".into(),
                endpoint: crate::tui::Endpoint::Anthropic,
                account: Some("a".into()),
                pool: None,
                status: 200,
                duration: Duration::from_millis(900),
                tokens: Some(tokens),
                group: Some("claude".into()),
                model: Some("claude-opus-5-5".into()),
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
                kind: None,
                excerpt: None,
                tenant: Some("k-split".into()),
                sub_usage,
                price_class: crate::pricing::PriceClass::STANDARD,
            }
        };
        // Opus 5.5: $4 in, $5 5m write, $8 1h write; Fable 5.2 $10 / $16.
        let a = TokenCounts {
            cache_creation: Some(1_000_000),
            cache_creation_extended: Some(600_000),
            ..Default::default()
        };
        let b = TokenCounts {
            cache_creation: Some(1_000_000),
            web_search_requests: Some(2),
            ..Default::default()
        };
        let c = TokenCounts {
            input: 1_000,
            ..Default::default()
        };
        // The sub-usage also carries a search: today's parsers never put one
        // there, but a sub-usage is priced like any other usage.
        let advisor = crate::tui::SubUsage {
            model: Some("claude-fable-5-2".into()),
            tokens: TokenCounts {
                cache_creation: Some(1_000_000),
                cache_creation_extended: Some(1_000_000),
                web_search_requests: Some(1),
                ..Default::default()
            },
            price_class: crate::pricing::PriceClass::STANDARD,
        };
        let at = now() - Duration::from_secs(1);
        hub.apply_event(request(21, a, Vec::new()), at);
        hub.apply_event(request(22, b, Vec::new()), at);
        hub.apply_event(request(23, c, vec![advisor]), at);
        let pool = AccountPool::new(&[oauth_account("a"), oauth_account("b")]);
        pool.evaluate(None, &params(), now());
        let doc = dashboard_doc(
            &pool.snapshot(),
            &hub.view(now()),
            &UsageTotals::default(),
            &params(),
            now(),
            &meta(),
        );
        let close = |got: f64, want: f64, what: &str| {
            assert!((got - want).abs() < 1e-9, "{what}: {got} != {want}");
        };
        let mut per_request = std::collections::BTreeMap::new();
        for entry in &doc.activity.completed {
            if let CompletedDoc::Request { id, cost_usd, .. } = entry {
                per_request.insert(*id, *cost_usd);
            }
        }
        close(per_request[&21], 0.4 * 5.0 + 0.6 * 8.0, "1h writes");
        close(per_request[&22], 5.0 + 0.02, "web searches");
        close(per_request[&23], 0.004 + 16.01, "a sub-usage's 1h writes");
        let want = 6.8 + 5.02 + 16.014;
        let opus = doc
            .model_usage
            .iter()
            .find(|m| m.model == "claude-opus-5-5")
            .expect("opus row");
        assert_eq!(
            (opus.cache_creation_extended, opus.web_search_requests),
            (Some(600_000), Some(2))
        );
        close(opus.cost_usd, 6.8 + 5.02 + 0.004, "opus row");
        close(opus.sub_cost_usd, 0.0, "opus has no sub-usage");
        // The advisor's row is all sub-usage: its `sub_cost_usd` carries the
        // 1h writes and the search, so the webui's per-request average (cost
        // minus sub cost) stays 0 for it.
        let fable = doc
            .model_usage
            .iter()
            .find(|m| m.model == "claude-fable-5-2")
            .expect("fable row");
        close(fable.cost_usd, 16.01, "fable row");
        close(fable.sub_cost_usd, 16.01, "fable sub cost");
        let seeded: f64 = seeded_doc().model_usage.iter().map(|m| m.cost_usd).sum();
        let rows: f64 = doc.model_usage.iter().map(|m| m.cost_usd).sum();
        close(rows - seeded, want, "model rows");
        for gran in ["hour", "day", "month"] {
            let stats: f64 = doc
                .usage_stats
                .iter()
                .filter(|u| u.gran == gran && u.model != "gpt-5.5")
                .map(|u| u.cost_usd)
                .sum();
            close(stats, want, gran);
        }
        let tenant = doc
            .tenant_usage
            .iter()
            .find(|t| t.tenant == "k-split")
            .expect("tenant");
        let client = doc
            .client_usage
            .iter()
            .find(|c| c.client == UNKNOWN_CLIENT)
            .unwrap();
        close(client.cost_usd, want, "client including the advisor");
        close(tenant.cost_usd, want, "tenant");
        let cells: f64 = tenant.models.iter().map(|m| m.cost_usd).sum();
        close(cells, want, "tenant cells");
    }

    /// #278 PR 3: each request is priced in its own class — long context,
    /// Fast, the dated rates of its day, a sub-usage on its own prompt — and
    /// every aggregate the document carries (model rows, hour/day/month
    /// usage rows, tenant cells) costs exactly the sum of its requests.
    #[test]
    fn every_aggregate_prices_each_request_in_its_own_class() {
        let hub = DashboardHub::default();
        // 2026-12-02 12:00 UTC: Gemini 4 Argon's December rates apply.
        let day = u64::from(crate::pricing::RateDay::ymd(2026, 12, 2).0);
        let at = SystemTime::UNIX_EPOCH + Duration::from_secs(day * 86_400 + 12 * 3_600);
        let view_at = at + Duration::from_secs(60);
        let request = |id: u64,
                       group: &str,
                       model: &str,
                       tokens: TokenCounts,
                       fast: bool,
                       sub_usage: Vec<crate::tui::SubUsage>| {
            ActivityEvent::RequestFinished {
                id,
                method: "POST".into(),
                path: "/v1/messages".into(),
                endpoint: crate::tui::Endpoint::Anthropic,
                account: Some("a".into()),
                pool: None,
                status: 200,
                duration: Duration::from_millis(900),
                tokens: Some(tokens),
                group: Some(group.into()),
                model: Some(model.into()),
                context_model: None,
                codex_context_window: None,
                codex_session_id: None,
                effort: None,
                fast: Some(fast),
                ttfb_ms: None,
                ttft_ms: None,
                gen_ms: None,
                aborted: false,
                user_id: None,
                kind: None,
                excerpt: None,
                tenant: Some("k-class".into()),
                sub_usage,
                price_class: crate::pricing::PriceClass::STANDARD,
            }
        };
        let t = |input: u64, cache_read: u64, output: u64| TokenCounts {
            input,
            output,
            cache_read: Some(cache_read),
            ..Default::default()
        };
        let compaction = crate::tui::SubUsage {
            model: None,
            tokens: t(150_000, 0, 2_000),
            price_class: crate::pricing::PriceClass::STANDARD,
        };
        for event in [
            // gpt-6.1-terra: long ($2 / $7.50), Fast ($2 / $10), standard,
            // long + Fast ($4 / $0.20 cached / $15).
            request(
                31,
                "codex",
                "gpt-6.1-terra",
                t(300_000, 0, 1_000),
                false,
                Vec::new(),
            ),
            request(
                32,
                "codex",
                "gpt-6.1-terra",
                t(1_000, 0, 500),
                true,
                Vec::new(),
            ),
            request(
                33,
                "codex",
                "gpt-6.1-terra",
                t(10_000, 0, 0),
                false,
                Vec::new(),
            ),
            request(
                34,
                "codex",
                "gpt-6.1-terra",
                t(1_000, 280_000, 100),
                true,
                Vec::new(),
            ),
            // Argon on its December rates ($4).
            request(35, "gemini", "argon", t(1_000_000, 0, 0), false, Vec::new()),
            // grok-4.7 at exactly 200,000: long ($4 / $12).
            request(
                36,
                "grok",
                "grok-4.7",
                t(200_000, 0, 1_000),
                false,
                Vec::new(),
            ),
            // A short Haiku 5.5 request whose compaction sub-usage is long
            // (5x: $0.50 / $2.50).
            request(
                37,
                "claude",
                "claude-haiku-5-5",
                t(1_000, 0, 0),
                false,
                vec![compaction],
            ),
        ] {
            hub.apply_event(event, at);
        }
        let pool = AccountPool::new(&[oauth_account("a")]);
        pool.evaluate(None, &params(), view_at);
        let doc = dashboard_doc(
            &pool.snapshot(),
            &hub.view(view_at),
            &UsageTotals::default(),
            &params(),
            view_at,
            &meta(),
        );
        let close = |got: f64, want: f64, what: &str| {
            assert!((got - want).abs() < 1e-9, "{what}: {got} != {want}");
        };
        let mut per_request = std::collections::BTreeMap::new();
        for entry in &doc.activity.completed {
            if let CompletedDoc::Request { id, cost_usd, .. } = entry {
                per_request.insert(*id, *cost_usd);
            }
        }
        close(per_request[&31], 0.6 + 0.0075, "long terra");
        close(per_request[&32], 0.002 + 0.005, "fast terra");
        close(per_request[&33], 0.01, "standard terra");
        close(per_request[&34], 0.004 + 0.056 + 0.0015, "long fast terra");
        close(per_request[&35], 4.0, "argon on 2026-12-02");
        close(per_request[&36], 0.8 + 0.012, "long grok");
        close(per_request[&37], 0.0001 + 0.075 + 0.005, "long compaction");
        let total: f64 = per_request.values().sum();
        let row = |model: &str| {
            doc.model_usage
                .iter()
                .find(|m| m.model == model)
                .unwrap_or_else(|| panic!("{model} row"))
        };
        close(row("gpt-6.1-terra").cost_usd, 0.686, "terra row");
        assert_eq!(
            row("gpt-6.1-terra").price_classes.len(),
            3,
            "long, fast, both"
        );
        close(row("argon").cost_usd, 4.0, "argon row");
        close(row("claude-haiku-5-5").cost_usd, 0.0801, "haiku row");
        close(row("claude-haiku-5-5").sub_cost_usd, 0.08, "haiku sub cost");
        let rows: f64 = doc.model_usage.iter().map(|m| m.cost_usd).sum();
        close(rows, total, "model rows");
        for gran in ["hour", "day", "month"] {
            let stats: f64 = doc
                .usage_stats
                .iter()
                .filter(|u| u.gran == gran)
                .map(|u| u.cost_usd)
                .sum();
            close(stats, total, gran);
        }
        let tenant = doc
            .tenant_usage
            .iter()
            .find(|t| t.tenant == "k-class")
            .expect("tenant");
        close(tenant.cost_usd, total, "tenant");
        let cells: f64 = tenant.models.iter().map(|m| m.cost_usd).sum();
        close(cells, total, "tenant cells");
        // Each share carries its own cost: the standard remainder of a row
        // is its cost minus its shares'.
        let terra = row("gpt-6.1-terra");
        let shares: f64 = terra.price_classes.iter().map(|s| s.cost_usd).sum();
        close(terra.cost_usd - shares, 0.01, "terra standard remainder");
    }

    /// #283: a request the proxy marked as an unbilled Anthropic refusal
    /// costs 0 on every path the document carries — its activity row, its
    /// model row, the usage rows and the tenant cell — while its tokens stay
    /// visible; the mark means nothing outside the claude group.
    #[test]
    fn an_unbilled_refusal_costs_nothing_on_every_aggregate() {
        let hub = DashboardHub::default();
        let at = now() - Duration::from_secs(1);
        let refusal = |id: u64, group: &str, model: &str| ActivityEvent::RequestFinished {
            id,
            method: "POST".into(),
            path: "/v1/messages".into(),
            endpoint: crate::tui::Endpoint::Anthropic,
            account: Some("a".into()),
            pool: None,
            status: 200,
            duration: Duration::from_millis(900),
            tokens: Some(TokenCounts {
                input: 1_000_000,
                ..Default::default()
            }),
            group: Some(group.into()),
            model: Some(model.into()),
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
            kind: None,
            excerpt: None,
            tenant: Some("k-refusal".into()),
            sub_usage: Vec::new(),
            price_class: crate::pricing::PriceClass::UNBILLED,
        };
        hub.apply_event(refusal(41, "claude", "claude-fable-5-2"), at);
        hub.apply_event(refusal(42, "gemini", "gemini-3.8-flash"), at);
        let pool = AccountPool::new(&[oauth_account("a")]);
        pool.evaluate(None, &params(), now());
        let doc = dashboard_doc(
            &pool.snapshot(),
            &hub.view(now()),
            &UsageTotals::default(),
            &params(),
            now(),
            &meta(),
        );
        for entry in &doc.activity.completed {
            if let CompletedDoc::Request {
                id: 41,
                cost_usd,
                tokens,
                price_class,
                ..
            } = entry
            {
                assert_eq!(*cost_usd, 0.0);
                assert_eq!(tokens.as_ref().map(|t| t.input), Some(1_000_000));
                assert!(price_class.unbilled);
            }
        }
        let fable = doc
            .model_usage
            .iter()
            .find(|m| m.model == "claude-fable-5-2")
            .expect("fable row");
        assert_eq!((fable.cost_usd, fable.tokens_in), (0.0, 1_000_000));
        for u in doc
            .usage_stats
            .iter()
            .filter(|u| u.model == "claude-fable-5-2")
        {
            assert_eq!((u.cost_usd, u.tokens_in, u.priced), (0.0, 1_000_000, true));
        }
        // Gemini is priced as usual (Flash $0.75 per million input).
        let flash = doc
            .model_usage
            .iter()
            .find(|m| m.model == "gemini-3.8-flash")
            .expect("flash row");
        assert!((flash.cost_usd - 0.75).abs() < 1e-9, "{}", flash.cost_usd);
        let tenant = doc
            .tenant_usage
            .iter()
            .find(|t| t.tenant == "k-refusal")
            .expect("tenant");
        assert!((tenant.cost_usd - 0.75).abs() < 1e-9, "{}", tenant.cost_usd);
    }

    /// #278 review: the daemon's `request finished` line prices the request
    /// in the class the hub records it in — a Fast gpt-6.1-sol request with
    /// 100k fresh input logs $0.40 (Fast), the cost its activity row and model
    /// row carry, not the $0.20 Standard price.
    #[test]
    fn the_request_finished_line_logs_the_recorded_class_cost() {
        use tracing_subscriber::layer::SubscriberExt as _;
        let hub = DashboardHub::default();
        let event = ActivityEvent::RequestFinished {
            id: 51,
            method: "POST".into(),
            path: "/v1/responses".into(),
            endpoint: crate::tui::Endpoint::OpenAi,
            account: Some("a".into()),
            pool: None,
            status: 200,
            duration: Duration::from_millis(900),
            tokens: Some(TokenCounts {
                input: 100_000,
                ..Default::default()
            }),
            group: Some("codex".into()),
            model: Some("gpt-6.1-sol".into()),
            context_model: None,
            codex_context_window: None,
            codex_session_id: None,
            effort: None,
            fast: Some(true),
            ttfb_ms: None,
            ttft_ms: None,
            gen_ms: None,
            aborted: false,
            user_id: None,
            kind: None,
            excerpt: None,
            tenant: None,
            sub_usage: Vec::new(),
            price_class: crate::pricing::PriceClass::STANDARD,
        };
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let subscriber = tracing_subscriber::registry().with(crate::logging::ChannelLayer::new(tx));
        tracing::subscriber::with_default(subscriber, || {
            fold_event(&hub, event.clone(), now());
            let custom = crate::pricing::ModelPrice {
                input: 7.0,
                ..crate::pricing::ModelPrice::zero()
            };
            let overrides = HashMap::from([("gpt-6.1-sol".to_owned(), custom)]);
            let custom_hub = DashboardHub::with_pricing_overrides(&overrides);
            let path = hydrate_tmp("overridden-price");
            custom_hub.arm_persistence(Some(path.clone()));
            fold_event(&custom_hub, event, now());
            let line = std::fs::read_to_string(&path).unwrap();
            let stored: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(stored["priced"], true);
            assert_eq!(stored["cost_usd"], 0.7);
            assert!(serde_json::from_str::<crate::tui::activity::PersistedRequest>(&line).is_ok());
            let _ = std::fs::remove_file(path);
        });
        let line = rx.try_recv().expect("request finished line");
        assert_eq!(line.message, "request finished");
        assert_eq!(line.field("cost"), Some("0.4000"));
        let custom = rx.try_recv().expect("overridden request");
        assert_eq!(custom.field("cost"), Some("0.7000"));
        let doc = seeded_free_doc(&hub);
        let row = doc
            .model_usage
            .iter()
            .find(|m| m.model == "gpt-6.1-sol")
            .expect("row");
        assert!((row.cost_usd - 0.4).abs() < 1e-9, "{}", row.cost_usd);
    }

    /// The document of `hub` at [`now`], with no other traffic seeded.
    fn seeded_free_doc(hub: &DashboardHub) -> DashboardDoc {
        let pool = AccountPool::new(&[oauth_account("a")]);
        pool.evaluate(None, &params(), now());
        dashboard_doc(
            &pool.snapshot(),
            &hub.view(now()),
            &UsageTotals::default(),
            &params(),
            now(),
            &meta(),
        )
    }

    /// Items 6 and 7: an Opus 5.5 request the proxy recorded as served in
    /// fast mode (`fast`) with US-only inference (the class mark) costs 2.2x
    /// standard on its activity row and every aggregate; a Haiku 5.5 one has
    /// no fast price, so its 1M-token prompt takes the long tier ($0.50)
    /// times the 1.1x only.
    #[test]
    fn claude_fast_mode_and_us_inference_price_alike_on_every_aggregate() {
        let hub = DashboardHub::default();
        let at = now() - Duration::from_secs(1);
        let event = |id: u64, model: &str| ActivityEvent::RequestFinished {
            id,
            method: "POST".into(),
            path: "/v1/messages".into(),
            endpoint: crate::tui::Endpoint::Anthropic,
            account: Some("a".into()),
            pool: None,
            status: 200,
            duration: Duration::from_millis(900),
            tokens: Some(TokenCounts {
                input: 1_000_000,
                ..Default::default()
            }),
            group: Some("claude".into()),
            model: Some(model.into()),
            context_model: None,
            codex_context_window: None,
            codex_session_id: None,
            effort: None,
            fast: Some(true),
            ttfb_ms: None,
            ttft_ms: None,
            gen_ms: None,
            aborted: false,
            user_id: None,
            kind: None,
            excerpt: None,
            tenant: Some("k-us".into()),
            sub_usage: Vec::new(),
            price_class: crate::pricing::PriceClass {
                us_inference: true,
                ..crate::pricing::PriceClass::STANDARD
            },
        };
        hub.apply_event(event(61, "claude-opus-5-5"), at);
        hub.apply_event(event(62, "claude-haiku-5-5"), at);
        let doc = seeded_free_doc(&hub);
        let close = |got: f64, want: f64, what: &str| {
            assert!((got - want).abs() < 1e-9, "{what}: {got} != {want}");
        };
        let mut per_request = std::collections::BTreeMap::new();
        for entry in &doc.activity.completed {
            if let CompletedDoc::Request { id, cost_usd, .. } = entry {
                per_request.insert(*id, *cost_usd);
            }
        }
        close(per_request[&61], 4.0 * 2.0 * 1.1, "opus fast + us");
        close(
            per_request[&62],
            0.50 * 1.1,
            "haiku long + us, no fast price",
        );
        let total = per_request[&61] + per_request[&62];
        let rows: f64 = doc.model_usage.iter().map(|m| m.cost_usd).sum();
        close(rows, total, "model rows");
        for gran in ["hour", "day", "month"] {
            let stats: f64 = doc
                .usage_stats
                .iter()
                .filter(|u| u.gran == gran)
                .map(|u| u.cost_usd)
                .sum();
            close(stats, total, gran);
        }
        let tenant = doc
            .tenant_usage
            .iter()
            .find(|t| t.tenant == "k-us")
            .expect("tenant");
        close(tenant.cost_usd, total, "tenant");
    }

    #[test]
    fn explicit_zero_override_is_priced_on_model_and_request_rows() {
        let mut m = meta();
        m.pricing_overrides
            .insert("gpt-5.5".into(), crate::pricing::ModelPrice::zero());
        let value = serde_json::to_value(seeded_doc_with_meta(&m)).unwrap();
        for row in [&value["model_usage"][0], &value["activity"]["completed"][0]] {
            assert_eq!(row["cost_usd"], 0.0);
            assert_eq!(row["priced"], true);
        }
    }

    #[test]
    fn a_named_sub_inference_stays_priced_without_a_parent_model() {
        let hub = DashboardHub::default();
        let mut e = finished_for(1, "a");
        if let ActivityEvent::RequestFinished {
            model, sub_usage, ..
        } = &mut e
        {
            *model = None;
            sub_usage.push(crate::tui::SubUsage {
                model: Some("claude-opus-5-5".into()),
                tokens: TokenCounts {
                    input: 1_000_000,
                    ..Default::default()
                },
                price_class: crate::pricing::PriceClass::STANDARD,
            });
        }
        hub.apply_event(e, now());
        let doc = seeded_free_doc(&hub);
        assert_eq!(doc.client_usage[0].cost_usd, 4.0);
        assert_eq!(doc.tenant_usage[0].cost_usd, 4.0);
        assert_eq!(serde_json::to_value(doc.totals).unwrap()["priced"], false);
        assert_eq!(
            serde_json::to_value(&doc.client_usage[0]).unwrap()["priced"],
            false
        );
        let tenant = serde_json::to_value(&doc.tenant_usage[0]).unwrap();
        assert_eq!(tenant["priced"], false);
        assert_eq!(tenant["models"][0]["priced"], true);
        assert!(matches!(
            doc.activity.completed[0],
            CompletedDoc::Request {
                cost_usd: 4.0,
                priced: Some(false),
                ..
            }
        ));
    }

    #[test]
    fn client_summary_does_not_store_model_history_or_lose_cost_after_rotation() {
        let hub = DashboardHub::default();
        hub.apply_event(finished_for(1, "a"), now());
        for i in 0..=ACTIVITY_TAIL as u64 {
            let mut e = finished_for(i + 2, "a");
            if let ActivityEvent::RequestFinished {
                model,
                tokens,
                status,
                ..
            } = &mut e
            {
                *model = Some(format!("unused-{i}"));
                *tokens = None;
                *status = 502;
            }
            hub.apply_event(e, now() + Duration::from_secs(i));
        }
        let doc = seeded_free_doc(&hub);
        let c = &doc.client_usage[0];
        assert_eq!(
            (c.requests, c.errors),
            (ACTIVITY_TAIL as u64 + 2, ACTIVITY_TAIL as u64 + 1)
        );
        assert_eq!(c.last_seen_ms, (NOW_SECS + ACTIVITY_TAIL as u64) * 1000);
        assert!((c.cost_usd - 0.00007).abs() < 1e-12);
        assert_eq!(doc.tenant_usage[0].models.len(), ACTIVITY_TAIL + 2);
        assert_eq!(serde_json::to_value(c).unwrap()["priced"], false);
        assert_eq!(
            serde_json::to_value(&doc.tenant_usage[0]).unwrap()["priced"],
            false
        );
        // The client summary must not own a map of client × model cells.
        fn fixed_size<T: Copy>(_: T) {}
        fixed_size(hub.view(now()).client_usage[0].stats);
    }

    #[test]
    fn doc_global_cost_reflects_config_pricing_override() {
        // Override gpt-5.5 input to 9.99/1e6, everything else 0 → cost is
        // purely 700 * 9.99 / 1e6 = 0.006993 for the one request.
        let mut overrides = HashMap::new();
        overrides.insert(
            "gpt-5.5".to_string(),
            crate::pricing::ModelPrice {
                input: 9.99,
                output: 0.0,
                cache_read: 0.0,
                cache_creation: 0.0,
                ..crate::pricing::ModelPrice::zero()
            },
        );
        let mut m = meta();
        m.pricing_overrides = overrides.clone();

        let doc = seeded_doc_with_meta(&m);
        let expected = 700.0 * 9.99 / 1_000_000.0;
        assert!((doc.client_usage[0].cost_usd - expected).abs() < 1e-9);
        assert!((doc.tenant_usage[0].cost_usd - expected).abs() < 1e-9);
        assert!(
            (doc.totals.cost_usd - expected).abs() < 1e-9,
            "override global cost {} != {expected}",
            doc.totals.cost_usd
        );
        // And the default (no override) gives a different number, proving the
        // override actually took effect.
        let default_doc = seeded_doc();
        assert!(
            (default_doc.totals.cost_usd - doc.totals.cost_usd).abs() > 1e-6,
            "override must change the cost from the default"
        );
    }

    #[test]
    fn doc_cost_round_trips_through_json() {
        let doc = seeded_doc();
        let value: serde_json::Value = serde_json::to_value(&doc).expect("serialize");
        // Global cost is a plain f64 field on totals.
        assert!(value["totals"]["cost_usd"].is_number());
        // Per-request cost is serialized on the completed request entry.
        let completed = value["activity"]["completed"]
            .as_array()
            .expect("completed array");
        let req = completed
            .iter()
            .find(|e| e["kind"] == "request")
            .expect("a request entry");
        assert!(req["cost_usd"].is_number());

        let parsed: DashboardDoc = serde_json::from_value(value).expect("parse");
        assert!((parsed.totals.cost_usd - doc.totals.cost_usd).abs() < 1e-12);
    }

    #[test]
    fn doc_without_cost_field_parses_to_zero() {
        // A pre-Feature-D document omits cost_usd; the additive serde default
        // keeps it parseable (0.0) so an upgraded client can still attach.
        let doc = seeded_doc();
        let mut value = serde_json::to_value(&doc).expect("serialize");
        value["totals"].as_object_mut().unwrap().remove("cost_usd");
        let parsed: DashboardDoc = serde_json::from_value(value).expect("parse");
        assert_eq!(parsed.totals.cost_usd, 0.0);
    }

    #[test]
    fn doc_carries_windowed_heatmap_cells_per_window() {
        // The seeded hub folds one finished codex/gpt-5.5 request on account
        // "a" (issue #23): both the 24h and 72h windows must carry a cell for
        // (codex, gpt-5.5, a) with the right counts.
        let doc = seeded_doc();
        // One slice per retained window.
        assert_eq!(doc.windowed.len(), 2);
        let labels: Vec<&str> = doc.windowed.iter().map(|w| w.window.as_str()).collect();
        assert_eq!(labels, vec!["24h", "72h"]);

        for slice in &doc.windowed {
            let cell = slice
                .cells
                .iter()
                .find(|c| c.group == "codex" && c.model == "gpt-5.5" && c.account == "a")
                .unwrap_or_else(|| panic!("missing cell in {} window", slice.window));
            assert_eq!(cell.requests, 1);
            assert_eq!(cell.ok, 1);
            assert_eq!(cell.errors, 0);
            assert_eq!(cell.tokens_in, 700);
            assert_eq!(cell.tokens_out, 300);
            assert_eq!(cell.cache_read, 120);
            // tokens() intensity = in + out + cache_read + cache_creation.
            assert_eq!(cell.tokens, 700 + 300 + 120);
        }
    }

    #[test]
    fn doc_without_windowed_field_parses_to_empty() {
        // A pre-#23 daemon's document predates `windowed` — the additive serde
        // default keeps it parseable so an upgraded client can still attach.
        let doc = seeded_doc();
        let mut value = serde_json::to_value(&doc).expect("serialize");
        value.as_object_mut().unwrap().remove("windowed");
        let parsed: DashboardDoc = serde_json::from_value(value).expect("parse");
        assert!(parsed.windowed.is_empty());
    }

    #[test]
    fn doc_without_model_usage_field_parses_to_empty() {
        // An older daemon's document predates `model_usage` — additive default
        // keeps it parseable so an upgraded client can still attach (req23/33).
        let doc = seeded_doc();
        let mut value = serde_json::to_value(&doc).expect("serialize");
        value.as_object_mut().unwrap().remove("model_usage");
        let parsed: DashboardDoc = serde_json::from_value(value).expect("parse");
        assert!(parsed.model_usage.is_empty());
    }

    #[test]
    fn doc_carries_email_anonymous_and_defaults_false_for_old_docs() {
        // The doc surfaces the live setting (from DocMeta), keeps names REAL
        // (T1), and an older daemon's doc (no field) parses to false so the
        // attach client falls back to no masking.
        let mut m = meta();
        m.email_anonymous = true;
        let doc = seeded_doc_with_meta(&m);
        assert!(doc.email_anonymous);
        assert_eq!(doc.accounts[0].name, "a", "doc names stay real");

        let mut value = serde_json::to_value(&doc).expect("serialize");
        assert_eq!(value["email_anonymous"], true, "carried on the wire");
        value.as_object_mut().unwrap().remove("email_anonymous");
        let parsed: DashboardDoc = serde_json::from_value(value).expect("parse");
        assert!(!parsed.email_anonymous, "older daemon → false");
    }

    #[test]
    fn doc_without_cost_fields_parses_to_zero_defaults() {
        // An older daemon's doc predates `ModelUsageDoc::cost_usd` and the
        // `ClientUsageDoc` cost_usd/last_seen_ms fields (issue #62 S1) —
        // additive `#[serde(default)]` keeps it parseable, all three read 0.
        let doc = seeded_doc();
        let mut value = serde_json::to_value(&doc).expect("serialize");
        for row in value["model_usage"].as_array_mut().expect("model rows") {
            row.as_object_mut().unwrap().remove("cost_usd");
        }
        for row in value["client_usage"].as_array_mut().expect("client rows") {
            let obj = row.as_object_mut().unwrap();
            obj.remove("cost_usd");
            obj.remove("last_seen_ms");
        }
        let parsed: DashboardDoc = serde_json::from_value(value).expect("parse");
        // Non-vacuous: the seeded doc has rows on both surfaces.
        assert!(!parsed.model_usage.is_empty());
        assert!(!parsed.client_usage.is_empty());
        assert!(parsed.model_usage.iter().all(|m| m.cost_usd.abs() < 1e-12));
        assert!(parsed
            .client_usage
            .iter()
            .all(|c| c.cost_usd.abs() < 1e-12 && c.last_seen_ms == 0));
    }

    #[test]
    fn doc_round_trips_cost_fields() {
        // The new additive fields survive serialize→parse (issue #62 S1) and
        // are PRESENT on the wire (no skip_serializing), so a newer client
        // can rely on the keys existing in a fresh daemon's doc.
        let doc = seeded_doc();
        let json = serde_json::to_string(&doc).expect("serialize");
        let parsed: DashboardDoc = serde_json::from_str(&json).expect("parse");
        assert!(doc.model_usage[0].cost_usd > 0.0, "seeded row is priced");
        assert!((parsed.model_usage[0].cost_usd - doc.model_usage[0].cost_usd).abs() < 1e-12);

        let value: serde_json::Value = serde_json::from_str(&json).expect("value");
        let client = &value["client_usage"][0];
        assert!(client.get("cost_usd").is_some(), "on the wire");
        assert!(client.get("last_seen_ms").is_some(), "on the wire");
        assert!((parsed.client_usage[0].cost_usd - doc.totals.cost_usd).abs() < 1e-12);
        assert_eq!(
            parsed.client_usage[0].last_seen_ms,
            epoch_ms(now() - Duration::from_secs(58))
        );
    }

    #[test]
    fn doc_without_data_quality_field_parses_to_canonical_labels() {
        // An older daemon's doc predates `data_quality` (issue #62 S2) — the
        // additive serde default fills the EXACT canonical wording, so a
        // client renders the same bytes whether or not the field was on the
        // wire (the old-daemon fallback IS the default, by construction).
        let doc = seeded_doc();
        let mut value = serde_json::to_value(&doc).expect("serialize");
        value.as_object_mut().unwrap().remove("data_quality");
        let parsed: DashboardDoc = serde_json::from_value(value).expect("parse");
        assert_eq!(parsed.data_quality.model_usage, "hydrated activity/runtime");
        assert_eq!(parsed.data_quality.windowed, "best effort");
        assert_eq!(parsed.data_quality.cost, "API-equivalent estimate");
        assert_eq!(
            parsed.data_quality.cache,
            "missing fields shown as unavailable"
        );
    }

    #[test]
    fn doc_round_trips_data_quality_labels() {
        // A fresh daemon puts the canonical labels ON the wire (no
        // skip_serializing — clients may rely on the keys existing) and they
        // survive serialize→parse unchanged.
        let doc = seeded_doc();
        let value = serde_json::to_value(&doc).expect("serialize");
        assert_eq!(
            value["data_quality"]["model_usage"],
            "hydrated activity/runtime"
        );
        assert_eq!(value["data_quality"]["windowed"], "best effort");
        assert_eq!(value["data_quality"]["cost"], "API-equivalent estimate");
        assert_eq!(
            value["data_quality"]["cache"],
            "missing fields shown as unavailable"
        );
        let parsed: DashboardDoc = serde_json::from_value(value).expect("parse");
        assert_eq!(parsed.data_quality, doc.data_quality);
    }

    #[test]
    fn totals_cost_is_sum_of_model_row_costs() {
        // Feature D invariant: the global cost is the sum of the per-row
        // costs — each model prices its own tokens, so no other aggregation
        // is correct.
        let doc = seeded_doc();
        let sum: f64 = doc.model_usage.iter().map(|m| m.cost_usd).sum();
        assert!(sum > 0.0, "non-vacuous: seeded rows carry cost");
        assert!((doc.totals.cost_usd - sum).abs() < 1e-9);
    }

    #[test]
    fn model_row_cost_matches_pricing_from_parts() {
        // The seeded row is codex/gpt-5.5 with 700 in / 300 out / 120
        // cache-read, all of it one Fast request (#278): 700*12.5/1e6 +
        // 300*75/1e6 + 120*1.25/1e6 = 0.0314 (meta() carries no pricing
        // overrides). The row keeps the Fast tokens as a class share.
        let doc = seeded_doc();
        let m = &doc.model_usage[0];
        assert_eq!(m.model, "gpt-5.5");
        let expected = fast_cost(&m.model, &m.token_counts());
        assert!((m.cost_usd - expected).abs() < 1e-12);
        assert!((m.cost_usd - 0.0314).abs() < 1e-9, "got {}", m.cost_usd);
        assert_eq!(m.price_classes.len(), 1);
    }

    #[test]
    fn doc_round_trips_through_json() {
        let doc = seeded_doc();
        let json = serde_json::to_string(&doc).expect("serialize");
        let parsed: DashboardDoc = serde_json::from_str(&json).expect("parse");
        assert_eq!(parsed.accounts.len(), doc.accounts.len());
        assert_eq!(parsed.accounts[0].name, "a");
        assert_eq!(
            parsed.accounts[0]
                .seven_day
                .as_ref()
                .expect("window")
                .fetched_at_ms,
            doc.accounts[0]
                .seven_day
                .as_ref()
                .expect("window")
                .fetched_at_ms
        );
        assert_eq!(
            parsed.activity.completed.len(),
            doc.activity.completed.len()
        );
        assert_eq!(parsed.model_usage.len(), doc.model_usage.len());
        assert_eq!(parsed.model_usage[0].model, "gpt-5.5");
        assert_eq!(parsed.model_usage[0].in_flight, 1);
        assert_eq!(parsed.logs[0].level, "INFO");
        // The JSON keys stay status-compatible ("type", not "kind").
        let value: serde_json::Value = serde_json::from_str(&json).expect("value");
        assert_eq!(value["accounts"][0]["type"], "oauth");
        assert!(value["accounts"][0]["seven_day"]["resets_in_secs"].is_u64());
        assert!(
            value["accounts"][0].get("five_hour").is_none(),
            "no 5h window on the wire: {}",
            value["accounts"][0]
        );
        assert!(
            value["select_params"].get("five_hour_max").is_none(),
            "no 5h ceiling on the wire: {}",
            value["select_params"]
        );
    }

    #[test]
    fn activity_tail_caps_at_capacity() {
        let hub = DashboardHub::default();
        let seeded = ACTIVITY_TAIL as u64 + 30;
        for i in 0..seeded {
            hub.apply_event(
                ActivityEvent::RequestFinished {
                    id: i,
                    method: "POST".into(),
                    path: format!("/v1/messages/{i}"),
                    endpoint: crate::tui::Endpoint::Anthropic,
                    account: Some("a".into()),
                    pool: None,
                    status: 200,
                    duration: Duration::from_millis(10),
                    tokens: None,
                    group: None,
                    model: None,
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
                    kind: None,
                    excerpt: None,
                    tenant: None,
                    sub_usage: Vec::new(),
                    price_class: crate::pricing::PriceClass::STANDARD,
                },
                now() - Duration::from_secs(seeded - i),
            );
        }
        let view = hub.view(now());
        assert_eq!(view.completed.len(), ACTIVITY_TAIL);
        // Newest first: the last-applied id leads.
        let newest = seeded - 1;
        match &view.completed[0].body {
            CompletedBody::Request { path, .. } => {
                assert_eq!(path, &format!("/v1/messages/{newest}"))
            }
            other => panic!("expected request, got {other:?}"),
        }
    }

    /// Throwaway on-disk activity log for the hydration tests.
    fn hydrate_tmp(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "llmux-hub-hydrate-{}-{}-{tag}.jsonl",
            std::process::id(),
            ulid::Ulid::new()
        ))
    }

    fn finished_for(id: u64, account: &str) -> ActivityEvent {
        ActivityEvent::RequestFinished {
            id,
            method: "POST".into(),
            path: "/v1/messages".into(),
            endpoint: crate::tui::Endpoint::Anthropic,
            account: Some(account.into()),
            pool: None,
            status: 200,
            duration: Duration::from_millis(10),
            tokens: Some(TokenCounts {
                missing: Default::default(),
                input: 10,
                output: 5,
                cache_read: None,
                cache_creation: None,
                cache_creation_extended: None,
                web_search_requests: None,
            }),
            group: Some("claude".into()),
            model: Some("sonnet".into()),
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
            kind: None,
            excerpt: None,
            tenant: None,
            sub_usage: Vec::new(),
            price_class: crate::pricing::PriceClass::STANDARD,
        }
    }

    #[test]
    fn missing_usage_is_not_a_free_request_on_disk_or_replay() {
        let path = hydrate_tmp("absent-usage");
        let hub = DashboardHub::default();
        hub.arm_persistence(Some(path.clone()));
        for id in 1..=3 {
            let mut event = finished_for(id, "a");
            if let ActivityEvent::RequestFinished {
                account,
                group,
                tokens,
                status,
                ..
            } = &mut event
            {
                *tokens = (id == 3).then_some(TokenCounts::default());
                if id == 1 {
                    *group = None;
                    *account = None;
                    *status = 400;
                }
            }
            hub.apply_event(event, now());
        }
        let replay = DashboardHub::default();
        replay.hydrate_persisted(Some(&path), u64::MAX);
        let stored = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_file(path);
        let records: Vec<serde_json::Value> = stored
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(records.len(), 3);
        for row in &records {
            assert_eq!(row["priced"], row["id"] != 2, "{row}");
        }
        for h in [&hub, &replay] {
            let doc = seeded_free_doc(h);
            let mut rows = doc
                .activity
                .completed
                .iter()
                .filter_map(|r| match r {
                    CompletedDoc::Request { id, priced, .. } => Some((*id, *priced)),
                    _ => None,
                })
                .collect::<Vec<_>>();
            rows.sort();
            assert_eq!(rows, [(1, Some(true)), (2, Some(false)), (3, Some(true))]);
        }
    }

    #[test]
    fn token_counts_in_legacy_history_do_not_hide_missing_inference_usage() {
        let path = hydrate_tmp("count-history");
        let mut rows = Vec::new();
        for (id, method, route, tokens) in [
            (1, "POST", "/v1/messages/count_tokens", None),
            (
                2,
                "POST",
                "/v1/messages/count_tokens?beta=true",
                Some(TokenCounts::default()),
            ),
            (3, "GET", "/v1/messages/count_tokens", None),
            (4, "POST", "/v1/messages?count_tokens", None),
            (5, "POST", "/v1/messages/count_tokens/other", None),
        ] {
            let mut row = finished_for(id, "a");
            if let ActivityEvent::RequestFinished {
                method: m,
                path: p,
                tokens: t,
                ..
            } = &mut row
            {
                *m = method.into();
                *p = route.into();
                *t = tokens;
            }
            rows.push(row);
        }
        let reader = DashboardHub::default();
        for row in &rows[..2] {
            crate::tui::activity::persist_priced_request(&path, row, now(), None);
        }
        reader.hydrate_persisted(Some(&path), u64::MAX);
        let _ = std::fs::remove_file(path);
        let doc = seeded_free_doc(&reader);
        assert_eq!(doc.model_usage[0].priced, Some(true));
        assert_eq!(doc.model_usage[0].non_inference_requests, 2);
        assert_eq!(
            serde_json::to_value(&doc.client_usage[0]).unwrap()["priced"],
            true
        );
        assert_eq!(
            serde_json::to_value(&doc.tenant_usage[0]).unwrap()["priced"],
            true
        );
        assert!(doc
            .usage_stats
            .iter()
            .all(|s| s.priced && s.missing.is_empty()));
        for event in rows.into_iter().skip(2) {
            let hub = DashboardHub::default();
            hub.apply_event(event, now());
            assert_eq!(seeded_free_doc(&hub).model_usage[0].priced, Some(false));
        }
    }

    #[test]
    fn metering_damaged_path_does_not_remove_a_saved_quote_from_history() {
        let path = hydrate_tmp("damaged-path");
        let event = finished_for(1, "a");
        let mut row = serde_json::to_value(
            crate::tui::activity::PersistedRequest::from_event(&event, now()).unwrap(),
        )
        .unwrap();
        row["path"] = serde_json::Value::Null;
        row["priced"] = true.into();
        row["cost_usd"] = 0.6.into();
        std::fs::write(&path, format!("{row}\n")).unwrap();
        let reader = DashboardHub::default();
        reader.hydrate_persisted(Some(&path), u64::MAX);
        let doc = seeded_free_doc(&reader);
        assert_eq!(doc.model_usage.len(), 1);
        assert_eq!(doc.model_usage[0].tokens_in, 10);
        assert!(doc.activity.completed.iter().any(|r| matches!(r, CompletedDoc::Request { id:1, cost_usd, priced:Some(true),.. } if *cost_usd == 0.6)));
    }

    #[test]
    fn metering_group_rate_belongs_to_the_quote_not_the_display_name() {
        use crate::pricing::{ModelPrice, PriceClass};
        let provider = "claude-future-9";
        let billed = TokenCounts::measured(Some(1_000_000), Some(0));
        let event = |id, primary: &str, advisor: Option<&str>| {
            let mut e = finished_for(id, "a");
            if let ActivityEvent::RequestFinished {
                model,
                tokens,
                sub_usage,
                ..
            } = &mut e
            {
                *model = Some(primary.into());
                *tokens = Some(billed);
                if let Some(n) = advisor {
                    sub_usage.push(crate::tui::SubUsage {
                        model: Some(n.into()),
                        tokens: billed,
                        price_class: PriceClass::STANDARD,
                    });
                }
            }
            e
        };
        let path = hydrate_tmp("group-rate");
        let writer = DashboardHub::default();
        writer.arm_persistence(Some(path.clone()));
        writer.apply_event(event(1, "opus", Some(provider)), now());
        writer.apply_event(event(2, provider, None), now());
        writer.apply_event(event(3, "claude-opus-5-5-20261007", None), now());
        let bytes = std::fs::read_to_string(&path).unwrap();
        let check = |r: &serde_json::Value, cost: f64, group_rate: bool| {
            assert_eq!(r["cost_usd"], cost, "{r}");
            assert_eq!(r["priced"], true, "fallback estimates remain useful: {r}");
            assert_eq!(
                r["group_rate"].as_bool().unwrap_or_default(),
                group_rate,
                "{r}"
            );
        };
        for (line, expected) in bytes.lines().zip([9.0, 5.0, 4.0]) {
            check(
                &serde_json::from_str(line).unwrap(),
                expected,
                expected != 4.0,
            );
        }
        for override_rate in [false, true] {
            let mut config = meta();
            if override_rate {
                config
                    .pricing_overrides
                    .insert(provider.into(), ModelPrice::zero());
            }
            let reader = DashboardHub::with_pricing_overrides(&config.pricing_overrides);
            reader.hydrate_persisted(Some(&path), u64::MAX);
            let pool = AccountPool::new(&[oauth_account("a")]);
            let doc = serde_json::to_value(dashboard_doc(
                &pool.snapshot(),
                &reader.view(now()),
                &UsageTotals::default(),
                &params(),
                now(),
                &config,
            ))
            .unwrap();
            // Hydration also emits a note, which is not a fourth request.
            let completed: Vec<_> = doc["activity"]["completed"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|r| r["kind"] == "request")
                .collect();
            let mut ids = completed
                .iter()
                .map(|r| r["id"].as_u64().unwrap())
                .collect::<Vec<_>>();
            ids.sort_unstable();
            assert_eq!(ids, [1, 2, 3]);
            for request in completed {
                let id = request["id"].as_u64().unwrap();
                check(request, [0.0, 9.0, 5.0, 4.0][id as usize], id != 3);
            }
            for row in [
                &doc["totals"],
                &doc["client_usage"][0],
                &doc["tenant_usage"][0],
            ] {
                check(row, if override_rate { 8.0 } else { 18.0 }, !override_rate);
            }
            for rows in [
                &doc["model_usage"],
                &doc["usage_stats"],
                &doc["tenant_usage"][0]["models"],
            ] {
                let mut unknown = 0;
                for cell in rows.as_array().unwrap() {
                    let estimated = cell["model"] == provider;
                    unknown += usize::from(estimated);
                    let cost = if !estimated {
                        4.0
                    } else if override_rate {
                        0.0
                    } else {
                        10.0
                    };
                    check(cell, cost, estimated && !override_rate);
                }
                assert_eq!(unknown, if rows == &doc["usage_stats"] { 3 } else { 1 });
            }
        }
    }

    #[test]
    fn local_quotes_need_no_model_rate_and_never_mask_a_real_inference() {
        let path = hydrate_tmp("local-only");
        let writer = DashboardHub::default();
        writer.arm_persistence(Some(path.clone()));
        let finish = |id, local, counts| {
            let mut event = finished_for(id, "a");
            if let ActivityEvent::RequestFinished {
                group,
                model,
                path,
                tokens,
                price_class,
                ..
            } = &mut event
            {
                *group = Some("openrouter".into());
                *model = Some("vendor/unlisted".into());
                *tokens = counts;
                if local {
                    *path = "/v1/messages/count_tokens".into();
                    *price_class = crate::pricing::PriceClass::NON_INFERENCE;
                }
            }
            event
        };
        writer.apply_event(finish(1, true, None), now());
        let stored: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(stored["priced"], true);
        assert_eq!(stored["price_class"]["non_inference"], true);
        assert!(stored["tokens"].is_null());
        let check = |hub: &DashboardHub, requests, local, priced: bool, missing: bool| {
            let doc = seeded_free_doc(hub);
            let row = &doc.model_usage[0];
            assert_eq!(
                (row.requests, row.priced, row.cost_usd),
                (requests, Some(priced), 0.0)
            );
            assert_eq!(row.non_inference_requests, local);
            assert_eq!(
                serde_json::to_value(&doc.client_usage[0]).unwrap()["priced"],
                priced
            );
            assert_eq!(
                serde_json::to_value(&doc.tenant_usage[0]).unwrap()["priced"],
                priced
            );
            assert_eq!(!row.missing.is_empty(), missing);
            assert_eq!(doc.usage_stats.len(), 3);
            for bucket in doc.usage_stats {
                assert_eq!(
                    (bucket.requests, bucket.priced, bucket.missing),
                    (requests, priced, row.missing)
                );
                assert_eq!(bucket.rate_known, Some(false));
            }
        };
        check(&writer, 1, 1, true, false);
        let replay = DashboardHub::default();
        replay.apply_event(finish(2, true, None), now());
        replay.hydrate_persisted(Some(&path), u64::MAX);
        let _ = std::fs::remove_file(path);
        check(&replay, 2, 2, true, false);
        replay.apply_event(finish(3, false, Some(TokenCounts::default())), now());
        check(&replay, 3, 2, false, false);
        replay.apply_event(finish(4, false, None), now());
        replay.apply_event(finish(5, true, None), now());
        check(&replay, 5, 3, false, true);
    }

    #[test]
    fn one_sided_quotes_keep_their_subtotals_and_gaps_across_hydration() {
        let path = hydrate_tmp("partial-counters");
        let writer = DashboardHub::default();
        writer.arm_persistence(Some(path.clone()));
        let event = |id, input, output| {
            let mut e = finished_for(id, "a");
            if let ActivityEvent::RequestFinished { model, tokens, .. } = &mut e {
                *model = Some("claude-opus-5-5".into());
                *tokens = Some(TokenCounts::measured(input, output));
            }
            e
        };
        writer.apply_event(event(1, Some(1_000_000), None), now());
        writer.apply_event(event(2, None, Some(50_000)), now());
        let stored = std::fs::read_to_string(&path).unwrap();
        let records: Vec<serde_json::Value> = stored
            .lines()
            .map(|s| serde_json::from_str(s).unwrap())
            .collect();
        assert_eq!(records.len(), 2);
        for (r, side, usd) in [(&records[0], "output", 4.0), (&records[1], "input", 1.0)] {
            assert_eq!(r["tokens"]["missing"][side], true);
            assert_eq!(r["cost_usd"], usd);
            assert_eq!(r["priced"], false);
        }
        let reader = DashboardHub::default();
        reader.apply_event(event(3, Some(0), Some(0)), now());
        reader.hydrate_persisted(Some(&path), u64::MAX);
        // The previous converter defaulted each absent counter to zero without
        // writing coverage or quotes. Replaying those bytes must agree with live.
        let legacy = DashboardHub::default();
        let mut lines = String::new();
        for mut r in records {
            let obj = r.as_object_mut().unwrap();
            obj.remove("priced");
            obj.remove("cost_usd");
            obj.remove("explicit_zeros");
            r["tokens"].as_object_mut().unwrap().remove("missing");
            lines.push_str(&format!("{r}\n"));
        }
        std::fs::write(&path, lines).unwrap();
        legacy.hydrate_persisted(Some(&path), u64::MAX);
        legacy.apply_event(event(3, Some(0), Some(0)), now());
        writer.apply_event(event(3, Some(0), Some(0)), now());
        let _ = std::fs::remove_file(path);
        for h in [&writer, &reader, &legacy] {
            let doc = seeded_free_doc(h);
            let mut rows: Vec<_> = doc
                .activity
                .completed
                .iter()
                .filter_map(|r| match r {
                    CompletedDoc::Request {
                        id,
                        tokens: Some(t),
                        cost_usd,
                        priced,
                        ..
                    } => Some((*id, t.missing.input, t.missing.output, *cost_usd, *priced)),
                    _ => None,
                })
                .collect();
            rows.sort_by_key(|r| r.0);
            assert_eq!(
                rows,
                [
                    (1, false, true, 4.0, Some(false)),
                    (2, true, false, 1.0, Some(false)),
                    (3, false, false, 0.0, Some(true))
                ]
            );
            let model = &doc.model_usage[0];
            assert_eq!(
                (model.requests, model.priced, model.cost_usd),
                (3, Some(false), 5.0)
            );
            assert_eq!(doc.client_usage[0].cost_usd, 5.0);
            for row in [
                serde_json::to_value(&doc.client_usage[0]).unwrap(),
                serde_json::to_value(&doc.tenant_usage[0]).unwrap(),
                serde_json::to_value(&doc.tenant_usage[0].models[0]).unwrap(),
            ] {
                assert_eq!(row["cost_usd"], 5.0);
                assert_eq!(row["priced"], false);
            }
            for row in [
                serde_json::to_value(&doc.tenant_usage[0]).unwrap(),
                serde_json::to_value(&doc.tenant_usage[0].models[0]).unwrap(),
            ] {
                assert_eq!(
                    row["missing"],
                    serde_json::json!({"input":true,"output":true})
                );
            }
            assert!(model.missing.input && model.missing.output);
            assert_eq!(doc.usage_stats.len(), 3);
            for bucket in &doc.usage_stats {
                assert_eq!(
                    (bucket.requests, bucket.priced, bucket.cost_usd),
                    (3, false, 5.0)
                );
                assert_eq!(bucket.missing, model.missing);
                assert_eq!(bucket.rate_known, Some(true));
            }
        }
    }

    #[test]
    fn request_finish_timestamp_is_identical_in_history_live_and_replay() {
        let path = hydrate_tmp("finish-ms");
        let hub = DashboardHub::default();
        hub.arm_persistence(Some(path.clone()));
        let at = now() - Duration::from_nanos(123_456);
        hub.apply_event(finished_for(7, "a"), at);
        let stored: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let replay = DashboardHub::default();
        replay.hydrate_persisted(Some(&path), u64::MAX);
        let _ = std::fs::remove_file(path);
        assert_eq!(stored["ts_ms"], NOW_SECS * 1000 - 1);
        for h in [&hub, &replay] {
            let doc = seeded_free_doc(h);
            let row = doc
                .activity
                .completed
                .iter()
                .find_map(|r| match r {
                    CompletedDoc::Request { id: 7, at_ms, .. } => Some(*at_ms),
                    _ => None,
                })
                .unwrap();
            assert_eq!(row, stored["ts_ms"]);
        }
    }

    #[test]
    fn replay_preserves_request_quotes_when_overrides_change_or_disappear() {
        use crate::pricing::ModelPrice;
        let path = hydrate_tmp("request-quotes");
        let custom = "vendor/override-only";
        let rate = ModelPrice {
            input: 4.0,
            ..ModelPrice::zero()
        };
        let writer = DashboardHub::with_pricing_overrides(&HashMap::from([(custom.into(), rate)]));
        writer.arm_persistence(Some(path.clone()));
        let mut event = finished_for(1, "a");
        if let ActivityEvent::RequestFinished {
            group,
            model,
            tokens,
            ..
        } = &mut event
        {
            *group = Some("openrouter".into());
            *model = Some(custom.into());
            *tokens = Some(TokenCounts {
                input: 1_000_000,
                ..Default::default()
            });
        }
        writer.apply_event(event, now());
        let original = std::fs::read(&path).unwrap();
        for free_override in [false, true] {
            let mut m = meta();
            if free_override {
                m.pricing_overrides
                    .insert(custom.into(), ModelPrice::zero());
            }
            let reader = DashboardHub::with_pricing_overrides(&m.pricing_overrides);
            let cut = reader.arm_persistence(Some(path.clone()));
            reader.hydrate_persisted(Some(&path), cut);
            let doc = dashboard_doc(
                &AccountPool::new(&[]).snapshot(),
                &reader.view(now()),
                &UsageTotals::default(),
                &params(),
                now(),
                &m,
            );
            let row = &doc.activity.completed[1]; // hydration note first
            assert!(
                matches!(row, CompletedDoc::Request { cost_usd, priced: Some(true), .. } if *cost_usd == 4.0),
                "{row:?}"
            );
            // Model reports still price the saved token counts at current rates.
            assert_eq!(doc.client_usage[0].cost_usd, 0.0);
            assert_eq!(doc.tenant_usage[0].cost_usd, 0.0);
            assert_eq!(doc.model_usage[0].priced, Some(free_override));
            assert_eq!(
                serde_json::to_value(&doc.client_usage[0]).unwrap()["priced"],
                free_override
            );
            assert_eq!(
                serde_json::to_value(&doc.tenant_usage[0]).unwrap()["priced"],
                free_override
            );
            assert_eq!(doc.model_usage[0].cost_usd, 0.0);
            assert_eq!(std::fs::read(&path).unwrap(), original);
        }
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn replay_preserves_request_quotes_for_free_and_partial_but_prices_legacy_rows() {
        use crate::pricing::RequestPrice;
        use crate::tui::activity::persist_priced_request;
        let path = hydrate_tmp("legacy-quotes");
        let free = RequestPrice {
            group_rate: false,
            usd: 0.0,
            priced: true,
        };
        let partial = RequestPrice {
            group_rate: false,
            usd: 2.0,
            priced: false,
        };
        persist_priced_request(&path, &finished_for(1, "a"), now(), Some(free));
        persist_priced_request(&path, &finished_for(2, "a"), now(), Some(partial));
        persist_priced_request(&path, &finished_for(3, "a"), now(), None);
        let reader = DashboardHub::default();
        reader.hydrate_persisted(Some(&path), u64::MAX);
        let doc = seeded_free_doc(&reader);
        let _ = std::fs::remove_file(path);
        let rows: Vec<_> = doc
            .activity
            .completed
            .iter()
            .filter_map(|row| match row {
                CompletedDoc::Request {
                    id,
                    cost_usd,
                    priced,
                    ..
                } => Some((*id, *cost_usd, *priced)),
                _ => None,
            })
            .collect();
        // Legacy Sonnet: ten fresh and five output tokens at $2/$10 per million.
        assert_eq!((rows[0].0, rows[0].2), (3, Some(true)));
        assert!((rows[0].1 - 0.00007).abs() < 1e-12);
        assert_eq!(rows[1..], [(2, 2.0, Some(false)), (1, 0.0, Some(true))]);
    }

    #[test]
    fn client_and_tenant_costs_merge_old_counters_behind_live_once() {
        use crate::pricing::ModelPrice;
        let path = hydrate_tmp("client-tenant-merge");
        let event = |id| {
            let mut e = finished_for(id, "account");
            if let ActivityEvent::RequestFinished {
                tenant,
                user_id,
                tokens,
                model,
                ..
            } = &mut e
            {
                *tenant = Some("k-shared".into());
                *user_id = Some("editor".into());
                *model = Some("claude-opus-5-5".into());
                *tokens = Some(TokenCounts {
                    input: 1_000_000,
                    ..Default::default()
                });
            }
            e
        };
        let old = DashboardHub::default();
        old.arm_persistence(Some(path.clone()));
        let first = now() - Duration::from_secs(100);
        old.apply_event(event(1), first);
        let mut m = meta();
        m.pricing_overrides.insert(
            "claude-opus-5-5".into(),
            ModelPrice {
                input: 7.0,
                ..ModelPrice::zero()
            },
        );
        let hub = DashboardHub::with_pricing_overrides(&m.pricing_overrides);
        let cut = hub.arm_persistence(Some(path.clone()));
        hub.apply_event(event(2), now());
        let before = hub.view(now());
        hub.hydrate_persisted(Some(&path), cut);
        let _ = std::fs::remove_file(path);
        let doc = dashboard_doc(
            &AccountPool::new(&[]).snapshot(),
            &hub.view(now()),
            &UsageTotals::default(),
            &params(),
            now(),
            &m,
        );
        assert_eq!(before.client_usage[0].stats.totals.requests, 1);
        assert_eq!(doc.client_usage.len(), 1);
        let c = &doc.client_usage[0];
        assert_eq!(
            (
                c.client.as_str(),
                c.requests,
                c.tokens_in,
                c.cost_usd,
                c.last_seen_ms
            ),
            ("editor", 2, 2_000_000, 14.0, epoch_ms(now()))
        );
        assert_eq!(doc.tenant_usage.len(), 1);
        let t = &doc.tenant_usage[0];
        assert_eq!(
            (t.tenant.as_str(), t.requests, t.cost_usd),
            ("k-shared", 2, 14.0)
        );
        assert_eq!((t.first_ms, t.last_ms), (epoch_ms(first), epoch_ms(now())));
        assert_eq!(t.models.len(), 1);
        assert_eq!(
            (
                t.models[0].requests,
                t.models[0].tokens_in,
                t.models[0].cost_usd
            ),
            (2, 2_000_000, 14.0)
        );
        assert!(doc.activity.completed.iter().any(|row| matches!(
            row,
            CompletedDoc::Request {
                id: 1,
                cost_usd: 4.0,
                priced: Some(true),
                ..
            }
        )));
    }

    /// The full lazy-hydration sequence a real serve runs: arm (cut captured),
    /// live traffic folds AND appends past the cut, then background hydration
    /// merges history behind it — every request counted exactly once, live
    /// rows in front, completion note on top.
    #[test]
    fn hydrate_persisted_merges_history_behind_live_without_double_count() {
        let path = hydrate_tmp("merge");
        // Two pre-boot historical records on disk.
        for (id, ts) in [(1, 100), (2, 200)] {
            crate::tui::activity::persist_priced_request(
                &path,
                &finished_for(id, "hist"),
                SystemTime::UNIX_EPOCH + Duration::from_secs(ts),
                None,
            );
        }

        let hub = DashboardHub::default();
        let cut = hub.arm_persistence(Some(path.clone()));
        assert!(cut > 0, "cut = pre-boot file length");
        // Live request while history is "still loading": folds into the hub
        // AND appends to the same file past the cut.
        hub.apply_event(finished_for(3, "live"), now());

        let loading = || hub.view(SystemTime::now()).history_loading;
        assert!(loading(), "its sums are too low until then");
        hub.hydrate_persisted(Some(&path), cut);
        assert!(!loading());

        let view = hub.view(now());
        assert_eq!(
            view.global_totals.requests, 3,
            "2 history + 1 live; the live append past the cut is not re-replayed"
        );
        assert_eq!(view.account_totals.get("hist").map(|t| t.requests), Some(2));
        assert_eq!(view.account_totals.get("live").map(|t| t.requests), Some(1));
        // Ring: completion note on top (it is the newest entry), then the live
        // request, then history behind it.
        match &view.completed[0].body {
            CompletedBody::Note { text, error } => {
                assert!(
                    text.contains("history loaded: 2"),
                    "completion note names the merged count: {text}"
                );
                assert!(!error);
            }
            other => panic!("expected the hydration note first, got {other:?}"),
        }
        let accounts: Vec<Option<String>> = view.completed[1..]
            .iter()
            .map(|c| match &c.body {
                CompletedBody::Request { account, .. } => account.clone(),
                other => panic!("expected requests behind the note, got {other:?}"),
            })
            .collect();
        assert_eq!(
            accounts,
            vec![
                Some("live".into()),
                Some("hist".into()),
                Some("hist".into())
            ],
            "live row stays in front, history behind"
        );
        let _ = std::fs::remove_file(&path);
    }

    /// `.prd/28` T4 3d: `last_served` is each tenant's newest request a
    /// subscription served, from live folds only — an error answer, a request
    /// no subscription served and hydrated history never set it, and one
    /// tenant's request never shows as another's.
    #[test]
    fn last_served_is_per_tenant_live_and_served_only() {
        let finished = |id: u64, tenant: &str, account: Option<&str>, status: u16| {
            let mut event = finished_for(id, account.unwrap_or("-"));
            if let ActivityEvent::RequestFinished {
                tenant: t,
                account: a,
                pool,
                status: s,
                ..
            } = &mut event
            {
                *t = Some(tenant.into());
                *a = account.map(str::to_string);
                *pool = account.map(|_| "key:k-1".to_string());
                *s = status;
            }
            event
        };
        let path = hydrate_tmp("last-served");
        crate::tui::activity::persist_priced_request(
            &path,
            &finished(1, "k-old", Some("hist"), 200),
            SystemTime::UNIX_EPOCH + Duration::from_secs(100),
            None,
        );
        let hub = DashboardHub::default();
        let cut = hub.arm_persistence(Some(path.clone()));
        hub.hydrate_persisted(Some(&path), cut);
        assert_eq!(hub.last_served("k-old"), None, "history is not live");

        let t0 = now();
        hub.apply_event(finished(2, "k-1", Some("a"), 200), t0);
        hub.apply_event(
            finished(3, "k-1", Some("b"), 429),
            t0 + Duration::from_secs(1),
        );
        hub.apply_event(finished(4, "k-1", None, 200), t0 + Duration::from_secs(2));
        hub.apply_event(
            finished(5, "k-2", Some("c"), 200),
            t0 + Duration::from_secs(3),
        );
        assert_eq!(
            hub.last_served("k-1"),
            Some(LastServed {
                at: t0,
                group: Some("claude".into()),
                pool: "key:k-1".into(),
                account: "a".into(),
            })
        );
        assert_eq!(
            hub.last_served("k-2").map(|served| served.account),
            Some("c".into())
        );
        assert_eq!(hub.last_served("k-3"), None);
        let _ = std::fs::remove_file(&path);
    }

    /// Review P2-e: a later served request of the same tenant replaces its
    /// `last_served` — time, pool and account.
    #[test]
    fn a_later_served_request_replaces_last_served() {
        let finished = |id: u64, tenant: &str, account: &str, pool: &str, status: u16| {
            let mut event = finished_for(id, account);
            if let ActivityEvent::RequestFinished {
                tenant: t,
                pool: p,
                status: s,
                ..
            } = &mut event
            {
                *t = Some(tenant.into());
                *p = Some(pool.into());
                *s = status;
            }
            event
        };
        let hub = DashboardHub::default();
        let t0 = now();
        let later = t0 + Duration::from_secs(5);
        hub.apply_event(finished(1, "k-1", "a", "key:k-1", 200), t0);
        hub.apply_event(finished(2, "k-2", "c", "shared", 200), t0);
        hub.apply_event(finished(3, "k-1", "b", "shared", 200), later);
        // A later failure of the same key changes nothing.
        hub.apply_event(
            finished(4, "k-1", "a", "key:k-1", 429),
            later + Duration::from_secs(1),
        );
        assert_eq!(
            hub.last_served("k-1"),
            Some(LastServed {
                at: later,
                group: Some("claude".into()),
                pool: "shared".into(),
                account: "b".into(),
            })
        );
        assert_eq!(
            hub.last_served("k-2")
                .map(|served| (served.at, served.account)),
            Some((t0, "c".to_string())),
            "another key's entry is untouched"
        );
    }

    /// A failed history read degrades to an empty history + a visible warning
    /// note — never a crash, and live state is untouched.
    #[test]
    fn hydrate_persisted_read_failure_warns_and_keeps_live_state() {
        let path = hydrate_tmp("bad-parent");
        std::fs::write(&path, b"x").expect("seed blocker file");
        let bad = path.join("activity.jsonl"); // parent is a FILE → open fails

        let hub = DashboardHub::default();
        // The file was there at the start and cannot be read any more.
        assert!(hub.arm_persistence(Some(path.clone())) > 0);
        hub.apply_event(finished_for(1, "live"), now());
        assert!(hub.view(now()).history_loading);
        hub.hydrate_persisted(Some(&bad), 999);

        let view = hub.view(now());
        assert!(!view.history_loading, "nothing more will come");
        assert_eq!(view.global_totals.requests, 1, "live state untouched");
        match &view.completed[0].body {
            CompletedBody::Note { text, error } => {
                assert!(
                    text.contains("history load failed"),
                    "warning note surfaced: {text}"
                );
                assert!(error, "the note is an error note");
            }
            other => panic!("expected a warning note, got {other:?}"),
        }
        let _ = std::fs::remove_file(&path);
    }

    /// First boot (no file yet → cut 0) and a vanished file are silent no-ops.
    #[test]
    fn hydrate_persisted_missing_file_and_zero_cut_are_noops() {
        let missing = hydrate_tmp("missing"); // never created
        let hub = DashboardHub::default();
        assert_eq!(
            hub.arm_persistence(Some(missing.clone())),
            0,
            "missing file → cut 0"
        );
        hub.hydrate_persisted(Some(&missing), 0); // zero cut: skip
        hub.hydrate_persisted(Some(&missing), 42); // vanished file: Ok, empty
        hub.hydrate_persisted(None, 42); // disabled: no-op
        let view = hub.view(now());
        assert_eq!(view.global_totals.requests, 0);
        assert!(view.completed.is_empty(), "no notes, no rows");
    }
    #[test]
    fn endpoint_origin_reaches_dashboard_document_from_live_events() {
        use crate::tui::Endpoint;
        let pool = AccountPool::new(&[oauth_account("a")]);
        let hub = DashboardHub::default();
        hub.apply_event(
            ActivityEvent::RequestStarted {
                id: 21,
                method: "POST".into(),
                path: "/v1/responses".into(),
                endpoint: Endpoint::OpenAi,
                kind: None,
                user_id: None,
                codex_session_id: None,
                tenant: None,
                excerpt: None,
            },
            now(),
        );
        let mut finish = finished_for(22, "a");
        if let ActivityEvent::RequestFinished { endpoint, .. } = &mut finish {
            *endpoint = Endpoint::OpenAi;
        }
        hub.apply_event(finish, now());
        let doc = dashboard_doc(
            &pool.snapshot(),
            &hub.view(now()),
            &UsageTotals::default(),
            &params(),
            now(),
            &meta(),
        );
        assert_eq!(doc.activity.in_flight[0].endpoint, Endpoint::OpenAi);
        assert!(matches!(
            doc.activity.completed[0],
            CompletedDoc::Request {
                endpoint: Endpoint::OpenAi,
                ..
            }
        ));
    }
    #[test]
    fn queued_old_poll_verdict_cannot_redegrade_relogin() {
        let hub = DashboardHub::default();
        hub.reset_poll_health("a", 2, now());
        hub.apply_event(
            ActivityEvent::UsagePolled {
                account: "a".into(),
                generation: 1,
                ok: false,
                consecutive_failures: 32,
                next_in: Duration::from_secs(900),
            },
            now(),
        );
        let view = hub.view(now());
        assert_eq!(view.poll_health["a"].consecutive_failures, 0);
        assert_eq!(
            view.poll_health["a"].last_ok, None,
            "pending is not a fabricated successful read"
        );
        hub.apply_event(
            ActivityEvent::UsagePolled {
                account: "a".into(),
                generation: 2,
                ok: false,
                consecutive_failures: 1,
                next_in: Duration::from_secs(120),
            },
            now(),
        );
        assert_eq!(hub.view(now()).poll_health["a"].consecutive_failures, 1);
    }
}
