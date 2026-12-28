//! Past-day backups of the keys-usage statistics (`usage.sqlite3`), the same
//! storage contract as raw-io and soma-work metrics: SQLite is the live
//! store, every finished local day is exported to a verified long-window
//! zstd jsonl file, and nothing is ever deleted.
//!
//! Layout: `<dir of usage.sqlite3>/usage-archive/usage-YYYY-MM-DD[.N].jsonl.zst`
//! plus a `.manifest.json` (rows, sha256 of the plain lines, fingerprint). A
//! day whose rows change after it was exported (late events, re-imports)
//! gets the next generation; earlier generations stay.
//!
//! The live database is only read, one short snapshot per day on the
//! `usage_ts_idx` range of that day, so no read transaction is held while a
//! day is compressed or verified and the metering writer is never starved.
//! A day with unchanged timestamps, count and coverage revision is skipped
//! using the timestamp index and a metadata lookup. A day exported in another
//! line format (an older binary) is exported again. One exporter at a time per directory
//! (`usage-archive/.lock`, also across processes during a rolling restart).

use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::raw_store::{day_key, sync_dir, StoreError};

const HOUR_MS: i64 = 3_600_000;
const DAY_MS: i64 = 86_400_000;
/// A day's guessed UTC bounds are widened by this much on both sides; the
/// exact local-day filter (`date(..., 'localtime')`) does the rest, so a DST
/// switch inside the day never drops or doubles a row.
const BRACKET_MS: i64 = 3 * HOUR_MS;

/// Sidecar of one `usage-DAY[.N].jsonl.zst`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UsageManifest {
    pub day: String,
    pub generation: u32,
    pub rows: u64,
    pub plain_bytes: u64,
    pub plain_sha256: String,
    pub archive_bytes: u64,
    /// Format, count, timestamp sum and maximum, plus the day's coverage
    /// revision after a metadata repair. Format 1 has no `v` prefix.
    #[serde(default)]
    pub fingerprint: String,
    pub zstd: String,
    pub created_ms: u64,
}

/// `<db dir>/usage-archive`.
pub fn archive_dir_for(db: &Path) -> PathBuf {
    db.parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("usage-archive")
}

