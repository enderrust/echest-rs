# Echest

**Your Linux desktop froze. Echest helps you find out what was happening when it did.**

[![CI](https://github.com/enderrust/echest-rs/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/enderrust/echest-rs/actions/workflows/ci.yml)

Echest is a small background recorder for your own machine. It logs CPU,
memory, disk, network, temperatures, processes and Hyprland events to a local
SQLite file, so you can look back after a slowdown, freeze or crash.

![Echest's terminal UI: filtering a recorded session down to memory pressure, finding the process behind it, then opening the globe view](docs/tui.gif)

- **No root.** It runs as your normal user.
- **Nothing leaves your machine.** No network listener, no telemetry.
- **Limited disk use.** Old sessions are deleted once the database passes 512 MB.
- **Survives being killed.** The next start recovers the interrupted session.

> **Status:** experimental personal project. It works on my machine, updates
> are not guaranteed.

## Install

You need Linux, [rustup](https://rustup.rs) and a C compiler (SQLite is built
in). There are no prebuilt downloads yet.

```sh
git clone https://github.com/enderrust/echest-rs.git
cd echest-rs
./scripts/install.sh
```

The script builds Echest, puts it in `~/.cargo/bin`, and starts a systemd user
service that records from every login. For running it by hand, updating or
uninstalling, see [docs/install.md](docs/install.md).

## What caused that freeze?

With the recorder running, use your computer as usual. After a freeze, run:

```sh
echest freeze
```

This is real output from a stall I caused on purpose, by pushing a sandbox over
its memory limit (first of two stalls shown):

```text
## stall 1 at 2026-12-24 18:01:39Z (+26.0s), lasted 8.2s
  psi memory full: 6.5s stalled
  psi io full: 0.0s stalled
  psi cpu some: 0.0s stalled
  cpu busy: 5%
  swap in: +4
  major faults: +4
  likely: memory full pressure
  look closer: echest tui --session 1 --since 16 --until 44
```

The CPU was idle and the disk was quiet, but for 6.5 of those 8.2 seconds work
was stuck waiting for memory. That is the cause.

A **stall** means even Echest could not run. A **slowdown** means it could, but
everything else was mostly waiting for memory.

Run the `look closer` command to see which processes were active around that
time. The GIF above shows the same recording.

## Commands

| Command | What it does |
|---|---|
| `echest record` | Record until Ctrl-C. The service runs this for you. |
| `echest freeze` | Find stalls and their likely causes |
| `echest tui` | Browse a session: filter, sort, bookmark, spin the globe |
| `echest report` | Summary: peaks, top processes, events |
| `echest timeline` | Print raw samples and events, with filters |
| `echest watch` | Live summary, refreshed every 2 seconds |
| `echest status` | List sessions; `--integrity` checks the database |
| `echest export` | Copy one session into its own `.db` file |
| `echest prune --keep-sessions N` | Delete all but the newest N sessions |
| `echest upgrade --db FILE` | Convert an export or backup from an older version |

Queries use the latest session unless you pass `--session ID`. Times are in UTC.
Run `echest --help` for every flag, and press `?` in the TUI for its keys.

## Privacy

Everything is stored in `~/.local/share/echest/echest.db`, readable only by you
(`0600`).

**Recorded:** system metrics, process names and IDs, Hyprland events including
app names and workspaces, and system journal messages at warning level or above.

**Not collected:** window titles, environment variables, or process command
lines.

**Journal messages are saved word for word.** They can include your hostname,
file paths, or anything else a program logged, so check an exported session
before you share it. To leave them out, record with `--no-journal`; for the
service, see [docs/install.md](docs/install.md#storage).

## Limitations

- `freeze` finds moments when Echest itself could not run, and long memory
  pressure. A stutter from a busy disk, the CPU or the graphics driver can go
  unnoticed; use `tui` or `report` for those.
- It matches things by time. That points to likely causes, not proof.
- It cannot explain kernel panics.
- Desktop events are Hyprland only. The other metrics work on any Linux desktop.
- The size limit is checked when a session starts: at login, once a day, and
  after about 128 MB of data. The database can go a little over 512 MB in
  between.

## How it works

Echest reads `/proc` and `/sys` directly, follows Hyprland's event socket, and
runs one `journalctl --follow` process for warnings. Samples are written about
once a second to SQLite in WAL mode. Each metric name is stored once per
session and process counters only when they change, so a day of recording takes
about 250 MB. If a write fails, Echest retries with a
growing delay and counts what it lost.

## Development

```sh
cargo test
cargo clippy --all-targets -- -D warnings
```

The Rust version is pinned in `rust-toolchain.toml`. The only dependencies are
`rusqlite` and `libc`; the TUI is written from scratch.

## License

[MIT](LICENSE)
