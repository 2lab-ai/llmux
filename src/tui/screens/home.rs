//! Home: what needs attention, how long the quota lasts, what today cost,
//! and what is running now.

use std::time::Duration;

use ratatui::layout::Rect;
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::Frame;

use super::accounts::{self, dry, fable, percent, reset, state, week_bar};
use super::kit::{self, bold, colored, muted, Bar, Col, Columns, Stack};
use super::pace::{self, Outlook, Provider};
use super::usage::{buckets, Sum};
use super::{provider_name, requests, Look, Screen};
use crate::tui::activity::UsageGran;
use crate::tui::ui::{self, ClickTarget, MainChrome, REST, THEME};
use crate::tui::{format, triage};
use twolab_tui::text as cells;

/// From this width today stands beside the quota.
const BESIDE: u16 = 150;

pub(crate) fn draw(frame: &mut Frame, area: Rect, look: &Look, main: &mut MainChrome) {
    let providers = pace::providers(look.view, &look.ctx.order, &look.ctx.gates, look.ctx.now);
    let beside = area.width >= BESIDE;
    // The requests keep a third of the screen; the quota gets what it needs
    // of the rest, giving up its account rows first.
    let room = area.height.saturating_sub((area.height / 3).max(5));
    let full = quota_rows(look, &providers, true);
    let accounts = (full.len() as u16) < room;
    let rows = if accounts {
        full
    } else {
        quota_rows(look, &providers, false)
    };
    let height = (rows.len() as u16 + 1).min(room);
    let top = Rect { height, ..area };
    let mut y = height;
    if beside {
        let (left, right) = kit::columns(top, area.width - 62, 4);
        draw_quota(frame, left, look, &providers, &rows, main);
        draw_today(frame, right, look, main);
    } else {
        draw_quota(frame, top, look, &providers, &rows, main);
        kit::put(frame.buffer_mut(), kit::row(area, y + 1), today_line(look));
        main.hits
            .push(kit::row(area, y + 1), ClickTarget::Go(Screen::Usage));
        y += 2;
    }
    let below = kit::below(area, y + 1);
    let mut note = Vec::new();
    let running = look.view.in_flight.len();
    if running > 0 {
        note.push(colored(format!("{running} running"), THEME.accent));
        note.push(Span::raw("  "));
    }
    note.push(muted(format!("{:.0} a minute", look.view.rpm_5m)));
    if let Some(h) = look.view.health.filter(|h| h.errors > 0) {
        note.push(Span::raw("  "));
        let mut text = format!("{} of {} failed in 5 minutes", h.errors, h.requests);
        if h.s429 > 0 {
            text.push_str(&format!(", {} over a limit", h.s429));
        }
        note.push(colored(
            text,
            if h.errors * 5 >= h.requests {
                THEME.fail
            } else {
                THEME.warn
            },
        ));
    }
    main.hits
        .push(kit::row(below, 0), ClickTarget::Go(Screen::Requests));
    let list = kit::heading(frame, below, "Requests", note);
    if look.screens.feed.len() == 0 && look.view.in_flight.is_empty() {
        kit::put(
            frame.buffer_mut(),
            kit::row(list, 0),
            Line::from(muted(" None yet. Start a client with `llmux run`.")),
        );
        return;
    }
    requests::draw_latest(frame, list, look, main);
}

/// A line of the quota block.
#[derive(Debug, Clone, PartialEq)]
enum Row {
    Provider(usize),
    /// An account that can serve or will again soon, by its index.
    Account(usize),
    /// The others of a provider, in one line.
    Others(usize),
}

fn quota_rows(look: &Look, providers: &[Provider], accounts: bool) -> Vec<Row> {
    let mut rows = Vec::new();
    for (p, provider) in providers.iter().enumerate() {
        rows.push(Row::Provider(p));
        if !accounts {
            continue;
        }
        // The one in use first; the others keep the display order, so rows
        // do not jump as requests come and go.
        let mut shown: Vec<usize> = provider
            .ready
            .iter()
            .chain(&provider.waiting)
            .copied()
            .collect();
        shown.sort_by_key(|&i| {
            let id = &look.view.snapshot.accounts[i].id;
            !look.view.snapshot.is_current(id)
        });
        rows.extend(shown.into_iter().map(Row::Account));
        if !provider.held.is_empty() || !provider.signed_out.is_empty() {
            rows.push(Row::Others(p));
        }
    }
    rows
}

