//! Compact transfer of the dashboard document to an attached TUI.
//!
//! `llmux dashboard` polls `GET /llmux/dashboard` once a second, and almost
//! nothing in the document changes between two polls. A client that sends
//! [`BASE_HEADER`] gets the document as zstd, compressed against the document
//! it already holds, so an unchanged second costs about a kilobyte instead of
//! the whole document.
//!
//! The document itself is unchanged: both sides see the same JSON bytes. A
//! client that does not send the header (web dashboard, Islands, `curl`, an
//! older llmux) gets plain JSON, and a client that sends it to an older daemon
//! gets plain JSON too and reads it as before.
//!
//! ```text
//! client                                   daemon
//!   x-llmux-dashboard-base: none        ->  whole document, zstd
//!                                       <-  x-llmux-dashboard-id: 7
//!   x-llmux-dashboard-base: 7           ->  zstd with document 7 as prefix
//!                                       <-  x-llmux-dashboard-id: 8
//!                                           x-llmux-dashboard-base: 7
//! ```

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// Request: the id of the document the client holds, or [`NO_BASE`].
/// Response: the id of the document the body was compressed against; absent
/// when the body stands alone.
pub const BASE_HEADER: &str = "x-llmux-dashboard-base";
/// Response: the id of the document in the body.
pub const ID_HEADER: &str = "x-llmux-dashboard-id";
/// Marks a compressed body. An older daemon answers `application/json`.
pub const CONTENT_TYPE: &str = "application/vnd.llmux.dashboard+zstd";
/// [`BASE_HEADER`] of a client that holds no document yet.
pub const NO_BASE: &str = "none";

const LEVEL: i32 = 3;
/// Documents kept for clients to build on: one per attached client and poll,
/// so this is also how many clients can poll side by side and still get a
/// small answer. A client whose document is gone gets a whole one.
const KEPT: usize = 8;
/// A client polls every second; one that has been silent this long starts over.
const KEPT_FOR: Duration = Duration::from_secs(30);
/// Largest window either side uses (128 MiB), far above any real document.
const MAX_WINDOW_LOG: u32 = 27;
/// Refuse to unpack more than this: a broken body must not eat the client's
/// memory.
const MAX_DOCUMENT_BYTES: u64 = 256 * 1024 * 1024;

/// Compress `doc`, against `base` when the reader holds it.
pub fn encode(doc: &[u8], base: Option<&[u8]>) -> io::Result<Vec<u8>> {
    let out = Vec::with_capacity(4096);
    match base {
        Some(base) => {
            let mut enc = zstd::stream::write::Encoder::with_ref_prefix(out, LEVEL, base)?;
            enc.long_distance_matching(true)?;
            enc.window_log(window_log(doc.len() + base.len()))?;
            finish(enc, doc)
        }
        None => finish(zstd::stream::write::Encoder::new(out, LEVEL)?, doc),
    }
}

fn finish(mut enc: zstd::stream::write::Encoder<'_, Vec<u8>>, doc: &[u8]) -> io::Result<Vec<u8>> {
    // The checksum catches a prefix that is not the one the daemon used.
    enc.include_checksum(true)?;
    enc.write_all(doc)?;
    enc.finish()
}

/// Unpack a body made by [`encode`] with the same `base`.
pub fn decode(body: &[u8], base: Option<&[u8]>) -> io::Result<Vec<u8>> {
    match base {
        Some(base) => read_all(zstd::stream::read::Decoder::with_ref_prefix(body, base)?),
        None => read_all(zstd::stream::read::Decoder::with_buffer(body)?),
    }
}

fn read_all<R: io::BufRead>(mut dec: zstd::stream::read::Decoder<'_, R>) -> io::Result<Vec<u8>> {
    dec.window_log_max(MAX_WINDOW_LOG)?;
    let mut out = Vec::new();
    dec.take(MAX_DOCUMENT_BYTES + 1).read_to_end(&mut out)?;
    if out.len() as u64 > MAX_DOCUMENT_BYTES {
        return Err(io::Error::other("dashboard document is too large"));
    }
    Ok(out)
}

