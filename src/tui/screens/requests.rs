//! Requests: every request, newest first, with a filter and the details of
//! the one selected beside it. `g` folds the list into conversations.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use crossterm::event::KeyCode;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Wrap};
use ratatui::Frame;

use super::feed::{Feed, Item};
use super::filter::{self, Filter};
use super::kit::{self, bold, colored, muted, Col, Columns, Cost, Cursor};
use super::Look;
use crate::tui::activity::{CompletedBody, InFlight};
use crate::tui::event::{is_failure, Endpoint, TokenCounts, CLIENT_CLOSED_REQUEST};
use crate::tui::format;
use crate::tui::ui::{self, ClickTarget, MainChrome, THEME};

/// The fields a filter can name here.
pub(crate) const FIELDS: &[&str] = &[
    "status", "model", "account", "kind", "client", "session", "effort", "provider", "took",
    "tokens", "cost", "via",
];
/// Shown while the filter is empty: what can be typed, by example.
pub(crate) const EXAMPLES: &str =
    "opus  status:err  kind:user  account:z  took:>30s  cost:>1  -kind:subagent";
/// From this width the selected request's details stand beside the list.
const BESIDE: u16 = 140;
/// And from this height under it.
const UNDER: u16 = 34;

/// One row: a request, or a run of token counts, which Claude Code sends in
/// walls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Row {
    /// The newest entry's number in the feed.
    number: i64,
    len: usize,
}

/// One conversation's requests, added up.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Session {
    pub id: Arc<str>,
    pub first: SystemTime,
    pub last: SystemTime,
    pub requests: usize,
    pub failed: usize,
    pub cost: Cost,
    pub tokens: TokenCounts,
    pub models: BTreeSet<(Option<String>, String)>,
    pub accounts: BTreeSet<String>,
    /// How often the next request went to another account.
    pub moves: usize,
}

#[derive(Debug, Default)]
pub(crate) struct Requests {
    query: String,
    filter: Filter,
    rows: VecDeque<Row>,
    pub cursor: Cursor,
    /// Rows that arrived while the list was held.
    unseen: usize,
    pub by_session: bool,
    sessions: Vec<Session>,
    pub session_cursor: Cursor,
    /// A stretch of the log on disk is being read.
    pub reading: bool,
    /// Where the next one ends; `None` = nothing read yet.
    pub from: Option<u64>,
    pub trouble: Option<String>,
}

/// What a key asks of the dashboard beyond this screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ask {
    /// Open the selected request in full.
    Open,
    EditFilter,
    ReadBack,
    Home,
}

impl Requests {
    pub(crate) fn query(&self) -> &str {
        &self.query
    }

    pub(crate) fn set_query(&mut self, query: &str, feed: &Feed) {
        if self.query == query {
            return;
        }
        self.query = query.to_string();
        self.filter = Filter::parse(query, FIELDS);
        self.rows.clear();
        for (number, item) in feed.iter() {
            self.place(feed, number, item, false);
        }
        self.cursor = Cursor::default();
        self.session_cursor = Cursor::default();
        self.unseen = 0;
        self.fold(feed);
    }

    fn passes(&self, feed: &Feed, item: &Item) -> bool {
        self.filter.is_empty()
            || self
                .filter
                .passes(|field, value| holds(feed, item, field, value))
    }

    /// Put an entry at the front (it is new) or the back. Returns whether it
    /// became a row of its own.
    fn place(&mut self, feed: &Feed, number: i64, item: &Item, front: bool) -> bool {
        if !self.passes(feed, item) {
            return false;
        }
        // Asked for by name, they are listed one by one.
        let folds = |a: &Item, b: &Item| match (&a.entry.body, &b.entry.body) {
            (
                CompletedBody::Request {
                    kind: Some(a),
                    model: am,
                    status: sa,
                    ..
                },
                CompletedBody::Request {
                    kind: Some(b),
                    model: bm,
                    status: sb,
                    ..
                },
            ) => a == "count" && a == b && am == bm && *sa < 400 && *sb < 400,
            _ => false,
        };
        let open = self.filter.names("kind");
        let near = if front {
            self.rows.front_mut()
        } else {
            self.rows.back_mut()
        };
        if let Some(row) = near.filter(|_| !open) {
            // Next to it in the feed, not only in the list.
            let next = if front {
                row.number + 1
            } else {
                row.number - row.len as i64
            };
            if next == number && feed.get(row.number).is_some_and(|r| folds(r, item)) {
                row.len += 1;
                if front {
                    row.number = number;
                }
                return false;
            }
        }
        let row = Row { number, len: 1 };
        if front {
            self.rows.push_front(row);
        } else {
            self.rows.push_back(row);
        }
        true
    }

    /// New entries came in (their numbers, oldest first). The top row
    /// follows them; anywhere else the list holds still.
    pub(crate) fn arrived(&mut self, feed: &Feed, numbers: &[i64]) {
        let mut rows = 0;
        for &number in numbers {
            if let Some(item) = feed.get(number) {
                rows += usize::from(self.place(feed, number, item, true));
            }
        }
        if self.cursor.at > 0 {
            self.cursor.shift(rows);
            self.unseen += rows;
        }
        self.forget(feed.oldest_number());
        self.fold(feed);
    }

    /// Drop the rows of entries the feed no longer has.
    fn forget(&mut self, oldest: i64) {
        while self.rows.back().is_some_and(|r| r.number < oldest) {
            self.rows.pop_back();
        }
        if let Some(last) = self.rows.back_mut() {
            last.len = last.len.min((last.number - oldest + 1) as usize);
        }
        self.cursor.at = self.cursor.at.min(self.rows.len().saturating_sub(1));
    }

    /// Older entries came from disk (their numbers, newest first).
    pub(crate) fn read_back(&mut self, feed: &Feed, numbers: &[i64]) {
        for &number in numbers {
            if let Some(item) = feed.get(number) {
                self.place(feed, number, item, false);
            }
        }
        self.fold(feed);
    }

