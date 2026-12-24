# Echest

# EXPERIMENT DO NOT EXPECT UPDATES

A local-first Linux incident recorder. It continuously records a bounded
history of system metrics (CPU, memory, processes, disk, network,
thermal, battery) and Hyprland events into a local SQLite database, so
after a slowdown, crash, or desktop freeze you can reconstruct what
happened *before, during, and after* it.

- Runs unprivileged as your normal user — no root; foreground or as a systemd user service
- No network listener, no telemetry, nothing leaves the machine
- Correlates by timestamp only; flags are observations, not proven causes

## Build & test

The toolchain is pinned in `rust-toolchain.toml`.

```sh
cargo build --release
cargo test
```

`cargo fmt --all -- --check` is not enforced in CI yet because the codebase
does not pass it; format before adding it as a gate.

## Usage

```sh
# Record until Ctrl-C (default DB: ~/.local/share/echest/echest.db)
./target/release/echest record

# Inspect past sessions
./target/release/echest status                       # sessions + integrity check
./target/release/echest timeline --limit 100         # chronological metrics+events
./target/release/echest timeline --since 10 --until 60 --metric cpu.user_ticks
./target/release/echest report                       # flags, peaks, top processes, gaps
./target/release/echest freeze                       # reconstruct stalls: sample gaps + PSI/swap/OOM attribution
./target/release/echest watch                        # live summary, refreshes every 2s
./target/release/echest tui                          # interactive explorer (feat/tui branch)
./target/release/echest export                       # one session -> standalone .db file to share
./target/release/echest prune --keep-sessions 5      # retention (required flag)
# prune takes the recorder's exclusive lock: it refuses while `record` runs.
# Stop the service first, or let `record --keep-sessions` prune automatically.

# Run continuously in the background, bounded storage (sessions rotate
# daily and the DB is size-capped by default; see --rotate-seconds/--max-db-mb):
./target/release/echest record --keep-sessions 20
```

Or install a systemd user service (see `contrib/echest.service`) — this is
what makes recording autostart at login:

```sh
./scripts/install.sh
```

That runs `cargo install --locked --path .`, installs the unit to
`~/.config/systemd/user/`, and enables it (`daemon-reload` +
`enable --now`). It then restarts the unit, because `enable --now` does not
restart an already-running service. Safe to re-run after updating. Manual
equivalent:

```sh
cargo install --locked --path .
mkdir -p ~/.config/systemd/user ~/.local/share/echest
cp contrib/echest.service ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now echest
systemctl --user restart echest   # enable --now does not restart a running unit
```

Requires systemd's user manager. The service starts at login; for it to
also start at boot and survive logout, enable linger once:
`loginctl enable-linger "$USER"`.
If you installed the binary somewhere other than `~/.cargo/bin`, edit
`ExecStart` in the installed unit to match `command -v echest`.

From a release tarball (`scripts/package.sh` output, which ships the
binary, LICENSE, README, and `contrib/echest.service`): verify with
`sha256sum -c echest-*.tar.gz.sha256` (or `shasum -a 256 -c` on BSD/macOS),
then `install -Dm755 echest ~/.cargo/bin/echest`, copy the unit as above,
and `systemctl --user enable --now echest` (plus
`systemctl --user restart echest` if it is already running). Note a bare
`echest` with no subcommand also starts recording.

Run `echest --help` for all commands and flags.

## Branches

- `main` — the recorder CLI (`record`, `status`, `timeline`, `report`,
  `prune`, `watch`)
- `feat/tui` — adds an interactive terminal explorer (`echest tui`):
  mouse + keyboard browsing, filters, themes, and an animated globe
  view of the session. Not yet merged into `main`.

## Design notes

- Collectors read `/proc` and `/sys` directly (no subprocess polling);
  Hyprland events come from its event socket in a reader thread.
- One SQLite database (WAL), schema versioned; only changed process
  counters are stored, so idle systems stay quiet and small.
- Failed writes back off and are counted, never silently swallowed;
  killing the recorder mid-session leaves a recoverable database.
- Privacy: no command lines, environment variables, or window titles
  are collected by default. Database files are `0600`.

## License

MIT. See [LICENSE](LICENSE).
