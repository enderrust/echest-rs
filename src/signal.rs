//! Stop flag and signal handlers.

use std::sync::atomic::{AtomicBool, Ordering};

/// Set by a signal; every loop checks it at least once a second.
pub static STOP: AtomicBool = AtomicBool::new(false);
extern "C" fn on_signal(_: libc::c_int) { STOP.store(true, Ordering::SeqCst); }
/// Ctrl-C, systemctl stop and a closed terminal all end in a clean shutdown.
pub fn install_signals() {
    unsafe {
        libc::signal(libc::SIGINT, on_signal as *const () as usize);
        libc::signal(libc::SIGTERM, on_signal as *const () as usize);
        libc::signal(libc::SIGHUP, on_signal as *const () as usize); // terminal close = graceful flush, not abrupt kill
    }
}
