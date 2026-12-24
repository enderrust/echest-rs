//! `echest report`.

use std::collections::HashMap;
use std::io::Write;
use std::path::Path;
use rusqlite::{OptionalExtension, params};
use crate::analysis::{ProcCpu, cpu_totals, peak_rates};
use crate::db::{latest_session, open_db_readonly};
use crate::output::{CmdResult, printable};
use crate::time::fmt_time;

/// Limits that keep a report of a day-long session readable.
const REPORT_MAX_FLAGS: usize = 50;
const REPORT_MAX_EVENTS: i64 = 100;
/// Summarize one session. Streams its rows: long sessions have millions.
pub fn cmd_report(path: &Path, session: Option<i64>, out: &mut impl Write) -> CmdResult {
    let conn = open_db_readonly(path)?;
    let session = latest_session(&conn, session)?;
    if session == 0 { outln!(out, "no sessions"); return Ok(()); }
    let (started, ended): (i64, Option<i64>) = conn.query_row("SELECT started_at_unix_ns,ended_at_unix_ns FROM sessions WHERE id=?1", params![session], |r| Ok((r.get(0)?, r.get(1)?)))?;
    outln!(out, "# Echest report\nsession={session}\nstart={}\nend={}",
        fmt_time(started), ended.map(fmt_time).unwrap_or_else(|| "OPEN/interrupted (gap after last sample)".into()));
    outln!(out, "\n## Collector health (per metric: samples, unavailable rows)");
    // Two queries, each answered from an index alone (idx_m, idx_m_bad).
    let bad: HashMap<String, i64> = conn.prepare("SELECT metric,COUNT(*) FROM metrics WHERE session_id=?1 AND quality<>'ok' GROUP BY metric")?
        .query_map(params![session], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?;
    let mut st = conn.prepare("SELECT metric,COUNT(*) FROM metrics WHERE session_id=?1 GROUP BY metric ORDER BY metric")?;
    let rows = st.query_map(params![session], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
    for r in rows { let (mname, n) = r?; let bad = bad.get(&mname).copied().unwrap_or(0); outln!(out, "{mname}: samples={n} unavailable={bad}"); }
    drop(st);
    // Derived CPU busy% between consecutive aggregate samples (correlation only, not causation).
    // Streamed straight from the cursor: a weeks-old session must not need
    // a whole-session Vec in memory just to print a report.
    let by_t = {
        // GLOB (not LIKE) uses idx_m's metric range; cpu_totals keys by elapsed,
        // so SQL ORDER BY would only add a sort.
        let mut st = conn.prepare("SELECT elapsed_ns,metric,value FROM metrics WHERE session_id=?1 AND metric GLOB 'cpu.*_ticks' AND value IS NOT NULL")?;
        let rows = st.query_map(params![session], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, f64>(2)?)))?;
        cpu_totals(rows)?
    };
    let pts: Vec<_> = by_t.iter().collect();
    outln!(out, "\n## Derived CPU busy% (from counter deltas; periods >50% busy flagged; correlations, not proven cause)");
    let mut sum = 0.0; let mut cnt = 0; let mut maxbusy = 0.0f64;
    let mut busy_runs: Vec<(i64, i64, f64)> = Vec::new(); // (from, to, peak): a line per second would bury the report
    for w in pts.windows(2) {
        let (dt, di) = (w[1].1 .0 - w[0].1 .0, w[1].1 .1 - w[0].1 .1);
        if dt > 0.0 {
            // iowait may decrease (proc(5)) and counters can reset: clamp.
            let busy = ((dt - di) / dt * 100.0).clamp(0.0, 100.0);
            sum += busy; cnt += 1; maxbusy = maxbusy.max(busy);
            if busy > 50.0 {
                match busy_runs.last_mut() {
                    Some(run) if run.1 == *w[0].0 => { run.1 = *w[1].0; run.2 = run.2.max(busy); }
                    _ => busy_runs.push((*w[0].0, *w[1].0, busy)),
                }
            }
        }
    }
    for (from, to, peak) in busy_runs.iter().take(REPORT_MAX_FLAGS) {
        outln!(out, "FLAG cpu_busy={peak:.1}% peak from +{}s to +{}s", from / 1_000_000_000, to / 1_000_000_000);
    }
    if busy_runs.len() > REPORT_MAX_FLAGS { outln!(out, "... {} more busy periods", busy_runs.len() - REPORT_MAX_FLAGS); }
    if cnt > 0 { outln!(out, "cpu busy avg={:.1}% max_interval={maxbusy:.1}% intervals={cnt}", sum / cnt as f64); }
    // Memory low-water mark, with when it happened.
    // Latest non-null total (not the first sample): hotplug changes it, and a
    // missing total must not silently suppress the whole memory section.
    let total: Option<f64> = conn.query_row("SELECT value FROM metrics WHERE session_id=?1 AND metric='mem.total_bytes' AND value IS NOT NULL ORDER BY elapsed_ns DESC LIMIT 1", params![session], |r| r.get(0)).optional()?;
    // One streamed pass finds the low-water mark and when it happened; the old
    // MIN(value) plus ORDER BY value ASC LIMIT 1 scanned the same rows twice.
    let mut low: Option<(f64, i64)> = None;
    {
        let mut st = conn.prepare("SELECT elapsed_ns,value FROM metrics WHERE session_id=?1 AND metric='mem.available_bytes' AND value IS NOT NULL")?;
        let rows = st.query_map(params![session], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?)))?;
        for r in rows {
            let (at, v) = r?;
            if low.is_none_or(|(mn, _)| v < mn) { low = Some((v, at)); }
        }
    }
    if let (Some((mn, at)), Some(tot)) = (low, total) {
        if tot > 0.0 {
            outln!(out, "\nmemory available min={:.1}% of total at +{}s", mn / tot * 100.0, at / 1_000_000_000);
            if mn / tot < 0.10 { outln!(out, "FLAG mem_available={:.1}% at +{}s", mn / tot * 100.0, at / 1_000_000_000); }
        }
    }
    // Peak disk rates per device from 1s counter deltas (derived, like CPU busy).
    {
        let (peaks, disk_flags) = {
            // idx_m order (metric, elapsed); labels are not needed for the sort
            // and forced a temp b-tree.
            let mut st = conn.prepare("SELECT labels,metric,elapsed_ns,value FROM metrics WHERE session_id=?1 AND metric IN ('disk.read_bytes','disk.write_bytes') AND value IS NOT NULL ORDER BY metric,elapsed_ns")?;
            let rows = st.query_map(params![session], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, f64>(3)?)))?;
            peak_rates(rows)?
        };
        if !peaks.is_empty() {
            outln!(out, "\n## Peak disk rates (counter deltas; parent+partition counters overlap, do not sum)");
            for ((dev, metric), (rate, at)) in &peaks {
                outln!(out, "{dev} {metric} peak={:.1} MB/s at +{}s", rate / 1e6, at / 1_000_000_000);
            }
            for ((dev, metric), rate, at) in &disk_flags {
                outln!(out, "FLAG {dev} {metric}={:.1} MB/s at +{}s", rate / 1e6, at / 1_000_000_000);
            }
        }
    }
    let mut procs = ProcCpu::default();
    {
        let mut st = conn.prepare("SELECT payload FROM events WHERE session_id=?1 AND kind='process_start'")?;
        let mut rows = st.query(params![session])?;
        while let Some(r) = rows.next()? { procs.started(r.get_ref(0)?.as_str()?); }
        let mut st = conn.prepare("SELECT labels,value FROM metrics WHERE session_id=?1 AND metric='process.cpu_ticks' AND value IS NOT NULL ORDER BY elapsed_ns")?;
        let mut rows = st.query(params![session])?;
        while let Some(r) = rows.next()? { procs.sample(r.get_ref(0)?.as_str()?, r.get(1)?); }
    }
    outln!(out, "\n## Top processes by CPU ticks used (identity=pid+starttime)");
    for (comm, (pid, starttime), ticks) in procs.top(10) {
        outln!(out, "{} [pid={pid} starttime={starttime}]: +{ticks:.0} ticks", printable(comm));
    }
    outln!(out, "\n## Events (count per kind)");
    let mut total = 0;
    {
        let mut st = conn.prepare("SELECT kind,COUNT(*) FROM events WHERE session_id=?1 GROUP BY kind ORDER BY COUNT(*) DESC,kind")?;
        let mut rows = st.query(params![session])?;
        while let Some(r) = rows.next()? {
            let n: i64 = r.get(1)?;
            total += n;
            outln!(out, "{}: {n}", printable(r.get_ref(0)?.as_str()?));
        }
    }
    if total > REPORT_MAX_EVENTS {
        outln!(out, "\n## Latest {REPORT_MAX_EVENTS} of {total} events ('echest timeline --kind event' has them all)");
    } else {
        outln!(out, "\n## All events");
    }
    let mut st = conn.prepare("SELECT wall_unix_ns,kind,payload FROM (SELECT id,elapsed_ns,wall_unix_ns,kind,payload FROM events WHERE session_id=?1 ORDER BY elapsed_ns DESC,id DESC LIMIT ?2) ORDER BY elapsed_ns,id")?;
    let rows = st.query_map(params![session, REPORT_MAX_EVENTS], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)))?;
    for r in rows { let (w, k, p) = r?; outln!(out, "{} EVENT {} {}", fmt_time(w), printable(&k), printable(&p)); }
    outln!(out, "\n## Limitations\n- Gaps show as unavailable/missing rows or OPEN session end; never read as zero.\n- process.* rows emit only on change; absence means unchanged, not unavailable.\n- process_snapshot at session start stands in for pre-existing processes (no per-process start events).\n- Correlations above do not prove causation.\n- No cmdline/env/window titles collected by default.");
    Ok(())
}
