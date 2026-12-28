//! Usage: what was spent, when, and on what. Columns over time on top; under
//! them the same stretch split by model, provider, account or client key.

use crossterm::event::KeyCode;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::Frame;

use super::kit::{self, bold, colored, muted, Bar, Col, Columns, Cost, Cursor, Stack};
use super::{provider_name, Look};
use crate::dashboard::UsageStatDoc;
use crate::tui::activity::{StatsWindow, UsageGran};
use crate::tui::format;
use crate::tui::ui::{self, ClickTarget, MainChrome, PARTS, REST, THEME};
use crate::tui::view::DashboardView;
use crate::tui::MissingCounts;

/// What the table splits the stretch by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum By {
    #[default]
    Model,
    Provider,
    Account,
    Key,
}

impl By {
    pub(crate) const ALL: [By; 4] = [By::Model, By::Provider, By::Account, By::Key];

    fn name(self) -> &'static str {
        match self {
            By::Model => "by model",
            By::Provider => "by provider",
            By::Account => "by account",
            By::Key => "by client key",
        }
    }

    fn next(self) -> By {
        match self {
            By::Model => By::Provider,
            By::Provider => By::Account,
            By::Account => By::Key,
            By::Key => By::Model,
        }
    }
}

/// What the columns and the table's order count.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Measure {
    #[default]
    Cost,
    Tokens,
    Requests,
}

impl Measure {
    fn next(self) -> Measure {
        match self {
            Measure::Cost => Measure::Tokens,
            Measure::Tokens => Measure::Requests,
            Measure::Requests => Measure::Cost,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Measure::Cost => "Cost",
            Measure::Tokens => "Tokens",
            Measure::Requests => "Requests",
        }
    }

    fn show(self, value: f64) -> String {
        match self {
            Measure::Cost => kit::money(value),
            Measure::Tokens => format::human_count(value as u64),
            Measure::Requests => kit::count(value as u64),
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct Usage {
    pub by: By,
    pub gran: UsageGran,
    pub measure: Measure,
    /// The column looked at; `None` = all of them together.
    pub picked: Option<u64>,
    pub cursor: Cursor,
    pub window: StatsWindow,
}

/// Sums of one row: a model, a provider, a whole column.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Sum {
    pub requests: u64,
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub missing: MissingCounts,
    pub cost: Cost,
}

impl Sum {
    fn add(&mut self, r: &UsageStatDoc) {
        self.requests = self.requests.saturating_add(r.requests);
        self.input = self.input.saturating_add(r.tokens_in);
        self.output = self.output.saturating_add(r.tokens_out);
        self.cache_read = self.cache_read.saturating_add(r.cache_read);
        self.cache_write = self.cache_write.saturating_add(r.cache_creation);
        self.missing = self.missing.union(r.missing);
        self.cost.add(r.cost_usd, r.priced, r.group_rate);
    }

    pub(crate) fn tokens(&self) -> u64 {
        self.input
            .saturating_add(self.output)
            .saturating_add(self.cache_read)
            .saturating_add(self.cache_write)
    }

    fn measure(&self, by: Measure) -> f64 {
        match by {
            Measure::Cost => self.cost.usd,
            Measure::Tokens => self.tokens() as f64,
            Measure::Requests => self.requests as f64,
        }
    }
}

/// One hour, day or month.
#[derive(Debug, Clone)]
pub(crate) struct Bucket<'a> {
    pub id: u64,
    pub label: &'a str,
    pub rows: Vec<&'a UsageStatDoc>,
}

impl Bucket<'_> {
    pub(crate) fn sum(&self) -> Sum {
        let mut sum = Sum::default();
        self.rows.iter().for_each(|r| sum.add(r));
        sum
    }
}

/// The latest `n` buckets of a granularity, oldest first, quiet ones
/// included: a day without a request is a gap, not a missing day.
pub(crate) fn buckets(view: &DashboardView, gran: UsageGran, n: usize) -> Vec<Bucket<'_>> {
    let rows = || view.usage_stats.iter().filter(|r| r.gran == gran.tag());
    let (Some(first), Some(last)) = (
        rows().map(|r| r.bucket).min(),
        rows().map(|r| r.bucket).max(),
    ) else {
        return Vec::new();
    };
    let first = first.max((last + 1).saturating_sub(n as u64));
    let mut all: Vec<Bucket> = (first..=last)
        .map(|id| Bucket {
            id,
            label: "",
            rows: Vec::new(),
        })
        .collect();
    for r in rows().filter(|r| r.bucket >= first) {
        let bucket = &mut all[(r.bucket - first) as usize];
        bucket.label = &r.label;
        bucket.rows.push(r);
    }
    all
}

