//! How hard str0m may probe the link: the "desired bitrate" it is told, and the bursts it sends.
//!
//! str0m finds out what a link carries by sending short bursts of padding, and it sizes most of them
//! from the bitrate we say we want, not from what the link is known to carry. While the stream uses
//! less than the estimate, a probe goes out every 5 s at twice the desired bitrate for 15 ms. With
//! the desired bitrate at the browser's bitrate setting (27.2 Mb/s for a setting of 20 Mb/s, with
//! the headroom the host adds) that is about 100 KB, which a 4 Mb/s link takes 200 ms to carry:
//! audio and video behind it came that late, and the estimate dropped right after.
//!
//! So once the start-up probes are done, str0m is told [`SHARE_PCT`] of its own estimate instead,
//! and never more than the ceiling the host sets. A periodic probe then goes at 1.9 times the
//! estimate: at 4 Mb/s, 14 KB or about 30 ms of the link. Where the estimate is above the ceiling
//! nothing changes. This is what str0m 0.24.1 does with the figure (`bwe/probe/control.rs`; nothing
//! else in it, pacing and keep-alive padding included, uses it), and so what the numbers here are
//! chosen for:
//!
//! - *Start-up* probes go at 3 and 6 times the first estimate and then double it, all capped at
//!   twice the desired bitrate. The ceiling stays in force until the [`STARTUP_REPORTS`]th stats
//!   report after connecting, 3 to 4 s in, so the climb on a fast link is as before. The first
//!   periodic probe comes no sooner than 5 s after the last of these.
//! - A *raised* desired bitrate sends another probe, but only if it is above the estimate. str0m's
//!   probe control leaves out changes of the estimate up to 5%, so the figure it compares with can
//!   be that much below the one in the stats; 95% is under it either way, and following the estimate
//!   up sends nothing by itself. A higher share would send a probe with every small rise.
//! - A probe that measured at least 70% of its own rate is followed by one at twice the new
//!   estimate, as soon as the desired bitrate allows it. That is how the estimate still climbs
//!   when the link gets faster: roughly doubling with each stats report. It is also why the share is
//!   not lower. After probes at 1.5 times the estimate, 70% is just 5% above the estimate, and
//!   ordinary drift would keep setting probes off; at 1.9 times it takes a rise of a third.
//! - An estimate that has not moved for 15 s gets a probe at twice itself, but only outside the
//!   application-limited state and only if the desired bitrate is above it. This gets str0m out of
//!   a dead end: a stream using about 65% of the estimate is too busy for the periodic probes and
//!   too quiet for the estimate to grow by itself. A desired bitrate below the estimate would
//!   switch it off, so when the estimate has stood still that long under a stream busy all the
//!   while, str0m is told [`STUCK_SHARE_PCT`] of where it stands. That figure is held, not moved
//!   with the estimate, and goes with the first report in which the estimate has moved or the
//!   stream was not busy: in the application-limited state every rise of it would send a probe at
//!   the new figure, and another at about twice the estimate after that. A stream that goes quiet
//!   between two reports can still set off that pair, but not again until it has been busy for
//!   another 15 s. If the probe does find a faster link, one at 2.2 times the old estimate follows
//!   at once and tells little more, as the cap is just above the first; any desired bitrate above
//!   the estimate does that. The next useful one waits for the stats report.
//! - After a *large drop* a probe goes at 85% of the rate before it. It is now held to twice the new
//!   estimate as well.
//!
//! What it costs: a link that gets faster, or whose estimate fell too far, is found out in steps of
//! about two rather than in one probe. From 4 Mb/s to a 27 Mb/s ceiling takes three probes: up to
//! 5 s for the first, as before, and one or two seconds more for the rest, or 5 s for each if
//! they measure too little to be followed up. The steps can also stop part-way for up to a minute.
//! In the application-limited state str0m's loss controller does not raise its own estimate past
//! what the periodic probes of the last 60 s measured, which is now one step rather than the whole
//! link. If the delay-based estimate then creeps above that, str0m takes the difference for loss and
//! stops probing until the stream leaves the state or the 60 s are over. A stream that needs more
//! does leave it. Before, the same could happen, but only after one probe had found the whole link.
//!
//! Raising the bitrate setting no longer sends a probe at once either; the next periodic one does
//! it. [`FLOOR_BPS`] keeps a collapsed estimate from starting the steps at next to nothing. The
//! stats come once a second, so for up to that long after a drop the share is of the old estimate.
//!
//! After [`crate::recover`] restarts the estimator, the new one sends its start-up probes, so the
//! desired bitrate goes through the same phase again ([`DesiredBitrate::restart`]), held to the best
//! estimate of the last minute so that the probes look no further than twice that.
//!
//! str0m does not say when it probes, but a probe shows in what it sends: padding goes out as
//! resends of earlier video on the resend (RTX) streams, or on SSRC 0. [`Resends`] counts those for
//! the `probe` diagnostic line. Real resends use the same streams, so on a lossy link it shows both.
//!
//! Measurement switch (GOAL-50): `WS_G50_PROBE=old`, read once per process, leaves the desired
//! bitrate at the ceiling for the whole session, as before.

