//! Going on with a lock whose holder panicked (GOAL-50 F1, G-D3).
//!
//! The standard locks turn into an error for good once a thread panics while holding one, and an
//! `unwrap` on that error carries the panic to every other thread that takes the lock: one bad
//! frame or request would end the host. [`IgnorePoison::ignore_poison`] takes the value as the
//! panic left it instead, and says so in the log. The panic itself is not hidden: the programs'
//! panic hook logs it.
//!
//! That is right only where the value is still usable halfway through a change, which holds for the
//! locks that use this: queues, maps, counters, and states where a half-made change costs at most a
//! wrong status or one failed request. Where it would not, keep the `expect` and say why in an
//! `#[expect(clippy::expect_used, reason = "...")]`.
//!
//! It lives here because every crate with such locks can depend on this one, which depends on none
//! of them, so there is no dependency cycle. `ws-diag`, the only other such crate, is temporary.

use std::panic::Location;
use std::sync::LockResult;
use std::sync::atomic::{AtomicBool, Ordering};

pub trait IgnorePoison<T> {
    /// What the lock holds, also after a panic in a thread that held it. Works on what `Mutex`,
    /// `RwLock` and `Condvar` return.
    #[track_caller]
    fn ignore_poison(self) -> T;
}

impl<T> IgnorePoison<T> for LockResult<T> {
    #[inline]
    fn ignore_poison(self) -> T {
        /// A poisoned lock stays poisoned, and some are taken for every frame: only the first use
        /// in the process is logged.
        static LOGGED: AtomicBool = AtomicBool::new(false);
        match self {
            Ok(value) => value,
            Err(poisoned) => {
                note(&LOGGED, Location::caller());
                poisoned.into_inner()
            }
        }
    }
}

/// Logs that the lock taken at `place` was poisoned, unless `logged` says one was before.
#[cold]
fn note(logged: &AtomicBool, place: &Location<'_>) {
    // The load keeps later calls from writing to the shared flag.
    if !logged.load(Ordering::Relaxed) && !logged.swap(true, Ordering::Relaxed) {
        tracing::warn!(
            %place,
            "a thread panicked while it held a lock; going on with what it left (logged once)"
        );
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Condvar, Mutex, RwLock};
    use std::time::Duration;

    use super::*;

    /// Runs `f` on a thread of its own, where it must panic.
    fn panics(f: impl FnOnce() + Send + 'static) {
        assert!(std::thread::spawn(f).join().is_err());
    }

    fn poisoned_mutex() -> Arc<Mutex<Vec<u32>>> {
        let lock = Arc::new(Mutex::new(vec![1]));
        let held = lock.clone();
        panics(move || {
            let mut list = held.lock().unwrap();
            list.push(2);
            panic!("while holding the lock");
        });
        assert!(lock.is_poisoned());
        lock
    }

    #[test]
    fn a_healthy_lock_is_taken_as_usual() {
        let lock = Mutex::new(1);
        *lock.lock().ignore_poison() += 1;
        assert_eq!(lock.into_inner().ignore_poison(), 2);
    }

    #[test]
    fn a_poisoned_mutex_gives_what_the_panic_left_and_keeps_working() {
        let lock = poisoned_mutex();
        assert_eq!(*lock.lock().ignore_poison(), [1, 2]);
        lock.lock().ignore_poison().push(3);
        assert_eq!(*lock.lock().ignore_poison(), [1, 2, 3]);
    }

    #[test]
    fn a_poisoned_rwlock_can_be_read_and_written() {
        let lock = Arc::new(RwLock::new(1));
        let held = lock.clone();
        panics(move || {
            let _guard = held.write().unwrap();
            panic!("while holding the lock");
        });
        *lock.write().ignore_poison() += 1;
        assert_eq!(*lock.read().ignore_poison(), 2);
    }

    #[test]
    fn a_wait_on_a_poisoned_mutex_goes_on() {
        let lock = poisoned_mutex();
        let changed = Condvar::new();
        let guard = lock.lock().ignore_poison();
        let (guard, waited) = changed
            .wait_timeout(guard, Duration::from_millis(1))
            .ignore_poison();
        assert!(waited.timed_out());
        assert_eq!(guard.len(), 2);
    }
}
