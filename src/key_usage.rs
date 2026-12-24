//! Durable per-tenant usage store (`docs/keys-history/spec.md`, trace K).
//!
//! The keys panel used to read LIFETIME aggregates the activity fold keeps in
//! RAM: no windows, no filters, and everything older than the in-memory ring
//! only as long as `activity.jsonl` could be replayed at boot. This module is
//! the durable half: ONE indexed SQLite table of finished-request metadata,
//! queried with an exact rolling window + model filter and nothing else.
//!
//! Deliberate boundaries:
//!
//! - **Metadata only.** A row is `(when, tenant, group, model, status, token
//!   counts, request count)` — the count is 0 on a sub-usage row (#278). No
//!   prompt, no excerpt, no credential, no digest — the panel never needs
//!   them and the file sits next to the config that does hold secrets, so it
//!   is created owner-only (0600 in a 0700 directory).
//! - **Keys-only.** `activity.jsonl` keeps serving every other feature
//!   (activity ring, sessions, per-model stats, infinite scroll). This store
//!   is additive; nothing is deleted or migrated away from it.
//! - **Never on the serving path.** Writes go to a bounded queue drained by
//!   one dedicated thread ([`KeyUsageStore::record`] does no disk IO and never
//!   blocks), reads are bounded indexed `GROUP BY` queries meant for
//!   `spawn_blocking` — never a per-frame query, never a full-history clone.
//! - **Coverage is what the fold sees.** Rows come from
//!   `ActivityEvent::RequestFinished`, which the proxy `try_send`s
//!   best-effort: an event dropped on a full activity channel is not billed
//!   here either. This store is faithful metering of *observed completions*,
//!   not an independent request ledger — and a failed write is surfaced
//!   ([`UsageHealth`]), never rendered as a valid zero.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use crate::dashboard::{KeyRowDoc, TenantModelDoc, TenantUsageDoc};
use crate::pricing::PriceClass;
use crate::tui::activity::{normalize_model, UsageCoverage};
use crate::tui::{ActivityEvent, MissingCounts, SubUsage, TokenCounts};

/// Schema version stored in `meta`. Bump only with a migration.
/// v2 (#278): the `requests` column — `1` for a finished request, `0` for a
/// sub-usage row (tokens booked under another model, not a request).
/// v3 (#278): `cache_creation_extended` (the extended-TTL subset of
/// `cache_creation`: Anthropic 1h, OpenAI 12h writes) and
/// `web_search_requests`, both default 0 — what every older row means.
/// v4 (#278): `price_class` — the row's price class
/// ([`PriceClass`]) plus optional missing-counter flags as compact JSON.
/// `''` is the standard class with no evidence that numeric zeros were measured.
pub const SCHEMA_VERSION: u32 = 4;

/// Schema version of `activity.jsonl` lines this importer understands — the
/// SAME constant the writer stamps them with ([`crate::tui::activity`]), not a
/// copy that can drift. Lines carrying any other version are skipped, exactly
/// like the activity replay skips them.
use crate::tui::activity::PERSIST_VERSION as LEGACY_PERSIST_VERSION;

/// Rows buffered for the writer thread before new ones are dropped. Metering
/// must never apply backpressure to the fold (same rule as the activity
/// channel); a drop is counted and surfaced in [`UsageHealth::dropped`].
const WRITE_QUEUE_MAX: u64 = 20_000;

/// Rows per import transaction: bounds the write-lock hold time and makes a
/// crash mid-import resume from the last committed offset.
const IMPORT_CHUNK: usize = 2_000;

/// The bucket an unattributed request is booked against — pre-tenant legacy
/// history. Deliberately NOT coerced into a live bucket. Mirrors
/// [`crate::tui::activity`]'s `unknown` client bucket.
const UNKNOWN_TENANT: &str = "unknown";

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

#[derive(Debug, thiserror::Error)]
pub enum UsageError {
    #[error("invalid usage price metadata: {0}")]
    PriceMetadata(#[from] serde_json::Error),
    #[error("usage store at {path}: {source}")]
    Sqlite {
        path: String,
        #[source]
        source: rusqlite::Error,
    },
    #[error("usage store io at {path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
}

impl UsageError {
    fn sqlite(path: &str, source: rusqlite::Error) -> Self {
        Self::Sqlite {
            path: path.to_string(),
            source,
        }
    }

    fn io(path: &Path, source: std::io::Error) -> Self {
        Self::Io {
            path: path.display().to_string(),
            source,
        }
    }
}

// ---------------------------------------------------------------------------
// Window
// ---------------------------------------------------------------------------

/// Trailing window the keys panel aggregates over. Every non-`All` variant is
/// an EXACT closed interval `[now - duration, now]`; `All` is `[0, now]`. No
/// variant ever includes a future stamp — a clock-skewed row must not invent
/// usage that has not happened.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UsageWindow {
    /// Full retained history — the backwards-compatible default.
    #[default]
    All,
    H1,
    H24,
    D7,
    D14,
    D30,
    D90,
}

impl UsageWindow {
    /// Every offered window, in the order `w` cycles them.
    pub const ALL: [UsageWindow; 7] = [
        Self::All,
        Self::H1,
        Self::H24,
        Self::D7,
        Self::D14,
        Self::D30,
        Self::D90,
    ];

    /// Wire/label form (`all`, `1h`, `24h`, `7d`, `14d`, `30d`, `90d`).
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::All => "all",
            Self::H1 => "1h",
            Self::H24 => "24h",
            Self::D7 => "7d",
            Self::D14 => "14d",
            Self::D30 => "30d",
            Self::D90 => "90d",
        }
    }

    /// Parse the wire form. `None` for anything else — an unknown window is a
    /// client error, never a silent fallback to `all`.
    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|w| w.as_str() == raw)
    }

    /// Window length in millis; `None` for [`Self::All`].
    pub fn duration_ms(&self) -> Option<u64> {
        let hour = 3_600_000_u64;
        Some(match self {
            Self::All => return None,
            Self::H1 => hour,
            Self::H24 => 24 * hour,
            Self::D7 => 7 * 24 * hour,
            Self::D14 => 14 * 24 * hour,
            Self::D30 => 30 * 24 * hour,
            Self::D90 => 90 * 24 * hour,
        })
    }

    /// Next window in the `w` cycle (wraps).
    pub fn next(self) -> Self {
        let idx = Self::ALL.iter().position(|w| *w == self).unwrap_or(0);
        Self::ALL[(idx + 1) % Self::ALL.len()]
    }

    /// Inclusive lower bound of the window at `now_ms` (0 for `All`).
    pub fn from_ms(&self, now_ms: u64) -> u64 {
        match self.duration_ms() {
            Some(d) => now_ms.saturating_sub(d),
            None => 0,
        }
    }
}

// ---------------------------------------------------------------------------
// Query + report
// ---------------------------------------------------------------------------

/// One bounded keys-usage query: a window, an optional exact-name model
/// filter, and the instant the window is anchored at.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UsageQuery {
    pub window: UsageWindow,
    /// Selected models (already normalized). EMPTY = every model, and then —
    /// and only then — requests with no attributed model are included too.
    pub models: Vec<String>,
    pub now_ms: u64,
}

impl UsageQuery {
    pub fn new(window: UsageWindow, now_ms: u64) -> Self {
        Self {
            window,
            models: Vec::new(),
            now_ms,
        }
    }

    /// Restrict to these models (normalized + deduped + sorted, so the query
    /// and the echoed filter are canonical).
    pub fn with_models<I, S>(mut self, models: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let set: BTreeSet<String> = models
            .into_iter()
            .map(|m| normalize_model(m.as_ref()))
            .filter(|m| !m.is_empty())
            .collect();
        self.models = set.into_iter().collect();
        self
    }
}

/// One tenant's aggregate over the queried window (unpriced — pricing needs
/// the daemon's overrides and happens one layer up, in [`usage_doc`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TenantUsage {
    pub tenant: String,
    pub requests: u64,
    pub ok: u64,
    pub errors: u64,
    pub tokens_in: u64,
    pub tokens_out: u64,
    /// First/last matched request in the window (epoch ms; 0 = none).
    pub first_ms: u64,
    pub last_ms: u64,
    /// Per-(group, model) cells, sorted by total tokens desc.
    pub models: Vec<ModelUsage>,
    /// A billable row without a model or provider has no breakdown cell.
    pub unattributed_inference: bool,
    pub missing: MissingCounts,
}

/// One tenant's usage of one served model within the window.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelUsage {
    pub group: String,
    pub model: String,
    pub requests: u64,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub cache_read: u64,
    pub cache_creation: u64,
    /// Extended-TTL subset of `cache_creation` and web searches (#278).
    pub cache_creation_extended: u64,
    pub web_search_requests: u64,
    /// The tokens of the non-standard price classes among the counters
    /// above (#278, schema v4), so the cell prices as the sum of its rows.
    pub classes: crate::pricing::ClassSplit,
    pub(crate) coverage: UsageCoverage,
    /// Subset retained in usage but excluded from all tariff calculations.
    unclassified: Option<TokenCounts>,
}

impl ModelUsage {
    /// The cell's summed counters, for pricing (linear, so the cell prices
    /// as the sum of its rows).
    pub fn token_counts(&self) -> TokenCounts {
        TokenCounts {
            missing: self.coverage.missing,
            input: self.tokens_in,
            output: self.tokens_out,
            cache_read: Some(self.cache_read),
            cache_creation: Some(self.cache_creation),
            cache_creation_extended: Some(self.cache_creation_extended),
            web_search_requests: Some(self.web_search_requests),
        }
    }
}

/// The result of one [`UsageQuery`]: the matched tenant rows plus the filter
/// metadata the UI echoes (so a filtered view can never be relabelled as
/// lifetime data).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UsageReport {
    pub window: UsageWindow,
    /// The applied model filter (empty = all).
    pub models: Vec<String>,
    /// Distinct models OBSERVED in the window — what the picker offers.
    pub available_models: Vec<String>,
    pub from_ms: u64,
    pub to_ms: u64,
    /// Matched request count (the receipt that "empty" means empty).
    pub rows: u64,
    pub tenants: Vec<TenantUsage>,
}

// ---------------------------------------------------------------------------
// Row
// ---------------------------------------------------------------------------

/// One durable usage row: finished-request metadata, nothing else.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UsageRow {
    pub ts_ms: u64,
    /// Per-process request id — with `ts_ms` it forms the dedup identity that
    /// makes the legacy import idempotent against live writes.
    pub request_id: u64,
    pub tenant: String,
    pub group: Option<String>,
    /// Normalized served model ([`normalize_model`]); `None` when the request
    /// failed before routing.
    pub model: Option<String>,
    pub status: u16,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub cache_read: u64,
    pub cache_creation: u64,
    /// The extended-TTL subset of `cache_creation` (Anthropic 1h, OpenAI
    /// 12h) and the Anthropic web searches (#278); 0 when not reported.
    pub cache_creation_extended: u64,
    pub web_search_requests: u64,
    /// `None` = the request itself (one request). `Some(n)` = the request's
    /// `n`-th sub-usage ([`crate::tui::SubUsage`], #278): tokens booked under
    /// their own model that are NOT a request (`requests = 0`).
    pub sub_index: Option<u32>,
    /// The request's (or sub-usage's) price class, resolved when the request
    /// was recorded (#278, schema v4). Standard on every older row.
    pub price_class: PriceClass,
    /// Counts stored as numeric placeholders, not measured zeros.
    pub missing: MissingCounts,
}

impl UsageRow {
    pub fn new(
        ts_ms: u64,
        request_id: u64,
        tenant: Option<&str>,
        group: Option<&str>,
        model: Option<&str>,
        status: u16,
    ) -> Self {
        Self {
            ts_ms,
            request_id,
            tenant: match tenant {
                Some(id) if !id.is_empty() => id.to_string(),
                _ => UNKNOWN_TENANT.to_string(),
            },
            group: group.map(str::to_string),
            model: model
                .map(normalize_model)
                .filter(|m: &String| !m.is_empty()),
            status,
            missing: MissingCounts::BOTH,
            ..Default::default()
        }
    }

    pub fn with_tokens(
        mut self,
        tokens_in: u64,
        tokens_out: u64,
        cache_read: u64,
        cache_creation: u64,
    ) -> Self {
        self.missing = MissingCounts::default();
        self.tokens_in = tokens_in;
        self.tokens_out = tokens_out;
        self.cache_read = cache_read;
        self.cache_creation = cache_creation;
        self
    }

    /// [`Self::with_tokens`] from a request's (or sub-usage's) counters,
    /// the extended-TTL write subset and the web searches included; a
    /// missing input/output keeps its marker beside the numeric 0. The extended
    /// subset is clamped to the write total, as every parser clamps it (a
    /// hand-edited `activity.jsonl` line could claim more).
    pub fn with_counts(self, t: &TokenCounts) -> Self {
        let mut row = self.with_tokens(
            t.input,
            t.output,
            t.cache_read.unwrap_or(0),
            t.cache_creation.unwrap_or(0),
        );
        row.cache_creation_extended = t
            .cache_creation_extended
            .unwrap_or(0)
            .min(row.cache_creation);
        row.web_search_requests = t.web_search_requests.unwrap_or(0);
        row.missing = t.missing;
        row
    }

    fn with_usage(mut self, class: PriceClass, tokens: Option<&TokenCounts>) -> Self {
        if let Some(t) = tokens {
            self = self.with_counts(t);
        }
        self.price_class = class;
        self.missing = class.missing_counts(tokens);
        self
    }

    /// Every row one finished-request event books: the request itself, then
    /// one per sub-usage. Empty for every other event variant.
    pub fn rows_from_event(event: &ActivityEvent, now: SystemTime) -> Vec<Self> {
        let (
            Some(row),
            ActivityEvent::RequestFinished {
                model, sub_usage, ..
            },
        ) = (Self::from_event(event, now), event)
        else {
            return Vec::new();
        };
        row.with_sub_usage(model.as_deref(), sub_usage)
    }

    /// This request row followed by one row per sub-usage: same identity,
    /// tenant, group and status, the sub-usage's own model (`None` → the
    /// request's `request_model`) and tokens, and `sub_index` set so it is
    /// never counted as a request. Shared by the live fold and the legacy
    /// import, so both write the same identities.
    fn with_sub_usage(self, request_model: Option<&str>, sub_usage: &[SubUsage]) -> Vec<Self> {
        let mut rows = Vec::with_capacity(1 + sub_usage.len());
        for (index, sub) in sub_usage.iter().enumerate() {
            let mut row = Self::new(
                self.ts_ms,
                self.request_id,
                Some(&self.tenant),
                self.group.as_deref(),
                sub.model.as_deref().or(request_model),
                self.status,
            )
            .with_usage(sub.price_class, Some(&sub.tokens));
            row.sub_index = Some(u32::try_from(index).unwrap_or(u32::MAX));
            rows.push(row);
        }
        rows.insert(0, self);
        rows
    }

    fn has_zero_side(&self) -> bool {
        self.tokens_in == 0 || self.tokens_out == 0
    }

    /// `1` for the request row, `0` for a sub-usage row.
    fn requests(&self) -> u64 {
        u64::from(self.sub_index.is_none())
    }

