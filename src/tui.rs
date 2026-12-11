//! Interactive terminal explorer (hand-rolled, std + libc only).
//! Shortcut: no ratatui/crossterm — ANSI escapes + termios raw mode via the
//! already-vendored libc. Upgrade only if this stops being enough.

use crate::{cpu_totals, fmt_time, label_value, latest_session, load_timeline, now_ns, open_db_readonly, peak_rates, TimelineFilter, TimelineRow};
use rusqlite::Connection;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

static STOP: &AtomicBool = &crate::STOP;

// ---------- terminal ----------
static SAVED: std::sync::OnceLock<std::sync::Mutex<Option<libc::termios>>> = std::sync::OnceLock::new();
fn restore_terminal() {
    if let Some(m) = SAVED.get().and_then(|mm| mm.lock().ok()).and_then(|g| *g) {
        unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &m) };
    }
    let mut so = std::io::stdout();
    let _ = write!(so, "\x1b[?25h\x1b[?1049l");
    let _ = so.flush();
}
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
        unsafe {
            libc::cfmakeraw(&mut raw);
            libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &raw);
        }
        let mut so = std::io::stdout();
        write!(so, "\x1b[?1049h\x1b[?25l")?;
        so.flush()?;
        Ok(RawGuard)
    }
}
impl Drop for RawGuard {
    fn drop(&mut self) { restore_terminal(); }
}
fn term_size() -> (usize, usize) {
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    let r = unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut ws) };
    if r == 0 && ws.ws_col > 0 && ws.ws_row > 0 {
        (ws.ws_col as usize, ws.ws_row as usize)
    } else {
        (80, 24)
    }
}
fn poll_readable(ms: i32) -> bool {
    let mut pfd = libc::pollfd { fd: libc::STDIN_FILENO, events: libc::POLLIN, revents: 0 };
    unsafe { libc::poll(&mut pfd, 1, ms) == 1 && (pfd.revents & libc::POLLIN) != 0 }
}

// ---------- keys ----------
#[derive(Debug, Clone, PartialEq)]
enum Key { Char(char), Enter, Esc, Backspace, Tab, Up, Down, PageUp, PageDown, Home, End, CtrlC, Other }
fn parse_keys(bytes: &[u8]) -> Vec<Key> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            3 => { out.push(Key::CtrlC); i += 1; }
            b'\r' | b'\n' => { out.push(Key::Enter); i += 1; }
            b'\t' => { out.push(Key::Tab); i += 1; }
            127 | 8 => { out.push(Key::Backspace); i += 1; }
            27 => {
                if i + 1 < bytes.len() && bytes[i + 1] == b'[' {
                    let mut j = i + 2;
                    while j < bytes.len() && !(0x40..=0x7e).contains(&bytes[j]) { j += 1; }
                    if j < bytes.len() {
                        let s = std::str::from_utf8(&bytes[i + 2..=j]).unwrap_or("");
                        out.push(match s {
                            "A" => Key::Up, "B" => Key::Down, "H" => Key::Home, "F" => Key::End,
                            "5~" => Key::PageUp, "6~" => Key::PageDown,
                            "1~" | "7~" => Key::Home, "4~" | "8~" => Key::End,
                            _ => Key::Other,
                        });
                        i = j + 1;
                    } else { break; }
                } else if i + 1 < bytes.len() && bytes[i + 1] == b'O' && i + 2 < bytes.len() {
                    out.push(match bytes[i + 2] { b'A' => Key::Up, b'B' => Key::Down, b'H' => Key::Home, b'F' => Key::End, _ => Key::Other });
                    i += 3;
                } else {
                    out.push(Key::Esc);
                    i += 1;
                }
            }
            b if b < 0x20 => { out.push(Key::Other); i += 1; }
            _ => {
                // Decode one UTF-8 char (filter text may be non-ASCII).
                let s = String::from_utf8_lossy(&bytes[i..]);
                let c = s.chars().next().unwrap_or('?');
                out.push(Key::Char(c));
                i += c.len_utf8();
            }
        }
    }
    out
}

