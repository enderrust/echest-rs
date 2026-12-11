# BlackBox (echest-rs) — Handoff

Last updated: 2026-12-11. Written after the cleanup/audit passes and two
simulated-incident diagnosis exercises (one blind subagent per round).

## Hard rules

- **Do NOT push to GitHub until the owner explicitly says so.** All work below is
  local commits on branch `docs/foundation-spec` (ahead of origin). Remote `main`
  is still the original stub (README + LICENSE only).
- Repo name is `echest-rs`; the project/product is "BlackBox". GitHub repo
  description still says "Something." — rename/description decision is the owner's.
- `LICENSE` holder is `enderrust` (same person as the previous `ilovebloat`).

## Current state

Working prototype, roadmap complete (Phases 0–7, 50/50 in `ROADMAP.md`),
tagged `v0.1.1` locally at HEAD (earlier `v0.1.0` at `f38e4fc` is superseded).

Local commits on `docs/foundation-spec` (oldest → newest):

| Commit | What |
|---|---|
| `885e46a` | Phases 0–5 prototype + validated Phase 0 docs |
| `f38e4fc` | Phase 6/7 closed: `--json`, stress tests, packaging, CHANGELOG (tag `v0.1.0` here) |
| `d2d772e` | Cleanup: dedup drain loops, dead code removed, docs aligned, LICENSE holder |
| `bf8b427` | Perf: process rows emitted only on change (~97% steady-state row cut) |
| `7a93d06` | Audit fixes: prune guard, chmod fix, flock single-instance, timeline LIMIT, guest double-count, 8 KB Hyprland line cap, clippy clean |
| `8ed6b88` | UX: timeline `--since/--until/--metric/--kind` filters, `process_snapshot` event, report CPU flag threshold 90% → 50% |
| `dd12182` | Daily-driver: auto-retention, deadline-aligned idle tick, report disk/memory peaks, systemd unit, compositor-restart test |
| HEAD | Read-only query opens, `comm=` in process labels + named top processes, memory/disk report flags, lazy timeline text; version 0.1.1 (see `git log`) |

Test status at HEAD: 12 unit + 11 integration + 6 stress tests pass, clippy clean.

## Build / run / test

```sh
cargo build --release
./target/release/blackbox record [--db PATH] [--seconds N]   # default DB: ~/.local/share/blackbox/blackbox.db
./target/release/blackbox status   [--db PATH] [--json]
./target/release/blackbox timeline [--db PATH] [--session ID] [--limit N] [--json]
                                   [--since SEC] [--until SEC] [--metric NAME] [--kind NAME]
./target/release/blackbox report   [--db PATH] [--session ID]
./target/release/blackbox prune    [--db PATH] --keep-sessions N   # flag REQUIRED, by design
cargo test                  # unit + integration + stress (stress takes ~10s)
./scripts/package.sh        # reproducible dist/blackbox-0.1.0-x86_64-linux.tar.gz + .sha256
```

## How it works

Single binary, two threads. `src/main.rs` (~785 lines) holds everything in
sections mirroring `ARCHITECTURE.md`: time → observations → pure parsers →
collectors → Hyprland reader thread → SQLite storage → record loop →
query/report → CLI → unit tests. Integration tests in `tests/cli.rs` (incl.
SIGKILL recovery, prune guard, flock, filters/snapshot) and `tests/stress.rs`
(20k event burst, process churn, storage failures).

- Collectors: cpu/disk 1s, mem/net/proc 2s, thermal 5s, battery 10s, from
  `/proc` + `/sys` directly (no subprocesses). Monotonic deadlines; missed
  deadline resets to now+interval (no catch-up storms).
- Hyprland: direct connect to `$XDG_RUNTIME_DIR/hypr/$HYPRLAND_INSTANCE_SIGNATURE/.socket2.sock`,
  blocking reader thread → bounded `sync_channel(1024)`; lines capped at 8 KB;
  window titles stripped; reconnect with 1s→10s backoff.
- Storage: SQLite via `rusqlite` **bundled**, WAL + `synchronous=FULL`, schema
  `user_version=1` (`sessions`/`metrics`/`events`), one logical writer,
  batched transactions. `flock` on `<db>.lock` makes a second recorder on the
  same DB fail fast. DB dir created 0700 (only if created by us), DB file 0600.
