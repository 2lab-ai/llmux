//! Raw input/output payload capture (`[raw_io]`, Feature B): one record per
//! proxied request holding the verbatim request body and the response body
//! delivered to the client, so the actual traffic can be replayed/audited
//! offline. Records are persisted in the day-partitioned store
//! ([`super::raw_store`], `$XDG_STATE_HOME/llmux/store/raw-io/`); the old
//! single `raw-io.jsonl` is only read now — imported once by the store and
//! scanned by [`find_record`] while that import is still pending. Nothing in
//! this module deletes raw-io data (the startup retention prune is gone).
//!
//! This is DISTINCT from activity persistence (`activity.jsonl`), which keeps
//! per-request *metadata* (status, tokens, model). This store keeps the payload
//! *bytes*.
//!
//! # Best-effort, never on the hot path
//!
//! An [`Exchange`] holds what is known before the answer; the one who delivers
//! the answer ends it with [`Exchange::finish`]. Building a record never fails
//! the request, and every IO/serialization error is swallowed. The proxy must
//! never block, backpressure, or mutate the bytes forwarded to the client to
//! capture them — so a streamed response body is only ever an *observed copy*
//! ([`RawCapture`]), filled on the relay's pump task AFTER each chunk has been
//! forwarded to the client and written when the client's stream has ended,
//! complete or not. Without an exchange (a disabled config, no state dir) the
//! copy keeps nothing.
//!
//! What the client got is the converter's output on a converted answer, the
//! upstream's bytes on a relayed one; where the two sides differ the record has
//! both ([`UpstreamRaw`]).
//!
//! # Bounds
//!
//! Each body is cut to the configurable `max_body_bytes`
//! ([`crate::config::RawIoConfig::max_body_bytes`], default
//! [`RESPONSE_CAP_BYTES`]) at the end of a character, with a
//! `…[truncated N bytes]` marker: one cap for every path, request and response
//! alike. The cap is separate from the debug request log's 8 KiB
//! ([`crate::proxy::logging::BODY_LOG_LIMIT`]), which would cut every real answer.
//! So an in-flight streamed request can pin up to `max_body_bytes` of each side
//! until it ends; tune it down if that is too much for the host.

use std::io::Seek as _;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use http::StatusCode;
use serde::{Deserialize, Serialize};

use super::server::SettingsLive;
use super::sse::RawCapture;

/// Schema version of a [`RawIoRecord`] line. Bump on a breaking layout change;
/// the store keeps lines it cannot parse verbatim, so old/new lines coexist.
pub const RECORD_VERSION: u8 = 1;

/// Default cap on each stored body. 8 MiB is generous for a real
/// request/response yet bounds the memory a pathological body can pin.
pub const RESPONSE_CAP_BYTES: usize = 8 * 1024 * 1024;

/// One raw-io line: the verbatim request/response payloads for a single proxied
/// request plus the correlation/attribution fields the forward path already
/// knows. Field-named JSON so adding a field stays backward-readable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(Default))]
pub struct RawIoRecord {
    /// Schema version ([`RECORD_VERSION`]).
    pub v: u8,
    /// Capture timestamp, millis since the Unix epoch.
    pub ts_ms: u64,
    /// The request's activity id (correlates with `activity.jsonl` /
    /// `codex-trace.jsonl` / the dashboard feed).
    pub id: u64,
    /// Backend group served ("claude"/"codex"), when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    /// Model served, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Account name that served the request, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    /// Pool of the lane `account` was leased from (`.prd/28`), when known.
    /// Additive: omitted when `None`; records written before the field load
    /// as `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool: Option<String>,
    /// HTTP status delivered to the client, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    /// Total request duration, millis — lets the session timeline derive an
    /// honest Σoutput/Σduration throughput (perf telemetry v1). Additive:
    /// `None` on records written before the field existed (those requests
    /// simply don't contribute to the session rate sums).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// Verbatim request body (bounded + truncation-marked at capture time).
    pub request_body: String,
    /// Response body delivered to the client (bounded + truncation-marked).
    pub response_body: String,
    /// Inbound client request headers, in wire order, SENSITIVE VALUES
    /// REDACTED at capture time (see `forward::redacted_header_pairs`).
    /// Additive: `None` on records written before headers were captured —
    /// the raw viewer renders that as "not captured", distinct from `Some([])`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_headers: Option<HeaderPairs>,
    /// Response headers delivered to the client (upstream's, post-sanitize),
    /// same redaction + additive semantics as `request_headers`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_headers: Option<HeaderPairs>,
    /// The upstream (proxy→API) half of a TRANSLATED exchange (codex/grok):
    /// the rewritten Responses-API request the proxy actually sent and the
    /// verbatim upstream reply it transformed for the client. `None` on the
    /// byte-identity claude passthrough — client and upstream payloads are the
    /// same bytes, so the raw viewer renders 2 payloads instead of 4.
    /// Additive: records written before this field load as `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream: Option<UpstreamRaw>,
}