// ---------- data / summary ----------
#[derive(Clone, Copy, PartialEq)]
enum TypeMode { All, Metrics, Events }
struct Summary {
    duration_s: f64,
    cpu_peak: Option<(f64, i64)>,      // (% busy, elapsed_ns)
    mem_min: Option<(f64, i64)>,       // (% available, elapsed_ns)
    disk_peak: Option<(String, f64, i64)>, // (dev, MB/s, elapsed_ns) write peak
    top_proc: Option<(String, f64)>,   // (comm or labels, cpu ticks delta)
    spark: String,
}
fn sparkline(rows: &[TimelineRow]) -> String {
    // Per-second CPU busy buckets from aggregate counters present in rows.
    let mut cpu_rows: Vec<(i64, String, f64)> = Vec::new();
    for r in rows {
        if r.is_metric && r.name.starts_with("cpu.") && r.name.ends_with("_ticks") {
            if let Some(v) = r.value { cpu_rows.push((r.elapsed, r.name.clone(), v)); }
        }
    }
    if cpu_rows.is_empty() { return String::new(); }
    let by_t = match cpu_totals(cpu_rows.into_iter().map(Ok)) { Ok(m) => m, Err(_) => return String::new() };
    let pts: Vec<_> = by_t.iter().collect();
    if pts.len() < 2 { return String::new(); }
    let start = pts[0].0;
    let mut buckets: Vec<f64> = Vec::new();
    for w in pts.windows(2) {
        let (dt, di) = (w[1].1 .0 - w[0].1 .0, w[1].1 .1 - w[0].1 .1);
        let busy = if dt > 0.0 { (dt - di) / dt * 100.0 } else { 0.0 };
        let idx = ((w[0].0 - start) / 1_000_000_000).max(0) as usize; // bucket = second the interval starts in
        if idx >= buckets.len() { buckets.resize(idx + 1, 0.0); }
        buckets[idx] = buckets[idx].max(busy);
    }
    const BLOCKS: [char; 9] = [' ', '▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    buckets.iter().map(|b| BLOCKS[((b / 100.0) * 8.0).round().clamp(0.0, 8.0) as usize]).collect()
}
fn summarize(rows: &[TimelineRow]) -> Summary {
    let duration_s = rows.last().map(|r| r.elapsed as f64 / 1e9).unwrap_or(0.0);
    // CPU peak interval (same counter math as report).
    let mut cpu_peak: Option<(f64, i64)> = None;
    {
        let mut cpu_rows: Vec<(i64, String, f64)> = Vec::new();
        for r in rows {
            if r.is_metric && r.name.starts_with("cpu.") && r.name.ends_with("_ticks") {
                if let Some(v) = r.value { cpu_rows.push((r.elapsed, r.name.clone(), v)); }
            }
        }
        if let Ok(by_t) = cpu_totals(cpu_rows.into_iter().map(Ok)) {
            let pts: Vec<_> = by_t.iter().collect();
            for w in pts.windows(2) {
                let (dt, di) = (w[1].1 .0 - w[0].1 .0, w[1].1 .1 - w[0].1 .1);
                if dt > 0.0 {
                    let busy = (dt - di) / dt * 100.0;
                    if cpu_peak.is_none_or(|(p, _)| busy > p) { cpu_peak = Some((busy, *w[1].0)); }
                }
            }
        }
    }
    // Min by raw bytes (compare like with like), pct computed once total is known.
    let mem_total = rows.iter().find(|r| r.is_metric && r.name == "mem.total_bytes").and_then(|r| r.value).unwrap_or(0.0);
    let mem_min = if mem_total > 0.0 {
        rows.iter().filter(|r| r.is_metric && r.name == "mem.available_bytes")
            .filter_map(|r| r.value.map(|v| (v, r.elapsed)))
            .min_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal))
            .map(|(v, el)| (v / mem_total * 100.0, el))
    } else { None };
    let (peaks, _) = peak_rates(rows.iter().filter(|r| r.is_metric && (r.name == "disk.write_bytes" || r.name == "disk.read_bytes")).map(|r| Ok((r.labels.clone(), r.name.clone(), r.elapsed, r.value.unwrap_or(0.0))))).unwrap_or_default();
    let disk_peak = peaks.iter().filter(|((_, m), _)| m == "disk.write_bytes").max_by(|a, b| a.1 .0.partial_cmp(&b.1 .0).unwrap_or(std::cmp::Ordering::Equal)).map(|((dev, _), (rate, el))| (dev.clone(), *rate / 1e6, *el));
    // Top process by cpu delta.
    let mut first: HashMap<String, f64> = Default::default();
    let mut last: HashMap<String, f64> = Default::default();
    for r in rows {
        if r.is_metric && r.name == "process.cpu_ticks" {
            if let Some(v) = r.value { first.entry(r.labels.clone()).or_insert(v); last.insert(r.labels.clone(), v); }
        }
    }
    let top_proc = last.iter().map(|(k, v)| (v - first.get(k).copied().unwrap_or(*v), k.clone())).filter(|(d, _)| *d > 0.0).max_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal)).map(|(d, k)| (label_value(&k, "comm").unwrap_or("?").to_string(), d));
    Summary { duration_s, cpu_peak, mem_min, disk_peak, top_proc, spark: sparkline(rows) }
}
fn row_matches(r: &TimelineRow, text: &str, mode: TypeMode) -> bool {
    match mode {
        TypeMode::All => {}
        TypeMode::Metrics => if !r.is_metric { return false; },
        TypeMode::Events => if r.is_metric { return false; },
    }
    if text.is_empty() { return true; }
    let hay = format!("{} {} {} {} {}", r.name, r.labels, r.source, r.payload, r.value.map(|v| v.to_string()).unwrap_or_default()).to_lowercase();
    hay.contains(&text.to_lowercase())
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

// ---------- app state ----------
struct Loaded { session: i64, summary: Summary, rows: Vec<TimelineRow>, truncated: bool }
fn load(conn: &Connection, session_want: Option<i64>, filter: &TimelineFilter) -> Result<Loaded, Box<dyn std::error::Error>> {
    let session = latest_session(conn, session_want)?;
    if session == 0 { return Ok(Loaded { session: 0, summary: summarize(&[]), rows: Vec::new(), truncated: false }); }
    let summary_rows = load_timeline(conn, session, 50_000, &TimelineFilter::default())?;
    let summary = summarize(&summary_rows);
    let rows = load_timeline(conn, session, 50_000, filter)?;
    let truncated = rows.len() >= 50_000;
    Ok(Loaded { session, summary, rows, truncated })
}
#[derive(Clone, Copy, PartialEq, Debug)]
enum Focus { Timeline, Detail }
#[derive(Clone, Copy, PartialEq)]
enum Mode { Normal, FilterInput, Help }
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
    type_mode: TypeMode,
    status: String,
    auto_refresh: bool,
    last_refresh: Instant,
}
impl App {
    fn new(loaded: Loaded) -> Self {
        let mut a = App { loaded, view: Vec::new(), selected: 0, scroll: 0, detail_scroll: 0, focus: Focus::Timeline, mode: Mode::Normal, filter_text: String::new(), filter_draft: String::new(), type_mode: TypeMode::All, status: String::new(), auto_refresh: false, last_refresh: Instant::now() };
        a.rebuild_view();
        a
    }
    fn rebuild_view(&mut self) {
        self.view = self.loaded.rows.iter().enumerate().filter(|(_, r)| row_matches(r, &self.filter_text, self.type_mode)).map(|(i, _)| i).collect();
        if self.selected >= self.view.len() { self.selected = self.view.len().saturating_sub(1); }
        self.clamp_scroll(usize::MAX);
    }
    fn clamp_scroll(&mut self, height: usize) {
        let h = if height == usize::MAX { 10 } else { height.max(1) };
        if self.selected < self.scroll { self.scroll = self.selected; }
        if self.selected >= self.scroll + h && h > 0 { self.scroll = self.selected + 1 - h; }
    }
    fn selected_row(&self) -> Option<&TimelineRow> {
        self.view.get(self.selected).map(|&i| &self.loaded.rows[i])
    }
    fn reload(&mut self, conn: &Connection, session_want: Option<i64>, filter: &TimelineFilter) {
        match load(conn, session_want, filter) {
            Ok(l) => {
                self.loaded = l;
                self.rebuild_view();
                self.status = format!("refreshed {}", fmt_time(now_ns()));
                self.last_refresh = Instant::now();
            }
            Err(e) => { self.status = format!("refresh failed: {e}"); }
        }
    }
    fn handle_key(&mut self, k: Key) -> bool {
        // returns true to quit
        match self.mode {
            Mode::FilterInput => match k {
                Key::Enter => { self.filter_text = self.filter_draft.clone(); self.mode = Mode::Normal; self.selected = 0; self.scroll = 0; self.rebuild_view(); }
                Key::Esc => { self.mode = Mode::Normal; }
                Key::Backspace => { self.filter_draft.pop(); }
                Key::CtrlC => return true,
                Key::Char(c) => self.filter_draft.push(c),
                _ => {}
            },
            Mode::Help => match k {
                Key::Esc | Key::Char('?') | Key::Char('q') => { if k == Key::Char('q') { return true; } self.mode = Mode::Normal; }
                Key::CtrlC => return true,
                _ => {}
            },
            Mode::Normal => match k {
                Key::CtrlC | Key::Char('q') => return true,
                Key::Esc => return true,
                Key::Char('?') => self.mode = Mode::Help,
                Key::Char('/') => { self.mode = Mode::FilterInput; self.filter_draft = self.filter_text.clone(); }
                Key::Tab => { self.focus = match self.focus { Focus::Timeline => Focus::Detail, Focus::Detail => Focus::Timeline }; }
                Key::Char('m') => { self.type_mode = if self.type_mode == TypeMode::Metrics { TypeMode::All } else { TypeMode::Metrics }; self.selected = 0; self.scroll = 0; self.rebuild_view(); }
                Key::Char('e') => { self.type_mode = if self.type_mode == TypeMode::Events { TypeMode::All } else { TypeMode::Events }; self.selected = 0; self.scroll = 0; self.rebuild_view(); }
                Key::Char('a') => { self.auto_refresh = !self.auto_refresh; self.status = format!("auto-refresh {}", if self.auto_refresh { "on (2s)" } else { "off" }); }
                Key::Char('r') => { self.status = "refresh requested".into(); self.last_refresh = Instant::now() - Duration::from_secs(10); }
                Key::Down | Key::Char('j') => {
                    if self.focus == Focus::Detail { self.detail_scroll = self.detail_scroll.saturating_add(1); }
                    else if self.selected + 1 < self.view.len() { self.selected += 1; }
                }
                Key::Up | Key::Char('k') => {
                    if self.focus == Focus::Detail { self.detail_scroll = self.detail_scroll.saturating_sub(1); }
                    else { self.selected = self.selected.saturating_sub(1); }
                }
                Key::PageDown => { self.selected = (self.selected + 20).min(self.view.len().saturating_sub(1)); }
                Key::PageUp => { self.selected = self.selected.saturating_sub(20); }
                Key::Home | Key::Char('g') => { self.selected = 0; self.detail_scroll = 0; }
                Key::End | Key::Char('G') => { self.selected = self.view.len().saturating_sub(1); }
                _ => {}
            },
        }
        false
    }
}

