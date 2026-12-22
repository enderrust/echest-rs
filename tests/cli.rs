mod common;
use common::{bin, tmp};
use std::process::{Command, Stdio};
#[test]
fn record_query_report_prune() {
    let db = tmp("main");
    let out = Command::new(bin()).args(["record", "--db", &db, "--seconds", "3"]).output().expect("run");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let status = Command::new(bin()).args(["status", "--db", &db]).output().unwrap();
    let s = String::from_utf8_lossy(&status.stdout);
    assert!(s.contains("integrity_check=ok"), "{s}");
    assert!(s.contains("metrics="), "{s}");
    let report = Command::new(bin()).args(["report", "--db", &db]).output().unwrap();
    let r = String::from_utf8_lossy(&report.stdout);
    assert!(r.contains("cpu.user_ticks"), "{r}");
    assert!(r.contains("Derived CPU busy"), "{r}");
    assert!(r.contains("Peak disk rates"), "{r}");
    assert!(r.contains("memory available min=") && r.contains(" at +"), "{r}");
    assert!(r.contains("mem.available_bytes"), "{r}");
    let timeline = Command::new(bin()).args(["timeline", "--db", &db, "--limit", "20"]).output().unwrap();
    assert!(String::from_utf8_lossy(&timeline.stdout).contains("METRIC"), "timeline");
    let size_before = std::fs::metadata(&db).unwrap().len();
    let prune = Command::new(bin()).args(["prune", "--db", &db, "--keep-sessions", "0"]).output().unwrap();
    assert!(String::from_utf8_lossy(&prune.stdout).contains("pruned 1"), "prune");
    let size_after = std::fs::metadata(&db).unwrap().len();
    assert!(size_after < size_before, "VACUUM must return freed pages: {size_before} -> {size_after}");
}
#[test]
fn json_output_is_valid_shape() {
    let db = tmp("json");
    let out = Command::new(bin()).args(["record", "--db", &db, "--seconds", "2"]).output().expect("run");
    assert!(out.status.success());
    let t = Command::new(bin()).args(["timeline", "--db", &db, "--json", "--limit", "50"]).output().unwrap();
    let s = String::from_utf8_lossy(&t.stdout);
    assert!(s.starts_with("[{\"elapsed_ns\":"), "timeline json: {s}");
    assert!(s.contains("\"type\":\"metric\""), "{s}");
    assert!(s.trim_end().ends_with(']'), "{s}");
    let st = Command::new(bin()).args(["status", "--db", &db, "--json"]).output().unwrap();
    let s = String::from_utf8_lossy(&st.stdout);
    assert!(s.contains("\"integrity_check\":\"ok\""), "{s}");
    assert!(s.contains("\"sessions\":[{"), "{s}");
}
#[test]
fn prune_requires_keep_sessions() {
    let db = tmp("prune-guard");
    let out = Command::new(bin()).args(["record", "--db", &db, "--seconds", "2"]).output().expect("run");
    assert!(out.status.success());
    // Bare prune must refuse (usage exit 2), not delete everything.
    let bad = Command::new(bin()).args(["prune", "--db", &db]).output().unwrap();
    assert_eq!(bad.status.code(), Some(2), "{}", String::from_utf8_lossy(&bad.stderr));
    let bad2 = Command::new(bin()).args(["prune", "--db", &db, "--keep-sessions", "-1"]).output().unwrap();
    assert_eq!(bad2.status.code(), Some(2));
    let status = Command::new(bin()).args(["status", "--db", &db]).output().unwrap();
    assert!(String::from_utf8_lossy(&status.stdout).contains("session=1"), "session must survive");
}

