# BlackBox

//i will probably never touch this again

**A local-first Linux incident recorder.**

BlackBox records a bounded history of system metrics and events so you can investigate what happened before, during, and after a slowdown, crash, or desktop failure.

It is intended to answer questions such as:
- What changed in the 30 seconds before the desktop became unresponsive?
- Which process was consuming memory before an application exited?
- Did CPU, disk, or network activity spike around the same time?
- Which Hyprland events occurred during the session?

BlackBox is an observability and diagnostic tool, not a replacement for a live system monitor. It records evidence and helps reconstruct timelines; it does not promise to identify the exact cause of every failure.

## Project status

**Planning / specification stage.** No collector, recorder, database, or user interface has been implemented. Technical choices documented here are proposals until validated in Phase 0.

## Principles

- **Local by default:** no telemetry uploads, cloud dependency, or network listener.
- **Unprivileged:** normal-user operation; no mandatory root service or kernel instrumentation.
- **Bounded:** memory queues, recording size, and retention have explicit limits.
- **Useful evidence:** timestamped metrics and events that can be queried together.
- **Quiet when idle:** sampling and event handling should have measurable, low overhead.
- **Minimal by design:** every dependency and subsystem must justify its complexity.
- **Honest diagnostics:** distinguish observed facts from correlations and hypotheses.

## Initial scope

- CPU, memory, process, disk, and network metrics.
- Optional temperature and battery readings when available.
- Event-driven Hyprland IPC integration.
- Local session recording and historical queries.
- Basic anomaly flags and incident timelines.
- A small CLI before considering a richer interface.

## Non-goals for the first version

- Replacing btop or other live monitors.
- Replacing Hyprland, Quickshell, Serpantinum, a shell, dock, or system tray.
- Root-only tracing, kernel modules, exploit techniques, or invasive instrumentation.
- Cloud sync, telemetry upload, remote monitoring, or a network server.
- AI diagnosis or automated remediation.
- A mandatory graphical interface.

## Documentation

- [Project specification](PROJECT_SPEC.md)
- [Architecture](ARCHITECTURE.md)
- [Technical stack](TECH_STACK.md)
- [Dependency policy](DEPENDENCIES.md)
- [Data model](DATA_MODEL.md)
- [Security and privacy](SECURITY.md)
- [Performance criteria](PERFORMANCE.md)
- [Roadmap](ROADMAP.md)
- [Phase 0 technical findings](PHASE_0_FINDINGS.md)

## Development status

The current branch establishes the design baseline only. Implementation begins after the open decisions and Phase 0 validation work in [ROADMAP.md](ROADMAP.md) are reviewed.

## License

MIT. See [LICENSE](LICENSE).
