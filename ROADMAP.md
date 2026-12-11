# Roadmap

The project is documentation-first. Each phase has an exit criterion; do not build speculative infrastructure for later phases.

**Status 2026-12-11:** All phases implemented as a working prototype (see
PHASE_0_FINDINGS.md §8 for measurements, PERFORMANCE.md for stress results).
Phase 6: `--json` machine-readable output added; TUI evaluated and deferred
with rationale (CHANGELOG.md) — recorder core stays separate from presentation.
Phase 7: stress tests (burst/churn/storage-failure), reproducible tarball
packaging (`scripts/package.sh`), CHANGELOG release notes. Known non-blocking
follow-ups (tuning, license-holder alignment) are listed in CHANGELOG.md.

## Phase 0 — Validate the design

- [x] Review scope and non-goals.
- [x] Confirm first-release metric/event set.
- [x] Validate access and formats of required `/proc` and `/sys` sources.
- [x] Prototype Hyprland event-socket discovery, framing, disconnect, and reconnect.
- [x] Compare `mio`, direct Linux polling, and a simpler standard-library loop.
- [x] Verify system SQLite availability and `rusqlite` integration.
- [x] Prototype batched writes, indexed time-range reads, and forced-termination recovery.
- [x] Define representative benchmark workloads and baselines.
- [x] Record final dependency decisions in [DEPENDENCIES.md](DEPENDENCIES.md).

**Exit:** reviewed design, known limitations, dependency choices, and a minimal vertical-slice plan.

## Phase 1 — Recording foundation

- [x] Create the Rust crate and minimal executable.
- [x] Define session, metric, and event types.
- [x] Implement monotonic session timing and wall-clock timestamps.
- [x] Implement a simple scheduler without catch-up storms.
- [x] Define bounded handoff and explicit overflow accounting.
- [x] Add structured errors and clean shutdown.

**Exit:** testable core routes synthetic observations without unbounded growth.

## Phase 2 — Initial Linux collectors

- [x] CPU counters.
- [x] Memory counters.
- [x] Disk counters.
- [x] Network counters.
- [x] Process lifecycle and selected counters.
- [x] Optional thermal and battery collectors.
- [x] Collector health and missing-data reporting.

**Exit:** validated typed observations; source disappearance/malformed input are handled safely.

## Phase 3 — Hyprland integration

- [x] Discover the active event socket.
- [x] Connect and parse supported events.
- [x] Handle disconnects and bounded reconnect.
- [x] Exclude full window titles by default.
- [x] Test without Hyprland or when IPC is unavailable.

**Exit:** desktop events record without blocking or destabilizing system collection.

## Phase 4 — Persistence

- [x] Finalize SQLite schema and migration versioning.
- [x] Implement one logical writer and batched transactions.
- [x] Add indexes based on query needs.
- [x] Implement retention and database-size controls.
- [x] Test forced termination, reopen, integrity checks, and migrations.
- [x] Surface storage errors and dropped observations.

**Exit:** sessions can be recorded, reopened, queried, and safely pruned.

## Phase 5 — Historical investigation

- [x] Query metrics/events by session and time range.
- [x] Display a unified chronological timeline.
- [x] Detect basic spikes and threshold crossings.
- [x] Identify process exits and nearby resource changes.
- [x] Correlate observations without claiming causation.
- [x] Export reports with gaps and limitations.

**Exit:** investigate a past time window without manually joining raw files.

## Phase 6 — Interface refinement

- [x] Improve CLI help, status, and query ergonomics.
- [x] Add machine-readable output only where useful.
- [x] Evaluate whether a TUI materially improves investigation.
- [x] Keep richer interfaces optional and separate from the recorder core.

**Exit:** common investigation tasks are understandable and repeatable.

## Phase 7 — Hardening and release preparation

- [x] Profile idle and active resource use.
- [x] Test high process churn and event bursts.
- [x] Test queue saturation, disk-full, read-only storage, and abrupt termination.
- [x] Audit collected fields and logs for privacy.
- [x] Document supported kernels/desktops and limitations.
- [x] Add packaging only after runtime behavior is stable.
- [x] Review license, release notes, and reproducible build instructions.

**Exit:** reliability, privacy, and performance claims are backed by repeatable tests.

## Working rules

- Keep changes small and reviewable.
- Prefer a working vertical slice over speculative abstractions.
- Do not create all future modules at project creation.
- Do not add dependencies without recording their rationale.
- Do not optimize without a baseline.
- Do not start a GUI before recording/query workflows are useful.
- Do not merge this planning branch into `main` until the specification is reviewed.
