//! Speed: how fast each provider and model answers, and how often it fails,
//! day by day. Measured on the requests that went through, not by test calls.
//! Rates are sums over sums: a day's tokens over the time they took.

use crossterm::event::KeyCode;
use ratatui::layout::Rect;
use ratatui::style::Color;
use ratatui::text::{Line, Span};
use ratatui::Frame;

use super::kit::{self, bold, colored, muted, Col, Columns, Cursor, Stack};
use super::{provider_name, Look};
use crate::dashboard::DailyPerfDoc;
use crate::routing::BackendGroup;
use crate::tui::format;
use crate::tui::ui::{self, ClickTarget, MainChrome, THEME};
use crate::tui::view::DashboardView;

#[derive(Debug)]
pub(crate) struct Speed {
    pub days: u64,
    pub cursor: Cursor,
}

impl Default for Speed {
    fn default() -> Self {
        Self {
            days: 14,
            cursor: Cursor::default(),
        }
    }
}

/// Raw sums of one day, or of several.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct Sums {
    pub requests: u64,
    pub errors: u64,
    timed: u64,
    output: u64,
    took_ms: u64,
    measured: u64,
    measured_output: u64,
    writing_ms: u64,
    first_n: u64,
    first_ms: u64,
}

impl Sums {
    fn add(&mut self, r: &DailyPerfDoc) {
        self.requests += r.requests;
        self.errors += r.errors;
        self.timed += r.tps_n;
        self.output += r.output_tokens;
        self.took_ms += r.e2e_ms;
        self.measured += r.measured_n;
        self.measured_output += r.measured_output;
        self.writing_ms += r.post_ttft_ms;
        self.first_n += r.ttfb_n;
        self.first_ms += r.ttfb_ms_sum;
    }

    /// Output tokens a second over the whole request; `None` without one
    /// that had both.
    pub(crate) fn rate(&self) -> Option<f64> {
        (self.timed > 0 && self.took_ms > 0)
            .then_some(self.output as f64 * 1_000.0 / self.took_ms as f64)
    }

    /// The same from the first output on. Under 50 ms of it the ratio means
    /// nothing.
    fn writing_rate(&self) -> Option<f64> {
        (self.measured > 0 && self.writing_ms >= 50)
            .then_some(self.measured_output as f64 * 1_000.0 / self.writing_ms as f64)
    }

    /// Seconds to the first byte, on average.
    pub(crate) fn first(&self) -> Option<f64> {
        (self.first_n > 0).then_some(self.first_ms as f64 / self.first_n as f64 / 1_000.0)
    }

    pub(crate) fn failed(&self) -> Option<f64> {
        (self.requests > 0).then_some(self.errors as f64 / self.requests as f64)
    }
}

/// A provider, or one of its models, over the days on screen.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Series {
    pub group: String,
    /// `None` = the provider as a whole.
    pub model: Option<String>,
    /// Codex's priority tier; `None` = recorded before llmux noted it.
    pub fast: Option<bool>,
    /// Oldest first.
    pub by_day: Vec<Sums>,
    pub all: Sums,
}

/// Every provider that answered in the last `days`, each followed by its
/// models, the busiest first.
pub(crate) fn series(view: &DashboardView, days: u64, today: u64) -> Vec<Series> {
    let first = today.saturating_sub(days.saturating_sub(1));
    type Key = (Option<String>, Option<bool>);
    let mut groups: Vec<(String, Vec<Series>)> = BackendGroup::ALL
        .iter()
        .map(|g| (g.as_str().to_string(), Vec::new()))
        .collect();
    for r in view
        .daily_perf
        .iter()
        .filter(|r| (first..=today).contains(&r.day))
    {
        let at = match groups.iter().position(|(g, _)| *g == r.group) {
            Some(at) => at,
            None => {
                groups.push((r.group.clone(), Vec::new()));
                groups.len() - 1
            }
        };
        let rows = &mut groups[at].1;
        let day = (r.day - first) as usize;
        let whole: Key = (None, Some(false));
        let model: Key = (Some(r.model.clone()), r.fast);
        for (name, fast) in [whole, model] {
            let row = match rows.iter().position(|s| s.model == name && s.fast == fast) {
                Some(i) => &mut rows[i],
                None => {
                    rows.push(Series {
                        group: r.group.clone(),
                        model: name,
                        fast,
                        by_day: vec![Sums::default(); days as usize],
                        all: Sums::default(),
                    });
                    match rows.last_mut() {
                        Some(row) => row,
                        None => continue,
                    }
                }
            };
            row.by_day[day].add(r);
            row.all.add(r);
        }
    }
    for (_, rows) in &mut groups {
        rows.sort_by(|a, b| {
            (a.model.is_some(), std::cmp::Reverse(a.all.output), &a.model).cmp(&(
                b.model.is_some(),
                std::cmp::Reverse(b.all.output),
                &b.model,
            ))
        });
    }
    groups
        .into_iter()
        .flat_map(|(_, rows)| rows)
        .filter(|s| s.all.requests >= ENOUGH)
        .collect()
}

