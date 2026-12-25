//! Logs: what the daemon wrote, newest at the bottom. Two kinds of line make
//! up nearly all of it, so lines are sorted into kinds and a kind can be
//! folded away; how many are out of sight is always said.

use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::time::{Duration, SystemTime};

use crossterm::event::KeyCode;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Wrap};
use ratatui::Frame;
use tracing::Level;

use super::filter::{self, Filter};
use super::kit::{self, bold, colored, muted, Col, Columns, Cursor};
use super::Look;
use crate::dashboard::LogPageDoc;
use crate::logging::LogLine;
use crate::tui::format;
use crate::tui::ui::{ClickTarget, MainChrome, THEME};

pub(crate) const FIELDS: &[&str] = &[
    "level", "from", "id", "account", "model", "group", "pool", "status", "kind", "key",
];
pub(crate) const EXAMPLES: &str = "level:warn  account:z  id:1042  from:auth  -refresh";
/// Lines kept.
const KEEP: usize = 50_000;
/// Bytes of `server.log` read when the screen opens: some hours.
const TAIL: u64 = 4 << 20;
/// Lines written for every request: folded until asked for. The Requests
/// screen says the same, better.
const ROUTINE: [&str; 4] = ["routing:", "request finished", "compatibility:", SAID];
/// The second line of one failure: the dashboard notes what the proxy has
/// logged itself a moment before.
const SAID: &str = "proxy error, said above";

/// Lines that say the same thing: where from, and the words before the first
/// value.
type LogKind = (String, String);

/// One row: a line, or the same line again and again within a minute.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Row {
    /// The newest one's number.
    number: u64,
    len: usize,
    /// The oldest one's number.
    first: u64,
}

/// The same thing said again: only which request it was about may differ.
fn repeats(a: &LogLine, b: &LogLine) -> bool {
    let values = |l: &'_ LogLine| {
        l.fields
            .iter()
            .filter(|(name, _)| !matches!(name.as_str(), "id" | "request_id"))
            .cloned()
            .collect::<Vec<_>>()
    };
    a.level == b.level
        && a.target == b.target
        && a.message == b.message
        && b.at
            .duration_since(a.at)
            .is_ok_and(|d| d <= std::time::Duration::from_secs(60))
        && values(a) == values(b)
}

#[derive(Debug, Default)]
struct Tally {
    lines: usize,
    /// `Some` = the person chose; `None` = folded when it is routine.
    folded: Option<bool>,
    worst: Option<Level>,
}

#[derive(Debug, Default)]
pub(crate) struct Logs {
    lines: VecDeque<LogLine>,
    /// The number of `lines[0]`.
    first: u64,
    /// The lines shown, oldest first.
    rows: VecDeque<Row>,
    kinds: BTreeMap<LogKind, Tally>,
    query: String,
    filter: Filter,
    pub cursor: Cursor,
    /// The view holds still; else it stays on the newest line.
    held: bool,
    /// The daemon's own count: ask from here. `None` = nothing read yet.
    pub after: Option<u64>,
    /// The process that answered last: its pid and when it started.
    process: Option<(u32, u64)>,
    pub loading: bool,
    pub trouble: Option<String>,
    opened: bool,
}

/// What a key asks of the dashboard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Ask {
    EditFilter,
    /// Show the request a line is about.
    Request(u64, SystemTime),
    Copy(String),
    Home,
}

/// The kind a line belongs to.
fn kind_of(line: &LogLine) -> LogKind {
    let mut words = String::new();
    for word in line.message.split_whitespace().take(6) {
        // `5xx` is a word: it names a class of answers.
        let value = word.contains(|c: char| c.is_ascii_digit()) && !word.contains("xx");
        if word.contains('=') || value {
            break;
        }
        if !words.is_empty() {
            words.push(' ');
        }
        words.push_str(word);
        if word.ends_with(':') {
            break;
        }
    }
    (line.target.clone(), words)
}

fn routine(kind: &LogKind) -> bool {
    ROUTINE.contains(&kind.1.as_str())
}

fn folded(kind: &LogKind, tally: &Tally) -> bool {
    tally.folded.unwrap_or_else(|| routine(kind))
}

