//! Decides when a captured desktop image gets encoded.
//!
//! # Holding a frame for the pacer
//!
//! A source faster than the target rate (a 144 Hz display streamed at 60 fps) delivers images the
//! pacer can't take yet. The newest one is held, and a newer image replaces it while it waits. An
//! image may go once it is [`Pacer::ready`], up to `slack` before it is due, so the encode
//! instants can track the display's refresh without drifting off the schedule.
//!
//! Until GOAL-50 the capture thread's wait for a held image ran to the *due* time, and the Windows
//! caller rounded it up to whole milliseconds for `AcquireNextFrame`. A held image that no newer
//! one replaced therefore sat through the whole slack plus the rounding: the 4–7 ms mode of
//! `held_ms` at a 144–155 Hz source (and its 16 ms tail under GPU load). Simply ending the wait
//! at the ready time instead is not enough: at the ready time the held image is on average half a
//! source interval old, so `held_ms` would go from bimodal (mostly ~0) to spread evenly over a
//! whole source interval, and its median up. The pacer releases a held image at the ready time
//! unless the source's next image is expected before the due time, in which case it waits for
//! that one as before (it is encoded as it arrives, held ~0). Either way the image that goes is
//! held under about one source interval less the slack. Encodes still happen only inside
//! `[due - slack, due]` plus the platform's wake error, as before, so the rate the pacer intends is
//! unchanged. In the tests' model of the Windows loop at 144 Hz and 60 fps, the hold goes from
//! mean 1.9 / p95 6.7 / max 7.1 ms (old) to 0.5 / 1.7 / 1.8 ms; releasing at the ready time alone
//! gives 3.0 / 5.9 / 6.0 ms.
//!
//! The wait for a fresher image is capped (GOAL-50, G-D17). Under GPU load the source's images
//! come late (3–8 ms is common) or not at all, and a wait that ran to the due time then held the
//! old image through most of the slack again, plus the rounding: the very tail the change is
//! meant to cut. The wait now ends [`FRESH_GRACE`] after the next image was expected, if that is
//! before the due time, and the held image goes then. So a held image goes at its ready time or
//! at most one source interval plus [`FRESH_GRACE`] after it was captured, whichever is later,
//! however late the source runs; [`Pacer::ready`] keeps to the same window. In the tests' load
//! model (a third of the images 3–8 ms late, one in ten missing) the longest hold goes from
//! 17.7–21 ms to under one target interval. It costs ~1.2 ms of mean hold there: a late image
//! that would have replaced the held one now comes just after it went, and waits for the next
//! slot. With the source on time nothing changes.
//!
//! On Windows a wait that ends when a held image goes (at its ready time, or when the wait for a
//! fresher one gives up) is spent mostly in `AcquireNextFrame` (whole milliseconds, ending
//! [`WAKE_MARGIN`] early so its timer tick can't make it late; it returns at once if an image
//! comes) and the rest in a sub-ms sleep ([`Wake::Sleep`]), after which the caller looks once
//! more for an image without waiting. The Linux loop takes [`Scheduler::wait`] as it is: its
//! frame wait already polls through the sub-ms remainder.
//!
//! # Idle repeats
//!
//! With nothing changing on the desktop the last image is encoded again after
//! [`IDLE_REPEAT`]: that repeat is what recovers a lost tail frame on a still screen. Until
//! GOAL-50 it repeated at that rate forever (10 encodes a second on a static desktop). The
//! interval now doubles with each repeat in a row, up to [`IDLE_REPEAT_MAX`], and any new image,
//! keyframe or repair request, or loss report starts it over at [`IDLE_REPEAT`], so recovery after
//! a loss is as quick as before.
//!
//! Doubling straight after motion would count as a freeze in the browser (G-D16). Chrome's
//! `freezeCount` comes from libwebrtc's `VideoQualityObserver`: a frame is a freeze when its
//! inter-frame delay is at least `max(3 x mean, mean + 150 ms)`, the mean taken over the recent
//! delays. libwebrtc's mean includes the current delay; the cap and its test use the stricter
//! form, the mean of the 30 delays before it (G-D20): a long current delay only raises
//! libwebrtc's mean and so its threshold, so a gap under the stricter threshold is under Chrome's
//! too. After 60 fps motion that mean is ~17 ms, so a 200 ms gap is a freeze, and so is
//! every doubling until the mean catches up. Each idle gap after the first is therefore also
//! capped at [`FREEZE_MARGIN`] of that threshold, computed over the pacer's own last
//! [`FREEZE_WINDOW`] encode gaps (what the browser sees, less network jitter): the gaps grow by
//! a few percent a repeat until they reach [`IDLE_REPEAT_MAX`] after ~14 s. That is ~3.4
//! encodes a second over the first 10 s of stillness after 60 fps motion, and one a second
//! after. The 20% margin leaves at least 30 ms (33 ms after 60 fps motion) for the network to
//! stretch a single delay.
//!
//! A bitrate change that the encoder can wait for ([`BitrateGate`]) goes in with the next encode,
//! which on a still desktop is the next idle repeat, up to [`IDLE_REPEAT_MAX`] away. A cut deep
//! enough to go through at once ([`BITRATE_URGENT_CUT`]) instead starts the backoff over
//! ([`Scheduler::bitrate_cut`]), so it reaches the encoder within [`IDLE_REPEAT`] of the last
//! encode, as before GOAL-50.
//!
//! # Pausing (GOAL-50 lever E11)
//!
//! A pipeline kept open for a browser that may come back has nobody to encode for: its frames
//! were encoded and then thrown away. [`Scheduler::set_paused`] makes nothing due while capture
//! goes on, so the converter always holds the newest image, and the first encode after the pause
//! is an IDR of that image, at once. The pause is not motion or stillness the browser saw, so the
//! encode history starts over with it: 15 s in the freeze cap's mean would let the first idle
//! repeats of the new connection back off past the browser's freeze threshold.
//!
//! # Holding (GOAL-50 lever L1, G-D27)
//!
//! A new connection's first picture goes out before anything is known about the link. More frames
//! right behind it would share a slow link with the transport's start-up probes and fill its
//! queue, and many pictures don't compress far enough at full size to let that queue drain again.
//! [`Scheduler::set_held`] lets keyframes through and nothing else, so that picture stands alone
//! until the host knows more. The host says how long at most, so a hold ends even if the host is
//! busy when it should let go. Unlike after a pause, the browser has the keyframe the next frame
//! refers to, so letting go does not cost another one.
//!
//! # Measurement switches (GOAL-50, G-D14)
//!
//! Both changes can be turned back, so one binary runs both arms of a paired comparison. The
//! variables are read once per process:
//! - `WS_G50_PACER=old`: wait for a held image until it is due, in whole milliseconds rounded up
//!   (the behaviour before GOAL-50). `WS_G50_PACER=ready` always releases a held image at the
//!   ready time, without waiting for a fresher one: the plain form of the change, for comparison.
//! - `WS_G50_IDLE=old`: repeat an unchanged image every [`IDLE_REPEAT`] forever.
//!
//! Each pipeline logs the modes in effect as a `pacer_modes` diagnostic line.

use std::collections::VecDeque;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use ws_diag::diag;

/// A source whose frames come at least this fraction of the target interval apart is not capped:
/// each of its frames is encoded as it arrives.
const NEAR_TARGET: f64 = 0.95;
/// Weight of the newest interval in the source interval estimate.
const SOURCE_SMOOTHING: f64 = 1.0 / 8.0;
/// The first re-encode of an unchanged image comes this long after the last encode (or one target
/// interval, if that is longer). It is the tail-loss recovery frame on a still desktop, so it is
/// not backed off.
pub(crate) const IDLE_REPEAT: Duration = Duration::from_millis(100);
/// Longest gap between idle repeats once they have backed off: a lost tail frame is still repaired
/// within a second even if no loss report arrives.
pub(crate) const IDLE_REPEAT_MAX: Duration = Duration::from_millis(1000);
/// How early a whole-millisecond frame wait ends before a held image becomes ready. The wait's
/// timeout fires on a timer tick (1 ms while the transport holds `timeBeginPeriod(1)`), so it can
/// land up to a tick late; ending it a millisecond early and sleeping the rest on a
/// high-resolution timer releases the image on time instead of up to a millisecond after.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const WAKE_MARGIN: Duration = Duration::from_millis(1);
/// How late the source's next image may come and still be waited for by a held one
/// ([`HoldMode::Fresh`]): past that the source is running late, and the held image goes.
pub(crate) const FRESH_GRACE: Duration = Duration::from_millis(1);

/// Encode gaps the idle-repeat cap averages over: the window of libwebrtc's freeze rule
/// (`VideoQualityObserver`, 30 inter-frame delays).
const FREEZE_WINDOW: usize = 30;
/// libwebrtc counts a freeze from this multiple of the mean inter-frame delay...
const FREEZE_RATIO: u32 = 3;
/// ...or this far over it, whichever is more.
const FREEZE_MIN_INCREASE: Duration = Duration::from_millis(150);
/// Fraction of the freeze threshold an idle gap may reach, leaving the rest for network jitter.
const FREEZE_MARGIN: f64 = 0.8;

/// How a frame held for the pacer is released (see the module docs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HoldMode {
    /// Before GOAL-50: wait until the frame is due, in whole milliseconds rounded up.
    Old,
    /// Release the held frame as soon as it is ready (`due - slack`).
    Ready,
    /// As [`HoldMode::Ready`], unless the source's next frame is expected by the due time: then
    /// wait for that fresher frame, as [`HoldMode::Old`] did, but no longer than [`FRESH_GRACE`]
    /// after it was expected.
    Fresh,
}

impl HoldMode {
    fn name(self) -> &'static str {
        match self {
            Self::Old => "old",
            Self::Ready => "ready",
            Self::Fresh => "fresh",
        }
    }
}

/// The pacing behaviours the measurement switches choose between.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Modes {
    pub hold: HoldMode,
    /// Back off idle repeats while nothing changes.
    pub idle_backoff: bool,
}

impl Modes {
    /// What runs without the switches.
    pub(crate) const DEFAULT: Self = Self {
        hold: HoldMode::Fresh,
        idle_backoff: true,
    };

    /// The modes `WS_G50_PACER` and `WS_G50_IDLE` ask for; anything unrecognised is the default.
    fn parse(pacer: Option<&str>, idle: Option<&str>) -> Self {
        let is =
            |v: Option<&str>, want: &str| v.is_some_and(|v| v.trim().eq_ignore_ascii_case(want));
        Self {
            hold: if is(pacer, "old") {
                HoldMode::Old
            } else if is(pacer, "ready") {
                HoldMode::Ready
            } else {
                HoldMode::Fresh
            },
            idle_backoff: !is(idle, "old"),
        }
    }

    /// The modes for this process, read from the environment once.
    pub(crate) fn from_env() -> Self {
        static MODES: OnceLock<Modes> = OnceLock::new();
        *MODES.get_or_init(|| {
            let var = |name| std::env::var(name).ok();
            let modes = Self::parse(
                var("WS_G50_PACER").as_deref(),
                var("WS_G50_IDLE").as_deref(),
            );
            if modes != Self::DEFAULT {
                tracing::info!(
                    hold = modes.hold.name(),
                    idle_backoff = modes.idle_backoff,
                    "pacing measurement switches set"
                );
            }
            modes
        })
    }
}