// ---------- rendering ----------
fn trunc(s: &str, w: usize) -> String {
    let mut out: String = s.chars().take(w).collect();
    while out.chars().count() < w { out.push(' '); }
    out
}
const HELP_LINES: &[&str] = &[
    "BlackBox TUI — keys",
    "",
    "  q / Esc / Ctrl-C     quit",
    "  j / k, ↑ / ↓         move selection (detail pane when focused)",
    "  PgUp / PgDn          jump 20 rows",
    "  g / G                first / last row",
    "  Tab                  switch focus: timeline <-> detail",
    "  /                    filter input (type, Enter apply, Esc cancel)",
    "  m                    metrics only (toggle)",
    "  e                    events only (toggle)",
    "  r                    refresh now (reload from DB)",
    "  a                    auto-refresh every 2s (toggle)",
    "  ?                    this help",
    "",
    "Filters --since/--until/--metric/--kind from the CLI apply at load.",
    "Summary numbers are derived from the loaded rows (cap 50000).",
];
fn render(app: &mut App, width: usize, height: usize) -> String {
    let mut lines: Vec<String> = Vec::new();
    let title = format!("BlackBox TUI  session={}  rows={}/{}  {}s  {}", app.loaded.session,
        app.view.len(), app.loaded.rows.len(), app.loaded.summary.duration_s as i64,
        if app.loaded.truncated { "(list capped at 50000)" } else { "" });
    lines.push(trunc(&title, width));
    let body_h = height.saturating_sub(3).max(1);
    if app.mode == Mode::Help {
        for (i, l) in HELP_LINES.iter().enumerate() {
            if i >= body_h { break; }
            lines.push(trunc(l, width));
        }
        while lines.len() < 1 + body_h { lines.push(trunc("", width)); }
    } else if width >= 90 {
        let left_w = width * 62 / 100;
        let right_w = width.saturating_sub(left_w + 1);
        let timeline = timeline_lines(app, left_w, body_h);
        let right = right_lines(app, right_w, body_h);
        for i in 0..body_h {
            let l = timeline.get(i).cloned().unwrap_or_else(|| " ".repeat(left_w));
            let r = right.get(i).cloned().unwrap_or_else(|| " ".repeat(right_w));
            lines.push(format!("{l}│{r}"));
        }
    } else {
        // Stacked: timeline gets most rows, summary compressed below.
        let tl_h = body_h.saturating_sub(6).max(1);
        lines.extend(timeline_lines(app, width, tl_h));
        lines.extend(right_lines(app, width, body_h - tl_h));
        while lines.len() < 1 + body_h { lines.push(trunc("", width)); }
    }
    // Status bar (inverse video).
    let mode_s = match app.mode {
        Mode::FilterInput => format!("/{}█  (Enter apply · Esc cancel)", app.filter_draft),
        Mode::Help => "? help · Esc close".to_string(),
        Mode::Normal => format!("q quit · ? help · / filter {:?} · m/e type{} · r refresh · a auto{} · Tab focus:{:?}",
            app.filter_text, match app.type_mode { TypeMode::All => "", TypeMode::Metrics => "=metrics", TypeMode::Events => "=events" },
            if app.auto_refresh { ":on" } else { ":off" }, app.focus),
    };
    let status = if app.status.is_empty() { mode_s } else { format!("{}   ({})", mode_s, app.status) };
    lines.push(format!("\x1b[7m{}\x1b[0m", trunc(&status, width)));
    // Home + clear-to-eol per line.
    let mut frame = String::from("\x1b[H");
    for (i, l) in lines.iter().enumerate() {
        if i > 0 { frame.push('\n'); }
        frame.push_str(l);
        frame.push_str("\x1b[K");
    }
    frame.push_str("\x1b[J");
    frame
}
fn timeline_lines(app: &mut App, w: usize, h: usize) -> Vec<String> {
    app.clamp_scroll(h);
    let mut out: Vec<String> = Vec::new();
    out.push(trunc(&format!("Timeline ({})", if app.focus == Focus::Timeline { "◉" } else { "○" }), w));
    if app.loaded.rows.is_empty() {
        out.push(trunc("no rows in this session", w));
        return out;
    }
    if app.view.is_empty() {
        out.push(trunc("no rows match filter", w));
        return out;
    }
    for vi in app.scroll..(app.scroll + h.saturating_sub(1)).min(app.view.len()) {
        let r = &app.loaded.rows[app.view[vi]];
        let marker = if vi == app.selected { "▶" } else { " " };
        let line = format!("{marker}+{:>7}.{:<03} {}", r.elapsed / 1_000_000_000, (r.elapsed % 1_000_000_000) / 1_000_000, row_text(r));
        let line = trunc(&line, w);
        if vi == app.selected {
            out.push(format!("\x1b[1;7m{line}\x1b[0m"));
        } else {
            out.push(line);
        }
    }
    out
}
fn right_lines(app: &App, w: usize, h: usize) -> Vec<String> {
    let mut out: Vec<String> = vec![trunc("Summary", w)];
    let s = &app.loaded.summary;
    if let Some((p, el)) = s.cpu_peak { out.push(trunc(&format!("cpu peak {:.1}% busy at +{}s", p, el / 1_000_000_000), w)); }
    if !s.spark.is_empty() {
        let spark_w = w.saturating_sub(5);
        let spark: String = s.spark.chars().rev().take(spark_w).collect::<String>().chars().rev().collect();
        out.push(trunc(&format!("cpu {spark}"), w));
    }
    if let Some((m, el)) = s.mem_min { out.push(trunc(&format!("mem avail min {:.1}% at +{}s", m, el / 1_000_000_000), w)); }
    if let Some((dev, rate, el)) = &s.disk_peak { out.push(trunc(&format!("disk write peak {:.1} MB/s ({dev}) at +{}s", rate, el / 1_000_000_000), w)); }
    if let Some((comm, d)) = &s.top_proc { out.push(trunc(&format!("top cpu: {comm} +{d:.0} ticks"), w)); }
    out.push(trunc("───", w));
    out.push(trunc(&format!("Detail ({})", if app.focus == Focus::Detail { "◉" } else { "○" }), w));
    if let Some(r) = app.selected_row() {
        for l in detail_lines(r).iter().skip(app.detail_scroll) {
            if out.len() >= h { break; }
            out.push(trunc(l, w));
        }
    } else {
        out.push(trunc("(no selection)", w));
    }
    out.truncate(h);
    while out.len() < h { out.push(trunc("", w)); }
    out
}

