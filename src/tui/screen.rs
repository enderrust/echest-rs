//! Putting a whole screen together.

use super::app::{App, Focus, Layout, Mode};
use super::data::row_key;
use super::globe::render_globe;
use super::palette::{PALETTE_COMMANDS, palette_filtered};
use super::rows::{TypeMode, detail_lines, row_text};
use super::theme::{gradient_text, rgb_bg, rgb_fg};
use super::widgets::{FamilyColors, HighlightScratch, bar_chart, box_frame, colorize_row, family_icon, gauge, scrolled, trunc, wrap};

const HELP_LINES: &[&str] = &[
    "Navigation",
    "  j / k, s / w, ↑ / ↓    move selection (detail pane when focused)",
    "  PgUp / PgDn            jump 20 rows        g / G   first / last",
    "  mouse                  wheel scrolls · click selects row / focuses pane",
    "                         click scrollbar jumps · double-click = detail",
    "Modes & filters",
    "  /                      live filter as you type (Enter keep, Esc revert)",
    "  m / e                  metrics only / events only (toggle)",
    "  o                      sort: chrono -> name -> value (cycle)",
    "  f                      follow newest rows on refresh",
    "  Tab / h / l / a / d    focus timeline <-> detail panes",
    "  Enter                  fullscreen detail (Esc/Enter/q closes)",
    "  Ctrl+P                 command palette    t   cycle color theme",
    "  z                      globe view (drag/wheel/arrows rotate, space pauses)",
    "  [ / ]                  resize timeline split",
    "  b / n / N              bookmark row / next / previous bookmark ◆",
    "  v / V                  jump to peak / trough value in view",
    "  r                      refresh now        A   auto-refresh 2s (toggle)",
    "  ?                      this help          q / Esc / Ctrl-C   quit",
    "",
    "At most 50000 rows are loaded, about 10 minutes: the newest ones, or from --since on.",
    "To see an earlier part, start with: echest tui --since SECONDS --until SECONDS",
];
fn summary_content(app: &App, w: usize) -> Vec<String> {
    let s = &app.loaded.summary;
    let theme = app.theme();
    let mut out: Vec<String> = Vec::new();
    if let Some((p, el)) = s.cpu_peak { out.push(trunc(&format!("cpu peak {:.1}% busy at +{}s", p, el / 1_000_000_000), w)); }
    if !s.cpu_buckets.is_empty() {
        let chart_w = w.saturating_sub(5);
        for line in bar_chart(&s.cpu_buckets, chart_w, 4) {
            let plain = trunc(&format!("cpu {line}"), w);
            out.push(format!("{}{plain}\x1b[0m", rgb_fg(theme.cpu)));
        }
    }
    if let Some((m, el)) = s.mem_min {
        let plain = trunc(&format!("mem {} {:.1}% at +{}s", gauge(m, 10), m, el / 1_000_000_000), w);
        out.push(format!("{}{plain}\x1b[0m", rgb_fg(theme.mem)));
    }
    if let Some((dev, rate, el)) = &s.disk_peak {
        let plain = trunc(&format!("disk write {:.1} MB/s ({dev}) at +{}s", rate, el / 1_000_000_000), w);
        out.push(format!("{}{plain}\x1b[0m", rgb_fg(theme.disk)));
    }
    if !s.top_procs.is_empty() {
        out.push(trunc("top cpu:", w));
        let maxd = s.top_procs[0].1.max(1.0);
        for (comm, d) in s.top_procs.iter().take(3) {
            let plain = trunc(&format!(" {comm} {} +{d:.0}", gauge(d / maxd * 100.0, 10)), w);
            out.push(format!("{}{plain}\x1b[0m", rgb_fg(theme.proc)));
        }
    }
    out
}
/// Details of the selected row, wrapped: journal lines are far wider than the pane.
fn detail_content(app: &mut App, w: usize, h: usize) -> Vec<String> {
    let Some((key, lines)) = app.selected_row().map(|r| (row_key(r), detail_lines(r))) else { return vec![trunc("(no selection)", w)] };
    if app.detail_of != Some(key) { app.detail_of = Some(key); app.detail_scroll = 0; }
    let wrapped = lines.iter().flat_map(|l| wrap(l, w)).map(|l| trunc(&l, w)).collect();
    scrolled(wrapped, &mut app.detail_scroll, h)
}
/// The visible timeline rows with cursor, bookmarks, highlight and scrollbar.
fn timeline_content(app: &mut App, w: usize, h: usize) -> Vec<String> {
    app.layout.timeline_visible = h;
    app.clamp_scroll(h);
    if h == 0 || w == 0 { return Vec::new(); }
    if app.loaded.rows.is_empty() { return vec![trunc("no rows in this session", w)]; }
    if app.view.is_empty() { return vec![trunc("no rows match filter", w)]; }
    let theme = *app.theme();
    let need_bar = app.view.len() > h;
    let text_w = if need_bar { w.saturating_sub(1) } else { w };
    let thumb_len = if need_bar { (h * h / app.view.len()).max(1) } else { 0 };
    let thumb_start = if need_bar { app.scroll * h / app.view.len() } else { 0 };
    let needle = app.filter_text.to_lowercase(); // same folding as rebuild_view
    let fams = FamilyColors::new(&theme);
    let mut scratch = HighlightScratch::default();
    let mut plain = String::new();
    let mut out = Vec::new();
    for (row_i, vi) in (app.scroll..(app.scroll + h).min(app.view.len())).enumerate() {
        let ri = app.view[vi];
        // Row text is formatted once per row and kept until the next reload.
        if app.loaded.row_text.get(ri).is_some_and(|t| t.is_none()) {
            let t = row_text(&app.loaded.rows[ri]);
            app.loaded.row_text[ri] = Some(t);
        }
        let r = &app.loaded.rows[ri];
        let rtext = app.loaded.row_text.get(ri).and_then(|t| t.as_deref()).unwrap_or("");
        let marker = if vi == app.selected { "▶" } else if app.bookmarks.contains(&row_key(r)) { "◆" } else { " " };
        plain.clear();
        {
            use std::fmt::Write as _;
            let _ = write!(plain, "{}+{:>7}.{:<03} {} {}", marker,
                r.elapsed / 1_000_000_000, (r.elapsed % 1_000_000_000) / 1_000_000, family_icon(r), rtext);
        }
        let mut line = trunc(&plain, text_w);
        if need_bar {
            let pos = app.scroll + row_i;
            line.push(if pos >= thumb_start && pos < thumb_start + thumb_len { '█' } else { '░' });
        }
        out.push(colorize_row(&line, r, &needle, vi == app.selected, &theme, &fams, &mut scratch));
    }
    out
}
/// Render the whole screen: exactly `height` lines. Also records in
/// `app.layout` where things are, for the mouse.
pub fn build_lines(app: &mut App, width: usize, height: usize) -> Vec<String> {
    app.sync_view();
    app.frame_count += 1;
    let theme = *app.theme();
    let live = app.loaded.session_open;
    // Pulse animation frames.
    const PULSE: [&str; 8] = ["○", "◔", "◑", "◕", "●", "◕", "◑", "◔"];
    let dot = if live { PULSE[((app.frame_count / 2) % 8) as usize] } else { "○" };
    let header_plain = trunc(&format!("▟█▛ ECHEST session={} {dot} {} · rows={}/{} · {}s{}",
        app.loaded.session, if live { "live" } else { "ended" }, app.view.len(), app.loaded.rows.len(),
        app.loaded.summary.duration_s as i64, if app.loaded.truncated { format!(" · only +{}s..+{}s loaded, see ?", app.loaded.rows.first().map_or(0, |r| r.elapsed / 1_000_000_000), app.loaded.rows.last().map_or(0, |r| r.elapsed / 1_000_000_000)) } else { String::new() }), width);
    let mut lines: Vec<String> = vec![gradient_text(&header_plain, width, (app.frame_count / 2) as usize, &theme)];
    let body_h = height.saturating_sub(3).max(1);
    if app.mode == Mode::Palette {
        let inner = width.saturating_sub(2);
        let mut content: Vec<String> = vec![trunc(&format!("> {}█", app.palette_query), inner), trunc("", inner)];
        let items = palette_filtered(&app.palette_query, PALETTE_COMMANDS);
        // Keep the chosen entry visible on short terminals.
        let room = body_h.saturating_sub(4).max(1);
        let skip = (app.palette_index + 1).saturating_sub(room);
        for (i, (_, title, _)) in items.iter().enumerate().skip(skip) {
            let line = trunc(&format!("{} {title}", if i == app.palette_index { "▶" } else { " " }), inner);
            content.push(if i == app.palette_index { format!("\x1b[1m{}{}{line}\x1b[0m", rgb_fg((27, 11, 46)), rgb_bg(theme.accent2)) } else { line });
        }
        if items.is_empty() { content.push(trunc("no matching commands", inner)); }
        app.layout = Layout { timeline: (0, 0, 0, 0), summary: (0, 0, 0, 0), detail: (0, 1, width, body_h), timeline_visible: 0 };
        lines.extend(box_frame("Command palette — Enter run · Esc close", &content, width, body_h, true, &theme));
    } else if app.mode == Mode::Help {
        let text = HELP_LINES.iter().map(|l| trunc(l, width.saturating_sub(2))).collect();
        let content = scrolled(text, &mut app.help_scroll, body_h.saturating_sub(2));
        app.layout = Layout { timeline: (0, 0, 0, 0), summary: (0, 0, 0, 0), detail: (0, 1, width, body_h), timeline_visible: 0 };
        lines.extend(box_frame("Help", &content, width, body_h, false, &theme));
    } else if app.globe_open {
        let content = render_globe(app, width.saturating_sub(2), body_h.saturating_sub(2));
        app.layout = Layout { timeline: (0, 0, 0, 0), summary: (0, 0, 0, 0), detail: (0, 1, width, body_h), timeline_visible: 0 };
        lines.extend(box_frame("Globe — drag/arrows rotate · wheel zoom · space pause · click a marker · Esc back", &content, width, body_h, true, &theme));
    } else if app.detail_full {
        let content = detail_content(app, width.saturating_sub(2), body_h.saturating_sub(2));
        app.layout = Layout { timeline: (0, 0, 0, 0), summary: (0, 0, 0, 0), detail: (0, 1, width, body_h), timeline_visible: 0 };
        lines.extend(box_frame("Detail — Enter/Esc/q closes", &content, width, body_h, true, &theme));
    } else if width >= 90 {
        let left_w = (width * app.split_pct / 100).clamp(30, width.saturating_sub(20).max(30));
        let right_w = width.saturating_sub(left_w);
        let summary_plain = summary_content(app, right_w.saturating_sub(2));
        let summary_h = (summary_plain.len() + 2).clamp(body_h / 3, body_h.saturating_sub(3).max(body_h / 3));
        let detail_h = body_h.saturating_sub(summary_h).max(1);
        app.layout.timeline = (0, 1, left_w, body_h);
        app.layout.summary = (left_w, 1, right_w, summary_h);
        app.layout.detail = (left_w, 1 + summary_h, right_w, detail_h);
        let tl = timeline_content(app, left_w.saturating_sub(2), body_h.saturating_sub(2));
        let left_lines = box_frame("Timeline", &tl, left_w, body_h, app.focus == Focus::Timeline, &theme);
        let sum_lines = box_frame("Summary", &summary_plain, right_w, summary_h, false, &theme);
        let det_content = detail_content(app, right_w.saturating_sub(2), detail_h.saturating_sub(2));
        let det_lines = box_frame("Detail", &det_content, right_w, detail_h, app.focus == Focus::Detail, &theme);
        let right_lines: Vec<String> = sum_lines.into_iter().chain(det_lines).collect();
        for i in 0..body_h {
            let l = left_lines.get(i).cloned().unwrap_or_else(|| " ".repeat(left_w));
            let r = right_lines.get(i).cloned().unwrap_or_default();
            lines.push(format!("{l}{r}"));
        }
    } else {
        let tl_h = if body_h > 10 { body_h - 8 } else { (body_h / 2).max(1) };
        let bottom_h = body_h.saturating_sub(tl_h).max(1);
        app.layout.timeline = (0, 1, width, tl_h);
        app.layout.summary = (0, 1 + tl_h, width, bottom_h);
        app.layout.detail = (0, 1 + tl_h, width, bottom_h);
        let tl = timeline_content(app, width.saturating_sub(2), tl_h.saturating_sub(2));
        lines.extend(box_frame("Timeline", &tl, width, tl_h, app.focus == Focus::Timeline, &theme));
        let mut combined = summary_content(app, width.saturating_sub(2));
        combined.push(trunc("───", width.saturating_sub(2)));
        let detail_rows = bottom_h.saturating_sub(2 + combined.len());
        combined.extend(detail_content(app, width.saturating_sub(2), detail_rows));
        lines.extend(box_frame("Summary + Detail", &combined, width, bottom_h, app.focus == Focus::Detail, &theme));
    }
    let mode_s = match app.mode {
        Mode::FilterInput => format!("/{}█  (live · Enter keep · Esc revert)", app.filter_draft),
        Mode::Palette => "palette: type to search · ↑↓ select · Enter run · Esc close".to_string(),
        Mode::Help => "help · ↑↓ scroll · Esc close".to_string(),
        Mode::Normal => format!("q quit · ? help · ^P palette · /filter{:?} · m/e type{} · o sort:{:?} · f follow:{} · t theme:{} · Tab focus:{:?} · A auto:{} · wheel+click ok",
            app.filter_text,
            match app.type_mode { TypeMode::All => "all", TypeMode::Metrics => "=metrics", TypeMode::Events => "=events" },
            app.sort_mode, if app.follow { "on" } else { "off" }, theme.name, app.focus, if app.auto_refresh { "on" } else { "off" }),
    };
    let status = if app.status.is_empty() { mode_s } else { format!("{}   ({})", mode_s, app.status) };
    let status_line = format!("\x1b[7m{}\x1b[0m", trunc(&status, width));
    let target = height.max(1);
    // Pad in one extend instead of inserting before the status line per row
    // (that shifted the tail O(h^2)).
    if lines.len() + 1 < target {
        lines.extend(std::iter::repeat_n(String::new(), target - lines.len() - 1));
    }
    lines.push(status_line);
    lines.truncate(target);
    lines
}
/// Emit only changed lines (cursor-addressed), full redraw on size change.
/// This is what makes 30fps animation cheap instead of flicker + flood.
pub fn diff_frame(prev: &mut Vec<String>, lines: Vec<String>) -> String {
    let mut out = String::new();
    if prev.len() != lines.len() {
        out.push_str("\x1b[H");
        for (i, l) in lines.iter().enumerate() {
            // Raw mode disables ONLCR: \n alone does not return the carriage.
            if i > 0 { out.push_str("\r\n"); }
            out.push_str(l);
            out.push_str("\x1b[K");
        }
        out.push_str("\x1b[J");
    } else {
        use std::fmt::Write as _;
        for (i, l) in lines.iter().enumerate() {
            if prev[i] != *l {
                let _ = write!(out, "\x1b[{};1H", i + 1);
                out.push_str(l);
                out.push_str("\x1b[K");
            }
        }
    }
    *prev = lines; // move, not clone: this runs every frame
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::fixtures::{app_with, mrow};
    use crate::tui::keys::Key;
    #[test]
    fn detail_wraps_and_scroll_is_clamped() {
        let mut long = mrow(0, "journal", 0.0);
        long.is_metric = false;
        long.payload = format!("{}THE-END", "x".repeat(300));
        let mut app = app_with(vec![long, mrow(1, "cpu.user_ticks", 1.0)]);
        app.detail_full = true;
        build_lines(&mut app, 80, 12);
        app.detail_scroll = 10_000;
        let text = build_lines(&mut app, 80, 12).join("");
        assert!(text.contains("THE-END"), "scrolling past the end shows the last lines");
        assert!(app.detail_scroll < 100, "and does not run away: {}", app.detail_scroll);
        app.selected = 1;
        build_lines(&mut app, 80, 12);
        assert_eq!(app.detail_scroll, 0, "another row starts at its top");
        assert_eq!(wrap("a日b", 2), vec!["a", "日", "b"]);
        assert_eq!(wrap("", 5), vec![""]);
    }
    #[test]
    fn help_and_palette_reach_their_last_line_on_80x24() {
        let mut app = app_with(vec![mrow(0, "cpu.user_ticks", 1.0)]);
        app.handle_key(Key::Char('?'));
        for _ in 0..5 { app.handle_key(Key::PageDown); }
        assert!(build_lines(&mut app, 80, 24).join("").contains("echest tui --since"));
        app.handle_key(Key::Esc);
        app.handle_key(Key::CtrlP);
        for _ in 0..PALETTE_COMMANDS.len() { app.handle_key(Key::Down); }
        assert!(build_lines(&mut app, 80, 24).iter().any(|l| l.contains('▶')), "the chosen entry must stay visible");
    }
    /// Every screen at every size the event loop allows, plus absurd ones.
    #[test]
    fn rendering_never_panics_at_any_size() {
        let mut app = app_with((0..200).map(|i| mrow(i * 1_000_000_000, "mem.total_bytes", i as f64)).collect());
        for (mode, globe, detail) in [(Mode::Normal, false, false), (Mode::Normal, true, false), (Mode::Normal, false, true), (Mode::Help, false, false), (Mode::Palette, false, false)] {
            (app.mode, app.globe_open, app.detail_full) = (mode, globe, detail);
            for w in [1, 2, 7, 40, 41, 89, 90, 91, 200] {
                for h in [1, 2, 3, 10, 11, 14, 24, 60] {
                    assert_eq!(build_lines(&mut app, w, h).len(), h, "{w}x{h}");
                }
            }
        }
    }
    #[test]
    fn diff_frame_only_changed_lines() {
        let mut prev: Vec<String> = Vec::new();
        let lines = vec!["aaa".to_string(), "bbb".to_string()];
        let f1 = diff_frame(&mut prev, lines.clone());
        assert!(f1.contains("aaa") && f1.contains("bbb"));
        let f2 = diff_frame(&mut prev, lines.clone());
        assert!(f2.is_empty(), "identical frame must emit nothing: {f2:?}");
        let lines2 = vec!["aaa".to_string(), "ccc".to_string()];
        let f3 = diff_frame(&mut prev, lines2);
        assert!(f3.contains("ccc") && !f3.contains("aaa"), "{f3:?}");
        assert!(f3.contains("\x1b[2;1H"), "changed line addressed directly: {f3:?}");
    }
}