#[derive(Debug)]
pub(crate) struct Pacer {
    /// One frame at the target rate.
    interval: Duration,
    /// A new frame up to this early is encoded immediately instead of held, absorbing jitter
    /// between the display's refresh and our deadline.
    slack: Duration,
    /// The first idle repeat's delay; later ones back off from it.
    idle_repeat: Duration,
    /// Idle repeats in a row since the last new image or reset.
    idle_repeats: u32,
    hold: HoldMode,
    idle_backoff: bool,
    next_due: Option<Instant>,
    last_encode: Option<Instant>,
    /// The last [`FREEZE_WINDOW`] gaps between encodes, oldest first, and their sum: what the
    /// idle-repeat cap is computed over.
    gaps: VecDeque<Duration>,
    gaps_sum: Duration,
    /// The gap before an encode the browser never got, taken out of `gaps` to be added to the
    /// next one ([`Self::skip_last_gap`]).
    skipped_gap: Option<Duration>,
    /// When the source last delivered a frame, and the smoothed time between its frames.
    last_source: Option<Instant>,
    source_interval: Option<Duration>,
}

impl Pacer {
    pub(crate) fn new(fps: u32, modes: Modes) -> Self {
        let interval = Duration::from_secs(1) / fps.max(1);
        Self {
            interval,
            slack: interval / 4,
            idle_repeat: IDLE_REPEAT.max(interval),
            idle_repeats: 0,
            hold: modes.hold,
            idle_backoff: modes.idle_backoff,
            next_due: None,
            last_encode: None,
            gaps: VecDeque::with_capacity(FREEZE_WINDOW),
            gaps_sum: Duration::ZERO,
            skipped_gap: None,
            last_source: None,
            source_interval: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn interval(&self) -> Duration {
        self.interval
    }

    /// The source delivered a frame at `at`.
    pub(crate) fn source_frame(&mut self, at: Instant) {
        if let Some(last) = self.last_source.replace(at) {
            let gap = at.saturating_duration_since(last);
            if gap <= self.interval * 2 {
                self.source_interval = Some(match self.source_interval {
                    Some(avg) => {
                        avg.mul_f64(1.0 - SOURCE_SMOOTHING) + gap.mul_f64(SOURCE_SMOOTHING)
                    }
                    None => gap,
                });
            }
        }
    }

    pub(crate) fn forget_source(&mut self) {
        self.last_source = None;
        self.source_interval = None;
    }

    /// Encoding stopped for a while and starts again now, for a browser that saw nothing of what
    /// came before: the schedule and the freeze cap's history start over, as in a new pipeline.
    /// The source went on delivering, so what is known of its rate stays.
    pub(crate) fn forget_encodes(&mut self) {
        self.next_due = None;
        self.last_encode = None;
        self.idle_repeats = 0;
        self.gaps.clear();
        self.gaps_sum = Duration::ZERO;
        self.skipped_gap = None;
    }

    /// How far apart encodes are kept: the target interval, or just under the source's own when
    /// that is close to it.
    fn pace(&self) -> Duration {
        match self.source_interval {
            Some(src) if src >= self.interval.mul_f64(NEAR_TARGET) => {
                self.interval.min(src.mul_f64(0.99))
            }
            _ => self.interval,
        }
    }

    /// Until when, in [`HoldMode::Fresh`], a frame held for `due` waits for the source's next one:
    /// that frame is expected by `due`, and is waited for until it is [`FRESH_GRACE`] late (or
    /// until `due`, if that comes first). `None` when nothing fresher is expected by `due`.
    fn fresh_until(&self, due: Instant) -> Option<Instant> {
        if self.hold != HoldMode::Fresh {
            return None;
        }
        let next = self.last_source? + self.source_interval?;
        (next <= due).then(|| due.min(next + FRESH_GRACE))
    }

    /// Whether, in [`HoldMode::Fresh`], a frame held for `due` still waits at `now` for the
    /// source's next one ([`Self::fresh_until`]): waiting for it then encodes a newer image
    /// without moving the schedule. A source running late (its next frame more than
    /// [`FRESH_GRACE`] overdue) or gone quiet is not waited for.
    fn fresher_expected(&self, now: Instant, due: Instant) -> bool {
        self.fresh_until(due).is_some_and(|until| now < until)
    }

    /// Whether a freshly captured frame may be encoded now; if not it should be held and encoded
    /// once [`Self::wait`] elapses.
    pub(crate) fn ready(&self, now: Instant) -> bool {
        self.next_due
            .is_none_or(|due| now + self.slack >= due && !self.fresher_expected(now, due))
    }

    /// The mean of the last [`FREEZE_WINDOW`] encode gaps, if there was one.
    fn mean_gap(&self) -> Option<Duration> {
        (!self.gaps.is_empty()).then(|| self.gaps_sum / self.gaps.len() as u32)
    }

    /// The current gap between idle repeats.
    fn idle_interval(&self) -> Duration {
        if !self.idle_backoff || self.idle_repeats == 0 {
            return self.idle_repeat;
        }
        let max = IDLE_REPEAT_MAX.max(self.idle_repeat);
        let backed_off = self
            .idle_repeat
            .saturating_mul(1 << self.idle_repeats.min(16))
            .min(max);
        // Kept under the browser's freeze threshold for the gaps it has seen (see the module
        // docs). Never below the first repeat's gap: the threshold is at least 150 ms, so that
        // floor only matters at a target rate under 8 fps.
        match self.mean_gap() {
            Some(mean) => {
                let freeze = (mean * FREEZE_RATIO).max(mean + FREEZE_MIN_INCREASE);
                backed_off
                    .min(freeze.mul_f64(FREEZE_MARGIN))
                    .max(self.idle_repeat)
            }
            None => backed_off,
        }
    }

    /// Whether the last image should be re-encoded.
    pub(crate) fn idle_repeat_due(&self, now: Instant) -> bool {
        self.last_encode
            .is_some_and(|t| now.saturating_duration_since(t) >= self.idle_interval())
    }

    /// Starts idle repeats over at [`IDLE_REPEAT`].
    pub(crate) fn restart_idle_backoff(&mut self) {
        self.idle_repeats = 0;
    }

    /// How long to wait for the next desktop update.
    pub(crate) fn wait(&self, now: Instant, holding: bool) -> Duration {
        if holding {
            let Some(due) = self.next_due else {
                return Duration::ZERO;
            };
            if self.hold == HoldMode::Old {
                return due.saturating_duration_since(now);
            }
            let ready_at = due.checked_sub(self.slack).unwrap_or(due);
            let release = match self.fresh_until(due) {
                // Both: the frame may not go before it is ready, and the wait for a fresher one
                // ends with the frame wait anyway if that one comes.
                Some(until) if now < until => until.max(ready_at),
                _ => ready_at,
            };
            return release.saturating_duration_since(now);
        }
        match self.last_encode {
            Some(t) => (t + self.idle_interval())
                .saturating_duration_since(now)
                .min(self.interval),
            None => self.interval,
        }
    }

    /// Whether a wait for a held frame ([`Self::wait`] with `holding`) ends at a time when the
    /// frame goes if no newer one came, so the end may be slept to precisely: at its ready time,
    /// or when the wait for a fresher frame gives up (G-D17). Either way most of the wait is still
    /// spent in the frame wait, which returns as soon as a frame comes. Not with the switch set
    /// to `old`, which waits to the due time rounded up, as before.
    #[cfg_attr(not(windows), allow(dead_code))]
    fn exact_wake(&self) -> bool {
        self.hold != HoldMode::Old
    }

    /// The browser never got the last encode (it was not delivered, or a loss or drop was
    /// reported): there the gap before it and the gap after it are one inter-frame delay, so
    /// the freeze cap's history takes the last gap out and adds it to the next one. Which frame
    /// a late report is about is not known; merging the newest gap keeps the history's span and
    /// takes one delay out of it, which is what the browser saw. A second report before the next
    /// encode is taken as being about the same frame and merges nothing more.
    pub(crate) fn skip_last_gap(&mut self) {
        if self.skipped_gap.is_some() {
            return;
        }
        if let Some(gap) = self.gaps.pop_back() {
            self.gaps_sum = self.gaps_sum.saturating_sub(gap);
            self.skipped_gap = Some(gap);
        }
    }

    /// A frame went into the encoder at `now`; `idle` if it repeated an unchanged image.
    pub(crate) fn encoded(&mut self, now: Instant, idle: bool) {
        let base = match self.next_due {
            Some(due) => due.max(now.checked_sub(self.slack).unwrap_or(now)),
            None => now,
        };
        self.next_due = Some(base + self.pace());
        if let Some(last) = self.last_encode {
            if self.gaps.len() == FREEZE_WINDOW {
                let oldest = self.gaps.pop_front().unwrap_or_default();
                self.gaps_sum = self.gaps_sum.saturating_sub(oldest);
            }
            let gap =
                now.saturating_duration_since(last) + self.skipped_gap.take().unwrap_or_default();
            self.gaps.push_back(gap);
            self.gaps_sum += gap;
        }
        self.last_encode = Some(now);
        self.idle_repeats = if idle {
            self.idle_repeats.saturating_add(1)
        } else {
            0
        };
    }
}

/// Send queue age past which a due frame is held back instead of encoded: under half the
/// transport's late cutoff (50 ms).
pub(crate) const HOLD_BACKLOG: Duration = Duration::from_millis(20);
/// Longest a frame is held back while the send queue stays behind.
pub(crate) const MAX_HOLD: Duration = Duration::from_millis(100);

/// Holds frames back while the transport's send queue is behind.
#[derive(Debug, Default)]
pub(crate) struct Backpressure {
    /// When the current hold began.
    since: Option<Instant>,
}

impl Backpressure {
    /// Whether a frame due now should wait, given the send queue's age.
    pub(crate) fn hold(&mut self, now: Instant, backlog: Duration) -> bool {
        if backlog <= HOLD_BACKLOG {
            self.since = None;
            return false;
        }
        let since = *self.since.get_or_insert(now);
        if now.saturating_duration_since(since) < MAX_HOLD {
            return true;
        }
        // Let one through and start a new hold.
        self.since = Some(now);
        false
    }

    /// When the current hold began, if one is on.
    pub(crate) fn holding_since(&self) -> Option<Instant> {
        self.since
    }
}

/// Least time between two bitrate changes to the encoder.
pub(crate) const BITRATE_MIN_GAP: Duration = Duration::from_millis(250);
/// A cut at least this deep goes through at once.
pub(crate) const BITRATE_URGENT_CUT: f64 = 0.85;
/// How long until a bitrate change the encoder refused is tried again.
const REFUSED_RETRY: Duration = Duration::from_secs(1);
/// A refused change is worth trying again if it is at least this share of the asked rate.
const REFUSED_FAR: f64 = 0.1;
/// At most one line in the log about refused bitrates in this time.
const REFUSED_WARN_GAP: Duration = Duration::from_secs(60);

/// Coalesces bitrate changes.
#[derive(Debug)]
pub(crate) struct BitrateGate {
    current: u32,
    pending: Option<u32>,
    last_change: Option<Instant>,
    /// Set while the pending change is one the encoder refused: it is not tried again sooner.
    retry_at: Option<Instant>,
    /// The last rate the encoder took only part of the way to.
    partly: Option<u32>,
    /// When a refusal was last worth a line in the log.
    warned: Option<Instant>,
}

impl BitrateGate {
    pub(crate) fn new(kbps: u32) -> Self {
        Self {
            current: kbps,
            pending: None,
            last_change: None,
            retry_at: None,
            partly: None,
            warned: None,
        }
    }

    pub(crate) fn request(&mut self, kbps: u32) {
        let pending = (kbps != self.current).then_some(kbps);
        if pending != self.pending {
            self.retry_at = None;
        }
        self.pending = pending;
    }

    /// Whether the waiting change is a cut deep enough to go through at once
    /// ([`BITRATE_URGENT_CUT`]): the transport's congestion response.
    pub(crate) fn urgent_cut_pending(&self) -> bool {
        self.pending
            .is_some_and(|kbps| f64::from(kbps) <= f64::from(self.current) * BITRATE_URGENT_CUT)
    }

    /// The bitrate to change to with the next frame, if one is due.
    pub(crate) fn take_due(&mut self, now: Instant) -> Option<u32> {
        self.pending?;
        if self.retry_at.is_some_and(|t| now < t) {
            return None;
        }
        let urgent = self.urgent_cut_pending();
        let rested = self
            .last_change
            .is_none_or(|t| now.saturating_duration_since(t) >= BITRATE_MIN_GAP);
        (urgent || rested).then(|| self.pending.take()).flatten()
    }

    /// Any waiting change, due or not.
    pub(crate) fn take_now(&mut self) -> Option<u32> {
        self.pending.take()
    }

    /// The encoder now runs at `kbps`.
    pub(crate) fn applied(&mut self, now: Instant, kbps: u32) {
        self.current = kbps;
        self.last_change = Some(now);
        self.retry_at = None;
    }

    /// The encoder was asked for `asked` and runs at `actual` now. If that is well off the rate
    /// asked for, the change is tried again [`REFUSED_RETRY`] later: the target may not move again
    /// for a long time. A rate the encoder went part of the way to gets one more try, which is
    /// enough if the refusal was a passing one, and asks no more of an encoder at its limit. Returns
    /// whether to say in the log that the two differ, at most once per [`REFUSED_WARN_GAP`], as the
    /// target can move several times a second.
    pub(crate) fn settled(&mut self, now: Instant, asked: u32, actual: u32) -> bool {
        let far = f64::from(asked.abs_diff(actual)) >= f64::from(asked) * REFUSED_FAR;
        let again = far && self.partly != Some(asked);
        if !far {
            self.partly = None;
        } else if actual != self.current {
            self.partly = Some(asked);
        }
        self.applied(now, actual);
        if again {
            self.pending = Some(asked);
            self.retry_at = Some(now + REFUSED_RETRY);
        }
        let warn = asked != actual
            && self
                .warned
                .is_none_or(|t| now.saturating_duration_since(t) >= REFUSED_WARN_GAP);
        if warn {
            self.warned = Some(now);
        }
        warn
    }
}

/// Most that may be owed, in time at the target bitrate, when the next frame starts: one frame's
/// burst, as the other qualities' VBV allows.
const BUDGET_SLACK: Duration = Duration::from_millis(20);

/// Spends the bitrate by delaying frames, for the Source quality, where every frame costs what the
/// picture needs and the frame rate gives.
#[derive(Debug)]
pub(crate) struct RateBudget {
    bits_per_sec: f64,
    /// Bits owed as of `at`.
    owed: f64,
    at: Option<Instant>,
    in_flight: u32,
    /// When the newest frame in the encoder went in.
    submitted_at: Option<Instant>,
}

/// A frame still in the encoder after this long is taken as lost.
const IN_FLIGHT_MAX: Duration = Duration::from_millis(250);

impl RateBudget {
    pub(crate) fn new(kbps: u32) -> Self {
        Self {
            bits_per_sec: f64::from(kbps.max(1)) * 1000.0,
            owed: 0.0,
            at: None,
            in_flight: 0,
            submitted_at: None,
        }
    }

    pub(crate) fn set_rate(&mut self, kbps: u32) {
        self.bits_per_sec = f64::from(kbps.max(1)) * 1000.0;
    }

    /// Takes a new rate from `now` on: what is owed drains at the old one up to now.
    fn change_rate(&mut self, now: Instant, kbps: u32) {
        self.owed = self.owed_at(now);
        self.at = Some(now);
        self.set_rate(kbps);
    }

    fn owed_at(&self, now: Instant) -> f64 {
        let drained = self
            .at
            .map_or(0.0, |at| now.saturating_duration_since(at).as_secs_f64())
            * self.bits_per_sec;
        (self.owed - drained).max(0.0)
    }

    /// Time until the next frame may start; zero if it may now.
    pub(crate) fn wait(&self, now: Instant) -> Duration {
        let waiting = self.in_flight > 0
            && self
                .submitted_at
                .is_some_and(|t| now.saturating_duration_since(t) < IN_FLIGHT_MAX);
        if waiting {
            return Duration::from_millis(1);
        }
        let over = self.owed_at(now) - BUDGET_SLACK.as_secs_f64() * self.bits_per_sec;
        if over <= 0.0 {
            Duration::ZERO
        } else {
            Duration::from_secs_f64(over / self.bits_per_sec)
        }
    }

    pub(crate) fn ready(&self, now: Instant) -> bool {
        self.wait(now).is_zero()
    }

    /// A frame went into the encoder.
    pub(crate) fn submitted(&mut self, now: Instant) {
        self.in_flight += 1;
        self.submitted_at = Some(now);
    }

    /// A frame came out of the encoder at `now` and is `bytes` long.
    pub(crate) fn completed(&mut self, now: Instant, bytes: usize) {
        self.in_flight = self.in_flight.saturating_sub(1);
        self.owed = self.owed_at(now) + bytes as f64 * 8.0;
        self.at = Some(now);
    }

    /// The encoder was rebuilt: nothing is in it any more.
    pub(crate) fn reset(&mut self) {
        self.in_flight = 0;
    }
}

/// What the capture thread should encode next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct EncodeJob {
    /// When the image being encoded was captured.
    pub captured: Instant,
    pub idr: bool,
    /// Re-encodes an unchanged image because nothing new came, not because anyone asked: these
    /// back off.
    idle: bool,
}

/// How the capture thread should spend its wait for the next desktop update.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Wake {
    /// Wait up to this many whole milliseconds for a new image.
    Frame(u32),
    /// Sleep this long (under [`WAKE_MARGIN`] plus a millisecond) without looking for an image,
    /// then look for one without waiting: the held frame becomes ready at the end, and a frame
    /// wait counted in whole milliseconds could end up to a timer tick after that.
    Sleep(Duration),
}