/// The proxy→API side of one translated exchange (see
/// [`RawIoRecord::upstream`]). Headers arrive pre-redacted
/// (`forward::redacted_header_pairs`) so upstream bearer tokens never land on
/// disk. Every field is optional, as in the records of older versions.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpstreamRaw {
    /// Full upstream URL (`endpoint` + provider path), the `copy as curl`
    /// target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Rewritten request body the proxy sent upstream (bounded).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_body: Option<String>,
    /// Upstream request headers (wire order, credential values redacted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_headers: Option<HeaderPairs>,
    /// Verbatim upstream response body BEFORE transformation (bounded; the
    /// Responses-API SSE/JSON the converter consumed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_body: Option<String>,
    /// Upstream response headers (redacted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_headers: Option<HeaderPairs>,
}

/// Captured header pairs (wire order, values already redacted by the caller).
pub type HeaderPairs = Vec<(String, String)>;

/// A body as a record takes it: its first bytes, and how many there were.
#[cfg_attr(test, derive(Debug, PartialEq))]
pub(crate) struct Body<B> {
    kept: B,
    total: usize,
}

/// A request body until its answer is there.
pub(crate) type KeptBody = Body<Bytes>;

impl KeptBody {
    /// Shares the memory of a body that fits into the record. Of a bigger one only
    /// the start is kept, so that no long stream pins megabytes for a small record.
    pub fn of(body: &Bytes, limit: usize) -> Self {
        let total = body.len();
        let kept = if total > limit {
            Bytes::copy_from_slice(&body[..limit])
        } else {
            body.clone()
        };
        Self { kept, total }
    }
}

impl<'a> From<&'a [u8]> for Body<&'a [u8]> {
    fn from(whole: &'a [u8]) -> Self {
        Self {
            kept: whole,
            total: whole.len(),
        }
    }
}

impl<'a> From<&'a RawCapture> for Body<&'a [u8]> {
    fn from(tee: &'a RawCapture) -> Self {
        Self {
            kept: tee.bytes(),
            total: tee.total(),
        }
    }
}

impl<B: AsRef<[u8]>> Body<B> {
    /// The body as text of at most `limit` bytes, with a `…[truncated N bytes]`
    /// mark where something is missing. Bytes that are not UTF-8 are replaced, and
    /// each replacement counts as the three bytes it takes. No cut leaves half a
    /// character.
    fn text(&self, limit: usize) -> String {
        let kept = self.kept.as_ref();
        let kept = &kept[..kept.len().min(limit)];
        let mut text = String::with_capacity(kept.len());
        let mut taken = 0;
        for chunk in kept.utf8_chunks() {
            let (valid, invalid) = (chunk.valid(), chunk.invalid());
            let room = valid.floor_char_boundary(limit - text.len());
            text.push_str(&valid[..room]);
            taken += room;
            // The start of a character at the very end: the cut went through it.
            let half = kept.len() < self.total
                && taken + invalid.len() == kept.len()
                && std::str::from_utf8(invalid).is_err_and(|err| err.error_len().is_none());
            let mark = char::REPLACEMENT_CHARACTER;
            if room < valid.len() || half || text.len() + mark.len_utf8() > limit {
                break;
            }
            if !invalid.is_empty() {
                text.push(mark);
                taken += invalid.len();
            }
        }
        match self.total - taken {
            0 => text,
            dropped => format!("{text}…[truncated {dropped} bytes]"),
        }
    }
}

