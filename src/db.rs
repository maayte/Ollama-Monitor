use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use rusqlite::{Connection, params};
use serde::Serialize;
use tokio::sync::{mpsc, oneshot, watch};
use tracing::{info, warn};

/// Schema v1, frozen. Binaries from before v2 run exactly this on every open, then insert
/// version 1 if `schema_version` is empty; `migrates_v1_and_old_binary_keeps_working`
/// replays that. Later changes go in their own batch.
const V1_SQL: &str = "CREATE TABLE IF NOT EXISTS schema_version (version INTEGER PRIMARY KEY);
         CREATE TABLE IF NOT EXISTS sessions (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            started_at TEXT NOT NULL,
            ended_at TEXT
         );
         CREATE TABLE IF NOT EXISTS inference_records (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            session_id INTEGER NOT NULL,
            completed_at TEXT NOT NULL,
            model_id TEXT NOT NULL,
            prompt_tokens INTEGER NOT NULL,
            gen_tokens INTEGER NOT NULL,
            tokens_per_sec REAL NOT NULL,
            ttft_sec REAL NOT NULL,
            total_time_sec REAL NOT NULL,
            stop_reason TEXT NOT NULL,
            envelope TEXT NOT NULL,
            FOREIGN KEY (session_id) REFERENCES sessions(id)
         );
         CREATE INDEX IF NOT EXISTS idx_records_session ON inference_records(session_id);
         CREATE INDEX IF NOT EXISTS idx_records_model ON inference_records(model_id);";

/// Schema v2 adds `failed_requests`. It's all `IF NOT EXISTS` / `OR IGNORE`, so there's no
/// migration step, and a binary from before v2 keeps working on a v2 file: its `V1_SQL` is
/// all no-ops there, its version check finds a row, and it never touches the new table.
/// `schema_version` holds one row per version applied.
const V2_SQL: &str = "CREATE TABLE IF NOT EXISTS failed_requests (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            session_id INTEGER NOT NULL,
            failed_at TEXT NOT NULL,
            model_id TEXT,
            path TEXT NOT NULL,
            status INTEGER NOT NULL,
            source TEXT NOT NULL,
            FOREIGN KEY (session_id) REFERENCES sessions(id)
         );
         CREATE INDEX IF NOT EXISTS idx_failures_session ON failed_requests(session_id);
         INSERT OR IGNORE INTO schema_version (version) VALUES (1), (2);";

#[derive(Debug, Clone)]
pub struct InferenceRecord {
    pub session_id: i64,
    pub model_id: String,
    pub prompt_tokens: u64,
    pub gen_tokens: u64,
    pub tokens_per_sec: f64,
    pub ttft_sec: f64,
    pub total_time_sec: f64,
    pub stop_reason: String,
    pub completed_at: DateTime<Utc>,
    /// `parser::Envelope::as_str()`: "ollama-stream", "ollama-single", "openai-sse",
    /// "openai-single", or "openai-sse-approx" for estimated counts.
    pub envelope: String,
}

/// A tracked inference request whose response was a 4xx or 5xx. Metadata only: the error
/// body is a response body, so nothing reads or keeps it.
#[derive(Debug, Clone)]
pub struct FailedRequest {
    pub session_id: i64,
    pub failed_at: DateTime<Utc>,
    /// The request's `model`, from the body the proxy buffers on the OpenAI-compatible
    /// paths. `None` on the native paths, whose bodies stream through unread, and when the
    /// body couldn't be read.
    pub model_id: Option<String>,
    pub path: String,
    pub status: u16,
    pub source: FailureSource,
}

impl FailedRequest {
    /// `failed (HTTP 429)` for a status from Ollama, `proxy (HTTP 502)` for one the proxy
    /// produced itself: the feed's stop cell and the headless line.
    pub fn summary(&self) -> String {
        let label = match self.source {
            FailureSource::Ollama => "failed",
            FailureSource::Proxy => "proxy",
        };
        format!("{label} (HTTP {})", self.status)
    }
}

/// Who answered a failed request with its status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureSource {
    /// Ollama, or ollama.com behind a `:cloud` model.
    Ollama,
    /// The proxy itself: Ollama unreachable (502), a buffered body over the cap (413), an
    /// unreadable request body (400).
    Proxy,
}

