//! The dashboard's screens. Each is one file: its state, its keys and its
//! drawing. `ui.rs` keeps what lies over a screen (modals, gates, pickers,
//! menus, toasts) and the frame around it.

pub(crate) mod accounts;
pub(crate) mod feed;
pub(crate) mod filter;
pub(crate) mod help;
pub(crate) mod home;
pub(crate) mod keys;
pub(crate) mod kit;
pub(crate) mod logs;
pub(crate) mod pace;
pub(crate) mod palette;
pub(crate) mod requests;
pub(crate) mod settings;
pub(crate) mod speed;
pub(crate) mod usage;

use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::Frame;
use twolab_tui::scrollbar::ScrollPos;

use super::ui::{self, ClickTarget, FrameCtx, MainChrome};
use super::view::DashboardView;
use super::{Chrome, Mode};
use kit::muted;

/// One screen. The number keys follow this order everywhere; the letters are
/// the ones the dashboard has always had, from Home.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub(crate) enum Screen {
    #[default]
    Home,
    Accounts,
    Requests,
    Usage,
    Speed,
    Logs,
    Settings,
}

impl Screen {
    pub(crate) const ALL: [Screen; 7] = [
        Screen::Home,
        Screen::Accounts,
        Screen::Requests,
        Screen::Usage,
        Screen::Speed,
        Screen::Logs,
        Screen::Settings,
    ];

    pub(crate) fn name(self) -> &'static str {
        match self {
            Screen::Home => "Home",
            Screen::Accounts => "Accounts",
            Screen::Requests => "Requests",
            Screen::Usage => "Usage",
            Screen::Speed => "Speed",
            Screen::Logs => "Logs",
            Screen::Settings => "Settings",
        }
    }

    pub(crate) fn number(self) -> usize {
        Self::ALL.iter().position(|s| *s == self).unwrap_or(0) + 1
    }

    pub(crate) fn from_digit(c: char) -> Option<Screen> {
        let n = c.to_digit(10)? as usize;
        Self::ALL.get(n.checked_sub(1)?).copied()
    }

    /// The screen `by` places along, around the ends.
    pub(crate) fn step(self, by: isize) -> Screen {
        let len = Self::ALL.len() as isize;
        Self::ALL[(self.number() as isize - 1 + by).rem_euclid(len) as usize]
    }
}

/// What the screens remember between frames.
#[derive(Debug, Default)]
pub(crate) struct Screens {
    pub feed: feed::Feed,
    pub accounts: accounts::Accounts,
    pub requests: requests::Requests,
    pub usage: usage::Usage,
    pub speed: speed::Speed,
    pub logs: logs::Logs,
    pub settings: settings::Settings,
    pub palette: palette::Palette,
}

/// What a frame is drawn from.
#[derive(Clone, Copy)]
pub(crate) struct Look<'a> {
    pub view: &'a DashboardView,
    pub ctx: &'a FrameCtx,
    pub chrome: &'a Chrome,
    pub screens: &'a Screens,
}

impl Look<'_> {
    /// An account the way every list writes it: no provider prefix, domain
    /// shortened, masked when masking is on.
    pub(crate) fn account(&self, raw: &str) -> String {
        ui::row_account_name(raw, self.ctx.mask, &self.view.domain_abbrev)
    }

    pub(crate) fn text(&self, text: &str) -> String {
        ui::masked_text(text, self.ctx.mask)
    }

    /// `opus-5-6 xhigh`, in the model's own colours.
    pub(crate) fn model(
        &self,
        group: Option<&str>,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> Line<'static> {
        let (frame, on, cfg) = (self.ctx.frame, self.view.tui_effects, self.view.gradient);
        let mut spans = Vec::new();
        if let Some(model) = model {
            let name = ui::abbrev_model(group, model);
            spans.extend(ui::model_name_spans(group, name, frame, on, cfg));
        }
        if let Some(effort) = effort
            .map(str::trim)
            .filter(|e| !matches!(*e, "" | "-" | "none"))
        {
            spans.push(Span::raw(" "));
            spans.extend(ui::effort_spans(group, effort, frame, on, cfg));
        }
        Line::from(spans)
    }
}

/// A provider's name in a sentence.
pub(crate) fn provider_name(group: &str) -> &str {
    match group {
        "claude" => "Claude",
        "codex" => "Codex",
        "grok" => "Grok",
        "openrouter" => "OpenRouter",
        "gemini" => "Gemini",
        other => other,
    }
}

/// The filter line of a list: the field while it is typed in, the filter
/// that holds, or what could be typed. Returns the area under it.
pub(crate) fn draw_filter(
    frame: &mut Frame,
    area: Rect,
    look: &Look,
    query: &str,
    examples: &str,
    main: &mut MainChrome,
) -> Rect {
    let at = kit::row(area, 0);
    let mut spans = vec![Span::raw(" "), muted("/ ")];
    if look.chrome.mode == Mode::Filter {
        let width = at.width.saturating_sub(4);
        spans.extend(ui::field_line(&look.chrome.field, examples, width).spans);
        main.field_width = Some(width);
    } else if query.is_empty() {
        spans.push(muted(format!("filter, for example  {examples}")));
    } else {
        spans.push(kit::bold(query.to_string()));
        spans.push(muted("  Esc clears it"));
    }
    kit::put(frame.buffer_mut(), at, Line::from(spans));
    main.hits.push(at, ClickTarget::FilterLine);
    kit::below(area, 1)
}

/// The scrollbar beside a list's rows, when they do not all fit.
pub(crate) fn draw_scrollbar(frame: &mut Frame, rows: Rect, pos: ScrollPos, main: &mut MainChrome) {
    let track = Rect {
        x: rows.right(),
        width: 1,
        ..rows
    };
    if track.right() <= frame.area().right() {
        let bar = ui::draw_table_scrollbar(frame, pos, track);
        main.record_table_scroll(bar);
    }
}