/// The request llmux sent upstream, where that is not the client's own, and what
/// came back.
pub(crate) struct UpstreamLeg {
    pub url: String,
    pub request_headers: HeaderPairs,
    pub request: KeptBody,
    pub reply: Reply,
}

/// What a record can say about the answer of the upstream.
pub(crate) enum Reply {
    /// It is not in the client's answer: that one is llmux's own.
    None,
    /// The record has it as it is after a conversion. The upstream's headers would
    /// describe other bytes.
    Converted,
    /// The record has its bytes, so also its headers.
    Verbatim(HeaderPairs),
}

/// What an exchange leaves in the store, up to its answer. Whoever delivers the
/// answer holds it until the end, when the handler that read the request can be
/// long gone.
pub(crate) struct Exchange {
    pub path: std::path::PathBuf,
    pub id: u64,
    pub group: Option<String>,
    pub model: Option<String>,
    pub account: Option<String>,
    pub pool: Option<String>,
    pub started: std::time::Instant,
    pub request: KeptBody,
    pub request_headers: HeaderPairs,
    /// The cap on every body of the record.
    pub max_body: usize,
    pub upstream: Option<UpstreamLeg>,
    pub live: Arc<SettingsLive>,
}

impl Exchange {
    /// Store the record: the client got `delivered` under `status` and `headers`,
    /// made of what the upstream sent, `received`. Never fails the request: a
    /// partition error falls back to the fsynced spool, and a spool failure is
    /// counted and logged by the store.
    pub fn finish<'a>(
        self,
        status: StatusCode,
        headers: HeaderPairs,
        delivered: impl Into<Body<&'a [u8]>>,
        received: impl Into<Body<&'a [u8]>>,
    ) {
        // Switched off while the answer was on its way.
        if !self.live.raw_io_enabled.load(Ordering::Relaxed) {
            return;
        }
        let max = self.max_body;
        let duration = self.started.elapsed();
        let record = RawIoRecord {
            v: RECORD_VERSION,
            ts_ms: now_ms(),
            id: self.id,
            group: self.group,
            model: self.model,
            account: self.account,
            pool: self.pool,
            status: Some(status.as_u16()),
            duration_ms: Some(u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)),
            request_body: self.request.text(max),
            response_body: delivered.into().text(max),
            request_headers: Some(self.request_headers),
            response_headers: Some(headers),
            upstream: self.upstream.map(|leg| {
                let mut half = UpstreamRaw {
                    url: Some(leg.url),
                    request_body: Some(leg.request.text(max)),
                    request_headers: Some(leg.request_headers),
                    ..Default::default()
                };
                if !matches!(leg.reply, Reply::None) {
                    half.response_body = Some(received.into().text(max));
                }
                if let Reply::Verbatim(headers) = leg.reply {
                    half.response_headers = Some(headers);
                }
                half
            }),
        };
        super::raw_store::store_for(&self.path).capture(&record);
    }
}

/// Wall-clock now, millis since the Unix epoch. Mirrors the idiom in
/// `tui::activity` / `forward`.
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// How far a record's capture timestamp may sit from the activity entry's
/// completion timestamp and still be "the same request" ([`find_record`]).
/// Capture and finish happen on the same host within milliseconds of each
/// other; 5 minutes absorbs any fold/flush lag while keeping id collisions
/// from OTHER daemon runs (the activity id is a per-process counter that
/// resets on restart) out of the match.
const FIND_TS_WINDOW_MS: u64 = 300_000;