/// Fewer requests than this in the whole time say nothing about speed.
const ENOUGH: u64 = 10;

impl Speed {
    /// `true` = back to Home.
    pub(crate) fn key(&mut self, code: KeyCode, view: Option<&DashboardView>) -> bool {
        let rows = view.map_or(0, |v| {
            series(v, self.days, v.today(std::time::SystemTime::now())).len()
        });
        if self.cursor.key(code, rows) {
            return false;
        }
        match code {
            KeyCode::Char('d') => {
                self.days = match self.days {
                    7 => 14,
                    14 => 30,
                    30 => 90,
                    _ => 7,
                };
                self.cursor = Cursor::default();
            }
            KeyCode::Esc => return true,
            _ => {}
        }
        false
    }
}

fn rate_text(rate: Option<f64>) -> String {
    rate.map_or_else(String::new, |r| {
        if r < 10.0 {
            format!("{r:.1}")
        } else {
            format!("{r:.0}")
        }
    })
}

fn first_text(first: Option<f64>) -> String {
    first.map_or_else(String::new, |s| format!("{s:.1}s"))
}

fn failed_text(failed: Option<f64>) -> String {
    match failed {
        None => String::new(),
        Some(f) if f > 0.0 && f < 0.01 => "<1%".into(),
        Some(f) => format::percent(f),
    }
}

/// Red from one in twenty: below that, retries hide it.
fn failed_color(failed: Option<f64>) -> Color {
    match failed {
        Some(f) if f >= 0.05 => THEME.fail,
        Some(f) if f >= 0.02 => THEME.warn,
        _ => THEME.muted,
    }
}

pub(crate) fn draw(frame: &mut Frame, area: Rect, look: &Look, main: &mut MainChrome) {
    let this = &look.screens.speed;
    let today = look.view.today(look.ctx.now);
    let rows = series(look.view, this.days, today);
    let mut note = vec![muted(format!("last {} days", this.days))];
    if !rows.is_empty() {
        note.push(muted(
            "  each number is the latest day, models with ten requests or more",
        ));
    }
    let body = kit::heading(frame, area, "Speed", note);
    if rows.is_empty() {
        kit::put(
            frame.buffer_mut(),
            kit::row(body, 1),
            Line::from(muted(" Nothing measured in these days. d widens them.")),
        );
        return;
    }
    let detail = if area.height >= 34 { 13 } else { 0 };
    // The charts stand under the last row, or at the bottom of a long list.
    let detail_at = (rows.len() as u16 + 2).min(body.height - detail.min(body.height));
    let list = Rect {
        height: if detail > 0 { detail_at } else { body.height },
        width: body.width.saturating_sub(1).min(130),
        ..body
    };
    // One cell a day, two weeks at least; a quarter shows by weeks' ends
    // only when the screen is wide enough for it.
    let cells = this.days.min(30) as u16;
    let table = Columns::fit(
        vec![
            Col::left("", 1, 0),
            Col::left("", 0, 0),
            Col::right("tok/s", 5, 0),
            Col::left("", cells, 4),
            Col::right("first byte", 10, 1),
            Col::left("", cells, 5),
            Col::right("failed", 7, 0),
            Col::left("", cells, 6),
            Col::right("requests", 9, 2),
            Col::right("output", 7, 7),
        ],
        list.width,
        26,
    );
    table.head(frame.buffer_mut(), kit::row(list, 0));
    let lines = kit::below(list, 1);
    let window = this.cursor.window(rows.len(), usize::from(lines.height));
    for (y, i) in window.enumerate() {
        let s = &rows[i];
        let at = kit::row(lines, y as u16);
        table.row(
            frame.buffer_mut(),
            at,
            cells_of(look, s, usize::from(cells)),
        );
        if i == this.cursor.at {
            kit::select(frame.buffer_mut(), at);
        }
        main.hits.push(at, ClickTarget::ListRow(i));
    }
    super::draw_scrollbar(frame, lines, this.cursor.pos(rows.len()), main);
    if detail > 0 {
        let s = &rows[this.cursor.at.min(rows.len() - 1)];
        let area = Rect {
            height: detail,
            ..kit::below(body, detail_at + 1)
        };
        draw_series(frame, area.intersection(body), look, s, today);
    }
}