    fn numbers(&self) -> impl Iterator<Item = i64> + '_ {
        self.rows
            .iter()
            .flat_map(|r| (0..r.len as i64).map(move |i| r.number - i))
    }

    /// Add the listed requests up by conversation, the latest first.
    fn fold(&mut self, feed: &Feed) {
        if !self.by_session {
            return;
        }
        let held = self
            .sessions
            .get(self.session_cursor.at)
            .filter(|_| self.session_cursor.at > 0)
            .map(|s| s.id.clone());
        let mut by_id: BTreeMap<Arc<str>, (Session, Option<String>)> = BTreeMap::new();
        for item in self.numbers().filter_map(|n| feed.get(n)) {
            let CompletedBody::Request {
                account,
                tokens,
                group,
                model,
                ..
            } = &item.entry.body
            else {
                continue;
            };
            let id = item.session.clone().unwrap_or_else(|| "".into());
            let (session, next) = by_id.entry(id.clone()).or_insert_with(|| {
                (
                    Session {
                        id,
                        first: item.entry.at,
                        last: item.entry.at,
                        requests: 0,
                        failed: 0,
                        cost: Cost::default(),
                        tokens: TokenCounts::default(),
                        models: BTreeSet::new(),
                        accounts: BTreeSet::new(),
                        moves: 0,
                    },
                    None,
                )
            });
            session.first = session.first.min(item.entry.at);
            session.last = session.last.max(item.entry.at);
            session.requests += 1;
            session.failed += usize::from(item.failed());
            if let Some(cost) = item.cost {
                session.cost.merge(cost);
            }
            if let Some(t) = tokens {
                session.tokens = session.tokens.saturating_add(*t);
            }
            if let Some(model) = model {
                if !session.models.iter().any(|(_, m)| m == model) {
                    session.models.insert((group.clone(), model.clone()));
                }
            }
            if let Some(account) = account {
                if !session.accounts.contains(account) {
                    session.accounts.insert(account.clone());
                }
                if next.as_ref().is_some_and(|n| n != account) {
                    session.moves += 1;
                }
                *next = Some(account.clone());
            }
        }
        self.sessions = by_id.into_values().map(|(s, _)| s).collect();
        self.sessions.sort_by_key(|s| std::cmp::Reverse(s.last));
        // Stay on the conversation, wherever it moved to.
        if let Some(at) = held.and_then(|id| self.sessions.iter().position(|s| s.id == id)) {
            self.session_cursor.at = at;
        }
    }

    pub(crate) fn len(&self) -> usize {
        if self.by_session {
            self.sessions.len()
        } else {
            self.rows.len()
        }
    }

    pub(crate) fn selected<'a>(&self, feed: &'a Feed) -> Option<&'a Item> {
        feed.get(self.rows.get(self.cursor.at)?.number)
    }

    pub(crate) fn list(&mut self) -> &mut Cursor {
        if self.by_session {
            &mut self.session_cursor
        } else {
            &mut self.cursor
        }
    }

    /// Select the request `id` that ended at `at` (a log line names both),
    /// clearing a filter that hides it.
    pub(crate) fn show(&mut self, feed: &Feed, id: u64, at: SystemTime) -> bool {
        let near = |t: SystemTime| {
            t.duration_since(at)
                .or_else(|_| at.duration_since(t))
                .is_ok_and(|d| d < Duration::from_secs(3_600))
        };
        let Some(number) = feed.iter().find_map(|(n, item)| match &item.entry.body {
            CompletedBody::Request { id: own, .. } if *own == id && near(item.entry.at) => Some(n),
            _ => None,
        }) else {
            return false;
        };
        self.by_session = false;
        self.select(feed, number);
        true
    }

    /// Select entry `number`, clearing a filter that hides it.
    pub(crate) fn select(&mut self, feed: &Feed, number: i64) {
        let place = |rows: &VecDeque<Row>| {
            rows.iter()
                .position(|r| (r.number - r.len as i64 + 1..=r.number).contains(&number))
        };
        let mut at = place(&self.rows);
        if at.is_none() {
            self.set_query("", feed);
            at = place(&self.rows);
        }
        self.by_session = false;
        self.cursor.at = at.unwrap_or(0);
    }

    /// After a move: the top row has seen everything.
    pub(crate) fn moved(&mut self) {
        if self.cursor.at == 0 {
            self.unseen = 0;
        }
    }

    /// The selection is near the end of what has been read.
    pub(crate) fn wants_more(&self) -> bool {
        !self.reading && self.from != Some(0) && self.list_at() + 200 >= self.len()
    }

    fn list_at(&self) -> usize {
        if self.by_session {
            self.session_cursor.at
        } else {
            self.cursor.at
        }
    }

    pub(crate) fn key(&mut self, code: KeyCode, feed: &Feed) -> Option<Ask> {
        let len = self.len();
        if self.list().key(code, len) {
            self.moved();
            return (matches!(
                code,
                KeyCode::End | KeyCode::Down | KeyCode::PageDown | KeyCode::Char('j')
            ) && self.wants_more())
            .then_some(Ask::ReadBack);
        }
        match code {
            KeyCode::Char('/') => return Some(Ask::EditFilter),
            KeyCode::Char('e') => {
                let query = filter::toggled(&self.query, "status:err");
                self.set_query(&query, feed);
            }
            KeyCode::Char('u') => {
                let query = filter::toggled(&self.query, "kind:user");
                self.set_query(&query, feed);
            }
            KeyCode::Char('g') => {
                self.by_session = !self.by_session;
                self.fold(feed);
            }
            KeyCode::Char('b') => return Some(Ask::ReadBack),
            KeyCode::Enter if self.by_session => {
                let id = self.sessions.get(self.session_cursor.at)?.id.clone();
                self.by_session = false;
                self.set_query(&format!("session:{id}"), feed);
            }
            KeyCode::Enter => return Some(Ask::Open),
            KeyCode::Esc if !self.query.is_empty() => self.set_query("", feed),
            KeyCode::Esc if self.by_session => self.by_session = false,
            KeyCode::Esc => return Some(Ask::Home),
            _ => {}
        }
        None
    }
}