    /// Build the request's own row from a finished-request event folded at
    /// `now` (no sub-usage rows — see [`Self::rows_from_event`]). `None` for
    /// every other event variant (only completions are metered).
    pub fn from_event(event: &ActivityEvent, now: SystemTime) -> Option<Self> {
        let ActivityEvent::RequestFinished {
            id,
            status,
            tokens,
            group,
            model,
            tenant,
            price_class,
            ..
        } = event
        else {
            return None;
        };
        let ts_ms = epoch_ms(now);
        let row = Self::new(
            ts_ms,
            *id,
            tenant.as_deref(),
            group.as_deref(),
            model.as_deref(),
            *status,
        );
        Some(row.with_usage(*price_class, tokens.as_ref()))
    }

    /// Stable identity: the same finished request produces the same key
    /// whether it arrives live or through the legacy import, which is what
    /// makes an overlapping import a no-op instead of a double count.
    pub fn event_key(&self) -> String {
        match self.sub_index {
            None => format!("{}:{}", self.ts_ms, self.request_id),
            Some(index) => format!("{}:{}#sub{index}", self.ts_ms, self.request_id),
        }
    }
}

fn epoch_ms(at: SystemTime) -> u64 {
    at.duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Legacy import
// ---------------------------------------------------------------------------

/// What one [`UsageDb::import_activity_jsonl`] pass did. `imported` and
/// `duplicates` count ROWS (a line with sub-usages yields more than one);
/// `skipped` counts unusable lines.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportOutcome {
    /// Rows newly inserted.
    pub imported: u64,
    /// Rows already present under the same identity (live/overlap safety).
    pub duplicates: u64,
    /// Lines skipped: unparseable, or an unknown schema version.
    pub skipped: u64,
    /// Bytes the persisted offset advanced by.
    pub bytes: u64,
}

/// The subset of a persisted `activity.jsonl` record this store meters. A
/// tolerant reader by design: unknown fields are ignored and absent optional
/// fields carry their pre-field meaning (`tenant: None` → `unknown`).
#[derive(Debug, Deserialize)]
struct LegacyLine {
    // Legacy operation hints are optional. Bad hints cannot invalidate
    // measured counters or serve as evidence for a free request.
    #[serde(default, deserialize_with = "crate::tui::activity::operation_hint")]
    method: String,
    #[serde(default, deserialize_with = "crate::tui::activity::operation_hint")]
    path: String,
    #[serde(default)]
    account: serde_json::Value,
    v: u8,
    ts_ms: u64,
    id: u64,
    status: u16,
    #[serde(default)]
    group: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    tenant: Option<String>,
    #[serde(default)]
    tokens: Option<TokenCounts>,
    #[serde(default)]
    explicit_zeros: bool,
    /// Sub-usages (#278); absent on every line written before them.
    #[serde(default)]
    sub_usage: Vec<SubUsage>,
    /// The request's price class (#278); absent (standard) on every line
    /// written before classes.
    #[serde(default)]
    price_class: crate::pricing::PriceClass,
}

// ---------------------------------------------------------------------------
// The database
// ---------------------------------------------------------------------------

/// The SQLite store itself: one connection, synchronous API. Wrap it in
/// [`KeyUsageStore`] for the daemon (async-safe writes); use it directly in
/// tests and one-shot tooling.
pub struct UsageDb {
    conn: Connection,
    path: String,
}

impl UsageDb {
    /// Open (creating if needed) the store at `path`. The parent directory is
    /// created 0700 and the file is chmod'ed 0600 — it holds per-tenant
    /// metering next to the credential-bearing config.
    pub fn open(path: &Path) -> Result<Self, UsageError> {
        if let Some(dir) = path.parent() {
            if !dir.as_os_str().is_empty() && !dir.exists() {
                std::fs::create_dir_all(dir).map_err(|e| UsageError::io(dir, e))?;
                set_mode(dir, 0o700);
            }
        }
        let display = path.display().to_string();
        let conn = Connection::open(path).map_err(|e| UsageError::sqlite(&display, e))?;
        set_mode(path, 0o600);
        Self::init(conn, display)
    }

    /// An ephemeral store — tests and any caller with no durable location.
    pub fn open_in_memory() -> Result<Self, UsageError> {
        let conn = Connection::open_in_memory().map_err(|e| UsageError::sqlite(":memory:", e))?;
        Self::init(conn, ":memory:".to_string())
    }

    fn init(mut conn: Connection, path: String) -> Result<Self, UsageError> {
        // Wait out a concurrent reader/writer instead of failing the batch:
        // the writer loop cannot retry, a BUSY batch would be lost.
        conn.busy_timeout(std::time::Duration::from_secs(5))
            .map_err(|e| UsageError::sqlite(&path, e))?;
        // WAL: readers (the day exporter, `llmux keys` views, a second
        // daemon during a rolling restart) never block this writer's
        // commits. Best effort — another process holding the file keeps the
        // current mode until the next open; FULL makes every commit durable.
        match conn.query_row("PRAGMA journal_mode=WAL", [], |r| r.get::<_, String>(0)) {
            Ok(mode) if mode.eq_ignore_ascii_case("wal") || mode == "memory" => {}
            Ok(mode) => tracing::debug!(%mode, path = %path, "keys usage db not in WAL mode"),
            Err(err) => {
                tracing::debug!(error = %err, path = %path, "keys usage db WAL switch deferred")
            }
        }
        conn.execute_batch(
            "PRAGMA synchronous=FULL;
             CREATE TABLE IF NOT EXISTS usage (
                 event_key      TEXT PRIMARY KEY,
                 ts_ms          INTEGER NOT NULL,
                 tenant         TEXT NOT NULL,
                 grp            TEXT,
                 model          TEXT,
                 status         INTEGER NOT NULL,
                 tokens_in      INTEGER NOT NULL DEFAULT 0,
                 tokens_out     INTEGER NOT NULL DEFAULT 0,
                 cache_read     INTEGER NOT NULL DEFAULT 0,
                 cache_creation INTEGER NOT NULL DEFAULT 0,
                 requests       INTEGER NOT NULL DEFAULT 1,
                 cache_creation_extended INTEGER NOT NULL DEFAULT 0,
                 web_search_requests     INTEGER NOT NULL DEFAULT 0,
                 price_class    TEXT NOT NULL DEFAULT ''
             );
             CREATE INDEX IF NOT EXISTS usage_ts_idx ON usage(ts_ms);
             CREATE INDEX IF NOT EXISTS usage_model_ts_idx ON usage(model, ts_ms);
             CREATE TABLE IF NOT EXISTS meta (k TEXT PRIMARY KEY, v TEXT NOT NULL);",
        )
        .map_err(|e| UsageError::sqlite(&path, e))?;
        migrate(&mut conn).map_err(|e| UsageError::sqlite(&path, e))?;
        Ok(Self { conn, path })
    }

    /// Where this store lives (`:memory:` for the ephemeral one).
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Record one finished request. `Ok(false)` = an identical identity was
    /// already stored (the import/live overlap case), inserted nothing.
    pub fn insert(&self, row: &UsageRow) -> Result<bool, UsageError> {
        let changed = self
            .conn
            .execute(INSERT_SQL, rusqlite::params_from_iter(insert_values(row)?))
            .map_err(|e| UsageError::sqlite(&self.path, e))?;
        Ok(changed > 0)
    }

    /// Record a batch in one transaction (the writer thread's drain).
    pub fn insert_many(&mut self, rows: &[UsageRow]) -> Result<u64, UsageError> {
        let tx = self
            .conn
            .transaction()
            .map_err(|e| UsageError::sqlite(&self.path, e))?;
        let mut inserted = 0;
        {
            let mut stmt = tx
                .prepare_cached(INSERT_SQL)
                .map_err(|e| UsageError::sqlite(&self.path, e))?;
            for row in rows {
                inserted +=
                    stmt.execute(rusqlite::params_from_iter(insert_values(row)?))
                        .map_err(|e| UsageError::sqlite(&self.path, e))? as u64;
            }
        }
        tx.commit().map_err(|e| UsageError::sqlite(&self.path, e))?;
        Ok(inserted)
    }

    /// Total stored rows (a receipt for migration/restart equality).
    pub fn row_count(&self) -> Result<u64, UsageError> {
        self.conn
            .query_row("SELECT COUNT(*) FROM usage", [], |r| r.get::<_, i64>(0))
            .map(|n| n as u64)
            .map_err(|e| UsageError::sqlite(&self.path, e))
    }

    /// Run one bounded, indexed aggregate query. The SQL returns at most one
    /// row per `(tenant, group, model, class, missing)` — never the
    /// underlying request rows, so cost is bounded by the ANSWER, not by how
    /// much history exists.
    pub fn query(&self, query: &UsageQuery) -> Result<UsageReport, UsageError> {
        let from_ms = query.window.from_ms(query.now_ms);
        let to_ms = query.now_ms;
        let mut sql = String::from(
            "SELECT tenant, grp, model, SUM(requests), \
             SUM(CASE WHEN status < 400 THEN requests ELSE 0 END), \
             SUM(CASE WHEN status >= 400 THEN requests ELSE 0 END), \
             SUM(tokens_in), SUM(tokens_out), SUM(cache_read), SUM(cache_creation), \
             MIN(ts_ms), MAX(ts_ms), SUM(cache_creation_extended), SUM(web_search_requests), \
             price_class, MAX(tokens_in = 0), MAX(tokens_out = 0) \
             FROM usage WHERE ts_ms >= ?1 AND ts_ms <= ?2",
        );
        let mut params: Vec<rusqlite::types::Value> = vec![
            rusqlite::types::Value::Integer(from_ms as i64),
            rusqlite::types::Value::Integer(to_ms as i64),
        ];
        if !query.models.is_empty() {
            sql.push_str(" AND model IN (");
            for (i, model) in query.models.iter().enumerate() {
                if i > 0 {
                    sql.push(',');
                }
                sql.push_str(&format!("?{}", params.len() + 1));
                params.push(rusqlite::types::Value::Text(model.clone()));
            }
            sql.push(')');
        }
        // One row per price class too (#278): a cell keeps the tokens of
        // each non-standard class apart, so it prices as its requests did.
        sql.push_str(" GROUP BY tenant, grp, model, price_class");

        let mut stmt = self
            .conn
            .prepare(&sql)
            .map_err(|e| UsageError::sqlite(&self.path, e))?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(params), |r| {
                Ok(GroupRow {
                    tenant: r.get(0)?,
                    group: r.get(1)?,
                    model: r.get(2)?,
                    requests: r.get::<_, i64>(3)? as u64,
                    ok: r.get::<_, i64>(4)? as u64,
                    errors: r.get::<_, i64>(5)? as u64,
                    tokens_in: r.get::<_, i64>(6)? as u64,
                    tokens_out: r.get::<_, i64>(7)? as u64,
                    cache_read: r.get::<_, i64>(8)? as u64,
                    cache_creation: r.get::<_, i64>(9)? as u64,
                    first_ms: r.get::<_, i64>(10)? as u64,
                    last_ms: r.get::<_, i64>(11)? as u64,
                    cache_creation_extended: r.get::<_, i64>(12)? as u64,
                    web_search_requests: r.get::<_, i64>(13)? as u64,
                    price: r
                        .get_ref(14)?
                        .as_str()
                        .ok()
                        .and_then(|s| StoredPrice::parse(s).ok()),
                    zero_sides: MissingCounts {
                        input: r.get(15)?,
                        output: r.get(16)?,
                    },
                })
            })
            .map_err(|e| UsageError::sqlite(&self.path, e))?;

        let mut tenants: BTreeMap<String, TenantUsage> = BTreeMap::new();
        let mut total = 0_u64;
        for row in rows {
            let row = row.map_err(|e| UsageError::sqlite(&self.path, e))?;
            // A damaged class cannot establish a free operation or confirm a
            // defaulted zero. Never log stored contents or price it as standard.
            let missing = match &row.price {
                None => {
                    tracing::warn!(
                        requests = row.requests,
                        "invalid stored price metadata; excluding group from cost"
                    );
                    row.zero_sides
                }
                Some(facts)
                    if !facts.explicit_zeros
                        && facts.missing.is_empty()
                        && facts.class.requires_counts() =>
                {
                    row.zero_sides
                }
                Some(facts) => facts.missing,
            };
            total += row.requests;
            let entry = tenants
                .entry(row.tenant.clone())
                .or_insert_with(|| TenantUsage {
                    tenant: row.tenant.clone(),
                    ..Default::default()
                });
            entry.missing = entry.missing.union(missing);
            entry.requests += row.requests;
            entry.ok += row.ok;
            entry.errors += row.errors;
            entry.tokens_in = entry.tokens_in.saturating_add(row.tokens_in);
            entry.tokens_out = entry.tokens_out.saturating_add(row.tokens_out);
            if entry.first_ms == 0 || row.first_ms < entry.first_ms {
                entry.first_ms = row.first_ms;
            }
            entry.last_ms = entry.last_ms.max(row.last_ms);
            // Only model-attributed requests get a breakdown cell; pre-routing
            // failures stay in the tenant totals (same rule as the in-memory
            // fold), so the two can legitimately disagree on token sums. The
            // price classes of one (group, model) fold into one cell.
            if let (Some(group), Some(model)) = (row.group, row.model) {
                let tokens = TokenCounts {
                    missing,
                    input: row.tokens_in,
                    output: row.tokens_out,
                    cache_read: Some(row.cache_read),
                    cache_creation: Some(row.cache_creation),
                    cache_creation_extended: Some(row.cache_creation_extended),
                    web_search_requests: Some(row.web_search_requests),
                };
                let index = match entry
                    .models
                    .iter()
                    .position(|m| m.group == group && m.model == model)
                {
                    Some(index) => index,
                    None => {
                        entry.models.push(ModelUsage {
                            group,
                            model,
                            ..Default::default()
                        });
                        entry.models.len() - 1
                    }
                };
                let cell = &mut entry.models[index];
                cell.requests += row.requests;
                cell.tokens_in = cell.tokens_in.saturating_add(row.tokens_in);
                cell.tokens_out = cell.tokens_out.saturating_add(row.tokens_out);
                cell.cache_read = cell.cache_read.saturating_add(row.cache_read);
                cell.cache_creation = cell.cache_creation.saturating_add(row.cache_creation);
                cell.cache_creation_extended = cell
                    .cache_creation_extended
                    .saturating_add(row.cache_creation_extended);
                cell.web_search_requests = cell
                    .web_search_requests
                    .saturating_add(row.web_search_requests);
                if let Some(facts) = row.price {
                    cell.coverage
                        .record_group(facts.class, Some(&tokens), row.requests);
                    cell.classes.add(facts.class, &tokens);
                } else {
                    cell.coverage.missing = cell.coverage.missing.union(missing);
                    cell.unclassified =
                        Some(cell.unclassified.unwrap_or_default().saturating_add(tokens));
                }
            } else {
                entry.unattributed_inference |= row.price.is_none_or(|p| !p.class.non_inference);
            }
        }

        let mut tenants: Vec<TenantUsage> = tenants.into_values().collect();
        for tenant in &mut tenants {
            tenant.models.sort_by(|a, b| {
                total_tokens(b)
                    .cmp(&total_tokens(a))
                    .then(a.model.cmp(&b.model))
            });
        }
        tenants.sort_by(|a, b| {
            b.requests
                .cmp(&a.requests)
                .then((b.tokens_in + b.tokens_out).cmp(&(a.tokens_in + a.tokens_out)))
                .then(a.tenant.cmp(&b.tenant))
        });

