//! `echest timeline`, and the row loading the TUI shares with it.

use std::io::Write;
use std::path::Path;
use rusqlite::Connection;
use crate::db::{latest_session, open_db_readonly};
use crate::output::{CmdResult, json_escape, json_num, printable};
use crate::time::fmt_time;

#[derive(Default)]
pub struct TimelineRow {
    pub id: i64, // series for a metric, row id for an event; unique only together with elapsed
    pub elapsed: i64, pub wall: i64, pub is_metric: bool, pub name: String,
    pub value: Option<f64>, pub quality: String, pub labels: String, pub source: String, pub payload: String,
}
#[derive(Default, Clone, PartialEq)]
pub struct TimelineFilter { pub since_ns: Option<i64>, pub until_ns: Option<i64>, pub metric: Option<String>, pub kind: Option<String> }
/// Metrics and events of a session merged in time order. Each table gives up
/// to `limit`+1 matching rows (the extra one reveals truncation), so callers
/// must cut the result: at the end, or at the start when `newest` asked for the
/// last rows instead of the first.
pub fn load_timeline(conn: &Connection, session: i64, limit: usize, newest: bool, f: &TimelineFilter) -> Result<Vec<TimelineRow>, Box<dyn std::error::Error>> {
    use rusqlite::types::Value;
    let mut out = Vec::new();
    let order = if newest { "DESC" } else { "ASC" };
    // Saturating: `limit as i64 + 1` wraps to 0 (empty output) for extreme limits.
    let fetch = i64::try_from(limit).unwrap_or(i64::MAX - 1) + 1;
    // Filters are applied in SQL before LIMIT, so --limit counts matching rows only.
    // A metric filter empties events and vice versa (AND semantics across types).
    // --kind metric|event are type filters, not event-kind names.
    let (want_metric, want_event) = match f.kind.as_deref() {
        Some("metric") => (true, false),
        Some("event") => (false, true),
        _ => (true, true),
    };
    let kind_match = match f.kind.as_deref() { Some("metric") | Some("event") | None => None, Some(k) => Some(k) };
    let (mut msql, mut mvals) = ("SELECT s.elapsed_ns,s.wall_shift_ms,n.metric,s.value,n.labels,n.id FROM samples s CROSS JOIN series n ON n.id=s.series_id WHERE s.session_id=?1".to_string(), vec![Value::Integer(session)]);
    if let Some(s) = f.since_ns { msql += &format!(" AND s.elapsed_ns>=?{}", mvals.len() + 1); mvals.push(s.into()); }
    if let Some(s) = f.until_ns { msql += &format!(" AND s.elapsed_ns<=?{}", mvals.len() + 1); mvals.push(s.into()); }
    if !want_metric || kind_match.is_some() { msql += " AND 1=0"; }
    if let Some(m) = &f.metric { msql += &format!(" AND s.series_id IN (SELECT id FROM series WHERE session_id=?1 AND metric=?{})", mvals.len() + 1); mvals.push(m.clone().into()); }
    msql += &format!(" ORDER BY s.elapsed_ns {order},s.series_id {order} LIMIT ?{}", mvals.len() + 1);
    mvals.push(fetch.into()); // +1 row detects truncation in cmd_timeline
    let started: i64 = conn.query_row("SELECT started_at_unix_ns FROM sessions WHERE id=?1", [session], |r| r.get(0))?;
    let mut st = conn.prepare(&msql)?;
    let rows = st.query_map(rusqlite::params_from_iter(mvals.iter()), |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?, r.get::<_, Option<f64>>(3)?, r.get::<_, String>(4)?, r.get::<_, i64>(5)?)))?;
    for r in rows {
        let (el, shift_ms, metric, v, labels, id) = r?;
        let wall = started + el + shift_ms * 1_000_000;
        let q = if v.is_some() { "ok" } else { "unavailable" }.to_string();
        out.push(TimelineRow { id, elapsed: el, wall, is_metric: true, name: metric, value: v, quality: q, labels, ..Default::default() });
    }
    drop(st);
    let (mut esql, mut evals) = ("SELECT elapsed_ns,wall_unix_ns,kind,source,payload,id FROM events WHERE session_id=?1".to_string(), vec![Value::Integer(session)]);
    if let Some(s) = f.since_ns { esql += &format!(" AND elapsed_ns>=?{}", evals.len() + 1); evals.push(s.into()); }
    if let Some(s) = f.until_ns { esql += &format!(" AND elapsed_ns<=?{}", evals.len() + 1); evals.push(s.into()); }
    if !want_event || f.metric.is_some() { esql += " AND 1=0"; }
    if let Some(k) = kind_match { esql += &format!(" AND kind=?{}", evals.len() + 1); evals.push(k.to_string().into()); }
    esql += &format!(" ORDER BY elapsed_ns {order},id {order} LIMIT ?{}", evals.len() + 1);
    evals.push(fetch.into());
    let mut st = conn.prepare(&esql)?;
    let rows = st.query_map(rusqlite::params_from_iter(evals.iter()), |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, String>(4)?, r.get::<_, i64>(5)?)))?;
    for r in rows {
        let (el, wall, kind, src, payload, id) = r?;
        out.push(TimelineRow { id, elapsed: el, wall, is_metric: false, name: kind, source: src, payload, ..Default::default() });
    }
    // Total order: ties on elapsed_ns must not depend on SQLite row order,
    // or --limit would cut them arbitrarily.
    out.sort_by(|a, b| a.elapsed.cmp(&b.elapsed).then(a.wall.cmp(&b.wall)).then(b.is_metric.cmp(&a.is_metric)).then(a.name.cmp(&b.name)).then(a.id.cmp(&b.id)));
    Ok(out)
}
/// Print the first `limit` matching rows as text or JSON.
pub fn cmd_timeline(path: &Path, session: Option<i64>, limit: usize, json: bool, filter: &TimelineFilter, out: &mut impl Write) -> CmdResult {
    let conn = open_db_readonly(path)?;
    let session = latest_session(&conn, session)?;
    if session == 0 {
        outln!(out, "{}", if json { "[]" } else { "no sessions" });
        return Ok(());
    }
    let rows = load_timeline(&conn, session, limit, false, filter)?;
    if rows.len() > limit {
        eprintln!("note: timeline truncated at {limit} rows; raise --limit to see more");
    }
    if json {
        // Machine-readable output: timeline and status only; `report` stays human-readable prose.
        let items: Vec<String> = rows.iter().take(limit).map(|r| {
            if r.is_metric {
                let v = json_num(r.value);
                format!("{{\"elapsed_ns\":{},\"wall_unix_ns\":{},\"type\":\"metric\",\"metric\":\"{}\",\"value\":{v},\"quality\":\"{}\",\"labels\":\"{}\"}}",
                    r.elapsed, r.wall, json_escape(&r.name), json_escape(&r.quality), json_escape(&r.labels))
            } else {
                format!("{{\"elapsed_ns\":{},\"wall_unix_ns\":{},\"type\":\"event\",\"kind\":\"{}\",\"source\":\"{}\",\"payload\":\"{}\"}}",
                    r.elapsed, r.wall, json_escape(&r.name), json_escape(&r.source), json_escape(&r.payload))
            }
        }).collect();
        outln!(out, "[{}]", items.join(","));
    } else {
        for r in rows.iter().take(limit) {
            // Text form built only here: JSON mode never pays for it.
            let text = if r.is_metric {
                let val = r.value.map(|x| format!("{x}")).unwrap_or_else(|| "MISSING".into());
                format!("METRIC {}={} q={} {}", r.name, val, r.quality, r.labels)
            } else {
                format!("EVENT {} src={} {}", r.name, r.source, r.payload)
            };
            let text = printable(&text);
            outln!(out, "+{:>6}.{:<03}s {} {}", r.elapsed / 1_000_000_000, (r.elapsed % 1_000_000_000) / 1_000_000, fmt_time(r.wall), text);
        }
    }
    Ok(())
}
