//! `:` — everything the dashboard can do, by name. Typing narrows the list;
//! Enter does it.

use crossterm::event::KeyCode;
use ratatui::text::{Line, Span};
use ratatui::Frame;

use super::kit::{self, muted};
use super::usage::By;
use super::{Look, Screen};
use crate::settings::SETTINGS;
use crate::tui::ui::{self, ClickTarget, MainChrome, THEME};

#[derive(Debug, Default)]
pub(crate) struct Palette {
    pub at: usize,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Do {
    Go(Screen),
    Usage(By),
    Conversations,
    Failed,
    Setting(&'static str),
    SignIn,
    AddKey,
    RefreshQuota,
    Used,
    Reset,
    CopyMode,
    Reload,
    Help,
    Wrong,
    Quit,
}

/// Everything, `(what, key, action)`. `attached` leaves out what only the
/// daemon's own terminal can do.
fn all(attached: bool) -> Vec<(String, &'static str, Do)> {
    let mut list: Vec<(String, &'static str, Do)> = Screen::ALL
        .iter()
        .zip(["1", "2", "3", "4", "5", "6", "7"])
        .map(|(s, key)| (s.name().to_string(), key, Do::Go(*s)))
        .collect();
    list.extend([
        ("Failed requests".into(), "", Do::Failed),
        ("Conversations".into(), "s", Do::Conversations),
        ("Usage by account".into(), "", Do::Usage(By::Account)),
        ("Usage by client key".into(), "K", Do::Usage(By::Key)),
        ("Sign in to an account".into(), "", Do::SignIn),
        ("Add an Anthropic API key".into(), "", Do::AddKey),
        ("Read every quota again".into(), "", Do::RefreshQuota),
        ("Quota bars: left or used".into(), "u", Do::Used),
        ("Resets: how long or when".into(), "t", Do::Reset),
        ("Select text with the mouse".into(), "v", Do::CopyMode),
        ("What is wrong now".into(), "!", Do::Wrong),
        ("Keys".into(), "?", Do::Help),
        ("Quit".into(), "q", Do::Quit),
    ]);
    if !attached {
        list.push(("Read accounts from the config file".into(), "R", Do::Reload));
    }
    list.extend(SETTINGS.iter().map(|s| {
        (
            format!("Setting: {}, {}", s.section, s.name),
            "",
            Do::Setting(s.key),
        )
    }));
    list
}

/// Entries that contain every typed word, in their order.
pub(crate) fn matching(typed: &str, attached: bool) -> Vec<(String, &'static str, Do)> {
    let words: Vec<String> = typed.split_whitespace().map(str::to_lowercase).collect();
    let mut found: Vec<_> = all(attached)
        .into_iter()
        .filter(|(name, _, _)| {
            let name = name.to_lowercase();
            words.iter().all(|w| name.contains(w.as_str()))
        })
        .collect();
    // What starts with the typed text is meant more often.
    if let Some(first) = words.first() {
        found.sort_by_key(|(name, _, _)| !name.to_lowercase().starts_with(first.as_str()));
    }
    found
}

impl Palette {
    /// Move, or run (`Some`). Typing is the text field's.
    pub(crate) fn key(&mut self, code: KeyCode, typed: &str, attached: bool) -> Option<Do> {
        let found = matching(typed, attached);
        let last = found.len().saturating_sub(1);
        self.at = self.at.min(last);
        match code {
            KeyCode::Up => self.at = self.at.saturating_sub(1),
            KeyCode::Down => self.at = (self.at + 1).min(last),
            KeyCode::Enter => return found.get(self.at).map(|(_, _, d)| *d),
            _ => {}
        }
        None
    }
}

pub(crate) fn draw(frame: &mut Frame, look: &Look, main: &mut MainChrome) {
    const ROWS: u16 = 12;
    let chrome = look.chrome;
    let found = matching(chrome.field.text(), chrome.attach.is_some());
    let Some(inner) = ui::footer_card(frame, &mut main.hits, ROWS + 1, "Do", THEME.accent) else {
        return;
    };
    let field = kit::row(inner, 0);
    let mut spans = vec![Span::raw(" ")];
    let width = field.width.saturating_sub(2);
    spans.extend(ui::field_line(&chrome.field, "a screen, an action, a setting", width).spans);
    main.field_width = Some(width);
    kit::put(frame.buffer_mut(), field, Line::from(spans));
    let list = kit::below(inner, 1);
    let at = look.screens.palette.at.min(found.len().saturating_sub(1));
    let top = (at + 1).saturating_sub(usize::from(list.height));
    for (y, i) in (top..found.len())
        .take(usize::from(list.height))
        .enumerate()
    {
        let (name, key, _) = &found[i];
        let line = kit::row(list, y as u16);
        kit::put(
            frame.buffer_mut(),
            line,
            Line::from(vec![Span::raw(format!("  {name}"))]),
        );
        kit::put_right(
            frame.buffer_mut(),
            line,
            Line::from(vec![muted(*key), Span::raw("  ")]),
        );
        if i == at {
            kit::select(frame.buffer_mut(), line);
        }
        main.hits.push(line, ClickTarget::EditOption(i));
    }
    if found.is_empty() {
        kit::put(
            frame.buffer_mut(),
            kit::row(list, 0),
            Line::from(muted("  nothing by that name")),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_narrow_and_the_start_of_a_name_wins() {
        assert_eq!(matching("log", true)[0].2, Do::Go(Screen::Logs));
        assert_eq!(matching("codex fast", true)[0].2, Do::Setting("codex.fast"));
        assert_eq!(matching("usage key", true)[0].2, Do::Usage(By::Key));
        assert!(matching("no such thing", true).is_empty());
        assert!(!matching("", true).iter().any(|e| e.2 == Do::Reload));
        assert!(matching("", false).iter().any(|e| e.2 == Do::Reload));
    }

    #[test]
    fn enter_runs_the_marked_entry_and_the_mark_stays_in_the_list() {
        let mut palette = Palette { at: 40 };
        assert_eq!(
            palette.key(KeyCode::Enter, "quit", true),
            Some(Do::Quit),
            "typing shortened the list"
        );
        palette.key(KeyCode::Down, "", true);
        assert_eq!(palette.at, 1);
    }
}
