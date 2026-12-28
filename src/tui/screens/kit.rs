//! What every screen is built from: headings, tables, a list cursor, bars and
//! column charts. Pure drawing; no screen's rules live here.

use std::cell::Cell;
use std::ops::Range;

use crossterm::event::KeyCode;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::Frame;
use twolab_tui::scrollbar::ScrollPos;
use twolab_tui::text as cells;

use crate::tui::format;
use crate::tui::ui::{self, THEME};

pub(crate) fn muted(text: impl Into<String>) -> Span<'static> {
    Span::styled(text.into(), Style::new().fg(THEME.muted))
}

pub(crate) fn bold(text: impl Into<String>) -> Span<'static> {
    Span::styled(text.into(), Style::new().add_modifier(Modifier::BOLD))
}

pub(crate) fn colored(text: impl Into<String>, color: Color) -> Span<'static> {
    Span::styled(text.into(), Style::new().fg(color))
}

/// `area` without its first `rows` rows.
pub(crate) fn below(area: Rect, rows: u16) -> Rect {
    let rows = rows.min(area.height);
    Rect {
        y: area.y + rows,
        height: area.height - rows,
        ..area
    }
}

/// Row `n` of `area`, empty when there is none.
pub(crate) fn row(area: Rect, n: u16) -> Rect {
    Rect {
        height: u16::from(n < area.height),
        ..below(area, n)
    }
}

/// `area` split at `left` cells, with `gap` empty cells between.
pub(crate) fn columns(area: Rect, left: u16, gap: u16) -> (Rect, Rect) {
    let left = left.min(area.width);
    let x = (left + gap).min(area.width);
    (
        Rect {
            width: left,
            ..area
        },
        Rect {
            x: area.x + x,
            width: area.width - x,
            ..area
        },
    )
}

/// Write `line` into `area`'s first row, cut with `…` where it does not fit.
pub(crate) fn put(buf: &mut Buffer, area: Rect, line: Line<'static>) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let line = cells::truncate_line(line, usize::from(area.width));
    buf.set_line(area.x, area.y, &line, area.width);
}

/// The same, against the right edge.
pub(crate) fn put_right(buf: &mut Buffer, area: Rect, line: Line<'static>) -> u16 {
    let width = (cells::line_width(&line) as u16).min(area.width);
    put(
        buf,
        Rect {
            x: area.right() - width,
            width,
            ..area
        },
        line,
    );
    width
}

/// A section's heading: its name, then what the section covers. Returns the
/// area under it.
pub(crate) fn heading(
    frame: &mut Frame,
    area: Rect,
    title: &str,
    note: Vec<Span<'static>>,
) -> Rect {
    let mut spans = vec![Span::raw(" "), bold(title.to_string())];
    if !note.is_empty() {
        spans.push(Span::raw("  "));
        spans.extend(note);
    }
    put(frame.buffer_mut(), row(area, 0), Line::from(spans));
    below(area, 1)
}

/// One column of a table.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Col {
    pub head: &'static str,
    /// Cells, or 0 for the one column that takes what is left.
    pub width: u16,
    pub right: bool,
    /// Which columns go first when the table is too wide: the highest. 0
    /// always stays.
    pub rank: u8,
}

impl Col {
    pub(crate) const fn left(head: &'static str, width: u16, rank: u8) -> Col {
        Col {
            head,
            width,
            right: false,
            rank,
        }
    }

    pub(crate) const fn right(head: &'static str, width: u16, rank: u8) -> Col {
        Col {
            right: true,
            ..Col::left(head, width, rank)
        }
    }
}

/// Where a table's columns are drawn at one width: `(column, x, width)`, x
/// from the table's left edge.
#[derive(Debug, Clone)]
pub(crate) struct Columns {
    cols: Vec<Col>,
    slots: Vec<(usize, u16, u16)>,
}

const GAP: u16 = 2;

