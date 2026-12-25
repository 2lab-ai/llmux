//! Usage by client key: what each issued key was used for. The roster comes
//! with the dashboard document; the numbers answer one question asked of the
//! store — how far back, which models — so they never sit under a label they
//! do not belong to.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear};
use ratatui::Frame;
use twolab_tui::text as cells;

use super::kit::{self, bold, colored, muted, Col, Columns};
use super::Look;
use crate::dashboard::TenantUsageDoc;
use crate::key_usage::UsageWindow;
use crate::tui::format;
use crate::tui::ui::{self, ClickTarget, MainChrome, THEME};
use crate::tui::view::DashboardView;
use crate::tui::KeysPanel;

/// One line of the table.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Row {
    /// An issued key, by its place in `client_keys`, with its usage.
    Key(usize, Option<TenantUsageDoc>),
    /// Requests without an issued key: this machine's, or from before keys.
    Other(TenantUsageDoc),
    /// One model of the row above.
    Model(crate::dashboard::TenantModelDoc),
}

/// Every issued key with its models, then the usage no key accounts for.
pub(crate) fn rows(view: &DashboardView, panel: &KeysPanel) -> Vec<Row> {
    let used = panel.doc.as_ref().map_or(&[][..], |d| d.tenants.as_slice());
    let mut rows = Vec::new();
    let mut push = |row: Row, usage: Option<&TenantUsageDoc>| {
        rows.push(row);
        rows.extend(
            usage
                .iter()
                .flat_map(|t| t.models.iter().cloned())
                .map(Row::Model),
        );
    };
    for (i, key) in view.client_keys.iter().enumerate() {
        let usage = used.iter().find(|t| t.tenant == key.id);
        push(Row::Key(i, usage.cloned()), usage);
    }
    for t in used {
        if !view.client_keys.iter().any(|k| k.id == t.tenant) {
            push(Row::Other(t.clone()), Some(t));
        }
    }
    rows
}

fn window_text(window: UsageWindow) -> &'static str {
    match window {
        UsageWindow::All => "Since records began",
        UsageWindow::H1 => "Last hour",
        UsageWindow::H24 => "Last 24 hours",
        UsageWindow::D7 => "Last 7 days",
        UsageWindow::D14 => "Last 14 days",
        UsageWindow::D30 => "Last 30 days",
        UsageWindow::D90 => "Last 90 days",
    }
}

pub(crate) fn draw(frame: &mut Frame, area: Rect, look: &Look, main: &mut MainChrome) {
    let panel = &look.chrome.keys;
    let mut head = vec![Span::raw(" "), bold(window_text(panel.window))];
    head.push(muted(match panel.models.len() {
        0 => String::new(),
        1 => "  one model".into(),
        n => format!("  {n} models"),
    }));
    if let Some(doc) = &panel.doc {
        head.push(muted(format!("  {} requests", kit::count(doc.rows))));
        // Totals are partial until the old history is in: said, not hidden.
        if doc.health.importing {
            head.push(colored(
                format!("  {}% of the older history is in", doc.health.import_pct),
                THEME.warn,
            ));
        }
    }
    if panel.loading {
        head.push(Span::raw("  "));
        head.extend(ui::loading_label(
            "reading…",
            ratatui::style::Style::new(),
            look.chrome.clock.saturating_sub(panel.loading_since),
            look.chrome.motion,
        ));
    }
    kit::put(frame.buffer_mut(), kit::row(area, 0), Line::from(head));
    let body = kit::below(area, 1);
    let say = |frame: &mut Frame, lines: Vec<Line<'static>>| {
        for (y, line) in lines.into_iter().enumerate() {
            kit::put(frame.buffer_mut(), kit::row(body, 1 + y as u16), line);
        }
    };
    if let Some(err) = &panel.error {
        // Never zeros for an answer that did not come.
        say(
            frame,
            vec![
                Line::from(colored(format!(" No answer: {err}"), THEME.fail)),
                Line::from(muted(" r asks again.")),
            ],
        );
        return draw_picker(frame, area, panel);
    }
    let rows = rows(look.view, panel);
    if rows.is_empty() {
        if panel.doc.is_some() {
            say(
                frame,
                vec![
                    Line::from(" No client key yet, and nothing used in this time."),
                    Line::from(muted(
                        " On the server: llmux key new --name laptop. On the client: set remote.host and remote.api_key.",
                    )),
                ],
            );
        }
        return draw_picker(frame, area, panel);
    }
    let inner = Rect {
        width: body.width.saturating_sub(1),
        ..body
    };
    let table = Columns::fit(
        vec![
            Col::left("", 1, 0),
            Col::left("name", 0, 0),
            Col::left("key", 24, 6),
            Col::left("kind", 7, 8),
            Col::left("state", 9, 5),
            Col::right("cost", 10, 0),
            Col::right("requests", 9, 1),
            Col::right("failed", 7, 4),
            Col::right("in", 7, 3),
            Col::right("out", 7, 2),
            Col::left("first used", 11, 9),
            Col::left("last used", 11, 7),
        ],
        inner.width,
        22,
    );
    table.head(frame.buffer_mut(), kit::row(inner, 0));
    let lines = kit::below(inner, 1);
    let height = usize::from(lines.height);
    let top = panel.scroll.min(rows.len().saturating_sub(height));
    for (y, row) in rows.iter().skip(top).take(height).enumerate() {
        table.row(
            frame.buffer_mut(),
            kit::row(lines, y as u16),
            cells_of(look, row),
        );
    }
    let pos = twolab_tui::scrollbar::ScrollPos::of(rows.len(), height, top);
    if panel.picker.is_none() {
        super::draw_scrollbar(frame, lines, pos, main);
    } else {
        main.hits
            .push(area, ClickTarget::Surface(ui::Surface::Modal));
    }
    draw_picker(frame, area, panel);
}

