//! Tracing output routing. Three modes, chosen by the command path:
//!
//! - [`init_plain`] — fmt logs to stderr (every non-server command).
//! - [`init_server`] — `llmux server` without a TTY: fmt logs to stderr AND
//!   the channel bridge, so an attached dashboard can show the daemon's log.
//! - [`init_tui_bridge`] — installs ONLY the channel bridge: each event
//!   becomes one [`LogLine`], `try_send`-ed into a bounded channel the
//!   dashboard hub drains. Nothing writes to stdout/stderr in this mode —
//!   ratatui is the sole owner of the terminal.
//!
//! All modes respect `RUST_LOG` (default `info`).

use std::fmt::Write as _;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::sync::mpsc;
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::{Context, Layer, SubscriberExt as _};
use tracing_subscriber::util::SubscriberInitExt as _;
use tracing_subscriber::EnvFilter;

/// Bound for the tracing→TUI log channel. The layer drops events on a full
/// channel (best-effort observability — a stalled dashboard must never block
/// or backpressure the code that happened to emit a log line).
pub const LOG_CHANNEL_CAPACITY: usize = 512;

/// One tracing event, its parts kept apart so the log view can filter on them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogLine {
    pub level: Level,
    pub at: SystemTime,
    /// The module that logged it (`llmux::proxy::forward`).
    pub target: String,
    pub message: String,
    /// Every field but the message, in call order.
    pub fields: Vec<(String, String)>,
}

impl LogLine {
    /// `target: message field=value …` — one line, no ANSI escapes.
    pub fn text(&self) -> String {
        let mut text = format!("{}: {}", self.target, self.message);
        for (name, value) in &self.fields {
            let _ = write!(text, " {name}={value}");
        }
        text
    }

    /// The value of field `name`, if the event carried it.
    pub fn field(&self, name: &str) -> Option<&str> {
        self.fields
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }

    /// Read back one line of `server.log`, which [`init_server`] wrote. With
    /// colours (the default) the fields are marked by their escapes and come
    /// back apart; without them the rest of the line stays in `message`.
    /// `None` for a line that is not a log event (a panic, a wrapped value).
    pub fn parse(raw: &str) -> Option<LogLine> {
        const FIELD: &str = "\u{1b}[3m";
        let mut parts = raw.split(FIELD);
        let head = strip_ansi(parts.next()?);
        let (stamp, rest) = head.trim_start().split_once(' ')?;
        let at = parse_utc(stamp)?;
        let (level, rest) = rest.trim_start().split_once(' ')?;
        let level = level.parse::<Level>().ok()?;
        // The target holds `::` itself: the separator is the first `: `.
        let (target, message) = rest.trim_start().split_once(": ")?;
        let fields = parts
            .filter_map(|part| {
                let part = strip_ansi(part);
                let (name, value) = part.split_once('=')?;
                Some((name.to_string(), unquote(value.trim_end())))
            })
            .collect();
        Some(LogLine {
            level,
            at,
            target: target.to_string(),
            message: message.trim_end().to_string(),
            fields,
        })
    }
}

/// A `Debug`-printed string without its quotes; anything else as it is.
fn unquote(value: &str) -> String {
    serde_json::from_str::<String>(value).unwrap_or_else(|_| value.to_string())
}

/// `text` without its `ESC[…m` colour sequences.
fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("\u{1b}[") {
        out.push_str(&rest[..start]);
        rest = &rest[start + 2..];
        rest = match rest.find('m') {
            Some(end) => &rest[end + 1..],
            None => "",
        };
    }
    out.push_str(rest);
    out
}

/// `2026-12-24T09:55:12.536246Z`, the stamp tracing writes.
fn parse_utc(stamp: &str) -> Option<SystemTime> {
    let (date, time) = stamp.strip_suffix('Z')?.split_once('T')?;
    let mut date = date.splitn(3, '-').map(|n| n.parse::<i64>().ok());
    let (year, month, day) = (date.next()??, date.next()??, date.next()??);
    let (clock, fraction) = time.split_once('.').unwrap_or((time, "0"));
    let mut clock = clock.splitn(3, ':').map(|n| n.parse::<u64>().ok());
    let (h, m, s) = (clock.next()??, clock.next()??, clock.next()??);
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || h > 23 || m > 59 || s > 60 {
        return None;
    }
    let days = crate::tui::format::days_from_civil(year, month as u32, day as u32);
    let secs = u64::try_from(days).ok()? * 86_400 + h * 3_600 + m * 60 + s;
    let micros = format!("{fraction:0<6}").get(..6)?.parse::<u64>().ok()?;
    Some(UNIX_EPOCH + Duration::from_secs(secs) + Duration::from_micros(micros))
}

fn env_filter() -> EnvFilter {
    EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"))
}

/// Plain mode: fmt logs to stderr, `RUST_LOG`-filtered.
pub fn init_plain() {
    tracing_subscriber::fmt()
        .with_env_filter(env_filter())
        .with_writer(std::io::stderr)
        .init();
}

/// Daemon mode: stderr as in [`init_plain`], plus the bridge whose receiver
/// feeds the dashboard's log.
pub fn init_server() -> mpsc::Receiver<LogLine> {
    let (tx, rx) = mpsc::channel(LOG_CHANNEL_CAPACITY);
    tracing_subscriber::registry()
        .with(env_filter())
        .with(tracing_subscriber::fmt::layer().with_writer(std::io::stderr))
        .with(ChannelLayer::new(tx))
        .init();
    rx
}