fn name(day: &str, generation: u32, ext: &str) -> String {
    if generation == 0 {
        format!("usage-{day}.{ext}")
    } else {
        format!("usage-{day}.{generation}.{ext}")
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Latest manifest of `day` and the next free generation number. A data
/// file without a manifest (crash between the two renames) still occupies
/// its generation, so it is never overwritten; a manifest whose data file
/// is missing is not trusted, so that day is exported again.
fn latest(dir: &Path, day: &str) -> (Option<UsageManifest>, u32) {
    let mut generation = 0u32;
    let mut last = None;
    loop {
        let m = dir.join(name(day, generation, "manifest.json"));
        let z = dir.join(name(day, generation, "jsonl.zst"));
        if !m.exists() && !z.exists() {
            return (last, generation);
        }
        if let Some(parsed) = z
            .exists()
            .then(|| fs::read_to_string(&m).ok())
            .flatten()
            .and_then(|t| serde_json::from_str::<UsageManifest>(&t).ok())
        {
            last = Some(parsed);
        }
        generation += 1;
    }
}

/// Local day number (days since 1970-01-01 in the host's zone) of `ts_ms`.
fn local_day_number(ts_ms: i64) -> i64 {
    let at = UNIX_EPOCH + Duration::from_millis(u64::try_from(ts_ms).unwrap_or(0));
    let offset = crate::tui::format::local_offset_secs(at);
    (ts_ms.div_euclid(1000) + offset).div_euclid(86_400)
}

/// `[lo, hi)` epoch-ms range that contains every instant of local day `n`.
fn bracket(n: i64) -> (i64, i64) {
    let utc_midnight = n.saturating_mul(DAY_MS);
    let at = UNIX_EPOCH + Duration::from_millis(u64::try_from(utc_midnight).unwrap_or(0));
    let offset_ms = crate::tui::format::local_offset_secs(at) * 1000;
    let start = utc_midnight - offset_ms;
    (start - BRACKET_MS, start + DAY_MS + BRACKET_MS)
}

const DAY_FILTER: &str = "ts_ms >= ?1 AND ts_ms < ?2 \
     AND date(ts_ms / 1000, 'unixepoch', 'localtime') = ?3";

/// Export every local day before `today` whose rows differ from its latest
/// export. Returns `(day, generation, rows)` of each file written.
/// `Err(Busy)` = another exporter holds the directory, or `stop()` became
/// true (shutdown); days already published stay published.
pub fn export_usage_days(
    db: &Path,
    today: &str,
    stop: &dyn Fn() -> bool,
) -> Result<Vec<(String, u32, u64)>, StoreError> {
    let dir = archive_dir_for(db);
    fs::create_dir_all(&dir)?;
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(".lock"))?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => {
            return Err(StoreError::Busy("another usage exporter is running".into()))
        }
        Err(fs::TryLockError::Error(e)) => return Err(e.into()),
    }
    // Read-write open (never CREATE) + query_only: a read-only handle cannot
    // map the -shm of a WAL database the daemon does not have open.
    let conn = Connection::open_with_flags(
        db,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(Duration::from_secs(10))?;
    conn.pragma_update(None, "query_only", true)?;
    // Only a WAL database is read: there a reader never blocks a commit. In
    // rollback-journal mode even a short read can fail a writer that has no
    // busy timeout (an older daemon still draining), losing its batch. The
    // daemon switches the file to WAL when it opens it.
    let mode: String = conn.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
    if !mode.eq_ignore_ascii_case("wal") {
        return Err(StoreError::Busy(format!(
            "usage.sqlite3 is in {mode} mode, export waits for WAL"
        )));
    }
    // Columns a daemon adds when it migrates the store (#278): `requests` (0
    // on a sub-usage row, schema v2), `cache_creation_extended` and
    // `web_search_requests` (schema v3), `price_class` (schema v4). A store
    // it never migrated exports what every row of that schema is: one
    // request, no extended-TTL writes, no web searches, the standard class.
    let mut added = String::new();
    for (column, missing) in [
        ("requests", "1"),
        ("cache_creation_extended", "0"),
        ("web_search_requests", "0"),
        ("price_class", "''"),
    ] {
        let present: i64 = conn.query_row(
            "SELECT count(*) FROM pragma_table_info('usage') WHERE name = ?1",
            [column],
            |r| r.get(0),
        )?;
        let value = if present > 0 { column } else { missing };
        added.push_str(&format!(", '{column}', {value}"));
    }
    let first: Option<i64> = conn.query_row("SELECT min(ts_ms) FROM usage", [], |r| r.get(0))?;
    let Some(first) = first else {
        return Ok(Vec::new());
    };
    let mut written = Vec::new();
    let mut failures: Vec<String> = Vec::new();
    let mut n = local_day_number(first);
    loop {
        let day = day_key(n);
        if day.as_str() >= today {
            break;
        }
        if stop() {
            return Err(StoreError::Busy("shutdown".into()));
        }
        let (lo, hi) = bracket(n);
        match export_day(&conn, &dir, &day, lo, hi, &added, stop) {
            Ok(Some((generation, rows))) => written.push((day, generation, rows)),
            Ok(None) => {}
            Err(err @ StoreError::Busy(_)) => return Err(err),
            // One bad day must not stall the later ones; it is retried next
            // cycle (its rows are still in the live database).
            Err(err) => {
                tracing::warn!(%day, error = %err, "keys usage day export failed");
                failures.push(format!("{day}: {err}"));
            }
        }
        // Next day with any row: one index seek, so long idle gaps cost
        // nothing. Starts before this day's guessed end so the first rows
        // of the next day are never stepped over.
        let next: Option<i64> = conn
            .query_row(
                "SELECT ts_ms FROM usage WHERE ts_ms >= ?1 ORDER BY ts_ms LIMIT 1",
                [hi - 2 * BRACKET_MS],
                |r| r.get(0),
            )
            .optional()?;
        match next {
            Some(ts) => n = (n + 1).max(local_day_number(ts)),
            None => break,
        }
    }
    if failures.is_empty() {
        Ok(written)
    } else {
        Err(StoreError::Other(format!(
            "{} day(s) failed ({}); {} exported",
            failures.len(),
            failures.join("; "),
            written.len()
        )))
    }
}

/// Version of the exported line shape. Part of every fingerprint, so a day a
/// binary of another format exported (an older one, after a downgrade) never
/// matches and is exported again in this format. 2 (#278): lines carry
/// `requests`. 3 (#278, key-usage schema v3): lines also carry
/// `cache_creation_extended` and `web_search_requests`. 4 (#278, key-usage
/// schema v4): lines also carry `price_class` (`''` = standard). Format 1
/// fingerprints had no version prefix.
const EXPORT_FORMAT: u32 = 4;

/// `v<format>:count:sum(ts_ms - lo):max(ts_ms)` — offsets from `lo` keep the
/// sum far from i64 overflow.
fn fingerprint(count: i64, sum_off: i64, max_ts: i64) -> String {
    format!("v{EXPORT_FORMAT}:{count}:{sum_off}:{max_ts}")
}

/// Export one local day if its rows changed. `Ok(Some((generation, rows)))`
/// = a new file was published. `added` is the `json_object` tail of the
/// columns added after v1 (each the column, or its default on a store
/// without it).
fn export_day(
    conn: &Connection,
    dir: &Path,
    day: &str,
    lo: i64,
    hi: i64,
    added: &str,
    stop: &dyn Fn() -> bool,
) -> Result<Option<(u32, u64)>, StoreError> {
    let (last, generation) = latest(dir, day);
    // Read the repair revision, timestamp index and (if changed) rows from
    // one WAL snapshot. Release it before compression or filesystem writes.
    let tx = conn.unchecked_transaction()?;
    let (count, sum_off, max_ts): (i64, i64, i64) = tx.query_row(
        &format!(
            "SELECT count(*), coalesce(sum(ts_ms - ?1), 0), coalesce(max(ts_ms), 0) \
               FROM usage WHERE {DAY_FILTER}"
        ),
        rusqlite::params![lo, hi, day],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    if count == 0 {
        return Ok(None);
    }
    let mut read_fp = fingerprint(count, sum_off, max_ts);
    if tx.table_exists(None, "meta")? {
        let revision: Option<String> = tx
            .query_row(
                "SELECT v FROM meta WHERE k = ?1",
                [crate::key_usage::coverage_revision(day)],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(revision) = revision {
            read_fp.push_str(&format!(":r{revision}"));
        }
    }
    if last.as_ref().is_some_and(|m| m.fingerprint == read_fp) {
        return Ok(None);
    }
    let lines = read_day(&tx, lo, hi, day, added, stop)?;
    tx.commit()?;
    Ok(
        publish_day(dir, day, generation, last.as_ref(), &lines, read_fp, stop)?
            .map(|rows| (generation, rows)),
    )
}

/// One day's JSONL lines from the caller's fingerprint snapshot.
fn read_day(
    conn: &Connection,
    lo: i64,
    hi: i64,
    day: &str,
    added: &str,
    stop: &dyn Fn() -> bool,
) -> Result<Vec<String>, StoreError> {
    let mut stmt = conn.prepare(&format!(
        "SELECT json_object('event_key', event_key, 'ts_ms', ts_ms, 'tenant', tenant,
                            'grp', grp, 'model', model, 'status', status,
                            'tokens_in', tokens_in, 'tokens_out', tokens_out,
                            'cache_read', cache_read, 'cache_creation', cache_creation{added})
           FROM usage WHERE {DAY_FILTER} ORDER BY ts_ms, event_key"
    ))?;
    let mut rows = stmt.query(rusqlite::params![lo, hi, day])?;
    let mut lines = Vec::new();
    while let Some(row) = rows.next()? {
        lines.push(row.get::<_, String>(0)?);
        if lines.len().is_multiple_of(4096) && stop() {
            return Err(StoreError::Busy("shutdown".into()));
        }
    }
    Ok(lines)
}

/// Write, decode-verify and publish one day. `Ok(None)` = byte-identical to
/// its latest export (only the fingerprint was missing), nothing written.
fn publish_day(
    dir: &Path,
    day: &str,
    generation: u32,
    last: Option<&UsageManifest>,
    lines: &[String],
    fingerprint: String,
    stop: &dyn Fn() -> bool,
) -> Result<Option<u64>, StoreError> {
    let mut body = String::with_capacity(lines.iter().map(|l| l.len() + 1).sum());
    for l in lines {
        body.push_str(l);
        body.push('\n');
    }
    let sha = hex(&Sha256::digest(body.as_bytes()));
    if last.is_some_and(|m| m.plain_sha256 == sha) {
        return Ok(None);
    }
    if stop() {
        return Err(StoreError::Busy("shutdown".into()));
    }
    let path = dir.join(name(day, generation, "jsonl.zst"));
    let tmp = PathBuf::from(format!("{}.tmp", path.display()));
    {
        let mut enc = zstd::stream::write::Encoder::new(File::create(&tmp)?, 3)?;
        enc.long_distance_matching(true)?;
        enc.window_log(27)?;
        enc.include_checksum(true)?;
        enc.write_all(body.as_bytes())?;
        enc.finish()?.sync_all()?;
    }
    // Verify the file on disk before publishing it.
    let mut dec = zstd::stream::read::Decoder::new(File::open(&tmp)?)?;
    dec.window_log_max(31)?;
    let mut reader = BufReader::new(dec);
    let mut hasher = Sha256::new();
    let mut n = 0u64;
    let mut buf = Vec::new();
    loop {
        buf.clear();
        if reader.read_until(b'\n', &mut buf)? == 0 {
            break;
        }
        hasher.update(&buf);
        n += 1;
        if n.is_multiple_of(65_536) && stop() {
            // Our own unpublished temp file; the day is redone next cycle.
            let _ = fs::remove_file(&tmp);
            return Err(StoreError::Busy("shutdown".into()));
        }
    }
    if hex(&hasher.finalize()) != sha || n != lines.len() as u64 {
        // Our own unpublished temp file, not data: the rows are still in
        // the live database and the day is retried next cycle.
        let _ = fs::remove_file(&tmp);
        return Err(StoreError::Verify {
            day: day.to_string(),
            detail: "usage export did not round-trip".into(),
        });
    }
    fs::rename(&tmp, &path)?;
    // The data file is durable under its final name before any manifest
    // can claim it.
    sync_dir(Some(dir));
    let manifest = UsageManifest {
        day: day.to_string(),
        generation,
        rows: n,
        plain_bytes: body.len() as u64,
        plain_sha256: sha,
        archive_bytes: fs::metadata(&path)?.len(),
        fingerprint,
        zstd: "level 3, long window; decode: zstd -d --long=31".into(),
        created_ms: super::raw_io::now_ms(),
    };
    let final_manifest = dir.join(name(day, generation, "manifest.json"));
    let mtmp = PathBuf::from(format!("{}.tmp", final_manifest.display()));
    fs::write(&mtmp, serde_json::to_vec_pretty(&manifest)?)?;
    File::open(&mtmp)?.sync_all()?;
    fs::rename(&mtmp, final_manifest)?;
    sync_dir(Some(dir));
    Ok(Some(n))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proxy::raw_store::{count_lines_zst, day_of};

    fn db_with(rows: &[(&str, u64)]) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "llmux-usage-archive-{}-{}",
            std::process::id(),
            ulid::Ulid::new()
        ));
        fs::create_dir_all(&dir).expect("dir");
        let db = dir.join("usage.sqlite3");
        let c = Connection::open(&db).expect("open");
        c.execute_batch(
            "CREATE TABLE usage (event_key TEXT PRIMARY KEY, ts_ms INTEGER NOT NULL,
               tenant TEXT NOT NULL, grp TEXT, model TEXT, status INTEGER NOT NULL,
               tokens_in INTEGER NOT NULL DEFAULT 0, tokens_out INTEGER NOT NULL DEFAULT 0,
               cache_read INTEGER NOT NULL DEFAULT 0, cache_creation INTEGER NOT NULL DEFAULT 0);
             CREATE INDEX usage_ts_idx ON usage(ts_ms);
             PRAGMA journal_mode=WAL;",
        )
        .expect("schema");
        for (k, ts) in rows {
            c.execute(
                "INSERT INTO usage (event_key, ts_ms, tenant, grp, model, status, tokens_in)
                 VALUES (?1, ?2, 't', 'claude', 'm', 200, 5)",
                rusqlite::params![k, *ts as i64],
            )
            .expect("row");
        }
        (dir, db)
    }

    const DAY: u64 = 86_400_000;
    const T0: u64 = 1_793_070_000_000; // 2026-10-27T03:00Z
    const NEVER: &dyn Fn() -> bool = &|| false;

    #[test]
    fn past_days_are_exported_once_and_changes_get_a_new_generation() {
        let (dir, db) = db_with(&[
            ("a", T0),
            ("b", T0 + 1000),
            ("c", T0 + DAY),
            ("d", T0 + 3 * DAY),
        ]);
        let day0 = day_of(T0);
        let today = day_of(T0 + 3 * DAY);
        let out = export_usage_days(&db, &today, NEVER).expect("export");
        assert_eq!(out.len(), 2, "two finished days, today excluded");
        assert_eq!(out[0], (day0.clone(), 0, 2));
        assert!(
            export_usage_days(&db, &today, NEVER)
                .expect("again")
                .is_empty(),
            "unchanged"
        );
        // A late event for day 0: generation 1, generation 0 kept.
        let c = Connection::open(&db).expect("open");
        c.execute(
            "INSERT INTO usage (event_key, ts_ms, tenant, status) VALUES ('late', ?1, 't', 200)",
            [(T0 + 2000) as i64],
        )
        .expect("late");
        let out = export_usage_days(&db, &today, NEVER).expect("export");
        assert_eq!(out, vec![(day0.clone(), 1, 3)]);
        let ad = archive_dir_for(&db);
        assert!(ad.join(format!("usage-{day0}.jsonl.zst")).exists());
        assert_eq!(
            count_lines_zst(&ad.join(format!("usage-{day0}.1.jsonl.zst")), &|| false)
                .expect("count"),
            3
        );
        let _ = fs::remove_dir_all(dir);
    }

    fn archived_lines(path: &Path) -> Vec<serde_json::Value> {
        let mut dec =
            zstd::stream::read::Decoder::new(File::open(path).expect("archive")).expect("zstd");
        dec.window_log_max(31).expect("window");
        BufReader::new(dec)
            .lines()
            .map(|l| serde_json::from_str(&l.expect("line")).expect("json"))
            .collect()
    }

    #[test]
    fn v4_upgrade_republishes_only_the_day_whose_coverage_changed() {
        let (dir, db) = db_with(&[(&format!("{T0}:7"), T0), ("other", T0 + DAY)]);
        let mut store = crate::key_usage::UsageDb::open(&db).unwrap();
        Connection::open(&db)
            .unwrap()
            .execute(
                "UPDATE usage SET tokens_in=0, status=502 WHERE ts_ms=?1",
                [T0 as i64],
            )
            .unwrap();
        let today = day_of(T0 + 2 * DAY);
        let day = day_of(T0);
        assert_eq!(export_usage_days(&db, &today, NEVER).unwrap().len(), 2);
        let original = archive_dir_for(&db).join(name(&day, 0, "jsonl.zst"));
        let before = archived_lines(&original);
        assert_eq!(before[0]["price_class"], "");
        let log = dir.join("activity.jsonl");
        let record = serde_json::json!({"v":1, "ts_ms":T0, "id":7, "tenant":"t", "group":"claude",
            "model":"m", "method":"POST", "path":"/v1/messages", "status":502, "tokens":null});
        fs::write(&log, format!("{record}\n")).unwrap();
        assert_eq!(
            store
                .import_activity_jsonl(&log, u64::MAX)
                .unwrap()
                .duplicates,
            1
        );
        assert_eq!(
            export_usage_days(&db, &today, NEVER).unwrap(),
            [(day.clone(), 1, 1)]
        );
        assert_eq!(archived_lines(&original), before);
        let after = archived_lines(&archive_dir_for(&db).join(name(&day, 1, "jsonl.zst")));
        let facts: serde_json::Value =
            serde_json::from_str(after[0]["price_class"].as_str().unwrap()).unwrap();
        assert_eq!(
            facts["missing"],
            serde_json::json!({"input":true,"output":true})
        );
        assert!(export_usage_days(&db, &today, NEVER).unwrap().is_empty());
        drop(store);
        let _ = fs::remove_dir_all(dir);
    }

    /// #278: a sub-usage row (tokens under its own model, not a request)
    /// keeps that distinction in the day export; rows of a store that never
    /// had the column export as one request each.
    #[test]
    fn the_export_carries_the_request_count_of_each_row() {
        let (dir, db) = db_with(&[("a", T0), ("now", T0 + DAY)]);
        let day0 = day_of(T0);
        let today = day_of(T0 + DAY);
        export_usage_days(&db, &today, NEVER).expect("old schema exports");
        let ad = archive_dir_for(&db);
        let old = archived_lines(&ad.join(format!("usage-{day0}.jsonl.zst")));
        assert_eq!(old[0]["requests"], 1, "{old:?}");
        // The daemon's migration, then one sub-usage row on the same day.
        drop(crate::key_usage::UsageDb::open(&db).expect("migrate"));
        Connection::open(&db)
            .expect("open")
            .execute(
                "INSERT INTO usage (event_key, ts_ms, tenant, grp, model, status, tokens_in, requests)
                 VALUES ('a#sub0', ?1, 't', 'claude', 'advisor', 200, 9, 0)",
                [T0 as i64],
            )
            .expect("sub row");
        let out = export_usage_days(&db, &today, NEVER).expect("export");
        assert_eq!(out, vec![(day0.clone(), 1, 2)]);
        let lines = archived_lines(&ad.join(format!("usage-{day0}.1.jsonl.zst")));
        let by_key = |k: &str| {
            lines
                .iter()
                .find(|l| l["event_key"] == k)
                .cloned()
                .unwrap_or_else(|| panic!("no {k} in {lines:?}"))
        };
        assert_eq!(by_key("a")["requests"], 1);
        assert_eq!(by_key("a#sub0")["requests"], 0);
        assert_eq!(by_key("a#sub0")["model"], "advisor");
        let _ = fs::remove_dir_all(dir);
    }

    /// Upgrade → downgrade → re-upgrade: an older binary re-exports a day in
    /// its own format (no `requests`) under the same `count:sum:max`
    /// fingerprint. The current exporter must not take that export as its
    /// own — the export format version is part of the fingerprint, so the day
    /// is exported again, with `requests`.
    #[test]
    fn an_export_written_by_an_older_format_is_regenerated() {
        let (dir, db) = db_with(&[("a", T0), ("b", T0 + 1000), ("now", T0 + DAY)]);
        let day0 = day_of(T0);
        let today = day_of(T0 + DAY);
        drop(crate::key_usage::UsageDb::open(&db).expect("migrate"));
        assert_eq!(
            export_usage_days(&db, &today, NEVER).expect("upgrade export"),
            vec![(day0.clone(), 0, 2)]
        );
        // What a pre-#278 binary publishes for the same rows: its line shape
        // and its fingerprint.
        let (lo, hi) = bracket(local_day_number(T0 as i64));
        let conn = Connection::open(&db).expect("open");
        let mut stmt = conn
            .prepare(&format!(
                "SELECT json_object('event_key', event_key, 'ts_ms', ts_ms, 'tenant', tenant,
                            'grp', grp, 'model', model, 'status', status,
                            'tokens_in', tokens_in, 'tokens_out', tokens_out,
                            'cache_read', cache_read, 'cache_creation', cache_creation)
                   FROM usage WHERE {DAY_FILTER} ORDER BY ts_ms, event_key"
            ))
            .expect("old export sql");
        let old_lines: Vec<String> = stmt
            .query_map(rusqlite::params![lo, hi, day0], |r| r.get(0))
            .expect("rows")
            .collect::<Result<_, _>>()
            .expect("lines");
        let (count, sum_off, max_ts): (i64, i64, i64) = conn
            .query_row(
                &format!(
                    "SELECT count(*), coalesce(sum(ts_ms - ?1), 0), coalesce(max(ts_ms), 0)
                       FROM usage WHERE {DAY_FILTER}"
                ),
                rusqlite::params![lo, hi, day0],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .expect("fingerprint");
        let ad = archive_dir_for(&db);
        let (last, generation) = latest(&ad, &day0);
        assert_eq!(generation, 1);
        publish_day(
            &ad,
            &day0,
            1,
            last.as_ref(),
            &old_lines,
            format!("{count}:{sum_off}:{max_ts}"),
            NEVER,
        )
        .expect("old-style publish")
        .expect("published");
        // Re-upgrade: the old-format day is exported again, with `requests`.
        assert_eq!(
            export_usage_days(&db, &today, NEVER).expect("re-upgrade export"),
            vec![(day0.clone(), 2, 2)]
        );
        let lines = archived_lines(&ad.join(format!("usage-{day0}.2.jsonl.zst")));
        assert!(lines.iter().all(|l| l["requests"] == 1), "{lines:?}");
        // …and is then stable.
        assert!(export_usage_days(&db, &today, NEVER)
            .expect("again")
            .is_empty());
        let _ = fs::remove_dir_all(dir);
    }

    /// Key-usage schema v3 changed the line shape again: a day a v2-format
    /// binary exported (lines with `requests` but without the extended-TTL
    /// writes and web searches, fingerprint `v2:…`) is exported again in the
    /// current format, then stays put.
    #[test]
    fn a_format_2_export_is_regenerated_with_the_v3_columns() {
        let (dir, db) = db_with(&[("a", T0), ("now", T0 + DAY)]);
        let day0 = day_of(T0);
        let today = day_of(T0 + DAY);
        drop(crate::key_usage::UsageDb::open(&db).expect("migrate"));
        Connection::open(&db)
            .expect("open")
            .execute(
                "UPDATE usage SET cache_creation = 9, cache_creation_extended = 6,
                   web_search_requests = 2 WHERE event_key = 'a'",
                [],
            )
            .expect("split");
        // What a format-2 binary publishes for these rows.
        let (lo, hi) = bracket(local_day_number(T0 as i64));
        let conn = Connection::open(&db).expect("open");
        let line: String = conn
            .query_row(
                &format!(
                    "SELECT json_object('event_key', event_key, 'ts_ms', ts_ms, 'tenant', tenant,
                            'grp', grp, 'model', model, 'status', status,
                            'tokens_in', tokens_in, 'tokens_out', tokens_out,
                            'cache_read', cache_read, 'cache_creation', cache_creation,
                            'requests', requests)
                       FROM usage WHERE {DAY_FILTER}"
                ),
                rusqlite::params![lo, hi, day0],
                |r| r.get(0),
            )
            .expect("format-2 line");
        let (count, sum_off, max_ts): (i64, i64, i64) = conn
            .query_row(
                &format!(
                    "SELECT count(*), coalesce(sum(ts_ms - ?1), 0), coalesce(max(ts_ms), 0)
                       FROM usage WHERE {DAY_FILTER}"
                ),
                rusqlite::params![lo, hi, day0],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .expect("fingerprint");
        let ad = archive_dir_for(&db);
        fs::create_dir_all(&ad).expect("archive dir");
        publish_day(
            &ad,
            &day0,
            0,
            None,
            &[line],
            format!("v2:{count}:{sum_off}:{max_ts}"),
            NEVER,
        )
        .expect("format-2 publish")
        .expect("published");
        assert_eq!(
            export_usage_days(&db, &today, NEVER).expect("upgrade export"),
            vec![(day0.clone(), 1, 1)],
            "the format-2 day is exported again"
        );
        let lines = archived_lines(&ad.join(format!("usage-{day0}.1.jsonl.zst")));
        assert_eq!(lines[0]["cache_creation_extended"], 6, "{lines:?}");
        assert_eq!(lines[0]["web_search_requests"], 2);
        assert!(export_usage_days(&db, &today, NEVER)
            .expect("again")
            .is_empty());
        let _ = fs::remove_dir_all(dir);
    }

    /// #278 schema v3: the extended-TTL write subset and the web-search
    /// count are exported per row; a store without the columns exports 0.
    #[test]
    fn the_export_carries_the_extended_writes_and_web_searches() {
        let (dir, db) = db_with(&[("a", T0), ("now", T0 + DAY)]);
        let day0 = day_of(T0);
        let today = day_of(T0 + DAY);
        export_usage_days(&db, &today, NEVER).expect("old schema exports");
        let ad = archive_dir_for(&db);
        let old = archived_lines(&ad.join(format!("usage-{day0}.jsonl.zst")));
        assert_eq!(
            (
                &old[0]["cache_creation_extended"],
                &old[0]["web_search_requests"]
            ),
            (&serde_json::json!(0), &serde_json::json!(0)),
            "{old:?}"
        );
        drop(crate::key_usage::UsageDb::open(&db).expect("migrate"));
        Connection::open(&db)
            .expect("open")
            .execute(
                "INSERT INTO usage (event_key, ts_ms, tenant, grp, model, status, cache_creation,
                   cache_creation_extended, web_search_requests)
                 VALUES ('b', ?1, 't', 'claude', 'claude-opus-5-5', 200, 9, 6, 2)",
                [T0 as i64],
            )
            .expect("v3 row");
        export_usage_days(&db, &today, NEVER).expect("export");
        let lines = archived_lines(&ad.join(format!("usage-{day0}.1.jsonl.zst")));
        let b = lines
            .iter()
            .find(|l| l["event_key"] == "b")
            .unwrap_or_else(|| panic!("no b in {lines:?}"));
        assert_eq!(b["cache_creation_extended"], 6);
        assert_eq!(b["web_search_requests"], 2);
        let _ = fs::remove_dir_all(dir);
    }

    /// Key-usage schema v4 (#278) changed the line shape again: a day a
    /// format-3 binary exported (lines without `price_class`, fingerprint
    /// `v3:…`) is exported again in the current format, then stays put.
    #[test]
    fn a_format_3_export_is_regenerated_with_the_v4_column() {
        let (dir, db) = db_with(&[("a", T0), ("now", T0 + DAY)]);
        let day0 = day_of(T0);
        let today = day_of(T0 + DAY);
        drop(crate::key_usage::UsageDb::open(&db).expect("migrate"));
        Connection::open(&db)
            .expect("open")
            .execute(
                r#"UPDATE usage SET price_class = '{"fast":true}' WHERE event_key = 'a'"#,
                [],
            )
            .expect("class");
        // What a format-3 binary publishes for these rows.
        let (lo, hi) = bracket(local_day_number(T0 as i64));
        let conn = Connection::open(&db).expect("open");
        let line: String = conn
            .query_row(
                &format!(
                    "SELECT json_object('event_key', event_key, 'ts_ms', ts_ms, 'tenant', tenant,
                            'grp', grp, 'model', model, 'status', status,
                            'tokens_in', tokens_in, 'tokens_out', tokens_out,
                            'cache_read', cache_read, 'cache_creation', cache_creation,
                            'requests', requests, 'cache_creation_extended', cache_creation_extended,
                            'web_search_requests', web_search_requests)
                       FROM usage WHERE {DAY_FILTER}"
                ),
                rusqlite::params![lo, hi, day0],
                |r| r.get(0),
            )
            .expect("format-3 line");
        let (count, sum_off, max_ts): (i64, i64, i64) = conn
            .query_row(
                &format!(
                    "SELECT count(*), coalesce(sum(ts_ms - ?1), 0), coalesce(max(ts_ms), 0)
                       FROM usage WHERE {DAY_FILTER}"
                ),
                rusqlite::params![lo, hi, day0],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .expect("fingerprint");
        let ad = archive_dir_for(&db);
        fs::create_dir_all(&ad).expect("archive dir");
        publish_day(
            &ad,
            &day0,
            0,
            None,
            &[line],
            format!("v3:{count}:{sum_off}:{max_ts}"),
            NEVER,
        )
        .expect("format-3 publish")
        .expect("published");
        assert_eq!(
            export_usage_days(&db, &today, NEVER).expect("upgrade export"),
            vec![(day0.clone(), 1, 1)],
            "the format-3 day is exported again"
        );
        let lines = archived_lines(&ad.join(format!("usage-{day0}.1.jsonl.zst")));
        assert_eq!(lines[0]["price_class"], r#"{"fast":true}"#, "{lines:?}");
        assert!(export_usage_days(&db, &today, NEVER)
            .expect("again")
            .is_empty());
        let _ = fs::remove_dir_all(dir);
    }

    /// #278 schema v4: each row's price class is exported (`''` = the
    /// standard class); a store without the column exports `''`.
    #[test]
    fn the_export_carries_the_price_class() {
        let (dir, db) = db_with(&[("a", T0), ("now", T0 + DAY)]);
        let day0 = day_of(T0);
        let today = day_of(T0 + DAY);
        export_usage_days(&db, &today, NEVER).expect("old schema exports");
        let ad = archive_dir_for(&db);
        let old = archived_lines(&ad.join(format!("usage-{day0}.jsonl.zst")));
        assert_eq!(old[0]["price_class"], "", "{old:?}");
        drop(crate::key_usage::UsageDb::open(&db).expect("migrate"));
        Connection::open(&db)
            .expect("open")
            .execute(
                r#"INSERT INTO usage (event_key, ts_ms, tenant, grp, model, status, tokens_in, price_class)
                 VALUES ('b', ?1, 't', 'codex', 'gpt-6.1-terra', 200, 300000, '{"long_context":true}')"#,
                [T0 as i64],
            )
            .expect("v4 row");
        export_usage_days(&db, &today, NEVER).expect("export");
        let lines = archived_lines(&ad.join(format!("usage-{day0}.1.jsonl.zst")));
        let b = lines
            .iter()
            .find(|l| l["event_key"] == "b")
            .unwrap_or_else(|| panic!("no b in {lines:?}"));
        assert_eq!(b["price_class"], r#"{"long_context":true}"#);
        let _ = fs::remove_dir_all(dir);
    }

    /// Every row lands in exactly the local day `day_of` gives it, across
    /// midnights and an idle gap, and today stays live.
    #[test]
    fn rows_are_bucketed_by_local_day_across_midnights_and_gaps() {
        let mut rows = Vec::new();
        let mut ts = T0;
        while ts < T0 + 8 * DAY {
            rows.push((format!("k{ts}"), ts));
            ts += 37 * 60_000;
        }
        // The first and last minutes of every local day (the bands a
        // wrongly anchored window would drop).
        let first_day = local_day_number(T0 as i64);
        for n in first_day..first_day + 8 {
            let (lo, _) = bracket(n);
            let midnight = lo + BRACKET_MS; // local midnight of day n
            for (tag, at) in [
                ("open", midnight + 5 * 60_000),
                ("close", midnight + DAY_MS - 5 * 60_000),
            ] {
                let ts = u64::try_from(at).expect("positive");
                rows.push((format!("{tag}{n}"), ts));
            }
        }
        // Crosses the US DST end (2026-11-01); then idle days, one more
        // active day and "today".
        rows.push(("late1".into(), T0 + 14 * DAY));
        rows.push(("late2".into(), T0 + 14 * DAY + 60_000));
        rows.push(("now".into(), T0 + 16 * DAY));
        let refs: Vec<(&str, u64)> = rows.iter().map(|(k, t)| (k.as_str(), *t)).collect();
        let (dir, db) = db_with(&refs);
        let today = day_of(T0 + 16 * DAY);
        let mut expected = std::collections::BTreeMap::<String, u64>::new();
        for (_, t) in &rows {
            let d = day_of(*t);
            if d < today {
                *expected.entry(d).or_default() += 1;
            }
        }
        // The edge rows really sit at 00:05 / 23:55 local of distinct days.
        for (k, t) in &rows {
            if let Some(n) = k.strip_prefix("open").or_else(|| k.strip_prefix("close")) {
                let n: i64 = n.parse().expect("n");
                assert_eq!(day_of(*t), day_key(n), "{k}");
            }
        }
        let out = export_usage_days(&db, &today, NEVER).expect("export");
        let got: std::collections::BTreeMap<String, u64> =
            out.iter().map(|(d, _, n)| (d.clone(), *n)).collect();
        assert_eq!(got, expected);
        let ad = archive_dir_for(&db);
        for (d, n) in &expected {
            assert_eq!(
                count_lines_zst(&ad.join(format!("usage-{d}.jsonl.zst")), &|| false)
                    .expect("count"),
                *n
            );
            let m: UsageManifest = serde_json::from_slice(
                &fs::read(ad.join(format!("usage-{d}.manifest.json"))).expect("manifest"),
            )
            .expect("parse");
            assert_eq!(m.rows, *n);
        }
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_rollback_journal_database_is_never_read() {
        let (dir, db) = db_with(&[("a", T0)]);
        Connection::open(&db)
            .expect("open")
            .query_row("PRAGMA journal_mode=DELETE", [], |r| r.get::<_, String>(0))
            .expect("delete mode");
        let today = day_of(T0 + DAY);
        assert!(matches!(
            export_usage_days(&db, &today, NEVER),
            Err(StoreError::Busy(_))
        ));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_held_lock_defers_and_stop_cancels_without_partial_files() {
        let (dir, db) = db_with(&[("a", T0), ("b", T0 + DAY), ("c", T0 + 2 * DAY)]);
        let today = day_of(T0 + 2 * DAY);
        let ad = archive_dir_for(&db);
        fs::create_dir_all(&ad).expect("dir");
        let held = File::create(ad.join(".lock")).expect("lock file");
        held.lock().expect("hold");
        assert!(matches!(
            export_usage_days(&db, &today, NEVER),
            Err(StoreError::Busy(_))
        ));
        held.unlock().expect("release");
        assert!(matches!(
            export_usage_days(&db, &today, &|| true),
            Err(StoreError::Busy(_))
        ));
        let leftovers: Vec<_> = fs::read_dir(&ad)
            .expect("ls")
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n != ".lock")
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        assert_eq!(
            export_usage_days(&db, &today, NEVER).expect("export").len(),
            2
        );
        let _ = fs::remove_dir_all(dir);
    }

    /// A manifest whose data file is gone is not trusted: the day is
    /// exported again under the next generation.
    #[test]
    fn a_manifest_without_its_data_file_does_not_hide_the_day() {
        let (dir, db) = db_with(&[("a", T0), ("b", T0 + DAY)]);
        let day0 = day_of(T0);
        let today = day_of(T0 + DAY);
        assert_eq!(
            export_usage_days(&db, &today, NEVER).expect("export"),
            vec![(day0.clone(), 0, 1)]
        );
        let ad = archive_dir_for(&db);
        let moved = dir.join("moved-away.zst");
        fs::rename(ad.join(format!("usage-{day0}.jsonl.zst")), &moved).expect("move");
        assert_eq!(
            export_usage_days(&db, &today, NEVER).expect("again"),
            vec![(day0.clone(), 1, 1)]
        );
        let _ = fs::remove_dir_all(dir);
    }

    /// Shutdown requested once publication work has started: nothing
    /// half-written is left, and the next run completes the day.
    #[test]
    fn stop_during_publication_leaves_no_partial_file() {
        let (dir, db) = db_with(&[("a", T0), ("b", T0 + DAY)]);
        let today = day_of(T0 + DAY);
        let calls = std::sync::atomic::AtomicUsize::new(0);
        // Call 1 = the per-day check, call 2 = the pre-compression check.
        let stop = || calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) >= 1;
        assert!(matches!(
            export_usage_days(&db, &today, &stop),
            Err(StoreError::Busy(_))
        ));
        assert!(calls.load(std::sync::atomic::Ordering::SeqCst) >= 2);
        let ad = archive_dir_for(&db);
        let files: Vec<_> = fs::read_dir(&ad)
            .expect("ls")
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n != ".lock")
            .collect();
        assert!(files.is_empty(), "{files:?}");
        assert_eq!(
            export_usage_days(&db, &today, NEVER).expect("export").len(),
            1
        );
        let _ = fs::remove_dir_all(dir);
    }

    /// Real-data smoke run: `LLMUX_USAGE_DB=/path/to/copy.sqlite3 cargo test
    /// --lib usage_archive -- --ignored` (exports next to the copy).
    #[test]
    #[ignore = "needs LLMUX_USAGE_DB"]
    fn smoke_export_real_db() {
        let Some(db) = std::env::var_os("LLMUX_USAGE_DB") else {
            return;
        };
        let today = day_of(crate::proxy::raw_io::now_ms());
        let out = export_usage_days(Path::new(&db), &today, NEVER).expect("export");
        let rows: u64 = out.iter().map(|(_, _, n)| n).sum();
        println!("exported {} days, {rows} rows", out.len());
    }
}
