//! Phase 7 stress tests: event burst, process churn, storage failure surfacing.
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::process::{Command, Stdio};

mod common;
use common::{bin, run, tmpdb};
fn json_int(s: &str, key: &str) -> i64 {
    let at = s.find(key).expect(key);
    let rest = &s[at + key.len()..];
    let num: String = rest.chars().skip_while(|c| *c == ' ').take_while(|c| c.is_ascii_digit() || *c == '-').collect();
    num.parse().unwrap_or(0)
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
    let out = Command::new(bin())
        .args(["record", "--db", &_db, "--seconds", "7"])
        .env("XDG_RUNTIME_DIR", &runtime)
        .env("HYPRLAND_INSTANCE_SIGNATURE", "fakesig")
        .stdout(Stdio::piped()).stderr(Stdio::piped()).output().expect("record");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    let (_, status, _) = run(&["status", "--db", &_db, "--json"]);
    assert!(status.contains("\"integrity_check\":\"ok\""), "{status}");
    let dropped = json_int(&status, "\"dropped_events\":");
    let (_, timeline, _) = run(&["timeline", "--db", &_db, "--json", "--limit", "200000"]);
    let received = timeline.matches("\"source\":\"hyprland\"").count() as i64;
    // Every sent event is either persisted or counted as dropped. No silent loss.
    assert!(received + dropped >= n - 5, "accounting: received={received} dropped={dropped} sent={n}");
    eprintln!("burst: sent={n} received={received} dropped={dropped} overflow_event={}", timeline.contains("queue_overflow"));
}

#[test]
fn process_churn() {
    let (db, _dir) = tmpdb("churn");
    let child = Command::new(bin())
        .args(["record", "--db", &db, "--seconds", "6"])
        .stdout(Stdio::null()).stderr(Stdio::null()).spawn().expect("record");
    // Churn: processes living ~3s cross a 2s proc scan, then exit (sub-scan-lifetime
    // processes are mostly never sampled — a documented sampling limit, not a bug).
    let churn = Command::new("bash").args(["-c", "for i in $(seq 1 400); do /bin/true; done; for i in $(seq 1 80); do sleep 3 & done; wait"])
        .stdout(Stdio::null()).stderr(Stdio::null()).spawn().expect("churn");
    let _ = churn.wait_with_output();
    let out = child.wait_with_output().expect("wait");
    assert!(out.status.success(), "recorder must survive churn");
    let (_, status, _) = run(&["status", "--db", &db, "--json"]);
    assert!(status.contains("\"integrity_check\":\"ok\""), "{status}");
    let (_, timeline, _) = run(&["timeline", "--db", &db, "--json", "--limit", "500000"]);
    let exits = timeline.matches("\"kind\":\"process_exit\"").count();
    let starts = timeline.matches("\"kind\":\"process_start\"").count();
    assert!(exits > 50, "expected many process_exit events, got exits={exits} starts={starts}");
    eprintln!("churn: starts={starts} exits={exits}");
}

#[test]
fn storage_failures_surface() {
    // Read-only parent dir: open must fail cleanly (nonzero exit, no panic).
    let (_db, dir) = tmpdb("ro");
    let ro = dir.join("ro");
    std::fs::create_dir_all(&ro).unwrap();
    std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o500)).unwrap();
    let bad = ro.join("sub").join("bb.db");
    let (ok, _stdout, stderr) = run(&["record", "--db", bad.to_string_lossy().as_ref(), "--seconds", "2"]);
    std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(!ok, "read-only storage must not report success");
    assert!(!stderr.contains("panic"), "no panic allowed: {stderr}");

    // /dev/full simulates ENOSPC-class storage failure at open/write.
    let (ok2, _o2, stderr2) = run(&["record", "--db", "/dev/full", "--seconds", "2"]);
    assert!(!ok2, "/dev/full must not report success");
    assert!(!stderr2.contains("panic"), "no panic allowed: {stderr2}");
}

/// Disk-full mid-recording (file-size rlimit): writes fail as errors but
/// must back off instead of spamming every tick, count the dropped rows,
/// and still shut down cleanly.
#[test]
fn disk_full_backs_off() {
    let (db, _dir) = tmpdb("diskfull");
    let out = Command::new("bash")
        .args(["-c", &format!("ulimit -f 64; exec {} record --db {db} --seconds 8", bin())])
        .output().expect("run under ulimit");
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let errors = stderr.matches("storage error").count();
    assert!((1..=6).contains(&errors), "expected throttled storage errors, got {errors}: {stderr}");
    assert!(!stderr.contains("panic"), "{stderr}");
    assert!(stdout.contains("storage_dropped=") && !stdout.contains("storage_dropped=0"), "{stdout}");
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
    let out = Command::new(bin())
        .args(["record", "--db", &db, "--seconds", "10"])
        .env("XDG_RUNTIME_DIR", &runtime)
        .env("HYPRLAND_INSTANCE_SIGNATURE", "oldsig") // stale env: the bug condition
        .stdout(Stdio::piped()).stderr(Stdio::piped()).output().expect("record");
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
    let out = Command::new(bin())
        .args(["record", "--db", &db, "--seconds", "9"])
        .env("XDG_RUNTIME_DIR", &runtime)
        .env("HYPRLAND_INSTANCE_SIGNATURE", "fakesig2")
        .stdout(Stdio::piped()).stderr(Stdio::piped()).output().expect("record");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let (_, timeline, _) = run(&["timeline", "--db", &db, "--json", "--limit", "200000"]);
    for marker in ["\"payload\":\"0\"", "\"payload\":\"4\"", "\"payload\":\"100\"", "\"payload\":\"104\""] {
        assert!(timeline.contains(marker), "missing {marker} (pre- or post-restart events lost)");
    }
    eprintln!("restart: workspace events={}", timeline.matches("\"kind\":\"workspace\"").count());
}
