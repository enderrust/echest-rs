//! Stress tests: event bursts, process churn, storage failures, locks, rotation.
//! They run the real binary against a fake Hyprland socket, for seconds each.
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

mod common;
use common::{bin, run, tmpdb};
fn json_int(s: &str, key: &str) -> i64 {
    let at = s.find(key).expect(key);
    let rest = &s[at + key.len()..];
    let num: String = rest.chars().skip_while(|c| *c == ' ').take_while(|c| c.is_ascii_digit() || *c == '-').collect();
    num.parse().unwrap_or(0)
}
/// Sum every occurrence of `key` followed by an integer (per-session status fields).
fn json_int_sum(s: &str, key: &str) -> i64 {
    let mut rest = s;
    let mut total = 0;
    while let Some(at) = rest.find(key) {
        rest = &rest[at + key.len()..];
        let num: String = rest.chars().skip_while(|c| *c == ' ').take_while(|c| c.is_ascii_digit() || *c == '-').collect();
        total += num.parse::<i64>().unwrap_or(0);
    }
    total
}
/// Sum the `dropped_events=N` payloads of queue_overflow events.
fn sum_overflow_payloads(s: &str) -> i64 {
    let mut rest = s;
    let mut total = 0;
    while let Some(at) = rest.find("dropped_events=") {
        rest = &rest[at + "dropped_events=".len()..];
        let num: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        total += num.parse::<i64>().unwrap_or(0);
    }
    total
}
/// Count event rows of `kind` whose payload contains `needle`.
fn count_events(s: &str, kind: &str, needle: &str) -> usize {
    s.split("{\"elapsed_ns\"").skip(1)
        .filter(|e| e.contains(&format!("\"kind\":\"{kind}\"")) && e.contains(needle))
        .count()
}
/// Kill a wedged child instead of hanging the whole suite forever on a deadlock.
struct Watchdog { done: Arc<AtomicBool>, handle: Option<std::thread::JoinHandle<()>> }
impl Watchdog {
    fn new(pid: u32, secs: u64) -> Self {
        let done = Arc::new(AtomicBool::new(false));
        let flag = done.clone();
        let handle = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(secs);
            while Instant::now() < deadline {
                if flag.load(Ordering::SeqCst) { return; }
                std::thread::sleep(Duration::from_millis(100));
            }
            if !flag.load(Ordering::SeqCst) {
                unsafe { libc::kill(pid as i32, libc::SIGKILL); }
            }
        });
        Self { done, handle: Some(handle) }
    }
    fn disarm(mut self) {
        self.done.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() { let _ = h.join(); }
    }
}
impl Drop for Watchdog {
    fn drop(&mut self) {
        self.done.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() { let _ = h.join(); }
    }
}
fn output_with_timeout(cmd: &mut Command, secs: u64) -> std::process::Output {
    let child = cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().expect("spawn");
    let dog = Watchdog::new(child.id(), secs);
    let out = child.wait_with_output().expect("wait");
    dog.disarm();
    out
}
fn run_timeout(args: &[&str], secs: u64) -> (bool, String, String) {
    let mut cmd = Command::new(bin());
    cmd.args(args);
    let o = output_with_timeout(&mut cmd, secs);
    (o.status.success(), String::from_utf8_lossy(&o.stdout).into_owned(), String::from_utf8_lossy(&o.stderr).into_owned())
}

