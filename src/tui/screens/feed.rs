//! Every finished request this dashboard knows, newest first: the daemon's
//! live tail as it arrives, and behind it what the activity log on disk
//! holds, read back a stretch at a time.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::Arc;

use super::kit::Cost;
use crate::tui::activity::{self, Completed, CompletedBody};
use crate::tui::event::is_failure;
use crate::tui::ui;

/// Requests kept. Older ones are read back from disk when asked for.
const KEEP: usize = 200_000;
/// Bytes of the activity log read at a time: about 30,000 requests.
pub(crate) const STRETCH: u64 = 32 << 20;

/// One entry with what a list needs of it worked out once.
#[derive(Debug, Clone)]
pub(crate) struct Item {
    pub entry: Completed,
    /// API-equivalent cost, sub-requests included; `None` = nothing was
    /// measured or charged.
    pub cost: Option<Cost>,
    /// The conversation it belongs to.
    pub session: Option<Arc<str>>,
}

impl Item {
    fn new(entry: Completed) -> Item {
        let (cost, session) = match &entry.body {
            CompletedBody::Request {
                tokens,
                group,
                model,
                sub_usage,
                price_class,
                price,
                user_id,
                ..
            } => (
                ui::request_cost(
                    tokens.as_ref(),
                    sub_usage,
                    group.as_deref(),
                    model.as_deref(),
                    *price_class,
                    *price,
                ),
                user_id.as_deref().map(|id| session_id(id).into()),
            ),
            CompletedBody::Note { .. } => (None, None),
        };
        Item {
            entry,
            cost,
            session,
        }
    }

    pub(crate) fn failed(&self) -> bool {
        match &self.entry.body {
            CompletedBody::Request { status, .. } => is_failure(*status),
            CompletedBody::Note { error, .. } => *error,
        }
    }
}

/// A finished request's identity: its millisecond and its number, which
/// starts over with the daemon.
type Key = (u128, u64);

fn key(entry: &Completed) -> Key {
    let at = entry
        .at
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    match &entry.body {
        CompletedBody::Request { id, .. } => (at, *id),
        CompletedBody::Note { text, .. } => {
            use std::hash::{DefaultHasher, Hash as _, Hasher as _};
            let mut hasher = DefaultHasher::new();
            text.hash(&mut hasher);
            (at, hasher.finish())
        }
    }
}

/// The conversation inside a client's `user_id`. Claude Code sends JSON with
/// a `session_id`, or (older) `user_…_account_…_session_<id>`; anything else
/// is its own name.
pub(crate) fn session_id(user_id: &str) -> String {
    if user_id.starts_with('{') {
        let id = serde_json::from_str::<serde_json::Value>(user_id)
            .ok()
            .and_then(|v| v.get("session_id")?.as_str().map(str::to_string));
        if let Some(id) = id {
            return id;
        }
    }
    match user_id.rsplit_once("_session_") {
        Some((_, id)) if !id.is_empty() => id.to_string(),
        _ => user_id.to_string(),
    }
}

/// A stretch of the activity log, read back.
#[derive(Debug, Default)]
pub(crate) struct Stretch {
    /// Newest first.
    pub entries: Vec<Completed>,
    pub titles: BTreeMap<String, String>,
    /// Where it began in the file: the next stretch ends here. 0 = the file's
    /// start is reached.
    pub from: u64,
}

/// Read the [`STRETCH`] of `path` that ends at `end` (`None` = the file's
/// end). Blocking.
pub(crate) fn read_back(path: &Path, end: Option<u64>) -> std::io::Result<Stretch> {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    let end = end.unwrap_or(file.metadata()?.len());
    let from = end.saturating_sub(STRETCH);
    file.seek(SeekFrom::Start(from))?;
    let mut bytes = Vec::with_capacity((end - from) as usize);
    file.take(end - from).read_to_end(&mut bytes)?;
    // It begins inside a line, unless it begins the file: that line belongs
    // to the stretch before.
    let skip = if from == 0 {
        0
    } else {
        bytes
            .iter()
            .position(|b| *b == b'\n')
            .map_or(bytes.len(), |i| i + 1)
    };
    let mut log = activity::ActivityLog::new(usize::MAX);
    log.replay(&bytes[skip..], &Default::default());
    Ok(Stretch {
        entries: log.completed().cloned().collect(),
        titles: log.session_labels().into_iter().collect(),
        from: if skip == bytes.len() {
            0
        } else {
            from + skip as u64
        },
    })
}

