//! `echest timeline`, and the row loading the TUI shares with it.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::io::Write;
use std::path::Path;
use std::rc::Rc;
use rusqlite::{Connection, params};
use rusqlite::types::Value;
use crate::db::{TickWalk, series_ids, latest_session, open_snapshot};
use crate::output::{CmdResult, json_escape, json_num, printable};
use crate::time::fmt_time;

/// A reading or an event. Name and labels are shared between the readings of a
/// series: there are up to 50k rows in the TUI, but few different names.
#[derive(Default)]
pub struct TimelineRow {
    pub id: i64, // series for a metric, row id for an event; unique only together with elapsed
    pub elapsed: i64, pub wall: i64, pub is_metric: bool, pub name: Rc<str>,
    pub value: Option<f64>, pub labels: Rc<str>, pub source: String, pub payload: String,
}
impl TimelineRow {
    /// Only for metrics: a reading without a value could not be taken.
    pub fn quality(&self) -> &'static str { if self.value.is_some() { "ok" } else { "unavailable" } }
}
#[derive(Default, Clone, PartialEq)]
pub struct TimelineFilter { pub since_ns: Option<i64>, pub until_ns: Option<i64>, pub metric: Option<String>, pub kind: Option<String> }
/// Up to this many series are looked up second by second; more are found by
/// reading everything. Each costs a seek per second, a second holds ~80 rows.
const MAX_WALKED_SERIES: usize = 8;
/// The first (or `newest`) `limit` readings that match, in that order.
fn load_metrics(conn: &Connection, session: i64, limit: usize, newest: bool, f: &TimelineFilter) -> rusqlite::Result<Vec<TimelineRow>> {
    let started: i64 = conn.query_row("SELECT started_at_unix_ns FROM sessions WHERE id=?1", [session], |r| r.get(0))?;
    let (since, until) = (f.since_ns.unwrap_or(i64::MIN), f.until_ns.unwrap_or(i64::MAX));
    let mut out = Vec::new();
    // Names are fetched when a series first shows up: a short listing of a
    // session with thousands of processes needs only a few of them.
    let mut names: HashMap<i64, (Rc<str>, Rc<str>)> = HashMap::new();
    let mut name_of = conn.prepare_cached("SELECT metric,labels FROM series WHERE id=?1")?;
    let mut row = |elapsed: i64, id: i64, value: Option<f64>, shift_ms: i64| -> rusqlite::Result<TimelineRow> {
        let (name, labels) = match names.entry(id) {
            Entry::Occupied(e) => e.get().clone(),
            Entry::Vacant(e) => e.insert(name_of.query_row([id], |r| Ok((r.get(0)?, r.get(1)?)))?).clone(),
        };
        Ok(TimelineRow { id, elapsed, wall: started + elapsed + shift_ms * 1_000_000, is_metric: true, name, value, labels, ..Default::default() })
    };
    let mut ids = match &f.metric { Some(m) => series_ids(conn, session, m)?, None => Vec::new() };
    if f.metric.is_some() && ids.is_empty() { return Ok(out); }
    if !ids.is_empty() && ids.len() <= MAX_WALKED_SERIES {
        if newest { ids.reverse(); }
        let mut walk = TickWalk::new(conn, session, newest)?;
        // One outside the range, because next() starts after the given moment.
        let mut at = if newest { until.saturating_add(1) } else { since.saturating_sub(1) };
        while let Some(t) = walk.next(at)?.filter(|t| (since..=until).contains(t)) {
            at = t;
            for &id in &ids {
                if out.len() >= limit { return Ok(out); }
                if let Some((value, shift_ms)) = walk.get(t, id)? { out.push(row(t, id, value, shift_ms)?); }
            }
        }
        return Ok(out);
    }
    let order = if newest { "DESC" } else { "ASC" };
    let only = if ids.is_empty() { "" } else { "AND series_id IN (SELECT id FROM series WHERE session_id=?1 AND metric=?5)" };
    let mut st = conn.prepare(&format!("SELECT elapsed_ns,series_id,value,wall_shift_ms FROM samples
        WHERE session_id=?1 AND elapsed_ns>=?2 AND elapsed_ns<=?3 {only} ORDER BY elapsed_ns {order},series_id {order} LIMIT ?4"))?;
    let fetch = i64::try_from(limit).unwrap_or(i64::MAX);
    let mut rows = match &f.metric {
        Some(m) => st.query(params![session, since, until, fetch, m])?,
        None => st.query(params![session, since, until, fetch])?,
    };
    while let Some(r) = rows.next()? { out.push(row(r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)?); }
    Ok(out)
}
/// Metrics and events of a session merged in time order. Each table gives up
/// to `limit`+1 matching rows (the extra one reveals truncation), so callers
/// must cut the result: at the end, or at the start when `newest` asked for the
/// last rows instead of the first.
pub fn load_timeline(conn: &Connection, session: i64, limit: usize, newest: bool, f: &TimelineFilter) -> Result<Vec<TimelineRow>, Box<dyn std::error::Error>> {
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
    if want_metric && kind_match.is_none() {
        out = load_metrics(conn, session, limit.saturating_add(1), newest, f)?; // +1 row detects truncation in cmd_timeline
        if newest { out.reverse(); }
    }
    // With that many metrics, events further away than the last of them would
    // be cut off by the caller: don't load a whole session's worth of them.
    let (mut since_ns, mut until_ns) = (f.since_ns, f.until_ns);
    if out.len() > limit {
        if newest { since_ns = out.first().map(|r| r.elapsed); } else { until_ns = out.last().map(|r| r.elapsed); }
    }
    let (mut esql, mut evals) = ("SELECT elapsed_ns,wall_unix_ns,kind,source,payload,id FROM events WHERE session_id=?1".to_string(), vec![Value::Integer(session)]);
    if let Some(s) = since_ns { esql += &format!(" AND elapsed_ns>=?{}", evals.len() + 1); evals.push(s.into()); }
    if let Some(s) = until_ns { esql += &format!(" AND elapsed_ns<=?{}", evals.len() + 1); evals.push(s.into()); }
    if !want_event || f.metric.is_some() { esql += " AND 1=0"; }
    if let Some(k) = kind_match { esql += &format!(" AND kind=?{}", evals.len() + 1); evals.push(k.to_string().into()); }
    esql += &format!(" ORDER BY elapsed_ns {order},id {order} LIMIT ?{}", evals.len() + 1);
    evals.push(fetch.into());
    let mut st = conn.prepare(&esql)?;
    let rows = st.query_map(rusqlite::params_from_iter(evals.iter()), |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, String>(4)?, r.get::<_, i64>(5)?)))?;
    for r in rows {
        let (el, wall, kind, src, payload, id) = r?;
        out.push(TimelineRow { id, elapsed: el, wall, is_metric: false, name: kind.into(), source: src, payload, ..Default::default() });
    }
    // Total order: ties on elapsed_ns must not depend on SQLite row order,
    // or --limit would cut them arbitrarily.
    out.sort_by(|a, b| a.elapsed.cmp(&b.elapsed).then(a.wall.cmp(&b.wall)).then(b.is_metric.cmp(&a.is_metric)).then(a.name.cmp(&b.name)).then(a.id.cmp(&b.id)));
    Ok(out)
}
/// Print the first `limit` matching rows as text or JSON.
pub fn cmd_timeline(path: &Path, session: Option<i64>, limit: usize, json: bool, filter: &TimelineFilter, out: &mut impl Write) -> CmdResult {
    let conn = open_snapshot(path)?;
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
        write!(out, "[")?;
        for (i, r) in rows.iter().take(limit).enumerate() {
            if i > 0 { write!(out, ",")?; }
            write!(out, "{{\"elapsed_ns\":{},\"wall_unix_ns\":{},", r.elapsed, r.wall)?;
            if r.is_metric {
                write!(out, "\"type\":\"metric\",\"metric\":\"{}\",\"value\":{},\"quality\":\"{}\",\"labels\":\"{}\"}}",
                    json_escape(&r.name), json_num(r.value), r.quality(), json_escape(&r.labels))?;
            } else {
                write!(out, "\"type\":\"event\",\"kind\":\"{}\",\"source\":\"{}\",\"payload\":\"{}\"}}",
                    json_escape(&r.name), json_escape(&r.source), json_escape(&r.payload))?;
            }
        }
        outln!(out, "]");
    } else {
        for r in rows.iter().take(limit) {
            // Text form built only here: JSON mode never pays for it.
            let text = if r.is_metric {
                let val = r.value.map(|x| format!("{x}")).unwrap_or_else(|| "MISSING".into());
                format!("METRIC {}={} q={} {}", r.name, val, r.quality(), r.labels)
            } else {
                format!("EVENT {} src={} {}", r.name, r.source, r.payload)
            };
            let text = printable(&text);
            outln!(out, "+{:>6}.{:<03}s {} {}", r.elapsed / 1_000_000_000, (r.elapsed % 1_000_000_000) / 1_000_000, fmt_time(r.wall), text);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    /// Few series are found by walking the seconds, many by a scan. Both must
    /// return the same rows, in both directions, with bounds and limits.
    #[test]
    fn walking_and_scanning_find_the_same_rows() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(crate::db::SCHEMA).unwrap();
        // 200 seconds; "few" has 2 series, "many" the same readings in series
        // 1 and 2 plus 10 series that stay empty. Every third reading failed.
        conn.execute_batch("INSERT INTO sessions(id,started_at_unix_ns,schema_version) VALUES(1,1000,2),(2,1000,2);
            WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<12)
            INSERT INTO series(id,session_id,metric,labels,unit) SELECT 100+i,1,CASE WHEN i<=2 THEN 'x' ELSE 'other' END,'l'||i,'' FROM n
            UNION ALL SELECT 200+i,2,'x','l'||i,'' FROM n;
            WITH RECURSIVE t(i) AS (SELECT 0 UNION ALL SELECT i+1 FROM t WHERE i<199)
            INSERT INTO samples(session_id,elapsed_ns,series_id,value,wall_shift_ms)
            SELECT s.session_id,t.i*10,s.id,CASE WHEN t.i%3 THEN t.i END,t.i%2 FROM t JOIN series s
            WHERE s.labels IN ('l1','l2') OR s.metric='other';").unwrap();
        let key = |rows: Vec<TimelineRow>| rows.iter().map(|r| (r.elapsed, r.wall, r.id % 100, r.value, r.name.to_string(), r.labels.to_string())).collect::<Vec<_>>();
        for newest in [false, true] {
            for (since_ns, until_ns) in [(None, None), (Some(500), None), (None, Some(500)), (Some(500), Some(505)), (Some(0), Some(0)), (Some(5000), None)] {
                for limit in [0, 1, 3, 1000] {
                    let f = TimelineFilter { since_ns, until_ns, metric: Some("x".into()), kind: None };
                    let walked = key(load_metrics(&conn, 1, limit, newest, &f).unwrap());
                    let scanned = key(load_metrics(&conn, 2, limit, newest, &f).unwrap());
                    assert_eq!(walked, scanned, "newest={newest} {since_ns:?}..{until_ns:?} limit={limit}");
                    assert!(walked.len() <= limit);
                }
            }
        }
        let all = load_metrics(&conn, 1, 1000, false, &TimelineFilter { metric: Some("x".into()), ..Default::default() }).unwrap();
        assert_eq!(all.len(), 400);
        assert!(load_metrics(&conn, 1, 9, false, &TimelineFilter { metric: Some("nope".into()), ..Default::default() }).unwrap().is_empty());
    }
}
