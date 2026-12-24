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
//! client                                 daemon
//!   x-llmux-dashboard-base: none     ->
//!                                    <-  [id 7][no base][whole document, zstd]
//!   x-llmux-dashboard-base: 7        ->
//!                                    <-  [id 8][base 7][zstd against document 7]
//! ```
//!
//! Both ids travel in the body, so a proxy that drops headers it does not know
//! cannot separate them from the document.

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// Request: the id of the document the client holds, or [`NO_BASE`].
pub const BASE_HEADER: &str = "x-llmux-dashboard-base";
/// Marks a compressed body. An older daemon answers `application/json`.
pub const CONTENT_TYPE: &str = "application/vnd.llmux.dashboard+zstd";
/// [`BASE_HEADER`] of a client that holds no document yet.
pub const NO_BASE: &str = "none";

const LEVEL: i32 = 3;
/// Documents kept for clients to build on, one per attached client. A client
/// whose document is gone gets a whole one.
const KEPT: usize = 8;
/// A client polls every second; one that has been silent this long starts over.
const KEPT_FOR: Duration = Duration::from_secs(30);
/// Largest window either side uses (128 MiB), far above any real document.
const MAX_WINDOW_LOG: u32 = 27;
/// Refuse to unpack more than this: a broken body must not eat the client's
/// memory.
const MAX_DOCUMENT_BYTES: u64 = 256 * 1024 * 1024;

