//! Accounts: every account by provider, its quota, whether that lasts, and
//! what is wrong with it. The selected one is explained beside the list, and
//! every action works on it.

use std::time::{Duration, UNIX_EPOCH};

use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Wrap};
use ratatui::Frame;

use super::kit::{self, bold, colored, muted, Bar, Col, Columns, Cursor};
use super::pace::{self, Outlook, Provider, Week};
use super::{provider_name, Look};
use crate::routing::BackendGroup;
use crate::scheduler::select::{self, IneligibleReason};
use crate::scheduler::window::{classify_window_display, QuotaWindow, WindowDisplayState};
use crate::scheduler::AccountSnapshot;
use crate::tui::format;
use crate::tui::ui::{self, ClickTarget, FrameCtx, MainChrome, REST, THEME};
use crate::tui::view::{self, DashboardView};

/// The list's place. The selection counts accounts in display order.
#[derive(Debug, Default)]
pub(crate) struct Accounts {
    pub cursor: Cursor,
}

/// What an account is doing, in a few words, and how that is meant.
pub(crate) fn state(view: &DashboardView, ctx: &FrameCtx, i: usize) -> Vec<Span<'static>> {
    let account = &view.snapshot.accounts[i];
    let gate = ctx.gates.get(i).copied().flatten();
    let now = ctx.now;
    let left = |until: Option<std::time::SystemTime>| {
        until
            .and_then(|t| t.duration_since(now).ok())
            .map(format::countdown)
            .unwrap_or_default()
    };
    if !account.healthy {
        let cause = account
            .auth_failure
            .map_or("login refused", |f| f.cause.label());
        // Paused, it troubles nobody: said, not shouted.
        return if account.paused {
            vec![muted("paused, signed out")]
        } else {
            vec![colored(cause, THEME.fail)]
        };
    }
    let text = match gate {
        None => {
            let current = view.snapshot.is_current(&account.id);
            let mut spans = if account.in_flight > 0 {
                vec![colored(
                    format!("{} running", account.in_flight),
                    THEME.accent,
                )]
            } else if current {
                vec![Span::raw("next request")]
            } else {
                vec![muted("ready")]
            };
            if let Some(left) = select::login_expiring(account, now) {
                spans.push(colored(
                    format!(", login ends in {}", pace::span(left)),
                    THEME.warn,
                ));
            }
            return spans;
        }
        Some(IneligibleReason::Paused) => return vec![muted("paused")],
        Some(IneligibleReason::Saved) => return vec![muted("saved for later")],
        Some(IneligibleReason::LendEnded | IneligibleReason::NotInLane) => {
            return vec![muted("loan ended")]
        }
        Some(IneligibleReason::AuthUnhealthy) => return vec![colored("login refused", THEME.fail)],
        Some(IneligibleReason::CoolingDown) => format!("back in {}", left(account.cooldown_until)),
        Some(IneligibleReason::SevenDayOverThreshold) => "used up".into(),
        Some(IneligibleReason::UsageStale) => "quota not read lately".into(),
        Some(IneligibleReason::FableCoolingDown | IneligibleReason::FableWeeklyExhausted) => {
            "Fable used up".into()
        }
    };
    vec![colored(text, THEME.warn)]
}

/// The colour a week's bar has: by whether it lasts, not by how much is left.
/// 23 % with a day to go is fine; 57 % that runs dry on Friday is not.
pub(crate) fn week_color(week: &Week) -> Color {
    if week.left <= 0.0 {
        return THEME.crit;
    }
    match week.outlook {
        Outlook::Lasts => THEME.ok,
        Outlook::Dry { dry, .. } if dry < Duration::from_secs(12 * 3_600) => THEME.crit,
        Outlook::Dry { .. } => THEME.warn,
        // No pace to go by: the level has to do.
        Outlook::Unknown => match format::gauge_level(week.used) {
            format::GaugeLevel::Green => THEME.ok,
            format::GaugeLevel::Yellow => THEME.warn,
            format::GaugeLevel::Red => THEME.crit,
        },
    }
}

