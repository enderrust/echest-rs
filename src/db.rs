//! The database: schema, opening, writing rows, session bookkeeping.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::Instant;
use rusqlite::{Connection, OptionalExtension, params};
use crate::obs::Obs;
use crate::upgrade::{is_v1, upgrade_v1};
use crate::time::now_ns;

/// 1: one wide `metrics` table (see upgrade.rs). 2: `series` + `samples`.
pub const SCHEMA_VERSION: i64 = 2;
/// A reading is a small row in `samples`, clustered in time order so writing is
/// appending. What it measures (metric, labels, unit) is stored once per session
/// in `series`; per session, so deleting one never affects another.
///
/// - `value` NULL: the reading could not be taken.
/// - `wall_shift_ms`: wall clock minus (session start + elapsed). Near 0 until
///   the machine sleeps or its clock is set.
///
/// The `metrics` view shows both joined, for tests and for looking around with
/// the sqlite3 shell. Commands use `readings_sql`, which is much faster.
pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS sessions(
  id INTEGER PRIMARY KEY,
  started_at_unix_ns INTEGER NOT NULL,
  ended_at_unix_ns INTEGER,
  schema_version INTEGER NOT NULL,
  dropped_samples INTEGER NOT NULL DEFAULT 0,
  inserted_samples INTEGER NOT NULL DEFAULT 0,
  metrics_count INTEGER NOT NULL DEFAULT 0,
  events_count INTEGER NOT NULL DEFAULT 0);
CREATE TABLE IF NOT EXISTS series(
  id INTEGER PRIMARY KEY,
  session_id INTEGER NOT NULL,
  metric TEXT NOT NULL, labels TEXT NOT NULL, unit TEXT NOT NULL,
  UNIQUE(session_id,metric,labels));
CREATE TABLE IF NOT EXISTS samples(
  session_id INTEGER NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  elapsed_ns INTEGER NOT NULL,
  series_id INTEGER NOT NULL,
  value REAL,
  wall_shift_ms INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY(session_id,elapsed_ns,series_id)) WITHOUT ROWID;
CREATE VIEW IF NOT EXISTS metrics AS
  SELECT s.session_id, s.elapsed_ns, e.started_at_unix_ns+s.elapsed_ns+s.wall_shift_ms*1000000 AS wall_unix_ns,
         n.metric, s.value, n.unit, CASE WHEN s.value IS NULL THEN 'unavailable' ELSE 'ok' END AS quality, n.labels
  FROM samples s JOIN series n ON n.id=s.series_id JOIN sessions e ON e.id=s.session_id;
CREATE TABLE IF NOT EXISTS events(
  id INTEGER PRIMARY KEY,
  session_id INTEGER NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  elapsed_ns INTEGER NOT NULL, wall_unix_ns INTEGER NOT NULL,
  kind TEXT NOT NULL, source TEXT NOT NULL, payload TEXT NOT NULL DEFAULT '');
