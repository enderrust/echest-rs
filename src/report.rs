//! `echest report`.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;
use rusqlite::{Connection, params};
use crate::analysis::{CpuByTime, DISK_FLAG_RATE, DiskFlags, DiskPeaks, MAX_DISK_FLAGS, ProcCpu, RateTrack, add_cpu, device_name};
use crate::db::{latest_session, open_snapshot};
use crate::output::{CmdResult, printable};
use crate::time::fmt_time;

/// Limits that keep a report of a day-long session readable.
const REPORT_MAX_FLAGS: usize = 50;
const REPORT_MAX_EVENTS: i64 = 100;
/// Everything the report derives from the readings.
#[derive(Default)]
struct Scan {
    health: BTreeMap<String, (i64, i64)>, // metric -> (readings, unavailable ones)
    cpu: CpuByTime,
    mem_low: Option<(f64, i64)>, // (bytes available, when)
    mem_total: Option<f64>,      // latest one: hotplug changes it
    disk_peaks: DiskPeaks,
    disk_flags: DiskFlags,
    procs: ProcCpu,
}
/// What to do with the readings of a series.
enum Role { Cpu, MemAvailable, MemTotal, Disk(RateTrack), Process(Option<ProcessTicks>), Other }
type ProcessTicks = ((i64, f64), (i64, f64)); // first and latest reading: (time, ticks)
struct Series { id: i64, metric: String, labels: String, readings: i64, bad: i64, role: Role }
impl Series {
    fn new(id: i64, metric: String, labels: String) -> Self {
        let role = match metric.as_str() {
            "mem.available_bytes" => Role::MemAvailable,
            "mem.total_bytes" => Role::MemTotal,
            "disk.read_bytes" | "disk.write_bytes" => Role::Disk(RateTrack::default()),
            "process.cpu_ticks" => Role::Process(None),
            m if m.starts_with("cpu.") && m.ends_with("_ticks") => Role::Cpu,
            _ => Role::Other,
        };
        Self { id, metric, labels, readings: 0, bad: 0, role }
    }
}
/// Walk the session once. Long ones have millions of readings, so whatever
/// depends only on the series (names, labels, what to compute) is worked out
/// before or after, and nothing is kept per reading except the CPU totals.
fn scan(conn: &Connection, session: i64) -> rusqlite::Result<Scan> {
    let mut series: Vec<Series> = conn.prepare("SELECT id,metric,labels FROM series WHERE session_id=?1 ORDER BY id")?
        .query_map([session], |r| Ok(Series::new(r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<Result<_, _>>()?;
    // id -> position in `series`, as a table: a session's ids lie close together.
    let first_id = series.first().map_or(0, |s| s.id);
    let mut position = vec![u32::MAX; series.last().map_or(0, |s| (s.id - first_id) as usize + 1)];
    for (i, s) in series.iter().enumerate() { position[(s.id - first_id) as usize] = i as u32; }

    let mut s = Scan::default();
    let mut st = conn.prepare("SELECT elapsed_ns,series_id,value FROM samples WHERE session_id=?1 ORDER BY elapsed_ns,series_id")?;
    let mut rows = st.query([session])?;
    while let Some(r) = rows.next()? {
        let (at, id, value): (i64, i64, Option<f64>) = (r.get(0)?, r.get(1)?, r.get(2)?);
        let Some(e) = position.get((id - first_id) as usize).and_then(|&i| series.get_mut(i as usize)) else { continue };
        e.readings += 1;
        let Some(v) = value else { e.bad += 1; continue };
        match &mut e.role {
            Role::Cpu => add_cpu(&mut s.cpu, at, &e.metric, v),
            Role::MemAvailable => if s.mem_low.is_none_or(|(low, _)| v < low) { s.mem_low = Some((v, at)); },
            Role::MemTotal => s.mem_total = Some(v),
            Role::Disk(track) => if let Some(rate) = track.add(at, v) {
                if rate > DISK_FLAG_RATE && s.disk_flags.len() < MAX_DISK_FLAGS {
                    s.disk_flags.push(((device_name(&e.labels).to_string(), e.metric.clone()), rate, at));
                }
            },
            Role::Process(ticks) => ticks.get_or_insert(((at, v), (at, v))).1 = (at, v),
            Role::Other => {}
        }
    }

    let mut st = conn.prepare("SELECT payload FROM events WHERE session_id=?1 AND kind='process_start'")?;
    let mut rows = st.query([session])?;
    while let Some(r) = rows.next()? { s.procs.started(r.get_ref(0)?.as_str()?); }
    for e in series.into_iter().filter(|e| e.readings > 0) {
        match e.role {
            Role::Process(Some((first, last))) => s.procs.add(&e.labels, first, last),
            Role::Disk(RateTrack { peak: Some(peak), .. }) => { s.disk_peaks.insert((device_name(&e.labels).to_string(), e.metric.clone()), peak); }
            _ => {}
        }
        let h = s.health.entry(e.metric).or_default();
        h.0 += e.readings;
        h.1 += e.bad;
    }
    Ok(s)
}
/// Summarize one session.
pub fn cmd_report(path: &Path, session: Option<i64>, out: &mut impl Write) -> CmdResult {
    let conn = open_snapshot(path)?;
    let session = latest_session(&conn, session)?;
    if session == 0 { outln!(out, "no sessions"); return Ok(()); }
    let (started, ended): (i64, Option<i64>) = conn.query_row("SELECT started_at_unix_ns,ended_at_unix_ns FROM sessions WHERE id=?1", params![session], |r| Ok((r.get(0)?, r.get(1)?)))?;
    outln!(out, "# Echest report\nsession={session}\nstart={}\nend={}",
        fmt_time(started), ended.map(fmt_time).unwrap_or_else(|| "OPEN/interrupted (gap after last sample)".into()));
    let Scan { health, cpu, mem_low, mem_total, disk_peaks, disk_flags, procs } = scan(&conn, session)?;
    outln!(out, "\n## Collector health (per metric: samples, unavailable rows)");
    for (metric, (n, bad)) in &health { outln!(out, "{metric}: samples={n} unavailable={bad}"); }
    // Derived CPU busy% between consecutive aggregate samples (correlation only, not causation).
    let pts: Vec<_> = cpu.iter().collect();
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
    if let (Some((mn, at)), Some(tot)) = (mem_low, mem_total) {
        if tot > 0.0 {
            outln!(out, "\nmemory available min={:.1}% of total at +{}s", mn / tot * 100.0, at / 1_000_000_000);
            if mn / tot < 0.10 { outln!(out, "FLAG mem_available={:.1}% at +{}s", mn / tot * 100.0, at / 1_000_000_000); }
        }
    }
    // Peak disk rates per device from 1s counter deltas (derived, like CPU busy).
    if !disk_peaks.is_empty() {
        outln!(out, "\n## Peak disk rates (counter deltas; parent+partition counters overlap, do not sum)");
        for ((dev, metric), (rate, at)) in &disk_peaks {
            outln!(out, "{dev} {metric} peak={:.1} MB/s at +{}s", rate / 1e6, at / 1_000_000_000);
        }
        for ((dev, metric), rate, at) in &disk_flags {
            outln!(out, "FLAG {dev} {metric}={:.1} MB/s at +{}s", rate / 1e6, at / 1_000_000_000);
        }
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