- Process metrics emit only on change (first sight always emits). Absence of a
  `process.*` row means "unchanged", never "unavailable" — unavailable sources
  write explicit `quality=unavailable` rows with NULL value. First scan emits
  one `process_snapshot processes=N` event instead of per-process start events.
- Shutdown: SIGINT/SIGTERM set a stop flag → drain queued events, bounded
  flush, session closed. SIGKILL leaves the session `OPEN/interrupted`;
  integrity is preserved (tested).

Key decisions and rejected alternatives are recorded in `DEPENDENCIES.md`
(`mio` rejected — blocking std thread sufficed; serde/clap/ratatui deferred)
and `PHASE_0_FINDINGS.md` §8 (measured on target machine: binary 2.8 MB,
peak RSS ~4.8 MB). Direct deps are only `rusqlite` (bundled) and `libc`
(signals + page size). SQLite is deliberately not reinvented.

## Incident exercises (validation evidence)

Two simulated 54s incidents (baseline → CPU hog → memory hog → disk churn →
recovery), each diagnosed blind by a fresh subagent allowed only
`blackbox status/timeline/report` on a DB copy:

- Round 1: CPU (`yes`×8, 64–70% busy) and memory (`python3`, +2.16 GB RSS)
  identified exactly. Disk phase was planted into `/tmp` (tmpfs) and correctly
  *excluded* by the diagnoser, who instead found a real unplanted cargo burst —
  good evidence the tool separates planted from incidental by timing.
- Round 2 (after UX pass, disk on real nvme): all three phases found exactly —
  CPU `yes` pids 38253–38260 (+6.021s, 12 report FLAGS >50%), memory `python3`
  pid 38303 (+2.01 GiB RSS, available 68.4% → 55.4% → rebound at exit),
  disk `dd` sequence under `simulate_incide` (~119 MB/s nvme write stream,
  +30.1s→+42.0s, btrfs-endio workers corroborating). Total events 50 vs 377 in
  round 1 (snapshot + change-filter). Diagnosis details were reported in chat,
  not committed; DBs/scripts are under `/tmp/opencode/` (ephemeral).

## Known limitations / next steps (priority order)

1. **Release hygiene (owner-gated):** rebuild tarball at HEAD (`8ed6b88`),
   move `v0.1.0` tag or bump, fold CHANGELOG "Unreleased", create GitHub
   Release. Then — only on owner's explicit go — push and merge
   `docs/foundation-spec` → `main`, fix repo description/name.
2. **Report symmetry — done:** timestamped memory minimum, per-device peak
   disk rates, `comm=` labels with named top processes, and FLAG lines for
   memory <10% available and disk intervals >100 MB/s.
3. **Top-process list lacks `comm`:** labels are pid+starttime only; snapshot
   processes have no comm anywhere. Joining the nearest start/snapshot event
   would name culprits inline. (Kernel comm is also truncated to 15 chars.)
4. **Timeline ergonomics:** `--kind metric|event` type filters added. Still:
   JSON is one giant line, text timestamps truncate to seconds, no `--pid`
   filter.
5. **Structural by-design limits:** no per-process disk/network IO, no
   cmdline/PPID (privacy), 2s sampling misses sub-2s processes, no
   config file/tuning flags (intervals hardcoded; retention via
   `record --keep-sessions`, systemd unit in `contrib/`), Linux x86_64 only.
6. **Untested corners:** true ENOSPC (tested via read-only dir + `/dev/full`),
   WAL NORMAL vs FULL benchmark (FULL chosen), other Hyprland versions than
   local 0.57.2, schema migration beyond v1. (Compositor-restart reconnect is
   now covered by a fake-socket stress test.)

## Findings collection (Obsidian)

Session findings also live outside the repo in
`/home/got/markdown-coolection/echest-rs/` (00-Index … 06-Roadmap-remaining):
verdict, Phase 0 evidence, architecture/data model, implementation log,
test/benchmark results. The repo `.md` files listed in `README.md` are the
source of truth for the project itself.