fn holds(line: &LogLine, field: Option<&'static str>, value: &str) -> bool {
    match field {
        None => {
            filter::contains(&line.message, value)
                || filter::contains(&line.target, value)
                || line.fields.iter().any(|(_, v)| filter::contains(v, value))
        }
        // `warn` means warnings and worse.
        Some("level") => value
            .parse::<Level>()
            .is_ok_and(|asked| line.level <= asked),
        Some("from") => filter::contains(&line.target, value),
        Some("id") => line.field("id") == Some(value),
        Some(name) => line.field(name).is_some_and(|v| filter::contains(v, value)),
    }
}

/// The end of `server.log`, oldest first. Blocking.
pub(crate) fn read_tail(path: &Path) -> std::io::Result<Vec<LogLine>> {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    let end = file.metadata()?.len();
    file.seek(SeekFrom::Start(end.saturating_sub(TAIL)))?;
    let mut bytes = Vec::new();
    file.take(TAIL).read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes)
        .lines()
        .filter_map(LogLine::parse)
        .collect())
}

impl Logs {
    pub(crate) fn query(&self) -> &str {
        &self.query
    }

    pub(crate) fn set_query(&mut self, query: &str) {
        if self.query != query {
            self.query = query.to_string();
            self.filter = Filter::parse(query, FIELDS);
            self.sift();
        }
    }

    /// The screen was opened: it starts on the newest line.
    pub(crate) fn open(&mut self) -> bool {
        self.held = false;
        self.follow();
        !std::mem::replace(&mut self.opened, true)
    }

    fn get(&self, number: u64) -> Option<&LogLine> {
        self.lines
            .get(usize::try_from(number.checked_sub(self.first)?).ok()?)
    }

    fn shows(&self, line: &LogLine) -> bool {
        // What is asked for by name is looked for in folded kinds too. A
        // level names none: "warnings" are those that are not routine.
        let named = |word: &str| !word.trim_start_matches('-').starts_with("level:");
        if self.query.split_whitespace().any(named) {
            return self.filter.passes(|field, value| holds(line, field, value));
        }
        let kind = kind_of(line);
        !self.kinds.get(&kind).is_some_and(|t| folded(&kind, t))
            && self.filter.passes(|field, value| holds(line, field, value))
    }

    fn follow(&mut self) {
        self.cursor.at = self.rows.len().saturating_sub(1);
    }

    /// Choose the rows again, keeping the selected line selected.
    fn sift(&mut self) {
        let selected = self.rows.get(self.cursor.at).map(|r| r.number);
        self.rows.clear();
        for i in 0..self.lines.len() {
            if self.shows(&self.lines[i]) {
                self.place(self.first + i as u64);
            }
        }
        match selected.filter(|_| self.held) {
            // Itself, or the line after which it stood.
            Some(n) => {
                let last = self.rows.len().saturating_sub(1);
                self.cursor.at = self.rows.partition_point(|r| r.number < n).min(last);
            }
            None => self.follow(),
        }
    }

    /// Show line `number` at the end, as one row with the line before it
    /// when it repeats that.
    fn place(&mut self, number: u64) {
        let again = match (self.rows.back(), self.get(number)) {
            (Some(row), Some(line)) => self.get(row.number).is_some_and(|l| repeats(l, line)),
            _ => false,
        };
        match self.rows.back_mut().filter(|_| again) {
            Some(row) => {
                row.number = number;
                row.len += 1;
            }
            None => self.rows.push_back(Row {
                number,
                len: 1,
                first: number,
            }),
        }
    }

    /// Whether the proxy has just told of the same failure itself: `line`
    /// ends in the account and the error of a warning written with it.
    fn said(&self, line: &LogLine) -> bool {
        if line.message != "proxy error" {
            return false;
        }
        let text = line.text();
        let apart = |l: &LogLine| line.at.duration_since(l.at).unwrap_or_default();
        self.lines
            .iter()
            .rev()
            .take_while(|l| apart(l) < Duration::from_millis(50))
            .filter(|l| l.level <= Level::WARN)
            .filter_map(|l| Some(format!(" {}: {}", l.field("account")?, l.field("error")?)))
            .any(|told| text.ends_with(&told))
    }

