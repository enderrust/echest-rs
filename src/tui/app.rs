//! State, and what keys and mouse do to it.

use std::time::{Duration, Instant};
use rusqlite::Connection;
use crate::time::{fmt_time, now_ns};
use crate::timeline::{TimelineFilter, TimelineRow};
use super::data::{Loaded, RowKey, load, row_key};
use super::keys::Key;
use super::palette::{PALETTE_COMMANDS, palette_filtered};
use super::rows::{TypeMode, search_text_lower_into, type_matches};
use super::severity::tier_label;
use super::theme::{THEMES, Theme};

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Focus { Timeline, Detail }
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum SortMode { Chrono, Name, Value }
#[derive(Clone, Copy, Default)]
pub struct Layout {
    pub timeline: (usize, usize, usize, usize), // (x, y, w, h) outer box
    pub summary: (usize, usize, usize, usize),
    pub detail: (usize, usize, usize, usize),
    pub timeline_visible: usize,
}
impl Layout {
    pub fn contains(rect: &(usize, usize, usize, usize), x: usize, y: usize) -> bool {
        let (rx, ry, rw, rh) = *rect;
        rw > 0 && rh > 0 && x >= rx && x < rx + rw && y >= ry && y < ry + rh
    }
}
#[derive(Clone, Copy, PartialEq)]
pub enum Mode { Normal, FilterInput, Help, Palette }
pub struct App {
    pub loaded: Loaded,
    pub view: Vec<usize>,
    pub selected: usize,
    pub scroll: usize,
    pub detail_scroll: usize,
    pub focus: Focus,
    pub mode: Mode,
    pub filter_text: String,
    pub filter_draft: String,
    pub filter_before: String,
    pub type_mode: TypeMode,
    pub sort_mode: SortMode,
    pub follow: bool,
    pub detail_full: bool,
    pub status: String,
    pub auto_refresh: bool,
    pub last_refresh: Instant,
    pub layout: Layout,
    pub frame_count: u64,
    pub last_click: Option<(Instant, u16, u16)>,
    pub theme_idx: usize,
    pub split_pct: usize,
    pub globe_open: bool,
    pub globe_yaw: f64,
    pub globe_pitch: f64,
    pub globe_zoom: f64,
    pub globe_auto: bool,
    pub globe_markers: Vec<(usize, usize, usize)>, // (x, y, row index): labels built on hover only
    pub globe_grid: Vec<Option<(u8, u8, u8)>>,     // flat subcell canvas, resized once and reused
    pub last_mouse: Option<(u16, u16)>,
    pub palette_query: String,
    pub palette_index: usize,
    pub mouse_down: bool,
    pub bookmarks: std::collections::HashSet<RowKey>,
    pub view_stale: bool,        // filter text changed: rebuild the view before using it
    pub refresh_requested: bool, // reload on the next loop pass
    pub help_scroll: usize,      // like detail_scroll, clamped when drawn
    pub detail_of: Option<RowKey>, // row detail_scroll belongs to
}
/// Longest filter kept; more than any row could match anyway.
const MAX_FILTER_CHARS: usize = 256;
impl App {
    pub fn new(loaded: Loaded) -> Self {
        let mut a = App { loaded, view: Vec::new(), selected: 0, scroll: 0, detail_scroll: 0, focus: Focus::Timeline, mode: Mode::Normal, filter_text: String::new(), filter_draft: String::new(), filter_before: String::new(), type_mode: TypeMode::All, sort_mode: SortMode::Chrono, follow: false, detail_full: false, status: String::new(), auto_refresh: false, last_refresh: Instant::now(), layout: Layout::default(), frame_count: 0, last_click: None, theme_idx: 0, split_pct: 62, palette_query: String::new(), palette_index: 0, mouse_down: false, bookmarks: std::collections::HashSet::new(), globe_open: false, globe_yaw: 0.0, globe_pitch: 0.0, globe_zoom: 1.0, globe_auto: true, globe_markers: Vec::new(), globe_grid: Vec::new(), last_mouse: None, view_stale: false, refresh_requested: false, help_scroll: 0, detail_of: None };
        a.rebuild_view();
        a
    }
    /// Apply a pending filter change. Typing only marks the view stale, so a
    /// pasted line costs one rebuild instead of one per character (each scans
    /// up to 50k rows).
    pub fn sync_view(&mut self) {
        if self.view_stale { self.rebuild_view(); }
    }
    pub fn rebuild_view(&mut self) {
        let keep = self.selected_row().map(row_key);
        self.rebuild_view_on(keep);
    }
    /// Recompute the visible rows and keep the cursor on row `keep`, at the same
    /// height on screen, if it is still among them.
    pub fn rebuild_view_on(&mut self, keep: Option<RowKey>) {
        self.view_stale = false;
        let offset = self.selected.saturating_sub(self.scroll);
        let needle = self.filter_text.to_lowercase();
        if !needle.is_empty() && self.loaded.hay.is_none() {
            // First real filter: build the lowercase haystack now, in one buffer.
            let mut buf = String::new();
            let hay = self.loaded.rows.iter().map(|r| { search_text_lower_into(r, &mut buf); buf.clone() }).collect();
            self.loaded.hay = Some(hay);
        }
        let mode = self.type_mode;
        let hay = self.loaded.hay.as_deref().unwrap_or(&[]);
        // Reuse the Vec's capacity: this runs on every keystroke.
        self.view.clear();
        self.view.extend(self.loaded.rows.iter().enumerate().filter(|(i, r)| type_matches(r, mode) && (needle.is_empty() || hay[*i].contains(&needle))).map(|(i, _)| i));
        match self.sort_mode {
            SortMode::Chrono => {}
            SortMode::Name => self.view.sort_by(|&a, &b| self.loaded.rows[a].name.cmp(&self.loaded.rows[b].name).then(self.loaded.rows[a].elapsed.cmp(&self.loaded.rows[b].elapsed))),
            SortMode::Value => self.view.sort_by(|&a, &b| {
                let va = self.loaded.rows[a].value.unwrap_or(f64::NEG_INFINITY);
                let vb = self.loaded.rows[b].value.unwrap_or(f64::NEG_INFINITY);
                vb.partial_cmp(&va).unwrap_or(std::cmp::Ordering::Equal).then(self.loaded.rows[a].elapsed.cmp(&self.loaded.rows[b].elapsed))
            }),
        }
        if let Some(pos) = keep.and_then(|k| self.view.iter().position(|&i| row_key(&self.loaded.rows[i]) == k)) {
            self.selected = pos;
            self.scroll = pos.saturating_sub(offset);
        }
        if self.selected >= self.view.len() { self.selected = self.view.len().saturating_sub(1); }
        self.clamp_scroll(usize::MAX);
    }
    /// Scroll just enough to show the selected row in `height` rows.
    pub fn clamp_scroll(&mut self, height: usize) {
        let h = if height == usize::MAX { 10 } else { height.max(1) };
        if self.selected < self.scroll { self.scroll = self.selected; }
        if self.selected >= self.scroll + h && h > 0 { self.scroll = self.selected + 1 - h; }
    }
    pub fn theme(&self) -> &Theme { &THEMES[self.theme_idx % THEMES.len()] }
    pub fn selected_row(&self) -> Option<&TimelineRow> {
        self.view.get(self.selected).map(|&i| &self.loaded.rows[i])
    }
    pub fn marker_label(&self, idx: usize) -> String {
        let Some(row) = self.loaded.rows.get(idx) else { return String::new() };
        let sev = self.loaded.sev.get(idx).copied().unwrap_or(0.05);
        if row.is_metric {
            format!("{}={} sev={:.0}% ({}) @+{:.1}s", row.name, row.value.map(|v| v.to_string()).unwrap_or_else(|| "MISSING".into()), sev * 100.0, tier_label(sev), row.elapsed as f64 / 1e9)
        } else {
            format!("EVENT {} {} sev={:.0}% ({}) @+{:.1}s", row.name, row.payload, sev * 100.0, tier_label(sev), row.elapsed as f64 / 1e9)
        }
    }
    pub fn reload(&mut self, conn: &Connection, session_want: Option<i64>, filter: &TimelineFilter) {
        // Set first: a persistent error must back off too, not retry every poll.
        self.last_refresh = Instant::now();
        match load(conn, session_want, filter) {
            Ok(l) => {
                let keep = self.selected_row().map(row_key); // before the rows it points into are replaced
                self.loaded = l;
                self.rebuild_view_on(keep);
                if self.follow && !self.view.is_empty() { self.selected = self.view.len() - 1; }
                self.status = format!("refreshed {}", fmt_time(now_ns()));
                self.last_refresh = Instant::now();
            }
            Err(e) => { self.status = format!("refresh failed: {e}"); }
        }
    }
    pub fn cycle_sort(&mut self) {
        self.sort_mode = match self.sort_mode { SortMode::Chrono => SortMode::Name, SortMode::Name => SortMode::Value, SortMode::Value => SortMode::Chrono };
        self.status = format!("sort: {:?}", self.sort_mode);
        self.rebuild_view();
    }
    pub fn toggle_bookmark(&mut self) {
        if let Some(key) = self.selected_row().map(row_key) {
            if self.bookmarks.remove(&key) { self.status = "bookmark removed".into(); }
            else { self.bookmarks.insert(key); self.status = "bookmark ◆ set".into(); }
        }
    }
    pub fn jump_bookmark(&mut self, forward: bool) {
        if self.bookmarks.is_empty() { self.status = "no bookmarks".into(); return; }
        let cur = self.view.get(self.selected).copied().unwrap_or(0);
        // Bookmarked rows among the loaded ones, in time order; wraps around.
        let marked: Vec<usize> = self.loaded.rows.iter().enumerate().filter(|(_, r)| self.bookmarks.contains(&row_key(r))).map(|(i, _)| i).collect();
        let target = if forward {
            marked.iter().find(|&&b| b > cur).or(marked.first()).copied()
        } else {
            marked.iter().rev().find(|&&b| b < cur).or(marked.last()).copied()
        };
        if let Some(ri) = target {
            if let Some(pos) = self.view.iter().position(|&i| i == ri) { self.selected = pos; }
            else { self.status = "bookmark not in current filter".into(); }
        }
    }
    /// Go to the highest or lowest value in view, across all metrics shown.
    pub fn jump_extreme(&mut self, peak: bool) {
        let best = self.view.iter().enumerate().filter_map(|(pos, &ri)| self.loaded.rows[ri].value.map(|v| (pos, v)))
            .max_by(|a, b| if peak { a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal) } else { b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal) });
        if let Some((pos, v)) = best { self.selected = pos; self.status = format!("{} value {v}", if peak { "peak" } else { "trough" }); }
        else { self.status = "no numeric rows in view".into(); }
    }
    /// Run a PALETTE_COMMANDS id; true means quit.
    pub fn run_palette(&mut self, id: &str) -> bool {
        match id {
            "quit" => return true,
            "top" => { self.selected = 0; self.scroll = 0; }
            "bottom" => { self.selected = self.view.len().saturating_sub(1); }
            "refresh" => self.refresh_requested = true,
            "auto" => { self.auto_refresh = !self.auto_refresh; self.status = format!("auto-refresh {}", if self.auto_refresh { "on (2s)" } else { "off" }); }
            "follow" => { self.follow = !self.follow; self.status = format!("follow {}", if self.follow { "on" } else { "off" }); if self.follow && !self.view.is_empty() { self.selected = self.view.len() - 1; } }
            "sort" => self.cycle_sort(),
            "type-all" => { self.type_mode = TypeMode::All; self.rebuild_view(); }
            "type-metrics" => { self.type_mode = TypeMode::Metrics; self.rebuild_view(); }
            "type-events" => { self.type_mode = TypeMode::Events; self.rebuild_view(); }
            "filter" => { self.mode = Mode::FilterInput; self.filter_draft = self.filter_text.clone(); self.filter_before = self.filter_text.clone(); }
            "clear-filter" => { self.filter_text.clear(); self.filter_draft.clear(); self.rebuild_view(); }
            "theme" => { self.theme_idx = (self.theme_idx + 1) % THEMES.len(); self.status = format!("theme: {}", self.theme().name); }
            "detail" => { self.detail_full = !self.detail_full; }
            "help" => { self.mode = Mode::Help; }
            "split-inc" => { self.split_pct = (self.split_pct + 5).min(75); }
            "split-dec" => { self.split_pct = self.split_pct.saturating_sub(5).max(40); }
            "bookmark" => self.toggle_bookmark(),
            "bookmark-next" => self.jump_bookmark(true),
            "bookmark-prev" => self.jump_bookmark(false),
            "jump-peak" => self.jump_extreme(true),
            "jump-trough" => self.jump_extreme(false),
            "globe" => { self.globe_open = !self.globe_open; }
            _ => {}
        }
        false
    }
    /// SGR mouse report. `code` bits: 0-1 button (3 = none), 5 motion, 6 wheel.
    pub fn handle_mouse(&mut self, code: u32, x: u16, y: u16, release: bool) {
        if release { self.mouse_down = false; return; }
        let (x, y) = (x.saturating_sub(1) as usize, y.saturating_sub(1) as usize); // SGR coords are 1-based
        if code & 64 != 0 && code & 2 != 0 { return; } // horizontal wheel
        if self.mode == Mode::Help {
            if code & 64 != 0 { self.help_scroll = if code & 1 == 1 { self.help_scroll + 3 } else { self.help_scroll.saturating_sub(3) }; }
            return;
        }
        let in_rect = |r: &(usize, usize, usize, usize)| Layout::contains(r, x, y);
        if self.mode == Mode::Palette && code & 64 != 0 {
            let n = palette_filtered(&self.palette_query, PALETTE_COMMANDS).len();
            if n > 0 {
                self.palette_index = if code & 1 == 1 { (self.palette_index + 1).min(n - 1) } else { self.palette_index.saturating_sub(1) };
            }
            return;
        }
        if self.globe_open {
            if code & 64 != 0 {
                self.globe_zoom = if code & 1 == 1 { (self.globe_zoom / 1.15).clamp(0.5, 2.2) } else { (self.globe_zoom * 1.15).clamp(0.5, 2.2) };
                return;
            }
            if code & 32 != 0 && code & 3 == 0 && self.mouse_down {
                if let Some((lx, ly)) = self.last_mouse {
                    self.globe_yaw += (x as i32 - lx as i32) as f64 * 0.02;
                    // Minus: dragging down must agree with the Down key (pitch decreases).
                    self.globe_pitch = (self.globe_pitch - (y as i32 - ly as i32) as f64 * 0.02).clamp(-1.2, 1.2);
                }
            } else if code & 32 != 0 && code & 3 == 3 {
                // Hover (motion without a button is reported as button 3): inspect nearest marker in place.
                if let Some((mx, my, idx)) = self.globe_markers.iter().min_by_key(|(mx, my, _)| (*mx as i32 - x as i32).abs() + (*my as i32 - y as i32).abs()).copied() {
                    if (mx as i32 - x as i32).abs() + (my as i32 - y as i32).abs() <= 3 {
                        let label = self.marker_label(idx);
                        if self.status != label { self.status = label; }
                    }
                }
            } else if code & 3 == 0 && code & 32 == 0 {
                self.mouse_down = true;
                // Click: inspect nearest marker within 4 cells.
                let best = self.globe_markers.iter().min_by_key(|(mx, my, _)| (*mx as i32 - x as i32).abs() + (*my as i32 - y as i32).abs()).copied();
                if let Some((mx, my, idx)) = best {
                    if (mx as i32 - x as i32).abs() + (my as i32 - y as i32).abs() <= 4 { self.status = self.marker_label(idx); }
                }
            }
            self.last_mouse = Some((x as u16, y as u16));
            return;
        }
        //Scrollbar drag / row drag: motion with left button held (code bit5 + button 0).
        if code & 32 != 0 && code & 3 == 0 && self.mouse_down && in_rect(&self.layout.timeline) {
            self.focus = Focus::Timeline;
            let (_, ty, tw, _) = self.layout.timeline;
            let data_top = ty + 1;
            let visible = self.layout.timeline_visible.max(1);
            if x == tw.saturating_sub(2) + self.layout.timeline.0 && self.view.len() > visible && y >= data_top {
                let frac = (y - data_top) as f64 / (visible.saturating_sub(1).max(1) as f64);
                self.selected = ((frac * (self.view.len() - 1) as f64) as usize).min(self.view.len().saturating_sub(1));
            } else if y >= data_top {
                let idx = self.scroll + (y - data_top);
                if idx < self.view.len() { self.selected = idx; }
            }
            return;
        }
        if code & 64 != 0 {
            // Wheel: bit0 = 0 up, 1 down. Over detail pane scrolls detail, else moves selection.
            let down = code & 1 == 1;
            if self.detail_full || in_rect(&self.layout.detail) {
                self.detail_scroll = if down { self.detail_scroll.saturating_add(3) } else { self.detail_scroll.saturating_sub(3) };
            } else if down {
                self.selected = (self.selected + 3).min(self.view.len().saturating_sub(1));
            } else {
                self.selected = self.selected.saturating_sub(3);
            }
            return;
        }
        if code & 3 != 0 { return; } // left button only
        self.mouse_down = true;
        // Double-click on the timeline opens fullscreen detail.
        let now = Instant::now();
        let is_double = matches!(self.last_click, Some((t0, px, py)) if px as usize == x && py as usize == y && now.duration_since(t0) < Duration::from_millis(400));
        self.last_click = Some((now, x as u16, y as u16));
        if is_double && in_rect(&self.layout.timeline) && self.selected_row().is_some() {
            self.detail_full = true;
            return;
        }
        if in_rect(&self.layout.detail) {
            self.focus = Focus::Detail;
            return;
        }
        if in_rect(&self.layout.timeline) {
            self.focus = Focus::Timeline;
            let (_, ty, tw, _) = self.layout.timeline;
            let data_top = ty + 1; // below the box top border
            let visible = self.layout.timeline_visible.max(1);
            // Scrollbar: last inner column. Click jumps proportionally.
            if x == tw.saturating_sub(2) + self.layout.timeline.0 && self.view.len() > visible && y >= data_top {
                let frac = (y - data_top) as f64 / (visible.saturating_sub(1).max(1) as f64);
                self.selected = ((frac * (self.view.len() - 1) as f64) as usize).min(self.view.len().saturating_sub(1));
                return;
            }
            if y >= data_top {
                let idx = self.scroll + (y - data_top);
                if idx < self.view.len() { self.selected = idx; }
            }
        }
    }
    /// Returns true to quit.
    pub fn handle_key(&mut self, k: Key) -> bool {
        if self.mode != Mode::FilterInput { self.sync_view(); } // the keys below index into the view
        if let Key::Mouse { code, x, y, release } = k {
            if self.mode != Mode::FilterInput { self.handle_mouse(code, x, y, release); }
            return false;
        }
        match self.mode {
            Mode::FilterInput => match k {
                Key::Enter => { self.mode = Mode::Normal; }
                Key::Esc => { self.filter_text = self.filter_before.clone(); self.mode = Mode::Normal; self.view_stale = true; }
                Key::Backspace => { self.filter_draft.pop(); self.filter_text = self.filter_draft.clone(); self.view_stale = true; }
                Key::CtrlC => return true,
                Key::Char(c) if self.filter_draft.chars().count() < MAX_FILTER_CHARS => {
                    self.filter_draft.push(c);
                    self.filter_text = self.filter_draft.clone();
                    self.view_stale = true;
                }
                _ => {}
            },
            Mode::Palette => match k {
                Key::CtrlC => return true,
                Key::Esc | Key::CtrlP => { self.mode = Mode::Normal; }
                Key::Enter => {
                    let chosen = palette_filtered(&self.palette_query, PALETTE_COMMANDS).get(self.palette_index).map(|(id, _, _)| *id);
                    self.mode = Mode::Normal;
                    if let Some(id) = chosen { if self.run_palette(id) { return true; } }
                }
                Key::Backspace => { self.palette_query.pop(); self.palette_index = 0; }
                Key::Char(c) => { self.palette_query.push(c); self.palette_index = 0; }
                Key::Down => { let n = palette_filtered(&self.palette_query, PALETTE_COMMANDS).len(); if n > 0 { self.palette_index = (self.palette_index + 1).min(n - 1); } }
                Key::Up => { self.palette_index = self.palette_index.saturating_sub(1); }
                Key::PageDown => { let n = palette_filtered(&self.palette_query, PALETTE_COMMANDS).len(); if n > 0 { self.palette_index = (self.palette_index + 10).min(n - 1); } }
                Key::PageUp => { self.palette_index = self.palette_index.saturating_sub(10); }
                _ => {}
            },
            Mode::Help => match k {
                Key::Esc | Key::Char('?') => { self.mode = Mode::Normal; }
                Key::Char('q') => return true,
                Key::CtrlC => return true,
                Key::Down | Key::Char('j') | Key::Char('s') => { self.help_scroll += 1; }
                Key::Up | Key::Char('k') | Key::Char('w') => { self.help_scroll = self.help_scroll.saturating_sub(1); }
                Key::PageDown => { self.help_scroll += 10; }
                Key::PageUp => { self.help_scroll = self.help_scroll.saturating_sub(10); }
                _ => {}
            },
            Mode::Normal => {
                if self.globe_open {
                    match k {
                        Key::Esc | Key::Enter | Key::Char('q') | Key::Char('z') => { self.globe_open = false; }
                        Key::CtrlC => return true,
                        Key::Char(' ') => { self.globe_auto = !self.globe_auto; self.status = format!("globe rotation {}", if self.globe_auto { "on" } else { "paused" }); }
                        Key::Char('+') | Key::Char('=') => { self.globe_zoom = (self.globe_zoom * 1.15).clamp(0.5, 2.2); }
                        Key::Char('-') => { self.globe_zoom = (self.globe_zoom / 1.15).clamp(0.5, 2.2); }
                        Key::Down | Key::Char('j') | Key::Char('s') => { self.globe_pitch = (self.globe_pitch - 0.08).clamp(-1.2, 1.2); }
                        Key::Up | Key::Char('k') | Key::Char('w') => { self.globe_pitch = (self.globe_pitch + 0.08).clamp(-1.2, 1.2); }
                        Key::Char('d') | Key::Char('l') => { self.globe_yaw += 0.15; }
                        Key::Char('a') | Key::Char('h') => { self.globe_yaw -= 0.15; }
                        Key::PageDown => { self.globe_yaw += 0.5; }
                        Key::PageUp => { self.globe_yaw -= 0.5; }
                        _ => {}
                    }
                    return false;
                }
                if self.detail_full {
                    match k {
                        Key::Esc | Key::Enter | Key::Char('q') => { self.detail_full = false; }
                        Key::CtrlC => return true,
                        Key::Down | Key::Char('j') | Key::Char('s') => { self.detail_scroll = self.detail_scroll.saturating_add(1); }
                        Key::Up | Key::Char('k') | Key::Char('w') => { self.detail_scroll = self.detail_scroll.saturating_sub(1); }
                        Key::PageDown => { self.detail_scroll = self.detail_scroll.saturating_add(10); }
                        Key::PageUp => { self.detail_scroll = self.detail_scroll.saturating_sub(10); }
                        _ => {}
                    }
                    return false;
                }
                match k {
                    Key::CtrlC | Key::Char('q') => return true,
                    Key::Esc => return true,
                    Key::Char('?') => self.mode = Mode::Help,
                    Key::Enter => { if self.selected_row().is_some() { self.detail_full = true; self.detail_scroll = 0; } }
                    Key::Char('/') => { self.mode = Mode::FilterInput; self.filter_draft = self.filter_text.clone(); self.filter_before = self.filter_text.clone(); }
                    Key::Tab => { self.focus = match self.focus { Focus::Timeline => Focus::Detail, Focus::Detail => Focus::Timeline }; }
                    Key::Char('l') | Key::Char('d') => { self.focus = Focus::Detail; }
                    Key::Char('h') | Key::Char('a') => { self.focus = Focus::Timeline; }
                    Key::Char('m') => { self.type_mode = if self.type_mode == TypeMode::Metrics { TypeMode::All } else { TypeMode::Metrics }; self.selected = 0; self.scroll = 0; self.rebuild_view(); }
                    Key::Char('e') => { self.type_mode = if self.type_mode == TypeMode::Events { TypeMode::All } else { TypeMode::Events }; self.selected = 0; self.scroll = 0; self.rebuild_view(); }
                    Key::CtrlP => { self.mode = Mode::Palette; self.palette_query.clear(); self.palette_index = 0; }
                    Key::Char('t') => { self.theme_idx = (self.theme_idx + 1) % THEMES.len(); self.status = format!("theme: {}", self.theme().name); }
                    Key::Char('z') => { self.globe_open = true; self.globe_markers.clear(); }
                    Key::Char('[') => { self.split_pct = self.split_pct.saturating_sub(5).max(40); }
                    Key::Char(']') => { self.split_pct = (self.split_pct + 5).min(75); }
                    Key::Char('o') => self.cycle_sort(),
                    Key::Char('f') => { self.follow = !self.follow; self.status = format!("follow {}", if self.follow { "on" } else { "off" }); if self.follow && !self.view.is_empty() { self.selected = self.view.len() - 1; } }
                    Key::Char('A') => { self.auto_refresh = !self.auto_refresh; self.status = format!("auto-refresh {}", if self.auto_refresh { "on (2s)" } else { "off" }); }
                    Key::Char('r') => self.refresh_requested = true,
                    Key::Char('b') => self.toggle_bookmark(),
                    Key::Char('n') => self.jump_bookmark(true),
                    Key::Char('N') => self.jump_bookmark(false),
                    Key::Char('v') => self.jump_extreme(true),
                    Key::Char('V') => self.jump_extreme(false),
                    Key::Down | Key::Char('j') | Key::Char('s') => {
                        if self.focus == Focus::Detail { self.detail_scroll = self.detail_scroll.saturating_add(1); }
                        else if self.selected + 1 < self.view.len() { self.selected += 1; }
                    }
                    Key::Up | Key::Char('k') | Key::Char('w') => {
                        if self.focus == Focus::Detail { self.detail_scroll = self.detail_scroll.saturating_sub(1); }
                        else { self.selected = self.selected.saturating_sub(1); }
                    }
                    Key::PageDown => { self.selected = (self.selected + 20).min(self.view.len().saturating_sub(1)); }
                    Key::PageUp => { self.selected = self.selected.saturating_sub(20); }
                    Key::Home | Key::Char('g') => { self.selected = 0; self.detail_scroll = 0; }
                    Key::End | Key::Char('G') => { self.selected = self.view.len().saturating_sub(1); }
                    _ => {}
                }
            },
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::fixtures::{app_with, mrow};
    use crate::tui::data::summarize;
    use crate::tui::screen::build_lines;
    #[test]
    fn pasted_filter_rebuilds_once_and_is_bounded() {
        let mut app = app_with(vec![mrow(0, "cpu.user_ticks", 1.0), mrow(1, "mem.total_bytes", 2.0)]);
        app.handle_key(Key::Char('/'));
        for c in "mem".chars() { app.handle_key(Key::Char(c)); }
        assert_eq!(app.view.len(), 2, "typing must not rebuild per character");
        build_lines(&mut app, 100, 30);
        assert_eq!(app.view, vec![1], "the next frame shows the filtered rows");
        for _ in 0..5000 { app.handle_key(Key::Char('x')); }
        assert!(app.filter_text.chars().count() <= MAX_FILTER_CHARS);
        app.handle_key(Key::Esc);
        app.handle_key(Key::End); // indexes the view: must be in sync again
        assert_eq!((app.view.len(), app.selected), (2, 1));
    }
    #[test]
    fn cursor_and_bookmarks_follow_their_row() {
        let rows = |r: std::ops::Range<i64>| r.map(|i| mrow(i, if i % 2 == 0 { "cpu.user_ticks" } else { "mem.total_bytes" }, i as f64)).collect::<Vec<_>>();
        let mut app = app_with(rows(0..100));
        app.selected = 40;
        app.toggle_bookmark();
        app.filter_text = "cpu".into();
        app.rebuild_view();
        assert_eq!(app.selected_row().unwrap().id, 40, "filtering keeps the cursor on its row");
        // A refresh slides the window: every index shifts by 30.
        let keep = app.selected_row().map(row_key);
        app.loaded = app_with(rows(30..130)).loaded;
        app.rebuild_view_on(keep);
        assert_eq!(app.selected_row().unwrap().id, 40, "a refresh keeps the cursor on its row");
        app.selected = 0;
        app.jump_bookmark(true);
        assert_eq!(app.selected_row().unwrap().id, 40, "so does the bookmark");
    }
    #[test]
    fn globe_hover_shows_the_marker() {
        let mut app = app_with(vec![mrow(0, "cpu.user_ticks", 1.0)]);
        app.globe_open = true;
        app.globe_markers = vec![(10, 5, 0)];
        app.handle_mouse(35, 11, 6, false); // motion, no button, 1-based
        assert!(app.status.contains("cpu.user_ticks"), "{}", app.status);
    }
    #[test]
    fn sort_modes_reorder() {
        let rows = vec![
            mrow(0, "cpu.user_ticks", 10.0),
            mrow(1, "mem.available_bytes", 99.0),
            mrow(2, "cpu.user_ticks", 5.0),
        ];
        let row_text = vec![None; rows.len()];
        let loaded = Loaded { session: 1, session_open: false, summary: summarize(&rows), rows, hay: None, sev: Vec::new(), row_text, truncated: false };
        let mut app = App::new(loaded);
        app.sort_mode = SortMode::Name;
        app.rebuild_view();
        let names: Vec<&str> = app.view.iter().map(|&i| app.loaded.rows[i].name.as_str()).collect();
        assert_eq!(names, vec!["cpu.user_ticks", "cpu.user_ticks", "mem.available_bytes"]);
        app.sort_mode = SortMode::Value;
        app.rebuild_view();
        let vals: Vec<f64> = app.view.iter().map(|&i| app.loaded.rows[i].value.unwrap()).collect();
        assert_eq!(vals, vec![99.0, 10.0, 5.0]);
    }
}
