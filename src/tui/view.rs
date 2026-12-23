//! `DashboardView` — the one struct the draw code renders from, built from a
//! [`DashboardDoc`] regardless of where that document came from: the local
//! TUI builds it in-process from live `AppState` and the attach-mode client
//! parses it from `GET /llmux/dashboard` JSON. One contract, one
//! renderer — the rendering is never forked.

use std::collections::HashMap;
use std::str::FromStr as _;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::dashboard::{CompletedDoc, DashboardDoc, WindowDoc};
use crate::logging::LogLine;
use crate::scheduler::select::SelectParams;
use crate::scheduler::window::{LimitSeverity, QuotaWindow, ScopedQuotaWindow, WindowSource};
use crate::scheduler::{AccountId, AccountSnapshot, CooldownSource, LaneSlot, PoolSnapshot};

use super::activity::{Completed, CompletedBody, InFlight, Totals};
use super::triage::AccountSort;
use super::{LastSwitch, PollHealth, TokenCounts};

/// Everything one frame renders. Owned (no borrow into app state) so a
/// remote document and live local state produce the identical input.
pub(crate) struct DashboardView {
    pub version: String,
    pub pid: u32,
    pub uptime: Duration,
    pub port: u16,
    pub upstream: Option<String>,
    pub config_path: Option<String>,
    pub select_params: SelectParams,
    pub refresh_ahead: Duration,
    pub evaluate_tick: Duration,
    pub snapshot: PoolSnapshot,
    pub last_switch: Option<LastSwitch>,
    pub poll_health: HashMap<String, PollHealth>,
    /// Per-account activity totals (table req/tok columns, detail pane).
    pub session_totals: HashMap<String, Totals>,
    pub global_totals: Totals,
    pub rpm_5m: f64,
    /// Oldest→newest (rendered reversed: newest start on top).
    pub in_flight: Vec<InFlight>,
    /// Newest first.
    pub completed: Vec<Completed>,
    /// Derived session titles (TUI UI-3 U2): client `user_id` → first
    /// user-input excerpt, carried from the document.
    pub session_labels: std::collections::BTreeMap<String, String>,
    /// Oldest→newest tail.
    pub logs: Vec<LogLine>,
    /// Per-(group, model) usage rows (req1-20), already sorted by total tokens.
    /// One representation — the serializable doc row — used by both the
    /// document and the renderer, so local and attach render identically.
    pub model_usage: Vec<crate::dashboard::ModelUsageDoc>,
    /// Per-client request attribution rows (issue #32), already sorted by
    /// requests desc. One representation used by both document and renderer.
    pub client_usage: Vec<crate::dashboard::ClientUsageDoc>,
    /// Issued client keys (metadata only — never secrets). The keys panel's
    /// NUMBERS no longer ride on the document: they come from the durable
    /// keys-usage query (`docs/keys-history/spec.md` K), so only the roster is
    /// needed here. `DashboardDoc::tenant_usage` stays on the wire for
    /// existing API consumers.
    pub client_keys: Vec<crate::dashboard::KeyRowDoc>,
    /// Windowed (24h/72h) per-account/per-model heatmap slices (issue #23),
    /// carried straight from the document so local + attach render the same.
    /// Best-effort: a lossy sample of the activity stream, not an exact ledger.
    pub windowed: Vec<crate::dashboard::WindowedStatsDoc>,
    /// Live codex settings (req8.1): shown + toggled from the dashboard.
    pub codex: crate::dashboard::CodexSettingsDoc,
    /// Live grok settings (UI-3 U12): shown + cycled from the group bar.
    pub grok: crate::dashboard::GrokSettingsDoc,
    /// Tokens-per-day chart rows (UI-3 U14), straight from the document.
    pub daily_usage: Vec<crate::dashboard::DailyUsageDoc>,
    /// Observed-performance rows (perf telemetry v1), oldest day first.
    pub daily_perf: Vec<crate::dashboard::DailyPerfDoc>,
    /// The daemon's current civil day, on the calendar the two day-keyed row
    /// sets above use; `None` from a daemon that keyed them by UTC day.
    pub calendar_day: Option<u64>,
    /// Config-editor facts (config-editor v1).
    pub config_facts: crate::dashboard::ConfigFactsDoc,
    /// Usage-tab calendar rows (usage-stats), straight from the document —
    /// labels and cost are server-rendered, the client only filters by
    /// granularity and draws.
    pub usage_stats: Vec<crate::dashboard::UsageStatDoc>,
    /// Live `email_anonymous` display setting (SSOT E4): when on, every
    /// draw-time surface that shows an account email renders it through
    /// [`crate::demo::alias_always`] / [`crate::demo::mask_email_text`]
    /// instead of raw. The view's `snapshot` keeps REAL ids so interactive
    /// paths (switch/remove target names) still address the pool correctly —
    /// masking happens strictly at the render sites in `ui.rs`.
    pub email_anonymous: bool,
    /// Whether the TUI plays cosmetic animations (config `tui_effects`, carried
    /// on the document, default ON): the effort-token rainbow marquee (`max`)
    /// and the headline-model name gradient (`fable-5*`/`gpt-5.6-sol*`). When
    /// off those tokens keep a distinct STATIC color+bold; working spinners
    /// animate regardless (they predate this knob). Render-only gate.
    pub tui_effects: bool,
    /// The daemon's theme (config `tui_theme`, carried on the document).
    /// `None` = an older daemon that has none: [`Self::theme`] draws classic
    /// and the Config row is read-only.
    pub tui_theme: Option<crate::config::TuiTheme>,
    /// Gradient drift speed + base colors (config `tui_gradient`, UI-8),
    /// pre-resolved at view-build time into render-ready values: unparseable
    /// hex falls back to the built-in bases, non-finite/non-positive speed to
    /// 1.0 — so `ui.rs` never re-validates per frame.
    pub gradient: crate::tui::ui::GradientCfg,
    /// Whether the accounts table renders the model-scoped "Fable" weekly gauge
    /// (fable-usage U9a — config `show_fable_weekly`, default ON). Carried on
    /// the view so the one shared renderer honors it in both TUI backends;
    /// when off the table renders exactly as before W3. The scoped data itself
    /// always reaches the view (see [`AccountSnapshot::scoped_limits`] rebuilt
    /// below) — this flag only gates the render.
    pub show_fable_weekly: bool,
    /// Accounts-table domain abbreviations (config `domain_abbrev`, carried on
    /// the document): render `ai3@example.com` as `ai3@ex`. Render-only
    /// — the snapshot keeps real ids, same layering as `email_anonymous`.
    pub domain_abbrev: std::collections::BTreeMap<String, String>,
    /// Boot default for the quota-gauge fill direction (config
    /// `quota_display`, carried on the document). The TUI `u` key holds a
    /// session-local override in `Chrome`; the effective mode is resolved per
    /// frame in `ui::draw`.
    pub quota_display: crate::config::QuotaDisplay,
    /// Data-quality label wording (issue #62 S2), carried verbatim from the
    /// document — the server owns the wording, `ui.rs` renders the cost /
    /// model-usage-scope qualifiers from these strings. A doc from an older
    /// daemon fills the byte-identical canonical defaults via serde.
    pub data_quality: crate::dashboard::DataQualityDoc,
    /// Top-of-dashboard event banners (config `events`). Carried through the
    /// `/llmux/dashboard` document from the daemon's live holder
    /// ([`crate::proxy::server::AppState::event_banners`]), so they populate in
    /// BOTH backends (local builds the doc in-process; attach receives it) and a
    /// `POST /llmux/events` reflects on the next frame/poll. `ui.rs` renders the
    /// active banner (`from <= now < to`) with the earliest `to` as one line,
    /// and nothing when none is active.
    pub events: Vec<crate::config::EventBanner>,
    /// Per-account usage-control metadata (.prd/16), keyed by account name:
    /// how many upstream rate-limit resets the daemon last OBSERVED, when it
    /// last refreshed, the last sanitized error and any pending redemption.
    ///
    /// An account with no entry is UNKNOWN, not "zero resets" — the daemon
    /// only emits an entry once it has something observed to report, and the
    /// renderer keeps the two apart ([`reset_cell`]). Carried on the document,
    /// so local and attach render identically.
    pub usage_controls:
        std::collections::BTreeMap<String, crate::proxy::usage_controls::UsageControlDoc>,
    /// Subscription plan per account name (`.prd/25`): its label, whether it
    /// is a personal subscription or a team seat (amended 2026-11-16) and the
    /// upstream values they come from, carried on the document. An account
    /// with no entry has no known plan; an entry may carry upstream values
    /// only (no label, no type).
    pub plans: std::collections::BTreeMap<String, crate::proxy::plans::AccountPlan>,
    /// The pool label per account name (`.prd/28`): `global`, the key's name
    /// or the pool's name, as the daemon worded it
    /// ([`crate::scheduler::PoolId::label`]). Empty from an older daemon that
    /// reports no pools — the accounts table then has no `pool` column. The
    /// pool itself and the loan's end ride on the snapshot (`pool`,
    /// `lend_until`).
    pub pool_labels: std::collections::BTreeMap<String, String>,
    /// Every named pool the daemon has (`pools[]` without `shared` and the
    /// `key:*` pools), members or not, in the document's order — the named
    /// rows of the switcher's pool picker ([`Self::pool_choices`]).
    pub named_pools: Vec<String>,
    pub auth_history: std::collections::BTreeMap<String, Vec<crate::account_history::AccountEvent>>,
    /// Rolling 5-minute status-class counts for the header health verdict
    /// (glance-triage), carried on the document. `None` from an older daemon
    /// = no telemetry: the verdict skips storm detection and renders the err
    /// surface as unavailable — never a fabricated healthy zero.
    pub health: Option<super::activity::HealthCounts>,
}

fn ms_time(ms: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_millis(ms)
}

fn secs_time(secs: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(secs)
}