    fn append(&mut self, mut line: LogLine) {
        if self.said(&line) {
            line.message = SAID.into();
        }
        let kind = kind_of(&line);
        let level = line.level;
        let tally = self.kinds.entry(kind).or_default();
        tally.lines += 1;
        tally.worst = Some(tally.worst.map_or(level, |w| w.min(level)));
        let shows = self.shows(&line);
        self.lines.push_back(line);
        if shows {
            self.place(self.first + self.lines.len() as u64 - 1);
        }
        if self.lines.len() > KEEP {
            if let Some(old) = self.lines.pop_front() {
                if let Some(tally) = self.kinds.get_mut(&kind_of(&old)) {
                    tally.lines -= 1;
                }
            }
            self.first += 1;
            if self.rows.front().is_some_and(|r| r.number < self.first) {
                self.rows.pop_front();
                self.cursor.at = self.cursor.at.saturating_sub(1);
            }
        }
    }

    /// What `server.log` held before the daemon's own memory begins. Comes
    /// before the first page.
    pub(crate) fn before(&mut self, lines: Vec<LogLine>) {
        let first = self.lines.front().map(|l| l.at);
        let mut before: Vec<LogLine> = lines
            .into_iter()
            .filter(|l| first.is_none_or(|f| l.at < f))
            .collect();
        if before.is_empty() {
            return;
        }
        before.extend(std::mem::take(&mut self.lines));
        for tally in self.kinds.values_mut() {
            tally.lines = 0;
        }
        self.rows.clear();
        for line in before {
            self.append(line);
        }
        if !self.held {
            self.follow();
        }
    }

    /// The daemon's answer to "what is new since [`Self::after`]".
    pub(crate) fn page(&mut self, page: LogPageDoc) {
        self.loading = false;
        self.trouble = None;
        let process = (page.pid, page.started_ms);
        let another = self.process.is_some_and(|last| last != process)
            || self.after.is_some_and(|after| page.next < after);
        if another {
            // Another process counts from zero: ask it for everything.
            self.process = Some(process);
            self.after = None;
            return;
        }
        self.process = Some(process);
        // The first page can repeat what the file already gave; the ones
        // after it carry new lines only, some of them in the same
        // millisecond as the last.
        let read = self
            .after
            .is_none()
            .then(|| self.lines.back().map(|l| l.at));
        // Lines that came and went while nobody asked, on another screen.
        let first = page.lines.first().and_then(|doc| Some((doc.seq?, doc)));
        if let (Some(after), Some((seq, doc))) = (self.after, first) {
            if seq > after {
                self.append(LogLine {
                    level: Level::WARN,
                    at: LogLine::from(doc).at,
                    target: "llmux::logs".into(),
                    message: format!("{} lines are no longer kept", seq - after),
                    fields: Vec::new(),
                });
            }
        }
        self.after = Some(page.next);
        for doc in &page.lines {
            let line = LogLine::from(doc);
            if !matches!(read, Some(Some(last)) if line.at <= last) {
                self.append(line);
            }
        }
        if !self.held {
            self.follow();
        }
    }

    pub(crate) fn failed(&mut self, trouble: String) {
        self.loading = false;
        self.trouble = Some(trouble);
    }

    pub(crate) fn len(&self) -> usize {
        self.rows.len()
    }

    /// After the list moved: on its last row it follows again.
    pub(crate) fn moved(&mut self) {
        self.held = self.cursor.at + 1 < self.rows.len();
    }

    fn selected(&self) -> Option<&LogLine> {
        self.get(self.rows.get(self.cursor.at)?.number)
    }

    /// The request the selected line is about: its own `id`, or for a warning
    /// without one, that of the same account's line written beside it.
    fn request(&self) -> Option<u64> {
        let number = self.rows.get(self.cursor.at)?.number;
        let line = self.get(number)?;
        let id = |line: &LogLine| line.field("id")?.parse().ok();
        if let Some(own) = id(line) {
            return Some(own);
        }
        if line.level > Level::WARN {
            return None;
        }
        let near = |n: Option<u64>| {
            let other = self.get(n?)?;
            let apart = line
                .at
                .duration_since(other.at)
                .or_else(|_| other.at.duration_since(line.at))
                .ok()?;
            let account = other.field("account")?;
            let same = apart.as_secs() == 0
                && line.fields.iter().any(|(_, value)| value.contains(account));
            same.then(|| id(other)).flatten()
        };
        (1..=4).find_map(|n| near(number.checked_sub(n)).or_else(|| near(Some(number + n))))
    }

