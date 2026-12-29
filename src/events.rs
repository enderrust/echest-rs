//! Event sources: Hyprland's socket and the system journal, one reader thread each.

use std::io::{BufRead, BufReader, Read};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};
use crate::obs::{Obs, ev};
use crate::signal::STOP;

/// "EVENT>>DATA" to (kind, payload), without window titles.
pub fn parse_hypr_line(line: &str) -> Option<(String, String)> {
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
/// Candidate event sockets, most-likely-live first: the env-signature path
/// (preferred session), then any other instance dirs newest-first. Trying
/// every candidate matters: after a compositor restart the old socket file
/// can linger on disk while only the new instance accepts connections - 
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
pub type EventMsg = (String, &'static str, String, Instant);
/// Hyprland event reader. Reconnects with backoff for as long as we record.
pub fn hypr_thread(tx: std::sync::mpsc::SyncSender<EventMsg>, dropped: std::sync::Arc<AtomicU64>) {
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
pub fn journal_thread(tx: std::sync::mpsc::SyncSender<EventMsg>, dropped: std::sync::Arc<AtomicU64>) {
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
/// Drain already-queued reader-thread events without blocking. Bounded:
/// under sustained producer load the channel may never be empty, and an
/// unbounded drain would starve the write/sleep step.
pub fn drain_events(rx: &Receiver<EventMsg>, origin: Instant) -> Vec<(i64, Obs)> {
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