/// Whether `item` has `value` in `field`.
fn holds(feed: &Feed, item: &Item, field: Option<&'static str>, value: &str) -> bool {
    let title = item.session.as_deref().and_then(|id| feed.title(id));
    let has = |text: Option<&str>| text.is_some_and(|t| filter::contains(t, value));
    let (field, body) = match (&item.entry.body, field) {
        (CompletedBody::Note { text, error }, None) => {
            let _ = error;
            return filter::contains(text, value);
        }
        (CompletedBody::Note { error, .. }, Some("status")) => return *error && value == "err",
        (CompletedBody::Note { .. }, Some(_)) => return false,
        (body, field) => (field, body),
    };
    let CompletedBody::Request {
        account,
        status,
        duration,
        tokens,
        group,
        model,
        effort,
        kind,
        excerpt,
        tenant,
        client_name,
        endpoint,
        ..
    } = body
    else {
        return false;
    };
    match field {
        None => [
            model.as_deref(),
            account.as_deref(),
            title,
            excerpt.as_deref(),
            kind.as_deref(),
            client_name.as_deref(),
        ]
        .into_iter()
        .any(has),
        Some("status") => match value {
            "err" | "error" | "failed" => is_failure(*status),
            "ok" => *status < 400,
            _ => match value.strip_suffix("xx") {
                Some(class) => status.to_string().starts_with(class),
                None => status.to_string() == value,
            },
        },
        Some("model") => has(model.as_deref()),
        Some("account") => has(account.as_deref()),
        Some("kind") => kind
            .as_deref()
            .is_some_and(|k| k.eq_ignore_ascii_case(value)),
        Some("client") => has(client_name.as_deref()) || has(tenant.as_deref()),
        Some("session") => {
            item.session
                .as_deref()
                .is_some_and(|id| id.to_lowercase().starts_with(value))
                || has(title)
        }
        Some("effort") => effort
            .as_deref()
            .is_some_and(|e| e.eq_ignore_ascii_case(value)),
        Some("provider") => group
            .as_deref()
            .is_some_and(|g| g.eq_ignore_ascii_case(value)),
        Some("took") => {
            filter::compares(value, duration.as_secs_f64(), filter::seconds).unwrap_or(false)
        }
        Some("tokens") => {
            let total = tokens.map(|t| t.total()).unwrap_or(0) as f64;
            filter::compares(value, total, filter::amount).unwrap_or(false)
        }
        Some("cost") => item
            .cost
            .filter(|cost| !cost.unknown())
            .is_some_and(|c| filter::compares(value, c.usd, filter::amount).unwrap_or(false)),
        Some("via") => via(*endpoint).to_lowercase().contains(value),
        Some(_) => false,
    }
}

fn via(endpoint: Endpoint) -> &'static str {
    match endpoint {
        Endpoint::Anthropic => "Anthropic API",
        Endpoint::OpenAi => "OpenAI API",
        Endpoint::Google => "Gemini API",
    }
}

// --- drawing ---------------------------------------------------------------

const STATE: usize = 0;
const TIME: usize = 1;
const MODEL: usize = 2;
const TOOK: usize = 3;
const RATE: usize = 4;
const IN: usize = 5;
const OUT: usize = 6;
const COST: usize = 7;
const ACCOUNT: usize = 8;
const CLIENT: usize = 9;
const KIND: usize = 10;
const SESSION: usize = 11;
const TEXT: usize = 12;
const COLS: usize = 13;

/// The list's columns at `width`. `clients`: more than one client sent the
/// rows, so who it was is worth a column.
fn table(width: u16, clients: bool) -> Columns {
    let client = if clients { 8 } else { u16::MAX };
    let mut cols = vec![Col::left("", 0, 0); COLS];
    cols[STATE] = Col::right("", 3, 0);
    cols[TIME] = Col::left("time", 8, 0);
    cols[MODEL] = Col::left("model", 23, 0);
    cols[TOOK] = Col::right("took", 7, 1);
    cols[RATE] = Col::right("tok/s", 5, 9);
    cols[IN] = Col::right("in", 6, 6);
    cols[OUT] = Col::right("out", 6, 7);
    cols[COST] = Col::right("cost", 9, 3);
    cols[ACCOUNT] = Col::left("account", if width >= 170 { 18 } else { 12 }, 5);
    cols[CLIENT] = Col::left("client", client, 8);
    cols[KIND] = Col::left("kind", 8, 4);
    cols[SESSION] = Col::left("conversation", if width >= 170 { 28 } else { 18 }, 2);
    cols[TEXT] = Col::left("request", 0, 0);
    Columns::fit(cols, width, 18)
}

/// Several clients among the rows on screen.
fn many_clients<'a>(names: impl Iterator<Item = Option<&'a str>>) -> bool {
    let mut first = None;
    for name in names.flatten() {
        match first {
            None => first = Some(name),
            Some(seen) if seen != name => return true,
            Some(_) => {}
        }
    }
    false
}

/// `1.9k` with the tokens a request read in: new, cached and stored.
fn read_in(t: &TokenCounts) -> u64 {
    t.input + t.cache_read.unwrap_or(0) + t.cache_creation.unwrap_or(0)
}

fn took(d: Duration) -> String {
    let secs = d.as_secs_f64();
    if secs < 100.0 {
        format!("{secs:.1}s")
    } else {
        format!("{}m {:02}s", d.as_secs() / 60, d.as_secs() % 60)
    }
}

fn kind_cell(kind: Option<&str>) -> Line<'static> {
    // `other` is a tool's answer going back: the rest of a turn.
    let kind = kind.filter(|k| *k != "other").unwrap_or("");
    Line::from(Span::styled(kind.to_string(), ui::kind_style(kind)))
}

/// How a request ended, when it did not end well.
fn state(status: u16, aborted: bool) -> Span<'static> {
    if is_failure(status) {
        let style = Style::new().fg(THEME.fail).add_modifier(Modifier::BOLD);
        Span::styled(status.to_string(), style)
    } else if aborted || status == CLIENT_CLOSED_REQUEST {
        colored("cut", THEME.warn)
    } else {
        Span::raw("")
    }
}

/// One finished entry's cells. `above` is the session of the row above: a
/// title is written once for a stretch of one conversation.
fn cells(look: &Look, item: &Item, len: usize, above: Option<&str>) -> Vec<Line<'static>> {
    let mut row = vec![Line::default(); COLS];
    row[TIME] = Line::from(muted(format::clock_hms(item.entry.at, look.ctx.tz_offset)));
    let CompletedBody::Request {
        account,
        path,
        status,
        duration,
        tokens,
        group,
        model,
        effort,
        kind,
        excerpt,
        client_name,
        aborted,
        ..
    } = &item.entry.body
    else {
        return row;
    };
    let group = group.as_deref();
    row[STATE] = Line::from(state(*status, *aborted));
    row[MODEL] = look.model(group, model.as_deref(), effort.as_deref());
    if len > 1 {
        row[KIND] = kind_cell(kind.as_deref());
        row[TEXT] = Line::from(muted(format!("{len} token counts")));
        return row;
    }
    row[TOOK] = Line::from(took(*duration));
    if let Some(t) = tokens {
        if let Some(rate) = ui::e2e_tps(Some(t), *duration) {
            row[RATE] = Line::from(muted(format!("{rate:.0}")));
        }
        row[IN] = Line::from(kit::tokens(read_in(t), t.missing.input));
        row[OUT] = Line::from(kit::tokens(t.output, t.missing.output));
    }
    if let Some(cost) = item.cost {
        row[COST] = Line::from(if cost.usd >= 1.0 {
            Span::styled(
                cost.text(),
                Style::new().fg(THEME.warn).add_modifier(Modifier::BOLD),
            )
        } else {
            Span::raw(cost.text())
        });
    }
    row[ACCOUNT] = Line::from(
        account
            .as_deref()
            .map(|a| look.account(a))
            .unwrap_or_default(),
    );
    row[CLIENT] = Line::from(muted(
        client_name
            .as_deref()
            .map(|n| look.text(n))
            .unwrap_or_default(),
    ));
    row[KIND] = kind_cell(kind.as_deref());
    let session = item.session.as_deref();
    if session.is_some() && session != above {
        let title = session.and_then(|id| look.screens.feed.title(id));
        row[SESSION] = Line::from(muted(
            title.map(|t| one_line(&look.text(t))).unwrap_or_default(),
        ));
    }
    row[TEXT] = match excerpt.as_deref() {
        Some(excerpt) => Line::from(one_line(&look.text(excerpt))),
        // Not a question to a model: what was asked for is all there is.
        None if model.is_none() => Line::from(muted(path.clone())),
        None => Line::default(),
    };
    row
}