impl Columns {
    /// Fit `cols` into `width` cells, the filling column keeping `min_fill`.
    pub(crate) fn fit(cols: Vec<Col>, width: u16, min_fill: u16) -> Columns {
        let mut kept: Vec<usize> = (0..cols.len())
            .filter(|&i| cols[i].width != u16::MAX)
            .collect();
        let need = |kept: &[usize]| -> u16 {
            kept.iter()
                .map(|&i| {
                    if cols[i].width == 0 {
                        min_fill
                    } else {
                        cols[i].width
                    }
                })
                .sum::<u16>()
                + GAP * (kept.len().saturating_sub(1) as u16)
        };
        while need(&kept) > width {
            let Some(&drop) = kept
                .iter()
                .filter(|&&i| cols[i].rank > 0)
                .max_by_key(|&&i| cols[i].rank)
            else {
                break;
            };
            kept.retain(|&i| i != drop);
        }
        // A wide column may have taken narrower ones with it: those that fit
        // after all come back.
        let mut dropped: Vec<usize> = (0..cols.len())
            .filter(|i| cols[*i].width != u16::MAX && !kept.contains(i))
            .collect();
        dropped.sort_by_key(|&i| cols[i].rank);
        for i in dropped {
            let mut with = kept.clone();
            with.push(i);
            if need(&with) <= width {
                with.sort_unstable();
                kept = with;
            }
        }
        let fill = width.saturating_sub(need(&kept)).saturating_add(min_fill);
        let (mut x, mut slots) = (0u16, Vec::with_capacity(kept.len()));
        for i in kept {
            let w = if cols[i].width == 0 {
                fill
            } else {
                cols[i].width
            };
            let w = w.min(width.saturating_sub(x));
            slots.push((i, x, w));
            x = x.saturating_add(w + GAP);
        }
        Columns { cols, slots }
    }

    /// The column's `(x, width)` inside the table.
    pub(crate) fn slot(&self, col: usize) -> Option<(u16, u16)> {
        self.slots
            .iter()
            .find(|(i, _, _)| *i == col)
            .map(|&(_, x, w)| (x, w))
    }

    pub(crate) fn head(&self, buf: &mut Buffer, area: Rect) {
        for &(i, x, w) in &self.slots {
            self.cell(
                buf,
                area,
                x,
                w,
                self.cols[i].right,
                Line::from(muted(self.cols[i].head)),
            );
        }
    }

    /// One row; `values[i]` belongs to column `i`.
    pub(crate) fn row(&self, buf: &mut Buffer, area: Rect, mut values: Vec<Line<'static>>) {
        for &(i, x, w) in &self.slots {
            if let Some(value) = values.get_mut(i).map(std::mem::take) {
                self.cell(buf, area, x, w, self.cols[i].right, value);
            }
        }
    }

    fn cell(&self, buf: &mut Buffer, area: Rect, x: u16, w: u16, right: bool, line: Line<'static>) {
        if area.height == 0 || x >= area.width {
            return;
        }
        let slot = Rect {
            x: area.x + x,
            width: w.min(area.width - x),
            ..area
        };
        if right {
            put_right(buf, slot, line);
        } else {
            put(buf, slot, line);
        }
    }
}

/// Mark a row as selected: reverse video on every cell but blocks and those
/// with a ground of their own, so a bar stays a bar. Quiet text turns plain:
/// reversed, it would be a grey patch in the row.
pub(crate) fn select(buf: &mut Buffer, area: Rect) {
    for y in area.top()..area.bottom() {
        for x in area.left()..area.right() {
            let cell = &mut buf[(x, y)];
            if cell.bg == Color::Reset && !is_block(cell.symbol()) {
                cell.modifier.insert(Modifier::REVERSED);
                cell.modifier.remove(Modifier::DIM);
            }
        }
    }
}

