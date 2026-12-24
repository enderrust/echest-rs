//! The rows held in memory and the summary derived from them.

use rusqlite::{Connection, params};
use crate::analysis::{ProcCpu, cpu_totals, peak_rates};
use crate::db::latest_session;
use crate::timeline::{TimelineFilter, TimelineRow, load_timeline};
use super::severity::{severity_at, severity_maps_with_cpu};

pub struct Summary {
    pub duration_s: f64,
    pub cpu_peak: Option<(f64, i64)>,      // (% busy, elapsed_ns)
    pub mem_min: Option<(f64, i64)>,       // (% available, elapsed_ns)
    pub disk_peak: Option<(String, f64, i64)>, // (dev, MB/s, elapsed_ns) write peak
    pub top_procs: Vec<(String, f64)>,   // (comm, cpu ticks used), desc, max 3
    pub cpu_buckets: Vec<f64>,
}
/// One pass over CPU counter rows, shared by peak, buckets and severity.
#[derive(Default)]
pub struct CpuSeries {
    pub busy: std::collections::BTreeMap<i64, f64>, // interval end elapsed -> busy fraction 0..1
    pub intervals: Vec<(i64, i64, f64)>,            // (start, end, raw busy %) in time order
}
pub fn cpu_series(rows: &[TimelineRow]) -> CpuSeries {
    let mut cpu_rows: Vec<(i64, String, f64)> = Vec::new();
    for r in rows {
        if r.is_metric && r.name.starts_with("cpu.") && r.name.ends_with("_ticks") {
            if let Some(v) = r.value { cpu_rows.push((r.elapsed, r.name.clone(), v)); }
        }
    }
    let mut s = CpuSeries::default();
    let Ok(by_t) = cpu_totals(cpu_rows.into_iter().map(Ok)) else { return s };
    let pts: Vec<_> = by_t.iter().collect();
    for w in pts.windows(2) {
        let (dt, di) = (w[1].1 .0 - w[0].1 .0, w[1].1 .1 - w[0].1 .1);
        if dt > 0.0 {
            let busy = (dt - di) / dt * 100.0;
            s.busy.insert(*w[1].0, (busy / 100.0).clamp(0.0, 1.0));
            s.intervals.push((*w[0].0, *w[1].0, busy));
        } else {
            // Keep the interval for the bucket layout (it contributes 0), as before.
            s.intervals.push((*w[0].0, *w[1].0, 0.0));
        }
    }
    s
}
fn cpu_buckets_from(cpu: &CpuSeries) -> Vec<f64> {
    // Per-second CPU busy buckets from the precomputed intervals.
    let Some(&(start, _, _)) = cpu.intervals.first() else { return Vec::new() };
    let mut buckets: Vec<f64> = Vec::new();
    for &(st, _, busy) in &cpu.intervals {
        let idx = ((st - start) / 1_000_000_000).max(0) as usize; // bucket = second the interval starts in
        if idx >= buckets.len() { buckets.resize(idx + 1, 0.0); }
        buckets[idx] = buckets[idx].max(busy);
    }
    buckets
}
#[cfg(test)]
fn cpu_buckets(rows: &[TimelineRow]) -> Vec<f64> { cpu_buckets_from(&cpu_series(rows)) }
fn summarize_with_cpu(rows: &[TimelineRow], cpu: &CpuSeries) -> Summary {
    let duration_s = rows.last().map(|r| r.elapsed as f64 / 1e9).unwrap_or(0.0);
    // CPU peak interval (same counter math as report), from the shared series.
    let mut cpu_peak: Option<(f64, i64)> = None;
    for (&el, &frac) in &cpu.busy {
        let busy = frac * 100.0;
        if cpu_peak.is_none_or(|(p, _)| busy > p) { cpu_peak = Some((busy, el)); }
    }
    // Min by raw bytes (compare like with like), pct computed once total is known.
    // Latest total: hotplug changes it, and severity_maps also uses the last one.
    let mem_total = rows.iter().rev().find(|r| r.is_metric && r.name == "mem.total_bytes").and_then(|r| r.value).unwrap_or(0.0);
    let mem_min = if mem_total > 0.0 {
        rows.iter().filter(|r| r.is_metric && r.name == "mem.available_bytes")
            .filter_map(|r| r.value.map(|v| (v, r.elapsed)))
            .min_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal))
            .map(|(v, el)| (v / mem_total * 100.0, el))
    } else { None };
    let (peaks, _) = peak_rates(rows.iter().filter(|r| r.is_metric && (r.name == "disk.write_bytes" || r.name == "disk.read_bytes")).map(|r| Ok((r.labels.clone(), r.name.clone(), r.elapsed, r.value.unwrap_or(0.0))))).unwrap_or_default();
    let disk_peak = peaks.iter().filter(|((_, m), _)| m == "disk.write_bytes")
        .max_by(|a, b| a.1 .0.partial_cmp(&b.1 .0).unwrap_or(std::cmp::Ordering::Equal).then(b.0 .0.len().cmp(&a.0 .0.len())))
        .map(|((dev, _), (rate, el))| (dev.clone(), *rate / 1e6, *el));
    let mut procs = ProcCpu::default();
    for r in rows {
        if !r.is_metric && r.name == "process_start" { procs.started(&r.payload); }
        else if r.is_metric && r.name == "process.cpu_ticks" { if let Some(v) = r.value { procs.sample(&r.labels, v); } }
    }
    let top_procs: Vec<(String, f64)> = procs.top(3).into_iter().map(|(comm, _, used)| (comm.to_string(), used)).collect();
    Summary { duration_s, cpu_peak, mem_min, disk_peak, top_procs, cpu_buckets: cpu_buckets_from(cpu) }
}
#[cfg(test)]
pub fn summarize(rows: &[TimelineRow]) -> Summary { summarize_with_cpu(rows, &cpu_series(rows)) }
/// The loaded rows of a session and everything derived from them once.
pub struct Loaded {
    pub session: i64,
    pub session_open: bool,
    pub summary: Summary,
    pub rows: Vec<TimelineRow>,
    // Rows' search text, lowercased once: built on the first non-empty filter
    // only, so an unfiltered reload never pays for it.
    pub hay: Option<Vec<String>>,
    pub sev: Vec<f64>,    // severity per row, precomputed: severity_at per marker per frame was costly
    pub row_text: Vec<Option<String>>, // formatted row text, filled lazily and dropped on reload
    pub truncated: bool,
}
/// Rows held in memory. About 10 minutes of a busy desktop.
const MAX_ROWS: usize = 50_000;
/// At most MAX_ROWS rows, and whether more exist. The newest ones, because the
/// end of a session is where a freeze or crash is; with --since, the first ones
/// from there.
fn load_window(conn: &Connection, session: i64, filter: &TimelineFilter) -> Result<(Vec<TimelineRow>, bool), Box<dyn std::error::Error>> {
    let newest = filter.since_ns.is_none();
    let mut rows = load_timeline(conn, session, MAX_ROWS, newest, filter)?;
    let excess = rows.len().saturating_sub(MAX_ROWS);
    if newest { rows.drain(..excess); } else { rows.truncate(MAX_ROWS); }
    Ok((rows, excess > 0))
}
/// Identity of a row that survives a reload, unlike its index.
pub type RowKey = (bool, i64, i64);
pub fn row_key(r: &TimelineRow) -> RowKey { (r.is_metric, r.elapsed, r.id) }
/// Load a session (the newest if none is given) and derive summary and severity.
pub fn load(conn: &Connection, session_want: Option<i64>, filter: &TimelineFilter) -> Result<Loaded, Box<dyn std::error::Error>> {
    let empty = || Loaded { session: 0, session_open: false, summary: summarize_with_cpu(&[], &CpuSeries::default()), rows: Vec::new(), hay: None, sev: Vec::new(), row_text: Vec::new(), truncated: false };
    let session = latest_session(conn, session_want)?;
    if session == 0 { return Ok(empty()); }
    // A failed lookup must not render an unknown session as "live".
    let session_open = conn.query_row("SELECT ended_at_unix_ns FROM sessions WHERE id=?1", params![session], |r| r.get::<_, Option<i64>>(0)).map(|r| r.is_none()).unwrap_or(false);
    let (rows, truncated) = load_window(conn, session, filter)?;
    // The summary covers all metrics of the loaded time window, not just what
    // --metric/--kind let through. Without those the rows are the same, so they
    // are not loaded a second time on every auto-refresh.
    // One CPU pass feeds peak, buckets and severity maps.
    let (summary, sev_maps) = if filter.metric.is_none() && filter.kind.is_none() {
        let cpu = cpu_series(&rows);
        (summarize_with_cpu(&rows, &cpu), severity_maps_with_cpu(&rows, &cpu))
    } else {
        let (summary_rows, _) = load_window(conn, session, &TimelineFilter { metric: None, kind: None, ..filter.clone() })?;
        let cpu = cpu_series(&summary_rows);
        (summarize_with_cpu(&summary_rows, &cpu), severity_maps_with_cpu(&summary_rows, &cpu)) // cached: rebuild per frame would cap animation fps
    };
    let sev = rows.iter().map(|r| severity_at(&sev_maps, r)).collect();
    let row_text = vec![None; rows.len()];
    Ok(Loaded { session, session_open, summary, rows, hay: None, sev, row_text, truncated })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::fixtures::mrow;
    #[test]
    fn long_sessions_load_the_newest_rows() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(crate::db::SCHEMA).unwrap();
        conn.execute_batch("INSERT INTO sessions(id,started_at_unix_ns,schema_version) VALUES(1,0,1);
            WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i+1 FROM n WHERE i<59999)
            INSERT INTO samples(session_id,elapsed_ns,series_id,value) SELECT 1,i*1000000000,1,i FROM n;
            INSERT INTO series(id,session_id,metric,labels,unit) VALUES(1,1,'x','','');
            INSERT INTO events(session_id,elapsed_ns,wall_unix_ns,kind,source) VALUES(1,5,0,'early','t'),(1,59999000000000,59999000000000,'late','t');").unwrap();
        let sec = |r: &TimelineRow| r.elapsed / 1_000_000_000;
        let (rows, cut) = load_window(&conn, 1, &TimelineFilter::default()).unwrap();
        assert!(cut && rows.len() == MAX_ROWS);
        assert_eq!((sec(&rows[0]), rows.last().unwrap().name.as_str()), (10_001, "late"));
        assert!(rows.windows(2).all(|w| w[0].elapsed <= w[1].elapsed));
        let (rows, cut) = load_window(&conn, 1, &TimelineFilter { since_ns: Some(100_000_000_000), ..Default::default() }).unwrap();
        assert!(cut && sec(&rows[0]) == 100 && sec(rows.last().unwrap()) == 50_099);
        let (rows, cut) = load_window(&conn, 1, &TimelineFilter { since_ns: Some(0), until_ns: Some(9_000_000_000), ..Default::default() }).unwrap();
        assert!(!cut && rows.len() == 11, "10 metrics and the early event");
    }
    #[test]
    fn sparkline_scales() {
        let mut rows = Vec::new();
        // 3 one-second intervals: idle all, half busy, fully busy
        let data = [(0, 100.0, 100.0), (1, 110.0, 200.0), (2, 160.0, 300.0), (3, 210.0, 400.0)];
        for (sec, user, idle) in data {
            rows.push(mrow(sec * 1_000_000_000, "cpu.user_ticks", user));
            rows.push(mrow(sec * 1_000_000_000, "cpu.idle_ticks", idle));
        }
        let b = cpu_buckets(&rows);
        assert_eq!(b.len(), 3);
        assert!((b[0] - 9.09).abs() < 0.1 && (b[1] - 33.33).abs() < 0.1 && (b[2] - 33.33).abs() < 0.1, "{b:?}");
    }
    #[test]
    fn mem_min_tracks_later_dip() {
        let s = 1_000_000_000i64;
        let rows = vec![
            mrow(0, "mem.total_bytes", 16_000.0),
            mrow(0, "mem.available_bytes", 12_000.0),
            mrow(s, "mem.available_bytes", 11_000.0),
            mrow(2 * s, "mem.available_bytes", 8_000.0), // the dip: 50% at +2s
            mrow(3 * s, "mem.available_bytes", 10_000.0),
        ];
        assert_eq!(summarize(&rows).mem_min, Some((50.0, 2 * s)));
    }
}