#[test]
fn existing_dir_untouched_and_db_private() {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("echest-perms-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let db = dir.join("bb.db").to_string_lossy().into_owned();
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    // status is read-only now: missing DB is an error, never silently created.
    let missing = Command::new(bin()).args(["status", "--db", &db]).output().unwrap();
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("database not found"));
    assert!(!std::path::Path::new(&db).exists(), "read-only status must not create the DB");
    let out = Command::new(bin()).args(["record", "--db", &db, "--seconds", "1"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o755, "pre-existing dir must not be chmodded");
    assert_eq!(std::fs::metadata(&db).unwrap().permissions().mode() & 0o777, 0o600, "db file must be private");
}

#[test]
fn second_recorder_rejected() {
    let db = tmp("lock");
    let mut child = Command::new(bin())
        .args(["record", "--db", &db, "--seconds", "20"])
        .stdout(Stdio::null()).stderr(Stdio::null()).spawn().expect("first recorder");
    std::thread::sleep(std::time::Duration::from_secs(2));
    let second = Command::new(bin()).args(["record", "--db", &db, "--seconds", "1"]).output().unwrap();
    assert!(!second.status.success(), "second recorder must be rejected");
    assert!(String::from_utf8_lossy(&second.stderr).contains("another recorder"), "{}", String::from_utf8_lossy(&second.stderr));
    assert!(String::from_utf8_lossy(&second.stderr).contains("echest status"), "error must name a next step: {}", String::from_utf8_lossy(&second.stderr));
    let _ = child.kill();
    let _ = child.wait();
    // Lock is released by the kernel on exit: recording works again.
    let again = Command::new(bin()).args(["record", "--db", &db, "--seconds", "1"]).output().unwrap();
    assert!(again.status.success(), "{}", String::from_utf8_lossy(&again.stderr));
}

#[test]
fn timeline_filters_and_snapshot() {
    let db = tmp("filters");
    let out = Command::new(bin()).args(["record", "--db", &db, "--seconds", "4"]).output().expect("run");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    // metric filter: only that metric, no events
    let t = Command::new(bin()).args(["timeline", "--db", &db, "--json", "--limit", "500", "--metric", "mem.available_bytes"]).output().unwrap();
    let s = String::from_utf8_lossy(&t.stdout);
    assert!(s.contains("\"metric\":\"mem.available_bytes\""), "{s}");
    assert!(!s.contains("cpu.user_ticks"), "{s}");
    assert!(!s.contains("\"type\":\"event\""), "{s}");
    // window filter: nothing at/after 1000s, everything before 0.5s excluded from --since 0.5
    let t = Command::new(bin()).args(["timeline", "--db", &db, "--json", "--limit", "500", "--since", "1000"]).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&t.stdout).trim(), "[]");
    let t = Command::new(bin()).args(["timeline", "--db", &db, "--json", "--limit", "500", "--since", "0.5", "--until", "1.5", "--metric", "cpu.user_ticks"]).output().unwrap();
    let s = String::from_utf8_lossy(&t.stdout);
    assert!(s.contains("\"elapsed_ns\":"), "{s}");
    // kind filter + snapshot: exactly one process_snapshot, no t=0 start flood
    let t = Command::new(bin()).args(["timeline", "--db", &db, "--json", "--limit", "500000", "--kind", "process_snapshot"]).output().unwrap();
    let s = String::from_utf8_lossy(&t.stdout);
    assert_eq!(s.matches("process_snapshot").count(), 1, "{s}");
    assert!(s.contains("processes="), "{s}");
    let t = Command::new(bin()).args(["timeline", "--db", &db, "--json", "--limit", "500000"]).output().unwrap();
    let s = String::from_utf8_lossy(&t.stdout);
    let starts = s.matches("\"kind\":\"process_start\"").count();
    assert!(starts < 50, "snapshot flood back? process_start count={starts}");
    // type pseudo-kinds
    let t = Command::new(bin()).args(["timeline", "--db", &db, "--json", "--limit", "500", "--kind", "metric"]).output().unwrap();
    let s = String::from_utf8_lossy(&t.stdout);
    assert!(s.contains("\"type\":\"metric\"") && !s.contains("\"type\":\"event\""), "{s}");
    let t = Command::new(bin()).args(["timeline", "--db", &db, "--json", "--limit", "500", "--kind", "event"]).output().unwrap();
    let s = String::from_utf8_lossy(&t.stdout);
    assert!(s.contains("\"type\":\"event\"") && !s.contains("\"type\":\"metric\""), "{s}");
}

