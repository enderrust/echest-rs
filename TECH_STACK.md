# Technical Stack

This file records candidates and validation work. Decisions are now locked for
the prototype — see PHASE_0_FINDINGS.md §8 and DEPENDENCIES.md. A proposal is
not an irreversible commitment, but changes need the same evidence bar.

## Language and target

- Rust stable.
- Initial target: Linux x86_64.
- Keep Linux-specific system access isolated.
- Prefer the standard library unless a dependency provides a concrete capability or materially reduces risk/complexity.

## Runtime and I/O

Use `std::time::Instant` for scheduling and standard file APIs for `/proc` and `/sys`.

**Chosen:** one blocking std Unix-socket reader thread feeding a bounded channel; the application owns its monotonic deadline scheduler (no catch-up bursts). `mio` was evaluated and rejected for the prototype — extra abstraction for one socket, no measured need; revisit only if event loss/wakeups become measurable. No Tokio/async runtime.

## Linux data collection

Read supported `/proc` and `/sys` interfaces directly. Parse only required fields and validate lengths, numbers, and optional values. Avoid recurring subprocesses. No privileged tracing or kernel instrumentation in the initial scope.

## Hyprland IPC

Implement a narrow Unix-domain-socket client and parser for the supported event subset. Avoid repeated `hyprctl` subprocesses. Validate socket discovery, reconnect behavior, framing, and compositor-version differences.

## Persistence

**Chosen: SQLite via `rusqlite`**, WAL journal + `synchronous=FULL`, one logical writer, batched transactions. SQLite provides transactions, crash recovery, indexed time-range queries, and retention/deletion without creating a bespoke database — deliberately not reinvented in Rust (see DEPENDENCIES.md).

**Bundled build chosen** (`rusqlite` `bundled` feature) even though system SQLite 3.54.1 was present on the dev machine: `cargo build` then needs no system -dev package and the tarball is portable. Accepted cost: larger binary (2.8 MB) and slower first build. Revisit if distribution targets guarantee system libsqlite3.

## Serialization and CLI

Do not add Serde or a JSON stack until a concrete export/configuration format is selected. Start with standard-library argument handling while the CLI remains small; add a parser crate only if it materially improves validation and maintainability.

Start with plain terminal output. Ratatui, graphics libraries, and GUI frameworks are deferred until richer interaction is proven useful.

## Explicitly deferred

- Tokio or another general async runtime.
- Axum, Actix, or an HTTP server.
- Generic event-bus or system-monitor frameworks.
- Machine-learning frameworks.
- GUI frameworks and graphics stacks.
- Mandatory service integration.

## Phase 0 validation — done 2026-12-11 (results: PHASE_0_FINDINGS.md §8)

1. Prototype socket readiness.
2. Compare polling options for complexity, unsafe surface, binary impact, and idle behavior.
3. Verify system SQLite availability/version.
4. Prototype batched writes and time-range queries.
5. Measure dependency tree and binary impact.
6. Record selected choices and rejected alternatives with evidence.
