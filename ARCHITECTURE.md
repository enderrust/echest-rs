# Architecture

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
Start with one event loop and explicit deadlines. Use `std::time::Instant` for periodic scheduling; socket readiness may wake the loop. Missed deadlines must not create an unbounded catch-up burst. `mio` is a candidate for socket readiness, not a requirement; compare it with direct Linux polling and simpler alternatives.

### Bounded handoff
The collection-to-storage path must have a fixed memory bound. Queue saturation needs an explicit policy and visible loss counters. Critical events must not be silently discarded. Avoid a generic event-bus framework until a real requirement exists.

### Storage writer
One logical writer owns database mutations. Batch inserts to reduce transaction overhead. Decide whether it needs a dedicated thread from measurements, not assumption. Storage failures must be surfaced.

### Analysis and CLI
Analysis should initially be deterministic, explainable, and testable. The first interface is a small CLI for recording status, time-range queries, and report export. A TUI is a later product decision.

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

Start with the fewest threads that meet correctness and responsiveness requirements. Do not add a runtime, thread pool, actor framework, or generic message bus without evidence. Prefer a simple vertical slice over speculative infrastructure.
