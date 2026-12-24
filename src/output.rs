//! Printing: macros that never panic, and escaping of other programs' text.

use std::borrow::Cow;
use std::io::{BufWriter, Write};

pub type CmdResult = Result<(), Box<dyn std::error::Error>>;
// println!/eprintln! panic when the write fails (closed terminal, full disk,
// journald restart), and a recorder must outlive its log. These drop the line.
macro_rules! log_out { ($($a:tt)*) => { { let _ = writeln!(std::io::stdout(), $($a)*); } } }
macro_rules! log_err { ($($a:tt)*) => { { let _ = writeln!(std::io::stderr(), $($a)*); } } }
// Query output is the whole point of the command, so there a failed write is
// an error, returned from the enclosing function.
macro_rules! outln { ($o:expr, $($a:tt)*) => { writeln!($o, $($a)*)? } }
/// Run a query command with block-buffered stdout (println! costs one write
/// per line) and flush whatever it printed even when it fails.
pub fn with_stdout(cmd: impl FnOnce(&mut BufWriter<std::io::Stdout>) -> CmdResult) -> CmdResult {
    let mut out = BufWriter::new(std::io::stdout());
    let res = cmd(&mut out);
    out.flush()?;
    res
}
/// Text for inside a JSON string. Borrowed when there is nothing to escape,
/// which is nearly always.
pub fn json_escape(s: &str) -> Cow<'_, str> {
    if !s.bytes().any(|b| b < 0x20 || b == b'"' || b == b'\\') { return s.into(); }
    let mut o = String::with_capacity(s.len() + 2);
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""), '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"), '\r' => o.push_str("\\r"), '\t' => o.push_str("\\t"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o.into()
}
/// Text for a terminal. Process names, window classes and journal lines come
/// from other programs; a raw ESC in one could rewrite the user's screen.
pub fn printable(s: &str) -> Cow<'_, str> {
    if s.chars().any(char::is_control) { s.replace(char::is_control, "\u{FFFD}").into() } else { s.into() }
}
/// JSON number or null: SQLite can store +inf/NaN, which would be invalid JSON.
pub fn json_num(v: Option<f64>) -> String {
    match v { Some(x) if x.is_finite() => format!("{x}"), _ => "null".into() }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn json_escape_covers_quotes_and_controls() {
        assert_eq!(json_escape("a\"b\\c\nd"), "a\\\"b\\\\c\\nd");
        assert_eq!(json_escape("plain"), "plain");
    }
    #[test]
    fn printable_neutralizes_escapes() {
        assert_eq!(printable("plain é"), "plain é");
        assert_eq!(printable("a\x1b[2Jb"), "a\u{FFFD}[2Jb");
    }
}
