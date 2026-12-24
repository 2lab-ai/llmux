//! Settings: every setting llmux has, what it is now, what it was made to be
//! and what still waits for a restart. The list comes from
//! [`crate::settings`], which the daemon checks changes against.

use crossterm::event::KeyCode;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Wrap};
use ratatui::Frame;
use serde_json::Value;

use super::filter::{self, Filter};
use super::kit::{self, bold, colored, muted, Cursor};
use super::Look;
use crate::settings::{self, Applies, Kind, SetAck, Setting, SettingsPage, FILE_ONLY, SETTINGS};
use crate::tui::format;
use crate::tui::ui::{self, ClickTarget, MainChrome, THEME};
use crate::tui::view::DashboardView;

pub(crate) const EXAMPLES: &str = "effort  port  fable  changed";
/// From this width the explanation stands beside the list.
const BESIDE: u16 = 110;

/// A change being made.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Edit {
    /// One of a list.
    Pick { at: usize },
    /// A typed value, in the dashboard's text field.
    Type { trouble: Option<String> },
    /// A change with a risk: asked about once more. `yes` = the marked
    /// answer.
    Confirm { value: Value, yes: bool },
}

#[derive(Debug, Default)]
pub(crate) struct Settings {
    pub page: Option<SettingsPage>,
    pub loading: bool,
    pub trouble: Option<String>,
    query: String,
    filter: Filter,
    pub cursor: Cursor,
    /// The setting being changed, and how.
    pub edit: Option<(&'static Setting, Edit)>,
}

/// What a key asks of the dashboard.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Ask {
    EditFilter,
    /// Open the text field on this text.
    Field(String),
    Set(&'static Setting, Value),
    Home,
}

/// One line of the list.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Row {
    Section(&'static str),
    Setting(&'static Setting),
    /// Changed elsewhere: what, and where.
    Elsewhere(&'static str, &'static str),
}

impl Settings {
    pub(crate) fn query(&self) -> &str {
        &self.query
    }

    pub(crate) fn set_query(&mut self, query: &str) {
        if self.query != query {
            self.query = query.to_string();
            self.filter = Filter::parse(query, &[]);
            self.cursor = Cursor::default();
        }
    }

    pub(crate) fn value(&self, key: &str) -> Option<&settings::SettingValue> {
        self.page.as_ref()?.settings.iter().find(|s| s.key == key)
    }

    fn changed(&self, setting: &Setting) -> bool {
        self.value(setting.key)
            .is_some_and(|v| v.value != v.default)
    }

    /// Stored, but the daemon still runs on the old value.
    fn waits(&self, setting: &Setting) -> bool {
        self.value(setting.key)
            .is_some_and(|v| v.value != v.running)
    }

    fn waiting(&self) -> usize {
        SETTINGS.iter().filter(|s| self.waits(s)).count()
    }

    /// The settings the filter leaves, in order.
    fn shown(&self) -> Vec<&'static Setting> {
        let matching = |holds: fn(&str, &str) -> bool| -> Vec<&'static Setting> {
            SETTINGS
                .iter()
                .filter(|s| {
                    self.filter.passes(|_, value| {
                        let shown = self
                            .value(s.key)
                            .map(|v| s.show(&v.value, 0))
                            .unwrap_or_default();
                        [s.name, s.key, s.section, &shown, s.about]
                            .iter()
                            .any(|text| holds(text, value))
                            || (value == "changed" && self.changed(s))
                    })
                })
                .collect()
        };
        // `port` means the port, not every "report": anywhere in a word only
        // when no word begins with it.
        let words = matching(begins_a_word);
        if words.is_empty() {
            matching(filter::contains)
        } else {
            words
        }
    }

    fn rows(&self) -> Vec<Row> {
        let mut rows = Vec::new();
        let mut section = "";
        for setting in self.shown() {
            if setting.section != section {
                section = setting.section;
                rows.push(Row::Section(section));
            }
            rows.push(Row::Setting(setting));
        }
        if self.filter.is_empty() {
            rows.push(Row::Section("In the config file"));
            rows.extend(FILE_ONLY.iter().map(|(what, at)| Row::Elsewhere(what, at)));
        }
        rows
    }

    pub(crate) fn len(&self) -> usize {
        self.shown().len()
    }

