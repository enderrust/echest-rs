//! One row as text: display, details, search.

use crate::time::fmt_time;
use crate::timeline::TimelineRow;

#[derive(Clone, Copy, PartialEq)]
pub enum TypeMode { All, Metrics, Events }
pub fn type_matches(r: &TimelineRow, mode: TypeMode) -> bool {
    match mode {
        TypeMode::All => true,
        TypeMode::Metrics => r.is_metric,
        TypeMode::Events => !r.is_metric,
    }
}
#[cfg(test)]
fn search_text(r: &TimelineRow) -> String {
    format!("{} {} {} {} {}", r.name, r.labels, r.source, r.payload, r.value.map(|v| v.to_string()).unwrap_or_default())
}
/// Lowercased search text written into one reused buffer: no intermediate
/// format! String and no second allocation for to_lowercase().
pub fn search_text_lower_into(r: &TimelineRow, buf: &mut String) {
    use std::fmt::Write as _;
    buf.clear();
    for (i, field) in [&*r.name, &*r.labels, &r.source, &r.payload].into_iter().enumerate() {
        if i > 0 { buf.push(' '); }
        if field.is_ascii() { // nearly all of them, and several times faster
            let start = buf.len();
            buf.push_str(field);
            buf[start..].make_ascii_lowercase();
        } else {
            for c in field.chars() { buf.extend(c.to_lowercase()); }
        }
    }
    buf.push(' ');
    if let Some(v) = r.value { let _ = write!(buf, "{v}"); }
}
#[cfg(test)]
fn row_matches(r: &TimelineRow, text: &str, mode: TypeMode) -> bool {
    type_matches(r, mode) && (text.is_empty() || search_text(r).to_lowercase().contains(&text.to_lowercase()))
}
pub fn row_text(r: &TimelineRow) -> String {
    if r.is_metric {
        let val = r.value.map(|x| format!("{x}")).unwrap_or_else(|| "MISSING".into());
        format!("METRIC {}={} q={} {}", r.name, val, r.quality(), r.labels)
    } else {
        format!("EVENT {} src={} {}", r.name, r.source, r.payload)
    }
}
pub fn detail_lines(r: &TimelineRow) -> Vec<String> {
    let mut v = vec![
        format!("type: {}", if r.is_metric { "metric" } else { "event" }),
        format!("name: {}", r.name),
        format!("elapsed: +{:.3}s", r.elapsed as f64 / 1e9),
        format!("wall: {}", fmt_time(r.wall)),
    ];
    if r.is_metric {
        v.push(format!("value: {}", r.value.map(|x| format!("{x}")).unwrap_or_else(|| "null (missing/unavailable)".into())));
        v.push(format!("quality: {}", r.quality()));
        v.push(format!("labels: {}", r.labels));
    } else {
        v.push(format!("source: {}", r.source));
        v.push(format!("payload: {}", r.payload));
    }
    v.push(String::new());
    v.push("full row:".into());
    v.push(row_text(r));
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::fixtures::mrow;
    #[test]
    fn haystack_precompute_matches_row_matches() {
        let r = mrow(0, "cpu.user_ticks", 5.0);
        let hay = search_text(&r).to_lowercase();
        let mut fast = String::new();
        search_text_lower_into(&r, &mut fast);
        assert_eq!(fast, hay);
        let mut odd = mrow(0, "CPU", 1.5);
        odd.labels = "comm=ÄÖ_X".into();
        search_text_lower_into(&odd, &mut fast);
        assert_eq!(fast, search_text(&odd).to_lowercase());
        for q in ["", "CPU", "user", "5", "zzz"] {
            assert_eq!(hay.contains(&q.to_lowercase()), row_matches(&r, q, TypeMode::All), "query {q:?}");
        }
    }
    #[test]
    fn filter_matches() {
        let r = mrow(0, "cpu.user_ticks", 5.0);
        assert!(row_matches(&r, "CPU.USER", TypeMode::All));
        assert!(row_matches(&r, "", TypeMode::Metrics));
        assert!(!row_matches(&r, "", TypeMode::Events));
        assert!(!row_matches(&r, "mem", TypeMode::All));
    }
}
