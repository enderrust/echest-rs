//! Collectors: read /proc and /sys, each on its own interval.

use std::collections::{HashMap, HashSet};
use std::collections::hash_map::Entry;
use std::fmt::Write as _;
use std::io::Read;
use std::path::Path;
use std::time::{Duration, Instant};
use crate::obs::{Obs, ev, m, ml, unavailable};
use crate::parse::{parse_cpu, parse_diskstats, parse_loadavg, parse_meminfo, parse_netdev, parse_proc_stat, parse_psi, parse_vmstat};

/// No catch-up storms: a missed deadline resets to now+interval.
fn next_deadline(prev: Instant, interval: Duration, now: Instant) -> Instant {
    let n = prev + interval;
    if n > now { n } else { now + interval }
}
const PSI_RESOURCES: [(&str, &str); 3] = [
    ("cpu", "/proc/pressure/cpu"),
    ("memory", "/proc/pressure/memory"),
    ("io", "/proc/pressure/io"),
];
fn collect_psi() -> Vec<Obs> {
    let mut out = Vec::new();
    for (res, path) in PSI_RESOURCES {
        match read(path) {
            Some(s) => out.extend(parse_psi(res, &s)),
            None => out.push(unavailable(format!("psi.{res}.some.avg10"))),
        }
    }
    out
}
fn read(path: &str) -> Option<String> { std::fs::read_to_string(path).ok() }
fn collect(kind: &str, state: &mut CollectState) -> Vec<Obs> {
    match kind {
        "cpu" => read("/proc/stat").map(|s| parse_cpu(&s)).unwrap_or_else(|| vec![unavailable("cpu.total_ticks")]),
        "mem" => read("/proc/meminfo").map(|s| parse_meminfo(&s)).unwrap_or_else(|| vec![unavailable("mem.available_bytes")]),
        "disk" => read("/proc/diskstats").map(|s| parse_diskstats(&s)).unwrap_or_else(|| vec![unavailable("disk.read_bytes")]),
        "net" => read("/proc/net/dev").map(|s| parse_netdev(&s)).unwrap_or_else(|| vec![unavailable("net.rx_bytes")]),
        "proc" => collect_procs(state),
        "psi" => collect_psi(),
        "loadavg" => read("/proc/loadavg").map(|s| parse_loadavg(&s)).unwrap_or_else(|| vec![unavailable("load.1min")]),
        "vmstat" => read("/proc/vmstat").map(|s| parse_vmstat(&s)).unwrap_or_else(|| vec![unavailable("vm.oom_kill")]),
        "thermal" => collect_sensors(state, true),
        "battery" => collect_sensors(state, false),
        _ => vec![],
    }
}
#[derive(Default)]
pub struct CollectState {
    pub procs: HashMap<(i64, i64), String>, // (pid,starttime) -> comm
    pub snapshotted: bool, // first scan baselines pre-existing processes silently (one snapshot event)
    pub proc_last: HashMap<(i64, i64), (f64, f64)>, // last emitted (cpu_ticks, rss_bytes) per process
    pub battery_status: HashMap<String, String>,
    // Reused every scan: a proc sweep must not allocate a path/String/Vec/HashSet
    // per process just to read four numbers.
    pub proc_path: String,
    pub stat_buf: Vec<u8>,
    pub seen: HashSet<(i64, i64)>,
}
/// Unchanged counters carry no information (report derives deltas): rows are
/// emitted only on first sight or when cpu_ticks/rss actually changed.
/// Absence of a row therefore means "unchanged", never "missing".
fn proc_changed(last: &HashMap<(i64, i64), (f64, f64)>, key: (i64, i64), cpu: f64, rss: f64) -> bool {
    last.get(&key) != Some(&(cpu, rss))
}
/// One pass over /proc: changed counters, plus start and exit events derived
/// from comparing with the previous pass. A process living between two passes
/// (2s) is never seen.
fn collect_procs(state: &mut CollectState) -> Vec<Obs> {
    static PAGE: std::sync::OnceLock<f64> = std::sync::OnceLock::new();
    let page = *PAGE.get_or_init(|| unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as f64);
    let mut out = Vec::new();
    let mut snapshot_count: i64 = 0;
    let mut d_state: i64 = 0; // uninterruptible sleep: blocked on IO/swap, a classic freeze marker
    state.seen.clear();
    let mut complete_scan = true; // a partial scan must never mass-declare exits
    let Ok(entries) = std::fs::read_dir("/proc") else { return vec![unavailable("process.cpu_ticks")] };
    for e in entries {
        let e = match e { Ok(e) => e, Err(_) => { complete_scan = false; continue; } };
        let Ok(pid) = e.file_name().to_string_lossy().parse::<i64>() else { continue };
        state.proc_path.clear();
        let _ = write!(state.proc_path, "/proc/{pid}/stat");
        let Ok(mut f) = std::fs::File::open(&state.proc_path) else { continue }; // exited mid-scan: skip
        state.stat_buf.clear();
        if f.read_to_end(&mut state.stat_buf).is_err() { continue; }
        // Lossy fallback only for invalid UTF-8: comm is arbitrary bytes and
        // must not hide a process, but the common case allocates nothing.
        let p = match std::str::from_utf8(&state.stat_buf) {
            Ok(txt) => parse_proc_stat(txt),
            Err(_) => parse_proc_stat(&String::from_utf8_lossy(&state.stat_buf)),
        };
        let Some(p) = p else { continue };
        let key = (p.pid, p.starttime);
        state.seen.insert(key);
        match state.procs.entry(key) {
            // A new process is often first seen between fork and exec, still
            // under its parent's name: keep the current one for the exit event.
            Entry::Occupied(mut e) => if *e.get() != p.comm { e.insert(p.comm.clone()); },
            Entry::Vacant(e) => {
                if state.snapshotted {
                    let comm: String = p.comm.chars().take(64).collect();
                    out.push(ev("process_start", "proc", format!("pid={} starttime={} comm={}", p.pid, p.starttime, comm)));
                } else {
                    snapshot_count += 1; // pre-existing at session start: baseline, not a start event
                }
                e.insert(p.comm.clone());
            }
        }
        if p.state == 'D' { d_state += 1; }
        let cpu = p.utime + p.stime;
        let rss = p.rss_pages.max(0) as f64 * page;
        if proc_changed(&state.proc_last, key, cpu, rss) {
            // comm on every row: consistent label key, and snapshot processes become nameable in reports.
            let comm_label: String = p.comm.chars().map(|c| if c.is_whitespace() { '_' } else { c }).take(32).collect();
            let labels = format!("pid={} starttime={} comm={}", p.pid, p.starttime, comm_label);
            out.push(ml("process.cpu_ticks", cpu, "ticks", labels.clone()));
            out.push(ml("process.rss_bytes", rss, "bytes", labels));
            state.proc_last.insert(key, (cpu, rss));
        }
    }
    out.push(m("process.d_state", d_state as f64, "count"));
    if !state.snapshotted {
        out.push(ev("process_snapshot", "proc", format!("processes={snapshot_count}")));
        state.snapshotted = true;
    }
    if !complete_scan {
        // An entry error may have hidden live processes: skip the exit sweep
        // this round rather than emitting false process_exit events.
        return out;
    }
    let exited: Vec<_> = state.procs.keys().filter(|k| !state.seen.contains(k)).cloned().collect();
    for k in exited {
        // A skipped/failed stat read is not proof of exit: re-check the dir.
        // Unless the pid was seen with another start time, then it was reused.
        let reused = state.seen.iter().any(|s| s.0 == k.0);
        if !reused && Path::new(&format!("/proc/{}", k.0)).exists() { continue; }
        state.proc_last.remove(&k);
        let comm = state.procs.remove(&k).unwrap_or_default();
        out.push(ev("process_exit", "proc", format!("pid={} starttime={} comm={}", k.0, k.1, comm.chars().take(64).collect::<String>())));
    }
    out
}
/// Temperatures (`thermal`) or batteries.
fn collect_sensors(state: &mut CollectState, thermal: bool) -> Vec<Obs> {
    let mut out = Vec::new();
    if thermal {
        if let Ok(rd) = std::fs::read_dir("/sys/class/thermal") {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                if !name.starts_with("thermal_zone") { continue; }
                if let Some(t) = read(&format!("/sys/class/thermal/{name}/temp")) {
                    if let Ok(c) = t.trim().parse::<f64>() {
                        out.push(ml("thermal.temp_celsius", c / 1000.0, "celsius", format!("zone={name}")));
                    }
                }
            }
        }
        if out.is_empty() { vec![unavailable("thermal.temp_celsius")] } else { out }
    } else {
        if let Ok(rd) = std::fs::read_dir("/sys/class/power_supply") {
            let mut seen: HashSet<String> = HashSet::new();
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                // By type, not name: not every laptop calls it BAT0. Scope
                // "Device" is the battery of a mouse or headset.
                let attr = |a: &str| read(&format!("/sys/class/power_supply/{name}/{a}")).unwrap_or_default();
                if attr("type").trim() != "Battery" || attr("scope").trim() == "Device" { continue; }
                seen.insert(name.clone());
                if let Some(cap) = read(&format!("/sys/class/power_supply/{name}/capacity")) {
                    if let Ok(v) = cap.trim().parse::<f64>() {
                        out.push(ml("battery.capacity_pct", v, "pct", format!("bat={name}")));
                    }
                }
                if let Some(st) = read(&format!("/sys/class/power_supply/{name}/status")) {
                    let st = st.trim().to_string();
                    if state.battery_status.get(&name).map(|s| s != &st).unwrap_or(true) {
                        out.push(ev("battery_status", "sys", format!("bat={name} status={st}")));
                        state.battery_status.insert(name.clone(), st);
                    }
                }
            }
            // Forget removed devices: stale entries would suppress their
            // re-appearance event and grow the map forever.
            state.battery_status.retain(|n, _| seen.contains(n));
        }
        if out.is_empty() { vec![unavailable("battery.capacity_pct")] } else { out }
    }
}
/// Sleep until the next collector is due (clamped), instead of a flat 100ms
/// tick: idle wakeups drop from 10/s to at most ~1/s, Hyprland still wakes instantly.
/// The 1s ceiling stays because a signal only sets STOP; the channel wait cannot
/// be woken by it (no self-pipe), so this bounds shutdown latency to ~1s.
pub fn tick_timeout(next: Instant) -> Duration {
    next.duration_since(Instant::now()).clamp(Duration::from_millis(10), Duration::from_secs(1))
}
/// Run every collector whose deadline has passed.
pub fn collect_if_due(sched: &mut [(&str, Duration, Instant)], state: &mut CollectState) -> Vec<Obs> {
    let now = Instant::now();
    let mut out = Vec::new();
    for (kind, interval, next) in sched.iter_mut() {
        if now >= *next { out.extend(collect(kind, state)); *next = next_deadline(*next, *interval, now); }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn no_catchup_after_missed_deadline() {
        let t0 = Instant::now();
        let late = t0 + Duration::from_secs(60);
        let n = next_deadline(t0, Duration::from_secs(1), late);
        assert!(n >= late + Duration::from_secs(1) - Duration::from_millis(1));
        assert!(n < late + Duration::from_secs(2));
    }
    #[test]
    fn proc_changed_only_on_first_or_delta() {
        let mut last: HashMap<(i64, i64), (f64, f64)> = Default::default();
        assert!(proc_changed(&last, (7, 42), 10.0, 4096.0)); // first sight
        last.insert((7, 42), (10.0, 4096.0));
        assert!(!proc_changed(&last, (7, 42), 10.0, 4096.0)); // unchanged: skip row
        assert!(proc_changed(&last, (7, 42), 11.0, 4096.0)); // cpu moved
        assert!(proc_changed(&last, (7, 42), 10.0, 8192.0)); // rss moved
        assert!(proc_changed(&last, (7, 43), 10.0, 4096.0)); // pid reuse: new starttime
    }
    #[test]
    fn tick_timeout_clamps() {
        let now = Instant::now();
        assert_eq!(tick_timeout(now + Duration::from_millis(5)), Duration::from_millis(10));
        assert_eq!(tick_timeout(now - Duration::from_secs(1)), Duration::from_millis(10));
        let t = tick_timeout(now + Duration::from_secs(30));
        assert_eq!(t, Duration::from_secs(1));
        let t = tick_timeout(now + Duration::from_millis(500));
        assert!(t >= Duration::from_millis(490) && t <= Duration::from_millis(500), "{t:?}");
    }
    #[test]
    fn reused_pid_emits_exit_and_renames_are_tracked() {
        let mut state = CollectState::default();
        collect_procs(&mut state);
        let me = std::process::id() as i64;
        let real = *state.procs.keys().find(|k| k.0 == me).expect("own process");
        // An older process that had our pid, and a stale name for ourselves.
        state.procs.insert((me, real.1 - 1), "old".into());
        state.procs.insert(real, "before-exec".into());
        let out = collect_procs(&mut state);
        assert!(out.iter().any(|o| matches!(o, Obs::Event { kind, payload, .. } if kind == "process_exit" && payload.ends_with("comm=old"))), "reused pid must report the old process as gone");
        assert!(!state.procs.contains_key(&(me, real.1 - 1)));
        assert_ne!(state.procs[&real], "before-exec");
    }
}
