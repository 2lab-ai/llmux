//! One frame of the dashboard: the status line, the row of screens, the open
//! screen, and what lies over it — the menu, the gates and pickers that
//! stand on the footer, the text modals and the toasts. Pure projection of a
//! [`DashboardView`] (data), [`Chrome`] (what is open) and [`Screens`]
//! (where each screen is): nothing is changed here, and nothing here knows
//! whether the view came from this process or from a daemon.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};
use ratatui::Frame;
use twolab_tui::text as cells;

use crate::dashboard::ModelUsageDoc;
use crate::scheduler::select::IneligibleReason;
use crate::scheduler::usage::is_polled_kind;
use crate::scheduler::window::{classify_window_display, QuotaWindow};
use crate::scheduler::{select, AccountSnapshot};

use super::activity::{Completed, CompletedBody};
use super::event::{Endpoint, TokenCounts};
use super::format;
use super::screens::kit::{self, muted};
use super::screens::usage::By;
use super::screens::{self, help, Look, Screen, Screens};
use super::theme;
use super::triage;
use super::view::DashboardView;
use super::{AccountModal, Chrome, Mode, RawModal, RawModalState, StatusMsg};

/// Everything a screen needs that is derived once per frame.
pub(super) struct FrameCtx {
    pub now: SystemTime,
    /// Local UTC offset for absolute time labels.
    pub tz_offset: i64,
    /// Indices into `view.snapshot.accounts` in display order.
    pub order: Vec<usize>,
    /// Each account's gate, by index into `view.snapshot.accounts`
    /// ([`triage::account_gates`]).
    pub gates: Vec<Option<IneligibleReason>>,
    /// Render tick counter (drives spinners and gradients).
    pub frame: usize,
    /// The live `email_anonymous` setting.
    pub mask: bool,
    /// Which way quota bars fill: the `u` key's choice, else the setting.
    pub quota_display: crate::config::QuotaDisplay,
    /// `t`: resets as a moment instead of a wait.
    pub reset_absolute: bool,
}

/// Every colour the dashboard draws, in one place. Drawing code names a
/// [`THEME`] field for what a colour MEANS — `ok`/`warn`/`crit` for how far
/// into the red a value is, `run`/`wait`/`done`/`fail` for the state of a
/// request or an account, `accent` for "look here", `muted` for the quiet
/// parts — or, when a hue tells one thing from its peers rather than how it
/// is doing (a provider, a chart series, a kind of message), one of the
/// categorical consts below. No `Color::` literal lives outside this module
/// (`colour_literals_live_only_in_the_palette` fails on one). These are the
/// `classic` theme; for `new`, `theme.rs` repaints the finished frame. Under
/// `NO_COLOR` the frame loop's `decolor` pass strips all of them; meaning
/// that must survive it is carried by weight and glyphs.
mod palette {
    use ratatui::style::Color;

    /// The dashboard's one theme: llmux's own spans and every twolab-tui
    /// widget (key bars, confirm gates, pickers, meters) draw with it. ANSI
    /// colours, so the terminal's palette decides the hues, with labels
    /// (`text_secondary`) in the terminal's default foreground — as before
    /// the move to KeyHints — because ANSI grey labels are near-invisible on
    /// a light-background terminal. Its `selected()` is reverse video, which
    /// reads with and without colour ([`super::selected_style`]).
    pub(in crate::tui) const THEME: twolab_tui::Theme = twolab_tui::Theme {
        text_secondary: Color::Reset,
        ..twolab_tui::Theme::ansi()
    };

    /// Text on a filled bar.
    pub(in crate::tui) const ON_FILL: Color = Color::Black;
    /// The largest parts of a stacked column, in order; the others are
    /// [`REST`]. Which part is which stands beside each row of the table.
    pub(in crate::tui) const PARTS: [Color; 5] = [
        Color::Magenta,
        Color::Cyan,
        Color::Yellow,
        Color::Green,
        Color::LightBlue,
    ];
    pub(in crate::tui) const REST: Color = Color::DarkGray;

    // Backend groups: one hue per provider, the same in the tables, the
    // activity log, the in-flight spinners and the settings bar — it says
    // which provider, never how it is doing.
    /// The claude group.
    pub(super) const CLAUDE: Color = Color::Magenta;
    /// The codex group.
    pub(super) const CODEX: Color = Color::Cyan;
    /// The grok group.
    pub(super) const GROK: Color = Color::Yellow;
    /// The gemini group.
    pub(super) const GEMINI: Color = Color::LightBlue;
    /// The openrouter group.
    pub(super) const OPENROUTER: Color = Color::Green;
    /// Truecolor anchor of the claude family's headline-model gradient (the
    /// `tui_gradient.claude` default; magenta's family).
    pub(super) const CLAUDE_GRADIENT_BASE: (u8, u8, u8) = (255, 121, 198);
    /// Truecolor anchor of the codex family's headline-model gradient (the
    /// `tui_gradient.codex` default; cyan's family).
    pub(super) const CODEX_GRADIENT_BASE: (u8, u8, u8) = (86, 220, 220);

    // Effort badges in the activity log: each high effort its own static hue.
    /// `xhigh`: light red, apart from every group hue and from `crit`.
    pub(super) const EFFORT_XHIGH: Color = Color::LightRed;
    /// `max` with the effects off (the rainbow marquee's still form).
    pub(super) const EFFORT_MAX: Color = Color::LightMagenta;

    // Message kinds in the activity log.
    /// The mechanical control turns (`compact`, `summary`, `recap`): a quiet
    /// hue that still reads apart from the dim noise kinds.
    pub(super) const KIND_CONTROL: Color = Color::Blue;
    /// `subagent` / `sdk` turns (drawn dim over it).
    pub(super) const KIND_SUBAGENT: Color = Color::Cyan;

    /// Background of an activity row that came in on the OpenAI endpoint: the
    /// endpoint origin, told apart from the model's provider (AGENTS.md
    /// "preserve endpoint origin").
    pub(super) const OPENAI_ACTIVITY_BG: Color = Color::Rgb(40, 40, 40);
    /// Background of an activity row that came in on the Google Gemini API
    /// endpoint (`llmux run --agy`): its own subtle dark slate tint, so it
    /// reads apart from both the Anthropic rows (no tint) and the OpenAI rows
    /// (dark gray). Same rule as the OpenAI tint: the endpoint origin, never
    /// the backend that served it.
    pub(in crate::tui) const GOOGLE_ACTIVITY_BG: Color = Color::Rgb(28, 36, 52);
    /// The raw viewer's JSON keywords (`true`/`false`/`null`): the magenta
    /// its users know (twolab-tui's default would be `run`).
    pub(super) const JSON_KEYWORD: Color = Color::Magenta;
    /// An active upstream event on the banner row: a hue no account state
    /// uses, so the event never reads as a status.
    pub(super) const EVENT: Color = Color::Magenta;
}

pub(super) use palette::{GOOGLE_ACTIVITY_BG, ON_FILL, PARTS, REST, THEME};

thread_local! {
    /// This frame's [`Chrome::ambiguous_wide`], set by [`draw`] before it
    /// draws anything, so charts and rules read it without the flag riding
    /// through each signature.
    static AMBIGUOUS_WIDE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Draw one frame. `view` is `None` only while attached and before the first
/// document arrives.
pub(crate) fn draw(
    frame: &mut Frame,
    view: Option<&DashboardView>,
    chrome: &Chrome,
    screens: &Screens,
    hits: &mut Option<MainChrome>,
) {
    *hits = None;
    AMBIGUOUS_WIDE.with(|wide| wide.set(chrome.ambiguous_wide));
    let Some(view) = view else {
        draw_connecting(frame, chrome);
        return;
    };
    let now = SystemTime::now();
    let ctx = FrameCtx {
        now,
        tz_offset: format::local_offset_secs(now),
        order: view.display_order(chrome.account_sort, chrome.order_at),
        gates: triage::account_gates(view, now),
        frame: chrome.frame,
        mask: view.email_anonymous,
        quota_display: chrome.quota_display_override.unwrap_or(view.quota_display),
        reset_absolute: chrome.reset_absolute,
    };
    let look = Look {
        view,
        ctx: &ctx,
        chrome,
        screens,
    };
    // Every surface pushes its click targets as it draws, so where two
    // overlap the one on top wins.
    let accounts = &view.snapshot.accounts;
    let main = hits.insert(MainChrome {
        accounts: ctx
            .order
            .iter()
            .map(|&i| accounts[i].id.0.clone())
            .collect(),
        ..MainChrome::default()
    });
    let area = frame.area();
    let body = draw_top(frame, &look, main);
    match chrome.screen {
        Screen::Home => screens::home::draw(frame, body, &look, main),
        Screen::Accounts => screens::accounts::draw(frame, body, &look, main),
        Screen::Requests => screens::requests::draw(frame, body, &look, main),
        Screen::Usage => screens::usage::draw(frame, body, &look, main),
        Screen::Speed => screens::speed::draw(frame, body, &look, main),
        Screen::Logs => screens::logs::draw(frame, body, &look, main),
        Screen::Settings => screens::settings::draw(frame, body, &look, main),
    }

    // The account menu, over the rows that open it.
    if let Some(anchor) = chrome
        .menu_anchor
        .filter(|_| matches!(chrome.mode, Mode::ContextMenu { .. }))
    {
        let bounds = Rect {
            height: area.height.saturating_sub(2),
            ..area
        };
        let menu = draw_context_menu(frame, bounds, view, &ctx, chrome, anchor);
        // A click on the menu off its runnable items lands on the menu.
        main.hits
            .push(menu.area, ClickTarget::Surface(Surface::Menu));
        main.hits.extend(
            menu.items
                .into_iter()
                .map(|item| (item.rect, ClickTarget::MenuItem(item.index))),
        );
    }

    // Toasts lie over the screen and under every question that waits for an
    // answer.
    let toasts = draw_toasts(frame, body, chrome, ctx.mask);
    main.hits.extend(toasts);

    if let Some(modal) = &chrome.raw_modal {
        // The viewer holds the whole screen; its tabs, buttons and scrollbar
        // are pushed on top as it draws them.
        main.hits.push(area, ClickTarget::Surface(Surface::Modal));
        let raw = draw_raw_modal(frame, modal, chrome.clock, chrome.motion, &mut main.hits);
        if let Some(bar) = raw.bar {
            main.hits.push(bar.track, ClickTarget::RawScrollbar);
        }
        main.raw_modal = Some(raw);
    }
    if let Some(modal) = &chrome.account_modal {
        main.account_modal = draw_account_modal(frame, view, &ctx, chrome, modal);
        if let Some(layout) = &main.account_modal {
            push_modal(&mut main.hits, area, layout);
        }
    }

    // What stands on the footer: a gate, a picker, a field.
    draw_gate(frame, view, &ctx, chrome, &mut main.hits);
    draw_login_picker(frame, chrome, &mut main.hits);
    draw_pool_picker(frame, view, &ctx, chrome, &mut main.hits);
    match chrome.mode {
        Mode::Setting => screens::settings::draw_edit(frame, &look, main),
        Mode::Palette => screens::palette::draw(frame, &look, main),
        Mode::Help => draw_help(frame, &look, main),
        Mode::Wrong => screens::home::draw_wrong(frame, &look, main),
        Mode::AddKey => {
            draw_field_card(
                frame,
                main,
                "Add an Anthropic API key",
                &chrome.field,
                "paste the key",
                vec![Line::from(muted(
                    "It is stored in the daemon's config file and never shown again.",
                ))],
            );
        }
        Mode::EditLimits { idx } => draw_limits(frame, &look, idx, main),
        _ => {}
    }

    let footer = Rect {
        y: area.bottom().saturating_sub(2),
        height: area.height.min(2),
        ..area
    };
    frame.render_widget(Clear, footer);
    draw_footer(frame, footer, &look);
    // Last, over everything drawn: the frame is in the terminal's palette
    // until here.
    if view.theme() == crate::config::TuiTheme::New && !super::no_color() {
        theme::paint(frame.buffer_mut(), Some(main), chrome.color_level);
    } else {
        screens::kit::plain_selection(frame.buffer_mut());
    }
}

/// The rows above every screen: what matters now, an event if one is on, and
/// the screens by number. Returns the open screen's area.
fn draw_top(frame: &mut Frame, look: &Look, main: &mut MainChrome) -> Rect {
    let (view, chrome) = (look.view, look.chrome);
    let area = frame.area();
    let mut y = 0;
    let row = kit::row(area, y);
    let mut tail = Vec::new();
    if let Some(host) = chrome.attach.as_ref().and_then(|a| a.host.as_deref()) {
        tail.push(Span::raw(format!("{host}  ")));
    }
    tail.push(muted(format!("up {}  ", screens::pace::span(view.uptime))));
    let version = view.display_version();
    tail.push(muted(format!(
        "{} ",
        version.split(" (").next().unwrap_or(version)
    )));
    let used = kit::put_right(frame.buffer_mut(), row, Line::from(tail));
    let status = Rect {
        width: row.width.saturating_sub(used + 2),
        ..row
    };
    let mut spans = vec![
        Span::raw(" "),
        Span::styled("llmux", Style::new().add_modifier(Modifier::BOLD)),
        Span::raw("  "),
    ];
    match &chrome.attach {
        Some(attach) if !attach.connected => spans.push(Span::styled(
            format!(
                "The daemon does not answer; trying again. This is from {} ago.",
                screens::pace::span(chrome.attach_wait)
            ),
            Style::new().fg(THEME.fail).add_modifier(Modifier::BOLD),
        )),
        _ => {
            let room = usize::from(status.width).saturating_sub(8);
            spans.extend(screens::home::status(look, room));
            main.hits.push(status, ClickTarget::Wrong);
        }
    }
    kit::put(frame.buffer_mut(), status, Line::from(spans));
    y += 1;
    if let Some(event) = event_line(&view.events, look.ctx.now) {
        kit::put(frame.buffer_mut(), kit::row(area, y), event);
        y += 1;
    }

    let tabs = kit::row(area, y);
    let mut x = tabs.x;
    for screen in Screen::ALL {
        let label = format!(" {} {} ", screen.number(), screen.name());
        let width = label.len() as u16;
        let rect = Rect { x, width, ..tabs }.intersection(tabs);
        let span = if screen == chrome.screen {
            Span::styled(label, Style::new().add_modifier(Modifier::BOLD))
        } else {
            muted(label)
        };
        kit::put(frame.buffer_mut(), rect, Line::from(span));
        if screen == chrome.screen {
            kit::select(frame.buffer_mut(), rect);
        }
        main.hits.push(rect, ClickTarget::Go(screen));
        x = (x + width).min(tabs.right());
    }
    // An empty row under the tabs where there is room for one.
    y += if area.height >= 30 { 2 } else { 1 };
    let top = y.min(area.height);
    Rect {
        y: area.y + top,
        height: area.height.saturating_sub(top + 2),
        ..area
    }
}

/// The event that is on now and ends first, with the time it has left.
fn event_line(events: &[crate::config::EventBanner], now: SystemTime) -> Option<Line<'static>> {
    let (to, event) = events
        .iter()
        .filter_map(|e| {
            let from = crate::event::parse_event_time(&e.from)?;
            let to = crate::event::parse_event_time(&e.to)?;
            (from <= now && now < to).then_some((to, e))
        })
        .min_by_key(|(to, _)| *to)?;
    let left = to.duration_since(now).ok()?;
    Some(Line::from(vec![
        Span::raw(" "),
        Span::styled(
            event.content.clone(),
            Style::new().fg(palette::EVENT).add_modifier(Modifier::BOLD),
        ),
        Span::raw(format!(
            "  until {}",
            format::month_day_hm(to, format::local_offset_secs(to))
        )),
        muted(format!("  {} left", format::remaining_hms(left))),
    ]))
}

/// The style of a quota bar's empty part: a quiet ground (`theme.rs` maps it
/// for the new theme).
pub(super) fn track_style() -> Style {
    Style::new().bg(THEME.muted).add_modifier(Modifier::DIM)
}

/// Whether this frame's terminal draws Ambiguous glyphs two cells wide.
pub(super) fn ambiguous_wide() -> bool {
    AMBIGUOUS_WIDE.with(std::cell::Cell::get)
}

/// The ground of a request that came in on the OpenAI or Gemini API; none
/// for the Anthropic one (docs/codex-frontend/activity.md).
pub(super) fn endpoint_style(endpoint: Endpoint) -> Option<Style> {
    match endpoint {
        Endpoint::Anthropic => None,
        Endpoint::OpenAi => Some(Style::new().bg(palette::OPENAI_ACTIVITY_BG)),
        Endpoint::Google => Some(Style::new().bg(palette::GOOGLE_ACTIVITY_BG)),
    }
}

/// A card with a text field: the field, then what to know about it.
pub(super) fn draw_field_card(
    frame: &mut Frame,
    main: &mut MainChrome,
    title: &str,
    field: &twolab_tui::composer::ComposerState,
    placeholder: &str,
    notes: Vec<Line<'static>>,
) {
    let rows = 1 + notes.len() as u16;
    let Some(inner) = footer_card(frame, &mut main.hits, rows, title, THEME.accent) else {
        return;
    };
    let inner = Rect {
        x: inner.x + 1,
        width: inner.width.saturating_sub(2),
        ..inner
    };
    kit::put(
        frame.buffer_mut(),
        kit::row(inner, 0),
        field_line(field, placeholder, inner.width),
    );
    main.field_width = Some(inner.width);
    for (y, note) in notes.into_iter().enumerate() {
        kit::put(frame.buffer_mut(), kit::row(inner, 1 + y as u16), note);
    }
}

fn draw_limits(frame: &mut Frame, look: &Look, idx: usize, main: &mut MainChrome) {
    let account = look
        .ctx
        .order
        .get(idx)
        .and_then(|&i| look.view.snapshot.accounts.get(i));
    let Some(account) = account else { return };
    let general = &look.view.select_params;
    let claude = account.group == crate::routing::BackendGroup::Claude;
    let mut notes = vec![Line::from(muted(if claude {
        "Stop using it at this share of its week, then of its Fable week: 95,90"
    } else {
        "Stop using it at this share of its week: 95"
    }))];
    notes.push(Line::from(muted(if claude {
        format!(
            "Empty means the general limits: {}, Fable {}",
            format::percent(general.seven_day_max),
            format::percent(general.fable_weekly_max)
        )
    } else {
        format!(
            "Empty means the general limit: {}",
            format::percent(general.seven_day_max)
        )
    })));
    let title = format!("Limits of {}", look.account(&account.id.0));
    draw_field_card(frame, main, &title, &look.chrome.field, "95", notes);
}

/// `?`: every key of the open screen, then those that work everywhere.
fn draw_help(frame: &mut Frame, look: &Look, main: &mut MainChrome) {
    let screen = look.chrome.screen;
    let own = help::keys(screen, look.screens);
    let mut left: Vec<(&str, &str)> = vec![("", screen.name())];
    left.extend(own);
    left.extend([("", ""), ("", "Lists")]);
    left.extend(help::LISTS);
    let mut right: Vec<(&str, &str)> = vec![("", "Everywhere")];
    right.extend(help::EVERYWHERE);
    right.extend([("", ""), ("", "From Home")]);
    right.extend(help::LETTERS);
    right.extend([("", ""), ("", "Marks")]);
    right.extend(help::MARKS);
    let area = frame.area();
    let width = area.width.min(92);
    let two = width >= 76;
    if !two {
        left.push(("", ""));
        left.append(&mut right);
    }
    let rows = left.len().max(right.len()) as u16;
    let height = (rows + 2).min(area.height.saturating_sub(2));
    let card = Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + (area.height.saturating_sub(2 + height)) / 2,
        width,
        height,
    };
    frame.render_widget(Clear, card);
    let block = Block::bordered().border_style(dim()).title(Span::styled(
        " Keys ",
        Style::new().add_modifier(Modifier::BOLD),
    ));
    let inner = block.inner(card);
    frame.render_widget(block, card);
    main.hits.push(area, ClickTarget::Surface(Surface::Modal));
    main.hits.push(card, ClickTarget::Surface(Surface::Card));
    let half = if two { inner.width / 2 } else { inner.width };
    for (column, list) in [left, right].into_iter().enumerate() {
        for (y, (keys, what)) in list.into_iter().enumerate() {
            let row = kit::row(
                Rect {
                    x: inner.x + half * column as u16 + 1,
                    width: half.saturating_sub(2),
                    ..inner
                },
                y as u16,
            );
            let line = if keys.is_empty() {
                Line::from(kit::bold(what))
            } else {
                Line::from(vec![
                    Span::raw(cells::pad(keys, 12, cells::Align::Left)),
                    muted(what),
                ])
            };
            kit::put(frame.buffer_mut(), row, line);
        }
    }
}

/// The two rows at the bottom: the last message, and the keys that work now.
fn draw_footer(frame: &mut Frame, area: Rect, look: &Look) {
    let chrome = look.chrome;
    let status = status_row(chrome.status_line.as_ref(), look.ctx.mask, area.width);
    let bar = |hints: &[(&'static str, &'static str)]| keybar(None, hints, area.width);
    const FIELD: &[(&str, &str)] = &[("Enter", "apply"), ("Esc", "cancel")];
    let keys = match chrome.mode {
        // Copy mode owns the row over everything: the mouse is the
        // terminal's now, and this says how to get it back.
        _ if chrome.copy_mode => copy_mode_banner(area.width),
        // A modal carries its keys on its own border.
        Mode::Normal if chrome.raw_modal.is_some() || chrome.account_modal.is_some() => {
            Line::default()
        }
        Mode::Normal if chrome.screen == Screen::Usage && chrome.keys.picker.is_some() => {
            let filtering = chrome.keys.picker.as_ref().is_some_and(|p| p.filtering);
            bar(if filtering {
                &screens::keys::PICKER_FILTER_KEYS
            } else {
                &screens::keys::PICKER_KEYS
            })
        }
        Mode::Normal => {
            let mut hints = help::keys(chrome.screen, look.screens);
            hints.extend([(":", "do anything"), ("?", "keys"), ("q", "quit")]);
            bar(&hints)
        }
        Mode::Filter => bar(&[("Enter", "keep it"), ("Esc", "drop it"), ("↑↓", "move")]),
        Mode::Palette => bar(&[("type", "narrow"), ("Enter", "do it"), ("Esc", "close")]),
        Mode::Help | Mode::Wrong => bar(&[("any key", "close")]),
        Mode::Setting | Mode::AddKey | Mode::EditLimits { .. } => bar(FIELD),
        Mode::PoolPicker { .. } => bar(&POOL_PICKER_KEYS),
        Mode::ContextMenu { .. } => bar(&[("Enter", "do it"), ("↑↓", "move"), ("Esc", "close")]),
        Mode::ConfirmRemove { .. } => bar(&[("y", "remove"), ("Esc", "leave it")]),
        Mode::ConfirmReset { .. } => bar(&[("y", "use one"), ("Esc", "keep it")]),
        Mode::NewLogin { .. } => bar(&[("1-5", "pick"), ("Enter", "sign in"), ("Esc", "cancel")]),
    };
    frame.render_widget(Paragraph::new(vec![status, keys]), area);
}

/// What a click can land on: every clickable thing a frame drew, recorded in
/// one [`Hits`] map while it draws. Surfaces push in paint order, so where
/// rects overlap the one on top wins.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ClickTarget {
    /// Drawn over what is beneath, with nothing clickable at this spot: a
    /// click here never reaches the targets under it.
    Surface(Surface),
    /// Opens a screen.
    Go(Screen),
    /// The top row: lists all that is wrong.
    Wrong,
    /// An account, by its place in display order.
    AccountRow(usize),
    /// A request on Home, by its number in the feed.
    Latest(i64),
    /// A row of the open screen's list.
    ListRow(usize),
    /// The filter line of a list.
    FilterLine,
    /// A way to split the usage table.
    UsageBy(By),
    /// A column of the usage chart, by its bucket.
    Bucket(u64),
    /// A kind of log line, by its place in the row of kinds.
    LogKind(usize),
    /// An entry of the open card (a setting's values, the palette).
    EditOption(usize),
    /// The open list's scrollbar track ([`MainChrome::table_scroll`] has the
    /// maths a drag uses).
    TableScrollbar,
    /// A runnable item of the open menu, by its index.
    MenuItem(usize),
    /// The account modal's `esc close` button.
    ModalClose,
    /// The account modal's scrollbar track.
    ModalScrollbar,
    /// A payload tab of the raw viewer, by its index.
    RawTab(usize),
    /// One of the raw viewer's buttons.
    RawButton(RawButton),
    /// The raw viewer's scrollbar track ([`RawModalChrome::bar`]).
    RawScrollbar,
    /// A toast, by its id in the queue: a left click takes it down.
    Toast(twolab_tui::toast::ToastId),
}

/// A surface drawn over what came before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Surface {
    /// The open menu: a click on it off its items keeps it open.
    Menu,
    /// A modal, which holds the whole screen while it is open.
    Modal,
    /// A card standing on the footer.
    Card,
}

/// Everything a frame rendered that the mouse and the keys act on. Built
/// fresh by every `draw`, so nothing outlives the frame that drew it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct MainChrome {
    /// Every click target this frame drew, in paint order.
    pub hits: Hits,
    /// Where the account modal drew; `None` = none open, or its account left
    /// the pool (→ close it).
    pub account_modal: Option<twolab_tui::modal::ModalLayout>,
    /// Where the raw viewer drew: scroll clamps and its scrollbar.
    pub raw_modal: Option<RawModalChrome>,
    /// The open list's scrollbar, when its rows overflow.
    pub table_scroll: Option<TableScroll>,
    /// Cells the open text field was drawn in: its window follows the caret
    /// from there.
    pub field_width: Option<u16>,
    /// Where the selected account's row drew: its menu opens there.
    pub account_row: Option<(u16, u16)>,
    /// The accounts in the order they were drawn in: what an
    /// [`ClickTarget::AccountRow`] stands for.
    pub accounts: Vec<String>,
}

impl MainChrome {
    /// The open list's scrollbar as drawn: its track is a click target, its
    /// maths stay for the drag that follows a press on it.
    pub(super) fn record_table_scroll(&mut self, bar: Option<TableScroll>) {
        if let Some(bar) = bar {
            self.hits.push(bar.track, ClickTarget::TableScrollbar);
        }
        self.table_scroll = bar;
    }
}

fn dim() -> Style {
    Style::new().fg(THEME.muted)
}