const MARK: usize = 0;
const NAME: usize = 1;
const BAR: usize = 2;
const LEFT: usize = 3;
const RESETS: usize = 4;
const DRY: usize = 5;
const FABLE: usize = 6;
const STATE: usize = 7;

fn draw_quota(
    frame: &mut Frame,
    area: Rect,
    look: &Look,
    providers: &[Provider],
    rows: &[Row],
    main: &mut MainChrome,
) {
    let view = look.view;
    if providers.is_empty() {
        let body = kit::heading(frame, area, "Quota", Vec::new());
        kit::put(
            frame.buffer_mut(),
            kit::row(body, 0),
            Line::from(" No account yet. Press a, then n to sign in."),
        );
        return;
    }
    let used = matches!(look.ctx.quota_display, crate::config::QuotaDisplay::Used);
    let claude = view.show_fable_weekly && providers.iter().any(|p| p.group.as_str() == "claude");
    let on = |shown: bool, width: u16| if shown { width } else { u16::MAX };
    let names = view
        .snapshot
        .accounts
        .iter()
        .map(|a| twolab_tui::text::width(&look.account(&a.id.0)))
        .max()
        .unwrap_or(0)
        .clamp(8, 22) as u16;
    let mut cols = vec![Col::left("", 0, 0); 8];
    cols[MARK] = Col::left("", 1, 0);
    cols[NAME] = Col::left("", names, 0);
    cols[BAR] = Col::left("", 26, 2);
    cols[LEFT] = Col::right(if used { "used" } else { "left" }, 4, 0);
    cols[RESETS] = Col::right("resets", 11, 1);
    cols[DRY] = Col::right("runs out", 9, 0);
    cols[FABLE] = Col::right("Fable", on(claude, 7), 3);
    cols[STATE] = Col::left("now", 0, 4);
    let inner = Rect {
        x: area.x + 2,
        width: area.width.saturating_sub(2),
        ..area
    };
    let table = Columns::fit(cols, inner.width, 12);
    kit::put(
        frame.buffer_mut(),
        kit::row(area, 0),
        Line::from(vec![Span::raw(" "), bold("Quota")]),
    );
    if rows.iter().any(|r| matches!(r, Row::Account(_))) {
        table.head(frame.buffer_mut(), kit::row(inner, 0));
    }
    for (y, row) in rows.iter().enumerate() {
        let y = 1 + y as u16;
        let line = kit::row(area, y);
        if line.height == 0 {
            break;
        }
        match row {
            Row::Provider(p) => {
                let p = &providers[*p];
                let name = provider_name(p.group.as_str()).to_string();
                let mut spans = vec![
                    Span::raw(" "),
                    Span::styled(
                        name,
                        ui::group_color(Some(p.group.as_str())).add_modifier(Modifier::BOLD),
                    ),
                    Span::raw("  "),
                ];
                if let Some(left) = p.left {
                    let word = if used { "used" } else { "left" };
                    spans.push(bold(percent(look, 1.0 - left)));
                    spans.push(muted(format!(" {word}  ")));
                }
                spans.extend(accounts::outlook_sentence(p));
                if rows.iter().all(|r| matches!(r, Row::Provider(_))) {
                    spans.push(muted(format!("  {} of {} ready", p.ready.len(), p.len())));
                }
                spans.extend(serving(look, p));
                kit::put(frame.buffer_mut(), line, Line::from(spans));
                main.hits.push(line, ClickTarget::Go(Screen::Accounts));
            }
            Row::Account(i) => {
                table.row(frame.buffer_mut(), kit::row(inner, y), cells(look, *i));
                if let Some(at) = look.ctx.order.iter().position(|o| o == i) {
                    main.hits.push(line, ClickTarget::AccountRow(at));
                }
            }
            Row::Others(p) => {
                let p = &providers[*p];
                let x = table.slot(NAME).map_or(0, |(x, _)| x);
                let at = Rect {
                    x: inner.x + x,
                    width: inner.width.saturating_sub(x),
                    ..kit::row(inner, y)
                };
                kit::put(frame.buffer_mut(), at, others(look, p));
                main.hits.push(line, ClickTarget::Go(Screen::Accounts));
            }
        }
    }
}

