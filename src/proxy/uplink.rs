//! How requests leave this computer: in turns when the line is slow, with a
//! limit on silence instead of on the upload, and with the reason when a send
//! fails. Rules and numbers: `.prd/34-slow-line-uploads.md`.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::error::Error;
use std::fmt;
use std::future::Future as _;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{ready, Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use http::header::{HeaderValue, CONTENT_ENCODING};
use http::Method;
use http_body::{Body, Frame, SizeHint};
use tokio::time::{Instant, Sleep};

use super::logging::error_chain;
use crate::provider::ProviderRequest;

/// A request from this size waits for its turn. Smaller ones cost a slow line
/// little and are often the ones somebody is waiting for.
const LARGE: usize = 256 << 10;
/// So many large uploads may always run. One alone cannot fill a line, because
/// the server confirms every 64 KB of it.
const ALWAYS: usize = 2;
/// So many pieces leave before the server confirms the first one: those 64 KB
/// and one that hyper takes ahead. The next piece leaves with the confirmation,
/// so the time between it and the first one is a round trip.
const UNCONFIRMED: usize = 5;
/// The line is full when a round trip takes half as long again as on an empty
/// line and this much more. Another upload would only make all of them slower.
const FULL: Duration = Duration::from_millis(100);
/// How long the shortest round trip is good for. The laptop may be on another
/// line by then.
const MINUTE: Duration = Duration::from_secs(60);
/// A request goes out in pieces of this size, one HTTP/2 data frame each.
const PIECE: usize = 16 << 10;
/// An upload that has not moved for this long does not hold up the others.
const STUCK: Duration = Duration::from_secs(10);
/// How often a waiting request looks whether it can start.
const LOOK_AGAIN: Duration = Duration::from_millis(50);
/// A shorter wait is not worth a line in the log.
const LONG_WAIT: Duration = Duration::from_secs(1);
/// How often a request goes out again when the server did not process it.
const RESENDS: u32 = 2;
/// The Codex CLI's level. A megabyte of JSON takes 2 ms (547 MB/s, M5 Max).
const ZSTD_LEVEL: i32 = 3;

/// When a request may go up while the line is full.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Priority {
    /// At once: something with a deadline of its own waits for the answer.
    Now,
    /// In the order of arrival: a conversation that somebody follows.
    First,
    /// As if it had come [`YIELD`] later: agents in the background.
    Later,
}

/// An agent lets conversations pass that somebody follows, but not for ever.
/// Claude Code gives up after ten minutes.
const YIELD: Duration = Duration::from_secs(5 * 60);

/// A place in the queue: when the request came or counts as having come, and
/// its number.
type Key = (Instant, u64);

/// The way to the upstreams. Holds the only HTTP client without a limit on
/// silence of its own, so that nothing is sent on it without the limit here.
pub struct Uplinks {
    client: reqwest::Client,
    silence: Duration,
    lines: Mutex<HashMap<String, Arc<Line>>>,
    /// The upstream that gets compressed requests: OpenAI's own for Codex. The Codex
    /// CLI compresses for that one by default (0.179.0, `EnableRequestCompression`).
    zstd: String,
    /// Whether it takes them, once an answer has shown it ([`Self::learn`]).
    takes_zstd: Mutex<Option<bool>>,
}

impl Uplinks {
    /// `client` must not have a `read_timeout`: it would count the upload.
    pub fn new(client: reqwest::ClientBuilder, silence: Duration) -> reqwest::Result<Self> {
        Ok(Self {
            client: client.build()?,
            silence,
            lines: Mutex::default(),
            zstd: crate::config::schema::DEFAULT_CODEX_UPSTREAM.to_string(),
            takes_zstd: Mutex::default(),
        })
    }

    /// Send `req`, compressed where the upstream takes that. As long as nothing shows
    /// that it does, a refused request goes out once more as it is: one that works
    /// without llmux must work through it.
    pub async fn send(
        &self,
        endpoint: &str,
        req: &ProviderRequest,
        priority: Priority,
        sent: &mut Option<std::time::Instant>,
    ) -> Result<reqwest::Response, SendError> {
        let endpoint = endpoint.trim_end_matches('/');
        let body = match req.method {
            Method::GET | Method::HEAD => Bytes::new(),
            _ => req.body.clone(),
        };
        let zstd = endpoint == self.zstd && *lock(&self.takes_zstd) != Some(false);
        let packed = (zstd && !body.is_empty()).then(|| zstd::encode_all(&body[..], ZSTD_LEVEL));
        let Some(Ok(small)) = packed else {
            return self.send_body(endpoint, req, body, priority, sent).await;
        };
        let mut packed = req.clone();
        let zstd = HeaderValue::from_static("zstd");
        packed.headers.insert(CONTENT_ENCODING, zstd);
        let response = self
            .send_body(endpoint, &packed, small.into(), priority, sent)
            .await?;
        let status = response.status();
        if status.is_success() && self.learn(true) {
            tracing::info!(endpoint, "the upstream takes compressed requests");
        }
        // A 415 says that the request was not read, a 400 or 422 can mean it as long
        // as none was. After a 5xx the model may have run, and once more costs quota.
        let not_read = status == 415
            || matches!(status.as_u16(), 400 | 422) && *lock(&self.takes_zstd) != Some(true);
        if !not_read {
            return Ok(response);
        }
        // It would keep its place on a connection that takes one request at a time.
        drop(response);
        let plain = self.send_body(endpoint, req, body, priority, sent).await?;
        if plain.status().is_success() && self.learn(false) {
            tracing::warn!(endpoint, %status, "the upstream refused a compressed request, sending all of them plain from now on");
        }
        Ok(plain)
    }