/// Wider than this, names and their numbers drift apart.
const TABLE: u16 = 136;

/// How many columns of a granularity are shown at most.
fn span(gran: UsageGran) -> usize {
    match gran {
        UsageGran::Hour => 48,
        UsageGran::Day => 31,
        UsageGran::Month => 12,
    }
}

fn unit(gran: UsageGran) -> &'static str {
    match gran {
        UsageGran::Hour => "hour",
        UsageGran::Day => "day",
        UsageGran::Month => "month",
    }
}

type Name = (String, String);

/// The rows of the table: every model or provider of `buckets`, largest
/// first, with its colour.
fn parts(buckets: &[Bucket], by: By, measure: Measure) -> Vec<(Name, Sum, Color)> {
    let mut sums: std::collections::BTreeMap<Name, Sum> = Default::default();
    for r in buckets.iter().flat_map(|b| &b.rows) {
        sums.entry(name_of(r, by)).or_default().add(r);
    }
    let mut parts: Vec<(Name, Sum, Color)> = sums
        .into_iter()
        .map(|(name, sum)| (name, sum, REST))
        .collect();
    parts.sort_by(|a, b| {
        b.1.measure(measure)
            .total_cmp(&a.1.measure(measure))
            .then_with(|| b.1.tokens().cmp(&a.1.tokens()))
            .then_with(|| a.0.cmp(&b.0))
    });
    for (i, (name, _, color)) in parts.iter_mut().enumerate() {
        *color = match by {
            By::Provider => ui::group_color(Some(&name.0)).fg.unwrap_or(REST),
            _ => PARTS.get(i).copied().unwrap_or(REST),
        };
    }
    parts
}

fn name_of(r: &UsageStatDoc, by: By) -> Name {
    match by {
        By::Provider => (r.group.clone(), String::new()),
        _ => (r.group.clone(), r.model.clone()),
    }
}

impl Usage {
    /// The buckets on screen and the ones the table adds up.
    fn stretch<'a>(&self, view: &'a DashboardView) -> (Vec<Bucket<'a>>, Vec<Bucket<'a>>) {
        let all = buckets(view, self.gran, span(self.gran));
        let picked = match self.picked {
            Some(id) => all.iter().filter(|b| b.id == id).cloned().collect(),
            None => all.clone(),
        };
        (all, picked)
    }

    fn rows(&self, view: &DashboardView) -> usize {
        match self.by {
            By::Account => accounts(view, self.window).len(),
            By::Key => 0,
            _ => parts(&self.stretch(view).1, self.by, self.measure).len(),
        }
    }

    /// `true` = back to Home. The client-key table answers its own keys
    /// before this.
    pub(crate) fn key(&mut self, code: KeyCode, view: Option<&DashboardView>) -> bool {
        let rows = view.map_or(0, |v| self.rows(v));
        if self.cursor.key(code, rows) {
            return false;
        }
        match code {
            KeyCode::Char('s') => self.set_by(self.by.next()),
            KeyCode::Char('g') => {
                self.gran = self.gran.next();
                self.picked = None;
                self.cursor = Cursor::default();
            }
            KeyCode::Char('m') => self.measure = self.measure.next(),
            KeyCode::Char('w') if self.by == By::Account => self.window = self.window.next(),
            KeyCode::Left | KeyCode::Char('h') => self.pick(view, -1),
            KeyCode::Right | KeyCode::Char('l') => self.pick(view, 1),
            KeyCode::Esc if self.picked.is_some() => self.picked = None,
            KeyCode::Esc => return true,
            _ => {}
        }
        false
    }

    pub(crate) fn set_by(&mut self, by: By) {
        self.by = by;
        self.cursor = Cursor::default();
    }

    /// Look at the column `by` places along; past the last one lies "all".
    fn pick(&mut self, view: Option<&DashboardView>, by: i64) {
        let Some(all) = view.map(|v| buckets(v, self.gran, span(self.gran))) else {
            return;
        };
        let (Some(first), Some(last)) = (all.first(), all.last()) else {
            return;
        };
        self.picked = match self.picked {
            None if by < 0 => Some(last.id),
            None => Some(first.id),
            Some(id) => id
                .checked_add_signed(by)
                .filter(|id| (first.id..=last.id).contains(id)),
        };
    }
}

