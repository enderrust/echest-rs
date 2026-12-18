# Echest

# EXPERIMENT DO NOT EXPECT UPDATES

A local-first Linux incident recorder. It continuously records a bounded
history of system metrics (CPU, memory, processes, disk, network,
thermal, battery) and Hyprland events into a local SQLite database, so
after a slowdown, crash, or desktop freeze you can reconstruct what
happened *before, during, and after* it.

- Runs unprivileged as your normal user — no root, no daemon service needed
- No network listener, no telemetry, nothing leaves the machine
- Correlates by timestamp only; flags are observations, not proven causes

## Build & test

```sh
cargo build --release
cargo test
```

## Usage

```sh
# Record until Ctrl-C (default DB: ~/.local/share/echest/echest.db)
./target/release/echest record

# Inspect past sessions
./target/release/echest status                       # sessions + integrity check
./target/release/echest timeline --limit 100         # chronological metrics+events
./target/release/echest timeline --since 10 --until 60 --metric cpu.user_ticks
./target/release/echest report                       # flags, peaks, top processes, gaps
./target/release/echest watch                        # live summary, refreshes every 2s
./target/release/echest prune --keep-sessions 5      # retention (required flag)

# Run continuously in the background, bounded storage:
./target/release/echest record --keep-sessions 20
```

Or install a systemd user service (see `contrib/echest.service`):

```sh
cargo install --path .
cp contrib/echest.service ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now echest
```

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
