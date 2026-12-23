//! When game audio goes out twice (RFC 2198 RED: each packet also carries the frame before it).
//!
//! It doubles the audio bitrate, so it is on only while the link is losing packets. The session
//! runs this and reports the result as [`crate::TransportStats::redundant_audio`], which the host
//! follows to shrink frames so that two fit one packet. The host hears of a change a moment late: a
//! frame too large to double is sent once. Time is counted in stats reports, one a second.

/// A one-second report with this much loss counts toward turning redundancy on.
const ON_LOSS: f32 = 0.02;
/// This many of those in a row turn it on. Random loss shows in every report. A link too slow for
/// the video drops packets too, but in single reports with clean ones between, and the second copy
/// would only add to that. A clean link reports loss now and then as well.
const ON_RUN: u32 = 3;
/// A session's first reports do not count: the video starts at a guess, and on a slow link loses
/// heavily for five of them while the estimate finds the link.
const SETTLING: u32 = 8;
/// It goes off after this many reports in a row below [`QUIET_LOSS`]: loss on a weak link comes in
/// bursts with gaps between them.
const QUIET_REPORTS: u32 = 30;
const QUIET_LOSS: f32 = 0.01;

/// The bandwidth estimate has no say. On a link that carries 40 Mb/s it decays to a few hundred
/// kb/s under 20% random loss and below 100 under 30%. The cost is at most one more copy of the
/// audio, which does not grow with the loss and so cannot spiral.
#[derive(Debug, Clone, Default)]
pub struct Redundancy {
    on: bool,
    /// Reports seen, up to [`SETTLING`].
    seen: u32,
    lossy_run: u32,
    quiet_run: u32,
}

impl Redundancy {
    pub fn on(&self) -> bool {
        self.on
    }

    /// Takes one stats report's loss; returns whether redundancy is on.
    pub fn update(&mut self, loss: Option<f32>) -> bool {
        let Some(loss) = loss else { return self.on };
        if self.seen < SETTLING {
            self.seen += 1;
            return self.on;
        }
        self.lossy_run = if loss >= ON_LOSS {
            self.lossy_run.saturating_add(1)
        } else {
            0
        };
        self.quiet_run = if loss < QUIET_LOSS {
            self.quiet_run.saturating_add(1)
        } else {
            0
        };
        if self.lossy_run >= ON_RUN {
            self.on = true;
        } else if self.quiet_run >= QUIET_REPORTS {
            self.on = false;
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

    fn settled() -> Redundancy {
        let mut r = Redundancy::default();
        feed(&mut r, 0.0, SETTLING);
        r
    }

    #[test]
    fn a_run_of_loss_turns_it_on_and_only_a_quiet_spell_turns_it_off() {
        let mut r = settled();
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
        let mut r = Redundancy::default();
        assert!(!feed(&mut r, 0.8, SETTLING));
        assert!(!feed(&mut r, 0.8, ON_RUN - 1));
        assert!(feed(&mut r, 0.8, 1));
    }
}
