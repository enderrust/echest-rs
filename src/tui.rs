//! Interactive terminal explorer (hand-rolled, std + libc only).
//! Shortcut: no ratatui/crossterm — ANSI escapes + termios raw mode via the
//! already-vendored libc. Upgrade only if this stops being enough.
//!
//! One thread: read keys, update `App`, let `build_lines` turn it into one
//! string per screen row, and `diff_frame` send the rows that changed. Rows are
//! held in memory (`Loaded`); `App::view` lists the ones that pass the filter,
//! and `selected`/`scroll` are positions in that view.

use crate::{cpu_totals, fmt_time, latest_session, load_timeline, now_ns, open_db_readonly, peak_rates, ProcCpu, TimelineFilter, TimelineRow};
use rusqlite::{params, Connection};
use std::collections::HashMap;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

static STOP: &AtomicBool = &crate::STOP;

// ---------- terminal ----------
static SAVED: std::sync::OnceLock<std::sync::Mutex<Option<libc::termios>>> = std::sync::OnceLock::new();
/// Leave raw mode, mouse reporting and the alternate screen. Safe to call twice.
fn restore_terminal() {
    if let Some(m) = SAVED.get().and_then(|mm| mm.lock().ok()).and_then(|g| *g) {
        unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &m) };
    }
    let mut so = std::io::stdout();
    let _ = write!(so, "\x1b[?1006l\x1b[?1003l\x1b[?1000l\x1b[?25h\x1b[?1049l");
    let _ = so.flush();
}
/// Raw mode for as long as it lives; also undone on panic.
struct RawGuard;
impl RawGuard {
    fn enable() -> Result<RawGuard, Box<dyn std::error::Error>> {
        if unsafe { libc::isatty(libc::STDIN_FILENO) } == 0 || unsafe { libc::isatty(libc::STDOUT_FILENO) } == 0 {
            return Err("tui needs a terminal (stdin and stdout must be ttys); use timeline/report/watch instead".into());
        }
        let mut saved: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(libc::STDIN_FILENO, &mut saved) } != 0 {
            return Err("tcgetattr failed".into());
        }
        // Restore even on panic: terminal must not stay in raw mode / alt screen.
        let prev_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore_terminal();
            prev_hook(info);
        }));
        let _ = SAVED.set(std::sync::Mutex::new(Some(saved)));
        let mut raw = saved;
        unsafe { libc::cfmakeraw(&mut raw); }
        if unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &raw) } != 0 {
            return Err("tcsetattr failed: cannot enter raw mode".into());
        }
        let mut so = std::io::stdout();
        // On failure the guard does not exist yet, so Drop would never restore:
        // undo raw mode here before returning.
        if let Err(e) = write!(so, "\x1b[?1049h\x1b[?25l\x1b[?1003h\x1b[?1006h").and_then(|_| so.flush()) {
            restore_terminal();
            return Err(e.into());
        }
        Ok(RawGuard)
    }
}
impl Drop for RawGuard {
    fn drop(&mut self) { restore_terminal(); }
}
/// (columns, rows), 80x24 if the terminal does not say.
fn term_size() -> (usize, usize) {
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    let r = unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut ws) };
    if r == 0 && ws.ws_col > 0 && ws.ws_row > 0 {
        (ws.ws_col as usize, ws.ws_row as usize)
    } else {
        (80, 24)
    }
}
/// Wait up to `ms` for input.
fn poll_readable(ms: i32) -> bool {
    let mut pfd = libc::pollfd { fd: libc::STDIN_FILENO, events: libc::POLLIN, revents: 0 };
    // HUP/ERR too: on terminal hangup poll wakes without POLLIN, and ignoring
    // it would spin forever instead of reading EOF and exiting.
    unsafe { libc::poll(&mut pfd, 1, ms) == 1 && (pfd.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0 }
}

/// One read(2) from stdin. Not std's Stdin: its internal buffer can swallow
/// input that poll() then no longer reports, leaving keys stuck until the next
/// one is pressed. Ok(None) means interrupted by a signal, Ok(Some(0)) is EOF.
fn read_stdin(buf: &mut [u8]) -> std::io::Result<Option<usize>> {
    let n = unsafe { libc::read(libc::STDIN_FILENO, buf.as_mut_ptr().cast(), buf.len()) };
    if n >= 0 { return Ok(Some(n as usize)); }
    let e = std::io::Error::last_os_error();
    if e.kind() == std::io::ErrorKind::Interrupted { Ok(None) } else { Err(e) }
}

// ---------- keys ----------
#[derive(Debug, Clone, PartialEq)]
enum Key {
    Char(char),
    Enter,
    Esc,
    Backspace,
    Tab,
    Up,
    Down,
    PageUp,
    PageDown,
    Home,
    End,
    CtrlC,
    CtrlP,
    Mouse { code: u32, x: u16, y: u16, release: bool },
    Other,
}
/// Stateful byte-stream parser: escape sequences split across reads are held
/// until complete (a lone Esc flushes after 50ms), SGR mouse reports and
/// modified-arrow sequences (ESC [ 1;5A etc.) are understood.
struct InputParser {
    buf: Vec<u8>,
    pos: usize, // consumed prefix of buf; compacted once it passes half
    pending_since: Option<Instant>,
}
impl Default for InputParser {
    fn default() -> Self { Self::new() }
}
impl InputParser {
    fn new() -> Self { Self { buf: Vec::new(), pos: 0, pending_since: None } }
    /// Unconsumed bytes. A cursor instead of draining from the front keeps
    /// parsing a large paste linear instead of O(n^2).
    fn pending(&self) -> &[u8] { &self.buf[self.pos..] }
    fn consume(&mut self, n: usize) {
        self.pos += n;
        if self.pos >= self.buf.len() {
            self.buf.clear();
            self.pos = 0;
        } else if self.pos > self.buf.len() / 2 {
            self.buf.drain(..self.pos);
            self.pos = 0;
        }
    }
    /// Add bytes and return the keys they complete.
    fn feed(&mut self, bytes: &[u8]) -> Vec<Key> {
        self.buf.extend_from_slice(bytes);
        let mut out = Vec::new();
        loop {
            if self.pending().is_empty() { break; }
            match self.parse_one() {
                Some(k) => out.push(k),
                None => break, // incomplete sequence: wait for more bytes
            }
        }
        if self.pending().len() > 64 {
            // Hostile/incomplete sequence: never grow or rescan without bound.
            self.buf.clear();
            self.pos = 0;
            out.push(Key::Other);
        }
        // Refresh the deadline on every new byte: a sequence trickling in must
        // not be flushed mid-way.
        self.pending_since = if self.pending().is_empty() { None } else { Some(Instant::now()) };
        out
    }
    /// After a timeout, a lone ESC is a real Esc key; other partial junk is Other.
    fn flush_expired(&mut self, now: Instant) -> Vec<Key> {
        match self.pending_since {
            Some(s) if now.duration_since(s) >= Duration::from_millis(50) && !self.pending().is_empty() => {
                let was_lone_esc = self.pending() == [27];
                self.buf.clear();
                self.pos = 0;
                self.pending_since = None;
                vec![if was_lone_esc { Key::Esc } else { Key::Other }]
            }
            _ => Vec::new(),
        }
    }
    #[cfg(test)]
    fn flush_all(&mut self) -> Vec<Key> {
        if self.pending().is_empty() { return Vec::new(); }
        let was_lone_esc = self.pending() == [27];
        self.buf.clear();
        self.pos = 0;
        self.pending_since = None;
        vec![if was_lone_esc { Key::Esc } else { Key::Other }]
    }
    /// Parse one complete key from the front of the buffer; None = need more bytes.
    fn parse_one(&mut self) -> Option<Key> {
        let b = *self.pending().first()?;
        match b {
            3 => { self.consume(1); Some(Key::CtrlC) }
            16 => { self.consume(1); Some(Key::CtrlP) }
            21 => { self.consume(1); Some(Key::PageUp) }   // Ctrl-U
            4 => { self.consume(1); Some(Key::PageDown) } // Ctrl-D
            b'\r' | b'\n' => { self.consume(1); Some(Key::Enter) }
            b'\t' => { self.consume(1); Some(Key::Tab) }
            127 | 8 => { self.consume(1); Some(Key::Backspace) }
            27 => {
                if self.pending().len() < 2 { return None; }
                if self.pending()[1] == b'[' {
                    // SGR mouse: ESC [ < code ; x ; y M/m
                    if self.pending().len() >= 3 && self.pending()[2] == b'<' {
                        let (end, code, x, y, release) = {
                            let seq = self.pending();
                            let end = seq.iter().position(|&c| c == b'M' || c == b'm')?;
                            let body = std::str::from_utf8(&seq[3..end]).unwrap_or("");
                            let mut parts = body.split(';');
                            let code: u32 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
                            let x: u16 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
                            let y: u16 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
                            (end, code, x, y, seq[end] == b'm')
                        };
                        self.consume(end + 1);
                        return Some(Key::Mouse { code, x, y, release });
                    }
                    let (s, n) = {
                        let seq = self.pending();
                        let mut j = 2;
                        while j < seq.len() && !(0x40..=0x7e).contains(&seq[j]) { j += 1; }
                        if j >= seq.len() { return None; }
                        (std::str::from_utf8(&seq[2..=j]).unwrap_or("").to_string(), j + 1)
                    };
                    self.consume(n);
                    // Final byte decides; modifier params (1;5 etc.) are ignored.
                    return Some(match s.chars().last() {
                        Some('A') => Key::Up,
                        Some('B') => Key::Down,
                        Some('H') => Key::Home,
                        Some('F') => Key::End,
                        // "5~", or "5;2~" with a modifier.
                        Some('~') => match s.trim_end_matches('~').split(';').next().unwrap_or("") {
                            "5" => Key::PageUp,
                            "6" => Key::PageDown,
                            "1" | "7" => Key::Home,
                            "4" | "8" => Key::End,
                            _ => Key::Other,
                        },
                        _ => Key::Other,
                    });
                }
                if self.pending()[1] == b'O' {
                    if self.pending().len() < 3 { return None; }
                    let c = self.pending()[2];
                    self.consume(3);
                    return Some(match c { b'A' => Key::Up, b'B' => Key::Down, b'H' => Key::Home, b'F' => Key::End, _ => Key::Other });
                }
                self.consume(1);
                Some(Key::Esc)
            }
            b if b < 0x20 => { self.consume(1); Some(Key::Other) }
            _ => {
                // One UTF-8 char; decode at most 4 bytes and hold an incomplete
                // trailing char until more arrive. No owned String per key.
                let mut invalid = false;
                let parsed: Option<(char, usize)> = {
                    let view = self.pending();
                    let take = view.len().min(4);
                    match std::str::from_utf8(&view[..take]) {
                        Ok(s) => s.chars().next().map(|c| (c, c.len_utf8())),
                        Err(e) if e.valid_up_to() > 0 => {
                            let valid = e.valid_up_to();
                            std::str::from_utf8(&view[..valid]).ok().and_then(|s| s.chars().next()).map(|c| (c, c.len_utf8()))
                        }
                        Err(e) if e.error_len().is_none() => return None,
                        Err(_) => { invalid = true; None }
                    }
                };
                if invalid { self.consume(1); return Some(Key::Other); }
                let (c, n) = parsed?;
                self.consume(n);
                Some(Key::Char(c))
            }
        }
    }
}
#[cfg(test)]
fn parse_keys(bytes: &[u8]) -> Vec<Key> {
    let mut p = InputParser::new();
    let mut out = p.feed(bytes);
    out.extend(p.flush_all());
    out
}

// ---------- themes ----------
#[derive(Clone, Copy)]
struct Theme {
    name: &'static str,
    accent: (u8, u8, u8),
    accent2: (u8, u8, u8),
    cpu: (u8, u8, u8),
    mem: (u8, u8, u8),
    disk: (u8, u8, u8),
    proc: (u8, u8, u8),
    net: (u8, u8, u8),
}
const THEMES: &[Theme] = &[
    Theme { name: "Midnight", accent: (0, 229, 255), accent2: (255, 0, 200), cpu: (255, 176, 0), mem: (0, 200, 255), disk: (255, 80, 220), proc: (80, 255, 140), net: (80, 140, 255) },
    Theme { name: "Matrix", accent: (0, 255, 65), accent2: (0, 180, 90), cpu: (140, 255, 140), mem: (0, 220, 160), disk: (170, 255, 170), proc: (0, 255, 65), net: (90, 200, 120) },
    Theme { name: "Sunset", accent: (255, 110, 64), accent2: (255, 45, 120), cpu: (255, 160, 0), mem: (255, 220, 120), disk: (255, 80, 80), proc: (255, 200, 80), net: (255, 140, 180) },
    Theme { name: "Mono", accent: (220, 220, 220), accent2: (140, 140, 140), cpu: (200, 200, 200), mem: (170, 170, 170), disk: (230, 230, 230), proc: (150, 150, 150), net: (190, 190, 190) },
];
fn push_fg(out: &mut String, c: (u8, u8, u8)) {
    use std::fmt::Write as _;
    let _ = write!(out, "\x1b[38;2;{};{};{}m", c.0, c.1, c.2);
}
fn push_bg(out: &mut String, c: (u8, u8, u8)) {
    use std::fmt::Write as _;
    let _ = write!(out, "\x1b[48;2;{};{};{}m", c.0, c.1, c.2);
}
fn rgb_fg(c: (u8, u8, u8)) -> String { let mut s = String::new(); push_fg(&mut s, c); s }
fn rgb_bg(c: (u8, u8, u8)) -> String { let mut s = String::new(); push_bg(&mut s, c); s }
/// Mix two colors: `f` 0 is `a`, 1 is `b`.
fn lerp(a: (u8, u8, u8), b: (u8, u8, u8), f: f64) -> (u8, u8, u8) {
    let mix = |x: u8, y: u8| (x as f64 + (y as f64 - x as f64) * f).round().clamp(0.0, 255.0) as u8;
    (mix(a.0, b.0), mix(a.1, b.1), mix(a.2, b.2))
}
/// Per-character truecolor gradient with a moving phase (animated header).
fn gradient_text(plain: &str, width: usize, phase: usize, theme: &Theme) -> String {
    let mut out = String::with_capacity(width * 20 + 4);
    let span = (width * 2).max(1);
    for (i, ch) in plain.chars().take(width).enumerate() {
        let p = ((i + phase) % span) as f64 / width.max(1) as f64;
        let f = if p <= 1.0 { p } else { 2.0 - p };
        push_fg(&mut out, lerp(theme.accent, theme.accent2, f));
        out.push(ch);
    }
    out.push_str("\x1b[0m");
    out
}
/// Multi-row block chart: values 0..100 -> height lines, downsampled by max to width.
fn bar_chart(values: &[f64], width: usize, height: usize) -> Vec<String> {
    if width == 0 || height == 0 || values.is_empty() { return Vec::new(); }
    let sampled: Vec<f64> = if values.len() <= width {
        values.to_vec()
    } else {
        let step = values.len().div_ceil(width);
        values.chunks(step).map(|c| c.iter().cloned().fold(0.0f64, f64::max)).collect()
    };
    let mut lines = Vec::new();
    for row in (0..height).rev() {
        let mut line = String::new();
        for v in &sampled {
            let level = (v / 100.0).clamp(0.0, 1.0) * height as f64;
            let fill = level - row as f64;
            line.push(if fill >= 1.0 { '█' } else if fill >= 0.5 { '▄' } else { ' ' });
        }
        line.extend(std::iter::repeat_n(' ', width.saturating_sub(sampled.len())));
        lines.push(line);
    }
    lines
}

// ---------- data / summary ----------
#[derive(Clone, Copy, PartialEq)]
enum TypeMode { All, Metrics, Events }
struct Summary {
    duration_s: f64,
    cpu_peak: Option<(f64, i64)>,      // (% busy, elapsed_ns)
    mem_min: Option<(f64, i64)>,       // (% available, elapsed_ns)
    disk_peak: Option<(String, f64, i64)>, // (dev, MB/s, elapsed_ns) write peak
    top_procs: Vec<(String, f64)>,   // (comm, cpu ticks used), desc, max 3
    cpu_buckets: Vec<f64>,
}
/// One pass over CPU counter rows, shared by peak, buckets and severity.
#[derive(Default)]
struct CpuSeries {
    busy: std::collections::BTreeMap<i64, f64>, // interval end elapsed -> busy fraction 0..1
    intervals: Vec<(i64, i64, f64)>,            // (start, end, raw busy %) in time order
}
fn cpu_series(rows: &[TimelineRow]) -> CpuSeries {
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
fn summarize(rows: &[TimelineRow]) -> Summary { summarize_with_cpu(rows, &cpu_series(rows)) }
fn type_matches(r: &TimelineRow, mode: TypeMode) -> bool {
    match mode {
        TypeMode::All => true,
        TypeMode::Metrics => r.is_metric,
        TypeMode::Events => !r.is_metric,
    }
}
#[cfg(test)]
fn search_text(r: &TimelineRow) -> String {
    format!("{} {} {} {} {}", r.name, r.labels, r.source, r.payload, r.value.map(|v| v.to_string()).unwrap_or_default())
}
/// Lowercased search text written into one reused buffer: no intermediate
/// format! String and no second allocation for to_lowercase().
fn search_text_lower_into(r: &TimelineRow, buf: &mut String) {
    use std::fmt::Write as _;
    buf.clear();
    for (i, field) in [&r.name, &r.labels, &r.source, &r.payload].into_iter().enumerate() {
        if i > 0 { buf.push(' '); }
        for c in field.chars() { buf.extend(c.to_lowercase()); }
    }
    buf.push(' ');
    if let Some(v) = r.value { let _ = write!(buf, "{v}"); }
}
#[cfg(test)]
fn row_matches(r: &TimelineRow, text: &str, mode: TypeMode) -> bool {
    type_matches(r, mode) && (text.is_empty() || search_text(r).to_lowercase().contains(&text.to_lowercase()))
}
fn row_text(r: &TimelineRow) -> String {
    if r.is_metric {
        let val = r.value.map(|x| format!("{x}")).unwrap_or_else(|| "MISSING".into());
        format!("METRIC {}={} q={} {}", r.name, val, r.quality, r.labels)
    } else {
        format!("EVENT {} src={} {}", r.name, r.source, r.payload)
    }
}
fn detail_lines(r: &TimelineRow) -> Vec<String> {
    let mut v = vec![
        format!("type: {}", if r.is_metric { "metric" } else { "event" }),
        format!("name: {}", r.name),
        format!("elapsed: +{:.3}s", r.elapsed as f64 / 1e9),
        format!("wall: {}", fmt_time(r.wall)),
    ];
    if r.is_metric {
        v.push(format!("value: {}", r.value.map(|x| format!("{x}")).unwrap_or_else(|| "null (missing/unavailable)".into())));
        v.push(format!("quality: {}", r.quality));
        v.push(format!("labels: {}", r.labels));
    } else {
        v.push(format!("source: {}", r.source));
        v.push(format!("payload: {}", r.payload));
    }
    v.push(String::new());
    v.push("full row:".into());
    v.push(row_text(r));
    v
}

// ---------- command palette ----------
const PALETTE_COMMANDS: &[(&str, &str)] = &[
    ("quit", "Quit"),
    ("top", "Go to top"),
    ("bottom", "Go to bottom"),
    ("refresh", "Refresh data"),
    ("auto", "Toggle auto-refresh"),
    ("follow", "Toggle follow mode"),
    ("sort", "Cycle sort mode"),
    ("type-all", "Show all rows"),
    ("type-metrics", "Metrics only"),
    ("type-events", "Events only"),
    ("filter", "Filter timeline..."),
    ("clear-filter", "Clear filter"),
    ("theme", "Cycle color theme"),
    ("detail", "Toggle fullscreen detail"),
    ("help", "Help overlay"),
    ("split-inc", "Widen timeline"),
    ("split-dec", "Narrow timeline"),
    ("bookmark", "Toggle bookmark on row"),
    ("bookmark-next", "Next bookmark"),
    ("bookmark-prev", "Previous bookmark"),
    ("jump-peak", "Jump to peak value"),
    ("jump-trough", "Jump to trough value"),
    ("globe", "Toggle globe view"),
];
/// Match `query` as a subsequence of `candidate`; None if it is not one.
/// Higher is better: word starts and consecutive letters count extra.
fn fuzzy_score(query: &str, candidate: &str) -> Option<u32> {
    if query.is_empty() { return Some(50); }
    let q: Vec<char> = query.to_lowercase().chars().collect();
    let c: Vec<char> = candidate.to_lowercase().chars().collect();
    let mut score: i32 = 100;
    let mut qi = 0usize;
    let mut prev_match: Option<usize> = None;
    let mut prev_sep = true;
    for (ci, &ch) in c.iter().enumerate() {
        if qi < q.len() && ch == q[qi] {
            if prev_sep { score += 15; }
            if prev_match == Some(ci.wrapping_sub(1)) && ci > 0 { score += 10; }
            if qi == 0 { score -= ci as i32; }
            prev_match = Some(ci);
            qi += 1;
        }
        prev_sep = matches!(ch, ' ' | '-' | '_' | '/' | ':');
    }
    if qi == q.len() { Some(score.max(0) as u32) } else { None }
}
fn palette_filtered<'a>(query: &str, cmds: &'a [(&'static str, &'static str)]) -> Vec<(&'a str, &'a str, u32)> {
    let mut out: Vec<(&'a str, &'a str, u32)> = cmds.iter().filter_map(|(id, title)| fuzzy_score(query, title).map(|s| (*id, *title, s))).collect();
    out.sort_by(|a, b| b.2.cmp(&a.2).then(a.1.cmp(b.1)));
    out
}

// ---------- app state ----------
/// The loaded rows of a session and everything derived from them once.
struct Loaded {
    session: i64,
    session_open: bool,
    summary: Summary,
    rows: Vec<TimelineRow>,
    // Rows' search text, lowercased once: built on the first non-empty filter
    // only, so an unfiltered reload never pays for it.
    hay: Option<Vec<String>>,
    sev: Vec<f64>,    // severity per row, precomputed: severity_at per marker per frame was costly
    row_text: Vec<Option<String>>, // formatted row text, filled lazily and dropped on reload
    truncated: bool,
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
type RowKey = (bool, i64);
fn row_key(r: &TimelineRow) -> RowKey { (r.is_metric, r.id) }
/// Load a session (the newest if none is given) and derive summary and severity.
fn load(conn: &Connection, session_want: Option<i64>, filter: &TimelineFilter) -> Result<Loaded, Box<dyn std::error::Error>> {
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
#[derive(Clone, Copy, PartialEq, Debug)]
enum Focus { Timeline, Detail }
#[derive(Clone, Copy, PartialEq, Debug)]
enum SortMode { Chrono, Name, Value }
#[derive(Clone, Copy, Default)]
struct Layout {
    timeline: (usize, usize, usize, usize), // (x, y, w, h) outer box
    summary: (usize, usize, usize, usize),
    detail: (usize, usize, usize, usize),
    timeline_visible: usize,
}
impl Layout {
    fn contains(rect: &(usize, usize, usize, usize), x: usize, y: usize) -> bool {
        let (rx, ry, rw, rh) = *rect;
        rw > 0 && rh > 0 && x >= rx && x < rx + rw && y >= ry && y < ry + rh
    }
}
#[derive(Clone, Copy, PartialEq)]
enum Mode { Normal, FilterInput, Help, Palette }
struct App {
    loaded: Loaded,
    view: Vec<usize>,
    selected: usize,
    scroll: usize,
    detail_scroll: usize,
    focus: Focus,
    mode: Mode,
    filter_text: String,
    filter_draft: String,
    filter_before: String,
    type_mode: TypeMode,
    sort_mode: SortMode,
    follow: bool,
    detail_full: bool,
    status: String,
    auto_refresh: bool,
    last_refresh: Instant,
    layout: Layout,
    frame_count: u64,
    last_click: Option<(Instant, u16, u16)>,
    theme_idx: usize,
    split_pct: usize,
    globe_open: bool,
    globe_yaw: f64,
    globe_pitch: f64,
    globe_zoom: f64,
    globe_auto: bool,
    globe_markers: Vec<(usize, usize, usize)>, // (x, y, row index): labels built on hover only
    globe_grid: Vec<Option<(u8, u8, u8)>>,     // flat subcell canvas, resized once and reused
    last_mouse: Option<(u16, u16)>,
    palette_query: String,
    palette_index: usize,
    mouse_down: bool,
    bookmarks: std::collections::HashSet<RowKey>,
    view_stale: bool,        // filter text changed: rebuild the view before using it
    refresh_requested: bool, // reload on the next loop pass
    help_scroll: usize,      // like detail_scroll, clamped when drawn
    detail_of: Option<RowKey>, // row detail_scroll belongs to
}
/// Longest filter kept; more than any row could match anyway.
const MAX_FILTER_CHARS: usize = 256;
impl App {
    fn new(loaded: Loaded) -> Self {
        let mut a = App { loaded, view: Vec::new(), selected: 0, scroll: 0, detail_scroll: 0, focus: Focus::Timeline, mode: Mode::Normal, filter_text: String::new(), filter_draft: String::new(), filter_before: String::new(), type_mode: TypeMode::All, sort_mode: SortMode::Chrono, follow: false, detail_full: false, status: String::new(), auto_refresh: false, last_refresh: Instant::now(), layout: Layout::default(), frame_count: 0, last_click: None, theme_idx: 0, split_pct: 62, palette_query: String::new(), palette_index: 0, mouse_down: false, bookmarks: std::collections::HashSet::new(), globe_open: false, globe_yaw: 0.0, globe_pitch: 0.0, globe_zoom: 1.0, globe_auto: true, globe_markers: Vec::new(), globe_grid: Vec::new(), last_mouse: None, view_stale: false, refresh_requested: false, help_scroll: 0, detail_of: None };
        a.rebuild_view();
        a
    }
    /// Apply a pending filter change. Typing only marks the view stale, so a
    /// pasted line costs one rebuild instead of one per character (each scans
    /// up to 50k rows).
    fn sync_view(&mut self) {
        if self.view_stale { self.rebuild_view(); }
    }
    fn rebuild_view(&mut self) {
        let keep = self.selected_row().map(row_key);
        self.rebuild_view_on(keep);
    }
    /// Recompute the visible rows and keep the cursor on row `keep`, at the same
    /// height on screen, if it is still among them.
    fn rebuild_view_on(&mut self, keep: Option<RowKey>) {
        self.view_stale = false;
        let offset = self.selected.saturating_sub(self.scroll);
        let needle = self.filter_text.to_lowercase();
        if !needle.is_empty() && self.loaded.hay.is_none() {
            // First real filter: build the lowercase haystack now, in one buffer.
            let mut buf = String::new();
            let hay = self.loaded.rows.iter().map(|r| { search_text_lower_into(r, &mut buf); buf.clone() }).collect();
            self.loaded.hay = Some(hay);
        }
        let mode = self.type_mode;
        let hay = self.loaded.hay.as_deref().unwrap_or(&[]);
        // Reuse the Vec's capacity: this runs on every keystroke.
        self.view.clear();
        self.view.extend(self.loaded.rows.iter().enumerate().filter(|(i, r)| type_matches(r, mode) && (needle.is_empty() || hay[*i].contains(&needle))).map(|(i, _)| i));
        match self.sort_mode {
            SortMode::Chrono => {}
            SortMode::Name => self.view.sort_by(|&a, &b| self.loaded.rows[a].name.cmp(&self.loaded.rows[b].name).then(self.loaded.rows[a].elapsed.cmp(&self.loaded.rows[b].elapsed))),
            SortMode::Value => self.view.sort_by(|&a, &b| {
                let va = self.loaded.rows[a].value.unwrap_or(f64::NEG_INFINITY);
                let vb = self.loaded.rows[b].value.unwrap_or(f64::NEG_INFINITY);
                vb.partial_cmp(&va).unwrap_or(std::cmp::Ordering::Equal).then(self.loaded.rows[a].elapsed.cmp(&self.loaded.rows[b].elapsed))
            }),
        }
        if let Some(pos) = keep.and_then(|k| self.view.iter().position(|&i| row_key(&self.loaded.rows[i]) == k)) {
            self.selected = pos;
            self.scroll = pos.saturating_sub(offset);
        }
        if self.selected >= self.view.len() { self.selected = self.view.len().saturating_sub(1); }
        self.clamp_scroll(usize::MAX);
    }
    /// Scroll just enough to show the selected row in `height` rows.
    fn clamp_scroll(&mut self, height: usize) {
        let h = if height == usize::MAX { 10 } else { height.max(1) };
        if self.selected < self.scroll { self.scroll = self.selected; }
        if self.selected >= self.scroll + h && h > 0 { self.scroll = self.selected + 1 - h; }
    }
    fn theme(&self) -> &Theme { &THEMES[self.theme_idx % THEMES.len()] }
    fn selected_row(&self) -> Option<&TimelineRow> {
        self.view.get(self.selected).map(|&i| &self.loaded.rows[i])
    }
    fn marker_label(&self, idx: usize) -> String {
        let Some(row) = self.loaded.rows.get(idx) else { return String::new() };
        let sev = self.loaded.sev.get(idx).copied().unwrap_or(0.05);
        if row.is_metric {
            format!("{}={} sev={:.0}% ({}) @+{:.1}s", row.name, row.value.map(|v| v.to_string()).unwrap_or_else(|| "MISSING".into()), sev * 100.0, tier_label(sev), row.elapsed as f64 / 1e9)
        } else {
            format!("EVENT {} {} sev={:.0}% ({}) @+{:.1}s", row.name, row.payload, sev * 100.0, tier_label(sev), row.elapsed as f64 / 1e9)
        }
    }
    fn reload(&mut self, conn: &Connection, session_want: Option<i64>, filter: &TimelineFilter) {
        // Set first: a persistent error must back off too, not retry every poll.
        self.last_refresh = Instant::now();
        match load(conn, session_want, filter) {
            Ok(l) => {
                let keep = self.selected_row().map(row_key); // before the rows it points into are replaced
                self.loaded = l;
                self.rebuild_view_on(keep);
                if self.follow && !self.view.is_empty() { self.selected = self.view.len() - 1; }
                self.status = format!("refreshed {}", fmt_time(now_ns()));
                self.last_refresh = Instant::now();
            }
            Err(e) => { self.status = format!("refresh failed: {e}"); }
        }
    }
    fn cycle_sort(&mut self) {
        self.sort_mode = match self.sort_mode { SortMode::Chrono => SortMode::Name, SortMode::Name => SortMode::Value, SortMode::Value => SortMode::Chrono };
        self.status = format!("sort: {:?}", self.sort_mode);
        self.rebuild_view();
    }
    fn toggle_bookmark(&mut self) {
        if let Some(key) = self.selected_row().map(row_key) {
            if self.bookmarks.remove(&key) { self.status = "bookmark removed".into(); }
            else { self.bookmarks.insert(key); self.status = "bookmark ◆ set".into(); }
        }
    }
    fn jump_bookmark(&mut self, forward: bool) {
        if self.bookmarks.is_empty() { self.status = "no bookmarks".into(); return; }
        let cur = self.view.get(self.selected).copied().unwrap_or(0);
        // Bookmarked rows among the loaded ones, in time order; wraps around.
        let marked: Vec<usize> = self.loaded.rows.iter().enumerate().filter(|(_, r)| self.bookmarks.contains(&row_key(r))).map(|(i, _)| i).collect();
        let target = if forward {
            marked.iter().find(|&&b| b > cur).or(marked.first()).copied()
        } else {
            marked.iter().rev().find(|&&b| b < cur).or(marked.last()).copied()
        };
        if let Some(ri) = target {
            if let Some(pos) = self.view.iter().position(|&i| i == ri) { self.selected = pos; }
            else { self.status = "bookmark not in current filter".into(); }
        }
    }
    /// Go to the highest or lowest value in view, across all metrics shown.
    fn jump_extreme(&mut self, peak: bool) {
        let best = self.view.iter().enumerate().filter_map(|(pos, &ri)| self.loaded.rows[ri].value.map(|v| (pos, v)))
            .max_by(|a, b| if peak { a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal) } else { b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal) });
        if let Some((pos, v)) = best { self.selected = pos; self.status = format!("{} value {v}", if peak { "peak" } else { "trough" }); }
        else { self.status = "no numeric rows in view".into(); }
    }
    /// Run a PALETTE_COMMANDS id; true means quit.
    fn run_palette(&mut self, id: &str) -> bool {
        match id {
            "quit" => return true,
            "top" => { self.selected = 0; self.scroll = 0; }
            "bottom" => { self.selected = self.view.len().saturating_sub(1); }
            "refresh" => self.refresh_requested = true,
            "auto" => { self.auto_refresh = !self.auto_refresh; self.status = format!("auto-refresh {}", if self.auto_refresh { "on (2s)" } else { "off" }); }
            "follow" => { self.follow = !self.follow; self.status = format!("follow {}", if self.follow { "on" } else { "off" }); if self.follow && !self.view.is_empty() { self.selected = self.view.len() - 1; } }
            "sort" => self.cycle_sort(),
            "type-all" => { self.type_mode = TypeMode::All; self.rebuild_view(); }
            "type-metrics" => { self.type_mode = TypeMode::Metrics; self.rebuild_view(); }
            "type-events" => { self.type_mode = TypeMode::Events; self.rebuild_view(); }
            "filter" => { self.mode = Mode::FilterInput; self.filter_draft = self.filter_text.clone(); self.filter_before = self.filter_text.clone(); }
            "clear-filter" => { self.filter_text.clear(); self.filter_draft.clear(); self.rebuild_view(); }
            "theme" => { self.theme_idx = (self.theme_idx + 1) % THEMES.len(); self.status = format!("theme: {}", self.theme().name); }
            "detail" => { self.detail_full = !self.detail_full; }
            "help" => { self.mode = Mode::Help; }
            "split-inc" => { self.split_pct = (self.split_pct + 5).min(75); }
            "split-dec" => { self.split_pct = self.split_pct.saturating_sub(5).max(40); }
            "bookmark" => self.toggle_bookmark(),
            "bookmark-next" => self.jump_bookmark(true),
            "bookmark-prev" => self.jump_bookmark(false),
            "jump-peak" => self.jump_extreme(true),
            "jump-trough" => self.jump_extreme(false),
            "globe" => { self.globe_open = !self.globe_open; }
            _ => {}
        }
        false
    }
    /// SGR mouse report. `code` bits: 0-1 button (3 = none), 5 motion, 6 wheel.
    fn handle_mouse(&mut self, code: u32, x: u16, y: u16, release: bool) {
        if release { self.mouse_down = false; return; }
        let (x, y) = (x.saturating_sub(1) as usize, y.saturating_sub(1) as usize); // SGR coords are 1-based
        if code & 64 != 0 && code & 2 != 0 { return; } // horizontal wheel
        if self.mode == Mode::Help {
            if code & 64 != 0 { self.help_scroll = if code & 1 == 1 { self.help_scroll + 3 } else { self.help_scroll.saturating_sub(3) }; }
            return;
        }
        let in_rect = |r: &(usize, usize, usize, usize)| Layout::contains(r, x, y);
        if self.mode == Mode::Palette && code & 64 != 0 {
            let n = palette_filtered(&self.palette_query, PALETTE_COMMANDS).len();
            if n > 0 {
                self.palette_index = if code & 1 == 1 { (self.palette_index + 1).min(n - 1) } else { self.palette_index.saturating_sub(1) };
            }
            return;
        }
        if self.globe_open {
            if code & 64 != 0 {
                self.globe_zoom = if code & 1 == 1 { (self.globe_zoom / 1.15).clamp(0.5, 2.2) } else { (self.globe_zoom * 1.15).clamp(0.5, 2.2) };
                return;
            }
            if code & 32 != 0 && code & 3 == 0 && self.mouse_down {
                if let Some((lx, ly)) = self.last_mouse {
                    self.globe_yaw += (x as i32 - lx as i32) as f64 * 0.02;
                    // Minus: dragging down must agree with the Down key (pitch decreases).
                    self.globe_pitch = (self.globe_pitch - (y as i32 - ly as i32) as f64 * 0.02).clamp(-1.2, 1.2);
                }
            } else if code & 32 != 0 && code & 3 == 3 {
                // Hover (motion without a button is reported as button 3): inspect nearest marker in place.
                if let Some((mx, my, idx)) = self.globe_markers.iter().min_by_key(|(mx, my, _)| (*mx as i32 - x as i32).abs() + (*my as i32 - y as i32).abs()).copied() {
                    if (mx as i32 - x as i32).abs() + (my as i32 - y as i32).abs() <= 3 {
                        let label = self.marker_label(idx);
                        if self.status != label { self.status = label; }
                    }
                }
            } else if code & 3 == 0 && code & 32 == 0 {
                self.mouse_down = true;
                // Click: inspect nearest marker within 4 cells.
                let best = self.globe_markers.iter().min_by_key(|(mx, my, _)| (*mx as i32 - x as i32).abs() + (*my as i32 - y as i32).abs()).copied();
                if let Some((mx, my, idx)) = best {
                    if (mx as i32 - x as i32).abs() + (my as i32 - y as i32).abs() <= 4 { self.status = self.marker_label(idx); }
                }
            }
            self.last_mouse = Some((x as u16, y as u16));
            return;
        }
        //Scrollbar drag / row drag: motion with left button held (code bit5 + button 0).
        if code & 32 != 0 && code & 3 == 0 && self.mouse_down && in_rect(&self.layout.timeline) {
            self.focus = Focus::Timeline;
            let (_, ty, tw, _) = self.layout.timeline;
            let data_top = ty + 1;
            let visible = self.layout.timeline_visible.max(1);
            if x == tw.saturating_sub(2) + self.layout.timeline.0 && self.view.len() > visible && y >= data_top {
                let frac = (y - data_top) as f64 / (visible.saturating_sub(1).max(1) as f64);
                self.selected = ((frac * (self.view.len() - 1) as f64) as usize).min(self.view.len().saturating_sub(1));
            } else if y >= data_top {
                let idx = self.scroll + (y - data_top);
                if idx < self.view.len() { self.selected = idx; }
            }
            return;
        }
        if code & 64 != 0 {
            // Wheel: bit0 = 0 up, 1 down. Over detail pane scrolls detail, else moves selection.
            let down = code & 1 == 1;
            if self.detail_full || in_rect(&self.layout.detail) {
                self.detail_scroll = if down { self.detail_scroll.saturating_add(3) } else { self.detail_scroll.saturating_sub(3) };
            } else if down {
                self.selected = (self.selected + 3).min(self.view.len().saturating_sub(1));
            } else {
                self.selected = self.selected.saturating_sub(3);
            }
            return;
        }
        if code & 3 != 0 { return; } // left button only
        self.mouse_down = true;
        // Double-click on the timeline opens fullscreen detail.
        let now = Instant::now();
        let is_double = matches!(self.last_click, Some((t0, px, py)) if px as usize == x && py as usize == y && now.duration_since(t0) < Duration::from_millis(400));
        self.last_click = Some((now, x as u16, y as u16));
        if is_double && in_rect(&self.layout.timeline) && self.selected_row().is_some() {
            self.detail_full = true;
            return;
        }
        if in_rect(&self.layout.detail) {
            self.focus = Focus::Detail;
            return;
        }
        if in_rect(&self.layout.timeline) {
            self.focus = Focus::Timeline;
            let (_, ty, tw, _) = self.layout.timeline;
            let data_top = ty + 1; // below the box top border
            let visible = self.layout.timeline_visible.max(1);
            // Scrollbar: last inner column. Click jumps proportionally.
            if x == tw.saturating_sub(2) + self.layout.timeline.0 && self.view.len() > visible && y >= data_top {
                let frac = (y - data_top) as f64 / (visible.saturating_sub(1).max(1) as f64);
                self.selected = ((frac * (self.view.len() - 1) as f64) as usize).min(self.view.len().saturating_sub(1));
                return;
            }
            if y >= data_top {
                let idx = self.scroll + (y - data_top);
                if idx < self.view.len() { self.selected = idx; }
            }
        }
    }
    /// Returns true to quit.
    fn handle_key(&mut self, k: Key) -> bool {
        if self.mode != Mode::FilterInput { self.sync_view(); } // the keys below index into the view
        if let Key::Mouse { code, x, y, release } = k {
            if self.mode != Mode::FilterInput { self.handle_mouse(code, x, y, release); }
            return false;
        }
        match self.mode {
            Mode::FilterInput => match k {
                Key::Enter => { self.mode = Mode::Normal; }
                Key::Esc => { self.filter_text = self.filter_before.clone(); self.mode = Mode::Normal; self.view_stale = true; }
                Key::Backspace => { self.filter_draft.pop(); self.filter_text = self.filter_draft.clone(); self.view_stale = true; }
                Key::CtrlC => return true,
                Key::Char(c) if self.filter_draft.chars().count() < MAX_FILTER_CHARS => {
                    self.filter_draft.push(c);
                    self.filter_text = self.filter_draft.clone();
                    self.view_stale = true;
                }
                _ => {}
            },
            Mode::Palette => match k {
                Key::CtrlC => return true,
                Key::Esc | Key::CtrlP => { self.mode = Mode::Normal; }
                Key::Enter => {
                    let chosen = palette_filtered(&self.palette_query, PALETTE_COMMANDS).get(self.palette_index).map(|(id, _, _)| *id);
                    self.mode = Mode::Normal;
                    if let Some(id) = chosen { if self.run_palette(id) { return true; } }
                }
                Key::Backspace => { self.palette_query.pop(); self.palette_index = 0; }
                Key::Char(c) => { self.palette_query.push(c); self.palette_index = 0; }
                Key::Down => { let n = palette_filtered(&self.palette_query, PALETTE_COMMANDS).len(); if n > 0 { self.palette_index = (self.palette_index + 1).min(n - 1); } }
                Key::Up => { self.palette_index = self.palette_index.saturating_sub(1); }
                Key::PageDown => { let n = palette_filtered(&self.palette_query, PALETTE_COMMANDS).len(); if n > 0 { self.palette_index = (self.palette_index + 10).min(n - 1); } }
                Key::PageUp => { self.palette_index = self.palette_index.saturating_sub(10); }
                _ => {}
            },
            Mode::Help => match k {
                Key::Esc | Key::Char('?') => { self.mode = Mode::Normal; }
                Key::Char('q') => return true,
                Key::CtrlC => return true,
                Key::Down | Key::Char('j') | Key::Char('s') => { self.help_scroll += 1; }
                Key::Up | Key::Char('k') | Key::Char('w') => { self.help_scroll = self.help_scroll.saturating_sub(1); }
                Key::PageDown => { self.help_scroll += 10; }
                Key::PageUp => { self.help_scroll = self.help_scroll.saturating_sub(10); }
                _ => {}
            },
            Mode::Normal => {
                if self.globe_open {
                    match k {
                        Key::Esc | Key::Enter | Key::Char('q') | Key::Char('z') => { self.globe_open = false; }
                        Key::CtrlC => return true,
                        Key::Char(' ') => { self.globe_auto = !self.globe_auto; self.status = format!("globe rotation {}", if self.globe_auto { "on" } else { "paused" }); }
                        Key::Char('+') | Key::Char('=') => { self.globe_zoom = (self.globe_zoom * 1.15).clamp(0.5, 2.2); }
                        Key::Char('-') => { self.globe_zoom = (self.globe_zoom / 1.15).clamp(0.5, 2.2); }
                        Key::Down | Key::Char('j') | Key::Char('s') => { self.globe_pitch = (self.globe_pitch - 0.08).clamp(-1.2, 1.2); }
                        Key::Up | Key::Char('k') | Key::Char('w') => { self.globe_pitch = (self.globe_pitch + 0.08).clamp(-1.2, 1.2); }
                        Key::Char('d') | Key::Char('l') => { self.globe_yaw += 0.15; }
                        Key::Char('a') | Key::Char('h') => { self.globe_yaw -= 0.15; }
                        Key::PageDown => { self.globe_yaw += 0.5; }
                        Key::PageUp => { self.globe_yaw -= 0.5; }
                        _ => {}
                    }
                    return false;
                }
                if self.detail_full {
                    match k {
                        Key::Esc | Key::Enter | Key::Char('q') => { self.detail_full = false; }
                        Key::CtrlC => return true,
                        Key::Down | Key::Char('j') | Key::Char('s') => { self.detail_scroll = self.detail_scroll.saturating_add(1); }
                        Key::Up | Key::Char('k') | Key::Char('w') => { self.detail_scroll = self.detail_scroll.saturating_sub(1); }
                        Key::PageDown => { self.detail_scroll = self.detail_scroll.saturating_add(10); }
                        Key::PageUp => { self.detail_scroll = self.detail_scroll.saturating_sub(10); }
                        _ => {}
                    }
                    return false;
                }
                match k {
                    Key::CtrlC | Key::Char('q') => return true,
                    Key::Esc => return true,
                    Key::Char('?') => self.mode = Mode::Help,
                    Key::Enter => { if self.selected_row().is_some() { self.detail_full = true; self.detail_scroll = 0; } }
                    Key::Char('/') => { self.mode = Mode::FilterInput; self.filter_draft = self.filter_text.clone(); self.filter_before = self.filter_text.clone(); }
                    Key::Tab => { self.focus = match self.focus { Focus::Timeline => Focus::Detail, Focus::Detail => Focus::Timeline }; }
                    Key::Char('l') | Key::Char('d') => { self.focus = Focus::Detail; }
                    Key::Char('h') | Key::Char('a') => { self.focus = Focus::Timeline; }
                    Key::Char('m') => { self.type_mode = if self.type_mode == TypeMode::Metrics { TypeMode::All } else { TypeMode::Metrics }; self.selected = 0; self.scroll = 0; self.rebuild_view(); }
                    Key::Char('e') => { self.type_mode = if self.type_mode == TypeMode::Events { TypeMode::All } else { TypeMode::Events }; self.selected = 0; self.scroll = 0; self.rebuild_view(); }
                    Key::CtrlP => { self.mode = Mode::Palette; self.palette_query.clear(); self.palette_index = 0; }
                    Key::Char('t') => { self.theme_idx = (self.theme_idx + 1) % THEMES.len(); self.status = format!("theme: {}", self.theme().name); }
                    Key::Char('z') => { self.globe_open = true; self.globe_markers.clear(); }
                    Key::Char('[') => { self.split_pct = self.split_pct.saturating_sub(5).max(40); }
                    Key::Char(']') => { self.split_pct = (self.split_pct + 5).min(75); }
                    Key::Char('o') => self.cycle_sort(),
                    Key::Char('f') => { self.follow = !self.follow; self.status = format!("follow {}", if self.follow { "on" } else { "off" }); if self.follow && !self.view.is_empty() { self.selected = self.view.len() - 1; } }
                    Key::Char('A') => { self.auto_refresh = !self.auto_refresh; self.status = format!("auto-refresh {}", if self.auto_refresh { "on (2s)" } else { "off" }); }
                    Key::Char('r') => self.refresh_requested = true,
                    Key::Char('b') => self.toggle_bookmark(),
                    Key::Char('n') => self.jump_bookmark(true),
                    Key::Char('N') => self.jump_bookmark(false),
                    Key::Char('v') => self.jump_extreme(true),
                    Key::Char('V') => self.jump_extreme(false),
                    Key::Down | Key::Char('j') | Key::Char('s') => {
                        if self.focus == Focus::Detail { self.detail_scroll = self.detail_scroll.saturating_add(1); }
                        else if self.selected + 1 < self.view.len() { self.selected += 1; }
                    }
                    Key::Up | Key::Char('k') | Key::Char('w') => {
                        if self.focus == Focus::Detail { self.detail_scroll = self.detail_scroll.saturating_sub(1); }
                        else { self.selected = self.selected.saturating_sub(1); }
                    }
                    Key::PageDown => { self.selected = (self.selected + 20).min(self.view.len().saturating_sub(1)); }
                    Key::PageUp => { self.selected = self.selected.saturating_sub(20); }
                    Key::Home | Key::Char('g') => { self.selected = 0; self.detail_scroll = 0; }
                    Key::End | Key::Char('G') => { self.selected = self.view.len().saturating_sub(1); }
                    _ => {}
                }
            },
        }
        false
    }
}

// ---------- rendering ----------
/// Case-insensitive match returning byte range in `hay`. Lowercasing can change
/// byte length, so map every lowercase byte back to its source char offset
/// (indexing the lowercased string directly could land mid-char and panic).
fn highlight_range(hay: &str, needle_lower: &str, lower: &mut String, starts: &mut Vec<usize>) -> Option<(usize, usize)> {
    if needle_lower.is_empty() { return None; }
    // Common case: pure ASCII. Search in place (case-insensitive), no
    // lowercase copy and no offset map at all.
    if hay.is_ascii() && needle_lower.is_ascii() {
        let h = hay.as_bytes();
        let n = needle_lower.as_bytes();
        if n.len() > h.len() { return None; }
        let idx = (0..=h.len() - n.len()).find(|&i| h[i..i + n.len()].eq_ignore_ascii_case(n))?;
        return Some((idx, idx + n.len()));
    }
    lower.clear();
    starts.clear(); // one hay byte offset per lowercase byte
    for (i, c) in hay.char_indices() {
        for lc in c.to_lowercase() {
            for _ in 0..lc.len_utf8() { starts.push(i); }
            lower.push(lc);
        }
    }
    let idx = lower.find(needle_lower)?;
    let end_lower = idx + needle_lower.len();
    let end = starts.get(end_lower).copied().unwrap_or(hay.len());
    Some((starts[idx], end))
}
/// Display width of one char: 0 for controls/combining, 2 for common wide
/// ranges, else 1. Not a full wcwidth table (shortcut: extend ranges if a
/// misaligned box is ever reported for an exotic script).
fn char_width(c: char) -> usize {
    let u = c as u32;
    if c.is_control() { return 0; }
    if (0x0300..=0x036F).contains(&u) || (0x200B..=0x200F).contains(&u) || (0xFE00..=0xFE0F).contains(&u) { return 0; }
    if (0x1100..=0x115F).contains(&u) || (0x2E80..=0xA4CF).contains(&u) || (0xAC00..=0xD7A3).contains(&u)
        || (0xF900..=0xFAFF).contains(&u) || (0xFE30..=0xFE4F).contains(&u) || (0xFF00..=0xFF60).contains(&u)
        || (0xFFE0..=0xFFE6).contains(&u) || (0x1F300..=0x1F64F).contains(&u) || (0x1F900..=0x1F9FF).contains(&u)
        || (0x20000..=0x3FFFD).contains(&u) { return 2; }
    1
}
/// Cut or pad to exactly `w` columns.
fn trunc(s: &str, w: usize) -> String {
    // Single pass by display width (the old loop recounted per pad char,
    // O(w^2), and this runs for every line of every frame). Control chars are
    // dropped: /proc comm and journal text must not inject ANSI/OSC escapes.
    let mut out = String::with_capacity(w);
    let mut used = 0;
    for c in s.chars() {
        if c.is_control() { continue; }
        let cw = char_width(c);
        if used + cw > w { break; }
        out.push(c);
        used += cw;
    }
    out.extend(std::iter::repeat_n(' ', w - used));
    out
}
const HELP_LINES: &[&str] = &[
    "Navigation",
    "  j / k, s / w, ↑ / ↓    move selection (detail pane when focused)",
    "  PgUp / PgDn            jump 20 rows        g / G   first / last",
    "  mouse                  wheel scrolls · click selects row / focuses pane",
    "                         click scrollbar jumps · double-click = detail",
    "Modes & filters",
    "  /                      live filter as you type (Enter keep, Esc revert)",
    "  m / e                  metrics only / events only (toggle)",
    "  o                      sort: chrono -> name -> value (cycle)",
    "  f                      follow newest rows on refresh",
    "  Tab / h / l / a / d    focus timeline <-> detail panes",
    "  Enter                  fullscreen detail (Esc/Enter/q closes)",
    "  Ctrl+P                 command palette    t   cycle color theme",
    "  z                      globe view (drag/wheel/arrows rotate, space pauses)",
    "  [ / ]                  resize timeline split",
    "  b / n / N              bookmark row / next / previous bookmark ◆",
    "  v / V                  jump to peak / trough value in view",
    "  r                      refresh now        A   auto-refresh 2s (toggle)",
    "  ?                      this help          q / Esc / Ctrl-C   quit",
    "",
    "At most 50000 rows are loaded, about 10 minutes: the newest ones, or from --since on.",
    "To see an earlier part, start with: echest tui --since SECONDS --until SECONDS",
];
/// Family SGR escapes, built once per frame instead of once per visible row.
struct FamilyColors {
    event: String,
    cpu: String,
    mem: String,
    disk: String,
    proc: String,
    net: String,
    other: String,
}
impl FamilyColors {
    fn new(theme: &Theme) -> Self {
        Self {
            event: rgb_fg(theme.accent2),
            cpu: rgb_fg(theme.cpu),
            mem: rgb_fg(theme.mem),
            disk: rgb_fg(theme.disk),
            proc: rgb_fg(theme.proc),
            net: rgb_fg(theme.net),
            other: "\x1b[90m".to_string(),
        }
    }
    fn get(&self, r: &TimelineRow) -> &str {
        if !r.is_metric { return &self.event; }
        if r.name.starts_with("cpu.") {
            &self.cpu
        } else if r.name.starts_with("mem.") {
            &self.mem
        } else if r.name.starts_with("disk.") {
            &self.disk
        } else if r.name.starts_with("process.") {
            &self.proc
        } else if r.name.starts_with("net.") {
            &self.net
        } else {
            &self.other
        }
    }
}
#[derive(Default)]
struct HighlightScratch {
    lower: String,
    starts: Vec<usize>,
}
fn family_icon(r: &TimelineRow) -> &'static str {
    if !r.is_metric {
        return "★";
    }
    if r.name.starts_with("cpu.") {
        "●"
    } else if r.name.starts_with("mem.") {
        "■"
    } else if r.name.starts_with("disk.") {
        "◆"
    } else if r.name.starts_with("process.") {
        "▲"
    } else if r.name.starts_with("net.") {
        "▼"
    } else {
        "○"
    }
}
fn colorize_row(plain: &str, row: &TimelineRow, needle_lower: &str, selected: bool, theme: &Theme, fams: &FamilyColors, scratch: &mut HighlightScratch) -> String {
    let base = if selected { format!("\x1b[1m{}{}", rgb_fg((27, 11, 46)), rgb_bg(theme.accent2)) } else { fams.get(row).to_string() };
    let mut out = String::with_capacity(base.len() + plain.len() + 16);
    out.push_str(&base);
    if !needle_lower.is_empty() {
        if let Some((idx, end)) = highlight_range(plain, needle_lower, &mut scratch.lower, &mut scratch.starts) {
            let (before, rest) = plain.split_at(idx);
            let (matched, after) = rest.split_at(end - idx);
            out.push_str(before);
            out.push_str("\x1b[1;33;7m");
            out.push_str(matched);
            out.push_str("\x1b[0m");
            out.push_str(&base);
            out.push_str(after);
            out.push_str("\x1b[0m");
            return out;
        }
    }
    out.push_str(plain);
    out.push_str("\x1b[0m");
    out
}
fn gauge(pct: f64, w: usize) -> String {
    let filled = ((pct / 100.0) * w as f64).round().clamp(0.0, w as f64) as usize;
    "█".repeat(filled) + &"░".repeat(w - filled)
}
/// Draw a titled border around `content`, whose lines must already be w-2 wide.
fn box_frame(title: &str, content: &[String], w: usize, h: usize, focused: bool, theme: &Theme) -> Vec<String> {
    if w == 0 || h == 0 { return Vec::new(); }
    let border = if focused { format!("\x1b[1m{}", rgb_fg(theme.accent)) } else { "\x1b[90m".to_string() };
    let (tl, tr, bl, br, vert, horiz) = if focused { ("┏", "┓", "┗", "┛", "┃", "━") } else { ("╭", "╮", "╰", "╯", "│", "─") };
    let inner = w.saturating_sub(2);
    let title: String = title.chars().take(w.saturating_sub(6)).collect(); // long titles must not wrap the border
    let mut top = format!("{tl}{horiz} {title} ");
    top.push_str(&horiz.repeat(w.saturating_sub(title.chars().count() + 5))); // single pass, not recount-per-pad
    top.push_str(tr);
    let mut lines = vec![format!("{border}{top}\x1b[0m")];
    if h >= 2 {
        let blank = " ".repeat(inner); // one cached pad line, not one per row
        for i in 0..h - 2 {
            let c = content.get(i).map(|s| s.as_str()).unwrap_or(blank.as_str());
            let mut line = String::with_capacity(c.len() + border.len() * 2 + vert.len() * 2 + 8);
            line.push_str(&border);
            line.push_str(vert);
            line.push_str("\x1b[0m");
            line.push_str(c);
            line.push_str(&border);
            line.push_str(vert);
            line.push_str("\x1b[0m");
            lines.push(line);
        }
        lines.push(format!("{border}{bl}{}{br}\x1b[0m", horiz.repeat(inner)));
    }
    lines
}
fn summary_content(app: &App, w: usize) -> Vec<String> {
    let s = &app.loaded.summary;
    let theme = app.theme();
    let mut out: Vec<String> = Vec::new();
    if let Some((p, el)) = s.cpu_peak { out.push(trunc(&format!("cpu peak {:.1}% busy at +{}s", p, el / 1_000_000_000), w)); }
    if !s.cpu_buckets.is_empty() {
        let chart_w = w.saturating_sub(5);
        for line in bar_chart(&s.cpu_buckets, chart_w, 4) {
            let plain = trunc(&format!("cpu {line}"), w);
            out.push(format!("{}{plain}\x1b[0m", rgb_fg(theme.cpu)));
        }
    }
    if let Some((m, el)) = s.mem_min {
        let plain = trunc(&format!("mem {} {:.1}% at +{}s", gauge(m, 10), m, el / 1_000_000_000), w);
        out.push(format!("{}{plain}\x1b[0m", rgb_fg(theme.mem)));
    }
    if let Some((dev, rate, el)) = &s.disk_peak {
        let plain = trunc(&format!("disk write {:.1} MB/s ({dev}) at +{}s", rate, el / 1_000_000_000), w);
        out.push(format!("{}{plain}\x1b[0m", rgb_fg(theme.disk)));
    }
    if !s.top_procs.is_empty() {
        out.push(trunc("top cpu:", w));
        let maxd = s.top_procs[0].1.max(1.0);
        for (comm, d) in s.top_procs.iter().take(3) {
            let plain = trunc(&format!(" {comm} {} +{d:.0}", gauge(d / maxd * 100.0, 10)), w);
            out.push(format!("{}{plain}\x1b[0m", rgb_fg(theme.proc)));
        }
    }
    out
}
/// Split into lines of at most `w` columns; an empty line stays one line.
fn wrap(s: &str, w: usize) -> Vec<String> {
    let mut lines = vec![String::new()];
    let mut used = 0;
    for c in s.chars().filter(|c| !c.is_control()) {
        let cw = char_width(c);
        if used + cw > w && used > 0 { lines.push(String::new()); used = 0; }
        if let Some(l) = lines.last_mut() { l.push(c); }
        used += cw;
    }
    lines
}
/// The part of `lines` visible in `h` rows. Clamps `scroll`, so scrolling past
/// the end doesn't have to be undone key by key.
fn scrolled(lines: Vec<String>, scroll: &mut usize, h: usize) -> Vec<String> {
    *scroll = (*scroll).min(lines.len().saturating_sub(h.max(1)));
    lines.into_iter().skip(*scroll).collect()
}
/// Details of the selected row, wrapped: journal lines are far wider than the pane.
fn detail_content(app: &mut App, w: usize, h: usize) -> Vec<String> {
    let Some((key, lines)) = app.selected_row().map(|r| (row_key(r), detail_lines(r))) else { return vec![trunc("(no selection)", w)] };
    if app.detail_of != Some(key) { app.detail_of = Some(key); app.detail_scroll = 0; }
    let wrapped = lines.iter().flat_map(|l| wrap(l, w)).map(|l| trunc(&l, w)).collect();
    scrolled(wrapped, &mut app.detail_scroll, h)
}
/// The visible timeline rows with cursor, bookmarks, highlight and scrollbar.
fn timeline_content(app: &mut App, w: usize, h: usize) -> Vec<String> {
    app.layout.timeline_visible = h;
    app.clamp_scroll(h);
    if h == 0 || w == 0 { return Vec::new(); }
    if app.loaded.rows.is_empty() { return vec![trunc("no rows in this session", w)]; }
    if app.view.is_empty() { return vec![trunc("no rows match filter", w)]; }
    let theme = *app.theme();
    let need_bar = app.view.len() > h;
    let text_w = if need_bar { w.saturating_sub(1) } else { w };
    let thumb_len = if need_bar { (h * h / app.view.len()).max(1) } else { 0 };
    let thumb_start = if need_bar { app.scroll * h / app.view.len() } else { 0 };
    let needle = app.filter_text.to_lowercase(); // same folding as rebuild_view
    let fams = FamilyColors::new(&theme);
    let mut scratch = HighlightScratch::default();
    let mut plain = String::new();
    let mut out = Vec::new();
    for (row_i, vi) in (app.scroll..(app.scroll + h).min(app.view.len())).enumerate() {
        let ri = app.view[vi];
        // Row text is formatted once per row and kept until the next reload.
        if app.loaded.row_text.get(ri).is_some_and(|t| t.is_none()) {
            let t = row_text(&app.loaded.rows[ri]);
            app.loaded.row_text[ri] = Some(t);
        }
        let r = &app.loaded.rows[ri];
        let rtext = app.loaded.row_text.get(ri).and_then(|t| t.as_deref()).unwrap_or("");
        let marker = if vi == app.selected { "▶" } else if app.bookmarks.contains(&row_key(r)) { "◆" } else { " " };
        plain.clear();
        {
            use std::fmt::Write as _;
            let _ = write!(plain, "{}+{:>7}.{:<03} {} {}", marker,
                r.elapsed / 1_000_000_000, (r.elapsed % 1_000_000_000) / 1_000_000, family_icon(r), rtext);
        }
        let mut line = trunc(&plain, text_w);
        if need_bar {
            let pos = app.scroll + row_i;
            line.push(if pos >= thumb_start && pos < thumb_start + thumb_len { '█' } else { '░' });
        }
        out.push(colorize_row(&line, r, &needle, vi == app.selected, &theme, &fams, &mut scratch));
    }
    out
}
/// Rotate a point on the unit sphere; z > 0 faces the viewer.
fn project(lat: f64, lon: f64, yaw: f64, pitch: f64) -> (f64, f64, f64) {
    let lam = lon + yaw;
    let x = lat.cos() * lam.sin();
    let y0 = lat.sin();
    let z0 = lat.cos() * lam.cos();
    let y = y0 * pitch.cos() - z0 * pitch.sin();
    let z = y0 * pitch.sin() + z0 * pitch.cos();
    (x, y, z)
}
fn marker_latlon(row: &TimelineRow, duration_s: f64, idx: usize) -> (f64, f64) {
    // Degrees: lon sweeps the session timeline; lat bands by metric family (+ deterministic scatter).
    let lon = if duration_s > 0.0 { ((row.elapsed as f64 / 1e9) / duration_s * 360.0) % 360.0 } else { (idx as f64 * 10.0) % 360.0 };
    let base = if !row.is_metric {
        55.0
    } else if row.name.starts_with("cpu.") {
        35.0
    } else if row.name.starts_with("mem.") {
        15.0
    } else if row.name.starts_with("disk.") {
        -10.0
    } else if row.name.starts_with("process.") {
        -30.0
    } else if row.name.starts_with("net.") {
        -50.0
    } else {
        0.0
    };
    let scatter = ((idx * 37) % 21) as f64 - 10.0;
    (base + scatter, lon)
}
fn continent_at(y0: f64, c: f64, lon: f64) -> f64 {
    // Procedural landmass field (sum of travelling sines); >0.12 reads as land.
    // Two octaves: the two short-wavelength octaves cost 2 sin() more per
    // sample and only add fine coastline noise, which supersampling blurs.
    // Lat terms are derived from y0 = sin(lat), c = cos(lat) instead of asin().
    let s2 = 2.0 * y0 * c;
    let s4 = 4.0 * y0 * c * (c * c - y0 * y0);
    let c4 = 8.0 * c * c * c * c - 8.0 * c * c + 1.0;
    let (s13, c13) = (1.3 * lon).sin_cos();
    (3.0 * lon + 1.7 * s2).sin() * 0.6 + (s4 * c13 - c4 * s13) * 0.35
}
#[cfg(test)]
fn continent(lat: f64, lon: f64) -> f64 { continent_at(lat.sin(), lat.cos(), lon) }
/// Lookup tables for `severity_at`, built in one pass over the rows.
#[derive(Default)]
struct SeverityMaps {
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
fn severity_maps_with_cpu(rows: &[TimelineRow], cpu: &CpuSeries) -> SeverityMaps {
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
fn severity_maps(rows: &[TimelineRow]) -> SeverityMaps { severity_maps_with_cpu(rows, &cpu_series(rows)) }
/// How alarming a row is, 0..1. Rough hand-picked scales; only the globe uses it.
fn severity_at(maps: &SeverityMaps, row: &TimelineRow) -> f64 {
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
fn marker_radius(sev: f64) -> i32 {
    if sev >= 0.85 { 3 } else if sev >= 0.65 { 2 } else if sev >= 0.45 { 1 } else { 0 }
}
fn globe_radius(canvas_w: usize, sub_h: usize, zoom: f64) -> f64 {
    // 0.8 fit factor leaves headroom for the atmosphere rim (1.12x disc
    // radius) so the planet never clips at the canvas edge at zoom=1.
    ((canvas_w.min(sub_h)) as f64 / 2.0 * zoom * 0.8).max(1.0)
}
fn tier_label(sev: f64) -> &'static str {
    if sev >= 0.85 { "CRITICAL" } else if sev >= 0.65 { "HIGH" } else if sev >= 0.45 { "MEDIUM" } else if sev >= 0.2 { "low" } else { "normal" }
}
/// The globe: one marker per ~1/240 of the rows, longitude is time, latitude
/// the metric family, size the severity. Refills `globe_markers` for the mouse.
fn render_globe(app: &mut App, w: usize, h: usize) -> Vec<String> {
    let theme = *app.theme();
    let pitch = app.globe_pitch + (app.frame_count as f64 * 0.006).sin() * 0.25;
    let legend_h = 6usize;
    let canvas_h = h.saturating_sub(legend_h).max(1);
    let canvas_w = w;
    // Half-block subpixels: 2 sub-rows per terminal row (cells are ~2:1 tall:wide).
    let sub_h = canvas_h * 2;
    let radius = globe_radius(canvas_w, sub_h, app.globe_zoom);
    let cx = (canvas_w as f64) / 2.0;
    let cy = (sub_h as f64) / 2.0;
    // Loop-invariant: was recomputed for every supersample of every subcell.
    let (pc, ps) = (pitch.cos(), pitch.sin());
    // Subcell grid of RGB colors; None = empty space. Flat and reused across
    // frames: clear+resize keeps its capacity instead of allocating rows.
    let mut grid = std::mem::take(&mut app.globe_grid);
    grid.clear();
    grid.resize(canvas_w * sub_h, None);
    let light = (-0.45f64, 0.65f64, 0.62f64);
    let llen = (light.0 * light.0 + light.1 * light.1 + light.2 * light.2).sqrt();
    let light = (light.0 / llen, light.1 / llen, light.2 / llen);
    let dark = (5u8, 5u8, 15u8);
    // 2x2 supersampling per subcell: edge/coastline coverage blends, so the
    // silhouette and shores move smoothly instead of popping cell by cell.
    // Well inside the disc one centre sample is enough (weighted as 4).
    let surface_color = |y0: f64, lo: f64, nx: f64, ny: f64, z: f64| -> (u8, u8, u8) {
        let lambert = (nx * light.0 + ny * light.1 + z * light.2).clamp(-1.0, 1.0);
        let shade = (0.18 + 0.82 * ((lambert + 0.4) / 1.4).clamp(0.0, 1.0)).clamp(0.0, 1.0);
        let c = (1.0 - y0 * y0).max(0.0).sqrt();
        let land_mix = ((continent_at(y0, c, lo) - 0.02) / 0.2).clamp(0.0, 1.0);
        let land_mix = land_mix * land_mix * (3.0 - 2.0 * land_mix); // smoothstep
        let base = lerp(theme.accent2, theme.accent, land_mix);
        lerp(dark, base, 0.25 + 0.75 * shade)
    };
    for sy2 in 0..sub_h {
        for sx in 0..canvas_w {
            let cnx = (sx as f64 - cx) / radius;
            let cny = (cy - sy2 as f64) / radius;
            let cr2 = cnx * cnx + cny * cny;
            // All corners are inside when the centre is comfortably inside.
            let samples: &[(f64, f64, u32)] = if cr2 < 0.9 {
                &[(0.0, 0.0, 4)]
            } else {
                &[(-0.25, -0.25, 1), (-0.25, 0.25, 1), (0.25, -0.25, 1), (0.25, 0.25, 1)]
            };
            let mut acc: Option<(i32, i32, i32, u32)> = None; // r,g,b,weight inside disc
            for &(dx, dy, weight) in samples {
                let nx = (sx as f64 + dx - cx) / radius;
                let ny = (cy - (sy2 as f64 + dy)) / radius;
                let r2 = nx * nx + ny * ny;
                if r2 > 1.0 { continue; }
                let z = (1.0 - r2).sqrt();
                let y0 = ny * pc + z * ps;
                let z0 = -ny * ps + z * pc;
                let lon = (nx.atan2(z0) - app.globe_yaw).rem_euclid(std::f64::consts::TAU);
                let c = surface_color(y0, lon, nx, ny, z);
                let a = acc.get_or_insert((0, 0, 0, 0));
                a.0 += c.0 as i32 * weight as i32;
                a.1 += c.1 as i32 * weight as i32;
                a.2 += c.2 as i32 * weight as i32;
                a.3 += weight;
            }
            let cell = &mut grid[sy2 * canvas_w + sx];
            if let Some((r, g, b, n)) = acc {
                let q = |v: i32| (((v / n as i32) + 4) / 8 * 8).min(255) as u8;
                let avg = (q(r), q(g), q(b));
                // Partial coverage (silhouette edge): blend toward background.
                let cov = n as f64 / 4.0;
                *cell = Some(if cov >= 0.99 { avg } else { lerp(dark, avg, 0.3 + 0.7 * cov) });
            } else {
                // Outside disc: atmosphere rim (by centre sample) + sparse stars.
                let r2 = cr2;
                if r2 <= 1.12 {
                    let f = ((r2 - 1.0) / 0.12).clamp(0.0, 1.0);
                    *cell = Some(lerp(theme.accent, dark, 0.35 + f * 0.55));
                } else if (sx * 73 + sy2 * 149) % 97 == 0 {
                    *cell = Some((120, 120, 160));
                }
            }
        }
    }
    // Severity-scaled markers: disc radius by severity tier.
    app.globe_markers.clear();
    let dur = app.loaded.summary.duration_s;
    let stride = (app.loaded.rows.len() / 240).max(1);
    for idx in (0..app.loaded.rows.len()).step_by(stride) {
        let row = &app.loaded.rows[idx];
        let sev = app.loaded.sev.get(idx).copied().unwrap_or(0.05);
        let (latd, lond) = marker_latlon(row, dur, idx);
        let (x, y, z) = project(latd.to_radians(), lond.to_radians(), app.globe_yaw, pitch);
        if z <= 0.1 { continue; }
        let mcx = (cx + x * radius).round() as i32;
        let mcy = (cy - y * radius).round() as i32;
        if mcx < -4 || mcy < -4 || mcx >= canvas_w as i32 + 4 || mcy >= sub_h as i32 + 4 { continue; }
        let fam = if row.is_metric {
            if row.name.starts_with("cpu.") { theme.cpu } else if row.name.starts_with("mem.") { theme.mem } else if row.name.starts_with("disk.") { theme.disk } else if row.name.starts_with("process.") { theme.proc } else if row.name.starts_with("net.") { theme.net } else { theme.accent2 }
        } else { theme.accent2 };
        let mcolor = if sev >= 0.85 { theme.accent2 } else { lerp(fam, (255, 255, 255), sev * 0.35) };
        let mcolor = if sev < 0.2 { lerp(mcolor, dark, 0.45) } else { mcolor };
        let rad = marker_radius(sev);
        for dy in -rad..=rad {
            for dx in -rad..=rad {
                let d2 = dx * dx + dy * dy;
                if d2 > (rad + 1) * (rad + 1) { continue; }
                let (px, py) = (mcx + dx, mcy + dy);
                if px >= 0 && py >= 0 && (px as usize) < canvas_w && (py as usize) < sub_h {
                    let cell = &mut grid[py as usize * canvas_w + px as usize];
                    if d2 <= rad * rad + if rad == 1 { 1 } else { 0 } {
                        *cell = Some(mcolor);
                    } else if let Some(old) = *cell {
                        *cell = Some(lerp(old, mcolor, 0.5)); // feathered halo ring
                    }
                }
            }
        }
        if mcx >= 0 && mcy >= 0 && (mcx as usize) < canvas_w && (mcy as usize) < sub_h {
            app.globe_markers.push((mcx as usize + 1, (mcy as usize) / 2 + 2, idx));
        }
    }
    // Encode subcell pairs into half-blocks: ▀ (fg=top,bg=bottom), ▄, █, or space.
    let mut lines: Vec<String> = Vec::new();
    for row_i in 0..canvas_h {
        let top = &grid[row_i * 2 * canvas_w..(row_i * 2 + 1) * canvas_w];
        let bot = &grid[(row_i * 2 + 1) * canvas_w..(row_i * 2 + 2) * canvas_w];
        let mut line = String::new();
        for x in 0..canvas_w {
            match (top[x], bot[x]) {
                (None, None) => line.push(' '),
                (Some(c), None) => { push_fg(&mut line, c); line.push('▀'); line.push_str("\x1b[0m"); }
                (None, Some(c)) => { push_fg(&mut line, c); line.push('▄'); line.push_str("\x1b[0m"); }
                (Some(ct), Some(cb)) => {
                    push_fg(&mut line, ct);
                    if ct == cb {
                        line.push('█');
                    } else {
                        push_bg(&mut line, cb);
                        line.push('▀');
                    }
                    line.push_str("\x1b[0m");
                }
            }
        }
        lines.push(line);
    }
    app.globe_grid = grid;
    let yaw_deg = ((app.globe_yaw.to_degrees() % 360.0) + 360.0) % 360.0;
    lines.push(trunc(&format!("yaw {yaw_deg:.0}° · pitch {:.0}° · zoom {:.1}x · {} · {} markers · size ∝ severity", pitch.to_degrees(), app.globe_zoom, if app.globe_auto { "rotating (space pauses)" } else { "paused" }, app.globe_markers.len()), w));
    lines.push(trunc(&format!("selected: {}", if app.status.is_empty() { "(click a marker)".to_string() } else { app.status.clone() }), w));
    lines.push(trunc("severity size: ███ ≥85% · ██ ≥65% · ▓ ≥45% · ▒ low · · normal log", w));
    lines.push(trunc("drag or hjkl/arrows rotate · wheel zoom · hover/click marker · Esc back", w));
    while lines.len() < h { lines.push(" ".repeat(w)); }
    lines
}
/// Render the whole screen: exactly `height` lines. Also records in
/// `app.layout` where things are, for the mouse.
fn build_lines(app: &mut App, width: usize, height: usize) -> Vec<String> {
    app.sync_view();
    app.frame_count += 1;
    let theme = *app.theme();
    let live = app.loaded.session_open;
    // Pulse animation frames.
    const PULSE: [&str; 8] = ["○", "◔", "◑", "◕", "●", "◕", "◑", "◔"];
    let dot = if live { PULSE[((app.frame_count / 2) % 8) as usize] } else { "○" };
    let header_plain = trunc(&format!("▟█▛ ECHEST session={} {dot} {} · rows={}/{} · {}s{}",
        app.loaded.session, if live { "live" } else { "ended" }, app.view.len(), app.loaded.rows.len(),
        app.loaded.summary.duration_s as i64, if app.loaded.truncated { format!(" · only +{}s..+{}s loaded, see ?", app.loaded.rows.first().map_or(0, |r| r.elapsed / 1_000_000_000), app.loaded.rows.last().map_or(0, |r| r.elapsed / 1_000_000_000)) } else { String::new() }), width);
    let mut lines: Vec<String> = vec![gradient_text(&header_plain, width, (app.frame_count / 2) as usize, &theme)];
    let body_h = height.saturating_sub(3).max(1);
    if app.mode == Mode::Palette {
        let inner = width.saturating_sub(2);
        let mut content: Vec<String> = vec![trunc(&format!("> {}█", app.palette_query), inner), trunc("", inner)];
        let items = palette_filtered(&app.palette_query, PALETTE_COMMANDS);
        // Keep the chosen entry visible on short terminals.
        let room = body_h.saturating_sub(4).max(1);
        let skip = (app.palette_index + 1).saturating_sub(room);
        for (i, (_, title, _)) in items.iter().enumerate().skip(skip) {
            let line = trunc(&format!("{} {title}", if i == app.palette_index { "▶" } else { " " }), inner);
            content.push(if i == app.palette_index { format!("\x1b[1m{}{}{line}\x1b[0m", rgb_fg((27, 11, 46)), rgb_bg(theme.accent2)) } else { line });
        }
        if items.is_empty() { content.push(trunc("no matching commands", inner)); }
        app.layout = Layout { timeline: (0, 0, 0, 0), summary: (0, 0, 0, 0), detail: (0, 1, width, body_h), timeline_visible: 0 };
        lines.extend(box_frame("Command palette — Enter run · Esc close", &content, width, body_h, true, &theme));
    } else if app.mode == Mode::Help {
        let text = HELP_LINES.iter().map(|l| trunc(l, width.saturating_sub(2))).collect();
        let content = scrolled(text, &mut app.help_scroll, body_h.saturating_sub(2));
        app.layout = Layout { timeline: (0, 0, 0, 0), summary: (0, 0, 0, 0), detail: (0, 1, width, body_h), timeline_visible: 0 };
        lines.extend(box_frame("Help", &content, width, body_h, false, &theme));
    } else if app.globe_open {
        let content = render_globe(app, width.saturating_sub(2), body_h.saturating_sub(2));
        app.layout = Layout { timeline: (0, 0, 0, 0), summary: (0, 0, 0, 0), detail: (0, 1, width, body_h), timeline_visible: 0 };
        lines.extend(box_frame("Globe — drag/arrows rotate · wheel zoom · space pause · click a marker · Esc back", &content, width, body_h, true, &theme));
    } else if app.detail_full {
        let content = detail_content(app, width.saturating_sub(2), body_h.saturating_sub(2));
        app.layout = Layout { timeline: (0, 0, 0, 0), summary: (0, 0, 0, 0), detail: (0, 1, width, body_h), timeline_visible: 0 };
        lines.extend(box_frame("Detail — Enter/Esc/q closes", &content, width, body_h, true, &theme));
    } else if width >= 90 {
        let left_w = (width * app.split_pct / 100).clamp(30, width.saturating_sub(20).max(30));
        let right_w = width.saturating_sub(left_w);
        let summary_plain = summary_content(app, right_w.saturating_sub(2));
        let summary_h = (summary_plain.len() + 2).clamp(body_h / 3, body_h.saturating_sub(3).max(body_h / 3));
        let detail_h = body_h.saturating_sub(summary_h).max(1);
        app.layout.timeline = (0, 1, left_w, body_h);
        app.layout.summary = (left_w, 1, right_w, summary_h);
        app.layout.detail = (left_w, 1 + summary_h, right_w, detail_h);
        let tl = timeline_content(app, left_w.saturating_sub(2), body_h.saturating_sub(2));
        let left_lines = box_frame("Timeline", &tl, left_w, body_h, app.focus == Focus::Timeline, &theme);
        let sum_lines = box_frame("Summary", &summary_plain, right_w, summary_h, false, &theme);
        let det_content = detail_content(app, right_w.saturating_sub(2), detail_h.saturating_sub(2));
        let det_lines = box_frame("Detail", &det_content, right_w, detail_h, app.focus == Focus::Detail, &theme);
        let right_lines: Vec<String> = sum_lines.into_iter().chain(det_lines).collect();
        for i in 0..body_h {
            let l = left_lines.get(i).cloned().unwrap_or_else(|| " ".repeat(left_w));
            let r = right_lines.get(i).cloned().unwrap_or_default();
            lines.push(format!("{l}{r}"));
        }
    } else {
        let tl_h = if body_h > 10 { body_h - 8 } else { (body_h / 2).max(1) };
        let bottom_h = body_h.saturating_sub(tl_h).max(1);
        app.layout.timeline = (0, 1, width, tl_h);
        app.layout.summary = (0, 1 + tl_h, width, bottom_h);
        app.layout.detail = (0, 1 + tl_h, width, bottom_h);
        let tl = timeline_content(app, width.saturating_sub(2), tl_h.saturating_sub(2));
        lines.extend(box_frame("Timeline", &tl, width, tl_h, app.focus == Focus::Timeline, &theme));
        let mut combined = summary_content(app, width.saturating_sub(2));
        combined.push(trunc("───", width.saturating_sub(2)));
        let detail_rows = bottom_h.saturating_sub(2 + combined.len());
        combined.extend(detail_content(app, width.saturating_sub(2), detail_rows));
        lines.extend(box_frame("Summary + Detail", &combined, width, bottom_h, app.focus == Focus::Detail, &theme));
    }
    let mode_s = match app.mode {
        Mode::FilterInput => format!("/{}█  (live · Enter keep · Esc revert)", app.filter_draft),
        Mode::Palette => "palette: type to search · ↑↓ select · Enter run · Esc close".to_string(),
        Mode::Help => "help · ↑↓ scroll · Esc close".to_string(),
        Mode::Normal => format!("q quit · ? help · ^P palette · /filter{:?} · m/e type{} · o sort:{:?} · f follow:{} · t theme:{} · Tab focus:{:?} · A auto:{} · wheel+click ok",
            app.filter_text,
            match app.type_mode { TypeMode::All => "all", TypeMode::Metrics => "=metrics", TypeMode::Events => "=events" },
            app.sort_mode, if app.follow { "on" } else { "off" }, theme.name, app.focus, if app.auto_refresh { "on" } else { "off" }),
    };
    let status = if app.status.is_empty() { mode_s } else { format!("{}   ({})", mode_s, app.status) };
    let status_line = format!("\x1b[7m{}\x1b[0m", trunc(&status, width));
    let target = height.max(1);
    // Pad in one extend instead of inserting before the status line per row
    // (that shifted the tail O(h^2)).
    if lines.len() + 1 < target {
        lines.extend(std::iter::repeat_n(String::new(), target - lines.len() - 1));
    }
    lines.push(status_line);
    lines.truncate(target);
    lines
}
/// Emit only changed lines (cursor-addressed), full redraw on size change.
/// This is what makes 30fps animation cheap instead of flicker + flood.
fn diff_frame(prev: &mut Vec<String>, lines: Vec<String>) -> String {
    let mut out = String::new();
    if prev.len() != lines.len() {
        out.push_str("\x1b[H");
        for (i, l) in lines.iter().enumerate() {
            // Raw mode disables ONLCR: \n alone does not return the carriage.
            if i > 0 { out.push_str("\r\n"); }
            out.push_str(l);
            out.push_str("\x1b[K");
        }
        out.push_str("\x1b[J");
    } else {
        use std::fmt::Write as _;
        for (i, l) in lines.iter().enumerate() {
            if prev[i] != *l {
                let _ = write!(out, "\x1b[{};1H", i + 1);
                out.push_str(l);
                out.push_str("\x1b[K");
            }
        }
    }
    *prev = lines; // move, not clone: this runs every frame
    out
}

/// Changes whenever another connection commits; None if it cannot be read.
fn data_version(conn: &Connection) -> Option<i64> { conn.query_row("PRAGMA data_version", [], |r| r.get(0)).ok() }
fn is_quit_key(k: &Key) -> bool { matches!(k, Key::Char('q') | Key::CtrlC | Key::Esc) }
/// The event loop: draw when something changed, then wait for input until the
/// next frame is due. Everything runs on this one thread.
pub fn cmd_tui(path: &Path, session_want: Option<i64>, filter: &TimelineFilter) -> Result<(), Box<dyn std::error::Error>> {
    crate::install_signals();
    let conn = open_db_readonly(path)?;
    let loaded = load(&conn, session_want, filter)?;
    let _guard = RawGuard::enable()?;
    let mut app = App::new(loaded);
    let mut parser = InputParser::new();
    let mut last_render = Instant::now() - Duration::from_secs(2);
    let mut last_clock = Instant::now();
    let mut prev_lines: Vec<String> = Vec::new();
    let mut dirty = true; // input-seen (or clock tick): render next loop pass
    let mut last_size = (0, 0);
    let mut db_version = data_version(&conn);
    loop {
        if STOP.load(Ordering::SeqCst) { break; }
        let (w, h) = term_size();
        if (w, h) != last_size {
            // The terminal reflowed or was cleared: nothing on it can be reused,
            // even if the new frame has the same lines.
            last_size = (w, h);
            prev_lines.clear();
            dirty = true;
        }
        if w < 40 || h < 10 {
            let mut so = std::io::stdout();
            let _ = write!(so, "\x1b[H\x1b[2JTerminal too small ({}x{}), need at least 40x10. Resize or press q.\x1b[K", w, h);
            let _ = so.flush();
            if poll_readable(200) {
                let mut buf = [0u8; 64];
                // Reuse the stateful parser: a key split across reads must not be mangled.
                let keys = match read_stdin(&mut buf) {
                    Ok(None) => Vec::new(),
                    // EOF or a dead terminal. poll() reports it at once every
                    // time, so going on would spin at 100% CPU.
                    Ok(Some(0)) | Err(_) => break,
                    Ok(Some(n)) => parser.feed(&buf[..n]),
                };
                if keys.iter().any(is_quit_key) { break; }
            }
            if parser.flush_expired(Instant::now()).iter().any(is_quit_key) { break; }
            continue;
        }
        let animating = app.globe_open && app.globe_auto;
        // One frame interval rate-limits both animation and bursts of input
        // (every mouse-motion event used to force a full rebuild).
        let frame_interval = if animating { Duration::from_millis(33) } else { Duration::from_millis(16) };
        // The 1s clock tick is a real reason to repaint (live pulse, header
        // phase) instead of rewinding last_render to force a frame.
        if last_clock.elapsed() >= Duration::from_secs(1) {
            last_clock = Instant::now();
            dirty = true;
        }
        let due = dirty || animating;
        if due && last_render.elapsed() >= frame_interval {
            if animating {
                app.globe_yaw += last_render.elapsed().as_secs_f64() * 0.25; // ~14 deg/s, time-based
            }
            let lines = build_lines(&mut app, w, h);
            let frame = diff_frame(&mut prev_lines, lines);
            if !frame.is_empty() {
                let mut so = std::io::stdout();
                let _ = write!(so, "{frame}");
                let _ = so.flush();
            }
            last_render = Instant::now();
            dirty = false;
        }
        let mut quit = false;
        let poll_ms = if due {
            // Sleep only until the next frame is due: keeps the animation
            // cadence honest instead of quantizing to poll timeouts.
            frame_interval.checked_sub(last_render.elapsed()).map(|d| d.as_millis() as i32).unwrap_or(0)
                .clamp(1, frame_interval.as_millis() as i32)
        } else { 100 };
        if poll_readable(poll_ms) {
            let mut buf = [0u8; 4096];
            match read_stdin(&mut buf) {
                Ok(None) => {}
                Ok(Some(0)) => break, // EOF (pty closed)
                Ok(Some(n)) => {
                    for k in parser.feed(&buf[..n]) {
                        // Plain mouse movement only matters on the globe; don't
                        // redraw everything while it crosses the window.
                        if matches!(k, Key::Mouse { code, .. } if code & 35 == 35) && !app.globe_open { continue; }
                        dirty = true;
                        if app.handle_key(k) { quit = true; break; }
                    }
                }
                Err(_) => break,
            }
        }
        for k in parser.flush_expired(Instant::now()) {
            dirty = true;
            if app.handle_key(k) { quit = true; break; }
        }
        if quit || STOP.load(Ordering::SeqCst) { break; }
        if (app.auto_refresh && app.last_refresh.elapsed() >= Duration::from_secs(2)) || app.refresh_requested {
            // Loading 50k rows takes a moment and blocks the screen, so only do
            // it when the recorder has written something since.
            let v = data_version(&conn);
            if v != db_version || app.refresh_requested {
                app.refresh_requested = false;
                app.reload(&conn, session_want, filter);
                db_version = v;
                dirty = true;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn mrow(elapsed: i64, name: &str, value: f64) -> TimelineRow {
        TimelineRow { id: elapsed, elapsed, wall: elapsed, is_metric: true, name: name.into(), value: Some(value), quality: "ok".into(), labels: String::new(), source: String::new(), payload: String::new() }
    }
    #[test]
    fn parse_plain_and_ctrl() {
        assert_eq!(parse_keys(b"jq"), vec![Key::Char('j'), Key::Char('q')]);
        assert_eq!(parse_keys(&[3]), vec![Key::CtrlC]);
        assert_eq!(parse_keys(b"\r"), vec![Key::Enter]);
        assert_eq!(parse_keys(&[27]), vec![Key::Esc]);
    }
    #[test]
    fn parse_arrows_and_pages() {
        assert_eq!(parse_keys(b"\x1b[A\x1b[B"), vec![Key::Up, Key::Down]);
        assert_eq!(parse_keys(b"\x1b[5~\x1b[6~"), vec![Key::PageUp, Key::PageDown]);
        assert_eq!(parse_keys(b"\x1b[H\x1b[F"), vec![Key::Home, Key::End]);
        assert_eq!(parse_keys(b"\x1b[Z"), vec![Key::Other]); // shift-tab: unhandled, not a crash
        assert_eq!(parse_keys(b"/cpu\x7f"), vec![Key::Char('/'), Key::Char('c'), Key::Char('p'), Key::Char('u'), Key::Backspace]);
    }
    #[test]
    fn parser_handles_split_sequences() {
        let mut p = InputParser::new();
        assert!(p.feed(b"\x1b").is_empty()); // lone ESC held, not yet a key
        assert_eq!(p.feed(b"[B"), vec![Key::Down]); // completes the arrow
        let mut p = InputParser::new();
        assert!(p.feed(b"\x1b[").is_empty());
        assert!(p.feed(&[1; 0]).is_empty());
        assert_eq!(p.feed(b"5~"), vec![Key::PageUp]);
        // Lone Esc flushes after timeout.
        let mut p = InputParser::new();
        assert!(p.feed(&[27]).is_empty());
        assert_eq!(p.flush_expired(Instant::now() + Duration::from_millis(60)), vec![Key::Esc]);
    }
    #[test]
    fn parser_large_paste_stays_linear_and_bounded() {
        let mut p = InputParser::new();
        let mut keys = Vec::new();
        let paste = b"hello world ".repeat(200);
        for chunk in paste.chunks(7) {
            keys.extend(p.feed(chunk));
            assert!(p.buf.len() <= 64, "buffer must stay bounded during a paste: {}", p.buf.len());
        }
        assert_eq!(keys.len(), paste.len());
        assert!(keys.iter().all(|k| matches!(k, Key::Char(_))));
        assert!(p.buf.is_empty());
    }
    #[test]
    fn parser_split_utf8_and_invalid_bytes() {
        let mut p = InputParser::new();
        assert!(p.feed(&[0xC3]).is_empty(), "incomplete multibyte char waits");
        assert_eq!(p.feed(&[0xA9]), vec![Key::Char('é')]);
        // Invalid byte in the middle: one Other, then the rest still parses.
        assert_eq!(p.feed(&[0xFF, b'j']), vec![Key::Other, Key::Char('j')]);
        // Truncated prefix at the end of a paste must not be lost or rescanned.
        let mut p = InputParser::new();
        let mut out = p.feed("aé".as_bytes());
        out.extend(p.feed(&[0xC3]));
        assert_eq!(out, vec![Key::Char('a'), Key::Char('é')]);
        assert_eq!(p.pending(), &[0xC3]);
    }
    #[test]
    fn parser_handles_mouse_and_modifiers() {
        assert_eq!(parse_keys(b"\x1b[<65;10;5M"), vec![Key::Mouse { code: 65, x: 10, y: 5, release: false }]);
        assert_eq!(parse_keys(b"\x1b[<0;3;2m"), vec![Key::Mouse { code: 0, x: 3, y: 2, release: true }]);
        assert_eq!(parse_keys(b"\x1b[1;5A"), vec![Key::Up]); // ctrl+up
        assert_eq!(parse_keys(b"\x1bOA"), vec![Key::Up]); // SS3 arrow
        assert_eq!(parse_keys(b"\x1b[5;2~\x1b[6;5~"), vec![Key::PageUp, Key::PageDown]); // shift/ctrl + page
        assert_eq!(parse_keys(b"\x1b[3~"), vec![Key::Other]); // delete
    }
    fn app_with(rows: Vec<TimelineRow>) -> App {
        let row_text = vec![None; rows.len()];
        App::new(Loaded { session: 1, session_open: false, summary: summarize(&rows), rows, hay: None, sev: Vec::new(), row_text, truncated: false })
    }
    #[test]
    fn pasted_filter_rebuilds_once_and_is_bounded() {
        let mut app = app_with(vec![mrow(0, "cpu.user_ticks", 1.0), mrow(1, "mem.total_bytes", 2.0)]);
        app.handle_key(Key::Char('/'));
        for c in "mem".chars() { app.handle_key(Key::Char(c)); }
        assert_eq!(app.view.len(), 2, "typing must not rebuild per character");
        build_lines(&mut app, 100, 30);
        assert_eq!(app.view, vec![1], "the next frame shows the filtered rows");
        for _ in 0..5000 { app.handle_key(Key::Char('x')); }
        assert!(app.filter_text.chars().count() <= MAX_FILTER_CHARS);
        app.handle_key(Key::Esc);
        app.handle_key(Key::End); // indexes the view: must be in sync again
        assert_eq!((app.view.len(), app.selected), (2, 1));
    }
    #[test]
    fn cursor_and_bookmarks_follow_their_row() {
        let rows = |r: std::ops::Range<i64>| r.map(|i| mrow(i, if i % 2 == 0 { "cpu.user_ticks" } else { "mem.total_bytes" }, i as f64)).collect::<Vec<_>>();
        let mut app = app_with(rows(0..100));
        app.selected = 40;
        app.toggle_bookmark();
        app.filter_text = "cpu".into();
        app.rebuild_view();
        assert_eq!(app.selected_row().unwrap().id, 40, "filtering keeps the cursor on its row");
        // A refresh slides the window: every index shifts by 30.
        let keep = app.selected_row().map(row_key);
        app.loaded = app_with(rows(30..130)).loaded;
        app.rebuild_view_on(keep);
        assert_eq!(app.selected_row().unwrap().id, 40, "a refresh keeps the cursor on its row");
        app.selected = 0;
        app.jump_bookmark(true);
        assert_eq!(app.selected_row().unwrap().id, 40, "so does the bookmark");
    }
    #[test]
    fn long_sessions_load_the_newest_rows() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(crate::SCHEMA_V1).unwrap();
        conn.execute_batch("INSERT INTO sessions(id,started_at_unix_ns,schema_version) VALUES(1,0,1);
            WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i+1 FROM n WHERE i<59999)
            INSERT INTO metrics(session_id,elapsed_ns,wall_unix_ns,metric,value) SELECT 1,i*1000000000,0,'x',i FROM n;
            INSERT INTO events(session_id,elapsed_ns,wall_unix_ns,kind,source) VALUES(1,5,0,'early','t'),(1,59999000000000,0,'late','t');").unwrap();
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
    fn detail_wraps_and_scroll_is_clamped() {
        let mut long = mrow(0, "journal", 0.0);
        long.is_metric = false;
        long.payload = format!("{}THE-END", "x".repeat(300));
        let mut app = app_with(vec![long, mrow(1, "cpu.user_ticks", 1.0)]);
        app.detail_full = true;
        build_lines(&mut app, 80, 12);
        app.detail_scroll = 10_000;
        let text = build_lines(&mut app, 80, 12).join("");
        assert!(text.contains("THE-END"), "scrolling past the end shows the last lines");
        assert!(app.detail_scroll < 100, "and does not run away: {}", app.detail_scroll);
        app.selected = 1;
        build_lines(&mut app, 80, 12);
        assert_eq!(app.detail_scroll, 0, "another row starts at its top");
        assert_eq!(wrap("a日b", 2), vec!["a", "日", "b"]);
        assert_eq!(wrap("", 5), vec![""]);
    }
    #[test]
    fn help_and_palette_reach_their_last_line_on_80x24() {
        let mut app = app_with(vec![mrow(0, "cpu.user_ticks", 1.0)]);
        app.handle_key(Key::Char('?'));
        for _ in 0..5 { app.handle_key(Key::PageDown); }
        assert!(build_lines(&mut app, 80, 24).join("").contains("echest tui --since"));
        app.handle_key(Key::Esc);
        app.handle_key(Key::CtrlP);
        for _ in 0..PALETTE_COMMANDS.len() { app.handle_key(Key::Down); }
        assert!(build_lines(&mut app, 80, 24).iter().any(|l| l.contains('▶')), "the chosen entry must stay visible");
    }
    #[test]
    fn globe_hover_shows_the_marker() {
        let mut app = app_with(vec![mrow(0, "cpu.user_ticks", 1.0)]);
        app.globe_open = true;
        app.globe_markers = vec![(10, 5, 0)];
        app.handle_mouse(35, 11, 6, false); // motion, no button, 1-based
        assert!(app.status.contains("cpu.user_ticks"), "{}", app.status);
    }
    /// Every screen at every size the event loop allows, plus absurd ones.
    #[test]
    fn rendering_never_panics_at_any_size() {
        let mut app = app_with((0..200).map(|i| mrow(i * 1_000_000_000, "mem.total_bytes", i as f64)).collect());
        for (mode, globe, detail) in [(Mode::Normal, false, false), (Mode::Normal, true, false), (Mode::Normal, false, true), (Mode::Help, false, false), (Mode::Palette, false, false)] {
            (app.mode, app.globe_open, app.detail_full) = (mode, globe, detail);
            for w in [1, 2, 7, 40, 41, 89, 90, 91, 200] {
                for h in [1, 2, 3, 10, 11, 14, 24, 60] {
                    assert_eq!(build_lines(&mut app, w, h).len(), h, "{w}x{h}");
                }
            }
        }
    }
    #[test]
    fn sort_modes_reorder() {
        let rows = vec![
            mrow(0, "cpu.user_ticks", 10.0),
            mrow(1, "mem.available_bytes", 99.0),
            mrow(2, "cpu.user_ticks", 5.0),
        ];
        let row_text = vec![None; rows.len()];
        let loaded = Loaded { session: 1, session_open: false, summary: summarize(&rows), rows, hay: None, sev: Vec::new(), row_text, truncated: false };
        let mut app = App::new(loaded);
        app.sort_mode = SortMode::Name;
        app.rebuild_view();
        let names: Vec<&str> = app.view.iter().map(|&i| app.loaded.rows[i].name.as_str()).collect();
        assert_eq!(names, vec!["cpu.user_ticks", "cpu.user_ticks", "mem.available_bytes"]);
        app.sort_mode = SortMode::Value;
        app.rebuild_view();
        let vals: Vec<f64> = app.view.iter().map(|&i| app.loaded.rows[i].value.unwrap()).collect();
        assert_eq!(vals, vec![99.0, 10.0, 5.0]);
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
    fn ctrl_keys_and_fuzzy() {
        assert_eq!(parse_keys(&[16]), vec![Key::CtrlP]);
        assert_eq!(parse_keys(&[21]), vec![Key::PageUp]);
        assert_eq!(parse_keys(&[4]), vec![Key::PageDown]);
        assert!(fuzzy_score("gt", "Go to top").is_some());
        assert!(fuzzy_score("zz", "Go to top").is_none());
        assert!(fuzzy_score("tm", "Toggle follow mode").unwrap() > fuzzy_score("tm", "Quit").unwrap_or(0));
        let f = palette_filtered("ref", PALETTE_COMMANDS);
        assert_eq!(f[0].0, "refresh");
    }
    #[test]
    fn bar_chart_shape() {
        let c = bar_chart(&[0.0, 50.0, 100.0], 10, 3);
        assert_eq!(c.len(), 3);
        assert!(c.iter().all(|l| l.chars().count() == 10));
        assert!(c[0].contains('█')); // top row has the 100% column
        let wide = bar_chart(&vec![100.0; 100], 10, 2);
        assert!(wide.iter().all(|l| l.chars().count() == 10));
    }
    #[test]
    fn globe_projection_and_markers() {
        let (x, y, z) = project(0.0, 0.0, 0.0, 0.0);
        assert!(z > 0.99 && x.abs() < 1e-9 && y.abs() < 1e-9, "{x},{y},{z}");
        let (_, _, zb) = project(0.0, std::f64::consts::PI, 0.0, 0.0);
        assert!(zb < -0.99, "back face must be hidden: {zb}");
        let (_, _, zr) = project(0.0, 0.0, std::f64::consts::PI / 2.0, 0.0);
        assert!(zr.abs() < 0.01, "rotated 90deg edge-on: {zr}");
        let r = mrow(5 * 1_000_000_000, "cpu.user_ticks", 1.0);
        let (lat, lon) = marker_latlon(&r, 10.0, 3);
        assert_eq!(lon, 180.0);
        assert!((25.0..=45.0).contains(&lat), "cpu lat band: {lat}");
    }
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
    #[test]
    fn globe_radius_fits_canvas() {
        let r = globe_radius(108, 50, 1.0);
        assert_eq!(r, 20.0);
        assert!(r * 1.12 <= 25.0, "rim must fit vertically: {r}");
        assert!(r * 1.12 <= 54.0, "rim must fit horizontally: {r}");
        assert_eq!(tier_label(0.9), "CRITICAL");
        assert_eq!(tier_label(0.5), "MEDIUM");
        assert_eq!(tier_label(0.1), "normal");
    }
    #[test]
    fn diff_frame_only_changed_lines() {
        let mut prev: Vec<String> = Vec::new();
        let lines = vec!["aaa".to_string(), "bbb".to_string()];
        let f1 = diff_frame(&mut prev, lines.clone());
        assert!(f1.contains("aaa") && f1.contains("bbb"));
        let f2 = diff_frame(&mut prev, lines.clone());
        assert!(f2.is_empty(), "identical frame must emit nothing: {f2:?}");
        let lines2 = vec!["aaa".to_string(), "ccc".to_string()];
        let f3 = diff_frame(&mut prev, lines2);
        assert!(f3.contains("ccc") && !f3.contains("aaa"), "{f3:?}");
        assert!(f3.contains("\x1b[2;1H"), "changed line addressed directly: {f3:?}");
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
    #[test]
    fn haystack_precompute_matches_row_matches() {
        let r = mrow(0, "cpu.user_ticks", 5.0);
        let hay = search_text(&r).to_lowercase();
        for q in ["", "CPU", "user", "5", "zzz"] {
            assert_eq!(hay.contains(&q.to_lowercase()), row_matches(&r, q, TypeMode::All), "query {q:?}");
        }
    }
    #[test]
    fn trunc_pads_and_cuts_by_chars() {
        assert_eq!(trunc("abc", 0), "");
        assert_eq!(trunc("ab", 4), "ab  ");
        assert_eq!(trunc("héllo", 3), "hél"); // char-based, not byte-based
    }
    #[test]
    fn trunc_respects_display_width_and_strips_controls() {
        assert_eq!(trunc("日本語", 4), "日本"); // two wide chars fill 4 columns
        assert_eq!(trunc("a日", 2), "a "); // wide char does not fit the last column
        assert_eq!(trunc("\x1b[2Jx", 3), "[2J"); // ESC stripped, rest kept
        assert!(!trunc("a\x1bb", 5).contains('\x1b'), "control bytes must never reach the terminal");
    }
    #[test]
    fn hostile_escape_sequence_stays_bounded() {
        let mut p = InputParser::new();
        let mut out = p.feed(b"\x1b[");
        out.extend(p.feed(&[b'0'; 200]));
        assert!(p.buf.len() <= 64, "incomplete sequence must not grow unbounded: {}", p.buf.len());
        assert!(out.contains(&Key::Other), "junk sequence must be flushed as Other");
    }
    #[test]
    fn highlight_range_maps_unicode_safely() {
        fn hl(hay: &str, needle: &str) -> Option<(usize, usize)> {
            let mut lower = String::new();
            let mut starts = Vec::new();
            highlight_range(hay, needle, &mut lower, &mut starts)
        }
        assert_eq!(hl("Héllo", "é"), Some((1, 3)));
        assert_eq!(hl("abc", "zz"), None);
        assert_eq!(hl("abc", ""), None);
        // ASCII fast path is case-insensitive and returns byte offsets.
        assert_eq!(hl("Hello", "hello"), Some((0, 5)));
        assert_eq!(hl("xABCy", "abc"), Some((1, 4)));
        // Multi-char lowercase expansion: must not panic or split mid-char.
        let r = hl("İstanbul", "i̇stanbul");
        assert!(r.is_some());
        let (a, b) = r.unwrap();
        assert!("İstanbul".is_char_boundary(a) && "İstanbul".is_char_boundary(b));
    }
    #[test]
    fn filter_matches() {
        let r = mrow(0, "cpu.user_ticks", 5.0);
        assert!(row_matches(&r, "CPU.USER", TypeMode::All));
        assert!(row_matches(&r, "", TypeMode::Metrics));
        assert!(!row_matches(&r, "", TypeMode::Events));
        assert!(!row_matches(&r, "mem", TypeMode::All));
    }
}
