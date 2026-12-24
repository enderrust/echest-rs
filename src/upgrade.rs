//! Converting a database written by an older version, and `echest upgrade`.

use std::io::Write;
use std::path::Path;
use crate::db::{SCHEMA, SCHEMA_VERSION, acquire_db_lock, open_db};
use crate::output::CmdResult;
use rusqlite::{Connection, OptionalExtension};

/// True for a version 1 database: `metrics` was a table there, now it is a view.
pub fn is_v1(conn: &Connection) -> rusqlite::Result<bool> {
    Ok(conn.query_row("SELECT 1 FROM sqlite_schema WHERE name='metrics' AND type='table'", [], |_| Ok(())).optional()?.is_some())
}
/// Version 1 repeated the metric name, unit and labels in every reading and
/// needed two big indexes. This moves the readings to `series` and `samples`.
///
/// One transaction: a crash, a full disk or a kill leaves the old database
/// untouched. The caller must hold the database lock.
pub fn upgrade_v1(conn: &mut Connection) -> CmdResult {
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    tx.execute_batch("ALTER TABLE metrics RENAME TO metrics_v1;")?;
    tx.execute_batch(SCHEMA)?;
    tx.execute_batch("
        INSERT INTO series(session_id,metric,labels,unit)
          SELECT session_id,metric,labels,MAX(unit) FROM metrics_v1 GROUP BY session_id,metric,labels;
        INSERT OR IGNORE INTO samples(session_id,elapsed_ns,series_id,value,wall_shift_ms)
          SELECT m.session_id,m.elapsed_ns,n.id,m.value,
                 CAST(ROUND((m.wall_unix_ns-s.started_at_unix_ns-m.elapsed_ns)/1e6) AS INTEGER)
          FROM metrics_v1 m
          JOIN sessions s ON s.id=m.session_id
          JOIN series n ON n.session_id=m.session_id AND n.metric=m.metric AND n.labels=m.labels
          ORDER BY m.session_id,m.elapsed_ns;")?;
    // IGNORE only skips a second reading of the same thing at the same
    // nanosecond, which the recorder never writes. Say so if it ever happens.
    let skipped: i64 = tx.query_row("SELECT (SELECT COUNT(*) FROM metrics_v1 WHERE session_id IN (SELECT id FROM sessions))-(SELECT COUNT(*) FROM samples)", [], |r| r.get(0))?;
    if skipped != 0 { log_err!("upgrade: skipped {skipped} duplicate readings"); }
    tx.execute_batch("DROP TABLE metrics_v1;")?;
    tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    tx.commit()?;
    // Only gives the space back; needs room for a second copy, so it may fail.
    if let Err(e) = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); VACUUM; PRAGMA wal_checkpoint(TRUNCATE);") {
        log_err!("upgraded, but could not shrink the file: {e}");
    }
    Ok(())
}
/// `echest upgrade`: convert a database without recording to it, for exports
/// and backups. The recorder does the same for its own when it starts.
pub fn cmd_upgrade(path: &Path) -> CmdResult {
    if !path.is_file() { return Err(format!("database not found: {}", path.display()).into()); }
    let _lock = acquire_db_lock(path)?;
    let size = || std::fs::metadata(path).map(|m| m.len() as f64 / 1e6).unwrap_or(0.0);
    let before = size();
    let old = is_v1(&Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?)?;
    open_db(path)?;
    if old { log_out!("upgraded {}: {before:.1} MB to {:.1} MB", path.display(), size()); }
    else { log_out!("{} is up to date", path.display()); }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::open_db_readonly;
    use crate::timeline::{TimelineFilter, load_timeline};
    /// The tables and indexes as version 1 created them.
    const V1: &str = "
        CREATE TABLE sessions(id INTEGER PRIMARY KEY, started_at_unix_ns INTEGER NOT NULL, ended_at_unix_ns INTEGER, schema_version INTEGER NOT NULL);
        CREATE TABLE metrics(id INTEGER PRIMARY KEY, session_id INTEGER NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
          elapsed_ns INTEGER NOT NULL, wall_unix_ns INTEGER NOT NULL, metric TEXT NOT NULL, value REAL, unit TEXT NOT NULL DEFAULT '',
          quality TEXT NOT NULL DEFAULT 'ok', labels TEXT NOT NULL DEFAULT '');
        CREATE TABLE events(id INTEGER PRIMARY KEY, session_id INTEGER NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
          elapsed_ns INTEGER NOT NULL, wall_unix_ns INTEGER NOT NULL, kind TEXT NOT NULL, source TEXT NOT NULL, payload TEXT NOT NULL DEFAULT '');
        CREATE INDEX idx_m ON metrics(session_id,metric,elapsed_ns);
        CREATE INDEX idx_m_time ON metrics(session_id,elapsed_ns);
        INSERT INTO sessions VALUES(1,1000000000,9000000000,1),(2,50000000000,NULL,1);
        INSERT INTO metrics(session_id,elapsed_ns,wall_unix_ns,metric,value,unit,quality,labels) VALUES
          (1,5,1003000005,'disk.read_bytes',10,'bytes','ok','dev=sda'), (1,5,1003000005,'disk.read_bytes',20,'bytes','ok','dev=sdb'),
          (1,7,1003000007,'disk.read_bytes',11.5,'bytes','ok','dev=sda'), (1,7,1003000007,'battery.capacity_pct',NULL,'','unavailable',''),
          (2,5,50000000005,'disk.read_bytes',30,'bytes','ok','dev=sda');
        INSERT INTO events(session_id,elapsed_ns,wall_unix_ns,kind,source,payload) VALUES(1,6,1003000006,'workspace','hyprland','2');
        PRAGMA user_version=1;";
    fn v1_file(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("echest-upgrade-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("old.db");
        Connection::open(&db).unwrap().execute_batch(V1).unwrap();
        db
    }
    #[test]
    fn upgrade_keeps_every_reading() {
        let db = v1_file("keep");
        let e = open_db_readonly(&db).unwrap_err().to_string();
        assert!(e.contains("echest upgrade"), "a query must say what to do: {e}");
        cmd_upgrade(&db).unwrap();
        cmd_upgrade(&db).unwrap(); // a second run changes nothing
        let conn = open_db_readonly(&db).unwrap();
        let rows = load_timeline(&conn, 1, 100, false, &TimelineFilter::default()).unwrap();
        let got: Vec<_> = rows.iter().map(|r| (r.elapsed, r.wall, &*r.name, r.value, if r.is_metric { r.quality() } else { "" }, &*r.labels)).collect();
        assert_eq!(got, vec![
            (5, 1_003_000_005, "disk.read_bytes", Some(10.0), "ok", "dev=sda"),
            (5, 1_003_000_005, "disk.read_bytes", Some(20.0), "ok", "dev=sdb"),
            (6, 1_003_000_006, "workspace", None, "", ""),
            (7, 1_003_000_007, "battery.capacity_pct", None, "unavailable", ""),
            (7, 1_003_000_007, "disk.read_bytes", Some(11.5), "ok", "dev=sda"),
        ]);
        assert_eq!(load_timeline(&conn, 2, 100, false, &TimelineFilter::default()).unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(db.parent().unwrap());
    }
    #[test]
    fn failed_upgrade_leaves_the_old_database() {
        let db = v1_file("fail");
        // Something else already uses one of the new names.
        Connection::open(&db).unwrap().execute_batch("CREATE TABLE series(x);").unwrap();
        assert!(cmd_upgrade(&db).is_err());
        let conn = Connection::open(&db).unwrap();
        assert!(is_v1(&conn).unwrap());
        assert_eq!(conn.query_row("SELECT COUNT(*) FROM metrics", [], |r| r.get::<_, i64>(0)).unwrap(), 5);
        let _ = std::fs::remove_dir_all(db.parent().unwrap());
    }
}
