//! The database: schema, opening, writing rows, session bookkeeping.

use std::fmt::Write as _;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::Instant;
use rusqlite::{Connection, OptionalExtension, params};
use crate::obs::Obs;
use crate::time::now_ns;

pub const SCHEMA_VERSION: i64 = 1;
pub const SCHEMA_V1: &str = "
CREATE TABLE IF NOT EXISTS sessions(
  id INTEGER PRIMARY KEY,
  started_at_unix_ns INTEGER NOT NULL,
  ended_at_unix_ns INTEGER,
  schema_version INTEGER NOT NULL,
  dropped_samples INTEGER NOT NULL DEFAULT 0,
  inserted_samples INTEGER NOT NULL DEFAULT 0,
  metrics_count INTEGER NOT NULL DEFAULT 0,
  events_count INTEGER NOT NULL DEFAULT 0);
CREATE TABLE IF NOT EXISTS metrics(
  id INTEGER PRIMARY KEY,
  session_id INTEGER NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  elapsed_ns INTEGER NOT NULL, wall_unix_ns INTEGER NOT NULL,
  metric TEXT NOT NULL, value REAL, unit TEXT NOT NULL DEFAULT '',
  quality TEXT NOT NULL DEFAULT 'ok', labels TEXT NOT NULL DEFAULT '');
CREATE TABLE IF NOT EXISTS events(
  id INTEGER PRIMARY KEY,
  session_id INTEGER NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  elapsed_ns INTEGER NOT NULL, wall_unix_ns INTEGER NOT NULL,
  kind TEXT NOT NULL, source TEXT NOT NULL, payload TEXT NOT NULL DEFAULT '');
