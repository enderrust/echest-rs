//! `echest export`.

use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use rusqlite::{Connection, params};
use crate::db::{SCHEMA, SCHEMA_VERSION, create_private_file, latest_session, open_db_readonly};

/// Percent-encode a path into a SQLite URI (`file:...?mode=ro`). Only
/// unreserved characters and '/' stay literal; everything else (space, '?',
/// '#', '%', non-ASCII bytes) is escaped so a path can never inject options.
fn sqlite_uri(path: &Path, mode: &str) -> String {
    let mut u = String::from("file:");
    for &b in path.as_os_str().as_bytes() {
        match b {
            b'/' | b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => u.push(b as char),
            _ => u.push_str(&format!("%{b:02X}")),
        }
    }
    u.push_str("?mode=");
    u.push_str(mode);
    u
}
/// Remove a failed export's temporary files, passing the error through.
fn cleanup_tmp(tmp: &Path, e: Box<dyn std::error::Error>) -> Box<dyn std::error::Error> {
    let _ = std::fs::remove_file(tmp);
    for suffix in ["-wal", "-shm"] {
        let mut p = tmp.as_os_str().to_os_string();
        p.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(p));
    }
    e
}
/// Export one session as a standalone single-file DB (no WAL sidecars to
/// copy): create the schema in a temp DB, ATTACH it, INSERT..SELECT the
/// wanted session's rows, detach, leave rollback-journal mode, rename.
/// Copying the whole DB twice (VACUUM INTO + VACUUM) scaled with the source,
/// not with the exported session.
pub fn cmd_export(path: &Path, want: Option<i64>, out: Option<PathBuf>) -> Result<(), Box<dyn std::error::Error>> {
    let src = open_db_readonly(path)?;
    let session = latest_session(&src, want)?;
    if session == 0 { return Err("no sessions to export".into()); }
    let out = out.unwrap_or_else(|| PathBuf::from(format!("echest-session-{session}.db")));
    if out.exists() { return Err(format!("output already exists: {}", out.display()).into()); }
    // Build beside the destination so the final rename is atomic: a mid-way
    // failure must never leave a plausible-looking full copy at `out`.
    let mut tmp_os = out.clone().into_os_string();
    tmp_os.push(format!(".tmp-{}", std::process::id()));
    let tmp = PathBuf::from(tmp_os);
    let _ = std::fs::remove_file(&tmp);
    let res = (|| -> Result<(), Box<dyn std::error::Error>> {
        // Output connection is writable; the source is attached read-only via
        // a URI so copying rows can never touch the live database.
        create_private_file(&tmp)?;
        let dest = Connection::open_with_flags(&tmp, rusqlite::OpenFlags::default() | rusqlite::OpenFlags::SQLITE_OPEN_URI)?;
        dest.execute_batch("PRAGMA busy_timeout=5000; PRAGMA journal_mode=DELETE;")?;
        dest.execute_batch(SCHEMA)?;
        dest.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        let src_uri = sqlite_uri(path, "ro");
        let src_uri = src_uri.replace('\'', "''"); // SQL string escaping
        dest.execute_batch(&format!("ATTACH DATABASE '{src_uri}' AS src;"))?;
        // One transaction: the three copies see the same snapshot of a database
        // that may still be recording.
        dest.execute_batch("BEGIN;")?;
        let copy = (|| -> Result<(), Box<dyn std::error::Error>> {
            dest.execute("INSERT INTO main.sessions(id,started_at_unix_ns,ended_at_unix_ns,schema_version,dropped_samples,inserted_samples,metrics_count,events_count) SELECT id,started_at_unix_ns,ended_at_unix_ns,schema_version,dropped_samples,inserted_samples,metrics_count,events_count FROM src.sessions WHERE id=?1", params![session])?;
            dest.execute("INSERT INTO main.series SELECT * FROM src.series WHERE session_id=?1", params![session])?;
            dest.execute("INSERT INTO main.samples SELECT * FROM src.samples WHERE session_id=?1", params![session])?;
            dest.execute("INSERT INTO main.events(id,session_id,elapsed_ns,wall_unix_ns,kind,source,payload) SELECT id,session_id,elapsed_ns,wall_unix_ns,kind,source,payload FROM src.events WHERE session_id=?1", params![session])?;
            Ok(())
        })();
        let ended = dest.execute_batch(if copy.is_ok() { "COMMIT;" } else { "ROLLBACK;" });
        let detached = dest.execute_batch("DETACH DATABASE src;");
        copy?;
        ended?;
        detached?;
        // A true single-file DB: rollback journal mode, no sidecars.
        let mode: String = dest.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
        if mode != "delete" { return Err(format!("could not leave WAL mode (journal_mode={mode})").into()); }
        drop(dest);
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
        if out.exists() { return Err(format!("output appeared while exporting: {}", out.display()).into()); }
        std::fs::rename(&tmp, &out)?;
        Ok(())
    })();
    res.map_err(|e| cleanup_tmp(&tmp, e))?;
    log_out!("exported session={session} to {}", out.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sqlite_uri_escapes_path() {
        assert_eq!(sqlite_uri(Path::new("/tmp/a b?#.db"), "ro"), "file:/tmp/a%20b%3F%23.db?mode=ro");
        assert_eq!(sqlite_uri(Path::new("/data/echest.db"), "ro"), "file:/data/echest.db?mode=ro");
    }
}
