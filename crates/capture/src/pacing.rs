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
//! On Windows a wait that ends at the ready time is spent mostly in `AcquireNextFrame` (whole
//! milliseconds, ending [`WAKE_MARGIN`] early so its timer tick can't make it late) and the rest
//! in a sub-ms sleep ([`Wake::Sleep`]), after which the caller looks once more for an image
//! without waiting. The Linux loop takes [`Scheduler::wait`] as it is: its frame wait already
//! polls through the sub-ms remainder.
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
pub(crate) const WAKE_MARGIN: Duration = Duration::from_millis(1);

/// How a frame held for the pacer is released (see the module docs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HoldMode {
    /// Before GOAL-50: wait until the frame is due, in whole milliseconds rounded up.
    Old,
    /// Release the held frame as soon as it is ready (`due - slack`).
    Ready,
    /// As [`HoldMode::Ready`], unless the source's next frame is expected by the due time: then
    /// wait for that fresher frame, as [`HoldMode::Old`] did.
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

    /// Whether, in [`HoldMode::Fresh`], the source's next frame is expected after `now` and by
    /// `due`: waiting for it then encodes a newer image without moving the schedule. A source that
    /// has gone quiet (its next frame overdue) is not waited for.
    fn fresher_expected(&self, now: Instant, due: Instant) -> bool {
        self.hold == HoldMode::Fresh
            && match (self.last_source, self.source_interval) {
                (Some(last), Some(src)) => {
                    let next = last + src;
                    next > now && next <= due
                }
                _ => false,
            }
    }

    /// Whether a freshly captured frame may be encoded now; if not it should be held and encoded
    /// once [`Self::wait`] elapses.
    pub(crate) fn ready(&self, now: Instant) -> bool {
        self.next_due
            .is_none_or(|due| now + self.slack >= due && !self.fresher_expected(now, due))
    }

    /// The current gap between idle repeats.
    fn idle_interval(&self) -> Duration {
        if !self.idle_backoff {
            return self.idle_repeat;
        }
        let max = IDLE_REPEAT_MAX.max(self.idle_repeat);
        self.idle_repeat
            .saturating_mul(1 << self.idle_repeats.min(16))
            .min(max)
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
            let to_due = due.saturating_duration_since(now);
            return if self.hold == HoldMode::Old || self.fresher_expected(now, due) {
                to_due
            } else {
                to_due.saturating_sub(self.slack)
            };
        }
        match self.last_encode {
            Some(t) => (t + self.idle_interval())
                .saturating_duration_since(now)
                .min(self.interval),
            None => self.interval,
        }
    }

    /// Whether a wait for a held frame ([`Self::wait`] with `holding`) ends at a time when the
    /// frame goes whatever arrives meanwhile, so the end may be slept to precisely. Not when the
    /// wait is for a fresher frame: that wait must stay in the frame wait, which returns when the
    /// frame comes.
    fn exact_wake(&self, now: Instant) -> bool {
        self.hold != HoldMode::Old
            && !self
                .next_due
                .is_some_and(|due| self.fresher_expected(now, due))
    }

    /// A frame went into the encoder at `now`; `idle` if it repeated an unchanged image.
    pub(crate) fn encoded(&mut self, now: Instant, idle: bool) {
        let base = match self.next_due {
            Some(due) => due.max(now.checked_sub(self.slack).unwrap_or(now)),
            None => now,
        };
        self.next_due = Some(base + self.pace());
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

/// Coalesces bitrate changes.
#[derive(Debug)]
pub(crate) struct BitrateGate {
    current: u32,
    pending: Option<u32>,
    last_change: Option<Instant>,
}

impl BitrateGate {
    pub(crate) fn new(kbps: u32) -> Self {
        Self {
            current: kbps,
            pending: None,
            last_change: None,
        }
    }

    pub(crate) fn request(&mut self, kbps: u32) {
        self.pending = (kbps != self.current).then_some(kbps);
    }

    /// The bitrate to change to with the next frame, if one is due.
    pub(crate) fn take_due(&mut self, now: Instant) -> Option<u32> {
        let kbps = self.pending?;
        let urgent = f64::from(kbps) <= f64::from(self.current) * BITRATE_URGENT_CUT;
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
        }
    }

    /// Spends `kbps` by delaying frames instead of leaving it to the encoder (see [`RateBudget`]).
    pub(crate) fn pace_by_bitrate(mut self, kbps: u32) -> Self {
        self.budget = Some(RateBudget::new(kbps));
        self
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

    /// Whether [`Self::poll`] would return a job now.
    pub(crate) fn due(&self, now: Instant) -> bool {
        if !self.has_image {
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
    }

    /// Records the outcome of `job`.
    pub(crate) fn encoded(&mut self, now: Instant, job: EncodeJob, delivered: bool) {
        if job.idle && ws_diag::enabled() {
            // Measures the backoff on real runs (GOAL-50 E3): the gap this repeat waited for,
            // and how far it actually came after the last encode.
            diag!(
                "idle_repeat",
                "n={} interval_ms={} gap_ms={:.2}",
                self.pacer.idle_repeats + 1,
                self.pacer.idle_interval().as_millis(),
                self.pacer
                    .last_encode
                    .map_or(-1.0, |t| now.saturating_duration_since(t).as_secs_f64()
                        * 1000.0)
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
        }
    }

    /// How long to wait for the next desktop update.
    pub(crate) fn wait(&self, now: Instant) -> Duration {
        if self.has_image && (self.keyframe_requested || self.repair_requested) {
            return Duration::ZERO;
        }
        let wait = self.pacer.wait(now, self.pending.is_some());
        match &self.budget {
            Some(b) if !b.ready(now) => wait.max(b.wait(now)).max(Duration::from_millis(1)),
            _ => wait,
        }
    }

    /// [`Self::wait`] for a platform whose frame wait counts whole milliseconds.
    ///
    /// A wait that ends when a held frame becomes ready is cut [`WAKE_MARGIN`] short and its last
    /// part slept, so the frame goes on time rather than up to a timer tick late. Any other wait
    /// (for the next image, for an idle repeat, for a fresher frame, or with the switch set to
    /// `old`) is rounded up to whole milliseconds as before.
    pub(crate) fn wake(&self, now: Instant) -> Wake {
        let wait = self.wait(now);
        if self.pending.is_none() || wait.is_zero() || !self.pacer.exact_wake(now) {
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
    }

    impl Run {
        fn new(encodes: u32, mut holds: Vec<Duration>) -> Self {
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
        Run::new(encodes, holds)
    }

    /// A tiny deterministic generator for the platform model's jitter.
    struct Jitter(u64);

    impl Jitter {
        /// Uniform in `[0, max)`.
        fn below(&mut self, max: Duration) -> Duration {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            Duration::from_nanos(self.0 % max.as_nanos().max(1) as u64)
        }
    }

    /// Runs the capture thread's loop as `win/pipeline.rs` does: [`Scheduler::due`] then
    /// [`Scheduler::wake`], with a frame wait that counts whole milliseconds, returns when an
    /// image comes in, and otherwise times out up to a 1 ms timer tick late; a sub-ms sleep is
    /// followed by a look for an image without waiting. Images arrive at `source_hz` with up to
    /// 0.3 ms of jitter and are stamped when the wait hands them over, as the pipeline stamps
    /// `captured`; convert and submit take time. Reports holds as the `held_ms` diagnostic
    /// measures them.
    fn simulate_platform(source_hz: f64, target_fps: u32, secs: u64, modes: Modes) -> Run {
        const ACQUIRE: Duration = Duration::from_micros(20);
        const CONVERT: Duration = Duration::from_micros(150);
        const SUBMIT: Duration = Duration::from_micros(300);
        const SLEEP_LATE: Duration = Duration::from_micros(50);
        const TICK: Duration = Duration::from_millis(1);
        const SOURCE_JITTER: Duration = Duration::from_micros(300);
        let start = Instant::now();
        let end = start + Duration::from_secs(secs);
        let mut s = Scheduler::with_modes(target_fps, modes);
        let source_interval = Duration::from_secs_f64(1.0 / source_hz);
        let mut jitter = Jitter(0x2545_f491_4f6c_dd1d);
        let mut nominal = start + source_interval;
        let mut arrival = nominal + jitter.below(SOURCE_JITTER);
        let (mut encodes, mut holds) = (0, Vec::new());
        let mut now = start;
        while now < end {
            if s.due(now) {
                let job = s.poll(now).expect("due");
                if !job.idle {
                    holds.push(now - job.captured);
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
                    arrival = nominal + jitter.below(SOURCE_JITTER);
                }
                let captured = now;
                now += CONVERT;
                s.new_image(captured);
            } else {
                now = timeout;
            }
        }
        Run::new(encodes, holds)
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
            let runs = MODES.map(|hold| (hold, simulate_platform(hz, 60, 30, modes(hold))));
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
        // due (16.67 ms): wait for it in the frame wait, which returns when it comes, until the
        // due time as before.
        let (s, _) = holding(HoldMode::Fresh, 8.0);
        let due = s.pacer.next_due.expect("encoded");
        let ready_at = due - s.pacer.slack;
        let now = ready_at + Duration::from_micros(100);
        assert!(!s.due(now));
        assert_eq!(s.wait(now), due - now);
        assert_eq!(
            s.wake(now),
            Wake::Frame((due - now).as_micros().div_ceil(1000) as u32)
        );
        // The held frame goes at the due time if the fresher one never comes.
        assert!(s.due(due));
        // The plain release at the ready time does not wait for it.
        let (s, _) = holding(HoldMode::Ready, 8.0);
        assert!(s.due(now));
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
        assert_eq!(ms[..6], [100, 300, 700, 1500, 2500, 3500]);
        assert!(
            ms.windows(2).all(|w| w[1] - w[0] <= 1000),
            "gaps over a second: {ms:?}"
        );
        // The image itself plus its repeats.
        let per_sec = (at.len() + 1) as f64 / 10.0;
        assert!(per_sec <= 5.0, "{per_sec} encodes/s");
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
            // Repeats at 100, 300, 700 and 1500 ms; the next would wait 1000 ms.
            let before = encodes(&mut s, t0, Duration::from_millis(1505));
            assert_eq!(before.len(), 4, "{what}");
            let t1 = t0 + Duration::from_millis(1510);
            restart(&mut s, t1);
            let after = encodes(&mut s, t1, Duration::from_secs(1));
            // An image or request is encoded at once and repeated 100 ms later; after a loss the
            // repeat comes 100 ms after the last encode (1500 ms), not 1000 ms.
            let mut times = vec![Duration::from_millis(1500)];
            times.extend(
                after
                    .iter()
                    .map(|(at, _)| Duration::from_millis(1510) + *at),
            );
            let first_idle = after
                .iter()
                .position(|(_, idle)| *idle)
                .unwrap_or_else(|| panic!("{what}: no repeat in {after:?}"));
            let gap = times[first_idle + 1] - times[first_idle];
            assert_eq!(gap, IDLE_REPEAT, "{what}: {after:?}");
        }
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