    /// A click on entry `i` of the open card: the same as moving there and
    /// Enter.
    pub(crate) fn click(&mut self, i: usize) -> Option<Ask> {
        match &mut self.edit {
            Some((_, Edit::Pick { at })) => *at = i,
            Some((_, Edit::Confirm { yes, .. })) => *yes = i == 0,
            _ => return None,
        }
        self.edit_key(KeyCode::Enter, "")
    }

    pub(crate) fn selected(&self) -> Option<&'static Setting> {
        self.shown().get(self.cursor.at).copied()
    }

    /// Put the cursor on a setting, clearing a filter that hides it.
    pub(crate) fn select(&mut self, key: &str) {
        if !self.shown().iter().any(|s| s.key == key) {
            self.set_query("");
        }
        self.cursor.at = self.shown().iter().position(|s| s.key == key).unwrap_or(0);
    }

    pub(crate) fn loaded(&mut self, page: Result<SettingsPage, String>) {
        self.loading = false;
        match page {
            Ok(page) => {
                self.page = Some(page);
                self.trouble = None;
            }
            Err(err) => self.trouble = Some(err),
        }
    }

    /// The daemon took a change.
    pub(crate) fn acked(&mut self, ack: &SetAck) {
        let row = self
            .page
            .as_mut()
            .and_then(|p| p.settings.iter_mut().find(|s| s.key == ack.key));
        if let Some(row) = row {
            row.value = ack.value.clone();
            if ack.applied {
                row.running = ack.value.clone();
            }
        }
    }

    pub(crate) fn key(&mut self, code: KeyCode) -> Option<Ask> {
        let len = self.shown().len();
        if self.cursor.key(code, len) {
            return None;
        }
        match code {
            KeyCode::Char('/') => return Some(Ask::EditFilter),
            KeyCode::Enter | KeyCode::Char(' ') => return self.start(),
            KeyCode::Char('d') => {
                let setting = self.selected()?;
                let value = self.value(setting.key)?;
                if value.value == value.default {
                    return None;
                }
                // The daemon reads "nothing" as "the default".
                return self.offer(setting, Value::Null);
            }
            KeyCode::Esc if !self.query.is_empty() => self.set_query(""),
            KeyCode::Esc => return Some(Ask::Home),
            _ => {}
        }
        None
    }

    /// Begin changing the selected setting.
    pub(crate) fn start(&mut self) -> Option<Ask> {
        let setting = self.selected()?;
        let value = self.value(setting.key)?.value.clone();
        if setting.kind == Kind::Switch {
            return self.offer(setting, Value::Bool(value != Value::Bool(true)));
        }
        let options = options(setting);
        if !options.is_empty() {
            let at = options.iter().position(|o| o.value == value).unwrap_or(0);
            self.edit = Some((setting, Edit::Pick { at }));
            return None;
        }
        self.edit = Some((setting, Edit::Type { trouble: None }));
        Some(Ask::Field(if value.is_null() {
            String::new()
        } else {
            setting.show(&value, 0)
        }))
    }

    /// Send a value on, or ask first when the change has a risk.
    fn offer(&mut self, setting: &'static Setting, value: Value) -> Option<Ask> {
        if setting.risk.is_some() {
            self.edit = Some((setting, Edit::Confirm { value, yes: false }));
            return None;
        }
        self.edit = None;
        Some(Ask::Set(setting, value))
    }

    /// A risky change waits for its yes.
    pub(crate) fn asks(&self) -> bool {
        matches!(self.edit, Some((_, Edit::Confirm { .. })))
    }

    /// A key while a change is open; `typed` is the text field.
    pub(crate) fn edit_key(&mut self, code: KeyCode, typed: &str) -> Option<Ask> {
        let (setting, edit) = self.edit.clone()?;
        if code == KeyCode::Esc {
            self.edit = None;
            return None;
        }
        match edit {
            Edit::Pick { at } => {
                let options = options(setting);
                let last = options.len().saturating_sub(1);
                let at = match code {
                    KeyCode::Up | KeyCode::Char('k') => at.saturating_sub(1),
                    KeyCode::Down | KeyCode::Char('j') => (at + 1).min(last),
                    KeyCode::Home => 0,
                    KeyCode::End => last,
                    KeyCode::Enter | KeyCode::Char(' ') => {
                        let option = options.get(at)?;
                        if option.other {
                            self.edit = Some((setting, Edit::Type { trouble: None }));
                            return Some(Ask::Field(String::new()));
                        }
                        return self.offer(setting, option.value.clone());
                    }
                    KeyCode::Char(c) => match c.to_digit(10) {
                        Some(n) if (1..=options.len()).contains(&(n as usize)) => n as usize - 1,
                        _ => at,
                    },
                    _ => at,
                };
                self.edit = Some((setting, Edit::Pick { at }));
                None
            }
            Edit::Type { .. } if code == KeyCode::Enter => match setting.parse(typed) {
                Ok(value) => self.offer(setting, value),
                Err(trouble) => {
                    let trouble = Some(trouble);
                    self.edit = Some((setting, Edit::Type { trouble }));
                    None
                }
            },
            Edit::Type { .. } => None,
            Edit::Confirm { value, yes } => {
                let yes = match code {
                    KeyCode::Char('y') => true,
                    KeyCode::Char('n') => {
                        self.edit = None;
                        return None;
                    }
                    KeyCode::Enter if !yes => {
                        self.edit = None;
                        return None;
                    }
                    KeyCode::Enter => true,
                    KeyCode::Up | KeyCode::Down | KeyCode::Char('j' | 'k') => {
                        let yes = !yes;
                        self.edit = Some((setting, Edit::Confirm { value, yes }));
                        return None;
                    }
                    _ => return None,
                };
                debug_assert!(yes);
                self.edit = None;
                Some(Ask::Set(setting, value))
            }
        }
    }
}

