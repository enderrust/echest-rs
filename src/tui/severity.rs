//! How alarming a row is; the globe sizes its markers by it.

use std::collections::HashMap;
use crate::timeline::TimelineRow;
use super::data::CpuSeries;

/// Lookup tables for `severity_at`, built in one pass over the rows.
#[derive(Default)]
pub struct SeverityMaps {
    cpu_busy: std::collections::BTreeMap<i64, f64>, // elapsed -> busy fraction 0..1
    mem_avail_pct: std::collections::BTreeMap<i64, f64>,
    // Label/metric strings are interned once; per-row rate keys are ids, so
    // neither building nor looking up severity clones a String.
    label_ids: HashMap<String, u32>,
    metric_ids: HashMap<String, u32>,
    rates: HashMap<(u32, u32, i64), f64>, // (label id, metric id, end elapsed) -> units/s
    mem_total: f64,
}
/// Small id for a string, the same one every time.
fn intern(map: &mut HashMap<String, u32>, s: &str) -> u32 {
    if let Some(&id) = map.get(s) { return id; }
    let id = map.len() as u32;
    map.insert(s.to_string(), id);
    id
}
pub fn severity_maps_with_cpu(rows: &[TimelineRow], cpu: &CpuSeries) -> SeverityMaps {
    let mut m = SeverityMaps { cpu_busy: cpu.busy.clone(), ..SeverityMaps::default() };
    let mut last_rate: HashMap<(u32, u32), (i64, f64)> = Default::default();
    for r in rows {
        if !r.is_metric { continue; }
        if r.name == "mem.total_bytes" { if let Some(v) = r.value { m.mem_total = v; } }
        if matches!(r.name.as_str(), "disk.write_bytes" | "disk.read_bytes" | "net.rx_bytes" | "net.tx_bytes" | "process.cpu_ticks") {
            if let Some(v) = r.value {
                let key = (intern(&mut m.label_ids, &r.labels), intern(&mut m.metric_ids, &r.name));
                if let Some(&(pel, pv)) = last_rate.get(&key) {
                    let dt = (r.elapsed - pel) as f64 / 1e9;
                    let dv = v - pv;
                    if dt > 0.0 && dv >= 0.0 { m.rates.insert((key.0, key.1, r.elapsed), dv / dt); }
                }
                last_rate.insert(key, (r.elapsed, v));
            }
        }
    }
    if m.mem_total > 0.0 {
        for r in rows {
            if r.is_metric && r.name == "mem.available_bytes" {
                if let Some(v) = r.value { m.mem_avail_pct.insert(r.elapsed, v / m.mem_total); }
            }
        }
    }
    m
}
#[cfg(test)]
use super::data::cpu_series;
#[cfg(test)]
fn severity_maps(rows: &[TimelineRow]) -> SeverityMaps { severity_maps_with_cpu(rows, &cpu_series(rows)) }
/// How alarming a row is, 0..1. Rough hand-picked scales; only the globe uses it.
pub fn severity_at(maps: &SeverityMaps, row: &TimelineRow) -> f64 {
    if !row.is_metric {
        return match row.name.as_str() {
            "queue_overflow" => 0.95,
            "process_exit" => 0.55,
            "battery_status" => 0.5,
            "recorder_stopped" => 0.08,
            "process_snapshot" => 0.05,
            "process_start" => 0.18,
            _ => 0.3,
        };
    }
    // Missing readings carry no severity signal (a desktop's absent battery
    // must not render as a critical marker).
    let Some(v) = row.value else { return 0.05; };
    let busy = maps.cpu_busy.range(..=row.elapsed).next_back().map(|(_, v)| *v).unwrap_or(0.0);
    let rate = maps.metric_ids.get(row.name.as_str())
        .zip(maps.label_ids.get(row.labels.as_str()))
        .and_then(|(&mid, &lid)| maps.rates.get(&(lid, mid, row.elapsed)))
        .copied()
        .unwrap_or(0.0);
    let sev = if row.name.starts_with("cpu.") {
        busy
    } else if row.name == "process.cpu_ticks" {
        (rate / 300.0).clamp(0.0, 1.0) // ticks/s; 300 ≈ 3 saturated cores at 100Hz
    } else if row.name == "mem.available_bytes" {
        1.0 - maps.mem_avail_pct.range(..=row.elapsed).next_back().map(|(_, p)| *p).unwrap_or(1.0)
    } else if row.name == "mem.total_bytes" {
        0.05
    } else if row.name == "process.rss_bytes" {
        if maps.mem_total > 0.0 { (v / (maps.mem_total * 0.25)).clamp(0.0, 1.0) } else { 0.1 }
    } else if row.name.starts_with("disk.") {
        (rate / 150e6).clamp(0.0, 1.0)
    } else if row.name.starts_with("net.") {
        (rate / 20e6).clamp(0.0, 1.0)
    } else if row.name.starts_with("thermal.") {
        (v / 95.0).clamp(0.0, 1.0)
    } else if row.name == "battery.capacity_pct" {
        (1.0 - v / 100.0).clamp(0.0, 1.0)
    } else {
        busy * 0.5
    };
    sev.clamp(0.0, 1.0)
}
pub fn tier_label(sev: f64) -> &'static str {
    if sev >= 0.85 { "CRITICAL" } else if sev >= 0.65 { "HIGH" } else if sev >= 0.45 { "MEDIUM" } else if sev >= 0.2 { "low" } else { "normal" }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::fixtures::mrow;
    use crate::tui::globe::{continent, marker_radius};
    #[test]
    fn severity_scaling() {
        let s = 1_000_000_000i64;
        let rows = vec![
            mrow(0, "mem.total_bytes", 16_000.0),
            mrow(0, "mem.available_bytes", 15_000.0),
            mrow(s, "mem.available_bytes", 800.0), // 5% left -> critical
            mrow(2 * s, "disk.write_bytes", 0.0),
            mrow(3 * s, "disk.write_bytes", 150e6),
        ];
        let maps = severity_maps(&rows);
        assert!(severity_at(&maps, &rows[2]) > 0.9, "mem nearly exhausted");
        assert!(severity_at(&maps, &rows[1]) < 0.1, "mem healthy");
        assert_eq!(severity_at(&maps, &rows[4]), 1.0, "150MB/s write = max severity");
        let mut missing = mrow(4 * s, "battery.capacity_pct", 0.0);
        missing.value = None;
        assert!(severity_at(&maps, &missing) < 0.1, "missing battery must not be critical");
        assert_eq!(marker_radius(0.9), 3);
        assert_eq!(marker_radius(0.7), 2);
        assert_eq!(marker_radius(0.5), 1);
        assert_eq!(marker_radius(0.1), 0);
        // Continent field has both land and ocean somewhere.
        let mut land = false;
        let mut ocean = false;
        for li in 0..40 {
            for lo in 0..80 {
                let v = continent((li as f64 / 40.0 - 0.5) * std::f64::consts::PI, lo as f64 / 80.0 * std::f64::consts::TAU);
                if v > 0.12 { land = true; }
                if v < 0.0 { ocean = true; }
            }
        }
        assert!(land && ocean);
    }
}