/// Find activity `id` completed around `at_ms`: the store first, then — while
/// the legacy `raw-io.jsonl` at `path` is still awaiting import — a backwards
/// scan of that file. `None` when capture is disabled or nothing matches.
pub fn find_record(path: Option<&std::path::Path>, id: u64, at_ms: u64) -> Option<RawIoRecord> {
    match lookup(path, id, at_ms) {
        super::raw_store::Lookup::Found(record) => Some(*record),
        _ => None,
    }
}

/// [`find_record`] with the "archived" outcome kept, so the raw viewer can
/// say "restore DAY" instead of "unknown id".
pub fn lookup(path: Option<&std::path::Path>, id: u64, at_ms: u64) -> super::raw_store::Lookup {
    use super::raw_store::Lookup;
    let Some(path) = path else {
        return Lookup::NotFound;
    };
    match super::raw_store::store_for(path).find(id, at_ms) {
        Lookup::Found(record) => Lookup::Found(record),
        other => match path
            .exists()
            .then(|| find_record_jsonl(path, id, at_ms))
            .flatten()
        {
            Some(record) => Lookup::Found(Box::new(record)),
            None => other,
        },
    }
}

/// Every parseable record: the store's hot partitions, then any legacy
/// `raw-io.jsonl` still awaiting import. Diagnostic/test helper — it reads
/// whole bodies, so production readers use the store's metadata columns.
pub fn load_all(path: &std::path::Path) -> Vec<RawIoRecord> {
    let mut out = super::raw_store::store_for(path).load_hot_records();
    if let Ok(text) = std::fs::read_to_string(path) {
        out.extend(
            text.lines()
                .filter_map(|l| serde_json::from_str::<RawIoRecord>(l.trim()).ok()),
        );
    }
    out
}

