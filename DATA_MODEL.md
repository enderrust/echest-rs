# Data Model

## Core entities

### Session
One uninterrupted BlackBox run. Implemented fields (schema v1):
- `id`: unique identifier (AUTOINCREMENT);
- `started_at_unix_ns`: wall-clock start;
- `ended_at_unix_ns`: nullable until closed (NULL = OPEN/interrupted);
- `schema_version`: always 1 in v1 (also mirrored in `PRAGMA user_version`);
- `dropped_samples` / `inserted_samples`: recorder accounting counters.

No host metadata is stored in v1 (no hostname, username, or serials).

Do not store usernames, serial numbers, or identifying host data by default.

### Metric sample
A timestamped measurement with:
- session ID;
- monotonic elapsed nanoseconds from the session origin;
- wall-clock timestamp;
- stable metric identifier;
- numeric value (nullable) and defined unit;
- source-quality status (`ok` / `unavailable`);
- `labels`: bounded key=value dimensions (e.g. `pid=… starttime=…`, `dev=…`, `iface=…`).

Do not encode missing/invalid readings as zero. Represent unavailable values and collection errors explicitly.

### Event
A discrete observation with:
- event ID and session ID;
- monotonic and wall-clock timestamps;
- event kind and source;
- bounded, structured, versionable payload containing only required fields.

Avoid arbitrary unbounded text payloads.

### Incident
A derived grouping of metrics/events around a time window. Initially it may be calculated on demand. Identify its trigger, time range, rules, and limitations. Never present it as a proven root cause.

## Time and ordering

Use monotonic elapsed time for ordering and duration calculations inside one session. Store wall-clock time for human-readable output and correlation with external logs. Wall-clock time can move backward or forward; monotonic values are meaningful only within their originating session.

## Process identity and privacy

PIDs can be reused. Pair a PID with a process start-time value to distinguish process lifetimes. Do not store command-line arguments or environment variables. Treat process command names as potentially identifying metadata and document the choice.

## Initial metric families

- CPU: raw aggregate counters and/or derived utilization with documented provenance.
- Memory: total, available, swap totals/use.
- Process: selected per-process counters and lifecycle observations.
- Disk: read/write counters and operation counts.
- Network: per-interface byte and packet counters.
- Thermal: available sensor values, optional.
- Battery: state/capacity/power values where exposed, optional.

Prefer raw counters when that enables correct later derivation. Document formulas and behavior across counter resets or missing samples.

## SQLite design direction

Support session-scoped time-range queries, metric/time lookup, event-type/time lookup, retention by session or age, and explicit schema migrations. Index only measured query paths. Use parameterized SQL and batched transactions. Keep one logical writer initially. Select journal/synchronous settings only after recovery and performance tests.

## Data quality

Distinguish valid observation, temporarily unavailable source, unsupported source, parse failure, permission/I/O error, and sample dropped before persistence. A missing sample is not zero. Reports must show gaps and collection-health counters.

## Schema evolution

Version the schema from the first persistent prototype. Test migrations from every supported prior version. A failed migration must not silently destroy history. Final table layout/indexes depend on representative query and write tests.
