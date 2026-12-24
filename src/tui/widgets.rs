//! Building blocks for drawing: boxes, bars, wrapping, highlighting.

use crate::timeline::TimelineRow;
use super::theme::{Theme, rgb_bg, rgb_fg};

/// Multi-row block chart: values 0..100 -> height lines, downsampled by max to width.
pub fn bar_chart(values: &[f64], width: usize, height: usize) -> Vec<String> {
    if width == 0 || height == 0 || values.is_empty() { return Vec::new(); }
    let sampled: Vec<f64> = if values.len() <= width {
        values.to_vec()
    } else {
        let step = values.len().div_ceil(width);
        values.chunks(step).map(|c| c.iter().cloned().fold(0.0f64, f64::max)).collect()
    };
    let mut lines = Vec::new();
    for row in (0..height).rev() {
        let mut line = String::new();
        for v in &sampled {
            let level = (v / 100.0).clamp(0.0, 1.0) * height as f64;
            let fill = level - row as f64;
            line.push(if fill >= 1.0 { '█' } else if fill >= 0.5 { '▄' } else { ' ' });
        }
        line.extend(std::iter::repeat_n(' ', width.saturating_sub(sampled.len())));
        lines.push(line);
    }
    lines
}
/// Case-insensitive match returning byte range in `hay`. Lowercasing can change
/// byte length, so map every lowercase byte back to its source char offset
/// (indexing the lowercased string directly could land mid-char and panic).
fn highlight_range(hay: &str, needle_lower: &str, lower: &mut String, starts: &mut Vec<usize>) -> Option<(usize, usize)> {
    if needle_lower.is_empty() { return None; }
    // Common case: pure ASCII. Search in place (case-insensitive), no
    // lowercase copy and no offset map at all.
    if hay.is_ascii() && needle_lower.is_ascii() {
        let h = hay.as_bytes();
        let n = needle_lower.as_bytes();
        if n.len() > h.len() { return None; }
        let idx = (0..=h.len() - n.len()).find(|&i| h[i..i + n.len()].eq_ignore_ascii_case(n))?;
        return Some((idx, idx + n.len()));
    }
    lower.clear();
    starts.clear(); // one hay byte offset per lowercase byte
    for (i, c) in hay.char_indices() {
        for lc in c.to_lowercase() {
            for _ in 0..lc.len_utf8() { starts.push(i); }
            lower.push(lc);
        }
    }
    let idx = lower.find(needle_lower)?;
    let end_lower = idx + needle_lower.len();
    let end = starts.get(end_lower).copied().unwrap_or(hay.len());
    Some((starts[idx], end))
}
/// Display width of one char: 0 for controls/combining, 2 for common wide
/// ranges, else 1. Not a full wcwidth table (shortcut: extend ranges if a
/// misaligned box is ever reported for an exotic script).
fn char_width(c: char) -> usize {
    let u = c as u32;
    if c.is_control() { return 0; }
    if (0x0300..=0x036F).contains(&u) || (0x200B..=0x200F).contains(&u) || (0xFE00..=0xFE0F).contains(&u) { return 0; }
    if (0x1100..=0x115F).contains(&u) || (0x2E80..=0xA4CF).contains(&u) || (0xAC00..=0xD7A3).contains(&u)
        || (0xF900..=0xFAFF).contains(&u) || (0xFE30..=0xFE4F).contains(&u) || (0xFF00..=0xFF60).contains(&u)
        || (0xFFE0..=0xFFE6).contains(&u) || (0x1F300..=0x1F64F).contains(&u) || (0x1F900..=0x1F9FF).contains(&u)
        || (0x20000..=0x3FFFD).contains(&u) { return 2; }
    1
}
/// Cut or pad to exactly `w` columns.
pub fn trunc(s: &str, w: usize) -> String {
    // Single pass by display width (the old loop recounted per pad char,
    // O(w^2), and this runs for every line of every frame). Control chars are
    // dropped: /proc comm and journal text must not inject ANSI/OSC escapes.
    let mut out = String::with_capacity(w);
    let mut used = 0;
    for c in s.chars() {
        if c.is_control() { continue; }
        let cw = char_width(c);
        if used + cw > w { break; }
        out.push(c);
        used += cw;
    }
    out.extend(std::iter::repeat_n(' ', w - used));
    out
}
/// Family SGR escapes, built once per frame instead of once per visible row.
pub struct FamilyColors {
    pub event: String,
    pub cpu: String,
    pub mem: String,
    pub disk: String,
    pub proc: String,
    pub net: String,
    pub other: String,
}
impl FamilyColors {
    pub fn new(theme: &Theme) -> Self {
        Self {
            event: rgb_fg(theme.accent2),
            cpu: rgb_fg(theme.cpu),
            mem: rgb_fg(theme.mem),
            disk: rgb_fg(theme.disk),
            proc: rgb_fg(theme.proc),
            net: rgb_fg(theme.net),
            other: "\x1b[90m".to_string(),
        }
    }
    pub fn get(&self, r: &TimelineRow) -> &str {
        if !r.is_metric { return &self.event; }
        if r.name.starts_with("cpu.") {
            &self.cpu
        } else if r.name.starts_with("mem.") {
            &self.mem
        } else if r.name.starts_with("disk.") {
            &self.disk
        } else if r.name.starts_with("process.") {
            &self.proc
        } else if r.name.starts_with("net.") {
            &self.net
        } else {
            &self.other
        }
    }
}
#[derive(Default)]
pub struct HighlightScratch {
    pub lower: String,
    pub starts: Vec<usize>,
}
pub fn family_icon(r: &TimelineRow) -> &'static str {
    if !r.is_metric {
        return "★";
    }
    if r.name.starts_with("cpu.") {
        "●"
    } else if r.name.starts_with("mem.") {
        "■"
    } else if r.name.starts_with("disk.") {
        "◆"
    } else if r.name.starts_with("process.") {
        "▲"
    } else if r.name.starts_with("net.") {
        "▼"
    } else {
        "○"
    }
}
pub fn colorize_row(plain: &str, row: &TimelineRow, needle_lower: &str, selected: bool, theme: &Theme, fams: &FamilyColors, scratch: &mut HighlightScratch) -> String {
    let base = if selected { format!("\x1b[1m{}{}", rgb_fg((27, 11, 46)), rgb_bg(theme.accent2)) } else { fams.get(row).to_string() };
    let mut out = String::with_capacity(base.len() + plain.len() + 16);
    out.push_str(&base);
    if !needle_lower.is_empty() {
        if let Some((idx, end)) = highlight_range(plain, needle_lower, &mut scratch.lower, &mut scratch.starts) {
            let (before, rest) = plain.split_at(idx);
            let (matched, after) = rest.split_at(end - idx);
            out.push_str(before);
            out.push_str("\x1b[1;33;7m");
            out.push_str(matched);
            out.push_str("\x1b[0m");
            out.push_str(&base);
            out.push_str(after);
            out.push_str("\x1b[0m");
            return out;
        }
    }
    out.push_str(plain);
    out.push_str("\x1b[0m");
    out
}
pub fn gauge(pct: f64, w: usize) -> String {
    let filled = ((pct / 100.0) * w as f64).round().clamp(0.0, w as f64) as usize;
    "█".repeat(filled) + &"░".repeat(w - filled)
}
/// Draw a titled border around `content`, whose lines must already be w-2 wide.
pub fn box_frame(title: &str, content: &[String], w: usize, h: usize, focused: bool, theme: &Theme) -> Vec<String> {
    if w == 0 || h == 0 { return Vec::new(); }
    let border = if focused { format!("\x1b[1m{}", rgb_fg(theme.accent)) } else { "\x1b[90m".to_string() };
    let (tl, tr, bl, br, vert, horiz) = if focused { ("┏", "┓", "┗", "┛", "┃", "━") } else { ("╭", "╮", "╰", "╯", "│", "─") };
    let inner = w.saturating_sub(2);
    let title: String = title.chars().take(w.saturating_sub(6)).collect(); // long titles must not wrap the border
    let mut top = format!("{tl}{horiz} {title} ");
    top.push_str(&horiz.repeat(w.saturating_sub(title.chars().count() + 5))); // single pass, not recount-per-pad
    top.push_str(tr);
    let mut lines = vec![format!("{border}{top}\x1b[0m")];
    if h >= 2 {
        let blank = " ".repeat(inner); // one cached pad line, not one per row
        for i in 0..h - 2 {
            let c = content.get(i).map(|s| s.as_str()).unwrap_or(blank.as_str());
            let mut line = String::with_capacity(c.len() + border.len() * 2 + vert.len() * 2 + 8);
            line.push_str(&border);
            line.push_str(vert);
            line.push_str("\x1b[0m");
            line.push_str(c);
            line.push_str(&border);
            line.push_str(vert);
            line.push_str("\x1b[0m");
            lines.push(line);
        }
        lines.push(format!("{border}{bl}{}{br}\x1b[0m", horiz.repeat(inner)));
    }
    lines
}
/// Split into lines of at most `w` columns; an empty line stays one line.
pub fn wrap(s: &str, w: usize) -> Vec<String> {
    let mut lines = vec![String::new()];
    let mut used = 0;
    for c in s.chars().filter(|c| !c.is_control()) {
        let cw = char_width(c);
        if used + cw > w && used > 0 { lines.push(String::new()); used = 0; }
        if let Some(l) = lines.last_mut() { l.push(c); }
        used += cw;
    }
    lines
}
/// The part of `lines` visible in `h` rows. Clamps `scroll`, so scrolling past
/// the end doesn't have to be undone key by key.
pub fn scrolled(lines: Vec<String>, scroll: &mut usize, h: usize) -> Vec<String> {
    *scroll = (*scroll).min(lines.len().saturating_sub(h.max(1)));
    lines.into_iter().skip(*scroll).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bar_chart_shape() {
        let c = bar_chart(&[0.0, 50.0, 100.0], 10, 3);
        assert_eq!(c.len(), 3);
        assert!(c.iter().all(|l| l.chars().count() == 10));
        assert!(c[0].contains('█')); // top row has the 100% column
        let wide = bar_chart(&vec![100.0; 100], 10, 2);
        assert!(wide.iter().all(|l| l.chars().count() == 10));
    }
    #[test]
    fn trunc_pads_and_cuts_by_chars() {
        assert_eq!(trunc("abc", 0), "");
        assert_eq!(trunc("ab", 4), "ab  ");
        assert_eq!(trunc("héllo", 3), "hél"); // char-based, not byte-based
    }
    #[test]
    fn trunc_respects_display_width_and_strips_controls() {
        assert_eq!(trunc("日本語", 4), "日本"); // two wide chars fill 4 columns
        assert_eq!(trunc("a日", 2), "a "); // wide char does not fit the last column
        assert_eq!(trunc("\x1b[2Jx", 3), "[2J"); // ESC stripped, rest kept
        assert!(!trunc("a\x1bb", 5).contains('\x1b'), "control bytes must never reach the terminal");
    }
    #[test]
    fn highlight_range_maps_unicode_safely() {
        fn hl(hay: &str, needle: &str) -> Option<(usize, usize)> {
            let mut lower = String::new();
            let mut starts = Vec::new();
            highlight_range(hay, needle, &mut lower, &mut starts)
        }
        assert_eq!(hl("Héllo", "é"), Some((1, 3)));
        assert_eq!(hl("abc", "zz"), None);
        assert_eq!(hl("abc", ""), None);
        // ASCII fast path is case-insensitive and returns byte offsets.
        assert_eq!(hl("Hello", "hello"), Some((0, 5)));
        assert_eq!(hl("xABCy", "abc"), Some((1, 4)));
        // Multi-char lowercase expansion: must not panic or split mid-char.
        let r = hl("İstanbul", "i̇stanbul");
        assert!(r.is_some());
        let (a, b) = r.unwrap();
        assert!("İstanbul".is_char_boundary(a) && "İstanbul".is_char_boundary(b));
    }
}