fn one_line(text: &str) -> String {
    // A list row shows a few hundred cells of what can be a whole file.
    text.split_whitespace()
        .scan(0usize, |len, word| {
            *len += word.len() + 1;
            (*len < 2_000).then_some(word)
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// A running request's cells: the same columns, what is not known yet left
/// empty.
fn running(look: &Look, r: &InFlight) -> Vec<Line<'static>> {
    use twolab_tui::spinner::SpinnerKind;
    let mut row = vec![Line::default(); COLS];
    let elapsed = look
        .ctx
        .now
        .duration_since(r.started_at)
        .unwrap_or_default();
    let glyph = SpinnerKind::Braille.glyph(ui::loading_spin(look.ctx.frame, look.chrome.motion));
    row[STATE] = Line::from(Span::styled(
        glyph.to_string(),
        ui::group_color(r.group.as_deref()),
    ));
    row[TIME] = Line::from(muted(format::clock_hms(r.started_at, look.ctx.tz_offset)));
    row[MODEL] = look.model(r.group.as_deref(), r.model.as_deref(), r.effort.as_deref());
    row[TOOK] = Line::from(colored(took(elapsed), THEME.accent));
    row[ACCOUNT] = Line::from(
        r.account
            .as_deref()
            .map(|a| look.account(a))
            .unwrap_or_default(),
    );
    row[CLIENT] = Line::from(muted(
        r.client_name
            .as_deref()
            .map(|n| look.text(n))
            .unwrap_or_default(),
    ));
    row[KIND] = kind_cell(r.kind.as_deref());
    let session = r.user_id.as_deref().map(super::feed::session_id);
    row[SESSION] = Line::from(muted(
        session
            .and_then(|id| {
                look.screens
                    .feed
                    .title(&id)
                    .map(|t| one_line(&look.text(t)))
            })
            .unwrap_or_default(),
    ));
    row[TEXT] = Line::from(
        r.excerpt
            .as_deref()
            .map(|e| one_line(&look.text(e)))
            .unwrap_or_default(),
    );
    row
}

/// The running requests and the latest finished ones, as many as fit: what
/// Home shows. Every row leads to this screen.
pub(crate) fn draw_latest(frame: &mut Frame, area: Rect, look: &Look, main: &mut MainChrome) {
    let feed = &look.screens.feed;
    // Token counts are no answers, and what llmux noted about a failure says
    // again what the failed row does: both stay on the Requests screen.
    let aside = |item: &Item| match &item.entry.body {
        CompletedBody::Request { kind, .. } => kind.as_deref() == Some("count"),
        CompletedBody::Note { error, .. } => *error,
    };
    let items: Vec<(i64, &Item)> = feed
        .iter()
        .filter(|(_, item)| !aside(item))
        .take(usize::from(area.height))
        .collect();
    let runs = &look.view.in_flight;
    let clients = many_clients(
        items
            .iter()
            .filter_map(|(_, i)| match &i.entry.body {
                CompletedBody::Request { client_name, .. } => Some(client_name.as_deref()),
                CompletedBody::Note { .. } => None,
            })
            .chain(runs.iter().map(|r| r.client_name.as_deref())),
    );
    let table = table(area.width.saturating_sub(1), clients);
    table.head(frame.buffer_mut(), kit::row(area, 0));
    let mut y = 1;
    for r in runs.iter().rev().take(usize::from(area.height / 2)) {
        let at = kit::row(area, y);
        table.row(frame.buffer_mut(), at, running(look, r));
        tint(frame, at, r.endpoint);
        y += 1;
    }
    let mut above: Option<&str> = None;
    for (number, item) in items {
        if y >= area.height {
            break;
        }
        let at = kit::row(area, y);
        draw_entry(frame, at, look, &table, item, 1, above);
        above = item.session.as_deref();
        main.hits.push(at, ClickTarget::Latest(number));
        y += 1;
    }
}

fn draw_entry(
    frame: &mut Frame,
    at: Rect,
    look: &Look,
    table: &Columns,
    item: &Item,
    len: usize,
    above: Option<&str>,
) {
    let cells = cells(look, item, len, above);
    match &item.entry.body {
        CompletedBody::Request { endpoint, .. } => {
            table.row(frame.buffer_mut(), at, cells);
            tint(frame, at, *endpoint);
        }
        // What llmux did, across the row's columns.
        CompletedBody::Note { text, error } => {
            table.row(frame.buffer_mut(), at, cells);
            let x = table.slot(MODEL).map_or(0, |(x, _)| x);
            let rest = Rect {
                x: at.x + x,
                width: at.width.saturating_sub(x),
                ..at
            };
            let text = look.text(text);
            let span = if *error {
                colored(text, THEME.fail)
            } else {
                muted(text)
            };
            kit::put(frame.buffer_mut(), rest, Line::from(span));
        }
    }
}

/// The API a request came in on: rows of the OpenAI and Gemini APIs lie on
/// their own ground.
fn tint(frame: &mut Frame, at: Rect, endpoint: Endpoint) {
    if let Some(style) = ui::endpoint_style(endpoint) {
        frame.buffer_mut().set_style(at, style);
    }
}

pub(crate) fn draw(frame: &mut Frame, area: Rect, look: &Look, main: &mut MainChrome) {
    let this = &look.screens.requests;
    let feed = &look.screens.feed;
    let since = feed
        .oldest()
        .map(|i| format::month_day_hm(i.entry.at, look.ctx.tz_offset))
        .unwrap_or_default();
    let mut note = vec![muted(match (this.filter.is_empty(), this.by_session) {
        (true, false) => format!("{} since {since}", kit::count(feed.len() as u64)),
        (false, false) => format!(
            "{} of {} since {since}",
            kit::count(this.rows.iter().map(|r| r.len as u64).sum()),
            kit::count(feed.len() as u64)
        ),
        (_, true) => format!(
            "{} conversations since {since}",
            kit::count(this.sessions.len() as u64)
        ),
    })];
    if this.reading {
        note.push(muted("  reading further back…"));
    } else if let Some(trouble) = &this.trouble {
        note.push(colored(format!("  {trouble}"), THEME.warn));
    } else if this.from == Some(0) {
        note.push(muted("  that is all there is"));
    }
    if this.unseen > 0 {
        note.push(colored(
            format!("  {} new above", kit::count(this.unseen as u64)),
            THEME.accent,
        ));
    }
    let title = if this.by_session {
        "Conversations"
    } else {
        "Requests"
    };
    let body = kit::heading(frame, area, title, note);
    let body = super::draw_filter(frame, body, look, this.query(), EXAMPLES, main);
    if this.by_session {
        return draw_sessions(frame, body, look, main);
    }
    let (list, detail) = if body.width >= BESIDE {
        let detail = (body.width / 3).clamp(56, 70);
        kit::columns(body, body.width - detail - 2, 2)
    } else if body.height >= UNDER {
        let rows = body.height - 15;
        (
            Rect {
                height: rows,
                ..body
            },
            kit::below(body, rows + 1),
        )
    } else {
        (body, Rect::default())
    };
    draw_list(frame, list, look, main);
    if detail.width > 0 {
        if let Some(item) = this.selected(feed) {
            let lines = facts(look, this.rows[this.cursor.at].number, item, detail.width);
            frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), detail);
        }
    }
}

