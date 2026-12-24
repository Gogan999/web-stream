//! How the capture thread gets back to work after it lost the desktop or the encoder, kept free of
//! GPU calls.
//!
//! # Two kinds of trouble (GOAL-50 C8)
//!
//! Windows takes desktop duplication away whenever the desktop changes under it: the lock screen,
//! a UAC prompt, a mode change. That is no fault, and it can last as long as the PC stays locked,
//! so the capture thread keeps asking for it back until it gets it. A GPU or encoder error is a
//! fault: the device and encoder are rebuilt, but only [`MAX_FAULTS`] times in [`FAULT_WINDOW`],
//! so a broken device ends the pipeline instead of looping.
//!
//! A display that Windows no longer lists is a lost desktop too, also when a fault came first: a
//! driver reset hides it for seconds, and there is nothing to rebuild for until it is back. Once
//! it has been missing for [`MISSING_FOR`], capture moves to the primary display. If there is none
//! either (the PC locked and its monitors dropped off), it waits for one, and the browser keeps
//! the last picture: ending the pipeline would leave the video dead after the monitor returned,
//! since the host opens a new one only once. Monitors wake one after another, so the time starts
//! over when the first is back: that one is not necessarily the one being captured. [`Reopen`] and
//! [`after_failed_rebuild`] decide this. A resize in the meantime waits too ([`resize_can_wait`]).
//!
//! Until GOAL-50 a rebuild began by sleeping 250 ms, was tried once, and ended the pipeline if the
//! desktop could not be duplicated at that moment, which a lock screen is enough for; the host then
//! waited another second before it opened a new one. A lost duplication was asked for again only
//! every 100 ms. Now the first try comes at once and the ones after it wait 5, 10, 20, 40, 80 and
//! then 100 ms ([`retry_wait`]), so a short interruption costs little more than it lasts, and a
//! long one no more work than before. The waits start over only when an image arrives, not when
//! duplication opens, so a desktop that is granted and taken away again does not become a busy
//! loop. A rebuild is tried for [`REBUILD_FOR`] ([`rebuild_wait`]), and once the encoder is back
//! the desktop is waited for as if only it had been lost.
//!
//! **Measurement switch:** `WS_G50_RECOVER=old` (read once, see [`old`]) restores the previous
//! waits and order, and ends the pipeline when no display is listed.
//!
//! # Forcing one
//!
//! A real loss needs someone at the lock screen, so for measurements two variables cause them on a
//! timer. They only work while diagnostics are on (`WS_DIAG`), and are never set in normal use:
//!
//! - `WS_G50_FORCE_LOST_EVERY_MS=<n>`: every `n` ms (at least 100) duplication is treated as lost,
//!   exactly as when Windows says so. Windows grants it again at once, so this measures our share
//!   of the recovery, not how long Windows refuses.
//! - `WS_G50_FORCE_FAULT_EVERY_MS=<n>`: the same for a GPU or encoder error. The rule above
//!   applies, so anything under about 10 s ends the pipeline.
//!
//! Both arms log `capture_recovered` with the time from the loss to the first new image.

use std::sync::OnceLock;
use std::time::{Duration, Instant};

use ws_proto::DisplayId;

use crate::CaptureError;

/// The first wait between tries, doubled for each later one.
const FIRST_WAIT: Duration = Duration::from_millis(5);
/// The longest wait between tries: what a desktop that stays locked costs is one try this often.
const MAX_WAIT: Duration = Duration::from_millis(100);
/// How long a rebuild that fails is tried again before the pipeline gives up. A GPU that just reset
/// can take a moment to accept a new device. Twice the wait a rebuild used to start with, and short
/// enough that whoever waits for the capture thread (to close it, or to switch displays) is not
/// held up for long.
const REBUILD_FOR: Duration = Duration::from_millis(500);
/// How long to wait before the second try when the first found no encoder, and the wait a rebuild
/// always started with before GOAL-50.
pub(super) const SETTLE: Duration = Duration::from_millis(250);
/// How long the display has to be missing, while another is listed, before capture moves to the
/// primary one.
const MISSING_FOR: Duration = Duration::from_secs(3);
/// The wait between tries while no display is listed at all. That can last for hours, and each try
/// goes through every adapter twice.
pub(super) const NO_DISPLAY_WAIT: Duration = Duration::from_millis(500);
/// This many rebuilds in [`FAULT_WINDOW`], and the next fault ends the pipeline.
const MAX_FAULTS: usize = 3;
const FAULT_WINDOW: Duration = Duration::from_secs(30);
/// The most often a loss can be forced, so a typo is not a busy loop.
const MIN_FORCED: Duration = Duration::from_millis(100);