/// Map a serialized credential kind back to the static str the scheduler's
/// pure functions compare against. Unknown kinds (newer server) degrade to a
/// label that matches no special case.
fn kind_static(kind: &str) -> &'static str {
    match kind {
        "oauth" => "oauth",
        "apikey" => "apikey",
        "codex" => "codex",
        "grok" => "grok",
        "openrouter" => "openrouter",
        "gemini" => "gemini",
        _ => "unknown",
    }
}

fn window_from_doc(doc: &Option<WindowDoc>) -> Option<QuotaWindow> {
    doc.as_ref().map(|w| QuotaWindow {
        utilization: w.utilization,
        resets_at: secs_time(w.resets_at),
        fetched_at: ms_time(w.fetched_at_ms),
        source: match w.source.as_str() {
            "poll" => WindowSource::UsagePoll,
            _ => WindowSource::Headers,
        },
    })
}

impl DashboardView {
    /// The colours this frame is drawn in: the daemon's theme, or classic for
    /// a daemon that has none. Never the config default, which would recolour
    /// the dashboard of a daemon that never chose it.
    pub(crate) fn theme(&self) -> crate::config::TuiTheme {
        self.tui_theme.unwrap_or(crate::config::TuiTheme::Classic)
    }

    pub(crate) fn from_doc(doc: &DashboardDoc) -> Self {
        // Reconstruction timestamp for scoped windows: the document's scoped
        // shape ([`crate::dashboard::ScopedWindowDoc`]) deliberately omits
        // `fetched_at`/`source` (it is a convenience read-surface, not a
        // scheduler-reconstruction input), so a rebuilt `ScopedQuotaWindow`
        // carries no upstream fetch instant. Stamp it with "received now": the
        // Fbl gauge's freshness reads as populated (it never gates scheduling),
        // and its poll-degraded state still surfaces from the poller health.
        let received_at = SystemTime::now();
        let accounts: Vec<AccountSnapshot> = doc
            .accounts
            .iter()
            .map(|a| AccountSnapshot {
                id: AccountId(a.name.clone()),
                healthy: a.healthy,
                auth_failure_status: a.auth_failure_status,
                auth_failure: a.auth_failure,
                login_expires_at_ms: a.login_expires_at_ms,
                credential_kind: kind_static(&a.kind),
                group: crate::routing::BackendGroup::from_kind(kind_static(&a.kind)),
                // The pool and the loan's end (`.prd/28`), so the selector's
                // own lane functions run on the rebuilt snapshot. A doc from an
                // older daemon has no pool: every account is in `shared`.
                pool: a
                    .pool
                    .clone()
                    .map_or_else(crate::scheduler::PoolId::shared, crate::scheduler::PoolId),
                lend_until: a.pool_until.map(secs_time),
                seven_day: window_from_doc(&a.seven_day),
                // Scoped (`limits[]`) windows are rebuilt from the document so
                // the shared renderer's `account.fable_weekly()` resolves in
                // BOTH backends (local + attach) — the Fbl gauge (W3) reads it.
                // The doc's scoped shape omits `fetched_at`/`source` (see
                // `received_at` above), so those are synthesized; utilization /
                // reset / severity / is_active — everything the gauge shows —
                // round-trip faithfully.
                scoped_limits: a
                    .scoped_limits
                    .iter()
                    .map(|s| ScopedQuotaWindow {
                        scope_label: s.scope_label.clone(),
                        window: QuotaWindow {
                            utilization: s.window.utilization,
                            resets_at: secs_time(s.window.resets_at),
                            fetched_at: received_at,
                            source: WindowSource::UsagePoll,
                        },
                        severity: LimitSeverity::from_label(&s.window.severity),
                        is_active: s.window.is_active,
                    })
                    .collect(),
                // Scoped cooldowns are a live daemon-side concept (fable-usage
                // W2); the reconstructed-from-doc snapshot never gates requests,
                // so it carries none.
                scoped_cooldowns: Vec::new(),
                cooldown_until: a.cooldown_until.map(secs_time),
                cooldown_source: a.cooldown_source.as_deref().map(|s| match s {
                    "retry_after" => CooldownSource::RetryAfter,
                    _ => CooldownSource::Heuristic,
                }),
                in_flight: a.in_flight,
                token_expires_at_ms: a.token_expires_at_ms,
                last_refresh_ms: a.last_refresh_ms,
                paused: a.paused,
                limits: a.limits.unwrap_or_default(),
            })
            .collect();
        // Rebuild the per-lane current map. A current daemon sends every
        // lane's slot (`current_by_lane`, `.prd/28`), so a key's own lane
        // renders its current like the `shared` lane does. Older daemons fall
        // back to the per-group map (`current_by_group`, the `shared` lane of
        // each group — req1), and the oldest to the representative scalar
        // (`current`), placed into its own group's slot.
        let mut current = std::collections::BTreeMap::new();
        if !doc.current_by_lane.is_empty() {
            for (key, name) in &doc.current_by_lane {
                if let Some(slot) = LaneSlot::from_key(key) {
                    current.insert(slot, AccountId(name.clone()));
                }
            }
        } else if !doc.current_by_group.is_empty() {
            for (label, name) in &doc.current_by_group {
                current.insert(
                    LaneSlot::shared(crate::routing::BackendGroup::from_label(label)),
                    AccountId(name.clone()),
                );
            }
        } else if let Some(name) = &doc.current {
            let id = AccountId(name.clone());
            let group = accounts
                .iter()
                .find(|a| a.id == id)
                .map(|a| a.group)
                .unwrap_or(crate::routing::BackendGroup::Claude);
            current.insert(LaneSlot::shared(group), id);
        }
        let snapshot = PoolSnapshot {
            accounts,
            current,
            // The TUI reconstructs the snapshot from the status doc for
            // rendering; the fable-scope current is a daemon-side scheduling
            // slot not carried in the doc, so it is empty here (display marks
            // the non-Fable current; the churn fix lives in the daemon).
            fable_current: std::collections::BTreeMap::new(),
            manual_pin: Default::default(),
            // Each named or key pool's own mode (`.prd/28` rule 4), so a
            // lane's display order runs in the mode its selector runs in.
            pool_modes: doc
                .pools
                .iter()
                .filter(|p| p.name != crate::scheduler::PoolId::SHARED)
                .filter_map(|p| {
                    p.mode
                        .map(|mode| (crate::scheduler::PoolId(p.name.clone()), mode))
                })
                .collect(),
        };
        let session_totals: HashMap<String, Totals> = doc
            .accounts
            .iter()
            .map(|a| {
                (
                    a.name.clone(),
                    Totals {
                        requests: a.session.requests,
                        ok: a.session.ok,
                        errors: a.session.errors,
                        tokens_in: a.session.tokens_in,
                        tokens_out: a.session.tokens_out,
                    },
                )
            })
            .collect();
        let poll_health: HashMap<String, PollHealth> = doc
            .poller
            .iter()
            .map(|p| {
                (
                    p.account.clone(),
                    PollHealth {
                        last_ok: p.last_ok_ms.map(ms_time),
                        consecutive_failures: p.consecutive_failures,
                        next_at: ms_time(p.next_at_ms),
                    },
                )
            })
            .collect();
        let in_flight = doc
            .activity
            .in_flight
            .iter()
            .map(|r| InFlight {
                id: r.id,
                method: r.method.clone(),
                path: r.path.clone(),
                endpoint: r.endpoint,
                account: r.account.clone(),
                // group/model/effort/fast are filled at routing time and
                // carried over the wire so the in-flight row shows the same
                // metadata badge as a completed row while running (issue #2 2a).
                group: r.group.clone(),
                model: r.model.clone(),
                effort: r.effort.clone(),
                fast: r.fast,
                // Kind rides the wire too (TUI UI-6 item 1) so the attached
                // in-flight row shows the same aligned `kind` column.
                kind: r.kind.clone(),
                // Identity + input + the resolved display name ride the same
                // hop (activity in-flight identity) so an ATTACHED running row
                // shows the same Name / session / input cells as a completed
                // row — dropping them here is exactly how the badge was lost
                // before (issue #2 2a).
                user_id: r.user_id.clone(),
                codex_session_id: r.codex_session_id.clone(),
                tenant: r.tenant.clone(),
                excerpt: r.excerpt.clone(),
                client_name: r.client_name.clone(),
                pool: r.pool.clone(),
                started_at: ms_time(r.started_at_ms),
            })
            .collect();
        let completed = doc
            .activity
            .completed
            .iter()
            .map(|entry| match entry {
                CompletedDoc::Request {
                    id,
                    at_ms,
                    method,
                    path,
                    endpoint,
                    account,
                    status,
                    duration_ms,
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
                    msg_kind,
                    excerpt,
                    tenant,
                    client_name,
                    cost_usd,
                    priced,
                    group_rate,
                    sub_usage,
                    price_class,
                } => Completed {
                    at: ms_time(*at_ms),
                    body: CompletedBody::Request {
                        id: *id,
                        method: method.clone(),
                        path: path.clone(),
                        endpoint: *endpoint,
                        account: account.clone(),
                        status: *status,
                        duration: Duration::from_millis(*duration_ms),
                        // Full token split, cache counters included, so the
                        // ATTACH-mode detail row renders cache_read /
                        // cache_creation instead of a permanent `—`. `None`
                        // stays `None` (older docs / upstream didn't report).
                        tokens: tokens.as_ref().map(TokenCounts::from),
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
                        kind: msg_kind.clone(),
                        excerpt: excerpt.clone(),
                        // Tenant id + server-resolved display name (activity
                        // Name column). Older daemons omit both → None →
                        // the cell renders blank, never coerced.
                        tenant: tenant.clone(),
                        client_name: client_name.clone(),
                        sub_usage: sub_usage.clone(),
                        price_class: *price_class,
                        price: priced
                            .or_else(|| (*cost_usd > 0.0).then_some(true))
                            .map(|known| crate::pricing::RequestPrice {
                                usd: *cost_usd,
                                priced: known,
                                group_rate: *group_rate,
                            }),
                    },
                },
                CompletedDoc::Note { at_ms, text, error } => Completed {
                    at: ms_time(*at_ms),
                    body: CompletedBody::Note {
                        text: text.clone(),
                        error: *error,
                    },
                },
            })
            .collect();
        let logs = doc
            .logs
            .iter()
            .map(|line| LogLine {
                level: tracing::Level::from_str(&line.level).unwrap_or(tracing::Level::INFO),
                text: line.text.clone(),
            })
            .collect();

        Self {
            session_labels: doc.session_labels.clone(),
            grok: doc.grok.clone(),
            daily_usage: doc.daily_usage.clone(),
            daily_perf: doc.daily_perf.clone(),
            calendar_day: doc.calendar_day,
            config_facts: doc.config_facts.clone(),
            usage_stats: doc.usage_stats.clone(),
            version: doc.version.clone(),
            pid: doc.pid,
            uptime: Duration::from_secs(doc.uptime_secs),
            port: doc.port,
            upstream: Some(doc.upstream.clone()).filter(|u: &String| !u.is_empty()),
            config_path: doc.config_path.clone(),
            select_params: SelectParams::from(&doc.select_params),
            refresh_ahead: Duration::from_secs(doc.refresh_ahead_secs),
            evaluate_tick: Duration::from_secs(doc.evaluate_tick_secs.max(1)),
            snapshot,
            last_switch: doc.scheduler.last_switch.as_ref().map(|s| LastSwitch {
                from: s.from.clone(),
                to: s.to.clone(),
                reason: s.reason.clone(),
                at: ms_time(s.at_ms),
            }),
            poll_health,
            session_totals,
            global_totals: Totals {
                requests: doc.totals.requests,
                ok: doc.totals.ok,
                errors: doc.totals.errors,
                tokens_in: doc.totals.tokens_in,
                tokens_out: doc.totals.tokens_out,
            },
            rpm_5m: doc.totals.rpm_5m,
            in_flight,
            completed,
            logs,
            model_usage: doc.model_usage.clone(),
            client_usage: doc.client_usage.clone(),
            client_keys: doc.client_keys.clone(),
            windowed: doc.windowed.clone(),
            codex: doc.codex.clone(),
            email_anonymous: doc.email_anonymous,
            tui_effects: doc.tui_effects,
            tui_theme: doc.tui_theme,
            gradient: crate::tui::ui::GradientCfg::from_config(&doc.tui_gradient),
            show_fable_weekly: doc.show_fable_weekly,
            domain_abbrev: doc.domain_abbrev.clone(),
            quota_display: doc.quota_display,
            data_quality: doc.data_quality.clone(),
            // Carried on the wire from the daemon's live event holder (config
            // `events`), so the banner renders identically in BOTH backends and
            // a `POST /llmux/events` reflects on the next document. Absent →
            // empty (no banner).
            events: doc.events.clone(),
            // Additive per-account control metadata: only accounts the daemon
            // actually reported get an entry (absent = unknown, never zero).
            usage_controls: doc
                .accounts
                .iter()
                .filter_map(|a| {
                    a.usage_control
                        .as_ref()
                        .map(|control| (a.name.clone(), control.clone()))
                })
                .collect(),
            auth_history: doc
                .accounts
                .iter()
                .map(|a| (a.name.clone(), a.auth_history.clone()))
                .collect(),
            // Every plan record the daemon sent, even one with only upstream
            // values (no label, no type): the account modal still shows those.
            // Whether the table's columns appear is decided from the labels
            // and types (`ui::table_layout`), not from the record count.
            plans: doc
                .accounts
                .iter()
                .filter_map(|a| a.plan.as_ref().map(|plan| (a.name.clone(), plan.clone())))
                .collect(),
            pool_labels: doc
                .accounts
                .iter()
                .filter_map(|a| {
                    a.pool_label
                        .as_ref()
                        .map(|label| (a.name.clone(), label.clone()))
                })
                .collect(),
            named_pools: doc
                .pools
                .iter()
                .filter(|p| !crate::scheduler::PoolId::is_implicit_name(&p.name))
                .map(|p| p.name.clone())
                .collect(),
            health: doc.health.as_ref().map(|h| super::activity::HealthCounts {
                requests: h.requests,
                errors: h.errors,
                s429: h.s429,
                s401: h.s401,
                s5xx: h.s5xx,
            }),
        }
    }

