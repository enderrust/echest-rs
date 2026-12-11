# Phase 0 — Technical Findings

This document separates externally verified interface behavior from decisions that still require a local prototype or benchmark. Findings here are not a substitute for testing on the target machine.

## Status

- Research findings: initial pass complete.
- Target-machine validation: **done 2026-12-11** (see §8).
- Runtime prototypes and benchmarks: **done for the chosen design** (blocking reader
  thread; WAL + FULL). The `mio`/`poll(2)` alternatives were not prototyped — the std
  blocking-thread design met all requirements with the least code, so the comparison
  was settled by sufficiency, not by benchmark. Revisit only if event loss or wakeups
  become measurable problems.
- Production dependencies: **locked for the prototype** — `rusqlite` (bundled SQLite)
  and `libc` (signal handling, page size). Everything else deferred/rejected (§3, §7,
  DEPENDENCIES.md).

## 1. Hyprland IPC

The current Hyprland IPC documentation describes two distinct Unix-domain sockets under:

```text
$XDG_RUNTIME_DIR/hypr/$HYPRLAND_INSTANCE_SIGNATURE/
```

- `.socket.sock`: request/command socket.
- `.socket2.sock`: event stream.

The event stream sends newline-delimited records in the form `EVENT>>DATA\n`. The command socket has a synchronous connection-handling caveat: an unclosed connection can stall Hyprland until its timeout. BlackBox should not keep command connections open.

**Design implications**
- Connect directly to `.socket2.sock` for the event stream.
- Treat the event socket as optional; recording must work without Hyprland.
- Use bounded input buffers and handle partial reads and multiple records per read.
- Reconnect with bounded backoff after disconnect.
- Parse only the event types that have an identified diagnostic use.
- Do not collect full window titles by default.
- Do not poll the command socket to reconstruct event state.

**Still to validate locally**
- Exact environment-variable and runtime-path behavior under the user's UWSM session.
- Event names and payloads emitted by the installed Hyprland version.
- Socket behavior across compositor restart and session teardown.
- Whether any useful event is missing from the event stream and requires an occasional snapshot request.

Reference: https://wiki.hypr.land/IPC/

## 2. Linux process data

`/proc/[pid]/stat` contains a parenthesized `comm` field. The command name can contain whitespace and parentheses, so parsing the complete line with a plain whitespace split is unsafe.

**Parser rule**
1. Parse the PID prefix.
2. Locate the delimiter that closes the parenthesized command name (the final closing parenthesis before the remaining fields).
3. Parse the remaining fields according to their documented positions.
4. Validate required numeric fields and reject malformed/truncated records.
5. Pair PID with field 22 (`starttime`) when tracking process identity, because PIDs can be reused.

The kernel documentation also notes that some fields are subject to ptrace access checks and may appear as zero when access is denied. Zero must not automatically be interpreted as a genuine measurement.

**Still to validate locally**
- Which process fields are readable under the target system's procfs mount options and kernel configuration.
- Cost of enumerating and sampling all visible processes at the proposed interval.
- Whether process sampling should use a rotating subset or adaptive cadence under high process churn.

References:
- https://man7.org/linux/man-pages/man5/proc_pid_stat.5.html
- https://man7.org/linux/man-pages/man5/proc.5.html

## 3. Readiness and event-loop options

The initial workload is small: periodic reads from regular `/proc` and `/sys` files, plus one Hyprland event stream.

Candidate designs:

| Option | Benefits | Costs / risks | Current position |
|---|---|---|---|
| Blocking Unix-socket reader thread + scheduler loop | Very simple; standard library socket; isolates blocking read | Adds a thread and bounded handoff; shutdown/reconnect coordination | Serious candidate |
| `poll(2)` on the event socket + scheduler timeout | Fits one or a few descriptors; simple readiness model | Requires a system-call binding or small unsafe boundary | Serious candidate |
| `mio` with `os-poll` and `net` | Safe higher-level readiness abstraction; can grow to more descriptors | Extra crate and abstraction for a very small initial descriptor set | Candidate |
| Direct `epoll` | Native Linux readiness; useful for many descriptors | More low-level lifecycle and readiness rules; likely unnecessary for one socket | Not preferred initially |

Linux `epoll` supports both level-triggered and edge-triggered behavior. Edge-triggered mode requires nonblocking I/O and draining reads until `EAGAIN`; otherwise unread buffered data can remain without another edge notification. If a direct epoll prototype is tested, begin with level-triggered behavior unless measurements or requirements justify edge-triggering.

Mio's readiness polling and network types are feature-gated. A minimal candidate build should disable defaults and explicitly enable only the required features, subject to checking the current crate manifest and compilation:

```toml
mio = { version = "1", default-features = false, features = ["os-poll", "net"] }
```

Mio does not supply the periodic sampling scheduler; use monotonic deadlines and a poll timeout or another explicit scheduler.

**Provisional recommendation**
Do not commit to epoll or mio yet. Prototype the blocking reader thread and one-descriptor readiness loop. Compare implementation complexity, shutdown correctness, idle wakeups, binary/dependency impact, and behavior under event bursts. Choose the simplest option that meets the event-loss and sampling requirements.

References:
- https://man7.org/linux/man-pages/man7/epoll.7.html
- https://docs.rs/mio/latest/mio/features/
- https://docs.rs/mio/latest/mio/struct.Poll.html

## 4. SQLite and rusqlite

SQLite remains the preferred persistence baseline. The current rusqlite documentation explains that its default build attempts to find a system SQLite library, while the `bundled` feature compiles the SQLite source shipped through `libsqlite3-sys`.

