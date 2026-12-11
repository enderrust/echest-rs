# BlackBox

**A local-first Linux incident recorder.**

BlackBox records a bounded history of system metrics and events so you can investigate what happened before, during, and after a slowdown, crash, or desktop failure.

It is intended to answer questions such as:
- What changed in the 30 seconds before the desktop became unresponsive?
- Which process was consuming memory before an application exited?
- Did CPU, disk, or network activity spike around the same time?
- Which Hyprland events occurred during the session?

BlackBox is an observability and diagnostic tool, not a replacement for a live system monitor. It records evidence and helps reconstruct timelines; it does not promise to identify the exact cause of every failure.

## Project status

**Working prototype (Phases 0–7 of the roadmap).** The recorder, collectors, Hyprland
integration, SQLite persistence, and CLI query/report path are implemented and tested
(`cargo test`, incl. stress tests). Phase 6 closed: machine-readable `--json` output
added; TUI evaluated and deferred with rationale (CHANGELOG.md). Phase 7 closed:
burst/churn/storage-failure tests, reproducible tarball packaging
(`scripts/package.sh`), CHANGELOG/release notes.

## Usage

```sh
cargo build --release
./target/release/blackbox record                 # until Ctrl-C; DB: ~/.local/share/blackbox/blackbox.db
./target/release/blackbox record --db /tmp/bb.db --seconds 60
./target/release/blackbox status   --db /tmp/bb.db   # sessions + integrity_check
./target/release/blackbox timeline --db /tmp/bb.db --limit 50
./target/release/blackbox report   --db /tmp/bb.db   # derived busy%, top processes, events, gaps
./target/release/blackbox prune    --db /tmp/bb.db --keep-sessions 3
./target/release/blackbox watch    --db /tmp/bb.db   # live summary view (2s refresh, Ctrl-C to exit)
./target/release/blackbox tui      --db /tmp/bb.db   # interactive explorer (branch feat/tui)
./target/release/blackbox timeline --db /tmp/bb.db --json   # machine-readable output
./target/release/blackbox status   --db /tmp/bb.db --json
```

## Packaging

```sh
cargo install --path .          # or:
./scripts/package.sh            # reproducible dist/blackbox-0.1.0-x86_64-linux.tar.gz + .sha256
```

Release notes: [CHANGELOG.md](CHANGELOG.md). Interface decision (CLI now, TUI
evaluated and deferred): see CHANGELOG "Phase 6 interface decision".

## Daily use (systemd user service)

Record continuously in the background; `--keep-sessions 20` bounds storage by
pruning older sessions on each start:

```sh
cargo install --path .
mkdir -p ~/.config/systemd/user
cp contrib/blackbox.service ~/.config/systemd/user/   # adjust ExecStart path if needed
systemctl --user daemon-reload
systemctl --user enable --now blackbox
journalctl --user -u blackbox -f                       # logs (recording/storage errors)
./target/release/blackbox report                       # after an incident, using the default DB
```

Stop with `systemctl --user stop blackbox` (SIGTERM → graceful flush). A second
manual `record` on the same DB is rejected by the single-instance flock.

Backups: stop the recorder first (clean close checkpoints the WAL), or copy
`blackbox.db` **together with** `blackbox.db-wal` and `blackbox.db-shm`.
Copying the `.db` file alone silently loses everything still only in the WAL,
and a WAL copy without `-shm` needs a writable directory to open.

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

Design baseline plus prototype implementation. Phase 0 validation results and final
dependency decisions are recorded in [PHASE_0_FINDINGS.md](PHASE_0_FINDINGS.md) §8 and
[DEPENDENCIES.md](DEPENDENCIES.md). Remaining work is tracked in [ROADMAP.md](ROADMAP.md):
profile-driven tuning (especially process-collection cost/storage growth), packaging,
and release preparation.

## License

MIT. See [LICENSE](LICENSE).