/// Whether `WS_G50_RECOVER=old` asked for the recovery from before GOAL-50 (see the module docs).
/// Read once per process.
pub(super) fn old() -> bool {
    static OLD: OnceLock<bool> = OnceLock::new();
    *OLD.get_or_init(|| {
        let old = crate::is_old(std::env::var("WS_G50_RECOVER").ok().as_deref());
        ws_diag::diag!("g50_switch", "name=WS_G50_RECOVER old={old}");
        old
    })
}

/// How long to wait before the next try after `failed` of them: nothing, then 5 ms doubling up to
/// [`MAX_WAIT`].
pub(super) fn retry_wait(failed: u32) -> Duration {
    match failed {
        0 => Duration::ZERO,
        // Past the doublings that reach the cap, more would only overflow.
        n => (FIRST_WAIT * (1u32 << (n - 1).min(8))).min(MAX_WAIT),
    }
}

/// How long to wait before the next try at a rebuild that failed `failed` times, `no_encoder` of
/// them because no encoder was found, and began `elapsed` ago. `None` gives up.
///
/// Finding no encoder normally ends the pipeline at once. During a rebuild it can also mean that
/// the driver is not back yet, so it gets one more try, [`SETTLE`] after the fault. No more than
/// one, and not sooner: the encoder probe is only repeated a few times over the host's life for a
/// GPU where it failed (`crate::encoders_on`), and quick retries would use those up.
fn rebuild_wait(failed: u32, no_encoder: u32, elapsed: Duration) -> Option<Duration> {
    if elapsed >= REBUILD_FOR || no_encoder > 1 {
        return None;
    }
    let wait = retry_wait(failed);
    Some(if no_encoder == 1 {
        wait.max(SETTLE.saturating_sub(elapsed))
    } else {
        wait
    })
}

/// What to do after a rebuild failed.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Rebuild {
    /// Try again after this long.
    Again(Duration),
    /// The display is not listed: treat the desktop as lost, and rebuild once it is back.
    AwaitDisplay,
    /// End the pipeline.
    GiveUp,
}

/// What to do after a rebuild failed with `error`; the counts and time are [`rebuild_wait`]'s.
pub(super) fn after_failed_rebuild(
    error: &CaptureError,
    failed: u32,
    no_encoder: u32,
    elapsed: Duration,
) -> Rebuild {
    if matches!(error, CaptureError::DisplayNotFound(_)) {
        return Rebuild::AwaitDisplay;
    }
    rebuild_wait(failed, no_encoder, elapsed).map_or(Rebuild::GiveUp, Rebuild::Again)
}

/// Whether a resize that failed with `error` is done by the rebuild that brings capture back
/// anyway, instead of being reported: the host would answer that by opening a new pipeline, which
/// needs the display right now and is not tried again. `gpu_lost` tells whether the device is gone.
pub(super) fn resize_can_wait(error: &CaptureError, gpu_lost: bool) -> bool {
    gpu_lost || matches!(error, CaptureError::DisplayNotFound(_))
}

/// What to do after a try to reopen duplication failed.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Next {
    /// Try again, after at least this long.
    Retry(Duration),
    /// No display has been listed for a while: try again every [`NO_DISPLAY_WAIT`].
    AwaitDisplay,
    /// Capture this display from now on.
    Switch(DisplayId),
    /// Waiting doesn't help: return the error.
    Fail,
}