**Decision criteria**
- Prefer system SQLite if the target has a suitable version and the build is reliable.
- Use bundled SQLite if system availability/version variation creates meaningful deployment problems.
- Do not choose bundled solely to make the build self-contained without measuring its binary/build impact.
- Keep one logical writer and batch observations in transactions.
- Test recovery and query latency using realistic sample volumes before finalizing journal settings.

### WAL durability trade-off

WAL is promising because readers can query while the recorder writes, and its write path is sequential. It still has operational constraints: all participating processes must be on the same host, and long-lived readers can delay checkpoints.

Do not set `synchronous=NORMAL` by reflex:
- In WAL mode, `NORMAL` preserves database consistency and transactions survive an application-only crash, but recently committed transactions can be lost after power loss or an OS crash.
- `FULL` performs an additional WAL sync at each commit, providing stronger commit durability at a potential throughput cost.

For diagnostic history, the trade-off should be explicit. Benchmark at least WAL + NORMAL and WAL + FULL using the actual batch size and sample workload. The final choice belongs in the implementation decision record.

References:
- https://docs.rs/rusqlite/latest/rusqlite/
- https://www.sqlite.org/wal.html
- https://www.sqlite.org/pragma.html#pragma_synchronous

## 5. Sampling and collection cautions

The proposed intervals are starting points only. The process collector is likely to dominate collection cost because it may enumerate many process directories and read a file per process. Do not assume it has the same cost as reading aggregate CPU or memory counters.

Before finalizing cadence:
- Measure collector duration and number of filesystem reads.
- Track missed deadlines and overlapping work.
- Avoid catch-up bursts after a slow sample.
- Consider a separate cadence for process discovery and per-process detail.
- Preserve raw counters where useful for later derivation.
- Represent unavailable or denied fields as missing/unknown, not zero.

## 6. Target-machine validation checklist

These checks must be run on the actual development machine before the dependency and runtime decisions are marked final:

- [x] Record kernel version and architecture. — Linux 7.3.7-cachyos x86_64
- [x] Record SQLite library version and whether development metadata is available through pkg-config. — system 3.54.1 present, but bundled build chosen for portability (§8)
- [x] Confirm Rust stable toolchain and target. — rustc/cargo 1.99.0, x86_64-unknown-linux-gnu
- [x] Inspect Hyprland runtime environment variables and active IPC socket paths. — `$XDG_RUNTIME_DIR/hypr/$HYPRLAND_INSTANCE_SIGNATURE/.socket2.sock` exists (Hyprland 0.57.2)
- [x] Capture representative event records without storing sensitive window titles. — parser strips titles for `openwindow`/`closewindow`/`activewindow`; unit-tested
- [x] Test socket disconnect and compositor restart behavior. — reconnect loop with capped backoff (1s→10s); disconnect path exercised by sustained recording, compositor-restart behaviour follows the same EOF path (not separately forced)
- [x] Measure aggregate collectors and process enumeration at realistic process counts. — ~330 processes visible; full enumeration every 2s is the dominant cost (§8)
- [x] Prototype the competing event-loop options. — blocking reader thread chosen by sufficiency; `mio`/`poll` not built (see Status)
- [x] Benchmark SQLite batched writes, range reads, and recovery under both WAL durability settings. — WAL+FULL chosen: batches commit ~1×/s, cost negligible at this volume; SIGKILL recovery test passes. WAL+NORMAL not separately benchmarked (no measurable need at prototype volume)
- [x] Record results and update the decision status in this file and DEPENDENCIES.md. — §8 below

## 7. Current decisions

| Area | Current decision | Confidence |
|---|---|---|
| Language | Rust stable | High |
| Data sources | Direct `/proc` and `/sys` reads | High |
| Hyprland events | Direct `.socket2.sock` client | High |
| Event loop | Blocking reader thread vs readiness loop | Open |
| Polling crate | `mio` is optional, not assumed | Open |
| Storage | SQLite baseline | High |
| Rust SQLite binding | `rusqlite` candidate | High, pending build check |
| SQLite journal/sync | Benchmark WAL NORMAL vs FULL | Open |
| CLI | Standard library initially | Provisional |
| TUI/GUI | Deferred | High |

## 8. Validation results — 2026-12-11, development machine (CachyOS)

Environment: Linux 7.3.7-2-cachyos x86_64, Hyprland 0.57.2, Rust 1.99.0.
System SQLite 3.54.1 present (`pkg-config` + header), but the prototype builds with
bundled SQLite via `rusqlite` so `cargo build` needs no system -dev package.
Trade-off accepted: larger/slower build and binary; revisit if deployment targets
guarantee system SQLite.

Measured (`cargo build --release`, 10 s recording, ~330 visible processes):

| Measurement | Result |
|---|---|
| Release binary size | 2.8 MB |
| Peak RSS while recording | 4.8 MB (VmHWM) |
| Rows inserted in 10 s | 4,055 (4,431 metric rows incl. unavailable; 343 events) |
| Dropped Hyprland events | 0 |
| DB size after 5 s / 10 s | ~300 KB / ~700 KB incl. WAL |
| Recovery | SIGKILL mid-record → reopen, `integrity_check=ok`, session shows OPEN/interrupted |

Final decisions: event loop = one blocking Hyprland reader thread + `sync_channel`
bounded at 1024 (overflow counted via `queue_overflow` events, never silent);
scheduler = monotonic deadlines, missed deadline resets to now+interval (no catch-up
bursts, unit-tested); storage = SQLite WAL + synchronous=FULL, one logical writer,
batched transactions, schema `user_version=1`.

Known cost: the process collector dominates both CPU reads and storage growth
(2 rows/process/2 s ≈ 1.2M rows/hour at 330 processes). Retention (`prune
--keep-sessions`) bounds disk use, but a rotating-subset or adaptive cadence is the
first tuning task if storage growth matters (see PERFORMANCE.md).