/// Some word of `text` starts with `value` (lower case).
fn begins_a_word(text: &str, value: &str) -> bool {
    let text = text.to_lowercase();
    text.match_indices(value)
        .any(|(at, _)| !text[..at].ends_with(char::is_alphanumeric))
}

/// One entry of a setting's list.
pub(crate) struct Choice {
    pub value: Value,
    pub label: String,
    pub note: String,
    /// "Another…": goes on to the text field.
    pub other: bool,
}

/// What can be picked for a setting; empty = it is typed.
pub(crate) fn options(setting: &Setting) -> Vec<Choice> {
    let choice = |value: Value, label: &str, note: &str| Choice {
        value,
        label: label.to_string(),
        note: note.to_string(),
        other: false,
    };
    let mut options = Vec::new();
    if let Some(unset) = setting.unset {
        let known =
            matches!(setting.kind, Kind::Choice(all) if all.iter().any(|(w, _)| *w == unset));
        if !known && matches!(setting.kind, Kind::Choice(_) | Kind::Model | Kind::Until) {
            options.push(choice(Value::Null, unset, ""));
        }
    }
    match setting.kind {
        Kind::Choice(all) => {
            options.extend(
                all.iter()
                    .map(|(word, note)| choice((*word).into(), word, note)),
            );
        }
        Kind::Model => {
            // The provider's own models; Claude Code's stand-ins are Codex's.
            let group = match setting.key.split('.').next() {
                Some("grok") => Some("grok"),
                Some("gemini") => Some("gemini"),
                Some("agy") => None,
                _ => Some("codex"),
            };
            options.extend(
                crate::catalog::catalog("", "", "")
                    .iter()
                    .filter(|m| group.is_none_or(|g| m.group == g))
                    .map(|m| choice(m.id.as_ref().into(), &m.id, &m.name)),
            );
            options.push(Choice {
                other: true,
                ..choice(Value::Null, "another…", "type its id")
            });
        }
        Kind::Until => {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            for days in [1u64, 2, 3, 5, 7] {
                let label = if days == 1 {
                    "for a day".to_string()
                } else {
                    format!("for {days} days")
                };
                options.push(choice((now + days * 86_400).into(), &label, ""));
            }
        }
        _ => {}
    }
    options
}