/// The capture thread's encode decisions, kept free of GPU calls.
#[derive(Debug)]
pub(crate) struct Scheduler {
    pacer: Pacer,
    /// Set for the Source quality.
    budget: Option<RateBudget>,
    has_image: bool,
    pending: Option<Instant>,
    keyframe_requested: bool,
    /// Frames were invalidated: encode the frame that skips them now.
    repair_requested: bool,
    idr_next: bool,
    /// Since when nothing is encoded, whatever is asked for ([`Self::set_paused`]).
    paused: Option<Instant>,
    /// Until when only keyframes are encoded ([`Self::set_held`]).
    held: Option<Instant>,
}

impl Scheduler {
    /// A scheduler with the modes the measurement switches choose (see the module docs).
    pub(crate) fn new(fps: u32) -> Self {
        let modes = Modes::from_env();
        diag!(
            "pacer_modes",
            "hold={} idle_backoff={} fps={fps}",
            modes.hold.name(),
            modes.idle_backoff
        );
        Self::with_modes(fps, modes)
    }

    pub(crate) fn with_modes(fps: u32, modes: Modes) -> Self {
        Self {
            pacer: Pacer::new(fps, modes),
            budget: None,
            has_image: false,
            pending: None,
            keyframe_requested: false,
            repair_requested: false,
            idr_next: true,
            paused: None,
            held: None,
        }
    }

    /// Holds everything but keyframes back for at most `held`, or lets it go again (see the module
    /// docs).
    pub(crate) fn set_held(&mut self, now: Instant, held: Option<Duration>) {
        self.held = held.map(|d| now + d);
    }

    /// Stops encoding, or starts it again with a keyframe of the newest image, at once (see the
    /// module docs). A keyframe requested during the pause is that same one. Does nothing if
    /// already so.
    pub(crate) fn set_paused(&mut self, now: Instant, paused: bool) {
        match (self.paused, paused) {
            (None, true) => {
                self.paused = Some(now);
                diag!("encode_pause", "state=paused");
            }
            (Some(since), false) => {
                self.paused = None;
                self.pacer.forget_encodes();
                self.request_keyframe();
                diag!(
                    "encode_pause",
                    "state=resumed after_ms={:.2} image={}",
                    now.saturating_duration_since(since).as_secs_f64() * 1000.0,
                    self.has_image
                );
            }
            _ => {}
        }
    }

    /// Spends `kbps` by delaying frames instead of leaving it to the encoder (see [`RateBudget`]).
    pub(crate) fn pace_by_bitrate(mut self, kbps: u32) -> Self {
        self.budget = Some(RateBudget::new(kbps));
        self
    }

    /// A new bitrate was asked for. The encoder gets it with the next encode, but what is owed at
    /// the old one may be what that encode waits for, so the budget takes it now. Lower ones too:
    /// a raise taken back before an encode never reaches the encoder, and so not `set_bitrate`.
    pub(crate) fn bitrate_asked(&mut self, now: Instant, kbps: u32) {
        if let Some(b) = &mut self.budget {
            b.change_rate(now, kbps);
        }
    }

    /// The bitrate to spend changed.
    pub(crate) fn set_bitrate(&mut self, kbps: u32) {
        if let Some(b) = &mut self.budget {
            b.set_rate(kbps);
        }
    }

    /// A frame left the encoder at `now`, `bytes` long (zero if lost).
    pub(crate) fn frame_done(&mut self, now: Instant, bytes: usize) {
        if let Some(b) = &mut self.budget {
            b.completed(now, bytes);
        }
    }

    /// The client asked for a keyframe: encode one as soon as there is an image, ignoring the
    /// frame-rate cap.
    pub(crate) fn request_keyframe(&mut self) {
        self.keyframe_requested = true;
        self.pacer.restart_idle_backoff();
    }

    /// Frames the browser never got were invalidated: encode the next frame (not a keyframe) as
    /// soon as there is an image, ignoring the frame-rate cap.
    pub(crate) fn request_repair(&mut self) {
        self.repair_requested = true;
        self.pacer.restart_idle_backoff();
    }

    /// A frame was lost on the way out and the encoder already skips it: the next encode repairs
    /// the loss, so on a still desktop the idle repeat must not be backed off.
    pub(crate) fn loss_reported(&mut self) {
        self.pacer.restart_idle_backoff();
        self.pacer.skip_last_gap();
    }

    /// A bitrate cut is waiting that should reach the encoder at once
    /// ([`BitrateGate::urgent_cut_pending`]). It goes in with the next encode, which on a still
    /// desktop is the idle repeat: start the backoff over, so that comes within [`IDLE_REPEAT`]
    /// of the last encode instead of up to [`IDLE_REPEAT_MAX`].
    pub(crate) fn bitrate_cut(&mut self) {
        self.pacer.restart_idle_backoff();
    }

