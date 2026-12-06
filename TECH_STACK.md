# Technical Stack

This file records candidates and validation work. A proposal is not an irreversible commitment.

## Language and target

- Rust stable.
- Initial target: Linux x86_64.
- Keep Linux-specific system access isolated.
- Prefer the standard library unless a dependency provides a concrete capability or materially reduces risk/complexity.

## Runtime and I/O

Use `std::time::Instant` for scheduling and standard file APIs for `/proc` and `/sys`.

`mio` is a candidate for nonblocking Hyprland Unix-socket readiness. It does not provide a timer service or thread pool; the application owns its deadline scheduler. Compare it with direct Linux `epoll` through a small system interface, `rustix`, and a standard-library-only loop if sufficient. Do not add Tokio for the initial single-process recorder unless a later requirement justifies it.

## Linux data collection

Read supported `/proc` and `/sys` interfaces directly. Parse only required fields and validate lengths, numbers, and optional values. Avoid recurring subprocesses. No privileged tracing or kernel instrumentation in the initial scope.

## Hyprland IPC

Implement a narrow Unix-domain-socket client and parser for the supported event subset. Avoid repeated `hyprctl` subprocesses. Validate socket discovery, reconnect behavior, framing, and compositor-version differences.

## Persistence

**Preferred baseline: SQLite**, accessed from Rust through `rusqlite` if validation supports it. SQLite provides transactions, crash recovery, indexed time-range queries, and retention/deletion without creating a bespoke database. A custom append-only format is only a benchmark comparison, not the default plan.

Evaluate system SQLite versus a bundled build. Prefer system linking when supported versions and deployment expectations are acceptable; use bundled only when reproducibility or availability justifies its build and size costs.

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

## Phase 0 validation

1. Prototype socket readiness.
2. Compare polling options for complexity, unsafe surface, binary impact, and idle behavior.
3. Verify system SQLite availability/version.
4. Prototype batched writes and time-range queries.
5. Measure dependency tree and binary impact.
6. Record selected choices and rejected alternatives with evidence.
