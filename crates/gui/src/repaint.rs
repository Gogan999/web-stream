//! Asking the window to paint, and keeping it from spinning while only the tray icon shows.
//!
//! eframe 0.32 answers a due repaint by asking Windows for a paint message and polling, without
//! ever waiting, until that message arrives. Windows sends none to a window that is hidden or
//! minimized, so one repaint asked for then (a browser connecting, a check for updates, losing the
//! focus to the hiding itself) kept a whole core busy until something else happened to the window.
//! Over a week the tray app averaged 55% of a core that way (GOAL-50 E1b). Newer versions of eframe
//! fixed it (egui issue 7776).
//!
//! Until then nothing here asks egui for a repaint while the window is unseen: [`repaint`] only
//! notes that one is wanted. [`Unseen`], run by the thread that watches the service every few
//! seconds, then posts the paint message Windows doesn't send. That runs one pass, which is also
//! what keeps the tray's texts and a pending restart up to date, and puts eframe's loop back to
//! waiting. It also does so right after the window was hidden, and whenever the window's thread is
//! busy though unseen, since eframe and egui ask for repaints of their own.
//!
//! `WS_G50_HIDDEN=old` restores the plain repaints, for measuring.

use std::time::Duration;

use eframe::egui;

#[cfg(windows)]
pub use unseen::Unseen;

/// Paints the window soon, from any thread. While nobody sees the window that can take a few
/// seconds.
pub fn repaint(ctx: &egui::Context) {
    #[cfg(windows)]
    if unseen::put_off() {
        return;
    }
    ctx.request_repaint();
}

/// Like [`repaint`], after `delay` if the window is seen.
pub fn repaint_after(ctx: &egui::Context, delay: Duration) {
    #[cfg(windows)]
    if unseen::put_off() {
        return;
    }
    ctx.request_repaint_after(delay);
}

#[cfg(windows)]
mod unseen {
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    use eframe::egui;

    use crate::win;

    /// A repaint asked for while the window was unseen.
    static WANTED: AtomicBool = AtomicBool::new(false);

    /// Notes a repaint for later if nobody sees the window; false if it should be asked for now.
    pub fn put_off() -> bool {
        let unseen = !old() && win::is_unseen();
        if unseen {
            WANTED.store(true, Ordering::Relaxed);
        }
        unseen
    }

    fn old() -> bool {
        static OLD: OnceLock<bool> = OnceLock::new();
        *OLD.get_or_init(|| {
            let old = old_from_switch(std::env::var("WS_G50_HIDDEN").ok().as_deref());
            if old {
                tracing::info!("WS_G50_HIDDEN=old: a hidden window repaints as before");
            }
            old
        })
    }

    /// Whether the value of `WS_G50_HIDDEN` asks for the old repaints; anything but `old` is the
    /// default.
    fn old_from_switch(value: Option<&str>) -> bool {
        value.is_some_and(|v| v.trim().eq_ignore_ascii_case("old"))
    }

    /// Runs the passes of an unseen window.
    pub struct Unseen {
        ctx: egui::Context,
        /// When it last looked at the unseen window, and the CPU time its thread had used by then.
        last: Option<(Instant, Option<Duration>)>,
    }

    impl Unseen {
        pub fn new(ctx: egui::Context) -> Self {
            Self { ctx, last: None }
        }

        /// Runs a pass if the window is unseen and needs one. True if it did: look again in a
        /// second, since one pass can ask for another.
        pub fn look(&mut self) -> bool {
            if old() {
                return false;
            }
            if !win::is_unseen() {
                self.last = None;
                // Asked for just before the window was shown.
                if WANTED.swap(false, Ordering::Relaxed) {
                    self.ctx.request_repaint();
                }
                return false;
            }
            let wanted = WANTED.swap(false, Ordering::Relaxed);
            let now = (Instant::now(), win::window_thread_time());
            let used = self.last.replace(now).map(|(at, time)| {
                let used = now
                    .1
                    .zip(time)
                    .map(|(now, before)| now.saturating_sub(before));
                (used, now.0.duration_since(at))
            });
            let pass = wanted || needs_pass(used);
            if pass {
                win::paint_unseen();
            }
            pass
        }
    }

    /// Whether to run a pass nobody asked for. `used` is the CPU time the window's thread used and
    /// the time that passed since the last look, `None` at the first look since the window was
    /// hidden: hiding it makes eframe repaint, so it is spinning by now. An unknown CPU time counts
    /// as busy, as a pass a second costs far less than a missed spin.
    fn needs_pass(used: Option<(Option<Duration>, Duration)>) -> bool {
        match used {
            None | Some((None, _)) => true,
            Some((Some(cpu), elapsed)) => cpu > elapsed / 10,
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn a_quiet_hidden_window_gets_no_passes() {
            let look = Duration::from_secs(3);
            assert!(needs_pass(None), "just hidden");
            assert!(needs_pass(Some((Some(look), look))), "spinning");
            assert!(needs_pass(Some((None, look))), "not known");
            assert!(!needs_pass(Some((Some(Duration::ZERO), look))));
            let one_pass = Duration::from_millis(20);
            assert!(!needs_pass(Some((Some(one_pass), Duration::from_secs(1)))));
        }

        #[test]
        fn only_old_restores_the_plain_repaints() {
            assert!(!old_from_switch(None));
            assert!(!old_from_switch(Some("1")));
            assert!(old_from_switch(Some("old")));
        }
    }
}