        Ok(UsageReport {
            window: query.window,
            models: query.models.clone(),
            // Offered models come from a WINDOW-only distinct query: derived
            // from the filtered aggregate, picking A would have hidden B and C,
            // so a filter could only ever be narrowed and never changed.
            available_models: self.observed_models(from_ms, to_ms)?,
            from_ms,
            to_ms,
            rows: total,
            tenants,
        })
    }

    /// Distinct served models observed in `[from_ms, to_ms]`, sorted. The
    /// picker's option list: window-scoped (so it reflects the period on
    /// screen) but NEVER model-filtered. Indexed by `usage_model_ts_idx`.
    fn observed_models(&self, from_ms: u64, to_ms: u64) -> Result<Vec<String>, UsageError> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT DISTINCT model FROM usage \
                 WHERE model IS NOT NULL AND ts_ms >= ?1 AND ts_ms <= ?2 \
                 ORDER BY model",
            )
            .map_err(|e| UsageError::sqlite(&self.path, e))?;
        let rows = stmt
            .query_map([from_ms as i64, to_ms as i64], |r| r.get::<_, String>(0))
            .map_err(|e| UsageError::sqlite(&self.path, e))?;
        rows.collect::<Result<Vec<String>, _>>()
            .map_err(|e| UsageError::sqlite(&self.path, e))
    }

    // -- legacy import ------------------------------------------------------

    /// Identity of the source file the stored offset belongs to (empty when
    /// never imported).
    fn import_witness(&self, path: &Path) -> Result<String, UsageError> {
        Ok(self.get_meta(&witness_key(path))?.unwrap_or_default())
    }

    /// Start this source over: offset 0 + the new witness, atomically.
    fn reset_import(&mut self, path: &Path, witness: &str) -> Result<(), UsageError> {
        let tx = self
            .conn
            .transaction()
            .map_err(|e| UsageError::sqlite(&self.path, e))?;
        for (k, v) in [
            (offset_key(path), "0".to_string()),
            (witness_key(path), witness.to_string()),
        ] {
            tx.execute(
                "INSERT INTO meta (k, v) VALUES (?1, ?2) \
                 ON CONFLICT(k) DO UPDATE SET v = excluded.v",
                rusqlite::params![k, v],
            )
            .map_err(|e| UsageError::sqlite(&self.path, e))?;
        }
        tx.commit().map_err(|e| UsageError::sqlite(&self.path, e))
    }

    /// Byte offset of `path` already imported (0 when never).
    pub fn import_offset(&self, path: &Path) -> Result<u64, UsageError> {
        Ok(self
            .get_meta(&offset_key(path))?
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0))
    }

    /// Import finished requests from a legacy `activity.jsonl` prefix, from
    /// the persisted offset up to `up_to` bytes (the cut the daemon recorded
    /// BEFORE it started appending live).
    ///
    /// Idempotent twice over: the offset is committed in the same transaction
    /// as the rows it covers (so a re-run imports nothing), and every row
    /// carries the same identity it would have been written live under (so an
    /// overlapping range cannot double-count). Only COMPLETE lines advance the
    /// offset — a half-written trailing record is left for the next pass. A
    /// source that shrank (rotation) restarts from zero.
    ///
    /// Blocking file IO — call it from `spawn_blocking`.
    pub fn import_activity_jsonl(
        &mut self,
        path: &Path,
        up_to: u64,
    ) -> Result<ImportOutcome, UsageError> {
        let mut outcome = ImportOutcome::default();
        // One chunk per pass, exactly like the daemon's chunked driver — the
        // idempotence lives in `import_range`/`commit_import`, which both
        // callers share, so there is only ONE definition of "already imported".
        while let Some((offset, end)) = self.import_range(path, up_to)? {
            let chunk = read_chunk(path, offset, end, IMPORT_CHUNK)?;
            if chunk.bytes == 0 {
                break; // torn trailing record: leave it for the next pass
            }
            let inserted = self.commit_import(path, &chunk.rows, offset + chunk.bytes)?;
            outcome.imported += inserted;
            outcome.duplicates += chunk.rows.len() as u64 - inserted;
            outcome.skipped += chunk.skipped;
            outcome.bytes += chunk.bytes;
        }
        Ok(outcome)
    }

    /// Resolve what is left to import: `Some((offset, end))`, or `None` when
    /// the source is absent or already consumed. Cheap (one stat + two meta
    /// reads), so the daemon can call it once per chunk and keep the store
    /// lock held only for this and the commit — never across the parse.
    ///
    /// Re-checks rotation every call: a source replaced MID-import is caught
    /// on the next chunk instead of writing the new file's bytes at the old
    /// file's offset.
    pub(crate) fn import_range(
        &mut self,
        path: &Path,
        up_to: u64,
    ) -> Result<Option<(u64, u64)>, UsageError> {
        let meta = match std::fs::metadata(path) {
            Ok(meta) => meta,
            // ONLY "not there yet" is benign (first boot). A permission or
            // path error must surface — an unreadable history must never be
            // indistinguishable from an empty one.
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(UsageError::io(path, err)),
        };
        let len = meta.len();
        let mut offset = self.import_offset(path)?;
        // Three rotation signals, because none alone is enough: a shrunken
        // file (copytruncate) is caught by the offset, a REPLACED file of
        // equal/greater length only by its file id, and an IN-PLACE refill to
        // the same length only by its head bytes.
        let witness = source_witness(path, &meta)?;
        if offset > len || self.import_witness(path)? != witness {
            // Reset the offset AND record the new witness in ONE transaction.
            // Written separately, a crash in between would leave "new source,
            // old offset" — and the head of that file would be skipped forever.
            self.reset_import(path, &witness)?;
            offset = 0;
        }
        let end = up_to.min(len);
        if end <= offset {
            return Ok(None);
        }
        Ok(Some((offset, end)))
    }

    /// Commit one import chunk: its rows AND the new offset in ONE
    /// transaction, so a crash can neither lose nor replay them.
    pub(crate) fn commit_import(
        &mut self,
        source: &Path,
        rows: &[UsageRow],
        new_offset: u64,
    ) -> Result<u64, UsageError> {
        let tx = self
            .conn
            .transaction()
            .map_err(|e| UsageError::sqlite(&self.path, e))?;
        let mut inserted = 0_u64;
        {
            let mut stmt = tx
                .prepare_cached(INSERT_SQL)
                .map_err(|e| UsageError::sqlite(&self.path, e))?;
            let mut repair = tx
                .prepare_cached(REPAIR_SQL)
                .map_err(|e| UsageError::sqlite(&self.path, e))?;
            let mut changed = BTreeSet::new();
            for row in rows {
                let values = insert_values(row)?;
                if stmt
                    .execute(rusqlite::params_from_iter(&values))
                    .map_err(|e| UsageError::sqlite(&self.path, e))?
                    != 0
                {
                    inserted += 1;
                    continue;
                }
                if row.price_class.unbilled || (row.missing.is_empty() && !row.has_zero_side()) {
                    continue;
                }
                // Require the exact class the previous writer would have
                // emitted. No newer markers or unknown class fields can match.
                let prior =
                    rusqlite::types::Value::Text(StoredPrice::legacy_text(row.price_class)?);
                if repair
                    .execute(rusqlite::params_from_iter(values.iter().chain([&prior])))
                    .map_err(|e| UsageError::sqlite(&self.path, e))?
                    != 0
                {
                    changed.insert(crate::proxy::raw_store::day_of(row.ts_ms));
                }
            }
            for day in changed {
                tx.execute(
                    "INSERT INTO meta (k, v) VALUES (?1, '1') \
                    ON CONFLICT(k) DO UPDATE SET v = v + 1",
                    [coverage_revision(&day)],
                )
                .map_err(|e| UsageError::sqlite(&self.path, e))?;
            }
        }
        tx.execute(
            "INSERT INTO meta (k, v) VALUES (?1, ?2) \
             ON CONFLICT(k) DO UPDATE SET v = excluded.v",
            rusqlite::params![offset_key(source), new_offset.to_string()],
        )
        .map_err(|e| UsageError::sqlite(&self.path, e))?;
        tx.commit().map_err(|e| UsageError::sqlite(&self.path, e))?;
        Ok(inserted)
    }

    fn get_meta(&self, key: &str) -> Result<Option<String>, UsageError> {
        self.conn
            .query_row("SELECT v FROM meta WHERE k = ?1", [key], |r| {
                r.get::<_, String>(0)
            })
            .map(Some)
            .or_else(|e| match e {
                rusqlite::Error::QueryReturnedNoRows => Ok(None),
                other => Err(UsageError::sqlite(&self.path, other)),
            })
    }
}

const INSERT_SQL: &str = "INSERT OR IGNORE INTO usage \
     (event_key, ts_ms, tenant, grp, model, status, tokens_in, tokens_out, cache_read, cache_creation, requests, \
      cache_creation_extended, web_search_requests, price_class) \
     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)";

// Same bindings as INSERT_SQL, plus the exact pre-coverage class. A reused
// event key is not proof of identity. Change metadata only, never counters.
const REPAIR_SQL: &str = "UPDATE usage SET price_class = ?14 \
    WHERE event_key = ?1 AND ts_ms = ?2 AND tenant = ?3 AND grp IS ?4 AND model IS ?5 \
    AND status = ?6 AND tokens_in = ?7 AND tokens_out = ?8 AND cache_read = ?9 \
    AND cache_creation = ?10 AND requests = ?11 AND cache_creation_extended = ?12 \
    AND web_search_requests = ?13 AND price_class = ?15";

pub(crate) fn coverage_revision(day: &str) -> String {
    format!("usage_coverage:{day}")
}

/// Keep v4's flat class JSON readable by older daemons. Coverage groups
/// reunite before pricing: gaps and confirmed zeros are not new rate tiers.
#[derive(Default, Serialize, Deserialize)]
struct StoredPrice {
    #[serde(flatten)]
    class: PriceClass,
    #[serde(default, skip_serializing_if = "MissingCounts::is_empty")]
    missing: MissingCounts,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    explicit_zeros: bool,
}

impl StoredPrice {
    // Match the exact v4 encoding, including its empty standard class. A
    // non-inference flag is recovered from the path, not part of that encoding.
    fn legacy_text(mut class: PriceClass) -> Result<String, serde_json::Error> {
        class.non_inference = false;
        Self {
            class,
            ..Default::default()
        }
        .text()
    }

    fn text(&self) -> Result<String, serde_json::Error> {
        if self.class.is_standard() && self.missing.is_empty() && !self.explicit_zeros {
            return Ok(String::new());
        }
        serde_json::to_string(self)
    }

    fn parse(text: &str) -> Result<Self, serde_json::Error> {
        if text.is_empty() {
            return Ok(Self::default());
        }
        serde_json::from_str(text)
    }
}

/// Columns added after v1, in order, with their `ADD COLUMN` definition. Each
/// default is what every row written before the column means: one request,
/// no extended-TTL writes, no web searches, the standard price class.
const ADDED_COLUMNS: [(&str, &str); 4] = [
    ("requests", "INTEGER NOT NULL DEFAULT 1"),
    ("cache_creation_extended", "INTEGER NOT NULL DEFAULT 0"),
    ("web_search_requests", "INTEGER NOT NULL DEFAULT 0"),
    ("price_class", "TEXT NOT NULL DEFAULT ''"),
];

/// Bring a store to [`SCHEMA_VERSION`]: v1 → v2 adds `requests`, v2 → v3
/// `cache_creation_extended` and `web_search_requests`, v3 → v4
/// `price_class` ([`ADDED_COLUMNS`]), each only if absent. Runs inside an IMMEDIATE transaction that re-checks
/// every column, so two daemons opening the same file during a rolling
/// restart cannot both alter it. Additive only: an older daemon can still
/// read and write a newer store — its inserts name only the columns it knows,
/// so its rows take the defaults (a v1 daemon counts sub-usage rows as
/// requests; a v2 daemon books no extended writes or searches and prices
/// every write at the short-TTL rate; a v3 daemon stores every row as the
/// standard class and, ignoring the column, prices every cell flat), and it
/// re-stamps its own version, which the next newer open stamps back.
fn migrate(conn: &mut Connection) -> Result<(), rusqlite::Error> {
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    for (column, definition) in ADDED_COLUMNS {
        let present: i64 = tx.query_row(
            "SELECT count(*) FROM pragma_table_info('usage') WHERE name = ?1",
            [column],
            |r| r.get(0),
        )?;
        if present == 0 {
            tx.execute_batch(&format!(
                "ALTER TABLE usage ADD COLUMN {column} {definition}"
            ))?;
        }
    }
    tx.execute(
        "INSERT INTO meta (k, v) VALUES ('schema_version', ?1) \
         ON CONFLICT(k) DO UPDATE SET v = excluded.v",
        [SCHEMA_VERSION.to_string()],
    )?;
    tx.commit()
}

/// Owned bind values for [`INSERT_SQL`] (owned, so the array outlives the
/// statement call without borrowing a temporary).
fn insert_values(row: &UsageRow) -> Result<[rusqlite::types::Value; 14], UsageError> {
    use rusqlite::types::Value;
    let text = |v: &Option<String>| match v {
        Some(v) => Value::Text(v.clone()),
        None => Value::Null,
    };
    let facts = StoredPrice {
        class: row.price_class,
        missing: row.missing,
        explicit_zeros: row.has_zero_side()
            && row.missing.is_empty()
            && row.price_class.requires_counts(),
    };
    Ok([
        Value::Text(row.event_key()),
        Value::Integer(row.ts_ms as i64),
        Value::Text(row.tenant.clone()),
        text(&row.group),
        text(&row.model),
        Value::Integer(row.status as i64),
        Value::Integer(row.tokens_in as i64),
        Value::Integer(row.tokens_out as i64),
        Value::Integer(row.cache_read as i64),
        Value::Integer(row.cache_creation as i64),
        Value::Integer(row.requests() as i64),
        Value::Integer(row.cache_creation_extended as i64),
        Value::Integer(row.web_search_requests as i64),
        Value::Text(facts.text()?),
    ])
}

struct GroupRow {
    tenant: String,
    group: Option<String>,
    model: Option<String>,
    requests: u64,
    ok: u64,
    errors: u64,
    tokens_in: u64,
    tokens_out: u64,
    cache_read: u64,
    cache_creation: u64,
    first_ms: u64,
    last_ms: u64,
    cache_creation_extended: u64,
    web_search_requests: u64,
    price: Option<StoredPrice>,
    zero_sides: MissingCounts,
}

fn total_tokens(m: &ModelUsage) -> u64 {
    m.tokens_in
        .saturating_add(m.tokens_out)
        .saturating_add(m.cache_read)
        .saturating_add(m.cache_creation)
}

/// One parsed slice of a legacy log: the rows it yielded, how many lines were
/// unusable, and how many BYTES of complete lines it consumed (what the
/// persisted offset advances by).
pub(crate) struct ImportChunk {
    pub rows: Vec<UsageRow>,
    pub skipped: u64,
    pub bytes: u64,
}

