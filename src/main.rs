//! Echest: local-first Linux incident recorder.
//!
//! `record` samples /proc and /sys on the main thread, each source on its own
//! interval, and takes events from two reader threads (Hyprland's socket and
//! journalctl) through one bounded queue. Rows are buffered for about a second
//! and written to SQLite in one transaction. A third thread deletes old
//! sessions whenever a new one starts. Every other command opens the database
//! read-only and works while recording, except `prune`.
//!
//! Times: `elapsed_ns` is monotonic time since the session started and orders
//! everything; `wall_unix_ns` is only for showing a date.
//!
//! Shortcut: no async runtime / mio / serde. Upgrade only if measurements demand it.

#[cfg(feature = "tui")]
mod tui;

use rusqlite::{params, Connection, OptionalExtension};
use std::borrow::Cow;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Set by a signal; every loop checks it at least once a second.
static STOP: AtomicBool = AtomicBool::new(false);
extern "C" fn on_signal(_: libc::c_int) { STOP.store(true, Ordering::SeqCst); }

type CmdResult = Result<(), Box<dyn std::error::Error>>;

// ---------- output ----------
// println!/eprintln! panic when the write fails (closed terminal, full disk,
// journald restart), and a recorder must outlive its log. These drop the line.
macro_rules! log_out { ($($a:tt)*) => { { let _ = writeln!(std::io::stdout(), $($a)*); } } }
macro_rules! log_err { ($($a:tt)*) => { { let _ = writeln!(std::io::stderr(), $($a)*); } } }
// Query output is the whole point of the command, so there a failed write is
// an error, returned from the enclosing function.
macro_rules! outln { ($o:expr, $($a:tt)*) => { writeln!($o, $($a)*)? } }
/// Run a query command with block-buffered stdout (println! costs one write
/// per line) and flush whatever it printed even when it fails.
fn with_stdout(cmd: impl FnOnce(&mut BufWriter<std::io::Stdout>) -> CmdResult) -> CmdResult {
    let mut out = BufWriter::new(std::io::stdout());
    let res = cmd(&mut out);
    out.flush()?;
    res
}

const SCHEMA_VERSION: i64 = 1;
const SCHEMA_V1: &str = "
CREATE TABLE IF NOT EXISTS sessions(
  id INTEGER PRIMARY KEY,
  started_at_unix_ns INTEGER NOT NULL,
  ended_at_unix_ns INTEGER,
  schema_version INTEGER NOT NULL,
  dropped_samples INTEGER NOT NULL DEFAULT 0,
  inserted_samples INTEGER NOT NULL DEFAULT 0,
  metrics_count INTEGER NOT NULL DEFAULT 0,
  events_count INTEGER NOT NULL DEFAULT 0);
CREATE TABLE IF NOT EXISTS metrics(
  id INTEGER PRIMARY KEY,
  session_id INTEGER NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  elapsed_ns INTEGER NOT NULL, wall_unix_ns INTEGER NOT NULL,
  metric TEXT NOT NULL, value REAL, unit TEXT NOT NULL DEFAULT '',
  quality TEXT NOT NULL DEFAULT 'ok', labels TEXT NOT NULL DEFAULT '');
CREATE TABLE IF NOT EXISTS events(
  id INTEGER PRIMARY KEY,
  session_id INTEGER NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  elapsed_ns INTEGER NOT NULL, wall_unix_ns INTEGER NOT NULL,
  kind TEXT NOT NULL, source TEXT NOT NULL, payload TEXT NOT NULL DEFAULT '');
CREATE INDEX IF NOT EXISTS idx_m ON metrics(session_id,metric,elapsed_ns);
CREATE INDEX IF NOT EXISTS idx_e ON events(session_id,elapsed_ns);
CREATE INDEX IF NOT EXISTS idx_m_time ON metrics(session_id,elapsed_ns);
-- Only bad readings, so it stays tiny. The full (session_id,metric,quality)
-- index it replaces was a fifth of the database.
CREATE INDEX IF NOT EXISTS idx_m_bad ON metrics(session_id,metric) WHERE quality<>'ok';
DROP INDEX IF EXISTS idx_m_quality;
";

// ---------- time ----------
fn now_ns() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as i64).unwrap_or(0)
}
/// Unix nanoseconds as "YYYY-MM-DD HH:MM:SSZ" (UTC).
fn fmt_time(ns: i64) -> String {
    let s = ns.div_euclid(1_000_000_000);
    let (days, secs) = (s.div_euclid(86400), s.rem_euclid(86400));
    let (y, m, d) = civil(days);
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}Z", secs / 3600, (secs % 3600) / 60, secs % 60)
}
/// Days since 1970 to (year, month, day), after Howard Hinnant's civil_from_days.
fn civil(days: i64) -> (i64, i64, i64) {
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}
/// No catch-up storms: a missed deadline resets to now+interval.
fn next_deadline(prev: Instant, interval: Duration, now: Instant) -> Instant {
    let n = prev + interval;
    if n > now { n } else { now + interval }
}

