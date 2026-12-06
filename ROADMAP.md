# Roadmap

The project is documentation-first. Each phase has an exit criterion; do not build speculative infrastructure for later phases.

## Phase 0 — Validate the design

- [ ] Review scope and non-goals.
- [ ] Confirm first-release metric/event set.
- [ ] Validate access and formats of required `/proc` and `/sys` sources.
- [ ] Prototype Hyprland event-socket discovery, framing, disconnect, and reconnect.
- [ ] Compare `mio`, direct Linux polling, and a simpler standard-library loop.
- [ ] Verify system SQLite availability and `rusqlite` integration.
- [ ] Prototype batched writes, indexed time-range reads, and forced-termination recovery.
- [ ] Define representative benchmark workloads and baselines.
- [ ] Record final dependency decisions in [DEPENDENCIES.md](DEPENDENCIES.md).

**Exit:** reviewed design, known limitations, dependency choices, and a minimal vertical-slice plan.

## Phase 1 — Recording foundation

- [ ] Create the Rust crate and minimal executable.
- [ ] Define session, metric, and event types.
- [ ] Implement monotonic session timing and wall-clock timestamps.
- [ ] Implement a simple scheduler without catch-up storms.
- [ ] Define bounded handoff and explicit overflow accounting.
- [ ] Add structured errors and clean shutdown.

**Exit:** testable core routes synthetic observations without unbounded growth.

## Phase 2 — Initial Linux collectors

- [ ] CPU counters.
- [ ] Memory counters.
- [ ] Disk counters.
- [ ] Network counters.
- [ ] Process lifecycle and selected counters.
- [ ] Optional thermal and battery collectors.
- [ ] Collector health and missing-data reporting.

**Exit:** validated typed observations; source disappearance/malformed input are handled safely.

## Phase 3 — Hyprland integration

- [ ] Discover the active event socket.
- [ ] Connect and parse supported events.
- [ ] Handle disconnects and bounded reconnect.
- [ ] Exclude full window titles by default.
- [ ] Test without Hyprland or when IPC is unavailable.

**Exit:** desktop events record without blocking or destabilizing system collection.

## Phase 4 — Persistence

- [ ] Finalize SQLite schema and migration versioning.
- [ ] Implement one logical writer and batched transactions.
- [ ] Add indexes based on query needs.
- [ ] Implement retention and database-size controls.
- [ ] Test forced termination, reopen, integrity checks, and migrations.
- [ ] Surface storage errors and dropped observations.

**Exit:** sessions can be recorded, reopened, queried, and safely pruned.

## Phase 5 — Historical investigation

- [ ] Query metrics/events by session and time range.
- [ ] Display a unified chronological timeline.
- [ ] Detect basic spikes and threshold crossings.
- [ ] Identify process exits and nearby resource changes.
- [ ] Correlate observations without claiming causation.
- [ ] Export reports with gaps and limitations.

**Exit:** investigate a past time window without manually joining raw files.

## Phase 6 — Interface refinement

- [ ] Improve CLI help, status, and query ergonomics.
- [ ] Add machine-readable output only where useful.
- [ ] Evaluate whether a TUI materially improves investigation.
- [ ] Keep richer interfaces optional and separate from the recorder core.

**Exit:** common investigation tasks are understandable and repeatable.

## Phase 7 — Hardening and release preparation

- [ ] Profile idle and active resource use.
- [ ] Test high process churn and event bursts.
- [ ] Test queue saturation, disk-full, read-only storage, and abrupt termination.
- [ ] Audit collected fields and logs for privacy.
- [ ] Document supported kernels/desktops and limitations.
- [ ] Add packaging only after runtime behavior is stable.
- [ ] Review license, release notes, and reproducible build instructions.

**Exit:** reliability, privacy, and performance claims are backed by repeatable tests.

## Working rules

- Keep changes small and reviewable.
- Prefer a working vertical slice over speculative abstractions.
- Do not create all future modules at project creation.
- Do not add dependencies without recording their rationale.
- Do not optimize without a baseline.
- Do not start a GUI before recording/query workflows are useful.
- Do not merge this planning branch into `main` until the specification is reviewed.