/// Compress `doc`, against `base` when the reader holds it.
fn encode(doc: &[u8], base: Option<&[u8]>) -> io::Result<Vec<u8>> {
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
fn decode(body: &[u8], base: Option<&[u8]>) -> io::Result<Vec<u8>> {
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
    pub fn pack(&self, doc: Vec<u8>, asked: &str, now: Instant) -> io::Result<Vec<u8>> {
        let doc = Arc::new(doc);
        let (id, base) = {
            let mut state = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            state
                .docs
                .retain(|(_, at, _)| now.saturating_duration_since(*at) < KEPT_FOR);
            // Taken out: the client moves on to the new document, so each client
            // holds one place, in whatever order they poll.
            let base = asked
                .parse::<u64>()
                .ok()
                .and_then(|id| state.docs.iter().position(|(kept, ..)| *kept == id))
                .and_then(|at| state.docs.remove(at))
                .map(|(id, _, doc)| (id, doc));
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
        let packed = encode(&doc, base.as_ref().map(|(_, bytes)| bytes.as_slice()))?;
        let mut body = Vec::with_capacity(16 + packed.len());
        body.extend_from_slice(&id.to_le_bytes());
        // Ids start at 1, so 0 says the body stands alone.
        body.extend_from_slice(&base.map_or(0, |(id, _)| id).to_le_bytes());
        body.extend_from_slice(&packed);
        Ok(body)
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
    pub fn unpack(&mut self, body: &[u8]) -> io::Result<&[u8]> {
        let held = self.doc.take();
        let short = || io::Error::other("the dashboard answer is cut short");
        let (id, rest) = body.split_first_chunk().ok_or_else(short)?;
        let (base, packed) = rest.split_first_chunk().ok_or_else(short)?;
        let doc = match (u64::from_le_bytes(*base), &held) {
            (0, _) => decode(packed, None)?,
            (base, Some((id, bytes))) if *id == base => decode(packed, Some(bytes))?,
            _ => {
                return Err(io::Error::other(
                    "the daemon built on a dashboard document this client does not hold",
                ))
            }
        };
        Ok(&self.doc.insert((u64::from_le_bytes(*id), doc)).1)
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
    fn document(client: usize, tick: u64) -> Vec<u8> {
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
            "client": client,
            "uptime_secs": tick,
            "activity": rows,
            "totals": { "requests": 1000 + tick },
        }))
        .expect("json")
    }

    fn base_of(body: &[u8]) -> u64 {
        u64::from_le_bytes(body[8..16].try_into().expect("8 bytes"))
    }

    #[test]
    fn a_poll_costs_a_hundredth_of_the_document_or_less() {
        let sent = Sent::default();
        let mut held = Held::default();
        let now = Instant::now();
        for tick in 0..5 {
            let doc = document(0, tick);
            let at = now + Duration::from_secs(tick);
            let body = sent.pack(doc.clone(), &held.ask(), at).expect("pack");
            assert_eq!(base_of(&body) != 0, tick > 0);
            if tick > 0 {
                assert!(
                    body.len() * 100 < doc.len(),
                    "{} of {} bytes",
                    body.len(),
                    doc.len()
                );
            }
            let got = held.unpack(&body).expect("unpack");
            assert!(got == doc.as_slice(), "the document must arrive unchanged");
        }
    }

    /// Text that does not compress by itself, so only the base can make the
    /// answer small, and larger than the smallest window.
    #[test]
    fn a_large_document_builds_on_its_base() {
        let mut state = 1u64;
        let base: Vec<u8> = (0..3 << 20)
            .map(|_| {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1);
                (state >> 56) as u8
            })
            .collect();
        let mut next = base.clone();
        next.extend_from_slice(b"tail");
        let alone = encode(&next, None).expect("encode");
        assert!(alone.len() > base.len() / 2, "{}", alone.len());
        let built = encode(&next, Some(&base)).expect("encode");
        assert!(built.len() * 100 < next.len(), "{}", built.len());
        assert!(decode(&built, Some(&base)).expect("decode") == next);
    }

    #[test]
    fn eight_clients_each_get_their_own_document_in_any_order() {
        let sent = Sent::default();
        let mut clients: Vec<(usize, Held)> = (0..8).map(|i| (i, Held::default())).collect();
        let now = Instant::now();
        for tick in 0..4 {
            for (client, held) in &mut clients {
                let doc = document(*client, tick);
                let body = sent.pack(doc.clone(), &held.ask(), now).expect("pack");
                assert_eq!(base_of(&body) != 0, tick > 0);
                assert!(held.unpack(&body).expect("unpack") == doc.as_slice());
            }
            clients.reverse();
        }
    }

    #[test]
    fn an_unknown_or_expired_base_gets_a_whole_document() {
        let sent = Sent::default();
        let now = Instant::now();
        let mut held = Held::default();
        let first = sent.pack(document(0, 0), NO_BASE, now).expect("pack");
        held.unpack(&first).expect("unpack");
        for asked in ["", "0", "12", "not a number", "-1"] {
            let body = sent.pack(document(0, 1), asked, now).expect("pack");
            assert_eq!(base_of(&body), 0, "{asked:?}");
        }
        let body = sent
            .pack(document(0, 1), &held.ask(), now + KEPT_FOR)
            .expect("pack");
        assert_eq!(base_of(&body), 0);
        assert!(held.unpack(&body).expect("unpack") == document(0, 1).as_slice());
    }

    #[test]
    fn a_client_goes_on_with_a_restarted_daemon() {
        let now = Instant::now();
        let mut held = Held::default();
        let before = Sent::default().pack(document(0, 0), &held.ask(), now);
        held.unpack(&before.expect("pack")).expect("unpack");

        let restarted = Sent::default();
        for tick in 1..3 {
            let doc = document(0, tick);
            let body = restarted.pack(doc.clone(), &held.ask(), now).expect("pack");
            assert_eq!(base_of(&body) != 0, tick > 1);
            assert!(held.unpack(&body).expect("unpack") == doc.as_slice());
        }
    }

    #[test]
    fn a_wrong_or_broken_answer_is_an_error_and_the_client_starts_over() {
        let sent = Sent::default();
        let now = Instant::now();
        let first = sent.pack(document(0, 0), NO_BASE, now).expect("pack");
        let holding = || {
            let mut held = Held::default();
            held.unpack(&first).expect("unpack");
            held
        };
        let next = sent
            .pack(document(0, 1), &holding().ask(), now)
            .expect("pack");
        assert_ne!(base_of(&next), 0);

        // Another document under the id the daemon built on.
        let mut wrong = holding();
        if let Some((_, doc)) = &mut wrong.doc {
            doc.fill(b'x');
        }
        let cut = &next[..next.len() / 2];
        for (what, mut held, body) in [
            ("never held the base", Held::default(), &next[..]),
            ("holds another document", wrong, &next[..]),
            ("cut in the document", holding(), cut),
            ("cut in the ids", holding(), &next[..9]),
            ("empty", holding(), &[][..]),
        ] {
            assert!(held.unpack(body).is_err(), "{what}");
            assert_eq!(held.ask(), NO_BASE, "{what}");
        }
        assert!(holding().unpack(&next).is_ok());
    }
}