// ---------- observations ----------
#[derive(Debug, Clone, PartialEq)]
enum Obs {
    // Cow: most collectors name their metric with a literal (no allocation),
    // but computed names (e.g. PSI resource/kind) still fit without a separate type.
    Metric { metric: Cow<'static, str>, value: Option<f64>, unit: &'static str, quality: &'static str, labels: String },
    Event { kind: String, source: &'static str, payload: String },
}
/// A good reading.
fn m(metric: impl Into<Cow<'static, str>>, value: f64, unit: &'static str) -> Obs {
    Obs::Metric { metric: metric.into(), value: Some(value), unit, quality: "ok", labels: String::new() }
}
/// Like `m`, with "k=v k=v" labels.
fn ml(metric: impl Into<Cow<'static, str>>, value: f64, unit: &'static str, labels: String) -> Obs {
    Obs::Metric { metric: metric.into(), value: Some(value), unit, quality: "ok", labels }
}
/// A reading that could not be taken. Stored, so a gap is never read as zero.
fn unavailable(metric: impl Into<Cow<'static, str>>) -> Obs {
    Obs::Metric { metric: metric.into(), value: None, unit: "", quality: "unavailable", labels: String::new() }
}
/// An event; the payload is cut at 512 characters.
fn ev(kind: &str, source: &'static str, payload: String) -> Obs {
    Obs::Event { kind: kind.into(), source, payload: payload.chars().take(512).collect() }
}

// ---------- parsers (pure, tested) ----------
const CPU_METRICS: [&str; 10] = [
    "cpu.user_ticks", "cpu.nice_ticks", "cpu.system_ticks", "cpu.idle_ticks", "cpu.iowait_ticks",
    "cpu.irq_ticks", "cpu.softirq_ticks", "cpu.steal_ticks", "cpu.guest_ticks", "cpu.guest_nice_ticks",
];
/// The aggregate "cpu " line of /proc/stat.
fn parse_cpu(s: &str) -> Vec<Obs> {
    for line in s.lines() {
        if let Some(rest) = line.strip_prefix("cpu ") {
            return rest.split_whitespace().zip(CPU_METRICS).filter_map(|(v, name)| {
                v.parse::<f64>().ok().map(|x| m(name, x, "ticks"))
            }).collect();
        }
    }
    vec![unavailable("cpu.total_ticks")]
}
fn parse_meminfo(s: &str) -> Vec<Obs> {
    let mut out = Vec::new();
    for line in s.lines() {
        let mut p = line.split_whitespace();
        let (Some(k), Some(v)) = (p.next(), p.next()) else { continue };
        let Ok(kb) = v.parse::<f64>() else { continue };
        match k {
            "MemTotal:" => out.push(m("mem.total_bytes", kb * 1024.0, "bytes")),
            "MemAvailable:" => out.push(m("mem.available_bytes", kb * 1024.0, "bytes")),
            "SwapTotal:" => out.push(m("mem.swap_total_bytes", kb * 1024.0, "bytes")),
            "SwapFree:" => out.push(m("mem.swap_free_bytes", kb * 1024.0, "bytes")),
            _ => {}
        }
    }
    if out.is_empty() { vec![unavailable("mem.available_bytes")] } else { out }
}
/// Counters per block device, partitions included. Sectors in this file are
/// always 512 bytes, whatever the disk uses.
fn parse_diskstats(s: &str) -> Vec<Obs> {
    let mut out = Vec::new();
    for line in s.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 10 { continue; }
        let dev = f[2];
        if dev.starts_with("loop") || dev.starts_with("ram") { continue; }
        let num = |i: usize| f[i].parse::<f64>().unwrap_or(0.0);
        let labels = format!("dev={dev}");
        out.push(ml("disk.read_bytes", num(5) * 512.0, "bytes", labels.clone()));
        out.push(ml("disk.write_bytes", num(9) * 512.0, "bytes", labels.clone()));
        out.push(ml("disk.reads_completed", num(3), "count", labels.clone()));
        out.push(ml("disk.writes_completed", num(7), "count", labels));
    }
    if out.is_empty() { vec![unavailable("disk.read_bytes")] } else { out }
}
fn parse_netdev(s: &str) -> Vec<Obs> {
    let mut out = Vec::new();
    for line in s.lines() {
        let Some((iface, rest)) = line.split_once(':') else { continue };
        let f: Vec<&str> = rest.split_whitespace().collect();
        if f.len() < 9 { continue; }
        let labels = format!("iface={}", iface.trim());
        if let Ok(v) = f[0].parse::<f64>() { out.push(ml("net.rx_bytes", v, "bytes", labels.clone())); }
        if let Ok(v) = f[8].parse::<f64>() { out.push(ml("net.tx_bytes", v, "bytes", labels)); }
    }
    if out.is_empty() { vec![unavailable("net.rx_bytes")] } else { out }
}
const PSI_RESOURCES: [(&str, &str); 3] = [
    ("cpu", "/proc/pressure/cpu"),
    ("memory", "/proc/pressure/memory"),
    ("io", "/proc/pressure/io"),
];
/// PSI: how much work stalled on CPU/memory/IO. The 10s average is for reading
/// along; avg60 and avg300 follow from `total` and are not stored. The
/// cumulative `total` counter: the counter delta across a freeze still
/// quantifies the stall even though the recorder could not sample during it.
fn parse_psi(res: &str, s: &str) -> Vec<Obs> {
    let mut out = Vec::new();
    for line in s.lines() {
        let mut p = line.split_whitespace();
        let Some(kind) = p.next() else { continue };
        if kind != "some" && kind != "full" { continue; }
        for kv in p {
            let Some((k, v)) = kv.split_once('=') else { continue };
            let Ok(val) = v.parse::<f64>() else { continue };
            let (field, unit) = match k {
                "avg10" => ("avg10", "pct"),
                "total" => ("total_us", "us"),
                _ => continue,
            };
            out.push(m(format!("psi.{res}.{kind}.{field}"), val, unit));
        }
    }
    out
}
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
fn parse_loadavg(s: &str) -> Vec<Obs> {
    let f: Vec<&str> = s.split_whitespace().collect();
    let num = |i: usize| f.get(i).and_then(|x| x.parse::<f64>().ok());
    let mut out = Vec::new();
    for (i, name) in ["load.1min", "load.5min", "load.15min"].into_iter().enumerate() {
        if let Some(v) = num(i) { out.push(m(name, v, "load")); }
    }
    if let Some((run, total)) = f.get(3).and_then(|s| s.split_once('/')) {
        if let Ok(v) = run.parse::<f64>() { out.push(m("proc.runnable", v, "count")); }
        if let Ok(v) = total.parse::<f64>() { out.push(m("proc.total", v, "count")); }
    }
    if out.is_empty() { vec![unavailable("load.1min")] } else { out }
}
/// Cumulative kernel counters most tied to desktop stalls: swap thrash,
/// major faults (page-cache misses) and OOM kills.
const VMSTAT_METRICS: [(&str, &str); 4] = [
    ("pswpin", "vm.swap_in_pages"),
    ("pswpout", "vm.swap_out_pages"),
    ("pgmajfault", "vm.major_faults"),
    ("oom_kill", "vm.oom_kill"),
];
fn parse_vmstat(s: &str) -> Vec<Obs> {
    let mut out = Vec::new();
    for line in s.lines() {
        let mut p = line.split_whitespace();
        let (Some(k), Some(v)) = (p.next(), p.next()) else { continue };
        if let Some((_, name)) = VMSTAT_METRICS.iter().find(|(key, _)| *key == k) {
            if let Ok(v) = v.parse::<f64>() { out.push(m(*name, v, "count")); }
        }
    }
    if out.is_empty() { vec![unavailable("vm.oom_kill")] } else { out }
}
/// The fields we need from /proc/PID/stat; times in clock ticks.
struct ProcStat { pid: i64, comm: String, state: char, utime: f64, stime: f64, starttime: i64, rss_pages: i64 }
/// Parse /proc/PID/stat; None if it is truncated or malformed.
fn parse_proc_stat(s: &str) -> Option<ProcStat> {
    // comm may contain spaces/parens: pid before first '(', rest after LAST ')'.
    let open = s.find('(')?;
    let close = s.rfind(')')?;
    if close <= open { return None; }
    let pid: i64 = s[..open].trim().parse().ok()?;
    let comm = s[open + 1..close].to_string();
    // Field 3 is index 0 after ')': pick the four needed fields in one pass
    // instead of collecting every token into a Vec.
    let (mut state, mut utime, mut stime, mut starttime, mut rss_pages) = (None, None, None, None, None);
    for (i, tok) in s[close + 1..].split_whitespace().enumerate() {
        match i {
            0 => state = tok.chars().next(),  // field 3 (state)
            11 => utime = tok.parse().ok(),   // field 14
            12 => stime = tok.parse().ok(),   // field 15
            19 => starttime = tok.parse().ok(), // field 22
            21 => rss_pages = tok.parse().ok(), // field 24
            _ => {}
        }
    }
    Some(ProcStat { pid, comm, state: state?, utime: utime?, stime: stime?, starttime: starttime?, rss_pages: rss_pages? })
}
/// "EVENT>>DATA" to (kind, payload), without window titles.
fn parse_hypr_line(line: &str) -> Option<(String, String)> {
    let (kind, data) = line.trim_end().split_once(">>")?;
    // Never store full window titles: strip title fields per event shape.
    let payload = match kind {
        // openwindow>>ADDR,WS,CLASS,TITLE
        "openwindow" => data.split(',').take(3).collect::<Vec<_>>().join(","),
        // closewindow>>ADDR,TITLE  |  activewindow>>CLASS,TITLE
        "closewindow" => data.split(',').next().unwrap_or("").into(),
        "activewindow" => data.split(',').next().unwrap_or("").into(),
        // windowtitle>>TITLE | windowtitlev2>>ADDR,TITLE: titles are never stored.
        "windowtitle" => String::new(),
        "windowtitlev2" => data.split(',').next().unwrap_or("").into(),
        _ => data.chars().take(256).collect(),
    };
    Some((kind.to_string(), payload))
}

// ---------- collectors ----------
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
struct CollectState {
    procs: HashMap<(i64, i64), String>, // (pid,starttime) -> comm
    snapshotted: bool, // first scan baselines pre-existing processes silently (one snapshot event)
    proc_last: HashMap<(i64, i64), (f64, f64)>, // last emitted (cpu_ticks, rss_bytes) per process
    battery_status: HashMap<String, String>,
    // Reused every scan: a proc sweep must not allocate a path/String/Vec/HashSet
    // per process just to read four numbers.
    proc_path: String,
    stat_buf: Vec<u8>,
    seen: HashSet<(i64, i64)>,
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

// ---------- Hyprland reader thread ----------
/// Candidate event sockets, most-likely-live first: the env-signature path
/// (preferred session), then any other instance dirs newest-first. Trying
/// every candidate matters: after a compositor restart the old socket file
/// can linger on disk while only the new instance accepts connections —
/// returning just the stale path would retry it forever.
fn hypr_candidates() -> Vec<PathBuf> {
    let Ok(rt) = std::env::var("XDG_RUNTIME_DIR") else { return Vec::new() };
    let mut out: Vec<PathBuf> = Vec::new();
    if let Ok(sig) = std::env::var("HYPRLAND_INSTANCE_SIGNATURE") {
        let p = Path::new(&rt).join("hypr").join(sig).join(".socket2.sock");
        if p.exists() { out.push(p); }
    }
    if let Ok(rd) = std::fs::read_dir(Path::new(&rt).join("hypr")) {
        let mut found: Vec<PathBuf> = rd.flatten().map(|e| e.path().join(".socket2.sock")).filter(|p| p.exists() && !out.contains(p)).collect();
        // Newest socket file first (active instance is the most recently created).
        found.sort_by_key(|p| std::cmp::Reverse(p.metadata().and_then(|m| m.modified()).unwrap_or(std::time::SystemTime::UNIX_EPOCH)));
        out.extend(found);
    }
    out
}
/// (kind, source, payload, arrival time) from a reader thread.
type EventMsg = (String, &'static str, String, Instant);
/// Hyprland event reader. Reconnects with backoff for as long as we record.
fn hypr_thread(tx: std::sync::mpsc::SyncSender<EventMsg>, dropped: std::sync::Arc<AtomicU64>) {
    let mut backoff = Duration::from_secs(1);
    while !STOP.load(Ordering::SeqCst) {
        // Try every candidate: a stale socket file refuses instantly, the live instance accepts.
        let mut stream = None;
        for path in hypr_candidates() {
            if let Ok(s) = UnixStream::connect(&path) { stream = Some(s); break; }
        }
        let Some(stream) = stream else {
            std::thread::sleep(backoff);
            backoff = (backoff * 2).min(Duration::from_secs(10));
            continue;
        };
        let mut lines = BufReader::new(stream);
        let mut buf: Vec<u8> = Vec::new();
        loop {
            buf.clear();
            // Bytes, not read_line: window classes/titles are arbitrary bytes
            // and invalid UTF-8 must not kill the connection.
            match lines.by_ref().take(8192).read_until(b'\n', &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) if !buf.ends_with(b"\n") => break, // oversized/malformed line: drop connection
                Ok(_) => {
                    backoff = Duration::from_secs(1); // only a working stream resets backoff
                    let text = String::from_utf8_lossy(&buf);
                    if let Some((k, p)) = parse_hypr_line(&text) {
                        if tx.try_send((k, "hyprland", p, Instant::now())).is_err() { dropped.fetch_add(1, Ordering::Relaxed); }
                    }
                }
            }
        }
        std::thread::sleep(backoff); // bounded reconnect, no busy loop
        backoff = (backoff * 2).min(Duration::from_secs(10));
    }
}

/// Journal follower thread, modeled on the Hyprland reader: one long-lived
/// `journalctl --follow` child at warning+ priority (stays quiet, captures
/// OOM-killer/service failures), lines forwarded into the same bounded queue.
/// Restarted with backoff if it exits or journalctl is unavailable.
fn journal_thread(tx: std::sync::mpsc::SyncSender<EventMsg>, dropped: std::sync::Arc<AtomicU64>) {
    let mut backoff = Duration::from_secs(1);
    while !STOP.load(Ordering::SeqCst) {
        let mut cmd = Command::new("journalctl");
        // --lines=0: no backlog replay on restart (would duplicate events).
        cmd.args(["--follow", "--lines=0", "--no-pager", "--priority=4", "--output=short-iso"])
            .stdout(Stdio::piped()).stderr(Stdio::null());
        // Die with the parent: journalctl --follow blocks on the journal and
        // would otherwise linger as an orphan after the recorder exits.
        unsafe { cmd.pre_exec(|| { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM); Ok(()) }); }
        let spawned = cmd.spawn();
        let mut child = match spawned {
            Ok(c) => c,
            Err(_) => { std::thread::sleep(backoff); backoff = (backoff * 2).min(Duration::from_secs(10)); continue; }
        };
        if let Some(stdout) = child.stdout.take() {
            let mut lines = BufReader::new(stdout);
            let mut buf: Vec<u8> = Vec::new();
            let mut partial = false; // mid-way through a line longer than the cap
            loop {
                buf.clear();
                match lines.by_ref().take(8192).read_until(b'\n', &mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let complete = buf.ends_with(b"\n");
                        if partial || !complete {
                            partial = !complete;
                            continue; // drop the whole oversized line, not fragments
                        }
                        backoff = Duration::from_secs(1); // only output resets backoff, not a fork
                        let line = String::from_utf8_lossy(&buf);
                        let line = line.trim_end();
                        if !line.is_empty() && tx.try_send(("journal".to_string(), "journal", line.to_string(), Instant::now())).is_err() {
                            dropped.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
            }
        }
        // The loop above also ends on a read error with journalctl still alive;
        // waiting without killing it would block this thread for good.
        let _ = child.kill();
        let _ = child.wait();
        std::thread::sleep(backoff);
        backoff = (backoff * 2).min(Duration::from_secs(10));
    }
}

// ---------- storage ----------
/// None when neither XDG_DATA_HOME nor HOME gives an absolute base: a relative
/// DB path would silently record into the current directory.
fn default_db() -> Option<PathBuf> {
    // The XDG spec says to ignore an empty or relative XDG_DATA_HOME.
    let xdg = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).filter(|p| p.is_absolute());
    let base = xdg.or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".local/share")))?;
    base.is_absolute().then(|| base.join("echest").join("echest.db"))
}
/// Create `dir` as 0700 if it is missing; true when this call created it.
/// Missing parents get the normal umask, they are not ours to lock down.
fn create_private_dir(dir: &Path) -> std::io::Result<bool> {
    if let Some(parent) = dir.parent().filter(|p| !p.as_os_str().is_empty()) { std::fs::create_dir_all(parent)?; }
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => Ok(true),
        Err(_) if dir.is_dir() => Ok(false),
        Err(e) => Err(e),
    }
}
/// Create a missing database file as 0600 before SQLite opens it: SQLite uses
/// the umask, which would leave it readable until the chmod that follows.
fn create_private_file(path: &Path) -> std::io::Result<()> {
    match std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path) {
        Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => Err(e),
        _ => Ok(()),
    }
}
/// Open for writing: create if missing, keep it private, bring the schema up to date.
fn open_db(path: &Path) -> Result<Connection, Box<dyn std::error::Error>> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        let created = create_private_dir(dir)?;
        if !created && std::fs::metadata(dir).map(|m| m.permissions().mode() & 0o077 != 0).unwrap_or(false) {
            // Not ours to chmod, but the user must know incident data is exposed.
            log_err!("warning: {} is accessible by other users; chmod 700 it to keep incident data private", dir.display());
        }
    }
    create_private_file(path)?;
    let conn = Connection::open(path)?;
    // busy_timeout first: the WAL switch and schema DDL below must wait for a
    // concurrent recorder/prune instead of failing instantly with SQLITE_BUSY.
    conn.execute_batch("PRAGMA busy_timeout=5000;")?;
    if path.is_file() {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("cannot restrict {} to 0600: {e}", path.display()))?;
    }
    let v: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if v > SCHEMA_VERSION { return Err(format!("unsupported schema version {v}").into()); }
    conn.pragma_update(None, "journal_mode", "WAL")?;
    // WAL + NORMAL: a process crash (SIGKILL, panic) keeps every committed
    // transaction; only a power loss can drop the last commits. Writes are
    // batched ~1/s, so FULL's per-commit fsync bought little but cost a lot.
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.execute_batch(SCHEMA_V1)?; // IF NOT EXISTS: also adds new indexes to old DBs
    // Repair drift instead of trusting user_version alone: an old or partial
    // DB can exist while user_version is still 0.
    ensure_column(&conn, "sessions", "dropped_samples", "INTEGER NOT NULL DEFAULT 0")?;
    ensure_column(&conn, "sessions", "inserted_samples", "INTEGER NOT NULL DEFAULT 0")?;
    ensure_column(&conn, "sessions", "metrics_count", "INTEGER NOT NULL DEFAULT 0")?;
    ensure_column(&conn, "sessions", "events_count", "INTEGER NOT NULL DEFAULT 0")?;
    // One-time backfill for DBs written before the split was persisted: status
    // reads it instead of counting all history on every call. Matches 0 rows
    // after the first run.
    conn.execute("UPDATE sessions SET
        metrics_count=(SELECT COUNT(*) FROM metrics WHERE session_id=sessions.id),
        events_count=(SELECT COUNT(*) FROM events WHERE session_id=sessions.id)
        WHERE ended_at_unix_ns IS NOT NULL AND metrics_count=0 AND events_count=0 AND inserted_samples>0", [])?;
    conn.execute_batch("PRAGMA foreign_keys=ON;")?;
    if v < SCHEMA_VERSION { conn.pragma_update(None, "user_version", SCHEMA_VERSION)?; }
    Ok(conn)
}
/// Add a column only if missing (idempotent, transactional migration step).
fn ensure_column(conn: &Connection, table: &str, column: &str, decl: &str) -> rusqlite::Result<()> {
    let exists: i64 = conn.query_row(&format!("SELECT COUNT(*) FROM pragma_table_info('{table}') WHERE name=?1"), params![column], |r| r.get(0))?;
    if exists == 0 { conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} {decl};"))?; }
    Ok(())
}
/// Query commands must not mutate the DB (no DDL/pragmas, no file creation):
/// a missing DB is an error here, unlike open_db which initializes it.
fn open_db_readonly(path: &Path) -> Result<Connection, Box<dyn std::error::Error>> {
    if !path.is_file() {
        return Err(format!("database not found: {}", path.display()).into());
    }
    let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| format!("cannot open database {} read-only ({e}); if this is a WAL copy without its -shm file on read-only media, copy db+wal+shm to a writable directory first", path.display()))?;
    conn.execute_batch("PRAGMA busy_timeout=5000;")?;
    let v: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if v > 1 { return Err(format!("database schema version {v} is newer than supported (1); upgrade echest").into()); }
    Ok(conn)
}
/// 100 rows x 8 columns stays far below SQLITE_MAX_VARIABLE_NUMBER.
const INSERT_CHUNK: usize = 100;
/// "(?1,?2),(?3,?4)": placeholders for `n` rows of `cols` columns.
fn value_groups(n: usize, cols: usize) -> String {
    let mut sql = String::with_capacity(n * (cols * 3 + 3));
    for i in 0..n {
        if i > 0 { sql.push(','); }
        sql.push('(');
        for c in 0..cols {
            if c > 0 { sql.push(','); }
            let _ = write!(sql, "?{}", i * cols + c + 1);
        }
        sql.push(')');
    }
    sql
}
fn insert_metrics(tx: &rusqlite::Transaction, session: i64, wall_origin: i64, rows: &[(i64, Obs)]) -> rusqlite::Result<usize> {
    let selected: Vec<(i64, &Obs)> = rows.iter().filter_map(|(e, r)| matches!(r, Obs::Metric { .. }).then_some((*e, r))).collect();
    let mut n = 0;
    for chunk in selected.chunks(INSERT_CHUNK) {
        let mut sql = String::from("INSERT INTO metrics(session_id,elapsed_ns,wall_unix_ns,metric,value,unit,quality,labels) VALUES ");
        sql.push_str(&value_groups(chunk.len(), 8));
        let mut st = tx.prepare_cached(&sql)?; // almost every chunk is a full one
        // Keep the borrowed metric names alive for the whole batch: &Cow is not
        // ToSql, but &&str is, and these refs outlive execute().
        let mut metric_refs: Vec<&str> = Vec::with_capacity(chunk.len());
        for (_, r) in chunk {
            if let Obs::Metric { metric, .. } = *r { metric_refs.push(metric.as_ref()); }
        }
        let walls: Vec<i64> = chunk.iter().map(|(elapsed, _)| wall_origin + elapsed).collect();
        let mut vals: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(chunk.len() * 8);
        let mut mi = 0;
        for (elapsed, r) in chunk {
            if let Obs::Metric { value, unit, quality, labels, .. } = *r {
                vals.push(&session); vals.push(elapsed); vals.push(&walls[mi]);
                vals.push(&metric_refs[mi]); mi += 1;
                vals.push(value); vals.push(unit); vals.push(quality); vals.push(labels);
            }
        }
        st.execute(rusqlite::params_from_iter(vals))?;
        n += chunk.len();
    }
    Ok(n)
}
fn insert_events(tx: &rusqlite::Transaction, session: i64, wall_origin: i64, rows: &[(i64, Obs)]) -> rusqlite::Result<usize> {
    let selected: Vec<(i64, &Obs)> = rows.iter().filter_map(|(e, r)| matches!(r, Obs::Event { .. }).then_some((*e, r))).collect();
    let mut n = 0;
    for chunk in selected.chunks(INSERT_CHUNK) {
        let mut sql = String::from("INSERT INTO events(session_id,elapsed_ns,wall_unix_ns,kind,source,payload) VALUES ");
        sql.push_str(&value_groups(chunk.len(), 6));
        let mut st = tx.prepare(&sql)?;
        let walls: Vec<i64> = chunk.iter().map(|(elapsed, _)| wall_origin + elapsed).collect();
        let mut vals: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(chunk.len() * 6);
        for ((elapsed, r), wall) in chunk.iter().zip(&walls) {
            if let Obs::Event { kind, source, payload } = *r {
                vals.push(&session); vals.push(elapsed); vals.push(wall);
                vals.push(kind); vals.push(source); vals.push(payload);
            }
        }
        st.execute(rusqlite::params_from_iter(vals))?;
        n += chunk.len();
    }
    Ok(n)
}
/// Write one batch in one transaction. `origin` is the session's zero point:
/// each row's wall time is derived from its own elapsed time, because a batch
/// can be written long after its first row was sampled.
fn insert_batch(conn: &mut Connection, session: i64, origin: Instant, rows: &[(i64, Obs)], counters: Option<(i64, i64)>) -> rusqlite::Result<usize> {
    // Immediate: take the write lock up front under busy_timeout instead of
    // risking SQLITE_BUSY_SNAPSHOT when a deferred read upgrades to write.
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let wall_origin = now_ns() - origin.elapsed().as_nanos() as i64;
    let mut n = 0;
    // A periodic counter checkpoint rides this transaction instead of paying
    // its own commit + fsync.
    if let Some((dropped, inserted)) = counters {
        tx.execute("UPDATE sessions SET dropped_samples=?1, inserted_samples=?2 WHERE id=?3", params![dropped, inserted, session])?;
    }
    n += insert_metrics(&tx, session, wall_origin, rows)?;
    n += insert_events(&tx, session, wall_origin, rows)?;
    tx.commit()?;
    Ok(n)
}
/// The requested session, or the newest one. 0 means the database has none.
fn latest_session(conn: &Connection, want: Option<i64>) -> Result<i64, Box<dyn std::error::Error>> {
    match want {
        // An unknown id must fail here: queries on it just return no rows, which
        // reads as "no stalls" or an empty timeline.
        Some(id) => conn.query_row("SELECT id FROM sessions WHERE id=?1", params![id], |r| r.get(0)).optional()?
            .ok_or_else(|| format!("session {id} not found; see 'echest status'").into()),
        None => Ok(conn.query_row("SELECT COALESCE(MAX(id),0) FROM sessions", [], |r| r.get(0))?),
    }
}