/// Smallest window that reaches back over `len` bytes: the whole prefix must
/// stay in reach until the last byte of the document.
fn window_log(len: usize) -> u32 {
    (usize::BITS - len.leading_zeros()).clamp(20, MAX_WINDOW_LOG)
}

/// One compressed answer.
#[derive(Debug, PartialEq, Eq)]
pub struct Packed {
    pub id: u64,
    /// The document `body` builds on.
    pub base: Option<u64>,
    pub body: Vec<u8>,
}

/// Daemon side: the documents sent lately, so the next answer can build on one.
#[derive(Default)]
pub struct Sent {
    inner: Mutex<SentState>,
}

#[derive(Default)]
struct SentState {
    next_id: u64,
    docs: VecDeque<(u64, Instant, Arc<Vec<u8>>)>,
}

impl Sent {
    /// Pack `doc` for a client that says it holds `asked`
    /// ([`BASE_HEADER`] as received).
    pub fn pack(&self, doc: Vec<u8>, asked: &str, now: Instant) -> io::Result<Packed> {
        let doc = Arc::new(doc);
        let (id, base) = {
            let mut state = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            state
                .docs
                .retain(|(_, at, _)| now.saturating_duration_since(*at) < KEPT_FOR);
            let base = asked
                .parse::<u64>()
                .ok()
                .and_then(|id| state.docs.iter().find(|(kept, ..)| *kept == id))
                .map(|(id, _, doc)| (*id, Arc::clone(doc)));
            if state.next_id == 0 {
                // A restarted daemon must not reuse the ids of the last one: a
                // client still attached would build on the wrong document.
                state.next_id = first_id();
            }
            let id = state.next_id;
            state.next_id = id.wrapping_add(1).max(1);
            if state.docs.len() == KEPT {
                state.docs.pop_front();
            }
            state.docs.push_back((id, now, Arc::clone(&doc)));
            (id, base)
        };
        let body = encode(&doc, base.as_ref().map(|(_, bytes)| bytes.as_slice()))?;
        Ok(Packed {
            id,
            base: base.map(|(id, _)| id),
            body,
        })
    }
}

fn first_id() -> u64 {
    let mut bytes = [0u8; 8];
    // Without randomness the clock still separates two daemon runs.
    if getrandom::fill(&mut bytes).is_err() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(1, |d| d.as_nanos());
        bytes = (nanos as u64).to_le_bytes();
    }
    (u64::from_le_bytes(bytes) >> 1).max(1)
}

/// Client side: the last document received.
#[derive(Default)]
pub struct Held {
    doc: Option<(u64, Vec<u8>)>,
}

impl Held {
    /// The [`BASE_HEADER`] value of the next request.
    pub fn ask(&self) -> String {
        match &self.doc {
            Some((id, _)) => id.to_string(),
            None => NO_BASE.to_string(),
        }
    }

    /// Unpack one answer and hold it. On any error the held document is
    /// dropped, so the next request asks for a whole one.
    pub fn unpack(&mut self, id: u64, base: Option<u64>, body: &[u8]) -> io::Result<&[u8]> {
        let held = self.doc.take();
        let doc = match (base, &held) {
            (None, _) => decode(body, None)?,
            (Some(base), Some((id, bytes))) if *id == base => decode(body, Some(bytes))?,
            (Some(_), _) => {
                return Err(io::Error::other(
                    "the daemon built on a dashboard document this client does not hold",
                ))
            }
        };
        Ok(&self.doc.insert((id, doc)).1)
    }