    pub(crate) fn key(&mut self, code: KeyCode) -> Option<Ask> {
        if self.cursor.key(code, self.rows.len()) {
            self.moved();
            return None;
        }
        match code {
            KeyCode::Char('/') => return Some(Ask::EditFilter),
            KeyCode::Char('w') => {
                let query = filter::toggled(&self.query, "level:warn");
                self.set_query(&query);
            }
            KeyCode::Char('n') => self.jump(1),
            KeyCode::Char('N') => self.jump(-1),
            KeyCode::Char('x') => {
                let kind = kind_of(self.selected()?);
                if let Some(tally) = self.kinds.get_mut(&kind) {
                    tally.folded = Some(!folded(&kind, tally));
                }
                self.sift();
            }
            KeyCode::Char('a') => {
                // Everything, or back to how it was.
                let all = self.kinds.iter().all(|(k, t)| !folded(k, t));
                for tally in self.kinds.values_mut() {
                    tally.folded = if all { None } else { Some(false) };
                }
                self.sift();
            }
            KeyCode::Char('y') => return Some(Ask::Copy(self.selected()?.text())),
            KeyCode::Enter => {
                return Some(Ask::Request(self.request()?, self.selected()?.at));
            }
            KeyCode::Esc if !self.query.is_empty() => self.set_query(""),
            KeyCode::Esc => return Some(Ask::Home),
            _ => {}
        }
        None
    }

    /// The next warning or error in a direction.
    fn jump(&mut self, by: isize) {
        let mut at = self.cursor.at;
        while let Some(next) = at.checked_add_signed(by).filter(|n| *n < self.rows.len()) {
            at = next;
            if self
                .get(self.rows[at].number)
                .is_some_and(|l| l.level <= Level::WARN)
            {
                self.cursor.at = at;
                break;
            }
        }
        self.moved();
    }

    /// Fold or unfold the `i`th kind of [`Self::busiest`].
    pub(crate) fn toggle_kind(&mut self, i: usize) {
        let Some(kind) = self.busiest().get(i).map(|(k, _, _)| (*k).clone()) else {
            return;
        };
        if let Some(tally) = self.kinds.get_mut(&kind) {
            tally.folded = Some(!folded(&kind, tally));
        }
        self.sift();
    }

    /// The kinds with the most lines: `(kind, lines, folded)`.
    fn busiest(&self) -> Vec<(&LogKind, usize, bool)> {
        let mut kinds: Vec<_> = self
            .kinds
            .iter()
            .filter(|(_, t)| t.lines > 0)
            .map(|(k, t)| (k, t.lines, folded(k, t)))
            .collect();
        kinds.sort_by_key(|(k, n, _)| (std::cmp::Reverse(*n), *k));
        kinds.truncate(6);
        kinds
    }
}

fn level_mark(level: Level) -> Span<'static> {
    match level {
        Level::ERROR => Span::styled(
            "error",
            Style::new().fg(THEME.fail).add_modifier(Modifier::BOLD),
        ),
        Level::WARN => colored("warn", THEME.warn),
        Level::INFO => Span::raw(""),
        Level::DEBUG => muted("debug"),
        Level::TRACE => muted("trace"),
    }
}

/// `llmux::proxy::forward` → `proxy::forward`.
fn source(target: &str) -> &str {
    target.strip_prefix("llmux::").unwrap_or(target)
}

