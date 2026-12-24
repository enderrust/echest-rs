//! `echest status`.

use std::collections::HashMap;
use std::io::Write;
use std::path::Path;
use crate::db::open_db_readonly;
use crate::output::{CmdResult, json_escape};
use crate::time::fmt_time;

/// List sessions; with `full_integrity` also check the whole file.
pub fn cmd_status(path: &Path, json: bool, full_integrity: bool, out: &mut impl Write) -> CmdResult {
    let conn = open_db_readonly(path)?;
    // Integrity scans read every page (full) or most of it (quick): a routine
    // status probe must not pay that on a large DB. Only --integrity runs one.
    let integ: String = if full_integrity {
        // The pragma yields one row per problem: keep them all, not just the first.
        let mut st = conn.prepare("PRAGMA integrity_check")?;
        let rows = st.query_map([], |r| r.get::<_, String>(0))?;
        let mut all = Vec::new();
        for r in rows { all.push(r?); }
        all.join("; ")
    } else {
        "skipped".to_string()
    };
    let corrupt = full_integrity && integ != "ok";
    let integ_mode = if full_integrity { "full" } else { "skipped" };
    type SessionRow = (i64, i64, Option<i64>, i64, i64, i64, i64); // id,start,end,dropped,inserted,metrics,events
    let mut sessions: Vec<SessionRow> = Vec::new();
    let counts = |sql: &str| -> Result<HashMap<i64, i64>, Box<dyn std::error::Error>> {
        let mut map = HashMap::new();
        let mut st = conn.prepare(sql)?;
        let rows = st.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?;
        for r in rows { let (id, n) = r?; map.insert(id, n); }
        Ok(map)
    };
    // Closed sessions store their per-type counts (written at close); only
    // the OPEN session's counters can lag, so only it needs a real COUNT.
    let mcounts = counts("SELECT session_id,COUNT(*) FROM metrics WHERE session_id IN (SELECT id FROM sessions WHERE ended_at_unix_ns IS NULL) GROUP BY session_id")?;
    let ecounts = counts("SELECT session_id,COUNT(*) FROM events WHERE session_id IN (SELECT id FROM sessions WHERE ended_at_unix_ns IS NULL) GROUP BY session_id")?;
    {
        let mut st = conn.prepare("SELECT id,started_at_unix_ns,ended_at_unix_ns,dropped_samples,inserted_samples,metrics_count,events_count FROM sessions ORDER BY id")?;
        let rows = st.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, Option<i64>>(2)?, r.get::<_, i64>(3)?, r.get::<_, i64>(4)?, r.get::<_, i64>(5)?, r.get::<_, i64>(6)?)))?;
        for r in rows {
            let (id, started, ended, dropped, inserted, stored_m, stored_e) = r?;
            let (mc, ec) = if ended.is_none() {
                (mcounts.get(&id).copied().unwrap_or(0), ecounts.get(&id).copied().unwrap_or(0))
            } else {
                (stored_m, stored_e)
            };
            // An OPEN session's stored counters lag until the next checkpoint;
            // show the actual row count so live health is never reported as 0.
            let shown_inserted = if ended.is_none() { mc + ec } else { inserted };
            sessions.push((id, started, ended, dropped, shown_inserted, mc, ec));
        }
    }
    if json {
        let items: Vec<String> = sessions.iter().map(|(id, started, ended, dropped, inserted, n, e)| {
            format!("{{\"id\":{id},\"started_at_unix_ns\":{started},\"ended_at_unix_ns\":{},\"metrics\":{n},\"events\":{e},\"inserted_samples\":{inserted},\"dropped_events\":{dropped}}}",
                ended.map(|v| v.to_string()).unwrap_or_else(|| "null".into()))
        }).collect();
        outln!(out, "{{\"db\":\"{}\",\"integrity_check\":\"{}\",\"integrity_mode\":\"{integ_mode}\",\"sessions\":[{}]}}", json_escape(&path.display().to_string()), json_escape(&integ), items.join(","));
    } else {
        outln!(out, "db={} integrity_check={integ}", path.display());
        for (id, started, ended, dropped, inserted, n, e) in &sessions {
            outln!(out, "session={id} start={} end={} metrics={n} events={e} inserted={inserted} dropped_events={dropped}",
                fmt_time(*started), ended.map(fmt_time).unwrap_or_else(|| "OPEN/interrupted".into()));
        }
    }
    // Corruption must be loud: a health check that prints problems but
    // exits 0 is how a broken recorder stays unnoticed.
    if corrupt { return Err(format!("integrity check failed: {integ}").into()); }
    Ok(())
}
