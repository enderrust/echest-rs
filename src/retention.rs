//! Deleting old sessions, by count and by size.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::Duration;
use rusqlite::{Connection, params};
use crate::db::{acquire_db_lock, open_db, optimize};
use crate::output::CmdResult;
use crate::signal::STOP;

/// Delete all but the newest `keep` sessions and give the space back.
fn prune_sessions(conn: &mut Connection, keep: i64) -> Result<usize, Box<dyn std::error::Error>> {
    let ids: Vec<i64> = {
        let mut st = conn.prepare("SELECT id FROM sessions ORDER BY id DESC")?;
        let rows = st.query_map([], |r| r.get(0))?;
        rows.filter_map(|r| r.ok()).collect()
    };
    let drop_ids = &ids[(keep.max(0) as usize).min(ids.len())..];
    let tx = conn.transaction()?;
    for id in drop_ids {
        tx.execute("DELETE FROM samples WHERE session_id=?1", params![id])?;
        tx.execute("DELETE FROM series WHERE session_id=?1", params![id])?;
        tx.execute("DELETE FROM events WHERE session_id=?1", params![id])?;
        tx.execute("DELETE FROM sessions WHERE id=?1", params![id])?;
    }
    tx.commit()?;
    if !drop_ids.is_empty() {
        if let Err(e) = conn.execute_batch("VACUUM;") { log_err!("retention: VACUUM failed (space not reclaimed): {e}"); }
        optimize(conn);
    }
    Ok(drop_ids.len())
}
/// The live session and the one before it: after a crash or a forced reboot,
/// that one holds what the user is about to look for.
const KEEP_MIN_SESSIONS: i64 = 2;
/// Delete oldest sessions until db+wal fits `max_bytes`, but never the newest
/// KEEP_MIN_SESSIONS.
/// Deletes are batched and reclaimed once: a VACUUM per deleted session made
/// pruning O(sessions) full DB rewrites. The post-VACUUM size is estimated
/// from the freelist so we stop at the cap instead of deleting to the last
/// session; a failed reclaim is an error, never silent success.
fn prune_to_size(conn: &mut Connection, db_path: &Path, max_bytes: u64) -> Result<usize, Box<dyn std::error::Error>> {
    let mut wal_os = db_path.as_os_str().to_os_string();
    wal_os.push("-wal");
    let wal = PathBuf::from(wal_os);
    let file_size = |p: &Path| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
    let total_size = || file_size(db_path) + file_size(&wal);
    let mut pruned = 0;
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
    loop {
        let count: i64 = conn.query_row("SELECT COUNT(*) FROM sessions", [], |r| r.get(0))?;
        if count <= KEEP_MIN_SESSIONS || total_size() <= max_bytes || STOP.load(Ordering::SeqCst) { break; }
        let oldest: i64 = conn.query_row("SELECT MIN(id) FROM sessions", [], |r| r.get(0))?;
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM samples WHERE session_id=?1", params![oldest])?;
        tx.execute("DELETE FROM series WHERE session_id=?1", params![oldest])?;
        tx.execute("DELETE FROM events WHERE session_id=?1", params![oldest])?;
        tx.execute("DELETE FROM sessions WHERE id=?1", params![oldest])?;
        tx.commit()?;
        pruned += 1;
        // Estimate the post-VACUUM size from the live pages: the file has not
        // shrunk yet. The WAL is left out on purpose. It holds the pages these
        // deletes just rewrote and is truncated below, so counting it made the
        // loop delete sessions that would have fit.
        let page_size: i64 = conn.query_row("PRAGMA page_size", [], |r| r.get(0))?;
        let page_count: i64 = conn.query_row("PRAGMA page_count", [], |r| r.get(0))?;
        let free: i64 = conn.query_row("PRAGMA freelist_count", [], |r| r.get(0))?;
        let estimate = (page_count - free).max(0) * page_size;
        if estimate as u64 <= max_bytes { break; }
    }
    if pruned > 0 {
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
        conn.execute_batch("VACUUM;")?; // propagate: a failed reclaim must not look like success
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
        optimize(conn);
        let count: i64 = conn.query_row("SELECT COUNT(*) FROM sessions", [], |r| r.get(0))?;
        if count > KEEP_MIN_SESSIONS && total_size() > max_bytes {
            return Err(format!("retention: still over size cap after VACUUM ({} > {max_bytes} bytes, {count} sessions)", total_size()).into());
        }
    }
    Ok(pruned)
}
/// Retention on its own thread and connection, so sampling goes on while VACUUM
/// rewrites the file. Runs after a session was opened. Errors are not fatal.
pub struct Retention {
    pub thread: std::thread::JoinHandle<()>,
    pub interrupt: std::sync::Arc<std::sync::Mutex<Option<rusqlite::InterruptHandle>>>,
}
impl Retention {
    /// `keep_sessions` counts finished sessions; the live one comes on top.
    /// None when the thread could not be started (retried at the next rotation).
    pub fn spawn(db_path: &Path, keep_sessions: Option<i64>, max_db_bytes: u64) -> Option<Self> {
        let db_path = db_path.to_path_buf();
        let interrupt = std::sync::Arc::new(std::sync::Mutex::new(None));
        let slot = interrupt.clone();
        let run = move || -> CmdResult {
            let mut conn = open_db(&db_path)?;
            if let Ok(mut s) = slot.lock() { *s = Some(conn.get_interrupt_handle()); }
            if let Some(keep) = keep_sessions {
                let n = prune_sessions(&mut conn, keep.saturating_add(1))?;
                if n > 0 { log_out!("retention: pruned {n} old sessions (keep={keep})"); }
            }
            let n = prune_to_size(&mut conn, &db_path, max_db_bytes)?;
            if n > 0 { log_out!("retention: pruned {n} old sessions over size cap"); }
            Ok(())
        };
        // Builder, not thread::spawn: that one panics when the system is out of
        // threads or memory, exactly when a recorder has to keep going.
        let spawned = std::thread::Builder::new().name("retention".into()).spawn(move || {
            match run() {
                Err(e) if !STOP.load(Ordering::SeqCst) => log_err!("retention error (continuing): {e}"),
                _ => {} // done, or interrupted by shutdown
            }
        });
        match spawned {
            Ok(thread) => Some(Self { thread, interrupt }),
            Err(e) => { log_err!("cannot start retention (continuing): {e}"); None }
        }
    }
    pub fn is_finished(&self) -> bool { self.thread.is_finished() }
    /// Wait for it. On a stop signal, interrupt SQLite instead: a long VACUUM
    /// would hold up logout, and an interrupted one just rolls back.
    pub fn finish(self) {
        while !self.thread.is_finished() {
            if STOP.load(Ordering::SeqCst) {
                if let Some(h) = self.interrupt.lock().ok().as_ref().and_then(|s| s.as_ref()) { h.interrupt(); }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.thread.join();
    }
}
pub fn cmd_prune(path: &Path, keep: i64) -> Result<(), Box<dyn std::error::Error>> {
    // Opening for write would create an empty database at a mistyped path.
    if !path.is_file() { return Err(format!("database not found: {}", path.display()).into()); }
    // Same lock as record: pruning must never delete the session being recorded.
    let _lock = acquire_db_lock(path)?;
    let mut conn = open_db(path)?;
    let total: i64 = conn.query_row("SELECT COUNT(*) FROM sessions", [], |r| r.get(0))?;
    let pruned = prune_sessions(&mut conn, keep)?;
    log_out!("pruned {} sessions, kept {}", pruned, total as usize - pruned);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{Session, insert_batch};
    use crate::obs::{Obs, ml};
    #[test]
    fn size_cap_deletes_no_more_than_needed() {
        let dir = std::env::temp_dir().join(format!("echest-prunesize-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let db = dir.join("a.db");
        let mut conn = open_db(&db).unwrap();
        // Ten equal sessions, about 1 MB each.
        for _ in 0..10 {
            let mut session = Session::start(&conn).unwrap();
            let rows: Vec<(i64, Obs)> = (0..5000).map(|i| (i, ml("disk.read_bytes", i as f64, "bytes", format!("dev=disk{i}")))).collect();
            insert_batch(&mut conn, &mut session, &rows, None).unwrap();
        }
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);").unwrap();
        let full = std::fs::metadata(&db).unwrap().len();
        let pruned = prune_to_size(&mut conn, &db, full * 75 / 100).unwrap();
        assert_eq!(pruned, 3, "a 75% cap needs three of ten equal sessions gone");
        assert!(std::fs::metadata(&db).unwrap().len() <= full * 75 / 100);
        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