/// `used` or `left` of a share, as the dashboard is set to show it.
fn shown(look: &Look, used: f64) -> f64 {
    match look.ctx.quota_display {
        crate::config::QuotaDisplay::Used => used,
        crate::config::QuotaDisplay::Remaining => 1.0 - used,
    }
}

pub(crate) fn week_bar(look: &Look, i: usize, week: &Week, width: u16) -> Line<'static> {
    let even = week.even.map(|left| shown(look, 1.0 - left));
    Line::from(kit::bar_spans(
        Bar {
            share: shown(look, week.used),
            even,
            // Held back, it uses nothing up: a level, and no forecast.
            color: if held(look, i) {
                REST
            } else {
                week_color(week)
            },
        },
        width,
    ))
}

pub(crate) fn percent(look: &Look, used: f64) -> String {
    format::percent(shown(look, used))
}

/// `in 5d 7h`, or the moment itself.
pub(crate) fn reset(look: &Look, resets_in: Duration) -> String {
    if look.ctx.reset_absolute {
        format::absolute_label(look.ctx.now + resets_in, look.ctx.now, look.ctx.tz_offset)
    } else {
        format!("in {}", pace::span(resets_in))
    }
}

fn held(look: &Look, i: usize) -> bool {
    look.view.snapshot.accounts[i].paused
}

/// `in 2d 6h` when it runs out before the reset, `no` when it lasts.
pub(crate) fn dry(look: &Look, i: usize, week: &Week) -> Line<'static> {
    match week.outlook {
        _ if week.left <= 0.0 => Line::from(colored("used up", THEME.crit)),
        _ if held(look, i) => Line::default(),
        Outlook::Dry { dry, .. } => {
            Line::from(colored(format!("in {}", pace::span(dry)), week_color(week)))
        }
        Outlook::Lasts => Line::from(muted("no")),
        Outlook::Unknown => Line::default(),
    }
}

/// The Fable week beside a Claude account: the number, red when it holds
/// requests back.
pub(crate) fn fable(look: &Look, account: &AccountSnapshot) -> Line<'static> {
    if account.group != BackendGroup::Claude || !weekly(account) {
        return Line::default();
    }
    let Some(scoped) = account.fable_weekly() else {
        return Line::from(muted("unknown"));
    };
    let ceiling = select::effective_limits(account, &look.view.select_params).1;
    let used = scoped.window.effective_utilization(look.ctx.now);
    let text = percent(look, used);
    Line::from(if scoped.is_constraining(look.ctx.now, ceiling) {
        colored(text, THEME.crit)
    } else if used >= format::GAUGE_RED_AT {
        colored(text, THEME.warn)
    } else {
        Span::raw(text)
    })
}

/// It has a subscription's quota; a key is billed for what it uses.
fn weekly(account: &AccountSnapshot) -> bool {
    !matches!(account.credential_kind, "apikey" | "openrouter")
}

/// What stands where a bar would, for an account without a reading.
pub(crate) fn no_week(account: &AccountSnapshot, trouble: Option<&'static str>) -> &'static str {
    if weekly(account) {
        trouble.unwrap_or("not read yet")
    } else {
        "pays by use"
    }
}

/// Why there is no number, or why the number is old.
fn reading(
    look: &Look,
    account: &AccountSnapshot,
    window: &Option<QuotaWindow>,
) -> Option<&'static str> {
    let failures = look
        .view
        .poll_health(&account.id.0)
        .map_or(0, |h| h.consecutive_failures);
    match classify_window_display(
        window,
        look.ctx.now,
        look.view.select_params.usage_max_age,
        failures,
    ) {
        WindowDisplayState::Populated => None,
        WindowDisplayState::Cold => Some("not read yet"),
        WindowDisplayState::Stale => Some("an old reading"),
        WindowDisplayState::PollDegraded => Some("cannot be read"),
    }
}

