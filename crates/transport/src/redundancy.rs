//! When game audio goes out twice (RFC 2198 RED: each packet also carries the frame before it).
//!
//! It doubles the audio bitrate, so it is on only while the link is losing packets. The session
//! runs this and reports the result as [`crate::TransportStats::redundant_audio`], which the host
//! follows to shrink frames so that two fit one packet. The host hears of a change a moment late: a
//! frame too large to double is sent once. Time is counted in stats reports, one a second.
//!
//! The loss in those reports is str0m's transport-wide figure (TWCC feedback over the last second),
//! which mixes video and audio. While the session settles it is mostly the video's start-up loss, so
//! it does not count then (see [`SETTLING`]), and a link lossy from the start goes unprotected for
//! the settling time and the three-report run after it, about 11 s. A report can also come without
//! that figure: str0m gives none when no packet sent in the last second has had its TWCC feedback,
//! which is what a link that loses all the feedback, or a browser that never sends it, looks like.
//! Such a report changes nothing.
//!
//! # The early gate
//!
//! `WS_G50_RED=early` closes those 11 s. It is a switch and not the default (G-D30): the second copy
//! that early costs 32 to 37 ms of audio delay on a 4 Mb/s link losing 1%, and which of the two is
//! worse is not settled. It differs from the default in three ways.
//!
//! While the session settles, audio loss counts on its own: the receiver's RTCP reports for the
//! audio stream carry a cumulative count of audio packets lost ([`Redundancy::audio_lost`]), and any
//! loss in it turns redundancy on. It is the one audio-only figure the reports allow. The per-stream
//! loss fraction str0m derives from the same reports needs two of them in its window, and a browser
//! reports on audio less often than once a second (libwebrtc's default is every 5 s or so, not yet
//! measured here: the session's `audio_egress` diagnostic line shows when each report lands), so
//! that fraction would come about when settling ends. A clean link loses no audio and stays off. A
//! link too slow for the video drops audio too once its queue fills, so it may carry the second copy
//! from the start. From settling on, audio loss has no say.
//!
//! What settling-time audio loss turned on goes off sooner than the rest (G-D23). One lost packet is
//! weak evidence, and on a slow link without loss of its own it is the video's opening burst: there
//! the second copy stayed on for the settling time and the whole quiet spell after it, 38 s. So once
//! settled, [`CLEAR_REPORTS`] reports in a row without any loss turn it off. A report counts only if
//! at least [`CLEAR_MIN_SENT`] packets went out since the one before, of video and audio alike as in
//! the loss figure: with fewer, no loss says little, so such a report neither adds to the run nor
//! breaks it, whatever its figure. A report without a figure shows nothing either way and is treated
//! the same. The usual quiet spell still turns it off as well, which covers links where few reports
//! count. A run of lossy reports in the meantime hands over to the ordinary gate and its longer
//! quiet spell.
//!
//! And a report without a figure counts: toward the settling count, so settling ends after
//! [`SETTLING`] reports whatever they carry, and after that toward the quiet spell, since it shows
//! no loss. Letting it change nothing is safe only while a figure is all that can turn redundancy
//! on; here one lost audio packet on a link with no feedback would leave the second copy on for
//! good. It does not break a run of lossy reports: it shows no loss, but no lack of it either.
//!
//! # Switches
//!
//! For measurements, read once per process so one binary can run both arms of a paired comparison:
//! `WS_G50_RED` is `early` for the gate above, or `old`, another name for the default;
//! `WS_G50_RED_ON_LOSS` (a fraction, 0 to 1), `WS_G50_RED_ON_RUN` and `WS_G50_RED_SETTLING`
//! (reports, at least 1) replace [`ON_LOSS`], [`ON_RUN`] and [`SETTLING`] under either gate;
//! `WS_G50_RED_CLEAR` (reports, at least 1) replaces [`CLEAR_REPORTS`], which only the early gate
//! uses (from 30 on it never beats the usual quiet spell, so 30 gives the early gate without the
//! early off). Any other value is ignored with a warning and the shipped one is kept. The gate in
//! use goes to the `red_gate` diagnostic line, where `settling_audio` tells the two apart.

use std::sync::OnceLock;

