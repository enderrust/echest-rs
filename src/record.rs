//! `echest record`: the sampling loop.

use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{RecvTimeoutError, sync_channel};
use std::time::{Duration, Instant};
use rusqlite::{Connection, params};
use crate::collect::{CollectState, collect_if_due, tick_timeout};
use crate::db::{SCHEMA_VERSION, acquire_db_lock, create_private_dir, finish_session, insert_batch, is_locked, open_db, optimize, reconcile_open_sessions};
use crate::events::{EventMsg, drain_events, hypr_thread, journal_thread};
use crate::obs::{Obs, ev};
use crate::output::CmdResult;
use crate::retention::Retention;
use crate::signal::{STOP, install_signals};
use crate::time::now_ns;

/// How long the recorder waits for the write lock. Short: waiting stops
/// sampling, and a recorder that stops sampling reports its own stall.
const RECORD_BUSY_WAIT: Duration = Duration::from_millis(100);
/// Wait used where nothing is being sampled anyway: setup, rotation, shutdown.
const SETUP_BUSY_WAIT: Duration = Duration::from_secs(5);
/// Rows kept in memory while another writer holds the lock: about 20 minutes
/// at the usual 80 rows/s. Beyond that the oldest are dropped and counted.
const MAX_PENDING_ROWS: usize = 100_000;
/// Per-session write bookkeeping: what landed, what was lost, when to retry.
struct WriteState {
    inserted: u64,
    dropped: u64,
    retry_at: Instant,
    backoff: Duration,
    lock_wait: bool, // the last attempt only hit a lock, so its rows are still pending
    pending_counters: Option<(i64, i64)>,
}
impl WriteState {
    fn new() -> Self { Self { inserted: 0, dropped: 0, retry_at: Instant::now(), backoff: Duration::from_secs(1), lock_wait: false, pending_counters: None } }
    /// Write out `rows` and empty it.
    ///
    /// A locked database is temporary (retention is running), so the rows stay
    /// in `rows` for the next call. On a real storage failure (disk full, I/O
    /// error) they are dropped and counted, and retries back off 1s→60s: the
    /// recorder stays alive and honest, and the error is printed per attempt.
    fn try_insert(&mut self, conn: &mut Connection, session: i64, origin: Instant, rows: &mut Vec<(i64, Obs)>) {
        let now = Instant::now();
        if now < self.retry_at {
            if self.lock_wait { self.cap_pending(rows); } else { self.drop_rows(rows); }
            return;
        }
        let counters = self.pending_counters.take();
        match insert_batch(conn, session, origin, rows, counters) {
            Ok(n) => {
                self.inserted += n as u64;
                self.backoff = Duration::from_secs(1);
                self.lock_wait = false;
                rows.clear();
            }
            Err(e) if is_locked(&e) => {
                self.pending_counters = counters;
                self.lock_wait = true;
                self.retry_at = now + FLUSH_INTERVAL;
                self.cap_pending(rows);
            }
            Err(e) => {
                log_err!("storage error (rows not persisted, backing off {}s): {e}", self.backoff.as_secs());
                self.pending_counters = counters; // retry with the next batch
                self.lock_wait = false;
                self.drop_rows(rows);
                self.retry_at = now + self.backoff;
                self.backoff = (self.backoff * 2).min(Duration::from_secs(60));
            }
        }
    }
    /// Last write of a session: wait out a lock, and count what still fails.
    fn insert_final(&mut self, conn: &mut Connection, session: i64, origin: Instant, rows: &mut Vec<(i64, Obs)>) {
        if self.lock_wait { self.retry_at = Instant::now(); }
        self.try_insert(conn, session, origin, rows);
        self.drop_rows(rows);
    }
    fn drop_rows(&mut self, rows: &mut Vec<(i64, Obs)>) {
        self.dropped += rows.len() as u64;
        rows.clear();
    }
    fn cap_pending(&mut self, rows: &mut Vec<(i64, Obs)>) {
        let excess = rows.len().saturating_sub(MAX_PENDING_ROWS);
        self.dropped += excess as u64;
        rows.drain(..excess);
    }
}
/// Database size per stored row, indexes included: 499 MB for 3.5M rows.
const BYTES_PER_ROW: u64 = 140;
/// Never rotate by size before this many rows (about 2 minutes), so a tiny
/// --max-db-mb doesn't turn into a new session every second.
const MIN_ROTATE_ROWS: u64 = 10_000;
/// Rows are buffered and committed at most once per interval: per-event commits
/// turned an event burst into a burst of WAL writes on the recorder thread.
/// Events are still drained every tick, so the bounded queue keeps moving.
const FLUSH_INTERVAL: Duration = Duration::from_secs(1);
/// The recorder: runs until a signal or the deadline. After setup, no storage
/// problem may end it; it logs, counts what it loses and goes on.
pub fn cmd_record(db_path: PathBuf, seconds: Option<u64>, keep_sessions: Option<i64>, rotate_after: Duration, max_db_bytes: u64, journal: bool) -> CmdResult {
    install_signals();
    // main() makes a closed pipe fatal for query commands. The recorder must
    // survive one: under systemd, stdout is a socket that journald can close.
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN); }
    unsafe { libc::signal(libc::SIGXFSZ, libc::SIG_IGN); } // let writes fail as errors (backoff below), don't die silently
    if let Some(dir) = db_path.parent().filter(|d| !d.as_os_str().is_empty()) { create_private_dir(dir)?; }
    let _lock = acquire_db_lock(&db_path)?; // before open_db: a second recorder must not touch the DB first
    let mut conn = open_db(&db_path)?;
    match reconcile_open_sessions(&conn) {
        Ok(n) if n > 0 => log_out!("recovered {n} interrupted session(s) from a previous run"),
        Ok(_) => {}
        Err(e) => log_err!("could not reconcile previous sessions (continuing): {e}"),
    }
    conn.execute("INSERT INTO sessions(started_at_unix_ns,schema_version) VALUES(?1,?2)", params![now_ns(), SCHEMA_VERSION])?;
    let mut session = conn.last_insert_rowid();
    conn.busy_timeout(RECORD_BUSY_WAIT)?;
    // In the background, like after a rotation: a VACUUM of a big database must
    // not delay the first samples after login.
    let mut retention = Retention::spawn(&db_path, keep_sessions, max_db_bytes);
    let mut origin = Instant::now();
    let (tx, rx) = sync_channel::<EventMsg>(1024);
    let dropped = std::sync::Arc::new(AtomicU64::new(0));
    let _hypr = std::thread::spawn({ let d = dropped.clone(); let tx = tx.clone(); move || hypr_thread(tx, d) });
    // `tx` moves into one of the two branches: the channel must close only when
    // every reader is gone.
    let _journal = journal.then(|| { let d = dropped.clone(); std::thread::spawn(move || journal_thread(tx, d)) });
    // Reader threads are never joined: process exit / duration end terminates
    // them; STOP is only checked on reconnect.

    // Seconds between samples per collector. CPU doubles as the heartbeat that
    // `freeze` looks for gaps in, so it must stay at 1.
    let mut sched: Vec<(&str, Duration, Instant)> = [
        ("cpu", 1), ("mem", 2), ("disk", 1), ("net", 2), ("proc", 2), ("thermal", 5), ("battery", 10),
        ("psi", 1), ("loadavg", 2), ("vmstat", 2),
    ].iter().map(|(k, s)| (*k, Duration::from_secs(*s), Instant::now())).collect();
    let mut state = CollectState::default();
    let mut writes = WriteState::new();
    let mut dropped_seen: u64 = 0;
    let mut dropped_baseline: u64 = 0; // reader drops already attributed to earlier (rotated) sessions
    let mut last_checkpoint = Instant::now();
    let mut pending: Vec<(i64, Obs)> = Vec::new();
    let mut last_flush = Instant::now();
    let max_session_rows = (max_db_bytes / 4 / BYTES_PER_ROW).max(MIN_ROTATE_ROWS);
    let mut size_retry_at = origin;
    let mut rotate_at = origin.checked_add(rotate_after); // None: further away than the clock can count
    // checked_add: a huge --seconds overflows Instant and would panic. No
    // deadline is the honest reading of "longer than the clock can count".
    let deadline = seconds.and_then(|s| origin.checked_add(Duration::from_secs(s)));
    log_out!("recording session={session} db={} (Ctrl-C to stop; echest --help for commands)", db_path.display());

    while !STOP.load(Ordering::SeqCst) {
        if deadline.is_some_and(|d| Instant::now() >= d) { break; }
        // Rotate sessions so one everlasting session cannot grow the DB without
        // bound: open the next one, close this one, prune. Not while retention
        // still runs: it holds the write lock these steps need.
        // By size as well as by age: retention can only delete whole sessions, so
        // one that fills the cap on its own would make the cap meaningless.
        let too_big = writes.inserted >= max_session_rows && Instant::now() >= size_retry_at;
        if (too_big || rotate_at.is_some_and(|t| Instant::now() >= t)) && retention.as_ref().is_none_or(Retention::is_finished) {
            // Open the new session first. If that fails (locked, disk full),
            // keep using the current one and retry later instead of exiting.
            match conn.execute("INSERT INTO sessions(started_at_unix_ns,schema_version) VALUES(?1,?2)", params![now_ns(), SCHEMA_VERSION]) {
                Err(e) if is_locked(&e) => {
                    rotate_at = Some(Instant::now() + FLUSH_INTERVAL);
                    size_retry_at = Instant::now() + FLUSH_INTERVAL;
                }
                Err(e) => {
                    log_err!("cannot start a new session (continuing in session {session}): {e}");
                    rotate_at = Some(Instant::now() + Duration::from_secs(60));
                    size_retry_at = Instant::now() + Duration::from_secs(60);
                }
                Ok(_) => {
                    let next_session = conn.last_insert_rowid();
                    conn.busy_timeout(SETUP_BUSY_WAIT)?;
                    let now_elapsed = origin.elapsed().as_nanos() as i64;
                    pending.extend(drain_events(&rx, origin));
                    let d = dropped.load(Ordering::Relaxed);
                    if d > dropped_seen {
                        pending.push((now_elapsed, ev("queue_overflow", "core", format!("dropped_events={}", d - dropped_seen))));
                        dropped_seen = d;
                    }
                    pending.extend(collect_if_due(&mut sched, &mut state).into_iter().map(|o| (now_elapsed, o)));
                    pending.push((now_elapsed, ev("session_rotated", "core", format!("reason={}", if too_big { "size" } else { "age" }))));
                    writes.insert_final(&mut conn, session, origin, &mut pending);
                    // A failed close must not kill the recorder either: the row
                    // stays OPEN, which is honest.
                    if let Err(e) = finish_session(&conn, session, (d - dropped_baseline) + writes.dropped, writes.inserted) {
                        log_err!("session close error (continuing): {e}");
                    }
                    session = next_session;
                    origin = Instant::now();
                    rotate_at = origin.checked_add(rotate_after);
                    state = CollectState::default();
                    writes = WriteState::new();
                    dropped_baseline = d;
                    last_checkpoint = Instant::now();
                    last_flush = Instant::now();
                    retention = Retention::spawn(&db_path, keep_sessions, max_db_bytes);
                    log_out!("session rotated: recording session={session}");
                }
            }
            conn.busy_timeout(RECORD_BUSY_WAIT)?;
        }
        // Checkpoint live counters so `status` (and a later SIGKILL) never
        // reports a running session as inserted=0/dropped=0 for hours.
        if last_checkpoint.elapsed() >= Duration::from_secs(60) {
            let session_dropped = (dropped.load(Ordering::Relaxed) - dropped_baseline) + writes.dropped;
            // Applied by the next insert_batch transaction: no extra commit.
            writes.pending_counters = Some((session_dropped as i64, writes.inserted as i64));
            last_checkpoint = Instant::now();
        }
        // drain reader events (bounded queue: overflow counted, never silent)
        let mut rows: Vec<(i64, Obs)> = drain_events(&rx, origin);
        let d = dropped.load(Ordering::Relaxed);
        if d > dropped_seen {
            rows.push((origin.elapsed().as_nanos() as i64, ev("queue_overflow", "core", format!("dropped_events={}", d - dropped_seen))));
            dropped_seen = d;
        }
        let collected = collect_if_due(&mut sched, &mut state);
        let el = origin.elapsed().as_nanos() as i64;
        rows.extend(collected.into_iter().map(|o| (el, o)));
        pending.extend(rows);
        // sleep till next collector deadline; hyprland arrival wakes instantly
        let next_due = sched.iter().map(|(_, _, n)| *n).min().unwrap_or_else(|| Instant::now() + Duration::from_secs(1));
        let wait = tick_timeout(next_due);
        match rx.recv_timeout(wait) {
            Ok((kind, source, payload, at)) => {
                pending.push((at.saturating_duration_since(origin).as_nanos() as i64, ev(&kind, source, payload)));
                // Drain whatever else is queued into the same buffer: the
                // commit is shared by the whole burst, not paid per event.
                pending.extend(drain_events(&rx, origin));
            }
            Err(RecvTimeoutError::Timeout) => {}
            // Reader threads are gone: wait out the tick instead of spinning
            // recv() on a disconnected channel at 100% CPU.
            Err(RecvTimeoutError::Disconnected) => std::thread::sleep(wait),
        }
        let collected = collect_if_due(&mut sched, &mut state);
        let el = origin.elapsed().as_nanos() as i64;
        pending.extend(collected.into_iter().map(|o| (el, o)));
        if last_flush.elapsed() >= FLUSH_INTERVAL && !pending.is_empty() {
            writes.try_insert(&mut conn, session, origin, &mut pending);
            last_flush = Instant::now();
        }
    }
    // Settle: a reader thread may complete a send just after the first drain.
    let mut tail: Vec<(i64, Obs)> = std::mem::take(&mut pending);
    tail.extend(drain_events(&rx, origin));
    std::thread::sleep(Duration::from_millis(20));
    tail.extend(drain_events(&rx, origin));
    let collected = collect_if_due(&mut sched, &mut state);
    let el = origin.elapsed().as_nanos() as i64;
    tail.extend(collected.into_iter().map(|o| (el, o)));
    // Retention holds the write lock the last rows need, so it goes first.
    if let Some(r) = retention.take() { r.finish(); }
    conn.busy_timeout(SETUP_BUSY_WAIT)?;
    writes.insert_final(&mut conn, session, origin, &mut tail);
    let total_dropped = dropped.load(Ordering::Relaxed);
    let session_dropped = total_dropped - dropped_baseline;
    // Built after the tail insert, so it reports what actually landed.
    let stopped = ev("recorder_stopped", "core", format!("inserted={} dropped_events={session_dropped} storage_dropped={}", writes.inserted, writes.dropped));
    writes.insert_final(&mut conn, session, origin, &mut vec![(origin.elapsed().as_nanos() as i64, stopped)]);
    let inserted = writes.inserted;
    let all_dropped = session_dropped + writes.dropped;
    let close = finish_session(&conn, session, all_dropped, inserted);
    if close.is_ok() { optimize(&conn); }
    log_out!("stopped session={session} inserted={inserted} dropped_events={session_dropped} storage_dropped={} interrupted={}", writes.dropped, STOP.load(Ordering::SeqCst));
    close?; // systemd/scripts must see a failed close, after the honest summary
    Ok(())
}