    /// Why the next encode will be an IDR, if it will (diagnostics).
    pub(crate) fn idr_cause(&self) -> Option<&'static str> {
        if self.keyframe_requested {
            Some("requested")
        } else if self.idr_next {
            Some("start_or_handoff_drop")
        } else {
            None
        }
    }

    /// Whether the next encode is a repair after invalidated frames (diagnostics).
    pub(crate) fn repair_requested(&self) -> bool {
        self.repair_requested
    }

    /// A new desktop image was converted and is waiting to be encoded.
    pub(crate) fn new_image(&mut self, captured: Instant) {
        self.pacer.source_frame(captured);
        self.pacer.restart_idle_backoff();
        self.has_image = true;
        self.pending = Some(captured);
    }

    /// The image source changed: wait for a fresh image and start it with an IDR.
    pub(crate) fn reset(&mut self) {
        self.has_image = false;
        self.pending = None;
        self.idr_next = true;
        self.pacer.forget_source();
        if let Some(b) = &mut self.budget {
            b.reset();
        }
    }

    /// Whether a hold keeps back what would be encoded next.
    fn holds(&self, now: Instant) -> bool {
        self.held.is_some_and(|until| now < until) && !self.keyframe_requested && !self.idr_next
    }

    /// Whether [`Self::poll`] would return a job now.
    pub(crate) fn due(&self, now: Instant) -> bool {
        if !self.has_image || self.paused.is_some() || self.holds(now) {
            return false;
        }
        let paced = match self.pending {
            Some(_) => self.pacer.ready(now),
            None => self.pacer.idle_repeat_due(now),
        } && self.budget.as_ref().is_none_or(|b| b.ready(now));
        paced || self.keyframe_requested || self.repair_requested
    }

    pub(crate) fn poll(&mut self, now: Instant) -> Option<EncodeJob> {
        if !self.due(now) {
            return None;
        }
        let idle = self.pending.is_none() && !self.keyframe_requested && !self.repair_requested;
        Some(EncodeJob {
            captured: self.pending.take().unwrap_or(now),
            idr: self.keyframe_requested || self.idr_next,
            idle,
        })
    }

    /// A frame already encoded was dropped and can't be skipped: the next paced encode is an IDR.
    /// On a still desktop that is the idle repeat, so its backoff starts over.
    pub(crate) fn dropped(&mut self) {
        self.idr_next = true;
        self.pacer.restart_idle_backoff();
        self.pacer.skip_last_gap();
    }

    /// Records the outcome of `job`.
    pub(crate) fn encoded(&mut self, now: Instant, job: EncodeJob, delivered: bool) {
        if job.idle && ws_diag::enabled() {
            // Measures the backoff on real runs (GOAL-50 E3): the gap this repeat waited for, how
            // far it actually came after the last encode, and the mean of the encode gaps the
            // freeze cap was computed over (G-D16).
            let ms = |d: Duration| d.as_secs_f64() * 1000.0;
            diag!(
                "idle_repeat",
                "n={} interval_ms={} gap_ms={:.2} avg_ms={:.2}",
                self.pacer.idle_repeats + 1,
                self.pacer.idle_interval().as_millis(),
                self.pacer
                    .last_encode
                    .map_or(-1.0, |t| ms(now.saturating_duration_since(t))),
                self.pacer.mean_gap().map_or(-1.0, ms)
            );
        }
        self.pacer.encoded(now, job.idle);
        if let Some(b) = &mut self.budget {
            b.submitted(now);
        }
        self.repair_requested = false;
        if job.idr {
            self.keyframe_requested = false;
            self.idr_next = false;
        }
        if !delivered {
            self.idr_next = true;
            self.pacer.restart_idle_backoff();
            self.pacer.skip_last_gap();
        }
    }

    /// How long to wait for the next desktop update.
    pub(crate) fn wait(&self, now: Instant) -> Duration {
        if self.paused.is_some() || self.holds(now) {
            // Never zero, however overdue the held image is: the capture thread would spin. Short
            // enough that the resume, which the thread sees only between waits, is not held up.
            return self.pacer.interval.min(IDLE_REPEAT);
        }
        if self.has_image && (self.keyframe_requested || self.repair_requested) {
            return Duration::ZERO;
        }
        let wait = self.pacer.wait(now, self.pending.is_some());
        match &self.budget {
            // Not all of a long wait at once: commands are only seen between waits.
            Some(b) if !b.ready(now) => wait
                .max(b.wait(now))
                .clamp(Duration::from_millis(1), IDLE_REPEAT),
            _ => wait,
        }
    }

    /// [`Self::wait`] for a platform whose frame wait counts whole milliseconds.
    ///
    /// A wait that ends when a held frame goes (at its ready time, or when the wait for a fresher
    /// frame gives up) is cut [`WAKE_MARGIN`] short and its last part slept, so the frame goes on
    /// time rather than up to a timer tick late. Any other wait (for the next image, for an idle
    /// repeat, while paused or held, or with the switch set to `old`) is rounded up to whole milliseconds
    /// as before.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn wake(&self, now: Instant) -> Wake {
        let wait = self.wait(now);
        if self.pending.is_none()
            || self.paused.is_some()
            || self.holds(now)
            || wait.is_zero()
            || !self.pacer.exact_wake()
        {
            return Wake::Frame(wait.as_micros().div_ceil(1000) as u32);
        }
        match wait.saturating_sub(WAKE_MARGIN).as_millis() as u32 {
            0 => Wake::Sleep(wait),
            whole => Wake::Frame(whole),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MODES: [HoldMode; 3] = [HoldMode::Old, HoldMode::Ready, HoldMode::Fresh];

    fn modes(hold: HoldMode) -> Modes {
        Modes {
            hold,
            ..Modes::DEFAULT
        }
    }

    #[derive(Debug)]
    struct Run {
        encodes: u32,
        mean_hold: Duration,
        p95_hold: Duration,
        max_hold: Duration,
        /// The furthest any held frame went past the later of its ready time and one source
        /// interval plus [`FRESH_GRACE`] after it was captured: G-D17's bound (platform model).
        past_bound: Duration,
    }

    impl Run {
        fn new(encodes: u32, mut holds: Vec<Duration>, past_bound: Duration) -> Self {
            holds.sort();
            let total: Duration = holds.iter().sum();
            Self {
                encodes,
                mean_hold: total / (holds.len().max(1) as u32),
                p95_hold: holds
                    .get(holds.len() * 95 / 100)
                    .copied()
                    .unwrap_or_default(),
                max_hold: holds.last().copied().unwrap_or_default(),
                past_bound,
            }
        }
    }

    fn ms(d: Duration) -> f64 {
        d.as_secs_f64() * 1000.0
    }

    /// Feeds frames at `source_hz` for `secs`, encoding when the pacer allows, and reports how
    /// often it encoded and how long encoded frames were held. The pacer is polled every 50 µs,
    /// as if waits ended exactly when asked: this checks [`Pacer::ready`] alone.
    fn simulate(source_hz: f64, target_fps: u32, secs: u64, modes: Modes) -> Run {
        let start = Instant::now();
        let mut pacer = Pacer::new(target_fps, modes);
        let step = Duration::from_micros(50);
        let source_interval = Duration::from_secs_f64(1.0 / source_hz);
        let mut next_source = start;
        let mut held: Option<Instant> = None;
        let (mut encodes, mut holds) = (0, Vec::new());
        let mut now = start;
        while now < start + Duration::from_secs(secs) {
            if now >= next_source {
                next_source += source_interval;
                pacer.source_frame(now);
                held = Some(now);
            }
            if let Some(arrived) = held {
                if pacer.ready(now) {
                    pacer.encoded(now, false);
                    encodes += 1;
                    holds.push(now - arrived);
                    held = None;
                }
            }
            now += step;
        }
        Run::new(encodes, holds, Duration::ZERO)
    }

    /// A tiny deterministic generator for the platform model's jitter.
    struct Jitter(u64);

    impl Jitter {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        /// Uniform in `[0, max)`.
        fn below(&mut self, max: Duration) -> Duration {
            Duration::from_nanos(self.next() % max.as_nanos().max(1) as u64)
        }

        /// True `percent` times in a hundred.
        fn chance(&mut self, percent: u64) -> bool {
            self.next() % 100 < percent
        }
    }

    /// How the platform model's source delivers its images.
    #[derive(Debug, Clone, Copy)]
    struct Source {
        hz: f64,
        /// Share of images (in percent) that come late, by `late.0..late.1`.
        late_percent: u64,
        late: (Duration, Duration),
        /// Share of images (in percent) that never come.
        skip_percent: u64,
    }

    impl Source {
        /// On time but for up to 0.3 ms of jitter.
        fn steady(hz: f64) -> Self {
            Self {
                hz,
                late_percent: 0,
                late: (Duration::ZERO, Duration::ZERO),
                skip_percent: 0,
            }
        }

        /// Under GPU load (GOAL-50 A1.held: `inenc` 3.5x idle with videos playing) the
        /// compositor presents late or drops a refresh: a third of the images come 3–8 ms late
        /// and one in ten never comes.
        fn gpu_load(hz: f64) -> Self {
            Self {
                hz,
                late_percent: 30,
                late: (Duration::from_millis(3), Duration::from_millis(8)),
                skip_percent: 10,
            }
        }

        fn interval(&self) -> Duration {
            Duration::from_secs_f64(1.0 / self.hz)
        }

        /// When the image due at `nominal` (or, if it is skipped, the next one not skipped)
        /// comes in; `nominal` moves past any skipped. The steady source draws only its jitter,
        /// so its runs are what they were before the load model existed.
        fn arrival(&self, jitter: &mut Jitter, nominal: &mut Instant) -> Instant {
            const SOURCE_JITTER: Duration = Duration::from_micros(300);
            while self.skip_percent > 0 && jitter.chance(self.skip_percent) {
                *nominal += self.interval();
            }
            let late = if self.late_percent > 0 && jitter.chance(self.late_percent) {
                self.late.0 + jitter.below(self.late.1 - self.late.0)
            } else {
                Duration::ZERO
            };
            *nominal + jitter.below(SOURCE_JITTER) + late
        }
    }

    /// Runs the capture thread's loop as `win/pipeline.rs` does: [`Scheduler::due`] then
    /// [`Scheduler::wake`], with a frame wait that counts whole milliseconds, returns when an
    /// image comes in, and otherwise times out up to a 1 ms timer tick late; a sub-ms sleep is
    /// followed by a look for an image without waiting. Images arrive as `source` has them and
    /// are stamped when the wait hands them over, as the pipeline stamps `captured`; convert and
    /// submit take time. Reports holds as the `held_ms` diagnostic measures them.
    fn simulate_platform(source: Source, target_fps: u32, secs: u64, modes: Modes) -> Run {
        const ACQUIRE: Duration = Duration::from_micros(20);
        const CONVERT: Duration = Duration::from_micros(150);
        const SUBMIT: Duration = Duration::from_micros(300);
        const SLEEP_LATE: Duration = Duration::from_micros(50);
        const TICK: Duration = Duration::from_millis(1);
        let start = Instant::now();
        let end = start + Duration::from_secs(secs);
        let mut s = Scheduler::with_modes(target_fps, modes);
        let source_interval = source.interval();
        let mut jitter = Jitter(0x2545_f491_4f6c_dd1d);
        let mut nominal = start + source_interval;
        let mut arrival = source.arrival(&mut jitter, &mut nominal);
        let (mut encodes, mut holds, mut past_bound) = (0, Vec::new(), Duration::ZERO);
        let mut now = start;
        while now < end {
            if s.due(now) {
                let due = s.pacer.next_due;
                let job = s.poll(now).expect("due");
                if !job.idle {
                    holds.push(now - job.captured);
                    if let Some(due) = due {
                        let ready_at = due - s.pacer.slack;
                        let src = s.pacer.source_interval.unwrap_or_default();
                        let bound = ready_at.max(job.captured + src + FRESH_GRACE);
                        past_bound = past_bound.max(now.saturating_duration_since(bound));
                    }
                }
                encodes += 1;
                s.encoded(now, job, true);
                now += SUBMIT;
                continue;
            }
            let wait_ms = match s.wake(now) {
                Wake::Frame(ms) => ms,
                Wake::Sleep(rest) => {
                    now += rest + SLEEP_LATE;
                    0
                }
            };
            now += ACQUIRE;
            let timeout = if wait_ms == 0 {
                now
            } else {
                now + Duration::from_millis(u64::from(wait_ms)) + jitter.below(TICK)
            };
            if arrival <= timeout {
                now = now.max(arrival);
                // Images that came in while nobody looked fold into one.
                while arrival <= now {
                    nominal += source_interval;
                    arrival = source.arrival(&mut jitter, &mut nominal);
                }
                let captured = now;
                now += CONVERT;
                s.new_image(captured);
            } else {
                now = timeout;
            }
        }
        Run::new(encodes, holds, past_bound)
    }

    fn run(source_hz: u32, target_fps: u32) -> u32 {
        simulate(f64::from(source_hz), target_fps, 1, Modes::DEFAULT).encodes
    }

    #[test]
    fn a_display_a_hair_faster_than_the_target_is_not_held() {
        for hold in MODES {
            for (hz, fps) in [
                (60.0, 60),
                (60.05, 60),
                (60.5, 60),
                (62.0, 60),
                (144.2, 144),
            ] {
                let r = simulate(hz, fps, 30, modes(hold));
                assert!(
                    r.max_hold < Duration::from_millis(1),
                    "{hold:?}: {hz} Hz at {fps} fps: held {:?}",
                    r.max_hold
                );
            }
        }
    }

    #[test]
    fn a_much_faster_display_keeps_the_target_rate() {
        for hold in MODES {
            for (hz, mean_ms, max_ms) in [(120.0, 4.2, 4.25), (144.0, 2.8, 5.6), (240.0, 1.4, 4.2)]
            {
                let r = simulate(hz, 60, 30, modes(hold));
                let fps = f64::from(r.encodes) / 30.0;
                assert!((59.5..=60.5).contains(&fps), "{hold:?}: {hz} Hz: {fps} fps");
                assert!(
                    ms(r.mean_hold) <= mean_ms && ms(r.max_hold) <= max_ms,
                    "{hold:?}: {hz} Hz: mean hold {:?}, max {:?}",
                    r.mean_hold,
                    r.max_hold
                );
            }
        }
    }

    /// GOAL-50 A1.held. With whole-millisecond waits the old pacer held a frame that no newer one
    /// replaced through the whole slack plus the rounding; the default releases it at the ready
    /// time unless a fresher frame is due first, so the frame that goes is held under about one
    /// source interval less the slack (plus the wake, convert and timer error), at the same rate.
    #[test]
    fn held_frames_go_when_ready_on_a_millisecond_wait() {
        let slack_ms = ms(Duration::from_secs(1) / 60 / 4);
        for hz in [120.0, 144.0, 155.0, 165.0, 240.0] {
            let runs = MODES.map(|hold| {
                (
                    hold,
                    simulate_platform(Source::steady(hz), 60, 30, modes(hold)),
                )
            });
            for (hold, r) in &runs {
                let fps = f64::from(r.encodes) / 30.0;
                assert!((59.5..=60.5).contains(&fps), "{hold:?}: {hz} Hz: {fps} fps");
            }
            let [(_, old), (_, ready), (_, fresh)] = &runs;
            // The stated bound: the source interval less the slack, plus 1 ms for convert, the
            // sleep's error and the source's jitter. At 144 Hz that is 3.8 ms; the old pacer's
            // max here is 7.1 ms (p95 6.7), as on real runs.
            let bound = (1000.0 / hz - slack_ms).max(0.0) + 1.0;
            assert!(
                ms(fresh.max_hold) <= bound,
                "{hz} Hz: max hold {:?} over {bound:.2} ms (old {:?})",
                fresh.max_hold,
                old.max_hold
            );
            // GOAL-50's target for A1.held is half the old p95, wherever the old one held at all.
            assert!(
                old.p95_hold < Duration::from_millis(1) || fresh.p95_hold <= old.p95_hold / 2,
                "{hz} Hz: p95 hold fresh {:?}, old {:?}",
                fresh.p95_hold,
                old.p95_hold
            );
            assert!(
                fresh.mean_hold <= old.mean_hold && fresh.mean_hold <= ready.mean_hold,
                "{hz} Hz: mean hold fresh {:?}, old {:?}, ready {:?}",
                fresh.mean_hold,
                old.mean_hold,
                ready.mean_hold
            );
            // The plain release at the ready time spreads holds over a whole source interval:
            // shorter worst cases than the old pacer's, but a longer mean.
            assert!(
                ms(ready.max_hold) <= 1000.0 / hz + 1.0,
                "{hz} Hz: ready max hold {:?}",
                ready.max_hold
            );
        }
    }

    /// GOAL-50 A1.held under GPU load (G-D17): with the source's images 3–8 ms late or missing,
    /// a held frame still goes by the later of its ready time and one source interval plus
    /// [`FRESH_GRACE`] after it was captured, give or take the sleep's own error, and so is never
    /// held longer than one target interval.
    ///
    /// Without the cap (waiting for a late fresher frame until the due time, rounded up) the
    /// same model goes 5.6–6.0 ms past that bound and holds frames up to 17.7–21.0 ms (the old
    /// pacer: 15.3–18.5 ms). The cap costs the mean: a late image that would have replaced the
    /// held one now comes just after it went, and waits for the next slot (mean 3.6–4.1 ms
    /// against 2.5–2.9 uncapped; p95 about the same, 11.3–11.6 against 11.1–13.6 ms).
    #[test]
    fn a_late_source_does_not_stretch_the_hold() {
        // The model's wake error: a sleep 50 µs late plus the look for an image after it.
        let wake_error = Duration::from_micros(200);
        let interval = Duration::from_secs(1) / 60;
        for hz in [120.0, 144.0, 155.0, 165.0, 240.0] {
            let fresh = simulate_platform(Source::gpu_load(hz), 60, 30, Modes::DEFAULT);
            let fps = f64::from(fresh.encodes) / 30.0;
            assert!((59.0..=61.0).contains(&fps), "{hz} Hz: {fps} fps");
            assert!(
                fresh.past_bound <= wake_error,
                "{hz} Hz: a held frame went {:?} past its bound ({fresh:?})",
                fresh.past_bound
            );
            assert!(
                fresh.max_hold <= interval + wake_error,
                "{hz} Hz: held {:?} ({fresh:?})",
                fresh.max_hold
            );
        }
    }

    #[test]
    fn caps_fast_source_to_target_rate() {
        let n = run(144, 60);
        assert!((59..=61).contains(&n), "{n} encodes");
    }

    #[test]
    fn passes_slow_source_through() {
        assert_eq!(run(30, 60), 30);
    }

    #[test]
    fn matching_rates_encode_every_frame() {
        let n = run(60, 60);
        assert!((59..=61).contains(&n), "{n} encodes");
    }

    #[test]
    fn idle_repeat_after_quiet_period() {
        let t0 = Instant::now();
        let mut pacer = Pacer::new(60, Modes::DEFAULT);
        assert!(!pacer.idle_repeat_due(t0));
        pacer.encoded(t0, false);
        assert!(!pacer.idle_repeat_due(t0 + Duration::from_millis(50)));
        assert!(pacer.idle_repeat_due(t0 + Duration::from_millis(100)));
        assert!(pacer.wait(t0, false) <= pacer.interval());
    }

    #[test]
    fn no_burst_after_idle() {
        let t0 = Instant::now();
        let mut pacer = Pacer::new(60, Modes::DEFAULT);
        pacer.encoded(t0, false);
        let later = t0 + Duration::from_secs(5);
        assert!(pacer.ready(later));
        pacer.encoded(later, false);
        assert!(!pacer.ready(later + Duration::from_millis(5)));
    }

    /// A 60 fps scheduler fed a 144 Hz source whose frames come at `t0 + last_ms - k * 6.94 ms`:
    /// it encoded the newest frame before `t0` at `t0` (so the next is due at `t0 + 16.67 ms`,
    /// ready from `t0 + 12.5 ms`) and holds the one at `t0 + last_ms`.
    fn holding(hold: HoldMode, last_ms: f64) -> (Scheduler, Instant) {
        let t0 = Instant::now() + Duration::from_secs(1);
        let at = |ms: f64| {
            let d = Duration::from_secs_f64(ms.abs() / 1000.0);
            if ms < 0.0 { t0 - d } else { t0 + d }
        };
        let src = 1000.0 / 144.0;
        let mut s = Scheduler::with_modes(60, modes(hold));
        let frames: Vec<f64> = (0..4).rev().map(|k| last_ms - f64::from(k) * src).collect();
        let mut encoded = false;
        for ms in frames {
            if ms > 0.0 && !encoded {
                let job = s.poll(t0).expect("first frame");
                s.encoded(t0, job, true);
                encoded = true;
            }
            s.new_image(at(ms));
        }
        assert!(encoded, "a frame before t0 and one after");
        (s, t0)
    }

    #[test]
    fn the_old_switch_waits_until_due_rounded_up() {
        let (s, t0) = holding(HoldMode::Old, 10.0);
        let now = t0 + Duration::from_micros(10_300);
        let due = s.pacer.next_due.expect("encoded");
        assert_eq!(due, t0 + s.pacer.interval());
        assert!(!s.due(now));
        let to_due = due - now;
        assert_eq!(s.wait(now), to_due);
        assert_eq!(
            s.wake(now),
            Wake::Frame(to_due.as_micros().div_ceil(1000) as u32)
        );
        // Ready from due - slack, as before.
        assert!(s.due(due - s.pacer.slack));
    }

    #[test]
    fn a_held_frame_wakes_at_its_ready_time() {
        // The source's next frame (16.9 ms) comes after the held one is due (16.67 ms): nothing
        // fresher is worth waiting for, so the held frame goes at the ready time (12.5 ms).
        for hold in [HoldMode::Ready, HoldMode::Fresh] {
            let (s, t0) = holding(hold, 10.0);
            let due = s.pacer.next_due.expect("encoded");
            let ready_at = due - s.pacer.slack;
            let now = t0 + Duration::from_micros(10_300);
            assert_eq!(s.wait(now), ready_at - now, "{hold:?}");
            let whole = (ready_at - now - WAKE_MARGIN).as_millis() as u32;
            assert_eq!(whole, 1);
            assert_eq!(s.wake(now), Wake::Frame(whole), "{hold:?}");
            // The last stretch, which a whole-ms wait would overshoot, is slept.
            let close = ready_at - Duration::from_micros(1500);
            assert_eq!(
                s.wake(close),
                Wake::Sleep(Duration::from_micros(1500)),
                "{hold:?}"
            );
            assert!(!s.due(close), "{hold:?}");
            assert!(s.due(ready_at), "{hold:?}");
        }
    }

    #[test]
    fn a_fresher_frame_due_first_is_waited_for() {
        // Holding the frame from 8 ms, the next is expected at 14.9 ms, before the held one is
        // due (16.67 ms): wait for it in the frame wait, which returns when it comes, but only
        // until it is FRESH_GRACE late (15.9 ms), not to the due time (G-D17).
        let (s, _) = holding(HoldMode::Fresh, 8.0);
        let due = s.pacer.next_due.expect("encoded");
        let ready_at = due - s.pacer.slack;
        let next = s.pacer.last_source.expect("held") + s.pacer.source_interval.expect("source");
        let until = next + FRESH_GRACE;
        assert!(until < due);
        let now = ready_at + Duration::from_micros(100);
        assert!(!s.due(now));
        assert_eq!(s.wait(now), until - now);
        // The give-up is woken to precisely, as the ready time is: 3.3 ms is a 2 ms frame wait
        // (ending a WAKE_MARGIN early), then the rest slept.
        let whole = (until - now - WAKE_MARGIN).as_millis() as u32;
        assert_eq!(whole, 2);
        assert_eq!(s.wake(now), Wake::Frame(whole));
        let close = until - Duration::from_micros(700);
        assert_eq!(s.wake(close), Wake::Sleep(Duration::from_micros(700)));
        // Still waiting for the fresher frame when it is late by less than the grace...
        assert!(!s.due(next + FRESH_GRACE / 2));
        // ...and the held frame goes once it is later than that, before the due time.
        assert!(s.due(until));
        // The plain release at the ready time does not wait for it.
        let (s, t0) = holding(HoldMode::Ready, 8.0);
        assert!(s.due(t0 + (now - (due - s.pacer.interval()))));
        // Nor does the old pacer give up early: it waits to the due time, rounded up.
        let (s, _) = holding(HoldMode::Old, 8.0);
        let to_due = due - until;
        let old_until = s.pacer.next_due.expect("encoded") - to_due;
        assert_eq!(s.wait(old_until), to_due);
        assert_eq!(
            s.wake(old_until),
            Wake::Frame(to_due.as_micros().div_ceil(1000) as u32)
        );
    }

    #[test]
    fn switches_parse() {
        assert_eq!(Modes::parse(None, None), Modes::DEFAULT);
        assert_eq!(Modes::parse(Some("new"), Some("")), Modes::DEFAULT);
        assert_eq!(
            Modes::parse(Some("old"), Some(" OLD ")),
            Modes {
                hold: HoldMode::Old,
                idle_backoff: false
            }
        );
        assert_eq!(Modes::parse(Some("Ready"), None).hold, HoldMode::Ready);
        assert!(Modes::parse(Some("old"), None).idle_backoff);
    }

    /// Polls `s` every millisecond from `from` for `span`, encoding whatever it asks for: returns
    /// when each encode came (since `from`) and whether it was an idle repeat.
    fn encodes(s: &mut Scheduler, from: Instant, span: Duration) -> Vec<(Duration, bool)> {
        let mut at = Vec::new();
        let mut now = from;
        while now < from + span {
            if let Some(job) = s.poll(now) {
                at.push((now - from, job.idle));
                s.encoded(now, job, true);
            }
            now += Duration::from_millis(1);
        }
        at
    }

    /// The idle repeats over `secs` on a desktop that doesn't change.
    fn idle_repeats(s: &mut Scheduler, t0: Instant, secs: u64) -> Vec<Duration> {
        encodes(s, t0, Duration::from_secs(secs))
            .into_iter()
            .map(|(at, idle)| {
                assert!(idle, "only repeats");
                at
            })
            .collect()
    }

    /// One image encoded at the returned instant, then nothing changes.
    fn still_desktop(idle_backoff: bool) -> (Scheduler, Instant) {
        let t0 = Instant::now();
        let mut s = Scheduler::with_modes(
            60,
            Modes {
                idle_backoff,
                ..Modes::DEFAULT
            },
        );
        s.new_image(t0);
        let job = s.poll(t0).expect("first frame");
        s.encoded(t0, job, true);
        (s, t0)
    }

    /// GOAL-50 E3: at most 5 encodes a second averaged over 10 s of a still desktop, with the
    /// first repeat still at 100 ms.
    #[test]
    fn idle_repeats_back_off_to_a_second() {
        let (mut s, t0) = still_desktop(true);
        let at = idle_repeats(&mut s, t0, 10);
        let ms: Vec<u128> = at.iter().map(Duration::as_millis).collect();
        // Doubling (200, 400, 800 ms), each gap capped at 0.8 of the freeze threshold for the
        // gaps before it (G-D16): after 100 and 200 ms the mean is 150, the threshold 450 and
        // the cap 360 ms; then 528, 713 (on the 1 ms poll), 913 ms.
        assert_eq!(ms[..6], [100, 300, 660, 1188, 1901, 2814]);
        assert!(
            ms.windows(2).all(|w| w[1] - w[0] <= 1000),
            "gaps over a second: {ms:?}"
        );
        assert!(ms.ends_with(&[8814, 9814]), "{ms:?}");
        // The image itself plus its repeats.
        let per_sec = (at.len() + 1) as f64 / 10.0;
        assert!(per_sec <= 5.0, "{per_sec} encodes/s");
    }

    /// When each encode came, in ms since the start, for a 60 Hz source feeding a 60 fps
    /// scheduler for `motion`, after which the desktop stays still for `still`; and when the
    /// stillness began. Polled every 100 µs.
    fn motion_then_still(motion: Duration, still: Duration, modes: Modes) -> (Vec<f64>, f64) {
        let t0 = Instant::now();
        let mut s = Scheduler::with_modes(60, modes);
        let source = Duration::from_secs(1) / 60;
        let step = Duration::from_micros(100);
        let (mut next_image, mut now, mut at) = (t0, t0, Vec::new());
        while now < t0 + motion + still {
            if now < t0 + motion && now >= next_image {
                s.new_image(now);
                next_image += source;
            }
            if let Some(job) = s.poll(now) {
                at.push(ms(now - t0));
                s.encoded(now, job, true);
            }
            now += step;
        }
        (at, ms(motion))
    }

    /// libwebrtc's freeze rule (`VideoQualityObserver`, which Chrome's `freezeCount` reports),
    /// as G-D16 states it: a frame is a freeze when its inter-frame delay is at least
    /// `max(3 x mean, mean + 150 ms)`, the mean (rounded down to whole ms, as libwebrtc does)
    /// taken over the 30 delays before it, once there are 5. Returns when each freeze ended.
    ///
    /// This is the stricter form of the rule (G-D20). libwebrtc adds the current delay to its
    /// mean before testing it, so a long delay raises its own threshold there; leaving it out
    /// can only find more freezes, never fewer, so 0 freezes here means 0 in Chrome.
    fn chrome_freezes(rendered: &[f64]) -> Vec<f64> {
        let mut delays = VecDeque::new();
        let mut freezes = Vec::new();
        for w in rendered.windows(2) {
            let delay = w[1] - w[0];
            if delays.len() >= 5 {
                let mean = (delays.iter().sum::<f64>() / delays.len() as f64).floor();
                if delay >= (3.0 * mean).max(mean + 150.0) {
                    freezes.push(w[1]);
                }
            }
            if delays.len() == FREEZE_WINDOW {
                delays.pop_front();
            }
            delays.push_back(delay);
        }
        freezes
    }

    /// G-D16: the idle backoff after motion never counts as a freeze in the browser, also when
    /// the network moves each frame's render time by up to ±15 ms (so each inter-frame delay by
    /// up to ±30 ms). Doubling alone would freeze at the second repeat.
    #[test]
    fn the_idle_backoff_is_not_a_freeze_in_the_browser() {
        let (at, still) = motion_then_still(
            Duration::from_secs(2),
            Duration::from_secs(30),
            Modes::DEFAULT,
        );
        assert!(at.iter().filter(|t| **t >= still).count() > 30, "{at:?}");
        assert_eq!(chrome_freezes(&at), Vec::<f64>::new());
        for seed in 1..=50u64 {
            let mut jitter = Jitter(0x9e37_79b9_7f4a_7c15 ^ seed);
            let mut rendered: Vec<f64> = Vec::with_capacity(at.len());
            for t in &at {
                let off = ms(jitter.below(Duration::from_millis(30))) - 15.0;
                // Frames render in order.
                let r = (t + off).max(rendered.last().copied().unwrap_or(f64::MIN));
                rendered.push(r);
            }
            assert_eq!(chrome_freezes(&rendered), Vec::<f64>::new(), "seed {seed}");
        }
        // What the cap prevents: the uncapped doubling (100, 200, 400 ms...) after motion.
        let mut doubling = at
            .iter()
            .copied()
            .filter(|t| *t < still)
            .collect::<Vec<_>>();
        let mut t = *doubling.last().expect("motion");
        for gap in [100.0, 200.0, 400.0, 800.0, 1000.0] {
            t += gap;
            doubling.push(t);
        }
        assert!(!chrome_freezes(&doubling).is_empty());
    }

    /// GOAL-50 E3 after motion: at most 5 encodes a second over the first 10 s of stillness,
    /// then about one a second; the first repeat still comes 100 ms after the last new image.
    #[test]
    fn idle_repeats_after_motion_meet_e3() {
        let (at, still) = motion_then_still(
            Duration::from_secs(2),
            Duration::from_secs(30),
            Modes::DEFAULT,
        );
        let last_motion = at.iter().copied().rfind(|t| *t < still).expect("motion");
        let idle: Vec<f64> = at.iter().copied().filter(|t| *t >= still).collect();
        assert!((idle[0] - last_motion - 100.0).abs() < 0.2, "{idle:?}");
        let within = |from: f64, to: f64| {
            idle.iter()
                .filter(|t| (still + from * 1000.0..still + to * 1000.0).contains(*t))
                .count()
        };
        let first = within(0.0, 10.0) as f64 / 10.0;
        assert!(first <= 5.0, "{first} encodes/s over the first 10 s");
        let next = within(10.0, 20.0) as f64 / 10.0;
        assert!((0.9..=1.3).contains(&next), "{next} encodes/s over 10-20 s");
        // From then on, one a second.
        let late: Vec<f64> = idle
            .iter()
            .copied()
            .filter(|t| *t >= still + 20_000.0)
            .collect();
        assert!(late.len() >= 9, "{late:?}");
        assert!(
            late.windows(2).all(|w| (w[1] - w[0] - 1000.0).abs() < 0.2),
            "{late:?}"
        );
        // The gaps only grow while nothing changes.
        assert!(
            idle.windows(3).all(|w| w[2] - w[1] >= w[1] - w[0] - 0.2),
            "{idle:?}"
        );
    }

    #[test]
    fn the_old_idle_switch_after_motion_repeats_every_100_ms() {
        let (at, still) = motion_then_still(
            Duration::from_secs(1),
            Duration::from_secs(5),
            Modes {
                idle_backoff: false,
                ..Modes::DEFAULT
            },
        );
        let idle: Vec<f64> = at.iter().copied().filter(|t| *t >= still).collect();
        assert!(
            idle.windows(2).all(|w| (w[1] - w[0] - 100.0).abs() < 0.2),
            "{idle:?}"
        );
    }

    /// The reviewer's minor on G4: a congestion cut on a still desktop waits for the next
    /// encode. It starts the backoff over, so that comes within 100 ms of the last encode.
    #[test]
    fn a_congestion_cut_brings_the_idle_repeat_forward() {
        let mut gate = BitrateGate::new(10_000);
        gate.request(9_000);
        assert!(!gate.urgent_cut_pending(), "a mild cut waits its turn");
        gate.request(11_000);
        assert!(!gate.urgent_cut_pending());
        gate.request(8_500);
        assert!(gate.urgent_cut_pending());
        let (mut s, t0) = still_desktop(true);
        let before = encodes(&mut s, t0, Duration::from_millis(1200));
        let last = before.last().expect("repeats").0;
        let t1 = t0 + last + Duration::from_millis(150);
        assert!(!s.due(t1), "backed off");
        s.bitrate_cut();
        let job = s.poll(t1).expect("the repeat comes at once");
        assert!(job.idle);
        assert_eq!(gate.take_due(t1), Some(8_500));
    }

    #[test]
    fn the_old_idle_switch_repeats_every_100_ms() {
        let (mut s, t0) = still_desktop(false);
        let at = idle_repeats(&mut s, t0, 10);
        assert!(
            at.windows(2)
                .all(|w| w[1] - w[0] == Duration::from_millis(100)),
            "{at:?}"
        );
        assert_eq!(at.len(), 99);
    }

    #[test]
    fn news_and_losses_restart_the_idle_backoff() {
        type Restart = fn(&mut Scheduler, Instant);
        let restarts: [(&str, Restart); 5] = [
            ("new image", |s, t| s.new_image(t)),
            ("keyframe request", |s, _| s.request_keyframe()),
            ("repair request", |s, _| s.request_repair()),
            ("loss report", |s, _| s.loss_reported()),
            ("dropped frame", |s, _| s.dropped()),
        ];
        for (what, restart) in restarts {
            let (mut s, t0) = still_desktop(true);
            // Repeats at 100, 300, 660 and 1188 ms; the next would wait 713 ms.
            let before = encodes(&mut s, t0, Duration::from_millis(1200));
            assert_eq!(before.len(), 4, "{what}");
            assert!(s.pacer.idle_interval() > IDLE_REPEAT * 7, "{what}");
            let last = before.last().expect("repeats").0;
            let since = last + Duration::from_millis(10);
            let t1 = t0 + since;
            restart(&mut s, t1);
            let after = encodes(&mut s, t1, Duration::from_secs(1));
            // An image or request is encoded at once and repeated 100 ms later; after a loss the
            // repeat comes 100 ms after the last encode, not 713 ms.
            let mut times = vec![last];
            times.extend(after.iter().map(|(at, _)| since + *at));
            let first_idle = after
                .iter()
                .position(|(_, idle)| *idle)
                .unwrap_or_else(|| panic!("{what}: no repeat in {after:?}"));
            let gap = times[first_idle + 1] - times[first_idle];
            assert_eq!(gap, IDLE_REPEAT, "{what}: {after:?}");
        }
    }

    /// The reviewer's minor on G4: a frame the browser never got leaves one longer delay there,
    /// so the freeze cap's history merges the gaps on either side of it, once per lost frame.
    #[test]
    fn a_frame_the_browser_never_got_merges_its_gaps() {
        type Lose = fn(&mut Scheduler, Instant, EncodeJob);
        let losses: [(&str, Lose); 3] = [
            ("undelivered", |s, t, job| s.encoded(t, job, false)),
            ("loss report", |s, t, job| {
                s.encoded(t, job, true);
                s.loss_reported();
                s.loss_reported();
            }),
            ("dropped frame", |s, t, job| {
                s.encoded(t, job, true);
                s.dropped();
                s.dropped();
            }),
        ];
        let gaps =
            |s: &Scheduler| -> Vec<u128> { s.pacer.gaps.iter().map(Duration::as_millis).collect() };
        for (what, lose) in losses {
            let t0 = Instant::now();
            let mut s = Scheduler::with_modes(60, Modes::DEFAULT);
            let encode = |s: &mut Scheduler, at: u64, lost: bool| {
                let t = t0 + Duration::from_millis(at);
                s.new_image(t);
                let job = s
                    .poll(t)
                    .unwrap_or_else(|| panic!("{what}: frame at {at} ms"));
                if lost {
                    lose(s, t, job);
                } else {
                    s.encoded(t, job, true);
                }
            };
            encode(&mut s, 0, false);
            encode(&mut s, 20, false);
            encode(&mut s, 40, true);
            assert_eq!(gaps(&s), [20], "{what}: the lost frame's gap is held back");
            encode(&mut s, 60, false);
            assert_eq!(gaps(&s), [20, 40], "{what}: and added to the next one");
            assert_eq!(s.pacer.gaps_sum, Duration::from_millis(60), "{what}");
            assert_eq!(
                s.pacer.mean_gap(),
                Some(Duration::from_millis(30)),
                "{what}"
            );
            encode(&mut s, 80, false);
            assert_eq!(gaps(&s), [20, 40, 20], "{what}: one merge per lost frame");
        }
    }

    /// GOAL-50 E11: a pause encodes nothing, whatever the desktop does or anyone asks for, and
    /// never makes the capture thread spin on the image it holds.
    #[test]
    fn a_pause_encodes_nothing_and_does_not_spin() {
        let (mut s, t0) = still_desktop(true);
        s.set_paused(t0, true);
        let mut now = t0;
        let end = t0 + Duration::from_secs(15);
        let mut n = 0;
        while now < end {
            now += Duration::from_secs_f64(1.0 / 144.0);
            n += 1;
            s.new_image(now);
            match n % 500 {
                1 => s.request_keyframe(),
                2 => s.request_repair(),
                3 => s.loss_reported(),
                4 => s.dropped(),
                5 => s.bitrate_cut(),
                _ => {}
            }
            assert!(!s.due(now));
            assert_eq!(s.poll(now), None);
            assert_eq!(s.wait(now), s.pacer.interval());
            assert_eq!(s.wake(now), Wake::Frame(17));
        }
        // Nor on a still desktop, where an idle repeat would be long due.
        let later = end + Duration::from_secs(60);
        assert_eq!(s.poll(later), None);
        assert!(s.wait(later) > Duration::ZERO);
    }

    #[test]
    fn a_resume_encodes_the_newest_image_at_once_as_one_keyframe() {
        // Whether the keyframe a reconnecting browser needs was asked for before the resume.
        for asked in [false, true] {
            // Still since before the pause, or with an image that came during it.
            for moved in [false, true] {
                let (mut s, t0) = still_desktop(true);
                s.set_paused(t0, true);
                let captured = t0 + Duration::from_secs(3);
                if moved {
                    s.new_image(captured);
                }
                let t1 = t0 + Duration::from_secs(5);
                if asked {
                    s.request_keyframe();
                }
                assert_eq!(s.poll(t1), None);
                s.set_paused(t1, false);
                assert_eq!(s.wait(t1), Duration::ZERO);
                let job = s.poll(t1).expect("due at once");
                assert!(job.idr);
                assert_eq!(job.captured, if moved { captured } else { t1 });
                s.encoded(t1, job, true);
                assert_eq!(s.poll(t1), None, "one keyframe is enough");
                let t2 = t1 + Duration::from_millis(17);
                s.new_image(t2);
                assert!(!s.poll(t2).expect("paced as usual").idr);
            }
        }
    }

    /// The browser never saw the pause, so the idle repeats after it are those of a new pipeline:
    /// with the pause left in the freeze cap's mean they would back off faster than the browser's
    /// freeze rule allows.
    #[test]
    fn idle_repeats_after_a_pause_are_those_of_a_new_pipeline() {
        let (mut fresh, t0) = still_desktop(true);
        let expected = encodes(&mut fresh, t0, Duration::from_secs(10));
        let (mut s, t0) = still_desktop(true);
        encodes(&mut s, t0, Duration::from_secs(3));
        s.set_paused(t0 + Duration::from_secs(3), true);
        let t1 = t0 + Duration::from_secs(18);
        s.set_paused(t1, false);
        let job = s.poll(t1).expect("due at once");
        s.encoded(t1, job, true);
        assert_eq!(encodes(&mut s, t1, Duration::from_secs(10)), expected);
    }

    #[test]
    fn a_resume_without_an_image_waits_for_one() {
        let t0 = Instant::now();
        let mut s = Scheduler::with_modes(60, Modes::DEFAULT);
        s.set_paused(t0, true);
        // The duplication was lost and reopened meanwhile.
        s.reset();
        assert_eq!(s.poll(t0), None, "a reset does not end the pause");
        s.set_paused(t0, false);
        assert_eq!(s.poll(t0), None);
        assert!(s.wait(t0) > Duration::ZERO);
        s.new_image(t0);
        assert!(s.poll(t0).expect("the first image").idr);
    }

    #[test]
    fn a_hold_lets_only_keyframes_through_and_does_not_spin() {
        let (mut s, t0) = still_desktop(true);
        s.set_held(t0, Some(Duration::from_secs(5)));
        s.request_keyframe();
        let job = s.poll(t0).expect("the keyframe asked for");
        assert!(job.idr);
        s.encoded(t0, job, true);
        let mut now = t0;
        for i in 0..72 {
            now += Duration::from_secs_f64(1.0 / 144.0);
            s.new_image(now);
            assert_eq!(s.poll(now), None);
            assert_eq!(s.wait(now), s.pacer.interval());
            assert_eq!(s.wake(now), Wake::Frame(17));
            if i == 36 {
                // The browser lost the first one.
                s.request_keyframe();
                assert_eq!(s.wait(now), Duration::ZERO);
                let job = s.poll(now).expect("another keyframe");
                assert!(job.idr);
                s.encoded(now, job, true);
            }
        }
        // Released, the newest image goes at once and refers to the keyframe.
        s.set_held(now, None);
        let job = s.poll(now).expect("due at once");
        assert!(!job.idr);
        assert_eq!(job.captured, now);
    }

    #[test]
    fn a_hold_nobody_ends_runs_out() {
        let (mut s, t0) = still_desktop(true);
        s.set_held(t0, Some(Duration::from_millis(500)));
        let t1 = t0 + Duration::from_millis(400);
        s.new_image(t1);
        assert_eq!(s.poll(t1), None);
        let t2 = t0 + Duration::from_millis(500);
        assert!(!s.poll(t2).expect("the hold is over").idr);
    }

    /// A repair asked for during the hold waits for its end, without the thread spinning on it.
    #[test]
    fn a_repair_waits_for_the_end_of_a_hold() {
        let (mut s, t0) = still_desktop(true);
        s.set_held(t0, Some(Duration::from_millis(500)));
        s.request_repair();
        let t1 = t0 + Duration::from_millis(200);
        assert_eq!(s.poll(t1), None);
        assert!(s.wait(t1) > Duration::ZERO);
        s.set_held(t1, None);
        assert!(!s.poll(t1).expect("the repair").idr);
    }

    /// Source quality: the first picture is spent at the opening's low rate, and must not hold up
    /// what follows once the link turns out to be fast.
    #[test]
    fn a_raised_bitrate_frees_a_source_scheduler_after_a_hold() {
        let t0 = Instant::now();
        let mut s = Scheduler::with_modes(60, Modes::DEFAULT).pace_by_bitrate(1_500);
        s.set_held(t0, Some(Duration::from_millis(500)));
        s.new_image(t0);
        let job = s.poll(t0).expect("the first picture");
        s.encoded(t0, job, true);
        s.frame_done(t0, 300_000);
        let t1 = t0 + Duration::from_millis(100);
        s.new_image(t1);
        s.set_held(t1, None);
        assert_eq!(s.poll(t1), None, "2.4 Mbit owed at 1.5 Mb/s");
        assert!(s.wait(t1) <= IDLE_REPEAT, "commands are seen");
        s.bitrate_asked(t1, 50_000);
        let t2 = t1 + Duration::from_millis(50);
        s.new_image(t2);
        assert!(s.poll(t2).is_some());
    }

    /// The encoder is never told of a raise that is taken back before it encodes again, so the
    /// budget has to come back down by itself.
    #[test]
    fn a_raise_taken_back_leaves_the_budget_where_it_was() {
        let t0 = Instant::now();
        let mut s = Scheduler::with_modes(60, Modes::DEFAULT).pace_by_bitrate(500);
        s.new_image(t0);
        let job = s.poll(t0).expect("the first picture");
        s.encoded(t0, job, true);
        s.frame_done(t0, 62_500);
        // 500 kbit owed at 500 kb/s: a second, less the slack.
        let t1 = t0 + Duration::from_millis(100);
        s.bitrate_asked(t1, 2_000);
        s.bitrate_asked(t1, 500);
        let t2 = t0 + Duration::from_millis(900);
        s.new_image(t2);
        assert_eq!(s.poll(t2), None);
        let t3 = t0 + Duration::from_millis(1_000);
        s.new_image(t3);
        assert!(s.poll(t3).is_some());
    }

    #[test]
    fn the_first_frame_of_a_held_pipeline_goes_out() {
        let t0 = Instant::now();
        let mut s = Scheduler::with_modes(60, Modes::DEFAULT);
        s.set_held(t0, Some(Duration::from_secs(5)));
        s.new_image(t0);
        assert!(s.poll(t0).expect("the first image").idr);
    }

    #[test]
    fn resuming_what_is_not_paused_changes_nothing() {
        let (mut s, t0) = still_desktop(true);
        s.set_paused(t0, false);
        assert_eq!(s.poll(t0), None, "no keyframe");
        assert_eq!(s.pacer.last_encode, Some(t0));
    }
}

