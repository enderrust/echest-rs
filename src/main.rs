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

#[macro_use]
mod output;
mod analysis;
mod collect;
mod db;
mod events;
mod export;
mod freeze;
mod obs;
mod parse;
mod record;
mod report;
mod retention;
mod signal;
mod status;
mod time;
mod timeline;
mod upgrade;
mod watch;
#[cfg(feature = "tui")]
mod tui;

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::time::Duration;
use crate::db::default_db;
use crate::export::cmd_export;
use crate::freeze::cmd_freeze;
use crate::output::with_stdout;
use crate::record::cmd_record;
use crate::report::cmd_report;
use crate::retention::cmd_prune;
use crate::status::cmd_status;
use crate::timeline::{TimelineFilter, cmd_timeline};
use crate::watch::cmd_watch;

const USAGE: &str = "echest <record|status|timeline|report|freeze|prune|watch|export|upgrade> [options]  (no subcommand = record)\n  record  [--db PATH] [--seconds N] [--keep-sessions N] [--rotate-seconds N] [--max-db-mb N] [--no-journal]\n  status  [--db PATH] [--json] [--integrity]\n  timeline [--db PATH] [--session ID] [--limit N] [--json] [--since SEC] [--until SEC] [--metric NAME] [--kind NAME]\n  report  [--db PATH] [--session ID]\n  freeze  [--db PATH] [--session ID] [--gap-seconds N]\n  prune   [--db PATH] --keep-sessions N\n  watch   [--db PATH]\n  export  [--db PATH] [--session ID] [--out PATH]\n  upgrade [--db PATH]";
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
        "upgrade" => { validate_args(&args, &["db"]); upgrade::cmd_upgrade(&db) }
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
