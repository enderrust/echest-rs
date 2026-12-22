//! Shared helpers for integration tests (included via `mod common;`).
use std::process::{Child, Command, ExitStatus, Output};
use std::time::{Duration, Instant};

#[allow(dead_code)]
pub fn bin() -> &'static str { env!("CARGO_BIN_EXE_echest") }

/// Temp DB file path (cli.rs style), stale artifacts removed.
#[allow(dead_code)]
pub fn tmp(name: &str) -> String {
    let p = std::env::temp_dir().join(format!("echest-test-{}-{name}.db", std::process::id()));
    let _ = std::fs::remove_file(&p);
    let _ = std::fs::remove_file(p.with_extension("db-wal"));
    let _ = std::fs::remove_file(p.with_extension("db-shm"));
    p.to_string_lossy().into_owned()
}

/// Fresh temp directory + DB path inside it (stress.rs style).
#[allow(dead_code)]
pub fn tmpdb(name: &str) -> (String, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("echest-stress-{}-{name}", std::process::id()));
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

/// Spawned child that is always killed and reaped, also when the test panics.
#[allow(dead_code)]
pub struct ChildGuard(Option<Child>);
#[allow(dead_code)]
impl ChildGuard {
    pub fn new(child: Child) -> Self { Self(Some(child)) }
    pub fn id(&self) -> u32 { self.0.as_ref().map(|c| c.id()).unwrap_or(0) }
    pub fn child(&mut self) -> &mut Child { self.0.as_mut().expect("child already reaped") }
    pub fn kill(&mut self) { if let Some(c) = self.0.as_mut() { let _ = c.kill(); } }
    /// Reap the child; later kill/drop becomes a no-op.
    pub fn wait(&mut self) -> std::io::Result<ExitStatus> {
        match self.0.take() { Some(mut c) => c.wait(), None => panic!("child already reaped") }
    }
    pub fn wait_with_output(mut self) -> std::io::Result<Output> {
        self.0.take().expect("child already reaped").wait_with_output()
    }
}
impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() { let _ = c.kill(); let _ = c.wait(); }
    }
}

/// Poll `status --db` until the recorder has committed a session with
/// metrics>0 (or panic at `timeout`). Fixed sleeps race a slow start under
/// parallel test load; this waits exactly as long as needed.
#[allow(dead_code)]
pub fn wait_until_recording(db: &str, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(o) = Command::new(bin()).args(["status", "--db", db]).output() {
            let s = String::from_utf8_lossy(&o.stdout);
            let started = s.lines().filter(|l| l.starts_with("session=")).any(|l| {
                l.split("metrics=").nth(1).and_then(|v| v.split_whitespace().next()).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0) > 0
            });
            if started { return; }
        }
        assert!(Instant::now() < deadline, "recorder for {db} produced no metrics within {timeout:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
}