impl FailureSource {
    /// Stored in `failed_requests.source`.
    pub fn as_str(self) -> &'static str {
        match self {
            FailureSource::Ollama => "ollama",
            FailureSource::Proxy => "proxy",
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct LifetimeTotals {
    pub session_count: u64,
    pub total_requests: u64,
    pub total_prompt_tokens: u64,
    pub total_gen_tokens: u64,
}

enum DbCmd {
    Persist(InferenceRecord),
    PersistFailure(FailedRequest),
    StartSession(oneshot::Sender<Result<i64>>),
    EndSession(i64, oneshot::Sender<Result<()>>),
}

#[derive(Clone)]
pub struct DbHandle {
    tx: mpsc::Sender<DbCmd>,
    db_path: PathBuf,
}

impl DbHandle {
    pub async fn persist(&self, record: InferenceRecord) -> Result<()> {
        self.tx
            .send(DbCmd::Persist(record))
            .await
            .map_err(|_| anyhow::anyhow!("db writer channel closed"))?;
        Ok(())
    }

    pub async fn persist_failure(&self, failure: FailedRequest) -> Result<()> {
        self.tx
            .send(DbCmd::PersistFailure(failure))
            .await
            .map_err(|_| anyhow::anyhow!("db writer channel closed"))?;
        Ok(())
    }

    pub async fn start_session(&self) -> Result<i64> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::StartSession(tx))
            .await
            .map_err(|_| anyhow::anyhow!("db writer channel closed"))?;
        rx.await?
    }

    pub async fn end_session(&self, session_id: i64) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::EndSession(session_id, tx))
            .await
            .map_err(|_| anyhow::anyhow!("db writer channel closed"))?;
        rx.await?
    }

    /// Open a second connection for read-only queries (lifetime totals, history, export).
    /// It's an ordinary read-write connection that only ever reads; the writer task stays
    /// the only writer.
    pub fn open_reader(&self) -> Result<Connection> {
        open_reader_path(&self.db_path)
    }
}

/// A read connection to a monitor database by path, for one-shot queries (history,
/// export) that arrive when no writer is handy.
pub fn open_reader_path(path: &Path) -> Result<Connection> {
    let conn =
        Connection::open(path).with_context(|| format!("open reader for {}", path.display()))?;
    conn.busy_timeout(std::time::Duration::from_millis(500))?;
    Ok(conn)
}

pub async fn open_and_spawn_writer(
    db_path: &Path,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Result<DbHandle> {
    let owned_path = db_path.to_path_buf();
    let conn = tokio::task::spawn_blocking({
        let path = owned_path.clone();
        move || open_and_migrate(&path)
    })
    .await??;

    let (tx, mut rx) = mpsc::channel::<DbCmd>(256);
    let writer_path = owned_path.clone();
    tokio::task::spawn_blocking(move || {
        let conn = conn;
        info!(db = %writer_path.display(), "db writer task started");
        while let Some(cmd) = rx.blocking_recv() {
            match cmd {
                DbCmd::Persist(rec) => {
                    if let Err(err) = insert_record(&conn, &rec) {
                        warn!(error = %err, "failed to insert inference record");
                    }
                }
                DbCmd::PersistFailure(failure) => {
                    if let Err(err) = insert_failure(&conn, &failure) {
                        warn!(error = %err, "failed to insert failed request");
                    }
                }
                DbCmd::StartSession(reply) => {
                    let _ = reply.send(insert_session(&conn));
                }
                DbCmd::EndSession(id, reply) => {
                    let _ = reply.send(close_session(&conn, id));
                }
            }
        }
        info!("db writer task exiting");
    });

    let handle = DbHandle {
        tx,
        db_path: owned_path,
    };

    // Drain the shutdown signal in the background so it isn't dropped before main
    // gets a chance to gracefully wind down. The writer task itself exits when the
    // mpsc sender is dropped.
    tokio::spawn(async move {
        let _ = shutdown_rx.changed().await;
    });

    Ok(handle)
}

pub fn lifetime_totals(reader: &Connection) -> Result<LifetimeTotals> {
    let mut stmt = reader.prepare(
        "SELECT (SELECT COUNT(*) FROM sessions), \
                COALESCE(COUNT(*), 0), COALESCE(SUM(prompt_tokens), 0), COALESCE(SUM(gen_tokens), 0) \
         FROM inference_records",
    )?;
    let totals = stmt.query_row([], |row| {
        Ok(LifetimeTotals {
            session_count: row.get::<_, i64>(0)? as u64,
            total_requests: row.get::<_, i64>(1)? as u64,
            total_prompt_tokens: row.get::<_, i64>(2)? as u64,
            total_gen_tokens: row.get::<_, i64>(3)? as u64,
        })
    })?;
    Ok(totals)
}

fn open_and_migrate(path: &Path) -> Result<Connection> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let conn = Connection::open(path).with_context(|| format!("open db {}", path.display()))?;
    conn.execute_batch(V1_SQL)?;
    conn.execute_batch(V2_SQL)?;
    Ok(conn)
}