/// One account's tokens in the last 24 or 72 hours, and its models'.
struct AccountRow {
    group: String,
    name: String,
    requests: u64,
    failed: u64,
    input: u64,
    output: u64,
    cached: u64,
    tokens: u64,
    models: Vec<(String, u64)>,
}

fn accounts(view: &DashboardView, window: StatsWindow) -> Vec<AccountRow> {
    let mut rows: Vec<AccountRow> = Vec::new();
    let cells = view
        .windowed
        .iter()
        .find(|w| w.window == window.label())
        .map(|w| w.cells.as_slice())
        .unwrap_or_default();
    for c in cells {
        let row = match rows.iter_mut().find(|r| r.name == c.account) {
            Some(row) => row,
            None => {
                rows.push(AccountRow {
                    group: c.group.clone(),
                    name: c.account.clone(),
                    requests: 0,
                    failed: 0,
                    input: 0,
                    output: 0,
                    cached: 0,
                    tokens: 0,
                    models: Vec::new(),
                });
                match rows.last_mut() {
                    Some(row) => row,
                    None => continue,
                }
            }
        };
        row.requests += c.requests;
        row.failed += c.errors;
        row.input += c.tokens_in;
        row.output += c.tokens_out;
        row.cached += c.cache_read;
        row.tokens += c.tokens;
        row.models.push((c.model.clone(), c.tokens));
    }
    rows.sort_by(|a, b| b.tokens.cmp(&a.tokens).then_with(|| a.name.cmp(&b.name)));
    for row in &mut rows {
        row.models.sort_by_key(|(_, t)| std::cmp::Reverse(*t));
    }
    rows
}

// --- drawing ---------------------------------------------------------------

pub(crate) fn draw(frame: &mut Frame, area: Rect, look: &Look, main: &mut MainChrome) {
    let this = &look.screens.usage;
    if this.by == By::Key {
        let body = draw_views(frame, area, look, main);
        return super::keys::draw(frame, body, look, main);
    }
    let (all, picked) = this.stretch(look.view);
    let chart = if area.height >= 24 {
        (area.height / 3).clamp(9, 16)
    } else {
        0
    };
    let parts = parts(&picked, this.by, this.measure);
    if chart > 0 {
        // Coloured by the whole stretch, so a column keeps its colours when
        // it is picked.
        let whole = match this.by {
            By::Account => self::parts(&all, By::Provider, this.measure),
            by => self::parts(&all, by, this.measure),
        };
        draw_chart(
            frame,
            Rect {
                height: chart,
                ..area
            },
            look,
            &all,
            &whole,
            main,
        );
    }
    let body = kit::below(area, if chart > 0 { chart + 1 } else { 0 });
    let body = draw_views(frame, body, look, main);
    if this.by == By::Account {
        return draw_accounts(frame, body, look, main);
    }
    if parts.is_empty() {
        let text = if look.view.usage_stats.is_empty() {
            "Nothing yet. Start a client with `llmux run`."
        } else {
            "Nothing in this stretch. g changes hours, days and months."
        };
        kit::put(
            frame.buffer_mut(),
            kit::row(body, 1),
            Line::from(muted(format!(" {text}"))),
        );
        return;
    }
    let (list, detail) = if body.width >= 150 && this.by == By::Model {
        kit::columns(body, (body.width - 56).min(TABLE), 3)
    } else {
        (body, Rect::default())
    };
    draw_parts(frame, list, look, &parts, main);
    if detail.width > 0 {
        if let Some((name, _, _)) = parts.get(this.cursor.at.min(parts.len() - 1)) {
            draw_model(frame, detail, look, name);
        }
    }
}