/// TUI mode: install the channel bridge as the only output layer and return
/// the receiver to hand to `tui::run_with`.
pub fn init_tui_bridge() -> mpsc::Receiver<LogLine> {
    let (tx, rx) = mpsc::channel(LOG_CHANNEL_CAPACITY);
    tracing_subscriber::registry()
        .with(env_filter())
        .with(ChannelLayer::new(tx))
        .init();
    rx
}

/// A `tracing_subscriber::Layer` that formats each event to one [`LogLine`]
/// and `try_send`s it. Errors (full or closed channel) are silently dropped:
/// this runs inside arbitrary logging call sites and must never block,
/// panic, or write to the terminal.
pub struct ChannelLayer {
    tx: mpsc::Sender<LogLine>,
}

impl ChannelLayer {
    pub fn new(tx: mpsc::Sender<LogLine>) -> Self {
        Self { tx }
    }
}

impl<S: Subscriber> Layer<S> for ChannelLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let meta = event.metadata();
        let mut visitor = LineVisitor::default();
        event.record(&mut visitor);
        let _ = self.tx.try_send(LogLine {
            level: *meta.level(),
            at: SystemTime::now(),
            target: meta.target().to_string(),
            message: visitor.message,
            fields: visitor.fields,
        });
    }
}

/// Collects the `message` field, and every other field by name.
#[derive(Default)]
struct LineVisitor {
    message: String,
    fields: Vec<(String, String)>,
}

impl Visit for LineVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            let _ = write!(self.message, "{value:?}");
        } else {
            self.fields
                .push((field.name().to_string(), format!("{value:?}")));
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message.push_str(value);
        } else {
            self.fields
                .push((field.name().to_string(), value.to_string()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn subscriber(tx: mpsc::Sender<LogLine>) -> impl Subscriber {
        tracing_subscriber::registry().with(ChannelLayer::new(tx))
    }

    #[test]
    fn bridge_formats_level_target_message_and_fields() {
        let (tx, mut rx) = mpsc::channel(8);
        tracing::subscriber::with_default(subscriber(tx), || {
            tracing::warn!(target: "bridge_test", port = 3499, name = %"alpha", "server up");
        });
        let line = rx.try_recv().expect("event delivered");
        assert_eq!(line.level, Level::WARN);
        assert_eq!(line.text(), "bridge_test: server up port=3499 name=alpha");
        assert_eq!(line.field("port"), Some("3499"));
    }

    #[test]
    fn bridge_drops_on_full_channel_without_blocking() {
        let (tx, mut rx) = mpsc::channel(1);
        tracing::subscriber::with_default(subscriber(tx), || {
            tracing::info!("first");
            // Channel is full from here on: these must be dropped, not
            // block the logging call site (try_recv below proves only one
            // event ever landed).
            tracing::info!("second");
            tracing::error!("third");
        });
        let line = rx.try_recv().expect("first event delivered");
        assert!(line.text().ends_with("first"));
        assert!(rx.try_recv().is_err(), "overflow events were dropped");
    }

    #[test]
    fn bridge_survives_closed_channel() {
        let (tx, rx) = mpsc::channel(1);
        drop(rx);
        tracing::subscriber::with_default(subscriber(tx), || {
            tracing::info!("receiver is gone"); // must not panic
        });
    }

    /// A line exactly as the daemon's stderr layer wrote it (2026-12-24).
    #[test]
    fn a_coloured_server_log_line_reads_back_in_parts() {
        let raw = "\u{1b}[2m2026-12-24T09:55:12.536246Z\u{1b}[0m \u{1b}[32m INFO\u{1b}[0m \
                   \u{1b}[2mllmux::proxy::forward\u{1b}[0m\u{1b}[2m:\u{1b}[0m routing: \
                   model=claude-opus-5-6 -> group=claude \
                   \u{1b}[3mmodel\u{1b}[0m\u{1b}[2m=\u{1b}[0m\"claude-opus-5-6\" \
                   \u{1b}[3mpool\u{1b}[0m\u{1b}[2m=\u{1b}[0mshared";
        let line = LogLine::parse(raw).expect("a log event");
        assert_eq!(line.level, Level::INFO);
        assert_eq!(line.target, "llmux::proxy::forward");
        assert_eq!(
            line.message,
            "routing: model=claude-opus-5-6 -> group=claude"
        );
        assert_eq!(line.field("model"), Some("claude-opus-5-6"));
        assert_eq!(line.field("pool"), Some("shared"));
        assert_eq!(
            line.at,
            UNIX_EPOCH + Duration::from_micros(1_798_106_112_536_246)
        );
    }

    #[test]
    fn a_plain_line_keeps_its_fields_in_the_message_and_noise_is_refused() {
        let line = LogLine::parse("2026-12-24T09:55:12Z  WARN llmux::auth: refresh failed n=3")
            .expect("a log event");
        assert_eq!(line.level, Level::WARN);
        assert_eq!(line.message, "refresh failed n=3");
        assert!(line.fields.is_empty());
        assert_eq!(LogLine::parse("thread 'main' panicked at src/x.rs:1"), None);
        assert_eq!(LogLine::parse(""), None);
    }
}