fn draw_list(frame: &mut Frame, area: Rect, look: &Look, main: &mut MainChrome) {
    let this = &look.screens.requests;
    let feed = &look.screens.feed;
    let inner = Rect {
        width: area.width.saturating_sub(1),
        ..area
    };
    // Running requests stand on top while the list follows.
    let runs: Vec<&InFlight> = if this.cursor.at == 0 && this.filter.is_empty() {
        look.view.in_flight.iter().rev().take(6).collect()
    } else {
        Vec::new()
    };
    let rows = kit::below(inner, 1 + runs.len() as u16);
    let window = this
        .cursor
        .window(this.rows.len(), usize::from(rows.height));
    let shown: Vec<(usize, Row, &Item)> = window
        .clone()
        .filter_map(|i| {
            let row = *this.rows.get(i)?;
            Some((i, row, feed.get(row.number)?))
        })
        .collect();
    let clients = many_clients(
        shown
            .iter()
            .filter_map(|(_, _, i)| match &i.entry.body {
                CompletedBody::Request { client_name, .. } => Some(client_name.as_deref()),
                CompletedBody::Note { .. } => None,
            })
            .chain(runs.iter().map(|r| r.client_name.as_deref())),
    );
    let table = table(inner.width, clients);
    table.head(frame.buffer_mut(), kit::row(inner, 0));
    for (y, r) in runs.iter().enumerate() {
        let at = kit::row(inner, 1 + y as u16);
        table.row(frame.buffer_mut(), at, running(look, r));
        tint(frame, at, r.endpoint);
    }
    if shown.is_empty() {
        let text = if this.filter.is_empty() {
            "No request yet. Start a client with `llmux run`."
        } else if this.from == Some(0) || this.reading {
            "Nothing matches."
        } else {
            "Nothing matches yet. b reads further back."
        };
        kit::put(
            frame.buffer_mut(),
            kit::row(rows, 1),
            Line::from(muted(format!(" {text}"))),
        );
        return;
    }
    let mut above: Option<&str> = None;
    for (y, (index, row, item)) in shown.iter().enumerate() {
        let at = kit::row(rows, y as u16);
        draw_entry(frame, at, look, &table, item, row.len, above);
        above = item.session.as_deref();
        if *index == this.cursor.at {
            kit::select(frame.buffer_mut(), at);
        }
        main.hits.push(at, ClickTarget::ListRow(*index));
    }
    super::draw_scrollbar(frame, rows, this.cursor.pos(this.rows.len()), main);
}

fn draw_sessions(frame: &mut Frame, area: Rect, look: &Look, main: &mut MainChrome) {
    let this = &look.screens.requests;
    let inner = Rect {
        width: area.width.saturating_sub(1),
        ..area
    };
    let table = Columns::fit(
        vec![
            Col::left("", 1, 0),
            Col::left("last", 11, 1),
            Col::left("conversation", 0, 0),
            Col::right("requests", 8, 1),
            Col::right("failed", 6, 3),
            Col::right("cost", 10, 0),
            Col::right("in", 6, 5),
            Col::right("out", 6, 4),
            Col::right("cached", 6, 8),
            Col::left("models", 26, 6),
            Col::left("accounts", 22, 7),
            Col::right("moves", 5, 10),
            Col::right("lasted", 7, 9),
        ],
        inner.width,
        24,
    );
    table.head(frame.buffer_mut(), kit::row(inner, 0));
    let rows = kit::below(inner, 1);
    let window = this
        .session_cursor
        .window(this.sessions.len(), usize::from(rows.height));
    for (y, index) in window.enumerate() {
        let Some(s) = this.sessions.get(index) else {
            continue;
        };
        let title = match look.screens.feed.title(&s.id) {
            Some(title) => Line::from(one_line(&look.text(title))),
            None if s.id.is_empty() => Line::from(muted("no conversation named")),
            None => Line::from(muted(look.text(&s.id))),
        };
        let read = read_in(&s.tokens);
        let cached = s.tokens.cache_read.unwrap_or(0);
        let mut models: Vec<Span> = Vec::new();
        for (group, model) in &s.models {
            if !models.is_empty() {
                models.push(Span::raw(" "));
            }
            let name = ui::abbrev_model(group.as_deref(), model).to_string();
            models.push(Span::styled(name, ui::group_color(group.as_deref())));
        }
        let accounts: Vec<String> = s.accounts.iter().map(|a| look.account(a)).collect();
        let at = kit::row(rows, y as u16);
        table.row(
            frame.buffer_mut(),
            at,
            vec![
                Line::default(),
                Line::from(muted(format::month_day_hm(s.last, look.ctx.tz_offset))),
                title,
                Line::from(kit::count(s.requests as u64)),
                Line::from(if s.failed > 0 {
                    colored(kit::count(s.failed as u64), THEME.fail)
                } else {
                    Span::raw("")
                }),
                Line::from(s.cost.text()),
                Line::from(kit::tokens(read, s.tokens.missing.input)),
                Line::from(kit::tokens(s.tokens.output, s.tokens.missing.output)),
                Line::from(muted(if read > 0 {
                    format::percent(cached as f64 / read as f64)
                } else {
                    String::new()
                })),
                Line::from(models),
                Line::from(accounts.join(" ")),
                Line::from(muted(if s.moves > 0 {
                    s.moves.to_string()
                } else {
                    String::new()
                })),
                Line::from(muted(super::pace::span(
                    s.last.duration_since(s.first).unwrap_or_default(),
                ))),
            ],
        );
        if index == this.session_cursor.at {
            kit::select(frame.buffer_mut(), at);
        }
        main.hits.push(at, ClickTarget::ListRow(index));
    }
    super::draw_scrollbar(
        frame,
        rows,
        this.session_cursor.pos(this.sessions.len()),
        main,
    );
}