#[cfg(test)]
mod scheduler_tests {
    use super::*;

    #[test]
    fn backpressure_holds_only_while_the_queue_is_behind() {
        let t = Instant::now();
        let mut b = Backpressure::default();
        let behind = HOLD_BACKLOG + Duration::from_millis(1);
        assert!(!b.hold(t, Duration::ZERO));
        assert!(!b.hold(t, HOLD_BACKLOG));
        assert!(b.hold(t, behind));
        assert_eq!(b.holding_since(), Some(t));
        assert!(!b.hold(t + Duration::from_millis(5), Duration::ZERO));
        assert_eq!(b.holding_since(), None);
    }

    #[test]
    fn backpressure_lets_a_frame_through_every_max_hold() {
        let t = Instant::now();
        let mut b = Backpressure::default();
        let behind = Duration::from_secs(1);
        let mut passed = Vec::new();
        let mut now = t;
        while now < t + MAX_HOLD * 3 + Duration::from_millis(1) {
            if !b.hold(now, behind) {
                passed.push(now - t);
            }
            now += Duration::from_millis(1);
        }
        assert_eq!(passed, [MAX_HOLD, MAX_HOLD * 2, MAX_HOLD * 3]);
    }

    #[test]
    fn due_matches_poll() {
        let t = Instant::now();
        let mut s = Scheduler::new(60);
        assert!(!s.due(t));
        s.new_image(t);
        assert!(s.due(t));
        let job = s.poll(t).unwrap();
        s.encoded(t, job, true);
        s.new_image(t);
        assert!(!s.due(t));
        assert!(s.poll(t).is_none());
        s.request_repair();
        assert!(s.due(t));
    }

