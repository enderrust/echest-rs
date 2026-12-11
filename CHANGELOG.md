# Changelog

## Unreleased

### Changed

- TUI globe view (`z`): animated filled globe (per-cell back-projection,
  half-block subpixels, procedural continents, terminator lighting,
  atmosphere rim) with session metrics/events plotted as surface markers
  whose disc size scales with severity (cpu busy, mem pressure, disk/net
  rates, thermal, event kind; missing readings stay tiny). Longitude =
  session time, latitude = metric family. Drag or hjkl/arrows to rotate,
  wheel or `+`/`-` zoom, space pauses, click a marker to inspect it.
- New `tui` command (branch `feat/tui`): hand-rolled interactive terminal
  explorer — no new crates (std + existing libc for termios/poll). Rounded
  panes, metric-family colors, search highlighting, CPU sparkline, memory
  gauge, top-process bars, timeline scrollbar. Mouse support (wheel scroll,
  click-to-select/focus, scrollbar jump, double-click detail) plus robust
  keyboard input (split escape sequences, modified arrows, WASD/hjkl).
  Live `/` filter as you type, `m`/`e` type toggles, `o` sort cycle,
  `f` follow mode, fullscreen detail (Enter), Tab focus, `r` refresh,
  `A` auto-refresh, `?` help overlay, `q` quit with terminal restore
  (including on panic). Needs a tty; use `timeline`/`report` otherwise.
- Renamed the project/binary from BlackBox/`blackbox` to Echest/`echest`
  (docs, CLI usage, `tarball` prefix, systemd unit `echest.service`).
  The default database path changed accordingly to
  `~/.local/share/echest/echest.db` — move an existing DB file manually
  if you have one at the old path; nothing is migrated automatically.
- Hyprland discovery now tries all candidate sockets (env-signature first,
  then other instance dirs newest-first): a stale socket file left by a dead
  compositor instance no longer traps reconnects forever (verified by
  subagent experiment + regression test). `--help`/`-h`/`help` print usage
  instead of being ignored (previously `record --help` started recording).

## 0.1.1 — 2026-12-11

### Changed

- Edge-case hardening: storage failures back off exponentially (1s→60s) with
  dropped rows counted instead of error spam every tick; SIGHUP shuts down
  gracefully (terminal close flushes); `prune` VACUUMs so deleted sessions
  return disk space; `report` streams aggregation instead of collecting
  whole-session rows into memory. New `watch` command: lightweight live
  summary (no new crates, no raw terminal mode — full TUI still deferred).
- Query commands (`status`/`timeline`/`report`) now open the DB read-only:
  no DDL, no file creation (missing DB is an error), safe to run against a
  live recording. Process metric labels now carry `comm=` so report's
  top-process list names processes (including snapshot/baseline ones);
  report flags memory-available <10% and disk intervals >100 MB/s alongside
  the CPU >50% flags. Timeline JSON no longer pays for unused text formatting.
- Daily-driver pass: `record --keep-sessions N` auto-prunes older sessions on
  startup (bounds storage); main-loop idle sleep now aligns to the next
  collector deadline instead of a flat 100 ms tick (≤~1 wakeup/s idle);
  `report` adds timestamped memory minimum and per-device peak disk
  read/write rates; `--kind metric|event` work as type filters; systemd user
  unit in `contrib/echest.service` (README "Daily use"); compositor-restart
  reconnect covered by stress test (fake socket drop + re-accept).
- Human-usability pass (from blind-diagnosis exercise): `timeline` gains
  `--since`/`--until` (elapsed seconds, decimals allowed), `--metric`, and
  `--kind` filters applied in SQL before LIMIT; first process scan emits one
  `process_snapshot` event instead of ~330 `process_start` events; report CPU
  flag threshold 90% → 50% interval busy (an 8-thread hog on 12 threads at
  ~70% now flags) and Limitations now state change-only process rows inline.