/// How a provider's requests are changed on the way, where they are.
fn serving(look: &Look, p: &Provider) -> Vec<Span<'static>> {
    let mut parts = Vec::new();
    match p.group.as_str() {
        "codex" if look.view.codex.available => {
            parts.push(format!("default model {}", look.view.codex.model));
            if let Some(effort) = &look.view.codex.effort {
                parts.push(format!("effort always {effort}"));
            }
            if look.view.codex.fast {
                parts.push("fast".into());
            }
        }
        "grok" if look.view.grok.available => {
            if let Some(effort) = &look.view.grok.effort {
                parts.push(format!("effort always {effort}"));
            }
        }
        _ => {}
    }
    if parts.is_empty() {
        Vec::new()
    } else {
        vec![muted(format!("  {}", parts.join(", ")))]
    }
}

fn cells(look: &Look, i: usize) -> Vec<Line<'static>> {
    let account = &look.view.snapshot.accounts[i];
    let current = look.view.snapshot.is_current(&account.id);
    let mut row = vec![Line::default(); 8];
    row[MARK] = Line::from(if current {
        colored("▸", THEME.ok)
    } else {
        Span::raw("")
    });
    let name = look.account(&account.id.0);
    row[NAME] = Line::from(if current { bold(name) } else { Span::raw(name) });
    match pace::week_of(account, look.view, look.ctx.now) {
        Some(week) => {
            row[BAR] = week_bar(look, i, &week, 26);
            row[LEFT] = Line::from(percent(look, week.used));
            row[RESETS] = Line::from(muted(reset(look, week.resets_in)));
            row[DRY] = dry(look, i, &week);
        }
        None => row[BAR] = Line::from(muted(accounts::no_week(account, None))),
    }
    row[FABLE] = fable(look, account);
    row[STATE] = Line::from(state(look.view, look.ctx, i));
    row
}

/// `paused  ada 49%, alan 86%    signed out  grace, linus`.
fn others(look: &Look, p: &Provider) -> Line<'static> {
    let accounts = &look.view.snapshot.accounts;
    let short = |i: usize| {
        let name = look.account(&accounts[i].id.0);
        name.split('@').next().unwrap_or(&name).to_string()
    };
    let mut spans = Vec::new();
    if !p.held.is_empty() {
        let list: Vec<String> = p
            .held
            .iter()
            .map(
                |&i| match pace::week_of(&accounts[i], look.view, look.ctx.now) {
                    Some(week) => format!("{} {}", short(i), percent(look, week.used)),
                    None => short(i),
                },
            )
            .collect();
        spans.push(muted(format!("paused  {}", list.join(", "))));
    }
    if !p.signed_out.is_empty() {
        if !spans.is_empty() {
            spans.push(Span::raw("    "));
        }
        let list: Vec<String> = p.signed_out.iter().map(|&i| short(i)).collect();
        let text = format!("signed out  {}", list.join(", "));
        // One that is not paused should be serving.
        let wanted = p.signed_out.iter().any(|&i| !accounts[i].paused);
        spans.push(if wanted {
            colored(text, THEME.fail)
        } else {
            muted(text)
        });
    }
    Line::from(spans)
}

/// Today's and yesterday's sums, on the daemon's calendar.
fn days(look: &Look) -> (Sum, Sum) {
    let today = look.view.today(look.ctx.now);
    let days = buckets(look.view, UsageGran::Day, 8);
    let sum = |day: u64| {
        days.iter()
            .find(|b| b.id == day)
            .map(|b| b.sum())
            .unwrap_or_default()
    };
    (sum(today), sum(today.saturating_sub(1)))
}

fn today_line(look: &Look) -> Line<'static> {
    let (today, yesterday) = days(look);
    Line::from(vec![
        Span::raw(" "),
        bold("Today"),
        Span::raw("  "),
        bold(today.cost.text()),
        muted(format!(
            "  {} requests  {} tokens  yesterday {}",
            kit::count(today.requests),
            format::human_count(today.tokens()),
            yesterday.cost.text()
        )),
    ])
}