/// Everything known about one request, grouped by question: what was it, how
/// fast, what did it cost, what was asked.
fn facts(look: &Look, number: i64, item: &Item, width: u16) -> Vec<Line<'static>> {
    let stamp = format!(
        "{} {}",
        format::month_day(item.entry.at, look.ctx.tz_offset),
        format::clock_hms(item.entry.at, look.ctx.tz_offset)
    );
    let CompletedBody::Request {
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
        context_model: _,
        codex_context_window: _,
        codex_session_id: _,
        effort,
        fast,
        ttfb_ms,
        ttft_ms,
        gen_ms,
        aborted,
        user_id: _,
        kind,
        excerpt,
        tenant,
        client_name,
        sub_usage,
        price_class,
        price: _,
    } = &item.entry.body
    else {
        let CompletedBody::Note { text, .. } = &item.entry.body else {
            return Vec::new();
        };
        return vec![
            Line::from(vec![bold("llmux"), Span::raw("  "), muted(stamp)]),
            Line::from(look.text(text)),
        ];
    };
    let fact = |label: &str, value: Vec<Span<'static>>| kit::fact(label, value, 13, width);
    let plain = |label: &str, value: String| fact(label, vec![Span::raw(value)]);
    let state = if *status == CLIENT_CLOSED_REQUEST {
        colored("cut off by the client before the answer", THEME.warn)
    } else if *status >= 400 {
        colored(format!("failed with {status}"), THEME.fail)
    } else if *aborted {
        colored("cut off by the client", THEME.warn)
    } else {
        Span::raw("")
    };
    let mut lines = vec![Line::from(vec![
        bold(format!("Request {id}")),
        Span::raw("  "),
        muted(stamp),
        Span::raw("  "),
        state,
    ])];
    if let Some(why) = why(look, number, item) {
        lines.extend(fact("why", vec![colored(why, THEME.fail)]));
    }

    let mut served = look
        .model(group.as_deref(), model.as_deref(), effort.as_deref())
        .spans;
    if *fast == Some(true) {
        served.push(Span::raw(" fast"));
    }
    lines.extend(fact("model", served));
    lines.extend(plain(
        "account",
        account.as_deref().map_or_else(
            || "none chosen".into(),
            |a| ui::masked_name(a, look.ctx.mask),
        ),
    ));
    if let Some(session) = item.session.as_deref() {
        let title = look.screens.feed.title(session);
        if let Some(title) = title {
            lines.extend(plain("conversation", one_line(&look.text(title))));
        }
        lines.extend(fact("", vec![muted(session.to_string())]));
    }
    if let Some(client) = client_name.as_deref().or(tenant.as_deref()) {
        lines.extend(plain("client", look.text(client)));
    }
    lines.extend(plain(
        "came in by",
        format!("{}, {method} {path}", via(*endpoint)),
    ));
    if let Some(kind) = kind.as_deref() {
        lines.extend(fact(
            "kind",
            vec![Span::styled(kind.to_string(), ui::kind_style(kind))],
        ));
    }

    lines.push(Line::default());
    lines.extend(plain("took", took(*duration)));
    let ms = |ms: u64| took(Duration::from_millis(ms));
    if let Some(first) = ttfb_ms {
        lines.extend(plain("first byte", ms(*first)));
    }
    if let Some(first) = ttft_ms {
        lines.extend(plain("first output", ms(*first)));
    }
    if let Some(rate) = ui::e2e_tps(tokens.as_ref(), *duration) {
        let mut value = format!("{rate:.0} tokens a second");
        // Counted from the first output on: thinking that was not shown may
        // lie before it, so it is not the model's own speed, and says
        // nothing when most of the time went by before it.
        let most = duration.as_millis() as u64 / 2;
        if let (Some(ms), Some(t)) = (gen_ms.filter(|ms| *ms > most), tokens) {
            if t.output > 0 {
                let rate = t.output as f64 * 1_000.0 / ms as f64;
                value.push_str(&format!(", {rate:.0} once output began"));
            }
        }
        lines.extend(plain("speed", value));
    }

    if let Some(cost) = item.cost {
        lines.push(Line::default());
        lines.extend(bill(
            tokens.as_ref(),
            sub_usage,
            group.as_deref().unwrap_or(""),
            model.as_deref().unwrap_or(""),
            *price_class,
            cost,
        ));
    }
    if let Some(excerpt) = excerpt.as_deref() {
        lines.push(Line::default());
        lines.push(Line::from(muted("asked")));
        lines.extend(
            look.text(excerpt)
                .lines()
                .take(200)
                .map(|l| Line::from(twolab_tui::text::wrap_safe(l).into_owned())),
        );
    }
    lines
}

/// What llmux noted when a request failed: the note stands beside it.
fn why(look: &Look, number: i64, item: &Item) -> Option<String> {
    let CompletedBody::Request {
        account: Some(account),
        ..
    } = &item.entry.body
    else {
        return None;
    };
    if !item.failed() {
        return None;
    }
    (1..=6)
        .flat_map(|n| [number + n, number - n])
        .find_map(|n| {
            let note = look.screens.feed.get(n)?;
            let apart = item
                .entry
                .at
                .duration_since(note.entry.at)
                .or_else(|_| note.entry.at.duration_since(item.entry.at))
                .ok()?;
            match &note.entry.body {
                CompletedBody::Note { text, error: true }
                    if apart < Duration::from_secs(1) && text.contains(account.as_str()) =>
                {
                    Some(look.text(text))
                }
                _ => None,
            }
        })
}

