//! Command palette: the commands and fuzzy matching.

pub const PALETTE_COMMANDS: &[(&str, &str)] = &[
    ("quit", "Quit"),
    ("top", "Go to top"),
    ("bottom", "Go to bottom"),
    ("refresh", "Refresh data"),
    ("auto", "Toggle auto-refresh"),
    ("follow", "Toggle follow mode"),
    ("sort", "Cycle sort mode"),
    ("type-all", "Show all rows"),
    ("type-metrics", "Metrics only"),
    ("type-events", "Events only"),
    ("filter", "Filter timeline..."),
    ("clear-filter", "Clear filter"),
    ("theme", "Cycle color theme"),
    ("detail", "Toggle fullscreen detail"),
    ("help", "Help overlay"),
    ("split-inc", "Widen timeline"),
    ("split-dec", "Narrow timeline"),
    ("bookmark", "Toggle bookmark on row"),
    ("bookmark-next", "Next bookmark"),
    ("bookmark-prev", "Previous bookmark"),
    ("jump-peak", "Jump to peak value"),
    ("jump-trough", "Jump to trough value"),
    ("globe", "Toggle globe view"),
];
/// Match `query` as a subsequence of `candidate`; None if it is not one.
/// Higher is better: word starts and consecutive letters count extra.
fn fuzzy_score(query: &str, candidate: &str) -> Option<u32> {
    if query.is_empty() { return Some(50); }
    let q: Vec<char> = query.to_lowercase().chars().collect();
    let c: Vec<char> = candidate.to_lowercase().chars().collect();
    let mut score: i32 = 100;
    let mut qi = 0usize;
    let mut prev_match: Option<usize> = None;
    let mut prev_sep = true;
    for (ci, &ch) in c.iter().enumerate() {
        if qi < q.len() && ch == q[qi] {
            if prev_sep { score += 15; }
            if prev_match == Some(ci.wrapping_sub(1)) && ci > 0 { score += 10; }
            if qi == 0 { score -= ci as i32; }
            prev_match = Some(ci);
            qi += 1;
        }
        prev_sep = matches!(ch, ' ' | '-' | '_' | '/' | ':');
    }
    if qi == q.len() { Some(score.max(0) as u32) } else { None }
}
pub fn palette_filtered<'a>(query: &str, cmds: &'a [(&'static str, &'static str)]) -> Vec<(&'a str, &'a str, u32)> {
    let mut out: Vec<(&'a str, &'a str, u32)> = cmds.iter().filter_map(|(id, title)| fuzzy_score(query, title).map(|s| (*id, *title, s))).collect();
    out.sort_by(|a, b| b.2.cmp(&a.2).then(a.1.cmp(b.1)));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::keys::{Key, parse_keys};
    #[test]
    fn ctrl_keys_and_fuzzy() {
        assert_eq!(parse_keys(&[16]), vec![Key::CtrlP]);
        assert_eq!(parse_keys(&[21]), vec![Key::PageUp]);
        assert_eq!(parse_keys(&[4]), vec![Key::PageDown]);
        assert!(fuzzy_score("gt", "Go to top").is_some());
        assert!(fuzzy_score("zz", "Go to top").is_none());
        assert!(fuzzy_score("tm", "Toggle follow mode").unwrap() > fuzzy_score("tm", "Quit").unwrap_or(0));
        let f = palette_filtered("ref", PALETTE_COMMANDS);
        assert_eq!(f[0].0, "refresh");
    }
}