/// Fake Hyprland .socket2.sock blasting `n` events; real recorder connects to it.
#[test]
fn burst_accounting() {
    let n = 20_000i64;
    let (_db, dir) = tmpdb("burst");
    let runtime = dir.join("runtime");
    let sockdir = runtime.join("hypr").join("fakesig");
    std::fs::create_dir_all(&sockdir).unwrap();
    let sock = sockdir.join(".socket2.sock");
    let listener = UnixListener::bind(&sock).expect("bind fake hypr socket");
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut c) = conn else { continue };
            let mut buf = String::new();
            for i in 0..n { buf.push_str(&format!("workspace>>{i}\n")); }
            let _ = c.write_all(buf.as_bytes());
            let _ = c.flush();
            std::thread::sleep(std::time::Duration::from_secs(30)); // hold open; recorder exits first
        }
    });
    let mut cmd = Command::new(bin());
    cmd.args(["record", "--db", &_db, "--seconds", "7"])
        .env("XDG_RUNTIME_DIR", &runtime)
        .env("HYPRLAND_INSTANCE_SIGNATURE", "fakesig")
        // No journalctl: queue_overflow must then account for Hyprland alone.
        .env("PATH", "/nonexistent-echest-stress");
    let out = output_with_timeout(&mut cmd, 30);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    let (_, status, _) = run(&["status", "--db", &_db, "--json", "--integrity"]);
    assert!(status.contains("\"integrity_check\":\"ok\""), "{status}");
    let (_, timeline, _) = run(&["timeline", "--db", &_db, "--json", "--kind", "workspace", "--limit", "200000"]);
    let received = timeline.matches("\"source\":\"hyprland\"").count() as i64;
    let (_, overflows, _) = run(&["timeline", "--db", &_db, "--json", "--kind", "queue_overflow", "--limit", "200000"]);
    let dropped = sum_overflow_payloads(&overflows);
    assert!(received > 0, "no Hyprland event survived the burst: received={received}");
    // Every sent event is either persisted or counted in a queue_overflow row.
    assert_eq!(received + dropped, n, "accounting: received={received} dropped={dropped} sent={n}");
    eprintln!("burst: sent={n} received={received} dropped={dropped} overflow_events={}", overflows.matches("\"kind\":\"queue_overflow\"").count());
}

#[test]
fn process_churn() {
    let (db, dir) = tmpdb("churn");
    // Unique comm per run: copy sleep under a name only this test spawns.
    let comm = format!("ecst{}", std::process::id());
    let helper = dir.join(&comm);
    std::fs::copy("/bin/sleep", &helper).expect("copy sleep");
    std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut child = Command::new(bin())
        .args(["record", "--db", &db, "--seconds", "12"])
        .stdout(Stdio::null()).stderr(Stdio::null()).spawn().expect("record");
    let dog = Watchdog::new(child.id(), 30);
    // Wait for the baseline instead of sleeping: the process_snapshot event
    // proves the first scan ran, so the children below are arrivals. A fixed
    // 1s sleep races a slow CI start and baselines them silently (0 starts).
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let (_, tl, _) = run(&["timeline", "--db", &db, "--kind", "process_snapshot", "--json", "--limit", "5"]);
        if tl.contains("process_snapshot") { break; }
        assert!(std::time::Instant::now() < deadline, "recorder never baselined processes");
        std::thread::sleep(Duration::from_millis(100));
    }
    let spawned = 24;
    let needle = format!("comm={comm}");
    // Children outlive the wait below, and are killed+reaped on panic too.
    let mut kids: Vec<common::ChildGuard> = (0..spawned)
        .map(|_| common::ChildGuard::new(Command::new(&helper).arg("30").stdout(Stdio::null()).stderr(Stdio::null()).spawn().expect("churn child")))
        .collect();
    // Wait until the recorder actually observed them instead of assuming scan
    // timing: with 30s children every scan sees all of them, so the count is
    // deterministic once it reaches `spawned`.
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        let (_, tl, _) = run(&["timeline", "--db", &db, "--kind", "process_start", "--json", "--limit", "500000"]);
        let seen = tl.matches(&needle).count();
        if seen >= spawned { break; }
        assert!(std::time::Instant::now() < deadline, "recorder saw {seen}/{spawned} churn starts within 15s");
        std::thread::sleep(Duration::from_millis(100));
    }
    for k in kids.iter_mut() { k.kill(); }
    for k in kids.iter_mut() { let _ = k.wait(); }
    let status = child.wait().expect("wait recorder");
    dog.disarm();
    assert!(status.success(), "recorder must survive churn");
    let (_, status, _) = run(&["status", "--db", &db, "--json", "--integrity"]);
    assert!(status.contains("\"integrity_check\":\"ok\""), "{status}");
    let (_, timeline, _) = run(&["timeline", "--db", &db, "--json", "--limit", "500000"]);
    let starts = count_events(&timeline, "process_start", &needle);
    let exits = count_events(&timeline, "process_exit", &needle);
    assert_eq!(starts, spawned, "process_start for {comm}: got {starts}, spawned {spawned}");
    assert_eq!(exits, spawned, "process_exit for {comm}: got {exits}, spawned {spawned}");
    eprintln!("churn: spawned={spawned} starts={starts} exits={exits}");
}

