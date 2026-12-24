//! Color themes and color helpers.

#[derive(Clone, Copy)]
pub struct Theme {
    pub name: &'static str,
    pub accent: (u8, u8, u8),
    pub accent2: (u8, u8, u8),
    pub cpu: (u8, u8, u8),
    pub mem: (u8, u8, u8),
    pub disk: (u8, u8, u8),
    pub proc: (u8, u8, u8),
    pub net: (u8, u8, u8),
}
pub const THEMES: &[Theme] = &[
    Theme { name: "Midnight", accent: (0, 229, 255), accent2: (255, 0, 200), cpu: (255, 176, 0), mem: (0, 200, 255), disk: (255, 80, 220), proc: (80, 255, 140), net: (80, 140, 255) },
    Theme { name: "Matrix", accent: (0, 255, 65), accent2: (0, 180, 90), cpu: (140, 255, 140), mem: (0, 220, 160), disk: (170, 255, 170), proc: (0, 255, 65), net: (90, 200, 120) },
    Theme { name: "Sunset", accent: (255, 110, 64), accent2: (255, 45, 120), cpu: (255, 160, 0), mem: (255, 220, 120), disk: (255, 80, 80), proc: (255, 200, 80), net: (255, 140, 180) },
    Theme { name: "Mono", accent: (220, 220, 220), accent2: (140, 140, 140), cpu: (200, 200, 200), mem: (170, 170, 170), disk: (230, 230, 230), proc: (150, 150, 150), net: (190, 190, 190) },
];
pub fn push_fg(out: &mut String, c: (u8, u8, u8)) {
    use std::fmt::Write as _;
    let _ = write!(out, "\x1b[38;2;{};{};{}m", c.0, c.1, c.2);
}
pub fn push_bg(out: &mut String, c: (u8, u8, u8)) {
    use std::fmt::Write as _;
    let _ = write!(out, "\x1b[48;2;{};{};{}m", c.0, c.1, c.2);
}
pub fn rgb_fg(c: (u8, u8, u8)) -> String { let mut s = String::new(); push_fg(&mut s, c); s }
pub fn rgb_bg(c: (u8, u8, u8)) -> String { let mut s = String::new(); push_bg(&mut s, c); s }
/// Mix two colors: `f` 0 is `a`, 1 is `b`.
pub fn lerp(a: (u8, u8, u8), b: (u8, u8, u8), f: f64) -> (u8, u8, u8) {
    let mix = |x: u8, y: u8| (x as f64 + (y as f64 - x as f64) * f).round().clamp(0.0, 255.0) as u8;
    (mix(a.0, b.0), mix(a.1, b.1), mix(a.2, b.2))
}
/// Per-character truecolor gradient with a moving phase (animated header).
pub fn gradient_text(plain: &str, width: usize, phase: usize, theme: &Theme) -> String {
    let mut out = String::with_capacity(width * 20 + 4);
    let span = (width * 2).max(1);
    for (i, ch) in plain.chars().take(width).enumerate() {
        let p = ((i + phase) % span) as f64 / width.max(1) as f64;
        let f = if p <= 1.0 { p } else { 2.0 - p };
        push_fg(&mut out, lerp(theme.accent, theme.accent2, f));
        out.push(ch);
    }
    out.push_str("\x1b[0m");
    out
}
