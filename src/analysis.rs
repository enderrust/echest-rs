//! Calculations over cumulative counters, shared by the query commands and the TUI.

use std::collections::{HashMap, HashSet};
use std::collections::hash_map::Entry;
use crate::db::series_ids;
use rusqlite::{Connection, OptionalExtension};
use crate::parse::CPU_METRICS;

/// Counter value nearest to `at` (not after it when `before`, else not before).
fn counter_at(conn: &Connection, session: i64, metric: &str, at: i64, before: bool) -> Option<f64> {
    // System-wide counters have one series. Without it there is nothing to find,
    // and looking anyway would read the rest of the session.
    let id = *series_ids(conn, session, metric).ok()?.first()?;
    let sql = if before { "SELECT value FROM samples WHERE session_id=?1 AND series_id=?2 AND elapsed_ns<=?3 AND value IS NOT NULL ORDER BY elapsed_ns DESC LIMIT 1" }
        else { "SELECT value FROM samples WHERE session_id=?1 AND series_id=?2 AND elapsed_ns>=?3 AND value IS NOT NULL ORDER BY elapsed_ns LIMIT 1" };
    conn.prepare_cached(sql).ok()?.query_row([session, id, at], |r| r.get(0)).optional().ok().flatten()
}
/// Delta of a cumulative counter across [from, to]: the increase that happened
/// during a stall is still readable afterwards, even though nothing sampled it.
pub fn counter_delta(conn: &Connection, session: i64, metric: &str, from: i64, to: i64) -> Option<f64> {
    let a = counter_at(conn, session, metric, from, true)?;
    let b = counter_at(conn, session, metric, to, false)?;
    if b >= a { Some(b - a) } else { None }
}
/// CPU busy % over a period, from the counters around it.
pub fn cpu_busy_in(conn: &Connection, session: i64, from: i64, to: i64) -> Option<f64> {
    let (mut total, mut idle) = (0.0, 0.0);
    for name in CPU_METRICS {
        if name == "cpu.guest_ticks" || name == "cpu.guest_nice_ticks" { continue; } // already inside user/nice
        if let Some(d) = counter_delta(conn, session, name, from, to) {
            total += d;
            if name == "cpu.idle_ticks" || name == "cpu.iowait_ticks" { idle += d; }
        }
    }
    (total > 0.0).then(|| ((total - idle) / total * 100.0).clamp(0.0, 100.0))
}
/// (dev=…, metric) -> (peak bytes/s, elapsed_ns of interval end). Counter
/// resets/decreases yield no interval. labels look like "dev=nvme0n1".
type DiskKey = (String, String); // (dev, metric)
type DiskPeaks = std::collections::BTreeMap<DiskKey, (f64, i64)>; // peak (bytes/s, elapsed_ns)
type DiskFlags = Vec<(DiskKey, f64, i64)>; // intervals over 100 MB/s: (key, bytes/s, elapsed_ns)
/// Highest rate per device and direction, plus every interval over 100 MB/s
/// (at most 100). Feed it the disk counters in time order.
#[derive(Default)]
pub struct DiskRates {
    last: HashMap<DiskKey, (i64, f64)>,
    pub peaks: DiskPeaks,
    pub flags: DiskFlags,
}
impl DiskRates {
    pub fn add(&mut self, labels: &str, metric: &str, el: i64, v: f64) {
        let key = (labels.strip_prefix("dev=").unwrap_or(labels).to_string(), metric.to_string());
        if let Some((pel, pv)) = self.last.get(&key) {
            let dt = (el - pel) as f64 / 1e9;
            let dv = v - pv;
            // Gaps (suspend, dropped batch) average a spike down: skip long
            // intervals instead of reporting a misleadingly low rate.
            if dt > 0.0 && dt <= 10.0 && dv >= 0.0 {
                let rate = dv / dt;
                if rate > 100e6 && self.flags.len() < 100 { self.flags.push((key.clone(), rate, el)); }
                if rate > 0.0 {
                    let e = self.peaks.entry(key.clone()).or_insert((rate, el));
                    if rate > e.0 { *e = (rate, el); }
                }
            }
        }
        self.last.insert(key, (el, v));
    }
}
/// `DiskRates` over query rows.
pub fn peak_rates(rows: impl Iterator<Item = Result<(String, String, i64, f64), rusqlite::Error>>) -> Result<(DiskPeaks, DiskFlags), rusqlite::Error> {
    let mut d = DiskRates::default();
    for r in rows { let (labels, metric, el, v) = r?; d.add(&labels, &metric, el, v); }
    Ok((d.peaks, d.flags))
}
/// elapsed -> (total ticks, idle+iowait).
pub type CpuByTime = std::collections::BTreeMap<i64, (f64, f64)>;
/// Add one CPU counter. guest/guest_nice are left out: the kernel already
/// counts them inside user/nice, so summing them double-counts.
pub fn add_cpu(by_t: &mut CpuByTime, el: i64, metric: &str, v: f64) {
    if metric == "cpu.guest_ticks" || metric == "cpu.guest_nice_ticks" { return; }
    let e = by_t.entry(el).or_default();
    e.0 += v;
    if metric == "cpu.idle_ticks" || metric == "cpu.iowait_ticks" { e.1 += v; }
}
/// `add_cpu` over query rows.
pub fn cpu_totals(rows: impl Iterator<Item = Result<(i64, String, f64), rusqlite::Error>>) -> Result<CpuByTime, rusqlite::Error> {
    let mut by_t = CpuByTime::default();
    for r in rows { let (el, metric, v) = r?; add_cpu(&mut by_t, el, &metric, v); }
    Ok(by_t)
}
/// CPU ticks each process used during a session, from its cumulative counter.
/// Keyed by pid+starttime, never by name: exec and renames must not split one.
#[derive(Default)]
pub struct ProcCpu {
    // (first, latest) counter value and latest name
    pub seen: HashMap<(i64, i64), (f64, f64, String)>,
    // Processes with a process_start event: their counter began at 0 while we
    // were recording, so what they used before the first sample counts too.
    pub started: HashSet<(i64, i64)>,
}
impl ProcCpu {
    pub fn key(labels: &str) -> Option<(i64, i64)> {
        Some((label_value(labels, "pid")?.parse().ok()?, label_value(labels, "starttime")?.parse().ok()?))
    }
    /// Payload of a process_start event.
    pub fn started(&mut self, payload: &str) { self.started.extend(Self::key(payload)); }
    /// One process.cpu_ticks row; rows must come in time order.
    pub fn sample(&mut self, labels: &str, ticks: f64) {
        let Some(key) = Self::key(labels) else { return };
        let comm = label_value(labels, "comm").unwrap_or("?");
        match self.seen.entry(key) {
            Entry::Vacant(e) => { e.insert((ticks, ticks, comm.to_string())); }
            Entry::Occupied(mut e) => {
                let v = e.get_mut();
                v.1 = ticks;
                if v.2 != comm { v.2 = comm.to_string(); }
            }
        }
    }
    /// The `n` busiest processes: (name, key, ticks used), most first.
    pub fn top(&self, n: usize) -> Vec<(&str, (i64, i64), f64)> {
        let mut all: Vec<_> = self.seen.iter()
            .map(|(k, (first, last, comm))| (comm.as_str(), *k, last - if self.started.contains(k) { 0.0 } else { *first }))
            .filter(|(_, _, used)| *used > 0.0).collect();
        all.sort_by(|a, b| b.2.total_cmp(&a.2).then(a.1.cmp(&b.1)));
        all.truncate(n);
        all
    }
}
/// Value of `key` in a "k=v k=v" label or payload string.
fn label_value<'a>(labels: &'a str, key: &str) -> Option<&'a str> {
    let prefix = format!("{key}=");
    labels.split_whitespace().find_map(|tok| tok.strip_prefix(&prefix))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cpu_totals_exclude_guest_double_count() {
        let rows: Vec<(i64, String, f64)> = [
            (1, "cpu.user_ticks", 100.0), (1, "cpu.idle_ticks", 50.0), (1, "cpu.guest_ticks", 9999.0),
            (2, "cpu.user_ticks", 200.0), (2, "cpu.idle_ticks", 100.0), (2, "cpu.guest_nice_ticks", 9999.0),
        ].iter().map(|(e, m, v)| (*e, m.to_string(), *v)).collect();
        let t = cpu_totals(rows.into_iter().map(Ok)).unwrap();
        assert_eq!(t[&1], (150.0, 50.0));
        assert_eq!(t[&2], (300.0, 100.0));
    }
    #[test]
    fn peak_rates_ignores_resets() {
        let s = 1_000_000_000i64;
        let rows: Vec<(String, String, i64, f64)> = [
            ("dev=sda", "disk.write_bytes", 0, 0.0),
            ("dev=sda", "disk.write_bytes", s, 100e6),
            ("dev=sda", "disk.write_bytes", 2 * s, 50e6), // counter reset: no interval
            ("dev=sda", "disk.write_bytes", 3 * s, 150e6), // +100MB in 1s from post-reset base
            ("dev=sda", "disk.read_bytes", 0, 0.0),
            ("dev=sda", "disk.read_bytes", 2 * s, 100e6), // 50 MB/s over 2s
        ].iter().map(|(l, m, e, v)| (l.to_string(), m.to_string(), *e, *v)).collect();
        let (p, flags) = peak_rates(rows.into_iter().map(Ok)).unwrap();
        assert!(flags.is_empty()); // 100 MB/s exactly is not over the flag threshold
        assert_eq!(p[&("sda".into(), "disk.write_bytes".into())], (100e6, s));
        assert_eq!(p[&("sda".into(), "disk.read_bytes".into())], (50e6, 2 * s));
    }
    #[test]
    fn label_value_parses_keys() {
        let l = "pid=7 starttime=42 comm=weird_name";
        assert_eq!(label_value(l, "pid"), Some("7"));
        assert_eq!(label_value(l, "comm"), Some("weird_name"));
        assert_eq!(label_value(l, "nope"), None);
        assert_eq!(label_value("comm=a=b", "comm"), Some("a=b"));
    }
    #[test]
    fn proc_cpu_counts_from_the_start_of_new_processes() {
        let mut p = ProcCpu::default();
        p.sample("pid=1 starttime=5 comm=old", 1000.0); // ran before the session
        p.sample("pid=1 starttime=5 comm=old", 1010.0);
        p.started("pid=2 starttime=9 comm=sh");
        p.sample("pid=2 starttime=9 comm=sh", 197.0); // 197 ticks before the first scan
        p.sample("pid=2 starttime=9 comm=build", 596.0); // exec renamed it: still one process
        assert_eq!(p.top(5), vec![("build", (2, 9), 596.0), ("old", (1, 5), 10.0)]);
    }
}