/// Reversed text without its own colour, for the terminal's own colours: a
/// coloured word would be a coloured patch in the row.
pub(crate) fn plain_selection(buf: &mut Buffer) {
    for cell in &mut buf.content {
        if cell.modifier.contains(Modifier::REVERSED) && cell.bg == Color::Reset {
            cell.fg = Color::Reset;
        }
    }
}

/// The place in a list: the selected row and the window around it. What a
/// frame showed (`top`, `page`) is written back while drawing, so the next
/// key moves by what is on screen.
#[derive(Debug, Default, Clone)]
pub(crate) struct Cursor {
    pub at: usize,
    top: Cell<usize>,
    page: Cell<usize>,
}

impl Cursor {
    /// The rows to draw of a list of `len` in `rows` rows.
    pub(crate) fn window(&self, len: usize, rows: usize) -> Range<usize> {
        let at = self.at.min(len.saturating_sub(1));
        let mut top = self.top.get();
        if at < top {
            top = at;
        } else if at >= top + rows {
            top = at + 1 - rows.min(at + 1);
        }
        top = top.min(len.saturating_sub(rows));
        self.top.set(top);
        self.page.set(rows);
        top..len.min(top + rows)
    }

    /// Move by a key; `false` when it is not one that moves.
    pub(crate) fn key(&mut self, code: KeyCode, len: usize) -> bool {
        let page = self.page.get().max(2) - 1;
        let last = len.saturating_sub(1);
        self.at = match code {
            KeyCode::Up | KeyCode::Char('k') => self.at.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => self.at + 1,
            KeyCode::PageUp => self.at.saturating_sub(page),
            KeyCode::PageDown => self.at + page,
            KeyCode::Home => 0,
            KeyCode::End => last,
            _ => return false,
        }
        .min(last);
        true
    }

    /// Show the list from row `top`, taking the selection along when it
    /// would leave the window (the scrollbar and the wheel).
    pub(crate) fn scroll_to(&mut self, top: usize, len: usize) {
        let page = self.page.get().max(1);
        let top = top.min(len.saturating_sub(page));
        self.top.set(top);
        self.at = self
            .at
            .clamp(top, (top + page - 1).min(len.saturating_sub(1)).max(top));
    }

    /// Rows were put in front of the list: keep showing the same ones.
    pub(crate) fn shift(&mut self, rows: usize) {
        self.at += rows;
        self.top.set(self.top.get() + rows);
    }

    pub(crate) fn pos(&self, len: usize) -> ScrollPos {
        ScrollPos::of(len, self.page.get(), self.top.get())
    }
}

/// How a bar reads.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Bar {
    /// `0.0..=1.0`.
    pub share: f64,
    /// Where the share would be if quota were used evenly over the week.
    pub even: Option<f64>,
    pub color: Color,
}

/// Style of a filled cell: the colour as ground; without colour, reverse.
pub(crate) fn fill_style(color: Color) -> Style {
    if crate::tui::no_color() {
        Style::new().add_modifier(Modifier::REVERSED)
    } else {
        Style::new().bg(color).fg(ui::ON_FILL)
    }
}

/// `width` cells of `bar`: the share filled, the rest a quiet track, and a
/// line where an even pace would stand. Three quarters of a row high, so the
/// bars of a list stay apart.
pub(crate) fn bar_spans(bar: Bar, width: u16) -> Vec<Span<'static>> {
    let cells = bar.share.clamp(0.0, 1.0) * f64::from(width);
    // One per cent left never looks like nothing left.
    let filled = if cells >= 0.2 {
        cells.round().max(1.0) as u16
    } else {
        0
    };
    let mark = bar
        .even
        .map(|e| ((e.clamp(0.0, 1.0) * f64::from(width)) as u16).min(width.saturating_sub(1)));
    let (fill, track) = if ui::ambiguous_wide() {
        let track = Span::styled(" ", ui::track_style());
        (Span::styled(" ", fill_style(bar.color)), track)
    } else if crate::tui::no_color() {
        (Span::raw(BAR), Span::raw("·"))
    } else {
        let track = Style::new().fg(THEME.muted).add_modifier(Modifier::DIM);
        (colored(BAR, bar.color), Span::styled(BAR, track))
    };
    (0..width)
        .map(|i| match mark {
            Some(m) if m == i => Span::raw("│"),
            _ if i < filled => fill.clone(),
            _ => track.clone(),
        })
        .collect()
}