/// Display form of an account name under the `email_anonymous` setting:
/// masked through the deterministic demo alias when on, raw otherwise. Render
/// layer ONLY — the view snapshot keeps real ids so switch/remove still
/// address the pool correctly.
pub(super) fn masked_name(name: &str, mask: bool) -> String {
    if mask {
        crate::demo::alias_always(name)
    } else {
        name.to_string()
    }
}

/// Accounts-table display form of an account id: mask first (the
/// `email_anonymous` aliasing), then strip the `{group}:` prefix — the table's
/// `group` column already says CLAUDE/CODEX, so repeating it per name is pure
/// width — then abbreviate the email domain via config `domain_abbrev`
/// (`ai3@example.com` → `ai3@ex`). Render layer ONLY, exactly like
/// [`masked_name`]: the snapshot keeps real ids so switch/remove still
/// address the pool correctly. The detail pane keeps the FULL raw id (it is
/// the fidelity surface, issue #70).
pub(super) fn row_account_name(
    raw: &str,
    mask: bool,
    abbrev: &std::collections::BTreeMap<String, String>,
) -> String {
    let masked = masked_name(raw, mask);
    let bare = masked
        .split_once(':')
        .map_or(masked.as_str(), |(_, rest)| rest);
    match bare.split_once('@') {
        Some((local, domain)) => match abbrev.get(domain) {
            Some(short) => format!("{local}@{short}"),
            None => bare.to_string(),
        },
        None => bare.to_string(),
    }
}

/// Display form of free text that may EMBED emails (activity notes, tracing
/// lines, footer status): every email-looking token is aliased when masking
/// is on, the rest passes through untouched.
pub(super) fn masked_text(text: &str, mask: bool) -> String {
    if mask {
        crate::demo::mask_email_text(text)
    } else {
        text.to_string()
    }
}

/// A table's scrollbar as one frame drew it (keys, sessions, usage): where
/// the rows are and the one-column track a press or drag acts on. Only
/// reported while the rows overflow, so `None` means there is nothing to drag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TableScroll {
    pub pos: twolab_tui::scrollbar::ScrollPos,
    pub track: Rect,
}

/// Draw a table's scrollbar (twolab-tui, herdr's glyphs: track `╎`, thumb
/// `▐`) on `track` and report it for the mouse — `None` when nothing
/// overflows or the track has no rows.
pub(super) fn draw_table_scrollbar(
    frame: &mut Frame,
    pos: twolab_tui::scrollbar::ScrollPos,
    track: Rect,
) -> Option<TableScroll> {
    twolab_tui::scrollbar::thumb(pos, track)?;
    frame.render_widget(
        twolab_tui::scrollbar::Scrollbar::new(pos).theme(THEME),
        track,
    );
    Some(TableScroll { pos, track })
}

/// The account's menu, in the order `App::run_menu_item` runs it, each entry
/// with the key that does the same. What cannot run is dim and skipped: the
/// scheduler refuses a paused account, and only two providers have reset
/// credits.
pub(crate) fn account_menu_items(
    target: Option<&AccountSnapshot>,
) -> Vec<twolab_tui::menu::MenuItem<'static>> {
    use twolab_tui::menu::MenuItem;
    let none = target.is_none();
    let paused = target.is_some_and(|a| a.paused);
    let credits = target.is_some_and(|a| super::view::has_usage_controls(a.credential_kind));
    vec![
        MenuItem::new("Use it next").disabled(none || paused),
        MenuItem::new(if paused { "Resume" } else { "Pause" })
            .key("p")
            .disabled(none),
        MenuItem::new("Limits…").key("L").disabled(none),
        MenuItem::new("Only for…").key("d").disabled(none),
        MenuItem::new("Read its quota again").disabled(none),
        MenuItem::new("Use a reset credit…")
            .key("R")
            .disabled(!credits),
        MenuItem::new("Everything about it").key("i").disabled(none),
        MenuItem::new("Remove…")
            .key("r")
            .destructive(true)
            .disabled(none),
    ]
}

/// The account's menu, beside the row it was opened on and never over it.
/// Returns where each runnable entry was drawn.
fn draw_context_menu(
    frame: &mut Frame,
    bounds: Rect,
    view: &DashboardView,
    ctx: &FrameCtx,
    chrome: &Chrome,
    anchor: (u16, u16),
) -> twolab_tui::menu::MenuLayout {
    use twolab_tui::menu::{Menu, MenuState};
    let Mode::ContextMenu { idx, item } = chrome.mode else {
        return twolab_tui::menu::MenuLayout::default();
    };
    let target = account_at(view, ctx, idx);
    let menu = Menu::new(account_menu_items(target))
        .title(account_title(view, ctx, target))
        .anchor(anchor.0, anchor.1)
        .theme(THEME);
    let mut state = MenuState {
        selected: item,
        ..MenuState::default()
    };
    frame.render_stateful_widget(&menu, bounds, &mut state);
    state.layout
}

/// The account in row `idx` of the display order.
fn account_at<'a>(
    view: &'a DashboardView,
    ctx: &FrameCtx,
    idx: usize,
) -> Option<&'a AccountSnapshot> {
    view.snapshot.accounts.get(*ctx.order.get(idx)?)
}

/// Its name in a title.
fn account_title(
    view: &DashboardView,
    ctx: &FrameCtx,
    account: Option<&AccountSnapshot>,
) -> String {
    account.map_or_else(String::new, |a| {
        row_account_name(&a.id.0, ctx.mask, &view.domain_abbrev)
    })
}

/// The keys every scrolling text modal takes, as its footer shows them; the
/// title row carries the `esc close` button.
fn modal_scroll_hints() -> twolab_tui::key_hints::KeyHints<'static> {
    twolab_tui::key_hints::KeyHints::new([
        key_hint("↑↓/j k", "scroll"),
        key_hint("PgUp/PgDn", "page"),
        key_hint("Home/End", "ends"),
    ])
    .no_more()
}

/// One section header inside the account modal: dim + bold, flush left, so the
/// dense body reads as blocks without spending a row on a blank separator (the
/// full dump does not fit an 80×24 modal as it is).
fn modal_section(name: &str) -> Line<'static> {
    Line::from(Span::styled(
        name.to_string(),
        dim().add_modifier(Modifier::BOLD),
    ))
}

/// One row of the account modal's body, before it is laid out for a width.
enum ModalRow {
    /// A section header ([`modal_section`]).
    Section(&'static str),
    /// `label: value`; a long value wraps under the value column. An empty
    /// value reads `—`.
    Field(String, String),
    /// `label: value` with a value styled by the caller (status verdicts,
    /// token health), on one row.
    Styled(String, Vec<Span<'static>>),
    /// A quota window: a bar of what is left, the reset beside it.
    Limit(String, twolab_tui::status_card::Limit<'static>),
    /// A line as it is (the authentication history).
    Plain(Line<'static>),
}

impl ModalRow {
    fn field(label: &str, value: String) -> ModalRow {
        ModalRow::Field(label.to_string(), value)
    }

    fn styled(label: &str, value: Vec<Span<'static>>) -> ModalRow {
        ModalRow::Styled(label.to_string(), value)
    }
}

/// The account modal's rows laid out `width` cells wide by one twolab-tui
/// [`StatusCard`](twolab_tui::status_card::StatusCard): every label in one
/// dim column, every value in the next, long values wrapped under it. The
/// rows the card does not draw (headers, styled values, history lines) hold
/// a blank card row each — the only blank rows a card emits — and are put
/// in its place, a styled value after a label padded to the card's column.
fn modal_rows_lines(rows: Vec<ModalRow>, width: u16) -> Vec<Line<'static>> {
    use twolab_tui::status_card::StatusCard;
    const INDENT: usize = 1;
    let mut card = StatusCard::new().indent(INDENT).theme(THEME);
    for row in &rows {
        card = match row {
            ModalRow::Field(label, value) => card.field(label.clone(), value.clone()),
            ModalRow::Limit(label, limit) => card.limit(label.clone(), limit.clone()),
            ModalRow::Section(_) | ModalRow::Styled(..) | ModalRow::Plain(_) => card.gap(),
        };
    }
    let offset = card.value_offset();
    let mut own = rows.into_iter().filter_map(|row| match row {
        ModalRow::Section(name) => Some(modal_section(name)),
        ModalRow::Styled(label, value) => {
            let pad = offset
                .saturating_sub(INDENT + cells::width(&label) + 1)
                .max(1);
            let mut spans = vec![Span::styled(
                format!("{}{label}:{}", " ".repeat(INDENT), " ".repeat(pad)),
                dim(),
            )];
            spans.extend(value);
            Some(Line::from(spans))
        }
        ModalRow::Plain(line) => Some(line),
        ModalRow::Field(..) | ModalRow::Limit(..) => None,
    });
    card.lines(width)
        .into_iter()
        .map(|line| {
            if line.spans.is_empty() {
                own.next().unwrap_or_default()
            } else {
                line
            }
        })
        .collect()
}

/// Body of the account detail modal (.prd/19 rule 7): EVERY per-account datum
/// the view holds, in labeled sections. Split out of [`draw_account_modal`] so
/// the assembly stays testable as data and the draw function stays layout-only.
/// `width` is the body's text width: the quota windows are a twolab-tui
/// [`StatusCard`](twolab_tui::status_card::StatusCard) laid out for it (a
/// bar of what is left per window, the reset beside it or under it).
fn account_modal_lines(
    view: &DashboardView,
    ctx: &FrameCtx,
    chrome: &Chrome,
    account: &AccountSnapshot,
    width: u16,
) -> Vec<Line<'static>> {
    let snapshot = &view.snapshot;
    let params = &view.select_params;
    let now = ctx.now;
    // The same gate the table and the detail pane show for this account, plus
    // whether its lane is ignoring heuristic cooldowns: the cooldown rows
    // below keep the park visible, so the modal says why it does not gate.
    let lane = triage::account_lane(view, account);
    let (_, heuristic_degraded) = triage::lane_degraded(snapshot, params, &lane, now);
    let gate = snapshot
        .accounts
        .iter()
        .position(|a| a.id == account.id)
        .and_then(|idx| ctx.gates[idx]);
    let dash = "—".to_string();
    let abs = |at: SystemTime| format::absolute_label(at, now, ctx.tz_offset);
    // A future instant as "countdown (absolute)"; a past one says so rather
    // than rendering a bogus countdown.
    let until = |at: SystemTime| match at.duration_since(now) {
        Ok(left) => format!("{} ({})", select::compact_duration(left), abs(at)),
        Err(_) => format!("elapsed ({})", abs(at)),
    };
    let ago = |at: SystemTime| match now.duration_since(at) {
        Ok(age) => format!("{} ago ({})", select::compact_duration(age), abs(at)),
        Err(_) => format!("ahead ({})", abs(at)),
    };
    let yes_no = |b: bool| if b { "yes" } else { "no" };
    let mut rows: Vec<ModalRow> = Vec::new();

    // --- identity ----------------------------------------------------------
    let pos = ctx
        .order
        .iter()
        .position(|&i| snapshot.accounts[i].id == account.id);
    rows.push(ModalRow::Section("identity"));
    rows.push(ModalRow::field(
        "name",
        masked_name(&account.id.0, ctx.mask),
    ));
    rows.push(ModalRow::field(
        "auth",
        format!(
            "{} · group {} · healthy {} · paused {} · urgent {}",
            account.credential_kind,
            account.group.as_str(),
            yes_no(account.healthy),
            yes_no(account.paused),
            yes_no(triage::urgent(account, gate)),
        ),
    ));
    // Plan (`.prd/25`, amended 2026-11-16): the label, `team` for a team
    // seat (a personal one is the default and says nothing, 2026-11-17), then
    // the upstream values they are read from.
    if super::view::has_plan(account.credential_kind) {
        let plan = view.plans.get(&account.id.0);
        let summary = plan.and_then(super::view::plan_summary);
        let source = plan.and_then(super::view::plan_source_detail);
        rows.push(ModalRow::field(
            "plan",
            match (summary, source) {
                (Some(summary), Some(source)) => format!("{summary} · {source}"),
                (Some(summary), None) => summary,
                (None, Some(source)) => source,
                (None, None) => "unknown — the daemon reads it from the provider".to_string(),
            },
        ));
    }
    // Pool (`.prd/28`): the label, the pool it names when that differs
    // (`Z · key:k-1a2b3c4d`), and when the loan ends.
    if let Some(label) = view.pool_labels.get(&account.id.0) {
        let label = masked_text(label, ctx.mask);
        let mut text = if label == account.pool.0 {
            label
        } else {
            format!("{label} · {}", account.pool)
        };
        if let Some(at) = account.lend_until {
            text.push_str(&format!(" · until {}", until(at)));
        }
        rows.push(ModalRow::field("pool", text));
    }
    rows.push(ModalRow::field(
        "order",
        match pos {
            Some(pos) => format!(
                "#{} of {} · sort {}",
                pos + 1,
                ctx.order.len(),
                chrome.account_sort.label()
            ),
            None => format!("— · sort {}", chrome.account_sort.label()),
        },
    ));

    // --- status / gate -----------------------------------------------------
    rows.push(ModalRow::Section("status"));
    if let Some(i) = snapshot.accounts.iter().position(|a| a.id == account.id) {
        rows.push(ModalRow::styled(
            "now",
            screens::accounts::state(view, ctx, i),
        ));
    }
    if let Some(reason) = gate {
        rows.push(ModalRow::field(
            "blocked",
            select::blocking_reason(account, reason, params, now),
        ));
    }
    if let Some(failure) = account.auth_failure.filter(|_| !account.healthy) {
        // Why it is benched and what the operator does about it — the two
        // facts a `! 400 auth X` row never said (2026-11-13).
        rows.push(ModalRow::field(
            "cause",
            format!("{} — {}", failure.cause.label(), failure.cause.why()),
        ));
        rows.push(ModalRow::field(
            "since",
            ago(UNIX_EPOCH + Duration::from_millis(failure.at_ms)),
        ));
        let mut fix = failure.cause.fix(account.credential_kind);
        if failure.cause.needs_relogin() {
            fix.push_str(" — or press `n` (new login) here and sign in as this account");
        }
        rows.push(ModalRow::field("fix", fix));
    }
    if heuristic_degraded {
        // Why a heuristic-parked account above still reads `ready`: the whole
        // group is heuristic-locked, so the selector drops that cooldown gate.
        // The `cooldown` section below still prints the park itself.
        rows.push(ModalRow::field(
            "degraded",
            "group heuristic lockout — cooldown gate dropped for this group".to_string(),
        ));
    }
    // An account serves one pool, so its lanes differ by group only.
    let groups_for = |map: &std::collections::BTreeMap<
        crate::scheduler::LaneSlot,
        crate::scheduler::AccountId,
    >| {
        let names: Vec<&str> = map
            .iter()
            .filter(|(_, id)| **id == account.id)
            .map(|(slot, _)| slot.group.as_str())
            .collect();
        if names.is_empty() {
            dash.clone()
        } else {
            names.join("+")
        }
    };
    let pin = snapshot
        .manual_pin
        .iter()
        .find(|(_, pin)| pin.account == account.id)
        .map(|(slot, pin)| format!("{} {}", slot.group.as_str(), until(pin.until)))
        .unwrap_or_else(|| dash.clone());
    rows.push(ModalRow::field(
        "current",
        format!(
            "{} · fable {} · pin {pin}",
            groups_for(&snapshot.current),
            groups_for(&snapshot.fable_current),
        ),
    ));
    rows.push(ModalRow::field("in-flight", account.in_flight.to_string()));

    // --- token -------------------------------------------------------------
    // Timestamps and counts only: no credential byte ever reaches this modal.
    rows.push(ModalRow::Section("token"));
    rows.push(ModalRow::styled(
        "token",
        token_detail_spans(account, view.refresh_ahead, now, ctx.tz_offset),
    ));
    if account.credential_kind == "oauth" {
        // The sign-in's own end — no refresh moves it.
        rows.push(ModalRow::field(
            "login",
            account.login_expires_at_ms.map_or_else(
                || "end unknown until the next token refresh".to_string(),
                |ms| format!("ends {}", until(UNIX_EPOCH + Duration::from_millis(ms))),
            ),
        ));
    }
    rows.push(ModalRow::field(
        "stamps",
        format!(
            "expires_at {} · last_refresh {}",
            account
                .token_expires_at_ms
                .map(|ms| format!("{ms} ({})", abs(UNIX_EPOCH + Duration::from_millis(ms))))
                .unwrap_or_else(|| dash.clone()),
            account
                .last_refresh_ms
                .map(|ms| format!("{ms} ({})", abs(UNIX_EPOCH + Duration::from_millis(ms))))
                .unwrap_or_else(|| dash.clone()),
        ),
    ));

    let history = view
        .auth_history
        .get(&account.id.0)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if !history.is_empty() {
        rows.push(ModalRow::Section("authentication / usage history"));
        rows.extend(
            auth_history_lines(history, ctx.tz_offset)
                .into_iter()
                .map(ModalRow::Plain),
        );
    }

    // --- 7d window ----------------------------------------------------------
    let consecutive_failures = view
        .poll_health
        .get(&account.id.0)
        .map_or(0, |h| h.consecutive_failures);
    let max_age = params.usage_max_age;
    // --- quota windows: a bar of what is left per window -------------------
    // The 7d window and every model-scoped limit (Fable) get a bar with the
    // reset beside it, each followed by its raw facts, so nothing the old
    // text rows printed is lost (utilization to three places, effective
    // value, source, age, state).
    use twolab_tui::status_card::Limit;
    let source = |w: &QuotaWindow| match w.source {
        crate::scheduler::window::WindowSource::Headers => "headers",
        crate::scheduler::window::WindowSource::UsagePoll => "poll",
    };
    let limit = |w: &QuotaWindow| {
        let resets = match w.resets_at.duration_since(now) {
            Ok(left) if !left.is_zero() => {
                format!("{} · {}", select::compact_duration(left), abs(w.resets_at))
            }
            _ => format!("elapsed · {}", abs(w.resets_at)),
        };
        Limit::used(w.effective_utilization(now) * 100.0)
            .thresholds(format::GAUGE_YELLOW_AT, format::GAUGE_RED_AT)
            .resets(resets)
    };
    rows.push(ModalRow::Section("windows"));
    let display = classify_window_display(&account.seven_day, now, max_age, consecutive_failures);
    match &account.seven_day {
        None => {
            rows.push(ModalRow::Limit("7d".into(), Limit::unknown()));
            rows.push(ModalRow::field(
                "7d raw",
                format!("no data · state {}", display.label()),
            ));
        }
        Some(w) => {
            rows.push(ModalRow::Limit("7d".into(), limit(w)));
            rows.push(ModalRow::field(
                "7d raw",
                format!(
                    "util {:.3} · eff {:.3} · fetched {} · {} · expired {} · state {}",
                    w.utilization,
                    w.effective_utilization(now),
                    ago(w.fetched_at),
                    source(w),
                    yes_no(w.is_expired(now)),
                    display.label(),
                ),
            ));
        }
    }
    let fable_ceiling = select::effective_limits(account, params).1;
    if account.scoped_limits.is_empty() {
        rows.push(ModalRow::field("scoped", format!("{dash} (none recorded)")));
    }
    for scoped in &account.scoped_limits {
        let window = &scoped.window;
        rows.push(ModalRow::Limit(scoped.scope_label.clone(), limit(window)));
        rows.push(ModalRow::field(
            &format!("{} raw", scoped.scope_label),
            format!(
                "util {:.3} · severity {} · active {} · constraining {} (ceiling {}) · fetched {}",
                window.utilization,
                scoped.severity.label(),
                yes_no(scoped.is_active),
                yes_no(scoped.is_constraining(now, fable_ceiling)),
                format::percent(fable_ceiling),
                ago(window.fetched_at),
            ),
        ));
    }

    // --- cooldowns ---------------------------------------------------------
    rows.push(ModalRow::Section("cooldown"));
    rows.push(ModalRow::field(
        "account",
        match account.cooldown_until {
            None => format!("none · source {dash}"),
            Some(at) => format!(
                "until {} · source {}",
                until(at),
                match account.cooldown_source {
                    Some(crate::scheduler::CooldownSource::RetryAfter) => "retry-after",
                    Some(crate::scheduler::CooldownSource::Heuristic) => "heuristic",
                    None => "—",
                }
            ),
        },
    ));
    if account.scoped_cooldowns.is_empty() {
        rows.push(ModalRow::field("scoped", format!("{dash} (none parked)")));
    }
    for cooldown in &account.scoped_cooldowns {
        rows.push(ModalRow::field(
            cooldown.label.as_str(),
            format!(
                "until {} · set {} · reason {:?}",
                until(cooldown.until),
                ago(cooldown.set_at),
                cooldown.reason,
            ),
        ));
    }

    // --- ceilings ----------------------------------------------------------
    let (seven_max, fable_max) = select::effective_limits(account, params);
    let override_of = |value: Option<f64>, global: f64| match value {
        Some(v) => format!("{} (override)", format::percent(v)),
        None => format!("{dash} (global {})", format::percent(global)),
    };
    rows.push(ModalRow::Section("limits"));
    rows.push(ModalRow::field(
        "override",
        format!(
            "7d {} · fbl {}",
            override_of(account.limits.seven_day_max, params.seven_day_max),
            override_of(account.limits.fable_weekly_max, params.fable_weekly_max),
        ),
    ));
    rows.push(ModalRow::field(
        "effective",
        format!(
            "7d {} · fbl {}",
            format::percent(seven_max),
            format::percent(fable_max),
        ),
    ));

    // --- lifetime totals ---------------------------------------------------
    let totals = view.totals_for(&account.id.0);
    rows.push(ModalRow::Section("lifetime"));
    rows.push(ModalRow::field(
        "requests",
        format!(
            "{} req · {} ok · {} err",
            format::human_count(totals.requests),
            format::human_count(totals.ok),
            format::human_count(totals.errors),
        ),
    ));
    rows.push(ModalRow::field(
        "tokens",
        format!(
            "in {} · out {} · total {}",
            format::human_count(totals.tokens_in),
            format::human_count(totals.tokens_out),
            format::human_count(totals.tokens_in.saturating_add(totals.tokens_out)),
        ),
    ));

    // --- usage poller health ----------------------------------------------
    rows.push(ModalRow::Section("poll"));
    match view.poll_health(&account.id.0) {
        Some(health) => {
            rows.push(ModalRow::field(
                "health",
                format!(
                    "{} · failures {}",
                    health
                        .last_ok
                        .map(|at| format!("ok {}", ago(at)))
                        .unwrap_or_else(|| "no success yet".into()),
                    health.consecutive_failures,
                ),
            ));
            rows.push(ModalRow::field("next", until(health.next_at)));
        }
        None if is_polled_kind(account.credential_kind) => {
            rows.push(ModalRow::field("health", "not polled yet".into()))
        }
        // codex/apikey/openrouter accounts have no usage endpoint to poll.
        None => rows.push(ModalRow::field(
            "health",
            format!("n/a ({})", account.credential_kind),
        )),
    }

    // --- usage controls (.prd/16) ------------------------------------------
    rows.push(ModalRow::Section("resets"));
    match view.usage_control(&account.id.0) {
        None => rows.push(ModalRow::field(
            "control",
            if super::view::has_usage_controls(account.credential_kind) {
                super::view::reset_detail(None, now)
            } else {
                "this provider has none".to_string()
            },
        )),
        Some(control) => {
            if let Some(e) = &control.eligibility {
                rows.push(ModalRow::field(
                    "eligible",
                    format!(
                        "{} · reason {} · weekly resets {}",
                        e.eligible
                            .map(|b| b.to_string())
                            .unwrap_or_else(|| dash.clone()),
                        e.ineligible_reason.clone().unwrap_or_else(|| dash.clone()),
                        e.weekly_resets_at
                            .as_deref()
                            .map(|w| super::view::expiry_label(w, now))
                            .unwrap_or_else(|| dash.clone()),
                    ),
                ));
            }
            rows.push(ModalRow::field(
                "counts",
                format!(
                    "available {} · applicable {}",
                    control
                        .available_resets
                        .map(|n| n.to_string())
                        .unwrap_or_else(|| dash.clone()),
                    control
                        .applicable_resets
                        .map(|n| n.to_string())
                        .unwrap_or_else(|| dash.clone()),
                ),
            ));
            rows.push(ModalRow::field(
                "credits",
                if control.credits.is_empty() {
                    format!("{dash} (none listed)")
                } else {
                    format!("{} listed", control.credits.len())
                },
            ));
            for (i, credit) in control.credits.iter().enumerate() {
                let field = |value: &Option<String>| value.clone().unwrap_or_else(|| dash.clone());
                rows.push(ModalRow::field(
                    &format!("#{}", i + 1),
                    format!(
                        "id {} · type {} · status {} · granted {} · expires {} · title {} · desc {}",
                        field(&credit.id),
                        field(&credit.reset_type),
                        field(&credit.status),
                        field(&credit.granted_at),
                        credit
                            .expires_at
                            .as_deref()
                            .map(|e| super::view::expiry_label(e, now))
                            .unwrap_or_else(|| dash.clone()),
                        field(&credit.title),
                        field(&credit.description),
                    ),
                ));
            }
            let stamp = |ms: Option<u64>| {
                ms.map(|ms| ago(UNIX_EPOCH + Duration::from_millis(ms)))
                    .unwrap_or_else(|| dash.clone())
            };
            rows.push(ModalRow::field(
                "last",
                format!(
                    "refresh {} · reset {} · error {} ({})",
                    stamp(control.last_refresh_ms),
                    stamp(control.last_reset_ms),
                    control.last_error.clone().unwrap_or_else(|| dash.clone()),
                    stamp(control.last_error_ms),
                ),
            ));
            rows.push(ModalRow::field(
                "pending",
                format!(
                    "request {} · credit {}",
                    control
                        .pending_request_id
                        .clone()
                        .unwrap_or_else(|| dash.clone()),
                    control
                        .pending_credit_id
                        .clone()
                        .unwrap_or_else(|| dash.clone()),
                ),
            ));
        }
    }
    if history.is_empty() {
        rows.push(ModalRow::Section("authentication / usage history"));
        rows.extend(
            auth_history_lines(history, ctx.tz_offset)
                .into_iter()
                .map(ModalRow::Plain),
        );
    }
    modal_rows_lines(rows, width)
}

fn auth_history_lines(
    history: &[crate::account_history::AccountEvent],
    offset: i64,
) -> Vec<Line<'static>> {
    if history.is_empty() {
        return vec![Line::from(
            " No recorded history yet; events before this upgrade are unknown.",
        )];
    }
    let mut lines = vec![Line::from(format!(
        " Newest first · {} retained (up to 64/account) · local time · bodies/tokens omitted",
        history.len()
    ))];
    for event in history {
        let stamp = format::month_day_hm(UNIX_EPOCH + Duration::from_millis(event.at_ms), offset);
        let http = event.http_status.map_or_else(
            || "HTTP unavailable".into(),
            |status| format!("HTTP {status}"),
        );
        let count = if event.count > 1 {
            format!(
                " ×{} since {}",
                event.count,
                format::month_day_hm(
                    UNIX_EPOCH + Duration::from_millis(event.first_at_ms),
                    offset
                )
            )
        } else {
            String::new()
        };
        lines.push(Line::from(format!(
            " {stamp} · {} · {} · {http}{count}",
            event.source, event.outcome
        )));
        lines.push(Line::from(format!(
            "   {} → {}",
            event.reason, event.effect
        )));
        if let Some(retry) = event.retry_at_ms {
            lines.push(Line::from(format!(
                "   next poll {} · failures {}",
                format::month_day_hm(UNIX_EPOCH + Duration::from_millis(retry), offset),
                event.consecutive_failures
            )));
        }
    }
    lines
}

/// The account detail modal (.prd/19 rules 6–7): everything the view records
/// about ONE account, opened by a left-click on its table row and pinned to
/// the account's REAL id. A twolab-tui [`Modal`](twolab_tui::modal::Modal)
/// sized to its body up to 80% × 85% of the screen, scrolling with the
/// library's scrollbar and saying which rows are in view. `None` = that id
/// is no longer in the snapshot, the runtime's signal to close the modal
/// (same contract as the input modal's aged-out entry).
fn draw_account_modal(
    frame: &mut Frame,
    view: &DashboardView,
    ctx: &FrameCtx,
    chrome: &Chrome,
    modal: &AccountModal,
) -> Option<twolab_tui::modal::ModalLayout> {
    use twolab_tui::modal::{Modal, ModalSize, PopupSize};
    let account = view
        .snapshot
        .accounts
        .iter()
        .find(|a| a.id.0 == modal.account)?;

    let title = format!(
        "{}, {}",
        masked_name(&account.id.0, ctx.mask),
        account.credential_kind,
    );
    let popup = |body: Vec<Line<'static>>| {
        Modal::new(title.clone())
            .body(body)
            .footer(modal_scroll_hints())
            .fit_content(PopupSize::Percent(80), PopupSize::Percent(85))
            .theme(THEME)
    };
    let area = frame.area();
    // The window cards lay out at the body's width, which the body decides:
    // size the popup with the cards at their widest, then lay them out at
    // the width that gave and keep that width.
    let wide_modal = popup(account_modal_lines(view, ctx, chrome, account, u16::MAX));
    let wide = wide_modal.outer(area);
    // The library's own geometry (border only from 4×3 up, padding from 8
    // wide, the scrollbar column when the body overflows) — not a copy of it.
    let body_w = wide_modal.layout(area, &modal.state).body.width;
    let popup = popup(account_modal_lines(view, ctx, chrome, account, body_w))
        .width(ModalSize::Fixed(PopupSize::Cells(wide.width)));
    let mut state = modal.state.clone();
    Some(popup.render(area, frame.buffer_mut(), &mut state))
}

