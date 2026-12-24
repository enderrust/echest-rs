//! `echest watch`.

use std::io::Write;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::Duration;
use rusqlite::params;
use crate::analysis::{cpu_totals, peak_rates};
use crate::db::{latest_session, open_db_readonly};
use crate::output::printable;
use crate::signal::{STOP, install_signals};
use crate::time::{fmt_time, now_ns};

/// Lightweight live view without raw terminal mode, so its output can be
/// scrolled and copied (`tui` is the interactive one). Clears the screen and reprints a summary every 2s, Ctrl-C
/// to exit.
pub fn cmd_watch(path: &Path) -> Result<(), Box<dyn std::error::Error>> {
    install_signals();
    let conn = open_db_readonly(path)?;
    let mut first = true;
    while !STOP.load(Ordering::SeqCst) {
        let mut out = format!("\x1b[HEchest watch — {} (Ctrl-C to exit)\n", fmt_time(now_ns()));
        let session = latest_session(&conn, None)?;
        if session == 0 {
            out += "no sessions recorded yet\n";
        } else {
            out += &format!("session={session}\n");
            // CPU: last ~20 aggregate samples, busy% of final interval.
            let mut cpu_rows: Vec<(i64, String, f64)> = Vec::new();
            {
                let mut st = conn.prepare_cached("SELECT elapsed_ns,metric,value FROM metrics WHERE session_id=?1 AND metric LIKE 'cpu.%_ticks' AND value IS NOT NULL ORDER BY elapsed_ns DESC LIMIT 200")?;
                let rows = st.query_map(params![session], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, f64>(2)?)))?;
                for r in rows { cpu_rows.push(r?); }
            }
            cpu_rows.reverse();
            let by_t = cpu_totals(cpu_rows.into_iter().map(Ok))?;
            let pts: Vec<_> = by_t.iter().collect();
            if pts.len() >= 2 {
                let (dt, di) = (pts[pts.len() - 1].1 .0 - pts[pts.len() - 2].1 .0, pts[pts.len() - 1].1 .1 - pts[pts.len() - 2].1 .1);
                if dt > 0.0 { out += &format!("cpu busy (last interval) {:.1}%\n", (dt - di) / dt * 100.0); }
            }
            let mut mem_st = conn.prepare_cached("SELECT (SELECT value FROM metrics WHERE session_id=?1 AND metric='mem.available_bytes' AND value IS NOT NULL ORDER BY elapsed_ns DESC LIMIT 1),(SELECT value FROM metrics WHERE session_id=?1 AND metric='mem.total_bytes' ORDER BY elapsed_ns DESC LIMIT 1)")?;
            if let Ok((avail, total)) = mem_st.query_row(params![session], |r| Ok((r.get::<_, Option<f64>>(0)?, r.get::<_, Option<f64>>(1)?))) {
                if let (Some(a), Some(t)) = (avail, total) {
                    if t > 0.0 { out += &format!("memory available {:.1}%\n", a / t * 100.0); }
                }
            }
            // Disk: peaks over just the recent window.
            let mut drows: Vec<(String, String, i64, f64)> = Vec::new();
            {
                let mut st = conn.prepare_cached("SELECT labels,metric,elapsed_ns,value FROM metrics WHERE session_id=?1 AND metric IN ('disk.read_bytes','disk.write_bytes') AND value IS NOT NULL ORDER BY elapsed_ns DESC LIMIT 400")?;
                let rows = st.query_map(params![session], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, f64>(3)?)))?;
                for r in rows { drows.push(r?); }
            }
            drows.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
            let (peaks, _) = peak_rates(drows.into_iter().map(Ok))?;
            for ((dev, metric), (rate, _)) in &peaks {
                if *rate > 0.0 { out += &format!("{dev} {metric} peak(recent) {:.1} MB/s\n", rate / 1e6); }
            }
            // Latest events.
            let mut evs: Vec<(i64, String, String)> = Vec::new();
            {
                let mut st = conn.prepare_cached("SELECT wall_unix_ns,kind,payload FROM events WHERE session_id=?1 ORDER BY elapsed_ns DESC LIMIT 8")?;
                let rows = st.query_map(params![session], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)))?;
                for r in rows { evs.push(r?); }
            }
            evs.reverse();
            out += "latest events:\n";
            for (w, k, p) in &evs { out += &format!("  {} {} {}\n", fmt_time(*w), printable(k), printable(p)); }
        }
        // Repaint in place (home + overwrite each line): the old full clear
        // every 2s flickered and destroyed scrollback/copyability.
        let mut frame = String::with_capacity(out.len() + 256);
        if first { frame.push_str("\x1b[2J"); first = false; }
        for line in out.lines() {
            frame.push_str(line);
            frame.push_str("\x1b[K\n");
        }
        frame.push_str("\x1b[J");
        let mut so = std::io::stdout();
        so.write_all(frame.as_bytes())?;
        so.flush()?;
        for _ in 0..10 {
            if STOP.load(Ordering::SeqCst) { break; }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
    Ok(())
}
