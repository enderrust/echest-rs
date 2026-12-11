# Changelog

## Unreleased

### Changed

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
  `dist/blackbox-0.1.0-x86_64-linux.tar.gz` with `.sha256`. `cargo install --path .`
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

- Process collector costs ~1.2M rows/hour at ~330 processes; bounded by prune,
  rotating cadence queued.
- Sub-scan-lifetime (<2 s) processes are mostly never sampled (sampling limit).
- True ENOSPC not simulated (no tmpfs mount); storage failures tested via
  read-only dir and `/dev/full`, same error branch.
- LICENSE holder aligned in Unreleased (above).