CREATE INDEX IF NOT EXISTS idx_e ON events(session_id,elapsed_ns);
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
    let mut conn = Connection::open(path)?;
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
    if is_v1(&conn)? {
        log_out!("upgrading {} to the new format, once; this can take a minute", path.display());
        upgrade_v1(&mut conn).map_err(|e| format!("cannot upgrade {} (it was left as it was): {e}", path.display()))?;
    }
    conn.execute_batch(SCHEMA)?;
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
        metrics_count=(SELECT COUNT(*) FROM samples WHERE session_id=sessions.id),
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
    // NO_MUTEX: a Connection is only ever used by one thread at a time, and the
    // lock around every column read is a tenth of a big query.
    let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX)
        .map_err(|e| format!("cannot open database {} read-only ({e}); if this is a WAL copy without its -shm file on read-only media, copy db+wal+shm to a writable directory first", path.display()))?;
    conn.execute_batch("PRAGMA busy_timeout=5000;")?;
    let v: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if v > SCHEMA_VERSION { return Err(format!("database schema version {v} is newer than supported ({SCHEMA_VERSION}); update echest").into()); }
    if is_v1(&conn)? {
        return Err(format!("{0} was written by an older version. Run 'echest upgrade --db {0}', or start the recorder on it once", path.display()).into());
    }
    Ok(conn)
}
/// `open_db_readonly` for a command that queries once and exits: everything it
/// reads is one snapshot, however much is recorded meanwhile. It also saves
/// taking and releasing the file lock for every single lookup.
pub fn open_snapshot(path: &Path) -> Result<Connection, Box<dyn std::error::Error>> {
    let conn = open_db_readonly(path)?;
    conn.execute_batch("BEGIN;")?;
    Ok(conn)
}
/// Rows per INSERT; times the columns this stays far below SQLITE_MAX_VARIABLE_NUMBER.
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
/// The running session, as far as writing rows is concerned.
pub struct Session {
    pub id: i64,
    pub origin: Instant, // elapsed_ns 0
    started_ns: i64,     // the same moment on the wall clock
    // series ids already looked up: labels -> [(metric, id)]
    series: HashMap<String, Vec<(String, i64)>>,
}
/// Start over with an empty series cache at this many label sets: most belong
/// to processes that are long gone.
const MAX_CACHED_LABELS: usize = 4096;
impl Session {
    pub fn start(conn: &Connection) -> rusqlite::Result<Self> {
        let (started_ns, origin) = (now_ns(), Instant::now());
        conn.execute("INSERT INTO sessions(started_at_unix_ns,schema_version) VALUES(?1,?2)", params![started_ns, SCHEMA_VERSION])?;
        Ok(Self { id: conn.last_insert_rowid(), origin, started_ns, series: HashMap::new() })
    }
    fn series_id(&mut self, tx: &rusqlite::Transaction, metric: &str, labels: &str, unit: &str) -> rusqlite::Result<i64> {
        if let Some((_, id)) = self.series.get(labels).and_then(|v| v.iter().find(|(m, _)| m == metric)) { return Ok(*id); }
        tx.prepare_cached("INSERT OR IGNORE INTO series(session_id,metric,labels,unit) VALUES(?1,?2,?3,?4)")?
            .execute(params![self.id, metric, labels, unit])?;
        let id = tx.prepare_cached("SELECT id FROM series WHERE session_id=?1 AND metric=?2 AND labels=?3")?
            .query_row(params![self.id, metric, labels], |r| r.get(0))?;
        self.series.entry(labels.to_string()).or_default().push((metric.to_string(), id));
        Ok(id)
    }
}
/// Ids of the series measuring `metric`: one per label set, none if the session
/// never recorded it.
pub fn series_ids(conn: &Connection, session: i64, metric: &str) -> rusqlite::Result<Vec<i64>> {
    conn.prepare_cached("SELECT id FROM series WHERE session_id=?1 AND metric=?2 ORDER BY id")?
        .query_map(params![session, metric], |r| r.get(0))?.collect()
}
/// Walks a session second by second, looking up single series.
///
/// Samples are clustered by time, about 80 per second. Reading all of them to
/// find one or two series wastes most of the work; two index seeks per second
/// skip the rest. For more than a handful of series a plain scan is faster.
pub struct TickWalk<'c> {
    next: rusqlite::CachedStatement<'c>,
    get: rusqlite::CachedStatement<'c>,
    session: i64,
}
impl<'c> TickWalk<'c> {
    /// Forward in time, or backward with `newest_first`.
    pub fn new(conn: &'c Connection, session: i64, newest_first: bool) -> rusqlite::Result<Self> {
        let (op, order) = if newest_first { ("<", "DESC") } else { (">", "ASC") };
        Ok(Self {
            next: conn.prepare_cached(&format!("SELECT elapsed_ns FROM samples WHERE session_id=?1 AND elapsed_ns{op}?2 ORDER BY elapsed_ns {order} LIMIT 1"))?,
            get: conn.prepare_cached("SELECT value,wall_shift_ms FROM samples WHERE session_id=?1 AND elapsed_ns=?2 AND series_id=?3")?,
            session,
        })
    }
    /// The first moment after `at` with any reading.
    pub fn next(&mut self, at: i64) -> rusqlite::Result<Option<i64>> {
        self.next.query_row([self.session, at], |r| r.get(0)).optional()
    }
    /// (value, wall_shift_ms) of a series at exactly `at`; the value is None
    /// when the reading failed.
    pub fn get(&mut self, at: i64, series: i64) -> rusqlite::Result<Option<(Option<f64>, i64)>> {
        self.get.query_row([self.session, at, series], |r| Ok((r.get(0)?, r.get(1)?))).optional()
    }
}
/// SELECT over the readings of session ?1, in time order (append DESC to
/// reverse). `metric` is a condition on the metric name; `s` is samples, `n`
/// series. Resolving the names first makes this one walk over the session with
/// an integer comparison per row.
pub fn readings_sql(columns: &str, metric: &str, and: &str) -> String {
    format!("SELECT {columns} FROM samples s CROSS JOIN series n ON n.id=s.series_id
        WHERE s.session_id=?1 AND s.series_id IN (SELECT id FROM series WHERE session_id=?1 AND {metric})
        AND s.value IS NOT NULL {and} ORDER BY s.elapsed_ns")
}
fn insert_metrics(tx: &rusqlite::Transaction, session: &mut Session, wall_origin: i64, rows: &[(i64, Obs)]) -> rusqlite::Result<usize> {
    use rusqlite::types::Value;
    let shift_ms = (wall_origin - session.started_ns + 500_000).div_euclid(1_000_000);
    let mut vals: Vec<Value> = Vec::with_capacity(rows.len() * 5);
    for (elapsed, r) in rows {
        let Obs::Metric { metric, value, unit, labels } = r else { continue };
        let series = session.series_id(tx, metric, labels, unit)?;
        vals.extend([Value::Integer(session.id), Value::Integer(*elapsed), Value::Integer(series), value.map_or(Value::Null, Value::Real), Value::Integer(shift_ms)]);
    }
    let mut n = 0;
    for chunk in vals.chunks(INSERT_CHUNK * 5) {
        let sql = format!("INSERT INTO samples(session_id,elapsed_ns,series_id,value,wall_shift_ms) VALUES {}", value_groups(chunk.len() / 5, 5));
        n += tx.prepare_cached(&sql)?.execute(rusqlite::params_from_iter(chunk))?; // almost every chunk is a full one
    }
    Ok(n)
}
fn insert_events(tx: &rusqlite::Transaction, session: i64, wall_origin: i64, rows: &[(i64, Obs)]) -> rusqlite::Result<usize> {
    let selected: Vec<(i64, &Obs)> = rows.iter().filter_map(|(e, r)| matches!(r, Obs::Event { .. }).then_some((*e, r))).collect();
    let mut n = 0;
    for chunk in selected.chunks(INSERT_CHUNK) {
        let mut sql = String::from("INSERT INTO events(session_id,elapsed_ns,wall_unix_ns,kind,source,payload) VALUES ");
        sql.push_str(&value_groups(chunk.len(), 6));
        let mut st = tx.prepare_cached(&sql)?;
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
/// Write one batch in one transaction. Each row's wall time is derived from its
/// own elapsed time, because a batch can be written long after its first row
/// was sampled.
pub fn insert_batch(conn: &mut Connection, session: &mut Session, rows: &[(i64, Obs)], counters: Option<(i64, i64)>) -> rusqlite::Result<usize> {
    // Immediate: take the write lock up front under busy_timeout instead of
    // risking SQLITE_BUSY_SNAPSHOT when a deferred read upgrades to write.
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if session.series.len() > MAX_CACHED_LABELS { session.series.clear(); }
    let res = insert_rows(tx, session, rows, counters);
    // The rollback took back series rows this batch had added.
    if res.is_err() { session.series.clear(); }
    res
}
fn insert_rows(tx: rusqlite::Transaction, session: &mut Session, rows: &[(i64, Obs)], counters: Option<(i64, i64)>) -> rusqlite::Result<usize> {
    let wall_origin = now_ns() - session.origin.elapsed().as_nanos() as i64;
    let mut n = 0;
    // A periodic counter checkpoint rides this transaction instead of paying
    // its own commit + fsync.
    if let Some((dropped, inserted)) = counters {
        tx.execute("UPDATE sessions SET dropped_samples=?1, inserted_samples=?2 WHERE id=?3", params![dropped, inserted, session.id])?;
    }
    n += insert_metrics(&tx, session, wall_origin, rows)?;
    n += insert_events(&tx, session.id, wall_origin, rows)?;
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
        metrics_count=(SELECT COUNT(*) FROM samples WHERE session_id=?1),
        events_count=(SELECT COUNT(*) FROM events WHERE session_id=?1) WHERE id=?1", params![session]) {
        log_err!("session count update failed (continuing): {e}");
    }
    Ok(())
}
/// A crashed/killed recorder leaves its session OPEN. Holding the lock proves
/// no recorder is running, so close such sessions with their last observed time.
pub fn reconcile_open_sessions(conn: &Connection) -> rusqlite::Result<usize> {
    // Last wall time by elapsed_ns, not MAX(wall): samples and idx_e are
    // ordered by (session_id,elapsed_ns), so this is one seek per open session
    // instead of a full scan of every row. The COUNT only runs when the
    // stored counter is missing (inserted_samples=0).
    conn.execute("UPDATE sessions SET ended_at_unix_ns=COALESCE(
        (SELECT started_at_unix_ns+elapsed_ns+wall_shift_ms*1000000 FROM samples WHERE session_id=sessions.id ORDER BY elapsed_ns DESC LIMIT 1),
        (SELECT wall_unix_ns FROM events WHERE session_id=sessions.id ORDER BY elapsed_ns DESC LIMIT 1),
        started_at_unix_ns),
      inserted_samples=CASE WHEN inserted_samples=0 THEN
        (SELECT COUNT(*) FROM samples WHERE session_id=sessions.id)+(SELECT COUNT(*) FROM events WHERE session_id=sessions.id)
        ELSE inserted_samples END,
      metrics_count=(SELECT COUNT(*) FROM samples WHERE session_id=sessions.id),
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