/// The tokens of a request and what each part costs at API prices. The daemon
/// sends one total, so the parts are priced here at the built-in rates and
/// shown only when they add up to it: with a configured price they do not.
fn bill(
    tokens: Option<&TokenCounts>,
    subs: &[crate::tui::SubUsage],
    group: &str,
    model: &str,
    class: crate::pricing::PriceClass,
    total: Cost,
) -> Vec<Line<'static>> {
    let none = std::collections::HashMap::new();
    let mut parts: Vec<(&str, String, Option<f64>, Option<String>)> = Vec::new();
    if let Some(t) = tokens {
        let mut part = |label, n: Option<u64>, part: TokenCounts, note| {
            let count = n.map_or_else(|| "unknown".into(), kit::count);
            let usd = crate::pricing::class_cost(group, model, class, &part, &none);
            parts.push((label, count, usd.filter(|_| n.is_some()), note));
        };
        let own = TokenCounts::default;
        part(
            "new input",
            (!t.missing.input).then_some(t.input),
            TokenCounts {
                input: t.input,
                ..own()
            },
            None,
        );
        if t.cache_read.is_some() {
            let read = TokenCounts {
                cache_read: t.cache_read,
                ..own()
            };
            part("from cache", t.cache_read, read, None);
        }
        if t.cache_creation.is_some() {
            let written = TokenCounts {
                cache_creation: t.cache_creation,
                cache_creation_extended: t.cache_creation_extended,
                ..own()
            };
            let long = t.cache_creation_extended.filter(|n| *n > 0);
            let note = long.map(|n| format!("{:>9} of it kept longer", kit::count(n)));
            part("into cache", t.cache_creation, written, note);
        }
        part(
            "output",
            (!t.missing.output).then_some(t.output),
            TokenCounts {
                output: t.output,
                ..own()
            },
            None,
        );
        if t.web_search_requests.is_some_and(|n| n > 0) {
            let searches = TokenCounts {
                web_search_requests: t.web_search_requests,
                ..own()
            };
            part("web searches", t.web_search_requests, searches, None);
        }
    }
    for sub in subs {
        let name = sub.model.as_deref().unwrap_or(model);
        let usd = crate::pricing::class_cost(group, name, sub.price_class, &sub.tokens, &none);
        let count = kit::count(sub.tokens.total());
        parts.push(("inside it", count, usd, Some(name.to_string())));
    }
    let sum: f64 = parts.iter().filter_map(|(_, _, usd, _)| *usd).sum();
    let adds_up = (sum - total.usd).abs() <= 1e-9 * total.usd.max(1.0);
    let mut lines = Vec::new();
    for (label, count, usd, note) in parts {
        let usd = usd.filter(|_| adds_up).map(kit::money).unwrap_or_default();
        lines.push(Line::from(vec![
            muted(format!("{label:<13}")),
            Span::raw(format!("{count:>9}{usd:>10}")),
        ]));
        lines.extend(note.map(|note| Line::from(muted(format!("{:<13}{note}", "")))));
    }
    let mut last = vec![
        muted(format!("{:<22}", "at API prices")),
        bold(format!("{:>10}", total.text())),
    ];
    if !class.is_standard() {
        last.push(muted(format!("  {} rates", class.label())));
    }
    lines.push(Line::from(last));
    lines
}

#[cfg(test)]
mod tests {
    use super::super::feed::tests::{at, request};
    use super::super::feed::Stretch;
    use super::*;
    use crate::tui::activity::Completed;

    fn count(secs: u64) -> Completed {
        let mut entry = request(secs, 200, "claude-opus-5-6", "s");
        if let CompletedBody::Request { kind, .. } = &mut entry.body {
            *kind = Some("count".into());
        }
        entry
    }

    fn loaded(entries: &[Completed]) -> (Feed, Requests) {
        let (mut feed, mut requests) = (Feed::default(), Requests::default());
        let newest_first: Vec<Completed> = entries.iter().rev().cloned().collect();
        let numbers = feed.live(&newest_first, &BTreeMap::new());
        requests.arrived(&feed, &numbers);
        (feed, requests)
    }

    fn times(feed: &Feed, requests: &Requests) -> Vec<u64> {
        requests
            .numbers()
            .filter_map(|n| feed.get(n))
            .map(|i| {
                i.entry
                    .at
                    .duration_since(at(0))
                    .unwrap_or_default()
                    .as_secs()
            })
            .collect()
    }

    /// A client that hung up is not a failure of anybody: it shows as `cut`
    /// and the failures filter leaves it out.
    #[test]
    fn a_request_its_client_left_is_cut_and_not_failed() {
        let (feed, mut requests) = loaded(&[
            request(1, 502, "claude-opus-5-6", "aaaa"),
            request(2, CLIENT_CLOSED_REQUEST, "claude-opus-5-6", "aaaa"),
        ]);
        for (query, expected) in [
            ("status:err", vec![1]),
            ("status:ok", vec![]),
            ("status:499", vec![2]),
        ] {
            requests.set_query(query, &feed);
            assert_eq!(times(&feed, &requests), expected, "{query}");
        }
        for (status, aborted, shown) in [
            (200, false, ""),
            (200, true, "cut"),
            (CLIENT_CLOSED_REQUEST, false, "cut"),
            (502, false, "502"),
        ] {
            assert_eq!(state(status, aborted).content, shown, "{status}");
        }
    }

    #[test]
    fn the_filter_reads_every_field_of_a_request() {
        let (feed, mut requests) = loaded(&[
            request(1, 200, "claude-opus-5-6", "aaaa"),
            request(2, 429, "claude-haiku-5-5", "bbbb"),
        ]);
        for (query, expected) in [
            ("", vec![2, 1]),
            ("opus", vec![1]),
            ("status:err", vec![2]),
            ("status:4xx", vec![2]),
            ("status:429 status:200", vec![2, 1]),
            ("status:ok", vec![1]),
            ("session:bb", vec![2]),
            ("account:z@", vec![2, 1]),
            ("kind:user", vec![2, 1]),
            ("-model:haiku", vec![1]),
            ("effort:xhigh", vec![2, 1]),
            ("provider:codex", vec![]),
            ("took:>5s", vec![2, 1]),
            ("took:>10s", vec![]),
            ("tokens:>90k", vec![2, 1]),
            ("cost:>100", vec![]),
            ("via:anthropic", vec![2, 1]),
            ("question 1", vec![1]),
        ] {
            requests.set_query("nothing at all like it", &feed);
            requests.set_query(query, &feed);
            assert_eq!(times(&feed, &requests), expected, "{query}");
        }
    }