/// A provider in one sentence.
pub(crate) fn outlook_sentence(p: &Provider) -> Vec<Span<'static>> {
    if p.ready.is_empty() {
        let why = if !p.waiting.is_empty() {
            colored("none can serve right now", THEME.fail)
        } else if p.signed_out.len() == p.len() {
            colored("every login needs renewing", THEME.fail)
        } else {
            muted("all paused")
        };
        return vec![why];
    }
    match (p.outlook, p.first_reset) {
        (Outlook::Dry { dry, short }, _) => vec![colored(
            format!(
                "runs out in {}, {} before the next reset",
                pace::span(dry),
                pace::span(short)
            ),
            if dry < Duration::from_secs(12 * 3_600) {
                THEME.crit
            } else {
                THEME.warn
            },
        )],
        (Outlook::Lasts, Some(reset)) => {
            vec![muted(format!(
                "lasts until the next reset in {}",
                pace::span(reset)
            ))]
        }
        (_, Some(reset)) => vec![muted(format!("next reset in {}", pace::span(reset)))],
        _ => Vec::new(),
    }
}

/// `3 of 8 can serve`, and why the others cannot.
fn census(p: &Provider) -> String {
    let mut parts = vec![format!("{} of {} can serve", p.ready.len(), p.len())];
    for (n, what) in [
        (p.waiting.len(), "waiting"),
        (p.held.len(), "paused"),
        (p.signed_out.len(), "signed out"),
    ] {
        if n > 0 {
            parts.push(format!("{n} {what}"));
        }
    }
    parts.join(", ")
}

const MARK: usize = 0;
const NAME: usize = 1;
const PLAN: usize = 2;
const POOL: usize = 3;
const STATE: usize = 4;
const BAR: usize = 5;
const LEFT: usize = 6;
const RESETS: usize = 7;
const DRY: usize = 8;
const FABLE: usize = 9;
const CREDITS: usize = 10;
const REQUESTS: usize = 11;
const TOKENS: usize = 12;

pub(crate) fn draw(frame: &mut Frame, area: Rect, look: &Look, main: &mut MainChrome) {
    let accounts = &look.view.snapshot.accounts;
    let sort = match look.chrome.account_sort {
        crate::tui::triage::AccountSort::Name => "by name",
        crate::tui::triage::AccountSort::Next => "in the order they are used",
    };
    let body = kit::heading(frame, area, "Accounts", vec![muted(sort)]);
    if accounts.is_empty() {
        let text = [
            " No account yet.",
            " n signs in to Claude, Codex, Grok, OpenRouter or Gemini.",
            " a adds an Anthropic API key.",
        ];
        for (y, line) in text.into_iter().enumerate() {
            kit::put(
                frame.buffer_mut(),
                kit::row(body, 1 + y as u16),
                Line::from(line),
            );
        }
        return;
    }
    let (list, about) = if body.width >= 170 {
        kit::columns(body, body.width - 58, 3)
    } else if body.height >= 26 {
        (
            Rect {
                height: body.height - 10,
                ..body
            },
            kit::below(body, body.height - 9),
        )
    } else {
        (body, Rect::default())
    };
    draw_list(frame, list, look, main);
    if about.width > 0 {
        let at = look.screens.accounts.cursor.at.min(accounts.len() - 1);
        if let Some(&i) = look.ctx.order.get(at) {
            let lines = explain(look, i);
            let inner = Rect {
                x: about.x + 1,
                width: about.width.saturating_sub(2),
                ..about
            };
            frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
        }
    }
}

/// A line of the list: a provider's heading, or an account by its place in
/// display order.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Row {
    Provider(usize),
    Account(usize),
}

