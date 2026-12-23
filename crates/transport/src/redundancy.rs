//! When game audio goes out twice (RFC 2198 RED: each packet also carries the frame before it).
//!
//! It doubles the audio bitrate, so it is on only while the link is losing packets. The session
//! runs this and reports the result as [`crate::TransportStats::redundant_audio`], which the host
//! follows to shrink frames so that two fit one packet. The host hears of a change a moment late: a
//! frame too large to double is sent once. Time is counted in stats reports, one a second.
//!
//! The loss in those reports is str0m's transport-wide figure (TWCC feedback over the last second),
//! which mixes video and audio; while the session settles it is mostly the video's start-up loss, so
//! it does not count then (see [`SETTLING`]). That left a link lossy from the start unprotected for
//! the whole settling time and the three-report run after it, about 11 s. So while the session
//! settles, audio loss counts on its own: the receiver's RTCP reports for the audio stream carry a
//! cumulative count of audio packets lost ([`Redundancy::audio_lost`]), and any loss in it turns
//! redundancy on. It is the one audio-only figure the reports allow. The per-stream loss fraction
//! str0m derives from the same reports needs two of them in its window, and a browser reports on
//! audio less often than once a second (libwebrtc's default is every 5 s or so, not yet measured
//! here: the session's `audio_egress` diagnostic line shows when each report lands), so that
//! fraction would come about when settling ends. A clean link loses no audio and stays off. A link
//! too slow for the video drops audio too once its queue fills, so it may now carry the second copy
//! from the start until the usual quiet spell turns it off; that is the cost to measure. From
//! settling on, the rules below decide alone, as before.
//!
//! Measurement switches, read once per process so one binary can run both arms of a paired
//! comparison: `WS_G50_RED=old` restores the gate without the settling path exactly;
//! `WS_G50_RED_ON_LOSS` (a fraction), `WS_G50_RED_ON_RUN` and `WS_G50_RED_SETTLING` (reports)
//! replace [`ON_LOSS`], [`ON_RUN`] and [`SETTLING`] under either gate. A value that does not parse is
//! ignored with a warning. The gate in use goes to the `red_gate` diagnostic line.

use std::sync::OnceLock;

/// A one-second report with this much loss counts toward turning redundancy on.
const ON_LOSS: f32 = 0.02;
/// This many of those in a row turn it on. Random loss shows in every report. A link too slow for
/// the video drops packets too, but in single reports with clean ones between, and the second copy
/// would only add to that. A clean link reports loss now and then as well.
const ON_RUN: u32 = 3;
/// A session's first reports do not count: the video starts at a guess, and on a slow link loses
/// heavily for five of them while the estimate finds the link. Audio loss does, unless the old gate
/// is selected (see the module docs).
const SETTLING: u32 = 8;
/// It goes off after this many reports in a row below [`QUIET_LOSS`]: loss on a weak link comes in
/// bursts with gaps between them.
const QUIET_REPORTS: u32 = 30;
const QUIET_LOSS: f32 = 0.01;
/// RTCP carries the cumulative loss as a signed 24-bit number, which str0m hands over unsigned. It
/// goes negative when duplicates outnumber losses, which is no loss.
const NEGATIVE_LOSS: u64 = 0x80_0000;

/// The gate's numbers, overridable for measurement (see the module docs).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Gate {
    on_loss: f32,
    on_run: u32,
    settling: u32,
    /// Audio loss while the session settles turns redundancy on. Off under `WS_G50_RED=old`.
    settling_audio: bool,
}

impl Gate {
    const SHIPPED: Gate = Gate {
        on_loss: ON_LOSS,
        on_run: ON_RUN,
        settling: SETTLING,
        settling_audio: true,
    };

    /// The process's gate, from the environment the first time it is asked for.
    fn current() -> Gate {
        static GATE: OnceLock<Gate> = OnceLock::new();
        *GATE.get_or_init(|| {
            let gate = Gate::from_vars(|key| std::env::var(key).ok());
            ws_diag::diag!(
                "red_gate",
                "settling_audio={} on_loss={} on_run={} settling={}",
                gate.settling_audio,
                gate.on_loss,
                gate.on_run,
                gate.settling
            );
            if gate != Gate::SHIPPED {
                tracing::info!(?gate, "audio redundancy gate overridden for measurement");
            }
            gate
        })
    }