    /// Remember what an answer shows about compressed requests. `true` when that is
    /// new. A refusal stays: a success that comes after it is an older one.
    fn learn(&self, takes_zstd: bool) -> bool {
        let mut known = lock(&self.takes_zstd);
        let new = !matches!(*known, Some(false)) && *known != Some(takes_zstd);
        if new {
            *known = Some(takes_zstd);
        }
        new
    }

    /// Send `body` with the rest of `req` when it is its turn, and set `sent` to that
    /// moment. The limit on silence starts again with every piece that leaves, and
    /// holds for the answer until its last byte.
    async fn send_body(
        &self,
        endpoint: &str,
        req: &ProviderRequest,
        body: Bytes,
        priority: Priority,
        sent: &mut Option<std::time::Instant>,
    ) -> Result<reqwest::Response, SendError> {
        let line = Arc::clone(lock(&self.lines).entry(endpoint.to_string()).or_default());
        let url = format!("{endpoint}{}", req.path);
        let mut resends = 0;
        loop {
            // A request that goes out again has had its turn.
            let priority = if resends > 0 { Priority::Now } else { priority };
            let upload = line.start(body.len(), priority).await;
            *sent = Some(std::time::Instant::now());
            let request = self
                .client
                .request(req.method.clone(), &url)
                .headers(req.headers.clone());
            match upload.send(request, body.clone(), self.silence).await {
                Ok(response) => return Ok(end_when_silent(response, self.silence)),
                Err(err) if resends < RESENDS && err.unprocessed() => {
                    resends += 1;
                    tracing::info!(error = %err, "not processed by the server, sending again");
                }
                Err(err) => return Err(err),
            }
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The uploads to one upstream.
#[derive(Default)]
struct Line(Mutex<State>);

#[derive(Default)]
struct State {
    last_id: u64,
    waiting: BTreeSet<Key>,
    going: HashMap<u64, Going>,
    shortest: Shortest,
}

/// An upload that has started.
struct Going {
    large: bool,
    left: usize,
    moved: Instant,
    /// When the last pieces left.
    pieces: VecDeque<Instant>,
    /// The last round trip.
    round_trip: Option<Duration>,
}

impl State {
    /// The large uploads that are on the line.
    fn moving(&self, now: Instant) -> impl Iterator<Item = &Going> {
        self.going.values().filter(move |upload| {
            upload.large && upload.left > 0 && now.saturating_duration_since(upload.moved) < STUCK
        })
    }

    /// Whether the request at `place` can start. Only the first in the queue can.
    fn may_start(&self, place: Key, now: Instant) -> bool {
        if self.waiting.first() != Some(&place) {
            return false;
        }
        let going = self.moving(now).count();
        if going < ALWAYS {
            return true;
        }
        let mut known: Vec<Duration> = self
            .moving(now)
            .filter_map(|upload| {
                let quiet = now.saturating_duration_since(upload.moved);
                Some(upload.round_trip?.max(quiet))
            })
            .collect();
        known.sort_unstable();
        // First see what the last ones did to the line.
        let seen = (going - known.len()) * 2 < known.len();
        let Some(shortest) = self.shortest.get().filter(|_| seen) else {
            return false;
        };
        // A full line slows every upload, so one that is slow alone says
        // nothing: hence the median. On a full line a round trip gets longer
        // with every upload, also with those whose effect is not known yet and
        // with this one.
        let median = known[(known.len() - 1) / 2];
        let expected = median * (going as u32 + 1) / known.len() as u32;
        expected <= shortest * 3 / 2 + FULL
    }

    /// A piece of the upload `id` left.
    fn moved(&mut self, id: u64, bytes: usize, now: Instant) {
        let almost_empty = self.moving(now).count() <= ALWAYS;
        let Some(upload) = self.going.get_mut(&id) else {
            return;
        };
        upload.left = upload.left.saturating_sub(bytes);
        upload.moved = now;
        if upload.pieces.len() == UNCONFIRMED {
            if let Some(before) = upload.pieces.pop_front() {
                let round_trip = now.saturating_duration_since(before);
                upload.round_trip = Some(round_trip);
                self.shortest.add(round_trip, now, almost_empty);
            }
        }
        upload.pieces.push_back(now);
    }
}

/// The shortest round trip of the last one to two minutes: the line when it is
/// empty. While many uploads fill it, an old value is better than a new one.
#[derive(Default)]
struct Shortest {
    since: Option<Instant>,
    current: Option<Duration>,
    before: Option<Duration>,
}

impl Shortest {
    fn add(&mut self, round_trip: Duration, now: Instant, almost_empty: bool) {
        let age = now.saturating_duration_since(*self.since.get_or_insert(now));
        if almost_empty && age >= MINUTE {
            self.before = self.current.take().filter(|_| age < 2 * MINUTE);
            self.since = Some(now);
        }
        self.current = Some(self.current.map_or(round_trip, |best| best.min(round_trip)));
    }

    fn get(&self) -> Option<Duration> {
        self.current.into_iter().chain(self.before).min()
    }
}

impl Line {
    /// Wait for the turn of a request with `size` bytes.
    async fn start(self: &Arc<Self>, size: usize, priority: Priority) -> Upload {
        let large = size >= LARGE;
        if large && priority != Priority::Now {
            let mut place = Place::new(self, size, priority);
            while !lock(&self.0).may_start(place.key, Instant::now()) {
                tokio::time::sleep(LOOK_AGAIN).await;
            }
            place.started = true;
            // Before the place in the queue is free, so that the next one sees it.
            return self.put(size, large);
        }
        self.put(size, large)
    }

    fn put(self: &Arc<Self>, size: usize, large: bool) -> Upload {
        let started = Instant::now();
        let mut state = lock(&self.0);
        state.last_id += 1;
        let id = state.last_id;
        let upload = Going {
            large,
            left: size,
            moved: started,
            pieces: VecDeque::with_capacity(UNCONFIRMED),
            round_trip: None,
        };
        state.going.insert(id, upload);
        Upload {
            slot: Arc::new(Slot {
                line: Arc::clone(self),
                id,
            }),
            size,
            started,
        }
    }
}

/// A place in the queue. Dropped when the upload starts, or when the client
/// left before that.
struct Place<'a> {
    line: &'a Line,
    key: Key,
    size: usize,
    since: Instant,
    started: bool,
}

impl<'a> Place<'a> {
    fn new(line: &'a Line, size: usize, priority: Priority) -> Self {
        let since = Instant::now();
        let counts_from = match priority {
            Priority::Later => since + YIELD,
            Priority::First | Priority::Now => since,
        };
        let mut state = lock(&line.0);
        state.last_id += 1;
        let key = (counts_from, state.last_id);
        state.waiting.insert(key);
        Self {
            line,
            key,
            size,
            since,
            started: false,
        }
    }
}

impl Drop for Place<'_> {
    fn drop(&mut self) {
        let still_waiting = {
            let mut state = lock(&self.line.0);
            state.waiting.remove(&self.key);
            state.waiting.len()
        };
        let waited = self.since.elapsed();
        if waited < LONG_WAIT {
            return;
        }
        let (waited_ms, size_kb) = (waited.as_millis() as u64, self.size >> 10);
        if self.started {
            tracing::info!(
                waited_ms,
                size_kb,
                still_waiting,
                "large request waited for its turn on a full line"
            );
        } else {
            tracing::warn!(
                waited_ms,
                size_kb,
                still_waiting,
                "client left while its large request waited for its turn"
            );
        }
    }
}

/// The place of an upload on the line. The sender and the body share it: a
/// server can answer while the rest of the body still goes out.
struct Slot {
    line: Arc<Line>,
    id: u64,
}

impl Slot {
    fn moved(&self, bytes: usize) {
        lock(&self.line.0).moved(self.id, bytes, Instant::now());
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        lock(&self.line.0).going.remove(&self.id);
    }
}

/// A started upload. When it is dropped without an answer, hyper ends what is
/// still going out.
struct Upload {
    slot: Arc<Slot>,
    size: usize,
    started: Instant,
}

impl Upload {
    async fn send(
        &self,
        request: reqwest::RequestBuilder,
        body: Bytes,
        silence: Duration,
    ) -> Result<reqwest::Response, SendError> {
        let request = if body.is_empty() {
            request
        } else {
            request.body(reqwest::Body::wrap(Pieces {
                slot: Arc::clone(&self.slot),
                rest: body,
            }))
        };
        let failure = tokio::select! {
            result = request.send() => match result {
                Ok(response) => return Ok(response),
                Err(err) => Failure::Http(err),
            },
            () = self.silence(silence) => Failure::Silence(silence),
        };
        Err(SendError {
            failure,
            uploaded: self.size - self.progress().0,
            size: self.size,
            took: self.started.elapsed(),
        })
    }