#[test]
fn storage_failures_surface() {
    // Read-only parent dir: open must fail cleanly (nonzero exit, no panic).
    // Root ignores mode bits, so this check only proves anything as non-root.
    let (_db, dir) = tmpdb("ro");
    if unsafe { libc::geteuid() } != 0 {
        let ro = dir.join("ro");
        std::fs::create_dir_all(&ro).unwrap();
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o500)).unwrap();
        let bad = ro.join("sub").join("bb.db");
        let (ok, _stdout, stderr) = run_timeout(&["record", "--db", bad.to_string_lossy().as_ref(), "--seconds", "2"], 20);
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(!ok, "read-only storage must not report success");
        assert!(!stderr.contains("panic"), "no panic allowed: {stderr}");
        assert!(stderr.contains("error:"), "expected an error message: {stderr}");
        assert!(stderr.contains("Permission denied"), "expected permission denied, got: {stderr}");
    }

    // /dev/full simulates ENOSPC-class storage failure at open/write.
    let (ok2, _o2, stderr2) = run_timeout(&["record", "--db", "/dev/full", "--seconds", "2"], 20);
    assert!(!ok2, "/dev/full must not report success");
    assert!(!stderr2.contains("panic"), "no panic allowed: {stderr2}");
    assert!(stderr2.contains("error:"), "expected an error message: {stderr2}");
    assert!(
        stderr2.contains("Permission denied") || stderr2.contains("No space left")
            || stderr2.contains("disk I/O error") || stderr2.contains("database or disk is full"),
        "unexpected /dev/full error: {stderr2}"
    );
}

/// Disk-full mid-recording (file-size rlimit): writes fail as errors but
/// must back off instead of spamming every tick, count the dropped rows,
/// and still shut down in order. Whether the final session close fits in the
/// space left depends on how rows batched up, so both outcomes are checked:
/// exit 0 with the drops persisted, or a reported error with the session
/// left for the next recorder to reconcile.
#[test]
fn disk_full_backs_off() {
    let (db, _dir) = tmpdb("diskfull");
    // Pre-create schema + a finished session outside the limit: ulimit -f
    // must bite recording, not database creation.
    let (seed_ok, _seed_out, seed_err) = run_timeout(&["record", "--db", &db, "--seconds", "0"], 20);
    assert!(seed_ok, "seed record failed: {seed_err}");
    let pre = std::fs::metadata(&db).map(|m| m.len()).unwrap_or(0);
    assert!(pre > 0, "seed database missing");
    // bash counts -f in 1 KiB blocks on Linux. Just above the existing DB
    // leaves no room for a full session while the fresh WAL stays writable.
    let limit_kb = pre / 1024 + 16;
    let script = format!("ulimit -f {limit_kb}; exec '{}' record --db '{}' --seconds 8", bin(), db);
    let out = output_with_timeout(Command::new("bash").args(["-c", &script]), 40);
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(!stderr.contains("panic"), "{stderr}");
    let errors = stderr.matches("storage error").count();
    assert!(errors >= 1, "expected throttled storage errors, got {errors}: {stderr}");
    assert!(stderr.contains("backing off"), "storage errors must back off: {stderr}");
    let storage_dropped = json_int(&stdout, "storage_dropped=");
    assert!(stdout.contains("stopped session="), "shutdown summary missing: {stdout} {stderr}");
    assert!(storage_dropped > 0, "summary must count dropped rows: {stdout}");
    let closed = out.status.success();
    if !closed {
        assert_eq!(out.status.code(), Some(1), "a failed close must be a plain error exit: {stderr}");
        assert!(stderr.lines().any(|l| l.starts_with("error: ")), "a failed close must be reported: {stderr}");
        // With space available again, the next recorder closes the session.
        let (ok, recovered, err) = run_timeout(&["record", "--db", &db, "--seconds", "0"], 20);
        assert!(ok, "{err}");
        assert!(recovered.contains("recovered 1 interrupted session"), "{recovered}");
    }
    let (ok, status, serr) = run(&["status", "--db", &db, "--json", "--integrity"]);
    assert!(ok, "{status} {serr}");
    assert!(status.contains("\"integrity_check\":\"ok\""), "{status}");
    if !closed { return; } // the drop count could not be persisted
    // The dropped rows must be honestly recorded in the session, not just stdout.
    let dropped = json_int_sum(&status, "\"dropped_events\":");
    assert!(dropped > 0, "dropped_events must be visible in status: {status}");
    assert!(dropped >= storage_dropped, "status dropped={dropped} < stdout storage_dropped={storage_dropped}");
}