/// The heading of the table: what it covers and the ways to split it.
fn draw_views(frame: &mut Frame, area: Rect, look: &Look, main: &mut MainChrome) -> Rect {
    let this = &look.screens.usage;
    let title = match (this.by, this.picked) {
        (By::Key, _) => String::new(),
        (By::Account, _) => match this.window {
            StatsWindow::Day => "Last 24 hours".into(),
            StatsWindow::ThreeDay => "Last 72 hours".into(),
        },
        (_, Some(id)) => buckets(look.view, this.gran, span(this.gran))
            .iter()
            .find(|b| b.id == id)
            .map(|b| b.label.to_string())
            .filter(|l| !l.is_empty())
            .unwrap_or_else(|| format!("That {}", unit(this.gran))),
        (_, None) => format!("Last {} {}s", span(this.gran), unit(this.gran)),
    };
    let row = kit::row(area, 0);
    let mut spans = vec![Span::raw(" ")];
    if !title.is_empty() {
        spans.push(bold(title));
        spans.push(Span::raw("  "));
    }
    let mut x = row.x + twolab_tui::text::spans_width(&spans) as u16;
    for by in By::ALL {
        let name = by.name();
        let width = name.len() as u16;
        spans.push(if by == this.by {
            Span::styled(name, Style::new().add_modifier(Modifier::UNDERLINED))
        } else {
            muted(name)
        });
        spans.push(Span::raw("  "));
        if x + width <= row.right() {
            main.hits
                .push(Rect::new(x, row.y, width, 1), ClickTarget::UsageBy(by));
        }
        x += width + 2;
    }
    kit::put(frame.buffer_mut(), row, Line::from(spans));
    kit::below(area, 1)
}

fn draw_chart(
    frame: &mut Frame,
    area: Rect,
    look: &Look,
    all: &[Bucket],
    parts: &[(Name, Sum, Color)],
    main: &mut MainChrome,
) {
    let this = &look.screens.usage;
    let by = match this.by {
        By::Account => By::Provider,
        by => by,
    };
    let sums: Vec<Sum> = all.iter().map(Bucket::sum).collect();
    let picked = this
        .picked
        .and_then(|id| all.iter().position(|b| b.id == id));
    let mut total = Sum::default();
    for b in all {
        b.rows.iter().for_each(|r| total.add(r));
    }
    let shown = picked.map_or(&total, |i| &sums[i]);
    let value = match this.measure {
        Measure::Cost => shown.cost.text(),
        m => m.show(shown.measure(m)),
    };
    let mut note = vec![bold(value), Span::raw("  ")];
    note.push(muted(match picked {
        Some(i) if !all[i].label.is_empty() => format!("on {}", all[i].label),
        Some(_) => "nothing that day".into(),
        None => format!("in {} {}s", all.len(), unit(this.gran)),
    }));
    if this.measure == Measure::Cost {
        note.push(muted(format!(
            "  {}, not a bill",
            look.view.data_quality.cost
        )));
    }
    let title = format!("{} per {}", this.measure.name(), unit(this.gran));
    let body = kit::heading(frame, area, &title, note);
    if all.is_empty() || body.height < 3 {
        return;
    }
    let max = sums
        .iter()
        .map(|s| s.measure(this.measure))
        .fold(0.0, f64::max);
    // The scale: the tallest column's value beside the top.
    let scale = 8u16;
    kit::put_right(
        frame.buffer_mut(),
        Rect {
            width: scale - 1,
            ..kit::row(body, 0)
        },
        Line::from(muted(this.measure.show(max))),
    );
    let plot = Rect {
        x: body.x + scale,
        width: body.width.saturating_sub(scale + 1),
        height: body.height - 1,
        ..body
    };
    let n = all.len() as u16;
    let slot = (plot.width / n.max(1)).clamp(2, 9);
    let (width, gap) = (slot - 1, 1);
    // Narrower than the stretch: the latest columns are the ones shown.
    let fit = usize::from(plot.width / slot).min(all.len());
    let from = all.len() - fit;
    let stacks: Vec<Stack> = all[from..]
        .iter()
        .map(|b| {
            let mut rest = 0.0;
            let mut stack: Stack = parts
                .iter()
                .filter(|(_, _, c)| *c != REST)
                .map(|(name, _, color)| {
                    let mut sum = Sum::default();
                    b.rows
                        .iter()
                        .filter(|r| name_of(r, by) == *name)
                        .for_each(|r| sum.add(r));
                    (sum.measure(this.measure), *color)
                })
                .collect();
            let all: f64 = b.sum().measure(this.measure);
            rest += all - stack.iter().map(|(v, _)| v).sum::<f64>();
            stack.push((rest.max(0.0), REST));
            stack
        })
        .collect();
    let rects = kit::chart(frame, plot, &stacks, max, width, gap);
    // Dates under the columns, as many as fit side by side.
    let labels = Rect {
        y: plot.bottom(),
        height: 1,
        ..plot
    };
    let short = |label: &str| -> String {
        // `2026-12-24` → `12-24`, `12-24 18h` → `18h`, `2026-12` stays.
        match this.gran {
            UsageGran::Day => label.get(5..).unwrap_or(label).to_string(),
            UsageGran::Hour => label.rsplit(' ').next().unwrap_or(label).to_string(),
            UsageGran::Month => label.to_string(),
        }
    };
    let widest = all.iter().map(|b| short(b.label).len()).max().unwrap_or(0) as u16;
    let every = usize::from((widest + 2).div_ceil(slot)).max(1);
    for (i, rect) in rects.iter().enumerate() {
        let bucket = &all[from + i];
        let is_picked = Some(from + i) == picked;
        // Counted from the right: today always has its date.
        if is_picked || (picked.is_none() && (rects.len() - 1 - i).is_multiple_of(every)) {
            let text = short(bucket.label);
            let w = (text.len() as u16).min(labels.width);
            let x = rect.x.min(labels.right().saturating_sub(w));
            let span = if is_picked {
                Span::styled(text, Style::new().add_modifier(Modifier::REVERSED))
            } else {
                muted(text)
            };
            kit::put(
                frame.buffer_mut(),
                Rect {
                    x,
                    width: w,
                    ..labels
                },
                Line::from(span),
            );
        }
        main.hits.push(
            Rect {
                height: rect.height + 1,
                ..*rect
            },
            ClickTarget::Bucket(bucket.id),
        );
    }
}