pub(crate) fn draw(frame: &mut Frame, area: Rect, look: &Look, main: &mut MainChrome) {
    let this = &look.screens.logs;
    let shown: usize = this.rows.iter().map(|r| r.len).sum();
    let hidden = this.lines.len().saturating_sub(shown);
    let mut note = vec![muted(format!("{} lines", kit::count(shown as u64)))];
    if hidden > 0 {
        note.push(muted(format!(", {} not shown", kit::count(hidden as u64))));
    }
    if let Some(trouble) = &this.trouble {
        note.push(colored(format!("  {trouble}"), THEME.warn));
    } else if this.held {
        note.push(muted("  holding still, End follows"));
    }
    let body = kit::heading(frame, area, "Logs", note);
    let body = super::draw_filter(frame, body, look, this.query(), EXAMPLES, main);
    let body = draw_kinds(frame, body, look, main);
    if this.rows.is_empty() {
        let text = if this.loading && this.lines.is_empty() {
            "Reading the log…"
        } else if this.lines.is_empty() {
            "The daemon has not logged anything yet."
        } else {
            "Nothing to show. a shows every line."
        };
        kit::put(
            frame.buffer_mut(),
            kit::row(body, 1),
            Line::from(muted(format!(" {text}"))),
        );
        return;
    }
    // The selected line in full, under the list.
    let detail = if body.height >= 16 {
        (body.height / 4).clamp(4, 9)
    } else {
        0
    };
    let list = Rect {
        height: body.height - detail,
        width: body.width.saturating_sub(1),
        ..body
    };
    let table = Columns::fit(
        vec![
            Col::left("", 8, 0),
            Col::left("", 5, 0),
            Col::left("", 20, 1),
            Col::right("", 4, 0),
            Col::left("", 0, 0),
        ],
        list.width.saturating_sub(1),
        30,
    );
    let shifted = Rect {
        x: list.x + 1,
        width: list.width.saturating_sub(1),
        ..list
    };
    let window = this
        .cursor
        .window(this.rows.len(), usize::from(list.height));
    let mut before: Option<&str> = None;
    for (y, i) in window.enumerate() {
        let Some((row, line)) = this
            .rows
            .get(i)
            .and_then(|r| Some((r, this.get(r.number)?)))
        else {
            continue;
        };
        let at = kit::row(list, y as u16);
        let mut message = vec![Span::styled(
            look.text(&line.message),
            if line.level == Level::ERROR {
                Style::new().fg(THEME.fail)
            } else {
                Style::new()
            },
        )];
        for (name, value) in &line.fields {
            // Some messages spell their fields out themselves.
            if !line.message.contains(value.as_str()) || value.is_empty() {
                message.push(muted(format!("  {name} ")));
                message.push(Span::raw(look.text(value)));
            }
        }
        let from = source(&line.target);
        table.row(
            frame.buffer_mut(),
            kit::row(shifted, y as u16),
            vec![
                Line::from(muted(format::clock_hms(line.at, look.ctx.tz_offset))),
                Line::from(level_mark(line.level)),
                Line::from(muted(if before == Some(from) { "" } else { from })),
                Line::from(if row.len > 1 {
                    bold(format!("×{}", row.len))
                } else {
                    Span::raw("")
                }),
                Line::from(message),
            ],
        );
        before = Some(from);
        if i == this.cursor.at {
            kit::select(frame.buffer_mut(), at);
        }
        main.hits.push(at, ClickTarget::ListRow(i));
    }
    super::draw_scrollbar(frame, list, this.cursor.pos(this.rows.len()), main);
    if detail > 0 {
        if let (Some(row), Some(line)) = (this.rows.get(this.cursor.at), this.selected()) {
            let since =
                (row.len > 1).then(|| (row.len, this.get(row.first).map_or(line.at, |l| l.at)));
            draw_line(frame, kit::below(body, list.height + 1), look, line, since);
        }
    }
}

/// The busiest kinds, folded ones quiet. A click folds or unfolds one.
fn draw_kinds(frame: &mut Frame, area: Rect, look: &Look, main: &mut MainChrome) -> Rect {
    let row = kit::row(area, 0);
    let mut spans = vec![Span::raw(" ")];
    let mut x = row.x + 1;
    let mut kinds: Vec<_> = look
        .screens
        .logs
        .busiest()
        .into_iter()
        .enumerate()
        .collect();
    kinds.sort_by_key(|(_, (_, _, folded))| !*folded);
    let mut group = None;
    for (i, (kind, lines, folded)) in kinds {
        let name = if kind.1.is_empty() {
            source(&kind.0).to_string()
        } else {
            kind.1.trim_end_matches(':').to_string()
        };
        let text = look.text(&format!("{name} {}", kit::count(lines as u64)));
        let width = twolab_tui::text::width(&text) as u16;
        // The name of the group comes with its first kind, or not at all.
        let label = match (group == Some(folded), folded) {
            (true, _) => "",
            (false, true) => "hidden  ",
            (false, false) => "shown  ",
        };
        if x + label.len() as u16 + width > row.right() {
            break;
        }
        group = Some(folded);
        x += label.len() as u16;
        spans.push(muted(label));
        spans.push(if folded { muted(text) } else { Span::raw(text) });
        spans.push(Span::raw("   "));
        main.hits
            .push(Rect::new(x, row.y, width, 1), ClickTarget::LogKind(i));
        x += width + 3;
    }
    kit::put(frame.buffer_mut(), row, Line::from(spans));
    kit::below(area, 1)
}

