//! Shared helpers for integration tests (included via `mod common;`).
use std::process::Command;

#[allow(dead_code)]
pub fn bin() -> &'static str { env!("CARGO_BIN_EXE_blackbox") }

/// Temp DB file path (cli.rs style), stale artifacts removed.
#[allow(dead_code)]
pub fn tmp(name: &str) -> String {
    let p = std::env::temp_dir().join(format!("blackbox-test-{}-{name}.db", std::process::id()));
    let _ = std::fs::remove_file(&p);
    let _ = std::fs::remove_file(p.with_extension("db-wal"));
    let _ = std::fs::remove_file(p.with_extension("db-shm"));
    p.to_string_lossy().into_owned()
}

/// Fresh temp directory + DB path inside it (stress.rs style).
#[allow(dead_code)]
pub fn tmpdb(name: &str) -> (String, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("blackbox-stress-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("bb.db");
    (db.to_string_lossy().into_owned(), dir)
}

#[allow(dead_code)]
pub fn run(args: &[&str]) -> (bool, String, String) {
    let o = Command::new(bin()).args(args).output().expect("run");
    (o.status.success(), String::from_utf8_lossy(&o.stdout).into_owned(), String::from_utf8_lossy(&o.stderr).into_owned())
}
