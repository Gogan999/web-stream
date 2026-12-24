//! A panic hook that writes to the program's log, and a stop for panics where Windows calls into
//! this code.
//!
//! The installed programs have no console, and the tray app has no standard error at all, so what
//! the default hook prints is lost: the tray app's crashes (GOAL-50 C10) left only an exception
//! code in Windows' event log. [`log_panics`] adds the message, the place and a backtrace to the
//! log each program already writes: `ws-host-gui.log`, `service.log`, `host.log`, `network.log`.
//! It then runs the hook that was there before, and changes nothing about what the panic does
//! next, so exit codes stay as they were.
//!
//! A panic can't unwind through a callback that Windows calls (`extern "system"`): Rust aborts
//! there, which Windows reports as fail-fast 0xc0000409. [`caught`] ends such a panic inside the
//! callback, where losing one tray click or one clipboard change is better than losing the host.
//! It is not for a callback whose abort something waits for: the service's main function is left
//! alone, since only a process that dies makes Windows start the service again.

use std::any::Any;
use std::backtrace::Backtrace;
use std::panic::{self, AssertUnwindSafe};
use std::sync::Once;

/// From now on a panic on any thread is written to the log, also one that is caught later. Does
/// nothing when called again.
pub fn log_panics() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let before = panic::take_hook();
        panic::set_hook(Box::new(move |info| {
            let place = info
                .location()
                .map_or_else(|| "an unknown place".into(), ToString::to_string);
            // With addresses (`#`) and the program's own: an installed copy has no symbols next to
            // it, and the two are what finds the lines in the build's.
            tracing::error!(
                "panic at {place}: {}\nprogram loaded at {:#x}, backtrace:\n{:#}",
                message(info.payload()),
                load_address(),
                Backtrace::force_capture()
            );
            before(info);
        }));
    });
}

/// Runs `f`, which Windows called, and ends a panic in it here: `None`, with a line in the log
/// naming `what`. The hook has logged the panic itself by then.
pub fn caught<T>(what: &str, f: impl FnOnce() -> T) -> Option<T> {
    match panic::catch_unwind(AssertUnwindSafe(f)) {
        Ok(value) => Some(value),
        Err(_) => {
            tracing::error!("{what} panicked; carrying on without it");
            None
        }
    }
}

fn message(payload: &(dyn Any + Send)) -> &str {
    if let Some(s) = payload.downcast_ref::<&'static str>() {
        s
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s
    } else {
        "(no message)"
    }
}

/// Where this program's exe is loaded; 0 if unknown.
fn load_address() -> usize {
    #[cfg(windows)]
    {
        // SAFETY: no name: the exe itself, whose handle needs no closing.
        unsafe { windows::Win32::System::LibraryLoader::GetModuleHandleW(None) }
            .map_or(0, |module| module.0 as usize)
    }
    #[cfg(not(windows))]
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_panic_in_a_callback_ends_there() {
        assert_eq!(caught("a test", || 7), Some(7));
        assert_eq!(caught::<()>("a test", || panic!("on purpose")), None);
        assert_eq!(caught("a test", || 8), Some(8));
    }

    #[test]
    fn both_kinds_of_panic_message_are_read() {
        assert_eq!(message(&"plain"), "plain");
        assert_eq!(message(&format!("with {}", 1)), "with 1");
        assert_eq!(message(&7u32), "(no message)");
    }
}
