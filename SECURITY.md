# Security and Privacy

## Goals

BlackBox should run as an ordinary desktop process and keep collected data under the user's control:
- no root requirement or privileged service;
- no network listener, telemetry, or remote upload;
- local storage with restrictive permissions;
- bounded resource consumption;
- minimal collection of identifying data.

## Collection defaults

Do not collect by default:
- process command-line arguments or environment variables;
- credentials, tokens, or secret files;
- full window titles;
- file contents or arbitrary user documents;
- browser history or unrelated application activity.

Basic process metadata, PIDs, interface names, sensor names, and desktop event metadata may still reveal user activity. Document exact fields before enabling collectors. Future opt-in collection must be explicit and easy to disable.

## Privileges

Run as the current user. Do not use `sudo`, request capabilities, install kernel modules, load eBPF programs, or add privileged tracing in the initial scope. Permission failures are missing data, not a reason to escalate privileges.

## Network behavior

No network feature is in the initial scope. Do not transmit collected information, start a listening socket, or depend on a cloud service. Hyprland IPC uses a local Unix-domain socket. Review dependencies for unexpected network-capable features and test normal operation for outbound connections.

## Storage

Store data under a user-owned application data directory with restrictive permissions. Do not overwrite unrelated files during initialization. Use parameterized SQL, validate database paths, handle symlinks deliberately, and make retention/deletion behavior clear.

Do not claim secure erasure: deleting rows or files does not guarantee forensic removal from storage media or backups.

## Resource-exhaustion protection

Bound queues, event payloads, reconnect frequency, per-process state, database growth, and retention. Report dropped observations and storage pressure.

## Failure handling

Malformed kernel/socket input must not cause normal-operation panics. Validate lengths, numbers, framing, and enum values. Avoid leaking sensitive payloads into logs. Surface database errors and never report a sample as recorded until its transaction commits.

## Threat model and limitations

BlackBox is not a security boundary or tamper-proof audit system. A process with the same user privileges may read or alter its files. A compromised kernel can falsify observations. Capture cannot be guaranteed during a complete system lockup, power loss, or storage failure. Reports must state gaps and limitations.

Known operational limits:

- **hidepid / multi-user:** under `hidepid=2`, `/proc` exposes only your own processes; other users' processes are invisible or read as zeroes. Labels carry no uid.
- **OOM:** the recorder is an ordinary unprivileged process and can itself be OOM-killed during a genuine memory-exhaustion incident (unprivileged processes cannot lower their `oom_score_adj`). The gap is visible afterwards as an interrupted session.
- **Desktop scope:** Hyprland events only. Other compositors (GNOME/KDE/Sway) yield metrics without desktop events.
- **Disk full:** writes back off exponentially (1s→60s) and dropped rows are counted (`storage_dropped`), but nothing is persisted while full. Retention pruning runs at recorder startup, not continuously.

## Release review

Review collected fields/defaults, file permissions, dependency changes, SQL parameterization, log output, retention/deletion behavior, and disk-full/read-only-storage handling.