/// SIGKILL mid-run must leave a recoverable WAL: status reads it, and the
/// next recorder reconciles the interrupted session.
#[test]
fn sigkill_mid_run_recovers_wal() {
    let (db, _dir) = tmpdb("sigkill");
    let wal = format!("{db}-wal");
    let mut child = Command::new(bin())
        .args(["record", "--db", &db, "--seconds", "60"])
        .stdout(Stdio::null()).stderr(Stdio::null()).spawn().expect("record");
    let dog = Watchdog::new(child.id(), 30);
    std::thread::sleep(Duration::from_secs(3));
    let wal_before = std::fs::metadata(&wal).map(|m| m.len()).unwrap_or(0);
    assert!(wal_before > 0, "expected committed frames in the WAL while recording");
    unsafe { libc::kill(child.id() as i32, libc::SIGKILL); }
    let killed = child.wait().expect("wait killed recorder");
    dog.disarm();
    assert!(!killed.success(), "SIGKILL must not look like a clean exit");
    // Status sees rows that were only in the WAL (no graceful checkpoint).
    let (ok, status, serr) = run(&["status", "--db", &db, "--json", "--integrity"]);
    assert!(ok, "{status} {serr}");
    assert!(status.contains("\"integrity_check\":\"ok\""), "after SIGKILL: {status}");
    let rows = json_int_sum(&status, "\"metrics\":") + json_int_sum(&status, "\"events\":");
    assert!(rows > 0, "WAL-recovered rows missing from status: {status}");
    assert!(status.contains("\"ended_at_unix_ns\":null"), "killed session is still open: {status}");
    // The next writer holds the lock, so it may safely reconcile the open session.
    let (again_ok, _again_out, again_err) = run_timeout(&["record", "--db", &db, "--seconds", "1"], 20);
    assert!(again_ok, "recovery record failed: {again_err}");
    let (ok2, status2, serr2) = run(&["status", "--db", &db, "--json", "--integrity"]);
    assert!(ok2, "{status2} {serr2}");
    assert!(status2.contains("\"integrity_check\":\"ok\""), "{status2}");
    assert!(!status2.contains("\"ended_at_unix_ns\":null"), "interrupted session must be reconciled: {status2}");
}

/// Two recorders on one DB: the flock holder wins, the second is refused
/// instead of corrupting or interleaving sessions.
#[test]
fn second_recorder_rejected_by_flock() {
    let (db, _dir) = tmpdb("flock");
    let mut first = Command::new(bin())
        .args(["record", "--db", &db, "--seconds", "10"])
        .stdout(Stdio::null()).stderr(Stdio::null()).spawn().expect("first recorder");
    let dog = Watchdog::new(first.id(), 30);
    std::thread::sleep(Duration::from_secs(2));
    let out = output_with_timeout(Command::new(bin()).args(["record", "--db", &db, "--seconds", "1"]), 20);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "second recorder must be rejected");
    assert!(stderr.contains("another recorder is running"), "expected flock error, got: {stderr}");
    assert!(!stderr.contains("panic"), "{stderr}");
    // The first recorder is still healthy: SIGTERM shuts it down cleanly.
    unsafe { libc::kill(first.id() as i32, libc::SIGTERM); }
    let st = first.wait().expect("wait first recorder");
    dog.disarm();
    assert!(st.success(), "first recorder must shut down cleanly on SIGTERM");
    let (ok, status, serr) = run(&["status", "--db", &db, "--json", "--integrity"]);
    assert!(ok, "{status} {serr}");
    assert!(status.contains("\"integrity_check\":\"ok\""), "{status}");
}

