//! Interactive terminal explorer (hand-rolled, std + libc only).
//! Shortcut: no ratatui/crossterm — ANSI escapes + termios raw mode via the
//! already-vendored libc. Upgrade only if this stops being enough.
//!
//! One thread: read keys, update `App`, let `build_lines` turn it into one
//! string per screen row, and `diff_frame` send the rows that changed. Rows are
//! held in memory (`Loaded`); `App::view` lists the ones that pass the filter,
//! and `selected`/`scroll` are positions in that view.

mod app;
mod data;
#[cfg(test)]
mod fixtures;
mod globe;
mod keys;
mod palette;
mod rows;
mod screen;
mod severity;
mod terminal;
mod theme;
mod widgets;

use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use rusqlite::Connection;
use crate::db::open_db_readonly;
use crate::timeline::TimelineFilter;
use app::App;
use data::load;
use keys::{InputParser, Key};
use screen::{build_lines, diff_frame};
use terminal::{RawGuard, poll_readable, read_stdin, term_size};

static STOP: &AtomicBool = &crate::signal::STOP;
/// Changes whenever another connection commits; None if it cannot be read.
fn data_version(conn: &Connection) -> Option<i64> { conn.query_row("PRAGMA data_version", [], |r| r.get(0)).ok() }
fn is_quit_key(k: &Key) -> bool { matches!(k, Key::Char('q') | Key::CtrlC | Key::Esc) }
/// The event loop: draw when something changed, then wait for input until the
/// next frame is due. Everything runs on this one thread.
pub fn cmd_tui(path: &Path, session_want: Option<i64>, filter: &TimelineFilter) -> Result<(), Box<dyn std::error::Error>> {
    crate::signal::install_signals();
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