    /// Forget the held document (the daemon answered in plain JSON, or not at
    /// all).
    pub fn clear(&mut self) {
        self.doc = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A document shaped like the real one: many similar rows, most of them
    /// the same from one second to the next.
    fn document(tick: u64) -> Vec<u8> {
        let rows: Vec<serde_json::Value> = (0..4000)
            .map(|i| {
                serde_json::json!({
                    "id": i,
                    "account": format!("claude:user{}@example.com", i % 7),
                    "model": "claude-opus-5-6",
                    "tokens": i * 7919 % 100_003,
                    "excerpt": format!("{:x}", (i * 2_654_435_761u64) ^ 0x9e37_79b9),
                })
            })
            .collect();
        serde_json::to_vec(&serde_json::json!({
            "uptime_secs": tick,
            "activity": rows,
            "totals": { "requests": 1000 + tick },
        }))
        .expect("json")
    }

    #[test]
    fn a_poll_costs_a_hundredth_of_the_document_or_less() {
        let sent = Sent::default();
        let mut held = Held::default();
        let now = Instant::now();
        for tick in 0..5 {
            let doc = document(tick);
            let packed = sent
                .pack(doc.clone(), &held.ask(), now + Duration::from_secs(tick))
                .expect("pack");
            assert_eq!(packed.base.is_some(), tick > 0);
            if tick > 0 {
                assert!(
                    packed.body.len() * 100 < doc.len(),
                    "{} of {} bytes",
                    packed.body.len(),
                    doc.len()
                );
            }
            let got = held
                .unpack(packed.id, packed.base, &packed.body)
                .expect("unpack");
            assert!(got == doc.as_slice(), "the document must arrive unchanged");
        }
    }

    #[test]
    fn a_document_larger_than_the_smallest_window_still_builds_on_its_base() {
        let big = document(1).repeat(12);
        assert!(big.len() > 3 << 20, "{}", big.len());
        let mut next = big.clone();
        next.extend_from_slice(b"tail");
        let body = encode(&next, Some(&big)).expect("encode");
        assert!(body.len() * 100 < next.len(), "{}", body.len());
        assert!(decode(&body, Some(&big)).expect("decode") == next);
    }

    #[test]
    fn clients_polling_side_by_side_each_build_on_their_own_document() {
        let sent = Sent::default();
        let mut clients: Vec<Held> = (0..KEPT).map(|_| Held::default()).collect();
        let now = Instant::now();
        for tick in 0..3 {
            for held in &mut clients {
                let packed = sent.pack(document(tick), &held.ask(), now).expect("pack");
                assert_eq!(packed.base.is_some(), tick > 0);
                held.unpack(packed.id, packed.base, &packed.body)
                    .expect("unpack");
            }
        }
    }

    #[test]
    fn an_unknown_or_expired_base_gets_a_whole_document() {
        let sent = Sent::default();
        let now = Instant::now();
        let first = sent.pack(document(0), NO_BASE, now).expect("pack");
        for asked in ["", "12", "not a number", "-1"] {
            assert_eq!(sent.pack(document(1), asked, now).expect("pack").base, None);
        }
        let later = now + KEPT_FOR;
        let packed = sent
            .pack(document(1), &first.id.to_string(), later)
            .expect("pack");
        assert_eq!(packed.base, None);
        assert!(decode(&packed.body, None).expect("decode") == document(1));
    }

    #[test]
    fn two_daemon_runs_do_not_share_ids() {
        let now = Instant::now();
        let a = Sent::default().pack(document(0), NO_BASE, now).expect("a");
        let b = Sent::default().pack(document(0), NO_BASE, now).expect("b");
        assert_ne!(a.id, b.id);
    }

    #[test]
    fn a_wrong_or_broken_answer_is_an_error_and_the_client_starts_over() {
        let sent = Sent::default();
        let now = Instant::now();
        let first = sent.pack(document(0), NO_BASE, now).expect("pack");
        let next = sent
            .pack(document(1), &first.id.to_string(), now)
            .expect("pack");

        // Never held the base.
        let mut held = Held::default();
        assert!(held.unpack(next.id, next.base, &next.body).is_err());
        assert_eq!(held.ask(), NO_BASE);

        // Holds another document under that id: the checksum refuses it.
        let mut held = Held {
            doc: Some((first.id, vec![b'x'; document(0).len()])),
        };
        assert!(held.unpack(next.id, next.base, &next.body).is_err());
        assert_eq!(held.ask(), NO_BASE);

        // Cut short on the way.
        let mut held = Held::default();
        held.unpack(first.id, None, &first.body).expect("unpack");
        let half = &next.body[..next.body.len() / 2];
        assert!(held.unpack(next.id, next.base, half).is_err());
        assert_eq!(held.ask(), NO_BASE);
    }
}