    /// Display order of the accounts table: indices into `snapshot.accounts`
    /// in backend-group blocks (Claude, Codex, Grok, OpenRouter) — the primary
    /// key in both modes — ordered within a block by `sort`: account name
    /// (default) or the scheduler's own next-pick order. The same list drives
    /// the render AND every row cursor (switch/remove/limits), so a click can
    /// never mis-target.
    pub(crate) fn display_order(&self, sort: AccountSort, now: SystemTime) -> Vec<usize> {
        super::triage::display_order(&self.snapshot, &self.select_params, sort, now)
    }

    /// Today as a day number of `daily_usage` / `daily_perf`: the daemon says
    /// which civil day it is; an older daemon's rows are keyed by UTC day.
    pub(crate) fn today(&self, now: SystemTime) -> u64 {
        self.calendar_day.unwrap_or_else(|| {
            now.duration_since(SystemTime::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs() / 86_400)
        })
    }

    pub(crate) fn totals_for(&self, account: &str) -> Totals {
        self.session_totals
            .get(account)
            .copied()
            .unwrap_or_default()
    }

    pub(crate) fn poll_health(&self, account: &str) -> Option<PollHealth> {
        self.poll_health.get(account).copied()
    }

    /// "0.1.0 (channel id)" — the version string with the binary name
    /// stripped (the header already says whose version it is).
    pub(crate) fn display_version(&self) -> &str {
        self.version.strip_prefix("llmux ").unwrap_or(&self.version)
    }

    /// This account's usage-control metadata, or `None` when the daemon has
    /// reported none (UNKNOWN — see [`Self::usage_controls`]).
    pub(crate) fn usage_control(
        &self,
        account: &str,
    ) -> Option<&crate::proxy::usage_controls::UsageControlDoc> {
        self.usage_controls.get(account)
    }

    /// The rows of the switcher's pool picker (`d`, `.prd/28` "Where the
    /// operator sets and sees it") for `account`: `Global` first, then every
    /// live client key (revoked ones dropped, suspended ones kept — they keep
    /// their pool, rule 6) sorted by name case-insensitively, then id — the
    /// order the Islands pool menu uses — then every named pool. The row
    /// matching the account's pool is `current`.
    pub(crate) fn pool_choices(&self, account: Option<&AccountSnapshot>) -> Vec<PoolChoice> {
        use crate::scheduler::PoolId;
        let current = account.map(|a| a.pool.0.as_str());
        let mut keys: Vec<&crate::dashboard::KeyRowDoc> = self
            .client_keys
            .iter()
            .filter(|key| key.revoked_at_ms.is_none())
            .collect();
        keys.sort_by(|a, b| {
            a.name
                .to_lowercase()
                .cmp(&b.name.to_lowercase())
                .then_with(|| a.id.cmp(&b.id))
        });
        let choice = |pool: String, label: String, note: String| PoolChoice {
            current: current == Some(pool.as_str()),
            pool,
            label,
            note,
        };
        let mut choices = vec![choice(
            PoolId::SHARED.to_string(),
            "Global".to_string(),
            "every key".to_string(),
        )];
        choices.extend(keys.into_iter().map(|key| {
            choice(
                PoolId::for_key(&key.id).0,
                // A key with no name reads its id, as the `pool` column does.
                if key.name.is_empty() {
                    key.id.clone()
                } else {
                    key.name.clone()
                },
                if key.suspended {
                    format!("{} · suspended", key.id)
                } else {
                    key.id.clone()
                },
            )
        }));
        choices.extend(
            self.named_pools
                .iter()
                .map(|name| choice(name.clone(), name.clone(), "named pool".to_string())),
        );
        choices
    }
}

/// One row of the switcher's pool picker ([`DashboardView::pool_choices`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PoolChoice {
    /// The pool posted to `/llmux/pools/assign`: `shared`, `key:<id>` or a
    /// named pool.
    pub pool: String,
    /// What the row reads: `Global`, the key's name (its id when it has
    /// none) or the pool's name. Operator text — masked at the render site.
    pub label: String,
    /// The grey text beside it: `every key`, the key's id (and `suspended`),
    /// or `named pool`.
    pub note: String,
    /// The account is in this pool now.
    pub current: bool,
}

/// Providers that can carry rate-limit reset entitlements. Anything else has
/// no controls at all, which is a DIFFERENT display state from "we have not
/// looked yet" — an apikey account must never read as an account with unknown
/// resets.
/// Providers whose accounts carry rate-limit reset entitlements: codex (WHAM
/// reset credits) and Claude oauth (usage-limit reset grants, read through
/// the same usage endpoint with `cedar_ember=1`).
pub(crate) fn has_usage_controls(credential_kind: &str) -> bool {
    matches!(credential_kind, "codex" | "oauth")
}

/// Compact "expires" rendering for an RFC3339 grant/credit expiry: absolute
/// local time (`MM-DD HH:MM`, or `HH:MM` inside a day) plus the remaining
/// countdown — the "만료일" the claude.ai card shows, in the TUI's own idiom.
/// Falls back to the raw string when it does not parse, so an odd upstream
/// value is still visible rather than blanked.
pub(crate) fn expiry_label(expires_at: &str, now: SystemTime) -> String {
    let Some(at) = crate::scheduler::headers::parse_rfc3339(expires_at) else {
        return expires_at.to_string();
    };
    let offset = super::format::local_offset_secs(at);
    let absolute = super::format::absolute_label(at, now, offset);
    match at.duration_since(now) {
        Ok(remaining) => format!(
            "{absolute} (in {})",
            crate::scheduler::select::compact_duration(remaining)
        ),
        Err(_) => format!("{absolute} (expired)"),
    }
}

