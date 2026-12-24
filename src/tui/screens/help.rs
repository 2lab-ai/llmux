//! The keys of each screen: one table, read by the footer, which shows what
//! fits, and by `?`, which shows them all.

use super::usage::By;
use super::{Screen, Screens};

pub(crate) type Keys = Vec<(&'static str, &'static str)>;

/// The keys that work on `screen` as it is now.
pub(crate) fn keys(screen: Screen, screens: &Screens) -> Keys {
    match screen {
        Screen::Home => vec![
            ("Enter", "requests"),
            ("e", "failed requests"),
            ("a", "accounts"),
            ("u", "left or used"),
            ("t", "resets: how long or when"),
        ],
        Screen::Accounts => vec![
            ("Enter", "what to do with it"),
            ("p", "pause"),
            ("L", "limits"),
            ("d", "pool"),
            ("f", "read quotas again"),
            ("R", "use a reset credit"),
            ("n", "sign in"),
            ("a", "add an API key"),
            ("r", "remove"),
            ("i", "everything about it"),
            ("o", "order"),
            ("u", "left or used"),
            ("t", "resets: how long or when"),
        ],
        Screen::Requests if screens.requests.by_session => vec![
            ("Enter", "its requests"),
            ("g", "single requests"),
            ("/", "filter"),
            ("b", "read further back"),
        ],
        Screen::Requests => vec![
            ("Enter", "open in full"),
            ("/", "filter"),
            ("e", "failed only"),
            ("u", "what people typed"),
            ("g", "by conversation"),
            ("b", "read further back"),
        ],
        Screen::Usage if screens.usage.by == By::Key => vec![
            ("s", "split by"),
            ("w", "how far back"),
            ("f", "models"),
            ("r", "ask again"),
        ],
        Screen::Usage if screens.usage.by == By::Account => vec![
            ("s", "split by"),
            ("w", "24 or 72 hours"),
            ("g", "hour, day, month"),
            ("m", "cost, tokens, requests"),
        ],
        Screen::Usage => vec![
            ("s", "split by"),
            ("←→", "one day"),
            ("g", "hour, day, month"),
            ("m", "cost, tokens, requests"),
        ],
        Screen::Speed => vec![("d", "how many days")],
        Screen::Logs => vec![
            ("/", "filter"),
            ("w", "warnings and errors"),
            ("n N", "next, previous warning"),
            ("x", "fold lines like this"),
            ("a", "every line"),
            ("Enter", "its request"),
            ("y", "copy the line"),
            ("End", "follow"),
        ],
        Screen::Settings => vec![("Enter", "change"), ("d", "back to default"), ("/", "find")],
    }
}

/// The keys that work everywhere.
pub(crate) const EVERYWHERE: &[(&str, &str)] = &[
    ("1-7 Tab", "screens"),
    ("Esc", "back, then Home"),
    (":", "do anything by name"),
    ("!", "what is wrong now"),
    ("?", "keys"),
    ("v", "select text with the mouse"),
    ("q", "quit"),
];

/// Letters from Home that open a screen.
pub(crate) const LETTERS: &[(&str, &str)] = &[
    ("a", "accounts"),
    ("r /", "requests, filter"),
    ("s", "conversations"),
    ("g U", "usage"),
    ("K", "usage by client key"),
    ("p", "speed"),
    ("l", "logs"),
    ("c", "settings"),
];

/// What the signs beside and inside the rows mean.
pub(crate) const MARKS: &[(&str, &str)] = &[
    ("▸", "serves the next request"),
    ("│ in a bar", "where an even pace would be"),
    ("orange bar", "empty before its reset"),
];

pub(crate) const LISTS: &[(&str, &str)] = &[
    ("↑↓ j k", "move"),
    ("PgUp PgDn", "a page"),
    ("Home End", "first, last"),
    ("click", "select, again to open"),
    ("right-click", "an account's menu"),
];