/// The values a setting takes, in words.
fn takes(kind: Kind) -> String {
    match kind {
        Kind::Switch => "on or off".into(),
        Kind::Percent => "1% to 100%".into(),
        Kind::Seconds { min, max } => format!(
            "{} to {}, like 90s, 5m or 2h",
            settings::seconds_text(min),
            settings::seconds_text(max)
        ),
        Kind::Bytes { min, max } => format!(
            "{} to {}",
            settings::bytes_text(min),
            settings::bytes_text(max)
        ),
        Kind::Number { min, max } => format!("{min} to {max}"),
        Kind::Decimal { min, max } => format!("{min} to {max}"),
        Kind::Choice(all) => all
            .iter()
            .map(|(word, _)| *word)
            .collect::<Vec<_>>()
            .join(", "),
        Kind::Model => "a model id".into(),
        Kind::Text => "any text".into(),
        Kind::Url => "an http or https address".into(),
        Kind::Color => "a colour like #ff79c6".into(),
        Kind::Pairs => "pairs like example.com=ex".into(),
        Kind::Until => "how long from now".into(),
    }
}

// --- drawing ---------------------------------------------------------------

pub(crate) fn draw(frame: &mut Frame, area: Rect, look: &Look, main: &mut MainChrome) {
    let this = &look.screens.settings;
    let mut note = Vec::new();
    match this.waiting() {
        0 => {}
        1 => note.push(colored("1 change waits for a restart", THEME.warn)),
        n => note.push(colored(
            format!("{n} changes wait for a restart"),
            THEME.warn,
        )),
    }
    if let Some(trouble) = &this.trouble {
        note.push(colored(trouble.clone(), THEME.warn));
    }
    let body = kit::heading(frame, area, "Settings", note);
    let body = super::draw_filter(frame, body, look, this.query(), EXAMPLES, main);
    if this.page.is_none() {
        let text = if this.trouble.is_none() {
            "Asking the daemon…"
        } else {
            "The values are the daemon's to tell; r asks again."
        };
        kit::put(
            frame.buffer_mut(),
            kit::row(body, 1),
            Line::from(muted(format!(" {text}"))),
        );
        let below = kit::below(body, 3);
        let at = Rect {
            x: below.x + 1,
            width: below.width.saturating_sub(1),
            ..below
        };
        return draw_daemon(frame, at, look);
    }
    let (list, about) = if body.width >= BESIDE {
        kit::columns(body, (body.width * 3 / 5).min(96), 3)
    } else if body.height >= 16 {
        (
            Rect {
                height: body.height - 8,
                ..body
            },
            kit::below(body, body.height - 7),
        )
    } else {
        (body, Rect::default())
    };
    draw_list(frame, list, look, main);
    if about.width > 0 {
        let lines = this
            .selected()
            .map(|s| explain(look, s, about.width.saturating_sub(2)))
            .unwrap_or_default();
        let inner = Rect {
            x: about.x + 1,
            width: about.width.saturating_sub(2),
            ..about
        };
        let height = Paragraph::new(lines.clone())
            .wrap(Wrap { trim: false })
            .line_count(inner.width) as u16;
        frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
        if body.width >= BESIDE {
            draw_daemon(frame, kit::below(inner, height + 2), look);
        }
    }
}

