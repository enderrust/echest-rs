# Architecture

Status: implemented as described below (see PHASE_0_FINDINGS.md §8 for the
validation evidence behind each locked decision). Code layout: one binary,
`src/main.rs`, sections mirroring this document; split into modules only if it
grows well past its current ~700 lines.

## Data flow

```text
Linux interfaces       Hyprland IPC
      |                     |
  Collectors             IPC reader
      |                     |
      +----------+----------+
                 |
        Core event/sample loop
                 |
          bounded handoff
                 |
           Storage writer
                 |
           Local SQLite DB
                 |
          CLI / analysis / reports
```

This is a logical design, not a mandate to create every module up front. Split components only when responsibilities and tests justify it.

## Components

### Collectors
Small source-specific readers for `/proc`, `/sys`, and supported desktop IPC. They convert raw OS data into typed observations and do not own database connections or presentation logic. They must tolerate process exits, permission differences, hotplug, missing sensors, malformed records, and transient I/O errors.

### Event loop and scheduler
One event loop and explicit deadlines (`std::time::Instant`); Hyprland arrival wakes the loop via channel receive with a 100 ms tick. Missed deadlines reset to now+interval — no catch-up bursts (unit-tested). Implemented choice: one blocking std Unix-socket reader thread. `mio`/`poll(2)` were evaluated and rejected as unnecessary for a single socket (revisit only on measured event loss — see PHASE_0_FINDINGS.md §8).

### Bounded handoff
The collection-to-storage path has a fixed memory bound: `sync_channel` capacity 1024. Queue saturation is counted by the reader thread and persisted as `queue_overflow` events with the dropped count — never silent (stress-tested with a 20,000-event burst, PERFORMANCE.md). No generic event-bus framework.

### Storage writer
One logical writer owns database mutations — implemented as the recorder loop itself, no dedicated writer thread (measurements showed no need). Batch inserts in transactions (WAL + synchronous=FULL). Storage failures are printed and rows are never counted as persisted.

### Analysis and CLI
Analysis is deterministic, explainable, and testable. The interface is a small CLI (`record`/`status`/`timeline`/`report`/`prune`, plus `--json` machine-readable output). A TUI was evaluated and deferred with rationale — see CHANGELOG.md, "Phase 6 interface decision".

## Time model

Store wall-clock timestamps for human-readable dates and monotonic elapsed time for reliable ordering/durations within a session. Wall-clock time can jump. Monotonic values must never be compared across sessions.

## Data concepts

- **Metric sample:** a measurement at a point in time.
- **Event:** a discrete observation, such as a process exit or workspace change.
- **Incident:** a derived grouping of observations around a time window, not proof of cause.

## Failure boundaries

- A missing optional collector does not stop other collectors.
- Malformed source input does not crash the recorder.
- Failed writes are never reported as persisted.
- Queue overflow and dropped samples are measurable.
- Hyprland disconnects trigger bounded reconnect attempts, not busy loops.
- Shutdown attempts a bounded flush; forced termination leaves a recoverable database.

## Hyprland integration

Discover the runtime socket and connect directly to the event socket. Parse only event types needed by supported features. Do not repeatedly spawn `hyprctl` for polling. Integration is optional, and full window titles are excluded by default.

## Concurrency and evolution

Start with the fewest threads that meet correctness and responsiveness requirements. Implemented: two threads total (main loop/writer + Hyprland reader). No runtime, thread pool, actor framework, or generic message bus without evidence. Prefer a simple vertical slice over speculative infrastructure.
