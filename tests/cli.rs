//! End-to-end tests of every command, run against the real binary.
mod common;
use common::{bin, tmp, wait_until_recording, ChildGuard};
use std::process::{Command, Stdio};
#[test]
fn record_query_report_prune() {
    let db = tmp("main");
    let out = Command::new(bin()).args(["record", "--db", &db, "--seconds", "3"]).output().expect("run");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let status = Command::new(bin()).args(["status", "--db", &db, "--integrity"]).output().unwrap();
    let s = String::from_utf8_lossy(&status.stdout);
    assert!(s.contains("integrity_check=ok"), "{s}");
    // Closed sessions must still show their real per-type counts, not 0.
    assert!(s.lines().any(|l| l.contains("metrics=") && !l.contains("metrics=0 events=0")), "{s}");
    let report = Command::new(bin()).args(["report", "--db", &db]).output().unwrap();
    let r = String::from_utf8_lossy(&report.stdout);
    assert!(r.contains("cpu.user_ticks"), "{r}");
    assert!(r.contains("Derived CPU busy"), "{r}");
    // Derived sections only exist when their source samples do: a container
    // without disks or with unavailable memory must not fail the test.
    let (disk_r, disk_r_bad) = metric_counts(&r, "disk.read_bytes");
    let (disk_w, disk_w_bad) = metric_counts(&r, "disk.write_bytes");
    if real_disk_present() && ((disk_r > disk_r_bad && disk_r >= 2) || (disk_w > disk_w_bad && disk_w >= 2)) {
        assert!(r.contains("Peak disk rates"), "{r}");
    }
    let (mem_n, mem_bad) = metric_counts(&r, "mem.available_bytes");
    let (mem_total, _) = metric_counts(&r, "mem.total_bytes");
    if mem_n > mem_bad && mem_total > 0 {
        assert!(r.contains("memory available min=") && r.contains(" at +"), "{r}");
    }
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
fn timeline_limit_returns_elapsed_ordered_rows() {
    let db = tmp("timeline-order");
    let out = Command::new(bin()).args(["record", "--db", &db, "--seconds", "2"]).output().expect("run");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let t = Command::new(bin()).args(["timeline", "--db", &db, "--limit", "5"]).output().unwrap();
    assert!(t.status.success(), "{}", String::from_utf8_lossy(&t.stderr));
    let s = String::from_utf8_lossy(&t.stdout);
    let elapsed: Vec<f64> = s
        .lines()
        .filter(|l| l.starts_with('+'))
        .map(|l| l[1..].split('s').next().unwrap().trim().parse::<f64>().expect("elapsed field"))
        .collect();
    assert_eq!(elapsed.len(), 5, "expected 5 timeline rows, got: {s}");
    assert!(elapsed.windows(2).all(|w| w[0] <= w[1]), "timeline not ordered by elapsed: {elapsed:?}");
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
    let st = Command::new(bin()).args(["status", "--db", &db, "--json", "--integrity"]).output().unwrap();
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
    let status = Command::new(bin()).args(["status", "--db", &db, "--integrity"]).output().unwrap();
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
    let missing = Command::new(bin()).args(["status", "--db", &db, "--integrity"]).output().unwrap();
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
    let mut child = ChildGuard::new(Command::new(bin())
        .args(["record", "--db", &db, "--seconds", "20"])
        .stdout(Stdio::null()).stderr(Stdio::null()).spawn().expect("first recorder"));
    wait_until_recording(&db, std::time::Duration::from_secs(15));
    let second = Command::new(bin()).args(["record", "--db", &db, "--seconds", "1"]).output().unwrap();
    assert!(!second.status.success(), "second recorder must be rejected");
    assert!(String::from_utf8_lossy(&second.stderr).contains("another recorder"), "{}", String::from_utf8_lossy(&second.stderr));
    assert!(String::from_utf8_lossy(&second.stderr).contains("echest status"), "error must name a next step: {}", String::from_utf8_lossy(&second.stderr));
    child.kill();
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
    let rows = json_rows(&s);
    assert!(!rows.is_empty(), "window must contain cpu samples: {s}");
    for row in &rows {
        let ns = elapsed_ns(row);
        assert!((500_000_000..=1_500_000_000).contains(&ns), "row outside [0.5s,1.5s]: {row}");
        assert!(row.contains("\"type\":\"metric\"") && row.contains("\"metric\":\"cpu.user_ticks\""), "window must only return cpu.user_ticks metrics: {row}");
    }
    // --until alone: upper bound without --since.
    let t = Command::new(bin()).args(["timeline", "--db", &db, "--json", "--limit", "500", "--until", "1", "--metric", "cpu.user_ticks"]).output().unwrap();
    let s = String::from_utf8_lossy(&t.stdout);
    for row in &json_rows(&s) { assert!(elapsed_ns(row) <= 1_000_000_000, "--until 1 leaked a later row: {row}"); }
    // Inverted window matches nothing instead of silently swapping bounds.
    let t = Command::new(bin()).args(["timeline", "--db", &db, "--json", "--limit", "500", "--since", "3", "--until", "1"]).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&t.stdout).trim(), "[]");
    for bad in ["-1", "abc"] {
        let out = Command::new(bin()).args(["timeline", "--db", &db, "--since", bad]).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "--since {bad}: {}", String::from_utf8_lossy(&out.stderr));
    }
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
    // Default status runs no integrity pragma; --integrity opts into the full scan.
    let st = Command::new(bin()).args(["status", "--db", &db, "--json"]).output().unwrap();
    let s = String::from_utf8_lossy(&st.stdout);
    assert!(s.contains("\"integrity_mode\":\"skipped\"") && s.contains("\"integrity_check\":\"skipped\""), "{s}");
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
    let status = Command::new(bin()).args(["status", "--db", &db, "--integrity"]).output().unwrap();
    let s = String::from_utf8_lossy(&status.stdout);
    assert_eq!(s.matches("session=").count(), 2, "{s}"); // kept newest old (3) + new (4)
    assert!(s.contains("session=4") && s.contains("session=3"), "{s}");
    assert!(!s.contains("session=1 "), "{s}");
}
#[test]
fn live_status_reports_real_inserted_counts() {
    // An OPEN session must not report inserted=0 while samples are landing.
    let db = tmp("live-counters");
    let mut child = ChildGuard::new(Command::new(bin())
        .args(["record", "--db", &db, "--seconds", "15"])
        .stdout(Stdio::null()).stderr(Stdio::null()).spawn().expect("recorder"));
    wait_until_recording(&db, std::time::Duration::from_secs(15));
    let status = Command::new(bin()).args(["status", "--db", &db, "--integrity"]).output().unwrap();
    let s = String::from_utf8_lossy(&status.stdout).into_owned();
    child.kill();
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
    let status = Command::new(bin()).args(["status", "--db", &db, "--integrity"]).output().unwrap();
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
    let status = Command::new(bin()).args(["status", "--db", &db, "--integrity"]).output().unwrap();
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
    // Never clobber or truncate an existing --out, even on failure.
    std::fs::write(&out_path, b"do-not-touch").unwrap();
    let out = Command::new(bin()).args(["export", "--db", &db, "--session", "1", "--out", out_path.to_string_lossy().as_ref()]).output().unwrap();
    assert!(!out.status.success(), "export over an existing file must fail");
    assert_eq!(std::fs::read(&out_path).unwrap(), b"do-not-touch", "failed export must leave --out byte-identical");
    let _ = std::fs::remove_file(&out_path);
    // A nonexistent session is an error, not an empty export file.
    let out = Command::new(bin()).args(["export", "--db", &db, "--session", "999", "--out", out_path.to_string_lossy().as_ref()]).output().unwrap();
    assert!(!out.status.success(), "exporting a missing session must fail");
    assert!(String::from_utf8_lossy(&out.stderr).contains("not found"), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(!out_path.exists(), "failed export must not create --out");
    // Export a non-1 session and prove only that session survived.
    let out = Command::new(bin()).args(["export", "--db", &db, "--session", "2", "--out", out_path.to_string_lossy().as_ref()]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let status = Command::new(bin()).args(["status", "--db", out_path.to_string_lossy().as_ref(), "--integrity"]).output().unwrap();
    let s = String::from_utf8_lossy(&status.stdout).into_owned();
    assert!(s.contains("integrity_check=ok"), "{s}");
    assert_eq!(s.matches("session=").count(), 1, "export must contain one session: {s}");
    assert!(s.contains("session=2 "), "exported session must be 2: {s}");
    assert!(!s.contains("session=1 "), "session 1 must not leak into the export: {s}");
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
    let mut child = ChildGuard::new(Command::new(bin()).args(["record", "--db", &db, "--seconds", "15"])
        .stdout(Stdio::null()).stderr(Stdio::null()).spawn().expect("recorder"));
    wait_until_recording(&db, std::time::Duration::from_secs(15));
    let out = Command::new(bin()).args(["prune", "--db", &db, "--keep-sessions", "0"]).output().unwrap();
    child.kill();
    let _ = child.wait();
    assert!(!out.status.success(), "prune must refuse while a recorder runs");
    assert!(String::from_utf8_lossy(&out.stderr).contains("another recorder"), "{}", String::from_utf8_lossy(&out.stderr));
    // The recorded session survived the refused prune.
    let status = Command::new(bin()).args(["status", "--db", &db, "--integrity"]).output().unwrap();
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
fn freeze_reports_stall_after_sigstop() {
    // SIGSTOP the recorder: its sample cadence stalls exactly like a frozen
    // desktop, leaving a gap that `freeze` must find and attribute.
    let db = tmp("freeze");
    let mut guard = common::ChildGuard::new(Command::new(bin())
        .args(["record", "--db", &db, "--seconds", "8"])
        .stdout(Stdio::null()).stderr(Stdio::null()).spawn().expect("recorder"));
    common::wait_until_recording(&db, std::time::Duration::from_secs(10));
    std::thread::sleep(std::time::Duration::from_secs(2));
    let pid = guard.id().to_string();
    let _ = Command::new("kill").args(["-STOP", &pid]).status();
    std::thread::sleep(std::time::Duration::from_secs(2));
    let _ = Command::new("kill").args(["-CONT", &pid]).status();
    let _ = guard.wait();
    let out = Command::new(bin()).args(["freeze", "--db", &db, "--gap-seconds", "1"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let s = String::from_utf8_lossy(&out.stdout);
    assert!(s.contains("stall 1") && s.contains("lasted"), "freeze output: {s}");
    assert!(s.contains("likely:"), "{s}");
    assert!(s.contains("psi"), "PSI attribution expected: {s}");
}
#[test]
fn queries_work_while_recording() {
    let db = tmp("concurrent-read");
    let mut child = ChildGuard::new(Command::new(bin())
        .args(["record", "--db", &db, "--seconds", "15"])
        .stdout(Stdio::null()).stderr(Stdio::null()).spawn().expect("recorder"));
    wait_until_recording(&db, std::time::Duration::from_secs(15));
    for cmd in ["status", "timeline", "report"] {
        let out = Command::new(bin()).args([cmd, "--db", &db]).output().unwrap();
        assert!(out.status.success(), "{cmd} during recording: {}", String::from_utf8_lossy(&out.stderr));
    }
    child.kill();
    let _ = child.wait();
}

#[test]
fn sighup_shuts_down_gracefully() {
    let db = tmp("hup");
    let child = ChildGuard::new(Command::new(bin())
        .args(["record", "--db", &db, "--seconds", "30"])
        .stdout(Stdio::null()).stderr(Stdio::null()).spawn().expect("recorder"));
    wait_until_recording(&db, std::time::Duration::from_secs(15));
    let _ = Command::new("kill").args(["-HUP", &child.id().to_string()]).status();
    let out = child.wait_with_output().expect("wait");
    assert!(out.status.success(), "SIGHUP should flush and exit cleanly");
    let status = Command::new(bin()).args(["status", "--db", &db, "--integrity"]).output().unwrap();
    let s = String::from_utf8_lossy(&status.stdout);
    assert!(s.contains("integrity_check=ok"), "{s}");
    assert!(!s.contains("OPEN/interrupted"), "session must be closed, got: {s}");
}

#[test]
fn watch_renders_summary() {
    let db = tmp("watch");
    let out = Command::new(bin()).args(["record", "--db", &db, "--seconds", "2"]).output().expect("record");
    assert!(out.status.success());
    let mut child = ChildGuard::new(Command::new(bin())
        .args(["watch", "--db", &db])
        .stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().expect("watch"));
    // watch refreshes every 2s: ~5s guarantees at least two repaint frames.
    std::thread::sleep(std::time::Duration::from_secs(5));
    child.kill();
    let out = child.wait_with_output().expect("watch output");
    let s = String::from_utf8_lossy(&out.stdout);
    assert!(s.contains("Echest watch"), "{s}");
    assert!(s.contains("session=1"), "{s}");
    assert!(s.contains("cpu busy"), "{s}");
    // Repaint-in-place: every frame homes the cursor, but only the first
    // frame may fully clear the screen.
    let frames = s.matches("\x1b[H").count();
    assert!(frames >= 2, "watch must refresh at least twice in ~5s, got {frames}: {s}");
    assert_eq!(s.matches("\x1b[2J").count(), 1, "exactly one full clear (first frame): {s}");
    // Content refreshes: the per-frame timestamp changes, not just the cursor.
    let stamps: std::collections::HashSet<&str> = s.split("Echest watch — ").skip(1).filter_map(|t| t.split(" (Ctrl-C").next()).collect();
    assert!(stamps.len() >= 2, "watch content must refresh between frames: {stamps:?}");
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
    let db = data_dir.join("echest").join("echest.db");
    let mut child = ChildGuard::new(Command::new(bin())
        .env("XDG_DATA_HOME", &data_dir)
        .stdout(Stdio::null()).stderr(Stdio::null()).spawn().expect("bare recorder"));
    wait_until_recording(db.to_string_lossy().as_ref(), std::time::Duration::from_secs(15));
    child.kill();
    let _ = child.wait();
    assert!(db.exists(), "bare invocation must create the default DB at {}", db.display());
    let status = Command::new(bin()).args(["status", "--db", db.to_string_lossy().as_ref(), "--integrity"]).output().unwrap();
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
    let cmd = format!("stty rows 24 cols 100; exec {} tui --db {}", shq(bin()), shq(&db));
    let mut child = Command::new("script")
        .args(["-qec", &cmd, "/dev/null"])
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped())
        .spawn().expect("script");
    // Hard deadline: a stuck TUI must never hang the whole suite forever.
    let pid = child.id();
    let finished = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let done = finished.clone();
    std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while std::time::Instant::now() < deadline {
            if done.load(std::sync::atomic::Ordering::SeqCst) { return; }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        if !done.load(std::sync::atomic::Ordering::SeqCst) { libc_kill(pid as i32); }
    });
    let mut stdin = child.stdin.take().unwrap();
    std::thread::spawn(move || {
        let _ = stdin.write_all(b"jj");
        std::thread::sleep(std::time::Duration::from_millis(300));
        let _ = stdin.write_all(b"\x1b[<65;10;5M"); // SGR mouse wheel-down over timeline
        std::thread::sleep(std::time::Duration::from_millis(300));
        let _ = stdin.write_all(b"/cpu.user_ticks\r");
        std::thread::sleep(std::time::Duration::from_millis(400));
        let _ = stdin.write_all(b"\x1b"); // leave any mode before quitting
        std::thread::sleep(std::time::Duration::from_millis(150));
        let _ = stdin.write_all(b"q");
        let _ = stdin.flush();
    });
    let out = child.wait_with_output().expect("tui under script");
    finished.store(true, std::sync::atomic::Ordering::SeqCst);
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
    let mut child = ChildGuard::new(Command::new(bin())
        .args(["record", "--db", &db, "--seconds", "60"])
        .stdout(Stdio::null()).stderr(Stdio::null()).spawn().expect("spawn"));
    wait_until_recording(&db, std::time::Duration::from_secs(15));
    libc_kill(child.id() as i32);
    let _ = child.wait();
    let status = Command::new(bin()).args(["status", "--db", &db, "--integrity"]).output().unwrap();
    let s = String::from_utf8_lossy(&status.stdout);
    assert!(s.contains("integrity_check=ok"), "after SIGKILL: {s}");
    let line = s.lines().find(|l| l.starts_with("session=")).unwrap_or("");
    assert!(line.contains("OPEN/interrupted"), "killed session must stay OPEN until recovery: {s}");
    let metrics = line.split("metrics=").nth(1).and_then(|v| v.split_whitespace().next()).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
    assert!(metrics > 0, "killed session must have committed metrics: {s}");
    // The kernel released the lock and WAL survived: a new recorder recovers both.
    let again = Command::new(bin()).args(["record", "--db", &db, "--seconds", "1"]).output().unwrap();
    assert!(again.status.success(), "record after SIGKILL: {}", String::from_utf8_lossy(&again.stderr));
    let status = Command::new(bin()).args(["status", "--db", &db, "--integrity"]).output().unwrap();
    let s = String::from_utf8_lossy(&status.stdout);
    assert!(!s.contains("OPEN/interrupted"), "recovery must close the interrupted session: {s}");
}
/// Minimal kill without an extra crate: use /bin/kill.
fn libc_kill(pid: i32) {
    let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
}
/// POSIX shell single-quoting for values interpolated into `script -qec`.
fn shq(s: &str) -> String { format!("'{}'", s.replace('\'', "'\\''")) }
/// (samples, unavailable) for one metric from `report`'s collector-health lines.
fn metric_counts(report: &str, metric: &str) -> (u64, u64) {
    let prefix = format!("{metric}: samples=");
    report.lines().find_map(|l| l.strip_prefix(&prefix)).map(|rest| {
        let n = rest.split_whitespace().next().and_then(|v| v.parse().ok()).unwrap_or(0);
        let bad = rest.split("unavailable=").nth(1).and_then(|v| v.parse().ok()).unwrap_or(0);
        (n, bad)
    }).unwrap_or((0, 0))
}
/// True when /proc/diskstats exposes a non-loop/ram device the collector can use.
fn real_disk_present() -> bool {
    std::fs::read_to_string("/proc/diskstats").map(|s| s.lines().any(|l| {
        let f: Vec<&str> = l.split_whitespace().collect();
        f.len() >= 10 && !f[2].starts_with("loop") && !f[2].starts_with("ram")
    })).unwrap_or(false)
}
/// Split a timeline JSON array into row objects (no JSON crate needed).
fn json_rows(s: &str) -> Vec<String> {
    let t = s.trim();
    if t == "[]" { return Vec::new(); }
    t.strip_prefix("[{").and_then(|x| x.strip_suffix("}]")).unwrap_or(t).split("},{").map(|r| format!("{{{r}}}")).collect()
}
fn elapsed_ns(row: &str) -> i64 {
    row.split("\"elapsed_ns\":").nth(1).and_then(|v| v.split(|c: char| !c.is_ascii_digit()).next()).and_then(|v| v.parse().ok()).unwrap_or(-1)
}
#[test]
fn huge_seconds_records_without_a_deadline() {
    let db = tmp("hugeseconds");
    let mut child = common::ChildGuard::new(Command::new(bin()).args(["record", "--db", &db, "--seconds", "18446744073709551615"])
        .stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap());
    std::thread::sleep(std::time::Duration::from_secs(2));
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM); }
    assert!(child.wait().unwrap().success(), "must run until stopped, not panic on Instant overflow");
}
#[test]
fn non_utf8_paths_work() {
    use std::os::unix::ffi::OsStringExt;
    let mut raw = tmp("nonutf8").into_bytes();
    raw.extend(b"-\xff.db");
    let db = std::ffi::OsString::from_vec(raw.clone());
    raw.extend(b".export");
    let out_path = std::ffi::OsString::from_vec(raw);
    let _ = std::fs::remove_file(&out_path);
    let rec = Command::new(bin()).args(["record", "--seconds", "0", "--db"]).arg(&db).output().unwrap();
    assert!(rec.status.success(), "{}", String::from_utf8_lossy(&rec.stderr));
    assert!(std::path::Path::new(&db).exists(), "must record to the exact path given");
    let ex = Command::new(bin()).args(["export", "--db"]).arg(&db).arg("--out").arg(&out_path).output().unwrap();
    assert!(ex.status.success(), "{}", String::from_utf8_lossy(&ex.stderr));
    assert!(std::path::Path::new(&out_path).exists());
}
#[test]
fn huge_keep_sessions_keeps_everything_across_rotation() {
    let db = tmp("hugekeep");
    for _ in 0..2 {
        assert!(Command::new(bin()).args(["record", "--db", &db, "--seconds", "0"]).output().unwrap().status.success());
    }
    let max = i64::MAX.to_string();
    let out = Command::new(bin()).args(["record", "--db", &db, "--seconds", "3", "--rotate-seconds", "2", "--keep-sessions", &max]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stdout).contains("session rotated"));
    let status = Command::new(bin()).args(["status", "--db", &db]).output().unwrap();
    let s = String::from_utf8_lossy(&status.stdout);
    assert_eq!(s.matches("session=").count(), 4, "no session may be pruned: {s}");
}
#[test]
fn missing_session_or_database_is_an_error() {
    let db = tmp("missing");
    let p = Command::new(bin()).args(["prune", "--db", &db, "--keep-sessions", "1"]).output().unwrap();
    assert!(!p.status.success() && String::from_utf8_lossy(&p.stderr).contains("database not found"));
    assert!(!std::path::Path::new(&db).exists(), "prune must not create a database at a mistyped path");
    assert!(Command::new(bin()).args(["record", "--db", &db, "--seconds", "0"]).output().unwrap().status.success());
    for cmd in ["timeline", "report", "freeze"] {
        let o = Command::new(bin()).args([cmd, "--db", &db, "--session", "999"]).output().unwrap();
        assert!(!o.status.success(), "{cmd} must not pretend session 999 is empty");
        assert!(String::from_utf8_lossy(&o.stderr).contains("session 999 not found"), "{cmd}: {}", String::from_utf8_lossy(&o.stderr));
    }
    let max = i64::MAX.to_string();
    assert!(Command::new(bin()).args(["freeze", "--db", &db, "--gap-seconds", &max]).output().unwrap().status.success());
    assert_eq!(Command::new(bin()).args(["freeze", "--db", &db, "--gap-seconds", "0"]).output().unwrap().status.code(), Some(2));
}
#[test]
fn recorder_survives_losing_its_output() {
    // /dev/full fails every write; a closed pipe raises SIGPIPE.
    let db = tmp("fullout");
    let full = || Stdio::from(std::fs::OpenOptions::new().write(true).open("/dev/full").unwrap());
    let st = Command::new(bin()).args(["record", "--db", &db, "--seconds", "1"]).stdout(full()).stderr(full()).status().unwrap();
    assert!(st.success(), "a full log must not stop recording: {st}");
    let mut child = ChildGuard::new(Command::new(bin()).args(["record", "--db", &db, "--seconds", "3", "--rotate-seconds", "1"])
        .stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap());
    drop(child.child().stdout.take());
    let st = child.wait().unwrap();
    assert!(st.success(), "a closed stdout must not stop recording: {st}");
    // For a query the output is the result: failing to write it is an error.
    let st = Command::new(bin()).args(["report", "--db", &db]).stdout(full()).stderr(Stdio::null()).status().unwrap();
    assert_eq!(st.code(), Some(1), "report must fail cleanly, not panic");
}
#[test]
fn first_run_creates_a_private_directory() {
    use std::os::unix::fs::PermissionsExt;
    let home = std::env::temp_dir().join(format!("echest-test-{}-freshhome", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    let out = Command::new(bin()).args(["record", "--seconds", "0"]).env("HOME", &home).env_remove("XDG_DATA_HOME").output().unwrap();
    assert!(out.status.success());
    assert!(!String::from_utf8_lossy(&out.stderr).contains("accessible by other users"), "own directory must not need a warning");
    let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    let dir = home.join(".local/share/echest");
    assert_eq!(mode(&dir), 0o700);
    assert_eq!(mode(&dir.join("echest.db")), 0o600);
    let _ = std::fs::remove_dir_all(&home);
}
#[test]
fn no_journal_leaves_journalctl_alone() {
    // A fake journalctl that logs one line, so the result doesn't depend on the system.
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("echest-test-{}-fakejournal", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fake = dir.join("journalctl");
    std::fs::write(&fake, "#!/bin/sh\necho secret-line\nexec /bin/sleep 5\n").unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    for (flags, expected) in [(&[][..], true), (&["--no-journal"][..], false)] {
        let db = tmp(if expected { "journal-on" } else { "journal-off" });
        let out = Command::new(bin()).args(["record", "--db", &db, "--seconds", "2"]).args(flags).env("PATH", &dir).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let t = Command::new(bin()).args(["timeline", "--db", &db, "--kind", "journal"]).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&t.stdout).contains("secret-line"), expected, "{flags:?}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
/// A recorder started on a version 1 database converts it and carries on.
#[test]
fn recorder_upgrades_an_old_database() {
    let db = tmp("oldformat");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch("
        CREATE TABLE sessions(id INTEGER PRIMARY KEY, started_at_unix_ns INTEGER NOT NULL, ended_at_unix_ns INTEGER, schema_version INTEGER NOT NULL);
        CREATE TABLE metrics(id INTEGER PRIMARY KEY, session_id INTEGER NOT NULL, elapsed_ns INTEGER NOT NULL, wall_unix_ns INTEGER NOT NULL,
          metric TEXT NOT NULL, value REAL, unit TEXT NOT NULL DEFAULT '', quality TEXT NOT NULL DEFAULT 'ok', labels TEXT NOT NULL DEFAULT '');
        CREATE TABLE events(id INTEGER PRIMARY KEY, session_id INTEGER NOT NULL, elapsed_ns INTEGER NOT NULL, wall_unix_ns INTEGER NOT NULL,
          kind TEXT NOT NULL, source TEXT NOT NULL, payload TEXT NOT NULL DEFAULT '');
        INSERT INTO sessions VALUES(1,1000,2000,1);
        INSERT INTO metrics(session_id,elapsed_ns,wall_unix_ns,metric,value) VALUES(1,5,1005,'mem.total_bytes',77);
        PRAGMA user_version=1;").unwrap();
    drop(conn);
    let q = Command::new(bin()).args(["status", "--db", &db]).output().unwrap();
    assert!(!q.status.success() && String::from_utf8_lossy(&q.stderr).contains("echest upgrade"));
    let out = Command::new(bin()).args(["record", "--db", &db, "--seconds", "1"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let t = Command::new(bin()).args(["timeline", "--db", &db, "--session", "1"]).output().unwrap();
    assert!(String::from_utf8_lossy(&t.stdout).contains("mem.total_bytes=77"), "old readings must survive: {}", String::from_utf8_lossy(&t.stdout));
    let s = Command::new(bin()).args(["status", "--db", &db, "--integrity"]).output().unwrap();
    let s = String::from_utf8_lossy(&s.stdout);
    assert!(s.contains("integrity_check=ok") && s.contains("session=2"), "{s}");
}