fn draw_today(frame: &mut Frame, area: Rect, look: &Look, main: &mut MainChrome) {
    main.hits.push(area, ClickTarget::Go(Screen::Usage));
    let (today, yesterday) = days(look);
    let area = Rect {
        width: area.width.saturating_sub(1),
        ..area
    };
    let head = kit::row(area, 0);
    kit::put(
        frame.buffer_mut(),
        head,
        Line::from(vec![
            bold("Today"),
            Span::raw("  "),
            bold(today.cost.text()),
            muted(format!("  yesterday {}", yesterday.cost.text())),
        ]),
    );
    kit::put(
        frame.buffer_mut(),
        kit::row(area, 1),
        Line::from(muted(format!(
            "{} requests, {} tokens, priced as API use",
            kit::count(today.requests),
            format::human_count(today.tokens())
        ))),
    );
    let mut models: Vec<(String, String, Sum)> = Vec::new();
    let day = look.view.today(look.ctx.now);
    for r in buckets(look.view, UsageGran::Day, 8)
        .iter()
        .filter(|b| b.id == day)
        .flat_map(|b| &b.rows)
    {
        let bucket = super::usage::Bucket {
            id: 0,
            label: "",
            rows: vec![*r],
        };
        models.push((r.group.clone(), r.model.clone(), bucket.sum()));
    }
    models.sort_by(|a, b| b.2.cost.usd.total_cmp(&a.2.cost.usd));
    // The models get at most half; the hours the rest.
    let list = (models.len() as u16)
        .min(6)
        .min(area.height.saturating_sub(4) / 2);
    let chart = Rect {
        y: area.y + 3,
        height: area.height.saturating_sub(3 + list + 2),
        ..area
    };
    if chart.height >= 2 {
        draw_hours(frame, chart, look);
    }
    let rows = kit::below(area, area.height - list);
    let most = models.first().map_or(0.0, |m| m.2.cost.usd);
    for (y, (group, model, sum)) in models.iter().take(usize::from(list)).enumerate() {
        let line = kit::row(rows, y as u16);
        let name = look.model(Some(group), Some(model), None);
        kit::put(frame.buffer_mut(), Rect { width: 20, ..line }, name);
        let color = ui::group_color(Some(group)).fg.unwrap_or(REST);
        let width = line.width.saturating_sub(20 + 10 + 10);
        let share = if most > 0.0 { sum.cost.usd / most } else { 0.0 };
        let bar = kit::bar_spans(
            Bar {
                share,
                even: None,
                color,
            },
            width,
        );
        kit::put(
            frame.buffer_mut(),
            Rect {
                x: line.x + 21,
                width,
                ..line
            },
            Line::from(bar),
        );
        let numbers = Rect {
            x: line.x + 21 + width,
            width: line.width.saturating_sub(21 + width),
            ..line
        };
        kit::put_right(
            frame.buffer_mut(),
            numbers,
            Line::from(vec![
                Span::raw(sum.cost.text()),
                muted(format!("{:>8}", format::human_count(sum.requests))),
            ]),
        );
    }
}

/// Cost by hour over the last day, coloured by provider.
fn draw_hours(frame: &mut Frame, area: Rect, look: &Look) {
    let hours = buckets(look.view, UsageGran::Hour, 24);
    let plot = Rect {
        height: area.height - 1,
        ..area
    };
    let stacks: Vec<Stack> = hours
        .iter()
        .map(|b| {
            crate::routing::BackendGroup::ALL
                .iter()
                .map(|g| {
                    let mut cost = kit::Cost::default();
                    for r in b.rows.iter().filter(|r| r.group == g.as_str()) {
                        cost.add(r.cost_usd, r.priced, r.group_rate);
                    }
                    let color = ui::group_color(Some(g.as_str())).fg;
                    (cost.usd, color.unwrap_or(REST))
                })
                .collect()
        })
        .collect();
    let max = hours.iter().map(|b| b.sum().cost.usd).fold(0.0, f64::max);
    if max <= 0.0 {
        return;
    }
    let slot = (plot.width / hours.len().max(1) as u16).clamp(1, 3);
    let (width, gap) = if slot > 1 { (slot - 1, 1) } else { (1, 0) };
    let rects = kit::chart(frame, plot, &stacks, max, width, gap);
    let labels = Rect {
        y: plot.bottom(),
        height: 1,
        width: rects.last().map_or(0, |r| r.right() - plot.x).max(20),
        ..area
    }
    .intersection(area);
    kit::put(
        frame.buffer_mut(),
        labels,
        Line::from(muted(format!("{} hours ago", hours.len() - 1))),
    );
    kit::put_right(frame.buffer_mut(), labels, Line::from(muted("now")));
    // Under the columns, not beside them: a narrow screen has no room there.
    let most = format!("most {} an hour", kit::money(max));
    let width = cells::width(&most) as u16;
    if labels.width >= width + 24 {
        let middle = Rect {
            x: labels.x + (labels.width - width) / 2,
            width,
            ..labels
        };
        kit::put(frame.buffer_mut(), middle, Line::from(muted(most)));
    }
}