#[derive(Debug, Default)]
pub(crate) struct Feed {
    items: VecDeque<Item>,
    /// The number of `items[0]`: numbers go up with time and stay put.
    newest: i64,
    seen: HashSet<Key>,
    /// Session id → its first words, from the daemon and from disk.
    titles: BTreeMap<String, String>,
    /// How many titles the daemon's map had when it was last read.
    titles_seen: usize,
}

impl Feed {
    pub(crate) fn len(&self) -> usize {
        self.items.len()
    }

    pub(crate) fn get(&self, number: i64) -> Option<&Item> {
        self.items.get(usize::try_from(self.newest - number).ok()?)
    }

    /// The number of the oldest entry kept.
    pub(crate) fn oldest_number(&self) -> i64 {
        self.newest + 1 - self.items.len() as i64
    }

    /// Numbered entries, newest first.
    pub(crate) fn iter(&self) -> impl Iterator<Item = (i64, &Item)> {
        self.items
            .iter()
            .enumerate()
            .map(|(i, item)| (self.newest - i as i64, item))
    }

    pub(crate) fn oldest(&self) -> Option<&Item> {
        self.items.back()
    }

    pub(crate) fn title(&self, session: &str) -> Option<&str> {
        self.titles.get(session).map(String::as_str)
    }

    /// Take in the daemon's live tail (newest first). Returns the numbers of
    /// the entries that are new, oldest first.
    pub(crate) fn live(
        &mut self,
        completed: &[Completed],
        titles: &BTreeMap<String, String>,
    ) -> Vec<i64> {
        if titles.len() != self.titles_seen {
            self.titles_seen = titles.len();
            for (id, title) in titles {
                self.titles.insert(session_id(id), title.clone());
            }
        }
        let fresh = completed
            .iter()
            .take_while(|entry| !self.seen.contains(&key(entry)))
            .count();
        let mut numbers = Vec::with_capacity(fresh);
        for entry in completed[..fresh].iter().rev() {
            if !self.seen.insert(key(entry)) {
                continue;
            }
            self.items.push_front(Item::new(entry.clone()));
            self.newest += 1;
            numbers.push(self.newest);
        }
        while self.items.len() > KEEP {
            if let Some(old) = self.items.pop_back() {
                self.seen.remove(&key(&old.entry));
            }
        }
        numbers
    }

    /// Put a stretch from disk behind everything. Returns the new numbers,
    /// newest first.
    pub(crate) fn older(&mut self, stretch: Stretch) -> Vec<i64> {
        for (id, title) in stretch.titles {
            self.titles.entry(session_id(&id)).or_insert(title);
        }
        // What the daemon still holds is on disk as well.
        let before = self.items.back().map(|i| i.entry.at);
        let mut numbers = Vec::with_capacity(stretch.entries.len());
        for entry in stretch.entries {
            if self.items.len() >= KEEP {
                break;
            }
            if before.is_some_and(|b| entry.at > b) || !self.seen.insert(key(&entry)) {
                continue;
            }
            self.items.push_back(Item::new(entry));
            numbers.push(self.newest - (self.items.len() as i64 - 1));
        }
        numbers
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::tui::event::TokenCounts;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    pub(crate) fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(1_798_100_000 + secs)
    }