    /// What is left to upload, and when the last piece left.
    fn progress(&self) -> (usize, Instant) {
        lock(&self.slot.line.0)
            .going
            .get(&self.slot.id)
            .map_or((0, self.started), |upload| (upload.left, upload.moved))
    }

    /// Returns when nothing has moved for `limit`.
    async fn silence(&self, limit: Duration) {
        loop {
            let quiet = self.progress().1.elapsed();
            if quiet >= limit {
                return;
            }
            tokio::time::sleep(limit - quiet).await;
        }
    }
}

/// A request body that reports every piece the connection takes.
struct Pieces {
    slot: Arc<Slot>,
    rest: Bytes,
}

impl Body for Pieces {
    type Data = Bytes;
    type Error = std::convert::Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        if self.rest.is_empty() {
            return Poll::Ready(None);
        }
        let size = self.rest.len().min(PIECE);
        let piece = self.rest.split_to(size);
        self.slot.moved(size);
        Poll::Ready(Some(Ok(Frame::data(piece))))
    }

    fn is_end_stream(&self) -> bool {
        self.rest.is_empty()
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.rest.len() as u64)
    }
}

/// Why a request got no answer.
#[derive(Debug)]
pub struct SendError {
    failure: Failure,
    uploaded: usize,
    size: usize,
    took: Duration,
}

