//! The daemon's log in memory: a bounded ring of tracing [`LogLine`]s, newest
//! last, numbered in arrival order. Warnings and errors have a ring of their
//! own, so a busy hour of routing lines never pushes out the one that says
//! what broke. Pure state — reading it is `ui::logs`'s work.

use std::collections::VecDeque;

use tracing::Level;

use crate::logging::LogLine;

/// Lines of every level kept (a few MB).
pub(crate) const LOG_CONSOLE_CAPACITY: usize = 5_000;
/// Warnings and errors kept beyond those.
pub(crate) const LOG_TROUBLE_CAPACITY: usize = 1_000;

#[derive(Debug, Default)]
pub(crate) struct LogConsole {
    capacity: usize,
    /// Back = newest. The number counts every line since the daemon started.
    lines: VecDeque<(u64, LogLine)>,
    /// Warnings and errors that `lines` has already dropped.
    trouble: VecDeque<(u64, LogLine)>,
    next: u64,
}

impl LogConsole {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            capacity,
            ..Self::default()
        }
    }

    pub(crate) fn push(&mut self, line: LogLine) {
        if self.lines.len() >= self.capacity {
            if let Some((seq, old)) = self.lines.pop_front() {
                if old.level <= Level::WARN {
                    if self.trouble.len() >= LOG_TROUBLE_CAPACITY {
                        self.trouble.pop_front();
                    }
                    self.trouble.push_back((seq, old));
                }
            }
        }
        self.lines.push_back((self.next, line));
        self.next += 1;
    }

    /// The number the next line will get: a reader that has everything asks
    /// for lines from here.
    pub(crate) fn next(&self) -> u64 {
        self.next
    }

    /// The newest `limit` lines numbered `from` or later, oldest first.
    pub(crate) fn since(&self, from: u64, limit: usize) -> Vec<(u64, LogLine)> {
        let mut newest: Vec<(u64, LogLine)> = self
            .lines
            .iter()
            .rev()
            .chain(self.trouble.iter().rev())
            .take_while(|(seq, _)| *seq >= from)
            .take(limit)
            .cloned()
            .collect();
        newest.reverse();
        newest
    }

    /// The newest `n` lines, oldest first.
    pub(crate) fn tail(&self, n: usize) -> impl DoubleEndedIterator<Item = &LogLine> {
        self.lines
            .iter()
            .skip(self.lines.len().saturating_sub(n))
            .map(|(_, line)| line)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(level: Level, text: &str) -> LogLine {
        LogLine {
            level,
            at: std::time::UNIX_EPOCH,
            target: "test".into(),
            message: text.into(),
            fields: Vec::new(),
        }
    }

    fn messages(lines: &[(u64, LogLine)]) -> Vec<&str> {
        lines.iter().map(|(_, l)| l.message.as_str()).collect()
    }

    #[test]
    fn ring_trims_oldest_and_tail_is_newest_last() {
        let mut console = LogConsole::new(3);
        for i in 0..5 {
            console.push(line(Level::INFO, &format!("l{i}")));
        }
        let all: Vec<&str> = console
            .tail(usize::MAX)
            .map(|l| l.message.as_str())
            .collect();
        assert_eq!(all, vec!["l2", "l3", "l4"], "capacity 3, oldest evicted");
        assert_eq!(console.next(), 5);
        assert_eq!(messages(&console.since(4, 10)), vec!["l4"]);
        assert!(console.since(5, 10).is_empty(), "nothing new");
        assert_eq!(messages(&console.since(0, 2)), vec!["l3", "l4"]);
    }

    #[test]
    fn a_warning_outlives_the_lines_that_push_it_out() {
        let mut console = LogConsole::new(2);
        console.push(line(Level::WARN, "login refused"));
        for i in 0..4 {
            console.push(line(Level::INFO, &format!("routing {i}")));
        }
        assert_eq!(
            messages(&console.since(0, 10)),
            vec!["login refused", "routing 2", "routing 3"]
        );
    }
}