    /// What the feed dropped leaves the list too, and a folded row keeps the
    /// part that is left.
    #[test]
    fn rows_go_with_the_entries_the_feed_dropped() {
        let (feed, mut requests) = loaded(&[
            request(1, 200, "m", "s"),
            count(2),
            count(3),
            count(4),
            request(5, 200, "m", "s"),
        ]);
        assert_eq!(requests.rows.len(), 3);
        requests.cursor.at = 2;
        requests.forget(feed.oldest_number() + 2);
        assert_eq!(times(&feed, &requests), [5, 4, 3]);
        assert_eq!((requests.rows.len(), requests.rows[1].len), (2, 2));
        assert_eq!(requests.cursor.at, 1);
        requests.forget(feed.oldest_number() + 9);
        assert!(requests.rows.is_empty());
    }

    #[test]
    fn the_top_row_follows_and_any_other_row_stays_put() {
        let (mut feed, mut requests) = loaded(&[
            request(1, 200, "m", "s"),
            request(2, 200, "m", "s"),
            request(3, 200, "m", "s"),
        ]);
        let arrive = |feed: &mut Feed, requests: &mut Requests, secs| {
            let numbers = feed.live(&[request(secs, 200, "m", "s")], &BTreeMap::new());
            requests.arrived(feed, &numbers);
        };
        let selected =
            |feed: &Feed, requests: &Requests| requests.selected(feed).map(|i| i.entry.at);
        arrive(&mut feed, &mut requests, 4);
        assert_eq!(selected(&feed, &requests), Some(at(4)), "following");
        requests.key(KeyCode::Down, &feed);
        assert_eq!(selected(&feed, &requests), Some(at(3)));
        arrive(&mut feed, &mut requests, 5);
        assert_eq!(selected(&feed, &requests), Some(at(3)), "held");
        assert_eq!(requests.unseen, 1);
        requests.key(KeyCode::Home, &feed);
        assert_eq!(
            (selected(&feed, &requests), requests.unseen),
            (Some(at(5)), 0)
        );
    }

    #[test]
    fn a_wall_of_token_counts_is_one_row_until_asked_for() {
        let (mut feed, mut requests) = loaded(&[
            count(1),
            count(2),
            request(3, 200, "claude-opus-5-6", "s"),
            count(4),
            count(5),
        ]);
        let shape = |r: &Requests| r.rows.iter().map(|r| r.len).collect::<Vec<_>>();
        assert_eq!(
            shape(&requests),
            vec![2, 1, 2],
            "an answer between parts them"
        );
        let numbers = feed.live(&[count(6)], &BTreeMap::new());
        requests.arrived(&feed, &numbers);
        assert_eq!(shape(&requests), vec![3, 1, 2]);
        requests.set_query("kind:count", &feed);
        assert_eq!(shape(&requests), vec![1; 5]);
        requests.set_query("", &feed);
        assert_eq!(shape(&requests), vec![3, 1, 2], "the same from either end");
    }

    #[test]
    fn conversations_add_up_and_open_into_their_requests() {
        let (feed, mut requests) = loaded(&[
            request(1, 200, "claude-opus-5-6", "aaaa"),
            request(2, 500, "claude-opus-5-6", "aaaa"),
            request(3, 200, "claude-haiku-5-5", "bbbb"),
            request(4, 200, "claude-haiku-5-5", "aaaa"),
        ]);
        requests.key(KeyCode::Char('g'), &feed);
        let a = &requests.sessions[0];
        assert_eq!((a.id.as_ref(), a.requests, a.failed), ("aaaa", 3, 1));
        assert_eq!(a.models.len(), 2);
        assert_eq!(
            a.last.duration_since(a.first).ok(),
            Some(Duration::from_secs(3))
        );
        assert!(a.cost.usd > 0.0 && a.tokens.output == 3 * 640);
        requests.key(KeyCode::Down, &feed);
        requests.key(KeyCode::Enter, &feed);
        assert_eq!(requests.query(), "session:bbbb");
        assert_eq!(times(&feed, &requests), vec![3]);
        assert_eq!(
            requests.key(KeyCode::Esc, &feed),
            None,
            "clears the filter first"
        );
        assert_eq!(requests.key(KeyCode::Esc, &feed), Some(Ask::Home));
    }

    #[test]
    fn a_log_line_finds_its_request_behind_a_filter() {
        let (feed, mut requests) = loaded(&[request(1, 200, "m", "s"), request(2, 200, "m", "s")]);
        requests.set_query("status:err", &feed);
        assert!(requests.show(&feed, 1, at(1)));
        assert_eq!(requests.selected(&feed).map(|i| i.entry.at), Some(at(1)));
        assert_eq!(requests.query(), "");
        assert!(!requests.show(&feed, 9, at(1)), "not here");
        assert!(
            !requests.show(&feed, 1, at(900_000)),
            "the same number of another day"
        );
    }

    #[test]
    fn reaching_the_end_asks_disk_for_more_until_there_is_none() {
        let (mut feed, mut requests) = loaded(&[request(9, 200, "m", "s")]);
        assert_eq!(requests.key(KeyCode::End, &feed), Some(Ask::ReadBack));
        requests.reading = true;
        assert_eq!(requests.key(KeyCode::End, &feed), None, "one at a time");
        requests.reading = false;
        requests.from = Some(0);
        let numbers = feed.older(Stretch {
            entries: vec![request(8, 200, "m", "s")],
            ..Default::default()
        });
        requests.read_back(&feed, &numbers);
        assert_eq!(times(&feed, &requests), vec![9, 8]);
        assert_eq!(requests.key(KeyCode::End, &feed), None, "nothing older");
    }

    /// Beside the details on a 200-cell terminal, and full width there.
    #[test]
    fn the_token_columns_fit_beside_a_marked_cost() {
        let shown = |width, column| table(width, false).slot(column).is_some();
        assert!(shown(131, IN) && shown(131, COST));
        assert!([RATE, IN, OUT, COST, SESSION]
            .iter()
            .all(|c| shown(199, *c)));
        let dearest = Cost {
            usd: 12_345.0,
            partial: true,
            estimate: true,
        };
        assert!(dearest.text().len() <= 9, "{}", dearest.text());
    }

    #[test]
    fn times_and_sizes_read_naturally() {
        assert_eq!(took(Duration::from_millis(5_230)), "5.2s");
        assert_eq!(took(Duration::from_secs(222)), "3m 42s");
        assert_eq!(one_line("a\n  b\tc"), "a b c");
    }
}
