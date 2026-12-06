# Dependency Policy

## Guiding rule

Minimize unnecessary complexity, not dependency count at any cost. A dependency is acceptable when it provides a needed capability, reduces meaningful correctness/security risk, or saves substantial maintenance effort. Reimplementing a mature component solely to remove a crate is not automatically an improvement.

## Review checklist

Every production dependency needs:
- a specific feature or requirement it supports;
- an explanation of why the standard library or a smaller alternative is insufficient;
- a review of transitive dependency impact;
- an assessment of maintenance, licensing, platform support, and security;
- a way to test or measure its impact where practical.

Record the decision here before adding it.

## Current candidates

| Candidate | Intended role | Status |
|---|---|---|
| Rust standard library | Core types, time, files, basic CLI, synchronization | Baseline |
| `mio` | Optional nonblocking socket readiness | Provisional; compare alternatives |
| `rusqlite` | Rust access to SQLite | Preferred candidate; validate linking/workload |
| SQLite | Transactions, indexes, recovery, local queries | Preferred storage baseline |
| `serde` | Serialization if a concrete format requires it | Deferred |
| `ratatui` | Possible future terminal UI | Deferred |
| `clap` | CLI parsing if stdlib parsing becomes unwieldy | Deferred |

This is not a Cargo manifest. No dependency is approved merely by appearing here.

## Reimplementation policy

Build a focused implementation when behavior is small and well understood, test coverage is realistic, and maintenance is acceptable. Prefer a mature implementation when correctness has a large edge-case surface, crash safety/security matters, or maintenance would exceed the dependency cost. SQLite is the current example of a component we should not casually reinvent.

## Measurement policy

Measure the complete application, not just crate download sizes:
- release binary size and dependency features;
- idle/active RSS and PSS;
- idle CPU and wakeup frequency;
- thread count and startup time;
- allocations and queue behavior on hot paths;
- database write/query performance.

Do not call a dependency bloated based on intuition or package size alone.

## Feature discipline

Disable unused default features when safe. Avoid a runtime/framework for one small capability. Keep optional features optional. Review dependency changes alongside the feature that introduces them.

## Unsafe code

Unsafe code requires a specific documented reason, a small isolated boundary, and tests for its invariants. Do not introduce it merely to avoid a small dependency.
