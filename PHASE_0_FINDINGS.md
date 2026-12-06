# Phase 0 — Technical Findings

This document separates externally verified interface behavior from decisions that still require a local prototype or benchmark. Findings here are not a substitute for testing on the target machine.

## Status

- Research findings: initial pass complete.
- Target-machine validation: pending.
- Runtime prototypes and benchmarks: pending.
- Production dependencies: not yet locked.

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

- [ ] Record kernel version and architecture.
- [ ] Record SQLite library version and whether development metadata is available through pkg-config.
- [ ] Confirm Rust stable toolchain and target.
- [ ] Inspect Hyprland runtime environment variables and active IPC socket paths.
- [ ] Capture representative event records without storing sensitive window titles.
- [ ] Test socket disconnect and compositor restart behavior.
- [ ] Measure aggregate collectors and process enumeration at realistic process counts.
- [ ] Prototype the competing event-loop options.
- [ ] Benchmark SQLite batched writes, range reads, and recovery under both WAL durability settings.
- [ ] Record results and update the decision status in this file and DEPENDENCIES.md.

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
