# Project Specification

## Purpose

BlackBox is a lightweight, local-first Linux observability recorder. It captures selected system metrics and event notifications into a bounded local history so users can reconstruct the lead-up to performance problems, application failures, and desktop incidents. The core product is historical investigation, not a continuously animated dashboard.

BlackBox records observations. It may identify suspicious timing or correlations, but must not present correlation as proven causation.

## Initial environment

- Initial development target: CachyOS / Arch Linux, x86_64.
- Initial desktop integration: Hyprland on Wayland.
- Keep collectors sufficiently independent of one distribution or desktop that broader Linux support remains possible.

## Core capabilities

1. **Observe:** collect selected data from `/proc`, `/sys`, and supported Hyprland IPC events.
2. **Record:** store timestamped observations locally with bounded memory, retention, and disk usage.
3. **Inspect:** query sessions, time ranges, metrics, and events from a CLI.
4. **Explain:** produce timelines and reports that distinguish observations, derived indicators, and possible correlations.

## Initial data sources

| Source | Initial data | Suggested interval |
|---|---|---:|
| `/proc/stat` | Aggregate CPU counters | 1 s |
| `/proc/meminfo` | Memory and swap counters | 2 s |
| `/proc/[pid]/stat` | Process lifecycle and selected counters | 2 s |
| `/proc/diskstats` | Disk I/O counters | 1 s |
| `/proc/net/dev` | Interface byte/packet counters | 2 s |
| Hyprland IPC | Supported compositor events | Event-driven |
| `/sys/class/thermal` | Available thermal readings | 5 s |
| `/sys/class/power_supply` | Battery state and capacity | 10 s |

Intervals are starting hypotheses, not fixed requirements. Validate them with real workloads. Optional sources must degrade gracefully when unavailable.

## Operational requirements

- Run as the invoking user without root or a mandatory system service.
- Do not open a listening network socket or transmit collected data.
- Use bounded memory and configurable disk retention.
- Handle disappearing processes, devices, and sensor paths without crashing.
- Report partial collection, missed samples, and storage errors.
- Recover safely from interrupted recording.
- Use monotonic time for durations/order within a session and wall-clock time for human-readable reports.
- Keep collectors and storage independently testable.

## Privacy defaults

Do not collect command-line arguments, environment variables, credentials, full window titles, or file contents. Process command lines and window titles are opt-in only if a concrete future feature justifies them and the user explicitly enables them. Process IDs and basic process metadata may still be sensitive; document exact fields and provide retention/deletion controls.

## Non-goals

The first version will not replace btop, the shell, desktop, bar, dock, tray, or widget system; require root, kernel modules, eBPF, or invasive instrumentation; provide cloud sync, telemetry, remote monitoring, or a network API; run AI or automatically modify the system; promise deterministic root-cause analysis; or build a full GUI before the recorder and query model are useful.

## First-release definition

A useful first release can:
1. Start and stop recording as a normal user.
2. Collect initial metrics without unbounded resource growth.
3. Record Hyprland events when its socket is available.
4. Persist locally and recover after forced termination.
5. Query a time range and show metrics/events on one timeline.
6. Export a readable diagnostic report.
7. Explain missing data and limitations rather than inventing continuity.
8. Pass documented privacy, correctness, and performance tests.

## Design status

This document defines intent and constraints. It does not lock in crates, exact schema, sampling intervals, or performance budgets. Those require validation in Phase 0.