fn draw_list(frame: &mut Frame, area: Rect, look: &Look, main: &mut MainChrome) {
    let view = look.view;
    let ctx = look.ctx;
    let accounts = &view.snapshot.accounts;
    let providers = pace::providers(view, &ctx.order, &ctx.gates, ctx.now);
    let mut rows = Vec::new();
    for (p, provider) in providers.iter().enumerate() {
        rows.push(Row::Provider(p));
        rows.extend(
            ctx.order
                .iter()
                .enumerate()
                .filter(|(_, &i)| accounts[i].group == provider.group)
                .map(|(at, _)| Row::Account(at)),
        );
    }
    let inner = Rect {
        width: area.width.saturating_sub(1),
        ..area
    };
    let plans = accounts.iter().any(|a| view.plans.contains_key(&a.id.0));
    // Only a subscription that is not everyone's says whose it is.
    let pools = accounts.iter().any(|a| !a.pool.is_shared());
    let credits = accounts
        .iter()
        .any(|a| view.usage_control(&a.id.0).is_some());
    let used = matches!(ctx.quota_display, crate::config::QuotaDisplay::Used);
    let on = |shown: bool, width: u16| if shown { width } else { u16::MAX };
    let names = accounts
        .iter()
        .map(|a| twolab_tui::text::width(&look.account(&a.id.0)))
        .max()
        .unwrap_or(0)
        .clamp(8, 24) as u16;
    let mut cols = vec![Col::left("", 0, 0); 13];
    cols[MARK] = Col::left("", 1, 0);
    cols[NAME] = Col::left("account", names, 0);
    cols[PLAN] = Col::left("plan", on(plans, 11), 5);
    cols[POOL] = Col::left("only for", on(pools, 14), 6);
    cols[STATE] = Col::left("now", 0, 0);
    cols[BAR] = Col::left("week", 20, 3);
    cols[LEFT] = Col::right(if used { "used" } else { "left" }, 4, 0);
    cols[RESETS] = Col::right("resets", 11, 1);
    cols[DRY] = Col::right("runs out", 9, 2);
    cols[FABLE] = Col::right("Fable", on(view.show_fable_weekly, 7), 4);
    cols[CREDITS] = Col::right("credits", on(credits, 7), 7);
    cols[REQUESTS] = Col::right("requests", 8, 9);
    cols[TOKENS] = Col::right("tokens", 7, 8);
    let table = Columns::fit(cols, inner.width.saturating_sub(1), 18);
    let shifted = |r: Rect| Rect {
        x: r.x + 1,
        width: r.width.saturating_sub(1),
        ..r
    };
    table.head(frame.buffer_mut(), shifted(kit::row(inner, 0)));
    let lines = kit::below(inner, 1);
    let height = usize::from(lines.height);
    let selected = look.screens.accounts.cursor.at.min(accounts.len() - 1);
    let at = rows
        .iter()
        .position(|r| *r == Row::Account(selected))
        .unwrap_or(0);
    let top = (at + 2)
        .saturating_sub(height)
        .min(rows.len().saturating_sub(height));
    for (y, row) in rows.iter().skip(top).take(height).enumerate() {
        let line = kit::row(lines, y as u16);
        match *row {
            Row::Provider(p) => {
                let p = &providers[p];
                let mut spans = vec![
                    Span::raw(" "),
                    Span::styled(
                        provider_name(p.group.as_str()).to_string(),
                        ui::group_color(Some(p.group.as_str())).add_modifier(Modifier::BOLD),
                    ),
                    Span::raw("  "),
                ];
                spans.extend(outlook_sentence(p));
                let census = Line::from(vec![Span::raw("  "), muted(census(p))]);
                let taken = twolab_tui::text::spans_width(&spans);
                let fits = taken + twolab_tui::text::line_width(&census) <= usize::from(line.width);
                kit::put(frame.buffer_mut(), line, Line::from(spans));
                if fits {
                    kit::put_right(frame.buffer_mut(), line, census);
                }
            }
            Row::Account(at) => {
                let i = ctx.order[at];
                table.row(frame.buffer_mut(), shifted(line), account_cells(look, i));
                if at == selected {
                    kit::select(frame.buffer_mut(), line);
                    let name = table.slot(STATE).map_or(4, |(x, _)| x + 1);
                    main.account_row = Some((line.x + name, line.y));
                }
                main.hits.push(line, ClickTarget::AccountRow(at));
            }
        }
    }
    let pos = twolab_tui::scrollbar::ScrollPos::of(rows.len(), height, top);
    super::draw_scrollbar(frame, lines, pos, main);
}