fn name(look: &Look, s: &Series) -> Line<'static> {
    match &s.model {
        None => Line::from(Span::styled(
            provider_name(&s.group).to_string(),
            ui::group_color(Some(&s.group)).add_modifier(ratatui::style::Modifier::BOLD),
        )),
        Some(model) => {
            let mut line = look.model(Some(&s.group), Some(model), None);
            line.spans.insert(0, Span::raw("  "));
            match s.fast {
                Some(true) => line.spans.push(muted(" fast")),
                Some(false) => {}
                None => line.spans.push(muted(" tier unknown")),
            }
            line
        }
    }
}

fn cells_of(look: &Look, s: &Series, cells: usize) -> Vec<Line<'static>> {
    let days = &s.by_day[s.by_day.len().saturating_sub(cells)..];
    let trend = |of: fn(&Sums) -> Option<f64>, color: Color, floor: f64| {
        let values: Vec<Option<f64>> = days.iter().map(of).collect();
        let max = values.iter().flatten().copied().fold(floor, f64::max);
        Line::from(kit::spark(&values, max, color))
    };
    // The latest day that has a value: today, unless it was quiet so far.
    let latest = |of: fn(&Sums) -> Option<f64>| s.by_day.iter().rev().find_map(of);
    let color = ui::group_color(Some(&s.group)).fg.unwrap_or(THEME.accent);
    let failed = latest(Sums::failed);
    vec![
        Line::default(),
        name(look, s),
        Line::from(rate_text(latest(Sums::rate))),
        trend(Sums::rate, color, 0.0),
        Line::from(first_text(latest(Sums::first))),
        trend(Sums::first, THEME.muted, 0.0),
        Line::from(colored(failed_text(failed), failed_color(failed))),
        // Against a tenth at least: one failure among many is no spike.
        trend(Sums::failed, failed_color(s.all.failed()), 0.10),
        Line::from(kit::count(s.all.requests)),
        Line::from(format::human_count(s.all.output)),
    ]
}