/// The soonest expiry among the listed live credits, when any carries one —
/// compared as PARSED instants, not as strings (RFC3339 with mixed UTC
/// offsets does not sort lexically). Unparseable rows cannot win, so a
/// malformed value never displaces a real soonest expiry; they stay visible
/// in the per-row listing.
pub(crate) fn earliest_expiry(
    control: &crate::proxy::usage_controls::UsageControlDoc,
) -> Option<&str> {
    control
        .credits
        .iter()
        .filter(|c| c.status.as_deref() != Some("spent"))
        .filter_map(|c| {
            let raw = c.expires_at.as_deref()?;
            let at = crate::scheduler::headers::parse_rfc3339(raw)?;
            Some((at, raw))
        })
        .min_by_key(|(at, _)| *at)
        .map(|(_, raw)| raw)
}

/// Whether a credential kind can carry a subscription plan at all (`.prd/25`):
/// Claude OAuth and Codex. Every other kind's plan cells read `-` (n/a), not
/// `?` (unknown).
pub(crate) fn has_plan(credential_kind: &str) -> bool {
    matches!(credential_kind, "oauth" | "codex")
}

/// The accounts-table `plan` cell (`.prd/25` amendment 2026-11-16): the
/// plan label (`max20`, `max5`, `pro`, `team`, `promax`, …), `?` for a
/// plan-capable account whose plan is not known yet, `-` for a provider
/// without plans.
pub(crate) fn plan_cell(
    plan: Option<&crate::proxy::plans::AccountPlan>,
    credential_kind: &str,
) -> String {
    if !has_plan(credential_kind) {
        return "-".to_string();
    }
    plan.and_then(|p| p.label.clone())
        .unwrap_or_else(|| "?".to_string())
}

/// The accounts-table `pool` cell (`.prd/28` "Where the operator sets and
/// sees it"): the pool label the daemon sent (`global`, the key's name, a
/// named pool — [`crate::scheduler::PoolId::label`]), plus ` · until HH:MM`
/// (local time at `tz_offset`) while the loan has an end time, in at most
/// `width` cells. A label too long for the column is clipped with `…` and the
/// end time kept; when not even two cells of the label would be left next to
/// it, the end time goes (the detail pane and the modal still carry it).
pub(crate) fn pool_cell(
    label: &str,
    until: Option<SystemTime>,
    tz_offset: i64,
    width: usize,
) -> String {
    use twolab_tui::text as cells;
    let suffix = until
        .map(|at| format!(" · until {}", super::format::clock_hm(at, tz_offset)))
        .unwrap_or_default();
    let room = width.saturating_sub(cells::width(&suffix));
    if !suffix.is_empty() && room >= 2.min(cells::width(label)) {
        format!("{}{suffix}", cells::truncate(label, room))
    } else {
        cells::truncate(label, width).into_owned()
    }
}

/// The accounts-table `type` cell: `team` for a seat in a team, blank for
/// everything else — a personal subscription is the default and says nothing
/// (owner 2026-11-17: "tui에서 type은 team만 표기 디폴트는 그냥 아무것도
/// 보여주지마"). Unknown and n/a are blank too.
pub(crate) fn type_cell(plan: Option<&crate::proxy::plans::AccountPlan>) -> &'static str {
    match plan.and_then(|p| p.account_type) {
        Some(crate::auth::plan::AccountType::Team) => "team",
        _ => "",
    }
}

/// One-phrase plan summary for the TUI detail pane and the modal: `max20`,
/// `max5 team`, `team` — like [`crate::auth::plan::plan_summary`], but the
/// TUI names only a team seat; a personal subscription is the default and
/// adds nothing (owner 2026-11-17). `None` when nothing is known.
pub(crate) fn plan_summary(plan: &crate::proxy::plans::AccountPlan) -> Option<String> {
    let team = plan
        .account_type
        .filter(|t| *t == crate::auth::plan::AccountType::Team)
        .map(crate::auth::plan::AccountType::as_str);
    crate::auth::plan::plan_summary(plan.label.as_deref(), team)
}

/// The upstream values behind a plan, for the account modal: `org
/// claude_team · tier default_claude_max_5x · seat premium · named "Team"`
/// (Claude) or `plan_type promax` (Codex). `None` when there are none.
pub(crate) fn plan_source_detail(plan: &crate::proxy::plans::AccountPlan) -> Option<String> {
    let parts: Vec<String> = [
        plan.organization_type
            .as_deref()
            .map(|v| format!("org {v}")),
        plan.rate_limit_tier.as_deref().map(|v| format!("tier {v}")),
        plan.seat_tier.as_deref().map(|v| format!("seat {v}")),
        plan.plan_type.as_deref().map(|v| format!("plan_type {v}")),
        plan.plan_name.as_deref().map(|v| format!("named \"{v}\"")),
    ]
    .into_iter()
    .flatten()
    .collect();
    (!parts.is_empty()).then(|| parts.join(" · "))
}

/// The compact accounts-table cell for an account's reset count:
/// `—` this provider has no resets · `?` unknown (never observed) · `N` owned ·
/// `N*` owned but upstream currently reports none applicable.
///
/// The `*` exists because upstream can report owned resets alongside
/// `applicable_available_count: 0` (a live read recorded in the contract
/// showed 3 owned / 0 applicable): llmux reports both and claims neither —
/// owned is not the same as usable now.
pub(crate) fn reset_cell(
    control: Option<&crate::proxy::usage_controls::UsageControlDoc>,
    credential_kind: &str,
) -> String {
    if !has_usage_controls(credential_kind) {
        return "—".to_string();
    }
    // A Claude account the server declared ineligible on this surface is not
    // "unknown" — the verdict is known; the detail pane carries the reason.
    if control
        .and_then(|c| c.eligibility.as_ref())
        .is_some_and(|e| e.eligible == Some(false))
    {
        return "n/e".to_string();
    }
    match control.and_then(|c| c.available_resets) {
        None => "?".to_string(),
        Some(owned) => {
            let non_applicable = owned > 0
                && control
                    .and_then(|c| c.applicable_resets)
                    .is_some_and(|applicable| applicable == 0);
            if non_applicable {
                format!("{owned}*")
            } else {
                owned.to_string()
            }
        }
    }
}

