//! How requests leave this computer: in turns when the line is slow, with a
//! limit on silence instead of on the upload, and with the reason when a send
//! fails. Rules and numbers: `.prd/34-slow-line-uploads.md`.

use std::collections::{HashMap, VecDeque};
use std::error::Error;
use std::fmt;
use std::future::Future as _;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{ready, Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use http::Method;
use http_body::{Body, Frame, SizeHint};
use tokio::time::{Instant, Sleep};

use super::logging::error_chain;
use crate::provider::ProviderRequest;

/// A request from this size waits for its turn. Smaller ones cost a slow line
/// little and are often the ones somebody is waiting for.
const LARGE: usize = 256 << 10;
/// So many large uploads run at the same time. Each one moves at most 64 KB per
/// round trip, so fewer would not fill a fast line.
const AT_ONCE: usize = 6;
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

/// The way to the upstreams. Holds the only HTTP client without a limit on
/// silence of its own, so that nothing is sent on it without the limit here.
pub struct Uplinks {
    client: reqwest::Client,
    silence: Duration,
    lines: Mutex<HashMap<String, Arc<Line>>>,
}

impl Uplinks {
    /// `client` must not have a `read_timeout`: it would count the upload.
    pub fn new(client: reqwest::ClientBuilder, silence: Duration) -> reqwest::Result<Self> {
        Ok(Self {
            client: client.build()?,
            silence,
            lines: Mutex::default(),
        })
    }

    /// Send `req` when it is its turn, or at once when it is `urgent`, and set
    /// `sent` to that moment. The limit on silence starts again with every piece
    /// that leaves, and holds for the answer until its last byte.
    pub async fn send(
        &self,
        endpoint: &str,
        req: &ProviderRequest,
        urgent: bool,
        sent: &mut Option<std::time::Instant>,
    ) -> Result<reqwest::Response, SendError> {
        let endpoint = endpoint.trim_end_matches('/');
        let line = Arc::clone(lock(&self.lines).entry(endpoint.to_string()).or_default());
        let body = match req.method {
            Method::GET | Method::HEAD => Bytes::new(),
            _ => req.body.clone(),
        };
        let url = format!("{endpoint}{}", req.path);
        let mut resends = 0;
        loop {
            // A request that goes out again has had its turn.
            let upload = line.start(body.len(), urgent || resends > 0).await;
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
    waiting: VecDeque<u64>,
    going: HashMap<u64, Going>,
}

/// An upload that has started.
#[derive(Clone, Copy)]
struct Going {
    large: bool,
    left: usize,
    moved: Instant,
}

impl State {
    /// Whether the request `id` can start. Only the first in the queue can.
    fn may_start(&self, id: u64, now: Instant) -> bool {
        let moving = |upload: &&Going| {
            upload.large && upload.left > 0 && now.saturating_duration_since(upload.moved) < STUCK
        };
        self.waiting.front() == Some(&id) && self.going.values().filter(moving).count() < AT_ONCE
    }
}

impl Line {
    /// Wait for the turn of a request with `size` bytes.
    async fn start(self: &Arc<Self>, size: usize, urgent: bool) -> Upload {
        let large = size >= LARGE;
        if large && !urgent {
            let mut place = Place::new(self, size);
            while !lock(&self.0).may_start(place.id, Instant::now()) {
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
    id: u64,
    size: usize,
    since: Instant,
    started: bool,
}

impl<'a> Place<'a> {
    fn new(line: &'a Line, size: usize) -> Self {
        let mut state = lock(&line.0);
        state.last_id += 1;
        let id = state.last_id;
        state.waiting.push_back(id);
        Self {
            line,
            id,
            size,
            since: Instant::now(),
            started: false,
        }
    }
}

impl Drop for Place<'_> {
    fn drop(&mut self) {
        let still_waiting = {
            let mut state = lock(&self.line.0);
            state.waiting.retain(|id| *id != self.id);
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
                "large request waited for its turn"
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
        if let Some(upload) = lock(&self.line.0).going.get_mut(&self.id) {
            upload.left = upload.left.saturating_sub(bytes);
            upload.moved = Instant::now();
        }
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

impl Error for SendError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match &self.failure {
            Failure::Http(err) => Some(err),
            Failure::Silence(_) => None,
        }
    }
}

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