/// A bar's cell.
pub(crate) const BAR: &str = "▆";

/// A cell drawn as a block: part of a bar, a trend or a column.
pub(crate) fn is_block(symbol: &str) -> bool {
    symbol.starts_with(|c| matches!(c, '\u{2581}'..='\u{2588}'))
}

/// One stacked column of a chart: parts from the bottom up.
pub(crate) type Stack = Vec<(f64, Color)>;

/// Column charts draw eighths of a cell; a terminal that shows these glyphs
/// two cells wide (`LLMUX_AMBIGUOUS_WIDE`) gets quarter dots instead.
const EIGHTHS: [&str; 8] = [" ", "▁", "▂", "▃", "▄", "▅", "▆", "▇"];
const DOTS: [&str; 4] = [" ", "⣀", "⣤", "⣶"];

/// Draw `stacks` as columns `width` cells wide with `gap` between, from the
/// left, scaled so `max` fills the height. A value above zero always shows.
/// Returns each column's rect, full height.
pub(crate) fn chart(
    frame: &mut Frame,
    area: Rect,
    stacks: &[Stack],
    max: f64,
    width: u16,
    gap: u16,
) -> Vec<Rect> {
    let wide = ui::ambiguous_wide();
    let mut rects = Vec::with_capacity(stacks.len());
    let buf = frame.buffer_mut();
    let height = f64::from(area.height);
    for (i, stack) in stacks.iter().enumerate() {
        let x = area.x + (i as u16) * (width + gap);
        if x + width > area.right() {
            break;
        }
        rects.push(Rect { x, width, ..area });
        if max <= 0.0 || area.height == 0 {
            continue;
        }
        // Each cell takes the part at its middle; the top cell shows how far
        // into it the column reaches.
        let total: f64 = stack.iter().map(|(v, _)| v.max(0.0)).sum();
        let reach = total / max * height;
        for level in 0..area.height {
            let y = area.bottom() - 1 - level;
            let from = f64::from(level);
            let fill = (reach - from).clamp(0.0, 1.0);
            if fill <= 0.0 {
                break;
            }
            let middle = (from + fill / 2.0) / height * max;
            let mut sum = 0.0;
            let color = stack
                .iter()
                .find(|(v, _)| {
                    sum += v.max(0.0);
                    middle <= sum
                })
                .or(stack.last())
                .map_or(Color::Reset, |(_, c)| *c);
            for x in x..x + width {
                let cell = &mut buf[(x, y)];
                if fill >= 0.99 {
                    cell.set_symbol(" ").set_style(fill_style(color));
                } else {
                    let glyph = if wide {
                        DOTS[((fill * 4.0) as usize).clamp(1, 3)]
                    } else {
                        EIGHTHS[((fill * 8.0) as usize).clamp(1, 7)]
                    };
                    cell.set_symbol(glyph).set_style(Style::new().fg(color));
                }
            }
        }
    }
    rects
}

/// A one-row trend, one cell per value; a day without a value stays empty.
pub(crate) fn spark(values: &[Option<f64>], max: f64, color: Color) -> Vec<Span<'static>> {
    let wide = ui::ambiguous_wide();
    values
        .iter()
        .map(|v| match v {
            None => muted("·"),
            Some(v) if max <= 0.0 || *v <= 0.0 => colored(if wide { "⣀" } else { "▁" }, color),
            Some(v) if wide => {
                let i = ((v / max * 4.0).ceil() as usize).clamp(1, 4);
                colored(["⣀", "⣤", "⣶", "⣿"][i - 1], color)
            }
            // Never the full cell: the row above stays apart.
            Some(v) => {
                let i = ((v / max * 7.0).ceil() as usize).clamp(1, 7);
                colored(EIGHTHS[i], color)
            }
        })
        .collect()
}