/// Read and parse at most `max_rows` complete lines of `path` starting at
/// `offset`, never past `end`. Streaming (one line at a time, bounded buffer)
/// — a half-gigabyte activity log is never copied into memory — and holds NO
/// lock, which is what lets an import interleave with live writes and queries.
pub(crate) fn read_chunk(
    path: &Path,
    offset: u64,
    end: u64,
    max_rows: usize,
) -> Result<ImportChunk, UsageError> {
    let mut chunk = ImportChunk {
        rows: Vec::new(),
        skipped: 0,
        bytes: 0,
    };
    if end <= offset {
        return Ok(chunk);
    }
    let file = std::fs::File::open(path).map_err(|e| UsageError::io(path, e))?;
    let mut reader = BufReader::new(file);
    reader
        .seek(SeekFrom::Start(offset))
        .map_err(|e| UsageError::io(path, e))?;
    let mut reader = reader.take(end - offset);
    let mut line = Vec::new();
    while chunk.rows.len() + (chunk.skipped as usize) < max_rows {
        line.clear();
        let read = reader
            .read_until(b'\n', &mut line)
            .map_err(|e| UsageError::io(path, e))?;
        if read == 0 || !line.ends_with(b"\n") {
            break; // end of range, or a torn trailing record
        }
        chunk.bytes += read as u64;
        // Bytes, not text: one damaged character costs its own line only.
        match std::str::from_utf8(&line).ok().and_then(parse_legacy_line) {
            Some(rows) => chunk.rows.extend(rows),
            None => chunk.skipped += 1,
        }
    }
    Ok(chunk)
}

// The first coverage pass only recovered wholly zero rows. Recheck the
// retained prefix once for one-sided gaps, without moving older writers' cursors.
const COVERAGE_PREFIX: &str = "coverage_v2";

fn offset_key(path: &Path) -> String {
    format!("{COVERAGE_PREFIX}:offset:{}", path.display())
}

fn witness_key(path: &Path) -> String {
    format!("{COVERAGE_PREFIX}:source:{}", path.display())
}

/// A short file can change its witness until this prefix fills. Re-reading
/// that prefix is harmless: inserts and coverage repairs are idempotent.
const WITNESS_HEAD_BYTES: usize = 4096;

/// Identity of the imported file: its file id (changes when the log is
/// REPLACED, even by a same-size file) plus a digest of its head (changes when
/// the log is truncated and refilled IN PLACE, which keeps the same file id).
/// Either difference means the stored byte offset points into a file that no
/// longer exists, so the import restarts — row identity keeps the counts exact.
fn source_witness(path: &Path, meta: &std::fs::Metadata) -> Result<String, UsageError> {
    #[cfg(unix)]
    let id = {
        use std::os::unix::fs::MetadataExt as _;
        format!("{}:{}", meta.dev(), meta.ino())
    };
    #[cfg(not(unix))]
    let id = String::from("-");
    let mut head = vec![0_u8; WITNESS_HEAD_BYTES];
    let mut file = std::fs::File::open(path).map_err(|e| UsageError::io(path, e))?;
    let read = read_head(&mut file, &mut head).map_err(|e| UsageError::io(path, e))?;
    use sha2::{Digest as _, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(&head[..read]);
    let mut digest = String::with_capacity(64);
    for b in hasher.finalize() {
        use std::fmt::Write as _;
        let _ = write!(digest, "{b:02x}");
    }
    Ok(format!("{id}:{digest}"))
}

/// Fill `buf` from `file` until it is full or the file ends (a short `read` is
/// not an EOF). Returns how many bytes landed.
fn read_head(file: &mut std::fs::File, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match file.read(&mut buf[filled..])? {
            0 => break,
            n => filled += n,
        }
    }
    Ok(filled)
}

/// The rows one persisted line books: the request, then its sub-usages.
fn parse_legacy_line(line: &str) -> Option<Vec<UsageRow>> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut parsed: LegacyLine = serde_json::from_str(trimmed).ok()?;
    if parsed.v != LEGACY_PERSIST_VERSION {
        return None;
    }
    let row = UsageRow::new(
        parsed.ts_ms,
        parsed.id,
        parsed.tenant.as_deref(),
        parsed.group.as_deref(),
        parsed.model.as_deref(),
        parsed.status,
    );
    let class = if parsed.account.is_null() || parsed.account.is_string() {
        parsed.price_class.for_operation(
            &parsed.method,
            &parsed.path,
            parsed.tokens.as_ref(),
            (parsed.status, parsed.account.as_str()),
            parsed.group.as_deref(),
            &parsed.sub_usage,
        )
    } else {
        parsed.price_class
    };
    if !parsed.explicit_zeros {
        class.restore_legacy_zeros(&mut parsed.tokens, &mut parsed.sub_usage);
    }
    let row = row.with_usage(class, parsed.tokens.as_ref());
    Some(row.with_sub_usage(parsed.model.as_deref(), &parsed.sub_usage))
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt as _;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: u32) {}

// ---------------------------------------------------------------------------
// Async-safe store
// ---------------------------------------------------------------------------

/// Live health of the store — the receipt that makes a failure visible
/// instead of letting a broken write render as a valid zero.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageHealth {
    /// Rows durably written since start.
    pub written: u64,
    /// Rows dropped because the write queue was full (never backpressure).
    pub dropped: u64,
    /// Failed write batches.
    pub errors: u64,
    /// A legacy-history import is RUNNING: the aggregates answered right now
    /// are partial and must be labelled as such, never read as final totals.
    #[serde(default)]
    pub importing: bool,
    /// Percent of the legacy source consumed by that import (100 at rest).
    #[serde(default)]
    pub import_pct: u8,
    /// Most recent write error, if any.
    #[serde(default)]
    pub last_error: Option<String>,
    /// Where the store lives.
    #[serde(default)]
    pub path: Option<String>,
}

struct Counters {
    written: AtomicU64,
    dropped: AtomicU64,
    errors: AtomicU64,
    queued: AtomicU64,
    /// A legacy import is in progress (see [`UsageHealth::importing`]).
    importing: std::sync::atomic::AtomicBool,
    /// Percent of that import's source consumed; 100 at rest.
    import_pct: std::sync::atomic::AtomicU8,
    last_error: Mutex<Option<String>>,
}

impl Default for Counters {
    fn default() -> Self {
        Self {
            written: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            errors: AtomicU64::new(0),
            queued: AtomicU64::new(0),
            importing: std::sync::atomic::AtomicBool::new(false),
            // Nothing to import until one starts: a fresh store is 100% caught
            // up, not 0% loaded.
            import_pct: std::sync::atomic::AtomicU8::new(100),
            last_error: Mutex::new(None),
        }
    }
}

/// The daemon-facing store: a [`UsageDb`] plus one dedicated writer thread.
///
/// [`Self::record`] is a queue push — no disk IO, no blocking, safe to call
/// from the event fold while it holds the hub lock. [`Self::query`] and
/// [`Self::import_activity_jsonl`] block and belong on `spawn_blocking`.
pub struct KeyUsageStore {
    db: Arc<Mutex<UsageDb>>,
    tx: Mutex<Option<std::sync::mpsc::Sender<UsageRow>>>,
    writer: Mutex<Option<std::thread::JoinHandle<()>>>,
    counters: Arc<Counters>,
    path: Option<String>,
}

impl KeyUsageStore {
    /// Open the durable store at `path` and start its writer thread.
    pub fn open(path: &Path) -> Result<Arc<Self>, UsageError> {
        let db = UsageDb::open(path)?;
        Self::start(db, Some(path.display().to_string()))
    }

    /// An ephemeral store (tests, or a daemon with no durable location).
    pub fn in_memory() -> Result<Arc<Self>, UsageError> {
        let db = UsageDb::open_in_memory()?;
        Self::start(db, None)
    }

    fn start(db: UsageDb, path: Option<String>) -> Result<Arc<Self>, UsageError> {
        let db = Arc::new(Mutex::new(db));
        let (tx, rx) = std::sync::mpsc::channel::<UsageRow>();
        let counters = Arc::new(Counters::default());
        // A store with no writer would swallow every row in silence, so a
        // failed spawn makes the store UNAVAILABLE (the caller degrades
        // loudly) instead of quietly metering nothing.
        let writer = std::thread::Builder::new()
            .name("llmux-usage-writer".into())
            .spawn({
                let db = db.clone();
                let counters = counters.clone();
                move || writer_loop(db, rx, counters)
            })
            .map_err(|source| UsageError::Io {
                path: path.clone().unwrap_or_else(|| ":memory:".into()),
                source,
            })?;
        Ok(Arc::new(Self {
            db,
            tx: Mutex::new(Some(tx)),
            writer: Mutex::new(Some(writer)),
            counters,
            path,
        }))
    }