CREATE INDEX IF NOT EXISTS idx_m ON metrics(session_id,metric,elapsed_ns);
CREATE INDEX IF NOT EXISTS idx_e ON events(session_id,elapsed_ns);
CREATE INDEX IF NOT EXISTS idx_m_time ON metrics(session_id,elapsed_ns);
-- Only bad readings, so it stays tiny. The full (session_id,metric,quality)
-- index it replaces was a fifth of the database.
CREATE INDEX IF NOT EXISTS idx_m_bad ON metrics(session_id,metric) WHERE quality<>'ok';
DROP INDEX IF EXISTS idx_m_quality;
";
/// None when neither XDG_DATA_HOME nor HOME gives an absolute base: a relative
/// DB path would silently record into the current directory.
pub fn default_db() -> Option<PathBuf> {
    // The XDG spec says to ignore an empty or relative XDG_DATA_HOME.
    let xdg = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).filter(|p| p.is_absolute());
    let base = xdg.or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".local/share")))?;
    base.is_absolute().then(|| base.join("echest").join("echest.db"))
}
/// Create `dir` as 0700 if it is missing; true when this call created it.
/// Missing parents get the normal umask, they are not ours to lock down.
pub fn create_private_dir(dir: &Path) -> std::io::Result<bool> {
    if let Some(parent) = dir.parent().filter(|p| !p.as_os_str().is_empty()) { std::fs::create_dir_all(parent)?; }
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => Ok(true),
        Err(_) if dir.is_dir() => Ok(false),
        Err(e) => Err(e),
    }
}
/// Create a missing database file as 0600 before SQLite opens it: SQLite uses
/// the umask, which would leave it readable until the chmod that follows.
pub fn create_private_file(path: &Path) -> std::io::Result<()> {
    match std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path) {
        Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => Err(e),
        _ => Ok(()),
    }
}
/// Open for writing: create if missing, keep it private, bring the schema up to date.
pub fn open_db(path: &Path) -> Result<Connection, Box<dyn std::error::Error>> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        let created = create_private_dir(dir)?;
        if !created && std::fs::metadata(dir).map(|m| m.permissions().mode() & 0o077 != 0).unwrap_or(false) {
            // Not ours to chmod, but the user must know incident data is exposed.
            log_err!("warning: {} is accessible by other users; chmod 700 it to keep incident data private", dir.display());
        }
    }
    create_private_file(path)?;
    let conn = Connection::open(path)?;
    // busy_timeout first: the WAL switch and schema DDL below must wait for a
    // concurrent recorder/prune instead of failing instantly with SQLITE_BUSY.
    conn.execute_batch("PRAGMA busy_timeout=5000;")?;
    if path.is_file() {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("cannot restrict {} to 0600: {e}", path.display()))?;
    }
    let v: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if v > SCHEMA_VERSION { return Err(format!("unsupported schema version {v}").into()); }
    conn.pragma_update(None, "journal_mode", "WAL")?;
    // WAL + NORMAL: a process crash (SIGKILL, panic) keeps every committed
    // transaction; only a power loss can drop the last commits. Writes are
    // batched ~1/s, so FULL's per-commit fsync bought little but cost a lot.
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.execute_batch(SCHEMA_V1)?; // IF NOT EXISTS: also adds new indexes to old DBs
    // Repair drift instead of trusting user_version alone: an old or partial
    // DB can exist while user_version is still 0.
    ensure_column(&conn, "sessions", "dropped_samples", "INTEGER NOT NULL DEFAULT 0")?;
    ensure_column(&conn, "sessions", "inserted_samples", "INTEGER NOT NULL DEFAULT 0")?;
    ensure_column(&conn, "sessions", "metrics_count", "INTEGER NOT NULL DEFAULT 0")?;
    ensure_column(&conn, "sessions", "events_count", "INTEGER NOT NULL DEFAULT 0")?;
    // One-time backfill for DBs written before the split was persisted: status
    // reads it instead of counting all history on every call. Matches 0 rows
    // after the first run.
    conn.execute("UPDATE sessions SET
        metrics_count=(SELECT COUNT(*) FROM metrics WHERE session_id=sessions.id),
        events_count=(SELECT COUNT(*) FROM events WHERE session_id=sessions.id)
        WHERE ended_at_unix_ns IS NOT NULL AND metrics_count=0 AND events_count=0 AND inserted_samples>0", [])?;
    conn.execute_batch("PRAGMA foreign_keys=ON;")?;
    if v < SCHEMA_VERSION { conn.pragma_update(None, "user_version", SCHEMA_VERSION)?; }
    Ok(conn)
}
/// Add a column only if missing (idempotent, transactional migration step).
fn ensure_column(conn: &Connection, table: &str, column: &str, decl: &str) -> rusqlite::Result<()> {
    let exists: i64 = conn.query_row(&format!("SELECT COUNT(*) FROM pragma_table_info('{table}') WHERE name=?1"), params![column], |r| r.get(0))?;
    if exists == 0 { conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} {decl};"))?; }
    Ok(())
}
/// Query commands must not mutate the DB (no DDL/pragmas, no file creation):
/// a missing DB is an error here, unlike open_db which initializes it.
pub fn open_db_readonly(path: &Path) -> Result<Connection, Box<dyn std::error::Error>> {
    if !path.is_file() {
        return Err(format!("database not found: {}", path.display()).into());
    }
    let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| format!("cannot open database {} read-only ({e}); if this is a WAL copy without its -shm file on read-only media, copy db+wal+shm to a writable directory first", path.display()))?;
    conn.execute_batch("PRAGMA busy_timeout=5000;")?;
    let v: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if v > 1 { return Err(format!("database schema version {v} is newer than supported (1); upgrade echest").into()); }
    Ok(conn)
}
/// 100 rows x 8 columns stays far below SQLITE_MAX_VARIABLE_NUMBER.
const INSERT_CHUNK: usize = 100;
/// "(?1,?2),(?3,?4)": placeholders for `n` rows of `cols` columns.
fn value_groups(n: usize, cols: usize) -> String {
    let mut sql = String::with_capacity(n * (cols * 3 + 3));
    for i in 0..n {
        if i > 0 { sql.push(','); }
        sql.push('(');
        for c in 0..cols {
            if c > 0 { sql.push(','); }
            let _ = write!(sql, "?{}", i * cols + c + 1);
        }
        sql.push(')');
    }
    sql
}
fn insert_metrics(tx: &rusqlite::Transaction, session: i64, wall_origin: i64, rows: &[(i64, Obs)]) -> rusqlite::Result<usize> {
    let selected: Vec<(i64, &Obs)> = rows.iter().filter_map(|(e, r)| matches!(r, Obs::Metric { .. }).then_some((*e, r))).collect();
    let mut n = 0;
    for chunk in selected.chunks(INSERT_CHUNK) {
        let mut sql = String::from("INSERT INTO metrics(session_id,elapsed_ns,wall_unix_ns,metric,value,unit,quality,labels) VALUES ");
        sql.push_str(&value_groups(chunk.len(), 8));
        let mut st = tx.prepare_cached(&sql)?; // almost every chunk is a full one
        // Keep the borrowed metric names alive for the whole batch: &Cow is not
        // ToSql, but &&str is, and these refs outlive execute().
        let mut metric_refs: Vec<&str> = Vec::with_capacity(chunk.len());
        for (_, r) in chunk {
            if let Obs::Metric { metric, .. } = *r { metric_refs.push(metric.as_ref()); }
        }
        let walls: Vec<i64> = chunk.iter().map(|(elapsed, _)| wall_origin + elapsed).collect();
        let mut vals: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(chunk.len() * 8);
        let mut mi = 0;
        for (elapsed, r) in chunk {
            if let Obs::Metric { value, unit, quality, labels, .. } = *r {
                vals.push(&session); vals.push(elapsed); vals.push(&walls[mi]);
                vals.push(&metric_refs[mi]); mi += 1;
                vals.push(value); vals.push(unit); vals.push(quality); vals.push(labels);
            }
        }
        st.execute(rusqlite::params_from_iter(vals))?;
        n += chunk.len();
    }
    Ok(n)
}
fn insert_events(tx: &rusqlite::Transaction, session: i64, wall_origin: i64, rows: &[(i64, Obs)]) -> rusqlite::Result<usize> {
    let selected: Vec<(i64, &Obs)> = rows.iter().filter_map(|(e, r)| matches!(r, Obs::Event { .. }).then_some((*e, r))).collect();
    let mut n = 0;
    for chunk in selected.chunks(INSERT_CHUNK) {
        let mut sql = String::from("INSERT INTO events(session_id,elapsed_ns,wall_unix_ns,kind,source,payload) VALUES ");
        sql.push_str(&value_groups(chunk.len(), 6));
        let mut st = tx.prepare(&sql)?;
        let walls: Vec<i64> = chunk.iter().map(|(elapsed, _)| wall_origin + elapsed).collect();
        let mut vals: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(chunk.len() * 6);
        for ((elapsed, r), wall) in chunk.iter().zip(&walls) {
            if let Obs::Event { kind, source, payload } = *r {
                vals.push(&session); vals.push(elapsed); vals.push(wall);
                vals.push(kind); vals.push(source); vals.push(payload);
            }
        }
        st.execute(rusqlite::params_from_iter(vals))?;
        n += chunk.len();
    }
    Ok(n)
}
/// Write one batch in one transaction. `origin` is the session's zero point:
/// each row's wall time is derived from its own elapsed time, because a batch
/// can be written long after its first row was sampled.
pub fn insert_batch(conn: &mut Connection, session: i64, origin: Instant, rows: &[(i64, Obs)], counters: Option<(i64, i64)>) -> rusqlite::Result<usize> {
    // Immediate: take the write lock up front under busy_timeout instead of
    // risking SQLITE_BUSY_SNAPSHOT when a deferred read upgrades to write.
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let wall_origin = now_ns() - origin.elapsed().as_nanos() as i64;
    let mut n = 0;
    // A periodic counter checkpoint rides this transaction instead of paying
    // its own commit + fsync.
    if let Some((dropped, inserted)) = counters {
        tx.execute("UPDATE sessions SET dropped_samples=?1, inserted_samples=?2 WHERE id=?3", params![dropped, inserted, session])?;
    }
    n += insert_metrics(&tx, session, wall_origin, rows)?;
    n += insert_events(&tx, session, wall_origin, rows)?;
    tx.commit()?;
    Ok(n)
}
/// The requested session, or the newest one. 0 means the database has none.
pub fn latest_session(conn: &Connection, want: Option<i64>) -> Result<i64, Box<dyn std::error::Error>> {
    match want {
        // An unknown id must fail here: queries on it just return no rows, which
        // reads as "no stalls" or an empty timeline.
        Some(id) => conn.query_row("SELECT id FROM sessions WHERE id=?1", params![id], |r| r.get(0)).optional()?
            .ok_or_else(|| format!("session {id} not found; see 'echest status'").into()),
        None => Ok(conn.query_row("SELECT COALESCE(MAX(id),0) FROM sessions", [], |r| r.get(0))?),
    }
}
pub fn is_locked(e: &rusqlite::Error) -> bool {
    matches!(e.sqlite_error_code(), Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked))
}
/// Best-effort planner stats refresh: a failure must never fail the command.
pub fn optimize(conn: &Connection) {
    if let Err(e) = conn.execute_batch("PRAGMA optimize;") {
        log_err!("optimize error (continuing): {e}");
    }
}
/// Mark a session as ended and store its final counters.
pub fn finish_session(conn: &Connection, session: i64, dropped: u64, inserted: u64) -> rusqlite::Result<()> {
    conn.execute("UPDATE sessions SET ended_at_unix_ns=?1, dropped_samples=?2, inserted_samples=?3 WHERE id=?4",
        params![now_ns(), dropped as i64, inserted as i64, session])?;
    // Persist the per-type split once (O(this session)), so `status` stays O(1).
    // Best effort: the session is already closed, and a disk-full failure here
    // must not turn a clean shutdown into an error (status falls back to 0).
    if let Err(e) = conn.execute("UPDATE sessions SET
        metrics_count=(SELECT COUNT(*) FROM metrics WHERE session_id=?1),
        events_count=(SELECT COUNT(*) FROM events WHERE session_id=?1) WHERE id=?1", params![session]) {
        log_err!("session count update failed (continuing): {e}");
    }
    Ok(())
}
/// A crashed/killed recorder leaves its session OPEN. Holding the lock proves
/// no recorder is running, so close such sessions with their last observed time.
pub fn reconcile_open_sessions(conn: &Connection) -> rusqlite::Result<usize> {
    // Last wall time by elapsed_ns, not MAX(wall): idx_m_time/idx_e are
    // (session_id,elapsed_ns), so this is an index seek per open session
    // instead of a full scan of every row. The COUNT only runs when the
    // stored counter is missing (inserted_samples=0).
    conn.execute("UPDATE sessions SET ended_at_unix_ns=COALESCE(
        (SELECT wall_unix_ns FROM metrics WHERE session_id=sessions.id ORDER BY elapsed_ns DESC LIMIT 1),
        (SELECT wall_unix_ns FROM events WHERE session_id=sessions.id ORDER BY elapsed_ns DESC LIMIT 1),
        started_at_unix_ns),
      inserted_samples=CASE WHEN inserted_samples=0 THEN
        (SELECT COUNT(*) FROM metrics WHERE session_id=sessions.id)+(SELECT COUNT(*) FROM events WHERE session_id=sessions.id)
        ELSE inserted_samples END,
      metrics_count=(SELECT COUNT(*) FROM metrics WHERE session_id=sessions.id),
      events_count=(SELECT COUNT(*) FROM events WHERE session_id=sessions.id)
      WHERE ended_at_unix_ns IS NULL", [])
}
/// Exclusive non-blocking lock shared by every writer (record, prune). Held
/// until the returned file is dropped; the kernel releases it even on SIGKILL.
pub fn acquire_db_lock(db_path: &Path) -> Result<std::fs::File, Box<dyn std::error::Error>> {
    let mut lock_os = db_path.to_path_buf().into_os_string();
    lock_os.push(".lock");
    let lock_path = PathBuf::from(&lock_os);
    let lock_file = std::fs::OpenOptions::new().create(true).write(true).truncate(true).open(&lock_path)
        .map_err(|e| format!("cannot open lock file {}: {e}", lock_path.display()))?;
    std::fs::set_permissions(&lock_path, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("cannot restrict {} to 0600: {e}", lock_path.display()))?;
    if unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(format!("another recorder is running for {}; try 'echest watch', 'echest status', or stop the service", db_path.display()).into());
    }
    Ok(lock_file)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn value_groups_numbers_parameters() {
        assert_eq!(value_groups(0, 8), "");
        assert_eq!(value_groups(1, 3), "(?1,?2,?3)");
        assert_eq!(value_groups(2, 2), "(?1,?2),(?3,?4)");
    }
}