/// `text` in rows of at most `width` cells, broken between words.
pub(crate) fn wrapped(text: &str, width: usize) -> Vec<String> {
    let mut rows = vec![String::new()];
    for word in text.split(' ') {
        let row = rows.len() - 1;
        if !rows[row].is_empty() && cells::width(&rows[row]) + 1 + cells::width(word) > width {
            rows.push(word.to_string());
            continue;
        }
        if !rows[row].is_empty() {
            rows[row].push(' ');
        }
        rows[row].push_str(word);
    }
    rows
}

/// `label  value`, a long plain value wrapped under itself.
pub(crate) fn fact(
    label: &str,
    value: Vec<Span<'static>>,
    label_width: usize,
    width: u16,
) -> Vec<Line<'static>> {
    let mut head = vec![muted(cells::pad(label, label_width, cells::Align::Left))];
    let room = usize::from(width).saturating_sub(label_width).max(10);
    let [only] = &value[..] else {
        head.extend(value);
        return vec![Line::from(head)];
    };
    let style = only.style;
    wrapped(&only.content, room)
        .into_iter()
        .enumerate()
        .map(|(i, text)| {
            let lead = if i == 0 {
                std::mem::take(&mut head)
            } else {
                vec![Span::raw(" ".repeat(label_width))]
            };
            Line::from([lead, vec![Span::styled(text, style)]].concat())
        })
        .collect()
}

/// `2,410`.
pub(crate) fn count(n: u64) -> String {
    twolab_tui::format::group_thousands(n)
}

/// Money the way a person reads it: `$2,410`, `$12.40`, `$0.0082`.
pub(crate) fn money(usd: f64) -> String {
    if usd >= 100.0 {
        format!("${}", count(usd.round() as u64))
    } else if usd >= 0.995 {
        format!("${usd:.2}")
    } else if usd > 0.0 {
        format!("${usd:.4}")
    } else {
        "$0".into()
    }
}

/// `1.2M`, `900+` when some requests did not report theirs, and a dash, never
/// a zero, when none did.
pub(crate) fn tokens(n: u64, missing: bool) -> String {
    match (n, missing) {
        (0, true) => "—".into(),
        (_, true) => format!("{}+", format::human_count(n)),
        _ => format::human_count(n),
    }
}

/// Costs added up, with what is known about how good the sum is.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct Cost {
    pub usd: f64,
    /// Some of it has no price: the sum is at least this.
    pub partial: bool,
    /// Some of it is priced as another model of the family or provider.
    pub estimate: bool,
}

impl Cost {
    /// A negative amount or one that is not a number comes from a broken
    /// price override. It counts as no price, never as a discount.
    pub(crate) fn add(&mut self, usd: f64, priced: bool, group_rate: bool) {
        let valid = usd.is_finite() && usd >= 0.0;
        if valid {
            self.usd += usd;
        }
        self.partial |= !(valid && priced);
        self.estimate |= group_rate;
    }

    pub(crate) fn merge(&mut self, other: Cost) {
        self.add(other.usd, !other.partial, other.estimate);
    }

    /// Nothing of it has a price.
    pub(crate) fn unknown(&self) -> bool {
        self.partial && self.usd == 0.0
    }

    /// `$12.40`, `~$12.40` for an estimate, `$12.40+` for a part of the whole.
    pub(crate) fn text(&self) -> String {
        if self.unknown() {
            return "no price".into();
        }
        let about = if self.estimate { "~" } else { "" };
        let more = if self.partial { "+" } else { "" };
        format!("{about}{}{more}", money(self.usd))
    }
}