#[derive(Debug)]
enum Failure {
    Http(reqwest::Error),
    /// Nothing moved for this long.
    Silence(Duration),
}

impl SendError {
    /// The server said that it did not process the request, so it can go out
    /// again. reqwest does the same for a body that it can clone.
    fn unprocessed(&self) -> bool {
        let Failure::Http(err) = &self.failure else {
            return false;
        };
        std::iter::successors(err.source(), |&err| err.source())
            .filter_map(|err| err.downcast_ref::<h2::Error>())
            .any(|err| {
                err.is_remote()
                    && (err.is_go_away() && err.reason() == Some(h2::Reason::NO_ERROR)
                        || err.is_reset() && err.reason() == Some(h2::Reason::REFUSED_STREAM))
            })
    }
}

impl fmt::Display for SendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let all = self.uploaded == self.size;
        match &self.failure {
            Failure::Http(err) => f.write_str(&error_chain(err))?,
            Failure::Silence(limit) if all => {
                write!(f, "no answer for {} s", limit.as_secs_f64())?;
            }
            Failure::Silence(limit) => {
                write!(f, "the upload did not move for {} s", limit.as_secs_f64())?;
            }
        }
        write!(
            f,
            " ({} of {} KB uploaded, {:.1} s after the start)",
            self.uploaded.div_ceil(1 << 10),
            self.size.div_ceil(1 << 10),
            self.took.as_secs_f64()
        )
    }
}

// Without a `source`: the text already has all of them.
impl Error for SendError {}

/// An answer whose body ends with an error when no byte comes for `limit`:
/// what `read_timeout` does on a client that has one.
fn end_when_silent(response: reqwest::Response, limit: Duration) -> reqwest::Response {
    use reqwest::ResponseBuilderExt;

    let url = response.url().clone();
    let (mut parts, body) = http::Response::<reqwest::Body>::from(response).into_parts();
    // The conversion loses the address, and errors name it.
    if let Ok(named) = http::Response::builder().url(url).body(()) {
        parts.extensions.extend(named.into_parts().0.extensions);
    }
    let body = reqwest::Body::wrap(Audible {
        body,
        limit,
        silent: None,
    });
    http::Response::from_parts(parts, body).into()
}

struct Audible {
    body: reqwest::Body,
    limit: Duration,
    silent: Option<Pin<Box<Sleep>>>,
}

impl Body for Audible {
    type Data = Bytes;
    type Error = Box<dyn Error + Send + Sync>;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        let this = &mut *self;
        if let Poll::Ready(frame) = Pin::new(&mut this.body).poll_frame(cx) {
            this.silent = None;
            return Poll::Ready(frame.map(|frame| frame.map_err(Into::into)));
        }
        let limit = this.limit;
        let silent = this
            .silent
            .get_or_insert_with(|| Box::pin(tokio::time::sleep(limit)));
        ready!(silent.as_mut().poll(cx));
        let detail = format!("no byte of the answer for {} s", limit.as_secs_f64());
        Poll::Ready(Some(Err(detail.into())))
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

#[cfg(test)]
#[path = "uplink_tests.rs"]
mod tests;