// ---------- record ----------
/// Drain already-queued reader-thread events without blocking. Bounded:
/// under sustained producer load the channel may never be empty, and an
/// unbounded drain would starve the write/sleep step.
fn drain_events(rx: &Receiver<EventMsg>, origin: Instant) -> Vec<(i64, Obs)> {
    let mut out = Vec::new();
    for _ in 0..1024 {
        match rx.try_recv() {
            // Stamp with arrival time, not flush time: buffering must not
            // collapse samples from different ticks onto one elapsed value.
            Ok((kind, source, payload, at)) => out.push((at.saturating_duration_since(origin).as_nanos() as i64, ev(&kind, source, payload))),
            Err(_) => break,
        }
    }
    out
}
/// How long the recorder waits for the write lock. Short: waiting stops
/// sampling, and a recorder that stops sampling reports its own stall.
const RECORD_BUSY_WAIT: Duration = Duration::from_millis(100);
/// Wait used where nothing is being sampled anyway: setup, rotation, shutdown.
const SETUP_BUSY_WAIT: Duration = Duration::from_secs(5);
/// Rows kept in memory while another writer holds the lock: about 20 minutes
/// at the usual 80 rows/s. Beyond that the oldest are dropped and counted.
const MAX_PENDING_ROWS: usize = 100_000;
fn is_locked(e: &rusqlite::Error) -> bool {
    matches!(e.sqlite_error_code(), Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked))
}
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
/// Ctrl-C, systemctl stop and a closed terminal all end in a clean shutdown.
fn install_signals() {
    unsafe {
        libc::signal(libc::SIGINT, on_signal as *const () as usize);
        libc::signal(libc::SIGTERM, on_signal as *const () as usize);
        libc::signal(libc::SIGHUP, on_signal as *const () as usize); // terminal close = graceful flush, not abrupt kill
    }
}
/// Best-effort planner stats refresh: a failure must never fail the command.
fn optimize(conn: &Connection) {
    if let Err(e) = conn.execute_batch("PRAGMA optimize;") {
        log_err!("optimize error (continuing): {e}");
    }
}
/// Mark a session as ended and store its final counters.
fn finish_session(conn: &Connection, session: i64, dropped: u64, inserted: u64) -> rusqlite::Result<()> {
    conn.execute("UPDATE sessions SET ended_at_unix_ns=?1, dropped_samples=?2, inserted_samples=?3 WHERE id=?4",
        params![now_ns(), dropped as i64, inserted as i64, session])?;
    // Persist the per-type split once (O(this session)), so `status` stays O(1).
    // Best effort: the session is already closed, and a disk-full failure here
    // must not turn a clean shutdown into an error (status falls back to 0).
    if let Err(e) = conn.execute("UPDATE sessions SET
        metrics_count=(SELECT COUNT(*) FROM metrics WHERE session_id=?1),
        events_count=(SELECT COUNT(*) FROM events WHERE session_id=?1) WHERE id=?1", params![session]) {
        log_err!("session count update failed (continuing): {e}");
    }
    Ok(())
}
/// A crashed/killed recorder leaves its session OPEN. Holding the lock proves
/// no recorder is running, so close such sessions with their last observed time.
fn reconcile_open_sessions(conn: &Connection) -> rusqlite::Result<usize> {
    // Last wall time by elapsed_ns, not MAX(wall): idx_m_time/idx_e are
    // (session_id,elapsed_ns), so this is an index seek per open session
    // instead of a full scan of every row. The COUNT only runs when the
    // stored counter is missing (inserted_samples=0).
    conn.execute("UPDATE sessions SET ended_at_unix_ns=COALESCE(
        (SELECT wall_unix_ns FROM metrics WHERE session_id=sessions.id ORDER BY elapsed_ns DESC LIMIT 1),
        (SELECT wall_unix_ns FROM events WHERE session_id=sessions.id ORDER BY elapsed_ns DESC LIMIT 1),
        started_at_unix_ns),
      inserted_samples=CASE WHEN inserted_samples=0 THEN
        (SELECT COUNT(*) FROM metrics WHERE session_id=sessions.id)+(SELECT COUNT(*) FROM events WHERE session_id=sessions.id)
        ELSE inserted_samples END,
      metrics_count=(SELECT COUNT(*) FROM metrics WHERE session_id=sessions.id),
      events_count=(SELECT COUNT(*) FROM events WHERE session_id=sessions.id)
      WHERE ended_at_unix_ns IS NULL", [])
}
/// Exclusive non-blocking lock shared by every writer (record, prune). Held
/// until the returned file is dropped; the kernel releases it even on SIGKILL.
fn acquire_db_lock(db_path: &Path) -> Result<std::fs::File, Box<dyn std::error::Error>> {
    let mut lock_os = db_path.to_path_buf().into_os_string();
    lock_os.push(".lock");
    let lock_path = PathBuf::from(&lock_os);
    let lock_file = std::fs::OpenOptions::new().create(true).write(true).truncate(true).open(&lock_path)
        .map_err(|e| format!("cannot open lock file {}: {e}", lock_path.display()))?;
    std::fs::set_permissions(&lock_path, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("cannot restrict {} to 0600: {e}", lock_path.display()))?;
    if unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(format!("another recorder is running for {}; try 'echest watch', 'echest status', or stop the service", db_path.display()).into());
    }
    Ok(lock_file)
}
/// The recorder: runs until a signal or the deadline. After setup, no storage
/// problem may end it; it logs, counts what it loses and goes on.
fn cmd_record(db_path: PathBuf, seconds: Option<u64>, keep_sessions: Option<i64>, rotate_after: Duration, max_db_bytes: u64, journal: bool) -> CmdResult {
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
/// Sleep until the next collector is due (clamped), instead of a flat 100ms
/// tick: idle wakeups drop from 10/s to at most ~1/s, Hyprland still wakes instantly.
/// The 1s ceiling stays because a signal only sets STOP; the channel wait cannot
/// be woken by it (no self-pipe), so this bounds shutdown latency to ~1s.
fn tick_timeout(next: Instant) -> Duration {
    next.duration_since(Instant::now()).clamp(Duration::from_millis(10), Duration::from_secs(1))
}
/// Run every collector whose deadline has passed.
fn collect_if_due(sched: &mut [(&str, Duration, Instant)], state: &mut CollectState) -> Vec<Obs> {
    let now = Instant::now();
    let mut out = Vec::new();
    for (kind, interval, next) in sched.iter_mut() {
        if now >= *next { out.extend(collect(kind, state)); *next = next_deadline(*next, *interval, now); }
    }
    out
}

// ---------- query / report / status / prune ----------
fn json_escape(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""), '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"), '\r' => o.push_str("\\r"), '\t' => o.push_str("\\t"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o
}
/// Text for a terminal. Process names, window classes and journal lines come
/// from other programs; a raw ESC in one could rewrite the user's screen.
fn printable(s: &str) -> Cow<'_, str> {
    if s.chars().any(char::is_control) { s.replace(char::is_control, "\u{FFFD}").into() } else { s.into() }
}
/// JSON number or null: SQLite can store +inf/NaN, which would be invalid JSON.
fn json_num(v: Option<f64>) -> String {
    match v { Some(x) if x.is_finite() => format!("{x}"), _ => "null".into() }
}
/// List sessions; with `full_integrity` also check the whole file.
fn cmd_status(path: &Path, json: bool, full_integrity: bool, out: &mut impl Write) -> CmdResult {
    let conn = open_db_readonly(path)?;
    // Integrity scans read every page (full) or most of it (quick): a routine
    // status probe must not pay that on a large DB. Only --integrity runs one.
    let integ: String = if full_integrity {
        // The pragma yields one row per problem: keep them all, not just the first.
        let mut st = conn.prepare("PRAGMA integrity_check")?;
        let rows = st.query_map([], |r| r.get::<_, String>(0))?;
        let mut all = Vec::new();
        for r in rows { all.push(r?); }
        all.join("; ")
    } else {
        "skipped".to_string()
    };
    let corrupt = full_integrity && integ != "ok";
    let integ_mode = if full_integrity { "full" } else { "skipped" };
    type SessionRow = (i64, i64, Option<i64>, i64, i64, i64, i64); // id,start,end,dropped,inserted,metrics,events
    let mut sessions: Vec<SessionRow> = Vec::new();
    let counts = |sql: &str| -> Result<HashMap<i64, i64>, Box<dyn std::error::Error>> {
        let mut map = HashMap::new();
        let mut st = conn.prepare(sql)?;
        let rows = st.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?;
        for r in rows { let (id, n) = r?; map.insert(id, n); }
        Ok(map)
    };
    // Closed sessions store their per-type counts (written at close); only
    // the OPEN session's counters can lag, so only it needs a real COUNT.
    let mcounts = counts("SELECT session_id,COUNT(*) FROM metrics WHERE session_id IN (SELECT id FROM sessions WHERE ended_at_unix_ns IS NULL) GROUP BY session_id")?;
    let ecounts = counts("SELECT session_id,COUNT(*) FROM events WHERE session_id IN (SELECT id FROM sessions WHERE ended_at_unix_ns IS NULL) GROUP BY session_id")?;
    {
        let mut st = conn.prepare("SELECT id,started_at_unix_ns,ended_at_unix_ns,dropped_samples,inserted_samples,metrics_count,events_count FROM sessions ORDER BY id")?;
        let rows = st.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, Option<i64>>(2)?, r.get::<_, i64>(3)?, r.get::<_, i64>(4)?, r.get::<_, i64>(5)?, r.get::<_, i64>(6)?)))?;
        for r in rows {
            let (id, started, ended, dropped, inserted, stored_m, stored_e) = r?;
            let (mc, ec) = if ended.is_none() {
                (mcounts.get(&id).copied().unwrap_or(0), ecounts.get(&id).copied().unwrap_or(0))
            } else {
                (stored_m, stored_e)
            };
            // An OPEN session's stored counters lag until the next checkpoint;
            // show the actual row count so live health is never reported as 0.
            let shown_inserted = if ended.is_none() { mc + ec } else { inserted };
            sessions.push((id, started, ended, dropped, shown_inserted, mc, ec));
        }
    }
    if json {
        let items: Vec<String> = sessions.iter().map(|(id, started, ended, dropped, inserted, n, e)| {
            format!("{{\"id\":{id},\"started_at_unix_ns\":{started},\"ended_at_unix_ns\":{},\"metrics\":{n},\"events\":{e},\"inserted_samples\":{inserted},\"dropped_events\":{dropped}}}",
                ended.map(|v| v.to_string()).unwrap_or_else(|| "null".into()))
        }).collect();
        outln!(out, "{{\"db\":\"{}\",\"integrity_check\":\"{}\",\"integrity_mode\":\"{integ_mode}\",\"sessions\":[{}]}}", json_escape(&path.display().to_string()), json_escape(&integ), items.join(","));
    } else {
        outln!(out, "db={} integrity_check={integ}", path.display());
        for (id, started, ended, dropped, inserted, n, e) in &sessions {
            outln!(out, "session={id} start={} end={} metrics={n} events={e} inserted={inserted} dropped_events={dropped}",
                fmt_time(*started), ended.map(fmt_time).unwrap_or_else(|| "OPEN/interrupted".into()));
        }
    }
    // Corruption must be loud: a health check that prints problems but
    // exits 0 is how a broken recorder stays unnoticed.
    if corrupt { return Err(format!("integrity check failed: {integ}").into()); }
    Ok(())
}
#[derive(Default)]
struct TimelineRow {
    id: i64, // row id in its own table: metrics and events count separately
    elapsed: i64, wall: i64, is_metric: bool, name: String,
    value: Option<f64>, quality: String, labels: String, source: String, payload: String,
}
#[derive(Default, Clone, PartialEq)]
struct TimelineFilter { since_ns: Option<i64>, until_ns: Option<i64>, metric: Option<String>, kind: Option<String> }
/// Metrics and events of a session merged in time order. Each table gives up
/// to `limit`+1 matching rows (the extra one reveals truncation), so callers
/// must cut the result: at the end, or at the start when `newest` asked for the
/// last rows instead of the first.
fn load_timeline(conn: &Connection, session: i64, limit: usize, newest: bool, f: &TimelineFilter) -> Result<Vec<TimelineRow>, Box<dyn std::error::Error>> {
    use rusqlite::types::Value;
    let mut out = Vec::new();
    let order = if newest { "DESC" } else { "ASC" };
    // Saturating: `limit as i64 + 1` wraps to 0 (empty output) for extreme limits.
    let fetch = i64::try_from(limit).unwrap_or(i64::MAX - 1) + 1;
    // Filters are applied in SQL before LIMIT, so --limit counts matching rows only.
    // A metric filter empties events and vice versa (AND semantics across types).
    // --kind metric|event are type filters, not event-kind names.
    let (want_metric, want_event) = match f.kind.as_deref() {
        Some("metric") => (true, false),
        Some("event") => (false, true),
        _ => (true, true),
    };
    let kind_match = match f.kind.as_deref() { Some("metric") | Some("event") | None => None, Some(k) => Some(k) };
    let (mut msql, mut mvals) = ("SELECT elapsed_ns,wall_unix_ns,metric,value,quality,labels,id FROM metrics WHERE session_id=?1".to_string(), vec![Value::Integer(session)]);
    if let Some(s) = f.since_ns { msql += &format!(" AND elapsed_ns>=?{}", mvals.len() + 1); mvals.push(s.into()); }
    if let Some(s) = f.until_ns { msql += &format!(" AND elapsed_ns<=?{}", mvals.len() + 1); mvals.push(s.into()); }
    if !want_metric || kind_match.is_some() { msql += " AND 1=0"; }
    if let Some(m) = &f.metric { msql += &format!(" AND metric=?{}", mvals.len() + 1); mvals.push(m.clone().into()); }
    msql += &format!(" ORDER BY elapsed_ns {order},id {order} LIMIT ?{}", mvals.len() + 1);
    mvals.push(fetch.into()); // +1 row detects truncation in cmd_timeline
    let mut st = conn.prepare(&msql)?;
    let rows = st.query_map(rusqlite::params_from_iter(mvals.iter()), |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?, r.get::<_, Option<f64>>(3)?, r.get::<_, String>(4)?, r.get::<_, String>(5)?, r.get::<_, i64>(6)?)))?;
    for r in rows {
        let (el, wall, metric, v, q, labels, id) = r?;
        out.push(TimelineRow { id, elapsed: el, wall, is_metric: true, name: metric, value: v, quality: q, labels, ..Default::default() });
    }
    drop(st);
    let (mut esql, mut evals) = ("SELECT elapsed_ns,wall_unix_ns,kind,source,payload,id FROM events WHERE session_id=?1".to_string(), vec![Value::Integer(session)]);
    if let Some(s) = f.since_ns { esql += &format!(" AND elapsed_ns>=?{}", evals.len() + 1); evals.push(s.into()); }
    if let Some(s) = f.until_ns { esql += &format!(" AND elapsed_ns<=?{}", evals.len() + 1); evals.push(s.into()); }
    if !want_event || f.metric.is_some() { esql += " AND 1=0"; }
    if let Some(k) = kind_match { esql += &format!(" AND kind=?{}", evals.len() + 1); evals.push(k.to_string().into()); }
    esql += &format!(" ORDER BY elapsed_ns {order},id {order} LIMIT ?{}", evals.len() + 1);
    evals.push(fetch.into());
    let mut st = conn.prepare(&esql)?;
    let rows = st.query_map(rusqlite::params_from_iter(evals.iter()), |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, String>(4)?, r.get::<_, i64>(5)?)))?;
    for r in rows {
        let (el, wall, kind, src, payload, id) = r?;
        out.push(TimelineRow { id, elapsed: el, wall, is_metric: false, name: kind, source: src, payload, ..Default::default() });
    }
    // Total order: ties on elapsed_ns must not depend on SQLite row order,
    // or --limit would cut them arbitrarily.
    out.sort_by(|a, b| a.elapsed.cmp(&b.elapsed).then(a.wall.cmp(&b.wall)).then(b.is_metric.cmp(&a.is_metric)).then(a.name.cmp(&b.name)).then(a.id.cmp(&b.id)));
    Ok(out)
}
/// Print the first `limit` matching rows as text or JSON.
fn cmd_timeline(path: &Path, session: Option<i64>, limit: usize, json: bool, filter: &TimelineFilter, out: &mut impl Write) -> CmdResult {
    let conn = open_db_readonly(path)?;
    let session = latest_session(&conn, session)?;
    if session == 0 {
        outln!(out, "{}", if json { "[]" } else { "no sessions" });
        return Ok(());
    }
    let rows = load_timeline(&conn, session, limit, false, filter)?;
    if rows.len() > limit {
        eprintln!("note: timeline truncated at {limit} rows; raise --limit to see more");
    }
    if json {
        // Machine-readable output: timeline and status only; `report` stays human-readable prose.
        let items: Vec<String> = rows.iter().take(limit).map(|r| {
            if r.is_metric {
                let v = json_num(r.value);
                format!("{{\"elapsed_ns\":{},\"wall_unix_ns\":{},\"type\":\"metric\",\"metric\":\"{}\",\"value\":{v},\"quality\":\"{}\",\"labels\":\"{}\"}}",
                    r.elapsed, r.wall, json_escape(&r.name), json_escape(&r.quality), json_escape(&r.labels))
            } else {
                format!("{{\"elapsed_ns\":{},\"wall_unix_ns\":{},\"type\":\"event\",\"kind\":\"{}\",\"source\":\"{}\",\"payload\":\"{}\"}}",
                    r.elapsed, r.wall, json_escape(&r.name), json_escape(&r.source), json_escape(&r.payload))
            }
        }).collect();
        outln!(out, "[{}]", items.join(","));
    } else {
        for r in rows.iter().take(limit) {
            // Text form built only here: JSON mode never pays for it.
            let text = if r.is_metric {
                let val = r.value.map(|x| format!("{x}")).unwrap_or_else(|| "MISSING".into());
                format!("METRIC {}={} q={} {}", r.name, val, r.quality, r.labels)
            } else {
                format!("EVENT {} src={} {}", r.name, r.source, r.payload)
            };
            let text = printable(&text);
            outln!(out, "+{:>6}.{:<03}s {} {}", r.elapsed / 1_000_000_000, (r.elapsed % 1_000_000_000) / 1_000_000, fmt_time(r.wall), text);
        }
    }
    Ok(())
}
/// Limits that keep a report of a day-long session readable.
const REPORT_MAX_FLAGS: usize = 50;
const REPORT_MAX_EVENTS: i64 = 100;