use std::sync::OnceLock;
use std::time::{Duration, Instant};

use ws_diag::diag;

/// The desired bitrate as a share of the estimate, in percent (see the module docs).
const SHARE_PCT: u64 = 95;
/// The share of where the estimate stands once it is stuck: above the estimate even as str0m's probe
/// control has it, which can be up to 1/0.95 of that.
const STUCK_SHARE_PCT: u64 = 110;
/// The desired bitrate does not follow the estimate below this. A probe at twice this is 3750
/// bytes, so it is cheap even on a slow link.
const FLOOR_BPS: u64 = 1_000_000;
/// Stats reports, one a second, from connecting until the desired bitrate follows the estimate.
/// The last of them is the first one followed.
const STARTUP_REPORTS: u32 = 4;
/// The estimate stands still while it stays within this share of where it was, in percent. As in
/// str0m's probe control.
const STEADY_PCT: u64 = 5;
/// It is stuck after standing still this long; str0m waits as long before it probes for it.
const STUCK_AFTER: Duration = Duration::from_secs(15);
/// A stream sending at least this share of the estimate is not application-limited to str0m.
const BUSY_SHARE: f64 = 0.65;

/// Resent packets further apart than this are not one burst. str0m sends a probe in steps of 2 ms.
const BURST_GAP: Duration = Duration::from_millis(10);
/// Resent packets up to this size, in bytes with headers, are not counted: str0m pads a quiet
/// stream to 50 kb/s with packets of about 31 bytes and their headers, one every 5 ms.
const KEEP_ALIVE_MAX: usize = 120;

/// Whether the desired bitrate follows the estimate: yes unless the measurement switch
/// `WS_G50_PROBE=old` is set (see the module docs). Read once.
fn follows_estimate() -> bool {
    static FOLLOWS: OnceLock<bool> = OnceLock::new();
    *FOLLOWS.get_or_init(|| {
        let follows = follows_from_switch(std::env::var("WS_G50_PROBE").ok().as_deref());
        diag!("g50_switch", "name=WS_G50_PROBE old={}", !follows);
        if !follows {
            tracing::info!("WS_G50_PROBE=old: bandwidth probes sized from the bitrate ceiling");
        }
        follows
    })
}

/// It follows unless the switch says `old`.
fn follows_from_switch(value: Option<&str>) -> bool {
    value.is_none_or(|v| !v.trim().eq_ignore_ascii_case("old"))
}

/// The desired bitrate for an `estimate` once the start-up probes are done, both in bits per second.
/// For a `stuck` one, `estimate` is where it stands still.
fn desired_bps(ceiling: u64, estimate: u64, stuck: bool) -> u64 {
    let share = if stuck { STUCK_SHARE_PCT } else { SHARE_PCT };
    (estimate.saturating_mul(share) / 100)
        .max(FLOOR_BPS)
        .min(ceiling)
}

/// Whether `estimate` is still where it was at `level`.
fn is_steady(level: u64, estimate: u64) -> bool {
    level.abs_diff(estimate).saturating_mul(100) <= level.saturating_mul(STEADY_PCT)
}