/// Short rotations under a small size cap: many sessions, oldest pruned,
/// and db+wal left within the cap once the event load stops.
#[test]
fn rotation_size_cap_bounds_db() {
    let (db, dir) = tmpdb("rotatecap");
    let runtime = dir.join("runtime");
    let sockdir = runtime.join("hypr").join("rotsig");
    std::fs::create_dir_all(&sockdir).unwrap();
    let listener = UnixListener::bind(sockdir.join(".socket2.sock")).expect("bind fake hypr socket");
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut c) = conn else { continue };
            // ~2000 events/s with large payloads for 5s, then go quiet: each
            // 1s session stays under the cap, but the total crosses it.
            for round in 0..100 {
                let mut buf = String::new();
                for i in 0..100 {
                    buf.push_str(&format!("workspace>>{}{}\n", round * 100 + i, "x".repeat(180)));
                }
                if c.write_all(buf.as_bytes()).is_err() { break; }
                let _ = c.flush();
                std::thread::sleep(Duration::from_millis(50));
            }
            std::thread::sleep(Duration::from_secs(5));
        }
    });
    let cap_mb = 1u64;
    let cap = cap_mb * 1024 * 1024;
    let mut cmd = Command::new(bin());
    cmd.args(["record", "--db", &db, "--seconds", "8", "--rotate-seconds", "1", "--max-db-mb", "1"])
        .env("XDG_RUNTIME_DIR", &runtime)
        .env("HYPRLAND_INSTANCE_SIGNATURE", "rotsig");
    let out = output_with_timeout(&mut cmd, 90);
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(out.status.success(), "rotation run failed: {stderr}");
    assert!(!stderr.contains("panic"), "{stderr}");
    assert!(stdout.matches("session rotated").count() >= 2, "expected multiple rotations: {stdout}");
    assert!(stdout.contains("over size cap"), "size cap was never exercised: {stdout}");
    let (ok, status, serr) = run(&["status", "--db", &db, "--json", "--integrity"]);
    assert!(ok, "{status} {serr}");
    assert!(status.contains("\"integrity_check\":\"ok\""), "{status}");
    let sessions = status.matches("\"id\":").count();
    assert!(sessions >= 2, "expected multiple retained sessions, got {sessions}: {status}");
    let db_len = std::fs::metadata(&db).map(|m| m.len()).unwrap_or(0);
    let wal_len = std::fs::metadata(format!("{db}-wal")).map(|m| m.len()).unwrap_or(0);
    assert!(db_len + wal_len <= cap, "db+wal {} exceeds cap {} ({sessions} sessions)", db_len + wal_len, cap);
    eprintln!("rotate-cap: sessions={sessions} db+wal={} cap={cap}", db_len + wal_len);
}