/// Never `0%` for something that was used.
fn share_text(share: f64) -> String {
    if share > 0.0 && share < 0.005 {
        "<1%".into()
    } else {
        format::percent(share)
    }
}

fn draw_parts(
    frame: &mut Frame,
    area: Rect,
    look: &Look,
    parts: &[(Name, Sum, Color)],
    main: &mut MainChrome,
) {
    let this = &look.screens.usage;
    let inner = Rect {
        width: area.width.min(TABLE).saturating_sub(1),
        ..area
    };
    let table = Columns::fit(
        vec![
            Col::left("", 1, 0),
            Col::left("", 0, 0),
            Col::left("share", 16, 5),
            Col::right("cost", 10, 0),
            Col::right("requests", 9, 1),
            Col::right("new input", 9, 3),
            Col::right("output", 7, 2),
            Col::right("from cache", 10, 4),
            Col::right("into cache", 10, 6),
        ],
        inner.width,
        20,
    );
    table.head(frame.buffer_mut(), kit::row(inner, 0));
    let mut total = Sum::default();
    for (_, sum, _) in parts {
        total.requests += sum.requests;
        total.input += sum.input;
        total.output += sum.output;
        total.cache_read += sum.cache_read;
        total.cache_write += sum.cache_write;
        total.missing = total.missing.union(sum.missing);
        total.cost.merge(sum.cost);
    }
    let numbers = |sum: &Sum| {
        [
            Line::from(sum.cost.text()),
            Line::from(kit::count(sum.requests)),
            Line::from(kit::tokens(sum.input, sum.missing.input)),
            Line::from(kit::tokens(sum.output, sum.missing.output)),
            Line::from(format::human_count(sum.cache_read)),
            Line::from(format::human_count(sum.cache_write)),
        ]
    };
    let mut row = vec![
        Line::default(),
        Line::from(bold("together")),
        Line::default(),
    ];
    row.extend(numbers(&total));
    table.row(frame.buffer_mut(), kit::row(inner, 1), row);
    let rows = kit::below(inner, 2);
    let whole = total.measure(this.measure);
    let window = this.cursor.window(parts.len(), usize::from(rows.height));
    for (y, i) in window.enumerate() {
        let ((group, model), sum, color) = &parts[i];
        let name = if model.is_empty() {
            Line::from(colored(provider_name(group).to_string(), *color))
        } else {
            // Its square says which part of the columns it is; the colour of
            // its provider beside it would only confuse the two.
            let mut line = Line::from(ui::abbrev_model(Some(group), model).to_string());
            if table.slot(1).is_some_and(|(_, w)| w >= 34) {
                line.spans
                    .push(muted(format!("  {}", provider_name(group))));
            }
            line
        };
        let share = if whole > 0.0 {
            sum.measure(this.measure) / whole
        } else {
            0.0
        };
        let mut bar = kit::bar_spans(
            Bar {
                share,
                even: None,
                color: *color,
            },
            10,
        );
        bar.push(muted(format!("{:>5}", share_text(share))));
        let mut row = vec![Line::from(colored("■", *color)), name, Line::from(bar)];
        row.extend(numbers(sum));
        let at = kit::row(rows, y as u16);
        table.row(frame.buffer_mut(), at, row);
        if i == this.cursor.at {
            kit::select(frame.buffer_mut(), at);
        }
        main.hits.push(at, ClickTarget::ListRow(i));
    }
    super::draw_scrollbar(frame, rows, this.cursor.pos(parts.len()), main);
}