    /// Queue one row for durable storage. Never blocks, never touches the
    /// disk; a full queue drops the row and counts it.
    pub fn record(&self, row: UsageRow) {
        if self.counters.queued.load(Ordering::Relaxed) >= WRITE_QUEUE_MAX {
            self.counters.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let guard = lock(&self.tx);
        if let Some(tx) = guard.as_ref() {
            self.counters.queued.fetch_add(1, Ordering::Relaxed);
            if tx.send(row).is_err() {
                self.counters.queued.fetch_sub(1, Ordering::Relaxed);
                self.counters.dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Run one bounded aggregate query (blocking — `spawn_blocking`).
    pub fn query(&self, query: &UsageQuery) -> Result<UsageReport, UsageError> {
        lock(&self.db).query(query)
    }

    /// Import a legacy activity-log prefix (blocking — `spawn_blocking`).
    ///
    /// Chunked so a HALF-GIGABYTE `activity.jsonl` cannot freeze the daemon:
    /// the store lock is taken only to resolve the next range and to commit a
    /// chunk, never across the read+parse, so live writes and admin queries
    /// interleave with the migration. Aggregates served while this runs are
    /// partial BY CONSTRUCTION and say so ([`UsageHealth::importing`]).
    pub fn import_activity_jsonl(
        &self,
        path: &Path,
        up_to: u64,
    ) -> Result<ImportOutcome, UsageError> {
        self.counters.importing.store(true, Ordering::Relaxed);
        let outcome = self.import_chunked(path, up_to);
        self.counters.import_pct.store(100, Ordering::Relaxed);
        self.counters.importing.store(false, Ordering::Relaxed);
        // A failed migration leaves PARTIAL history behind. Recording it in
        // the health block is what keeps that partial answer from reading as a
        // complete one on every later query — a log line nobody reads cannot.
        if let Err(err) = &outcome {
            self.counters.errors.fetch_add(1, Ordering::Relaxed);
            *lock(&self.counters.last_error) = Some(err.to_string());
        }
        outcome
    }

    fn import_chunked(&self, path: &Path, up_to: u64) -> Result<ImportOutcome, UsageError> {
        let mut outcome = ImportOutcome::default();
        loop {
            // Short lock: stat + offset/witness only.
            let range = lock(&self.db).import_range(path, up_to)?;
            let Some((offset, end)) = range else {
                break;
            };
            // NO lock held here — this is the expensive part.
            let chunk = read_chunk(path, offset, end, IMPORT_CHUNK)?;
            if chunk.bytes == 0 {
                break; // torn trailing record: leave it for the next pass
            }
            let inserted = lock(&self.db).commit_import(path, &chunk.rows, offset + chunk.bytes)?;
            outcome.imported += inserted;
            outcome.duplicates += chunk.rows.len() as u64 - inserted;
            outcome.skipped += chunk.skipped;
            outcome.bytes += chunk.bytes;
            let done = offset + chunk.bytes;
            let pct = if end > 0 {
                ((done.min(end) as u128 * 100) / end.max(1) as u128) as u8
            } else {
                100
            };
            self.counters.import_pct.store(pct, Ordering::Relaxed);
        }
        Ok(outcome)
    }

    /// Stored row count (blocking).
    pub fn row_count(&self) -> Result<u64, UsageError> {
        lock(&self.db).row_count()
    }

    /// Point-in-time health snapshot.
    pub fn health(&self) -> UsageHealth {
        UsageHealth {
            written: self.counters.written.load(Ordering::Relaxed),
            dropped: self.counters.dropped.load(Ordering::Relaxed),
            errors: self.counters.errors.load(Ordering::Relaxed),
            importing: self.counters.importing.load(Ordering::Relaxed),
            import_pct: self.counters.import_pct.load(Ordering::Relaxed),
            last_error: lock(&self.counters.last_error).clone(),
            path: self.path.clone(),
        }
    }
}

impl Drop for KeyUsageStore {
    fn drop(&mut self) {
        // Close the queue, then let the writer finish what it holds: a daemon
        // shutting down must not lose the last seconds of metering.
        lock(&self.tx).take();
        if let Some(handle) = lock(&self.writer).take() {
            let _ = handle.join();
        }
    }
}

/// Drain the queue into batched transactions until every sender is gone.
fn writer_loop(
    db: Arc<Mutex<UsageDb>>,
    rx: std::sync::mpsc::Receiver<UsageRow>,
    counters: Arc<Counters>,
) {
    while let Ok(first) = rx.recv() {
        // Coalesce whatever else is already queued into one transaction.
        let mut batch = vec![first];
        while let Ok(row) = rx.try_recv() {
            batch.push(row);
            if batch.len() >= IMPORT_CHUNK {
                break;
            }
        }
        let result = lock(&db).insert_many(&batch);
        counters
            .queued
            .fetch_sub(batch.len() as u64, Ordering::Relaxed);
        match result {
            Ok(inserted) => {
                counters.written.fetch_add(inserted, Ordering::Relaxed);
            }
            Err(err) => {
                counters.errors.fetch_add(1, Ordering::Relaxed);
                *lock(&counters.last_error) = Some(err.to_string());
                tracing::warn!(error = %err, "keys usage write failed");
            }
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

// ---------------------------------------------------------------------------
// Wire document
// ---------------------------------------------------------------------------

/// The served/rendered answer to one keys-usage query: the filtered tenant
/// rows (named + priced server-side, exactly like the dashboard document does
/// it, because an attach client has neither the key registry nor the pricing
/// overrides) plus the filter metadata that keeps a filtered view from ever
/// being relabelled as lifetime data.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct KeysUsageDoc {
    /// Applied window label (`all`/`1h`/…).
    pub window: String,
    /// Applied model filter (empty = all models).
    pub models: Vec<String>,
    /// Models observed in the window — what the picker offers.
    pub available_models: Vec<String>,
    /// The exact closed interval the rows come from (`from_ms = 0` for `all`).
    pub from_ms: u64,
    pub to_ms: u64,
    /// Matched request count.
    pub rows: u64,
    /// When the answer was computed (epoch ms).
    pub generated_ms: u64,
    pub tenants: Vec<TenantUsageDoc>,
    /// Store health at answer time (write errors are visible, not hidden).
    #[serde(default)]
    pub health: UsageHealth,
}

/// Join a store report with the key registry (display names/emails) and the
/// pricing overrides. The ONE place tenant rows are named and priced, shared
/// by the HTTP endpoint and the in-process TUI so both render identical rows.
pub fn usage_doc(
    report: UsageReport,
    keys: &[KeyRowDoc],
    overrides: &HashMap<String, crate::pricing::ModelPrice>,
    health: UsageHealth,
    generated_ms: u64,
) -> KeysUsageDoc {
    let tenants = report
        .tenants
        .into_iter()
        .map(|t| {
            let key = keys.iter().find(|k| k.id == t.tenant);
            let models: Vec<TenantModelDoc> = t
                .models
                .into_iter()
                .map(|m| {
                    let tokens = m.token_counts();
                    TenantModelDoc::from_usage(
                        (m.group, m.model),
                        m.requests,
                        tokens,
                        m.unclassified,
                        m.coverage,
                        &m.classes,
                        overrides,
                    )
                })
                .collect();
            TenantUsageDoc {
                tenant: t.tenant.clone(),
                name: key.map(|k| k.name.clone()).unwrap_or(t.tenant),
                email: key.and_then(|k| k.email.clone()),
                requests: t.requests,
                ok: t.ok,
                errors: t.errors,
                tokens_in: t.tokens_in,
                tokens_out: t.tokens_out,
                cost_usd: models.iter().map(|m| m.cost_usd).sum(),
                missing: t.missing,
                priced: !t.unattributed_inference && models.iter().all(|m| m.priced),
                group_rate: models.iter().any(|m| m.group_rate),
                first_ms: t.first_ms,
                last_ms: t.last_ms,
                models,
            }
        })
        .collect();
    KeysUsageDoc {
        window: report.window.as_str().to_string(),
        models: report.models,
        available_models: report.available_models,
        from_ms: report.from_ms,
        to_ms: report.to_ms,
        rows: report.rows,
        generated_ms,
        tenants,
        health,
    }
}

// ---------------------------------------------------------------------------
// Location
// ---------------------------------------------------------------------------

/// Resolve the durable store's location from the daemon's config path.
///
/// - The DEFAULT config location gets the per-CHANNEL directory beside it:
///   `~/.config/llmux/usage.sqlite3`, or `~/.config/llmux-preview/…` for a
///   preview build — the two channels never share one history.
/// - Any OTHER config path (an explicit `$LLMUX_CONFIG`, a test tempdir) gets
///   an isolated sibling directory named after the config file, so an
///   alternate config can never read or write the user's real store.
/// - No config path (persistence disabled) → no durable store.
pub fn db_path_for(
    config_path: Option<&Path>,
    default_config_path: Option<&Path>,
    channel: &str,
) -> Option<PathBuf> {
    let config_path = config_path?;
    let parent = config_path.parent().unwrap_or(Path::new("."));
    let dir = if Some(config_path) == default_config_path {
        parent.join(channel_dir(channel))
    } else {
        parent.join(config_path.file_stem()?)
    };
    Some(dir.join("usage.sqlite3"))
}

/// [`db_path_for`] against the running binary's channel and the platform's
/// default config location.
pub fn db_path_for_config(config_path: Option<&Path>) -> Option<PathBuf> {
    // The DEFAULT location, not the env-resolved one: `$LLMUX_CONFIG` must
    // compare UNEQUAL here so an override lands in its own sibling directory.
    let default = crate::config::xdg_config_dir().map(|dir| dir.join("llmux.json"));
    db_path_for(
        config_path,
        default.as_deref(),
        crate::build_info::BUILD_CHANNEL,
    )
}

fn channel_dir(channel: &str) -> &'static str {
    match channel {
        "preview" => "llmux-preview",
        _ => "llmux",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!(
                "llmux-key-usage-{}-{}",
                std::process::id(),
                ulid::Ulid::new()
            ));
            std::fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn line(ts_ms: u64, id: u64, tenant: &str) -> String {
        serde_json::json!({
            "v": 1, "ts_ms": ts_ms, "id": id, "method": "POST", "path": "/v1/messages",
            "account": "a", "status": 200, "duration_ms": 1,
            "tokens": { "input": 1, "output": 1 },
            "group": "claude", "model": "m1", "tenant": tenant
        })
        .to_string()
            + "\n"
    }

    fn append(path: &Path, text: &str) {
        use std::io::Write as _;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .expect("open");
        f.write_all(text.as_bytes()).expect("append");
    }

    fn len(path: &Path) -> u64 {
        std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
    }

    /// A finished `claude-opus-5-5` request that also ran an advisor on
    /// `claude-fable-5-1` and a compaction (no model → the request's own).
    fn event_with_sub_usage(id: u64) -> ActivityEvent {
        ActivityEvent::RequestFinished {
            id,
            method: "POST".into(),
            path: "/v1/messages".into(),
            endpoint: crate::tui::Endpoint::Anthropic,
            account: Some("a".into()),
            pool: None,
            status: 200,
            duration: std::time::Duration::from_millis(5),
            tokens: Some(TokenCounts {
                missing: Default::default(),
                input: 100,
                output: 50,
                cache_read: Some(10),
                cache_creation: Some(5),
                cache_creation_extended: None,
                web_search_requests: None,
            }),
            group: Some("claude".into()),
            model: Some("claude-opus-5-5".into()),
            context_model: None,
            codex_context_window: None,
            codex_session_id: None,
            effort: None,
            fast: Some(false),
            ttfb_ms: None,
            ttft_ms: None,
            gen_ms: None,
            aborted: false,
            user_id: None,
            kind: None,
            excerpt: None,
            tenant: Some("k-sub".into()),
            sub_usage: vec![
                crate::tui::SubUsage {
                    model: Some("claude-fable-5-1".into()),
                    tokens: TokenCounts {
                        missing: Default::default(),
                        input: 823,
                        output: 1612,
                        cache_read: Some(0),
                        cache_creation: Some(0),
                        cache_creation_extended: None,
                        web_search_requests: None,
                    },
                    price_class: crate::pricing::PriceClass::STANDARD,
                },
                crate::tui::SubUsage {
                    model: None,
                    tokens: TokenCounts {
                        missing: Default::default(),
                        input: 1000,
                        output: 100,
                        cache_read: None,
                        cache_creation: None,
                        cache_creation_extended: None,
                        web_search_requests: None,
                    },
                    price_class: crate::pricing::PriceClass::STANDARD,
                },
            ],
            price_class: crate::pricing::PriceClass::STANDARD,
        }
    }

    fn cell<'a>(report: &'a UsageReport, model: &str) -> &'a ModelUsage {
        report.tenants[0]
            .models
            .iter()
            .find(|m| m.model == model)
            .unwrap_or_else(|| panic!("no {model} cell in {report:?}"))
    }

    /// #278: every sub-usage is its own row under its own model, booked as
    /// tokens and never as a request; live writes and the legacy import of
    /// the same `activity.jsonl` line produce the same rows exactly once.
    #[test]
    fn sub_usage_rows_book_tokens_under_their_model_without_counting_requests() {
        let at = UNIX_EPOCH + std::time::Duration::from_millis(1_000_000);
        let event = event_with_sub_usage(9);
        let rows = UsageRow::rows_from_event(&event, at);
        assert_eq!(rows.len(), 3, "{rows:?}");
        let mut db = UsageDb::open_in_memory().expect("db");
        assert_eq!(db.insert_many(&rows).expect("insert"), 3);
        assert_eq!(db.insert_many(&rows).expect("again"), 0, "idempotent");
        let report = db
            .query(&UsageQuery::new(UsageWindow::All, 2_000_000))
            .expect("query");
        assert_eq!(report.rows, 1, "one request");
        let tenant = &report.tenants[0];
        assert_eq!((tenant.requests, tenant.ok, tenant.errors), (1, 1, 0));
        assert_eq!(tenant.tokens_in, 100 + 823 + 1000);
        let opus = cell(&report, "claude-opus-5-5");
        assert_eq!(
            (opus.requests, opus.tokens_in, opus.tokens_out),
            (1, 1100, 150)
        );
        let fable = cell(&report, "claude-fable-5-1");
        assert_eq!(
            (fable.requests, fable.tokens_in, fable.tokens_out),
            (0, 823, 1612)
        );
        assert!(report
            .available_models
            .contains(&"claude-fable-5-1".to_string()));

        // The same request imported from activity.jsonl: same identities.
        let tmp = TempDir::new();
        let jsonl = tmp.path().join("activity.jsonl");
        let record = crate::tui::activity::PersistedRequest::from_event(&event, at).expect("rec");
        append(
            &jsonl,
            &(serde_json::to_string(&record).expect("line") + "\n"),
        );
        let outcome = db
            .import_activity_jsonl(&jsonl, len(&jsonl))
            .expect("import");
        assert_eq!((outcome.imported, outcome.duplicates), (0, 3));
        let mut fresh = UsageDb::open_in_memory().expect("db");
        let outcome = fresh
            .import_activity_jsonl(&jsonl, len(&jsonl))
            .expect("import");
        assert_eq!(outcome.imported, 3);
        let imported = fresh
            .query(&UsageQuery::new(UsageWindow::All, 2_000_000))
            .expect("query");
        assert_eq!(imported, report);
    }

    /// A store written before #278 (no `requests` column) is migrated in
    /// place on open: every existing row stays one request, and reopening
    /// is a no-op.
    #[test]
    fn a_pre_sub_usage_store_is_migrated_in_place() {
        let tmp = TempDir::new();
        let db_path = tmp.path().join("usage.sqlite3");
        {
            let conn = Connection::open(&db_path).expect("v1");
            conn.execute_batch(
                "CREATE TABLE usage (
                     event_key TEXT PRIMARY KEY, ts_ms INTEGER NOT NULL,
                     tenant TEXT NOT NULL, grp TEXT, model TEXT,
                     status INTEGER NOT NULL,
                     tokens_in INTEGER NOT NULL DEFAULT 0,
                     tokens_out INTEGER NOT NULL DEFAULT 0,
                     cache_read INTEGER NOT NULL DEFAULT 0,
                     cache_creation INTEGER NOT NULL DEFAULT 0);
                 CREATE TABLE meta (k TEXT PRIMARY KEY, v TEXT NOT NULL);
                 INSERT INTO meta VALUES ('schema_version', '1');
                 INSERT INTO usage (event_key, ts_ms, tenant, grp, model, status, tokens_in)
                   VALUES ('1:1', 1, 't', 'claude', 'm', 200, 5),
                          ('2:2', 2, 't', 'claude', 'm', 500, 7);",
            )
            .expect("v1 schema");
        }
        for _ in 0..2 {
            let db = UsageDb::open(&db_path).expect("open migrates");
            let report = db
                .query(&UsageQuery::new(UsageWindow::All, 10))
                .expect("query");
            assert_eq!(report.rows, 2);
            assert_eq!(
                (
                    report.tenants[0].requests,
                    report.tenants[0].ok,
                    report.tenants[0].errors
                ),
                (2, 1, 1)
            );
            assert_eq!(db.row_count().expect("count"), 2);
            // Straight to the current version: v1 → v3 in one open.
            assert_eq!(
                db.get_meta("schema_version").expect("meta"),
                Some(SCHEMA_VERSION.to_string())
            );
            for (column, _) in ADDED_COLUMNS {
                let has_column: i64 = db
                    .conn
                    .query_row(
                        "SELECT count(*) FROM pragma_table_info('usage') WHERE name = ?1",
                        [column],
                        |r| r.get(0),
                    )
                    .expect("pragma");
                assert_eq!(has_column, 1, "{column}");
            }
        }
    }

    /// The exporter and other readers must never fail the writer's commits:
    /// a file store runs in WAL with a busy timeout, and a reader holding an
    /// open read transaction does not block an insert batch.
    #[test]
    fn a_file_store_is_wal_and_a_reader_does_not_block_the_writer() {
        let tmp = TempDir::new();
        let db_path = tmp.path().join("usage.sqlite3");
        let mut db = UsageDb::open(&db_path).expect("open");
        let mode: String = db
            .conn
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .expect("mode");
        assert_eq!(mode.to_ascii_lowercase(), "wal");
        let reader = Connection::open(&db_path).expect("reader");
        reader
            .execute_batch("BEGIN; SELECT count(*) FROM usage;")
            .expect("read txn");
        let row = UsageRow {
            ts_ms: 1,
            request_id: 1,
            tenant: "t".into(),
            group: None,
            model: None,
            status: 200,
            tokens_in: 1,
            tokens_out: 1,
            cache_read: 0,
            cache_creation: 0,
            sub_index: None,
            ..Default::default()
        };
        assert_eq!(db.insert_many(&[row]).expect("insert under a reader"), 1);
        reader.execute_batch("COMMIT;").expect("end");
    }

    /// K-4 crash window: the rotation RESET (offset back to 0) and the new
    /// source witness must land together. Persisting the witness first and the
    /// offset only with the first committed chunk means a crash in between
    /// leaves "new file, old offset" — and the head of that file is then
    /// skipped forever. Simulated by resolving the range (which performs the
    /// reset) and dying before any commit.
    #[test]
    fn a_rotation_reset_survives_a_crash_before_the_first_chunk() {
        let tmp = TempDir::new();
        let jsonl = tmp.path().join("activity.jsonl");
        let db_path = tmp.path().join("usage.sqlite3");
        let mut db = UsageDb::open(&db_path).expect("open");
        for i in 0..4 {
            append(&jsonl, &line(1_000 + i, i, "k-a"));
        }
        assert_eq!(
            db.import_activity_jsonl(&jsonl, len(&jsonl))
                .expect("import")
                .imported,
            4
        );

        // Replacement: a NEW file (new inode) of the same length, different
        // requests.
        std::fs::remove_file(&jsonl).expect("rotate");
        for i in 0..4 {
            append(&jsonl, &line(9_000 + i, 90 + i, "k-b"));
        }

        // "Crash" right after the range is resolved: the reset is persisted,
        // nothing is committed.
        let range = db.import_range(&jsonl, len(&jsonl)).expect("range");
        assert_eq!(
            range,
            Some((0, len(&jsonl))),
            "the new source restarts at 0"
        );
        drop(db);

        // Next boot: the whole replacement file must still be imported.
        let mut db = UsageDb::open(&db_path).expect("reopen");
        let outcome = db
            .import_activity_jsonl(&jsonl, len(&jsonl))
            .expect("import after crash");
        assert_eq!(
            outcome.imported, 4,
            "the head of the replacement file is not skipped"
        );
        assert_eq!(db.row_count().expect("count"), 8);
    }

    /// K-4: `copytruncate` that refills the file to at least its previous
    /// length, in place (SAME inode). Neither the byte offset nor the file id
    /// notices, so the source witness also covers the file's HEAD.
    #[test]
    fn an_in_place_refill_of_equal_length_is_re_read() {
        let tmp = TempDir::new();
        let jsonl = tmp.path().join("activity.jsonl");
        let mut db = UsageDb::open(&tmp.path().join("usage.sqlite3")).expect("open");
        for i in 0..4 {
            append(&jsonl, &line(1_000 + i, 10 + i, "k-a"));
        }
        let original = len(&jsonl);
        db.import_activity_jsonl(&jsonl, original).expect("import");
        assert_eq!(db.row_count().unwrap(), 4);

        // Truncate and refill IN PLACE with different requests of the same
        // total length (the inode never changes).
        std::fs::write(&jsonl, b"").expect("truncate");
        for i in 0..4 {
            append(&jsonl, &line(9_000 + i, 90 + i, "k-b"));
        }
        assert_eq!(len(&jsonl), original, "the refill matches the old length");

        let outcome = db
            .import_activity_jsonl(&jsonl, len(&jsonl))
            .expect("import after refill");
        assert_eq!(outcome.imported, 4, "the refilled content is read");
        assert_eq!(db.row_count().unwrap(), 8);
    }

    /// A `claude-opus-5-5` request with 1h writes and web searches, and an
    /// advisor sub-usage on `claude-fable-5-2` with its own 1h writes.
    fn event_with_split(id: u64) -> ActivityEvent {
        let mut event = event_with_sub_usage(id);
        if let ActivityEvent::RequestFinished {
            tokens, sub_usage, ..
        } = &mut event
        {
            *tokens = Some(TokenCounts {
                missing: Default::default(),
                input: 100,
                output: 50,
                cache_read: Some(10),
                cache_creation: Some(1_000_000),
                cache_creation_extended: Some(600_000),
                web_search_requests: Some(3),
            });
            *sub_usage = vec![crate::tui::SubUsage {
                model: Some("claude-fable-5-2".into()),
                tokens: TokenCounts {
                    cache_creation: Some(1_000_000),
                    cache_creation_extended: Some(1_000_000),
                    ..Default::default()
                },
                price_class: crate::pricing::PriceClass::STANDARD,
            }];
        }
        event
    }

    /// #278: the extended-TTL write subset and the web searches are stored
    /// per row (request and sub-usage), summed per cell, and priced like the
    /// request: the keys panel's cost == the sum of the per-request costs.
    #[test]
    fn extended_writes_and_web_searches_are_stored_and_priced_per_row() {
        let at = UNIX_EPOCH + std::time::Duration::from_millis(1_000_000);
        let event = event_with_split(5);
        let mut db = UsageDb::open_in_memory().expect("db");
        db.insert_many(&UsageRow::rows_from_event(&event, at))
            .expect("insert");
        let report = db
            .query(&UsageQuery::new(UsageWindow::All, 2_000_000))
            .expect("query");
        let opus = cell(&report, "claude-opus-5-5");
        assert_eq!(
            (opus.cache_creation_extended, opus.web_search_requests),
            (600_000, 3)
        );
        let fable = cell(&report, "claude-fable-5-2");
        assert_eq!(fable.cache_creation_extended, 1_000_000);
        let doc = usage_doc(
            report.clone(),
            &[],
            &HashMap::new(),
            UsageHealth::default(),
            0,
        );
        let ActivityEvent::RequestFinished {
            tokens: Some(tokens),
            sub_usage,
            ..
        } = &event
        else {
            panic!("finished");
        };
        let want = crate::pricing::request_cost_usd(
            "claude",
            "claude-opus-5-5",
            crate::pricing::PriceClass::STANDARD,
            tokens,
            sub_usage,
            &HashMap::new(),
        );
        let got = doc.tenants[0].cost_usd;
        assert!((got - want).abs() < 1e-9, "store {got} != requests {want}");
        // The legacy import of the same activity.jsonl line keeps them too.
        let tmp = TempDir::new();
        let jsonl = tmp.path().join("activity.jsonl");
        let record = crate::tui::activity::PersistedRequest::from_event(&event, at).expect("rec");
        append(
            &jsonl,
            &(serde_json::to_string(&record).expect("line") + "\n"),
        );
        let mut fresh = UsageDb::open_in_memory().expect("db");
        fresh
            .import_activity_jsonl(&jsonl, len(&jsonl))
            .expect("import");
        assert_eq!(
            fresh
                .query(&UsageQuery::new(UsageWindow::All, 2_000_000))
                .expect("query"),
            report
        );
    }

    /// A hand-edited `activity.jsonl` line can claim more extended-TTL writes
    /// than writes; the stored subset is clamped to the total, as every
    /// parser clamps it, so the store never prices a write that was not made.
    #[test]
    fn an_imported_extended_count_is_clamped_to_the_write_total() {
        let mut line: serde_json::Value =
            serde_json::from_str(line(1_000, 1, "t").trim()).expect("line");
        line["tokens"] = serde_json::json!({
            "input": 1, "output": 1, "cache_creation": 5, "cache_creation_extended": 9
        });
        let tmp = TempDir::new();
        let jsonl = tmp.path().join("activity.jsonl");
        append(&jsonl, &format!("{line}\n"));
        let mut db = UsageDb::open_in_memory().expect("db");
        db.import_activity_jsonl(&jsonl, len(&jsonl))
            .expect("import");
        let report = db
            .query(&UsageQuery::new(UsageWindow::All, 2_000))
            .expect("query");
        let m1 = cell(&report, "m1");
        assert_eq!((m1.cache_creation, m1.cache_creation_extended), (5, 5));
        // No write total at all: nothing to be a subset of.
        let row = UsageRow::new(1, 2, None, None, None, 200).with_counts(&TokenCounts {
            cache_creation_extended: Some(9),
            ..Default::default()
        });
        assert_eq!(row.cache_creation_extended, 0);
    }

    /// A v2 store (#278 PR 1: `requests`, no split columns) is migrated to v3
    /// (and on to the current version) in place on open; its rows keep pricing exactly as before (no split,
    /// no searches), and reopening is a no-op.
    #[test]
    fn a_v2_store_is_migrated_to_v3_and_prices_as_before() {
        let tmp = TempDir::new();
        let db_path = tmp.path().join("usage.sqlite3");
        {
            let conn = Connection::open(&db_path).expect("v2");
            conn.execute_batch(
                "CREATE TABLE usage (
                     event_key TEXT PRIMARY KEY, ts_ms INTEGER NOT NULL,
                     tenant TEXT NOT NULL, grp TEXT, model TEXT,
                     status INTEGER NOT NULL,
                     tokens_in INTEGER NOT NULL DEFAULT 0,
                     tokens_out INTEGER NOT NULL DEFAULT 0,
                     cache_read INTEGER NOT NULL DEFAULT 0,
                     cache_creation INTEGER NOT NULL DEFAULT 0,
                     requests INTEGER NOT NULL DEFAULT 1);
                 CREATE TABLE meta (k TEXT PRIMARY KEY, v TEXT NOT NULL);
                 INSERT INTO meta VALUES ('schema_version', '2');
                 INSERT INTO usage (event_key, ts_ms, tenant, grp, model, status, tokens_in, cache_creation)
                   VALUES ('1:1', 1, 't', 'claude', 'claude-opus-5-5', 200, 5, 1000000);",
            )
            .expect("v2 schema");
        }
        let before = crate::pricing::cost_usd(
            "claude",
            "claude-opus-5-5",
            &TokenCounts {
                input: 5,
                output: 0,
                cache_read: Some(0),
                cache_creation: Some(1_000_000),
                ..Default::default()
            },
            &HashMap::new(),
        );
        for _ in 0..2 {
            let db = UsageDb::open(&db_path).expect("open migrates");
            assert_eq!(
                db.get_meta("schema_version").expect("meta"),
                Some(SCHEMA_VERSION.to_string())
            );
            for column in ["cache_creation_extended", "web_search_requests"] {
                let has: i64 = db
                    .conn
                    .query_row(
                        "SELECT count(*) FROM pragma_table_info('usage') WHERE name = ?1",
                        [column],
                        |r| r.get(0),
                    )
                    .expect("pragma");
                assert_eq!(has, 1, "{column}");
            }
            let report = db
                .query(&UsageQuery::new(UsageWindow::All, 10))
                .expect("query");
            let doc = usage_doc(report, &[], &HashMap::new(), UsageHealth::default(), 0);
            assert_eq!(doc.tenants[0].cost_usd.to_bits(), before.to_bits());
        }
    }

    /// Downgrade: an older (v2) binary opening a v3 store runs its own
    /// migration (the `requests` column exists, so it only stamps
    /// `schema_version` back to 2) and its 11-column insert, which leaves the
    /// new columns at their default 0 — its rows lose the split and the
    /// searches, nothing fails. The next current open re-stamps its version.
    #[test]
    fn an_older_binary_keeps_working_on_a_v3_store() {
        let tmp = TempDir::new();
        let db_path = tmp.path().join("usage.sqlite3");
        drop(UsageDb::open(&db_path).expect("v3"));
        {
            let conn = Connection::open(&db_path).expect("v2 binary");
            conn.execute_batch(
                "INSERT INTO meta (k, v) VALUES ('schema_version', '2')
                   ON CONFLICT(k) DO UPDATE SET v = excluded.v;
                 INSERT OR IGNORE INTO usage
                   (event_key, ts_ms, tenant, grp, model, status, tokens_in, tokens_out, cache_read, cache_creation, requests)
                   VALUES ('7:7', 7, 't', 'claude', 'claude-opus-5-5', 200, 1, 2, 3, 4, 1);",
            )
            .expect("v2 insert into v3");
            let v2_query: (i64, i64) = conn
                .query_row(
                    "SELECT SUM(requests), SUM(cache_creation) FROM usage WHERE ts_ms >= 0",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .expect("v2 query");
            assert_eq!(v2_query, (1, 4));
        }
        let db = UsageDb::open(&db_path).expect("v3 reopens");
        assert_eq!(
            db.get_meta("schema_version").expect("meta"),
            Some(SCHEMA_VERSION.to_string())
        );
        let report = db
            .query(&UsageQuery::new(UsageWindow::All, 10))
            .expect("query");
        let opus = cell(&report, "claude-opus-5-5");
        assert_eq!(
            (
                opus.cache_creation,
                opus.cache_creation_extended,
                opus.web_search_requests
            ),
            (4, 0, 0)
        );
    }

    #[test]
    fn v4_upgrade_rechecks_consumed_history_once_and_only_repairs_matching_facts() {
        let tmp = TempDir::new();
        let path = tmp.path().join("usage.sqlite3");
        let log = tmp.path().join("activity.jsonl");
        let route = "/v1/messages/count_tokens?beta=1";
        let tier = serde_json::json!({"fast":true,"rates_from":"2026-12-01"});
        let gaps = serde_json::json!({"input":true,"output":true});
        let mut rows = Vec::new();
        for id in 1..=10 {
            let mut row: serde_json::Value = serde_json::from_str(&line(1000, id, "k")).unwrap();
            row["tokens"] = serde_json::Value::Null;
            row["path"] = route.into();
            match id {
                1 => {
                    row["status"] = 502.into();
                    row["path"] = "/v1/messages".into();
                    row["price_class"] = tier.clone();
                }
                3 => {
                    row["status"] = 400.into();
                    row["path"] = "/v1/messages".into();
                    for k in ["group", "model", "account"] {
                        row[k] = serde_json::Value::Null;
                    }
                }
                4 => row["tenant"] = "other".into(),
                5 => row["model"] = "other".into(),
                6 => row["group"] = "codex".into(),
                7 => row["status"] = 401.into(),
                8 => row["price_class"] = tier.clone(),
                2 | 9 | 10 => {}
                _ => unreachable!(),
            }
            rows.push(row.to_string());
        }
        append(&log, &(rows.join("\n") + "\nbad line\n"));
        // A line that is not even UTF-8 is one more skipped line.
        let mut bytes = std::fs::read(&log).unwrap();
        bytes.extend_from_slice(b"{\"v\":1,\"model\":\"\xff\"}\n");
        std::fs::write(&log, bytes).unwrap();
        let cut = len(&log);
        append(&log, "{\"v\":1");
        {
            let db = UsageDb::open(&path).unwrap();
            // Seed the old columns and the exact pre-upgrade EOF cursor, bypassing today's writer.
            db.conn.execute_batch(
                r#"INSERT INTO usage(event_key,ts_ms,tenant,grp,model,status,price_class)
                   VALUES('1000:1',1000,'k','claude','m1',502,'{"fast":true,"rates_from":"2026-12-01"}'),
                         ('1000:3',1000,'k',NULL,NULL,400,'');"#,
            ).unwrap();
            for id in [2, 4, 5, 6, 7, 8, 9] {
                db.conn
                    .execute(
                        "INSERT INTO usage(event_key,ts_ms,tenant,grp,model,status,tokens_in)
                     VALUES(?1,1000,'k','claude','m1',200,?2)",
                        rusqlite::params![format!("1000:{id}"), u32::from(id == 9)],
                    )
                    .unwrap();
            }
            let measured = UsageRow::new(1000, 10, Some("k"), Some("claude"), Some("m1"), 200)
                .with_tokens(0, 0, 0, 0);
            assert!(db.insert(&measured).unwrap());
            let witness = source_witness(&log, &std::fs::metadata(&log).unwrap()).unwrap();
            for (key, value) in [
                ("import_source", witness),
                ("import_offset", cut.to_string()),
            ] {
                db.conn
                    .execute(
                        "INSERT INTO meta VALUES (?1, ?2)",
                        rusqlite::params![format!("{key}:{}", log.display()), value],
                    )
                    .unwrap();
            }
        }
        let mut db = UsageDb::open(&path).unwrap();
        let outcome = db.import_activity_jsonl(&log, len(&log)).unwrap();
        assert_eq!(
            (
                outcome.imported,
                outcome.duplicates,
                outcome.skipped,
                outcome.bytes
            ),
            (0, 10, 2, cut)
        );
        let facts = |id| {
            let text: String = db
                .conn
                .query_row(
                    "SELECT price_class FROM usage WHERE event_key=?1",
                    [format!("1000:{id}")],
                    |r| r.get(0),
                )
                .unwrap();
            if text.is_empty() {
                serde_json::json!({})
            } else {
                serde_json::from_str(&text).unwrap()
            }
        };
        assert_eq!(facts(1)["missing"], gaps);
        assert_eq!(facts(1)["fast"], true);
        assert_eq!(facts(1)["rates_from"], "2026-12-01");
        for id in [2, 3] {
            assert_eq!(facts(id)["non_inference"], true, "{id}");
        }
        for id in 4..=9 {
            assert_eq!(facts(id), serde_json::json!({}), "unrelated row {id}");
        }
        assert_eq!(facts(10), serde_json::json!({"explicit_zeros":true}));
        drop(db);
        let mut db = UsageDb::open(&path).unwrap();
        assert_eq!(db.import_offset(&log).unwrap(), cut);
        assert_eq!(
            db.import_activity_jsonl(&log, len(&log)).unwrap(),
            ImportOutcome::default()
        );
        assert_eq!(db.row_count().unwrap(), 10);
        let report = db.query(&UsageQuery::new(UsageWindow::All, 1001)).unwrap();
        let tenant = &report.tenants[0];
        assert_eq!(
            (
                report.rows,
                tenant.requests,
                tenant.errors,
                tenant.tokens_in
            ),
            (10, 10, 2, 1)
        );
        assert!(!tenant.unattributed_inference);
        assert_eq!(tenant.models[0].coverage.non_inference_requests, 1);
    }

    #[test]
    fn v4_upgrade_replays_old_zero_defaults_without_inventing_a_measurement() {
        let mut old: serde_json::Value = serde_json::from_str(&line(1000, 1, "k")).unwrap();
        old["tokens"] = serde_json::json!({"input":0,"output":0});
        old["sub_usage"] = serde_json::json!([{"tokens":old["tokens"],"model":"advisor"}]);
        let tmp = TempDir::new();
        let log = tmp.path().join("activity.jsonl");
        append(&log, &format!("{old}\n"));
        let mut db = UsageDb::open_in_memory().unwrap();
        assert_eq!(
            db.import_activity_jsonl(&log, len(&log)).unwrap().imported,
            2
        );
        let report = db.query(&UsageQuery::new(UsageWindow::All, 1001)).unwrap();
        assert_eq!(report.rows, 1);
        let gaps = MissingCounts::BOTH;
        assert_eq!(report.tenants[0].models.len(), 2);
        for model in &report.tenants[0].models {
            assert_eq!(model.coverage.missing, gaps, "{model:?}");
        }
        let mut activity = crate::tui::activity::ActivityLog::new(10);
        activity
            .load_persisted_prefix(&log, len(&log), &HashMap::new())
            .unwrap();
        assert_eq!(activity.tenant_stats()["k"].missing, gaps);
        old["tokens"]["missing"] = serde_json::json!({"output":true});
        // Writers with per-side markers recorded missing counters on every
        // component, even before they marked measured zeros explicitly.
        old["sub_usage"][0]["tokens"] = serde_json::json!({"input":535,"output":0});
        let parsed = parse_legacy_line(&old.to_string()).unwrap();
        assert!(parsed[1].missing.is_empty());
        assert_eq!(
            parsed[0].missing,
            MissingCounts {
                input: false,
                output: true
            }
        );
    }

    #[test]
    fn legacy_one_sided_usage_survives_grouping_repair_and_restart() {
        let tmp = TempDir::new();
        let path = tmp.path().join("usage.sqlite3");
        let log = tmp.path().join("activity.jsonl");
        let mut db = UsageDb::open(&path).unwrap();
        // Bypass today's writer: all three rows have the same empty v4 class.
        db.conn.execute_batch(
            "INSERT INTO usage(event_key,ts_ms,tenant,grp,model,status,tokens_in,tokens_out) VALUES
            ('1000:1',1000,'k','claude','claude-opus-5-5',200,1000000,0),
            ('2000:2',2000,'k','claude','claude-opus-5-5',200,0,50000),
            ('4000000:3',4000000,'k','claude','claude-opus-5-5',200,250000,50000);",
        ).unwrap();
        let check = |db: &UsageDb| {
            for (window, now, usd, input, output) in [
                (UsageWindow::All, 1000, 4.0, false, true),
                (UsageWindow::All, 2000, 5.0, true, true),
                (UsageWindow::All, 4_000_000, 7.0, true, true),
                (UsageWindow::H1, 4_000_000, 2.0, false, false),
            ] {
                let report = db.query(&UsageQuery::new(window, now)).unwrap();
                let doc = usage_doc(report, &[], &HashMap::new(), UsageHealth::default(), now);
                let key = &doc.tenants[0];
                let gaps = MissingCounts { input, output };
                assert_eq!(
                    (key.cost_usd, key.priced, key.missing),
                    (usd, gaps.is_empty(), gaps)
                );
                assert_eq!(key.models[0].missing, gaps);
            }
        };
        check(&db);
        let mut old: serde_json::Value = serde_json::from_str(&line(1000, 1, "k")).unwrap();
        old["model"] = "claude-opus-5-5".into();
        old["tokens"] = serde_json::json!({"input":1000000,"output":0});
        append(&log, &format!("{old}\n"));
        let witness = source_witness(&log, &std::fs::metadata(&log).unwrap()).unwrap();
        for (key, value) in [("source", witness), ("offset", len(&log).to_string())] {
            db.conn
                .execute(
                    "INSERT INTO meta VALUES (?1, ?2)",
                    rusqlite::params![format!("coverage_v1:{key}:{}", log.display()), value],
                )
                .unwrap();
        }
        let outcome = db.import_activity_jsonl(&log, len(&log)).unwrap();
        assert_eq!((outcome.imported, outcome.duplicates), (0, 1));
        let facts: String = db
            .conn
            .query_row(
                "SELECT price_class FROM usage WHERE event_key='1000:1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(facts, r#"{"missing":{"output":true}}"#);
        drop(db);
        let mut db = UsageDb::open(&path).unwrap();
        assert_eq!(db.import_activity_jsonl(&log, len(&log)).unwrap().bytes, 0);
        check(&db);
    }

    #[test]
    fn metering_bad_metadata_preserves_healthy_charges_and_all_counters() {
        let tmp = TempDir::new();
        let file = tmp.path().join("usage.sqlite3");
        let db = UsageDb::open(&file).unwrap();
        let opus = "claude-opus-5-5";
        for (id, tenant, model, n) in [
            (1, "a", opus, 1_000_000),
            (2, "a", opus, 2_000_000),
            (3, "a", "claude-future-9", 1_000_000),
            (4, "b", opus, 1_000_000),
            (5, "b", "bad", 300),
        ] {
            let r = UsageRow::new(id, id, Some(tenant), Some("claude"), Some(model), 200)
                .with_tokens(n, 0, 0, 0);
            assert!(db.insert(&r).unwrap());
        }
        db.conn
            .execute_batch(
                r#"UPDATE usage SET price_class='{"fast":42}' WHERE ts_ms=2;
                                  UPDATE usage SET price_class=X'FF' WHERE ts_ms=5;"#,
            )
            .unwrap();
        drop(db);
        let db = UsageDb::open(&file).unwrap();
        let report = |filter: &[&str], through| {
            let q = UsageQuery::new(UsageWindow::All, through).with_models(filter);
            let doc = usage_doc(
                db.query(&q).unwrap(),
                &[],
                &HashMap::new(),
                Default::default(),
                through,
            );
            serde_json::to_value(doc).unwrap()
        };
        let good = report(&[], 1);
        assert_eq!(good["tenants"][0]["priced"], true);
        let rows = report(&[], 5);
        assert_eq!(rows["rows"], 5);
        let tenant = |id: &str| {
            rows["tenants"]
                .as_array()
                .unwrap()
                .iter()
                .find(|t| t["tenant"] == id)
                .unwrap()
        };
        assert_eq!(tenant("a")["tokens_in"], 4_000_000);
        assert_eq!(tenant("a")["cost_usd"], 9.0);
        assert_eq!(tenant("a")["group_rate"], true);
        assert_eq!(tenant("a")["priced"], false);
        assert_eq!(tenant("b")["cost_usd"], 4.0);
        assert_eq!(tenant("b")["priced"], false);
        let filtered = report(&[opus], 4);
        for item in filtered["tenants"].as_array().unwrap() {
            let damaged = item["tenant"] == "a";
            for cell in [item, &item["models"][0]] {
                assert_eq!(cell["cost_usd"], 4.0);
                assert_eq!(
                    cell["tokens_in"],
                    if damaged { 3_000_000 } else { 1_000_000 }
                );
                assert_eq!(cell["priced"], !damaged);
                assert_ne!(cell["group_rate"], true);
                assert_eq!(cell["missing"]["output"] == true, damaged);
            }
        }
        let clean = report(&["claude-future-9"], 5);
        for cell in [&clean["tenants"][0], &clean["tenants"][0]["models"][0]] {
            assert_eq!(cell["priced"], true);
            assert_eq!(cell["group_rate"], true);
            assert_eq!(cell["cost_usd"], 5.0);
        }
        let bad = report(&["bad"], 5);
        assert_eq!(bad["tenants"][0]["tokens_in"], 300);
        assert_eq!(bad["tenants"][0]["cost_usd"], 0.0);
        assert_eq!(bad["tenants"][0]["priced"], false);
        assert_eq!(db.row_count().unwrap(), 5);
    }

    #[test]
    fn metering_damaged_operation_hints_never_erase_healthy_usage() {
        let mut old: serde_json::Value = serde_json::from_str(&line(1000, 1, "k")).unwrap();
        old["sub_usage"] =
            serde_json::json!([{"tokens":{"input":50,"output":2},"model":"advisor"}]);
        for (field, bad) in [
            ("method", serde_json::json!([])),
            ("path", serde_json::Value::Null),
            ("account", serde_json::json!(42)),
        ] {
            let mut record = old.clone();
            record[field] = bad;
            let rows = parse_legacy_line(&record.to_string()).unwrap();
            assert_eq!(rows.len(), 2);
            assert_eq!((rows[0].tokens_in, rows[1].tokens_in), (1, 50));
            assert_eq!(rows[0].price_class, PriceClass::STANDARD);
            assert_eq!(rows[1].requests(), 0);
        }
        let damaged = serde_json::json!({"v":1,"ts_ms":1000,"id":9,"account":42,"status":502,"path":"/v1/messages","method":"POST"});
        let rows = parse_legacy_line(&damaged.to_string()).unwrap();
        assert_eq!(rows[0].missing, MissingCounts::BOTH);
        assert!(!rows[0].price_class.non_inference);
    }

    #[test]
    fn metering_gemini_history_matches_only_the_actual_count_route() {
        for (method, path, free) in [
            ("POST", "/v1beta/models/argon:countTokens?alt=json", true),
            (
                "POST",
                "/v1beta/v1beta/models/models%2Fneon%3AcountTokens",
                true,
            ),
            ("GET", "/v1beta/models/argon:countTokens", false),
            (
                "POST",
                "/v1beta/models/argon:generateContent?q=:countTokens",
                false,
            ),
            ("POST", "/models/argon:countTokens", false),
            ("POST", "/v1beta/models/%FF:countTokens", false),
            ("POST", "/v1beta/models/:countTokens", false),
        ] {
            let mut record: serde_json::Value = serde_json::from_str(&line(1000, 1, "k")).unwrap();
            record["method"] = method.into();
            record["path"] = path.into();
            record["group"] = "gemini".into();
            record["tokens"] = serde_json::Value::Null;
            let rows = parse_legacy_line(&record.to_string()).unwrap();
            assert_eq!(rows[0].price_class.non_inference, free, "{path}");
            assert_eq!(rows[0].missing.is_empty(), free, "{path}");
            record["tokens"] = serde_json::json!({"input":7,"output":1});
            assert!(
                !parse_legacy_line(&record.to_string()).unwrap()[0]
                    .price_class
                    .non_inference
            );
        }
    }

    #[test]
    fn metering_matching_history_can_confirm_an_existing_zero_without_rebooking() {
        let tmp = TempDir::new();
        let path = tmp.path().join("usage.sqlite3");
        let file = tmp.path().join("activity.jsonl");
        let mut db = UsageDb::open(&path).unwrap();
        db.conn.execute_batch("INSERT INTO usage(event_key,ts_ms,tenant,grp,model,status,tokens_in) VALUES ('1000:1',1000,'k','claude','claude-opus-5-5',200,1000000)").unwrap();
        let check = |db: &UsageDb, known: bool| {
            let report = db.query(&UsageQuery::new(UsageWindow::All, 1001)).unwrap();
            let doc = usage_doc(report, &[], &HashMap::new(), Default::default(), 1001);
            assert_eq!(doc.rows, 1);
            let t = &doc.tenants[0];
            assert_eq!(
                (t.requests, t.cost_usd, t.priced, t.missing.output),
                (1, 4.0, known, !known)
            );
        };
        check(&db, false);
        let mut row: serde_json::Value = serde_json::from_str(&line(1000, 1, "k")).unwrap();
        row["model"] = "claude-opus-5-5".into();
        row["explicit_zeros"] = true.into();
        row["tokens"] = serde_json::json!({"input":1_000_000,"output":0});
        append(&file, &format!("{row}\n"));
        let first = db.import_activity_jsonl(&file, len(&file)).unwrap();
        assert_eq!((first.imported, first.duplicates), (0, 1));
        drop(db);
        let mut db = UsageDb::open(&path).unwrap();
        assert_eq!(
            db.import_activity_jsonl(&file, len(&file)).unwrap().bytes,
            0
        );
        check(&db, true);
    }

    #[test]
    fn metering_out_of_range_rate_day_never_prices_or_panics() {
        for year in ["99999999999999999", "9223372036854775807"] {
            let invalid = format!(r#"{{"rates_from":"{year}-12-01"}}"#);
            assert!(StoredPrice::parse(&invalid).is_err());
        }
    }

    #[test]
    fn stored_coverage_is_optional_for_old_readers_but_invalid_facts_are_not_free() {
        let class = PriceClass {
            fast: true,
            ..Default::default()
        };
        let missing = MissingCounts {
            input: true,
            output: false,
        };
        for (missing, explicit_zeros) in [(missing, false), (MissingCounts::default(), true)] {
            let text = StoredPrice {
                class,
                missing,
                explicit_zeros,
            }
            .text()
            .unwrap();
            assert_eq!(serde_json::from_str::<PriceClass>(&text).unwrap(), class);
            let parsed = StoredPrice::parse(&text).unwrap();
            assert_eq!(
                (parsed.missing, parsed.explicit_zeros),
                (missing, explicit_zeros)
            );
        }
        assert_eq!(StoredPrice::default().text().unwrap(), "");
        assert!(StoredPrice::parse("").unwrap().missing.is_empty());
        for bad in [
            r#"{"fast":42}"#,
            r#"{"explicit_zeros":"true"}"#,
            r#"{"missing":{"input":"false"}}"#,
            r#"{"missing":{},"missing":{}}"#,
        ] {
            assert!(StoredPrice::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn rolling_cost_distinguishes_partial_usage_from_a_free_count_after_restart() {
        for (id, tokens, class, model, priced, usd) in [
            (1, None, PriceClass::STANDARD, "claude-opus-5-5", false, 0.0),
            (
                6,
                Some(TokenCounts::measured(Some(1_000_000), Some(0))),
                PriceClass::STANDARD,
                "claude-opus-5-5",
                true,
                4.0,
            ),
            (
                7,
                Some(TokenCounts::measured(Some(0), Some(50_000))),
                PriceClass::STANDARD,
                "claude-opus-5-5",
                true,
                1.0,
            ),
            (
                2,
                Some(TokenCounts::default()),
                PriceClass::STANDARD,
                "claude-opus-5-5",
                true,
                0.0,
            ),
            (
                3,
                Some(TokenCounts::measured(Some(1_000_000), None)),
                PriceClass::STANDARD,
                "claude-opus-5-5",
                false,
                4.0,
            ),
            (
                4,
                None,
                PriceClass::NON_INFERENCE,
                "vendor/unpriced",
                true,
                0.0,
            ),
            (
                5,
                Some(TokenCounts::default()),
                PriceClass::STANDARD,
                "vendor/unpriced",
                false,
                0.0,
            ),
        ] {
            let tmp = TempDir::new();
            let path = tmp.path().join("usage.sqlite3");
            let at = UNIX_EPOCH + std::time::Duration::from_millis(1000);
            let mut event = event_with_sub_usage(id);
            if let ActivityEvent::RequestFinished {
                group,
                model: m,
                tokens: t,
                price_class,
                sub_usage,
                ..
            } = &mut event
            {
                if model == "vendor/unpriced" {
                    *group = Some("openrouter".into());
                }
                *m = Some(model.into());
                *t = tokens;
                *price_class = class;
                sub_usage.clear();
            }
            let live = UsageRow::rows_from_event(&event, at);
            let record = crate::tui::activity::PersistedRequest::from_event(&event, at).unwrap();
            let replay = parse_legacy_line(&serde_json::to_string(&record).unwrap()).unwrap();
            assert_eq!(live, replay);
            let mut db = UsageDb::open(&path).unwrap();
            assert_eq!(db.insert_many(&live).unwrap(), 1);
            drop(db);
            let mut db = UsageDb::open(&path).unwrap();
            assert_eq!(db.insert_many(&replay).unwrap(), 0);
            let report = db.query(&UsageQuery::new(UsageWindow::All, 2000)).unwrap();
            let doc = usage_doc(report, &[], &HashMap::new(), UsageHealth::default(), 2000);
            let row = serde_json::to_value(&doc.tenants[0]).unwrap();
            for item in [&row, &row["models"][0]] {
                assert_eq!(item["cost_usd"], usd, "{id}");
                assert_eq!(item["priced"], priced, "{id} {item}");
                match id {
                    1 => assert_eq!(
                        item["missing"],
                        serde_json::json!({"input":true,"output":true})
                    ),
                    3 => assert_eq!(item["missing"], serde_json::json!({"output":true})),
                    _ => assert!(item.get("missing").is_none()),
                }
            }
        }
    }

    #[test]
    fn key_price_keeps_the_subtotal_of_incomplete_sub_inferences() {
        let at = UNIX_EPOCH + std::time::Duration::from_millis(1000);
        let mut event = event_with_sub_usage(1);
        if let ActivityEvent::RequestFinished {
            tokens, sub_usage, ..
        } = &mut event
        {
            *tokens = Some(TokenCounts::default());
            sub_usage.truncate(1);
            let sub = &mut sub_usage[0];
            sub.model = Some("claude-opus-5-5".into());
            sub.tokens = TokenCounts::measured(Some(1_000_000), None);
            sub.price_class.us_inference = true;
        }
        let mut db = UsageDb::open_in_memory().unwrap();
        let rows = UsageRow::rows_from_event(&event, at);
        assert_eq!(db.insert_many(&rows).unwrap(), 2);
        let report = db.query(&UsageQuery::new(UsageWindow::All, 2000)).unwrap();
        assert_eq!(report.rows, 1);
        let model = &report.tenants[0].models[0];
        assert!(model.token_counts().missing.output);
        assert_eq!(model.classes.iter().count(), 1);
        let doc = usage_doc(report, &[], &HashMap::new(), UsageHealth::default(), 2000);
        let tenant = serde_json::to_value(&doc.tenants[0]).unwrap();
        assert_eq!(tenant["cost_usd"], 4.4);
        for row in [&tenant, &tenant["models"][0]] {
            assert_eq!(row["missing"], serde_json::json!({"output": true}));
        }
        assert_eq!(tenant["priced"], false);
        assert_eq!(tenant["models"][0]["priced"], false);
        assert_eq!(
            tenant["models"][0]["price_classes"][0]["class"],
            serde_json::json!({"us_inference":true})
        );
    }

    /// #278 PR 3: a long-context Haiku 5.5 request with a short compaction
    /// sub-usage and a Fast codex request, classified as the hub records
    /// them (2026-11-11 12:00 UTC).
    fn classified_events() -> Vec<(ActivityEvent, SystemTime)> {
        let day = u64::from(crate::pricing::RateDay::ymd(2026, 11, 11).0);
        let at = UNIX_EPOCH + std::time::Duration::from_secs(day * 86_400 + 12 * 3_600);
        let mut haiku = event_with_sub_usage(11);
        if let ActivityEvent::RequestFinished {
            tokens,
            model,
            sub_usage,
            ..
        } = &mut haiku
        {
            *model = Some("claude-haiku-5-5".into());
            *tokens = Some(TokenCounts {
                input: 150_000,
                output: 2_000,
                cache_read: Some(10),
                cache_creation: Some(5),
                ..Default::default()
            });
            sub_usage.truncate(2);
        }
        let mut codex = event_with_sub_usage(12);
        if let ActivityEvent::RequestFinished {
            group,
            model,
            fast,
            sub_usage,
            ..
        } = &mut codex
        {
            *group = Some("codex".into());
            *model = Some("gpt-6.1-terra".into());
            *fast = Some(true);
            sub_usage.clear();
        }
        let mut out = Vec::new();
        for (i, mut event) in [haiku, codex].into_iter().enumerate() {
            let at = at + std::time::Duration::from_millis(i as u64);
            crate::pricing::classify_finished(&mut event, at);
            out.push((event, at));
        }
        out
    }

    /// #278 PR 3: each row stores its own price class (request and
    /// sub-usage), the window query keeps each cell's non-standard classes
    /// apart, and the keys panel's cost == the sum of the per-request costs
    /// in their classes — live and through the legacy import.
    #[test]
    fn price_classes_are_stored_and_priced_per_row() {
        let events = classified_events();
        let mut db = UsageDb::open_in_memory().expect("db");
        let mut want = 0.0;
        for (event, at) in &events {
            db.insert_many(&UsageRow::rows_from_event(event, *at))
                .expect("insert");
            let ActivityEvent::RequestFinished {
                group: Some(group),
                model: Some(model),
                tokens: Some(tokens),
                sub_usage,
                price_class,
                ..
            } = event
            else {
                panic!("finished");
            };
            want += crate::pricing::request_cost_usd(
                group,
                model,
                *price_class,
                tokens,
                sub_usage,
                &HashMap::new(),
            );
        }
        let now_ms = epoch_ms(events[1].1) + 1_000;
        let report = db
            .query(&UsageQuery::new(UsageWindow::All, now_ms))
            .expect("query");
        let haiku = cell(&report, "claude-haiku-5-5");
        // The long request; its short compaction is standard.
        assert_eq!(haiku.classes.iter().count(), 1, "{haiku:?}");
        assert_eq!(haiku.tokens_in, 150_000 + 1_000);
        let doc = usage_doc(
            report.clone(),
            &[],
            &HashMap::new(),
            UsageHealth::default(),
            0,
        );
        let got = doc.tenants[0].cost_usd;
        assert!((got - want).abs() < 1e-9, "store {got} != requests {want}");
        let haiku_doc = doc.tenants[0]
            .models
            .iter()
            .find(|m| m.model == "claude-haiku-5-5")
            .expect("haiku cell");
        assert_eq!(haiku_doc.price_classes.len(), 1);
        // The legacy import of the same activity.jsonl lines.
        let tmp = TempDir::new();
        let jsonl = tmp.path().join("activity.jsonl");
        for (event, at) in &events {
            let record =
                crate::tui::activity::PersistedRequest::from_event(event, *at).expect("rec");
            append(
                &jsonl,
                &(serde_json::to_string(&record).expect("line") + "\n"),
            );
        }
        let mut fresh = UsageDb::open_in_memory().expect("db");
        fresh
            .import_activity_jsonl(&jsonl, len(&jsonl))
            .expect("import");
        assert_eq!(
            fresh
                .query(&UsageQuery::new(UsageWindow::All, now_ms))
                .expect("query"),
            report
        );
    }

    /// A v3 store (#278 PR 2) is migrated to v4 in place on open: its rows
    /// have no class, so they stay standard and price exactly as before —
    /// even a row whose prompt would be long-context today. Reopening is a
    /// no-op.
    #[test]
    fn a_v3_store_is_migrated_to_v4_and_prices_as_before() {
        let tmp = TempDir::new();
        let db_path = tmp.path().join("usage.sqlite3");
        {
            let conn = Connection::open(&db_path).expect("v3");
            conn.execute_batch(
                "CREATE TABLE usage (
                     event_key TEXT PRIMARY KEY, ts_ms INTEGER NOT NULL,
                     tenant TEXT NOT NULL, grp TEXT, model TEXT,
                     status INTEGER NOT NULL,
                     tokens_in INTEGER NOT NULL DEFAULT 0,
                     tokens_out INTEGER NOT NULL DEFAULT 0,
                     cache_read INTEGER NOT NULL DEFAULT 0,
                     cache_creation INTEGER NOT NULL DEFAULT 0,
                     requests INTEGER NOT NULL DEFAULT 1,
                     cache_creation_extended INTEGER NOT NULL DEFAULT 0,
                     web_search_requests INTEGER NOT NULL DEFAULT 0);
                 CREATE TABLE meta (k TEXT PRIMARY KEY, v TEXT NOT NULL);
                 INSERT INTO meta VALUES ('schema_version', '3');
                 INSERT INTO usage (event_key, ts_ms, tenant, grp, model, status, tokens_in, tokens_out)
                   VALUES ('1:1', 1, 't', 'codex', 'gpt-6.1-terra', 200, 300000, 1000);",
            )
            .expect("v3 schema");
        }
        let before = crate::pricing::cost_usd(
            "codex",
            "gpt-6.1-terra",
            &TokenCounts {
                missing: Default::default(),
                input: 300_000,
                output: 1_000,
                cache_read: Some(0),
                cache_creation: Some(0),
                cache_creation_extended: Some(0),
                web_search_requests: Some(0),
            },
            &HashMap::new(),
        );
        for _ in 0..2 {
            let db = UsageDb::open(&db_path).expect("open migrates");
            assert_eq!(
                db.get_meta("schema_version").expect("meta").as_deref(),
                Some("4")
            );
            let has: i64 = db
                .conn
                .query_row(
                    "SELECT count(*) FROM pragma_table_info('usage') WHERE name = 'price_class'",
                    [],
                    |r| r.get(0),
                )
                .expect("pragma");
            assert_eq!(has, 1);
            let report = db
                .query(&UsageQuery::new(UsageWindow::All, 10))
                .expect("query");
            assert!(cell(&report, "gpt-6.1-terra").classes.is_empty());
            let doc = usage_doc(report, &[], &HashMap::new(), UsageHealth::default(), 0);
            assert_eq!(doc.tenants[0].cost_usd.to_bits(), before.to_bits());
        }
    }

    /// Downgrade: an older (v3) binary opening a v4 store stamps its own
    /// version and inserts without the class column, so its rows store the
    /// standard class (priced flat, as that binary prices everything) and
    /// its queries sum every class flat; nothing fails. The next v4 open
    /// re-stamps 4 and keeps the v4 rows' classes.
    #[test]
    fn an_older_binary_keeps_working_on_a_v4_store() {
        let tmp = TempDir::new();
        let db_path = tmp.path().join("usage.sqlite3");
        {
            let mut db = UsageDb::open(&db_path).expect("v4");
            let (event, at) = classified_events().swap_remove(1);
            db.insert_many(&UsageRow::rows_from_event(&event, at))
                .expect("fast row");
        }
        {
            let conn = Connection::open(&db_path).expect("v3 binary");
            conn.execute_batch(
                "INSERT INTO meta (k, v) VALUES ('schema_version', '3')
                   ON CONFLICT(k) DO UPDATE SET v = excluded.v;
                 INSERT OR IGNORE INTO usage
                   (event_key, ts_ms, tenant, grp, model, status, tokens_in, tokens_out, cache_read, cache_creation, requests,
                    cache_creation_extended, web_search_requests)
                   VALUES ('7:7', 7, 'k-sub', 'codex', 'gpt-6.1-terra', 200, 1000, 0, 0, 0, 1, 0, 0);",
            )
            .expect("v3 insert into v4");
        }
        let db = UsageDb::open(&db_path).expect("v4 reopens");
        assert_eq!(
            db.get_meta("schema_version").expect("meta").as_deref(),
            Some("4")
        );
        let report = db
            .query(&UsageQuery::new(UsageWindow::All, u64::MAX / 2))
            .expect("query");
        let terra = cell(&report, "gpt-6.1-terra");
        assert_eq!((terra.requests, terra.tokens_in), (2, 100 + 1_000));
        // Only the v4 row's tokens are Fast.
        let fast: Vec<_> = terra.classes.iter().collect();
        assert_eq!(fast.len(), 1);
        assert!(fast[0].0.fast);
        assert_eq!(fast[0].1.input, 100);
    }

    /// #283: an unbilled refusal's row keeps its tokens and costs 0 in the
    /// keys report, live and through the legacy import.
    #[test]
    fn an_unbilled_refusal_is_stored_with_its_tokens_and_costs_nothing() {
        let at = UNIX_EPOCH + std::time::Duration::from_millis(1_000_000);
        let mut event = event_with_sub_usage(21);
        if let ActivityEvent::RequestFinished {
            sub_usage,
            price_class,
            ..
        } = &mut event
        {
            sub_usage.clear();
            *price_class = crate::pricing::PriceClass::UNBILLED;
        }
        crate::pricing::classify_finished(&mut event, at);
        let mut db = UsageDb::open_in_memory().expect("db");
        db.insert_many(&UsageRow::rows_from_event(&event, at))
            .expect("insert");
        let report = db
            .query(&UsageQuery::new(UsageWindow::All, 2_000_000))
            .expect("query");
        assert_eq!(cell(&report, "claude-opus-5-5").tokens_in, 100);
        let doc = usage_doc(
            report.clone(),
            &[],
            &HashMap::new(),
            UsageHealth::default(),
            0,
        );
        assert_eq!(doc.tenants[0].cost_usd, 0.0);
        let tmp = TempDir::new();
        let jsonl = tmp.path().join("activity.jsonl");
        let record = crate::tui::activity::PersistedRequest::from_event(&event, at).expect("rec");
        append(
            &jsonl,
            &(serde_json::to_string(&record).expect("line") + "\n"),
        );
        let mut fresh = UsageDb::open_in_memory().expect("db");
        fresh
            .import_activity_jsonl(&jsonl, len(&jsonl))
            .expect("import");
        assert_eq!(
            fresh
                .query(&UsageQuery::new(UsageWindow::All, 2_000_000))
                .expect("query"),
            report
        );
    }

    /// Items 6 and 7: the v4 class column stores the US-only and fast facts
    /// as JSON next to the older ones, a v4 row written before them still
    /// parses, and the report prices each row in its class.
    #[test]
    fn the_class_column_carries_us_inference_and_older_v4_rows_parse() {
        let class = crate::pricing::PriceClass {
            fast: true,
            us_inference: true,
            ..crate::pricing::PriceClass::STANDARD
        };
        assert_eq!(
            StoredPrice {
                class,
                ..Default::default()
            }
            .text()
            .unwrap(),
            r#"{"fast":true,"us_inference":true}"#
        );
        assert_eq!(
            StoredPrice::parse(r#"{"fast":true,"us_inference":true}"#)
                .unwrap()
                .class,
            class
        );
        assert_eq!(
            StoredPrice::parse(r#"{"fast":true}"#).unwrap().class,
            crate::pricing::PriceClass {
                fast: true,
                ..crate::pricing::PriceClass::STANDARD
            }
        );
        let at = UNIX_EPOCH + std::time::Duration::from_millis(1_000_000);
        let mut event = event_with_sub_usage(31);
        if let ActivityEvent::RequestFinished {
            sub_usage,
            fast,
            price_class,
            tokens,
            ..
        } = &mut event
        {
            sub_usage.clear();
            *fast = Some(true);
            *price_class = crate::pricing::PriceClass {
                us_inference: true,
                ..crate::pricing::PriceClass::STANDARD
            };
            *tokens = Some(TokenCounts {
                input: 1_000_000,
                ..Default::default()
            });
        }
        crate::pricing::classify_finished(&mut event, at);
        let mut db = UsageDb::open_in_memory().expect("db");
        db.insert_many(&UsageRow::rows_from_event(&event, at))
            .expect("insert");
        let report = db
            .query(&UsageQuery::new(UsageWindow::All, 2_000_000))
            .expect("query");
        let doc = usage_doc(report, &[], &HashMap::new(), UsageHealth::default(), 0);
        let got = doc.tenants[0].cost_usd;
        assert!((got - 4.0 * 2.0 * 1.1).abs() < 1e-9, "{got}");
    }
}
