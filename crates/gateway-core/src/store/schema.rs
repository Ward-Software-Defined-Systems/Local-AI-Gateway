//! Schema versions and the migration runner.
//!
//! Each version is one SQL batch, applied inside an `IMMEDIATE` transaction so a second process opening
//! the same file waits for the write lock instead of failing a lock upgrade half-way; the version is
//! re-checked under the lock. Versions are additive: an older binary sharing the file keeps working,
//! because its own batches are no-ops and it names its columns. `schema_version` holds one row per
//! version applied. The pattern comes from the two monitors' `db.rs`.

use anyhow::{Context, Result};
use rusqlite::{Connection, TransactionBehavior};

/// Timestamps are unix milliseconds (`INTEGER`), ids UUIDv7 strings, timings milliseconds (`REAL`).
const V1: &str = r#"
CREATE TABLE IF NOT EXISTS schema_version (
    version INTEGER PRIMARY KEY,
    applied_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS sessions (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    started_at INTEGER NOT NULL,
    ended_at INTEGER,
    app_version TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS request_records (
    id TEXT PRIMARY KEY,
    session_id INTEGER NOT NULL REFERENCES sessions(id),
    backend TEXT NOT NULL,
    listener TEXT NOT NULL,
    kind TEXT NOT NULL,
    client_ip TEXT NOT NULL,
    user_agent TEXT,
    client_request_id TEXT,
    method TEXT NOT NULL,
    path TEXT NOT NULL,
    query TEXT,
    api_format TEXT NOT NULL,
    streamed INTEGER NOT NULL,
    model_requested TEXT,
    model_resolved TEXT,
    is_cloud INTEGER NOT NULL DEFAULT 0,
    started_at INTEGER NOT NULL,
    first_byte_at INTEGER,
    ended_at INTEGER NOT NULL,
    status INTEGER,
    outcome TEXT NOT NULL,
    failure_source TEXT,
    rejected_input_tokens INTEGER,
    rejected_context_length INTEGER,
    blocked_rule_id TEXT,
    error_summary TEXT,
    prompt_tokens INTEGER,
    gen_tokens INTEGER,
    tokens_estimated INTEGER NOT NULL DEFAULT 0,
    ttft_ms REAL,
    total_ms REAL NOT NULL,
    tokens_per_sec REAL,
    timings_estimated INTEGER NOT NULL DEFAULT 0,
    stop_reason TEXT,
    request_bytes INTEGER NOT NULL,
    response_bytes INTEGER NOT NULL,
    request_headers TEXT NOT NULL,
    response_headers TEXT NOT NULL,
    chunk_timeline TEXT,
    finding_count INTEGER NOT NULL DEFAULT 0,
    max_severity TEXT,
    hypothetical_cost TEXT
);
CREATE INDEX IF NOT EXISTS idx_req_started ON request_records(started_at DESC, id DESC);
CREATE INDEX IF NOT EXISTS idx_req_backend_started ON request_records(backend, started_at);
CREATE INDEX IF NOT EXISTS idx_req_model_started ON request_records(model_resolved, started_at);
CREATE INDEX IF NOT EXISTS idx_req_outcome ON request_records(outcome, started_at);
CREATE INDEX IF NOT EXISTS idx_req_cloud ON request_records(is_cloud, started_at) WHERE is_cloud = 1;
CREATE INDEX IF NOT EXISTS idx_req_format ON request_records(api_format, started_at);
CREATE INDEX IF NOT EXISTS idx_req_session ON request_records(session_id);

CREATE TABLE IF NOT EXISTS bodies (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    request_id TEXT NOT NULL REFERENCES request_records(id) ON DELETE CASCADE,
    direction TEXT NOT NULL,
    content_type TEXT,
    original_bytes INTEGER NOT NULL,
    stored_bytes INTEGER NOT NULL,
    truncated INTEGER NOT NULL,
    redacted INTEGER NOT NULL,
    is_text INTEGER NOT NULL,
    text TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    UNIQUE(request_id, direction)
);
CREATE INDEX IF NOT EXISTS idx_bodies_created ON bodies(created_at);

CREATE VIRTUAL TABLE IF NOT EXISTS bodies_fts USING fts5(text, content='bodies', content_rowid='id', tokenize='unicode61');
CREATE TRIGGER IF NOT EXISTS bodies_ai AFTER INSERT ON bodies BEGIN
    INSERT INTO bodies_fts(rowid, text) VALUES (new.id, new.text);
END;
CREATE TRIGGER IF NOT EXISTS bodies_ad AFTER DELETE ON bodies BEGIN
    INSERT INTO bodies_fts(bodies_fts, rowid, text) VALUES ('delete', old.id, old.text);
END;

CREATE TABLE IF NOT EXISTS findings (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    request_id TEXT NOT NULL REFERENCES request_records(id) ON DELETE CASCADE,
    direction TEXT NOT NULL,
    rule_id TEXT NOT NULL,
    category TEXT NOT NULL,
    severity TEXT NOT NULL,
    location TEXT NOT NULL,
    offset INTEGER,
    length INTEGER NOT NULL,
    fingerprint TEXT NOT NULL,
    preview TEXT NOT NULL,
    action TEXT NOT NULL,
    created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_findings_request ON findings(request_id);
CREATE INDEX IF NOT EXISTS idx_findings_created ON findings(created_at DESC);
CREATE INDEX IF NOT EXISTS idx_findings_rule ON findings(rule_id, created_at);

CREATE TABLE IF NOT EXISTS alerts (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    created_at INTEGER NOT NULL,
    kind TEXT NOT NULL,
    severity TEXT NOT NULL,
    title TEXT NOT NULL,
    detail TEXT NOT NULL,
    request_id TEXT,
    acknowledged_at INTEGER,
    delivered TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_alerts_created ON alerts(created_at DESC);
CREATE INDEX IF NOT EXISTS idx_alerts_unacked ON alerts(acknowledged_at) WHERE acknowledged_at IS NULL;

CREATE TABLE IF NOT EXISTS hardware_samples (
    at INTEGER PRIMARY KEY,
    system_cpu_pct REAL,
    mem_used INTEGER,
    mem_total INTEGER,
    mem_available INTEGER,
    lms_cpu_pct REAL,
    lms_rss INTEGER,
    lms_procs INTEGER,
    ollama_cpu_pct REAL,
    ollama_rss INTEGER,
    ollama_procs INTEGER,
    gpu_util_pct REAL,
    gpu_renderer_pct REAL,
    gpu_tiler_pct REAL,
    gpu_mem_used INTEGER,
    gpu_mem_alloc INTEGER,
    ane_power_mw REAL
);

CREATE TABLE IF NOT EXISTS hardware_rollups_1m (
    bucket INTEGER PRIMARY KEY,
    samples INTEGER NOT NULL,
    sum_cpu REAL NOT NULL, max_cpu REAL NOT NULL,
    sum_mem_used INTEGER NOT NULL, max_mem_used INTEGER NOT NULL,
    sum_mem_available INTEGER NOT NULL,
    mem_total INTEGER NOT NULL,
    sum_lms_cpu REAL NOT NULL, sum_lms_rss INTEGER NOT NULL,
    sum_ollama_cpu REAL NOT NULL, sum_ollama_rss INTEGER NOT NULL,
    n_gpu INTEGER NOT NULL, sum_gpu REAL NOT NULL, max_gpu REAL NOT NULL,
    n_gpu_mem INTEGER NOT NULL, sum_gpu_mem INTEGER NOT NULL, max_gpu_mem INTEGER NOT NULL,
    n_ane INTEGER NOT NULL, sum_ane REAL NOT NULL, max_ane REAL NOT NULL
);

CREATE TABLE IF NOT EXISTS request_rollups_hourly (
    bucket INTEGER NOT NULL,
    backend TEXT NOT NULL,
    model TEXT NOT NULL,
    is_cloud INTEGER NOT NULL,
    requests INTEGER NOT NULL,
    completed INTEGER NOT NULL,
    failed INTEGER NOT NULL,
    rejected INTEGER NOT NULL,
    blocked INTEGER NOT NULL,
    aborted INTEGER NOT NULL,
    prompt_tokens INTEGER NOT NULL,
    gen_tokens INTEGER NOT NULL,
    sum_ttft_ms REAL NOT NULL,
    ttft_count INTEGER NOT NULL,
    sum_total_ms REAL NOT NULL,
    sum_tps REAL NOT NULL,
    tps_count INTEGER NOT NULL,
    PRIMARY KEY (bucket, backend, model, is_cloud)
);

CREATE TABLE IF NOT EXISTS models_seen (
    backend TEXT NOT NULL,
    model_id TEXT NOT NULL,
    first_seen INTEGER NOT NULL,
    last_seen INTEGER NOT NULL,
    kind TEXT,
    compatibility_type TEXT,
    quantization TEXT,
    max_context_length INTEGER,
    is_cloud INTEGER NOT NULL,
    last_state TEXT NOT NULL,
    PRIMARY KEY (backend, model_id)
);
"#;

/// v2: the unified listener's routing decision and the real cost of requests to cloud providers.
const V2: &str = r#"
ALTER TABLE request_records ADD COLUMN actual_cost_usd REAL;
ALTER TABLE request_records ADD COLUMN routed_by TEXT;
"#;

/// v3: jobs. A request to an asynchronous API (Higgsfield) submits a job whose result arrives on a later
/// request; `job_id` is the provider's id for it, on the submission's row and on the rows of the calls
/// that ask about it, and `job_pending` marks a submission whose job has not been seen to finish.
const V3: &str = r#"
ALTER TABLE request_records ADD COLUMN job_id TEXT;
ALTER TABLE request_records ADD COLUMN job_pending INTEGER NOT NULL DEFAULT 0;
CREATE INDEX IF NOT EXISTS idx_req_job ON request_records(backend, job_id) WHERE job_id IS NOT NULL;
"#;

/// v4: the part a provider's cache took in a prompt. Those tokens are charged at rates of their own, so
/// without them a stored cost can be neither checked nor worked out again. NULL where the answer did not
/// say, and on every row from before: its cost is the prompt's at the input rate.
const V4: &str = r#"
ALTER TABLE request_records ADD COLUMN cache_read_tokens INTEGER;
ALTER TABLE request_records ADD COLUMN cache_write_tokens INTEGER;
ALTER TABLE request_records ADD COLUMN cache_write_long_tokens INTEGER;
"#;

/// Every version in order. A new version is a new entry; existing entries are frozen.
pub const MIGRATIONS: &[(u32, &str)] = &[(1, V1), (2, V2), (3, V3), (4, V4)];

pub const CURRENT_VERSION: u32 = 4;

/// Per-connection pragmas. `auto_vacuum` only takes effect on a database that has no tables yet, which
/// is exactly the first open; later it is a no-op. The pragmas run outside any transaction, as
/// `journal_mode` requires.
pub fn configure(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "PRAGMA auto_vacuum = INCREMENTAL;
         PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA busy_timeout = 5000;
         PRAGMA foreign_keys = ON;
         PRAGMA temp_store = MEMORY;",
    )
    .context("configure sqlite connection")?;
    Ok(())
}

/// Read-only connections need the pragmas that apply per connection; the file-level ones are set by the
/// writer.
pub fn configure_reader(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "PRAGMA busy_timeout = 5000;
         PRAGMA foreign_keys = ON;
         PRAGMA temp_store = MEMORY;",
    )
    .context("configure sqlite reader")?;
    Ok(())
}

pub fn current_version(conn: &Connection) -> Result<u32> {
    let has_table: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'schema_version'",
        [],
        |r| r.get(0),
    )?;
    if has_table == 0 {
        return Ok(0);
    }
    let version: i64 = conn.query_row(
        "SELECT COALESCE(MAX(version), 0) FROM schema_version",
        [],
        |r| r.get(0),
    )?;
    Ok(u32::try_from(version).unwrap_or(0))
}

/// Applies every version above the file's current one.
pub fn migrate(conn: &mut Connection) -> Result<()> {
    for (version, sql) in MIGRATIONS {
        if current_version(conn)? >= *version {
            continue;
        }
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("begin migration")?;
        // Another process may have migrated while this one waited for the lock.
        if current_version(&tx)? < *version {
            tx.execute_batch(sql)
                .with_context(|| format!("apply schema v{version}"))?;
            tx.execute(
                "INSERT OR IGNORE INTO schema_version (version, applied_at) VALUES (?1, ?2)",
                rusqlite::params![*version, chrono::Utc::now().timestamp_millis()],
            )?;
        }
        tx.commit().context("commit migration")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{open_writer_connection, temp_db_path};

    fn versions(conn: &Connection) -> Vec<i64> {
        let mut stmt = conn
            .prepare("SELECT version FROM schema_version ORDER BY version")
            .unwrap();
        stmt.query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    fn all_versions() -> Vec<i64> {
        (1..=CURRENT_VERSION).map(i64::from).collect()
    }

    fn has_column(conn: &Connection, table: &str, column: &str) -> bool {
        let mut stmt = conn
            .prepare(&format!("SELECT name FROM pragma_table_info('{table}')"))
            .unwrap();
        stmt.query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .map(Result::unwrap)
            .any(|c| c == column)
    }

    #[test]
    fn a_fresh_database_is_at_the_current_version_with_wal_and_fts() {
        let dir = tempfile::tempdir().unwrap();
        let path = temp_db_path(&dir);
        let conn = open_writer_connection(&path).unwrap();
        assert_eq!(versions(&conn), all_versions());
        let journal: String = conn
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(journal, "wal");
        let auto_vacuum: i64 = conn
            .query_row("PRAGMA auto_vacuum", [], |r| r.get(0))
            .unwrap();
        assert_eq!(auto_vacuum, 2, "incremental");
        let fts: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name = 'bodies_fts'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(fts, 1, "FTS5 is compiled into the bundled SQLite");
    }

    #[test]
    fn migrations_are_idempotent_and_a_second_open_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = temp_db_path(&dir);
        let first = open_writer_connection(&path).unwrap();
        let second = open_writer_connection(&path).unwrap();
        assert_eq!(versions(&first), versions(&second));
        assert_eq!(current_version(&second).unwrap(), CURRENT_VERSION);
        drop(first);
        let mut again = Connection::open(&path).unwrap();
        configure(&again).unwrap();
        migrate(&mut again).unwrap();
        assert_eq!(versions(&again), all_versions());
    }

    /// A file written by the first release (v1 only) gains the v2 columns and keeps its rows.
    #[test]
    fn a_v1_file_migrates_to_v2_and_old_rows_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = temp_db_path(&dir);
        let mut conn = Connection::open(&path).unwrap();
        configure(&conn).unwrap();
        conn.execute_batch(V1).unwrap();
        conn.execute(
            "INSERT INTO schema_version (version, applied_at) VALUES (1, 0)",
            [],
        )
        .unwrap();
        conn.execute_batch(
            "INSERT INTO sessions (id, started_at, app_version) VALUES (1, 0, '0.1.0');
             INSERT INTO request_records (id, session_id, backend, listener, kind, client_ip, method, path, api_format,
                streamed, is_cloud, started_at, ended_at, outcome, total_ms, request_bytes, response_bytes,
                request_headers, response_headers)
             VALUES ('r1', 1, 'ollama', 'l', 'http', 'c', 'POST', '/api/chat', 'ollama_native', 1, 0, 1, 2, 'completed',
                1.0, 0, 0, '[]', '[]');",
        )
        .unwrap();
        assert!(!has_column(&conn, "request_records", "routed_by"));
        assert_eq!(current_version(&conn).unwrap(), 1);
        migrate(&mut conn).unwrap();
        assert_eq!(versions(&conn), all_versions());
        assert!(has_column(&conn, "request_records", "actual_cost_usd"));
        assert!(has_column(&conn, "request_records", "routed_by"));
        let (cost, routed): (Option<f64>, Option<String>) = conn
            .query_row(
                "SELECT actual_cost_usd, routed_by FROM request_records WHERE id = 'r1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((cost, routed), (None, None));
    }

    /// A file from before jobs (v2) gains the two job columns and their index; its rows name no job and
    /// are not pending, and read back through the record mapping.
    #[test]
    fn a_v2_file_migrates_to_v3_and_old_rows_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = temp_db_path(&dir);
        let mut conn = Connection::open(&path).unwrap();
        configure(&conn).unwrap();
        conn.execute_batch(V1).unwrap();
        conn.execute_batch(V2).unwrap();
        conn.execute_batch(
            "INSERT INTO schema_version (version, applied_at) VALUES (1, 0), (2, 0);
             INSERT INTO sessions (id, started_at, app_version) VALUES (1, 0, '0.1.0');
             INSERT INTO request_records (id, session_id, backend, listener, kind, client_ip, method, path, api_format,
                streamed, is_cloud, started_at, ended_at, outcome, total_ms, request_bytes, response_bytes,
                request_headers, response_headers, actual_cost_usd, routed_by)
             VALUES ('018f6b0c-0000-7000-8000-000000000001', 1, 'gemini', 'l', 'http', 'c', 'POST',
                '/v1beta/interactions', 'gemini_interactions', 0, 1, 1, 2, 'completed', 1.0, 0, 0, '[]', '[]',
                0.07, 'prefix');",
        )
        .unwrap();
        assert!(!has_column(&conn, "request_records", "job_id"));
        assert_eq!(current_version(&conn).unwrap(), 2);
        migrate(&mut conn).unwrap();
        assert_eq!(versions(&conn), all_versions());
        assert!(has_column(&conn, "request_records", "job_id"));
        assert!(has_column(&conn, "request_records", "job_pending"));
        let index: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'idx_req_job'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(index, 1);
        let record = conn
            .query_row(
                &format!(
                    "SELECT {} FROM request_records",
                    crate::store::rows::RECORD_COLUMNS
                ),
                [],
                |row| crate::store::rows::map_record(row, true),
            )
            .unwrap();
        assert_eq!(record.job_id, None);
        assert!(!record.job_pending);
        assert_eq!(record.actual_cost_usd, Some(0.07));
        assert_eq!(record.routed_by.as_deref(), Some("prefix"));
    }

    /// A file from before the cache counts (v3) gains their columns; its rows keep the cost they were written
    /// with and say nothing of a cache. The file stays writable for the build that made it, which names its
    /// columns.
    #[test]
    fn a_v3_file_migrates_to_v4_and_old_rows_keep_their_cost() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = Connection::open(temp_db_path(&dir)).unwrap();
        configure(&conn).unwrap();
        for sql in [V1, V2, V3] {
            conn.execute_batch(sql).unwrap();
        }
        let insert = |conn: &Connection, id: &str| {
            conn.execute(
                "INSERT INTO request_records (id, session_id, backend, listener, kind, client_ip, method, path, api_format,
                    streamed, is_cloud, started_at, ended_at, outcome, total_ms, request_bytes, response_bytes,
                    request_headers, response_headers, prompt_tokens, gen_tokens, actual_cost_usd, job_pending)
                 VALUES (?1, 1, 'anthropic', 'l', 'http', 'c', 'POST', '/v1/messages', 'anthropic_messages', 1, 1, 1, 2,
                    'completed', 1.0, 0, 0, '[]', '[]', 15506, 6, 0.0015536, 0)",
                [id],
            )
            .unwrap();
        };
        conn.execute_batch(
            "INSERT INTO schema_version (version, applied_at) VALUES (1, 0), (2, 0), (3, 0);
             INSERT INTO sessions (id, started_at, app_version) VALUES (1, 0, '0.2.0');",
        )
        .unwrap();
        insert(&conn, "018f6b0c-0000-7000-8000-000000000001");
        assert!(!has_column(&conn, "request_records", "cache_read_tokens"));
        assert_eq!(current_version(&conn).unwrap(), 3);
        migrate(&mut conn).unwrap();
        assert_eq!(versions(&conn), all_versions());
        insert(&conn, "018f6b0c-0000-7000-8000-000000000002");
        let mut stmt = conn
            .prepare(&format!(
                "SELECT {} FROM request_records",
                crate::store::rows::RECORD_COLUMNS
            ))
            .unwrap();
        let records: Vec<_> = stmt
            .query_map([], |row| crate::store::rows::map_record(row, true))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(records.len(), 2);
        for record in records {
            assert_eq!(record.cache, crate::types::CacheTokens::default());
            assert_eq!(record.prompt_tokens, Some(15_506));
            assert_eq!(record.actual_cost_usd, Some(0.0015536));
        }
    }

    #[test]
    fn an_empty_file_reports_version_zero() {
        let dir = tempfile::tempdir().unwrap();
        let conn = Connection::open(temp_db_path(&dir)).unwrap();
        assert_eq!(current_version(&conn).unwrap(), 0);
    }
}