pub fn cmd_tui(path: &Path, session_want: Option<i64>, filter: &TimelineFilter) -> Result<(), Box<dyn std::error::Error>> {
    crate::install_signals();
    let conn = open_db_readonly(path)?;
    let loaded = load(&conn, session_want, filter)?;
    let _guard = RawGuard::enable()?;
    let mut app = App::new(loaded);
    let mut stdin = std::io::stdin();
    let mut last_render = Instant::now() - Duration::from_secs(2);
    loop {
        if STOP.load(Ordering::SeqCst) { break; }
        let (w, h) = term_size();
        if w < 40 || h < 10 {
            let mut so = std::io::stdout();
            let _ = write!(so, "\x1b[H\x1b[2JTerminal too small ({}x{}), need at least 40x10. Resize or press q.\x1b[K", w, h);
            let _ = so.flush();
            if poll_readable(200) {
                let mut buf = [0u8; 64];
                if let Ok(n) = stdin.read(&mut buf) {
                    if n == 0 || parse_keys(&buf[..n]).iter().any(|k| *k == Key::Char('q') || *k == Key::CtrlC || *k == Key::Esc) { break; }
                }
            }
            continue;
        }
        if last_render.elapsed() >= Duration::from_millis(200) {
            let frame = render(&mut app, w, h);
            let mut so = std::io::stdout();
            let _ = write!(so, "{frame}");
            let _ = so.flush();
            last_render = Instant::now();
        }
        let mut quit = false;
        if poll_readable(100) {
            let mut buf = [0u8; 4096];
            match stdin.read(&mut buf) {
                Ok(0) => break, // EOF (pty closed)
                Ok(n) => {
                    for k in parse_keys(&buf[..n]) {
                        if app.handle_key(k) { quit = true; break; }
                    }
                }
                Err(_) => break,
            }
        }
        if quit || STOP.load(Ordering::SeqCst) { break; }
        if app.auto_refresh && app.last_refresh.elapsed() >= Duration::from_secs(2) {
            app.reload(&conn, session_want, filter);
            last_render = Instant::now() - Duration::from_secs(2); // force render
        } else if app.status == "refresh requested" {
            app.reload(&conn, session_want, filter);
            last_render = Instant::now() - Duration::from_secs(2);
        }
        if last_render.elapsed() >= Duration::from_secs(1) {
            // clock tick: force one render per second
            last_render = Instant::now() - Duration::from_secs(2);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn mrow(elapsed: i64, name: &str, value: f64) -> TimelineRow {
        TimelineRow { elapsed, wall: elapsed, is_metric: true, name: name.into(), value: Some(value), quality: "ok".into(), labels: String::new(), source: String::new(), payload: String::new() }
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
    fn sparkline_scales() {
        let mut rows = Vec::new();
        // 3 one-second intervals: idle all, half busy, fully busy
        let data = [(0, 100.0, 100.0), (1, 110.0, 200.0), (2, 160.0, 300.0), (3, 210.0, 400.0)];
        for (sec, user, idle) in data {
            rows.push(mrow(sec * 1_000_000_000, "cpu.user_ticks", user));
            rows.push(mrow(sec * 1_000_000_000, "cpu.idle_ticks", idle));
        }
        let s = sparkline(&rows);
        assert_eq!(s, "▁▃▃", "got {s:?}"); // 9% -> ▁, 33% -> ▃, 33% -> ▃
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
    fn filter_matches() {
        let r = mrow(0, "cpu.user_ticks", 5.0);
        assert!(row_matches(&r, "CPU.USER", TypeMode::All));
        assert!(row_matches(&r, "", TypeMode::Metrics));
        assert!(!row_matches(&r, "", TypeMode::Events));
        assert!(!row_matches(&r, "mem", TypeMode::All));
    }
}