/// Prebuilt, immutable content of the raw viewer — one tab per captured
/// payload leg, built ONCE off the UI thread when the raw-io record arrives
/// (a body can be 8 MiB; per-frame construction would stutter the render
/// loop). The modal holds it behind an `Arc` so the per-frame `Chrome` clone
/// stays cheap.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RawContent {
    /// Payload tabs in wire order (UI-8): client→llmux request, llmux→api
    /// request, api→llmux response, llmux→client response. The upstream pair
    /// exists only on TRANSLATED exchanges (codex/grok) — the claude
    /// passthrough is byte-identity, so those records show the classic 2 tabs.
    pub tabs: Vec<RawTabContent>,
    /// Whole-record pretty JSON — the `save all` payload.
    pub record_json: String,
    /// Every tab's labeled plain body concatenated — the `copy all` payload.
    pub all_text: String,
}

/// One payload tab: prebuilt styled lines plus the plain-text payloads the
/// copy/save actions hand out (prebuilt too — a button press must not walk
/// megabytes of styled spans on the UI thread).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RawTabContent {
    pub label: &'static str,
    pub lines: Vec<Line<'static>>,
    /// Whether a line is longer than [`RAW_LONG_LINE`] bytes: those are
    /// wrapped once per width by the viewer itself, not every frame.
    pub long_lines: bool,
    /// The raw body verbatim — the `copy` / `save` payload.
    pub body_text: String,
    /// `copy as curl` for this tab's SIDE of the exchange: client tabs carry
    /// the client request against llmux, upstream tabs the rewritten request
    /// against the provider (a response is reproduced by replaying its
    /// request).
    pub curl: String,
}

/// What the opener knows at click time, threaded into the off-thread content
/// build: the general metadata lines plus what the curl builder needs — the
/// raw-io record stores neither the client method/path nor the local base
/// URL.
#[derive(Debug, Clone)]
pub(crate) struct RawGeneral {
    pub lines: Vec<Line<'static>>,
    pub method: String,
    pub path: String,
    /// `http://localhost:<port>` (local) or the attach base URL (remote).
    pub base_url: String,
}

/// Reconstruct a copy-pasteable `curl` for one side of the exchange. Redacted
/// header values stay verbatim (`•••redacted` — the user substitutes real
/// credentials); headers curl manages itself (content-length, host,
/// accept-encoding) are dropped so the command replays cleanly. Single quotes
/// are shell-escaped.
fn curl_command(
    method: &str,
    url: &str,
    headers: Option<&[(String, String)]>,
    body: &str,
) -> String {
    let sh = |t: &str| t.replace('\'', "'\\''");
    // Quote the method too: `http::Method` accepts RFC 7230 `tchar`
    // extension tokens (backtick, `$`, `|`, `&`, `'`…), and the client's raw
    // method rides into here — an unquoted `-X `id`` would run a command
    // substitution when the operator pastes the "copy as curl" output.
    let mut out = format!("curl -X '{}' '{}'", sh(method), sh(url));
    for (name, value) in headers.unwrap_or_default() {
        if matches!(
            name.as_str(),
            "content-length" | "host" | "accept-encoding" | "connection"
        ) {
            continue;
        }
        out.push_str(&format!(" \\\n  -H '{}: {}'", sh(name), sh(value)));
    }
    if !body.is_empty() {
        out.push_str(&format!(" \\\n  --data-raw '{}'", sh(body)));
    }
    out
}

/// Assemble one [`RawTabContent`], noting whether any line is too long to
/// wrap on every frame.
fn raw_tab(
    label: &'static str,
    lines: Vec<Line<'static>>,
    body_text: String,
    curl: String,
) -> RawTabContent {
    let long_lines = lines.iter().any(|l| line_bytes(l) > RAW_LONG_LINE);
    RawTabContent {
        label,
        lines,
        long_lines,
        body_text,
        curl,
    }
}

/// A raw-viewer line longer than this many bytes is wrapped once per width
/// by the viewer ([`raw_long_lines`]), not by `JsonView` on every frame: the
/// widget wraps a whole line to draw any of its rows, and a truncated stream
/// body or a base64 image can be one 8 MiB line (≈ 230 ms a frame).
const RAW_LONG_LINE: usize = 16 * 1024;

fn line_bytes(line: &Line) -> usize {
    line.spans.iter().map(|s| s.content.len()).sum()
}

/// Section header line (`── request headers ──` style) for the raw viewer.
fn raw_section(title: &str) -> Line<'static> {
    Line::from(Span::styled(
        format!("── {title} ──"),
        Style::new().fg(THEME.muted).add_modifier(Modifier::BOLD),
    ))
}

/// One `name: value` header line (name cyan, value plain — CDT's palette).
fn raw_header_line(name: &str, value: &str) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!("{name}: "), Style::new().fg(THEME.accent)),
        Span::raw(value.to_string()),
    ])
}

/// Header block for one side of the exchange: each captured pair, or a single
/// dim placeholder when the record predates header capture.
fn raw_header_lines(headers: Option<&[(String, String)]>) -> Vec<Line<'static>> {
    match headers {
        Some(pairs) if !pairs.is_empty() => {
            pairs.iter().map(|(n, v)| raw_header_line(n, v)).collect()
        }
        Some(_) => vec![Line::from(Span::styled("(no headers)", dim()))],
        None => vec![Line::from(Span::styled(
            "(not captured — record predates header capture)",
            dim(),
        ))],
    }
}

/// Highlight one line of (pretty-printed) JSON into styled spans: keys cyan,
/// string values green, numbers yellow, `true`/`false`/`null` magenta,
/// punctuation dim. Pretty-printed JSON never splits a string across lines
/// (escapes keep them single-line), so a per-line pass is lossless. Scanning
/// is byte-based but only ever splits at ASCII bytes — always char-safe.
fn highlight_json_line(line: &str) -> Line<'static> {
    twolab_tui::json_view::json_line_with(line, &RAW_JSON_STYLES)
}

/// The raw viewer's JSON colours (keys cyan, strings green, numbers yellow,
/// keywords magenta, punctuation dim), fed to twolab-tui's highlighter.
const RAW_JSON_STYLES: twolab_tui::json_view::JsonStyles = twolab_tui::json_view::JsonStyles {
    key: Style::new().fg(THEME.accent),
    string: Style::new().fg(THEME.done),
    number: Style::new().fg(THEME.warn),
    keyword: Style::new().fg(palette::JSON_KEYWORD),
    punct: Style::new().fg(THEME.muted),
};

/// Render a captured body as styled lines, one per source line (the viewer
/// wraps them at its width). A body that parses as ONE JSON document is
/// pretty-printed and highlighted (the CDT "preview" view). An SSE /
/// plain-text body keeps its own lines; `data: {json}` SSE lines get their
/// payload highlighted inline. Anything else renders plain.
pub(crate) fn raw_body_lines(body: &str) -> Vec<Line<'static>> {
    if body.is_empty() {
        return vec![Line::from(Span::styled("(empty body)", dim()))];
    }
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(body) {
        if let Ok(pretty) = serde_json::to_string_pretty(&value) {
            return pretty.lines().map(highlight_json_line).collect();
        }
    }
    body.lines()
        .map(|line| {
            if let Some(rest) = line.strip_prefix("data: ") {
                if serde_json::from_str::<serde_json::Value>(rest).is_ok() {
                    let mut spans = vec![Span::styled("data: ".to_string(), dim())];
                    spans.extend(highlight_json_line(rest).spans);
                    return Line::from(spans);
                }
            }
            Line::from(Span::raw(line.to_string()))
        })
        .collect()
}

/// The raw viewer's body cache, kept across frames for the opened modal:
/// `JsonView`'s measured rows and, on a tab with [`RAW_LONG_LINE`]s, those
/// lines wrapped once at the width. `Chrome` is cloned every frame, so the
/// cache sits behind a shared lock that the frame drawing the modal fills;
/// a new modal starts a new one. Two handles always compare equal: what a
/// cache has measured is not part of the modal's state.
#[derive(Debug, Clone, Default)]
pub(crate) struct RawBodyView(std::sync::Arc<std::sync::Mutex<RawBodyCache>>);

impl PartialEq for RawBodyView {
    fn eq(&self, _: &RawBodyView) -> bool {
        true
    }
}

#[derive(Debug, Default)]
pub(crate) struct RawBodyCache {
    state: twolab_tui::json_view::JsonViewState,
    long: Option<RawLongLines>,
}

/// A tab's lines with every [`RAW_LONG_LINE`] wrapped at one width.
#[derive(Debug)]
struct RawLongLines {
    /// (body generation, width) the rows were wrapped for.
    key: (u64, usize),
    lines: Vec<Line<'static>>,
    /// Per wrapped source line: its first display line, its rows, and the
    /// rows added by the wrapped lines before it.
    splits: Vec<(usize, usize, usize)>,
}

impl RawLongLines {
    /// The source line a display line belongs to (0-based).
    fn source(&self, display: usize) -> usize {
        let k = self
            .splits
            .partition_point(|&(start, _, _)| start <= display);
        match k.checked_sub(1).map(|i| self.splits[i]) {
            None => display,
            Some((start, rows, before)) if display < start + rows => start - before,
            Some((_, rows, before)) => display - before - (rows - 1),
        }
    }

    /// Rows added by wrapping: display lines minus source lines.
    fn added(&self) -> usize {
        self.splits
            .last()
            .map_or(0, |&(_, rows, before)| before + rows - 1)
    }
}

/// `lines` with every line over [`RAW_LONG_LINE`] bytes wrapped at `width`
/// — the rows `JsonView` would draw for it (continuation rows hang under the
/// line's indent), so only their count differs from the source.
fn raw_long_lines(lines: &[Line<'static>], width: usize, key: (u64, usize)) -> RawLongLines {
    let mut out = Vec::with_capacity(lines.len());
    let mut splits = Vec::new();
    let mut added = 0;
    for line in lines {
        if line_bytes(line) <= RAW_LONG_LINE {
            out.push(line.clone());
            continue;
        }
        let rows = wrap_ascii(line, width)
            .unwrap_or_else(|| twolab_tui::json_view::wrap_line(line, width));
        splits.push((out.len(), rows.len(), added));
        added += rows.len().saturating_sub(1);
        out.extend(rows);
    }
    RawLongLines {
        key,
        lines: out,
        splits,
    }
}

/// [`twolab_tui::json_view::wrap_line`] for a line of printable ASCII (one
/// cell per byte), by slicing instead of walking graphemes — an 8 MiB base64
/// string wraps in milliseconds. `None` for any other line.
fn wrap_ascii(line: &Line<'static>, width: usize) -> Option<Vec<Line<'static>>> {
    let printable = |s: &Span| s.content.bytes().all(|b| (0x20..0x7f).contains(&b));
    if !line.spans.iter().all(printable) {
        return None;
    }
    let width = width.max(1);
    let lead = line
        .spans
        .iter()
        .flat_map(|s| s.content.bytes())
        .take_while(|&b| b == b' ')
        .count();
    let hang = lead.min(width / 2);
    let mut rows: Vec<Line<'static>> = Vec::new();
    let mut row: Vec<Span<'static>> = Vec::new();
    let mut col = 0;
    for span in &line.spans {
        let mut rest = span.content.as_ref();
        while !rest.is_empty() {
            if col == width {
                rows.push(Line::from(std::mem::take(&mut row)));
                if hang > 0 {
                    row.push(Span::raw(" ".repeat(hang)));
                }
                col = hang;
            }
            let take = rest.len().min(width - col);
            row.push(Span::styled(rest[..take].to_string(), span.style));
            rest = &rest[take..];
            col += take;
        }
    }
    if !row.is_empty() || rows.is_empty() {
        rows.push(Line::from(row));
    }
    Some(rows)
}

/// General-metadata lines for the raw viewer's Request tab, built at OPEN time
/// from the activity entry (the raw-io record repeats only a subset). Mirrors
/// CDT's "General" block. `id == 0` marks a pre-UI-7 entry with no raw link.
/// `mask` is the live `email_anonymous` setting: the account is named like on
/// every other surface.
pub(crate) fn raw_general_lines(entry: &Completed, mask: bool) -> Vec<Line<'static>> {
    let CompletedBody::Request {
        id,
        method,
        path,
        account,
        status,
        duration,
        group,
        model,
        effort,
        fast,
        user_id,
        kind,
        ..
    } = &entry.body
    else {
        return Vec::new();
    };
    let field = |label: &str, value: String| {
        Line::from(vec![
            Span::styled(format!("{label:<12}"), Style::new().fg(THEME.accent)),
            Span::raw(value),
        ])
    };
    let status_color = if *status < 400 {
        THEME.done
    } else {
        THEME.fail
    };
    let model_label = match (group.as_deref(), model.as_deref()) {
        (Some(g), Some(m)) => format!("{g} {m}"),
        (Some(g), None) => g.to_string(),
        (None, Some(m)) => m.to_string(),
        (None, None) => "—".to_string(),
    };
    let effort_label = effort
        .as_deref()
        .map(|e| format!(" · effort {e}"))
        .unwrap_or_default();
    let fast_label = match fast {
        Some(true) => " · fast",
        Some(false) => "",
        None => " · fast?", // pre-field history: unknown, never claimed off
    };
    let mut lines = vec![
        raw_section("general"),
        field("request", format!("{method} {path}")),
        Line::from(vec![
            Span::styled(format!("{:<12}", "status"), Style::new().fg(THEME.accent)),
            Span::styled(status.to_string(), Style::new().fg(status_color)),
            Span::styled(
                format!("  ·  {} elapsed", format::elapsed_secs(*duration)),
                dim(),
            ),
        ]),
        field(
            "time",
            format::month_day_hm(entry.at, format::local_offset_secs(entry.at)),
        ),
        field("id", format!("#{id}")),
        field("model", format!("{model_label}{effort_label}{fast_label}")),
        field(
            "account",
            masked_name(account.as_deref().unwrap_or("?"), mask),
        ),
    ];
    if let Some(kind) = kind.as_deref() {
        lines.push(field("kind", kind.to_string()));
    }
    if let Some(uid) = user_id.as_deref() {
        lines.push(field("client", uid.to_string()));
    }
    lines
}

/// Build the full per-tab content from a fetched raw-io record + what the
/// opener captured from the entry ([`RawGeneral`]). Runs OFF the UI thread.
/// Tab order is the wire order (UI-8): client request → upstream request →
/// upstream response → client response; the upstream pair appears only when
/// the record carries an `upstream` half (translated exchanges).
pub(crate) fn raw_content_from_record(
    general: RawGeneral,
    record: &crate::proxy::raw_io::RawIoRecord,
) -> RawContent {
    let client_url = format!("{}{}", general.base_url.trim_end_matches('/'), general.path);
    let client_curl = curl_command(
        &general.method,
        &client_url,
        record.request_headers.as_deref(),
        &record.request_body,
    );

    let mut tabs: Vec<RawTabContent> = Vec::new();

    // Tab 1: the request Claude Code sent llmux.
    let mut lines = general.lines;
    lines.push(Line::default());
    lines.push(raw_section("request headers"));
    lines.extend(raw_header_lines(record.request_headers.as_deref()));
    lines.push(Line::default());
    lines.push(raw_section(&format!(
        "request body · {} bytes",
        record.request_body.len()
    )));
    lines.extend(raw_body_lines(&record.request_body));
    tabs.push(raw_tab(
        "Request",
        lines,
        record.request_body.clone(),
        client_curl.clone(),
    ));

    // Tabs 2+3: the rewritten exchange with the provider (translate path).
    if let Some(up) = record.upstream.as_ref() {
        let upstream_curl = curl_command(
            &general.method,
            up.url.as_deref().unwrap_or("<upstream url not captured>"),
            up.request_headers.as_deref(),
            up.request_body.as_deref().unwrap_or(""),
        );
        if up.url.is_some() || up.request_body.is_some() || up.request_headers.is_some() {
            let mut lines = vec![raw_section("upstream request — llmux → api")];
            if let Some(url) = up.url.as_deref() {
                lines.push(raw_header_line("url", url));
            }
            lines.push(Line::default());
            lines.push(raw_section("request headers"));
            lines.extend(raw_header_lines(up.request_headers.as_deref()));
            lines.push(Line::default());
            let body = up.request_body.clone().unwrap_or_default();
            lines.push(raw_section(&format!("request body · {} bytes", body.len())));
            lines.extend(raw_body_lines(&body));
            tabs.push(raw_tab("Upstream Req", lines, body, upstream_curl.clone()));
        }
        if up.response_body.is_some() || up.response_headers.is_some() {
            let mut lines = vec![raw_section("upstream response — api → llmux")];
            lines.push(Line::default());
            lines.push(raw_section("response headers"));
            lines.extend(raw_header_lines(up.response_headers.as_deref()));
            lines.push(Line::default());
            let body = up.response_body.clone().unwrap_or_default();
            lines.push(raw_section(&format!(
                "response body · {} bytes",
                body.len()
            )));
            lines.extend(raw_body_lines(&body));
            tabs.push(raw_tab("Upstream Resp", lines, body, upstream_curl));
        }
    }

    // Last tab: the response llmux delivered to Claude Code.
    let mut lines = vec![raw_section("response")];
    lines.push(Line::from(vec![
        Span::styled(format!("{:<12}", "status"), Style::new().fg(THEME.accent)),
        Span::raw(
            record
                .status
                .map(|s| s.to_string())
                .unwrap_or_else(|| "?".into()),
        ),
    ]));
    lines.push(Line::default());
    lines.push(raw_section("response headers"));
    lines.extend(raw_header_lines(record.response_headers.as_deref()));
    lines.push(Line::default());
    lines.push(raw_section(&format!(
        "response body · {} bytes",
        record.response_body.len()
    )));
    lines.extend(raw_body_lines(&record.response_body));
    tabs.push(raw_tab(
        "Response",
        lines,
        record.response_body.clone(),
        client_curl,
    ));

    let all_text = tabs
        .iter()
        .map(|t| format!("── {} ──\n{}\n\n", t.label, t.body_text))
        .collect::<String>();
    let record_json = serde_json::to_string_pretty(record).unwrap_or_else(|_| "{}".to_string());
    RawContent {
        tabs,
        record_json,
        all_text,
    }
}

/// The raw viewer's keys (its bottom-border legend; the `?` help lists them).
const RAW_KEYS: [(&str, &str); 8] = [
    ("←→/tab", "switch"),
    ("↑↓", "scroll"),
    ("c", "copy"),
    ("C", "curl"),
    ("a", "copy all"),
    ("s", "save"),
    ("S", "save all"),
    ("esc", "close"),
];

/// Draw the raw request/response viewer (UI-7/UI-8): a near-full-screen modal
/// with a payload tab strip (2 or 4 tabs, the library `Tabs` the main row
/// uses), top-right action buttons, and the active tab's lines — the general
/// and header sections as plain lines, then the body — in a twolab-tui
/// `JsonView`: wrapped at the width, `lines a–b of n` below, a scrollbar that
/// can be dragged when it overflows. Returns the frame's [`RawModalChrome`]
/// (scroll clamp, page, scrollbar and click rects) so the runtime can clamp
/// the offset and route keys and clicks.
/// `clock` and `motion` are the frame's [`Chrome`] values; they drive the
/// Loading label's shimmer.
fn draw_raw_modal(
    frame: &mut Frame,
    modal: &RawModal,
    clock: Duration,
    motion: twolab_tui::Motion,
    hits: &mut Hits,
) -> RawModalChrome {
    let full = frame.area();
    let mut area = Rect {
        height: full.height.saturating_sub(2),
        ..full
    };
    // Its bottom border carries the key legend: keep it above the two footer
    // rows (at 24 rows the footer used to cover it).
    area.height = area.height.min(
        frame
            .area()
            .bottom()
            .saturating_sub(2)
            .saturating_sub(area.y),
    );
    frame.render_widget(Clear, area);

    // The bottom hint doubles as the action-feedback line: a fresh flash
    // ("copied 4132 bytes → pbcopy", "saved → ~/Downloads/…") replaces the key
    // legend until it expires.
    // The chrome carries a flash only while it is live (the app drops it at
    // its TTL), so nothing here reads a clock.
    let hint = match &modal.flash {
        Some((msg, _)) => {
            let mut spans = vec![Span::raw(" ")];
            spans.extend(outcome_spans(msg.outcome, &msg.text));
            spans.push(Span::raw(" "));
            cells::truncate_line(Line::from(spans), usize::from(area.width.saturating_sub(4)))
                .centered()
        }
        // The key legend fitted to the border it sits on: whole hints drop
        // (`… +N more`) instead of the line being cut on both sides.
        _ => {
            let mut legend = keybar_after(
                vec![Span::raw(" ")],
                &RAW_KEYS,
                area.width.saturating_sub(4),
            );
            legend.spans.push(Span::raw(" "));
            legend.centered()
        }
    };
    // Action buttons ride the top border, right-aligned (UI-8). Reserve their
    // width FIRST and clip the title to what's left (+ a 1-cell gap) so the
    // buttons — the requested interactive affordance — never overwrite the
    // title on a narrow (~80-col) terminal; the title degrades instead.
    const BUTTONS: [RawButton; 5] = [
        RawButton::Copy,
        RawButton::CopyCurl,
        RawButton::CopyAll,
        RawButton::Save,
        RawButton::SaveAll,
    ];
    let btn_w = |b: RawButton| b.label().len() as u16 + 2; // " label "
    let total: u16 = BUTTONS.iter().map(|b| btn_w(*b)).sum::<u16>() + (BUTTONS.len() as u16 - 1);
    let border_row_w = area.width.saturating_sub(2);
    let buttons_fit = total <= border_row_w;
    let title_budget = if buttons_fit {
        border_row_w.saturating_sub(total + 1)
    } else {
        border_row_w
    };
    let title = cells::truncate(&modal.title, usize::from(title_budget)).into_owned();

    let block = Block::new()
        .borders(Borders::ALL)
        .border_style(dim())
        .title(Span::styled(
            title,
            Style::new().add_modifier(Modifier::BOLD),
        ))
        .title_bottom(hint);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let mut chrome = RawModalChrome {
        area,
        ..RawModalChrome::default()
    };
    if inner.height < 2 || inner.width == 0 {
        return chrome;
    }

    // Rendered as an exact-rect Paragraph so the recorded hit rects are
    // authoritative.
    if buttons_fit {
        let mut x = area.x + 1 + border_row_w - total;
        let mut spans: Vec<Span<'static>> = Vec::new();
        let row_area = Rect {
            x,
            y: area.y,
            width: total,
            height: 1,
        };
        for (i, btn) in BUTTONS.iter().enumerate() {
            if i > 0 {
                spans.push(Span::styled("│", dim()));
                x += 1;
            }
            let w = btn_w(*btn);
            let button = Rect {
                x,
                y: area.y,
                width: w,
                height: 1,
            };
            hits.push(button, ClickTarget::RawButton(*btn));
            spans.push(Span::styled(
                format!(" {} ", btn.label()),
                Style::new().fg(THEME.accent),
            ));
            x += w;
        }
        frame.render_widget(Paragraph::new(Line::from(spans)), row_area);
    }

    // Content viewport: under the tab strip (row 0) and a spacer; the
    // JsonView keeps its last row for `lines a–b of n` and its right column
    // for the scrollbar when the lines overflow.
    let viewport = Rect {
        x: inner.x,
        y: inner.y + 2,
        width: inner.width,
        height: inner.height.saturating_sub(2),
    };
    let content = match &modal.state {
        RawModalState::Loading => {
            let wait = Style::new().fg(THEME.wait);
            let glyph =
                twolab_tui::spinner::SpinnerKind::Braille.glyph(loading_spin(modal.spin, motion));
            let mut spans = vec![Span::styled(format!(" {glyph} "), wait)];
            spans.extend(loading_label(
                "loading raw record…",
                wait,
                clock.saturating_sub(modal.since),
                motion,
            ));
            frame.render_widget(Paragraph::new(Line::from(spans)), viewport);
            return chrome;
        }
        RawModalState::Failed(msg) => {
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    format!(" {msg}"),
                    Style::new().fg(THEME.fail),
                )))
                .wrap(Wrap { trim: false }),
                viewport,
            );
            return chrome;
        }
        RawModalState::Ready(content) => content,
    };

    // Tab strip: the library `Tabs` with the main row's look; one hit rect
    // per label as drawn, measured in cells.
    let active = modal.tab.min(content.tabs.len().saturating_sub(1));
    let strip = twolab_tui::tabs::Tabs::new(
        content
            .tabs
            .iter()
            .map(|t| twolab_tui::tabs::Tab::new(t.label)),
    )
    .active(active)
    .theme(THEME)
    .hints(twolab_tui::tabs::Hints::Off);
    let layout = strip.render_layout(Rect { height: 1, ..inner }, frame.buffer_mut());
    hits.extend(
        layout
            .hits
            .iter()
            .map(|h| (h.rect, ClickTarget::RawTab(h.index))),
    );

    if viewport.height == 0 || viewport.width == 0 {
        return chrome;
    }
    let Some(tab) = content.tabs.get(active) else {
        return chrome;
    };
    draw_raw_body(frame, viewport, modal, active, tab, &mut chrome);
    chrome
}