/// One model over its whole recorded life: who served it, at which effort.
fn draw_model(frame: &mut Frame, area: Rect, look: &Look, (group, model): &Name) {
    let Some(m) = look
        .view
        .model_usage
        .iter()
        .find(|m| m.group == *group && m.model == *model)
    else {
        return;
    };
    let mut lines = vec![Line::from(vec![
        bold(model.clone()),
        muted("  since records began"),
    ])];
    let fact = |label: &str, value: String| {
        Line::from(vec![muted(format!("{label:<12}")), Span::raw(value)])
    };
    let last = look
        .ctx
        .now
        .duration_since(std::time::UNIX_EPOCH + std::time::Duration::from_millis(m.last_used_ms))
        .unwrap_or_default();
    lines.push(fact(
        "requests",
        format!(
            "{}, {} failed",
            kit::count(m.requests),
            kit::count(m.errors)
        ),
    ));
    if m.in_flight > 0 {
        lines.push(fact("running now", m.in_flight.to_string()));
    }
    lines.push(fact(
        "last used",
        format!("{} ago", super::pace::span(last)),
    ));
    lines.push(fact(
        "tokens",
        format!(
            "{} in, {} out",
            kit::tokens(m.tokens_in, m.missing.input),
            kit::tokens(m.tokens_out, m.missing.output)
        ),
    ));
    let count = |n: Option<u64>| n.map_or_else(|| "unknown".into(), format::human_count);
    lines.push(fact(
        "cache",
        format!(
            "{} read, {} written",
            count(m.cache_read),
            count(m.cache_creation)
        ),
    ));
    let cost = ui::model_cost(m);
    lines.push(fact("cost", cost.text()));
    // Token counts ask the model nothing, and what other models' requests
    // ran on this one is no request of its own.
    let answers = m.requests.saturating_sub(m.non_inference_requests);
    if answers > 0 && !cost.unknown() {
        let own = Cost {
            usd: (cost.usd - m.sub_cost_usd).max(0.0) / answers as f64,
            ..cost
        };
        lines.push(fact(
            "a request",
            format!(
                "{}, {} tokens",
                own.text(),
                format::human_count(ui::model_total(m) / answers)
            ),
        ));
    }
    let list = |lines: &mut Vec<Line<'static>>, title: &str, rows: Vec<(String, u64)>| {
        if rows.is_empty() {
            return;
        }
        lines.push(Line::default());
        lines.push(Line::from(muted(title.to_string())));
        for (name, n) in rows.into_iter().take(8) {
            lines.push(Line::from(vec![
                Span::raw(format!("{:>10}  ", kit::count(n))),
                Span::raw(name),
            ]));
        }
    };
    let mut accounts: Vec<(String, u64)> = m
        .accounts
        .iter()
        .map(|a| (look.account(&a.name), a.requests))
        .collect();
    accounts.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
    list(&mut lines, "requests by account", accounts);
    let named = |rows: &[crate::dashboard::ModelCountDoc]| {
        rows.iter()
            .map(|c| (c.label.clone(), c.requests))
            .collect::<Vec<_>>()
    };
    list(&mut lines, "by effort", named(&m.efforts));
    if m.endpoints.len() > 1 {
        list(&mut lines, "by API", named(&m.endpoints));
    }
    for (y, line) in lines.into_iter().enumerate() {
        kit::put(frame.buffer_mut(), kit::row(area, y as u16), line);
    }
}