/// The detail-pane sentence for the same facts: counts, the applicability
/// caveat, the age of the last successful observation, a retained error
/// (which never erases the last good counts), and any pending redemption id.
pub(crate) fn reset_detail(
    control: Option<&crate::proxy::usage_controls::UsageControlDoc>,
    credential_kind: &str,
    now: SystemTime,
) -> String {
    if !has_usage_controls(credential_kind) {
        return format!("n/a ({credential_kind} has no rate-limit resets)");
    }
    let Some(control) = control else {
        return "unknown — press f to refresh".to_string();
    };
    let ineligible = control
        .eligibility
        .as_ref()
        .filter(|e| e.eligible == Some(false));
    let mut text = match (ineligible, control.available_resets) {
        (Some(e), _) => format!(
            "not eligible on this surface ({})",
            e.ineligible_reason.as_deref().unwrap_or("no reason given")
        ),
        (None, None) => "unknown — press f to refresh".to_string(),
        (None, Some(owned)) => {
            let applicable = match control.applicable_resets {
                Some(applicable) => format!(" · {applicable} applicable now"),
                None => " · applicable unknown".to_string(),
            };
            format!("{owned} owned{applicable}")
        }
    };
    if let Some(expires) = earliest_expiry(control) {
        text.push_str(&format!(" · expires {}", expiry_label(expires, now)));
    }
    if let Some(weekly) = control
        .eligibility
        .as_ref()
        .and_then(|e| e.weekly_resets_at.as_deref())
    {
        text.push_str(&format!(" · weekly resets {}", expiry_label(weekly, now)));
    }
    if let Some(ms) = control.last_refresh_ms {
        let age = now.duration_since(ms_time(ms)).unwrap_or_default();
        text.push_str(&format!(
            " · read {} ago",
            crate::scheduler::select::compact_duration(age)
        ));
    }
    if let Some(pending) = &control.pending_request_id {
        text.push_str(&format!(" · redemption pending (request id {pending})"));
    }
    if let Some(error) = &control.last_error {
        text.push_str(&format!(" · last error: {error}"));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc_json() -> serde_json::Value {
        serde_json::json!({
            "version": "llmux 0.1.0 (dev dev)",
            "pid": 61282,
            "uptime_secs": 7980,
            "port": 3456,
            "current": "a",
            "upstream": "https://api.anthropic.com",
            "config_path": "/home/u/.config/llmux/llmux.json",
            "select_params": { "seven_day_max": 0.99, "usage_max_age_secs": 600 },
            "refresh_ahead_secs": 25200,
            "evaluate_tick_secs": 60,
            "accounts": [
                {
                    "name": "a", "type": "oauth", "status": "active", "order": 1,
                    "blocked": null, "healthy": true,
                    "seven_day": { "utilization": 0.42, "resets_at": 1_003_600u64,
                                   "resets_in_secs": 3600, "fetched_at_ms": 1_000_000_000u64,
                                   "source": "headers" },
                    "cooldown_until": null, "cooldown_source": null,
                    "in_flight": 1,
                    "token_expires_at_ms": 1_003_600_000u64, "last_refresh_ms": 999_820_000u64,
                    "totals": { "requests": 3, "input_tokens": 100, "output_tokens": 50 },
                    "session": { "requests": 3, "ok": 2, "errors": 1, "tokens_in": 100, "tokens_out": 50 },
                },
                {
                    "name": "b", "type": "apikey", "status": "cooldown", "order": 2,
                    "blocked": "cooldown 2m00s", "healthy": true,
                    "seven_day": null,
                    "cooldown_until": 1_000_120u64, "cooldown_source": "retry_after",
                    "in_flight": 0,
                    "token_expires_at_ms": null, "last_refresh_ms": null,
                    "totals": { "requests": 0, "input_tokens": 0, "output_tokens": 0 },
                    "session": { "requests": 0, "ok": 0, "errors": 0, "tokens_in": 0, "tokens_out": 0 },
                },
            ],
            "scheduler": {
                "last_switch": { "from": null, "to": "a", "reason": "initial selection",
                                 "at_ms": 999_910_000u64 },
                "next_in_line": null,
                "next_eval_in_secs": 42,
            },
            "poller": [
                { "account": "a", "last_ok_ms": 999_990_000u64, "consecutive_failures": 0,
                  "next_at_ms": 1_000_290_000u64 },
            ],
            "totals": { "requests": 3, "ok": 2, "errors": 1, "tokens_in": 100,
                        "tokens_out": 50, "rpm_5m": 0.6, "in_flight": 1 },
            "model_usage": [
                { "group": "claude", "model": "claude-sonnet-4-5", "requests": 3,
                  "ok": 2, "errors": 1, "tokens_in": 100, "tokens_out": 50,
                  "cache_read": 4000, "last_used_ms": 999_940_000u64, "in_flight": 1,
                  "accounts": [ { "name": "a", "requests": 3, "ok": 2, "errors": 1,
                                  "tokens_in": 100, "tokens_out": 50 } ],
                  "efforts": [ { "label": "16k", "requests": 1 },
                               { "label": "none", "requests": 2 } ],
                  "endpoints": [ { "label": "messages", "requests": 3 } ] },
            ],
            "windowed": [
                { "window": "24h", "window_secs": 86400,
                  "cells": [
                    { "group": "claude", "model": "claude-sonnet-4-5", "account": "a",
                      "requests": 3, "ok": 2, "errors": 1, "tokens_in": 100,
                      "tokens_out": 50, "cache_read": 4000, "cache_creation": 0,
                      "tokens": 4150 } ] },
                { "window": "72h", "window_secs": 259200, "cells": [] },
            ],
            "activity": {
                "in_flight": [
                    { "id": 7, "method": "POST", "path": "/v1/messages", "account": "a",
                      "started_at_ms": 999_997_000u64 },
                ],
                "completed": [
                    { "kind": "request", "at_ms": 999_940_000u64, "method": "POST",
                      "path": "/v1/messages", "account": "a", "status": 200,
                      "duration_ms": 1400,
                      "tokens": { "input": 70, "output": 30, "cache_read": 12 } },
                    { "kind": "note", "at_ms": 999_910_000u64,
                      "text": "switch (none) → a (initial selection)", "error": false },
                ],
            },
            "logs": [
                { "level": "INFO", "text": "proxy: proxy listening" },
                { "level": "ERROR", "text": "refresh: token dead" },
            ],
        })
    }

    fn now() -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(1_000_000)
    }

    #[test]
    fn account_state_line_survives_attached_dashboard_projection() {
        for (healthy, paused, code, expected) in [
            (false, false, None, "! auth X"),
            (false, false, Some(404), "! 404 auth X"),
            (true, true, None, "paused"),
            (false, true, None, "paused + auth X"),
            (false, true, Some(503), "paused + 503 auth X"),
        ] {
            let mut json = doc_json();
            json["accounts"][0]["healthy"] = serde_json::json!(healthy);
            json["accounts"][0]["paused"] = serde_json::json!(paused);
            if let Some(code) = code {
                json["accounts"][0]["auth_failure_status"] = serde_json::json!(code);
            }
            let doc: DashboardDoc = serde_json::from_value(json).expect("decode old or new daemon");
            let view = DashboardView::from_doc(&doc);
            let account = &view.snapshot.accounts[0];
            assert_eq!(account.auth_failure_status, code);
            assert_eq!(account.paused, paused);
            let params = SelectParams::from(&crate::config::SchedulerConfig::default());
            let now = SystemTime::now();
            let reason = crate::scheduler::select::eligibility(account, &params, now, true)
                .expect("auth or pause gate");
            assert_eq!(
                crate::scheduler::select::blocking_reason(account, reason, &params, now),
                expected
            );
        }
    }

    #[test]
    fn from_doc_rebuilds_per_group_current_from_map() {
        use crate::routing::BackendGroup;
        let mut json = doc_json();
        // A codex account joins the roster, and the doc carries a per-group
        // current map with BOTH slots (what a current daemon emits).
        json["accounts"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "name": "c", "type": "codex", "status": "active", "order": 3,
                "blocked": null, "healthy": true,
                "seven_day": null,
                "cooldown_until": null, "cooldown_source": null,
                "in_flight": 0,
                "token_expires_at_ms": null, "last_refresh_ms": null,
                "totals": { "requests": 0, "input_tokens": 0, "output_tokens": 0 },
                "session": { "requests": 0, "ok": 0, "errors": 0, "tokens_in": 0, "tokens_out": 0 },
            }));
        json["current_by_group"] = serde_json::json!({ "claude": "a", "codex": "c" });

        let doc: DashboardDoc = serde_json::from_value(json).expect("parse doc");
        let view = DashboardView::from_doc(&doc);

        assert_eq!(
            view.snapshot.current_for_group(BackendGroup::Claude),
            Some(&AccountId("a".into()))
        );
        assert_eq!(
            view.snapshot.current_for_group(BackendGroup::Codex),
            Some(&AccountId("c".into()))
        );
        assert!(view.snapshot.is_current(&AccountId("c".into())));
    }

    #[test]
    fn from_doc_carries_in_flight_group_and_model_for_the_badge() {
        // Regression (issue #2 2a): the in-flight model badge never rendered
        // because InFlightDoc dropped group/model on the wire and from_doc
        // hardcoded None. Assert they now survive the HubDoc→JSON→from_doc
        // round-trip the real `dashboard` uses (the unit test that constructs
        // InFlight directly bypassed exactly this hop).
        let mut json = doc_json();
        let infl = &mut json["activity"]["in_flight"][0];
        infl["group"] = serde_json::json!("claude");
        infl["model"] = serde_json::json!("claude-opus-4-8");
        infl["effort"] = serde_json::json!("low");
        infl["fast"] = serde_json::json!(true);

        let doc: DashboardDoc = serde_json::from_value(json).expect("parse doc");
        let view = DashboardView::from_doc(&doc);

        assert_eq!(view.in_flight.len(), 1);
        assert_eq!(view.in_flight[0].group.as_deref(), Some("claude"));
        assert_eq!(view.in_flight[0].model.as_deref(), Some("claude-opus-4-8"));
        // effort/fast ride the same hop so the running badge matches the
        // completed badge.
        assert_eq!(view.in_flight[0].effort.as_deref(), Some("low"));
        assert!(view.in_flight[0].fast);

        // And a doc WITHOUT the fields still parses (back-compat → None/false).
        let doc2: DashboardDoc = serde_json::from_value(doc_json()).expect("parse legacy doc");
        let view2 = DashboardView::from_doc(&doc2);
        assert_eq!(view2.in_flight[0].group, None);
        assert_eq!(view2.in_flight[0].model, None);
        assert_eq!(view2.in_flight[0].effort, None);
        assert!(!view2.in_flight[0].fast);
    }

    #[test]
    fn from_doc_carries_in_flight_identity_for_the_name_and_excerpt() {
        // activity in-flight identity: the Name column, the «session» label
        // key and the “input” excerpt all ride the same HubDoc→JSON→from_doc
        // hop the badge does. Dropping them here is exactly how the running
        // row lost its identity before.
        let mut json = doc_json();
        let infl = &mut json["activity"]["in_flight"][0];
        infl["user_id"] = serde_json::json!("u1");
        infl["tenant"] = serde_json::json!("k-t1");
        infl["excerpt"] = serde_json::json!("hello world");
        infl["client_name"] = serde_json::json!("Z (U0TESTUSER1)");

        let doc: DashboardDoc = serde_json::from_value(json).expect("parse doc");
        let view = DashboardView::from_doc(&doc);

        assert_eq!(view.in_flight.len(), 1);
        assert_eq!(view.in_flight[0].user_id.as_deref(), Some("u1"));
        assert_eq!(view.in_flight[0].tenant.as_deref(), Some("k-t1"));
        assert_eq!(view.in_flight[0].excerpt.as_deref(), Some("hello world"));
        assert_eq!(
            view.in_flight[0].client_name.as_deref(),
            Some("Z (U0TESTUSER1)")
        );

        // A doc WITHOUT the fields still parses (back-compat → None).
        let doc2: DashboardDoc = serde_json::from_value(doc_json()).expect("parse legacy doc");
        let view2 = DashboardView::from_doc(&doc2);
        assert_eq!(view2.in_flight[0].user_id, None);
        assert_eq!(view2.in_flight[0].tenant, None);
        assert_eq!(view2.in_flight[0].excerpt, None);
        assert_eq!(view2.in_flight[0].client_name, None);
    }

    #[test]
    fn from_doc_round_trips_the_event_banners() {
        // The event banners ride the doc from the daemon's live holder, so both
        // backends render them through from_doc. Present → carried verbatim.
        let mut json = doc_json();
        json["events"] = serde_json::json!([{
            "id": "20260712-fable5",
            "from": "202607080000",
            "to": "202607130000",
            "content": "Fable 5 Available until 7/12",
        }]);
        let doc: DashboardDoc = serde_json::from_value(json).expect("parse doc");
        let view = DashboardView::from_doc(&doc);
        assert_eq!(view.events.len(), 1, "events carried through from_doc");
        assert_eq!(view.events[0].id, "20260712-fable5");
        assert_eq!(view.events[0].content, "Fable 5 Available until 7/12");

        // Absent (older/quiet daemon) → parses to empty, no banner. This is the
        // additive `skip_serializing_if` contract: `doc_json()` has no `events`.
        let doc2: DashboardDoc = serde_json::from_value(doc_json()).expect("parse legacy doc");
        assert!(DashboardView::from_doc(&doc2).events.is_empty());
    }

    #[test]
    fn from_doc_falls_back_to_scalar_current_when_map_absent() {
        use crate::routing::BackendGroup;
        // Legacy daemon: no current_by_group, only the scalar `current`.
        let doc: DashboardDoc = serde_json::from_value(doc_json()).expect("parse doc");
        assert!(doc.current_by_group.is_empty());
        let view = DashboardView::from_doc(&doc);
        // "a" is oauth (claude) → lands in the claude slot; codex stays empty.
        assert_eq!(
            view.snapshot.current_for_group(BackendGroup::Claude),
            Some(&AccountId("a".into()))
        );
        assert_eq!(view.snapshot.current_for_group(BackendGroup::Codex), None);
    }

    /// Attach to a daemon from before 2026-11-10: its document still carries
    /// `five_hour` windows and `select_params.five_hour_max`. Both are
    /// ignored — the doc parses and the view has no trace of them.
    #[test]
    fn a_doc_from_an_older_daemon_with_five_hour_fields_still_parses() {
        let mut json = doc_json();
        json["select_params"]["five_hour_max"] = serde_json::json!(0.90);
        json["accounts"][0]["five_hour"] = serde_json::json!({
            "utilization": 1.0, "resets_at": 1_003_600u64, "resets_in_secs": 3600,
            "fetched_at_ms": 1_000_000_000u64, "source": "headers"
        });
        let doc: DashboardDoc = serde_json::from_value(json).expect("an old doc still parses");
        let view = DashboardView::from_doc(&doc);
        assert_eq!(
            crate::scheduler::select::eligibility(
                &view.snapshot.accounts[0],
                &view.select_params,
                now(),
                false
            ),
            None,
            "an old daemon's 5h reading never gates the attached view"
        );
    }

    #[test]
    fn view_model_builds_from_fetched_json() {
        let doc: DashboardDoc = serde_json::from_value(doc_json()).expect("parse doc");
        let view = DashboardView::from_doc(&doc);

        assert_eq!(view.pid, 61282);
        assert_eq!(view.port, 3456);
        assert_eq!(view.uptime, Duration::from_secs(7980));
        assert_eq!(view.display_version(), "0.1.0 (dev dev)");
        assert_eq!(
            view.snapshot.representative_current(),
            Some(&AccountId("a".into()))
        );

        let a = &view.snapshot.accounts[0];
        assert_eq!(a.credential_kind, "oauth");
        assert!(a.healthy);
        let seven = a.seven_day.expect("window");
        assert!((seven.utilization - 0.42).abs() < 1e-9);
        assert_eq!(seven.resets_at, UNIX_EPOCH + Duration::from_secs(1_003_600));
        assert_eq!(seven.fetched_at, now());
        assert_eq!(seven.source, WindowSource::Headers);
        assert_eq!(a.token_expires_at_ms, Some(1_003_600_000));
        assert_eq!(a.in_flight, 1);

        let b = &view.snapshot.accounts[1];
        assert_eq!(b.credential_kind, "apikey");
        assert_eq!(
            b.cooldown_until,
            Some(UNIX_EPOCH + Duration::from_secs(1_000_120))
        );
        assert_eq!(b.cooldown_source, Some(CooldownSource::RetryAfter));

        // The pure scheduler functions run on the rebuilt snapshot: the
        // parked account gates exactly like it does server-side.
        assert_eq!(
            crate::scheduler::select::eligibility(b, &view.select_params, now(), false),
            Some(crate::scheduler::select::IneligibleReason::CoolingDown)
        );
        assert_eq!(view.display_order(Default::default(), now()), vec![0, 1]);

        assert_eq!(view.totals_for("a").ok, 2);
        assert_eq!(view.global_totals.errors, 1);
        assert!((view.rpm_5m - 0.6).abs() < 1e-9);

        let poll = view.poll_health("a").expect("poll health");
        assert_eq!(poll.consecutive_failures, 0);
        assert_eq!(
            poll.last_ok,
            Some(UNIX_EPOCH + Duration::from_millis(999_990_000))
        );

        assert_eq!(view.in_flight.len(), 1);
        assert_eq!(view.in_flight[0].account.as_deref(), Some("a"));
        assert_eq!(view.completed.len(), 2);
        match &view.completed[0].body {
            CompletedBody::Request {
                status,
                duration,
                tokens,
                ..
            } => {
                assert_eq!(*status, 200);
                assert_eq!(*duration, Duration::from_millis(1400));
                // The cache split survives doc→view (ATTACH mode): a reported
                // cache_read arrives; an unreported cache_creation stays None.
                assert_eq!(
                    *tokens,
                    Some(TokenCounts {
                        missing: Default::default(),
                        input: 70,
                        output: 30,
                        cache_read: Some(12),
                        cache_creation: None,
                        cache_creation_extended: None,
                        web_search_requests: None,
                    })
                );
            }
            other => panic!("expected request, got {other:?}"),
        }
        assert_eq!(view.logs.len(), 2);
        assert_eq!(view.logs[1].level, tracing::Level::ERROR);

        let switch = view.last_switch.expect("last switch");
        assert_eq!(switch.to, "a");
        assert_eq!(switch.from, None);
    }

    /// Activity client-name: the per-row tenant id + resolved display name
    /// survive doc→view (both render paths consume the doc), and docs from
    /// older daemons (no fields) stay `None` — the Name cell renders blank,
    /// never coerced into `local`.
    #[test]
    fn completed_tenant_and_client_name_survive_doc_to_view() {
        let mut json = doc_json();
        json["activity"]["completed"][0]["tenant"] = serde_json::json!("k-1");
        json["activity"]["completed"][0]["client_name"] = serde_json::json!("Z (U0TESTUSER1)");
        let doc: DashboardDoc = serde_json::from_value(json).expect("parse doc");
        let view = DashboardView::from_doc(&doc);
        match &view.completed[0].body {
            CompletedBody::Request {
                tenant,
                client_name,
                ..
            } => {
                assert_eq!(tenant.as_deref(), Some("k-1"));
                assert_eq!(client_name.as_deref(), Some("Z (U0TESTUSER1)"));
            }
            other => panic!("expected request, got {other:?}"),
        }

        let legacy: DashboardDoc = serde_json::from_value(doc_json()).expect("parse legacy doc");
        let view = DashboardView::from_doc(&legacy);
        match &view.completed[0].body {
            CompletedBody::Request {
                tenant,
                client_name,
                ..
            } => {
                assert_eq!(*tenant, None);
                assert_eq!(*client_name, None);
            }
            other => panic!("expected request, got {other:?}"),
        }
    }

    #[test]
    fn model_usage_survives_doc_to_view_without_loss() {
        // Local and attach both go through from_doc, so a row produced by the
        // document builder must reach the renderer input intact (req21/31).
        let doc: DashboardDoc = serde_json::from_value(doc_json()).expect("parse doc");
        let view = DashboardView::from_doc(&doc);
        assert_eq!(view.model_usage.len(), 1);
        let row = &view.model_usage[0];
        assert_eq!(row.group, "claude");
        assert_eq!(row.model, "claude-sonnet-4-5");
        assert_eq!(row.tokens_in, 100);
        assert_eq!(row.tokens_out, 50);
        assert_eq!(row.cache_read, Some(4000));
        assert_eq!(row.cache_creation, None);
        assert_eq!(row.in_flight, 1);
        assert_eq!(row.accounts.len(), 1);
        assert_eq!(row.efforts.len(), 2);
        assert_eq!(row.endpoints[0].label, "messages");
    }

    #[test]
    fn model_usage_defaults_to_empty_for_older_documents() {
        let mut value = doc_json();
        value.as_object_mut().unwrap().remove("model_usage");
        let doc: DashboardDoc = serde_json::from_value(value).expect("parse doc");
        let view = DashboardView::from_doc(&doc);
        assert!(view.model_usage.is_empty());
    }

    #[test]
    fn data_quality_labels_reach_the_view_with_canonical_defaults() {
        // doc_json() predates `data_quality` (issue #62 S2): the serde default
        // fills the canonical wording and from_doc carries it verbatim, so the
        // renderer shows identical labels for old and new daemons.
        let doc: DashboardDoc = serde_json::from_value(doc_json()).expect("parse doc");
        let view = DashboardView::from_doc(&doc);
        assert_eq!(view.data_quality.model_usage, "hydrated activity/runtime");
        assert_eq!(view.data_quality.cost, "API-equivalent estimate");
    }

    #[test]
    fn windowed_heatmap_survives_doc_to_view_without_loss() {
        // Local and attach both go through from_doc (issue #23), so the windowed
        // slices must reach the renderer input intact.
        let doc: DashboardDoc = serde_json::from_value(doc_json()).expect("parse doc");
        let view = DashboardView::from_doc(&doc);
        assert_eq!(view.windowed.len(), 2);
        let day = view
            .windowed
            .iter()
            .find(|w| w.window == "24h")
            .expect("24h slice");
        assert_eq!(day.cells.len(), 1);
        let cell = &day.cells[0];
        assert_eq!(cell.group, "claude");
        assert_eq!(cell.model, "claude-sonnet-4-5");
        assert_eq!(cell.account, "a");
        assert_eq!(cell.requests, 3);
        assert_eq!(cell.tokens, 4150);
        // The 72h slice is present but empty in this fixture.
        let three = view
            .windowed
            .iter()
            .find(|w| w.window == "72h")
            .expect("72h slice");
        assert!(three.cells.is_empty());
    }

    #[test]
    fn windowed_defaults_to_empty_for_older_documents() {
        let mut value = doc_json();
        value.as_object_mut().unwrap().remove("windowed");
        let doc: DashboardDoc = serde_json::from_value(value).expect("parse doc");
        let view = DashboardView::from_doc(&doc);
        assert!(view.windowed.is_empty());
    }

    #[test]
    fn email_anonymous_flag_survives_doc_to_view_and_defaults_off() {
        // A doc from an older daemon (no field) → masking off (E7 server-side
        // analogue); a current daemon's flag reaches the renderer input.
        let doc: DashboardDoc = serde_json::from_value(doc_json()).expect("parse doc");
        let view = DashboardView::from_doc(&doc);
        assert!(!view.email_anonymous, "absent field defaults off");

        let mut json = doc_json();
        json["email_anonymous"] = serde_json::json!(true);
        let doc: DashboardDoc = serde_json::from_value(json).expect("parse doc");
        let view = DashboardView::from_doc(&doc);
        assert!(view.email_anonymous);
        // The view snapshot keeps REAL ids — interactions (switch/remove)
        // address the pool by real name; masking is draw-time only.
        assert_eq!(view.snapshot.accounts[0].id.0, "a");
    }

    #[test]
    fn fable_weekly_survives_doc_to_view_and_toggle_defaults_on() {
        // A daemon that emits the scoped Fable window must reach the renderer
        // input intact through from_doc — `account.fable_weekly()` is what the
        // Fbl gauge (W3) reads, in BOTH backends. And an older daemon's doc with
        // no `show_fable_weekly` field defaults the gauge ON.
        let mut json = doc_json();
        json["accounts"][0]["fable_weekly"] = serde_json::json!({
            "utilization": 0.97, "resets_at": 1_600_000u64, "resets_in_secs": 600_000u64,
            "severity": "critical", "is_active": true,
        });
        json["accounts"][0]["scoped_limits"] = serde_json::json!([{
            "scope_label": "Fable", "utilization": 0.97, "resets_at": 1_600_000u64,
            "resets_in_secs": 600_000u64, "severity": "critical", "is_active": true,
        }]);
        let doc: DashboardDoc = serde_json::from_value(json).expect("parse doc");
        // Absent field → default ON.
        assert!(doc.show_fable_weekly, "absent wire field defaults ON");
        let view = DashboardView::from_doc(&doc);
        assert!(view.show_fable_weekly);
        let fable = view.snapshot.accounts[0]
            .fable_weekly()
            .expect("Fable scope rebuilt from doc");
        assert!((fable.window.utilization - 0.97).abs() < 1e-9);
        assert_eq!(fable.severity, LimitSeverity::Critical);
        assert!(fable.is_active);

        // An explicit `false` on the wire threads through to the view.
        let mut json = doc_json();
        json["show_fable_weekly"] = serde_json::json!(false);
        let doc: DashboardDoc = serde_json::from_value(json).expect("parse doc");
        let view = DashboardView::from_doc(&doc);
        assert!(!view.show_fable_weekly);
        // No scoped rows in this doc → empty, not a crash.
        assert!(view.snapshot.accounts[0].fable_weekly().is_none());
    }

    #[test]
    fn display_settings_survive_doc_to_view_and_default() {
        // A doc from an older daemon (neither field) → the built-in abbrev map
        // (empty) and `remaining` fill, mirroring the show_fable_weekly
        // additive convention.
        let doc: DashboardDoc = serde_json::from_value(doc_json()).expect("parse doc");
        let view = DashboardView::from_doc(&doc);
        assert_eq!(
            view.domain_abbrev,
            crate::config::default_domain_abbrev(),
            "absent wire field defaults to the built-in map"
        );
        assert!(
            view.domain_abbrev.is_empty(),
            "the built-in map names no deployment's domain"
        );
        assert_eq!(
            view.quota_display,
            crate::config::QuotaDisplay::Remaining,
            "default fill is remaining — full green bar draining"
        );

        // Explicit wire values thread through.
        let mut json = doc_json();
        json["domain_abbrev"] = serde_json::json!({"example.com": "ex"});
        json["quota_display"] = serde_json::json!("used");
        let doc: DashboardDoc = serde_json::from_value(json).expect("parse doc");
        let view = DashboardView::from_doc(&doc);
        assert_eq!(
            view.domain_abbrev.get("example.com").map(String::as_str),
            Some("ex")
        );
        assert_eq!(
            view.domain_abbrev.len(),
            1,
            "the wire map replaces the default"
        );
        assert_eq!(view.quota_display, crate::config::QuotaDisplay::Used);
    }

    /// Usage-control metadata (.prd/16) rides the SAME document into both
    /// backends, so the accounts surface shows reset counts identically in
    /// local and attach mode. An older daemon's doc (no field) yields an empty
    /// map — which the renderer must show as UNKNOWN, never as zero.
    #[test]
    fn usage_control_metadata_survives_doc_to_view() {
        let mut json = doc_json();
        json["accounts"][0]["usage_control"] = serde_json::json!({
            "available_resets": 3,
            "applicable_resets": 0,
            "last_refresh_ms": 1_000_000_000u64,
        });
        let doc: DashboardDoc = serde_json::from_value(json).expect("parse doc");
        let view = DashboardView::from_doc(&doc);
        let control = view.usage_control("a").expect("carried through from_doc");
        assert_eq!(control.available_resets, Some(3));
        assert_eq!(control.applicable_resets, Some(0));
        // The account WITHOUT the field has no entry at all (unknown ≠ 0).
        assert!(view.usage_control("b").is_none());

        let legacy: DashboardDoc = serde_json::from_value(doc_json()).expect("parse legacy doc");
        assert!(DashboardView::from_doc(&legacy).usage_controls.is_empty());
    }

    /// The compact accounts-table cell keeps four states apart: unknown (`?`),
    /// a plain count, a count whose resets upstream says are NOT applicable
    /// right now (`3*`), and an account whose provider has no controls (`—`).
    /// Unknown must never render as `0`.
    #[test]
    fn reset_cell_keeps_unknown_zero_and_non_applicable_apart() {
        use crate::proxy::usage_controls::UsageControlDoc;
        assert_eq!(reset_cell(None, "codex"), "?", "no metadata = unknown");
        assert_eq!(
            reset_cell(None, "oauth"),
            "?",
            "claude accounts have controls too"
        );
        assert_eq!(
            reset_cell(None, "apikey"),
            "—",
            "a provider with no controls is not 'unknown'"
        );
        assert_eq!(reset_cell(None, "grok"), "—");
        let ineligible = UsageControlDoc {
            eligibility: Some(crate::auth::codex_usage::ResetEligibility {
                eligible: Some(false),
                ineligible_reason: Some("surface".into()),
                weekly_resets_at: None,
            }),
            ..Default::default()
        };
        assert_eq!(reset_cell(Some(&ineligible), "oauth"), "n/e");
        let detail = reset_detail(Some(&ineligible), "oauth", SystemTime::UNIX_EPOCH);
        assert!(
            detail.starts_with("not eligible on this surface (surface)"),
            "{detail}"
        );
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_791_300_000);
        let eligible = UsageControlDoc {
            available_resets: Some(1),
            applicable_resets: Some(1),
            eligibility: Some(crate::auth::codex_usage::ResetEligibility {
                eligible: Some(true),
                ineligible_reason: None,
                weekly_resets_at: Some("2026-10-12T22:00:00+00:00".into()),
            }),
            credits: vec![crate::auth::codex_usage::ResetCredit {
                id: Some("g".into()),
                status: Some("available".into()),
                expires_at: Some("2026-10-22T16:00:00+00:00".into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let detail = reset_detail(Some(&eligible), "oauth", now);
        assert!(
            detail.starts_with("1 owned · 1 applicable now · expires "),
            "{detail}"
        );
        assert!(detail.contains("weekly resets"), "{detail}");
        assert!(
            detail.contains("(in "),
            "a future expiry carries a countdown: {detail}"
        );
        assert_eq!(
            expiry_label("not-a-date", now),
            "not-a-date",
            "unparseable stays visible"
        );
        // Soonest expiry is chosen by INSTANT: the +09:00 row expires before
        // the Z row even though it sorts after it as a string, and a
        // malformed row never wins.
        let credit = |id: &str, expires: &str| crate::auth::codex_usage::ResetCredit {
            id: Some(id.into()),
            status: Some("available".into()),
            expires_at: Some(expires.into()),
            ..Default::default()
        };
        let mixed = UsageControlDoc {
            credits: vec![
                credit("z", "2026-10-22T23:00:00Z"),
                credit("kst", "2026-10-23T00:30:00+09:00"),
                credit("bad", "garbage"),
            ],
            ..Default::default()
        };
        assert_eq!(earliest_expiry(&mixed), Some("2026-10-23T00:30:00+09:00"));
        let only_bad = UsageControlDoc {
            credits: vec![credit("bad", "garbage")],
            ..Default::default()
        };
        assert_eq!(earliest_expiry(&only_bad), None);
        assert!(expiry_label("2026-01-01T00:00:00Z", now).ends_with("(expired)"));
        let doc = |available, applicable| UsageControlDoc {
            available_resets: available,
            applicable_resets: applicable,
            ..Default::default()
        };
        assert_eq!(reset_cell(Some(&doc(None, None)), "codex"), "?");
        assert_eq!(reset_cell(Some(&doc(Some(0), Some(0))), "codex"), "0");
        assert_eq!(reset_cell(Some(&doc(Some(3), None)), "codex"), "3");
        assert_eq!(
            reset_cell(Some(&doc(Some(3), Some(0))), "codex"),
            "3*",
            "owned but none applicable now is visibly distinct"
        );
        assert_eq!(reset_cell(Some(&doc(Some(3), Some(3))), "codex"), "3");
    }

    /// The detail line spells the same facts out in words, including the
    /// applicability caveat, the last successful refresh and a retained error.
    #[test]
    fn reset_detail_spells_out_unknown_applicability_and_errors() {
        use crate::proxy::usage_controls::UsageControlDoc;
        let now = UNIX_EPOCH + Duration::from_secs(1_000_000);
        let none = reset_detail(None, "codex", now);
        assert!(none.contains("unknown"), "{none}");
        assert!(none.contains("f"), "names the refresh key: {none}");
        assert!(reset_detail(None, "apikey", now).contains("n/a"));

        let full = reset_detail(
            Some(&UsageControlDoc {
                available_resets: Some(3),
                applicable_resets: Some(0),
                last_refresh_ms: Some(999_940_000),
                ..Default::default()
            }),
            "codex",
            now,
        );
        assert!(full.contains("3 owned"), "{full}");
        assert!(full.contains("0 applicable now"), "{full}");
        assert!(full.contains("ago"), "carries the observation age: {full}");

        let failed = reset_detail(
            Some(&UsageControlDoc {
                available_resets: Some(3),
                last_error: Some("upstream 502".into()),
                ..Default::default()
            }),
            "codex",
            now,
        );
        assert!(
            failed.contains("3 owned") && failed.contains("upstream 502"),
            "a retained error never erases the last good observation: {failed}"
        );

        let pending = reset_detail(
            Some(&UsageControlDoc {
                available_resets: Some(3),
                pending_request_id: Some("01PENDING".into()),
                ..Default::default()
            }),
            "codex",
            now,
        );
        assert!(pending.contains("01PENDING"), "{pending}");
        assert!(pending.contains("pending"), "{pending}");
    }

    #[test]
    fn unknown_credential_kind_degrades_without_special_casing() {
        // `gemini` was the sample unknown kind until it became a real group
        // (docs/gemini/spec.md); any kind this build has never heard of
        // still degrades.
        let mut doc: DashboardDoc = serde_json::from_value(doc_json()).expect("parse doc");
        doc.accounts[0].kind = "mistral".into();
        let view = DashboardView::from_doc(&doc);
        assert_eq!(view.snapshot.accounts[0].credential_kind, "unknown");
    }

    #[test]
    fn gemini_credential_kind_maps_to_gemini_group() {
        let mut doc: DashboardDoc = serde_json::from_value(doc_json()).expect("parse doc");
        doc.accounts[0].kind = "gemini".into();
        let view = DashboardView::from_doc(&doc);
        assert_eq!(view.snapshot.accounts[0].credential_kind, "gemini");
        assert_eq!(
            view.snapshot.accounts[0].group,
            crate::routing::BackendGroup::Gemini
        );
    }

    #[test]
    fn grok_credential_kind_maps_to_grok_group() {
        // Attach-mode reconstruction must carry a grok account's group through
        // to BackendGroup::Grok, not fall through "unknown" to Claude.
        let mut doc: DashboardDoc = serde_json::from_value(doc_json()).expect("parse doc");
        doc.accounts[0].kind = "grok".into();
        let view = DashboardView::from_doc(&doc);
        assert_eq!(view.snapshot.accounts[0].credential_kind, "grok");
        assert_eq!(
            view.snapshot.accounts[0].group,
            crate::routing::BackendGroup::Grok
        );
    }

    #[test]
    fn endpoint_origin_survives_dashboard_wire_and_attached_view() {
        use crate::tui::Endpoint;
        let mut json = doc_json();
        for (wire, expected) in [
            (Some("open_ai"), Endpoint::OpenAi),
            (Some("google"), Endpoint::Google),
            (None, Endpoint::Anthropic),
        ] {
            {
                let row = &mut json["activity"]["in_flight"][0];
                if let Some(wire) = wire {
                    row["endpoint"] = wire.into();
                } else {
                    row.as_object_mut().unwrap().remove("endpoint");
                }
            }
            let row = &mut json["activity"]["completed"][0];
            if let Some(wire) = wire {
                row["endpoint"] = wire.into();
            } else {
                row.as_object_mut().unwrap().remove("endpoint");
            }
            let doc: DashboardDoc = serde_json::from_value(json.clone()).expect("decode");
            let doc: DashboardDoc =
                serde_json::from_slice(&serde_json::to_vec(&doc).unwrap()).unwrap();
            let view = DashboardView::from_doc(&doc);
            assert_eq!(view.in_flight[0].endpoint, expected);
            assert!(matches!(&view.completed[0].body,
                CompletedBody::Request { endpoint, .. } if *endpoint == expected));
        }
    }
    #[test]
    fn auth_history_survives_wire_and_old_documents_default_unknown() {
        let old: DashboardDoc = serde_json::from_value(doc_json()).unwrap();
        assert!(DashboardView::from_doc(&old).auth_history["a"].is_empty());
        let event = crate::account_history::AccountEvent::new(
            "a",
            "background_refresh",
            "permanent_failure",
            Some(400),
            "invalid_grant: refresh token expired",
            "auth_failed",
            now(),
        );
        let mut json = doc_json();
        json["accounts"][0]["auth_history"] = serde_json::to_value(vec![event.clone()]).unwrap();
        let wire: DashboardDoc = serde_json::from_value(json).unwrap();
        let wire: DashboardDoc =
            serde_json::from_slice(&serde_json::to_vec(&wire).unwrap()).unwrap();
        assert_eq!(
            DashboardView::from_doc(&wire).auth_history["a"],
            vec![event]
        );
    }

    fn team_seat() -> crate::proxy::plans::AccountPlan {
        crate::proxy::plans::AccountPlan {
            label: Some("max5".into()),
            rate_limit_tier: Some("default_claude_max_5x".into()),
            plan_type: None,
            account_type: Some(crate::auth::plan::AccountType::Team),
            organization_type: Some("claude_team".into()),
            plan_name: Some("Team".into()),
            seat_tier: Some("premium".into()),
        }
    }

    /// `.prd/25` amendment 2026-11-16: the table cells say the plan and
    /// whether it is a team seat; `?` = not known yet, `-` = no plans here.
    /// The `type` cell names only a team seat (owner 2026-11-17).
    #[test]
    fn plan_and_type_cells() {
        let seat = team_seat();
        assert_eq!(plan_cell(Some(&seat), "oauth"), "max5");
        assert_eq!(type_cell(Some(&seat)), "team");
        let codex = crate::proxy::plans::AccountPlan::codex("promax");
        assert_eq!(plan_cell(Some(&codex), "codex"), "promax");
        assert_eq!(type_cell(Some(&codex)), "", "personal says nothing");
        let codex_team = crate::proxy::plans::AccountPlan::codex("team");
        assert_eq!(type_cell(Some(&codex_team)), "team");
        // known label, unknown type (an older daemon)
        let bare = crate::proxy::plans::AccountPlan::claude("default_claude_max_20x");
        assert_eq!(plan_cell(Some(&bare), "oauth"), "max20");
        assert_eq!(type_cell(Some(&bare)), "");
        assert_eq!(plan_cell(None, "oauth"), "?");
        assert_eq!(type_cell(None), "");
        assert_eq!(plan_cell(None, "grok"), "-");
    }

    #[test]
    fn plan_summary_and_source_detail() {
        let seat = team_seat();
        assert_eq!(plan_summary(&seat).as_deref(), Some("max5 team"));
        assert_eq!(
            plan_source_detail(&seat).as_deref(),
            Some("org claude_team · tier default_claude_max_5x · seat premium · named \"Team\"")
        );
        let codex_team = crate::proxy::plans::AccountPlan::codex("team");
        assert_eq!(plan_summary(&codex_team).as_deref(), Some("team"));
        assert_eq!(
            plan_source_detail(&codex_team).as_deref(),
            Some("plan_type team")
        );
        let bare = crate::proxy::plans::AccountPlan::claude("default_claude_max_20x");
        assert_eq!(plan_summary(&bare).as_deref(), Some("max20"));
        // a personal subscription adds nothing in the TUI (owner 2026-11-17)
        let personal = crate::proxy::plans::AccountPlan::codex("promax");
        assert_eq!(plan_summary(&personal).as_deref(), Some("promax"));
    }

    /// Review P2: a plan with upstream values only (a tier that names no
    /// plan, no organization type) still reaches the view, so the modal can
    /// show the raw tier instead of "unknown".
    #[test]
    fn a_plan_with_upstream_values_only_reaches_the_view() {
        let mut wire = doc_json();
        wire["accounts"][0]["plan"] = serde_json::json!({ "rate_limit_tier": "default_raven" });
        let doc: crate::dashboard::DashboardDoc = serde_json::from_value(wire).unwrap();
        let view = DashboardView::from_doc(&doc);
        let plan = &view.plans["a"];
        assert_eq!(plan.label, None);
        assert_eq!(plan_summary(plan), None);
        assert_eq!(
            plan_source_detail(plan).as_deref(),
            Some("tier default_raven")
        );
    }

    /// The document carries the account type to the TUI (local and attach).
    #[test]
    fn the_document_carries_the_account_type() {
        let mut wire = doc_json();
        wire["accounts"][0]["plan"] = serde_json::json!({
            "label": "max5", "rate_limit_tier": "default_claude_max_5x",
            "account_type": "team", "organization_type": "claude_team"
        });
        let doc: crate::dashboard::DashboardDoc = serde_json::from_value(wire).unwrap();
        let view = DashboardView::from_doc(&doc);
        let plan = &view.plans["a"];
        assert_eq!(plan.label.as_deref(), Some("max5"));
        assert_eq!(
            plan.account_type,
            Some(crate::auth::plan::AccountType::Team)
        );
    }

    /// The theme's two defaults stay apart: a document without the field is
    /// an older daemon's and draws classic (not the config default), and the
    /// view remembers that it was absent; a present value is the daemon's;
    /// an unknown one is refused, never read as absent.
    #[test]
    fn tui_theme_absent_from_the_document_is_classic_and_unsupported() {
        use crate::config::TuiTheme;
        let view = |json| {
            serde_json::from_value::<DashboardDoc>(json).map(|doc| DashboardView::from_doc(&doc))
        };
        let old = view(doc_json()).expect("an older daemon's document");
        assert_eq!(old.tui_theme, None);
        assert_eq!(old.theme(), TuiTheme::Classic);

        for (name, theme) in [("classic", TuiTheme::Classic), ("new", TuiTheme::New)] {
            let mut json = doc_json();
            json["tui_theme"] = serde_json::json!(name);
            let view = view(json).expect(name);
            assert_eq!(view.tui_theme, Some(theme));
            assert_eq!(view.theme(), theme);
        }

        let mut json = doc_json();
        json["tui_theme"] = serde_json::json!("sepia");
        assert!(view(json).is_err());
    }
}