/// Backwards scan of a legacy jsonl log for activity `id` completed around
/// `at_ms`, reading
/// the log BACKWARDS from the end (clicks land on recent entries; the file can
/// be tens of GB, so a forward scan would read all of it for every lookup).
///
/// Among the in-window id matches the one with the CLOSEST capture timestamp
/// to `at_ms` wins — never the first (= newest) match. The id alone is NOT
/// unique across daemon restarts (per-process counter), and two runs less
/// than the window apart can BOTH have an in-window record for the same id;
/// capture and completion are stamped at the same terminal moment on the same
/// host, so the true record sits within fold-lag milliseconds of `at_ms` and
/// min-distance selection is effectively exact (trinity review R2, gpt-5.6
/// MUST-FIX 1). Records are appended in capture-time order, so the scan
/// early-exits once it walks past `at_ms - FIND_TS_WINDOW_MS` (or, with a
/// candidate in hand, past the point where anything older must lose). Corrupt/
/// foreign lines are skipped. Strictly best-effort and read-only: any IO
/// error yields `None` (or the best candidate so far), never a panic.
pub(crate) fn find_record_jsonl(
    path: &std::path::Path,
    id: u64,
    at_ms: u64,
) -> Option<RawIoRecord> {
    let file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    // Cheap pre-filter fragment: a matching line MUST contain `"id":<id>,`
    // (field-named JSON, serde writes no spaces). Avoids parsing every line.
    let needle = format!("\"id\":{id},");
    let floor = at_ms.saturating_sub(FIND_TS_WINDOW_MS);
    let ceil = at_ms.saturating_add(FIND_TS_WINDOW_MS);
    let mut best: Option<(u64, RawIoRecord)> = None; // (distance to at_ms, record)
    let keep_best = |candidate: RawIoRecord, best: &mut Option<(u64, RawIoRecord)>| {
        let dist = candidate.ts_ms.abs_diff(at_ms);
        if best.as_ref().is_none_or(|(d, _)| dist < *d) {
            *best = Some((dist, candidate));
        }
    };

    const CHUNK: u64 = 256 * 1024;
    let mut reader = file;
    let mut pos = len;
    // Bytes of the (possibly partial) line carried over from the newer chunk.
    let mut carry: Vec<u8> = Vec::new();
    while pos > 0 {
        let take = CHUNK.min(pos);
        pos -= take;
        let mut buf = vec![0u8; usize::try_from(take).ok()?];
        reader.seek(std::io::SeekFrom::Start(pos)).ok()?;
        std::io::Read::read_exact(&mut reader, &mut buf).ok()?;
        buf.extend_from_slice(&carry);
        // Everything before the FIRST newline may be a partial line whose head
        // lives in the next-older chunk — carry it over (unless at file start).
        let first_nl = buf.iter().position(|&b| b == b'\n');
        let (head, complete) = match first_nl {
            Some(i) if pos > 0 => buf.split_at(i + 1),
            _ => (&[][..], &buf[..]),
        };
        for line in complete.split(|&b| b == b'\n').rev() {
            if line.is_empty() {
                continue;
            }
            let Ok(text) = std::str::from_utf8(line) else {
                continue;
            };
            if !text.contains(&needle) {
                continue;
            }
            let Ok(record) = serde_json::from_str::<RawIoRecord>(text.trim()) else {
                continue;
            };
            if record.id != id || record.v != RECORD_VERSION {
                continue;
            }
            let ts = record.ts_ms;
            if ts >= floor && ts <= ceil {
                keep_best(record, &mut best);
                // Scanning backwards, timestamps only get older: once we are
                // AT/BELOW at_ms with a candidate this close, nothing older
                // can sit closer — done.
                if let Some((dist, _)) = &best {
                    if ts <= at_ms && at_ms.abs_diff(ts) >= *dist {
                        return best.map(|(_, r)| r);
                    }
                }
                continue;
            }
            if ts < floor {
                // Append order: everything further back is older still.
                return best.map(|(_, r)| r);
            }
        }
        // Time-based early exit even when no id matched in this chunk: parse
        // the OLDEST complete line here (one parse per 256 KiB); if it is
        // already before the window, everything further back is older still.
        if let Some(oldest) = complete
            .split(|&b| b == b'\n')
            .find(|l| !l.is_empty())
            .and_then(|l| std::str::from_utf8(l).ok())
            .and_then(|t| serde_json::from_str::<RawIoRecord>(t.trim()).ok())
        {
            if oldest.ts_ms < floor {
                return best.map(|(_, r)| r);
            }
        }
        carry = head.to_vec();
    }
    best.map(|(_, r)| r)
}

#[cfg(test)]
impl RawIoRecord {
    /// A record of two bodies and nothing else.
    pub(crate) fn of(id: u64, ts_ms: u64, request: &str, response: &str) -> Self {
        Self {
            v: RECORD_VERSION,
            ts_ms,
            id,
            request_body: request.into(),
            response_body: response.into(),
            ..Self::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proxy::raw_store::store_for;

    fn rec(id: u64, ts_ms: u64) -> RawIoRecord {
        RawIoRecord {
            group: Some("claude".into()),
            model: Some("claude-sonnet-4".into()),
            account: Some("acct-a".into()),
            status: Some(200),
            request_headers: Some(vec![("content-type".into(), "application/json".into())]),
            response_headers: Some(vec![("request-id".into(), "req_1".into())]),
            ..RawIoRecord::of(
                id,
                ts_ms,
                r#"{"model":"m","messages":[]}"#,
                r#"{"id":"msg_1"}"#,
            )
        }
    }

    const MS_PER_DAY: u64 = 86_400_000;

    /// The verbatim stored lines (the bytes the legacy append wrote), in
    /// insertion order, from the store anchored at `path`.
    fn stored_lines(path: &std::path::Path) -> Vec<String> {
        super::super::raw_store::store_for(path)
            .load_hot_records()
            .iter()
            .map(|r| serde_json::to_string(r).expect("json"))
            .collect()
    }

    /// A unique `<dir>/raw-io.jsonl` (its store lives in `<dir>/store/`).
    fn tmp_path(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "llmux-rawio-test-{}-{}-{tag}",
            std::process::id(),
            ulid::Ulid::new()
        ));
        std::fs::create_dir_all(&dir).expect("tmp dir");
        dir.join("raw-io.jsonl")
    }