/// The active tab's lines in a `JsonView` over `viewport`, with its cache
/// (row starts, long lines wrapped at this width) kept on the modal. The
/// widget's ratatui scrollbar is drawn over with the library scrollbar the
/// tables use, so the thumb drawn is the thumb a press or drag acts on.
fn draw_raw_body(
    frame: &mut Frame,
    viewport: Rect,
    modal: &RawModal,
    active: usize,
    tab: &RawTabContent,
    chrome: &mut RawModalChrome,
) {
    use ratatui::widgets::StatefulWidget;
    use twolab_tui::json_view::JsonView;
    use twolab_tui::scrollbar::{ScrollPos, Scrollbar};

    let mut cache = modal.view.0.lock().unwrap_or_else(|e| e.into_inner());
    let cache = &mut *cache;
    // Long lines are wrapped here at the width the view draws them at once
    // it scrolls (one column for the scrollbar) — they always overflow.
    let wrap_w = usize::from(viewport.width.saturating_sub(1)).max(1);
    let body = modal.generation.wrapping_mul(8).wrapping_add(active as u64);
    let long = if tab.long_lines {
        let key = (body, wrap_w);
        if cache.long.as_ref().is_none_or(|l| l.key != key) {
            cache.long = Some(raw_long_lines(&tab.lines, wrap_w, key));
        }
        cache.long.as_ref()
    } else {
        None
    };
    // One generation per body (and per wrap width when long lines are
    // wrapped here): a tab switch or a new record re-measures.
    let generation = body
        .wrapping_mul(1 << 16)
        .wrapping_add(long.map_or(0, |_| wrap_w as u64));
    cache.state.set_generation(generation);
    cache.state.scroll = modal.scroll;
    let lines = long.map_or(tab.lines.as_slice(), |l| l.lines.as_slice());
    let view = JsonView::new(lines).hints(false).theme(THEME);
    (&view).render(viewport, frame.buffer_mut(), &mut cache.state);

    let max = cache.state.max_scroll().unwrap_or(0);
    let view_h = usize::from(viewport.height.saturating_sub(1)).max(1);
    chrome.max_scroll = max;
    chrome.page = view_h.saturating_sub(1).max(1);
    if max > 0 && viewport.width >= 2 && viewport.height >= 2 {
        let pos = ScrollPos::new(cache.state.scroll, max, view_h);
        let track = Rect {
            x: viewport.right() - 1,
            width: 1,
            height: viewport.height - 1,
            ..viewport
        };
        frame.render_widget(Scrollbar::new(pos).theme(THEME), track);
        chrome.bar = Some(TableScroll { pos, track });
    }
    // With long lines wrapped here the widget counted display lines; say the
    // position in the body's own lines instead.
    if let (Some(long), Some((first, last, n))) = (long, cache.state.shown()) {
        if viewport.height >= 2 {
            let n = n - long.added();
            let at = if max == 0 {
                format!("{n} lines")
            } else {
                format!(
                    "lines {}–{} of {n}",
                    long.source(first - 1) + 1,
                    long.source(last - 1) + 1
                )
            };
            let row = Rect {
                y: viewport.bottom() - 1,
                height: 1,
                ..viewport
            };
            frame.render_widget(Clear, row);
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(at, THEME.secondary()))).right_aligned(),
                row,
            );
        }
    }
}

/// Before the first document: which daemon is being asked, and since when.
fn draw_connecting(frame: &mut Frame, chrome: &Chrome) {
    use twolab_tui::working::Working;
    let host = chrome.attach.as_ref().and_then(|a| a.host.as_deref());
    let what = format!(
        "Asking the daemon{}…",
        host.map(|h| format!(" on {h}")).unwrap_or_default()
    );
    let working = Working::new(what)
        .elapsed(chrome.attach_wait)
        .header_age(chrome.attach_wait)
        .no_interrupt()
        .inline("q quits");
    let row = kit::row(frame.area(), 0);
    frame.render_widget(
        working.at(chrome.clock, THEME.with_motion(chrome.motion)),
        Rect {
            x: row.x + 1,
            width: row.width.saturating_sub(1),
            ..row
        },
    );
}

/// `path` with the home directory contracted to `~` (`/Users/me/.config/x`
/// → `~/.config/x`); verbatim when it is not under `home` — e.g. a remote
/// daemon's path seen from an attached client.
pub(super) fn contract_home(path: &str, home: Option<&std::path::Path>) -> String {
    let Some(home) = home
        .and_then(|h| h.to_str())
        .map(|h| h.trim_end_matches('/'))
    else {
        return path.to_string();
    };
    if home.is_empty() {
        return path.to_string();
    }
    match path.strip_prefix(home) {
        Some("") => "~".to_string(),
        Some(rest) if rest.starts_with('/') => format!("~{rest}"),
        _ => path.to_string(),
    }
}

/// One account's `pool` cell text in at most `width` cells
/// ([`super::view::pool_cell`]), the label masked like every other name
/// under `email_anonymous` (a key may be named after a person's email).
/// `None` when the daemon reported no pool for the account.
pub(super) fn pool_text(
    view: &DashboardView,
    account: &AccountSnapshot,
    ctx: &FrameCtx,
    width: usize,
) -> Option<String> {
    let label = view.pool_labels.get(&account.id.0)?;
    Some(super::view::pool_cell(
        &masked_text(label, ctx.mask),
        account.lend_until,
        ctx.tz_offset,
        width,
    ))
}

/// Token line for the detail pane: countdown + absolute local expiry,
/// when the token was last refreshed, and when the background refresher
/// will act — "expires 6h52m (08:21) · refreshed 3m ago (01:26) · refresh
/// due in 52m". Already-due and expired states keep their warning colors.
fn token_detail_spans(
    account: &AccountSnapshot,
    refresh_ahead: Duration,
    now: SystemTime,
    tz_offset: i64,
) -> Vec<Span<'static>> {
    let Some(expires_ms) = account.token_expires_at_ms else {
        return vec![Span::styled("— (apikey)", dim())];
    };
    let expires_at = UNIX_EPOCH + Duration::from_millis(expires_ms);
    let mut spans = match expires_at.duration_since(now) {
        Ok(left) => {
            let absolute = format::absolute_label(expires_at, now, tz_offset);
            let head = format!("expires {} ({absolute})", select::compact_duration(left));
            if left > refresh_ahead {
                vec![Span::raw(head)]
            } else {
                vec![Span::styled(
                    format!("{head} · refresh due"),
                    Style::new().fg(THEME.warn),
                )]
            }
        }
        Err(_) => vec![Span::styled(
            "expired — refresh overdue".to_string(),
            Style::new().fg(THEME.crit),
        )],
    };
    let refreshed = match account.last_refresh_ms {
        Some(ms) => {
            let at = UNIX_EPOCH + Duration::from_millis(ms);
            let ago = now.duration_since(at).unwrap_or_default();
            format!(
                " · refreshed {} ago ({})",
                select::compact_duration(ago),
                format::absolute_label(at, now, tz_offset),
            )
        }
        None => " · refreshed never".to_string(),
    };
    spans.push(Span::styled(refreshed, dim()));
    if let Ok(left) = expires_at.duration_since(now) {
        if left > refresh_ahead {
            spans.push(Span::raw(format!(
                " · refresh due in {}",
                select::compact_duration(left - refresh_ahead)
            )));
        }
    }
    spans
}

/// A text modal (input, account) as drawn: it holds the whole `screen`,
/// with its scrollbar track and its `esc close` button on top.
pub(crate) fn push_modal(hits: &mut Hits, screen: Rect, layout: &twolab_tui::modal::ModalLayout) {
    hits.push(screen, ClickTarget::Surface(Surface::Modal));
    if let Some(track) = layout.track {
        hits.push(track, ClickTarget::ModalScrollbar);
    }
    if let Some(close) = layout.close {
        hits.push(close, ClickTarget::ModalClose);
    }
}

/// One frame's click targets, topmost last; see [`ClickTarget`].
pub(crate) type Hits = twolab_tui::hit::HitMap<ClickTarget>;

/// Per-frame raw-viewer chrome (UI-8): what the runtime needs to clamp scroll
/// offsets and to drag the body's scrollbar. Its tabs, action buttons and
/// scrollbar track are click targets in the frame's [`Hits`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RawModalChrome {
    /// The viewer's popup, border included.
    pub area: Rect,
    /// Largest valid scroll (in wrapped rows) for the ACTIVE tab.
    pub max_scroll: usize,
    /// Rows a PgUp/PgDn moves: the view's height less one.
    pub page: usize,
    /// The body's scrollbar when its lines overflow: a press on the track
    /// jumps, a drag on the thumb scrolls.
    pub bar: Option<TableScroll>,
}

/// The raw viewer's top-right action buttons (UI-8):
/// `copy | copy as curl | copy all | save | save all`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RawButton {
    Copy,
    CopyCurl,
    CopyAll,
    Save,
    SaveAll,
}

impl RawButton {
    pub(crate) fn label(self) -> &'static str {
        match self {
            RawButton::Copy => "copy",
            RawButton::CopyCurl => "copy as curl",
            RawButton::CopyAll => "copy all",
            RawButton::Save => "save",
            RawButton::SaveAll => "save all",
        }
    }
}

/// Per-frame column widths for the activity rows (Z 2026-07-15 "최대 넓이"):
/// each column is padded to the WIDEST value visible this frame, so every row
/// lines up, and the input excerpt takes whatever is left of the terminal.
/// e2e observed output throughput for one finished request: `output /
/// total_duration` — the always-available metric (perf telemetry v1). `None`
/// when there is no output or no measurable duration (never fabricate a
/// rate). NOT a model decode-speed claim; the expanded detail carries the
/// estimated post-delta figure when the stream recorded one.
pub(super) fn e2e_tps(tokens: Option<&TokenCounts>, duration: Duration) -> Option<f64> {
    let output = tokens.map(|t| t.output).unwrap_or(0);
    let secs = duration.as_secs_f64();
    if output == 0 || secs <= 0.0 {
        return None;
    }
    Some(output as f64 / secs)
}

/// What a finished request cost at API prices, with the models it asked in
/// turn (#278). The daemon's own quote knows the configured prices; only a
/// record from before quotes is priced here, at the built-in rates. `None`:
/// nothing was measured or charged, a refused request for example.
pub(super) fn request_cost(
    tokens: Option<&TokenCounts>,
    sub_usage: &[crate::tui::SubUsage],
    group: Option<&str>,
    model: Option<&str>,
    class: crate::pricing::PriceClass,
    price: Option<crate::pricing::RequestPrice>,
) -> Option<kit::Cost> {
    let none = std::collections::HashMap::new();
    let quote = price
        .or_else(|| {
            let group = group?;
            Some(crate::pricing::request_price(
                group, model, class, tokens, sub_usage, &none,
            ))
        })
        .unwrap_or_default();
    (tokens.is_some() || quote.priced || quote.usd > 0.0).then(|| quote.into())
}

/// Style for a message-kind tag (TUI UI-3 U1): plain user turns read as the
/// default text, security-monitor turns shout, the mechanical control turns
/// (compact/title/suggest/count/…) stay dim so user rows dominate the eye.
pub(super) fn kind_style(kind: &str) -> Style {
    match kind {
        "user" => THEME.text().add_modifier(Modifier::BOLD),
        "security" => Style::new().fg(THEME.warn),
        "compact" | "summary" | "recap" => Style::new().fg(palette::KIND_CONTROL),
        "subagent" | "sdk" => Style::new()
            .fg(palette::KIND_SUBAGENT)
            .add_modifier(Modifier::DIM),
        _ => dim(),
    }
}

/// Color a backend-group label: codex = cyan, claude = magenta, grok =
/// yellow, openrouter = green, gemini = light blue, unknown = gray. Shared by
/// the account table (req5), the activity log (req7) and its in-flight
/// spinners so the group reads the same everywhere.
pub(super) fn group_color(group: Option<&str>) -> Style {
    match group {
        Some("codex") => Style::new().fg(palette::CODEX),
        Some("claude") => Style::new().fg(palette::CLAUDE),
        Some("grok") => Style::new().fg(palette::GROK),
        Some("openrouter") => Style::new().fg(palette::OPENROUTER),
        Some("gemini") => Style::new().fg(palette::GEMINI),
        _ => dim(),
    }
}

/// Abbreviate a model id for the activity badge by dropping the redundant
/// `claude-` prefix on Claude models (`claude-opus-4-8` → `opus-4-8`). Codex
/// and unknown models pass through unchanged (issue #2, 2b).
pub(super) fn abbrev_model<'a>(group: Option<&str>, model: &'a str) -> &'a str {
    if group == Some("claude") {
        model.strip_prefix("claude-").unwrap_or(model)
    } else {
        model
    }
}

/// Animated model names and the `max` effort badge are twolab-tui's
/// [`GradientText`](twolab_tui::gradient_text::GradientText): the same
/// herdr-derived constants (FREQ 0.30, DRIFT 0.35 per 120 ms tick, luma
/// 0.45–1.00) moved into the crate, split by grapheme instead of `char` (a
/// ZWJ emoji in a model id no longer gets one colour per scalar). llmux's
/// render tick counter becomes the crate's time input here.
fn gradient_t(frame: usize) -> Duration {
    // Bounded like the old f32 phase so a long-lived TUI never overflows.
    twolab_tui::gradient_text::TICK * ((frame % 1_000_000) as u32)
}

/// The colour of grapheme `char_idx` of a solid gradient on `base` at render
/// tick `frame` (what [`model_name_spans`] draws), for tests.
#[cfg(test)]
fn gradient_solid(base: (u8, u8, u8), frame: usize, char_idx: usize, speed: f32) -> Color {
    use twolab_tui::gradient_text as gt;
    gt::solid(
        base,
        gt::phase(char_idx, gradient_t(frame), speed),
        gt::LUMA,
    )
}

/// The rainbow colour of grapheme `char_idx` at render tick `frame`, for tests.
#[cfg(test)]
fn gradient_rainbow(frame: usize, char_idx: usize, speed: f32) -> Color {
    use twolab_tui::gradient_text as gt;
    gt::rainbow(gt::phase(char_idx, gradient_t(frame), speed), gt::LUMA)
}

/// Render-ready gradient tuning (UI-8), resolved ONCE per document from
/// config `tui_gradient` at view-build time: hex colors parsed (unparseable →
/// built-in base), speed sanitized (non-finite/non-positive → 1.0). `Copy` —
/// handed by value into the span builders every frame, so `ui.rs` never
/// re-validates strings on the render path.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GradientCfg {
    pub speed: f32,
    pub claude: (u8, u8, u8),
    pub codex: (u8, u8, u8),
    /// `Some(base)` replaces the max-effort rainbow with a solid gradient on
    /// that color; `None` keeps the rainbow.
    pub max_effort: Option<(u8, u8, u8)>,
}

impl GradientCfg {
    pub fn from_config(cfg: &crate::config::TuiGradient) -> Self {
        let speed = if cfg.speed.is_finite() && cfg.speed > 0.0 {
            cfg.speed
        } else {
            1.0
        };
        Self {
            speed,
            claude: parse_hex_color(&cfg.claude).unwrap_or(palette::CLAUDE_GRADIENT_BASE),
            codex: parse_hex_color(&cfg.codex).unwrap_or(palette::CODEX_GRADIENT_BASE),
            max_effort: cfg.max_effort.as_deref().and_then(parse_hex_color),
        }
    }
}

impl Default for GradientCfg {
    fn default() -> Self {
        Self::from_config(&crate::config::TuiGradient::default())
    }
}

/// Parse `#rrggbb` (case-insensitive, `#` required) into an RGB triple.
/// Anything else — short forms, missing `#`, bad hex — is `None`, and the
/// caller falls back to the built-in base rather than guessing.
fn parse_hex_color(s: &str) -> Option<(u8, u8, u8)> {
    let hex = s.trim().strip_prefix('#')?;
    if hex.len() != 6 || !hex.is_ascii() {
        return None;
    }
    let byte = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).ok();
    Some((byte(0)?, byte(2)?, byte(4)?))
}

/// The solid-gradient base color for a model whose abbreviated slug marks it a
/// HEADLINE model (`fable-5*` / `gpt-5.6-sol*`), or `None` for ordinary models
/// (which keep their flat group color). Detection runs on the [`abbrev_model`]
/// slug so it matches whether the caller renders the raw id (models strip) or
/// the already-abbreviated badge slug (activity badge). The base comes from
/// the resolved config ([`GradientCfg`]), defaulting to the built-in anchors.
fn model_gradient_base(group: Option<&str>, model: &str, g: GradientCfg) -> Option<(u8, u8, u8)> {
    let slug = abbrev_model(group, model);
    if slug.starts_with("fable-5") || slug.starts_with("gpt-5.6-sol") {
        Some(match group {
            Some("codex") => g.codex,
            _ => g.claude,
        })
    } else {
        None
    }
}

/// Render `text` as a headline-model name (TUI UI-6 item 7): an animated
/// per-char group-family gradient when `effects_on` and the slug is a headline
/// model, a static bold group color when effects are off, and a plain
/// group-colored single span for ordinary models. The concatenated span text
/// is always exactly `text` (the per-char split is style-only).
pub(super) fn model_name_spans(
    group: Option<&str>,
    text: &str,
    frame: usize,
    effects_on: bool,
    g: GradientCfg,
) -> Vec<Span<'static>> {
    match model_gradient_base(group, text, g) {
        Some(base) if effects_on => twolab_tui::gradient_text::GradientText::solid(text, base)
            .speed(g.speed)
            .at(gradient_t(frame))
            .spans(),
        Some(_) => vec![Span::styled(
            text.to_string(),
            group_color(group).add_modifier(Modifier::BOLD),
        )],
        None => vec![Span::styled(text.to_string(), group_color(group))],
    }
}

/// Render the effort token with its per-level styling (TUI UI-6 item 6):
/// `xhigh` → a static [`palette::EFFORT_XHIGH`] (light red) bold (distinct, animation-free);
/// `max` → the rainbow marquee when `effects_on`, else a static
/// [`palette::EFFORT_MAX`] (light magenta) bold; every other effort inherits the group color.
/// The concatenated span text is always exactly `effort`.
pub(super) fn effort_spans(
    group: Option<&str>,
    effort: &str,
    frame: usize,
    effects_on: bool,
    g: GradientCfg,
) -> Vec<Span<'static>> {
    match effort {
        "xhigh" => vec![Span::styled(
            effort.to_string(),
            Style::new()
                .fg(palette::EFFORT_XHIGH)
                .add_modifier(Modifier::BOLD),
        )],
        // Config `tui_gradient.max_effort` swaps the rainbow for a solid
        // gradient on the chosen color (UI-8); default keeps the rainbow.
        "max" if effects_on => {
            use twolab_tui::gradient_text::GradientText;
            let text = match g.max_effort {
                Some(base) => GradientText::solid(effort, base),
                None => GradientText::rainbow(effort),
            };
            text.speed(g.speed).at(gradient_t(frame)).spans()
        }
        "max" => vec![Span::styled(
            effort.to_string(),
            Style::new()
                .fg(palette::EFFORT_MAX)
                .add_modifier(Modifier::BOLD),
        )],
        _ => vec![Span::styled(effort.to_string(), group_color(group))],
    }
}

/// Total tokens processed for one model row: fresh input + output + cache
/// reads + cache writes. The cached classes must be counted for the same
/// reason as [`crate::tui::TokenCounts::total`] — `tokens_in` is the FRESH
/// prompt only, so cache-heavy traffic (Claude Code) would otherwise show a
/// tiny `tok` while the `$` column ([`model_cost`]) still prices all four
/// classes. `None` cache counters (upstream never reported them) count 0.
pub(super) fn model_total(m: &ModelUsageDoc) -> u64 {
    m.tokens_in
        .saturating_add(m.tokens_out)
        .saturating_add(m.cache_read.unwrap_or(0))
        .saturating_add(m.cache_creation.unwrap_or(0))
}

/// A model row's cost at API prices. The daemon computes it with the configured
/// prices and says whether all of it has one. A document from a daemon older
/// than that carries no `priced`, and one older still no cost at all: its row
/// is priced here from its tokens at the built-in rates, each price class at
/// its own (#278), so a row of unbilled refusals stays `$0`.
pub(super) fn model_cost(m: &ModelUsageDoc) -> kit::Cost {
    let mut cost = kit::Cost::default();
    if m.priced.is_some() || m.cost_usd > 0.0 {
        cost.add(m.cost_usd, m.priced.unwrap_or(true), m.group_rate);
    } else if model_total(m) > 0 || m.web_search_requests.unwrap_or(0) > 0 {
        let usd = crate::pricing::aggregate_cost(
            &m.group,
            &m.model,
            &m.token_counts(),
            &crate::pricing::ClassSplit::from_shares(&m.price_classes),
            &std::collections::HashMap::new(),
        );
        cost.add(usd.unwrap_or(0.0), usd.is_some(), false);
    }
    cost
}

/// A footer keybar fitted to `width` cells by twolab-tui's
/// [`KeyHints`](twolab_tui::key_hints::KeyHints): when the row is too narrow,
/// whole hints drop — lowest priority first, the rightmost of equals first —
/// and `… +N more` says how many, instead of the terminal clipping the bar
/// mid-word. `quit` stays longest, then `back` / `cancel`.
fn keybar(
    title: Option<&str>,
    hints: &[(&'static str, &'static str)],
    width: u16,
) -> Line<'static> {
    let lead = match title {
        Some(t) => format!(" {t} — "),
        None => " ".to_string(),
    };
    keybar_after(vec![Span::raw(lead)], hints, width)
}

/// One footer hint as twolab-tui draws it — shared by every key bar and the
/// `?` help, so a key reads the same in both. `quit` stays longest, then
/// `back` / `cancel`, then the prompt's own action; `R disabled (attached)`
/// is drawn dim: the key exists but does nothing here.
fn key_hint(keys: &'static str, label: &'static str) -> twolab_tui::key_hints::KeyHint<'static> {
    let priority = match label {
        "quit" => 9,
        "back" | "cancel" | "close" => 8,
        // The prompt's own action outlasts navigation.
        _ if keys == "Enter" || keys == "y" || keys.ends_with("/y") => 7,
        _ => 5,
    };
    twolab_tui::key_hints::KeyHint::new(keys, label)
        .priority(priority)
        .disabled(label.starts_with("disabled"))
}

/// A key bar after `lead` (a title, or a prompt with what has been typed):
/// the hints fill what `lead` leaves of `width`, dropping whole hints and
/// counting them (`… +N more`) instead of letting the terminal cut the bar.
fn keybar_after(
    lead: Vec<Span<'static>>,
    hints: &[(&'static str, &'static str)],
    width: u16,
) -> Line<'static> {
    use twolab_tui::key_hints::KeyHints;
    let room = width.saturating_sub(cells::spans_width(&lead) as u16);
    let bar = KeyHints::new(hints.iter().map(|&(k, l)| key_hint(k, l)))
        .no_more()
        .theme(THEME)
        .line(room);
    let mut spans = lead;
    spans.extend(bar.spans);
    Line::from(spans)
}

/// A text field as one line `width` cells wide (twolab-tui composer): `❯`,
/// the window of the value around the caret (a reversed cell), `‹` / `›`
/// when the value runs past either side, `placeholder` dim while empty. A
/// masked field draws `∙` glyphs only. The field's window is moved on a
/// copy; the runtime moves its own the same way ([`MainChrome::field_width`]).
pub(super) fn field_line(
    field: &twolab_tui::composer::ComposerState,
    placeholder: &str,
    width: u16,
) -> Line<'static> {
    let mut state = field.clone();
    twolab_tui::composer::Composer::new()
        .placeholder(placeholder)
        .theme(THEME)
        .line(&mut state, width)
}

/// A loading label (sessions, the keys title, the raw viewer) on twolab-tui's
/// shimmer, `age` after it appeared: still for 600 ms — a load that ends
/// sooner never sweeps — then a band passes across it every 4 s. On the
/// dashboard's ANSI theme the band is weight only (dim at rest, bold at the
/// crest) over `style`'s colour, so the `NO_COLOR` decolor pass keeps it.
/// Plain bold under reduced motion. The text is `label`, unchanged.
pub(super) fn loading_label(
    label: &str,
    style: Style,
    age: Duration,
    motion: twolab_tui::Motion,
) -> Vec<Span<'static>> {
    twolab_tui::shimmer::Shimmer::new(label)
        .style(style)
        .spans_at(age, &THEME.with_motion(motion))
}