/// A one-second report with this much loss counts toward turning redundancy on.
const ON_LOSS: f32 = 0.02;
/// This many of those in a row turn it on. Random loss shows in every report. A link too slow for
/// the video drops packets too, but in single reports with clean ones between, and the second copy
/// would only add to that. A clean link reports loss now and then as well.
const ON_RUN: u32 = 3;
/// A session's first reports do not count: the video starts at a guess, and on a slow link loses
/// heavily for five of them while the estimate finds the link. Under the early gate audio loss does
/// (see the module docs).
const SETTLING: u32 = 8;
/// It goes off after this many reports in a row below [`QUIET_LOSS`]: loss on a weak link comes in
/// bursts with gaps between them.
const QUIET_REPORTS: u32 = 30;
const QUIET_LOSS: f32 = 0.01;
/// Turned on by audio loss while the session settled (the early gate only), it goes off after this
/// many reports in a row without any loss, counted from settling on (see the module docs).
const CLEAR_REPORTS: u32 = 5;
/// Only reports with at least this many packets sent since the one before count toward that.
const CLEAR_MIN_SENT: u64 = 100;
/// RTCP carries the cumulative loss as a signed 24-bit number, which str0m hands over unsigned. It
/// goes negative when duplicates outnumber losses, which is no loss.
const NEGATIVE_LOSS: u64 = 0x80_0000;

/// The gate's numbers, overridable for measurement (see the module docs).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Gate {
    on_loss: f32,
    on_run: u32,
    settling: u32,
    /// Audio loss while the session settles turns redundancy on: the early gate, `WS_G50_RED=early`.
    settling_audio: bool,
    /// Loss-free reports that turn off what settling-time audio loss turned on.
    clear: u32,
}

impl Gate {
    const SHIPPED: Gate = Gate {
        on_loss: ON_LOSS,
        on_run: ON_RUN,
        settling: SETTLING,
        settling_audio: false,
        clear: CLEAR_REPORTS,
    };

    /// `WS_G50_RED=early`.
    const EARLY: Gate = Gate {
        settling_audio: true,
        ..Gate::SHIPPED
    };

    /// The process's gate, from the environment the first time it is asked for.
    fn current() -> Gate {
        static GATE: OnceLock<Gate> = OnceLock::new();
        *GATE.get_or_init(|| {
            let gate = Gate::from_vars(|key| std::env::var(key).ok());
            ws_diag::diag!(
                "red_gate",
                "settling_audio={} on_loss={} on_run={} settling={} clear={}",
                gate.settling_audio,
                gate.on_loss,
                gate.on_run,
                gate.settling,
                gate.clear
            );
            if gate != Gate::SHIPPED {
                tracing::info!(?gate, "audio redundancy gate overridden for measurement");
            }
            gate
        })
    }

    /// Reads the switches through `var`, which looks one up by name.
    fn from_vars(var: impl Fn(&str) -> Option<String>) -> Gate {
        /// The value under `key` if it parses and `valid` takes it, else `shipped`. A value out of
        /// range would not measure anything useful: a loss threshold of NaN never counts a report
        /// and one above 1 cannot be reached, and a run of 0 reports turns redundancy on for good
        /// after settling, and a settling count of 0 skips the audio path the gate is there to
        /// measure.
        fn number<T: std::str::FromStr + Copy>(
            var: &impl Fn(&str) -> Option<String>,
            key: &str,
            shipped: T,
            valid: impl Fn(T) -> bool,
        ) -> T {
            let Some(value) = var(key) else {
                return shipped;
            };
            match value.trim().parse() {
                Ok(n) if valid(n) => n,
                Ok(_) => {
                    tracing::warn!(key, value, "out of range; ignored");
                    shipped
                }
                Err(_) => {
                    tracing::warn!(key, value, "not a number; ignored");
                    shipped
                }
            }
        }
        let mut gate = match var("WS_G50_RED").as_deref().map(str::trim) {
            None | Some("old") => Gate::SHIPPED,
            Some("early") => Gate::EARLY,
            Some(value) => {
                tracing::warn!(value, "WS_G50_RED takes only `early` or `old`; ignored");
                Gate::SHIPPED
            }
        };
        // `contains` is false for NaN, and the infinities are outside the range.
        gate.on_loss = number(&var, "WS_G50_RED_ON_LOSS", gate.on_loss, |n: f32| {
            (0.0..=1.0).contains(&n)
        });
        gate.on_run = number(&var, "WS_G50_RED_ON_RUN", gate.on_run, |n| n > 0);
        gate.settling = number(&var, "WS_G50_RED_SETTLING", gate.settling, |n| n > 0);
        gate.clear = number(&var, "WS_G50_RED_CLEAR", gate.clear, |n| n > 0);
        gate
    }
}

