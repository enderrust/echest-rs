# Performance and Reliability

## Philosophy

BlackBox must be quiet when idle and predictable under load. Claims must come from repeatable measurements on documented hardware/workloads. Do not set arbitrary RAM, CPU, or binary-size promises before a working vertical slice exists.

## Measurements

Record:
- release binary size;
- startup/shutdown time;
- idle CPU and wakeup frequency;
- RSS/PSS idle and during recording;
- thread count;
- hot-path allocations where measurable;
- database write throughput/transaction latency;
- representative time-range query latency;
- memory behavior during process churn and queue saturation;
- storage growth per hour for a documented configuration.

Measure both the recorder alone and its incremental cost on a normal desktop session.

## Initial sampling hypotheses

| Source | Candidate interval | Notes |
|---|---:|---|
| CPU counters | 1 s | Derive utilization from counter deltas |
| Memory | 2 s | Aggregate snapshot |
| Process data | 2 s | Measure process churn/read cost |
| Disk counters | 1 s | Aggregate kernel counters |
| Network counters | 2 s | Per-interface counters |
| Thermal | 5 s | Optional; sensor count varies |
| Battery | 10 s | Optional; desktops may lack it |
| Hyprland IPC | Event-driven | No periodic subprocess polling |

Intervals are configurable candidates, not guarantees. Tune from measurements.

## Reliability requirements

- Fixed-capacity memory queues.
- Explicit, testable overflow/drop policy.
- Visible dropped-sample/event counts.
- No catch-up storms after missed deadlines.
- Correct handling of counter resets and PID reuse.
- Optional collector failure does not stop unrelated collectors.
- Interrupted writes leave a database that can be reopened and checked.
- Bounded shutdown flush.
- Retention never unexpectedly deletes the active session.

## Storage benchmarks

Test batched metric inserts, process-churn event inserts, mixed workloads, time-range reads, retention deletion, and reopen after forced termination.

SQLite is the baseline. A custom append-only format is worth pursuing only if it materially improves the actual workload while meeting equivalent integrity, recovery, query, and maintenance requirements.

## Acceptance process

For each milestone, record hardware/OS/kernel/compiler/build flags/workload, capture a baseline, change one major variable at a time, repeat measurements, and document results and limitations. Reject optimizations that materially harm correctness or maintainability without justified benefit.

## Qualitative targets

No unbounded memory growth, idle busy loops, unnecessary recurring subprocesses, mandatory thread pool/async runtime, or network activity. Optional sensors must not block core recording. Quantify resource budgets after the first prototype.

## Optimization order

Correctness and data integrity first, stable resource bounds second, measured performance third. Do not sacrifice recovery or visibility of data loss for a small benchmark win.

## Measured baseline — 2026-12-11 (CachyOS, kernel 7.3.7, x86_64)

First prototype numbers (see PHASE_0_FINDINGS.md §8 for method):

- Release binary: 2.8 MB. Peak RSS while recording: 4.8 MB.
- 10 s recording: 4,055 rows inserted, 0 dropped events, DB ~700 KB incl. WAL.
- Dominant cost: process enumeration every 2 s. At ~330 visible processes this
  produces ~1.2M metric rows/hour. Retention (`prune --keep-sessions`) bounds total
  growth; a rotating-subset/adaptive cadence is the queued optimisation if
  per-hour growth must come down. No other collector is measurably hot.
- Budgets deliberately still not promised beyond these measurements. Re-measure
  after any cadence change, per the acceptance process above.

## Stress results — 2026-12-11 (`tests/stress.rs`)

| Scenario | Result |
|---|---|
| 20,000-event Hyprland burst (fake socket) | 2,661 persisted + 17,339 counted dropped = 20,000 sent; `queue_overflow` event present; accounting exact, no silent loss. Wakeup-path batching raised persisted 1,024 → 2,661 |
| Process churn (400 short + 80×3s processes) | 445 starts / 87 exits recorded, recorder unaffected, integrity ok. Sub-2s lifetimes mostly unsampled (known limit) |
| Read-only storage dir; `/dev/full` | Nonzero exit, error surfaced, no panic, nothing reported as persisted |
| Abrupt termination (SIGKILL) | Reopen ok, `integrity_check=ok`, session OPEN/interrupted |

Final release-binary rerun from the packaged tarball (8 s): RSS 4.7 MB,
3,971 metrics / 364 events, 0 dropped, integrity ok. Tarball sha256 identical
across rebuilds (reproducible-packaging check): `370f6189…946`.