    /// Reads the switches through `var`, which looks one up by name.
    fn from_vars(var: impl Fn(&str) -> Option<String>) -> Gate {
        fn number<T: std::str::FromStr>(
            var: &impl Fn(&str) -> Option<String>,
            key: &str,
            shipped: T,
        ) -> T {
            let Some(value) = var(key) else {
                return shipped;
            };
            value.trim().parse().unwrap_or_else(|_| {
                tracing::warn!(key, value, "not a number; ignored");
                shipped
            })
        }
        let mut gate = Gate::SHIPPED;
        match var("WS_G50_RED").as_deref().map(str::trim) {
            None => {}
            Some("old") => gate.settling_audio = false,
            Some(value) => tracing::warn!(value, "WS_G50_RED takes only `old`; ignored"),
        }
        gate.on_loss = number(&var, "WS_G50_RED_ON_LOSS", gate.on_loss);
        gate.on_run = number(&var, "WS_G50_RED_ON_RUN", gate.on_run);
        gate.settling = number(&var, "WS_G50_RED_SETTLING", gate.settling);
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
    /// Reports seen, up to the gate's settling count.
    seen: u32,
    lossy_run: u32,
    quiet_run: u32,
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
            seen: 0,
            lossy_run: 0,
            quiet_run: 0,
        }
    }

    /// The shipped gate whatever the environment says, for tests elsewhere in the crate.
    #[cfg(test)]
    pub fn shipped() -> Self {
        Self::new(Gate::SHIPPED)
    }

    pub fn on(&self) -> bool {
        self.on
    }

    /// Stats reports counted so far, up to the settling count: below it the session is settling.
    pub fn reports(&self) -> u32 {
        self.seen
    }

    /// Takes one stats report's loss; returns whether redundancy is on.
    pub fn update(&mut self, loss: Option<f32>) -> bool {
        let Some(loss) = loss else { return self.on };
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
        if self.lossy_run >= self.gate.on_run {
            self.on = true;
        } else if self.quiet_run >= QUIET_REPORTS {
            self.on = false;
        }
        self.on
    }

    /// Takes the receiver's cumulative count of audio packets lost, from its latest RTCP report for
    /// the audio stream (`None` before the first); returns whether redundancy is on. Any loss while
    /// the session settles turns it on; after that the count has no say.
    pub fn audio_lost(&mut self, lost: Option<u64>) -> bool {
        let settling = self.seen < self.gate.settling;
        if self.gate.settling_audio && settling && lost.is_some_and(|n| n > 0 && n < NEGATIVE_LOSS)
        {
            self.on = true;
        }
        self.on
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(r: &mut Redundancy, loss: f32, reports: u32) -> bool {
        (0..reports).fold(r.on(), |_, _| r.update(Some(loss)))
    }

    fn settled_with(gate: Gate) -> Redundancy {
        let mut r = Redundancy::new(gate);
        feed(&mut r, 0.0, gate.settling);
        r
    }

    fn settled() -> Redundancy {
        settled_with(Gate::SHIPPED)
    }

    fn old() -> Gate {
        Gate {
            settling_audio: false,
            ..Gate::SHIPPED
        }
    }

    #[test]
    fn a_run_of_loss_turns_it_on_and_only_a_quiet_spell_turns_it_off() {
        for gate in [Gate::SHIPPED, old()] {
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
        let mut r = settled();
        for _ in 0..50 {
            assert!(!feed(&mut r, 0.2, ON_RUN - 1));
            assert!(!feed(&mut r, 0.0, 1));
        }
        assert!(!r.update(None), "no report changes nothing");
    }

    #[test]
    fn loss_while_the_session_settles_does_not_count() {
        for gate in [Gate::SHIPPED, old()] {
            let mut r = Redundancy::new(gate);
            // The mixed loss is the video's start-up loss: it does not count, and without audio
            // loss nothing turns redundancy on.
            for _ in 0..SETTLING {
                assert!(!r.update(Some(0.8)));
                assert!(!r.audio_lost(Some(0)));
            }
            assert!(!feed(&mut r, 0.8, ON_RUN - 1));
            assert!(feed(&mut r, 0.8, 1));
        }
    }

    #[test]
    fn a_clean_link_never_turns_it_on() {
        let mut r = Redundancy::new(Gate::SHIPPED);
        assert!(!r.audio_lost(None), "no audio report yet");
        for _ in 0..200 {
            assert!(!r.update(Some(0.0)));
            assert!(!r.audio_lost(Some(0)));
        }
        // A report with more duplicates than losses carries a negative count.
        let mut r = Redundancy::new(Gate::SHIPPED);
        assert!(!r.audio_lost(Some(0xFF_FFFF)));
        assert!(!r.audio_lost(Some(NEGATIVE_LOSS)));
    }

    #[test]
    fn audio_loss_while_the_session_settles_turns_it_on_at_once() {
        let mut r = Redundancy::new(Gate::SHIPPED);
        r.update(Some(0.03));
        assert!(!r.audio_lost(Some(0)));
        r.update(Some(0.03));
        assert!(r.audio_lost(Some(2)), "on in the second report");
        assert!(r.reports() < SETTLING);
        // From settling on the usual rules decide: a quiet spell turns it off.
        let left = SETTLING - r.reports();
        assert!(feed(&mut r, 0.0, left));
        assert!(feed(&mut r, 0.0, QUIET_REPORTS - 1));
        assert!(!feed(&mut r, 0.0, 1));
    }

    #[test]
    fn audio_loss_after_settling_has_no_say() {
        let mut r = settled();
        assert!(!r.audio_lost(Some(50)));
        assert!(!feed(&mut r, 0.0, 100));
        assert!(!r.audio_lost(Some(500)));
    }

    #[test]
    fn the_old_gate_ignores_audio_loss_while_settling() {
        let mut r = Redundancy::new(old());
        for _ in 0..SETTLING {
            r.update(Some(0.03));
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
        assert_eq!(Gate::from_vars(env(&[("WS_G50_RED", "old")])), old());
        assert_eq!(
            Gate::from_vars(env(&[("WS_G50_RED", "new"), ("WS_G50_RED_ON_RUN", "x")])),
            Gate::SHIPPED,
            "values that do not parse are ignored"
        );
        assert_eq!(
            Gate::from_vars(env(&[
                ("WS_G50_RED_ON_LOSS", "0.008"),
                ("WS_G50_RED_ON_RUN", " 2 "),
                ("WS_G50_RED_SETTLING", "0"),
            ])),
            Gate {
                on_loss: 0.008,
                on_run: 2,
                settling: 0,
                settling_audio: true,
            }
        );
    }

    #[test]
    fn overridden_numbers_drive_the_gate() {
        let gate = Gate {
            on_loss: 0.008,
            on_run: 1,
            settling: 2,
            settling_audio: false,
        };
        let mut r = Redundancy::new(gate);
        assert!(!feed(&mut r, 0.5, 2), "settling is two reports");
        assert!(feed(&mut r, 0.01, 1), "one report at 1% is enough");
    }
}