    #[test]
    fn first_frame_is_idr() {
        let t0 = Instant::now();
        let mut s = Scheduler::new(60);
        assert_eq!(s.poll(t0), None);
        s.new_image(t0);
        let job = s.poll(t0).unwrap();
        assert!(job.idr);
        s.encoded(t0, job, true);
        s.new_image(t0 + Duration::from_millis(17));
        assert!(!s.poll(t0 + Duration::from_millis(17)).unwrap().idr);
    }

    #[test]
    fn full_channel_does_not_spin() {
        let t0 = Instant::now();
        let mut s = Scheduler::new(60);
        s.new_image(t0);
        let job = s.poll(t0).unwrap();
        s.encoded(t0, job, false);
        for ms in [0, 1, 5, 16, 50, 99] {
            assert_eq!(s.poll(t0 + Duration::from_millis(ms)), None, "at {ms} ms");
        }
        assert!(s.wait(t0) > Duration::ZERO);
        // The next paced encode carries the IDR.
        let later = t0 + Duration::from_millis(20);
        s.new_image(later);
        let job = s.poll(later).unwrap();
        assert!(job.idr);
        s.encoded(later, job, true);
        let after = later + Duration::from_millis(17);
        s.new_image(after);
        assert!(!s.poll(after).unwrap().idr);
    }