/// One line with nothing cut: the message, then its values.
fn draw_line(
    frame: &mut Frame,
    area: Rect,
    look: &Look,
    line: &LogLine,
    since: Option<(usize, SystemTime)>,
) {
    let mut head = vec![
        muted(format!(
            "{} {}  ",
            format::month_day(line.at, look.ctx.tz_offset),
            format::clock_hms(line.at, look.ctx.tz_offset)
        )),
        muted(source(&line.target).to_string()),
        Span::raw("  "),
        level_mark(line.level),
    ];
    if let Some((times, first)) = since {
        head.push(Span::raw(format!(
            "  {times} times since {}",
            format::clock_hms(first, look.ctx.tz_offset)
        )));
    }
    if look.screens.logs.request().is_some() {
        head.push(muted("  Enter opens the request"));
    }
    let mut values = Vec::new();
    for (name, value) in &line.fields {
        values.push(muted(format!("{name} ")));
        values.push(Span::raw(look.text(value)));
        values.push(Span::raw("   "));
    }
    let lines = vec![
        Line::from(head),
        Line::from(bold(look.text(&line.message))),
        Line::from(values),
    ];
    let area = Rect {
        x: area.x + 1,
        width: area.width.saturating_sub(2),
        ..area
    };
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), area);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dashboard::LogLineDoc;
    use std::time::{Duration, UNIX_EPOCH};

    fn line(secs: u64, level: Level, message: &str, id: Option<u64>) -> LogLine {
        LogLine {
            level,
            at: UNIX_EPOCH + Duration::from_secs(secs),
            target: "llmux::proxy::forward".into(),
            message: message.into(),
            fields: id
                .map(|id| vec![("id".to_string(), id.to_string())])
                .unwrap_or_default(),
        }
    }

    fn page(pid: u32, from: u64, lines: &[LogLine]) -> LogPageDoc {
        LogPageDoc {
            pid,
            started_ms: 7,
            next: from + lines.len() as u64,
            lines: lines
                .iter()
                .enumerate()
                .map(|(i, l)| LogLineDoc {
                    seq: Some(from + i as u64),
                    ..LogLineDoc::from(l)
                })
                .collect(),
        }
    }

    fn shown(logs: &Logs) -> Vec<String> {
        logs.rows
            .iter()
            .filter_map(|r| logs.get(r.number))
            .map(|l| l.message.clone())
            .collect()
    }

    fn busy() -> Logs {
        let mut logs = Logs::default();
        logs.page(page(
            7,
            0,
            &[
                line(1, Level::INFO, "routing: model=a -> group=b", Some(1)),
                line(2, Level::WARN, "login refused", None),
                line(3, Level::INFO, "request finished", Some(1)),
                line(4, Level::INFO, "account switched", None),
                line(5, Level::ERROR, "poll failed", None),
            ],
        ));
        logs
    }

    /// A kind is the words before the first value.
    #[test]
    fn a_kind_is_named_by_the_words_before_a_value() {
        let kind = |message| kind_of(&line(1, Level::WARN, message, None)).1;
        assert_eq!(
            kind("upstream 5xx; closing client connection"),
            "upstream 5xx; closing client connection"
        );
        assert_eq!(kind("routing: model=opus -> account=a"), "routing:");
        assert_eq!(kind("swept in 12 ms"), "swept in");
    }

    #[test]
    fn a_line_per_request_is_folded_until_asked_for() {
        let mut logs = busy();
        assert_eq!(
            shown(&logs),
            vec!["login refused", "account switched", "poll failed"]
        );
        logs.key(KeyCode::Char('a'));
        assert_eq!(logs.len(), 5);
        logs.key(KeyCode::Char('a'));
        assert_eq!(logs.len(), 3, "and back");
        logs.cursor.at = 1;
        logs.key(KeyCode::Char('x'));
        assert_eq!(shown(&logs), vec!["login refused", "poll failed"]);
    }

    #[test]
    fn a_filter_looks_into_folded_lines_and_levels_mean_or_worse() {
        let mut logs = busy();
        logs.set_query("id:1");
        assert_eq!(logs.len(), 2);
        logs.set_query("level:warn");
        assert_eq!(shown(&logs), vec!["login refused", "poll failed"]);
        logs.set_query("level:error");
        assert_eq!(shown(&logs), vec!["poll failed"]);
        logs.set_query("from:forward switched");
        assert_eq!(shown(&logs), vec!["account switched"]);
    }

    /// Codex requests of Claude Code each write a warning about what was
    /// left out: `w` shows the warnings between them.
    #[test]
    fn a_level_alone_does_not_unfold_routine_warnings() {
        let mut logs = Logs::default();
        let text = "compatibility: serving a lossy request";
        let lines = [
            line(1, Level::WARN, text, Some(1)),
            line(2, Level::WARN, "poll failed", None),
            line(3, Level::INFO, "account switched", None),
        ];
        logs.page(page(1, 0, &lines));
        assert_eq!(shown(&logs), ["poll failed", "account switched"]);
        logs.set_query("level:warn");
        assert_eq!(shown(&logs), ["poll failed"]);
        logs.set_query("-level:error");
        assert_eq!(shown(&logs), ["poll failed", "account switched"]);
        logs.set_query("level:warn lossy");
        assert_eq!(shown(&logs), [text]);
    }

    #[test]
    fn it_follows_the_newest_line_until_moved_away() {
        let mut logs = busy();
        assert_eq!(logs.cursor.at, 2);
        logs.page(page(7, 5, &[line(6, Level::INFO, "six", None)]));
        assert_eq!(logs.cursor.at, 3, "following");
        logs.key(KeyCode::Up);
        logs.page(page(7, 6, &[line(7, Level::INFO, "seven", None)]));
        assert_eq!(logs.cursor.at, 2, "held");
        logs.key(KeyCode::End);
        logs.page(page(7, 7, &[line(8, Level::INFO, "eight", None)]));
        assert_eq!(logs.cursor.at, 5, "following again");
    }

    #[test]
    fn a_restarted_daemon_is_asked_from_its_first_line() {
        let mut logs = busy();
        assert_eq!(logs.after, Some(5));
        logs.page(page(8, 0, &[]));
        assert_eq!(logs.after, None, "ask again, from the start");
        logs.page(page(8, 0, &[line(9, Level::INFO, "started", None)]));
        assert_eq!(logs.after, Some(1));
        assert_eq!(shown(&logs).last().map(String::as_str), Some("started"));
    }

    #[test]
    fn the_file_gives_what_came_before_and_nothing_twice() {
        let mut logs = busy();
        logs.before(vec![
            line(0, Level::WARN, "before the restart", None),
            line(2, Level::WARN, "login refused", None),
        ]);
        assert_eq!(
            shown(&logs),
            vec![
                "before the restart",
                "login refused",
                "account switched",
                "poll failed"
            ]
        );
    }

    #[test]
    fn n_goes_from_trouble_to_trouble_and_enter_to_the_request() {
        let mut logs = busy();
        logs.key(KeyCode::Char('a'));
        logs.cursor.at = 0;
        logs.key(KeyCode::Char('n'));
        assert_eq!(logs.cursor.at, 1);
        logs.key(KeyCode::Char('n'));
        assert_eq!(logs.cursor.at, 4);
        logs.key(KeyCode::Char('n'));
        assert_eq!(logs.cursor.at, 4, "the last one");
        logs.key(KeyCode::Char('N'));
        assert_eq!(logs.cursor.at, 1);
        assert_eq!(logs.key(KeyCode::Enter), None, "it is about no request");
        logs.cursor.at = 2;
        assert_eq!(
            logs.key(KeyCode::Enter),
            Some(Ask::Request(1, UNIX_EPOCH + Duration::from_secs(3)))
        );
    }

    /// The error's own words come on a line without the request's number:
    /// the line beside it has it, when it is about the same account.
    #[test]
    fn an_error_without_a_number_opens_the_request_beside_it() {
        let mut logs = Logs::default();
        let mut failed = line(5, Level::WARN, "upstream failed; closing", Some(7));
        failed.fields.push(("account".into(), "claude:a".into()));
        let mut words = line(5, Level::WARN, "proxy error", None);
        words
            .fields
            .push(("error".into(), "529 from claude:a: Overloaded".into()));
        let mut other = line(5, Level::WARN, "proxy error", None);
        other
            .fields
            .push(("error".into(), "529 from claude:b: Overloaded".into()));
        logs.page(page(1, 0, &[words, failed, other]));
        assert_eq!(logs.len(), 3);
        logs.cursor.at = 0;
        assert_eq!(logs.request(), Some(7));
        logs.cursor.at = 2;
        assert_eq!(logs.request(), None, "another account's");
    }

    /// One failure is one row, and a failure told of only once is kept.
    #[test]
    fn a_failure_that_was_just_told_is_folded() {
        let with = |mut line: LogLine, name: &str, value: &str| {
            line.fields.push((name.into(), value.into()));
            line
        };
        let warned = |message: &str, error: &str| {
            let line = with(line(1, Level::WARN, message, None), "account", "claude:a");
            with(line, "error", error)
        };
        let noted = |secs, who: &str| {
            let text = format!("transient error on {who}: no answer");
            with(line(secs, Level::WARN, "proxy error", None), "error", &text)
        };
        let of = |lines: &[LogLine]| {
            let mut logs = Logs::default();
            logs.page(page(1, 0, lines));
            logs
        };
        let mut logs = of(&[
            warned("transient", "no answer"),
            noted(1, "claude:a"),
            noted(1, "claude:ab"),
            noted(9, "claude:a"),
        ]);
        assert_eq!(shown(&logs), ["transient", "proxy error", "proxy error"]);
        logs.set_query("said");
        assert_eq!(shown(&logs), [SAID], "a filter still finds it");

        // However many lines a burst puts between the two.
        let mut burst = vec![warned("transient", "no answer")];
        burst.extend((0..20).map(|n| line(1, Level::INFO, "request finished", Some(n))));
        burst.push(noted(1, "claude:a"));
        assert_eq!(shown(&of(&burst)), ["transient"]);

        // Another warning about the account says nothing of this failure.
        let quota = warned("usage poll failed", "429 Too Many Requests");
        let low = with(line(1, Level::WARN, "low", None), "account", "claude:a");
        let logs = of(&[quota, low, noted(1, "claude:a")]);
        assert_eq!(shown(&logs), ["usage poll failed", "low", "proxy error"]);
    }

    /// Lines the daemon dropped before they were asked for leave a row.
    #[test]
    fn a_gap_in_the_numbers_is_told() {
        let mut logs = Logs::default();
        logs.page(page(1, 0, &[line(1, Level::WARN, "a", None)]));
        logs.page(page(1, 41, &[line(9, Level::WARN, "b", None)]));
        assert_eq!(shown(&logs), ["a", "40 lines are no longer kept", "b"]);
    }

    /// A daemon that was restarted is asked from its first line on, also
    /// when it got the old one's pid.
    #[test]
    fn a_restarted_daemon_is_read_from_its_start() {
        let old = [
            line(1, Level::WARN, "a", None),
            line(2, Level::WARN, "b", None),
        ];
        for (pid, started_ms) in [(2, 7), (1, 8)] {
            let mut logs = Logs::default();
            logs.page(page(1, 0, &old));
            assert_eq!(logs.after, Some(2));
            logs.page(LogPageDoc {
                started_ms,
                ..page(pid, 2, &old)
            });
            assert_eq!(logs.after, None, "{pid} {started_ms}");
        }
    }

    /// Lines written in one millisecond are all kept, also when a page ends
    /// between them.
    #[test]
    fn a_line_of_the_same_millisecond_on_the_next_page_is_kept() {
        let mut logs = Logs::default();
        logs.page(page(1, 0, &[line(5, Level::WARN, "first of two", None)]));
        logs.page(page(1, 1, &[line(5, Level::WARN, "second of two", None)]));
        assert_eq!(shown(&logs), ["first of two", "second of two"]);
    }

    #[test]
    fn the_same_line_again_is_one_row_that_says_how_often() {
        let mut logs = Logs::default();
        let retry = |secs, id| line(secs, Level::WARN, "retrying", Some(id));
        logs.page(page(
            7,
            0,
            &[
                retry(1, 10),
                retry(2, 11),
                retry(3, 12),
                line(4, Level::INFO, "account switched", None),
                retry(5, 13),
                retry(500, 14),
            ],
        ));
        let lens = |logs: &Logs| logs.rows.iter().map(|r| r.len).collect::<Vec<_>>();
        assert_eq!(
            lens(&logs),
            vec![3, 1, 1, 1],
            "minutes later it is news again"
        );
        logs.set_query("retrying");
        assert_eq!(
            lens(&logs),
            vec![4, 1],
            "the line between them is out of sight"
        );
        logs.set_query("id:12");
        assert_eq!(lens(&logs), vec![1], "each can still be found");
    }

    #[test]
    fn lines_that_differ_in_their_values_are_one_kind() {
        let words = |m: &str| kind_of(&line(1, Level::INFO, m, None)).1;
        assert_eq!(words("routing: model=x -> group=y"), "routing:");
        assert_eq!(words("retry 3 of 5"), "retry");
        assert_eq!(words("request finished"), "request finished");
    }
}