fn cells_of(look: &Look, row: &Row) -> Vec<Line<'static>> {
    let stamp = |ms: u64| {
        let at: SystemTime = UNIX_EPOCH + Duration::from_millis(ms);
        Line::from(muted(format::month_day_hm(at, look.ctx.tz_offset)))
    };
    let blank = Line::default;
    let numbers = |usd: f64, requests: u64, failed: Option<u64>, input: u64, output: u64| {
        vec![
            Line::from(kit::money(usd)),
            Line::from(kit::count(requests)),
            Line::from(match failed {
                Some(n) if n > 0 => colored(kit::count(n), THEME.fail),
                _ => Span::raw(""),
            }),
            Line::from(format::human_count(input)),
            Line::from(format::human_count(output)),
        ]
    };
    let used = |t: &TenantUsageDoc| {
        let mut cells = numbers(
            t.cost_usd,
            t.requests,
            Some(t.errors),
            t.tokens_in,
            t.tokens_out,
        );
        cells.extend([stamp(t.first_ms), stamp(t.last_ms)]);
        cells
    };
    let (mut cells, rest) = match row {
        Row::Key(i, usage) => {
            let key = &look.view.client_keys[*i];
            let mut name = vec![bold(look.text(&key.name))];
            if let Some(email) = &key.email {
                name.push(muted(format!("  {}", look.text(email))));
            }
            let state = if key.revoked_at_ms.is_some() {
                colored("revoked", THEME.fail)
            } else if key.suspended {
                colored("suspended", THEME.warn)
            } else {
                Span::raw("")
            };
            let rest = match usage {
                Some(t) => used(t),
                None => vec![Line::from(muted("not used"))],
            };
            (
                vec![
                    blank(),
                    Line::from(name),
                    // The id and the prefix shown when it was made; never
                    // the key.
                    Line::from(muted(format!("{} {}", key.id, key.key_prefix))),
                    Line::from(muted(key.kind.clone())),
                    Line::from(state),
                ],
                rest,
            )
        }
        Row::Other(t) => {
            let name = match t.tenant.as_str() {
                "local" => "This machine, without a key",
                "legacy" => "From before client keys",
                "unknown" => "Unknown",
                _ => t.name.as_str(),
            };
            (
                vec![
                    blank(),
                    Line::from(bold(look.text(name))),
                    blank(),
                    blank(),
                    blank(),
                ],
                used(t),
            )
        }
        Row::Model(m) => {
            let mut name = look.model(Some(&m.group), Some(&m.model), None);
            name.spans.insert(0, Span::raw("  "));
            (
                vec![blank(), name, blank(), blank(), blank()],
                numbers(m.cost_usd, m.requests, None, m.tokens_in, m.tokens_out),
            )
        }
    };
    cells.extend(rest);
    cells
}

/// The model picker's keys. `/` opens its filter because its letters are
/// keys until then.
pub(crate) const PICKER_KEYS: [(&str, &str); 6] = [
    ("Space", "mark"),
    ("a", "all"),
    ("c", "none"),
    ("/", "filter"),
    ("Enter", "apply"),
    ("Esc", "cancel"),
];
pub(crate) const PICKER_FILTER_KEYS: [(&str, &str); 3] = [
    ("Space", "mark"),
    ("Enter", "apply"),
    ("Esc", "stop filtering"),
];

/// `f`: which models count, over the table.
fn draw_picker(frame: &mut Frame, area: Rect, panel: &KeysPanel) {
    use twolab_tui::render::Renderable;
    let Some(picker) = &panel.picker else {
        return;
    };
    let mut list = picker.list.clone().theme(THEME);
    list = list.placeholder(if picker.filtering {
        "type to filter by name"
    } else {
        "/ to filter by name"
    });
    if picker.list.items().is_empty() {
        // The list's own empty row says "nothing to choose from"; say why.
        list = list.subtitle(if panel.loading {
            "reading the models of this time…"
        } else {
            "no model was used in this time"
        });
    }
    let widest = picker
        .list
        .items()
        .iter()
        .map(|i| 6 + cells::width(&i.name))
        .max()
        .unwrap_or(0);
    let inner_w = widest
        .clamp(46, 76)
        .min(usize::from(area.width.saturating_sub(4))) as u16;
    let height = (list.desired_height(inner_w) + 2).min(area.height);
    let width = inner_w + 2;
    let popup = Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    }
    .intersection(area);
    frame.render_widget(Clear, popup);
    let block = Block::bordered().title(" Models ");
    let inner = block.inner(popup);
    frame.render_widget(block, popup);
    frame.render_widget(&list, inner);
}