/// The bandwidth estimate has no say. On a link that carries 40 Mb/s it decays to a few hundred
/// kb/s under 20% random loss and below 100 under 30%. The cost is at most one more copy of the
/// audio, which does not grow with the loss and so cannot spiral.
#[derive(Debug, Clone)]
pub struct Redundancy {
    gate: Gate,
    on: bool,
    /// Audio loss while the session settled turned it on, and no run of lossy reports has since.
    by_settling: bool,
    /// Reports seen, up to the gate's settling count.
    seen: u32,
    lossy_run: u32,
    quiet_run: u32,
    /// Loss-free reports in a row since settling, while `by_settling`.
    clear_run: u32,
}

impl Default for Redundancy {
    fn default() -> Self {
        Self::new(Gate::current())
    }
}

impl Redundancy {
    fn new(gate: Gate) -> Self {
        Self {
            gate,
            on: false,
            by_settling: false,
            seen: 0,
            lossy_run: 0,
            quiet_run: 0,
            clear_run: 0,
        }
    }

    /// The shipped gate whatever the environment says, for tests elsewhere in the crate.
    #[cfg(test)]
    pub fn shipped() -> Self {
        Self::new(Gate::SHIPPED)
    }

    /// The early gate, likewise.
    #[cfg(test)]
    pub fn early() -> Self {
        Self::new(Gate::EARLY)
    }

    pub fn on(&self) -> bool {
        self.on
    }

    /// Stats reports counted so far, up to the settling count: below it the session is settling.
    pub fn reports(&self) -> u32 {
        self.seen
    }

    /// Takes one stats report: its loss (`None` when it has no figure; see the module docs) and the
    /// RTP packets `sent`, video and audio, since the report before; returns whether redundancy is
    /// on.
    pub fn update(&mut self, loss: Option<f32>, sent: u64) -> bool {
        let Some(loss) = loss else {
            if self.gate.settling_audio {
                self.no_figure();
            }
            return self.on;
        };
        if self.seen < self.gate.settling {
            self.seen += 1;
            return self.on;
        }
        self.lossy_run = if loss >= self.gate.on_loss {
            self.lossy_run.saturating_add(1)
        } else {
            0
        };
        self.quiet_run = if loss < QUIET_LOSS {
            self.quiet_run.saturating_add(1)
        } else {
            0
        };
        if self.by_settling && sent >= CLEAR_MIN_SENT {
            self.clear_run = if loss <= 0.0 {
                self.clear_run.saturating_add(1)
            } else {
                0
            };
        }
        if self.lossy_run >= self.gate.on_run {
            self.set(true, false);
        } else if self.quiet_run >= QUIET_REPORTS || self.clear_run >= self.gate.clear {
            self.set(false, false);
        }
        self.on
    }

    /// Turns redundancy on or off, `by_settling` when audio loss while the session settles did it.
    fn set(&mut self, on: bool, by_settling: bool) {
        self.on = on;
        self.by_settling = by_settling;
        self.clear_run = 0;
    }

    /// A report without the mixed figure, under the early gate: it counts toward settling, and after
    /// that toward the quiet spell but not against a lossy run.
    fn no_figure(&mut self) {
        if self.seen < self.gate.settling {
            self.seen += 1;
            return;
        }
        self.quiet_run = self.quiet_run.saturating_add(1);
        if self.quiet_run >= QUIET_REPORTS {
            // As after a quiet spell of figures, turning it on again takes a new run.
            self.set(false, false);
            self.lossy_run = 0;
        }
    }