impl From<crate::pricing::RequestPrice> for Cost {
    fn from(price: crate::pricing::RequestPrice) -> Self {
        let mut cost = Cost::default();
        cost.add(price.usd, price.priced, price.group_rate);
        cost
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn cols() -> Vec<Col> {
        vec![
            Col::left("time", 8, 0),
            Col::right("cost", 8, 1),
            Col::left("text", 0, 0),
            Col::right("speed", 6, 2),
        ]
    }

    #[test]
    fn columns_go_by_rank_and_the_filling_one_takes_the_rest() {
        let wide = Columns::fit(cols(), 60, 10);
        assert_eq!(
            wide.slot(2),
            Some((20, 32)),
            "60 less the rest and the gaps"
        );
        assert!(wide.slot(3).is_some());
        let narrow = Columns::fit(cols(), 32, 10);
        assert!(!narrow.slot(3).is_some(), "the highest rank goes first");
        assert!(narrow.slot(1).is_some());
        let tiny = Columns::fit(cols(), 12, 10);
        assert!(
            !tiny.slot(1).is_some() && tiny.slot(0).is_some(),
            "rank 0 stays"
        );
    }

    #[test]
    fn a_cursor_stays_in_its_window_and_keeps_its_rows_when_more_arrive() {
        let mut cursor = Cursor::default();
        assert_eq!(cursor.window(100, 10), 0..10);
        for _ in 0..12 {
            cursor.key(KeyCode::Down, 100);
        }
        assert_eq!(cursor.window(100, 10), 3..13);
        cursor.shift(5);
        assert_eq!((cursor.at, cursor.window(105, 10)), (17, 8..18));
        cursor.key(KeyCode::End, 105);
        assert_eq!(cursor.window(105, 10), 95..105);
        cursor.scroll_to(0, 105);
        assert_eq!((cursor.at, cursor.window(105, 10)), (9, 0..10));
        assert_eq!(cursor.window(3, 10), 0..3, "a list that shrank");
        assert_eq!(cursor.window(0, 10), 0..0);
    }

    #[test]
    fn a_bar_fills_its_share_and_marks_the_even_pace() {
        let text = |share, even| -> String {
            bar_spans(
                Bar {
                    share,
                    even,
                    color: Color::Green,
                },
                10,
            )
            .iter()
            .map(
                |s| match (s.style.fg == Some(Color::Green), s.content.as_ref()) {
                    (_, "│") => '|',
                    (true, _) => '#',
                    _ => '.',
                },
            )
            .collect()
        };
        assert_eq!(text(0.5, None), "#####.....");
        assert_eq!(text(0.2, Some(0.75)), "##.....|..");
        assert_eq!(text(0.03, None), "#.........", "a little is not nothing");
        assert_eq!(text(0.001, None), "..........", "and next to nothing is");
        assert_eq!(text(0.0, Some(1.0)), ".........|");
    }

    #[test]
    fn chart_columns_scale_to_the_height_and_small_values_still_show() {
        let mut terminal = Terminal::new(TestBackend::new(8, 4)).expect("terminal");
        terminal
            .draw(|frame| {
                let stacks = vec![
                    vec![(4.0, Color::Magenta)],
                    vec![(1.0, Color::Magenta), (1.0, Color::Cyan)],
                    vec![(0.001, Color::Cyan)],
                    vec![],
                ];
                let rects = chart(frame, frame.area(), &stacks, 4.0, 1, 1);
                assert_eq!(rects.len(), 4);
            })
            .expect("draw");
        let buf = terminal.backend().buffer();
        assert_eq!(
            buf[(0, 0)].bg,
            Color::Magenta,
            "the largest fills the height"
        );
        assert_eq!(buf[(2, 3)].bg, Color::Magenta);
        assert_eq!(buf[(2, 2)].bg, Color::Cyan, "stacked on it");
        assert_eq!(buf[(2, 1)].symbol(), " ");
        assert_eq!(buf[(4, 3)].symbol(), "▁");
        assert_eq!(buf[(6, 3)].symbol(), " ", "no value, no mark");
    }
}