/// Whether `bytes` of media sent in `time` keep str0m out of the application-limited state.
fn is_busy(bytes: u64, time: Duration, estimate: u64) -> bool {
    bytes as f64 * 8.0 >= estimate as f64 * BUSY_SHARE * time.as_secs_f64()
}

/// The desired bitrate to tell str0m; see the module docs.
#[derive(Debug)]
pub struct DesiredBitrate {
    follows: bool,
    ceiling: u64,
    /// Held to this as well while the start-up probes of a restarted estimator go out.
    limit: Option<u64>,
    /// Stats reports since connecting or since a restart, up to [`STARTUP_REPORTS`].
    reports: u32,
    /// The estimate in the last report, once the start-up probes are done.
    estimate: Option<u64>,
    /// Where the estimate has stood still under a busy stream, and since when.
    steady: Option<(u64, Instant)>,
    /// The same place once the estimate is stuck there.
    stuck_at: Option<u64>,
    /// Media bytes sent in all, as of the last report.
    sent: Option<(u64, Instant)>,
}

impl DesiredBitrate {
    pub fn new(ceiling: u64) -> Self {
        Self::with_follow(ceiling, follows_estimate())
    }

    /// Follows the estimate or not whatever the environment says; outside this module for tests.
    pub(crate) fn with_follow(ceiling: u64, follows: bool) -> Self {
        Self {
            follows,
            ceiling,
            limit: None,
            reports: 0,
            estimate: None,
            steady: None,
            stuck_at: None,
            sent: None,
        }
    }

    pub fn set_ceiling(&mut self, bps: u64) {
        self.ceiling = bps;
    }

    pub fn ceiling(&self) -> u64 {
        self.ceiling
    }

    /// str0m's estimator starts over: back to the start-up phase, but at `limit` at most.
    pub fn restart(&mut self, limit: u64) {
        self.limit = Some(limit.max(FLOOR_BPS));
        self.reports = 0;
        self.estimate = None;
        self.steady = None;
        self.stuck_at = None;
    }

    /// What str0m should be told now, in bits per second.
    pub fn bps(&self) -> u64 {
        match (self.estimate, self.stuck_at) {
            (None, _) => self.limit.map_or(self.ceiling, |l| l.min(self.ceiling)),
            (Some(_), Some(level)) => desired_bps(self.ceiling, level, true),
            (Some(estimate), None) => desired_bps(self.ceiling, estimate, false),
        }
    }

    /// Takes one stats report of a connected session: str0m's `estimate` in bits per second, and the
    /// media bytes `sent` since the session began.
    ///
    /// The estimate in the stats is the one str0m's probe control works with. The one it reports as
    /// an event is an average over 3 s: that would hold up the climb and be too high after a drop.
    pub fn report(&mut self, estimate: Option<u64>, sent: u64, now: Instant) {
        let before = self.sent.replace((sent, now));
        let Some(estimate) = estimate else {
            return;
        };
        self.reports = (self.reports + 1).min(STARTUP_REPORTS);
        if self.reports == STARTUP_REPORTS {
            self.limit = None;
        }
        if !self.follows {
            return;
        }
        let busy = before.is_some_and(|(bytes, at)| {
            is_busy(
                sent.saturating_sub(bytes),
                now.saturating_duration_since(at),
                estimate,
            )
        });
        match self.steady {
            Some((level, since)) if busy && is_steady(level, estimate) => {
                // The level, not the estimate: following its small changes would raise the desired
                // bitrate again and again, and each rise above the estimate can send a probe.
                if now.saturating_duration_since(since) >= STUCK_AFTER {
                    self.stuck_at = Some(level);
                }
            }
            // A quiet stream starts the wait over too: the periodic probes cover it, and a single
            // busy second after a long quiet spell is no dead end.
            _ => {
                self.steady = Some((estimate, now));
                self.stuck_at = None;
            }
        }
        if self.reports == STARTUP_REPORTS {
            self.estimate = Some(estimate);
        }
    }
}