    /// A finished request `secs` into the test's time.
    pub(crate) fn request(secs: u64, status: u16, model: &str, session: &str) -> Completed {
        Completed {
            at: at(secs),
            body: CompletedBody::Request {
                id: secs,
                method: "POST".into(),
                path: "/v1/messages?beta=true".into(),
                endpoint: crate::tui::Endpoint::Anthropic,
                account: Some("claude:z@example.com".into()),
                status,
                duration: Duration::from_millis(5_200),
                tokens: Some(TokenCounts {
                    input: 1_200,
                    output: 640,
                    cache_read: Some(98_000),
                    ..Default::default()
                }),
                group: Some("claude".into()),
                model: Some(model.into()),
                context_model: None,
                codex_context_window: None,
                codex_session_id: None,
                effort: Some("xhigh".into()),
                fast: Some(false),
                ttfb_ms: Some(900),
                ttft_ms: Some(1_400),
                gen_ms: Some(3_800),
                aborted: false,
                user_id: Some(format!(
                    "{{\"device_id\":\"d\",\"account_uuid\":\"a\",\"session_id\":\"{session}\"}}"
                )),
                kind: Some("user".into()),
                excerpt: Some(format!("question {secs}")),
                tenant: Some("local".into()),
                client_name: Some("local".into()),
                price: None,
                sub_usage: Vec::new(),
                price_class: Default::default(),
            },
        }
    }

    #[test]
    fn the_conversation_is_read_out_of_every_form_of_user_id() {
        assert_eq!(
            session_id(r#"{"device_id":"2f","account_uuid":"e6","session_id":"bbcf"}"#),
            "bbcf"
        );
        assert_eq!(session_id("user_ab_account_cd_session_ef-01"), "ef-01");
        assert_eq!(session_id("plain"), "plain");
        assert_eq!(session_id("{not json"), "{not json");
    }

    #[test]
    fn live_entries_arrive_once_and_keep_their_numbers() {
        let mut feed = Feed::default();
        let (a, b, c) = (
            request(1, 200, "m", "s"),
            request(2, 200, "m", "s"),
            request(3, 429, "m", "s"),
        );
        let titles = BTreeMap::from([(
            r#"{"session_id":"s"}"#.to_string(),
            "Fix the screen".to_string(),
        )]);
        assert_eq!(feed.live(&[b.clone(), a.clone()], &titles), vec![1, 2]);
        assert!(feed.live(&[b.clone(), a.clone()], &titles).is_empty());
        assert_eq!(feed.live(&[c.clone(), b, a], &titles), vec![3]);
        assert_eq!(feed.len(), 3);
        assert_eq!(feed.get(3).map(|i| i.entry.at), Some(c.at));
        assert_eq!(feed.get(1).map(|i| i.entry.at), Some(at(1)));
        assert!(feed.get(4).is_none() && feed.get(0).is_none());
        assert_eq!(feed.title("s"), Some("Fix the screen"));
        assert!(feed.get(3).is_some_and(Item::failed));
    }

    #[test]
    fn what_disk_holds_goes_behind_without_what_is_already_here() {
        let mut feed = Feed::default();
        feed.live(&[request(10, 200, "m", "s")], &BTreeMap::new());
        let numbers = feed.older(Stretch {
            entries: vec![
                request(11, 200, "m", "s"), // newer than the oldest held
                request(10, 200, "m", "s"), // the same request
                request(9, 200, "m", "s"),
                request(8, 200, "m", "s"),
            ],
            ..Default::default()
        });
        assert_eq!(numbers, vec![0, -1]);
        assert_eq!(feed.get(-1).map(|i| i.entry.at), Some(at(8)));
        assert_eq!(feed.len(), 3);
    }

    #[test]
    fn a_stretch_of_the_log_starts_at_a_whole_line() {
        let dir = std::env::temp_dir().join(format!("llmux-feed-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("activity.jsonl");
        std::fs::write(&path, "not json\n{\"v\":999}\n").expect("write");
        let read = read_back(&path, None).expect("read");
        assert_eq!((read.entries.len(), read.from), (0, 0));
        assert!(read_back(&dir.join("absent"), None).is_err());
        std::fs::remove_dir_all(&dir).expect("clean up");
    }
}
