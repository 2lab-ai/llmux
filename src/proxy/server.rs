//! axum listener + routing: `/llmux/status`, raw `/v1/oauth/token`
//! relay, and a catch-all that forwards everything else upstream (FR1).

mod managed;
#[cfg(unix)]
pub mod registration;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::extract::{ConnectInfo, Query, State};
use axum::middleware::Next;
use axum::response::{IntoResponse as _, Response};
use axum::routing::{get, post};
use axum::Router;
use http::{header, HeaderValue, StatusCode};

use super::idle_probe::ReqwestProber;
use super::logging::RequestLogger;
use super::pool_admin::{self, PoolAdminError};
use super::refresh::RefreshCoalescer;
use super::{forward, ProxyError};
use crate::config::{AccountConfig, AccountCredential, Config};
use crate::dashboard::{self, DashboardHub};
use crate::dashboard_wire;
use crate::logging::LogLine;
use crate::provider::anthropic::AnthropicPassthrough;
use crate::scheduler::idle_probe::IdleProber;
use crate::scheduler::select::SelectParams;
use crate::scheduler::usage::UsagePoller;
use crate::scheduler::{AccountId, AccountPool, Lane, PoolId, PoolSnapshot};
use crate::tui::{ActivityEvent, ACTIVITY_CHANNEL_CAP};

/// Periodic scheduler re-evaluation (FR3: selection runs on a tick, never
/// per-request). Public so the TUI can show a next-evaluation countdown.
pub const EVALUATE_TICK: Duration = Duration::from_secs(60);

/// Background token-refresh cadence. Each tick refreshes every healthy
/// oauth account whose remaining token lifetime is under
/// `scheduler.refresh_ahead_secs` — so tokens stay fresh with ZERO client
/// traffic (the request-time 5-minute proactive refresh in `forward` stays
/// as defense in depth). The first tick fires immediately at startup.
const REFRESH_TICK: Duration = Duration::from_secs(600);

/// Background refresh-ahead window for GEMINI tokens, replacing
/// `scheduler.refresh_ahead_secs` (default 7h) for that kind only. Google
/// access tokens live ~1h, so under the 7h window every gemini token is
/// permanently "due" and — one refresh per pass, soonest expiry first — would
/// win every pass and starve the other accounts' background refresh. Two
/// ticks ahead (milliseconds) still guarantees a pass sees each gemini token
/// before it expires.
const GEMINI_REFRESH_AHEAD_MS: u64 = 2 * 600 * 1000;

/// Hard deadline for hyper's graceful drain after `/llmux/shutdown`: once it
/// passes, the daemon exits even with connections still open.
///
/// WHY a hard exit exists at all: hyper's graceful shutdown releases the
/// listener immediately but then waits for EVERY in-flight connection to
/// close, and a client that never closes its connection waits forever. On
/// a shared host (2026-09-10..21) seven such connections kept a retired daemon (pid
/// 91799, started 08-27) alive for 25 days. A retired daemon is not idle: its
/// background refresh loop kept rotating the SAME OAuth refresh-token family
/// as its successor, so whichever daemon refreshed second got
/// `invalid_grant "Refresh token not found or invalid"` and benched the
/// account with a sticky `AuthFailed`. Bounding the drain bounds that overlap.
/// Generous on purpose (a long streaming response must still finish) — the
/// loops are already stopped by then, so the wait costs nothing but a socket.
pub const SHUTDOWN_DRAIN_DEADLINE: Duration = Duration::from_secs(600);

/// Operator override for [`SHUTDOWN_DRAIN_DEADLINE`], in whole seconds. Exists
/// so the deadline → exit path can be exercised end to end (the CLI
/// integration test holds a connection open against a 1s deadline) and so an
/// operator with a known-stuck client can shorten the wait without a rebuild.
/// Unset, unparsable or zero → the default.
pub const SHUTDOWN_DRAIN_DEADLINE_ENV: &str = "LLMUX_SHUTDOWN_DRAIN_DEADLINE_SECS";

/// The effective drain deadline: [`SHUTDOWN_DRAIN_DEADLINE_ENV`] when set to a
/// positive integer, else [`SHUTDOWN_DRAIN_DEADLINE`].
pub fn shutdown_drain_deadline() -> Duration {
    parse_drain_deadline(std::env::var(SHUTDOWN_DRAIN_DEADLINE_ENV).ok().as_deref())
}

/// [`shutdown_drain_deadline`]'s parse, separated from the environment read so
/// it is testable: positive whole seconds win, anything else is the default.
fn parse_drain_deadline(raw: Option<&str>) -> Duration {
    raw.and_then(|raw| raw.trim().parse::<u64>().ok())
        .filter(|secs| *secs > 0)
        .map(Duration::from_secs)
        .unwrap_or(SHUTDOWN_DRAIN_DEADLINE)
}

/// How long the exiting daemon waits for token refreshes that were in flight
/// when shutdown landed, whether the refresh loop or a request began them
/// ([`RefreshCoalescer::settle`]). The refresh loop is stopped COOPERATIVELY,
/// never aborted: a refresh has already rotated the provider-side token the
/// moment the token endpoint answers, and only the pool CAS + config persist
/// that follow make that rotation survive the restart. Aborting between the two
/// would hand the successor a refresh token the provider has just retired —
/// the very `invalid_grant` this change exists to remove. One refresh is one
/// HTTP round trip (10s connect timeout) plus a config read-merge-write, so
/// 30s is slack, not a wait anyone sees.
pub const REFRESH_SETTLE_TIMEOUT: Duration = Duration::from_secs(30);

/// The daemon's background loops, collected so they can be stopped the INSTANT
/// shutdown is requested rather than after the drain.
///
/// Same incident as [`SHUTDOWN_DRAIN_DEADLINE`]: while a retired daemon drains,
/// its refresh loop must not keep rotating refresh tokens the successor now
/// owns. Two stop mechanisms because the loops differ in what an interrupted
/// iteration costs:
/// - `abortable` (usage poller, evaluation tick, idle-probe sweep, activity
///   fold): read-only or idempotent per iteration — cancelled outright.
/// - `refresh_stop`: the token refresh loop watches this flag and exits
///   between passes; a pass already in flight runs to completion (see
///   [`REFRESH_SETTLE_TIMEOUT`] for why).
struct BackgroundTasks {
    abortable: Vec<tokio::task::AbortHandle>,
    refresh_stop: tokio::sync::watch::Sender<bool>,
}

impl BackgroundTasks {
    /// Stop every registered loop. Idempotent: aborting an already-aborted (or
    /// finished) task is a no-op and re-sending `true` changes nothing, so
    /// the post-serve call can repeat it unconditionally.
    fn stop_all(&self) {
        for handle in &self.abortable {
            handle.abort();
        }
        self.refresh_stop.send_replace(true);
    }
}

/// Run `pass` once per `period` tick until `stop` flips to `true` (or its
/// sender is gone). The stop is checked only BETWEEN passes: a pass that is in
/// flight when the flag lands finishes first, then the loop returns. This is
/// the cooperative-cancellation seam the token refresh loop runs on — the
/// generic shape exists so the "in-flight pass completes" guarantee can be
/// tested without a token endpoint.
///
/// Contract: once stop is set, NO new pass starts. The select is `biased`
/// with the stop arm first (an unbiased select could pick a ready tick over
/// an already-set stop — and the interval's first tick is always ready), and
/// the flag is re-read right before the pass for the case where stop lands
/// in the same poll the tick arm won.
pub(crate) async fn run_until_stopped<F, Fut>(
    period: Duration,
    mut stop: tokio::sync::watch::Receiver<bool>,
    mut pass: F,
) where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let mut interval = tokio::time::interval(period);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            biased;
            // `Err` = sender dropped = the daemon is going away; same exit.
            _ = stop.wait_for(|stopped| *stopped) => return,
            _ = interval.tick() => {}
        }
        if *stop.borrow() {
            return;
        }
        pass().await;
        if *stop.borrow() {
            return;
        }
    }
}

/// Per-account relayed-traffic totals, owned by the proxy (the scheduler
/// pool deliberately tracks quota windows only; src/scheduler is untouched).
#[derive(Debug, Default)]
pub struct UsageTotals {
    inner: Mutex<HashMap<String, AccountTotals>>,
}

/// Lifetime counters for one account (since proxy start).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct AccountTotals {
    pub requests: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
}

impl UsageTotals {
    pub fn record(
        &self,
        account: &AccountId,
        requests: u64,
        input_tokens: u64,
        output_tokens: u64,
    ) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = inner.entry(account.0.clone()).or_default();
        entry.requests = entry.requests.saturating_add(requests);
        entry.input_tokens = entry.input_tokens.saturating_add(input_tokens);
        entry.output_tokens = entry.output_tokens.saturating_add(output_tokens);
    }

    /// Record one relayed request with the usage it reported: the top-level
    /// input/output tokens plus those of its sub-usages (#278: advisor /
    /// compaction / billed fallback attempt), so the lifetime counters
    /// match the dashboard's account totals. One request, whatever its
    /// sub-usages.
    pub fn record_usage(&self, account: &AccountId, usage: &crate::proxy::sse::StreamUsage) {
        let (sub_in, sub_out) = crate::tui::SubUsage::input_output(&usage.sub_usage);
        self.record(
            account,
            1,
            usage.input_tokens.unwrap_or(0).saturating_add(sub_in),
            usage.output_tokens.unwrap_or(0).saturating_add(sub_out),
        );
    }

    pub fn get(&self, account: &AccountId) -> AccountTotals {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&account.0)
            .copied()
            .unwrap_or_default()
    }
}

/// Live (no-restart) values of the runtime-tunable settings, following the
/// `email_anonymous`/`round_robin` holder convention: seeded from config at
/// boot, flipped by `POST /llmux/settings` (persist-then-apply), read by
/// their consumers each use — `AppState.config` is a per-clone snapshot, so
/// shared mutable state must ride an `Arc`. Ceilings are stored as f64 bits
/// in `AtomicU64`.
#[derive(Debug)]
pub struct SettingsLive {
    pub tui_effects: AtomicBool,
    /// `true` = the dark violet theme (config `tui_theme`).
    pub tui_theme_new: AtomicBool,
    pub show_fable_weekly: AtomicBool,
    /// `true` = quota gauges fill with REMAINING (config `quota_display`).
    pub quota_remaining: AtomicBool,
    /// Model→group routing gate (config `routing.enabled`) — read by the
    /// forward path per request.
    pub routing_enabled: AtomicBool,
    /// Raw-io capture gate (config `raw_io.enabled`) — read per request.
    pub raw_io_enabled: AtomicBool,
    pub seven_day_max: AtomicU64,
    pub fable_weekly_max: AtomicU64,
    pub usage_max_age_secs: AtomicU64,
    /// Save mode cutoff, epoch seconds (config `scheduler.save_until`);
    /// 0 = off. Shared with the idle prober (it skips accounts save mode
    /// holds for good).
    pub save_until: Arc<AtomicU64>,
}

impl SettingsLive {
    fn from_config(config: &Config) -> Self {
        Self {
            tui_effects: AtomicBool::new(config.tui_effects),
            tui_theme_new: AtomicBool::new(
                config.tui_theme.unwrap_or_default() == crate::config::TuiTheme::New,
            ),
            show_fable_weekly: AtomicBool::new(config.show_fable_weekly),
            quota_remaining: AtomicBool::new(
                config.quota_display == crate::config::QuotaDisplay::Remaining,
            ),
            routing_enabled: AtomicBool::new(config.routing.enabled),
            raw_io_enabled: AtomicBool::new(config.raw_io.enabled),
            seven_day_max: AtomicU64::new(config.scheduler.seven_day_max.to_bits()),
            fable_weekly_max: AtomicU64::new(config.scheduler.fable_weekly_max.to_bits()),
            usage_max_age_secs: AtomicU64::new(config.scheduler.usage_max_age_secs),
            save_until: Arc::new(AtomicU64::new(config.scheduler.save_until.unwrap_or(0))),
        }
    }

    pub fn tui_theme(&self) -> crate::config::TuiTheme {
        if self.tui_theme_new.load(Ordering::Relaxed) {
            crate::config::TuiTheme::New
        } else {
            crate::config::TuiTheme::Classic
        }
    }

    pub fn quota_display(&self) -> crate::config::QuotaDisplay {
        if self.quota_remaining.load(Ordering::Relaxed) {
            crate::config::QuotaDisplay::Remaining
        } else {
            crate::config::QuotaDisplay::Used
        }
    }
}

/// Which pools a tenant walks, in order (`.prd/28-account-lending-and-key-
/// pools.md` rule 2, trace T1 3b). Built from config by [`PoolRoutingLive`];
/// names of pools that do not exist are already dropped, so
/// [`Self::order_for`] is a plain lookup on the request path.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PoolRouting {
    /// Extra pools per client key id (config `key_pools`): normalized, only
    /// existing named pools.
    pub key_pools: std::collections::BTreeMap<String, Vec<PoolId>>,
    /// Extra pools of a key without a `key_pools` entry and of the built-in
    /// `local` / `legacy` tenants (config `default_pools`), same filtering.
    pub default_pools: Vec<PoolId>,
    /// The named pools (config `pools`, implicit names excluded) with their
    /// settings: the live list `/llmux/status` reports, members or not.
    pub named: std::collections::BTreeMap<String, crate::config::PoolConfig>,
}

/// Owner label of `default_pools` in [`PoolRouting::build`]'s dropped list.
const DEFAULT_POOLS_OWNER: &str = "default_pools";

impl PoolRouting {
    /// Build from config. Each order is normalized
    /// ([`crate::config::normalize_pool_order`]) and keeps only names in
    /// config `pools`: `shared` is always last, and a `key:*` entry is never
    /// an extra pool. Also returns the `(owner, pool)` pairs dropped because
    /// the pool does not exist; the owner is a key id or `default_pools`.
    pub fn build(config: &Config) -> (Self, std::collections::BTreeSet<(String, String)>) {
        let mut dropped = std::collections::BTreeSet::new();
        let mut resolve = |owner: &str, order: &[String]| -> Vec<PoolId> {
            crate::config::normalize_pool_order(order)
                .into_iter()
                .filter_map(|name| {
                    if config.pools.contains_key(&name) && !PoolId::is_implicit_name(&name) {
                        Some(PoolId(name))
                    } else {
                        dropped.insert((owner.to_string(), name));
                        None
                    }
                })
                .collect()
        };
        let key_pools = config
            .key_pools
            .iter()
            .map(|(key_id, order)| (key_id.clone(), resolve(key_id, order)))
            .collect();
        let default_pools = resolve(DEFAULT_POOLS_OWNER, &config.default_pools);
        let named = config
            .pools
            .iter()
            .filter(|(name, _)| !PoolId::is_implicit_name(name))
            .map(|(name, pool)| (name.clone(), pool.clone()))
            .collect();
        (
            Self {
                key_pools,
                default_pools,
                named,
            },
            dropped,
        )
    }

    /// The pool order of tenant `tenant_id`: for a client key `K`,
    /// `[key:K] ++ (key_pools[K] or default_pools) ++ [shared]`; for the
    /// built-in `local` and `legacy` tenants, `default_pools ++ [shared]`.
    pub fn order_for(&self, tenant_id: &str) -> Vec<PoolId> {
        let mut order = Vec::new();
        let extras = match tenant_id {
            "local" | "legacy" => &self.default_pools,
            key_id => {
                order.push(PoolId::for_key(key_id));
                self.key_pools.get(key_id).unwrap_or(&self.default_pools)
            }
        };
        order.extend(extras.iter().cloned());
        order.push(PoolId::shared());
        order
    }
}

/// LIVE pool routing, same live-holder convention as [`SettingsLive`] /
/// `event_banners`: seeded from config in [`AppState::new`] and swapped
/// whenever the config is re-applied (`apply_roster`, every client-key
/// mutation), because `AppState.config` is a per-clone boot snapshot. The
/// lock is only held for a pointer clone or store, never across an await.
#[derive(Debug, Default)]
pub struct PoolRoutingLive {
    routing: RwLock<Arc<PoolRouting>>,
    /// Dropped `(owner, pool)` pairs already warned about: each warns once,
    /// and again only after it resolved in between.
    warned: Mutex<std::collections::BTreeSet<(String, String)>>,
}

impl PoolRoutingLive {
    fn from_config(config: &Config) -> Self {
        let live = Self::default();
        live.swap(config);
        live
    }

    /// The routing in force now.
    pub fn get(&self) -> Arc<PoolRouting> {
        self.routing
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// [`PoolRouting::order_for`] on the routing in force now.
    pub fn order_for(&self, tenant_id: &str) -> Vec<PoolId> {
        self.get().order_for(tenant_id)
    }

    /// Rebuild from `config` and swap it in.
    pub fn swap(&self, config: &Config) {
        let (routing, dropped) = PoolRouting::build(config);
        *self
            .routing
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::new(routing);
        let newly: Vec<(String, String)> = {
            let mut warned = self
                .warned
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let newly = dropped.difference(&warned).cloned().collect();
            *warned = dropped;
            newly
        };
        for (owner, pool) in newly {
            tracing::warn!(%owner, %pool, "pool order names a pool that does not exist; it is skipped");
        }
    }
}

/// Client key ids whose dedicated `key:<id>` pool is live: every key not
/// revoked. A suspended key keeps its pool (`.prd/28` rule 6).
fn live_key_ids(config: &Config) -> std::collections::BTreeSet<String> {
    config
        .client_keys
        .iter()
        .filter(|key| key.revoked_at_ms.is_none())
        .map(|key| key.id.clone())
        .collect()
}

/// Shared per-request state. Cloning is cheap (`Arc` inside the pool,
/// `reqwest::Client` is internally reference-counted).
#[derive(Clone)]
pub struct AppState {
    pub pool: AccountPool,
    pub client: reqwest::Client,
    /// The way of every client request to its upstream.
    pub uplinks: Arc<super::uplink::Uplinks>,
    pub config: Config,
    /// `None` when request logging is disabled.
    pub logger: Option<Arc<RequestLogger>>,
    /// The Anthropic passthrough provider (byte-identity fast path), held
    /// concretely (the trait's async `auth` is not dyn-compatible). Provider
    /// choice is per-account-credential at forward time: codex credentials
    /// route through [`Self::codex`], everything else through this.
    pub provider: Arc<AnthropicPassthrough>,
    /// The OpenAI Codex provider (Responses API translation) for
    /// `type: "codex"` accounts. Holds the per-process session id.
    pub codex: Arc<crate::provider::codex::CodexProvider>,
    /// xAI grok provider (docs/grok/spec.md): live-mutable shape behind
    /// `POST /llmux/grok`, same contract as `codex`.
    pub grok: Arc<crate::provider::grok::GrokProvider>,
    /// Google Antigravity provider (docs/gemini/spec.md §R3): Messages ↔
    /// Cloud Code translation. ONE shared instance because it owns the
    /// thought-signature cache that turn N's converter fills and turn N+1's
    /// request replays.
    pub gemini: Arc<crate::provider::gemini::GeminiProvider>,
    /// OpenRouter provider (docs/openrouter/spec.md). A PASSTHROUGH like
    /// [`Self::provider`] — not a translator — differing only in base URL,
    /// credential shape, and the `or-…` → upstream-slug `model` rewrite.
    pub openrouter: Arc<crate::provider::openrouter::OpenRouterProvider>,
    /// On-demand idle-account usage probe (issue #21). Fires at most one
    /// gated `max_tokens = 1` ping for a windowless account so the scheduler's
    /// ranking/display has real 7d data. Enabled by default (#45;
    /// `config.proxy.idle_probe.enabled`), with the background timer sweep in
    /// [`serve`] driving it; cooldown-gated per account so triggers never burst.
    pub idle_prober: Arc<IdleProber<ReqwestProber>>,
    /// Model→backend-group classifier, built from `config.routing`. When
    /// routing is disabled it is the builtin classifier and is never consulted
    /// for routing (forward passes `group = None`); it is still held so the
    /// status/eval paths can ask whether routing is on.
    pub classifier: Arc<crate::routing::Classifier>,
    /// Ephemeral, tenant-isolated main-model context for auto-mode monitors.
    pub auto_classifier_sessions: Arc<Mutex<super::auto_classifier::Sessions>>,
    /// Late assistant phase labels only; holds no transcript or reasoning bytes.
    pub(crate) late_phases: Arc<crate::provider::responses::LatePhases>,
    /// Coalesces concurrent OAuth refreshes per account.
    pub refresher: Arc<RefreshCoalescer>,
    /// Per-account relayed-traffic totals for `/llmux/status`.
    pub totals: Arc<UsageTotals>,
    /// Where refreshed tokens are persisted (read-merge-write). `None`
    /// disables persistence (tests).
    pub config_path: Option<PathBuf>,
    /// The gemini Google OAuth client ([`crate::config::GeminiConfig::
    /// oauth_client`]: environment over `config.gemini`), resolved once in
    /// [`Self::new`] — `config` never changes for the daemon's lifetime, so
    /// this is the same answer every call would give. `None` = not
    /// configured; read through [`Self::gemini_oauth_client`]. Tests set it
    /// directly so they never depend on the developer's environment.
    pub gemini_oauth: Option<crate::auth::gemini::GeminiOAuthClient>,
    /// Where finished requests are appended + replayed from on startup
    /// (req-persist A/C: stats survive restart, activity records kept with no
    /// retention). `None` disables activity persistence (unit tests; or no
    /// resolvable state dir). Defaults in [`Self::new`] to the state-dir
    /// `activity.jsonl`; e2e/integration callers override it to a tempdir so a
    /// driven request never touches the user's real log — same pattern as
    /// `config_path`.
    pub activity_log_path: Option<PathBuf>,
    /// Legacy `raw-io.jsonl` path anchoring the day-partitioned payload store
    /// (distinct from [`Self::activity_log_path`], which holds metadata only).
    /// `None` disables capture. Tests override the state-dir default with a
    /// temporary path to keep requests out of the user's store.
    pub raw_io_path: Option<PathBuf>,
    /// Activity feed emit side. The proxy / poller / refresher `try_send` and
    /// drop on full — best-effort observability, never backpressure (see
    /// `tui::event`). The matching receiver is folded into [`Self::hub`] by
    /// the `dashboard::fold` task `serve` spawns.
    pub events: Option<tokio::sync::mpsc::Sender<ActivityEvent>>,
    /// Server-owned dashboard fold (activity ring, totals, last switch,
    /// poller health, log console). The local TUI renders it directly; the
    /// `GET /llmux/dashboard` endpoint serializes it.
    pub hub: Arc<DashboardHub>,
    /// Claude conversations the API holds, so the next turn sends only what is
    /// new ([`super::threads`]).
    pub threads: Arc<super::threads::Threads>,
    /// Documents sent to attached TUIs lately, so the next poll can be answered
    /// with what changed ([`crate::dashboard_wire`]).
    dashboard_sent: Arc<crate::dashboard_wire::Sent>,
    /// Activity-event receiver, taken by `serve` to spawn the fold task.
    /// `Mutex<Option<_>>` so `AppState` stays `Clone` (the receiver is a
    /// single-consumer resource — only the first `serve` takes it).
    pending_events: Arc<Mutex<Option<tokio::sync::mpsc::Receiver<ActivityEvent>>>>,
    /// Tracing-bridge receiver (TUI mode only — the `RUST_LOG` channel feed
    /// into the hub's log console). `None` in plain/daemon mode, where the
    /// fold re-traces activity events so `server.log` keeps the history.
    pending_logs: Arc<Mutex<Option<tokio::sync::mpsc::Receiver<LogLine>>>>,
    /// Per-process request id source for activity-event correlation.
    pub request_counter: Arc<AtomicU64>,
    /// Server start, for `/llmux/status` uptime.
    pub started: Instant,
    /// Actually bound port (config port until `serve` binds; the OS-assigned
    /// port afterwards — matters for `proxy.port = 0` test servers).
    pub bound_port: Arc<AtomicU16>,
    /// LIVE value of the `email_anonymous` display setting: seeded from
    /// `config.email_anonymous`, flipped at runtime by `POST /llmux/settings`
    /// (which also persists it read-merge-write), read by `/llmux/status`,
    /// the dashboard document, and the local TUI each frame — so a flip
    /// reflects everywhere without a restart. Atomic (not `config`) because
    /// `AppState.config` is a per-clone snapshot; shared mutable state must
    /// ride an `Arc`.
    pub email_anonymous: Arc<AtomicBool>,
    /// Live runtime-tunable settings (see [`SettingsLive`]).
    pub settings_live: Arc<SettingsLive>,
    /// Live scheduler mode (config `scheduler.mode`), same atomic convention
    /// as `email_anonymous`: `false` = default, `true` = round-robin. A TUI
    /// `S` / `POST /llmux/scheduler-mode` flip reflects in the very next
    /// `select_params()` without restart.
    pub round_robin: Arc<AtomicBool>,
    /// LIVE value of the top-of-dashboard event banners (config `events`), same
    /// live-holder convention as `email_anonymous`/`round_robin`: seeded from
    /// `config.events` at boot, updated by `POST /llmux/events` (via
    /// [`Self::upsert_event`] / [`Self::remove_event`]) after the persist, and
    /// read into the dashboard document each frame/poll — so a running daemon
    /// serves the new banner immediately, in BOTH TUI backends. `RwLock` (not an
    /// atomic) because the value is a `Vec`; the lock is only ever held for a
    /// short clone/store, never across an await.
    pub event_banners: Arc<RwLock<Vec<crate::config::EventBanner>>>,
    /// LIVE downstream client-key registry (multi-tenant keys, #22): the auth
    /// gate resolves every request against THIS, not the boot-time `config`
    /// snapshot, so issue/suspend/resume/rotate/revoke bite without a restart.
    /// Mutations persist to disk first, then [`crate::proxy::keys::KeyRegistry::reload`]
    /// swaps the snapshot (persist-then-swap).
    pub keys: Arc<crate::proxy::keys::KeyRegistry>,
    /// LIVE pool routing (`.prd/28-account-lending-and-key-pools.md`): each
    /// tenant's pool order, read from here and never from the boot-time
    /// `config` snapshot. Swapped by [`Self::apply_pool_config`].
    pub pool_routing: Arc<PoolRoutingLive>,
    /// Accounts whose loan end could not be written, already warned about —
    /// config persistence is disabled, or the config no longer lists the
    /// account: the loan tick says so once per account, not every tick
    /// ([`Self::settle_loans`]).
    loan_end_warned: Arc<Mutex<std::collections::BTreeSet<String>>>,
    /// Graceful-shutdown trigger fired by `POST /llmux/shutdown`.
    pub shutdown: Arc<tokio::sync::Notify>,
    /// GUI-initiated OAuth login registry (FR4, `.prd/11-llmux-islands-spec.md`):
    /// the single in-flight browser login the daemon runs on behalf of an HTTP
    /// client (`llmux-islands`), behind `/llmux/login/{start,status,cancel}`.
    pub logins: Arc<super::login::LoginRegistry>,
    managed_logins: Arc<managed::Logins>,
    /// Daemon-owned usage-control state (`.prd/16-codex-usage-controls.md`):
    /// per-account reset counters / last-refresh / sanitized error, the
    /// pending-redemption registry, and the per-account control try-lock.
    /// Serialized additively onto the dashboard document; NEVER persisted into
    /// credentials.
    pub usage_controls: Arc<super::usage_controls::UsageControlStore>,
    /// Daemon-learned subscription plan per account (`.prd/25`), read by
    /// `/llmux/status` and the dashboard document. Display data only.
    pub plans: Arc<super::plans::PlanStore>,
    /// Where pending-redemption receipts are written before the irreversible
    /// consume POST (state dir `usage-resets.json`, atomic replace). `None`
    /// disables redemption entirely — an unrecorded redemption could be
    /// re-attempted with a fresh key after a crash. Tests point it at a
    /// tempdir, same pattern as `activity_log_path`.
    pub usage_control_state_path: Option<PathBuf>,
    /// Accounts the background token refresh leaves alone after a failure.
    pub refresh_retries: Arc<super::refresh::RefreshRetries>,
}

impl AppState {
    /// Build the shared state. The activity-event channel is created here:
    /// the emit `Sender` lands in [`Self::events`] and the matching `Receiver`
    /// is parked in [`Self::pending_events`] for `serve` to fold into the hub.
    /// `logs_rx` is the optional tracing-bridge feed (TUI mode); its absence
    /// is what tells the fold to re-trace activity events into `server.log`
    /// (daemon parity).
    pub fn new(
        config: Config,
        pool: AccountPool,
        logger: Option<Arc<RequestLogger>>,
        logs_rx: Option<tokio::sync::mpsc::Receiver<LogLine>>,
    ) -> Result<Self, ProxyError> {
        config.claude_code.validate().map_err(ProxyError::Config)?;
        let (events_tx, events_rx) = tokio::sync::mpsc::channel(ACTIVITY_CHANNEL_CAP);
        // Operator pause set from the loaded config — applied before the pool
        // serves its first selection so a paused account never gets picked at
        // boot (post-boot changes flow through `apply_roster`).
        pool.apply_paused(&config.paused_accounts);
        pool.apply_limits(&config.account_limits);
        // Pool membership too, so the boot evaluation already fills each
        // lane from its real members (`.prd/28` scenario 10: no write).
        pool.apply_pools(&config.pools, &config.account_pools, &live_key_ids(&config));
        // A silent upstream that connects then stalls would otherwise hang the
        // session and pin the account. The limit counts silence, not the whole
        // request, so long legitimate LLM streams are unaffected. Defense in
        // depth with the per-chunk timeout in `sse::passthrough_body`.
        let silence = Duration::from_secs(config.proxy.forward_idle_timeout_secs);
        let builder = || {
            reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(10))
                .redirect(reqwest::redirect::Policy::none())
        };
        // For small calls such as sign-in and usage. `read_timeout` starts with
        // the request, so it is no limit for a request that takes long to
        // upload: those go through `uplinks`.
        let client = builder().read_timeout(silence).build()?;
        let uplinks = Arc::new(super::uplink::Uplinks::new(builder(), silence)?);
        let provider = Arc::new(AnthropicPassthrough::new(config.upstream.clone()));
        let codex = Arc::new(crate::provider::codex::CodexProvider::with_shape(
            config.codex.upstream.clone(),
            crate::provider::codex::CodexShape::from_config(&config.codex),
        ));
        let grok = Arc::new(crate::provider::grok::GrokProvider::with_shape(
            config.grok.upstream.clone(),
            crate::provider::grok::GrokShape::from_config(&config.grok),
        ));
        let gemini = Arc::new(crate::provider::gemini::GeminiProvider::with_shape(
            config.gemini.upstream.clone(),
            crate::provider::gemini::GeminiShape::from_config(&config.gemini),
        ));
        let openrouter = Arc::new(crate::provider::openrouter::OpenRouterProvider::new(
            config.openrouter.upstream.clone(),
            config.openrouter.default_model.clone(),
        ));
        let settings_live = Arc::new(SettingsLive::from_config(&config));
        // On-demand idle probe (issue #21): reuses the same client + provider
        // hooks the forward path uses to send one gated `max_tokens = 1` ping.
        // It reads the live save-mode cutoff to skip accounts held for good.
        let idle_prober = Arc::new(
            IdleProber::new(
                pool.clone(),
                ReqwestProber::new(client.clone(), config.upstream.clone(), codex.clone()),
                config.proxy.idle_probe,
            )
            .with_save_until(settings_live.save_until.clone()),
        );
        // The classifier is built from config.routing whether or not routing
        // is enabled (it is simply not consulted on the forward path while
        // disabled — forward passes group = None).
        let classifier = Arc::new(crate::routing::Classifier::from_config(
            &config.routing.claude_models,
            &config.routing.codex_models,
            &config.routing.grok_models,
            &config.routing.openrouter_models,
            &config.routing.gemini_models,
            &config.routing.default_group,
        ));
        // A non-default upstream (staging, e2e mock) must also receive the
        // proxy's OWN token refreshes — otherwise refresh traffic would leak
        // to the production endpoint while everything else is redirected.
        let refresher = if config.upstream == crate::config::schema::DEFAULT_UPSTREAM {
            RefreshCoalescer::new()
        } else {
            RefreshCoalescer::with_token_url(format!(
                "{}/v1/oauth/token",
                config.upstream.trim_end_matches('/')
            ))
        };
        Ok(Self {
            pool,
            client,
            uplinks,
            logger,
            provider,
            codex,
            grok,
            gemini,
            openrouter,
            idle_prober,
            classifier,
            auto_classifier_sessions: Arc::new(Mutex::new(
                super::auto_classifier::Sessions::default(),
            )),
            late_phases: Arc::default(),
            refresher: Arc::new(refresher),
            totals: Arc::new(UsageTotals::default()),
            config_path: crate::config::config_path().ok(),
            gemini_oauth: config.gemini.oauth_client().ok(),
            activity_log_path: crate::cli::daemon::activity_log_path(),
            raw_io_path: crate::cli::daemon::raw_io_path(),
            bound_port: Arc::new(AtomicU16::new(config.proxy.port)),
            email_anonymous: Arc::new(AtomicBool::new(config.email_anonymous)),
            settings_live,
            round_robin: Arc::new(AtomicBool::new(
                config.scheduler.mode == crate::config::SchedulerMode::RoundRobin,
            )),
            event_banners: Arc::new(RwLock::new(config.events.clone())),
            keys: Arc::new(crate::proxy::keys::KeyRegistry::from_config(&config)),
            pool_routing: Arc::new(PoolRoutingLive::from_config(&config)),
            loan_end_warned: Arc::default(),
            hub: Arc::new(DashboardHub::with_pricing_overrides(&config.pricing)),
            config,
            events: Some(events_tx),
            threads: Arc::default(),
            dashboard_sent: Arc::default(),
            pending_events: Arc::new(Mutex::new(Some(events_rx))),
            pending_logs: Arc::new(Mutex::new(logs_rx)),
            request_counter: Arc::new(AtomicU64::new(0)),
            started: Instant::now(),
            shutdown: Arc::new(tokio::sync::Notify::new()),
            logins: Arc::new(super::login::LoginRegistry::default()),
            managed_logins: Arc::default(),
            usage_controls: Arc::new(super::usage_controls::UsageControlStore::default()),
            plans: Arc::new(super::plans::PlanStore::default()),
            // `<state dir>/usage-resets.json`, derived from the activity log's
            // own resolved path so the XDG rule lives in ONE place
            // (`cli::daemon::state_dir`, which this crate does not re-implement).
            usage_control_state_path: crate::cli::daemon::activity_log_path()
                .map(|p| p.with_file_name("usage-resets.json")),
            refresh_retries: Arc::default(),
        })
    }

    /// The configured gemini OAuth client, or the one operator-facing
    /// "not configured" error every gemini login / refresh surfaces.
    pub fn gemini_oauth_client(
        &self,
    ) -> Result<&crate::auth::gemini::GeminiOAuthClient, crate::auth::AuthError> {
        self.gemini_oauth
            .as_ref()
            .ok_or(crate::auth::AuthError::GeminiClientNotConfigured)
    }

    pub fn select_params(&self) -> SelectParams {
        let mut params = SelectParams::from(&self.config.scheduler);
        // The live atomics win over the boot-time config snapshot.
        params.mode = if self.round_robin.load(Ordering::Relaxed) {
            crate::config::SchedulerMode::RoundRobin
        } else {
            crate::config::SchedulerMode::Default
        };
        let live = &self.settings_live;
        params.seven_day_max = f64::from_bits(live.seven_day_max.load(Ordering::Relaxed));
        params.fable_weekly_max = f64::from_bits(live.fable_weekly_max.load(Ordering::Relaxed));
        params.usage_max_age = Duration::from_secs(live.usage_max_age_secs.load(Ordering::Relaxed));
        params.save_until = match live.save_until.load(Ordering::Relaxed) {
            0 => None,
            secs => Some(SystemTime::UNIX_EPOCH + Duration::from_secs(secs)),
        };
        params
    }

    /// Turn save mode on (`Some(epoch secs)`) or off (`None`) live, persisted
    /// to config `scheduler.save_until`. Persist first: a failed write leaves
    /// the live scheduler untouched. Then every group is re-evaluated at once
    /// (as a pause does through `apply_roster`), so a held current account is
    /// moved off before the next request.
    pub fn set_save_until(&self, until: Option<u64>) -> Result<(), crate::config::ConfigError> {
        let Some(path) = &self.config_path else {
            return Err(crate::config::ConfigError::PersistenceUnavailable);
        };
        // Persist and publish as one step: two concurrent calls must not leave
        // the file holding one cutoff and the live scheduler the other.
        let _config_write = crate::config::write_lock();
        crate::config::update_path(path, |c| c.scheduler.save_until = until)?;
        self.apply_save_until(until);
        tracing::info!(save_until = ?until, "save mode updated");
        Ok(())
    }

    /// Use a stored save mode cutoff: the scheduler sees it, and accounts it
    /// now holds lose their pin and their place at once.
    fn apply_save_until(&self, until: Option<u64>) {
        self.settings_live
            .save_until
            .store(until.unwrap_or(0), Ordering::Relaxed);
        let params = self.select_params();
        let now = SystemTime::now();
        // A pin on a held account ends, as a pause ends it.
        self.pool.end_pins_held_by_save(&params, now);
        self.evaluate_lanes(&params, now);
    }

    /// Flip the scheduler mode live + persist it (config `scheduler.mode`,
    /// read-merge-write). Returns the newly effective mode.
    pub fn set_scheduler_mode(
        &self,
        mode: crate::config::SchedulerMode,
    ) -> Result<crate::config::SchedulerMode, crate::config::ConfigError> {
        // Persist FIRST (config-editor contract): a failed write must leave
        // the live scheduler untouched — never let disk and runtime diverge.
        // No config path = nothing to persist → refuse rather than diverge.
        let Some(path) = &self.config_path else {
            return Err(crate::config::ConfigError::PersistenceUnavailable);
        };
        let _config_write = crate::config::write_lock();
        crate::config::update_path(path, |c| c.scheduler.mode = mode)?;
        self.round_robin.store(
            mode == crate::config::SchedulerMode::RoundRobin,
            Ordering::Relaxed,
        );
        tracing::info!(mode = mode.label(), "scheduler mode updated");
        Ok(mode)
    }

    /// On-demand idle-account probe trigger (issue #21). For every account in
    /// `group` (or all accounts on the legacy `None` path) whose window data
    /// needs a probe — none at all, or every window stale past
    /// `stale_after_secs` (Z 2026-07-15 cold-refresh) — spawn a single gated
    /// `max_tokens = 1` probe so the next ranking/display has real data. Each
    /// spawn is fully gated inside `IdleProber::probe_if_idle` (kill-switch +
    /// per-account cooldown + needs-window re-check), so this is safe to call
    /// on every forwarded request: a no-op when probing is disabled, and at
    /// most one send per account per cooldown otherwise. Spawned, never
    /// awaited — the probe must not add latency to the request that triggered
    /// it.
    pub fn trigger_idle_probes(&self, group: Option<crate::routing::BackendGroup>) {
        if !self.config.proxy.idle_probe.enabled {
            return;
        }
        let now = SystemTime::now();
        let stale_after =
            std::time::Duration::from_secs(self.config.proxy.idle_probe.stale_after_secs);
        let snapshot = self.pool.snapshot();
        for account in snapshot.accounts.iter().filter(|a| {
            group.is_none_or(|g| a.group == g)
                && crate::scheduler::idle_probe::windows_need_probe(
                    a.seven_day.as_ref(),
                    now,
                    stale_after,
                )
        }) {
            let prober = self.idle_prober.clone();
            let id = account.id.clone();
            tokio::spawn(async move {
                prober.probe_if_idle(&id, SystemTime::now()).await;
            });
        }
    }

    /// Next activity-event correlation id (never leaves this process). 1-based
    /// to match [`RequestLogger::next_request_id`]: the first request is id 1,
    /// so the codex trace, the request log, and the dashboard feed all show the
    /// same ascending ids. A bare `fetch_add` would return 0 for the first
    /// request, which then surfaced as `"id":0` on every trace line in a
    /// single-request session.
    pub fn next_request_id(&self) -> u64 {
        self.request_counter.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Apply and explain an account exclusion, guarded by the request's credential.
    pub(crate) fn record_auth_failure(
        &self,
        account: &AccountId,
        expected: &crate::scheduler::AccountFingerprint,
        status: Option<http::StatusCode>,
        reason: &str,
        cause: crate::auth_cause::AuthCause,
    ) -> bool {
        let applied = self
            .pool
            .record_auth_failure_if(account, expected, status, cause);
        self.hub
            .account_history
            .record(crate::account_history::AccountEvent::new(
                &account.0,
                "auth_state",
                if applied { "excluded" } else { "discarded" },
                status.map(|s| s.as_u16()),
                reason,
                if applied {
                    "account excluded (auth_failed); re-login required"
                } else {
                    "retired credential; current login unchanged"
                },
                SystemTime::now(),
            ));
        applied
    }

    /// Emit an activity event: `try_send`, dropped on a full channel.
    pub fn emit(&self, event: ActivityEvent) {
        if let Some(events) = &self.events {
            let _ = events.try_send(event);
        }
    }

    /// Add (upsert) an API-key account: read-merge-write the config, then swap
    /// the merged roster into the live pool and re-select so the running daemon
    /// serves it with no restart. The SINGLE in-process implementation behind
    /// both the local TUI `a`-key path and the `POST /llmux/add-account`
    /// endpoint. `name = None` assigns the next `api-N` on the FRESH on-disk
    /// state. The api key is never logged. Returns `(resolved_name, outcome)`.
    pub fn add_apikey_account(
        &self,
        name: Option<&str>,
        api_key: &str,
    ) -> Result<(String, crate::config::Upsert), crate::config::ConfigError> {
        self.add_apikey_account_checked(name, api_key, false)
    }

    fn add_apikey_account_checked(
        &self,
        name: Option<&str>,
        api_key: &str,
        create_only: bool,
    ) -> Result<(String, crate::config::Upsert), crate::config::ConfigError> {
        let Some(path) = &self.config_path else {
            return Err(crate::config::ConfigError::NoConfigDir);
        };
        let mut resolved = String::new();
        let mut outcome = crate::config::Upsert::Added;
        let _config_write = crate::config::write_lock();
        let merged = crate::config::try_update_path(path, |c| {
            resolved = match name {
                Some(n) => n.to_string(),
                None => {
                    let next = c
                        .accounts
                        .iter()
                        .filter(|a| a.name.starts_with("api-"))
                        .count()
                        + 1;
                    format!("api-{next}")
                }
            };
            if create_only
                && c.accounts.iter().any(|row| {
                    row.name == resolved
                        || legacy_account_label(&row.name) == Some(resolved.as_str())
                })
            {
                return Err(crate::config::ConfigError::AccountConflict);
            }
            outcome = c.upsert_account(AccountConfig {
                name: resolved.clone(),
                credential: AccountCredential::Apikey {
                    api_key: api_key.to_string(),
                },
            });
            Ok(())
        })?;
        self.apply_roster(&merged);
        // Names are not credentials; the api key never reaches a log line.
        tracing::info!(account = %resolved, action = ?outcome, "account added");
        Ok((resolved, outcome))
    }

    /// Remove an account by name: read-merge-write removal, then reload the
    /// live pool. The SINGLE in-process implementation behind both the local
    /// TUI `r`-key path and the `POST /llmux/remove-account` endpoint. Returns
    /// `Ok(true)` when an account was removed, `Ok(false)` when none matched.
    /// Set / clear the operator pause on one account (config
    /// `paused_accounts` — read-merge-write, then roster re-apply so the live
    /// pool honors it immediately, no restart). `Ok(false)` when no account
    /// with that name exists. A paused CURRENT account is moved off
    /// cooperatively by the next evaluate tick.
    pub fn set_account_paused(
        &self,
        name: &str,
        paused: bool,
    ) -> Result<bool, crate::config::ConfigError> {
        self.set_account_paused_checked(name, paused, &AccountGuard::default(), None)
    }

    fn set_account_paused_checked(
        &self,
        name: &str,
        paused: bool,
        guard: &AccountGuard,
        permit: Option<&managed::Permit>,
    ) -> Result<bool, crate::config::ConfigError> {
        let Some(path) = &self.config_path else {
            return Err(crate::config::ConfigError::NoConfigDir);
        };
        let mut known = false;
        let _config_write = crate::config::write_lock();
        let merged = crate::config::try_update_path(path, |c| {
            if let Some(permit) = permit {
                permit.authorize(c, Some(name))?;
            }
            guard.check(self, c, name)?;
            known = c.accounts.iter().any(|a| a.name == name);
            if known {
                if paused {
                    c.paused_accounts.insert(name.to_string());
                } else {
                    c.paused_accounts.remove(name);
                }
            }
            Ok(())
        })?;
        if known {
            self.apply_roster(&merged);
            tracing::info!(account = %name, paused, "account pause updated");
        }
        Ok(known)
    }

    /// Serialize one client-key mutation: load the on-disk config, apply
    /// `mutate`, and only if it succeeds write the file back and swap the
    /// live registry snapshot (persist-then-swap; multi-tenant #22 MUST-FIX
    /// 1). A domain error aborts BEFORE the write, so the file really is
    /// untouched on failure. The whole sequence runs under the config-write
    /// lock ([`crate::config::write_lock`]) so concurrent writers can't lose
    /// updates.
    ///
    /// Pool membership is re-applied after the swap (`.prd/28` rule 6): a
    /// revoked key's dedicated subscriptions return to `shared`, a suspended
    /// key keeps them; then the lanes are re-evaluated.
    fn mutate_client_keys<T, F>(&self, mutate: F) -> Result<T, KeyAdminError>
    where
        F: FnOnce(&mut Config) -> Result<T, KeyAdminError>,
    {
        let Some(path) = &self.config_path else {
            return Err(KeyAdminError::Config(
                crate::config::ConfigError::NoConfigDir,
            ));
        };
        let _config_write = crate::config::write_lock();
        let mut config = crate::config::load_path(path).map_err(KeyAdminError::Config)?;
        let value = mutate(&mut config)?;
        crate::config::save_path(path, &config).map_err(KeyAdminError::Config)?;
        self.keys.reload(&config);
        self.apply_pool_config(&config);
        self.evaluate_lanes(&self.select_params(), SystemTime::now());
        Ok(value)
    }

    /// Count of ACTIVE admin credentials in `config`: the legacy shared
    /// `proxy.api_key` (full capability, counts as one) plus non-suspended,
    /// non-revoked admin client keys.
    fn active_admin_credentials(config: &Config) -> usize {
        let legacy = usize::from(config.proxy.api_key.is_some());
        legacy
            + config
                .client_keys
                .iter()
                .filter(|k| {
                    matches!(k.kind, crate::config::ClientKeyKind::Admin)
                        && !k.suspended
                        && k.revoked_at_ms.is_none()
                })
                .count()
    }

    /// Issue a new downstream client key. Returns the stored row plus the
    /// plaintext secret — the ONLY surface that ever returns it.
    pub fn issue_client_key(
        &self,
        name: &str,
        email: Option<String>,
        kind: crate::config::ClientKeyKind,
    ) -> Result<(crate::config::ClientKey, String), KeyAdminError> {
        self.issue_scoped_client_key(name, email, kind, false)
    }

    fn issue_scoped_client_key(
        &self,
        name: &str,
        email: Option<String>,
        kind: crate::config::ClientKeyKind,
        manager: bool,
    ) -> Result<(crate::config::ClientKey, String), KeyAdminError> {
        let name = name.trim();
        if name.is_empty() {
            return Err(KeyAdminError::NameRequired);
        }
        let issued = crate::config::generate_client_key();
        let name = name.to_string();
        let prefix = issued.prefix.clone();
        let digest = issued.digest.clone();
        let stored = self.mutate_client_keys(move |c| {
            // Names must stay unique among non-revoked keys so the CLI can
            // resolve them unambiguously (mutations themselves are id-only).
            if c.client_keys
                .iter()
                .any(|k| k.revoked_at_ms.is_none() && k.name == name)
            {
                return Err(KeyAdminError::NameTaken(name));
            }
            // Attribution ids must be unique FOREVER (revoked rows included —
            // history joins on them), so regenerate on the astronomically
            // rare collision instead of silently merging two tenants.
            let mut id = crate::config::generate_client_key_id();
            while c.client_keys.iter().any(|k| k.id == id) {
                id = crate::config::generate_client_key_id();
            }
            let row = crate::config::ClientKey {
                id,
                name,
                email: email.filter(|e| !e.trim().is_empty()),
                kind,
                key_prefix: prefix,
                key_digest: digest,
                account_manager_grant: manager.then(|| ulid::Ulid::new().to_string()),
                retired_digests: Vec::new(),
                suspended: false,
                created_at_ms: now_epoch_ms(),
                revoked_at_ms: None,
            };
            c.client_keys.push(row.clone());
            Ok(row)
        })?;
        tracing::info!(id = %stored.id, name = %stored.name, "client key issued");
        Ok((stored, issued.secret))
    }

    /// Suspend / resume an issued key. Refuses to suspend the last active
    /// admin credential (self-lockout / fail-open guard).
    pub fn set_client_key_suspended(
        &self,
        id: &str,
        suspended: bool,
    ) -> Result<crate::config::ClientKey, KeyAdminError> {
        let id = id.to_string();
        let key = self.mutate_client_keys(move |c| {
            let i = c
                .client_keys
                .iter()
                .position(|k| k.id == id && k.revoked_at_ms.is_none())
                .ok_or(KeyAdminError::NotFound)?;
            let is_active_admin =
                matches!(c.client_keys[i].kind, crate::config::ClientKeyKind::Admin)
                    && !c.client_keys[i].suspended;
            if suspended && is_active_admin && Self::active_admin_credentials(c) <= 1 {
                return Err(KeyAdminError::LastAdmin);
            }
            if suspended && c.client_keys[i].account_manager_grant.is_some() {
                // A pending authorization must not survive suspension and resumption.
                c.client_keys[i].account_manager_grant = Some(ulid::Ulid::new().to_string());
            }
            c.client_keys[i].suspended = suspended;
            Ok(c.client_keys[i].clone())
        })?;
        tracing::info!(id = %key.id, name = %key.name, suspended, "client key suspend updated");
        Ok(key)
    }

    /// Soft-revoke an issued key: authentication stops immediately, but the
    /// row (id/name/email) is preserved forever so historical usage keeps its
    /// attribution. Refuses to revoke the last active admin credential.
    ///
    /// The same write ends the key's pools (`.prd/28` rule 6): its
    /// `key_pools` entry is dropped and its dedicated subscriptions return to
    /// `shared`.
    pub fn revoke_client_key(&self, id: &str) -> Result<crate::config::ClientKey, KeyAdminError> {
        let id = id.to_string();
        let (key, returned) = self.mutate_client_keys(move |c| {
            let i = c
                .client_keys
                .iter()
                .position(|k| k.id == id && k.revoked_at_ms.is_none())
                .ok_or(KeyAdminError::NotFound)?;
            let is_active_admin =
                matches!(c.client_keys[i].kind, crate::config::ClientKeyKind::Admin)
                    && !c.client_keys[i].suspended;
            if is_active_admin && Self::active_admin_credentials(c) <= 1 {
                return Err(KeyAdminError::LastAdmin);
            }
            c.client_keys[i].revoked_at_ms = Some(now_epoch_ms());
            c.client_keys[i].account_manager_grant = None;
            let key = c.client_keys[i].clone();
            let returned = crate::proxy::pool_admin::release_key(c, &id);
            Ok((key, returned))
        })?;
        tracing::info!(id = %key.id, name = %key.name, "client key revoked");
        for account in returned {
            tracing::info!(%account, pool = PoolId::SHARED, until = "-", key = %key.id, "pool assigned (key revoked)");
        }
        Ok(key)
    }

    /// Rotate an issued key: a NEW secret under the SAME attribution id, so
    /// usage continuity is a property of the API, not a promise. The old
    /// secret's digest moves to `retired_digests`: refused from remote peers,
    /// still attributed to this key from loopback for a grace window (see
    /// [`crate::proxy::keys::KeyRegistry::resolve`]). Returns the updated row
    /// plus the new plaintext (shown once).
    pub fn rotate_client_key(
        &self,
        id: &str,
    ) -> Result<(crate::config::ClientKey, String), KeyAdminError> {
        let id = id.to_string();
        let issued = crate::config::generate_client_key();
        let prefix = issued.prefix.clone();
        let digest = issued.digest.clone();
        let key = self.mutate_client_keys(move |c| {
            let i = c
                .client_keys
                .iter()
                .position(|k| k.id == id && k.revoked_at_ms.is_none())
                .ok_or(KeyAdminError::NotFound)?;
            let key = &mut c.client_keys[i];
            key.retire_digest(digest, now_epoch_ms());
            key.key_prefix = prefix;
            Ok(key.clone())
        })?;
        tracing::info!(id = %key.id, name = %key.name, "client key rotated");
        Ok((key, issued.secret))
    }

    /// Set / clear the per-account ceiling overrides (config `account_limits`)
    /// — read-merge-write + live roster re-apply, like
    /// [`Self::set_account_paused`]. An all-`None` limits value removes the
    /// entry (global ceilings apply again). `Ok(false)` = unknown account.
    pub fn set_account_limits(
        &self,
        name: &str,
        limits: crate::config::AccountLimits,
    ) -> Result<bool, crate::config::ConfigError> {
        let Some(path) = &self.config_path else {
            return Err(crate::config::ConfigError::NoConfigDir);
        };
        let mut known = false;
        let _config_write = crate::config::write_lock();
        let merged = crate::config::update_path(path, |c| {
            known = c.accounts.iter().any(|a| a.name == name);
            if known {
                if limits.is_empty() {
                    c.account_limits.remove(name);
                } else {
                    c.account_limits.insert(name.to_string(), limits);
                }
            }
        })?;
        if known {
            self.apply_roster(&merged);
            tracing::info!(account = %name, ?limits, "account limits updated");
        }
        Ok(known)
    }

    /// One pool write (`.prd/28` trace T2 3b-3c), shaped like
    /// [`Self::mutate_client_keys`] and under the same lock (assignments and
    /// key orders name live keys, so they serialize with key revokes): read
    /// the on-disk config, validate and edit it, and only on success write it
    /// back, then apply membership and routing live and re-evaluate the
    /// lanes. A validation failure returns before the write, so the file is
    /// untouched; a failed write leaves the live state as it was.
    fn mutate_pool_config<T>(
        &self,
        mutate: impl FnOnce(&mut Config) -> Result<T, PoolAdminError>,
    ) -> Result<T, PoolAdminError> {
        self.write_pool_config(false, mutate)
    }

    /// [`Self::mutate_pool_config`]; with `pauses` the written pause set
    /// (`paused_accounts`) is applied live too, BEFORE membership: the two
    /// applies take the pool lock separately, and an account that leaves a
    /// pool paused must never be `shared` and unpaused in between. An edit
    /// that leaves the config as it was read writes nothing and applies
    /// nothing (the loan tick runs every minute).
    fn write_pool_config<T>(
        &self,
        pauses: bool,
        mutate: impl FnOnce(&mut Config) -> Result<T, PoolAdminError>,
    ) -> Result<T, PoolAdminError> {
        self.write_pool_config_or_apply(pauses, mutate, |_| false)
    }

    /// [`Self::write_pool_config`], where `apply_unchanged` may still ask for
    /// the live apply of a config the edit left as it was read (nothing is
    /// written then): the loan tick's way to heal live state that the file
    /// already moved past.
    fn write_pool_config_or_apply<T>(
        &self,
        pauses: bool,
        mutate: impl FnOnce(&mut Config) -> Result<T, PoolAdminError>,
        apply_unchanged: impl FnOnce(&T) -> bool,
    ) -> Result<T, PoolAdminError> {
        let Some(path) = &self.config_path else {
            return Err(PoolAdminError::Config(
                crate::config::ConfigError::NoConfigDir,
            ));
        };
        let _config_write = crate::config::write_lock();
        let mut config = crate::config::load_path(path).map_err(PoolAdminError::Config)?;
        let read = config.clone();
        let value = mutate(&mut config)?;
        if config != read {
            crate::config::save_path(path, &config).map_err(PoolAdminError::Config)?;
        } else if !apply_unchanged(&value) {
            return Ok(value);
        }
        if pauses {
            self.pool.apply_paused(&config.paused_accounts);
        }
        self.apply_pool_config(&config);
        self.evaluate_lanes(&self.select_params(), SystemTime::now());
        Ok(value)
    }

    /// The loan tick (`.prd/28` rule 5, trace T3), run on every evaluation
    /// tick before the lanes are re-evaluated. It reads live state only, and
    /// writes the config only when a loan needs it — both in one
    /// read-merge-write ([`pool_admin::settle_loans`]):
    ///
    /// - a loan whose end waits on the weekly reset, once its account has a
    ///   7d reading with a reset ahead of `now`, is resolved to that reset
    ///   minus 1 h and stored; later readings never move it;
    /// - a loan whose end time has passed
    ///   ([`crate::scheduler::select::lend_ended`]) loses its
    ///   `account_pools` entry (back to `shared`) and the account is paused,
    ///   then both are applied live and the lanes re-evaluated.
    ///
    /// A failed write is warned about and retried on the next tick. Until it
    /// lands the live end time stays set, so the `LendEnded` gate keeps the
    /// account out of use.
    pub fn settle_loans(&self, now: SystemTime) {
        self.settle_loans_with(now, || {});
    }

    /// [`Self::settle_loans`], running `between` inside the write, after the
    /// config is read and before it is edited and saved: the interleave
    /// point of the write-race test.
    fn settle_loans_with(&self, now: SystemTime, between: impl FnOnce()) {
        let resets: Vec<(String, u64)> = self
            .pool
            .pending_reset_loans(now)
            .into_iter()
            .map(|(account, resets_at)| (account.0, epoch_secs(resets_at)))
            .collect();
        let due: Vec<String> = self
            .pool
            .snapshot()
            .accounts
            .iter()
            .filter(|account| crate::scheduler::select::lend_ended(account, now))
            .map(|account| account.id.0.clone())
            .collect();
        if resets.is_empty() && due.is_empty() {
            return;
        }
        let settled = match self.write_pool_config_or_apply(
            true,
            |config| {
                between();
                Ok(pool_admin::settle_loans(
                    config,
                    &resets,
                    &due,
                    epoch_secs(now),
                ))
            },
            // A due loan the file no longer holds: the live state is stale.
            |settled| !settled.stale.is_empty(),
        ) {
            Ok(settled) => settled,
            Err(PoolAdminError::Config(crate::config::ConfigError::NoConfigDir)) => {
                // Persistence is off for good: warn once per account, not
                // every tick. The account stays refused (`LendEnded`).
                let accounts: std::collections::BTreeSet<String> = due
                    .iter()
                    .cloned()
                    .chain(resets.iter().map(|(account, _)| account.clone()))
                    .collect();
                let fresh = self.loan_end_unwarned(&accounts);
                if !fresh.is_empty() {
                    tracing::warn!(
                        accounts = %fresh.join(","),
                        "pool loan end not written: config persistence is disabled; the subscription stays refused"
                    );
                }
                return;
            }
            Err(err) => {
                let error = match err {
                    PoolAdminError::Invalid(reason) => reason,
                    PoolAdminError::Config(err) => err.to_string(),
                };
                tracing::warn!(
                    %error,
                    due = %due.join(","),
                    "pool loan end not written; retrying on the next tick"
                );
                return;
            }
        };
        for (account, until) in &settled.resolved {
            tracing::info!(%account, until, "pool lend end resolved");
        }
        let fresh = self.loan_end_unwarned(&settled.missing.iter().cloned().collect());
        if !fresh.is_empty() {
            tracing::warn!(
                accounts = %fresh.join(","),
                "pool loan end not written: the config does not list the account; the subscription stays refused"
            );
        }
        if settled.ended.is_empty() {
            return;
        }
        let names = key_names(&self.keys.list());
        for (account, pool) in &settled.ended {
            tracing::info!(%account, %pool, "pool lend ended");
            let label = PoolId(pool.clone()).label(|id| names.get(id).map(String::as_str));
            self.hub.push_note(
                format!("loan ended: {account} left {label}; paused, back in global"),
                false,
                now,
            );
        }
    }

    /// The accounts of `accounts` not yet warned about by the loan tick, now
    /// marked warned; an account no longer in `accounts` is forgotten, so it
    /// is warned about again if it comes back.
    fn loan_end_unwarned(&self, accounts: &std::collections::BTreeSet<String>) -> Vec<String> {
        let mut warned = self
            .loan_end_warned
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        warned.retain(|account| accounts.contains(account));
        accounts
            .iter()
            .filter(|account| warned.insert((*account).clone()))
            .cloned()
            .collect()
    }

    /// Move `account` into `pool` (`shared`, `key:<live key id>` or a named
    /// pool), optionally until a time (`POST /llmux/pools/assign`). An
    /// `until: "reset"` resolves against the account's live 7d reading.
    pub fn assign_pool(
        &self,
        account: &str,
        pool: &str,
        until: Option<pool_admin::UntilRequest>,
    ) -> Result<pool_admin::Assigned, PoolAdminError> {
        self.assign_pool_checked(account, pool, until, &AccountGuard::default(), None)
    }

    fn assign_pool_checked(
        &self,
        account: &str,
        pool: &str,
        until: Option<pool_admin::UntilRequest>,
        guard: &AccountGuard,
        permit: Option<&managed::Permit>,
    ) -> Result<pool_admin::Assigned, PoolAdminError> {
        let now = SystemTime::now();
        let weekly_reset = self
            .pool
            .snapshot()
            .accounts
            .iter()
            .find(|a| a.id.0 == account)
            .and_then(|a| a.seven_day.as_ref())
            .map(|window| epoch_secs(window.resets_at));
        let assigned = self.mutate_pool_config(|c| {
            if let Some(permit) = permit {
                permit
                    .authorize(c, Some(account))
                    .map_err(PoolAdminError::Config)?;
            }
            guard
                .check(self, c, account)
                .map_err(PoolAdminError::Config)?;
            pool_admin::assign(c, account, pool, until, weekly_reset, epoch_secs(now))
        })?;
        let until = match (assigned.entry.until, &assigned.entry.until_source) {
            (Some(at), _) => at.to_string(),
            (None, Some(source)) => format!("{source} (pending)"),
            (None, None) => "-".to_string(),
        };
        tracing::info!(
            account = %assigned.account,
            pool = %assigned.entry.pool,
            %until,
            "pool assigned"
        );
        Ok(assigned)
    }

    /// Create a named pool or replace its mode (`POST /llmux/pools`); `None`
    /// follows the global mode. Returns whether the pool is new.
    pub fn upsert_pool(
        &self,
        name: &str,
        mode: Option<crate::config::SchedulerMode>,
    ) -> Result<bool, PoolAdminError> {
        self.upsert_pool_checked(name, mode, false)
    }

    fn upsert_pool_checked(
        &self,
        name: &str,
        mode: Option<crate::config::SchedulerMode>,
        create_only: bool,
    ) -> Result<bool, PoolAdminError> {
        let created = self.mutate_pool_config(|c| {
            // The same lock covers this fresh lookup, insertion and save.
            // Returning false without an edit also skips the live re-apply.
            if create_only && c.pools.contains_key(name) {
                pool_admin::validate_pool_name(name).map_err(PoolAdminError::Invalid)?;
                return Ok(false);
            }
            pool_admin::upsert_pool(c, name, mode)
        })?;
        if create_only && !created {
            return Ok(false);
        }
        tracing::info!(
            pool = %name,
            mode = mode.map_or("global", |m| m.label()),
            created,
            "pool saved"
        );
        Ok(created)
    }

    /// Set the mode of a named pool or a live key's own pool
    /// (`POST /llmux/pools/mode`); `None` follows the global mode. Returns
    /// the stored mode.
    pub fn set_pool_mode(
        &self,
        pool: &str,
        mode: Option<crate::config::SchedulerMode>,
    ) -> Result<Option<crate::config::SchedulerMode>, PoolAdminError> {
        let mode = self.mutate_pool_config(|c| pool_admin::set_pool_mode(c, pool, mode))?;
        tracing::info!(
            %pool,
            mode = mode.map_or("follows scheduler", |m| m.label()),
            "pool mode set"
        );
        Ok(mode)
    }

    /// Delete an unused named pool (`POST /llmux/pools/remove`).
    pub fn remove_pool(&self, name: &str) -> Result<(), PoolAdminError> {
        self.mutate_pool_config(|c| pool_admin::remove_pool(c, name))?;
        tracing::info!(pool = %name, "pool removed");
        Ok(())
    }

    /// Set `default_pools` (`POST /llmux/pools/default`). Returns the stored
    /// order.
    pub fn set_default_pools(&self, pools: &[String]) -> Result<Vec<String>, PoolAdminError> {
        let order = self.mutate_pool_config(|c| pool_admin::set_default_pools(c, pools))?;
        tracing::info!(pools = %order.join(","), "default pools set");
        Ok(order)
    }

    /// Set (`Some`) or clear (`None`) a live key's extra pools
    /// (`POST /llmux/keys/pools`). Returns what is stored.
    pub fn set_key_pools(
        &self,
        id: &str,
        pools: Option<&[String]>,
    ) -> Result<Option<Vec<String>>, PoolAdminError> {
        let order = self.mutate_pool_config(|c| pool_admin::set_key_pools(c, id, pools))?;
        tracing::info!(
            key = %id,
            pools = %order.as_ref().map_or_else(|| "(default)".to_string(), |o| o.join(",")),
            "key pools set"
        );
        Ok(order)
    }

    /// Upsert one dashboard event banner (config `events`) by `id`: an entry
    /// with the same `id` is replaced in place, a new `id` is appended.
    /// IDEMPOTENT — an identical payload persists the same list. Read-merge-write
    /// persistence, mirroring [`Self::set_scheduler_mode`]. After the persist
    /// succeeds, the live [`Self::event_banners`] holder is replaced with the
    /// merged list, so a running daemon serves the change in the very next
    /// dashboard document — in BOTH TUI backends — without a restart or re-read.
    /// Returns the persisted list (post read-merge-write) for the endpoint to
    /// echo. `NoConfigDir` when persistence is disabled (a no-op then).
    pub fn upsert_event(
        &self,
        banner: crate::config::EventBanner,
    ) -> Result<Vec<crate::config::EventBanner>, crate::config::ConfigError> {
        self.persist_events(
            |events| match events.iter_mut().find(|e| e.id == banner.id) {
                Some(existing) => *existing = banner.clone(),
                None => events.push(banner.clone()),
            },
        )
    }

    /// Remove the dashboard event banner with `id` (config `events`).
    /// IDEMPOTENT — removing an absent id persists the unchanged list. Same
    /// read-merge-write + live-holder update as [`Self::upsert_event`]; returns
    /// the persisted list for the endpoint to echo.
    pub fn remove_event(
        &self,
        id: &str,
    ) -> Result<Vec<crate::config::EventBanner>, crate::config::ConfigError> {
        self.persist_events(|events| events.retain(|e| e.id != id))
    }

    /// Shared read-merge-write for the event-banner list: apply `mutate` to
    /// `config.events`, persist, then mirror the merged list into the live
    /// holder only after the write succeeds (so a failed write never leaves the
    /// in-memory banners ahead of disk).
    fn persist_events(
        &self,
        mutate: impl Fn(&mut Vec<crate::config::EventBanner>),
    ) -> Result<Vec<crate::config::EventBanner>, crate::config::ConfigError> {
        let Some(path) = &self.config_path else {
            return Err(crate::config::ConfigError::NoConfigDir);
        };
        let _config_write = crate::config::write_lock();
        let merged = crate::config::update_path(path, |c| mutate(&mut c.events))?;
        *self
            .event_banners
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = merged.events.clone();
        tracing::info!(count = merged.events.len(), "event banners updated");
        Ok(merged.events)
    }

    pub fn remove_account(&self, name: &str) -> Result<bool, crate::config::ConfigError> {
        self.remove_account_checked(name, &AccountGuard::default(), None)
    }

    fn remove_account_checked(
        &self,
        name: &str,
        guard: &AccountGuard,
        permit: Option<&managed::Permit>,
    ) -> Result<bool, crate::config::ConfigError> {
        let Some(path) = &self.config_path else {
            return Err(crate::config::ConfigError::NoConfigDir);
        };
        let mut removed = false;
        let _config_write = crate::config::write_lock();
        let merged = crate::config::try_update_path(path, |c| {
            if let Some(permit) = permit {
                permit.authorize(c, Some(name))?;
            }
            guard.check(self, c, name)?;
            removed = c.remove_account(name);
            Ok(())
        })?;
        if removed {
            self.apply_roster(&merged);
            tracing::info!(account = %name, "account removed");
        }
        Ok(removed)
    }

    /// Inject (upsert) a fully-formed OAuth/Codex account: read-merge-write
    /// the config, then swap the merged roster into the live pool so the
    /// running daemon serves it with no restart. The SINGLE in-process
    /// implementation behind both the local TUI `n`-key path (login runs in
    /// the client, the resulting credential is injected in-process) and the
    /// `POST /llmux/inject-account` endpoint (attach mode: the client relays
    /// the credential it minted to the daemon). Dedup is by `account_uuid` /
    /// `account_id` then `name` (see [`Config::upsert_account`]), so a
    /// re-login updates the existing entry rather than duplicating it.
    ///
    /// The caller hands over an already-built [`AccountConfig`] carrying an
    /// `Oauth` or `Codex` credential; an `Apikey` credential is rejected (use
    /// [`Self::add_apikey_account`] for those). No token is ever logged.
    /// Returns `(resolved_name, outcome)`.
    pub fn inject_account(
        &self,
        account: AccountConfig,
    ) -> Result<(String, crate::config::Upsert), crate::config::ConfigError> {
        self.inject_account_checked(account, None, None)
    }

    fn inject_account_checked(
        &self,
        account: AccountConfig,
        web_login_name: Option<&str>,
        permit: Option<&managed::Permit>,
    ) -> Result<(String, crate::config::Upsert), crate::config::ConfigError> {
        if matches!(account.credential, AccountCredential::Apikey { .. }) {
            return Err(crate::config::ConfigError::Invalid(
                "inject_account accepts only oauth/codex credentials".into(),
            ));
        }
        let Some(path) = &self.config_path else {
            return Err(crate::config::ConfigError::NoConfigDir);
        };
        // Oauth/codex/grok credentials carry a stable `account_uuid`, so
        // `upsert_account` dedupes them however the caller named them. An
        // openrouter credential has NO such identity — its KEY is the identity
        // — so a caller-supplied name is the only thing standing between one
        // key and two scheduler accounts (double-counted quota), or between
        // two keys and one overwritten account. Derive it from the key here,
        // which also lets `run_login` hand over an empty name rather than
        // computing one from a snapshot it would then race.
        //
        // Derived INSIDE the read-merge-write closure, against the MERGED
        // state, exactly as the CLI does inside `config::update`. Deriving it
        // from a separate `load_path` first leaves a TOCTOU window in which
        // another writer claims the chosen name and this upsert replaces that
        // credential.
        let kind = account.credential.kind();
        let mut outcome = crate::config::Upsert::Added;
        let mut name = account.name.clone();
        let _config_write = crate::config::write_lock();
        let merged = crate::config::try_update_path(path, |c| {
            if web_login_name.is_some() || permit.is_some() {
                let provider = crate::proxy::login::LoginProvider::parse(kind)
                    .ok_or(crate::config::ConfigError::ProviderChanged)?;
                if !crate::auth::remote::compatible(provider, &self.config, c) {
                    return Err(crate::config::ConfigError::ProviderChanged);
                }
            }
            if let Some(permit) = permit {
                permit.authorize(c, None)?;
                if !managed::subscription(kind) {
                    return Err(crate::config::ConfigError::AccountConflict);
                }
            }
            let mut account = account.clone();
            if let AccountCredential::OpenRouter { api_key, label } = &account.credential {
                let (api_key, label) = (api_key.clone(), label.clone());
                account.name = crate::cli::login::openrouter_account_name(c, &label, &api_key);
            } else if let Some(preferred) = web_login_name {
                // The legacy CLI intentionally permits name-based replacement.
                // A browser login may replace only this provider's stable ID.
                // This must be checked under the same lock, on the very Config
                // passed to upsert_account, not on the helper's earlier read.
                if preferred.trim().is_empty()
                    || preferred.len() > 512
                    || preferred.chars().any(char::is_control)
                {
                    return Err(crate::config::ConfigError::Invalid(
                        "invalid login name".into(),
                    ));
                }
                account.name = preferred.to_string();
                if let Some(index) = c.find_account(&account) {
                    let prior = &c.accounts[index].credential;
                    if prior.kind() != kind
                        || prior.account_uuid().is_none()
                        || prior.account_uuid() != account.credential.account_uuid()
                    {
                        return Err(crate::config::ConfigError::AccountConflict);
                    }
                }
            }
            // Resolve the name from the MERGED roster, not from the request:
            // a uuid-matched re-login keeps the established name
            // (`docs/keys-history/relogin-trace.md` B6), so echoing the
            // caller's label would report an account that exists nowhere.
            let probe = account.clone();
            outcome = c.upsert_account(account);
            name = c
                .find_account(&probe)
                .map(|idx| c.accounts[idx].name.clone())
                .unwrap_or(probe.name);
            Ok(())
        })?;
        let previous = self.pool.fingerprint(&AccountId(name.clone()));
        self.apply_roster(&merged);
        let replaced = self.pool.fingerprint(&AccountId(name.clone())) != previous;
        if let Some(fingerprint) = self.pool.fingerprint(&AccountId(name.clone())) {
            self.hub
                .reset_poll_health(&name, fingerprint.generation, SystemTime::now());
        }
        self.hub
            .account_history
            .record(crate::account_history::AccountEvent::new(
                &name,
                "registration",
                "success",
                None,
                "credentials installed by login/import",
                if replaced {
                    "new login; fresh usage scheduled (global throttle applies)"
                } else {
                    "unchanged credentials; existing auth/usage state retained"
                },
                SystemTime::now(),
            ));
        // Names/kinds are not credentials; no token reaches a log line.
        tracing::info!(account = %name, kind, action = ?outcome, "account injected");
        Ok((name, outcome))
    }

    /// Swap a freshly-merged config's roster, pause set, ceilings and pool
    /// membership into the live pool and re-select every lane (a removed or
    /// moved `current` is cleared by `reload_accounts` / `apply_pools`; the
    /// re-eval picks a replacement). Shared tail of
    /// [`Self::add_apikey_account`] / [`Self::remove_account`], and the local
    /// TUI's `R` reload.
    pub(crate) fn apply_roster(&self, merged: &Config) {
        // Identity snapshot BEFORE the swap: a name whose credential changed —
        // or that disappears — must not leave its usage-control state behind
        // for whatever takes that name next
        // (`.prd/16-codex-usage-controls.md` §Account identity/generation safety).
        let before: Vec<(String, String)> = self
            .pool
            .snapshot()
            .accounts
            .iter()
            .filter_map(|a| {
                self.pool
                    .credential(&a.id)
                    .map(|c| (a.id.0.clone(), crate::scheduler::credential_identity(&c)))
            })
            .collect();
        self.pool.reload_accounts(&merged.accounts);
        self.invalidate_roster_changes(&before, merged);
        self.pool.apply_paused(&merged.paused_accounts);
        self.pool.apply_limits(&merged.account_limits);
        self.apply_pool_config(merged);
        self.evaluate_lanes(&self.select_params(), SystemTime::now());
    }

    /// Apply pool membership and modes from `config` to the live pool, then
    /// swap the live [`PoolRouting`] (`.prd/28` trace T2 3c). Callers
    /// re-evaluate the lanes afterwards ([`Self::evaluate_lanes`]).
    fn apply_pool_config(&self, config: &Config) {
        self.pool
            .apply_pools(&config.pools, &config.account_pools, &live_key_ids(config));
        self.pool_routing.swap(config);
    }

    /// The lanes of the live pool under the LIVE routing switch. The config
    /// tab applies `routing enabled` without a restart, so a boot-time copy
    /// would keep re-evaluating the lanes of the old mode.
    fn eval_lanes(&self) -> Vec<Lane> {
        eval_lanes(
            &self.pool,
            self.settings_live.routing_enabled.load(Ordering::Relaxed),
        )
    }

    /// Re-select every lane ([`Self::eval_lanes`]) for non-Fable requests.
    fn evaluate_lanes(&self, params: &SelectParams, now: SystemTime) {
        for lane in self.eval_lanes() {
            self.pool.evaluate_in(
                &lane,
                params,
                now,
                crate::scheduler::select::RequestScope::NonFable,
            );
        }
    }
}

/// Run the proxy until shutdown: bind `config.proxy.port`, spawn the usage
/// poller and the re-evaluation tick next to the listener, serve [`router`].
///
/// Binds all interfaces (teamclaude parity — the proxy api key with
/// loopback exemption exists precisely for non-local peers).
pub async fn run(
    config: Config,
    pool: AccountPool,
    log_dir: Option<PathBuf>,
    logs_rx: Option<tokio::sync::mpsc::Receiver<LogLine>>,
) -> Result<(), ProxyError> {
    let logger = match log_dir {
        Some(dir) => {
            let logger = RequestLogger::new(dir.clone())?;
            tracing::info!(dir = %dir.display(), "request logging enabled");
            Some(Arc::new(logger))
        }
        None => None,
    };
    let state = AppState::new(config, pool, logger, logs_rx)?;
    serve(state, None).await
}

/// [`run`] over a pre-built [`AppState`]: prime usage state, run the initial
/// selection, spawn the poller + evaluation tick, bind, and serve.
///
/// `ready` (when given) receives the actual bound address once listening —
/// the seam for `proxy.port = 0` callers (e2e tests) that need the
/// OS-assigned port.
pub async fn serve(
    state: AppState,
    ready: Option<tokio::sync::oneshot::Sender<SocketAddr>>,
) -> Result<(), ProxyError> {
    let params = state.select_params();

    // Arm activity persistence (req-persist A/C) — append target only, NO file
    // read. Done once here — the single production serve chokepoint — before
    // the fold task starts appending new finished requests. The returned cut
    // (the log's byte length right now, before any live append) bounds the
    // post-readiness hydration below so a request that finishes while history
    // is still loading is never double-counted. Resuming the cumulative stats
    // from the (possibly large) log is deliberately NOT done here: it moved to
    // a background task spawned after the listener is ready, so a big history
    // can no longer delay startup ("serve first, hydrate later").
    let hydrate_cut = state.hub.arm_persistence(state.activity_log_path.clone());
    if let Some(path) = state
        .activity_log_path
        .as_ref()
        .map(|p| p.with_file_name("account-history.json"))
    {
        if let Err(err) = state.hub.account_history.arm(path) {
            tracing::warn!(error = %err, "account history persistence unavailable");
        }
    }

    // Arm the durable keys-usage store (`docs/keys-history/spec.md` K). Its
    // location is derived from THIS state's `config_path` (never from the
    // environment), so a test/alternate config gets an isolated sibling
    // directory and can never open the user's real `usage.sqlite3`. An open
    // failure is loud (warning + activity note) and leaves the daemon serving
    // without durable metering — the panel then says so instead of rendering
    // zeros. Armed BEFORE the fold task starts so no live request is missed.
    let usage_db_path = crate::key_usage::db_path_for_config(state.config_path.as_deref());
    match usage_db_path.as_deref() {
        Some(path) => match crate::key_usage::KeyUsageStore::open(path) {
            Ok(store) => {
                tracing::info!(path = %path.display(), "keys usage store ready");
                state.hub.arm_usage_store(Some(store));
            }
            Err(err) => {
                tracing::warn!(path = %path.display(), error = %err, "keys usage store unavailable");
                state.hub.push_note(
                    format!("keys usage store unavailable ({err})"),
                    true,
                    SystemTime::now(),
                );
            }
        },
        None => tracing::debug!("no config path — keys usage store disabled"),
    }

    // Dashboard fold: the single consumer of the activity-event channel and
    // the tracing-bridge channel into the hub. Spawned once — the receivers
    // are taken out of `pending_events`/`pending_logs`. It traces each
    // activity event, so the log (`server.log`, the Logs screen) says when a
    // request ended and an account changed.
    let fold_events = state
        .pending_events
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    let fold_logs = state
        .pending_logs
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    let fold_task = fold_events
        .map(|events| tokio::spawn(dashboard::fold(state.hub.clone(), events, fold_logs)));

    // Background: active usage polling (FR3) + periodic re-evaluation tick.
    // One priming pass runs BEFORE the initial selection so the very first
    // pick already ranks by real window state (soonest 7d reset) instead of
    // falling back to cold-account id order.
    let mut poller = UsagePoller::new(
        state.pool.clone(),
        state.client.clone(),
        state.config.upstream.clone(),
        state.config.grok.upstream.clone(),
        state.config.scheduler,
    )
    // The quota read goes to the CONFIGURED Cloud Code base (an e2e mock,
    // staging) with the configured Antigravity identity — never the default
    // Google host while everything else is redirected.
    .with_gemini(
        state.config.gemini.upstream.clone(),
        state.config.gemini.user_agent.clone(),
    )
    // A gemini account imported without its project resolves it on a
    // scheduled poll — never in `prime` below, which holds readiness —
    // persisted to THIS state's config file, so usage shows up for an
    // operator who never sends a model request.
    .with_gemini_projects(state.client.clone(), state.config_path.clone())
    .with_events(state.events.clone())
    .with_hub(state.hub.clone());
    poller.prime(SystemTime::now()).await;

    // Initial selection so the first request doesn't pay for it. Evaluate
    // every lane that has a member: each backend group's `shared` lane plus
    // its pool lanes (with routing disabled the group is the legacy `None`).
    state.evaluate_lanes(&params, SystemTime::now());
    // Announce each group's initial selection (req1 symmetry): claude and codex
    // both surface in the activity log, not just the representative slot. The
    // `shared` lanes only: the feed's switch row describes the global current.
    for (_, current) in state.pool.snapshot().current_by_group() {
        state.emit(ActivityEvent::AccountSwitched {
            from: None,
            to: current.0.clone(),
            reason: Some("initial selection".into()),
        });
    }

    let poller_task = tokio::spawn(poller.run());

    // Background token refresh (A2): first tick immediately, then every
    // REFRESH_TICK. Lives next to the usage poller. Stopped COOPERATIVELY on
    // shutdown (never aborted) so a refresh that has already rotated the
    // provider-side token always reaches the pool CAS + config persist — see
    // `REFRESH_SETTLE_TIMEOUT`.
    let refresh_state = state.clone();
    let (refresh_stop, refresh_stop_rx) = tokio::sync::watch::channel(false);
    let refresh_task = tokio::spawn(run_until_stopped(
        REFRESH_TICK,
        refresh_stop_rx,
        move || {
            let state = refresh_state.clone();
            async move { background_refresh_pass(&state).await }
        },
    ));

    // Background: keep ALL cold accounts warm (issue #45, generalized). A cold
    // account with NO client traffic is never probed by the request path. The
    // oauth-only usage poller covers cold *oauth* accounts, but cold Codex
    // accounts have no other window source, so their 7d window would
    // stay empty forever (and show no usage in `status`/dashboard/llmux-islands).
    // When the idle probe is enabled AND a positive sweep cadence is configured,
    // fire the probe trigger for EVERY backend group on a timer (`None` = all
    // groups). `trigger_idle_probes` is fully self-gated (kill-switch +
    // has-no-window + per-account cooldown inside `probe_if_idle`), so an oauth
    // account the poller already warmed is skipped (it has a window), and the
    // per-account cooldown — not this cadence — bounds cost: at most one probe
    // per account per `per_account_cooldown_secs`. Mirrors the usage poller's
    // `tick` + `sleep` loop; aborted on shutdown.
    let sweep_task = (state.config.proxy.idle_probe.enabled
        && state.config.proxy.idle_probe.sweep_secs > 0)
        .then(|| {
            let sweep_state = state.clone();
            let sweep_period = Duration::from_secs(state.config.proxy.idle_probe.sweep_secs);
            tokio::spawn(async move {
                loop {
                    sweep_state.trigger_idle_probes(None);
                    tokio::time::sleep(sweep_period).await;
                }
            })
        });

    // Background: subscription plan per account (`.prd/25`) — first pass right
    // away (off the readiness path), then whenever one is due
    // ([`super::plans::next_pass`]). Display data only.
    let plan_state = state.clone();
    let plan_task = tokio::spawn(async move {
        loop {
            super::plans::refresh_plans(
                &plan_state.plans,
                &plan_state.pool,
                &plan_state.client,
                &plan_state.config.upstream,
            )
            .await;
            super::plans::next_pass(&plan_state.plans, &plan_state.pool).await;
        }
    });

    let tick_pool = state.pool.clone();
    let tick_events = state.events.clone();
    // The tick reads the LIVE params every round: live settings (thresholds,
    // scheduler mode, save mode) must reach the re-evaluation too, or a tick
    // with the boot-time view would switch back onto an account the request
    // path now refuses (e.g. one save mode holds).
    let tick_state = state.clone();
    let tick_task = tokio::spawn(async move {
        let mut interval = tokio::time::interval(EVALUATE_TICK);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            // Loan ends first (`.prd/28` trace T3): an ended loan leaves its
            // lane before the lanes below are re-evaluated.
            tick_state.settle_loans(SystemTime::now());
            let params = tick_state.select_params();
            for lane in tick_state.eval_lanes() {
                let non_fable = crate::scheduler::select::RequestScope::NonFable;
                let before = tick_pool.snapshot().current_in(&lane, non_fable).cloned();
                let decision = tick_pool.evaluate_in(&lane, &params, SystemTime::now(), non_fable);
                tracing::debug!(?lane, ?decision, "evaluation tick");
                if let crate::scheduler::select::Decision::Switch { to } = decision {
                    // The feed's switch row (and the dashboard's last switch)
                    // describes the global current, so only `shared` lanes
                    // emit it; a pool lane's move is logged.
                    if lane.pool.is_shared() {
                        if let Some(events) = &tick_events {
                            let _ = events.try_send(ActivityEvent::AccountSwitched {
                                from: before.map(|id| id.0),
                                to: to.0,
                                reason: Some("re-evaluation".into()),
                            });
                        }
                    } else {
                        tracing::info!(
                            pool = %lane.pool,
                            group = ?lane.group,
                            from = before.as_ref().map_or("(none)", |id| id.0.as_str()),
                            %to,
                            "pool lane re-evaluated"
                        );
                    }
                }
                // The Fable slot heals on the same cadence (issue #121):
                // `evaluate` above is NonFable-only, and before this the
                // `fable_current` slot was NEVER re-evaluated — a paused or
                // otherwise ineligible fable sticky current kept its pin
                // forever while the account-wide slot moved off within one
                // tick. Claude lanes only (fable models route there); moves
                // are logged, not event-emitted: the AccountSwitched feed
                // row describes the primary current.
                if lane.slot().group == crate::routing::BackendGroup::Claude {
                    let fable_decision = tick_pool.evaluate_in(
                        &lane,
                        &params,
                        SystemTime::now(),
                        crate::scheduler::select::RequestScope::Fable,
                    );
                    tracing::debug!(?lane, ?fable_decision, "fable evaluation tick");
                }
            }
        }
    });

    // Reload pending redemption receipts BEFORE the listener accepts
    // (`.prd/16-codex-usage-controls.md` §Crash boundary): after a restart the
    // operator must be able to SEE an unresolved redemption (and its request
    // id) on the read surfaces — discovering it by attempting another consume
    // is exactly the second spend the receipt exists to prevent. A corrupt or
    // unreadable file is logged, never fatal; the consume path re-checks it.
    //
    // Placed HERE, after the background tasks are spawned, deliberately: this
    // is file IO, and doing it earlier delayed the token-refresh task's
    // immediate first pass into the window where a request-time 401 refresh had
    // already installed a short-lived token (which made
    // `codex_401_refreshes_once_and_retries` flaky without changing any
    // production behavior).
    if let Err(err) = state.hydrate_pending().await {
        tracing::warn!(error = %err, "pending redemption receipts could not be reloaded");
    }

    let port = state.config.proxy.port;
    let listener = tokio::net::TcpListener::bind(("0.0.0.0", port))
        .await
        .map_err(|source| ProxyError::Bind { port, source })?;
    let local_addr = listener.local_addr().map_err(ProxyError::Io)?;
    state.bound_port.store(local_addr.port(), Ordering::Relaxed);
    #[cfg(unix)]
    let registration = if state
        .config
        .proxy
        .api_key
        .as_deref()
        .is_some_and(|k| !k.is_empty())
    {
        match registration::start(&state, local_addr.port()) {
            Ok(service) => Some(service),
            Err(err) => {
                tracing::debug!(kind=?err.kind(),"WebUI registration socket unavailable");
                None
            }
        }
    } else {
        None
    };
    if let Some(ready) = ready {
        let _ = ready.send(local_addr);
    }
    tracing::info!(
        port = local_addr.port(),
        upstream = %state.config.upstream,
        accounts = state.config.accounts.len(),
        "proxy listening (ANTHROPIC_BASE_URL=http://localhost:{})",
        local_addr.port()
    );

    // Post-readiness background hydration ("serve first, hydrate later"): the
    // listener is bound and `/llmux/status` + proxy traffic are already being
    // served. Resume persisted history on the blocking pool so file work
    // cannot delay startup.
    //
    // 1. Activity history (req-persist A/C): replay `activity.jsonl` up to the
    //    pre-bind cut into a fresh log, then merge it BEHIND live traffic
    //    (`DashboardHub::hydrate_persisted` — live rows stay in front, sums
    //    commute, no double-count past the cut). Dashboards fill in as it
    //    lands; a "history loaded" note marks completion.
    let hydrate_task = {
        let hub = state.hub.clone();
        let path = state.activity_log_path.clone();
        tokio::task::spawn_blocking(move || hub.hydrate_persisted(path.as_deref(), hydrate_cut))
    };
    // 1b. Legacy keys-usage import (keys-history K-4): replay the SAME
    //     pre-bind cut of `activity.jsonl` into the durable store, once. The
    //     import is transactional against a persisted byte offset and every
    //     row carries the identity it would have been written live under, so
    //     re-running it (restart) imports nothing and the live appends that
    //     raced this task are never double-counted. Blocking work, off the
    //     serving path; a failure is visible and never fatal.
    let usage_import_task = state.hub.usage_store().map(|store| {
        let path = state.activity_log_path.clone();
        let hub = state.hub.clone();
        tokio::task::spawn_blocking(move || {
            let Some(path) = path else { return };
            match store.import_activity_jsonl(&path, hydrate_cut) {
                Ok(outcome) if outcome.imported > 0 => {
                    tracing::info!(
                        imported = outcome.imported,
                        duplicates = outcome.duplicates,
                        skipped = outcome.skipped,
                        "keys usage history imported"
                    );
                    hub.push_note(
                        format!("keys usage: {} legacy requests imported", outcome.imported),
                        false,
                        SystemTime::now(),
                    );
                }
                // Read the log but stored nothing usable: silence here would
                // look identical to "there was no history", so say it out loud.
                Ok(outcome) if outcome.skipped > 0 => {
                    tracing::warn!(
                        skipped = outcome.skipped,
                        duplicates = outcome.duplicates,
                        bytes = outcome.bytes,
                        "keys usage history import stored nothing usable"
                    );
                    hub.push_note(
                        format!(
                            "keys usage: {} legacy lines unusable, none imported",
                            outcome.skipped
                        ),
                        true,
                        SystemTime::now(),
                    );
                }
                Ok(_) => {}
                Err(err) => {
                    tracing::warn!(error = %err, "keys usage history import failed");
                    hub.push_note(
                        format!("keys usage import failed ({err})"),
                        true,
                        SystemTime::now(),
                    );
                }
            }
        })
    });
    // 2. Raw-io store maintenance (raw-io v2): import the pre-upgrade
    //    `raw-io.jsonl` and any spool generations into the day partitions
    //    (resumable, reconciled, the source moved to `legacy/` — never
    //    deleted), then seal past days into verified long-window zstd
    //    archives. Repeats every `RAW_STORE_TICK`. There is no retention
    //    prune any more: llmux never deletes raw-io data.
    let raw_store_task = state.config.raw_io.enabled.then(|| {
        let path = state.raw_io_path.clone();
        let raw_io = state.config.raw_io;
        let hub = state.hub.clone();
        tokio::spawn(async move {
            let Some(path) = path else { return };
            if raw_io.retention_days != 0 {
                tracing::warn!(
                    retention_days = raw_io.retention_days,
                    "raw_io.retention_days is ignored: llmux never deletes raw-io; \
                     past days are archived after raw_io.hot_days"
                );
            }
            let store = crate::proxy::raw_store::store_for(&path);
            loop {
                let cycle_store = Arc::clone(&store);
                let report = tokio::task::spawn_blocking(move || {
                    raw_store_maintenance(&cycle_store, raw_io.hot_days, raw_io.legacy_import)
                })
                .await;
                if let Ok(notes) = report {
                    for (note, warn) in notes {
                        hub.push_note(note, warn, SystemTime::now());
                    }
                }
                if store.stop_requested() {
                    return;
                }
                tokio::time::sleep(RAW_STORE_TICK).await;
            }
        })
    });
    let raw_store_for_stop = state
        .raw_io_path
        .clone()
        .map(|p| crate::proxy::raw_store::store_for(&p));
    // 3. Keys-usage day backups: their OWN loop, so a raw-io seal backlog
    //    (hours: every eligible day is sealed in one cycle) never delays the
    //    statistics export, and it does not depend on raw-io capture (#225).
    //    Skipped while the legacy activity import is still backfilling.
    let usage_archive_stop = Arc::new(AtomicBool::new(false));
    let usage_archive_task = state
        .hub
        .usage_store()
        .zip(crate::key_usage::db_path_for_config(
            state.config_path.as_deref(),
        ))
        .map(|(usage_store, db)| {
            let hub = state.hub.clone();
            let stop = Arc::clone(&usage_archive_stop);
            tokio::spawn(async move {
                let last_day = Arc::new(Mutex::new(None::<String>));
                tokio::time::sleep(USAGE_ARCHIVE_FIRST_DELAY).await;
                loop {
                    // Checked once per tick on purpose: after a long startup
                    // import the export simply starts one tick later.
                    if !usage_store.health().importing {
                        let (db, stop, last_day) =
                            (db.clone(), Arc::clone(&stop), Arc::clone(&last_day));
                        let report = tokio::task::spawn_blocking(move || {
                            usage_archive_maintenance(Some(&db), &last_day, &|| {
                                stop.load(Ordering::Relaxed)
                            })
                        })
                        .await;
                        if let Ok(notes) = report {
                            for (note, warn) in notes {
                                hub.push_note(note, warn, SystemTime::now());
                            }
                        }
                    }
                    if stop.load(Ordering::Relaxed) {
                        return;
                    }
                    tokio::time::sleep(RAW_STORE_TICK).await;
                }
            })
        });

    // Stop these the moment shutdown is requested — NOT after the drain. A
    // draining daemon that keeps refreshing tokens fights its successor over
    // the same refresh-token family (see `SHUTDOWN_DRAIN_DEADLINE`).
    let background = Arc::new(BackgroundTasks {
        abortable: [
            Some(poller_task.abort_handle()),
            Some(tick_task.abort_handle()),
            Some(plan_task.abort_handle()),
            sweep_task
                .as_ref()
                .map(tokio::task::JoinHandle::abort_handle),
            fold_task
                .as_ref()
                .map(tokio::task::JoinHandle::abort_handle),
            raw_store_task
                .as_ref()
                .map(tokio::task::JoinHandle::abort_handle),
            usage_archive_task
                .as_ref()
                .map(tokio::task::JoinHandle::abort_handle),
        ]
        .into_iter()
        .flatten()
        .collect(),
        refresh_stop,
    });

    let shutdown = state.shutdown.clone();
    let refresher = Arc::clone(&state.refresher);
    let on_shutdown = Arc::clone(&background);
    let usage_archive_stop_tail = Arc::clone(&usage_archive_stop);
    // Fires once the graceful drain has begun — the drain deadline below is
    // measured from THIS moment, not from startup.
    let (drain_started_tx, drain_started_rx) = tokio::sync::oneshot::channel::<()>();
    let drain_deadline = shutdown_drain_deadline();
    let serve_fut = axum::serve(
        listener,
        router(state).into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        shutdown.notified().await;
        #[cfg(unix)]
        drop(registration);
        on_shutdown.stop_all();
        // A long legacy import/archive runs on the blocking pool, which the
        // runtime waits for at exit: ask it to stop at its next committed
        // batch (resumable) so a restart is not held hostage.
        if let Some(store) = raw_store_for_stop.as_ref() {
            store.request_stop();
        }
        usage_archive_stop.store(true, Ordering::Relaxed);
        tracing::info!(
            "shutdown: background loops stopping; draining in-flight connections (deadline {}s)",
            drain_deadline.as_secs()
        );
        let _ = drain_started_tx.send(());
    });
    // The drain watchdog. hyper waits for every in-flight connection to close
    // and a stuck client never closes; without this the process lives on
    // forever (shared host: 25 days) rotating its successor's refresh tokens. When
    // the deadline wins, the serve future is dropped here and the function
    // falls through to the SAME tail as a clean drain: refresh settle, then
    // return, so `main` returns and the runtime shuts down — which also waits
    // for any running blocking task (a config persist) to finish. No
    // `process::exit`, so nothing in that tail is skipped.
    let result = tokio::select! {
        result = serve_fut => result,
        _ = async {
            match drain_started_rx.await {
                Ok(()) => tokio::time::sleep(drain_deadline).await,
                // Sender dropped without firing: serve returned on its own
                // (bind error, etc.) — the other arm has already won.
                Err(_) => std::future::pending::<()>().await,
            }
        } => {
            tracing::warn!("shutdown drain deadline reached; exiting with connections still open");
            Ok(())
        }
    };
    // Repeat the stop unconditionally: on a shutdown request this is a no-op
    // (the graceful future already did it); when serve returned for any other
    // reason it is the only stop the loops get.
    background.stop_all();
    usage_archive_stop_tail.store(true, Ordering::Relaxed);
    // Let in-flight token refreshes settle (pool CAS + config persist) before
    // the process goes away. Requests began some of them, and the drain above
    // does not wait for those whose client is gone. Bounded so a hung token
    // endpoint cannot turn the exiting daemon into a new kind of zombie; past
    // the bound, abort and go.
    let mut refresh_task = refresh_task;
    let settled = async { tokio::join!(&mut refresh_task, refresher.settle()) };
    if tokio::time::timeout(REFRESH_SETTLE_TIMEOUT, settled)
        .await
        .is_err()
    {
        tracing::warn!(
            "shutdown: token refresh still in flight after {}s; exiting without it",
            REFRESH_SETTLE_TIMEOUT.as_secs()
        );
        refresh_task.abort();
        refresher.abort();
    }
    // Blocking-pool tasks cannot be interrupted once running; `abort` here only
    // cancels them if they have not started. The runtime waits for running
    // tasks on shutdown.
    hydrate_task.abort();
    if let Some(usage_import_task) = usage_import_task {
        usage_import_task.abort();
    }
    if let Some(raw_store_task) = raw_store_task {
        raw_store_task.abort();
    }
    result.map_err(ProxyError::Io)
}

/// Once per local day: export finished days of the keys-usage statistics to
/// verified `usage-archive/usage-DAY.jsonl.zst` files (same contract as the
/// raw-io day archives; the live `usage.sqlite3` is only read). Deferred
/// (another exporter holds the directory, or shutdown) = retried next cycle.
fn usage_archive_maintenance(
    usage_db: Option<&std::path::Path>,
    last_day: &Mutex<Option<String>>,
    stop: &dyn Fn() -> bool,
) -> Vec<(String, bool)> {
    let Some(db) = usage_db.filter(|p| p.exists()) else {
        return Vec::new();
    };
    let today = crate::proxy::raw_store::day_of(crate::proxy::raw_io::now_ms());
    {
        let last = last_day
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if last.as_deref() == Some(today.as_str()) {
            return Vec::new();
        }
    }
    match crate::proxy::usage_archive::export_usage_days(db, &today, stop) {
        Ok(written) => {
            *last_day
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(today);
            if written.is_empty() {
                Vec::new()
            } else {
                tracing::info!(days = written.len(), "keys usage days archived");
                vec![(
                    format!("usage stats: {} past days backed up", written.len()),
                    false,
                )]
            }
        }
        Err(crate::proxy::raw_store::StoreError::Busy(why)) => {
            tracing::debug!(%why, "keys usage day export deferred");
            Vec::new()
        }
        Err(err) => {
            tracing::warn!(error = %err, "keys usage day export failed — retried next cycle");
            vec![(format!("usage stats backup failed ({err})"), true)]
        }
    }
}

/// Delay before the first keys-usage day export after startup (lets the
/// legacy activity import start, and a rolling restart settle).
const USAGE_ARCHIVE_FIRST_DELAY: Duration = Duration::from_secs(60);

/// Interval between raw-io store maintenance cycles (import + archive).
const RAW_STORE_TICK: Duration = Duration::from_secs(600);

/// One raw-io maintenance cycle on the blocking pool: import pending legacy /
/// spool sources, then seal eligible past days. When free space drops below
/// twice the largest hot partition (floor 10 GiB) today is sealed too, so a
/// near-full disk keeps shrinking instead of failing writes. Returns
/// dashboard notes `(text, is_warning)`; never panics.
fn raw_store_maintenance(
    store: &crate::proxy::raw_store::RawStore,
    hot_days: u64,
    legacy_import: bool,
) -> Vec<(String, bool)> {
    use crate::proxy::raw_store::{free_bytes, DEFAULT_MIN_FREE_BYTES};
    let mut notes = Vec::new();
    match store.import_pending(DEFAULT_MIN_FREE_BYTES, legacy_import) {
        Ok(outcomes) => {
            for o in outcomes.iter().filter(|o| o.inserted > 0) {
                tracing::info!(source = %o.source, inserted = o.inserted, duplicates = o.duplicates, unparsed = o.unparsed, "raw-io import progress");
                notes.push((format!("raw-io: imported {} records", o.inserted), false));
            }
        }
        Err(err) => {
            tracing::warn!(error = %err, "raw-io import paused");
            notes.push((format!("raw-io import paused ({err})"), true));
        }
    }
    if store.stop_requested() {
        return notes;
    }
    let status = store.status();
    let largest = status.hot.iter().map(|p| p.bytes).max().unwrap_or(0);
    let floor = largest.saturating_mul(2).max(10 * 1024 * 1024 * 1024);
    let low_disk = status.free_bytes.is_some_and(|free| free < floor);
    if low_disk {
        tracing::warn!(free = ?status.free_bytes, floor, "raw-io: low disk — sealing today early");
        notes.push((
            "raw-io: low disk — sealing today's partition early".into(),
            true,
        ));
    }
    match store.archive_cycle(crate::proxy::raw_io::now_ms(), hot_days, low_disk) {
        Ok(done) => {
            for a in &done {
                notes.push((
                    format!(
                        "raw-io: archived {} ({} records, {} MB → {} MB)",
                        a.day,
                        a.rows,
                        a.plain_bytes / 1_000_000,
                        a.archive_bytes / 1_000_000
                    ),
                    false,
                ));
            }
        }
        Err(err) => {
            tracing::error!(error = %err, "raw-io archive failed — hot partition kept");
            notes.push((
                format!("raw-io archive failed ({err}) — data kept hot"),
                true,
            ));
        }
    }
    let _ = free_bytes;
    notes
}

/// The lanes to evaluate on each scheduler pass (`.prd/28-account-lending-
/// and-key-pools.md` rule 4: every `(group, pool)` lane keeps its own sticky
/// state): [`PoolSnapshot::lanes`] of the live pool. With routing DISABLED a
/// single `None` group — the legacy single-slot path, byte-for-byte the old
/// behavior; with routing ENABLED one group per backend group that has an
/// account. Per group its `shared` lane, then each other pool with a member.
pub fn eval_lanes(pool: &AccountPool, routing_enabled: bool) -> Vec<Lane> {
    pool.snapshot().lanes(routing_enabled)
}

/// One background-refresh pass (A2): refresh every HEALTHY oauth-style
/// account (anthropic oauth, codex, grok, gemini) whose access token expires
/// within `scheduler.refresh_ahead_secs` (gemini:
/// [`GEMINI_REFRESH_AHEAD_MS`]). Reuses the request-time path
/// ([`forward::refresh_credential`]). Auth-failed accounts are skipped — a
/// dead refresh token must not be retried every tick (re-login heals via
/// `update_credential`); after a transient failure the account waits its turn
/// out ([`super::refresh::RefreshRetries`]) and the next tick is another's.
pub async fn background_refresh_pass(state: &AppState) {
    let ahead_ms = state
        .config
        .scheduler
        .refresh_ahead_secs
        .saturating_mul(1000);
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0);
    // Refresh AT MOST ONE account per pass — the soonest-to-expire. Refreshing
    // every expiring token in one pass was a burst of token-endpoint calls
    // (worst on startup, when many tokens sit inside the 7h window at once),
    // which can trip the upstream's request-rate limit. One-per-pass spaces
    // them across REFRESH_TICK; tokens carry hours of headroom so the sweep has
    // plenty of time, and request-time forced refresh is the backstop.
    let mut candidate: Option<(
        AccountId,
        AccountCredential,
        crate::scheduler::AccountFingerprint,
        u64,
    )> = None;
    // Without the gemini OAuth client no gemini token can be refreshed: skip
    // those accounts, or an expired gemini token would stay the soonest
    // expiry and starve every other account's refresh, every pass.
    let gemini_refreshable = match state.gemini_oauth_client() {
        Ok(_) => true,
        Err(err) => {
            let has_gemini = state
                .pool
                .snapshot()
                .accounts
                .iter()
                .any(|a| a.credential_kind == "gemini");
            // Once per process: the client is resolved at startup, so the
            // answer cannot change before a restart — repeating it every pass
            // would only flood the log.
            static WARNED: AtomicBool = AtomicBool::new(false);
            if has_gemini && !WARNED.swap(true, Ordering::Relaxed) {
                tracing::warn!(error = %err, "gemini accounts skipped by the background refresh");
            }
            false
        }
    };
    for account in state.pool.snapshot().accounts {
        if !account.healthy {
            continue;
        }
        // Credential AND fingerprint in ONE capture: the refresh's writes are
        // gated on this, so a re-login landing mid-refresh is never overwritten
        // or benched (`docs/keys-history/relogin-trace.md` B5).
        let Some((credential, fingerprint)) = state.pool.credential_with_fingerprint(&account.id)
        else {
            continue;
        };
        let (expires_at_ms, account_ahead_ms) = match &credential {
            AccountCredential::Oauth { expires_at_ms, .. }
            | AccountCredential::Codex { expires_at_ms, .. }
            | AccountCredential::Grok { expires_at_ms, .. } => (*expires_at_ms, ahead_ms),
            // ~1h Google tokens: a short window of their own (see
            // `GEMINI_REFRESH_AHEAD_MS`), never wider than the configured one.
            AccountCredential::Gemini { .. } if !gemini_refreshable => continue,
            AccountCredential::Gemini { expires_at_ms, .. } => {
                (*expires_at_ms, ahead_ms.min(GEMINI_REFRESH_AHEAD_MS))
            }
            // Neither an anthropic API key nor an OpenRouter key expires.
            AccountCredential::Apikey { .. } | AccountCredential::OpenRouter { .. } => continue,
        };
        if expires_at_ms.saturating_sub(now_ms) >= account_ahead_ms {
            continue;
        }
        let retries = &state.refresh_retries;
        if retries.is_waiting(&account.id, &fingerprint, Instant::now()) {
            continue;
        }
        if candidate
            .as_ref()
            .is_none_or(|(_, _, _, soonest)| expires_at_ms < *soonest)
        {
            candidate = Some((account.id.clone(), credential, fingerprint, expires_at_ms));
        }
    }
    let Some((account_id, credential, fingerprint, _)) = candidate else {
        return;
    };
    match forward::refresh_credential(
        state,
        &account_id,
        &credential,
        &fingerprint,
        "background_refresh",
    )
    .await
    {
        forward::RefreshOutcome::Refreshed(fresh) => {
            if let Some(expires_at_ms) = forward::refreshable_expiry(&fresh) {
                let hours = expires_at_ms.saturating_sub(now_ms) as f64 / 3_600_000.0;
                tracing::info!(
                    account = %account_id,
                    "background token refresh: expires in {hours:.1}h"
                );
            }
        }
        forward::RefreshOutcome::Permanent {
            detail,
            status,
            cause,
        } => {
            // Only bench if the dead refresh token is STILL this account's
            // credential: a re-login that landed during the refresh has
            // already healed it (relogin-trace B1/B5).
            if state.record_auth_failure(
                &account_id,
                &fingerprint,
                Some(status),
                "background refresh permanently rejected",
                cause,
            ) {
                state.emit(ActivityEvent::Error {
                    context: Some("refresh".into()),
                    message: format!(
                        "{account_id}: refresh token dead ({detail}); re-login required"
                    ),
                });
            }
        }
        // The account was re-credentialed mid-refresh; nothing was written and
        // nothing is wrong — the next tick sees the new token's expiry.
        forward::RefreshOutcome::Superseded => {}
        forward::RefreshOutcome::Failed { .. } => {
            let retries = &state.refresh_retries;
            let wait = retries.failed(&account_id, &fingerprint, Instant::now());
            tracing::info!(
                account = %account_id,
                "background token refresh: next try in {} min",
                wait.as_secs() / 60
            );
        }
        // Unreachable for gemini (skipped above while unconfigured); a
        // configuration failure never benches either way.
        forward::RefreshOutcome::Misconfigured { .. } => {}
    }
}

/// Build the router: `GET /llmux/status`, `POST /llmux/shutdown`,
/// `POST /v1/oauth/token` (raw relay), fallback → [`forward_any`]. Every
/// route sits behind the proxy api-key check (loopback peers exempt).
pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/llmux/status", get(status))
        .route("/llmux/dashboard", get(dashboard_endpoint))
        .route("/llmux/logs", get(logs_endpoint))
        .route("/llmux/raw-io", get(raw_io_endpoint))
        .route("/llmux/raw-io/status", get(raw_io_status_endpoint))
        .route("/llmux/switch", post(switch_endpoint))
        .route("/llmux/codex", post(codex_config_endpoint))
        .route("/llmux/grok", post(grok_config_endpoint))
        .route(
            "/llmux/settings",
            get(settings_page_endpoint).post(settings_endpoint),
        )
        .route("/llmux/settings/set", post(settings_set_endpoint))
        .route("/llmux/add-account", post(add_account_endpoint))
        .route("/llmux/inject-account", post(inject_account_endpoint))
        .route("/llmux/remove-account", post(remove_account_endpoint))
        .route("/llmux/pause-account", post(pause_account_endpoint))
        .route("/llmux/keys", get(keys_list_endpoint))
        .route("/llmux/keys/usage", get(keys_usage_endpoint))
        .route("/llmux/keys/new", post(keys_new_endpoint))
        .route("/llmux/keys/role", post(managed::change_role))
        // The middleware handles this namespace. Never forward a miss to a provider.
        .route(
            "/llmux/islands/{*rest}",
            axum::routing::any(StatusCode::NOT_FOUND),
        )
        .route("/llmux/login/complete", post(StatusCode::NOT_FOUND))
        .route("/llmux/keys/suspend", post(keys_suspend_endpoint))
        .route("/llmux/keys/remove", post(keys_remove_endpoint))
        .route("/llmux/keys/rotate", post(keys_rotate_endpoint))
        .route("/llmux/account-limits", post(account_limits_endpoint))
        .route("/llmux/pools", post(pools_upsert_endpoint))
        .route("/llmux/pools/assign", post(pools_assign_endpoint))
        .route("/llmux/pools/mode", post(pools_mode_endpoint))
        .route("/llmux/pools/remove", post(pools_remove_endpoint))
        .route("/llmux/pools/default", post(pools_default_endpoint))
        .route("/llmux/keys/pools", post(keys_pools_endpoint))
        .route(KEY_HOLDER_VIEW_PATH, get(me_endpoint))
        // Under `/llmux/me/` nothing exists: 404 here, never upstream. The
        // catch-all needs a non-empty tail, so the bare slash is its own route.
        .route("/llmux/me/", axum::routing::any(me_unknown_endpoint))
        .route("/llmux/me/{*rest}", axum::routing::any(me_unknown_endpoint))
        .route("/llmux/reset-usage", post(reset_usage_endpoint))
        .route("/llmux/refresh-usage", post(refresh_usage_endpoint))
        .route("/llmux/reset-credits", get(reset_credits_endpoint))
        .route("/llmux/reset-credits/consume", post(consume_reset_endpoint))
        .route("/llmux/scheduler-mode", post(scheduler_mode_endpoint))
        .route("/llmux/save-mode", post(save_mode_endpoint))
        .route("/llmux/events", post(events_endpoint))
        .route("/llmux/login/start", post(login_start_endpoint))
        .route("/llmux/login/status", get(login_status_endpoint))
        .route("/llmux/login/cancel", post(login_cancel_endpoint))
        .route("/llmux/shutdown", post(shutdown))
        .route("/models", get(models_endpoint))
        .route("/v1/models", get(openai_models_endpoint))
        .route("/llmux/models", get(models_endpoint))
        .route("/v1/oauth/token", post(oauth_token_relay))
        // The Gemini API ingress (agy, #316): the model list is served
        // locally from the catalog, `:countTokens` is a local estimate, and
        // the generate methods enter the shared forward path. A doubled
        // `/v1beta` prefix is tolerated.
        .route(
            "/v1beta/models",
            get(genai_models_endpoint).fallback(genai_method_not_allowed),
        )
        .route(
            "/v1beta/v1beta/models",
            get(genai_models_endpoint).fallback(genai_method_not_allowed),
        )
        .route(
            "/v1beta/models/{*target}",
            get(genai_model_endpoint)
                .post(genai_post)
                .fallback(genai_method_not_allowed),
        )
        .route(
            "/v1beta/v1beta/models/{*target}",
            get(genai_model_endpoint)
                .post(genai_post)
                .fallback(genai_method_not_allowed),
        )
        // Root reachability ping, answered LOCALLY (Z 2026-07-15, startup-set
        // bug): Claude Code fires `HEAD /` against its base URL as a
        // connectivity check on session start. The fallback used to forward
        // it upstream with a leased credential, which burned a scheduler pick
        // just to render a `[claude] 404` activity row per new session. A
        // proxy answers reachability itself. GET/HEAD ONLY (axum serves HEAD
        // from the GET handler, body elided) — other methods on `/` get an
        // honest 405 rather than a fake 200 (review MUST-FIX 2).
        .route("/", get(root_ping))
        .fallback(forward_any)
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            client_auth,
        ))
        // Outermost, so the gate's own refusals are covered too.
        .layer(axum::middleware::from_fn(control_plane_never_cached))
        .with_state(state)
}

/// Every control-plane answer ([`is_control_plane`]: `/llmux/*` but the
/// model catalog) — the gate's refusals included — is private to the
/// credential that asked: never stored by a cache, and varying by the
/// credential headers. A shared cache keyed by URL could otherwise replay an
/// admin's `/llmux/status` to a caller that never passes [`client_auth`].
/// The data plane is untouched.
async fn control_plane_never_cached(req: axum::extract::Request, next: Next) -> Response {
    let control = is_control_plane(req.uri().path());
    let mut response = next.run(req).await;
    if control {
        let headers = response.headers_mut();
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        headers.insert(
            header::VARY,
            HeaderValue::from_static("x-api-key, authorization"),
        );
    }
    response
}

/// `HEAD|GET /` → 200 "llmux", answered locally (never forwarded, never
/// leased an account, never an activity row). Claude Code probes its base URL
/// with `HEAD /` on every session start; upstream Anthropic 404s that path,
/// so forwarding it only produced a misleading `[claude] 404` per session.
async fn root_ping() -> &'static str {
    "llmux"
}

/// Pure client-auth decision (FR1): when a proxy api key is configured,
/// non-loopback peers must present it as `x-api-key`; loopback peers are
/// exempt. An unknown peer address (no ConnectInfo) is NOT exempt.
/// Scope classification (multi-tenant #22): the control plane is every
/// `/llmux/*` surface except the model catalog alias — key management,
/// account mutation, shutdown, AND the dashboard/status reads (the dashboard
/// document contains every tenant's data). Everything else — the `/v1/*`
/// forwarding fallback, `/models`, the root ping — is the data plane.
/// `/llmux/me` is control plane too; the gate opens only its `GET` to a
/// non-admin key ([`is_key_holder_view`]).
pub fn is_control_plane(path: &str) -> bool {
    path == "/llmux" || (path.starts_with("/llmux/") && path != "/llmux/models")
}

/// The key holder's own view (`.prd/28` trace T4).
pub const KEY_HOLDER_VIEW_PATH: &str = "/llmux/me";

/// The one control-plane request a non-admin key may make: exactly
/// `GET /llmux/me`, which reads only the caller's own pools
/// ([`crate::proxy::key_view`]). Any other method or path under `/llmux/`
/// keeps the admin gate.
pub fn is_key_holder_view(method: &http::Method, path: &str) -> bool {
    method == http::Method::GET && path == KEY_HOLDER_VIEW_PATH
}

/// The 403 of `GET /llmux/me` without a client key: keyless loopback (and an
/// unknown key, which loopback treats as keyless) resolves to `local`, which
/// has no key to describe. Refusing it also keeps a browser page on the
/// keyless local port from reading the view (#247).
const KEY_HOLDER_VIEW_KEYLESS: &str =
    "GET /llmux/me describes a client key; send an issued key (x-api-key) — \
     a keyless or unknown-key request has none";

/// Whether `tenant` is the keyless loopback bucket ([`Tenant::local`]).
///
/// [`Tenant::local`]: crate::proxy::keys::Tenant::local
fn is_keyless(tenant: &crate::proxy::keys::Tenant) -> bool {
    tenant.id == "local"
}

fn auth_error(status: StatusCode, message: &str) -> Response {
    let body = serde_json::json!({
        "type": "error",
        "error": { "type": "authentication_error", "message": message },
    });
    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        body.to_string(),
    )
        .into_response()
}

/// Two-axis client auth (multi-tenant #22): the LIVE key registry resolves
/// the presented credential to a *tenant identity* (attribution axis), then
/// the route's scope decides whether that identity may pass (privilege axis).
///
/// - Identity: issued `lmk-` key → its tenant; legacy `proxy.api_key` →
///   `legacy` (admin); keyless loopback → `local` (data plane only). Keyless
///   remote is always denied — keyless is loopback-only.
/// - Privilege: control-plane routes (see [`is_control_plane`]) require an
///   ADMIN credential even from loopback — network position is not privilege
///   (an `ssh -L` peer looks loopback). Local CLI/TUI clients present the
///   config's own key automatically, so operator friction is zero. The one
///   exception is `GET /llmux/me` ([`is_key_holder_view`]): any live issued
///   key reads its own pools there; keyless `local` still gets 403.
///
/// The resolved [`Tenant`] rides the request as an extension; the forward
/// path records its `id` on the activity event, which is what makes
/// per-tenant metering land (P1 minimal attribution).
async fn client_auth(
    State(state): State<AppState>,
    mut req: axum::extract::Request,
    next: Next,
) -> Response {
    use crate::proxy::keys::Resolution;
    let peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(addr)| addr.ip());
    let loopback = peer.is_some_and(|ip| ip.is_loopback());
    let openai = super::ingress::accepts_bearer_client_key(req.uri().path());
    // The Gemini API ingress answers in the Google error envelope, its key
    // may also come as `x-goog-api-key`; every other path keeps its shapes.
    let google = super::ingress::origin(req.uri().path()) == crate::tui::Endpoint::Google;
    let refuse = |status: StatusCode, message: &str| {
        if google {
            super::ingress::error(crate::tui::Endpoint::Google, status, message)
        } else {
            auth_error(status, message)
        }
    };
    let presented = if openai {
        match openai_client_key(req.headers(), google) {
            Ok(key) => key,
            Err(detail) => {
                return super::ingress::error(
                    if google {
                        crate::tui::Endpoint::Google
                    } else {
                        crate::tui::Endpoint::OpenAi
                    },
                    StatusCode::UNAUTHORIZED,
                    detail,
                )
            }
        }
    } else {
        req.headers().get("x-api-key").and_then(|v| v.to_str().ok())
    };
    match state
        .keys
        .resolve(presented, loopback && (!openai || presented.is_none()))
    {
        Resolution::Allowed(tenant) => {
            let control = is_control_plane(req.uri().path());
            if tenant.retired_secret {
                let tally = state.keys.note_retired_use(&tenant.id, now_epoch_ms());
                if tally.requests == 1 {
                    tracing::warn!(
                        id = %tenant.id,
                        name = %tenant.name,
                        "a local client still presents this key's pre-rotation secret; \
                         give that client the new secret"
                    );
                }
                // A retired secret never reaches the control plane; say why
                // instead of the generic "admin credential required".
                if control {
                    return refuse(StatusCode::UNAUTHORIZED, RETIRED_KEY_MESSAGE);
                }
            }
            let native = req.uri().path().starts_with("/llmux/islands/");
            if native
                || (control && !tenant.admin && !is_key_holder_view(req.method(), req.uri().path()))
            {
                if let Some(permit) = managed::Permit::resolve(&state, &tenant, presented) {
                    return managed::handle(&state, permit, req).await;
                }
                return auth_error(
                    StatusCode::FORBIDDEN,
                    "admin credential required for llmux control endpoints",
                );
            }
            if control && !tenant.admin {
                // The one opening (`.prd/28` T4): a live issued key reads its
                // own view. Keyless `local` has no key to describe.
                if !is_key_holder_view(req.method(), req.uri().path()) {
                    return auth_error(
                        StatusCode::FORBIDDEN,
                        "admin credential required for llmux control endpoints",
                    );
                }
                if is_keyless(&tenant) {
                    return auth_error(StatusCode::FORBIDDEN, KEY_HOLDER_VIEW_KEYLESS);
                }
            }
            req.extensions_mut().insert(tenant);
            next.run(req).await
        }
        Resolution::Suspended => refuse(StatusCode::UNAUTHORIZED, "client key suspended"),
        Resolution::Revoked => refuse(StatusCode::UNAUTHORIZED, "client key revoked"),
        Resolution::Retired => refuse(StatusCode::UNAUTHORIZED, RETIRED_KEY_MESSAGE),
        Resolution::Denied => refuse(StatusCode::UNAUTHORIZED, "Invalid proxy API key"),
    }
}

/// The 401 a rotated-out client key gets wherever it is refused. Starts with
/// the generic message clients already match on.
const RETIRED_KEY_MESSAGE: &str =
    "Invalid proxy API key: this client key was rotated — use the new key";

/// Explicit malformed or conflicting credentials never become a keyless request.
/// `google` also reads `x-goog-api-key` (the Gemini API's key header); every
/// credential presented must name the same key.
fn openai_client_key(
    headers: &http::HeaderMap,
    google: bool,
) -> Result<Option<&str>, &'static str> {
    let api = headers
        .get("x-api-key")
        .map(|v| v.to_str().map_err(|_| "Invalid proxy API key"))
        .transpose()?;
    let goog = if google {
        headers
            .get("x-goog-api-key")
            .map(|v| v.to_str().map_err(|_| "Invalid proxy API key"))
            .transpose()?
    } else {
        None
    };
    if api.is_some() && goog.is_some() && api != goog {
        return Err("Conflicting proxy credentials");
    }
    let api = api.or(goog);
    let bearer = headers
        .get(http::header::AUTHORIZATION)
        .map(|v| {
            let value = v.to_str().map_err(|_| "Invalid authorization header")?;
            let (scheme, key) = value
                .split_once(' ')
                .ok_or("Expected Bearer authorization")?;
            if !scheme.eq_ignore_ascii_case("bearer")
                || key.is_empty()
                || key.chars().any(char::is_whitespace)
            {
                return Err("Expected Bearer authorization");
            }
            Ok(key)
        })
        .transpose()?;
    if api.is_some() && bearer.is_some() && api != bearer {
        return Err("Conflicting proxy credentials");
    }
    Ok(bearer.or(api))
}

/// The model agy starts on: `agy.default_model`, else the live codex pin
/// (`codex.default_model`, the model `run --codex` starts on).
fn agy_default_model(state: &AppState) -> String {
    state
        .config
        .agy
        .default_model
        .as_deref()
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| state.codex.model())
}

/// The Gemini API model list agy discovers (`GET /v1beta/models`), from the
/// catalog ([`super::genai::discovery`]).
fn genai_discovery(state: &AppState) -> Vec<serde_json::Value> {
    let rows = crate::catalog::catalog(
        &state.grok.model(),
        &state.codex.model(),
        state.openrouter.model(),
    );
    super::genai::discovery::models(&rows, &agy_default_model(state))
}

/// `GET /v1beta/models` — one `models.list` page (`pageSize`, `pageToken`).
async fn genai_models_endpoint(State(state): State<AppState>, uri: http::Uri) -> Response {
    let (size, token) = super::genai::discovery::page_params(uri.query());
    match super::genai::discovery::page(&genai_discovery(&state), size.as_deref(), token.as_deref())
    {
        Ok(page) => axum::Json(page).into_response(),
        Err((status, detail)) => super::genai::error(status, &detail),
    }
}

/// `GET /v1beta/models/{model}` — one entry of the list, or a Google 404.
async fn genai_model_endpoint(
    State(state): State<AppState>,
    axum::extract::Path(target): axum::extract::Path<String>,
) -> Response {
    let name = format!(
        "models/{}",
        target.strip_prefix("models/").unwrap_or(&target)
    );
    match genai_discovery(&state)
        .into_iter()
        .find(|model| model["name"] == name.as_str())
    {
        Some(model) => axum::Json(model).into_response(),
        None => super::genai::error(StatusCode::NOT_FOUND, &format!("{name} is not served")),
    }
}

/// Any other method on a Gemini API route: a Google-shaped 405.
async fn genai_method_not_allowed(method: http::Method, uri: http::Uri) -> Response {
    super::genai::error(
        StatusCode::METHOD_NOT_ALLOWED,
        &format!("{method} is not served at {}", uri.path()),
    )
}

/// `POST /v1beta/models/{model}:{method}` — `countTokens` answered locally
/// (no account, no upstream), the generate methods forwarded.
async fn genai_post(State(state): State<AppState>, req: axum::extract::Request) -> Response {
    let counts = matches!(
        super::genai::parse_target(req.uri().path()),
        Ok((_, super::genai::Method::CountTokens))
    );
    if !counts {
        return forward::forward(&state, req).await;
    }
    match axum::body::to_bytes(req.into_body(), state.config.proxy.max_request_bytes).await {
        Ok(body) => super::genai::count_tokens(&body),
        Err(_) => super::genai::error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "request body could not be read within the size limit",
        ),
    }
}

async fn openai_models_endpoint(State(state): State<AppState>) -> Response {
    let rows = crate::catalog::catalog(
        &state.grok.model(),
        &state.codex.model(),
        state.openrouter.model(),
    );
    axum::Json(serde_json::json!({"object":"list","data": rows.iter().map(|row| serde_json::json!({"id":row.id,"object":"model","created":0,"owned_by":row.group,"input_modalities":row.input_modalities})).collect::<Vec<_>>()})).into_response()
}

/// Domain errors of the client-key admin surface (multi-tenant #22), mapped
/// to HTTP statuses in the `/llmux/keys/*` handlers.
#[derive(Debug)]
pub enum KeyAdminError {
    Config(crate::config::ConfigError),
    /// No non-revoked key with the given id.
    NotFound,
    /// A non-revoked key already carries this name (names must resolve
    /// unambiguously in the CLI).
    NameTaken(String),
    NameRequired,
    /// The mutation would leave ZERO active admin credentials — refused so a
    /// remote admin can't lock everyone out (recovery would then require the
    /// server-local CLI config path).
    LastAdmin,
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

fn key_admin_error_response(err: KeyAdminError) -> Response {
    match err {
        KeyAdminError::NotFound => relay_error(StatusCode::NOT_FOUND, "client key not found"),
        KeyAdminError::NameTaken(name) => relay_error(
            StatusCode::CONFLICT,
            &format!("a client key named {name:?} already exists"),
        ),
        KeyAdminError::NameRequired => relay_error(StatusCode::BAD_REQUEST, "name is required"),
        KeyAdminError::LastAdmin => relay_error(
            StatusCode::CONFLICT,
            "refusing to disable the last active admin credential",
        ),
        KeyAdminError::Config(crate::config::ConfigError::NoConfigDir) => relay_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "config persistence disabled; cannot mutate client keys",
        ),
        KeyAdminError::Config(err) => relay_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("failed to persist client keys: {err}"),
        ),
    }
}

/// Serializable metadata view of one client key — NEVER includes the secret
/// or its digest (the digest is not secret-reversible but has no client use;
/// the response surface stays secret-free by construction).
fn client_key_json(key: &crate::config::ClientKey) -> serde_json::Value {
    serde_json::json!({
        "id": key.id,
        "name": key.name,
        "email": key.email,
        "kind": key.role(),
        "key_prefix": key.key_prefix,
        "suspended": key.suspended,
        "created_at_ms": key.created_at_ms,
        "revoked_at_ms": key.revoked_at_ms,
    })
}

#[derive(serde::Deserialize)]
struct KeyNewRequest {
    name: String,
    #[serde(default)]
    email: Option<String>,
    /// "default", "account_manager" or "admin".
    #[serde(default)]
    kind: Option<String>,
}

/// `POST /llmux/keys/new` — issue a downstream client key (admin only, like
/// every `/llmux/*` route). The plaintext secret appears in THIS response and
/// nowhere else, ever.
async fn keys_new_endpoint(
    State(state): State<AppState>,
    body: axum::extract::Json<KeyNewRequest>,
) -> Response {
    let kind = match body.kind.as_deref() {
        None | Some("default" | "account_manager") => crate::config::ClientKeyKind::Default,
        Some("admin") => crate::config::ClientKeyKind::Admin,
        Some(other) => {
            return relay_error(
                StatusCode::BAD_REQUEST,
                &format!("unknown key kind {other:?} (expected \"default\", \"account_manager\" or \"admin\")"),
            )
        }
    };
    match state.issue_scoped_client_key(
        &body.name,
        body.email.clone(),
        kind,
        body.kind.as_deref() == Some("account_manager"),
    ) {
        Ok((row, secret)) => {
            let mut json = client_key_json(&row);
            // Shown once: the caller must store it now (only the digest is kept).
            json["key"] = serde_json::Value::String(secret);
            json["ok"] = serde_json::Value::Bool(true);
            (
                StatusCode::OK,
                [(header::CONTENT_TYPE, "application/json")],
                json.to_string(),
            )
                .into_response()
        }
        Err(err) => key_admin_error_response(err),
    }
}

/// `GET /llmux/keys` — list issued keys (metadata only; secrets are neither
/// stored nor returned). Usage summaries join in P2 via the dashboard doc.
async fn keys_list_endpoint(State(state): State<AppState>) -> Response {
    let routing = state.pool_routing.get();
    let keys: Vec<serde_json::Value> = state
        .keys
        .list()
        .iter()
        .map(|key| {
            let mut json = client_key_json(key);
            if let Some(used) = state.keys.retired_use(&key.id) {
                json["retired_secret"] = serde_json::json!(used);
            }
            // The key's extra pools in walk order (`.prd/28`), from the live
            // routing; `null` = no order of its own, it follows
            // `default_pools` (an empty list means no extra pools).
            json["pools"] = routing
                .key_pools
                .get(&key.id)
                .map_or(serde_json::Value::Null, |order| {
                    serde_json::json!(order.iter().map(|p| p.0.as_str()).collect::<Vec<_>>())
                });
            json
        })
        .collect();
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::json!({ "keys": keys, "account_management": true,"guarded_writes":true })
            .to_string(),
    )
        .into_response()
}

/// Query parameters of `GET /llmux/keys/usage` (keys-history K-1/K-2).
/// Encoding: `?window=<all|1h|24h|7d|14d|30d|90d>&models=<a,b,c>` — the model
/// list is ONE comma-separated parameter (documented in
/// `docs/operational-reference.md`), absent or empty meaning "every model".
#[derive(Debug, Default, serde::Deserialize)]
struct KeysUsageParams {
    #[serde(default)]
    window: Option<String>,
    #[serde(default)]
    models: Option<String>,
}

/// `GET /llmux/keys/usage` — the durable, windowed, model-filtered per-tenant
/// usage behind the `K` panel (admin-gated with the rest of `/llmux/*`).
///
/// The query runs on the blocking pool against a bounded indexed aggregate —
/// never on the event loop, never a full-history scan — and the answer is
/// named + priced here (an attach client has neither the key registry nor the
/// pricing overrides). An unknown window is a 400; a missing store is a 503
/// and a failed query a 500, because a filtered view must never be able to
/// masquerade as a valid empty one.
async fn keys_usage_endpoint(
    State(state): State<AppState>,
    axum::extract::Query(params): axum::extract::Query<KeysUsageParams>,
) -> Response {
    let raw_window = params.window.as_deref().unwrap_or("all");
    let Some(window) = crate::key_usage::UsageWindow::parse(raw_window) else {
        return relay_error(
            StatusCode::BAD_REQUEST,
            &format!(
                "unknown window {raw_window:?}; expected one of {}",
                crate::key_usage::UsageWindow::ALL
                    .iter()
                    .map(|w| w.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        );
    };
    let models: Vec<String> = params
        .models
        .as_deref()
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .map(str::to_string)
        .collect();
    let Some(store) = state.hub.usage_store() else {
        return relay_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "durable keys usage is unavailable on this daemon (no config path or the store failed to open)",
        );
    };
    let now_ms = now_epoch_ms();
    let query = crate::key_usage::UsageQuery::new(window, now_ms).with_models(models);
    let health = store.health();
    let report = {
        let store = store.clone();
        let query = query.clone();
        tokio::task::spawn_blocking(move || store.query(&query)).await
    };
    let report = match report {
        Ok(Ok(report)) => report,
        Ok(Err(err)) => {
            tracing::warn!(error = %err, "keys usage query failed");
            return relay_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("keys usage query failed: {err}"),
            );
        }
        Err(err) => {
            return relay_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("keys usage query task failed: {err}"),
            )
        }
    };
    let doc = crate::key_usage::usage_doc(
        report,
        &crate::dashboard::key_row_docs(&state),
        &state.config.pricing,
        health,
        now_ms,
    );
    match serde_json::to_string(&doc) {
        Ok(body) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/json")],
            body,
        )
            .into_response(),
        Err(err) => relay_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("keys usage serialization failed: {err}"),
        ),
    }
}

#[derive(serde::Deserialize)]
struct KeySuspendRequest {
    id: String,
    /// `true` to suspend, `false` to resume.
    suspended: bool,
}

/// `POST /llmux/keys/suspend` — suspend/resume by id, effective on the very
/// next request (live registry, no restart).
async fn keys_suspend_endpoint(
    State(state): State<AppState>,
    body: axum::extract::Json<KeySuspendRequest>,
) -> Response {
    match state.set_client_key_suspended(&body.id, body.suspended) {
        Ok(row) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/json")],
            serde_json::json!({ "ok": true, "key": client_key_json(&row) }).to_string(),
        )
            .into_response(),
        Err(err) => key_admin_error_response(err),
    }
}

#[derive(serde::Deserialize)]
struct KeyIdRequest {
    id: String,
}

/// `POST /llmux/keys/remove` — soft-revoke by id: authentication stops now,
/// attribution metadata is preserved forever.
async fn keys_remove_endpoint(
    State(state): State<AppState>,
    body: axum::extract::Json<KeyIdRequest>,
) -> Response {
    match state.revoke_client_key(&body.id) {
        Ok(row) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/json")],
            serde_json::json!({ "ok": true, "key": client_key_json(&row) }).to_string(),
        )
            .into_response(),
        Err(err) => key_admin_error_response(err),
    }
}

/// `POST /llmux/keys/rotate` — new secret, same attribution id. The new
/// plaintext appears in this response only.
async fn keys_rotate_endpoint(
    State(state): State<AppState>,
    body: axum::extract::Json<KeyIdRequest>,
) -> Response {
    match state.rotate_client_key(&body.id) {
        Ok((row, secret)) => {
            let mut json = serde_json::json!({ "ok": true, "key": client_key_json(&row) });
            json["key"]["key"] = serde_json::Value::String(secret);
            (
                StatusCode::OK,
                [(header::CONTENT_TYPE, "application/json")],
                json.to_string(),
            )
                .into_response()
        }
        Err(err) => key_admin_error_response(err),
    }
}

pub(crate) fn epoch_secs(at: SystemTime) -> u64 {
    at.duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// One model-scoped window (`limits[]` `weekly_scoped`, e.g. "Fable") as a
/// `/llmux/status` JSON object. Utilization uses `effective_utilization` — the
/// same expiry-collapsing convention this endpoint applies to `seven_day`
/// (an already-reset window reads 0). `scope_label` is included
/// only for the generic `scoped_limits` list; `fable_weekly` surfaces the same
/// fields without it (`with_label = false`).
fn scoped_window_json(
    scoped: &crate::scheduler::window::ScopedQuotaWindow,
    now: SystemTime,
    with_label: bool,
) -> serde_json::Value {
    let mut obj = serde_json::Map::new();
    if with_label {
        obj.insert("scope_label".into(), serde_json::json!(scoped.scope_label));
    }
    obj.insert(
        "utilization".into(),
        serde_json::json!(scoped.window.effective_utilization(now)),
    );
    obj.insert(
        "resets_at".into(),
        serde_json::json!(epoch_secs(scoped.window.resets_at)),
    );
    obj.insert(
        "resets_in_secs".into(),
        serde_json::json!(scoped
            .window
            .resets_at
            .duration_since(now)
            .map(|d| d.as_secs())
            .unwrap_or(0)),
    );
    obj.insert(
        "severity".into(),
        serde_json::json!(scoped.severity.label()),
    );
    obj.insert("is_active".into(), serde_json::json!(scoped.is_active));
    serde_json::Value::Object(obj)
}

/// Server-process facts for `/llmux/status` that are not pool state.
#[derive(Debug, Clone, Default)]
pub struct ServerMeta {
    pub pid: u32,
    pub uptime_secs: u64,
    pub port: u16,
    /// Live `email_anonymous` display setting (see [`AppState::email_anonymous`]).
    pub email_anonymous: bool,
    /// Daemon-owned usage-control metadata by account name
    /// (`.prd/16-codex-usage-controls.md`): reset counters, last successful
    /// refresh, sanitized last error, pending redemption id. Additive and
    /// per-account OPTIONAL — an absent entry means "never observed", never
    /// zero. Not `Copy` because of this map; every caller passes `&ServerMeta`.
    pub usage_controls: HashMap<String, crate::proxy::usage_controls::UsageControlDoc>,
    /// Daemon-learned subscription plan by account name (`.prd/25`). Additive
    /// and per-account OPTIONAL — absent = not (yet) known.
    pub plans: HashMap<String, crate::proxy::plans::AccountPlan>,
    /// Config `routing.enabled`: which lanes the selector runs, so each
    /// pool's block of the `accounts` order is the lane it selects in
    /// ([`crate::scheduler::select::accounts_order`]).
    pub routing_enabled: bool,
    /// Client key names by key id, from the live registry — the `pool_label`
    /// of a key's dedicated pool ([`PoolId::label`]).
    pub key_names: HashMap<String, String>,
}

/// Client key names by key id (revoked keys included: a name is still the
/// best label while a lane winds down) — [`ServerMeta::key_names`].
pub fn key_names(keys: &[crate::config::ClientKey]) -> HashMap<String, String> {
    keys.iter()
        .map(|key| (key.id.clone(), key.name.clone()))
        .collect()
}

/// The `auth_failure` object of one status-document account: the classified
/// cause, its plain-words explanation and the fix for this credential kind.
/// `None` while healthy, and for an unclassified failure (an older code path):
/// a guessed cause would send the operator to the wrong fix.
pub fn auth_failure_json(account: &crate::scheduler::AccountSnapshot) -> serde_json::Value {
    match account.auth_failure.filter(|_| !account.healthy) {
        Some(failure) => serde_json::json!({
            "cause": failure.cause,
            "label": failure.cause.label(),
            "why": failure.cause.why(),
            "fix": failure.cause.fix(account.credential_kind),
            "needs_relogin": failure.cause.needs_relogin(),
            "since_ms": failure.at_ms,
        }),
        None => serde_json::Value::Null,
    }
}

/// Serializable `/llmux/status` document — pure function of a pool
/// snapshot + totals + select params + server meta so the shape is
/// unit-testable without a socket. Fields are additive only (the CLI parses
/// this across versions). The `accounts` array is emitted in the
/// scheduler's selection order (B1: current → eligible by rank →
/// ineligible) over the `shared` members, then one block per other pool's
/// lane (`.prd/28` scenario 8, [`crate::scheduler::select::accounts_order`];
/// without pools exactly the B1 order) with a 1-based `order` field and, for
/// ineligible accounts, a `blocked` reason string.
pub fn status_json(
    snapshot: &PoolSnapshot,
    totals: &UsageTotals,
    params: &SelectParams,
    now: SystemTime,
    meta: &ServerMeta,
) -> serde_json::Value {
    let window = |w: &Option<crate::scheduler::window::QuotaWindow>| match w {
        Some(w) => serde_json::json!({
            "utilization": w.effective_utilization(now),
            "resets_at": epoch_secs(w.resets_at),
            "resets_in_secs": w.resets_at
                .duration_since(now)
                .map(|d| d.as_secs())
                .unwrap_or(0),
        }),
        None => serde_json::Value::Null,
    };
    let headers_only = crate::scheduler::select::headers_only_mode(snapshot, params, None, now);
    let accounts: Vec<serde_json::Value> =
        crate::scheduler::select::accounts_order(snapshot, params, meta.routing_enabled, now)
            .into_iter()
            .enumerate()
            .map(|(order, idx)| {
                let account = &snapshot.accounts[idx];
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
                let blocked =
                    crate::scheduler::select::eligibility(account, params, now, headers_only).map(
                        |reason| {
                            crate::scheduler::select::blocking_reason(account, reason, params, now)
                        },
                    );
                let lifetime = totals.get(&account.id);
                let plan = meta.plans.get(&account.id.0);
                serde_json::json!({
                    "name": account.id.0,
                    "type": account.credential_kind,
                    // Backend group ("claude" / "codex") — the dashboard's
                    // group column; also the key space of `current_by_group`.
                    // Additive: absent in docs written before this existed.
                    "group": account.group.as_str(),
                    // The pool this subscription serves (`.prd/28`, additive):
                    // `shared`, `key:<id>` or a named pool; its label (`global`,
                    // the key's name, the pool's name) and the loan's end time
                    // (epoch seconds, null without one).
                    "pool": account.pool.0,
                    "pool_label": account
                        .pool
                        .label(|id| meta.key_names.get(id).map(String::as_str)),
                    "pool_until": account.lend_until.map(epoch_secs),
                    "status": status,
                    "order": order + 1,
                    "blocked": blocked,
                    "auth_failure_status": account.auth_failure_status,
                    // Why the account is benched and the operator's next step
                    // (additive; null while healthy or when the cause is
                    // unknown). `blocked` keeps the short label.
                    "auth_failure": auth_failure_json(account),
                    "seven_day": window(&account.seven_day),
                    // Model-scoped weekly windows (additive; null / empty when
                    // none seen). `fable_weekly` is the "Fable" entry surfaced
                    // for convenient reads; `scoped_limits` is the full generic
                    // list so future scoped models appear without a schema change.
                    "fable_weekly": account
                        .fable_weekly()
                        .map(|s| scoped_window_json(s, now, false)),
                    "scoped_limits": account
                        .scoped_limits
                        .iter()
                        .map(|s| scoped_window_json(s, now, true))
                        .collect::<Vec<_>>(),
                    // Daemon-owned usage-control metadata (additive; null when
                    // this account has never been refreshed / has no controls).
                    "usage_control": meta.usage_controls.get(&account.id.0),
                    // Subscription plan (`.prd/25`, additive; null when not
                    // known): a short label plus the upstream value verbatim —
                    // Claude `rate_limit_tier`, Codex `plan_type`.
                    "plan": plan.and_then(|p| p.label.clone()),
                    "rate_limit_tier": plan.and_then(|p| p.rate_limit_tier.clone()),
                    "plan_type": plan.and_then(|p| p.plan_type.clone()),
                    // Personal subscription or team seat (`.prd/25` amendment
                    // 2026-11-16, additive; null when not known), plus the
                    // Claude organization data it is read from.
                    "account_type": plan.and_then(|p| p.account_type).map(|t| t.as_str()),
                    "organization_type": plan.and_then(|p| p.organization_type.clone()),
                    "plan_name": plan.and_then(|p| p.plan_name.clone()),
                    "seat_tier": plan.and_then(|p| p.seat_tier.clone()),
                    "cooldown_until": account.cooldown_until.filter(|_| cooling).map(epoch_secs),
                    "in_flight": account.in_flight,
                    // Token health (additive): expiry + last refresh, epoch
                    // ms; null for apikey accounts / unknown expiry / never
                    // refreshed.
                    "token_expires_at_ms": account.token_expires_at_ms,
                    // When the login itself ends (additive; null until the
                    // token endpoint has said, Claude OAuth only).
                    "login_expires_at_ms": account.login_expires_at_ms,
                    "last_refresh_ms": account.last_refresh_ms,
                    "totals": {
                        "requests": lifetime.requests,
                        "input_tokens": lifetime.input_tokens,
                        "output_tokens": lifetime.output_tokens,
                    },
                })
            })
            .collect();
    // Additive: `current` stays a representative scalar (claude slot if
    // present, else codex) for back-compat with older CLI parsers; the new
    // `current_by_group` object exposes the per-group sticky slots.
    let current_by_group: serde_json::Map<String, serde_json::Value> = snapshot
        .current_by_group()
        .map(|(group, id)| (group.as_str().to_string(), serde_json::json!(id.0)))
        .collect();
    // Every lane's current (`.prd/28`, additive), `shared` lanes included:
    // `"claude/key:k-1a2b3c4d": "<account>"`.
    let current_by_lane: serde_json::Map<String, serde_json::Value> = snapshot
        .current_by_lane()
        .map(|(lane, id)| (lane, serde_json::json!(id.0)))
        .collect();
    serde_json::json!({
        "version": crate::build_info::version_string(),
        "pid": meta.pid,
        "uptime_secs": meta.uptime_secs,
        "port": meta.port,
        // Live display setting (additive). Account names above stay REAL —
        // masking is a per-display-surface concern (the TUI render layer,
        // islands' pixelization); masking the API data would break clients'
        // OFF state.
        "email_anonymous": meta.email_anonymous,
        "current": snapshot.representative_current().map(|c| c.0.clone()),
        "current_by_group": current_by_group,
        "current_by_lane": current_by_lane,
        // Save mode (additive): the cutoff, whether it is ahead, how many
        // accounts it holds — each held account's `blocked` reads "saved …".
        "save_mode": save_mode_json(snapshot, params, now),
        "accounts": accounts,
    })
}

/// The `pools` array of `/llmux/status` (`.prd/28` trace T2 6, additive):
/// `shared` first, then every named pool (members or not), then each key's
/// dedicated pool that has a member. `mode` is the pool's own mode, `null`
/// when it follows the global one; `members` are account names in roster
/// order, from the live membership. The same list as the dashboard document's
/// `pools` ([`dashboard::pool_docs`]).
pub fn pools_json(snapshot: &PoolSnapshot, routing: &PoolRouting) -> serde_json::Value {
    serde_json::to_value(dashboard::pool_docs(snapshot, &routing.named))
        .unwrap_or(serde_json::Value::Null)
}

/// `GET /llmux/status` — JSON scheduler/account state (pool snapshot,
/// current account, cooldowns, build info, pid/uptime/port).
async fn status(State(state): State<AppState>) -> Response {
    let meta = ServerMeta {
        pid: std::process::id(),
        uptime_secs: state.started.elapsed().as_secs(),
        port: state.bound_port.load(Ordering::Relaxed),
        email_anonymous: state.email_anonymous.load(Ordering::Relaxed),
        usage_controls: state.usage_controls.all(),
        plans: state.plans.all(),
        routing_enabled: state.settings_live.routing_enabled.load(Ordering::Relaxed),
        key_names: key_names(&state.keys.list()),
    };
    let snapshot = state.pool.snapshot();
    let mut body = status_json(
        &snapshot,
        &state.totals,
        &state.select_params(),
        SystemTime::now(),
        &meta,
    );
    let routing = state.pool_routing.get();
    // Diagnostic, additive: how many Claude turns went out on a message thread
    // and what that saved, since the daemon started.
    body["claude_threads"] = state.threads.counts();
    body["pools"] = pools_json(&snapshot, &routing);
    body["default_pools"] = serde_json::json!(routing
        .default_pools
        .iter()
        .map(|p| p.0.as_str())
        .collect::<Vec<_>>());
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        format!("{body:#}"),
    )
        .into_response()
}

/// `GET /llmux/me` — the caller's own pools (`.prd/28` trace T4): its walk
/// order, each pool's subscriptions, and which one served it last
/// ([`crate::proxy::key_view::me_json`]). Read-only, one pool snapshot paired
/// with the routing it was read under; never cached
/// ([`control_plane_never_cached`]). The
/// gate admits any live issued key and the legacy key here
/// ([`is_key_holder_view`]); the tenant is re-checked so a request that
/// bypassed the gate never reads a view.
async fn me_endpoint(State(state): State<AppState>, req: axum::extract::Request) -> Response {
    let Some(tenant) = req
        .extensions()
        .get::<crate::proxy::keys::Tenant>()
        .filter(|tenant| !is_keyless(tenant))
    else {
        return auth_error(StatusCode::FORBIDDEN, KEY_HOLDER_VIEW_KEYLESS);
    };
    // The lock waits for a config write's disk IO: on the blocking pool, so a
    // stalled save never holds an async worker (model traffic runs there).
    let (routing_live, pool) = (state.pool_routing.clone(), state.pool.clone());
    let read =
        tokio::task::spawn_blocking(move || read_locked(|| routing_live.get(), || pool.snapshot()))
            .await;
    let Ok((routing, snapshot)) = read else {
        return relay_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "reading the pools failed; try again",
        );
    };
    let order = routing.order_for(&tenant.id);
    let last_served = state.hub.last_served(&tenant.id);
    let body = crate::proxy::key_view::me_json(&crate::proxy::key_view::ViewInput {
        tenant,
        order: &order,
        snapshot: &snapshot,
        params: &state.select_params(),
        routing_enabled: state.settings_live.routing_enabled.load(Ordering::Relaxed),
        plans: &state.plans.all(),
        key_names: &key_names(&state.keys.list()),
        last_served: last_served.as_ref(),
        now: SystemTime::now(),
    });
    axum::Json(body).into_response()
}

/// The routing and the pool snapshot `GET /llmux/me` reads, as one pair: the
/// routing, the snapshot, then the routing again. A pool write applies the
/// membership and then swaps the routing ([`AppState::apply_pool_config`]).
/// The handler reads under the config write lock, which every in-process
/// write holds through that apply; the re-read is the second line, for an
/// apply outside the lock (boot): a swap between the two routing reads means
/// the snapshot is taken once more, paired with the routing read after it.
fn routing_and_snapshot<R, S>(
    mut routing: impl FnMut() -> Arc<R>,
    mut snapshot: impl FnMut() -> S,
) -> (Arc<R>, S) {
    let before = routing();
    let taken = snapshot();
    let after = routing();
    if Arc::ptr_eq(&before, &after) {
        return (after, taken);
    }
    let taken = snapshot();
    (routing(), taken)
}

/// [`routing_and_snapshot`] under the config write lock. Every in-process
/// pool write holds that lock from its read through the live apply
/// (membership, then the routing swap), so the pair holds all of a write or
/// none of it. Blocks while a write runs: call it off the async workers.
fn read_locked<R, S>(routing: impl FnMut() -> Arc<R>, snapshot: impl FnMut() -> S) -> (Arc<R>, S) {
    let _config_write = crate::config::write_lock();
    routing_and_snapshot(routing, snapshot)
}

/// Any path under `/llmux/me/` (admin only — the gate refuses everyone
/// else): 404, answered here rather than forwarded upstream.
async fn me_unknown_endpoint() -> Response {
    relay_error(StatusCode::NOT_FOUND, "no such llmux endpoint")
}

/// `GET /llmux/dashboard` — the [`crate::dashboard::DashboardDoc`]: a
/// strict superset of `/llmux/status` (same account fields and ordering)
/// plus scheduler / poller / totals / activity / log state. Behind the same
/// loopback + proxy-api-key gate as every route. The attach-mode client
/// (`llmux dashboard`) polls this; the local TUI builds the same document
/// in-process — one contract, one renderer.
///
/// A client that names the document it holds ([`dashboard_wire::BASE_HEADER`])
/// gets the same document compressed against it; every other client gets plain
/// JSON.
async fn dashboard_endpoint(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
) -> Response {
    let doc = dashboard::build_doc(&state, SystemTime::now());
    let body = match serde_json::to_vec(&doc) {
        Ok(body) => body,
        Err(err) => {
            return relay_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("dashboard serialize failed: {err}"),
            )
        }
    };
    let Some(asked) = headers
        .get(dashboard_wire::BASE_HEADER)
        .and_then(|v| v.to_str().ok())
    else {
        return (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/json")],
            body,
        )
            .into_response();
    };
    match state.dashboard_sent.pack(body, asked, Instant::now()) {
        Ok(body) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, dashboard_wire::CONTENT_TYPE)],
            body,
        )
            .into_response(),
        Err(err) => relay_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("dashboard compress failed: {err}"),
        ),
    }
}

/// Query for [`raw_io_endpoint`]: the activity id plus the entry's completion
/// timestamp (epoch ms) — the pair [`crate::proxy::raw_io::find_record`] needs
/// to identify ONE record across daemon restarts (ids are per-process).
#[derive(serde::Deserialize)]
struct RawIoQuery {
    id: u64,
    at_ms: u64,
}

/// `GET /llmux/logs?after=N&limit=N` — the daemon's own log from line `after`
/// on, for the dashboard's Logs screen. Operator only, like the rest of the
/// control plane: log lines name accounts.
async fn logs_endpoint(State(state): State<AppState>, Query(q): Query<LogsQuery>) -> Response {
    const PAGE: usize =
        crate::tui::logs::LOG_CONSOLE_CAPACITY + crate::tui::logs::LOG_TROUBLE_CAPACITY;
    json_ok(
        &state
            .hub
            .logs_since(q.after, q.limit.unwrap_or(PAGE).min(PAGE)),
    )
}

#[derive(serde::Deserialize)]
struct LogsQuery {
    #[serde(default)]
    after: u64,
    limit: Option<usize>,
}

/// `GET /llmux/raw-io?id=&at_ms=` — the raw request/response record for one
/// activity entry (TUI UI-7 raw viewer; the attach client has no local file).
/// A disabled capture or missing record returns 404; an archived day returns
/// 404 with restore instructions. The legacy file scan runs off the runtime.
async fn raw_io_endpoint(State(state): State<AppState>, Query(q): Query<RawIoQuery>) -> Response {
    use crate::proxy::raw_store::Lookup;
    let path = state
        .config
        .raw_io
        .enabled
        .then(|| state.raw_io_path.clone())
        .flatten();
    let found = tokio::task::spawn_blocking(move || {
        crate::proxy::raw_io::lookup(path.as_deref(), q.id, q.at_ms)
    })
    .await
    .unwrap_or(Lookup::NotFound);
    match found {
        Lookup::Found(record) => match serde_json::to_string(&record) {
            Ok(body) => (
                StatusCode::OK,
                [(header::CONTENT_TYPE, "application/json")],
                body,
            )
                .into_response(),
            Err(err) => relay_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("raw-io serialize failed: {err}"),
            ),
        },
        Lookup::Archived(day) => relay_error(
            StatusCode::NOT_FOUND,
            &format!(
                "raw-io record is in the {day} archive — run `llmux raw-io restore {day}` on the daemon host"
            ),
        ),
        Lookup::NotFound => relay_error(
            StatusCode::NOT_FOUND,
            "no raw-io record for this request (capture disabled or unknown id)",
        ),
    }
}

/// `GET /llmux/raw-io/status` — the raw-io store's partitions, archives,
/// import progress and the spool/lost counters of THIS daemon process.
async fn raw_io_status_endpoint(State(state): State<AppState>) -> Response {
    let Some(path) = state.raw_io_path.clone() else {
        return relay_error(
            StatusCode::NOT_FOUND,
            "raw-io capture has no state directory",
        );
    };
    let status =
        tokio::task::spawn_blocking(move || crate::proxy::raw_store::store_for(&path).status())
            .await;
    match status.map(|s| serde_json::to_string(&s)) {
        Ok(Ok(body)) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/json")],
            body,
        )
            .into_response(),
        _ => relay_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "raw-io status unavailable",
        ),
    }
}

/// Request body for `POST /llmux/switch`.
#[derive(serde::Deserialize)]
struct SwitchRequest {
    account: String,
}

/// `POST /llmux/switch` `{"account":"<name>"}` — manual account switch,
/// the server-side of the dashboard's `s`-key path. Same gate as every route
/// (loopback exempt, otherwise the proxy api key). Runs the identical
/// [`AppState::manual_switch`] the in-process TUI calls: the target's usage is
/// refreshed FIRST (including an already-active target,
/// `.prd/16-codex-usage-controls.md` S3) and the pool stays the authority on
/// pause / auth / cooldown. Answers `{"ok":true,"current":"<name>"}`, plus a
/// `refresh_warning` when the pre-switch refresh failed — a failed refresh
/// never blocks the switch. A refused switch (ineligible / paused / unknown
/// account) keeps its pre-existing shape: 409 with the scheduler's own refusal
/// reason in the generic `proxy_error` envelope.
async fn switch_endpoint(
    State(state): State<AppState>,
    body: axum::extract::Json<SwitchRequest>,
) -> Response {
    match state.manual_switch(&body.account).await {
        Ok(response) => json_ok(&response),
        Err(err @ crate::proxy::usage_controls::UsageControlError::SwitchRefused(_)) => {
            relay_error(StatusCode::CONFLICT, &err.to_string())
        }
        Err(err) => usage_control_error(err),
    }
}

/// Serialize a usage-control response, or 500 if that somehow fails.
fn json_ok<T: serde::Serialize>(value: &T) -> Response {
    match serde_json::to_string(value) {
        Ok(body) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/json")],
            body,
        )
            .into_response(),
        Err(err) => relay_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("response serialize failed: {err}"),
        ),
    }
}

/// Typed usage-control failure → its HTTP status plus the machine-readable
/// body (`code`, message, and the request ids a client needs to continue).
fn usage_control_error(err: crate::proxy::usage_controls::UsageControlError) -> Response {
    (
        err.status(),
        [(header::CONTENT_TYPE, "application/json")],
        err.body().to_string(),
    )
        .into_response()
}

/// Body of `POST /llmux/refresh-usage`: an account name, or none for every
/// account whose provider supports a usage read.
#[derive(serde::Deserialize, Default)]
#[serde(default)]
struct RefreshUsageRequest {
    account: Option<String>,
}

/// `POST /llmux/refresh-usage` `{"account":"<name>"?}` — explicit usage
/// refresh (`.prd/16-codex-usage-controls.md` S1). Admin-gated like every
/// `/llmux/*` route. Per-account failures ride in `results[]` with `ok:false`
/// (200 with a false envelope — a partial failure is never silently green);
/// an unknown account is 404 and an unsupported provider 422, both before any
/// upstream IO.
async fn refresh_usage_endpoint(
    State(state): State<AppState>,
    body: Option<axum::extract::Json<RefreshUsageRequest>>,
) -> Response {
    let request = body.map(|b| b.0).unwrap_or_default();
    match state.refresh_usage(request.account.as_deref()).await {
        Ok(response) => json_ok(&response),
        Err(err) => usage_control_error(err),
    }
}

/// Query for [`reset_credits_endpoint`].
#[derive(serde::Deserialize)]
struct AccountQuery {
    account: String,
}

/// `GET /llmux/reset-credits?account=NAME` — the account's reset entitlement
/// list (S2). A pure read: it never redeems.
async fn reset_credits_endpoint(
    State(state): State<AppState>,
    Query(query): Query<AccountQuery>,
) -> Response {
    match state.reset_credits(&query.account).await {
        Ok(response) => json_ok(&response),
        Err(err) => usage_control_error(err),
    }
}

/// `POST /llmux/reset-credits/consume` — redeem exactly ONE reset credit (S2).
/// The client owns `redeem_request_id`; `confirm:true` is mandatory. An
/// uncertain outcome answers 502 with the SAME request id to retry with, and
/// the daemon refuses a different id for that account until a terminal
/// four-code outcome resolves it.
async fn consume_reset_endpoint(
    State(state): State<AppState>,
    body: axum::extract::Json<crate::proxy::usage_controls::ConsumeRequest>,
) -> Response {
    match state.consume_reset(&body.0).await {
        Ok(response) => json_ok(&response),
        Err(err) => usage_control_error(err),
    }
}

/// Partial update for `POST /llmux/codex` (req8.1 — dashboard codex
/// settings). Every field is optional; an omitted field keeps its current
/// value. For `reasoning_effort`, an empty string or `"unset"` clears it
/// (back to the backend default). Applies to the LIVE provider immediately and
/// persists to the config file so it survives a restart.
#[derive(serde::Deserialize)]
struct CodexConfigRequest {
    fast: Option<bool>,
    default_model: Option<String>,
    reasoning_effort: Option<String>,
}

async fn codex_config_endpoint(
    State(state): State<AppState>,
    body: axum::extract::Json<CodexConfigRequest>,
) -> Response {
    // From the read of the shape to the live change: another writer in
    // between would be undone.
    let _config_write = crate::config::write_lock();
    let mut shape = state.codex.shape();
    if let Some(fast) = body.fast {
        shape.fast = fast;
    }
    if let Some(model) = body.default_model.as_deref() {
        if !model.trim().is_empty() {
            shape.model = model.trim().to_string();
        }
    }
    if let Some(effort) = body.reasoning_effort.as_deref() {
        let e = effort.trim();
        shape.effort = if e.is_empty() || e.eq_ignore_ascii_case("unset") {
            None
        } else {
            Some(e.to_ascii_lowercase())
        };
    }
    // Persist FIRST (config-editor contract): a failed write leaves the
    // live shape untouched and surfaces the error — live-then-persist would
    // let disk and runtime diverge behind a 200. No config path = nothing to
    // persist → refuse rather than diverge.
    let Some(path) = &state.config_path else {
        return relay_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "config write failed: no config path — persistence unavailable",
        );
    };
    if let Err(err) = crate::config::update_path(path, |c| {
        c.codex.default_model = shape.model.clone();
        c.codex.fast = shape.fast;
        c.codex.reasoning_effort = shape.effort.clone();
    }) {
        return relay_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("config write failed: {err}"),
        );
    }
    state.codex.set_shape(shape.clone());
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::json!({
            "ok": true,
            "fast": shape.fast,
            "default_model": shape.model,
            "reasoning_effort": shape.effort,
        })
        .to_string(),
    )
        .into_response()
}

/// Partial update for `POST /llmux/grok` (docs/grok/spec.md §R4, C10 —
/// dashboard/islands grok settings). Same partial-update contract as
/// `POST /llmux/codex`; differences (intentional, spec §R1/T4): effort is
/// VALIDATED against the closed superset `none|low|medium|high|xhigh` (per-model
/// clamping happens at request time), there is no `fast` (xAI has no service
/// tier), and the response reports whether the config write succeeded
/// (`persisted`) instead of hiding a failed persist.
#[derive(serde::Deserialize)]
struct GrokConfigRequest {
    default_model: Option<String>,
    reasoning_effort: Option<String>,
}

async fn grok_config_endpoint(
    State(state): State<AppState>,
    body: axum::extract::Json<GrokConfigRequest>,
) -> Response {
    // From the read of the shape to the live change: another writer in
    // between would be undone.
    let _config_write = crate::config::write_lock();
    let mut shape = state.grok.shape();
    if let Some(model) = body.default_model.as_deref() {
        if !model.trim().is_empty() {
            shape.model = model.trim().to_string();
        }
    }
    if let Some(effort) = body.reasoning_effort.as_deref() {
        let e = effort.trim().to_ascii_lowercase();
        if e.is_empty() || e == "unset" {
            shape.effort = None;
        } else if crate::provider::grok::is_valid_config_effort(&e) {
            shape.effort = Some(e);
        } else {
            return relay_error(
                StatusCode::BAD_REQUEST,
                "reasoning_effort must be one of none|low|medium|high|xhigh (or empty/'unset' to clear)",
            );
        }
    }
    // Persist FIRST (config-editor contract): a failed write leaves the
    // live shape untouched and surfaces the error; no config path refuses.
    let Some(path) = &state.config_path else {
        return relay_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "config write failed: no config path — persistence unavailable",
        );
    };
    if let Err(err) = crate::config::update_path(path, |c| {
        c.grok.default_model = shape.model.clone();
        c.grok.reasoning_effort = shape.effort.clone();
    }) {
        return relay_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("config write failed: {err}"),
        );
    }
    let persisted = true;
    state.grok.set_shape(shape.clone());
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::json!({
            "ok": true,
            "default_model": shape.model,
            "reasoning_effort": shape.effort,
            "persisted": persisted,
        })
        .to_string(),
    )
        .into_response()
}

/// `GET /models` and `GET /llmux/models` — the catalog of KNOWN models: a
/// curated set (id / display name / effort menu / context window / group) plus
/// the one live bit, grok's family alias `"grok"` resolving to the current grok
/// pin. Not an exhaustive list of everything routable — arbitrary `grok-*` ids
/// still pass through at request time, and an out-of-catalog pin surfaces as a
/// synthesized null-metadata row (see [`crate::catalog`]). Same payload on both
/// paths.
///
/// Registering root `/models` reserves a path that previously fell through to
/// the upstream proxy fallback; Anthropic exposes no root `/models`, and
/// `/v1/models` is the OpenAI-shaped catalog for the Responses frontend.
async fn models_endpoint(State(state): State<AppState>) -> Response {
    let models = crate::catalog::catalog(
        &state.grok.model(),
        &state.codex.model(),
        state.openrouter.model(),
    );
    // Public picker ceiling only. A particular launcher can supply a
    // smaller cached window; never infer picker use from ingress alone.
    let models: Vec<_> = models
        .iter()
        .map(|row| {
            let mut value = serde_json::json!(row);
            if row.group == "codex" {
                if let Some(max) = crate::catalog::codex_picker_ceiling(&row.id, row.max_context) {
                    value["codex_context_window"] = serde_json::json!(max);
                }
            }
            value
        })
        .collect();
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::json!({ "models": models }).to_string(),
    )
        .into_response()
}

/// `POST /llmux/settings` partial update. Omitted fields are unchanged.
/// Live fields flip a [`SettingsLive`] holder after persistence; restart-only
/// fields are reported under `restart_required`.
#[derive(Debug, Default, serde::Deserialize, serde::Serialize)]
pub struct SettingsRequest {
    /// Mask account emails on display surfaces (TUI render layer; islands
    /// mirrors it into its pixelization). See `Config::email_anonymous`.
    pub email_anonymous: Option<bool>,
    pub tui_effects: Option<bool>,
    /// `"classic"` | `"new"`. An explicit `null` is refused, so the client
    /// leaves the key out when it has no theme to set.
    #[serde(
        default,
        deserialize_with = "not_null",
        skip_serializing_if = "Option::is_none"
    )]
    pub tui_theme: Option<String>,
    pub show_fable_weekly: Option<bool>,
    /// `"used"` | `"remaining"`.
    pub quota_display: Option<String>,
    pub routing_enabled: Option<bool>,
    pub raw_io_enabled: Option<bool>,
    /// Scheduler ceilings, fractions in `[0.0, 1.0]`. A `five_hour_max` from
    /// an older client (the retired 5h ceiling) is ignored.
    pub seven_day_max: Option<f64>,
    pub fable_weekly_max: Option<f64>,
    /// Scheduler usage evidence max age, seconds in `[5, 3600]`.
    pub usage_max_age_secs: Option<u64>,
    /// Recognize legacy writes so they fail explicitly instead of being ignored.
    pub raw_io_retention_days: Option<u64>,
    // ---- persisted-only (effective on next daemon start) ----
    pub raw_io_max_body_bytes: Option<u64>,
    /// A [`crate::routing::BackendGroup`] label: `"claude"` | `"codex"` |
    /// `"grok"` | `"openrouter"` | `"gemini"`.
    pub routing_default_group: Option<String>,
    /// `"error"` | `"fallback"`.
    pub routing_on_empty_group: Option<String>,
    pub tui_gradient_speed: Option<f32>,
    pub upstream: Option<String>,
    pub codex_upstream: Option<String>,
    pub proxy_port: Option<u16>,
    pub proxy_max_request_bytes: Option<u64>,
}

/// A field that may be left out of a request, but not sent as `null`.
fn not_null<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

/// The `POST /llmux/settings` acknowledgment. TYPED on both sides: the TUI
/// parses exactly this shape and treats anything else as UNVERIFIED — a
/// malformed or empty 2xx must never read as a confirmed apply.
///
/// `email_anonymous` is the pre-editor wire contract: the Islands client
/// (llmux-islands-core `client.rs` `UpdateSettings`) requires the response to
/// echo the current live value and rejects the ack otherwise — it stays
/// always-serialized. It is `#[serde(default)]` on the parse side only so the
/// TUI can read acks from a daemon predating the echo... which cannot happen
/// forward, but keeps the field non-load-bearing for the TUI's verdict.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct SettingsAck {
    pub ok: bool,
    pub applied: Vec<String>,
    pub restart_required: Vec<String>,
    #[serde(default)]
    pub email_anonymous: bool,
}

/// One validated settings change, applied to config (read-merge-write) and,
/// for live fields, to the [`SettingsLive`] holders. Returns the applied
/// field names split into live vs restart-required — the TUI status line and
/// config-tab labels are driven by this split, so a "wrote but won't apply
/// until restart" change can never masquerade as live (trinity contract C6:
/// no silent lies).
pub fn apply_settings(
    state: &AppState,
    req: &SettingsRequest,
) -> Result<(Vec<&'static str>, Vec<&'static str>), String> {
    apply_settings_in(state, req, crate::demo::enabled())
}

/// [`apply_settings`] with demo mode as an argument. Demo mode suppresses
/// config writes, so a theme change there could only pretend to be saved: it
/// is refused, whatever else the request carries.
fn apply_settings_in(
    state: &AppState,
    req: &SettingsRequest,
    demo: bool,
) -> Result<(Vec<&'static str>, Vec<&'static str>), String> {
    use std::sync::atomic::Ordering;
    // ---- validate everything BEFORE writing anything (atomic apply). ----
    let quota = match req.quota_display.as_deref() {
        None => None,
        Some("used") => Some(crate::config::QuotaDisplay::Used),
        Some("remaining") => Some(crate::config::QuotaDisplay::Remaining),
        Some(other) => return Err(format!("quota_display: unknown value {other:?}")),
    };
    let theme = match req.tui_theme.as_deref() {
        None => None,
        Some(_) if demo => return Err("tui_theme: read-only in demo mode".into()),
        Some("classic") => Some(crate::config::TuiTheme::Classic),
        Some("new") => Some(crate::config::TuiTheme::New),
        Some(other) => return Err(format!("tui_theme: unknown value {other:?}")),
    };
    for (name, v) in [
        ("seven_day_max", req.seven_day_max),
        ("fable_weekly_max", req.fable_weekly_max),
    ] {
        if let Some(v) = v {
            if !(0.0..=1.0).contains(&v) || v.is_nan() {
                return Err(format!("{name}: must be a fraction in [0.0, 1.0]"));
            }
        }
    }
    if let Some(age) = req.usage_max_age_secs {
        if !(5..=3600).contains(&age) {
            return Err("usage_max_age_secs: must be in [5, 3600]".into());
        }
    }
    if req.raw_io_retention_days.is_some() {
        return Err(
            "raw_io_retention_days: removed — llmux never deletes raw-io; past days are \
             archived after raw_io.hot_days (config file)"
                .into(),
        );
    }
    if let Some(bytes) = req.raw_io_max_body_bytes {
        if !(1024..=1_073_741_824).contains(&bytes) {
            return Err("raw_io_max_body_bytes: must be in [1 KiB, 1 GiB]".into());
        }
    }
    if let Some(group) = req.routing_default_group.as_deref() {
        if !crate::routing::BackendGroup::ALL
            .iter()
            .any(|g| g.as_str() == group)
        {
            return Err(format!("routing_default_group: unknown group {group:?}"));
        }
    }
    if let Some(mode) = req.routing_on_empty_group.as_deref() {
        if !["error", "fallback"].contains(&mode) {
            return Err(format!("routing_on_empty_group: unknown mode {mode:?}"));
        }
    }
    if let Some(speed) = req.tui_gradient_speed {
        if !(0.01..=10.0).contains(&speed) || speed.is_nan() {
            return Err("tui_gradient_speed: must be in [0.01, 10.0]".into());
        }
    }
    for (name, url) in [
        ("upstream", req.upstream.as_deref()),
        ("codex_upstream", req.codex_upstream.as_deref()),
    ] {
        if let Some(url) = url {
            // Structural validation, not a prefix check: a hostless
            // "http://" or an unparsable URL would break EVERY request.
            let parsed = reqwest::Url::parse(url).map_err(|e| format!("{name}: {e}"))?;
            if !(parsed.scheme() == "http" || parsed.scheme() == "https") {
                return Err(format!("{name}: must be an http(s) URL"));
            }
            if parsed.host_str().is_none() {
                return Err(format!("{name}: URL has no host"));
            }
        }
    }
    if let Some(port) = req.proxy_port {
        if port == 0 {
            return Err("proxy_port: must be non-zero".into());
        }
    }
    if let Some(bytes) = req.proxy_max_request_bytes {
        if !(65_536..=1_073_741_824).contains(&bytes) {
            return Err("proxy_max_request_bytes: must be in [64 KiB, 1 GiB]".into());
        }
    }

    // ---- persist all requested fields in ONE read-merge-write. ----
    // A persistent editor must not pretend: with no config path there is
    // nothing to write, and flipping holders anyway would silently diverge
    // runtime from disk (review MUST-FIX 4).
    // Held through the live flips below: persist and publish as one step.
    let _config_write = crate::config::write_lock();
    if let Some(path) = &state.config_path {
        crate::config::update_path(path, |c| {
            if let Some(v) = req.email_anonymous {
                c.email_anonymous = v;
            }
            if let Some(v) = req.tui_effects {
                c.tui_effects = v;
            }
            if theme.is_some() {
                c.tui_theme = theme;
            }
            if let Some(v) = req.show_fable_weekly {
                c.show_fable_weekly = v;
            }
            if let Some(q) = quota {
                c.quota_display = q;
            }
            if let Some(v) = req.routing_enabled {
                c.routing.enabled = v;
            }
            if let Some(v) = req.raw_io_enabled {
                c.raw_io.enabled = v;
            }
            if let Some(v) = req.seven_day_max {
                c.scheduler.seven_day_max = v;
            }
            if let Some(v) = req.fable_weekly_max {
                c.scheduler.fable_weekly_max = v;
            }
            if let Some(v) = req.usage_max_age_secs {
                c.scheduler.usage_max_age_secs = v;
            }
            if let Some(v) = req.raw_io_max_body_bytes {
                c.raw_io.max_body_bytes = usize::try_from(v).unwrap_or(usize::MAX);
            }
            if let Some(v) = &req.routing_default_group {
                c.routing.default_group = v.clone();
            }
            if let Some(v) = &req.routing_on_empty_group {
                c.routing.on_empty_group = v.clone();
            }
            if let Some(v) = req.tui_gradient_speed {
                c.tui_gradient.speed = v;
            }
            if let Some(v) = &req.upstream {
                c.upstream = v.clone();
            }
            if let Some(v) = &req.codex_upstream {
                c.codex.upstream = v.clone();
            }
            if let Some(v) = req.proxy_port {
                c.proxy.port = v;
            }
            if let Some(v) = req.proxy_max_request_bytes {
                c.proxy.max_request_bytes = usize::try_from(v).unwrap_or(usize::MAX);
            }
        })
        .map_err(|err| format!("config write failed: {err}"))?;
    } else {
        return Err("config write failed: no config path — persistence unavailable".into());
    }

    // ---- flip live holders (only after the persist succeeded). ----
    let live = &state.settings_live;
    let mut applied: Vec<&'static str> = Vec::new();
    let mut restart: Vec<&'static str> = Vec::new();
    if let Some(v) = req.email_anonymous {
        state.email_anonymous.store(v, Ordering::Relaxed);
        applied.push("email_anonymous");
    }
    if let Some(v) = req.tui_effects {
        live.tui_effects.store(v, Ordering::Relaxed);
        applied.push("tui_effects");
    }
    if let Some(theme) = theme {
        live.tui_theme_new
            .store(theme == crate::config::TuiTheme::New, Ordering::Relaxed);
        applied.push("tui_theme");
    }
    if let Some(v) = req.show_fable_weekly {
        live.show_fable_weekly.store(v, Ordering::Relaxed);
        applied.push("show_fable_weekly");
    }
    if let Some(q) = quota {
        live.quota_remaining.store(
            q == crate::config::QuotaDisplay::Remaining,
            Ordering::Relaxed,
        );
        applied.push("quota_display");
    }
    if let Some(v) = req.routing_enabled {
        live.routing_enabled.store(v, Ordering::Relaxed);
        applied.push("routing_enabled");
    }
    if let Some(v) = req.raw_io_enabled {
        live.raw_io_enabled.store(v, Ordering::Relaxed);
        applied.push("raw_io_enabled");
    }
    if let Some(v) = req.seven_day_max {
        live.seven_day_max.store(v.to_bits(), Ordering::Relaxed);
        applied.push("seven_day_max");
    }
    if let Some(v) = req.fable_weekly_max {
        live.fable_weekly_max.store(v.to_bits(), Ordering::Relaxed);
        applied.push("fable_weekly_max");
    }
    if let Some(v) = req.usage_max_age_secs {
        live.usage_max_age_secs.store(v, Ordering::Relaxed);
        applied.push("usage_max_age_secs");
    }
    // Persisted-only fields: the running daemon keeps its boot value.
    for (name, present) in [
        ("raw_io_max_body_bytes", req.raw_io_max_body_bytes.is_some()),
        ("routing_default_group", req.routing_default_group.is_some()),
        (
            "routing_on_empty_group",
            req.routing_on_empty_group.is_some(),
        ),
        ("tui_gradient_speed", req.tui_gradient_speed.is_some()),
        ("upstream", req.upstream.is_some()),
        ("codex_upstream", req.codex_upstream.is_some()),
        ("proxy_port", req.proxy_port.is_some()),
        (
            "proxy_max_request_bytes",
            req.proxy_max_request_bytes.is_some(),
        ),
    ] {
        if present {
            restart.push(name);
        }
    }
    if !applied.is_empty() || !restart.is_empty() {
        tracing::info!(?applied, restart_required = ?restart, "settings updated");
    }
    Ok((applied, restart))
}

/// Validate the whole patch before persisting and publishing it. The ack
/// echoes the live email masking flag even on a `{}` read-back.
async fn settings_endpoint(
    State(state): State<AppState>,
    body: axum::extract::Json<SettingsRequest>,
) -> Response {
    let (applied, restart_required) = match apply_settings(&state, &body) {
        Ok(result) => result,
        Err(err) => {
            // Validation errors are the caller's fault (400); a persist
            // failure is ours (500).
            let status = if err.starts_with("config write failed") {
                StatusCode::INTERNAL_SERVER_ERROR
            } else {
                StatusCode::BAD_REQUEST
            };
            return relay_error(status, &err);
        }
    };
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::to_string(&SettingsAck {
            ok: true,
            applied: applied.iter().map(|s| s.to_string()).collect(),
            restart_required: restart_required.iter().map(|s| s.to_string()).collect(),
            email_anonymous: state.email_anonymous.load(Ordering::Relaxed),
        })
        .unwrap_or_else(|_| "{\"ok\":true}".into()),
    )
        .into_response()
}

/// Every setting's stored, default and running value ([`crate::settings`]).
pub fn settings_page(state: &AppState) -> Result<crate::settings::SettingsPage, String> {
    // Not between the write of a change and its use.
    let _config_write = crate::config::write_lock();
    let stored = match &state.config_path {
        Some(path) => crate::config::load_path(path).map_err(|e| e.to_string())?,
        // Nothing is stored: what runs is all there is, and a change is
        // refused.
        None => running_config(state, &state.config),
    };
    Ok(crate::settings::page(
        &stored,
        &running_config(state, &stored),
        state.config_path.as_ref().map(|p| p.display().to_string()),
    ))
}

/// The config the daemon runs on: what it started with, and over that every
/// setting that has been changed since ([`apply_setting`]).
fn running_config(state: &AppState, stored: &Config) -> Config {
    let mut config = state.config.clone();
    let live = &state.settings_live;
    let on = |held: &AtomicBool| held.load(Ordering::Relaxed);
    let params = state.select_params();
    config.scheduler.mode = params.mode;
    config.scheduler.seven_day_max = params.seven_day_max;
    config.scheduler.fable_weekly_max = params.fable_weekly_max;
    config.scheduler.usage_max_age_secs = params.usage_max_age.as_secs();
    config.scheduler.save_until =
        Some(live.save_until.load(Ordering::Relaxed)).filter(|until| *until > 0);
    let codex = state.codex.shape();
    config.codex.default_model = codex.model;
    config.codex.client_model = codex.client_model;
    config.codex.fast = codex.fast;
    config.codex.reasoning_effort = codex.effort;
    let grok = state.grok.shape();
    config.grok.default_model = grok.model;
    config.grok.client_model = grok.client_model;
    config.grok.reasoning_effort = grok.effort;
    config.routing.enabled = on(&live.routing_enabled);
    config.raw_io.enabled = on(&live.raw_io_enabled);
    let theme = if on(&live.tui_theme_new) {
        crate::config::TuiTheme::New
    } else {
        crate::config::TuiTheme::Classic
    };
    // A file that names no theme means the default one.
    config.tui_theme = if stored.tui_theme.unwrap_or_default() == theme {
        stored.tui_theme
    } else {
        Some(theme)
    };
    config.tui_effects = on(&live.tui_effects);
    config.show_fable_weekly = on(&live.show_fable_weekly);
    config.email_anonymous = on(&state.email_anonymous);
    config.quota_display = if on(&live.quota_remaining) {
        crate::config::QuotaDisplay::Remaining
    } else {
        crate::config::QuotaDisplay::Used
    };
    config
}

/// Why a setting was not changed.
#[derive(Debug, thiserror::Error)]
pub enum SetError {
    /// The value is not one the setting takes: nothing was written.
    #[error("{0}")]
    Refused(String),
    #[error("the config file was not written: {0}")]
    Write(String),
}

/// Change one setting: check it, write it, then use it if it applies at once.
/// A failed write changes nothing in the running daemon.
pub fn set_setting(
    state: &AppState,
    request: &crate::settings::SetRequest,
) -> Result<crate::settings::SetAck, SetError> {
    use crate::settings::{checked, find, value_in, Applies, SetAck};
    let setting = find(&request.key)
        .ok_or_else(|| SetError::Refused(format!("{} is not a setting", request.key)))?;
    // Demo mode drops config writes: a change there could only pretend.
    if crate::demo::enabled() {
        return Err(SetError::Refused("read-only in demo mode".into()));
    }
    let path = state
        .config_path
        .as_ref()
        .ok_or_else(|| SetError::Write("this daemon has no config file".into()))?;
    // Held from the read to the live change, as every other writer does.
    let stored = {
        let _config_write = crate::config::write_lock();
        let stored = crate::config::load_path(path).map_err(|e| SetError::Write(e.to_string()))?;
        let stored = checked(&stored, &request.key, &request.value).map_err(SetError::Refused)?;
        crate::config::save_path(path, &stored).map_err(|e| SetError::Write(e.to_string()))?;
        apply_setting(state, setting.key, &stored);
        stored
    };
    tracing::info!(key = setting.key, "setting changed");
    let json = serde_json::to_value(&stored).unwrap_or_default();
    Ok(SetAck {
        key: request.key.clone(),
        value: value_in(&json, setting.key),
        applied: setting.applies == Applies::Now,
    })
}

/// Hand a setting that applies at once to whatever holds it live. Only the
/// one that changed: the file may hold hand edits that wait for a restart.
fn apply_setting(state: &AppState, key: &str, stored: &Config) {
    let live = &state.settings_live;
    let flag = |held: &AtomicBool, on: bool| held.store(on, Ordering::Relaxed);
    match key {
        "scheduler.mode" => flag(
            &state.round_robin,
            stored.scheduler.mode == crate::config::SchedulerMode::RoundRobin,
        ),
        "scheduler.seven_day_max" => live
            .seven_day_max
            .store(stored.scheduler.seven_day_max.to_bits(), Ordering::Relaxed),
        "scheduler.fable_weekly_max" => live.fable_weekly_max.store(
            stored.scheduler.fable_weekly_max.to_bits(),
            Ordering::Relaxed,
        ),
        "scheduler.usage_max_age_secs" => live
            .usage_max_age_secs
            .store(stored.scheduler.usage_max_age_secs, Ordering::Relaxed),
        "scheduler.save_until" => state.apply_save_until(stored.scheduler.save_until),
        "codex.default_model" | "codex.reasoning_effort" | "codex.fast" | "codex.client_model" => {
            let new = crate::provider::codex::CodexShape::from_config(&stored.codex);
            let mut shape = state.codex.shape();
            match key {
                "codex.default_model" => shape.model = new.model,
                "codex.reasoning_effort" => shape.effort = new.effort,
                "codex.fast" => shape.fast = new.fast,
                _ => shape.client_model = new.client_model,
            }
            state.codex.set_shape(shape);
        }
        "grok.default_model" | "grok.reasoning_effort" | "grok.client_model" => {
            let new = crate::provider::grok::GrokShape::from_config(&stored.grok);
            let mut shape = state.grok.shape();
            match key {
                "grok.default_model" => shape.model = new.model,
                "grok.reasoning_effort" => shape.effort = new.effort,
                _ => shape.client_model = new.client_model,
            }
            state.grok.set_shape(shape);
        }
        "routing.enabled" => flag(&live.routing_enabled, stored.routing.enabled),
        "raw_io.enabled" => flag(&live.raw_io_enabled, stored.raw_io.enabled),
        "tui_theme" => flag(
            &live.tui_theme_new,
            stored.tui_theme.unwrap_or_default() == crate::config::TuiTheme::New,
        ),
        "tui_effects" => flag(&live.tui_effects, stored.tui_effects),
        "show_fable_weekly" => flag(&live.show_fable_weekly, stored.show_fable_weekly),
        "email_anonymous" => flag(&state.email_anonymous, stored.email_anonymous),
        "quota_display" => flag(
            &live.quota_remaining,
            stored.quota_display == crate::config::QuotaDisplay::Remaining,
        ),
        // Everything else waits for the next start.
        _ => {}
    }
    // The account in use may be over the new ceiling: choose again now, not
    // at the next tick. `apply_save_until` has done so itself.
    if key.starts_with("scheduler.") && key != "scheduler.save_until" {
        state.evaluate_lanes(&state.select_params(), SystemTime::now());
    }
}

/// `GET /llmux/settings` — every setting with its stored, default and running
/// value, for the dashboard's Settings screen.
async fn settings_page_endpoint(State(state): State<AppState>) -> Response {
    match settings_page(&state) {
        Ok(page) => json_ok(&page),
        Err(err) => relay_error(StatusCode::INTERNAL_SERVER_ERROR, &err),
    }
}

/// `POST /llmux/settings/set` `{"key": "codex.fast", "value": true}` — change
/// one setting; `null` puts its default back.
async fn settings_set_endpoint(
    State(state): State<AppState>,
    body: axum::extract::Json<crate::settings::SetRequest>,
) -> Response {
    match set_setting(&state, &body) {
        Ok(ack) => json_ok(&ack),
        Err(err @ SetError::Refused(_)) => relay_error(StatusCode::BAD_REQUEST, &err.to_string()),
        Err(err) => relay_error(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
    }
}

/// Legacy web registrations have a tilde and a 22-character base64url suffix.
fn legacy_account_label(name: &str) -> Option<&str> {
    let (label, suffix) = name.rsplit_once('~')?;
    (suffix.len() == 22
        && suffix
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-'))
    .then_some(label)
}

/// Request body for `POST /llmux/add-account` — an API-key account
/// (issue #3; OAuth/codex login-from-dashboard is issue #4, out of scope).
/// `name` is optional: when omitted the server assigns the next `api-N` name,
/// mirroring `cli::login::login_api`.
#[derive(serde::Deserialize)]
struct AddAccountRequest {
    /// The supplied name is a unique fallback for daemons that predate
    /// create_only. New daemons reserve this human label under the write lock.
    #[serde(default)]
    web_login_name: Option<String>,
    /// Web creation is never a request to overwrite an existing account.
    #[serde(default)]
    create_only: bool,
    #[serde(default)]
    name: Option<String>,
    api_key: String,
}

/// `POST /llmux/add-account` `{"api_key":"...","name":"..."?}` — add (upsert)
/// an API-key account from the dashboard, in BOTH local and attach mode. Same
/// loopback / proxy-api-key gate as every route (it sits on the shared
/// `.route(...)` chain behind `client_auth`). The credential is written
/// read-merge-write via [`crate::config::update_path`] (never load/edit/save
/// around the running server) and the live pool is reloaded so the daemon
/// picks it up with no restart. The api key is NEVER logged and the response
/// echoes only a masked form (`crate::proxy::logging::mask_credentials`).
async fn add_account_endpoint(
    State(state): State<AppState>,
    body: axum::extract::Json<AddAccountRequest>,
) -> Response {
    let api_key = body.api_key.trim();
    if api_key.is_empty() {
        return relay_error(StatusCode::BAD_REQUEST, "api_key is required");
    }
    let requested_name = if let Some(preferred) = body.web_login_name.as_deref() {
        if !body.create_only
            || preferred.is_empty()
            || preferred.trim() != preferred
            || preferred.encode_utf16().count() > 489
            || preferred.chars().any(char::is_control)
            || preferred.contains(api_key)
            || legacy_account_label(preferred).is_some()
            || body.name.as_deref().and_then(legacy_account_label) != Some(preferred)
        {
            return relay_error(StatusCode::BAD_REQUEST, "invalid create-only account name");
        }
        Some(preferred)
    } else {
        body.name
            .as_deref()
            .map(str::trim)
            .filter(|n| !n.is_empty())
    };

    match state.add_apikey_account_checked(requested_name, api_key, body.create_only) {
        Ok((name, outcome)) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/json")],
            serde_json::json!({
                "ok": true,
                "name": name,
                "type": "apikey",
                "added": matches!(outcome, crate::config::Upsert::Added),
                // Masked echo only — never the raw key (AGENTS.md credential rule).
                "api_key_masked": crate::proxy::logging::mask_credentials(api_key),
            })
            .to_string(),
        )
            .into_response(),
        Err(crate::config::ConfigError::AccountConflict) => relay_error(
            StatusCode::CONFLICT,
            "account name or identity already exists",
        ),
        Err(crate::config::ConfigError::NoConfigDir) => relay_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "config persistence disabled; cannot add account",
        ),
        Err(err) => relay_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("config write failed: {err}"),
        ),
    }
}

/// Request body for `POST /llmux/inject-account` (issue #4) — a fully-formed
/// OAuth/Codex credential the CLIENT minted by running the browser login
/// locally, relayed to the daemon so the new account joins the pool with no
/// restart. The body deserializes straight into an [`AccountConfig`] (the
/// `type`-tagged credential enum), so `{"name":"claude:me","type":"oauth",
/// "account_uuid":"…","access_token":"…","refresh_token":"…",
/// "expires_at_ms":…}` and the `type:"codex"` shape both parse. An
/// `type:"apikey"` body is rejected by [`AppState::inject_account`] — api-key
/// accounts use `/llmux/add-account`, which never needs a browser.
#[derive(serde::Deserialize)]
struct InjectAccountRequest {
    /// Present only for web subscription logins. Old daemons ignore this
    /// field and receive an independently randomized fallback label in name.
    #[serde(default)]
    web_login_name: Option<String>,
    #[serde(flatten)]
    account: AccountConfig,
}

/// `POST /llmux/inject-account` — inject an OAuth/Codex account from the
/// dashboard, in BOTH local and attach mode. This is the daemon side of the
/// issue #4 architecture: the CLIENT runs the OAuth browser+callback flow
/// (local = the daemon host; attach = the operator's machine) and POSTs the
/// resulting token here, making local and attach ONE code path. Same loopback
/// / proxy-api-key gate as every route (it sits on the shared `.route(...)`
/// chain behind `client_auth`). The credential is written read-merge-write via
/// [`crate::config::update_path`] and the live pool is reloaded so the daemon
/// picks it up with no restart. NO token is ever logged; the response echoes
/// only the account name, kind, and a MASKED access token
/// (`crate::proxy::logging::mask_credentials`).
async fn inject_account_endpoint(
    State(state): State<AppState>,
    body: axum::extract::Json<InjectAccountRequest>,
) -> Response {
    let account = body.0.account;
    // An openrouter credential is the one kind whose name is DERIVED, not
    // supplied: `inject_account` computes it from the key inside the
    // read-merge-write closure (the key is the identity; a caller-chosen name
    // could duplicate or overwrite a credential). `run_login` therefore hands
    // one over empty on purpose — rejecting that here breaks the daemon login
    // outright with a 400.
    let name_derived = matches!(account.credential, AccountCredential::OpenRouter { .. });
    if !name_derived && account.name.trim().is_empty() {
        return relay_error(StatusCode::BAD_REQUEST, "account name is required");
    }
    // Capture a masked echo of the access token BEFORE moving the account into
    // the upsert — never the raw token (AGENTS.md credential rule).
    let access_token_masked = match &account.credential {
        AccountCredential::Oauth { access_token, .. }
        | AccountCredential::Codex { access_token, .. }
        | AccountCredential::Grok { access_token, .. }
        | AccountCredential::Gemini { access_token, .. } => {
            Some(crate::proxy::logging::mask_credentials(access_token))
        }
        AccountCredential::Apikey { .. } | AccountCredential::OpenRouter { .. } => None,
    };
    let kind = account.credential.kind();

    match state.inject_account_checked(account, body.0.web_login_name.as_deref(), None) {
        Ok((name, outcome)) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/json")],
            serde_json::json!({
                "ok": true,
                "name": name,
                "type": kind,
                "added": matches!(outcome, crate::config::Upsert::Added),
                "access_token_masked": access_token_masked,
            })
            .to_string(),
        )
            .into_response(),
        Err(crate::config::ConfigError::Invalid(msg)) => relay_error(StatusCode::BAD_REQUEST, &msg),
        Err(crate::config::ConfigError::ProviderChanged) => relay_error(
            StatusCode::PRECONDITION_FAILED,
            "provider configuration changed; apply pending settings and restart sign-in",
        ),
        Err(crate::config::ConfigError::AccountConflict) => relay_error(
            StatusCode::CONFLICT,
            "account name or identity already exists",
        ),
        Err(crate::config::ConfigError::NoConfigDir) => relay_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "config persistence disabled; cannot inject account",
        ),
        Err(err) => relay_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("config write failed: {err}"),
        ),
    }
}

/// Request body for `POST /llmux/login/start`.
#[derive(serde::Deserialize)]
struct LoginStartRequest {
    /// `"claude"`, `"codex"`, `"grok"`, `"openrouter"` or `"gemini"` (aliases
    /// accepted, see [`LoginProvider::parse`]).
    provider: String,
}

/// Query for `GET /llmux/login/status`.
#[derive(serde::Deserialize)]
struct LoginStatusQuery {
    state: String,
}

/// Request body for `POST /llmux/login/cancel`.
#[derive(serde::Deserialize)]
struct LoginCancelRequest {
    state: String,
}

/// `POST /llmux/login/start`
/// `{"provider":"claude"|"codex"|"grok"|"openrouter"|"gemini"}` — begin a
/// GUI-initiated OAuth login (FR4, `.prd/11-llmux-islands-spec.md`). Unlike
/// `/llmux/inject-account` (where the CLIENT runs the browser flow and relays
/// the token), here the DAEMON runs the same browser flow the CLI uses —
/// `cli::login::oauth_login_to_account` (Claude) /
/// `auth::codex::login_codex_interactive` (Codex) / the grok device-code flow /
/// `auth::openrouter::login_interactive` (OpenRouter) /
/// `auth::gemini::login_gemini_interactive` (Gemini) — on the daemon host,
/// then [`AppState::inject_account`]s the result into the live pool with no
/// restart.
///
/// Single in-flight login: the OAuth callback binds a fixed localhost port, so
/// a second `start` while one is pending is a `409`. Returns `{"state":"…"}`;
/// poll `GET /llmux/login/status?state=` for the outcome. NO provider token
/// crosses this boundary — only the opaque state id and, on success, the new
/// account name. Same loopback / proxy-api-key gate as every route.
async fn login_start_endpoint(
    State(state): State<AppState>,
    body: axum::extract::Json<LoginStartRequest>,
) -> Response {
    let Some(provider) = super::login::LoginProvider::parse(&body.provider) else {
        return relay_error(
            StatusCode::BAD_REQUEST,
            "provider must be 'claude', 'codex', 'grok', 'openrouter', or 'gemini'",
        );
    };
    if state.config_path.is_none() {
        return relay_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "config persistence disabled; cannot add account",
        );
    }
    let state_id = ulid::Ulid::new().to_string();
    if !state.logins.begin(state_id.clone()) {
        return relay_error(
            StatusCode::CONFLICT,
            "a login is already in progress; cancel it or wait for it to finish",
        );
    }

    // Run the browser flow off the request: `start` returns immediately and the
    // app polls `status`. The task injects the account on success and records
    // the terminal phase against this `state`.
    let app = state.clone();
    let task_state = state_id.clone();
    tracing::info!(provider = provider.as_str(), "login started");
    let handle = tokio::spawn(async move {
        // The outcome goes to the server log too: the GUI shows only a short
        // reason, and the log is where an operator looks first. The message
        // is token-free (see `run_login`).
        let phase = match run_login(&app, provider, &task_state).await {
            Ok(account) => {
                tracing::info!(provider = provider.as_str(), %account, "login finished");
                super::login::LoginPhase::Done { account }
            }
            Err(message) => {
                tracing::warn!(provider = provider.as_str(), error = %message, "login failed");
                super::login::LoginPhase::Error { message }
            }
        };
        app.logins.finish(&task_state, phase);
    });
    state.logins.attach_handle(&state_id, handle);

    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::json!({
            "ok": true,
            "state": state_id,
            "provider": provider.as_str(),
        })
        .to_string(),
    )
        .into_response()
}

/// Run the provider's browser login on the daemon and inject the resulting
/// account. Returns the resolved account name. Errors are stringified — the
/// `auth`/`cli` error types carry only status/shape, never the secret, so the
/// message is token-free (AGENTS.md credential rule).
async fn run_login(
    state: &AppState,
    provider: super::login::LoginProvider,
    state_id: &str,
) -> Result<String, String> {
    use super::login::LoginProvider;
    let account = match provider {
        LoginProvider::Claude => {
            crate::cli::login::oauth_login_to_account(&state.client, &state.config.upstream)
                .await
                .map_err(|e| e.to_string())?
        }
        LoginProvider::Codex => crate::auth::codex::login_codex_interactive(
            &state.client,
            &state.config.codex.token_url,
        )
        .await
        .map_err(|e| e.to_string())?,
        LoginProvider::Gemini => crate::auth::gemini::login_gemini_interactive(
            &state.client,
            // Unconfigured: the exact "not configured" sentence, before any
            // port is bound or browser opened.
            state.gemini_oauth_client().map_err(|e| e.to_string())?,
            &state.config.gemini.token_url,
            &state.config.gemini.upstream,
            &state.config.gemini.user_agent,
        )
        .await
        .map_err(|e| e.to_string())?,
        LoginProvider::Grok => {
            // Device-code flow (docs/grok/spec.md T2): no localhost
            // callback. Publish the verification URL so the GUI can open it
            // (and best-effort open it daemon-side too), then poll.
            let discovery = crate::auth::grok::discover(&state.client)
                .await
                .map_err(|e| e.to_string())?;
            let device = crate::auth::grok::request_device_code(&state.client, &discovery)
                .await
                .map_err(|e| e.to_string())?;
            state.logins.set_verification(
                state_id,
                device.open_url().to_string(),
                device.user_code.clone(),
            );
            crate::auth::oauth::open_browser(device.open_url());
            let bundle =
                crate::auth::grok::poll_token(&state.client, &discovery.token_endpoint, &device)
                    .await
                    .map_err(|e| e.to_string())?;
            crate::auth::grok::account_from_bundle(&bundle, &discovery.token_endpoint)
                .map_err(|e| e.to_string())?
        }
        LoginProvider::OpenRouter => {
            // OAuth PKCE with a localhost callback (docs/openrouter/spec.md
            // §R5). The exchange yields a long-lived API key, so there is no
            // token/expiry to publish — just the account.
            let api_key = crate::auth::openrouter::login_interactive(&state.client)
                .await
                .map_err(|e| e.to_string())?;
            // Key-shaped "labels" are discarded, not persisted — OpenRouter
            // returns the masked KEY as the label for a PKCE-minted key.
            let label = crate::auth::openrouter::fetch_key_label(
                &state.client,
                crate::auth::openrouter::KEY_INFO_URL,
                &api_key,
            )
            .await
            .filter(|l| !crate::cli::login::label_is_key_shaped(l))
            .unwrap_or_default();
            // The NAME is deliberately left as a placeholder:
            // `inject_account` derives the real one from the key inside its
            // read-merge-write closure (against the merged state, via the same
            // allocator the CLI uses). Computing it here from a separate
            // snapshot would reintroduce both a TOCTOU window and a path
            // divergence — `load_or_init()` resolves the global config path
            // while persistence uses `state.config_path`.
            crate::config::AccountConfig {
                name: String::new(),
                credential: crate::config::AccountCredential::OpenRouter {
                    api_key,
                    label: label.trim().to_string(),
                },
            }
        }
    };
    state
        .inject_account(account)
        .map(|(name, _outcome)| name)
        .map_err(|e| e.to_string())
}

/// `GET /llmux/login/status?state=…` — poll a login started by
/// `/llmux/login/start`. `{"phase":"pending"}` while the browser flow runs,
/// `{"phase":"done","account":"…"}` once injected, `{"phase":"error","error":"…"}`
/// on failure/cancel, or `404` for an unknown/expired state.
async fn login_status_endpoint(
    State(state): State<AppState>,
    axum::extract::Query(query): axum::extract::Query<LoginStatusQuery>,
) -> Response {
    let body = match state.logins.status(&query.state) {
        Some(super::login::LoginPhase::Pending) => {
            // Additive: `verification_uri`/`user_code` appear only once the
            // grok device flow mints them (docs/grok/spec.md T2, C11);
            // older clients ignore the extra fields.
            let (uri, code) = state.logins.verification(&query.state);
            match uri {
                Some(uri) => serde_json::json!({
                    "phase": "pending",
                    "verification_uri": uri,
                    "user_code": code,
                }),
                None => serde_json::json!({ "phase": "pending" }),
            }
        }
        Some(super::login::LoginPhase::Done { account }) => {
            serde_json::json!({ "phase": "done", "account": account })
        }
        Some(super::login::LoginPhase::Error { message }) => {
            serde_json::json!({ "phase": "error", "error": message })
        }
        None => return relay_error(StatusCode::NOT_FOUND, "unknown or expired login state"),
    };
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        body.to_string(),
    )
        .into_response()
}

/// `POST /llmux/login/cancel` `{"state":"…"}` — abandon an in-progress login
/// (aborts the browser/callback wait). `{"cancelled":true}` if a pending login
/// was cancelled, `{"cancelled":false}` if it was already terminal/unknown.
async fn login_cancel_endpoint(
    State(state): State<AppState>,
    body: axum::extract::Json<LoginCancelRequest>,
) -> Response {
    let cancelled = state.logins.cancel(&body.state);
    // The cancelled task is aborted before it can log its own outcome.
    if cancelled {
        tracing::info!("login cancelled");
    }
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::json!({ "ok": true, "cancelled": cancelled }).to_string(),
    )
        .into_response()
}

/// A manager's roster read can race a CLI replacement. Check the live
/// generation and the credential in the freshly merged file while holding
/// the same write lock used to apply the mutation.
#[derive(serde::Deserialize, Default)]
struct AccountGuard {
    expected_type: Option<String>,
    expected_revision: Option<String>,
}

impl AccountGuard {
    fn revision(expected_revision: Option<String>) -> Self {
        Self {
            expected_type: None,
            expected_revision,
        }
    }

    fn check(
        &self,
        state: &AppState,
        cfg: &Config,
        name: &str,
    ) -> Result<(), crate::config::ConfigError> {
        use crate::config::ConfigError::AccountConflict;
        if self.expected_type.is_none() && self.expected_revision.is_none() {
            return Ok(());
        }
        let mut rows = cfg.accounts.iter().filter(|row| row.name == name);
        let account = rows.next().ok_or(AccountConflict)?;
        if rows.next().is_some()
            || self
                .expected_type
                .as_deref()
                .is_some_and(|t| t != account.credential.kind())
        {
            return Err(AccountConflict);
        }
        if let Some(expected) = &self.expected_revision {
            let live = state
                .pool
                .fingerprint(&AccountId(name.to_string()))
                .ok_or(AccountConflict)?;
            if &live.revision() != expected
                || live.identity != crate::scheduler::credential_identity(&account.credential)
                || live.digest != crate::scheduler::credential_digest(&account.credential)
            {
                return Err(AccountConflict);
            }
        }
        Ok(())
    }
}

fn stale_account_response() -> Response {
    (
        StatusCode::CONFLICT,
        axum::Json(serde_json::json!({
            "type":"error","error":{"type":"stale","message":"account changed"}
        })),
    )
        .into_response()
}

/// Request body for `POST /llmux/remove-account`. `confirm` must be `true` —
/// a destructive delete requires explicit confirmation (matches the CLI's
/// `remove --yes` gate); the TUI supplies it via a second-key confirm.
#[derive(serde::Deserialize)]
struct RemoveAccountRequest {
    #[serde(flatten)]
    guard: AccountGuard,
    name: String,
    #[serde(default)]
    confirm: bool,
}

/// `POST /llmux/remove-account` `{"name":"...","confirm":true}` — remove an
/// account from the dashboard in BOTH local and attach mode. Same gate as
/// every route. Read-merge-write removal via [`crate::config::update_path`]
/// (preserves every other account) and a live pool reload so the change takes
/// effect with no restart. Refuses without `confirm: true` (a 400) so a
/// destructive delete is never silent.
async fn remove_account_endpoint(
    State(state): State<AppState>,
    body: axum::extract::Json<RemoveAccountRequest>,
) -> Response {
    let name = body.name.trim().to_string();
    if name.is_empty() {
        return relay_error(StatusCode::BAD_REQUEST, "name is required");
    }
    if !body.confirm {
        return relay_error(
            StatusCode::BAD_REQUEST,
            &format!("refusing to remove {name:?} without confirmation; set confirm=true"),
        );
    }

    match state.remove_account_checked(&name, &body.guard, None) {
        Ok(true) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/json")],
            serde_json::json!({ "ok": true, "name": name, "removed": true }).to_string(),
        )
            .into_response(),
        Ok(false) => relay_error(
            StatusCode::NOT_FOUND,
            &format!("account {name:?} not found"),
        ),
        Err(crate::config::ConfigError::AccountConflict) => stale_account_response(),
        Err(crate::config::ConfigError::NoConfigDir) => relay_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "config persistence disabled; cannot remove account",
        ),
        Err(err) => relay_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("config write failed: {err}"),
        ),
    }
}

#[derive(serde::Deserialize)]
struct PauseAccountRequest {
    #[serde(flatten)]
    guard: AccountGuard,
    /// Account name (real id, e.g. `claude:x@y`).
    account: String,
    /// `true` to pause (exclude from selection), `false` to resume.
    paused: bool,
}

/// `POST /llmux/pause-account` — set/clear the operator pause on one account
/// (TUI `p` in the switcher; llmux-islands context menu). Persisted to config
/// `paused_accounts` and applied to the live pool immediately.
async fn pause_account_endpoint(
    State(state): State<AppState>,
    body: axum::extract::Json<PauseAccountRequest>,
) -> Response {
    let name = body.account.trim().to_string();
    if name.is_empty() {
        return relay_error(StatusCode::BAD_REQUEST, "account is required");
    }
    match state.set_account_paused_checked(&name, body.paused, &body.guard, None) {
        Ok(true) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/json")],
            serde_json::json!({ "ok": true, "account": name, "paused": body.paused }).to_string(),
        )
            .into_response(),
        Ok(false) => relay_error(
            StatusCode::NOT_FOUND,
            &format!("account {name:?} not found"),
        ),
        Err(crate::config::ConfigError::AccountConflict) => stale_account_response(),
        Err(crate::config::ConfigError::NoConfigDir) => relay_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "config persistence disabled; cannot pause account",
        ),
        Err(err) => relay_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("config write failed: {err}"),
        ),
    }
}

#[derive(serde::Deserialize)]
struct AccountLimitsRequest {
    account: String,
    /// Fractions 0..=1; absent field = no override for that window. Both
    /// absent = clear the account's overrides entirely. A `five_hour_max` from
    /// an older client (the retired 5h ceiling) is ignored.
    seven_day_max: Option<f64>,
    fable_weekly_max: Option<f64>,
}

/// `POST /llmux/account-limits` — set/clear per-account utilization ceilings
/// (TUI `L` in the switcher). Values are fractions 0..=1.
async fn account_limits_endpoint(
    State(state): State<AppState>,
    body: axum::extract::Json<AccountLimitsRequest>,
) -> Response {
    let name = body.account.trim().to_string();
    if name.is_empty() {
        return relay_error(StatusCode::BAD_REQUEST, "account is required");
    }
    for (label, v) in [
        ("seven_day_max", body.seven_day_max),
        ("fable_weekly_max", body.fable_weekly_max),
    ] {
        if let Some(v) = v {
            if !(0.0..=1.0).contains(&v) {
                return relay_error(
                    StatusCode::BAD_REQUEST,
                    &format!("{label} must be a fraction in 0..=1 (got {v})"),
                );
            }
        }
    }
    let limits = crate::config::AccountLimits {
        seven_day_max: body.seven_day_max,
        fable_weekly_max: body.fable_weekly_max,
    };
    match state.set_account_limits(&name, limits) {
        Ok(true) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/json")],
            serde_json::json!({ "ok": true, "account": name }).to_string(),
        )
            .into_response(),
        Ok(false) => relay_error(
            StatusCode::NOT_FOUND,
            &format!("account {name:?} not found"),
        ),
        Err(crate::config::ConfigError::NoConfigDir) => relay_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "config persistence disabled; cannot set limits",
        ),
        Err(err) => relay_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("config write failed: {err}"),
        ),
    }
}

/// A pool write's JSON body as extracted, rejection included: a body that
/// does not parse gets a 400 with a plain reason, not the extractor's own
/// status (422 for a wrong field type).
type PoolBody<T> = Result<axum::extract::Json<T>, axum::extract::rejection::JsonRejection>;

/// The parsed body, or the reason it did not parse.
fn pool_body<T>(body: PoolBody<T>) -> Result<T, String> {
    body.map(|axum::extract::Json(body)| body)
        .map_err(|rejection| rejection.body_text())
}

/// The answer to a pool write: `200 {ok: true, entry}`, or the error.
fn pool_write_response<T>(
    result: Result<T, PoolAdminError>,
    entry: impl FnOnce(T) -> serde_json::Value,
) -> Response {
    match result {
        Ok(value) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/json")],
            serde_json::json!({ "ok": true, "entry": entry(value) }).to_string(),
        )
            .into_response(),
        Err(PoolAdminError::Config(crate::config::ConfigError::AccountConflict)) => {
            stale_account_response()
        }
        Err(PoolAdminError::Invalid(reason)) => relay_error(StatusCode::BAD_REQUEST, &reason),
        Err(PoolAdminError::Config(crate::config::ConfigError::NoConfigDir)) => relay_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "config persistence disabled; cannot change pools",
        ),
        Err(PoolAdminError::Config(err)) => relay_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("config write failed: {err}"),
        ),
    }
}

#[derive(serde::Deserialize)]
struct PoolAssignRequest {
    #[serde(flatten)]
    guard: AccountGuard,
    /// Account name (as in `/llmux/status`).
    account: String,
    /// `shared`, `key:<live key id>`, or a named pool.
    pool: String,
    /// `"reset"`, epoch seconds, or absent / `null` for no end. Loosely
    /// typed so a bad value gets a plain 400.
    #[serde(default)]
    until: Option<serde_json::Value>,
}

/// `POST /llmux/pools/assign` `{account, pool, until?}` — move a subscription
/// into a pool (`.prd/28` trace T2): persisted to config `account_pools`
/// (`shared` removes the entry) and applied live, no restart.
async fn pools_assign_endpoint(
    State(state): State<AppState>,
    body: PoolBody<PoolAssignRequest>,
) -> Response {
    let body = match pool_body(body) {
        Ok(body) => body,
        Err(reason) => return relay_error(StatusCode::BAD_REQUEST, &reason),
    };
    let (account, pool) = (body.account.trim(), body.pool.trim());
    if account.is_empty() || pool.is_empty() {
        return relay_error(StatusCode::BAD_REQUEST, "account and pool are required");
    }
    let until = match pool_admin::parse_until(body.until.as_ref()) {
        Ok(until) => until,
        Err(reason) => return relay_error(StatusCode::BAD_REQUEST, &reason),
    };
    pool_write_response(
        state.assign_pool_checked(account, pool, until, &body.guard, None),
        |assigned| assigned.to_json(),
    )
}

#[derive(serde::Deserialize)]
struct PoolUpsertRequest {
    #[serde(default)]
    create_only: bool,
    name: String,
    /// `default` / `round-robin`; absent / `null` follows the global mode.
    #[serde(default)]
    mode: Option<String>,
}

/// `POST /llmux/pools` `{name, mode?}` — create a named pool, or replace its
/// mode. The entry carries `created`.
async fn pools_upsert_endpoint(
    State(state): State<AppState>,
    body: PoolBody<PoolUpsertRequest>,
) -> Response {
    let body = match pool_body(body) {
        Ok(body) => body,
        Err(reason) => return relay_error(StatusCode::BAD_REQUEST, &reason),
    };
    let mode = match pool_admin::parse_mode(body.mode.as_deref()) {
        Ok(mode) => mode,
        Err(reason) => return relay_error(StatusCode::BAD_REQUEST, &reason),
    };
    let name = body.name.trim();
    let result = state.upsert_pool_checked(name, mode, body.create_only);
    if body.create_only && matches!(result, Ok(false)) {
        return (
            StatusCode::CONFLICT,
            axum::Json(serde_json::json!({
                "type":"error","error":{"type":"duplicate","message":"pool already exists"}
            })),
        )
            .into_response();
    }
    pool_write_response(result, |created| {
        serde_json::json!({
            "name": name,
            "mode": mode.map(|m| m.label()),
            "created": created,
        })
    })
}

#[derive(serde::Deserialize)]
struct PoolModeRequest {
    /// A named pool or `key:<live key id>`; `shared` is refused.
    pool: String,
    /// `default` / `round-robin`; absent / `null` follows the global mode.
    #[serde(default)]
    mode: Option<String>,
}

/// `POST /llmux/pools/mode` `{pool, mode}` — the selection mode of a named
/// pool or of a key's own `key:<id>` pool (`.prd/28` rule 4); `null` = the
/// pool follows `scheduler.mode` again. The entry is `{pool, mode}`.
async fn pools_mode_endpoint(
    State(state): State<AppState>,
    body: PoolBody<PoolModeRequest>,
) -> Response {
    let body = match pool_body(body) {
        Ok(body) => body,
        Err(reason) => return relay_error(StatusCode::BAD_REQUEST, &reason),
    };
    let mode = match pool_admin::parse_mode(body.mode.as_deref()) {
        Ok(mode) => mode,
        Err(reason) => return relay_error(StatusCode::BAD_REQUEST, &reason),
    };
    let pool = body.pool.trim();
    if pool.is_empty() {
        return relay_error(StatusCode::BAD_REQUEST, "pool is required");
    }
    pool_write_response(
        state.set_pool_mode(pool, mode),
        |mode| serde_json::json!({ "pool": pool, "mode": mode.map(|m| m.label()) }),
    )
}

#[derive(serde::Deserialize)]
struct PoolRemoveRequest {
    name: String,
}

/// `POST /llmux/pools/remove` `{name}` — delete a named pool; refused (400)
/// while an account is in it or a key order or `default_pools` lists it.
async fn pools_remove_endpoint(
    State(state): State<AppState>,
    body: PoolBody<PoolRemoveRequest>,
) -> Response {
    let body = match pool_body(body) {
        Ok(body) => body,
        Err(reason) => return relay_error(StatusCode::BAD_REQUEST, &reason),
    };
    let name = body.name.trim();
    pool_write_response(
        state.remove_pool(name),
        |()| serde_json::json!({ "name": name, "removed": true }),
    )
}

#[derive(serde::Deserialize)]
struct PoolDefaultRequest {
    pools: Vec<String>,
}

/// `POST /llmux/pools/default` `{pools: [...]}` — the extra pools of keys
/// with no order of their own and of keyless / legacy callers. `[]` clears.
async fn pools_default_endpoint(
    State(state): State<AppState>,
    body: PoolBody<PoolDefaultRequest>,
) -> Response {
    let body = match pool_body(body) {
        Ok(body) => body,
        Err(reason) => return relay_error(StatusCode::BAD_REQUEST, &reason),
    };
    pool_write_response(
        state.set_default_pools(&body.pools),
        |order| serde_json::json!({ "default_pools": order }),
    )
}

#[derive(serde::Deserialize)]
struct KeyPoolsRequest {
    id: String,
    /// The key's extra pools in order; `[]` = none, absent / `null` = remove
    /// the key's entry so it follows `default_pools`.
    #[serde(default)]
    pools: Option<Vec<String>>,
}

/// `POST /llmux/keys/pools` `{id, pools}` — a live key's extra pools,
/// walked after its own `key:<id>` pool and before `shared`.
async fn keys_pools_endpoint(
    State(state): State<AppState>,
    body: PoolBody<KeyPoolsRequest>,
) -> Response {
    let body = match pool_body(body) {
        Ok(body) => body,
        Err(reason) => return relay_error(StatusCode::BAD_REQUEST, &reason),
    };
    let id = body.id.trim();
    pool_write_response(
        state.set_key_pools(id, body.pools.as_deref()),
        |order| serde_json::json!({ "id": id, "pools": order }),
    )
}

/// The furthest save mode may reach. A weekly window is 7 days, so a cutoff
/// past a week holds nothing; a month catches an epoch sent in milliseconds.
const SAVE_MODE_MAX_AHEAD_SECS: u64 = 30 * 86_400;

#[derive(serde::Deserialize)]
struct SaveModeRequest {
    /// Cutoff, epoch seconds; `null` / absent turns save mode off.
    #[serde(default)]
    until: Option<u64>,
}

/// The save mode block of `/llmux/status` and the save-mode ack: the cutoff,
/// whether it is still ahead, and how many accounts it holds right now.
fn save_mode_json(
    snapshot: &PoolSnapshot,
    params: &SelectParams,
    now: SystemTime,
) -> serde_json::Value {
    let held = snapshot
        .accounts
        .iter()
        .filter(|a| crate::scheduler::select::save_held(a, params, now))
        .count();
    serde_json::json!({
        "until": params.save_until.map(epoch_secs),
        "active": params.save_until.is_some_and(|until| until > now),
        "held": held,
    })
}

/// `POST /llmux/save-mode` `{"until": <epoch secs> | null}` — save mode: until
/// the cutoff, only accounts whose weekly quota resets by then serve; the rest
/// are held like a pause (config `scheduler.save_until`, live + persisted).
async fn save_mode_endpoint(
    State(state): State<AppState>,
    body: axum::extract::Json<SaveModeRequest>,
) -> Response {
    let now = SystemTime::now();
    if let Some(until) = body.until {
        let now_secs = epoch_secs(now);
        if until <= now_secs {
            return relay_error(StatusCode::BAD_REQUEST, "until must be in the future");
        }
        if until - now_secs > SAVE_MODE_MAX_AHEAD_SECS {
            return relay_error(
                StatusCode::BAD_REQUEST,
                "until must be within 30 days (epoch seconds, not milliseconds)",
            );
        }
    }
    match state.set_save_until(body.until) {
        Ok(()) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/json")],
            serde_json::json!({
                "ok": true,
                "save_mode": save_mode_json(&state.pool.snapshot(), &state.select_params(), now),
            })
            .to_string(),
        )
            .into_response(),
        Err(err) => relay_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("config write failed: {err}"),
        ),
    }
}

#[derive(serde::Deserialize)]
struct SchedulerModeRequest {
    /// `"default"` or `"round-robin"`.
    mode: crate::config::SchedulerMode,
}

/// `POST /llmux/reset-usage` (issue #115) — force every account's usage
/// windows, scoped limits and cooldowns back to COLD. For the operator case
/// where the provider reset quota server-side: the in-memory gauges keep
/// overstating utilization until they age out, so the scheduler re-learns
/// from fresh polls/response headers instead. In-memory only — nothing is
/// persisted, and health/pause/ceilings are untouched.
async fn reset_usage_endpoint(State(state): State<AppState>) -> Response {
    let accounts = state.pool.reset_usage();
    tracing::info!(accounts, "usage force-reset to cold (operator command)");
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::json!({ "ok": true, "accounts": accounts }).to_string(),
    )
        .into_response()
}

/// `POST /llmux/scheduler-mode` — flip the selection algorithm live (TUI `S`;
/// persisted to config `scheduler.mode`).
async fn scheduler_mode_endpoint(
    State(state): State<AppState>,
    body: axum::extract::Json<SchedulerModeRequest>,
) -> Response {
    match state.set_scheduler_mode(body.mode) {
        Ok(mode) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/json")],
            serde_json::json!({ "ok": true, "mode": mode.label() }).to_string(),
        )
            .into_response(),
        Err(err) => relay_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("config write failed: {err}"),
        ),
    }
}

#[derive(serde::Deserialize)]
struct EventsRequest {
    /// REMOVE directive: `{ "remove": "<id>" }` deletes the banner with that
    /// `id` (idempotent). When present, the upsert fields below are ignored.
    #[serde(default)]
    remove: Option<String>,
    /// Stable identifier / upsert key (required to upsert).
    #[serde(default)]
    id: Option<String>,
    /// Window start — RFC3339-with-offset or compact `YYYYMMDDHHMM` (local).
    #[serde(default)]
    from: Option<String>,
    /// Window end — same two forms as `from`; must parse strictly after it.
    #[serde(default)]
    to: Option<String>,
    /// Rendered banner text.
    #[serde(default)]
    content: Option<String>,
}

/// Build the shared `{ "ok": true, "events": [...] }` 200 response.
fn ok_events(events: Vec<crate::config::EventBanner>) -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::json!({ "ok": true, "events": events }).to_string(),
    )
        .into_response()
}

/// `POST /llmux/events` — upsert or remove ONE top-of-dashboard event banner
/// (config `events`). The banner is display-only; this is the operator API that
/// replaces hand-editing `events` in `~/.config/llmux.json`. Body conventions
/// (matching the flat POST+JSON idiom of the other `/llmux/*` mutations):
///   - `{ "id", "from", "to", "content" }` → IDEMPOTENT upsert by `id` (same
///     id replaces that entry, a new id appends; an identical payload is a
///     no-op that still returns 200).
///   - `{ "remove": "<id>" }` → remove that banner by id (idempotent).
///
/// Both branches echo the stored list. Upsert validation: non-empty `id` and
/// `content`; `from`/`to` each parse via [`crate::event::parse_event_time`]
/// (the SAME parser the banner renders with, so an unparseable timestamp is
/// rejected here rather than silently rendering no banner later); `from` must
/// be strictly earlier than `to`. Persisted read-merge-write via
/// [`AppState::upsert_event`] / [`AppState::remove_event`].
async fn events_endpoint(
    State(state): State<AppState>,
    body: axum::extract::Json<EventsRequest>,
) -> Response {
    let req = body.0;

    // Remove branch: `{ "remove": "<id>" }`.
    if let Some(id) = req.remove {
        let id = id.trim();
        if id.is_empty() {
            return relay_error(StatusCode::BAD_REQUEST, "remove must be a non-empty id");
        }
        return match state.remove_event(id) {
            Ok(stored) => ok_events(stored),
            Err(crate::config::ConfigError::NoConfigDir) => relay_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "config persistence disabled; cannot remove event",
            ),
            Err(err) => relay_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("config write failed: {err}"),
            ),
        };
    }

    // Upsert branch: all four fields required.
    let (Some(id), Some(from), Some(to), Some(content)) = (req.id, req.from, req.to, req.content)
    else {
        return relay_error(
            StatusCode::BAD_REQUEST,
            "id, from, to and content are required to upsert an event \
             (or send {\"remove\": \"<id>\"} to remove one)",
        );
    };
    let (id, from, to, content) = (id.trim(), from.trim(), to.trim(), content.trim());
    if id.is_empty() {
        return relay_error(StatusCode::BAD_REQUEST, "id must be non-empty");
    }
    if content.is_empty() {
        return relay_error(StatusCode::BAD_REQUEST, "content must be non-empty");
    }
    let Some(from_at) = crate::event::parse_event_time(from) else {
        return relay_error(
            StatusCode::BAD_REQUEST,
            &format!(
                "from must be an RFC3339 timestamp with an explicit offset or a \
                 compact YYYYMMDDHHMM local time; could not parse {from:?}"
            ),
        );
    };
    let Some(to_at) = crate::event::parse_event_time(to) else {
        return relay_error(
            StatusCode::BAD_REQUEST,
            &format!(
                "to must be an RFC3339 timestamp with an explicit offset or a \
                 compact YYYYMMDDHHMM local time; could not parse {to:?}"
            ),
        );
    };
    if from_at >= to_at {
        return relay_error(StatusCode::BAD_REQUEST, "from must be earlier than to");
    }
    let banner = crate::config::EventBanner {
        id: id.to_string(),
        from: from.to_string(),
        to: to.to_string(),
        content: content.to_string(),
    };
    match state.upsert_event(banner) {
        Ok(stored) => ok_events(stored),
        Err(crate::config::ConfigError::NoConfigDir) => relay_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "config persistence disabled; cannot set event",
        ),
        Err(err) => relay_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("config write failed: {err}"),
        ),
    }
}

/// `POST /llmux/shutdown` — graceful server exit (same loopback /
/// proxy-api-key rules as every route, via the shared middleware). The 200
/// is delivered before the process exits: hyper's graceful shutdown stops
/// accepting new connections and completes in-flight responses first.
async fn shutdown(State(state): State<AppState>) -> Response {
    tracing::info!("shutdown requested via /llmux/shutdown");
    state.shutdown.notify_one();
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        r#"{"ok":true}"#.to_string(),
    )
        .into_response()
}

/// `POST /v1/oauth/token` relayed RAW to upstream — Claude Code's own token
/// refresh passes through untouched (no auth rewrite, no account lease;
/// intercepting client refreshes would cause token-rotation conflicts).
/// Like the Node reference, only `content-type` / `accept` / `user-agent`
/// travel upstream.
async fn oauth_token_relay(State(state): State<AppState>, req: axum::extract::Request) -> Response {
    let (parts, body) = req.into_parts();
    let body = match axum::body::to_bytes(body, state.config.proxy.max_request_bytes).await {
        Ok(body) => body,
        Err(err) => {
            // Same ingress cap as the main forward path: an over-cap body is
            // rejected 413 before buffering; a genuine read failure stays 400.
            if forward::is_length_limit_error(&err) {
                return relay_error(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    &format!(
                        "request body exceeds the {}-byte limit",
                        state.config.proxy.max_request_bytes
                    ),
                );
            }
            return relay_error(StatusCode::BAD_REQUEST, &format!("body read failed: {err}"));
        }
    };
    let path_query = parts
        .uri
        .path_and_query()
        .map(|pq| pq.as_str().to_string())
        .unwrap_or_else(|| parts.uri.path().to_string());
    let url = format!(
        "{}{}",
        state.config.upstream.trim_end_matches('/'),
        path_query
    );
    let mut builder = state.client.post(url);
    for name in [header::CONTENT_TYPE, header::ACCEPT, header::USER_AGENT] {
        if let Some(value) = parts.headers.get(&name) {
            builder = builder.header(name, value);
        }
    }
    if !body.is_empty() {
        builder = builder.body(body);
    }
    let upstream = match builder.send().await {
        Ok(response) => response,
        Err(err) => {
            tracing::warn!(error = %err, "oauth token relay failed");
            return relay_error(StatusCode::BAD_GATEWAY, "Upstream unreachable");
        }
    };
    let status = upstream.status();
    let mut headers = upstream.headers().clone();
    for name in ["transfer-encoding", "connection", "content-length"] {
        headers.remove(name);
    }
    let bytes = match upstream.bytes().await {
        Ok(bytes) => bytes,
        Err(err) => {
            tracing::warn!(error = %err, "oauth token relay body failed");
            return relay_error(StatusCode::BAD_GATEWAY, "Upstream body read failed");
        }
    };
    let mut response = Response::new(axum::body::Body::from(bytes));
    *response.status_mut() = status;
    *response.headers_mut() = headers;
    response
}

fn relay_error(status: StatusCode, message: &str) -> Response {
    let body = serde_json::json!({
        "type": "error",
        "error": { "type": "proxy_error", "message": message },
    });
    let mut response = Response::new(axum::body::Body::from(body.to_string()));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    response
}

/// Catch-all: buffer, lease, rewrite, forward upstream, stream back
/// (see `forward`).
async fn forward_any(State(state): State<AppState>, req: axum::extract::Request) -> Response {
    forward::forward(&state, req).await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #225: the keys-usage day export (its own loop, independent of raw-io
    /// sealing) writes finished days once per local day and honours stop.
    #[test]
    fn usage_archive_maintenance_exports_once_per_day_and_honours_stop() {
        let dir = std::env::temp_dir().join(format!(
            "llmux-usage-cycle-{}-{}",
            std::process::id(),
            ulid::Ulid::new()
        ));
        std::fs::create_dir_all(&dir).expect("dir");
        let usage = dir.join("usage.sqlite3");
        drop(crate::key_usage::UsageDb::open(&usage).expect("usage db (WAL)"));
        let past = crate::proxy::raw_io::now_ms() - 3 * 86_400_000;
        let insert = |key: &str| {
            rusqlite::Connection::open(&usage)
                .expect("open")
                .execute(
                    "INSERT INTO usage (event_key, ts_ms, tenant, status) VALUES (?1, ?2, 't', 200)",
                    rusqlite::params![key, past as i64],
                )
                .expect("row");
        };
        insert("k1");
        let archive = crate::proxy::usage_archive::archive_dir_for(&usage);
        let day = crate::proxy::raw_store::day_of(past);
        let last_day = Mutex::new(None);

        assert!(usage_archive_maintenance(Some(&usage), &last_day, &|| true).is_empty());
        assert!(!archive.join(format!("usage-{day}.jsonl.zst")).exists());
        assert!(
            last_day.lock().expect("lock").is_none(),
            "stop is not a finished run"
        );

        let notes = usage_archive_maintenance(Some(&usage), &last_day, &|| false);
        assert!(
            archive.join(format!("usage-{day}.jsonl.zst")).exists(),
            "notes: {notes:?}"
        );
        // Same local day: not re-run (a late row waits for tomorrow's run).
        insert("k2");
        assert!(usage_archive_maintenance(Some(&usage), &last_day, &|| false).is_empty());
        assert!(!archive.join(format!("usage-{day}.1.jsonl.zst")).exists());
        let _ = std::fs::remove_dir_all(dir);
    }
    use crate::config::{AccountConfig, AccountCredential};
    use crate::scheduler::headers::{ParsedRateLimitHeaders, WindowReading};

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
                api_key: format!("sk-ant-api03-{name}"),
            },
        }
    }

    /// Shutdown must stop the background loops, not just stop accepting
    /// connections: a daemon draining a connection that never closes keeps
    /// refreshing tokens its successor now owns (shared host 2026-09-10..21). One
    /// `stop_all` aborts every abortable loop AND flips the refresh stop flag.
    #[tokio::test]
    async fn background_tasks_stop_all_stops_every_loop() {
        let poller_like = tokio::spawn(async {
            let mut interval = tokio::time::interval(Duration::from_millis(10));
            loop {
                interval.tick().await;
            }
        });
        let sweep_like = tokio::spawn(std::future::pending::<()>());
        let (refresh_stop, mut refresh_stop_rx) = tokio::sync::watch::channel(false);
        let tasks = BackgroundTasks {
            abortable: vec![poller_like.abort_handle(), sweep_like.abort_handle()],
            refresh_stop,
        };

        tasks.stop_all();

        let poller_err = poller_like.await.expect_err("poller loop was aborted");
        assert!(poller_err.is_cancelled(), "{poller_err:?}");
        let sweep_err = sweep_like.await.expect_err("sweep loop was aborted");
        assert!(sweep_err.is_cancelled(), "{sweep_err:?}");
        assert!(refresh_stop_rx.has_changed().unwrap() && *refresh_stop_rx.borrow_and_update());
        // Idempotent: the post-serve call repeats it unconditionally.
        tasks.stop_all();
    }

    /// The refresh loop is stopped cooperatively: a pass that is IN FLIGHT when
    /// shutdown lands runs to its end (provider rotation → pool CAS → config
    /// persist is one unit), then the loop exits without starting another
    /// pass. Deterministic: the period is long enough that only the immediate
    /// first tick fires, and completion is observed via counters.
    #[tokio::test]
    async fn run_until_stopped_finishes_the_in_flight_pass_then_exits() {
        let started = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let finished = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let mut entered_tx = Some(entered_tx);
        let mut release_rx = Some(release_rx);
        let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        let (s, f) = (Arc::clone(&started), Arc::clone(&finished));
        let loop_task = tokio::spawn(run_until_stopped(
            Duration::from_secs(3600),
            stop_rx,
            move || {
                s.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let f = Arc::clone(&f);
                let entered = entered_tx.take();
                let release = release_rx.take();
                async move {
                    if let Some(entered) = entered {
                        let _ = entered.send(());
                    }
                    if let Some(release) = release {
                        let _ = release.await;
                    }
                    f.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
            },
        ));

        // The first (immediate) tick has started a pass and is parked inside it.
        entered_rx.await.unwrap();
        assert_eq!(finished.load(std::sync::atomic::Ordering::SeqCst), 0);
        // Shutdown lands mid-pass ...
        stop_tx.send_replace(true);
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!loop_task.is_finished(), "must not exit mid-pass");
        // ... the pass is allowed to finish, and then the loop exits by itself.
        release_tx.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(2), loop_task)
            .await
            .expect("loop exits after the in-flight pass")
            .unwrap();
        assert_eq!(started.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(finished.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// Stop while idle (between passes) returns promptly without running
    /// another pass, and a dropped sender counts as stop.
    #[tokio::test]
    async fn run_until_stopped_returns_promptly_when_idle() {
        let passes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        let p = Arc::clone(&passes);
        let loop_task = tokio::spawn(run_until_stopped(
            Duration::from_secs(3600),
            stop_rx,
            move || {
                p.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async {}
            },
        ));
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(passes.load(std::sync::atomic::Ordering::SeqCst), 1);
        drop(stop_tx);
        tokio::time::timeout(Duration::from_secs(2), loop_task)
            .await
            .expect("loop exits when the stop sender is dropped")
            .unwrap();
        assert_eq!(passes.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// The race the review caught: stop already set AND a tick ready in the
    /// same poll (the interval's first tick is always ready). An unbiased
    /// select could take the tick and start a pass after shutdown. With stop
    /// set before the loop even starts, ZERO passes may run. Repeated so a
    /// lucky branch order cannot hide a regression.
    #[tokio::test]
    async fn run_until_stopped_never_starts_a_pass_once_stop_is_set() {
        for _ in 0..50 {
            let passes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let (stop_tx, stop_rx) = tokio::sync::watch::channel(true);
            let p = Arc::clone(&passes);
            let loop_task = tokio::spawn(run_until_stopped(
                Duration::from_millis(1),
                stop_rx,
                move || {
                    p.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    async {}
                },
            ));
            tokio::time::timeout(Duration::from_secs(2), loop_task)
                .await
                .expect("loop exits at once")
                .unwrap();
            assert_eq!(passes.load(std::sync::atomic::Ordering::SeqCst), 0);
            drop(stop_tx);
        }
    }

    /// Same contract from the other side: stop lands while the loop is idle
    /// with a tick due imminently; the loop must not run that tick's pass.
    #[tokio::test]
    async fn run_until_stopped_drops_a_tick_that_races_the_stop() {
        for _ in 0..20 {
            let passes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
            let p = Arc::clone(&passes);
            let loop_task = tokio::spawn(run_until_stopped(
                Duration::from_millis(5),
                stop_rx,
                move || {
                    p.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    async {}
                },
            ));
            // First (immediate) pass runs; then stop lands right as the next
            // tick becomes due.
            tokio::time::sleep(Duration::from_millis(5)).await;
            stop_tx.send_replace(true);
            let after_stop = passes.load(std::sync::atomic::Ordering::SeqCst);
            tokio::time::timeout(Duration::from_secs(2), loop_task)
                .await
                .expect("loop exits")
                .unwrap();
            // Whatever ran before the stop is fine; nothing may START after it
            // except a pass that was already in flight (there is none here —
            // the pass body is synchronous).
            assert_eq!(passes.load(std::sync::atomic::Ordering::SeqCst), after_stop);
        }
    }

    /// The env override is what lets the CLI test drive the deadline path;
    /// junk falls back to the compiled default rather than to "no deadline".
    #[test]
    fn shutdown_drain_deadline_honours_a_positive_override_only() {
        assert_eq!(parse_drain_deadline(Some("1")), Duration::from_secs(1));
        assert_eq!(parse_drain_deadline(Some(" 45 ")), Duration::from_secs(45));
        assert_eq!(parse_drain_deadline(Some("0")), SHUTDOWN_DRAIN_DEADLINE);
        assert_eq!(parse_drain_deadline(Some("soon")), SHUTDOWN_DRAIN_DEADLINE);
        assert_eq!(parse_drain_deadline(None), SHUTDOWN_DRAIN_DEADLINE);
        // And the real function with the variable unset in this process.
        if std::env::var_os(SHUTDOWN_DRAIN_DEADLINE_ENV).is_none() {
            assert_eq!(shutdown_drain_deadline(), SHUTDOWN_DRAIN_DEADLINE);
        }
    }

    #[test]
    fn scope_split_control_vs_data() {
        // Control plane = /llmux/* management + dashboard/status reads.
        assert!(is_control_plane("/llmux/keys"));
        assert!(is_control_plane("/llmux/keys/new"));
        assert!(is_control_plane("/llmux/dashboard"));
        assert!(is_control_plane("/llmux/status"));
        assert!(is_control_plane("/llmux/shutdown"));
        assert!(is_control_plane("/llmux/remove-account"));
        // Pool writes (`.prd/28`) are admin-only like every other mutation.
        for path in [
            "/llmux/pools",
            "/llmux/pools/assign",
            "/llmux/pools/mode",
            "/llmux/pools/remove",
            "/llmux/pools/default",
            "/llmux/keys/pools",
        ] {
            assert!(is_control_plane(path), "{path}");
        }
        // Data plane = forwarding + the model catalog + the root ping.
        assert!(!is_control_plane("/v1/messages"));
        assert!(!is_control_plane("/models"));
        assert!(!is_control_plane("/llmux/models"));
        assert!(!is_control_plane("/"));
    }

    /// Review P2-a: the view never pairs a pool snapshot with a routing it
    /// was not read under — a routing swap between the two reads makes the
    /// snapshot be read again, after it.
    #[test]
    fn me_rereads_the_snapshot_after_a_routing_swap() {
        let (before, after) = (Arc::new("old order"), Arc::new("new order"));
        let routing_reads = std::cell::Cell::new(0);
        let snapshot_reads = std::cell::Cell::new(0);
        // The routing swaps after its first read (a pool write lands between
        // the reads); snapshot `n` is the n-th one taken.
        let (routing, snapshot) = routing_and_snapshot(
            || {
                routing_reads.set(routing_reads.get() + 1);
                if routing_reads.get() == 1 {
                    before.clone()
                } else {
                    after.clone()
                }
            },
            || {
                snapshot_reads.set(snapshot_reads.get() + 1);
                snapshot_reads.get()
            },
        );
        assert!(Arc::ptr_eq(&routing, &after));
        assert_eq!(snapshot, 2, "taken again under the new routing");
        // No swap: one snapshot.
        snapshot_reads.set(0);
        let (routing, snapshot) = routing_and_snapshot(
            || before.clone(),
            || {
                snapshot_reads.set(snapshot_reads.get() + 1);
                snapshot_reads.get()
            },
        );
        assert!(Arc::ptr_eq(&routing, &before));
        assert_eq!(snapshot, 1);
    }

    /// Review (consistency): `/llmux/me` takes the routing and the pool
    /// snapshot while holding the config write lock, which every in-process
    /// pool write holds from its read through the live apply (membership,
    /// then the routing swap) — so the pair is all of a write or none of it.
    /// Each read asserts the lock from inside: no threads, no sleeps.
    #[test]
    fn me_reads_routing_and_snapshot_under_the_config_write_lock() {
        let routing = Arc::new("order");
        let mut held = Vec::new();
        let held_cell = std::cell::RefCell::new(&mut held);
        let (_, snapshot) = read_locked(
            || {
                held_cell
                    .borrow_mut()
                    .push(crate::config::write_lock_is_held());
                routing.clone()
            },
            || {
                held_cell
                    .borrow_mut()
                    .push(crate::config::write_lock_is_held());
                "snapshot"
            },
        );
        assert_eq!(snapshot, "snapshot");
        assert_eq!(held, [true, true, true], "routing, snapshot, routing");
    }

    /// `.prd/28` T4: `/llmux/me` stays control plane (a retired secret is
    /// refused there like everywhere on it), and only its exact `GET` is the
    /// key holder's view — no other method, no sub-path, no prefix match.
    #[test]
    fn key_holder_view_is_exactly_get_llmux_me() {
        use http::Method;
        assert!(is_control_plane("/llmux/me"));
        assert!(is_key_holder_view(&Method::GET, "/llmux/me"));
        for method in [Method::POST, Method::PUT, Method::DELETE, Method::HEAD] {
            assert!(!is_key_holder_view(&method, "/llmux/me"), "{method}");
        }
        for path in [
            "/llmux/me/",
            "/llmux/me/x",
            "/llmux/meta",
            "/llmux/status",
            "/llmux/keys",
            "/llmux",
        ] {
            assert!(!is_key_holder_view(&Method::GET, path), "{path}");
        }
    }

    #[test]
    fn tenant_resolution_matrix() {
        use crate::proxy::keys::{KeyRegistry, Resolution, Tenant};
        // Legacy shared key + no issued keys: loopback keyless = local (data
        // only), remote keyless = denied, legacy key = admin from anywhere.
        let mut config = Config::default();
        config.proxy.api_key = Some("lm-secret".into());
        let reg = KeyRegistry::from_config(&config);
        assert_eq!(
            reg.resolve(None, true),
            Resolution::Allowed(Tenant::local())
        );
        assert_eq!(reg.resolve(None, false), Resolution::Denied);
        assert_eq!(reg.resolve(Some("wrong"), false), Resolution::Denied);
        match reg.resolve(Some("lm-secret"), false) {
            Resolution::Allowed(t) => assert!(t.admin && t.id == "legacy"),
            other => panic!("expected legacy admin, got {other:?}"),
        }
        // Keyless remote stays denied even with NO key configured at all —
        // keyless is loopback-only (issue #22 P0-B fix; old `None => true`
        // behavior is gone deliberately).
        let reg = KeyRegistry::from_config(&Config::default());
        assert_eq!(reg.resolve(None, false), Resolution::Denied);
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

    #[test]
    fn next_request_id_is_one_based_and_ascending() {
        let config = Config {
            accounts: vec![oauth_account("a")],
            ..Default::default()
        };
        let pool = AccountPool::new(&config.accounts);
        let state = AppState::new(config, pool, None, None).expect("state");
        // The first request must be id 1, not 0: the codex trace, the request
        // log, and the dashboard feed all key off this id, and a 0 surfaced as
        // `"id":0` on every trace line in a single-request session.
        assert_eq!(state.next_request_id(), 1, "first activity id is 1, not 0");
        assert_eq!(state.next_request_id(), 2);
        assert_eq!(state.next_request_id(), 3);
    }

    #[test]
    fn status_json_shape_covers_name_type_status_windows_and_totals() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let pool = AccountPool::new(&[oauth_account("a"), apikey_account("k")]);
        pool.evaluate(None, &params(), now);
        pool.record_headers(
            &AccountId("a".into()),
            &ParsedRateLimitHeaders {
                seven_day: Some(WindowReading {
                    utilization: 0.42,
                    resets_at: now + Duration::from_secs(86_400),
                }),
                ..Default::default()
            },
            now,
        );
        pool.record_429(&AccountId("k".into()), Some(Duration::from_secs(120)), now);
        let totals = UsageTotals::default();
        totals.record(&AccountId("a".into()), 3, 100, 50);

        let meta = ServerMeta {
            pid: 4321,
            uptime_secs: 7980,
            port: 3456,
            email_anonymous: false,
            usage_controls: Default::default(),
            plans: Default::default(),
            routing_enabled: true,
            key_names: Default::default(),
        };
        let doc = status_json(&pool.snapshot(), &totals, &params(), now, &meta);

        assert_eq!(doc["current"], "a");
        assert!(doc["version"]
            .as_str()
            .expect("version string")
            .starts_with("llmux "));
        assert_eq!(doc["pid"], 4321);
        assert_eq!(doc["uptime_secs"], 7980);
        assert_eq!(doc["port"], 3456);
        assert_eq!(doc["email_anonymous"], false, "live setting surfaced (E2)");
        let accounts = doc["accounts"].as_array().expect("accounts array");
        assert_eq!(accounts.len(), 2);

        let a = &accounts[0];
        assert_eq!(a["name"], "a");
        assert_eq!(a["type"], "oauth");
        assert_eq!(a["group"], "claude");
        assert_eq!(a["status"], "active");
        assert_eq!(a["order"], 1);
        assert_eq!(a["blocked"], serde_json::Value::Null);
        assert!((a["seven_day"]["utilization"].as_f64().expect("util") - 0.42).abs() < 1e-9);
        assert_eq!(a["seven_day"]["resets_at"], 1_000_000 + 86_400);
        assert_eq!(a["seven_day"]["resets_in_secs"], 86_400);
        assert!(
            a.get("five_hour").is_none(),
            "no 5h window on the wire: {a}"
        );
        assert_eq!(a["totals"]["requests"], 3);
        assert_eq!(a["totals"]["input_tokens"], 100);
        assert_eq!(a["totals"]["output_tokens"], 50);
        assert_eq!(a["in_flight"], 0);

        let k = &accounts[1];
        assert_eq!(k["type"], "apikey");
        assert_eq!(k["group"], "claude");
        assert_eq!(k["status"], "cooldown");
        assert_eq!(k["order"], 2);
        assert_eq!(k["blocked"], "cooldown 2m00s");
        assert_eq!(k["cooldown_until"], 1_000_000 + 120);
        assert_eq!(
            k["seven_day"],
            serde_json::Value::Null,
            "cold window is null"
        );
        assert_eq!(k["totals"]["requests"], 0);
    }

    #[test]
    fn status_json_surfaces_fable_weekly_and_scoped_limits() {
        // End-to-end proof that a model-scoped (`limits[]` weekly_scoped) window
        // reaches the `/llmux/status` JSON: parse the verbatim live DEV1 usage
        // body, record it, and assert `fable_weekly` + `scoped_limits` are
        // present with the fixture's 100% / critical / active Fable reading —
        // while `seven_day` stays exactly as before. A second account
        // with no scoped rows proves the null/empty shape.
        //
        // `now` sits BEFORE the fixture's Fable reset (2026-07-03T21:59:59Z =
        // epoch 1_783_115_999) so `effective_utilization` keeps the 100% value.
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_783_000_000);
        let pool = AccountPool::new(&[oauth_account("dev1"), oauth_account("plain")]);
        pool.evaluate(None, &params(), now);
        let usage = crate::scheduler::usage::parse_usage_body(
            crate::scheduler::usage::DEV1_USAGE_FIXTURE.as_bytes(),
        )
        .expect("fixture parses");
        pool.record_usage(&AccountId("dev1".into()), &usage, now);

        let totals = UsageTotals::default();
        let meta = ServerMeta {
            pid: 1,
            uptime_secs: 1,
            port: 3456,
            email_anonymous: false,
            usage_controls: Default::default(),
            plans: Default::default(),
            routing_enabled: true,
            key_names: Default::default(),
        };
        let doc = status_json(&pool.snapshot(), &totals, &params(), now, &meta);
        let accounts = doc["accounts"].as_array().expect("accounts array");
        let dev1 = accounts
            .iter()
            .find(|a| a["name"] == "dev1")
            .expect("dev1 account");
        let plain = accounts
            .iter()
            .find(|a| a["name"] == "plain")
            .expect("plain account");

        // fable_weekly: the "Fable" scoped window, surfaced without scope_label.
        let fable = &dev1["fable_weekly"];
        assert!(
            (fable["utilization"].as_f64().expect("util") - 1.0).abs() < 1e-9,
            "Fable at percent 100 → fraction 1.0"
        );
        assert_eq!(fable["severity"], "critical");
        assert_eq!(fable["is_active"], true);
        assert_eq!(fable["resets_at"], 1_783_115_999u64);
        assert_eq!(fable["resets_in_secs"], 115_999u64);
        assert!(
            fable.get("scope_label").is_none(),
            "fable_weekly omits scope_label (it IS the Fable entry)"
        );

        // scoped_limits: the generic list carries the same entry WITH its label.
        let scoped = dev1["scoped_limits"]
            .as_array()
            .expect("scoped_limits array");
        assert_eq!(scoped.len(), 1, "only the one weekly_scoped row");
        assert_eq!(scoped[0]["scope_label"], "Fable");
        assert!((scoped[0]["utilization"].as_f64().expect("util") - 1.0).abs() < 1e-9);
        assert_eq!(scoped[0]["severity"], "critical");
        assert_eq!(scoped[0]["is_active"], true);

        // The legacy weekly window stays EXACTLY as today (58%); the
        // fixture's retired five_hour row surfaces nowhere.
        assert!(dev1.get("five_hour").is_none(), "{dev1}");
        assert!(
            (dev1["seven_day"]["utilization"].as_f64().expect("util") - 0.58).abs() < 1e-9,
            "seven_day legacy parse unchanged"
        );

        // Account with no scoped rows → fable_weekly null, scoped_limits empty.
        assert_eq!(plain["fable_weekly"], serde_json::Value::Null);
        assert!(plain["scoped_limits"]
            .as_array()
            .expect("empty scoped array")
            .is_empty());
    }

    /// `.prd/25`: the daemon-learned plan reaches `/llmux/status` additively —
    /// a short label plus the upstream value verbatim; null when unknown.
    #[test]
    fn status_json_reports_each_accounts_plan() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_783_000_000);
        let pool = AccountPool::new(&[
            oauth_account("dev1"),
            oauth_account("plain"),
            oauth_account("seat"),
        ]);
        pool.evaluate(None, &params(), now);
        let mut plans = HashMap::new();
        plans.insert(
            "dev1".to_string(),
            crate::proxy::plans::AccountPlan::claude("default_claude_max_20x"),
        );
        // `.prd/25` amendment 2026-11-16: a Claude Team seat with a Max x5
        // tier — the label consumers weigh stays `max5`, the type says team.
        plans.insert(
            "seat".to_string(),
            crate::proxy::plans::AccountPlan {
                label: Some("max5".into()),
                rate_limit_tier: Some("default_claude_max_5x".into()),
                plan_type: None,
                account_type: Some(crate::auth::plan::AccountType::Team),
                organization_type: Some("claude_team".into()),
                plan_name: Some("Team".into()),
                seat_tier: Some("premium".into()),
            },
        );
        let meta = ServerMeta {
            pid: 1,
            uptime_secs: 1,
            port: 3456,
            email_anonymous: false,
            usage_controls: Default::default(),
            plans,
            routing_enabled: true,
            key_names: Default::default(),
        };
        let doc = status_json(
            &pool.snapshot(),
            &UsageTotals::default(),
            &params(),
            now,
            &meta,
        );
        let accounts = doc["accounts"].as_array().expect("accounts array");
        let by = |name: &str| {
            accounts
                .iter()
                .find(|a| a["name"] == name)
                .expect(name)
                .clone()
        };
        let dev1 = by("dev1");
        assert_eq!(dev1["plan"], "max20");
        assert_eq!(dev1["rate_limit_tier"], "default_claude_max_20x");
        assert_eq!(dev1["plan_type"], serde_json::Value::Null);
        assert_eq!(dev1["account_type"], serde_json::Value::Null);
        let plain = by("plain");
        assert_eq!(plain["plan"], serde_json::Value::Null);
        assert_eq!(plain["rate_limit_tier"], serde_json::Value::Null);
        assert_eq!(plain["account_type"], serde_json::Value::Null);
        let seat = by("seat");
        assert_eq!(seat["plan"], "max5");
        assert_eq!(seat["account_type"], "team");
        assert_eq!(seat["organization_type"], "claude_team");
        assert_eq!(seat["plan_name"], "Team");
        assert_eq!(seat["seat_tier"], "premium");
    }

    #[test]
    fn status_json_tags_codex_accounts_with_codex_group() {
        // A codex credential lands in the "codex" backend group; oauth/apikey
        // land in "claude" (covered by the shape test). The group field is what
        // `accounts --json` renders as the dashboard's group column.
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let pool = AccountPool::new(&[codex_account("c", "acct-1")]);
        pool.evaluate(None, &params(), now);
        let meta = ServerMeta {
            pid: 1,
            uptime_secs: 0,
            port: 3456,
            email_anonymous: false,
            usage_controls: Default::default(),
            plans: Default::default(),
            routing_enabled: true,
            key_names: Default::default(),
        };
        let doc = status_json(
            &pool.snapshot(),
            &UsageTotals::default(),
            &params(),
            now,
            &meta,
        );
        let accounts = doc["accounts"].as_array().expect("accounts array");
        assert_eq!(accounts[0]["name"], "c");
        assert_eq!(accounts[0]["type"], "codex");
        assert_eq!(accounts[0]["group"], "codex");
    }

    #[test]
    fn status_json_carries_token_expiry_and_last_refresh() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000); // = 1_000_000_000 ms
        let mut account = oauth_account("a");
        if let AccountCredential::Oauth {
            expires_at_ms,
            last_refresh_ms,
            ..
        } = &mut account.credential
        {
            *expires_at_ms = 1_003_600_000; // 1h from `now`
            *last_refresh_ms = Some(999_820_000); // 3m before `now`
        }
        let pool = AccountPool::new(&[account, apikey_account("k")]);
        pool.evaluate(None, &params(), now);
        let meta = ServerMeta {
            pid: 1,
            uptime_secs: 0,
            port: 0,
            email_anonymous: false,
            usage_controls: Default::default(),
            plans: Default::default(),
            routing_enabled: true,
            key_names: Default::default(),
        };
        let doc = status_json(
            &pool.snapshot(),
            &UsageTotals::default(),
            &params(),
            now,
            &meta,
        );
        let accounts = doc["accounts"].as_array().expect("accounts");
        let a = accounts.iter().find(|a| a["name"] == "a").expect("a");
        assert_eq!(a["token_expires_at_ms"], 1_003_600_000u64);
        assert_eq!(a["last_refresh_ms"], 999_820_000u64);
        let k = accounts.iter().find(|a| a["name"] == "k").expect("k");
        assert_eq!(
            k["token_expires_at_ms"],
            serde_json::Value::Null,
            "apikey has no token"
        );
        assert_eq!(k["last_refresh_ms"], serde_json::Value::Null);
    }

    #[test]
    fn status_json_marks_auth_failed_accounts() {
        let now = SystemTime::now();
        let pool = AccountPool::new(&[oauth_account("a")]);
        pool.record_auth_failure(&AccountId("a".into()), None);
        let meta = ServerMeta {
            pid: 1,
            uptime_secs: 0,
            port: 0,
            email_anonymous: false,
            usage_controls: Default::default(),
            plans: Default::default(),
            routing_enabled: true,
            key_names: Default::default(),
        };
        let doc = status_json(
            &pool.snapshot(),
            &UsageTotals::default(),
            &params(),
            now,
            &meta,
        );
        assert_eq!(doc["accounts"][0]["status"], "auth_failed");
        assert_eq!(doc["accounts"][0]["blocked"], "! auth X");
        assert_eq!(doc["current"], serde_json::Value::Null);
    }

    /// B1: the `accounts` array is emitted in scheduler preference order —
    /// current first, then eligible accounts by rank (soonest 7d reset),
    /// then ineligible accounts with their blocking reason.
    #[test]
    fn status_json_orders_accounts_by_selection_preference() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let pool = AccountPool::new(&[
            oauth_account("parked"),
            oauth_account("later"),
            oauth_account("soon"),
            oauth_account("cur"),
        ]);
        let window = |resets_in: u64| {
            Some(WindowReading {
                utilization: 0.5,
                resets_at: now + Duration::from_secs(resets_in),
            })
        };
        pool.record_headers(
            &AccountId("later".into()),
            &ParsedRateLimitHeaders {
                seven_day: window(48 * 3600),
                ..Default::default()
            },
            now,
        );
        pool.record_headers(
            &AccountId("soon".into()),
            &ParsedRateLimitHeaders {
                seven_day: window(12 * 3600),
                ..Default::default()
            },
            now,
        );
        pool.record_429(
            &AccountId("parked".into()),
            Some(Duration::from_secs(60)),
            now,
        );
        pool.switch_to(&AccountId("cur".into()), &params(), now)
            .expect("test switch");

        let doc = status_json(
            &pool.snapshot(),
            &UsageTotals::default(),
            &params(),
            now,
            &ServerMeta {
                pid: 1,
                uptime_secs: 0,
                port: 0,
                email_anonymous: false,
                usage_controls: Default::default(),
                plans: Default::default(),
                routing_enabled: true,
                key_names: Default::default(),
            },
        );
        let names: Vec<&str> = doc["accounts"]
            .as_array()
            .expect("accounts array")
            .iter()
            .map(|a| a["name"].as_str().expect("name"))
            .collect();
        assert_eq!(names, vec!["cur", "soon", "later", "parked"]);
        let orders: Vec<u64> = doc["accounts"]
            .as_array()
            .expect("accounts array")
            .iter()
            .map(|a| a["order"].as_u64().expect("order"))
            .collect();
        assert_eq!(orders, vec![1, 2, 3, 4]);
        assert_eq!(doc["accounts"][3]["blocked"], "cooldown 1m00s");
    }

    #[test]
    fn usage_totals_accumulate_and_default_to_zero() {
        let totals = UsageTotals::default();
        let a = AccountId("a".into());
        assert_eq!(totals.get(&a), AccountTotals::default());
        totals.record(&a, 1, 10, 5);
        totals.record(&a, 1, 2, 3);
        assert_eq!(
            totals.get(&a),
            AccountTotals {
                requests: 2,
                input_tokens: 12,
                output_tokens: 8,
            }
        );
    }

    // --- account add/remove endpoints (issue #3) ---------------------------

    /// Self-cleaning unique temp dir (no tempfile dev-dependency), mirroring
    /// the pattern in `config::tests` / `forward::tests`.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!(
                "llmux-server-test-{}-{}",
                std::process::id(),
                ulid::Ulid::new()
            ));
            std::fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Build an `AppState` whose config is persisted at `config_path` (seeded
    /// with `accounts`), so the add/remove handlers exercise the real
    /// read-merge-write path against a throwaway file — never the user config.
    fn endpoint_state(config_path: &std::path::Path, accounts: Vec<AccountConfig>) -> AppState {
        let config = Config {
            accounts,
            ..Default::default()
        };
        crate::config::save_path(config_path, &config).expect("seed config");
        let pool = AccountPool::new(&config.accounts);
        let mut state = AppState::new(config, pool, None, None).expect("state");
        state.config_path = Some(config_path.to_path_buf());
        state
            .pool
            .evaluate(None, &state.select_params(), SystemTime::now());
        state
    }

    async fn response_json(response: Response) -> serde_json::Value {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        serde_json::from_slice(&bytes).expect("json")
    }

    // ---- GET /llmux/settings, POST /llmux/settings/set ----
    #[tokio::test]
    async fn setting_one_value_writes_it_and_runs_it_or_says_it_waits() {
        use serde_json::json;
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let state = endpoint_state(&path, vec![oauth_account("keep")]);
        let set = |key: &str, value: serde_json::Value| {
            settings_set_endpoint(
                State(state.clone()),
                axum::extract::Json(crate::settings::SetRequest {
                    key: key.into(),
                    value,
                }),
            )
        };

        // Every setting that applies at once reaches the thing that uses it.
        for (key, value) in [
            ("scheduler.mode", json!("round-robin")),
            ("scheduler.seven_day_max", json!(0.8)),
            ("scheduler.fable_weekly_max", json!(0.7)),
            ("scheduler.usage_max_age_secs", json!(120)),
            ("codex.fast", json!(true)),
            ("codex.reasoning_effort", json!("low")),
            ("grok.reasoning_effort", json!("high")),
            ("routing.enabled", json!(false)),
            ("raw_io.enabled", json!(false)),
            ("tui_theme", json!("classic")),
            ("tui_effects", json!(false)),
            ("show_fable_weekly", json!(false)),
            ("email_anonymous", json!(true)),
            ("quota_display", json!("used")),
        ] {
            let response = set(key, value.clone()).await;
            assert_eq!(response.status(), StatusCode::OK, "{key}");
            let ack = response_json(response).await;
            assert_eq!(ack["applied"], true, "{key}");
            assert_eq!(ack["value"], value, "{key}");
        }
        let params = state.select_params();
        assert_eq!(params.mode, crate::config::SchedulerMode::RoundRobin);
        assert_eq!((params.seven_day_max, params.fable_weekly_max), (0.8, 0.7));
        assert_eq!(params.usage_max_age, Duration::from_secs(120));
        assert!(state.codex.shape().fast);
        assert_eq!(state.codex.effort().as_deref(), Some("low"));
        assert_eq!(state.grok.effort().as_deref(), Some("high"));
        let live = &state.settings_live;
        for (name, held) in [
            ("routing", &live.routing_enabled),
            ("raw-io", &live.raw_io_enabled),
            ("theme", &live.tui_theme_new),
            ("effects", &live.tui_effects),
            ("fable", &live.show_fable_weekly),
            ("quota", &live.quota_remaining),
        ] {
            assert!(!held.load(Ordering::Relaxed), "{name} is live");
        }
        assert!(state.email_anonymous.load(Ordering::Relaxed));

        // An edit of the file by hand waits for the restart, also when its
        // neighbour is changed here.
        crate::config::update_path(&path, |c| c.codex.default_model = "gpt-6-luna".into())
            .expect("a hand edit");
        let before = state.codex.shape().model;
        assert_eq!(
            set("codex.fast", json!(false)).await.status(),
            StatusCode::OK
        );
        assert!(!state.codex.shape().fast);
        assert_eq!(state.codex.shape().model, before);
        let page = response_json(settings_page_endpoint(State(state.clone())).await).await;
        let row = |key: &str| {
            let all = page["settings"].as_array().expect("rows");
            all.iter().find(|s| s["key"] == key).expect("row").clone()
        };
        let model = row("codex.default_model");
        assert_eq!(model["value"], "gpt-6-luna", "what the file says");
        assert_eq!(model["running"], before, "what the daemon uses");
        for key in ["codex.fast", "scheduler.mode", "tui_theme", "quota_display"] {
            assert_eq!(row(key)["value"], row(key)["running"], "{key}");
        }

        // One that waits: on disk, not in the running daemon, and the page
        // says so. The account is still there after all these writes.
        let ack = response_json(set("proxy.port", json!(4000)).await).await;
        assert_eq!(ack["applied"], false);
        let on_disk = crate::config::load_path(&path).expect("reload");
        assert_eq!(on_disk.proxy.port, 4000);
        assert_eq!(on_disk.accounts.len(), 1);
        let page = response_json(settings_page_endpoint(State(state.clone())).await).await;
        let port = page["settings"]
            .as_array()
            .and_then(|all| all.iter().find(|s| s["key"] == "proxy.port"))
            .expect("port row");
        assert_eq!(
            (&port["value"], &port["running"]),
            (&json!(4000), &json!(3456))
        );

        // Whatever applies at once is in use when the answer comes.
        for setting in crate::settings::SETTINGS {
            if setting.applies != crate::settings::Applies::Now {
                continue;
            }
            let value = crate::settings::tests::another(setting, &state.config);
            let ack = set(setting.key, value.clone()).await;
            assert_eq!(ack.status(), StatusCode::OK, "{}", setting.key);
            let page = settings_page(&state).expect("page");
            let row = page.settings.iter().find(|s| s.key == setting.key);
            let row = row.expect("row");
            assert_eq!(
                (&row.value, &row.running),
                (&value, &value),
                "{}",
                setting.key
            );
        }
        set("scheduler.seven_day_max", json!(0.8)).await;

        // A refused value changes neither.
        let response = set("scheduler.seven_day_max", json!(1.4)).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(state.select_params().seven_day_max, 0.8);
        assert_eq!(
            set("proxy.api_key", json!("x")).await.status(),
            StatusCode::BAD_REQUEST
        );

        // `null` puts the default back.
        let ack = response_json(set("codex.reasoning_effort", json!(null)).await).await;
        assert!(ack["value"].is_null());
        assert_eq!(state.codex.effort(), None);
    }

    /// A daemon without a config file still shows its settings; it cannot
    /// change them.
    #[tokio::test]
    async fn settings_are_shown_without_a_config_file() {
        let dir = TempDir::new();
        let mut state = endpoint_state(&dir.path().join("llmux.json"), vec![]);
        state.config_path = None;
        let page = settings_page(&state).expect("page");
        assert_eq!(page.config_path, None);
        assert!(page.settings.iter().all(|s| s.value == s.running));
        let request = crate::settings::SetRequest {
            key: "codex.fast".into(),
            value: serde_json::json!(true),
        };
        assert!(matches!(
            set_setting(&state, &request),
            Err(SetError::Write(_))
        ));
    }

    /// What the daemon writes with `tracing` is what `/llmux/logs` answers.
    #[tokio::test]
    async fn a_traced_line_reaches_the_log_endpoint() {
        use tracing_subscriber::layer::SubscriberExt as _;
        let dir = TempDir::new();
        let state = endpoint_state(&dir.path().join("llmux.json"), vec![]);
        let (log_tx, log_rx) = tokio::sync::mpsc::channel(8);
        let (_events, event_rx) = tokio::sync::mpsc::channel(8);
        let fold = tokio::spawn(dashboard::fold(state.hub.clone(), event_rx, Some(log_rx)));
        let layer = crate::logging::ChannelLayer::new(log_tx);
        tracing::subscriber::with_default(tracing_subscriber::registry().with(layer), || {
            tracing::warn!(id = 7, "the provider did not answer");
        });
        let mut page = serde_json::Value::Null;
        for _ in 0..200 {
            let query = LogsQuery {
                after: 0,
                limit: None,
            };
            page = response_json(logs_endpoint(State(state.clone()), Query(query)).await).await;
            if page["next"] == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        fold.abort();
        assert_eq!(page["lines"][0]["message"], "the provider did not answer");
        assert_eq!(page["lines"][0]["level"], "WARN");
        assert_eq!(page["lines"][0]["fields"][0][1], "7");
    }

    /// The dashboard document is for older readers: it leaves out the two
    /// lines of every request, `/llmux/logs` has them.
    #[tokio::test]
    async fn the_document_leaves_out_the_lines_of_every_request() {
        let dir = TempDir::new();
        let state = endpoint_state(&dir.path().join("llmux.json"), vec![]);
        for message in ["routing: model=a", "login refused", "request finished"] {
            state.hub.push_log(crate::logging::LogLine {
                level: tracing::Level::INFO,
                at: SystemTime::now(),
                target: "llmux::test".into(),
                message: message.into(),
                fields: Vec::new(),
            });
        }
        let told = state.hub.view(SystemTime::now()).logs;
        assert_eq!(told.len(), 1);
        assert_eq!(told[0].message, "login refused");
        assert_eq!(state.hub.logs_since(0, 10).lines.len(), 3);
    }

    /// The daemon's log pages by number, so a reader asks only for what is new.
    #[tokio::test]
    async fn the_log_endpoint_answers_from_a_line_on() {
        let dir = TempDir::new();
        let state = endpoint_state(&dir.path().join("llmux.json"), vec![]);
        for i in 0..3 {
            state.hub.push_log(crate::logging::LogLine {
                level: tracing::Level::WARN,
                at: SystemTime::now(),
                target: "llmux::test".into(),
                message: format!("line {i}"),
                fields: vec![("id".into(), i.to_string())],
            });
        }
        let ask =
            |after, limit| logs_endpoint(State(state.clone()), Query(LogsQuery { after, limit }));
        let page = response_json(ask(0, None).await).await;
        assert_eq!(page["next"], 3);
        assert_eq!(page["lines"].as_array().map(Vec::len), Some(3));
        assert_eq!(page["lines"][2]["fields"][0][1], "2");
        let first = response_json(ask(0, Some(2)).await).await;
        assert_eq!(first["next"], 2, "goes on where the page ended");
        let rest = response_json(ask(2, Some(2)).await).await;
        assert_eq!(rest["next"], 3);
        assert_eq!(rest["lines"][0]["message"], "line 2");
        let page = response_json(ask(2, None).await).await;
        assert_eq!(page["lines"].as_array().map(Vec::len), Some(1));
        assert_eq!(page["lines"][0]["message"], "line 2");
        let page = response_json(ask(3, None).await).await;
        assert_eq!(page["lines"].as_array().map(Vec::len), Some(0));
    }

    // ---- POST /llmux/save-mode ----
    #[tokio::test]
    async fn save_mode_endpoint_persists_applies_live_and_reports_in_status() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let state = endpoint_state(&path, vec![oauth_account("a")]);
        let until = epoch_secs(SystemTime::now()) + 3 * 86_400;

        let response = save_mode_endpoint(
            State(state.clone()),
            axum::extract::Json(SaveModeRequest { until: Some(until) }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        assert_eq!(body["ok"], true);
        assert_eq!(body["save_mode"]["until"], until);
        assert_eq!(body["save_mode"]["active"], true);
        // Live: the scheduler sees the cutoff with no restart.
        assert_eq!(
            state.select_params().save_until,
            Some(SystemTime::UNIX_EPOCH + Duration::from_secs(until))
        );
        // Persisted read-merge-write: the cutoff is on disk, the account kept.
        let on_disk = crate::config::load_path(&path).expect("reload");
        assert_eq!(on_disk.scheduler.save_until, Some(until));
        assert_eq!(on_disk.accounts.len(), 1);

        // Status: the mode at the top, the held account named with its reason.
        let doc = response_json(status(State(state.clone())).await).await;
        assert_eq!(doc["save_mode"]["until"], until);
        assert_eq!(doc["save_mode"]["active"], true);
        assert_eq!(
            doc["save_mode"]["held"], 1,
            "a cold account opens a fresh week"
        );
        let blocked = doc["accounts"][0]["blocked"].as_str().expect("blocked");
        assert!(blocked.starts_with("saved"), "{blocked}");

        // Off: cleared live and on disk.
        let response = save_mode_endpoint(
            State(state.clone()),
            axum::extract::Json(SaveModeRequest { until: None }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(state.select_params().save_until, None);
        let on_disk = crate::config::load_path(&path).expect("reload");
        assert_eq!(on_disk.scheduler.save_until, None);
        let doc = response_json(status(State(state.clone())).await).await;
        assert_eq!(doc["save_mode"]["active"], false);
        assert_eq!(doc["save_mode"]["held"], 0);
    }

    /// A lower ceiling moves requests off an account that is over it with
    /// the same call, not at the next tick.
    #[tokio::test]
    async fn a_lower_ceiling_moves_the_current_account_off_at_once() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let state = endpoint_state(&path, vec![oauth_account("a"), oauth_account("b")]);
        let now = SystemTime::now();
        // `a` is half used and ends tomorrow, so it is used up first.
        for (name, utilization, days) in [("a", 0.5, 1), ("b", 0.1, 5)] {
            let usage = crate::scheduler::usage::UsageSnapshot {
                seven_day: Some(crate::scheduler::headers::WindowReading {
                    utilization,
                    resets_at: now + Duration::from_secs(days * 86_400),
                }),
                scoped: Vec::new(),
            };
            state
                .pool
                .record_usage(&AccountId(name.into()), &usage, now);
        }
        let current = || {
            let snapshot = state.pool.snapshot();
            snapshot.representative_current().map(|c| c.0.clone())
        };
        state.evaluate_lanes(&state.select_params(), now);
        assert_eq!(current(), Some("a".to_string()));
        let request = crate::settings::SetRequest {
            key: "scheduler.seven_day_max".into(),
            value: serde_json::json!(0.4),
        };
        set_setting(&state, &request).expect("set");
        assert_eq!(current(), Some("b".to_string()));
    }

    #[tokio::test]
    async fn save_mode_moves_a_held_current_off_at_once() {
        // `a` is current and resets in 5 days; `b` resets tomorrow. Turning save
        // mode on with a 3-day cutoff must move the slot to `b` in the same
        // call — not at the next tick, and not after a refused request.
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let state = endpoint_state(&path, vec![oauth_account("a"), oauth_account("b")]);
        let now = SystemTime::now();
        let weekly = |days: u64| crate::scheduler::usage::UsageSnapshot {
            seven_day: Some(crate::scheduler::headers::WindowReading {
                utilization: 0.10,
                resets_at: now + Duration::from_secs(days * 86_400),
            }),
            scoped: Vec::new(),
        };
        state
            .pool
            .record_usage(&AccountId("a".into()), &weekly(5), now);
        state
            .pool
            .record_usage(&AccountId("b".into()), &weekly(1), now);
        state
            .pool
            .switch_to(&AccountId("a".into()), &state.select_params(), now)
            .expect("switch to a");
        assert_eq!(
            state
                .pool
                .snapshot()
                .representative_current()
                .map(|c| c.0.clone()),
            Some("a".to_string())
        );

        let until = epoch_secs(now) + 3 * 86_400;
        state.set_save_until(Some(until)).expect("save mode on");
        assert_eq!(
            state
                .pool
                .snapshot()
                .representative_current()
                .map(|c| c.0.clone()),
            Some("b".to_string()),
            "the held current moved off in the same call"
        );
        // The manual pin on `a` ENDED, as a pause ends it: turning save mode
        // off hands control back to the scheduler, not to the stale pin.
        state.set_save_until(None).expect("save mode off");
        assert_eq!(
            state
                .pool
                .snapshot()
                .representative_current()
                .map(|c| c.0.clone()),
            Some("b".to_string()),
            "no stale pin retakes the slot"
        );
    }

    #[tokio::test]
    async fn save_mode_endpoint_refuses_a_cutoff_in_the_past_or_in_milliseconds() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let state = endpoint_state(&path, vec![oauth_account("a")]);
        let now = epoch_secs(SystemTime::now());
        for until in [now - 60, now, (now + 3 * 86_400) * 1000] {
            let response = save_mode_endpoint(
                State(state.clone()),
                axum::extract::Json(SaveModeRequest { until: Some(until) }),
            )
            .await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "until={until}");
        }
        assert_eq!(state.select_params().save_until, None, "nothing applied");
        let on_disk = crate::config::load_path(&path).expect("reload");
        assert_eq!(on_disk.scheduler.save_until, None, "nothing persisted");
    }

    // ---- C10: POST /llmux/grok ----
    #[tokio::test]
    async fn c10_grok_config_partial_update_persists_and_validates() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let state = endpoint_state(&path, vec![oauth_account("keep")]);

        // Partial update: model + effort (superset value "none" accepted).
        let response = grok_config_endpoint(
            State(state.clone()),
            axum::extract::Json(GrokConfigRequest {
                default_model: Some("grok-4.3".into()),
                reasoning_effort: Some("none".into()),
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        assert_eq!(body["ok"], true);
        assert_eq!(body["default_model"], "grok-4.3");
        assert_eq!(body["reasoning_effort"], "none");
        assert_eq!(body["persisted"], true, "config write reported (C10)");
        // Applied live + persisted.
        assert_eq!(state.grok.model(), "grok-4.3");
        let on_disk = crate::config::load_path(&path).expect("reload");
        assert_eq!(on_disk.grok.default_model, "grok-4.3");
        assert_eq!(on_disk.grok.reasoning_effort.as_deref(), Some("none"));

        // Omitted field keeps current value; "unset" clears effort.
        let response = grok_config_endpoint(
            State(state.clone()),
            axum::extract::Json(GrokConfigRequest {
                default_model: None,
                reasoning_effort: Some("unset".into()),
            }),
        )
        .await;
        let body = response_json(response).await;
        assert_eq!(body["default_model"], "grok-4.3", "omitted model kept");
        assert!(body["reasoning_effort"].is_null(), "unset clears");

        // Garbage effort → 400, nothing changed.
        let response = grok_config_endpoint(
            State(state.clone()),
            axum::extract::Json(GrokConfigRequest {
                default_model: None,
                reasoning_effort: Some("turbo".into()),
            }),
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::BAD_REQUEST,
            "turbo not in grok superset"
        );
        assert_eq!(state.grok.model(), "grok-4.3");
        let on_disk = crate::config::load_path(&path).expect("reload");
        assert_eq!(on_disk.grok.default_model, "grok-4.3");
        assert_eq!(
            on_disk.grok.reasoning_effort, None,
            "rejected effort leaves state unchanged"
        );

        // "xhigh" IS in the grok superset → accepted and persisted.
        let response = grok_config_endpoint(
            State(state.clone()),
            axum::extract::Json(GrokConfigRequest {
                default_model: None,
                reasoning_effort: Some("xhigh".into()),
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        assert_eq!(body["ok"], true);
        assert_eq!(body["default_model"], "grok-4.3", "omitted model kept");
        assert_eq!(body["reasoning_effort"], "xhigh");
        assert_eq!(body["persisted"], true, "config write reported (C10)");
        assert_eq!(state.grok.model(), "grok-4.3");
        let on_disk = crate::config::load_path(&path).expect("reload");
        assert_eq!(on_disk.grok.default_model, "grok-4.3");
        assert_eq!(on_disk.grok.reasoning_effort.as_deref(), Some("xhigh"));
    }

    // ---- GET /models and /llmux/models ----
    #[tokio::test]
    async fn models_endpoint_returns_catalog_with_live_grok_pin_alias() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let state = endpoint_state(&path, vec![oauth_account("keep")]);

        // Pin grok to 4.3 so the family alias must follow the live pin.
        let mut shape = state.grok.shape();
        shape.model = "grok-4.3".into();
        state.grok.set_shape(shape);

        let response = models_endpoint(State(state.clone())).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        let models = body["models"].as_array().expect("models array");
        // 72 curated (19 claude + 21 codex + 4 grok + 4 openrouter + 24
        // gemini) + 1 synthesized (grok-4.3 is out-of-catalog now).
        assert_eq!(models.len(), 73);

        let by_id = |id: &str| {
            models
                .iter()
                .find(|m| m["id"] == id)
                .unwrap_or_else(|| panic!("{id} present"))
        };
        // The live pin (grok-4.3) carries the "grok" alias via a synthesized
        // row; the curated grok-4.7 / grok-4.7[1m] / grok-4.6 / grok-4.5 do
        // not.
        assert_eq!(by_id("grok-4.3")["aliases"], serde_json::json!(["grok"]));
        assert_eq!(by_id("grok-4.7")["aliases"], serde_json::json!([]));
        // The opt-in twin serializes with xAI's real window and NEVER an
        // alias — not even when its own base row is the pin (asserted in
        // `catalog::tests::grok_family_alias_follows_the_pin`).
        assert_eq!(by_id("grok-4.7[1m]")["aliases"], serde_json::json!([]));
        assert_eq!(by_id("grok-4.7[1m]")["max_context"], 500_000);
        assert_eq!(
            by_id("grok-4.7[1m]")["name"],
            "Grok 4.7 [1M] (500k upstream)"
        );
        assert_eq!(by_id("grok-4.6")["aliases"], serde_json::json!([]));
        assert_eq!(by_id("grok-4.5")["aliases"], serde_json::json!([]));
        // Static codex alias and context survive serialization.
        assert_eq!(
            by_id("gpt-5.6-sol")["aliases"],
            serde_json::json!(["gpt-5.6"])
        );
        // `sol` moved to gpt-6.2-sol and `astra` to gpt-6.2-astra[1m] on
        // 2026-11-18, then `astra` to gpt-6.3-astra[1m] (with the new bare
        // `gpt-6.3`) on 2026-12-13; the bare generation ids stay with their
        // generation. gpt-6.1-sol's base row follows models.json from 272000
        // to 500000.
        assert_eq!(
            by_id("gpt-6.3-astra[1m]")["aliases"],
            serde_json::json!(["astra", "gpt-6.3"])
        );
        assert_eq!(by_id("gpt-6.3-astra[1m]")["max_context"], 1_000_000);
        assert_eq!(by_id("gpt-6.3-astra[1m]")["codex_context_window"], 872_000);
        assert!(by_id("grok-4.7").get("codex_context_window").is_none());
        assert_eq!(by_id("gpt-6.3-astra[1m]")["name"], "GPT-6.3-Astra [1M]");
        assert_eq!(by_id("gpt-6.3-astra")["aliases"], serde_json::json!([]));
        assert_eq!(by_id("gpt-6.3-astra")["max_context"], 272_000);
        assert_eq!(by_id("gpt-6.3-astra")["codex_context_window"], 872_000);
        assert_eq!(
            by_id("gpt-6.2-sol")["aliases"],
            serde_json::json!(["sol", "gpt-6.2"])
        );
        assert_eq!(by_id("gpt-6.2-sol")["max_context"], 500_000);
        assert_eq!(by_id("gpt-6.2-sol[1m]")["max_context"], 1_000_000);
        assert_eq!(by_id("gpt-6.2-astra[1m]")["aliases"], serde_json::json!([]));
        assert_eq!(by_id("gpt-6.2-astra[1m]")["max_context"], 1_000_000);
        assert_eq!(by_id("gpt-6.2-astra")["aliases"], serde_json::json!([]));
        assert_eq!(by_id("gpt-6.2-astra")["max_context"], 272_000);
        assert_eq!(
            by_id("gpt-6-astra[1m]")["aliases"],
            serde_json::json!(["gpt-6"])
        );
        assert_eq!(
            by_id("gpt-6.1-sol")["aliases"],
            serde_json::json!(["gpt-6.1"])
        );
        assert_eq!(by_id("gpt-6.1-sol")["max_context"], 500_000);
        assert_eq!(by_id("gpt-6.1-sol[1m]")["max_context"], 1_000_000);
        // Opus 4.6 advertises no xhigh (2026-11-18).
        assert_eq!(
            by_id("claude-opus-4-6[1m]")["efforts"],
            serde_json::json!(["low", "medium", "high", "max"])
        );
        // The four bare Opus / Sonnet rows advertise 1M since 2026-12-13.
        for id in [
            "claude-opus-5-5",
            "claude-opus-5",
            "claude-sonnet-5-5",
            "claude-sonnet-5",
        ] {
            assert_eq!(by_id(id)["max_context"], 1_000_000, "{id}");
        }
        // 2026-12-22: `opus` / `sonnet` moved to the 5.6 `[1m]` rows; the 5.5
        // rows keep their version aliases. `helium` is Gemini Helium's High
        // row, 512K like Neon; `gemini` joined it on 2026-12-27 (#348).
        assert_eq!(
            by_id("claude-opus-5-6[1m]")["aliases"],
            serde_json::json!(["opus", "opus-5-6"])
        );
        assert_eq!(
            by_id("claude-opus-5-5[1m]")["aliases"],
            serde_json::json!(["opus-5-5"])
        );
        assert_eq!(
            by_id("claude-sonnet-5-6[1m]")["aliases"],
            serde_json::json!(["sonnet", "sonnet-5-6"])
        );
        assert_eq!(by_id("claude-sonnet-5-6")["max_context"], 1_000_000);
        assert_eq!(
            by_id("gemini-helium-high")["aliases"],
            serde_json::json!(["gemini", "helium"])
        );
        assert_eq!(by_id("gemini-helium-low")["max_context"], 524_288);
        // The four dead openrouter rows are retired (#243), and two more on
        // 2026-12-13; bare `or` lands on the Nemotron 3 Ultra row.
        for gone in [
            "or-ox-alpha",
            "or-glm-5.2",
            "or-laguna-s-2.1",
            "or-gpt-oss-20b",
            "or-dots-3-note",
            "or-north-mini-code",
        ] {
            assert!(models.iter().all(|m| m["id"] != gone), "{gone} retired");
        }
        assert_eq!(
            by_id("or-nemotron-3-ultra")["aliases"],
            serde_json::json!(["or"])
        );
        // `terra` moved to gpt-6.1-terra on 2026-11-10; its base row carries
        // the models.json 500000, its twin the published 1M.
        assert_eq!(
            by_id("gpt-6.1-terra")["aliases"],
            serde_json::json!(["terra"])
        );
        assert_eq!(by_id("gpt-6.1-terra")["max_context"], 500_000);
        assert_eq!(by_id("gpt-6.1-terra[1m]")["max_context"], 1_000_000);
        assert_eq!(by_id("gpt-5.6-terra")["aliases"], serde_json::json!([]));
        // `fable` moved to claude-fable-5-2[1m] the same day.
        assert_eq!(
            by_id("claude-fable-5-2[1m]")["aliases"],
            serde_json::json!(["fable", "fable-5-2"])
        );
        assert_eq!(
            by_id("claude-fable-5-1[1m]")["aliases"],
            serde_json::json!(["fable-5-1"])
        );
        for id in ["gpt-5.6-sol", "gpt-5.6-terra", "gpt-5.6-luna"] {
            assert_eq!(by_id(id)["max_context"], 272_000);
        }
        assert_eq!(
            by_id("claude-haiku-5-5[1m]")["aliases"],
            serde_json::json!(["haiku", "haiku-5-5"])
        );
        assert_eq!(by_id("claude-haiku-5-5[1m]")["max_context"], 1_000_000);
        // Retired 2026-10-23: Haiku 4.5 ids are served by the `haiku` owner,
        // so the endpoint no longer advertises a row for them.
        assert!(
            models.iter().all(|m| m["id"] != "claude-haiku-4-5"),
            "the claude-haiku-4-5 row is retired"
        );
        // The codex `[1m]` opt-in rows ride the same serialization: 1M window,
        // no aliases (the version alias stays on the base row).
        for id in ["gpt-5.6-sol[1m]", "gpt-5.6-terra[1m]"] {
            assert_eq!(by_id(id)["max_context"], 1_000_000, "{id}");
            assert_eq!(by_id(id)["aliases"], serde_json::json!([]), "{id}");
        }
    }

    #[tokio::test]
    async fn models_routes_registered_and_v1_models_has_openai_shape() {
        // Both client protocols discover the catalog locally, without accounts
        // or upstream requests; the OpenAI path has its native list envelope.
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let state = endpoint_state(&path, Vec::new());
        let app = router(state).into_make_service_with_connect_info::<SocketAddr>();

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let base = format!("http://{addr}");
        let client = reqwest::Client::new();

        // Both catalog paths → 200 with byte-identical bodies.
        let r1 = client
            .get(format!("{base}/models"))
            .send()
            .await
            .expect("GET /models");
        assert_eq!(r1.status(), reqwest::StatusCode::OK);
        let b1 = r1.text().await.expect("body");
        let r2 = client
            .get(format!("{base}/llmux/models"))
            .send()
            .await
            .expect("GET /llmux/models");
        assert_eq!(r2.status(), reqwest::StatusCode::OK);
        let b2 = r2.text().await.expect("body");
        assert_eq!(b1, b2, "both paths serve identical catalog bodies");
        assert!(b1.contains("\"models\""), "catalog shape present");
        assert!(b1.contains("gpt-5.6-sol"), "curated ids present");

        // The Responses feature intentionally reserves /v1/models as OpenAI's list.
        let rv = client
            .get(format!("{base}/v1/models"))
            .send()
            .await
            .expect("GET /v1/models");
        assert_eq!(rv.status(), reqwest::StatusCode::OK);
        let bv: serde_json::Value = rv.json().await.expect("OpenAI list");
        assert_eq!(bv["object"], "list");
        assert!(bv["data"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["id"] == "gpt-5.6-sol" && m["object"] == "model"));
    }

    // ---- multi-tenant client keys (#22) ----

    /// The P1 receipt gate: issue → suspend → 401 → resume → 200 → revoke →
    /// 401, all against ONE running server process with NO restart — proving
    /// mutations reach the live auth gate through the registry, not just the
    /// config file. Also pins the two-axis scope split end-to-end and that the
    /// disk config mirrors every mutation (persist-then-swap).
    #[tokio::test]
    async fn client_key_lifecycle_bites_live_without_restart() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let mut state = endpoint_state(&path, Vec::new());
        // Give the config a legacy admin key (the local CLI's credential).
        state.config.proxy.api_key = Some("lm-admin".into());
        crate::config::save_path(&path, &state.config).expect("seed key");
        state.keys.reload(&state.config);
        let app = router(state).into_make_service_with_connect_info::<SocketAddr>();
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let base = format!("http://{addr}");
        let client = reqwest::Client::new();

        // Scope split: keyless loopback reaches the DATA plane…
        let r = client
            .get(format!("{base}/llmux/models"))
            .send()
            .await
            .expect("send");
        assert_eq!(r.status().as_u16(), 200, "keyless loopback data plane");
        // …but NOT the control plane (network position is not privilege).
        let r = client
            .get(format!("{base}/llmux/keys"))
            .send()
            .await
            .expect("send");
        assert_eq!(r.status().as_u16(), 403, "keyless loopback control plane");

        // Admin (legacy key) issues a default-kind key.
        let r = client
            .post(format!("{base}/llmux/keys/new"))
            .header("x-api-key", "lm-admin")
            .json(&serde_json::json!({ "name": "pc-b", "email": "b@x.com" }))
            .send()
            .await
            .expect("send");
        assert_eq!(r.status().as_u16(), 200);
        let issued: serde_json::Value = r.json().await.expect("json");
        let secret = issued["key"].as_str().expect("plaintext once").to_string();
        let id = issued["id"].as_str().expect("id").to_string();
        assert!(secret.starts_with("lmk-"), "issued namespace is lmk-");

        // The issued key unlocks the data plane… (200 on the catalog route)
        let data = |key: &str| {
            client
                .get(format!("{base}/llmux/models"))
                .header("x-api-key", key.to_string())
                .send()
        };
        assert_eq!(data(&secret).await.expect("send").status().as_u16(), 200);
        // …but its default kind is refused on the control plane.
        let r = client
            .get(format!("{base}/llmux/keys"))
            .header("x-api-key", &secret)
            .send()
            .await
            .expect("send");
        assert_eq!(r.status().as_u16(), 403, "default kind is data-plane only");

        // Suspend — SAME process, no restart — next request must 401.
        let r = client
            .post(format!("{base}/llmux/keys/suspend"))
            .header("x-api-key", "lm-admin")
            .json(&serde_json::json!({ "id": id, "suspended": true }))
            .send()
            .await
            .expect("send");
        assert_eq!(r.status().as_u16(), 200);
        let r = data(&secret).await.expect("send");
        assert_eq!(r.status().as_u16(), 401, "suspend bites live");
        let body = r.text().await.expect("body");
        assert!(
            body.contains("suspended"),
            "explicit suspended message: {body}"
        );

        // Resume — next request passes again.
        let r = client
            .post(format!("{base}/llmux/keys/suspend"))
            .header("x-api-key", "lm-admin")
            .json(&serde_json::json!({ "id": id, "suspended": false }))
            .send()
            .await
            .expect("send");
        assert_eq!(r.status().as_u16(), 200);
        assert_eq!(
            data(&secret).await.expect("send").status().as_u16(),
            200,
            "resume bites live"
        );

        // Revoke — 401 forever, but the row (attribution metadata) survives
        // on disk with its name/email (soft-delete).
        let r = client
            .post(format!("{base}/llmux/keys/remove"))
            .header("x-api-key", "lm-admin")
            .json(&serde_json::json!({ "id": id }))
            .send()
            .await
            .expect("send");
        assert_eq!(r.status().as_u16(), 200);
        assert_eq!(
            data(&secret).await.expect("send").status().as_u16(),
            401,
            "revoke bites live"
        );
        let on_disk = crate::config::load_path(&path).expect("reload");
        let row = on_disk
            .client_keys
            .iter()
            .find(|k| k.id == id)
            .expect("soft-deleted row preserved");
        assert!(row.revoked_at_ms.is_some());
        assert_eq!(row.name, "pc-b");
        assert_eq!(row.email.as_deref(), Some("b@x.com"));
    }

    /// Secret-never-returned sweep (D1): after issuance, the plaintext must
    /// not appear on ANY response surface — the keys list, the dashboard
    /// document, or the persisted config (which stores only the digest).
    #[tokio::test]
    async fn client_key_secret_never_returned_after_issuance() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let state = endpoint_state(&path, Vec::new());
        let (row, secret) = state
            .issue_client_key("pc-c", None, crate::config::ClientKeyKind::Default)
            .expect("issue");
        // List endpoint: no secret, no digest.
        let response = keys_list_endpoint(State(state.clone())).await;
        let body = response_json(response).await.to_string();
        assert!(!body.contains(&secret), "list must not return the secret");
        assert!(!body.contains("digest"), "list must not return digests");
        // Dashboard document (the fan-out surface: TUI/attach/islands).
        let doc = crate::dashboard::build_doc(&state, SystemTime::now());
        let doc_json = serde_json::to_string(&doc).expect("doc json");
        assert!(
            !doc_json.contains(&secret),
            "dashboard must not carry the secret"
        );
        assert!(
            doc_json.contains(&row.id),
            "dashboard lists the key metadata"
        );
        // On disk: digest only.
        let on_disk = std::fs::read_to_string(&path).expect("config");
        assert!(!on_disk.contains(&secret), "config stores no plaintext");
        assert!(on_disk.contains("sha256:"), "config stores the digest");
        // Rotation returns a NEW secret exactly once and the old stops resolving.
        let (_, rotated) = state.rotate_client_key(&row.id).expect("rotate");
        use crate::proxy::keys::Resolution;
        assert!(matches!(
            state.keys.resolve(Some(&rotated), false),
            Resolution::Allowed(_)
        ));
        assert_eq!(
            state.keys.resolve(Some(&secret), false),
            Resolution::Retired,
            "a remote peer presenting the old secret is refused"
        );
    }

    /// Rotation keeps the attribution id, so a request that still carries the
    /// pre-rotation secret from loopback (a session started before the rotate,
    /// a second process holding the old secret) meters as that key instead of
    /// vanishing into `local` — the rotated user's history went empty.
    #[tokio::test]
    async fn rotated_out_secret_from_loopback_keeps_its_tenant() {
        use crate::proxy::keys::Resolution;
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let state = endpoint_state(&path, Vec::new());
        let (row, old) = state
            .issue_client_key("pc-a", None, crate::config::ClientKeyKind::Default)
            .expect("issue");
        let (rotated, new) = state.rotate_client_key(&row.id).expect("rotate");
        assert_eq!(rotated.id, row.id, "rotation keeps the attribution id");
        for (label, secret, retired) in [("new", &new, false), ("old", &old, true)] {
            match state.keys.resolve(Some(secret), true) {
                Resolution::Allowed(t) => {
                    assert_eq!(t.id, row.id, "{label} secret");
                    assert_eq!(t.retired_secret, retired, "{label} secret");
                }
                other => panic!("{label} secret: expected the key's tenant, got {other:?}"),
            }
        }
        assert_eq!(state.keys.resolve(Some(&old), false), Resolution::Retired);
        // The retired digest is persisted, so a restart still knows it.
        let reloaded = crate::config::load_path(&path).expect("reload");
        let retired: Vec<&str> = reloaded.client_keys[0]
            .retired_digests
            .iter()
            .map(|r| r.digest.as_str())
            .collect();
        assert_eq!(retired, vec![crate::config::client_key_digest(&old)]);
        let fresh = crate::proxy::keys::KeyRegistry::from_config(&reloaded);
        assert!(matches!(
            fresh.resolve(Some(&old), true),
            Resolution::Allowed(t) if t.id == row.id && t.retired_secret
        ));
    }

    /// Each rotation retires the secret it replaces; the list keeps the newest
    /// `RETIRED_DIGESTS_MAX`, so the oldest secret falls back to `local`.
    #[tokio::test]
    async fn rotation_keeps_a_bounded_list_of_retired_secrets() {
        use crate::proxy::keys::Resolution;
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let state = endpoint_state(&path, Vec::new());
        let (row, first) = state
            .issue_client_key("pc-a", None, crate::config::ClientKeyKind::Default)
            .expect("issue");
        let mut secrets = vec![first];
        for _ in 0..=crate::config::RETIRED_DIGESTS_MAX {
            secrets.push(state.rotate_client_key(&row.id).expect("rotate").1);
        }
        let key = &state.keys.list()[0];
        assert_eq!(
            key.retired_digests.len(),
            crate::config::RETIRED_DIGESTS_MAX
        );
        assert_eq!(
            state.keys.resolve(Some(&secrets[0]), true),
            Resolution::Allowed(crate::proxy::keys::Tenant::local()),
            "the oldest secret dropped off the list"
        );
        assert!(matches!(
            state.keys.resolve(Some(&secrets[1]), true),
            Resolution::Allowed(t) if t.id == row.id && t.retired_secret
        ));
    }

    /// The key list and the dashboard document report a client that still
    /// presents the pre-rotation secret; a key with no such use carries nothing.
    #[tokio::test]
    async fn key_rows_report_retired_secret_use() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let state = endpoint_state(&path, Vec::new());
        let (row, _) = state
            .issue_client_key("pc-a", None, crate::config::ClientKeyKind::Default)
            .expect("issue");
        let body = response_json(keys_list_endpoint(State(state.clone())).await).await;
        assert!(body["keys"][0].get("retired_secret").is_none(), "{body}");
        state.keys.note_retired_use(&row.id, 1_000);
        let used = state.keys.note_retired_use(&row.id, 2_000);
        assert_eq!(used.requests, 2);
        let body = response_json(keys_list_endpoint(State(state.clone())).await).await;
        assert_eq!(body["keys"][0]["retired_secret"]["requests"], 2, "{body}");
        assert_eq!(
            body["keys"][0]["retired_secret"]["last_ms"], 2_000,
            "{body}"
        );
        let doc = crate::dashboard::build_doc(&state, SystemTime::now());
        let docs = doc.client_keys;
        assert_eq!(
            docs[0].retired_secret,
            Some(crate::proxy::keys::RetiredUse {
                requests: 2,
                last_ms: 2_000
            })
        );
    }

    /// Last-active-admin guard: with no legacy key configured, the final
    /// admin client key can be neither suspended nor revoked (fail-open /
    /// self-lockout guard); a second admin unblocks the first.
    #[tokio::test]
    async fn last_admin_credential_cannot_be_disabled() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let state = endpoint_state(&path, Vec::new());
        assert!(
            state.config.proxy.api_key.is_none(),
            "no legacy admin in this fixture"
        );
        let (a, _) = state
            .issue_client_key("admin-a", None, crate::config::ClientKeyKind::Admin)
            .expect("issue a");
        assert!(matches!(
            state.set_client_key_suspended(&a.id, true),
            Err(KeyAdminError::LastAdmin)
        ));
        assert!(matches!(
            state.revoke_client_key(&a.id),
            Err(KeyAdminError::LastAdmin)
        ));
        let (b, _) = state
            .issue_client_key("admin-b", None, crate::config::ClientKeyKind::Admin)
            .expect("issue b");
        state
            .set_client_key_suspended(&a.id, true)
            .expect("now suspendable");
        // …and the guard moves to the remaining admin.
        assert!(matches!(
            state.revoke_client_key(&b.id),
            Err(KeyAdminError::LastAdmin)
        ));
    }

    /// Duplicate names among ACTIVE keys are refused (CLI resolves names to
    /// ids, so names must be unambiguous); a revoked key frees its name.
    #[tokio::test]
    async fn client_key_names_unique_among_active() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let state = endpoint_state(&path, Vec::new());
        // A legacy admin exists so the guard doesn't interfere.
        crate::config::update_path(&path, |c| {
            c.proxy.api_key = Some("lm-admin".into());
        })
        .expect("seed");
        let (first, _) = state
            .issue_client_key("pc-a", None, crate::config::ClientKeyKind::Default)
            .expect("issue");
        assert!(matches!(
            state.issue_client_key("pc-a", None, crate::config::ClientKeyKind::Default),
            Err(KeyAdminError::NameTaken(_))
        ));
        state.revoke_client_key(&first.id).expect("revoke");
        state
            .issue_client_key("pc-a", None, crate::config::ClientKeyKind::Default)
            .expect("revoked name is reusable");
    }

    // ---- C11: login status carries device-flow verification fields ----
    #[tokio::test]
    async fn c11_login_status_carries_verification_uri_while_pending() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let state = endpoint_state(&path, vec![oauth_account("keep")]);
        assert!(state.logins.begin("st-1".to_string()));
        state.logins.set_verification(
            "st-1",
            "https://x.ai/device?code=ABCD".to_string(),
            "ABCD-EFGH".to_string(),
        );
        let response = login_status_endpoint(
            State(state.clone()),
            axum::extract::Query(LoginStatusQuery {
                state: "st-1".to_string(),
            }),
        )
        .await;
        let body = response_json(response).await;
        assert_eq!(body["phase"], "pending");
        assert_eq!(body["verification_uri"], "https://x.ai/device?code=ABCD");
        assert_eq!(body["user_code"], "ABCD-EFGH");
        // Non-grok pending logins (no verification published) stay minimal.
        assert!(!state.logins.begin("st-1b".to_string()), "single slot");
    }

    #[tokio::test]
    async fn add_account_persists_apikey_masks_response_and_reloads_pool() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let state = endpoint_state(&path, vec![oauth_account("keep")]);

        let response = add_account_endpoint(
            State(state.clone()),
            axum::extract::Json(AddAccountRequest {
                create_only: false,
                web_login_name: None,
                name: Some("api-mine".into()),
                api_key: "sk-ant-api03-SUPERSECRETVALUE".into(),
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        assert_eq!(body["ok"], true);
        assert_eq!(body["name"], "api-mine");
        assert_eq!(body["type"], "apikey");
        assert_eq!(body["added"], true);
        // Response echoes ONLY a masked key — never the raw secret.
        assert_eq!(body["api_key_masked"], "sk-ant-api03-SU...");
        let masked = body["api_key_masked"].as_str().expect("masked");
        assert!(
            !masked.contains("SUPERSECRET"),
            "raw key must not leak: {masked}"
        );

        // Persisted via read-merge-write: the seeded account is preserved and
        // the new apikey account is on disk with the real (unmasked) key.
        let on_disk = crate::config::load_path(&path).expect("reload");
        let names: Vec<&str> = on_disk.accounts.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, vec!["keep", "api-mine"]);
        match &on_disk.accounts[1].credential {
            AccountCredential::Apikey { api_key } => {
                assert_eq!(api_key, "sk-ant-api03-SUPERSECRETVALUE")
            }
            other => panic!("expected apikey, got {other:?}"),
        }

        // Live pool reflects the add with no restart.
        let live: Vec<String> = state
            .pool
            .snapshot()
            .accounts
            .iter()
            .map(|a| a.id.0.clone())
            .collect();
        assert!(
            live.contains(&"api-mine".to_string()),
            "live pool reloaded: {live:?}"
        );
    }

    #[tokio::test]
    async fn add_account_assigns_default_name_when_omitted() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let state = endpoint_state(&path, vec![apikey_account("api-1")]);

        let response = add_account_endpoint(
            State(state),
            axum::extract::Json(AddAccountRequest {
                create_only: false,
                web_login_name: None,
                name: None,
                api_key: "sk-ant-api03-ANOTHERONE".into(),
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        // Next free `api-N`, computed off the fresh on-disk state.
        assert_eq!(body["name"], "api-2");
    }

    #[tokio::test]
    async fn add_account_rejects_empty_key() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let state = endpoint_state(&path, vec![]);

        let response = add_account_endpoint(
            State(state),
            axum::extract::Json(AddAccountRequest {
                create_only: false,
                web_login_name: None,
                name: None,
                api_key: "   ".into(),
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        // Nothing written.
        let on_disk = crate::config::load_path(&path).expect("reload");
        assert!(on_disk.accounts.is_empty());
    }

    #[tokio::test]
    async fn remove_account_preserves_others_and_reloads_pool() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let state = endpoint_state(
            &path,
            vec![oauth_account("a"), apikey_account("b"), oauth_account("c")],
        );

        let response = remove_account_endpoint(
            State(state.clone()),
            axum::extract::Json(RemoveAccountRequest {
                guard: AccountGuard::default(),
                name: "b".into(),
                confirm: true,
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        assert_eq!(body["ok"], true);
        assert_eq!(body["removed"], true);

        // Read-merge-write removal preserves the other accounts.
        let on_disk = crate::config::load_path(&path).expect("reload");
        let names: Vec<&str> = on_disk.accounts.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, vec!["a", "c"]);

        // Live pool dropped the removed account with no restart.
        let live: Vec<String> = state
            .pool
            .snapshot()
            .accounts
            .iter()
            .map(|a| a.id.0.clone())
            .collect();
        assert_eq!(live, vec!["a".to_string(), "c".to_string()]);
    }

    #[tokio::test]
    async fn remove_account_requires_confirmation() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let state = endpoint_state(&path, vec![oauth_account("a")]);

        let response = remove_account_endpoint(
            State(state),
            axum::extract::Json(RemoveAccountRequest {
                guard: AccountGuard::default(),
                name: "a".into(),
                confirm: false,
            }),
        )
        .await;
        // No confirm → 400, and the account is left untouched (never silent).
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let on_disk = crate::config::load_path(&path).expect("reload");
        assert_eq!(on_disk.accounts.len(), 1);
        assert_eq!(on_disk.accounts[0].name, "a");
    }

    #[tokio::test]
    async fn remove_account_unknown_name_is_404() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let state = endpoint_state(&path, vec![oauth_account("a")]);

        let response = remove_account_endpoint(
            State(state),
            axum::extract::Json(RemoveAccountRequest {
                guard: AccountGuard::default(),
                name: "ghost".into(),
                confirm: true,
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    // --- issue #4: inject an OAuth/Codex account from the dashboard ---------

    fn codex_account(name: &str, account_id: &str) -> AccountConfig {
        AccountConfig {
            name: name.to_string(),
            // A realistic single-token Bearer access token (no `:`/whitespace
            // inside) so the mask span covers the whole secret.
            credential: AccountCredential::Codex {
                account_id: account_id.to_string(),
                access_token: "Bearer eyJhbGciLONGSECRETACCESSTOKENPART".to_string(),
                refresh_token: format!("crt-{name}"),
                expires_at_ms: 0,
                last_refresh_ms: None,
            },
        }
    }

    /// An oauth account whose access token looks like a real Anthropic OAuth
    /// token so `mask_credentials` (which keys off `sk-ant-`) actually masks it.
    fn oauth_account_realistic(name: &str, uuid: &str) -> AccountConfig {
        AccountConfig {
            name: name.to_string(),
            credential: AccountCredential::Oauth {
                account_uuid: uuid.to_string(),
                access_token: "sk-ant-oat01-SUPERSECRETACCESSTOKENVALUE".to_string(),
                refresh_token: "sk-ant-ort01-SECRETREFRESH".to_string(),
                expires_at_ms: 1_700_000_000_000,
                tier: Some("max".into()),
                last_refresh_ms: Some(1_699_990_000_000),
                login_expires_at_ms: None,
            },
        }
    }

    fn openrouter_account_named(name: &str, key: &str, label: &str) -> AccountConfig {
        AccountConfig {
            name: name.to_string(),
            credential: AccountCredential::OpenRouter {
                api_key: key.to_string(),
                label: label.to_string(),
            },
        }
    }

    #[tokio::test]
    async fn web_create_only_pool_preserves_a_concurrent_writers_mode() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let state = endpoint_state(&path, Vec::new());
        let guarded = || {
            serde_json::from_value::<PoolUpsertRequest>(serde_json::json!({
                "name":"studio","mode":"default","create_only":true
            }))
            .unwrap()
        };

        // The operator creates the pool after the browser's roster check.
        let request = guarded();
        state
            .upsert_pool("studio", Some(crate::config::SchedulerMode::RoundRobin))
            .unwrap();
        let before = std::fs::read(&path).unwrap();
        let r = pools_upsert_endpoint(State(state.clone()), pool_request(request)).await;
        assert_eq!(r.status(), StatusCode::CONFLICT);
        assert_eq!(response_json(r).await["error"]["type"], "duplicate");
        assert_eq!(std::fs::read(&path).unwrap(), before);

        // The original CLI/API contract still replaces the mode.
        let plain =
            serde_json::from_value(serde_json::json!({"name":"studio","mode":"default"})).unwrap();
        let r = pools_upsert_endpoint(State(state.clone()), pool_request(plain)).await;
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(response_json(r).await["entry"]["created"], false);
        state.remove_pool("studio").unwrap();
        let r = pools_upsert_endpoint(State(state), pool_request(guarded())).await;
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(
            response_json(r).await["entry"],
            serde_json::json!({"name":"studio","mode":"default","created":true})
        );
    }

    #[tokio::test]
    async fn web_expected_type_rechecks_all_manager_writes_against_the_merged_config() {
        use serde_json::json;
        for replacement in [
            Some(apikey_account("seat")),
            Some(codex_account("seat", "other")),
            None,
        ] {
            for action in ["pause", "remove", "assign"] {
                let dir = TempDir::new();
                let path = dir.path().join("llmux.json");
                let state = endpoint_state(&path, vec![oauth_account("seat")]);
                // The live dashboard has the original subscription. A second
                // writer changed the file before the guarded operation.
                crate::config::update_path(&path, |c| {
                    c.accounts = replacement.clone().into_iter().collect();
                })
                .unwrap();
                let before = std::fs::read(&path).unwrap();
                let response = match action {
                    "pause" => {
                        pause_account_endpoint(
                            State(state),
                            axum::extract::Json(
                                serde_json::from_value(json!({
                                    "account":"seat","paused":true,"expected_type":"oauth"
                                }))
                                .unwrap(),
                            ),
                        )
                        .await
                    }
                    "remove" => {
                        remove_account_endpoint(
                            State(state),
                            axum::extract::Json(
                                serde_json::from_value(json!({
                                    "name":"seat","confirm":true,"expected_type":"oauth"
                                }))
                                .unwrap(),
                            ),
                        )
                        .await
                    }
                    _ => {
                        pools_assign_endpoint(
                            State(state),
                            pool_request(
                                serde_json::from_value(json!({
                                    "account":"seat","pool":"shared","expected_type":"oauth"
                                }))
                                .unwrap(),
                            ),
                        )
                        .await
                    }
                };
                assert_eq!(response.status(), StatusCode::CONFLICT, "{action}");
                assert_eq!(response_json(response).await["error"]["type"], "stale");
                assert_eq!(std::fs::read(&path).unwrap(), before);
            }
        }
    }

    fn web_injection(
        account: AccountConfig,
        preferred: &str,
    ) -> axum::extract::Json<InjectAccountRequest> {
        let mut body = serde_json::to_value(account).unwrap();
        body["web_login_name"] = preferred.into();
        axum::extract::Json(serde_json::from_value(body).unwrap())
    }

    #[tokio::test]
    async fn web_guard_preserves_identity_and_normal_names_without_an_upsert_by_label() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let state = endpoint_state(&path, Vec::new());
        let first = web_injection(codex_account("codex:me~first", "one"), "codex:me");
        let r = inject_account_endpoint(State(state.clone()), first).await;
        assert_eq!(r.status(), StatusCode::OK);
        let body = response_json(r).await;
        assert_eq!(body["name"], "codex:me");
        assert_eq!(body["added"], true);

        let mut replacement = codex_account("codex:changed~second", "one");
        if let AccountCredential::Codex {
            access_token,
            refresh_token,
            ..
        } = &mut replacement.credential
        {
            *access_token = "new-session".into();
            *refresh_token = "new-refresh".into();
        }
        let again = web_injection(replacement, "codex:changed");
        let r = inject_account_endpoint(State(state.clone()), again).await;
        assert_eq!(r.status(), StatusCode::OK);
        let body = response_json(r).await;
        assert_eq!(body["name"], "codex:me");
        assert_eq!(body["added"], false);
        let saved = crate::config::load_path(&path).unwrap().accounts;
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].name, "codex:me");
        assert!(
            matches!(&saved[0].credential,AccountCredential::Codex{access_token,refresh_token,..}
            if access_token=="new-session" && refresh_token=="new-refresh")
        );

        // The ordinary TUI/CLI contract still permits an upsert by local name.
        state
            .inject_account(codex_account("codex:me", "two"))
            .unwrap();
        let rows = crate::config::load_path(&path).unwrap().accounts;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].credential.account_uuid(), Some("two"));
    }

    #[tokio::test]
    async fn browser_login_checks_live_and_pending_upstreams_independently() {
        for live in [true, false] {
            let dir = TempDir::new();
            let path = dir.path().join("llmux.json");
            let mut state = endpoint_state(&path, Vec::new());
            let custom = "https://custom-backend.example.test";
            if live {
                state.config.codex.upstream = custom.into();
            } else {
                crate::config::update_path(&path, |c| c.codex.upstream = custom.into()).unwrap();
            }
            let before = std::fs::read(&path).unwrap();
            let injection = web_injection(codex_account("codex:sample", "new"), "codex:sample");
            let result = inject_account_endpoint(State(state), injection).await;
            assert_eq!(result.status(), StatusCode::PRECONDITION_FAILED);
            assert_eq!(before, std::fs::read(&path).unwrap());
        }
    }

    #[tokio::test]
    async fn web_guard_refuses_collisions_introduced_after_a_stale_snapshot() {
        for winner in [
            codex_account("codex:shared", "other"),
            apikey_account("codex:shared"),
            oauth_account_realistic("claude:old", "same-id"),
        ] {
            let dir = TempDir::new();
            let path = dir.path().join("llmux.json");
            let state = endpoint_state(&path, Vec::new());
            let stale = web_injection(
                codex_account("codex:shared~random", "same-id"),
                "codex:shared",
            );
            // Another writer lands between the helper's preflight and injection.
            crate::config::update_path(&path, |cfg| cfg.accounts.push(winner.clone())).unwrap();
            let before = std::fs::read(&path).unwrap();
            let r = inject_account_endpoint(State(state), stale).await;
            assert_eq!(r.status(), StatusCode::CONFLICT);
            assert_eq!(std::fs::read(&path).unwrap(), before);
        }
    }

    #[tokio::test]
    async fn web_guard_create_only_protects_both_subscription_and_api_key() {
        for winner in [apikey_account("taken"), codex_account("taken", "stable")] {
            let dir = TempDir::new();
            let path = dir.path().join("llmux.json");
            let state = endpoint_state(&path, Vec::new());
            crate::config::update_path(&path, |cfg| cfg.accounts.push(winner.clone())).unwrap();
            let before = std::fs::read(&path).unwrap();
            let guarded: AddAccountRequest = serde_json::from_value(serde_json::json!({
                "name":"taken","api_key":"new-key","create_only":true
            }))
            .unwrap();
            let r = add_account_endpoint(State(state.clone()), axum::extract::Json(guarded)).await;
            assert_eq!(r.status(), StatusCode::CONFLICT);
            assert_eq!(std::fs::read(&path).unwrap(), before);
            let (_, outcome) = state.add_apikey_account(Some("taken"), "new-key").unwrap();
            assert_eq!(outcome, crate::config::Upsert::Updated);
        }
    }

    #[tokio::test]
    async fn web_guard_create_only_uses_requested_label_and_reserves_legacy_names() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let mut legacy = apikey_account("previous~abcdefghijklmnopqrstuv");
        legacy.credential = AccountCredential::Apikey {
            api_key: "prior-key".into(),
        };
        let state = endpoint_state(&path, vec![legacy, codex_account("taken", "stable")]);
        for (preferred, status) in [
            ("taken", StatusCode::CONFLICT),
            ("previous", StatusCode::CONFLICT),
            ("fresh", StatusCode::OK),
            ("fresh", StatusCode::CONFLICT),
        ] {
            let request: AddAccountRequest = serde_json::from_value(serde_json::json!({
                "name":format!("{preferred}~ABCDEFGHIJKLMNOPQRSTUV"),
                "api_key":"synthetic-key","create_only":true,"web_login_name":preferred
            }))
            .unwrap();
            let before = std::fs::read(&path).unwrap();
            let r = add_account_endpoint(State(state.clone()), axum::extract::Json(request)).await;
            assert_eq!(r.status(), status);
            if status == StatusCode::OK {
                let body = response_json(r).await;
                assert_eq!(body["added"], true);
                assert_eq!(body["name"], "fresh");
            } else {
                assert_eq!(std::fs::read(&path).unwrap(), before);
            }
        }
        let rows = crate::config::load_path(&path).unwrap().accounts;
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[2].name, "fresh");
        assert_eq!(rows[1].credential.kind(), "codex");
    }

    /// `/llmux/inject-account` must not let a caller-supplied name decide
    /// openrouter identity, and must cope with `run_login` handing over an
    /// EMPTY name (it defers naming here on purpose, so it never computes one
    /// from a snapshot it would then race).
    ///
    /// Oauth/codex/grok credentials carry an `account_uuid`, so
    /// `upsert_account` dedupes them whatever they are called. An openrouter
    /// credential has none — its KEY is the identity — so without derivation
    /// the cases below produce a duplicated credential (one key, two accounts,
    /// double-counted quota), an overwritten one (two keys, one account), or
    /// an account literally named "".
    #[tokio::test]
    async fn inject_openrouter_account_derives_the_name_from_the_key() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let state = endpoint_state(&path, Vec::new());

        async fn inject(state: AppState, account: AccountConfig) -> serde_json::Value {
            let r = inject_account_endpoint(
                State(state),
                axum::extract::Json(InjectAccountRequest {
                    web_login_name: None,
                    account,
                }),
            )
            .await;
            assert_eq!(r.status(), StatusCode::OK);
            response_json(r).await
        }

        // 1. `run_login`'s shape: an EMPTY name, labelled "work".
        let body = inject(
            state.clone(),
            openrouter_account_named("", "sk-or-v1-AAA", "work"),
        )
        .await;
        assert_eq!(body["name"], "or:work", "empty name must never persist");

        // 2. The SAME key under a caller-chosen name lands on the same account.
        let body = inject(
            state.clone(),
            openrouter_account_named("or:something-else", "sk-or-v1-AAA", ""),
        )
        .await;
        assert_eq!(body["name"], "or:work", "same key keeps its account");
        assert_eq!(body["added"], false, "updated, not added");

        // 3. A DIFFERENT key sharing the label must NOT overwrite it.
        let body = inject(
            state.clone(),
            openrouter_account_named("or:work", "sk-or-v1-BBB", "work"),
        )
        .await;
        assert_eq!(body["name"], "or:work-2");
        assert_eq!(body["added"], true);

        let on_disk = crate::config::load_path(&path).expect("reload");
        let names: Vec<&str> = on_disk.accounts.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["or:work", "or:work-2"],
            "two keys, two accounts"
        );
        let keys: Vec<&str> = on_disk
            .accounts
            .iter()
            .filter_map(|a| match &a.credential {
                AccountCredential::OpenRouter { api_key, .. } => Some(api_key.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            keys,
            vec!["sk-or-v1-AAA", "sk-or-v1-BBB"],
            "no key silently replaced"
        );
    }

    #[tokio::test]
    async fn inject_oauth_account_persists_masks_and_reloads_pool() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        // Seed an existing account that MUST survive the inject.
        let state = endpoint_state(&path, vec![apikey_account("keep")]);

        let injected = oauth_account_realistic("claude:me@example.com", "uuid-new");
        let response = inject_account_endpoint(
            State(state.clone()),
            axum::extract::Json(InjectAccountRequest {
                web_login_name: None,
                account: injected.clone(),
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        assert_eq!(body["ok"], true);
        assert_eq!(body["name"], "claude:me@example.com");
        assert_eq!(body["type"], "oauth");
        assert_eq!(body["added"], true);
        // The access token is echoed ONLY masked — never the raw secret.
        let masked = body["access_token_masked"].as_str().expect("masked");
        assert_eq!(masked, "sk-ant-oat01-SU...");
        assert!(
            !masked.contains("SUPERSECRETACCESSTOKENVALUE"),
            "raw token leaked: {masked}"
        );

        // Read-merge-write: the seeded account is preserved and the oauth
        // credential is on disk with its real (unmasked) tokens.
        let on_disk = crate::config::load_path(&path).expect("reload");
        let names: Vec<&str> = on_disk.accounts.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, vec!["keep", "claude:me@example.com"]);
        match &on_disk.accounts[1].credential {
            AccountCredential::Oauth {
                account_uuid,
                access_token,
                tier,
                ..
            } => {
                assert_eq!(account_uuid, "uuid-new");
                assert_eq!(access_token, "sk-ant-oat01-SUPERSECRETACCESSTOKENVALUE");
                assert_eq!(tier.as_deref(), Some("max"));
            }
            other => panic!("expected oauth, got {other:?}"),
        }

        // Live pool reflects the inject with no restart.
        let live: Vec<String> = state
            .pool
            .snapshot()
            .accounts
            .iter()
            .map(|a| a.id.0.clone())
            .collect();
        assert!(
            live.contains(&"claude:me@example.com".to_string()),
            "live pool reloaded: {live:?}"
        );
    }

    #[tokio::test]
    async fn inject_codex_account_persists_and_masks() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let state = endpoint_state(&path, vec![oauth_account("a")]);

        let response = inject_account_endpoint(
            State(state.clone()),
            axum::extract::Json(InjectAccountRequest {
                web_login_name: None,
                account: codex_account("codex:me@example.com", "chatgpt-acct-1"),
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        assert_eq!(body["type"], "codex");
        assert_eq!(body["name"], "codex:me@example.com");
        // `Bearer …` is masked to the first 20 chars + `...`.
        let masked = body["access_token_masked"].as_str().expect("masked");
        assert_eq!(masked, "Bearer eyJhbGciLONGS...");
        assert!(
            !masked.contains("SECRETACCESSTOKENPART"),
            "raw token leaked: {masked}"
        );

        let on_disk = crate::config::load_path(&path).expect("reload");
        // Other account preserved; codex added.
        let names: Vec<&str> = on_disk.accounts.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, vec!["a", "codex:me@example.com"]);
        assert!(matches!(
            on_disk.accounts[1].credential,
            AccountCredential::Codex { .. }
        ));
    }

    #[tokio::test]
    async fn inject_oauth_relogin_updates_by_uuid_not_duplicates() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        // Existing oauth account with the SAME uuid the re-login will carry.
        let state = endpoint_state(&path, vec![oauth_account_realistic("claude:old", "uuid-x")]);

        // Re-login: same uuid, new name (profile email changed) — must UPDATE
        // the existing entry, not add a second one (dedup by account_uuid),
        // KEEPING the established name (`docs/keys-history/relogin-trace.md`
        // B6) and reporting that resolved name back to the caller.
        let mut relogin = oauth_account_realistic("claude:new", "uuid-x");
        if let AccountCredential::Oauth { access_token, .. } = &mut relogin.credential {
            *access_token = "sk-ant-oat01-ROTATEDTOKENVALUE".to_string();
        }
        let response = inject_account_endpoint(
            State(state.clone()),
            axum::extract::Json(InjectAccountRequest {
                web_login_name: None,
                account: relogin,
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        assert_eq!(body["added"], false, "re-login updates, never adds");
        assert_eq!(
            body["name"], "claude:old",
            "the response reports the resolved roster name, not the request's label"
        );

        let on_disk = crate::config::load_path(&path).expect("reload");
        assert_eq!(on_disk.accounts.len(), 1, "no duplicate from re-login");
        assert_eq!(on_disk.accounts[0].name, "claude:old");
        match &on_disk.accounts[0].credential {
            AccountCredential::Oauth { access_token, .. } => assert_eq!(
                access_token, "sk-ant-oat01-ROTATEDTOKENVALUE",
                "the credential IS replaced"
            ),
            other => panic!("unexpected credential {other:?}"),
        }
    }

    #[tokio::test]
    async fn inject_rejects_apikey_credential() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let state = endpoint_state(&path, vec![]);

        // An apikey credential is the wrong endpoint (/add-account handles it,
        // no browser needed) — inject must refuse with a 400 and write nothing.
        let response = inject_account_endpoint(
            State(state),
            axum::extract::Json(InjectAccountRequest {
                web_login_name: None,
                account: apikey_account("api-1"),
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let on_disk = crate::config::load_path(&path).expect("reload");
        assert!(on_disk.accounts.is_empty(), "nothing persisted");
    }

    #[tokio::test]
    async fn inject_rejects_empty_name() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let state = endpoint_state(&path, vec![]);

        let mut acct = oauth_account_realistic("", "uuid-z");
        acct.name = "   ".into();
        let response = inject_account_endpoint(
            State(state),
            axum::extract::Json(InjectAccountRequest {
                web_login_name: None,
                account: acct,
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    // --- email_anonymous: status surface + settings endpoint ----------------

    #[test]
    fn status_json_reports_email_anonymous_but_keeps_names_real() {
        // T1 (SSOT): the flag is surfaced, but the API data itself is NEVER
        // masked — islands' OFF state and its mosaic both need real names.
        let now = SystemTime::now();
        let pool = AccountPool::new(&[oauth_account("me@real-domain.com")]);
        pool.evaluate(None, &params(), now);
        let doc = status_json(
            &pool.snapshot(),
            &UsageTotals::default(),
            &params(),
            now,
            &ServerMeta {
                pid: 1,
                uptime_secs: 0,
                port: 0,
                email_anonymous: true,
                usage_controls: Default::default(),
                plans: Default::default(),
                routing_enabled: true,
                key_names: Default::default(),
            },
        );
        assert_eq!(doc["email_anonymous"], true);
        assert_eq!(
            doc["accounts"][0]["name"], "me@real-domain.com",
            "API names stay real; masking is a display concern"
        );
    }

    #[tokio::test]
    async fn settings_ack_round_trips_typed() {
        // The TUI parses the endpoint's body as a TYPED SettingsAck and
        // refuses to act on anything else — pin the wire contract here so
        // the two sides cannot drift silently. An empty `{}` must FAIL the
        // typed parse (unverified, never a confirmed no-change).
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let state = endpoint_state(&path, vec![oauth_account("a")]);
        let response = settings_endpoint(
            State(state.clone()),
            axum::extract::Json(SettingsRequest {
                tui_effects: Some(false),
                raw_io_max_body_bytes: Some(1_048_576),
                ..Default::default()
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let ack: SettingsAck = serde_json::from_slice(&bytes).expect("typed ack parses");
        assert!(ack.ok);
        assert_eq!(ack.applied, vec!["tui_effects"]);
        assert_eq!(ack.restart_required, vec!["raw_io_max_body_bytes"]);
        assert!(
            serde_json::from_str::<SettingsAck>("{}").is_err(),
            "an empty object must not read as a verified ack"
        );
    }

    #[tokio::test]
    async fn settings_rejects_raw_io_retention_before_applying_any_fields() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let state = endpoint_state(&path, vec![]);
        let before = std::fs::read(&path).expect("seed config");

        for days in [0, 7] {
            let req = serde_json::from_value(serde_json::json!({
                "raw_io_retention_days": days,
                "email_anonymous": true,
                "raw_io_max_body_bytes": 1024
            }))
            .expect("legacy settings request");
            let response = settings_endpoint(State(state.clone()), axum::extract::Json(req)).await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            let body = response_json(response).await;
            assert!(body["error"]["message"]
                .as_str()
                .expect("rejection reason")
                .contains("raw_io_retention_days: removed"));
            assert!(!state.email_anonymous.load(Ordering::Relaxed));
            assert_eq!(std::fs::read(&path).expect("unchanged config"), before);
        }
    }

    #[tokio::test]
    async fn apply_settings_validates_flips_live_and_reports_restart() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let state = endpoint_state(&path, vec![oauth_account("a")]);

        // Invalid values are rejected BEFORE any write (atomic apply).
        for bad in [
            SettingsRequest {
                seven_day_max: Some(1.5),
                ..Default::default()
            },
            SettingsRequest {
                quota_display: Some("sideways".into()),
                ..Default::default()
            },
            SettingsRequest {
                usage_max_age_secs: Some(4),
                ..Default::default()
            },
            SettingsRequest {
                routing_default_group: Some("frontier".into()),
                ..Default::default()
            },
            SettingsRequest {
                upstream: Some("ftp://nope".into()),
                ..Default::default()
            },
        ] {
            apply_settings(&state, &bad).expect_err("invalid value rejected");
        }
        let on_disk = crate::config::load_path(&path).expect("reload");
        assert_eq!(
            on_disk.scheduler.seven_day_max,
            crate::config::SchedulerConfig::default().seven_day_max,
            "rejected request wrote nothing (default intact)"
        );

        // A mixed live + restart-required request applies both classes.
        let req = SettingsRequest {
            tui_effects: Some(false),
            routing_enabled: Some(true),
            seven_day_max: Some(0.5),
            raw_io_max_body_bytes: Some(1_048_576),
            ..Default::default()
        };
        let (applied, restart) = apply_settings(&state, &req).expect("valid");
        assert_eq!(
            applied,
            vec!["tui_effects", "routing_enabled", "seven_day_max"]
        );
        assert_eq!(restart, vec!["raw_io_max_body_bytes"]);
        // Live holders flipped (no restart)...
        assert!(!state.settings_live.tui_effects.load(Ordering::Relaxed));
        assert!(state.settings_live.routing_enabled.load(Ordering::Relaxed));
        assert_eq!(
            state.select_params().seven_day_max,
            0.5,
            "scheduler reads the live ceiling immediately"
        );
        // ...and everything persisted read-merge-write.
        let on_disk = crate::config::load_path(&path).expect("reload");
        assert!(!on_disk.tui_effects);
        assert!(on_disk.routing.enabled);
        assert_eq!(on_disk.scheduler.seven_day_max, 0.5);
        assert_eq!(on_disk.raw_io.max_body_bytes, 1_048_576);
        assert_eq!(on_disk.accounts.len(), 1, "accounts survive the merge");
    }

    /// `POST /llmux/settings` `{"tui_theme":…}`: persisted, live on the next
    /// dashboard document, reported as applied (never as restart-required),
    /// with the Islands echo untouched. The daemon always sends the theme,
    /// also when its config names none.
    #[tokio::test]
    async fn tui_theme_setting_persists_applies_live_and_reaches_the_document() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let state = endpoint_state(&path, vec![oauth_account("a")]);
        let shown = || {
            let doc = crate::dashboard::build_doc(&state, SystemTime::now());
            serde_json::to_value(&doc).expect("json")["tui_theme"].clone()
        };
        assert_eq!(shown(), "new", "a config that names no theme");
        assert_eq!(
            crate::config::load_path(&path).expect("reload").tui_theme,
            None
        );

        for name in ["classic", "new"] {
            let req: SettingsRequest =
                serde_json::from_value(serde_json::json!({ "tui_theme": name })).expect("request");
            let response = settings_endpoint(State(state.clone()), axum::extract::Json(req)).await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                response_json(response).await,
                serde_json::json!({
                    "ok": true,
                    "applied": ["tui_theme"],
                    "restart_required": [],
                    "email_anonymous": false
                })
            );
            assert_eq!(shown(), name);
            let on_disk = crate::config::load_path(&path).expect("reload");
            assert_eq!(on_disk.tui_theme.map(|t| t.as_str()), Some(name));
            assert_eq!(on_disk.accounts.len(), 1, "accounts survive the merge");
        }
    }

    /// A refused theme changes nothing, on disk or live: an unknown name is a
    /// 400 that names the field and takes a valid setting in the same request
    /// down with it; `null` is not "leave it"; and demo mode, whose config
    /// writes never reach the disk, refuses every request that carries one
    /// while it still takes the other settings.
    #[tokio::test]
    async fn tui_theme_setting_refusals_change_nothing() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let state = endpoint_state(&path, vec![oauth_account("a")]);
        let before = std::fs::read_to_string(&path).expect("seeded config");
        let unchanged = |what: &str| {
            let live = &state.settings_live;
            assert_eq!(live.tui_theme(), crate::config::TuiTheme::New, "{what}");
            assert!(live.tui_effects.load(Ordering::Relaxed), "{what}");
            let now = std::fs::read_to_string(&path).expect("config");
            assert_eq!(now, before, "{what}");
        };
        let mixed = |theme: &str| SettingsRequest {
            tui_theme: Some(theme.into()),
            tui_effects: Some(false),
            ..Default::default()
        };

        for bad in ["", "New", "dark"] {
            let response =
                settings_endpoint(State(state.clone()), axum::extract::Json(mixed(bad))).await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{bad:?}");
            let body = response_json(response).await.to_string();
            assert!(body.contains("tui_theme"), "{body}");
            unchanged(bad);
        }

        assert!(serde_json::from_str::<SettingsRequest>(r#"{"tui_theme":null}"#).is_err());
        // The TUI writes its unset fields out; the theme must not be one of
        // them, or every other setting it sends would be refused.
        let other = serde_json::to_string(&SettingsRequest {
            tui_effects: Some(false),
            ..Default::default()
        })
        .expect("json");
        assert!(!other.contains("tui_theme"), "{other}");
        serde_json::from_str::<SettingsRequest>(&other).expect("round trip");

        let refused = apply_settings_in(&state, &mixed("classic"), true).expect_err("demo mode");
        assert_eq!(refused, "tui_theme: read-only in demo mode");
        unchanged("demo mode");
        let effects = SettingsRequest {
            tui_effects: Some(false),
            ..Default::default()
        };
        let (applied, _) = apply_settings_in(&state, &effects, true).expect("other settings");
        assert_eq!(applied, vec!["tui_effects"]);
    }

    #[tokio::test]
    async fn settings_endpoint_flips_live_state_and_persists() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let state = endpoint_state(&path, vec![oauth_account("a")]);
        assert!(!state.email_anonymous.load(Ordering::Relaxed), "seed off");

        let response = settings_endpoint(
            State(state.clone()),
            axum::extract::Json(SettingsRequest {
                email_anonymous: Some(true),
                ..Default::default()
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        assert_eq!(body["ok"], true);
        assert_eq!(body["applied"][0], "email_anonymous");
        assert_eq!(
            body["email_anonymous"], true,
            "Islands contract: ack echoes the live value"
        );

        // Live effect, no restart (E3).
        assert!(state.email_anonymous.load(Ordering::Relaxed));
        // Persisted read-merge-write: the flag is on disk AND the seeded
        // account survived the write.
        let on_disk = crate::config::load_path(&path).expect("reload");
        assert!(on_disk.email_anonymous);
        assert_eq!(on_disk.accounts.len(), 1);

        // Flip back off through the same endpoint.
        let response = settings_endpoint(
            State(state.clone()),
            axum::extract::Json(SettingsRequest {
                email_anonymous: Some(false),
                ..Default::default()
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(!state.email_anonymous.load(Ordering::Relaxed));
        assert!(
            !crate::config::load_path(&path)
                .expect("reload")
                .email_anonymous
        );
    }

    /// Issue #115: the operator endpoint returns every account to cold —
    /// verified through the same snapshot `/llmux/status` serves.
    #[tokio::test]
    async fn reset_usage_endpoint_returns_every_account_to_cold() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let state = endpoint_state(&path, vec![oauth_account("a")]);
        state
            .pool
            .record_429(&AccountId("a".into()), None, SystemTime::now());
        assert!(
            state.pool.snapshot().accounts[0].cooldown_until.is_some(),
            "seed took"
        );

        let response = reset_usage_endpoint(State(state.clone())).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        assert_eq!(body["ok"], true);
        assert_eq!(body["accounts"], 1, "reports the accounts reset");

        let snap = &state.pool.snapshot().accounts[0];
        assert!(snap.cooldown_until.is_none(), "cooldown cleared");
        assert!(snap.seven_day.is_none(), "cold");
    }

    #[tokio::test]
    async fn settings_endpoint_empty_body_is_a_readback_noop() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let state = endpoint_state(&path, vec![]);
        state.email_anonymous.store(true, Ordering::Relaxed);

        let response = settings_endpoint(
            State(state.clone()),
            axum::extract::Json(SettingsRequest::default()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        assert_eq!(body["email_anonymous"], true, "reads back current value");
        // Nothing written: the on-disk config still says false.
        assert!(
            !crate::config::load_path(&path)
                .expect("reload")
                .email_anonymous
        );
    }

    /// The settings route sits on the shared `.route(...)` chain behind the
    /// `client_auth` middleware. Since the two-axis gate (multi-tenant #22)
    /// it is CONTROL plane: an admin credential is required even from
    /// loopback — keyless loopback resolves to the `local` tenant, which is
    /// data-plane only.
    #[test]
    fn settings_mutation_auth_follows_shared_gate() {
        use crate::proxy::keys::{KeyRegistry, Resolution};
        assert!(is_control_plane("/llmux/settings"));
        let mut config = Config::default();
        config.proxy.api_key = Some("lm-secret".into());
        let reg = KeyRegistry::from_config(&config);
        // Remote without key: denied outright.
        assert_eq!(reg.resolve(None, false), Resolution::Denied);
        // Remote with the legacy key: admin → control plane passes.
        match reg.resolve(Some("lm-secret"), false) {
            Resolution::Allowed(t) => assert!(t.admin),
            other => panic!("expected admin, got {other:?}"),
        }
        // Keyless loopback: allowed as `local` but NOT admin → the gate
        // 403s it on control routes.
        match reg.resolve(None, true) {
            Resolution::Allowed(t) => assert!(!t.admin),
            other => panic!("expected local tenant, got {other:?}"),
        }
    }

    /// An `EventsRequest` upsert body (all four fields present).
    fn upsert_req(id: &str, from: &str, to: &str, content: &str) -> EventsRequest {
        EventsRequest {
            remove: None,
            id: Some(id.into()),
            from: Some(from.into()),
            to: Some(to.into()),
            content: Some(content.into()),
        }
    }

    /// An `EventsRequest` remove body.
    fn remove_req(id: &str) -> EventsRequest {
        EventsRequest {
            remove: Some(id.into()),
            id: None,
            from: None,
            to: None,
            content: None,
        }
    }

    #[tokio::test]
    async fn events_endpoint_upserts_and_persists() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let state = endpoint_state(&path, vec![oauth_account("keep")]);

        // The example entry, with the compact local-time format and padded
        // whitespace to prove trimming.
        let response = events_endpoint(
            State(state.clone()),
            axum::extract::Json(upsert_req(
                "  20260712-fable5  ",
                "202607080000",
                "202607130000",
                "  Fable 5 Available until 7/12  ",
            )),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        assert_eq!(body["ok"], true);
        // The echoed list carries the trimmed, stored entry.
        assert_eq!(body["events"][0]["id"], "20260712-fable5");
        assert_eq!(body["events"][0]["from"], "202607080000");
        assert_eq!(body["events"][0]["to"], "202607130000");
        assert_eq!(body["events"][0]["content"], "Fable 5 Available until 7/12");

        // Persisted read-merge-write: the banner is on disk AND the seeded
        // account survived the write.
        let on_disk = crate::config::load_path(&path).expect("reload");
        assert_eq!(on_disk.events.len(), 1, "event persisted");
        assert_eq!(on_disk.events[0].id, "20260712-fable5");
        assert_eq!(on_disk.accounts.len(), 1, "seeded account preserved");

        // Live: the running daemon serves the new banner on the very next
        // dashboard document — no restart, no config reload. Both TUI backends
        // render this.
        let doc = crate::dashboard::build_doc(&state, SystemTime::now());
        assert_eq!(doc.events.len(), 1, "build_doc carries the event");
        assert_eq!(doc.events[0].content, "Fable 5 Available until 7/12");
    }

    #[tokio::test]
    async fn events_endpoint_upsert_is_idempotent_and_appends_new_ids() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let state = endpoint_state(&path, vec![]);

        // Same id twice with different content → ONE entry, replaced.
        events_endpoint(
            State(state.clone()),
            axum::extract::Json(upsert_req("a", "202607080000", "202607130000", "first")),
        )
        .await;
        let response = events_endpoint(
            State(state.clone()),
            axum::extract::Json(upsert_req("a", "202607080000", "202607130000", "second")),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        assert_eq!(body["events"].as_array().expect("array").len(), 1);
        assert_eq!(body["events"][0]["content"], "second", "same id replaced");

        // An IDENTICAL payload is a no-op that still 200s and keeps one entry.
        let response = events_endpoint(
            State(state.clone()),
            axum::extract::Json(upsert_req("a", "202607080000", "202607130000", "second")),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        assert_eq!(body["events"].as_array().expect("array").len(), 1);

        // A NEW id appends.
        let response = events_endpoint(
            State(state),
            axum::extract::Json(upsert_req("b", "202607080000", "202607130000", "other")),
        )
        .await;
        let body = response_json(response).await;
        assert_eq!(body["events"].as_array().expect("array").len(), 2);
        // On-disk order: replaced-in-place "a" first, appended "b" second.
        let on_disk = crate::config::load_path(&path).expect("reload");
        assert_eq!(on_disk.events[0].id, "a");
        assert_eq!(on_disk.events[1].id, "b");
    }

    #[tokio::test]
    async fn events_endpoint_removes_by_id_idempotently() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let state = endpoint_state(&path, vec![]);
        state
            .upsert_event(crate::config::EventBanner {
                id: "a".into(),
                from: "202607080000".into(),
                to: "202607130000".into(),
                content: "keep".into(),
            })
            .expect("seed a");
        state
            .upsert_event(crate::config::EventBanner {
                id: "b".into(),
                from: "202607080000".into(),
                to: "202607130000".into(),
                content: "drop".into(),
            })
            .expect("seed b");

        // Remove "b" → only "a" remains, on disk and live.
        let response =
            events_endpoint(State(state.clone()), axum::extract::Json(remove_req("b"))).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        assert_eq!(body["events"].as_array().expect("array").len(), 1);
        assert_eq!(body["events"][0]["id"], "a");
        let on_disk = crate::config::load_path(&path).expect("reload");
        assert_eq!(on_disk.events.len(), 1);
        assert_eq!(on_disk.events[0].id, "a");

        // Removing an absent id is idempotent — still 200, unchanged list.
        let response = events_endpoint(State(state), axum::extract::Json(remove_req("b"))).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        assert_eq!(body["events"].as_array().expect("array").len(), 1);
    }

    #[test]
    fn build_doc_seeds_events_from_config_at_boot() {
        // The live holder is seeded from `config.events` in `AppState::new`, so
        // a daemon booted with configured banners serves them in the FIRST
        // dashboard document — before any `POST /llmux/events`.
        let config = Config {
            accounts: vec![oauth_account("a")],
            events: vec![crate::config::EventBanner {
                id: "20260712-fable5".into(),
                from: "202607080000".into(),
                to: "202607130000".into(),
                content: "Fable 5 Available until 7/12".into(),
            }],
            ..Default::default()
        };
        let pool = AccountPool::new(&config.accounts);
        let state = AppState::new(config, pool, None, None).expect("state");
        let doc = crate::dashboard::build_doc(&state, SystemTime::now());
        assert_eq!(doc.events.len(), 1, "config events seeded into doc");
        assert_eq!(doc.events[0].id, "20260712-fable5");
    }

    #[tokio::test]
    async fn events_endpoint_rejects_invalid_upserts() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let state = endpoint_state(&path, vec![]);

        // Unparseable `from`.
        let bad_from = events_endpoint(
            State(state.clone()),
            axum::extract::Json(upsert_req("a", "not-a-time", "202607130000", "c")),
        )
        .await;
        assert_eq!(bad_from.status(), StatusCode::BAD_REQUEST);

        // `from` >= `to`.
        let inverted = events_endpoint(
            State(state.clone()),
            axum::extract::Json(upsert_req("a", "202607130000", "202607080000", "c")),
        )
        .await;
        assert_eq!(inverted.status(), StatusCode::BAD_REQUEST);

        // Blank id and blank content.
        let blank_id = events_endpoint(
            State(state.clone()),
            axum::extract::Json(upsert_req("  ", "202607080000", "202607130000", "c")),
        )
        .await;
        assert_eq!(blank_id.status(), StatusCode::BAD_REQUEST);
        let blank_content = events_endpoint(
            State(state.clone()),
            axum::extract::Json(upsert_req("a", "202607080000", "202607130000", "  ")),
        )
        .await;
        assert_eq!(blank_content.status(), StatusCode::BAD_REQUEST);

        // Missing fields (only id) → 400. Blank remove → 400.
        let missing = events_endpoint(
            State(state.clone()),
            axum::extract::Json(EventsRequest {
                remove: None,
                id: Some("a".into()),
                from: None,
                to: None,
                content: None,
            }),
        )
        .await;
        assert_eq!(missing.status(), StatusCode::BAD_REQUEST);
        let blank_remove =
            events_endpoint(State(state), axum::extract::Json(remove_req("  "))).await;
        assert_eq!(blank_remove.status(), StatusCode::BAD_REQUEST);

        // Nothing written across all rejections.
        assert!(crate::config::load_path(&path)
            .expect("reload")
            .events
            .is_empty());
    }

    // ---- gemini OAuth client not configured (llmux ships none) ----

    const GEMINI_NO_CLIENT: &str = "gemini OAuth client not configured: set gemini.client_id and \
        gemini.client_secret in llmux.json (or LLMUX_GEMINI_CLIENT_ID / \
        LLMUX_GEMINI_CLIENT_SECRET) — the daemon reads them at startup, so restart llmux after \
        setting them";

    /// The daemon-side Google login (the GUI/Islands path) refuses with the
    /// exact fix before any port is bound or browser opened.
    #[tokio::test]
    async fn gemini_login_without_an_oauth_client_fails_before_any_io() {
        let config = Config::default();
        let pool = AccountPool::new(&config.accounts);
        let mut state = AppState::new(config, pool, None, None).expect("state");
        state.config_path = None;
        state.gemini_oauth = None;

        let result = run_login(&state, crate::proxy::login::LoginProvider::Gemini, "st-1").await;

        assert_eq!(result.err().as_deref(), Some(GEMINI_NO_CLIENT));
    }

    /// A successful background refresh records when the sign-in ends (the
    /// token endpoint's `refresh_token_expires_in`) on the live credential,
    /// and the status document reports it.
    #[tokio::test]
    async fn background_refresh_records_the_login_end() {
        // First answer reports the sign-in's end with a short-lived token (so
        // the next pass refreshes again); the second omits the end.
        let hits = Arc::new(AtomicU64::new(0));
        let counter = hits.clone();
        let app = Router::new().route(
            "/v1/oauth/token",
            post(move || {
                let counter = counter.clone();
                async move {
                    let body = if counter.fetch_add(1, Ordering::SeqCst) == 0 {
                        r#"{"access_token":"at-new","refresh_token":"rt-new","expires_in":60,"refresh_token_expires_in":172800}"#
                    } else {
                        r#"{"access_token":"at-newer","refresh_token":"rt-newer","expires_in":28800}"#
                    };
                    ([(header::CONTENT_TYPE, "application/json")], body)
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock");
        let upstream = format!("http://{}", listener.local_addr().expect("addr"));
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let mut claude = oauth_account("a");
        if let AccountCredential::Oauth { expires_at_ms, .. } = &mut claude.credential {
            *expires_at_ms = 1;
        }
        let config = Config {
            upstream,
            accounts: vec![claude],
            ..Default::default()
        };
        let pool = AccountPool::new(&config.accounts);
        let mut state = AppState::new(config, pool.clone(), None, None).expect("state");
        state.config_path = None;
        let before = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);

        background_refresh_pass(&state).await;

        let snapshot = pool.snapshot();
        let ends = snapshot.accounts[0].login_expires_at_ms.expect("login end");
        assert!(ends >= before + 172_800_000, "{ends}");
        let meta = ServerMeta {
            pid: 1,
            uptime_secs: 0,
            port: 0,
            email_anonymous: false,
            usage_controls: Default::default(),
            plans: Default::default(),
            routing_enabled: true,
            key_names: Default::default(),
        };
        let doc = status_json(
            &snapshot,
            &UsageTotals::default(),
            &params(),
            SystemTime::now(),
            &meta,
        );
        assert_eq!(doc["accounts"][0]["login_expires_at_ms"], ends);

        // A later refresh that omits the end keeps the exact learned one.
        background_refresh_pass(&state).await;
        assert_eq!(hits.load(Ordering::SeqCst), 2, "refreshed again");
        let snapshot = pool.snapshot();
        assert!(matches!(
            pool.credential(&AccountId("a".into())),
            Some(AccountCredential::Oauth { access_token, .. }) if access_token == "at-newer"
        ));
        assert_eq!(snapshot.accounts[0].login_expires_at_ms, Some(ends));
        let doc = status_json(
            &snapshot,
            &UsageTotals::default(),
            &params(),
            SystemTime::now(),
            &meta,
        );
        assert_eq!(doc["accounts"][0]["login_expires_at_ms"], ends);
    }

    /// The 2026-11-13 failure end to end: the token endpoint answers
    /// `invalid_grant` / "Refresh token expired" to the background refresh.
    /// The account is benched as `login_expired`, and the status document
    /// names the cause, the why and the fix (the `llmux status` block and
    /// the TUI read these) instead of a bare `! 400 auth X`.
    #[tokio::test]
    async fn expired_refresh_token_is_benched_as_login_expired_with_its_fix() {
        let app = Router::new().route(
            "/v1/oauth/token",
            post(|| async {
                (
                    StatusCode::BAD_REQUEST,
                    [(header::CONTENT_TYPE, "application/json")],
                    r#"{"error":"invalid_grant","error_description":"Refresh token expired"}"#,
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock");
        let upstream = format!("http://{}", listener.local_addr().expect("addr"));
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let mut claude = oauth_account("a");
        if let AccountCredential::Oauth { expires_at_ms, .. } = &mut claude.credential {
            *expires_at_ms = 1;
        }
        let config = Config {
            upstream,
            accounts: vec![claude],
            ..Default::default()
        };
        let pool = AccountPool::new(&config.accounts);
        let mut state = AppState::new(config, pool.clone(), None, None).expect("state");
        state.config_path = None;

        background_refresh_pass(&state).await;

        let snapshot = pool.snapshot();
        let account = &snapshot.accounts[0];
        assert!(!account.healthy);
        assert_eq!(account.auth_failure_status, Some(400));
        assert_eq!(
            account.auth_failure.map(|f| f.cause),
            Some(crate::auth_cause::AuthCause::LoginExpired)
        );
        let meta = ServerMeta {
            pid: 1,
            uptime_secs: 0,
            port: 0,
            email_anonymous: false,
            usage_controls: Default::default(),
            plans: Default::default(),
            routing_enabled: true,
            key_names: Default::default(),
        };
        let doc = status_json(
            &snapshot,
            &UsageTotals::default(),
            &params(),
            SystemTime::now(),
            &meta,
        );
        let row = &doc["accounts"][0];
        assert_eq!(row["status"], "auth_failed");
        assert_eq!(row["blocked"], "! 400 login expired");
        assert_eq!(row["auth_failure"]["cause"], "login_expired");
        assert_eq!(row["auth_failure"]["needs_relogin"], true);
        assert_eq!(
            row["auth_failure"]["fix"],
            "sign in again on the daemon's host: `llmux login`"
        );
        assert!(row["auth_failure"]["since_ms"].as_u64().is_some());
        let history = state.hub.account_history.snapshot();
        assert!(
            history["a"]
                .iter()
                .any(|e| e.reason == "invalid_grant: refresh token expired"),
            "{history:?}"
        );
    }

    /// Without the OAuth client an expired gemini token can never be
    /// refreshed — so the background pass skips gemini accounts instead of
    /// picking that soonest expiry every pass and starving everyone else.
    /// The anthropic account due for a refresh gets it; the gemini account is
    /// left untouched and healthy.
    #[tokio::test]
    async fn background_refresh_skips_gemini_without_an_oauth_client() {
        let hits = Arc::new(AtomicU64::new(0));
        let counter = hits.clone();
        let app = Router::new().route(
            "/v1/oauth/token",
            post(move || {
                let counter = counter.clone();
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    (
                        [(header::CONTENT_TYPE, "application/json")],
                        r#"{"access_token":"at-new","refresh_token":"rt-new","expires_in":28800}"#,
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock");
        let upstream = format!("http://{}", listener.local_addr().expect("addr"));
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let gemini = AccountConfig {
            name: "gemini:g@example.com".into(),
            credential: AccountCredential::Gemini {
                email: "g@example.com".into(),
                access_token: "at-g".into(),
                refresh_token: "rt-g".into(),
                expires_at_ms: 1,
                project_id: "proj-1".into(),
                last_refresh_ms: None,
            },
        };
        let mut claude = oauth_account("a");
        if let AccountCredential::Oauth { expires_at_ms, .. } = &mut claude.credential {
            *expires_at_ms = now_ms + 3_600_000;
        }
        let mut config = Config {
            upstream: upstream.clone(),
            accounts: vec![gemini.clone(), claude],
            ..Default::default()
        };
        config.gemini.token_url = format!("{upstream}/gemini-token");
        let pool = AccountPool::new(&config.accounts);
        let mut state = AppState::new(config, pool.clone(), None, None).expect("state");
        state.config_path = None;
        state.gemini_oauth = None;

        background_refresh_pass(&state).await;

        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "the anthropic account was refreshed"
        );
        assert!(matches!(
            pool.credential(&AccountId("a".into())),
            Some(AccountCredential::Oauth { access_token, .. }) if access_token == "at-new"
        ));
        assert_eq!(
            pool.credential(&AccountId("gemini:g@example.com".into())),
            Some(gemini.credential),
            "the gemini account is left as it was"
        );
        assert!(pool.snapshot().accounts.iter().all(|a| a.healthy));
    }

    // ---- pools: membership + live routing (`.prd/28-account-lending-and-key-pools.md` W16) ----

    fn pool_entry(pool: &str) -> crate::config::AccountPool {
        crate::config::AccountPool {
            pool: pool.to_string(),
            until: None,
            until_source: None,
        }
    }

    fn pool_client_key(id: &str) -> crate::config::ClientKey {
        crate::config::ClientKey {
            id: id.to_string(),
            name: format!("name-{id}"),
            email: None,
            kind: crate::config::ClientKeyKind::Default,
            key_prefix: "lmk-test".into(),
            key_digest: format!("sha256:{id}"),
            account_manager_grant: None,
            retired_digests: Vec::new(),
            suspended: false,
            created_at_ms: 1,
            revoked_at_ms: None,
        }
    }

    fn pool_names(order: &[&str]) -> Vec<String> {
        order.iter().map(|n| n.to_string()).collect()
    }

    fn pool_ids(order: &[&str]) -> Vec<PoolId> {
        order.iter().map(|n| PoolId(n.to_string())).collect()
    }

    fn pool_of(state: &AppState, account: &str) -> PoolId {
        state
            .pool
            .snapshot()
            .accounts
            .iter()
            .find(|a| a.id.0 == account)
            .map(|a| a.pool.clone())
            .expect("account exists")
    }

    #[test]
    fn order_for_a_key_and_the_builtin_tenants() {
        let mut config = Config::default();
        config
            .pools
            .insert("lent".into(), crate::config::PoolConfig::default());
        config
            .pools
            .insert("team".into(), crate::config::PoolConfig::default());
        // Not normalized (a test literal never passes through load): the
        // routing normalizes and drops pools that do not exist itself.
        config.key_pools.insert(
            "k-1".into(),
            pool_names(&["shared", "team", "team", "ghost", "key:k-2", "lent"]),
        );
        config.key_pools.insert("k-3".into(), Vec::new());
        config.default_pools = pool_names(&["shared", "lent", "lent"]);
        let (routing, dropped) = PoolRouting::build(&config);
        assert_eq!(
            routing.order_for("k-1"),
            pool_ids(&["key:k-1", "team", "lent", "shared"])
        );
        // No entry: default_pools.
        assert_eq!(
            routing.order_for("k-2"),
            pool_ids(&["key:k-2", "lent", "shared"])
        );
        // An empty entry: no extras, not default_pools.
        assert_eq!(routing.order_for("k-3"), pool_ids(&["key:k-3", "shared"]));
        assert_eq!(routing.order_for("legacy"), pool_ids(&["lent", "shared"]));
        assert_eq!(routing.order_for("local"), pool_ids(&["lent", "shared"]));
        assert_eq!(
            dropped,
            [("k-1", "ghost"), ("k-1", "key:k-2")]
                .into_iter()
                .map(|(o, p)| (o.to_string(), p.to_string()))
                .collect()
        );

        // Shipped defaults: every tenant ends at shared.
        let (routing, dropped) = PoolRouting::build(&Config::default());
        assert!(dropped.is_empty());
        assert_eq!(routing.order_for("legacy"), pool_ids(&["shared"]));
        assert_eq!(routing.order_for("local"), pool_ids(&["shared"]));
        assert_eq!(routing.order_for("k-9"), pool_ids(&["key:k-9", "shared"]));
    }

    /// No walk visits a lane twice: a `key:*` name in `key_pools` or
    /// `default_pools` — the key's own pool or another key's — is never an
    /// extra pool, even while `pools` carries a `key:*` entry (a key pool's
    /// mode).
    #[test]
    fn order_for_never_walks_a_key_pool_as_an_extra() {
        let mut config = Config::default();
        config
            .pools
            .insert("lent".into(), crate::config::PoolConfig::default());
        for key in ["key:k-1", "key:k-2"] {
            config.pools.insert(
                key.into(),
                crate::config::PoolConfig {
                    mode: Some(crate::config::SchedulerMode::RoundRobin),
                },
            );
        }
        config
            .key_pools
            .insert("k-1".into(), pool_names(&["key:k-1", "lent", "key:k-2"]));
        config.default_pools = pool_names(&["key:k-1", "key:k-2", "lent"]);
        let (routing, _) = PoolRouting::build(&config);
        assert_eq!(
            routing.order_for("k-1"),
            pool_ids(&["key:k-1", "lent", "shared"])
        );
        assert_eq!(
            routing.order_for("k-2"),
            pool_ids(&["key:k-2", "lent", "shared"])
        );
        assert_eq!(routing.order_for("local"), pool_ids(&["lent", "shared"]));
        assert!(
            !routing.named.keys().any(|name| name.starts_with("key:")),
            "a key pool is never a named pool"
        );
    }

    #[test]
    fn eval_lanes_covers_every_lane_with_a_member() {
        let pool = AccountPool::new(&[
            oauth_account("a"),
            oauth_account("k"),
            oauth_account("t"),
            codex_account("cx", "acct-cx"),
        ]);
        let mut config = Config::default();
        config
            .pools
            .insert("team".into(), crate::config::PoolConfig::default());
        config
            .account_pools
            .insert("k".into(), pool_entry("key:k-1"));
        config.account_pools.insert("t".into(), pool_entry("team"));
        config.client_keys.push(pool_client_key("k-1"));
        pool.apply_pools(&config.pools, &config.account_pools, &live_key_ids(&config));
        let claude = Some(crate::routing::BackendGroup::Claude);
        let codex = Some(crate::routing::BackendGroup::Codex);
        assert_eq!(
            eval_lanes(&pool, true),
            vec![
                Lane::shared(claude),
                Lane::new(claude, PoolId::for_key("k-1")),
                Lane::new(claude, PoolId("team".into())),
                Lane::shared(codex),
            ]
        );
        assert_eq!(
            eval_lanes(&pool, false),
            vec![
                Lane::shared(None),
                Lane::new(None, PoolId::for_key("k-1")),
                Lane::new(None, PoolId("team".into())),
            ]
        );
        // A group's shared lane is evaluated even when every member is lent.
        let pool = AccountPool::new(&[oauth_account("k")]);
        pool.apply_pools(
            &std::collections::BTreeMap::new(),
            &config.account_pools,
            &live_key_ids(&config),
        );
        assert_eq!(
            eval_lanes(&pool, true),
            vec![
                Lane::shared(claude),
                Lane::new(claude, PoolId::for_key("k-1"))
            ]
        );
    }

    /// Scenario 10: a config carrying `account_pools` / `key_pools` /
    /// `default_pools`, applied at boot, puts every member in its lane and
    /// the routing in force — with no config write.
    /// `routing enabled` in the config tab is a live setting: background
    /// re-evaluation follows the switch, not the value read at boot.
    #[test]
    fn lane_evaluation_follows_the_live_routing_switch() {
        let config = Config {
            accounts: vec![oauth_account("a"), codex_account("cx", "acct-cx")],
            ..Default::default()
        };
        assert!(config.routing.enabled, "routing is on by default");
        let pool = AccountPool::new(&config.accounts);
        let state = AppState::new(config, pool, None, None).expect("state");
        let groups = |state: &AppState| -> Vec<_> {
            state
                .eval_lanes()
                .into_iter()
                .map(|lane| lane.group)
                .collect()
        };
        assert_eq!(
            groups(&state),
            [
                Some(crate::routing::BackendGroup::Claude),
                Some(crate::routing::BackendGroup::Codex)
            ]
        );
        state
            .settings_live
            .routing_enabled
            .store(false, Ordering::Relaxed);
        assert_eq!(groups(&state), [None], "one pool-wide lane");
    }

    #[test]
    fn scenario_10_pools_apply_at_boot_without_a_write() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let mut config = Config {
            accounts: vec![
                oauth_account("a"),
                oauth_account("k"),
                oauth_account("t"),
                oauth_account("x"),
            ],
            ..Default::default()
        };
        config.client_keys.push(pool_client_key("k-1"));
        config.pools.insert(
            "lent".into(),
            crate::config::PoolConfig {
                mode: Some(crate::config::SchedulerMode::RoundRobin),
            },
        );
        config
            .account_pools
            .insert("k".into(), pool_entry("key:k-1"));
        config.account_pools.insert("t".into(), pool_entry("lent"));
        config
            .account_pools
            .insert("x".into(), pool_entry("key:k-revoked"));
        config.key_pools.insert("k-1".into(), pool_names(&["lent"]));
        config.default_pools = pool_names(&["lent"]);
        crate::config::save_path(&path, &config).expect("seed");
        let before = std::fs::read(&path).expect("read");

        // Boot: load, build the state, run the boot evaluation.
        let config = crate::config::load_path(&path).expect("load");
        let pool = AccountPool::new(&config.accounts);
        let mut state = AppState::new(config, pool, None, None).expect("state");
        state.config_path = Some(path.clone());
        state.evaluate_lanes(&state.select_params(), SystemTime::now());

        assert_eq!(pool_of(&state, "a"), PoolId::shared());
        assert_eq!(pool_of(&state, "k"), PoolId::for_key("k-1"));
        assert_eq!(pool_of(&state, "t"), PoolId("lent".into()));
        assert_eq!(pool_of(&state, "x"), PoolId::shared(), "unknown key");
        let snapshot = state.pool.snapshot();
        let claude = Some(crate::routing::BackendGroup::Claude);
        let current = |lane: &Lane| {
            snapshot
                .current_in(lane, crate::scheduler::select::RequestScope::NonFable)
                .cloned()
        };
        assert_eq!(
            current(&Lane::new(claude, PoolId::for_key("k-1"))),
            Some(AccountId("k".into()))
        );
        assert_eq!(
            current(&Lane::new(claude, PoolId("lent".into()))),
            Some(AccountId("t".into()))
        );
        let shared = current(&Lane::shared(claude)).expect("shared current");
        assert!(["a", "x"].contains(&shared.0.as_str()));
        assert_eq!(
            crate::scheduler::select::lane_mode(
                &snapshot,
                &state.select_params(),
                &PoolId("lent".into())
            ),
            crate::config::SchedulerMode::RoundRobin
        );
        assert_eq!(
            state.pool_routing.order_for("k-1"),
            pool_ids(&["key:k-1", "lent", "shared"])
        );
        assert_eq!(
            state.pool_routing.order_for("legacy"),
            pool_ids(&["lent", "shared"])
        );
        assert_eq!(
            state.pool_routing.order_for("local"),
            pool_ids(&["lent", "shared"])
        );
        assert_eq!(std::fs::read(&path).expect("read"), before, "no write");
    }

    /// `.prd/28` W18 status read: each account's pool label (`global`, the
    /// key's name, the pool's name) and loan end, every lane's current, a key
    /// lane's current reading `active`; `current` / `current_by_group` stay
    /// the `shared` lane.
    #[test]
    fn status_json_reports_pool_labels_loan_ends_and_lane_currents() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let pool = AccountPool::new(&[oauth_account("a"), oauth_account("k"), oauth_account("t")]);
        let mut named = std::collections::BTreeMap::new();
        named.insert("team".to_string(), crate::config::PoolConfig::default());
        let mut assigned = std::collections::BTreeMap::new();
        assigned.insert(
            "k".to_string(),
            crate::config::AccountPool {
                pool: "key:k-1".into(),
                until: Some(1_800_000),
                until_source: Some("reset".into()),
            },
        );
        assigned.insert("t".to_string(), pool_entry("team"));
        let live: std::collections::BTreeSet<String> = ["k-1".to_string()].into_iter().collect();
        pool.apply_pools(&named, &assigned, &live);
        for lane in eval_lanes(&pool, true) {
            pool.evaluate_in(
                &lane,
                &params(),
                now,
                crate::scheduler::select::RequestScope::NonFable,
            );
        }
        let meta = ServerMeta {
            pid: 1,
            uptime_secs: 0,
            port: 0,
            email_anonymous: false,
            usage_controls: Default::default(),
            plans: Default::default(),
            routing_enabled: true,
            key_names: [("k-1".to_string(), "Z".to_string())].into_iter().collect(),
        };
        let doc = status_json(
            &pool.snapshot(),
            &UsageTotals::default(),
            &params(),
            now,
            &meta,
        );
        let account = |name: &str| {
            doc["accounts"]
                .as_array()
                .expect("accounts")
                .iter()
                .find(|a| a["name"] == name)
                .cloned()
                .unwrap_or_else(|| panic!("{name}"))
        };
        assert_eq!(account("a")["pool"], "shared");
        assert_eq!(account("a")["pool_label"], "global");
        assert_eq!(account("a")["pool_until"], serde_json::Value::Null);
        assert_eq!(account("k")["pool"], "key:k-1");
        assert_eq!(account("k")["pool_label"], "Z");
        assert_eq!(account("k")["pool_until"], 1_800_000);
        assert_eq!(account("t")["pool_label"], "team");
        // A subscription serving its key's lane is in use, not idle.
        assert_eq!(account("k")["status"], "active");
        assert_eq!(account("t")["status"], "active");
        assert_eq!(doc["current"], "a");
        assert_eq!(doc["current_by_group"], serde_json::json!({"claude": "a"}));
        assert_eq!(
            doc["current_by_lane"],
            serde_json::json!({
                "claude/shared": "a",
                "claude/key:k-1": "k",
                "claude/team": "t",
            })
        );
        // Per-lane blocks: shared, then the key's lane, then the named pool.
        let names: Vec<&str> = doc["accounts"]
            .as_array()
            .expect("accounts")
            .iter()
            .map(|a| a["name"].as_str().expect("name"))
            .collect();
        assert_eq!(names, vec!["a", "k", "t"]);
    }

    /// The local TUI's `R` reload goes through `apply_roster` (W18): a config
    /// read from disk re-applies the pause set, the ceilings and the pool
    /// membership with its loan end, not just the roster.
    #[test]
    fn apply_roster_re_applies_pause_limits_and_pools() {
        let config = Config {
            accounts: vec![oauth_account("a"), oauth_account("k")],
            client_keys: vec![pool_client_key("k-1")],
            ..Default::default()
        };
        let pool = AccountPool::new(&config.accounts);
        let state = AppState::new(config.clone(), pool, None, None).expect("state");
        let mut edited = config;
        edited.paused_accounts.insert("a".into());
        edited.account_limits.insert(
            "k".into(),
            crate::config::AccountLimits {
                seven_day_max: Some(0.5),
                fable_weekly_max: None,
            },
        );
        edited.account_pools.insert(
            "k".into(),
            crate::config::AccountPool {
                pool: "key:k-1".into(),
                until: Some(1_800_000_000),
                until_source: None,
            },
        );
        state.apply_roster(&edited);
        let snapshot = state.pool.snapshot();
        let get = |name: &str| {
            snapshot
                .accounts
                .iter()
                .find(|a| a.id.0 == name)
                .expect("account")
        };
        assert!(get("a").paused);
        assert_eq!(get("k").limits.seven_day_max, Some(0.5));
        assert_eq!(get("k").pool, PoolId::for_key("k-1"));
        assert_eq!(
            get("k").lend_until,
            Some(SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000))
        );
    }

    /// Rule 6 through the real key handlers: a suspended key keeps its
    /// dedicated subscription; a revoked key's returns to `shared` and the
    /// dead lane's current is dropped. The membership itself is applied by
    /// `apply_roster` (here through a pause toggle), and the routing holder
    /// follows every key mutation.
    #[test]
    fn key_lifecycle_moves_dedicated_members_back_to_shared() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let config = Config {
            accounts: vec![oauth_account("a"), oauth_account("k")],
            ..Default::default()
        };
        crate::config::save_path(&path, &config).expect("seed");
        let pool = AccountPool::new(&config.accounts);
        let mut state = AppState::new(config, pool, None, None).expect("state");
        state.config_path = Some(path.clone());
        let (key, _secret) = state
            .issue_client_key("pc-k", None, crate::config::ClientKeyKind::Default)
            .expect("issue");
        let lane = Lane::new(
            Some(crate::routing::BackendGroup::Claude),
            PoolId::for_key(&key.id),
        );
        crate::config::update_path(&path, |c| {
            c.pools
                .insert("lent".into(), crate::config::PoolConfig::default());
            c.account_pools
                .insert("k".into(), pool_entry(&format!("key:{}", key.id)));
            c.key_pools.insert(key.id.clone(), pool_names(&["lent"]));
        })
        .expect("assign");
        // A roster re-apply picks the assignment up and evaluates the lane.
        assert!(state.set_account_paused("a", false).expect("apply roster"));
        assert_eq!(pool_of(&state, "k"), PoolId::for_key(&key.id));
        let lane_current = |state: &AppState| {
            state
                .pool
                .snapshot()
                .current_in(&lane, crate::scheduler::select::RequestScope::NonFable)
                .cloned()
        };
        assert_eq!(lane_current(&state), Some(AccountId("k".into())));
        assert_eq!(
            state.pool_routing.order_for(&key.id),
            vec![
                PoolId::for_key(&key.id),
                PoolId("lent".into()),
                PoolId::shared()
            ]
        );

        // Suspended: still live — the member and its lane stay.
        state
            .set_client_key_suspended(&key.id, true)
            .expect("suspend");
        assert_eq!(pool_of(&state, "k"), PoolId::for_key(&key.id));
        assert_eq!(lane_current(&state), Some(AccountId("k".into())));
        state
            .set_client_key_suspended(&key.id, false)
            .expect("resume");

        // Revoked (keys/remove): back to shared, the key lane's slot is gone,
        // and the subscription serves the shared lane again.
        state.revoke_client_key(&key.id).expect("revoke");
        assert_eq!(pool_of(&state, "k"), PoolId::shared());
        assert_eq!(lane_current(&state), None);
        assert!(!eval_lanes(&state.pool, true).contains(&lane));
        // The same write drops the key's order and its dedicated assignment
        // (W19); the named pool itself stays.
        let on_disk = crate::config::load_path(&path).expect("load");
        assert!(!on_disk.account_pools.contains_key("k"));
        assert!(!on_disk.key_pools.contains_key(&key.id));
        assert!(on_disk.pools.contains_key("lent"));
    }

    // ---- pools: operator writes (`.prd/28-account-lending-and-key-pools.md` W19) ----

    fn pool_request<T>(body: T) -> PoolBody<T> {
        Ok(axum::extract::Json(body))
    }

    fn assign_request(
        account: &str,
        pool: &str,
        until: serde_json::Value,
    ) -> PoolBody<PoolAssignRequest> {
        pool_request(PoolAssignRequest {
            guard: AccountGuard::default(),
            account: account.into(),
            pool: pool.into(),
            until: Some(until),
        })
    }

    /// Accounts `a`, `b`, `k`; live key `k-1`, revoked key `k-old`; named
    /// pools `lent` (unused), `busy` (member `b`), `listed` (in `k-1`'s
    /// order), `fallback` (in `default_pools`). Written as compact JSON, so
    /// any rewrite by `save_path` (pretty) changes the bytes.
    fn pool_write_state(path: &std::path::Path) -> (AppState, Vec<u8>) {
        let mut config = Config {
            accounts: vec![oauth_account("a"), oauth_account("b"), oauth_account("k")],
            ..Default::default()
        };
        config.client_keys.push(pool_client_key("k-1"));
        let mut old = pool_client_key("k-old");
        old.revoked_at_ms = Some(2);
        config.client_keys.push(old);
        for name in ["lent", "busy", "listed", "fallback"] {
            config
                .pools
                .insert(name.into(), crate::config::PoolConfig::default());
        }
        config.account_pools.insert("b".into(), pool_entry("busy"));
        config
            .key_pools
            .insert("k-1".into(), pool_names(&["listed"]));
        config.default_pools = pool_names(&["fallback"]);
        let text = serde_json::to_vec(&config).expect("json");
        std::fs::write(path, &text).expect("seed");
        let config = crate::config::load_path(path).expect("load");
        let pool = AccountPool::new(&config.accounts);
        let mut state = AppState::new(config, pool, None, None).expect("state");
        state.config_path = Some(path.to_path_buf());
        state.evaluate_lanes(&state.select_params(), SystemTime::now());
        (state, text)
    }

    /// Scenario 9: every refused pool write is a 400 with a reason and leaves
    /// the config file byte-for-byte unchanged; `[shared, listed]` is stored
    /// as `[listed]`.
    #[tokio::test]
    async fn refused_pool_writes_are_400_and_leave_the_config_bytes_unchanged() {
        use axum::extract::FromRequest as _;
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let (state, before) = pool_write_state(&path);
        let past = epoch_secs(SystemTime::now()) - 10;
        let mut refused: Vec<(&str, Response)> = Vec::new();
        for (label, account, pool, until) in [
            ("unknown pool", "a", "ghost", serde_json::Value::Null),
            ("unknown key", "a", "key:k-ghost", serde_json::Value::Null),
            ("revoked key", "a", "key:k-old", serde_json::Value::Null),
            ("unknown account", "ghost", "lent", serde_json::Value::Null),
            ("bad until", "a", "lent", serde_json::json!("tomorrow")),
            ("past until", "a", "lent", serde_json::json!(past)),
            (
                "shared with until",
                "a",
                "shared",
                serde_json::json!("reset"),
            ),
        ] {
            let response =
                pools_assign_endpoint(State(state.clone()), assign_request(account, pool, until))
                    .await;
            refused.push((label, response));
        }
        for (label, name, mode) in [
            ("bad name", "Bad_Name", None),
            ("reserved name", "shared", None),
            ("bad mode", "fine", Some("fastest")),
        ] {
            let response = pools_upsert_endpoint(
                State(state.clone()),
                pool_request(PoolUpsertRequest {
                    create_only: false,
                    name: name.into(),
                    mode: mode.map(str::to_string),
                }),
            )
            .await;
            refused.push((label, response));
        }
        for (label, name) in [
            ("remove non-empty", "busy"),
            ("remove listed by a key", "listed"),
            ("remove listed by default_pools", "fallback"),
            ("remove unknown", "ghost"),
        ] {
            let response = pools_remove_endpoint(
                State(state.clone()),
                pool_request(PoolRemoveRequest { name: name.into() }),
            )
            .await;
            refused.push((label, response));
        }
        for (label, pools) in [
            ("default unknown", pool_names(&["ghost"])),
            ("default key pool", pool_names(&["key:k-1"])),
        ] {
            let response = pools_default_endpoint(
                State(state.clone()),
                pool_request(PoolDefaultRequest { pools }),
            )
            .await;
            refused.push((label, response));
        }
        for (label, id, pools) in [
            (
                "key order unknown pool",
                "k-1",
                Some(pool_names(&["ghost"])),
            ),
            (
                "key order revoked key",
                "k-old",
                Some(pool_names(&["lent"])),
            ),
            ("key order unknown key", "k-ghost", Some(Vec::new())),
        ] {
            let response = keys_pools_endpoint(
                State(state.clone()),
                pool_request(KeyPoolsRequest {
                    id: id.into(),
                    pools,
                }),
            )
            .await;
            refused.push((label, response));
        }
        let malformed = axum::extract::Request::builder()
            .method("POST")
            .header(header::CONTENT_TYPE, "application/json")
            .body(axum::body::Body::from(r#"{"account": "a", "pool": 7}"#))
            .expect("request");
        let malformed =
            axum::extract::Json::<PoolAssignRequest>::from_request(malformed, &()).await;
        refused.push((
            "malformed body",
            pools_assign_endpoint(State(state.clone()), malformed).await,
        ));

        for (label, response) in refused {
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{label}");
            let body = response_json(response).await;
            let reason = body["error"]["message"].as_str().unwrap_or_default();
            assert!(!reason.is_empty(), "{label}: a plain reason");
            assert_eq!(
                std::fs::read(&path).expect("read"),
                before,
                "{label}: no write"
            );
        }
        assert_eq!(
            pool_of(&state, "a"),
            PoolId::shared(),
            "live state unchanged"
        );

        // `[shared, listed, listed]` is stored as `[listed]`.
        let response = keys_pools_endpoint(
            State(state.clone()),
            pool_request(KeyPoolsRequest {
                id: "k-1".into(),
                pools: Some(pool_names(&["shared", "listed", "listed"])),
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        assert_eq!(
            body["entry"],
            serde_json::json!({"id": "k-1", "pools": ["listed"]})
        );
        let on_disk = crate::config::load_path(&path).expect("load");
        assert_eq!(on_disk.key_pools["k-1"], pool_names(&["listed"]));
    }

    /// Rule 4 (R4) through the write path: `POST /llmux/pools/mode` sets
    /// `round-robin` on a key's own pool — stored as `pools["key:k-1"]`,
    /// applied live (that lane round-robins, `shared` keeps the global
    /// mode), and shown in the status `pools`; `null` follows the scheduler
    /// again. An unknown pool, `shared` and a revoked key are 400s that leave
    /// the file as it was; revoking the key drops its mode in the same write.
    #[tokio::test]
    async fn a_key_pool_mode_is_set_live_shown_and_dropped_with_its_key() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let (state, _) = pool_write_state(&path);
        let mode_request = |pool: &str, mode: Option<&str>| {
            pool_request(PoolModeRequest {
                pool: pool.into(),
                mode: mode.map(str::to_string),
            })
        };
        let key_pool = PoolId::for_key("k-1");
        let lane_mode = |state: &AppState| {
            crate::scheduler::select::lane_mode(
                &state.pool.snapshot(),
                &state.select_params(),
                &key_pool,
            )
        };
        let status_mode = |doc: &serde_json::Value, name: &str| {
            doc["pools"]
                .as_array()
                .expect("pools")
                .iter()
                .find(|p| p["name"] == name)
                .map(|p| p["mode"].clone())
        };

        let before = std::fs::read(&path).expect("read");
        for (pool, mode) in [
            ("ghost", Some("round-robin")),
            ("shared", Some("round-robin")),
            ("global", None),
            ("key:k-old", Some("round-robin")),
            ("key:k-1", Some("fastest")),
            ("", Some("default")),
        ] {
            let response =
                pools_mode_endpoint(State(state.clone()), mode_request(pool, mode)).await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{pool:?}");
            assert_eq!(std::fs::read(&path).expect("read"), before, "{pool:?}");
        }

        let response = pools_mode_endpoint(
            State(state.clone()),
            mode_request("key:k-1", Some("round-robin")),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response_json(response).await["entry"],
            serde_json::json!({"pool": "key:k-1", "mode": "round-robin"})
        );
        let on_disk = crate::config::load_path(&path).expect("load");
        assert_eq!(
            on_disk.pools["key:k-1"].mode,
            Some(crate::config::SchedulerMode::RoundRobin)
        );
        assert_eq!(lane_mode(&state), crate::config::SchedulerMode::RoundRobin);
        assert_eq!(
            crate::scheduler::select::lane_mode(
                &state.pool.snapshot(),
                &state.select_params(),
                &PoolId::shared()
            ),
            crate::config::SchedulerMode::Default
        );
        let doc = response_json(status(State(state.clone())).await).await;
        assert_eq!(
            status_mode(&doc, "key:k-1"),
            Some(serde_json::json!("round-robin")),
            "a key pool with a mode is listed, member or not"
        );
        assert_eq!(status_mode(&doc, "shared"), Some(serde_json::Value::Null));

        // `null` follows the scheduler again; set it back for the revoke.
        let response =
            pools_mode_endpoint(State(state.clone()), mode_request("key:k-1", None)).await;
        assert_eq!(response.status(), StatusCode::OK);
        let on_disk = crate::config::load_path(&path).expect("load");
        assert!(!on_disk.pools.contains_key("key:k-1"));
        assert_eq!(lane_mode(&state), crate::config::SchedulerMode::Default);
        let response = pools_mode_endpoint(
            State(state.clone()),
            mode_request("key:k-1", Some("round-robin")),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);

        state.revoke_client_key("k-1").expect("revoke");
        let on_disk = crate::config::load_path(&path).expect("load");
        assert!(
            !on_disk.pools.contains_key("key:k-1"),
            "dropped with its key"
        );
        assert!(state.pool.snapshot().pool_modes.is_empty());
        let doc = response_json(status(State(state.clone())).await).await;
        assert_eq!(status_mode(&doc, "key:k-1"), None);
    }

    /// The write path end to end, no restart: an assignment moves the
    /// account into its key's lane at once; pools, key orders and the
    /// default order read back live from `GET /llmux/keys` and
    /// `GET /llmux/status`; assigning `shared` removes the entry.
    #[tokio::test]
    async fn pool_writes_apply_live_and_read_back() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let (state, _) = pool_write_state(&path);
        let keys_pools = |doc: &serde_json::Value| {
            doc["keys"]
                .as_array()
                .expect("keys")
                .iter()
                .find(|k| k["id"] == "k-1")
                .expect("k-1")["pools"]
                .clone()
        };
        let keys = response_json(keys_list_endpoint(State(state.clone())).await).await;
        assert_eq!(keys_pools(&keys), serde_json::json!(["listed"]));

        let response = pools_assign_endpoint(
            State(state.clone()),
            assign_request("k", "key:k-1", serde_json::Value::Null),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        assert_eq!(
            body,
            serde_json::json!({"ok": true, "entry": {"account": "k", "pool": "key:k-1"}})
        );
        assert_eq!(pool_of(&state, "k"), PoolId::for_key("k-1"));
        let lane = Lane::new(
            Some(crate::routing::BackendGroup::Claude),
            PoolId::for_key("k-1"),
        );
        assert_eq!(
            state
                .pool
                .snapshot()
                .current_in(&lane, crate::scheduler::select::RequestScope::NonFable)
                .cloned(),
            Some(AccountId("k".into())),
            "the lane is evaluated at once"
        );

        let response = pools_upsert_endpoint(
            State(state.clone()),
            pool_request(PoolUpsertRequest {
                create_only: false,
                name: "team".into(),
                mode: Some("round-robin".into()),
            }),
        )
        .await;
        assert_eq!(
            response_json(response).await["entry"],
            serde_json::json!({"name": "team", "mode": "round-robin", "created": true})
        );
        for (pools, expected) in [
            (Some(pool_names(&["team"])), serde_json::json!(["team"])),
            (Some(Vec::new()), serde_json::json!([])),
            (None, serde_json::Value::Null),
        ] {
            let response = keys_pools_endpoint(
                State(state.clone()),
                pool_request(KeyPoolsRequest {
                    id: "k-1".into(),
                    pools,
                }),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
            let keys = response_json(keys_list_endpoint(State(state.clone())).await).await;
            assert_eq!(keys_pools(&keys), expected);
        }
        let response = pools_default_endpoint(
            State(state.clone()),
            pool_request(PoolDefaultRequest {
                pools: pool_names(&["team", "shared", "team"]),
            }),
        )
        .await;
        assert_eq!(
            response_json(response).await["entry"],
            serde_json::json!({"default_pools": ["team"]})
        );
        assert_eq!(
            state.pool_routing.order_for("k-1"),
            vec![
                PoolId::for_key("k-1"),
                PoolId("team".into()),
                PoolId::shared()
            ]
        );

        let doc = response_json(status(State(state.clone())).await).await;
        let account_pool = |name: &str| {
            doc["accounts"]
                .as_array()
                .expect("accounts")
                .iter()
                .find(|a| a["name"] == name)
                .expect("account")["pool"]
                .clone()
        };
        assert_eq!(account_pool("k"), "key:k-1");
        assert_eq!(account_pool("a"), "shared");
        assert_eq!(account_pool("b"), "busy");
        assert_eq!(doc["default_pools"], serde_json::json!(["team"]));
        assert_eq!(
            doc["pools"],
            serde_json::json!([
                {"name": "shared", "mode": null, "members": ["a"]},
                {"name": "busy", "mode": null, "members": ["b"]},
                {"name": "fallback", "mode": null, "members": []},
                {"name": "lent", "mode": null, "members": []},
                {"name": "listed", "mode": null, "members": []},
                {"name": "team", "mode": "round-robin", "members": []},
                {"name": "key:k-1", "mode": null, "members": ["k"]},
            ])
        );

        let response = pools_assign_endpoint(
            State(state.clone()),
            assign_request("k", "shared", serde_json::Value::Null),
        )
        .await;
        assert_eq!(
            response_json(response).await["entry"],
            serde_json::json!({"account": "k", "pool": "shared"})
        );
        assert_eq!(pool_of(&state, "k"), PoolId::shared());
        let on_disk = crate::config::load_path(&path).expect("load");
        assert!(!on_disk.account_pools.contains_key("k"));

        let response = pools_remove_endpoint(
            State(state.clone()),
            pool_request(PoolRemoveRequest {
                name: "lent".into(),
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let on_disk = crate::config::load_path(&path).expect("load");
        assert!(!on_disk.pools.contains_key("lent"));
    }

    /// `until: "reset"` resolves at assignment to the live 7d reset minus
    /// 1 h and is stored with its source; with no reading only the source is
    /// stored (resolved later, W20).
    #[tokio::test]
    async fn assign_until_reset_stores_the_resolved_time_or_the_pending_source() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let (state, _) = pool_write_state(&path);
        let now = SystemTime::now();
        let resets_at = now + Duration::from_secs(10 * 3_600);
        state.pool.record_headers(
            &AccountId("a".into()),
            &ParsedRateLimitHeaders {
                seven_day: Some(WindowReading {
                    utilization: 0.2,
                    resets_at,
                }),
                ..Default::default()
            },
            now,
        );
        let until = epoch_secs(resets_at) - 3_600;
        let response = pools_assign_endpoint(
            State(state.clone()),
            assign_request("a", "key:k-1", serde_json::json!("reset")),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response_json(response).await["entry"],
            serde_json::json!({
                "account": "a", "pool": "key:k-1",
                "until": until, "until_source": "reset",
            })
        );
        let response = pools_assign_endpoint(
            State(state.clone()),
            assign_request("k", "key:k-1", serde_json::json!("reset")),
        )
        .await;
        assert_eq!(
            response_json(response).await["entry"],
            serde_json::json!({"account": "k", "pool": "key:k-1", "until_source": "reset"})
        );
        let on_disk = crate::config::load_path(&path).expect("load");
        assert_eq!(on_disk.account_pools["a"].until, Some(until));
        assert_eq!(on_disk.account_pools["k"].until, None);
        assert_eq!(
            on_disk.account_pools["k"].until_source.as_deref(),
            Some("reset")
        );
    }

    /// Removing an account (the endpoint) drops its pool, pause and limit
    /// entries in the same write; another account's stay.
    #[tokio::test]
    async fn remove_account_endpoint_drops_its_pool_pause_and_limit_entries() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let (state, _) = pool_write_state(&path);
        let limits = crate::config::AccountLimits {
            seven_day_max: Some(0.5),
            fable_weekly_max: None,
        };
        crate::config::update_path(&path, |c| {
            for name in ["a", "b"] {
                c.paused_accounts.insert(name.into());
                c.account_limits.insert(name.into(), limits);
            }
            c.account_pools.insert("a".into(), pool_entry("lent"));
        })
        .expect("seed entries");
        let response = remove_account_endpoint(
            State(state.clone()),
            axum::extract::Json(RemoveAccountRequest {
                guard: AccountGuard::default(),
                name: "b".into(),
                confirm: true,
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let on_disk = crate::config::load_path(&path).expect("load");
        assert!(!on_disk.account_pools.contains_key("b"));
        assert!(!on_disk.paused_accounts.contains("b"));
        assert!(!on_disk.account_limits.contains_key("b"));
        assert!(on_disk.account_pools.contains_key("a"));
        assert!(on_disk.paused_accounts.contains("a"));
        assert!(on_disk.account_limits.contains_key("a"));
        // `busy` lost its only member, so it can be removed now.
        let response = pools_remove_endpoint(
            State(state.clone()),
            pool_request(PoolRemoveRequest {
                name: "busy".into(),
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
    }

    /// A failed config write is a 500 and the live state stays as it was.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_pool_write_is_500_and_changes_nothing_live() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let (state, _) = pool_write_state(&path);
        let read_only = std::fs::Permissions::from_mode(0o555);
        std::fs::set_permissions(dir.path(), read_only).expect("chmod");
        if std::fs::write(dir.path().join("probe"), b"").is_ok() {
            // A superuser ignores the mode; the write cannot be made to fail.
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755))
                .expect("chmod back");
            return;
        }
        let response = pools_assign_endpoint(
            State(state.clone()),
            assign_request("a", "key:k-1", serde_json::Value::Null),
        )
        .await;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755))
            .expect("chmod back");
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(pool_of(&state, "a"), PoolId::shared());
        assert_eq!(
            state.pool_routing.order_for("k-1"),
            vec![
                PoolId::for_key("k-1"),
                PoolId("listed".into()),
                PoolId::shared()
            ]
        );
    }

    // ---- loan end (`.prd/28` rule 5, scenario 6, trace T3) ----

    /// Lend `a` to `key:k-1` on disk with `until` / `until_source`, and apply
    /// it live as a reload does.
    fn lend_a(state: &AppState, path: &std::path::Path, until: Option<u64>, source: Option<&str>) {
        crate::config::update_path(path, |c| {
            c.account_pools.insert(
                "a".into(),
                crate::config::AccountPool {
                    pool: "key:k-1".into(),
                    until,
                    until_source: source.map(str::to_string),
                },
            );
        })
        .expect("lend a");
        state.apply_roster(&crate::config::load_path(path).expect("load"));
    }

    fn account_snapshot(state: &AppState, name: &str) -> crate::scheduler::AccountSnapshot {
        state
            .pool
            .snapshot()
            .accounts
            .into_iter()
            .find(|a| a.id.0 == name)
            .expect("account exists")
    }

    fn gate_of(
        state: &AppState,
        name: &str,
        now: SystemTime,
    ) -> Option<crate::scheduler::select::IneligibleReason> {
        crate::scheduler::select::eligibility(
            &account_snapshot(state, name),
            &state.select_params(),
            now,
            false,
        )
    }

    /// Record a 7d reading for `name`, fetched at `fetched`.
    fn weekly_reading(state: &AppState, name: &str, resets_at: SystemTime, fetched: SystemTime) {
        state.pool.record_headers(
            &AccountId(name.into()),
            &ParsedRateLimitHeaders {
                seven_day: Some(WindowReading {
                    utilization: 0.2,
                    resets_at,
                }),
                ..Default::default()
            },
            fetched,
        );
    }

    fn loan_notes(state: &AppState) -> Vec<String> {
        state
            .hub
            .view(SystemTime::now())
            .completed
            .iter()
            .filter_map(|entry| match &entry.body {
                crate::tui::activity::CompletedBody::Note { text, .. }
                    if text.contains("loan ended") =>
                {
                    Some(text.clone())
                }
                _ => None,
            })
            .collect()
    }

    /// A fresh daemon on the config at `path` (a restart).
    fn restart(path: &std::path::Path) -> AppState {
        let config = crate::config::load_path(path).expect("load");
        let pool = AccountPool::new(&config.accounts);
        let mut state = AppState::new(config, pool, None, None).expect("state");
        state.config_path = Some(path.to_path_buf());
        state
    }

    /// Scenario 6: a loan whose end time has passed is refused at once
    /// (`LendEnded`, on the status too); the tick returns it to `shared`
    /// paused in one config write, a manual switch to it is then refused as
    /// paused, and the dashboard notes it. A tick with nothing due writes
    /// nothing.
    #[tokio::test]
    async fn an_ended_loan_is_refused_then_returned_to_shared_paused() {
        use crate::scheduler::select::{IneligibleReason, RequestScope};
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let (state, _) = pool_write_state(&path);
        let now = SystemTime::now();
        lend_a(&state, &path, Some(epoch_secs(now) - 60), None);
        let lane = Lane::new(
            Some(crate::routing::BackendGroup::Claude),
            PoolId::for_key("k-1"),
        );
        assert_eq!(pool_of(&state, "a"), PoolId::for_key("k-1"));
        assert_eq!(gate_of(&state, "a", now), Some(IneligibleReason::LendEnded));
        assert!(state
            .pool
            .lease_in(&lane, &state.select_params(), RequestScope::NonFable)
            .is_err());
        let doc = response_json(status(State(state.clone())).await).await;
        let row = doc["accounts"]
            .as_array()
            .expect("accounts")
            .iter()
            .find(|a| a["name"] == "a")
            .cloned()
            .expect("a");
        assert_eq!(row["blocked"], "loan ended");

        state.settle_loans(now);
        let on_disk = crate::config::load_path(&path).expect("load");
        assert!(!on_disk.account_pools.contains_key("a"));
        assert!(on_disk.paused_accounts.contains("a"));
        assert_eq!(on_disk.account_pools["b"].pool, "busy", "other loans stay");
        assert_eq!(pool_of(&state, "a"), PoolId::shared());
        let a = account_snapshot(&state, "a");
        assert!(a.paused);
        assert_eq!(a.lend_until, None);
        assert_eq!(gate_of(&state, "a", now), Some(IneligibleReason::Paused));
        assert_eq!(
            state
                .pool
                .switch_to(&AccountId("a".into()), &state.select_params(), now),
            Err(crate::scheduler::SwitchError::TargetIneligible {
                account: AccountId("a".into()),
                reason: IneligibleReason::Paused,
            })
        );
        assert_eq!(loan_notes(&state).len(), 1, "{:?}", loan_notes(&state));

        let written = std::fs::read(&path).expect("read");
        state.settle_loans(SystemTime::now());
        assert_eq!(std::fs::read(&path).expect("read"), written);
        assert_eq!(loan_notes(&state).len(), 1);
    }

    /// A loan tick whose edit changes nothing writes nothing and applies
    /// nothing: here the live pool still holds a due loan of `a`, but the
    /// config on disk no longer lists the account, so the tick cannot end
    /// the loan. The file keeps its bytes on every tick, and the account is
    /// warned about once.
    #[tokio::test]
    async fn a_loan_tick_that_changes_nothing_does_not_write_the_config() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let (state, _) = pool_write_state(&path);
        let now = SystemTime::now();
        lend_a(&state, &path, Some(epoch_secs(now) - 60), None);
        let mut on_disk = crate::config::load_path(&path).expect("load");
        on_disk.accounts.retain(|account| account.name != "a");
        // Compact JSON: a re-save (pretty) would change the bytes.
        let text = serde_json::to_vec(&on_disk).expect("json");
        std::fs::write(&path, &text).expect("hand edit");

        for tick in 0..2 {
            state.settle_loans(now + Duration::from_secs(tick));
            assert_eq!(std::fs::read(&path).expect("read"), text, "tick {tick}");
        }
        assert_eq!(pool_of(&state, "a"), PoolId::for_key("k-1"));
        assert_eq!(
            gate_of(&state, "a", now),
            Some(crate::scheduler::select::IneligibleReason::LendEnded),
            "still refused"
        );
        assert!(loan_notes(&state).is_empty());
        assert_eq!(
            *state.loan_end_warned.lock().expect("warned"),
            std::collections::BTreeSet::from(["a".to_string()]),
            "warned about once"
        );
    }

    /// A due loan whose entry is already gone from the file (a hand edit, or
    /// an older binary that dropped the pool keys) has nothing to write, but
    /// the live state is stale: the tick re-applies the file without writing
    /// it, so the subscription leaves `LendEnded` and serves from `shared`.
    #[tokio::test]
    async fn a_loan_tick_re_applies_a_file_that_already_ended_the_loan() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let (state, _) = pool_write_state(&path);
        let now = SystemTime::now();
        lend_a(&state, &path, Some(epoch_secs(now) - 60), None);
        let mut on_disk = crate::config::load_path(&path).expect("load");
        on_disk.account_pools.remove("a");
        let text = serde_json::to_vec(&on_disk).expect("json");
        std::fs::write(&path, &text).expect("hand edit");

        state.settle_loans(now);
        assert_eq!(std::fs::read(&path).expect("read"), text, "no write");
        assert_eq!(pool_of(&state, "a"), PoolId::shared());
        assert_eq!(gate_of(&state, "a", now), None, "serves from shared");
        assert!(loan_notes(&state).is_empty());
    }

    /// Scenario 6, a restart after the weekly reset: the config holds the
    /// absolute end resolved before it, and a fresh reading reports the NEXT
    /// weekly reset. The stored end does not move, and the loan ends at it.
    #[tokio::test]
    async fn a_restart_after_the_reset_does_not_extend_a_resolved_loan() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        drop(pool_write_state(&path));
        let now = SystemTime::now();
        let until = epoch_secs(now) + 120;
        crate::config::update_path(&path, |c| {
            c.account_pools.insert(
                "a".into(),
                crate::config::AccountPool {
                    pool: "key:k-1".into(),
                    until: Some(until),
                    until_source: Some("reset".into()),
                },
            );
        })
        .expect("resolved before the restart");
        let state = restart(&path);
        weekly_reading(&state, "a", now + Duration::from_secs(7 * 86_400), now);

        let written = std::fs::read(&path).expect("read");
        state.settle_loans(now);
        assert_eq!(std::fs::read(&path).expect("read"), written, "no write");
        let at_until = SystemTime::UNIX_EPOCH + Duration::from_secs(until);
        assert_eq!(account_snapshot(&state, "a").lend_until, Some(at_until));
        state.settle_loans(at_until - Duration::from_secs(1));
        assert_eq!(pool_of(&state, "a"), PoolId::for_key("k-1"));

        state.settle_loans(at_until);
        let on_disk = crate::config::load_path(&path).expect("load");
        assert!(!on_disk.account_pools.contains_key("a"));
        assert!(on_disk.paused_accounts.contains("a"));
        assert_eq!(pool_of(&state, "a"), PoolId::shared());
        assert!(account_snapshot(&state, "a").paused);
    }

    /// `until: "reset"` stored with no reading: a reading whose reset has
    /// come does not resolve it; the first reading with a reset ahead
    /// resolves it once (reset − 1 h) and stores it; a later reading never
    /// moves it.
    #[tokio::test]
    async fn a_pending_reset_end_resolves_once_from_a_reading_ahead() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let (state, _) = pool_write_state(&path);
        lend_a(&state, &path, None, Some("reset"));
        let now = SystemTime::now();
        let resets_at = now + Duration::from_secs(10 * 3_600);
        weekly_reading(&state, "a", resets_at, now);

        let written = std::fs::read(&path).expect("read");
        state.settle_loans(resets_at);
        assert_eq!(
            std::fs::read(&path).expect("read"),
            written,
            "an expired reading resolves nothing"
        );
        assert_eq!(account_snapshot(&state, "a").lend_until, None);

        state.settle_loans(now);
        let until = epoch_secs(resets_at) - 3_600;
        let on_disk = crate::config::load_path(&path).expect("load");
        assert_eq!(on_disk.account_pools["a"].until, Some(until));
        assert_eq!(
            on_disk.account_pools["a"].until_source.as_deref(),
            Some("reset")
        );
        assert_eq!(
            account_snapshot(&state, "a").lend_until,
            Some(SystemTime::UNIX_EPOCH + Duration::from_secs(until))
        );
        assert_eq!(pool_of(&state, "a"), PoolId::for_key("k-1"), "still lent");

        let next_week = resets_at + Duration::from_secs(7 * 86_400);
        weekly_reading(&state, "a", next_week, now + Duration::from_secs(1));
        let written = std::fs::read(&path).expect("read");
        state.settle_loans(now + Duration::from_secs(2));
        assert_eq!(std::fs::read(&path).expect("read"), written);
        let on_disk = crate::config::load_path(&path).expect("load");
        assert_eq!(on_disk.account_pools["a"].until, Some(until));
    }

    /// A failed loan-end write changes nothing: the account stays in its
    /// key's pool, refused (`LendEnded`), with no note; the next tick
    /// retries and ends the loan.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_loan_end_write_keeps_the_loan_refused_and_retries() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let (state, _) = pool_write_state(&path);
        let now = SystemTime::now();
        lend_a(&state, &path, Some(epoch_secs(now) - 60), None);
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o555))
            .expect("chmod");
        if std::fs::write(dir.path().join("probe"), b"").is_ok() {
            // A superuser ignores the mode; the write cannot be made to fail.
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755))
                .expect("chmod back");
            return;
        }
        state.settle_loans(now);
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755))
            .expect("chmod back");
        assert_eq!(pool_of(&state, "a"), PoolId::for_key("k-1"));
        assert_eq!(
            gate_of(&state, "a", now),
            Some(crate::scheduler::select::IneligibleReason::LendEnded)
        );
        assert!(!account_snapshot(&state, "a").paused);
        assert!(loan_notes(&state).is_empty());
        let on_disk = crate::config::load_path(&path).expect("load");
        assert!(on_disk.account_pools.contains_key("a"));

        state.settle_loans(now);
        let on_disk = crate::config::load_path(&path).expect("load");
        assert!(!on_disk.account_pools.contains_key("a"));
        assert!(on_disk.paused_accounts.contains("a"));
        assert_eq!(pool_of(&state, "a"), PoolId::shared());
        assert!(account_snapshot(&state, "a").paused);
        assert_eq!(loan_notes(&state).len(), 1);
    }

    /// A pause write racing the loan tick loses neither change. The pause is
    /// sent while the tick holds the config between its read and its save:
    /// without the shared write lock it would land there and the tick's save
    /// would drop it; with the lock it waits and lands after.
    #[tokio::test]
    async fn a_pause_write_racing_the_loan_tick_loses_neither_change() {
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let (state, _) = pool_write_state(&path);
        let now = SystemTime::now();
        lend_a(&state, &path, Some(epoch_secs(now) - 60), None);
        let (inside_tx, inside_rx) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let state = &state;
            let pause = scope.spawn(move || {
                inside_rx.recv().expect("the tick is inside its write");
                state.set_account_paused("b", true).expect("pause b")
            });
            state.settle_loans_with(now, || {
                inside_tx.send(()).expect("signal the pause writer");
                // An unserialized pause write completes well inside this.
                std::thread::sleep(Duration::from_millis(300));
            });
            assert!(pause.join().expect("pause writer"), "b exists");
        });
        let on_disk = crate::config::load_path(&path).expect("load");
        assert!(!on_disk.account_pools.contains_key("a"), "the loan ended");
        assert!(on_disk.paused_accounts.contains("a"), "the tick's pause");
        assert!(
            on_disk.paused_accounts.contains("b"),
            "the operator's pause"
        );
        assert!(account_snapshot(&state, "a").paused);
        assert!(account_snapshot(&state, "b").paused);
        assert_eq!(pool_of(&state, "a"), PoolId::shared());
    }

    /// With config persistence disabled an ended loan can not be written:
    /// the warning is logged once per account, not on every tick, and the
    /// account stays refused (`LendEnded`).
    #[tokio::test]
    async fn without_persistence_an_ended_loan_warns_once_and_stays_refused() {
        use tracing_subscriber::layer::SubscriberExt as _;
        let dir = TempDir::new();
        let path = dir.path().join("llmux.json");
        let (mut state, _) = pool_write_state(&path);
        let now = SystemTime::now();
        lend_a(&state, &path, Some(epoch_secs(now) - 60), None);
        state.config_path = None;
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        let subscriber = tracing_subscriber::registry().with(crate::logging::ChannelLayer::new(tx));
        tracing::subscriber::with_default(subscriber, || {
            for _ in 0..3 {
                state.settle_loans(SystemTime::now());
            }
        });
        let mut warnings = Vec::new();
        while let Ok(line) = rx.try_recv() {
            if line.message.contains("pool loan end not written") {
                warnings.push(line.text());
            }
        }
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("accounts=a"), "{}", warnings[0]);
        assert_eq!(pool_of(&state, "a"), PoolId::for_key("k-1"));
        assert_eq!(
            gate_of(&state, "a", SystemTime::now()),
            Some(crate::scheduler::select::IneligibleReason::LendEnded)
        );
    }
}