/// Summarize one session. Streams its rows: long sessions have millions.
fn cmd_report(path: &Path, session: Option<i64>, out: &mut impl Write) -> CmdResult {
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
/// Counter value nearest to `at` (not after it when `before`, else not before).
fn counter_at(conn: &Connection, session: i64, metric: &str, at: i64, before: bool) -> Option<f64> {
    let (op, ord) = if before { ("<=", "DESC") } else { (">=", "ASC") };
    conn.query_row(
        &format!("SELECT value FROM metrics WHERE session_id=?1 AND metric=?2 AND elapsed_ns{op}?3 AND value IS NOT NULL ORDER BY elapsed_ns {ord} LIMIT 1"),
        params![session, metric, at], |r| r.get(0)).optional().ok().flatten()
}
/// Delta of a cumulative counter across [from, to]: the increase that happened
/// during a stall is still readable afterwards, even though nothing sampled it.
fn counter_delta(conn: &Connection, session: i64, metric: &str, from: i64, to: i64) -> Option<f64> {
    let a = counter_at(conn, session, metric, from, true)?;
    let b = counter_at(conn, session, metric, to, false)?;
    if b >= a { Some(b - a) } else { None }
}
/// CPU busy % over a period, from the counters around it.
fn cpu_busy_in(conn: &Connection, session: i64, from: i64, to: i64) -> Option<f64> {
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
fn cmd_freeze(path: &Path, session: Option<i64>, gap_seconds: i64, out: &mut impl Write) -> CmdResult {
    let conn = open_db_readonly(path)?;
    let session = latest_session(&conn, session)?;
    if session == 0 { outln!(out, "no sessions"); return Ok(()); }
    // +0.5s tolerance: the 1s collector has scheduling jitter and a nominal
    // 1s interval must not be reported as a stall.
    let min_ns = gap_seconds.saturating_mul(1_000_000_000);
    let gap_ns = min_ns.saturating_add(500_000_000);
    let series = |metric: &str| -> rusqlite::Result<Vec<(i64, f64)>> {
        conn.prepare("SELECT elapsed_ns,value FROM metrics WHERE session_id=?1 AND metric=?2 AND value IS NOT NULL ORDER BY elapsed_ns")?
            .query_map(params![session, metric], |r| Ok((r.get(0)?, r.get(1)?)))?.collect()
    };
    // cpu.idle_ticks is collected every second: the reference heartbeat.
    let mut found: Vec<(i64, i64, &str)> = series("cpu.idle_ticks")?.windows(2)
        .filter(|w| w[1].0 - w[0].0 > gap_ns)
        .map(|w| (w[0].0, w[1].0, "stall")).collect();
    let stalls = found.len();
    found.extend(pressure_runs(&series("psi.memory.full.total_us")?, min_ns, gap_ns).into_iter().map(|(from, to)| (from, to, "slowdown")));
    if found.is_empty() {
        outln!(out, "no stalls found in session {session} (no sample gap or memory pressure > {gap_seconds}s)");
        return Ok(());
    }
    outln!(out, "# Echest stalls\nsession={session}\nthreshold={gap_seconds}s\nstalls={stalls} slowdowns={}", found.len() - stalls);
    found.sort_unstable();
    for (i, &(from, to, what)) in found.iter().enumerate() {
        let dur = (to - from) as f64 / 1e9;
        let wall: i64 = conn.query_row("SELECT wall_unix_ns FROM metrics WHERE session_id=?1 AND elapsed_ns=?2 LIMIT 1", params![session, from], |r| r.get(0))?;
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
/// (dev=…, metric) -> (peak bytes/s, elapsed_ns of interval end). Counter
/// resets/decreases yield no interval. labels look like "dev=nvme0n1".
type DiskKey = (String, String); // (dev, metric)
type DiskPeaks = std::collections::BTreeMap<DiskKey, (f64, i64)>; // peak (bytes/s, elapsed_ns)
type DiskFlags = Vec<(DiskKey, f64, i64)>; // intervals over 100 MB/s: (key, bytes/s, elapsed_ns)
/// Highest rate per device and direction, plus every interval over 100 MB/s.
/// Rows must come in time order per device.
fn peak_rates(rows: impl Iterator<Item = Result<(String, String, i64, f64), rusqlite::Error>>) -> Result<(DiskPeaks, DiskFlags), rusqlite::Error> {
    let mut last: std::collections::HashMap<(String, String), (i64, f64)> = Default::default();
    let mut peaks: DiskPeaks = Default::default();
    let mut flags: Vec<((String, String), f64, i64)> = Vec::new(); // intervals over 100 MB/s
    for r in rows {
        let (labels, metric, el, v) = r?;
        let dev = labels.strip_prefix("dev=").unwrap_or(&labels).to_string();
        let key = (dev, metric);
        if let Some((pel, pv)) = last.get(&key) {
            let dt = (el - pel) as f64 / 1e9;
            let dv = v - pv;
            // Gaps (suspend, dropped batch) average a spike down: skip long
            // intervals instead of reporting a misleadingly low rate.
            if dt > 0.0 && dt <= 10.0 && dv >= 0.0 {
                let rate = dv / dt;
                if rate > 100e6 && flags.len() < 100 { flags.push((key.clone(), rate, el)); } // bounded
                if rate > 0.0 {
                    let e = peaks.entry(key.clone()).or_insert((rate, el));
                    if rate > e.0 { *e = (rate, el); }
                }
            }
        }
        last.insert(key, (el, v));
    }
    Ok((peaks, flags))
}
/// elapsed -> (total ticks, idle+iowait). guest/guest_nice excluded: the kernel
/// already counts them inside user/nice, so summing them double-counts.
fn cpu_totals(rows: impl Iterator<Item = Result<(i64, String, f64), rusqlite::Error>>) -> Result<std::collections::BTreeMap<i64, (f64, f64)>, rusqlite::Error> {
    let mut by_t: std::collections::BTreeMap<i64, (f64, f64)> = Default::default();
    for r in rows {
        let (el, mn, v) = r?;
        if mn == "cpu.guest_ticks" || mn == "cpu.guest_nice_ticks" { continue; }
        let e = by_t.entry(el).or_default();
        e.0 += v;
        if mn == "cpu.idle_ticks" || mn == "cpu.iowait_ticks" { e.1 += v; }
    }
    Ok(by_t)
}
/// Lightweight live view without raw terminal mode, so its output can be
/// scrolled and copied (`tui` is the interactive one). Clears the screen and reprints a summary every 2s, Ctrl-C
/// to exit.
fn cmd_watch(path: &Path) -> Result<(), Box<dyn std::error::Error>> {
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
        tx.execute("DELETE FROM metrics WHERE session_id=?1", params![id])?;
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
        tx.execute("DELETE FROM metrics WHERE session_id=?1", params![oldest])?;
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
struct Retention {
    thread: std::thread::JoinHandle<()>,
    interrupt: std::sync::Arc<std::sync::Mutex<Option<rusqlite::InterruptHandle>>>,
}
impl Retention {
    /// `keep_sessions` counts finished sessions; the live one comes on top.
    /// None when the thread could not be started (retried at the next rotation).
    fn spawn(db_path: &Path, keep_sessions: Option<i64>, max_db_bytes: u64) -> Option<Self> {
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
    fn is_finished(&self) -> bool { self.thread.is_finished() }
    /// Wait for it. On a stop signal, interrupt SQLite instead: a long VACUUM
    /// would hold up logout, and an interrupted one just rolls back.
    fn finish(self) {
        while !self.thread.is_finished() {
            if STOP.load(Ordering::SeqCst) {
                if let Some(h) = self.interrupt.lock().ok().as_ref().and_then(|s| s.as_ref()) { h.interrupt(); }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.thread.join();
    }
}
/// CPU ticks each process used during a session, from its cumulative counter.
/// Keyed by pid+starttime, never by name: exec and renames must not split one.
#[derive(Default)]
struct ProcCpu {
    // (first, latest) counter value and latest name
    seen: HashMap<(i64, i64), (f64, f64, String)>,
    // Processes with a process_start event: their counter began at 0 while we
    // were recording, so what they used before the first sample counts too.
    started: HashSet<(i64, i64)>,
}
impl ProcCpu {
    fn key(labels: &str) -> Option<(i64, i64)> {
        Some((label_value(labels, "pid")?.parse().ok()?, label_value(labels, "starttime")?.parse().ok()?))
    }
    /// Payload of a process_start event.
    fn started(&mut self, payload: &str) { self.started.extend(Self::key(payload)); }
    /// One process.cpu_ticks row; rows must come in time order.
    fn sample(&mut self, labels: &str, ticks: f64) {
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
    fn top(&self, n: usize) -> Vec<(&str, (i64, i64), f64)> {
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
fn cmd_prune(path: &Path, keep: i64) -> Result<(), Box<dyn std::error::Error>> {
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

/// Percent-encode a path into a SQLite URI (`file:...?mode=ro`). Only
/// unreserved characters and '/' stay literal; everything else (space, '?',
/// '#', '%', non-ASCII bytes) is escaped so a path can never inject options.
fn sqlite_uri(path: &Path, mode: &str) -> String {
    let mut u = String::from("file:");
    for &b in path.as_os_str().as_bytes() {
        match b {
            b'/' | b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => u.push(b as char),
            _ => u.push_str(&format!("%{b:02X}")),
        }
    }
    u.push_str("?mode=");
    u.push_str(mode);
    u
}
/// Remove a failed export's temporary files, passing the error through.
fn cleanup_tmp(tmp: &Path, e: Box<dyn std::error::Error>) -> Box<dyn std::error::Error> {
    let _ = std::fs::remove_file(tmp);
    for suffix in ["-wal", "-shm"] {
        let mut p = tmp.as_os_str().to_os_string();
        p.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(p));
    }
    e
}
/// Export one session as a standalone single-file DB (no WAL sidecars to
/// copy): create the schema in a temp DB, ATTACH it, INSERT..SELECT the
/// wanted session's rows, detach, leave rollback-journal mode, rename.
/// Copying the whole DB twice (VACUUM INTO + VACUUM) scaled with the source,
/// not with the exported session.
fn cmd_export(path: &Path, want: Option<i64>, out: Option<PathBuf>) -> Result<(), Box<dyn std::error::Error>> {
    let src = open_db_readonly(path)?;
    let session = latest_session(&src, want)?;
    if session == 0 { return Err("no sessions to export".into()); }
    let out = out.unwrap_or_else(|| PathBuf::from(format!("echest-session-{session}.db")));
    if out.exists() { return Err(format!("output already exists: {}", out.display()).into()); }
    // Build beside the destination so the final rename is atomic: a mid-way
    // failure must never leave a plausible-looking full copy at `out`.
    let mut tmp_os = out.clone().into_os_string();
    tmp_os.push(format!(".tmp-{}", std::process::id()));
    let tmp = PathBuf::from(tmp_os);
    let _ = std::fs::remove_file(&tmp);
    let res = (|| -> Result<(), Box<dyn std::error::Error>> {
        // Output connection is writable; the source is attached read-only via
        // a URI so copying rows can never touch the live database.
        create_private_file(&tmp)?;
        let dest = Connection::open_with_flags(&tmp, rusqlite::OpenFlags::default() | rusqlite::OpenFlags::SQLITE_OPEN_URI)?;
        dest.execute_batch("PRAGMA busy_timeout=5000; PRAGMA journal_mode=DELETE;")?;
        dest.execute_batch(SCHEMA_V1)?;
        let src_uri = sqlite_uri(path, "ro");
        let src_uri = src_uri.replace('\'', "''"); // SQL string escaping
        dest.execute_batch(&format!("ATTACH DATABASE '{src_uri}' AS src;"))?;
        // One transaction: the three copies see the same snapshot of a database
        // that may still be recording.
        dest.execute_batch("BEGIN;")?;
        let copy = (|| -> Result<(), Box<dyn std::error::Error>> {
            dest.execute("INSERT INTO main.sessions(id,started_at_unix_ns,ended_at_unix_ns,schema_version,dropped_samples,inserted_samples,metrics_count,events_count) SELECT id,started_at_unix_ns,ended_at_unix_ns,schema_version,dropped_samples,inserted_samples,metrics_count,events_count FROM src.sessions WHERE id=?1", params![session])?;
            dest.execute("INSERT INTO main.metrics(id,session_id,elapsed_ns,wall_unix_ns,metric,value,unit,quality,labels) SELECT id,session_id,elapsed_ns,wall_unix_ns,metric,value,unit,quality,labels FROM src.metrics WHERE session_id=?1", params![session])?;
            dest.execute("INSERT INTO main.events(id,session_id,elapsed_ns,wall_unix_ns,kind,source,payload) SELECT id,session_id,elapsed_ns,wall_unix_ns,kind,source,payload FROM src.events WHERE session_id=?1", params![session])?;
            Ok(())
        })();
        let ended = dest.execute_batch(if copy.is_ok() { "COMMIT;" } else { "ROLLBACK;" });
        let detached = dest.execute_batch("DETACH DATABASE src;");
        copy?;
        ended?;
        detached?;
        // A true single-file DB: rollback journal mode, no sidecars.
        let mode: String = dest.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
        if mode != "delete" { return Err(format!("could not leave WAL mode (journal_mode={mode})").into()); }
        drop(dest);
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
        if out.exists() { return Err(format!("output appeared while exporting: {}", out.display()).into()); }
        std::fs::rename(&tmp, &out)?;
        Ok(())
    })();
    res.map_err(|e| cleanup_tmp(&tmp, e))?;
    log_out!("exported session={session} to {}", out.display());
    Ok(())
}

// ---------- CLI (std args; shortcut: add clap only if parsing outgrows this) ----------
const USAGE: &str = "echest <record|status|timeline|report|freeze|prune|watch|export> [options]  (no subcommand = record)\n  record  [--db PATH] [--seconds N] [--keep-sessions N] [--rotate-seconds N] [--max-db-mb N] [--no-journal]\n  status  [--db PATH] [--json] [--integrity]\n  timeline [--db PATH] [--session ID] [--limit N] [--json] [--since SEC] [--until SEC] [--metric NAME] [--kind NAME]\n  report  [--db PATH] [--session ID]\n  freeze  [--db PATH] [--session ID] [--gap-seconds N]\n  prune   [--db PATH] --keep-sessions N\n  watch   [--db PATH]\n  export  [--db PATH] [--session ID] [--out PATH]";
#[cfg(feature = "tui")]
const USAGE_TUI: &str = "\n  tui     [--db PATH] [--session ID] [--since SEC] [--until SEC] [--metric NAME] [--kind NAME]";
const DEFAULT_ROTATE_SECONDS: u64 = 86_400; // rotate sessions daily by default
const DEFAULT_MAX_DB_MB: u64 = 512;
fn print_usage(to_stderr: bool) {
    #[cfg(feature = "tui")]
    let usage = format!("{USAGE}{USAGE_TUI}");
    #[cfg(not(feature = "tui"))]
    let usage = USAGE.to_string();
    if to_stderr { eprintln!("{usage}"); } else { println!("{usage}"); }
}
fn usage() -> ! {
    print_usage(true);
    std::process::exit(2)
}
fn usage_err(msg: &str) -> ! {
    eprintln!("error: {msg}");
    usage()
}
/// Flags that take a value; all others are switches.
const VALUE_FLAGS: &[&str] = &["db", "seconds", "keep-sessions", "session", "limit", "since", "until", "metric", "kind", "out", "rotate-seconds", "max-db-mb", "gap-seconds"];
/// Reject unknown flags and stray positionals instead of silently ignoring
/// them (a `--second 5` typo must not start an indefinite recording).
/// Supports --flag=value as well as --flag value.
fn validate_args(args: &[String], allowed: &[&str]) {
    let mut i = 2;
    while i < args.len() {
        let a = &args[i];
        if let Some(rest) = a.strip_prefix("--") {
            let (name, inline) = match rest.split_once('=') {
                Some((n, v)) => (n, Some(v)),
                None => (rest, None),
            };
            if !allowed.contains(&name) { usage_err(&format!("unknown flag --{name}")); }
            if inline.is_some() && !VALUE_FLAGS.contains(&name) { usage_err(&format!("--{name} takes no value")); } // boolean flags take no value
            if VALUE_FLAGS.contains(&name) && inline.is_none() {
                if i + 1 >= args.len() { usage_err(&format!("--{name} requires a value")); }
                let val = &args[i + 1];
                // Never swallow the next flag as a value (`--db --seconds`
                // would record into a file named "--seconds").
                if val.starts_with('-') && val.len() > 1 {
                    usage_err(&format!("--{name} requires a value, got flag {val}; use --{name}={val} if it is really a value"));
                }
                i += 2;
                continue;
            }
        } else if a.starts_with('-') && a.len() > 1 {
            usage_err(&format!("unknown flag {a}")); // (--help/-h handled before dispatch)
        } else {
            usage_err(&format!("unexpected argument {a}"));
        }
        i += 1;
    }
}
/// Value of a flag, given as "--name value" or "--name=value".
fn opt(args: &[String], name: &str) -> Option<String> {
    let eq = format!("{name}=");
    for w in args.windows(2) {
        if w[0] == name && !(w[1].starts_with('-') && w[1].len() > 1) { return Some(w[1].clone()); }
    }
    args.iter().find_map(|a| a.strip_prefix(&eq).map(|v| v.to_string()))
}
/// Like `opt`, but from the raw arguments: a path may be any bytes, not just UTF-8.
/// `raw` and the lossy strings `validate_args` checked have the same positions.
fn opt_path(raw: &[OsString], name: &str) -> Option<PathBuf> {
    let eq = format!("{name}=");
    for w in raw.windows(2) {
        let flag_like = w[1].as_bytes().starts_with(b"-") && w[1].len() > 1;
        if w[0] == name && !flag_like { return Some(PathBuf::from(&w[1])); }
    }
    raw.iter().find_map(|a| a.as_bytes().strip_prefix(eq.as_bytes()).map(|v| PathBuf::from(OsStr::from_bytes(v))))
}
/// Like `opt`, parsed; an invalid value ends the program with a usage error.
fn opt_parsed<T: std::str::FromStr>(args: &[String], name: &str) -> Option<T> {
    opt(args, name).map(|s| s.parse().ok().unwrap_or_else(|| usage_err(&format!("invalid value for {name}: {s:?}"))))
}
fn opt_keep_sessions(args: &[String]) -> Option<i64> {
    match opt_parsed::<i64>(args, "--keep-sessions") {
        Some(k) if k >= 0 => Some(k),
        Some(_) => usage_err("--keep-sessions must be >= 0"),
        None => None,
    }
}
fn required_keep_sessions(args: &[String]) -> i64 {
    let keep: i64 = match opt(args, "--keep-sessions") {
        Some(s) => s.parse().ok().unwrap_or_else(|| usage_err(&format!("invalid value for --keep-sessions: {s:?}"))),
        None => usage_err("--keep-sessions is required for prune"), // never default: a bare `prune` must not delete everything
    };
    if keep < 0 { usage_err("--keep-sessions must be >= 0"); }
    keep
}
fn main() {
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL); } // die quietly when piped to `head`, like standard tools
    // env::args() panics on non-UTF-8. Flags are compared as lossy strings;
    // paths are read from the raw arguments.
    let raw: Vec<OsString> = std::env::args_os().collect();
    let mut args: Vec<String> = raw.iter().map(|a| a.to_string_lossy().into_owned()).collect();
    // --help/-h anywhere (incl. after a subcommand) shows usage; `help` works as first arg too.
    if args.len() >= 2 && (args[1] == "help" || args.iter().skip(1).any(|a| a == "--help" || a == "-h")) {
        print_usage(false);
        return;
    }
    // No subcommand (bare `echest`, or flags only like `echest --seconds 5`) means
    // record: autostart launchers and the systemd unit must never no-op silently.
    if args.len() < 2 || args[1].starts_with('-') {
        args.insert(1, "record".to_string());
    }
    let db = match opt_path(&raw, "--db").or_else(default_db) {
        Some(p) => p,
        None => { eprintln!("error: HOME is unset and --db was not given"); std::process::exit(2); }
    };
    let session = opt_parsed(&args, "--session");
    let res = match args[1].as_str() {
        "record" => {
            validate_args(&args, &["db", "seconds", "keep-sessions", "rotate-seconds", "max-db-mb", "no-journal"]);
            let rotate_seconds = opt_parsed::<u64>(&args, "--rotate-seconds").unwrap_or(DEFAULT_ROTATE_SECONDS);
            if rotate_seconds == 0 { usage_err("--rotate-seconds must be > 0"); }
            let max_db_mb = opt_parsed::<u64>(&args, "--max-db-mb").unwrap_or(DEFAULT_MAX_DB_MB);
            cmd_record(db, opt_parsed(&args, "--seconds"), opt_keep_sessions(&args), Duration::from_secs(rotate_seconds), max_db_mb.saturating_mul(1024 * 1024), !args.iter().any(|a| a == "--no-journal"))
        }
        "status" => { validate_args(&args, &["db", "json", "integrity"]); with_stdout(|out| cmd_status(&db, args.iter().any(|a| a == "--json"), args.iter().any(|a| a == "--integrity"), out)) }
        "timeline" => {
            validate_args(&args, &["db", "session", "limit", "json", "since", "until", "metric", "kind"]);
            let secs = |name: &str| opt_parsed::<f64>(&args, name).map(|s| if !s.is_finite() || s < 0.0 { usage_err(&format!("{name} must be a finite number >= 0")) } else { (s * 1e9) as i64 });
            let filter = TimelineFilter { since_ns: secs("--since"), until_ns: secs("--until"), metric: opt(&args, "--metric"), kind: opt(&args, "--kind") };
            with_stdout(|out| cmd_timeline(&db, session, opt_parsed(&args, "--limit").unwrap_or(200), args.iter().any(|a| a == "--json"), &filter, out))
        }
        "report" => { validate_args(&args, &["db", "session"]); with_stdout(|out| cmd_report(&db, session, out)) }
        "freeze" => { validate_args(&args, &["db", "session", "gap-seconds"]); 
            let gap = opt_parsed::<i64>(&args, "--gap-seconds").unwrap_or(3);
            if gap < 1 { usage_err("--gap-seconds must be >= 1"); }
            with_stdout(|out| cmd_freeze(&db, session, gap, out))
        }
        "prune" => { validate_args(&args, &["db", "keep-sessions"]); cmd_prune(&db, required_keep_sessions(&args)) }
        "watch" => { validate_args(&args, &["db"]); cmd_watch(&db) }
        #[cfg(feature = "tui")]
        "tui" => {
            validate_args(&args, &["db", "session", "since", "until", "metric", "kind"]);
            let secs = |name: &str| opt_parsed::<f64>(&args, name).map(|s| if !s.is_finite() || s < 0.0 { usage_err(&format!("{name} must be a finite number >= 0")) } else { (s * 1e9) as i64 });
            let filter = TimelineFilter { since_ns: secs("--since"), until_ns: secs("--until"), metric: opt(&args, "--metric"), kind: opt(&args, "--kind") };
            tui::cmd_tui(&db, session, &filter)
        }
        "export" => { validate_args(&args, &["db", "session", "out"]); cmd_export(&db, session, opt_path(&raw, "--out")) }
        _ => usage_err(&format!("unknown command {}", args[1])),
    };
    if let Err(e) = res { eprintln!("error: {e}"); std::process::exit(1); }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn proc_stat_comm_with_spaces_and_parens() {
        // comm = "weird (name) x": fields after LAST ')' only.
        let s = "123 (weird (name) x) S 1 2 3 4 5 6 7 8 9 10 100 20 0 0 0 0 0 0 555 999 42 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0";
        let p = parse_proc_stat(s).expect("parse");
        assert_eq!(p.pid, 123);
        assert_eq!(p.comm, "weird (name) x");
        assert_eq!(p.utime, 100.0);
        assert_eq!(p.stime, 20.0);
        assert_eq!(p.starttime, 555);
        assert_eq!(p.state, 'S');
        assert_eq!(p.rss_pages, 42); // field 24; 999 above is field 23 (vsize)
    }
    #[test]
    fn proc_stat_rejects_truncated() { assert!(parse_proc_stat("1 (x) S 1 2").is_none()); }
    #[test]
    fn hypr_strips_window_titles() {
        assert_eq!(parse_hypr_line("openwindow>>0x1,2,firefox,Secret Title").unwrap().1, "0x1,2,firefox");
        assert_eq!(parse_hypr_line("closewindow>>0x1,Secret Title").unwrap().1, "0x1");
        assert_eq!(parse_hypr_line("activewindow>>firefox,Secret Title").unwrap().1, "firefox");
        assert_eq!(parse_hypr_line("workspace>>2").unwrap().1, "2");
        // Title-bearing events: no title may reach the DB through the catch-all.
        assert_eq!(parse_hypr_line("windowtitle>>Secret Title").unwrap().1, "");
        assert_eq!(parse_hypr_line("windowtitlev2>>0x1,Secret Title").unwrap().1, "0x1");
    }
    #[test]
    fn no_catchup_after_missed_deadline() {
        let t0 = Instant::now();
        let late = t0 + Duration::from_secs(60);
        let n = next_deadline(t0, Duration::from_secs(1), late);
        assert!(n >= late + Duration::from_secs(1) - Duration::from_millis(1));
        assert!(n < late + Duration::from_secs(2));
    }
    #[test]
    fn parsers_skip_loop_and_parse_counters() {
        assert!(parse_cpu("cpu  1 2 3 4 5 6 7 8 9 10\n").len() == 10);
        let d = parse_diskstats("   7       0 loop0 1 0 8 0 2 0 16 0 0 0 0 0 0 0 0 0 0\n 259       0 nvme0n1 10 0 100 0 20 0 200 0 0 0 0 0 0 0 0 0 0\n");
        assert_eq!(d.len(), 4);
        assert!(matches!(&d[0], Obs::Metric { metric, value: Some(v), .. } if *metric=="disk.read_bytes" && *v==51200.0));
        let n = parse_netdev("Inter-|   Receive        |  Transmit\n  eth0: 1000 1 0 0 0 0 0 0 2000 2 0 0 0 0 0 0\n");
        assert_eq!(n.len(), 2);
        assert_eq!(fmt_time(0), "1970-01-01 00:00:00Z");
    }
    #[test]
    fn json_escape_covers_quotes_and_controls() {
        assert_eq!(json_escape("a\"b\\c\nd"), "a\\\"b\\\\c\\nd");
        assert_eq!(json_escape("plain"), "plain");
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
    fn value_groups_numbers_parameters() {
        assert_eq!(value_groups(0, 8), "");
        assert_eq!(value_groups(1, 3), "(?1,?2,?3)");
        assert_eq!(value_groups(2, 2), "(?1,?2),(?3,?4)");
    }
    #[test]
    fn sqlite_uri_escapes_path() {
        assert_eq!(sqlite_uri(Path::new("/tmp/a b?#.db"), "ro"), "file:/tmp/a%20b%3F%23.db?mode=ro");
        assert_eq!(sqlite_uri(Path::new("/data/echest.db"), "ro"), "file:/data/echest.db?mode=ro");
    }
    #[test]
    fn psi_loadavg_vmstat_parsers() {
        let p = parse_psi("memory", "some avg10=1.50 avg60=0.25 avg300=0.01 total=123456\nfull avg10=0.75 avg60=0.10 avg300=0.00 total=65432\n");
        assert!(p.iter().any(|o| matches!(o, Obs::Metric { metric, value: Some(v), .. } if metric.as_ref()=="psi.memory.some.avg10" && *v==1.5)));
        assert!(p.iter().any(|o| matches!(o, Obs::Metric { metric, value: Some(v), .. } if metric.as_ref()=="psi.memory.full.total_us" && *v==65432.0)));
        let l = parse_loadavg("0.52 0.58 0.59 2/1234 5678\n");
        assert!(l.iter().any(|o| matches!(o, Obs::Metric { metric, value: Some(v), .. } if metric.as_ref()=="load.1min" && *v==0.52)));
        assert!(l.iter().any(|o| matches!(o, Obs::Metric { metric, value: Some(v), .. } if metric.as_ref()=="proc.runnable" && *v==2.0)));
        let vm = parse_vmstat("pswpin 10\npswpout 4\noom_kill 1\nnr_free_pages 99\n");
        assert_eq!(vm.len(), 3);
        assert!(vm.iter().any(|o| matches!(o, Obs::Metric { metric, value: Some(v), .. } if metric.as_ref()=="vm.oom_kill" && *v==1.0)));
    }
    #[test]
    fn size_cap_deletes_no_more_than_needed() {
        let dir = std::env::temp_dir().join(format!("echest-prunesize-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let db = dir.join("a.db");
        let mut conn = open_db(&db).unwrap();
        // Ten equal sessions, about 1 MB each.
        for s in 1..=10i64 {
            conn.execute("INSERT INTO sessions(id,started_at_unix_ns,ended_at_unix_ns,schema_version) VALUES(?1,0,1,1)", params![s]).unwrap();
            let rows: Vec<(i64, Obs)> = (0..5000).map(|i| (i, ml("disk.read_bytes", i as f64, "bytes", format!("dev=disk{i}")))).collect();
            insert_batch(&mut conn, s, Instant::now(), &rows, None).unwrap();
        }
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);").unwrap();
        let full = std::fs::metadata(&db).unwrap().len();
        let pruned = prune_to_size(&mut conn, &db, full * 75 / 100).unwrap();
        assert_eq!(pruned, 3, "a 75% cap needs three of ten equal sessions gone");
        assert!(std::fs::metadata(&db).unwrap().len() <= full * 75 / 100);
        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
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
    #[test]
    fn printable_neutralizes_escapes() {
        assert_eq!(printable("plain é"), "plain é");
        assert_eq!(printable("a\x1b[2Jb"), "a\u{FFFD}[2Jb");
    }
    #[test]
    fn meminfo_bytes() {
        let o = parse_meminfo("MemTotal:       1024 kB\nMemAvailable:    512 kB\n");
        assert_eq!(o.len(), 2);
        assert!(matches!(&o[1], Obs::Metric { value: Some(v), .. } if *v == 524288.0));
    }
}