    #[test]
    fn a_lost_frame_makes_the_next_encode_an_idr() {
        let t0 = Instant::now();
        let mut s = Scheduler::new(60);
        s.new_image(t0);
        let job = s.poll(t0).unwrap();
        s.encoded(t0, job, true);
        s.dropped();
        let later = t0 + Duration::from_millis(17);
        s.new_image(later);
        let job = s.poll(later).unwrap();
        assert!(job.idr);
        s.encoded(later, job, true);
        let after = later + Duration::from_millis(17);
        s.new_image(after);
        assert!(!s.poll(after).unwrap().idr);
    }

    #[test]
    fn keyframe_request_bypasses_pacing_once() {
        let t0 = Instant::now();
        let mut s = Scheduler::new(60);
        s.new_image(t0);
        let job = s.poll(t0).unwrap();
        s.encoded(t0, job, true);
        let t1 = t0 + Duration::from_millis(2);
        assert_eq!(s.poll(t1), None);
        s.request_keyframe();
        assert_eq!(s.wait(t1), Duration::ZERO);
        let job = s.poll(t1).unwrap();
        assert!(job.idr);
        s.encoded(t1, job, true);
        assert_eq!(s.poll(t1), None);
    }

    #[test]
    fn repair_request_bypasses_pacing_once_without_an_idr() {
        let t0 = Instant::now();
        let mut s = Scheduler::new(60);
        s.new_image(t0);
        let job = s.poll(t0).unwrap();
        s.encoded(t0, job, true);
        let t1 = t0 + Duration::from_millis(2);
        assert_eq!(s.poll(t1), None);
        s.request_repair();
        assert_eq!(s.wait(t1), Duration::ZERO);
        let job = s.poll(t1).unwrap();
        assert!(!job.idr);
        s.encoded(t1, job, true);
        assert_eq!(s.poll(t1), None);
    }