#[test]
fn timeline_truncation_and_integrity_modes() {
    let db = tmp("trunc-integrity");
    let out = Command::new(bin()).args(["record", "--db", &db, "--seconds", "2"]).output().unwrap();
    assert!(out.status.success());
    // A tiny limit over a multi-hundred-row session must say so on stderr.
    let t = Command::new(bin()).args(["timeline", "--db", &db, "--limit", "5"]).output().unwrap();
    assert!(t.status.success());
    assert!(String::from_utf8_lossy(&t.stderr).contains("truncated"), "stderr: {}", String::from_utf8_lossy(&t.stderr));
    assert_eq!(String::from_utf8_lossy(&t.stdout).lines().count(), 5);
    // Default status is a quick check; --integrity opts into the full scan.
    let st = Command::new(bin()).args(["status", "--db", &db, "--json"]).output().unwrap();
    let s = String::from_utf8_lossy(&st.stdout);
    assert!(s.contains("\"integrity_mode\":\"quick\""), "{s}");
    let st = Command::new(bin()).args(["status", "--db", &db, "--json", "--integrity"]).output().unwrap();
    let s = String::from_utf8_lossy(&st.stdout);
    assert!(s.contains("\"integrity_mode\":\"full\"") && s.contains("\"integrity_check\":\"ok\""), "{s}");
}
#[test]
fn record_auto_retention_prunes_old_sessions() {
    let db = tmp("retention");
    for _ in 0..3 {
        let out = Command::new(bin()).args(["record", "--db", &db, "--seconds", "1"]).output().expect("run");
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    }
    let out = Command::new(bin()).args(["record", "--db", &db, "--seconds", "1", "--keep-sessions", "1"]).output().unwrap();
    let s = String::from_utf8_lossy(&out.stdout);
    assert!(s.contains("retention: pruned 2 old sessions"), "{s}");
    let status = Command::new(bin()).args(["status", "--db", &db]).output().unwrap();
    let s = String::from_utf8_lossy(&status.stdout);
    assert_eq!(s.matches("session=").count(), 2, "{s}"); // kept newest old (3) + new (4)
    assert!(s.contains("session=4") && s.contains("session=3"), "{s}");
    assert!(!s.contains("session=1 "), "{s}");
}
#[test]
fn live_status_reports_real_inserted_counts() {
    // An OPEN session must not report inserted=0 while samples are landing.
    let db = tmp("live-counters");
    let mut child = Command::new(bin())
        .args(["record", "--db", &db, "--seconds", "15"])
        .stdout(Stdio::null()).stderr(Stdio::null()).spawn().expect("recorder");
    std::thread::sleep(std::time::Duration::from_secs(3));
    let status = Command::new(bin()).args(["status", "--db", &db]).output().unwrap();
    let s = String::from_utf8_lossy(&status.stdout).into_owned();
    let _ = child.kill();
    let _ = child.wait();
    let inserted: i64 = s.split("inserted=").nth(1).and_then(|v| v.split_whitespace().next()).and_then(|v| v.parse().ok()).unwrap_or(0);
    assert!(s.contains("OPEN/interrupted"), "session should still be open: {s}");
    assert!(inserted > 0, "live inserted count must be > 0: {s}");
}
#[test]
fn rotation_and_size_cap_bound_growth() {
    // Sessions rotate inside one process; the size cap prunes oldest first.
    let db = tmp("rotate");
    let out = Command::new(bin()).args(["record", "--db", &db, "--seconds", "5", "--rotate-seconds", "2"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let s = String::from_utf8_lossy(&out.stdout);
    assert!(s.contains("session rotated"), "{s}");
    let status = Command::new(bin()).args(["status", "--db", &db]).output().unwrap();
    let s = String::from_utf8_lossy(&status.stdout).into_owned();
    assert!(s.matches("session=").count() >= 2, "rotation must create multiple sessions: {s}");
    let first = s.lines().find(|l| l.starts_with("session=1 ")).unwrap_or("");
    assert!(!first.is_empty() && !first.contains("OPEN/interrupted"), "rotated first session must be closed: {first}");
    // Size cap 0 keeps only the newest prior session before recording.
    let db2 = tmp("sizecap");
    for _ in 0..3 {
        let out = Command::new(bin()).args(["record", "--db", &db2, "--seconds", "1"]).output().unwrap();
        assert!(out.status.success());
    }
    let out = Command::new(bin()).args(["record", "--db", &db2, "--seconds", "1", "--max-db-mb", "0"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stdout).contains("over size cap"), "record stdout: {}", String::from_utf8_lossy(&out.stdout));
    let status = Command::new(bin()).args(["status", "--db", &db2]).output().unwrap();
    let s = String::from_utf8_lossy(&status.stdout).into_owned();
    assert_eq!(s.matches("session=").count(), 2, "cap 0 keeps newest prior + new session: {s}");
}
#[test]
fn journal_unavailable_still_records() {
    // No journalctl on PATH (or no journal): the follower backs off, core
    // recording is unaffected.
    let db = tmp("nojournal");
    let out = Command::new(bin()).env("PATH", "/nonexistent-echest-test").args(["record", "--db", &db, "--seconds", "2"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let status = Command::new(bin()).args(["status", "--db", &db]).output().unwrap();
    assert!(String::from_utf8_lossy(&status.stdout).contains("metrics="));
}
#[test]
fn export_writes_single_session_file() {
    let db = tmp("export-src");
    for _ in 0..2 {
        let out = Command::new(bin()).args(["record", "--db", &db, "--seconds", "1"]).output().unwrap();
        assert!(out.status.success());
    }
    let out_path = std::env::temp_dir().join(format!("echest-export-test-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&out_path);
    let out = Command::new(bin()).args(["export", "--db", &db, "--session", "1", "--out", out_path.to_string_lossy().as_ref()]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let status = Command::new(bin()).args(["status", "--db", out_path.to_string_lossy().as_ref()]).output().unwrap();
    let s = String::from_utf8_lossy(&status.stdout).into_owned();
    assert_eq!(s.matches("session=").count(), 1, "export must contain one session: {s}");
    assert!(s.contains("session=1 "), "{s}");
    let _ = std::fs::remove_file(&out_path);
}
#[test]
fn flag_is_never_swallowed_as_value() {
    // `--db --seconds` used to record indefinitely into a DB named "--seconds".
    for args in [vec!["record", "--db", "--seconds"], vec!["timeline", "--metric", "--json"]] {
        let out = Command::new(bin()).args(&args).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("requires a value"), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }
    assert!(!std::path::Path::new("--seconds").exists(), "must not create a DB named like a flag");
}
#[test]
fn prune_refused_while_recording() {
    let db = tmp("prune-locked");
    let mut child = Command::new(bin()).args(["record", "--db", &db, "--seconds", "15"])
        .stdout(Stdio::null()).stderr(Stdio::null()).spawn().expect("recorder");
    std::thread::sleep(std::time::Duration::from_secs(2));
    let out = Command::new(bin()).args(["prune", "--db", &db, "--keep-sessions", "0"]).output().unwrap();
    let _ = child.kill();
    let _ = child.wait();
    assert!(!out.status.success(), "prune must refuse while a recorder runs");
    assert!(String::from_utf8_lossy(&out.stderr).contains("another recorder"), "{}", String::from_utf8_lossy(&out.stderr));
    // The recorded session survived the refused prune.
    let status = Command::new(bin()).args(["status", "--db", &db]).output().unwrap();
    assert!(String::from_utf8_lossy(&status.stdout).contains("metrics="));
}
#[test]
fn export_is_single_file_and_leaves_wal_mode() {
    let db = tmp("export-single");
    for _ in 0..2 {
        let out = Command::new(bin()).args(["record", "--db", &db, "--seconds", "1"]).output().unwrap();
        assert!(out.status.success());
    }
    let out_path = std::env::temp_dir().join(format!("echest-export-single-{}.db", std::process::id()));
    for suffix in ["", "-wal", "-shm"] { let _ = std::fs::remove_file(format!("{}{suffix}", out_path.display())); }
    let out = Command::new(bin()).args(["export", "--session", "1", "--db", &db, "--out", out_path.to_string_lossy().as_ref()]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    for suffix in ["-wal", "-shm"] {
        assert!(!std::path::Path::new(&format!("{}{suffix}", out_path.display())).exists(), "export must not leave a {suffix} sidecar");
    }
    let status = Command::new(bin()).args(["status", "--db", out_path.to_string_lossy().as_ref()]).output().unwrap();
    let s = String::from_utf8_lossy(&status.stdout).into_owned();
    assert!(s.contains("session=1 ") && s.matches("session=").count() == 1, "{s}");
    let _ = std::fs::remove_file(&out_path);
}
#[test]
fn missing_home_and_db_is_an_error() {
    // No HOME/XDG_DATA_HOME and no --db: must not record into the CWD.
    let out = Command::new(bin()).args(["status"]).env_remove("HOME").env_remove("XDG_DATA_HOME").current_dir(std::env::temp_dir()).output().unwrap();
    assert_eq!(out.status.code(), Some(2), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stderr).contains("HOME is unset"), "{}", String::from_utf8_lossy(&out.stderr));
}
#[test]
fn queries_work_while_recording() {
    let db = tmp("concurrent-read");
    let mut child = Command::new(bin())
        .args(["record", "--db", &db, "--seconds", "15"])
        .stdout(Stdio::null()).stderr(Stdio::null()).spawn().expect("recorder");
    std::thread::sleep(std::time::Duration::from_secs(3));
    for cmd in ["status", "timeline", "report"] {
        let out = Command::new(bin()).args([cmd, "--db", &db]).output().unwrap();
        assert!(out.status.success(), "{cmd} during recording: {}", String::from_utf8_lossy(&out.stderr));
    }
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn sighup_shuts_down_gracefully() {
    let db = tmp("hup");
    let child = Command::new(bin())
        .args(["record", "--db", &db, "--seconds", "30"])
        .stdout(Stdio::null()).stderr(Stdio::null()).spawn().expect("recorder");
    std::thread::sleep(std::time::Duration::from_secs(2));
    let _ = Command::new("kill").args(["-HUP", &child.id().to_string()]).status();
    let out = child.wait_with_output().expect("wait");
    assert!(out.status.success(), "SIGHUP should flush and exit cleanly");
    let status = Command::new(bin()).args(["status", "--db", &db]).output().unwrap();
    let s = String::from_utf8_lossy(&status.stdout);
    assert!(s.contains("integrity_check=ok"), "{s}");
    assert!(!s.contains("OPEN/interrupted"), "session must be closed, got: {s}");
}

#[test]
fn watch_renders_summary() {
    let db = tmp("watch");
    let out = Command::new(bin()).args(["record", "--db", &db, "--seconds", "2"]).output().expect("record");
    assert!(out.status.success());
    let mut child = Command::new(bin())
        .args(["watch", "--db", &db])
        .stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().expect("watch");
    std::thread::sleep(std::time::Duration::from_secs(2));
    let _ = child.kill();
    let out = child.wait_with_output().expect("watch output");
    let s = String::from_utf8_lossy(&out.stdout);
    assert!(s.contains("Echest watch"), "{s}");
    assert!(s.contains("session=1"), "{s}");
    assert!(s.contains("cpu busy"), "{s}");
    // Repaint-in-place: a full clear may appear at most once (first frame),
    // never on every refresh.
    assert!(s.matches("\x1b[2J").count() <= 1, "watch must not full-clear every frame");
}

#[test]
fn help_everywhere_and_unknown_flags_rejected() {
    // --help after a subcommand: usage on stdout, exit 0, no recording, no DB created.
    let db = tmp("help-never-created");
    for args in [
        vec!["record", "--help", "--db", &db],
        vec!["timeline", "-h"],
        vec!["--help"],
        vec!["help"],
    ] {
        let out = Command::new(bin()).args(&args).output().unwrap();
        assert!(out.status.success(), "{args:?} -> {}", String::from_utf8_lossy(&out.stderr));
        assert!(String::from_utf8_lossy(&out.stdout).contains("record  [--db"), "{args:?}");
    }
    assert!(!std::path::Path::new(&db).exists(), "record --help must not start recording");
    // Unknown flag / typo / stray positional: usage error exit 2, nothing runs.
    for args in [
        vec!["record", "--second", "5", "--db", &db],
        vec!["record", "--bogus"],
        vec!["status", "--bogus"],
        vec!["report", "positional"],
        vec!["prune", "--keep-sessions=1", "--json"],
    ] {
        let out = Command::new(bin()).args(&args).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?} should be a usage error");
    }
    assert!(!std::path::Path::new(&db).exists(), "rejected invocations must not create the DB");
    // Errors name the offending flag instead of dumping bare usage.
    let bad = Command::new(bin()).args(["record", "--second", "5"]).output().unwrap();
    let e = String::from_utf8_lossy(&bad.stderr);
    assert!(e.contains("unknown flag --second"), "stderr must name the flag: {e}");
    let bad = Command::new(bin()).args(["frobnicate"]).output().unwrap();
    assert!(String::from_utf8_lossy(&bad.stderr).contains("unknown command frobnicate"), "stderr must name the command");
    // --flag=value form works.
    let out = Command::new(bin()).args(["record", &format!("--db={db}"), "--seconds=1"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(std::path::Path::new(&db).exists());
}

#[test]
fn bare_invocation_records() {
    // Flags only (no subcommand) defaults to record.
    let db = tmp("bare-flags");
    let out = Command::new(bin()).args(["--db", &db, "--seconds", "1"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(std::path::Path::new(&db).exists(), "flag-only invocation must record");
    // Truly bare `echest` (autostart-style) also records to the default DB.
    let data_dir = std::env::temp_dir().join(format!("echest-test-{}-bare-default", std::process::id()));
    let _ = std::fs::remove_dir_all(&data_dir);
    let mut child = Command::new(bin())
        .env("XDG_DATA_HOME", &data_dir)
        .stdout(Stdio::null()).stderr(Stdio::null()).spawn().expect("bare recorder");
    std::thread::sleep(std::time::Duration::from_secs(2));
    let _ = child.kill();
    let _ = child.wait();
    let db = data_dir.join("echest").join("echest.db");
    assert!(db.exists(), "bare invocation must create the default DB at {}", db.display());
    let status = Command::new(bin()).args(["status", "--db", db.to_string_lossy().as_ref()]).output().unwrap();
    let s = String::from_utf8_lossy(&status.stdout);
    assert!(s.contains("integrity_check=ok") && s.contains("metrics="), "{s}");
}
#[test]
fn tui_pty_smoke() {
    use std::io::Write;
    let db = tmp("tui");
    let out = Command::new(bin()).args(["record", "--db", &db, "--seconds", "2"]).output().expect("record");
    assert!(out.status.success());
    // Drive the TUI inside a pty (script(1)): move down twice, filter to
    // cpu.user_ticks, then quit. stty pins a sane size for the pty.
    let cmd = format!("stty rows 24 cols 100; exec {bin} tui --db {db}", bin = bin());
    let mut child = Command::new("script")
        .args(["-qec", &cmd, "/dev/null"])
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped())
        .spawn().expect("script");
    let mut stdin = child.stdin.take().unwrap();
    std::thread::spawn(move || {
        let _ = stdin.write_all(b"jj");
        std::thread::sleep(std::time::Duration::from_millis(300));
        let _ = stdin.write_all(b"\x1b[<65;10;5M"); // SGR mouse wheel-down over timeline
        std::thread::sleep(std::time::Duration::from_millis(300));
        let _ = stdin.write_all(b"/cpu.user_ticks\r");
        std::thread::sleep(std::time::Duration::from_millis(400));
        let _ = stdin.write_all(b"q");
        let _ = stdin.flush();
    });
    let out = child.wait_with_output().expect("tui under script");
    let raw = String::from_utf8_lossy(&out.stdout);
    // Strip ANSI escapes so text assertions survive gradient/color codes.
    let mut s = String::new();
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            for c2 in chars.by_ref() { if c2.is_ascii_alphabetic() || c2 == '~' { break; } }
        } else { s.push(c); }
    }
    assert!(s.contains("ECHEST"), "no TUI frame rendered:\n{s}");
    assert!(s.contains("Timeline"), "{s}");
    assert!(s.contains("Summary"), "{s}");
    assert!(s.contains("cpu.user_ticks"), "{s}");
}

#[test]
fn kill9_recovers() {
    let db = tmp("kill9");
    let mut child = Command::new(bin())
        .args(["record", "--db", &db, "--seconds", "60"])
        .stdout(Stdio::null()).stderr(Stdio::null()).spawn().expect("spawn");
    std::thread::sleep(std::time::Duration::from_secs(3));
    let pid = child.id() as i32;
    libc_kill(pid);
    let _ = child.wait();
    let status = Command::new(bin()).args(["status", "--db", &db]).output().unwrap();
    let s = String::from_utf8_lossy(&status.stdout);
    assert!(s.contains("integrity_check=ok"), "after SIGKILL: {s}");
    assert!(s.contains("OPEN/interrupted") || s.contains("end="), "{s}");
}
// minimal kill without extra crate in test: use /bin/kill
fn libc_kill(pid: i32) {
    let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
}