fn account_cells(look: &Look, i: usize) -> Vec<Line<'static>> {
    let view = look.view;
    let account = &view.snapshot.accounts[i];
    let current = view.snapshot.is_current(&account.id);
    let week = pace::week_of(account, view, look.ctx.now);
    let mut row = vec![Line::default(); 13];
    row[MARK] = Line::from(if current {
        colored("▸", THEME.ok)
    } else {
        Span::raw("")
    });
    let name = look.account(&account.id.0);
    row[NAME] = Line::from(if current { bold(name) } else { Span::raw(name) });
    let plan = view.plans.get(&account.id.0);
    let mut words = view::plan_cell(plan, account.credential_kind);
    if matches!(words.as_str(), "?" | "-") {
        words.clear();
    }
    // A personal subscription is the usual case and says nothing.
    let team = view::type_cell(plan);
    if !team.is_empty() {
        words = format!("{words} {team}").trim_start().to_string();
    }
    row[PLAN] = Line::from(muted(words));
    if !account.pool.is_shared() {
        let text = ui::pool_text(view, account, look.ctx, 14).unwrap_or_default();
        row[POOL] = Line::from(colored(text, THEME.accent));
    }
    row[STATE] = Line::from(state(look.view, look.ctx, i));
    let trouble = reading(look, account, &account.seven_day);
    match &week {
        Some(week) => {
            row[BAR] = week_bar(look, i, week, 20);
            row[LEFT] = Line::from(if trouble.is_some() {
                muted(percent(look, week.used))
            } else {
                Span::raw(percent(look, week.used))
            });
            row[RESETS] = Line::from(muted(reset(look, week.resets_in)));
            row[DRY] = dry(look, i, week);
        }
        None => row[BAR] = Line::from(muted(no_week(account, trouble))),
    }
    row[FABLE] = fable(look, account);
    let credits = view
        .usage_control(&account.id.0)
        .and_then(|c| c.available_resets);
    row[CREDITS] = match credits {
        Some(0) => Line::from(muted("0")),
        Some(n) => Line::from(n.to_string()),
        None => Line::default(),
    };
    let totals = view.totals_for(&account.id.0);
    row[REQUESTS] = Line::from(muted(format::human_count(totals.requests)));
    row[TOKENS] = Line::from(muted(format::human_count(totals.tokens())));
    row
}