/// Stale socket file after compositor restart: old instance dir remains on
/// disk (env signature still points at it) but only the new instance accepts.
/// Recorder must try candidates beyond the stale path, not loop on it forever.
#[test]
fn stale_socket_discovers_new_instance() {
    let (db, dir) = tmpdb("stale");
    let runtime = dir.join("runtime");
    let old_dir = runtime.join("hypr").join("oldsig");
    let new_dir = runtime.join("hypr").join("newsig");
    std::fs::create_dir_all(&old_dir).unwrap();
    std::fs::create_dir_all(&new_dir).unwrap();
    let old_sock = old_dir.join(".socket2.sock");
    let new_sock = new_dir.join(".socket2.sock");
    // Phase 1: accept, send, then close WITHOUT unlinking (stale socket file remains).
    let listener1 = UnixListener::bind(&old_sock).expect("bind old");
    std::thread::spawn(move || {
        if let Ok((mut c, _)) = listener1.accept() {
            let _ = c.write_all(b"workspace>>1\nworkspace>>2\n");
            let _ = c.flush();
        }
        // listener1 dropped here; socket file remains on disk
    });
    // Phase 2 (starts ~3s later): new instance under a different signature.
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(3));
        let listener2 = UnixListener::bind(&new_sock).expect("bind new");
        if let Ok((mut c, _)) = listener2.accept() {
            let _ = c.write_all(b"workspace>>101\nworkspace>>102\n");
            let _ = c.flush();
            std::thread::sleep(std::time::Duration::from_secs(30));
        }
    });
    let mut cmd = Command::new(bin());
    cmd.args(["record", "--db", &db, "--seconds", "10"])
        .env("XDG_RUNTIME_DIR", &runtime)
        .env("HYPRLAND_INSTANCE_SIGNATURE", "oldsig"); // stale env: the bug condition
    let out = output_with_timeout(&mut cmd, 30);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let (_, timeline, _) = run(&["timeline", "--db", &db, "--json", "--limit", "200000"]);
    assert!(timeline.contains("\"payload\":\"1\""), "pre-restart events lost");
    assert!(timeline.contains("\"payload\":\"101\""), "new instance never discovered (stale socket loop)");
    assert!(timeline.contains("\"payload\":\"102\""), "new instance events incomplete");
}

/// Compositor restart: server drops the connection, recorder must reconnect
/// (bounded backoff) and keep recording events from the new connection.
#[test]
fn compositor_restart_reconnects() {
    let (db, dir) = tmpdb("restart");
    let runtime = dir.join("runtime");
    let sockdir = runtime.join("hypr").join("fakesig2");
    std::fs::create_dir_all(&sockdir).unwrap();
    let listener = UnixListener::bind(sockdir.join(".socket2.sock")).expect("bind fake hypr socket");
    std::thread::spawn(move || {
        let mut generation = 0u32;
        for conn in listener.incoming() {
            let Ok(mut c) = conn else { continue };
            let base = generation * 100;
            let mut buf = String::new();
            for i in 0..5 { buf.push_str(&format!("workspace>>{}\n", base + i)); }
            let _ = c.write_all(buf.as_bytes());
            let _ = c.flush();
            generation += 1;
            if generation == 1 {
                drop(c); // compositor died: connection closes after first batch
                std::thread::sleep(std::time::Duration::from_millis(300));
            } else {
                std::thread::sleep(std::time::Duration::from_secs(30)); // hold second connection open
                let _ = c;
            }
        }
    });
    let mut cmd = Command::new(bin());
    cmd.args(["record", "--db", &db, "--seconds", "9"])
        .env("XDG_RUNTIME_DIR", &runtime)
        .env("HYPRLAND_INSTANCE_SIGNATURE", "fakesig2");
    let out = output_with_timeout(&mut cmd, 30);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let (_, timeline, _) = run(&["timeline", "--db", &db, "--json", "--limit", "200000"]);
    for marker in ["\"payload\":\"0\"", "\"payload\":\"4\"", "\"payload\":\"100\"", "\"payload\":\"104\""] {
        assert!(timeline.contains(marker), "missing {marker} (pre- or post-restart events lost)");
    }
    eprintln!("restart: workspace events={}", timeline.matches("\"kind\":\"workspace\"").count());
}