fn insert_session(conn: &Connection) -> Result<i64> {
    let now = Utc::now().to_rfc3339();
    conn.execute(
        "INSERT INTO sessions (started_at) VALUES (?1)",
        params![now],
    )?;
    Ok(conn.last_insert_rowid())
}

fn close_session(conn: &Connection, id: i64) -> Result<()> {
    let now = Utc::now().to_rfc3339();
    let updated = conn.execute(
        "UPDATE sessions SET ended_at = ?1 WHERE id = ?2 AND ended_at IS NULL",
        params![now, id],
    )?;
    if updated == 0 {
        warn!(session_id = id, "no open session row to close");
    }
    Ok(())
}

fn insert_record(conn: &Connection, rec: &InferenceRecord) -> Result<()> {
    conn.execute(
        "INSERT INTO inference_records (
            session_id, completed_at, model_id, prompt_tokens, gen_tokens,
            tokens_per_sec, ttft_sec, total_time_sec, stop_reason, envelope
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            rec.session_id,
            rec.completed_at.to_rfc3339(),
            rec.model_id,
            rec.prompt_tokens as i64,
            rec.gen_tokens as i64,
            rec.tokens_per_sec,
            rec.ttft_sec,
            rec.total_time_sec,
            rec.stop_reason,
            rec.envelope,
        ],
    )?;
    Ok(())
}

fn insert_failure(conn: &Connection, failure: &FailedRequest) -> Result<()> {
    conn.execute(
        "INSERT INTO failed_requests (
            session_id, failed_at, model_id, path, status, source
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            failure.session_id,
            failure.failed_at.to_rfc3339(),
            failure.model_id,
            failure.path,
            failure.status,
            failure.source.as_str(),
        ],
    )?;
    Ok(())
}