fn draw_accounts(frame: &mut Frame, area: Rect, look: &Look, main: &mut MainChrome) {
    let this = &look.screens.usage;
    let accounts = accounts(look.view, this.window);
    let inner = Rect {
        width: area.width.min(TABLE).saturating_sub(1),
        ..area
    };
    let table = Columns::fit(
        vec![
            Col::left("", 1, 0),
            Col::left("account", 22, 0),
            Col::left("share", 16, 4),
            Col::right("tokens", 8, 0),
            Col::right("requests", 9, 1),
            Col::right("failed", 7, 2),
            Col::right("new input", 9, 5),
            Col::right("output", 7, 3),
            Col::right("from cache", 10, 6),
            Col::left("models", 0, 7),
        ],
        inner.width,
        24,
    );
    table.head(frame.buffer_mut(), kit::row(inner, 0));
    let rows = kit::below(inner, 1);
    let whole: u64 = accounts.iter().map(|a| a.tokens).sum();
    let window = this.cursor.window(accounts.len(), usize::from(rows.height));
    for (y, i) in window.enumerate() {
        let a = &accounts[i];
        let color = ui::group_color(Some(&a.group)).fg.unwrap_or(REST);
        let share = a.tokens as f64 / whole.max(1) as f64;
        let mut bar = kit::bar_spans(
            Bar {
                share,
                even: None,
                color,
            },
            10,
        );
        bar.push(muted(format!("{:>5}", share_text(share))));
        let models: Vec<String> = a
            .models
            .iter()
            .map(|(m, t)| {
                format!(
                    "{} {}",
                    ui::abbrev_model(Some(&a.group), m),
                    format::percent(*t as f64 / a.tokens.max(1) as f64)
                )
            })
            .collect();
        let at = kit::row(rows, y as u16);
        table.row(
            frame.buffer_mut(),
            at,
            vec![
                Line::from(colored("■", color)),
                Line::from(look.account(&a.name)),
                Line::from(bar),
                Line::from(format::human_count(a.tokens)),
                Line::from(kit::count(a.requests)),
                Line::from(if a.failed > 0 {
                    colored(kit::count(a.failed), THEME.fail)
                } else {
                    Span::raw("")
                }),
                Line::from(format::human_count(a.input)),
                Line::from(format::human_count(a.output)),
                Line::from(format::human_count(a.cached)),
                Line::from(muted(models.join("  "))),
            ],
        );
        if i == this.cursor.at {
            kit::select(frame.buffer_mut(), at);
        }
        main.hits.push(at, ClickTarget::ListRow(i));
    }
    super::draw_scrollbar(frame, rows, this.cursor.pos(accounts.len()), main);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(bucket: u64, model: &str, usd: f64, priced: bool) -> UsageStatDoc {
        UsageStatDoc {
            non_inference_only: false,
            rate_known: None,
            missing: Default::default(),
            group_rate: false,
            gran: "day".into(),
            bucket,
            label: format!("2026-12-{:02}", bucket),
            group: "claude".into(),
            model: model.into(),
            requests: 10,
            tokens_in: 100,
            tokens_out: 50,
            cache_read: 1_000,
            cache_creation: 10,
            cache_creation_extended: 0,
            web_search_requests: 0,
            price_classes: Vec::new(),
            cost_usd: usd,
            priced,
        }
    }

    fn view(rows: Vec<UsageStatDoc>) -> DashboardView {
        let mut view = crate::tui::ui::tests_support::view();
        view.usage_stats = rows;
        view
    }

    #[test]
    fn a_quiet_day_is_a_gap_in_the_row_of_days() {
        let view = view(vec![row(24, "a", 1.0, true), row(21, "a", 2.0, true)]);
        let days = buckets(&view, UsageGran::Day, 31);
        assert_eq!(
            days.iter().map(|b| b.id).collect::<Vec<_>>(),
            vec![21, 22, 23, 24]
        );
        assert_eq!(days[1].sum(), Sum::default());
        assert_eq!(buckets(&view, UsageGran::Day, 2).len(), 2, "the latest two");
        assert!(buckets(&view, UsageGran::Month, 12).is_empty());
    }

    #[test]
    fn the_largest_part_comes_first_and_an_unknown_price_says_so() {
        let view = view(vec![
            row(24, "small", 1.0, true),
            row(24, "large", 9.0, true),
            row(24, "unknown", 0.0, false),
            row(24, "broken", -5.0, true),
        ]);
        let days = buckets(&view, UsageGran::Day, 31);
        let parts = parts(&days, By::Model, Measure::Cost);
        assert_eq!(parts[0].0 .1, "large");
        assert_eq!((parts[0].2, parts[1].2), (PARTS[0], PARTS[1]));
        let unknown = parts.iter().find(|p| p.0 .1 == "unknown").expect("row");
        assert_eq!(unknown.1.cost.text(), "no price", "never $0");
        let together = days[0].sum();
        assert_eq!(
            together.cost.text(),
            "$10.00+",
            "a negative cost takes nothing off"
        );
        let one = self::parts(&days, By::Provider, Measure::Requests);
        assert_eq!((one.len(), one[0].1.requests), (1, 40));
    }

    /// A part of a cost still counts, and the mark stays on every sum it is
    /// in. So does the one of a price borrowed from another model.
    #[test]
    fn a_sum_says_when_it_is_incomplete_or_an_estimate() {
        let mut part = row(24, "part", 0.42, false);
        part.missing.output = true;
        part.tokens_out = 0;
        let mut borrowed = row(24, "borrowed", 2.0, true);
        borrowed.group_rate = true;
        let view = view(vec![row(24, "known", 1.0, true), part, borrowed]);
        let days = buckets(&view, UsageGran::Day, 31);
        let texts: Vec<String> = parts(&days, By::Model, Measure::Cost)
            .iter()
            .map(|(_, sum, _)| sum.cost.text())
            .collect();
        assert_eq!(texts, ["~$2.00", "$1.00", "$0.4200+"]);
        assert_eq!(days[0].sum().cost.text(), "~$3.42+");

        let chrome = crate::tui::ui::tests_support::chrome(crate::tui::Screen::Usage);
        let frame = crate::tui::ui::tests_support::render(&view, &chrome, 160, 40);
        for cell in ["~$3.42+", "$0.4200+", "100+"] {
            assert!(frame.contains(cell), "{cell}:\n{frame}");
        }
        assert!(frame
            .lines()
            .any(|l| l.contains("$0.4200+") && l.contains('—')));
    }

    /// The average is over the requests the model answered: counting tokens
    /// asks it nothing, and what other requests ran on it is not its own.
    #[test]
    fn the_cost_of_a_request_leaves_out_what_is_no_answer() {
        let mut view = view(vec![row(24, "claude-opus-5-5", 9.0, true)]);
        let mut model: crate::dashboard::ModelUsageDoc = serde_json::from_value(
            serde_json::json!({"group": "claude", "model": "claude-opus-5-5", "requests": 5,
                "ok": 5, "errors": 0, "tokens_in": 100, "tokens_out": 100, "last_used_ms": 1,
                "non_inference_requests": 3, "cost_usd": 9.0, "sub_cost_usd": 1.0, "priced": true}),
        )
        .expect("a model row");
        let chrome = crate::tui::ui::tests_support::chrome(crate::tui::Screen::Usage);
        for (priced, each) in [(true, "$4.00, 100 tokens"), (false, "$4.00+, 100 tokens")] {
            model.priced = Some(priced);
            view.model_usage = vec![model.clone()];
            let frame = crate::tui::ui::tests_support::render(&view, &chrome, 200, 50);
            assert!(frame.contains(each), "{each}:\n{frame}");
        }
        model.non_inference_requests = 5;
        view.model_usage = vec![model];
        let frame = crate::tui::ui::tests_support::render(&view, &chrome, 200, 50);
        assert!(!frame.contains("a request"), "it answered none:\n{frame}");
    }

    #[test]
    fn arrows_walk_the_days_and_past_the_last_lies_all() {
        let view = view(vec![row(23, "a", 1.0, true), row(24, "a", 1.0, true)]);
        let mut usage = Usage::default();
        for (key, picked) in [
            (KeyCode::Left, Some(24)),
            (KeyCode::Left, Some(23)),
            (KeyCode::Left, None),
            (KeyCode::Right, Some(23)),
            (KeyCode::Right, Some(24)),
            (KeyCode::Right, None),
        ] {
            assert!(!usage.key(key, Some(&view)));
            assert_eq!(usage.picked, picked, "{key:?}");
        }
        usage.picked = Some(24);
        assert!(!usage.key(KeyCode::Esc, Some(&view)), "the pick goes first");
        assert!(usage.key(KeyCode::Esc, Some(&view)));
    }
}