/// Another writer holds the database lock for seconds (retention VACUUMs a big
/// file like that). Sampling must go on meanwhile and nothing may be dropped.
#[test]
fn locked_database_neither_stalls_nor_drops() {
    let (db, _dir) = tmpdb("locked");
    let mut child = common::ChildGuard::new(Command::new(bin()).args(["record", "--db", &db, "--seconds", "12"])
        .stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().expect("record"));
    std::thread::sleep(Duration::from_secs(2));
    let other = rusqlite::Connection::open(&db).unwrap();
    other.busy_timeout(Duration::from_secs(5)).unwrap();
    other.execute_batch("BEGIN IMMEDIATE;").unwrap();
    std::thread::sleep(Duration::from_secs(7));
    other.execute_batch("COMMIT;").unwrap();
    assert!(child.wait().unwrap().success());
    let times: Vec<(i64, i64)> = other.prepare("SELECT elapsed_ns,wall_unix_ns FROM metrics WHERE metric='cpu.idle_ticks' ORDER BY elapsed_ns").unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(|r| r.unwrap()).collect();
    let gap = times.windows(2).map(|w| w[1].0 - w[0].0).max().unwrap() as f64 / 1e9;
    assert!(gap < 2.0, "sampling stalled for {gap:.1}s while the database was locked");
    let dropped: i64 = other.query_row("SELECT dropped_samples FROM sessions", [], |r| r.get(0)).unwrap();
    assert_eq!(dropped, 0, "samples must wait for the lock, not be thrown away");
    // Rows written late still carry the time they were taken.
    for w in times.windows(2) {
        let skew = ((w[1].1 - w[0].1) - (w[1].0 - w[0].0)).abs();
        assert!(skew < 500_000_000, "wall clock and elapsed disagree by {}ms", skew / 1_000_000);
    }
}

/// Rotation needs the write lock too: while someone else holds it, recording
/// goes on in the old session and the switch happens afterwards.
#[test]
fn rotation_waits_for_a_locked_database() {
    let (db, _dir) = tmpdb("lockedrotate");
    let mut child = common::ChildGuard::new(Command::new(bin()).args(["record", "--db", &db, "--seconds", "10", "--rotate-seconds", "3"])
        .stdout(Stdio::null()).stderr(Stdio::null()).spawn().expect("record"));
    std::thread::sleep(Duration::from_secs(2));
    let other = rusqlite::Connection::open(&db).unwrap();
    other.busy_timeout(Duration::from_secs(5)).unwrap();
    other.execute_batch("BEGIN IMMEDIATE;").unwrap();
    std::thread::sleep(Duration::from_secs(6));
    other.execute_batch("COMMIT;").unwrap();
    assert!(child.wait().unwrap().success(), "a lock during rotation must not end the recording");
    let (sessions, dropped): (i64, i64) = other.query_row("SELECT COUNT(*),SUM(dropped_samples) FROM sessions", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert!(sessions >= 2, "rotation must happen once the lock is gone");
    assert_eq!(dropped, 0);
}

/// A session that fills a quarter of the size cap is closed early, whatever
/// --rotate-seconds says.
#[test]
fn big_sessions_rotate_by_size() {
    let (db, dir) = tmpdb("rotatesize");
    let sockdir = dir.join("runtime").join("hypr").join("sig");
    std::fs::create_dir_all(&sockdir).unwrap();
    let listener = UnixListener::bind(sockdir.join(".socket2.sock")).expect("bind fake hypr socket");
    std::thread::spawn(move || {
        let Ok((mut c, _)) = listener.accept() else { return };
        // About 5000 events/s: past the 10k row minimum in a few seconds.
        for _ in 0..200 {
            if c.write_all("workspace>>1\n".repeat(250).as_bytes()).is_err() { return; }
            std::thread::sleep(Duration::from_millis(50));
        }
    });
    let mut cmd = Command::new(bin());
    cmd.args(["record", "--db", &db, "--seconds", "8", "--max-db-mb", "4"])
        .env("XDG_RUNTIME_DIR", dir.join("runtime")).env("HYPRLAND_INSTANCE_SIGNATURE", "sig");
    let out = output_with_timeout(&mut cmd, 40);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let (_, tl, _) = run(&["timeline", "--db", &db, "--session", "1", "--kind", "session_rotated"]);
    assert!(tl.contains("reason=size"), "{tl}{}", String::from_utf8_lossy(&out.stdout));
}
