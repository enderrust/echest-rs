use std::process::{Command, Stdio};
fn bin() -> &'static str { env!("CARGO_BIN_EXE_blackbox") }
fn tmp(name: &str) -> String {
    let p = std::env::temp_dir().join(format!("blackbox-test-{}-{name}.db", std::process::id()));
    let _ = std::fs::remove_file(&p);
    let _ = std::fs::remove_file(p.with_extension("db-wal"));
    let _ = std::fs::remove_file(p.with_extension("db-shm"));
    p.to_string_lossy().into_owned()
}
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
    assert!(r.contains("mem.available_bytes"), "{r}");
    let timeline = Command::new(bin()).args(["timeline", "--db", &db, "--limit", "20"]).output().unwrap();
    assert!(String::from_utf8_lossy(&timeline.stdout).contains("METRIC"), "timeline");
    let prune = Command::new(bin()).args(["prune", "--db", &db, "--keep-sessions", "0"]).output().unwrap();
    assert!(String::from_utf8_lossy(&prune.stdout).contains("pruned 1"), "prune");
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
