//! Turning input bytes into keys and mouse events.

use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq)]
pub enum Key {
    Char(char),
    Enter,
    Esc,
    Backspace,
    Tab,
    Up,
    Down,
    PageUp,
    PageDown,
    Home,
    End,
    CtrlC,
    CtrlP,
    Mouse { code: u32, x: u16, y: u16, release: bool },
    Other,
}
/// Stateful byte-stream parser: escape sequences split across reads are held
/// until complete (a lone Esc flushes after 50ms), SGR mouse reports and
/// modified-arrow sequences (ESC [ 1;5A etc.) are understood.
pub struct InputParser {
    pub buf: Vec<u8>,
    pub pos: usize, // consumed prefix of buf; compacted once it passes half
    pub pending_since: Option<Instant>,
}
impl Default for InputParser {
    fn default() -> Self { Self::new() }
}
impl InputParser {
    pub fn new() -> Self { Self { buf: Vec::new(), pos: 0, pending_since: None } }
    /// Unconsumed bytes. A cursor instead of draining from the front keeps
    /// parsing a large paste linear instead of O(n^2).
    pub fn pending(&self) -> &[u8] { &self.buf[self.pos..] }
    pub fn consume(&mut self, n: usize) {
        self.pos += n;
        if self.pos >= self.buf.len() {
            self.buf.clear();
            self.pos = 0;
        } else if self.pos > self.buf.len() / 2 {
            self.buf.drain(..self.pos);
            self.pos = 0;
        }
    }
    /// Add bytes and return the keys they complete.
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<Key> {
        self.buf.extend_from_slice(bytes);
        let mut out = Vec::new();
        loop {
            if self.pending().is_empty() { break; }
            match self.parse_one() {
                Some(k) => out.push(k),
                None => break, // incomplete sequence: wait for more bytes
            }
        }
        if self.pending().len() > 64 {
            // Hostile/incomplete sequence: never grow or rescan without bound.
            self.buf.clear();
            self.pos = 0;
            out.push(Key::Other);
        }
        // Refresh the deadline on every new byte: a sequence trickling in must
        // not be flushed mid-way.
        self.pending_since = if self.pending().is_empty() { None } else { Some(Instant::now()) };
        out
    }
    /// After a timeout, a lone ESC is a real Esc key; other partial junk is Other.
    pub fn flush_expired(&mut self, now: Instant) -> Vec<Key> {
        match self.pending_since {
            Some(s) if now.duration_since(s) >= Duration::from_millis(50) && !self.pending().is_empty() => {
                let was_lone_esc = self.pending() == [27];
                self.buf.clear();
                self.pos = 0;
                self.pending_since = None;
                vec![if was_lone_esc { Key::Esc } else { Key::Other }]
            }
            _ => Vec::new(),
        }
    }
    #[cfg(test)]
    pub fn flush_all(&mut self) -> Vec<Key> {
        if self.pending().is_empty() { return Vec::new(); }
        let was_lone_esc = self.pending() == [27];
        self.buf.clear();
        self.pos = 0;
        self.pending_since = None;
        vec![if was_lone_esc { Key::Esc } else { Key::Other }]
    }
    /// Parse one complete key from the front of the buffer; None = need more bytes.
    pub fn parse_one(&mut self) -> Option<Key> {
        let b = *self.pending().first()?;
        match b {
            3 => { self.consume(1); Some(Key::CtrlC) }
            16 => { self.consume(1); Some(Key::CtrlP) }
            21 => { self.consume(1); Some(Key::PageUp) }   // Ctrl-U
            4 => { self.consume(1); Some(Key::PageDown) } // Ctrl-D
            b'\r' | b'\n' => { self.consume(1); Some(Key::Enter) }
            b'\t' => { self.consume(1); Some(Key::Tab) }
            127 | 8 => { self.consume(1); Some(Key::Backspace) }
            27 => {
                if self.pending().len() < 2 { return None; }
                if self.pending()[1] == b'[' {
                    // SGR mouse: ESC [ < code ; x ; y M/m
                    if self.pending().len() >= 3 && self.pending()[2] == b'<' {
                        let (end, code, x, y, release) = {
                            let seq = self.pending();
                            let end = seq.iter().position(|&c| c == b'M' || c == b'm')?;
                            let body = std::str::from_utf8(&seq[3..end]).unwrap_or("");
                            let mut parts = body.split(';');
                            let code: u32 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
                            let x: u16 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
                            let y: u16 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
                            (end, code, x, y, seq[end] == b'm')
                        };
                        self.consume(end + 1);
                        return Some(Key::Mouse { code, x, y, release });
                    }
                    let (s, n) = {
                        let seq = self.pending();
                        let mut j = 2;
                        while j < seq.len() && !(0x40..=0x7e).contains(&seq[j]) { j += 1; }
                        if j >= seq.len() { return None; }
                        (std::str::from_utf8(&seq[2..=j]).unwrap_or("").to_string(), j + 1)
                    };
                    self.consume(n);
                    // Final byte decides; modifier params (1;5 etc.) are ignored.
                    return Some(match s.chars().last() {
                        Some('A') => Key::Up,
                        Some('B') => Key::Down,
                        Some('H') => Key::Home,
                        Some('F') => Key::End,
                        // "5~", or "5;2~" with a modifier.
                        Some('~') => match s.trim_end_matches('~').split(';').next().unwrap_or("") {
                            "5" => Key::PageUp,
                            "6" => Key::PageDown,
                            "1" | "7" => Key::Home,
                            "4" | "8" => Key::End,
                            _ => Key::Other,
                        },
                        _ => Key::Other,
                    });
                }
                if self.pending()[1] == b'O' {
                    if self.pending().len() < 3 { return None; }
                    let c = self.pending()[2];
                    self.consume(3);
                    return Some(match c { b'A' => Key::Up, b'B' => Key::Down, b'H' => Key::Home, b'F' => Key::End, _ => Key::Other });
                }
                self.consume(1);
                Some(Key::Esc)
            }
            b if b < 0x20 => { self.consume(1); Some(Key::Other) }
            _ => {
                // One UTF-8 char; decode at most 4 bytes and hold an incomplete
                // trailing char until more arrive. No owned String per key.
                let mut invalid = false;
                let parsed: Option<(char, usize)> = {
                    let view = self.pending();
                    let take = view.len().min(4);
                    match std::str::from_utf8(&view[..take]) {
                        Ok(s) => s.chars().next().map(|c| (c, c.len_utf8())),
                        Err(e) if e.valid_up_to() > 0 => {
                            let valid = e.valid_up_to();
                            std::str::from_utf8(&view[..valid]).ok().and_then(|s| s.chars().next()).map(|c| (c, c.len_utf8()))
                        }
                        Err(e) if e.error_len().is_none() => return None,
                        Err(_) => { invalid = true; None }
                    }
                };
                if invalid { self.consume(1); return Some(Key::Other); }
                let (c, n) = parsed?;
                self.consume(n);
                Some(Key::Char(c))
            }
        }
    }
}
#[cfg(test)]
pub fn parse_keys(bytes: &[u8]) -> Vec<Key> {
    let mut p = InputParser::new();
    let mut out = p.feed(bytes);
    out.extend(p.flush_all());
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parse_plain_and_ctrl() {
        assert_eq!(parse_keys(b"jq"), vec![Key::Char('j'), Key::Char('q')]);
        assert_eq!(parse_keys(&[3]), vec![Key::CtrlC]);
        assert_eq!(parse_keys(b"\r"), vec![Key::Enter]);
        assert_eq!(parse_keys(&[27]), vec![Key::Esc]);
    }
    #[test]
    fn parse_arrows_and_pages() {
        assert_eq!(parse_keys(b"\x1b[A\x1b[B"), vec![Key::Up, Key::Down]);
        assert_eq!(parse_keys(b"\x1b[5~\x1b[6~"), vec![Key::PageUp, Key::PageDown]);
        assert_eq!(parse_keys(b"\x1b[H\x1b[F"), vec![Key::Home, Key::End]);
        assert_eq!(parse_keys(b"\x1b[Z"), vec![Key::Other]); // shift-tab: unhandled, not a crash
        assert_eq!(parse_keys(b"/cpu\x7f"), vec![Key::Char('/'), Key::Char('c'), Key::Char('p'), Key::Char('u'), Key::Backspace]);
    }
    #[test]
    fn parser_handles_split_sequences() {
        let mut p = InputParser::new();
        assert!(p.feed(b"\x1b").is_empty()); // lone ESC held, not yet a key
        assert_eq!(p.feed(b"[B"), vec![Key::Down]); // completes the arrow
        let mut p = InputParser::new();
        assert!(p.feed(b"\x1b[").is_empty());
        assert!(p.feed(&[1; 0]).is_empty());
        assert_eq!(p.feed(b"5~"), vec![Key::PageUp]);
        // Lone Esc flushes after timeout.
        let mut p = InputParser::new();
        assert!(p.feed(&[27]).is_empty());
        assert_eq!(p.flush_expired(Instant::now() + Duration::from_millis(60)), vec![Key::Esc]);
    }
    #[test]
    fn parser_large_paste_stays_linear_and_bounded() {
        let mut p = InputParser::new();
        let mut keys = Vec::new();
        let paste = b"hello world ".repeat(200);
        for chunk in paste.chunks(7) {
            keys.extend(p.feed(chunk));
            assert!(p.buf.len() <= 64, "buffer must stay bounded during a paste: {}", p.buf.len());
        }
        assert_eq!(keys.len(), paste.len());
        assert!(keys.iter().all(|k| matches!(k, Key::Char(_))));
        assert!(p.buf.is_empty());
    }
    #[test]
    fn parser_split_utf8_and_invalid_bytes() {
        let mut p = InputParser::new();
        assert!(p.feed(&[0xC3]).is_empty(), "incomplete multibyte char waits");
        assert_eq!(p.feed(&[0xA9]), vec![Key::Char('é')]);
        // Invalid byte in the middle: one Other, then the rest still parses.
        assert_eq!(p.feed(&[0xFF, b'j']), vec![Key::Other, Key::Char('j')]);
        // Truncated prefix at the end of a paste must not be lost or rescanned.
        let mut p = InputParser::new();
        let mut out = p.feed("aé".as_bytes());
        out.extend(p.feed(&[0xC3]));
        assert_eq!(out, vec![Key::Char('a'), Key::Char('é')]);
        assert_eq!(p.pending(), &[0xC3]);
    }
    #[test]
    fn parser_handles_mouse_and_modifiers() {
        assert_eq!(parse_keys(b"\x1b[<65;10;5M"), vec![Key::Mouse { code: 65, x: 10, y: 5, release: false }]);
        assert_eq!(parse_keys(b"\x1b[<0;3;2m"), vec![Key::Mouse { code: 0, x: 3, y: 2, release: true }]);
        assert_eq!(parse_keys(b"\x1b[1;5A"), vec![Key::Up]); // ctrl+up
        assert_eq!(parse_keys(b"\x1bOA"), vec![Key::Up]); // SS3 arrow
        assert_eq!(parse_keys(b"\x1b[5;2~\x1b[6;5~"), vec![Key::PageUp, Key::PageDown]); // shift/ctrl + page
        assert_eq!(parse_keys(b"\x1b[3~"), vec![Key::Other]); // delete
    }
    #[test]
    fn hostile_escape_sequence_stays_bounded() {
        let mut p = InputParser::new();
        let mut out = p.feed(b"\x1b[");
        out.extend(p.feed(&[b'0'; 200]));
        assert!(p.buf.len() <= 64, "incomplete sequence must not grow unbounded: {}", p.buf.len());
        assert!(out.contains(&Key::Other), "junk sequence must be flushed as Other");
    }
}