/// The failed tries since the desktop was lost.
#[derive(Debug, Default)]
pub(super) struct Reopen {
    /// Since when the display has not been listed while another was. Not since the desktop was
    /// lost: that can be hours ago on a locked PC, and then a single miss would move the stream.
    /// Nor since it went if they all did: the first one back would take the stream.
    missing_since: Option<Instant>,
    /// Since when no display has been listed at all.
    none_since: Option<Instant>,
    no_encoder: u32,
}

impl Reopen {
    /// What to do after a try failed with `error` at `now`. `broken` tells whether only a rebuild
    /// helps, and `primary` finds the primary display, if one is listed; each is only asked when
    /// it matters.
    ///
    /// Finding no encoder gets the one more try it gets in a rebuild (see [`rebuild_wait`]).
    pub(super) fn failed(
        &mut self,
        error: &CaptureError,
        now: Instant,
        broken: impl FnOnce() -> bool,
        primary: impl FnOnce() -> Option<DisplayId>,
    ) -> Next {
        if matches!(error, CaptureError::DisplayNotFound(_)) {
            let Some(primary) = primary() else {
                self.missing_since = None;
                let since = *self.none_since.get_or_insert(now);
                return if now.duration_since(since) < MISSING_FOR {
                    Next::Retry(Duration::ZERO)
                } else {
                    Next::AwaitDisplay
                };
            };
            self.none_since = None;
            let since = *self.missing_since.get_or_insert(now);
            if now.duration_since(since) < MISSING_FOR {
                return Next::Retry(Duration::ZERO);
            }
            // The new one may go missing too, and gets as long.
            self.missing_since = None;
            return Next::Switch(primary);
        }
        (self.missing_since, self.none_since) = (None, None);
        if matches!(error, CaptureError::NoEncoder(_)) {
            self.no_encoder += 1;
            return if self.no_encoder > 1 {
                Next::Fail
            } else {
                Next::Retry(SETTLE)
            };
        }
        if broken() {
            Next::Fail
        } else {
            Next::Retry(Duration::ZERO)
        }
    }
}

/// The recent faults, to give up on a persistently broken device instead of looping.
#[derive(Debug, Default)]
pub(super) struct Faults(Vec<Instant>);

impl Faults {
    /// Whether the fault at `now` may be answered with another rebuild.
    pub(super) fn allow(&mut self, now: Instant) -> bool {
        self.0.retain(|t| now.duration_since(*t) < FAULT_WINDOW);
        if self.0.len() >= MAX_FAULTS {
            return false;
        }
        self.0.push(now);
        true
    }
}

/// Losses caused on a timer, for measurements (see the module docs).
#[derive(Debug)]
pub(super) struct Forced {
    every: Option<Duration>,
    next: Instant,
}

impl Forced {
    /// The timer the variable `name` asks for: none unless diagnostics are on.
    pub(super) fn from_env(name: &str, now: Instant) -> Self {
        let value = std::env::var(name).ok().filter(|_| ws_diag::enabled());
        let forced = Self::new(value.as_deref(), now);
        if let Some(every) = forced.every {
            tracing::warn!("{name} is set: capture is interrupted on purpose every {every:?}");
        }
        forced
    }