/// Resent packets close together: a probe, or an answer to a loss.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Burst {
    pub packets: u32,
    pub bytes: u64,
    pub start: Instant,
    last: Instant,
}

/// What went out on the resend streams between two stats reports.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Resent {
    pub packets: u32,
    pub bytes: u64,
    /// The burst with the most bytes.
    pub largest: Burst,
}

/// Counts the packets on the resend streams, probes among them, for the `probe` diagnostic line.
#[derive(Debug, Default)]
pub struct Resends {
    /// The RTX streams' SSRCs.
    ssrcs: Vec<u32>,
    resent: Option<Resent>,
    burst: Option<Burst>,
}

impl Resends {
    /// Counts the packets with this SSRC too.
    pub fn watch(&mut self, ssrc: u32) {
        self.ssrcs.push(ssrc);
    }

    /// Takes one RTP datagram on its way out.
    pub fn sent(&mut self, datagram: &[u8], now: Instant) {
        // str0m pads on SSRC 0 when there is no resend stream to do it on.
        let counts = ssrc(datagram).is_some_and(|s| s == 0 || self.ssrcs.contains(&s));
        if !counts || datagram.len() <= KEEP_ALIVE_MAX {
            return;
        }
        let bytes = datagram.len() as u64;
        let burst = match self.burst {
            Some(b) if now.saturating_duration_since(b.last) <= BURST_GAP => Burst {
                packets: b.packets + 1,
                bytes: b.bytes + bytes,
                start: b.start,
                last: now,
            },
            _ => Burst {
                packets: 1,
                bytes,
                start: now,
                last: now,
            },
        };
        self.burst = Some(burst);
        let resent = self.resent.get_or_insert(Resent {
            packets: 0,
            bytes: 0,
            largest: burst,
        });
        resent.packets += 1;
        resent.bytes += bytes;
        if burst.bytes >= resent.largest.bytes {
            resent.largest = burst;
        }
    }

    /// What was counted since the last call; `None` if nothing was. A burst still going on carries
    /// over whole, so a report in the middle of a probe does not hide its size.
    pub fn take(&mut self) -> Option<Resent> {
        self.resent.take()
    }
}

