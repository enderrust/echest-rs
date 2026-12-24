//! `echest freeze`.

use std::io::Write;
use std::path::Path;
use rusqlite::params;
use crate::analysis::{counter_delta, cpu_busy_in};
use crate::db::{TickWalk, latest_session, open_db_readonly, series_ids};
use crate::output::CmdResult;
use crate::time::fmt_time;

/// Share of a period that work must have spent waiting before we blame it.
const PRESSURE_SHARE: f64 = 0.4;
/// Swapped pages per second that count as thrashing: 4 MB/s. Any busy system
/// moves a few pages now and then.
const THRASH_PAGES_PER_S: f64 = 1000.0;
/// Merge back-to-back intervals in which a cumulative "stalled µs" counter grew
/// by at least PRESSURE_SHARE of the time, keeping runs of `min_ns` or longer.
/// Intervals over `gap_ns` are left out: those are stalls and listed as such.
fn pressure_runs(samples: &[(i64, f64)], min_ns: i64, gap_ns: i64) -> Vec<(i64, i64)> {
    let mut runs: Vec<(i64, i64)> = Vec::new();
    for w in samples.windows(2) {
        let ((from, a), (to, b)) = (w[0], w[1]);
        let dt = to - from;
        if dt <= 0 || dt > gap_ns || (b - a) * 1000.0 < dt as f64 * PRESSURE_SHARE { continue; }
        match runs.last_mut() {
            Some(r) if r.1 == from => r.1 = to,
            _ => runs.push((from, to)),
        }
    }
    runs.retain(|(from, to)| to - from >= min_ns);
    runs
}
/// Find periods in which the desktop was probably stuck, two ways:
/// - stall: a gap in the samples, so even the recorder could not run. The
///   cumulative counters read after it still tell what happened during it.
/// - slowdown: the recorder kept up, but the kernel reports everything that
///   wanted to run was waiting for memory.
///
/// Suspend shows up as neither: elapsed_ns comes from CLOCK_MONOTONIC, which
/// stops while the machine sleeps.
pub fn cmd_freeze(path: &Path, session: Option<i64>, gap_seconds: i64, out: &mut impl Write) -> CmdResult {
    let conn = open_db_readonly(path)?;
    let session = latest_session(&conn, session)?;
    if session == 0 { outln!(out, "no sessions"); return Ok(()); }
    // +0.5s tolerance: the 1s collector has scheduling jitter and a nominal
    // 1s interval must not be reported as a stall.
    let min_ns = gap_seconds.saturating_mul(1_000_000_000);
    let gap_ns = min_ns.saturating_add(500_000_000);
    // cpu.idle_ticks is collected every second: the reference heartbeat.
    let beat_ids = series_ids(&conn, session, "cpu.idle_ticks")?;
    let pressure_ids = series_ids(&conn, session, "psi.memory.full.total_us")?;
    let (mut found, mut last_beat): (Vec<(i64, i64, &str)>, Option<i64>) = (Vec::new(), None);
    let mut pressure: Vec<(i64, f64)> = Vec::new();
    let mut walk = TickWalk::new(&conn, session, false)?;
    let mut at = i64::MIN;
    while let Some(t) = walk.next(at)? {
        at = t;
        for id in &beat_ids {
            if !matches!(walk.get(t, *id)?, Some((Some(_), _))) { continue; }
            if let Some(from) = last_beat.filter(|from| t - from > gap_ns) { found.push((from, t, "stall")); }
            last_beat = Some(t);
        }
        for id in &pressure_ids {
            if let Some((Some(v), _)) = walk.get(t, *id)? { pressure.push((t, v)); }
        }
    }
    let stalls = found.len();
    found.extend(pressure_runs(&pressure, min_ns, gap_ns).into_iter().map(|(from, to)| (from, to, "slowdown")));
    if found.is_empty() {
        outln!(out, "no stalls found in session {session} (no sample gap or memory pressure > {gap_seconds}s)");
        return Ok(());
    }
    outln!(out, "# Echest stalls\nsession={session}\nthreshold={gap_seconds}s\nstalls={stalls} slowdowns={}", found.len() - stalls);
    found.sort_unstable();
    for (i, &(from, to, what)) in found.iter().enumerate() {
        let dur = (to - from) as f64 / 1e9;
        let wall: i64 = conn.prepare_cached("SELECT started_at_unix_ns+?2+1000000*(SELECT wall_shift_ms FROM samples WHERE session_id=?1 AND elapsed_ns=?2 LIMIT 1) FROM sessions WHERE id=?1")?
            .query_row(params![session, from], |r| r.get(0))?;
        outln!(out, "\n## {what} {} at {} (+{:.1}s), lasted {dur:.1}s", i + 1, fmt_time(wall), from as f64 / 1e9);
        let mut suspects: Vec<String> = Vec::new();
        for (label, metric) in [("memory full", "psi.memory.full.total_us"), ("io full", "psi.io.full.total_us"), ("cpu some", "psi.cpu.some.total_us")] {
            if let Some(d) = counter_delta(&conn, session, metric, from, to) {
                let secs = d / 1e6;
                outln!(out, "  psi {label}: {secs:.1}s stalled");
                if secs >= dur * PRESSURE_SHARE { suspects.push(format!("{label} pressure")); }
            }
        }
        if let Some(busy) = cpu_busy_in(&conn, session, from, to) {
            outln!(out, "  cpu busy: {busy:.0}%");
            if busy > 80.0 { suspects.push("cpu saturation".into()); }
        }
        for (label, metric) in [("swap in", "vm.swap_in_pages"), ("swap out", "vm.swap_out_pages"), ("major faults", "vm.major_faults"), ("oom kills", "vm.oom_kill")] {
            if let Some(d) = counter_delta(&conn, session, metric, from, to).filter(|d| *d > 0.0) {
                outln!(out, "  {label}: +{d:.0}");
                if metric.starts_with("vm.swap") && d / dur >= THRASH_PAGES_PER_S { suspects.push("swap thrash".into()); }
                if metric == "vm.oom_kill" { suspects.push("OOM killer".into()); }
            }
        }
        suspects.dedup(); // swap in and swap out name the same suspect
        outln!(out, "  likely: {}", if suspects.is_empty() { "no pressure signal; the recorder was paused or not scheduled".to_string() } else { suspects.join(", ") });
        outln!(out, "  look closer: echest tui --session {session} --since {} --until {}", (from / 1_000_000_000 - 10).max(0), to / 1_000_000_000 + 10);
    }
    outln!(out, "\n## Limitations\n- Counters are cumulative: the deltas cover the whole period, not a per-second profile.\n- Explains user-space slowness; kernel panics need pstore/kdump.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pressure_runs_merge_and_filter() {
        let s = 1_000_000_000i64;
        // µs stalled so far, sampled every second: quiet, 4s of ~70%, quiet, 1s blip.
        let v = [0.0, 0.0, 7e5, 14e5, 21e5, 28e5, 28e5, 28e5, 36e5, 36e5];
        let samples: Vec<(i64, f64)> = v.iter().enumerate().map(|(i, v)| (i as i64 * s, *v)).collect();
        assert_eq!(pressure_runs(&samples, 3 * s, 3 * s + s / 2), vec![(s, 5 * s)]);
        // A sample gap is a stall, not a slowdown, however bad the pressure was.
        assert!(pressure_runs(&[(0, 0.0), (8 * s, 65e5)], 3 * s, 3 * s + s / 2).is_empty());
        assert!(pressure_runs(&[], s, s).is_empty());
    }
}
