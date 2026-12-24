//! Parsers for /proc files. Pure functions, so they can be tested with text.

use crate::obs::{Obs, m, ml, unavailable};

pub const CPU_METRICS: [&str; 10] = [
    "cpu.user_ticks", "cpu.nice_ticks", "cpu.system_ticks", "cpu.idle_ticks", "cpu.iowait_ticks",
    "cpu.irq_ticks", "cpu.softirq_ticks", "cpu.steal_ticks", "cpu.guest_ticks", "cpu.guest_nice_ticks",
];
/// The aggregate "cpu " line of /proc/stat.
pub fn parse_cpu(s: &str) -> Vec<Obs> {
    for line in s.lines() {
        if let Some(rest) = line.strip_prefix("cpu ") {
            return rest.split_whitespace().zip(CPU_METRICS).filter_map(|(v, name)| {
                v.parse::<f64>().ok().map(|x| m(name, x, "ticks"))
            }).collect();
        }
    }
    vec![unavailable("cpu.total_ticks")]
}
pub fn parse_meminfo(s: &str) -> Vec<Obs> {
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
pub fn parse_diskstats(s: &str) -> Vec<Obs> {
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
pub fn parse_netdev(s: &str) -> Vec<Obs> {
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
/// PSI: how much work stalled on CPU/memory/IO. The 10s average is for reading
/// along; avg60 and avg300 follow from `total` and are not stored. The
/// cumulative `total` counter: the counter delta across a freeze still
/// quantifies the stall even though the recorder could not sample during it.
pub fn parse_psi(res: &str, s: &str) -> Vec<Obs> {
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
pub fn parse_loadavg(s: &str) -> Vec<Obs> {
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
pub fn parse_vmstat(s: &str) -> Vec<Obs> {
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
pub struct ProcStat { pub pid: i64, pub comm: String, pub state: char, pub utime: f64, pub stime: f64, pub starttime: i64, pub rss_pages: i64 }
/// Parse /proc/PID/stat; None if it is truncated or malformed.
pub fn parse_proc_stat(s: &str) -> Option<ProcStat> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::parse_hypr_line;
    use crate::time::fmt_time;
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
    fn meminfo_bytes() {
        let o = parse_meminfo("MemTotal:       1024 kB\nMemAvailable:    512 kB\n");
        assert_eq!(o.len(), 2);
        assert!(matches!(&o[1], Obs::Metric { value: Some(v), .. } if *v == 524288.0));
    }
}