/// One point on the history chart. `start_secs` is a Unix timestamp (bucket start, UTC)
/// so the front end can label it in the viewer's own timezone.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HistoryBucket {
    pub start_secs: i64,
    pub requests: u64,
    pub prompt_tokens: u64,
    pub gen_tokens: u64,
    pub mean_tps: f64,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ModelTotal {
    pub model_id: String,
    pub requests: u64,
    pub prompt_tokens: u64,
    pub gen_tokens: u64,
    pub mean_tps: f64,
    pub p95_tps: f64,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HistoryTotals {
    pub requests: u64,
    pub prompt_tokens: u64,
    pub gen_tokens: u64,
    pub mean_tps: f64,
    pub mean_ttft_sec: f64,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HistoryReport {
    pub buckets: Vec<HistoryBucket>,
    pub models: Vec<ModelTotal>,
    pub totals: HistoryTotals,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SessionRow {
    pub id: i64,
    pub started_at: String,
    pub ended_at: Option<String>,
    pub requests: u64,
    pub prompt_tokens: u64,
    pub gen_tokens: u64,
}

/// Aggregate every record at or after `since_secs` (Unix time) into fixed-width buckets.
/// The whole range is scanned once: heavy use for a month is tens of thousands of rows, and
/// the History view reloads on demand, not on the live tick.
pub fn history_report(
    reader: &Connection,
    since_secs: i64,
    bucket_secs: i64,
) -> Result<HistoryReport> {
    let since = DateTime::from_timestamp(since_secs, 0)
        .ok_or_else(|| anyhow::anyhow!("invalid since_secs {since_secs}"))?
        .to_rfc3339();
    let bucket_secs = bucket_secs.max(60);

    let mut stmt = reader.prepare(
        "SELECT completed_at, model_id, prompt_tokens, gen_tokens, tokens_per_sec, ttft_sec \
         FROM inference_records WHERE completed_at >= ?1 ORDER BY completed_at",
    )?;
    let mut rows = stmt.query(params![since])?;

    let mut buckets: BTreeMap<i64, HistoryBucket> = BTreeMap::new();
    let mut models: BTreeMap<String, (u64, u64, u64, Vec<f64>)> = BTreeMap::new();
    let mut totals = HistoryTotals {
        requests: 0,
        prompt_tokens: 0,
        gen_tokens: 0,
        mean_tps: 0.0,
        mean_ttft_sec: 0.0,
    };
    let mut all_tps: Vec<f64> = Vec::new();
    let mut ttft_sum = 0.0f64;

    while let Some(row) = rows.next()? {
        let completed_at: String = row.get(0)?;
        let model_id: String = row.get(1)?;
        let prompt_tokens: i64 = row.get(2)?;
        let gen_tokens: i64 = row.get(3)?;
        let tps: f64 = row.get(4)?;
        let ttft: f64 = row.get(5)?;

        let Ok(ts) = DateTime::parse_from_rfc3339(&completed_at) else {
            continue;
        };
        let secs = ts.timestamp();
        let start = secs.div_euclid(bucket_secs) * bucket_secs;

        let bucket = buckets.entry(start).or_insert(HistoryBucket {
            start_secs: start,
            requests: 0,
            prompt_tokens: 0,
            gen_tokens: 0,
            mean_tps: 0.0,
        });
        bucket.requests += 1;
        bucket.prompt_tokens += prompt_tokens.max(0) as u64;
        bucket.gen_tokens += gen_tokens.max(0) as u64;
        bucket.mean_tps += tps;

        let entry = models.entry(model_id).or_insert((0, 0, 0, Vec::new()));
        entry.0 += 1;
        entry.1 += prompt_tokens.max(0) as u64;
        entry.2 += gen_tokens.max(0) as u64;
        if tps.is_finite() && tps > 0.0 {
            entry.3.push(tps);
            all_tps.push(tps);
        }

        totals.requests += 1;
        totals.prompt_tokens += prompt_tokens.max(0) as u64;
        totals.gen_tokens += gen_tokens.max(0) as u64;
        ttft_sum += ttft.max(0.0);
    }

    // Buckets are summed above; turn the accumulated tok/s into a mean per bucket.
    let mut bucket_list: Vec<HistoryBucket> = buckets.into_values().collect();
    for bucket in &mut bucket_list {
        bucket.mean_tps = if bucket.requests > 0 {
            bucket.mean_tps / bucket.requests as f64
        } else {
            0.0
        };
    }

    let mut model_list: Vec<ModelTotal> = models
        .into_iter()
        .map(
            |(model_id, (requests, prompt_tokens, gen_tokens, mut tps))| {
                tps.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
                ModelTotal {
                    model_id,
                    requests,
                    prompt_tokens,
                    gen_tokens,
                    mean_tps: if tps.is_empty() {
                        0.0
                    } else {
                        tps.iter().sum::<f64>() / tps.len() as f64
                    },
                    p95_tps: percentile(&tps, 0.95),
                }
            },
        )
        .collect();
    model_list.sort_by_key(|m| std::cmp::Reverse(m.prompt_tokens + m.gen_tokens));

    if totals.requests > 0 {
        totals.mean_tps = all_tps.iter().sum::<f64>() / all_tps.len().max(1) as f64;
        totals.mean_ttft_sec = ttft_sum / totals.requests as f64;
    }

    Ok(HistoryReport {
        buckets: bucket_list,
        models: model_list,
        totals,
    })
}

/// Newest first. A session with no records still appears (left join).
pub fn recent_sessions(reader: &Connection, limit: u32) -> Result<Vec<SessionRow>> {
    let mut stmt = reader.prepare(
        "SELECT s.id, s.started_at, s.ended_at, \
                COUNT(r.id), COALESCE(SUM(r.prompt_tokens), 0), COALESCE(SUM(r.gen_tokens), 0) \
         FROM sessions s LEFT JOIN inference_records r ON r.session_id = s.id \
         GROUP BY s.id ORDER BY s.id DESC LIMIT ?1",
    )?;
    let rows = stmt.query_map(params![limit as i64], |row| {
        Ok(SessionRow {
            id: row.get(0)?,
            started_at: row.get(1)?,
            ended_at: row.get(2)?,
            requests: row.get::<_, i64>(3)? as u64,
            prompt_tokens: row.get::<_, i64>(4)? as u64,
            gen_tokens: row.get::<_, i64>(5)? as u64,
        })
    })?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

/// Write every inference record to `path` as CSV. Returns the row count written.
pub fn export_records_csv(reader: &Connection, path: &Path) -> Result<u64> {
    let mut stmt = reader.prepare(
        "SELECT completed_at, model_id, prompt_tokens, gen_tokens, tokens_per_sec, \
                ttft_sec, total_time_sec, stop_reason, envelope \
         FROM inference_records ORDER BY completed_at",
    )?;
    let mut rows = stmt.query([])?;
    let mut out = std::io::BufWriter::new(std::fs::File::create(path)?);
    writeln!(
        out,
        "completed_at,model_id,prompt_tokens,gen_tokens,tokens_per_sec,ttft_sec,total_time_sec,stop_reason,envelope"
    )?;
    let mut written = 0u64;
    while let Some(row) = rows.next()? {
        let completed_at: String = row.get(0)?;
        let model_id: String = row.get(1)?;
        let prompt_tokens: i64 = row.get(2)?;
        let gen_tokens: i64 = row.get(3)?;
        let tps: f64 = row.get(4)?;
        let ttft: f64 = row.get(5)?;
        let total: f64 = row.get(6)?;
        let stop: String = row.get(7)?;
        let envelope: String = row.get(8)?;
        writeln!(
            out,
            "{completed_at},{},{prompt_tokens},{gen_tokens},{tps:.4},{ttft:.4},{total:.4},{},{envelope}",
            csv_field(&model_id),
            csv_field(&stop),
        )?;
        written += 1;
    }
    out.flush()?;
    Ok(written)
}

/// Quote a field when it contains a comma, quote or newline (RFC 4180).
fn csv_field(value: &str) -> String {
    if value.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_string()
    }
}

/// The same nearest-rank percentile the rolling panels use (shared with `aggregate`).
pub(crate) fn percentile(sorted: &[f64], q: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() as f64 - 1.0) * q).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_db_path() -> PathBuf {
        // A counter, not the clock: macOS SystemTime only resolves microseconds, so
        // tests running in parallel could otherwise share (and clobber) one file.
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let p = std::env::temp_dir().join(format!(
            "ollama-monitor-test-{}-{}.db",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_file(&p);
        p
    }

    fn versions(conn: &Connection) -> Vec<i64> {
        let mut stmt = conn
            .prepare("SELECT version FROM schema_version ORDER BY version")
            .unwrap();
        stmt.query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    fn record(session_id: i64) -> InferenceRecord {
        InferenceRecord {
            session_id,
            model_id: "qwen3:14b".into(),
            prompt_tokens: 12,
            gen_tokens: 88,
            tokens_per_sec: 18.4,
            ttft_sec: 0.3,
            total_time_sec: 5.2,
            stop_reason: "stop".into(),
            completed_at: Utc::now(),
            envelope: "ollama-stream".into(),
        }
    }

    fn failure(session_id: i64, model_id: Option<&str>, status: u16) -> FailedRequest {
        FailedRequest {
            session_id,
            failed_at: Utc::now(),
            model_id: model_id.map(str::to_string),
            path: "/v1/chat/completions".into(),
            status,
            source: FailureSource::Ollama,
        }
    }

    /// What a binary from before v2 does on every open.
    fn open_as_v1_binary(path: &Path) -> Connection {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(V1_SQL).unwrap();
        let current: Option<i32> = conn
            .query_row("SELECT version FROM schema_version LIMIT 1", [], |r| {
                r.get(0)
            })
            .ok();
        if current.is_none() {
            conn.execute("INSERT INTO schema_version (version) VALUES (1)", [])
                .unwrap();
        }
        conn
    }

    #[test]
    fn schema_applies_idempotently() {
        let path = temp_db_path();
        let _ = open_and_migrate(&path).unwrap();
        let _ = open_and_migrate(&path).unwrap();
        let conn = Connection::open(&path).unwrap();
        assert_eq!(versions(&conn), [1, 2]);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn fresh_db_is_v2() {
        let path = temp_db_path();
        let conn = open_and_migrate(&path).unwrap();
        assert_eq!(versions(&conn), [1, 2]);
        let failures: i64 = conn
            .query_row("SELECT COUNT(*) FROM failed_requests", [], |r| r.get(0))
            .unwrap();
        assert_eq!(failures, 0);
        let _ = std::fs::remove_file(&path);
    }

    /// A monitor built before v2 can be running against the same file while a newer one
    /// adds `failed_requests`, and it has to keep working.
    #[test]
    fn migrates_v1_and_old_binary_keeps_working() {
        let path = temp_db_path();
        let old = open_as_v1_binary(&path);
        let session_id = insert_session(&old).unwrap();
        insert_record(&old, &record(session_id)).unwrap();
        assert_eq!(versions(&old), [1]);

        let new = open_and_migrate(&path).unwrap();
        assert_eq!(versions(&new), [1, 2]);

        // The old connection stays open across the upgrade and keeps inserting, and its
        // setup is a no-op when it starts again.
        insert_record(&old, &record(session_id)).unwrap();
        let reopened = open_as_v1_binary(&path);
        assert_eq!(versions(&reopened), [1, 2]);
        assert_eq!(lifetime_totals(&new).unwrap().total_requests, 2);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn writer_persists_failures() {
        let path = temp_db_path();
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        let db = open_and_spawn_writer(&path, shutdown_rx).await.unwrap();
        let session_id = db.start_session().await.unwrap();
        db.persist_failure(failure(session_id, Some("deepseek-v4-pro:cloud"), 429))
            .await
            .unwrap();
        db.persist_failure(FailedRequest {
            source: FailureSource::Proxy,
            ..failure(session_id, None, 502)
        })
        .await
        .unwrap();
        // The writer takes commands in order, so this reply means both inserts have run.
        db.end_session(session_id).await.unwrap();

        let conn = Connection::open(&path).unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT session_id, model_id, path, status, source
                 FROM failed_requests ORDER BY id",
            )
            .unwrap();
        let rows: Vec<(i64, Option<String>, String, i64, String)> = stmt
            .query_map([], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })
            .unwrap()
            .map(Result::unwrap)
            .collect();
        let v1 = "/v1/chat/completions".to_string();
        assert_eq!(
            rows,
            [
                (
                    session_id,
                    Some("deepseek-v4-pro:cloud".to_string()),
                    v1.clone(),
                    429,
                    "ollama".to_string()
                ),
                (session_id, None, v1, 502, "proxy".to_string()),
            ]
        );
        // Nothing ran, so a failed request isn't counted as one.
        assert_eq!(lifetime_totals(&conn).unwrap().total_requests, 0);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn failure_summary_names_who_answered() {
        let from_ollama = failure(1, None, 429);
        assert_eq!(from_ollama.summary(), "failed (HTTP 429)");
        let from_proxy = FailedRequest {
            source: FailureSource::Proxy,
            ..failure(1, None, 502)
        };
        assert_eq!(from_proxy.summary(), "proxy (HTTP 502)");
    }

    #[test]
    fn insert_and_aggregate() {
        let path = temp_db_path();
        let conn = open_and_migrate(&path).unwrap();
        let session_id = insert_session(&conn).unwrap();
        let rec = record(session_id);
        insert_record(&conn, &rec).unwrap();
        insert_record(&conn, &rec).unwrap();
        let totals = lifetime_totals(&conn).unwrap();
        assert_eq!(totals.session_count, 1);
        assert_eq!(totals.total_requests, 2);
        assert_eq!(totals.total_prompt_tokens, 24);
        assert_eq!(totals.total_gen_tokens, 176);
        close_session(&conn, session_id).unwrap();
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn lifetime_counts_sessions_without_records() {
        let path = temp_db_path();
        let conn = open_and_migrate(&path).unwrap();
        for _ in 0..3 {
            insert_session(&conn).unwrap();
        }
        let totals = lifetime_totals(&conn).unwrap();
        assert_eq!(totals.session_count, 3);
        assert_eq!(totals.total_requests, 0);
        assert_eq!(totals.total_prompt_tokens, 0);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn history_report_buckets_and_ranks_models() {
        let path = temp_db_path();
        let conn = open_and_migrate(&path).unwrap();
        use chrono::Timelike;
        let session_id = insert_session(&conn).unwrap();
        // Anchored to a whole hour so both recent records land in one bucket no matter
        // when the test runs.
        let hour = (Utc::now() - chrono::Duration::days(1))
            .with_minute(0)
            .unwrap()
            .with_second(0)
            .unwrap()
            .with_nanosecond(0)
            .unwrap();

        let mut a = record(session_id);
        a.completed_at = hour + chrono::Duration::minutes(5);
        a.model_id = "alpha".into();
        a.prompt_tokens = 100;
        a.gen_tokens = 200;
        a.tokens_per_sec = 10.0;
        let mut b = record(session_id);
        b.completed_at = hour + chrono::Duration::minutes(10);
        b.model_id = "beta".into();
        b.prompt_tokens = 1000;
        b.gen_tokens = 2000;
        b.tokens_per_sec = 30.0;
        let mut c = record(session_id);
        c.completed_at = hour - chrono::Duration::days(2);
        c.model_id = "alpha".into();
        c.prompt_tokens = 1;
        c.gen_tokens = 2;
        c.tokens_per_sec = 20.0;
        for rec in [&a, &b, &c] {
            insert_record(&conn, rec).unwrap();
        }

        let since = (hour - chrono::Duration::hours(1)).timestamp();
        let report = history_report(&conn, since, 3600).unwrap();
        assert_eq!(report.buckets.len(), 1, "both recent records share an hour");
        assert_eq!(report.buckets[0].requests, 2);
        assert_eq!(report.buckets[0].prompt_tokens, 1100);
        assert_eq!(report.buckets[0].gen_tokens, 2200);
        assert!((report.buckets[0].mean_tps - 20.0).abs() < 1e-9);

        assert_eq!(report.models.len(), 2);
        // Sorted by tokens: beta (3000) before alpha (1100).
        assert_eq!(report.models[0].model_id, "beta");
        assert_eq!(report.models[0].requests, 1);
        assert_eq!(report.models[1].model_id, "alpha");

        // A range that includes the old record gets two buckets, two days apart.
        let report = history_report(&conn, 0, 86_400).unwrap();
        assert_eq!(report.totals.requests, 3);
        assert_eq!(
            report
                .models
                .iter()
                .find(|m| m.model_id == "alpha")
                .unwrap()
                .requests,
            2
        );
        assert_eq!(report.buckets.len(), 2);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn export_csv_writes_all_records() {
        let path = temp_db_path();
        let conn = open_and_migrate(&path).unwrap();
        let session_id = insert_session(&conn).unwrap();
        let mut rec = record(session_id);
        rec.model_id = "qwen3:14b,\"turbo\"".into();
        rec.stop_reason = "stop".into();
        insert_record(&conn, &rec).unwrap();

        let csv_path = path.with_extension("csv");
        let written = export_records_csv(&conn, &csv_path).unwrap();
        assert_eq!(written, 1);
        let text = std::fs::read_to_string(&csv_path).unwrap();
        let mut lines = text.lines();
        assert!(lines.next().unwrap().starts_with("completed_at,model_id,"));
        let row = lines.next().unwrap();
        assert!(
            row.contains("\"qwen3:14b,\"\"turbo\"\"\""),
            "quoted field: {row}"
        );
        assert!(row.ends_with(",ollama-stream"));

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&csv_path);
    }

    #[test]
    fn recent_sessions_counts_records() {
        let path = temp_db_path();
        let conn = open_and_migrate(&path).unwrap();
        let first = insert_session(&conn).unwrap();
        let second = insert_session(&conn).unwrap();
        insert_record(&conn, &record(first)).unwrap();
        insert_record(&conn, &record(second)).unwrap();
        insert_record(&conn, &record(second)).unwrap();

        let sessions = recent_sessions(&conn, 10).unwrap();
        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0].id, second, "newest first");
        assert_eq!(sessions[0].requests, 2);
        assert_eq!(sessions[1].id, first);
        assert_eq!(sessions[1].requests, 1);
        assert_eq!(sessions[1].gen_tokens, 88);

        let _ = std::fs::remove_file(&path);
    }
}
