//! Will the quota last? What the dashboard says about each provider: which
//! accounts can serve, how much of the week they have left, and when they
//! run out if the week goes on as it began.
//!
//! The forecast is a straight line from the start of an account's window: an
//! account that used 40 % in two days uses the rest in three. It knows
//! nothing about nights or weekends, so it is worded as a pace, never as a
//! promise, and says nothing until enough of the window has passed.

use std::time::{Duration, SystemTime};

use crate::routing::BackendGroup;
use crate::scheduler::select::{self, IneligibleReason};
use crate::scheduler::window::QuotaWindow;
use crate::scheduler::AccountSnapshot;
use crate::tui::view::DashboardView;

const WEEK: Duration = Duration::from_secs(7 * 86_400);
/// Too little of a window to tell a pace from: 5 % of a week, 8 h 24 min.
const TOO_EARLY: Duration = Duration::from_secs(7 * 86_400 / 20);

/// What a window's pace leads to.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Outlook {
    /// No weekly window, or too early to tell.
    Unknown,
    /// The quota outlives the window.
    Lasts,
    /// It runs out in `dry`, `short` before it comes back.
    Dry { dry: Duration, short: Duration },
}

/// One account's weekly quota.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Week {
    /// Share used, `0.0..=1.0`.
    pub used: f64,
    /// Share llmux may still use: up to the account's ceiling.
    pub left: f64,
    /// Share that would be left at an even pace.
    pub even: Option<f64>,
    pub resets_in: Duration,
    /// Share used per second so far; `None` when it is too early.
    rate: Option<f64>,
    pub outlook: Outlook,
}

impl Week {
    /// `weekly` is false for a provider whose window is not a week long
    /// (Gemini): its start is unknown, so it has a level and no pace.
    pub(crate) fn of(window: &QuotaWindow, ceiling: f64, weekly: bool, now: SystemTime) -> Week {
        let used = window.effective_utilization(now).clamp(0.0, 1.0);
        let left = (ceiling - used).max(0.0);
        let resets_in = window.resets_at.duration_since(now).unwrap_or_default();
        let passed = WEEK
            .checked_sub(resets_in)
            .filter(|_| weekly && !resets_in.is_zero());
        let rate = passed
            .filter(|p| *p >= TOO_EARLY)
            .map(|p| used / p.as_secs_f64());
        let outlook = match rate {
            None => Outlook::Unknown,
            Some(rate) => outlook(left, rate, resets_in),
        };
        Week {
            used,
            left,
            even: passed.map(|_| resets_in.as_secs_f64() / WEEK.as_secs_f64()),
            resets_in,
            rate,
            outlook,
        }
    }
}

fn outlook(left: f64, rate: f64, until: Duration) -> Outlook {
    if rate <= 0.0 {
        return Outlook::Lasts;
    }
    let dry = left / rate;
    if dry >= until.as_secs_f64() {
        return Outlook::Lasts;
    }
    let dry = Duration::from_secs_f64(dry);
    Outlook::Dry {
        dry,
        short: until - dry,
    }
}

/// The account's weekly quota, if a reading exists.
pub(crate) fn week_of(
    account: &AccountSnapshot,
    view: &DashboardView,
    now: SystemTime,
) -> Option<Week> {
    let (ceiling, _) = select::effective_limits(account, &view.select_params);
    let window = account.seven_day.as_ref()?;
    Some(Week::of(
        window,
        ceiling,
        account.group != BackendGroup::Gemini,
        now,
    ))
}

/// Why an account does not serve now, as the dashboard groups them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Standing {
    /// Can serve.
    Ready,
    /// Would serve, but its quota is used up, it is cooling down, or its
    /// quota has not been read lately. It comes back by itself.
    Waiting,
    /// Held by the operator: paused, saved for later, or a loan that ended.
    Held,
    /// Its login does not work: it needs a person.
    SignedOut,
}

pub(crate) fn standing(account: &AccountSnapshot, gate: Option<IneligibleReason>) -> Standing {
    // A paused account with a dead login reads as signed out: resuming it
    // would not make it serve.
    if !account.healthy {
        return Standing::SignedOut;
    }
    match gate {
        None => Standing::Ready,
        Some(
            IneligibleReason::Paused
            | IneligibleReason::Saved
            | IneligibleReason::LendEnded
            | IneligibleReason::NotInLane,
        ) => Standing::Held,
        Some(IneligibleReason::AuthUnhealthy) => Standing::SignedOut,
        Some(_) => Standing::Waiting,
    }
}

/// One provider's accounts, by what they can do. Numbers index
/// `snapshot.accounts`, in display order.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Provider {
    pub group: BackendGroup,
    pub ready: Vec<usize>,
    pub waiting: Vec<usize>,
    pub held: Vec<usize>,
    pub signed_out: Vec<usize>,
    /// Average share the ready accounts have left of their whole quota.
    pub left: Option<f64>,
    pub outlook: Outlook,
    /// The soonest moment a ready account's quota comes back.
    pub first_reset: Option<Duration>,
}

impl Provider {
    pub(crate) fn len(&self) -> usize {
        self.ready.len() + self.waiting.len() + self.held.len() + self.signed_out.len()
    }
}