    #[test]
    fn record_round_trips_through_json_with_fields_intact() {
        let path = tmp_path("roundtrip");
        let record = rec(7, 1_700_000_000_000);
        store_for(&path).capture(&record);

        let parsed = stored_lines(&path)
            .pop()
            .map(|l| serde_json::from_str::<RawIoRecord>(&l).expect("one parseable line"))
            .expect("record stored");
        assert_eq!(parsed, record, "all fields survive the round-trip");
        assert_eq!(parsed.v, RECORD_VERSION);
        assert_eq!(parsed.id, 7);
        assert_eq!(parsed.status, Some(200));
        assert_eq!(parsed.request_body, r#"{"model":"m","messages":[]}"#);
        assert_eq!(parsed.response_body, r#"{"id":"msg_1"}"#);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn upstream_half_round_trips_and_stays_off_passthrough_records(/* UI-8 */) {
        let path = tmp_path("upstream");
        // A translated exchange carries the rewritten upstream half…
        let mut record = rec(9, 1_700_000_000_000);
        record.upstream = Some(UpstreamRaw {
            url: Some("https://api.example.com/responses".into()),
            request_body: Some(r#"{"input":[]}"#.into()),
            request_headers: Some(vec![("authorization".into(), "•••redacted".into())]),
            response_body: Some("event: response.completed\n\n".into()),
            response_headers: Some(vec![("x-request-id".into(), "req_9".into())]),
        });
        store_for(&path).capture(&record);
        let line = stored_lines(&path).pop().expect("written");
        let parsed: RawIoRecord = serde_json::from_str(line.trim()).expect("parseable");
        assert_eq!(parsed, record, "upstream half survives the round-trip");
        // …while a passthrough record (upstream: None) serializes WITHOUT the
        // key at all (additive schema), and a pre-UI-8 line parses to None.
        let path = tmp_path("upstream-none");
        store_for(&path).capture(&rec(1, 1));
        let line = stored_lines(&path).pop().expect("written");
        assert!(!line.contains("\"upstream\""), "absent, not null: {line}");
        let old: RawIoRecord = serde_json::from_str(line.trim()).expect("parseable");
        assert_eq!(old.upstream, None);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_body_is_cut_at_the_cap_and_says_how_much_is_missing() {
        // '€' is 3 bytes: a cut never leaves a part of it.
        for (body, limit, stored) in [
            ("resp", 32, "resp"),
            ("0123456789", 10, "0123456789"),
            ("0123456789abc", 10, "0123456789…[truncated 3 bytes]"),
            ("x€€", 7, "x€€"),
            ("x€€", 6, "x€…[truncated 3 bytes]"),
            ("x€€", 2, "x…[truncated 6 bytes]"),
            // A mark for the lost character would fit, but it was not broken.
            ("x😀y", 4, "x…[truncated 5 bytes]"),
        ] {
            assert_eq!(stored_text(body.as_bytes(), limit), stored);
        }
        // Bytes that are no text are replaced. A replacement takes three bytes, and
        // the cap is for what is stored.
        for (body, limit, stored) in [
            (&b"a\xffb"[..], 32, "a\u{fffd}b"),
            (b"\xff\xff\xff", 6, "\u{fffd}\u{fffd}…[truncated 1 bytes]"),
            (b"a\xffx\xe2\x82\xacz", 5, "a\u{fffd}x…[truncated 4 bytes]"),
            // This looks like the start of a character, but no cut made it.
            (b"a\xc2bcdef", 5, "a\u{fffd}b…[truncated 4 bytes]"),
            // Half a character that nobody cut came like this.
            (b"a\xe2\x82", 32, "a\u{fffd}"),
        ] {
            assert_eq!(stored_text(body, limit), stored);
        }
    }

    /// A stream of minutes must not hold the megabytes of its request for a record
    /// that shows the start.
    #[test]
    fn a_cut_body_lets_go_of_the_rest() {
        let body = Bytes::from(vec![b'x'; 100]);
        let cut = KeptBody::of(&body, 10);
        assert!(body.is_unique());
        assert_eq!(cut.text(10), "xxxxxxxxxx…[truncated 90 bytes]");
        let whole = KeptBody::of(&body, 100);
        assert!(!body.is_unique(), "shared, not copied");
        assert_eq!(whole.text(100).len(), 100);
    }

    /// The same whether the body is there whole, was kept for later, or streamed by.
    fn stored_text(body: &[u8], limit: usize) -> String {
        let whole = Body::from(body).text(limit);
        let kept = KeptBody::of(&Bytes::copy_from_slice(body), limit);
        assert!(kept.kept.len() <= limit, "no more than the record needs");
        assert_eq!(kept.text(limit), whole, "kept");
        let mut tee = RawCapture::new(limit);
        for chunk in body.chunks(2) {
            tee.push(chunk);
        }
        assert_eq!(Body::from(&tee).text(limit), whole, "streamed");
        whole
    }

    /// Every body has the cap of the exchange, and the upstream half is there
    /// only when the request was rewritten. Once the store is off there is no record.
    #[test]
    fn a_finished_exchange_is_one_record_of_both_sides() {
        let path = tmp_path("exchange");
        let live = Arc::new(SettingsLive::from_config(&crate::config::Config::default()));
        let exchange = |id, upstream| Exchange {
            path: path.clone(),
            id,
            group: Some("codex".into()),
            model: Some("gpt-6.2-sol".into()),
            account: Some("acct-a".into()),
            pool: Some("shared".into()),
            started: std::time::Instant::now(),
            request: KeptBody::of(&Bytes::from_static(b"client request"), 6),
            request_headers: vec![("x-client".into(), "1".into())],
            max_body: 6,
            upstream,
            live: live.clone(),
        };
        let leg = UpstreamLeg {
            url: "https://api.example.com/responses".into(),
            request_headers: vec![("x-llmux".into(), "2".into())],
            request: KeptBody::of(&Bytes::from_static(b"upstream request"), 6),
            reply: Reply::Verbatim(vec![("x-request-id".into(), "3".into())]),
        };
        let mut received = RawCapture::new(6);
        received.push(b"upstream answer");
        let client = || vec![("content-type".into(), "text/event-stream".into())];
        exchange(1, Some(leg)).finish(StatusCode::OK, client(), &b"answer"[..], &received);
        exchange(2, None).finish(
            StatusCode::BAD_REQUEST,
            client(),
            &b"refused"[..],
            &b"refused"[..],
        );
        let off = exchange(3, None);
        live.raw_io_enabled.store(false, Ordering::Relaxed);
        off.finish(StatusCode::OK, client(), &b""[..], &b""[..]);

        let stored = store_for(&path).load_hot_records();
        assert_eq!(stored.len(), 2);
        let one = stored.iter().find(|r| r.id == 1).expect("stored");
        assert_eq!(one.group.as_deref(), Some("codex"));
        assert_eq!(one.model.as_deref(), Some("gpt-6.2-sol"));
        assert_eq!(one.account.as_deref(), Some("acct-a"));
        assert_eq!(one.pool.as_deref(), Some("shared"));
        assert_eq!(one.status, Some(200));
        assert!(one.duration_ms.is_some());
        assert_eq!(one.request_body, "client…[truncated 8 bytes]");
        assert_eq!(one.response_body, "answer");
        let pairs = |name: &str, value: &str| Some(vec![(name.to_string(), value.to_string())]);
        assert_eq!(one.request_headers, pairs("x-client", "1"));
        assert_eq!(
            one.response_headers,
            pairs("content-type", "text/event-stream")
        );
        assert_eq!(
            one.upstream,
            Some(UpstreamRaw {
                url: Some("https://api.example.com/responses".into()),
                request_body: Some("upstre…[truncated 10 bytes]".into()),
                request_headers: pairs("x-llmux", "2"),
                response_body: Some("upstre…[truncated 9 bytes]".into()),
                response_headers: pairs("x-request-id", "3"),
            })
        );
        let two = stored.iter().find(|r| r.id == 2).expect("stored");
        assert_eq!(two.status, Some(400));
        assert_eq!(two.response_body, "refuse…[truncated 1 bytes]");
        assert_eq!(two.upstream, None);
    }

    #[test]
    fn find_record_matches_id_within_the_ts_window() {
        let path = tmp_path("find");
        // Two daemon runs reuse id 5: an old run at day 1 and a fresh run at
        // day 2. Another id sits between them.
        let day = MS_PER_DAY;
        store_for(&path).capture(&rec(5, day));
        store_for(&path).capture(&rec(9, day + 500_000));
        store_for(&path).capture(&rec(5, 2 * day));

        // Looked up near its own completion time, each run's record wins.
        let new = find_record(Some(&path), 5, 2 * day + 1_000).expect("newest id-5");
        assert_eq!(new.ts_ms, 2 * day);
        let old = find_record(Some(&path), 5, day + 1_000).expect("oldest id-5");
        assert_eq!(old.ts_ms, day);
        // Headers written at capture time come back intact.
        assert_eq!(
            new.request_headers.as_deref(),
            Some(&[("content-type".to_string(), "application/json".to_string())][..])
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn find_record_prefers_the_closest_ts_within_one_window(/* trinity R2 */) {
        // Two daemon runs 2 minutes apart reuse id=1 — BOTH records sit inside
        // each other's ±5 min window, so the window alone cannot disambiguate.
        // The lookup must return the record CLOSEST to the entry's completion
        // time, not the first (= newest) match the backwards scan meets.
        let path = tmp_path("find-closest");
        let t_old = 100 * MS_PER_DAY; // "12:00" — pre-restart run
        let t_new = t_old + 120_000; // "12:02" — post-restart run, same id
        store_for(&path).capture(&rec(1, t_old));
        store_for(&path).capture(&rec(1, t_new));

        let old = find_record(Some(&path), 1, t_old + 500).expect("old entry resolves");
        assert_eq!(old.ts_ms, t_old, "12:00 activity gets the 12:00 raw record");
        let new = find_record(Some(&path), 1, t_new + 500).expect("new entry resolves");
        assert_eq!(new.ts_ms, t_new, "12:02 activity gets the 12:02 raw record");
        // Equidistant-ish query still lands on the strictly closer one.
        let mid = find_record(Some(&path), 1, t_old + 50_000).expect("mid query");
        assert_eq!(mid.ts_ms, t_old, "50s vs 70s away — closer record wins");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn find_record_misses_unknown_id_or_out_of_window() {
        let path = tmp_path("find-miss");
        store_for(&path).capture(&rec(5, MS_PER_DAY));
        // Unknown id.
        assert!(find_record(Some(&path), 6, MS_PER_DAY).is_none());
        // Same id, completion time far outside the ±5 min window.
        assert!(find_record(Some(&path), 5, 3 * MS_PER_DAY).is_none());
        // Disabled capture (no path) is a silent miss.
        assert!(find_record(None, 5, MS_PER_DAY).is_none());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn pre_header_records_still_parse_with_headers_absent() {
        // A line written before the header fields existed must deserialize
        // with `None` headers (additive schema), and find_record must return it.
        let path = tmp_path("pre-header");
        let line = format!(
            "{{\"v\":1,\"ts_ms\":{},\"id\":3,\"request_body\":\"{{}}\",\"response_body\":\"ok\"}}",
            MS_PER_DAY
        );
        std::fs::write(&path, format!("{line}\n")).expect("write");
        let record = find_record(Some(&path), 3, MS_PER_DAY).expect("old line found");
        assert_eq!(record.request_headers, None);
        assert_eq!(record.response_headers, None);
        let _ = std::fs::remove_file(&path);
    }
}