/// The spinner frame beside a loading label: `frame`, or the first glyph held
/// under reduced motion.
pub(super) fn loading_spin(frame: usize, motion: twolab_tui::Motion) -> usize {
    match motion {
        twolab_tui::Motion::Reduced => 0,
        twolab_tui::Motion::Full => frame,
    }
}

/// A two-option confirm gate as the card above the footer draws it
/// The question names its subject — the account,
/// or the setting old → new — for as long as the gate is open, not only for
/// the status line's five seconds; `y` confirms, every other key
/// leaves things as they are. No digit answers: digits open screens.
struct GateCard {
    title: &'static str,
    question: String,
    options: [&'static str; 2],
    color: Color,
}

/// The gate `chrome.mode` has open, if any.
fn gate_card(view: &DashboardView, ctx: &FrameCtx, chrome: &Chrome) -> Option<GateCard> {
    let name = |a: &AccountSnapshot| masked_name(&a.id.0, ctx.mask);
    match chrome.mode {
        Mode::ConfirmRemove { idx } => {
            let account = account_at(view, ctx, idx)?;
            Some(GateCard {
                title: "Remove an account",
                question: format!(
                    "Remove {}?\nIt stops serving and its login is deleted from the config file. \
                     Signing in again brings it back.",
                    name(account)
                ),
                options: ["Remove it", "Leave it"],
                color: THEME.crit,
            })
        }
        Mode::ConfirmReset { idx } => {
            let account = account_at(view, ctx, idx)?;
            let who = name(account);
            if let Some(held) = super::held_redemption(&chrome.reset_held, view, &account.id.0) {
                return Some(GateCard {
                    title: "Use a reset credit",
                    question: format!(
                        "It is not known whether the last try for {who} spent a credit.\nAsking \
                         again sends the same request ({}), which cannot spend a second one.",
                        held.request_id
                    ),
                    options: ["Ask again", "Not now"],
                    color: THEME.warn,
                });
            }
            let control = view.usage_control(&account.id.0);
            let owned = control.and_then(|c| c.available_resets);
            let applicable = control.and_then(|c| c.applicable_resets);
            let warning = crate::proxy::usage_controls::applicability_warning(owned, applicable)
                .map(|w| format!("\nCareful: {w}."))
                .unwrap_or_default();
            Some(GateCard {
                title: "Use a reset credit",
                question: format!(
                    "Reset the quota of {who} now?\nThis spends one credit and cannot be undone. \
                     It has {}.{warning}",
                    credits_text(owned, applicable)
                ),
                options: ["Use one credit", "Keep it"],
                color: THEME.warn,
            })
        }
        _ => None,
    }
}

/// `3 credits, 1 of them usable now`; a count that was not read is not 0.
fn credits_text(owned: Option<u64>, usable: Option<u64>) -> String {
    let Some(owned) = owned else {
        return "a number of credits that has not been read".into();
    };
    let credits = if owned == 1 {
        "1 credit".to_string()
    } else {
        format!("{owned} credits")
    };
    match usable {
        Some(usable) if usable == owned => format!("{credits}, usable now"),
        Some(usable) => format!("{credits}, {usable} usable now"),
        None => credits,
    }
}

/// Widest a gate card gets (cells, borders included).
const GATE_MAX_WIDTH: u16 = 100;

/// Draw the open confirm gate as a card standing on the footer: up to
/// [`GATE_MAX_WIDTH`] wide,
/// as tall as its question needs, over whatever surface summoned it (the
/// accounts table, MAIN, the config editor) — the layout underneath does not
/// move while the gate is open.
fn draw_gate(
    frame: &mut Frame,
    view: &DashboardView,
    ctx: &FrameCtx,
    chrome: &Chrome,
    hits: &mut Hits,
) {
    let Some(gate) = gate_card(view, ctx, chrome) else {
        return;
    };
    let width = usize::from(card_width(frame.area()).saturating_sub(4));
    let question: Vec<String> = gate
        .question
        .split('\n')
        .flat_map(|part| kit::wrapped(part, width))
        .collect();
    let rows = question.len() as u16 + 3;
    let Some(inner) = footer_card(frame, hits, rows, gate.title, gate.color) else {
        return;
    };
    // On a screen too short for all of it the answers stay.
    let answers = inner.height.saturating_sub(2);
    for (y, text) in question.into_iter().enumerate().take(answers.into()) {
        let line = Line::from(format!(" {text}"));
        kit::put(frame.buffer_mut(), kit::row(inner, y as u16), line);
    }
    let [yes, no] = gate.options;
    for (y, key, what) in [(answers, "y", yes), (answers + 1, "n", no)] {
        let line = Line::from(format!("  {key}  {what}"));
        kit::put(frame.buffer_mut(), kit::row(inner, y), line);
    }
    kit::select(frame.buffer_mut(), kit::row(inner, answers + 1));
}

/// Width of a card standing on the footer: a card, not a sheet — on a wide
/// terminal the surface beside it stays in view.
fn card_width(full: Rect) -> u16 {
    full.width.min(GATE_MAX_WIDTH)
}

/// Clear and frame a card of `body` rows (plus its border) standing on the
/// two footer rows, [`card_width`] wide, titled in `color`; the header and
/// tab rows always stay uncovered. The card is a surface in `hits`, over
/// what lies beneath it (a toast, a row). Returns the rect inside the
/// border, or `None` when not even one row fits.
pub(super) fn footer_card(
    frame: &mut Frame,
    hits: &mut Hits,
    body: u16,
    title: &str,
    color: Color,
) -> Option<Rect> {
    let full = frame.area();
    let height = body.saturating_add(2).min(full.height.saturating_sub(4));
    if height < 3 {
        return None;
    }
    let area = Rect {
        x: full.x,
        y: full.bottom().saturating_sub(2 + height),
        width: card_width(full),
        height,
    };
    let style = Style::new().fg(color);
    let block = Block::bordered().border_style(style).title(Span::styled(
        format!(" {title} "),
        style.add_modifier(Modifier::BOLD),
    ));
    let inner = block.inner(area);
    frame.render_widget(Clear, area);
    frame.render_widget(block, area);
    hits.push(area, ClickTarget::Surface(Surface::Card));
    Some(inner)
}

/// Move a freshly built [`SelectList`](twolab_tui::select_list::SelectList)
/// onto item `target` the way a person would — Down from the first enabled
/// row — stopping at the first enabled row at or after it (or the last one).
/// The list cannot be told its cursor (library gap), and a list moved down
/// from the top scrolls the same way every time: the cursor's row is the
/// window's last once it scrolls, which [`config_window_start`] relies on.
fn select_at(list: &mut twolab_tui::select_list::SelectList, target: usize) {
    use twolab_tui::{Key, KeyInput};
    for _ in 0..list.items().len() {
        let Some(at) = list.selected() else { return };
        if at >= target {
            return;
        }
        list.key(KeyInput::new(Key::Down));
        if list.selected().is_some_and(|now| now <= at) {
            // Wrapped past the last enabled row: step back onto it.
            list.key(KeyInput::new(Key::Up));
            return;
        }
    }
}

/// The new-login provider picker (twolab-tui `select_list`) with its cursor
/// on `idx`: one row per provider, numbered `1.`–`5.`, with how its sign-in
/// runs beside it. Built fresh from `Mode::NewLogin { idx }` for the draw
/// and the keys alike, so the mode stays the one source of truth.
pub(crate) fn login_list(idx: usize) -> twolab_tui::select_list::SelectList {
    use twolab_tui::select_list::{RowDisplay, SelectItem, SelectList};
    let items = super::LoginKind::ALL
        .iter()
        .map(|k| SelectItem::new(k.label()).description(k.flow()))
        .collect();
    let mut list = SelectList::new(items)
        .row_display(RowDisplay::SingleLine)
        .max_rows(super::LoginKind::ALL.len())
        .footer(Line::styled(
            "You sign in on this machine; the account goes to the daemon.",
            dim(),
        ))
        .theme(THEME);
    select_at(&mut list, idx);
    list
}

/// Draw the new-login picker as a card standing on the footer (the footer
/// row lists its keys). It used to be one footer line that lost OpenRouter,
/// Gemini and its own Enter/Esc off the right edge at 80 columns.
fn draw_login_picker(frame: &mut Frame, chrome: &Chrome, hits: &mut Hits) {
    use twolab_tui::render::Renderable;
    let Mode::NewLogin { idx } = chrome.mode else {
        return;
    };
    let list = login_list(idx);
    let body = list.desired_height(card_width(frame.area()).saturating_sub(2));
    if let Some(inner) = footer_card(frame, hits, body, "Sign in to", THEME.accent) {
        frame.render_widget(&list, inner);
    }
}

/// Rows the pool picker shows before it scrolls.
pub(crate) const POOL_PICKER_ROWS: usize = 10;

/// The switcher's pool picker (`d`, `.prd/28`; twolab-tui `select_list`)
/// over `choices` ([`DashboardView::pool_choices`]) with its cursor on
/// `item`: `Global`, the live keys by name, then the named pools, the
/// account's own pool marked `(current)`. Names are operator text, masked
/// like every other name under `email_anonymous`. Rows are not numbered: only
/// Enter and `u` assign. Built fresh from `Mode::PoolPicker` for every draw,
/// so the mode stays the one source of truth.
fn pool_list(
    choices: &[super::view::PoolChoice],
    item: usize,
    mask: bool,
) -> twolab_tui::select_list::SelectList {
    use twolab_tui::select_list::{RowDisplay, SelectItem, SelectList};
    use twolab_tui::{Key, KeyInput};
    let items = choices
        .iter()
        .map(|choice| {
            let row = SelectItem::new(masked_text(&choice.label, mask))
                .description(masked_text(&choice.note, mask));
            if choice.current {
                row.current()
            } else {
                row
            }
        })
        .collect();
    let mut list = SelectList::new(items)
        .numbered(false)
        .row_display(RowDisplay::SingleLine)
        .max_rows(POOL_PICKER_ROWS)
        .footer(Line::styled(
            "For one key, no other client uses it. u ends that an hour before its week resets.",
            dim(),
        ))
        .theme(THEME);
    // The list opens on its `(current)` row; walk from the top instead, so
    // the cursor drawn is the row Enter assigns.
    list.key(KeyInput::new(Key::Home));
    select_at(&mut list, item);
    list
}

/// Draw the pool picker as a card standing on the footer, titled with the
/// account it moves (pinned when it opened, like the context menu); the
/// footer row lists its keys.
fn draw_pool_picker(
    frame: &mut Frame,
    view: &DashboardView,
    ctx: &FrameCtx,
    chrome: &Chrome,
    hits: &mut Hits,
) {
    use twolab_tui::render::Renderable;
    let Mode::PoolPicker { idx, item } = chrome.mode else {
        return;
    };
    let target = account_at(view, ctx, idx);
    let list = pool_list(&view.pool_choices(target), item, ctx.mask);
    let body = list.desired_height(card_width(frame.area()).saturating_sub(2));
    let title = format!("Who {} is for", account_title(view, ctx, target));
    if let Some(inner) = footer_card(frame, hits, body, &title, THEME.accent) {
        frame.render_widget(&list, inner);
    }
}

/// The pool picker's keys (its footer and the `?` help).
const POOL_PICKER_KEYS: [(&str, &str); 4] = [
    ("Enter", "assign"),
    ("u", "until its week resets"),
    ("↑↓", "move"),
    ("Esc", "close"),
];

/// The footer's key-bar row in copy mode (`v`): one reversed bar in the
/// accent colour, so it reads as a banner with or without colour, naming
/// what happened and the way back. Too narrow for the sentence, it says only
/// the way back rather than losing it off the right edge.
fn copy_mode_banner(width: u16) -> Line<'static> {
    const FULL: &str = " copy mode — mouse released for selecting; press v/Esc to return";
    const SHORT: &str = " copy mode — v/Esc to return";
    let text = if cells::width(FULL) <= usize::from(width) {
        FULL
    } else {
        SHORT
    };
    Line::from(Span::styled(
        cells::pad(text, usize::from(width), cells::Align::Left),
        Style::new()
            .fg(THEME.accent)
            .add_modifier(Modifier::BOLD | Modifier::REVERSED),
    ))
}

/// A message led by its outcome as a glyph and a word — `✓ ok   switched to
/// …`, `! warn reset cancelled …`, `✗ fail refresh failed: …` (twolab-tui
/// `Flash`, with the toast kind's glyph in front) — so ok, warn and fail
/// read apart without colour; under `NO_COLOR` a failure is bold too.
fn outcome_spans(outcome: twolab_tui::banner::Outcome, text: &str) -> Vec<Span<'static>> {
    use twolab_tui::banner::Flash;
    use twolab_tui::toast::ToastKind;
    let kind = ToastKind::from(outcome);
    let mut spans = vec![
        Span::styled(
            kind.glyph(),
            kind.style(&THEME).add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
    ];
    if let Some(line) = Flash::new(outcome, text).theme(THEME).line() {
        spans.extend(line.spans);
    }
    spans
}

/// The footer's status row: the live message with its outcome, cut with `…`
/// at the width (it used to run off the right edge). Status messages quote
/// account names ("switched to a@x.com") — any embedded email is masked
/// under the email-anonymous setting.
fn status_row(msg: Option<&StatusMsg>, mask: bool, width: u16) -> Line<'static> {
    let Some(msg) = msg.filter(|m| !m.text.is_empty()) else {
        return Line::default();
    };
    let mut spans = vec![Span::raw(" ")];
    spans.extend(outcome_spans(msg.outcome, &masked_text(&msg.text, mask)));
    cells::truncate_line(Line::from(spans), usize::from(width))
}

/// Status messages with several facts — a multi-account refresh with
/// failures — as twolab-tui toast cards stacked in the top-right corner of
/// `area` (under the tab row, above the footer, and under any modal, gate
/// or picker): the outcome's word in the border, its glyph and the summary, then one line per fact and `+N more`
/// past four. Each stays for its kind's time (8 s for a failure) on the
/// dashboard's clock; a newer card replaces an older one. Up to two
/// thirds of the width, so long errors are not cut early on a wide terminal;
/// at 64 columns or fewer a card becomes a one-row banner. Account names
/// are masked like the status row. Returns each drawn toast's rect as its
/// click target ([`ClickTarget::Toast`]), first drawn first.
fn draw_toasts(
    frame: &mut Frame,
    area: Rect,
    chrome: &Chrome,
    mask: bool,
) -> Vec<(Rect, ClickTarget)> {
    use twolab_tui::toast::{Anchor, Toast, ToastStack, DEFAULT_MAX_WIDTH};
    let cap = (area.width.saturating_mul(2) / 3).max(DEFAULT_MAX_WIDTH);
    let (ids, shown): (Vec<_>, Vec<Toast>) = chrome
        .toasts
        .entries(chrome.clock)
        .map(|(id, t, _)| {
            let toast = Toast::new(t.kind_of(), masked_text(t.title(), mask))
                .lines(t.body_lines().iter().map(|l| masked_text(l, mask)))
                .ttl(t.ttl_of())
                .max_width(cap);
            (id, toast)
        })
        .unzip();
    if shown.is_empty() {
        return Vec::new();
    }
    let layout = ToastStack::new(&shown)
        .anchor(Anchor::TopRight)
        .queued(chrome.toasts.waiting())
        .dropped(chrome.toasts.dropped())
        .theme(THEME)
        .render(area, frame.buffer_mut());
    // The layout's index is into `shown`, which runs in the queue's order.
    layout
        .toasts
        .into_iter()
        .filter_map(|(i, rect)| Some((rect, ClickTarget::Toast(*ids.get(i)?))))
        .collect()
}

/// Views and frames for the tests of every screen.
#[cfg(test)]
pub(crate) mod tests_support {
    use super::*;
    use crate::scheduler::PoolSnapshot;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    use std::collections::{BTreeMap, HashMap};

    /// A daemon with nothing in it.
    pub(crate) fn view() -> DashboardView {
        view_with(Vec::new())
    }

    pub(crate) fn view_with(model_usage: Vec<ModelUsageDoc>) -> DashboardView {
        DashboardView {
            version: "llmux 0.0 (test)".into(),
            grok: Default::default(),
            calendar_day: None,
            daily_perf: Vec::new(),
            // Routing on, as in a default config: one lane per provider.
            config_facts: crate::dashboard::ConfigFactsDoc {
                routing_enabled: true,
                routing_default_group: "claude".into(),
                ..Default::default()
            },
            usage_stats: Vec::new(),
            usage_controls: Default::default(),
            plans: Default::default(),
            pool_labels: Default::default(),
            named_pools: Vec::new(),
            auth_history: Default::default(),
            health: Default::default(),
            history_loading: false,
            session_labels: Default::default(),
            pid: 1,
            uptime: Duration::from_secs(1),
            port: 3456,
            upstream: None,
            config_path: None,
            select_params: select::SelectParams {
                seven_day_max: 0.99,
                fable_weekly_max: 0.98,
                mode: crate::config::SchedulerMode::Default,
                usage_max_age: Duration::from_secs(600),
                save_until: None,
            },
            refresh_ahead: Duration::from_secs(25_200),
            snapshot: PoolSnapshot {
                accounts: Vec::new(),
                current: BTreeMap::new(),
                fable_current: BTreeMap::new(),
                manual_pin: Default::default(),
                pool_modes: Default::default(),
            },
            poll_health: HashMap::new(),
            session_totals: HashMap::new(),
            global_totals: super::super::activity::Totals::default(),
            rpm_5m: 0.0,
            in_flight: Vec::new(),
            completed: Vec::new(),
            model_usage,
            client_keys: Vec::new(),
            windowed: Vec::new(),
            codex: crate::dashboard::CodexSettingsDoc::default(),
            email_anonymous: false,
            tui_effects: true,
            tui_theme: None,
            gradient: GradientCfg::default(),
            show_fable_weekly: true,
            domain_abbrev: crate::config::default_domain_abbrev(),
            quota_display: crate::config::QuotaDisplay::default(),
            data_quality: crate::dashboard::DataQualityDoc::default(),
            events: Vec::new(),
        }
    }

    pub(crate) fn chrome(screen: Screen) -> Chrome {
        Chrome {
            frame: 0,
            mode: Mode::Normal,
            screen,
            status_line: None,
            toasts: Default::default(),
            clock: Duration::ZERO,
            attach_wait: Duration::ZERO,
            motion: Default::default(),
            keys: Default::default(),
            account_sort: Default::default(),
            order_at: SystemTime::now(),
            reset_held: Vec::new(),
            attach: None,
            field: Default::default(),
            quota_display_override: None,
            reset_absolute: false,
            menu_anchor: None,
            copy_mode: false,
            raw_modal: None,
            account_modal: None,
            ambiguous_wide: false,
            color_level: Default::default(),
        }
    }

    /// The screens' state after the first look at `view`.
    pub(crate) fn screens_of(view: &DashboardView) -> Screens {
        let mut screens = Screens::default();
        let new = screens.feed.live(&view.completed, &view.session_labels);
        screens.requests.arrived(&screens.feed, &new);
        screens
    }

    pub(crate) fn draw_on(
        view: &DashboardView,
        chrome: &Chrome,
        screens: &Screens,
        w: u16,
        h: u16,
    ) -> (ratatui::buffer::Buffer, MainChrome) {
        let mut terminal = Terminal::new(TestBackend::new(w, h)).expect("terminal");
        let mut hits = None;
        terminal
            .draw(|f| draw(f, Some(view), chrome, screens, &mut hits))
            .expect("draw");
        (
            terminal.backend().buffer().clone(),
            hits.expect("a drawn frame"),
        )
    }

    /// The context a frame of `view` is drawn in.
    pub(crate) fn frame_ctx(view: &DashboardView, chrome: &Chrome) -> FrameCtx {
        let now = SystemTime::now();
        FrameCtx {
            now,
            tz_offset: 0,
            order: view.display_order(chrome.account_sort, now),
            gates: triage::account_gates(view, now),
            frame: 0,
            mask: view.email_anonymous,
            quota_display: view.quota_display,
            reset_absolute: false,
        }
    }

