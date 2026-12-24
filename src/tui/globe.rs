//! The globe view.

use crate::timeline::TimelineRow;
use super::app::App;
use super::theme::{lerp, push_bg, push_fg};
use super::widgets::trunc;

/// Rotate a point on the unit sphere; z > 0 faces the viewer.
fn project(lat: f64, lon: f64, yaw: f64, pitch: f64) -> (f64, f64, f64) {
    let lam = lon + yaw;
    let x = lat.cos() * lam.sin();
    let y0 = lat.sin();
    let z0 = lat.cos() * lam.cos();
    let y = y0 * pitch.cos() - z0 * pitch.sin();
    let z = y0 * pitch.sin() + z0 * pitch.cos();
    (x, y, z)
}
fn marker_latlon(row: &TimelineRow, duration_s: f64, idx: usize) -> (f64, f64) {
    // Degrees: lon sweeps the session timeline; lat bands by metric family (+ deterministic scatter).
    let lon = if duration_s > 0.0 { ((row.elapsed as f64 / 1e9) / duration_s * 360.0) % 360.0 } else { (idx as f64 * 10.0) % 360.0 };
    let base = if !row.is_metric {
        55.0
    } else if row.name.starts_with("cpu.") {
        35.0
    } else if row.name.starts_with("mem.") {
        15.0
    } else if row.name.starts_with("disk.") {
        -10.0
    } else if row.name.starts_with("process.") {
        -30.0
    } else if row.name.starts_with("net.") {
        -50.0
    } else {
        0.0
    };
    let scatter = ((idx * 37) % 21) as f64 - 10.0;
    (base + scatter, lon)
}
fn continent_at(y0: f64, c: f64, lon: f64) -> f64 {
    // Procedural landmass field (sum of travelling sines); >0.12 reads as land.
    // Two octaves: the two short-wavelength octaves cost 2 sin() more per
    // sample and only add fine coastline noise, which supersampling blurs.
    // Lat terms are derived from y0 = sin(lat), c = cos(lat) instead of asin().
    let s2 = 2.0 * y0 * c;
    let s4 = 4.0 * y0 * c * (c * c - y0 * y0);
    let c4 = 8.0 * c * c * c * c - 8.0 * c * c + 1.0;
    let (s13, c13) = (1.3 * lon).sin_cos();
    (3.0 * lon + 1.7 * s2).sin() * 0.6 + (s4 * c13 - c4 * s13) * 0.35
}
#[cfg(test)]
pub fn continent(lat: f64, lon: f64) -> f64 { continent_at(lat.sin(), lat.cos(), lon) }
pub fn marker_radius(sev: f64) -> i32 {
    if sev >= 0.85 { 3 } else if sev >= 0.65 { 2 } else if sev >= 0.45 { 1 } else { 0 }
}
fn globe_radius(canvas_w: usize, sub_h: usize, zoom: f64) -> f64 {
    // 0.8 fit factor leaves headroom for the atmosphere rim (1.12x disc
    // radius) so the planet never clips at the canvas edge at zoom=1.
    ((canvas_w.min(sub_h)) as f64 / 2.0 * zoom * 0.8).max(1.0)
}
/// The globe: one marker per ~1/240 of the rows, longitude is time, latitude
/// the metric family, size the severity. Refills `globe_markers` for the mouse.
pub fn render_globe(app: &mut App, w: usize, h: usize) -> Vec<String> {
    let theme = *app.theme();
    let pitch = app.globe_pitch + (app.frame_count as f64 * 0.006).sin() * 0.25;
    let legend_h = 6usize;
    let canvas_h = h.saturating_sub(legend_h).max(1);
    let canvas_w = w;
    // Half-block subpixels: 2 sub-rows per terminal row (cells are ~2:1 tall:wide).
    let sub_h = canvas_h * 2;
    let radius = globe_radius(canvas_w, sub_h, app.globe_zoom);
    let cx = (canvas_w as f64) / 2.0;
    let cy = (sub_h as f64) / 2.0;
    // Loop-invariant: was recomputed for every supersample of every subcell.
    let (pc, ps) = (pitch.cos(), pitch.sin());
    // Subcell grid of RGB colors; None = empty space. Flat and reused across
    // frames: clear+resize keeps its capacity instead of allocating rows.
    let mut grid = std::mem::take(&mut app.globe_grid);
    grid.clear();
    grid.resize(canvas_w * sub_h, None);
    let light = (-0.45f64, 0.65f64, 0.62f64);
    let llen = (light.0 * light.0 + light.1 * light.1 + light.2 * light.2).sqrt();
    let light = (light.0 / llen, light.1 / llen, light.2 / llen);
    let dark = (5u8, 5u8, 15u8);
    // 2x2 supersampling per subcell: edge/coastline coverage blends, so the
    // silhouette and shores move smoothly instead of popping cell by cell.
    // Well inside the disc one centre sample is enough (weighted as 4).
    let surface_color = |y0: f64, lo: f64, nx: f64, ny: f64, z: f64| -> (u8, u8, u8) {
        let lambert = (nx * light.0 + ny * light.1 + z * light.2).clamp(-1.0, 1.0);
        let shade = (0.18 + 0.82 * ((lambert + 0.4) / 1.4).clamp(0.0, 1.0)).clamp(0.0, 1.0);
        let c = (1.0 - y0 * y0).max(0.0).sqrt();
        let land_mix = ((continent_at(y0, c, lo) - 0.02) / 0.2).clamp(0.0, 1.0);
        let land_mix = land_mix * land_mix * (3.0 - 2.0 * land_mix); // smoothstep
        let base = lerp(theme.accent2, theme.accent, land_mix);
        lerp(dark, base, 0.25 + 0.75 * shade)
    };
    for sy2 in 0..sub_h {
        for sx in 0..canvas_w {
            let cnx = (sx as f64 - cx) / radius;
            let cny = (cy - sy2 as f64) / radius;
            let cr2 = cnx * cnx + cny * cny;
            // All corners are inside when the centre is comfortably inside.
            let samples: &[(f64, f64, u32)] = if cr2 < 0.9 {
                &[(0.0, 0.0, 4)]
            } else {
                &[(-0.25, -0.25, 1), (-0.25, 0.25, 1), (0.25, -0.25, 1), (0.25, 0.25, 1)]
            };
            let mut acc: Option<(i32, i32, i32, u32)> = None; // r,g,b,weight inside disc
            for &(dx, dy, weight) in samples {
                let nx = (sx as f64 + dx - cx) / radius;
                let ny = (cy - (sy2 as f64 + dy)) / radius;
                let r2 = nx * nx + ny * ny;
                if r2 > 1.0 { continue; }
                let z = (1.0 - r2).sqrt();
                let y0 = ny * pc + z * ps;
                let z0 = -ny * ps + z * pc;
                let lon = (nx.atan2(z0) - app.globe_yaw).rem_euclid(std::f64::consts::TAU);
                let c = surface_color(y0, lon, nx, ny, z);
                let a = acc.get_or_insert((0, 0, 0, 0));
                a.0 += c.0 as i32 * weight as i32;
                a.1 += c.1 as i32 * weight as i32;
                a.2 += c.2 as i32 * weight as i32;
                a.3 += weight;
            }
            let cell = &mut grid[sy2 * canvas_w + sx];
            if let Some((r, g, b, n)) = acc {
                let q = |v: i32| (((v / n as i32) + 4) / 8 * 8).min(255) as u8;
                let avg = (q(r), q(g), q(b));
                // Partial coverage (silhouette edge): blend toward background.
                let cov = n as f64 / 4.0;
                *cell = Some(if cov >= 0.99 { avg } else { lerp(dark, avg, 0.3 + 0.7 * cov) });
            } else {
                // Outside disc: atmosphere rim (by centre sample) + sparse stars.
                let r2 = cr2;
                if r2 <= 1.12 {
                    let f = ((r2 - 1.0) / 0.12).clamp(0.0, 1.0);
                    *cell = Some(lerp(theme.accent, dark, 0.35 + f * 0.55));
                } else if (sx * 73 + sy2 * 149) % 97 == 0 {
                    *cell = Some((120, 120, 160));
                }
            }
        }
    }
    // Severity-scaled markers: disc radius by severity tier.
    app.globe_markers.clear();
    let dur = app.loaded.summary.duration_s;
    let stride = (app.loaded.rows.len() / 240).max(1);
    for idx in (0..app.loaded.rows.len()).step_by(stride) {
        let row = &app.loaded.rows[idx];
        let sev = app.loaded.sev.get(idx).copied().unwrap_or(0.05);
        let (latd, lond) = marker_latlon(row, dur, idx);
        let (x, y, z) = project(latd.to_radians(), lond.to_radians(), app.globe_yaw, pitch);
        if z <= 0.1 { continue; }
        let mcx = (cx + x * radius).round() as i32;
        let mcy = (cy - y * radius).round() as i32;
        if mcx < -4 || mcy < -4 || mcx >= canvas_w as i32 + 4 || mcy >= sub_h as i32 + 4 { continue; }
        let fam = if row.is_metric {
            if row.name.starts_with("cpu.") { theme.cpu } else if row.name.starts_with("mem.") { theme.mem } else if row.name.starts_with("disk.") { theme.disk } else if row.name.starts_with("process.") { theme.proc } else if row.name.starts_with("net.") { theme.net } else { theme.accent2 }
        } else { theme.accent2 };
        let mcolor = if sev >= 0.85 { theme.accent2 } else { lerp(fam, (255, 255, 255), sev * 0.35) };
        let mcolor = if sev < 0.2 { lerp(mcolor, dark, 0.45) } else { mcolor };
        let rad = marker_radius(sev);
        for dy in -rad..=rad {
            for dx in -rad..=rad {
                let d2 = dx * dx + dy * dy;
                if d2 > (rad + 1) * (rad + 1) { continue; }
                let (px, py) = (mcx + dx, mcy + dy);
                if px >= 0 && py >= 0 && (px as usize) < canvas_w && (py as usize) < sub_h {
                    let cell = &mut grid[py as usize * canvas_w + px as usize];
                    if d2 <= rad * rad + if rad == 1 { 1 } else { 0 } {
                        *cell = Some(mcolor);
                    } else if let Some(old) = *cell {
                        *cell = Some(lerp(old, mcolor, 0.5)); // feathered halo ring
                    }
                }
            }
        }
        if mcx >= 0 && mcy >= 0 && (mcx as usize) < canvas_w && (mcy as usize) < sub_h {
            app.globe_markers.push((mcx as usize + 1, (mcy as usize) / 2 + 2, idx));
        }
    }
    // Encode subcell pairs into half-blocks: ▀ (fg=top,bg=bottom), ▄, █, or space.
    let mut lines: Vec<String> = Vec::new();
    for row_i in 0..canvas_h {
        let top = &grid[row_i * 2 * canvas_w..(row_i * 2 + 1) * canvas_w];
        let bot = &grid[(row_i * 2 + 1) * canvas_w..(row_i * 2 + 2) * canvas_w];
        let mut line = String::new();
        for x in 0..canvas_w {
            match (top[x], bot[x]) {
                (None, None) => line.push(' '),
                (Some(c), None) => { push_fg(&mut line, c); line.push('▀'); line.push_str("\x1b[0m"); }
                (None, Some(c)) => { push_fg(&mut line, c); line.push('▄'); line.push_str("\x1b[0m"); }
                (Some(ct), Some(cb)) => {
                    push_fg(&mut line, ct);
                    if ct == cb {
                        line.push('█');
                    } else {
                        push_bg(&mut line, cb);
                        line.push('▀');
                    }
                    line.push_str("\x1b[0m");
                }
            }
        }
        lines.push(line);
    }
    app.globe_grid = grid;
    let yaw_deg = ((app.globe_yaw.to_degrees() % 360.0) + 360.0) % 360.0;
    lines.push(trunc(&format!("yaw {yaw_deg:.0}° · pitch {:.0}° · zoom {:.1}x · {} · {} markers · size ∝ severity", pitch.to_degrees(), app.globe_zoom, if app.globe_auto { "rotating (space pauses)" } else { "paused" }, app.globe_markers.len()), w));
    lines.push(trunc(&format!("selected: {}", if app.status.is_empty() { "(click a marker)".to_string() } else { app.status.clone() }), w));
    lines.push(trunc("severity size: ███ ≥85% · ██ ≥65% · ▓ ≥45% · ▒ low · · normal log", w));
    lines.push(trunc("drag or hjkl/arrows rotate · wheel zoom · hover/click marker · Esc back", w));
    while lines.len() < h { lines.push(" ".repeat(w)); }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::fixtures::mrow;
    use crate::tui::severity::tier_label;
    #[test]
    fn globe_projection_and_markers() {
        let (x, y, z) = project(0.0, 0.0, 0.0, 0.0);
        assert!(z > 0.99 && x.abs() < 1e-9 && y.abs() < 1e-9, "{x},{y},{z}");
        let (_, _, zb) = project(0.0, std::f64::consts::PI, 0.0, 0.0);
        assert!(zb < -0.99, "back face must be hidden: {zb}");
        let (_, _, zr) = project(0.0, 0.0, std::f64::consts::PI / 2.0, 0.0);
        assert!(zr.abs() < 0.01, "rotated 90deg edge-on: {zr}");
        let r = mrow(5 * 1_000_000_000, "cpu.user_ticks", 1.0);
        let (lat, lon) = marker_latlon(&r, 10.0, 3);
        assert_eq!(lon, 180.0);
        assert!((25.0..=45.0).contains(&lat), "cpu lat band: {lat}");
    }
    #[test]
    fn globe_radius_fits_canvas() {
        let r = globe_radius(108, 50, 1.0);
        assert_eq!(r, 20.0);
        assert!(r * 1.12 <= 25.0, "rim must fit vertically: {r}");
        assert!(r * 1.12 <= 54.0, "rim must fit horizontally: {r}");
        assert_eq!(tier_label(0.9), "CRITICAL");
        assert_eq!(tier_label(0.5), "MEDIUM");
        assert_eq!(tier_label(0.1), "normal");
    }
}
