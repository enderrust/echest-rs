//! Rows and an app to test with.

use crate::timeline::TimelineRow;
use super::app::App;
use super::data::{Loaded, summarize};

/// A metric row at `elapsed` ns.
pub fn mrow(elapsed: i64, name: &str, value: f64) -> TimelineRow {
    TimelineRow { id: elapsed, elapsed, wall: elapsed, is_metric: true, name: name.into(), value: Some(value), quality: "ok".into(), labels: String::new(), source: String::new(), payload: String::new() }
}
/// An app showing `rows` as one finished session.
pub fn app_with(rows: Vec<TimelineRow>) -> App {
    let row_text = vec![None; rows.len()];
    App::new(Loaded { session: 1, session_open: false, summary: summarize(&rows), rows, hay: None, sev: Vec::new(), row_text, truncated: false })
}