    /// Takes the receiver's cumulative count of audio packets lost, from its latest RTCP report for
    /// the audio stream (`None` before the first); returns whether redundancy is on. Only the early
    /// gate heeds it: any loss while the session settles turns it on; after that the count has no
    /// say, but what it turned on goes off sooner (see the module docs).
    pub fn audio_lost(&mut self, lost: Option<u64>) -> bool {
        let settling = self.seen < self.gate.settling;
        if self.gate.settling_audio && settling && lost.is_some_and(|n| n > 0 && n < NEGATIVE_LOSS)
        {
            self.set(true, true);
        }
        self.on
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Packets sent between two reports with video running.
    const BUSY: u64 = 1000;

    fn feed(r: &mut Redundancy, loss: f32, reports: u32) -> bool {
        (0..reports).fold(r.on(), |_, _| r.update(Some(loss), BUSY))
    }

    /// Settled, with redundancy on from audio loss in the meantime.
    fn settled_on_audio_loss(gate: Gate) -> Redundancy {
        let mut r = Redundancy::new(gate);
        assert!(r.audio_lost(Some(1)));
        feed(&mut r, 0.0, gate.settling);
        assert!(r.on(), "settling reports turn nothing off");
        r
    }

    fn settled_with(gate: Gate) -> Redundancy {
        let mut r = Redundancy::new(gate);
        feed(&mut r, 0.0, gate.settling);
        r
    }

    fn settled_early() -> Redundancy {
        settled_with(Gate::EARLY)
    }

    #[test]
    fn a_run_of_loss_turns_it_on_and_only_a_quiet_spell_turns_it_off() {
        for gate in [Gate::SHIPPED, Gate::EARLY] {
            let mut r = settled_with(gate);
            assert!(!feed(&mut r, 0.019, 100), "not enough to count");
            assert!(!feed(&mut r, ON_LOSS, ON_RUN - 1));
            assert!(feed(&mut r, ON_LOSS, 1));
            assert!(feed(&mut r, 0.0, QUIET_REPORTS - 1));
            // A blip short of the quiet spell starts it again.
            assert!(feed(&mut r, 0.015, 1));
            assert!(feed(&mut r, 0.0, QUIET_REPORTS - 1));
            assert!(!feed(&mut r, 0.0, 1));
            assert!(!feed(&mut r, 0.2, ON_RUN - 1), "a new run is needed");
        }
    }

    #[test]
    fn single_lossy_reports_between_clean_ones_leave_it_off() {
        for gate in [Gate::SHIPPED, Gate::EARLY] {
            let mut r = settled_with(gate);
            for _ in 0..50 {
                assert!(!feed(&mut r, 0.2, ON_RUN - 1));
                assert!(!feed(&mut r, 0.0, 1));
            }
            assert!(
                !r.update(None, BUSY),
                "a report without a figure turns nothing on"
            );
        }
    }

    #[test]
    fn without_feedback_settling_ends_and_a_quiet_spell_turns_it_off() {
        // The browser never sends TWCC feedback, so no report carries the mixed figure, and one
        // audio packet is lost while the session settles.
        let mut r = Redundancy::new(Gate::EARLY);
        assert!(!r.update(None, BUSY));
        assert!(r.audio_lost(Some(1)));
        for _ in 1..SETTLING {
            assert!(r.update(None, BUSY));
        }
        assert_eq!(r.reports(), SETTLING, "settling ends after its reports");
        assert!(r.audio_lost(Some(9)), "still on; audio loss has no say now");
        for _ in 0..QUIET_REPORTS - 1 {
            assert!(r.update(None, BUSY));
        }
        assert!(!r.update(None, BUSY), "the quiet spell turns it off");
        assert!(
            !r.audio_lost(Some(20)),
            "and audio loss does not turn it on again"
        );
    }

    #[test]
    fn a_report_without_a_figure_keeps_a_lossy_run_and_counts_as_quiet() {
        let mut r = settled_early();
        assert!(!feed(&mut r, ON_LOSS, ON_RUN - 1));
        assert!(!r.update(None, BUSY));
        assert!(feed(&mut r, ON_LOSS, 1), "the run goes on across it");
        assert!(feed(&mut r, 0.0, QUIET_REPORTS - 2));
        assert!(r.update(None, BUSY));
        assert!(!feed(&mut r, 0.0, 1), "it counts toward the quiet spell");
        // Off through reports without a figure, a new run is needed to turn it on again.
        assert!(feed(&mut r, ON_LOSS, ON_RUN));
        assert!(!(0..QUIET_REPORTS).fold(true, |_, _| r.update(None, BUSY)));
        assert!(!feed(&mut r, ON_LOSS, ON_RUN - 1), "a new run is needed");
        assert!(feed(&mut r, ON_LOSS, 1));
    }

    #[test]
    fn by_default_a_report_without_a_figure_changes_nothing() {
        let mut r = Redundancy::new(Gate::SHIPPED);
        for _ in 0..100 {
            assert!(!r.update(None, BUSY));
        }
        assert_eq!(r.reports(), 0, "settling has not started");
        let mut r = settled_with(Gate::SHIPPED);
        assert!(feed(&mut r, ON_LOSS, ON_RUN));
        for _ in 0..100 {
            assert!(r.update(None, BUSY));
        }
    }

    #[test]
    fn loss_while_the_session_settles_does_not_count() {
        for gate in [Gate::SHIPPED, Gate::EARLY] {
            let mut r = Redundancy::new(gate);
            // The mixed loss is the video's start-up loss: it does not count, and without audio
            // loss nothing turns redundancy on.
            for _ in 0..SETTLING {
                assert!(!r.update(Some(0.8), BUSY));
                assert!(!r.audio_lost(Some(0)));
            }
            assert!(!feed(&mut r, 0.8, ON_RUN - 1));
            assert!(feed(&mut r, 0.8, 1));
        }
    }

    #[test]
    fn a_clean_link_never_turns_it_on() {
        for gate in [Gate::SHIPPED, Gate::EARLY] {
            let mut r = Redundancy::new(gate);
            assert!(!r.audio_lost(None), "no audio report yet");
            for _ in 0..200 {
                assert!(!r.update(Some(0.0), BUSY));
                assert!(!r.audio_lost(Some(0)));
            }
        }
        // A report with more duplicates than losses carries a negative count.
        let mut r = Redundancy::new(Gate::EARLY);
        assert!(!r.audio_lost(Some(0xFF_FFFF)));
        assert!(!r.audio_lost(Some(NEGATIVE_LOSS)));
    }

    #[test]
    fn audio_loss_while_the_session_settles_turns_it_on_at_once() {
        let mut r = Redundancy::new(Gate::EARLY);
        r.update(Some(0.03), BUSY);
        assert!(!r.audio_lost(Some(0)));
        r.update(Some(0.03), BUSY);
        assert!(r.audio_lost(Some(2)), "on in the second report");
        assert!(r.reports() < SETTLING);
        // The rest of the settling time does not count; loss-free reports after it turn it off.
        let left = SETTLING - r.reports();
        assert!(feed(&mut r, 0.0, left));
        assert!(feed(&mut r, 0.0, CLEAR_REPORTS - 1));
        assert!(!feed(&mut r, 0.0, 1));
        assert!(!feed(&mut r, 0.2, ON_RUN - 1), "a new run is needed");
        // On again by the ordinary gate, it takes the long quiet spell.
        assert!(feed(&mut r, 0.2, 1));
        assert!(feed(&mut r, 0.0, QUIET_REPORTS - 1));
        assert!(!feed(&mut r, 0.0, 1));
    }

    #[test]
    fn any_loss_restarts_the_loss_free_run() {
        let mut r = settled_on_audio_loss(Gate::EARLY);
        assert!(feed(&mut r, 0.0, CLEAR_REPORTS - 1));
        assert!(feed(&mut r, 0.001, 1), "little loss is still loss");
        assert!(feed(&mut r, 0.0, CLEAR_REPORTS - 1));
        assert!(!feed(&mut r, 0.0, 1));
    }

    #[test]
    fn a_report_with_few_packets_or_no_figure_leaves_the_loss_free_run_alone() {
        let mut r = settled_on_audio_loss(Gate::EARLY);
        assert!(feed(&mut r, 0.0, CLEAR_REPORTS - 1));
        let few = CLEAR_MIN_SENT - 1;
        for _ in 0..5 {
            assert!(r.update(Some(0.0), few), "it does not count");
            assert!(r.update(None, BUSY), "nor does one without a figure");
        }
        assert!(r.update(Some(0.5), few), "nor does it start the run again");
        assert!(
            !r.update(Some(0.0), CLEAR_MIN_SENT),
            "the fifth that counts"
        );
    }

    #[test]
    fn with_few_packets_the_quiet_spell_still_turns_it_off() {
        // A still picture in silence: too few packets for a report to count toward the short run.
        let mut r = settled_on_audio_loss(Gate::EARLY);
        for _ in 0..QUIET_REPORTS - 1 {
            assert!(r.update(Some(0.0), 20));
        }
        assert!(!r.update(Some(0.0), 20));
    }

    #[test]
    fn lossy_reports_after_settling_hand_over_to_the_ordinary_gate() {
        let mut r = settled_on_audio_loss(Gate::EARLY);
        assert!(feed(&mut r, 0.0, CLEAR_REPORTS - 1));
        // The link does lose packets: now only the long quiet spell turns it off.
        assert!(feed(&mut r, ON_LOSS, ON_RUN));
        assert!(feed(&mut r, 0.0, QUIET_REPORTS - 1));
        assert!(!feed(&mut r, 0.0, 1));
    }

    #[test]
    fn a_clear_run_of_thirty_leaves_the_quiet_spell_to_decide() {
        let mut r = settled_on_audio_loss(Gate {
            clear: QUIET_REPORTS,
            ..Gate::EARLY
        });
        assert!(feed(&mut r, 0.0, QUIET_REPORTS - 1));
        assert!(!feed(&mut r, 0.0, 1));
    }

    #[test]
    fn audio_loss_after_settling_has_no_say() {
        let mut r = settled_early();
        assert!(!r.audio_lost(Some(50)));
        assert!(!feed(&mut r, 0.0, 100));
        assert!(!r.audio_lost(Some(500)));
    }

    #[test]
    fn by_default_audio_loss_while_settling_does_not_count() {
        let mut r = Redundancy::new(Gate::SHIPPED);
        for _ in 0..SETTLING {
            r.update(Some(0.03), BUSY);
            assert!(!r.audio_lost(Some(10)));
        }
        assert!(!feed(&mut r, 0.03, ON_RUN - 1));
        assert!(feed(&mut r, 0.03, 1));
    }

    #[test]
    fn the_gate_reads_its_switches() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |key: &str| {
                pairs
                    .iter()
                    .find(|(k, _)| *k == key)
                    .map(|(_, v)| v.to_string())
            }
        };
        assert_eq!(Gate::from_vars(env(&[])), Gate::SHIPPED);
        for (value, gate) in [
            ("early", Gate::EARLY),
            (" early ", Gate::EARLY),
            ("old", Gate::SHIPPED),
        ] {
            assert_eq!(Gate::from_vars(env_one("WS_G50_RED", value)), gate);
        }
        for value in ["new", "", "1", "Early"] {
            assert_eq!(
                Gate::from_vars(env_one("WS_G50_RED", value)),
                Gate::SHIPPED,
                "WS_G50_RED={value} is ignored"
            );
        }
        assert_eq!(
            Gate::from_vars(env(&[("WS_G50_RED", "early"), ("WS_G50_RED_ON_RUN", "x")])),
            Gate::EARLY,
            "values that do not parse are ignored"
        );
        assert_eq!(
            Gate::from_vars(env(&[
                ("WS_G50_RED", "early"),
                ("WS_G50_RED_ON_LOSS", "0.008"),
                ("WS_G50_RED_ON_RUN", " 2 "),
                ("WS_G50_RED_SETTLING", "1"),
                ("WS_G50_RED_CLEAR", "12"),
            ])),
            Gate {
                on_loss: 0.008,
                on_run: 2,
                settling: 1,
                settling_audio: true,
                clear: 12,
            }
        );
        // The ends of the loss range are in.
        for (value, on_loss) in [("0", 0.0), ("1", 1.0), ("1.0", 1.0)] {
            assert_eq!(
                Gate::from_vars(env_one("WS_G50_RED_ON_LOSS", value)).on_loss,
                on_loss
            );
        }
    }

    fn env_one(key: &'static str, value: &'static str) -> impl Fn(&str) -> Option<String> {
        move |k: &str| (k == key).then(|| value.to_string())
    }

    #[test]
    fn values_out_of_range_keep_the_shipped_ones() {
        for value in [
            "NaN", "nan", "inf", "-inf", "infinity", "-0.01", "-1", "1.01", "2",
        ] {
            assert_eq!(
                Gate::from_vars(env_one("WS_G50_RED_ON_LOSS", value)),
                Gate::SHIPPED,
                "WS_G50_RED_ON_LOSS={value}"
            );
        }
        for key in [
            "WS_G50_RED_ON_RUN",
            "WS_G50_RED_SETTLING",
            "WS_G50_RED_CLEAR",
        ] {
            for value in ["0", " 0 ", "-1", "1.5"] {
                assert_eq!(
                    Gate::from_vars(env_one(key, value)),
                    Gate::SHIPPED,
                    "{key}={value}"
                );
            }
        }
    }

    #[test]
    fn overridden_numbers_drive_the_gate() {
        let gate = Gate {
            on_loss: 0.008,
            on_run: 1,
            settling: 2,
            ..Gate::SHIPPED
        };
        let mut r = Redundancy::new(gate);
        assert!(!feed(&mut r, 0.5, 2), "settling is two reports");
        assert!(feed(&mut r, 0.01, 1), "one report at 1% is enough");
    }
}