/// The selected account, question by question: can it serve, will its quota
/// last, what can be done.
fn explain(look: &Look, i: usize) -> Vec<Line<'static>> {
    let view = look.view;
    let now = look.ctx.now;
    let account = &view.snapshot.accounts[i];
    let gate = look.ctx.gates.get(i).copied().flatten();
    let fact = |label: &str, value: Vec<Span<'static>>| {
        let mut spans = vec![muted(format!("{label:<11}"))];
        spans.extend(value);
        Line::from(spans)
    };
    let plain = |label: &str, value: String| fact(label, vec![Span::raw(value)]);
    let ago = |ms: u64| {
        let at = UNIX_EPOCH + Duration::from_millis(ms);
        format!(
            "{} ago",
            pace::span(now.duration_since(at).unwrap_or_default())
        )
    };
    let mut lines = vec![Line::from(vec![
        bold(ui::masked_name(&account.id.0, look.ctx.mask)),
        Span::raw("  "),
        muted(
            view.plans
                .get(&account.id.0)
                .and_then(view::plan_summary)
                .unwrap_or_default(),
        ),
    ])];
    lines.push(fact("now", state(look.view, look.ctx, i)));
    if let Some(failure) = account.auth_failure.filter(|_| !account.healthy) {
        lines.push(plain(
            "why",
            format!("{}, {}", failure.cause.why(), ago(failure.at_ms)),
        ));
        lines.push(plain(
            "to fix it",
            if failure.cause.needs_relogin() {
                "press n and sign in as this account".into()
            } else {
                failure.cause.fix(account.credential_kind)
            },
        ));
    } else if let Some(reason) = gate {
        lines.push(plain(
            "because",
            select::blocking_reason(account, reason, &view.select_params, now),
        ));
    }
    if let Some(week) = pace::week_of(account, view, now) {
        let mut value = vec![Span::raw(format!(
            "{} used, resets in {} ({})",
            format::percent(week.used),
            pace::span(week.resets_in),
            format::absolute_label(now + week.resets_in, now, look.ctx.tz_offset)
        ))];
        if let Some(trouble) = reading(look, account, &account.seven_day) {
            value.push(muted(format!(", {trouble}")));
        }
        lines.push(fact("week", value));
        let text = match week.outlook {
            Outlook::Dry { dry, short } => colored(
                format!(
                    "runs out in {}, {} early",
                    pace::span(dry),
                    pace::span(short)
                ),
                week_color(&week),
            ),
            Outlook::Lasts => Span::raw("lasts until the reset"),
            Outlook::Unknown => muted("too early in the week to tell"),
        };
        if week.even.is_some() {
            lines.push(fact("this pace", vec![text]));
        }
    }
    let limits = select::effective_limits(account, &view.select_params);
    let mut own = format!("stops at {}", format::percent(limits.0));
    if account.group == BackendGroup::Claude {
        own.push_str(&format!(", Fable at {}", format::percent(limits.1)));
    }
    let set = account.limits.seven_day_max.is_some() || account.limits.fable_weekly_max.is_some();
    lines.push(fact(
        "limits",
        vec![Span::raw(own), muted(if set { "  its own" } else { "" })],
    ));
    if let Some(label) = view
        .pool_labels
        .get(&account.id.0)
        .filter(|_| !account.pool.is_shared())
    {
        let until = account
            .lend_until
            .and_then(|t| t.duration_since(now).ok())
            .map(|d| format!(" for {} more", pace::span(d)))
            .unwrap_or_default();
        lines.push(plain("only for", format!("{}{until}", look.text(label))));
    }
    if view::has_usage_controls(account.credential_kind) {
        let text = view::reset_detail(view.usage_control(&account.id.0), now);
        lines.push(plain("credits", text));
    }
    if let Some(ms) = account.login_expires_at_ms {
        let at = UNIX_EPOCH + Duration::from_millis(ms);
        lines.push(plain(
            "login",
            match at.duration_since(now) {
                Ok(left) => format!("valid for {}", pace::span(left)),
                Err(_) => "ended".into(),
            },
        ));
    }
    if let Some(ms) = account.last_refresh_ms {
        lines.push(plain("renewed", ago(ms)));
    }
    if let Some(health) = view.poll_health(&account.id.0) {
        let last = health
            .last_ok
            .and_then(|t| now.duration_since(t).ok())
            .map_or_else(|| "never".into(), |d| format!("{} ago", pace::span(d)));
        let mut value = vec![Span::raw(last)];
        if health.consecutive_failures > 0 {
            value.push(colored(
                format!(", {} failed since", health.consecutive_failures),
                THEME.warn,
            ));
        }
        lines.push(fact("quota read", value));
    }
    let totals = view.totals_for(&account.id.0);
    lines.push(plain(
        "served",
        format!(
            "{} requests, {} failed",
            kit::count(totals.requests),
            kit::count(totals.errors)
        ),
    ));
    lines
}