fn now_secs(look: &Look) -> u64 {
    look.ctx
        .now
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn draw_list(frame: &mut Frame, area: Rect, look: &Look, main: &mut MainChrome) {
    let this = &look.screens.settings;
    let rows = this.rows();
    let inner = Rect {
        width: area.width.saturating_sub(1),
        ..area
    };
    // The cursor counts settings; the window counts lines, headings too.
    let at = rows
        .iter()
        .enumerate()
        .filter(|(_, r)| matches!(r, Row::Setting(_)))
        .nth(this.cursor.at)
        .map_or(0, |(i, _)| i);
    let height = usize::from(inner.height);
    let window = window(rows.len(), at, height);
    let names = 28u16.min(inner.width / 2);
    let mut number = rows[..window.start]
        .iter()
        .filter(|r| matches!(r, Row::Setting(_)))
        .count();
    for (y, i) in window.clone().enumerate() {
        let line = kit::row(inner, y as u16);
        let value_at = Rect {
            x: line.x + 3 + names,
            width: line.width.saturating_sub(3 + names),
            ..line
        };
        let name_at = Rect {
            x: line.x + 3,
            width: names.min(line.width.saturating_sub(3)),
            ..line
        };
        match rows[i] {
            Row::Section(name) => kit::put(
                frame.buffer_mut(),
                line,
                Line::from(vec![Span::raw(" "), bold(name)]),
            ),
            Row::Elsewhere(what, at) => {
                kit::put(frame.buffer_mut(), name_at, Line::from(muted(what)));
                kit::put(frame.buffer_mut(), value_at, Line::from(muted(at)));
            }
            Row::Setting(setting) => {
                kit::put(frame.buffer_mut(), name_at, Line::from(setting.name));
                kit::put(
                    frame.buffer_mut(),
                    value_at,
                    Line::from(value_spans(this, setting, now_secs(look))),
                );
                if number == this.cursor.at {
                    kit::select(frame.buffer_mut(), line);
                }
                main.hits.push(line, ClickTarget::ListRow(number));
                number += 1;
            }
        }
    }
    let pos = twolab_tui::scrollbar::ScrollPos::of(rows.len(), height, window.start);
    super::draw_scrollbar(frame, inner, pos, main);
}

/// The lines around line `at`, with its heading in view where it fits.
fn window(len: usize, at: usize, height: usize) -> std::ops::Range<usize> {
    let top = (at + height / 3 + 1)
        .saturating_sub(height)
        .min(len.saturating_sub(height));
    top..len.min(top + height)
}

/// `99%`, or `64 MB → 128 MB after a restart`, and a dot when it is not the
/// default.
fn value_spans(this: &Settings, setting: &Setting, now: u64) -> Vec<Span<'static>> {
    let Some(v) = this.value(setting.key) else {
        return vec![muted("this daemon does not have it")];
    };
    let mut spans = Vec::new();
    let value = setting.show(&v.value, now);
    // What a chosen word means.
    let note = match setting.kind {
        Kind::Choice(all) => all
            .iter()
            .find(|(word, _)| *word == value)
            .map_or("", |(_, note)| *note),
        // The ceilings: shares of the week used, whatever the bars show.
        Kind::Percent => "used",
        _ => "",
    };
    if this.waits(setting) {
        spans.push(muted(format!("{} → ", setting.show(&v.running, now))));
        spans.push(Span::raw(value));
        spans.push(colored("  after a restart", THEME.warn));
    } else if this.changed(setting) {
        spans.push(Span::raw(value));
        spans.push(colored(" •", THEME.accent));
        if note.is_empty() {
            spans.push(muted(" changed"));
        }
    } else {
        spans.push(Span::raw(value));
    }
    if !note.is_empty() {
        spans.push(muted(format!("  {note}")));
    }
    spans
}

