//! Raw mode, size and input of the terminal.

use std::io::Write;

static SAVED: std::sync::OnceLock<std::sync::Mutex<Option<libc::termios>>> = std::sync::OnceLock::new();
/// Leave raw mode, mouse reporting and the alternate screen. Safe to call twice.
fn restore_terminal() {
    if let Some(m) = SAVED.get().and_then(|mm| mm.lock().ok()).and_then(|g| *g) {
        unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &m) };
    }
    let mut so = std::io::stdout();
    let _ = write!(so, "\x1b[?1006l\x1b[?1003l\x1b[?1000l\x1b[?25h\x1b[?1049l");
    let _ = so.flush();
}
/// Raw mode for as long as it lives; also undone on panic.
pub struct RawGuard;
impl RawGuard {
    pub fn enable() -> Result<RawGuard, Box<dyn std::error::Error>> {
        if unsafe { libc::isatty(libc::STDIN_FILENO) } == 0 || unsafe { libc::isatty(libc::STDOUT_FILENO) } == 0 {
            return Err("tui needs a terminal (stdin and stdout must be ttys); use timeline/report/watch instead".into());
        }
        let mut saved: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(libc::STDIN_FILENO, &mut saved) } != 0 {
            return Err("tcgetattr failed".into());
        }
        // Restore even on panic: terminal must not stay in raw mode / alt screen.
        let prev_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore_terminal();
            prev_hook(info);
        }));
        let _ = SAVED.set(std::sync::Mutex::new(Some(saved)));
        let mut raw = saved;
        unsafe { libc::cfmakeraw(&mut raw); }
        if unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &raw) } != 0 {
            return Err("tcsetattr failed: cannot enter raw mode".into());
        }
        let mut so = std::io::stdout();
        // On failure the guard does not exist yet, so Drop would never restore:
        // undo raw mode here before returning.
        if let Err(e) = write!(so, "\x1b[?1049h\x1b[?25l\x1b[?1003h\x1b[?1006h").and_then(|_| so.flush()) {
            restore_terminal();
            return Err(e.into());
        }
        Ok(RawGuard)
    }
}
impl Drop for RawGuard {
    fn drop(&mut self) { restore_terminal(); }
}
/// (columns, rows), 80x24 if the terminal does not say.
pub fn term_size() -> (usize, usize) {
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    let r = unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut ws) };
    if r == 0 && ws.ws_col > 0 && ws.ws_row > 0 {
        (ws.ws_col as usize, ws.ws_row as usize)
    } else {
        (80, 24)
    }
}
/// Wait up to `ms` for input.
pub fn poll_readable(ms: i32) -> bool {
    let mut pfd = libc::pollfd { fd: libc::STDIN_FILENO, events: libc::POLLIN, revents: 0 };
    // HUP/ERR too: on terminal hangup poll wakes without POLLIN, and ignoring
    // it would spin forever instead of reading EOF and exiting.
    unsafe { libc::poll(&mut pfd, 1, ms) == 1 && (pfd.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0 }
}
/// One read(2) from stdin. Not std's Stdin: its internal buffer can swallow
/// input that poll() then no longer reports, leaving keys stuck until the next
/// one is pressed. Ok(None) means interrupted by a signal, Ok(Some(0)) is EOF.
pub fn read_stdin(buf: &mut [u8]) -> std::io::Result<Option<usize>> {
    let n = unsafe { libc::read(libc::STDIN_FILENO, buf.as_mut_ptr().cast(), buf.len()) };
    if n >= 0 { return Ok(Some(n as usize)); }
    let e = std::io::Error::last_os_error();
    if e.kind() == std::io::ErrorKind::Interrupted { Ok(None) } else { Err(e) }
}