    fn new(value: Option<&str>, now: Instant) -> Self {
        let every = value
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|ms| *ms > 0)
            .map(|ms| Duration::from_millis(ms).max(MIN_FORCED));
        Self {
            every,
            next: now + every.unwrap_or_default(),
        }
    }

    /// Whether one is due at `now`; the next is a whole period later.
    pub(super) fn due(&mut self, now: Instant) -> bool {
        let Some(every) = self.every.filter(|_| now >= self.next) else {
            return false;
        };
        self.next = now + every;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn the_first_try_is_at_once_and_the_waits_grow_to_a_cap() {
        let waits: Vec<_> = (0..9).map(retry_wait).collect();
        assert_eq!(waits, [0, 5, 10, 20, 40, 80, 100, 100, 100].map(ms));
        assert_eq!(retry_wait(u32::MAX), ms(100));
    }

    #[test]
    fn a_failing_rebuild_is_tried_past_the_old_wait_and_then_given_up() {
        let (mut elapsed, mut failed) = (Duration::ZERO, 0);
        loop {
            failed += 1;
            let Some(wait) = rebuild_wait(failed, 0, elapsed) else {
                break;
            };
            elapsed += wait;
        }
        assert!(elapsed >= SETTLE, "gave up after {elapsed:?}");
        assert!(elapsed <= REBUILD_FOR + MAX_WAIT, "went on for {elapsed:?}");
        assert!(failed <= 12, "{failed} tries");
    }

    #[test]
    fn a_missing_encoder_gets_one_more_try_once_the_driver_settled() {
        assert_eq!(rebuild_wait(1, 1, ms(30)), Some(ms(220)));
        // Already past it, the usual wait applies.
        assert_eq!(rebuild_wait(1, 1, ms(300)), Some(ms(5)));
        assert_eq!(rebuild_wait(2, 2, ms(260)), None);
    }

    #[test]
    fn a_rebuild_waits_for_a_display_that_is_not_listed() {
        let missing = CaptureError::DisplayNotFound(DisplayId(1));
        for elapsed in [Duration::ZERO, REBUILD_FOR, ms(2000)] {
            assert_eq!(
                after_failed_rebuild(&missing, 1, 0, elapsed),
                Rebuild::AwaitDisplay
            );
        }
        let other = CaptureError::Platform("no device".into());
        assert_eq!(
            after_failed_rebuild(&other, 1, 0, Duration::ZERO),
            Rebuild::Again(ms(5))
        );
        assert_eq!(
            after_failed_rebuild(&other, 9, 0, REBUILD_FOR),
            Rebuild::GiveUp
        );
    }

    #[test]
    fn a_resize_waits_only_for_a_missing_display_or_gpu() {
        let missing = CaptureError::DisplayNotFound(DisplayId(1));
        assert!(resize_can_wait(&missing, false));
        let refused = CaptureError::Platform("CreateTexture2D".into());
        assert!(resize_can_wait(&refused, true));
        assert!(!resize_can_wait(&refused, false));
    }

    /// Fails a try because the display is not listed, while `primary` is.
    fn miss(reopen: &mut Reopen, now: Instant, primary: Option<u32>) -> Next {
        let error = CaptureError::DisplayNotFound(DisplayId(2));
        reopen.failed(&error, now, || false, || primary.map(DisplayId))
    }

    /// Fails a try because the desktop is locked.
    fn denied(reopen: &mut Reopen, now: Instant) -> Next {
        let error = CaptureError::Platform("access denied".into());
        reopen.failed(&error, now, || false, || Some(DisplayId(1)))
    }

    const AGAIN: Next = Next::Retry(Duration::ZERO);

    #[test]
    fn a_missing_display_is_replaced_three_seconds_after_it_went() {
        let start = Instant::now();
        let mut reopen = Reopen::default();
        assert_eq!(denied(&mut reopen, start), AGAIN);
        // Ten minutes at the lock screen don't count.
        let gone = start + Duration::from_secs(600);
        assert_eq!(miss(&mut reopen, gone, Some(1)), AGAIN);
        assert_eq!(miss(&mut reopen, gone + ms(2999), Some(1)), AGAIN);
        let switch = Next::Switch(DisplayId(1));
        assert_eq!(miss(&mut reopen, gone + ms(3000), Some(1)), switch);
        // The one it moved to gets as long.
        assert_eq!(miss(&mut reopen, gone + ms(3100), Some(1)), AGAIN);
    }

    #[test]
    fn a_display_that_was_back_in_between_is_not_replaced() {
        let start = Instant::now();
        let mut reopen = Reopen::default();
        assert_eq!(miss(&mut reopen, start, Some(1)), AGAIN);
        assert_eq!(denied(&mut reopen, start + ms(2000)), AGAIN);
        assert_eq!(miss(&mut reopen, start + ms(4000), Some(1)), AGAIN);
    }

    #[test]
    fn with_no_display_listed_it_waits_until_one_is() {
        let start = Instant::now();
        let mut reopen = Reopen::default();
        assert_eq!(miss(&mut reopen, start, None), AGAIN);
        for s in [3, 60, 36_000] {
            let now = start + Duration::from_secs(s);
            assert_eq!(miss(&mut reopen, now, None), Next::AwaitDisplay);
        }
        // The first one back is another: the display gets its time to follow.
        let back = start + Duration::from_secs(36_001);
        assert_eq!(miss(&mut reopen, back, Some(1)), AGAIN);
        assert_eq!(miss(&mut reopen, back + ms(2999), Some(1)), AGAIN);
        let switch = Next::Switch(DisplayId(1));
        assert_eq!(miss(&mut reopen, back + ms(3000), Some(1)), switch);
    }

    #[test]
    fn a_display_that_follows_the_first_one_back_is_kept() {
        let start = Instant::now();
        let mut reopen = Reopen::default();
        assert_eq!(miss(&mut reopen, start, None), AGAIN);
        let gone = miss(&mut reopen, start + ms(3000), None);
        assert_eq!(gone, Next::AwaitDisplay);
        assert_eq!(miss(&mut reopen, start + ms(9000), Some(1)), AGAIN);
        // Listed again, if not ready yet, so a later miss is a new one.
        assert_eq!(denied(&mut reopen, start + ms(9500)), AGAIN);
        assert_eq!(miss(&mut reopen, start + ms(12_500), Some(1)), AGAIN);
    }

    #[test]
    fn a_short_time_without_any_display_does_not_count_either() {
        // A driver reset hides them all for a moment, and one is back before the other.
        let start = Instant::now();
        let mut reopen = Reopen::default();
        assert_eq!(miss(&mut reopen, start, None), AGAIN);
        assert_eq!(miss(&mut reopen, start + ms(2900), None), AGAIN);
        assert_eq!(miss(&mut reopen, start + ms(3000), Some(1)), AGAIN);
        let switch = Next::Switch(DisplayId(1));
        assert_eq!(miss(&mut reopen, start + ms(6000), Some(1)), switch);
    }

    #[test]
    fn reopening_without_an_encoder_gets_one_more_try() {
        let now = Instant::now();
        let mut reopen = Reopen::default();
        let error = CaptureError::NoEncoder("refused".into());
        // Even when a rebuild is due: that is what just failed.
        let mut fail = || reopen.failed(&error, now, || true, || None);
        assert_eq!(fail(), Next::Retry(SETTLE));
        assert_eq!(fail(), Next::Fail);
    }

    #[test]
    fn a_broken_device_is_not_waited_for() {
        let error = CaptureError::Platform("device removed".into());
        let next = Reopen::default().failed(&error, Instant::now(), || true, || None);
        assert_eq!(next, Next::Fail);
    }

    #[test]
    fn the_fourth_fault_in_half_a_minute_gives_up() {
        let start = Instant::now();
        let mut faults = Faults::default();
        for s in [0, 5, 10] {
            assert!(faults.allow(start + Duration::from_secs(s)));
        }
        assert!(!faults.allow(start + Duration::from_secs(29)));
        // The first one is old enough to forget.
        assert!(faults.allow(start + Duration::from_secs(30)));
        assert!(!faults.allow(start + Duration::from_secs(31)));
    }

    #[test]
    fn forced_losses_come_once_a_period() {
        let start = Instant::now();
        let mut forced = Forced::new(Some(" 2000 "), start);
        assert!(!forced.due(start));
        assert!(!forced.due(start + ms(1999)));
        assert!(forced.due(start + ms(2500)));
        assert!(!forced.due(start + ms(4000)));
        assert!(forced.due(start + ms(4500)));
    }

    #[test]
    fn nothing_is_forced_without_a_period() {
        let start = Instant::now();
        for value in [None, Some(""), Some("0"), Some("-5"), Some("often")] {
            let mut forced = Forced::new(value, start);
            assert!(!forced.due(start + Duration::from_secs(3600)), "{value:?}");
        }
        // A period of nearly nothing is stretched, not a busy loop.
        assert_eq!(Forced::new(Some("1"), start).every, Some(MIN_FORCED));
    }
}