/// Every provider that has an account. `order` and `gates` are the frame's
/// ([`crate::tui::triage`]), so the lists agree with the accounts table.
pub(crate) fn providers(
    view: &DashboardView,
    order: &[usize],
    gates: &[Option<IneligibleReason>],
    now: SystemTime,
) -> Vec<Provider> {
    BackendGroup::ALL
        .iter()
        .filter_map(|&group| {
            let mut p = Provider {
                group,
                ready: Vec::new(),
                waiting: Vec::new(),
                held: Vec::new(),
                signed_out: Vec::new(),
                left: None,
                outlook: Outlook::Unknown,
                first_reset: None,
            };
            for &i in order {
                let Some(account) = view.snapshot.accounts.get(i).filter(|a| a.group == group)
                else {
                    continue;
                };
                match standing(account, gates.get(i).copied().flatten()) {
                    Standing::Ready => p.ready.push(i),
                    Standing::Waiting => p.waiting.push(i),
                    Standing::Held => p.held.push(i),
                    Standing::SignedOut => p.signed_out.push(i),
                }
            }
            if p.len() == 0 {
                return None;
            }
            // The accounts everyone shares. One lent to a key serves only it.
            let weeks: Vec<Week> = p
                .ready
                .iter()
                .map(|&i| &view.snapshot.accounts[i])
                .filter(|a| a.pool.is_shared())
                .filter_map(|a| week_of(a, view, now))
                .collect();
            if !weeks.is_empty() {
                let n = weeks.len() as f64;
                p.left = Some(weeks.iter().map(|w| 1.0 - w.used).sum::<f64>() / n);
                p.first_reset = weeks.iter().map(|w| w.resets_in).min();
                // The traffic of all of them drains all of them: together
                // they last until what is left meets the sum of their paces.
                // One that began its week just now adds quota, not pace.
                let rate: f64 = weeks.iter().filter_map(|w| w.rate).sum();
                let left: f64 = weeks.iter().map(|w| w.left).sum();
                if let (true, Some(first)) = (rate > 0.0, p.first_reset) {
                    p.outlook = outlook(left, rate, first);
                } else if weeks.iter().any(|w| w.rate.is_some()) {
                    p.outlook = Outlook::Lasts;
                }
            }
            Some(p)
        })
        .collect()
}

/// `2d 6h`, `17h`, `45m`: the size of a wait, not its seconds.
pub(crate) fn span(d: Duration) -> String {
    let minutes = d.as_secs() / 60;
    let (days, hours, mins) = (minutes / 1_440, minutes % 1_440 / 60, minutes % 60);
    match (days, hours, mins) {
        (0, 0, m) => format!("{}m", m.max(1)),
        (0, h, m) if h < 10 && m > 0 => format!("{h}h {m}m"),
        (0, h, _) => format!("{h}h"),
        (d, 0, _) => format!("{d}d"),
        (d, h, _) => format!("{d}d {h}h"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scheduler::window::WindowSource;

    const HOUR: u64 = 3_600;

    fn at() -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_798_000_000)
    }

    fn week(used: f64, resets_in_hours: u64) -> Week {
        let now = at();
        Week::of(
            &QuotaWindow {
                utilization: used,
                resets_at: now + Duration::from_secs(resets_in_hours * HOUR),
                fetched_at: now,
                source: WindowSource::Headers,
            },
            0.99,
            true,
            now,
        )
    }

    fn hours(d: Duration) -> u64 {
        d.as_secs() / HOUR
    }

    /// Numbers read from the owner's daemon on 2026-12-24.
    #[test]
    fn a_pace_that_outruns_the_week_says_when_and_by_how_much() {
        // 43 % in 41 h: the rest in 53 h, and the week ends in 127 h.
        let Outlook::Dry { dry, short } = week(0.43, 127).outlook else {
            panic!("runs out");
        };
        assert_eq!((hours(dry), hours(short)), (53, 73));
        // 77 % used, but the week ends in 17 h: it lasts.
        assert_eq!(week(0.77, 17).outlook, Outlook::Lasts);
        assert_eq!(week(0.0, 100).outlook, Outlook::Lasts, "nothing used");
    }

    #[test]
    fn two_hours_into_a_week_there_is_no_pace_yet() {
        let fresh = week(0.14, 166);
        assert_eq!(fresh.outlook, Outlook::Unknown);
        assert!(fresh.even.is_some_and(|e| e > 0.98), "the mark is known");
    }

    #[test]
    fn a_window_that_is_not_a_week_has_a_level_and_no_pace() {
        let now = at();
        let window = QuotaWindow {
            utilization: 0.5,
            resets_at: now + Duration::from_secs(4 * HOUR),
            fetched_at: now,
            source: WindowSource::Headers,
        };
        let gemini = Week::of(&window, 0.99, false, now);
        assert_eq!((gemini.outlook, gemini.even), (Outlook::Unknown, None));
        assert!((gemini.left - 0.49).abs() < 1e-9);
    }

    #[test]
    fn spans_read_as_sizes() {
        for (secs, text) in [
            (20, "1m"),
            (45 * 60, "45m"),
            (2 * HOUR + 5 * 60, "2h 5m"),
            (17 * HOUR + 40 * 60, "17h"),
            (48 * HOUR, "2d"),
            (54 * HOUR, "2d 6h"),
        ] {
            assert_eq!(span(Duration::from_secs(secs)), text);
        }
    }
}
