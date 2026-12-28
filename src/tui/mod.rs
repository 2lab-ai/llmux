//! The terminal dashboard: seven screens over one view of the daemon.
//!
//! Two entry points, one renderer:
//! - [`run_local`] — `llmux server` on a terminal: draws the live
//!   `AppState` of this process.
//! - [`run_remote`] — `llmux dashboard`, or `llmux server` when a daemon
//!   already owns the port: fetches `GET /llmux/dashboard` every second and
//!   draws that. Every change goes through the daemon's own endpoints, so
//!   both do the same; only `R` (read the config file again) needs the
//!   daemon's own terminal.
//!
//! [`App`] owns what is open and answers keys and the mouse; each screen
//! ([`screens`]) owns its state, its keys and its drawing; [`ui`] draws the
//! frame around them and what lies over them.

pub(crate) mod activity;
mod clip;
mod event;

// pub(crate): `cli::status` reuses the token/age formatters so the plain
// `llmux status` output and the dashboard agree on the display.
pub(crate) mod format;
pub(crate) mod logs;
mod screens;
mod theme;

// pub(crate): `Chrome` (and `DashboardView::display_order`) carry
// `triage::AccountSort` across the crate-visible TUI surface, so the enum must
// be at least as visible as they are.
pub(crate) mod triage;
mod ui;
pub(crate) mod view;

pub use event::{
    ActivityEvent, Endpoint, MissingCounts, SubUsage, TokenCounts, CLIENT_CLOSED_REQUEST,
};

/// Bound for the proxy→dashboard activity channel (`try_send` +
/// drop-on-full on the sender side, so a stalled dashboard never
/// backpressures the request path).
///
/// Activity events are tiny (a few enum fields). The previous bound of 256 was
/// small enough that a burst of concurrent codex requests could fill it between
/// dashboard folds, and a *dropped* `RequestFinished` leaks its in-flight row
/// forever (BUG: zombie 25,000s+ rows while the daemon reports `in_flight=0`).
/// 4096 removes drops under realistic codex load; the stale-sweep in
/// [`activity::ActivityLog::prune_stale_in_flight`] is the backstop that
/// guarantees a dropped finish can never leak.
pub const ACTIVITY_CHANNEL_CAP: usize = 4096;

/// Whether the dashboard draws without colour: `NO_COLOR` set to anything
/// non-empty when the process started (https://no-color.org). Read once —
/// the frame loop asks every tick.
fn no_color() -> bool {
    static NO_COLOR: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *NO_COLOR.get_or_init(|| twolab_tui::Theme::from_env().is_mono())
}

/// How many colours the `new` theme draws with in this terminal
/// ([`color_level_from`]). Read once, like `NO_COLOR`.
fn color_level() -> twolab_tui::color::ColorLevel {
    static LEVEL: std::sync::OnceLock<twolab_tui::color::ColorLevel> = std::sync::OnceLock::new();
    *LEVEL.get_or_init(|| color_level_from(std::env::var_os("COLORTERM").as_deref()))
}

/// True colour when `COLORTERM` says `truecolor` or `24bit`, else the xterm
/// 256-colour palette.
fn color_level_from(value: Option<&std::ffi::OsStr>) -> twolab_tui::color::ColorLevel {
    if value.is_some_and(|v| v == "truecolor" || v == "24bit") {
        twolab_tui::color::ColorLevel::TrueColor
    } else {
        twolab_tui::color::ColorLevel::Ansi256
    }
}

/// Whether the dashboard's twolab-tui animations hold still:
/// `LLMUX_REDUCED_MOTION` set to anything non-empty when the process started.
/// The attach connecting screen's spinner keeps its first glyph and its
/// label is plain bold; the clock still counts. The loading labels (sessions,
/// keys title, raw viewer) drop their shimmer band for plain bold, and their
/// spinners hold their first glyph. Read once.
fn motion() -> twolab_tui::Motion {
    static MOTION: std::sync::OnceLock<twolab_tui::Motion> = std::sync::OnceLock::new();
    *MOTION.get_or_init(|| match std::env::var_os("LLMUX_REDUCED_MOTION") {
        Some(v) if !v.is_empty() => twolab_tui::Motion::Reduced,
        _ => twolab_tui::Motion::Full,
    })
}

/// Whether the terminal draws East-Asian Ambiguous glyphs two cells wide
/// (common with Korean, Japanese and Chinese locales): `LLMUX_AMBIGUOUS_WIDE=1`
/// when the process started. Then the dashboard's section rules use their
/// ASCII fallback (`-- accounts ---`), because `─` would take two cells and
/// push each rule past the right edge. Read once, like `NO_COLOR`.
fn ambiguous_wide() -> bool {
    static WIDE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *WIDE.get_or_init(|| ambiguous_wide_from(std::env::var_os("LLMUX_AMBIGUOUS_WIDE").as_deref()))
}

/// `LLMUX_AMBIGUOUS_WIDE`'s value as the setting: on for `1`, off for
/// anything else (unset, empty, `0`).
fn ambiguous_wide_from(value: Option<&std::ffi::OsStr>) -> bool {
    value.is_some_and(|v| v == "1")
}
use crate::config::AccountConfig;
use crate::dashboard::DashboardDoc;
use crate::dashboard_wire;
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event,
    EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind,
};
use crossterm::style::{Attribute, ResetColor, SetAttribute};
use crossterm::terminal::{enable_raw_mode, Clear, ClearType, EnterAlternateScreen};
use ratatui::backend::CrosstermBackend;
use screens::usage::By;
use screens::{Screen, Screens};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc;
use tokio_stream::StreamExt;
use twolab_tui::composer::{ComposerEvent, ComposerState, Mask};
use twolab_tui::modal::{ModalOutcome, ModalState};
use twolab_tui::scrollbar::ScrollPos;
use view::DashboardView;

/// Can this client open a browser for an OAuth flow? The login dance (browser
/// plus localhost callback) runs in the CLIENT, so this gates the `n` new-login
/// key; when it returns false the picker is replaced by the `llmux login`
/// fallback rather than starting a flow that would hang on the callback.
///
/// macOS/Windows: `open`/`start` hand the URL to the windowing system, which
/// launches the default browser on the HOST's GUI session. This works even when
/// invoked from an SSH/tmux session (the browser opens on the host's console,
/// where the daemon — and the localhost callback — live). Critically, `SSH_*`
/// env vars routinely LEAK into long-lived tmux sessions, so gating macOS on
/// `SSH_CONNECTION` produced false "headless" negatives for a user sitting at
/// their Mac inside tmux (the bug this fixes). Only Linux's `xdg-open` genuinely
/// needs a reachable display server, so that is the only platform we gate.
fn can_open_browser() -> bool {
    let gui_platform = cfg!(any(target_os = "macos", target_os = "windows"));
    let has_display =
        std::env::var_os("DISPLAY").is_some() || std::env::var_os("WAYLAND_DISPLAY").is_some();
    can_open_browser_decide(gui_platform, has_display)
}

/// Pure decision for [`can_open_browser`], split out so it is testable without
/// mutating process env (which would race other tests). GUI platforms
/// (macOS/Windows) always can; Linux needs a display server. SSH is
/// deliberately NOT an input — it gave false negatives via tmux env leakage.
fn can_open_browser_decide(gui_platform: bool, has_display: bool) -> bool {
    gui_platform || has_display
}

/// Fallback message for a headless client that cannot open a browser. Tells
/// the user to run `llmux login` where the browser is; when attached, that is
/// the daemon host, so name it.
fn headless_login_hint(remote: bool) -> String {
    if remote {
        "new login needs a browser — run `llmux login` on the daemon host, or attach from a \
         machine with a browser"
            .to_string()
    } else {
        "new login needs a browser — run `llmux login` on this host from a desktop session"
            .to_string()
    }
}

/// Render cadence — also the cadence at which a fetched remote document is
/// re-rendered between polls (countdowns keep ticking). 120ms (~8fps) so the
/// status/spinner animations (see `anim`) step smoothly rather than the choppy
/// 4fps the original 250ms FR6 tick gave; still trivial CPU for a glance TUI.
const RENDER_TICK: Duration = Duration::from_millis(120);

/// Remote poll cadence for `GET /llmux/dashboard`.
const FETCH_TICK: Duration = Duration::from_secs(1);

/// How long a transient status-line message stays on screen — twolab-tui's
/// flash lifetime, which the raw viewer's action flash shares (it was 3 s).
const STATUS_TTL: Duration = twolab_tui::banner::FLASH_TTL;

/// One status message and how it went. The outcome is drawn as a glyph and a
/// word (`✓ ok`, `! warn`, `✗ fail` — twolab-tui `Flash`), so a failure never
/// reads like a success without colour. `lines` are the facts behind a
/// summary, one per failed account: a message that carries them is shown as
/// a toast card that can be read line by line, instead of the one-row flash
/// that cut them at the terminal's edge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StatusMsg {
    pub outcome: twolab_tui::banner::Outcome,
    pub text: String,
    pub lines: Vec<String>,
}

impl StatusMsg {
    pub(crate) fn new(outcome: twolab_tui::banner::Outcome, text: impl Into<String>) -> Self {
        Self {
            outcome,
            text: text.into(),
            lines: Vec::new(),
        }
    }

    /// It worked — or, for `…` messages, it was accepted and is under way.
    pub(crate) fn ok(text: impl Into<String>) -> Self {
        Self::new(twolab_tui::banner::Outcome::Ok, text)
    }

    /// Nothing happened, or it worked only in part: cancelled, refused
    /// before trying, saved but not live yet, a stale read on a success.
    pub(crate) fn warn(text: impl Into<String>) -> Self {
        Self::new(twolab_tui::banner::Outcome::Warn, text)
    }

    /// It failed.
    pub(crate) fn fail(text: impl Into<String>) -> Self {
        Self::new(twolab_tui::banner::Outcome::Fail, text)
    }

    /// The facts behind the summary, one per line (shown as a toast).
    pub(crate) fn with_lines(mut self, lines: Vec<String>) -> Self {
        self.lines = lines;
        self
    }
}

/// Poller health for one oauth account, folded from `UsagePolled` events.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PollHealth {
    /// When the last successful poll finished.
    pub last_ok: Option<SystemTime>,
    /// Consecutive failures (0 = healthy).
    pub consecutive_failures: u32,
    /// When the next poll attempt is scheduled.
    pub next_at: SystemTime,
}

/// Which browser login flow the "new login" picker (`n`) kicks off. The flow
/// runs in the CLIENT (this process) — `login_interactive` for Anthropic,
/// `login_codex_interactive` for ChatGPT/Codex, the xAI device-code flow for
/// Grok, PKCE-to-API-key for OpenRouter, `login_gemini_interactive` for
/// Gemini — then the minted credential is injected into the daemon
/// (in-process locally, `POST /llmux/inject-account` when attached). One code
/// path for local and attach (issue #4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LoginKind {
    /// Anthropic Claude PKCE OAuth (`login_interactive`).
    Anthropic,
    /// ChatGPT / Codex OAuth (`login_codex_interactive`).
    Codex,
    /// xAI Grok device-code flow — no localhost callback, so the picker prints
    /// the verification URL + user code and polls the token endpoint.
    Grok,
    /// OpenRouter PKCE login whose exchange yields a long-lived API key
    /// (no token refresh to schedule).
    OpenRouter,
    /// Google Antigravity OAuth (`login_gemini_interactive`) with a
    /// `localhost:51121` callback — the only port Google registered for the
    /// client, so a bind failure surfaces instead of retrying elsewhere.
    Gemini,
}

impl LoginKind {
    /// Quick-pick rows for `Mode::NewLogin`, in display order.
    pub(crate) const ALL: [LoginKind; 5] = [
        LoginKind::Anthropic,
        LoginKind::Codex,
        LoginKind::Grok,
        LoginKind::OpenRouter,
        LoginKind::Gemini,
    ];

    /// How the sign-in runs, beside the label in the picker.
    pub(crate) fn flow(self) -> &'static str {
        match self {
            LoginKind::Anthropic | LoginKind::Codex => "browser sign-in",
            LoginKind::Grok => "device code: a URL and a code to enter",
            LoginKind::OpenRouter => "browser sign-in, mints an sk-or-v1 key",
            LoginKind::Gemini => "browser sign-in; terms-of-service note first",
        }
    }

    /// One-line label for the picker + status line.
    pub(crate) fn label(self) -> &'static str {
        match self {
            LoginKind::Anthropic => "Claude (Anthropic OAuth)",
            LoginKind::Codex => "Codex (ChatGPT OAuth)",
            LoginKind::Grok => "Grok (xAI OAuth)",
            LoginKind::OpenRouter => "OpenRouter (OAuth key)",
            LoginKind::Gemini => "Gemini (Google OAuth)",
        }
    }
}

/// What takes the keys. `idx` is an account's place in display order; it is
/// put right before every frame and key ([`App::refresh`]), so it always
/// means the account that is selected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    /// The open screen.
    Normal,
    /// Typing in the open list's filter; the list follows every letter.
    Filter,
    /// `:` — anything by name.
    Palette,
    /// `?` — the keys.
    Help,
    /// All that is wrong now (`!`).
    Wrong,
    /// Changing a setting ([`screens::settings::Settings::edit`]).
    Setting,
    /// Typing an API key to add. Masked: never drawn, never logged.
    AddKey,
    /// Typing the account's own limits.
    EditLimits { idx: usize },
    /// Choosing who the account is for; `item` is the row of the list.
    PoolPicker { idx: usize, item: usize },
    /// A delete that waits for its answer.
    ConfirmRemove { idx: usize },
    /// Spending a reset credit waits for its answer.
    ConfirmReset { idx: usize },
    /// Choosing the provider of a new sign-in.
    NewLogin { idx: usize },
    /// The account's menu.
    ContextMenu { idx: usize, item: usize },
}

impl Mode {
    /// The account it is about.
    fn account(&mut self) -> Option<&mut usize> {
        match self {
            Mode::EditLimits { idx }
            | Mode::PoolPicker { idx, .. }
            | Mode::ConfirmRemove { idx }
            | Mode::ConfirmReset { idx }
            | Mode::ContextMenu { idx, .. } => Some(idx),
            _ => None,
        }
    }
}

/// Keys-panel state (`docs/keys-history/spec.md` K-0): WHICH durable-usage
/// question the `K` overlay is asking, and the answer it is showing.
///
/// The panel no longer renders the in-memory lifetime aggregates that ride on
/// the dashboard document — it renders the answer to an explicit
/// (window, models) query against the durable store, fetched in the
/// background. That is why `loading`/`error` are first-class here: a pending
/// or failed query must SAY so, never fall back to unfiltered data wearing a
/// filtered label.
#[derive(Debug, Clone, Default)]
pub(crate) struct KeysPanel {
    /// Trailing window (`w` cycles); `all` by default — the pre-existing
    /// behavior.
    pub window: crate::key_usage::UsageWindow,
    /// Selected models (`f` picker). EMPTY = every model.
    pub models: std::collections::BTreeSet<String>,
    /// Scroll offset in FLATTENED rows (tenant rows + their model rows).
    pub scroll: usize,
    /// A query is in flight.
    pub loading: bool,
    /// The dashboard clock when the panel started loading: the title's
    /// `loading…` shimmer sweeps from there. A re-query while one is still
    /// in flight keeps it — the label has not changed.
    pub loading_since: Duration,
    /// The last query's failure, shown instead of rows.
    pub error: Option<String>,
    /// The last successful answer (shared, so a Chrome clone is cheap).
    /// DROPPED the moment a different question is asked — rows that answered
    /// the previous window/filter must never sit under the new label.
    pub doc: Option<std::sync::Arc<crate::key_usage::KeysUsageDoc>>,
    /// Models observed by the last successful answer, cached SEPARATELY from
    /// it so dropping stale rows never empties the `f` picker.
    pub available: Vec<String>,
    /// The open model picker, if any.
    pub picker: Option<KeysPicker>,
    /// Newest dispatched query id — older deliveries are dropped, so a fast
    /// `w w w` can never render an out-of-order answer.
    pub generation: u64,
}

/// The `f` multi-select model picker (keys-history K-0) — twolab-tui's
/// `multi_select`, which owns the offered models, their checkboxes (the
/// working selection, applied to the panel only on Enter), the cursor and
/// the filter.
#[derive(Debug, Clone)]
pub(crate) struct KeysPicker {
    pub list: twolab_tui::multi_select::MultiSelect,
    /// `/` opened the filter: printable keys type into it (so `a`, `c`, `j`,
    /// `k`, `f` and `q` stay picker keys until then).
    pub filtering: bool,
}

impl KeysPicker {
    /// Rows the picker shows before it scrolls.
    const ROWS: usize = 10;

    /// A picker offering `options` (the models observed in the current
    /// window, UNIONED with anything already selected, so a selection made
    /// under a wider window stays visible and deselectable), `selected`
    /// checked.
    pub(crate) fn new(
        options: Vec<String>,
        selected: &std::collections::BTreeSet<String>,
    ) -> KeysPicker {
        KeysPicker {
            list: Self::list(options, selected),
            filtering: false,
        }
    }

    fn list(
        options: Vec<String>,
        selected: &std::collections::BTreeSet<String>,
    ) -> twolab_tui::multi_select::MultiSelect {
        use twolab_tui::multi_select::{MultiItem, MultiSelect};
        let items = options
            .into_iter()
            .map(|m| {
                let checked = selected.contains(&m);
                MultiItem::new(m.clone(), m).checked(checked)
            })
            .collect();
        MultiSelect::new(items).max_rows(Self::ROWS)
    }

    /// The offered model names, in order.
    pub(crate) fn options(&self) -> Vec<String> {
        self.list.items().iter().map(|i| i.id.clone()).collect()
    }

    /// The working selection.
    pub(crate) fn selected(&self) -> std::collections::BTreeSet<String> {
        self.list.checked_ids().into_iter().collect()
    }

    /// Offer `options` instead, keeping what is checked, the filter and the
    /// row under the cursor (the list has no way to set items or the cursor
    /// in place — library gap — so it is rebuilt and moved back).
    fn rebuild(&mut self, options: Vec<String>, selected: &std::collections::BTreeSet<String>) {
        use twolab_tui::{Key, KeyInput};
        let cursor = self
            .list
            .selected()
            .and_then(|i| self.list.items().get(i))
            .map(|i| i.id.clone());
        let mut list = Self::list(options, selected).with_query(self.list.search_query());
        if let Some(id) = cursor {
            for _ in 0..list.visible_len() {
                if list
                    .selected()
                    .and_then(|i| list.items().get(i))
                    .map(|i| &i.id)
                    == Some(&id)
                {
                    break;
                }
                list.key(KeyInput::new(Key::Down));
            }
        }
        self.list = list;
    }

    /// `a` / `c`: check or clear every offered model.
    fn set_all(&mut self, checked: bool) {
        let all: std::collections::BTreeSet<String> = if checked {
            self.options().into_iter().collect()
        } else {
            Default::default()
        };
        self.rebuild(self.options(), &all);
    }
}

/// One dispatched keys-usage query, drained by the event loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct KeysQuery {
    pub generation: u64,
    pub window: crate::key_usage::UsageWindow,
    pub models: Vec<String>,
}

/// One keys-usage answer delivered back to the event loop.
#[derive(Debug)]
pub(crate) struct KeysLoad {
    pub generation: u64,
    pub result: Result<crate::key_usage::KeysUsageDoc, String>,
}

/// Everything one frame shows that is not in the view or a screen's own
/// state: what is open, what was said last, the clock. A snapshot of the
/// [`App`], taken once per frame.
pub(crate) struct Chrome {
    /// Render tick counter (spinners, gradients).
    pub frame: usize,
    pub mode: Mode,
    pub screen: Screen,
    pub status_line: Option<StatusMsg>,
    pub toasts: twolab_tui::toast::ToastQueue,
    /// The dashboard's own clock ([`App::clock_at`]).
    pub clock: Duration,
    /// Since when the daemon has (not) answered.
    pub attach_wait: Duration,
    pub motion: twolab_tui::Motion,
    pub keys: KeysPanel,
    pub account_sort: triage::AccountSort,
    /// [`App::order_at`].
    pub order_at: SystemTime,
    /// Redemptions whose outcome is unknown, the latest first.
    pub reset_held: Vec<PendingRedemption>,
    /// `None` when the daemon is this process.
    pub attach: Option<Attach>,
    /// The open text field. A masked one draws dots only.
    pub field: ComposerState,
    pub quota_display_override: Option<crate::config::QuotaDisplay>,
    pub reset_absolute: bool,
    pub menu_anchor: Option<(u16, u16)>,
    pub copy_mode: bool,
    pub raw_modal: Option<RawModal>,
    pub account_modal: Option<AccountModal>,
    pub ambiguous_wide: bool,
    pub color_level: twolab_tui::color::ColorLevel,
}

/// The click-opened account detail modal (.prd/19 rules 6–7). Holds the
/// account's REAL id — never a display index, because the table reorders every
/// frame (`display_order`) — plus the modal state (as [`InputModal`]). The
/// body is rebuilt from `view.snapshot` each frame, so it never goes stale
/// and the render pass closes it when the account leaves the pool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AccountModal {
    pub account: String,
    pub state: ModalState,
}

impl AccountModal {
    /// Opened on `account`, scrolled to the top.
    pub(crate) fn new(account: String) -> AccountModal {
        AccountModal {
            account,
            state: ModalState::new(),
        }
    }
}

/// A key on an open text modal (input, account): Esc, `q` and Enter close
/// it (`true`); ↑↓ `j` `k` PgUp PgDn Home End scroll it from what the last
/// frame drew. Every other key is swallowed.
fn modal_key(state: &mut ModalState, code: KeyCode) -> bool {
    let code = match code {
        KeyCode::Char('q') => return true,
        KeyCode::Char('k') => KeyCode::Up,
        KeyCode::Char('j') => KeyCode::Down,
        other => other,
    };
    key_input(code).is_some_and(|key| state.key(key) == ModalOutcome::Closed)
}

/// A mouse event on an open text modal: the wheel scrolls `step` rows, a
/// press on the scrollbar jumps there or grabs the thumb, a drag moves it,
/// and a press on `esc close` closes the modal (`true`). `target` is what
/// the last frame drew under the pointer. Every event is swallowed, so
/// nothing reaches the rows beneath.
fn modal_mouse(
    state: &mut ModalState,
    mouse: &crossterm::event::MouseEvent,
    target: Option<&ui::ClickTarget>,
    step: isize,
) -> bool {
    match mouse.kind {
        MouseEventKind::ScrollUp => {
            state.scroll_by(-step);
        }
        MouseEventKind::ScrollDown => {
            state.scroll_by(step);
        }
        MouseEventKind::Down(MouseButton::Left) => match target {
            Some(ui::ClickTarget::ModalClose) => return true,
            Some(ui::ClickTarget::ModalScrollbar) => {
                state.press(mouse.column, mouse.row);
            }
            // Anywhere else: swallowed, and a thumb still held is let go.
            _ => state.release(),
        },
        MouseEventKind::Drag(MouseButton::Left) => {
            state.drag(mouse.column, mouse.row);
        }
        MouseEventKind::Up(MouseButton::Left) => state.release(),
        _ => {}
    }
    false
}

/// Local store lookups and remote HTTP requests run asynchronously, so the
/// raw viewer opens Loading and resolves to Ready/Failed.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum RawModalState {
    Loading,
    Failed(String),
    /// Prebuilt per-tab lines behind an `Arc` — `Chrome` is cloned every
    /// frame, and a Ready body can be megabytes of styled lines.
    Ready(std::sync::Arc<ui::RawContent>),
}

/// The click-opened raw request/response viewer (UI-7). Unlike [`InputModal`]
/// it owns its content (fetched once) — it never goes stale and survives the
/// entry aging out of the activity ring.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RawModal {
    /// Activity id, used by the save-file names (`llmux-raw-<id>…`).
    pub id: u64,
    /// Monotonic open-generation (UI-8): bumped every time a modal opens, so a
    /// stale background delivery (a slow raw fetch or a queued export) for a
    /// PRIOR open can't land on the modal the user reopened. Keyed on this,
    /// not just [`ActivityKey`] — the key omits the activity id and a
    /// close→reopen of the SAME row would otherwise accept the old fetch.
    pub generation: u64,
    pub title: String,
    /// Index into the Ready content's tab list (2 or 4 tabs, UI-8); clamped
    /// at draw/use time so a stale index can never panic.
    pub tab: usize,
    /// First body row in view, in rows wrapped at the modal's width
    /// (clamped by the frame that draws it).
    pub scroll: usize,
    /// The body view's cache across frames (measured rows, long lines
    /// wrapped at the width) — one per opened modal.
    pub view: ui::RawBodyView,
    /// Animation frame for the Loading spinner (advances with the shared tick).
    pub spin: usize,
    /// The dashboard clock when it opened: the Loading label's shimmer sweeps
    /// from there.
    pub since: Duration,
    /// Action feedback ("copied … → pbcopy" / "saved → …") with its outcome
    /// and when it was set, shown in place of the key legend. The app drops
    /// it from the frame's chrome once [`STATUS_TTL`] has passed, so the draw
    /// never reads a clock.
    pub flash: Option<(StatusMsg, Instant)>,
    pub state: RawModalState,
}

/// A queued raw-record fetch: the clicked entry's stable key (its `at_ms` is
/// the timestamp half of the raw-io lookup), the activity id, and what the
/// content builder needs from open time (general lines + curl context).
struct RawFetchReq {
    generation: u64,
    id: u64,
    general: ui::RawGeneral,
    /// The lookup key's timestamp half (the record's `at_ms`).
    at_ms: u64,
}

/// Result of a background raw fetch, delivered on the raw channel.
struct RawLoad {
    generation: u64,
    result: Result<std::sync::Arc<ui::RawContent>, String>,
}

/// A queued export (copy/save) action (UI-8): run on the blocking pool so a
/// wedged clipboard tool or a slow Downloads mount can never freeze the TUI
/// event loop. Carries the modal generation so a late result flashes only on
/// the modal that requested it.
struct ClipReq {
    /// Who asked, so the outcome lands where they look.
    origin: ClipOrigin,
    generation: u64,
    button: ui::RawButton,
    id: u64,
    /// Prebuilt payload for the chosen action (body / curl / all / record).
    payload: String,
    /// File-name label for the save actions (tab slug, empty for save-all).
    label: String,
    /// Whether this action writes a file (vs. copies to the clipboard).
    is_save: bool,
    /// File extension for a save action.
    ext: &'static str,
}

/// Where an export was asked for — and so where its outcome shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClipOrigin {
    /// The raw viewer: the outcome flashes on it.
    Raw,
    /// A log line: the outcome is a status message.
    Line,
}

/// Outcome of a background export, delivered on the clip channel.
struct ClipResult {
    origin: ClipOrigin,
    generation: u64,
    message: StatusMsg,
}

/// A usage-control operation queued by a key and executed OFF the event loop
/// (.prd/16). Each one can wait on an upstream round-trip, so none of them may
/// run inline: the loop keeps rendering and taking input while a background
/// task performs the call and delivers a [`ControlResult`] on the control
/// channel.
///
/// The same enum drives BOTH backends: local calls the daemon's in-process
/// service, attach POSTs the same operation to the daemon. There is exactly
/// one semantics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ControlOp {
    /// Explicit usage refresh. `None` = every supported account.
    Refresh { account: Option<String> },
    /// Redeem ONE reset. The idempotency key is minted by the CLIENT before
    /// the send and reused verbatim on every retry — a new key could spend a
    /// second reset.
    Reset {
        account: String,
        request_id: String,
        credit_id: Option<String>,
        /// This action minted `request_id`. Only then does a refusal that
        /// spent nothing settle it: a refused RETRY says nothing about the
        /// earlier attempt, which may have spent the credit.
        fresh: bool,
    },
    /// Manual switch, which refreshes the target's usage first (including an
    /// already-active target) and may come back with a refresh warning.
    Switch { account: String },
}

/// A redemption whose outcome this client is still holding: the account, the
/// key that must be reused, and the credit it named. Kept until a TERMINAL
/// outcome arrives (or the daemon reports none pending) — closing the dialog
/// does not clear it, and no new id may be minted for the account while it is
/// set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingRedemption {
    pub account: String,
    pub request_id: String,
    pub credit_id: Option<String>,
}

/// Outcome of a background control operation.
struct ControlResult {
    /// Operator-facing status message, with its outcome.
    message: StatusMsg,
    /// A redemption to hold (uncertain outcome / a conflicting pending id the
    /// daemon reported), replacing whatever the client held.
    hold: Option<PendingRedemption>,
    /// A settled redemption (a terminal outcome, or a refusal of a request
    /// this action created that spent nothing): stop holding the key.
    resolved: Option<String>,
}

/// The daemon in another process, as the top row shows it.
#[derive(Debug, Clone)]
pub(crate) struct Attach {
    pub connected: bool,
    /// Its machine, when that is not this one.
    pub host: Option<String>,
}

impl Remote {
    fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        let request = self
            .client
            .request(method, format!("{}{path}", self.base_url));
        match &self.api_key {
            Some(key) => request.header("x-api-key", key),
            None => request,
        }
    }

    fn get(&self, path: &str) -> reqwest::RequestBuilder {
        self.request(reqwest::Method::GET, path)
    }

    fn post(&self, path: &str) -> reqwest::RequestBuilder {
        self.request(reqwest::Method::POST, path)
    }
}

/// The daemon's answer to one request, or why there is none in words.
async fn daemon_json<T: serde::de::DeserializeOwned>(
    request: reqwest::RequestBuilder,
) -> Result<T, String> {
    let response = request
        .send()
        .await
        .map_err(|_| "the daemon does not answer".to_string())?;
    let status = response.status();
    // An older daemon has no such path, or only another method on it.
    if matches!(
        status,
        reqwest::StatusCode::NOT_FOUND | reqwest::StatusCode::METHOD_NOT_ALLOWED
    ) {
        return Err("the running daemon is older than this dashboard: run `llmux restart`".into());
    }
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        return Err(http_error_text(status, &body));
    }
    response
        .json()
        .await
        .map_err(|e| format!("the daemon's answer cannot be read: {e}"))
}

/// Options for [`run_remote`].
#[derive(Debug, Clone)]
pub struct RemoteOptions {
    /// `http://localhost:<port>` — same base the CLI probes.
    pub base_url: String,
    /// Proxy api key, sent as `x-api-key` (loopback is exempt; harmless).
    pub api_key: Option<String>,
    /// Daemon pid from the probe, for the header marker before the first
    /// document arrives.
    pub pid: Option<u32>,
}

/// Where the dashboard data comes from.
enum Backend {
    /// In-process: live `AppState` (pool + hub) — the document is built
    /// locally each frame. Boxed to keep the two variants size-balanced
    /// (`AppState` is an Arc-heavy 300+ byte struct).
    Local(Box<crate::proxy::server::AppState>),
    /// Attached to a daemon over HTTP. Boxed — it carries a reqwest client +
    /// the last fetched document.
    Remote(Box<Remote>),
}

/// One pool assignment from the switcher's pool picker (`d`, `.prd/28`):
/// what `POST /llmux/pools/assign` carries in attach mode, and what the
/// in-process write takes locally.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PoolAssign {
    /// The account name (as in `/llmux/status`).
    pub account: String,
    /// `shared`, `key:<id>` or a named pool.
    pub pool: String,
    /// The picker row's wording (`Global`, the key's name, the pool's name),
    /// for the status line.
    pub label: String,
    /// `u`: the loan ends at the account's next weekly reset (`until:
    /// "reset"`, resolved by the daemon to one hour before it).
    pub until_reset: bool,
}

impl PoolAssign {
    /// The request body of `POST /llmux/pools/assign`.
    fn body(&self) -> serde_json::Value {
        let mut body = serde_json::json!({ "account": self.account, "pool": self.pool });
        if self.until_reset {
            body["until"] = serde_json::json!(crate::proxy::pool_admin::UNTIL_SOURCE_RESET);
        }
        body
    }

    /// The status line once the daemon took it.
    fn done_line(&self) -> String {
        if self.pool == crate::scheduler::PoolId::SHARED {
            format!("moved {} to global", self.account)
        } else if self.until_reset {
            format!(
                "moved {} to {} until its next reset",
                self.account, self.label
            )
        } else {
            format!("moved {} to {}", self.account, self.label)
        }
    }
}

/// A daemon in another process.
struct Remote {
    client: reqwest::Client,
    base_url: String,
    api_key: Option<String>,
    doc: Option<DashboardDoc>,
    connected: bool,
    pending_pause: Option<(String, bool)>,
    pending_limits: Option<(String, crate::config::AccountLimits)>,
    pending_pool: Option<PoolAssign>,
    pending_add: Option<String>,
    pending_remove: Option<String>,
}

/// What the background brought back.
enum Load {
    /// A stretch of the request log on disk.
    Requests(Result<screens::feed::Stretch, String>),
    /// The end of `server.log`.
    LogFile(Vec<crate::logging::LogLine>),
    Logs(Result<crate::dashboard::LogPageDoc, String>),
    Settings(Result<crate::settings::SettingsPage, String>),
    /// The answer to one change.
    Set(Result<crate::settings::SetAck, String>),
}

struct App {
    backend: Backend,
    mode: Mode,
    screen: Screen,
    screens: Screens,
    frame: usize,
    should_quit: bool,
    status: Option<(StatusMsg, Instant)>,
    started: Instant,
    toasts: twolab_tui::toast::ToastQueue,
    link_since: Instant,
    /// What the last frame drew: its click targets, the list's scrollbar and
    /// the selected account's row.
    hits: ui::Hits,
    table_scroll: Option<ui::TableScroll>,
    table_drag: twolab_tui::scrollbar::ScrollbarDrag,
    account_row: Option<(u16, u16)>,
    /// The ids of the account rows on screen, by row.
    drawn_accounts: Vec<String>,
    /// The process and the config file of the daemon the view came from.
    daemon: Option<(u32, Option<String>)>,
    /// A setting picked by name: its change opens when its value is here.
    edit_setting: Option<&'static str>,
    raw_chrome: ui::RawModalChrome,
    raw_drag: twolab_tui::scrollbar::ScrollbarDrag,
    menu_anchor: Option<(u16, u16)>,
    /// The selected account's id: rows reorder and accounts come and go, the
    /// selection stays with the account.
    picked: Option<String>,
    /// The moment the order of the accounts was last worked out for
    /// ([`App::refresh`]). The order by next use changes with the clock: what
    /// a frame draws and what a key acts on is the same order.
    order_at: SystemTime,
    account_sort: triage::AccountSort,
    field: ComposerState,
    field_width: u16,
    pending_login: Option<LoginKind>,
    quota_display_override: Option<crate::config::QuotaDisplay>,
    reset_absolute: bool,
    /// A press landed on a toast: its drag and release are the toast's too.
    toast_press: bool,
    copy_mode: bool,
    copy_since: Option<Instant>,
    held_for: Duration,
    raw_modal: Option<RawModal>,
    account_modal: Option<AccountModal>,
    pending_raw: Option<RawFetchReq>,
    raw_tx: Option<mpsc::Sender<RawLoad>>,
    raw_generation: u64,
    pending_clip: std::collections::VecDeque<ClipReq>,
    clip_inflight: bool,
    clip_tx: Option<mpsc::Sender<ClipResult>>,
    pending_control: Option<ControlOp>,
    control_inflight: bool,
    refresh_all_inflight: bool,
    /// The refresh under way was not asked for: opening Accounts started it,
    /// and its outcome is on the screen, not in a message.
    quiet_refresh: bool,
    control_tx: Option<mpsc::Sender<(bool, ControlResult)>>,
    /// The redemption whose outcome is unknown, and those of other accounts
    /// before it.
    pending_redemption: Option<PendingRedemption>,
    older_redemptions: Vec<PendingRedemption>,
    keys: KeysPanel,
    pending_keys: Option<KeysQuery>,
    keys_tx: Option<mpsc::Sender<KeysLoad>>,
    load_tx: Option<mpsc::Sender<Load>>,
    logs_asked: Option<Instant>,
    /// When the client keys' numbers were last asked for.
    keys_asked: Option<Instant>,
    /// The last change sent to the daemon, for a test without an event loop.
    #[cfg(test)]
    sent: Option<(String, serde_json::Value)>,
}

impl App {
    fn new(backend: Backend) -> Self {
        Self {
            backend,
            mode: Mode::Normal,
            screen: Screen::Home,
            screens: Screens::default(),
            frame: 0,
            should_quit: false,
            status: None,
            started: Instant::now(),
            toasts: twolab_tui::toast::ToastQueue::new(),
            link_since: Instant::now(),
            hits: ui::Hits::new(),
            table_scroll: None,
            table_drag: Default::default(),
            account_row: None,
            drawn_accounts: Vec::new(),
            daemon: None,
            edit_setting: None,
            raw_chrome: ui::RawModalChrome::default(),
            raw_drag: Default::default(),
            menu_anchor: None,
            picked: None,
            order_at: SystemTime::now(),
            account_sort: triage::AccountSort::default(),
            field: Default::default(),
            field_width: 0,
            pending_login: None,
            quota_display_override: None,
            reset_absolute: false,
            toast_press: false,
            copy_mode: false,
            copy_since: None,
            held_for: Duration::ZERO,
            raw_modal: None,
            account_modal: None,
            pending_raw: None,
            raw_tx: None,
            raw_generation: 0,
            pending_clip: std::collections::VecDeque::new(),
            clip_inflight: false,
            clip_tx: None,
            pending_control: None,
            control_inflight: false,
            refresh_all_inflight: false,
            quiet_refresh: false,
            control_tx: None,
            pending_redemption: None,
            older_redemptions: Vec::new(),
            keys: KeysPanel::default(),
            pending_keys: None,
            keys_tx: None,
            load_tx: None,
            logs_asked: None,
            keys_asked: None,
            #[cfg(test)]
            sent: None,
        }
    }

    /// The view-model of this moment; `None` while attached and before the
    /// first document arrives.
    fn view(&self, now: SystemTime) -> Option<DashboardView> {
        match &self.backend {
            Backend::Local(state) => Some(DashboardView::from_doc(&crate::dashboard::build_doc(
                state, now,
            ))),
            Backend::Remote(remote) => remote.doc.as_ref().map(DashboardView::from_doc),
        }
    }

    /// Bring what the screens keep up to `view`: requests that finished
    /// since, and the selected account's place. Before every frame and key.
    fn refresh(&mut self, view: &DashboardView) {
        let new = self
            .screens
            .feed
            .live(&view.completed, &view.session_labels);
        if !new.is_empty() {
            self.screens.requests.arrived(&self.screens.feed, &new);
        }
        self.daemon = Some((view.pid, view.config_path.clone()));
        self.order_at = SystemTime::now();
        let order = view.display_order(self.account_sort, self.order_at);
        let accounts = &view.snapshot.accounts;
        let cursor = &mut self.screens.accounts.cursor;
        let place = self
            .picked
            .as_deref()
            .and_then(|id| order.iter().position(|&i| accounts[i].id.0 == id));
        match place {
            Some(at) => cursor.at = at,
            None => {
                // It left the pool: what was open about it goes with it, and
                // the account that took its row is only selected.
                if let (Some(gone), true) = (self.picked.take(), self.mode.account().is_some()) {
                    self.mode = Mode::Normal;
                    self.menu_anchor = None;
                    self.close_field();
                    self.set_status(StatusMsg::warn(format!("{gone} is gone")));
                }
                let cursor = &mut self.screens.accounts.cursor;
                cursor.at = cursor.at.min(order.len().saturating_sub(1));
                self.picked = order.get(cursor.at).map(|&i| accounts[i].id.0.clone());
            }
        }
        let at = self.screens.accounts.cursor.at;
        if let Some(idx) = self.mode.account() {
            *idx = at;
        }
    }

    /// A question is open whose answer changes something for good, or cuts
    /// off traffic.
    fn asks(&self) -> bool {
        matches!(
            self.mode,
            Mode::ConfirmRemove { .. } | Mode::ConfirmReset { .. }
        ) || self.screens.settings.asks()
    }

    /// Select the account in row `at`.
    fn pick(&mut self, at: usize, view: Option<&DashboardView>) {
        let Some(view) = view else { return };
        let order = view.display_order(self.account_sort, self.order_at);
        let at = at.min(order.len().saturating_sub(1));
        self.screens.accounts.cursor.at = at;
        self.picked = order
            .get(at)
            .map(|&i| view.snapshot.accounts[i].id.0.clone());
    }

    /// The daemon runs on this machine: its files are readable here.
    ///
    /// A loopback address is not enough: an `ssh -L` tunnel to another
    /// machine has one too. The daemon's own process and its config file
    /// have to be here as well.
    fn on_this_machine(&self) -> bool {
        match &self.backend {
            Backend::Local(_) => true,
            Backend::Remote(remote) => {
                base_url_is_loopback(&remote.base_url)
                    && self.daemon.as_ref().is_some_and(|(pid, config)| {
                        crate::cli::daemon::pid_alive(*pid)
                            && config.as_ref().is_some_and(|c| is_here(c))
                    })
            }
        }
    }

    /// The frame's chrome at `now`, the one clock reading of the frame:
    /// expired messages are dropped here and every age is measured from it.
    fn chrome_at(&self, now: Instant) -> Chrome {
        let live = |at: &Instant| now.saturating_duration_since(*at) < STATUS_TTL;
        Chrome {
            frame: self.frame,
            mode: self.mode,
            screen: self.screen,
            keys: self.keys.clone(),
            account_sort: self.account_sort,
            order_at: self.order_at,
            reset_held: self.held_redemptions().cloned().collect(),
            // Only while a field is open; a masked clone hides its text the
            // same way the original does.
            field: if self.field_open() {
                self.field.clone()
            } else {
                Default::default()
            },
            quota_display_override: self.quota_display_override,
            reset_absolute: self.reset_absolute,
            menu_anchor: self.menu_anchor,
            copy_mode: self.copy_mode,
            // The loading spinner rides the shared tick counter.
            raw_modal: self.raw_modal.clone().map(|mut m| {
                m.spin = self.frame;
                m.flash = m.flash.filter(|(_, at)| live(at));
                m
            }),
            account_modal: self.account_modal.clone(),
            ambiguous_wide: ambiguous_wide(),
            color_level: color_level(),
            status_line: self
                .status
                .as_ref()
                .filter(|(_, at)| live(at))
                .map(|(msg, _)| msg.clone()),
            toasts: self.toasts.clone(),
            clock: self.clock_at(now),
            attach_wait: now.saturating_duration_since(self.link_since),
            motion: motion(),
            attach: match &self.backend {
                Backend::Local(_) => None,
                Backend::Remote(remote) => Some(Attach {
                    connected: remote.connected,
                    host: (!base_url_is_loopback(&remote.base_url))
                        .then(|| host_of(&remote.base_url).to_string()),
                }),
            },
        }
    }

    /// True when this dashboard is attached to a remote daemon (not the
    /// in-process server). Reused to decide where a minted login credential is
    /// injected (in-process vs. `POST /llmux/inject-account`).
    fn is_remote(&self) -> bool {
        matches!(self.backend, Backend::Remote(_))
    }

    /// Active status-line text, if it hasn't expired.
    #[cfg(test)]
    fn status_line(&self) -> Option<&str> {
        self.status
            .as_ref()
            .filter(|(_, since)| since.elapsed() < STATUS_TTL)
            .map(|(msg, _)| msg.text.as_str())
    }

    /// The dashboard's own clock at `now`: time since it started, less the
    /// time copy mode held the screen. It stands still while copy mode is on
    /// — no frame is drawn then — so a toast that arrives meanwhile, or was
    /// up when `v` was pressed, is not used up before anyone could read it.
    fn clock_at(&self, now: Instant) -> Duration {
        let holding = self
            .copy_since
            .map_or(Duration::ZERO, |since| now.saturating_duration_since(since));
        now.saturating_duration_since(self.started)
            .saturating_sub(self.held_for.saturating_add(holding))
    }

    /// Turn copy mode on or off at `now`, stopping or restarting the
    /// dashboard's clock with it.
    fn set_copy_mode(&mut self, on: bool, now: Instant) {
        if on == self.copy_mode {
            return;
        }
        self.copy_mode = on;
        if on {
            self.copy_since = Some(now);
        } else if let Some(since) = self.copy_since.take() {
            self.held_for = self
                .held_for
                .saturating_add(now.saturating_duration_since(since));
        }
    }

    /// Show a status message. A short one is the footer's one-row flash; one
    /// that carries several facts (a multi-account refresh with failures) is
    /// a toast card instead, one line per fact, and the footer row gives way
    /// to it. A newer card replaces the one up rather than queueing behind.
    fn set_status(&mut self, msg: StatusMsg) {
        let now = Instant::now();
        if msg.lines.is_empty() {
            self.status = Some((msg, now));
            return;
        }
        self.status = None;
        let toast = twolab_tui::toast::Toast::new(msg.outcome.into(), msg.text)
            .lines(msg.lines)
            .key("status");
        let clock = self.clock_at(now);
        self.toasts.push(toast, clock);
    }

    fn apply_fetch(&mut self, msg: FetchMsg) {
        if let Backend::Remote(remote) = &mut self.backend {
            let connected = matches!(msg, FetchMsg::Doc(_));
            if connected != remote.connected {
                self.link_since = Instant::now();
            }
            match msg {
                FetchMsg::Doc(doc) => {
                    remote.doc = Some(*doc);
                    remote.connected = true;
                }
                FetchMsg::Lost => remote.connected = false,
            }
        }
    }

    /// Something is already under way that `op` must wait for. Refreshing
    /// everything blocks only itself.
    fn control_busy(&self, refresh_all: bool) -> bool {
        self.control_inflight
            || self.pending_control.is_some()
            || (refresh_all && self.refresh_all_inflight)
    }

    /// Queue one control operation for the event loop, unless one is already
    /// running: a second Enter on a redemption must never start a second one.
    /// Returns whether it was accepted; a caller that changes state with it
    /// (the redemption holds its idempotency key from here) goes by that.
    fn queue_control(&mut self, op: ControlOp, pending_status: String) -> bool {
        if self.control_busy(op == ControlOp::Refresh { account: None }) {
            self.set_status(StatusMsg::warn(
                "One thing at a time: the last one still runs",
            ));
            return false;
        }
        self.pending_control = Some(op);
        self.quiet_refresh = false;
        // Accepted and under way: the outcome replaces it when it lands.
        self.set_status(StatusMsg::ok(pending_status));
        true
    }

    fn take_pending_control(&mut self) -> Option<ControlOp> {
        self.pending_control.take()
    }

    /// Run one control operation OFF the event loop. Local calls the daemon's
    /// in-process service; attach POSTs the same operation. Both deliver their
    /// outcome on the control channel, so the TUI keeps rendering meanwhile.
    fn spawn_control(&mut self, op: ControlOp) {
        let Some(tx) = self.control_tx.clone() else {
            // Only in unit tests that never run `event_loop`; they assert on
            // the QUEUED operation, not on its delivery.
            return;
        };
        let refresh_all = op == ControlOp::Refresh { account: None };
        if refresh_all {
            self.refresh_all_inflight = true;
        } else {
            self.control_inflight = true;
        }
        match &self.backend {
            Backend::Local(state) => {
                let state = (**state).clone();
                tokio::spawn(async move {
                    let result = run_control_local(&state, op).await;
                    let _ = tx.send((refresh_all, result)).await;
                });
            }
            Backend::Remote(remote) => {
                let client = remote.client.clone();
                let base_url = remote.base_url.clone();
                let api_key = remote.api_key.clone();
                tokio::spawn(async move {
                    let result =
                        run_control_remote(&client, &base_url, api_key.as_deref(), op).await;
                    let _ = tx.send((refresh_all, result)).await;
                });
            }
        }
    }

    /// A background control operation delivered: free ITS slot, then apply the
    /// outcome. A finished refresh must not free the slot of a redemption that
    /// is still under way.
    fn control_finished(&mut self, refresh_all: bool, result: ControlResult) {
        if refresh_all {
            self.refresh_all_inflight = false;
            if !std::mem::take(&mut self.quiet_refresh) {
                self.set_status(result.message);
            }
            return;
        }
        self.apply_control_result(result);
    }

    /// Apply a delivered control outcome: free the single-flight slot, show
    /// the message, and update the held redemption. `hold` replaces the held
    /// key (uncertain outcome, or a pending id the daemon reported); `resolved`
    /// clears it, and brings back the hold another account had before. Only a
    /// terminal outcome, or a clean refusal of a request this action created,
    /// resolves.
    fn apply_control_result(&mut self, result: ControlResult) {
        self.control_inflight = false;
        if let Some(hold) = result.hold {
            self.pending_redemption = Some(hold);
        }
        if let Some(account) = result.resolved {
            if self
                .pending_redemption
                .as_ref()
                .is_some_and(|p| p.account == account)
            {
                self.pending_redemption = self.older_redemptions.pop();
            }
        }
        self.set_status(result.message);
    }

    fn on_key(&mut self, key: KeyEvent, view: Option<&DashboardView>) {
        if key.kind != KeyEventKind::Press {
            return;
        }
        let ctrl = key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        // Ctrl-C quits from anywhere.
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.should_quit = true;
            return;
        }
        // Copy mode swallows every key but `v` and Esc, which take the mouse
        // back: a stray key must not move what is being selected.
        if self.copy_mode {
            if matches!(key.code, KeyCode::Char('v') | KeyCode::Esc) {
                self.set_copy_mode(false, Instant::now());
            }
            return;
        }
        if key.code == KeyCode::Char('v')
            && !ctrl
            && self.mode == Mode::Normal
            && !self.keys_filter_typing()
        {
            self.set_copy_mode(true, Instant::now());
            return;
        }
        // An open modal takes every key, so none reaches what is under it.
        if self.raw_modal.is_some() {
            return self.on_key_raw_modal(key.code);
        }
        if self.account_modal.is_some() {
            return self.on_key_account_modal(key.code);
        }
        match self.mode {
            Mode::Normal => {}
            Mode::Filter => return self.on_key_filter(key, view),
            Mode::Palette => return self.on_key_palette(key, view),
            Mode::Help | Mode::Wrong => {
                self.mode = Mode::Normal;
                return;
            }
            Mode::Setting => return self.on_key_setting(key),
            Mode::AddKey => return self.on_key_add(key),
            Mode::EditLimits { idx } => return self.on_key_edit_limits(key, idx, view),
            Mode::PoolPicker { idx, item } => {
                return self.on_key_pool_picker(key.code, idx, item, view)
            }
            Mode::ConfirmRemove { idx } => return self.on_key_confirm_remove(key.code, idx, view),
            Mode::ConfirmReset { idx } => return self.on_key_confirm_reset(key.code, idx, view),
            Mode::NewLogin { idx } => return self.on_key_new_login(key.code, idx),
            Mode::ContextMenu { idx, item } => {
                return self.on_key_context_menu(key.code, idx, item, view)
            }
        }
        if ctrl {
            return;
        }
        if self.screen == Screen::Usage && self.keys.picker.is_some() {
            return self.on_key_keys_picker(key.code);
        }
        // The same on every screen.
        match key.code {
            KeyCode::Char('q') => self.should_quit = true,
            KeyCode::Char('?') => self.mode = Mode::Help,
            KeyCode::Char('!') => self.mode = Mode::Wrong,
            KeyCode::Char(':') => {
                self.field = ComposerState::new().single_line();
                self.screens.palette.at = 0;
                self.mode = Mode::Palette;
            }
            KeyCode::Tab => self.open(self.screen.step(1), view),
            KeyCode::BackTab => self.open(self.screen.step(-1), view),
            KeyCode::Char(c) if Screen::from_digit(c).is_some() => {
                self.open(Screen::from_digit(c).unwrap_or_default(), view);
            }
            code => match self.screen {
                Screen::Home => self.on_key_home(code, view),
                Screen::Accounts => self.on_key_accounts(code, view),
                Screen::Requests => self.on_key_requests(code),
                Screen::Usage => self.on_key_usage(code, view),
                Screen::Speed => {
                    if self.screens.speed.key(code, view) {
                        self.open(Screen::Home, view);
                    }
                }
                Screen::Logs => self.on_key_logs(code, view),
                Screen::Settings => self.on_key_settings(code, view),
            },
        }
    }

    /// Open a screen, and ask for what only it needs.
    fn open(&mut self, screen: Screen, view: Option<&DashboardView>) {
        self.screen = screen;
        self.table_drag.release();
        match screen {
            // The reset credits' count is read now and then only.
            Screen::Accounts => {
                let due = view.is_some_and(|v| accounts_entry_refresh_due(v, SystemTime::now()));
                if due && !self.control_busy(true) {
                    self.pending_control = Some(ControlOp::Refresh { account: None });
                    self.quiet_refresh = true;
                }
            }
            Screen::Requests if self.screens.requests.from.is_none() => self.read_back(),
            Screen::Usage if self.screens.usage.by == By::Key => self.request_keys_usage(),
            Screen::Logs => {
                if self.screens.logs.open() {
                    self.read_log_file();
                }
                self.logs_asked = None;
            }
            Screen::Settings => self.ask_settings(),
            _ => {}
        }
    }

    fn on_key_home(&mut self, code: KeyCode, view: Option<&DashboardView>) {
        match code {
            KeyCode::Enter
            | KeyCode::Down
            | KeyCode::Up
            | KeyCode::PageDown
            | KeyCode::Char('j') => {
                self.screens.requests.by_session = false;
                self.open(Screen::Requests, view);
            }
            KeyCode::Char('/') => {
                self.open(Screen::Requests, view);
                self.edit_filter();
            }
            KeyCode::Char('s') => self.open_conversations(view),
            KeyCode::Char('e') => self.run(screens::palette::Do::Failed, view),
            KeyCode::Char('a') => self.open(Screen::Accounts, view),
            KeyCode::Char('g' | 'U') => {
                if self.screens.usage.by == By::Key {
                    self.screens.usage.set_by(By::Model);
                }
                self.open(Screen::Usage, view);
            }
            KeyCode::Char('K') => {
                self.screens.usage.set_by(By::Key);
                self.open(Screen::Usage, view);
            }
            KeyCode::Char('p') => self.open(Screen::Speed, view),
            KeyCode::Char('l') => self.open(Screen::Logs, view),
            KeyCode::Char('c') => self.open(Screen::Settings, view),
            KeyCode::Char('u') => self.toggle_quota_display(view),
            KeyCode::Char('t') => self.toggle_reset_display(),
            _ => {}
        }
    }

    fn open_conversations(&mut self, view: Option<&DashboardView>) {
        if !self.screens.requests.by_session {
            self.screens
                .requests
                .key(KeyCode::Char('g'), &self.screens.feed);
        }
        self.open(Screen::Requests, view);
    }

    fn on_key_accounts(&mut self, code: KeyCode, view: Option<&DashboardView>) {
        let len = view.map_or(0, |v| v.snapshot.accounts.len());
        if self.screens.accounts.cursor.key(code, len) {
            return self.pick(self.screens.accounts.cursor.at, view);
        }
        match code {
            KeyCode::Esc => return self.open(Screen::Home, view),
            KeyCode::Char('u') => return self.toggle_quota_display(view),
            KeyCode::Char('t') => return self.toggle_reset_display(),
            KeyCode::Char('o') => return self.toggle_account_sort(),
            KeyCode::Char('n') => return self.open_new_login(),
            KeyCode::Char('a') => return self.open_add_key(),
            KeyCode::Char('f') => {
                self.queue_control(
                    ControlOp::Refresh { account: None },
                    "Reading every quota…".into(),
                );
                return;
            }
            _ => {}
        }
        if len == 0 {
            return;
        }
        let idx = self.screens.accounts.cursor.at.min(len - 1);
        match code {
            KeyCode::Enter | KeyCode::Char('s') => self.open_menu(idx, self.account_row),
            KeyCode::Char('i' | 'h') => self.open_account_modal(idx, view),
            KeyCode::Char('p') => self.toggle_pause_selected(idx, view),
            KeyCode::Char('L') => self.open_limits_editor(idx, view),
            KeyCode::Char('d') => self.open_pool_picker(idx, view),
            // A capital letter on purpose: spending a credit shares its key
            // with nothing.
            KeyCode::Char('R') => self.open_reset_confirm(idx, view),
            KeyCode::Char('r') => self.mode = Mode::ConfirmRemove { idx },
            _ => {}
        }
    }

    fn open_menu(&mut self, idx: usize, at: Option<(u16, u16)>) {
        self.mode = Mode::ContextMenu { idx, item: 0 };
        self.menu_anchor = at.or(Some((2, 4)));
    }

    fn open_add_key(&mut self) {
        self.field = ComposerState::new().masked(Mask::default());
        self.mode = Mode::AddKey;
    }

    fn open_account_modal(&mut self, idx: usize, view: Option<&DashboardView>) {
        if let Some(account) = self.account_at(idx, view) {
            self.account_modal = Some(AccountModal::new(account.id.0.clone()));
        }
    }

    /// The account in row `idx` of the display order.
    fn account_at<'a>(
        &self,
        idx: usize,
        view: Option<&'a DashboardView>,
    ) -> Option<&'a crate::scheduler::AccountSnapshot> {
        let view = view?;
        let order = view.display_order(self.account_sort, self.order_at);
        view.snapshot.accounts.get(*order.get(idx)?)
    }

    fn on_key_requests(&mut self, code: KeyCode) {
        use screens::requests::Ask;
        match self.screens.requests.key(code, &self.screens.feed) {
            None => {}
            Some(Ask::Open) => self.open_raw_modal(),
            Some(Ask::EditFilter) => self.edit_filter(),
            Some(Ask::ReadBack) => self.read_back(),
            Some(Ask::Home) => self.screen = Screen::Home,
        }
    }

    fn on_key_usage(&mut self, code: KeyCode, view: Option<&DashboardView>) {
        let by = self.screens.usage.by;
        if by == By::Key {
            match code {
                KeyCode::Char('s') | KeyCode::Esc => {}
                code => return self.on_key_keys(code, view),
            }
        }
        if self.screens.usage.key(code, view) {
            return self.open(Screen::Home, view);
        }
        if self.screens.usage.by == By::Key && by != By::Key {
            self.request_keys_usage();
        }
    }

    fn on_key_logs(&mut self, code: KeyCode, view: Option<&DashboardView>) {
        use screens::logs::Ask;
        match self.screens.logs.key(code) {
            None => {}
            Some(Ask::EditFilter) => self.edit_filter(),
            Some(Ask::Home) => self.open(Screen::Home, view),
            Some(Ask::Copy(line)) => self.queue_copy(line),
            Some(Ask::Request(id, at)) => {
                if self.screens.requests.show(&self.screens.feed, id, at) {
                    self.open(Screen::Requests, view);
                } else {
                    self.set_status(StatusMsg::warn(format!(
                        "Request {id} is not in the list; b on Requests reads further back"
                    )));
                }
            }
        }
    }

    fn on_key_settings(&mut self, code: KeyCode, view: Option<&DashboardView>) {
        use screens::settings::Ask;
        match self.screens.settings.key(code) {
            Some(Ask::EditFilter) => self.edit_filter(),
            Some(Ask::Home) => self.open(Screen::Home, view),
            ask => self.setting_asked(ask),
        }
    }

    /// Carry out what the settings screen asked for, and stay in the change
    /// for as long as it is open.
    fn setting_asked(&mut self, ask: Option<screens::settings::Ask>) {
        use screens::settings::Ask;
        match ask {
            Some(Ask::Field(text)) => {
                self.field = ComposerState::new().single_line();
                self.field.insert_str(&text);
            }
            Some(Ask::Set(setting, value)) => self.set_setting(setting.key, value),
            _ => {}
        }
        if self.screens.settings.edit.is_some() {
            self.mode = Mode::Setting;
        } else if self.mode == Mode::Setting {
            self.mode = Mode::Normal;
            self.close_field();
        }
    }

    /// Open the change that was picked by name, once its value is known. A
    /// switch is only selected: opening one would flip it.
    fn open_wanted_setting(&mut self) {
        let Some(key) = self.edit_setting else { return };
        let settings = &mut self.screens.settings;
        let here = settings.selected().filter(|s| s.key == key);
        let still = self.screen == Screen::Settings && self.mode == Mode::Normal;
        let (true, Some(setting)) = (still, here) else {
            self.edit_setting = None;
            return;
        };
        if settings.value(key).is_none() {
            return;
        }
        self.edit_setting = None;
        if setting.kind != crate::settings::Kind::Switch {
            let ask = settings.key(KeyCode::Enter);
            self.setting_asked(ask);
        }
    }

    fn on_key_setting(&mut self, key: KeyEvent) {
        if self.field_open() && !matches!(key.code, KeyCode::Enter | KeyCode::Esc) {
            self.edit_field(key, |c| !c.is_control());
            return;
        }
        let typed = self.field.text().to_string();
        let ask = self.screens.settings.edit_key(key.code, &typed);
        self.setting_asked(ask);
    }

    /// Type in the open list's filter.
    fn edit_filter(&mut self) {
        let query = match self.screen {
            Screen::Requests => self.screens.requests.query(),
            Screen::Logs => self.screens.logs.query(),
            Screen::Settings => self.screens.settings.query(),
            _ => return,
        }
        .to_string();
        self.field = ComposerState::new().single_line();
        if !query.is_empty() {
            self.field.insert_str(&format!("{query} "));
        }
        self.mode = Mode::Filter;
    }

    /// Give the open list the filter as typed so far.
    fn apply_filter(&mut self, query: &str) {
        let query = query.trim();
        match self.screen {
            Screen::Requests => self.screens.requests.set_query(query, &self.screens.feed),
            Screen::Logs => self.screens.logs.set_query(query),
            Screen::Settings => self.screens.settings.set_query(query),
            _ => {}
        }
    }

    fn on_key_filter(&mut self, key: KeyEvent, view: Option<&DashboardView>) {
        match key.code {
            KeyCode::Esc => {
                self.apply_filter("");
                self.mode = Mode::Normal;
                self.close_field();
            }
            KeyCode::Enter => {
                self.mode = Mode::Normal;
                self.close_field();
            }
            KeyCode::Up | KeyCode::Down | KeyCode::PageUp | KeyCode::PageDown => {
                match self.screen {
                    Screen::Requests => self.on_key_requests(key.code),
                    Screen::Logs => self.on_key_logs(key.code, view),
                    Screen::Settings => self.on_key_settings(key.code, view),
                    _ => {}
                }
            }
            _ => {
                self.edit_field(key, |c| !c.is_control());
                let query = self.field.text().to_string();
                self.apply_filter(&query);
            }
        }
    }

    fn on_key_palette(&mut self, key: KeyEvent, view: Option<&DashboardView>) {
        let typed = self.field.text().to_string();
        match key.code {
            KeyCode::Esc => {
                self.mode = Mode::Normal;
                self.close_field();
            }
            KeyCode::Up | KeyCode::Down | KeyCode::Enter => {
                let attached = self.is_remote();
                if let Some(what) = self.screens.palette.key(key.code, &typed, attached) {
                    self.mode = Mode::Normal;
                    self.close_field();
                    self.run(what, view);
                }
            }
            _ => {
                self.edit_field(key, |c| !c.is_control());
                if self.field.text() != typed {
                    self.screens.palette.at = 0;
                }
            }
        }
    }

    /// Do what the palette named.
    fn run(&mut self, what: screens::palette::Do, view: Option<&DashboardView>) {
        use screens::palette::Do;
        match what {
            Do::Go(screen) => self.open(screen, view),
            Do::Usage(by) => {
                self.screens.usage.set_by(by);
                self.open(Screen::Usage, view);
            }
            Do::Conversations => self.open_conversations(view),
            Do::Failed => {
                self.screens.requests.by_session = false;
                self.open(Screen::Requests, view);
                self.apply_filter("status:err");
            }
            Do::Setting(key) => {
                self.open(Screen::Settings, view);
                self.screens.settings.select(key);
                self.edit_setting = Some(key);
                self.open_wanted_setting();
            }
            Do::SignIn => self.open_new_login(),
            Do::AddKey => self.open_add_key(),
            Do::RefreshQuota => {
                self.queue_control(
                    ControlOp::Refresh { account: None },
                    "Reading every quota…".into(),
                );
            }
            Do::Used => self.toggle_quota_display(view),
            Do::Reset => self.toggle_reset_display(),
            Do::CopyMode => self.set_copy_mode(true, Instant::now()),
            Do::Reload => self.reload(),
            Do::Help => self.mode = Mode::Help,
            Do::Wrong => self.mode = Mode::Wrong,
            Do::Quit => self.should_quit = true,
        }
    }

    // --- what is read in the background ------------------------------------

    /// Read the next stretch of older requests from disk.
    fn read_back(&mut self) {
        let requests = &mut self.screens.requests;
        if requests.reading || requests.from == Some(0) {
            return;
        }
        if !self.on_this_machine() {
            self.screens.requests.trouble =
                Some("older requests are on the daemon's machine".into());
            return;
        }
        let (Some(tx), Some(path)) = (
            self.load_tx.clone(),
            crate::cli::daemon::activity_log_path(),
        ) else {
            return;
        };
        self.screens.requests.reading = true;
        let end = self.screens.requests.from;
        tokio::task::spawn_blocking(move || {
            let stretch = match screens::feed::read_back(&path, end) {
                // No request was ever written down: that is all there is.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Default::default()),
                read => read.map_err(|e| format!("older requests cannot be read: {e}")),
            };
            let _ = tx.blocking_send(Load::Requests(stretch));
        });
    }

    /// Read the end of `server.log`: what was logged before the daemon's own
    /// memory begins.
    fn read_log_file(&mut self) {
        let (Some(tx), Ok(path), true) = (
            self.load_tx.clone(),
            crate::cli::daemon::server_log_path(),
            self.on_this_machine(),
        ) else {
            return;
        };
        tokio::task::spawn_blocking(move || {
            let lines = screens::logs::read_tail(&path).unwrap_or_default();
            let _ = tx.blocking_send(Load::LogFile(lines));
        });
    }

    /// While Logs is open, ask for new lines once a second.
    fn poll_logs(&mut self) {
        let due = self
            .logs_asked
            .is_none_or(|at| at.elapsed() >= Duration::from_secs(1));
        if self.screen != Screen::Logs || self.screens.logs.loading || !due {
            return;
        }
        self.logs_asked = Some(Instant::now());
        let after = self.screens.logs.after.unwrap_or(0);
        match &self.backend {
            Backend::Local(state) => {
                let page = state.hub.logs_since(after, usize::MAX);
                self.screens.logs.page(page);
            }
            Backend::Remote(remote) => {
                let Some(tx) = self.load_tx.clone() else {
                    return;
                };
                let request = remote.get(&format!("/llmux/logs?after={after}"));
                self.screens.logs.loading = true;
                tokio::spawn(async move {
                    let _ = tx.send(Load::Logs(daemon_json(request).await)).await;
                });
            }
        }
    }

    fn ask_settings(&mut self) {
        match &self.backend {
            Backend::Local(state) => {
                let page = crate::proxy::server::settings_page(state);
                self.screens.settings.loaded(page);
            }
            Backend::Remote(remote) => {
                let (Some(tx), false) = (self.load_tx.clone(), self.screens.settings.loading)
                else {
                    return;
                };
                let request = remote.get("/llmux/settings");
                self.screens.settings.loading = true;
                tokio::spawn(async move {
                    let _ = tx.send(Load::Settings(daemon_json(request).await)).await;
                });
            }
        }
    }

    fn set_setting(&mut self, key: &str, value: serde_json::Value) {
        #[cfg(test)]
        {
            self.sent = Some((key.to_string(), value.clone()));
        }
        let request = crate::settings::SetRequest {
            key: key.to_string(),
            value,
        };
        match &self.backend {
            Backend::Local(state) => {
                let result = crate::proxy::server::set_setting(state, &request);
                self.setting_done(result.map_err(|e| e.to_string()));
            }
            Backend::Remote(remote) => {
                let Some(tx) = self.load_tx.clone() else {
                    return;
                };
                let request = remote.post("/llmux/settings/set").json(&request);
                tokio::spawn(async move {
                    let _ = tx.send(Load::Set(daemon_json(request).await)).await;
                });
            }
        }
    }

    fn setting_done(&mut self, result: Result<crate::settings::SetAck, String>) {
        let ack = match result {
            Ok(ack) => ack,
            Err(err) => return self.set_status(StatusMsg::fail(format!("Not changed: {err}"))),
        };
        self.screens.settings.acked(&ack);
        // The setting is shown as set, not as `u` had it.
        if ack.key == "quota_display" {
            self.quota_display_override = None;
        }
        let Some(setting) = crate::settings::find(&ack.key) else {
            return;
        };
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let value = setting.show(&ack.value, now.as_secs());
        self.set_status(if ack.applied {
            StatusMsg::ok(format!("{}: {value}", setting.name))
        } else {
            StatusMsg::warn(format!("{}: {value} after `llmux restart`", setting.name))
        });
    }

    fn apply_load(&mut self, load: Load) {
        match load {
            Load::Requests(Ok(stretch)) => {
                let requests = &mut self.screens.requests;
                requests.reading = false;
                requests.trouble = None;
                requests.from = Some(stretch.from);
                let numbers = self.screens.feed.older(stretch);
                self.screens
                    .requests
                    .read_back(&self.screens.feed, &numbers);
            }
            Load::Requests(Err(err)) => {
                self.screens.requests.reading = false;
                self.screens.requests.trouble = Some(err);
            }
            Load::LogFile(lines) => self.screens.logs.before(lines),
            Load::Logs(Ok(page)) => self.screens.logs.page(page),
            Load::Logs(Err(err)) => self.screens.logs.failed(err),
            Load::Settings(page) => {
                self.screens.settings.loaded(page);
                self.open_wanted_setting();
            }
            Load::Set(result) => self.setting_done(result),
        }
    }

    /// Put `line` on the clipboard.
    fn queue_copy(&mut self, line: String) {
        if self.pending_clip.len() >= CLIP_QUEUE_MAX {
            return self.set_status(StatusMsg::warn("Still copying; try again in a moment"));
        }
        self.pending_clip.push_back(ClipReq {
            origin: ClipOrigin::Line,
            generation: 0,
            button: ui::RawButton::Copy,
            id: 0,
            payload: line,
            label: String::new(),
            is_save: false,
            ext: "",
        });
    }

    // --- the mouse ---------------------------------------------------------

    /// Everything the mouse does, the keys do too. Returns whether anything
    /// changed.
    fn on_mouse(
        &mut self,
        mouse: crossterm::event::MouseEvent,
        view: Option<&DashboardView>,
    ) -> bool {
        // Copy mode has handed the mouse to the terminal.
        if self.copy_mode {
            return false;
        }
        if self.toast_press {
            match mouse.kind {
                MouseEventKind::Up(_) => {
                    self.toast_press = false;
                    return true;
                }
                MouseEventKind::Drag(_) => return true,
                _ => self.toast_press = false,
            }
        }
        // What the last frame drew under the pointer, topmost first.
        let target = self
            .hits
            .hit(mouse.column, mouse.row)
            .map(|(_, target)| target.clone());
        let target = target.as_ref();
        if self.raw_modal.is_some() {
            self.on_mouse_raw(&mouse, target);
            return true;
        }
        if let Some(modal) = self.account_modal.as_mut() {
            if modal_mouse(&mut modal.state, &mouse, target, 3) {
                self.account_modal = None;
            }
            return true;
        }
        // A toast lies over what is beneath it: a left click takes it down,
        // and no press on it reaches further.
        if let (Some(&ui::ClickTarget::Toast(id)), MouseEventKind::Down(button)) =
            (target, mouse.kind)
        {
            self.toast_press = true;
            if button == MouseButton::Left {
                let clock = self.clock_at(Instant::now());
                self.toasts.dismiss(id, clock);
            }
            return true;
        }
        let left = matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left));
        let right = matches!(mouse.kind, MouseEventKind::Down(MouseButton::Right));
        match self.mode {
            Mode::Normal => {}
            // A click elsewhere keeps the filter and goes on as a click.
            Mode::Filter if left && target != Some(&ui::ClickTarget::FilterLine) => {
                self.mode = Mode::Normal;
                self.close_field();
            }
            Mode::Filter => {}
            Mode::ContextMenu { idx, .. } => {
                if !(left || right) {
                    return false;
                }
                match target {
                    Some(&ui::ClickTarget::MenuItem(item)) => self.run_menu_item(idx, item, view),
                    Some(ui::ClickTarget::Surface(ui::Surface::Menu)) => {}
                    _ => self.close_menu(),
                }
                return true;
            }
            Mode::Help | Mode::Wrong => {
                if left || right {
                    self.mode = Mode::Normal;
                }
                return left || right;
            }
            Mode::Palette | Mode::Setting => {
                let palette = self.mode == Mode::Palette;
                let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
                match target {
                    Some(&ui::ClickTarget::EditOption(i)) if left => {
                        if palette {
                            self.screens.palette.at = i;
                            self.on_key_palette(key(KeyCode::Enter), view);
                        } else {
                            let ask = self.screens.settings.click(i);
                            self.setting_asked(ask);
                        }
                    }
                    Some(ui::ClickTarget::Surface(ui::Surface::Card)) => {}
                    _ if left && palette => self.on_key_palette(key(KeyCode::Esc), view),
                    _ if left => self.on_key_setting(key(KeyCode::Esc)),
                    _ => return false,
                }
                return true;
            }
            _ => return false,
        }
        if let Some(changed) = self.table_scrollbar_mouse(&mouse, target, view) {
            return changed;
        }
        match mouse.kind {
            MouseEventKind::ScrollUp => self.wheel(-3, view),
            MouseEventKind::ScrollDown => self.wheel(3, view),
            _ if left || right => self.click(target.cloned(), right, &mouse, view),
            _ => return false,
        }
        true
    }

    fn click(
        &mut self,
        target: Option<ui::ClickTarget>,
        right: bool,
        mouse: &crossterm::event::MouseEvent,
        view: Option<&DashboardView>,
    ) {
        use ui::ClickTarget;
        match target {
            Some(ClickTarget::AccountRow(row)) => {
                // The account that was drawn there: the rows may have moved
                // since.
                let Some(at) = self.drawn_accounts.get(row).and_then(|id| {
                    let view = view?;
                    let order = view.display_order(self.account_sort, self.order_at);
                    let accounts = &view.snapshot.accounts;
                    order.iter().position(|&i| accounts[i].id.0 == *id)
                }) else {
                    return;
                };
                let again =
                    self.screen == Screen::Accounts && self.screens.accounts.cursor.at == at;
                self.pick(at, view);
                if right || again {
                    self.open_menu(at, Some((mouse.column, mouse.row)));
                } else if self.screen == Screen::Home {
                    self.open(Screen::Accounts, view);
                }
            }
            _ if right => {}
            Some(ClickTarget::Go(screen)) => self.open(screen, view),
            Some(ClickTarget::Latest(number)) => {
                self.screens.requests.select(&self.screens.feed, number);
                self.open(Screen::Requests, view);
            }
            Some(ClickTarget::FilterLine) if self.mode == Mode::Normal => self.edit_filter(),
            Some(ClickTarget::Wrong) if self.mode == Mode::Normal => self.mode = Mode::Wrong,
            Some(ClickTarget::ListRow(at)) => self.click_row(at, view),
            Some(ClickTarget::UsageBy(by)) => {
                self.screens.usage.set_by(by);
                if by == By::Key {
                    self.request_keys_usage();
                }
            }
            Some(ClickTarget::Bucket(id)) => {
                let picked = &mut self.screens.usage.picked;
                *picked = (*picked != Some(id)).then_some(id);
            }
            Some(ClickTarget::LogKind(i)) => self.screens.logs.toggle_kind(i),
            _ => {}
        }
    }

    /// Select row `at` of the open list; a click on the selected one opens
    /// it, as Enter does.
    fn click_row(&mut self, at: usize, view: Option<&DashboardView>) {
        let screens = &mut self.screens;
        let cursor = match self.screen {
            Screen::Requests => screens.requests.list(),
            Screen::Usage => &mut screens.usage.cursor,
            Screen::Speed => &mut screens.speed.cursor,
            Screen::Logs => &mut screens.logs.cursor,
            Screen::Settings => &mut screens.settings.cursor,
            Screen::Home | Screen::Accounts => return,
        };
        let again = cursor.at == at;
        cursor.at = at;
        screens.requests.moved();
        screens.logs.moved();
        if again {
            match self.screen {
                Screen::Requests => self.on_key_requests(KeyCode::Enter),
                Screen::Settings => self.on_key_settings(KeyCode::Enter, view),
                _ => {}
            }
        }
    }

    fn wheel(&mut self, by: isize, view: Option<&DashboardView>) {
        if let Some(bar) = self.table_scroll {
            let top = bar.pos.top.saturating_add_signed(by).min(bar.pos.max);
            self.scroll_list_to(bar.pos, top, view);
        }
        if self.screen == Screen::Requests && by > 0 && self.screens.requests.wants_more() {
            self.read_back();
        }
    }

    /// A mouse event on the open list's scrollbar: `Some(changed)` when it
    /// took the event, `None` lets it through.
    fn table_scrollbar_mouse(
        &mut self,
        mouse: &crossterm::event::MouseEvent,
        target: Option<&ui::ClickTarget>,
        view: Option<&DashboardView>,
    ) -> Option<bool> {
        let (bar, top) = match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                let bar = self
                    .table_scroll
                    .filter(|_| matches!(target, Some(ui::ClickTarget::TableScrollbar)));
                let Some(bar) = bar else {
                    self.table_drag.release();
                    return None;
                };
                let top = self
                    .table_drag
                    .press(bar.pos, bar.track, mouse.column, mouse.row)?;
                (bar, top)
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                let bar = self.table_scroll?;
                (bar, self.table_drag.drag(bar.pos, bar.track, mouse.row)?)
            }
            MouseEventKind::Up(MouseButton::Left) if self.table_drag.is_dragging() => {
                self.table_drag.release();
                return Some(false);
            }
            _ => return None,
        };
        self.scroll_list_to(bar.pos, top, view);
        Some(top != bar.pos.top)
    }

    /// Show the open list from its row `top` (as its scrollbar counts).
    fn scroll_list_to(&mut self, pos: ScrollPos, top: usize, view: Option<&DashboardView>) {
        if top == pos.top {
            return;
        }
        // Two lists have headings between their rows, which the bar counts
        // and the selection does not: there the selection goes to the same
        // share of the way, and the list follows it.
        let share = |len: usize| {
            let last = len.saturating_sub(1);
            (top * last).div_ceil(pos.max.max(1)).min(last)
        };
        match self.screen {
            Screen::Home => {}
            Screen::Accounts => {
                let len = view.map_or(0, |v| v.snapshot.accounts.len());
                self.pick(share(len), view);
            }
            Screen::Settings => {
                let settings = &mut self.screens.settings;
                settings.cursor.at = share(settings.len());
            }
            Screen::Requests => {
                let requests = &mut self.screens.requests;
                let len = requests.len();
                requests.list().scroll_to(top, len);
                requests.moved();
            }
            Screen::Usage if self.screens.usage.by == By::Key => self.keys.scroll = top,
            Screen::Usage => self.screens.usage.cursor.scroll_to(top, pos.total()),
            Screen::Speed => self.screens.speed.cursor.scroll_to(top, pos.total()),
            Screen::Logs => {
                let logs = &mut self.screens.logs;
                let len = logs.len();
                logs.cursor.scroll_to(top, len);
                logs.moved();
            }
        }
    }

    /// The raw viewer's mouse: its tabs, buttons and scrollbar.
    fn on_mouse_raw(
        &mut self,
        mouse: &crossterm::event::MouseEvent,
        target: Option<&ui::ClickTarget>,
    ) {
        use ui::ClickTarget;
        if let (MouseEventKind::Down(MouseButton::Left), Some(&ClickTarget::RawButton(button))) =
            (mouse.kind, target)
        {
            return self.raw_modal_action(button);
        }
        let Some(modal) = self.raw_modal.as_mut() else {
            return;
        };
        let bar = self.raw_chrome.bar;
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => match (target, bar) {
                (Some(&ClickTarget::RawTab(tab)), _) => {
                    modal.tab = tab;
                    modal.scroll = 0;
                }
                (Some(ClickTarget::RawScrollbar), Some(bar)) => {
                    let top = self
                        .raw_drag
                        .press(bar.pos, bar.track, mouse.column, mouse.row);
                    modal.scroll = top.unwrap_or(modal.scroll);
                }
                _ => self.raw_drag.release(),
            },
            MouseEventKind::Drag(MouseButton::Left) => {
                let top = bar.and_then(|b| self.raw_drag.drag(b.pos, b.track, mouse.row));
                modal.scroll = top.unwrap_or(modal.scroll);
            }
            MouseEventKind::Up(MouseButton::Left) => self.raw_drag.release(),
            MouseEventKind::ScrollUp => modal.scroll = modal.scroll.saturating_sub(3),
            MouseEventKind::ScrollDown => modal.scroll = modal.scroll.saturating_add(3),
            _ => {}
        }
    }

    /// Open the selected request and its answer in full: the title and what
    /// is known about it at once, the recording when it has been found.
    fn open_raw_modal(&mut self) {
        let Some(item) = self.screens.requests.selected(&self.screens.feed) else {
            return;
        };
        let entry = item.entry.clone();
        let activity::CompletedBody::Request {
            id, method, path, ..
        } = &entry.body
        else {
            return;
        };
        let (id, method, path) = (*id, method.clone(), path.clone());
        // A new generation: whatever still arrives for the last one is stale.
        self.raw_generation = self.raw_generation.wrapping_add(1);
        let generation = self.raw_generation;
        let offset = format::local_offset_secs(entry.at);
        let state = if id == 0 {
            RawModalState::Failed("This request was recorded before llmux numbered them".into())
        } else {
            // The curl line needs the address: this process's own port, or
            // the daemon's.
            let base_url = match &self.backend {
                Backend::Local(state) => {
                    // The port it listens on, which is not `proxy.port` when
                    // that is 0.
                    let port = state.bound_port.load(std::sync::atomic::Ordering::Relaxed);
                    format!("http://localhost:{port}")
                }
                Backend::Remote(remote) => remote.base_url.clone(),
            };
            let mask = self
                .view(SystemTime::now())
                .is_none_or(|v| v.email_anonymous);
            let at_ms = entry
                .at
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as u64);
            self.pending_raw = Some(RawFetchReq {
                generation,
                id,
                at_ms,
                general: ui::RawGeneral {
                    lines: ui::raw_general_lines(&entry, mask),
                    method,
                    path,
                    base_url,
                },
            });
            RawModalState::Loading
        };
        self.raw_modal = Some(RawModal {
            id,
            generation,
            title: format!(
                " Request {id}, {} {} ",
                format::month_day(entry.at, offset),
                format::clock_hms(entry.at, offset)
            ),
            tab: 0,
            scroll: 0,
            view: ui::RawBodyView::default(),
            spin: 0,
            since: self.clock_at(Instant::now()),
            flash: None,
            state,
        });
        self.raw_drag.release();
    }

    /// Key handling while the account detail modal is open (.prd/19 rule 6) —
    /// the same key set as [`Self::on_key_input_modal`]: Esc/q/Enter close,
    /// the arrows/PgUp/PgDn/Home/End scroll, everything else is swallowed so
    /// no key reaches the table beneath.
    fn on_key_account_modal(&mut self, code: KeyCode) {
        if let Some(modal) = self.account_modal.as_mut() {
            if modal_key(&mut modal.state, code) {
                self.account_modal = None;
            }
        }
    }

    /// Key handling while the raw viewer is open (UI-7/UI-8): Esc/q/Enter
    /// close, ←/→/Tab/h/l walk the payload tabs (the scroll resets — tabs
    /// have independent sizes), arrows/PgUp/PgDn/Home/End scroll (a page is
    /// the view's height, from the last frame), and c/C/a/s/S fire the
    /// copy/curl/copy-all/save/save-all actions (same as the top-right
    /// buttons). Long lines wrap at the width, so nothing pans sideways.
    /// Everything else is swallowed so nothing leaks beneath the modal.
    fn on_key_raw_modal(&mut self, code: KeyCode) {
        let Some(modal) = self.raw_modal.as_mut() else {
            return;
        };
        let tab_count = match &modal.state {
            RawModalState::Ready(content) => content.tabs.len().max(1),
            _ => 1,
        };
        let page = match self.raw_chrome.page {
            0 => usize::from(MODAL_PAGE),
            page => page,
        };
        match code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Enter => self.raw_modal = None,
            KeyCode::Right | KeyCode::Tab | KeyCode::Char('l') => {
                modal.tab = (modal.tab + 1) % tab_count;
                modal.scroll = 0;
            }
            KeyCode::Left | KeyCode::Char('h') => {
                modal.tab = (modal.tab + tab_count - 1) % tab_count;
                modal.scroll = 0;
            }
            KeyCode::Up | KeyCode::Char('k') => modal.scroll = modal.scroll.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => modal.scroll = modal.scroll.saturating_add(1),
            KeyCode::PageUp => modal.scroll = modal.scroll.saturating_sub(page),
            KeyCode::PageDown => modal.scroll = modal.scroll.saturating_add(page),
            KeyCode::Home => modal.scroll = 0,
            KeyCode::End => modal.scroll = usize::MAX,
            KeyCode::Char('c') => self.raw_modal_action(ui::RawButton::Copy),
            KeyCode::Char('C') => self.raw_modal_action(ui::RawButton::CopyCurl),
            KeyCode::Char('a') => self.raw_modal_action(ui::RawButton::CopyAll),
            KeyCode::Char('s') => self.raw_modal_action(ui::RawButton::Save),
            KeyCode::Char('S') => self.raw_modal_action(ui::RawButton::SaveAll),
            _ => {}
        }
    }

    /// Queue one raw-viewer action button (UI-8) against the ACTIVE tab's
    /// prebuilt payloads: the export itself (clipboard subprocess / file
    /// write) runs on the blocking pool so a wedged clipboard tool or a slow
    /// Downloads mount can never freeze the TUI event loop (the payload can be
    /// tens of MiB). A not-yet-loaded modal flashes immediately; the real
    /// outcome flashes when the background task reports back, gated on the
    /// modal generation so a stale result never lands on a reopened modal.
    fn raw_modal_action(&mut self, btn: ui::RawButton) {
        let Some(modal) = self.raw_modal.as_mut() else {
            return;
        };
        let generation = modal.generation;
        let id = modal.id;
        let RawModalState::Ready(content) = &modal.state else {
            modal.flash = Some((StatusMsg::warn("raw record not loaded yet"), Instant::now()));
            return;
        };
        let Some(tab) = content
            .tabs
            .get(modal.tab.min(content.tabs.len().saturating_sub(1)))
        else {
            return;
        };
        let ext = |text: &str| {
            if text.trim_start().starts_with(['{', '[']) {
                "json"
            } else {
                "txt"
            }
        };
        // Move the (possibly large) payload string into the queued request —
        // built once here, consumed by the blocking task. No work on the UI
        // thread beyond this clone.
        let (payload, is_save, ext, label) = match btn {
            ui::RawButton::Copy => (tab.body_text.clone(), false, "", String::new()),
            ui::RawButton::CopyCurl => (tab.curl.clone(), false, "", String::new()),
            ui::RawButton::CopyAll => (content.all_text.clone(), false, "", String::new()),
            ui::RawButton::Save => (
                tab.body_text.clone(),
                true,
                ext(&tab.body_text),
                tab.label.to_lowercase().replace(' ', "-"),
            ),
            ui::RawButton::SaveAll => (content.record_json.clone(), true, "json", String::new()),
        };
        if self.pending_clip.len() >= CLIP_QUEUE_MAX {
            // Bounded: a wedged/slow exporter with a spamming user must not
            // grow the queue without limit. Reject the newest with feedback.
            modal.flash = Some((
                StatusMsg::warn("export busy — try again in a moment"),
                Instant::now(),
            ));
            return;
        }
        modal.flash = Some((StatusMsg::ok("working…"), Instant::now()));
        self.pending_clip.push_back(ClipReq {
            origin: ClipOrigin::Raw,
            generation,
            button: btn,
            id,
            payload,
            label,
            is_save,
            ext,
        });
    }

    /// Drain the queued export (event-loop side of [`Self::raw_modal_action`]).
    /// Single-flight: hand the event loop the next export ONLY when none is
    /// running, marking the slot busy. Cleared by [`Self::clip_finished`] when
    /// the result arrives, so exports run one at a time, in FIFO press order.
    fn next_clip_if_idle(&mut self) -> Option<ClipReq> {
        if self.clip_inflight {
            return None;
        }
        let req = self.pending_clip.pop_front()?;
        self.clip_inflight = true;
        Some(req)
    }

    /// Mark the in-flight export done (its result arrived), freeing the next.
    fn clip_finished(&mut self) {
        self.clip_inflight = false;
    }

    /// Resolve a delivered export outcome onto the open modal's flash line,
    /// gated on the open-generation so a stale result never lands on a
    /// reopened modal.
    fn apply_clip_result(&mut self, result: ClipResult) {
        if result.origin == ClipOrigin::Line {
            self.set_status(result.message);
            return;
        }
        if let Some(modal) = self.raw_modal.as_mut() {
            if modal.generation == result.generation {
                modal.flash = Some((result.message, Instant::now()));
            }
        }
    }

    /// Run one queued export on the blocking pool and deliver the flash
    /// message on the clip channel. Never touches the UI thread; the payload
    /// was already built at queue time.
    fn spawn_clip(&mut self, req: ClipReq) {
        let Some(tx) = self.clip_tx.clone() else {
            return;
        };
        let ClipReq {
            origin,
            generation,
            button,
            id,
            payload,
            label,
            is_save,
            ext,
        } = req;
        tokio::task::spawn_blocking(move || {
            let message = if is_save {
                let stem = if label.is_empty() {
                    format!("llmux-raw-{id}")
                } else {
                    format!("llmux-raw-{id}-{label}")
                };
                match clip::save(&stem, ext, &payload) {
                    Ok(path) => StatusMsg::ok(match button {
                        ui::RawButton::SaveAll => format!("saved record → {path}"),
                        _ => format!("saved → {path}"),
                    }),
                    Err(err) => StatusMsg::fail(err),
                }
            } else if origin == ClipOrigin::Line {
                match clip::copy(&payload) {
                    Ok(_) => StatusMsg::ok("Copied the line"),
                    Err(err) => StatusMsg::fail(format!("Not copied: {err}")),
                }
            } else {
                let n = payload.len();
                match clip::copy(&payload) {
                    Ok(dest) => StatusMsg::ok(match button {
                        ui::RawButton::CopyCurl => format!("copied curl ({n} bytes) → {dest}"),
                        ui::RawButton::CopyAll => format!("copied all {n} bytes → {dest}"),
                        _ => format!("copied {n} bytes → {dest}"),
                    }),
                    Err(err) => StatusMsg::fail(err),
                }
            };
            let _ = tx.blocking_send(ClipResult {
                origin,
                generation,
                message,
            });
        });
    }

    /// Drain the queued raw fetch (event-loop side of [`Self::open_raw_modal`]).
    fn take_pending_raw(&mut self) -> Option<RawFetchReq> {
        self.pending_raw.take()
    }

    /// Resolve a delivered raw load into the open modal. Ignored when the modal
    /// was closed or re-targeted while the fetch ran (stale delivery).
    fn apply_raw_load(&mut self, load: RawLoad) {
        if let Some(modal) = self.raw_modal.as_mut() {
            // Gate on the open-generation, not the key: the key omits the
            // activity id, so a close→reopen of the same row (or two same-ms
            // requests) could otherwise let a stale fetch's late result — even
            // a stale 404 — clobber the reopened modal.
            if modal.generation == load.generation && matches!(modal.state, RawModalState::Loading)
            {
                modal.state = match load.result {
                    Ok(content) => RawModalState::Ready(content),
                    Err(msg) => RawModalState::Failed(msg),
                };
            }
        }
    }

    /// Spawn the background raw-record fetch for `req` and deliver the result
    /// Run one queued keys-usage query and deliver the answer on the keys
    /// channel (keys-history K-5). NEITHER path runs on the event loop: local
    /// goes to the blocking pool (SQLite), attach spawns an HTTP GET. The
    /// document is named + priced where the data lives, so both backends
    /// render byte-identical rows.
    fn spawn_keys_query(&mut self, req: KeysQuery) {
        let Some(tx) = self.keys_tx.clone() else {
            return; // unit tests drive the panel state directly
        };
        let KeysQuery {
            generation,
            window,
            models,
        } = req;
        let now_ms = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
            .unwrap_or(0);
        match &self.backend {
            Backend::Local(state) => {
                let query = crate::key_usage::UsageQuery::new(window, now_ms).with_models(models);
                let Some(store) = state.hub.usage_store() else {
                    // No durable store on this daemon — say so; do NOT fall
                    // back to the in-memory lifetime aggregates.
                    let tx = tx.clone();
                    tokio::spawn(async move {
                        let _ = tx
                            .send(KeysLoad {
                                generation,
                                result: Err(
                                    "durable keys usage is unavailable (no config path or the \
                                     store failed to open)"
                                        .to_string(),
                                ),
                            })
                            .await;
                    });
                    return;
                };
                let keys = crate::dashboard::key_row_docs(state);
                let overrides = state.config.pricing.clone();
                tokio::task::spawn_blocking(move || {
                    let result = store
                        .query(&query)
                        .map(|report| {
                            crate::key_usage::usage_doc(
                                report,
                                &keys,
                                &overrides,
                                store.health(),
                                now_ms,
                            )
                        })
                        .map_err(|err| err.to_string());
                    let _ = tx.blocking_send(KeysLoad { generation, result });
                });
            }
            Backend::Remote(remote) => {
                let client = remote.client.clone();
                let api_key = remote.api_key.clone();
                let url = format!(
                    "{}/llmux/keys/usage?window={}&models={}",
                    remote.base_url,
                    window.as_str(),
                    models
                        .iter()
                        .map(|m| encode_query_value(m))
                        .collect::<Vec<_>>()
                        .join(",")
                );
                tokio::spawn(async move {
                    let mut request = client.get(&url);
                    if let Some(key) = &api_key {
                        request = request.header("x-api-key", key);
                    }
                    let result = match request.send().await {
                        Ok(response) if response.status().is_success() => response
                            .json::<crate::key_usage::KeysUsageDoc>()
                            .await
                            .map_err(|err| format!("keys usage decode failed: {err}")),
                        Ok(response) => {
                            let status = response.status();
                            let body = response.text().await.unwrap_or_default();
                            let detail = serde_json::from_str::<serde_json::Value>(&body)
                                .ok()
                                .and_then(|v| v["error"]["message"].as_str().map(str::to_string))
                                .unwrap_or_else(|| status.to_string());
                            Err(format!("keys usage failed: {detail}"))
                        }
                        Err(err) => Err(format!("keys usage failed: {err}")),
                    };
                    let _ = tx.send(KeysLoad { generation, result }).await;
                });
            }
        }
    }

    /// on the raw channel (never blocks the event loop — the local path is a
    /// backwards file scan on the blocking pool, the attach path an HTTP GET to
    /// `GET /llmux/raw-io`). Content lines are built in the task too: a Ready
    /// body can be megabytes.
    fn spawn_raw_fetch(&mut self, req: RawFetchReq) {
        let Some(tx) = self.raw_tx.clone() else {
            return;
        };
        let RawFetchReq {
            generation,
            id,
            general,
            at_ms,
        } = req;
        enum Source {
            Local(Option<std::path::PathBuf>),
            Remote {
                client: reqwest::Client,
                url: String,
                api_key: Option<String>,
            },
        }
        let source = match &self.backend {
            Backend::Local(state) => Source::Local(
                state
                    .config
                    .raw_io
                    .enabled
                    .then(|| state.raw_io_path.clone())
                    .flatten(),
            ),
            Backend::Remote(remote) => Source::Remote {
                client: remote.client.clone(),
                url: format!("{}/llmux/raw-io?id={id}&at_ms={at_ms}", remote.base_url),
                api_key: remote.api_key.clone(),
            },
        };
        tokio::spawn(async move {
            let not_found = || {
                "Nothing was recorded for this request: it failed before the provider answered, \
                 or recording was off."
                    .to_string()
            };
            let record = match source {
                Source::Local(path) => tokio::task::spawn_blocking(move || {
                    crate::proxy::raw_io::find_record(path.as_deref(), id, at_ms)
                })
                .await
                .map_err(|err| format!("raw lookup task failed: {err}"))
                .and_then(|found| found.ok_or_else(not_found)),
                Source::Remote {
                    client,
                    url,
                    api_key,
                } => {
                    let mut request = client.get(&url);
                    if let Some(k) = &api_key {
                        request = request.header("x-api-key", k);
                    }
                    match request.send().await {
                        Ok(response) if response.status().is_success() => response
                            .json::<crate::proxy::raw_io::RawIoRecord>()
                            .await
                            .map_err(|err| format!("raw-io response parse failed: {err}")),
                        Ok(response) if response.status() == reqwest::StatusCode::NOT_FOUND => {
                            Err(not_found())
                        }
                        Ok(response) => Err(format!("raw-io fetch failed: {}", response.status())),
                        Err(err) => Err(format!("raw-io fetch failed: {err}")),
                    }
                }
            };
            let result = tokio::task::spawn_blocking(move || {
                record.map(|record| {
                    std::sync::Arc::new(ui::raw_content_from_record(general, &record))
                })
            })
            .await
            .unwrap_or_else(|err| Err(format!("raw render task failed: {err}")));
            let _ = tx.send(RawLoad { generation, result }).await;
        });
    }

    fn on_key_context_menu(
        &mut self,
        code: KeyCode,
        idx: usize,
        item: usize,
        view: Option<&DashboardView>,
    ) {
        use twolab_tui::menu::{Menu, MenuAction, MenuState};
        let menu = Menu::new(ui::account_menu_items(self.account_at(idx, view)));
        let mut state = MenuState {
            selected: item,
            ..MenuState::default()
        };
        match key_input(code).map(|key| state.on_key(&menu, key)) {
            Some(MenuAction::Moved | MenuAction::Ignored) => {
                self.mode = Mode::ContextMenu {
                    idx,
                    item: state.selected,
                };
            }
            Some(MenuAction::Run(entry)) => self.run_menu_item(idx, entry, view),
            Some(MenuAction::Close) | None => self.close_menu(),
        }
    }

    fn close_menu(&mut self) {
        self.mode = Mode::Normal;
        self.menu_anchor = None;
    }

    /// Run one entry of the account's menu ([`ui::account_menu_items`]): the
    /// same as its key.
    fn run_menu_item(&mut self, idx: usize, item: usize, view: Option<&DashboardView>) {
        self.close_menu();
        match item {
            0 => self.try_manual_switch(idx, view),
            1 => self.toggle_pause_selected(idx, view),
            2 => self.open_limits_editor(idx, view),
            3 => self.open_pool_picker(idx, view),
            4 => self.refresh_selected(idx, view),
            5 => self.open_reset_confirm(idx, view),
            6 => self.open_account_modal(idx, view),
            // Its question comes first: nothing is deleted from the menu.
            7 => self.mode = Mode::ConfirmRemove { idx },
            _ => {}
        }
    }

    /// Queue a keys-usage query for the event loop. Bumps the generation so a
    /// slower earlier answer can never overwrite a newer one.
    ///
    /// If the question CHANGED (window or model filter), the previous answer is
    /// dropped right here: the title renders the new question immediately, so
    /// keeping the old rows would label totals with a question they never
    /// answered. A refresh of the SAME question keeps its rows (the label still
    /// describes exactly what is drawn).
    fn request_keys_usage(&mut self) {
        let models: Vec<String> = self.keys.models.iter().cloned().collect();
        let answers_this_question = self
            .keys
            .doc
            .as_ref()
            .is_some_and(|doc| doc.window == self.keys.window.as_str() && doc.models == models);
        if !answers_this_question {
            self.keys.doc = None;
        }
        self.keys.generation += 1;
        if !self.keys.loading {
            self.keys.loading_since = self.clock_at(Instant::now());
        }
        self.keys.loading = true;
        self.keys.error = None;
        self.keys_asked = Some(Instant::now());
        self.pending_keys = Some(KeysQuery {
            generation: self.keys.generation,
            window: self.keys.window,
            models,
        });
    }

    /// Ask again while the table is on screen: its numbers come from a
    /// query, not with the view.
    fn poll_keys(&mut self) {
        const EVERY: Duration = Duration::from_secs(30);
        let shown = self.screen == Screen::Usage && self.screens.usage.by == By::Key;
        let due = self.keys_asked.is_none_or(|at| at.elapsed() >= EVERY);
        if shown && due && !self.keys.loading {
            self.request_keys_usage();
        }
    }

    fn take_pending_keys(&mut self) -> Option<KeysQuery> {
        self.pending_keys.take()
    }

    /// Apply one delivered answer. Stale generations are dropped.
    fn apply_keys_load(&mut self, load: KeysLoad) {
        if load.generation != self.keys.generation {
            return;
        }
        self.keys.loading = false;
        match load.result {
            Ok(doc) => {
                self.keys.available = doc.available_models.clone();
                self.keys.doc = Some(std::sync::Arc::new(doc));
                self.keys.error = None;
                // An open picker offers what this answer observed: opened
                // during the first load it used to say "no models observed"
                // over a panel full of models.
                if let Some(working) = self.keys.picker.as_ref().map(KeysPicker::selected) {
                    let options = self.keys_picker_options(&working);
                    if let Some(picker) = self.keys.picker.as_mut() {
                        picker.rebuild(options, &working);
                    }
                }
            }
            // The previous answer is DROPPED on failure: showing older rows
            // under the new filter label is exactly the lie this panel must
            // not tell.
            Err(err) => {
                self.keys.doc = None;
                self.keys.error = Some(err);
            }
        }
    }

    /// Open the `f` model picker over the models the current answer observed,
    /// unioned with the current selection.
    fn open_keys_picker(&mut self) {
        let options = self.keys_picker_options(&self.keys.models);
        self.keys.picker = Some(KeysPicker::new(options, &self.keys.models));
    }

    /// What the picker offers: the models the last answer observed, unioned
    /// with the applied filter and the `working` selection.
    fn keys_picker_options(&self, working: &std::collections::BTreeSet<String>) -> Vec<String> {
        let mut options: Vec<String> = self.keys.available.clone();
        options.extend(self.keys.models.iter().cloned());
        options.extend(working.iter().cloned());
        options.sort();
        options.dedup();
        options
    }

    /// The client-key table: `w` how far back, `f` which models, `r` asks
    /// again, and the keys that move.
    fn on_key_keys(&mut self, code: KeyCode, view: Option<&DashboardView>) {
        let rows = view.map_or(0, |v| screens::keys::rows(v, &self.keys).len());
        let page = self
            .table_scroll
            .map_or(10, |bar| bar.pos.viewport.max(2) - 1);
        let max = self
            .table_scroll
            .map_or(0, |bar| rows.saturating_sub(bar.pos.viewport));
        let scroll = self.keys.scroll;
        self.keys.scroll = match code {
            KeyCode::Up | KeyCode::Char('k') => scroll.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => scroll + 1,
            KeyCode::PageUp => scroll.saturating_sub(page),
            KeyCode::PageDown => scroll + page,
            KeyCode::Home => 0,
            KeyCode::End => max,
            KeyCode::Char('w') => {
                self.keys.window = self.keys.window.next();
                self.keys.scroll = 0;
                return self.request_keys_usage();
            }
            KeyCode::Char('f') => return self.open_keys_picker(),
            _ => return,
        }
        .min(max);
    }

    /// Key handling inside the `f` picker ([`KeysPicker`]): arrows and
    /// `j`/`k` move, Space toggles, `a` checks every offered model, `c`
    /// clears, `/` starts the filter, Enter applies (and re-queries),
    /// `Esc`/`f` cancel without touching the active filter, `q` quits. While
    /// the filter is open printable keys type into it, Backspace on an empty
    /// filter or Esc closes it (the picker stays), and Space/Enter/arrows
    /// keep working.
    fn on_key_keys_picker(&mut self, code: KeyCode) {
        use twolab_tui::multi_select::Outcome;
        let Some(picker) = self.keys.picker.as_mut() else {
            return;
        };
        let code = if picker.filtering {
            match code {
                KeyCode::Esc => {
                    picker.list.set_search_query("");
                    picker.filtering = false;
                    return;
                }
                KeyCode::Backspace if picker.list.search_query().is_empty() => {
                    picker.filtering = false;
                    return;
                }
                code => code,
            }
        } else {
            match code {
                KeyCode::Char('q') => {
                    self.should_quit = true;
                    return;
                }
                KeyCode::Esc | KeyCode::Char('f') => {
                    self.keys.picker = None;
                    return;
                }
                KeyCode::Char('a') => return picker.set_all(true),
                KeyCode::Char('c') => return picker.set_all(false),
                KeyCode::Char('/') => {
                    picker.filtering = true;
                    return;
                }
                KeyCode::Char('k') => KeyCode::Up,
                KeyCode::Char('j') => KeyCode::Down,
                // Letters do not type until `/` opens the filter.
                KeyCode::Char(c) if c != ' ' => return,
                KeyCode::Backspace => return,
                code => code,
            }
        };
        let Some(key) = key_input(code) else {
            return;
        };
        match picker.list.key(key) {
            Outcome::Applied(models) => {
                self.keys.models = models.into_iter().collect();
                self.keys.picker = None;
                self.keys.scroll = 0;
                self.request_keys_usage();
            }
            Outcome::Cancelled => self.keys.picker = None,
            Outcome::Changed | Outcome::Ignored => {}
        }
    }

    fn toggle_reset_display(&mut self) {
        self.reset_absolute = !self.reset_absolute;
    }

    /// Order the accounts of a provider by name, or as the scheduler would
    /// use them. The selection stays on its account.
    fn toggle_account_sort(&mut self) {
        self.account_sort = self.account_sort.toggle();
    }

    /// Flip the quota-gauge fill direction between used% and remaining%
    /// (session-local override of config `quota_display`; the config default
    /// applies until the first press). Color bands stay keyed on USED
    /// utilization either way — this only flips what the fill length means.
    fn toggle_quota_display(&mut self, view: Option<&DashboardView>) {
        use crate::config::QuotaDisplay;
        let current = self
            .quota_display_override
            .unwrap_or_else(|| view.map_or(QuotaDisplay::default(), |v| v.quota_display));
        let next = match current {
            QuotaDisplay::Used => QuotaDisplay::Remaining,
            QuotaDisplay::Remaining => QuotaDisplay::Used,
        };
        self.quota_display_override = Some(next);
    }

    /// Ask before spending one of the account's reset credits.
    fn open_reset_confirm(&mut self, idx: usize, view: Option<&DashboardView>) {
        let Some(account) = self.account_at(idx, view) else {
            return;
        };
        if view::has_usage_controls(account.credential_kind) {
            self.mode = Mode::ConfirmReset { idx };
        } else {
            self.set_status(StatusMsg::warn(
                "Only Codex and Claude subscriptions have reset credits",
            ));
        }
    }

    /// The redemption's question: `y` spends one reset, every other key
    /// closes it.
    ///
    /// Closing is not abandoning: a redemption whose outcome is unknown stays
    /// held, and asking again offers the same id instead of a new one.
    fn on_key_confirm_reset(&mut self, code: KeyCode, idx: usize, view: Option<&DashboardView>) {
        let Some(view) = view else {
            self.mode = Mode::Normal;
            return;
        };
        if says_yes(code) {
            self.mode = Mode::Normal;
            return self.submit_reset(idx, view);
        }
        self.mode = Mode::Normal;
        let held = self
            .account_at(idx, Some(view))
            .and_then(|a| held_redemption(self.held_redemptions(), view, &a.id.0));
        self.set_status(StatusMsg::warn(match held {
            Some(held) => format!(
                "Closed. It is still unknown whether {} spent a credit; R asks with the same request again",
                held.account
            ),
            None => "Nothing was spent".to_string(),
        }));
    }

    /// Every redemption this client holds, the latest first.
    fn held_redemptions(&self) -> impl Iterator<Item = &PendingRedemption> {
        self.pending_redemption
            .iter()
            .chain(self.older_redemptions.iter().rev())
    }

    /// Queue the redemption for the row under the cursor. The account must be
    /// a codex account; the idempotency key is minted HERE, once, and a held
    /// (unresolved) key for this account is REUSED rather than replaced.
    fn submit_reset(&mut self, idx: usize, view: &DashboardView) {
        let Some(target) = self.account_at(idx, Some(view)) else {
            return;
        };
        if !view::has_usage_controls(target.credential_kind) {
            return;
        }
        let account = target.id.0.clone();
        // Reuse an unresolved key for this account: the first attempt may
        // already have spent the credit, so only THAT id may be retried. The
        // daemon's own pending receipt is the second line of defense.
        let held = held_redemption(self.held_redemptions(), view, &account);
        let fresh = held.is_none();
        let (request_id, credit_id, pending_text) = match held {
            Some(pending) => (
                pending.request_id.clone(),
                pending.credit_id.clone(),
                format!("Asking again about the same reset of {account}…"),
            ),
            None => {
                let request_id = ulid::Ulid::new().to_string();
                let text = format!("Using one reset credit of {account}…");
                (request_id, None, text)
            }
        };
        // The hold is installed ONLY if the queue accepted the redemption, but
        // still before the send: a refused queue (another control operation in
        // flight) must leave any existing hold — and the absence of one —
        // exactly as it was, while an accepted one is held from this moment so
        // a lost outcome still has its retry key on the client.
        let accepted = self.queue_control(
            ControlOp::Reset {
                account: account.clone(),
                request_id: request_id.clone(),
                credit_id: credit_id.clone(),
                fresh,
            },
            pending_text,
        );
        if accepted {
            // Another account's unresolved hold steps back, it is not dropped:
            // its key is still the only one that may be retried there.
            self.older_redemptions.retain(|p| p.account != account);
            self.older_redemptions.extend(
                self.pending_redemption
                    .take()
                    .filter(|p| p.account != account),
            );
            self.pending_redemption = Some(PendingRedemption {
                account,
                request_id,
                credit_id,
            });
        }
    }

    fn take_pending_pause(&mut self) -> Option<(String, bool)> {
        match &mut self.backend {
            Backend::Remote(remote) => remote.pending_pause.take(),
            Backend::Local(_) => None,
        }
    }

    /// Perform the queued remote pause/resume (`POST /llmux/pause-account`).
    async fn perform_remote_pause(&mut self, account: String, paused: bool) {
        let Backend::Remote(remote) = &mut self.backend else {
            return;
        };
        let url = format!("{}/llmux/pause-account", remote.base_url);
        let mut request = remote
            .client
            .post(&url)
            .json(&serde_json::json!({ "account": account, "paused": paused }));
        if let Some(key) = &remote.api_key {
            request = request.header("x-api-key", key);
        }
        let verb = if paused { "paused" } else { "resumed" };
        let message = match request.send().await {
            Ok(response) if response.status().is_success() => {
                StatusMsg::ok(format!("{verb} {account}"))
            }
            Ok(response) => StatusMsg::fail(format!("pause change failed: {}", response.status())),
            Err(err) => StatusMsg::fail(format!("pause change failed: {err}")),
        };
        self.set_status(message);
    }

    fn take_pending_limits(&mut self) -> Option<(String, crate::config::AccountLimits)> {
        match &mut self.backend {
            Backend::Remote(remote) => remote.pending_limits.take(),
            Backend::Local(_) => None,
        }
    }

    /// Perform the queued remote limits change (`POST /llmux/account-limits`).
    async fn perform_remote_limits(
        &mut self,
        account: String,
        limits: crate::config::AccountLimits,
    ) {
        let Backend::Remote(remote) = &mut self.backend else {
            return;
        };
        let url = format!("{}/llmux/account-limits", remote.base_url);
        let mut request = remote.client.post(&url).json(&serde_json::json!({
            "account": account,
            "seven_day_max": limits.seven_day_max,
            "fable_weekly_max": limits.fable_weekly_max,
        }));
        if let Some(key) = &remote.api_key {
            request = request.header("x-api-key", key);
        }
        let message = match request.send().await {
            Ok(response) if response.status().is_success() => {
                StatusMsg::ok(format!("limits updated for {account}"))
            }
            Ok(response) => StatusMsg::fail(format!("limits change failed: {}", response.status())),
            Err(err) => StatusMsg::fail(format!("limits change failed: {err}")),
        };
        self.set_status(message);
    }

    /// Type the account's own limits: `week,fable` in percent; empty = the
    /// general ones.
    fn open_limits_editor(&mut self, idx: usize, view: Option<&DashboardView>) {
        let Some(account) = self.account_at(idx, view) else {
            return;
        };
        let percent = |v: Option<f64>| v.map(|v| format!("{:.0}", v * 100.0));
        let limits = account.limits;
        self.field = ComposerState::new().single_line();
        let now = match (
            percent(limits.seven_day_max),
            percent(limits.fable_weekly_max),
        ) {
            (week, Some(fable)) => format!("{},{fable}", week.unwrap_or_default()),
            (Some(week), None) => week,
            (None, None) => String::new(),
        };
        self.field.insert_str(&now);
        self.mode = Mode::EditLimits { idx };
    }

    fn on_key_edit_limits(&mut self, key: KeyEvent, idx: usize, view: Option<&DashboardView>) {
        match key.code {
            KeyCode::Esc => {
                self.close_field();
                self.mode = Mode::Normal;
            }
            KeyCode::Enter => match parse_limits_input(self.field.text()) {
                Ok(limits) => {
                    self.close_field();
                    self.mode = Mode::Normal;
                    self.apply_limits_selected(idx, view, limits);
                }
                // Keep editing: the text stays so it can be fixed.
                Err(err) => self.set_status(StatusMsg::fail(err)),
            },
            _ => {
                self.edit_field(key, limits_char);
            }
        }
    }

    /// Apply parsed limits to the highlighted row (local: in-process persist;
    /// attach: queue the POST).
    fn apply_limits_selected(
        &mut self,
        idx: usize,
        view: Option<&DashboardView>,
        limits: crate::config::AccountLimits,
    ) {
        let Some(view) = view else { return };
        let Some(target) = self.account_at(idx, Some(view)) else {
            return;
        };
        let name = target.id.0.clone();
        match &mut self.backend {
            Backend::Local(state) => match state.set_account_limits(&name, limits) {
                Ok(true) => self.set_status(StatusMsg::ok(format!("limits updated for {name}"))),
                Ok(false) => self.set_status(StatusMsg::fail(format!("account {name} not found"))),
                Err(err) => {
                    self.set_status(StatusMsg::fail(format!("limits change failed: {err}")))
                }
            },
            Backend::Remote(remote) => {
                remote.pending_limits = Some((name.clone(), limits));
                self.set_status(StatusMsg::ok(format!("updating limits for {name}…")));
            }
        }
    }

    /// Toggle the operator pause on the switcher's highlighted row (`p` in
    /// `Mode::Select`). Local mode applies + persists in-process; attach mode
    /// queues the POST for the event loop.
    fn toggle_pause_selected(&mut self, idx: usize, view: Option<&DashboardView>) {
        let Some(view) = view else { return };
        let Some(target) = self.account_at(idx, Some(view)) else {
            return;
        };
        let name = target.id.0.clone();
        let next = !target.paused;
        match &mut self.backend {
            Backend::Local(state) => {
                let verb = if next { "paused" } else { "resumed" };
                match state.set_account_paused(&name, next) {
                    Ok(true) => self.set_status(StatusMsg::ok(format!("{verb} {name}"))),
                    Ok(false) => {
                        self.set_status(StatusMsg::fail(format!("account {name} not found")))
                    }
                    Err(err) => {
                        self.set_status(StatusMsg::fail(format!("pause change failed: {err}")))
                    }
                }
            }
            Backend::Remote(remote) => {
                remote.pending_pause = Some((name.clone(), next));
                self.set_status(StatusMsg::ok(format!(
                    "{} {name}…",
                    if next { "pausing" } else { "resuming" }
                )));
            }
        }
    }

    /// Choose who the account is for, starting on what it is now.
    fn open_pool_picker(&mut self, idx: usize, view: Option<&DashboardView>) {
        let (Some(view), Some(account)) = (view, self.account_at(idx, view)) else {
            return;
        };
        let item = view
            .pool_choices(Some(account))
            .iter()
            .position(|choice| choice.current)
            .unwrap_or(0);
        self.mode = Mode::PoolPicker { idx, item };
    }

    /// Key handling for `Mode::PoolPicker`: the arrows, `j`/`k`, PgUp/PgDn
    /// and Home/End move (stopping at the ends); Enter assigns the
    /// highlighted pool; `u` assigns it until the account's next weekly
    /// reset; Esc closes with no change. Every other key is ignored — the
    /// picker stays, so a stray key can neither assign nor lose it.
    fn on_key_pool_picker(
        &mut self,
        code: KeyCode,
        idx: usize,
        item: usize,
        view: Option<&DashboardView>,
    ) {
        let account = self.account_at(idx, view);
        let len = view.map_or(0, |v| v.pool_choices(account).len());
        let last = len.saturating_sub(1);
        // The key list can shrink while the picker is open: keep the cursor
        // on a row that exists, so Enter never acts on nothing.
        let item = item.min(last);
        let page = ui::POOL_PICKER_ROWS.saturating_sub(1).max(1);
        let moved = match code {
            KeyCode::Up | KeyCode::Char('k') => Some(item.saturating_sub(1)),
            KeyCode::Down | KeyCode::Char('j') => Some((item + 1).min(last)),
            KeyCode::PageUp => Some(item.saturating_sub(page)),
            KeyCode::PageDown => Some((item + page).min(last)),
            KeyCode::Home => Some(0),
            KeyCode::End => Some(last),
            _ => None,
        };
        if let Some(item) = moved {
            self.mode = Mode::PoolPicker { idx, item };
            return;
        }
        match code {
            KeyCode::Enter => self.assign_pool_choice(idx, item, false, view),
            KeyCode::Char('u') => self.assign_pool_choice(idx, item, true, view),
            KeyCode::Esc => self.mode = Mode::Normal,
            _ => {}
        }
    }

    /// Assign the picker's highlighted pool to the pinned account. Local mode
    /// writes in-process (the same write `POST /llmux/pools/assign` runs) and
    /// closes the picker on success; attach mode queues the POST, and the
    /// event loop closes the picker once the daemon took it. A refusal shows
    /// the daemon's reason and keeps the picker open.
    fn assign_pool_choice(
        &mut self,
        idx: usize,
        item: usize,
        until_reset: bool,
        view: Option<&DashboardView>,
    ) {
        let Some(view) = view else { return };
        let Some(account) = self.account_at(idx, Some(view)) else {
            return;
        };
        let Some(choice) = view.pool_choices(Some(account)).into_iter().nth(item) else {
            return;
        };
        let assign = PoolAssign {
            account: account.id.0.clone(),
            pool: choice.pool,
            label: choice.label,
            until_reset,
        };
        match &mut self.backend {
            Backend::Local(state) => {
                use crate::proxy::pool_admin::{PoolAdminError, UntilRequest};
                let until = until_reset.then_some(UntilRequest::Reset);
                match state.assign_pool(&assign.account, &assign.pool, until) {
                    Ok(_) => {
                        self.mode = Mode::Normal;
                        self.set_status(StatusMsg::ok(assign.done_line()));
                    }
                    Err(PoolAdminError::Invalid(reason)) => {
                        self.set_status(StatusMsg::fail(format!("pool change refused — {reason}")))
                    }
                    Err(PoolAdminError::Config(crate::config::ConfigError::NoConfigDir)) => self
                        .set_status(StatusMsg::fail(
                            "pool change failed: config persistence disabled",
                        )),
                    Err(PoolAdminError::Config(err)) => self.set_status(StatusMsg::fail(format!(
                        "pool change failed: config write failed: {err}"
                    ))),
                }
            }
            Backend::Remote(remote) => {
                let pending = format!("moving {} to {}…", assign.account, assign.label);
                remote.pending_pool = Some(assign);
                self.set_status(StatusMsg::ok(pending));
            }
        }
    }

    fn take_pending_pool(&mut self) -> Option<PoolAssign> {
        match &mut self.backend {
            Backend::Remote(remote) => remote.pending_pool.take(),
            Backend::Local(_) => None,
        }
    }

    /// Perform the queued remote pool assignment (`POST
    /// /llmux/pools/assign`). Taken: the picker closes and the row's `pool`
    /// column follows on the next document. Refused (400): the daemon's
    /// `error.message` goes to the status line and the picker stays open for
    /// another choice; so does any other failure.
    async fn perform_remote_pool(&mut self, assign: PoolAssign) {
        let Backend::Remote(remote) = &mut self.backend else {
            return;
        };
        let url = format!("{}/llmux/pools/assign", remote.base_url);
        let mut request = remote.client.post(&url).json(&assign.body());
        if let Some(key) = &remote.api_key {
            request = request.header("x-api-key", key);
        }
        match request.send().await {
            Ok(response) if response.status().is_success() => {
                if matches!(self.mode, Mode::PoolPicker { .. }) {
                    self.mode = Mode::Normal;
                }
                self.set_status(StatusMsg::ok(assign.done_line()));
            }
            Ok(response) => {
                let status = response.status();
                let body = response.text().await.unwrap_or_default();
                let message = http_error_text(status, &body);
                let verb = if status.is_client_error() {
                    "refused —"
                } else {
                    "failed:"
                };
                self.set_status(StatusMsg::fail(format!("pool change {verb} {message}")));
            }
            Err(err) => self.set_status(StatusMsg::fail(format!("pool change failed: {err}"))),
        }
    }

    /// Queue an explicit usage refresh for the switcher's highlighted row.
    fn refresh_selected(&mut self, idx: usize, view: Option<&DashboardView>) {
        let Some(view) = view else { return };
        let Some(target) = self.account_at(idx, Some(view)) else {
            return;
        };
        let account = target.id.0.clone();
        let pending = format!("refreshing usage for {account}…");
        self.queue_control(
            ControlOp::Refresh {
                account: Some(account),
            },
            pending,
        );
    }

    /// Open the new-login provider picker, OR — on a headless client that
    /// cannot open a browser — refuse with the `llmux login` fallback instead
    /// of starting a flow that would hang on the callback. "Headless" is
    /// decided by [`Self::can_open_browser`].
    fn open_new_login(&mut self) {
        if can_open_browser() {
            self.mode = Mode::NewLogin { idx: 0 };
            self.set_status(StatusMsg::ok(
                "new login: 1-5 or ↑↓ + Enter picks the provider and opens the browser, Esc \
                 cancels",
            ));
        } else {
            self.mode = Mode::Normal;
            self.set_status(StatusMsg::warn(headless_login_hint(self.is_remote())));
        }
    }

    /// Key handling for `Mode::NewLogin` — the provider picker
    /// ([`ui::login_list`]). The arrows (and `j`/`k`, PgUp/PgDn, Home/End)
    /// move the cursor and stop at the ends; a digit `1`–`5` or Enter queues
    /// that login for the event loop (which suspends the TUI, runs the
    /// browser flow, then re-inits); any other key cancels.
    fn on_key_new_login(&mut self, code: KeyCode, idx: usize) {
        use twolab_tui::scroll::ListAction;
        use twolab_tui::select_list::Outcome;
        let len = LoginKind::ALL.len();
        let idx = idx.min(len - 1);
        let code = match code {
            KeyCode::Char('k') => KeyCode::Up,
            KeyCode::Char('j') => KeyCode::Down,
            code => code,
        };
        let mut list = ui::login_list(idx);
        let outcome = key_input(code).map(|key| {
            if ListAction::from_key(key).is_some() {
                // Movement never cancels, and never wraps past an end.
                let wrapped = match code {
                    KeyCode::Up => idx == 0,
                    KeyCode::Down => idx + 1 == len,
                    _ => false,
                };
                if !wrapped {
                    list.key(key);
                }
                Outcome::Changed
            } else {
                list.key(key)
            }
        });
        match outcome {
            Some(Outcome::Changed) => {
                self.mode = Mode::NewLogin {
                    idx: list.selected().unwrap_or(idx).min(len - 1),
                };
            }
            Some(Outcome::Accepted(i)) => {
                let kind = LoginKind::ALL[i.min(len - 1)];
                self.pending_login = Some(kind);
                self.mode = Mode::Normal;
                self.set_status(StatusMsg::ok(format!(
                    "opening browser for {}…",
                    kind.label()
                )));
            }
            // Any other key cancels.
            Some(Outcome::Cancelled | Outcome::Ignored) | None => {
                self.mode = Mode::Normal;
                self.set_status(StatusMsg::warn("new login cancelled"));
            }
        }
    }

    fn take_pending_login(&mut self) -> Option<LoginKind> {
        self.pending_login.take()
    }

    /// A text field is open.
    fn field_open(&self) -> bool {
        match self.mode {
            Mode::AddKey | Mode::EditLimits { .. } | Mode::Filter | Mode::Palette => true,
            Mode::Setting => matches!(
                self.screens.settings.edit,
                Some((_, screens::settings::Edit::Type { .. }))
            ),
            _ => false,
        }
    }

    /// An editing key for the open field (twolab-tui composer, one line):
    /// ←/→ and Home/End (Ctrl+A/E) move the caret, Ctrl+←/→ by word;
    /// typing and Backspace/Delete edit at the caret; Ctrl+U / Ctrl+K /
    /// Ctrl+W cut to the start, to the end, the word before, and Ctrl+Y puts
    /// the cut back. A typed character `accept` refuses is dropped.
    fn edit_field(&mut self, key: KeyEvent, accept: impl Fn(char) -> bool) -> ComposerEvent {
        let Some(input) = key_event_input(&key) else {
            return ComposerEvent::Ignored;
        };
        if input.typed().is_some_and(|c| !accept(c)) {
            return ComposerEvent::Ignored;
        }
        match self.field.key(input, self.field_width) {
            // Enter is answered by the prompt's own handler before this; a
            // field never submits by itself.
            ComposerEvent::Submitted(text) => {
                self.field.set_text(&text);
                ComposerEvent::Ignored
            }
            ev => ev,
        }
    }

    /// Empty the field (and its kill buffer: a cut piece of a key must not
    /// outlive the prompt).
    fn close_field(&mut self) {
        self.field = ComposerState::default();
    }

    /// The model picker's filter is what takes text now.
    fn keys_filter_typing(&self) -> bool {
        self.screen == Screen::Usage
            && self.mode == Mode::Normal
            && !self.copy_mode
            && self.raw_modal.is_none()
            && self.account_modal.is_none()
            && self.keys.picker.as_ref().is_some_and(|p| p.filtering)
    }

    /// Text pasted into the terminal (bracketed paste) goes into the open
    /// field, whole. Anywhere else it is not keys: a pasted `y` never
    /// confirms, a pasted `q` never quits.
    fn on_paste(&mut self, text: &str) -> bool {
        if self.copy_mode {
            return false;
        }
        if self.keys_filter_typing() {
            let typed: String = text.chars().filter(|c| !c.is_control()).collect();
            let Some(picker) = self.keys.picker.as_mut().filter(|_| !typed.is_empty()) else {
                return false;
            };
            let query = format!("{}{typed}", picker.list.search_query());
            picker.list.set_search_query(&query);
            return true;
        }
        if !self.field_open() {
            return false;
        }
        let kept: String = match self.mode {
            Mode::EditLimits { .. } => text.chars().filter(|&c| limits_char(c)).collect(),
            _ => text.to_string(),
        };
        let changed = self.field.insert_str(&kept);
        if self.mode == Mode::Filter {
            let query = self.field.text().to_string();
            self.apply_filter(&query);
        }
        changed
    }

    /// Move the open field's window as the last frame drew it (`width`
    /// cells), so the next frame scrolls it only as far as the caret needs —
    /// the composer keeps that window in its state.
    fn track_field(&mut self, width: Option<u16>) {
        let Some(width) = width.filter(|_| self.field_open()) else {
            return;
        };
        self.field_width = width;
        let _ = twolab_tui::composer::Composer::new().line(&mut self.field, width);
    }

    /// Key handling for `Mode::AddKey` — typing the new account's API key in
    /// a masked field: Enter submits, Esc cancels, every other key edits
    /// ([`Self::edit_field`]; control characters are never inserted). The
    /// field is never drawn raw — the footer shows one `∙` per character.
    fn on_key_add(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc => {
                self.close_field();
                self.mode = Mode::Normal;
                self.set_status(StatusMsg::warn("add account cancelled"));
            }
            KeyCode::Enter => self.submit_add(),
            _ => {
                self.edit_field(key, |c| !c.is_control());
            }
        }
    }

    /// Submit the typed API key: add the account in-process (local) or queue a
    /// `POST /llmux/add-account` (remote). `take_secret` — the one way out of
    /// the masked field — empties it and its kill buffer, so the secret does
    /// not linger in memory longer than necessary.
    fn submit_add(&mut self) {
        let api_key = self.field.take_secret().trim().to_string();
        self.close_field();
        self.mode = Mode::Normal;
        if api_key.is_empty() {
            self.set_status(StatusMsg::warn("add account cancelled: empty key"));
            return;
        }
        match &mut self.backend {
            Backend::Local(state) => match state.add_apikey_account(None, &api_key) {
                // Status echoes the assigned NAME only — never the key.
                Ok((name, outcome)) => self.set_status(StatusMsg::ok(add_account_status(
                    &name,
                    matches!(outcome, crate::config::Upsert::Added),
                ))),
                Err(err) => self.set_status(StatusMsg::fail(format!("add account failed: {err}"))),
            },
            Backend::Remote(remote) => {
                remote.pending_add = Some(api_key);
                self.set_status(StatusMsg::ok("adding account…"));
            }
        }
    }

    /// The delete's question: `y` removes, everything else leaves it.
    fn on_key_confirm_remove(&mut self, code: KeyCode, idx: usize, view: Option<&DashboardView>) {
        self.mode = Mode::Normal;
        if says_yes(code) {
            self.submit_remove(idx, view);
        } else {
            self.set_status(StatusMsg::warn("Nothing was removed"));
        }
    }

    /// Resolve the display row to an account name, then remove it in-process
    /// (local) or queue a `POST /llmux/remove-account` (remote).
    fn submit_remove(&mut self, idx: usize, view: Option<&DashboardView>) {
        let Some(view) = view else { return };
        let Some(target) = self.account_at(idx, Some(view)) else {
            return;
        };
        let name = target.id.0.clone();
        match &mut self.backend {
            Backend::Local(state) => match state.remove_account(&name) {
                Ok(true) => self.set_status(StatusMsg::ok(format!("removed account {name}"))),
                Ok(false) => self.set_status(StatusMsg::fail(format!("account {name} not found"))),
                Err(err) => self.set_status(StatusMsg::fail(format!("remove failed: {err}"))),
            },
            Backend::Remote(remote) => {
                remote.pending_remove = Some(name.clone());
                self.set_status(StatusMsg::ok(format!("removing {name}…")));
            }
        }
    }

    fn take_pending_add(&mut self) -> Option<String> {
        match &mut self.backend {
            Backend::Remote(remote) => remote.pending_add.take(),
            Backend::Local(_) => None,
        }
    }

    fn take_pending_remove(&mut self) -> Option<String> {
        match &mut self.backend {
            Backend::Remote(remote) => remote.pending_remove.take(),
            Backend::Local(_) => None,
        }
    }

    /// Perform the queued remote add (`POST /llmux/add-account`). The api key
    /// travels in the JSON body over the (loopback or api-key-gated) control
    /// channel; the response echoes only a masked form, so nothing here logs
    /// or displays the raw key.
    async fn perform_remote_add(&mut self, api_key: String) {
        let Backend::Remote(remote) = &mut self.backend else {
            return;
        };
        let url = format!("{}/llmux/add-account", remote.base_url);
        let mut request = remote
            .client
            .post(&url)
            .json(&serde_json::json!({ "api_key": api_key }));
        if let Some(key) = &remote.api_key {
            request = request.header("x-api-key", key);
        }
        let message = match request.send().await {
            Ok(response) if response.status().is_success() => {
                let body = response
                    .json::<serde_json::Value>()
                    .await
                    .unwrap_or(serde_json::Value::Null);
                let name = body["name"]
                    .as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| "account".into());
                StatusMsg::ok(add_account_status(&name, response_added(&body)))
            }
            Ok(response) => StatusMsg::fail(format!("add account failed: {}", response.status())),
            Err(err) => StatusMsg::fail(format!("add account failed: {err}")),
        };
        self.set_status(message);
    }

    /// Perform the queued remote removal (`POST /llmux/remove-account`).
    async fn perform_remote_remove(&mut self, name: String) {
        let Backend::Remote(remote) = &mut self.backend else {
            return;
        };
        let url = format!("{}/llmux/remove-account", remote.base_url);
        let mut request = remote
            .client
            .post(&url)
            .json(&serde_json::json!({ "name": name, "confirm": true }));
        if let Some(key) = &remote.api_key {
            request = request.header("x-api-key", key);
        }
        let message = match request.send().await {
            Ok(response) if response.status().is_success() => {
                StatusMsg::ok(format!("removed account {name}"))
            }
            Ok(response) => {
                let status = response.status();
                let body = response.text().await.unwrap_or_default();
                let detail = serde_json::from_str::<serde_json::Value>(&body)
                    .ok()
                    .and_then(|v| v["error"]["message"].as_str().map(str::to_string))
                    .unwrap_or_else(|| status.to_string());
                StatusMsg::fail(format!("remove {name} failed: {detail}"))
            }
            Err(err) => StatusMsg::fail(format!("remove {name} failed: {err}")),
        };
        self.set_status(message);
    }

    /// Run a new browser login in THIS client and inject the resulting account
    /// into the daemon (issue #4). The OAuth flow runs HERE — a localhost
    /// callback for Anthropic/Codex/OpenRouter/Gemini (51121 for Gemini), a
    /// printed device code for Grok (which has no callback) — and the minted
    /// credential is then injected: in-process when local, via
    /// `POST /llmux/inject-account` when attached.
    /// ONE code path: the only fork is where the credential lands.
    ///
    /// MUST run with the raw terminal SUSPENDED (the flow prints prompts and
    /// may read a pasted code from stdin) — the event loop handles
    /// suspend/resume around this call. No token is logged or rendered raw; the
    /// status line shows only the resulting account name.
    async fn perform_login(&mut self, kind: LoginKind) {
        let client = reqwest::Client::new();
        // Build the account by running the client-side login. The profile fetch
        // (Anthropic only) hits the public upstream with the user's own token.
        let account = match kind {
            LoginKind::Anthropic => {
                let upstream = match &self.backend {
                    Backend::Local(state) => state.config.upstream.clone(),
                    // The attached client has no copy of the daemon's config;
                    // the profile endpoint is the public Anthropic API.
                    Backend::Remote(_) => crate::config::DEFAULT_UPSTREAM.to_string(),
                };
                match crate::cli::login::oauth_login_to_account(&client, &upstream).await {
                    Ok(account) => account,
                    Err(err) => {
                        self.set_status(StatusMsg::fail(format!("login failed: {err}")));
                        return;
                    }
                }
            }
            LoginKind::Codex => {
                let token_url = match &self.backend {
                    Backend::Local(state) => state.config.codex.token_url.clone(),
                    Backend::Remote(_) => crate::config::DEFAULT_CODEX_TOKEN_URL.to_string(),
                };
                match crate::auth::codex::login_codex_interactive(&client, &token_url).await {
                    Ok(account) => account,
                    Err(err) => {
                        self.set_status(StatusMsg::fail(format!("codex login failed: {err}")));
                        return;
                    }
                }
            }
            LoginKind::Grok => {
                // Device-code flow (docs/grok/spec.md T1): there is NO
                // localhost callback, so the operator has to carry the code to
                // the browser themselves — print it exactly like
                // `llmux login --grok` does (the terminal is suspended here).
                //
                // Deliberately NOT the shared `client`: the poll POST returns
                // the refresh token, so it must run on the no-redirect client
                // (a redirect to an off-boundary host would resend it).
                let grok_client = crate::auth::grok::oauth_http_client();
                let discovery = match crate::auth::grok::discover(&grok_client).await {
                    Ok(discovery) => discovery,
                    Err(err) => {
                        self.set_status(StatusMsg::fail(format!("grok login failed: {err}")));
                        return;
                    }
                };
                let device =
                    match crate::auth::grok::request_device_code(&grok_client, &discovery).await {
                        Ok(device) => device,
                        Err(err) => {
                            self.set_status(StatusMsg::fail(format!("grok login failed: {err}")));
                            return;
                        }
                    };
                println!("Open:  {}", device.open_url());
                println!("Code:  {}", device.user_code);
                crate::auth::oauth::open_browser(device.open_url());
                println!("Waiting for authorization (Ctrl-C to abort)...");
                let bundle = match crate::auth::grok::poll_token(
                    &grok_client,
                    &discovery.token_endpoint,
                    &device,
                )
                .await
                {
                    Ok(bundle) => bundle,
                    Err(err) => {
                        self.set_status(StatusMsg::fail(format!("grok login failed: {err}")));
                        return;
                    }
                };
                match crate::auth::grok::account_from_bundle(&bundle, &discovery.token_endpoint) {
                    Ok(account) => account,
                    Err(err) => {
                        self.set_status(StatusMsg::fail(format!("grok login failed: {err}")));
                        return;
                    }
                }
            }
            LoginKind::OpenRouter => {
                // PKCE with a localhost callback (docs/openrouter/spec.md §R5).
                // The exchange yields a long-lived API key, so nothing here
                // expires. No stdin paste fallback in the TUI arm — a headless
                // box should use the CLI, which the error message names.
                let api_key = match crate::auth::openrouter::login_interactive(&client).await {
                    Ok(api_key) => api_key,
                    Err(err) => {
                        self.set_status(StatusMsg::fail(format!(
                            "openrouter login failed: {err} — try `llmux login --openrouter --paste`"
                        )));
                        return;
                    }
                };
                // Key-shaped "labels" are discarded, not persisted — OpenRouter
                // returns the masked KEY as the label for a PKCE-minted key.
                let label = crate::auth::openrouter::fetch_key_label(
                    &client,
                    crate::auth::openrouter::KEY_INFO_URL,
                    &api_key,
                )
                .await
                .filter(|l| !crate::cli::login::label_is_key_shaped(l))
                .unwrap_or_default();
                // The NAME is left empty on purpose: `inject_account` (and the
                // inject endpoint, which allows an empty name for openrouter)
                // derives `or:<label>` / `or:key-N` inside its read-merge-write
                // closure. Deriving it here from a separate snapshot would
                // reintroduce a TOCTOU window and a second naming scheme.
                AccountConfig {
                    name: String::new(),
                    credential: crate::config::AccountCredential::OpenRouter {
                        api_key,
                        label: label.trim().to_string(),
                    },
                }
            }
            LoginKind::Gemini => {
                // Google Antigravity OAuth, localhost:51121 callback
                // (docs/gemini/spec.md §R2). Same pre-browser ToS note as
                // `llmux login --gemini` (the terminal is suspended here).
                let gemini = match &self.backend {
                    Backend::Local(state) => state.config.gemini.clone(),
                    // The flow runs HERE, in the attached client, which has
                    // no copy of the daemon's config: use this machine's
                    // config file (and environment) — the OAuth client is
                    // the operator's, never a built-in default.
                    Backend::Remote(_) => crate::config::load()
                        .map(|config| config.gemini)
                        .unwrap_or_default(),
                };
                let oauth = match gemini.oauth_client() {
                    Ok(oauth) => oauth,
                    Err(err) => {
                        self.set_status(StatusMsg::fail(format!("gemini login failed: {err}")));
                        return;
                    }
                };
                println!("{}", crate::auth::gemini::GEMINI_TOS_NOTE);
                match crate::auth::gemini::login_gemini_interactive(
                    &client,
                    &oauth,
                    &gemini.token_url,
                    &gemini.upstream,
                    &gemini.user_agent,
                )
                .await
                {
                    Ok(account) => account,
                    Err(err) => {
                        self.set_status(StatusMsg::fail(format!("gemini login failed: {err}")));
                        return;
                    }
                }
            }
        };

        // Inject: in-process locally, or relay to the daemon when attached.
        match &mut self.backend {
            Backend::Local(state) => match state.inject_account(account) {
                Ok((name, outcome)) => self.set_status(StatusMsg::ok(login_status(
                    &name,
                    matches!(outcome, crate::config::Upsert::Added),
                ))),
                Err(err) => {
                    self.set_status(StatusMsg::fail(format!("login persist failed: {err}")))
                }
            },
            Backend::Remote(_) => self.perform_remote_inject(account).await,
        }
    }

    /// Relay a freshly-minted OAuth/Codex account to the daemon
    /// (`POST /llmux/inject-account`). The credential travels in the JSON body
    /// over the (loopback or api-key-gated) control channel; the response
    /// echoes only a masked access token, so nothing here logs or displays the
    /// raw token.
    async fn perform_remote_inject(&mut self, account: AccountConfig) {
        let Backend::Remote(remote) = &mut self.backend else {
            return;
        };
        let url = format!("{}/llmux/inject-account", remote.base_url);
        // `AccountConfig` serializes to the `{name, type, …credential}` shape
        // the inject endpoint deserializes (the flattened, type-tagged enum).
        let mut request = remote.client.post(&url).json(&account);
        if let Some(key) = &remote.api_key {
            request = request.header("x-api-key", key);
        }
        let message = match request.send().await {
            Ok(response) if response.status().is_success() => {
                let body = response
                    .json::<serde_json::Value>()
                    .await
                    .unwrap_or(serde_json::Value::Null);
                let name = body["name"]
                    .as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| account.name.clone());
                StatusMsg::ok(login_status(&name, response_added(&body)))
            }
            Ok(response) => {
                let status = response.status();
                let body = response.text().await.unwrap_or_default();
                let detail = serde_json::from_str::<serde_json::Value>(&body)
                    .ok()
                    .and_then(|v| v["error"]["message"].as_str().map(str::to_string))
                    .unwrap_or_else(|| status.to_string());
                StatusMsg::fail(format!("login inject failed: {detail}"))
            }
            Err(err) => StatusMsg::fail(format!("login inject failed: {err}")),
        };
        self.set_status(message);
    }

    /// `R` — re-read the config file and apply it to the live pool: the
    /// roster (`AccountPool::reload_accounts` keeps window/cooldown state for
    /// surviving accounts), the pause set, the ceilings and the pool
    /// membership and routing (`.prd/28`), then re-select every lane — the
    /// same apply a daemon-side roster change runs
    /// ([`crate::proxy::server::AppState::apply_roster`]). Local mode only: an
    /// attached client must not reload the DAEMON's roster from the CLIENT's
    /// config file.
    fn reload(&mut self) {
        let now = SystemTime::now();
        match &self.backend {
            Backend::Local(state) => match reload_roster(state, crate::config::load) {
                Ok(n) => {
                    let msg = format!("config reloaded: {n} account(s)");
                    state.hub.push_note(msg.clone(), false, now);
                    self.set_status(StatusMsg::ok(msg));
                }
                Err(err) => self.set_status(StatusMsg::fail(format!("reload failed: {err}"))),
            },
            Backend::Remote(_) => {
                self.set_status(StatusMsg::warn(
                    "reload: local mode only — restart applies on the server host",
                ));
            }
        }
    }

    /// Enter in select mode — switch the scheduler to the chosen account.
    ///
    /// Queues the switch as a control operation in BOTH backends (.prd/16 S3):
    /// the daemon service refreshes the target's usage FIRST — including an
    /// already-active target, which is the whole point of re-selecting one —
    /// and then commits through the pool.
    ///
    /// There is deliberately NO client-side eligibility precheck any more. It
    /// judged CACHED windows, so an account whose quota was reset upstream
    /// read as exhausted and the TUI refused the very switch that would have
    /// refreshed it. The pool stays the authority on pause / auth / cooldown
    /// and refuses with its own reason.
    fn try_manual_switch(&mut self, idx: usize, view: Option<&DashboardView>) {
        let Some(view) = view else { return };
        let Some(target) = self.account_at(idx, Some(view)) else {
            return;
        };
        let account = target.id.0.clone();
        let pending = if view.snapshot.is_current(&target.id) {
            format!("refreshing {account} and re-selecting it…")
        } else {
            format!("switching to {account}…")
        };
        self.queue_control(ControlOp::Switch { account }, pending);
    }
}

/// One message from the remote fetch task.
enum FetchMsg {
    Doc(Box<DashboardDoc>),
    Lost,
}

// ---------------------------------------------------------------------------
// Usage-control execution (.prd/16) — one semantics, two transports
// ---------------------------------------------------------------------------

/// How old the reset credits' count may be before opening Accounts reads it
/// again. `f` reads it always.
const ENTRY_REFRESH_FLOOR: Duration = Duration::from_secs(60);

/// Opening Accounts should read the reset credits: an account in use has
/// none on record, or an old one. A paused account, or one whose login does
/// not work, is no reason to ask.
fn accounts_entry_refresh_due(view: &DashboardView, now: SystemTime) -> bool {
    view.snapshot
        .accounts
        .iter()
        .filter(|a| a.healthy && !a.paused && view::has_usage_controls(a.credential_kind))
        .any(|a| {
            let read = view
                .usage_control(&a.id.0)
                .and_then(|control| control.last_refresh_ms)
                .map(|ms| UNIX_EPOCH + Duration::from_millis(ms));
            read.is_none_or(|at| {
                now.duration_since(at)
                    .is_ok_and(|age| age > ENTRY_REFRESH_FLOOR)
            })
        })
}

/// Status for a completed refresh: how many accounts were refreshed, the
/// reset inventory when it is known, and EVERY failure. A partial failure is
/// never summarized into a green: any failed account makes it a `fail`. With
/// several accounts the failures are the message's lines — one per account,
/// shown as a toast card — instead of one row joined with ` · ` that the
/// terminal's edge cut off.
fn refresh_message(response: &crate::proxy::usage_controls::RefreshResponse) -> StatusMsg {
    let failures: Vec<String> = response
        .results
        .iter()
        .filter(|r| !r.ok)
        .map(|r| {
            format!(
                "{}: {}",
                r.account,
                r.error.as_deref().unwrap_or("unspecified error")
            )
        })
        .collect();
    let ok = response.results.len() - failures.len();
    if failures.is_empty() {
        // One account: name its inventory; many: the count is the signal.
        if let [only] = &response.results[..] {
            let control = only.usage_control.as_ref();
            return StatusMsg::ok(format!(
                "refreshed {} · resets {}",
                only.account,
                match control.and_then(|c| c.available_resets) {
                    None => "unknown".to_string(),
                    Some(owned) => match control.and_then(|c| c.applicable_resets) {
                        Some(applicable) => format!("{owned} owned · {applicable} applicable now"),
                        None => format!("{owned} owned · applicable unknown"),
                    },
                }
            ));
        }
        return StatusMsg::ok(format!("refreshed {ok} account(s)"));
    }
    let head = format!("refresh: {ok} ok, {} FAILED", failures.len());
    if response.results.len() == 1 {
        return StatusMsg::fail(format!("{head} — {}", failures.join(" · ")));
    }
    StatusMsg::fail(head).with_lines(failures)
}

/// Status for a terminal redemption outcome. The codes stay distinct, and a
/// failed follow-up read is appended as a warning on a SUCCESS — never turned
/// into a retryable failure. Outcome: a redemption is `ok` (a `warn` once a
/// note or a stale read rides on it); a replay or nothing to reset spent
/// nothing and is a `warn`; no credit or a cooldown is a `fail` — the reset
/// the operator asked for did not happen.
fn consume_message(
    account: &str,
    response: &crate::proxy::usage_controls::ConsumeResponse,
) -> StatusMsg {
    use crate::auth::codex_usage::ResetOutcome;
    use twolab_tui::banner::Outcome;
    let mut outcome = match response.outcome {
        ResetOutcome::Reset => Outcome::Ok,
        ResetOutcome::AlreadyRedeemed | ResetOutcome::NothingToReset => Outcome::Warn,
        ResetOutcome::NoCredit | ResetOutcome::Cooldown => Outcome::Fail,
    };
    let head = match response.outcome {
        ResetOutcome::Reset => format!(
            "reset redeemed for {account} ({} window(s))",
            response.windows_reset
        ),
        ResetOutcome::AlreadyRedeemed => {
            format!("{account}: already redeemed — this replay spent no second reset")
        }
        ResetOutcome::NothingToReset => {
            format!("{account}: nothing to reset — no reset was spent")
        }
        ResetOutcome::NoCredit => {
            format!("{account}: no reset credit available upstream — nothing was spent")
        }
        ResetOutcome::Cooldown => {
            format!("{account}: upstream is in a post-reset cooldown — nothing was spent")
        }
    };
    let mut text = format!("{head} · request id {}", response.request_id);
    let noted = response.applicability_warning.is_some() || response.refresh_warning.is_some();
    if noted && outcome == Outcome::Ok {
        outcome = Outcome::Warn;
    }
    if let Some(warning) = &response.applicability_warning {
        text.push_str(&format!(" · note: {warning}"));
    }
    if let Some(warning) = &response.refresh_warning {
        text.push_str(&format!(
            " · WARNING (stale read, redemption stands): {warning}"
        ));
    }
    StatusMsg::new(outcome, text)
}

/// Turn a TERMINAL consume response into a client outcome.
///
/// R1 receipt-close failure: upstream can reach a terminal outcome while the
/// daemon fails to release its durable pending receipt, and then it keeps
/// reporting the redemption as pending. That combination is a SUCCESS whose
/// receipt is still open — the client keeps the safe retry identity (the same
/// id, never a new one) instead of declaring the redemption resolved, and it
/// never re-offers the spend as a fresh redemption.
fn consume_result(
    account: &str,
    response: crate::proxy::usage_controls::ConsumeResponse,
) -> ControlResult {
    let message = consume_message(account, &response);
    let still_pending = response
        .usage_control
        .as_ref()
        .and_then(|control| control.pending_request_id.clone());
    match still_pending {
        // A success whose receipt is still open is at most a warning.
        Some(request_id) => ControlResult {
            message: StatusMsg::new(
                match message.outcome {
                    twolab_tui::banner::Outcome::Ok => twolab_tui::banner::Outcome::Warn,
                    other => other,
                },
                format!(
                    "{} · the daemon still reports this redemption as pending — it was NOT \
                     re-spent; only request id {request_id} may be repeated",
                    message.text
                ),
            ),
            hold: Some(PendingRedemption {
                account: account.to_string(),
                request_id,
                credit_id: response.credit_id,
            }),
            resolved: None,
        },
        None => ControlResult {
            message,
            hold: None,
            resolved: Some(account.to_string()),
        },
    }
}

/// Status for a manual switch. The pre-switch refresh warning is shown
/// SEPARATELY from the switch result — a stale read never reads as a failed
/// switch (it is a `warn`, not a `fail`), and a successful switch never
/// hides it.
fn switch_message(response: &crate::proxy::usage_controls::SwitchResponse) -> StatusMsg {
    let head = format!("switched to {} (manual)", response.current);
    match &response.refresh_warning {
        Some(warning) => StatusMsg::warn(format!(
            "{head} · WARNING: usage refresh failed — {warning}"
        )),
        None => StatusMsg::ok(head),
    }
}

/// The redemption that binds `account`: the one this client holds, else the one
/// the daemon reports as pending (after a restart of this client only the
/// daemon knows it). The gate's card, its status line and `y` all read it from
/// here, so what the operator confirms is what gets sent.
pub(crate) fn held_redemption<'a>(
    held: impl IntoIterator<Item = &'a PendingRedemption>,
    view: &DashboardView,
    account: &str,
) -> Option<PendingRedemption> {
    held.into_iter()
        .find(|p| p.account == account)
        .cloned()
        .or_else(|| {
            let control = view.usage_control(account)?;
            Some(PendingRedemption {
                account: account.to_string(),
                request_id: control.pending_request_id.clone()?,
                credit_id: control.pending_credit_id.clone(),
            })
        })
}

/// A crossterm key as twolab-tui's [`KeyInput`](twolab_tui::KeyInput), the
/// input every catalog widget takes. The handlers see only the key code
/// (Ctrl-C is handled above them), so no modifiers are set. Written here
/// rather than through the crate's `crossterm` feature, which would change
/// the lockfiles of llmux and the three islands crates for ten lines.
fn key_input(code: KeyCode) -> Option<twolab_tui::KeyInput> {
    use twolab_tui::Key;
    let key = match code {
        KeyCode::Char(c) => Key::Char(c),
        KeyCode::Enter => Key::Enter,
        KeyCode::Esc => Key::Esc,
        KeyCode::Backspace => Key::Backspace,
        KeyCode::Delete => Key::Delete,
        KeyCode::Tab => Key::Tab,
        KeyCode::BackTab => Key::BackTab,
        KeyCode::Left => Key::Left,
        KeyCode::Right => Key::Right,
        KeyCode::Up => Key::Up,
        KeyCode::Down => Key::Down,
        KeyCode::Home => Key::Home,
        KeyCode::End => Key::End,
        KeyCode::PageUp => Key::PageUp,
        KeyCode::PageDown => Key::PageDown,
        _ => return None,
    };
    Some(twolab_tui::KeyInput::new(key))
}

/// [`key_input`] with the key's Ctrl / Alt / Shift — what a text field needs
/// for Ctrl+U, Ctrl+W, Ctrl+Y and Ctrl+←/→.
fn key_event_input(key: &KeyEvent) -> Option<twolab_tui::KeyInput> {
    let mut input = key_input(key.code)?;
    input.mods = twolab_tui::Mods {
        ctrl: key.modifiers.contains(KeyModifiers::CONTROL),
        alt: key.modifiers.contains(KeyModifiers::ALT),
        shift: key.modifiers.contains(KeyModifiers::SHIFT),
    };
    Some(input)
}

/// What the limits field takes: `7d,fbl` percents or fractions.
fn limits_char(c: char) -> bool {
    c.is_ascii_digit() || c == ',' || c == '.' || c == ' '
}

/// The file is on this machine; `~/` is this user's home.
fn is_here(path: &str) -> bool {
    match (path.strip_prefix("~/"), std::env::var_os("HOME")) {
        (Some(rest), Some(home)) => std::path::Path::new(&home).join(rest).exists(),
        _ => std::path::Path::new(path).exists(),
    }
}

/// Whether a key says yes to removing an account or spending a credit. Only
/// `y`: a digit opens a screen everywhere else, and Enter opened the menu
/// the question came from.
fn says_yes(code: KeyCode) -> bool {
    matches!(code, KeyCode::Char('y' | 'Y'))
}

/// Map a daemon-side control error onto a client outcome. The two errors that
/// carry an id are the load-bearing ones: an UNCERTAIN redemption keeps its
/// own key, and a PENDING one hands back the key that must be retried instead.
fn control_error_result(
    account: &str,
    err: &crate::proxy::usage_controls::UsageControlError,
) -> ControlResult {
    use crate::proxy::usage_controls::UsageControlError as E;
    match err {
        E::Uncertain { request_id, .. } => ControlResult {
            message: StatusMsg::fail(format!(
                "{account}: redemption outcome UNCERTAIN — {err}. Press R again to retry the \
                 SAME id ({request_id}); a new one could spend a second reset"
            )),
            hold: Some(PendingRedemption {
                account: account.to_string(),
                request_id: request_id.clone(),
                credit_id: None,
            }),
            resolved: None,
        },
        E::Pending {
            request_id,
            credit_id,
            ..
        } => ControlResult {
            message: StatusMsg::warn(format!("{account}: {err}")),
            hold: Some(PendingRedemption {
                account: account.to_string(),
                request_id: request_id.clone(),
                credit_id: credit_id.clone(),
            }),
            resolved: None,
        },
        // Everything else refused before spending anything.
        other => ControlResult {
            message: StatusMsg::fail(format!("{account}: {other}")),
            hold: None,
            resolved: None,
        },
    }
}

/// Execute one control operation against the IN-PROCESS daemon (local mode).
async fn run_control_local(state: &crate::proxy::server::AppState, op: ControlOp) -> ControlResult {
    use crate::proxy::usage_controls::{refused_before_spending, ConsumeRequest};
    match op {
        ControlOp::Refresh { account } => match state.refresh_usage(account.as_deref()).await {
            Ok(response) => ControlResult {
                message: refresh_message(&response),
                hold: None,
                resolved: None,
            },
            Err(err) => ControlResult {
                message: StatusMsg::fail(format!("refresh failed: {err}")),
                hold: None,
                resolved: None,
            },
        },
        ControlOp::Reset {
            account,
            request_id,
            credit_id,
            fresh,
        } => {
            let request = ConsumeRequest {
                account: account.clone(),
                redeem_request_id: request_id,
                credit_id,
                confirm: true,
            };
            match state.consume_reset(&request).await {
                Ok(response) => consume_result(&account, response),
                Err(err) => {
                    let mut result = control_error_result(&account, &err);
                    if refused_before_spending(err.status(), err.code()) {
                        result.resolved = fresh.then_some(account);
                    } else if result.hold.is_none() {
                        result.message.text.push_str(&format!(
                            ". Press R again to retry the SAME id ({})",
                            request.redeem_request_id
                        ));
                    }
                    result
                }
            }
        }
        ControlOp::Switch { account } => match state.manual_switch(&account).await {
            Ok(response) => ControlResult {
                message: switch_message(&response),
                hold: None,
                resolved: None,
            },
            Err(err) => ControlResult {
                message: StatusMsg::fail(format!("switch to {account} failed: {err}")),
                hold: None,
                resolved: None,
            },
        },
    }
}

/// Execute one control operation against an ATTACHED daemon over HTTP — the
/// same endpoints `llmux accounts refresh/reset` uses.
async fn run_control_remote(
    client: &reqwest::Client,
    base_url: &str,
    api_key: Option<&str>,
    op: ControlOp,
) -> ControlResult {
    // The client's own total timeout is sized for the 1 s document poll; these
    // calls wait on several upstream reads, so each carries its own.
    let timeout = crate::proxy::usage_controls::client_timeout(matches!(
        op,
        ControlOp::Refresh { account: None }
    ));
    let post = |path: &str, body: serde_json::Value| {
        let mut request = client
            .post(format!("{base_url}{path}"))
            .timeout(timeout)
            .json(&body);
        if let Some(key) = api_key {
            request = request.header("x-api-key", key);
        }
        request
    };
    match op {
        ControlOp::Refresh { account } => {
            let body = match &account {
                Some(name) => serde_json::json!({ "account": name }),
                None => serde_json::json!({}),
            };
            match post("/llmux/refresh-usage", body).send().await {
                Ok(response) => {
                    let status = response.status();
                    let text = response.text().await.unwrap_or_default();
                    if !status.is_success() {
                        return ControlResult {
                            message: StatusMsg::fail(format!(
                                "refresh failed: {}",
                                http_error_text(status, &text)
                            )),
                            hold: None,
                            resolved: None,
                        };
                    }
                    match serde_json::from_str(&text) {
                        Ok(parsed) => ControlResult {
                            message: refresh_message(&parsed),
                            hold: None,
                            resolved: None,
                        },
                        Err(err) => ControlResult {
                            message: StatusMsg::fail(format!(
                                "refresh: unreadable response ({err})"
                            )),
                            hold: None,
                            resolved: None,
                        },
                    }
                }
                Err(err) => ControlResult {
                    message: StatusMsg::fail(format!("refresh failed: {err}")),
                    hold: None,
                    resolved: None,
                },
            }
        }
        ControlOp::Reset {
            account,
            request_id,
            credit_id,
            fresh,
        } => {
            let mut body = serde_json::json!({
                "account": account,
                "redeem_request_id": request_id,
                "confirm": true,
            });
            // Omitted, never null, when no credit was named.
            if let Some(id) = &credit_id {
                body["credit_id"] = serde_json::Value::String(id.clone());
            }
            match post("/llmux/reset-credits/consume", body).send().await {
                Ok(response) => {
                    let status = response.status();
                    let text = response.text().await.unwrap_or_default();
                    if status.is_success() {
                        return match serde_json::from_str(&text) {
                            Ok(parsed) => consume_result(&account, parsed),
                            // A 2xx we cannot read is UNCERTAIN: the
                            // redemption may have happened. Keep the key.
                            Err(err) => ControlResult {
                                message: StatusMsg::fail(format!(
                                    "{account}: redemption outcome UNCERTAIN — unreadable \
                                     response ({err}). Press R again to retry the SAME id \
                                     ({request_id})"
                                )),
                                hold: Some(PendingRedemption {
                                    account,
                                    request_id,
                                    credit_id,
                                }),
                                resolved: None,
                            },
                        };
                    }
                    remote_consume_error(&account, &text, request_id, credit_id, status, fresh)
                }
                // A transport failure is uncertain by definition.
                Err(err) => ControlResult {
                    message: StatusMsg::fail(format!(
                        "{account}: redemption outcome UNCERTAIN — {err}. Press R again to \
                         retry the SAME id ({request_id})"
                    )),
                    hold: Some(PendingRedemption {
                        account,
                        request_id,
                        credit_id,
                    }),
                    resolved: None,
                },
            }
        }
        ControlOp::Switch { account } => {
            match post("/llmux/switch", serde_json::json!({ "account": account }))
                .send()
                .await
            {
                Ok(response) => {
                    let status = response.status();
                    let text = response.text().await.unwrap_or_default();
                    if !status.is_success() {
                        return ControlResult {
                            message: StatusMsg::fail(format!(
                                "switch to {account} failed: {}",
                                http_error_text(status, &text)
                            )),
                            hold: None,
                            resolved: None,
                        };
                    }
                    let message = match serde_json::from_str(&text) {
                        Ok(parsed) => switch_message(&parsed),
                        Err(_) => StatusMsg::ok(format!("switched to {account} (manual)")),
                    };
                    ControlResult {
                        message,
                        hold: None,
                        resolved: None,
                    }
                }
                Err(err) => ControlResult {
                    message: StatusMsg::fail(format!("switch to {account} failed: {err}")),
                    hold: None,
                    resolved: None,
                },
            }
        }
    }
}

/// Classify a FAILED consume response by the daemon's stable error code (the
/// same codes the CLI branches on). `fresh` = this action minted `request_id`.
fn remote_consume_error(
    account: &str,
    body: &str,
    request_id: String,
    credit_id: Option<String>,
    status: reqwest::StatusCode,
    fresh: bool,
) -> ControlResult {
    let value: serde_json::Value = serde_json::from_str(body).unwrap_or(serde_json::Value::Null);
    let code = value["error"]["type"].as_str().unwrap_or("");
    let message = value["error"]["message"]
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| status.to_string());
    match code {
        "pending_redemption" => {
            let pending = value["pending_request_id"]
                .as_str()
                .unwrap_or(&request_id)
                .to_string();
            let pending_credit = value["pending_credit_id"]
                .as_str()
                .map(str::to_string)
                .or(credit_id);
            ControlResult {
                message: StatusMsg::warn(format!(
                    "{account}: {message} — press R again to retry THAT id"
                )),
                hold: Some(PendingRedemption {
                    account: account.to_string(),
                    request_id: pending,
                    credit_id: pending_credit,
                }),
                resolved: None,
            }
        }
        _ if crate::proxy::usage_controls::refused_before_spending(status, code) => ControlResult {
            message: StatusMsg::fail(format!("{account}: redemption refused: {message}")),
            hold: None,
            resolved: fresh.then(|| account.to_string()),
        },
        // `uncertain`, and every answer that is not the daemon's own refusal
        // (a proxy's error page, an unlisted code): the redemption may have
        // happened, so the key stays. It is the key that was SENT: an id in
        // the answer may be anybody's, and a retry under another id would be a
        // second redemption.
        _ => ControlResult {
            message: StatusMsg::fail(format!(
                "{account}: redemption outcome UNCERTAIN — {message}. Press R again to \
                 retry the SAME id ({request_id})"
            )),
            hold: Some(PendingRedemption {
                account: account.to_string(),
                request_id,
                credit_id,
            }),
            resolved: None,
        },
    }
}

/// The daemon's `error.message` for a non-2xx, falling back to the status.
fn http_error_text(status: reqwest::StatusCode, body: &str) -> String {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v["error"]["message"].as_str().map(str::to_string))
        .unwrap_or_else(|| status.to_string())
}

/// Initialize the terminal for the dashboard: raw mode + alternate screen +
/// a full clear + native mouse capture (Feature B), then a fresh
/// [`ratatui::Terminal`] over stdout. Done by hand instead of
/// `ratatui::try_init`, which installs a new panic hook on every call and so
/// stacked one more per login suspend/resume; [`install_panic_restore_hook`]
/// installs ours once per process. Every call site uses this helper (and
/// [`restore_terminal`]) so the enable/disable always pair up — including the
/// login suspend/resume path that re-inits the terminal mid-session.
///
/// If any step after raw mode fails, the terminal is restored before the
/// error is returned: a failed start must not leave the outer terminal in raw
/// mode on the alternate screen, the very state that garbles the next launch.
///
/// Why the clear: `Terminal::new` starts from blank buffers, so the first draw
/// only writes non-blank cells. If the outer terminal is already on the
/// alternate screen (a previous TUI killed before it could leave it), entering
/// it again is a no-op and the stale content shows through every blank cell.
/// A bare `Clear(All)` makes the screen match the blank back buffer. Colours
/// and attributes are reset first because `CSI 2J` paints with the current
/// background. Not `Terminal::clear()`: it first queries the cursor position
/// (`CSI 6n`) and waits on stdin for the reply, which can time out under a
/// slow multiplexer.
fn init_terminal() -> std::io::Result<ratatui::DefaultTerminal> {
    install_panic_restore_hook();
    enable_raw_mode()?;
    TERMINAL_ACTIVE.store(true, std::sync::atomic::Ordering::SeqCst);
    crossterm::execute!(
        std::io::stdout(),
        EnterAlternateScreen,
        ResetColor,
        SetAttribute(Attribute::Reset),
        Clear(ClearType::All),
        EnableMouseCapture
    )
    .and_then(|()| {
        // A paste arrives whole (`Event::Paste`): a text field takes it at
        // the caret as one edit, and a line break in a pasted key does not
        // submit half of it. Best effort — a terminal without bracketed
        // paste types the paste key by key, as before.
        let _ = crossterm::execute!(std::io::stdout(), EnableBracketedPaste);
        ratatui::Terminal::new(CrosstermBackend::new(std::io::stdout()))
    })
    .inspect_err(|_| restore_terminal())
}

/// True while the dashboard owns the terminal: set right after raw mode is
/// enabled, cleared by the first [`restore_terminal`]. Makes restore
/// idempotent — the init error path, the panic hook, [`TerminalGuard`] and the
/// login suspend can all call it, but only the first call after an init
/// writes anything. A second `?1049l` would land on the main screen and can
/// move the cursor.
static TERMINAL_ACTIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Install, once per process, a panic hook that runs [`restore_terminal`] and
/// then the previous hook, so a panic while the dashboard owns the terminal
/// leaves it fully restored (mouse capture off, cursor shown, raw mode off,
/// main screen) before the panic message prints. When the TUI is not active
/// the restore is a no-op ([`TERMINAL_ACTIVE`]).
fn install_panic_restore_hook() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore_terminal();
            prev(info);
        }));
    });
}

/// Tear down the terminal: disable mouse capture and show the cursor FIRST,
/// then `ratatui::restore` (disable raw mode + leave alternate screen). The
/// inverse of [`init_terminal`]. A no-op unless the terminal is active
/// ([`TERMINAL_ACTIVE`]), so a second call writes nothing. The cursor is shown
/// here because the dashboard hides it while drawing and otherwise only the
/// old `Terminal`'s drop shows it again — on the login suspend path that drop
/// runs after the re-init, so the OAuth prompt would run with a hidden cursor.
fn restore_terminal() {
    if !TERMINAL_ACTIVE.swap(false, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    let _ = crossterm::execute!(
        std::io::stdout(),
        DisableBracketedPaste,
        DisableMouseCapture,
        crossterm::cursor::Show
    );
    ratatui::restore();
}

/// Restores the terminal when dropped. Held by [`run_local`] and
/// [`run_remote`] for the whole session, so the terminal is restored even when
/// their future is dropped mid-await — `cli` races `run_local` against the
/// server task in a `tokio::select!`, and a server exit drops the TUI future
/// before any code after its `.await` runs.
struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore_terminal();
    }
}

/// Run the in-process dashboard over live server state until quit.
///
/// Terminal lifecycle via [`init_terminal`] / [`restore_terminal`]: raw mode +
/// alternate screen + mouse capture, all undone on every exit path — normal
/// return, a dropped future ([`TerminalGuard`]) and the panic hook.
pub async fn run_local(state: crate::proxy::server::AppState) -> std::io::Result<()> {
    let mut terminal = init_terminal()?;
    let guard = TerminalGuard;
    let mut app = App::new(Backend::Local(Box::new(state)));
    let result = event_loop(&mut terminal, &mut app, None).await;
    drop(guard);
    result
}

/// Attach to a running daemon: poll `GET /llmux/dashboard` every second
/// and render the fetched document with the same draw code as local mode. A
/// lost connection shows a reconnect banner and keeps retrying — never
/// crashes the client.
pub async fn run_remote(opts: RemoteOptions) -> std::io::Result<()> {
    // Every attach-mode request carries the daemon key: never follow a
    // redirect with it ([`crate::cli::daemon_client`]).
    let client = crate::cli::daemon_client()
        .connect_timeout(Duration::from_secs(2))
        .timeout(Duration::from_secs(3))
        .build()
        .map_err(std::io::Error::other)?;
    let (tx, rx) = mpsc::channel(4);
    let fetcher = tokio::spawn(fetch_loop(
        client.clone(),
        opts.base_url.clone(),
        opts.api_key.clone(),
        tx,
    ));
    let mut terminal = init_terminal()?;
    let guard = TerminalGuard;
    let mut app = App::new(Backend::Remote(Box::new(Remote {
        client,
        base_url: opts.base_url,
        api_key: opts.api_key,
        doc: None,
        connected: false,
        pending_pause: None,
        pending_limits: None,
        pending_pool: None,
        pending_add: None,
        pending_remove: None,
    })));
    let result = event_loop(&mut terminal, &mut app, Some(rx)).await;
    drop(guard);
    fetcher.abort();
    result
}

/// Poll the dashboard endpoint forever, reporting documents and losses to
/// the event loop. Exits only when the TUI side hangs up.
async fn fetch_loop(
    client: reqwest::Client,
    base_url: String,
    api_key: Option<String>,
    tx: mpsc::Sender<FetchMsg>,
) {
    let url = format!("{base_url}/llmux/dashboard");
    let mut held = dashboard_wire::Held::default();
    let mut interval = tokio::time::interval(FETCH_TICK);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        interval.tick().await;
        let msg = match fetch_doc(&client, &url, api_key.as_deref(), &mut held).await {
            Some(doc) => FetchMsg::Doc(Box::new(doc)),
            None => FetchMsg::Lost,
        };
        if tx.send(msg).await.is_err() {
            return; // dashboard quit
        }
    }
}

/// One poll. `held` is the document of the last poll: the daemon sends only
/// what changed since ([`dashboard_wire`]). A daemon from before that answers
/// the whole document as JSON.
async fn fetch_doc(
    client: &reqwest::Client,
    url: &str,
    api_key: Option<&str>,
    held: &mut dashboard_wire::Held,
) -> Option<DashboardDoc> {
    let mut request = client
        .get(url)
        .header(dashboard_wire::BASE_HEADER, held.ask());
    if let Some(key) = api_key {
        request = request.header("x-api-key", key);
    }
    let response = request.send().await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    let packed = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .is_some_and(|v| {
            v.as_bytes()
                .starts_with(dashboard_wire::CONTENT_TYPE.as_bytes())
        });
    if !packed {
        held.clear();
        return response.json().await.ok();
    }
    let body = response.bytes().await.ok()?;
    let doc = held.unpack(&body).ok()?;
    serde_json::from_slice(doc).ok()
}

async fn event_loop(
    terminal: &mut ratatui::DefaultTerminal,
    app: &mut App,
    mut fetch: Option<mpsc::Receiver<FetchMsg>>,
) -> std::io::Result<()> {
    let mut render = tokio::time::interval(RENDER_TICK);
    render.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // What the screens read in the background: older requests and the log
    // from disk, log lines and settings from the daemon.
    let (load_tx, mut load_rx) = mpsc::channel::<Load>(16);
    app.load_tx = Some(load_tx);
    // Raw request/response viewer (UI-7): the background raw-io lookup delivers
    // here — same pattern as the sessions channel (never block this select).
    let (raw_tx, mut raw_rx) = mpsc::channel::<RawLoad>(2);
    app.raw_tx = Some(raw_tx);
    // Raw-viewer exports (UI-8 copy/save): the blocking pool delivers the
    // outcome flash here so a wedged clipboard tool / slow disk never freezes
    // this select.
    let (clip_tx, mut clip_rx) = mpsc::channel::<ClipResult>(4);
    app.clip_tx = Some(clip_tx);
    // Usage controls (.prd/16): refresh / redeem / switch each wait on an
    // upstream round-trip, so they run in a background task and deliver here.
    // Running them inline would freeze input for the length of the call — and
    // a frozen TUI is exactly how an operator ends up pressing Enter twice.
    let (control_tx, mut control_rx) = mpsc::channel::<(bool, ControlResult)>(4);
    app.control_tx = Some(control_tx);
    // Keys panel (keys-history K): the windowed/filtered usage query answers
    // here — SQLite locally, HTTP when attached — so neither ever blocks this
    // select or the render tick.
    let (keys_tx, mut keys_rx) = mpsc::channel::<KeysLoad>(4);
    app.keys_tx = Some(keys_tx);
    // Input is event-driven, not polled: `EventStream` parks on the terminal fd
    // (mio) and only wakes the task when a real key/mouse/resize/paste arrives.
    // At idle (no input) this contributes zero wakeups, unlike a fixed-interval
    // poll which fired ~30×/s reading nothing. See issue #14 (idle quiescence).
    let mut events = EventStream::new();
    // Whether the terminal is capturing the mouse for us: `init_terminal`
    // turned it on; copy mode (`v`) turns it off and back.
    let mut captured = true;

    loop {
        let held = app.copy_mode;
        let mut input = false;
        let mut redraw = tokio::select! {
            _ = render.tick() => {
                app.frame = app.frame.wrapping_add(1);
                app.poll_logs();
                app.poll_keys();
                true
            }
            // Wakes only when the terminal actually has an event. Handle the one
            // the stream delivered, then drain any *already-ready* siblings (a
            // multi-byte paste) without blocking, so a burst is one redraw.
            Some(event) = events.next() => {
                input = true;
                drain_input(app, event?)?
            }
            msg = async {
                match fetch.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            }, if fetch.is_some() => {
                match msg {
                    Some(msg) => app.apply_fetch(msg),
                    // Fetch task gone (cannot happen before abort) — show
                    // the reconnect banner instead of spinning.
                    None => {
                        app.apply_fetch(FetchMsg::Lost);
                        fetch = None;
                    }
                }
                true
            }
            Some(load) = load_rx.recv() => {
                app.apply_load(load);
                true
            }
            // A background raw-record fetch resolved (UI-7) — hand it to the
            // open modal (stale deliveries are ignored inside).
            Some(load) = raw_rx.recv() => {
                app.apply_raw_load(load);
                true
            }
            // A background export (UI-8 copy/save) finished — free the
            // single-flight slot so the next queued export can dispatch, then
            // flash the outcome on the modal that requested it (the flash is
            // gated on generation; freeing the slot is unconditional).
            Some(result) = clip_rx.recv() => {
                app.clip_finished();
                app.apply_clip_result(result);
                true
            }
            // A usage-control operation finished (.prd/16): free the
            // single-flight slot, show the outcome, and update the held
            // redemption key (only a TERMINAL outcome releases it).
            Some((refresh_all, result)) = control_rx.recv() => {
                app.control_finished(refresh_all, result);
                true
            }
            // A keys-usage query answered (keys-history K): apply it unless a
            // newer question has already been asked.
            Some(load) = keys_rx.recv() => {
                app.apply_keys_load(load);
                true
            }
        };
        if let Some(op) = app.take_pending_control() {
            app.spawn_control(op);
            redraw = true;
        }
        if let Some(req) = app.take_pending_raw() {
            app.spawn_raw_fetch(req);
            redraw = true;
        }
        if let Some(req) = app.take_pending_keys() {
            app.spawn_keys_query(req);
            redraw = true;
        }
        if let Some(req) = app.next_clip_if_idle() {
            app.spawn_clip(req);
            redraw = true;
        }
        if let Some((account, paused)) = app.take_pending_pause() {
            app.perform_remote_pause(account, paused).await;
            redraw = true;
        }
        if let Some((account, limits)) = app.take_pending_limits() {
            app.perform_remote_limits(account, limits).await;
            redraw = true;
        }
        if let Some(assign) = app.take_pending_pool() {
            app.perform_remote_pool(assign).await;
            redraw = true;
        }
        if let Some(api_key) = app.take_pending_add() {
            app.perform_remote_add(api_key).await;
            redraw = true;
        }
        if let Some(name) = app.take_pending_remove() {
            app.perform_remote_remove(name).await;
            redraw = true;
        }
        // A new browser login needs the RAW terminal back: the OAuth flow
        // prints prompts and may read a pasted code from stdin, which would
        // corrupt the alternate-screen TUI. Suspend (restore the terminal),
        // run the flow, then re-init (which clears the screen) and force a
        // full redraw. The fetch poller (remote mode) keeps running in the
        // background meanwhile.
        if let Some(kind) = app.take_pending_login() {
            restore_terminal();
            app.perform_login(kind).await;
            *terminal = init_terminal()?;
            captured = true;
            redraw = true;
        }
        if app.should_quit {
            return Ok(());
        }
        // Copy mode (`v`) hands the mouse to the terminal so its own
        // selection works, and takes it back on the way out.
        if captured == app.copy_mode {
            if app.copy_mode {
                crossterm::execute!(std::io::stdout(), DisableMouseCapture)?;
            } else {
                crossterm::execute!(std::io::stdout(), EnableMouseCapture)?;
            }
            captured = !app.copy_mode;
        }
        if frame_due(redraw, held, app.copy_mode, input) {
            let view = app.view(SystemTime::now());
            if let Some(view) = view.as_ref() {
                app.refresh(view);
            }
            // One clock reading per frame: waiting toasts move up at it and
            // every age on screen is measured from it.
            let now = Instant::now();
            let clock = app.clock_at(now);
            app.toasts.tick(clock);
            let chrome = app.chrome_at(now);
            // Where things were drawn is what the next click acts on.
            let mut hits = None;
            terminal.draw(|frame| {
                ui::draw(frame, view.as_ref(), &chrome, &app.screens, &mut hits);
                // NO_COLOR (https://no-color.org): take the colour out of
                // the frame itself. crossterm already skips colour codes
                // under NO_COLOR, but it still writes an empty `ESC[m` for
                // each colour change — a full SGR reset that wiped bold and
                // reverse too. A colourless frame emits no colour changes,
                // so weight stays; red text turns bold.
                if no_color() {
                    twolab_tui::theme::decolor(frame.buffer_mut());
                }
            })?;
            let main = hits.unwrap_or_default();
            app.hits = main.hits;
            app.table_scroll = main.table_scroll;
            app.account_row = main.account_row;
            app.drawn_accounts = main.accounts;
            app.raw_chrome = main.raw_modal.clone().unwrap_or_default();
            // The open text field's window, as drawn.
            app.track_field(main.field_width);
            // Where the account modal drew; `None` = its account left the pool.
            if let Some(modal) = app.account_modal.as_mut() {
                match main.account_modal.clone() {
                    Some(layout) => adopt_modal_layout(&mut modal.state, layout),
                    None => app.account_modal = None,
                }
            }
            // Clamp the raw viewer's scroll offset against what this frame
            // rendered (UI-7/UI-8). Unlike the input modal, no draw ⇒ no
            // clamp — the modal owns its content and never closes on aging.
            if let (Some(modal), Some(raw)) = (app.raw_modal.as_mut(), main.raw_modal.as_ref()) {
                modal.scroll = modal.scroll.min(raw.max_scroll);
            }
        }
    }
}

/// Keep what a frame drew on the stored modal state: the scroll position the
/// render clamped and the layout the next key or click acts on (a held
/// scrollbar grab stays).
fn adopt_modal_layout(state: &mut ModalState, layout: twolab_tui::modal::ModalLayout) {
    state.scroll = layout.pos.top;
    state.layout = layout;
}

/// Whether this turn of the event loop draws a frame. Copy mode holds the
/// frame still while it stays on — the text under the terminal's own
/// selection must not move — so then only input draws (a resize; the keys it
/// swallows ask for nothing), not the render tick or a background delivery.
/// Entering and leaving it draw: `copy_mode_before` and `copy_mode_now`
/// differ.
fn frame_due(redraw: bool, copy_mode_before: bool, copy_mode_now: bool, input: bool) -> bool {
    redraw && (input || !(copy_mode_before && copy_mode_now))
}

/// Handle `first` (the event the `EventStream` just woke us with), then drain
/// any *already-ready* terminal events without blocking (`poll(ZERO)` is a
/// non-blocking readiness check), so a multi-byte paste is one redraw rather
/// than one per byte. Returns whether anything warrants a redraw.
fn drain_input(app: &mut App, first: Event) -> std::io::Result<bool> {
    // Built once per drain: key handlers read the same frame the user saw.
    let mut view = None;
    drain(app, first, &mut view, || {
        crossterm::event::poll(Duration::ZERO)?
            .then(crossterm::event::read)
            .transpose()
    })
}

/// [`drain_input`] with the events that are ready handed out by `next`.
fn drain(
    app: &mut App,
    first: Event,
    view: &mut Option<Option<DashboardView>>,
    mut next: impl FnMut() -> std::io::Result<Option<Event>>,
) -> std::io::Result<bool> {
    let mut dirty = false;
    let mut asks = app.asks();
    apply_event(app, first, view, &mut dirty);
    // A key typed ahead must not answer a question that was never on
    // screen: what is left waits for the frame that shows it.
    while asks || !app.asks() {
        let Some(event) = next()? else { break };
        asks = app.asks();
        apply_event(app, event, view, &mut dirty);
    }
    Ok(dirty)
}

/// Dispatch one terminal event into the app, lazily building the per-drain view
/// the first time a key/mouse handler needs it and flipping `dirty` when the
/// event warrants a redraw.
fn apply_event(
    app: &mut App,
    event: Event,
    view: &mut Option<Option<DashboardView>>,
    dirty: &mut bool,
) {
    match event {
        Event::Key(key) => {
            let view = view.get_or_insert_with(|| app.view(SystemTime::now()));
            let held = app.copy_mode;
            if let Some(view) = view.as_ref() {
                app.refresh(view);
            }
            app.on_key(key, view.as_ref());
            // The mouse was released to the terminal: its `Up` never comes.
            if app.copy_mode {
                app.table_drag.release();
            }
            // A key copy mode swallowed changes nothing on screen: no redraw,
            // so the text under the terminal's selection holds still.
            if !(held && app.copy_mode) {
                *dirty = true;
            }
        }
        Event::Mouse(mouse) => {
            let view = view.get_or_insert_with(|| app.view(SystemTime::now()));
            if let Some(view) = view.as_ref() {
                app.refresh(view);
            }
            if app.on_mouse(mouse, view.as_ref()) {
                *dirty = true;
            }
        }
        Event::Paste(text) => {
            if app.on_paste(&text) {
                *dirty = true;
            }
        }
        Event::Resize(_, _) => *dirty = true,
        _ => {}
    }
}

/// Status wording for an account add (`Upsert::Added` vs `Updated`). A login
/// or key-add over an EXISTING identity replaces that account's credentials in
/// place — reporting it as "added" reads like a second account appeared
/// (`docs/keys-history/spec.md` L-6).
fn add_account_status(name: &str, added: bool) -> String {
    let verb = if added { "added" } else { "updated" };
    format!("{verb} account {name}")
}

/// Status wording for a completed browser/API login, same distinction.
fn login_status(name: &str, added: bool) -> String {
    let verb = if added { "added" } else { "updated" };
    format!("logged in: {verb} {name}")
}

/// Read the `added` flag off an add/inject endpoint response. A daemon too old
/// to send the field keeps the historical "added" wording — never a claim of
/// an update it did not report.
fn response_added(value: &serde_json::Value) -> bool {
    value["added"].as_bool().unwrap_or(true)
}

/// Percent-encode one query-string VALUE (model names ride in from request
/// bodies — `anthropic/claude-x`, `gpt-4.1`, anything). Unreserved characters
/// pass through; everything else becomes `%XX`, so the comma the `models`
/// parameter separates on can never be forged by a name.
fn encode_query_value(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char)
            }
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

/// Lines the raw viewer moves by PgUp/PgDn before it has been drawn.
const MODAL_PAGE: u16 = 10;

/// Cap on queued (not-yet-dispatched) exports (UI-8). Single-flight dispatch
/// already bounds concurrent work to one; this bounds the BACKLOG so a user
/// spamming the button against a slow/wedged exporter can't grow the deque
/// without limit. Human-paced presses never approach it.
const CLIP_QUEUE_MAX: usize = 8;

/// The host of a daemon's base URL (`http://host:port`, the port optional,
/// an IPv6 address in brackets or bare).
fn host_of(base_url: &str) -> &str {
    let rest = base_url
        .split_once("://")
        .map_or(base_url, |(_, rest)| rest);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if let Some(inner) = authority.strip_prefix('[') {
        return inner.split(']').next().unwrap_or("");
    }
    match authority.rsplit_once(':') {
        // `a:b:c` without brackets is a bare IPv6 address, not a port.
        Some((h, p)) if p.chars().all(|c| c.is_ascii_digit()) && !h.contains(':') => h,
        _ => authority,
    }
}

/// The daemon is on this machine, so its files are here. An address that
/// cannot be read counts as another machine.
fn base_url_is_loopback(base_url: &str) -> bool {
    let host = host_of(base_url);
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Parse the limits-editor input: comma/space-separated percents in order
/// `7d, fbl` — `"98,98"`, `"98"` (7d only), `",98"` (skip 7d), `""` (all
/// global). [`crate::settings::parse_share`] reads each.
fn parse_limits_input(raw: &str) -> Result<crate::config::AccountLimits, String> {
    let mut vals: [Option<f64>; 2] = [None, None];
    let cleaned = raw.trim();
    if !cleaned.is_empty() {
        let parts: Vec<&str> = cleaned.split(',').collect();
        if parts.len() > 2 {
            return Err("at most 2 values: 7d,fbl".into());
        }
        for (i, part) in parts.iter().enumerate() {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            vals[i] = Some(crate::settings::parse_share(part)?);
        }
    }
    Ok(crate::config::AccountLimits {
        seven_day_max: vals[0],
        fable_weekly_max: vals[1],
    })
}

/// `R` in the local TUI: read the config and apply it to the running daemon
/// ([`crate::proxy::server::AppState::apply_roster`]); returns the account
/// count. The config write lock is taken BEFORE the read and held through
/// the apply, as every in-process writer does: a copy read before an
/// operator's pool write and applied after it would undo that write live
/// (and `/llmux/me` would show the stale order).
fn reload_roster(
    state: &crate::proxy::server::AppState,
    load: impl FnOnce() -> Result<crate::config::Config, crate::config::ConfigError>,
) -> Result<usize, crate::config::ConfigError> {
    let _config_write = crate::config::write_lock();
    let config = load()?;
    state.apply_roster(&config);
    Ok(config.accounts.len())
}

#[cfg(test)]
mod tests {
    /// Review P1: `R` reads the config under the write lock and applies it
    /// before releasing it, so a pool write cannot land between the read and
    /// the apply (and be undone live by a stale copy).
    #[test]
    fn reload_reads_and_applies_under_the_config_write_lock() {
        let config = crate::config::Config {
            accounts: vec![crate::config::AccountConfig {
                name: "a".into(),
                credential: crate::config::AccountCredential::Apikey {
                    api_key: "sk-ant-api03-a".into(),
                },
            }],
            ..Default::default()
        };
        let pool = crate::scheduler::AccountPool::new(&config.accounts);
        let state =
            crate::proxy::server::AppState::new(config.clone(), pool, None, None).expect("state");
        let mut reloaded = config;
        reloaded.paused_accounts.insert("a".into());
        let mut held = None;
        let n = reload_roster(&state, || {
            held = Some(crate::config::write_lock_is_held());
            Ok(reloaded)
        })
        .expect("reload");
        assert_eq!(n, 1);
        assert_eq!(held, Some(true), "the read runs under the lock");
        assert!(state.pool.snapshot().accounts[0].paused, "applied");
    }

    fn remote_app() -> App {
        App::new(Backend::Remote(Box::new(Remote {
            client: reqwest::Client::new(),
            base_url: "http://localhost:3456".into(),
            api_key: None,
            doc: None,
            connected: false,
            pending_pause: None,
            pending_limits: None,
            pending_pool: None,
            pending_add: None,
            pending_remove: None,
        })))
    }

    fn empty_view() -> DashboardView {
        ui::tests_support::view()
    }

    /// Draw the app's frame and keep what the mouse handler reads, as the
    /// event loop does.
    fn draw_and_adopt(app: &mut App, view: &DashboardView, w: u16, h: u16) -> Vec<String> {
        app.refresh(view);
        let (buffer, main) =
            ui::tests_support::draw_on(view, &app.chrome_at(Instant::now()), &app.screens, w, h);
        app.hits = main.hits;
        app.table_scroll = main.table_scroll;
        app.account_row = main.account_row;
        app.drawn_accounts = main.accounts;
        app.track_field(main.field_width);
        app.raw_chrome = main.raw_modal.clone().unwrap_or_default();
        if let (Some(modal), Some(raw)) = (app.raw_modal.as_mut(), main.raw_modal.as_ref()) {
            modal.scroll = modal.scroll.min(raw.max_scroll);
        }
        if let (Some(modal), Some(layout)) = (app.account_modal.as_mut(), main.account_modal) {
            adopt_modal_layout(&mut modal.state, layout);
        }
        ui::tests_support::rows_of(&buffer)
    }

    fn render_tracked(app: &mut App, view: &DashboardView, w: u16, h: u16) -> String {
        draw_and_adopt(app, view, w, h).join("\n")
    }

    fn render_app(app: &mut App, view: &DashboardView, w: u16, h: u16) -> String {
        render_tracked(app, view, w, h)
    }

    /// Accounts, with `account` selected.
    fn on_account(app: &mut App, view: &DashboardView, account: &str) -> usize {
        app.screen = Screen::Accounts;
        app.picked = Some(account.into());
        app.refresh(view);
        app.screens.accounts.cursor.at
    }

    fn keys(app: &mut App, view: &DashboardView, codes: &[KeyCode]) {
        for code in codes {
            app.on_key(press(*code), Some(view));
        }
    }

    fn click(app: &mut App, view: &DashboardView, x: u16, y: u16) {
        app.on_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), x, y),
            Some(view),
        );
        app.on_mouse(
            mouse(MouseEventKind::Up(MouseButton::Left), x, y),
            Some(view),
        );
    }

    /// The hidden kinds are drawn first, not in the order of their counts: a
    /// click folds the kind whose name is under the pointer.
    #[test]
    fn a_click_on_a_kind_of_log_line_folds_that_kind() {
        let mut app = remote_app();
        let view = ui::tests_support::view();
        let line = |message: &str| crate::logging::LogLine {
            level: tracing::Level::WARN,
            at: SystemTime::now(),
            target: "llmux::test".into(),
            message: message.into(),
            fields: Vec::new(),
        };
        let mut lines = vec![line("poll failed"); 3];
        lines.extend(vec![line("request finished"); 2]);
        lines.push(line("login refused"));
        app.screens.logs.before(lines);
        app.screen = Screen::Logs;
        let screen = render_app(&mut app, &view, 120, 30);
        let at = |screen: &str, name: &str| {
            let (y, row) = screen
                .lines()
                .enumerate()
                .find(|(_, row)| row.contains(" hidden  "))
                .expect("the row of kinds");
            (row.find(name).expect("its name") as u16, y as u16)
        };
        let (x, y) = at(&screen, "poll failed 3");
        assert!(at(&screen, "request finished 2").0 < x, "hidden ones first");
        click(&mut app, &view, x, y);
        let screen = render_app(&mut app, &view, 120, 30);
        let shown = at(&screen, "shown  ").0;
        assert!(at(&screen, "poll failed 3").0 < shown);
        assert!(at(&screen, "request finished 2").0 < shown);
        assert!(at(&screen, "login refused 1").0 > shown);
    }

    /// Where a target of this frame is.
    fn find(app: &App, pick: impl Fn(&ui::ClickTarget) -> bool) -> (u16, u16) {
        app.hits
            .iter()
            .find(|(_, t)| pick(t))
            .map(|(r, _)| (r.x + 1, r.y))
            .expect("drawn")
    }

    /// Five requests, the third of them failed.
    fn request_view() -> DashboardView {
        let mut view = two_account_view();
        view.completed = (1..=5)
            .rev()
            .map(|n| {
                let status = if n == 3 { 500 } else { 200 };
                let mut entry = screens::feed::tests::request(n, status, "claude-opus-5-6", "aaaa");
                if let activity::CompletedBody::Request { id, .. } = &mut entry.body {
                    *id = n;
                }
                entry
            })
            .collect();
        view
    }

    #[test]
    fn numbers_and_tab_open_screens_and_letters_do_from_home() {
        let view = request_view();
        let mut app = remote_app();
        for (key, screen) in [
            ('2', Screen::Accounts),
            ('7', Screen::Settings),
            ('3', Screen::Requests),
            ('1', Screen::Home),
        ] {
            keys(&mut app, &view, &[KeyCode::Char(key)]);
            assert_eq!(app.screen, screen, "{key}");
        }
        for (key, screen) in [
            ('a', Screen::Accounts),
            ('r', Screen::Home),
            ('R', Screen::Home),
            ('s', Screen::Requests),
            ('g', Screen::Usage),
            ('K', Screen::Usage),
            ('p', Screen::Speed),
            ('l', Screen::Logs),
            ('c', Screen::Settings),
        ] {
            keys(&mut app, &view, &[KeyCode::Char('1'), KeyCode::Char(key)]);
            assert_eq!(app.screen, screen, "{key}");
        }
        keys(&mut app, &view, &[KeyCode::Tab]);
        assert_eq!(app.screen, Screen::Home, "around the end");
        keys(&mut app, &view, &[KeyCode::BackTab]);
        assert_eq!(app.screen, Screen::Settings);
        assert!(!app.should_quit);
        keys(&mut app, &view, &[KeyCode::Char('q')]);
        assert!(app.should_quit);
    }

    /// Esc takes back one thing at a time and never quits.
    #[test]
    fn esc_undoes_one_layer_at_a_time_down_to_home() {
        let view = request_view();
        let mut app = remote_app();
        keys(&mut app, &view, &[KeyCode::Char('3'), KeyCode::Char('e')]);
        app.refresh(&view);
        keys(&mut app, &view, &[KeyCode::Char('?')]);
        assert_eq!(app.mode, Mode::Help);
        keys(&mut app, &view, &[KeyCode::Esc]);
        assert_eq!((app.mode, app.screen), (Mode::Normal, Screen::Requests));
        assert_eq!(app.screens.requests.query(), "status:err");
        keys(&mut app, &view, &[KeyCode::Esc]);
        assert_eq!(app.screens.requests.query(), "");
        keys(&mut app, &view, &[KeyCode::Esc]);
        assert_eq!(app.screen, Screen::Home);
        keys(&mut app, &view, &[KeyCode::Esc]);
        assert!(!app.should_quit && app.screen == Screen::Home);
    }

    #[test]
    fn a_filter_follows_the_typing_takes_a_paste_and_enter_keeps_it() {
        let view = request_view();
        let mut app = remote_app();
        app.refresh(&view);
        keys(&mut app, &view, &[KeyCode::Char('/')]);
        assert_eq!((app.screen, app.mode), (Screen::Requests, Mode::Filter));
        type_text(&mut app, &view, "status:e");
        assert!(app.on_paste("rr"));
        assert_eq!(app.screens.requests.len(), 1, "the failed one");
        let frame = render_app(&mut app, &view, 120, 30);
        assert!(frame.contains("1 of 5"), "{frame}");
        // Digits, q and ? are text here.
        type_text(&mut app, &view, " 7q?");
        assert_eq!((app.screen, app.should_quit), (Screen::Requests, false));
        keys(&mut app, &view, &[KeyCode::Backspace; 4]);
        keys(&mut app, &view, &[KeyCode::Enter]);
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(app.screens.requests.query(), "status:err", "kept");
        keys(&mut app, &view, &[KeyCode::Char('/'), KeyCode::Esc]);
        assert_eq!(app.screens.requests.query(), "", "dropped");
    }

    #[test]
    fn a_click_on_a_request_shows_it_and_a_second_one_opens_it() {
        let view = request_view();
        let mut app = remote_app();
        draw_and_adopt(&mut app, &view, 160, 40);
        // Home lists the newest first: the second row is request 4.
        let (x, y) = find(&app, |t| matches!(t, ui::ClickTarget::Latest(_)));
        click(&mut app, &view, x, y + 1);
        assert_eq!(app.screen, Screen::Requests);
        let frame = render_app(&mut app, &view, 160, 40);
        assert!(frame.contains("Request 4"), "its details:\n{frame}");
        let (x, y) = find(&app, |t| *t == ui::ClickTarget::ListRow(2));
        click(&mut app, &view, x, y);
        assert!(app.raw_modal.is_none(), "selected first");
        draw_and_adopt(&mut app, &view, 160, 40);
        click(&mut app, &view, x, y);
        let modal = app.raw_modal.as_ref().expect("opened");
        assert_eq!(modal.id, 3);
        assert_eq!(app.pending_raw.as_ref().map(|r| r.id), Some(3));
    }

    /// The selection is the account, not the row: another order, a new
    /// neighbour, and the open card is still about it; when it leaves the
    /// pool the card goes with it instead of naming who took the row.
    #[test]
    fn the_selection_stays_with_its_account() {
        let mut view = two_account_view();
        let mut app = remote_app();
        let at = on_account(&mut app, &view, "claude:b@x.com");
        assert_eq!(at, 1);
        keys(&mut app, &view, &[KeyCode::Char('r')]);
        assert_eq!(app.mode, Mode::ConfirmRemove { idx: 1 });
        let mut first = view.snapshot.accounts[0].clone();
        first.id.0 = "claude:aa@x.com".into();
        view.snapshot.accounts.insert(0, first);
        app.refresh(&view);
        assert_eq!(app.mode, Mode::ConfirmRemove { idx: 2 }, "moved along");
        let frame = render_app(&mut app, &view, 120, 30);
        assert!(frame.contains("Remove claude:b@x.com?"), "{frame}");

        view.snapshot
            .accounts
            .retain(|a| a.id.0 != "claude:b@x.com");
        app.refresh(&view);
        assert_eq!(app.mode, Mode::Normal, "nothing left to ask about");
        keys(&mut app, &view, &[KeyCode::Char('y')]);
        assert_eq!(app.take_pending_remove(), None);
        assert!(app
            .status_line()
            .is_some_and(|s| s.contains("b@x.com is gone")));
    }

    /// The order by next use changes with the clock alone. A question acts on
    /// the account it names, whatever the order is by the time of the yes.
    #[test]
    fn a_yes_is_for_the_account_that_was_named() {
        let mut view = two_account_view();
        let back = SystemTime::now() + Duration::from_millis(400);
        view.snapshot.accounts[0].cooldown_until = Some(back);
        let mut app = remote_app();
        app.account_sort = triage::AccountSort::Next;
        let order = |at| view.display_order(triage::AccountSort::Next, at);
        assert_ne!(
            order(back - Duration::from_millis(300)),
            order(back + Duration::from_millis(1)),
            "the rows change places when the wait ends"
        );
        let idx = on_account(&mut app, &view, "claude:b@x.com");
        app.mode = Mode::ConfirmRemove { idx };
        std::thread::sleep(Duration::from_millis(450));
        app.on_key_confirm_remove(KeyCode::Char('y'), idx, Some(&view));
        assert_eq!(app.take_pending_remove(), Some("claude:b@x.com".into()));
    }

    /// Enter on a risky setting and the `y` typed right behind it: the `y`
    /// stays in the queue until the question has been drawn, and answers it
    /// then.
    #[test]
    fn a_key_typed_ahead_waits_for_the_question_to_be_drawn() {
        let mut app = remote_app();
        with_settings(&mut app);
        app.screen = Screen::Settings;
        app.screens.settings.select("routing.enabled");
        let key = |c| Event::Key(press(KeyCode::Char(c)));
        let mut queue = std::collections::VecDeque::from([key('y'), key('x')]);
        let view = &mut Some(Some(empty_view()));
        drain(&mut app, Event::Key(press(KeyCode::Enter)), view, || {
            Ok(queue.pop_front())
        })
        .expect("drained");
        assert!(app.asks(), "the question is open");
        assert_eq!(app.sent, None, "and not answered");
        assert_eq!(queue.len(), 2, "what was typed ahead waits");
        // The next turn of the loop, after a frame.
        let first = queue.pop_front().expect("the y");
        drain(&mut app, first, view, || Ok(queue.pop_front())).expect("drained");
        assert_eq!(
            app.sent.as_ref().map(|s| s.0.as_str()),
            Some("routing.enabled")
        );
        assert!(queue.is_empty());
    }

    /// Typed-ahead keys stop at a question: it is drawn before it is
    /// answered.
    #[test]
    fn a_question_is_known_as_one() {
        let view = control_view();
        let mut app = remote_app();
        assert!(!app.asks());
        for key in ['r', 'R'] {
            on_account(&mut app, &view, "codex:c@x.com");
            app.on_key_accounts(KeyCode::Char(key), Some(&view));
            assert!(app.asks(), "{key}");
            app.mode = Mode::Normal;
        }
        with_settings(&mut app);
        app.screen = Screen::Settings;
        app.screens.settings.select("routing.enabled");
        keys(&mut app, &view, &[KeyCode::Enter]);
        assert!(app.asks(), "a change that can cut off traffic");
    }

    /// A click means the account that was drawn under the pointer, also when
    /// the rows have moved since; one that left is not clicked at all.
    #[test]
    fn a_click_means_the_account_that_was_drawn_there() {
        let mut view = two_account_view();
        let mut app = remote_app();
        app.screen = Screen::Accounts;
        draw_and_adopt(&mut app, &view, 160, 40);
        let (x, y) = find(&app, |t| *t == ui::ClickTarget::AccountRow(1));
        let mut first = view.snapshot.accounts[0].clone();
        first.id.0 = "claude:aa@x.com".into();
        view.snapshot.accounts.insert(0, first);
        app.refresh(&view);
        let right = mouse(MouseEventKind::Down(MouseButton::Right), x, y);
        app.on_mouse(right, Some(&view));
        assert_eq!(app.picked.as_deref(), Some("claude:b@x.com"));
        assert_eq!(app.mode, Mode::ContextMenu { idx: 2, item: 0 });

        app.mode = Mode::Normal;
        app.pick(0, Some(&view));
        view.snapshot
            .accounts
            .retain(|a| a.id.0 != "claude:b@x.com");
        app.on_mouse(right, Some(&view));
        assert_eq!(app.mode, Mode::Normal);
    }

    #[test]
    fn enter_opens_the_accounts_menu_and_it_does_what_the_keys_do() {
        let view = two_account_view();
        let mut app = remote_app();
        on_account(&mut app, &view, "claude:b@x.com");
        draw_and_adopt(&mut app, &view, 160, 40);
        keys(&mut app, &view, &[KeyCode::Enter]);
        assert!(matches!(app.mode, Mode::ContextMenu { idx: 1, item: 0 }));
        let frame = render_app(&mut app, &view, 160, 40);
        for entry in ["Use it next", "Pause", "Limits", "Only for", "Remove"] {
            assert!(frame.contains(entry), "{entry}:\n{frame}");
        }
        // The key of an entry runs it from the menu too.
        keys(&mut app, &view, &[KeyCode::Char('p')]);
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(
            app.take_pending_pause(),
            Some(("claude:b@x.com".into(), true))
        );
        // Enter on the first one uses the account next.
        keys(&mut app, &view, &[KeyCode::Enter, KeyCode::Enter]);
        assert_eq!(
            app.take_pending_control(),
            Some(ControlOp::Switch {
                account: "claude:b@x.com".into()
            })
        );
    }

    #[test]
    fn a_click_selects_an_account_and_the_right_button_opens_its_menu() {
        let view = two_account_view();
        let mut app = remote_app();
        draw_and_adopt(&mut app, &view, 160, 40);
        let (x, y) = find(&app, |t| *t == ui::ClickTarget::AccountRow(1));
        click(&mut app, &view, x, y);
        assert_eq!(app.screen, Screen::Accounts, "from Home");
        assert_eq!(app.picked.as_deref(), Some("claude:b@x.com"));
        draw_and_adopt(&mut app, &view, 160, 40);
        let (x, y) = find(&app, |t| *t == ui::ClickTarget::AccountRow(0));
        app.on_mouse(
            mouse(MouseEventKind::Down(MouseButton::Right), x, y),
            Some(&view),
        );
        assert_eq!(app.mode, Mode::ContextMenu { idx: 0, item: 0 });
        assert_eq!(app.picked.as_deref(), Some("claude:a@x.com"));
        draw_and_adopt(&mut app, &view, 160, 40);
        // A click beside it closes it and does nothing else.
        click(&mut app, &view, 150, 30);
        assert_eq!((app.mode, app.screen), (Mode::Normal, Screen::Accounts));
    }

    #[test]
    fn the_palette_does_what_it_names() {
        let view = request_view();
        let mut app = remote_app();
        app.refresh(&view);
        let run = |app: &mut App, text: &str| {
            keys(app, &view, &[KeyCode::Char(':')]);
            type_text(app, &view, text);
            keys(app, &view, &[KeyCode::Enter]);
            assert_eq!(app.mode, Mode::Normal, "{text}");
        };
        run(&mut app, "failed");
        assert_eq!(app.screens.requests.query(), "status:err");
        run(&mut app, "client key");
        assert_eq!((app.screen, app.screens.usage.by), (Screen::Usage, By::Key));
        assert!(
            app.take_pending_keys().is_some(),
            "and asks for its numbers"
        );
        run(&mut app, "codex effort");
        assert_eq!(app.screen, Screen::Settings);
        assert_eq!(
            app.screens.settings.selected().map(|s| s.key),
            Some("codex.reasoning_effort")
        );
        // Its list opens as soon as its value is known.
        assert_eq!(app.mode, Mode::Normal);
        with_settings(&mut app);
        assert_eq!(app.mode, Mode::Setting);
        keys(&mut app, &view, &[KeyCode::Esc]);
        // A switch is only selected: one more Enter flips it.
        run(&mut app, "codex fast");
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(app.sent, None);
        run(&mut app, "quit");
        assert!(app.should_quit);
    }

    fn with_settings(app: &mut App) {
        let config = crate::config::Config::default();
        app.apply_load(Load::Settings(Ok(crate::settings::page(
            &config, &config, None,
        ))));
    }

    #[test]
    fn a_setting_is_changed_on_the_screen_and_says_what_became_of_it() {
        let view = empty_view();
        let mut app = remote_app();
        with_settings(&mut app);
        app.screen = Screen::Settings;
        app.screens.settings.select("codex.fast");
        keys(&mut app, &view, &[KeyCode::Char(' ')]);
        assert_eq!(app.sent, Some(("codex.fast".into(), true.into())));
        assert_eq!(app.mode, Mode::Normal, "a switch needs no card");
        app.apply_load(Load::Set(Ok(crate::settings::SetAck {
            key: "codex.fast".into(),
            value: true.into(),
            applied: true,
        })));
        assert_eq!(app.status_line(), Some("Fast mode: on"));

        // A typed value: checked, corrected, sent.
        app.screens.settings.select("scheduler.seven_day_max");
        keys(&mut app, &view, &[KeyCode::Enter]);
        assert_eq!((app.mode, app.field.text()), (Mode::Setting, "99%"));
        keys(&mut app, &view, &[KeyCode::Backspace; 3]);
        type_text(&mut app, &view, "400");
        keys(&mut app, &view, &[KeyCode::Enter]);
        let frame = render_app(&mut app, &view, 120, 30);
        assert!(frame.contains("100%"), "says what it takes:\n{frame}");
        keys(&mut app, &view, &[KeyCode::Backspace; 3]);
        type_text(&mut app, &view, "95");
        keys(&mut app, &view, &[KeyCode::Enter]);
        assert_eq!(
            app.sent,
            Some(("scheduler.seven_day_max".into(), 0.95.into()))
        );
        assert_eq!((app.mode, app.field.text()), (Mode::Normal, ""));

        // One that waits for a restart says so; one refused says why.
        app.apply_load(Load::Set(Ok(crate::settings::SetAck {
            key: "proxy.port".into(),
            value: 4000.into(),
            applied: false,
        })));
        assert_eq!(app.status_line(), Some("Port: 4000 after `llmux restart`"));
        app.apply_load(Load::Set(Err("read-only in demo mode".into())));
        assert_eq!(
            app.status_line(),
            Some("Not changed: read-only in demo mode")
        );
    }

    #[test]
    fn a_risky_setting_asks_and_a_click_answers() {
        let view = empty_view();
        let mut app = remote_app();
        with_settings(&mut app);
        app.screen = Screen::Settings;
        app.screens.settings.select("routing.enabled");
        for (answer, sent) in [
            (1usize, None),
            (0, Some(("routing.enabled".into(), false.into()))),
        ] {
            keys(&mut app, &view, &[KeyCode::Enter]);
            assert_eq!(app.mode, Mode::Setting);
            draw_and_adopt(&mut app, &view, 120, 30);
            let (x, y) = find(&app, |t| *t == ui::ClickTarget::EditOption(answer));
            click(&mut app, &view, x, y);
            assert_eq!((app.mode, &app.sent), (Mode::Normal, &sent));
        }
    }

    #[test]
    fn a_log_line_leads_to_its_request() {
        let view = request_view();
        let mut app = remote_app();
        app.refresh(&view);
        app.screen = Screen::Logs;
        app.apply_load(Load::LogFile(vec![crate::logging::LogLine {
            level: tracing::Level::WARN,
            at: view.completed[2].at,
            target: "llmux::proxy::forward".into(),
            message: "retrying".into(),
            fields: vec![("id".into(), "3".into())],
        }]));
        keys(&mut app, &view, &[KeyCode::Enter]);
        assert_eq!(app.screen, Screen::Requests);
        let id = app
            .screens
            .requests
            .selected(&app.screens.feed)
            .map(|i| match &i.entry.body {
                activity::CompletedBody::Request { id, .. } => *id,
                activity::CompletedBody::Note { .. } => 0,
            });
        assert_eq!(id, Some(3));
    }

    #[test]
    fn older_requests_come_from_this_machines_file_only() {
        let mut app = remote_app();
        let mut view = empty_view();
        // A loopback address with a daemon that is not here: a tunnel.
        view.config_path = Some("/no/such/llmux.json".into());
        app.refresh(&view);
        assert!(!app.on_this_machine());
        view.config_path = std::env::current_exe()
            .ok()
            .map(|p| p.display().to_string());
        view.pid = std::process::id();
        app.refresh(&view);
        assert!(app.on_this_machine());
        if let Backend::Remote(remote) = &mut app.backend {
            remote.base_url = "http://studio.example:3456".into();
        }
        app.read_back();
        assert!(
            app.screens.requests.trouble.is_some(),
            "says where they are"
        );
        assert!(!app.screens.requests.reading);
        for (url, host) in [
            ("http://studio.example:3456", "studio.example"),
            ("http://[::1]:3456", "::1"),
            ("http://127.0.0.1:3456/x", "127.0.0.1"),
            ("http://::1", "::1"),
        ] {
            assert_eq!(host_of(url), host);
            assert_eq!(base_url_is_loopback(url), host != "studio.example", "{url}");
        }
    }

    #[test]
    fn the_wheel_and_the_scrollbar_move_the_open_list() {
        let mut view = two_account_view();
        view.completed = (1..=100)
            .rev()
            .map(|n| screens::feed::tests::request(n, 200, "claude-opus-5-6", "s"))
            .collect();
        let mut app = remote_app();
        app.screen = Screen::Requests;
        draw_and_adopt(&mut app, &view, 120, 30);
        app.on_mouse(mouse(MouseEventKind::ScrollDown, 10, 12), Some(&view));
        draw_and_adopt(&mut app, &view, 120, 30);
        assert_eq!(app.table_scroll.map(|b| b.pos.top), Some(3));
        let bar = app.table_scroll.expect("overflows");
        let bottom = bar.track.bottom() - 1;
        app.on_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), bar.track.x, bottom),
            Some(&view),
        );
        app.on_mouse(
            mouse(MouseEventKind::Drag(MouseButton::Left), bar.track.x, bottom),
            Some(&view),
        );
        app.on_mouse(
            mouse(MouseEventKind::Up(MouseButton::Left), 1, 1),
            Some(&view),
        );
        draw_and_adopt(&mut app, &view, 120, 30);
        let pos = app.table_scroll.expect("still").pos;
        assert_eq!(pos.top, pos.max, "the end of the list");
        assert!(app.screens.requests.cursor.at >= pos.top, "in view");
    }

    /// Opening Accounts reads the reset credits when the count is old, in
    /// silence; a paused account or one with a dead login is no reason to.
    #[test]
    fn opening_accounts_reads_old_credit_counts_without_a_word() {
        let mut view = control_view();
        let mut app = remote_app();
        keys(&mut app, &view, &[KeyCode::Char('2')]);
        assert_eq!(
            app.take_pending_control(),
            Some(ControlOp::Refresh { account: None })
        );
        assert!(app.quiet_refresh && app.status_line().is_none());
        app.refresh_all_inflight = true;
        app.control_finished(
            true,
            ControlResult {
                message: StatusMsg::fail("one failed"),
                hold: None,
                resolved: None,
            },
        );
        assert_eq!(app.status_line(), None, "nobody asked");
        for account in &mut view.snapshot.accounts {
            account.paused = true;
        }
        keys(&mut app, &view, &[KeyCode::Char('1'), KeyCode::Char('2')]);
        assert_eq!(app.take_pending_control(), None);
        keys(&mut app, &view, &[KeyCode::Char('f')]);
        assert!(app.take_pending_control().is_some(), "f always asks");
        assert!(app.status_line().is_some());
    }

    /// `LLMUX_AMBIGUOUS_WIDE=1` turns the ASCII rules on; unset, empty,
    /// `0` or any other value leaves the box-drawn rules.
    #[test]
    fn ambiguous_wide_is_on_only_for_1() {
        use std::ffi::OsStr;
        let on = super::ambiguous_wide_from;
        assert!(on(Some(OsStr::new("1"))));
        for off in ["", "0", "true", " 1"] {
            assert!(!on(Some(OsStr::new(off))), "{off:?}");
        }
        assert!(!on(None));
    }

    #[test]
    fn parse_limits_input_covers_percent_fraction_partial_and_clear() {
        let p = super::parse_limits_input;
        let l = p("98,97").unwrap();
        assert_eq!(l.seven_day_max, Some(0.98));
        assert_eq!(l.fable_weekly_max, Some(0.97));
        // Fractions work too; positions may be skipped.
        let l = p("0.5").unwrap();
        assert_eq!(l.seven_day_max, Some(0.5));
        assert_eq!(l.fable_weekly_max, None);
        let l = p(",97").unwrap();
        assert_eq!(l.seven_day_max, None);
        assert_eq!(l.fable_weekly_max, Some(0.97));
        // Empty = clear all overrides.
        assert!(p("").unwrap().is_empty());
        assert!(p("  ").unwrap().is_empty());
        // Errors: junk, out of range, too many (the retired 5h slot is gone,
        // so an old three-value `5h,7d,fbl` entry is refused, not misread).
        assert!(p("abc").is_err());
        assert!(p("0").is_err());
        assert!(p("101").is_err());
        assert!(p("90,98,98").is_err());
    }

    use super::*;

    #[test]
    fn new_login_picker_moves_and_enter_queues_chosen_provider() {
        let mut app = remote_app();
        // Enter the picker (bypassing the env-dependent browser check).
        app.mode = Mode::NewLogin { idx: 0 };

        // Down moves to the Codex row.
        app.on_key_new_login(KeyCode::Down, 0);
        assert_eq!(app.mode, Mode::NewLogin { idx: 1 });

        // Enter queues that provider for the event loop and returns to Normal.
        app.on_key_new_login(KeyCode::Enter, 1);
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(app.take_pending_login(), Some(LoginKind::Codex));
        // Drained exactly once.
        assert_eq!(app.take_pending_login(), None);
    }

    #[test]
    fn new_login_picker_enter_on_first_row_picks_anthropic() {
        let mut app = remote_app();
        app.mode = Mode::NewLogin { idx: 0 };
        app.on_key_new_login(KeyCode::Enter, 0);
        assert_eq!(app.take_pending_login(), Some(LoginKind::Anthropic));
    }

    #[test]
    fn new_login_picker_esc_cancels_without_queueing() {
        let mut app = remote_app();
        app.mode = Mode::NewLogin { idx: 1 };
        app.on_key_new_login(KeyCode::Esc, 1);
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(app.take_pending_login(), None, "cancel queues nothing");
    }

    #[test]
    fn new_login_picker_up_clamps_at_top() {
        let mut app = remote_app();
        app.mode = Mode::NewLogin { idx: 0 };
        app.on_key_new_login(KeyCode::Up, 0);
        assert_eq!(app.mode, Mode::NewLogin { idx: 0 });
    }

    /// Down stops on the LAST provider row, so the picker can never queue an
    /// out-of-range `LoginKind::ALL` index (which would panic on Enter).
    #[test]
    fn new_login_picker_down_clamps_at_last_row() {
        let mut app = remote_app();
        let last = LoginKind::ALL.len() - 1;
        app.mode = Mode::NewLogin { idx: last };
        app.on_key_new_login(KeyCode::Down, last);
        assert_eq!(app.mode, Mode::NewLogin { idx: last });
        assert_eq!(
            last, 4,
            "picker rows: anthropic, codex, grok, openrouter, gemini"
        );
    }

    /// Rows 2–4 are the providers added alongside Claude/Codex: Enter on
    /// each queues THAT provider, so the picker order and `ALL` cannot drift.
    #[test]
    fn new_login_picker_enter_queues_grok_openrouter_and_gemini_rows() {
        let mut app = remote_app();
        app.mode = Mode::NewLogin { idx: 2 };
        app.on_key_new_login(KeyCode::Enter, 2);
        assert_eq!(app.take_pending_login(), Some(LoginKind::Grok));

        app.mode = Mode::NewLogin { idx: 3 };
        app.on_key_new_login(KeyCode::Enter, 3);
        assert_eq!(app.take_pending_login(), Some(LoginKind::OpenRouter));

        app.mode = Mode::NewLogin { idx: 4 };
        app.on_key_new_login(KeyCode::Enter, 4);
        assert_eq!(app.take_pending_login(), Some(LoginKind::Gemini));
    }

    /// The picker is a select list: a digit picks its provider at once, and
    /// any key that is not a picker key still cancels.
    #[test]
    fn new_login_picker_digits_pick_and_other_keys_cancel() {
        let mut app = remote_app();
        app.mode = Mode::NewLogin { idx: 0 };
        app.on_key_new_login(KeyCode::Char('4'), 0);
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(app.take_pending_login(), Some(LoginKind::OpenRouter));

        app.mode = Mode::NewLogin { idx: 2 };
        app.on_key_new_login(KeyCode::Char('j'), 2);
        assert_eq!(app.mode, Mode::NewLogin { idx: 3 }, "j moves down");
        app.on_key_new_login(KeyCode::End, 3);
        assert_eq!(app.mode, Mode::NewLogin { idx: 4 }, "End: last provider");
        app.on_key_new_login(KeyCode::Char('x'), 4);
        assert_eq!(app.mode, Mode::Normal, "any other key cancels");
        assert_eq!(app.take_pending_login(), None);
    }

    #[test]
    fn headless_fallback_names_llmux_login_per_mode() {
        // Attached: point the operator at the daemon host.
        let remote = headless_login_hint(true);
        assert!(remote.contains("llmux login"), "{remote}");
        assert!(remote.contains("daemon host"), "{remote}");
        // Local: this host.
        let local = headless_login_hint(false);
        assert!(local.contains("llmux login"), "{local}");
        assert!(local.contains("this host"), "{local}");
    }

    /// Every picker row names its provider distinctly — the label is the only
    /// thing the operator reads before Enter starts an irreversible browser
    /// flow, so no two rows may look alike.
    #[test]
    fn login_kind_labels_distinguish_providers() {
        assert!(LoginKind::Anthropic.label().contains("Anthropic"));
        assert!(LoginKind::Codex.label().contains("Codex"));
        assert!(LoginKind::Grok.label().contains("Grok"));
        assert!(LoginKind::OpenRouter.label().contains("OpenRouter"));
        assert!(LoginKind::Gemini.label().contains("Gemini"));
        assert_eq!(LoginKind::ALL.len(), 5);
        let labels: std::collections::BTreeSet<&str> =
            LoginKind::ALL.iter().map(|k| k.label()).collect();
        assert_eq!(labels.len(), LoginKind::ALL.len(), "labels are unique");
    }

    /// Two accounts, so a click on display row 1 has a real id to resolve to.
    fn two_account_view() -> DashboardView {
        use crate::routing::BackendGroup;
        use crate::scheduler::{AccountId, AccountSnapshot};
        let acct = |name: &str| AccountSnapshot {
            id: AccountId(name.into()),
            healthy: true,
            auth_failure_status: None,
            auth_failure: None,
            login_expires_at_ms: None,
            credential_kind: "oauth",
            group: BackendGroup::Claude,
            pool: crate::scheduler::PoolId::shared(),
            lend_until: None,
            seven_day: None,
            scoped_limits: Vec::new(),
            scoped_cooldowns: Vec::new(),
            cooldown_until: None,
            cooldown_source: None,
            in_flight: 0,
            token_expires_at_ms: None,
            last_refresh_ms: None,
            paused: false,
            limits: crate::config::AccountLimits::default(),
        };
        let mut view = empty_view();
        view.snapshot.accounts = vec![acct("claude:a@x.com"), acct("claude:b@x.com")];
        view
    }

    /// Review of #234: the mouse wiring of the twolab-tui modal — a click on
    /// `esc close` closes the account modal, a click on the scrollbar track
    /// jumps the body there, and a click outside the popup is swallowed
    /// without closing it.
    #[test]
    fn account_modal_close_button_and_scrollbar_take_clicks() {
        use crossterm::event::MouseEventKind;
        let view = two_account_view();
        let rect = |x, y, width, height| ratatui::layout::Rect {
            x,
            y,
            width,
            height,
        };
        let open = |app: &mut App| {
            let mut modal = AccountModal::new("claude:a@x.com".into());
            // What a frame drew: 60 body rows through a 20-row view, a
            // 20-row track at column 70 and `esc close` on the top border.
            modal.state.layout.outer = rect(10, 2, 62, 23);
            modal.state.layout.pos = ScrollPos::of(60, 20, 0);
            modal.state.layout.track = Some(rect(70, 4, 1, 20));
            modal.state.layout.close = Some(rect(60, 2, 9, 1));
            ui::push_modal(&mut app.hits, rect(0, 0, 80, 26), &modal.state.layout);
            app.account_modal = Some(modal);
        };
        let click = |col, row| mouse(MouseEventKind::Down(MouseButton::Left), col, row);

        let mut app = remote_app();
        open(&mut app);
        assert!(
            app.on_mouse(click(1, 1), Some(&view)),
            "an outside click is swallowed"
        );
        assert!(app.account_modal.is_some(), "and does not close the modal");

        assert!(app.on_mouse(click(70, 23), Some(&view)));
        let scrolled = app.account_modal.as_ref().unwrap().state.scroll;
        assert!(
            scrolled > 0,
            "a click low on the track scrolls down ({scrolled})"
        );

        assert!(app.on_mouse(click(62, 2), Some(&view)));
        assert!(app.account_modal.is_none(), "`esc close` closes the modal");
    }

    /// .prd/19 rule 6: while the modal is open every key and click beneath it
    /// is swallowed — `q` closes the modal instead of quitting, a row click
    /// neither re-pins nor opens a menu, and Esc closes.
    #[test]
    fn account_modal_swallows_keys_and_clicks() {
        use crossterm::event::{MouseEvent, MouseEventKind};
        let view = two_account_view();
        let open = |app: &mut App| {
            let mut modal = AccountModal::new("claude:a@x.com".into());
            // What a frame drew: 60 body rows through a 20-row view.
            modal.state.layout.pos = ScrollPos::of(60, 20, 0);
            app.account_modal = Some(modal);
        };
        let mut app = remote_app();
        app.hits.push(
            ratatui::layout::Rect {
                x: 0,
                y: 6,
                width: 80,
                height: 1,
            },
            ui::ClickTarget::AccountRow(1),
        );
        open(&mut app);
        // `q` never reaches the quit handler beneath the modal.
        app.on_key(press(KeyCode::Char('q')), Some(&view));
        assert!(!app.should_quit, "q does not quit while the modal is open");
        assert!(app.account_modal.is_none(), "q closes the modal itself");

        open(&mut app);
        // An unbound key is swallowed: MAIN's activity scroll must not move.
        app.on_key(press(KeyCode::Char('x')), Some(&view));
        assert_eq!(app.screen, Screen::Home, "keys don't leak beneath");
        assert!(app.account_modal.is_some());
        // Arrows scroll the modal, PgDn pages it by its own height.
        app.on_key(press(KeyCode::Down), Some(&view));
        assert_eq!(app.account_modal.as_ref().unwrap().state.scroll, 1);
        app.on_key(press(KeyCode::PageDown), Some(&view));
        assert_eq!(app.account_modal.as_ref().unwrap().state.scroll, 1 + 20);

        // A left-click on a row is consumed: the pin does not move, no menu
        // opens, the mode stays Normal.
        let lclick = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 10,
            row: 6,
            modifiers: KeyModifiers::NONE,
        };
        assert!(
            app.on_mouse(lclick, Some(&view)),
            "the modal eats the click"
        );
        assert_eq!(
            app.account_modal.as_ref().map(|m| m.account.as_str()),
            Some("claude:a@x.com"),
            "the click did not re-pin the modal"
        );
        assert_eq!(app.mode, Mode::Normal);
        // The wheel scrolls it instead of the activity panel.
        let before = app.account_modal.as_ref().unwrap().state.scroll;
        app.on_mouse(mouse(MouseEventKind::ScrollDown, 10, 6), Some(&view));
        assert_eq!(app.account_modal.as_ref().unwrap().state.scroll, before + 3);

        app.on_key(press(KeyCode::Esc), Some(&view));
        assert!(app.account_modal.is_none(), "esc closes the modal");
    }

    /// One-shot HTTP responder for the attach settings round-trip tests:
    /// binds an ephemeral loopback port, answers the first request with the
    /// canned status+body, then closes. Small enough to not need a mock crate.
    async fn one_shot_settings_daemon(status_line: &'static str, body: &'static str) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 8192];
                let _ = sock.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 {status_line}\r\ncontent-type: application/json\r\n\
                     content-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });
        format!("http://{addr}")
    }

    /// Copy mode (`v`): MAIN or an overlay hands the mouse to the terminal;
    /// every key but `v` / Esc is swallowed (nothing quits, opens or
    /// scrolls under the selection), `v` or Esc takes the mouse back where
    /// it was, a field being typed in gets the `v` instead, and Ctrl-C
    /// still quits.
    #[test]
    fn v_releases_the_mouse_into_copy_mode_and_v_or_esc_take_it_back() {
        let mut app = remote_app();
        app.on_key(press(KeyCode::Char('v')), None);
        assert!(
            app.copy_mode && app.chrome_at(Instant::now()).copy_mode,
            "the banner draws"
        );
        for code in [
            KeyCode::Char('q'),
            KeyCode::Char('a'),
            KeyCode::Char('l'),
            KeyCode::Up,
        ] {
            app.on_key(press(code), None);
        }
        assert!(app.copy_mode, "still in copy mode");
        assert!(!app.should_quit, "q swallowed");
        assert_eq!(app.screen, Screen::Home, "a / l swallowed");
        app.on_key(press(KeyCode::Char('v')), None);
        assert!(!app.copy_mode, "v takes the mouse back");

        app.on_key(press(KeyCode::Char('l')), None);
        app.on_key(press(KeyCode::Char('v')), None);
        assert!(app.copy_mode, "from an overlay too");
        app.on_key(press(KeyCode::Esc), None);
        assert!(!app.copy_mode, "Esc takes the mouse back");
        assert_eq!(app.screen, Screen::Logs, "Esc left copy mode, not Logs");

        app.screen = Screen::Accounts;
        app.mode = Mode::AddKey;
        app.on_key(press(KeyCode::Char('v')), None);
        assert!(!app.copy_mode, "a typed v is text");
        assert_eq!(app.field.text(), "v");

        app.mode = Mode::Normal;
        app.on_key(press(KeyCode::Char('v')), None);
        app.on_key(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            None,
        );
        assert!(app.should_quit, "Ctrl-C quits from copy mode");
    }

    /// Copy mode over a modal (docs: "or over a modal"): the modal is where
    /// the text worth selecting is, an account's last error. `v` releases the mouse with the modal still open; while copy
    /// mode is on the modal's keys are held like every other key (the
    /// selection must not scroll away); the first `Esc` takes the mouse
    /// back, the next one closes the modal.
    #[test]
    fn copy_mode_over_a_modal_keeps_it_open_and_esc_leaves_copy_mode_first() {
        let mut app = remote_app();
        app.account_modal = Some(AccountModal::new("claude:a@x.com".into()));
        app.account_modal.as_mut().unwrap().state.layout.pos = ScrollPos::of(40, 12, 0);
        app.on_key(press(KeyCode::Char('v')), None);
        assert!(app.copy_mode, "v over the modal releases the mouse");
        assert!(app.account_modal.is_some(), "the modal stays under it");
        for code in [KeyCode::Down, KeyCode::Char('q'), KeyCode::Enter] {
            app.on_key(press(code), None);
        }
        assert_eq!(
            app.account_modal.as_ref().map(|m| m.state.scroll),
            Some(0),
            "the selection does not scroll away; q/Enter do not close it"
        );
        assert!(!app.should_quit);
        app.on_key(press(KeyCode::Esc), None);
        assert!(!app.copy_mode, "the first Esc takes the mouse back");
        assert!(app.account_modal.is_some(), "and leaves the modal open");
        app.on_key(press(KeyCode::Esc), None);
        assert!(app.account_modal.is_none(), "the next Esc closes the modal");
    }

    /// A toast up while copy mode holds the screen is not used up unseen:
    /// the dashboard's clock stands still from the `v` to the way back, so
    /// a failure card (8 s) is still there after a minute of selecting —
    /// and gone a minute later without copy mode.
    #[test]
    fn copy_mode_stops_the_clock_so_a_toast_outlives_the_hold() {
        let mut app = remote_app();
        let started = app.started;
        let at = |secs| started + Duration::from_secs(secs);
        let (on, off, after) = (at(1), at(61), at(63));
        let lines = vec!["claude:a2@x.com: upstream 502".to_string()];
        app.set_status(StatusMsg::fail("refresh: 1 ok, 1 FAILED").with_lines(lines));
        let shown = |app: &App, now: Instant| {
            let chrome = app.chrome_at(now);
            chrome.toasts.visible(chrome.clock).len()
        };
        assert_eq!(shown(&app, after), 0, "unheld, the card is gone by then");
        app.set_copy_mode(true, on);
        assert_eq!(app.clock_at(at(30)), Duration::from_secs(1), "it stands");
        app.set_copy_mode(false, off);
        assert_eq!(app.clock_at(after), Duration::from_secs(3));
        assert_eq!(shown(&app, after), 1, "the card outlived the hold");
        // A second hold adds to the first.
        app.set_copy_mode(true, at(64));
        app.set_copy_mode(false, at(70));
        assert_eq!(app.clock_at(at(70)), Duration::from_secs(4));
        assert_eq!(shown(&app, at(80)), 0, "and runs out on the clock");
        // The `v` key turns the clock off and on with copy mode.
        app.on_key(press(KeyCode::Char('v')), None);
        assert!(app.copy_mode && app.copy_since.is_some());
        app.on_key(press(KeyCode::Esc), None);
        assert!(!app.copy_mode && app.copy_since.is_none());
    }

    /// Copy mode holds the frame still while it stays on: the render tick
    /// and background deliveries draw nothing, a key it swallows asks for no
    /// frame, a resize still draws, and entering and leaving draw.
    #[test]
    fn copy_mode_holds_the_frame_still_until_it_is_left() {
        assert!(
            frame_due(true, false, false, false),
            "normally the tick draws"
        );
        assert!(
            frame_due(true, false, true, true),
            "entering draws the banner"
        );
        assert!(!frame_due(true, true, true, false), "the tick waits");
        assert!(frame_due(true, true, true, true), "a resize draws");
        assert!(frame_due(true, true, false, true), "leaving draws");
        assert!(!frame_due(false, false, false, true), "nothing asked");

        let mut app = remote_app();
        app.copy_mode = true;
        let (mut view, mut dirty) = (Some(None), false);
        apply_event(
            &mut app,
            Event::Key(press(KeyCode::Down)),
            &mut view,
            &mut dirty,
        );
        assert!(!dirty, "a swallowed key asks for no frame");
        apply_event(&mut app, Event::Resize(80, 24), &mut view, &mut dirty);
        assert!(dirty, "a resize does");
        dirty = false;
        apply_event(
            &mut app,
            Event::Key(press(KeyCode::Esc)),
            &mut view,
            &mut dirty,
        );
        assert!(dirty && !app.copy_mode, "leaving does");
    }

    /// Mouse events already queued behind the `v` in the same input drain
    /// (the terminal sent them before it saw capture go off) are swallowed:
    /// a click on an account opens nothing, the wheel scrolls nothing,
    /// and neither asks for a frame.
    #[test]
    fn copy_mode_swallows_the_mouse_events_queued_behind_the_v() {
        let view = control_view();
        let mut app = remote_app();
        draw_and_adopt(&mut app, &view, 179, 43);
        let (row, _) = app
            .hits
            .iter()
            .find(|(_, t)| matches!(t, ui::ClickTarget::AccountRow(_)))
            .expect("an accounts row is drawn");
        let (x, y) = (row.x + 1, row.y);
        let (mut drain, mut dirty) = (Some(Some(control_view())), false);
        apply_event(
            &mut app,
            Event::Key(press(KeyCode::Char('v'))),
            &mut drain,
            &mut dirty,
        );
        assert!(app.copy_mode);
        dirty = false;
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
            MouseEventKind::Down(MouseButton::Right),
            MouseEventKind::ScrollUp,
            MouseEventKind::ScrollDown,
        ] {
            apply_event(
                &mut app,
                Event::Mouse(mouse(kind, x, y)),
                &mut drain,
                &mut dirty,
            );
        }
        assert_eq!(app.screen, Screen::Home, "nothing opened");
        assert_eq!(app.mode, Mode::Normal, "no menu opened");
        assert!(!dirty, "and no frame is asked for");
        // Back out of copy mode, the same click opens the row.
        app.on_key(press(KeyCode::Char('v')), Some(&view));
        apply_event(
            &mut app,
            Event::Mouse(mouse(MouseEventKind::Down(MouseButton::Left), x, y)),
            &mut drain,
            &mut dirty,
        );
        assert_eq!(app.screen, Screen::Accounts, "{dirty}");
    }

    /// L-6: a login/add over an EXISTING identity replaces its credentials —
    /// the status must say `updated`, not `added`, or an operator re-logging
    /// in reads it as a duplicate account having appeared.
    #[test]
    fn account_upsert_status_distinguishes_updated_from_added() {
        assert_eq!(add_account_status("acme", true), "added account acme");
        assert_eq!(add_account_status("acme", false), "updated account acme");
        assert_eq!(login_status("acme", true), "logged in: added acme");
        assert_eq!(login_status("acme", false), "logged in: updated acme");
        assert!(
            !login_status("acme", false).contains("added"),
            "an update never reads as an add"
        );
    }

    /// The remote paths read the endpoint's `added` flag. A daemon too old to
    /// send it keeps the historical wording rather than claiming an update it
    /// cannot know about.
    #[test]
    fn remote_upsert_flag_defaults_to_added_when_absent() {
        assert!(!response_added(&serde_json::json!({ "added": false })));
        assert!(response_added(&serde_json::json!({ "added": true })));
        assert!(response_added(&serde_json::json!({ "ok": true })));
    }

    /// A view with one issued key, and a panel document giving it usage plus a
    /// builtin bucket — the panel's two data sources.
    fn keys_view_and_doc() -> (DashboardView, crate::key_usage::KeysUsageDoc) {
        let mut view = empty_view();
        view.client_keys = vec![crate::dashboard::KeyRowDoc {
            id: "k-aaaa".into(),
            name: "pc-b".into(),
            email: None,
            kind: "default".into(),
            key_prefix: "lmk-b1b2".into(),
            suspended: false,
            created_at_ms: 1,
            revoked_at_ms: None,
            retired_secret: None,
        }];
        let doc = crate::key_usage::KeysUsageDoc {
            window: "all".into(),
            available_models: vec!["model-a".into(), "model-b".into()],
            rows: 3,
            tenants: vec![crate::dashboard::TenantUsageDoc {
                tenant: "k-aaaa".into(),
                name: "pc-b".into(),
                email: None,
                requests: 3,
                ok: 3,
                errors: 0,
                tokens_in: 1,
                tokens_out: 1,
                missing: Default::default(),
                priced: true,
                group_rate: false,
                cost_usd: 0.0,
                first_ms: 1,
                last_ms: 2,
                models: vec![crate::dashboard::TenantModelDoc {
                    group: "claude".into(),
                    model: "model-a".into(),
                    requests: 3,
                    tokens_in: 1,
                    tokens_out: 1,
                    cache_read: 0,
                    cache_creation: 0,
                    cache_creation_extended: 0,
                    web_search_requests: 0,
                    missing: Default::default(),
                    priced: true,
                    group_rate: false,
                    cost_usd: 0.0,
                    price_classes: Vec::new(),
                }],
            }],
            ..Default::default()
        };
        (view, doc)
    }

    /// K-2 `w`: the window cycles through the offered set and each press asks
    /// the store again (a window change is a NEW question, not a re-label).
    #[test]
    fn w_cycles_the_keys_window_and_requeries() {
        let mut app = remote_app();
        app.on_key(press(KeyCode::Char('K')), None);
        app.take_pending_keys();
        app.keys.scroll = 7;

        keys_key(&mut app, KeyCode::Char('w'));
        assert_eq!(app.keys.window, crate::key_usage::UsageWindow::H1);
        assert_eq!(app.keys.scroll, 0, "a new window starts at the top");
        let query = app.take_pending_keys().expect("re-queried");
        assert_eq!(query.window, crate::key_usage::UsageWindow::H1);

        for want in [
            crate::key_usage::UsageWindow::H24,
            crate::key_usage::UsageWindow::D7,
            crate::key_usage::UsageWindow::D14,
            crate::key_usage::UsageWindow::D30,
            crate::key_usage::UsageWindow::D90,
            crate::key_usage::UsageWindow::All,
        ] {
            keys_key(&mut app, KeyCode::Char('w'));
            assert_eq!(app.keys.window, want, "cycle wraps back to all");
        }
    }

    fn left(kind: MouseEventKind, column: u16, row: u16) -> crossterm::event::MouseEvent {
        crossterm::event::MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    /// The raw viewer's body scrolls by wrapped rows: PgDn moves a view's
    /// height, a press low on its scrollbar jumps to the end and the same
    /// press drags back to the top, and a click on a tab — at the rect the
    /// strip drew — switches to it and starts at the top.
    #[test]
    fn raw_viewer_scrollbar_drags_and_tabs_click_where_drawn() {
        let mut app = remote_app();
        let body = format!(r#"{{"content":"{}"}}"#, "ab".repeat(600));
        let record = crate::proxy::raw_io::RawIoRecord::new(
            7,
            0,
            None,
            None,
            None,
            Some(200),
            body.as_bytes(),
            b"{}",
            1 << 20,
            None,
            None,
            None,
        );
        let content = ui::raw_content_from_record(
            ui::RawGeneral {
                lines: Vec::new(),
                method: "POST".into(),
                path: "/v1/messages".into(),
                base_url: "http://localhost:3456".into(),
            },
            &record,
        );
        app.raw_modal = Some(RawModal {
            id: 7,
            generation: 1,
            title: "raw".into(),
            tab: 0,
            scroll: 0,
            view: Default::default(),
            spin: 0,
            since: Duration::ZERO,
            flash: None,
            state: RawModalState::Ready(std::sync::Arc::new(content)),
        });
        let view = empty_view();
        draw_and_adopt(&mut app, &view, 80, 24);
        let raw = app.raw_chrome.clone();
        let bar = raw.bar.expect("1200 cells of string overflow 80x24");
        let scroll = |app: &App| app.raw_modal.as_ref().map(|m| m.scroll);

        app.on_key(press(KeyCode::PageDown), None);
        assert_eq!(scroll(&app), Some(raw.page), "a page is the view's height");
        app.on_key(press(KeyCode::PageUp), None);
        assert_eq!(scroll(&app), Some(0));

        let last = bar.track.bottom() - 1;
        app.on_mouse(
            left(MouseEventKind::Down(MouseButton::Left), bar.track.x, last),
            None,
        );
        assert_eq!(
            scroll(&app),
            Some(raw.max_scroll),
            "track click jumps to the end"
        );
        app.on_mouse(left(MouseEventKind::Drag(MouseButton::Left), 3, 0), None);
        assert_eq!(scroll(&app), Some(0), "the held thumb drags to the top");
        app.on_mouse(left(MouseEventKind::Up(MouseButton::Left), 3, 0), None);
        app.on_mouse(
            left(MouseEventKind::Drag(MouseButton::Left), bar.track.x, last),
            None,
        );
        assert_eq!(scroll(&app), Some(0), "released: no drag");

        app.on_key(press(KeyCode::End), None);
        draw_and_adopt(&mut app, &view, 80, 24);
        assert_eq!(
            scroll(&app),
            Some(raw.max_scroll),
            "End clamps to the last row"
        );
        let index = 1;
        let rect = app
            .hits
            .area_of(&ui::ClickTarget::RawTab(index))
            .expect("the Response tab drawn");
        app.on_mouse(
            left(MouseEventKind::Down(MouseButton::Left), rect.x, rect.y),
            None,
        );
        let modal = app.raw_modal.as_ref().expect("still open");
        assert_eq!(
            (modal.tab, modal.scroll),
            (index, 0),
            "Response, from the top"
        );
    }

    /// K-3 `f`: Space toggles, Enter applies the selection AND re-queries;
    /// the picker offers the observed models unioned with the live selection.
    #[test]
    fn f_picker_toggles_models_and_enter_applies_the_filter() {
        let (_, doc) = keys_view_and_doc();
        let mut app = remote_app();
        app.request_keys_usage();
        app.apply_keys_load(KeysLoad {
            generation: app.keys.generation,
            result: Ok(doc),
        });
        app.take_pending_keys();

        keys_key(&mut app, KeyCode::Char('f'));
        let picker = app.keys.picker.as_ref().expect("picker opened");
        assert_eq!(picker.options(), vec!["model-a", "model-b"]);
        assert!(picker.selected().is_empty(), "starts from the live filter");

        keys_key(&mut app, KeyCode::Char(' ')); // select model-a
        keys_key(&mut app, KeyCode::Down);
        keys_key(&mut app, KeyCode::Char(' ')); // select model-b
        keys_key(&mut app, KeyCode::Char(' ')); // …and unselect it again
        assert!(
            app.pending_keys.is_none(),
            "nothing is applied before Enter"
        );

        keys_key(&mut app, KeyCode::Enter);
        assert!(app.keys.picker.is_none(), "Enter closes the picker");
        assert_eq!(
            app.keys.models.iter().cloned().collect::<Vec<_>>(),
            vec!["model-a".to_string()]
        );
        let query = app.take_pending_keys().expect("applied filter re-queries");
        assert_eq!(query.models, vec!["model-a".to_string()]);
    }

    /// K-3: `a` selects every offered model, `c` clears — and Esc abandons the
    /// working selection without touching the active filter.
    #[test]
    fn picker_all_clear_and_escape_leave_the_active_filter_alone() {
        let (_, doc) = keys_view_and_doc();
        let mut app = remote_app();
        app.request_keys_usage();
        app.apply_keys_load(KeysLoad {
            generation: app.keys.generation,
            result: Ok(doc),
        });
        app.take_pending_keys();
        app.keys.models = ["model-a".to_string()].into_iter().collect();

        keys_key(&mut app, KeyCode::Char('f'));
        keys_key(&mut app, KeyCode::Char('a'));
        assert_eq!(app.keys.picker.as_ref().unwrap().selected().len(), 2, "all");
        keys_key(&mut app, KeyCode::Char('c'));
        assert!(
            app.keys.picker.as_ref().unwrap().selected().is_empty(),
            "clear"
        );

        keys_key(&mut app, KeyCode::Esc);
        assert!(app.keys.picker.is_none(), "Esc closes the picker…");
        assert_eq!(app.screen, Screen::Usage, "…not the screen");
        assert_eq!(
            app.keys.models.iter().cloned().collect::<Vec<_>>(),
            vec!["model-a".to_string()],
            "the abandoned selection never applied"
        );
        assert!(app.pending_keys.is_none(), "cancel does not re-query");
    }

    /// K-5: while a CHANGED question is in flight the old answer is dropped —
    /// the title already says the new window/filter, so leaving the previous
    /// totals on screen would label them with a question they never answered.
    #[test]
    fn changing_the_question_drops_the_previous_answer_immediately() {
        let (_, doc) = keys_view_and_doc();
        let mut app = remote_app();
        app.request_keys_usage();
        app.apply_keys_load(KeysLoad {
            generation: app.keys.generation,
            result: Ok(doc),
        });
        assert!(app.keys.doc.is_some());

        keys_key(&mut app, KeyCode::Char('w')); // all → 1h
        assert!(
            app.keys.doc.is_none(),
            "the 24h-labelled frame must not render the all-time rows"
        );
        assert!(app.keys.loading);
    }

    /// …but a plain refresh (`r`, same window and filter) keeps the rows on
    /// screen: the label still describes exactly what is drawn, so blanking
    /// the table would only flicker.
    #[test]
    fn refreshing_the_same_question_keeps_the_rows_on_screen() {
        let (_, doc) = keys_view_and_doc();
        let mut app = remote_app();
        app.request_keys_usage();
        app.apply_keys_load(KeysLoad {
            generation: app.keys.generation,
            result: Ok(doc),
        });
        app.screen = Screen::Usage;
        app.screens.usage.by = By::Key;
        app.poll_keys();
        assert!(!app.keys.loading, "asked a moment ago");
        app.keys_asked = None;
        app.poll_keys();
        assert!(app.keys.doc.is_some(), "same question → same rows stay");
        assert!(app.keys.loading, "and a refresh is still in flight");
    }

    /// The picker keeps offering the observed models while a query is in
    /// flight: the option list is cached separately from the answer, so
    /// dropping stale rows cannot empty `f`.
    #[test]
    fn the_model_picker_still_offers_options_while_a_query_is_in_flight() {
        let (_, doc) = keys_view_and_doc();
        let mut app = remote_app();
        app.request_keys_usage();
        app.apply_keys_load(KeysLoad {
            generation: app.keys.generation,
            result: Ok(doc),
        });
        keys_key(&mut app, KeyCode::Char('w')); // in-flight, rows dropped
        assert!(app.keys.doc.is_none());

        keys_key(&mut app, KeyCode::Char('f'));
        let picker = app.keys.picker.as_ref().expect("picker opened");
        assert_eq!(
            picker.options(),
            vec!["model-a".to_string(), "model-b".to_string()],
            "cached options survive the in-flight query"
        );
    }

    /// The picker refreshes its options when the query lands: `f` pressed
    /// during the first load used to keep an empty list ("no models
    /// observed") over a panel full of models. Checks and the cursor row
    /// survive the refresh.
    #[test]
    fn the_model_picker_refreshes_its_options_when_the_query_lands() {
        let (view, doc) = keys_view_and_doc();
        let mut app = remote_app();
        app.request_keys_usage();
        app.screen = Screen::Usage;
        app.screens.usage.by = By::Key;
        keys_key(&mut app, KeyCode::Char('f'));
        assert!(app.keys.picker.as_ref().expect("open").options().is_empty());
        let frame = render_app(&mut app, &view, 80, 24);
        assert!(frame.contains("reading the models of this time"), "{frame}");

        app.apply_keys_load(KeysLoad {
            generation: app.keys.generation,
            result: Ok(doc.clone()),
        });
        let picker = app.keys.picker.as_ref().expect("still open");
        assert_eq!(picker.options(), vec!["model-a", "model-b"]);
        keys_key(&mut app, KeyCode::Down);
        keys_key(&mut app, KeyCode::Char(' ')); // check model-b
                                                // A later answer (a refresh) rebuilds again and keeps the check and
                                                // the cursor on model-b.
        app.request_keys_usage();
        app.apply_keys_load(KeysLoad {
            generation: app.keys.generation,
            result: Ok(doc),
        });
        let picker = app.keys.picker.as_ref().expect("still open");
        assert_eq!(
            picker.selected().into_iter().collect::<Vec<_>>(),
            vec!["model-b"]
        );
        assert_eq!(picker.list.selected(), Some(1), "cursor stays on model-b");
        let frame = render_app(&mut app, &view, 80, 24);
        assert!(frame.contains("1 of 2 selected"), "{frame}");
    }

    /// Type-to-filter starts on `/` (letters are picker keys until then):
    /// the count still covers every model and says how many the filter
    /// hides; Esc closes the filter, not the picker.
    #[test]
    fn the_model_picker_filters_after_slash_and_counts_every_model() {
        let (view, doc) = keys_view_and_doc();
        let mut app = remote_app();
        app.request_keys_usage();
        app.screen = Screen::Usage;
        app.screens.usage.by = By::Key;
        app.apply_keys_load(KeysLoad {
            generation: app.keys.generation,
            result: Ok(doc),
        });
        app.take_pending_keys();
        keys_key(&mut app, KeyCode::Char('f'));
        keys_key(&mut app, KeyCode::Char('b'));
        assert_eq!(
            app.keys.picker.as_ref().unwrap().list.search_query(),
            "",
            "a letter before `/` types nothing"
        );
        keys_key(&mut app, KeyCode::Char('/'));
        for c in "del-b".chars() {
            keys_key(&mut app, KeyCode::Char(c));
        }
        let picker = app.keys.picker.as_ref().unwrap();
        assert_eq!(picker.list.search_query(), "del-b");
        assert_eq!(picker.list.visible_len(), 1);
        keys_key(&mut app, KeyCode::Char(' ')); // check model-b under the filter
        let frame = render_app(&mut app, &view, 80, 24);
        assert!(frame.contains("1 of 2 selected"), "{frame}");
        assert!(frame.contains("(1 hidden by the filter)"), "{frame}");
        assert!(frame.contains("Esc stop filtering"), "{frame}");
        // `a` while filtering is a letter of the filter, not "select all".
        keys_key(&mut app, KeyCode::Char('a'));
        assert_eq!(app.keys.picker.as_ref().unwrap().selected().len(), 1);
        keys_key(&mut app, KeyCode::Esc);
        let picker = app
            .keys
            .picker
            .as_ref()
            .expect("Esc closes the filter only");
        assert!(!picker.filtering && picker.list.search_query().is_empty());
        // A paste lands in the open filter as typed; its newline applies
        // nothing.
        keys_key(&mut app, KeyCode::Char('/'));
        assert!(app.on_paste("del-b\n"));
        let picker = app.keys.picker.as_ref().expect("the paste applies nothing");
        assert_eq!(picker.list.search_query(), "del-b");
        // The filter left open on a tab the person has since left takes no
        // paste, and a paste there is not keys: `ary` opens no account and
        // no removal, and `q` does not quit.
        app.screen = Screen::Home;
        assert!(!app.on_paste("ary"));
        assert!(!app.on_paste("q"));
        assert_eq!(app.screen, Screen::Home);
        assert_eq!(app.mode, Mode::Normal);
        assert!(!app.should_quit);
        assert_eq!(
            app.keys.picker.as_ref().unwrap().list.search_query(),
            "del-b",
            "the hidden filter took nothing"
        );
        // Nor does it hold `v` back there: copy mode is on.
        app.on_key(press(KeyCode::Char('v')), None);
        assert!(app.copy_mode, "v enters copy mode beside a hidden filter");
        app.copy_mode = false;
        app.screen = Screen::Usage;
        app.screens.usage.by = By::Key;
        keys_key(&mut app, KeyCode::Esc);
        keys_key(&mut app, KeyCode::Enter);
        assert_eq!(
            app.keys.models.iter().cloned().collect::<Vec<_>>(),
            vec!["model-b".to_string()]
        );
    }

    /// K-5: a late answer to a superseded question is dropped — a fast
    /// `w w` can never leave the panel showing the older window's rows.
    #[test]
    fn a_stale_keys_answer_is_ignored() {
        let (_, doc) = keys_view_and_doc();
        let mut app = remote_app();
        app.request_keys_usage(); // generation 1
        keys_key(&mut app, KeyCode::Char('w')); // generation 2
        app.apply_keys_load(KeysLoad {
            generation: 1,
            result: Ok(doc),
        });
        assert!(app.keys.doc.is_none(), "the superseded answer is dropped");
        assert!(app.keys.loading, "still waiting for the current one");
    }

    /// K-5: a failed query drops the previous document — stale rows must never
    /// sit under a label describing a different question.
    #[test]
    fn a_failed_keys_query_replaces_the_rows_with_the_failure() {
        let (_, doc) = keys_view_and_doc();
        let mut app = remote_app();
        app.request_keys_usage();
        app.apply_keys_load(KeysLoad {
            generation: app.keys.generation,
            result: Ok(doc),
        });
        assert!(app.keys.doc.is_some());

        keys_key(&mut app, KeyCode::Char('w'));
        app.apply_keys_load(KeysLoad {
            generation: app.keys.generation,
            result: Err("database is locked".into()),
        });
        assert!(app.keys.doc.is_none(), "no rows under a failed query");
        assert_eq!(app.keys.error.as_deref(), Some("database is locked"));
        assert!(!app.keys.loading);
    }

    /// The `models` query parameter is percent-encoded, so a model name with a
    /// separator or a space cannot forge extra filter entries.
    #[test]
    fn model_names_are_percent_encoded_for_the_query_string() {
        assert_eq!(encode_query_value("claude-opus-4-8"), "claude-opus-4-8");
        assert_eq!(
            encode_query_value("anthropic/claude,x y"),
            "anthropic%2Fclaude%2Cx%20y"
        );
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    fn type_text(app: &mut App, view: &DashboardView, text: &str) {
        for c in text.chars() {
            app.on_key(press(KeyCode::Char(c)), Some(view));
        }
    }

    /// The add-key field is a masked composer: typing, a paste, caret moves,
    /// mid-value edits and Ctrl+U/K/W/Y all edit the real key, and no frame
    /// at 80×24 or 179×43 ever shows a piece of it — only `∙` glyphs. The key
    /// comes out once, through `take_secret`, on Enter.
    #[test]
    fn api_key_never_appears_in_any_rendered_frame() {
        const KEY: &str = "sk-ant-api03-Q7zXv9Lm2Wq8Rt5Yp3Kj";
        let view = empty_view();
        let mut app = remote_app();
        app.screen = Screen::Accounts;
        app.on_key(press(KeyCode::Char('a')), Some(&view));
        assert_eq!(app.mode, Mode::AddKey);
        let mut frames: Vec<String> = Vec::new();
        fn snap(app: &mut App, view: &DashboardView, frames: &mut Vec<String>) {
            for (w, h) in [(80, 24), (179, 43)] {
                frames.push(render_tracked(app, view, w, h));
            }
        }

        type_text(&mut app, &view, &KEY[..21]);
        snap(&mut app, &view, &mut frames);
        // A paste lands whole; its line break neither submits nor types.
        assert!(app.on_paste(&format!("{}\n", &KEY[21..])));
        assert_eq!(app.mode, Mode::AddKey);
        snap(&mut app, &view, &mut frames);
        app.on_key(press(KeyCode::Home), Some(&view));
        snap(&mut app, &view, &mut frames);
        // A mid-value edit, then undone.
        app.on_key(press(KeyCode::End), Some(&view));
        for _ in 0..4 {
            app.on_key(press(KeyCode::Left), Some(&view));
        }
        type_text(&mut app, &view, "ZZ");
        snap(&mut app, &view, &mut frames);
        app.on_key(press(KeyCode::Backspace), Some(&view));
        app.on_key(press(KeyCode::Backspace), Some(&view));
        // Ctrl+U cuts to the start (it used to type a `u`), Ctrl+Y puts it back.
        app.on_key(ctrl('u'), Some(&view));
        snap(&mut app, &view, &mut frames);
        app.on_key(ctrl('y'), Some(&view));
        // Ctrl+K cuts to the end; Ctrl+W the word before the caret.
        app.on_key(ctrl('k'), Some(&view));
        app.on_key(ctrl('y'), Some(&view));
        app.on_key(ctrl('w'), Some(&view));
        assert!(app.field.is_empty(), "the key is one word");
        snap(&mut app, &view, &mut frames);
        app.on_key(ctrl('y'), Some(&view));
        snap(&mut app, &view, &mut frames);

        let chrome = app.chrome_at(Instant::now());
        assert_eq!(chrome.field.text(), "", "the frame's copy reads empty");
        assert!(!format!("{:?}", chrome.field).contains(&KEY[..8]));
        for frame in &frames {
            // The field is drawn: glyphs, or the placeholder once emptied.
            assert!(
                frame.contains('∙') || frame.contains("paste the key"),
                "{frame}"
            );
            for piece in KEY.as_bytes().windows(5) {
                let piece = std::str::from_utf8(piece).expect("ascii");
                assert!(!frame.contains(piece), "{piece:?} rendered:\n{frame}");
            }
        }

        app.on_key(press(KeyCode::Enter), Some(&view));
        assert_eq!(app.mode, Mode::Normal);
        assert!(app.field.is_empty());
        match &app.backend {
            Backend::Remote(remote) => assert_eq!(remote.pending_add.as_deref(), Some(KEY)),
            Backend::Local(_) => unreachable!("remote app"),
        }
    }

    /// The limits field edits at the caret, takes only what a ceiling can
    /// be (typed or pasted), keeps the text on a parse error, and applies
    /// through the same `parse_limits_input` as before.
    #[test]
    fn limits_field_edits_at_the_caret_and_keeps_its_validation() {
        let view = two_account_view();
        let mut app = remote_app();
        on_account(&mut app, &view, "claude:a@x.com");
        app.on_key(press(KeyCode::Char('L')), Some(&view));
        assert_eq!(app.mode, Mode::EditLimits { idx: 0 });
        type_text(&mut app, &view, "8095x");
        assert_eq!(app.field.text(), "8095", "a letter is refused");
        app.on_key(press(KeyCode::Left), Some(&view));
        app.on_key(press(KeyCode::Left), Some(&view));
        type_text(&mut app, &view, ",");
        assert_eq!(app.field.text(), "80,95");
        app.on_key(press(KeyCode::End), Some(&view));
        app.on_key(press(KeyCode::Backspace), Some(&view));
        assert!(app.on_paste("x5\n"));
        assert_eq!(app.field.text(), "80,95", "the paste keeps what fits");
        let frame = render_tracked(&mut app, &view, 80, 24);
        assert!(frame.contains("Limits of a@x.com"), "{frame}");
        assert!(frame.contains("❯ 80,95"), "{frame}");
        // Home + Ctrl+K cuts it all, Ctrl+Y puts it back.
        app.on_key(press(KeyCode::Home), Some(&view));
        app.on_key(ctrl('k'), Some(&view));
        assert_eq!(app.field.text(), "");
        app.on_key(ctrl('y'), Some(&view));
        assert_eq!(app.field.text(), "80,95");
        // An out-of-range value: an error, and the text stays to be fixed.
        app.on_key(press(KeyCode::Home), Some(&view));
        type_text(&mut app, &view, "1");
        app.on_key(press(KeyCode::Enter), Some(&view));
        assert_eq!(app.mode, Mode::EditLimits { idx: 0 });
        assert_eq!(app.field.text(), "180,95");
        app.on_key(press(KeyCode::Home), Some(&view));
        app.on_key(press(KeyCode::Delete), Some(&view));
        app.on_key(press(KeyCode::Enter), Some(&view));
        assert_eq!(app.mode, Mode::Normal);
        assert!(app.field.is_empty());
        match &app.backend {
            Backend::Remote(remote) => {
                let (name, limits) = remote.pending_limits.clone().expect("queued");
                assert_eq!(name, "claude:a@x.com");
                assert_eq!(limits.seven_day_max, Some(0.80));
                assert_eq!(limits.fable_weekly_max, Some(0.95));
            }
            Backend::Local(_) => unreachable!("remote app"),
        }
        // Outside a field a paste is not keys: a pasted `a` opens nothing,
        // a pasted `q` does not quit, a pasted `yes` confirms no removal and
        // copy mode stays on under a pasted `v`.
        app.mode = Mode::Normal;
        app.screen = Screen::Home;
        assert!(!app.on_paste("a"));
        assert_eq!(app.screen, Screen::Home);
        assert!(!app.on_paste("q"));
        assert!(!app.should_quit);
        app.mode = Mode::ConfirmRemove { idx: 0 };
        assert!(!app.on_paste("yes\n"));
        assert_eq!(
            app.mode,
            Mode::ConfirmRemove { idx: 0 },
            "nothing confirmed"
        );
        app.mode = Mode::Normal;
        app.copy_mode = true;
        assert!(!app.on_paste("v"));
        assert!(app.copy_mode);
    }

    #[test]
    fn can_open_browser_gates_only_linux_display_not_ssh() {
        // Regression for the `n` new-login false-"headless": a Mac user inside a
        // tmux session that leaked SSH_* was wrongly blocked. GUI platforms must
        // allow regardless of SSH/display; only Linux gates on a display server.
        assert!(
            can_open_browser_decide(true, false),
            "macOS/Windows must allow the browser even with no DISPLAY / under SSH"
        );
        assert!(
            can_open_browser_decide(true, true),
            "GUI platform with a display still allows"
        );
        assert!(
            can_open_browser_decide(false, true),
            "Linux with a display server allows"
        );
        assert!(
            !can_open_browser_decide(false, false),
            "Linux with no display server is genuinely headless"
        );
    }

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn mouse(kind: MouseEventKind, column: u16, row: u16) -> crossterm::event::MouseEvent {
        crossterm::event::MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    #[test]
    fn raw_modal_keys_tabs_scroll_and_close(/* UI-7 */) {
        let mut app = remote_app();
        // Ready content: a plain (no-upstream) record renders the classic
        // 2 tabs; the upstream pair appears only on translated exchanges.
        let record = crate::proxy::raw_io::RawIoRecord::new(
            7,
            0,
            None,
            None,
            None,
            Some(200),
            b"{}",
            b"{}",
            1024,
            None,
            None,
            None,
        );
        let content = ui::raw_content_from_record(
            ui::RawGeneral {
                lines: Vec::new(),
                method: "POST".into(),
                path: "/v1/messages".into(),
                base_url: "http://localhost:3456".into(),
            },
            &record,
        );
        assert_eq!(content.tabs.len(), 2, "no upstream half → 2 payload tabs");
        app.raw_modal = Some(RawModal {
            id: 7,
            generation: 1,
            title: "raw".into(),
            tab: 0,
            scroll: 3,
            view: Default::default(),
            spin: 0,
            since: Duration::ZERO,
            flash: None,
            state: RawModalState::Ready(std::sync::Arc::new(content)),
        });
        // Tab advances and resets the scroll (tabs have independent sizes).
        app.on_key(press(KeyCode::Tab), None);
        let modal = app.raw_modal.as_ref().unwrap();
        assert_eq!(modal.tab, 1);
        assert_eq!(modal.scroll, 0);
        // ← wraps back around the 2-tab ring. Long lines wrap at the width,
        // so H/L no longer pan: they are swallowed like any unbound key.
        app.on_key(press(KeyCode::Left), None);
        assert_eq!(app.raw_modal.as_ref().unwrap().tab, 0);
        app.on_key(press(KeyCode::Char('L')), None);
        app.on_key(press(KeyCode::Char('H')), None);
        let modal = app.raw_modal.as_ref().unwrap();
        assert_eq!((modal.tab, modal.scroll), (0, 0), "H/L moved nothing");
        // Scroll keys move; unbound keys are swallowed beneath the modal.
        app.on_key(press(KeyCode::Down), None);
        assert_eq!(app.raw_modal.as_ref().unwrap().scroll, 1);
        app.on_key(press(KeyCode::Char('x')), None);
        assert_eq!(app.screen, Screen::Home, "keys don't leak beneath");
        assert!(app.raw_modal.is_some());
        // The wheel scrolls it too (and the click is swallowed).
        app.on_mouse(mouse(MouseEventKind::ScrollDown, 10, 6), None);
        assert!(app.raw_modal.as_ref().unwrap().scroll > 1);
        // Esc closes.
        app.on_key(press(KeyCode::Esc), None);
        assert!(app.raw_modal.is_none(), "esc closes the raw viewer");
    }

    #[test]
    fn raw_load_applies_only_to_the_matching_loading_modal(/* UI-7 */) {
        let mut app = remote_app();
        app.raw_modal = Some(RawModal {
            id: 7,
            generation: 5,
            title: String::new(),
            tab: 0,
            scroll: 0,
            view: Default::default(),
            spin: 0,
            since: Duration::ZERO,
            flash: None,
            state: RawModalState::Loading,
        });
        // A stale delivery for a PRIOR generation is ignored — this is the
        // close→reopen race guard (a late fetch must not clobber the reopen).
        app.apply_raw_load(RawLoad {
            generation: 4,
            result: Err("nope".into()),
        });
        assert!(matches!(
            app.raw_modal.as_ref().unwrap().state,
            RawModalState::Loading
        ));
        // The matching generation resolves it (a miss becomes Failed).
        app.apply_raw_load(RawLoad {
            generation: 5,
            result: Err("miss".into()),
        });
        assert!(matches!(
            app.raw_modal.as_ref().unwrap().state,
            RawModalState::Failed(_)
        ));
    }

    #[test]
    fn clip_result_flashes_only_on_the_requesting_generation(/* UI-8 */) {
        let mut app = remote_app();
        app.raw_modal = Some(RawModal {
            id: 7,
            generation: 9,
            title: String::new(),
            tab: 0,
            scroll: 0,
            view: Default::default(),
            spin: 0,
            since: Duration::ZERO,
            flash: None,
            state: RawModalState::Loading,
        });
        // A stale export result (older generation) never flashes.
        app.apply_clip_result(ClipResult {
            origin: ClipOrigin::Raw,
            generation: 8,
            message: StatusMsg::ok("stale"),
        });
        assert!(app.raw_modal.as_ref().unwrap().flash.is_none());
        // The requesting generation's result flashes.
        app.apply_clip_result(ClipResult {
            origin: ClipOrigin::Raw,
            generation: 9,
            message: StatusMsg::ok("copied 4 bytes → pbcopy"),
        });
        assert_eq!(
            app.raw_modal.as_ref().unwrap().flash.as_ref().unwrap().0,
            StatusMsg::ok("copied 4 bytes → pbcopy")
        );
    }

    #[test]
    fn burst_of_exports_all_queue_none_dropped(/* MUST-FIX */) {
        // Two export actions before the event loop drains the queue must both
        // run — the async path used to be a single slot and silently dropped
        // the first (a regression from synchronous execution).
        let mut app = remote_app();
        let content = ui::RawContent {
            tabs: vec![ui::RawTabContent {
                label: "Request",
                lines: Vec::new(),
                long_lines: false,
                body_text: "body".into(),
                curl: "curl".into(),
            }],
            record_json: "{}".into(),
            all_text: "all".into(),
        };
        app.raw_modal = Some(RawModal {
            id: 7,
            generation: 1,
            title: String::new(),
            tab: 0,
            scroll: 0,
            view: Default::default(),
            spin: 0,
            since: Duration::ZERO,
            flash: None,
            state: RawModalState::Ready(std::sync::Arc::new(content)),
        });
        app.raw_modal_action(ui::RawButton::Copy);
        app.raw_modal_action(ui::RawButton::Save);
        assert_eq!(
            app.pending_clip.len(),
            2,
            "both queued — the second must not overwrite the first"
        );
        // Single-flight FIFO: the first dispatch pops Copy and marks the slot
        // busy; a second dispatch attempt while busy yields nothing (no
        // concurrent clipboard write / no last-writer race).
        assert!(matches!(
            app.next_clip_if_idle().map(|r| r.button),
            Some(ui::RawButton::Copy)
        ));
        assert!(app.clip_inflight, "slot busy after dispatch");
        assert!(
            app.next_clip_if_idle().is_none(),
            "single-flight: no second dispatch while one is in flight"
        );
        // Its result frees the slot → the next (Save) dispatches, in order.
        app.clip_finished();
        assert!(matches!(
            app.next_clip_if_idle().map(|r| r.button),
            Some(ui::RawButton::Save)
        ));
        app.clip_finished();
        assert!(app.next_clip_if_idle().is_none());
    }

    #[test]
    fn export_queue_is_bounded_and_rejects_overflow_with_feedback(/* MUST-FIX */) {
        // A spamming user against a wedged exporter must not grow the queue
        // without limit: past the cap the newest is rejected with feedback
        // (already-queued actions are preserved, growth is bounded).
        let mut app = remote_app();
        let content = ui::RawContent {
            tabs: vec![ui::RawTabContent {
                label: "Request",
                lines: Vec::new(),
                long_lines: false,
                body_text: "body".into(),
                curl: "curl".into(),
            }],
            record_json: "{}".into(),
            all_text: "all".into(),
        };
        app.raw_modal = Some(RawModal {
            id: 7,
            generation: 1,
            title: String::new(),
            tab: 0,
            scroll: 0,
            view: Default::default(),
            spin: 0,
            since: Duration::ZERO,
            flash: None,
            state: RawModalState::Ready(std::sync::Arc::new(content)),
        });
        for _ in 0..(CLIP_QUEUE_MAX + 5) {
            app.raw_modal_action(ui::RawButton::Copy);
        }
        assert_eq!(
            app.pending_clip.len(),
            CLIP_QUEUE_MAX,
            "queue capped, never grows past CLIP_QUEUE_MAX"
        );
        assert_eq!(
            app.raw_modal.as_ref().unwrap().flash.as_ref().unwrap().0,
            StatusMsg::warn("export busy — try again in a moment"),
            "overflow rejected with feedback, not silently dropped"
        );
    }

    /// A roster with one codex account (which HAS resets) and one claude
    /// account (which does not), plus the codex account selected — so every
    /// assertion below has a negative control.
    fn control_view() -> DashboardView {
        use crate::routing::BackendGroup;
        use crate::scheduler::{AccountId, AccountSnapshot};
        let account = |name: &str, kind: &'static str, group| AccountSnapshot {
            id: AccountId(name.into()),
            healthy: true,
            auth_failure_status: None,
            auth_failure: None,
            login_expires_at_ms: None,
            credential_kind: kind,
            group,
            pool: crate::scheduler::PoolId::shared(),
            lend_until: None,
            seven_day: None,
            scoped_limits: Vec::new(),
            scoped_cooldowns: Vec::new(),
            cooldown_until: None,
            cooldown_source: None,
            in_flight: 0,
            token_expires_at_ms: None,
            last_refresh_ms: None,
            paused: false,
            limits: crate::config::AccountLimits::default(),
        };
        let mut view = empty_view();
        view.snapshot.accounts = vec![
            account("claude:a@x.com", "oauth", BackendGroup::Claude),
            account("codex:c@x.com", "codex", BackendGroup::Codex),
        ];
        view
    }

    fn control_doc(
        available: Option<u64>,
        last_refresh_ms: Option<u64>,
    ) -> crate::proxy::usage_controls::UsageControlDoc {
        crate::proxy::usage_controls::UsageControlDoc {
            available_resets: available,
            applicable_resets: Some(0),
            last_refresh_ms,
            ..Default::default()
        }
    }

    /// `f` queues exactly ONE refresh, and a second press while it runs is
    /// refused — the anti-duplicate gate that also protects the redemption.
    #[test]
    fn accounts_f_queues_one_refresh_and_refuses_a_second_while_it_runs() {
        let view = control_view();
        let mut app = remote_app();
        app.screen = Screen::Accounts;
        app.on_key_accounts(KeyCode::Char('f'), Some(&view));
        assert_eq!(
            app.pending_control,
            Some(ControlOp::Refresh { account: None })
        );
        // The loop drains it and marks it in flight.
        let op = app.take_pending_control().expect("queued");
        app.control_inflight = true;
        assert_eq!(op, ControlOp::Refresh { account: None });

        app.on_key_accounts(KeyCode::Char('f'), Some(&view));
        assert_eq!(app.pending_control, None, "no second refresh while running");
        assert!(
            app.status_line().is_some_and(|s| s.contains("still runs")),
            "{:?}",
            app.status_line()
        );
    }

    /// A refresh of every account can take minutes and starts by itself on
    /// entering Accounts, so it must not stand in the way of a switch or a
    /// redemption. A second refresh of every account still waits, and the
    /// refresh's end does not free the slot of what was started meanwhile.
    #[test]
    fn a_running_refresh_of_every_account_does_not_block_a_switch() {
        let mut app = remote_app();
        app.refresh_all_inflight = true;
        assert!(!app.queue_control(ControlOp::Refresh { account: None }, "refresh".into()));
        assert!(app.queue_control(
            ControlOp::Switch {
                account: "claude:a@x.com".into()
            },
            "switch".into()
        ));
        app.take_pending_control().expect("queued");
        app.control_inflight = true;
        app.control_finished(
            true,
            ControlResult {
                message: StatusMsg::ok("refreshed".to_string()),
                hold: None,
                resolved: None,
            },
        );
        assert!(!app.refresh_all_inflight);
        assert!(app.control_inflight, "the switch is still running");
        assert!(!app.queue_control(
            ControlOp::Switch {
                account: "claude:b@x.com".into()
            },
            "switch".into()
        ));
    }

    /// The manual switch no longer refuses on CACHED state: the account whose
    /// quota reads 100% (exactly the stale-window case an upstream reset
    /// fixes) still queues, and so does the ALREADY-ACTIVE account — which is
    /// how the operator forces a fresh read of it.
    #[test]
    fn manual_switch_queues_for_exhausted_and_already_active_targets() {
        use crate::scheduler::window::{QuotaWindow, WindowSource};
        let mut view = control_view();
        let now = SystemTime::now();
        // Cached 100% on the codex account — the pre-.prd/16 client refused
        // this switch outright.
        view.snapshot.accounts[1].seven_day = Some(QuotaWindow {
            utilization: 1.0,
            resets_at: now + Duration::from_secs(3_600),
            fetched_at: now,
            source: WindowSource::UsagePoll,
        });
        let order = view.display_order(Default::default(), now);
        let codex_pos = order
            .iter()
            .position(|&i| view.snapshot.accounts[i].credential_kind == "codex")
            .expect("codex row");

        let mut app = remote_app();
        app.try_manual_switch(codex_pos, Some(&view));
        assert_eq!(
            app.pending_control,
            Some(ControlOp::Switch {
                account: "codex:c@x.com".into()
            }),
            "an exhausted cached window must not block the switch"
        );

        // Already active: still queued (refresh-then-reselect), with a status
        // that says so rather than "already active".
        view.snapshot.current.insert(
            crate::scheduler::LaneSlot::shared(crate::routing::BackendGroup::Codex),
            crate::scheduler::AccountId("codex:c@x.com".into()),
        );
        let order = view.display_order(Default::default(), now);
        let codex_pos = order
            .iter()
            .position(|&i| view.snapshot.accounts[i].credential_kind == "codex")
            .expect("codex row");
        let mut app = remote_app();
        app.try_manual_switch(codex_pos, Some(&view));
        assert_eq!(
            app.pending_control,
            Some(ControlOp::Switch {
                account: "codex:c@x.com".into()
            }),
            "re-selecting the active account refreshes it"
        );
        assert!(
            app.status_line().is_some_and(|s| s.contains("refreshing")),
            "{:?}",
            app.status_line()
        );
    }

    /// Only `y` spends a reset: Enter, every digit, Tab and any other key
    /// close the gate with nothing queued (review of #233
    /// — the remove gate had this pinned by key, the reset gate only by text).
    #[test]
    fn reset_gate_spends_only_on_y() {
        let mut view = control_view();
        view.usage_controls
            .insert("codex:c@x.com".into(), control_doc(Some(3), None));
        let open = |app: &mut App| {
            app.mode = Mode::Normal;
            on_account(app, &view, "codex:c@x.com");
            app.on_key_accounts(KeyCode::Char('R'), Some(&view));
            let Mode::ConfirmReset { idx } = app.mode else {
                panic!("expected the reset gate, got {:?}", app.mode);
            };
            idx
        };
        for cancel in [
            KeyCode::Enter,
            KeyCode::Char('2'),
            KeyCode::Char('1'),
            KeyCode::Char('n'),
            KeyCode::Tab,
            KeyCode::Char('q'),
            KeyCode::Esc,
        ] {
            let mut app = remote_app();
            let idx = open(&mut app);
            app.on_key_confirm_reset(cancel, idx, Some(&view));
            assert_eq!(app.mode, Mode::Normal, "{cancel:?} closes the gate");
            assert_eq!(app.pending_control, None, "{cancel:?} spends nothing");
            assert!(app.pending_redemption.is_none(), "{cancel:?} holds nothing");
        }
        for confirm in [KeyCode::Char('Y'), KeyCode::Char('y')] {
            let mut app = remote_app();
            let idx = open(&mut app);
            app.on_key_confirm_reset(confirm, idx, Some(&view));
            assert!(
                app.pending_control.is_some() || app.pending_redemption.is_some(),
                "{confirm:?} spends one reset"
            );
        }
    }

    /// The card says what is asked for as long as it is open: the account,
    /// what it has, and the mark on "keep it". A redemption whose outcome is
    /// unknown is named with its request instead.
    #[test]
    fn reset_gate_names_its_account_and_a_held_request() {
        let mut view = control_view();
        view.usage_controls
            .insert("codex:c@x.com".into(), control_doc(Some(3), None));
        let mut app = remote_app();
        on_account(&mut app, &view, "codex:c@x.com");
        app.on_key_accounts(KeyCode::Char('R'), Some(&view));
        for (w, h) in [(80, 24), (179, 43)] {
            let frame = render_app(&mut app, &view, w, h);
            for part in [
                "Reset the quota of codex:c@x.com now?",
                "3 credits",
                "y  Use one credit",
                "n  Keep it",
            ] {
                assert!(frame.contains(part), "{part}:\n{frame}");
            }
        }
        app.pending_redemption = Some(held("codex:c@x.com", "rid-7"));
        let frame = render_app(&mut app, &view, 80, 24);
        assert!(frame.contains("not known whether"), "{frame}");
        assert!(frame.contains("rid-7"), "{frame}");
        // Only two providers have credits: nothing to ask about elsewhere.
        app.mode = Mode::Normal;
        on_account(&mut app, &view, "claude:a@x.com");
        view.snapshot.accounts[0].credential_kind = "apikey";
        app.on_key_accounts(KeyCode::Char('R'), Some(&view));
        assert_eq!(app.mode, Mode::Normal);
        assert!(app.status_line().is_some_and(|s| s.contains("Only Codex")));
    }

    /// The card says which account goes; only `y` removes it. `1` opens Home
    /// everywhere else, so here it must not mean yes.
    #[test]
    fn remove_gate_names_the_account_and_only_y_removes() {
        let view = control_view();
        let mut app = remote_app();
        let idx = on_account(&mut app, &view, "codex:c@x.com");
        for answer in [
            KeyCode::Enter,
            KeyCode::Char('2'),
            KeyCode::Tab,
            KeyCode::Char('q'),
            KeyCode::Down,
            KeyCode::Char('1'),
            KeyCode::Char('y'),
        ] {
            app.on_key_accounts(KeyCode::Char('r'), Some(&view));
            assert_eq!(app.mode, Mode::ConfirmRemove { idx });
            let frame = render_app(&mut app, &view, 80, 24);
            assert!(frame.contains("Remove codex:c@x.com?"), "{frame}");
            app.on_key(press(answer), Some(&view));
            assert_eq!(app.mode, Mode::Normal, "{answer:?} closes it");
            let removed = (answer == KeyCode::Char('y')).then(|| "codex:c@x.com".to_string());
            assert_eq!(app.take_pending_remove(), removed, "{answer:?}");
        }
    }

    /// The redemption id is minted ONCE by the client and held before the
    /// send; a retry reuses THAT id (never a fresh one), and an id the daemon
    /// reports as pending is adopted rather than replaced.
    #[test]
    fn redemption_reuses_the_held_request_id_on_retry() {
        let view = control_view();
        let order = view.display_order(Default::default(), SystemTime::now());
        let codex_pos = order
            .iter()
            .position(|&i| view.snapshot.accounts[i].credential_kind == "codex")
            .expect("codex row");

        let mut app = remote_app();
        app.submit_reset(codex_pos, &view);
        let ControlOp::Reset { request_id, .. } = app.pending_control.clone().expect("queued")
        else {
            panic!("expected a redemption");
        };
        assert!(!request_id.is_empty(), "the client mints the key");
        assert_eq!(
            app.pending_redemption
                .as_ref()
                .map(|p| p.request_id.clone()),
            Some(request_id.clone()),
            "held BEFORE the send"
        );

        // The outcome never arrived (uncertain): retry reuses the same key.
        app.pending_control = None;
        app.control_inflight = false;
        app.submit_reset(codex_pos, &view);
        let ControlOp::Reset {
            request_id: retry_id,
            ..
        } = app.pending_control.clone().expect("queued retry")
        else {
            panic!("expected a redemption");
        };
        assert_eq!(retry_id, request_id, "a retry never mints a new key");

        // A daemon-reported pending id (crash recovery / another client) is
        // adopted by a client that holds nothing.
        let mut view = control_view();
        view.usage_controls.insert(
            "codex:c@x.com".into(),
            crate::proxy::usage_controls::UsageControlDoc {
                pending_request_id: Some("01DAEMON".into()),
                ..Default::default()
            },
        );
        let mut app = remote_app();
        app.submit_reset(codex_pos, &view);
        match app.pending_control.as_ref().expect("queued") {
            ControlOp::Reset { request_id, .. } => assert_eq!(request_id, "01DAEMON"),
            other => panic!("expected a redemption, got {other:?}"),
        }
    }

    /// A refused queue must not leave a phantom hold: with another control
    /// operation in flight, `y` on the gate queues NOTHING, and the client
    /// must not start holding a redemption id it never sent. An id it was
    /// already holding stays exactly as it was.
    #[test]
    fn a_busy_queue_creates_no_phantom_pending_redemption() {
        let view = control_view();
        let order = view.display_order(Default::default(), SystemTime::now());
        let codex_pos = order
            .iter()
            .position(|&i| view.snapshot.accounts[i].credential_kind == "codex")
            .expect("codex row");

        // Busy flag 1: an operation is already running.
        let mut app = remote_app();
        app.control_inflight = true;
        app.submit_reset(codex_pos, &view);
        assert_eq!(app.pending_control, None, "nothing queued while in flight");
        assert!(
            app.pending_redemption.is_none(),
            "no hold for a redemption that was never sent"
        );

        // Busy flag 2: an operation is queued but not yet drained.
        let mut app = remote_app();
        app.pending_control = Some(ControlOp::Refresh { account: None });
        app.submit_reset(codex_pos, &view);
        assert_eq!(
            app.pending_control,
            Some(ControlOp::Refresh { account: None }),
            "the queued refresh is not displaced"
        );
        assert!(app.pending_redemption.is_none());

        // An EXISTING hold survives a refused attempt untouched.
        let mut app = remote_app();
        app.control_inflight = true;
        app.pending_redemption = Some(PendingRedemption {
            account: "codex:c@x.com".into(),
            request_id: "01HELD".into(),
            credit_id: Some("c1".into()),
        });
        app.submit_reset(codex_pos, &view);
        assert_eq!(
            app.pending_redemption,
            Some(PendingRedemption {
                account: "codex:c@x.com".into(),
                request_id: "01HELD".into(),
                credit_id: Some("c1".into()),
            }),
            "a refused attempt rewrites nothing"
        );
    }

    /// Receipt-close failure (R1): upstream reached a TERMINAL outcome but the
    /// daemon could not release its durable pending receipt, so it reports the
    /// redemption as still pending. That is a SUCCESS with a warning — the
    /// client keeps the safe retry identity and never re-offers the spend as a
    /// new one.
    #[test]
    fn terminal_outcome_that_is_still_pending_keeps_the_retry_identity() {
        let response: crate::proxy::usage_controls::ConsumeResponse =
            serde_json::from_value(serde_json::json!({
                "outcome": "reset",
                "request_id": "01RID",
                "windows_reset": 1,
                "usage_control": { "pending_request_id": "01RID" },
            }))
            .expect("consume response");
        let result = consume_result("codex:c@x.com", response);
        assert!(
            result.resolved.is_none(),
            "a receipt the daemon still reports as pending is not resolved"
        );
        assert_eq!(
            result.hold.as_ref().map(|p| p.request_id.clone()),
            Some("01RID".into()),
            "the safe retry identity is kept"
        );
        assert!(
            result.message.text.contains("redeemed"),
            "{:?}",
            result.message
        );
        assert!(
            result.message.text.contains("01RID"),
            "{:?}",
            result.message
        );
        // A success whose receipt is still open is a warning, not a plain ok.
        assert_eq!(result.message.outcome, twolab_tui::banner::Outcome::Warn);

        // The normal terminal case still resolves.
        let clean: crate::proxy::usage_controls::ConsumeResponse =
            serde_json::from_value(serde_json::json!({
                "outcome": "reset", "request_id": "01RID", "windows_reset": 1,
            }))
            .expect("consume response");
        let result = consume_result("codex:c@x.com", clean);
        assert_eq!(result.resolved.as_deref(), Some("codex:c@x.com"));
        assert!(result.hold.is_none());
    }

    /// Closing the dialog is NOT abandoning: the held key survives, and
    /// reopening the gate offers that same id.
    #[test]
    fn closing_the_dialog_keeps_the_pending_redemption() {
        let view = control_view();
        let order = view.display_order(Default::default(), SystemTime::now());
        let codex_pos = order
            .iter()
            .position(|&i| view.snapshot.accounts[i].credential_kind == "codex")
            .expect("codex row");
        let mut app = remote_app();
        app.pending_redemption = Some(PendingRedemption {
            account: "codex:c@x.com".into(),
            request_id: "01HELD".into(),
            credit_id: None,
        });
        app.mode = Mode::ConfirmReset { idx: codex_pos };
        app.on_key_confirm_reset(KeyCode::Esc, codex_pos, Some(&view));
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(
            app.pending_redemption
                .as_ref()
                .map(|p| p.request_id.clone()),
            Some("01HELD".into()),
            "closing the dialog cannot clear an unresolved redemption"
        );
        // Reopening names that id instead of a fresh prompt.
        on_account(&mut app, &view, "codex:c@x.com");
        app.on_key_accounts(KeyCode::Char('R'), Some(&view));
        let frame = render_app(&mut app, &view, 100, 30);
        assert!(frame.contains("01HELD"), "{frame}");
    }

    /// Only a TERMINAL outcome releases the held key; an uncertain one
    /// replaces it (and the single-flight slot is freed either way).
    #[test]
    fn control_results_hold_uncertain_ids_and_release_terminal_ones() {
        let mut app = remote_app();
        app.control_inflight = true;
        app.apply_control_result(ControlResult {
            message: StatusMsg::fail("uncertain"),
            hold: Some(PendingRedemption {
                account: "codex:c@x.com".into(),
                request_id: "01RID".into(),
                credit_id: None,
            }),
            resolved: None,
        });
        assert!(!app.control_inflight, "the slot is freed");
        assert_eq!(
            app.pending_redemption
                .as_ref()
                .map(|p| p.request_id.clone()),
            Some("01RID".into())
        );

        // A terminal outcome for ANOTHER account leaves it held.
        app.apply_control_result(ControlResult {
            message: StatusMsg::ok("done"),
            hold: None,
            resolved: Some("claude:a@x.com".into()),
        });
        assert!(app.pending_redemption.is_some());

        // A terminal outcome for THIS account releases it.
        app.apply_control_result(ControlResult {
            message: StatusMsg::ok("done"),
            hold: None,
            resolved: Some("codex:c@x.com".into()),
        });
        assert!(app.pending_redemption.is_none());
    }

    /// Status lines: a partial refresh failure is never summarized into a
    /// green — its outcome is `fail` and every failed account keeps its own
    /// line —, the redemption outcomes stay distinct in text and outcome, a
    /// post-success stale read is a warning ON a success, and a switch shows
    /// its refresh warning separately from the switch result.
    #[test]
    fn control_status_lines_never_flatten_failures_into_success() {
        use crate::auth::codex_usage::ResetOutcome;
        use crate::proxy::usage_controls::{ConsumeResponse, RefreshResponse, SwitchResponse};
        use twolab_tui::banner::Outcome;

        // Built through serde, not struct literals: these are the daemon's
        // wire types, and pinning their exact field SET here would break on
        // every additive field the backend adds.
        let response: RefreshResponse = serde_json::from_value(serde_json::json!({
            "ok": false,
            "results": [
                { "account": "codex:c@x.com", "ok": true, "provider": "codex",
                  "usage_control": { "available_resets": 3 } },
                { "account": "claude:a@x.com", "ok": false, "provider": "oauth",
                  "error": "upstream 502" },
            ],
        }))
        .expect("refresh response");
        let message = refresh_message(&response);
        assert_eq!(message.outcome, Outcome::Fail, "{message:?}");
        assert!(message.text.contains("1 ok, 1 FAILED"), "{message:?}");
        assert_eq!(
            message.lines,
            vec!["claude:a@x.com: upstream 502".to_string()],
            "the failure is its own line, account and error: {message:?}"
        );
        // A single-account failure stays one line, the error in it.
        let lone: RefreshResponse = serde_json::from_value(serde_json::json!({
            "ok": false,
            "results": [
                { "account": "claude:a@x.com", "ok": false, "provider": "oauth",
                  "error": "upstream 502" },
            ],
        }))
        .expect("refresh response");
        let lone = refresh_message(&lone);
        assert_eq!(lone.outcome, Outcome::Fail);
        assert!(lone.lines.is_empty(), "{lone:?}");
        assert!(
            lone.text.contains("claude:a@x.com") && lone.text.contains("upstream 502"),
            "{lone:?}"
        );

        // Single-account success names the inventory it observed.
        let one: RefreshResponse = serde_json::from_value(serde_json::json!({
            "ok": true,
            "results": [
                { "account": "codex:c@x.com", "ok": true, "provider": "codex",
                  "usage_control": { "available_resets": 3, "applicable_resets": 0 } },
            ],
        }))
        .expect("refresh response");
        let message = refresh_message(&one);
        assert_eq!(message.outcome, Outcome::Ok);
        assert!(message.text.contains("3 owned"), "{message:?}");
        assert!(message.text.contains("0 applicable now"), "{message:?}");

        let consume = |outcome: ResetOutcome, refresh_warning: Option<&str>| {
            serde_json::from_value::<ConsumeResponse>(serde_json::json!({
                "outcome": outcome, "request_id": "01RID", "windows_reset": 1,
                "refresh_warning": refresh_warning,
            }))
            .expect("consume response")
        };
        for (outcome, text, expected) in [
            (ResetOutcome::Reset, "redeemed", Outcome::Ok),
            (
                ResetOutcome::AlreadyRedeemed,
                "no second reset",
                Outcome::Warn,
            ),
            (
                ResetOutcome::NothingToReset,
                "nothing to reset",
                Outcome::Warn,
            ),
            (ResetOutcome::NoCredit, "no reset credit", Outcome::Fail),
            (ResetOutcome::Cooldown, "cooldown", Outcome::Fail),
        ] {
            let message = consume_message("c", &consume(outcome, None));
            assert!(message.text.contains(text), "{message:?}");
            assert_eq!(message.outcome, expected, "{message:?}");
        }
        // A failed follow-up read rides on the SUCCESS, not instead of it.
        let stale = consume_message("c", &consume(ResetOutcome::Reset, Some("read failed")));
        assert!(
            stale.text.contains("redeemed") && stale.text.contains("WARNING"),
            "{stale:?}"
        );
        assert_eq!(stale.outcome, Outcome::Warn, "{stale:?}");

        let switched = switch_message(
            &serde_json::from_value::<SwitchResponse>(serde_json::json!({
                "ok": true, "current": "codex:c@x.com",
                "refresh_warning": "usage read timed out",
            }))
            .expect("switch response"),
        );
        assert!(switched.text.contains("switched to"), "{switched:?}");
        assert!(switched.text.contains("WARNING"), "{switched:?}");
        assert!(
            switched.text.contains("usage read timed out"),
            "{switched:?}"
        );
        // The switch happened: a warning, not a failure.
        assert_eq!(switched.outcome, Outcome::Warn, "{switched:?}");
    }

    /// A refresh of several accounts with failures is a toast card with
    /// every failed account on its own line (it was one status row joined
    /// with ` · `, cut at 80 columns and gone after 5 s): the outcome's word
    /// in the border, `+N more` past four lines, the footer row left free —
    /// and the card goes after its 8 s on the dashboard's own clock.
    #[test]
    fn refresh_failures_are_a_toast_with_a_line_per_account() {
        use crate::proxy::usage_controls::RefreshResponse;
        let view = control_view();
        let mut app = remote_app();
        let mut results = vec![serde_json::json!({
            "account": "codex:c@x.com", "ok": true, "provider": "codex",
        })];
        results.extend((2..=6).map(|n| {
            serde_json::json!({
                "account": format!("claude:a{n}@x.com"), "ok": false,
                "provider": "oauth", "error": format!("upstream 50{n}"),
            })
        }));
        let response: RefreshResponse =
            serde_json::from_value(serde_json::json!({ "ok": false, "results": results }))
                .expect("refresh response");
        app.control_inflight = true;
        app.apply_control_result(ControlResult {
            message: refresh_message(&response),
            hold: None,
            resolved: None,
        });
        assert_eq!(
            app.status_line(),
            None,
            "the footer row gives way to the card"
        );
        for (w, h) in [(80, 24), (179, 43)] {
            let frame = render_app(&mut app, &view, w, h);
            let rows: Vec<&str> = frame.lines().collect();
            assert!(
                rows.iter().any(|r| r.contains("┌ fail ")),
                "the outcome's word in the border:\n{frame}"
            );
            assert!(frame.contains("✗ refresh: 1 ok, 5 FAILED"), "{frame}");
            for n in 2..=4 {
                let line = format!("claude:a{n}@x.com: upstream 50{n}");
                assert!(
                    rows.iter().any(|r| r.contains(&line)),
                    "{line} on its own line:\n{frame}"
                );
            }
            assert!(frame.contains("+2 more"), "{frame}");
            assert!(!frame.contains("claude:a6@x.com"), "{frame}");
        }
        // Past the failure's 8 s the card is gone; the draw only sees the
        // clock the chrome carries.
        let later = app.chrome_at(app.started + Duration::from_secs(9));
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).expect("terminal");
        let mut hits = None;
        terminal
            .draw(|frame| ui::draw(frame, Some(&view), &later, &app.screens, &mut hits))
            .expect("draw");
        let text = format!("{:?}", terminal.backend().buffer());
        assert!(!text.contains("FAILED"), "{text}");
    }

    /// A toast lies over the accounts table: a left click on it takes it
    /// down instead of opening the account modal of the row beneath (it
    /// used to pass through), and any other press on it is swallowed too.
    /// With the toast gone, the same cell is the row again.
    #[test]
    fn a_click_on_a_toast_takes_it_down_and_never_reaches_the_row_beneath() {
        let view = control_view();
        let mut app = remote_app();
        app.screen = Screen::Accounts;
        let lines = (2..=6)
            .map(|n| format!("claude:a{n}@x.com: upstream 50{n}"))
            .collect();
        app.set_status(StatusMsg::fail("refresh: 1 ok, 5 FAILED").with_lines(lines));
        let rows = draw_and_adopt(&mut app, &view, 150, 43);
        let toast = app
            .hits
            .iter()
            .find(|(_, t)| matches!(t, ui::ClickTarget::Toast(_)))
            .map(|(rect, _)| rect)
            .expect("the toast is a click target");
        let (x, y) = app
            .hits
            .iter()
            .filter(|(_, t)| matches!(t, ui::ClickTarget::AccountRow(_)))
            .find_map(|(row, _)| {
                let both = row.intersection(toast);
                (!both.is_empty()).then_some((both.x, both.y))
            })
            .unwrap_or_else(|| panic!("the toast lies over a row:\n{}", rows.join("\n")));
        assert!(rows.iter().any(|r| r.contains("5 FAILED")), "{rows:#?}");
        // A right click on it neither opens the row's menu nor takes it down.
        assert!(app.on_mouse(
            mouse(MouseEventKind::Down(MouseButton::Right), x, y),
            Some(&view)
        ));
        assert_eq!(app.mode, Mode::Normal);
        assert!(!app.toasts.is_empty(), "a right click keeps the toast");
        assert!(app.on_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), x, y),
            Some(&view)
        ));
        assert_eq!(app.mode, Mode::Normal, "the row beneath stays shut");
        assert!(app.toasts.is_empty(), "the click took the toast down");
        let rows = draw_and_adopt(&mut app, &view, 150, 43);
        assert!(!rows.iter().any(|r| r.contains("5 FAILED")), "{rows:#?}");
        app.on_mouse(
            mouse(MouseEventKind::Down(MouseButton::Right), x, y),
            Some(&view),
        );
        assert!(
            matches!(app.mode, Mode::ContextMenu { .. }),
            "the row is clickable again"
        );
    }

    /// The connecting screen counts how long the attach has been retrying
    /// from the moment the link was lost — every further failed poll keeps
    /// the count going rather than restarting it.
    #[test]
    fn attach_wait_counts_from_the_loss_not_from_each_failed_poll() {
        let mut app = remote_app();
        if let Backend::Remote(remote) = &mut app.backend {
            remote.connected = true;
        }
        let ago = |secs| {
            Instant::now()
                .checked_sub(Duration::from_secs(secs))
                .expect("monotonic clock far enough from its origin")
        };
        app.link_since = ago(300);
        app.apply_fetch(FetchMsg::Lost);
        assert!(
            app.chrome_at(Instant::now()).attach_wait < Duration::from_secs(5),
            "lost now"
        );
        app.link_since = ago(30);
        app.apply_fetch(FetchMsg::Lost);
        let wait = app.chrome_at(Instant::now()).attach_wait;
        assert!(wait >= Duration::from_secs(30), "still retrying: {wait:?}");
    }

    /// The raw viewer's action flash says how it went and is aged by the
    /// app's clock when the frame's chrome is built: the draw no longer reads
    /// `Instant::now()`, and the flash lives as long as the status row's.
    #[test]
    fn raw_flash_carries_its_outcome_and_ages_on_the_app_clock() {
        let view = control_view();
        let mut app = remote_app();
        let now = Instant::now();
        app.raw_modal = Some(RawModal {
            id: 7,
            generation: 1,
            title: "raw".into(),
            tab: 0,
            scroll: 0,
            view: Default::default(),
            spin: 0,
            since: Duration::ZERO,
            flash: Some((StatusMsg::fail("clipboard tool not found"), now)),
            state: RawModalState::Failed("gone".into()),
        });
        let frame = render_app(&mut app, &view, 80, 24);
        assert!(frame.contains("✗ fail clipboard tool not found"), "{frame}");
        // Still there just before the status TTL, gone at it.
        let before = app.chrome_at(now + STATUS_TTL - Duration::from_millis(1));
        assert!(before
            .raw_modal
            .as_ref()
            .and_then(|m| m.flash.as_ref())
            .is_some());
        let after = app.chrome_at(now + STATUS_TTL);
        assert!(after
            .raw_modal
            .as_ref()
            .and_then(|m| m.flash.as_ref())
            .is_none());
        app.raw_modal.as_mut().expect("modal").flash =
            Some((StatusMsg::ok("copied 4 bytes → pbcopy"), now));
        let frame = render_app(&mut app, &view, 80, 24);
        assert!(frame.contains("✓ ok   copied 4 bytes → pbcopy"), "{frame}");
    }

    /// A daemon error that carries an id (uncertain / pending) is held for an
    /// explicit same-key retry; every other refusal spent nothing and holds
    /// nothing.
    #[test]
    fn control_errors_hold_only_the_ids_that_must_be_retried() {
        use crate::proxy::usage_controls::UsageControlError as E;
        let uncertain = control_error_result(
            "codex:c@x.com",
            &E::Uncertain {
                message: "timeout".into(),
                request_id: "01RID".into(),
            },
        );
        assert_eq!(
            uncertain.hold.as_ref().map(|p| p.request_id.clone()),
            Some("01RID".into())
        );
        assert!(
            uncertain.message.text.contains("UNCERTAIN"),
            "{:?}",
            uncertain.message
        );
        assert_eq!(uncertain.message.outcome, twolab_tui::banner::Outcome::Fail);

        let pending = control_error_result(
            "codex:c@x.com",
            &E::Pending {
                account: "codex:c@x.com".into(),
                request_id: "01OLD".into(),
                credit_id: Some("cred-1".into()),
            },
        );
        assert_eq!(
            pending.hold.as_ref().map(|p| p.request_id.clone()),
            Some("01OLD".into())
        );

        // A plain refusal (busy / unsupported / no credit) holds nothing.
        let busy = control_error_result("codex:c@x.com", &E::Busy("codex:c@x.com".into()));
        assert!(busy.hold.is_none());
        assert!(busy.resolved.is_none());
    }

    /// A stand-in for the attached daemon: every request gets `status` and
    /// `body` after `delay`.
    async fn fake_daemon(delay: Duration, status: u16, body: String) -> String {
        let app = axum::Router::new().fallback(move || {
            let body = body.clone();
            async move {
                tokio::time::sleep(delay).await;
                (http::StatusCode::from_u16(status).expect("status"), body)
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let base = format!("http://{}", listener.local_addr().expect("addr"));
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        base
    }

    /// The daemon's typed error body.
    fn typed(code: &str) -> String {
        serde_json::json!({"type": "error", "error": {"type": code, "message": "said no"}})
            .to_string()
    }

    fn display_pos(view: &DashboardView, account: &str) -> usize {
        view.display_order(Default::default(), SystemTime::now())
            .iter()
            .position(|&i| view.snapshot.accounts[i].id.0 == account)
            .expect("row")
    }

    /// `y` on the codex row, answered by the daemon at `base`. Returns the
    /// request id that was sent.
    async fn redeem_attached(app: &mut App, view: &DashboardView, base: &str) -> String {
        app.submit_reset(display_pos(view, "codex:c@x.com"), view);
        let op = app.take_pending_control().expect("queued redemption");
        let ControlOp::Reset { request_id, .. } = op.clone() else {
            panic!("expected a redemption, got {op:?}");
        };
        let result = run_control_remote(&reqwest::Client::new(), base, None, op).await;
        app.apply_control_result(result);
        request_id
    }

    fn held(account: &str, request_id: &str) -> PendingRedemption {
        PendingRedemption {
            account: account.into(),
            request_id: request_id.into(),
            credit_id: None,
        }
    }

    /// The web client's rule (`webui/test/subscriptions.test.mjs`, "a
    /// pre-spend refusal releases only a newly created request"): a typed
    /// refusal that spent nothing releases the request THIS action created,
    /// so the card does not call it unresolved. A refused retry cannot settle
    /// an earlier, possibly spent request, and another account's older hold
    /// survives too.
    #[tokio::test]
    async fn reset_safety_refusal_releases_only_the_request_it_created() {
        let view = control_view();
        for (status, code) in [
            (409, "no_credit_available"),
            (409, "busy"),
            (409, "account_changed"),
            (400, "invalid_request"),
            (404, "unknown_account"),
            (422, "unsupported"),
            (500, "persistence_error"),
        ] {
            let base = fake_daemon(Duration::ZERO, status, typed(code)).await;
            let mut app = remote_app();
            redeem_attached(&mut app, &view, &base).await;
            assert_eq!(app.pending_redemption, None, "{code}: nothing was spent");
            app.mode = Mode::ConfirmReset {
                idx: display_pos(&view, "codex:c@x.com"),
            };
            let frame = render_app(&mut app, &view, 80, 24);
            assert!(!frame.contains("UNRESOLVED"), "{code}: {frame}");

            for older in [
                held("codex:c@x.com", "01OLD"),
                held("claude:a@x.com", "01A"),
            ] {
                app.pending_redemption = Some(older.clone());
                let sent = redeem_attached(&mut app, &view, &base).await;
                assert_eq!(
                    sent == older.request_id,
                    older.account == "codex:c@x.com",
                    "{code}: only its own account's id is retried"
                );
                assert_eq!(app.pending_redemption, Some(older), "{code}");
            }
        }
    }

    /// Everything that is not the daemon's typed pre-spend refusal leaves the
    /// outcome unknown: a proxy's 502 page, a daemon code on another status,
    /// an unlisted code. The id is kept and named, and a later refusal of its
    /// retry does not release it.
    #[tokio::test]
    async fn reset_safety_unproven_refusal_keeps_the_request_id() {
        let view = control_view();
        let busy = fake_daemon(Duration::ZERO, 409, typed("busy")).await;
        for (status, body) in [
            (502, "<html>502 Bad Gateway</html>".to_string()),
            (409, "{}".to_string()),
            (502, typed("no_credit_available")),
            (502, typed("upstream_error")),
            (500, typed("unknown")),
            // An id in the answer is not the one that was sent: a retry under
            // it would be a second redemption.
            (502, r#"{"request_id":"01OTHER"}"#.to_string()),
            (
                502,
                r#"{"error":{"type":"uncertain"},"request_id":"01OTHER"}"#.to_string(),
            ),
        ] {
            let base = fake_daemon(Duration::ZERO, status, body.clone()).await;
            let mut app = remote_app();
            let sent = redeem_attached(&mut app, &view, &base).await;
            let status_line = app.status_line().expect("outcome").to_string();
            assert!(!status_line.contains("refused"), "{body}: {status_line}");
            assert!(status_line.contains("UNCERTAIN"), "{body}: {status_line}");
            assert!(status_line.contains(&sent), "{body}: {status_line}");
            assert_eq!(
                app.pending_redemption,
                Some(held("codex:c@x.com", &sent)),
                "{body}"
            );
            let retried = redeem_attached(&mut app, &view, &busy).await;
            assert_eq!(retried, sent, "{body}: the retry keeps the id");
            assert_eq!(
                app.pending_redemption,
                Some(held("codex:c@x.com", &sent)),
                "{body}: a refused retry settles nothing"
            );
        }
    }

    /// Two accounts can each hold an unresolved redemption. Starting the
    /// second must not drop the first: its card and its `y` would then offer
    /// a NEW redemption and spend a second reset.
    #[tokio::test]
    async fn reset_safety_two_accounts_each_keep_their_unresolved_request() {
        let view = control_view();
        let base = fake_daemon(Duration::ZERO, 502, "<html>".into()).await;
        let mut app = remote_app();
        app.pending_redemption = Some(held("claude:a@x.com", "01A"));
        let sent = redeem_attached(&mut app, &view, &base).await;
        let claude = display_pos(&view, "claude:a@x.com");
        for (account, id) in [("claude:a@x.com", "01A"), ("codex:c@x.com", sent.as_str())] {
            let idx = on_account(&mut app, &view, account);
            app.mode = Mode::ConfirmReset { idx };
            let frame = render_app(&mut app, &view, 80, 24);
            assert!(frame.contains(id), "{account}: {frame}");
        }
        app.on_key_confirm_reset(KeyCode::Char('y'), claude, Some(&view));
        match app.take_pending_control() {
            Some(ControlOp::Reset { request_id, .. }) => assert_eq!(request_id, "01A"),
            other => panic!("expected the held redemption, got {other:?}"),
        }
    }

    /// The in-process daemon follows the same rule as an attached one.
    #[tokio::test]
    async fn reset_safety_local_refusal_releases_the_request_it_created() {
        let view = control_view();
        let accounts = vec![crate::config::AccountConfig {
            name: "codex:c@x.com".into(),
            credential: crate::config::AccountCredential::Codex {
                account_id: "acct-c".into(),
                access_token: "at-c".into(),
                refresh_token: "rt-c".into(),
                expires_at_ms: 0,
                last_refresh_ms: None,
            },
        }];
        let mut config = crate::config::Config {
            accounts,
            ..Default::default()
        };
        // Nothing listens here: the inventory read fails before any spend.
        config.codex.upstream = "http://127.0.0.1:1/backend-api/codex".into();
        let pool = crate::scheduler::AccountPool::new(&config.accounts);
        let mut state =
            crate::proxy::server::AppState::new(config, pool, None, None).expect("state");
        state.config_path = None;
        let redeem = |state: crate::proxy::server::AppState| {
            let view = &view;
            async move {
                let mut app = remote_app();
                app.submit_reset(display_pos(view, "codex:c@x.com"), view);
                let op = app.take_pending_control().expect("queued redemption");
                let result = run_control_local(&state, op).await;
                app.apply_control_result(result);
                app
            }
        };

        // No receipt can be written: refused before the provider call.
        state.usage_control_state_path = None;
        let app = redeem(state.clone()).await;
        assert_eq!(app.pending_redemption, None, "{:?}", app.status_line());

        // `upstream_error` is not on the list: the id is kept and named.
        state.usage_control_state_path =
            Some(std::env::temp_dir().join(format!("llmux-tui-reset-{}.json", ulid::Ulid::new())));
        let app = redeem(state).await;
        let kept = app.pending_redemption.clone().expect("the id is kept");
        assert!(
            app.status_line()
                .is_some_and(|s| s.contains(&kept.request_id)),
            "{:?}",
            app.status_line()
        );
    }

    /// After a TUI restart only the daemon knows the pending redemption. The
    /// gate opens on it and names its id, because that is what `y` retries.
    #[test]
    fn reset_safety_card_names_the_redemption_the_daemon_holds() {
        let mut view = control_view();
        let mut doc = control_doc(Some(3), None);
        doc.pending_request_id = Some("01DAEMON".into());
        view.usage_controls.insert("codex:c@x.com".into(), doc);
        let mut app = remote_app();
        on_account(&mut app, &view, "codex:c@x.com");
        app.on_key_accounts(KeyCode::Char('R'), Some(&view));
        let idx = display_pos(&view, "codex:c@x.com");
        assert_eq!(app.mode, Mode::ConfirmReset { idx });
        for (w, h) in [(80, 24), (179, 43)] {
            let frame = render_app(&mut app, &view, w, h);
            assert!(frame.contains("not known whether"), "{frame}");
            assert!(frame.contains("01DAEMON"), "{frame}");
            assert!(frame.contains("y  Ask again"), "{frame}");
            assert!(!frame.contains("Reset the quota"), "{frame}");
        }
        // Closing it does not claim there is nothing outstanding.
        app.on_key_confirm_reset(KeyCode::Esc, idx, Some(&view));
        assert!(
            app.status_line()
                .is_some_and(|s| s.contains("still unknown") && !s.contains("Nothing was spent")),
            "{:?}",
            app.status_line()
        );
        app.submit_reset(idx, &view);
        let op = app.take_pending_control().expect("queued redemption");
        let ControlOp::Reset {
            request_id, fresh, ..
        } = op
        else {
            panic!("expected a redemption, got {op:?}");
        };
        assert_eq!((request_id.as_str(), fresh), ("01DAEMON", false));
    }

    /// The attach client's short total timeout is for the 1 s document poll.
    /// Refresh, redeem and switch each wait on several upstream calls, so they
    /// carry their own: a slow success must not read as a failure.
    #[tokio::test]
    async fn reset_safety_attach_controls_outlive_the_poll_timeout() {
        let poll_client = reqwest::Client::builder()
            .timeout(Duration::from_millis(100))
            .build()
            .expect("client");
        let account = || "codex:c@x.com".to_string();
        for (op, body) in [
            (
                ControlOp::Refresh { account: None },
                serde_json::json!({"ok": true, "results": [{"account": account(), "ok": true}]}),
            ),
            (
                ControlOp::Refresh {
                    account: Some(account()),
                },
                serde_json::json!({"ok": true, "results": [{"account": account(), "ok": true}]}),
            ),
            (
                ControlOp::Switch { account: account() },
                serde_json::json!({"ok": true, "current": account()}),
            ),
        ] {
            let base = fake_daemon(Duration::from_millis(400), 200, body.to_string()).await;
            let result = run_control_remote(&poll_client, &base, None, op.clone()).await;
            assert_eq!(
                result.message.outcome,
                twolab_tui::banner::Outcome::Ok,
                "{op:?}: {:?}",
                result.message
            );
        }

        let view = control_view();
        let mut app = remote_app();
        app.submit_reset(display_pos(&view, "codex:c@x.com"), &view);
        let op = app.take_pending_control().expect("queued redemption");
        let body = serde_json::json!({
            "outcome": "reset", "request_id": "01RID", "windows_reset": 1,
        });
        let base = fake_daemon(Duration::from_millis(400), 200, body.to_string()).await;
        let result = run_control_remote(&poll_client, &base, None, op).await;
        app.apply_control_result(result);
        assert_eq!(app.pending_redemption, None, "{:?}", app.status_line());
        assert!(
            app.status_line().is_some_and(|s| s.contains("redeemed")),
            "{:?}",
            app.status_line()
        );
    }

    /// A longer wait must not hold up the dashboard: the call runs in its own
    /// task, so keys and frames keep working until its outcome is delivered.
    #[tokio::test]
    async fn reset_safety_ui_answers_while_a_control_call_runs() {
        let view = control_view();
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let released = std::sync::Arc::new(tokio::sync::Mutex::new(Some(released)));
        let router = axum::Router::new().fallback(move || {
            let released = released.clone();
            async move {
                if let Some(released) = released.lock().await.take() {
                    let _ = released.await;
                }
                r#"{"ok":true,"results":[{"account":"codex:c@x.com","ok":true}]}"#
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let base = format!("http://{}", listener.local_addr().expect("addr"));
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        let mut app = remote_app();
        if let Backend::Remote(remote) = &mut app.backend {
            remote.base_url = base;
        }
        let (tx, mut rx) = mpsc::channel::<(bool, ControlResult)>(1);
        app.control_tx = Some(tx);
        app.screen = Screen::Accounts;
        app.on_key_accounts(KeyCode::Char('f'), Some(&view));
        let op = app.take_pending_control().expect("queued refresh");
        app.spawn_control(op);

        // Still running: the gate opens, closes and draws.
        assert!(rx.try_recv().is_err(), "the call is still running");
        on_account(&mut app, &view, "codex:c@x.com");
        app.on_key_accounts(KeyCode::Char('R'), Some(&view));
        assert!(matches!(app.mode, Mode::ConfirmReset { .. }));
        assert!(render_app(&mut app, &view, 80, 24).contains("Reset the quota"));
        app.on_key(press(KeyCode::Esc), Some(&view));
        assert_eq!(app.mode, Mode::Normal);

        release.send(()).expect("the daemon is waiting");
        assert!(app.refresh_all_inflight, "its own slot, still taken");
        assert!(!app.control_inflight, "a switch or redemption may start");
        let (refresh_all, result) = rx.recv().await.expect("delivered");
        app.control_finished(refresh_all, result);
        assert!(!app.refresh_all_inflight, "the slot is free again");
    }

    /// `.prd/16`: with 0 applicable the card says, before `y`, that upstream
    /// may answer nothing_to_reset or no_credit. The choices still fit.
    #[test]
    fn reset_safety_card_warns_when_nothing_is_applicable() {
        let mut view = control_view();
        view.usage_controls
            .insert("codex:c@x.com".into(), control_doc(Some(3), None));
        let mut app = remote_app();
        on_account(&mut app, &view, "codex:c@x.com");
        app.mode = Mode::ConfirmReset {
            idx: display_pos(&view, "codex:c@x.com"),
        };
        for (w, h) in [(80, 24), (179, 43)] {
            let frame = render_app(&mut app, &view, w, h);
            assert!(frame.contains("nothing_to_reset"), "{frame}");
            assert!(frame.contains("no_credit"), "{frame}");
            assert!(frame.contains("y  Use one credit"), "{frame}");
            assert!(frame.contains("n  Keep it"), "{frame}");
        }
        for applicable in [Some(1), None] {
            let mut doc = control_doc(Some(3), None);
            doc.applicable_resets = applicable;
            view.usage_controls.insert("codex:c@x.com".into(), doc);
            let frame = render_app(&mut app, &view, 80, 24);
            assert!(!frame.contains("nothing_to_reset"), "{frame}");
        }
    }

    /// A client key row as the dashboard document carries it.
    fn key_row(id: &str, name: &str) -> crate::dashboard::KeyRowDoc {
        crate::dashboard::KeyRowDoc {
            id: id.into(),
            name: name.into(),
            email: None,
            kind: "default".into(),
            key_prefix: "lmk-test".into(),
            suspended: false,
            created_at_ms: 1,
            revoked_at_ms: None,
            retired_secret: None,
        }
    }

    /// The switcher's one account in `key:k-b` (key `Bravo`), keys `zed`,
    /// `Alpha`, `Bravo` and a revoked `Gone`, and the named pool `lent`.
    fn pool_picker_view() -> DashboardView {
        let mut view = empty_view();
        view.snapshot.accounts = two_account_view().snapshot.accounts;
        view.snapshot.accounts.truncate(1);
        view.snapshot.accounts[0].id.0 = "claude:me@example.com".into();
        view.snapshot.accounts[0].pool = crate::scheduler::PoolId::for_key("k-b");
        view.pool_labels
            .insert("claude:me@example.com".into(), "Bravo".into());
        let mut gone = key_row("k-r", "Gone");
        gone.revoked_at_ms = Some(2);
        view.client_keys = vec![
            key_row("k-c", "zed"),
            key_row("k-a", "Alpha"),
            gone,
            key_row("k-b", "Bravo"),
        ];
        view.named_pools = vec!["lent".into()];
        view
    }

    /// The app in the switcher on row 0 with the pool picker opened by `d`.
    fn open_pool_picker(view: &DashboardView) -> App {
        let mut app = remote_app();
        on_account(&mut app, view, "claude:me@example.com");
        app.on_key(press(KeyCode::Char('d')), Some(view));
        app
    }

    /// The line of `frame` that has `text`.
    fn row_of(frame: &str, text: &str) -> Option<usize> {
        frame.lines().position(|line| line.contains(text))
    }

    /// A key on the client-key table, or on its open model picker.
    fn keys_key(app: &mut App, code: KeyCode) {
        app.screen = Screen::Usage;
        app.screens.usage.by = By::Key;
        app.on_key(press(code), Some(&empty_view()));
    }

    fn queued_pool(app: &App) -> Option<PoolAssign> {
        match &app.backend {
            Backend::Remote(remote) => remote.pending_pool.clone(),
            Backend::Local(_) => None,
        }
    }

    /// `d` opens a card titled with the account: `Global`, the live keys by
    /// name (the revoked one absent), then the named pool, the account's own
    /// pool marked current and under the cursor; the footer lists its keys.
    #[test]
    fn pool_picker_lists_global_live_keys_and_named_pools_marking_the_current() {
        let view = pool_picker_view();
        let mut app = open_pool_picker(&view);
        assert_eq!(app.mode, Mode::PoolPicker { idx: 0, item: 2 });
        let frame = render_app(&mut app, &view, 100, 30);
        assert!(frame.contains("Who me@example.com is for"), "{frame}");
        let rows: Vec<usize> = ["Global", "Alpha", "Bravo (current)", "zed", "lent"]
            .iter()
            .map(|text| row_of(&frame, text).unwrap_or_else(|| panic!("{text}:\n{frame}")))
            .collect();
        assert!(rows.windows(2).all(|w| w[0] < w[1]), "{rows:?}\n{frame}");
        assert!(
            !frame.contains("Gone"),
            "a revoked key is not offered:\n{frame}"
        );
        let cursor = frame.lines().nth(rows[2]).unwrap_or_default();
        assert!(cursor.contains('›'), "cursor on the current row:\n{frame}");
        assert!(frame.contains("Enter assign"), "{frame}");
        assert!(frame.contains("u until its week resets"), "{frame}");
        assert!(frame.contains("Esc close"), "{frame}");
    }

    /// Enter queues `key:<id>`, `u` the same with `until: "reset"`, Global
    /// queues `shared` (reached UP from a key row, so the cursor drawn is the
    /// row assigned), Esc queues nothing; the picker stays open until the
    /// daemon answers, and a stray key neither assigns nor closes it.
    #[test]
    fn pool_picker_enter_u_global_and_esc_queue_the_right_assign() {
        let view = pool_picker_view();
        let account = "claude:me@example.com";

        let mut app = open_pool_picker(&view);
        app.on_key(press(KeyCode::Up), Some(&view));
        app.on_key(press(KeyCode::Enter), Some(&view));
        let assign = queued_pool(&app).expect("queued");
        assert_eq!(
            assign,
            PoolAssign {
                account: account.into(),
                pool: "key:k-a".into(),
                label: "Alpha".into(),
                until_reset: false,
            }
        );
        assert_eq!(
            assign.body(),
            serde_json::json!({"account": account, "pool": "key:k-a"})
        );
        assert_eq!(app.mode, Mode::PoolPicker { idx: 0, item: 1 });

        let mut app = open_pool_picker(&view);
        app.on_key(press(KeyCode::Char('j')), Some(&view));
        app.on_key(press(KeyCode::Char('u')), Some(&view));
        let assign = queued_pool(&app).expect("queued");
        assert_eq!(
            (assign.pool.as_str(), assign.until_reset),
            ("key:k-c", true)
        );
        assert_eq!(
            assign.body(),
            serde_json::json!({"account": account, "pool": "key:k-c", "until": "reset"})
        );

        let mut app = open_pool_picker(&view);
        app.on_key(press(KeyCode::Char('k')), Some(&view));
        app.on_key(press(KeyCode::Char('k')), Some(&view));
        app.on_key(press(KeyCode::Up), Some(&view));
        assert_eq!(
            app.mode,
            Mode::PoolPicker { idx: 0, item: 0 },
            "stops at the top"
        );
        let frame = render_app(&mut app, &view, 100, 30);
        let global = row_of(&frame, "Global").expect("global row");
        assert!(
            frame.lines().nth(global).unwrap_or_default().contains('›'),
            "the cursor drawn is on Global:\n{frame}"
        );
        app.on_key(press(KeyCode::Enter), Some(&view));
        assert_eq!(
            queued_pool(&app).map(|a| (a.pool, a.until_reset)),
            Some(("shared".into(), false))
        );

        let mut app = open_pool_picker(&view);
        for code in [KeyCode::Char('1'), KeyCode::Char('x'), KeyCode::Char('q')] {
            app.on_key(press(code), Some(&view));
            assert_eq!(app.mode, Mode::PoolPicker { idx: 0, item: 2 }, "{code:?}");
        }
        app.on_key(press(KeyCode::End), Some(&view));
        assert_eq!(app.mode, Mode::PoolPicker { idx: 0, item: 4 });
        app.on_key(press(KeyCode::Esc), Some(&view));
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(queued_pool(&app), None, "Esc queues nothing");
    }

    /// A team daemon has more keys than the card has rows: End reaches the
    /// last one, and it is drawn under the cursor.
    #[test]
    fn pool_picker_scrolls_to_the_last_of_many_keys() {
        let mut view = pool_picker_view();
        view.client_keys = (0..14)
            .map(|n| key_row(&format!("k-{n:02}"), &format!("key{n:02}")))
            .collect();
        let mut app = open_pool_picker(&view);
        app.on_key(press(KeyCode::End), Some(&view));
        assert_eq!(app.mode, Mode::PoolPicker { idx: 0, item: 15 });
        let frame = render_app(&mut app, &view, 100, 30);
        let last = row_of(&frame, "lent").expect("last row drawn");
        assert!(
            frame.lines().nth(last).unwrap_or_default().contains('›'),
            "{frame}"
        );
        app.on_key(press(KeyCode::PageUp), Some(&view));
        let Mode::PoolPicker { item, .. } = app.mode else {
            panic!("still open")
        };
        let frame = render_app(&mut app, &view, 100, 30);
        let label = format!("key{:02}", item - 1);
        let row = row_of(&frame, &label).unwrap_or_else(|| panic!("{label}:\n{frame}"));
        assert!(
            frame.lines().nth(row).unwrap_or_default().contains('›'),
            "{frame}"
        );
    }

    /// Attach mode: a 400 shows the daemon's message and keeps the picker
    /// open; a 200 closes it back to the switcher row.
    #[tokio::test]
    async fn remote_pool_refusal_shows_the_message_and_keeps_the_picker() {
        const REFUSAL: &str = r#"{"type":"error","error":{"type":"proxy_error","message":"the weekly reset of \"claude:me@example.com\" is less than an hour away, so a loan until reset would end at once"}}"#;
        let view = pool_picker_view();
        let mut app = open_pool_picker(&view);
        app.on_key(press(KeyCode::Up), Some(&view));
        app.on_key(press(KeyCode::Char('u')), Some(&view));
        let assign = app.take_pending_pool().expect("queued");
        let base = one_shot_settings_daemon("400 Bad Request", REFUSAL).await;
        if let Backend::Remote(remote) = &mut app.backend {
            remote.base_url = base;
        }
        app.perform_remote_pool(assign.clone()).await;
        assert_eq!(app.mode, Mode::PoolPicker { idx: 0, item: 1 }, "stays open");
        let (msg, _) = app.status.clone().expect("status");
        assert_eq!(msg.outcome, twolab_tui::banner::Outcome::Fail);
        assert!(
            msg.text.contains("less than an hour away"),
            "the daemon's message: {msg:?}"
        );
        let frame = render_app(&mut app, &view, 160, 30);
        assert!(frame.contains("less than an hour away"), "{frame}");
        assert!(frame.contains("Who me@example.com is for"), "{frame}");

        let base =
            one_shot_settings_daemon("200 OK", r#"{"ok":true,"entry":{"pool":"key:k-a"}}"#).await;
        if let Backend::Remote(remote) = &mut app.backend {
            remote.base_url = base;
        }
        app.perform_remote_pool(assign).await;
        assert_eq!(app.mode, Mode::Normal);
        let (msg, _) = app.status.clone().expect("status");
        assert_eq!(msg.outcome, twolab_tui::banner::Outcome::Ok);
        assert_eq!(
            msg.text,
            "moved claude:me@example.com to Alpha until its next reset"
        );
    }

    /// Local mode end to end, against an in-process daemon on a throwaway
    /// config: `d`, the key, Enter moves the subscription — the next document
    /// shows the key's name in the `pool` column and the config holds the
    /// assignment; `u` on Global is refused with the daemon's reason and the
    /// picker stays open.
    #[tokio::test]
    async fn local_pool_picker_assigns_and_the_pool_column_follows() {
        struct Scratch(std::path::PathBuf);
        impl Drop for Scratch {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = Scratch(
            std::env::temp_dir().join(format!("llmux-tui-pool-{}-{nanos}", std::process::id())),
        );
        std::fs::create_dir_all(&dir.0).expect("scratch dir");
        let path = dir.0.join("llmux.json");
        let account = |name: &str| crate::config::AccountConfig {
            name: name.into(),
            credential: crate::config::AccountCredential::Oauth {
                account_uuid: format!("uuid-{name}"),
                access_token: format!("at-{name}"),
                refresh_token: format!("rt-{name}"),
                expires_at_ms: 0,
                tier: None,
                last_refresh_ms: None,
                login_expires_at_ms: None,
            },
        };
        let key = |id: &str, name: &str, revoked: Option<u64>| crate::config::ClientKey {
            id: id.into(),
            name: name.into(),
            email: None,
            kind: crate::config::ClientKeyKind::Default,
            key_prefix: "lmk-test".into(),
            key_digest: format!("sha256:{id}"),
            account_manager_grant: None,
            retired_digests: Vec::new(),
            suspended: false,
            created_at_ms: 1,
            revoked_at_ms: revoked,
        };
        let mut config = crate::config::Config {
            accounts: vec![account("a@x.com")],
            ..Default::default()
        };
        config.client_keys.push(key("k-1", "Z", None));
        config.client_keys.push(key("k-0", "Old", Some(2)));
        crate::config::save_path(&path, &config).expect("seed config");
        let pool = crate::scheduler::AccountPool::new(&config.accounts);
        let mut state =
            crate::proxy::server::AppState::new(config, pool, None, None).expect("state");
        state.config_path = Some(path.clone());
        let mut app = App::new(Backend::Local(Box::new(state)));
        app.screen = Screen::Accounts;

        let view = app.view(SystemTime::now()).expect("view");
        app.refresh(&view);
        assert_eq!(
            view.pool_labels.get("a@x.com").map(String::as_str),
            Some("global")
        );
        let frame = render_app(&mut app, &view, 160, 30);
        assert!(
            !frame.contains("only for"),
            "for everyone, it needs no column:\n{frame}"
        );
        app.on_key(press(KeyCode::Char('d')), Some(&view));
        assert_eq!(app.mode, Mode::PoolPicker { idx: 0, item: 0 });
        let frame = render_app(&mut app, &view, 100, 30);
        assert!(frame.contains("Global (current)"), "{frame}");
        assert!(!frame.contains("Old"), "{frame}");
        app.on_key(press(KeyCode::Down), Some(&view));
        app.on_key(press(KeyCode::Enter), Some(&view));
        assert_eq!(app.mode, Mode::Normal, "{:?}", app.status);
        let (msg, _) = app.status.clone().expect("status");
        assert_eq!(msg.text, "moved a@x.com to Z");

        let view = app.view(SystemTime::now()).expect("view");
        assert_eq!(
            view.pool_labels.get("a@x.com").map(String::as_str),
            Some("Z")
        );
        let stored = crate::config::load_path(&path).expect("load");
        assert_eq!(
            stored.account_pools.get("a@x.com").map(|p| p.pool.as_str()),
            Some("key:k-1")
        );
        let frame = render_app(&mut app, &view, 160, 30);
        assert!(frame.contains("only for"), "{frame}");
        assert!(
            frame
                .lines()
                .any(|row| row.contains("a@x.com") && row.contains(" Z ")),
            "its row says for whom:\n{frame}"
        );

        // `u` on Global: the daemon refuses an end time for global use.
        app.on_key(press(KeyCode::Char('d')), Some(&view));
        assert_eq!(app.mode, Mode::PoolPicker { idx: 0, item: 1 });
        app.on_key(press(KeyCode::Home), Some(&view));
        app.on_key(press(KeyCode::Char('u')), Some(&view));
        assert_eq!(app.mode, Mode::PoolPicker { idx: 0, item: 0 }, "stays open");
        let (msg, _) = app.status.clone().expect("status");
        assert_eq!(msg.outcome, twolab_tui::banner::Outcome::Fail);
        assert!(msg.text.contains("until needs a key"), "{msg:?}");
        assert_eq!(
            crate::config::load_path(&path)
                .expect("load")
                .account_pools
                .get("a@x.com")
                .map(|p| p.pool.clone()),
            Some("key:k-1".into()),
            "nothing written"
        );
    }

    /// `COLORTERM` `truecolor` or `24bit` is true colour; anything else is
    /// the 256-colour table, which every terminal llmux runs in can show.
    #[test]
    fn tui_theme_colour_level_follows_colorterm() {
        use std::ffi::OsStr;
        use twolab_tui::color::ColorLevel;
        let level = super::color_level_from;
        for name in ["truecolor", "24bit"] {
            assert_eq!(level(Some(OsStr::new(name))), ColorLevel::TrueColor);
        }
        for name in ["", "256color", "yes"] {
            assert_eq!(level(Some(OsStr::new(name))), ColorLevel::Ansi256);
        }
        assert_eq!(level(None), ColorLevel::Ansi256);
    }

    /// The poll reads a daemon that sends what changed, one from before that
    /// (plain JSON), and comes back after an answer it cannot use.
    #[tokio::test]
    async fn a_poll_reads_both_daemon_generations() {
        use axum::response::IntoResponse as _;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let state = crate::proxy::server::AppState::new(
            crate::config::Config::default(),
            crate::scheduler::AccountPool::new(&[]),
            None,
            None,
        )
        .expect("state");
        let doc = crate::dashboard::build_doc(&state, SystemTime::now());
        let json = serde_json::to_vec(&doc).expect("json");
        let polls = std::sync::Arc::new(AtomicUsize::new(0));
        let asked = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let sent = std::sync::Arc::new(dashboard_wire::Sent::default());
        let app = axum::Router::new().fallback({
            let (polls, asked) = (polls.clone(), asked.clone());
            move |headers: axum::http::HeaderMap| async move {
                let ask = headers[dashboard_wire::BASE_HEADER]
                    .to_str()
                    .expect("ascii")
                    .to_string();
                asked.lock().expect("lock").push(ask.clone());
                // Polls 0 and 1: a current daemon. 2: a broken body. 3: a
                // current daemon again. 4: an older one.
                let poll = polls.fetch_add(1, Ordering::SeqCst);
                if poll == 4 {
                    return ([("content-type", "application/json")], json).into_response();
                }
                let mut body = sent.pack(json, &ask, Instant::now()).expect("pack");
                if poll == 2 {
                    body = b"broken".to_vec();
                }
                ([("content-type", dashboard_wire::CONTENT_TYPE)], body).into_response()
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let url = format!("http://{}", listener.local_addr().expect("addr"));
        let server = tokio::spawn(async move { axum::serve(listener, app).await });

        let client = reqwest::Client::new();
        let mut held = dashboard_wire::Held::default();
        let mut read = Vec::new();
        for _ in 0..5 {
            let got = fetch_doc(&client, &url, None, &mut held).await;
            read.push(got.map(|d| d.version == doc.version));
        }
        server.abort();
        assert_eq!(
            read,
            [Some(true), Some(true), None, Some(true), Some(true)],
            "only the broken answer is lost"
        );
        let asked = asked.lock().expect("lock").clone();
        let whole: Vec<bool> = asked.iter().map(|a| a == dashboard_wire::NO_BASE).collect();
        assert_eq!(
            whole,
            [true, false, false, true, false],
            "after a broken answer the poll asks for a whole document"
        );
        assert_eq!(held.ask(), dashboard_wire::NO_BASE);
    }
}