fn explain(look: &Look, setting: &'static Setting, width: u16) -> Vec<Line<'static>> {
    let this = &look.screens.settings;
    let now = now_secs(look);
    let fact = |label: &str, value: String| kit::fact(label, vec![Span::raw(value)], 9, width);
    let mut lines = vec![
        Line::from(bold(setting.name)),
        Line::from(setting.about),
        Line::default(),
    ];
    if let Some(v) = this.value(setting.key) {
        lines.extend(fact("now", setting.show(&v.running, now)));
        if this.waits(setting) {
            lines.extend(fact("stored", setting.show(&v.value, now)));
        }
        lines.extend(fact("default", setting.show(&v.default, now)));
    }
    lines.extend(fact("takes", takes(setting.kind)));
    lines.extend(fact(
        "applies",
        match setting.applies {
            Applies::Now => "at once".into(),
            Applies::Restart => "after `llmux restart`".into(),
        },
    ));
    lines.extend(fact("in file", setting.key.to_string()));
    lines
}

/// The daemon these settings belong to.
fn draw_daemon(frame: &mut Frame, area: Rect, look: &Look) {
    let view: &DashboardView = look.view;
    let facts = &view.config_facts;
    let size = |b: Option<u64>| b.map_or_else(|| "unknown".into(), settings::bytes_text);
    let rows = [
        ("version", view.display_version().to_string()),
        (
            "running",
            format!("{}, process {}", super::pace::span(view.uptime), view.pid),
        ),
        ("port", view.port.to_string()),
        (
            "file",
            view.config_path
                .as_deref()
                .map(|p| ui::contract_home(p, dirs::home_dir().as_deref()))
                .unwrap_or_else(|| "none".into()),
        ),
        (
            "Anthropic at",
            view.upstream.clone().unwrap_or_else(|| "unknown".into()),
        ),
        ("recordings", size(facts.raw_io_bytes)),
        ("request log", size(facts.activity_log_bytes)),
        ("accounts", view.snapshot.accounts.len().to_string()),
        (
            "client keys",
            view.client_keys
                .iter()
                .filter(|k| k.revoked_at_ms.is_none())
                .count()
                .to_string(),
        ),
        ("requests", {
            let t = view.global_totals;
            format!(
                "{}, {} failed; {} in without cache, {} out",
                kit::count(t.requests),
                kit::count(t.errors),
                format::human_count(t.tokens_in),
                format::human_count(t.tokens_out)
            )
        }),
    ];
    kit::put(
        frame.buffer_mut(),
        kit::row(area, 0),
        Line::from(bold("This daemon")),
    );
    for (y, (label, value)) in rows.into_iter().enumerate() {
        kit::put(
            frame.buffer_mut(),
            kit::row(area, 1 + y as u16),
            Line::from(vec![muted(format!("{label:<14}")), Span::raw(value)]),
        );
    }
}

/// The open change as a card on the footer.
pub(crate) fn draw_edit(frame: &mut Frame, look: &Look, main: &mut MainChrome) {
    let this = &look.screens.settings;
    let Some((setting, edit)) = &this.edit else {
        return;
    };
    let now = now_secs(look);
    let title = setting.name;
    match edit {
        Edit::Pick { at } => {
            let options = options(setting);
            let rows = (options.len() as u16).min(14);
            let Some(inner) = ui::footer_card(frame, &mut main.hits, rows, title, THEME.accent)
            else {
                return;
            };
            let labels = options
                .iter()
                .map(|o| twolab_tui::text::width(&o.label))
                .max()
                .unwrap_or(0) as u16;
            let top = (at + 1).saturating_sub(usize::from(inner.height));
            for (y, i) in (top..options.len())
                .take(usize::from(inner.height))
                .enumerate()
            {
                let option = &options[i];
                let line = kit::row(inner, y as u16);
                let current = this
                    .value(setting.key)
                    .is_some_and(|v| v.value == option.value)
                    && !option.other;
                kit::put(
                    frame.buffer_mut(),
                    line,
                    Line::from(vec![
                        Span::raw(if current { " • " } else { "   " }),
                        Span::raw(twolab_tui::text::pad(
                            &option.label,
                            usize::from(labels) + 3,
                            twolab_tui::text::Align::Left,
                        )),
                        muted(option.note.clone()),
                    ]),
                );
                if i == *at {
                    kit::select(frame.buffer_mut(), line);
                }
                main.hits.push(line, ClickTarget::EditOption(i));
            }
        }
        Edit::Type { trouble } => {
            let empty = setting.unset.unwrap_or("");
            let mut notes = vec![Line::from(match trouble {
                Some(trouble) => colored(trouble.clone(), THEME.fail),
                None => muted(takes(setting.kind)),
            })];
            if setting.unset.is_some() {
                notes.push(Line::from(muted(format!("Empty means {empty}."))));
            }
            ui::draw_field_card(frame, main, title, &look.chrome.field, empty, notes);
        }
        Edit::Confirm { value, yes } => {
            let Some(inner) = ui::footer_card(frame, &mut main.hits, 5, title, THEME.warn) else {
                return;
            };
            let old = this
                .value(setting.key)
                .map(|v| setting.show(&v.value, now))
                .unwrap_or_default();
            let new = if value.is_null() && setting.unset.is_none() {
                this.value(setting.key)
                    .map(|v| setting.show(&v.default, now))
                    .unwrap_or_default()
            } else {
                setting.show(value, now)
            };
            let text = [
                Line::from(vec![muted(format!(" {old} → ")), bold(new)]),
                Line::from(format!(" {}", setting.risk.unwrap_or(""))),
                Line::default(),
                Line::from("  y  Change it"),
                Line::from("  n  Leave it as it is"),
            ];
            for (y, line) in text.into_iter().enumerate() {
                kit::put(frame.buffer_mut(), kit::row(inner, y as u16), line);
            }
            for (i, marked) in [*yes, !*yes].into_iter().enumerate() {
                let line = kit::row(inner, 3 + i as u16);
                if marked {
                    kit::select(frame.buffer_mut(), line);
                }
                main.hits.push(line, ClickTarget::EditOption(i));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use serde_json::json;

    fn open() -> Settings {
        let config = Config::default();
        let mut settings = Settings::default();
        settings.loaded(Ok(settings::page(&config, &config, None)));
        settings
    }

    #[test]
    fn a_switch_turns_with_one_key_and_a_risky_one_asks_first() {
        let mut s = open();
        s.select("codex.fast");
        let fast = settings::find("codex.fast").expect("setting");
        assert_eq!(s.key(KeyCode::Enter), Some(Ask::Set(fast, json!(true))));

        s.select("routing.enabled");
        assert_eq!(s.key(KeyCode::Enter), None);
        assert!(matches!(
            s.edit,
            Some((_, Edit::Confirm { yes: false, .. }))
        ));
        assert_eq!(s.edit_key(KeyCode::Enter, ""), None, "Enter leaves it");
        assert!(s.edit.is_none());
        s.key(KeyCode::Enter);
        let routing = settings::find("routing.enabled").expect("setting");
        assert_eq!(
            s.edit_key(KeyCode::Char('y'), ""),
            Some(Ask::Set(routing, json!(false)))
        );
    }

    #[test]
    fn a_list_opens_on_the_current_value_and_a_typed_one_is_checked() {
        let mut s = open();
        s.select("codex.reasoning_effort");
        s.key(KeyCode::Enter);
        assert!(matches!(s.edit, Some((_, Edit::Pick { at: 0 }))), "unset");
        s.edit_key(KeyCode::Down, "");
        let effort = settings::find("codex.reasoning_effort").expect("setting");
        assert_eq!(
            s.edit_key(KeyCode::Enter, ""),
            Some(Ask::Set(effort, json!("none")))
        );

        s.select("scheduler.seven_day_max");
        assert_eq!(s.key(KeyCode::Enter), Some(Ask::Field("99%".into())));
        assert_eq!(s.edit_key(KeyCode::Enter, "400"), None);
        assert!(matches!(
            &s.edit,
            Some((_, Edit::Type { trouble: Some(_) }))
        ));
        let ceiling = settings::find("scheduler.seven_day_max").expect("setting");
        assert_eq!(
            s.edit_key(KeyCode::Enter, "95"),
            Some(Ask::Set(ceiling, json!(0.95)))
        );
    }

    #[test]
    fn a_stored_change_shows_what_it_was_until_the_restart() {
        let mut s = open();
        let port = settings::find("proxy.port").expect("setting");
        s.acked(&SetAck {
            key: "proxy.port".into(),
            value: json!(4000),
            applied: false,
        });
        assert_eq!(s.waiting(), 1);
        let text: String = value_spans(&s, port, 0)
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        assert_eq!(text, "3456 → 4000  after a restart");
        s.select("proxy.port");
        assert_eq!(s.key(KeyCode::Char('d')), None, "a port is asked about");
        assert_eq!(
            s.edit_key(KeyCode::Char('1'), ""),
            None,
            "no digit says yes"
        );
        assert_eq!(
            s.edit_key(KeyCode::Char('y'), ""),
            Some(Ask::Set(port, Value::Null))
        );
    }

    #[test]
    fn the_filter_finds_names_values_and_what_was_changed() {
        let mut s = open();
        for query in ["3456", "port"] {
            s.set_query(query);
            assert_eq!(s.selected().map(|s| s.key), Some("proxy.port"), "{query}");
        }
        s.set_query("changed");
        assert!(s.shown().is_empty());
        s.acked(&SetAck {
            key: "codex.fast".into(),
            value: json!(true),
            applied: true,
        });
        assert_eq!(s.shown().len(), 1);
        s.select("proxy.port");
        assert_eq!(s.query(), "", "a filter that hid it is gone");
    }

    #[test]
    fn every_line_of_the_list_can_be_scrolled_to() {
        for at in 0..60 {
            let w = window(60, at, 20);
            assert!(w.contains(&at) && w.len() == 20, "{at} in {w:?}");
        }
        assert_eq!(window(5, 4, 20), 0..5);
    }
}