- Audit fixes: `prune` now requires `--keep-sessions` (bare prune previously
  defaulted to deleting everything); existing parent directories are no longer
  chmodded (only newly created ones are 0700) and the DB file is set 0600;
  second recorder on the same DB rejected via `flock` (`.lock` file, released
  on any exit incl. SIGKILL); CPU-busy derivation excludes guest/guest_nice
  (kernel double-count); `timeline` LIMIT applied in SQL instead of loading
  all rows; Hyprland lines capped at 8 KB (oversized line drops connection);
  page size cached instead of `sysconf` per tick; clippy clean.
- Process collector now emits rows only when cpu_ticks/rss actually changed
  (first sight always emits; absence = unchanged, never missing). Measured
  8 s run: process rows 3,304 → 824, DB 456 KB → 196 KB. Steady state over
  30 s: ~47k process rows/hour vs ~1.49M/hour before (≈97% cut). Lifecycle
  events and report deltas unchanged; see PERFORMANCE.md.
- Cleanup pass (no behavior change): deduplicated Hyprland drain loops into one
  `drain_events` helper, scheduler-due collection unified on `collect_if_due`,
  shutdown insert errors now reported instead of swallowed, removed dead
  `_unused` helper. `src/main.rs` 696 → 684 lines. `cargo fmt` was tried and
  reverted: it inflated the file to 1,134 lines of pure reflow churn.
- Docs refreshed to implemented decisions (`ARCHITECTURE.md`, `TECH_STACK.md`,
  `DATA_MODEL.md` no longer describe locked choices as candidates/proposals).
- LICENSE holder aligned to `enderrust` (same person as previous `ilovebloat`).

## 0.1.0 — prototype (2026-12-11)

First working prototype (Phases 0–5 of ROADMAP.md, Phase 6/7 items closed — see below).

### Added

- Recorder: monotonic-deadline scheduler (no catch-up storms), bounded 1024-event
  Hyprland handoff with visible `queue_overflow` accounting, graceful
  SIGINT/SIGTERM flush, SIGKILL-recoverable sessions (`OPEN/interrupted`).
- Collectors: cpu/mem/disk/net (1–2 s), per-process cpu/RSS + start/exit events
  (2 s, pid+starttime identity), optional thermal/battery, direct Hyprland
  `.socket2.sock` events with window titles stripped.
- Storage: SQLite WAL + synchronous=FULL, schema v1 (`user_version=1`), one
  logical writer, batched transactions, retention via `prune --keep-sessions`.
- CLI: `record`, `status`, `timeline`, `report` (derived CPU-busy flags,
  memory low-water, top processes, gap/limitation reporting), `prune`.
- Machine-readable output (Phase 6): `status --json`, `timeline --json`.
  `report` intentionally stays human-readable prose.
- Packaging (Phase 7): `scripts/package.sh` builds a reproducible tarball
  `dist/echest-0.1.0-x86_64-linux.tar.gz` with `.sha256`. `cargo install --path .`
  also works.
- Tests: unit parsers (proc-stat comm edge cases, title stripping, JSON escaping),
  integration (record/query/prune, SIGKILL recovery), stress (20k-event burst
  accounting, process churn, read-only/`/dev/full` storage-failure surfacing).

### Phase 6 interface decision

Evaluated, not built: the CLI timeline/report satisfied every investigation task
in the tests; no interactive filtering need has been demonstrated, so a TUI is
deferred until such a need appears. Recorder core (collectors/storage) is already
separate from presentation commands, so a future TUI can be added without
touching collection.

### Known limitations

- Process collector: change-filtered (see Unreleased); residual cost is the
  one-time first-tick baseline (~2 rows × process count per session) plus
  genuinely-changing processes. Rotating-subset cadence no longer queued.
- Sub-scan-lifetime (<2 s) processes are mostly never sampled (sampling limit).
- True ENOSPC not simulated (no tmpfs mount); storage failures tested via
  read-only dir and `/dev/full`, same error branch.
- LICENSE holder aligned in Unreleased (above).