    #[test]
    fn reset_waits_for_new_image_then_idr() {
        let t0 = Instant::now();
        let mut s = Scheduler::new(60);
        s.new_image(t0);
        let job = s.poll(t0).unwrap();
        s.encoded(t0, job, true);
        s.reset();
        assert_eq!(s.poll(t0 + Duration::from_secs(1)), None);
        let t1 = t0 + Duration::from_secs(1);
        s.new_image(t1);
        assert!(s.poll(t1).unwrap().idr);
    }

    #[test]
    fn bitrate_changes_are_spaced_but_deep_cuts_are_not() {
        let t0 = Instant::now();
        let mut g = BitrateGate::new(10_000);
        g.request(11_000);
        assert_eq!(g.take_due(t0), Some(11_000));
        g.applied(t0, 11_000);
        g.request(12_000);
        g.request(12_500);
        assert_eq!(g.take_due(t0 + Duration::from_millis(100)), None);
        assert_eq!(g.take_due(t0 + BITRATE_MIN_GAP), Some(12_500));
        g.applied(t0 + BITRATE_MIN_GAP, 12_500);
        let t1 = t0 + BITRATE_MIN_GAP + Duration::from_millis(10);
        g.request(9_000);
        assert_eq!(g.take_due(t1), Some(9_000));
        g.applied(t1, 9_000);
        g.request(9_000);
        assert_eq!(g.take_due(t1 + Duration::from_secs(1)), None);
        g.request(9_500);
        assert_eq!(g.take_now(), Some(9_500));
    }

    #[test]
    fn a_refused_bitrate_is_tried_again_and_logged_now_and_then() {
        let t0 = Instant::now();
        let mut g = BitrateGate::new(500);
        g.request(20_000);
        assert_eq!(g.take_due(t0), Some(20_000));
        assert!(g.settled(t0, 20_000, 500));
        // The same target again changes nothing; the retry comes by itself.
        g.request(20_000);
        assert_eq!(g.take_due(t0 + REFUSED_RETRY / 2), None);
        let t1 = t0 + REFUSED_RETRY;
        assert_eq!(g.take_due(t1), Some(20_000));
        assert!(!g.settled(t1, 20_000, 500));
        // Another target does not wait for it.
        g.request(10_000);
        let t2 = t1 + BITRATE_MIN_GAP;
        assert_eq!(g.take_due(t2), Some(10_000));
        assert!(!g.settled(t2, 10_000, 10_000));
        assert_eq!(g.take_due(t2 + REFUSED_RETRY), None);
    }

    #[test]
    fn a_bitrate_taken_in_part_is_tried_once_more() {
        let t0 = Instant::now();
        // Refused again, the encoder may get a little nearer or not move at all: it ends there.
        for second in [43_645, 43_990] {
            let mut g = BitrateGate::new(500);
            g.request(86_790);
            assert_eq!(g.take_due(t0), Some(86_790));
            // As near as the encoder goes.
            assert!(g.settled(t0, 86_790, 43_645));
            assert_eq!(g.take_due(t0 + REFUSED_RETRY / 2), None);
            let t1 = t0 + REFUSED_RETRY;
            assert_eq!(g.take_due(t1), Some(86_790));
            assert!(!g.settled(t1, 86_790, second));
            assert_eq!(g.take_due(t1 + REFUSED_RETRY), None);
            g.request(95_000);
            let t2 = t0 + REFUSED_WARN_GAP;
            assert_eq!(g.take_due(t2), Some(95_000));
            assert!(g.settled(t2, 95_000, 44_000));
        }
    }

    #[test]
    fn a_cut_refused_once_still_arrives() {
        let t0 = Instant::now();
        let mut g = BitrateGate::new(20_000);
        for t in [t0, t0 + REFUSED_WARN_GAP] {
            g.request(1_000);
            assert_eq!(g.take_due(t), Some(1_000));
            // Refused, then taken at every try on the way there.
            assert!(g.settled(t, 1_000, 1_593));
            let t = t + REFUSED_RETRY;
            assert_eq!(g.take_due(t), Some(1_000));
            assert!(!g.settled(t, 1_000, 1_000));
            assert_eq!(g.take_due(t + REFUSED_RETRY), None);
            // The same rate has its second try again after another one.
            g.request(20_000);
            let t = t + REFUSED_RETRY;
            assert_eq!(g.take_due(t), Some(20_000));
            assert!(!g.settled(t, 20_000, 20_000));
        }
    }

    #[test]
    fn a_cheap_frame_leaves_the_budget_open() {
        let now = Instant::now();
        let mut b = RateBudget::new(20_000);
        assert!(b.ready(now));
        b.submitted(now);
        assert!(!b.ready(now));
        // 2 KB at 20 Mb/s is under a millisecond of the budget.
        b.completed(now + Duration::from_millis(5), 2_000);
        assert!(b.ready(now + Duration::from_millis(5)));
    }

    #[test]
    fn a_costly_frame_holds_the_next_ones_for_what_it_cost() {
        let now = Instant::now();
        let mut b = RateBudget::new(20_000);
        b.submitted(now);
        // 500 KB = 4 Mbit = 200 ms at 20 Mb/s.
        b.completed(now, 500_000);
        let wait = b.wait(now);
        // 200 ms less the 20 ms of slack.
        assert!(
            (wait.as_secs_f64() - 0.180).abs() < 0.001,
            "waited {wait:?}"
        );
        assert!(!b.ready(now + Duration::from_millis(100)));
        assert!(b.ready(now + Duration::from_millis(181)));
    }

    #[test]
    fn the_average_rate_matches_the_bitrate() {
        // Frames of 100 KB (0.8 Mbit) at 20 Mb/s: 25 frames a second.
        let start = Instant::now();
        let mut b = RateBudget::new(20_000);
        let mut now = start;
        let mut frames = 0;
        while now < start + Duration::from_secs(10) {
            if b.ready(now) {
                b.submitted(now);
                b.completed(now, 100_000);
                frames += 1;
            }
            now += Duration::from_millis(1);
        }
        let fps = f64::from(frames) / 10.0;
        assert!((fps - 25.0).abs() < 1.0, "{fps} fps");
    }

    #[test]
    fn a_frame_that_never_comes_out_cannot_stall_the_stream() {
        let now = Instant::now();
        let mut b = RateBudget::new(20_000);
        b.submitted(now);
        assert!(!b.ready(now + Duration::from_millis(100)));
        assert!(b.ready(now + IN_FLIGHT_MAX + Duration::from_millis(1)));
    }

    #[test]
    fn the_source_scheduler_waits_for_the_budget_without_spinning() {
        let now = Instant::now();
        let mut s = Scheduler::new(60).pace_by_bitrate(20_000);
        s.new_image(now);
        let job = s.poll(now).expect("the first frame goes at once");
        s.encoded(now, job, true);
        s.frame_done(now, 500_000);
        s.new_image(now + Duration::from_millis(17));
        let later = now + Duration::from_millis(17);
        assert!(!s.due(later));
        assert!(s.wait(later) >= Duration::from_millis(100));
        assert!(s.due(now + Duration::from_millis(190)));
    }
}