/// The SSRC in an RTP header, which SRTP leaves readable.
fn ssrc(datagram: &[u8]) -> Option<u32> {
    let bytes = datagram.get(8..12)?;
    Some(u32::from_be_bytes(bytes.try_into().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the host sets for a bitrate setting of 20 Mb/s.
    const CEILING: u64 = 27_166_666;
    const SECOND: Duration = Duration::from_secs(1);

    /// The size of the probe str0m sends every 5 s: twice the desired bitrate for 15 ms.
    fn probe_bytes(desired: u64) -> u64 {
        desired * 2 * 15 / 8000
    }

    /// `reports` stats reports a second apart with the same estimate, each with `sent` more media
    /// bytes. Returns the desired bitrate after each.
    fn feed(d: &mut DesiredBitrate, estimate: u64, sent: u64, reports: u32) -> Vec<u64> {
        (0..reports)
            .map(|_| {
                let (bytes, now) = match d.sent {
                    Some((bytes, at)) => (bytes, at + SECOND),
                    None => (0, Instant::now()),
                };
                d.report(Some(estimate), bytes + sent, now);
                d.bps()
            })
            .collect()
    }

    #[test]
    fn only_old_turns_following_off() {
        for value in [None, Some(""), Some("new"), Some("1")] {
            assert!(follows_from_switch(value), "{value:?}");
        }
        for value in ["old", " OLD "] {
            assert!(!follows_from_switch(Some(value)), "{value:?}");
        }
    }

    #[test]
    fn a_probe_on_a_slow_link_is_sized_for_the_link() {
        let desired = desired_bps(CEILING, 4_000_000, false);
        assert_eq!(desired, 3_800_000);
        assert_eq!(probe_bytes(desired), 14_250);
        assert_eq!(probe_bytes(CEILING), 101_874, "before");
    }

    #[test]
    fn the_ceiling_holds_whatever_the_estimate() {
        for estimate in [0, 500_000, 30_000_000, 200_000_000, u64::MAX] {
            for stuck in [false, true] {
                assert!(desired_bps(CEILING, estimate, stuck) <= CEILING);
                assert_eq!(desired_bps(600_000, estimate, stuck), 600_000);
            }
        }
        // A fast link is probed as before.
        assert_eq!(desired_bps(CEILING, 30_000_000, false), CEILING);
    }

    #[test]
    fn a_collapsed_estimate_is_probed_from_the_floor() {
        assert_eq!(desired_bps(CEILING, 200_000, false), FLOOR_BPS);
        assert_eq!(probe_bytes(FLOOR_BPS), 3750);
    }

    /// str0m's probe control may hold an estimate 5% off the one in the stats. Following must stay
    /// at or under it, where a rise sends no probe, and a stuck estimate must come out above it.
    #[test]
    fn following_stays_under_the_estimate_str0m_compares_with() {
        for estimate in (2_000_000..25_000_000).step_by(37_123) {
            let lowest = estimate as f64 / 1.05;
            let highest = estimate as f64 / 0.95;
            assert!(desired_bps(u64::MAX, estimate, false) as f64 <= lowest);
            assert!(desired_bps(u64::MAX, estimate, true) as f64 > highest);
        }
    }

    #[test]
    fn the_start_up_probes_see_the_ceiling() {
        let mut d = DesiredBitrate::with_follow(CEILING, true);
        assert_eq!(d.bps(), CEILING);
        assert_eq!(
            feed(&mut d, 4_000_000, 0, 5),
            [CEILING, CEILING, CEILING, 3_800_000, 3_800_000]
        );
        // A report without an estimate changes nothing.
        let now = d.sent.unwrap().1 + SECOND;
        d.report(None, 0, now);
        assert_eq!(d.bps(), 3_800_000);
    }

    #[test]
    fn it_follows_the_estimate_and_the_ceiling() {
        let mut d = DesiredBitrate::with_follow(CEILING, true);
        feed(&mut d, 4_000_000, 0, STARTUP_REPORTS);
        assert_eq!(feed(&mut d, 8_000_000, 0, 1), [7_600_000]);
        assert_eq!(feed(&mut d, 2_000_000, 0, 1), [1_900_000]);
        assert_eq!(feed(&mut d, 40_000_000, 0, 1), [CEILING]);
        d.set_ceiling(10_000_000);
        assert_eq!(d.bps(), 10_000_000);
        d.set_ceiling(100_000_000);
        assert_eq!(d.bps(), 38_000_000);
    }

    /// Media bytes a second that are 75% of an estimate of 4 Mb/s.
    const BUSY: u64 = 375_000;

    #[test]
    fn a_stuck_estimate_under_a_busy_stream_is_probed_until_it_moves() {
        let mut d = DesiredBitrate::with_follow(CEILING, true);
        // The 16th report is 15 s after the first.
        assert_eq!(feed(&mut d, 4_000_000, BUSY, 15).last(), Some(&3_800_000));
        assert_eq!(feed(&mut d, 4_000_000, BUSY, 1), [4_400_000]);
        assert_eq!(feed(&mut d, 8_000_000, BUSY, 1), [7_600_000]);
    }

    /// Every rise above the estimate can send a probe, so there must be only the one.
    #[test]
    fn small_changes_of_a_stuck_estimate_do_not_move_the_desired_bitrate() {
        let mut d = DesiredBitrate::with_follow(CEILING, true);
        feed(&mut d, 4_000_000, BUSY, 16);
        for estimate in [3_810_000, 3_900_000, 4_190_000, 3_850_000, 4_100_000] {
            assert_eq!(feed(&mut d, estimate, BUSY, 1), [4_400_000], "{estimate}");
        }
    }

    #[test]
    fn a_quiet_report_ends_a_stuck_spell_and_starts_the_wait_over() {
        let mut d = DesiredBitrate::with_follow(CEILING, true);
        feed(&mut d, 4_000_000, BUSY, 16);
        assert_eq!(feed(&mut d, 4_000_000, 0, 1), [3_800_000]);
        let desired = feed(&mut d, 4_000_000, BUSY, 14);
        assert!(desired.iter().all(|&bps| bps == 3_800_000));
        assert_eq!(feed(&mut d, 4_000_000, BUSY, 1), [4_400_000]);
    }

    #[test]
    fn one_busy_second_after_a_quiet_spell_is_not_stuck() {
        let mut d = DesiredBitrate::with_follow(CEILING, true);
        feed(&mut d, 4_000_000, 0, 60);
        assert_eq!(feed(&mut d, 4_000_000, BUSY, 1), [3_800_000]);
    }

    #[test]
    fn a_still_estimate_under_a_quiet_stream_is_not_stuck() {
        // 40% of the estimate: the periodic probes cover it.
        let mut d = DesiredBitrate::with_follow(CEILING, true);
        let desired = feed(&mut d, 4_000_000, 200_000, 60);
        assert!(desired[3..].iter().all(|&bps| bps == 3_800_000));
    }

    #[test]
    fn the_old_way_keeps_the_ceiling() {
        let mut d = DesiredBitrate::with_follow(CEILING, false);
        assert!(
            feed(&mut d, 4_000_000, 340_000, 30)
                .iter()
                .all(|&bps| bps == CEILING)
        );
        d.set_ceiling(5_000_000);
        assert_eq!(d.bps(), 5_000_000);
    }

    #[test]
    fn a_restart_goes_through_the_start_up_phase_again_under_a_limit() {
        const BEST: u64 = 12_000_000;
        for (follows, after) in [(true, 11_400_000), (false, CEILING)] {
            let mut d = DesiredBitrate::with_follow(CEILING, follows);
            // Stuck, which a restart ends too.
            feed(&mut d, 600_000, 60_000, 20);
            d.restart(BEST);
            assert_eq!(d.bps(), BEST);
            assert_eq!(
                feed(&mut d, BEST, 0, 5),
                [BEST, BEST, BEST, after, after],
                "follows: {follows}"
            );
            // The ceiling still holds, and a tiny best does not stop the probes.
            d.restart(2 * CEILING);
            assert_eq!(d.bps(), CEILING);
            d.set_ceiling(5_000_000);
            assert_eq!(d.bps(), 5_000_000);
            d.restart(100_000);
            assert_eq!(d.bps(), FLOOR_BPS);
        }
    }

    /// An RTP datagram of `len` bytes.
    fn rtp(ssrc: u32, len: usize) -> Vec<u8> {
        let mut datagram = vec![0; len];
        datagram[0] = 0x90;
        datagram[8..12].copy_from_slice(&ssrc.to_be_bytes());
        datagram
    }

    #[test]
    fn a_burst_of_resends_is_counted_and_media_is_not() {
        const RTX: u32 = 0x0102_0304;
        let mut r = Resends::default();
        r.watch(RTX);
        let t0 = Instant::now();
        let at = |ms| t0 + Duration::from_millis(ms);
        r.sent(&rtp(7, 1200), at(0));
        r.sent(&[0x90, 96], at(0));
        assert_eq!(r.take(), None);

        // One resend, then a probe with video and keep-alive padding among it.
        r.sent(&rtp(RTX, 500), at(0));
        for i in 0..5 {
            r.sent(&rtp(RTX, 1000), at(100 + 2 * i));
            r.sent(&rtp(7, 1200), at(100 + 2 * i));
            r.sent(&rtp(RTX, 80), at(101 + 2 * i));
        }
        let resent = r.take().unwrap();
        assert_eq!((resent.packets, resent.bytes), (6, 5500));
        let largest = resent.largest;
        assert_eq!((largest.packets, largest.bytes), (5, 5000));
        assert_eq!(largest.start, at(100));

        // The rest of the same burst, after the report. SSRC 0 is always padding.
        r.sent(&rtp(0, 1000), at(110));
        let resent = r.take().unwrap();
        assert_eq!((resent.packets, resent.bytes), (1, 1000));
        assert_eq!((resent.largest.packets, resent.largest.bytes), (6, 6000));
        assert_eq!(r.take(), None);
    }
}