/// The selected row's days as three charts side by side.
fn draw_series(frame: &mut Frame, area: Rect, look: &Look, s: &Series, today: u64) {
    let mut title = vec![Span::raw(" ")];
    title.extend(name(look, s).spans);
    title.push(muted(format!(
        "  {} requests, {} failed",
        kit::count(s.all.requests),
        kit::count(s.all.errors)
    )));
    if let Some(rate) = s.all.writing_rate() {
        title.push(muted(format!(
            ", {rate:.0} tokens a second once output began"
        )));
    }
    kit::put(frame.buffer_mut(), kit::row(area, 0), Line::from(title));
    let area = kit::below(area, 2);
    type Metric = (
        &'static str,
        fn(&Sums) -> Option<f64>,
        fn(Option<f64>) -> String,
    );
    let metrics: [Metric; 3] = [
        ("tokens a second", Sums::rate, rate_text),
        ("first byte after", Sums::first, first_text),
        ("failed", Sums::failed, failed_text),
    ];
    let third = area.width / 3;
    let color = ui::group_color(Some(&s.group)).fg.unwrap_or(THEME.accent);
    for (i, (label, of, show)) in metrics.into_iter().enumerate() {
        let pane = Rect {
            x: area.x + third * i as u16 + 1,
            width: third.saturating_sub(3),
            ..area
        };
        let values: Vec<Option<f64>> = s.by_day.iter().map(of).collect();
        let max = values.iter().flatten().copied().fold(0.0, f64::max);
        kit::put(
            frame.buffer_mut(),
            kit::row(pane, 0),
            Line::from(vec![
                bold(show(of(&s.all))),
                Span::raw(" "),
                muted(label),
                muted(if max > 0.0 {
                    format!("  most {}", show(Some(max)))
                } else {
                    String::new()
                }),
            ]),
        );
        let plot = Rect {
            y: pane.y + 1,
            height: pane.height.saturating_sub(2),
            ..pane
        };
        let n = values.len() as u16;
        let slot = (plot.width / n.max(1)).clamp(1, 6);
        let (width, gap) = if slot >= 2 { (slot - 1, 1) } else { (1, 0) };
        let fit = usize::from(plot.width / slot).min(values.len());
        let shown = &values[values.len() - fit..];
        let color = if i == 2 { THEME.fail } else { color };
        let stacks: Vec<Stack> = shown
            .iter()
            .map(|v| v.map_or_else(Vec::new, |v| vec![(v, color)]))
            .collect();
        let rects = kit::chart(frame, plot, &stacks, max, width, gap);
        let ends = Rect {
            y: plot.bottom(),
            height: 1,
            width: rects.last().map_or(0, |r| r.right() - plot.x).max(11),
            ..plot
        }
        .intersection(pane);
        kit::put(
            frame.buffer_mut(),
            ends,
            Line::from(muted(day(today.saturating_sub(fit as u64 - 1)))),
        );
        kit::put_right(frame.buffer_mut(), ends, Line::from(muted("today")));
    }
}

/// `12-24`.
fn day(number: u64) -> String {
    let (_, month, day) = crate::calendar::civil_from_days(number as i64);
    format!("{month:02}-{day:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(day: u64, group: &str, model: &str, output: u64, errors: u64) -> DailyPerfDoc {
        DailyPerfDoc {
            day,
            group: group.into(),
            model: model.into(),
            fast: Some(false),
            requests: 10,
            ok: 10 - errors,
            errors,
            tps_n: 10,
            output_tokens: output,
            e2e_ms: 10_000,
            measured_n: 5,
            measured_output: output / 2,
            post_ttft_ms: 1_000,
            ttfb_n: 10,
            ttfb_ms_sum: 15_000,
        }
    }

    #[test]
    fn a_provider_leads_its_models_and_a_day_is_sums_over_sums() {
        let mut view = crate::tui::ui::tests_support::view();
        view.daily_perf = vec![
            row(100, "claude", "small", 100, 1),
            row(100, "claude", "large", 900, 0),
            row(98, "claude", "large", 500, 0),
            row(100, "grok", "g", 10, 0),
            row(80, "claude", "old", 1, 0),
        ];
        let rows = series(&view, 14, 100);
        let names: Vec<_> = rows
            .iter()
            .map(|s| (s.group.as_str(), s.model.as_deref()))
            .collect();
        assert_eq!(
            names,
            vec![
                ("claude", None),
                ("claude", Some("large")),
                ("claude", Some("small")),
                ("grok", None),
                ("grok", Some("g")),
            ]
        );
        let claude = &rows[0];
        let last = claude.by_day.last().expect("today");
        assert_eq!(last.rate(), Some(50.0), "1,000 tokens in 20 s");
        assert_eq!(last.first(), Some(1.5));
        assert_eq!(last.failed(), Some(0.05));
        assert_eq!(claude.by_day[12].rate(), None, "a quiet day has no rate");
        assert_eq!(claude.by_day[11].rate(), Some(50.0));
    }

    #[test]
    fn small_failures_are_not_rounded_away() {
        assert_eq!(failed_text(Some(0.004)), "<1%");
        assert_eq!(failed_text(Some(0.0)), "0%");
        assert_eq!(failed_text(None), "");
        assert_eq!(day(20_811), "12-24");
    }
}