    pub(crate) fn rows_of(buffer: &ratatui::buffer::Buffer) -> Vec<String> {
        let area = buffer.area;
        (area.top()..area.bottom())
            .map(|y| {
                (area.left()..area.right())
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect()
    }

    pub(crate) fn render_rows(
        view: &DashboardView,
        chrome: &Chrome,
        w: u16,
        h: u16,
    ) -> Vec<String> {
        rows_of(&draw_on(view, chrome, &screens_of(view), w, h).0)
    }

    pub(crate) fn render(view: &DashboardView, chrome: &Chrome, w: u16, h: u16) -> String {
        render_rows(view, chrome, w, h).join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::tests_support::*;
    use super::*;
    use crate::logging::LogLine;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn render_buffer(
        view: &DashboardView,
        chrome: &Chrome,
        w: u16,
        h: u16,
    ) -> ratatui::buffer::Buffer {
        draw_on(view, chrome, &screens_of(view), w, h).0
    }

    fn render_with_hits(
        view: &DashboardView,
        chrome: &Chrome,
        w: u16,
        h: u16,
    ) -> (Vec<String>, MainChrome) {
        let (buffer, main) = draw_on(view, chrome, &screens_of(view), w, h);
        (rows_of(&buffer), main)
    }

    /// The effort and model badge as every list draws it.
    fn badge(
        model: &str,
        effort: &str,
        frame: usize,
        on: bool,
        cfg: GradientCfg,
    ) -> Vec<Span<'static>> {
        let mut spans = model_name_spans(Some("codex"), model, frame, on, cfg);
        spans.extend(effort_spans(Some("codex"), effort, frame, on, cfg));
        spans
    }

    fn reachable<U>(hits: &Hits, pick: impl Fn(&ClickTarget) -> Option<U>) -> Vec<(Rect, U)> {
        hits.iter()
            .filter(|&(rect, target)| hits.hit(rect.x, rect.y) == Some((rect, target)))
            .filter_map(|(rect, target)| pick(target).map(|u| (rect, u)))
            .collect()
    }

    /// The raw viewer's payload tabs a click reaches: index and rect.
    fn raw_tabs(main: &MainChrome) -> Vec<(usize, Rect)> {
        reachable(&main.hits, |t| match t {
            ClickTarget::RawTab(i) => Some(*i),
            _ => None,
        })
        .into_iter()
        .map(|(rect, i)| (i, rect))
        .collect()
    }

    fn model_row(group: &str, model: &str, tokens_in: u64, tokens_out: u64) -> ModelUsageDoc {
        ModelUsageDoc {
            non_inference_requests: 0,
            missing: Default::default(),
            group: group.into(),
            model: model.into(),
            requests: 3,
            ok: 3,
            errors: 0,
            tokens_in,
            tokens_out,
            cache_read: Some(40_000),
            cache_creation: None,
            cache_creation_extended: None,
            web_search_requests: None,
            last_used_ms: 0,
            in_flight: 0,
            accounts: Vec::new(),
            efforts: Vec::new(),
            endpoints: Vec::new(),
            // Old-daemon default: tests exercise the local pricing fallback.
            cost_usd: 0.0,
            priced: None,
            group_rate: false,
            sub_cost_usd: 0.0,
            price_classes: Vec::new(),
        }
    }

    /// An event banner active for a wide window around `now`, so a test only
    /// varies the field under scrutiny. `to` is compact local time.
    #[cfg(test)]
    fn banner(id: &str, from: &str, to: &str, content: &str) -> crate::config::EventBanner {
        crate::config::EventBanner {
            id: id.into(),
            from: from.into(),
            to: to.into(),
            content: content.into(),
        }
    }

    #[test]
    fn event_banner_line_shows_only_active_events() {
        // Anchor `now` to a fixed instant so the compact (local-time) windows
        // resolve deterministically relative to it.
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_780_000_000);
        // Absolute UTC bounds via RFC3339 so the test does not depend on the
        // machine's zone.
        let before = "2020-01-01T00:00:00Z";
        let mid_from = "2020-01-01T00:00:00Z";
        let far_to = "2100-01-01T00:00:00Z";

        // No events → no banner.
        assert!(event_line(&[], now).is_none());

        // Before `from` (window entirely in the future) → hidden.
        let future = banner(
            "f",
            "2099-01-01T00:00:00Z",
            "2099-02-01T00:00:00Z",
            "future",
        );
        assert!(event_line(std::slice::from_ref(&future), now).is_none());

        // After `to` (window entirely in the past) → hidden.
        let stale = banner("s", before, "2020-02-01T00:00:00Z", "stale");
        assert!(event_line(std::slice::from_ref(&stale), now).is_none());

        // Active (`from <= now < to`) → shown, content in the line.
        let active = banner("a", mid_from, far_to, "Fable 5 Available until 7/12");
        let line = event_line(std::slice::from_ref(&active), now).expect("active shown");
        let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(
            text.contains("Fable 5 Available until 7/12"),
            "content rendered: {text}"
        );
        assert!(text.contains("until "), "deadline label present: {text}");
        assert!(text.contains("left"), "countdown present: {text}");
    }

    #[test]
    fn event_banner_line_picks_earliest_active_to() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_780_000_000);
        let from = "2020-01-01T00:00:00Z";
        // Two active events; the one with the EARLIER `to` wins.
        let later = banner("late", from, "2100-01-01T00:00:00Z", "later end");
        let sooner = banner("soon", from, "2099-01-01T00:00:00Z", "sooner end");
        let line = event_line(&[later, sooner], now).expect("one active");
        let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(text.contains("sooner end"), "earliest-to wins: {text}");
        assert!(!text.contains("later end"), "other event hidden: {text}");
    }

    fn keys_view() -> DashboardView {
        let mut view = view_with(Vec::new());
        view.client_keys = vec![crate::dashboard::KeyRowDoc {
            id: "k-aaaa".into(),
            name: "pc-b".into(),
            email: Some("b@x.com".into()),
            kind: "default".into(),
            key_prefix: "lmk-b1b2".into(),
            suspended: true,
            created_at_ms: 1,
            revoked_at_ms: None,
            retired_secret: None,
        }];
        view
    }

    /// A codex account carrying control metadata, plus a claude account that
    /// carries none — so every assertion below has a negative control in the
    /// SAME frame.
    fn usage_control_view() -> DashboardView {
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
        let mut view = view_with(Vec::new());
        view.snapshot.accounts = vec![
            account("codex:me@example.com", "codex", BackendGroup::Codex),
            account("claude:me@example.com", "oauth", BackendGroup::Claude),
        ];
        view.usage_controls.insert(
            "codex:me@example.com".into(),
            crate::proxy::usage_controls::UsageControlDoc {
                available_resets: Some(3),
                applicable_resets: Some(0),
                ..Default::default()
            },
        );
        view
    }

    /// A Claude Team seat with a Max x5 tier (`.prd/25` amendment 2026-11-16).
    fn team_seat_plan() -> crate::proxy::plans::AccountPlan {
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

    /// `usage_control_view` with a plan on every plan-capable account: the
    /// first Claude account a team seat (any further one personal Max x20),
    /// Codex personal promax.
    fn plan_view() -> DashboardView {
        let mut view = usage_control_view();
        let mut seat_given = false;
        for account in &view.snapshot.accounts {
            let plan = match account.credential_kind {
                "oauth" if !seat_given => {
                    seat_given = true;
                    team_seat_plan()
                }
                "oauth" => crate::proxy::plans::AccountPlan {
                    account_type: Some(crate::auth::plan::AccountType::Personal),
                    organization_type: Some("claude_max".into()),
                    ..crate::proxy::plans::AccountPlan::claude("default_claude_max_20x")
                },
                "codex" => crate::proxy::plans::AccountPlan::codex("promax"),
                _ => continue,
            };
            view.plans.insert(account.id.0.clone(), plan);
        }
        assert!(seat_given, "the fixture has a Claude oauth account");
        view
    }

    /// The pool cell keeps the end time and clips a long name with `…`.
    #[test]
    fn pool_cell_clips_the_name_and_keeps_the_end_time() {
        let at = SystemTime::UNIX_EPOCH + Duration::from_secs(9 * 3600);
        assert_eq!(
            super::super::view::pool_cell("global", None, 0, 22),
            "global"
        );
        assert_eq!(
            super::super::view::pool_cell("Z", Some(at), 0, 22),
            "Z · until 09:00"
        );
        assert_eq!(
            super::super::view::pool_cell("Z", Some(at), 3600, 22),
            "Z · until 10:00",
            "local time"
        );
        assert_eq!(
            super::super::view::pool_cell("alice-laptop-key", Some(at), 0, 22),
            "alice-l… · until 09:00"
        );
        assert_eq!(
            super::super::view::pool_cell("alice-laptop-key", None, 0, 10),
            "alice-lap…"
        );
        // No room for two cells of the name next to the time: the time goes.
        assert_eq!(
            super::super::view::pool_cell("alice", Some(at), 0, 15),
            "alice"
        );
    }

    /// Review P2: a plan the daemon knows only by its upstream values (a tier
    /// that names no plan) shows those values in the modal, not "unknown",
    /// and does not by itself open the table's plan columns.
    #[test]
    fn account_modal_shows_upstream_values_of_an_unlabelled_plan() {
        let mut view = usage_control_view();
        let account = view
            .snapshot
            .accounts
            .iter()
            .find(|a| a.credential_kind == "oauth")
            .expect("oauth account")
            .clone();
        view.plans.insert(
            account.id.0.clone(),
            crate::proxy::plans::AccountPlan::claude("default_raven"),
        );
        let chrome = chrome(Screen::Accounts);
        let ctx = frame_ctx(&view, &chrome);
        let text: String = account_modal_lines(&view, &ctx, &chrome, &account, 120)
            .iter()
            .map(|line| format!("{line}\n"))
            .collect();
        assert!(text.contains("plan:       tier default_raven"), "{text}");
    }

    /// The account modal names the plan, personal / team and the upstream
    /// values behind them.
    #[test]
    fn account_modal_names_the_plan_and_the_team_seat() {
        let view = plan_view();
        let seat = view
            .snapshot
            .accounts
            .iter()
            .find(|a| view.plans.get(&a.id.0) == Some(&team_seat_plan()))
            .expect("seat account")
            .clone();
        let chrome = chrome(Screen::Accounts);
        let ctx = frame_ctx(&view, &chrome);
        let text: String = account_modal_lines(&view, &ctx, &chrome, &seat, 120)
            .iter()
            .map(|line| format!("{line}\n"))
            .collect();
        assert!(
            text.contains("max5 team · org claude_team · tier default_claude_max_5x · seat premium · named \"Team\""),
            "{text}"
        );
    }

    /// The question names the account, what is spent and what it has: a bare
    /// y/N without a subject is what this forbids.
    #[test]
    fn reset_confirmation_names_the_account_and_one_reset() {
        let view = usage_control_view();
        let mut chrome = chrome(Screen::Accounts);
        let ctx = frame_ctx(&view, &chrome);
        let codex = ctx
            .order
            .iter()
            .position(|&i| view.snapshot.accounts[i].credential_kind == "codex")
            .expect("codex row");
        chrome.mode = Mode::ConfirmReset { idx: codex };
        let frame = render(&view, &chrome, 160, 30);
        for part in [
            "Reset the quota of codex:me@example.com now?",
            "spends one credit",
            "It has 3 credits, 0 usable now.",
            "Careful:",
            "Keep it",
        ] {
            assert!(frame.contains(part), "{part}:\n{frame}");
        }
        assert_eq!(
            credits_text(None, None),
            "a number of credits that has not been read"
        );
        assert_eq!(credits_text(Some(1), Some(1)), "1 credit, usable now");
    }

    /// The raw viewer's legend sits on its bottom border above the footer and
    /// drops whole hints at 80 columns (it was a ~100-cell line cut on both
    /// sides, and under the footer at 24 rows).
    #[test]
    fn raw_viewer_legend_drops_whole_hints_at_80_columns() {
        let view = usage_control_view();
        let mut chrome = chrome(Screen::Home);
        chrome.raw_modal = Some(super::super::RawModal {
            id: 1,
            generation: 1,
            title: "raw".into(),
            tab: 0,
            scroll: 0,
            view: Default::default(),
            spin: 0,
            since: Duration::ZERO,
            flash: None,
            state: super::super::RawModalState::Failed("gone".into()),
        });
        let rows = render_rows(&view, &chrome, 80, 24);
        let legend = rows
            .iter()
            .find(|r| r.contains("switch") && r.contains('└'))
            .unwrap_or_else(|| panic!("legend row:\n{}", rows.join("\n")));
        assert!(legend.contains("←→/tab switch"), "{legend}");
        assert!(legend.contains("… +"), "{legend}");
        assert!(
            legend.contains("esc close"),
            "the close key stays: {legend}"
        );
    }

    /// Every status message leads with its outcome as a glyph and a word
    /// (all of them were yellow, `refresh failed` included): ok, warn and
    /// fail read apart at 80 and 179 columns, also once `NO_COLOR` has
    /// stripped the colour — the failure is bold then — and a long message
    /// ends in `…` at the edge instead of running off it.
    #[test]
    fn status_row_says_ok_warn_or_fail_also_without_colour() {
        let view = usage_control_view();
        let mut chrome = chrome(Screen::Home);
        for (w, h) in [(80u16, 24u16), (179, 43)] {
            for (msg, lead) in [
                (StatusMsg::ok("fold on"), " ✓ ok   fold on"),
                (
                    StatusMsg::warn("reset cancelled — nothing was spent"),
                    " ! warn reset cancelled",
                ),
                (
                    StatusMsg::fail("refresh failed: upstream 502"),
                    " ✗ fail refresh failed",
                ),
            ] {
                chrome.status_line = Some(msg.clone());
                let mut buf = render_buffer(&view, &chrome, w, h);
                twolab_tui::theme::decolor(&mut buf);
                let y = h - 2;
                let row: String = (0..w).map(|x| buf[(x, y)].symbol()).collect();
                assert!(row.starts_with(lead), "{w}x{h}: {row:?}");
                // The message text starts in one column for every outcome.
                let text_col = 8;
                let bold = buf[(text_col, y)].modifier.contains(Modifier::BOLD);
                assert_eq!(
                    bold,
                    msg.outcome == twolab_tui::banner::Outcome::Fail,
                    "only a failure is bold without colour: {row:?}"
                );
            }
        }
        chrome.status_line = Some(StatusMsg::fail(format!(
            "refresh failed: error sending request for url ({})",
            "http://localhost:3456/llmux/refresh-usage".repeat(3)
        )));
        let rows = render_rows(&view, &chrome, 80, 24);
        let row = rows[22].trim_end();
        assert!(row.ends_with('…'), "{row:?}");
        assert!(cells::width(row) <= 80, "{row:?}");
    }

    /// The answer that leaves things as they are is the marked one, also
    /// when `NO_COLOR` has taken the colours: Enter does not say yes.
    #[test]
    fn gate_mark_survives_no_color() {
        let view = usage_control_view();
        let mut chrome = chrome(Screen::Accounts);
        chrome.mode = Mode::ConfirmRemove { idx: 0 };
        let mut buf = render_buffer(&view, &chrome, 80, 24);
        twolab_tui::theme::decolor(&mut buf);
        let marked = |needle: &str| {
            let y = (0..24u16)
                .find(|&y| {
                    let row: String = (0..80u16).map(|x| buf[(x, y)].symbol()).collect();
                    row.contains(needle)
                })
                .expect(needle);
            buf[(4, y)].modifier.contains(Modifier::REVERSED)
        };
        assert!(marked("n  Leave it"));
        assert!(!marked("y  Remove it"));
    }

    #[test]
    fn row_account_name_strips_group_prefix_and_abbreviates_domain() {
        let abbrev =
            std::collections::BTreeMap::from([("example.com".to_string(), "ex".to_string())]);
        assert_eq!(
            row_account_name("claude:ai3@example.com", false, &abbrev),
            "ai3@ex"
        );
        assert_eq!(
            row_account_name("codex:ai@example.com", false, &abbrev),
            "ai@ex"
        );
        // Unmapped domain: prefix still stripped, domain untouched.
        assert_eq!(
            row_account_name("claude:x@example.org", false, &abbrev),
            "x@example.org"
        );
        // No prefix / no email shape: passes through.
        assert_eq!(row_account_name("plainname", false, &abbrev), "plainname");
    }

    /// Copy mode (`v`) at 80x24 and 179x43, on MAIN and over the Logs
    /// pager: the key-bar row is the banner — reversed across the row, so it
    /// reads under `NO_COLOR` too — and the status row above keeps its
    /// message (it may be what is being selected). Too narrow for the
    /// sentence, the banner keeps the way back.
    #[test]
    fn copy_mode_banner_replaces_the_key_bar_and_keeps_the_status_row() {
        let view = view_with(Vec::new());
        for (w, h) in [(80u16, 24u16), (179, 43)] {
            for screen in [Screen::Home, Screen::Logs] {
                let mut chrome = chrome(screen);
                chrome.copy_mode = true;
                chrome.status_line = Some(StatusMsg::fail("refresh failed: retry later"));
                let mut terminal = Terminal::new(TestBackend::new(w, h)).expect("terminal");
                let mut hits = None;
                terminal
                    .draw(|f| draw(f, Some(&view), &chrome, &screens_of(&view), &mut hits))
                    .expect("draw");
                let buf = terminal.backend().buffer().clone();
                let row = |y: u16| (0..w).map(|x| buf[(x, y)].symbol()).collect::<String>();
                assert_eq!(
                    row(h - 1).trim_end(),
                    " copy mode — mouse released for selecting; press v/Esc to return",
                    "{w}x{h} {screen:?}"
                );
                assert_eq!(row(h - 2).trim_end(), " ✗ fail refresh failed: retry later");
                assert!(
                    (0..w).all(|x| buf[(x, h - 1)].modifier.contains(Modifier::REVERSED)),
                    "the whole row is the banner"
                );
            }
        }
        let mut chrome = chrome(Screen::Home);
        chrome.copy_mode = true;
        let rows = render_rows(&view, &chrome, 50, 24);
        assert_eq!(rows[23].trim_end(), " copy mode — v/Esc to return");
    }

    /// When the loading labels below began loading, on the dashboard clock.
    /// Not zero, so a label swept from the dashboard's start would read apart.
    const LOADING_SINCE: Duration = Duration::from_secs(5);

    /// The cells that spell `label` on the first row that holds it (one cell
    /// per char: the loading labels are narrow text), and that whole row.
    fn label_cells(
        buf: &ratatui::buffer::Buffer,
        label: &str,
    ) -> (Vec<ratatui::buffer::Cell>, Vec<ratatui::buffer::Cell>) {
        let want: Vec<String> = label.chars().map(String::from).collect();
        let n = want.len() as u16;
        for y in 0..buf.area.height {
            for x in 0..=buf.area.width.saturating_sub(n) {
                if (0..n).all(|i| buf[(x + i, y)].symbol() == want[i as usize]) {
                    let cells = (0..n).map(|i| buf[(x + i, y)].clone()).collect();
                    let row = (0..buf.area.width).map(|c| buf[(c, y)].clone()).collect();
                    return (cells, row);
                }
            }
        }
        panic!("{label:?} is not on screen");
    }

    /// A loading label on the twolab-tui shimmer, drawn by `at(age, motion)`
    /// `age` after its load began: dim and still at first (a load that ends
    /// within 600 ms never sweeps), a band 1.1 s in — a bold crest between
    /// dim cells, also once `NO_COLOR`'s decolor pass has run — and under
    /// reduced motion plain bold with its row (spinner included) the same
    /// at every moment. Returns the mid-sweep frame.
    fn assert_loading_label_shimmers(
        label: &str,
        at: impl Fn(Duration, twolab_tui::Motion) -> ratatui::buffer::Buffer,
    ) -> ratatui::buffer::Buffer {
        use twolab_tui::Motion;
        let (rest, _) = label_cells(&at(Duration::ZERO, Motion::Full), label);
        assert!(
            rest.iter()
                .all(|c| c.modifier.contains(Modifier::DIM) && !c.modifier.contains(Modifier::BOLD)),
            "{label} at rest: {rest:?}"
        );
        let mid = at(Duration::from_millis(1_100), Motion::Full);
        let mut decolored = mid.clone();
        twolab_tui::theme::decolor(&mut decolored);
        for buf in [&mid, &decolored] {
            let (cells, _) = label_cells(buf, label);
            let bold = cells
                .iter()
                .filter(|c| c.modifier.contains(Modifier::BOLD))
                .count();
            let dim = cells
                .iter()
                .filter(|c| c.modifier.contains(Modifier::DIM))
                .count();
            assert!(bold > 0 && dim > 0, "a band across {label}: {cells:?}");
        }
        let still: Vec<_> = [0u64, 1_100, 4_000]
            .iter()
            .map(|&ms| {
                let (cells, row) =
                    label_cells(&at(Duration::from_millis(ms), Motion::Reduced), label);
                assert!(
                    cells.iter().all(|c| c.modifier.contains(Modifier::BOLD)
                        && !c.modifier.contains(Modifier::DIM)),
                    "{label} plain bold under reduced motion: {cells:?}"
                );
                row
            })
            .collect();
        assert!(
            still.iter().all(|r| r == &still[0]),
            "{label} holds still under reduced motion"
        );
        mid
    }

    /// The raw viewer's `loading raw record…` line shimmers from when the
    /// viewer opened, in the wait colour, at 80×24 and 179×43; under reduced
    /// motion it is plain bold and its spinner holds its first glyph.
    #[test]
    fn raw_viewer_loading_line_shimmers_from_when_it_opened() {
        let view = usage_control_view();
        for (w, h) in [(80u16, 24u16), (179, 43)] {
            let at = |age: Duration, motion| {
                let mut chrome = chrome(Screen::Home);
                chrome.raw_modal = Some(super::super::RawModal {
                    id: 1,
                    generation: 1,
                    title: "raw".into(),
                    tab: 0,
                    scroll: 0,
                    view: Default::default(),
                    spin: (age.as_millis() / 80) as usize,
                    since: LOADING_SINCE,
                    flash: None,
                    state: super::super::RawModalState::Loading,
                });
                chrome.clock = LOADING_SINCE + age;
                chrome.motion = motion;
                render_buffer(&view, &chrome, w, h)
            };
            let mid = assert_loading_label_shimmers("loading raw record…", at);
            let (cells, _) = label_cells(&mid, "loading raw record…");
            assert!(
                cells.iter().all(|c| c.fg == THEME.wait),
                "{w}x{h}: the band keeps the wait colour: {cells:?}"
            );
        }
    }

    #[test]
    fn max_effort_badge_spans_cycle_when_on_and_are_static_when_off(/* UI-6 item 6 */) {
        let fg = |spans: &[Span]| spans.iter().map(|s| s.style.fg).collect::<Vec<_>>();
        let text = |spans: &[Span]| spans.iter().map(|s| s.content.as_ref()).collect::<String>();
        // A plain (non-headline) model isolates the effort token from the name
        // gradient, so a color change can only come from the `max` marquee.
        // Effects ON: `max` is one span per char and the palette slides with
        // the frame, so consecutive frames differ.
        let f0 = badge("gpt-5.5", "max", 0, true, GradientCfg::default());
        let f1 = badge("gpt-5.5", "max", 1, true, GradientCfg::default());
        assert_ne!(fg(&f0), fg(&f1), "max marquee must cycle across frames");
        assert_eq!(text(&f0), "gpt-5.5max", "only the style is split");
        // Effects OFF: static — every frame renders the same distinct color.
        let off0 = badge("gpt-5.5", "max", 0, false, GradientCfg::default());
        let off9 = badge("gpt-5.5", "max", 9, false, GradientCfg::default());
        assert_eq!(fg(&off0), fg(&off9), "effects off ⇒ static color");
        assert!(
            off0.iter().any(|s| s.style.fg == Some(Color::LightMagenta)),
            "off-state max is the distinct static LightMagenta"
        );
        // xhigh is a static distinct color regardless of the frame (a plain
        // non-headline model isolates the effort token from the name gradient).
        let xh_on = badge("gpt-5.5", "xhigh", 0, true, GradientCfg::default());
        let xh_off = badge("gpt-5.5", "xhigh", 5, true, GradientCfg::default());
        assert_eq!(fg(&xh_on), fg(&xh_off), "xhigh never animates");
        assert!(xh_on.iter().any(|s| s.style.fg == Some(Color::LightRed)));
    }

    #[test]
    fn fable5_name_spans_use_the_group_gradient_when_on(/* UI-6 item 7 */) {
        let fg = |spans: &[Span]| spans.iter().map(|s| s.style.fg).collect::<Vec<_>>();
        // A headline model splits into per-char spans, all from the claude
        // (magenta) family, and the palette slides with the frame.
        let on0 = model_name_spans(Some("claude"), "fable-5", 0, true, GradientCfg::default());
        let on1 = model_name_spans(Some("claude"), "fable-5", 8, true, GradientCfg::default());
        assert!(on0.len() > 1, "gradient splits the name per char");
        assert!(
            on0.iter().enumerate().all(|(i, s)| s.style.fg
                == Some(gradient_solid(palette::CLAUDE_GRADIENT_BASE, 0, i, 1.0))),
            "fable-5 uses the solid claude/magenta gradient (herdr 단색 mode)"
        );
        assert_ne!(fg(&on0), fg(&on1), "gradient drifts with the frame");
        // Solid mode NEVER changes hue — every span keeps the base color's
        // channel ordering (r > b > g for the magenta base), only luma moves.
        for s in on0.iter().chain(on1.iter()) {
            let Some(Color::Rgb(r, g, b)) = s.style.fg else {
                panic!("solid gradient renders truecolor, got {:?}", s.style.fg);
            };
            assert!(r >= b && b >= g, "magenta hue preserved, got ({r},{g},{b})");
        }
        // Codex headline models use the cyan family base.
        let codex = model_name_spans(
            Some("codex"),
            "gpt-5.6-sol",
            0,
            true,
            GradientCfg::default(),
        );
        assert!(codex
            .iter()
            .enumerate()
            .all(|(i, s)| s.style.fg
                == Some(gradient_solid(palette::CODEX_GRADIENT_BASE, 0, i, 1.0))));
        // Effects OFF: a single static bold group-colored span.
        let off = model_name_spans(Some("claude"), "fable-5", 0, false, GradientCfg::default());
        assert_eq!(off.len(), 1);
        assert_eq!(off[0].style.fg, Some(Color::Magenta));
        assert!(off[0].style.add_modifier.contains(Modifier::BOLD));
        // Ordinary models stay a single plain group span (no gradient) even on.
        let plain = model_name_spans(Some("claude"), "opus-4-8", 0, true, GradientCfg::default());
        assert_eq!(plain.len(), 1);
    }

    #[test]
    fn gradient_cfg_parses_hex_and_sanitizes_speed(/* UI-8 */) {
        // Well-formed config: colors parse, speed passes through.
        let cfg = GradientCfg::from_config(&crate::config::TuiGradient {
            speed: 2.5,
            claude: "#102030".into(),
            codex: "#a0B0c0".into(),
            max_effort: Some("#ffffff".into()),
        });
        assert_eq!(cfg.speed, 2.5);
        assert_eq!(cfg.claude, (0x10, 0x20, 0x30));
        assert_eq!(cfg.codex, (0xa0, 0xb0, 0xc0), "hex is case-insensitive");
        assert_eq!(cfg.max_effort, Some((255, 255, 255)));
        // Garbage falls back instead of guessing: colors to the built-in
        // anchors, speed to 1.0 — a bad config must never freeze or panic.
        for bad_speed in [0.0, -3.0, f32::NAN, f32::INFINITY] {
            let cfg = GradientCfg::from_config(&crate::config::TuiGradient {
                speed: bad_speed,
                claude: "not-a-color".into(),
                codex: "#12345".into(),
                max_effort: Some("".into()),
            });
            assert_eq!(cfg.speed, 1.0, "speed {bad_speed} sanitized");
            assert_eq!(cfg.claude, palette::CLAUDE_GRADIENT_BASE);
            assert_eq!(cfg.codex, palette::CODEX_GRADIENT_BASE);
            assert_eq!(cfg.max_effort, None);
        }
        // Defaults: speed 1.0, the built-in anchors, rainbow kept.
        let def = GradientCfg::default();
        assert_eq!(
            (def.speed, def.claude, def.codex, def.max_effort),
            (
                1.0,
                palette::CLAUDE_GRADIENT_BASE,
                palette::CODEX_GRADIENT_BASE,
                None
            )
        );
    }

    #[test]
    fn gradient_speed_scales_the_temporal_drift(/* UI-8 */) {
        // Same frame, double speed ⇒ double the temporal phase advance.
        use twolab_tui::gradient_text::phase;
        let base = phase(0, gradient_t(1), 1.0) - phase(0, gradient_t(0), 1.0);
        let fast = phase(0, gradient_t(1), 2.0) - phase(0, gradient_t(0), 2.0);
        assert!((fast - 2.0 * base).abs() < 1e-9);
        // And the configured base colors drive the solid gradient directly:
        // at any phase the scaled channels keep the base's ordering.
        let custom = GradientCfg::from_config(&crate::config::TuiGradient {
            speed: 1.0,
            claude: "#804020".into(),
            codex: "#56dcdc".into(),
            max_effort: None,
        });
        let spans = model_name_spans(Some("claude"), "fable-5", 3, true, custom);
        for s in &spans {
            let Some(Color::Rgb(r, g, b)) = s.style.fg else {
                panic!("truecolor expected");
            };
            assert!(r >= g && g >= b, "configured hue preserved ({r},{g},{b})");
        }
    }

    #[test]
    fn max_effort_override_swaps_rainbow_for_solid(/* UI-8 */) {
        let solid = GradientCfg {
            max_effort: Some((200, 100, 50)),
            ..GradientCfg::default()
        };
        let spans = effort_spans(Some("codex"), "max", 0, true, solid);
        for (i, s) in spans.iter().enumerate() {
            assert_eq!(
                s.style.fg,
                Some(gradient_solid((200, 100, 50), 0, i, 1.0)),
                "max token breathes the configured color instead of the rainbow"
            );
        }
        // Default keeps the rainbow (distinct from any solid scaling).
        let rainbow = effort_spans(Some("codex"), "max", 0, true, GradientCfg::default());
        assert_eq!(
            rainbow[0].style.fg,
            Some(gradient_rainbow(0, 0, 1.0)),
            "no override → 3-phase sine rainbow"
        );
    }

    #[test]
    fn curl_command_replays_the_exchange_shell_safely(/* UI-8 */) {
        let curl = curl_command(
            "POST",
            "http://localhost:3456/v1/messages",
            Some(&[
                ("content-type".to_string(), "application/json".to_string()),
                ("x-api-key".to_string(), "•••redacted".to_string()),
                ("content-length".to_string(), "42".to_string()),
                ("host".to_string(), "localhost:3456".to_string()),
            ]),
            r#"{"model":"m","note":"it's quoted"}"#,
        );
        assert!(curl.starts_with("curl -X 'POST' 'http://localhost:3456/v1/messages'"));
        // A method carrying shell metacharacters (valid RFC 7230 tchar tokens)
        // is quoted, not interpolated raw — no command substitution on paste.
        let evil = curl_command("`id`", "http://x/y", None, "");
        assert!(
            evil.starts_with("curl -X '`id`' 'http://x/y'"),
            "method shell-quoted: {evil}"
        );
        assert!(curl.contains("-H 'content-type: application/json'"));
        assert!(
            curl.contains("-H 'x-api-key: •••redacted'"),
            "redacted value kept verbatim for the user to substitute"
        );
        assert!(
            !curl.contains("-H 'content-length") && !curl.contains("-H 'host"),
            "curl-managed headers dropped so the command replays cleanly: {curl}"
        );
        assert!(
            curl.contains(concat!(
                r#"--data-raw '{"model":"m","note":"it'"#,
                r#"\''s quoted"}'"#
            )),
            "single quotes shell-escaped: {curl}"
        );
    }

    /// A raw viewer over a Ready record for the frame tests: a JSON request
    /// whose `content` string is `len` bytes long, and a short response.
    fn raw_modal_over(len: usize) -> super::super::RawModal {
        let body = format!(
            r#"{{"model":"claude-opus-4-8","messages":[{{"role":"user","content":"{}"}}],"stream":true}}"#,
            "ab".repeat(len / 2)
        );
        let record = crate::proxy::raw_io::RawIoRecord::new(
            7,
            0,
            Some("claude".into()),
            None,
            None,
            Some(200),
            body.as_bytes(),
            br#"{"id":"msg_1","type":"message"}"#,
            16 << 20,
            Some(vec![("content-type".into(), "application/json".into())]),
            None,
            None,
        );
        let general = RawGeneral {
            lines: vec![
                raw_section("general"),
                Line::from("request     POST /v1/messages"),
            ],
            method: "POST".into(),
            path: "/v1/messages".into(),
            base_url: "http://localhost:3456".into(),
        };
        super::super::RawModal {
            id: 7,
            generation: 1,
            title: "🔍 raw — POST /v1/messages".into(),
            tab: 0,
            scroll: 0,
            view: Default::default(),
            spin: 0,
            since: Duration::ZERO,
            flash: None,
            state: super::super::RawModalState::Ready(std::sync::Arc::new(
                raw_content_from_record(general, &record),
            )),
        }
    }

    /// The cells `x..x + w` of a frame row (one symbol per cell).
    fn row_cells(row: &str, x: u16, w: u16) -> String {
        row.chars()
            .skip(usize::from(x))
            .take(usize::from(w))
            .collect()
    }

    /// Batch 2 raw viewer: Request/Response on the library tab strip (the
    /// main row's divider and weight, click rects measured in cells over the
    /// labels as drawn), and the lines in a JsonView — the general and header
    /// sections plain, then the body, whose long string wraps at the width
    /// under its indent instead of running off the edge, `lines a–b of n`
    /// below and a scrollbar while it overflows — at 80×24 and 179×43.
    #[test]
    fn raw_viewer_tabs_and_wrapped_body_at_80x24_and_179x43() {
        let view = usage_control_view();
        let mut chrome = chrome(Screen::Home);
        chrome.raw_modal = Some(raw_modal_over(400));
        for (w, h) in [(80u16, 24u16), (179, 43)] {
            let (rows, hits) = render_with_hits(&view, &chrome, w, h);
            let frame = rows.join("\n");
            assert!(hits.raw_modal.is_some(), "the raw viewer drew");
            let tabs = raw_tabs(&hits);
            assert_eq!(tabs.len(), 2, "{w}x{h}:\n{frame}");
            for (i, label) in ["Request", "Response"].into_iter().enumerate() {
                let (index, rect) = tabs[i];
                assert_eq!(index, i);
                let row = &rows[usize::from(rect.y)];
                assert_eq!(row_cells(row, rect.x, rect.width), label, "{w}x{h}: {row}");
            }
            let strip = &rows[usize::from(tabs[0].1.y)];
            assert!(strip.contains("Request │ Response"), "{w}x{h}: {strip}");
            let at = rows
                .iter()
                .position(|r| r.contains("\"content\": \"abab"))
                .unwrap_or_else(|| panic!("{w}x{h}:\n{frame}"));
            assert!(
                rows[at + 1].starts_with("│      ") && rows[at + 1].contains("abababab"),
                "{w}x{h}: the string wraps under its indent:\n{frame}"
            );
            assert!(
                frame.contains("content-type: application/json"),
                "headers kept"
            );
            assert!(
                frame.contains("── general ──"),
                "general kept before the body"
            );
        }
        let (rows, hits) = render_with_hits(&view, &chrome, 80, 24);
        let frame = rows.join("\n");
        let tabs = raw_tabs(&hits);
        let raw = hits.raw_modal.expect("drawn");
        let bar = raw.bar.expect("17 lines overflow 80x24");
        assert!(frame.contains("lines 1–12 of 17"), "{frame}");
        let edge =
            |rows: &[String], y: u16| rows[usize::from(y)].chars().nth(usize::from(bar.track.x));
        assert_eq!(edge(&rows, bar.track.y), Some('▐'), "{frame}");
        assert_eq!(raw.max_scroll, bar.pos.max);
        let (rows, hits) = render_with_hits(&view, &chrome, 179, 43);
        assert!(rows.join("\n").contains("17 lines"), "all of it fits");
        assert_eq!(
            hits.raw_modal.and_then(|r| r.bar),
            None,
            "no bar when it fits"
        );

        // Scrolled to the end: the last line and the thumb at the bottom.
        chrome.raw_modal.as_mut().expect("open").scroll = usize::MAX;
        let (rows, _) = render_with_hits(&view, &chrome, 80, 24);
        let frame = rows.join("\n");
        assert!(
            frame.contains("of 17") && frame.contains("–17 of 17"),
            "{frame}"
        );
        assert_eq!(edge(&rows, bar.track.bottom() - 1), Some('▐'), "{frame}");

        // Under NO_COLOR the active tab still reads by weight.
        chrome.raw_modal.as_mut().expect("open").scroll = 0;
        let mut buf = render_buffer(&view, &chrome, 80, 24);
        twolab_tui::theme::decolor(&mut buf);
        let (_, req) = tabs[0];
        let (_, resp) = tabs[1];
        assert!(buf[(req.x, req.y)].modifier.contains(Modifier::BOLD));
        assert!(!buf[(resp.x, resp.y)].modifier.contains(Modifier::BOLD));
    }

    /// An 8 MiB string is one source line: the viewer wraps it once at the
    /// width (kept across frames) and the footer counts the body's own
    /// lines, not the wrapped rows; a frame inside it draws only its rows.
    #[test]
    fn raw_viewer_wraps_an_8_mib_line_once_and_counts_source_lines() {
        let view = usage_control_view();
        let mut chrome = chrome(Screen::Home);
        chrome.raw_modal = Some(raw_modal_over(8 << 20));
        let (rows, hits) = render_with_hits(&view, &chrome, 80, 24);
        let raw = hits.raw_modal.expect("drawn");
        assert!(raw.max_scroll > 100_000, "the string wraps to many rows");
        assert!(
            rows.join("\n").contains("lines 1–11 of 17"),
            "{}",
            rows.join("\n")
        );
        let cached = |chrome: &Chrome| {
            let cache = chrome
                .raw_modal
                .as_ref()
                .expect("open")
                .view
                .0
                .lock()
                .expect("lock");
            cache.long.as_ref().map(|l| (l.key, l.lines.as_ptr()))
        };
        let before = cached(&chrome).expect("long lines wrapped at the width");

        chrome.raw_modal.as_mut().expect("open").scroll = raw.max_scroll / 2;
        let (rows, _) = render_with_hits(&view, &chrome, 80, 24);
        let frame = rows.join("\n");
        assert!(
            frame.contains("lines 11–11 of 17"),
            "inside the long line:\n{frame}"
        );
        assert!(frame.contains("ababababab"), "{frame}");
        // The same wrapped lines (key and buffer): the second frame did not
        // wrap the 8 MiB again. Pinned by identity, not by a wall-clock bound
        // a busy machine could break.
        assert_eq!(cached(&chrome), Some(before), "not wrapped again");
    }

    #[test]
    fn raw_content_builds_four_tabs_for_translated_exchanges(/* UI-8 */) {
        let general = || RawGeneral {
            lines: vec![Line::from("general")],
            method: "POST".into(),
            path: "/v1/messages".into(),
            base_url: "http://localhost:3456".into(),
        };
        let mut record = crate::proxy::raw_io::RawIoRecord::new(
            7,
            0,
            Some("codex".into()),
            None,
            None,
            Some(200),
            br#"{"model":"claude"}"#,
            b"event: message_start\n\n",
            1 << 20,
            Some(vec![("content-type".into(), "application/json".into())]),
            None,
            None,
        );
        // No upstream half → the classic 2 tabs, both carrying the client curl.
        let two = raw_content_from_record(general(), &record);
        assert_eq!(
            two.tabs.iter().map(|t| t.label).collect::<Vec<_>>(),
            vec!["Request", "Response"]
        );
        assert!(two.tabs[0]
            .curl
            .contains("curl -X 'POST' 'http://localhost:3456/v1/messages'"));
        assert_eq!(two.tabs[0].body_text, r#"{"model":"claude"}"#);

        // Upstream half present → 4 tabs in wire order, the upstream pair
        // carrying the REWRITTEN request's curl against the provider.
        record.upstream = Some(crate::proxy::raw_io::UpstreamRaw {
            url: Some("https://api.example.com/responses".into()),
            request_body: Some(r#"{"input":[]}"#.into()),
            request_headers: Some(vec![("authorization".into(), "•••redacted".into())]),
            response_body: Some("event: response.completed\n\n".into()),
            response_headers: Some(vec![("x-request-id".into(), "req_9".into())]),
        });
        let four = raw_content_from_record(general(), &record);
        assert_eq!(
            four.tabs.iter().map(|t| t.label).collect::<Vec<_>>(),
            vec!["Request", "Upstream Req", "Upstream Resp", "Response"],
            "wire order: client req → upstream req → upstream resp → client resp"
        );
        assert_eq!(four.tabs[1].body_text, r#"{"input":[]}"#);
        assert!(four.tabs[1]
            .curl
            .contains("curl -X 'POST' 'https://api.example.com/responses'"));
        assert!(four.tabs[2].body_text.contains("response.completed"));
        assert!(
            four.tabs[2].curl.contains("api.example.com"),
            "a response tab replays its side's request"
        );
        // The bulk payloads are prebuilt for the buttons.
        assert!(four.all_text.contains("── Upstream Req ──"));
        let parsed: serde_json::Value =
            serde_json::from_str(&four.record_json).expect("save-all payload is valid JSON");
        assert_eq!(parsed["id"].as_u64(), Some(7));
        // No line here is long enough to need wrapping ahead of the frame.
        assert!(four.tabs.iter().all(|t| !t.long_lines));
    }

    #[test]
    fn raw_body_lines_pretty_print_and_highlight_json(/* UI-7 */) {
        let lines = raw_body_lines(r#"{"model":"opus","n":42,"ok":true,"nil":null}"#);
        assert!(lines.len() > 4, "pretty print splits onto multiple lines");
        let all: Vec<(String, Option<Color>)> = lines
            .iter()
            .flat_map(|l| l.spans.iter().map(|s| (s.content.to_string(), s.style.fg)))
            .collect();
        let fg_of = |needle: &str| {
            all.iter()
                .find(|(c, _)| c.contains(needle))
                .and_then(|(_, f)| *f)
        };
        assert_eq!(fg_of("\"model\""), Some(Color::Cyan), "keys cyan");
        assert_eq!(fg_of("\"opus\""), Some(Color::Green), "string values green");
        assert_eq!(fg_of("42"), Some(Color::Yellow), "numbers yellow");
        assert_eq!(fg_of("true"), Some(Color::Magenta), "booleans magenta");
        assert_eq!(fg_of("null"), Some(Color::Magenta), "null magenta");
        let text: String = all.iter().map(|(c, _)| c.as_str()).collect::<String>();
        assert!(
            text.contains("\"model\": \"opus\""),
            "content survives: {text}"
        );
    }

    #[test]
    fn raw_body_lines_highlight_sse_data_payloads_inline(/* UI-7 */) {
        let body = "event: message_start\ndata: {\"type\":\"message_start\"}\n\nevent: ping\ndata: not-json";
        let lines = raw_body_lines(body);
        assert_eq!(lines.len(), 5, "SSE keeps its own lines");
        assert!(
            lines[1].spans.len() > 2,
            "a json `data:` payload splits into styled spans"
        );
        assert_eq!(
            lines[4].spans.len(),
            1,
            "a non-json `data:` line stays one raw span"
        );
    }

    /// A monster line stays ONE source line (it was cut into 2048-byte
    /// chunks, each a line of its own); the viewer wraps it at its width.
    /// Wrapped ahead of the frame, an ASCII line gets exactly the rows
    /// `JsonView` would give it — continuation rows hang under its indent —
    /// and anything else goes through the library's own wrap.
    #[test]
    fn raw_monster_lines_stay_one_line_and_wrap_like_json_view(/* UI-7 */) {
        let big = "x".repeat(RAW_LONG_LINE * 2 + 10);
        let lines = raw_body_lines(&big);
        assert_eq!(lines.len(), 1, "one source line");
        let tab = raw_tab("Request", lines, big.clone(), String::new());
        assert!(tab.long_lines);

        let indented = Line::from(vec![
            Span::styled("    \"data\": \"", Style::new().fg(Color::Cyan)),
            Span::styled("ab".repeat(70), Style::new().fg(Color::Green)),
            Span::raw("\","),
        ]);
        for width in [1usize, 7, 37, 80] {
            assert_eq!(
                wrap_ascii(&indented, width),
                Some(twolab_tui::json_view::wrap_line(&indented, width)),
                "width {width}"
            );
        }
        let uni = Line::from("€".repeat(50));
        assert_eq!(
            wrap_ascii(&uni, 10),
            None,
            "not ASCII: the library wraps it"
        );

        // Display lines map back to source lines for the footer.
        let lines = vec![
            Line::from("head"),
            Line::from("y".repeat(RAW_LONG_LINE + 1)),
            Line::from("tail"),
        ];
        let long = raw_long_lines(&lines, 100, (1, 100));
        let rows = (RAW_LONG_LINE + 1).div_ceil(100);
        assert_eq!(long.lines.len(), 2 + rows);
        assert_eq!(long.added(), rows - 1);
        assert_eq!(long.source(0), 0);
        assert_eq!(long.source(1), 1);
        assert_eq!(long.source(rows), 1, "the long line's last row");
        assert_eq!(long.source(rows + 1), 2, "the line after it");
    }

    #[test]
    fn model_cost_matches_pricing_table() {
        // opus: 5/25/0.5/6.25 per 1e6 → 200k in (1.0) + 100k out (2.5)
        //   + 40k cache_read (0.02) = 3.52.
        let mut m = model_row("claude", "claude-opus-4-8", 200_000, 100_000);
        m.cache_read = Some(40_000);
        m.cache_creation = None;
        let cost = model_cost(&m);
        assert!((cost.usd - (1.0 + 2.5 + 0.02)).abs() < 1e-9, "{cost:?}");
        assert_eq!(cost.text(), "$3.52");
    }

    #[test]
    fn model_cost_prefers_server_value_and_falls_back_for_old_docs() {
        // Server-computed cost (issue #62 S1) wins — it already reflects the
        // daemon's pricing overrides, which the render path cannot see.
        let mut m = model_row("claude", "claude-opus-4-8", 200_000, 100_000);
        m.cache_read = Some(40_000);
        m.cost_usd = 9.99;
        assert_eq!(model_cost(&m).text(), "$9.99");
        // Old-daemon doc (serde default 0.0) with tokens → local pricing
        // fallback (same math as `model_cost_matches_pricing_table`).
        m.cost_usd = 0.0;
        assert_eq!(model_cost(&m).text(), "$3.52");
        // No tokens at all (e.g. an in-flight-only row) → $0, no lookup.
        let mut idle = model_row("claude", "claude-opus-4-8", 0, 0);
        idle.cache_read = None;
        assert_eq!(model_cost(&idle).text(), "$0");
        // Tokens under a group nothing prices (an uncurated openrouter
        // model) and no server cost: unknown, never a free `$0`.
        let unpriced = model_row("openrouter", "vendor/unlisted-model", 1_000, 10);
        assert_eq!(model_cost(&unpriced).text(), "no price");
        // A daemon that says so knows better than the built-in rates: a
        // configured price of zero is free, and a part of a sum is a part.
        for (usd, priced, group_rate, text) in [
            (0.0, true, false, "$0"),
            (0.0, false, false, "no price"),
            (4.0, false, false, "$4.00+"),
            (4.0, true, true, "~$4.00"),
        ] {
            m.cost_usd = usd;
            m.priced = Some(priced);
            m.group_rate = group_rate;
            assert_eq!(model_cost(&m).text(), text);
        }
    }

    /// #278: the local fallback prices a row's price-class shares at their
    /// own rates — a row of nothing but unbilled refusals (#283) has a $0
    /// server cost and tokens, and must stay $0, not be repriced flat.
    #[test]
    fn model_cost_fallback_prices_each_class_share() {
        let mut m = model_row("claude", "claude-haiku-5-5", 200_000, 0);
        m.cache_read = None;
        m.cache_creation = None;
        let all = TokenCounts {
            input: 200_000,
            ..Default::default()
        };
        m.price_classes = vec![crate::pricing::ClassShare {
            class: crate::pricing::PriceClass::UNBILLED,
            tokens: all,
            cost_usd: 0.0,
        }];
        assert_eq!(model_cost(&m).text(), "$0");
        // Half of it long-context (5x on Haiku 5.5): 100k x $0.10 + 100k x
        // $0.50.
        m.price_classes = vec![crate::pricing::ClassShare {
            class: crate::pricing::PriceClass {
                long_context: true,
                ..crate::pricing::PriceClass::STANDARD
            },
            tokens: TokenCounts {
                input: 100_000,
                ..Default::default()
            },
            cost_usd: 0.0,
        }];
        let cost = model_cost(&m);
        assert!((cost.usd - (0.01 + 0.05)).abs() < 1e-12, "{cost:?}");
    }

    #[test]
    fn model_total_counts_all_four_token_classes() {
        // Distinct per-class values so a dropped class is caught: the strip's
        // `tok` must use the same denominators as its `$` (`model_cost`).
        let mut m = model_row("claude", "claude-opus-4-8", 1_000, 20_000);
        m.cache_read = Some(300_000);
        m.cache_creation = Some(4_000_000);
        assert_eq!(model_total(&m), 1_000 + 20_000 + 300_000 + 4_000_000);
        // Absent cache counters (upstream never reported them) count 0.
        m.cache_read = None;
        m.cache_creation = None;
        assert_eq!(model_total(&m), 21_000);
    }

    /// What a request spent includes the models it asked in turn (#278),
    /// each at its own price; the bill names them.
    #[test]
    fn a_request_row_totals_include_its_sub_usage() {
        let tokens = |input, output| TokenCounts {
            input,
            output,
            ..Default::default()
        };
        let (own, inner) = (tokens(100, 50), tokens(800, 1_600));
        let advisor = crate::tui::SubUsage {
            model: Some("claude-fable-5-1".into()),
            tokens: inner,
            price_class: crate::pricing::PriceClass::STANDARD,
        };
        let none = std::collections::HashMap::new();
        let cost = crate::pricing::cost_usd("claude", "claude-opus-5-5", &own, &none)
            + crate::pricing::cost_usd("claude", "claude-fable-5-1", &inner, &none);
        let quoted = request_cost(
            Some(&own),
            std::slice::from_ref(&advisor),
            Some("claude"),
            Some("claude-opus-5-5"),
            crate::pricing::PriceClass::STANDARD,
            None,
        );
        assert!(quoted.is_some_and(|c| (c.usd - cost).abs() < 1e-9 && !c.partial));

        let mut view = view();
        let mut entry = screens::feed::tests::request(5, 200, "claude-opus-5-5", "s");
        if let CompletedBody::Request {
            tokens, sub_usage, ..
        } = &mut entry.body
        {
            *tokens = Some(own);
            *sub_usage = vec![advisor];
        }
        view.completed = vec![entry];
        let frame = render(&view, &chrome(Screen::Requests), 200, 50);
        assert!(frame.contains(&kit::money(cost)), "{frame}");
        assert!(
            frame.contains("claude-fable-5-1"),
            "names who it asked:\n{frame}"
        );
    }

    /// The account modal's body overflows at 80×24: it scrolls with a
    /// scrollbar and its border says which rows are in view; quota windows
    /// read as bars with what is left.
    #[test]
    fn account_modal_says_which_rows_are_in_view() {
        let (view, name) = rich_account_view();
        let mut chrome = chrome(Screen::Home);
        chrome.account_modal = Some(AccountModal::new(name));
        let text = render_rows(&view, &chrome, 80, 24).join("\n");
        assert!(
            text.split_whitespace().any(|w| {
                let mut parts = w.split('-');
                matches!((parts.next(), parts.next()), (Some(a), Some(b)) if a.parse::<u32>().is_ok() && b.parse::<u32>().is_ok())
            }) && text.contains(" of "),
            "a `first-last of total` position on the border:\n{text}"
        );
        let wide = render_rows(&view, &chrome, 179, 43).join("\n");
        assert!(wide.contains("% left (resets"), "windows as bars:\n{wide}");
    }

    /// A view whose single account carries EVERY optional datum the modal can
    /// print: both windows, a scoped Fable limit, a scoped cooldown, an
    /// account-wide cooldown, a ceiling override, totals, poll health, a
    /// manual pin and a usage-control document with one credit.
    fn rich_account_view() -> (DashboardView, String) {
        use crate::proxy::usage_controls::UsageControlDoc;
        use crate::routing::BackendGroup;
        use crate::scheduler::window::{
            LimitSeverity, QuotaWindow, ScopedQuotaWindow, WindowSource,
        };
        use crate::scheduler::{
            AccountId, AccountSnapshot, Cooldown429Reason, CooldownSource, ManualPin,
            ModelScopedCooldown,
        };

        let name = "claude:me@example.com".to_string();
        let now = SystemTime::now();
        let mut view = view_with(Vec::new());
        view.snapshot.accounts = vec![AccountSnapshot {
            id: AccountId(name.clone()),
            healthy: true,
            auth_failure_status: None,
            auth_failure: None,
            login_expires_at_ms: None,
            credential_kind: "oauth",
            group: BackendGroup::Claude,
            pool: crate::scheduler::PoolId::shared(),
            lend_until: None,
            seven_day: Some(QuotaWindow {
                utilization: 0.61,
                resets_at: now + Duration::from_secs(400_000),
                fetched_at: now - Duration::from_secs(180),
                source: WindowSource::Headers,
            }),
            scoped_limits: vec![ScopedQuotaWindow {
                scope_label: "Fable".into(),
                window: QuotaWindow {
                    utilization: 0.97,
                    resets_at: now + Duration::from_secs(80_000),
                    fetched_at: now - Duration::from_secs(180),
                    source: WindowSource::UsagePoll,
                },
                severity: LimitSeverity::Critical,
                is_active: true,
            }],
            scoped_cooldowns: vec![ModelScopedCooldown {
                label: "Fable".into(),
                until: now + Duration::from_secs(90),
                set_at: now - Duration::from_secs(30),
                reason: Cooldown429Reason::FableObservedCritical,
            }],
            cooldown_until: Some(now + Duration::from_secs(45)),
            cooldown_source: Some(CooldownSource::RetryAfter),
            in_flight: 2,
            token_expires_at_ms: Some(1_780_000_000_000),
            last_refresh_ms: Some(1_779_000_000_000),
            paused: false,
            limits: crate::config::AccountLimits {
                seven_day_max: Some(0.95),
                fable_weekly_max: None,
            },
        }];
        view.snapshot.current.insert(
            crate::scheduler::LaneSlot::shared(BackendGroup::Claude),
            AccountId(name.clone()),
        );
        view.snapshot.fable_current.insert(
            crate::scheduler::LaneSlot::shared(BackendGroup::Claude),
            AccountId(name.clone()),
        );
        view.snapshot.manual_pin.insert(
            crate::scheduler::LaneSlot::shared(BackendGroup::Claude),
            ManualPin {
                account: AccountId(name.clone()),
                until: now + Duration::from_secs(240),
            },
        );
        view.session_totals.insert(
            name.clone(),
            super::super::activity::Totals {
                requests: 12,
                ok: 11,
                errors: 1,
                tokens_in: 1_200,
                tokens_out: 300,
            },
        );
        view.poll_health.insert(
            name.clone(),
            super::super::PollHealth {
                last_ok: Some(now - Duration::from_secs(180)),
                consecutive_failures: 0,
                next_at: now + Duration::from_secs(120),
            },
        );
        view.usage_controls.insert(
            name.clone(),
            UsageControlDoc {
                available_resets: Some(3),
                applicable_resets: Some(0),
                credits: vec![crate::auth::codex_usage::ResetCredit {
                    id: Some("cr-1".into()),
                    reset_type: Some("codex_rate_limits".into()),
                    status: Some("available".into()),
                    ..Default::default()
                }],
                last_refresh_ms: Some(1_779_000_000_000),
                ..Default::default()
            },
        );
        (view, name)
    }

    /// .prd/19 rule 7: the modal prints every recorded section for one account.
    /// Asserted on the MODAL's own rect (the table beneath also says `status`
    /// and `account`), so a label can never pass from the surface underneath.
    #[test]
    fn account_modal_renders_every_section() {
        let (view, name) = rich_account_view();
        let mut chrome = chrome(Screen::Home);
        chrome.account_modal = Some(AccountModal::new(name.clone()));
        let (w, h) = (120u16, 50u16);
        let rows = render_rows(&view, &chrome, w, h);
        let mut terminal = Terminal::new(TestBackend::new(w, h)).expect("terminal");
        let mut hits = None;
        terminal
            .draw(|f| draw(f, Some(&view), &chrome, &screens_of(&view), &mut hits))
            .expect("draw");
        let area = hits
            .and_then(|h| h.account_modal)
            .expect("modal drawn")
            .outer;
        let body: String = rows
            [area.y as usize..(area.y as usize + area.height as usize).min(rows.len())]
            .iter()
            .map(|row| {
                row.chars()
                    .skip(area.x as usize)
                    .take(area.width as usize)
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        // The model-scoped limits (Fable) share the windows card now; its
        // raw row stands where the `scoped` section was.
        for label in [
            "identity",
            "status",
            "token",
            "windows",
            "7d raw",
            "Fable raw",
            "cooldown",
            "limits",
            "lifetime",
            "poll",
            "resets",
        ] {
            assert!(body.contains(label), "section `{label}` missing:\n{body}");
        }
        assert!(body.contains(&name), "the account name is in the modal");
        assert!(
            body.contains("esc close"),
            "the close hint rides the modal border:\n{body}"
        );
    }

    /// .prd/19 rule 6: a modal pinned to an account that left the snapshot
    /// draws nothing and reports `None` — the runtime's close signal.
    #[test]
    fn account_modal_closes_when_account_gone() {
        let (view, _) = rich_account_view();
        let mut chrome = chrome(Screen::Home);
        chrome.account_modal = Some(AccountModal::new("claude:gone@example.com".into()));
        let mut hits = None;
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).expect("terminal");
        terminal
            .draw(|f| draw(f, Some(&view), &chrome, &screens_of(&view), &mut hits))
            .expect("draw");
        assert_eq!(
            hits.expect("layout").account_modal,
            None,
            "a vanished account yields the close signal"
        );
    }

    /// The modal's gate is GROUP-scoped, exactly like the selector's. Mixed
    /// pool: every claude account is usage-stale while a codex account is
    /// eligible, so the POOL-wide `headers_only_mode` is false but the CLAUDE
    /// group's is true — the claude selector serves its stale accounts through
    /// the headers-only fallback, so the modal must read `ready`, not print a
    /// `usage stale` block the selector does not believe.
    #[test]
    fn account_modal_gate_is_group_scoped() {
        use crate::routing::BackendGroup;
        use crate::scheduler::window::{QuotaWindow, WindowSource};
        use crate::scheduler::{AccountId, AccountSnapshot};

        let now = SystemTime::now();
        let mut view = view_with(Vec::new());
        let acct =
            |name: &str, kind: &'static str, group, seven: Option<QuotaWindow>| AccountSnapshot {
                id: AccountId(name.into()),
                healthy: true,
                auth_failure_status: None,
                auth_failure: None,
                login_expires_at_ms: None,
                credential_kind: kind,
                group,
                pool: crate::scheduler::PoolId::shared(),
                lend_until: None,
                seven_day: seven,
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
        // Live window, but fetched way past `usage_max_age` (600s) → UsageStale.
        let stale = QuotaWindow {
            utilization: 0.10,
            resets_at: now + Duration::from_secs(3_600),
            fetched_at: now - Duration::from_secs(5_000),
            source: WindowSource::UsagePoll,
        };
        view.snapshot.accounts = vec![
            acct(
                "claude:a@example.com",
                "oauth",
                BackendGroup::Claude,
                Some(stale),
            ),
            // Codex is exempt from the staleness gate → eligible, so the
            // pool-wide fallback never trips.
            acct("codex:b@example.com", "codex", BackendGroup::Codex, None),
        ];
        assert!(
            !select::headers_only_mode(&view.snapshot, &view.select_params, None, now),
            "the eligible codex account keeps the POOL-wide flag false"
        );
        assert!(
            select::headers_only_mode(
                &view.snapshot,
                &view.select_params,
                Some(BackendGroup::Claude),
                now
            ),
            "…while the all-stale claude group IS in headers-only fallback"
        );

        let ctx = FrameCtx {
            now,
            tz_offset: 0,
            order: vec![0, 1],
            gates: triage::account_gates(&view, now),
            frame: 0,
            mask: false,
            quota_display: view.quota_display,
            reset_absolute: false,
        };
        let chrome = chrome(Screen::Home);
        let lines = account_modal_lines(&view, &ctx, &chrome, &view.snapshot.accounts[0], 120);
        let flat: Vec<String> = lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect();
        let body = flat.join("\n");
        let gate_row = flat
            .iter()
            .find(|l| l.trim_start().starts_with("now:"))
            .unwrap_or_else(|| panic!("no gate row:\n{body}"));
        assert!(
            !gate_row.contains("stale"),
            "group-scoped fallback ⇒ the claude account is not stale-blocked: {gate_row}"
        );
        assert!(
            gate_row.contains("ready"),
            "it reads as an eligible, non-current account: {gate_row}"
        );
        assert!(
            !flat.iter().any(|l| l.trim_start().starts_with("blocked")),
            "an eligible account has no `blocked` row:\n{body}"
        );
    }

    /// The modal's gate also honors the GROUP-scoped heuristic-degraded mode,
    /// exactly like `pick_in`. Every claude account is parked SOLELY by a
    /// heuristic (retry-after-less 429) cooldown while a codex account is
    /// eligible, so the pool-wide flag is false but the claude group's is true:
    /// the claude selector serves the soonest-freed parked account, so the modal
    /// must NOT claim that account is `blocked cooldown`. The park itself stays
    /// visible in the `cooldown` section; the `degraded` row says why the gate
    /// reads ready anyway.
    #[test]
    fn account_modal_gate_honors_heuristic_degraded_mode() {
        use crate::routing::BackendGroup;
        use crate::scheduler::select::Decision;
        use crate::scheduler::{AccountId, AccountSnapshot, CooldownSource};

        let now = SystemTime::now();
        let mut view = view_with(Vec::new());
        let acct = |name: &str, kind: &'static str, group, park: Option<u64>| AccountSnapshot {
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
            cooldown_until: park.map(|secs| now + Duration::from_secs(secs)),
            cooldown_source: park.map(|_| CooldownSource::Heuristic),
            in_flight: 0,
            token_expires_at_ms: None,
            last_refresh_ms: None,
            paused: false,
            limits: crate::config::AccountLimits::default(),
        };
        view.snapshot.accounts = vec![
            acct(
                "claude:a@example.com",
                "oauth",
                BackendGroup::Claude,
                Some(600),
            ),
            // Frees soonest → the account the degraded selector picks.
            acct(
                "claude:b@example.com",
                "oauth",
                BackendGroup::Claude,
                Some(120),
            ),
            // Eligible, so the POOL-wide flag never trips.
            acct("codex:c@example.com", "codex", BackendGroup::Codex, None),
        ];
        assert!(
            !select::heuristic_degraded_mode_in(
                &view.snapshot,
                &view.select_params,
                &crate::scheduler::Lane::shared(None),
                now
            ),
            "the eligible codex account keeps the POOL-wide flag false"
        );
        assert!(
            select::heuristic_degraded_mode_in(
                &view.snapshot,
                &view.select_params,
                &crate::scheduler::Lane::shared(Some(BackendGroup::Claude)),
                now
            ),
            "…while the all-heuristic-parked claude group IS in degraded mode"
        );
        let picked = select::pick_in(
            &view.snapshot,
            &view.select_params,
            &crate::scheduler::Lane::shared(Some(BackendGroup::Claude)),
            now,
            select::RequestScope::NonFable,
        );
        assert_eq!(
            picked,
            Decision::Switch {
                to: AccountId("claude:b@example.com".into())
            },
            "the degraded selector serves the soonest-freed parked account"
        );

        let ctx = FrameCtx {
            now,
            tz_offset: 0,
            order: vec![0, 1, 2],
            gates: triage::account_gates(&view, now),
            frame: 0,
            mask: false,
            quota_display: view.quota_display,
            reset_absolute: false,
        };
        let chrome = chrome(Screen::Home);
        // Index 1 = the account the selector just picked.
        let lines = account_modal_lines(&view, &ctx, &chrome, &view.snapshot.accounts[1], 120);
        let flat: Vec<String> = lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect();
        let body = flat.join("\n");
        let gate_row = flat
            .iter()
            .find(|l| l.trim_start().starts_with("now:"))
            .unwrap_or_else(|| panic!("no gate row:\n{body}"));
        // A cooldown-blocked gate row renders TIME-ONLY (`▌ 2m 00s`, the 120s
        // park above), so the countdown's absence is the cooldown gate's
        // absence.
        assert!(
            !gate_row.contains("2m"),
            "group degraded mode ⇒ the picked account is not cooldown-blocked: {gate_row}"
        );
        assert!(
            gate_row.contains("ready"),
            "it reads as an eligible, non-current account: {gate_row}"
        );
        assert!(
            !flat.iter().any(|l| l.trim_start().starts_with("blocked")),
            "the account the selector picks has no `blocked` row:\n{body}"
        );
        assert!(
            flat.iter().any(|l| l.trim_start().starts_with("degraded")),
            "…and the `degraded` row explains why the gate reads ready:\n{body}"
        );
        assert!(
            body.contains("heuristic"),
            "the cooldown FACT stays visible in the cooldown section:\n{body}"
        );
    }

    /// The new-login picker is one row per provider with its digit, and at
    /// 80 columns nothing is off-screen — the old one-line footer lost
    /// OpenRouter, Gemini and its own Enter/Esc keys past the right edge.
    #[test]
    fn new_login_picker_fits_80_columns() {
        let view = usage_control_view();
        let mut chrome = chrome(Screen::Accounts);
        chrome.mode = Mode::NewLogin { idx: 3 };
        let rows = render_rows(&view, &chrome, 80, 24);
        let frame = rows.join("\n");
        for (n, kind) in super::super::LoginKind::ALL.iter().enumerate() {
            let row = rows
                .iter()
                .find(|r| r.contains(kind.label()))
                .unwrap_or_else(|| panic!("{} missing:\n{frame}", kind.label()));
            assert!(
                row.contains(&format!("{}. {}", n + 1, kind.label())),
                "{row}"
            );
            assert!(row.contains(kind.flow()), "the whole row fits: {row}");
        }
        assert!(frame.contains("› 4. OpenRouter"), "the cursor row: {frame}");
        let footer = rows[rows.len() - 1].clone();
        for hint in ["1-5 pick", "Enter sign in", "Esc cancel"] {
            assert!(footer.contains(hint), "{footer}");
        }
    }

    /// The email that must never survive an anonymous render, planted on every
    /// email-bearing surface: table, detail, current/next, poller backoff,
    /// in-flight + completed + note activity lines, logs, model accounts,
    /// heatmap cells, sessions, footer status.
    const LEAK: &str = "me@leak-domain.com";

    fn email_everywhere_view() -> DashboardView {
        use super::super::activity::{Completed, CompletedBody, InFlight, Totals};
        use super::super::PollHealth;
        use crate::routing::BackendGroup;
        use crate::scheduler::{AccountId, AccountSnapshot};

        let mut view = view_with(vec![crate::dashboard::ModelUsageDoc {
            non_inference_requests: 0,
            missing: Default::default(),
            group: "claude".into(),
            model: "claude-opus-4-8".into(),
            requests: 1,
            ok: 1,
            errors: 0,
            tokens_in: 10,
            tokens_out: 5,
            cache_read: None,
            cache_creation: None,
            cache_creation_extended: None,
            web_search_requests: None,
            last_used_ms: 1,
            in_flight: 0,
            accounts: vec![crate::dashboard::ModelAccountDoc {
                name: LEAK.into(),
                requests: 1,
                ok: 1,
                errors: 0,
                tokens_in: 10,
                tokens_out: 5,
            }],
            efforts: Vec::new(),
            endpoints: Vec::new(),
            cost_usd: 0.0,
            priced: None,
            group_rate: false,
            sub_cost_usd: 0.0,
            price_classes: Vec::new(),
        }]);
        view.email_anonymous = true;
        view.snapshot.accounts = vec![AccountSnapshot {
            id: AccountId(LEAK.into()),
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
            in_flight: 1,
            token_expires_at_ms: None,
            last_refresh_ms: None,
            paused: false,
            limits: crate::config::AccountLimits::default(),
        }];
        view.snapshot.current.insert(
            crate::scheduler::LaneSlot::shared(BackendGroup::Claude),
            AccountId(LEAK.into()),
        );
        view.poll_health.insert(
            LEAK.into(),
            PollHealth {
                last_ok: Some(UNIX_EPOCH),
                consecutive_failures: 2,
                next_at: UNIX_EPOCH,
            },
        );
        view.session_totals.insert(LEAK.into(), Totals::default());
        view.in_flight = vec![InFlight {
            id: 7,
            method: "POST".into(),
            path: "/v1/messages".into(),
            endpoint: crate::tui::Endpoint::Anthropic,
            account: Some(LEAK.into()),
            group: Some("claude".into()),
            model: Some("claude-opus-4-8".into()),
            effort: None,
            fast: false,
            kind: None,
            user_id: None,
            codex_session_id: None,
            tenant: None,
            excerpt: None,
            client_name: None,
            pool: None,
            started_at: UNIX_EPOCH,
        }];
        view.completed = vec![
            Completed {
                at: UNIX_EPOCH + Duration::from_millis(2),
                body: CompletedBody::Request {
                    id: 1,
                    method: "POST".into(),
                    path: "/v1/messages".into(),
                    endpoint: crate::tui::Endpoint::Anthropic,
                    account: Some(LEAK.into()),
                    status: 200,
                    duration: Duration::from_millis(10),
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
                    tenant: None,
                    client_name: None,
                    price: None,
                    sub_usage: Vec::new(),
                    price_class: crate::pricing::PriceClass::STANDARD,
                },
            },
            Completed {
                at: UNIX_EPOCH + Duration::from_millis(1),
                body: CompletedBody::Note {
                    text: format!("switch {LEAK} → {LEAK} (manual)"),
                    error: false,
                },
            },
        ];
        view.client_keys = vec![crate::dashboard::KeyRowDoc {
            email: Some(LEAK.into()),
            ..keys_view().client_keys[0].clone()
        }];
        view.windowed = vec![crate::dashboard::WindowedStatsDoc {
            window: "24h".into(),
            window_secs: 86_400,
            cells: vec![crate::dashboard::WindowedCellDoc {
                group: "claude".into(),
                model: "claude-opus-4-8".into(),
                account: LEAK.into(),
                requests: 1,
                ok: 1,
                errors: 0,
                tokens_in: 10,
                tokens_out: 5,
                cache_read: 0,
                cache_creation: 0,
                tokens: 15,
            }],
        }];
        view
    }

    /// The raw viewer's general block names the account like every other
    /// surface. Its headers and bodies stay verbatim: they are the record.
    #[test]
    fn email_anonymous_masks_the_account_in_the_raw_viewer() {
        let view = email_everywhere_view();
        let entry = view
            .completed
            .iter()
            .find(|c| matches!(c.body, CompletedBody::Request { .. }))
            .expect("a request entry");
        let text = |mask| -> String {
            raw_general_lines(entry, mask)
                .iter()
                .flat_map(|l| l.spans.iter().map(|s| s.content.to_string()))
                .collect()
        };
        assert!(text(false).contains(LEAK));
        assert!(!text(true).contains("leak-domain"));
        assert!(text(true).contains(&crate::demo::alias_always(LEAK)));
    }

    /// Both ON: demo mode aliases at config load (names arrive pre-aliased in
    /// the doc), and render-layer masking aliases again — the result is still
    /// a pool alias, never a real email (SSOT T2).
    #[test]
    fn email_anonymous_composes_with_demo_aliases() {
        let alias_of_alias = crate::demo::alias_always(&crate::demo::alias_always(LEAK));
        assert!(
            alias_of_alias.ends_with("@example.com"),
            "still a fake-pool email: {alias_of_alias}"
        );
        assert!(!alias_of_alias.contains("leak-domain"));
    }

    #[test]
    fn contract_home_only_rewrites_paths_under_home() {
        let home = std::path::Path::new("/Users/me");
        assert_eq!(
            contract_home("/Users/me/.config/llmux.json", Some(home)),
            "~/.config/llmux.json"
        );
        assert_eq!(contract_home("/Users/me", Some(home)), "~");
        assert_eq!(
            contract_home("/Users/meow/x.json", Some(home)),
            "/Users/meow/x.json"
        );
        assert_eq!(
            contract_home("/etc/llmux.json", Some(home)),
            "/etc/llmux.json"
        );
        assert_eq!(contract_home("/Users/me/x", None), "/Users/me/x");
        assert_eq!(
            contract_home("/Users/me/x", Some(std::path::Path::new("/Users/me/"))),
            "~/x"
        );
    }

    /// The theme sweep's guard: every colour the dashboard draws comes from
    /// `mod palette` — a field of the dashboard [`THEME`] or a named
    /// categorical hue. A `Color::` literal, a `Stylize` colour helper, or a
    /// second colour theme (`Theme::ansi()`, `dark()`, `light()`,
    /// `default()`, `from_env()`; `mono()` is `NO_COLOR`'s), in
    /// the non-test part of any TUI source (comments aside) fails here, with
    /// its lines — the palette module in this file is the one exception.
    #[test]
    fn colour_literals_live_only_in_the_palette() {
        // ratatui's `Stylize` colour helpers (`.red()`, `.on_blue()`) are
        // literals by another name.
        const STYLIZE: [&str; 16] = [
            "black",
            "red",
            "green",
            "yellow",
            "blue",
            "magenta",
            "cyan",
            "gray",
            "dark_gray",
            "light_red",
            "light_green",
            "light_yellow",
            "light_blue",
            "light_magenta",
            "light_cyan",
            "white",
        ];
        let sources = [
            ("ui.rs", include_str!("ui.rs")),
            ("mod.rs", include_str!("mod.rs")),
            ("activity.rs", include_str!("activity.rs")),
            ("clip.rs", include_str!("clip.rs")),
            ("event.rs", include_str!("event.rs")),
            ("format.rs", include_str!("format.rs")),
            ("logs.rs", include_str!("logs.rs")),
            ("triage.rs", include_str!("triage.rs")),
            ("view.rs", include_str!("view.rs")),
            ("accounts.rs", include_str!("screens/accounts.rs")),
            ("feed.rs", include_str!("screens/feed.rs")),
            ("filter.rs", include_str!("screens/filter.rs")),
            ("help.rs", include_str!("screens/help.rs")),
            ("home.rs", include_str!("screens/home.rs")),
            ("keys.rs", include_str!("screens/keys.rs")),
            ("kit.rs", include_str!("screens/kit.rs")),
            ("screens/logs.rs", include_str!("screens/logs.rs")),
            ("screens/mod.rs", include_str!("screens/mod.rs")),
            ("pace.rs", include_str!("screens/pace.rs")),
            ("palette.rs", include_str!("screens/palette.rs")),
            ("requests.rs", include_str!("screens/requests.rs")),
            ("settings.rs", include_str!("screens/settings.rs")),
            ("speed.rs", include_str!("screens/speed.rs")),
            ("usage.rs", include_str!("screens/usage.rs")),
        ];
        let mut stray = Vec::new();
        for (name, src) in sources {
            let lines: Vec<&str> = src.lines().collect();
            let tests = lines
                .iter()
                .position(|l| l.starts_with("mod tests") || l.starts_with("pub(crate) mod tests"))
                .unwrap_or(lines.len());
            // The palette: from `mod palette {` to its closing brace.
            let palette = match lines.iter().position(|l| *l == "mod palette {") {
                Some(open) => {
                    let close = open
                        + lines[open..]
                            .iter()
                            .position(|l| *l == "}")
                            .expect("palette end");
                    assert!(close < tests, "the palette sits before the tests");
                    open..close + 1
                }
                None => 0..0,
            };
            assert_eq!(
                name == "ui.rs",
                !palette.is_empty(),
                "the palette is in ui.rs"
            );
            stray.extend(
                lines[..tests]
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| !palette.contains(i))
                    .filter(|(_, l)| !l.trim_start().starts_with("//"))
                    .filter(|(_, l)| {
                        // `Reset` is no colour: the terminal's own.
                        l.replace("Color::Reset", "").contains("Color::")
                            || [
                                "Theme::ansi(",
                                "Theme::dark(",
                                "Theme::light(",
                                "Theme::default(",
                                "Theme::from_env(",
                            ]
                            .iter()
                            // Asking the environment whether `NO_COLOR` is
                            // set is not drawing with a second theme.
                            .any(|t| l.contains(t) && !l.contains(".is_mono()"))
                            || STYLIZE.iter().any(|c| {
                                l.contains(&format!(".{c}()")) || l.contains(&format!(".on_{c}()"))
                            })
                    })
                    .map(|(i, l)| format!("{name}:{}: {}", i + 1, l.trim())),
            );
        }
        assert!(
            stray.is_empty(),
            "colours outside `mod palette` — name the THEME field (or add a palette \
             const with its reason):\n{}",
            stray.join("\n")
        );
    }

    /// Every email-bearing place of every screen, with the setting on: the
    /// alias stands there instead. The control frame, with it off, proves
    /// the email would be seen at this size.
    #[test]
    fn email_anonymous_masks_every_render_surface() {
        let mut view = email_everywhere_view();
        for screen in Screen::ALL {
            if matches!(screen, Screen::Speed | Screen::Settings) {
                continue; // no account is named there
            }
            let mut chrome = chrome(screen);
            chrome.status_line = Some(StatusMsg::ok(format!("switched to {LEAK}")));
            let mut splits = vec![By::Model];
            if screen == Screen::Usage {
                splits.extend([By::Account, By::Key]);
            }
            for by in splits {
                let frame = |view: &DashboardView| {
                    let mut screens = screens_of(view);
                    screens.usage.set_by(by);
                    screens.logs.before(vec![LogLine {
                        level: tracing::Level::WARN,
                        at: UNIX_EPOCH,
                        target: "llmux::auth".into(),
                        message: format!("{LEAK} refused"),
                        fields: vec![("account".into(), LEAK.into())],
                    }]);
                    rows_of(&draw_on(view, &chrome, &screens, 220, 50).0).join("\n")
                };
                view.email_anonymous = false;
                let control = frame(&view);
                assert!(
                    control.contains("leak-domain"),
                    "{screen:?} {by:?}:\n{control}"
                );
                view.email_anonymous = true;
                let masked = frame(&view);
                assert!(
                    !masked.contains("leak-domain"),
                    "{screen:?} {by:?}:\n{masked}"
                );
                assert!(masked.contains(&crate::demo::alias_always(LEAK)));
            }
        }
    }

    /// Whatever the size, a frame is drawn: every screen, every card.
    #[test]
    fn every_screen_and_card_draws_at_any_size() {
        let (rich, _) = rich_account_view();
        let mut busy = email_everywhere_view();
        busy.snapshot
            .accounts
            .extend(rich.snapshot.accounts.clone());
        let modes = [
            Mode::Normal,
            Mode::Filter,
            Mode::Palette,
            Mode::Help,
            Mode::Wrong,
            Mode::AddKey,
            Mode::EditLimits { idx: 0 },
            Mode::PoolPicker { idx: 0, item: 0 },
            Mode::ConfirmRemove { idx: 0 },
            Mode::ConfirmReset { idx: 0 },
            Mode::NewLogin { idx: 0 },
            Mode::ContextMenu { idx: 0, item: 0 },
        ];
        for (w, h) in [
            (1, 1),
            (3, 40),
            (20, 5),
            (40, 10),
            (80, 24),
            (120, 35),
            (200, 50),
        ] {
            for view in [&view(), &busy] {
                for screen in Screen::ALL {
                    for mode in modes {
                        let mut chrome = chrome(screen);
                        chrome.mode = mode;
                        chrome.menu_anchor = Some((2, 4));
                        let _ = render(view, &chrome, w, h);
                    }
                }
            }
        }
    }

    /// The daemon in this process and one reached over HTTP: the same
    /// document, the same frame.
    #[test]
    fn local_and_attached_frames_are_the_same() {
        let view = email_everywhere_view();
        for screen in Screen::ALL {
            let mut attached = chrome(screen);
            attached.attach = Some(crate::tui::Attach {
                connected: true,
                host: None,
            });
            assert_eq!(
                render(&view, &chrome(screen), 160, 40),
                render(&view, &attached, 160, 40),
                "{screen:?}"
            );
        }
    }

    /// The top row shows the worst, then what else fits, and says how much
    /// does not; `!` lists it all.
    #[test]
    fn the_top_row_shows_the_worst_and_counts_what_does_not_fit() {
        let (view, _) = rich_account_view();
        let chrome = chrome(Screen::Home);
        let wide = render(&view, &chrome, 220, 40);
        let top = wide.lines().next().expect("a row").to_string();
        let narrow = render(&view, &chrome, 80, 24);
        let short = narrow.lines().next().expect("a row").to_string();
        let worst = |row: &str| row.chars().take(30).collect::<String>();
        assert_eq!(worst(&top), worst(&short), "the same thing leads");
        assert!(!top.contains("All good"), "{top}");

        let mut listed = super::tests_support::chrome(Screen::Home);
        listed.mode = Mode::Wrong;
        let card = render(&view, &listed, 80, 24);
        assert!(card.contains("Wrong now"), "{card}");
        if let Some((_, rest)) = short.split_once("    and ") {
            let more: usize = rest
                .split(' ')
                .next()
                .and_then(|n| n.parse().ok())
                .expect("a number");
            let at = |row: &str| row.contains("Wrong now");
            let rows: Vec<&str> = card.lines().skip_while(|r| !at(r)).skip(1).collect();
            let listed = rows.iter().take_while(|r| !r.contains('└')).count();
            assert_eq!(listed, more + 1, "{card}");
        }
    }

    #[test]
    fn the_top_row_names_a_remote_daemon_and_says_when_it_is_gone() {
        let mut chrome = chrome(Screen::Home);
        chrome.attach = Some(crate::tui::Attach {
            connected: true,
            host: Some("studio".into()),
        });
        let top = |chrome: &Chrome| render_rows(&view(), chrome, 140, 30).swap_remove(0);
        assert!(top(&chrome).contains("studio"), "{}", top(&chrome));
        if let Some(attach) = &mut chrome.attach {
            attach.connected = false;
        }
        chrome.attach_wait = Duration::from_secs(120);
        let gone = top(&chrome);
        assert!(
            gone.contains("does not answer") && gone.contains("2m ago"),
            "{gone}"
        );
    }

    #[test]
    fn a_tab_is_clickable_where_it_is_drawn() {
        let (buffer, main) = draw_on(&view(), &chrome(Screen::Usage), &Screens::default(), 80, 24);
        let row = &rows_of(&buffer)[1];
        for screen in Screen::ALL {
            let at = row.find(screen.name()).expect("every tab fits 80 columns");
            assert_eq!(
                main.hits.hit_test(at as u16, 1),
                Some(&ClickTarget::Go(screen)),
                "{row}"
            );
        }
    }

    /// Rows of the OpenAI and the Gemini API lie on their own ground, on
    /// Home and in the list; Anthropic's on none.
    #[test]
    fn a_request_lies_on_the_ground_of_the_api_it_came_in_on() {
        let mut view = view();
        for (secs, endpoint) in [Endpoint::Anthropic, Endpoint::OpenAi, Endpoint::Google]
            .into_iter()
            .enumerate()
        {
            let mut entry = screens::feed::tests::request(secs as u64, 200, "claude-opus-5-6", "s");
            if let CompletedBody::Request { endpoint: own, .. } = &mut entry.body {
                *own = endpoint;
            }
            view.completed.insert(0, entry);
        }
        for screen in [Screen::Home, Screen::Requests] {
            let (buffer, main) = draw_on(&view, &chrome(screen), &screens_of(&view), 130, 30);
            let grounds: Vec<Color> = reachable(&main.hits, |t| {
                matches!(t, ClickTarget::Latest(_) | ClickTarget::ListRow(_)).then_some(())
            })
            .iter()
            .map(|(rect, ())| buffer[(rect.x + 1, rect.y)].bg)
            .collect();
            assert_eq!(
                grounds,
                vec![
                    palette::GOOGLE_ACTIVITY_BG,
                    palette::OPENAI_ACTIVITY_BG,
                    Color::Reset
                ],
                "{screen:?}, newest first"
            );
        }
    }
}