/// `Grok ada@example.com`: one person can have the same name at several providers.
fn with_provider(look: &Look, id: &str) -> String {
    let accounts = &look.view.snapshot.accounts;
    let name = look.account(id);
    match accounts.iter().find(|a| a.id.0 == id) {
        Some(a) => format!("{} {name}", provider_name(a.group.as_str())),
        None => name,
    }
}

/// Everything that is wrong now, worst first.
pub(crate) fn wrong(look: &Look) -> Vec<Span<'static>> {
    let mut found: Vec<(u8, Span<'static>)> = triage::health_verdict(look.view, look.ctx.now)
        .iter()
        .map(|c| {
            let mut text = c.text.clone();
            if let Some(account) = &c.account {
                text = format!("{text}: {}", with_provider(look, account));
            }
            match c.level {
                triage::VerdictLevel::Fail => (0, colored(text, THEME.fail)),
                _ => (3, colored(text, THEME.warn)),
            }
        })
        .collect();
    for p in pace::providers(look.view, &look.ctx.order, &look.ctx.gates, look.ctx.now) {
        let name = provider_name(p.group.as_str());
        let resting = p
            .waiting
            .iter()
            .chain(&p.signed_out)
            .any(|&i| !look.view.snapshot.accounts[i].paused);
        if p.ready.is_empty() && resting {
            found.push((
                0,
                colored(format!("{name} has no account that can serve"), THEME.fail),
            ));
        } else if let Outlook::Dry { dry, short } = p.outlook {
            let soon = dry < Duration::from_secs(12 * 3_600);
            found.push((
                if soon { 1 } else { 2 },
                colored(
                    format!(
                        "{name} runs out in {}, {} before its next reset",
                        pace::span(dry),
                        pace::span(short)
                    ),
                    if soon { THEME.crit } else { THEME.warn },
                ),
            ));
        }
    }
    found.sort_by_key(|(rank, _)| *rank);
    found.into_iter().map(|(_, span)| span).collect()
}

/// The top row: what is wrong, as much of it as fits in `room` cells and
/// how much more there is, or that all is well.
pub(crate) fn status(look: &Look, room: usize) -> Vec<Span<'static>> {
    let mut wrong = wrong(look);
    let Some(worst) = wrong.first_mut() else {
        return vec![colored("All good", THEME.ok)];
    };
    worst.style = worst.style.add_modifier(Modifier::BOLD);
    // The last word, with the key that lists them all.
    let more = |n: usize| format!("    and {n} more, ! lists them");
    let total = wrong.len();
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut used = 0;
    for (i, span) in wrong.into_iter().enumerate() {
        let after = match total - i - 1 {
            0 => 0,
            n => cells::width(&more(n)),
        };
        let gap = if i == 0 { 0 } else { 4 };
        if i > 0 && used + gap + cells::width(&span.content) + after > room {
            spans.push(muted(more(total - i)));
            break;
        }
        used += gap + cells::width(&span.content);
        spans.push(Span::raw(" ".repeat(gap)));
        spans.push(span);
    }
    spans
}

/// `!`: all of it, one under the other.
pub(crate) fn draw_wrong(frame: &mut Frame, look: &Look, main: &mut MainChrome) {
    let wrong = wrong(look);
    let rows = wrong.len().max(1) as u16;
    let Some(inner) = ui::footer_card(frame, &mut main.hits, rows, "Wrong now", THEME.accent)
    else {
        return;
    };
    if wrong.is_empty() {
        kit::put(
            frame.buffer_mut(),
            kit::row(inner, 0),
            Line::from(vec![Span::raw(" "), colored("Nothing. All good", THEME.ok)]),
        );
    }
    for (y, span) in wrong.into_iter().enumerate().take(inner.height.into()) {
        kit::put(
            frame.buffer_mut(),
            kit::row(inner, y as u16),
            Line::from(vec![Span::raw(" "), span]),
        );
    }
}
